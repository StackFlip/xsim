---
status: accepted
date: 2026-12-07
owner-approved: true
---

# ADR-0003: Unified `xsim-gpud`, headless `serve-sim`, and `winit + ash` viewport

## Context

Step 6g frame attribution in `xsim-linux` measured `279.19 ms` median frame interval
(`273.20 ms` active / `3.66 fps`) on NVIDIA Vulkan because `167.88 ms/frame` (`61.4%`)
went into synchronous SFB frame SHA-256 + `11.7 MiB` Unix socket copies, and
`38.92 ms/frame` (`14.2%`) went into synchronous GPU-to-CPU IOSurface readback plus
blocking `wait_until_completed()`.

## Decisions

1. **Unified host daemon (`xsim-gpud`):** Consolidate `metal2vulkan` execution,
   IOSurface memory backing, SFB composition hooks, and frame publication inside one
   host daemon (`xsim-gpud`) with an async Vulkan queue and `VK_KHR_timeline_semaphore`
   pipelining. Eliminate synchronous `wait_until_completed()` and SHA-256 logging
   from the hot presentation path.
2. **Zero-copy `dma-buf` + `lavapipe` `memfd` fallback:** Allocate shareable IOSurface
   backings as `dma-buf`-exportable `VkImage`s on hardware GPUs (NVIDIA/Mesa) and
   page-aligned `memfd` buffers on software Vulkan (`lavapipe`), eliminating the
   `11.7 MiB`/frame CPU copy.
3. **100% headless-first `serve-sim`:** `xsim` always supports headless operation
   exposing AVCC H.264 / MJPEG video and binary WebSocket HID input for T3 Code's
   Device panel and `simctl io` capture without requiring a GUI window.
4. **Bare `winit + ash` for `xsim`'s desktop viewport (zero Qt):** `xsim-viewer`
   uses `winit` and `ash` (raw Vulkan) to import `dma-buf` `VkImage` FDs directly
   onto a Wayland/X11 swapchain at `30` bare / `60` expected / `120 fps` stretch.
5. **GPUI belongs to `xtoolbox`, not `xsim`:** Rich setup, updater, and component
   management UI belongs to the separate `xtoolbox` desktop manager application
   using **GPUI** post-v1, while `xsim-viewer` stays a lean zero-copy display viewport.

## Consequences

- Eliminates Qt6 runtime dependencies and CPU frame-copy overhead.
- Lets `serve-sim` and `xsim-viewer` attach/detach independently to any booted
  simulator session.
