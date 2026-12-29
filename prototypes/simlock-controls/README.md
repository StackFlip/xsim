# xsim Device tab trial

This is a local prototype based on xsim 1a96629. It changes the xsim gateway. T3 stays stock. The local T3 host uses the loopback trial on port 4711. The prior gateway is on 4710.

## Try it

Open the iPhone 17e from the Device tab. Tap the small four-square icon beside the status indicators or drag it to an edge. Its resting place follows the raw phone as it rotates. The expanded menu remains upright. All viewers of this lease share its menu, including text entered into it. Avoid entering secrets. Ending the lease resets the position.

Tap **Tools** for Open URL, Launch app by bundle ID, Screenshot, Light mode, Dark mode, Text size, Shake, Location and More. Enter a URL, including the scheme, with the touch keyboard. Location accepts latitude and longitude separated by a comma. Screenshots go to `~/Pictures/xsim` on the gateway machine and omit the controls. An agent also sees clean captures.

**More** has push alerts, permissions, Face ID and Touch ID simulation, writing the simulator clipboard, contrast, relaunch, clear location and closing the foreground app. Support depends on the simulator runtime and the foreground app. The prototype has no T3 event log, accessibility inspector, VoiceOver, Liquid Glass or color filter controls.

## Switch gateways

Release xsim sessions before switching. In this local Simlock integration, **Return device to the pool** releases the lease and preserves the phone. Closing a tab alone can leave a reservation active. Other providers may handle release differently.

Run `./gateway on` here for the trial and `./gateway off` for the previous gateway. These are transient user services. The selected URL persists across restarts. Run the command again after a reboot. No additional T3 host or credentials are needed.

## How this build works

- The gateway filters its catalog by simulator ID before grouping by model. T3 displays held leases separately. The T3 host caches nonempty catalogs for up to 60 seconds. An old row can remain during that window, but allocation still checks availability. A second agent needs another free simulator and a free host slot. The two-lease limit applies across the host.
- In `src/crates/xsim-cli/src/gateway/native.rs`, the gateway uses the xsim display ring for the selected phone and xsim-serve’s validated frame reader. Only the reader’s private copy is painted. The existing H.264 encoder encodes this copy once, at native resolution. Each viewer gets its own encoder. The helper in `fast_paint.py` renders a small patch or menu on state changes. It has no access to video through the rendering protocol. The gateway sends clean app captures through the usual route.
- When there is no usable display ring or the native encoder fails at startup, `fallback.py` can still use the original double encode. Like the earlier prototype it caps the short edge at 828 pixels. The renderer uses the existing local Python environment, PyAV 19.1.0, Pillow 13.0.0 and Lato and DejaVu fonts.
- `controls.rs` keeps gestures with their original target. `toolbox.rs` maps tool choices to the existing xsim operations. Device settings and actions apply to the leased simulator.
- Rebuild with `./build`. Run `./verify` for Rust tests and two mock viewers over each video path. The fixtures `unit.avcc` and `mock.ring` contain synthetic pixels. `./measure` isolates the pixel blend and excludes display capture, encoding, network, viewer decoding and UI drawing.
## Earlier prototype observations

The [timing sample](timing.py) sends 1170 × 2532 synthetic scrolling list frames through the earlier double-encode filter in a separate process. It times writing one encoded frame until receipt of its re-encoded picture, one at a time. After ten warm-up frames, 100 samples with the button collapsed gave a median of 28.99 ms and p95 of 44.28 ms. With the menu expanded the median was 33.61 ms and p95 was 49.03 ms. These measurements include pipes and exclude T3, the initial encoder, the phone and any queue under sustained traffic. They do not measure tap-to-display latency.

The earlier dock uses viewer coordinates. T3 rotates a portrait buffer and the filter applies the inverse rotation to the overlay. The button stays near the viewer's top right when the iOS status bar is drawn down the left side. The shared stream received both landscape orientations. The screenshot alone does not establish why Settings stayed in portrait.

## Gateway response measurements

The optimized native trial prepares the main menu, Tools, More and an empty URL keyboard while starting the stream. Each viewer caches at most eight static layers with a combined pixel budget of 40 MiB. Cached layers exclude entered text, notices and permission targets. Typing updates just the input field. The video loop wakes when the menu changes and checks for new app frames more often during active use. The panel background is now opaque. The resting icon and rounded edges retain their transparency.

Run `./v3bench/bench` then `./bench` from here to compare the original and optimized single-encode paths. Both use a private synthetic frame ring (1170 × 2532, 4864-byte stride), the real gesture handler, Rust compositor and H.264 encoder. The benchmark discards four warm-up events per action and takes 40 samples with one event at a time. App frame timing runs from publication to encoded output. Overlay timing runs from simulated input to encoded output. Neither includes T3, transport, decoding or display. The layout check is `.venv/bin/python check-art.py`.

| Median time in ms | Earlier | Optimized | Optimized p95 |
| --- | ---: | ---: | ---: |
| App frame | 14.33 | 11.27 | 13.74 |
| Open menu | 39.07 | 10.76 | 11.89 |
| Open Tools | 97.05 | 11.18 | 13.16 |
| Type in URL field | 172.58 | 21.71 | 28.90 |

The two runs were sequential on a busy host. Read small differences cautiously. These measurements apply to the native video path. The fallback remains unchanged.
