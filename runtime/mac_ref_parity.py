#!/usr/bin/env python3
"""Automated macOS `xcrun simctl` & SDK reference differential parity suite for `xsim`."""

from __future__ import annotations

import argparse
import json
import os
import plistlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
from collections.abc import Sequence
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import corpus_sources  # noqa: E402

FIXTURES_DIR = REPO_ROOT / "crates" / "xsim-simctl" / "fixtures"
CORPUS_MANIFEST_PATH = REPO_ROOT / "runtime" / "corpus_manifest.json"
SDK_MATRIX_PATH = FIXTURES_DIR / "sdk_framework_matrix.json"
STAGE_I_CONTRACTS_PATH = FIXTURES_DIR / "stage_i_contracts.json"

UUID_RE = re.compile(r"^[0-9A-F]{8}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{12}$")
HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
VALID_TIERS = {"tier1-release-blocking", "tier2-v1x", "tier3-intentional-unsupported"}
VALID_BACKINGS = {
    "xsim-metal-vulkan",
    "xsim-host-bridge",
    "apple-dyld-overlay",
    "apple-runtime-graceful",
    "truthful-refusal",
}


@dataclass(frozen=True)
class ParityCheckOutcome:
    """Single differential or schema parity check result."""

    name: str
    passed: bool
    detail: str


class ParityFailureError(AssertionError):
    """Raised when a parity check detects schema, output, or exit-code drift."""


def _read_proc_starttime(pid: int) -> int | None:
    stat_path = Path(f"/proc/{pid}/stat")
    try:
        raw = stat_path.read_text(encoding="utf-8")
    except OSError:
        return None
    rparen = raw.rfind(")")
    if rparen < 0:
        return None
    fields = raw[rparen + 2 :].split()
    if len(fields) <= 19:
        return None
    try:
        return int(fields[19])
    except ValueError:
        return None


def _default_xsim_bin() -> Path | None:
    for rel in ("target/debug/xsim", "target/release/xsim"):
        candidate = REPO_ROOT / rel
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def _default_sdk_frameworks_dir(*, allow_host_probe: bool = False) -> Path | None:
    """Resolve optional SDK Frameworks dir only from explicit env override or opt-in host probe."""
    env_dir = os.environ.get("XSIM_LIVE_SDK_FRAMEWORKS_DIR", "").strip()
    if env_dir:
        return Path(env_dir)
    if not allow_host_probe:
        return None
    candidate = (
        Path.home()
        / ".swiftpm/swift-sdks/darwin.artifactbundle/Developer/Platforms"
        / "iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk/System/Library/Frameworks"
    )
    return candidate if candidate.is_dir() else None


def _resolve_live_sdk_frameworks_dir(
    *,
    explicit_dir: Path | None,
    live_sdk: bool,
    offline: bool,
) -> Path | None:
    """Select SDK frameworks directory without probing host ~/.swiftpm in default/offline runs."""
    if explicit_dir is not None:
        return explicit_dir
    if offline:
        return None
    return _default_sdk_frameworks_dir(allow_host_probe=live_sdk)


def _assert(cond: bool, msg: str) -> None:
    if not cond:
        raise ParityFailureError(msg)


def _assert_json_keys_match(expected: Any, actual: Any, ctx: str) -> None:
    if isinstance(expected, dict):
        _assert(isinstance(actual, dict), f"{ctx}: expected dict, got {type(actual).__name__}")
        exp_keys = set(expected.keys())
        act_keys = set(actual.keys())
        _assert(exp_keys == act_keys, f"{ctx}: key mismatch expected={sorted(exp_keys)} actual={sorted(act_keys)}")
        for k, ev in expected.items():
            if isinstance(ev, dict) and k != "GroupContainers":
                _assert_json_keys_match(ev, actual[k], f"{ctx}.{k}")
    elif isinstance(expected, list) and expected and isinstance(actual, list) and actual:
        _assert_json_keys_match(expected[0], actual[0], f"{ctx}[0]")


def validate_corpus_manifest(manifest_path: Path = CORPUS_MANIFEST_PATH) -> ParityCheckOutcome:
    """Verify shipping OSS iOS apps, SHA-1 commits, licenses, and `CORPUS_SPECS` parity."""
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    _assert(manifest.get("runtime_version") == "26.5", "manifest runtime_version != 26.5")
    apps = manifest.get("apps", [])
    _assert(isinstance(apps, list) and len(apps) >= 42, f"expected >= 42 corpus apps, got {len(apps)}")
    shipping = [a for a in apps if a.get("category") == "shipping-ios-app"]
    oss = [a for a in apps if a.get("category") == "github-oss"]
    fw = [a for a in apps if a.get("category") == "framework-probe"]
    _assert(len(oss) >= 20, f"expected >= 20 github-oss entries, got {len(oss)}")
    _assert(len(fw) >= 16, f"expected >= 16 framework-probe entries, got {len(fw)}")
    _assert(len(shipping) >= 6, f"expected >= 6 shipping-ios-app entries, got {len(shipping)}")
    for entry in [*oss, *shipping]:
        commit = str(entry.get("commit", ""))
        _assert(bool(HEX40_RE.match(commit)), f"{entry.get('slug')}: invalid 40-hex commit {commit!r}")
        url = str(entry.get("url", ""))
        _assert(url.startswith("https://github.com/"), f"{entry.get('slug')}: unexpected url {url!r}")
        _assert(bool(entry.get("license")), f"{entry.get('slug')}: missing license")
    slugs = [str(a["slug"]) for a in apps]
    bundle_ids = [str(a["bundle_id"]) for a in apps]
    _assert(len(set(slugs)) == len(apps), "duplicate corpus slugs found")
    _assert(len(set(bundle_ids)) == len(apps), "duplicate corpus bundle_ids found")
    _assert(set(slugs) == set(corpus_sources.CORPUS_SPECS.keys()), "corpus_manifest vs CORPUS_SPECS drift")
    return ParityCheckOutcome(
        name="corpus_manifest_shipping_apps",
        passed=True,
        detail=f"total={len(apps)} oss={len(oss)} fw={len(fw)} shipping={len(shipping)}",
    )


def validate_sdk_framework_matrix(
    *,
    matrix_path: Path = SDK_MATRIX_PATH,
    manifest_path: Path = CORPUS_MANIFEST_PATH,
    sdk_frameworks_dir: Path | None = None,
) -> ParityCheckOutcome:
    """Verify the 288-framework iPhoneSimulator SDK matrix and cross-check corpus & optional on-disk SDK."""
    matrix = json.loads(matrix_path.read_text(encoding="utf-8"))
    _assert(matrix.get("schema") == "xsim-sdk-framework-matrix-v1", "unexpected sdk matrix schema")
    rows = matrix.get("frameworks", [])
    _assert(isinstance(rows, list) and len(rows) == 288, f"expected 288 frameworks, got {len(rows)}")
    _assert(matrix.get("framework_total") == len(rows), "framework_total mismatch")

    seen: set[str] = set()
    tier_counts: dict[str, int] = {t: 0 for t in VALID_TIERS}
    by_name: dict[str, dict[str, Any]] = {}
    for row in rows:
        name = str(row.get("framework", ""))
        _assert(bool(name) and name not in seen, f"duplicate/empty framework {name!r}")
        seen.add(name)
        tier = str(row.get("tier", ""))
        _assert(tier in VALID_TIERS, f"{name}: invalid tier {tier!r}")
        backing = str(row.get("backing", ""))
        _assert(backing in VALID_BACKINGS, f"{name}: invalid backing {backing!r}")
        tier_counts[tier] += 1
        by_name[name] = row

    _assert(matrix.get("tier_counts") == tier_counts, f"tier_counts mismatch: {tier_counts}")

    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    expected_corpus: dict[str, list[str]] = {}
    for app in manifest.get("apps", []):
        slug = str(app["slug"])
        for fw in app.get("frameworks", []):
            _assert(fw in by_name, f"corpus app {slug} references unknown SDK framework {fw!r}")
            expected_corpus.setdefault(fw, []).append(slug)

    covered_count = 0
    for fw, row in by_name.items():
        exp_slugs = expected_corpus.get(fw, [])
        _assert(
            bool(row.get("corpus_covered")) == bool(exp_slugs),
            f"{fw}: corpus_covered={row.get('corpus_covered')} mismatch manifest slugs={exp_slugs}",
        )
        _assert(
            list(row.get("corpus_slugs", [])) == exp_slugs,
            f"{fw}: corpus_slugs mismatch {row.get('corpus_slugs')} vs {exp_slugs}",
        )
        if exp_slugs:
            covered_count += 1
    _assert(matrix.get("corpus_covered_count") == covered_count, "corpus_covered_count mismatch")

    sdk_note = "sdk-disk=skipped"
    if sdk_frameworks_dir is not None:
        _assert(sdk_frameworks_dir.is_dir(), f"SDK frameworks dir not found: {sdk_frameworks_dir}")
        on_disk = {p.name[: -len(".framework")] for p in sdk_frameworks_dir.iterdir() if p.name.endswith(".framework")}
        _assert(on_disk == seen, f"SDK disk delta missing={sorted(on_disk - seen)} extra={sorted(seen - on_disk)}")
        sdk_note = f"sdk-disk={len(on_disk)}-exact"

    return ParityCheckOutcome(
        name="sdk_framework_matrix_288",
        passed=True,
        detail=f"frameworks=288 tiers={tier_counts} corpus_covered={covered_count} {sdk_note}",
    )


def validate_stage_i_contracts(contracts_path: Path = STAGE_I_CONTRACTS_PATH) -> ParityCheckOutcome:
    """Validate declarative Stage I macOS reference contract schema and referenced fixture files."""
    data = json.loads(contracts_path.read_text(encoding="utf-8"))
    _assert(data.get("schema") == "xsim-mac-ref-contracts-v1", "unexpected stage_i_contracts schema")
    codes = data.get("exit_codes", {})
    _assert(codes.get("EXIT_OK") == 0, "EXIT_OK != 0")
    _assert(codes.get("EXIT_USAGE") == 117, "EXIT_USAGE != 117")
    _assert(codes.get("EXIT_INVALID_STATE") == 149, "EXIT_INVALID_STATE != 149")
    _assert(codes.get("EXIT_INVALID_DEVICE") == 148, "EXIT_INVALID_DEVICE != 148")
    verbs = data.get("verb_contracts", [])
    _assert(len(verbs) >= 9, "expected >= 9 Stage I verb contracts")
    for spec in verbs:
        for key in ("mac_ref_fixture", "json_fixture", "plist_fixture"):
            rel = spec.get(key)
            if rel is not None:
                _assert((FIXTURES_DIR / str(rel)).is_file(), f"missing fixture {rel}")
    return ParityCheckOutcome(
        name="stage_i_contracts_fixtures",
        passed=True,
        detail=f"contracts={len(verbs)} exit_codes={len(codes)}",
    )


def _seed_prepared_runtime(root: Path) -> tuple[Path, Path, Path, dict[str, str]]:
    apple = root / "apple"
    runtimes = root / "runtimes"
    state = root / "state"
    prepared = runtimes / "ios-26.5"
    rt_root = root / "runtime-root"
    coresim = root / "coresim"
    overlay = root / "overlay"
    sys_app = rt_root / "Applications" / "Settings.app"
    for d in (apple, prepared, state, sys_app, coresim, overlay):
        d.mkdir(parents=True, exist_ok=True)
    info = {
        "CFBundleIdentifier": "com.apple.Preferences",
        "CFBundleName": "Preferences",
        "CFBundleExecutable": "Preferences",
        "CFBundleVersion": "1.0",
    }
    (sys_app / "Info.plist").write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_XML))
    manifest = {
        "schema": "xsim-prepared-runtime-v1",
        "engine": "podman",
        "image": "localhost/xsim-runtime:v1-dev",
        "runtime_root": str(rt_root),
        "runtime_version": "26.5",
        "runtime_build": "23F77",
        "coresim": {
            "coresim_root": str(coresim),
            "coresimulator_version": "1051.55",
            "device_type_name": "iPhone 17e",
            "model_identifier": "iPhone18,5",
        },
        "catalog": {"catalog_sha256": "catsha", "entitlements_sha256": "entsha"},
        "overlay": {"overlay_dir": str(overlay)},
    }
    (prepared / "prepared-manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    env = dict(os.environ)
    env["XSIM_APPLE_STORE"] = str(apple)
    env["XSIM_RUNTIMES_DIR"] = str(runtimes)
    env["XSIM_STATE_DIR"] = str(state)
    return apple, runtimes, state, env


def _seed_devices(state: Path, udid: str, watch_udid: str | None) -> None:
    devices_dir = state / "devices"
    devices_dir.mkdir(parents=True, exist_ok=True)
    devices = [
        {
            "udid": udid,
            "name": "iPhone 17e",
            "device_type_identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e",
            "runtime_identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
            "created_at_epoch_s": 1,
            "last_booted_at": None,
        },
    ]
    if watch_udid is not None:
        devices.append(
            {
                "udid": watch_udid,
                "name": "Apple Watch Series 10 (46mm)",
                "device_type_identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm",
                "runtime_identifier": "com.apple.CoreSimulator.SimRuntime.watchOS-26-5",
                "created_at_epoch_s": 2,
                "last_booted_at": None,
            }
        )
    device_set = {
        "schema": "xsim-device-set-v1",
        "devices": devices,
        "pairs": [],
    }
    (devices_dir / "device_set.json").write_text(json.dumps(device_set, indent=2), encoding="utf-8")


def _seed_sample_app_and_env(state: Path, udid: str) -> Path:
    dev_dir = state / "devices" / udid
    session_dir = dev_dir / "session"
    data_dir = session_dir / "device" / "data"
    app_dir = data_dir / "Containers" / "Bundle" / "Application" / "APP1" / "SampleApp.app"
    app_data = data_dir / "Containers" / "Data" / "Application" / "DATA1"
    grp_data = data_dir / "Containers" / "Shared" / "AppGroup" / "GRP1"
    for d in (session_dir, app_dir, app_data, grp_data):
        d.mkdir(parents=True, exist_ok=True)
    (app_dir / "Info.plist").write_bytes(
        plistlib.dumps(
            {
                "CFBundleIdentifier": "com.example.SampleApp",
                "CFBundleDisplayName": "SampleApp",
                "CFBundleName": "SampleApp",
                "CFBundleExecutable": "SampleApp",
                "CFBundleVersion": "1.0",
            },
            fmt=plistlib.FMT_XML,
        )
    )
    (app_data / ".com.apple.mobile_container_manager.metadata.plist").write_bytes(
        plistlib.dumps({"MCMMetadataIdentifier": "com.example.SampleApp"}, fmt=plistlib.FMT_XML)
    )
    (grp_data / ".com.apple.mobile_container_manager.metadata.plist").write_bytes(
        plistlib.dumps({"MCMMetadataIdentifier": "group.com.example.shared"}, fmt=plistlib.FMT_XML)
    )
    spawn_env = {
        "sim_label": "parity",
        "overlay_darwin": "/overlay",
        "helpers_darwin": "/helpers",
        "liblaunch_sim": "/usr/lib/system/liblaunch_sim.dylib",
        "data_darwin": "/data",
        "logs_darwin": "/logs",
        "env": {"XSIM_PARITY_VAR": "parity-ok"},
    }
    (session_dir / "spawn-env.json").write_text(json.dumps(spawn_env, indent=2), encoding="utf-8")
    return session_dir


def _run_xsim(
    xsim_bin: Path,
    env: dict[str, str],
    args: Sequence[str],
    *,
    stdin_text: str | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(xsim_bin), *args],
        env=env,
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=20,
    )


class _UnixHealthServer:
    """Ephemeral `serve.sock` HTTP `/health` endpoint for booted parity tests."""

    def __init__(self, sock_path: Path) -> None:
        self.sock_path = sock_path
        self._stop = threading.Event()
        self._srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        if sock_path.exists():
            sock_path.unlink()
        self._srv.bind(str(sock_path))
        self._srv.listen(8)
        self._srv.settimeout(0.05)
        self._thread = threading.Thread(target=self._serve, daemon=True)

    def __enter__(self) -> _UnixHealthServer:
        self._thread.start()
        return self

    def __exit__(self, *_: Any) -> None:
        self._stop.set()
        self._thread.join(timeout=1.0)
        self._srv.close()

    def _serve(self) -> None:
        body = b'{"ok":true,"frames_received":0,"input_connected":true}'
        resp = (
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
            + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode("ascii")
            + body
        )
        while not self._stop.is_set():
            try:
                conn, _ = self._srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            with conn:
                conn.recv(512)
                conn.sendall(resp)


def _verify_list_and_lifecycle_cli(
    xsim_bin: Path,
    env: dict[str, str],
    state: Path,
    udid: str,
    watch_udid: str,
    tmp_dir: Path,
) -> list[ParityCheckOutcome]:
    outcomes: list[ParityCheckOutcome] = []

    res_full = _run_xsim(xsim_bin, env, ["simctl", "list", "--json"])
    _assert(res_full.returncode == 0 and res_full.stderr == "", f"list --json failed: {res_full.stderr}")
    act_full = json.loads(res_full.stdout)
    exp_full = json.loads((FIXTURES_DIR / "list_full.json").read_text(encoding="utf-8"))
    _assert_json_keys_match(exp_full, act_full, "list_full")
    outcomes.append(ParityCheckOutcome("simctl_list_full_json", True, "top-level and nested schema match"))

    for filter_name, fix_name in (
        ("devices", "list_devices.json"),
        ("runtimes", "list_runtimes.json"),
        ("devicetypes", "list_devicetypes.json"),
    ):
        r = _run_xsim(xsim_bin, env, ["simctl", "list", filter_name, "--json"])
        _assert(r.returncode == 0, f"list {filter_name} failed: {r.stderr}")
        exp = json.loads((FIXTURES_DIR / fix_name).read_text(encoding="utf-8"))
        _assert_json_keys_match(exp, json.loads(r.stdout), f"list_{filter_name}")
    outcomes.append(ParityCheckOutcome("simctl_list_filters_json", True, "devices/runtimes/devicetypes match"))

    r_txt = _run_xsim(xsim_bin, env, ["simctl", "list"])
    _assert(r_txt.returncode == 0, "list text failed")
    for header in ("== Device Types ==", "== Runtimes ==", "== Devices ==", "== Device Pairs =="):
        _assert(header in r_txt.stdout, f"missing text section {header}")

    cloned = _run_xsim(xsim_bin, env, ["simctl", "clone", udid, "ParityClone"])
    _assert(cloned.returncode == 0, f"clone failed: {cloned.stderr}")
    _assert(bool(UUID_RE.match(cloned.stdout.strip())), f"clone output not UUID: {cloned.stdout!r}")

    miss_clone = _run_xsim(xsim_bin, env, ["simctl", "clone", "00000000-0000-4000-8000-000000000000", "Bad"])
    _assert(miss_clone.returncode == 148, f"expected 148 on missing device, got {miss_clone.returncode}")
    outcomes.append(ParityCheckOutcome("simctl_clone_and_missing_exit", True, "exit 0 UUID + exit 148"))

    _seed_devices(state, udid, watch_udid)
    pair_out = _run_xsim(xsim_bin, env, ["simctl", "pair", watch_udid, udid])
    _assert(pair_out.returncode == 0, f"pair failed: {pair_out.stderr}")
    pair_udid = pair_out.stdout.strip()
    _assert(bool(UUID_RE.match(pair_udid)), f"pair stdout not UUID: {pair_udid!r}")

    lp_json = _run_xsim(xsim_bin, env, ["simctl", "list", "pairs", "--json"])
    _assert(lp_json.returncode == 0, "list pairs --json failed")
    lp_data = json.loads(lp_json.stdout)
    exp_pairs = json.loads((FIXTURES_DIR / "list_pairs.json").read_text(encoding="utf-8"))
    exp_sample_pair = next(iter(exp_pairs["pairs"].values()))
    act_pair = lp_data["pairs"].get(pair_udid)
    _assert(act_pair is not None, "newly paired udid absent from list pairs --json")
    _assert_json_keys_match(exp_sample_pair, act_pair, "list_pairs")

    _assert(_run_xsim(xsim_bin, env, ["simctl", "pair_activate", pair_udid]).returncode == 0, "pair_activate failed")
    _assert(_run_xsim(xsim_bin, env, ["simctl", "unpair", pair_udid]).returncode == 0, "unpair failed")
    outcomes.append(ParityCheckOutcome("simctl_pair_lifecycle", True, "pair/list_pairs/pair_activate/unpair match"))

    der_path = tmp_dir / "root.der"
    der_path.write_bytes(bytes([0x30, 0x08, 0x02, 0x01, 0x01, 0x04, 0x03, 0x61, 0x62, 0x63]))
    bad_path = tmp_dir / "bad.der"
    bad_path.write_bytes(b"not-der")
    _assert(
        _run_xsim(xsim_bin, env, ["simctl", "keychain", udid, "add-root-cert", str(der_path)]).returncode == 0,
        "keychain add-root-cert failed",
    )
    _assert(
        _run_xsim(xsim_bin, env, ["simctl", "keychain", udid, "add-cert", str(bad_path)]).returncode == 22,
        "invalid cert expected exit 22",
    )
    _assert(
        _run_xsim(xsim_bin, env, ["simctl", "keychain", udid, "bogus"]).returncode == 117,
        "invalid keychain action expected exit 117",
    )
    _assert(
        _run_xsim(xsim_bin, env, ["simctl", "keychain", udid, "reset"]).returncode == 0,
        "keychain reset failed",
    )
    outcomes.append(ParityCheckOutcome("simctl_keychain_parity", True, "add-root-cert/reset + exit 1/64 validation"))
    return outcomes


def _verify_booted_listapps_getenv_and_rpc_mcp(
    xsim_bin: Path,
    env: dict[str, str],
    state: Path,
    udid: str,
    tmp_dir: Path,
) -> list[ParityCheckOutcome]:
    outcomes: list[ParityCheckOutcome] = []
    _assert(
        _run_xsim(xsim_bin, env, ["simctl", "listapps", udid]).returncode == 149,
        "listapps on shutdown expected 149",
    )
    # A Mac also knows the home folder of a stopped simulator.
    home = _run_xsim(xsim_bin, env, ["simctl", "getenv", udid, "HOME"])
    _assert(
        home.returncode == 0 and f"/{udid}/" in home.stdout and home.stdout.endswith("/data\n"),
        f"getenv HOME on shutdown mismatch: {home}",
    )

    session_dir = _seed_sample_app_and_env(state, udid)
    sock_dir = tmp_dir / "sock"
    sock_dir.mkdir(parents=True, exist_ok=True)
    with _UnixHealthServer(sock_dir / "serve.sock"):
        rec = {
            "udid": udid,
            "engine": "podman",
            "container_name": "xsim-parity-mock",
            "container_pid": os.getpid(),
            "container_starttime": _read_proc_starttime(os.getpid()),
            "standby": False,
            "socket_dir": str(sock_dir),
            "session_dir": str(session_dir),
        }
        (state / "devices" / udid / "session.json").write_text(json.dumps(rec, indent=2), encoding="utf-8")

        la_json = _run_xsim(xsim_bin, env, ["simctl", "listapps", udid, "--json"])
        _assert(la_json.returncode == 0 and la_json.stderr == "", f"booted listapps --json failed: {la_json.stderr}")
        exp_la = json.loads((FIXTURES_DIR / "listapps.json").read_text(encoding="utf-8"))["com.example.SampleApp"]
        act_la = json.loads(la_json.stdout).get("com.example.SampleApp")
        _assert(act_la is not None, "SampleApp missing from listapps --json")
        _assert_json_keys_match(exp_la, act_la, "listapps")

        la_plist = _run_xsim(xsim_bin, env, ["simctl", "listapps", udid])
        _assert(
            la_plist.returncode == 0 and "ApplicationType = User;" in la_plist.stdout,
            "listapps OpenStep plist mismatch",
        )

        ge_hit = _run_xsim(xsim_bin, env, ["simctl", "getenv", udid, "XSIM_PARITY_VAR"])
        _assert(
            ge_hit.returncode == 0 and ge_hit.stdout == "parity-ok\n" and ge_hit.stderr == "",
            f"getenv hit mismatch: {ge_hit}",
        )
        ge_miss = _run_xsim(xsim_bin, env, ["simctl", "getenv", udid, "ABSENT_PARITY_VAR"])
        _assert(
            ge_miss.returncode == 0 and ge_miss.stdout == "" and ge_miss.stderr == "'ABSENT_PARITY_VAR' not found\n",
            f"getenv miss mismatch: {ge_miss}",
        )
    outcomes.append(ParityCheckOutcome("simctl_booted_listapps_getenv", True, "listapps JSON+plist & getenv hit/miss"))

    rpc_disc = _run_xsim(xsim_bin, env, ["rpc", "--list"])
    _assert(rpc_disc.returncode == 0 and rpc_disc.stderr == "", "rpc --list failed")
    rpc_methods = {m["name"] for m in json.loads(rpc_disc.stdout).get("methods", [])}
    _assert(
        {"sim.list", "sim.clone", "sim.pair", "sim.keychain", "sim.listapps", "sim.getenv"} <= rpc_methods,
        "rpc missing Stage I methods",
    )

    mcp_tools = _run_xsim(xsim_bin, env, ["mcp", "--tools"])
    _assert(mcp_tools.returncode == 0 and mcp_tools.stderr == "", "mcp --tools failed")
    tools = json.loads(mcp_tools.stdout).get("tools", [])
    tool_names = {t["name"] for t in tools}
    _assert(
        {"sim_list", "sim_clone", "sim_pair", "sim_keychain", "sim_listapps", "sim_getenv"} <= tool_names,
        "mcp missing Stage I tools",
    )

    mcp_init = json.dumps(
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}
    )
    mcp_call_req = json.dumps(
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "sim_devices", "arguments": {}}}
    )
    mcp_stdin = f"{mcp_init}\n{mcp_call_req}\n"
    mcp_call = _run_xsim(xsim_bin, env, ["mcp"], stdin_text=mcp_stdin)
    _assert(mcp_call.returncode == 0 and mcp_call.stderr == "", "mcp stdio roundtrip failed")
    lines = [json.loads(ln) for ln in mcp_call.stdout.splitlines() if ln.strip()]
    _assert(
        len(lines) == 2 and lines[1]["result"]["isError"] is False,
        "mcp tools/call sim_devices failed",
    )
    outcomes.append(
        ParityCheckOutcome(
            "unified_command_table_rpc_mcp",
            True,
            f"rpc_methods={len(rpc_methods)} mcp_tools={len(tools)}",
        )
    )
    return outcomes


# Run with a device that does not exist, so nothing changes on either side.
MISSING_DEVICE_CALLS: tuple[tuple[str, ...], ...] = (
    ("bootstatus", "{}"),
    ("boot", "{}"),
    ("shutdown", "{}"),
    ("clone", "{}", "X"),
    ("getenv", "{}", "HOME"),
    ("listapps", "{}"),
    ("launch", "{}", "com.apple.Preferences"),
)


def _list_entries(payload: dict[str, Any]) -> dict[str, list[dict[str, Any]]]:
    """Return every entry of `simctl list --json` by its kind. Devices and pairs are nested in the original."""
    return {
        "device": [device for devices in payload.get("devices", {}).values() for device in devices],
        "devicetype": payload.get("devicetypes", []),
        "runtime": payload.get("runtimes", []),
        "pair": list(payload.get("pairs", {}).values()),
    }


def _list_differences(mac: dict[str, Any], xsim: dict[str, Any]) -> list[str]:
    """Compare keys only, because the simulators differ. A key is needed when all entries of the Mac have it."""
    found = [f"list: `{key}` is only on one side" for key in sorted(set(mac) ^ set(xsim))]
    mac_entries, xsim_entries = _list_entries(mac), _list_entries(xsim)
    for kind, ours in xsim_entries.items():
        theirs = [set(entry) for entry in mac_entries[kind]]
        if not theirs:
            continue
        needed, known = set.intersection(*theirs), set.union(*theirs)
        for keys in {frozenset(entry) for entry in ours}:
            found += [f"{kind}: `{key}` is missing in xsim" for key in sorted(needed - keys)]
            found += [f"{kind}: `{key}` is only in xsim" for key in sorted(keys - known)]
    return found


def run_ssh_differential(
    *,
    mac_ssh: str,
    xsim_bin: Path,
    env: dict[str, str],
    runner: Any = subprocess.run,
) -> list[ParityCheckOutcome]:
    """Run the same `simctl` commands on `mac_ssh` and here, and compare the keys of the lists and the exit codes."""

    def on_mac(args: Sequence[str]) -> subprocess.CompletedProcess[str]:
        return runner(["ssh", mac_ssh, "xcrun", "simctl", *args], capture_output=True, text=True, timeout=30)

    lists = []
    for side, result in (
        ("mac", on_mac(["list", "--json"])),
        ("xsim", _run_xsim(xsim_bin, env, ["simctl", "list", "--json"])),
    ):
        _assert(result.returncode == 0, f"{side} list failed: {result.stderr}")
        lists.append(json.loads(result.stdout))
    differences = _list_differences(*lists)

    for call in MISSING_DEVICE_CALLS:
        args = [arg.format("00000000-0000-4000-8000-000000000000") for arg in call]
        mac_code = on_mac(args).returncode
        # ssh reports its own failures as 255.
        _assert(mac_code != 255, f"ssh to {mac_ssh} failed")
        xsim_code = _run_xsim(xsim_bin, env, ["simctl", *args]).returncode
        if mac_code != xsim_code:
            differences.append(f"{call[0]} without a device: exit code {mac_code} on the Mac, {xsim_code} in xsim")
    return [
        ParityCheckOutcome(
            name=f"live_mac_ssh_diff:{mac_ssh}",
            passed=not differences,
            detail="; ".join(differences) or f"lists and {len(MISSING_DEVICE_CALLS)} exit codes agree",
        )
    ]


def run_parity_suite(
    *,
    xsim_bin: Path | None,
    sdk_frameworks_dir: Path | None,
    mac_ssh: str | None,
    manifest_only: bool,
) -> dict[str, Any]:
    """Execute full Mac-reference parity checks and return structured summary JSON."""
    outcomes: list[ParityCheckOutcome] = [
        validate_corpus_manifest(),
        validate_sdk_framework_matrix(sdk_frameworks_dir=sdk_frameworks_dir),
        validate_stage_i_contracts(),
    ]

    if not manifest_only:
        resolved_bin = xsim_bin or _default_xsim_bin()
        if resolved_bin is None or not resolved_bin.is_file():
            raise FileNotFoundError("xsim binary not found; pass --xsim-bin or build `cargo build --bin xsim` first")
        with tempfile.TemporaryDirectory(prefix="xsim-parity-") as td:
            root = Path(td)
            _, _, state, env = _seed_prepared_runtime(root)
            udid = "11111111-1111-4111-8111-111111111111"
            watch_udid = "22222222-2222-4222-8222-222222222222"
            _seed_devices(state, udid, None)
            outcomes.extend(_verify_list_and_lifecycle_cli(resolved_bin, env, state, udid, watch_udid, root))
            outcomes.extend(_verify_booted_listapps_getenv_and_rpc_mcp(resolved_bin, env, state, udid, root))
            if mac_ssh:
                outcomes.extend(run_ssh_differential(mac_ssh=mac_ssh, xsim_bin=resolved_bin, env=env))
            shutil.rmtree(root, ignore_errors=True)

    passed = sum(1 for o in outcomes if o.passed)
    failed = len(outcomes) - passed
    return {
        "schema": "xsim-mac-ref-parity-v1",
        "mode": "mac-ssh" if mac_ssh else ("manifest-only" if manifest_only else "offline"),
        "passed": passed,
        "failed": failed,
        "total": len(outcomes),
        "checks": [asdict(o) for o in outcomes],
    }


def _parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--offline",
        action="store_true",
        help="Run deterministic offline fixture & schema parity checks (default)",
    )
    parser.add_argument(
        "--manifest-only",
        action="store_true",
        help="Validate manifest, 288-framework matrix, and fixtures only",
    )
    parser.add_argument(
        "--mac-ssh",
        default=None,
        help="Optional `user@host` macOS SSH target for live `xcrun simctl` differential checks",
    )
    parser.add_argument(
        "--xsim-bin",
        type=Path,
        default=None,
        help="Path to `xsim` binary (defaults to target/debug/xsim or target/release/xsim)",
    )
    parser.add_argument(
        "--sdk-frameworks-dir",
        type=Path,
        default=None,
        help="Optional iPhoneSimulator.sdk Frameworks dir to diff against matrix",
    )
    parser.add_argument(
        "--live-sdk",
        action="store_true",
        help="Opt in to scanning host ~/.swiftpm Darwin SDK frameworks dir against the 288-framework matrix",
    )
    parser.add_argument("--out", type=Path, default=None, help="Optional output JSON report path")
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = _parse_args(argv)
    sdk_dir = _resolve_live_sdk_frameworks_dir(
        explicit_dir=args.sdk_frameworks_dir,
        live_sdk=bool(args.live_sdk),
        offline=bool(args.offline),
    )
    report = run_parity_suite(
        xsim_bin=args.xsim_bin,
        sdk_frameworks_dir=sdk_dir,
        mac_ssh=args.mac_ssh,
        manifest_only=bool(args.manifest_only),
    )
    rendered = json.dumps(report, indent=2) + "\n"
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8")
    sys.stdout.write(rendered)
    return 0 if int(report["failed"]) == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
