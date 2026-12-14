---
status: accepted
date: 2026-12-07
owner-approved: true
---

# ADR-0002: Host-native GPU/display and upstream OCI container engines

## Context

In `xsim-linux` labs, Metal rendering, IOSurface/SFB daemons, Xvfb, and Qt all
co-existed inside container setups, complicating GPU driver passthrough and desktop
integration. For product v1.0, users run unprivileged Linux desktops across NVIDIA,
AMD/Intel Mesa, and CPU `lavapipe` setups without requiring privileged container GPU
passthrough — and without maintaining a bespoke `userns`/`bwrap` sandbox runtime.

## Decisions

1. **No custom container runtime (upstream OCI engines only):** `xsim` does not build
   or maintain a custom `userns`/`bwrap` sandbox runtime, avoiding container-isolation
   security and CVE maintenance surface. Guest execution delegates strictly to
   upstream OCI engines.
2. **Podman default + Docker first-class option:** Rootless Podman is the default
   engine, and `xsim-runtime` abstracts container invocation behind a small
   `ContainerEngine` (`Podman` | `Docker`) running the same signed OCI image while
   handling engine-specific UID and bind-mount flags (`--userns=keep-id` + `:rw,Z` for
   Podman; `--user <uid>:<gid>` + `:rw` for Docker). Inside the container, Darling runs
   `darlingserver`, `mldr`, `launchd_sim`, and unmodified Apple simulator processes
   backed by a read-only `apfs-fuse` runtime mount and writable prefix overlay.
3. **Onboarding, persistence, and 1-click GPUI Toolbox UX:**
   - If `podman` is present, default to `podman`.
   - Else if `docker` is detected (verified reachable via `docker info`), prompt the
     user to use `docker` or install `podman`.
   - Else prompt to install `podman` via the distro package manager (`sudo` in
     `xtoolbox setup` CLI; 1-click via `pkexec` / PolicyKit in the planned
     JetBrains-Toolbox-style GPUI `xtoolbox` desktop app; `podman | docker.io`
     dependencies in future `.deb`/`.rpm`/AUR packages).
   - Persist the chosen engine (`podman` | `docker`) in config, and support an
     explicit `--engine podman|docker` override for CI and headless automation.
4. **Host-native GPU and display daemons:** `xsim-gpud`, headless `serve-sim`, and
   optional `xsim-viewer` run directly on the host OS. Neither Podman nor Docker
   receives GPU device-node passthrough or an Xvfb server.
5. **Socket + FD transport bridge:** The OCI runtime container bind-mounts a
   per-session directory carrying Unix sockets for Metal, IOSurface, SFB, HID, and
   DNS, passing shared-memory handles via `memfd` and `SCM_RIGHTS`.
6. **8-fork upstream model:** StackFlip maintains all 7 modified Darling forks
   (`darling`, `darlingserver`, `darling-xnu`, `darling-dyld`, `darling-libkqueue`,
   `darling-libplatform`, `darling-libpthread`) plus `apfs-fuse` in sibling StackFlip fork repositories.
   `darling/.gitmodules` uses relative URLs for those 6 modified submodules and points
   the ~143 unmodified submodules to `https://github.com/darlinghq/<repo>.git`.

## Consequences

- Zero custom container-isolation CVE surface, zero GPU device permissions inside the
  container, and no Xvfb server anywhere.
- Users with existing Docker setups work out of the box alongside Podman-by-default
  installations, over the exact same signed OCI image.
- Reproducible container builds track exact `xsim-wave6.27e` commits via `pins/forks.toml`.
