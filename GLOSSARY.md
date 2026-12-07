# xsim Glossary

Canonical terms for the `xsim` codebase and documentation.

| Canonical Term | Definition | Avoid |
| --- | --- | --- |
| **`xsim`** | StackFlip's clean-product Linux iOS Simulator host + runtime orchestrator. | "xsim-linux", "the lab scripts" |
| **`xsim-gpud`** | Host-native unified GPU/display daemon (LGPL/GPL boundary) owning Metal-on-Vulkan (`metal2vulkan`), IOSurface (`dma-buf`/`memfd`), and SFB frame production. | "metal-sim-server", "metal-vulkan-host" |
| **`serve-sim`** | Headless H.264/MJPEG video + binary WebSocket input server inside `xsim` used by T3 Code's Device panel and remote viewers. | "xvfb relay", "screenshot poller" |
| **`xsim-viewer`** | Minimal host desktop viewport (`winit` + `ash` Vulkan) importing `dma-buf` frames zero-copy from `xsim-gpud`. (Note: the standalone setup GUI belongs to `xtoolbox` in GPUI.) | "Qt bridge", "GPUI viewport" |
| **OCI Runtime Container** | Upstream rootless Podman (default) or Docker container executing Darling (`mldr`, `darlingserver`, `launchd_sim`, and iOS processes) over the same signed OCI image, connected to host `xsim-gpud` via bind-mounted Unix sockets + `memfd`/`SCM_RIGHTS`. | "custom bwrap/userns runtime", "in-container GPU" |
| **Apple Artifact Store** | Shared content-addressed store passed via `XSIM_APPLE_STORE`, `XSIM_RUNTIMES_DIR`, and `XSIM_STATE_DIR` (from `xtoolbox` ADR-001). | "extracted DMG folder", `/mnt/DATA` |
| **Two-Tier Boot** | Tier A: optimized true cold/warm `launchd_sim` boot (`<= 20 s`); Tier B: optional standby/snapshot resume (`<= 5 s`). | "8-minute boot", "ad-hoc container sleep" |
| **3-Tier Compatibility Contract** | Tier 1 (release-blocking 100%), Tier 2 (v1.x target frameworks), Tier 3 (truthful unsupported per Rule 2), enforced by the **Refusal Ledger**. | "silent fallback", "fake success" |
| **Refusal Ledger** | Structured record of every unsupported syscall/selector/API encountered at runtime or static scan; zero unexpected Tier 1/2 refusals allowed at v1.0. | "ignored error" |
