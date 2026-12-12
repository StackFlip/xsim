# Apple Simulator parity on Linux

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
and MJPEG. A 120 Hz display and a 120 FPS stream are separate settings. The
default stream target is 60 FPS. Section 4 shows how to request 120 FPS.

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
refer to the [roadmap](roadmap.md), while Phase C, Phase D and Phase E identify later
optimization and agent/test parity runs.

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
| Offline install | Stage an app on a shutdown device. | Local staging creates a readable app container. The fixture checks its `Info.plist` before boot. | `close` | [parity_fixtures.rs][fixtures] · `full_offline_device_and_app_lifecycle_enforces_apple_exit_codes` |
| Launch, terminate and uninstall | Address apps by bundle ID. | `launch` returns a PID and the app renders. The runner checks `terminate` and `uninstall` exit codes. | `same` | [run_third_party_corpus.py][corpus] |
| App inventory and environment | Query installed apps and launch environment. | `listapps` reads bundles and metadata. `getenv` reads the booted session's spawn environment. | `close` | `listapps booted --json`, `getenv booted TZ`, [stage_i_parity.rs][stagei] · `listapps_and_getenv_enforce_booted_state_and_match_fixtures` |
| Guest process | Run a guest executable. | `spawn` runs the audio probe and SDK test runner with child environment overrides. | `same` | [verify_stage_d.py][stageD] · `_verify_wave2_clipboard_and_audio`, [run_third_party_corpus.py][corpus] |
| Built-in apps | Open apps from Home. | Stage A opened 17/17 on the first attempt, including Calendar, Maps, Safari, Settings, Photos, Files and Contacts. Phase C rechecked Calendar and Maps. Preview was captured at splash. Siri is outside this set. | `close` | [run_stage_a_parity.py][stageA], [Phase C receipts][phaseC] |
| Maps | Display map content and respond to gestures. | First launch can show location, widget and ETA prompts. The probe dismisses them. Online map content depends on L2 DNS and reachable Apple endpoints. | `close` | [run_stage_a_parity.py][stageA] · `_dismiss_maps_modals`, [bench_stage_b_fps.py][stageB] · `maps_pan_zoom` |
| Home and app state | Switch apps and return to prior state. | Stage B scrolls Settings, opens Calendar and Wallet, pans Maps and returns Home. These transitions do not assert restoration of a particular scroll position or document. | `close` | [bench_stage_b_fps.py][stageB] · `settings_scroll`, `app_transitions`, `maps_pan_zoom` |
| HTTPS URLs | Dispatch URLs to a registered app. | Stage A opened Safari and logged successful L2 DNS lookups. Phase E verified in-container HTTP GET and live MobileSafari WebContent DOM rendering on Podman and Docker, while noting a transient FBSOpenApplicationServiceErrorDomain Code=3 exit 1 on cold Podman openurl before Safari loaded the page. | `close` | `openurl booted https://stackflip.dev`, [run_stage_a_parity.py][stageA] · `_verify_safari_openurl`, [Phase E receipts][phaseC] |
| Settings deep links | Open an app's settings from a URL. | No passing Settings URL probe was found. Opening Settings by bundle ID only verifies app launch. | `gap` | Compare [appctl][appctl] · `cmd_openurl` with [bench_stage_b_fps.py][stageB] · `_run_settings_scroll` |
| WebKit and third-party apps | Render apps and embedded web content. | The [recorded corpus][compat] passed 72/72 app cases across both backends, including OSS samples and framework probes. The WebKit case uses inline HTML and checks HTTPS scheme support. | `close` | [run_third_party_corpus.py][corpus] with `--backend both`, [corpus_sources.py](../runtime/corpus_sources.py) · `testWKWebViewConfigAndURLSchemeSupport` |
| App logs and crashes | Inspect logs and diagnostic reports. | `log` reads session, host and device log files with text filtering. Boot creates `Library/Logs/DiagnosticReports`. Recursive crash retrieval and full unified-log predicates are unverified. | `close` | `log booted show`, `log booted stream --predicate SpringBoard --timeout 2`, [verify_stage_d.py][stageD], `wave3_log_show_and_validation_work_without_booted_session` |

**Corpus denominator.** The [published results][compat] count 36 cases on
`nvidia` and 36 on `lavapipe`. App launches and XCTest runs each total 72.
The 17 Home launches in Stage A are a separate workload.

### Tests, debugging and inspection

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Logic and framework XCTest bundles | Run a bundle with Apple's SDK `xctest`. | The corpus uses `spawn` with Apple's runner and requires exit 0 plus `0 failures` (`72/72` across both backends). Phase E live-verified CLI `xsim simctl xctest run` on Podman and Docker with dynamic user-supplied Apple devtools staging, binary `NSKeyedArchiver` `.xctestconfiguration` plists, JUnit XML, `.xcresult/summary.json`, passing/failing/filtered runs and fail-closed zero-event rejection (`__zero_events__`, exit 1). | `close` | [run_third_party_corpus.py][corpus] · `stage_xctest_devtools_and_bundles` and `--backend both`, [Phase E receipts][phaseC] |
| Offline planning and reports | Parse `.xctestrun`, schedule targets and collect results. | `xctest` supports `parse`, `shard`, `coverage`, `merge-lcov`, `report` and `run --dry-run`. Tests cover longest-processing-time scheduling, failed-shard recovery, `.xcresult` output, JUnit XML and LCOV. Automatic flake detection and full Xcode result compatibility are unverified. | `close` | [xctest_suite.rs](../crates/xsim-simctl/tests/xctest_suite.rs), [test_xctest.py](../runtime/test_xctest.py), `xctest run pool --xctestrun suite.xctestrun --dry-run` |
| App-hosted XCTest | Inject an Xcode-built `.xctest` into its host. | Both [xctest.rs](../crates/xsim-simctl/src/xctest.rs) and [xctest_runner.py][runner] stage user-supplied Apple XCTest frameworks, generate binary `NSKeyedArchiver` `.xctestconfiguration` plists, wire `IDEBundleInjection` for app-hosted targets and fail closed on zero test events (`__zero_events__`, exit 1). App-hosted injection is verified with offline fixtures; live Phase E runs verified compiled logic `.xctest` bundles on Podman and Docker. | `close` | [xctest_suite.rs](../crates/xsim-simctl/tests/xctest_suite.rs), [test_xctest.py](../runtime/test_xctest.py), [Phase E receipts][phaseC] |
| XCUITest | Coordinate `XCUIApplication` through `testmanagerd`. | UI target metadata and `.xctestconfiguration` staging parse and fail closed on zero events, but no live `testmanagerd` XCUITest session is established. | `gap` | [xctest_runner.py][runner] · `parse_xctestrun` and host launch |
| Swift Testing | Execute tests and receive guest events. | Both runners pass `--event-stream-output-path`, parse Swift Testing JSONL and console events alongside XCTest output and fail closed on zero events. Verified with offline fixtures; live guest emission of a Swift Testing binary remains unverified. | `close` | `test_parses_mixed_xctest_swift_testing_and_lcov` in [test_xctest.py](../runtime/test_xctest.py) and [xctest_suite.rs](../crates/xsim-simctl/tests/xctest_suite.rs) |
| LLDB attach | Read and change live task memory and thread registers. | `debugserver` implements `probe`, `lldb-config` and `serve`. [RSP packet handling](../crates/xsim-simctl/src/gdb_stub.rs) uses an in-memory target without a Darling Mach task attachment. | `gap` | [dx_suite.rs][dx] · `gdb_stub_rsp_codec_breakpoints_memory_swift_libraries_and_tcp_session` |
| WebKit Remote Inspector | Inspect Safari and web views. | `web_inspector booted` supports `targets`, `eval`, `dom`, `navigate` and `console`. The [WIR and JSON-RPC 2.0 client](../crates/xsim-simctl/src/web_inspector.rs) needs a Unix or TCP bridge to guest `webinspectord`. | `gap` | [dx_suite.rs][dx] · `web_inspector_wir_framing_and_loopback_rpc_roundtrip` |

## 3. Simulated hardware and system features

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Touch, drag and pinch | Inject one or more touches. | `POST /input` and binary `/ws` events reach Indigo. Stage D checks a swipe, two-finger packets, scroll movement and delivery errors. | `same` | [verify_stage_d.py][stageD] · `_verify_wave1_input_and_viewer`, `end_to_end_serve_shm_png_streams_and_ws_indigo` |
| Rotation and screenshots | Rotate the UI and view an upright capture. | Orientation notifications and viewer GPU rotation are separate. The PNG comes from the source framebuffer. Upright output after every rotation is unverified. | `close` | `ui booted orientation landscape-left`, `io booted screenshot rotated.png`, `live_vulkan_rotate_pass_rotates_2x4_across_all_4_orientations` |
| Hardware keyboard | Forward key down and up. | The Indigo bridge accepts USB HID key events, including A and Escape in Stage D. | `same` | [verify_stage_d.py][stageD] · `_verify_wave1_input_and_viewer` |
| Software keyboard | Toggle the on-screen keyboard with Cmd-K. | With the hardware keyboard attached the software keyboard stays hidden. No Cmd-K toggle is wired. | `gap` | [Viewer input](../crates/xsim-viewer/src/app.rs) and [Indigo input](../crates/xsim-serve/src/input.rs) |
| Audio playback | Route app audio to the host. | `XsimAudioHostSim.dylib` sends CoreAudio PCM to PipeWire or PulseAudio. Stage D measured 439.45 Hz over PipeWire. Ogg/Opus output has a separate HTTP test. | `close` | [verify_stage_d.py][stageD] · `_verify_wave2_clipboard_and_audio`, `audio_opus_http_endpoint_streams_ogg_opus_and_cli_parses_options` |
| Microphone | Supply host audio to a guest app. | The [audio receiver](../crates/xsim-serve/src/audio.rs) handles guest output only. | `gap` | No input loopback probe |
| Location | Set, clear or replay locations. | Stage D checks `set` and `clear`. [appctl][appctl] appends `start` waypoints through `CLSimulationManager`. The [parser](../crates/xsim-simctl/src/parse_dev.rs) consumes `--rate`, `--speed` and `--interval` without applying them. | `close` | [verify_stage_d.py][stageD], `location booted start 37.77,-122.42 37.78,-122.41`, `parses_wave3_location_privacy_media_log_cmds` |
| Media injection | Add media to Photos. | `addmedia` uses `PHPhotoLibrary`. Stage D checks DCIM files and opens Photos. Its screenshot caught the splash screen. | `close` | [verify_stage_d.py][stageD] · `_verify_wave3_simctl_and_fps` |
| Files and app containers | Resolve app and data directories. | `get_app_container` maps guest paths to host-accessible directories in the device bind mount. Both paths are checked. | `same` | [run_third_party_corpus.py][corpus] · `get_app_container booted dev.stackflip.corpus.kingfisher app` and repeat with `data` while installed |
| Push | Simulate a local notification payload. | `push` sends JSON via [appctl][appctl]. Stage D recorded a visible Settings badge. It does not check every notification UI or app callback. | `close` | [verify_stage_d.py][stageD] · `push` to `com.apple.Preferences`, [Stage D results][roadmap] |
| Privacy and TCC | Grant, revoke or reset permissions. | Stage D exercises `privacy` with `grant`, `revoke` and `reset` for Photos. Location uses CoreLocation SPI with per-bundle readback. Global location reset is unsupported. | `close` | [verify_stage_d.py][stageD], [phase_a_tools.rs][phaseA] · `appctl_source_uses_verified_spis_and_drops_liverpool`, [appctl][appctl] · `cmd_privacy_location` |
| Face ID and Touch ID | Simulate enrollment and a match or failure. | Face ID permission alone cannot produce a match. `BiometricKit/FaceIDSecureEnclave` is Tier 3, Darwin `ENOTSUP` (45). The catalog records the selector error. A CLI exit of 45 is unverified. | `gap` | `xsim compat catalog`, [refusal catalog][compat] |
| Physical sensors | Physical camera, BLE and ARKit hardware remain device-dependent. | Camera, Bluetooth radio and ARKit IMU/LiDAR selectors are Tier 3, `ENOTSUP` (45). | `gap` | `xsim compat catalog`, [refusal catalog][compat] |
| Shake | Send the simulated UIKit shake event. | `/control/shake` invokes `ui` and [appctl][appctl] posts `com.apple.UIKit.SimulatorShake`. Stage D checks successful dispatch. | `same` | `ui booted shake`, [verify_stage_d.py][stageD] · `_verify_wave1_input_and_viewer` |
| Memory warning | Simulate pressure in an app. | Boot prepares the warning file and environment variable. Delivery to an app is unverified. `memorystatus_control` is intentionally Tier 3, `ENOSYS` (78). | `close` | `getenv booted SIMULATOR_MEMORY_WARNINGS`, [in_container_boot.py][boot] · `ensure_device_data`, [syscall table][compat] |
| Appearance | Switch light and dark modes. | Stage D reads back the setting and measures screenshot luma in both modes. | `same` | `ui booted appearance dark`, [verify_stage_d.py][stageD] · `_verify_wave3_simctl_and_fps` |
| Dynamic Type and Increase Contrast | Change text size and contrast. | `content_size` and `increase_contrast` have parser and guest SPI source checks. Stage D does not measure either visual effect. | `close` | [phase_a_tools.rs][phaseA] · `parses_every_content_size_token_and_getter`, `parses_increase_contrast_getter_and_setters`, `ui booted content_size`, `ui booted increase_contrast` |
| Status bar | Override indicators and clear overrides. | Stage D sets 9:41, Wi-Fi bars and battery level, captures a screenshot and clears the override. [appctl][appctl] handles cellular flags outside that live probe. | `close` | [verify_stage_d.py][stageD] · `status_bar booted override --time 9:41 --batteryLevel 100 --wifiBars 3`, `status_bar booted clear` |
| Clipboard | Exchange text with the device. | Bidirectional UTF-8 round trips through the CLI and HTTP clipboard. | `same` | [verify_stage_d.py][stageD] · `_verify_wave2_clipboard_and_audio`, `pbcopy booted`, `pbpaste booted` |
| PNG screenshot | Write a file or stdout. | `serve.sock` supplies PNG bytes for both destinations. | `same` | `io booted screenshot screen.png`, `io booted screenshot -`, [parity_fixtures.rs][fixtures] · `captures_live_png_screenshot_from_xsim_serve` |
| Screen recording | Save a movie. | `recordVideo` muxes XSF0 H.264 into MP4 using the host `ffmpeg` CLI. Direct `/stream.xsf0` streaming needs no external muxer. | `close` | `io booted recordVideo --duration 2 clip.mp4`, `record_video_device_muxes_loopback_h264_xsf0_and_enforces_force` |
| Time zone | Follow the host clock zone. | `XSIM_HOST_TZ` selects container `tzdata`, guest `/var/db/timezone` and `TZ`. Phase C observed `Asia/Beirut`. | `same` | `getenv booted TZ`, [test_runtime.py](../runtime/test_runtime.py) · `test_stage_timezone_links_localtime_and_replaces_stale_zone`, [Phase C][phaseC] |
| Locale and region | Configure language and region. | No explicit `--locale` in the [parser](../crates/xsim-simctl/src/lib.rs). Apple defaults or launch environment changes lack a verified end-to-end locale probe. | `gap` | `xsim simctl help`, [command table][commands] |
| Siri | Invoke the assistant where supported. | Siri does not open. The initial device preferences disable Assistant and Dictation. | `gap` | [in_container_boot.py][boot] · `ensure_device_data` |

### Device lifecycle

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Erase | Reset a shutdown device. | The offline lifecycle fixture checks erase after install, then deletion. | `close` | [parity_fixtures.rs][fixtures] · `full_offline_device_and_app_lifecycle_enforces_apple_exit_codes` |
| Clone | Duplicate a shutdown device. | Copies device data using `cp -a --reflink=auto` where available, with copy fallback. Active sources are rejected. | `same` | [stage_i_parity.rs][stagei] · `clone_copies_data_dir_and_rejects_booted_device` |
| Pairing | Pair, activate or unpair watch and phone. | `pair`, `pair_activate`, `unpair` and `list pairs` update and display pair records. Live watch connectivity remains unqualified. | `close` | [stage_i_parity.rs][stagei] · `pair_unpair_pair_activate_and_list_pairs_fixtures_parity` |
| Keychain files | Add a root or leaf certificate and reset the keychain. | `keychain` stages `add-root-cert` and `add-cert` under `Library/Keychains/xsim-certs`. `reset` removes staging and database files. | `close` | [stage_i_parity.rs][stagei] · `keychain_adds_pem_der_certs_and_resets_cleanly` |
| TLS trust | Use the added root in a guest TLS connection. | No verified `trustd` import at boot or live reload. Restarting alone has no demonstrated effect. | `gap` | Compare [certificate staging](../crates/xsim-simctl/src/extra_cmds.rs) with [boot setup][boot] |
| Device templates | Create or clone a device. | `template capture`, `list` and `delete` manage engine-scoped (`__podman`/`__docker`) data trees. Clean shutdown of a settled device without user apps automatically captures a template, and `create` seeds new devices via `--reflink=auto` with zero manual steps. Phase D verified first-try capture and seeding on both engines, including non-root cleanup of 226 read-only `0555` PosterKit temp directories on Docker. | `better` | [template.rs](../crates/xsim-simctl/src/template.rs) · `captures_matches_lists_clones_and_deletes_golden_template`, `auto_capture_requires_readiness_clean_apps_and_enabled_flags`, `capture_clone_and_delete_handle_readonly_posterkit_dirs_under_docker`, `template list --json`, [Phase D receipts][phaseC] |
| Prewarm | Boot a device before a workload. | `prewarm` boots, waits for settlement and enters standby. Stage E measured a subsequent wake. | `better` | `prewarm <udid>`, `boot <udid>`, `prewarm_accepts_standby_and_rejects_booted`, [Stage E][roadmap] |
| Standby | Retain a running device between tasks. | `standby` freezes its cgroup v2 workload. `boot` thaws it. Section 5 separates resume command time from first-frame latency. | `better` | [bench_stage_c_boot.py][stageC] · `standby_cpu_delta_usec_2s` and `resume_cli_ms` |

## 4. Agent, automation and fleet features

| Feature | macOS Simulator | xsim | Status | Repeatable Probe |
| --- | --- | --- | --- | --- |
| Headless OCR and accessibility checks | Inspect screens with developer tools. | `xsim-serve` supplies PNGs and live accessibility trees. `a11y snapshot` defaults to live accessibility (`--ocr` selects pure-Rust OCR fallback), alongside snapshot diffs and WCAG 2.1 contrast, label and target-size checks. `a11y tap` accepts `@eN`, `--label <text>`, or `x,y` with optional `--snapshot`, and `a11y wait --text <substring> [--timeout <secs>] [--json]` fails closed on timeout. | `better` | `a11y snapshot booted --ocr --json`, [a11y_suite.rs](../crates/xsim-simctl/tests/a11y_suite.rs) covers `snapshot`, `diff`, `audit`, `ocr`, `tap` and `wait` with fixtures and a mock socket |
| Live accessibility tree | Query UIAccessibility elements. | [XsimA11yHostSim.dylib](../adapters/display/a11y_host_sim.c) streams live UIKit, SpringBoard and WebKit `WebContent` accessibility snapshots over `a11y.sock` to [xsim-serve](../crates/xsim-serve/src/a11y.rs) (`GET /a11y/snapshot` and `GET /ax`) and `simctl a11y` (`source: "live_a11y"`, with `--ocr` fallback). Phase E live-verified Home, Settings and MobileSafari DOM snapshots, `--label` `tap --snapshot` and fail-closed `wait` on Podman and Docker. | `same` | `a11y snapshot booted --json`, `a11y tap booted --label General --snapshot --json`, `a11y wait booted --text About --timeout 10 --json`, [stage_g_serve.rs](../crates/xsim-serve/tests/stage_g_serve.rs), [a11y_suite.rs](../crates/xsim-simctl/tests/a11y_suite.rs), [Phase E receipts][phaseC] |
| Remote video, audio and input | View and interact through Simulator. | `/stream.xsf0?codec=h264&fps=120` requests 120 FPS. The encoder tries NVENC, VA-API and OpenH264. The [host run][fleet] measured NVENC and OpenH264 at 384x832. VA-API was unavailable. `/stream.mjpeg`, `/audio.opus` and binary `/ws` input are also available. | `better` | [stage_g_serve.rs](../crates/xsim-serve/tests/stage_g_serve.rs), `end_to_end_serve_shm_png_streams_and_ws_indigo`, `target_fps_uses_only_explicit_env_and_defaults_to_60` |
| Agent APIs | Use local CLI and automation tools. | HTTP `POST /mcp` exposes 10 tools. The standalone [command table][commands] exposes 45 `xsim rpc` methods and 45 `xsim mcp` tools over stdio. Counts describe discoverable operations, including incomplete bridges. | `better` | `xsim rpc --list`, `tools/list` via `xsim mcp` and `POST /mcp`, [rpc_mcp.rs](../crates/xsim-cli/tests/rpc_mcp.rs), `mcp_http_endpoint_initializes_lists_tools_and_takes_display_screenshot` |
| Fleet admission and warm pool | Manage multiple devices. | `FleetSupervisor` uses `flock` leases. Pool checkout thaws a slot and return can freeze it. Host jetsam policy uses cgroup memory statistics. The policy tests use synthetic cgroup files. | `better` | `enforces_exclusive_flock_leases_and_admission_bounds`, `checks_out_thaws_and_returns_frozen_slot_with_template_restore`, `reads_cgroup_stats_and_executes_reclaim_on_synthetic_dir` |
| Shared GPU | Multiple simulated devices share host graphics. | One `deviceUUID`-scoped `xsim-gpud` multiplexes clients. [Stage G][roadmap] booted two concurrent NVIDIA Podman devices on one daemon. The eight-client benchmark measures handshakes only. | `better` | [bench_fleet_matrix.py][benchFleet] with `--run-host-bench`, `ipc_bind_device_endpoint_routes_scoped_present_and_retires_scope_cleanly`, compare the daemon PID after `boot <udid>` on two devices |
| Standby CPU and resume | Keep devices available between jobs. | Both tested engines showed 0 us of cgroup CPU time over two seconds in standby and millisecond-scale resume commands. | `better` | `standby <udid>` then `boot <udid>`, [bench_stage_c_boot.py][stageC], [Phase C][phaseC] |
| Network faults and HAR | Use external inspection or app test hooks. | `net` supports `rule-add`, `rule-list`, `rule-clear`, `simulate`, `capture` and `export-har`. The [rule engine](../crates/xsim-simctl/src/net_mock.rs) handles simulated or loopback traffic and HAR 1.2. Transparent guest socket interception is missing. | `close` | [dx_suite.rs][dx] · `net_mock_rules_har_export_glob_and_loopback_http_faults` |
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
against `localhost/xsim-runtime:wave6.29` (`52f631b7d84d`) with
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

1. Live-verify app-hosted `IDEBundleInjection` with a GUI `.xctest` bundle, connect XCUITest to `testmanagerd` and verify live Swift Testing guest binary emission.
2. Add the Cmd-K software keyboard toggle, route microphone input to the guest and optimize SwiftUI Settings accessibility traversal latency (551.30 ms median on Podman and 982.97 ms on Docker).
3. Attach `debugserver` to real Darling Mach tasks for thread registers and memory, and bridge WebKit Remote Inspector to guest `webinspectord`.
4. Intercept guest `NSURLSession` and POSIX traffic transparently. Import staged TLS certificates and verify live trust changes without a reboot.
5. Qualify Cells 2 and 3 on physical `aarch64` hosts, including iOS 27+ ARM64 execution. Repeat graphics tests on physical AMD RADV and Intel ANV GPUs.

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
