#!/usr/bin/env python3
"""Measure both software profiles on a shutdown device using the real serve.sock."""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import socket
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


def _boot_phases_home_ready(phases_path: Path) -> bool:
    if not phases_path.is_file():
        return False
    with suppress(OSError, ValueError):
        data = json.loads(phases_path.read_text(encoding="utf-8"))
        phases = data.get("phases_ms") if isinstance(data, dict) else None
        if isinstance(phases, dict) and isinstance(phases.get("home_ready_ms"), (int, float)):
            return True
    return False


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
                    or (phases_file is not None and _boot_phases_home_ready(phases_file))
                    or (now - first_home_at) >= 25.0
                )
                if settled:
                    return round(now - start, 3)
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Timed out after {timeout}s waiting for settled Home screen")
        time.sleep(0.5)


def active_swipes(sock: Path) -> tuple[int, float]:
    """Perform two horizontal Home swipes and return `(active_frames, active_fps)`."""
    _, _, before = health(sock)
    start = time.monotonic()
    for from_x, to_x in ((0.85, 0.15), (0.15, 0.85)):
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
        time.sleep(0.75)
    _, _, after = health(sock)
    elapsed = time.monotonic() - start
    if after < before or elapsed <= 0:
        return 0, 0.0
    frames = after - before
    return frames, round(frames / elapsed, 3)


def frame_timing(times: list[float]) -> dict[str, float | None]:
    """Use actual observed arrivals, excluding idle time before and after the swipes."""
    intervals = sorted((b - a) * 1000 for a, b in zip(times, times[1:], strict=False) if b > a)
    span = times[-1] - times[0] if times else 0
    return {
        "active_span_fps": round((len(times) - 1) / span, 3) if span > 0 else None,
        "inter_frame_ms_p50": round(intervals[math.ceil(len(intervals) * 0.5) - 1], 3) if intervals else None,
        "inter_frame_ms_p95": round(intervals[math.ceil(len(intervals) * 0.95) - 1], 3) if intervals else None,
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


def memory(record: dict[str, Any]) -> dict[str, Any]:
    rss = {}
    for key in ("gpud_pid", "serve_pid", "container_pid"):
        if record.get(key):
            rss[key] = None
            with suppress(OSError, ValueError):
                rss[key] = _read_proc_rss_mib(record[key])
    cgroup = None
    stats = {}
    if freeze := record.get("cgroup_freeze_path"):
        base = Path(freeze).parent
        cgroup = _counter(base / "memory.current")
        stats = _counters(base / "memory.stat")
    ksm = Path("/sys/kernel/mm/ksm")
    pss = shared = None
    if pid := record.get("gpud_pid"):
        proc = Path(f"/proc/{pid}")
        pss = _counters(proc / "smaps_rollup").get("Pss")
        shared = _counter(proc / "ksm_merging_pages")
        if shared is None:
            shared = _counters(proc / "ksm_stat").get("ksm_merging_pages")
    return {
        "cgroup_memory_bytes": cgroup,
        "process_rss_mib": rss,
        "cgroup_anon_bytes": stats.get("anon"),
        "cgroup_file_bytes": stats.get("file"),
        "cgroup_shmem_bytes": stats.get("shmem"),
        "gpud_pss_mib": round(pss / 1024, 3) if pss is not None else None,
        "ksm_pages_shared": _counter(ksm / "pages_shared"),
        "ksm_pages_sharing": _counter(ksm / "pages_sharing"),
        "gpud_pages_shared": shared,
    }


def sample(record: dict[str, Any], profile: str, dest: Path, seconds: float) -> dict[str, Any]:
    sock = Path(record["socket_dir"]) / "serve.sock"
    width, height, before = health(sock)
    start = time.monotonic()
    time.sleep(seconds)
    w, h, after = health(sock)
    elapsed = time.monotonic() - start
    if (width, height) != (w, h) or after < before or elapsed <= 0:
        raise ValueError("Framebuffer changed or frame counter reset while sampling")
    shot = dest / profile / "screenshot.png"
    shot.parent.mkdir(parents=True, exist_ok=True)
    shot.write_bytes(unix_get(sock, "/screenshot.png", 10))
    metrics, grid = analyze_png_metrics(shot)
    if (metrics["width"], metrics["height"]) != (width, height):
        raise ValueError("Screenshot dimensions differ from /health")
    metrics["nonwhite_frac"] = round(sum(min(pixel) < 235 for pixel in grid) / len(grid), 4)
    metrics["color_frac"] = round(sum(max(pixel) - min(pixel) >= 20 for pixel in grid) / len(grid), 4)
    active_frames, active_fps = 0, 0.0
    sampler = ShmFrameSampler(sock.with_name("frames.shm"))
    if sock.exists():
        if sampler.shm_path.is_file():
            sampler.start()
        try:
            with suppress(OSError, ValueError, TimeoutError):
                active_frames, active_fps = active_swipes(sock)
        finally:
            sampler.stop()
    return {
        "profile": profile,
        "width": width,
        "height": height,
        "frames": after - before,
        "seconds": round(elapsed, 4),
        "fps": round((after - before) / elapsed, 3),
        "active_frames": active_frames,
        "active_fps": active_fps,
        **frame_timing(sampler.slice_timestamps(0, sampler.mark())),
        "screenshot": str(shot),
        "visual": metrics,
        **memory(record),
    }


def measure(binary: str, state: Path, udid: str, profile: str, dest: Path, seconds: float) -> dict[str, Any]:
    session = state / "devices" / udid / "session.json"
    if session.exists():
        raise RuntimeError(f"Benchmark requires a shutdown device, found {session}")
    env = dict(os.environ, XSIM_STATE_DIR=str(state.absolute()), XSIM_CI_PROFILE=profile)
    env.pop("XSIM_DISPLAY_SCALE", None)

    def simctl(verb: str) -> None:
        result = subprocess.run([binary, "simctl", verb, udid], capture_output=True, env=env, text=True, timeout=240)
        if result.returncode:
            raise RuntimeError(f"{verb} failed ({result.returncode}): {result.stderr.strip()}")

    simctl("boot")
    try:
        simctl("bootstatus")
        record = json.loads(session.read_text())
        settle_s = wait_for_home_settled(record)
        return {**sample(record, profile, dest, seconds), "home_settle_s": settle_s}
    finally:
        simctl("shutdown")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--udid", required=True)
    parser.add_argument("--xsim-bin", default="xsim")
    parser.add_argument("--state-dir", type=Path, default=os.getenv("XSIM_STATE_DIR"))
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--seconds", type=float, default=5)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    if not args.state_dir or not re.fullmatch(r"[a-zA-Z0-9_-]+", args.udid):
        parser.error("Set XSIM_STATE_DIR or --state-dir and supply a device UDID")
    if not math.isfinite(args.seconds) or args.seconds <= 0:
        parser.error("--seconds must be positive and finite")
    try:
        results = [
            measure(args.xsim_bin, args.state_dir, args.udid, p, args.output_dir, args.seconds) for p in PROFILES
        ]
        low, high = results
        if any(high[key] != 2 * low[key] for key in ("width", "height")):
            raise ValueError("2x framebuffer dimensions must be double the 1x dimensions")
    except (OSError, ValueError, RuntimeError, KeyError, subprocess.SubprocessError) as exc:
        print(f"Lavapipe benchmark failed: {exc}", file=sys.stderr)
        return 1
    if args.json:
        print(json.dumps({"udid": args.udid, "results": results}))
    else:
        for r in results:
            print(
                f"{r['profile']} {r['width']}x{r['height']} {r['fps']} fps (active {r.get('active_fps', 0.0)} fps), "
                f"nonblack {r['visual']['nonblack_frac']}, color {r['visual']['color_frac']}, "
                f"cgroup bytes {r['cgroup_memory_bytes']}, RSS MiB {r['process_rss_mib']}"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
