# Making a remote xsim device feel responsive

## What users should be able to do

Open an iPhone in the stock T3 Device panel from desktop or Android. Scroll a list without the picture falling behind a finger. Tap a control and see the result immediately. Rotate and tap the correct target on the first try. Keep the same device available to the agent. Preserve ordinary simulator screenshots and the existing relay.

Use the iPhone 17e on iOS 26.5 as the first reference device. Track three independent outcomes.

1. **Correctness.** A usable Home Screen, keyboard and Settings app. A missing surface or an app exit fails this check even at 60 frames per second.
2. **Responsiveness.** Measure the delay to a visible result, including the slowest interactions. Frame rate alone misses queued video.
3. **Cost.** Measure host CPU, GPU, memory pressure, bytes transmitted and phone rendering work. Keep full resolution as the reference.

## What the first investigation established

- On the same Android phone the Simlock stream failed to decode over HTTP but worked over the relay. The [Android viewer fix](https://github.com/pingdotgg/t3code/pull/68605) restored LAN playback in a local build. The user still saw delayed taps, choppy scrolling, slow controls and slow rotation. This verifies connectivity only.
- The direct device screenshot showed a black wallpaper and two white widgets labeled “Waiting…”. The problem existed before video encoding. The initial full boot and both restarts recorded Home and used the [25-second fallback](../runtime/in_container_boot_readiness.py) without recording `wallpaper_seen_ms`. The failure persisted after startup. Both chronod and the deferred jobs reported successful startup.
- The test setup copied a prepared runtime and redirected `runtime_root` to files with different inode numbers. The generated index still referenced the original files. For the second restart we restored the original read-only root and verified its mounted inode against `ino_index.root_ino`. The local provisioning script now checks this relationship. Correcting the mount did not repair this device. Whether the mismatch affected its first boot remains open.
- In a read-only comparison of copied database files, the affected device had a SpringBoard Home Screen configuration but zero rows in chronod’s `ExtensionMetadata` and `Descriptors`. A separate iOS 26.5 device that recorded wallpaper detection had nine and eight rows respectively, including a Maps descriptor. The affected PosterBoard store lacked `com.apple.MercuryPoster`, which the reference had. Both LaunchServices stores contained the Maps and Mercury bundle names. These are clues about extension discovery or startup, not proof of a single cause. The devices have different histories.
- Settings → General → About caused the Preferences process to exit both before and after restoring the matching runtime. The simulator cgroup recorded no out-of-memory kill. Merely launching Settings does not cover this route.
- SpringBoard logged two failed connections to `com.apple.TextInput` while the keyboard was in use. The gray area was in the iOS swipe-typing tutorial. The log does not establish why the illustration was missing.
- The [input loop](../crates/xsim-cli/src/gateway/stream.rs) checked orientation on a 500 ms interval. A successful rotation could wait for a later poll before T3 got the new geometry. Each forwarded finger movement also went through a separate HTTP request, socket connection and server worker.
- The [controls renderer](../crates/xsim-cli/src/gateway/native/mod.rs) reads the latest shared frame, draws on a private copy and encodes it once. A 1170 × 2532 frame with a 4864-byte stride is about 11.7 MiB. A full copy at 60 frames per second moves about 705 MiB/s of payload for each viewer, before color conversion and upload. This is a capacity estimate, not a measurement of the bottleneck.

## Follow-up checks on fresh devices

Fresh iPhone 17e devices with a matching iOS 26.5 runtime displayed the wallpaper and Calendar. On two earlier images, Maps displayed a grid. On a later image, both widgets initially appeared white while the widget database had zero extensions. Calendar and full map tiles appeared as registration completed and survived a restart. Several runtime components changed between images. The comparison leaves the cause of the original device’s persistent failure open.

On both cold and warm boots, Settings exited with `SIGSEGV` after a failed lookup of `com.apple.medialibraryd.xpc` (Cocoa error 4099). Registering the existing media library service on demand in a disposable guest let About open on the same boot. Check this separately from controls and streaming. After dismissing the keyboard tutorial, typing and deletion also worked on a fresh device.

## Order of work

### 1. Recover the simulator first

- Preserve the affected device. Create an isolated fresh 17e with the matching runtime from its first boot. Use the same image, GPU, full profile and locale. Exclude templates that might carry the affected state. Check cold and warm boots with a direct screenshot, boot phases, the wallpaper provider and both widget descriptors. Confirm Calendar and Maps leave “Waiting…” and show actual content. Never erase an existing device to obtain a baseline.
- If the fresh device succeeds, compare the first registration of extensions and the persisted databases. Test any repair on a disposable copy. If it fails too, compare the same fresh boot on the last known working image, changing one component at a time. Keep runtime staging checks independent of widget tests. A copied tree must use compatible regenerated indexes and loader caches or retain the original read-only runtime root.
- Distinguish Home becoming interactive from wallpaper detection, deferred startup and actual widget content. Preserve the bounded boot fallback and report why it fired. Continue observing readiness after the fallback in diagnostics. A flat wallpaper can be valid, so use the readiness heuristic as evidence alongside screenshots.
- Trace PosterBoard, SpringBoard, chronod, WidgetRenderer and the Calendar and Maps extensions from registration through first snapshot. If images exist on disk but are missing on screen, check the active widget identity, snapshot selection, IOSurface delivery and composition before investigating video transport. Check locale and the LaunchServices registration state. Use a diagnostic boot with `XSIM_CAPTURE_UI_DAEMON_LOGS=1` if normal logs are insufficient.
- Capture the Preferences exit reason and first failing call on opening About with app stderr or a supported crash report. Track the keyboard service separately. Test first focus, dismissal of the typing tutorial, typing, deletion and the next focus after a restart. Do not suppress a crash or paint placeholder content to pass these checks.

### 2. Remove avoidable waits

- After a successful orientation request, the gateway now reads the confirmed geometry immediately and sends it to the initiating viewer. It keeps periodic detection for rotations performed elsewhere. A queued WebSocket ping checks ordering without a timing threshold. Exercise all four orientations on the device and verify the next touch and overlay position.
- Adapt the [desktop viewer’s keep-alive client](../crates/xsim-viewer/src/input_client.rs) to reuse one bounded Unix connection during a finger gesture. Preserve down, move, up and disconnect release ordering. Do not replay an event whose acknowledgement was lost. Test an idle connection, a refused event and a restart mid-gesture. Only consider coalescing intermediate moves if queue measurements warrant it.
- Trace the launcher separately from iOS. Its menu opens on release so a drag does not accidentally trigger a tap. Measure release to the first menu frame. Keep input off the artwork rendering path, cache only reusable artwork and wake the stream immediately when a menu changes.

### 3. Fix the stage that falls behind

| Observation | Next experiment | Reject the change if |
| --- | --- | --- |
| Long gaps in the original simulator frames | Trace guest scheduling, GPU submission, presentation and shared-frame publication. Inspect cgroup pressure and guest background work. | Smoother video hides missing original frames or broken services. |
| Fresh source frames but late encoder output | Compare direct video, launcher only and open menu on the same source. Check the actual encoder, frame copies, conversion, upload and pacing. Reuse buffers and evaluate copying only damaged rows with a safe full-copy fallback. | Screenshots include controls, frames tear, or untouched rows show old pixels. |
| Fresh encoded frames but bursts at the phone | Trace gateway write completion, proxy forwarding, LAN delivery and relay separately. Bound stale work before encoding and avoid buffering a whole response. | The change drops dependent H.264 frames or forces repeated keyframe reconnects. |
| Timely delivery but delayed display | Record decoder backlog, output callback and canvas presentation on Android. Compare opaque low-latency canvas rendering against the current player. Keep the latest decoded frame when behind and close unused frames. | Taps miss, the display tears, idle frames disappear, or decoding regresses on other devices. |
| Bandwidth or decoding is the limiting stage | Compare full resolution with a lower encoded resolution while preserving the simulated display, aspect ratio, touch mapping and original screenshot resolution. | Text becomes hard to read or the improvement is within run-to-run variation. |

### 4. Verify on quiet hardware

Keep builds and unrelated simulator jobs out of measurement windows. Record CPU, disk, CPU pressure, memory pressure, swap and GPU use before and during each batch. Discard contaminated runs. Do not stop other users’ sessions to obtain a quiet result.

1. Use one device and one viewer. Compare direct xsim, desktop Device, Android LAN and Android relay. Repeat with controls hidden, launcher visible and menu open where applicable. Add concurrent viewers only after the single-viewer baseline.
2. Repeat the same actions in alternating baseline and candidate runs. Include a first tap after idle, sustained scrolling, a direction change, menu open/close, dragging, rotation and a tap immediately after rotation. Record at least 40 measured interactions per case across four batches, excluding warm-ups.
3. Correlate each input with a known visual change. Report median, p95, worst case, longest frame gap, dropped or repeated frames, decoder resets, bytes and CPU. Keep host and phone clock domains separate. A browser draw timestamp is not physical display time.
4. Proposed initial LAN goals on quiet hardware are a median under 80 ms and p95 under 150 ms from viewer input to a confirmed visible response, with p95 frame gaps under 33 ms during continuous movement. Record rotation separately because the guest animation takes time. These are hypotheses for testing, not achieved results.
5. Keep the stock app and relay working. Require the same visual and interaction checks on desktop and Mobile before retiring PearCode. Keep the [controls change](https://github.com/StackFlip/xsim/pull/38) separate from the Android connectivity fix.
