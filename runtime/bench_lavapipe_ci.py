#!/usr/bin/env python3
"""Measure both software profiles on a shutdown device using the real serve.sock.

shm_drop_count counts frame sequences skipped by the sampler. A sequence gap
can reflect sampler scheduling and does not establish a renderer drop.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import socket
import statistics
import subprocess
import sys
import time
from contextlib import suppress
from pathlib import Path
from typing import Any

if __package__ is None:
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from runtime.bench_fleet_matrix import _read_proc_rss_mib
from runtime.bench_stage_b_fps import ShmFrameSampler
from runtime.run_compat_suite import analyze_png_metrics
from runtime.xctest_runner import unix_get

PROFILES = ("lavapipe-1x", "lavapipe-2x")
type SwipeWindow = tuple[float, float]
TWO_VSYNC_MS = 33.3
DECEL_LIMIT_MS = 550
IDLE_GAP_MS = 160
SCHEMA_VERSION = 2
SIMCTL_TIMEOUT_SECS = 240
BOOTSTATUS_GRACE_SECS = 60


def health(sock: Path) -> tuple[int, int, int]:
    data = json.loads(unix_get(sock, "/health", 5))
    width, height = data["width"], data["height"]
    count = data.get("frames_received", data.get("frames"))
    if data.get("ok") is not True or any(type(n) is not int for n in (width, height, count)):
        raise ValueError("Unhealthy or malformed /health response")
    if width <= 0 or height <= 0 or count < 0:
        raise ValueError("Invalid framebuffer dimensions or frame counter")
    return width, height, count


def unix_post_json(sock: Path, endpoint: str, payload: dict[str, Any], timeout: float = 5.0) -> bytes:
    """Send a bounded HTTP JSON POST request over the per-device Unix socket."""
    body_bytes = json.dumps(payload).encode("utf-8")
    deadline = time.monotonic() + timeout
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(timeout)
        conn.connect(str(sock))
        header = (
            f"POST {endpoint} HTTP/1.1\r\n"
            "Host: localhost\r\n"
            "Content-Type: application/json\r\n"
            f"Content-Length: {len(body_bytes)}\r\n"
            "Connection: close\r\n\r\n"
        ).encode("ascii")
        conn.sendall(header + body_bytes)
        raw = bytearray()
        while len(raw) <= 1024 * 1024:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"POST {endpoint} timed out")
            conn.settimeout(remaining)
            chunk = conn.recv(65536)
            if not chunk:
                break
            raw.extend(chunk)
        else:
            raise ValueError(f"POST {endpoint} response too large")
    head, sep, body = raw.partition(b"\r\n\r\n")
    if not sep or head.split()[1:2] != [b"200"]:
        raise OSError(f"POST {endpoint} failed: {head[:128]!r}")
    return bytes(body)


def _boot_timings(phases_path: Path) -> dict[str, float]:
    with suppress(OSError, ValueError):
        data = json.loads(phases_path.read_text(encoding="utf-8"))
        phases = data.get("phases_ms", {}) if isinstance(data, dict) else None
        if isinstance(phases, dict):
            timings = {
                key: value
                for key in ("first_frame_ms", "home_ready_ms", "deferred_done_ms")
                if type(value := phases.get(key)) in (int, float) and 0 <= value < math.inf
            }
            rc = data.get("deferred_rc", phases.get("deferred_rc"))
            if type(rc) is int:
                timings["deferred_rc"] = rc
            return timings
    return {}


def wait_for_home_settled(record: dict[str, Any], timeout: float = 90.0) -> float:
    """Wait until SpringBoard Home is visible and initial boot settling completes."""
    sock = Path(record["socket_dir"]) / "serve.sock"
    session_raw = record.get("session_dir")
    session_dir = Path(session_raw) if isinstance(session_raw, str) and session_raw else None
    home_ready_marker = session_dir / "home-ready" if session_dir else None
    phases_file = session_dir / "boot-phases.json" if session_dir else None
    start = time.monotonic()
    deadline = start + timeout
    first_home_at: float | None = None
    while True:
        _check_oom(record, "waiting for Home")
        with suppress(OSError, ValueError, TimeoutError):
            snap = json.loads(unix_get(sock, "/a11y/snapshot", 5))
            if (
                isinstance(snap, dict)
                and snap.get("bundle_id") == "com.apple.springboard"
                and len(snap.get("nodes", [])) >= 10
            ):
                now = time.monotonic()
                if first_home_at is None:
                    first_home_at = now
                settled = (
                    (home_ready_marker is not None and home_ready_marker.is_file())
                    or (phases_file is not None and "home_ready_ms" in _boot_timings(phases_file))
                    or (now - first_home_at) >= 25.0
                )
                if settled:
                    return round(now - start, 3)
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Timed out after {timeout}s waiting for settled Home screen")
        time.sleep(0.5)


def active_swipes(sock: Path) -> tuple[int, float, list[SwipeWindow]]:
    """Time each synchronous input request separately from the settling pauses."""
    windows = []
    _, _, before = health(sock)
    start = time.monotonic()
    for from_x, to_x in ((0.85, 0.15), (0.15, 0.85)):
        begin = time.monotonic_ns()
        unix_post_json(
            sock,
            "/input",
            {
                "type": "swipe",
                "normalized": True,
                "from_x": from_x,
                "from_y": 0.5,
                "to_x": to_x,
                "to_y": 0.5,
                "duration_ms": 220,
                "steps": 10,
            },
            timeout=5.0,
        )
        windows.append((begin / 1e9, time.monotonic_ns() / 1e9))
        time.sleep(0.75)
    _, _, after = health(sock)
    elapsed = time.monotonic() - start
    if after < before or elapsed <= 0:
        return 0, 0.0, windows
    frames = after - before
    return frames, round(frames / elapsed, 3), windows


def _percentile(ordered: list[float], quantile: float) -> float | None:
    return round(ordered[math.ceil(len(ordered) * quantile) - 1], 3) if ordered else None


def _interval_stats(raw: list[float], request: list[float], decel: list[float], active: list[float]) -> dict[str, Any]:
    stats: dict[str, Any] = {}
    for name, values in (("raw", raw), ("request", request), ("decel", decel), ("in_run", active)):
        ordered = sorted(values)
        stats[f"{name}_intervals_ms"] = values
        prefix = "" if name == "raw" else f"{name}_"
        stats[f"{prefix}inter_frame_ms_p50"] = _percentile(ordered, 0.5)
        stats[f"{prefix}inter_frame_ms_p95"] = _percentile(ordered, 0.95)
        if name != "raw":
            hitch_key = "hitches_2vsync_count" if name == "in_run" else f"{prefix}hitches_2vsync_count"
            stats[hitch_key] = sum(ms >= TWO_VSYNC_MS for ms in values)
    return stats


def frame_timing(times: list[float], windows: list[SwipeWindow]) -> dict[str, Any]:
    """Assign the gap spanning a POST end to deceleration, once per gesture."""
    raw = [round((b - a) * 1000, 6) for a, b in zip(times, times[1:], strict=False) if b > a]
    request, decel, active = [], [], []
    for index, (start, end) in enumerate(windows):
        next_start = windows[index + 1][0] if index + 1 < len(windows) else math.inf
        previous = None
        for arrival in times:
            if arrival < start:
                continue
            if arrival >= next_start:
                break
            # Use the POST end only to detect initial silence, never as a frame.
            gap = round((arrival - (previous if previous is not None else end)) * 1000, 6)
            if arrival > end:
                after_end_ms = round((arrival - end) * 1000, 6)
                idle_ms = gap if previous is not None and previous > end else after_end_ms
                if after_end_ms > DECEL_LIMIT_MS or idle_ms > IDLE_GAP_MS:
                    break
            if previous is not None and gap > 0:
                (request if arrival <= end else decel).append(gap)
                active.append(gap)
            previous = arrival
    span = times[-1] - times[0] if times else 0
    return {
        "active_span_fps": round((len(times) - 1) / span, 3) if span > 0 else None,
        **_interval_stats(raw, request, decel, active),
    }


def _swipe_sample(sock: Path) -> dict[str, Any]:
    sampler = ShmFrameSampler(sock.with_name("frames.shm"))
    if sampler.shm_path.is_file():
        sampler.start()
    # Read a consistent baseline even if a frame arrives during setup.
    first_seq = sampler.last_seq
    try:
        frames, fps, windows = active_swipes(sock)
    finally:
        sampler.stop()
    # Only the stopped sampler's paired observations expose individual sequence
    # jumps. With no initial header, start counting at the first observed frame.
    times = []
    skipped = 0
    previous = first_seq
    for timestamp, seq in sampler._samples:
        if seq > first_seq:
            times.append(timestamp)
            if previous:
                skipped += seq - previous - 1
            previous = seq
    return {"active_frames": frames, "active_fps": fps, "shm_drop_count": skipped, **frame_timing(times, windows)}


def _swipe_metrics(sock: Path, repeats: int) -> dict[str, Any]:
    if repeats == 1:
        if sock.exists():
            try:
                return _swipe_sample(sock)
            except (OSError, ValueError) as exc:
                print(f"Active swipes unavailable: {exc}", file=sys.stderr)
        return {"active_frames": 0, "active_fps": 0.0, "shm_drop_count": 0, **frame_timing([], [])}

    active_swipes(sock)  # Discard the warm-up before starting any sampler.
    runs = [_swipe_sample(sock) for _ in range(repeats)]
    summary = {}
    for key in runs[0]:
        if key.endswith("_intervals_ms"):
            continue
        values = [run[key] for run in runs if run[key] is not None]
        summary[key] = {"min": min(values), "median": statistics.median(values), "max": max(values)} if values else None

    # Pool only within-pair intervals. Restarting the sampler is not a frame gap.
    def pooled(name: str) -> list[float]:
        return [ms for run in runs for ms in run[f"{name}_intervals_ms"]]

    raw = pooled("raw")
    span_ms = sum(raw)
    return {
        "repeats": repeats,
        "repeat_summary": summary,
        "active_frames": sum(run["active_frames"] for run in runs),
        "active_fps": statistics.median(run["active_fps"] for run in runs),
        "active_span_fps": round(len(raw) * 1000 / span_ms, 3) if span_ms else None,
        "shm_drop_count": sum(run["shm_drop_count"] for run in runs),
        **_interval_stats(raw, pooled("request"), pooled("decel"), pooled("in_run")),
    }


def _counters(path: Path) -> dict[str, int]:
    with suppress(OSError, ValueError):
        fields = (line.split() for line in path.read_text().splitlines())
        return {f[0].rstrip(":"): int(f[1]) for f in fields if len(f) >= 2 and f[1].isdigit()}
    return {}


def _counter(path: Path) -> int | None:
    with suppress(OSError, ValueError):
        return int(path.read_text())
    return None


def _check_oom(record: dict[str, Any], phase: str) -> None:
    """Skip expensive sampling once a cgroup kill has invalidated the run."""
    if not (freeze := record.get("cgroup_freeze_path")):
        return
    base = Path(freeze).parent
    kills = _counters(base / "memory.events").get("oom_kill", 0)
    if kills:
        peak = _counter(base / "memory.peak")
        swap_peak = _counter(base / "memory.swap.peak")
        raise RuntimeError(
            f"{phase}: memory.events reported oom_kill={kills}, memory.peak={peak}, memory.swap.peak={swap_peak}"
        )


def _resolve_gpud_pid(record: dict[str, Any]) -> tuple[int | None, bool]:
    pid = record.get("gpud_pid")
    if type(pid) is int and pid > 0:
        return pid, False
    if session_dir := record.get("session_dir"):
        with suppress(OSError, ValueError, TypeError):
            binding = json.loads((Path(session_dir) / "fleet-gpud.json").read_text(encoding="utf-8"))
            if isinstance(binding, dict):
                pid = binding.get("gpud_pid")
                if type(pid) is int and pid > 0:
                    return pid, bool(binding.get("shared"))
    return None, False


def memory(record: dict[str, Any]) -> dict[str, Any]:
    gpud_pid, gpud_shared = _resolve_gpud_pid(record)
    rss = {}
    for key in ("gpud_pid", "serve_pid", "container_pid"):
        pid = gpud_pid if key == "gpud_pid" else record.get(key)
        if pid:
            rss[key] = None
            with suppress(OSError, ValueError):
                rss[key] = _read_proc_rss_mib(pid)
    cgroup = limit = peak = None
    events = {}
    stats = {}
    if freeze := record.get("cgroup_freeze_path"):
        base = Path(freeze).parent
        cgroup = _counter(base / "memory.current")
        limit = _counter(base / "memory.max")
        peak = _counter(base / "memory.peak")
        events = _counters(base / "memory.events")
        stats = _counters(base / "memory.stat")
    ksm = Path("/sys/kernel/mm/ksm")
    pss = shared = None
    if gpud_pid:
        proc = Path(f"/proc/{gpud_pid}")
        pss = _counters(proc / "smaps_rollup").get("Pss")
        shared = _counter(proc / "ksm_merging_pages")
        if shared is None:
            shared = _counters(proc / "ksm_stat").get("ksm_merging_pages")
    return {
        "cgroup_memory_bytes": cgroup,
        "cgroup_memory_limit_bytes": limit,
        "cgroup_memory_peak_bytes": peak,
        "cgroup_memory_events": events,
        "process_rss_mib": rss,
        "cgroup_anon_bytes": stats.get("anon"),
        "cgroup_file_bytes": stats.get("file"),
        "cgroup_shmem_bytes": stats.get("shmem"),
        "gpud_shared": gpud_shared,
        "gpud_pss_mib": round(pss / 1024, 3) if pss is not None else None,
        "ksm_full_scans": _counter(ksm / "full_scans"),
        "ksm_pages_shared": _counter(ksm / "pages_shared"),
        "ksm_pages_sharing": _counter(ksm / "pages_sharing"),
        "gpud_pages_shared": shared,
    }


def sample(record: dict[str, Any], profile: str, dest: Path, seconds: float, repeats: int = 1) -> dict[str, Any]:
    sock = Path(record["socket_dir"]) / "serve.sock"
    width, height, before = health(sock)
    start = time.monotonic()
    time.sleep(seconds)
    w, h, after = health(sock)
    elapsed = time.monotonic() - start
    if (width, height) != (w, h) or after < before or elapsed <= 0:
        raise ValueError("Framebuffer changed or frame counter reset while sampling")
    _check_oom(record, f"{profile} before screenshot")
    shot = dest / profile / "screenshot.png"
    shot.parent.mkdir(parents=True, exist_ok=True)
    shot.write_bytes(unix_get(sock, "/screenshot.png", 10))
    metrics, grid = analyze_png_metrics(shot)
    if (metrics["width"], metrics["height"]) != (width, height):
        raise ValueError("Screenshot dimensions differ from /health")
    metrics["nonwhite_frac"] = round(sum(min(pixel) < 235 for pixel in grid) / len(grid), 4)
    metrics["color_frac"] = round(sum(max(pixel) - min(pixel) >= 20 for pixel in grid) / len(grid), 4)
    return {
        "profile": profile,
        "schema_version": SCHEMA_VERSION,
        "host_nproc": os.cpu_count(),
        "host_loadavg": [round(x, 2) for x in os.getloadavg()],
        "width": width,
        "height": height,
        "frames": after - before,
        "seconds": round(elapsed, 4),
        "fps": round((after - before) / elapsed, 3),
        **_swipe_metrics(sock, repeats),
        "screenshot": str(shot),
        "visual": metrics,
        **memory(record),
    }


def _bootstatus_budget(env: dict[str, str]) -> int:
    key = "XSIM_BOOTSTATUS_TIMEOUT_SECS"
    raw = env.setdefault(key, str(SIMCTL_TIMEOUT_SECS)).strip()
    if re.fullmatch(r"[+]?[0-9]+", raw):
        with suppress(ValueError):
            seconds = int(raw)
            if 0 < seconds < 2**64:
                return seconds
    env[key] = str(SIMCTL_TIMEOUT_SECS)
    return SIMCTL_TIMEOUT_SECS


def measure(
    binary: str, state: Path, udid: str, profile: str, dest: Path, seconds: float, repeats: int = 1
) -> dict[str, Any]:
    session = state / "devices" / udid / "session.json"
    if session.exists():
        raise RuntimeError(f"Benchmark requires a shutdown device, found {session}")
    env = dict(os.environ, XSIM_STATE_DIR=str(state.absolute()), XSIM_CI_PROFILE=profile)
    env.pop("XSIM_DISPLAY_SCALE", None)
    bootstatus_budget = _bootstatus_budget(env)

    def simctl(verb: str, timeout: int = SIMCTL_TIMEOUT_SECS) -> None:
        result = subprocess.run(
            [binary, "simctl", verb, udid], capture_output=True, env=env, text=True, timeout=timeout
        )
        if result.returncode:
            raise RuntimeError(f"{verb} failed ({result.returncode}): {result.stderr.strip()}")

    start = time.monotonic()
    simctl("boot")
    try:
        boot_returned = time.monotonic()
        simctl("bootstatus", bootstatus_budget + BOOTSTATUS_GRACE_SECS)
        bootstatus_ms = round((time.monotonic() - boot_returned) * 1000, 3)
        record = json.loads(session.read_text())
        session_dir = Path(record.get("session_dir") or session.with_suffix(""))
        if not record.get("session_dir") and session_dir.is_dir():
            record = {**record, "session_dir": str(session_dir)}
        _check_oom(record, f"{profile} after bootstatus")
        wait_for_home_settled(record)
        settle_s = round(time.monotonic() - boot_returned, 3)
        _check_oom(record, f"{profile} before sampling")
        result = sample(record, profile, dest, seconds, repeats)
        if record.get("session_dir"):
            result["boot_cli_ms"] = round((boot_returned - start) * 1000, 3)
            result.update(_boot_timings(session_dir / "boot-phases.json"))
        return {**result, "home_settle_s": settle_s, "bootstatus_ms": bootstatus_ms}
    finally:
        simctl("shutdown")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--udid", required=True)
    parser.add_argument("--xsim-bin", default="xsim")
    parser.add_argument("--state-dir", type=Path, default=os.getenv("XSIM_STATE_DIR"))
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--seconds", type=float, default=5)
    parser.add_argument(
        "--repeats", type=int, default=1, help="Measured swipe pairs, with one warm-up if greater than 1"
    )
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    if not args.state_dir or not re.fullmatch(r"[a-zA-Z0-9_-]+", args.udid):
        parser.error("Set XSIM_STATE_DIR or --state-dir and supply a device UDID")
    if args.repeats < 1:
        parser.error("--repeats must be positive")
    if not math.isfinite(args.seconds) or args.seconds <= 0:
        parser.error("--seconds must be positive and finite")
    try:
        results = []
        for profile in PROFILES:
            result = measure(
                args.xsim_bin, args.state_dir, args.udid, profile, args.output_dir, args.seconds, args.repeats
            )
            kills = result.get("cgroup_memory_events", {}).get("oom_kill", 0)
            if kills > 0:
                raise RuntimeError(f"{profile} memory.events reported oom_kill={kills}")
            results.append(result)
        low, high = results
        if any(high[key] != 2 * low[key] for key in ("width", "height")):
            raise ValueError("2x framebuffer dimensions must be double the 1x dimensions")
    except (OSError, ValueError, RuntimeError, KeyError, subprocess.SubprocessError) as exc:
        print(f"Lavapipe benchmark failed: {exc}", file=sys.stderr)
        return 1
    if args.json:
        print(json.dumps({"schema_version": SCHEMA_VERSION, "udid": args.udid, "results": results}))
    else:
        for r in results:
            print(
                f"{r['profile']} {r['width']}x{r['height']} {r['fps']} fps (active {r.get('active_fps', 0.0)} fps), "
                f"nonblack {r['visual']['nonblack_frac']}, color {r['visual']['color_frac']}, "
                f"cgroup bytes {r['cgroup_memory_bytes']}, RSS MiB {r['process_rss_mib']}"
            )
            if "repeat_summary" in r:
                print(f"  {r['repeats']} swipe pairs: {json.dumps(r['repeat_summary'], sort_keys=True)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
