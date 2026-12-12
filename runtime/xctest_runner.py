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
import tempfile
import time
import uuid
import xml.etree.ElementTree as ET
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import asdict, dataclass, field, replace
from pathlib import Path
from typing import Any

XCTEST_CASE_RE = re.compile(r"^Test Case '([^']+)'\s+(passed|failed|skipped)\s+\(([0-9]+(?:\.[0-9]+)?)\s+seconds\)")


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


GUEST_TMP = Path("/Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp")
TOOLS = GUEST_TMP / "xsim-devtools"
TESTS = GUEST_TMP / "xsim-tests"
PLATFORM = Path("Platforms/iPhoneSimulator.platform/Developer")
ZERO_EVENTS = "zero test events emitted; refusing silent pass"


@dataclass(frozen=True)
class SimulatorDevtools:
    runner: Path
    frameworks: list[Path]
    libraries: list[Path]


def _developer_paths(root: Path) -> list[Path]:
    if root.suffix == ".sdk":
        root = root.parent.parent
    return [
        root,
        root / "Developer",
        root / PLATFORM,
        root / "Developer" / PLATFORM,
        root / "Contents/Developer" / PLATFORM,
        root / "Xcode.app/Contents/Developer" / PLATFORM,
        root / "darwin.artifactbundle/Developer" / PLATFORM,
    ]


def discover_simulator_devtools(sdk_root: Path | None = None) -> SimulatorDevtools:
    """Select a single simulator platform, allowing the sibling Xcode runner in Swift SDK bundles."""
    roots = [Path(os.environ[key]) for key in ("XSIM_IOS_SDK_ROOT", "XSIM_APPLE_STORE") if os.getenv(key)]
    roots.append(Path.home() / ".swiftpm/swift-sdks/darwin.artifactbundle")
    if sdk_root is not None:
        roots = [sdk_root]
    for root in roots:
        for dev in _developer_paths(root.absolute()):
            public = dev / "Library/Frameworks"
            if not (public / "XCTest.framework").is_dir():
                continue
            private = dev / "Library/PrivateFrameworks"
            frameworks = [public / f"{name}.framework" for name in ("XCTest", "XCUIAutomation", "Testing")]
            frameworks.extend(sorted(public.glob("_Testing_*.framework")))
            frameworks.extend(
                private / f"{name}.framework"
                for name in ("XCTestCore", "XCTAutomationSupport", "XCTestSupport", "XCUnit", "ResultDataPublisher")
            )
            libs = [
                dev / "usr/lib" / name
                for name in ("libXCTestBundleInject.dylib", "libXCTestSwiftSupport.dylib", "lib_TestingInterop.dylib")
            ]
            for framework in frameworks:
                if not framework.is_dir():
                    raise FileNotFoundError(f"Missing Apple framework {framework}")
            for lib in libs:
                if not lib.is_file():
                    raise FileNotFoundError(f"Missing Apple support library {lib}")
            platforms = [dev]
            if len(dev.parents) >= 4:
                platforms.append(dev.parents[3] / "Xcode.app/Contents/Developer" / PLATFORM)
            for platform in platforms:
                for rel in ("Library/Xcode/Agents/xctest", "usr/bin/xctest"):
                    if (platform / rel).is_file():
                        return SimulatorDevtools(platform / rel, frameworks, libs)
            raise FileNotFoundError(f"Missing Apple xctest runner for {dev}")
    raise FileNotFoundError(f"Missing Apple iPhoneSimulator XCTest.framework under {roots}. Specify --sdk-root")


def xctest_configuration(
    module: str, bundle: Path, only: list[str], skip: list[str], ui_app: Path | None = None, ui_id: str | None = None
) -> bytes:
    """Encode the Foundation keyed object graph used by the injected XCTest bundle."""
    config: dict[str, Any] = {}
    objects: list[Any] = ["$null", config]

    def add(value: Any) -> plistlib.UID:
        objects.append(value)
        return plistlib.UID(len(objects) - 1)

    def instance(name: str, fields: dict[str, Any]) -> plistlib.UID:
        cls = add({"$classname": name, "$classes": [name, "NSObject"]})
        return add({"$class": cls, **fields})

    def identifiers(values: list[str]) -> plistlib.UID:
        return instance("NSSet", {"NS.objects": [add(v) for v in values]}) if values else plistlib.UID(0)

    config.update(
        {
            "$class": add({"$classname": "XCTestConfiguration", "$classes": ["XCTestConfiguration", "NSObject"]}),
            "productModuleName": add(module),
            "testBundleURL": instance("NSURL", {"NS.base": plistlib.UID(0), "NS.relative": add(bundle.as_uri())}),
            "testsToRun": identifiers(only),
            "testsToSkip": identifiers(skip),
            "sessionIdentifier": instance("NSUUID", {"NS.uuidbytes": uuid.uuid4().bytes}),
            "treatMissingBaselinesAsFailures": False,
            "reportResultsToIDE": False,
            "disablePerformanceMetrics": False,
        }
    )
    if ui_app:
        config["initializeForUITesting"] = True
        config["targetApplicationPath"] = add(str(ui_app))
        if ui_id:
            config["targetApplicationBundleID"] = add(ui_id)
    return plistlib.dumps(
        {"$archiver": "NSKeyedArchiver", "$version": 100000, "$top": {"root": plistlib.UID(1)}, "$objects": objects},
        fmt=plistlib.FMT_BINARY,
    )


# Only remove directories created by this invocation. Pass paths as positional arguments.
_STAGE = """
set -eu
tmp=$1; engine=$2; shift 2
test ! -L "$tmp" || exit 1
mkdir -p -- "$tmp"
dev=$tmp/xsim-devtools
tests=$tmp/xsim-tests
mkdir -- "$dev"
trap 'rm -rf -- "$dev"' EXIT
mkdir -- "$tests"
trap 'rm -rf -- "$dev" "$tests"' EXIT
mkdir -p "$dev/Frameworks" "$dev/usr/lib" "$tests/output"
while [ "$#" -gt 0 ]; do
    cp -aH -- "$1" "$tmp/$2"
    shift 2
done
chmod -R a+rX "$dev" "$tests"
chmod 755 "$dev/xctest"
chmod 1777 "$tests/output"
if [ "$engine" = podman ]; then chown -R 1000:1000 "$dev" "$tests"; fi
trap - EXIT
"""


def _device_shell(engine: str, script: str, *args: str | Path) -> None:
    prefix = ["podman", "unshare"] if engine == "podman" else []
    proc = subprocess.run([*prefix, "sh", "-c", script, "_", *args], capture_output=True, text=True)
    if proc.returncode:
        raise RuntimeError(f"{engine} test staging failed ({proc.returncode}): {proc.stderr.strip()}")


def _info(bundle: Path, key: str) -> str:
    with (bundle / "Info.plist").open("rb") as fh:
        value = plistlib.load(fh).get(key)
    if not isinstance(value, str) or not value or "/" in value or value in (".", ".."):
        raise ValueError(f"Missing or invalid {key} in {bundle}/Info.plist")
    return value


def _guest_command(
    target: XctestTarget, ident: str, dev: SimulatorDevtools, work: Path, env: dict[str, str]
) -> tuple[list[str], list[str | Path]]:
    bundle, host = target.test_bundle_path, target.test_host_path
    if bundle.suffix != ".xctest" or not bundle.is_dir():
        raise FileNotFoundError(f"Missing .xctest bundle {bundle}")
    copies: list[tuple[Path, Path]] = [(dev.runner, TOOLS / "xctest")]
    copies.extend((fw, TOOLS / "Frameworks" / fw.name) for fw in dev.frameworks)
    copies.extend((lib, TOOLS / "usr/lib" / lib.name) for lib in dev.libraries)
    guest_bundle = TESTS / bundle.name
    def _strip_target_prefix(raw_id: str) -> str:
        prefix = f"{target.target_name}/"
        if not raw_id.startswith(prefix):
            return raw_id
        rest = raw_id[len(prefix) :]
        return rest if ("/" in rest or not rest.startswith("test")) else raw_id

    only = (
        []
        if ident in (target.target_name, f"{target.target_name}/AllTests/run")
        else [_strip_target_prefix(ident)]
    )
    skip = [_strip_target_prefix(s) for s in target.skip_identifiers]
    hosted = host.suffix == ".app"
    guest_host = TESTS / host.name if hosted else TOOLS / "xctest"
    args = list(target.command_line_args)
    if hosted:
        binary = guest_host / _info(host, "CFBundleExecutable")
        copies.append((host, guest_host))
        if bundle.is_relative_to(host):
            guest_bundle = guest_host / bundle.relative_to(host)
        else:
            copies.append((bundle, guest_bundle))
        ui_app = target.ui_target_app_path
        ui_guest, ui_id = None, None
        if ui_app:
            ui_guest, ui_id = TESTS / ui_app.name, _info(ui_app, "CFBundleIdentifier")
            copies.append((ui_app, ui_guest))
        config = work / "session.xctestconfiguration"
        config.write_bytes(xctest_configuration(target.target_name, guest_bundle, only, skip, ui_guest, ui_id))
        copies.append((config, TESTS / config.name))
        env.update(
            SIMCTL_CHILD_XCTestConfigurationFilePath=str(TESTS / config.name),
            SIMCTL_CHILD_XCInjectBundleInto=str(binary),
            SIMCTL_CHILD_DYLD_INSERT_LIBRARIES=str(TOOLS / "usr/lib/libXCTestBundleInject.dylib"),
        )
    else:
        binary = guest_host
        copies.append((bundle, guest_bundle))
        if only:
            args.extend(["-XCTest", only[0]])
        if skip:
            args.extend(["-XCTestSkip", ",".join(skip)])
    if target.framework == "swift-testing":
        args.extend(["--experimental-event-stream-output", str(TESTS / "output/events.jsonl")])
    if not hosted:
        args.append(str(guest_bundle))
    for key, value in target.env_vars.items():
        if not hosted or key not in ("XCTestConfigurationFilePath", "XCInjectBundleInto", "DYLD_INSERT_LIBRARIES"):
            env[f"SIMCTL_CHILD_{key}"] = _expand_macros(value, TESTS, guest_host)
    for key, path in (("DYLD_FRAMEWORK_PATH", TOOLS / "Frameworks"), ("DYLD_LIBRARY_PATH", TOOLS / "usr/lib")):
        child = f"SIMCTL_CHILD_{key}"
        env[child] = os.pathsep.join(filter(None, [str(path), env.get(child)]))
    return [str(binary), *args], [item for src, dst in copies for item in (src, dst.relative_to(GUEST_TMP))]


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
                    env_vars[str(k)] = v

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


def parse_xctestrun(path: Path, *, guest: bool = False) -> tuple[int, list[XctestTarget]]:
    """Parse an Apple `.xctestrun` XML or binary plist into `(format_version, targets)`."""
    if path.is_dir() and path.suffix == ".xctest":
        return 1, [_parse_target_dict(path.stem, {"TestBundlePath": str(path.absolute())}, path.absolute().parent)]
    with path.open("rb") as fh:
        data = plistlib.load(fh)
    if not isinstance(data, dict):
        raise ValueError(f"Expected plist dict in {path}")
    test_root = path.absolute().parent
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
    if not guest:
        for target in targets:
            for key, value in target.env_vars.items():
                target.env_vars[key] = _expand_macros(value, test_root, target.test_host_path)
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
        candidates = only or [f"{target.target_name}/AllTests/run"]
        target = replace(target, skip_identifiers=skip)
        for ident in candidates:
            if cli_only and any(ident.split("/")[0] == t.target_name != target.target_name for t in targets):
                continue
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


SWIFT_LINE = re.compile(
    r"^[✔✘◇]\s+Test (.+?) (passed|failed|skipped)(?: after ([0-9]+(?:\.[0-9]+)?) seconds?)?(?:[ .:]|$)"
)
SWIFT_STATUS = {
    "testCaseEnded": "passed",
    "caseEnded": "passed",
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


def _swift_event(line: str, suites: set[str]) -> tuple[str, str, int, str | None] | None:
    if match := SWIFT_LINE.match(line):
        return match[1], match[2], round(float(match[3] or 0) * 1000), line if match[2] == "failed" else None
    if not line.startswith("{"):
        return None
    try:
        obj = json.loads(line)
    except json.JSONDecodeError:
        return None
    if not isinstance(obj, dict) or not isinstance(pl := obj.get("payload"), dict):
        return None
    if obj.get("kind") == "test" and pl.get("kind") == "suite":
        suites.add(str(pl.get("id")))
    if obj.get("kind", "event") != "event":
        return None
    kind = str(pl.get("kind"))
    status = SWIFT_STATUS.get(kind)
    ident = pl.get("testID") or pl.get("identifier") or pl.get("testId") or pl.get("testCaseID")
    if isinstance(ident, dict):
        parts = ident.get("nameComponents")
        ident = "/".join(str(x) for x in parts) if isinstance(parts, list) else None
    if not status or ((not isinstance(ident, str) or not ident) and kind != "issueRecorded"):
        return None
    ident = str(ident or "SwiftTesting/Unknown")
    if ident in suites and status == "passed":
        return None
    if status == "passed" and (pl.get("status") == "failed" or pl.get("result") == "failed"):
        status = "failed"
    issue = pl.get("issue")
    msg = pl.get("message")
    if isinstance(issue, dict):
        msg = msg or issue.get("message") or issue.get("description")
    if not msg and isinstance(pl.get("messages"), list):
        msg = "\n".join(str(m.get("text", "")) for m in pl["messages"] if isinstance(m, dict))
    duration = pl.get("durationMs")
    return ident, status, duration if isinstance(duration, int) and duration >= 0 else 0, str(msg) if msg else None


def parse_test_events(raw_text: str, device_udid: str, shard_index: int) -> list[TestOutcome]:
    """Coalesce Swift issue/case/end records without allowing a later end to erase a failure."""
    outcomes: list[TestOutcome] = []
    swift: dict[str, int] = {}
    suites: set[str] = set()
    diagnostics: list[str] = []
    for raw_line in raw_text.splitlines():
        line = raw_line.strip()
        if ": error:" in line or "recorded an issue" in line:
            diagnostics.append(line)
        if m := XCTEST_CASE_RE.match(line):
            raw_name, status, secs = m.group(1), m.group(2), float(m.group(3))
            cleaned = raw_name.removeprefix("-[").removesuffix("]")
            suite, _, name = cleaned.partition(" ")
            if not name:
                suite, _, name = cleaned.rpartition(".")
            suite = suite or "DefaultSuite"
            msg = ("\n".join(diagnostics) or line) if status == "failed" else None
            diagnostics.clear()
            outcomes.append(
                TestOutcome(
                    f"{suite}/{name}",
                    suite,
                    suite,
                    name,
                    "xctest",
                    status,
                    round(secs * 1000),
                    device_udid,
                    shard_index,
                    msg,
                )
            )
        elif event := _swift_event(line, suites):
            ident, status, ms, msg = event
            suite, name = _split_suite_name(ident) if "/" in ident else ("SwiftTesting", ident)
            if status == "failed" and diagnostics:
                msg = "\n".join(diagnostics)
            diagnostics.clear()
            case = TestOutcome(
                ident,
                "SwiftTesting",
                suite,
                name,
                "swift-testing",
                status,
                ms,
                device_udid,
                shard_index,
                msg if status == "failed" else None,
            )
            if ident in swift:
                idx = swift[ident]
                prior = outcomes[idx]
                if prior.status == "failed" or (prior.status == "skipped" and status == "passed"):
                    case = prior
                outcomes[idx] = replace(case, duration_ms=max(prior.duration_ms, ms))
            else:
                swift[ident] = len(outcomes)
                outcomes.append(case)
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
        "status": "failed" if failed else "passed",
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


def _invoke(
    args: argparse.Namespace, target: XctestTarget, ident: str, udid: str, shard: int, profiles: Path | None
) -> tuple[int, str]:
    env = os.environ.copy()
    env["XSIM_STATE_DIR"] = str(args.state_dir.absolute())
    if args.runtimes_dir:
        env["XSIM_RUNTIMES_DIR"] = str(args.runtimes_dir.absolute())
    env["SIMCTL_CHILD_XSIM_SHARD_INDEX"] = str(shard)
    env["SIMCTL_CHILD_XSIM_SHARD_TEST_ID"] = ident
    with tempfile.TemporaryDirectory(prefix="xsim-xctest-") as tmp:
        work = Path(tmp)
        output = work
        engine = os.getenv("XSIM_ENGINE", "podman")
        if args.xsim_bin is not None:
            env.update({f"SIMCTL_CHILD_{k}": v for k, v in target.env_vars.items()})
            cmd = [str(target.test_host_path), *target.command_line_args]
            if target.framework == "swift-testing":
                cmd.extend(["--experimental-event-stream-output", str(output / "events.jsonl"), "--filter", ident])
            else:
                cmd.append(f"--only-testing:{ident}")
        else:
            dev = discover_simulator_devtools(args.sdk_root)
            device = args.state_dir / "devices" / udid
            record = device / "session.json"
            if record.is_file():
                engine = json.loads(record.read_text())["engine"]
            if engine not in ("podman", "docker"):
                raise ValueError(f"Invalid container engine {engine}")
            data = device / "session/device/data"
            if not data.is_dir():
                raise FileNotFoundError(f"Missing booted simulator data at {data}")
            cmd, copies = _guest_command(target, ident, dev, work, env)
            _device_shell(engine, _STAGE, data / "tmp", engine, *copies)
            output = data / "tmp/xsim-tests/output"
        try:
            if profiles:
                dest = profiles if args.xsim_bin else TESTS / "output"
                env["SIMCTL_CHILD_LLVM_PROFILE_FILE"] = str(dest / f"shard{shard}-%p-%m.profraw")
            proc = subprocess.run(
                [args.xsim_bin or "xsim", "simctl", "spawn", udid, *cmd],
                env=env,
                capture_output=True,
                text=True,
                errors="replace",
            )
            combined = proc.stdout + "\n" + proc.stderr
            events = output / "events.jsonl"
            if events.is_file() and not events.is_symlink():
                combined += "\n" + events.read_text(encoding="utf-8", errors="replace")
            if profiles and not args.xsim_bin:
                for profile in output.glob("*.profraw"):
                    if not profile.is_symlink():
                        shutil.copyfile(profile, profiles / f"{uuid.uuid4()}-{profile.name}")
            return proc.returncode, combined
        finally:
            if args.xsim_bin is None:
                _device_shell(engine, 'rm -rf -- "$1/xsim-devtools" "$1/xsim-tests"', output.parent.parent)


def _run_shard_on_device(
    args: argparse.Namespace,
    shard_idx: int,
    udid: str,
    work_items: list[tuple[XctestTarget, str]],
    profraw_dir: Path | None,
) -> list[TestOutcome]:
    outcomes: list[TestOutcome] = []
    for target, ident in work_items:
        if args.dry_run:
            suite, name = _split_suite_name(ident)
            outcomes.append(
                TestOutcome(ident, target.target_name, suite, name, target.framework, "skipped", 0, udid, shard_idx)
            )
            continue
        code, combined = _invoke(args, target, ident, udid, shard_idx, profraw_dir)
        parsed = parse_test_events(combined, udid, shard_idx)
        for case in parsed:
            framework = target.framework if case.framework == "xctest" else case.framework
            outcomes.append(replace(case, target=target.target_name, framework=framework))
        if not parsed or (code and not any(c.status == "failed" for c in parsed)):
            name = "__runner_exit__" if parsed else "__zero_events__"
            message = f"test runner exited {code}" if parsed else ZERO_EVENTS
            print(f"{target.target_name}: {message} (exit {code})\n{combined.strip()}", file=sys.stderr)
            outcomes.append(
                TestOutcome(
                    f"{target.target_name}/{name}",
                    target.target_name,
                    target.target_name,
                    name,
                    target.framework,
                    "failed",
                    0,
                    udid,
                    shard_idx,
                    message,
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
    parser.add_argument("--xsim-bin")
    parser.add_argument("--sdk-root", type=Path)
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

    args.xctestrun = args.xctestrun.absolute()
    _fmt, targets = parse_xctestrun(args.xctestrun, guest=not args.dry_run and args.xsim_bin is None)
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
                pool.submit(_run_shard_on_device, args, idx, udid, work, profraw_dir): (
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
                    outcomes.extend(_run_shard_on_device(args, idx, fallback[0], work, profraw_dir))
                    continue
                except Exception as rec_exc:
                    exc = RuntimeError(f"{exc}; recovery on {fallback[0]} failed: {rec_exc}")
            print(f"Test runner failed on {udid}: {exc}", file=sys.stderr)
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

    if not args.dry_run and not outcomes:
        target = targets[0]
        outcomes.append(
            TestOutcome(
                f"{target.target_name}/__zero_events__",
                target.target_name,
                target.target_name,
                "__zero_events__",
                target.framework,
                "failed",
                0,
                devices[0],
                0,
                ZERO_EVENTS,
            )
        )

    cov_stats: CoverageStats | None = None
    if profraw_dir is not None and not args.dry_run:
        profraws = sorted(profraw_dir.glob("*.profraw"))
        bins = [t.test_host_path for t in targets if t.test_host_path.is_file()]
        if profraws:
            for t in targets:
                for path in (t.test_host_path, t.test_bundle_path):
                    if (path / "Info.plist").is_file():
                        with contextlib.suppress(OSError, ValueError, plistlib.InvalidFileException):
                            bins.append(path / _info(path, "CFBundleExecutable"))
            try:
                if not bins:
                    raise ValueError("No test binaries found for coverage export")
                cov_stats = merge_coverage(profraws, bins, args.lcov)
            except (OSError, subprocess.CalledProcessError, ValueError) as exc:
                print(f"Coverage failed: {exc}", file=sys.stderr)
                outcomes.append(
                    TestOutcome(
                        "Coverage/__coverage_error__",
                        "Coverage",
                        "Coverage",
                        "__coverage_error__",
                        "xctest",
                        "failed",
                        0,
                        devices[0],
                        0,
                        str(exc),
                    )
                )

    if args.result_bundle is not None:
        write_xcresult(args.result_bundle, run_id, outcomes, cov_stats)
    if args.junit is not None:
        write_junit_xml(args.junit, outcomes)

    print(json.dumps({"run_id": run_id, "total": len(outcomes), "failed": sum(o.status == "failed" for o in outcomes)}))
    return 1 if any(o.status == "failed" for o in outcomes) else 0


if __name__ == "__main__":
    sys.exit(main())
