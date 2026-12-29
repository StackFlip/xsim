# xsim video path comparison

Use the same 1170 × 2532 display ring and alternate between the same two synthetic list positions after every pointer release. The app is a fixture so there is no iOS rendering time. The input takes a local WebSocket to a test driver. Only the icon case runs the menu's gesture handler, and all test taps are outside the menu. The player uses T3's stream and canvas code from 54edf6af83e in headless Chromium. All four modes use loopback HTTP and Chromium WebCodecs.

| Mode | Path |
|---|---|
| direct | xsim-serve H.264 at 60 fps, XSF0 through a byte pipe, receiver-side framing for T3 |
| relay | Same server, gateway feed and AVCC packaging in Rust, T3 |
| hidden | Native compositor with the cached icon paint call skipped, T3 |
| icon | Native compositor with the resting icon and gesture routing, T3 |

The direct mode is a transport baseline using the same player. It does not run xsim's desktop viewport. The native modes use the actual prototype's frame reader, cache and encoder. All use the same 4864-byte row stride. No T3 configuration or simulator state is changed by the fixture. This does not exercise the remote network, a physical screen or the full T3 application shell.

The CSV uses milliseconds. Each batch drops four warm-up taps. The order changes in each block. Each mode appears once in every position. The browser columns run from pointer release to the canvas draw callback and the first screencast timestamp whose pixels match the expected list position. For relay batches `direct` and `relay` record elapsed time from the fixture publication to the complete incoming XSF0 frame and to the completion of packet conversion, for the very same frame. `native` measures publication to the completion of native encoding and packaging. Batch CPU includes startup. The p95 uses nearest rank.

Run from the native-controls directory after the parent display test dependencies are ready. The build command uses the existing prototype's compiled Rust dependencies and adds measurement points to a separate probe. The quiet runner resumes from completed batches in quiet.csv. Move that file and load.jsonl aside for a new run. Run the build step separately if the probe needs rebuilding.

```sh
python3 display-test/compare/build.py
.venv/bin/python display-test/compare/test_quiet.py
.venv/bin/python display-test/compare/quiet.py
.venv/bin/python display-test/compare/analyze.py display-test/compare/quiet.csv
```

Before each batch, the quiet runner requires three consecutive one-second checks with no detected builds, up to 25% CPU use, up to 5% I/O wait and up to 5% CPU pressure. The time limit for admitting batches is 600 seconds by default. Set WAIT in seconds for a different limit. While a batch runs, the guard checks for new builds and includes the resources used by the test itself. It discards a batch if it detects a build, a CPU spike above 50%, I/O wait above 8%, CPU pressure above 10% or average CPU use above 40%. Accepted batches have load readings in load.jsonl. The runner exits when its time limit expires without starting another batch. Keep partial runs separate from finished results. Check for 40 measured taps per mode. The stress diagnostic is excluded.

For a live timing cross-check, the observe mode records frame sequence numbers and timestamps only. Its output sinks discard all video. It never controls the simulator. The observer samples the published sequence at roughly 0.4 ms intervals and matches corresponding frames by sequence, dropping the first two seconds. Use the bound device session for interactions. The numbers represent publication to encoded video availability. They exclude input and playback. A match is only possible on frames selected by both encoders. The order and the absolute times can change when encoders run concurrently.

## Stress diagnostic, 27 December 2026

The synthetic fixture was run with `stress.py` instead of the quiet runner. No simulator was used. The host was busy with other builds. Sampled aggregate CPU usage rounded to 100% in each batch. See [raw rows](stress.csv) and [summary](stress.summary.json).

| Playback path | Median ms | p95 ms | Four batch medians in order, ms |
|---|---:|---:|---|
| Direct xsim with receiver adapter | 127 | 233 | 85, 150, 167, 127 |
| Standard Simlock relay | 111 | 234 | 96, 114, 145, 150 |
| Native trial, controls visible | 162 | 339 | 140, 103, 153, 195 |
| Native trial, icon hidden | 157 | 453 | 123, 134, 195, 219 |

Each row covers 40 measured taps and excludes 16 warm-ups. The stress run cannot establish how much the controls add on an idle host. The ranking changed across batches. The native video timing from fixture publication to encoded and packaged output was 15.49 ms median with controls. The standard relay took 15.89 ms for that interval, including a median 0.008 ms for packet conversion. Only those two conversion timestamps share the same frame. For the trials with the icon, subtracting each sample's native interval from its total gave a median 134.4 ms outside this stage. This remainder includes input delivery, process scheduling, transport, decoding and the capture path. Do not attribute it to a single component.
