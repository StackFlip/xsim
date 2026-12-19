# Preparing an iOS simulator runtime on Linux

## Check the inputs first

The two original downloads are a **universal iOS Simulator DMG** and a
**universal Xcode XIP**. The DMG contains the simulated operating system.
Xcode contains the host simulator components and device profiles. A simulator
SDK by itself cannot replace either download. See Apple's
[component download instructions](https://developer.apple.com/documentation/xcode/downloading-and-installing-additional-xcode-components)
for the distinction between universal and Arm-only runtimes.

The release also needs a **locally generated signature catalog** for that DMG.
It is a result of validating the runtime's signed executables. Importing a
download or staging a version in xtoolbox does not perform this validation.
Check that you have a supported catalog producer before downloading Xcode.

For an existing prepared directory, use `xsim simctl runtime add /path/to/prepared`.
The directory must have a `prepared-manifest.json` and a valid runtime root.
Keep any external CoreSimulator and dyld cache directories referenced by that manifest.

For raw DMG preparation, use your own unmodified iOS 26.5 simulator DMG, an
x86_64 Linux host, a working container engine, the pinned runtime image, accessible
`/dev/fuse` and at least 20 GiB free before extraction. Allow additional space for
the image, the extracted runtime and any optional cache.

```sh
xsim simctl runtime add "$DMG" --coresim-root "$XCODE_XIP" --catalog-dir "$CATALOG"
xsim simctl list runtimes --json
```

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

The signature catalog consists of `server.v2.tsv` and `entitlements.bin`.
The TSV binds a generation and entitlement digest to 24-field records containing
image and slice hashes, code limits, identifiers, policy and validator decisions
and entitlement spans. The runtime worker checks the records and builds lookup
indexes. It checks that the entitlement pack belongs to the same generation and
that the image and slice hashes for `launchd_sim` match the selected runtime.
These consistency checks cannot authenticate an untrusted producer. The Darling
server consumes the catalog. Neither component produces the original validation
decisions. A separate validator was tested locally, outside the product.
The Apple downloads list cannot substitute for these records. Never invent entries
or copy another installation's catalog.

An external `--dyld-cache-dir` is optional for preparation. Cache-free Home
readiness is unverified. The bridges check the x86_64 trampoline instructions
and simulator kernel exports. Other iOS versions are unsupported for DMG preparation.

## Packaging and failure behavior

The CLI selects the worker from a local pinned image with label
`io.stackflip.xsim.prepare=1`. The first offline container mounts the DMG
read-only and gets FUSE access. The second runs the compiler without FUSE, using
the image's own Darling libraries and LLVM 19, the packaged Linux power bridge,
and read-only inputs. Neither receives an engine socket. Only the new staging
directory is writable on the host. The worker never relabels original inputs.
On SELinux systems the container must already have read access to those files.
An ordinary Fedora home directory may not allow it.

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
