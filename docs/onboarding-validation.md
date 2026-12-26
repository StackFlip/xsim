# Linux onboarding validation, 2026-12-19

**Both engines installed the runtime. Neither reached Home.** Fedora blocked
Darling's procfs mount with SELinux enforcing. The local candidate generated
the signature catalog and extracted CoreSimulator from universal Xcode.
The release image pin is unchanged.

## Fresh Fedora installation and first boot

The guest used the official Fedora Linux 44 Cloud Edition Base Generic
44-1.7 x86_64 image. A fresh download matched SHA-256
`28680fe5b371a5a82ebf43a31926e086a168e59949d03969c5093e7071f90b7f`
after verifying the Cloud checksum signature with the Fedora 44 key listed
below. QEMU 8.2.2 with KVM used four vCPUs, 10 GiB RAM and a
74 GiB sparse disk for each run. The separate overlays used the same clean
base with Mesa Vulkan drivers and tracing tools. The kernel was
6.19.10-300.fc44.x86_64. SELinux stayed enforcing with targeted policy
43.3-1.fc44. Mesa 26.3.2 used llvmpipe with LLVM 22.1.8. No physical GPU,
host home, shared installation or host credentials were attached.
The disposable test disks used QEMU's unsafe write cache after the first
Podman installation. These are functional checks only. They do not measure
crash durability or hardware boot performance.

The unprivileged guest user ran packaged xsim executables and a local
derivative of the published runtime image. It reused the pinned Darling
binaries and added the OCI worker and build dependencies. The image was
loaded from local media and checked by image ID. The guest network was
restricted during the tests. The original universal iOS 26.5 DMG (23F77)
and universal Xcode 26.6 XIP were presented on a separate read-only volume
with a container-readable mount context. The test supplied no SDK, catalog,
dyld cache, extracted framework or prepared runtime.

| Local candidate | SHA-256 |
| --- | --- |
| Host package before the Fedora fixes | `065ec44ad0aac508780acbef79a8282b6487ab70b180e8fce3b4d4a74e6a0c20` |
| Host package with the Podman changes | `4cc4e0ec4684f50db76f04d565fabe7b49c8db314779548d17d864ccc84e1e5e` |
| Host package with Docker mount changes | `de49b746f5bacad2b205e4086697b864fe83cc3aaf366675afb7ddf61b973435` |
| Host package for Docker deletion retry | `f513263c469b0c8110298eb41ea30ad20f5bcaa3410544d236097fda2c50fde9` |
| Compressed image archive | `751f0ddadbd186149e3328fc6353b4eb6c0f723aed2c527209c6a124178520cf` |
| Image configuration digest and Podman image ID | `d02283859aad74414798204e49874b6c96f5e7c7d3847df2c00a046a18bca1be` |
| Docker imported manifest ID | `bf681158153b9711e1980f567c558db00eeae60693d2d4d489aa85cd2d4f4cbf` |

With no runtime installed, `xsim simctl runtime add` on the DMG alone
returned 1, identified the missing CoreSimulator input and left stdout empty.
For the positive case a small test executable called the same Rust
`xsim_runtime::add_runtime` entry point with the local image ID. This
exercised FUSE extraction, offline generation, compilation, validation,
path relocation and publication. The CLI still embeds the old pin.
This test excludes the public installer, xtoolbox import and positive CLI
image selection. Listing, creation and boot used the packaged CLI directly.

### Rootless Podman 5.8.1

The first installation completed. The first launch hit a separate 60 s
engine timeout during cold user mapping, despite a 600 s status timeout.
After mapping finished, SELinux prevented the boot script from opening.
A separate container could not read the installed runtime either. The
preparation container's private SELinux category did not match the reader.

On a new overlay, xsim used a shared label for newly staged output, private
labels for the managed Podman session and sockets, and honored an extended
Podman launch timeout. Installation completed in 31 min 57 s. The catalog
contained 1,262 accepted paths and 1,258 distinct image and slice pairs.
One rejection and seven unsupported paths were excluded. The manifest and
catalog belonged to the invoking user. Three LLD version warnings matched
the host probe below. Listing the runtime and creating an iPhone 17e passed.

`XSIM_BOOTSTATUS_TIMEOUT_SECS=600 xsim simctl bootstatus "$udid" -b`
first timed out waiting for the graphics daemon. A retry initialized
Lavapipe and reached the in-container boot script. Two launches then
failed with `Cannot mount procfs: Permission denied`. The Fedora audit log
recorded a `container_t` filesystem mount denial on `proc_t` for
`darlingserver` and Unix socket connection denials for `mdns.sock`.
The device returned to Shutdown. The strict compatibility audit read zero
session logs, so it gives no evidence of compatibility. An invalid catalog
retry preserved the manifest and catalog hashes. Device deletion succeeded.
After runtime removal the listing was empty, but the SSH command ended before
the removal exit code could be collected.

Fedora retained Python 3.14.3. An executable monitor observed an explicit
control invocation of the system interpreter before preparation and no
further opens through boot and removal. Failing PATH shims were untouched.
The missing-input command was also traced with strace. The worker and boot
scripts used the image's Python. The Podman guest's sorted RPM inventory
digest was `ada1f0a0f2557901ab136d0f35d2d9a23797c1641c3e96d90fe24ee62f8d77a7`.

### Docker CLI and Moby Engine 29.10.1

Docker's containerd store reported the imported manifest digest as the
image ID. The manifest referenced the expected configuration and the
configuration bytes matched its SHA-256. The guest's sorted RPM inventory
digest was `35ffc78af6e8ca391ccb28ba6ef54e3d5d5461469185db538aebec8513d696f3`.

The first non-root extraction failed with `mountpoint /ios-mount not owned
by user`. No runtime was published. A separate session fixture confirmed
the default bind denied reads and a private label allowed them. Installing
the updated host package gave the FUSE tmpfs to the calling UID and GID
and labeled the managed session and sockets privately.

The retry installed 23F77 in 37 min 22 s with UID and GID 1000, matching
the catalog counts, ownership and three link warnings above. The strace
of the host installation recorded the test executable and three Docker
executions. The system Python monitor recorded only the control invocation
and the failing PATH shims were untouched. Listing and iPhone 17e creation
passed. Both boot attempts initialized the graphics daemon and failed with
the same procfs mount denial. The audit log also recorded the mDNS socket
denials. No device remained booted. The compatibility audit read zero logs.
An invalid catalog retry preserved the manifest and catalog pair. Runtime
removal returned 0 with an empty subsequent listing. Both Apple downloads
matched their original SHA-256 hashes after the two engine runs.

Device deletion removed the registry entry but returned 1. An empty
root-owned mode-000 OverlayFS work directory remained in the deleted
device tree. A second deletion warned and left that directory behind.
After updating the cleanup code, the same unprivileged user retried
cleanup on the existing tree. The trace showed a successful `rmdir` with
no helper process. The deleted tree was gone. Only this cleanup operation
was retested on the final package.

The final offline `just check` passed 751 Rust and 261 Python tests with
`RUST_TEST_THREADS=2` and both guests stopped. The local LLDB attach and
optional live image test were excluded. Earlier checks while a guest was
running failed two host memory admission tests. A separate parallel run
also failed the device deletion selector test. The final run used the
standard memory limits.

## Packaged catalog generation in rootless Podman

A disposable Ubuntu 24.04 image included the staged xsim worker, validator,
cryptography 41.0.7 and OpenSSL 3.0.13. The container ran offline with a
read-only root filesystem, all capabilities dropped and no engine socket.
The host mounted the original DMG with the pinned APFS driver. The container
confirmed a read-only mount of that runtime under its writable private output.

The generator took 153 seconds on the combined run and reproduced the earlier
verdict counts below. The preparation verifier installed 1,261 accepted rows
and their entitlement pack, both mode 0444. The pinned server reader loaded
zero records with a wrong entitlement digest and 1,258 distinct records
with the correct digest. This measures local catalog generation only.

In the same container, extraction from the read-only Xcode 26.6 XIP took
66 seconds. The 1,003 selected files included 124 device profiles. The worker
confirmed CoreSimulator 1051.55 and selected iPhone 17e. Both runtime indexes
built successfully with 727,771 inode entries and 1,262 file matches. The set
of all 1,258 distinct image and slice digest pairs matched the catalog exactly.

In a separate extraction probe, the published preview image at the pinned
digest mounted the original DMG read-only using its own APFS driver,
`/dev/fuse` and the extraction phase's namespace permissions. It found
`launchd_sim` and read build 23F77. This probe omitted the runtime copy.

The xsim `just check` run passed 748 Rust and 261 Python tests. The local
LLDB attach and optional live-image test were excluded from that run.

## Earlier host preparation worker on the published image base

An isolated Podman store received the public image by digest. Its image ID
matched the pin. A local Buildah layer added the staged preparation files,
LLVM 19, Clang 19, LLD 19 and python3-cryptography. The resulting test image
was 823,789,597 bytes locally, compared with 339,205,834 bytes for its base.
The optional `test_live_image_contract` passed separately against the
candidate as the image's configured user. This build reused the published
Darling binaries. It did not rebuild the forks or change the release pin.

With the real downloads and empty state, the CLI reported missing Xcode for
the DMG alone, a required external catalog for both downloads with the
unchanged pin, and a missing TSV for an explicit empty catalog directory.
All three cases exited 1 with empty stdout and no published runtime. Calling
the Rust preflight API with the candidate image instead selected the image
worker with automatic catalog generation. No Python executable appeared in
the four host preflight traces.

The unmodified `prepare_worker.py prepare` entry point ran with
`--generate-catalog`, the original XIP, the packaged Linux power bridge and
a read-only bind of the runtime on the host APFS mount. It had no supplied
catalog, extracted Xcode tree, SDK, previous installation or dyld cache.
The offline Podman invocation finished in 346.5 seconds, including container
startup and cleanup. It produced ten bridge entries, the overlay, both indexes,
the catalog pair and a v1 manifest for iOS 26.5 build 23F77. The optional
SDK-dependent appctl bridge was absent. LLD warned three times about
`libdyld.dylib` version 26.4.0 exceeding the target minimum of 11.0.
Successful linking does not establish runtime compatibility.

The Rust manifest parser, CoreSimulator and catalog directory checks passed.
The pinned server reader again loaded all 1,258 distinct accepted records and
zero after substituting an incorrect expected digest. The read-only index
matched its manifest digest and all accepted image and slice pairs. The worker
removed temporary generation evidence and left bridge files owned by the
invoking user. The original DMG and XIP retained their SHA-256 hashes.

The test exercised the worker directly on a mounted runtime to avoid another
full runtime copy. It did not publish an installation, relocate paths, exercise
the combined CLI workflow or boot a device. This was a Linux host test.
The fresh Fedora runs above used a separate build.

## Earlier host checks before image integration

The universal iOS 26.5 simulator DMG mounted read-only with the pinned APFS
driver (`ce52f68e`) and reported build 23F77. It contained the iOS runtime,
including x86_64 and arm64 slices of `launchd_sim`. It lacked the required
host CoreSimulator tree and DeviceTypes directory. The x86_64 trampoline
checks and generation of the kernel import stub passed. These checks did
not compile or link a bridge.

The universal Xcode 26.6 XIP contained
`Xcode.app/Contents/Resources/Packages/XcodeSystemResources.pkg`. The new
extractor read that package without running any installer. It selected 1,003
files (13,258,475 bytes) in 64 seconds on this host. The preparation verifier
found CoreSimulator 1051.55 and the iPhone 17e profile among 124 profiles.
Both SimFramebuffer binaries and SimulatorHID contained x86_64 slices.
The XIP also contained simulator SDK metadata. Optional SDK extraction and
appctl compilation were outside this check.

An independent offline catalog builder at revision `311f75f3` ran from
isolated temporary storage using host Python 3.12.3, cryptography 41.0.7
and OpenSSL 3.0.13. It used the root certificate embedded in the signed
`launchd_sim` only after matching its DER SHA-256 to the validator's independent
Apple root pin. No previous installation, catalog or developer cache supplied
any validation result. This run predated the packaged validator.
The policy does not evaluate certificate expiration and reports
unavailable revocation evidence as unknown.

The scan took 285 seconds with zero inventory errors. Of 1,269 executable
images, 1,261 were accepted, including SpringBoard, launchd_sim, installd and
lsd. One was rejected and seven were unsupported, including
`launchd_sim_trampoline`. None of the eight was added to the catalog.
The results indicate coverage of this validation policy only.

The xsim preparation verifier accepted the generation and entitlement pack,
including the image and slice check for `launchd_sim`. Building both indexes
against the read-only runtime yielded 727,771 inode entries and 1,262 file
matches. Some paths contain identical images. All 1,258 distinct image and
slice digest pairs from the catalog matched, with no missing pair. A standalone
test compiled the unmodified `SignatureCatalog` reader at the pinned server
revision `4bf09482`. It loaded zero records for an incorrect entitlement
digest and all 1,258 distinct records for the generated pair.

Both original downloads retained their initial SHA-256 hashes. These checks
used temporary files on the host and did not install a runtime or start a
device. They establish local derivation and reader compatibility. The
installer, image build, cache-free boot and Home readiness remain unproven.

For the CLI preflight, the engine was intentionally absent from `PATH`
to avoid launching a container. With the real DMG alone, the CLI reported
missing CoreSimulator, catalog and engine. Adding `--coresim-root` with
the XIP cleared the CoreSimulator diagnostic. Adding `--catalog-dir` with
the generated pair left only the missing engine. All three commands exited
1 with empty stdout and left the runtime uninstalled.

The follow-up xsim `just check` passed 746 Rust tests and 258 Python tests.
The local LLDB attach and live OCI image tests did not run.

## Earlier Fedora VM tests

### Reproduction

Fedora Linux 44 Cloud Edition, Base Generic 44-1.7 x86_64, kernel
6.19.10-300.fc44.x86_64. The 583729152-byte qcow2 matched the SHA-256 from
[Fedora release metadata](https://fedoraproject.org/releases.json).
After the first runs, `gpgv` verified the [Cloud checksum](https://download.fedoraproject.org/pub/fedora/linux/releases/44/Cloud/x86_64/images/Fedora-Cloud-44-1.7-x86_64-CHECKSUM)
using Fedora 44 key `36F612DCF27F7D1A48A835E4DBFCF71C6D9F90A6` from
[Fedora](https://fedoraproject.org/fedora.gpg), and the disk matched the signed
SHA-256 before the final reruns. QEMU 8.2.2 used KVM, host CPU (i7-9750H),
two vCPUs, 3072 MiB RAM and independent 55 GiB sparse overlays, initially
54 GiB free. SELinux stayed enforcing with targeted policy 43.3-1.fc44.
The guests had /dev/fuse and working user namespaces. There was no GPU passthrough,
display or Mesa Vulkan driver. This configuration is for functional preflight,
below the memory requirement for full boot.

The base included Python 3.14.3 and Podman 5.8.1. The Docker guest installed
Moby Engine and Docker CLI 29.3.0 from Fedora packages. All product commands ran
as the unprivileged Fedora user. The local host archives arrived on read-only
ISO media. No host home, device state, credentials, source checkout or developer
runtime was mounted. The candidate ran with a failing python3 first on PATH
and execve tracing. Python remained available to Fedora services.

| Local input | SHA-256 |
| --- | --- |
| Fedora base | `28680fe5b371a5a82ebf43a31926e086a168e59949d03969c5093e7071f90b7f` |
| Host archive rebuilt at v0.1.0-preview.3 | `1756f0b90ceff713e59a82e2d1a1be70b4a592eeb58bf2636a029275d837878e` |
| Candidate host archive based on 951d425, before the empty-directory and SELinux staging fixes | `cb273fe115932b12b479e65ab199faf49c46b45c7eaa36be730640c65670252a` |
| Candidate host archive after both fixes | `fd4b480ef74bc72b52c2b084de4552c872b2b56d25a4ca6b25f2912bfd23fbda` |
| xdev 4f90391, stripped development executable | `c73772043acc59c51a0e95d29d51265e2f41c5efa982b0310fcd210e4d313a0f` |

The preview.3 archive had 14 entries and no preparation helper. The candidate
had 85 entries including the helper, imports, adapter sources and Linux power
bridge. Both archives used development-profile binaries. They do not identify
published release assets.

### Results

With empty state, `xsim simctl runtime add ios.dmg` exited 1. Preview.3 reported
missing CoreSimulator frameworks and profiles, the signature catalog, the
preparation helper, clang-19, ld64.lld and llvm-objdump-19. The candidate
reported the missing Apple inputs and catalog before engine inspection.
The absence of a compiler error at this step does not establish that the
unchanged pinned image supports containerized preparation.

| Probe | Rootless Podman | Docker group user |
| --- | --- | --- |
| Engine info and `unshare -Ur true` | Pass | Pass |
| Empty DMG with missing inputs | Expected exit 1 | Expected exit 1 |
| `xsim simctl list runtimes --json` | Empty, exit 0 | Empty, exit 0 |
| xdev native plutil JSON stdout, binary in place and raw extraction | Pass | Pass |
| Internal document import into a fixture | 6 bytes, 501:501 in Podman namespace | 6 bytes, 1000:1000 |
| Python executables seen in those six candidate command traces | 0 | 0 |
| Prepare real DMG and boot to Home | Blocked | Blocked |

The initial installed package inventories (`rpm -qa | sort | sha256sum`) were
`8110517eaedbc5ef7c3dc4d323607387d319c5f1a340ffff7cf6b892d9da1b9b`
for Podman and `d570394e36456749a845e9a19801af0e03d2425059832b51f1f64ffa13d1b073`
for Docker. The trace used a standalone strace on the test medium. Docker also
installed strace 6.19-1.fc44. Only the inventory hashes and relevant package
versions were retained.

### SELinux and container probes

The two engine runs started from different clean overlays. The final Docker
retest used a child of its powered-off guest after package installation with a
new fixture directory. The final Podman retest started from the base again.

In both guests, a disposable BusyBox container was denied writes to a normal
home directory bound with `:rw`. Podman also denied a read of a synthetic
`user_home_t` input even after fixing the output label. With an already
container-readable synthetic input (`container_file_t`) bound `:ro` and a
private empty staging directory bound `:rw,Z`, both engines wrote six bytes
owned by 1000:1000. The second probe passed `/dev/fuse` to the container
and ran `head -c 0 /dev/fuse` with the extraction options on both engines.
These were permission probes
using a local fixture image, without an APFS mount or the real runtime image.
The access failures were visible to the commands. No AVC log was collected.
Original inputs must remain read-only and must never be relabeled by xsim.

## Additional checks

In an isolated host environment, the unmodified xtoolbox at `e143542` imported
a synthetic UDIF fixture with `apple import --copy` and reserved 26.5 with
`apple stage-runtime`. Raw add correctly refused missing inputs. Through
xtoolbox, adding a synthetic prepared directory into that reservation succeeded,
list returned one entry, duplicate add failed, and deletion returned the list to
empty. This checks the CLI contract only.

Both xsim and xdev passed `just check`. Rust reported 744 passes in xsim
and 601 in xdev. The local LLDB attach test was ignored. The xsim Python
suites passed 214 runtime, 21 packaging and 21 OCI tests with one additional
live-image test skipped. Offline coverage includes archive and download limits, invalid links,
truncation, document identity and overwrite checks, certificate persistence and
reset, preflight failures, interrupted staging and collision handling. A small
worker fixture used synthetic inputs and substituted compiler outputs to exercise
indexing, overlay construction and manifest generation without a dyld cache.
The fixture rejected 26.4. It does not establish cache-free boot or real 26.5
bridge compatibility.

## Desktop VM portability and 4-cell validation (2026-12-20 to 2026-12-21)

All 11 planned desktop VMs plus the CachyOS `linux-cachyos-eac` (EAC v2)
kernel variant were installed and tested on disposable overlays using
unmodified user-supplied Apple iOS 26.5 (`23F77`) and Xcode 26.6 downloads
mounted strictly read-only. Release pins in `pins/oci.toml` and
`pins/forks.toml` remain unchanged. See [portability-matrix.md](portability-matrix.md)
for the per-distribution table.

Key host/runtime fixes landed on `linux-simulator-onboarding` during this
campaign (`83f480c` through `dfa28bd`):

- `83f480c` — Account for reserved RAM and slow cold starts on Linux guests (`15/11/7 GiB` thresholds, `gpud` and Podman launch timeouts).
- `8c47727` — Limit FUSE privileges to runtime unpack and exclude staging from indexing (`.trackerignore`).
- `0463020` — Skip ext4 `lost+found` only at the prepared runtime root.
- `8761332` — Size cache-free boots at `8 GiB` on `11 GiB` hosts and admit matching launch options.
- `13ab503` — Retire auto-selected Lavapipe after the last device disconnects.
- `a0233c8` — Allow bounded host swap during cache-free app startup.
- `951d0d4` — Document launch PID and SpringBoard activation without `appctl`.
- `a2ad4cc` — Disable SELinux container labels (`--security-opt label=disable`) for Darling boots on enforcing hosts while keeping host SELinux Enforcing.
- `8060657` — Confirm live SpringBoard Home when migration preferences are missing.
- `ec9a82b` — Give cold accessibility clients time to register before capturing snapshots.
- `d5efd53` — Use Docker's bootstrap group when the caller (UID 1000) is already a member (Calamares primary GID 1001).
- `dfa28bd` — Disable guest transparent huge pages (`PR_SET_THP_DISABLE`) and raise cache-free bounded swap headroom to `8 GiB` (eliminating `anon_thp` inflation on `THP=always` distros).

### 4-cell CPU architecture summary

| Cell | Linux host | iOS simulator slice | Execution path | Status |
| --- | --- | --- | --- | --- |
| Cell 1 | `x86_64` | `x86_64` (iOS 26.5) | Native `x86_64` Darling OCI | Live-verified across all 9 `x86_64` desktop VMs plus `linux-cachyos-eac` (EAC v2, 21/21 local `eac-status` checks). Ubuntu 26.04, Fedora 45 GNOME/KDE (SELinux Enforcing), Debian 13.8 (`trixie-backports` 7.2.11), and Linux Mint 27 (X11) passed both Podman and Docker. openSUSE Tumbleweed passed Docker first try and Podman intermittently after enabling user cgroup delegation and `crun`. EndeavourOS and CachyOS passed Docker first try after `dfa28bd`. Omarchy 4.6.1 (Hyprland Wayland) passed Podman first try and verified tiled Wayland viewer and Indigo input on both engines. |
| Cell 2 | `ARM64` | `x86_64` (iOS <= 26.5) | ARM64 `darlingserver` and `mldr` with FEXCore linked in | Tested under QEMU TCG (`max,pauth=off,sve=off,sme=off`; not native ARM64 hardware). Host prerequisites (4 KiB pages, 48-bit VA, `FEAT_FP`, `FEAT_CRC32`, `PROCMAP_QUERY`, `SIGRTMIN=34`, direct `0x7fffffe00000` reservation) passed on both Ubuntu 26.04 ARM64 and Fedora 45 ARM64. Fedora `fex-emu-2604-1.fc45` ran static `x86_64` ELF directly and via `binfmt_misc` with translated `PROCMAP_QUERY` and `SIGRTMIN=34`, but stock FEX returned `EEXIST` at `0x7fffffe00000` (stack/commpage overlap), so the translator is linked into `mldr` instead of using an installed FEX. With it, 9 of 9 test programs pass, and SpringBoard and PosterBoard draw 1170x2532 frames (boot screen; first frame after 725 s in emulation). The Home screen was not reached in 45 minutes. Open: real ARM64 hardware, Home screen, app launch, GPU, and a pinned image. |
| Cell 3 | `ARM64` | `ARM64` (iOS 26.5/27+) | Native `ARM64` Darling OCI | Cross-compiled `aarch64-unknown-linux-gnu` host binaries (`xsim`, `xsim-serve`, `xsim-viewer`, `xsim-gpud`) passed `ldd` allowlist, `xsim doctor` engine/FUSE checks, native `linux/arm64` Podman and Docker smoke, and GNOME Wayland `xsim viewer` XSFR rendering on both Ubuntu 26.04 ARM64 and Fedora 45 ARM64 (SELinux Enforcing, zero blocking AVCs). `oci/build_runtime_image.py --arch arm64` builds a complete `linux/arm64` Darling image on `x86_64` (two clean builds, 6455 identical files). In an Ubuntu 26.04 ARM64 VM under QEMU TCG, with extended timeouts, it runs arm64 iOS 26.5 `launchd_sim`, SpringBoard and backboardd and draws the boot screen; the first start did not finish in 47 minutes. The image is not pinned. Open: real ARM64 hardware, Home screen, app launch, GPU, iOS 27. |
| Cell 4 | `x86_64` | `ARM64` (iOS 26.5/27+) | `mldr-arm64-jit` (Dynarmic A64) | Boots arm64 iOS 26.5 to the Home screen; Settings, Safari and Maps draw and `openurl` works (Podman, 12 GB memory limit, almost all of it used). Much slower than `x86_64` iOS. Needs an image built with `WITH_DYNARMIC`, which is off by default. On iOS 27, single programs and `launchd_sim` with four daemons run. Open: app install, Docker, map tiles, full iOS 27 boot. |

## Remaining gates

1. Independently review the integrated validator and verify the eight exclusions
   against the boot and application workflows. The
   [CoreSimulator prerequisites](runtime-preparation.md) were satisfied on the
   host with Xcode 26.6 and iOS 26.5.
2. Build and inspect the complete `linux/amd64` OCI image from source. Verify
   the published host ABI, cold CLI extraction, compilation, and stable
   metadata after publication on both engines. The unchanged pin
   `sha256:e940c8140d34451be19aa447e27713b90af956322f394fd79ec87e4776abe424`
   still needs a matching catalog, compatibility helper, host Python, and
   LLVM 19.
3. **Cell 3 (`ARM64` Linux x `ARM64` iOS 26.5/27+) and ARM64 release stack:**
   Build, inspect, publish, pin, and live-boot-qualify the `linux/arm64`
   Darling runtime OCI image (`oci/build_runtime_image.py --arch arm64`)
   alongside packaged `aarch64` Linux release artifacts for `xsim` (and
   coordinated `xtoolbox` and `xdev` ARM64 releases).
4. **Cell 4 (`x86_64` Linux x `ARM64` iOS 27+):** Wire `mldr-arm64-jit`
   (`guest/arm64-jit`) into live Darwin Mach-O loading, syscall dispatch,
   commpage/`TPIDRRO_EL0` handling, and `launchd_sim` boot.
5. **Cell 2 (`ARM64` Linux x `x86_64` iOS <= 26.5 via FEX-Emu):** Implement
   and verify FEX loader commpage pre-reservation at `0x7fffffe00000`
   (resolving the stock-FEX `EEXIST` overlap observed on Fedora 45 ARM64)
   and qualify `x86_64` Darling container execution on physical ARM64
   hardware.
6. **Distro-specific and cache-free reliability follow-ups:** Surface missing
   user cgroup v2 `memory`/`cpu` delegation (openSUSE Tumbleweed's vendor
   `Delegate=` drop-in) in `xsim doctor`, investigate `ananicy-cpp` nice-10
   throttling of rootless Podman on CachyOS, investigate Debian 13 stock
   `6.12` kernel `launchd_sim` failure vs `7.2` backports, and reduce
   intermittent cache-free guest `libswiftCore`/`SpringBoard` faults under
   Lavapipe.
