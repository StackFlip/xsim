---
status: accepted
date: 2026-12-07
revised: 2026-12-11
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

1. **Apple `xcrun simctl` CLI parity and fast container lifecycle helpers (matching `xtoolbox` ADR-0001):**
   `xsim` does not alter Apple's device-lifecycle semantics or JSON schemas. `xsim simctl ...`
   matches macOS `xcrun simctl` subcommands, flags, exit codes, and JSON schemas
   (`list`, `create`, `boot`, `shutdown`, `erase`, `delete`, `spawn`, `io`, `openurl`,
   `launch`, `terminate`, `ui`, `log`, `location`, `push`, `privacy`, `status_bar`,
   `addmedia`), validated against recorded macOS fixtures. For Linux container host
   performance without breaking macOS parity:
   - `simctl create [--no-template]` clones a matching pre-migrated golden template
     when available (`--no-template` opts out cleanly).
   - `simctl shutdown [--standby]` freezes the warm session via cgroups when `--standby`
     is requested; `simctl standby` enters warm standby directly, `simctl prewarm`
     primes warm standby containers, and `simctl template <capture|list|delete>`
     manages golden data templates.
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
4. **M2 kernel adapter folding and reproducible source-built provenance (Stage H):**
   Core XNU/kernel interposition units previously carried under `adapters/kernel/` are
   folded directly into StackFlip's `darling-xnu` (`emulation/xsim/`), `darling`, and
   `darlingserver` forks ([pins/forks.toml](../../pins/forks.toml)), eliminating all
   x86_64-only `.S` trampolines (`anonymous_vm_forward.S`, `metal_host_trampoline.S`)
   and runtime binary delta rewrites in `oci/build_adapters.py`, enabling whole-build
   `-O2`, and supporting both `linux/amd64` and `linux/arm64` targets cleanly. `adapters/`
   retains strictly source-built host/display/networking/interposition adapters verified
   by SHA-256 against [`adapters/MANIFEST.toml`](../../../adapters/MANIFEST.toml) with
   zero opaque committed Mach-O binaries (`xsim-provenance.json`).

## Consequences

- `xsim` CLI, runtime orchestrator, streaming server, and `winit + ash` viewer
  stay permissive `MIT OR Apache-2.0` with zero GPL linkage into `xtoolbox`.
- `xsim-gpud` executes as a standalone process communicating over versioned Unix
  sockets and kernel file descriptors (`dma-buf` / `memfd`).
