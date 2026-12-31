# Changelog

See [GitHub Releases](https://github.com/StackFlip/xsim/releases) for the generated changelog. This file holds optional [upgrade instructions and highlights](docs/releasing.md#branches-and-release-notes).

## 0.1.0-preview.4

Upgrade everything together with `xtoolbox update`. Preview 4 isolates simulators from host networking, so Preview 3 `xdev` cannot open the Metro port and debug builds will fail to load JavaScript until `xdev` is updated too.

### Breaking changes

- **Simulators can no longer reach services on your host by default.** Apps still have internet access, but your machine's `localhost` ports are closed to them, and nothing on the host can connect to ports opened inside a simulator. `xdev` opens the Metro port automatically; for anything else, such as a local API server, pass the ports when booting with `XSIM_ALLOW_HOST_PORTS=3000,8081 xsim simctl boot <device>`. To restore the old shared-network behavior, boot with `XSIM_CONTAINER_NETWORK=host`.
- **Every app now runs in its own data container.** Until now, all apps in a simulator shared one directory. Apps in existing Preview 3 simulators will start without their previously saved files and settings and need to be set up again. `simctl get_app_container <device> <app> data` now points to the folder the app actually uses, and uninstalling an app deletes its data.
- **Installed runtimes must be refreshed.** Existing runtimes continue booting with the Preview 3 runtime image until you shut down your simulators and run `xsim setup --pull --refresh-runtimes` (Apple's DMG is not needed). Refreshing cannot build the new shared library cache for runtimes prepared with Preview 3; to get faster startup and lower memory usage from the cache, delete the runtime with `xsim simctl runtime delete <version>` and add it again with `xsim simctl runtime add <dmg>`.
- **`simctl launch` now returns an error when it cannot bring an app to the foreground.** On runtimes missing the app helper, it previously printed a PID even though the app never appeared. Refresh the runtime if you hit this error.

### Added

- Prepare a runtime from Apple's iOS simulator DMG alone: `xsim simctl runtime add <dmg>` no longer requires an Xcode archive or a separate signature catalog.
- Control local simulators from T3 Code (both manually and with coding agents) through `xsim gateway`. Agents can also install apps, change settings, send push notifications, read app logs, and pinch or rotate.
- `xsim mcp setup` registers the simulator tools with Claude Code, Codex and Antigravity. It shows what an agent can then do, and asks first.
- Two coding agents no longer work on the same simulator without knowing: `xsim mcp` and `xsim gateway` tell the second one who is using it. Control ends after 5 minutes without a change, and `sim_control` can take it over or release it.
- Broader iOS app capabilities: audio playback and recording, iOS speech synthesis voices, Bonjour service browsing and advertising, background downloads, and system logging (`os_log` and `Logger`).
- Apps can start, update, and end Live Activities, which appear on the lock screen.
- `simctl spawn <device> log show` prints the stored messages of apps and of Apple's libraries, and apps can read their own log with `OSLogStore`.
- `simctl launch` now supports `--console`, `--console-pty`, `--stdout=<path>`, `--stderr=<path>`, `--terminate-running-process`, and `--arch=<arch>`.
- `simctl launch --wait-for-debugger` and `simctl spawn --wait-for-debugger` start an app or a program stopped, so that breakpoints work from its first instruction. Attach with `simctl debugserver`. Refresh the runtime to use it.
- LLDB shows the function names of UIKit and other system libraries, and breakpoints in them work.
- `xsim doctor --json` names the runtimes that need a refresh in `outdated_runtimes`.
- `simctl diagnose` collects the logs of your simulators in one archive for a bug report. Look through it before you share it.
- `simctl rename <device> <name>` renames a simulator, also while it is running, and `simctl appinfo <device> <bundle id>` shows the details of one installed app.
- `simctl pbsync <source> <destination>` copies clipboard text between two simulators, or between a simulator and your computer with the name `host`.
- `simctl io screenshot` and `recordVideo` accept `--mask=alpha` and `--mask=black`, which cut the rounded corners of the screen as in Simulator.
- `simctl --set <folder>` keeps simulators in a folder of their own, as test tools do. `--set testing` and `--set previews` work too.
- `simctl spawn` passes standard input to the program, and accepts `--arch=<arch>`. What the program does not read stays available, for example to the rest of a shell loop.
- `simctl spawn` now streams output live with no timeout, stops the guest process on interrupt, and accepts simulator executables located on the host filesystem.
- Accessibility snapshots now surface system alerts and permission prompts, and list Home Screen icons and search fields as interactive controls.
- `simctl get_app_container <device> <app> groups` shows the app group folders of an app, and the name of a group shows only its folder. `simctl listapps` lists only the groups that an app really uses.
- `simctl location start` and `simctl status_bar override` accept their options with an equals sign, for example `--speed=25`, as Apple's tool does. `simctl location start -` reads the waypoints from standard input.
- `simctl list devices <text>` shows only the devices whose line contains the text, for example `booted` or `iPhone 17`.
- `simctl io screenshot --type=<type>` saves a JPEG, TIFF, BMP or GIF image.
- `simctl erase` takes several devices, `simctl push` takes the app from `Simulator Target Bundle` in the payload, and `simctl runtime delete --dry-run` only shows what it would delete.
- `xsim` warns when Linux stopped programs of a simulator for lack of memory, and `xsim compat audit --strict` fails.
- `xsim doctor` now reports outdated runtimes, missing or stale shared library caches, and exhausted host file watches.

### Changed

- Coordinate taps avoid capturing a screenshot when the simulator reports its display size, and accessibility audits and rotation checks use less memory.
- Fresh simulators reach the Home screen faster.
- Each app and iOS service of an `x86_64` simulator starts with less than half of the processor time. Refresh the runtime to use it, which builds a new shared library cache and takes some minutes.
- `simctl bootstatus` returns about 1 second sooner, because the services that start after the Home screen now start at the same time.
- Simulators now refresh at 60 Hz on every device, as in Apple's simulator on a Mac. Before, all of them ran at 120 Hz. For smoother scrolling, or to test 120 Hz animations of a ProMotion device, set `XSIM_REFRESH_CENTIHZ=12000` when you boot the simulator. It needs more of your graphics card and processor.
- Apps pause some seconds after they leave the screen, as on an iPhone, and use no processor time until they are opened again. Before, they kept running in the background. Safari and Messages are not paused yet.
- The CI profiles `lavapipe-1x` and `lavapipe-2x` may use up to 6 GiB of memory instead of 4 GiB, because Settings and Safari together reached the old limit. Set `XSIM_CONTAINER_MEMORY_MB=4096` to keep the old one.
- Downloads in apps are many times faster on a fast connection.
- Runtime preparation now builds a shared library cache. Preparation takes longer and needs about 33 GiB of free space to include the cache; with less space, preparation skips the cache and says so.
- The first accessibility snapshot after a boot now takes several seconds because iOS loads accessibility support on demand rather than at boot. Subsequent snapshots remain fast.
- `simctl bootstatus` now waits for late-starting services such as contacts, location, and the pasteboard before returning.
- Podman simulators now run as your host user instead of container root, automatically transferring ownership of existing simulator files on their first Preview 4 boot.
- `XSIM_OCI_IMAGE` now also selects the container image used to prepare a runtime, not just to boot simulators.
- Screenshots are significantly smaller on disk with identical lossless pixel output.

### Fixed

- Silent pushes reach apps: `simctl push` with `content-available` calls `application(_:didReceiveRemoteNotification:fetchCompletionHandler:)`, wakes or starts apps with the background mode `remote-notification`, and gives them up to 30 seconds. Refresh the runtime for this.
- Apps can make thumbnails of their files with `QLThumbnailGenerator`. It always failed with "Permission denied", and apps showed only a generic icon.
- Simulators now start reliably for users whose UID is not 1000, on hosts without `logind`, and on Fedora with SELinux enforcing, and render properly on hosts that cannot share graphics buffers.
- Heavy host load no longer causes `simctl list` to shut down a working simulator or causes slow app launches to be terminated prematurely.
- Replacing an active H.264 video stream on an NVIDIA GPU no longer crashes the streaming server and shuts down the simulator.
- A new simulator whose first start takes longer than about 7 minutes, for example on a busy hard disk, now reaches the Home screen instead of staying on the Apple logo.
- The share sheet shows its content instead of staying empty.
- Apps show their launch screen while they start instead of a black screen. Launch storyboards need an app whose signature covers its resources, as Xcode makes it.
- Universal builds and device builds keep the signature of their resources when they are installed, so their launch storyboards show.
- `simctl install` ends the running old version of an app, so the next launch shows the new one instead of the old one. Refresh the runtime for this fix.
- Simulators also start when the computer has no network. With Podman, starting one failed at once.
- Many more of Apple's frameworks work in apps instead of failing with a connection error: alarms, Live Text, passkey requests, Wallet, CallKit, MIDI, file providers, Shortcuts, Screen Time and Translation.
- Core Image, Metal and Vision handle video pictures (`420f` and `420v` pixel buffers) correctly, so video filters no longer give damaged pictures and text recognition finds text. Refresh the runtime for this fix.
- Apps that watch a file or folder no longer miss a change that happens while they handle the previous one, and they notice `touch`.
- One simulator uses about 40 of Linux's file watch instances (`inotify`) instead of more than 400, so several can run with the default limit of 128 and other programs keep theirs.
- An app that crashes ends at once. Before, the crash handler of the computer could hold it for seconds.
- An app with a debugger attached goes to the background and comes back. Before, the debugger stopped at an unknown signal and the app could hang. "Continue with signal" in LLDB and `gdb` now delivers the signal.
- `clonefile` works on Linux file systems that cannot share data between files, such as `ext4`: it copies the file. Before, it failed.
- `getifaddrs` lists the IPv6 addresses of the network interfaces too.
- Dispatch sources count signals correctly, and several sources can watch the same signal. Before, two signals in a row could count as three, and a second source got nothing.
- `simctl spawn` and `simctl launch --console` end when a script stops them with `kill -INT`, also when it started them in the background.
- Newly installed apps no longer miss their widgets, share extensions, and notification extensions after some starts of a simulator.
- Two-finger gestures such as pinch and rotate now work instead of dropping the second touch.
- `simctl push` waits for the notification service of a simulator that has just started, instead of failing. Refresh the runtime for this fix.
- `simctl ui <device> content_size` prints `large`, the standard size, on a new simulator instead of `unknown`. Refresh the runtime for this fix.
- `statfs` and `stat` report the same volume number for a file, as on macOS. Refresh the runtime for this fix.
- `simctl io recordVideo` now saves a complete movie when you end it with Ctrl-C, and the movie is as long as the recording. Before, it ran too fast whenever the screen stood still.
- `simctl push` refuses a payload that Apple's tool refuses: larger than 4,096 bytes, or without `aps`. `simctl status_bar override` without any value is an error too.
- When the guest runtime server crashes, the simulator now transitions cleanly to `Shutdown` and can be booted again.
- `simctl privacy <device> grant photos <bundle id>` gives an app full access to the photo library, so iOS no longer asks again when the app opens it. Refresh the runtime to use it.
