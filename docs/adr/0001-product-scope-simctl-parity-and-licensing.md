---
status: accepted
date: 2026-12-07
owner-approved: true
---

# ADR-0001: Product scope, Apple `simctl` parity, and license isolation

## Context

`xsim` graduated from the `xsim-linux` incubation labs after proving real iOS 26.5
boot, Metal-on-Vulkan rendering, `17/17` bundled apps, Layer 0–2 networking, Apple
Maps textured 3D globe, and live MobileSafari web rendering (`stackflip.dev`).
Shipping `xsim` as part of StackFlip's joint v1.0 release alongside MIT-licensed
`xtoolbox` requires a clean Rust product architecture with explicit CLI and license
boundaries.

## Decisions

1. **Apple `xcrun simctl` CLI parity (matching `xtoolbox` ADR-0001):** `xsim` does not
   invent proprietary lifecycle verbs. `xsim simctl ...` matches macOS `xcrun simctl`
   subcommands, flags, exit codes, and JSON schemas (`list devices --json`, `boot`,
   `shutdown`, `spawn`, `io`, `openurl`, `launch`), validated against recorded macOS
   fixtures.
2. **Three-seam `xtoolbox` integration:** Environment inputs come strictly through
   `XSIM_APPLE_STORE`, `XSIM_RUNTIMES_DIR`, and `XSIM_STATE_DIR` with standard XDG
   fallbacks. Zero coupling to development containers or `/mnt/DATA` cache paths.
3. **Strict license separation inside one workspace:**
   - `MIT OR Apache-2.0`: `xsim-core`, `xsim-simctl`, `xsim-runtime`, `xsim-serve`,
     `xsim-viewer`, and `xsim-cli`.
   - `LGPL-3.0-or-later OR GPL-2.0-or-later`: `crates/xsim-gpud` alone, which links
     `metal2vulkan` as a separate host daemon process over IPC.
   - `GPL-3.0`: isolated strictly in the 8 separate StackFlip fork repositories
     ([pins/forks.toml](../../pins/forks.toml)) built into the runtime container.
4. **C interposition adapters remain in `xsim`:** Post-v1 M2 folding into Darling
   forks stays deferred; `xsim` ships the clean source-built adapters alongside the
   pinned fork tags (`xsim-wave6.27e`).

## Consequences

- `xsim` CLI, runtime orchestrator, streaming server, and `winit + ash` viewer
  stay permissive `MIT OR Apache-2.0` with zero GPL linkage into `xtoolbox`.
- `xsim-gpud` executes as a standalone process communicating over versioned Unix
  sockets and kernel file descriptors (`dma-buf` / `memfd`).
