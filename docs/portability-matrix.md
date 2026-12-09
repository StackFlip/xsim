# xsim Multi-Filesystem & Dual-Engine Portability Matrix (Stage 4.4)

- **Milestone:** `Stage 4.4 (Packaging & Multi-FS Portability)`
- **Tested Binary:** Extracted `xsim` from release host tarball `xsim-0.1.0-dev-linux-x86_64.tar.gz` (`version = 0.1.0-dev`, `milestone = xsim-wave6.27e`)
- **Pinned OCI Runtime:** `localhost/xsim-runtime:wave6.27e` (`ghcr.io/stackflip/xsim-runtime@sha256:c6ee5488830f9fc28154757110fa4b0275bb8ed8e542f97102b7e5928dda84d3`, `image_id = 7020aa28aa867fbe2ebea1bb0c677864a6b2d78b0f86ab96ff6db6c441553c8a`)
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

1. **`ext4` / `xfs` `F_GETPATH` path resolution:** When backing storage lacks `btrfs` `INO_LOOKUP` ioctl support, `filesystem_private_dispatch.c` falls back cleanly via pre-indexed runtime inode lookup (`XSIM_RUNTIME_INO_INDEX` -> `ino-index.bin`) and bounded mount-tree walking scoped to `XSIM_PATH_FROM_ID_WALK_ROOTS` (`/var/lib/xsim/session:/var/lib/xsim/overlay:/var/lib/xsim/coresim`), without faking volume capabilities or scanning arbitrary host directories.
2. **XFS `ftype=1` `d_type` requirement:** Rootless `podman` overlay and Darwin `getdirentriesattr` require `d_type` support (`mkfs.xfs -n ftype=1`). Tested unprivileged via `udisksctl loop-setup` / `udisksctl mount`, with complete loop unmount/detach verified afterward.
3. **`sys_futimes` `NULL` `timeval` and `timespec` conversion (`darling-xnu` `a51a428` -> `darling` `6db0b29af`):** First live `ext4` rehearsal exposed a latent Darling bug in `sys_futimes(int fd, struct bsd_timeval* tv)` (`darling-xnu/.../bsd/impl/time/futimes.c`), which dereferenced `tv[0]` when `tv == NULL` and passed microseconds in `struct linux_timeval` to Linux `__NR_utimensat` instead of nanosecond `struct timespec`. Fixing `tv == NULL` handling and converting `tv_usec * 1000` to `tv_nsec` (matching XNU `bsd/vfs/vfs_syscalls.c:8455-8632`) eliminated all `ext4` fatal signals (`0` fatal faults across all 4 cells).
4. **Docker root-owned session file cleanup:** `xsim-simctl` removes `Docker` UID 0 session artifacts via a targeted `--user 0:0` container helper during `simctl delete`, leaving zero leftover files or containers while keeping the `simctl` host process unprivileged.
5. **Dual-engine image portability (`Podman` + `Docker`):** [`packaging/build_release.py`](../packaging/build_release.py) exports strict `oci-archive` (`xsim-runtime-wave6.27e-oci.tar`) while supporting `--load-docker` by streaming `podman save --format docker-archive` into `docker load` and verifying `RootFS.Layers` identity across all 7 layers (`docker_loaded_id = sha256:7020aa28aa867fbe2ebea1bb0c677864a6b2d78b0f86ab96ff6db6c441553c8a`).

## Release Packaging Verification Receipt

Local end-to-end packaging rehearsal via [`packaging/build_release.py`](../packaging/build_release.py) (`verify-release` passed `verified: true`):

| Artifact | Size (Bytes) | SHA-256 |
| --- | ---: | --- |
| `xsim-0.1.0-dev-linux-x86_64.tar.gz` | `8,554,029` | `669143d6dc20dc336dfcb4b63358f27903c83560fb19592adbe94d1cc3440556` |
| `xsim_0.1.0~dev_amd64.deb` | `6,472,808` | `d76be8250d32ec22e6a4225c38bb3e832d3ecb863a1f6cecb064ed18a96b73b3` |
| `xsim-gpl-source-xsim-wave6.27e.tar.zst` | `25,540,254` | `904328c42c4a6a0ddb96285d6787a93e618b2f4ddc8583be76a3f442f8aba375` |
| `gpl-source-manifest.json` | `3,544` | `9b3786c983ff32206fb011eb9a849b8a615dda2fbb9db6f87e02cc87ce8928ef` |
| `xsim-runtime-wave6.27e-oci.tar` | `199,226,880` | `be5dff1fa4d80a660d3612e0a179ee7ff1001faa22495e220459de95d88ec887` |
| `xsim-release-manifest.json` | — | `90e08a000e9e659adfd9be14d12298ff6b2f6893b2827b3d65ff83b21b19692a` |

Shared-library verification (`ldd` across extracted `bin/{xsim,xsim-serve,xsim-viewer,xsim-gpud}`): every binary dynamically links solely `linux-vdso.so.1`, `libgcc_s.so.1`, `libm.so.6` (`xsim`, `xsim-viewer`, `xsim-gpud`), `libc.so.6`, and `/lib64/ld-linux-x86-64.so.2` with zero Qt, X11, Wayland, or `libvulkan` host links, and `xsim_0.1.0~dev_amd64.deb` declares `Depends: libc6, podman | docker.io`.
