---
status: accepted
date: 2026-12-07
owner-approved: true
---

# ADR-0002: Host-native GPU/display and rootless Podman runtime isolation

## Context

In `xsim-linux` labs, Metal rendering, IOSurface/SFB daemons, Xvfb, and Qt all
co-existed inside container setups, complicating GPU driver passthrough and desktop
integration. For product v1.0, users run rootless Linux desktops across NVIDIA,
AMD/Intel Mesa, and CPU `lavapipe` setups without privileged Docker daemons.

## Decisions

1. **Rootless Podman strictly for Darling/iOS guest execution:** The OCI container
   runs `darlingserver`, `mldr`, `launchd_sim`, and unmodified Apple simulator
   processes (backed by a read-only `apfs-fuse` runtime mount and writable prefix
   overlay).
2. **Host-native GPU and display daemons:** `xsim-gpud`, headless `serve-sim`, and
   optional `xsim-viewer` run directly on the host OS. No container GPU passthrough
   or Xvfb server is needed for Vulkan rendering or desktop presentation.
3. **Socket + FD transport bridge:** The Podman container bind-mounts a per-session
   runtime directory carrying Unix sockets for Metal, IOSurface, SFB, HID, and DNS,
   passing shared-memory handles via `memfd` and `SCM_RIGHTS`.
4. **8-fork upstream model:** StackFlip maintains all 7 modified Darling forks
   (`darling`, `darlingserver`, `darling-xnu`, `darling-dyld`, `darling-libkqueue`,
   `darling-libplatform`, `darling-libpthread`) plus `apfs-fuse` under `/home/sal/dev/stackflip/`.
   `darling/.gitmodules` uses relative URLs for those 6 modified submodules and points
   the ~143 unmodified submodules to `https://github.com/darlinghq/<repo>.git`.

## Consequences

- Zero GPU device-node permissions or root Xvfb needed inside the runtime container.
- Reproducible container builds track exact `xsim-wave6.27e` commits via `pins/forks.toml`.
