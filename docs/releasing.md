# Release Packaging, Signing, and Host Onboarding

`xsim` ships standalone Linux x86_64 host binaries alongside distro package metadata, PolicyKit onboarding rules, a digest-pinned OCI runtime image, a complete GPL-3.0 upstream-fork corresponding source archive, and Ed25519-signed release manifests ([ADR-0001](adr/0001-product-scope-simctl-parity-and-licensing.md), [ADR-0002](adr/0002-host-native-gpud-and-rootless-podman-isolation.md)).

## Release Artifacts

Every release is assembled and verified by [`packaging/build_release.py`](../packaging/build_release.py):

| Artifact | Purpose | Notes |
| --- | --- | --- |
| `xsim-<version>-linux-x86_64.tar.gz` | Portable host tarball (`14` deterministic entries) | Contains `bin/{xsim,xsim-serve,xsim-viewer,xsim-gpud}`, licenses, notices, `share/xsim/docs/compatibility-matrix.md`, distro templates, Polkit XML, and `share/xsim/pins/{forks,oci}.toml`. |
| `xsim_<deb_version>_amd64.deb` | Debian / Ubuntu package (`Depends: libc6, podman \| docker.io`) | `Recommends: mesa-vulkan-drivers \| nvidia-vulkan-icd`; installs binaries into `/usr/bin/` and PolicyKit XML into `/usr/share/polkit-1/actions/`. |
| [`packaging/rpm/xsim.spec.in`](../packaging/rpm/xsim.spec.in) | RPM packaging template | `Requires: (podman or docker-ce or moby-engine)`, `Suggests: podman`. |
| [`packaging/arch/PKGBUILD.in`](../packaging/arch/PKGBUILD.in) | Arch Linux `PKGBUILD` template | `depends=('glibc')`, `optdepends=('podman', 'docker', 'vulkan-icd-loader')`. |
| [`packaging/polkit/dev.stackflip.xsim.policy`](../packaging/polkit/dev.stackflip.xsim.policy) | PolicyKit action `dev.stackflip.xsim.install-engine` | `allow_active: auth_admin_keep` for non-interactive GUI (`pkexec`) engine installation. |
| `ghcr.io/stackflip/xsim-runtime` + `xsim-runtime-<tag>-oci.tar` | Upstream OCI runtime image (`oci-archive`) | Exact digest pinned in [`pins/oci.toml`](../pins/oci.toml); Docker loading supported via `export-oci --load-docker`. |
| `xsim-gpl-source-<milestone>.tar.zst` + `gpl-source-manifest.json` | Complete corresponding GPL-3.0 / APSL-2.0 / BSD-2-Clause source archive | Exports clean archives of all 8 forks pinned in [`pins/forks.toml`](../pins/forks.toml), plus `adapters/`, `oci/`, and [`packaging/LICENSE-GPL-3.0-NOTICE.txt`](../packaging/LICENSE-GPL-3.0-NOTICE.txt). |
| `xsim-release-manifest.json`, `SHA256SUMS`, `.sig` | Reproducible metadata & Ed25519 signatures | Signed via OpenSSL Ed25519 (`openssl pkeyutl`) and verified end-to-end by `verify-release`. |

## License Isolation & GPL-3.0 Compliance ([ADR-0001](adr/0001-product-scope-simctl-parity-and-licensing.md))

- **Host workspace (`MIT OR Apache-2.0`):** `xsim-core`, `xsim-simctl`, `xsim-runtime`, `xsim-serve`, `xsim-viewer`, and `xsim-cli` depend solely on permissive crates and link only `libc`, `libm`, `libgcc_s`, and `ld-linux-x86-64`. Zero Qt, X11, Vulkan host loader, or GPL/LGPL libraries are linked into the CLI or `simctl` distribution.
- **Standalone GPU daemon (`LGPL-3.0-or-later OR GPL-2.0-or-later`):** `xsim-gpud` runs exclusively as an isolated OS child process over Unix domain sockets and `memfd`/`dma-buf` file descriptors.
- **Containerized forks (`GPL-3.0` / `APSL-2.0` / `BSD-2-Clause`):** The 7 modified Darling forks and `apfs-fuse` execute strictly inside the pinned OCI runtime container. Every release embeds [`packaging/LICENSE-GPL-3.0-NOTICE.txt`](../packaging/LICENSE-GPL-3.0-NOTICE.txt) and publishes the matching source bundle `xsim-gpl-source-<milestone>.tar.zst` at exact commit SHAs from [`pins/forks.toml`](../pins/forks.toml).

## Container Engine Precedence & Host Onboarding ([ADR-0002](adr/0002-host-native-gpud-and-rootless-podman-isolation.md))

`xsim` never bundles `bwrap`, custom `userns`, or root SUID sandboxes. Runtime engine resolution follows strict precedence:

1. `--engine podman|docker` CLI flag
2. `XSIM_ENGINE` environment variable
3. Persisted `config.toml` (`XSIM_CONFIG_DIR/config.toml`, then `$XDG_CONFIG_HOME/xsim/config.toml`, then `$HOME/.config/xsim/config.toml`, written atomically with symlink refusal)
4. Live host probe: default to rootless `podman` (`podman --version`) if installed; otherwise prompt to use reachable `docker` (`docker info`) or install `podman`.

Host onboarding commands:

```bash
# Inspect pinned OCI digest, host distro install plan, engine probe, and state FS type
xsim doctor --json

# Evaluate onboarding decision and optionally persist config.toml or run install plan
xsim setup --json [--persist] [--apply --mode cli|pkexec] [--engine podman|docker]
```

## Reproducible Local Packaging & Signing

```bash
# 1. Build standalone release binaries offline with locked Cargo dependencies
cargo build --release --offline --locked \
  --bin xsim --bin xsim-serve --bin xsim-viewer --bin xsim-gpud

# 2. Generate release signing keys outside the git checkout
python3 packaging/build_release.py keygen --out-dir /path/to/keys

# 3. Package host tarball, .deb, GPL source archive, and OCI archive (+ Docker load check)
python3 packaging/build_release.py package-host --version 0.1.0-dev --target-dir target/release --out-dir /path/to/dist
python3 packaging/build_release.py package-deb --version 0.1.0-dev --target-dir target/release --out-dir /path/to/dist
python3 packaging/build_release.py package-gpl-source --forks-dir /path/to/forks --out-dir /path/to/dist
python3 packaging/build_release.py export-oci --out-dir /path/to/dist --load-docker

# 4. Generate & sign SHA256SUMS + xsim-release-manifest.json, then verify offline
python3 packaging/build_release.py build-manifest \
  --version 0.1.0-dev \
  --release-base-url https://releases.stackflip.dev/xsim/0.1.0-dev \
  --dist-dir /path/to/dist \
  --secret-key /path/to/keys/release.key

python3 packaging/build_release.py verify-release \
  --dist-dir /path/to/dist \
  --public-key /path/to/keys/release.pub.pem
```

`verify-release` fails closed on invalid Ed25519 signatures, checksum mismatches, `.dmg`/`.xip` URLs, placeholder digests, path traversal or symlink members in archives, unexpected `ldd` shared libraries, missing `podman | docker.io` package metadata, or `pins/*.toml` drift.

## GitHub Actions CI & Release Workflows

- [`.github/workflows/ci.yml`](../.github/workflows/ci.yml): runs `just check` on pushes and PRs to `main` using pinned Rust toolchain `1.100.1` and `uv sync --locked`.
- [`.github/workflows/release.yml`](../.github/workflows/release.yml): builds release binaries and `.tar.gz`/`.deb` assets on `v*` tags or `workflow_dispatch`, optionally signs the pinned `ghcr.io/stackflip/xsim-runtime` digest with `cosign` when `COSIGN_PRIVATE_KEY` is configured, and runs `build-manifest` + `verify-release` when `XSIM_RELEASE_KEY` and `XSIM_RELEASE_PUB` secrets are present.
