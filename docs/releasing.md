# Release Packaging, Signing, and Host Onboarding

`xsim` ships standalone Linux x86_64 host binaries alongside distro package metadata, PolicyKit onboarding rules, a digest-pinned OCI runtime image, a GPL-3.0 upstream-fork source archive, and Ed25519-signed release manifests ([ADR-0001](adr/0001-product-scope-simctl-parity-and-licensing.md), [ADR-0002](adr/0002-host-native-gpud-and-rootless-podman-isolation.md)).

## Branches and release notes

Start branches from `develop` and send normal pull requests there. When ready
to ship, merge `develop` into `main` with the commit history intact. Wait for
CI on `main`, then tag the tested commit there. Select `main` for manual release
runs. The release workflow rejects tags outside the history of `main`.
Merge any release-only fixes back into `develop`.

Preview the notes offline with `just release-notes <version>`. The
[GitHub releases](https://github.com/StackFlip/xsim/releases) show the
version, change and contributor counts, up to seven highlights and a folded
changelog. Write commit subjects and PR descriptions that explain what users
can do and how to migrate. The comparison starts at the previous release tag,
preferring a previous stable tag for stable releases.

The release job adds GitHub's generated notes. If the Actions secret
`OPENAI_API_KEY` is set, it sends commit subjects and short PR excerpts to
OpenAI for highlights. Without a key or if a service fails, Git history
still supplies the notes. Use `feat:` for highlights, `fix:` and `perf:` for
counts, and `feat!:` or `fix!:` for breaking changes. A matching section in
[CHANGELOG.md](../CHANGELOG.md) is optional. Its introduction and breaking
changes stay visible above the full list.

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
| `xsim-gpl-source-<milestone>.tar.zst` + `gpl-source-manifest.json` | Fork and GPU daemon sources | Exports clean archives of all 8 forks pinned in [`pins/forks.toml`](../pins/forks.toml), plus initialized `apfs-fuse/3rdparty/lzfse`, `adapters/`, `oci/`, `crates/xsim-gpud/`, `Cargo.toml`, `Cargo.lock` and [`packaging/LICENSE-GPL-3.0-NOTICE.txt`](../packaging/LICENSE-GPL-3.0-NOTICE.txt). |
| `xsim-release-manifest.json`, `SHA256SUMS`, `.sig` | Reproducible metadata & Ed25519 signatures | Signed via OpenSSL Ed25519 (`openssl pkeyutl`) and verified end-to-end by `verify-release`. |

The standalone tarball and `.deb` do not yet expose `xsim runtime prepare`.
Prepare the user-supplied DMG from a matching checkout with
[`runtime/prepare_runtime.py`](../runtime/prepare_runtime.py) as shown in the
[quick start](../README.md#quick-start).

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

Use the version in `[workspace.package]` in [Cargo.toml](../Cargo.toml) for
all packaging and signing commands. Run from the release commit with each
fork checked out at its pinned commit. Initialize `3rdparty/lzfse` in
`apfs-fuse` for offline builds. Run `git lfs pull` in Darling's
`src/external/swift`: Darling's build stops when its prebuilt Swift
libraries are missing, although the image leaves them out. The source
packager includes the `lzfse` checkout when present. It records Darling's submodule commits in
`gpl-source-manifest.json` and includes `.gitmodules` for their URLs.
Fetch those upstream sources separately, along with the `metal2vulkan`
revision in `Cargo.lock`. The workspace sources come from Git HEAD.
Tracked changes and untracked files under `adapters/` or `oci/` block the cut.

```bash
# 1. Populate the Cargo cache once, then build with the locked dependencies offline
cargo fetch --locked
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

Run `verify-release` offline from the same checkout. It validates both
Ed25519 signatures and requires `SHA256SUMS` to cover the four packages
and both JSON manifests. It rejects unsafe checksum paths, mismatched
filenames, digests or sizes, placeholder values and Apple archive URLs.
It checks the workspace version, OCI identity, source manifest and all
fork pins. It rejects traversal and links in the host tarball, checks
the Debian engine dependency and runs ELF and `ldd` checks on all four
binaries in both packages. The receipt's `git_commit` identifies the
verifying checkout when Git is available.

### Runtime images

`oci/build_runtime_image.py` compiles Darling, the adapters and `apfs-fuse` in
a builder container and assembles the image. `--arch` is the architecture of the
Linux computer and `--simulator-arch` that of the simulator, by default the same.
All four can be built on x86_64.

| Computer | Simulator | Options | Runs the simulator's code |
| --- | --- | --- | --- |
| x86_64 | x86_64 | none | directly |
| arm64 | x86_64 | `--arch arm64 --simulator-arch x86_64` | through FEXCore |
| arm64 | arm64 | `--arch arm64` | directly |
| x86_64 | arm64 | `--simulator-arch arm64` | through Dynarmic |

```bash
python3 oci/build_runtime_image.py --forks-dir /path/to/forks \
  --build-dir /path/to/build --simulator-arch arm64 \
  --tag localhost/xsim-runtime:arm64-on-x86_64 --verify-image
```

Use one build directory per combination and allow about 5 GB for each. A first
build takes about an hour on 16 threads, and a later one compiles only what
changed. The build for FEXCore needs FEX at the commit in Darling's
`src/startup/mldr/emu/fex/FEX_VERSION`, in `/path/to/forks/fex` or `--fex-dir`.
The script names the submodules to fetch if they are missing. Images for arm64
are assembled through QEMU, which needs Linux 6.7 or newer and Podman.

## GitHub Actions CI & Release Workflows

All three workflows fetch locked Cargo dependencies before offline Rust steps.

- [CI](../.github/workflows/ci.yml) runs `just check` on pushes and pull
  requests to `develop` and `main` with Rust 1.100.1 and `uv sync --locked`.
- [Multi-arch smoke](../.github/workflows/oci-multiarch-smoke.yml) checks
  adapter provenance, compiles adapters and runs OCI and Rust core tests on
  x86_64 and arm64 for relevant pull requests, weekly runs and manual runs.
  Scheduled and manual runs also build the builder image.
- [Release](../.github/workflows/release.yml) builds the host tarball and
  `.deb` on `v*` tags or manual dispatch and uploads `dist/` as the
  `xsim-linux-x86_64` workflow artifact. The version after removing a leading
  `v` must match the workspace. The job summary gives the versioned base URL
  for local signing. Tag pushes use `https://releases.stackflip.dev/xsim`.
  If `COSIGN_PRIVATE_KEY` is configured, the signing step logs in to GHCR
  and signs the pinned image digest. Set `COSIGN_PASSWORD` for an encrypted key.
  Tag pushes also draft the GitHub release with [generated notes](#branches-and-release-notes) and no files.

For a full release, follow the local procedure above to assemble the GPL and
OCI archives alongside the host packages, sign the release manifest and
checksums with Ed25519, and verify the complete set before publishing. Attach
the verified files to the draft with `gh release upload v<version> <files>`
and publish it with `gh release edit v<version> --draft=false`.
