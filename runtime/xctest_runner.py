#!/usr/bin/env python3
"""Clean-room XCTest / XCUITest + Swift Testing runner with .xcresult, JUnit XML,
LLVM .profdata/LCOV coverage, and Stage G flock-leased multi-device pool sharding."""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import hashlib
import html
import json
import math
import os
import plistlib
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import xml.etree.ElementTree as ET
from collections.abc import Generator
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass, field, replace
from enum import Enum, auto
from pathlib import Path
from typing import Any
from urllib.parse import quote

if __package__ is None:
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from runtime.boot_session import frozen_state, proc_alive, proc_starttime


class Failure(Enum):
    DEVICE_LOSS = auto()
    GUEST_UNRESPONSIVE = auto()
    RUNNER_TIMEOUT = auto()
    CONFIG = auto()
    STAGING = auto()
    TEST = auto()
    ARTIFACT = auto()


class RunFailure(RuntimeError):
    def __init__(self, kind: Failure, message: str):
        super().__init__(message)
        self.kind = kind


RUN_ERRORS = (
    OSError,
    ValueError,
    KeyError,
    TypeError,
    RuntimeError,
    subprocess.SubprocessError,
    plistlib.InvalidFileException,
)


def failure_kind(exc: Exception) -> Failure:
    if isinstance(exc, RunFailure):
        return exc.kind
    if isinstance(exc, (TimeoutError, subprocess.TimeoutExpired)):
        return Failure.RUNNER_TIMEOUT
    if isinstance(exc, (BrokenPipeError, ConnectionResetError)):
        return Failure.GUEST_UNRESPONSIVE
    # External runner adapters can report an interrupted process via RuntimeError.
    if isinstance(exc, RuntimeError) and re.match(r"^(runner|guest|device) (died|disconnected|exited)\b", str(exc)):
        return Failure.GUEST_UNRESPONSIVE
    return Failure.CONFIG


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
    attempts: int = 1
    flaky: bool = False
    artifacts: list[str] = field(default_factory=list)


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
        try:
            with contextlib.suppress(OSError, ValueError, TypeError):
                if self.payload.get("owner_kind") == "xctest":
                    existing = _fleet_record(self.json_path)
                    if existing.get("lease_id") == self.lease_id:
                        self.json_path.unlink(missing_ok=True)
        finally:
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
    runner: Path | None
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


def discover_simulator_devtools(sdk_root: Path | None = None, *, standalone: bool = False) -> SimulatorDevtools:
    """Select a single simulator platform, allowing the sibling Xcode runner in Swift SDK bundles."""
    required = "Testing" if standalone else "XCTest"
    roots = [Path(os.environ[key]) for key in ("XSIM_IOS_SDK_ROOT", "XSIM_APPLE_STORE") if os.getenv(key)]
    roots.append(Path.home() / ".swiftpm/swift-sdks/darwin.artifactbundle")
    if sdk_root is not None:
        roots = [sdk_root]
    for root in roots:
        for dev in _developer_paths(root.absolute()):
            public = dev / "Library/Frameworks"
            if not (public / f"{required}.framework").is_dir():
                continue
            private = dev / "Library/PrivateFrameworks"
            frameworks = [public / "Testing.framework", *sorted(public.glob("_Testing_*.framework"))]
            libs = [dev / "usr/lib/lib_TestingInterop.dylib"]
            if not standalone:
                frameworks.extend([public / "XCTest.framework", public / "XCUIAutomation.framework"])
                frameworks.extend(
                    private / f"{name}.framework"
                    for name in ("XCTestCore", "XCTAutomationSupport", "XCTestSupport", "XCUnit", "ResultDataPublisher")
                )
                libs.extend([dev / "usr/lib/libXCTestBundleInject.dylib", dev / "usr/lib/libXCTestSwiftSupport.dylib"])
            for framework in frameworks:
                if not framework.is_dir():
                    raise FileNotFoundError(f"Missing Apple framework {framework}")
            for lib in libs:
                if not lib.is_file():
                    raise FileNotFoundError(f"Missing Apple support library {lib}")
            if standalone:
                return SimulatorDevtools(None, frameworks, libs)
            platforms = [dev]
            if len(dev.parents) >= 4:
                platforms.append(dev.parents[3] / "Xcode.app/Contents/Developer" / PLATFORM)
            for platform in platforms:
                for rel in ("Library/Xcode/Agents/xctest", "usr/bin/xctest"):
                    if (platform / rel).is_file():
                        return SimulatorDevtools(platform / rel, frameworks, libs)
            raise FileNotFoundError(f"Missing Apple xctest runner for {dev}")
    raise FileNotFoundError(f"Missing Apple iPhoneSimulator {required}.framework under {roots}. Specify --sdk-root")


def xctest_configuration(
    module: str,
    bundle: Path,
    only: list[str],
    skip: list[str],
    ui_app: Path | None = None,
    ui_id: str | None = None,
    session: uuid.UUID | None = None,
    *,
    ui: bool = False,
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

    def split_id(raw: str) -> tuple[str, str | None]:
        parts = [p for p in raw.strip().strip("/").split("/") if p]
        if len(parts) >= 2:
            return parts[-2], parts[-1].removesuffix("()") or None
        return (parts[0] if parts else ""), None

    def identifiers(values: list[str]) -> plistlib.UID:
        if not values:
            return plistlib.UID(0)
        encoded = []
        for raw in values:
            cls, method = split_id(raw)
            encoded.append(
                instance(
                    "XCTTestIdentifier",
                    {
                        "className": add(cls),
                        "methodName": add(method) if method is not None else plistlib.UID(0),
                    },
                )
            )
        return instance("XCTTestIdentifierSet", {"identifiers": instance("NSArray", {"NS.objects": encoded})})

    config.update(
        {
            "$class": add({"$classname": "XCTestConfiguration", "$classes": ["XCTestConfiguration", "NSObject"]}),
            "productModuleName": add(module),
            "testBundleURL": instance("NSURL", {"NS.base": plistlib.UID(0), "NS.relative": add(bundle.as_uri())}),
            "testIdentifiersToRun": identifiers(only),
            "testIdentifiersToSkip": identifiers(skip),
            "sessionIdentifier": instance("NSUUID", {"NS.uuidbytes": (session or uuid.uuid4()).bytes}),
            "treatMissingBaselinesAsFailures": False,
            "reportResultsToIDE": False,
            "disablePerformanceMetrics": False,
        }
    )
    if ui or ui_app or ui_id:
        config["initializeForUITesting"] = True
    if ui_app:
        config["targetApplicationPath"] = add(str(ui_app))
    if ui_id:
        config["targetApplicationBundleID"] = add(ui_id)
    return plistlib.dumps(
        {"$archiver": "NSKeyedArchiver", "$version": 100000, "$top": {"root": plistlib.UID(1)}, "$objects": objects},
        fmt=plistlib.FMT_BINARY,
    )


# Clear stale directories from interrupted runs while refusing symlinks. Pass paths as positional arguments.
_STAGE = """
set -eu
tmp=$1; engine=$2; shift 2
test ! -L "$tmp" || exit 1
mkdir -p -- "$tmp"
dev=$tmp/xsim-devtools
tests=$tmp/xsim-tests
test ! -L "$dev" || exit 1
test ! -L "$tests" || exit 1
rm -rf -- "$dev" "$tests"
mkdir -- "$dev"
trap 'rm -rf -- "$dev"' EXIT
mkdir -- "$tests"
trap 'rm -rf -- "$dev" "$tests"' EXIT
mkdir -p "$dev/Frameworks" "$dev/usr/lib" "$tests/output"
touch "$tests/output/host.stdout.log" "$tests/output/host.stderr.log"
while [ "$#" -gt 0 ]; do
    cp -aH -- "$1" "$tmp/$2"
    shift 2
done
chmod -R a+rX "$dev" "$tests"
if [ -f "$dev/xctest" ]; then chmod 755 "$dev/xctest"; fi
chmod 1777 "$tests/output"
chmod 666 "$tests/output/host.stdout.log" "$tests/output/host.stderr.log"
if [ "$engine" = podman ]; then chown -R 1000:1000 "$dev" "$tests"; fi
trap - EXIT
"""


def _device_shell(engine: str, script: str, *args: str | Path) -> None:
    prefix = ["podman", "unshare"] if engine == "podman" else []
    with subprocess.Popen(
        [*prefix, "sh", "-c", script, "_", *args],
        start_new_session=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    ) as proc:
        try:
            _, stderr = proc.communicate(timeout=120)
        except subprocess.TimeoutExpired as exc:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)
            _, stderr = proc.communicate()
            raise RunFailure(Failure.STAGING, f"{engine} test staging timed out: {stderr}") from exc
    if proc.returncode:
        raise RunFailure(Failure.STAGING, f"{engine} test staging failed ({proc.returncode}): {stderr.strip()}")


def _optional_info(bundle: Path, key: str) -> str | None:
    try:
        return _info(bundle, key)
    except (FileNotFoundError, ValueError, plistlib.InvalidFileException, OSError):
        return None


def _info(bundle: Path, key: str) -> str:
    with (bundle / "Info.plist").open("rb") as fh:
        value = plistlib.load(fh).get(key)
    if not isinstance(value, str) or not value or "/" in value or value in (".", ".."):
        raise ValueError(f"Missing or invalid {key} in {bundle}/Info.plist")
    return value


def _bridge_path(env: dict[str, str], udid: str) -> Path | None:
    if not env.get("XSIM_RUNTIMES_DIR"):
        return None
    root = Path(env["XSIM_RUNTIMES_DIR"])
    registry = Path(env["XSIM_STATE_DIR"]) / "devices/device_set.json"
    devices = json.loads(registry.read_text())["devices"] if registry.is_file() else []
    runtime = next((d["runtime_identifier"] for d in devices if d["udid"] == udid), None)
    matches = []
    for prepared in [root, *sorted(root.glob("*"))]:
        manifest = prepared / "prepared-manifest.json"
        bridge = prepared / "bridges/XsimXCUITestBridge.dylib"
        if runtime and manifest.is_file():
            version = json.loads(manifest.read_text())["runtime_version"].strip().replace(".", "-")
            if runtime != f"com.apple.CoreSimulator.SimRuntime.iOS-{version}":
                continue
            return bridge if bridge.is_file() else None
        if bridge.is_file() and (not runtime or prepared == root):
            matches.append(bridge)
    return matches[0] if len(matches) == 1 else None


def _selectors(target: XctestTarget, ident: str) -> tuple[list[str], list[str]]:
    def strip(raw: str) -> str:
        rest = raw.removeprefix(f"{target.target_name}/")
        if target.framework == "swift-testing" or "/" in rest or not rest.startswith("test"):
            return rest
        return raw

    only = [] if ident in (target.target_name, f"{target.target_name}/AllTests/run") else [strip(ident)]
    return only, [strip(s) for s in target.skip_identifiers]


def _swift_args(output: Path, only: list[str], skip: list[str]) -> list[str]:
    args = ["--event-stream-output-path", str(output / "events.jsonl"), "--event-stream-version", "0"]
    for flag, patterns in (("--filter", only), ("--skip", skip)):
        for pattern in patterns:
            args.extend((flag, pattern))
    return args


def _standalone(target: XctestTarget) -> bool:
    host = target.test_host_path
    if target.framework != "swift-testing" or host.suffix in (".app", ".xctest") or not host.is_file():
        return False
    with host.open("rb") as file:
        header = file.read(16)
    return header[:4] in (bytes.fromhex("cafebabe"), bytes.fromhex("cafebabf")) or (
        header[:4] == bytes.fromhex("cffaedfe") and int.from_bytes(header[12:16], "little") == 2
    )


def _ui_environment(
    target: XctestTarget,
    env: dict[str, str],
    copies: list[tuple[Path, Path]],
    bridge: Path | None,
) -> tuple[Path | None, str | None]:
    if target.framework != "xcuitest":
        return None, None
    ui_guest = None
    ui_id = env.get("SIMCTL_CHILD_XSIM_UI_TARGET_BUNDLE_ID")
    if app := target.ui_target_app_path:
        ui_guest, ui_id = TESTS / app.name, _info(app, "CFBundleIdentifier")
        copies.append((app, ui_guest))
        env["SIMCTL_CHILD_XSIM_UI_TARGET_BUNDLE_ID"] = ui_id
    env.update(
        SIMCTL_CHILD_XSIM_XCUITEST_BRIDGE="1",
        SIMCTL_CHILD_XSIM_SERVE_SOCKET="/Volumes/SystemRoot/run/xsim/serve.sock",
    )
    if bridge:
        dest = TOOLS / "usr/lib" / bridge.name
        copies.append((bridge, dest))
        key = "SIMCTL_CHILD_DYLD_INSERT_LIBRARIES"
        env[key] = os.pathsep.join(filter(None, [str(dest), env.get(key)]))
    return ui_guest, ui_id


def _guest_command(
    target: XctestTarget,
    ident: str,
    dev: SimulatorDevtools,
    work: Path,
    env: dict[str, str],
    bridge: Path | None = None,
    *,
    installed_host: Path | None = None,
) -> tuple[list[str], list[str | Path]]:
    bundle, host = target.test_bundle_path, target.test_host_path
    standalone = _standalone(target)
    if not standalone and (bundle.suffix != ".xctest" or not bundle.is_dir()):
        raise FileNotFoundError(f"Missing .xctest bundle {bundle}")
    copies: list[tuple[Path, Path]] = [(dev.runner, TOOLS / "xctest")] if dev.runner else []
    copies.extend((fw, TOOLS / "Frameworks" / fw.name) for fw in dev.frameworks)
    copies.extend((lib, TOOLS / "usr/lib" / lib.name) for lib in dev.libraries)
    only, skip = _selectors(target, ident)
    hosted = host.suffix == ".app"
    default_host = TESTS / host.name if hosted or standalone else TOOLS / "xctest"
    guest_host = installed_host if installed_host is not None else default_host
    binary = guest_host
    args = list(target.command_line_args)
    env.update({f"SIMCTL_CHILD_{k}": _expand_macros(v, TESTS, guest_host) for k, v in target.env_vars.items()})
    guest_bundle = TESTS / bundle.name
    if standalone:
        staged = work / "swift-runner"
        shutil.copyfile(host, staged)
        staged.chmod(0o755)
        copies.append((staged, guest_host))
    elif hosted and bundle.is_relative_to(host):
        guest_bundle = guest_host / bundle.relative_to(host)
    else:
        copies.append((bundle, guest_bundle))
    ui = target.framework == "xcuitest"
    if hosted:
        env["SIMCTL_CHILD_DYLD_INSERT_LIBRARIES"] = str(TOOLS / "usr/lib/libXCTestBundleInject.dylib")
    ui_guest, ui_id = _ui_environment(target, env, copies, bridge)
    if hosted:
        binary = guest_host / _info(host, "CFBundleExecutable")
        if installed_host is None:
            copies.append((host, guest_host))
        session = uuid.uuid4()
        config = work / "session.xctestconfiguration"
        config.write_bytes(
            xctest_configuration(target.target_name, guest_bundle, only, skip, ui_guest, ui_id, session, ui=ui)
        )
        copies.append((config, TESTS / config.name))
        # Leave XCTestSessionIdentifier unset in env so XCTestDriver loads
        # XCTestConfigurationFilePath directly with reportResultsToIDE = False.
        env.update(
            SIMCTL_CHILD_XCTestConfigurationFilePath=str(TESTS / config.name),
            SIMCTL_CHILD_IDEInjectionDisableCheckForMainThread="YES",
            SIMCTL_CHILD_XCInjectBundleInto=str(binary),
        )
    if target.framework == "swift-testing":
        args.extend(_swift_args(TESTS / "output", only, skip))
    elif not hosted:
        if only:
            args.extend(["-XCTest", only[0]])
        if skip:
            args.extend(["-XCTestSkip", ",".join(skip)])
    if not hosted and not standalone:
        args.append(str(guest_bundle))
    for key, path in (("DYLD_FRAMEWORK_PATH", TOOLS / "Frameworks"), ("DYLD_LIBRARY_PATH", TOOLS / "usr/lib")):
        child = f"SIMCTL_CHILD_{key}"
        paths = [str(path), env.get(child)]
        if key == "DYLD_FRAMEWORK_PATH" and hosted and (host / "Frameworks").is_dir():
            paths.insert(0, str(guest_host / "Frameworks"))
        env[child] = os.pathsep.join(filter(None, paths))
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


def _plist_list(data: dict[str, Any], key: str) -> list[Any]:
    value = data.get(key, [])
    if not isinstance(value, list):
        raise ValueError(f"Expected a list for {key}")
    return value


def _parse_target_dict(name: str, td: dict[str, Any], test_root: Path) -> XctestTarget:
    host_path = _expand_path(str(td.get("TestHostPath", "")), test_root, None)
    bundle_path = _expand_path(str(td.get("TestBundlePath", "")), test_root, host_path)
    raw_ui = td.get("UITargetAppPath")
    ui_path = _expand_path(str(raw_ui), test_root, host_path) if raw_ui else None

    is_swift_testing = bool(td.get("IsSwiftTesting")) or td.get("TestingLibrary") == "swift-testing"
    is_ui = bool(td.get("IsUITestBundle")) or ui_path is not None
    framework = "xcuitest" if is_ui else ("swift-testing" if is_swift_testing else "xctest")

    env_vars: dict[str, str] = {}
    for env_key in ("EnvironmentVariables", "TestingEnvironmentVariables"):
        raw_dict = td.get(env_key)
        if isinstance(raw_dict, dict):
            for k, v in raw_dict.items():
                if isinstance(v, str):
                    env_vars[str(k)] = v

    if is_ui and td.get("UITargetAppBundleIdentifier"):
        env_vars["XSIM_UI_TARGET_BUNDLE_ID"] = str(td["UITargetAppBundleIdentifier"])
    return XctestTarget(
        target_name=str(td.get("BlueprintName", name)),
        framework=framework,
        test_host_path=host_path,
        test_host_bundle_id=td.get("TestHostBundleIdentifier"),
        test_bundle_path=bundle_path,
        ui_target_app_path=ui_path,
        command_line_args=[str(a) for a in _plist_list(td, "CommandLineArguments")],
        env_vars=env_vars,
        only_identifiers=[str(x) for x in _plist_list(td, "OnlyTestIdentifiers")],
        skip_identifiers=[str(x) for x in _plist_list(td, "SkipTestIdentifiers")],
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
            for idx, td in enumerate(_plist_list(cfg, "TestTargets")):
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
    return proc_starttime(pid) or 0


def _valid_id(value: str) -> bool:
    return value not in (".", "..") and re.fullmatch(r"[A-Za-z0-9_.-]+", value) is not None


def _fleet_record(path: Path) -> dict[str, Any]:
    record = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(record, dict):
        raise ValueError(f"Expected fleet record in {path}")
    return record


def _lease_active(lease: dict[str, Any], now_ms: float) -> bool:
    if lease.get("external_process_lease"):
        return proc_alive(lease.get("holder_pid"), lease.get("holder_start_ticks")) is True
    return lease.get("expires_unix_ms", 0) > now_ms and bool(_read_proc_starttime(lease.get("holder_pid", 0)))


def acquire_fleet_lease(
    state_dir: Path,
    udid: str,
    run_id: str,
    shard_idx: int,
    ttl_ms: int = 120_000,
    reset_policy: str = "warm",
) -> FleetLeaseGuard:
    """Acquire an advisory flock + Stage G `DeviceLease` JSON under `fleet/leases/`."""
    if not _valid_id(udid):
        raise ValueError("Invalid UDID")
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
    try:
        if json_path.is_file():
            existing = _fleet_record(json_path)
            if _lease_active(existing, now_ms):
                if existing.get("owner_kind") != "simctl":
                    raise RuntimeError(f"Simulator device {udid} already leased")
                return FleetLeaseGuard(udid, lease_id, json_path, lock_path, fd, payload=existing)
        tmp = json_path.with_suffix(f".{uuid.uuid4()}.tmp")
        tmp.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        tmp.replace(json_path)
    except BaseException:
        os.close(fd)
        raise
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
    r"^[\u2714\u2718\u25c7]\s+Test (.+?) (passed|failed|skipped)(?: after ([0-9]+(?:\.[0-9]+)?) seconds?)?(?:[ .:]|$)"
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
    "testCancelled": "skipped",
    "testCaseCancelled": "skipped",
    "testPassed": "passed",
    "testFailed": "failed",
    "skipped": "skipped",
    "skip": "skipped",
}


def _swift_id(value: Any) -> str | None:
    if isinstance(value, dict) and isinstance(parts := value.get("nameComponents"), list):
        return "/".join(x for x in parts if isinstance(x, str))
    return value if isinstance(value, str) else None


def _swift_event(line: str, suites: set[str], starts: dict[str, float]) -> tuple[str, str, int, str | None] | None:
    if match := SWIFT_LINE.match(line):
        return match[1], match[2], round(float(match[3] or 0) * 1000), line if match[2] == "failed" else None
    if not line.startswith("{"):
        return None
    try:
        obj = json.loads(line)
    except json.JSONDecodeError:
        return None
    if not isinstance(obj, dict) or not isinstance(pl := obj.get("payload", obj), dict):
        return None
    kind = str(pl.get("eventType") or obj.get("eventType") or pl.get("kind"))
    if obj.get("kind") == "test" and kind == "suite" and (suite := _swift_id(pl.get("id"))):
        suites.add(suite)
    if obj.get("kind", "event") != "event":
        return None
    ident = _swift_id(
        pl.get("testID") or pl.get("identifier") or pl.get("testId") or pl.get("testCaseID") or pl.get("testName")
    )
    if kind == "issueRecorded" and not ident:
        ident = "SwiftTesting/Unknown"
    if not ident or (ident in suites and kind != "issueRecorded"):
        return None
    instant = pl.get("instant")
    if isinstance(instant, dict):
        instant = instant.get("absolute", instant.get("since1970"))
    if not isinstance(instant, (float, int)) or not math.isfinite(instant):
        instant = None
    if kind in ("testStarted", "testCaseStarted") and instant is not None:
        starts.setdefault(ident, instant)
    status = SWIFT_STATUS.get(kind)
    if not status:
        return None
    if status == "passed":
        status = SWIFT_STATUS.get(str(pl.get("status") or pl.get("result")), status)
    issue = pl.get("issue")
    if kind == "issueRecorded":
        info = issue if isinstance(issue, dict) else pl
        if info.get("isKnown") is True or info.get("isFailure") is False or info.get("severity") == "warning":
            return None
    msg = pl.get("message") or pl.get("failureMessage")
    if isinstance(issue, dict):
        msg = msg or issue.get("message") or issue.get("description")
    if not msg and isinstance(pl.get("messages"), list):
        msg = "\n".join(str(m.get("text", "")) for m in pl["messages"] if isinstance(m, dict))
    duration = pl.get("durationMs")
    if not isinstance(duration, int) or duration < 0:
        seconds = pl.get("duration")
        if seconds is None and instant is not None and ident in starts:
            seconds = instant - starts[ident]
        duration = 0
        if isinstance(seconds, (int, float)) and seconds >= 0 and math.isfinite(seconds * 1000):
            duration = int(seconds * 1000 + 0.5)
    return ident, status, duration, str(msg) if msg else None


def parse_test_events(raw_text: str, device_udid: str, shard_index: int) -> list[TestOutcome]:
    """Coalesce Swift issue/case/end records without allowing a later end to erase a failure."""
    outcomes: list[TestOutcome] = []
    swift: dict[str, int] = {}
    suites: set[str] = set()
    starts: dict[str, float] = {}
    diagnostics: list[str] = []
    for raw_line in raw_text.splitlines():
        line = raw_line.strip()
        if not line.startswith("{") and (": error:" in line or "recorded an issue" in line):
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
        elif event := _swift_event(line, suites, starts):
            ident, status, ms, msg = event
            suite, name = _split_suite_name(ident) if "/" in ident else ("SwiftTesting", ident)
            if status == "failed" and diagnostics and not line.startswith("{"):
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
                    if case.failure_message:
                        messages = filter(None, [prior.failure_message, case.failure_message])
                        case = replace(prior, failure_message="\n".join(messages))
                    else:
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
            Path("/usr/lib/llvm-21/bin"),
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
    profdata_bin = find_llvm_tool(("llvm-profdata-21", "llvm-profdata", "llvm-profdata-19", "llvm-profdata-18"))
    cov_bin = find_llvm_tool(("llvm-cov-21", "llvm-cov", "llvm-cov-19", "llvm-cov-18"))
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


def build_summary(
    run_id: str, outcomes: list[TestOutcome], coverage: CoverageStats | None, replacements: list[dict[str, str]]
) -> dict[str, Any]:
    passed = sum(1 for o in outcomes if o.status == "passed")
    failed = sum(1 for o in outcomes if o.status == "failed")
    skipped = sum(1 for o in outcomes if o.status == "skipped")
    dur_ms = sum(o.duration_ms for o in outcomes)
    return {
        "schema": "xsim.xcresult.v1",
        "run_id": run_id,
        "status": "failed" if failed else "passed",
        "total_count": len(outcomes),
        "passed_count": passed,
        "failed_count": failed,
        "skipped_count": skipped,
        "flaky_count": sum(o.flaky for o in outcomes),
        "device_replacements": replacements,
        "duration_ms": dur_ms,
        "cases": [asdict(o) for o in outcomes],
        "coverage": asdict(coverage) if coverage is not None else None,
    }


def write_xcresult(bundle_dir: Path, summary: dict[str, Any]) -> None:
    """Write `.xcresult` directory (`Info.plist` + `summary.json`)."""
    (bundle_dir / "Data").mkdir(parents=True, exist_ok=True)
    plist_data = {
        "version": {"major": 3, "minor": 53},
        "storage": {"backend": "fileBacked2"},
        "externalLocations": [],
    }
    with (bundle_dir / "Info.plist").open("wb") as fh:
        plistlib.dump(plist_data, fh, fmt=plistlib.FMT_XML)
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
            if c.flaky:
                properties = ET.SubElement(tc, "properties")
                ET.SubElement(properties, "property", name="flaky", value="true")
                ET.SubElement(properties, "property", name="attempts", value=str(c.attempts))
            if c.status == "skipped":
                ET.SubElement(tc, "skipped")
            elif c.status == "failed":
                fail = ET.SubElement(tc, "failure", attrib={"message": c.failure_message or "test failed"})
                fail.text = c.failure_message or "test failed"
    path.parent.mkdir(parents=True, exist_ok=True)
    tree = ET.ElementTree(root)
    ET.indent(tree, space="  ")
    tree.write(path, encoding="utf-8", xml_declaration=True)


def write_html(path: Path, summary: dict[str, Any], artifacts: Path | None) -> None:
    esc = html.escape
    parts = [
        '<!doctype html><html lang="en"><meta charset="utf-8"><title>XCTest report</title>',
        "<style>body{font:16px system-ui;max-width:68rem;margin:3rem auto;padding:0 1rem;color:#223}"
        "article{border-top:1px solid #ccd;padding:1rem 0}pre{white-space:pre-wrap;color:#a12}"
        "mark{background:#ffe499;padding:.2rem}a{margin-right:1em}</style><h1>XCTest report</h1>",
        "<p>"
        + " \xb7 ".join(
            f"{n.title()} {summary[n + '_count']}" for n in ("total", "passed", "failed", "flaky", "skipped")
        ),
        f" \xb7 Duration {summary['duration_ms']} ms"
        f" \xb7 Device replacements {len(summary['device_replacements'])}</p>",
    ]
    for event in summary["device_replacements"]:
        parts.append(
            f"<p>{esc(event['failed_udid'])} \u2192 {esc(event['replacement_udid'])} ({esc(event['reason'])})</p>"
        )
    groups: dict[int, list[dict[str, Any]]] = {}
    for case in summary["cases"]:
        groups.setdefault(case["shard_index"], []).append(case)
    for index, cases in sorted(groups.items()):
        statuses = {case["status"] for case in cases}
        status = "failed" if "failed" in statuses else "passed" if "passed" in statuses else "skipped"
        parts.append(f"<h2>Shard {index} \xb7 {status}</h2>")
        for case in cases:
            badge = "<mark>Flaky</mark>" if case["flaky"] else ""
            parts.append(
                f"<article><strong>{esc(case['identifier'])}</strong> \xb7 {esc(case['status'])} {badge}"
                f" \xb7 {case['attempts']} attempts \xb7 {case['duration_ms']} ms \xb7 {esc(case['device_udid'])}"
            )
            if msg := case["failure_message"]:
                parts.append(f"<pre>{esc(msg)}</pre>")
            if artifacts:
                for file in case["artifacts"]:
                    link = quote(os.path.relpath(artifacts / file, path.parent))
                    parts.append(f'<a href="{esc(link)}">{esc(file)}</a>')
            parts.append("</article>")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("\n".join([*parts, "</html>"]), encoding="utf-8")


def _install_target_app(
    args: argparse.Namespace, binary: str, udid: str, app: Path, env: dict[str, str], label: str
) -> None:
    install = _run_command(
        args,
        udid,
        [binary, "simctl", "install", udid, str(app)],
        env={k: v for k, v in env.items() if not k.startswith("SIMCTL_CHILD_")},
    )
    if install.returncode:
        raise RunFailure(Failure.STAGING, f"{label} install failed ({install.returncode}): {install.stderr.strip()}")


def _get_app_container_darwin(
    args: argparse.Namespace, binary: str, udid: str, bundle_id: str, data_dir: Path, env: dict[str, str]
) -> Path:
    proc = _run_command(
        args,
        udid,
        [binary, "simctl", "get_app_container", udid, bundle_id, "app"],
        env={k: v for k, v in env.items() if not k.startswith("SIMCTL_CHILD_")},
    )
    if proc.returncode:
        raise RunFailure(
            Failure.STAGING, f"get_app_container {bundle_id} failed ({proc.returncode}): {proc.stderr.strip()}"
        )
    raw = proc.stdout.strip()
    if raw.startswith("/Volumes/SystemRoot/"):
        return Path(raw)
    path = Path(raw)
    try:
        rel = path.relative_to(data_dir)
    except ValueError:
        rel = path.relative_to(data_dir.resolve())
    return Path("/Volumes/SystemRoot/var/lib/xsim/session/device/data") / rel


HOSTED_WAIT_OUTER_GRACE = 15

_HOSTED_WAIT_SCRIPT = """
import os, sys, time
from pathlib import Path
mode, needle, secs, *logs = sys.argv[1:]
me, pre = os.getpid(), needle.rstrip("/") + "/"
alt = needle if needle.startswith("/Volumes/SystemRoot") else "/Volumes/SystemRoot" + needle
markers = (
    "Test Suite 'All tests' passed",
    "Test Suite 'All tests' failed",
    "Test Suite 'Selected tests' passed",
    "Test Suite 'Selected tests' failed",
    "Executed ",
)
def alive():
    # Check all command lines before slower maps reads can hide short-lived apps.
    candidates = []
    for p in Path("/proc").iterdir():
        if not p.name.isdigit() or int(p.name) == me:
            continue
        try:
            args = [a.decode("utf-8", "replace") for a in (p / "cmdline").read_bytes().split(b"\\0") if a]
            if not args or Path(args[0]).name.startswith("python"):
                continue
            if any(pre in a or a in (needle, alt) for a in args):
                return True
            candidates.append(p)
        except OSError:
            continue
    for p in candidates:
        try:
            if pre.encode() in (p / "maps").read_bytes():
                return True
        except OSError:
            continue
    return False
def done():
    for lp in logs:
        try:
            txt = Path(lp).read_text("utf-8", "replace")
            if any(m in txt for m in markers):
                return True
        except OSError:
            pass
    return False
start = time.monotonic()
deadline = start + float(secs)
if mode == "gone":
    while alive() and time.monotonic() < deadline:
        time.sleep(0.05)
    sys.exit(0)
appear = start + min(15.0, float(secs))
seen = False
while True:
    if alive():
        seen = True
        if time.monotonic() >= deadline:
            sys.exit(124)
    elif seen or done() or time.monotonic() >= appear:
        time.sleep(0.15)
        sys.exit(0)
    time.sleep(0.05)
"""


def _wait_hosted_app(
    args: argparse.Namespace,
    binary: str,
    udid: str,
    bundle_id: str,
    installed_app: Path | None,
    engine: str,
    container_name: str | None,
    env: dict[str, str],
    *,
    mode: str = "exit",
    timeout_secs: int | None = None,
) -> str | None:
    if installed_app is None or not container_name:
        return None
    if timeout_secs is None:
        timeout_secs = args.command_timeout
    needle = str(installed_app).removeprefix("/Volumes/SystemRoot")
    out_dir = str(TESTS).removeprefix("/Volumes/SystemRoot") + "/output"
    diagnosis = ""
    try:
        proc = _run_command(
            args,
            udid,
            [
                engine,
                "exec",
                container_name,
                "python3",
                "-I",
                "-c",
                _HOSTED_WAIT_SCRIPT,
                mode,
                needle,
                str(timeout_secs) if timeout_secs is not None else "inf",
                f"{out_dir}/host.stdout.log",
                f"{out_dir}/host.stderr.log",
            ],
            env,
            limit=timeout_secs + HOSTED_WAIT_OUTER_GRACE if timeout_secs is not None else None,
        )
    except RunFailure as exc:
        if exc.kind != Failure.RUNNER_TIMEOUT:
            raise
        diagnosis = f"hosted wait watchdog: {exc}\n"
    else:
        if mode != "exit" or proc.returncode != 124:
            return None
    try:
        term = _run_command(
            args,
            udid,
            [binary, "simctl", "terminate", udid, bundle_id],
            env,
            limit=args.command_timeout or timeout_secs,
        )
        if term.returncode:
            diagnosis += f"terminate failed ({term.returncode}): {term.stderr}\n"
    except RUN_ERRORS as exc:
        diagnosis += f"terminate failed: {exc}\n"
    return f"{diagnosis}hosted test app {bundle_id} timed out"


def _run_hosted(
    args: argparse.Namespace,
    udid: str,
    target: XctestTarget,
    hosted_bundle_id: str,
    installed_app: Path | None,
    engine: str,
    container_name: str | None,
    env: dict[str, str],
    output: Path,
) -> tuple[int, str]:
    binary = args.xsim_bin or "xsim"
    env["SIMCTL_CHILD_XSIM_SPAWN_STDOUT_PATH"] = str(TESTS / "output/host.stdout.log")
    env["SIMCTL_CHILD_XSIM_SPAWN_STDERR_PATH"] = str(TESTS / "output/host.stderr.log")
    _run_command(args, udid, [binary, "simctl", "terminate", udid, hosted_bundle_id], env)
    timeout = _wait_hosted_app(
        args,
        binary,
        udid,
        hosted_bundle_id,
        installed_app,
        engine,
        container_name,
        env,
        mode="gone",
        timeout_secs=2,
    )
    parts = []
    code = 124
    if timeout is None:
        proc = _run_command(
            args, udid, [binary, "simctl", "launch", udid, hosted_bundle_id, *target.command_line_args], env
        )
        code = proc.returncode
        parts.extend((proc.stdout, proc.stderr))
        if code == 0:
            timeout = _wait_hosted_app(args, binary, udid, hosted_bundle_id, installed_app, engine, container_name, env)
        else:
            parts.append(f"launch {hosted_bundle_id} failed ({code}): {proc.stdout.strip()} {proc.stderr.strip()}")
    for name in ("host.stdout.log", "host.stderr.log"):
        path = output / name
        if path.is_file() and not path.is_symlink():
            try:
                parts.append(path.read_text(encoding="utf-8", errors="replace"))
            except OSError as exc:
                if timeout is None:
                    raise
                parts.append(f"read {name}: {exc}")
    if timeout:
        # Let _invoke collect events and profiles before the shard reports the timeout.
        parts.append(timeout)
        code = 124
    return code, "\n".join(part for part in parts if part)


def _stage_device(
    args: argparse.Namespace, target: XctestTarget, ident: str, udid: str, work: Path, env: dict[str, str], data: Path
) -> tuple[list[str], str, str | None, str | None, Path | None]:
    try:
        dev = discover_simulator_devtools(args.sdk_root, standalone=_standalone(target))
    except RUN_ERRORS as exc:
        raise RunFailure(Failure.CONFIG, str(exc)) from exc
    device = args.state_dir / "devices" / udid
    engine = os.getenv("XSIM_ENGINE", "podman")
    binary = args.xsim_bin or "xsim"
    hosted_bundle_id = None
    container_name = None
    record = device / "session.json"
    if record.is_file():
        rec_json = json.loads(record.read_text())
        engine = rec_json["engine"]
        container_name = rec_json.get("container_name")
    if engine not in ("podman", "docker"):
        raise ValueError(f"Invalid container engine {engine}")
    if not data.is_dir():
        raise FileNotFoundError(f"Missing booted simulator data at {data}")
    if (
        target.test_host_path.suffix == ".app"
        and target.framework != "xcuitest"
        and not _standalone(target)
        and (bid := _optional_info(target.test_host_path, "CFBundleIdentifier"))
    ):
        hosted_bundle_id = bid
    installed_app: Path | None = None
    if hosted_bundle_id is not None:
        _install_target_app(args, binary, udid, target.test_host_path, env, "hosted test app")
        installed_app = _get_app_container_darwin(args, binary, udid, hosted_bundle_id, data, env)
    bridge = _bridge_path(env, udid) if target.framework == "xcuitest" else None
    cmd, copies = _guest_command(target, ident, dev, work, env, bridge, installed_host=installed_app)
    _device_shell(engine, _STAGE, data / "tmp", engine, *copies)
    return cmd, engine, container_name, hosted_bundle_id, installed_app


@contextlib.contextmanager
def _device_stage_lock(state_dir: Path, udid: str) -> Generator[None]:
    state_dir.mkdir(parents=True, exist_ok=True)
    lock_path = state_dir / f".xctest-{udid}.lock"
    with lock_path.open("a+", encoding="utf-8") as fh:
        fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(fh.fileno(), fcntl.LOCK_UN)


def _invoke(
    args: argparse.Namespace, target: XctestTarget, ident: str, udid: str, shard: int, profiles: Path | None
) -> tuple[int, str]:
    env = os.environ.copy()
    env["XSIM_STATE_DIR"] = str(args.state_dir.absolute())
    if args.runtimes_dir:
        env["XSIM_RUNTIMES_DIR"] = str(args.runtimes_dir.absolute())
    env["SIMCTL_CHILD_XSIM_SHARD_INDEX"] = str(shard)
    env["SIMCTL_CHILD_XSIM_SHARD_TEST_ID"] = ident
    binary = args.xsim_bin or "xsim"
    with tempfile.TemporaryDirectory(prefix=f"xsim-xctest-{udid}-") as tmp, contextlib.ExitStack() as stack:
        work = Path(tmp)
        output = work
        engine = os.getenv("XSIM_ENGINE", "podman")
        device = args.state_dir / "devices" / udid
        data = device / "session/device/data"
        stub = args.xsim_bin is not None and (args.sdk_root is None or not data.is_dir())
        container_name: str | None = None
        hosted_bundle_id: str | None = None
        installed_app = None
        if stub:
            env.update(
                {
                    f"SIMCTL_CHILD_{k}": _expand_macros(v, args.xctestrun.parent, target.test_host_path)
                    for k, v in target.env_vars.items()
                }
            )
            cmd = [str(target.test_host_path), *target.command_line_args]
            if target.framework == "swift-testing":
                cmd.extend(_swift_args(output, *_selectors(target, ident)))
            else:
                cmd.append(f"--only-testing:{ident}")
        else:
            stack.enter_context(_device_stage_lock(args.state_dir.absolute(), udid))
            try:
                cmd, engine, container_name, hosted_bundle_id, installed_app = _stage_device(
                    args, target, ident, udid, work, env, data
                )
            except RunFailure:
                raise
            except RUN_ERRORS as exc:
                raise RunFailure(Failure.STAGING, str(exc)) from exc
            output = data / "tmp/xsim-tests/output"
        rc = None
        try:
            if target.framework == "xcuitest" and (app := target.ui_target_app_path) and app.is_dir():
                _install_target_app(args, binary, udid, app, env, "UI target")
            if profiles:
                dest = profiles if stub else TESTS / "output"
                env["SIMCTL_CHILD_LLVM_PROFILE_FILE"] = str(dest / f"shard{shard}-%p-%m.profraw")
            if hosted_bundle_id is not None:
                rc, combined = _run_hosted(
                    args, udid, target, hosted_bundle_id, installed_app, engine, container_name, env, output
                )
            else:
                proc = _run_command(args, udid, [binary, "simctl", "spawn", udid, *cmd], env)
                combined = proc.stdout + "\n" + proc.stderr
                rc = proc.returncode
            try:
                events = output / "events.jsonl"
                if events.is_file() and not events.is_symlink():
                    # Swift console display names may differ from the ABI test IDs.
                    combined = "\n".join(
                        s for s in combined.splitlines() if not s.lstrip().startswith(("\u2714", "\u2718", "\u25c7"))
                    )
                    combined += "\n" + events.read_text(encoding="utf-8", errors="replace")
                if profiles and not stub:
                    for profile in output.glob("*.profraw"):
                        if not profile.is_symlink():
                            shutil.copyfile(profile, profiles / f"{uuid.uuid4()}-{profile.name}")
            except OSError as exc:
                raise RunFailure(Failure.ARTIFACT, f"{exc}\n{combined}") from exc
            return rc, combined
        finally:
            if not stub:
                interrupted = sys.exception() is not None
                try:
                    _device_shell(engine, 'rm -rf -- "$1/xsim-devtools" "$1/xsim-tests"', output.parent.parent)
                except RUN_ERRORS as exc:
                    if not interrupted and rc != 124:
                        raise RunFailure(Failure.STAGING, str(exc)) from exc
                    print(f"Staging cleanup failed for {udid}: {exc}", file=sys.stderr)


def unix_get(sock: Path, endpoint: str, timeout: float) -> bytes:
    """Read a bounded HTTP response over the per-device Unix socket."""
    deadline = time.monotonic() + timeout
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(timeout)
        conn.connect(str(sock))
        conn.sendall(f"GET {endpoint} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".encode())
        raw = bytearray()
        while len(raw) <= 64 * 1024 * 1024:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"GET {endpoint} timed out")
            conn.settimeout(remaining)
            chunk = conn.recv(65536)
            if not chunk:
                break
            raw.extend(chunk)
        else:
            raise ValueError(f"GET {endpoint} response too large")
    head, sep, body = raw.partition(b"\r\n\r\n")
    if not sep or head.split()[1:2] != [b"200"]:
        raise OSError(f"GET {endpoint} failed: {head[:128]!r}")
    return bytes(body)


def _session(state: Path, udid: str) -> dict[str, Any]:
    record = json.loads((state / "devices" / udid / "session.json").read_text())
    if not isinstance(record, dict) or record.get("udid", udid) != udid:
        raise ValueError(f"Session mismatch for {udid}")
    return record


def probe_device_watchdog(state: Path, udid: str, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    try:
        rec = _session(state, udid)
    except FileNotFoundError as exc:
        raise RunFailure(Failure.DEVICE_LOSS, f"{udid} missing session") from exc
    sock = Path(rec["socket_dir"]) / "serve.sock"
    if rec["engine"] not in ("podman", "docker"):
        raise ValueError("Invalid engine in session")
    if not sock.is_socket() or proc_alive(rec.get("serve_pid"), rec.get("serve_starttime")) is False:
        raise RunFailure(Failure.DEVICE_LOSS, f"{udid} missing or stale serve.sock")
    alive = proc_alive(rec.get("container_pid"), rec.get("container_starttime"))
    freeze = rec.get("cgroup_freeze_path")
    frozen = frozen_state(Path(freeze) if freeze else None)
    if alive is False:
        raise RunFailure(Failure.DEVICE_LOSS, f"{udid} container exited")
    if rec.get("standby") or frozen:
        raise RunFailure(Failure.CONFIG, f"{udid} in standby")
    if alive is not True or frozen is None:
        result = subprocess.run(
            [rec["engine"], "inspect", "-f", "{{.State.Running}}|{{.State.Paused}}", rec["container_name"]],
            capture_output=True,
            text=True,
            timeout=max(0, deadline - time.monotonic()),
        )
        if not result.returncode and result.stdout.strip() == "false|false":
            raise RunFailure(Failure.DEVICE_LOSS, f"{udid} container stopped")
        if result.returncode or result.stdout.strip() != "true|false":
            raise RunFailure(Failure.CONFIG, f"{udid} paused or inspect failed: {result.stderr.strip()}")
    try:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"{udid} watchdog timeout")
        health = json.loads(unix_get(sock, "/health", remaining))
        if not isinstance(health, dict) or health.get("ok") is not True:
            raise ValueError("invalid health JSON")
    except (OSError, ValueError) as exc:
        raise RunFailure(Failure.GUEST_UNRESPONSIVE, f"{udid} unhealthy /health response: {exc}") from exc


def _hosted_timeout(replace_dead: bool, env: dict[str, str]) -> int | None:
    """Match RunOptions.hosted_timeout, including the legacy variable and u64 range."""
    hosted = "XSIM_XCTEST_HOSTED_TIMEOUT_SECS"
    legacy = "XSIM_XCTEST_TIMEOUT_SECS"
    selected = None
    for key in (hosted, legacy):
        if key not in env:
            continue
        digits = env[key].strip().lstrip("0")
        if digits.isascii() and digits.isdigit() and len(digits) <= 20 and (seconds := int(digits)) < 2**64:
            selected = selected or seconds
            continue
        action = f"trying {legacy}" if key == hosted else "ignoring it"
        print(f"xsim: warning: invalid {key} (expected positive seconds), {action}", file=sys.stderr)
    return selected or (120 if replace_dead else None)


def _run_command(
    args: argparse.Namespace, udid: str, cmd: list[str], env: dict[str, str], *, limit: int | None = None
) -> subprocess.CompletedProcess[str]:
    if limit is None:
        limit = args.command_timeout
    deadline = time.monotonic() + limit if limit is not None else None
    with subprocess.Popen(
        cmd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        errors="replace",
        start_new_session=True,
    ) as proc:
        while True:
            try:
                timeout = None if deadline is None else max(0, min(args.watchdog_timeout, deadline - time.monotonic()))
                out, err = proc.communicate(timeout=timeout)
                return subprocess.CompletedProcess(cmd, proc.returncode, out, err)
            except subprocess.TimeoutExpired:
                if deadline is None:
                    raise
                try:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError(f"runner on {udid} timed out")
                    if args.replace_dead:
                        probe_device_watchdog(args.state_dir, udid, min(args.watchdog_timeout, remaining))
                except Exception as exc:
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(proc.pid, signal.SIGTERM)
                    try:
                        out, err = proc.communicate(timeout=0.5)
                    except subprocess.TimeoutExpired:
                        with contextlib.suppress(ProcessLookupError):
                            os.killpg(proc.pid, signal.SIGKILL)
                        out, err = proc.communicate()
                    raise RunFailure(failure_kind(exc), f"{exc}\n{out}\n{err}") from exc


def _artifacts(state: Path, root: Path, case: TestOutcome, ident: str, raw: str) -> list[str]:
    slug = re.sub(r"[^a-zA-Z0-9_-]", "_", ident[:100])
    key = hashlib.sha256(f"{case.target}/{ident}/{case.shard_index}".encode()).hexdigest()[:12]
    folder = root / f"{slug}-{key}" / f"attempt-{case.attempts}"
    folder.mkdir(parents=True, exist_ok=True)
    device = state / "devices" / case.device_udid
    with (folder / "runner.log").open("wb") as log:
        log.write(raw.encode(errors="replace"))
        for directory in (device / "session/logs", device / "host-logs"):
            for path in sorted(directory.glob("*.log")):
                if path.is_symlink() or not path.is_file():
                    continue
                with contextlib.suppress(OSError), path.open("rb") as source:
                    source.seek(max(0, path.stat().st_size - 16384))
                    log.write(f"\n--- {path} ---\n".encode() + source.read(16384))
    names = ["runner.log", "a11y.json"]
    try:
        sock = Path(_session(state, case.device_udid)["socket_dir"]) / "serve.sock"
        try:
            image = unix_get(sock, "/screenshot.png", 2)
        except (ValueError, OSError) as exc:
            with (folder / "runner.log").open("a") as log:
                print(f"\nscreenshot unavailable: {exc}", file=log)
        else:
            (folder / "screenshot.png").write_bytes(image)
            names.append("screenshot.png")
        # A test that never used accessibility starts it with this snapshot.
        snapshot = json.loads(unix_get(sock, "/a11y/snapshot", 20))
    except (KeyError, ValueError, OSError) as exc:
        snapshot = {"error": str(exc)}
    (folder / "a11y.json").write_text(json.dumps(snapshot))
    return [str((folder / name).relative_to(root)) for name in names]


FLEET_ERRORS = (OSError, ValueError, KeyError, TypeError)


def _available(state: Path, udid: str) -> bool:
    if not _valid_id(udid):
        return False
    base = state / "fleet/leases"
    try:
        base.mkdir(parents=True, exist_ok=True)
        fd = os.open(base / f"{udid}.lock", os.O_CREAT | os.O_RDWR, 0o600)
        with os.fdopen(fd, "rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            try:
                lease = _fleet_record(base / f"{udid}.json")
            except FileNotFoundError:
                return True
            return not _lease_active(lease, time.time() * 1000) or lease.get("owner_kind") == "simctl"
    except FLEET_ERRORS:
        return False


def _pool_slots(fleet: Path) -> Generator[tuple[Path, dict[str, Any]]]:
    for path in sorted((fleet / "pool").glob("*/*.json")):
        try:
            slot = _fleet_record(path)
            if isinstance(slot["udid"], str):
                yield path, slot
        except FLEET_ERRORS:
            continue


def _pool_devices(state: Path) -> list[str]:
    fleet = state / "fleet"
    registered: set[str] = set()
    devices: list[str] = []
    if fleet.is_dir():
        try:
            with (fleet / "fleet.lock").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_SH)
                for _, slot in _pool_slots(fleet):
                    registered.add(slot["udid"])
                    if slot.get("state") == "ready":
                        devices.append(slot["udid"])
        except OSError:
            return []
    devices.extend(
        p.parent.name for p in sorted((state / "devices").glob("*/session.json")) if p.parent.name not in registered
    )
    return [d for d in dict.fromkeys(devices) if _available(state, d)]


def _mark_faulted(state: Path, udid: str) -> None:
    fleet = state / "fleet"
    try:
        with (fleet / "fleet.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            for path, slot in _pool_slots(fleet):
                if slot["udid"] != udid:
                    continue
                tmp = path.with_suffix(f".{uuid.uuid4()}.tmp")
                try:
                    slot.update(
                        state="faulted", lease_id=None, consecutive_failures=slot.get("consecutive_failures", 0) + 1
                    )
                    tmp.write_text(json.dumps(slot))
                    tmp.replace(path)
                except FLEET_ERRORS as exc:
                    with contextlib.suppress(OSError):
                        tmp.unlink(missing_ok=True)
                    print(f"Cannot mark {path} faulted: {exc}", file=sys.stderr)
    except OSError as exc:
        print(f"Cannot lock fleet for {udid}: {exc}", file=sys.stderr)


@dataclass
class _Shard:
    args: argparse.Namespace
    index: int
    udid: str
    profiles: Path | None
    lease: FleetLeaseGuard | None
    replacements: list[dict[str, str]] = field(default_factory=list)
    exhausted: bool = False

    def _simctl(self, action: str) -> None:
        env = dict(os.environ, XSIM_STATE_DIR=str(self.args.state_dir.absolute()))
        if self.args.runtimes_dir:
            env["XSIM_RUNTIMES_DIR"] = str(self.args.runtimes_dir.absolute())
        subprocess.run(
            [self.args.xsim_bin or "xsim", "simctl", action, self.udid],
            env=env,
            capture_output=True,
            check=True,
            timeout=self.args.watchdog_timeout,
        )

    def prepare(self) -> None:
        state = self.args.state_dir
        if (state / "devices" / self.udid / "session.json").exists() and _session(state, self.udid).get("standby"):
            self._simctl("boot")
        if self.args.replace_dead:
            probe_device_watchdog(state, self.udid, self.args.watchdog_timeout)

    def confirmed_loss(self, kind: Failure) -> bool:
        if (
            not self.args.replace_dead
            or self.args.devices != "pool"
            or kind not in (Failure.DEVICE_LOSS, Failure.GUEST_UNRESPONSIVE, Failure.RUNNER_TIMEOUT)
        ):
            return False
        try:
            _session(self.args.state_dir, self.udid)
            probe_device_watchdog(self.args.state_dir, self.udid, self.args.watchdog_timeout)
        except FileNotFoundError as exc:
            return exc.filename == str(self.args.state_dir / "devices" / self.udid / "session.json")
        except RunFailure as exc:
            return exc.kind in (Failure.DEVICE_LOSS, Failure.GUEST_UNRESPONSIVE)
        except RUN_ERRORS:
            return False
        return False

    def _release_device(self, *, faulted: bool) -> None:
        if faulted:
            _mark_faulted(self.args.state_dir, self.udid)
        if self.lease:
            self.lease.release()
            self.lease = None
        if faulted:
            with contextlib.suppress(OSError, subprocess.SubprocessError):
                self._simctl("shutdown")

    def replace_dead(self, reason: str) -> bool:
        state = self.args.state_dir
        failed = self.udid
        self._release_device(faulted=True)
        for udid in _pool_devices(state):
            with self.args.lock:
                if udid in self.args.used:
                    continue
                self.args.used.add(udid)
            try:
                self.lease = acquire_fleet_lease(state, udid, self.args.run_id, self.index)
            except (RuntimeError, *FLEET_ERRORS):
                continue
            self.udid = udid
            try:
                self.prepare()
            except RUN_ERRORS as exc:
                print(f"Standby {udid}: {exc}", file=sys.stderr)
                self._release_device(faulted=self.confirmed_loss(failure_kind(exc)))
                continue
            self.replacements.append({"failed_udid": failed, "replacement_udid": udid, "reason": reason})
            return True
        self.exhausted = True
        self.udid = failed
        return False

    def failure(self, target: XctestTarget, name: str, message: str) -> TestOutcome:
        return TestOutcome(
            f"{target.target_name}/{name}",
            target.target_name,
            target.target_name,
            name,
            target.framework,
            "failed",
            0,
            self.udid,
            self.index,
            message,
        )

    def attempt(self, target: XctestTarget, ident: str, number: int) -> list[TestOutcome]:
        artifacts: list[str] = []
        completed: dict[str, TestOutcome] = {}
        prepared = False
        while True:
            kind = Failure.TEST
            try:
                if not prepared:
                    self.prepare()
                code, raw = _invoke(self.args, target, ident, self.udid, self.index, self.profiles)
                if code < 0 or code == 124:
                    interrupted = Failure.RUNNER_TIMEOUT if code == 124 else Failure.GUEST_UNRESPONSIVE
                    raise RunFailure(interrupted, f"runner exited {code}\n{raw}")
                parsed = parse_test_events(raw, self.udid, self.index)
                if not parsed or (code and not any(c.status == "failed" for c in parsed)):
                    name = "__runner_exit__" if parsed else "__zero_events__"
                    message = f"test runner exited {code}" if parsed else ZERO_EVENTS
                    print(f"{target.target_name}: {message} (exit {code})\n{raw.strip()}", file=sys.stderr)
                    parsed.append(self.failure(target, name, message))
            except RUN_ERRORS as exc:
                kind = failure_kind(exc)
                raw = str(exc)
                print(f"{target.target_name}: {kind.name}: {raw}", file=sys.stderr)
                parsed = [self.failure(target, "__runner_error__", raw)]
                if kind in (Failure.RUNNER_TIMEOUT, Failure.DEVICE_LOSS, Failure.GUEST_UNRESPONSIVE, Failure.ARTIFACT):
                    parsed.extend(parse_test_events(raw, self.udid, self.index))
            results = []
            for case in parsed:
                framework = target.framework if case.framework == "xctest" else case.framework
                item = replace(
                    case, target=target.target_name, framework=framework, attempts=number, artifacts=artifacts.copy()
                )
                if item.status == "failed" and self.args.artifacts_dir:
                    key = ident if item.name.startswith("__") else item.identifier
                    try:
                        item.artifacts.extend(_artifacts(self.args.state_dir, self.args.artifacts_dir, item, key, raw))
                    except RUN_ERRORS as exc:
                        print(f"{Failure.ARTIFACT.name} capture failed for {key}: {exc}", file=sys.stderr)
                results.append(item)
            if not self.confirmed_loss(kind) or not self.replace_dead(raw):
                for item in results:
                    completed.pop(item.identifier, None)
                return [*completed.values(), *results]
            completed.update((item.identifier, item) for item in results if item.status == "passed")
            prepared = True
            artifacts = results[0].artifacts
            number += 1

    def run(self, items: list[tuple[XctestTarget, str]]) -> list[TestOutcome]:
        outcomes: list[TestOutcome] = []
        try:
            for target, ident in items:
                if self.args.dry_run:
                    suite, name = _split_suite_name(ident)
                    outcomes.append(
                        TestOutcome(
                            ident,
                            target.target_name,
                            suite,
                            name,
                            target.framework,
                            "skipped",
                            0,
                            self.udid,
                            self.index,
                        )
                    )
                    continue
                if self.exhausted:
                    outcomes.append(self.failure(target, "__runner_error__", "no healthy replacement available"))
                    continue
                for case in self.attempt(target, ident, 1):
                    for _ in range(self.args.retries):
                        if case.status != "failed" or case.name.startswith("__") or self.exhausted:
                            break
                        retry = self.attempt(target, case.identifier, case.attempts + 1)
                        outcomes.extend(c for c in retry if c.identifier != case.identifier and c.status == "failed")
                        match = next((c for c in retry if c.identifier == case.identifier), None)
                        if match is None or match.status == "skipped":
                            case = replace(case, attempts=case.attempts + 1)
                            break
                        case = replace(
                            match,
                            flaky=match.status == "passed",
                            artifacts=case.artifacts + match.artifacts,
                            duration_ms=case.duration_ms + match.duration_ms,
                        )
                    outcomes.append(case)
        finally:
            if self.lease:
                self.lease.release()
        return outcomes


def _verify_held_leases(state_dir: Path, shards: list[tuple[int, str, list[tuple[XctestTarget, str]]]]) -> None:
    leases_dir = state_dir / "fleet" / "leases"
    for _idx, udid, _work in shards:
        json_path = leases_dir / f"{udid}.json"
        if not json_path.is_file():
            raise RuntimeError(f"Expected caller-held fleet lease metadata at {json_path}")


def _parse_args(argv: list[str] | None) -> tuple[argparse.Namespace, list[str]]:
    parser = argparse.ArgumentParser(description="Clean-room xsim XCTest/XCUITest/Swift Testing runner")
    parser.add_argument("--xctestrun", type=Path, required=True)
    parser.add_argument("--devices", required=True, help="Comma-separated UDIDs or pool")
    parser.add_argument("--state-dir", type=Path, required=True)
    parser.add_argument("--runtimes-dir", type=Path, required=False)
    parser.add_argument("--xsim-bin")
    parser.add_argument("--sdk-root", type=Path)
    parser.add_argument("--run-id")
    parser.add_argument("--leases-held", action="store_true", help="Caller already holds fleet/leases/<udid>")
    parser.add_argument("--shards", type=int, help="Expected shard count (>= 1)")
    parser.add_argument("--result-bundle", type=Path)
    parser.add_argument("--junit", "--junit-xml", dest="junit", type=Path)
    parser.add_argument("--lcov", type=Path)
    parser.add_argument("--coverage", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--only-testing", action="append", default=[])
    parser.add_argument("--skip-testing", action="append", default=[])
    parser.add_argument("--retries", type=int, choices=range(6), default=0)
    parser.add_argument("--watchdog-timeout", type=int, choices=range(1, 121), default=10, metavar="SECS")
    parser.add_argument("--replace-dead", action="store_true")
    parser.add_argument("--artifacts-dir", type=Path)
    parser.add_argument("--html-report", type=Path)
    parser.add_argument("--json", "-j", action="store_true")
    args = parser.parse_args(argv)
    if args.run_id is not None and not _valid_id(args.run_id):
        parser.error("--run-id must match [A-Za-z0-9_.-]+ and cannot be . or ..")
    if args.leases_held and args.replace_dead:
        parser.error("--replace-dead requires runner-owned leases")

    if args.shards is not None and args.shards < 1:
        parser.error("--shards must be >= 1")

    args.xctestrun = args.xctestrun.absolute()
    devices = (
        _pool_devices(args.state_dir)
        if args.devices == "pool"
        else list(dict.fromkeys(d.strip() for d in args.devices.split(",") if d.strip()))
    )
    if not devices or any(not _valid_id(d) for d in devices):
        parser.error("Expected one or more available devices")
    if args.shards is not None:
        devices = devices[: args.shards]
    args.command_timeout = _hosted_timeout(args.replace_dead, dict(os.environ))
    return args, devices


def _execute(
    args: argparse.Namespace, devices: list[str], targets: list[XctestTarget]
) -> tuple[list[TestOutcome], list[dict[str, str]], Path | None]:
    items = expand_targets_to_cases(targets, args.only_testing, args.skip_testing)
    shards = build_shards(items, devices)

    run_id = args.run_id or f"run-{uuid.uuid4()}"
    args.run_id = run_id
    args.used = {d for _, d, _ in shards}
    args.lock = threading.Lock()
    profraw_dir = (args.state_dir / "fleet" / "profraw" / run_id) if (args.coverage or args.lcov) else None
    if profraw_dir is not None:
        profraw_dir.mkdir(parents=True, exist_ok=True)

    leases: list[FleetLeaseGuard] = []
    outcomes: list[TestOutcome] = []
    workers: list[_Shard] = []
    try:
        if args.leases_held:
            _verify_held_leases(args.state_dir, shards)
        for idx, udid, _work in shards:
            lease = None
            if not args.leases_held:
                lease = acquire_fleet_lease(args.state_dir, udid, run_id, idx)
                leases.append(lease)
            workers.append(_Shard(args, idx, udid, profraw_dir, lease))
        with ThreadPoolExecutor(max_workers=len(shards)) as pool:
            jobs = [pool.submit(worker.run, shard[2]) for worker, shard in zip(workers, shards, strict=True)]
            for job in jobs:
                outcomes.extend(job.result())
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

    replacements = [event for worker in workers for event in worker.replacements]
    return outcomes, replacements, profraw_dir


def _coverage(
    args: argparse.Namespace,
    targets: list[XctestTarget],
    outcomes: list[TestOutcome],
    profraw_dir: Path | None,
    udid: str,
) -> CoverageStats | None:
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
                        udid,
                        0,
                        str(exc),
                    )
                )

    return cov_stats


def main(argv: list[str] | None = None) -> int:
    args, devices = _parse_args(argv)
    _fmt, targets = parse_xctestrun(args.xctestrun, guest=not args.dry_run)
    started = time.monotonic()
    outcomes, replacements, profraw_dir = _execute(args, devices, targets)
    cov_stats = _coverage(args, targets, outcomes, profraw_dir, devices[0])
    summary = build_summary(args.run_id, outcomes, cov_stats, replacements)
    if not args.dry_run:
        summary["duration_ms"] = round((time.monotonic() - started) * 1000)
    if args.result_bundle is not None:
        write_xcresult(args.result_bundle, summary)
    if args.junit is not None:
        write_junit_xml(args.junit, outcomes)
    if args.html_report:
        write_html(args.html_report, summary, args.artifacts_dir)
    if args.json:
        print(json.dumps(summary))
    else:
        print(
            json.dumps(
                {
                    "run_id": args.run_id,
                    "total": len(outcomes),
                    "failed": summary["failed_count"],
                    "flaky_count": summary["flaky_count"],
                    "device_replacements": replacements,
                }
            )
        )
    return int(summary["failed_count"] > 0)


if __name__ == "__main__":
    sys.exit(main())
