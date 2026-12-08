# xsim Style Guide

Adapted from TigerStyle via StackFlip's `xtoolbox` conventions (2026-12-08).

## Toolchain & Lints

- Pin the Rust toolchain in `rust-toolchain.toml` (`channel = "1.100.1"`, Edition 2024).
- `[profile.release]` enables `overflow-checks = true`, `panic = "abort"`, `lto = "fat"`, `codegen-units = 1`, and `strip = true`.
- `just rust-check` enforces `cargo fmt --check`, `cargo check --workspace --all-targets --offline`, `cargo clippy --workspace --all-targets --offline -- -D warnings`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items --offline`, and `cargo test --workspace --offline`.

## Priorities

1. **Safety & truthfulness** (never fake kernel/service answers or ship silent failures).
2. **Performance** (protect the `<= 20 s` boot budget and `30 / 60 / 120 fps` display budget).
3. **Developer experience**.

## Control flow & functions

- Keep functions concise and single-purpose with explicit structural bounds configured in `clippy.toml`: **maximum 70 lines** (`too-many-lines-threshold = 70`), **maximum nesting depth 5** (`excessive-nesting-threshold = 5`), **stack frame ceiling 128 KiB** (`stack-size-threshold = 131072`), and **embedded asset ceiling 64 KiB** (`max-include-file-size = 65536`).
- Keep control flow explicit: prefer bounded loops over recursion or opaque chains.
- Do not embed process globals (`std::env::*`, `current_dir`, `set_current_dir`, `temp_dir`, `home_dir`) or `std::process::abort` inside pure parsing or policy helpers (`clippy.toml` `disallowed-methods`). Accept explicit inputs and isolate unavoidable binary/env boundary seams behind `#[expect(clippy::disallowed_methods, reason = "...")]`.
- Workspace lints deny `clippy::all`, `clippy::pedantic`, `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `string_slice`, `todo`, `unimplemented`, `unreachable`, `exit`, `infinite_loop`, `fallible_impl_from`, `let_underscore_must_use`, `too_many_lines`, `print_stdout`, `print_stderr`, `dbg_macro`, `wildcard_dependencies`, `allow_attributes`, and `allow_attributes_without_reason` in production code. Use self-expiring `#[expect(..., reason = "...")]` instead of `#[allow(...)]` whenever a justified exception is required.

## Unsafe & license isolation

- `[workspace.lints.rust]` sets `unsafe_code = "deny"`, `unsafe_op_in_unsafe_fn = "deny"`, `non_ascii_idents = "deny"`, and `unused_must_use = "deny"`.
- Pure orchestration, CLI, `simctl`, runtime spec, `viewer`, and `serve-sim` crates (`xsim-core`, `xsim-simctl`, `xsim-runtime`, `xsim-serve`, `xsim-cli`, `xsim-viewer`), plus `crates/xsim-gpud/src/bin/xsim-gpud.rs` and pure modules (`config`, `wire`, `command_buffer`), declare `#![forbid(unsafe_code)]` / `#[forbid(unsafe_code)]`.
- Narrow FFI/OS modules in `xsim-gpud` (`protocol`, `backend`, `server`) opt in explicitly via `#[expect(unsafe_code, reason = "...")]` on their `mod` declarations, keep at most one unsafe operation per `unsafe {}` block (`multiple_unsafe_ops_per_block = "deny"`), and include a `// SAFETY:` proof (`undocumented_unsafe_blocks = "deny"`).
- Future Vulkan/dma-buf/FFI interoperability in `xsim-viewer` (`ash` + `winit`) must isolate `unsafe` behind the same explicit module boundary discipline.
- Keep `MIT OR Apache-2.0` code strictly separated from `LGPL-3.0-or-later OR GPL-2.0-or-later` (`xsim-gpud`) and `GPL-3.0` (`darling` / `apfs-fuse` forks).

## Errors, assertions & limits

- Surface I/O, IPC, container, and Vulkan failures cleanly as structured errors; reserve `assert!` for internal programmer invariants and boundary checks (do not panic in production).
- Name every size, timeout, frame-queue, and boot-budget limit explicitly as a documented constant or typed config field.
- Write negative-space tests alongside happy-path tests for every parser and contract invariant.
