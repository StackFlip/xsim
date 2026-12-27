# Preparing an iOS simulator runtime on Linux

## Check the inputs first

The only Apple download is a **universal iOS Simulator DMG**, which contains the
simulated operating system. The screen library, the touch library and the iPhone
descriptions that Apple ships inside Xcode are replaced by our own. You still
need Xcode to build apps. See Apple's
[component download instructions](https://developer.apple.com/documentation/xcode/downloading-and-installing-additional-xcode-components)
for the distinction between universal and Arm-only runtimes.

The preparation image built from this tree can generate a **signature catalog**
from the DMG's signed executables. It needs no third download or previous runtime.
The currently pinned preview image lacks this capability. It requires a trusted
catalog for the exact runtime, host Python 3 and LLVM 21.

For an existing prepared directory, use `xsim simctl runtime add /path/to/prepared`.
The directory must have a `prepared-manifest.json` and a valid runtime root.
Keep any external CoreSimulator and dyld cache directories referenced by that manifest.

For raw DMG preparation, use your own unmodified iOS 26.5 simulator DMG, an
x86_64 Linux host, a working container engine, the pinned runtime image, accessible
`/dev/fuse` and at least 25 GiB free before extraction. With 33 GiB free,
preparation also builds the shared library cache described below. The runtime
image needs its own space.

With an image that advertises both `io.stackflip.xsim.prepare=1` and
`io.stackflip.xsim.catalog=2`, leave `XSIM_CATALOG_DIR` unset to generate locally.

```sh
xsim simctl runtime add "$DMG"
xsim simctl list runtimes --json
```

At the end, `xsim` starts one device to make the first start of new devices faster.
See [Boot and readiness](configuration.md#boot-and-readiness) for how to switch that off.

An `x86_64` computer must translate the code of an `arm64` runtime. The first device
therefore also records which parts of the system libraries programs use, and opens
two apps for that. `xsim` then translates these parts once, in about a minute, into
files next to the library cache (0.7 GB). All programs share them. A refresh for
another image translates the same parts again without a new recording.

To supply an existing pair, add `--catalog-dir "$CATALOG"` or set
`XSIM_CATALOG_DIR`. The flag takes precedence. Invalid inputs fail preparation
without falling back to generation.

### Images that still need Xcode

An image without the label `io.stackflip.xsim.xcode=optional` cannot do this yet.
Preparation then stops before unpacking and asks for `--coresim-root "$XCODE_XIP"`
or `XSIM_CORESIM_ROOT`, a **universal Xcode XIP**. With a newer image the option
is allowed and changes nothing but the version text that iOS reports.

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
An SDK directory alone does not satisfy this contract.

The runtime image contains a compiled `xsim-appctl`, built with the headers in
Darling's source. No Apple SDK is needed. Only when you run
`runtime/prepare_runtime.py` outside the image, set `XSIM_IOS_SDK` to a directory
with those headers or to an iPhoneSimulator SDK. It must contain
`SDKSettings.plist`. Without it, operations that require appctl remain unavailable.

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

## The shared library cache

Without a shared library cache, every simulator process loads its system
libraries one by one, and starting a simulator or an app takes longer. The DMG
contains Apple's cache builder. Preparation keeps the builder and its two
order files (4 MB) under `sim-resources`, runs it in Darling and stores the
result (4.4 GiB) under `dyld-cache` in the prepared runtime. The builder's
container has the access of a simulator boot, no network, and can write only
to the new cache directory.

Three system libraries of a simulator come from the host: the kernel,
platform and pthread libraries, here from Darling in the runtime image. On
`x86_64` the cache holds them too when the image's kernel library does not
interpose functions. Apple's builder excludes interposing libraries and their
dependents. For an interposing kernel, preparation uses stand-ins for all three
libraries so the rest of the cache can still be built. With stand-ins, the
loader patches every use of those libraries in every process. This accounts
for 60 percent of the work of a program start. When the cache holds the real
libraries, the manifest records their UUIDs and how the cache names them. Each
boot compares the UUIDs with the image it runs in, and tells the loader about
the cached libraries only if all three are the same. With another image the
simulator works, but its programs start slower. A refresh therefore builds a
new cache when the image has other libraries. That takes some minutes and 5 GB
of free space; the old cache stays if the build fails. On `arm64` the cache is
still built with empty stand-ins for the three libraries.

After the build, `xsim` puts two lists of the cache in the order in which
Apple's loader searches them ([cache_order.rs](../crates/xsim-runtime/src/cache_order.rs)).
An empty program loads about 500 libraries, and the loader compares names and
patches bindings for each of them in every process. With the ordered lists, a
program starts with about a quarter less processor time. The order changes no
content. A refresh orders the cache of an older version once: it writes a new
copy of each file, which needs 1 GB of free space, and then replaces the old one.

The runtime also works without a cache. If the builder fails, or less than 10
GiB is free after the extraction, preparation says so and continues. A later
`xsim setup --refresh-runtimes` for a new image tries again with the kept
builder. Pass `--dyld-cache-dir` to use an existing cache of the same runtime
files instead. A runtime that an older version prepared has no kept builder.
It gets its cache only when it is deleted and added again from the DMG; a
refresh and `xsim doctor` say so. The cache records the inode and modification time of each
library, so it is valid only for the files it was built from.

## Host and version support

On Fedora 44 with SELinux enforcing, both engines installed a runtime
without a cache but Darling failed to mount procfs before Home. See the
[Fedora validation record](onboarding-validation.md).
The bridges check the x86_64 trampoline instructions
and simulator kernel exports. Other iOS versions are unsupported for DMG preparation.

## Packaging and failure behavior

The CLI selects the worker from a local pinned image with label
`io.stackflip.xsim.prepare=1`. The first offline container mounts the DMG
read-only and gets FUSE access. Only this unpack worker requests `SYS_ADMIN`
and `apparmor=unconfined` for mounting and unmounting the DMG. Both workers
drop other capabilities. The cache builder runs between them as described
above. The second worker always sets `no-new-privileges`.
The unpack worker sets it under Podman only: under Docker it runs as the
invoking user, holds no capabilities itself and can mount the DMG only
through the image's setuid `fusermount3`, which that option disables.
The second generates the catalog when requested,
extracts CoreSimulator and runs the compiler without FUSE, using
the image's own Darling libraries and LLVM 21, the packaged Linux power bridge,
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
and LLVM 21. The compatibility helper and adapter sources ship under
`share/xsim`. The CLI runs the helper automatically. Building the host packages
requires a C compiler, pkg-config and libsystemd development headers.
The host power bridge uses libsystemd at runtime.

The CLI translates paths in the manifest and publishes by directory rename.
An empty version directory reserved by `xtoolbox apple stage-runtime` is acceptable.
A populated runtime is preserved. Incomplete staging directories are hidden
from discovery, including after abrupt termination. Retry with the same inputs
after correcting the error. The next preparation removes what a killed one left.

## Updating an installed runtime

A prepared runtime names the image it was prepared for, and its devices keep
booting with that image after `xsim` is updated. To move installed runtimes to
the image of the current version, shut their devices down and run:

```sh
xsim setup --pull --refresh-runtimes
```

This rebuilds the bridges and overlay from the unpacked Apple files of the
installed runtime. It does not need the DMG or an
Xcode archive, so these can be deleted once a runtime is prepared. A directory
passed as `--coresim-root` is not copied and must stay. The Apple files are
mounted read-only and move into the new directory only after the new parts are
complete. A failed refresh leaves the installed runtime as it was. If the
process is killed in the middle of that move, the next refresh undoes it.
`xsim doctor` reports runtimes that were prepared for another image.

When generating a catalog, the worker records a digest of the unpacked tree
during indexing and binds it to the catalog and index files in
`catalog-refresh.sha256`. Only a refresh can reuse them. The first refresh of
an older installation verifies everything.
A missing or damaged record, a changed verifier, policy, dependency, generator
or architecture, or any change to the inventory triggers full verification.

Keep the runtime and its generated files private and unchanged during refresh.
The worker compares every name and each file's inode, size, mtime and ctime.
The root device number can change after remounting, so the worker only
checks that every entry shares the root's device. A tree spanning devices
always requires full verification. Replacing the entire filesystem with one
that preserves all of those identities, or altering a file while preserving
them, will go unnoticed. Ordinary timestamp tools can restore mtime but
cannot set Linux ctime. Offline filesystem
edits or privileged system clock changes can defeat this check. The record
detects accidental corruption. Anyone who can rewrite both it and the generated
files can forge a match.

Devices of an older xsim keep their apps and data. Podman simulators of Preview 3 ran as root of
the container, so the first boot after an update gives the files of that device to your user.
Preview 3 can still boot the device afterwards.

See the [Fedora validation record](onboarding-validation.md) for tested commands,
SELinux access requirements and remaining installation blockers.
