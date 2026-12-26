# xsim Linux host, filesystem, engine and CI portability

See [Waves 5-10](#waves-5-10) for the Lavapipe smoke results and guest
memory experiment. The [configuration guide](configuration.md) covers
current defaults and the Wave 11 memory change. The [OCI pin](../pins/oci.toml)
identifies the current image as `localhost/xsim-runtime:v1-dev`. Historical results below retain the image
and host context of each run.

## Linux distribution test matrix

The plan covers 11 VMs and one physical host. Each row tracks a separate
test target. A dash means no result has been recorded for that check.

| Distribution | Architecture | Desktop | Machine | Setup | Boot | App launch | Viewer | Evidence or issue |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Pop!_OS 24.04 LTS | x86_64 | COSMIC (Wayland) | Physical | — | — | — | — | — |
| Ubuntu 26.04 LTS | x86_64 | GNOME | VM | PASS | PASS | PASS | PASS | Ubuntu 26.04.1 LTS, kernel 7.0.0-48-generic, GNOME 50.1 Wayland, Mesa 26.2.4 Lavapipe, Podman 5.7.0 & Docker 29.1.3, candidate host `951d0d4` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); strict audit 0/0/0 (423/378 T3), Settings via a11y tap (93.4% diff), viewer + Indigo input verified |
| Ubuntu 26.04 LTS | arm64 | GNOME | VM | PASS | BLOCKED | BLOCKED | PASS | QEMU TCG on x86_64 (`max,pauth=off,sve=off,sme=off`), Ubuntu 26.04.1 LTS, kernel `7.0.0-30-generic`, glibc 2.43, 4 KiB pages, 48-bit VA, GNOME 50.1 Wayland, AppArmor enforcing, Mesa 26.0.8 Lavapipe, Podman 5.7.0 & Docker 29.1.3; native `aarch64` host binaries (`a14cd16`, `ldd` clean), ARM64 Podman/Docker container smoke, and ARM64 Wayland `xsim viewer` XSFR pattern passed; Cell 2 host probes passed (FP, CRC32, `PROCMAP_QUERY`, SIGRTMIN 34, commpage pre-reserve) with no Ubuntu `fex-emu` package; Boot/App BLOCKED pending `linux/arm64` Darling OCI image (Cell 3) or FEX package (Cell 2) |
| Fedora Workstation | x86_64 | GNOME | VM | PASS | PASS | PASS | PASS | Fedora 45-13, kernel 7.2.11-300.fc45.x86_64, GNOME 51.0 Wayland, SELinux Enforcing (45.23-1.fc45, 0 blocking denials), Mesa 26.2.3 Lavapipe, Podman 6.1.3 & Docker 29.7.2, candidate host `8060657` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); strict audit 0/0/0 (183/160 T3), Settings via a11y tap (93.4% diff), viewer + Indigo input verified |
| Fedora Workstation | arm64 | GNOME | VM | PASS | BLOCKED | BLOCKED | PASS | QEMU TCG on x86_64 (`max,pauth=off,sve=off,sme=off`), Fedora 45 Workstation, kernel `7.2.11-300.fc45.aarch64`, glibc 2.44, 4 KiB pages, 48-bit VA, GNOME 51.0 Wayland, SELinux Enforcing (targeted 45.23, 0 blocking AVCs), Mesa 26.2.3 Lavapipe, Podman 6.1.3 & Docker 29.7.2; Ubuntu-built `aarch64` host tarball (`a14cd16`, `ldd` clean), ARM64 Podman/Docker container smoke, and ARM64 Wayland `xsim viewer` XSFR pattern passed; Cell 2 partial pass — `fex-emu-2604-1.fc45` ran static `x86_64` ELF directly & via `binfmt_misc` with translated `PROCMAP_QUERY` and SIGRTMIN 34, but stock FEX returned `EEXIST` at `0x7fffffe00000` (stack/commpage overlap); Boot/App BLOCKED pending `linux/arm64` Darling OCI image (Cell 3) or FEX loader commpage pre-reserve (Cell 2) |
| Fedora KDE Plasma | x86_64 | KDE Plasma | VM | PASS | PASS | PASS | PASS | Fedora 45-13 KDE Plasma, kernel 7.2.11-300.fc45.x86_64, Plasma 6.8.1 Wayland, SELinux Enforcing (45.23-1.fc45, 0 blocking denials), Mesa 26.2.3 Lavapipe, Podman 6.1.3 & Docker 29.7.2, candidate host `ec9a82b` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); strict audit 0/0/0 (587/164 T3), Calendar/Settings via a11y tap (88.8%/93.4% diff), viewer + Indigo input verified |
| Debian 13 | x86_64 | GNOME | VM | PASS | PASS | PASS | PASS | Debian 13.8, glibc 2.41, GNOME 48.7 Wayland, AppArmor, Mesa 25.0.7 Lavapipe, Podman 5.4.2 & Docker 26.1.5, candidate host `d5efd53` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); stock kernel 6.12.117 failed at `launchd_sim`; passed on official `trixie-backports` 7.2.11 + `vm.mmap_rnd_bits=32` (120 s Home, strict audit 0/0/0, Settings 93.4% diff, viewer + Indigo verified) |
| Linux Mint | x86_64 | Cinnamon | VM | PASS | PASS | PASS | PASS | Linux Mint 27 Adrien, glibc 2.43, kernel 7.0.0-48-generic, Cinnamon 6.8.7 X11, AppArmor enforcing, Mesa 26.2.4 Lavapipe, Podman 5.7.0 & Docker 29.1.3, candidate host `d5efd53` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); Home 144/157 s, Settings via a11y tap (93.4% diff), strict audit 0/0/0 (385/375 T3), X11 viewer + Indigo input verified |
| openSUSE Tumbleweed | x86_64 | KDE Plasma | VM | PASS | PASS | PASS | PASS | openSUSE Tumbleweed 20261216, glibc 2.44, kernel 7.3.8-1-default (`vm.mmap_rnd_bits=28`), Btrfs + 10 GiB swap, KDE Plasma 6.8.4 Wayland, SELinux Enforcing (0 AVC denials), Mesa 26.2.8 Lavapipe, Docker 29.9.2-ce & Podman 6.2.1, candidate host `d5efd53` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); Docker passed first try (205 s Home, Settings 93.4% diff, strict audit 0/0/0, 176 T3, viewer + Indigo verified); stock rootless Podman blocked by vendor `Delegate=` drop-in and `runc`, passed intermittently (1/20 trials; 174 s Home, 0/0/0, 315 T3) after enabling user cgroup delegation + `crun` 1.31 |
| EndeavourOS | x86_64 | KDE Plasma | VM | PASS | PASS | PASS | PASS | EndeavourOS Titan Nova 2026.08.15, glibc 2.44, kernel 7.1.8-arch1-3 (`vm.mmap_rnd_bits=28`, host THP `[always]`), ext4 + 8 GiB swapfile, KDE Plasma 6.7.4 Wayland, Mesa 26.1.7 Lavapipe, Docker 29.7.2 & Podman 6.1.0, candidate host `dfa28bd` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); `dfa28bd` eliminated THP bloat (`anon_thp=0`, `oom_kill=0`); Docker passed full suite (214 s Home, Settings 93.6% diff, 15/17 a11y, strict audit 0/0/0, 171 T3, viewer + Indigo verified); Podman booted (249 s), rendered Settings (93.4% diff) and viewer + Indigo with 0 OOM kills, but failed strict audit (1 intermittent `SpringBoard` SIGSEGV, 167 T3) and Settings a11y timeout |
| Omarchy | x86_64 | Hyprland | VM | PASS | PASS | PASS | PASS | Omarchy 4.6.1, glibc 2.44, kernel `7.3.6-17-omarchy` (`vm.mmap_rnd_bits=28`, THP `madvise`), LUKS2/Btrfs + 5.8 GiB zram + 8 GiB swapfile, Hyprland 0.57.2 Wayland, Mesa 26.3.1 Lavapipe, Podman 6.2.1 & Docker 29.10.1, candidate host `dfa28bd` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); both engines `anon_thp=0`, `oom_kill=0`, native Hyprland tiling Wayland viewer (1256x750, centered 326x706 portrait) + Indigo input verified; Podman passed full suite (252 s Home, Settings 93.4% diff, 15/17 a11y, strict audit 0/0/0, 217 T3); Docker rendered Home (265 s) & Settings (93.4% diff, 15/17 a11y) but failed strict audit (1 intermittent `libswiftCore` SIGSEGV, 186 T3) |
| CachyOS | x86_64 | KDE Plasma | VM | PASS | PASS | PASS | PASS | CachyOS 2026.11.23, glibc 2.44, kernel `7.3.9-1-cachyos` (`vm.mmap_rnd_bits=28`, host THP `[always]`), Btrfs + 11.7 GiB zram, Plasma 6.8.4 Wayland, Mesa 26.3.2 Lavapipe, Docker 29.10.2 & Podman 6.2.1, candidate host `dfa28bd` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); both engines `anon_thp=0` & `oom_kill=0`; Docker passed first try (193 s Home, Settings 93.4% diff, 15/17 a11y, strict audit 0/0/0, 176 T3, viewer + Indigo verified); Podman booted (206 s), passed strict audit (0/0/694) & viewer + Indigo, but failed app render (0/3; `ananicy-cpp` ran Podman at nice 10 vs Docker nice 0) |
| CachyOS (`linux-cachyos-eac`) | x86_64 | KDE Plasma | VM | PASS | PASS | PASS | PASS | CachyOS EAC v2 overlay on `cachyos-x64`, kernel `7.3.9-1-cachyos-eac`, UEFI Secure Boot + CachyOS EAC CA, TPM 2.0, Intel VT-d IOMMU, `lockdown=integrity`, BPF LSM (`eac-status` 21/21 checks passed), Plasma Wayland, candidate host `dfa28bd` + OCI `7eee135cdcb0`, shared ro prepared iOS 26.5 (23F77); `anon_thp=0` & `oom_kill=0`; no EAC/lockdown/Secure Boot blocker in xsim; Docker trial 1 booted (236 s), rendered Settings (93.4% diff, 15/17 a11y) & viewer + Indigo with 1 intermittent Spotlight `SIGABRT` (1/0/202), trial 2 passed strict audit (0/0/619) & viewer + Indigo but hit 8 GiB swap during app render; Podman timed out during startup (0/2; `ananicy-cpp` nice 10) |

Record `PASS`, `FAIL` or `BLOCKED` for each check. Link the run or issue
with the exact distribution release, desktop session, xsim build, container
engine and Vulkan driver.

- **Setup** — Install xsim and confirm `xsim doctor` passes (or candidate image checks pass while `pins/oci.toml` remains unchanged).
- **Boot** — Create a device, boot it and wait for `simctl bootstatus` to succeed.
- **App launch** — Launch a sample app and verify its rendered frame.
- **Viewer** — Open `xsim viewer` and confirm the display responds to input.

- **Tested Live Binary:** Extracted `xsim` from release host tarball `xsim-0.1.0-dev-linux-x86_64.tar.gz` (`version = 0.1.0-dev`, `milestone = xsim-wave6.27e`)
- The four filesystem runs used `localhost/xsim-runtime:wave6.27e` with image ID `48b4b90b2b6642ea0f4fe5d5195bdc1c2ace95c168096d276d22bc89ad6487a6`.
- **Runner:** [`runtime/run_multifs_matrix.py`](../runtime/run_multifs_matrix.py) (`schema = xsim-multifs-portability-v1`, GPU backend `hardware`, sample app `kingfisher` / `dev.stackflip.corpus.kingfisher`)

### Waiting for a VM check

When a command produces the result directly, wait for its exit status. If a
viewer check needs input before the command can finish, wait for the first
of two events in the guest. The viewer can become ready, or the trial can
end first. Run the wait once over the existing guest connection so each
poll is a local filesystem check.

For a harness that publishes files atomically, set `ready` and `result` to
paths in a fresh directory for this trial. Set `remaining` to the positive
number of seconds left in the trial budget. Run this in the guest.

```sh
python3 - "${remaining:?}" "${ready:?}" "${result:?}" <<'PY'
import math
from pathlib import Path
import sys
import time

budget = float(sys.argv[1])
if not math.isfinite(budget) or budget <= 0:
    sys.exit(124)
deadline = time.monotonic() + budget
ready, result = map(Path, sys.argv[2:])
while time.monotonic() < deadline:
    if result.is_file():
        sys.exit(2)
    if ready.is_file():
        sys.exit(0)
    time.sleep(max(0, min(0.1, deadline - time.monotonic())))
sys.exit(124)
PY
```

Exit 0 means input can proceed. On exit 2, inspect the final result before
sending any input. Exit 124 means the budget expired. Treat any other
failure as a harness error. A marker alone cannot establish that a trial
passed. Continue to verify Home with `simctl bootstatus` and check the
rendered frame and viewer input.

## Live 4-Cell Verification Matrix (`all_passed: true`)

Every cell executes: `simctl create` -> cold boot + Home settlement (`1170x2532` `frames.shm`) -> third-party `kingfisher` install & launch + rendered-frame check -> warm reboot + Home settlement -> `xsim compat audit --strict` (`fatal=0, tier1=0, tier2=0`) -> `simctl delete` clean directory teardown. Backing kernel filesystem type is verified before boot from `/proc/self/mountinfo`.

| Cell | Kernel FS | Engine | Cold Boot | Warm Boot | Home Screen (`nonblack` / `luma`) | App (`kingfisher`) | Strict Audit (`logs` / `fatal` / `T1` / `T2` / `T3`) | Teardown Clean |
| --- | --- | --- | ---: | ---: | --- | --- | --- | --- |
| `btrfs-podman` | `btrfs` | `podman` | `8074.53 ms` | `10825.33 ms` | PASS (`0.3553` / `63.97`) | PASS (`MAD 117.25`, `nb 1.0`) | PASS (`39` / `0` / `0` / `0` / `93`) | PASS (`true`) |
| `btrfs-docker` | `btrfs` | `docker` | `8106.20 ms` | `6215.44 ms` | PASS (`0.3553` / `64.52`) | PASS (`MAD 118.02`, `nb 1.0`) | PASS (`27` / `0` / `0` / `0` / `81`) | PASS (`true`) |
| `ext4-podman` | `ext4` | `podman` | `7521.84 ms` | `6036.71 ms` | PASS (`0.3551` / `65.49`) | PASS (`MAD 82.34`, `nb 1.0`) | PASS (`39` / `0` / `0` / `0` / `167`) | PASS (`true`) |
| `xfs-podman` | `xfs` (`ftype=1` via `udisksctl`) | `podman` | `7185.32 ms` | `6005.30 ms` | PASS (`0.3553` / `65.09`) | PASS (`MAD 117.83`, `nb 1.0`) | PASS (`39` / `0` / `0` / `0` / `74`) | PASS (`true`) |

All 8 captured visual screenshots (`home-cold`, `app`, and `home-warm` across `btrfs`, `ext4`, and `xfs` on Podman and Docker) were inspected cleanly: SpringBoard renders sharp icons, status bar, Search pill, and Dock, and `Kingfisher Cache View` displays rendered gradient + `stored=140.0x140.0` / `cacheHit=true` / `ImageCache.memoryStorage ok`.

## Filesystem & Engine Portability Fixes Verified

1. **`ext4` / `xfs` `F_GETPATH` path resolution:** When backing storage lacks `btrfs` `INO_LOOKUP` ioctl support, `darling-xnu` (`darling/src/libsystem_kernel/emulation/xsim/filesystem_private_dispatch.c`) falls back cleanly via pre-indexed runtime inode lookup (`XSIM_RUNTIME_INO_INDEX` -> `ino-index.bin`) and bounded mount-tree walking scoped to `XSIM_PATH_FROM_ID_WALK_ROOTS` (`/var/lib/xsim/session:/var/lib/xsim/overlay:/var/lib/xsim/coresim`), without faking volume capabilities or scanning arbitrary host directories.
2. **XFS `ftype=1` `d_type` requirement:** Rootless `podman` overlay and Darwin `getdirentriesattr` require `d_type` support (`mkfs.xfs -n ftype=1`). Tested unprivileged via `udisksctl loop-setup` / `udisksctl mount`, with complete loop unmount/detach verified afterward.
3. **`sys_futimes` `NULL` `timeval` and `timespec` conversion (`darling-xnu` `a51a428` -> `darling` `6db0b29af`):** First live `ext4` rehearsal exposed a latent Darling bug in `sys_futimes(int fd, struct bsd_timeval* tv)` (`darling-xnu/.../bsd/impl/time/futimes.c`), which dereferenced `tv[0]` when `tv == NULL` and passed microseconds in `struct linux_timeval` to Linux `__NR_utimensat` instead of nanosecond `struct timespec`. Fixing `tv == NULL` handling and converting `tv_usec * 1000` to `tv_nsec` (matching XNU `bsd/vfs/vfs_syscalls.c:8455-8632`) eliminated all `ext4` fatal signals (`0` fatal faults across all 4 cells).
4. **Docker root-owned session file cleanup:** `xsim-simctl` removes `Docker` UID 0 session artifacts via a targeted `--user 0:0` container helper during `simctl delete`, leaving zero leftover files or containers while keeping the `simctl` host process unprivileged.
5. **Dual-engine image portability (`Podman` + `Docker`):** [`packaging/build_release.py`](../packaging/build_release.py) exports strict `oci-archive` (`xsim-runtime-wave6.27e-oci.tar`) while supporting `--load-docker` by streaming `podman save --format docker-archive` into `docker load` and verifying `RootFS.Layers` identity across all 7 layers (`docker_loaded_id = sha256:48b4b90b2b6642ea0f4fe5d5195bdc1c2ace95c168096d276d22bc89ad6487a6`).

## Release Packaging Verification Receipt

Local end-to-end packaging rehearsal via [`packaging/build_release.py`](../packaging/build_release.py) (`verify-release` passed `verified: true`, refreshed after Stage 5.2 `simctl openurl` / `recordVideo` & `darlingserver` `be552834` `lsopen` support):

| Artifact | Size (Bytes) | SHA-256 |
| --- | ---: | --- |
| `xsim-0.1.0-dev-linux-x86_64.tar.gz` | `8,565,302` | `c61cb9eb745790d347158e5644590c9e374b6724f77cffa93d4bf06012091c8a` |
| `xsim_0.1.0~dev_amd64.deb` | `6,478,766` | `2b0b7c4e0a32abdff1fd32cec3562076a47ebf50be7cd9e204d3350fad78f890` |
| `xsim-gpl-source-xsim-wave6.27e.tar.zst` | `25,540,420` | `b41296c11067a46411ba808990dc9a8156eb30be4ec7616d1ed696ffdc97c73e` |
| `gpl-source-manifest.json` | `3,544` | `e17bc93a784ced892ffd7760cdeec11f8c25eb7a98ebda20e8ecbf3949818290` |
| `xsim-runtime-wave6.27e-oci.tar` | `199,227,392` | `872a4694ddfbbdfd49dc80825bd6bc8867528c0d8e65aa1b85ca4162dec02e4e` |
| `xsim-release-manifest.json` | - | `6e295711c596dda54a5f6371b26e8946087d61ca392a9aaf6d978f79d708f98c` |

Shared-library verification (`ldd` across extracted `bin/{xsim,xsim-serve,xsim-viewer,xsim-gpud}`): every binary dynamically links solely `linux-vdso.so.1`, `libgcc_s.so.1`, `libm.so.6` (`xsim`, `xsim-viewer`, `xsim-gpud`), `libc.so.6`, and `/lib64/ld-linux-x86-64.so.2` with zero Qt, X11, Wayland, or `libvulkan` host links, and `xsim_0.1.0~dev_amd64.deb` declares `Depends: libc6, podman | docker.io`.

## Multi-Arch (`linux/amd64` + `linux/arm64`) & Source Provenance (Stage H)

- **Fork pins & `-O2`:** All 8 StackFlip fork repositories pinned in [`pins/forks.toml`](../pins/forks.toml) have M2 kernel adapters folded into Darling (`darling-xnu` `emulation/xsim/`), `origin/arm64-support` merged, `mldr` `4K`/`16K` segment alignment + `commpage` `MAP_FIXED_NOREPLACE`/`PROT_READ` hardening enabled, and native `-O2` optimization across `darling`, `darlingserver`, `darling-xnu`, `darling-dyld`, `darling-libkqueue`, `darling-libplatform`, `darling-libpthread`, `libxpc`, and `apfs-fuse`.
- **Source-only adapter tree (`adapters/MANIFEST.toml`):** Zero `.S` trampolines (`anonymous_vm_forward.S`, `metal_host_trampoline.S` eliminated) and zero opaque committed Mach-O/ELF binaries; all 57 active C/ObjC/H adapters compile cleanly at `-O2` for both `x86_64` and `arm64` via [`oci/build_adapters.py`](../oci/build_adapters.py) (`xsim-provenance.json`).
- **CI multi-arch workflows:** [`.github/workflows/oci-multiarch-smoke.yml`](../.github/workflows/oci-multiarch-smoke.yml) parameterizes PR/weekly source-provenance verification, `-O2` compile-smoke, and Containerfile builds across `linux/amd64` and `linux/arm64`; live ARM64 container rebuild & Cell 3 qualification proceed in Stage F against these landed forks and OCI recipes.
- **Stage H M2 `-O2` Live Podman Verification (`linux/amd64`):** Built cleanly from source via [`oci/build_runtime_image.py`](../oci/build_runtime_image.py) (`image_id = 5d1ec48ce81457f197170a52658b51b32fa54b0ad564885d99c200fdce756225`, `digest = sha256:808d1b87ec39de270dcfad42aea316e578e1c530ef7fae209fa2c12f1aa44d97`, `39` `-O2` adapter artifacts, `xsim_provenance_sha256 = 2c0f4445ff90206b06bddacc4b67f3286219e1ec8bb8e4630e6160f2c582f5d1`, `apfs_fuse_sha256 = b8ae92028619d21dcc719c59250b6ae027f86242db0bd6c0ed8265d7cba1f95a`, `xsim_configd_host_sha256 = 41299308000fd6f2ad279da31e42ac51513e1fe57c3b6dd486dcb803784d68e3`), passed `darlingserver/tests/proc_exit_status.cpp` on host and `darling-libkqueue/test/proc-exit-status.c` live inside the container (`EVFILT_PROC` exit status, signal mapping, `NOTE_REAP`, `NOTE_PASSINGFD` negative space), and passed isolated hardened rootless Podman live smoke boot (`create` -> `boot` -> `bootstatus` `frames=1` -> `io screenshot` `3,353,155` B valid `1170x2532` PNG -> `getenv HOME` -> `listapps` `160` -> `xsim compat audit --strict` `0/0/0` across `23` session logs and `2` host logs -> `shutdown` -> `delete`, `0` residual containers/daemons).
- **Phase B Darling Upstream Sync Live Podman Verification (`linux/amd64`):** Promoted across all 7 Darling forks + nested `libxpc` into the historical Phase B image (`id = ddb4e3caefe327dbafd2602e7dd18b88c45938c467c6ab98bbf4b8b7b9aaf273`, `digest = sha256:4cde6d099e811fccfaf6dbeae74b9e9edd9fbdb35d6c2b2b31bbe258fd27bd1f`) with the original anchor preserved; live gates passed with `10.21s` warm boot, `1.8%-2.2%` settled idle `darlingserver` CPU, `119.53 FPS` 22-swipe, `38.34 FPS` Spotlight, `45.44 FPS` Notification Center, `3.32 GB` RSS, `compat audit --strict` `0/0/0`, `0` new `XSIM_UNSUPPORTED_RPC`, and `0` `XSIM_FATAL_SIGNAL`.
- **Phase C Pruned `ubuntu:24.04` OCI & Non-Root Docker Verification (`linux/amd64`):**
  - **Pruned Phase C OCI image:** Built from pruned `ubuntu:24.04` via [`oci/build_runtime_image.py`](../oci/build_runtime_image.py) (`image_id = 52f631b7d84d7247d38a89a820c8e03c0a7359da083ab3cc2568f09c91def86b`, Podman digest `sha256:f8f72070f0ab739092f8229beccbe7bdcbfe2a74adf8055ba13036a558ad909d`, `darling` fork commit `7e824841fc41b2505821153288be40d72458d9a3`), reducing uncompressed size from Phase B `594,021,385 B` to **`339,213,458 B`** on Podman (**`-42.90%`**; `-36.49%` vs `534,125,066 B` anchor) and **`330,111,933 B`** on Docker with `6/6` identical `RootFS.Layers` on both engines. Installed dpkg package count dropped from `234` to `113` (`9` explicit apt packages including `libssl3t64` and `tzdata`; zero `libc6-i386`, FFmpeg, PulseAudio, `procps`, Fontconfig/Freetype/GLib/FUSE2/udev; single folded `RUN` layer and zero copy-up `COPY --chown=0:0`). All `8` Darling CMake install components (including `gui`) remain intact with zero `.dylib` or `.framework` deletions and zero post-stripping of `mldr` or signed Mach-O binaries; receipt-recorded Tier-1 non-library pruning and image contracts are verified by [`oci/test_build_runtime_image.py`](../oci/test_build_runtime_image.py).
  - **OCI archive compression ([`packaging/build_release.py`](../packaging/build_release.py)):** Exported `gzip` OCI archive measures **`130,077,184 B`** (SHA-256 `fc2c79d2a488d3df4612ba64c0cbb8691fd176fb3afef41d60640ead21066fbc`), while opt-in `--compression zstd` measures **`114,683,904 B`** (SHA-256 `d3585d4311ab174f433ee33b369a47c60ec5700f80b18c539f1a6a89793f4364`, **`-11.83%`**). `gzip` stays default for dual-engine portability because `docker load` rejects Podman `oci-archive` directly and importing `zstd` blobs into Podman's local store breaks `podman save --format docker-archive`.
  - **Non-root Docker hardening & Darling `AT_SECURE=1` parity:** Docker runs non-root (`--user 1000:1000`, `Privileged: false`, `--cap-drop ALL` + scoped Darling caps, `--security-opt apparmor=unconfined`, custom `xsim-seccomp.json`, `--ulimit nofile=65536:65536` matching `mldr` `socket_bitmap` + in-container `RLIMIT_NOFILE` raise), native UID `1000` entry in `bootstrap-host-rendezvous` and `bootstrap-numeric-exec`, and `darling` `launcher-env.c` `AT_SECURE=1` allowlist (`7e824841`) for `XSIM_*`/`DSERVER_WORKER_SPIN`.
  - **Dual-engine live receipts (`target/release/{xsim,xsim-serve,xsim-viewer,xsim-gpud}` passing `verify_ldd_allowlist()`):**
    - *DMG & `dyld` Cache:* Read-only `apfs-fuse` extraction (`1,001.89 ms`) and `prepare_runtime.py` (`291,042.98 ms`, `727,771` inode entries, `7/7` bridges, `3,316` dyld cache images / `4,696,919,110 B`, both validators green).
    - *Rootless Podman:* Initial Phase C qualification measured `119.68-120.00` active FPS / `119.69-120.15` drag FPS (22-swipe), settled idle CPU `2.00%-2.20%` `darlingserver` / `1.40%-1.60%` `SpringBoard` / `0.20%` `backboardd` / `0.00%-0.40%` `lsd`, `161` apps, `Asia/Beirut` TZ, Calendar & Maps, `0 µs` standby CPU, and `6/6` strict audits `0/0/0`. Final Run 4 non-regression on `52f631b7d84d` confirmed warm boot CLI `7,489.16 ms` / settled Home `39,197.94 ms` (`nb = 0.9990, cf = 0.8001`), `161` apps, Calendar & Maps pass, `0 µs` standby CPU delta over `2s`, `9.96 ms` `simctl boot` resume, and strict audit `0/0/0` (`23` logs, `412` expected T3).
    - *Non-Root Docker (`XSIM_ENGINE=docker`):* Verified `docker inspect` (`User = 1000:1000`, `Privileged = false`, `CapDrop = ["ALL"]`, `apparmor=unconfined`, `xsim-seccomp.json` match, `nofile = 65536:65536`), cold boot CLI `5,695.27 ms` / settled Home `96,924.58 ms` (`nb = 0.9990, cf = 0.7321`, `Asia/Beirut` TZ, `160` apps, cold audit `0/0/0` across `25` logs), Calendar & Maps visual render + Home return, warm boot CLI `3,854.66 ms` / settled Home `56,778.62 ms` (`nb = 0.9990, cf = 0.7993`), `0 µs` standby CPU delta over `2s`, `114.66 ms` `simctl boot` resume, warm strict audit `0/0/0` (`23` logs, `495` expected T3), and clean teardown (`0` lingering containers/daemons).
- **Phase D Boot-Time Optimization & Auto-Template Dual-Engine Verification (`linux/amd64`):**
  - **Boot-speed & stamp fixes:** Adaptive per-container CPU quotas in [`crates/xsim-runtime/src/manifest.rs`](../crates/xsim-runtime/src/manifest.rs) plus `XSIM_CONTAINER_CPUS` override in [`crates/xsim-simctl/src/session.rs`](../crates/xsim-simctl/src/session.rs) allocate `10` vCPUs on a 12-core host (`0/242` throttled periods on Podman; `1/255` periods / `354 µs` throttled on Docker warm). [`runtime/in_container_boot.py`](../runtime/in_container_boot.py) (`65,197 B`) moves the ownership stamp to `Library/Caches/.xsim-icons-owned` so `iconservicesagent` preserves it across non-root reboots (verified identical `inode`/`mtime_ns` on both engines), tightens pre-readiness polling to `50 ms`, and gates unmigrated `home-ready` on `com.apple.migration.plist`.
  - **Automatic engine-scoped golden templates:** Clean `simctl shutdown` of a settled un-templated device without user apps automatically captures a `__podman` or `__docker` template under `XSIM_STATE_DIR/templates/` and `simctl create` seeds new devices via `--reflink=auto` with zero manual steps ([`crates/xsim-simctl/src/template.rs`](../crates/xsim-simctl/src/template.rs), [`crates/xsim-simctl/src/execute.rs`](../crates/xsim-simctl/src/execute.rs)). Non-root `make_dirs_writable_recursive` in `session.rs`/`template.rs` clears read-only (`0o555`) `PosterKit` dirs safely without following symlinks (`226` `0o555` dirs cleaned with zero warnings; `simctl delete` completes in `564-695 ms` on Docker and `306-341 ms` on Podman).
  - **Run 3 dual-engine receipts (`target/release/xsim` on `52f631b7d84d`, `Asia/Beirut` TZ, `6/6` strict `session/logs` audits `0/0/0`):**
    - *Rootless Podman:* Preserved device warm boot measured `3,861.14 ms` CLI / `21,488.99 ms` first Home / `24,392.08 ms` settled Home (`nb = 0.9990, cf = 0.8001`), `161` apps, `118.51 FPS` drag (`96.57 FPS` active), Calendar & Maps rendered + Home return, `0 µs` standby CPU delta over `2s` / `6.36 ms` resume CLI / `44.74 ms` to new frame, and did not auto-capture (user app present). Isolated cold `Dev1` (`5,650.93 ms` CLI / `82,444.66 ms` first Home / `106,964.52 ms` `home-ready`) auto-captured `__podman` on first shutdown, and zero-step seeded `Dev2` reached first Home in `24,796.90 ms` / settled Home in `36,608.85 ms` (`4,585.77 ms` CLI).
    - *Non-Root Docker (`XSIM_ENGINE=docker`):* Preserved full hardening (`User = 1000:1000`, `Privileged = false`, `CapDrop = ["ALL"]`, `apparmor=unconfined`, inline seccomp match, `nofile = 65536:65536`, `NanoCpus = 10000000000`), un-templated cold `Dev1` (`5,158.75 ms` CLI / `75,423.13 ms` first Home / `77,523.50 ms` `home-ready`, full MercuryPoster wallpaper) auto-captured `__docker` on first shutdown, auto-templated cold `Dev2` dropped to `3,782.33 ms` CLI / `17,330.64 ms` first Home / `44,771.30 ms` settled Home (Calendar & Maps rendered + Home return, `160` apps; `1` transient non-recurring `SIGILL` noted in `dserver.log` outside `session/logs`), and `Dev2` warm reboot settled in `25,684.79 ms` (`3,649.31 ms` CLI / `20,494.86 ms` first Home / `nb = 0.9990, cf = 0.7995`), `0 µs` standby CPU / `86.14 ms` resume CLI / `145.39 ms` frame, and clean teardown.
- **Phase E Live Accessibility & Fail-Closed XCTest Dual-Engine Verification (`linux/amd64`):**
  - **Artifacts & bridges:** Verified at commit `0287be9` on the Phase C image (`52f631b7d84d`) with freestanding [`adapters/display/a11y_host_sim.c`](../adapters/display/a11y_host_sim.c) -> `XsimA11yHostSim.dylib` (`sha256 = 84287ba5b422c8887a695cd9973de38ed7b1860d74e6d7ae7776cdd4c227048a`, Mach-O linking `/usr/lib/libSystem.B.dylib` only, compiled for both `x86_64` and `arm64`, `_NSGetExecutablePath` UI-process allowlist, `com.apple.Accessibility.plist` boot seeding), `xsim-serve` `a11y.sock` hub (`GET /a11y/snapshot`, `GET /ax`, `/health` `a11y_clients`), `simctl a11y snapshot/tap/wait`, and fail-closed `simctl xctest run` (user-supplied Apple devtools staging, binary `NSKeyedArchiver` `.xctestconfiguration`, `IDEBundleInjection`, Swift Testing JSONL + console parsing, `__zero_events__` fail-closed rejection).
  - **Run 3 dual-engine receipts (`target/release/xsim`, 5 samples per accessibility surface):**
    - *Rootless Podman:* Home median `17.47 ms` (`14.09-19.85 ms`, `15` nodes), Settings median `551.30 ms` (`69.13-683.99 ms`, `17` nodes), MobileSafari `WebContent` DOM median `37.33 ms` (`29.30-47.92 ms`, `13` nodes; cold `openurl` returned transient `Code=3` exit `1` before Safari rendered and served HTTP GET cleanly), Settings `tap --label General --snapshot` (`1,936.43 ms`, `27` post-tap nodes) + `wait --text About` (`1,059.13 ms`) + fail-closed negative `wait` exit `1` (`2,004.41 ms`), `4/4` real `.xctest` runs (`passing` `2/2` exit `0` `1,643.61 ms`, `mixed` `2` pass / `1` fail exit `1` `878.56 ms`, `--only-testing PhaseESampleTests/testPassMath` `1/1` exit `0` `823.09 ms`, missing filter `__zero_events__` exit `1` `860.42 ms`, boot lease preserved), settled `a11y_clients = 6` (`0` daemons, `0%` idle worker CPU), live & shutdown `session/logs` strict audit `0/0/0` (`25` logs; combined `dserver.log` noted `1` background `GeneralMapsWidget` `SIGILL`, not an `a11y` client), and clean teardown.
    - *Non-Root Docker (`XSIM_ENGINE=docker`):* Home median `35.36 ms` (`29.56-42.39 ms`, `15` nodes), Settings median `982.97 ms` (`267.43-1,770.16 ms`, `17` nodes), MobileSafari `WebContent` DOM median `52.05 ms` (`36.43-1,772.64 ms`, `16` nodes; `openurl` exit `0` `695.63 ms` + HTTP GET), Settings `tap --label General --snapshot` (`655.70 ms`) + `wait --text About` (`77.12 ms`) + fail-closed negative `wait` exit `1` (`2,003.47 ms`), `4/4` real `.xctest` runs (`passing` `2/2` exit `0` `1,476.44 ms`, `mixed` `2` pass / `1` fail exit `1` `868.10 ms`, `--only-testing PhaseESampleTests/testPassMath` `1/1` exit `0` `818.90 ms`, missing filter `__zero_events__` exit `1` `818.95 ms`, boot lease preserved), settled `a11y_clients = 6` (`0` daemons, `0%` idle worker CPU), live & shutdown `session/logs` strict audit `0/0/0` (`25` logs; combined `dserver.log` noted `1` pre-existing Phase C baseline `securityd` `SIGABRT` + `1` background `GeneralMapsWidget` `SIGILL`, zero `runningboardd` or `a11y`-client faults), and clean teardown.
- **Phase F Simulator Control Parity & Unencrypted `.ipa` Dual-Engine Verification (`linux/amd64`):**
  - **Scope & artifacts:** Verified across commits `d96fe72` through `7c839a6` on the Phase C image (`52f631b7d84d`, zero OCI rebuild) with [`runtime/xsim_appctl.m`](../runtime/xsim_appctl.m) (`xsim-appctl` `sha256 = 7ebcb7320e100ad9d022ce51c6890208494d0b168b807c7c23273935eba018d3`, `modify-anchor-certificates` entitlement), [`adapters/display/a11y_host_sim.c`](../adapters/display/a11y_host_sim.c) (`XsimA11yHostSim.dylib` `sha256 = 84287ba5b422c8887a695cd9973de38ed7b1860d74e6d7ae7776cdd4c227048a`), [`crates/xsim-simctl/src/ipa.rs`](../crates/xsim-simctl/src/ipa.rs) (`LC_BUILD_VERSION` `2 -> 7` + pure-Rust ad-hoc `LC_CODE_SIGNATURE` `0x20002` + FairPlay `cryptid != 0` refusal), [`crates/xsim-serve/src/http.rs`](../crates/xsim-serve/src/http.rs) + [`crates/xsim-viewer/src/app.rs`](../crates/xsim-viewer/src/app.rs) (upright 4-orientation PNG rotation + `POST /control/keyboard` + `Cmd-K`/`Ctrl-K`), offline `install` pending queue + `erase` cleanup, and the addition of `sim_biometric` to `xsim rpc` and `xsim mcp`.
  - **Run 2 (`bf46a05`) & Run 3 (`7c839a6`) dual-engine receipts (`target/release/xsim`):**
    - *Rootless Podman:* Live-verified `create --locale` + live `ui locale` (`fr_FR` <-> `en_US`, stable `SpringBoard` PID, `164.3 ms` post-snapshot, zero `90 s` timeouts), offline `install` -> `erase` -> reinstall boot persistence, FairPlay `.ipa` refusal, unencrypted `.ipa` first-attempt launch (`blue_fraction = 0.9895`), `App-prefs:root=General` -> warm `app-settings:` (`Apps` / `Default Apps`, exit `0`; `General` `About` confirmed on warm ordered recheck), software keyboard toggle (`show` / `POST /control/keyboard` / visual dismissal), live TLS root trust without reboot (`NSURLSession` reject -> `add-root-cert` -> HTTP 200 -> `reset` -> reject), simulated Face ID / Touch ID (`enroll`, `BKDevice`, `LAContext` match/nonmatch), CoreLocation route replay (`--interval 0.5 --speed 50`, `13` progressing coordinates in `6 s`, stops on `clear`), upright 4-orientation PNG screenshots + `?raw=1`, exact `5G` status bar override (`9:41`, `4 of 4 bars`, `5G`, Wi-Fi suppressed, `clear`), Dynamic Type + Increase Contrast + `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE` + recursive `.ips` compound `NSPredicate` `log show` + settled Photos `addmedia` (`PHAsset` `0 -> 1`), MobileSafari cold + warm `/page1` + `/page2` HTTP 200 + live DOM (on rebooted repeat with same PID `8641` after an initial `darlingserver` PID 8 abort under concurrent CPU pressure), and `0/0/0` strict `session/logs` audits across all runs.
    - *Non-Root Docker (`XSIM_ENGINE=docker`):* Passed identical Run 2/Run 3 parity suite on `bf46a05` / `7c839a6`, including stable `SpringBoard` PID across `ui locale` (`53.2 ms` post-snapshot), unencrypted `.ipa` first-attempt launch (`blue_fraction = 0.8222`) and FairPlay refusal, back-to-back `App-prefs:root=General` (`About`) + warm `app-settings:` (`Apps` / `Default Apps`, exit `0`), exact `5G` status bar override, live TLS `add-root-cert`/`reset` without reboot, software keyboard toggle, biometrics, CoreLocation `13`-waypoint replay (`6 s`) + `clear`, 4-orientation upright PNGs, cold + warm Safari HTTP 200 + live DOM (`MobileSafari` PID changed between pages), and `0/0/0` strict `session/logs` audits (combined `dserver.log` retained the pre-existing Docker `securityd` PID 43 `SIGABRT` boot baseline), followed by clean teardown with zero residual processes or container changes.
- **Phase G Testing, Debugging, Audio & Latency Dual-Engine Verification (`linux/amd64`):**
  - **Scope & artifacts:** Commits `f0de2d8` through `3ad9154` on the Phase C image (`52f631b7d84d`, zero OCI rebuild, `63` active entries in [`adapters/MANIFEST.toml`](../adapters/MANIFEST.toml)), rebuilt freestanding bridges (`XsimA11yHostSim.dylib` `sha256 = 31aa60cb75a79a99de3f936f2b8980c4b761d14e135bf85fb5c7814f2003e07c`, `XsimAudioHostSim.dylib` `sha256 = 0a7cadad3b7dc0fea11ae8088520d806c3704254c628a3af9a71eb41434af7ee`, `XsimWebInspectorSim.dylib` `sha256 = 71830e1c7726152fe9091ffc051de12d11df4d697407e70702e248d6782d6062`, `XsimXCUITestBridge.dylib` `sha256 = 3e3e2884fd5503fa3ae4f61722fbafadf993c9b0493a7be6df1d16a737b35f2d`) and [`runtime/xsim_appctl.m`](../runtime/xsim_appctl.m) (`xsim-appctl` `sha256 = f5e48ee9209c58a003a2c12d2711d3de441f501cf6c83554cbc820ec790d8927`), [`runtime/ptrace_target.py`](../runtime/ptrace_target.py) + [`crates/xsim-simctl/src/gdb_stub.rs`](../crates/xsim-simctl/src/gdb_stub.rs), [`crates/xsim-serve/src/web_inspector.rs`](../crates/xsim-serve/src/web_inspector.rs), [`crates/xsim-serve/src/audio.rs`](../crates/xsim-serve/src/audio.rs), and [`runtime/profile_boot_timeline.py`](../runtime/profile_boot_timeline.py).
  - **Round 2 (`365e0cc`) & Round 7 (`3ad9154`) dual-engine receipts (`target/release/xsim`):**
    - *Rootless Podman:* Swift Testing ABI v0 pass/fail/`__zero_events__` (exit `0/1/1`, `5`/`6`/`2` records, JUnit + `.xcresult`); host LLDB `--bundle-id` attach (`PID 12621`, `42` threads, `76` Mach-O images via `image list` with UUIDs/load addresses, register/memory reads, `0xCC` breakpoint hit at `0x1000009e0`, clean `process detach`, `1,124` RSP packets, exit `0`); Web Inspector `5/5` ops (`targets`, `navigate`, `eval`, `dom`, `console`) on `WKWebView` (`3.75-18.95 ms`) and `MobileSafari` (`16.21-1,483.21 ms`); CoreAudio mic `0x1003` / `XSI0` (`48,000` frames/step: `440 Hz` RMS `0.35355339`, `1,000 Hz` PCM RMS `0.28284271`, `clear` RMS `0.00000000`, `144,384` cumulative frames); settled Settings a11y (`11` samples: `17.752 ms` CLI / `14.213 ms` socket median, `17` nodes, `0.0%` `xsim-serve` idle CPU, valid `1170x2532` PNG); boot profiler (cold `4,715.094 ms` CLI / `4,328.60 ms` first frame / `90,829.08 ms` Home UI / `115,872.00 ms` Home ready via `25 s` wallpaper fallback; auto-templated `4,679.797 ms` CLI / `4,292.46 ms` first frame / `34,495.87 ms` Home UI / `38,054.09 ms` Home ready); XCUITest `375x667 @3x` (`5,853 ms`) and `320x480 @3x` letterboxed (`7,589 ms`); and Round 7 `9/9` first-try hosted XCTest (Rust `13.812 s` / `9.970 s` / `6.975 s` / `6.276 s`, Python `5.076 s` / `5.179 s` / `5.234 s`) + XCUITest (`6.713 s` pass / `4.998 s` fail), `9/9` JUnit + `.xcresult`, `0/0/0` crashes/panics/aborts across `25` session + `90` transient logs, `0` `XSIM_SIGEXC_FAULT`, `spawn-faults.log` absent, and clean teardown.
    - *Non-Root Docker (`XSIM_ENGINE=docker`):* Matching Round 2 & Round 7 pass: Swift Testing ABI v0 (exit `0/1/1`, `5`/`6`/`2` records); host LLDB `--bundle-id` attach (`PID 17907`, `42` threads, `76` Mach-O images, `0xCC` breakpoint at `0x1000009e0`, clean detach, `1,124` RSP packets, exit `0`); Web Inspector `5/5` ops on `WKWebView` (`3.59-10.65 ms`) and `MobileSafari` (`83.29-1,654.51 ms`); CoreAudio mic `0x1003` identical RMS values and `144,384` cumulative frames; settled Settings a11y (`11` samples: `16.474 ms` CLI / `14.047 ms` socket median, `17` nodes, `0.0%` idle CPU); boot profiler (cold `5,428.123 ms` CLI / `4,919.43 ms` first frame / `86,309.35 ms` Home UI / `88,118.13 ms` Home ready; auto-templated `4,096.738 ms` CLI / `3,486.85 ms` first frame / `34,650.32 ms` Home UI / `37,157.39 ms` Home ready); XCUITest `375x667 @3x` (`7,916 ms`) and `320x480 @3x` (`6,958 ms`); and Round 7 `9/9` first-try hosted XCTest (Rust `17.610 s` / `7.268 s` / `4.731 s` / `4.899 s`, Python `4.574 s` / `4.711 s` / `5.499 s`) + XCUITest (`7.312 s` pass / `4.444 s` fail), `9/9` JUnit + `.xcresult`, `1` internal `FrontBoard` `ProcessExited` (`Code=3`) cleanly recovered inside `xsim-appctl` on the first Rust hosted call, `0/0/0` crashes/panics/aborts across `25` session + `90` transient logs, `0` `XSIM_SIGEXC_FAULT`, `spawn-faults.log` absent, and clean teardown (both engines also logged non-fatal `Unimplemented syscall (440)` diagnostics).
- **Phase H Reliability, Graphics Sync, Native XCUITest & Dual-Engine Verification (`linux/amd64`):**
  - **Scope & artifacts:** Verified across commits `54a851e` through `e12d0e7` (including `29e9d98` corner/edge black-frame stats & `2.04 s` quiescence, `de39137` `xsim-gpud` `host_imported` read/delete drain & cross-process `IOSurface`/present synchronization, and `e12d0e7` `WBTabGroupSyncAgentProxy._remoteObjectProxy` `_lock` + retain/release fix) on the Phase C image (`52f631b7d84d`, zero OCI rebuild, `64` active entries in [`adapters/MANIFEST.toml`](../adapters/MANIFEST.toml)), using release binary `target/release/xsim` (`sha256 = 59fc83c464dda39c51480dd9b024da7177892cf10b6c3526591ec4f7a317f602`), rebuilt [`adapters/display/a11y_host_sim.c`](../adapters/display/a11y_host_sim.c) (`XsimA11yHostSim.dylib` `sha256 = 4ae3dba9512c4596e40b9cee4068cf375239f2b98ab2a6dfea452337f8f3ead2`), and [`adapters/display/net_proxy_sim.c`](../adapters/display/net_proxy_sim.c) (`XsimNetProxySim.dylib` `sha256 = c4b7b09da9940de9c55c016fe38dc0a3a9a309513f6a479a5d2bff106d3e34a7`).
  - **Round 3l dual-engine receipts (`target/release/xsim`):**
    - *Rootless Podman:* Cold boot (`1.59 ms` create / `4,884.74 ms` CLI / `85,324.50 ms` `home-ready` / `85,452.13 ms` verified Home / `1,537.15 ms` shutdown) auto-captured golden template (`2,618` visible files) matching warm seed migration SHA-256 `fe33728e9a0f4b30288e44ad17d91691b83888371348dda05f5d34f2a42f078f`; warm boot settled in `26,891.47 ms` `home-ready` (`27,944.49 ms` verified Home, `3,565.76 ms` CLI, `943.10 ms` shutdown). `6/6` zero-delay MobileSafari rotations (`/screenshot.png`, max black quadrant `0.02241 < 0.15`, plain `/health` omitting all 4 `frame_black_*` keys, `/health?frame_stats=1` clean, zero battery/icon/edge defects on full frames & crops after repeating the loaded sequence within the same warm session following one harness exit `143`), loopback HTTP `openurl` (`5,597.11 ms` CLI / `1,431.87 ms` first GET / `5` GETs / `11,166.87 ms` verified `10`-node DOM), `App-prefs:root=General` (`700.11 ms`) & `app-settings:` (`2,056.28 ms`), `preset ci-default` (`3,940.79 ms`), hardware/status/biometric/location/keychain/privacy controls, native `NSURLSession` HTTP `203` mock (`mock-203-podman`), `25/25` compiled suite (`12` XCTest + `12` Swift Testing + `1` native `390x844` XCUITest in `8,287.63 ms`) + `1/1` hosted XCTest (`5,280.13 ms`) + `2/2` negative controls (`0/1` exit `1` + missing filter `__zero_events__` exit `1`) + `12/12` lines/functions LCOV + exact CLI/JUnit/`.xcresult` parity + clean staging removal preserving `14` Apple `com.apple.*` tmp dirs, snapshot save/mutate/restore/delete, `4/4` first-session strict `session/logs` audits `0/0/0` (`563` cold / `933` warm expected T3 across `26`/`28` logs), and clean teardown (`0` leaked containers).
    - *Non-Root Docker (`XSIM_ENGINE=docker`):* Cold boot (`1.59 ms` create / `4,413.24 ms` CLI / `79,006.87 ms` `home-ready` / `79,103.50 ms` verified Home / `1,671.58 ms` shutdown) auto-captured golden template (`2,722` visible files) matching warm seed migration SHA-256 `d39f89fb430f82349fc3aee6e6b701b4374372c88a8a41db193acc774ab89732`; warm boot settled in `26,547.39 ms` `home-ready` (`27,062.41 ms` verified Home, `3,523.38 ms` CLI, `844.72 ms` shutdown). `6/6` zero-delay MobileSafari rotations (`/screenshot.png`, max black quadrant `0.02241 < 0.15`, plain `/health` omitting all 4 `frame_black_*` keys, `/health?frame_stats=1` clean, clean visual crops), loopback HTTP `openurl` (`3,631.88 ms` CLI / `728.65 ms` first GET / `6` GETs / `10,127.02 ms` verified `12`-node DOM), `App-prefs:root=General` (`594.43 ms`) & `app-settings:` (`2,116.09 ms`), `preset ci-default` (`3,760.02 ms`), hardware/status/biometric/location/keychain/privacy controls, native `NSURLSession` HTTP `203` mock (`mock-203-docker`), `25/25` compiled suite (`7,821.63 ms`) + `1/1` hosted XCTest (`4,858.70 ms`) + `2/2` negative controls (`0/1` exit `1` + `__zero_events__` exit `1`) + `12/12` lines/functions LCOV + exact CLI/JUnit/`.xcresult` parity + clean staging removal preserving `14` Apple `com.apple.*` tmp dirs, snapshot save/mutate/restore/delete, `4/4` first-session strict `session/logs` audits `0/0/0` (`526` cold / `944` warm expected T3 across `26`/`28` logs), and clean teardown (`0` leaked containers). Apple's iOS 26 TipKit onboarding popover appeared on both engines in landscape/portrait until dismissed (restoring toolbar RGB `207 -> 25` / shadow `238 -> 250` with `0` changed pixels in the top `500` rows).

## Waves 3 and 4

Both runs used three concurrent `lavapipe-1x` devices sharing one `xsim-gpud`.
The [Lavapipe benchmark](../runtime/bench_lavapipe_ci.py) reports container
memory separately from process RSS.

| Run | Host and containers combined | Containers only | Anonymous container memory | Strict compatibility audit |
| --- | --- | --- | --- | --- |
| Wave 3 | 5.94 GiB | 4.99 GiB | Not recorded here | `0/0/0` on all three devices |
| Wave 4 | 6.25 GiB | 5.30 GiB | 3.81 GiB | `0/0/0` on all three devices |

Wave 4 also collected kernel same-page merging (KSM) counters. The totals
alone do not establish how much memory KSM saved.

On NVIDIA, all five warm-boot cycles passed the strict compatibility audit
(`0/0/0`). Cycle 1 also verified snapshot save, list, restore and delete.

## Waves 5-10

Wave 5 changed Lavapipe to one `xsim-gpud` per device by default. To repeat
the earlier shared-daemon setup, set `XSIM_GPUD_SHARED=1`. The shader cache
is shared in either mode. Hardware GPUs continue to share a daemon by
default. The [benchmark](../runtime/bench_lavapipe_ci.py) records host CPU
count and load, Home readiness, swipe intervals and memory separately.

The reported `lavapipe-ci-smoke.json` results below come from one host.
The raw artifact is outside this repository. The first run used a cold
device and the second reused it warm. These measurements cannot isolate
the effect of framebuffer scale or predict performance on another host.

| Profile | Boot state | Boot CLI | Bootstatus | Home settled | Active swipe FPS |
| --- | --- | ---: | ---: | ---: | ---: |
| `lavapipe-1x` | Cold | 4.80 s | 80.54 s | 80.90 s | 50.96 |
| `lavapipe-2x` | Warm | 4.09 s | 20.07 s | 20.19 s | 30.39 |

Boot CLI ends at first-frame and input readiness. Bootstatus and Home
settlement both start at CLI return. Home settlement includes the status
wait and a SpringBoard accessibility check. Active FPS measures the frame
counter delta over the swipe pair, including pauses between requests.

Wave 10 Experiment 4 reported guest KSM inheritance in 57/57, 56/56 and
57/57 sampled processes with no observed regressions. The 30 s dwell ended
before a full host scan at 100 pages per 200 ms. Leave guest KSM opt-in
and check scan progress before attributing memory changes to merging.

## Wave 11 memory diagnostics

Gate G1 observed `memory.peak = 3,221,241,856` bytes and `oom_kill = 2`
on an untemplated cold 1x boot under the earlier 3 GiB limit, so Wave 11
raised `lavapipe-1x` to 4 GiB (`4 * GIB`, 2 GiB reservation, 8 vCPUs max).
Both CI profiles have used 6 GiB since a cold start with Settings and Safari
reached the 4 GiB limit. See the [CI profile table](configuration.md#ci-profiles-and-memory).
Benchmark JSON reports `cgroup_memory_limit_bytes`,
`cgroup_memory_peak_bytes` and `cgroup_memory_events`. An unlimited or
unreadable limit and an unreadable peak appear as `null`. Empty or unavailable
event data appears as `{}`. Use `gpud_shared` and the session binding to
avoid counting the same host process for multiple devices.

## Current interfaces and display behavior

- The [command table](../crates/xsim-simctl/src/command_table.rs) defines 47
  command specifications shared by `xsim rpc` and `xsim mcp` over stdio.
- [Installation](../crates/xsim-simctl/src/ipa.rs) supports unencrypted `.ipa`,
  `.zip`, device `.app` and `.xcarchive` inputs of matching architecture.
  An `.xcarchive` must contain one app in `Products/Applications`.
- JSON `POST /input` and HTTP MCP taps and swipes follow screenshot orientation.
  Binary HTTP and WebSocket touches use raw framebuffer coordinates. Text mode
  `"web"` inserts text through WebInspector into the active editable field.
- Fleet Hub provides Home, Lock, Volume Up, Volume Down, Ringer and App Switcher.
- `xsim-gpud` publishes frames after successful GPU completion. `xsim-viewer`
  keeps a two-entry LRU cache of `dma-buf` imports per stream. `serve-sim`
  caches completed PNG screenshots for repeated requests.
