# Architecture Decision Records

Each ADR locks one set of foundational choices for clean-product `xsim`:

- [0001](0001-product-scope-simctl-parity-and-licensing.md): product scope, Apple
  `xcrun simctl` parity, 3-seam `xtoolbox` boundary, and MIT/Apache vs LGPL/GPL
  license isolation.
- [0002](0002-host-native-gpud-and-rootless-podman-isolation.md): host-native
  `xsim-gpud` + display vs upstream OCI runtime engines (`Podman` default,
  `Docker` first-class option, no custom `userns`/`bwrap` runtime), plus
  onboarding (`pkexec` GPUI / `sudo` CLI) and 8-fork source ownership.
- [0003](0003-zero-copy-display-winit-ash-and-serve-sim.md): unified `xsim-gpud`,
  headless-first `serve-sim`, bare `winit + ash` zero-copy `dma-buf` viewport for
  `xsim`, and reserving GPUI for the `xtoolbox` manager GUI.
- [0004](0004-two-tier-boot-and-three-tier-compatibility-contract.md): two-tier
  boot target (`<= 20 s` real `launchd_sim` boot + `<= 5 s` standby resume) and
  3-Tier compatibility contract / 5-Part release guarantee.
- [0005](0005-simulator-without-xcode.md): replace the six parts that come from
  Xcode with our own code, one at a time (proposed).
