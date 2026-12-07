---
status: accepted
date: 2026-12-07
owner-approved: true
---

# ADR-0004: Two-tier boot budget and 3-Tier compatibility contract

## Context

`xsim-linux` reached a `56.299 s` warm boot (`M10-warm3`), meeting the `<= 60 s`
labs threshold, while a responsive local developer loop expects `10–20 s` startup
and predictable, truthful runtime coverage across third-party apps.

## Decisions

1. **Two-tier boot targets:**
   - **Tier A — Real boot (`<= 20 s` target):** Slim down launchd service graphs,
     batch/async early XPC/Mach startup sequences, keep APFS LRU & uncompressed
     shared cache warm, and prune non-essential boot blocking so fresh cold/warm
     `launchd_sim` boots finish within `10–20 s`.
   - **Tier B — Optional standby/snapshot resume (`<= 5 s` target):** Provide an
     optional fast resume path from a warm standby prefix/state snapshot for rapid
     re-launch workflows, with `--fresh` / erase always running a clean Tier A boot.
2. **3-Tier compatibility contract:**
   - **Tier 1 (Release-blocking 100%):** Core Darwin/Mach/XPC/Metal/WebKit/UIKit/SwiftUI
     engine paths required by Apple's simulator apps and standard third-party apps.
   - **Tier 2 (Targeted v1.x):** Heavier optional media/hardware frameworks tracked
     transparently in the compatibility matrix.
   - **Tier 3 (Truthful unsupported per Rule 2):** Physical-device/macOS-only APIs
     (camera capture hardware, FaceID enclave, BLE, ARKit sensors, APFS clones)
     return exact XNU unsupported errors.
3. **5-Part release guarantee:**
   1. Unified Refusal Ledger (zero unexpected Tier 1/2 silent refusals).
   2. Static iOS 26.5 binary scan covering invoked syscalls/ioctls/IOKit/Metal ops.
   3. Per-op XNU contract unit tests.
   4. `30–50` third-party open-source apps + XCTest corpus passing on GPU Vulkan
      and CPU `lavapipe`.
   5. Published auto-generated compatibility matrix.

## Consequences

- No performance shortcuts sacrifice boot determinism or truthful unsupported codes.
- Every unexpected refusal becomes a tracked regression item before v1.0 release.
