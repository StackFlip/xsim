# xsim configuration

Set host variables before starting a device. The session launcher reads them
when it builds the container command and starts host daemons. Reusing a
running daemon keeps its startup settings. For the setup sequence, see the
[quick start](../README.md#quick-start).

## Paths and runtime selection

The [path resolver](../crates/xsim-core/src/env.rs) and
[configuration loader](../crates/xsim-core/src/config.rs) require nonempty
absolute directory overrides. The defaults below use shell notation.

| Variable | Default | Contents |
| --- | --- | --- |
| `XSIM_APPLE_STORE` | `${XDG_DATA_HOME:-$HOME/.local/share}/xsim/apple` | User-supplied Apple artifacts. Mount original DMGs read-only. |
| `XSIM_RUNTIMES_DIR` | `${XDG_DATA_HOME:-$HOME/.local/share}/xsim/runtimes` | Prepared runtimes and manifests |
| `XSIM_STATE_DIR` | `${XDG_STATE_HOME:-$HOME/.local/state}/xsim` | Devices, sessions, fleet registry, caches and leases |
| `XSIM_CONFIG_DIR` | `${XDG_CONFIG_HOME:-$HOME/.config}/xsim` | Host preferences in `config.toml` |

- `simctl --set FOLDER` uses another folder than `XSIM_STATE_DIR` for one call,
  so its simulators are kept apart. The folder must exist. `testing` and `previews`, which Xcode's
  tools use, are folders below `sets` in the usual one. Each set has its own
  limits for running simulators. `--profiles` is not supported.
- Select `podman` or `docker` with `xsim --engine NAME`. The flag takes
  precedence over `XSIM_ENGINE`, then the persisted preference, then Podman.
  `XSIM_OCI_IMAGE` replaces the image for a session, and for `simctl runtime add`
  and `xsim setup --refresh-runtimes`.
  See the [image pin](../pins/oci.toml) for the build reference.
- `XSIM_CONTAINER_NETWORK` defaults to `isolated` on both Podman and Docker
  (`default` is an alias). In isolated mode, apps have outbound network and
  DNS access, but cannot reach services on the host's loopback (`127.0.0.1`,
  `::1`) or host abstract Unix sockets, and nothing outside the simulator can
  connect to a port an app listens on (including services announced with
  Bonjour).
  - To expose specific host loopback TCP ports to an isolated simulator
    (for example, Metro on `8081` for Expo/React Native), set
    `XSIM_ALLOW_HOST_PORTS` to a comma- or space-separated list of port
    numbers (`1..=65535`, up to 64 ports), e.g. `XSIM_ALLOW_HOST_PORTS=8081`.
    Only the listed ports are bridged into the simulator's `127.0.0.1` and
    `::1`; all other host loopback ports remain unreachable. On Podman, apps
    can also use the computer's own network address with a listed port, as
    `expo start` does. The list is read when a simulator boots. `xdev` adds the
    Metro port by itself.
  - To opt into host loopback access for all ports, set
    `XSIM_CONTAINER_NETWORK=host` (or `pasta` on Podman, which forwards host
    TCP loopback via `pasta` and falls back to isolated networking with a
    warning if `pasta` is unavailable; Docker rejects `pasta` and uses
    `--network=host` for `host`). Both engines also accept `host-raw` for
    `--network=host`; with `host-raw` on Podman, the Home screen can take
    much longer to appear.
  - On Podman, an isolated simulator has IPv6 only when the computer has both an
    IPv6 route to other networks and an IPv6 address for it at boot. A
    link-local address isn't enough. `::1` always works.
  - When Podman's `pasta` refuses to start because the computer has no network,
    the simulator starts with `slirp4netns` instead, and apps are online as soon
    as the network returns. Without `slirp4netns` it starts with a loopback
    address only.
  - With `pasta` older than `2025_01_21`, such as the version in Ubuntu 24.04,
    an app that connects to a closed port waits for its own timeout instead of
    getting "connection refused". This is a [fixed bug in
    `pasta`](https://passt.top/passt/commit/?id=db2c91ae86c7); install a newer
    `passt` package to get the error at once.
- `XSIM_GPUD_BIN` and `XSIM_SERVE_BIN` override executable paths. The
  [launcher](../crates/xsim-simctl/src/session.rs) looks for `xsim-gpud` and
  `xsim-serve` beside the current executable, then on `PATH`.
  `XSIM_POWER_BRIDGE_BIN` overrides the manifest entry and the prepared
  runtime's `bridges/iokit-power-bridge` fallback.

When copying a prepared runtime, preserve its file modes. Before starting
the guest, xsim checks that `catalog/server.v2.tsv` and
`catalog/entitlements.bin` are read-only regular files. A read-only bind
mount alone does not satisfy Darling’s catalog checks. If either file is
missing or writable, prepare the runtime again from verified inputs.

## CI profiles and memory

`XSIM_CI_PROFILE` accepts `default` (also used when unset), `lavapipe-1x`
and `lavapipe-2x`. Both software profiles force Lavapipe. The
[resource policy](../crates/xsim-runtime/src/manifest.rs) keeps tighter
adaptive limits. Explicit CPU and memory overrides apply last.

| Profile | Display scale | Memory limit | Reservation | Maximum vCPUs |
| --- | --- | ---: | ---: | ---: |
| `lavapipe-1x` | 1 | 6 GiB | 2 GiB | 8 |
| `lavapipe-2x` | 2 | 6 GiB | 2560 MiB (2.5 GiB) | 8 |

With `lavapipe-2x`, use a device whose own scale is 2, such as the iPhone 11
or the iPhone SE (3rd generation). iOS does not know the screen of the other
iPhones at scale 1 or 2 and shows a red bar in place of the status bar.

A cold start that opens Home, Settings and a web page needs more than 4 GiB.
Measured with `lavapipe-2x`:

| Memory limit | Time to Home | Peak | Time all programs waited for memory |
| ---: | ---: | ---: | ---: |
| 4 GiB | 60 s | 4 GiB (at the limit) | 2.39 s |
| 5 GiB | 49 s | 5 GiB (at the limit) | 0.35 s |
| 6 GiB | 45 s | 4.3 GiB | none |

At 4 GiB, Linux stopped three programs in another run of the same steps.
A warm start needs about 1.5 GiB. To run many warm devices on one computer,
set `XSIM_CONTAINER_MEMORY_MB=4096`: admission counts the whole limit of each
device that uses a CI profile.

Without an explicit memory override, the full limit requires host
`MemTotal >= 11 GiB`. Hosts with 7 to 11 GiB keep 4 GiB, and smaller hosts
get `max(2 GiB, RAM/2)`.

When Linux stops programs of a simulator for lack of memory, the next `xsim`
command for that device prints a warning, `logs/memory.log` in the device's
session directory gets an `XSIM_MEMORY_KILL` line, and
`xsim compat audit --strict` fails.

For `default`, hosts with at least 15, 11 or 7 GiB of usable RAM get a cap and
reservation of 8/6, 6/4 or 4/3 GiB respectively. Runtimes without a dyld shared
cache use 8/6 GiB starting at 11 GiB of Linux `MemTotal`. On these hosts
the cache-free default permits up to 8 GiB of additional swap if available
during cold app launches. Explicit memory limits and CI presets keep swap
disabled. Hosts below 7 GiB get half
of RAM with a 2 GiB floor and a 75% reservation with a 1536 MiB floor.
Unknown RAM uses 4/3 GiB. The default CPU budget is 4 vCPUs for up to
4 available CPUs or an unknown count, one fewer than available for 5-7,
and two fewer for 8 or more, capped at 12.

The container supervisor requests that Linux disable transparent huge pages
for itself and its descendants to limit memory use by sparse guest mappings.
This leaves the host policy unchanged. See `guest_thp` in `boot-phases.json`
for the result.

| Variable | Syntax and behavior |
| --- | --- |
| `XSIM_CONTAINER_MEMORY_BYTES`, `XSIM_CONTAINER_MEMORY_MB`, `XSIM_CONTAINER_MEMORY` | First set wins. Unsigned integers in bytes, MiB and bytes respectively. Minimum 256 MiB. Sets the reservation to about 75% of the limit. |
| `XSIM_CONTAINER_CPUS` | Decimal vCPUs from `0.100` to `256.000`, up to three decimal places |
| `XSIM_MAX_BOOTED_DEVICES`, `XSIM_MAX_GPU_SESSIONS` | Positive device and hardware GPU session counts, both default to 8 |
| `XSIM_MAX_HOST_MEMORY_BYTES`, `XSIM_MIN_FREE_HOST_MEMORY_BYTES` | Positive byte counts. Fleet budget defaults to 24 GiB with 2 GiB kept free. Lavapipe also limits the budget to known RAM minus that headroom. |
| `XSIM_SIMCTL_LEASE_TTL_MS` | Positive milliseconds, default 86400000 (24 hours) |

[Fleet admission](../crates/xsim-runtime/src/supervisor.rs) accounts for the
full Lavapipe container cap and adds an estimated 768 MiB for each dedicated
host GPU daemon. Container cgroup counters exclude host processes. Count a
shared daemon only once when totaling process RSS across devices.

## Rendering, sharing and KSM

- `XSIM_GPU_BACKEND` takes `auto` (default), `hardware` or `lavapipe`.
  `XSIM_GPU_DEVICE_UUID` selects a hardware Vulkan device by 32 hex digits,
  with optional hyphens. Lavapipe ignores this setting.
- `XSIM_DISPLAY_SCALE` accepts `1`, `2` or `3`. It overrides the CI scale.
  With neither override, the device profile supplies the native scale.
  Width and height scale proportionally.
- `XSIM_REFRESH_CENTIHZ` sets display refresh in hundredths of a hertz,
  from 3000 to 12000. Invalid or absent values use 6000 (60 Hz) for every
  device, as Apple's simulator does, also for an iPhone with ProMotion.
  Set 12000 when you boot the device for 120 Hz. A running device keeps
  its rate until you shut it down.
  `CADisplayLink` then calls an app 120 times per second, but
  `UIScreen.maximumFramesPerSecond` still says 60.
- Hardware sessions using the standard `xsim-gpud` share a daemon by
  default. Explicit Lavapipe starts a dedicated daemon per device.
  When `auto` selects Lavapipe, the shared daemon exits after the last
  device disconnects unless sharing or an idle timeout is explicitly set.
  Set `XSIM_GPUD_SHARED=1` to share or `0` to force a dedicated daemon.
  The launcher also accepts `true/false`, `yes/no` and `on/off`, ignoring
  case. Both Lavapipe modes reuse `fleet/gpud-cache/lavapipe` under the
  state directory. `XSIM_TEST_ISOLATION=1` disables both kinds of sharing.
- For a shared session, `<session_dir>/fleet-gpud.json` identifies the PID,
  scope and registry key. Its log is `fleet/gpud/<registry_key>.log` under
  the state directory. Shutdown removes the binding. A dedicated session
  records `gpud_pid` in `session.json` and writes `host-logs/gpud.log`
  under the device directory.

Kernel same-page merging (KSM) is opt-in on both sides. `XSIM_GPUD_KSM=1`
requests merging in the host `xsim-gpud` process (`true`, `yes` and `on`
also work). Only `XSIM_GUEST_KSM=1` requests `PR_SET_MEMORY_MERGE` in the
[guest supervisor](../runtime/in_container_boot_readiness.py) before it
starts children. The value `true` leaves guest merging off. Check
`guest_ksm` in `boot-phases.json` for the kernel result and inheritance.

Wave 10 Experiment 4 reported 100% inheritance (57/57, 56/56 and 57/57)
with no observed regressions. At 100 pages per 200 ms, the host's stock
`ksmd` did not finish a scan during the 30 s CI dwell. Inheritance alone
does not establish memory savings. Guest KSM remains experimental.

## Boot and readiness

Use `xsim simctl boot "$udid"` to reach the first frame with Indigo input
connected. Use `xsim simctl bootstatus "$udid"` before work that requires
SpringBoard Home. [Bootstatus](../crates/xsim-simctl/src/execute.rs) checks
display and input readiness and waits for the session's `home-ready` marker.
It then waits until the services that start late are registered, such as
contacts, location and the pasteboard. This takes about 2 s. After 15 s it
warns on stderr and returns.

On a fresh device, SpringBoard may reach Home without persisting its
migration preferences. After the cold boot diagnostic deadline, a full boot
can also confirm Home from the saved icon layout, a rendered wallpaper and
the visible Home page control in the unlocked device's live SpringBoard
accessibility tree. In that case, `bootstatus` warns on stderr and records
`live_home_ms` in the boot phases. This confirms Home only. Automatic
template capture still requires the migration plist.

| Variable | Default and accepted values |
| --- | --- |
| `XSIM_BOOT_PROFILE` | `full` unless set to `fast`, which stages a reduced job set. `simctl spawn --standalone` uses `programs` itself: the basic services of iOS without a screen. |
| `XSIM_BOOT_TIMEOUT_SECS` | Positive integer seconds for the initial boot wait, default 180 |
| `XSIM_BOOTSTATUS_TIMEOUT_SECS` | Positive integer seconds for the status checks. Falls back to `XSIM_BOOT_TIMEOUT_SECS`, then 120 (`DEFAULT_BOOTSTATUS_TIMEOUT_SECS`). Invalid nonempty values produce a warning. |
| `XSIM_PREWARM_SETTLE_SECS` | Positive integer seconds to wait for Home. Fresh devices get 180 (`PREWARM_FRESH_SECS`), migrated devices 60 (`PREWARM_MIGRATED_SECS`). Prewarm then allows up to 12 s (`PREWARM_DEFERRED_MAX`) for deferred jobs. |
| `XSIM_DEFERRED_TIMEOUT_SECS` | Guest bootstrap timeout in seconds, default 120. Accepts positive fractional or whole seconds up to 2147483. A timeout records exit code 124. |
| `XSIM_DISABLE_AUTO_TEMPLATE` | Set to `1` to skip automatic golden template capture, also the start of one device after `runtime add` or a refresh. |
| `XSIM_DISABLE_GOLDEN_TEMPLATE` | Set to `1` to skip automatic seeding and capture. Both template switches also accept `true`, `yes` or `on` and default to off. |
| `XSIM_HOST_TZ` | IANA name such as `Europe/Paris`. A device preset can supply the zone if unset. Otherwise detection tries `TZ`, `/etc/localtime` and `/etc/timezone`, then UTC. |

After `simctl runtime add` and `setup --refresh-runtimes`, `xsim` starts one device
of the runtime's default model if no template matches. It keeps the data as the
template and deletes the device. This takes about a minute. New devices of every
iPhone model are then ready after 14 to 22 seconds instead of about 50. A failure is
reported and does not affect the runtime. A template of the same model comes first.

Without that start, the first clean shutdown of a settled device without user apps
makes the template. `xsim simctl prewarm "$udid"` followed by
`xsim simctl shutdown "$udid"` does it on purpose. Check `xsim simctl template list`
for a matching runtime and engine. To give one model its own template, run
`xsim simctl template capture "$udid"`.

`create` clones a matching template with copy-on-write where supported. An
empty device created before capture checks again at first boot. Setting a
locale or installing an app before that boot preserves the customized data
and skips the retry. Use `create --no-template` for a clean migration.

Cold `lavapipe-1x` boots take about 90-120 s to reach Home. Set
`XSIM_BOOTSTATUS_TIMEOUT_SECS=240` for cold CI runs, or prewarm a device
and clone it for each job. Warm boots reached Home in 24-56 s.

With `bootstatus <device> -b`, the status clock starts before launch. The initial
boot keeps its standalone budget (180 s by default) unless a valid explicit
`XSIM_BOOTSTATUS_TIMEOUT_SECS` overrides it. The Lavapipe benchmark sets
the status budget to 240 s if unset or invalid and allows the subprocess
another 60 s for diagnostics and exit. When `bootstatus -b` launches a new
session and readiness fails, xsim shuts that session down. Monitoring an
existing device leaves it running.

The first rootless Podman launch can spend more than a minute remapping
image ownership for `--userns=keep-id`. Podman gets at least 180 s for launch.
GPU daemon startup gets 45 s by default. Both limits increase with
`XSIM_BOOT_TIMEOUT_SECS`, falling back to `XSIM_BOOTSTATUS_TIMEOUT_SECS`
when unset. GPU daemon startup is capped at 300 s. Docker keeps its 60 s
launch limit.

During readiness a separate process
watches the caller's pipe and checks the saved display server PID and start
time before cleaning up an interrupted launch.

In benchmark JSON, `boot_cli_ms` measures the boot command. Both
`bootstatus_ms` and `home_settle_s` start at boot return. The latter includes
the former and the subsequent Home accessibility check. Do not add them
together. Guest `first_frame_ms`, `home_ready_ms` and `deferred_done_ms`
are offsets from guest boot start. `deferred_rc` records the bootstrap exit
code when available. On unmigrated full boots, the
[staging code](../runtime/in_container_boot.py) registers `locationd` on
demand in the initial configuration with `RunAtLoad=false`. With no
deferred list, the guest skips the extra bootstrap and its timing fields.

## Coding agents (MCP)

`xsim mcp setup` registers `xsim mcp` with Claude Code, Codex and Antigravity,
through the command that each of them has for this. It first shows what it will
run and what an agent can then do, and asks. `--dry-run` only shows it, `--yes`
does not ask, and a name such as `codex` limits it to one agent.

An entry named `xsim` with other settings, or one that is switched off, is
reported and never changed. T3 Code lets only its own agents change its servers,
so the command prints what to ask one.

One agent at a time controls a simulator. The first `xsim mcp` tool that changes
one takes control of it for that agent, and a tool of another agent is then
refused with the name of the first. Control ends 5 minutes after the last change,
when the agent's program ends, or when the agent releases the simulator. The tool
`sim_control` shows who controls what, releases a simulator, and takes one over.
Looking at a simulator is always possible, also with a screenshot. Leases of
`xsim gateway` follow the same rule. Your own `simctl` commands, clicks and typing
are never refused.

## Video, audio and remote access

A managed session uses `serve.sock`. Use absolute socket paths.
Standalone `xsim serve` and
`xsim-serve` take `--display-socket PATH` and `--input-socket PATH`.
Use `--serve-socket PATH` for HTTP over Unix sockets or
`--http-listen ADDR:PORT` for TCP. See the
[argument parser](../crates/xsim-serve/src/config.rs) and
[environment lookup](../crates/xsim-serve/src/auth.rs).

### H.264 selection and pacing

The first applicable selection wins.

1. `--codec NAME` or `--codec=NAME` wins even when the value is `auto`.
2. A nonempty `XSIM_H264_CODEC` selects the encoder. Invalid values fail startup.
3. Legacy `XSIM_SERVE_CODEC` silently ignores an invalid value.
4. `auto` tries NVENC, VA-API and OpenH264 in that order.

Names are case-insensitive. Explicit `nvenc`, `vaapi` (also `va-api`) or
`openh264` restricts the in-process encoder to that backend.
`XSIM_SERVE_H264_FPS` defaults to 60 FPS, independently of display refresh.
Unsigned integer values clamp to 1-240. Invalid values retain the default.
`XSIM_H264_FPS` has no effect. A request's `fps` must be an integer from
1 to 240 or the server rejects it.

- `GET /stream.xsf0?codec=h264&fps=60` requests AVCC H.264. XSF0 defaults
  to MJPEG. `GET /stream.mjpeg` also serves MJPEG.
- Upgrade `GET /ws` for binary input. Add `?video=h264&fps=60` or
  `?video=mjpeg` for video. `display_id` is an unsigned index, default 0.
  WebSocket touches use raw framebuffer coordinates. JSON `POST /input`
  uses the oriented screenshot.
- [HTTP limits](../crates/xsim-serve/src/http.rs) are 64 sessions
  (`MAX_HTTP_SESSIONS`) and 8 concurrent video streams (`MAX_VIDEO_SESSIONS`).
  `GET /health` exposes `active_video_streams`. After a successful H.264
  encode it also reports `last_h264_backend`, which persists after the
  stream closes. This is the most recent encoder across HTTP and WebSocket.

### Access and audio

Authentication defaults to disabled. Configure credentials before exposing
a listener. Clients can supply `Authorization: Bearer TOKEN`,
`X-Xsim-Token` or `?token=`. Prefer headers to keep tokens out of URLs.
`GET /health`, `GET /`, `GET /hub` and `POST /oauth/token` remain public.

| Setting | Behavior |
| --- | --- |
| `--watch-only` | Require a bearer token or OAuth signing secret. The hub displays a read-only MJPEG viewer. Both HTTP listeners deny mutations, including MCP, clipboard writes and shutdown. Video WebSockets require read scope and close on input. |
| `XSIM_SERVE_AUTH_TOKEN` | Static bearer token. Additional `--auth-token TOKEN` flags accumulate. |
| `XSIM_SERVE_OAUTH_SECRET` | HS256 signing secret (`--oauth-secret`). Register client credentials with `--oauth-client ID:SECRET`. Issued tokens default to 3600 s. |
| `XSIM_SERVE_OAUTH_ISSUER`, `XSIM_SERVE_OAUTH_AUDIENCE` | Optional issuer and audience checks (`--oauth-issuer` and `--oauth-audience`). |
| `XSIM_SERVE_DISABLE_MCP` | HTTP MCP is enabled by default. Set to `1`, `true` or `yes` (lowercase), or pass `--disable-mcp`, to disable it. |
| `XSIM_SERVE_MIC_SOURCE` | Live microphone capture defaults to off. Select `pipewire` or `pulse` explicitly. Hardware capture still needs live qualification. |
| `XSIM_DYLD_PREFETCH` | Background prefetch requires a dyld cache directory and at least 4 GiB of available memory. After a five-minute cooldown, Linux boots sample each file with nonblocking reads and refresh files with a majority of misses. Unsupported filesystems keep the previous completion marker. Disable with `0`, `false`, `off` or `no`. Standalone servers accept `--prefetch-dyld-dir PATH`. |

With `--audio-socket PATH`, `--audio-backend` selects playback
(`auto` by default, or `pipewire`, `pulse`, `null`). The launcher sets the
guest bridge's `XSIM_AUDIO_HOST_BRIDGE=1` and `XSIM_AUDIO_SOCKET` in every
process when the bridge is available. Read 48 kHz stereo float32 little-endian PCM at
`/audio.pcm` or Opus at `/audio.opus`. Microphone injection uses
`POST /audio/mic/pcm`, `/audio/mic/tone` and `/audio/mic/clear`.

### Simulators in T3 Code

`xsim gateway` lends this computer's simulators to
[T3 Code](https://github.com/pingdotgg/t3code) through its Simlock pool
protocol. The Device panel shows live video and takes touches, and coding agents
use the same simulator through `agent-device`.

1. Create at least one simulator. The pool lists simulators by name, and one that
   is shut down boots when it is opened.
2. Run `xsim gateway`. It listens on `127.0.0.1:4710` until it is stopped.
3. Print the token of this computer with `xsim gateway --show-token`. It is kept
   in `gateway-token` in the state directory, readable by its owner only.
4. In T3 Code, turn on **Settings > Labs > Simlock device hosts** and
   **Settings > Devices > Use devices**. Choose **Add source > Simlock pool**, and
   enter `http://127.0.0.1:4710` and the token.

One client at a time holds the lease of a simulator, and other clients of the
gateway are told that it is in use. A lease ends when its client releases it or
stops renewing it. The simulator keeps running and keeps its data.

| Option | Behavior |
| --- | --- |
| `--listen ADDRESS:PORT` | Listen elsewhere. The gateway speaks plain HTTP, so keep it on the loopback address and put an HTTPS proxy or an SSH tunnel in front of it for other computers. |
| `--allow-host NAME` | Accept another host name, such as the name of that proxy. Requests for unknown host names and requests from other web pages are refused. Can be repeated. |
| `--show-token` | Print the token and exit. |
| `--controls` | Add floating controls to this gateway's shared-memory H.264 streams. Requires a local sans-serif font such as DejaVu Sans. |

Run `xsim gateway --controls` to use the floating controls. Tap the four squares
near the status bar to open the menu. Drag the button to dock it on an edge.
Tap **Tools** for appearance, text size, URLs, app launch, screenshots, shake
and location. **More** includes permissions, biometrics, notifications, clipboard,
contrast and app controls. Actions depend on support in the simulator runtime.
Use the on-screen keyboard to enter values. Tap **×** to cancel.

Viewers of one lease share the menu and can see text as you type. Avoid entering
secrets. The gateway draws on a private copy of each frame. Agent screenshots
and the PNG saved by **Screenshot** in `~/Pictures/xsim` on the host omit the
controls. If the gateway cannot start the overlay, it relays the ordinary stream
and passes touches through. With controls enabled, the pool advertises only free
simulators. A second simulator of the same model stays available for another lease.

Agents can open apps and URLs, read the screen (`snapshot`, `screenshot`, `get`,
`is`, `find`, `wait`), and touch it (`press`, `longpress`, `fill`, `type`,
`swipe`, `scroll`, `back`, and `gesture` with one or two fingers). `diff snapshot`
shows what changed since the last snapshot, and `--settle` and `--verify` report
the effect of a touch. Agents can answer alerts and permission requests
(`alert`), and use `home`, `app-switcher`, `lock-screen`, `orientation`,
`clipboard`, `keyboard` and `shake`.

They can also install and replace apps from a folder or `.ipa` file on the
client, or from a web address (`install`, `reinstall`, `install-from-source`),
send push notifications (`push` with the JSON text itself, not a file name),
list the simulators (`devices`) and copy the messages of the opened app to a file
on the computer that runs the gateway (`logs`). `settings` changes the
appearance, text size, locale, location, Face ID and Touch ID answers, the
keychain, app permissions, and clears the data of one app.

Everything else returns `UNSUPPORTED_OPERATION`: `settings wifi`, `airplane`,
`timezone` and `locale reset`, permission for notifications and for selected
photos only, gestures with more than two fingers, and headers for a download.

The lease does not lock out `xsim simctl`, `xsim viewer` or the MCP
tools, which can use the same simulator at the same time.

## Diagnostics and tooling

| Variable | Scope and default |
| --- | --- |
| `XSIM_DEBUG_LOGS`, `XSIM_CAPTURE_UI_DAEMON_LOGS` | Set to `1` for verbose boot logs or targeted UI daemon logs. Debug mode also captures UI logs. Both default to off. |
| `XSIM_FRAME_TRACE`, `XSIM_IOSURFACE_DIAG` | Set to `1` for frame attribution or IOSurface diagnostics. Both default to off. Frame tracing also sets the guest's `XSIM_DSERVER_CALL_STATS` log path. |
| `XSIM_METAL_QUIET` | `1` requests quiet mode when starting `xsim-gpud` directly. |
| `XSIM_DISABLE_SHM_RING` | Guest boot script only. `1` disables the default shared memory ring. |
| `XSIM_WEBINSPECTOR_ADDR` | Optional TCP address in the session's spawn environment when no WebInspector Unix socket exists. |
| `XSIM_BOOTSTRAP_LAUNCH_TIMEOUT_SECS`, `XSIM_APPCTL_INSTALL_TIMEOUT_SECS` | Guest child settings, 10-900 whole seconds. The first, also the limit of the boot step that registers the host services, defaults to 120, and the installer wait to 300. `simctl install` sets these to 600 and 300 respectively. |
| `XSIM_XCTEST_HOSTED_TIMEOUT_SECS`, `XSIM_XCTEST_TIMEOUT_SECS` | [Hosted tests](../runtime/xctest_runner.py) use the first valid positive integer seconds in this order. Without either, `--replace-dead` uses 120 s and ordinary runs have no overall command deadline. |
| `XSIM_IOS_SDK`, `XSIM_SWIFTC` | Paths to `iPhoneSimulator.sdk` and `swiftc` for preparation and corpus builds. Explicit tool arguments win. Fallbacks include the Swift SDK bundle and `PATH` respectively. |
| `XSIM_IOS_SDK_ROOT` | XCTest developer tools search root before the Apple Artifact Store and Swift SDK bundle. Explicit SDK root overrides discovery. `simctl runtime match list` also looks here for the iOS SDK that it names. |
| `XSIM_APFS_FUSE`, `XSIM_LZFSE_LIB` | Optional executable and decompression library paths for the iOS 27 scan and download tools. Explicit `--apfs-fuse` and `--lzfse-lib` take precedence. |
| `XSIM_COORDINATOR_MULTI_OS_APPROVED` | Unset by default. The download tool requires both `1` and `--coordinator-approved-multi-os` for non-iOS assets. |
| `XSIM_DYNARMIC_SRC_DIR` | ARM64 JIT source dependency path when no CMake cache path is supplied. |
| `XSIM_QEMU_AARCH64`, `XSIM_MLDR_ARM64_JIT`, `XSIM_MLDR_ARM64_JIT_TESTS` | Optional executable paths for [cross-architecture checks](../runtime/test_cross_arch.py). |
| `XSIM_VERIFY_OCI_IMAGE` | Image reference for the optional live image contract test. Leave unset for offline checks. |
