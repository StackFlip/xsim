# xsim Product Roadmap

Status as of **2026-12-07** on local `main` (unpushed). Tracks the Stage 4
clean-product milestones following completion of `xsim-linux` Stage 3 Labs
(`Step 6a–6g`, `17/17` bundled apps, Layer 0–2 networking, Maps textured 3D Earth
globe, live MobileSafari `https://stackflip.dev`, and `Step 6g` frame attribution).

## Milestones

| Milestone | Status | Scope | Next / Exit Criteria |
| --- | --- | --- | --- |
| **4.1a — Sync StackFlip Forks** | **Done** | Sync all 7 modified Darling repos + `apfs-fuse` under `/home/sal/dev/stackflip/` to Wave `6.27e`, rewrite `darling/.gitmodules`, tag `xsim-wave6.27e`. | Pinned in [pins/forks.toml](../pins/forks.toml). |
| **4.1b — Clean Rust Repo & ADRs** | **Done** | Bootstrap `/home/sal/dev/stackflip/xsim`, accept ADRs `0001`–`0004`, establish TigerStyle Cargo workspace (`7` crates). | `fmt`, `check`, `clippy -D warnings`, and `test` green offline. |
| **4.1c — Adapters, OCI Image & 10–20 s Boot** | **Next** | Migrate C interposition/host adapters, build clean signed Darling OCI image from synced forks (`Podman` default / `Docker` first-class), deliver `<= 20 s` real cold/warm `launchd_sim` boot + `<= 5 s` standby resume. | Clean OCI container boot to Home Screen in `<= 20 s` (and `<= 5 s` standby resume). |
| **4.2 — `simctl`, `xsim-gpud`, `serve-sim` & `winit + ash` Viewer** | **Todo** | Implement Apple `xcrun simctl` parity, unified host `xsim-gpud` (`dma-buf`/`memfd` + async timeline queue), headless `serve-sim`, and optional `winit + ash` zero-copy desktop viewer targeting `30` bare / `60` expected / `120 fps` stretch. | Passes recorded macOS `simctl` parity fixtures and hits `>= 60 fps` expected (`30 fps` bare, `120 fps` stretch) on NVIDIA Vulkan + `lavapipe`. |
| **4.3 — 3-Tier Compatibility & 5-Part Guarantee** | **Todo** | Enforce unified Refusal Ledger (`0` unexpected Tier 1/2 silent refusals), static iOS 26.5 symbol scan, XNU contract suite, `30–50` third-party open-source apps + XCTests, published compat matrix. | `0` unexpected Tier 1/2 refusals across bundled + `30–50` third-party app corpus on GPU + `lavapipe`. |
| **4.4 — Packaging & Multi-FS Portability** | **Todo** | Ship host tarball + signed/pinned OCI digest (`Podman` default / `Docker` option; `podman \| docker.io` distro deps, CLI `sudo` / GPUI `pkexec` setup) + published GPL-3.0 fork source and verify repeatable `ext4` / `xfs` / `btrfs` passes. | Ready for `xtoolbox` Stage 3 wiring. |
| **Stage 5 — Joint v1.0 (`xsim` + `xtoolbox`)** | **Target** | Ship integrated StackFlip Linux iOS toolchain (`install.sh` → `xtool`/Swift → `xtoolbox simctl`/`xsim` → `xtoolbox upload`). | Full Linux developer loop end-to-end. |
