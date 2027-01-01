<div align="center">

<img src="assets/brand/xsim.svg" width="84" alt="xsim" />

# xsim

**Apple's unmodified iOS Simulator on Linux. Standard simctl interface.**

Run Apple's unmodified iOS Simulator runtime inside a rootless OCI container via StackFlip's Darling forks,
paired with native Linux Metal-on-Vulkan rendering, headless streaming (`serve-sim`), and a zero-copy desktop viewer.

[![License: MIT / Apache-2.0](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-blue)](LICENSE-MIT)
[![Platform: Linux x86_64](https://img.shields.io/badge/Platform-Linux%20x86__64-informational)](#host-requirements)
[![Status: Developer Preview](https://img.shields.io/badge/Status-Developer%20Preview-orange)](docs/roadmap.md)
[![Docs: xtoolbox.dev](https://img.shields.io/badge/Docs-xtoolbox.dev-0f172a)](https://xtoolbox.dev)
[![Discord](https://img.shields.io/badge/Discord-Join%20Community-5865F2?logo=discord&logoColor=white)](https://discord.gg/DMDtXZbm6T)

[Install](#install) · [Quick Start](#quick-start) · [Requirements](#host-requirements) · [Architecture](#architecture--licensing) · [Docs](https://xtoolbox.dev) · [Discord](https://discord.gg/DMDtXZbm6T)

</div>

## Install

**Before downloading an Apple simulator runtime**, check the [preparation requirements](docs/runtime-preparation.md).
For iOS 26.5, use a universal simulator DMG. An image built from this tree needs
no Xcode. The current preview image still requires a universal Xcode archive.
The image built from this tree generates the signature catalog offline from
the runtime. The current preview image still requires a separate matching catalog.

The recommended way to install and manage `xsim` (alongside its digest-pinned OCI runtime image and Apple Simulator runtime setup) is via [`xtoolbox`](https://github.com/StackFlip/xtoolbox) on the Nightly channel:

```sh
curl -fsSL https://xtoolbox.dev/install.sh | XTOOLBOX_CHANNEL=nightly sh
xtoolbox doctor
```

To build `xsim` from source instead (requires Rust, Python 3, LLVM 21, and the OCI runtime image):

```sh
cargo build --release --workspace
export PATH="$PWD/target/release:$PATH"
xsim doctor
xsim setup --persist --pull
```

For local runtime preparation on Ubuntu 24.04, install LLVM 21 from the LLVM Project archive. The builder and runtime images install these tools automatically. Use a fresh build directory when switching compilers so CMake selects the new toolchain.

```sh
sudo install -m 0644 oci/llvm21.sources /etc/apt/sources.list.d/llvm21.sources
sudo apt-get update
sudo apt-get install clang-21 lld-21 llvm-21 libclang-rt-21-dev
export PATH="/usr/lib/llvm-21/bin:$PATH"
```

## Quick Start

After [adding a prepared runtime or staging the required inputs](docs/runtime-preparation.md), drive devices with standard `simctl` commands.

```sh
udid=$(xsim simctl create "Demo" "iPhone 17e" com.apple.CoreSimulator.SimRuntime.iOS-26-5)
xsim simctl boot "$udid"
xsim simctl bootstatus "$udid"
xsim simctl install "$udid" ./App.app
xsim simctl launch "$udid" com.example.app
xsim simctl io "$udid" screenshot home.png
xsim simctl a11y snapshot "$udid" --json
```

Open the native Vulkan desktop viewer (auto-discovers a single booted simulator, or accepts `<udid>` / `<name>`, and supports `30`, `60`, and `120` FPS tiers):

```sh
xsim viewer
```

### Smoother animations at 120 Hz

A simulator refreshes at 60 Hz on every device, also on an iPhone Pro with a ProMotion screen. Apple's simulator on a Mac does the same. For smoother scrolling, or to test 120 Hz animations, ask for the higher rate when you boot the device:

```sh
XSIM_REFRESH_CENTIHZ=12000 xsim simctl boot "$udid"
xsim viewer --fps-tier 120
```

The value is in hundredths of a hertz, from `3000` (30 Hz) to `12000` (120 Hz), and stays until you shut the simulator down. 120 Hz needs more of your graphics card and processor. To make it your default, export the variable in your shell. See [all display settings](docs/configuration.md#rendering-sharing-and-ksm).

`simctl install` accepts unencrypted `.app`, `.ipa`, `.zip`, and single-app `.xcarchive` inputs. You can also pass an HTTPS archive URL. Downloads have a 512 MiB limit, a 120-second deadline and up to three redirects. Plain HTTP is limited to loopback test servers.

### Screenshots and documents

```sh
xsim simctl io diff before.png after.png --out changes.png --threshold 0.5 --json
xsim simctl io addfile "$udid" notes.txt report.pdf
```

The offline comparison counts pixels with any RGBA8 channel change and highlights them in magenta. The default threshold is zero percent. A difference above the threshold returns exit code 1 and still prints the report. The bounding box uses a top-left origin and is null for identical images.

Document imports use the Files app’s registered local storage group. Boot the device first so iOS can register the group. Imports reject symlinks and existing filenames. Each file is published individually.

For headless automation and coding agents, `xsim` also provides `simctl xctest run`, `serve-sim` (H.264 / MJPEG streaming + WebSocket input), and 50 `xsim rpc` / `xsim mcp` methods over stdio. `xsim mcp setup` registers these tools with Claude Code, Codex and Antigravity.

`xsim simctl list devicetypes` shows installed CoreSimulator profiles. xsim offers every iPhone and iPad that runs iOS 26: from the iPhone 11 to the iPhone 17 family and the iPhone Air, and from the iPad Pro of 2018 to the iPad Pro with M5. Pass the name or identifier to `create`. The guest reads the selected profile’s native dimensions, scale and model identifier.

Wait for `simctl bootstatus` before driving SpringBoard Home; `simctl boot` returns as soon as the first frame and input path are ready.

## Host Requirements

| Resource | Requirement |
| --- | --- |
| **Linux OS & CPU** | `x86_64` Linux is verified for iOS 26.5. Live `arm64` qualification is pending. |
| **Disk Space** | At least 40 GB free (~8 GB DMG, ~24 GB prepared runtime, ~8 GB cache; prep checks 20 GiB free). |
| **Memory** | At least 8 GB RAM (16 GB+ recommended for multiple devices, SwiftUI, or WebKit). |
| **Container Engine** | Rootless Podman (default) or Docker accessible as a non-root user. |
| **GPU & Display** | Hardware Vulkan 1.3 ICD recommended; Mesa Lavapipe provides CPU rendering for headless and CI runs. |

## Architecture & Licensing

`xsim` splits guest execution from host graphics and control across a clean boundary:

- **Host components (`MIT OR Apache-2.0`):** `xsim-core`, `xsim-simctl`, `xsim-runtime`, `xsim-serve`, `xsim-viewer`, and `xsim-cli` handle the Apple `simctl` contract, OCI container lifecycle (`Podman` / `Docker`), streaming (`serve-sim`), and the zero-copy `winit + ash` Vulkan viewport.
- **Host GPU daemon (`LGPL-3.0-or-later OR GPL-2.0-or-later`):** `xsim-gpud` owns Metal-on-Vulkan translation, IOSurface sharing (`dma-buf` / `memfd`), and frame presentation.
- **Guest runtime forks (`GPL-3.0`):** StackFlip's open-source Darling forks (`darling`, `darlingserver`, `darling-xnu`, `darling-dyld`, pinned in [`pins/forks.toml`](pins/forks.toml)) run inside the OCI container.
- **Zero redistribution or mutation of Apple files:** `xsim` never bundles, mirrors, patches, or re-signs Apple's Xcode or iOS Simulator runtimes. You bring unmodified official Apple archives.

## Documentation & Community

Open pull requests against `develop`. Releases are tagged on `main`.
See the [release guide](docs/releasing.md#branches-and-release-notes) and
[release notes](https://github.com/StackFlip/xsim/releases).

- [Portability Matrix](docs/portability-matrix.md): verified Linux hosts, container engines, and iOS 26.5 coverage.
- [Configuration](docs/configuration.md): CI profiles, memory limits, GPU sharing, readiness timeouts, and streaming options.
- [Parity Notes](docs/PARITY.md): accessibility snapshots, XCTest coverage, and repeatable probes.
- [Roadmap](docs/roadmap.md): current milestones, open items, and release tracking.
- [xtoolbox.dev](https://xtoolbox.dev): full StackFlip iOS toolchain guides and reference docs.
- [Discord Community](https://discord.gg/DMDtXZbm6T): questions, bug reports, and nightly preview feedback.

Run `just check` from the repository root to execute the offline Rust and Python verification suite.
