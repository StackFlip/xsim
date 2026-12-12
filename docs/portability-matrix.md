# xsim Multi-Filesystem & Dual-Engine Portability Matrix (Stage 4.4)

- **Milestone:** `Stage H (M2 Folding, Multi-Arch OCI & Portability Sync) atop Stage 4.4`
- **Tested Live Binary:** Extracted `xsim` from release host tarball `xsim-0.1.0-dev-linux-x86_64.tar.gz` (`version = 0.1.0-dev`, `milestone = xsim-wave6.27e`)
- **Pinned OCI Runtime Digest:** [`pins/oci.toml`](../pins/oci.toml) (`localhost/xsim-runtime:wave6.29`, `ghcr.io/stackflip/xsim-runtime@sha256:4cde6d099e811fccfaf6dbeae74b9e9edd9fbdb35d6c2b2b31bbe258fd27bd1f`, `image_id = ddb4e3caefe327dbafd2602e7dd18b88c45938c467c6ab98bbf4b8b7b9aaf273`; Stage 4.4 4-cell FS receipts below ran on `localhost/xsim-runtime:wave6.27e` `48b4b90b2b6642ea0f4fe5d5195bdc1c2ace95c168096d276d22bc89ad6487a6`)
- **Runner:** [`runtime/run_multifs_matrix.py`](../runtime/run_multifs_matrix.py) (`schema = xsim-multifs-portability-v1`, GPU backend `hardware`, sample app `kingfisher` / `dev.stackflip.corpus.kingfisher`)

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
| `xsim-release-manifest.json` | — | `6e295711c596dda54a5f6371b26e8946087d61ca392a9aaf6d978f79d708f98c` |

Shared-library verification (`ldd` across extracted `bin/{xsim,xsim-serve,xsim-viewer,xsim-gpud}`): every binary dynamically links solely `linux-vdso.so.1`, `libgcc_s.so.1`, `libm.so.6` (`xsim`, `xsim-viewer`, `xsim-gpud`), `libc.so.6`, and `/lib64/ld-linux-x86-64.so.2` with zero Qt, X11, Wayland, or `libvulkan` host links, and `xsim_0.1.0~dev_amd64.deb` declares `Depends: libc6, podman | docker.io`.

## Multi-Arch (`linux/amd64` + `linux/arm64`) & Source Provenance (Stage H)

- **Fork pins & `-O2`:** All 8 StackFlip fork repositories pinned in [`pins/forks.toml`](../pins/forks.toml) have M2 kernel adapters folded into Darling (`darling-xnu` `emulation/xsim/`), `origin/arm64-support` merged, `mldr` `4K`/`16K` segment alignment + `commpage` `MAP_FIXED_NOREPLACE`/`PROT_READ` hardening enabled, and native `-O2` optimization across `darling`, `darlingserver`, `darling-xnu`, `darling-dyld`, `darling-libkqueue`, `darling-libplatform`, `darling-libpthread`, `libxpc`, and `apfs-fuse`.
- **Source-only adapter tree (`adapters/MANIFEST.toml`):** Zero `.S` trampolines (`anonymous_vm_forward.S`, `metal_host_trampoline.S` eliminated) and zero opaque committed Mach-O/ELF binaries; all 57 active C/ObjC/H adapters compile cleanly at `-O2` for both `x86_64` and `arm64` via [`oci/build_adapters.py`](../oci/build_adapters.py) (`xsim-provenance.json`).
- **CI multi-arch workflows:** [`.github/workflows/oci-multiarch-smoke.yml`](../.github/workflows/oci-multiarch-smoke.yml) parameterizes PR/weekly source-provenance verification, `-O2` compile-smoke, and Containerfile builds across `linux/amd64` and `linux/arm64`; live ARM64 container rebuild & Cell 3 qualification proceed in Stage F against these landed forks and OCI recipes.
- **Stage H M2 `-O2` Live Podman Verification (`linux/amd64`):** Built cleanly from source via [`oci/build_runtime_image.py`](../oci/build_runtime_image.py) (`image_id = 5d1ec48ce81457f197170a52658b51b32fa54b0ad564885d99c200fdce756225`, `digest = sha256:808d1b87ec39de270dcfad42aea316e578e1c530ef7fae209fa2c12f1aa44d97`, `39` `-O2` adapter artifacts, `xsim_provenance_sha256 = 2c0f4445ff90206b06bddacc4b67f3286219e1ec8bb8e4630e6160f2c582f5d1`, `apfs_fuse_sha256 = b8ae92028619d21dcc719c59250b6ae027f86242db0bd6c0ed8265d7cba1f95a`, `xsim_configd_host_sha256 = 41299308000fd6f2ad279da31e42ac51513e1fe57c3b6dd486dcb803784d68e3`), passed `darlingserver/tests/proc_exit_status.cpp` on host and `darling-libkqueue/test/proc-exit-status.c` live inside the container (`EVFILT_PROC` exit status, signal mapping, `NOTE_REAP`, `NOTE_PASSINGFD` negative space), and passed isolated hardened rootless Podman live smoke boot (`create` -> `boot` -> `bootstatus` `frames=1` -> `io screenshot` `3,353,155` B valid `1170x2532` PNG -> `getenv HOME` -> `listapps` `160` -> `xsim compat audit --strict` `0/0/0` across `23` session logs and `2` host logs -> `shutdown` -> `delete`, `0` residual containers/daemons).
- **Phase B Darling Upstream Sync Live Podman Verification (`linux/amd64`):** Promoted across all 7 Darling forks + nested `libxpc` into `localhost/xsim-runtime:wave6.29` (`id = ddb4e3caefe327dbafd2602e7dd18b88c45938c467c6ab98bbf4b8b7b9aaf273`, `digest = sha256:4cde6d099e811fccfaf6dbeae74b9e9edd9fbdb35d6c2b2b31bbe258fd27bd1f`) with `wave6.29-anchor` preserved; live gates passed with `10.21s` warm boot, `1.8%–2.2%` settled idle `darlingserver` CPU, `119.53 FPS` 22-swipe, `38.34 FPS` Spotlight, `45.44 FPS` Notification Center, `3.32 GB` RSS, `compat audit --strict` `0/0/0`, `0` new `XSIM_UNSUPPORTED_RPC`, and `0` `XSIM_FATAL_SIGNAL`.
