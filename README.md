# xsim

StackFlip's clean-product iOS Simulator runtime and `simctl` / `serve-sim`
platform for Linux. Apple's unmodified iOS runtime executes inside an upstream
OCI container (`ContainerEngine`: rootless Podman default or Docker first-class)
via StackFlip's Darling forks, while Metal-on-Vulkan,
IOSurface ownership (`dma-buf`/`memfd`), headless streaming (`serve-sim`), and
the zero-copy `winit + ash` desktop viewport run natively on the Linux host.

The [portability matrix](docs/portability-matrix.md) covers iOS 26.5 on
x86_64 Linux with Podman and Docker. Live ARM64 qualification remains open.
See [configuration](docs/configuration.md) for CI profiles, memory limits,
GPU sharing, readiness timeouts and streaming options.

## Host Requirements

| Resource | Requirement |
| --- | --- |
| Linux kernel and OS | x86_64 or arm64 Linux with rootless container support. The verified iOS 26.5 host is x86_64. Live arm64 qualification is pending. |
| Disk space | Plan for at least 40 GB free. Allow roughly 8 GB for the DMG, 24 GB for one prepared runtime and 8 GB for the build cache. Preparation checks for 20 GiB free before unpacking. |
| Memory | At least 8 GB RAM. Use 16 GB or more for multiple devices, SwiftUI or WebKit. |
| Container engine | Rootless Podman (default) or Docker accessible as a non-root user. |
| GPU and display | A hardware Vulkan 1.3 ICD is recommended. Mesa Lavapipe provides CPU rendering for headless use and CI. |

## Quick Start

Run from the repository root with Python 3, LLVM 19 and the
[OCI runtime image](oci/build_runtime_image.py) available. Set
`XSIM_APPLE_STORE`, `XSIM_RUNTIMES_DIR` and `XSIM_STATE_DIR` to absolute paths.
Adjust the example paths for your unmodified iOS 26.5 Simulator DMG, matching
CoreSimulator tree, V2 catalog (`server.v2.tsv` and `entitlements.bin`) and test plan.

This checkout uses [the preparation script](runtime/prepare_runtime.py) for
the DMG step. The CLI does not yet expose `xsim runtime prepare`.

```bash
cargo build --release --workspace
export PATH="$PWD/target/release:$PATH"

python3 runtime/prepare_runtime.py \
  --dmg "$XSIM_APPLE_STORE/iOS_26.5.dmg" --unpack-runtime-root \
  --coresim-root "$XSIM_APPLE_STORE/CoreSimulator" \
  --catalog-dir "$XSIM_APPLE_STORE/catalog" \
  --out-dir "$XSIM_RUNTIMES_DIR/ios26.5"

udid=$(xsim simctl create "Demo" "iPhone 17e" com.apple.CoreSimulator.SimRuntime.iOS-26-5)
xsim simctl boot "$udid"
xsim simctl bootstatus "$udid"
xsim simctl io "$udid" screenshot home.png
xsim simctl a11y snapshot "$udid" --json
xsim simctl xctest run "$udid" --xctestrun ./Tests.xctestrun
```

Check the live snapshot's `source` field. A value of `ocr` means xsim inferred
nodes from the screenshot. See [Apple Simulator parity on Linux](docs/PARITY.md)
for accessibility coverage, XCTest limitations and repeatable probes.

## Installation and remote control

`simctl install` accepts unencrypted `.ipa`, `.zip`, device `.app` and
`.xcarchive` inputs with a matching architecture. An `.xcarchive` must contain
exactly one app under `Products/Applications`.

The [command table](crates/xsim-simctl/src/command_table.rs) defines 47
`xsim rpc` methods and 47 `xsim mcp` tools over stdio. In `serve-sim`, JSON
`POST /input` and HTTP MCP taps and swipes use the oriented screenshot's
coordinates. Binary HTTP and WebSocket input use raw framebuffer coordinates.
To insert text through WebInspector, send
`{"type":"text","mode":"web","text":"Hello"}` to `POST /input` with an editable
field focused in the default web target.
Fleet Hub offers Home, Lock, Volume Up, Volume Down, Ringer and App Switcher.

## Runtime checks

`xsim-gpud` publishes frames after successful GPU completion. `xsim-viewer`
keeps a two-entry LRU cache of imported `dma-buf` buffers per stream.
`serve-sim` caches completed PNG screenshots for repeat requests.

`simctl boot` returns after the first frame and Indigo input are ready.
Wait for `simctl bootstatus` before driving SpringBoard Home. See
[boot and readiness](docs/configuration.md#boot-and-readiness) for the
separate timeouts and post-Home jobs.

[Waves 5-10](docs/portability-matrix.md#waves-5-10) separated Lavapipe
daemons by default, added swipe timing and stream health counters, and
tested opt-in guest memory merging. The reported single-host smoke run
measured 50.96 active FPS on a cold `lavapipe-1x` boot and 30.39 on a warm
`lavapipe-2x` boot. Repeat with matched boot state before comparing scales.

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
