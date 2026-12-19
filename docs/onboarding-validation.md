# Linux onboarding validation, 2026-12-19

**The two missing inputs can be sourced locally.** The image recipe now
includes the validator and catalog builder. CoreSimulator comes from universal
Xcode. The release image pin is unchanged. The earlier Fedora VM runs used
development archives and synthetic inputs.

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

## Preparation worker on the published image base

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
The Fedora guests did not run this image.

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

## Remaining gates

1. Independently review the integrated validator and verify the eight exclusions
   against the boot and application workflows. The
   [CoreSimulator prerequisites](runtime-preparation.md) were satisfied on the
   host with Xcode 26.6 and iOS 26.5.
2. Build and inspect the complete OCI image from source. Verify the published
   host ABI, cold CLI extraction, compilation and stable metadata after
   publication on both engines. The unchanged pin
   `sha256:e940c8140d34451be19aa447e27713b90af956322f394fd79ec87e4776abe424`
   still needs a matching catalog, the compatibility helper, host Python and LLVM 19.
3. Exercise the installer with release artifacts and a graphics-capable guest.
   Verify original input hashes, add, create, Home readiness with and without
   cache, screen, audit, live app and archive installs, document and certificate
   operations, debugging, hosted XCTest, interruption, retry and rollback with
   an existing runtime. None of these live acceptance gates was demonstrated.
