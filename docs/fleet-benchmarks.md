# xsim Stage G Fleet, Multi-GPU & Cross-Arch Benchmarks

Reproducible benchmark report produced by [`runtime/bench_fleet_matrix.py`](../runtime/bench_fleet_matrix.py) on the Linux host.

## Host Environment (`measured_live`)

- **Host Arch:** `x86_64` (`12` CPUs, `31961 MiB` RAM)
- **`/dev/udmabuf`:** `rw` | **DRM render nodes:** `renderD128` (`vendor=0x10de`) | **KSM run:** `1`
- **Vulkan Adapters Verified (`xsim-viewer --headless-bench 60`):**
  - `hardware` (`nvidia`): `NVIDIA GeForce GTX 1660 Ti` (`vendor_id=4318`, `device_id=8593`, `discrete_gpu`) -> **`315.61 FPS`** (`1170x2532`, `190.11 ms`, `readback_verified=true`)
  - `lavapipe`: `llvmpipe (LLVM 20.1.2, 256 bits)` (`vendor_id=65541`, `cpu`) -> **`151.79 FPS`** (`1170x2532`, `395.29 ms`, `readback_verified=true`)
- **Container Runtimes Available:** `podman`, `docker`
- **Runtime `dlopen` Codecs Detected:** `libnvidia-encode.so.1`, `libopenh264.so.7`, `libva.so.2`, `libopus.so.0`, `libjpeg.so.8`
- **Release `ldd` Hygiene (`xsim-serve`, `xsim-viewer`, `xsim-gpud`):** dynamically linked solely against `linux-vdso.so.1`, `libgcc_s.so.1`, `libm.so.6` (`viewer`/`gpud`), `libc.so.6`, and `ld-linux-x86-64.so.2` (`0` external ffmpeg/codec build dependencies).

## Multi-GPU x Multi-Device (1 / 4 / 8) Matrix

Command:

```bash
uv run python runtime/bench_fleet_matrix.py --run-host-bench --bin-dir target/release --frames 60
```

| GPU Backend | Devices | Host HW | Status | Import Cascade | HW Video | Viewer FPS | `xsim-gpud` Multiplex |
| --- | ---: | --- | --- | --- | --- | ---: | --- |
| `nvidia` | 1 | yes | `measured_live_host_components` | `DMABUF_FD -> UDMABUF -> OPAQUE_MEMFD -> HOST_STAGING` | `nvenc` | 315.61 | 1/1 in 0.372 ms (170.53 MiB RSS) |
| `nvidia` | 4 | yes | `measured_live_host_components` | `DMABUF_FD -> UDMABUF -> OPAQUE_MEMFD -> HOST_STAGING` | `nvenc` | 315.61 | 4/4 in 1.065 ms (170.61 MiB RSS) |
| `nvidia` | 8 | yes | `measured_live_host_components` | `DMABUF_FD -> UDMABUF -> OPAQUE_MEMFD -> HOST_STAGING` | `nvenc` | 315.61 | 8/8 in 2.236 ms (170.63 MiB RSS) |
| `radv` | 1 | no | `code_and_unit_qualified_no_local_gpu` | `DMABUF_FD -> UDMABUF -> HOST_CACHED_MEMFD` | `vaapi` | - | - |
| `radv` | 4 | no | `code_and_unit_qualified_no_local_gpu` | `DMABUF_FD -> UDMABUF -> HOST_CACHED_MEMFD` | `vaapi` | - | - |
| `radv` | 8 | no | `code_and_unit_qualified_no_local_gpu` | `DMABUF_FD -> UDMABUF -> HOST_CACHED_MEMFD` | `vaapi` | - | - |
| `anv` | 1 | no | `code_and_unit_qualified_no_local_gpu` | `UDMABUF -> HOST_CACHED_MEMFD (non-coherent import guard)` | `vaapi` | - | - |
| `anv` | 4 | no | `code_and_unit_qualified_no_local_gpu` | `UDMABUF -> HOST_CACHED_MEMFD (non-coherent import guard)` | `vaapi` | - | - |
| `anv` | 8 | no | `code_and_unit_qualified_no_local_gpu` | `UDMABUF -> HOST_CACHED_MEMFD (non-coherent import guard)` | `vaapi` | - | - |
| `lavapipe` | 1 | yes | `measured_live_host_components` | `UDMABUF -> HOST_CACHED_MEMFD` | `openh264_sw` | 151.79 | 1/1 in 0.310 ms (161.00 MiB RSS) |
| `lavapipe` | 4 | yes | `measured_live_host_components` | `UDMABUF -> HOST_CACHED_MEMFD` | `openh264_sw` | 151.79 | 4/4 in 1.124 ms (161.22 MiB RSS) |
| `lavapipe` | 8 | yes | `measured_live_host_components` | `UDMABUF -> HOST_CACHED_MEMFD` | `openh264_sw` | 151.79 | 8/8 in 2.022 ms (161.15 MiB RSS) |

### Key Scaling Takeaways

1. **Shared `xsim-gpud` Multiplexing (`+0.10 MiB` across 8 clients):** One `deviceUUID`-scoped `xsim-gpud` instance serves `1 -> 4 -> 8` concurrent scoped clients (`OP_SET_CLIENT_SCOPE` + `OP_PING`) with flat host Vulkan memory overhead (`170.53 -> 170.63 MiB` RSS on NVIDIA; `161.00 -> 161.15 MiB` RSS on Lavapipe) and sub-`2.3 ms` aggregate handshake time.
2. **Honest GPU Qualification (`RADV` / `ANV`):** Neither AMD nor Intel render nodes are physically attached to the host machine (`renderD128` is `0x10de` NVIDIA only). Vendor-neutral `VK_EXT_external_memory_dma_buf` + `/dev/udmabuf` selection, non-coherent Intel ANV host-cached fallback guards, and per-client VRAM quota enforcement are qualified via unit/protocol tests in `crates/xsim-gpud/` and `crates/xsim-viewer/`, not fabricated hardware numbers.

## In-Process `xsim-serve` Multi-Display, HTTP MCP & H.264 Benchmarks

- **Active Displays:** `2` (`display_ids: [0, 1]`) over `XSSF` v1 + `XSFR[60..64]` routing
- **Audio Pipeline:** `audio_opus_ready: true` (`libopus.so.0` + pure-Rust RFC 3533/7845 `Ogg/Opus` streamer on `GET /audio.opus`)
- **PNG Screenshot (`/screenshot.png?display_id=0`):** `1,317,652` bytes in `8.86 ms`
- **HTTP JSON-RPC 2.0 `POST /mcp` (`tools/list`):** `10` tools returned in `0.49 ms`

| H.264 Codec (`dlopen`, zero `ffmpeg`) | Frames | Resolution | Throughput (FPS) | Elapsed (ms) | AVCC Bytes |
| --- | ---: | --- | ---: | ---: | ---: |
| `nvenc` (`libnvidia-encode.so.1`) | 30 | 384x832 | 120.83 | 248.28 | 831 |
| `openh264` (`libopenh264.so.7`) | 30 | 384x832 | 404.10 | 74.24 | 1839 |

Note: `nvenc` elapsed time includes cold CUDA/NVENC session creation on frame `0`; subsequent hardware-encoded inter-frames stream directly into 4-byte length-prefixed `AVCC` packets without spawning an external process. `vaapi` (`libva.so.2`) returns a truthful unsupported probe on this NVIDIA host (no `nvidia_drv_video.so` VA-API backend installed) and cascades automatically to `openh264`.

## Cross-Arch & Mac vs Linux Comparison

### Architecture Matrix

| Cell | Status | Notes |
| --- | --- | --- |
| `x86_64` host -> `x86_64` iOS `26.5` | `measured_live_host` | Baseline Stage E Podman + NVIDIA GTX 1660 Ti Mobile (`docs/roadmap.md`) + Stage G shared GPU / viewer / serve components |
| `x86_64` host -> `arm64` iOS `27+` | `stage_f_mldr_arm64_jit` | Stage F clean-room `mldr-arm64-jit` tiering + shared host Vulkan/codec crates |
| `aarch64` host -> `arm64` iOS `27+` | `aarch64_cross_compile_green` | All workspace crates cross-compile cleanly on `aarch64-unknown-linux-gnu --offline` |

### Mac vs Linux Reference Baselines

| Target | Warm Boot (s) | Standby Resume (ms) | 60 Hz FPS | 120 Hz FPS | Notes |
| --- | ---: | ---: | ---: | ---: | --- |
| `mac_apple_silicon` | 15.00 | - | 60.00 | 120.00 | macOS CoreSimulator + Metal native host reference (~14-16 s warm boot) |
| `linux_x86_64_stage_e` | 24.90 | 46.96 | 68.51 | 95.38 | Linux Stage E single-device NVIDIA GTX 1660 Ti Podman baseline (`docs/roadmap.md`) |

### Fleet Governance & Live Podman Note

- Fleet isolation (`--userns=keep-id` rootless Podman, non-root `65534:65534` / `cap_drop` / `seccomp` Docker posture, per-device `--memory`/`--cpus`/`--blkio-weight`), `flock` host admission (`supervisor.rs`), warm standby lease pools (`pool.rs`), and cgroup `memory.current` `jetsam` thresholds (`jetsam.rs`) are verified offline via `xsim-runtime` unit/integration tests (`just check`).
- Full multi-container live OCI fleet booting (`--live-fleet`) intentionally requires `--confirm-gpu-lease` and `>= 20 GiB` free disk verification so benchmark automation never contends with active GPU/Podman host leases or persistent simulator devices.
