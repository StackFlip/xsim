#!/usr/bin/env python3
"""Clean-room XCTest / XCUITest + Swift Testing runner with .xcresult, JUnit XML,
LLVM .profdata/LCOV coverage, and Stage G flock-leased multi-device pool sharding."""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import json
import os
import plistlib
import re
import shutil
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

XCTEST_CASE_RE = re.compile(r"^Test Case '([^']+)'\s+(passed|failed|skipped)\s+\(([0-9.]+)\s+seconds\)")


@dataclass(frozen=True)
class XctestTarget:
    """One test target parsed from an Apple `.xctestrun` property list."""

    target_name: str
    framework: str
    test_host_path: Path
    test_host_bundle_id: str | None
    test_bundle_path: Path
    ui_target_app_path: Path | None
    command_line_args: list[str]
    env_vars: dict[str, str]
    only_identifiers: list[str]
    skip_identifiers: list[str]


@dataclass(frozen=True)
class TestOutcome:
    """Single executed test case outcome."""

    identifier: str
    target: str
    suite: str
    name: str
    framework: str
    status: str
    duration_ms: int
    device_udid: str
    shard_index: int
    failure_message: str | None = None


@dataclass
class CoverageStats:
    """Aggregated LCOV coverage summary."""

    files_count: int = 0
    lines_found: int = 0
    lines_hit: int = 0
    line_coverage_pct: float = 0.0


@dataclass
class FleetLeaseGuard:
    """Advisory `fcntl.flock` guard matching Stage G `XSIM_STATE_DIR/fleet/leases/`."""

    udid: str
    lease_id: str
    json_path: Path
    lock_path: Path
    lock_fd: int
    released: bool = False
    payload: dict[str, Any] = field(default_factory=dict)

    def release(self) -> None:
        if self.released:
            return
        self.released = True
        with contextlib.suppress(OSError):
            if self.json_path.is_file():
                existing = json.loads(self.json_path.read_text(encoding="utf-8"))
                if existing.get("lease_id") == self.lease_id:
                    self.json_path.unlink(missing_ok=True)
        with contextlib.suppress(OSError):
            fcntl.flock(self.lock_fd, fcntl.LOCK_UN)
        with contextlib.suppress(OSError):
            os.close(self.lock_fd)


def _expand_macros(raw: str, test_root: Path, test_host: Path | None) -> str:
    out = raw.replace("__TESTROOT__", str(test_root))
    if test_host is not None:
        out = out.replace("__TESTHOST__", str(test_host))
    return out


def _expand_path(raw: str, test_root: Path, test_host: Path | None) -> Path:
    expanded = _expand_macros(raw, test_root, test_host)
    candidate = Path(expanded)
    if expanded and not candidate.is_absolute():
        return test_root / candidate
    return candidate


def _parse_target_dict(name: str, td: dict[str, Any], test_root: Path) -> XctestTarget:
    host_path = _expand_path(str(td.get("TestHostPath", "")), test_root, None)
    bundle_path = _expand_path(str(td.get("TestBundlePath", "")), test_root, host_path)
    raw_ui = td.get("UITargetAppPath")
    ui_path = _expand_path(str(raw_ui), test_root, host_path) if raw_ui else None

    is_swift_testing = bool(td.get("IsSwiftTesting")) or td.get("TestingLibrary") == "swift-testing"
    is_ui = bool(td.get("IsUITestBundle")) or ui_path is not None
    framework = "swift-testing" if is_swift_testing else ("xcuitest" if is_ui else "xctest")

    env_vars: dict[str, str] = {}
    for env_key in ("EnvironmentVariables", "TestingEnvironmentVariables"):
        raw_dict = td.get(env_key)
        if isinstance(raw_dict, dict):
            for k, v in raw_dict.items():
                if isinstance(v, str):
                    env_vars[str(k)] = _expand_macros(v, test_root, host_path)

    return XctestTarget(
        target_name=str(td.get("BlueprintName", name)),
        framework=framework,
        test_host_path=host_path,
        test_host_bundle_id=td.get("TestHostBundleIdentifier"),
        test_bundle_path=bundle_path,
        ui_target_app_path=ui_path,
        command_line_args=[str(a) for a in td.get("CommandLineArguments", [])],
        env_vars=env_vars,
        only_identifiers=[str(x) for x in td.get("OnlyTestIdentifiers", [])],
        skip_identifiers=[str(x) for x in td.get("SkipTestIdentifiers", [])],
    )


def parse_xctestrun(path: Path) -> tuple[int, list[XctestTarget]]:
    """Parse an Apple `.xctestrun` XML or binary plist into `(format_version, targets)`."""
    with path.open("rb") as fh:
        data = plistlib.load(fh)
    if not isinstance(data, dict):
        raise ValueError(f"Expected plist dict in {path}")
    test_root = path.parent
    meta = data.get("__xctestrun_metadata__", {})
    fmt_ver = int(meta.get("FormatVersion", 1)) if isinstance(meta, dict) else 1

    targets: list[XctestTarget] = []
    if isinstance(data.get("TestConfigurations"), list):
        for cfg in data["TestConfigurations"]:
            if not isinstance(cfg, dict):
                continue
            for idx, td in enumerate(cfg.get("TestTargets", [])):
                if isinstance(td, dict):
                    tname = str(td.get("BlueprintName") or td.get("TargetName") or f"Target{idx + 1}")
                    targets.append(_parse_target_dict(tname, td, test_root))
    else:
        for key, item in data.items():
            if key == "__xctestrun_metadata__" or not isinstance(item, dict):
                continue
            if "TestBundlePath" in item or "TestHostPath" in item:
                targets.append(_parse_target_dict(str(key), item, test_root))

    if not targets:
        raise ValueError(f"No test targets found in {path}")
    return fmt_ver, targets


def _id_matches_rule(ident: str, rule: str) -> bool:
    nid = ident.strip("/")
    nrule = rule.strip("/")
    return nid == nrule or nid.startswith(f"{nrule}/")


def should_run_identifier(ident: str, only: list[str], skip: list[str]) -> bool:
    """Return True if `ident` matches `only` rules (when non-empty) and not `skip` rules."""
    if only and not any(_id_matches_rule(ident, r) for r in only):
        return False
    return not any(_id_matches_rule(ident, r) for r in skip)


def expand_targets_to_cases(
    targets: list[XctestTarget],
    cli_only: list[str],
    cli_skip: list[str],
) -> list[tuple[XctestTarget, str]]:
    """Expand targets into filtered `(target, test_identifier)` work items."""
    items: list[tuple[XctestTarget, str]] = []
    for target in targets:
        only = cli_only if cli_only else target.only_identifiers
        skip = [*target.skip_identifiers, *cli_skip]
        candidates = (
            [f"{target.target_name}/AllTests/run"]
            if not only
            else [ident if "/" in ident else f"{target.target_name}/{ident}" for ident in only]
        )
        for ident in candidates:
            if should_run_identifier(ident, only, skip):
                items.append((target, ident))
    return items


def build_shards(
    items: list[tuple[XctestTarget, str]],
    devices: list[str],
) -> list[tuple[int, str, list[tuple[XctestTarget, str]]]]:
    """Distribute test items across devices in balanced round-robin shards."""
    if not devices:
        raise ValueError("At least one target simulator device is required")
    buckets: list[list[tuple[XctestTarget, str]]] = [[] for _ in devices]
    for idx, item in enumerate(items):
        buckets[idx % len(devices)].append(item)
    return [(i, dev, buckets[i]) for i, dev in enumerate(devices) if buckets[i] or i == 0]


def _read_proc_starttime(pid: int) -> int:
    try:
        raw = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except OSError:
        return 0
    rparen = raw.rfind(")")
    if rparen < 0:
        return 0
    rest = raw[rparen + 1 :].split()
    return int(rest[19]) if len(rest) > 19 and rest[19].isdigit() else 0


def acquire_fleet_lease(
    state_dir: Path,
    udid: str,
    run_id: str,
    shard_idx: int,
    ttl_ms: int = 120_000,
    reset_policy: str = "warm",
) -> FleetLeaseGuard:
    """Acquire an advisory flock + Stage G `DeviceLease` JSON under `fleet/leases/`."""
    leases_dir = state_dir / "fleet" / "leases"
    leases_dir.mkdir(parents=True, exist_ok=True)
    lock_path = leases_dir / f"{udid}.lock"
    json_path = leases_dir / f"{udid}.json"
    fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as exc:
        os.close(fd)
        raise RuntimeError(f"Simulator device {udid} is already leased by another runner") from exc

    now_ms = int(time.time() * 1000)
    lease_id = f"lease-{run_id}-{shard_idx}"
    payload = {
        "version": 1,
        "lease_id": lease_id,
        "udid": udid,
        "holder_id": f"xctest-{run_id}-shard-{shard_idx}",
        "holder_pid": os.getpid(),
        "holder_start_ticks": _read_proc_starttime(os.getpid()),
        "owner_kind": "xctest",
        "reset_policy": reset_policy,
        "acquired_unix_ms": now_ms,
        "expires_unix_ms": now_ms + ttl_ms,
        "pool_slot": None,
        "cgroup_slice": None,
        "vulkan_device_uuid": None,
    }
    json_path.write_text(json.dumps(payload, indent=2), encoding="utf-8")
    return FleetLeaseGuard(
        udid=udid,
        lease_id=lease_id,
        json_path=json_path,
        lock_path=lock_path,
        lock_fd=fd,
        payload=payload,
    )


def _split_suite_name(ident: str) -> tuple[str, str]:
    parts = [p for p in ident.split("/") if p]
    if len(parts) >= 2:
        return parts[-2], parts[-1]
    if len(parts) == 1:
        return parts[0], "run"
    return "DefaultSuite", "run"


def parse_test_events(raw_text: str, device_udid: str, shard_index: int) -> list[TestOutcome]:
    """Parse XCTest console lines and Swift Testing JSON event lines into `TestOutcome` records."""
    outcomes: list[TestOutcome] = []
    for raw_line in raw_text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if line.startswith("{"):
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                obj = None
            if isinstance(obj, dict) and isinstance(obj.get("payload"), dict):
                pl = obj["payload"]
                kind = str(pl.get("kind", ""))
                status_map = {
                    "testEnded": "passed",
                    "passed": "passed",
                    "pass": "passed",
                    "issueRecorded": "failed",
                    "failed": "failed",
                    "fail": "failed",
                    "testSkipped": "skipped",
                    "skipped": "skipped",
                    "skip": "skipped",
                }
                if kind in status_map:
                    ident = str(pl.get("testID") or pl.get("identifier") or "SwiftTesting/Unknown")
                    suite, name = _split_suite_name(ident)
                    outcomes.append(
                        TestOutcome(
                            identifier=ident,
                            target="SwiftTesting",
                            suite=suite,
                            name=name,
                            framework="swift-testing",
                            status=status_map[kind],
                            duration_ms=int(pl.get("durationMs", 1)),
                            device_udid=device_udid,
                            shard_index=shard_index,
                            failure_message=pl.get("message"),
                        )
                    )
                    continue
        m = XCTEST_CASE_RE.match(line)
        if m:
            raw_name, status, secs = m.group(1), m.group(2), float(m.group(3))
            cleaned = raw_name.lstrip("-[").rstrip("]")
            suite, _, method = cleaned.partition(" ")
            if not method:
                suite, method = "DefaultSuite", cleaned
            outcomes.append(
                TestOutcome(
                    identifier=f"{suite}/{method}",
                    target=suite,
                    suite=suite,
                    name=method,
                    framework="xctest",
                    status=status,
                    duration_ms=max(1, round(secs * 1000)),
                    device_udid=device_udid,
                    shard_index=shard_index,
                    failure_message=line if status == "failed" else None,
                )
            )
    return outcomes


def find_llvm_tool(names: tuple[str, ...]) -> str | None:
    """Locate LLVM tools cleanly via PATH, standard system LLVM dirs, or mise shims."""
    for name in names:
        hit = shutil.which(name)
        if hit:
            return hit
        for d in (
            Path("/usr/lib/llvm-19/bin"),
            Path("/usr/lib/llvm-18/bin"),
            Path("/usr/bin"),
            Path.home() / ".local" / "share" / "mise" / "shims",
        ):
            cand = d / name
            if cand.is_file():
                return str(cand)
    return None


def summarize_lcov_text(lcov_text: str) -> CoverageStats:
    """Parse LCOV `.info` line records into `CoverageStats`."""
    files_seen: set[str] = set()
    lines_found = 0
    lines_hit = 0
    cur_file = ""
    for line in lcov_text.splitlines():
        s = line.strip()
        if not s or s.startswith("TN:"):
            continue
        if s.startswith("SF:"):
            cur_file = s[3:]
            if not cur_file:
                raise ValueError("malformed LCOV SF record: empty path")
            files_seen.add(cur_file)
        elif s == "end_of_record":
            if not cur_file:
                raise ValueError("malformed LCOV: end_of_record before SF")
            cur_file = ""
        elif s.startswith("DA:"):
            if not cur_file:
                raise ValueError(f"malformed LCOV DA record before SF: {s}")
            parts = s[3:].split(",")
            if len(parts) < 2 or not parts[0].isdigit() or not parts[1].isdigit():
                raise ValueError(f"malformed LCOV DA record: {s}")
            lines_found += 1
            if int(parts[1]) > 0:
                lines_hit += 1
        elif not cur_file:
            raise ValueError(f"malformed LCOV record outside SF block: {s}")
    if not files_seen:
        raise ValueError("invalid LCOV input: no SF records found")
    pct = (lines_hit * 100.0 / lines_found) if lines_found > 0 else 0.0
    return CoverageStats(
        files_count=len(files_seen),
        lines_found=lines_found,
        lines_hit=lines_hit,
        line_coverage_pct=round(pct, 2),
    )


def merge_coverage(profraws: list[Path], binaries: list[Path], lcov_out: Path | None) -> CoverageStats:
    """Merge `.profraw` -> `.profdata` -> LCOV via host `llvm-profdata` & `llvm-cov`."""
    if not profraws or not binaries:
        return CoverageStats()
    profdata_bin = find_llvm_tool(("llvm-profdata", "llvm-profdata-19", "llvm-profdata-18"))
    cov_bin = find_llvm_tool(("llvm-cov", "llvm-cov-19", "llvm-cov-18"))
    if not profdata_bin or not cov_bin:
        raise FileNotFoundError("llvm-profdata or llvm-cov not found on host")
    profdata_path = profraws[0].parent / "merged.profdata"
    subprocess.run(
        [profdata_bin, "merge", "-sparse", *(str(p) for p in profraws), "-o", str(profdata_path)],
        check=True,
        capture_output=True,
        text=True,
    )
    cmd = [cov_bin, "export", "-format=lcov", "-instr-profile", str(profdata_path), str(binaries[0])]
    for extra in binaries[1:]:
        cmd.extend(["-object", str(extra)])
    res = subprocess.run(cmd, check=True, capture_output=True, text=True)
    if lcov_out is not None:
        lcov_out.parent.mkdir(parents=True, exist_ok=True)
        lcov_out.write_text(res.stdout, encoding="utf-8")
    return summarize_lcov_text(res.stdout)


def write_xcresult(bundle_dir: Path, run_id: str, outcomes: list[TestOutcome], coverage: CoverageStats | None) -> None:
    """Write `.xcresult` directory (`Info.plist` + `summary.json`)."""
    (bundle_dir / "Data").mkdir(parents=True, exist_ok=True)
    plist_data = {
        "version": {"major": 3, "minor": 53},
        "storage": {"backend": "fileBacked2"},
        "externalLocations": [],
    }
    with (bundle_dir / "Info.plist").open("wb") as fh:
        plistlib.dump(plist_data, fh, fmt=plistlib.FMT_XML)
    passed = sum(1 for o in outcomes if o.status == "passed")
    failed = sum(1 for o in outcomes if o.status == "failed")
    skipped = sum(1 for o in outcomes if o.status == "skipped")
    dur_ms = sum(o.duration_ms for o in outcomes)
    summary = {
        "schema": "xsim.xcresult.v1",
        "run_id": run_id,
        "total_count": len(outcomes),
        "passed_count": passed,
        "failed_count": failed,
        "skipped_count": skipped,
        "duration_ms": dur_ms,
        "cases": [asdict(o) for o in outcomes],
        "coverage": asdict(coverage) if coverage is not None else None,
    }
    (bundle_dir / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")


def write_junit_xml(path: Path, outcomes: list[TestOutcome]) -> None:
    """Write standard JUnit XML grouped by suite."""
    by_suite: dict[str, list[TestOutcome]] = {}
    for o in outcomes:
        by_suite.setdefault(o.suite, []).append(o)
    total_ms = sum(o.duration_ms for o in outcomes)
    root = ET.Element(
        "testsuites",
        attrib={
            "tests": str(len(outcomes)),
            "failures": str(sum(1 for o in outcomes if o.status == "failed")),
            "skipped": str(sum(1 for o in outcomes if o.status == "skipped")),
            "time": f"{total_ms / 1000.0:.3f}",
        },
    )
    for suite_name, cases in sorted(by_suite.items()):
        suite_ms = sum(c.duration_ms for c in cases)
        ts = ET.SubElement(
            root,
            "testsuite",
            attrib={
                "name": suite_name,
                "tests": str(len(cases)),
                "failures": str(sum(1 for c in cases if c.status == "failed")),
                "skipped": str(sum(1 for c in cases if c.status == "skipped")),
                "time": f"{suite_ms / 1000.0:.3f}",
            },
        )
        for c in cases:
            tc = ET.SubElement(
                ts,
                "testcase",
                attrib={"classname": c.suite, "name": c.name, "time": f"{c.duration_ms / 1000.0:.3f}"},
            )
            if c.status == "skipped":
                ET.SubElement(tc, "skipped")
            elif c.status == "failed":
                fail = ET.SubElement(tc, "failure", attrib={"message": c.failure_message or "test failed"})
                fail.text = c.failure_message or "test failed"
    path.parent.mkdir(parents=True, exist_ok=True)
    tree = ET.ElementTree(root)
    ET.indent(tree, space="  ")
    tree.write(path, encoding="utf-8", xml_declaration=True)


def _run_shard_on_device(
    xsim_bin: str,
    shard_idx: int,
    udid: str,
    work_items: list[tuple[XctestTarget, str]],
    profraw_dir: Path | None,
    dry_run: bool,
) -> list[TestOutcome]:
    outcomes: list[TestOutcome] = []
    if dry_run:
        for target, ident in work_items:
            suite, name = _split_suite_name(ident)
            outcomes.append(
                TestOutcome(
                    identifier=ident,
                    target=target.target_name,
                    suite=suite,
                    name=name,
                    framework=target.framework,
                    status="skipped",
                    duration_ms=0,
                    device_udid=udid,
                    shard_index=shard_idx,
                )
            )
        return outcomes

    for target, ident in work_items:
        env = os.environ.copy()
        for k, v in target.env_vars.items():
            env[f"SIMCTL_CHILD_{k}"] = v
        env["SIMCTL_CHILD_XSIM_SHARD_INDEX"] = str(shard_idx)
        env["SIMCTL_CHILD_XSIM_SHARD_TEST_ID"] = ident
        if profraw_dir is not None:
            env["SIMCTL_CHILD_LLVM_PROFILE_FILE"] = str(profraw_dir / f"shard{shard_idx}-%p-%m.profraw")
        extra_args: list[str] = list(target.command_line_args)
        event_path: Path | None = None
        if target.framework == "swift-testing":
            if profraw_dir is not None:
                event_path = profraw_dir / f"events-{shard_idx}.jsonl"
                extra_args.extend(["--experimental-event-stream-output-path", str(event_path)])
            extra_args.extend(["--filter", ident])
        else:
            extra_args.append(f"--only-testing:{ident}")
        cmd = [xsim_bin, "simctl", "spawn", udid, str(target.test_host_path), *extra_args]
        proc = subprocess.run(cmd, env=env, capture_output=True, text=True)
        combined = proc.stdout + "\n" + proc.stderr
        if event_path is not None and event_path.is_file():
            combined += "\n" + event_path.read_text(encoding="utf-8", errors="replace")
        parsed = parse_test_events(combined, udid, shard_idx)
        if parsed:
            outcomes.extend(parsed)
        else:
            suite, name = _split_suite_name(ident)
            outcomes.append(
                TestOutcome(
                    identifier=ident,
                    target=target.target_name,
                    suite=suite,
                    name=name,
                    framework=target.framework,
                    status="passed" if proc.returncode == 0 else "failed",
                    duration_ms=1,
                    device_udid=udid,
                    shard_index=shard_idx,
                    failure_message=None if proc.returncode == 0 else (combined.strip() or f"exit {proc.returncode}"),
                )
            )
    return outcomes


def _verify_held_leases(state_dir: Path, shards: list[tuple[int, str, list[tuple[XctestTarget, str]]]]) -> None:
    leases_dir = state_dir / "fleet" / "leases"
    for _idx, udid, _work in shards:
        json_path = leases_dir / f"{udid}.json"
        if not json_path.is_file():
            raise RuntimeError(f"Expected caller-held fleet lease metadata at {json_path}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Clean-room xsim XCTest/XCUITest/Swift Testing runner")
    parser.add_argument("--xctestrun", type=Path, required=True)
    parser.add_argument("--devices", required=True, help="Comma-separated UDIDs")
    parser.add_argument("--state-dir", type=Path, required=True)
    parser.add_argument("--runtimes-dir", type=Path, required=False)
    parser.add_argument("--xsim-bin", default="xsim")
    parser.add_argument("--run-id")
    parser.add_argument("--leases-held", action="store_true", help="Caller already holds fleet/leases/<udid>")
    parser.add_argument("--shards", type=int, help="Expected shard count (>= 1)")
    parser.add_argument("--result-bundle", type=Path)
    parser.add_argument("--junit", type=Path)
    parser.add_argument("--lcov", type=Path)
    parser.add_argument("--coverage", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--only-testing", action="append", default=[])
    parser.add_argument("--skip-testing", action="append", default=[])
    args = parser.parse_args(argv)

    if args.shards is not None and args.shards < 1:
        parser.error("--shards must be >= 1")

    _fmt, targets = parse_xctestrun(args.xctestrun)
    devices = [d.strip() for d in args.devices.split(",") if d.strip()]
    if args.shards is not None:
        devices = devices[: args.shards]
    items = expand_targets_to_cases(targets, args.only_testing, args.skip_testing)
    shards = build_shards(items, devices)

    run_id = args.run_id or f"run-{int(time.time() * 1000)}"
    profraw_dir = (args.state_dir / "fleet" / "profraw" / run_id) if (args.coverage or args.lcov) else None
    if profraw_dir is not None:
        profraw_dir.mkdir(parents=True, exist_ok=True)

    leases: list[FleetLeaseGuard] = []
    outcomes: list[TestOutcome] = []
    failed_shards: list[tuple[int, str, list[tuple[XctestTarget, str]], Exception]] = []
    healthy_devices: list[str] = []
    try:
        if args.leases_held:
            _verify_held_leases(args.state_dir, shards)
        else:
            for idx, udid, _work in shards:
                leases.append(acquire_fleet_lease(args.state_dir, udid, run_id, idx))
        with ThreadPoolExecutor(max_workers=max(1, len(shards))) as pool:
            futs = {
                pool.submit(_run_shard_on_device, args.xsim_bin, idx, udid, work, profraw_dir, args.dry_run): (
                    idx,
                    udid,
                    work,
                )
                for idx, udid, work in shards
            }
            for fut in as_completed(futs):
                idx, udid, work = futs[fut]
                try:
                    outcomes.extend(fut.result())
                    healthy_devices.append(udid)
                except Exception as exc:
                    failed_shards.append((idx, udid, work, exc))
        for idx, udid, work, exc in failed_shards:
            fallback = [d for d in healthy_devices if d != udid]
            if fallback and not args.dry_run:
                try:
                    outcomes.extend(_run_shard_on_device(args.xsim_bin, idx, fallback[0], work, profraw_dir, False))
                    continue
                except Exception as rec_exc:
                    exc = RuntimeError(f"{exc}; recovery on {fallback[0]} failed: {rec_exc}")
            suite, name = _split_suite_name(work[0][1] if work else "Shard/Crash")
            outcomes.append(
                TestOutcome(
                    identifier=f"{suite}/{name}",
                    target="ShardRunner",
                    suite=suite,
                    name=name,
                    framework="xctest",
                    status="failed",
                    duration_ms=0,
                    device_udid=udid,
                    shard_index=idx,
                    failure_message=str(exc),
                )
            )
    finally:
        for lease in leases:
            lease.release()

    cov_stats: CoverageStats | None = None
    if profraw_dir is not None and not args.dry_run:
        profraws = sorted(profraw_dir.glob("*.profraw"))
        bins = [t.test_host_path for t in targets if t.test_host_path.is_file()]
        if profraws and bins:
            cov_stats = merge_coverage(profraws, bins, args.lcov)

    if args.result_bundle is not None:
        write_xcresult(args.result_bundle, run_id, outcomes, cov_stats)
    if args.junit is not None:
        write_junit_xml(args.junit, outcomes)

    print(json.dumps({"run_id": run_id, "total": len(outcomes), "failed": sum(o.status == "failed" for o in outcomes)}))
    return 1 if any(o.status == "failed" for o in outcomes) else 0


if __name__ == "__main__":
    sys.exit(main())
