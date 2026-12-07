# xsim

StackFlip's clean-product iOS Simulator runtime and `simctl` / `serve-sim`
platform for Linux. Apple's unmodified iOS runtime executes inside an upstream
OCI container (`ContainerEngine`: rootless Podman default or Docker first-class)
via StackFlip's Darling forks, while Metal-on-Vulkan,
IOSurface ownership (`dma-buf`/`memfd`), headless streaming (`serve-sim`), and
the zero-copy `winit + ash` desktop viewport run natively on the Linux host.

> Status: **Stage 4.1a + 4.1b Bootstrap (2026-12-07)**. The 8 StackFlip upstream
> forks are synced and tagged at `xsim-wave6.27e` ([pins/forks.toml](pins/forks.toml)),
> ADRs `0001`–`0004` lock the architecture, and the TigerStyle Cargo workspace compiles
> cleanly offline. Next: Stage 4.1c (port C interposition adapters, build the clean
> signed Darling OCI image for Podman/Docker, and implement the `<= 20 s` real boot +
> `<= 5 s` standby resume path).

## Workspace Crates

| Crate | License | Role |
| --- | --- | --- |
| `xsim-core` | `MIT OR Apache-2.0` | Path contract (`XSIM_APPLE_STORE`/`XSIM_RUNTIMES_DIR`/`XSIM_STATE_DIR`), `pins/forks.toml` parser, 3-Tier compat & refusal ledger. |
| `xsim-simctl` | `MIT OR Apache-2.0` | Apple `xcrun simctl` CLI parser and JSON schema contract. |
| `xsim-runtime` | `MIT OR Apache-2.0` | Upstream OCI `ContainerEngine` (`Podman` default / `Docker` option) spec and two-tier boot budget controller. |
| `xsim-serve` | `MIT OR Apache-2.0` | Headless `serve-sim` AVCC H.264 / MJPEG frame header and binary WebSocket input protocol. |
| `xsim-viewer` | `MIT OR Apache-2.0` | Zero-copy `winit + ash` Vulkan desktop viewport config and swapchain contract (headless-optional). |
| `xsim-gpud` | `LGPL-3.0-or-later OR GPL-2.0-or-later` | Unified host GPU/display daemon contract (`metal2vulkan`, IOSurface `dma-buf`/`memfd`, SFB present, async timeline queue). |
| `xsim-cli` | `MIT OR Apache-2.0` | `xsim` binary entry point (`simctl`, `version --json`, `doctor --json`, and subcommand dispatch). |

## Verification

```bash
cargo fmt --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

See [docs/roadmap.md](docs/roadmap.md) and [docs/adr/README.md](docs/adr/README.md).
