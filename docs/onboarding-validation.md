# Linux onboarding validation, 2026-12-19

**Clean installation remains blocked.** These are local development builds using the
host release packager. No version, release, image pin or Apple artifact changed.
No user-owned DMG, Xcode archive, CoreSimulator root, simulator SDK or verified
catalog was supplied to this run. An empty DMG exercises preflight only.

## Reproduction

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

## Results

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

1. Establish a supported local producer of the validated signature catalog and
   a verified source of the [CoreSimulator prerequisites](runtime-preparation.md).
   A simulator DMG alone is insufficient. Xcode sufficiency is unknown.
2. Build and inspect a candidate OCI image in isolation. Check host power bridge
   linkage, compiler and FUSE operation, image size, cold preparation and stable
   metadata after publication. The unchanged pin
   `sha256:e940c8140d34451be19aa447e27713b90af956322f394fd79ec87e4776abe424`
   still needs the packaged compatibility helper, host Python and LLVM 19.
3. Exercise the installer with release artifacts and a graphics-capable guest.
   Verify original input hashes, add, create, Home readiness with and without
   cache, screen, audit, live app and archive installs, document and certificate
   operations, debugging, hosted XCTest, interruption, retry and rollback with
   an existing runtime. None of these live acceptance gates was demonstrated.
