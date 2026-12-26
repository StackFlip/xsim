#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Reconstruct a boot timeline from a session directory without starting a simulator."""

from __future__ import annotations

import argparse
import json
import math
import os
import plistlib
import re
import stat
import struct
import sys
from dataclasses import asdict, dataclass
from datetime import datetime
from pathlib import Path
from typing import Any
from xml.parsers.expat import ExpatError
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

LOAD = re.compile(r"\bXSIM_(?:SPRINGBOARD|LSD|INSTALLD)_LOAD_VALID\b")
EXECUTABLE = re.compile(r"\bXSIM_EXECUTABLE_PATH\b.*?\bpath=(.+)")
EXEC_EXPAND = re.compile(r"\bexecve expand /.+? -> (/.+?), ret 0\s*$")
LAUNCH = re.compile(
    r"\b(?:launch(?:ed|ing)?|spawn(?:ed|ing)?|exec(?:ve|uting)?|start(?:ed|ing)?)\b"
    r"[ :=]+(?:(?:daemon |job |process )(?:label=|path=)?|label=|path=|"
    r"(?=[\"']?(?:/|com\.apple\.|[\w.-]+[\"']?\s*$)))"
    r"[\"']?(?:/[^\s]+/)?([\w.-]+)",
    re.I,
)
STAMP = re.compile(r"^\s*\[?([0-9]{1,13}(?:\.\d{1,9})?)(ms|s)?(?:\]|\s)")
ISO = re.compile(r"^\[?(\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:?\d\d))")
LOCAL = re.compile(r"^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d+)\s")
OFFSET = re.compile(r"\b(elapsed_ms|t_ms|mono_ms|monotonic_ms|mono_ns)=(\d+(?:\.\d+)?)\b")
MAX_LOG_LINE = 65536
MAX_EVENTS_PER_LOG = 256
HOME_MILESTONES = ("first_frame", "home_ui_seen", "wallpaper_seen", "home_ready")


@dataclass
class Milestone:
    name: str
    source: str
    elapsed_ms: float | None = None
    unix_ms: float | None = None
    duration_ms: float | None = None
    occurrences: int = 1


def number(value: object) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (float, int)) or not 0 <= value < 1e18:
        return None
    return float(value)


def read_object(path: Path, warnings: list[str]) -> dict[str, Any]:
    try:
        obj = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(obj, dict):
            return obj
        warnings.append(f"{path.name} must contain a JSON object")
    except (OSError, ValueError) as exc:
        warnings.append(f"{path.name} unavailable ({exc})")
    return {}


def phase_events(data: dict[str, Any], warnings: list[str]) -> list[Milestone]:
    """Batch and import timings have aliases. Host service waits run concurrently."""
    raw = data.get("phases_ms", {})
    if not isinstance(raw, dict):
        warnings.append("Invalid phases_ms")
        return []
    phases: dict[str, float] = {}
    for key, value in raw.items():
        if key.endswith("_ms"):
            if (ms := number(value)) is None:
                warnings.append(f"Invalid {key}")
            else:
                phases[key] = ms
    events: list[Milestone] = []
    previous = 0.0

    def phase(name: str, end: float | None) -> None:
        nonlocal previous
        if end is None:
            return
        if end < previous:
            warnings.append(f"Out of order phase {name}")
            return
        events.append(Milestone(name, "boot-phases.json", round(end, 2), duration_ms=round(end - previous, 2)))
        previous = end

    phase("prepare_stage", phases.get("prepare_stage_ms"))
    start = phases.get("services_start_ms", previous)
    batch = phases.get("darlingserver_ready_ms", phases.get("load_parent_ms"))
    if batch is not None:
        phase("darlingserver_ready", start + batch)
    waits = data.get("host_services_ms", {})
    if isinstance(waits, dict):
        base = phases.get("service_wait_start_ms", previous)
        for service, wait in waits.items():
            if (ms := number(wait)) is not None:
                events.append(Milestone(f"{service} ready", "host_services_ms", round(base + ms, 2)))
    if "host_services_ms" in phases:
        phase("host_services", start + phases["host_services_ms"])
    launch = phases.get("total_in_container_launch_ms")
    duration = phases.get("register_and_import_ui_ms", phases.get("import_ui_ms"))
    if launch is None and duration is not None:
        launch = previous + duration
    phase("total_in_container_launch", launch)
    # Migration and database writes overlap rendering and do not partition its duration.
    for name in ("migration_seen", "ls_store_mtime", "ls_system_store_mtime"):
        if name + "_ms" in phases:
            events.append(Milestone(name, "boot-phases.json", phases[name + "_ms"]))
    for name in HOME_MILESTONES:
        phase(name, phases.get(name + "_ms"))
    if raw.get("deferred_rc", 0) != 0:
        warnings.append(f"Deferred job bootstrap failed (rc={raw['deferred_rc']})")
    if "deferred_done_ms" in phases:
        phase("deferred_jobs", phases["deferred_done_ms"])
    elif "deferred_jobs_ms" in phases and "home_ready_ms" in phases:
        phase("deferred_jobs", phases["home_ready_ms"] + phases["deferred_jobs_ms"])
    return events


def timestamp(line: str, data: dict[str, Any]) -> tuple[float | None, float | None]:
    """Return elapsed and wall milliseconds. Never use a PID or catalog epoch as a clock."""
    if match := OFFSET.search(line):
        unit, raw = match.groups()
        value = number(float(raw))
        if value is None:
            return None, None
        if unit in ("elapsed_ms", "t_ms"):
            return value, None
        base = number(data.get("boot_start_monotonic_ms"))
        delta = value / (1e6 if unit == "mono_ns" else 1) - (base or 0)
        return (round(delta, 3) if base is not None and delta >= 0 else None), None
    if match := ISO.match(line):
        try:
            wall = datetime.fromisoformat(match[1]).timestamp() * 1000
        except (ValueError, OverflowError, OSError):
            return None, None
    elif match := LOCAL.match(line):
        zone = data.get("host_tz")
        if not isinstance(zone, str):
            return None, None
        try:
            local = datetime.fromisoformat(match[1]).replace(tzinfo=ZoneInfo(zone))
            # A local timestamp in a clock change cannot identify a unique instant.
            if local.utcoffset() != local.replace(fold=1).utcoffset():
                return None, None
            wall = local.timestamp() * 1000
        except (ValueError, OverflowError, OSError, ZoneInfoNotFoundError):
            return None, None
    elif match := STAMP.match(line):
        raw, unit = match.groups()
        value = float(raw)
        if unit or value < 1e9:
            return (value if unit == "ms" else value * 1000), None
        wall = value if value >= 1e12 else value * 1000
    else:
        return None, None
    start = number(data.get("boot_start_unix_ms"))
    elapsed = round(wall - start, 3) if start is not None and wall >= start else None
    return elapsed, round(wall, 3)


def marker(line: str, path: Path) -> str | None:
    if "Initialized Simulator HID System Manager" in line:
        return "backboardd HID initialized"
    if "Reaping snapshots for reasons: language change" in line:
        return "PosterBoard discarding snapshots (language change)"
    if "[Migration] Data store migration not needed" in line:
        return "PosterBoard migration skipped"
    if "Dynamic descriptors have exceeded expiration interval" in line:
        return "PosterBoard dynamic descriptors expired"
    if "Error obtaining remote object proxy" in line and "com.apple.localizationswitcherd" in line:
        return "localizationswitcherd lookup failed"
    if "Reloading extension:" in line and "do not match current locale token: nil" in line:
        return "widget descriptor reload (missing locale token)"
    if "#LSDatabaseBuilder Seeding database" in line:
        return "LaunchServices seeding started"
    if "posting LSNotificationDatabaseSeedingComplete" in line:
        return "LaunchServices seeding complete"
    if "[SystemShell] checkIn(first): (waits for migration:" in line:
        return "SpringBoard first check-in started"
    if "[SystemShell] checkIn(first): complete" in line:
        return "SpringBoard first check-in complete"
    if path.name == "dserver.log" and "a call threw (Attempt to suspend during inline call)" in line:
        return "Attempt to suspend during inline call"
    if "XSIM_SB_DYING" in line:
        return "SpringBoard exited"
    if match := LOAD.search(line):
        if re.search(r"\bvalid=(?:0|false)\b", line):
            return match[0] + " (invalid)"
        return match[0]
    if match := EXEC_EXPAND.search(line) or EXECUTABLE.search(line):
        name = Path(match[1].strip()).name
        return "launch " + name if name else None
    if match := LAUNCH.search(line):
        return "launch " + match[1]
    if "Runtime host initializer completed" in line:
        return path.stem + " initialized"
    if "SFB frame provenance" in line or "first frame" in line.lower():
        return path.stem + " first frame"
    if re.search(r"\bready\b", line, re.I) and not re.search(r"\bnot ready\b", line, re.I):
        return path.stem + " ready"
    return None


def log_events(path: Path, data: dict[str, Any], warnings: list[str]) -> list[Milestone]:
    seen: dict[str, Milestone] = {}
    try:
        with path.open("rb") as log:
            while chunk := log.readline(MAX_LOG_LINE):
                if len(chunk) == MAX_LOG_LINE and not chunk.endswith(b"\n"):
                    while chunk and not chunk.endswith(b"\n"):
                        chunk = log.readline(MAX_LOG_LINE)
                    continue
                line = chunk.decode(errors="replace")
                name = marker(line, path)
                if not name:
                    continue
                if name in seen:
                    seen[name].occurrences += 1
                elif len(seen) < MAX_EVENTS_PER_LOG:
                    seen[name] = Milestone(name, path.name, *timestamp(line, data))
                    if len(seen) == MAX_EVENTS_PER_LOG:
                        warnings.append(f"{path.name} reached the event limit")
    except OSError as exc:
        warnings.append(f"{path.name} unavailable ({exc})")
    return list(seen.values())


def frame_event(session: Path, data: dict[str, Any], warnings: list[str]) -> Milestone | None:
    """XSFR v1 stores the current slot, not a history of frame times."""
    paths = [session / "frames.shm", session / "sockets/frames.shm", session.parent / "sockets/frames.shm"]
    meta = session.parent / "session.json"
    if meta.is_file():
        directory = read_object(meta, warnings).get("socket_dir")
        if isinstance(directory, str) and directory:
            paths.insert(0, Path(directory) / "frames.shm")
    for path in paths:
        if not path.is_file():
            continue
        try:
            with path.open("rb") as file:
                header = file.read(64)
                stat = path.stat()
            magic, version, size, slots, cap, seq, slot, w, h, stride, fmt, length, _ = struct.unpack(
                "<4sIIIQQIIIIIQI", header
            )
            if (
                (magic, version, size) != (b"XSFR", 1, 64)
                or slot >= slots
                or not seq
                or not w
                or not h
                or stride < w * 4
                or length != stride * h
                or length > cap
                or size + slot * cap + length > stat.st_size
                or fmt not in (0x42475241, 0x52474241)
            ):
                raise ValueError("invalid or unpublished XSFR slot")
            wall = stat.st_mtime_ns / 1e6
            start = number(data.get("boot_start_unix_ms"))
            delta = round(wall - start, 3) if start is not None and wall >= start else None
            return Milestone(f"ring mtime (seq={seq}, {w}x{h})", path.name, delta, round(wall, 3))
        except (OSError, ValueError, struct.error) as exc:
            warnings.append(f"frames.shm unavailable ({exc})")
    return None


def migration_plugins(session: Path, data: dict[str, Any], events: list[Milestone]) -> list[dict[str, Any]]:
    """Read cold-boot guest timings. Plugin work can overlap the rendering phases."""
    phases = data.get("phases_ms")
    if not isinstance(phases, dict) or number(phases.get("migration_seen_ms")) is None:
        return []
    start = number(data.get("boot_start_unix_ms"))
    home = number(phases.get("home_ready_ms"))
    if start is None or home is None:
        return []
    path = session / "device/data/Library/Preferences/com.apple.migration.plist"
    limit = 1024 * 1024
    try:
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
            info = os.fstat(stream.fileno())
            elapsed = info.st_mtime_ns / 1_000_000 - start
            if not stat.S_ISREG(info.st_mode) or not 0 <= elapsed <= home or not 0 < info.st_size <= limit:
                return []
            contents = stream.read(limit + 1)
            if len(contents) != info.st_size:
                return []
            payload = plistlib.loads(contents)
    except (OSError, ValueError, OverflowError, ExpatError, plistlib.InvalidFileException):
        return []
    # The first version of this file can contain only the initial data disposition.
    if not isinstance(payload, dict) or not isinstance(payload.get("DMLastMigrationResults"), dict):
        return []
    results = payload.get("DMMigrationPluginResults")
    if not isinstance(results, dict):
        return []
    plugins = []
    for name, record in results.items():
        if not isinstance(name, str) or not re.fullmatch(r"[a-zA-Z0-9_.-]{1,256}", name):
            continue
        if not isinstance(record, dict):
            continue
        seconds = number(record.get("kDMMigrationPluginResultsDuration"))
        if seconds is not None and seconds * 1000 <= home:
            plugins.append({"name": name, "duration_ms": round(seconds * 1000, 2)})
    events.append(Milestone("migration_results_mtime", path.name, round(elapsed, 2)))
    return sorted(plugins, key=lambda item: (-item["duration_ms"], item["name"]))


def profile_session(session_dir: Path, *, boot_cli_ms: float | None = None) -> dict[str, Any]:
    if not session_dir.is_dir():
        raise ValueError(f"Missing session directory {session_dir}")
    warnings: list[str] = []
    data = read_object(session_dir / "boot-phases.json", warnings)
    events = phase_events(data, warnings)
    plugins = migration_plugins(session_dir, data, events)
    dserver = session_dir / "prefix/private/var/log/dserver.log"
    # Rootless containers can restrict traversal of prefix/. Let log_events report the failure.
    try:
        nested_log = dserver.is_file() and os.access(dserver, os.R_OK)
    except PermissionError:
        nested_log = False
    if not nested_log and (session_dir / "dserver.log").is_file():
        dserver = session_dir / "dserver.log"
    for path in (dserver, *sorted((session_dir / "logs").glob("*.log"))):
        events.extend(log_events(path, data, warnings))
    if frame := frame_event(session_dir, data, warnings):
        events.append(frame)
    events.sort(key=lambda e: (e.elapsed_ms if e.elapsed_ms is not None else math.inf, e.unix_ms or math.inf))
    repeated = sorted(
        (e for e in events if e.occurrences > 1),
        key=lambda e: (-e.occurrences, e.name, e.source),
    )
    phases = [e for e in events if e.duration_ms is not None]
    largest = sorted(phases, key=lambda e: e.duration_ms or 0, reverse=True)[:3]
    profile = data.get("boot_profile")
    raw = data.get("phases_ms")
    phases_ms = raw if isinstance(raw, dict) else {}
    # The host command and container have different start times. Never infer CLI latency from a frame.
    elapsed = {event.name: event.elapsed_ms for event in phases}
    if "home_ready" not in elapsed and any(event.name == "SpringBoard exited" for event in events):
        warnings.append("SpringBoard exited without a recorded Home readiness marker")
    return {
        "boot_profile": profile if isinstance(profile, str) else None,
        "boot_cli_ms": number(boot_cli_ms),
        "import_ui_ms": number(phases_ms.get("register_and_import_ui_ms", phases_ms.get("import_ui_ms"))),
        **{name + "_ms": elapsed.get(name) for name in HOME_MILESTONES},
        "milestones": [asdict(e) for e in events],
        "migration_plugins": plugins,
        "repeated_markers": [{"name": e.name, "source": e.source, "count": e.occurrences} for e in repeated],
        "largest_phases": [{"name": e.name, "duration_ms": e.duration_ms} for e in largest],
        "warnings": warnings,
    }


def format_table(report: dict[str, Any]) -> str:
    lines = [f"{'Elapsed ms':>12} {'Phase ms':>11}  {'Source':<22}  Milestone"]
    if report.get("import_ui_ms") is not None:
        lines.insert(0, f"UI import (included in launch)  {report['import_ui_ms']:.2f} ms")
    if report.get("boot_cli_ms") is not None:
        lines.insert(0, f"Host boot command  {report['boot_cli_ms']:.2f} ms")
    for event in report["milestones"]:
        elapsed, duration = event["elapsed_ms"], event["duration_ms"]
        when = f"{elapsed:.2f}" if elapsed is not None else "-"
        span = f"{duration:.2f}" if duration is not None else "-"
        wall = event["unix_ms"]
        suffix = f" (Unix {wall / 1000:.3f})" if elapsed is None and wall is not None else ""
        lines.append(f"{when:>12} {span:>11}  {event['source']:<22}  {event['name']}{suffix}")
    if report["largest_phases"]:
        parts = [f"{p['name']} {p['duration_ms']:.2f} ms" for p in report["largest_phases"]]
        lines.append("Largest phases  " + ", ".join(parts))
    if plugins := report.get("migration_plugins"):
        parts = [f"{p['name']} {p['duration_ms']:.2f} ms" for p in plugins[:3]]
        lines.append("Longest migration plugins  " + ", ".join(parts))
    if repeated := report.get("repeated_markers"):
        lines.append("Repeated markers")
        lines.extend(f"  {e['count']}x  {e['source']}  {e['name']}" for e in repeated)
    lines.extend(f"Warning  {warning}" for warning in report["warnings"])
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("session_dir_pos", nargs="?", type=Path, help="Session directory path")
    parser.add_argument("--session-dir", dest="session_dir_opt", type=Path, help="Session directory path")
    parser.add_argument("--boot-cli-ms", type=float, help="Separately measured host boot command duration in ms")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    if (
        args.session_dir_pos is not None
        and args.session_dir_opt is not None
        and args.session_dir_pos.resolve() != args.session_dir_opt.resolve()
    ):
        parser.error("Conflicting session directories supplied")
    session_dir = args.session_dir_opt or args.session_dir_pos
    if session_dir is None:
        parser.error("Supply a session directory or --session-dir")
    try:
        if args.boot_cli_ms is not None and number(args.boot_cli_ms) is None:
            parser.error("Invalid host boot duration")
        report = profile_session(session_dir, boot_cli_ms=args.boot_cli_ms)
    except (ValueError, OSError) as exc:
        print(exc, file=sys.stderr)
        return 1
    print(json.dumps(report, indent=2, allow_nan=False) if args.json else format_table(report))
    return 0 if report["milestones"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
