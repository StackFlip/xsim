# xsim: agent operating rules

`xsim` (`stackflip.dev`) is StackFlip's clean-product Linux iOS Simulator runtime
and `simctl` / `serve-sim` host system. Apple's unmodified simulator runtime runs
inside an upstream OCI container (`Podman` default or `Docker` option; no custom
`userns`/`bwrap` sandbox) powered by StackFlip's patched Darling
forks, while Metal-on-Vulkan rendering, IOSurface ownership, headless video
streaming, and the desktop viewport run natively on the Linux host.

## Read first

1. [README.md](README.md): architecture overview, workspace crates, and build gates.
2. [GLOSSARY.md](GLOSSARY.md): canonical terms and banned synonyms.
3. [docs/STYLE.md](docs/STYLE.md): TigerStyle rules enforced by Clippy and review.
4. [docs/adr/README.md](docs/adr/README.md): Architecture Decision Records (`0001`-`0004`).
5. [docs/dependencies.md](docs/dependencies.md): dependency allowlist and license split.
6. [pins/forks.toml](pins/forks.toml): pinned commits of all 8 StackFlip upstream forks.

## Hard rules

1. **Never modify, patch, re-sign, or redistribute Apple files.** Original iOS
   runtime DMGs are user-supplied, mounted read-only via `apfs-fuse`, and resolved
   strictly through `XSIM_APPLE_STORE`, `XSIM_RUNTIMES_DIR`, and `XSIM_STATE_DIR`.
2. **Truthful error reporting (no fake kernel or service answers).** Every
   unimplemented syscall, Mach trap, XPC selector, or GPU feature returns its
   truthful unsupported error and records an entry in the refusal ledger. Never
   emit silent failures for Tier 1/Tier 2 features.
3. **Zero coupling to `xsim-linux` labs or local disk paths.** Never hardcode
   `/home/sal`, `/mnt/DATA`, `xsim-native`, or lab evidence directories in code,
   scripts, or tests.
4. **Apple `simctl` and `serve-sim` wire parity.** Never invent custom CLI verbs
   when `xcrun simctl` defines the contract (`ADR-001`). Match macOS flags, exit
   codes, and JSON schemas.
5. **Respect license boundaries.** Non-GPU workspace crates (`xsim-core`,
   `xsim-simctl`, `xsim-runtime`, `xsim-serve`, `xsim-viewer`, `xsim-cli`) stay
   strictly `MIT OR Apache-2.0`. `LGPL-3.0-or-later OR GPL-2.0-or-later` (`metal2vulkan`)
   is isolated in `crates/xsim-gpud`. `GPL-3.0` lives only in the separate Darling
   and `apfs-fuse` fork repositories.
6. **Respect TigerStyle and lints.** Keep `[workspace.lints]` and `clippy.toml`
   strict (70-line function limit, zero `unwrap`/`expect`/`panic`/unchecked
   indexing in production code). Prefer `#![forbid(unsafe_code)]`; where Vulkan/FFI
   interoperability requires `unsafe` in future stages (`xsim-gpud`, `xsim-viewer`),
   isolate it inside small audited FFI/Vulkan modules with `// SAFETY:` proofs.
7. **Keep stdout clean.** `simctl` stdout belongs exclusively to JSON or Apple-compatible
   CLI output. Diagnostics go to stderr.
8. **Never push.** Keep all branches and commits local unless explicitly asked by
   the owner.

## Verification

Every code change must pass all four checks before committing:

```bash
cargo fmt --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On shared hosts, use `just check-shared` for the full suite with two build jobs
and two test threads per test binary. Pass a different positive limit with
`just check-shared 4`. Run targeted tests while iterating and coordinate one
full check per final revision. Finish builds before measuring boot or frame
timings. Reuse the same release binaries for both engines at that revision.

For VM checks, wait on the running command or a [per-run readiness
marker](docs/portability-matrix.md#waiting-for-a-vm-check). Keep the wait
inside the guest, stop on failure as well as success, and preserve the
trial deadline. Keep deliberate sampling and settling intervals intact.

When a live run stalls, capture host CPU pressure and the guest cgroup's
`memory.pressure`, `memory.events` and `memory.swap.current` before shutdown.
A zero kill count can coexist with long reclaim stalls. Check these counters
before repeating the same trial or extending a timeout. Use native runners
for timing comparisons and keep emulated smoke results separate.

Keep tests offline and deterministic using temporary directories; never touch live
user state under `~/.local/share/xtoolbox` or `~/.local/share/xsim`.

## Commits

- Develop on `develop` and target it with feature PRs. Reserve `main` for releases.
  Merge `develop` into `main` without squashing before tagging a release.
  Never push unless the owner explicitly asks.
- Keep one logical change per commit. Explain the user-visible outcome in the
  subject and any migration steps in the PR description. Release notes come
  from Git history and PRs. Routine changes need no `CHANGELOG.md` edit.
  See [the release guide](docs/releasing.md#branches-and-release-notes).
- End every AI-created commit message with one trailer identifying the provider
  and exact model that made the commit. Use that provider's attribution email.

```text
Co-Authored-By: <Provider> <Exact Model> <attribution-email>
```
