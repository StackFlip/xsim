# xsim Style Guide

Adapted from TigerStyle via StackFlip's `xtoolbox` conventions (2026-12-07).

## Priorities

1. **Safety & truthfulness** (never fake kernel/service answers or ship silent failures).
2. **Performance** (protect the `<= 20 s` boot budget and `30 / 60 / 120 fps` display budget).
3. **Developer experience**.

## Control flow & functions

- Keep functions concise and single-purpose (**maximum 70 lines**, enforced by Clippy).
- Keep control flow explicit: prefer bounded loops over recursion or opaque chains.
- Do not embed process globals (`std::env`) inside pure parsing or policy helpers; accept explicit inputs so unit tests remain deterministic and isolated.
- Every crate uses `missing_debug_implementations`, `clippy::pedantic`, `unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`, `indexing_slicing = "deny"`, and `too_many_lines = "deny"` in production code.

## Unsafe & license isolation

- Pure orchestration, CLI, `simctl`, runtime spec, and `serve-sim` crates (`xsim-core`, `xsim-simctl`, `xsim-runtime`, `xsim-serve`, `xsim-cli`) declare `#![forbid(unsafe_code)]`.
- Future Vulkan/dma-buf/FFI interoperability in `xsim-viewer` (`ash` + `winit`) and `xsim-gpud` (`metal2vulkan`) must isolate `unsafe` inside small audited wrapper modules with explicit `// SAFETY:` proofs.
- Keep `MIT OR Apache-2.0` code strictly separated from `LGPL-3.0-or-later OR GPL-2.0-or-later` (`xsim-gpud`) and `GPL-3.0` (`darling` / `apfs-fuse` forks).

## Errors, assertions & limits

- Surface I/O, IPC, container, and Vulkan failures cleanly as structured errors; reserve `assert!` for internal programmer invariants and boundary checks (do not panic in production).
- Name every size, timeout, frame-queue, and boot-budget limit explicitly as a documented constant or typed config field.
- Write negative-space tests alongside happy-path tests for every parser and contract invariant.
