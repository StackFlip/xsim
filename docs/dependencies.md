# Dependency Allowlist

Every external crate `xsim` depends on earns its row here ([docs/STYLE.md](STYLE.md)).
Keep the transitive tree minimal and respect crate-level license boundaries
([ADR-001](adr/0001-product-scope-simctl-parity-and-licensing.md)).

## Workspace Runtime Dependencies (MIT / Apache-2.0)

| Crate | Pulled in by | Why |
| --- | --- | --- |
| `serde` `=1.0.229` (`derive`) | `xsim-core`, `xsim-simctl`, `xsim-runtime`, `xsim-serve`, `xsim-viewer`, `xsim-gpud`, `xsim-cli` | Structured serialization for `pins/forks.toml`, `adapters/MANIFEST.toml`, `simctl --json`, refusal ledger, and config structs. |
| `serde_json` `=1.0.154` | `xsim-simctl`, `xsim-cli` | Deterministic JSON parsing and output matching macOS `xcrun simctl` schemas and CLI diagnostics. |
| `sha2` `=0.10.9` | `xsim-core` | Pure-Rust streaming SHA-256 verification for `adapters/MANIFEST.toml` and staged container artifacts. |
| `toml` `=1.1.2` | `xsim-core` | Reading and validating [pins/forks.toml](../pins/forks.toml), [adapters/MANIFEST.toml](../adapters/MANIFEST.toml), and runtime manifests. |

## Planned Dependencies (Future Stage 4.1c–4.4 Milestones)

- **Stage 4.1c (`xsim-runtime`):** container/process supervision and APFS mount orchestration (`rustix` for safe POSIX FD/socket handling).
- **Stage 4.2 (`xsim-gpud`, LGPL/GPL isolated):** `metal2vulkan` + `ash` Vulkan 1.3 + `dma-buf`/`memfd` FD export.
- **Stage 4.2 (`xsim-viewer`, MIT/Apache-2.0):** `winit` + `ash` zero-copy Vulkan swapchain presentation (zero Qt dependency).
- **Stage 4.2 (`xsim-serve`, MIT/Apache-2.0):** lightweight HTTP + WebSocket endpoint for AVCC H.264 / MJPEG streaming and binary touch/key input.
