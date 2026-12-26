#!/usr/bin/env python3
"""End-to-end live Stage D verification and Stage B/C non-regression suite."""

from __future__ import annotations

import argparse
import http.client
import json
import math
import os
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import bench_stage_b_fps as bench_b  # noqa: E402
from runtime import run_compat_suite as compat  # noqa: E402
from runtime import run_stage_a_parity as parity  # noqa: E402
from runtime.adhoc_codesign import sign_macho_adhoc  # noqa: E402

DEFAULT_UDID = "BCF50A01-1A7E-4ED8-A990-77EE167AECFB"
DEFAULT_STATE_DIR = Path.home() / ".cache" / "xsim-stage-b-nvme" / "state"
DEFAULT_APPLE_STORE = Path.home() / ".cache" / "xsim-stage-b-nvme" / "apple-system26"

AUDIO_PROBE_C = r"""
typedef int int32_t;
typedef unsigned int uint32_t;
typedef unsigned long uint64_t;

extern double sin(double x);
extern int usleep(unsigned int usec);

struct AudioObjectPropertyAddress { uint32_t mSelector, mScope, mElement; };
struct AudioBuffer { uint32_t mNumberChannels, mDataByteSize; void *mData; };
struct AudioBufferList { uint32_t mNumberBuffers; struct AudioBuffer mBuffers[1]; };

typedef int32_t (*AudioDeviceIOProc)(
    uint32_t inDevice, const void *inNow, const void *inInputData,
    const void *inInputTime, struct AudioBufferList *outOutputData,
    const void *inOutputTime, void *inClientData);
typedef AudioDeviceIOProc AudioDeviceIOProcID;

extern int32_t AudioObjectGetPropertyData(
    uint32_t inObjectID, const struct AudioObjectPropertyAddress *inAddress,
    uint32_t inQualifierDataSize, const void *inQualifierData,
    uint32_t *ioDataSize, void *outData);
extern int32_t AudioDeviceCreateIOProcID(
    uint32_t inDevice, AudioDeviceIOProc inProc, void *inClientData,
    AudioDeviceIOProcID *outIOProcID);
extern int32_t AudioDeviceDestroyIOProcID(uint32_t inDevice, AudioDeviceIOProcID inProcID);
extern int32_t AudioDeviceStart(uint32_t inDevice, AudioDeviceIOProcID inProcID);
extern int32_t AudioDeviceStop(uint32_t inDevice, AudioDeviceIOProcID inProcID);

static uint64_t g_phase = 0;

static int32_t sine_ioproc(uint32_t dev, const void *now, const void *in_d,
                           const void *in_t, struct AudioBufferList *out,
                           const void *out_t, void *ctx) {
    (void)dev; (void)now; (void)in_d; (void)in_t; (void)out_t; (void)ctx;
    if (!out || out->mNumberBuffers == 0 || !out->mBuffers[0].mData) return 0;
    float *samples = (float *)out->mBuffers[0].mData;
    uint32_t frames = out->mBuffers[0].mDataByteSize / 8u;
    for (uint32_t i = 0; i < frames; ++i) {
        double phase = (double)g_phase * 440.0 * 6.283185307179586 / 48000.0;
        float val = (float)(0.25 * sin(phase));
        samples[2 * i] = val;
        samples[2 * i + 1] = val;
        ++g_phase;
    }
    return 0;
}

int main(void) {
    uint32_t dev = 0;
    uint32_t sz = sizeof(dev);
    struct AudioObjectPropertyAddress addr = { 0x644f7574u, 0x676c6f62u, 0u }; /* 'dOut', 'glob' */
    if (AudioObjectGetPropertyData(1u, &addr, 0u, 0, &sz, &dev) != 0 || dev == 0u) return 12;

    AudioDeviceIOProcID proc_id = 0;
    if (AudioDeviceCreateIOProcID(dev, sine_ioproc, 0, &proc_id) != 0 || !proc_id) return 13;
    if (AudioDeviceStart(dev, proc_id) != 0) return 14;
    usleep(850000);
    AudioDeviceStop(dev, proc_id);
    AudioDeviceDestroyIOProcID(dev, proc_id);
    return 0;
}
"""


class UnixHTTPConnection(http.client.HTTPConnection):
    """HTTP/1.1 client over AF_UNIX stream socket."""

    def __init__(self, socket_path: Path, timeout: float = 10.0) -> None:
        super().__init__("localhost", timeout=timeout)
        self._socket_path = str(socket_path)

    def connect(self) -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._socket_path)
        self.sock = sock


def read_thermal_celsius() -> dict[str, float]:
    """Read Linux thermal_zone sensors in degrees Celsius."""
    zones: dict[str, float] = {}
    for path in sorted(Path("/sys/class/thermal").glob("thermal_zone*/temp")):
        try:
            raw = path.read_text(encoding="utf-8").strip()
            zones[path.parent.name] = round(int(raw) / 1000.0, 1)
        except (OSError, ValueError):
            continue
    return zones


def unix_request(
    sock_path: Path,
    method: str,
    path: str,
    body: bytes = b"",
    *,
    timeout: float = 10.0,
) -> tuple[int, bytes]:
    """Send an HTTP/1.1 request over Unix domain socket `sock_path`."""
    conn = UnixHTTPConnection(sock_path, timeout=timeout)
    try:
        headers = {"Host": "localhost", "Connection": "close"}
        if body:
            headers["Content-Length"] = str(len(body))
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        return resp.status, resp.read()
    finally:
        conn.close()


def encode_input_event(tag: int, meta: int, a: int, b: int) -> bytes:
    """Pack a 6-byte InputEvent frame matching crates/xsim-serve/src/lib.rs."""
    return struct.pack(">BBHH", tag, meta & 0xFF, a & 0xFFFF, b & 0xFFFF)


def analyze_pcm_440hz(pcm_bytes: bytes) -> dict[str, float]:
    """Compute stereo RMS and dominant mono frequency via positive zero-crossing rate."""
    n_floats = len(pcm_bytes) // 4
    if n_floats < 2048:
        raise ValueError(f"Insufficient PCM bytes captured: {len(pcm_bytes)}")
    samples = struct.unpack(f"<{n_floats}f", pcm_bytes[: n_floats * 4])
    mono = [0.5 * (samples[i] + samples[i + 1]) for i in range(0, len(samples) - 1, 2)]
    active_idx = next((idx for idx, val in enumerate(mono) if abs(val) > 1e-3), None)
    if active_idx is None:
        raise ValueError("Captured PCM contains only silence")
    active = mono[active_idx:]
    if len(active) < 1024:
        raise ValueError(f"Captured PCM active window too short: {len(active)} frames")
    window = active[: min(len(active), 8192)]
    rms = math.sqrt(sum(x * x for x in window) / len(window))
    crossings = sum(1 for idx in range(1, len(window)) if window[idx - 1] <= 0.0 < window[idx])
    est_hz = crossings * (48000.0 / len(window))
    return {"rms": rms, "estimated_hz": est_hz, "frames": float(len(mono))}


def make_test_png(path: Path, width: int = 128, height: int = 128) -> None:
    """Write a valid RGB PNG gradient test image without third-party imaging deps."""
    raw = bytearray()
    for y in range(height):
        raw.append(0)
        for x in range(width):
            raw.extend(((x * 2) % 256, (y * 2) % 256, 200))

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(bytes(raw))) + chunk(b"IEND", b"")
    path.write_bytes(png)


def compile_guest_audio_probe(out_path: Path) -> None:
    """Compile minimal 440 Hz CoreAudio sine-wave generator linked directly against CoreAudio.framework."""
    clang = shutil.which("clang-21") or "/usr/lib/llvm-21/bin/clang-21"
    lld = shutil.which("ld64.lld-21") or shutil.which("ld64.lld") or "/usr/lib/llvm-21/bin/ld64.lld"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        src = tmp / "audio_probe.c"
        obj = tmp / "audio_probe.o"
        sys_tbd = tmp / "libSystem.tbd"
        ca_tbd = tmp / "CoreAudio.tbd"
        src.write_text(AUDIO_PROBE_C, encoding="utf-8")
        subprocess.run(
            [
                clang,
                "--target=x86_64-apple-ios26.5-simulator",
                "-std=c11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fno-stack-protector",
                "-c",
                str(src),
                "-o",
                str(obj),
            ],
            check=True,
        )
        sys_tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            "targets:         [ x86_64-ios-simulator ]\n"
            "install-name:    '/usr/lib/libSystem.B.dylib'\n"
            "current-version: 1.0.0\n"
            "compatibility-version: 1.0.0\n"
            "exports:\n"
            "  - targets:         [ x86_64-ios-simulator ]\n"
            "    symbols:\n"
            "      - _sin\n"
            "      - _usleep\n"
            "...\n",
            encoding="utf-8",
        )
        ca_tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            "targets:         [ x86_64-ios-simulator ]\n"
            "install-name:    '/System/Library/Frameworks/CoreAudio.framework/CoreAudio'\n"
            "current-version: 1.0.0\n"
            "compatibility-version: 1.0.0\n"
            "exports:\n"
            "  - targets:         [ x86_64-ios-simulator ]\n"
            "    symbols:\n"
            "      - _AudioObjectGetPropertyData\n"
            "      - _AudioDeviceCreateIOProcID\n"
            "      - _AudioDeviceDestroyIOProcID\n"
            "      - _AudioDeviceStart\n"
            "      - _AudioDeviceStop\n"
            "...\n",
            encoding="utf-8",
        )
        subprocess.run(
            [
                lld,
                "-arch",
                "x86_64",
                "-platform_version",
                "ios-simulator",
                "26.5",
                "26.5",
                "-o",
                str(out_path),
                str(obj),
                str(sys_tbd),
                str(ca_tbd),
            ],
            check=True,
        )
    sign_macho_adhoc(out_path, "org.xsim.audio-probe")
    out_path.chmod(0o755)


def run_simctl(
    xsim_bin: Path,
    base_env: dict[str, str],
    simctl_args: list[str],
    *,
    input_bytes: bytes | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    """Invoke `xsim --engine=podman simctl ...` with explicit state/runtime paths via env."""
    cmd = [
        str(xsim_bin),
        "--engine=podman",
        "simctl",
        *simctl_args,
    ]
    res = subprocess.run(
        cmd,
        env=base_env,
        input=input_bytes.decode("utf-8") if input_bytes is not None else None,
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=False,
    )
    if check and res.returncode != 0:
        raise RuntimeError(
            f"simctl {' '.join(simctl_args)} failed ({res.returncode}): stdout={res.stdout!r} stderr={res.stderr!r}"
        )
    return res


def wait_for_home_stabilized(serve_sock: Path, timeout_s: float = 15.0) -> None:
    """Wait until `/health` confirms display frames and Indigo input connectivity."""
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        st, body = unix_request(serve_sock, "GET", "/health")
        if st == 200:
            health = json.loads(body.decode("utf-8"))
            if health.get("input_connected") and health.get("frames_received", 0) >= 2:
                return
        time.sleep(0.25)
    raise TimeoutError("Timed out waiting for live display + input readiness")


def _boot_warm_once(
    *,
    xsim_bin: Path,
    base_env: dict[str, str],
    udid: str,
    shot_path: Path,
    probe_dir: Path,
) -> dict[str, Any]:
    t_boot0 = time.monotonic()
    run_simctl(xsim_bin, base_env, ["boot", udid])
    boot_cmd_s = time.monotonic() - t_boot0

    dev_dir = DEFAULT_STATE_DIR / "devices" / udid
    sess_rec = json.loads((dev_dir / "session.json").read_text(encoding="utf-8"))
    sock_dir = Path(sess_rec["socket_dir"])
    serve_sock = sock_dir / "serve.sock"
    shm_path = sock_dir / "frames.shm"

    first_ms, settled_ms, home_metrics, home_grid, wall_ok = parity.wait_full_home_settled(
        xsim_bin=xsim_bin,
        env=base_env,
        udid=udid,
        shm_path=shm_path,
        serve_sock=serve_sock,
        shot_path=shot_path,
        t_boot_0=t_boot0,
        home_timeout_secs=180.0,
        wallpaper_grace_secs=90.0,
        require_wallpaper=True,
    )
    if not wall_ok:
        raise RuntimeError(f"MercuryPoster/wallpaper did not settle within timeout: {home_metrics}")
    parity._wait_deferred_jobs(DEFAULT_STATE_DIR, udid, "podman")
    wait_for_home_stabilized(serve_sock, timeout_s=15.0)

    probe_dir.mkdir(parents=True, exist_ok=True)
    if any(
        parity._dismiss_maps_modals(
            xsim_bin=xsim_bin,
            env=base_env,
            udid=udid,
            shm_path=shm_path,
            serve_sock=serve_sock,
            tmp_dir=probe_dir,
        ).values()
    ):
        run_simctl(xsim_bin, base_env, ["io", udid, "screenshot", str(shot_path)])
        home_metrics, home_grid = compat.analyze_png_metrics(shot_path)

    return {
        "boot_cmd_s": round(boot_cmd_s, 3),
        "first_home_s": round(first_ms / 1000.0, 3),
        "settled_home_s": round(settled_ms / 1000.0, 3),
        "wallpaper_ready": wall_ok,
        "home_metrics": home_metrics,
        "home_grid": home_grid,
        "sess_rec": sess_rec,
    }


def _wait_for_settings_rendered(
    serve_sock: Path,
    home_png_grid: list[tuple[int, int, int]],
    tmp_path: Path,
    timeout_s: float = 35.0,
) -> bytes:
    """Wait until Settings renders actual list/icon pixels rather than a blank launch sheet."""
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        st, raw = unix_request(serve_sock, "GET", "/screenshot.png")
        if st == 200 and raw:
            tmp_path.write_bytes(raw)
            metrics, grid = compat.analyze_png_metrics(tmp_path)
            lower = grid[len(grid) // 4 :]
            dark_frac = sum(1 for r, g, b in lower if min(r, g, b) < 180) / max(1, len(lower))
            if (
                compat.compute_grid_lower_mad(grid, home_png_grid) > 25.0
                and float(metrics["mean_luma"]) > 195.0
                and dark_frac >= 0.02
            ):
                return raw
        time.sleep(0.5)
    raise TimeoutError("Timed out waiting for Settings table UI to finish rendering")


def _wait_for_photos_rendered(
    serve_sock: Path,
    home_png_grid: list[tuple[int, int, int]],
    out_path: Path,
    timeout_s: float = 35.0,
) -> dict[str, Any]:
    """Wait until Photos renders visible non-black app content distinct from Home."""
    deadline = time.monotonic() + timeout_s
    last_metrics: dict[str, Any] = {}
    while time.monotonic() < deadline:
        st, raw = unix_request(serve_sock, "GET", "/screenshot.png")
        if st == 200 and raw:
            out_path.write_bytes(raw)
            metrics, grid = compat.analyze_png_metrics(out_path)
            last_metrics = metrics
            if (
                float(metrics["nonblack_frac"]) >= 0.25
                and compat.compute_grid_lower_mad(grid, home_png_grid) > 15.0
            ):
                time.sleep(1.0)
                st2, raw2 = unix_request(serve_sock, "GET", "/screenshot.png")
                if st2 == 200 and raw2:
                    out_path.write_bytes(raw2)
                    last_metrics, _ = compat.analyze_png_metrics(out_path)
                return last_metrics
        time.sleep(0.5)
    raise TimeoutError(f"Timed out waiting for Photos UI to render: {last_metrics}")


def _verify_wave1_input_and_viewer(
    *,
    xsim_bin: Path,
    viewer_bin: Path,
    base_env: dict[str, str],
    udid: str,
    serve_sock: Path,
    shm_path: Path,
    home_grid: list[tuple[int, int, int]],
    home_png_grid: list[tuple[int, int, int]],
    out_dir: Path,
) -> dict[str, Any]:
    for code in (401, 405, 406, 1, 0):
        st, _ = unix_request(serve_sock, "POST", "/input", encode_input_event(10, 0, code, 0))
        assert st == 200, f"button {code} failed: {st}"
        if code == 1:
            time.sleep(0.3)
        elif code == 0:
            time.sleep(0.5)
    parity.swipe_norm(serve_sock, (0.50, 0.90), (0.50, 0.25), steps=10, duration_s=0.2)
    compat._wait_return_home(shm_path, serve_sock, home_grid)

    for pkt in (
        encode_input_event(6, 0, 4000, 5000),
        encode_input_event(6, 1, 6000, 5000),
        encode_input_event(7, 0, 3500, 5000),
        encode_input_event(7, 1, 6500, 5000),
        encode_input_event(8, 1, 6500, 5000),
        encode_input_event(8, 0, 3500, 5000),
        encode_input_event(5, 0, 0x04, 1),
        encode_input_event(5, 0, 0x04, 0),
        encode_input_event(5, 0, 0x29, 1),
        encode_input_event(5, 0, 0x29, 0),
    ):
        st, _ = unix_request(serve_sock, "POST", "/input", pkt)
        assert st == 200, f"pinch/key input failed: {st}"
    compat._wait_return_home(shm_path, serve_sock, home_grid)

    bench_b._launch_app_with_retry(
        xsim_bin=xsim_bin,
        env=base_env,
        udid=udid,
        bundle_id="com.apple.Preferences",
        label="Settings-wave1",
    )
    poll_path = out_dir / "_poll_settings.png"
    try:
        shot_before = _wait_for_settings_rendered(serve_sock, home_png_grid, poll_path)
    finally:
        poll_path.unlink(missing_ok=True)
    before_path = out_dir / "scroll_before.png"
    before_path.write_bytes(shot_before)
    st, _ = unix_request(
        serve_sock,
        "POST",
        "/input",
        encode_input_event(11, (-24) & 0xFF, 5000, 6500),
    )
    assert st == 200
    time.sleep(1.2)
    st, shot_after = unix_request(serve_sock, "GET", "/screenshot.png")
    assert st == 200
    after_path = out_dir / "scroll_after.png"
    after_path.write_bytes(shot_after)

    _, grid_before = compat.analyze_png_metrics(before_path)
    _, grid_after = compat.analyze_png_metrics(after_path)
    scroll_mad = compat.compute_grid_lower_mad(grid_before, grid_after)
    assert scroll_mad > 0.5, f"ScrollDelta did not change Settings UI: lower_mad={scroll_mad}"

    st, _ = unix_request(serve_sock, "POST", "/control/shake", b"")
    assert st == 200, f"POST /control/shake failed: {st}"
    st, _ = unix_request(serve_sock, "POST", "/control/orientation", b"portrait")
    assert st == 200, f"POST /control/orientation failed: {st}"
    compat._wait_return_home(shm_path, serve_sock, home_grid)

    res: dict[str, Any] = {"scroll_lower_mad": scroll_mad}
    bench_json = out_dir / "viewer_bench.json"
    subprocess.run(
        [
            str(viewer_bin),
            "--headless-bench",
            "60",
            "--backend",
            "hardware",
            "--report-json",
            str(bench_json),
            "--quiet",
        ],
        check=True,
        timeout=30,
    )
    res["viewer_headless_bench"] = json.loads(bench_json.read_text(encoding="utf-8"))
    if os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"):
        live_json = out_dir / "viewer_live.json"
        subprocess.run(
            [
                str(viewer_bin),
                "--shm-path",
                str(shm_path),
                "--serve-socket",
                str(serve_sock),
                "--backend",
                "hardware",
                "--exit-after-frames",
                "15",
                "--exit-after-ms",
                "8000",
                "--report-json",
                str(live_json),
                "--quiet",
            ],
            check=True,
            timeout=20,
        )
        res["viewer_live"] = json.loads(live_json.read_text(encoding="utf-8"))
    return res


def _verify_wave2_clipboard_and_audio(
    *,
    xsim_bin: Path,
    base_env: dict[str, str],
    udid: str,
    sess_rec: dict[str, Any],
    serve_sock: Path,
) -> dict[str, Any]:
    clip_text = "Stage D clipboard ✓\nline 2"
    run_simctl(xsim_bin, base_env, ["pbcopy", udid], input_bytes=clip_text.encode("utf-8"))
    got_paste = run_simctl(xsim_bin, base_env, ["pbpaste", udid]).stdout
    assert got_paste == clip_text, f"pbpaste mismatch: {got_paste!r} != {clip_text!r}"
    st, got_http_clip = unix_request(serve_sock, "GET", "/clipboard")
    assert st == 200 and got_http_clip.decode("utf-8") == clip_text
    st, _ = unix_request(serve_sock, "POST", "/clipboard", b"HTTP clipboard roundtrip")
    assert st == 200
    assert run_simctl(xsim_bin, base_env, ["pbpaste", udid]).stdout == "HTTP clipboard roundtrip"

    session_dir = Path(sess_rec["session_dir"])
    staging_dir = session_dir / "staging"
    staging_dir.mkdir(parents=True, exist_ok=True)
    staging_dir.chmod(0o755)
    probe_host = staging_dir / "audio_probe"
    probe_darwin = "/Volumes/SystemRoot/var/lib/xsim/session/staging/audio_probe"
    compile_guest_audio_probe(probe_host)

    pcm_chunks: list[bytes] = []
    pcm_errors: list[str] = []
    stop_pcm = threading.Event()
    stream_ready = threading.Event()

    def read_pcm_stream() -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.settimeout(2.0)
            sock.connect(str(serve_sock))
            sock.sendall(b"GET /audio.pcm HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            hdr_buf = bytearray()
            while b"\r\n\r\n" not in hdr_buf:
                part = sock.recv(4096)
                if not part:
                    pcm_errors.append("EOF before /audio.pcm HTTP headers")
                    return
                hdr_buf.extend(part)
                if len(hdr_buf) > 16384:
                    pcm_errors.append("Oversized /audio.pcm HTTP header")
                    return
            hdr_end = hdr_buf.index(b"\r\n\r\n") + 4
            status_line = bytes(hdr_buf[:hdr_end]).split(b"\r\n", 1)[0].decode("latin1")
            if "200" not in status_line:
                pcm_errors.append(f"Unexpected /audio.pcm status: {status_line!r}")
                return
            if len(hdr_buf) > hdr_end:
                pcm_chunks.append(bytes(hdr_buf[hdr_end:]))
            stream_ready.set()
            sock.setblocking(False)
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline:
                if stop_pcm.is_set():
                    break
                readable, _, _ = select.select([sock], [], [], 0.05)
                if not readable:
                    continue
                try:
                    chunk = sock.recv(8192)
                except BlockingIOError:
                    continue
                if not chunk:
                    break
                pcm_chunks.append(chunk)
        except OSError as exc:
            pcm_errors.append(repr(exc))
        finally:
            stream_ready.set()
            sock.close()

    pcm_thread = threading.Thread(target=read_pcm_stream, daemon=True)
    pcm_thread.start()
    stream_ready.wait(timeout=2.0)
    try:
        run_simctl(xsim_bin, base_env, ["spawn", udid, probe_darwin])
        time.sleep(0.25)
    finally:
        stop_pcm.set()
        pcm_thread.join(timeout=3.0)
        probe_host.unlink(missing_ok=True)
    if pcm_errors:
        raise RuntimeError(f"/audio.pcm capture error: {pcm_errors}")

    _, health_b = unix_request(serve_sock, "GET", "/health")
    health_after_audio = json.loads(health_b.decode("utf-8"))
    pcm_metrics = analyze_pcm_440hz(b"".join(pcm_chunks))
    assert health_after_audio["audio_frames_received"] > 0, f"No audio frames recorded: {health_after_audio}"
    assert health_after_audio["audio_backend"] in ("pipewire", "pulse"), (
        f"Unexpected audio backend: {health_after_audio}"
    )
    assert 400.0 <= pcm_metrics["estimated_hz"] <= 480.0 and pcm_metrics["rms"] > 0.05, (
        f"Unexpected 440Hz PCM metrics: {pcm_metrics}"
    )
    return {
        "clipboard": "ok",
        "audio": {
            "backend": health_after_audio["audio_backend"],
            "frames_received": health_after_audio["audio_frames_received"],
            **pcm_metrics,
        },
    }


def _verify_stage_b_fps(
    *,
    xsim_bin: Path,
    base_env: dict[str, str],
    udid: str,
    serve_sock: Path,
    shm_path: Path,
    home_grid: list[tuple[int, int, int]],
) -> dict[str, Any]:
    sampler = bench_b.ShmFrameSampler(shm_path, poll_interval_s=0.002)
    sampler.start()
    try:
        m0 = sampler.mark()
        bench_b._run_home_swipes(serve_sock)
        m1 = sampler.mark()
        home_ts = sampler.slice_timestamps(m0, m1)
        home_fps = bench_b.compute_active_fps_stats(home_ts)

        m2 = sampler.mark()
        bench_b._run_settings_scroll(
            xsim_bin=xsim_bin,
            env=base_env,
            udid=udid,
            serve_sock=serve_sock,
            shm_path=shm_path,
            home_grid=home_grid,
        )
        m3 = sampler.mark()
        scroll_ts = sampler.slice_timestamps(m2, m3)
        scroll_fps = bench_b.compute_active_fps_stats(scroll_ts)
    finally:
        sampler.stop()

    combined_fps = bench_b.compute_active_fps_stats([*home_ts, *scroll_ts])
    assert home_fps["active_fps"] >= 60.0, f"Stage B home_swipes FPS regressed: {home_fps}"
    assert scroll_fps["active_fps"] >= 60.0, f"Stage B settings_scroll FPS regressed: {scroll_fps}"
    assert combined_fps["active_fps"] >= 60.0, f"Stage B combined active FPS regressed: {combined_fps}"
    return {
        "home_swipes": home_fps,
        "settings_scroll": scroll_fps,
        "combined": combined_fps,
    }


def _verify_wave3_simctl_and_fps(
    *,
    xsim_bin: Path,
    base_env: dict[str, str],
    udid: str,
    serve_sock: Path,
    shm_path: Path,
    home_grid: list[tuple[int, int, int]],
    home_png_grid: list[tuple[int, int, int]],
    out_dir: Path,
) -> dict[str, Any]:
    bench_b._launch_app_with_retry(
        xsim_bin=xsim_bin,
        env=base_env,
        udid=udid,
        bundle_id="com.apple.Preferences",
        label="Settings-appearance",
    )
    poll_path = out_dir / "_poll_settings_w3.png"
    try:
        _wait_for_settings_rendered(serve_sock, home_png_grid, poll_path)
    finally:
        poll_path.unlink(missing_ok=True)

    run_simctl(xsim_bin, base_env, ["ui", udid, "appearance", "dark"])
    assert run_simctl(xsim_bin, base_env, ["ui", udid, "appearance"]).stdout.strip() == "dark"
    time.sleep(1.5)
    dark_path = out_dir / "appearance_dark.png"
    run_simctl(xsim_bin, base_env, ["io", udid, "screenshot", str(dark_path)])

    run_simctl(xsim_bin, base_env, ["ui", udid, "appearance", "light"])
    assert run_simctl(xsim_bin, base_env, ["ui", udid, "appearance"]).stdout.strip() == "light"
    time.sleep(1.5)
    light_path = out_dir / "appearance_light.png"
    run_simctl(xsim_bin, base_env, ["io", udid, "screenshot", str(light_path)])

    dark_metrics, _ = compat.analyze_png_metrics(dark_path)
    light_metrics, _ = compat.analyze_png_metrics(light_path)
    dark_luma = float(dark_metrics["mean_luma"])
    light_luma = float(light_metrics["mean_luma"])
    assert light_luma > dark_luma + 15.0, f"Appearance contrast too low: dark={dark_luma}, light={light_luma}"

    compat._wait_return_home(shm_path, serve_sock, home_grid)

    run_simctl(
        xsim_bin,
        base_env,
        ["status_bar", udid, "override", "--time", "9:41", "--batteryLevel", "100", "--wifiBars", "3"],
    )
    time.sleep(0.8)
    run_simctl(xsim_bin, base_env, ["io", udid, "screenshot", str(out_dir / "statusbar_941.png")])
    run_simctl(xsim_bin, base_env, ["status_bar", udid, "clear"])

    run_simctl(xsim_bin, base_env, ["location", udid, "set", "37.7749,-122.4194"])
    run_simctl(xsim_bin, base_env, ["location", udid, "clear"])
    run_simctl(xsim_bin, base_env, ["privacy", udid, "grant", "photos", "com.apple.mobileslideshow"])
    run_simctl(xsim_bin, base_env, ["privacy", udid, "revoke", "photos", "com.apple.mobileslideshow"])
    run_simctl(xsim_bin, base_env, ["privacy", udid, "reset", "photos", "com.apple.mobileslideshow"])

    push_json = out_dir / "test_push.json"
    push_json.write_text(
        json.dumps({"aps": {"alert": {"title": "Stage D", "body": "Push OK"}, "badge": 1}}),
        encoding="utf-8",
    )
    run_simctl(xsim_bin, base_env, ["push", udid, "com.apple.Preferences", str(push_json)])

    test_img = out_dir / "stage_d_media.png"
    make_test_png(test_img)
    run_simctl(xsim_bin, base_env, ["addmedia", udid, str(test_img)])
    bench_b._launch_app_with_retry(
        xsim_bin=xsim_bin,
        env=base_env,
        udid=udid,
        bundle_id="com.apple.mobileslideshow",
        label="Photos",
    )
    photos_metrics = _wait_for_photos_rendered(
        serve_sock=serve_sock,
        home_png_grid=home_png_grid,
        out_path=out_dir / "photos_addmedia.png",
        timeout_s=35.0,
    )
    dcim_dir = (
        Path(base_env.get("XSIM_STATE_DIR", str(DEFAULT_STATE_DIR)))
        / "devices"
        / udid
        / "session"
        / "device"
        / "data"
        / "Media"
        / "DCIM"
    )
    imported_files = sorted(p for p in dcim_dir.rglob("IMG_*") if p.is_file())
    assert imported_files, f"Expected imported media file under {dcim_dir}"
    compat._wait_return_home(shm_path, serve_sock, home_grid)

    log_res = run_simctl(xsim_bin, base_env, ["log", udid, "stream", "--predicate", "SpringBoard", "--timeout", "2"])
    log_lines = [ln for ln in log_res.stdout.splitlines() if ln.strip()]
    assert log_lines, "simctl log stream returned empty output"

    return {
        "dark_mean_luma": dark_luma,
        "light_mean_luma": light_luma,
        "photos_nonblack_frac": float(photos_metrics["nonblack_frac"]),
        "photos_mean_luma": float(photos_metrics["mean_luma"]),
        "photos_imported_count": len(imported_files),
        "log_stream_lines": len(log_lines),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--udid", default=DEFAULT_UDID)
    parser.add_argument(
        "--state-dir",
        type=Path,
        default=Path(os.environ.get("XSIM_STATE_DIR", str(DEFAULT_STATE_DIR))),
    )
    parser.add_argument(
        "--runtimes-dir",
        type=Path,
        default=Path(os.environ["XSIM_RUNTIMES_DIR"]) if "XSIM_RUNTIMES_DIR" in os.environ else None,
    )
    parser.add_argument(
        "--apple-store",
        type=Path,
        default=Path(os.environ.get("XSIM_APPLE_STORE", str(DEFAULT_APPLE_STORE))),
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=REPO_ROOT / ".cache" / "evidence" / "stage-d",
    )
    args = parser.parse_args()
    if args.runtimes_dir is None:
        parser.error("--runtimes-dir or XSIM_RUNTIMES_DIR is required")
    state_dir = args.state_dir.resolve()
    runtimes_dir = args.runtimes_dir.resolve()
    apple_store = args.apple_store.resolve()

    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    xsim_bin = REPO_ROOT / "target" / "release" / "xsim"
    serve_bin = REPO_ROOT / "target" / "release" / "xsim-serve"
    gpud_bin = REPO_ROOT / "target" / "release" / "xsim-gpud"
    viewer_bin = REPO_ROOT / "target" / "release" / "xsim-viewer"
    for req in (xsim_bin, serve_bin, gpud_bin, viewer_bin):
        if not req.is_file():
            raise FileNotFoundError(f"Missing release binary: {req}")

    disk_free = shutil.disk_usage(runtimes_dir).free
    if disk_free < compat.MIN_FREE_BYTES:
        raise RuntimeError(f"Insufficient disk space on {runtimes_dir}: {disk_free} < {compat.MIN_FREE_BYTES}")

    temps = read_thermal_celsius()
    if temps and (temps.get("thermal_zone0", 0.0) >= 75.0 or max(temps.values()) >= 90.0):
        raise RuntimeError(f"System temperature too high before benchmark: {temps}")

    base_env = os.environ.copy()
    base_env["XSIM_APPLE_STORE"] = str(apple_store)
    base_env["XSIM_STATE_DIR"] = str(state_dir)
    base_env["XSIM_RUNTIMES_DIR"] = str(runtimes_dir)
    base_env["XSIM_ENGINE"] = "podman"
    base_env["XSIM_SERVE_BIN"] = str(serve_bin)
    base_env["XSIM_GPUD_BIN"] = str(gpud_bin)
    base_env["XSIM_METAL_MODE"] = "host-vulkan"

    subprocess.run(["podman", "rm", "-af"], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    run_simctl(xsim_bin, base_env, ["shutdown", args.udid], check=False)

    boot1 = _boot_warm_once(
        xsim_bin=xsim_bin,
        base_env=base_env,
        udid=args.udid,
        shot_path=out_dir / "home_settled.png",
        probe_dir=out_dir / "modal-probes-1",
    )
    boot_trials: list[dict[str, Any]] = [
        {k: v for k, v in boot1.items() if k not in ("home_grid", "sess_rec")},
    ]
    active_boot = boot1
    if boot1["settled_home_s"] > 30.0:
        run_simctl(xsim_bin, base_env, ["shutdown", args.udid])
        boot2 = _boot_warm_once(
            xsim_bin=xsim_bin,
            base_env=base_env,
            udid=args.udid,
            shot_path=out_dir / "home_settled.png",
            probe_dir=out_dir / "modal-probes-2",
        )
        boot_trials.append({k: v for k, v in boot2.items() if k not in ("home_grid", "sess_rec")})
        if boot2["settled_home_s"] > 30.0:
            run_simctl(xsim_bin, base_env, ["shutdown", args.udid], check=False)
            raise RuntimeError(f"Warm boot #2 regressed above 30s: {boot2['settled_home_s']:.2f}s")
        active_boot = boot2

    sess_rec: dict[str, Any] = active_boot["sess_rec"]
    home_grid: list[tuple[int, int, int]] = active_boot["home_grid"]
    _, home_png_grid = compat.analyze_png_metrics(out_dir / "home_settled.png")
    sock_dir = Path(sess_rec["socket_dir"])
    serve_sock = sock_dir / "serve.sock"
    shm_path = sock_dir / "frames.shm"

    results: dict[str, Any] = {
        "udid": args.udid,
        "thermal_pre_c": temps,
        "boot_trials": boot_trials,
        "warm_boot_s": active_boot["settled_home_s"],
    }
    print(f"[stage-d] boot ok in {results['warm_boot_s']}s; starting Stage B FPS check...", flush=True)
    try:
        stage_b_nonreg = _verify_stage_b_fps(
            xsim_bin=xsim_bin,
            base_env=base_env,
            udid=args.udid,
            serve_sock=serve_sock,
            shm_path=shm_path,
            home_grid=home_grid,
        )
        results["stage_b_nonreg"] = stage_b_nonreg
        print("[stage-d] Stage B FPS ok; starting Wave 1...", flush=True)
        results["wave1"] = _verify_wave1_input_and_viewer(
            xsim_bin=xsim_bin,
            viewer_bin=viewer_bin,
            base_env=base_env,
            udid=args.udid,
            serve_sock=serve_sock,
            shm_path=shm_path,
            home_grid=home_grid,
            home_png_grid=home_png_grid,
            out_dir=out_dir,
        )
        print("[stage-d] Wave 1 ok; starting Wave 2...", flush=True)
        results["wave2"] = _verify_wave2_clipboard_and_audio(
            xsim_bin=xsim_bin,
            base_env=base_env,
            udid=args.udid,
            sess_rec=sess_rec,
            serve_sock=serve_sock,
        )
        print("[stage-d] Wave 2 ok; starting Wave 3...", flush=True)
        wave3_res = _verify_wave3_simctl_and_fps(
            xsim_bin=xsim_bin,
            base_env=base_env,
            udid=args.udid,
            serve_sock=serve_sock,
            shm_path=shm_path,
            home_grid=home_grid,
            home_png_grid=home_png_grid,
            out_dir=out_dir,
        )
        wave3_res["stage_b_nonreg"] = stage_b_nonreg
        results["wave3"] = wave3_res
        print("[stage-d] Wave 3 ok; auditing logs...", flush=True)

        audit_logs_dir = out_dir / "audit-logs"
        if audit_logs_dir.exists():
            shutil.rmtree(audit_logs_dir)
        audit_res = parity._copy_and_audit_logs(
            xsim_bin=xsim_bin,
            env=base_env,
            state_dir=state_dir,
            udid=args.udid,
            engine="podman",
            container_name=str(sess_rec["container_name"]),
            logs_dir=audit_logs_dir,
            audit_path=out_dir / "audit.json",
        )
        audit = audit_res.get("audit", {})
        if (
            not audit_res.get("passed")
            or not audit.get("passed")
            or audit.get("fatal_fault_count", 1) != 0
            or audit.get("tier1_blocking_count", 1) != 0
            or audit.get("tier2_blocking_count", 1) != 0
        ):
            raise RuntimeError(f"Refusal ledger audit failed: {audit_res}")
        results["audit"] = {
            "passed": audit["passed"],
            "fatal_fault_count": audit["fatal_fault_count"],
            "tier1_blocking_count": audit["tier1_blocking_count"],
            "tier2_blocking_count": audit["tier2_blocking_count"],
            "tier3_expected_count": audit.get("tier3_expected_count", 0),
        }

        indigo_log = (out_dir / "audit-logs" / "indigo-input-bridge.log").read_text(
            encoding="utf-8", errors="replace"
        )
        deliveries = indigo_log.count("Qt input delivered as actual Indigo Mach event")
        has_rejected = "Rejected malformed" in indigo_log
        if has_rejected or deliveries < 12:
            raise RuntimeError(
                f"indigo-input-bridge log check failed: deliveries={deliveries}, rejected={has_rejected}"
            )
        results["wave1"]["indigo_deliveries"] = deliveries
    finally:
        run_simctl(xsim_bin, base_env, ["shutdown", args.udid], check=False)

    ps_out = subprocess.check_output(["podman", "ps", "-a", "--format", "{{.Names}}"], text=True).strip()
    assert ps_out == "", f"Non-empty podman ps -a after shutdown: {ps_out!r}"
    (out_dir / "stage_d_report.json").write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
