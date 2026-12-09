# xsim

StackFlip's clean-product iOS Simulator runtime and `simctl` / `serve-sim`
platform for Linux. Apple's unmodified iOS runtime executes inside an upstream
OCI container (`ContainerEngine`: rootless Podman default or Docker first-class)
via StackFlip's Darling forks, while Metal-on-Vulkan,
IOSurface ownership (`dma-buf`/`memfd`), headless streaming (`serve-sim`), and
the zero-copy `winit + ash` desktop viewport run natively on the Linux host.

> Status: **Stage 4.4 Complete (2026-12-09)**. Stage 4 (real iOS 26.5 runtime self-boot,
> `xsim-gpud` Metal-on-Vulkan, `xsim-serve`, `winit + ash` `xsim-viewer`, `xsim-simctl`,
> 3-Tier compatibility & 5-Part guarantee, release packaging with Ed25519 signing +
> GPL-3.0 source bundle, and live `btrfs`/`ext4`/`xfs` + `Podman`/`Docker` portability)
> is verified green. Next: Stage 5 (joint v1.0 wiring into `xtoolbox`).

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

## Quick Setup & Diagnostics

```bash
# Inspect pinned OCI image digest, engine availability, distro install plan, and backing filesystem
xsim doctor --json

# Persist default container engine preference (podman default, docker option)
xsim setup --json --persist

# Run the full offline Rust + Python verification suite
just check
```

See [docs/roadmap.md](docs/roadmap.md), [docs/compatibility-matrix.md](docs/compatibility-matrix.md), [docs/portability-matrix.md](docs/portability-matrix.md), [docs/releasing.md](docs/releasing.md), and [docs/adr/README.md](docs/adr/README.md).
