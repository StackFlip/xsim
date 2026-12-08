# xsim Product Roadmap

Status as of **2026-12-08** on local `main` (unpushed). Tracks the Stage 4
clean-product milestones following completion of `xsim-linux` Stage 3 Labs
(`Step 6a–6g`, `17/17` bundled apps, Layer 0–2 networking, Maps textured 3D Earth
globe, live MobileSafari `https://stackflip.dev`, and `Step 6g` frame attribution).

## Milestones

| Milestone | Status | Scope | Next / Exit Criteria |
| --- | --- | --- | --- |
| **4.1a — Sync StackFlip Forks** | **Done** | Sync all 7 modified Darling repos + `apfs-fuse` under `/home/sal/dev/stackflip/` to Wave `6.27e`, rewrite `darling/.gitmodules`, tag `xsim-wave6.27e` (including rootless `darling` `faa9ff03` / `darlingserver` `2fbcc8fe` region-backing & btrfs identity fixes). | Pinned in [pins/forks.toml](../pins/forks.toml). |
| **4.1b — Clean Rust Repo & ADRs** | **Done** | Bootstrap `/home/sal/dev/stackflip/xsim`, accept ADRs `0001`–`0004`, establish TigerStyle Cargo workspace (`7` crates). | `fmt`, `check`, `clippy -D warnings`, and `test` green offline. |
| **4.1c — Adapters, OCI Image & Parity Self-Boot** | **Done** | Migrated all 116 C/ASM/ObjC/H adapters + `uv`/`ty`/`ruff` Python tooling, built clean OCI image `localhost/xsim-runtime:wave6.27e` (`0d7ef0e427161cf4879dbb9a09ebf318b6cb70d979609de66a253e70a9a5bf4f`), and verified unmodified iOS 26.5 `SpringBoard` self-boot + `<= 5 s` Tier-2 standby resume on **both rootless Podman** (`36.50 s` HDD / `42.99 s` NVMe warm boot; `362.51–403.40 ms` standby resume) **and Docker** (`32.17 s` HDD / `64.47 s` NVMe warm boot; `322.18–383.85 ms` standby resume) under software CA. | Beats `56.3 s` lab baseline and clears `<= 5 s` Tier-2 standby budget; shrinking Tier-1 warm boot to `<= 20.0 s` carries into Stage 4.2/4.3 with `xsim-gpud` Metal-on-Vulkan + profiling. |
| **4.2 — `simctl`, `xsim-gpud`, `serve-sim` & `winit + ash` Viewer** | **Next** | Implement Apple `xcrun simctl` parity, unified host `xsim-gpud` (`dma-buf`/`memfd` + async timeline queue), headless `serve-sim`, and bare `winit + ash` zero-copy desktop viewer targeting `30` bare / `60` expected / `120 fps` stretch. | Passes recorded macOS `simctl` parity fixtures and hits `>= 60 fps` expected (`30 fps` bare, `120 fps` stretch) on NVIDIA Vulkan + `lavapipe`. |
| **4.3 — 3-Tier Compatibility & 5-Part Guarantee** | **Todo** | Enforce unified Refusal Ledger (`0` unexpected Tier 1/2 silent refusals), static iOS 26.5 symbol scan, XNU contract suite, `30–50` third-party open-source apps + XCTests, published compat matrix. | `0` unexpected Tier 1/2 refusals across bundled + `30–50` third-party app corpus on GPU + `lavapipe`. |
| **4.4 — Packaging & Multi-FS Portability** | **Todo** | Ship host tarball + signed/pinned OCI digest (`Podman` default / `Docker` option; `podman \| docker.io` distro deps, CLI `sudo` / GPUI `pkexec` setup) + published GPL-3.0 fork source and verify repeatable `ext4` / `xfs` / `btrfs` passes. | Ready for `xtoolbox` Stage 3 wiring. |
| **Stage 5 — Joint v1.0 (`xsim` + `xtoolbox`)** | **Target** | Ship integrated StackFlip Linux iOS toolchain (`install.sh` → `xtool`/Swift → `xtoolbox simctl`/`xsim` → `xtoolbox upload`). | Full Linux developer loop end-to-end. |
