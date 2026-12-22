# Preparing an iOS simulator runtime on Linux

## Check the inputs first

The two original downloads are a **universal iOS Simulator DMG** and a
**universal Xcode XIP**. The DMG contains the simulated operating system.
Xcode contains the host simulator components and device profiles. A simulator
SDK by itself cannot replace either download. See Apple's
[component download instructions](https://developer.apple.com/documentation/xcode/downloading-and-installing-additional-xcode-components)
for the distinction between universal and Arm-only runtimes.

The preparation image built from this tree can generate a **signature catalog**
from the DMG's signed executables. It needs no third download or previous runtime.
The currently pinned preview image lacks this capability. It requires a trusted
catalog for the exact runtime, host Python 3 and LLVM 19.

For an existing prepared directory, use `xsim simctl runtime add /path/to/prepared`.
The directory must have a `prepared-manifest.json` and a valid runtime root.
Keep any external CoreSimulator and dyld cache directories referenced by that manifest.

For raw DMG preparation, use your own unmodified iOS 26.5 simulator DMG, an
x86_64 Linux host, a working container engine, the pinned runtime image, accessible
`/dev/fuse` and at least 20 GiB free before extraction. Allow additional space for
the image, the extracted runtime and any optional cache.

With an image that advertises both `io.stackflip.xsim.prepare=1` and
`io.stackflip.xsim.catalog=2`, leave `XSIM_CATALOG_DIR` unset to generate locally.

```sh
xsim simctl runtime add "$DMG" --coresim-root "$XCODE_XIP"
xsim simctl list runtimes --json
```

To supply an existing pair, add `--catalog-dir "$CATALOG"` or set
`XSIM_CATALOG_DIR`. The flag takes precedence. Invalid inputs fail preparation
without falling back to generation.

For a raw DMG, `--coresim-root` also accepts an expanded `Xcode.app`, the
`Contents/Resources/Packages/XcodeSystemResources.pkg` inside that app, or an
existing extracted tree. Use only original archives whose provenance you have
verified. The extractor checks archive structure and sizes and does not authenticate
the XIP or package signature. It reads XAR, PBZX and portable ASCII cpio streams
and selects regular files without running installer scripts. With an archive
source the selected assets live under `CoreSimulator` in the staged runtime.
Other package encodings are unsupported.

An extracted tree must contain the following files under
`Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/`.

- `Frameworks/SimFramebuffer.framework/Versions/A/SimFramebuffer`
- `Resources/Info.plist`
- `Resources/Platforms/iphoneos/Library/PrivateFrameworks/SimFramebuffer.framework/SimFramebuffer`
- `Resources/Platforms/iphoneos/Library/Frameworks/SimulatorHID.framework/SimulatorHID`

It also needs a device profile under
`Library/Developer/CoreSimulator/Profiles/DeviceTypes/*.simdevicetype/Contents/Resources/profile.plist`.
An SDK directory alone does not satisfy this contract. Set `XSIM_IOS_SDK` to a
matching iPhoneSimulator SDK with `SDKSettings.plist` to build the optional
`xsim-appctl` bridge. Without it operations that require appctl remain unavailable.

Without this bridge, `simctl launch` can still spawn a bundle executable. The
reported PID confirms process creation only. This path does not ask FrontBoard
to bring the app to the foreground. On iOS 26.5, launching
`com.apple.Preferences` this way returned a PID while Home remained visible.
For a UI check, wait for Home and use
`xsim simctl a11y tap "$udid" --label Settings` to open Settings through
SpringBoard. Wait for the settings list to appear. The status bar can be
visible while the rest of the screen is still black.

## What the catalog verifies

The offline worker mounts the extracted runtime read-only. It reads the root
certificate from `launchd_sim` and checks its SHA-256 against the policy pin
before using it. It validates executable pages, signed metadata, CMS signatures
and the signer chain. Only accepted records enter the server catalog.
Preparation fails if either `launchd_sim` or SpringBoard is missing or fails
validation. This policy does not evaluate expiration. With no authenticated
revocation evidence, revocation status is unknown.

The signature catalog consists of `server.v2.tsv` and `entitlements.bin`.
The TSV binds a generation and entitlement digest to 24-field records containing
image and slice hashes, code limits, identifiers, policy and validator decisions
and entitlement spans. The runtime worker checks the records and builds lookup
indexes. It checks that the entitlement pack belongs to the same generation and
that the image and slice hashes for `launchd_sim` match the selected runtime.
These consistency checks cannot authenticate an external producer. Use only
a trusted local pair for that runtime. The Darling server reads the pair at boot.

An external `--dyld-cache-dir` is optional for preparation. On Fedora 44 with
SELinux enforcing, both engines installed a runtime without that input but
Darling failed to mount procfs before Home. See the
[Fedora validation record](onboarding-validation.md).
The bridges check the x86_64 trampoline instructions
and simulator kernel exports. Other iOS versions are unsupported for DMG preparation.

## Packaging and failure behavior

The CLI selects the worker from a local pinned image with label
`io.stackflip.xsim.prepare=1`. The first offline container mounts the DMG
read-only and gets FUSE access. Only this unpack worker requests `SYS_ADMIN`
and `apparmor=unconfined` for mounting and unmounting the DMG. Both workers
drop other capabilities. The second worker always sets `no-new-privileges`.
The unpack worker sets it under Podman only: under Docker it runs as the
invoking user, holds no capabilities itself and can mount the DMG only
through the image's setuid `fusermount3`, which that option disables.
The second generates the catalog when requested,
extracts CoreSimulator and runs the compiler without FUSE, using
the image's own Darling libraries and LLVM 19, the packaged Linux power bridge,
and read-only inputs. Neither receives an engine socket. Only the new staging
directory is writable on the host. The worker never relabels original inputs.
On SELinux systems the container must already have read access to those files.
An ordinary Fedora home directory may not allow it.
The new staging directory uses the shared container label (`:rw,z`) so the
second worker and later device containers can read the generated files.
The Docker extraction worker runs with the invoking UID and GID. Both
engines mount the DMG on a directory the worker creates below `/tmp`.
Ubuntu applies its host AppArmor policy for `fusermount3` inside the
container and rejects mount points outside a short list that includes `/tmp`.

Boot mounts the installed runtime read-only and requests private labels
(`:rw,Z`) for the managed session and socket directories. When
`/sys/fs/selinux/enforce` reports `1`, xsim passes `--security-opt label=disable`
to Podman and Docker for the Darling boot container only. This removes
SELinux container isolation for that session so Darling can mount procfs and
connect to the host mDNS socket. The host stays enforcing. The seccomp
profile, capability limits and user mapping still apply. Preparation workers
keep their normal SELinux confinement.

Older images, including the unchanged preview pin, still require host Python 3
and LLVM 19. The compatibility helper and adapter sources ship under
`share/xsim`. The CLI runs the helper automatically. Building the host packages
requires a C compiler, pkg-config and libsystemd development headers.
The host power bridge uses libsystemd at runtime.

The CLI translates paths in the manifest and publishes by directory rename.
An empty version directory reserved by `xtoolbox apple stage-runtime` is acceptable.
A populated runtime is preserved. Incomplete staging directories are hidden
from discovery, including after abrupt termination. Retry with the same inputs
after correcting the error. A hard kill may leave staging data consuming space.

See the [Fedora validation record](onboarding-validation.md) for tested commands,
SELinux access requirements and remaining installation blockers.
