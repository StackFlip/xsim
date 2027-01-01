# Apple Simulator parity on Linux

The [current OCI pin](../pins/oci.toml) uses `localhost/xsim-runtime:v1-dev`.
Historical verification results identify the image used for each run by ID.

## 1. Why Linux requires layer parity

A successful launch exercises the loader, Mach IPC, system services and display.
It says little about whether a debugger can read a thread or a UI test can find
a button. Each rating below applies only to the behavior in that row.

| Layer | macOS Simulator | xsim on Linux |
| --- | --- | --- |
| Kernel interfaces | XNU provides Mach IPC, BSD syscalls, signals and threads. | Darling translates these interfaces on Linux. The [compatibility matrix](compatibility-matrix.md) separates tested operations from intentional refusals. |
| CPU | Native `arm64` on Apple silicon. | The live baseline is `x86_64` host to `x86_64` iOS 26.5. ARM64 execution has separate qualification below. |
| Graphics | Metal on the Apple GPU. | Host `xsim-gpud` runs `metal2vulkan` and owns IOSurfaces backed by `dma-buf` or `memfd`. NVIDIA GTX 1660 Ti (`hardware`) and Mesa `lavapipe` (software) have live results. RADV and ANV have unit coverage only. |
| Launch services | CoreSimulator manages the Apple runtime's daemon set. | `launchd_sim` starts a staged set of jobs, with deferred and on-demand services. Tier A covers cold and warm boot. Tier B resumes a retained device. |
| Control and display | `xcrun simctl`, CoreSimulator and SimulatorBridge. | `xsim-simctl` handles CLI arguments, output and exit codes. `xsim-appctl` runs guest operations. Host `serve-sim` handles remote display and input. |

The user supplies the unmodified Apple runtime on a read-only DMG. Apple's
`dyld_sim`, `launchd_sim`, SpringBoard and `backboardd` run inside an upstream
OCI container (rootless Podman by default, or Docker). The [fork pins](../pins/forks.toml)
cover `darling`, `darlingserver`, `darling-xnu`, `darling-dyld`, `darling-libkqueue`,
`darling-libplatform`, `darling-libpthread` and the read-only `apfs-fuse` driver.
Darling also pins `libxpc` as a submodule.

On Linux, [xsim-viewer](../crates/xsim-viewer/src/) uses `winit` and `ash` for the
desktop viewport. [xsim-serve](../crates/xsim-serve/src/http.rs) offers H.264
and MJPEG. The display runs at 60 Hz on every device, as in Apple's simulator, unless
`XSIM_REFRESH_CENTIHZ` asks for another rate.
The stream target defaults to 60 FPS independently. See the
[video settings](configuration.md#h264-selection-and-pacing) for encoder
selection and per-stream rate controls.

**ARM64 evidence.** The [iOS 27.2 scan](ios27-arm64-scan.md) found no `x86_64`
slices. The clean-room [ARM64 JIT and AOT cache](../guest/arm64-jit/) passed
15/15 QEMU differential cases in [Stage F](roadmap.md). The workspace
cross-compiles for `aarch64-unknown-linux-gnu`. [Cross-architecture tests](../runtime/test_cross_arch.py)
cover ABI and build contracts. A live iOS 27+ boot and physical `aarch64`
host qualification for Cells 2 and 3 remain open.

### Reading and repeating the probes

- **`same`** matches the Apple behavior exercised by the named probe.
- **`close`** works within the stated limit, which may be an offline fixture or host-side test.
- **`gap`** identifies missing behavior, an incomplete bridge or a claim without a passing probe.
- **`better`** identifies an additional Linux or agent capability beyond the Apple Simulator interface.

The macOS column gives the reference behavior. The [reference harness](../runtime/mac_ref_parity.py)
and fixtures cover selected contracts. The tables do not imply a live Mac
comparison for every row. Results come from the linked runs. Stage letters
refer to the [roadmap](roadmap.md), while Phase C, Phase D, Phase E, Phase F, Phase G and Phase H identify later
optimization, agent/test, simulator control and developer tooling parity runs.

Run probes from the repository root. Prefix CLI fragments with `xsim simctl`
unless they already start with `xsim`. Use a disposable device and isolated
`XSIM_STATE_DIR`, with the prepared runtime and Apple artifacts under
`XSIM_RUNTIMES_DIR` and `XSIM_APPLE_STORE`. Use each linked Python script's
`--help` for its required inputs. Set `OUT_DIR` to a fresh output directory for this Stage A example.

```bash
python3 runtime/run_stage_a_parity.py --xsim-bin target/release/xsim \
  --state-dir "$XSIM_STATE_DIR" --runtimes-dir "$XSIM_RUNTIMES_DIR" \
  --apple-store "$XSIM_APPLE_STORE" --out-dir "$OUT_DIR"
```

For a Rust test name, run `cargo test --workspace --offline NAME`. For a
linked Rust integration suite, use its file stem, for example
`cargo test --offline -p xsim-simctl --test stage_i_parity`.

## 2. Running apps and developer tooling

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Booted install | Install a simulator `.app`. | `install` sends the bundle to the guest. The runner then resolves both containers and launches it. | `same` | [run_third_party_corpus.py][corpus] with `--backend both`, [run_multifs_matrix.py][multifs] for Kingfisher |
| Offline install | Refused with exit 149 on a shutdown device. | `install` on a shutdown device stages a readable app container plus `Library/Caches/xsim-pending-installs`, which `boot` flushes through `MIInstallerClient` while `erase` clears pending installs cleanly. Phase F Run 2 live-verified offline `install`, `erase`, reinstall, boot persistence (`listapps`) and rendering on Podman and Docker. | `better` | [parity_fixtures.rs][fixtures] · `full_offline_device_and_app_lifecycle_enforces_apple_exit_codes`, `offline_install_stages_pending_bundle_cleaned_by_uninstall_and_erase`, [Phase F receipts][phaseC] |
| Unencrypted device app install | Requires a simulator `.app` bundle; rejects device-slice `.ipa` archives. | Accepts unencrypted `.ipa`, `.zip`, device `.app` and `.xcarchive` inputs matching the host architecture. An `.xcarchive` must have exactly one app in `Products/Applications`. xsim prepares device binaries by retagging Mach-O `LC_BUILD_VERSION` (`2 -> 7`), signing ad-hoc `LC_CODE_SIGNATURE` (`0x20002`) in Rust and refusing FairPlay-encrypted slices (`cryptid != 0`) fail-closed. Phase F Run 2 and Run 3 live-verified FairPlay rejection and first-attempt `.ipa` install, launch and rendering on Podman and Docker. | `better` | [ipa.rs](../crates/xsim-simctl/src/ipa.rs), [ipa_suite.rs](../crates/xsim-simctl/tests/ipa_suite.rs), [Phase F receipts][phaseC] |
| Launch, terminate and uninstall | Address apps by bundle ID. `launch` can redirect or show the output of the app. | `launch` returns a PID and the app renders. `--console`, `--console-pty`, `--stdout=`, `--stderr=`, `--terminate-running-process` and `--arch=` work. Output paths are host paths; on another file system than `XSIM_STATE_DIR` they become symbolic links that end with the device. `--console-pty` gives line-buffered output, not a terminal. Ctrl-C ends the app, and the app gets every other signal sent to `launch --console` itself, as on a Mac. `-w` is not the same: as on a Mac, it ignores the word after it, and the app does not wait. `--wait-for-debugger` starts the app stopped; it goes on when a debugger of `simctl debugserver` attaches and continues, or leaves. The runner checks `terminate` and `uninstall` exit codes. | `close` | [launch.rs](../crates/xsim-simctl/src/launch.rs), [run_third_party_corpus.py][corpus] |
| App inventory and environment | Query installed apps and launch environment. | `listapps` reads system and installed user bundles and metadata (returning exit 149 while Shutdown); `getenv` reads the booted session's spawn environment (`TZ`, `SIMULATOR_MEMORY_WARNINGS`). Live-verified on Podman and Docker across Phases C through F. | `same` | `listapps booted --json`, `getenv booted TZ`, [stage_i_parity.rs][stagei] · `listapps_and_getenv_enforce_booted_state_and_match_fixtures`, [Phase F receipts][phaseC] |
| Guest process | Run a guest executable. | `spawn` runs the audio probe and SDK test runner with child environment overrides. Output appears while the program runs, there is no time limit, and Ctrl-C goes to the program, whose exit code `simctl` returns. A second Ctrl-C ends both. A bare name is looked up in the runtime, and a path can name a program of the host, which is copied. Standard input is passed on. `-w` starts the program stopped and says on standard error how to attach. A Mac waits too, but prints nothing. `-s` runs the program on a stopped simulator, which stays stopped: only the basic services of iOS start, without a screen. Programs for one stopped simulator run one after the other. | `close` | [verify_stage_d.py][stageD] · `_verify_wave2_clipboard_and_audio`, [run_third_party_corpus.py][corpus] |
| System log | Follow the messages of an app. | `spawn booted log stream` with `--predicate`, `--level` and `--style ndjson` shows what apps, extensions and spawned programs write with `os_log`, `Logger` and `NSLog`. The daemons of the system do not write to it. `log show` prints stored messages, and an app can read its own with `OSLogStore`. iOS keeps a copy of the message texts of its shared library cache in each simulator, about 125 MB, as on a Mac. Without a shared library cache that has its `.atlas` file, `log show` prints `compose failure` for messages of Apple's libraries. | `close` | `spawn booted log stream --predicate 'process == "App"'`, [in_container_boot.py](../runtime/in_container_boot.py) |
| Services of app frameworks | Use background downloads, calendars, Now Playing and the share sheet in an app. | The boot registers a chosen set of Apple's services, and each one starts when a program asks for it. `sharingd` starts by itself after the Home screen, as on a Mac, because the first share sheet does not wait for it. All of Apple's services together would take over 1 GB more memory. A background `URLSession` download reaches the app. The services for reminders, HealthKit and StoreKit are registered too, but not tested with real data. `AVSpeechSynthesizer` offers the 68 voices of the runtime. An app can start, update, list and end a Live Activity. | `close` | `DEFERRED_OPTIONAL_ONDEMAND_JOBS` in [in_container_boot.py](../runtime/in_container_boot.py) |
| Bonjour | Find and announce services on the local network with `NWBrowser`, `NWListener` and the `DNSService` functions. | The host's Avahi does the work, through `avahi-browse` and `avahi-publish` (package `avahi-utils`). Without them, apps find nothing, and registration succeeds as on a Mac without a network, but nobody sees the service. An announcement ends when the app cancels it or exits. Changes to the TXT record of a running announcement are not passed on. Apps can also announce the address of a single name, as Safari does for WebRTC. A `.local` name of another computer has its own address; every name of this computer leads to `127.0.0.1`. In the default isolated network on Podman and Docker, other programs see the announced service but cannot connect to it; see `XSIM_CONTAINER_NETWORK` and `XSIM_ALLOW_HOST_PORTS` in [configuration](configuration.md). |
| Built-in apps | Open apps from Home. | Stage A opened 17/17 on the first attempt, including Calendar, Maps, Safari, Settings, Photos, Files and Contacts. Phase C rechecked Calendar and Maps. Preview was captured at splash. Siri is outside this set. | `close` | [run_stage_a_parity.py][stageA], [Phase C receipts][phaseC] |
| Maps | Display map content and respond to gestures. | First launch can show location, widget and ETA prompts. The probe dismisses them. Online map content depends on L2 DNS and reachable Apple endpoints. | `close` | [run_stage_a_parity.py][stageA] · `_dismiss_maps_modals`, [bench_stage_b_fps.py][stageB] · `maps_pan_zoom` |
| Home and app state | Switch apps and return to prior state. | Stage B scrolls Settings, opens Calendar and Wallet, pans Maps and returns Home. These transitions do not assert restoration of a particular scroll position or document. | `close` | [bench_stage_b_fps.py][stageB] · `settings_scroll`, `app_transitions`, `maps_pan_zoom` |
| HTTPS URLs | Dispatch URLs to a registered app. | `openurl` dispatches `http://` and `https://` URLs with bounded warm-app termination and retry on FrontBoard `Code=3`, Podman `/proc/net/tcp` loopback readiness and the `WBTabGroupSyncAgentProxy._remoteObjectProxy` lock+retain fix in [a11y_host_sim.c](../adapters/display/a11y_host_sim.c). Stage A verified L2 DNS lookups; Phase E, Phase F Run 3 and Phase H Round 3l live-verified host loopback `127.0.0.1` `openurl` + live `WebContent` DOM rendering on Podman (`5,597 ms` CLI, `1,432 ms` first hit, `11,167 ms` DOM) and Docker (`3,632 ms` CLI, `729 ms` first hit, `10,127 ms` DOM). | `same` | `openurl booted https://stackflip.dev`, [run_stage_a_parity.py][stageA] · `_verify_safari_openurl`, [Phase H receipts][phaseC] |
| Links into apps | Ask "Open in …?" for a link that nobody allowed yet, and end `openurl` without waiting for the answer. | iOS asks, keeps the question open and remembers "Open", as recorded with iOS 26.5 on macOS 26.6. `openurl` ends as soon as iOS opens the app or refuses the link, and otherwise 3 seconds after the request (0.2 seconds on a Mac) | `close` | `test_appctl_leaves_the_question_about_a_link_open` in [test_runtime.py](../runtime/test_runtime.py) |
| Settings deep links | Open an app's settings from a URL. | [appctl][appctl] canonicalizes `App-prefs:`, `prefs:`, `app-settings:` and `settings-navigation:` URLs to iOS 26.5 `settings-navigation://com.apple.Settings.*` targets with bounded warm-`Preferences` terminate-and-retry. Phase F Run 2/3 and Phase H Round 3l live-verified `App-prefs:root=General` (`About` visible) and warm `app-settings:` (`Apps` and `Search Apps`/`Default Apps` visible, clean portrait status bars, exit 0) on Podman and Docker. | `same` | `openurl booted App-prefs:root=General`, `openurl booted app-settings:`, [appctl][appctl] · `cmd_openurl`, [Phase H receipts][phaseC] |
| WebKit and third-party apps | Render apps and embedded web content. | The [recorded corpus][compat] passed 72/72 app cases across both backends, including OSS samples and framework probes. The WebKit case uses inline HTML and checks HTTPS scheme support. | `close` | [run_third_party_corpus.py][corpus] with `--backend both`, [corpus_sources.py](../runtime/corpus_sources.py) · `testWKWebViewConfigAndURLSchemeSupport` |
| App logs and crashes | Inspect logs and diagnostic reports. | `log` reads session, host, device logs and recursive `Library/Logs/DiagnosticReports` (`.ips`/`.crash`) with structured `NSPredicate` filtering (`CONTAINS[cd]`, `BEGINSWITH`, `ENDSWITH`, `==`, `!=`, `AND`, `OR`, `NOT`, parentheses) and case/diacritic folding. Phase F Run 2 live-verified nested `.ips` retrieval and compound predicate filtering on Podman and Docker. | `same` | `log booted show --predicate 'message CONTAINS[cd] "marker" AND NOT message CONTAINS "noise"'`, `log booted stream --predicate SpringBoard --timeout 2`, [parity_fixtures.rs][fixtures], [Phase F receipts][phaseC] |

**Corpus denominator.** The [published results][compat] count 36 cases on
`nvidia` and 36 on `lavapipe`. App launches and XCTest runs each total 72.
The 17 Home launches in Stage A are a separate workload.

### Tests, debugging and inspection

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Logic and framework XCTest bundles | Run a bundle with Apple's SDK `xctest`. | The corpus uses `spawn` with Apple's runner and requires exit 0 plus `0 failures` (`72/72` across both backends). Phase E live-verified CLI `xsim simctl xctest run` on Podman and Docker with dynamic user-supplied Apple devtools staging, binary `NSKeyedArchiver` `.xctestconfiguration` plists, JUnit XML, `.xcresult/summary.json`, passing/failing/filtered runs and fail-closed zero-event rejection (`__zero_events__`, exit 1). | `close` | [run_third_party_corpus.py][corpus] · `stage_xctest_devtools_and_bundles` and `--backend both`, [Phase E receipts][phaseC] |
| Offline planning and reports | Parse `.xctestrun`, schedule targets and collect results. | `xctest` supports `parse`, `shard`, `coverage`, `merge-lcov`, `report`, resilient multi-shard retry with flaky reporting, `--replace-dead` recovery and `run --dry-run`. Phase H Round 3l live-verified direct-assertion LCOV (`12/12` lines and `12/12` functions), exact CLI/JUnit/`.xcresult` agreement across `4/4` runs and clean guest staging removal preserving Apple `com.apple.*` tmp directories on both Podman and Docker. | `close` | [xctest_suite.rs](../crates/xsim-simctl/tests/xctest_suite.rs), [test_xctest.py](../runtime/test_xctest.py), `xctest run pool --xctestrun suite.xctestrun --dry-run`, [Phase H receipts][phaseC] |
| App-hosted XCTest | Inject an Xcode-built `.xctest` into its host. | Both [xctest.rs](../crates/xsim-simctl/src/xctest.rs) and [xctest_runner.py][runner] stage user-supplied Apple XCTest frameworks, generate binary `NSKeyedArchiver` `.xctestconfiguration` plists with `XCTTestIdentifierSet` filtering, pass FrontBoard `__DebugOptions` for `IDEBundleInjection` (with [appctl][appctl] `debugapplications` entitlements), omit `XCTestSessionIdentifier` for headless execution, wait on Darling `mldr` hosted processes and fail closed on zero test events (`__zero_events__`, exit 1). Phase G Round 7 live-verified 14/14 Rust and Python hosted runs (`testHost`, `testFail`, `--skip-testing`, `__zero_events__`, JUnit + `.xcresult`) on the first attempt across Podman and Docker. | `same` | [xctest_suite.rs](../crates/xsim-simctl/tests/xctest_suite.rs), [test_xctest.py](../runtime/test_xctest.py), [Phase G receipts][phaseC] |
| XCUITest | Coordinate `XCUIApplication` through `testmanagerd`. | [XsimXCUITestBridge.dylib](../adapters/display/xcuitest_bridge_sim.c) bridges `XCUIApplication` lifecycle (`launch`, `activate`, `terminate`), queries (`exists`, `waitForExistenceWithTimeout:`), `tap` and `typeText:` through `xsim-serve` live accessibility, app control and HID input without `testmanagerd`. Phase G Round 2/7 verified `375x667 @3x` and `320x480 @3x` letterboxed fixtures, and Phase H Round 3l live-verified a native `390x844 @3x` UIKit XCUITest case inside the `25/25` compiled suite on Podman and Docker; only Apple's `testmanagerd` daemon remains outside the StackFlip bridge. | `close` | [xcuitest_bridge_sim.c](../adapters/display/xcuitest_bridge_sim.c), [xctest_suite.rs](../crates/xsim-simctl/tests/xctest_suite.rs), [Phase H receipts][phaseC] |
| Swift Testing | Execute tests and receive guest events. | Both [xctest.rs](../crates/xsim-simctl/src/xctest.rs) and [xctest_runner.py][runner] run standalone `Testing.framework` binaries via `--event-stream-output-path`, parse Swift Testing ABI v0 JSONL and console events alongside XCTest output, emit JUnit XML plus `.xcresult` and fail closed on zero events (`__zero_events__`, exit 1). Phase G Round 2 (`5`/`6`/`2` records) and Phase H Round 3l (`12` Swift Testing cases inside the mixed `25/25` suite) passed on Podman and Docker. | `same` | `test_parses_mixed_xctest_swift_testing_and_lcov` in [test_xctest.py](../runtime/test_xctest.py), [xctest_suite.rs](../crates/xsim-simctl/tests/xctest_suite.rs), [Phase H receipts][phaseC] |
| LLDB attach | Read and change live task memory and thread registers. | `debugserver` implements `probe`, `lldb-config` and `serve --bundle-id/--pid`, attaching on `x86_64` Linux via [gdb_stub.rs](../crates/xsim-simctl/src/gdb_stub.rs) and [ptrace_target.py](../runtime/ptrace_target.py). LLDB lists all libraries that `dyld` has loaded, also those in the shared cache, and hears about new ones, so a breakpoint in a library that is not loaded yet works. `--pid` takes the PID that `simctl` prints. Phase G Round 2 live-verified host LLDB attachment (`42` threads, `76` Mach-O images via `image list` with UUIDs and load addresses, register/memory reads, `0xCC` breakpoint hit at `0x1000009e0` and clean `process detach`) on Podman and Docker; ARM64 `ptrace` attachment and hardware watchpoints remain unverified. | `close` | `debugserver serve booted --bundle-id <bundle-id>`, [dx_suite.rs][dx], [test_ptrace_target.py](../runtime/test_ptrace_target.py), [Phase G receipts][phaseC] |
| WebKit Remote Inspector | Inspect Safari and web views. | [XsimWebInspectorSim.dylib](../adapters/display/web_inspector_sim.c) streams `WKWebView` inspection over `webinspector.sock` to [WebInspectorHub](../crates/xsim-serve/src/web_inspector.rs) and `simctl web_inspector booted` (`targets`, `navigate`, `eval`, `dom`, `console`). Phase G Round 2 live-verified all five operations against both an embedded `WKWebView` app (`3.59-18.95 ms`) and interactive `MobileSafari` (`16.21-1,654.51 ms`) on Podman and Docker. | `same` | `web_inspector booted targets`, [web_inspector_hub.rs](../crates/xsim-serve/tests/web_inspector_hub.rs), [dx_suite.rs][dx], [Phase G receipts][phaseC] |

Both XCTest runners accept a positive whole number of seconds in
`XSIM_XCTEST_HOSTED_TIMEOUT_SECS`. If it is unset, they check the legacy
`XSIM_XCTEST_TIMEOUT_SECS`. An invalid hosted value triggers a warning on
stderr and the same fallback. Without a valid limit, commands run without a
deadline unless `--replace-dead` sets the 120-second default. The outer
container command allows 15 extra seconds for the guest to report a timeout
so the runner can terminate the app and collect logs, events and profiles.

## 3. Simulated hardware and system features

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Touch, drag and pinch | Inject one or more touches. | `POST /input` and binary `/ws` events reach Indigo. Stage D checks a swipe, two-finger packets, scroll movement and delivery errors. | `same` | [verify_stage_d.py][stageD] · `_verify_wave1_input_and_viewer`, `end_to_end_serve_shm_png_streams_and_ws_indigo` |
| Rotation and screenshots | Rotate the UI and view an upright capture. | `ui orientation` syncs active orientation to `xsim-serve` (`POST /control/orientation?state_only=1`), waits on `FBSOrientationObserver` plus `SBTraitsEmbeddedDisplayPipelineManager` post-respawn re-sync and `2.04 s` `serve.sock` frame quiescence (with 4-field `/health?frame_stats=1` blackout/corner/edge detection and detour recovery), while `xsim-gpud` drains `host_imported` readers/deletes and cross-process `IOSurface`/present holders. `GET /screenshot.png` / `io screenshot` return upright rotated PNGs across all four orientations (`?raw=1` preserves raw pixels). Phase F Run 2 and Phase H Round 3l live-verified zero-delay `6/6` Safari rotations (`max black quadrant 0.02241 < 0.15`, clean visual crops) on Podman and Docker. | `same` | `ui booted orientation landscape-left`, `io booted screenshot rotated.png`, [stage_g_serve.rs](../crates/xsim-serve/tests/stage_g_serve.rs), `live_vulkan_rotate_pass_rotates_2x4_across_all_4_orientations`, [Phase H receipts][phaseC] |
| Hardware keyboard | Forward key down and up. | The Indigo bridge accepts USB HID key events, including A and Escape in Stage D. | `same` | [verify_stage_d.py][stageD] · `_verify_wave1_input_and_viewer` |
| Software keyboard | Toggle the on-screen keyboard with Cmd-K. | `ui keyboard <show\|hide\|toggle\|get>` calls `GraphicsServices` `GSEventSetHardwareKeyboardAttached` / `GSEventIsHardwareKeyboardAttached` (with `AutomaticMinimizationEnabled=false`), wired to `xsim-serve` `POST /control/keyboard` and `xsim-viewer` `Cmd-K` / `Ctrl-K`. Phase F Run 2 live-verified `show`, `POST /control/keyboard` toggle and visual software-keyboard dismissal on Podman and Docker. | `same` | `ui booted keyboard toggle`, `POST /control/keyboard`, [Viewer input](../crates/xsim-viewer/src/app.rs), [stage_g_serve.rs](../crates/xsim-serve/tests/stage_g_serve.rs), [Phase F receipts][phaseC] |
| Audio playback | Route app audio to the host. | `XsimAudioHostSim.dylib` sends CoreAudio PCM to PipeWire or PulseAudio. Stage D measured 439.45 Hz over PipeWire. The bridge runs in each app, so `AVAudioPlayer`, `AVAudioEngine`, audio queues and remote I/O units play and record there. An audio queue tone was captured on the host at 439.93 Hz without a gap in 4.1 s. Ogg/Opus output has a separate HTTP test. | `close` | [verify_stage_d.py][stageD] · `_verify_wave2_clipboard_and_audio`, `audio_opus_http_endpoint_streams_ogg_opus_and_cli_parses_options` |
| Microphone | Supply host audio to a guest app. | [XsimAudioHostSim.dylib](../adapters/display/audio_host_sim.c) exposes virtual CoreAudio input device `0x1003` backed by bidirectional `audio.sock` (`XSI0` framing) and [xsim-serve](../crates/xsim-serve/src/audio.rs) `POST /audio/mic/{tone,pcm,clear}`. Phase G Round 2 live-verified 48,000-frame capture on Podman and Docker (`440 Hz` tone RMS `0.35355339`, `1,000 Hz` PCM RMS `0.28284271`, `clear` RMS `0.00000000`); opt-in live PipeWire/PulseAudio hardware mic capture (`XSIM_SERVE_MIC_SOURCE=pipewire\|pulse`) is verified with offline mocks only. | `close` | `POST /audio/mic/tone`, [stage_g_serve.rs](../crates/xsim-serve/tests/stage_g_serve.rs), [audio_host_sim.c](../adapters/display/audio_host_sim.c), [Phase G receipts][phaseC] |
| Location | Set, clear or replay locations. | `location list` and `run` have Apple's four scenarios with points of our own. `location set`, `start` and `clear` apply `--interval`, `--speed`, `--rate` and `--distance` on `CLSimulationManager`. Phase F Run 3 live-verified 13 distinct progressing waypoints in 6 s (`--interval 0.5 --speed 50`) in a foreground `CLLocationManager` app and verified halting after `location clear` on Podman and Docker (`location set` with a latitude or longitude that doesn't exist succeeds, as on a Mac, and changes nothing; `CLLocation.timestamp` stays constant across simulated fixes while callback receipt time advances). | `same` | `location booted start --interval 0.5 --speed 50 37.7749,-122.4194 37.7850,-122.4094`, `location booted clear`, [verify_stage_d.py][stageD], [Phase F receipts][phaseC] |
| Media injection | Add media to Photos. | `addmedia` imports images and videos via `PHPhotoLibrary`. Phase F Run 2 live-verified `PHAsset` library count increment (`0 -> 1` on a fresh device) after `addmedia` on Podman and Docker. | `same` | `addmedia booted photo.png`, [verify_stage_d.py][stageD] · `_verify_wave3_simctl_and_fps`, [Phase F receipts][phaseC] |
| Files and app containers | Resolve app and data directories. | `get_app_container` maps guest paths to host-accessible directories in the device bind mount. Both paths are checked. | `same` | [run_third_party_corpus.py][corpus] · `get_app_container booted dev.stackflip.corpus.kingfisher app` and repeat with `data` while installed |
| Push | Simulate a local notification payload. | `push` sends JSON via [appctl][appctl]. Stage D recorded a visible Settings badge. With `content-available`, the app's delegate gets the payload: in front, paused, or not running if it has the background mode `remote-notification`. It does not check every notification UI. | `close` | [verify_stage_d.py][stageD] · `push` to `com.apple.Preferences`, [Stage D results][roadmap] |
| Privacy and TCC | Grant, revoke or reset permissions. | Stage D exercises `privacy` with `grant`, `revoke` and `reset` for Photos. Location uses CoreLocation SPI with per-bundle readback. Global location reset is unsupported. | `close` | [verify_stage_d.py][stageD], [phase_a_tools.rs][phaseA] · `appctl_source_uses_verified_spis_and_drops_liverpool`, [appctl][appctl] · `cmd_privacy_location` |
| Face ID and Touch ID | Simulate enrollment and a match or failure. | `biometric <enroll\|unenroll\|status\|match\|nonmatch>` drives Apple's native `BiometricKit_Sim` Darwin notifications (`com.apple.BiometricKit.enrollmentChanged`, `pearl.{match,nomatch}`, `fingerTouch.{match,nomatch}`) with on-demand `coreauthd`; unsimulated Secure Enclave hardware selectors remain Tier 3 `ENOTSUP` (45). Phase F Run 2 live-verified `status`, `BKDevice isIdentityEnrolled` and `LAContext` match/nonmatch on Podman and Docker. | `same` | `biometric booted enroll`, `biometric booted status --json`, `biometric booted match`, `biometric booted nonmatch`, [appctl][appctl] · `cmd_biometric`, [Phase F receipts][phaseC] |
| Physical sensors | Physical camera, BLE and ARKit hardware remain device-dependent. | Camera, Bluetooth radio and ARKit IMU/LiDAR selectors are Tier 3, `ENOTSUP` (45). | `gap` | `xsim compat catalog`, [refusal catalog][compat] |
| Shake | Send the simulated UIKit shake event. | `/control/shake` invokes `ui` and [appctl][appctl] posts `com.apple.UIKit.SimulatorShake`. Stage D checks successful dispatch. | `same` | `ui booted shake`, [verify_stage_d.py][stageD] · `_verify_wave1_input_and_viewer` |
| Memory warning | Simulate pressure in an app. | `ui memory_warning` touches `$SIMULATOR_MEMORY_WARNINGS` attributes (`chmod` + `utimes`) to trigger `libdispatch` `EVFILT_VNODE` `NOTE_ATTRIB` delivery (`memorystatus_control` stays Tier 3 `ENOSYS`). Phase F Run 2 live-verified `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE` callback delivery inside a guest process on Podman and Docker. | `same` | `ui booted memory_warning`, `getenv booted SIMULATOR_MEMORY_WARNINGS`, [appctl][appctl] · `cmd_ui_memory_warning`, [Phase F receipts][phaseC] |
| Appearance | Switch light and dark modes. | Stage D reads back the setting and measures screenshot luma in both modes. | `same` | `ui booted appearance dark`, [verify_stage_d.py][stageD] · `_verify_wave3_simctl_and_fps` |
| Dynamic Type and Increase Contrast | Change text size and contrast. | `ui content_size` and `ui increase_contrast` drive `libAccessibility` SPIs and Darwin notifications. Phase F Run 2 live-verified readback plus visibly enlarged Settings typography and darkened Increase Contrast surfaces on Podman and Docker. | `same` | `ui booted content_size accessibility-extra-extra-extra-large`, `ui booted increase_contrast enabled`, [phase_a_tools.rs][phaseA], [Phase F receipts][phaseC] |
| Status bar | Override indicators, list and clear overrides. | Overrides add up until `clear` or the next start, and `list` prints them with the numbers recorded on macOS 26.6. `status_bar override` and `clear` publish `STStatusBarOverridesStatusDomainPublisher` data using Apple's `STStatusBarDataCellularType` enum (`0..15`), suppressing default Wi-Fi when cellular data network is requested without Wi-Fi flags. Stage D verified time, Wi-Fi and battery; Phase F Run 3 live-verified exact `5G` (not `5GE`), `9:41`, `4 of 4 bars`, Wi-Fi suppression and `clear` on Podman and Docker (notched iPhone 17e status bar geometry omits `--operatorName` by Apple design). | `same` | `status_bar booted override --cellularMode active --cellularBars 4 --dataNetwork 5g --time 9:41`, `status_bar booted clear`, [verify_stage_d.py][stageD], [Phase F receipts][phaseC] |
| Clipboard | Exchange text with the device. | Bidirectional UTF-8 round trips through the CLI and HTTP clipboard. | `same` | [verify_stage_d.py][stageD] · `_verify_wave2_clipboard_and_audio`, `pbcopy booted`, `pbpaste booted` |
| Clipboard between devices | `pbsync [-v] [-p] <source> <destination>`, each a device or `host`. | Copies the first item: its text, or else its picture (PNG, JPEG, GIF, TIFF or HEIC). A Mac also copies other types. `xsel` copies only text. `host` needs `wl-clipboard`, `xclip` or `xsel`, and is refused over RPC and MCP. | `close` | [pbsync.rs](../crates/xsim-simctl/src/pbsync.rs), `pbsync host booted` |
| Usage errors | Wrong usage, unknown devices and unknown commands have their own exit codes. | As recorded on macOS 26.6: 117 for wrong usage of a command, 148 for a device that isn't there, 1 for an unknown command, and the same output streams. An option in the place of the device counts as a device name. The help texts are our own. | `same` | [parse_error.rs](../crates/xsim-simctl/src/parse_error.rs) |
| Failures | The error of a failed command has a domain and a code, which gives the exit code. | The same text and exit codes as recorded on macOS 26.6, for example 149 in the wrong state, 4 for launching an unknown app and 3 for ending one that doesn't run. `install`, `uninstall`, `keychain` and `get_app_container` also work on a stopped device, where a Mac refuses them. This is a deliberate addition to Apple's interface: a simulator can be filled with apps and certificates before its first start, and every call that succeeds on a Mac still gives the same result. Only a script that expects the refusal notices it. `delete` stops a running device first, `getenv` knows the home folder of a stopped one, and `shutdown booted` succeeds when nothing runs. As on a Mac, most commands ignore arguments after those they need (`boot <device> extra`), and a wrong value of `ui content_size` or `ui increase_contrast` is named on standard error with exit code 0. | `close` | [ns_error.rs](../crates/xsim-simctl/src/ns_error.rs) |
| Lists | `list`, `runtime list`, `listapps` and `appinfo` describe what is installed, as text or JSON. | The same keys and text as recorded on macOS 26.6. `listapps` leaves out the system apps that iOS hides. Sizes of simulators are up to ten minutes old. Differences: only device types that xsim supports are listed, a runtime is a folder, so all its paths name that folder and its signature state is `Unknown`, and `listapps --json` exists only here. `--json-output=<path>` and `--json-fd=<fd>` keep standard output empty. `runtime match list` names the folder and build of the iOS SDK when the Swift SDK for iOS is installed, and `runtime verify` checks that the files of iOS are there, not a signature. | `close` | [stage_i_parity.rs][stagei] · `listapps_and_getenv_enforce_booted_state_and_match_fixtures`, [parity_fixtures.rs][fixtures] · `matches_apple_simctl_json_and_text_parity_fixtures` |
| Smaller commands | `upgrade`, `notify_post`, `icloud_sync`, `install_app_data`, `logverbose`, `darwinup`, `monitor` and `io enumerate`. | `upgrade` gives a stopped simulator a newer installed runtime. `install_app_data` replaces the data of the app that the package names and ends the app. `logverbose` needs a booted device and counts from its next start. `icloud_sync` and `darwinup` fail as on a Mac without an account or Apple's own folders. `monitor` works at the command line only. `spawn -s` is accepted but needs a booted device. `io enumerate` lists the built-in screen, input and sound, not the ports of Xcode's tools, also for a stopped device. | `close` | [device_cmds.rs](../crates/xsim-simctl/src/device_cmds.rs), [io_ports.rs](../crates/xsim-simctl/src/io_ports.rs) |
| Device sets | `simctl --set <folder>` keeps simulators apart. | The folder must exist. It replaces the usual state folder, and `testing` and `previews` have folders of their own. The files in it are ours, not CoreSimulator's. `--profiles` is refused. | `close` | [device_set.rs](../crates/xsim-cli/src/device_set.rs), `a_device_set_keeps_its_simulators_apart` |
| Screenshot | Write a file or stdout, as PNG, TIFF, BMP, GIF or JPEG. | `serve.sock` supplies PNG bytes, and the host `ffmpeg` converts them for `--type`. `--mask` cuts the corners of iPhones without a Home button with our own radii, not the Dynamic Island or a notch, and is not compared with a Mac yet. `--display` takes only the built-in screen. The folder of the file has to exist. | `close` | `io booted screenshot screen.png`, `io booted screenshot --type jpeg -`, [parity_fixtures.rs][fixtures] · `captures_live_png_screenshot_from_xsim_serve`, `a_screenshot_is_converted` |
| Screen recording | Save a movie until Ctrl-C. | `recordVideo` gives each H.264 picture of the XSF0 stream its time and muxes them into a QuickTime movie with the host `ffmpeg`, under every file name, as on a Mac. A signal ends the recording and completes the file. `--codec hevc`, Apple's default, also records H.264. `--mask=black` hides the corners as for a screenshot and encodes the movie anew. | `close` | `io booted recordVideo clip.mov`, `io booted recordVideo --duration 2 clip.mp4`, `a_movie_of_a_still_screen_is_as_long_as_the_recording` |
| Time zone | Follow the host clock zone. | `XSIM_HOST_TZ` selects container `tzdata`, guest `/var/db/timezone` and `TZ`. Phase C observed `Asia/Beirut`. | `same` | `getenv booted TZ`, [test_runtime.py](../runtime/test_runtime.py) · `test_stage_timezone_links_localtime_and_replaces_stale_zone`, [Phase C][phaseC] |
| Locale and region | Configure language and region. | `create --locale <id>` and `ui locale [<id>]` configure `AppleLocale` and `AppleLanguages` in `.GlobalPreferences.plist` offline and via `CFPreferences` plus `AppleLanguagePreferencesChangedNotification` and `CFLocaleCurrentLocaleDidChangeNotification` while booted (avoiding `com.apple.language.changed` daemon restarts). Phase F Run 2 and Run 3 live-verified offline `--locale` creation, readback, live `NSLocale.currentLocale` switching (`fr_FR` <-> `en_US`) and stable `SpringBoard` PIDs on Podman and Docker. | `same` | `create --locale fr_FR MyPhone "iPhone 17e" <runtime>`, `ui booted locale fr_FR`, `ui booted locale`, [appctl][appctl] · `cmd_ui_locale`, [Phase F receipts][phaseC] |
| Siri | Invoke the assistant where supported. | Siri does not open. The initial device preferences disable Assistant and Dictation. | `gap` | [in_container_boot.py][boot] · `ensure_device_data` |

### Device lifecycle

`simctl boot` waits for the first frame and Indigo input. `simctl bootstatus`
also requires the `home-ready` marker. Pass `-b` to boot a stopped device.
It then waits up to 15 s for the services that register after Home. See
[readiness budgets](configuration.md#boot-and-readiness) and the
[bootstatus tests](../crates/xsim-simctl/src/execute.rs).

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Erase | Reset a shutdown device. | Resets a shutdown device's data directory including staged offline pending installs. Phase F Run 2 live-verified `install` -> `erase` -> reinstall -> boot persistence on Podman and Docker alongside the offline lifecycle fixture. | `same` | [parity_fixtures.rs][fixtures] · `full_offline_device_and_app_lifecycle_enforces_apple_exit_codes`, [Phase F receipts][phaseC] |
| Clone | Duplicate a shutdown device. | Copies device data using `cp -a --reflink=auto` where available, with copy fallback. Active sources are rejected. | `same` | [stage_i_parity.rs][stagei] · `clone_copies_data_dir_and_rejects_booted_device` |
| Pairing | Pair, activate or unpair watch and phone. | `pair`, `pair_activate`, `unpair` and `list pairs` update and display pair records. Live watch connectivity remains unqualified. | `close` | [stage_i_parity.rs][stagei] · `pair_unpair_pair_activate_and_list_pairs_fixtures_parity` |
| Keychain files | Add a root or leaf certificate and reset the keychain. | Offline `add-root-cert` stages DER certificates and writes iOS 26.5 `TrustStore.sqlite3` `tsettings(sha256,subj,tset,data,uuid)` rows; booted `add-root-cert` and `reset` call `SecTrustStoreSetTrustSettings` and `SecTrustStoreRemoveAll` on `kSecTrustStoreDomainUser` (`2`) via [appctl][appctl] (`modify-anchor-certificates` entitlement). | `same` | [stage_i_parity.rs][stagei] · `keychain_adds_pem_der_certs_and_resets_cleanly`, [Phase F receipts][phaseC] |
| TLS trust | Use the added root in a guest TLS connection. | Booted `keychain add-root-cert` updates live user `TrustStore.sqlite3` through `trustd` without rebooting, and `keychain reset` revokes user roots immediately. Phase F Run 2 live-verified `NSURLSession` rejection -> `add-root-cert` -> HTTP 200 against a local self-signed HTTPS server -> `reset` -> renewed rejection on Podman and Docker. | `same` | `keychain booted add-root-cert root-ca.pem`, `keychain booted reset`, [appctl][appctl] · `cmd_keychain_add_root`, [Phase F receipts][phaseC] |
| Device templates | Create or clone a device. | `template capture`, `list` and `delete` manage engine-scoped (`__podman`/`__docker`) data trees. Clean shutdown of a settled device without user apps automatically captures a template, and `create` seeds new devices via `--reflink=auto` with zero manual steps. Phase D and Phase H Round 3l verified first-try capture and seeding on both engines, including non-root cleanup of 226 read-only `0555` PosterKit temp directories on Docker. | `better` | [template.rs](../crates/xsim-simctl/src/template.rs) · `captures_matches_lists_clones_and_deletes_golden_template`, `auto_capture_requires_readiness_clean_apps_and_enabled_flags`, `capture_clone_and_delete_handle_readonly_posterkit_dirs_under_docker`, `template list --json`, [Phase H receipts][phaseC] |
| Environment presets | Apply a reproducible CI profile in one call. | `preset <udid> ci-default\|ci-clean` applies deterministic light appearance, large content size, `en_US` locale, UTC timezone, `9:41` status bar, location clear and keychain/privacy reset (preserving user apps). Phase H Round 3l live-verified `preset ci-default --json` on Podman (`3,940.79 ms`) and Docker (`3,760.02 ms`). | `better` | `preset booted ci-default --json`, [preset.rs](../crates/xsim-simctl/src/preset.rs), [Phase H receipts][phaseC] |
| Named snapshots | Save and restore app-bearing device states. | `snapshot save/list/restore/delete` clones shutdown device data trees (including installed user apps and app data) via `--reflink=auto`. Phase H Round 3l live-verified `save` -> mutate -> `restore` (sentinel recovered) -> `delete` -> empty `list` on both Podman and Docker. | `better` | `snapshot save <udid> snap`, `snapshot restore <udid> snap`, [snapshot.rs](../crates/xsim-simctl/src/snapshot.rs), [Phase H receipts][phaseC] |
| Prewarm | Boot a device before a workload. | `prewarm` boots, waits for settlement and enters standby. Stage E measured a subsequent wake. | `better` | `prewarm <udid>`, `boot <udid>`, `prewarm_accepts_standby_and_rejects_booted`, [Stage E][roadmap] |
| Standby | Retain a running device between tasks. | `standby` freezes its cgroup v2 workload. `boot` thaws it. Section 5 separates resume command time from first-frame latency. | `better` | [bench_stage_c_boot.py][stageC] · `standby_cpu_delta_usec_2s` and `resume_cli_ms` |

## 4. Agent, automation and fleet features

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Headless OCR and accessibility checks | Inspect screens with developer tools. | `xsim-serve` supplies PNGs and live accessibility trees. `a11y snapshot` defaults to live accessibility (`--ocr` selects pure-Rust OCR fallback), alongside snapshot diffs and WCAG 2.1 contrast, label and target-size checks. `a11y tap` accepts `@eN`, `--label <text>`, or `x,y` with optional `--snapshot`, and `a11y wait --text <substring> [--timeout <secs>] [--json]` fails closed on timeout. | `better` | `a11y snapshot booted --ocr --json`, [a11y_suite.rs](../crates/xsim-simctl/tests/a11y_suite.rs) covers `snapshot`, `diff`, `audit`, `ocr`, `tap` and `wait` with fixtures and a mock socket |
| Live accessibility tree | Query UIAccessibility elements. | [XsimA11yHostSim.dylib](../adapters/display/a11y_host_sim.c) streams live UIKit, SpringBoard and WebKit `WebContent` accessibility snapshots over `a11y.sock` to [xsim-serve](../crates/xsim-serve/src/a11y.rs) (`GET /a11y/snapshot` and `GET /ax`) and `simctl a11y` (`source: "live_a11y"`, with `--ocr` fallback and letterbox `nativeScale` remapping). While an alert is open, from the app or the system, a snapshot lists the alert and leaves out what lies behind it; permission requests need a runtime prepared or refreshed with this version. Application accessibility starts with the first snapshot after boot, which then takes about 4 s; a runtime prepared with an older bridge keeps it on from boot. Phase E live-verified Home, Settings and MobileSafari DOM snapshots plus `--label` `tap --snapshot` and fail-closed `wait`; Phase G Round 2 cut settled Settings median latency from `551-983 ms` to `17.75 ms` CLI (`14.21 ms` socket) on Podman and `16.47 ms` CLI (`14.05 ms` socket) on Docker (`17` nodes, `0.0%` idle CPU). | `same` | `a11y snapshot booted --json`, `a11y tap booted --label General --snapshot --json`, `a11y wait booted --text About --timeout 10 --json`, [stage_g_serve.rs](../crates/xsim-serve/tests/stage_g_serve.rs), [a11y_suite.rs](../crates/xsim-simctl/tests/a11y_suite.rs), [Phase E receipts][phaseC] |
| Remote video, audio and input | View and interact through Simulator. | `/stream.xsf0?codec=h264&fps=120` requests 120 FPS. The encoder tries NVENC, VA-API and OpenH264. The [host run][fleet] measured NVENC and OpenH264 at 384x832. VA-API was unavailable. `/stream.mjpeg`, `/audio.opus` and binary `/ws` input are also available. | `better` | [stage_g_serve.rs](../crates/xsim-serve/tests/stage_g_serve.rs), `end_to_end_serve_shm_png_streams_and_ws_indigo`, `target_fps_uses_only_explicit_env_and_defaults_to_60` |
| Remote gestures and text | Interact with the displayed UI. | JSON `POST /input` and HTTP MCP taps and swipes follow the oriented screenshot. Binary HTTP and WebSocket touches stay in raw framebuffer coordinates. JSON `POST /input` with `"type":"text"` and `"mode":"web"` uses WebInspector and returns an error if the target is missing or the active field is not editable. | `better` | `oriented_json_and_mcp_match_screenshots_while_binary_stays_raw`, `web_text_requires_an_editable_target_and_positive_confirmation` |
| Fleet Hub hardware buttons | Use Simulator hardware controls. | Home, Lock, Volume Up, Volume Down, Ringer and App Switcher are available in Fleet Hub. | `same` | [stage_g_serve.rs](../crates/xsim-serve/tests/stage_g_serve.rs), `hub_binary_fallback_delivers_button_taps_and_pointer_events` |
| Agent APIs | Use local CLI and automation tools. | HTTP `POST /mcp` exposes 10 tools. The standalone [command table][commands] exposes the same commands as `xsim rpc` methods and `xsim mcp` tools over stdio, and `xsim mcp` adds `sim_control`, which keeps two agents from changing one simulator. Counts describe discoverable operations, including incomplete bridges. | `better` | `xsim rpc --list`, `tools/list` via `xsim mcp` and `POST /mcp`, [rpc_mcp.rs](../crates/xsim-cli/tests/rpc_mcp.rs), `mcp_http_endpoint_initializes_lists_tools_and_takes_display_screenshot` |
| Simulators in T3 Code | Use the Device panel with local simulators. | `xsim gateway` lends the simulators of a Linux computer to T3 Code as a Simlock pool, with live H.264 video, touch and `agent-device` commands. See [the setup](configuration.md#simulators-in-t3-code). | `close` | `cargo test -p xsim-cli gateway` |
| Fleet admission and warm pool | Manage multiple devices. | `FleetSupervisor` uses `flock` leases. Pool checkout thaws a slot and return can freeze it. Host jetsam policy uses cgroup memory statistics. The policy tests use synthetic cgroup files. | `better` | `enforces_exclusive_flock_leases_and_admission_bounds`, `checks_out_thaws_and_returns_frozen_slot_with_template_restore`, `reads_cgroup_stats_and_executes_reclaim_on_synthetic_dir` |
| Shared GPU | Multiple simulated devices share host graphics. | Hardware sessions normally share `xsim-gpud` by Vulkan device UUID. Lavapipe sharing requires `XSIM_GPUD_SHARED=1`. [Stage G][roadmap] booted two concurrent NVIDIA Podman devices on one daemon. [Waves 3 and 4](#waves-3-and-4) ran three concurrent `lavapipe-1x` devices. The eight-client benchmark measures handshakes only. | `better` | [bench_fleet_matrix.py][benchFleet] with `--run-host-bench`, `ipc_bind_device_endpoint_routes_scoped_present_and_retires_scope_cleanly`, compare the daemon PID after `boot <udid>` on two devices |
| Standby CPU and resume | Keep devices available between jobs. | Both tested engines showed 0 us of cgroup CPU time over two seconds in standby and millisecond-scale resume commands. | `better` | `standby <udid>` then `boot <udid>`, [bench_stage_c_boot.py][stageC], [Phase C][phaseC] |
| Network faults and HAR | Use external inspection or app test hooks. | `net` supports `rule-add`, `rule-list`, `rule-clear`, `simulate`, `capture` and `export-har`. [XsimNetProxySim.dylib](../adapters/display/net_proxy_sim.c) transparently intercepts guest `NSURLSession` HTTP/HTTPS requests over `serve.sock` (`net-active` flag), and Phase H Round 3l live-verified live `NSURLSession` HTTP `203` mocking (`mock-203-podman` / `mock-203-docker`) inside a native app on both Podman and Docker alongside HAR 1.2 export; raw POSIX sockets outside `NSURLSession` remain unintercepted. | `close` | [net_proxy_sim.c](../adapters/display/net_proxy_sim.c), [dx_suite.rs][dx] · `net_mock_rules_har_export_glob_and_loopback_http_faults`, [Phase H receipts][phaseC] |
| CPU profiling | Profile with Instruments. | `profile` supports `record`, `fold`, `flamegraph` and `inspect`. The [recorder](../crates/xsim-simctl/src/profiler.rs) needs host `perf` and sufficient permissions under `perf_event_paranoid`. Tests cover folding and SVG output. | `close` | [dx_suite.rs][dx] · `cpu_profiler_parses_perf_data_folds_stacks_and_generates_svg_flamegraph`, `profile record booted --duration 1` |
| Refusal Ledger | Inspect diagnostics for unsupported operations. | Strict audit requires 0 fatal faults, 0 blocking Tier 1 refusals and 0 blocking Tier 2 refusals (`0/0/0`). Expected Tier 3 entries remain visible. | `better` | `xsim compat audit --strict --json <logs-dir>`, [run_multifs_matrix.py][multifs], [audit results][compat] |

## 5. Measured speed and fidelity

### Phase C baseline and Phase D verification

These [Phase C and Phase D measurements][phaseC] used the pruned Wave 6.29 image
`52f631b7d84d` on Linux `x86_64`. Phase C Podman values below are **final Run 4**
with a separate non-root Docker run (`4` vCPUs). Phase D **Run 3** raises the
adaptive container quota to `10` vCPUs on a 12-core host, preserves the sibling
`Library/Caches/.xsim-icons-owned` stamp across reboots, gates unmigrated
`home-ready` on `com.apple.migration.plist`, and enables automatic engine-scoped
golden templates. Boot CLI time ends when the command returns. Settled Home time
includes the wait for the rendered Home screen.

| Measurement | Phase C (Wave 6.29) | Phase D (Run 3 Live) |
| --- | ---: | ---: |
| Podman warm boot CLI | 7,489.16 ms | 3,861.14 ms |
| Podman warm settled Home | 39,197.94 ms | 24,392.08 ms (first Home 21,488.99 ms) |
| Podman auto-templated cold CLI / settled Home | Not measured | 4,585.77 ms / 36,608.85 ms (first Home 24,796.90 ms) |
| Podman Home nonblack / colorful fractions | 0.9990 / 0.8001 | 0.9990 / 0.8001 |
| Podman app inventory and launch checks | 161 apps, Calendar and Maps passed | 161 apps, Calendar and Maps passed |
| Podman standby CPU over 2 s / resume CLI | 0 us / 9.96 ms | 0 us / 6.36 ms (44.74 ms to new frame) |
| Podman strict audit | 0/0/0, 23 logs, 412 expected Tier 3 | 0/0/0, 23 logs, 341 expected Tier 3 |
| Docker untemplated cold boot CLI / settled Home | 5,695.27 ms / 96,924.58 ms | 5,158.75 ms CLI / 75,423.13 ms first Home (77,523.50 ms home-ready; shut down at capture gate) |
| Docker auto-templated cold CLI / settled Home | Not measured | 3,782.33 ms / 44,771.30 ms (first Home 17,330.64 ms) |
| Docker warm boot CLI / settled Home | 3,854.66 ms / 56,778.62 ms | 3,649.31 ms / 25,684.79 ms (first Home 20,494.86 ms) |
| Docker warm Home nonblack / colorful fractions | 0.9990 / 0.7993 | 0.9990 / 0.7995 |
| Docker app inventory and launch checks | 160 apps, Calendar and Maps passed | 160 apps, Calendar and Maps passed |
| Docker standby CPU over 2 s / resume CLI | 0 us / 114.66 ms | 0 us / 86.14 ms (145.39 ms to new frame) |
| Docker warm strict audit | 0/0/0, 23 logs, 495 expected Tier 3 | 0/0/0, 23 logs, 313 expected Tier 3 |

### Phase E live accessibility and XCTest verification

The [Phase E Run 3 live dual-engine verification][phaseC] ran on commit `0287be9`
against the Phase C image (`52f631b7d84d`) with
[XsimA11yHostSim.dylib](../adapters/display/a11y_host_sim.c) linking
`/usr/lib/libSystem.B.dylib` only (`sha256` `84287ba5...`), measuring five live
`simctl a11y snapshot` calls per surface on each container engine.

| Live accessibility and agent loop | Rootless Podman | Non-root Docker |
| --- | ---: | ---: |
| SpringBoard Home snapshot (`source: live_a11y`) | 17.47 ms median (14.09-19.85 ms, 15 nodes) | 35.36 ms median (29.56-42.39 ms, 15 nodes) |
| Settings (`com.apple.Preferences`) snapshot | 551.30 ms median (69.13-683.99 ms, 17 nodes) | 982.97 ms median (267.43-1,770.16 ms, 17 nodes) |
| MobileSafari + live `WebContent` DOM snapshot | 37.33 ms median (29.30-47.92 ms, 13 nodes) | 52.05 ms median (36.43-1,772.64 ms, 16 nodes) |
| Settings `tap --label General --snapshot` | exit 0 (1,936.43 ms, 27 post-tap nodes) | exit 0 (655.70 ms) |
| `wait --text About` / negative fail-closed `wait` (`--timeout 2`) | exit 0 (1,059.13 ms) / exit 1 (2,004.41 ms) | exit 0 (77.12 ms) / exit 1 (2,003.47 ms) |
| Settled `a11y_clients` and idle worker CPU | 6 clients (0 daemons), 0% CPU | 6 clients (0 daemons), 0% CPU |

| Real compiled `.xctest` CLI (`xsim simctl xctest run`) | Rootless Podman | Non-root Docker |
| --- | ---: | ---: |
| `passing.xctestrun` (2 tests) | exit 0 (1,643.61 ms, 2/2 pass) | exit 0 (1,476.44 ms, 2/2 pass) |
| `mixed.xctestrun` (intentional failure) | exit 1 (878.56 ms, 2 pass / 1 fail, JUnit `<failure>`) | exit 1 (868.10 ms, 2 pass / 1 fail, JUnit `<failure>`) |
| `--only-testing PhaseESampleTests/testPassMath` | exit 0 (823.09 ms, 1/1 pass) | exit 0 (818.90 ms, 1/1 pass) |
| `--only-testing PhaseESampleTests/testDoesNotExistAnywhere` (zero-event fail-closed) | exit 1 (860.42 ms, `__zero_events__`) | exit 1 (818.95 ms, `__zero_events__`) |

Active `simctl` boot leases stayed intact across all four XCTest runs on both
engines, and both `GET /a11y/snapshot` and `GET /ax` matched the CLI snapshots.
Strict `session/logs` audits passed `0/0/0` (`25` logs) both live and after
shutdown on Podman and Docker, with zero `runningboardd` faults and zero faults
in any attached `a11y` client. Combined `session/logs` plus `dserver.log`
inspection noted one background `GeneralMapsWidget` `SIGILL` on each engine (not
attached to `a11y.sock`) plus the pre-existing Phase C Docker `securityd`
`SIGABRT` baseline, and cold Podman `simctl openurl` exited `1` on transient
`FBSOpenApplicationServiceErrorDomain Code=3` before Safari loaded the page
cleanly (Docker `openurl` exited `0` in `695.63 ms`).

### Phase F parity closure and dual-engine verification

Phase F Run 2 (`bf46a05`) and Run 3 (`7c839a6`) verified simulator control
parity and unencrypted `.ipa` installation on the Phase C image
(`52f631b7d84d`) with [xsim_appctl.m][appctl] (`xsim-appctl` `sha256` `7ebcb732...`)
and [XsimA11yHostSim.dylib](../adapters/display/a11y_host_sim.c) (`sha256` `84287ba5...`),
with zero OCI container image rebuilds.

| Phase F live dual-engine check | Rootless Podman | Non-root Docker |
| --- | --- | --- |
| Locale (`create --locale`, live `fr_FR` <-> `en_US`) | pass (`SpringBoard` PID stable, 164.3 ms post-snapshot, 0 timeouts) | pass (`SpringBoard` PID stable, 53.2 ms post-snapshot, 0 timeouts) |
| Offline `install` -> `erase` -> reinstall persistence | pass (`listapps` post-boot, color rendered) | pass (`listapps` post-boot, color rendered) |
| Unencrypted `.ipa` (`2 -> 7`, ad-hoc sign, first launch) | pass (exit 0 attempt 1, `blue_fraction` 0.9895, FairPlay rejected) | pass (exit 0 attempt 1, `blue_fraction` 0.8222, FairPlay rejected) |
| Settings deep links (`General` -> warm `app-settings:`) | pass (`Apps` / `Default Apps` exit 0; `General` passed on warm ordered recheck) | pass (`General` `About` + warm `app-settings:` exit 0) |
| Software keyboard (`show`, `POST /control/keyboard`, visual) | pass (all 5 checks) | pass (all 5 checks) |
| Live TLS trust (`reject -> add-root-cert -> HTTP 200 -> reset`) | pass (no reboot, live `trustd` DB updated) | pass (no reboot, live `trustd` DB updated) |
| Simulated biometrics (`enroll`, `BKDevice`, `LAContext` match/nonmatch) | pass (all 9 checks) | pass (all 9 checks) |
| CoreLocation replay (`--interval 0.5 --speed 50` -> `clear`) | pass (13 updates in 6 s, stopped on `clear`) | pass (13 updates in 6 s, stopped on `clear`) |
| Upright PNG screenshots (`4` orientations + `?raw=1`) | pass (all 4 exact orientations + restore) | pass (all 4 exact orientations + restore) |
| Exact `5G` status bar override (`9:41`, 4 bars, `5G`, `clear`) | pass (`5G` exact, Wi-Fi suppressed) | pass (`5G` exact, Wi-Fi suppressed) |
| Dynamic Type, Contrast, Memory Warning, `.ips` `NSPredicate`, Photos `addmedia` | pass (all checks; Photos `0 -> 1` asset) | pass (all checks; Photos `0 -> 1` asset) |
| MobileSafari cold + warm `openurl` (`/page1` + `/page2` GET 200 + DOM) | pass on rebooted repeat (same PID `8641`; initial warm hit `darlingserver` PID 8 abort) | pass (both HTTP 200 + live DOM, `MobileSafari` PID changed between pages) |
| Strict `session/logs` audit (`0/0/0`) | pass (`0/0/0` across all runs) | pass (`0/0/0` across all runs) |

Observed limitations recorded honestly in [Phase F receipts][phaseC]: notched
iPhone 17e status bar geometry omits `--operatorName` even when cellular text
is supplied; `AppleLanguagePreferencesChangedNotification` refreshes `lsd` and a
container still carries one Darling host-layer `/usr/libexec/locationd` process
alongside one `launchd_sim` overlay `locationd`; `CLSimulationManager` repeats
`CLLocation.timestamp` across simulated fixes while callback receipt timestamps
advance; warm `openurl` into already-running Settings or Safari may terminate and
relaunch the target app on FrontBoard `Code=3` / `115`; and combined
`dserver.log` inspection retained the pre-existing Docker `securityd` PID 43
`SIGABRT` boot baseline plus one transient Podman `darlingserver` PID 8 abort on
initial warm Safari navigation under concurrent host CPU load.

### Phase G testing, debugging, audio and performance verification

Phase G commits `f0de2d8` through `3ad9154` were verified on
the Phase C image (`52f631b7d84d`, zero OCI container image
rebuilds, `63` active manifest entries in `adapters/MANIFEST.toml`) across
independent dual-engine live runs ([Phase G Round 2][phaseC] on `365e0cc` and
[Phase G Round 7][phaseC] clean sign-off on `3ad9154`).

| Phase G live dual-engine check | Rootless Podman | Non-root Docker |
| --- | --- | --- |
| App-hosted XCTest (Rust + Python, Round 7) | 7/7 first-try pass (5.076-13.812 s; `testHost`, `testFail`, `--skip-testing`, `__zero_events__`) | 7/7 first-try pass (4.574-17.610 s; `testHost`, `testFail`, `--skip-testing`, `__zero_events__`) |
| XCUITest bridge (Round 2 dual-res + Round 7 sign-off) | pass (`375x667` 5,853 ms, `320x480` 7,589 ms; Round 7 pass 6.713 s / fail 4.998 s, 0 retries) | pass (`375x667` 7,916 ms, `320x480` 6,958 ms; Round 7 pass 7.312 s / fail 4.444 s, 0 retries) |
| Swift Testing ABI v0 JSONL (Round 2) | pass (exit 0/1/1: 5 pass, 6 fail, 2 `__zero_events__`; JUnit + `.xcresult`) | pass (exit 0/1/1: 5 pass, 6 fail, 2 `__zero_events__`; JUnit + `.xcresult`) |
| Host LLDB attach (`--bundle-id`, Round 2) | pass (PID 12621, 42 threads, 76 images, `0xCC` @ `0x1000009e0`, clean detach, 1,124 packets) | pass (PID 17907, 42 threads, 76 images, `0xCC` @ `0x1000009e0`, clean detach, 1,124 packets) |
| WebKit Remote Inspector (`WKWebView` + Safari, Round 2) | pass (5/5 ops: `WKWebView` 3.75-18.95 ms, Safari 16.21-1,483.21 ms) | pass (5/5 ops: `WKWebView` 3.59-10.65 ms, Safari 83.29-1,654.51 ms) |
| CoreAudio virtual mic `0x1003` / `XSI0` (Round 2) | pass (440 Hz 0.35355339, 1,000 Hz 0.28284271, clear 0.00000000; 144,384 frames) | pass (440 Hz 0.35355339, 1,000 Hz 0.28284271, clear 0.00000000; 144,384 frames) |
| Settled Settings a11y (11 samples, Round 2) | 17.752 ms CLI / 14.213 ms socket median (17 nodes, 0.0% idle CPU) | 16.474 ms CLI / 14.047 ms socket median (17 nodes, 0.0% idle CPU) |
| Boot timeline profiler: cold (Round 2) | 4,715.094 ms CLI / 4,328.60 ms frame / 90,829.08 ms UI / 115,872.00 ms ready | 5,428.123 ms CLI / 4,919.43 ms frame / 86,309.35 ms UI / 88,118.13 ms ready |
| Boot timeline profiler: auto-templated (Round 2) | 4,679.797 ms CLI / 4,292.46 ms frame / 34,495.87 ms UI / 38,054.09 ms ready | 4,096.738 ms CLI / 3,486.85 ms frame / 34,650.32 ms UI / 37,157.39 ms ready |
| Round 7 audit, JUnit/`.xcresult` and faults | 9/9 artifact pairs, 0/0/0 crashes/panics/aborts, 0 `SIGEXC`, clean teardown | 9/9 artifact pairs, 0/0/0 crashes/panics/aborts, 0 `SIGEXC`, clean teardown |

Honest Phase G caveats recorded in [Phase G receipts][phaseC]: Docker's first
Rust hosted invocation logged one internal `FrontBoard` `ProcessExited`
(`Code=3`) that `xsim-appctl` recovered cleanly within the same CLI call (zero
crash, signal or abort); both engines recorded non-fatal
`Unimplemented syscall (440)` diagnostic entries in logs; `XCUITest` runs
through `XsimXCUITestBridge.dylib` without Apple's `testmanagerd` daemon, and
the verified UIKit test fixtures rendered at `375x667 @3x` and `320x480 @3x`
rather than full native `390x844`; opt-in live PipeWire/PulseAudio hardware
microphone capture (`XSIM_SERVE_MIC_SOURCE=pipewire\|pulse`) was verified with
offline mocks only; `debugserver` `ptrace` attachment is verified on `x86_64` Linux only; and while `simctl boot` CLI returns in `4.1-4.7 s`,
settled templated Home readiness still takes `37-38 s` (`88-116 s` cold, with
Podman cold using the `25 s` wallpaper settlement fallback).

### Phase H reliability, graphics sync, native tests and dual-engine verification

Phase H commits `54a851e` through `e12d0e7` (including `29e9d98` corner/edge
black-frame stats and `2.04 s` quiescence, `de39137` `xsim-gpud` `host_imported`
read/delete drain and cross-process `IOSurface`/present synchronization, and
`e12d0e7` `WBTabGroupSyncAgentProxy._remoteObjectProxy` lock+retain fix) passed
independent dual-engine live verification ([Phase H Round 3l][phaseC]) on
the Phase C image (`52f631b7d84d`, zero OCI rebuild, `64`
entries in [`adapters/MANIFEST.toml`](../adapters/MANIFEST.toml)) using
`target/release/xsim` (`sha256` `59fc83c4...`), rebuilt
[XsimA11yHostSim.dylib](../adapters/display/a11y_host_sim.c) (`sha256`
`4ae3dba9...`) and [XsimNetProxySim.dylib](../adapters/display/net_proxy_sim.c)
(`sha256` `c4b7b09d...`).

| Phase H Round 3l live check | Rootless Podman | Non-root Docker |
| --- | ---: | ---: |
| Cold boot (create / CLI / marker / verified Home / shutdown) | 1.59 ms / 4,884.74 ms / 85,324.50 ms / 85,452.13 ms / 1,537.15 ms | 1.59 ms / 4,413.24 ms / 79,006.87 ms / 79,103.50 ms / 1,671.58 ms |
| Auto template capture & warm seed SHA-256 match | 2,618 files, matching preboot SHA-256 | 2,722 files, matching preboot SHA-256 |
| Warm boot (create / CLI / marker / verified Home / shutdown) | 543.27 ms / 3,565.76 ms / 26,891.47 ms / 27,944.49 ms / 943.10 ms | 514.27 ms / 3,523.38 ms / 26,547.39 ms / 27,062.41 ms / 844.72 ms |
| Zero-delay MobileSafari 6/6 orientation (`/screenshot.png`, `/health`) | 6/6 pass (max quadrant `0.02241`, plain `/health` omits stats, clean crops) | 6/6 pass (max quadrant `0.02241`, plain `/health` omits stats, clean crops) |
| Loopback HTTP (`openurl` CLI / first GET / total GETs / verified DOM) | 5,597.11 ms / 1,431.87 ms / 5 / 11,166.87 ms (`10` DOM nodes) | 3,631.88 ms / 728.65 ms / 6 / 10,127.02 ms (`12` DOM nodes) |
| Settings deep links (`App-prefs:root=General` + `app-settings:`) | 700.11 ms (`17` nodes) / 2,056.28 ms (`17` nodes), clean crops | 594.43 ms (`28` nodes) / 2,116.09 ms (`17` nodes), clean crops |
| Preset `ci-default`, hardware/status/biometric/location/keychain/privacy | All pass (`ci-default` 3,940.79 ms, `status_bar`, `biometric`, `location`, `keychain`, `privacy`) | All pass (`ci-default` 3,760.02 ms, `status_bar`, `biometric`, `location`, `keychain`, `privacy`) |
| Native `NSURLSession` HTTP 203 mock (`net rule-add` + live app) | `NET status=203 body=mock-203-podman` (867.54 ms launch) | `NET status=203 body=mock-203-docker` (696.64 ms launch) |
| Compiled tests (12 XCTest + 12 Swift Testing + 1 `390x844` XCUITest), hosted, negatives & LCOV | 25/25 full (8,287.63 ms), 1/1 hosted, 2/2 fail (`0/1` + `__zero_events__`), LCOV 12/12, exact CLI/JUnit/`.xcresult` parity | 25/25 full (7,821.63 ms), 1/1 hosted, 2/2 fail (`0/1` + `__zero_events__`), LCOV 12/12, exact CLI/JUnit/`.xcresult` parity |
| Named snapshots (`save` / `list` / `restore` / `delete`) & staging cleanup | Sentinel restored, 14 Apple `com.apple.*` tmp dirs intact | Sentinel restored, 14 Apple `com.apple.*` tmp dirs intact |
| First-session strict audits (`cold logs/session`, `warm logs/session`) | 4/4 `0/0/0` (563 cold T3, 933 warm T3), 0 leaked containers | 4/4 `0/0/0` (526 cold T3, 944 warm T3), 0 leaked containers |

Honest Phase H caveats recorded in [Phase H Round 3l][phaseC]: Apple's iOS 26
TipKit onboarding popover ("View Bookmarks, Share Menu, and Open Tabs") dimmed
Safari's Reload/More toolbar buttons and cast a right-edge shadow in landscape
and portrait until dismissed (dismissal restored full button contrast and
removed the edge shadow with zero changed pixels in the top 500 rows on both
engines); Podman's test harness hit one transient exit `143` during the initial
loaded landscape-left rotation before completing all three loaded rotations
cleanly on that same warm session with `0/0/0` post-shutdown audits; and
`/frame.png` returned HTTP 404 while the supported `xsim-serve` endpoint
`/screenshot.png` served all 12 immediate captures cleanly.

### Waves 3 and 4

`xsim-gpud` publishes frames only after successful GPU completion. A two-entry
LRU cache in `xsim-viewer` retains both `dma-buf` imports per stream.
`serve-sim` reuses a completed PNG when the display, frame, orientation and
raw capture setting match.

Three concurrent `lavapipe-1x` devices shared one `xsim-gpud`. Each passed the
strict compatibility audit (`0/0/0`) in both runs. The [combined host and container footprint](portability-matrix.md#waves-3-and-4)
was 5.94 GiB in Wave 3 and 6.25 GiB in Wave 4. The containers alone used
4.99 GiB and 5.30 GiB, respectively. Wave 4 included 3.81 GiB of anonymous
container memory. All five NVIDIA warm-boot cycles passed strict audits
(`0/0/0`). Cycle 1 also verified snapshot save, list, restore and delete.

### Waves 5-10

Since Wave 5 each Lavapipe device gets its own daemon by default while
retaining a shared cache. The [Lavapipe benchmark](../runtime/bench_lavapipe_ci.py)
separates swipe request intervals from deceleration and counts gaps of
at least 33.3 ms within a gesture. A gap in sampled frame sequence numbers
can reflect sampler scheduling. Use `/health` to check active streams and
the most recent successful H.264 backend separately.

The [single-host smoke results](portability-matrix.md#waves-5-10) show why
first-frame and Home readiness need separate checks. On cold `lavapipe-1x`,
boot returned in 4.80 s, then status took 80.54 s and Home settled at 80.90 s
after boot return (50.96 active FPS). On warm `lavapipe-2x` the corresponding
times were 4.09 s, 20.07 s and 20.19 s (30.39 active FPS). The different
migration states prevent isolating the performance cost of scale alone.

### Standby and frame pacing

[bench_stage_c_boot.py][stageC] and the [Phase D Run 3 receipt][phaseC] track
standby cgroup CPU delta, resume CLI completion, and the first new frame after
wake.

| Engine | Standby CPU delta over 2 s | `simctl boot` resume CLI | Resume to new frame |
| --- | ---: | ---: | ---: |
| Rootless Podman | 0 us | 6.36 ms | 44.74 ms |
| Non-root Docker | 0 us | 86.14 ms | 145.39 ms |

The initial [Phase C Podman qualification][phaseC] measured 22 swipes at
120 Hz ProMotion and sampled idle CPU after settlement. These are separate
from Phase C Run 4 and the broader [Stage B workload][stageB].

| Sample | Observed range |
| --- | ---: |
| Active frames | 119.68-120.00 FPS |
| Drag frames | 119.69-120.15 FPS |
| Idle `darlingserver` | 2.00%-2.20% |
| Idle `SpringBoard` | 1.40%-1.60% |
| Idle `backboardd` | 0.20% |
| Idle `lsd` | 0.00%-0.40% |

Phase D Run 3 separately measured `118.51 FPS` drag (`96.57 FPS` active) on
Podman with `0/242` throttled cgroup periods (`1/255` periods / `354 us`
throttled on Docker warm) and `0/0/0` strict `session/logs` audits across all
six Phase D runs, while noting one transient non-recurring `SIGILL` in Docker
auto-templated `dserver.log` outside `session/logs`.

### Rendering and GPU coverage

| Visual check | Evidence |
| --- | --- |
| Retina geometry | The [display profile](../runtime/multi_os_bringup.py) specifies 1170x2532 at 3x. [Portability runs][phaseC] check the framebuffer. |
| Home appearance | [Stage A][roadmap] captured MercuryPoster and live Calendar and Maps widgets on warm Home. Wallpaper settlement can lag the first cold frame. |
| Motion and transparency | The full-profile probes use normal rendering without requesting Reduce Motion or Reduce Transparency. No paired pixel comparison establishes zero visual degradation. |

The [fleet benchmark][fleet] runs `xsim-viewer --headless-bench 60` with
readback verification. Its FPS measures the viewer alone. The live column
uses the [swipe run][phaseC] and [app and XCTest corpus][compat].

| Vulkan backend | Headless viewer | Guest workload or qualification |
| --- | ---: | --- |
| NVIDIA GTX 1660 Ti (`hardware`) | 315.61 FPS | About 120 FPS during live swipes. 36/36 app and 36/36 XCTest cases. |
| Mesa `lavapipe` | 151.79 FPS | 36/36 app and 36/36 XCTest cases. Each corpus totals 72/72 across both backends. |
| AMD RADV | Unmeasured | Unit and protocol coverage only. Physical GPU pending. |
| Intel ANV | Unmeasured | Unit and protocol coverage only. Physical GPU pending. |

Repeat the host measurements with
`python3 runtime/bench_fleet_matrix.py --run-host-bench --bin-dir target/release --frames 60`.
The [vendor-selection test](../crates/xsim-gpud/src/udmabuf.rs)
`vendor_qualification_covers_nvidia_radv_anv_and_lavapipe` checks import
policy independently of physical hardware.

### OCI runtime footprint

The [Wave 6.29 image receipts][phaseC] report six matching RootFS layers
across engines. The [Ubuntu 24.04 recipe](../oci/Runtime.Containerfile) and
[image builder](../oci/build_runtime_image.py) define the runtime.
[Release packaging](../packaging/build_release.py) exports the OCI archives.

| Artifact | Phase C measurement |
| --- | ---: |
| Podman uncompressed image | 339,213,458 B |
| Docker uncompressed image | 330,111,933 B |
| Installed dpkg packages | 113 |
| OCI tar with gzip layers (default) | 130,077,184 B |
| OCI tar with zstd layers (`export-oci --out-dir "$OUT_DIR" --compression zstd`) | 114,683,904 B |

## 6. Next gaps in priority order

1. Cut templated Home boot wall time from `26.5-26.9 s` (`27.1-27.9 s` verified Home, `3.5-3.6 s` CLI return) toward `< 15 s` using the [boot timeline profiler](../runtime/profile_boot_timeline.py) milestones (`first_frame` -> `home_ui_seen` -> `home_ready`).
2. Qualify physical `aarch64` hosts and live iOS 27+ ARM64 execution (Cells 2 and 3), including ARM64 `ptrace` attachment in `debugserver`, and repeat graphics workloads on physical AMD RADV and Intel ANV GPUs.
3. Extend `simctl net` transparent interception beyond `NSURLSession` ([XsimNetProxySim.dylib](../adapters/display/net_proxy_sim.c)) to cover raw guest POSIX socket traffic if needed.
4. Live-verify opt-in host PipeWire/PulseAudio hardware microphone capture (`XSIM_SERVE_MIC_SOURCE`) and Apple `testmanagerd` parity if needed beyond the StackFlip accessibility/HID bridge.
5. Keep Tier 3 device-dependent hardware (Camera, BLE, ARKit IMU/LiDAR) and Siri truthfully refused or disabled unless host virtualization backends are added.

[appctl]: ../runtime/xsim_appctl.m
[benchFleet]: ../runtime/bench_fleet_matrix.py
[boot]: ../runtime/in_container_boot.py
[commands]: ../crates/xsim-simctl/src/command_table.rs
[compat]: compatibility-matrix.md
[corpus]: ../runtime/run_third_party_corpus.py
[dx]: ../crates/xsim-simctl/tests/dx_suite.rs
[fixtures]: ../crates/xsim-simctl/tests/parity_fixtures.rs
[fleet]: fleet-benchmarks.md
[multifs]: ../runtime/run_multifs_matrix.py
[phaseA]: ../crates/xsim-simctl/tests/phase_a_tools.rs
[phaseC]: portability-matrix.md
[roadmap]: roadmap.md
[runner]: ../runtime/xctest_runner.py
[stageA]: ../runtime/run_stage_a_parity.py
[stageB]: ../runtime/bench_stage_b_fps.py
[stageC]: ../runtime/bench_stage_c_boot.py
[stageD]: ../runtime/verify_stage_d.py
[stagei]: ../crates/xsim-simctl/tests/stage_i_parity.rs
