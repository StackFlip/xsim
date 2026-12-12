#!/usr/bin/env python3
"""Measure both software profiles on a shutdown device using the real serve.sock."""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

if __package__ is None:
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from runtime.bench_fleet_matrix import _read_proc_rss_mib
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


def memory(record: dict[str, Any]) -> dict[str, Any]:
    rss = {
        key: _read_proc_rss_mib(record[key]) for key in ("gpud_pid", "serve_pid", "container_pid") if record.get(key)
    }
    cgroup = None
    if freeze := record.get("cgroup_freeze_path"):
        path = Path(freeze).with_name("memory.current")
        if path.is_file():
            cgroup = int(path.read_text())
    return {"cgroup_memory_bytes": cgroup, "process_rss_mib": rss}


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
    return {
        "profile": profile,
        "width": width,
        "height": height,
        "frames": after - before,
        "seconds": round(elapsed, 4),
        "fps": round((after - before) / elapsed, 3),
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
        return sample(json.loads(session.read_text()), profile, dest, seconds)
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
                f"{r['profile']} {r['width']}x{r['height']} {r['fps']} fps, nonblack {r['visual']['nonblack_frac']}, "
                f"color {r['visual']['color_frac']}, cgroup bytes {r['cgroup_memory_bytes']}, "
                f"RSS MiB {r['process_rss_mib']}"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
