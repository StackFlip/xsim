# Dependency Allowlist

Every external crate `xsim` depends on earns its row here ([docs/STYLE.md](STYLE.md)).
Keep the transitive tree minimal and respect crate-level license boundaries
([ADR-001](adr/0001-product-scope-simctl-parity-and-licensing.md)).

## Offline catalog generation in the preparation image

The copyright holder authorized the two archived StackFlip sources
`tools/signature_catalog.py` and `tools/validate_apple_software_signing_v2.py`
at revision `311f75f316a62e7eea7767c13d4841645cda1494` under
`MIT OR Apache-2.0` for xsim. Their adaptations live in
[`xsim_catalog`](../xsim_catalog/). Building and using the image requires
no archive checkout. The image carries the root digest only.

The Ubuntu 24.04 image supplies `python3-cryptography`. The image probe and
generator enforce the validator policy versions of cryptography 41.0.7 and
OpenSSL 3.0.13 (30 Jan 2024). These bindings are used only in the preparation
image. Review the policy before changing either version.

## Workspace Runtime Dependencies (MIT / Apache-2.0)

| Crate | Pulled in by | License | Role |
| --- | --- | --- | --- |
| `ab_glyph` `=0.2.32` | `xsim-cli` | `Apache-2.0` | Rasterize local TrueType labels for the optional gateway controls. |
| `tiny-skia` `=0.11.4` | `xsim-cli` | `BSD-3-Clause` | Draw antialiased glyphs and panels on private video layers. |
| `flate2` `=1.1.11`, `tar` `=0.4.46` | `xsim-simctl` | `MIT OR Apache-2.0` | Streaming gzip and tar install inputs. |
| `zip` `=8.6.0` | `xsim-simctl` | `MIT` | IPA and ZIP member inspection and extraction with deflate. |
| `ureq` `=3.4.0`, `url` `=2.5.9` | `xsim-simctl` | `MIT OR Apache-2.0` | HTTPS installs with rustls and explicit redirect validation. |
| `rusqlite` `=0.37.0` | `xsim-simctl` | `MIT` | Offline certificate writes with bundled public-domain SQLite. |
| `plist` `=1.10.5` | `xsim-simctl` | `MIT` | Binary/XML Info.plist and simulator runtime plist parsing (`simctl`). |
| `png` `=0.18.1` | `xsim-serve`, `xsim-simctl` (Stage I) | `MIT OR Apache-2.0` | Pure-Rust PNG screenshot encoding/decoding (`/screenshot.png`, `simctl io screenshot`, A11y contrast). |
| `ash` `=0.38.0` (`std`, `loaded`) | `xsim-viewer` | `MIT OR Apache-2.0` | Dynamic Vulkan loader & zero-copy swapchain presentation. |
| `ash-window` `=0.13.0` | `xsim-viewer` | `MIT OR Apache-2.0` | WSI Vulkan surface creation over `raw-window-handle`. |
| `raw-window-handle` `=0.6.2` | `xsim-viewer` | `MIT OR Apache-2.0` | Native X11/Wayland surface handle traits. |
| `winit` `=0.30.13` (`rwh_06`, `x11`, `wayland`) | `xsim-viewer` | `Apache-2.0` | Zero-Qt Linux desktop viewport windowing & input events. |
| `libc` `=0.2.191` | `xsim-viewer`, `xsim-gpud`, `xsim-serve` (Stage G) | `MIT OR Apache-2.0` | Linux POSIX FD / `dma-buf` / `dlopen` ABI types (`#[forbid(unsafe_code)]` preserved outside isolated FFI modules). |
| `serde` `=1.0.229` (`derive`) | `xsim-core`, `xsim-simctl`, `xsim-runtime`, `xsim-serve`, `xsim-viewer`, `xsim-gpud`, `xsim-cli` | `MIT OR Apache-2.0` | Structured serialization for `pins/*.toml`, `adapters/MANIFEST.toml`, `simctl --json`, refusal ledger, and config structs. |
| `serde_json` `=1.0.154` | `xsim-simctl`, `xsim-runtime`, `xsim-serve`, `xsim-viewer`, `xsim-cli` | `MIT OR Apache-2.0` | Deterministic JSON parsing and output matching macOS `xcrun simctl` schemas and HTTP/MCP APIs. |
| `sha2` `=0.10.9` (`std`) | `xsim-core`, `xsim-serve`, `xsim-simctl` | `MIT OR Apache-2.0` | Pure-Rust SHA-256 for ad-hoc Mach-O signatures, `adapters/MANIFEST.toml`, staged container artifacts, and RFC 6455 / OAuth2 tokens. |
| `toml` `=1.1.2` | `xsim-core` | `MIT OR Apache-2.0` | Reading and validating [`pins/forks.toml`](../pins/forks.toml), [`pins/oci.toml`](../pins/oci.toml), and [`adapters/MANIFEST.toml`](../adapters/MANIFEST.toml). |
| `rustix` `=1.1.6` | `xsim-runtime`, `xsim-simctl`, `xsim-serve` | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | Home marker notifications, nonblocking dyld page cache probes, descriptor-relative file publication and safe Linux cgroup/flock/process supervision, host page size, input pipes of `simctl spawn`. |
| `signal-hook` `=0.3.18` (no default features) | `xsim-simctl` | `Apache-2.0 OR MIT` | Lets Ctrl-C and termination signals finish the movie of `simctl io recordVideo`, without `unsafe` code of our own. |
| `libloading` `=0.8.9` | `xsim-serve` (Stage G) | `ISC` | Runtime `dlopen` of optional system video/audio codecs (`NVENC`/`VA-API`/`OpenH264`, `libjpeg.so.8`, `libopus.so.0`) isolated inside `codec_ffi/`. |

## Isolated GPU Daemon Dependencies (`LGPL-3.0-or-later OR GPL-2.0-or-later`, `crates/xsim-gpud` only)

| Dependency | Version / Rev | Why |
| --- | --- | --- |
| `metal2vulkan` + `metal2vulkan-runtime` | git rev `d8735b75f08b42544c610bf86999dafd00c3c54d` | Metal-on-Vulkan translation inside isolated `xsim-gpud` process over Unix domain socket + `dma-buf`/`memfd` FD IPC (`ADR-0001`). |
| `ash` | `0.38` (`std`) | Vulkan 1.3 command buffer submission & `dma-buf` memory export inside `xsim-gpud`. |

## Technical References

StackFlip consulted [Developing-Gamer/agent-sim](https://github.com/Developing-Gamer/agent-sim)
(`Apache-2.0`) for design notes on iOS accessibility tree edge cases in
UIKit, SpringBoard and WebKit. The xsim accessibility implementation is original
StackFlip code under `MIT OR Apache-2.0`. No code, CLI conventions or file
conventions were copied.

StackFlip also consulted `agent-sim` (`Apache-2.0`) for `.ipa` Mach-O simulator platform retagging concepts.

## Adapter & Container Source Provenance Rule (Stage H)

- Zero opaque committed Mach-O, ELF, `.S` assembly trampolines, or `.a`/`.dylib` binaries are permitted under [`adapters/`](../adapters/) or [`oci/`](../oci/).
- Every active adapter source is SHA-256 pinned in [`adapters/MANIFEST.toml`](../adapters/MANIFEST.toml) and compiled reproducibly from source at `-O2` via [`oci/build_adapters.py`](../oci/build_adapters.py), emitting `xsim-provenance.json`.
- M2 kernel adapters live cleanly in the 8 GPL/APSL/BSD StackFlip forks pinned in [`pins/forks.toml`](../pins/forks.toml).
