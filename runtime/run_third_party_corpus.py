#!/usr/bin/env python3
"""Dual-backend live Stage 4.3c third-party OSS + Apple framework corpus runner & report merger."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import shutil
import subprocess
import sys
import time
from collections.abc import Sequence
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime.prepare_runtime import resolve_ios_sim_sdk  # noqa: E402
from runtime.run_compat_suite import (  # noqa: E402
    MIN_FREE_BYTES,
    _collect_logs_for_audit,
    _read_boot_phases,
    _run_xsim,
    _wait_home_settled,
    analyze_png_metrics,
    compute_grid_mad,
    default_sdk_root,
    read_shm_frame_metrics,
)

SETTLE_3S_SLUGS: frozenset[str] = frozenset({"fw-webkit", "fw-mapkit", "fw-metal", "lottie-ios"})
GUEST_TMP_ROOT = "/Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp"
GUEST_DEVTOOLS_DIR = f"{GUEST_TMP_ROOT}/xsim-devtools"
GUEST_TESTS_DIR = f"{GUEST_TMP_ROOT}/xsim-tests"

DEVTOOLS_PUBLIC_FRAMEWORKS: tuple[str, ...] = (
    "XCTest.framework",
    "XCUIAutomation.framework",
    "Testing.framework",
    "_Testing_Foundation.framework",
    "_Testing_UIKit.framework",
    "_Testing_CoreGraphics.framework",
    "_Testing_CoreImage.framework",
    "_Testing_CoreTransferable.framework",
)
DEVTOOLS_PRIVATE_FRAMEWORKS: tuple[str, ...] = (
    "XCTestCore.framework",
    "XCTAutomationSupport.framework",
    "XCTestSupport.framework",
    "XCUnit.framework",
    "ResultDataPublisher.framework",
)
DEVTOOLS_USR_LIBS: tuple[str, ...] = (
    "libXCTestSwiftSupport.dylib",
    "lib_TestingInterop.dylib",
    "libXCTestBundleInject.dylib",
)


@dataclass(frozen=True)
class ThirdPartyRunOutcome:
    """Measured lifecycle, rendered frame, screenshot, and XCTest outcome for one corpus entry."""

    slug: str
    name: str
    bundle_id: str
    category: str
    backend: str
    tier1_passed: bool
    xctest_passed: bool
    blocking_refusals: int
    pid: int
    elapsed_ms: float
    nonblack_frac: float
    mean_luma: float
    mad_vs_home: float
    mad_vs_prev: float | None
    app_container: str
    data_container: str
    screenshot_path: str
    xctest_elapsed_ms: float
    note: str = ""


def ensure_disk_floor(paths: Sequence[Path], min_free_bytes: int = MIN_FREE_BYTES) -> None:
    """Verify at least `min_free_bytes` are available on `/` and every target path."""
    checked: set[Path] = set()
    for p in (Path("/"), *paths):
        p.mkdir(parents=True, exist_ok=True)
        resolved = p.resolve()
        if resolved in checked:
            continue
        checked.add(resolved)
        free = shutil.disk_usage(resolved).free
        if free < min_free_bytes:
            gib = free / (1024**3)
            raise RuntimeError(f"Insufficient free space on {resolved}: {gib:.2f} GiB < 20 GiB")


def ensure_no_lingering_containers(engine: str) -> None:
    """Abort if any prior `xsim-simctl-*` container is still present."""
    proc = subprocess.run([engine, "ps", "-a", "--format", "{{.Names}}"], capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        return
    lingering = [line.strip() for line in proc.stdout.splitlines() if line.strip().startswith("xsim-simctl-")]
    if lingering:
        raise RuntimeError(f"Lingering simulator containers found via `{engine} ps -a`: {lingering}")


def _set_readable_tree(root: Path) -> None:
    for current, dirs, files in os.walk(root, followlinks=False):
        cur_path = Path(current)
        with contextlib.suppress(OSError):
            os.chmod(cur_path, 0o755)
        for d in dirs:
            dp = cur_path / d
            if not dp.is_symlink():
                with contextlib.suppress(OSError):
                    os.chmod(dp, 0o755)
        for f in files:
            fp = cur_path / f
            if not fp.is_symlink():
                mode = fp.stat().st_mode
                target_mode = 0o755 if (mode & 0o111) else 0o644
                with contextlib.suppress(OSError):
                    os.chmod(fp, target_mode)


def stage_xctest_devtools_and_bundles(
    *,
    device_data_dir: Path,
    built_items: Sequence[dict[str, Any]],
    sdk_root: Path,
    engine: str,
    work_stage_dir: Path,
) -> dict[str, str]:
    """Stage Apple `xctest` + frameworks + all `.xctest` bundles into `<device_data>/tmp/` once."""
    plat_dev = sdk_root.parents[1]
    bundle_root = sdk_root.parents[5]
    xctest_candidates = (
        plat_dev / "Library" / "Xcode" / "Agents" / "xctest",
        plat_dev / "usr" / "bin" / "xctest",
        bundle_root
        / "Xcode.app"
        / "Contents"
        / "Developer"
        / "Platforms"
        / "iPhoneSimulator.platform"
        / "Developer"
        / "Library"
        / "Xcode"
        / "Agents"
        / "xctest",
    )
    xctest_bin = next((c for c in xctest_candidates if c.is_file()), None)
    if xctest_bin is None:
        raise FileNotFoundError(f"Missing Apple xctest runner under {plat_dev} or {bundle_root}")

    if work_stage_dir.exists():
        shutil.rmtree(work_stage_dir)
    stage_dev = work_stage_dir / "xsim-devtools"
    stage_fw = stage_dev / "Frameworks"
    stage_lib = stage_dev / "usr" / "lib"
    stage_tests = work_stage_dir / "xsim-tests"
    stage_fw.mkdir(parents=True, exist_ok=True)
    stage_lib.mkdir(parents=True, exist_ok=True)
    stage_tests.mkdir(parents=True, exist_ok=True)

    shutil.copy2(xctest_bin, stage_dev / "xctest")
    for fw_name in DEVTOOLS_PUBLIC_FRAMEWORKS:
        src = plat_dev / "Library" / "Frameworks" / fw_name
        if not src.is_dir():
            raise FileNotFoundError(f"Missing Apple framework: {src}")
        shutil.copytree(src, stage_fw / fw_name, symlinks=True)
    for fw_name in DEVTOOLS_PRIVATE_FRAMEWORKS:
        src = plat_dev / "Library" / "PrivateFrameworks" / fw_name
        if not src.is_dir():
            raise FileNotFoundError(f"Missing Apple private framework: {src}")
        shutil.copytree(src, stage_fw / fw_name, symlinks=True)
    for lib_name in DEVTOOLS_USR_LIBS:
        src = plat_dev / "usr" / "lib" / lib_name
        if not src.is_file():
            raise FileNotFoundError(f"Missing Apple support dylib: {src}")
        shutil.copy2(src, stage_lib / lib_name)

    guest_xctest_map: dict[str, str] = {}
    for item in built_items:
        slug = str(item["slug"])
        xctest_host = Path(str(item["xctest_path"]))
        if not xctest_host.is_dir():
            raise FileNotFoundError(f"Missing built .xctest bundle for {slug}: {xctest_host}")
        dest = stage_tests / slug / xctest_host.name
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(xctest_host, dest, symlinks=True)
        guest_xctest_map[slug] = f"{GUEST_TESTS_DIR}/{slug}/{xctest_host.name}"

    _set_readable_tree(stage_dev)
    _set_readable_tree(stage_tests)
    os.chmod(stage_dev / "xctest", 0o755)

    target_tmp = device_data_dir / "tmp"
    if engine == "podman":
        proc = subprocess.run(
            [
                "podman",
                "unshare",
                "sh",
                "-c",
                'rm -rf "$1/xsim-devtools" "$1/xsim-tests" && mkdir -p "$1" && '
                'cp -a "$2" "$1/xsim-devtools" && cp -a "$3" "$1/xsim-tests" && '
                'chmod -R a+rX "$1/xsim-devtools" "$1/xsim-tests" && '
                'chmod 755 "$1/xsim-devtools/xctest" && '
                'chown -R 1000:1000 "$1/xsim-devtools" "$1/xsim-tests"',
                "_",
                str(target_tmp),
                str(stage_dev),
                str(stage_tests),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"podman unshare staging failed ({proc.returncode}): {proc.stdout}\n{proc.stderr}")
    else:
        target_tmp.mkdir(parents=True, exist_ok=True)
        for sub_name, src_tree in (("xsim-devtools", stage_dev), ("xsim-tests", stage_tests)):
            dst_tree = target_tmp / sub_name
            if dst_tree.exists():
                shutil.rmtree(dst_tree)
            shutil.copytree(src_tree, dst_tree, symlinks=True)
            _set_readable_tree(dst_tree)
        os.chmod(target_tmp / "xsim-devtools" / "xctest", 0o755)

    shutil.rmtree(work_stage_dir, ignore_errors=True)
    return guest_xctest_map


def wait_rendered_app_frame(
    *,
    shm_path: Path,
    before_seq: int,
    home_grid: list[tuple[int, int, int]],
    prev_app_grid: list[tuple[int, int, int]] | None,
    settle_secs: float,
    timeout_secs: float = 25.0,
) -> tuple[bool, dict[str, float | int], list[tuple[int, int, int]] | None, float, float | None]:
    """Wait until a launched corpus app settles on `frames.shm` cleanly distinct from Home and previous app."""
    t0 = time.monotonic()
    deadline = t0 + timeout_secs
    last_metrics: dict[str, float | int] = {"seq": before_seq, "nonblack_frac": 0.0, "mean_luma": 0.0}
    last_grid: list[tuple[int, int, int]] | None = None
    last_mad_home = 0.0
    last_mad_prev: float | None = None

    while time.monotonic() < deadline:
        time.sleep(0.25)
        sampled = read_shm_frame_metrics(shm_path)
        if sampled is None:
            continue
        metrics, grid = sampled
        last_metrics = metrics
        last_grid = grid
        seq = int(metrics.get("seq", 0))
        nonblack = float(metrics.get("nonblack_frac", 0.0))
        last_mad_home = compute_grid_mad(home_grid, grid)
        last_mad_prev = compute_grid_mad(prev_app_grid, grid) if prev_app_grid is not None else None
        elapsed = time.monotonic() - t0
        prev_ok = last_mad_prev is None or last_mad_prev >= 3.0
        if elapsed >= settle_secs and seq > before_seq and nonblack >= 0.50 and last_mad_home >= 12.0 and prev_ok:
            return True, metrics, grid, last_mad_home, last_mad_prev

    return False, last_metrics, last_grid, last_mad_home, last_mad_prev


def _parse_launch_pid(stdout: str, bundle_id: str) -> int:
    for line in stdout.splitlines():
        if line.startswith(f"{bundle_id}:"):
            tail = line.split(":", 1)[1].strip()
            if tail.isdigit():
                return int(tail)
    return 0


def _write_checkpoint(
    out_path: Path,
    *,
    backend: str,
    udid: str,
    boot_ms: float,
    home_metrics: dict[str, float | int],
    outcomes: Sequence[ThirdPartyRunOutcome],
    total_target: int,
    audit_path: str = "",
    audit_blocking: int | None = None,
) -> dict[str, Any]:
    app_passed = sum(1 for o in outcomes if o.tier1_passed)
    xt_passed = sum(1 for o in outcomes if o.xctest_passed)
    payload = {
        "schema": "xsim-third-party-corpus-v1",
        "backend": backend,
        "udid": udid,
        "boot_ms": boot_ms,
        "home_metrics": home_metrics,
        "apps_passed": app_passed,
        "apps_total": total_target,
        "xctest_passed": xt_passed,
        "xctest_total": total_target,
        "audit_path": audit_path,
        "audit_blocking": audit_blocking,
        "apps": [asdict(o) for o in outcomes],
    }
    out_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return payload


def _run_one_corpus_item(
    *,
    item: dict[str, Any],
    backend: str,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    shm_path: Path,
    home_grid: list[tuple[int, int, int]],
    prev_app_grid: list[tuple[int, int, int]] | None,
    guest_xctest_path: str,
    screenshots_dir: Path,
    frame_timeout_secs: float,
) -> tuple[ThirdPartyRunOutcome, list[tuple[int, int, int]] | None]:
    slug = str(item["slug"])
    name = str(item["name"])
    bundle_id = str(item["bundle_id"])
    category = str(item["category"])
    app_path = Path(str(item["app_path"]))
    shot_path = screenshots_dir / f"{slug}.png"
    t0 = time.monotonic()

    notes: list[str] = []
    tier1_ok = True
    xctest_ok = False
    pid = 0
    app_container = ""
    data_container = ""
    nonblack_frac = 0.0
    mean_luma = 0.0
    mad_vs_home = 0.0
    mad_vs_prev: float | None = None
    next_prev_grid = prev_app_grid
    xctest_elapsed_ms = 0.0
    installed = False
    launched = False

    try:
        inst = _run_xsim(xsim_bin, env, ["simctl", "install", udid, str(app_path)], timeout=90)
        if inst.returncode != 0:
            tier1_ok = False
            notes.append(f"install rc={inst.returncode}: {inst.stderr.strip()}")
        else:
            installed = True

        if tier1_ok:
            cont_app = _run_xsim(
                xsim_bin, env, ["simctl", "get_app_container", udid, bundle_id, "app"], timeout=30
            )
            cont_data = _run_xsim(
                xsim_bin, env, ["simctl", "get_app_container", udid, bundle_id, "data"], timeout=30
            )
            app_container = cont_app.stdout.strip()
            data_container = cont_data.stdout.strip()
            if cont_app.returncode != 0 or not app_container or not Path(app_container).is_dir():
                tier1_ok = False
                notes.append(f"get_app_container(app) rc={cont_app.returncode} path={app_container!r}")
            if cont_data.returncode != 0 or not data_container or not Path(data_container).is_dir():
                tier1_ok = False
                notes.append(f"get_app_container(data) rc={cont_data.returncode} path={data_container!r}")

        before_seq = 0

        if tier1_ok:
            last_rc = 0
            last_err = ""
            for attempt in range(3):
                before_sample = read_shm_frame_metrics(shm_path)
                before_seq = int(before_sample[0]["seq"]) if before_sample is not None else 0
                launch = _run_xsim(xsim_bin, env, ["simctl", "launch", udid, bundle_id], timeout=45)
                last_rc = launch.returncode
                last_err = launch.stderr.strip()
                pid = _parse_launch_pid(launch.stdout, bundle_id)
                if last_rc == 0 and pid > 0:
                    launched = True
                    break
                is_transient_fbs = (
                    "FBSOpenApplicationService" in last_err
                    or "FBSSystemService" in last_err
                    or "timeout" in last_err.lower()
                )
                if attempt < 2 and is_transient_fbs:
                    print(
                        f"[{backend}] retry launch {slug} ({attempt + 1}/2) after transient FBS error",
                        flush=True,
                    )
                    time.sleep(8.0)
                    continue
                break
            if not launched:
                tier1_ok = False
                notes.append(f"launch rc={last_rc} pid={pid} err={last_err}")

        if tier1_ok:
            settle = 6.0 if slug == "fw-webkit" else (3.0 if slug in SETTLE_3S_SLUGS else 1.5)
            rendered_ok, shm_m, shm_g, mad_vs_home, mad_vs_prev = wait_rendered_app_frame(
                shm_path=shm_path,
                before_seq=before_seq,
                home_grid=home_grid,
                prev_app_grid=prev_app_grid,
                settle_secs=settle,
                timeout_secs=frame_timeout_secs,
            )
            nonblack_frac = float(shm_m.get("nonblack_frac", 0.0))
            mean_luma = float(shm_m.get("mean_luma", 0.0))
            if not rendered_ok or shm_g is None:
                tier1_ok = False
                notes.append(
                    f"frame timeout nonblack={nonblack_frac} mad_home={mad_vs_home} mad_prev={mad_vs_prev}"
                )
            else:
                next_prev_grid = shm_g

        if tier1_ok:
            shot = _run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(shot_path)], timeout=30)
            if shot.returncode != 0 or not shot_path.is_file() or shot_path.stat().st_size <= 1024:
                tier1_ok = False
                notes.append(f"screenshot rc={shot.returncode}: {shot.stderr.strip()}")
            else:
                png_m, _png_g = analyze_png_metrics(shot_path)
                nonblack_frac = float(png_m["nonblack_frac"])
                mean_luma = float(png_m["mean_luma"])

        if launched:
            term = _run_xsim(xsim_bin, env, ["simctl", "terminate", udid, bundle_id], timeout=30)
            if term.returncode != 0 and tier1_ok:
                tier1_ok = False
                notes.append(f"terminate rc={term.returncode}: {term.stderr.strip()}")
            time.sleep(0.8)

        xt_env = dict(env)
        xt_env["SIMCTL_CHILD_DYLD_FRAMEWORK_PATH"] = f"{GUEST_DEVTOOLS_DIR}/Frameworks"
        xt_env["SIMCTL_CHILD_DYLD_LIBRARY_PATH"] = f"{GUEST_DEVTOOLS_DIR}/usr/lib"
        xt_t0 = time.monotonic()
        xt_res = _run_xsim(
            xsim_bin,
            xt_env,
            ["simctl", "spawn", udid, f"{GUEST_DEVTOOLS_DIR}/xctest", guest_xctest_path],
            timeout=60,
        )
        xctest_elapsed_ms = round((time.monotonic() - xt_t0) * 1000.0, 2)
        combined = xt_res.stdout + "\n" + xt_res.stderr
        if xt_res.returncode == 0 and "0 failures" in combined:
            xctest_ok = True
        else:
            tail = " | ".join(combined.strip().splitlines()[-4:])
            notes.append(f"xctest rc={xt_res.returncode}: {tail}")
    finally:
        if installed:
            uninst = _run_xsim(xsim_bin, env, ["simctl", "uninstall", udid, bundle_id], timeout=60)
            if uninst.returncode != 0 and tier1_ok:
                tier1_ok = False
                notes.append(f"uninstall rc={uninst.returncode}: {uninst.stderr.strip()}")

    elapsed_ms = round((time.monotonic() - t0) * 1000.0, 2)
    outcome = ThirdPartyRunOutcome(
        slug=slug,
        name=name,
        bundle_id=bundle_id,
        category=category,
        backend=backend,
        tier1_passed=tier1_ok,
        xctest_passed=xctest_ok,
        blocking_refusals=0,
        pid=pid,
        elapsed_ms=elapsed_ms,
        nonblack_frac=nonblack_frac,
        mean_luma=mean_luma,
        mad_vs_home=mad_vs_home,
        mad_vs_prev=mad_vs_prev,
        app_container=app_container,
        data_container=data_container,
        screenshot_path=str(shot_path),
        xctest_elapsed_ms=xctest_elapsed_ms,
        note="; ".join(notes),
    )
    return outcome, next_prev_grid


def run_third_party_backend(
    *,
    backend: str,
    xsim_bin: Path,
    built_manifest_path: Path,
    runtimes_dir: Path,
    apple_store: Path,
    sdk_root: Path,
    out_dir: Path,
    engine: str = "podman",
    boot_timeout_secs: int = 360,
    frame_timeout_secs: float = 25.0,
    slugs_filter: set[str] | None = None,
) -> dict[str, Any]:
    """Execute the full built third-party + framework probe corpus & XCTests on one backend."""
    built_data = json.loads(built_manifest_path.read_text(encoding="utf-8"))
    built_items: list[dict[str, Any]] = list(built_data["items"])
    if slugs_filter:
        built_items = [item for item in built_items if item["slug"] in slugs_filter]
    if not built_items:
        raise ValueError("No corpus items selected to run")

    backend_dir = out_dir / backend
    state_dir = backend_dir / "state"
    screenshots_dir = backend_dir / "screenshots"
    logs_dir = backend_dir / "logs"
    shutil.rmtree(logs_dir, ignore_errors=True)
    shutil.rmtree(screenshots_dir, ignore_errors=True)
    screenshots_dir.mkdir(parents=True, exist_ok=True)
    ensure_disk_floor([out_dir, state_dir])
    ensure_no_lingering_containers(engine)

    gpu_flag = "hardware" if backend == "nvidia" else "lavapipe"
    env = dict(os.environ)
    env["XSIM_APPLE_STORE"] = str(apple_store)
    env["XSIM_RUNTIMES_DIR"] = str(runtimes_dir)
    env["XSIM_STATE_DIR"] = str(state_dir)
    env["XSIM_GPU_BACKEND"] = gpu_flag
    env["XSIM_BOOT_TIMEOUT_SECS"] = str(boot_timeout_secs)

    create_res = _run_xsim(
        xsim_bin,
        env,
        [f"--engine={engine}", "simctl", "create", f"Corpus-{backend}", "iPhone 17e"],
    )
    if create_res.returncode != 0:
        raise RuntimeError(f"simctl create ({backend}) failed: {create_res.stderr}")
    udid = create_res.stdout.strip()
    container_name: str | None = None
    logs_collected = False
    checkpoint_path = out_dir / f"third-party-{backend}.json"

    try:
        t_boot_0 = time.monotonic()
        boot_res = _run_xsim(
            xsim_bin,
            env,
            [f"--engine={engine}", "simctl", "boot", udid],
            timeout=boot_timeout_secs + 60,
        )
        if boot_res.returncode != 0:
            raise RuntimeError(f"simctl boot ({backend}) failed: {boot_res.stderr}")
        boot_ms = round((time.monotonic() - t_boot_0) * 1000.0, 2)
        print(f"[{backend}] booted {udid} in {boot_ms}ms", flush=True)

        bs = _run_xsim(xsim_bin, env, ["simctl", "bootstatus", udid], timeout=60)
        if bs.returncode != 0:
            raise RuntimeError(f"simctl bootstatus failed: {bs.stderr}")

        session_json = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
        container_name = str(session_json["container_name"])
        sock_dir = Path(session_json["socket_dir"])
        serve_sock = sock_dir / "serve.sock"
        shm_path = sock_dir / "frames.shm"

        home_png = backend_dir / "home.png"
        home_metrics, home_grid = _wait_home_settled(xsim_bin, env, udid, shm_path, serve_sock, home_png)
        boot_phases = _read_boot_phases(state_dir, udid, engine)
        deferred_rc = boot_phases.get("phases_ms", {}).get("deferred_rc") if isinstance(boot_phases, dict) else None
        print(
            f"[{backend}] home settled nonblack={home_metrics['nonblack_frac']} "
            f"luma={home_metrics['mean_luma']} deferred_rc={deferred_rc}",
            flush=True,
        )

        device_data_dir = state_dir / "devices" / udid / "session" / "device" / "data"
        guest_xctest_map = stage_xctest_devtools_and_bundles(
            device_data_dir=device_data_dir,
            built_items=built_items,
            sdk_root=sdk_root,
            engine=engine,
            work_stage_dir=backend_dir / "stage-tmp",
        )
        print(f"[{backend}] staged devtools + {len(guest_xctest_map)} XCTest bundles", flush=True)

        outcomes: list[ThirdPartyRunOutcome] = []
        prev_app_grid: list[tuple[int, int, int]] | None = None
        for idx, item in enumerate(built_items, start=1):
            slug = str(item["slug"])
            outcome, prev_app_grid = _run_one_corpus_item(
                item=item,
                backend=backend,
                xsim_bin=xsim_bin,
                env=env,
                udid=udid,
                shm_path=shm_path,
                home_grid=home_grid,
                prev_app_grid=prev_app_grid,
                guest_xctest_path=guest_xctest_map[slug],
                screenshots_dir=screenshots_dir,
                frame_timeout_secs=frame_timeout_secs,
            )
            outcomes.append(outcome)
            _write_checkpoint(
                checkpoint_path,
                backend=backend,
                udid=udid,
                boot_ms=boot_ms,
                home_metrics=home_metrics,
                outcomes=outcomes,
                total_target=len(built_items),
            )
            print(
                f"[{backend}] ({idx:02d}/{len(built_items):02d}) {slug:28s} "
                f"app={'PASS' if outcome.tier1_passed else 'FAIL'} "
                f"xctest={'PASS' if outcome.xctest_passed else 'FAIL'} "
                f"madH={outcome.mad_vs_home} madP={outcome.mad_vs_prev} "
                f"nb={outcome.nonblack_frac} ({outcome.elapsed_ms:.0f}ms)"
                + (f" [{outcome.note}]" if outcome.note else ""),
                flush=True,
            )

        _collect_logs_for_audit(state_dir, udid, engine, container_name, logs_dir, include_container_logs=True)
        logs_collected = True
        shut = _run_xsim(xsim_bin, env, ["simctl", "shutdown", udid], timeout=60)
        if shut.returncode != 0:
            raise RuntimeError(f"simctl shutdown failed: {shut.stderr}")
        _collect_logs_for_audit(state_dir, udid, engine, container_name, logs_dir, include_container_logs=False)

        audit_res = _run_xsim(xsim_bin, env, ["compat", "audit", "--strict", "--json", str(logs_dir)], timeout=30)
        audit_path = out_dir / f"audit-third-party-{backend}.json"
        audit_path.write_text(audit_res.stdout, encoding="utf-8")
        audit_json = json.loads(audit_res.stdout)
        blocking = (
            int(audit_json["fatal_fault_count"])
            + int(audit_json["tier1_blocking_count"])
            + int(audit_json["tier2_blocking_count"])
        )
        summary = _write_checkpoint(
            checkpoint_path,
            backend=backend,
            udid=udid,
            boot_ms=boot_ms,
            home_metrics=home_metrics,
            outcomes=outcomes,
            total_target=len(built_items),
            audit_path=str(audit_path),
            audit_blocking=blocking,
        )
        print(
            f"[{backend}] audit passed={audit_json['passed']} logs={audit_json['logs_scanned']} "
            f"fatal={audit_json['fatal_fault_count']} tier1={audit_json['tier1_blocking_count']} "
            f"tier2={audit_json['tier2_blocking_count']} tier3={audit_json['tier3_expected_count']}",
            flush=True,
        )
        if audit_res.returncode != 0 or not bool(audit_json["passed"]):
            raise RuntimeError(f"Strict compat audit failed on {backend}: {audit_res.stdout}")
        if summary["apps_passed"] != len(built_items) or summary["xctest_passed"] != len(built_items):
            raise RuntimeError(
                f"Incomplete corpus pass on {backend}: apps={summary['apps_passed']}/{len(built_items)} "
                f"xctest={summary['xctest_passed']}/{len(built_items)}"
            )
        return summary
    finally:
        if container_name is not None and not logs_collected:
            with contextlib.suppress(Exception):
                _collect_logs_for_audit(
                    state_dir, udid, engine, container_name, logs_dir, include_container_logs=True
                )
        _run_xsim(xsim_bin, env, ["simctl", "shutdown", udid], timeout=30)
        _run_xsim(xsim_bin, env, ["simctl", "delete", udid], timeout=60)


def merge_corpus_reports(
    *,
    bundled_reports: Sequence[dict[str, Any]],
    third_party_reports: Sequence[dict[str, Any]],
    runtime_version: str = "26.5",
) -> dict[str, Any]:
    """Merge Stage 4.3b bundled and Stage 4.3c third-party reports into `CorpusReport` JSON."""
    backends: list[str] = []
    entries: list[dict[str, Any]] = []
    bundled_passed = 0
    bundled_total = 0
    third_party_passed = 0
    third_party_total = 0
    xctest_passed = 0
    xctest_total = 0

    for rep in bundled_reports:
        backend = str(rep["backend"])
        if backend not in backends:
            backends.append(backend)
        for app in rep.get("apps", []):
            opened = bool(app.get("opened", False))
            bundled_total += 1
            if opened:
                bundled_passed += 1
            entries.append(
                {
                    "name": str(app["name"]),
                    "bundle_id": str(app["bundle_id"]),
                    "category": "bundled",
                    "backend": backend,
                    "tier1_passed": opened,
                    "xctest_passed": opened,
                    "blocking_refusals": int(app.get("blocking_refusals", 0)),
                }
            )

    for rep in third_party_reports:
        backend = str(rep["backend"])
        if backend not in backends:
            backends.append(backend)
        for app in rep.get("apps", []):
            app_ok = bool(app.get("tier1_passed", False))
            xt_ok = bool(app.get("xctest_passed", False))
            third_party_total += 1
            xctest_total += 1
            if app_ok:
                third_party_passed += 1
            if xt_ok:
                xctest_passed += 1
            entries.append(
                {
                    "name": str(app["name"]),
                    "bundle_id": str(app["bundle_id"]),
                    "category": str(app.get("category", "github-oss")),
                    "backend": backend,
                    "tier1_passed": app_ok,
                    "xctest_passed": xt_ok,
                    "blocking_refusals": int(app.get("blocking_refusals", 0)),
                }
            )

    return {
        "runtime_version": runtime_version,
        "backends": backends,
        "bundled_apps_passed": bundled_passed,
        "bundled_apps_total": bundled_total,
        "third_party_apps_passed": third_party_passed,
        "third_party_apps_total": third_party_total,
        "xctest_suites_passed": xctest_passed,
        "xctest_suites_total": xctest_total,
        "entries": entries,
    }


def _parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", choices=("nvidia", "lavapipe", "both"), default="nvidia")
    parser.add_argument("--xsim-bin", type=Path, default=REPO_ROOT / "target/release/xsim")
    parser.add_argument("--built-manifest", type=Path, default=None)
    parser.add_argument("--runtimes-dir", type=Path, default=None)
    parser.add_argument("--apple-store", type=Path, default=None)
    parser.add_argument("--sdk-root", type=Path, default=None)
    parser.add_argument("--out-dir", type=Path, default=None)
    parser.add_argument("--engine", choices=("podman", "docker"), default="podman")
    parser.add_argument("--boot-timeout-secs", type=int, default=360)
    parser.add_argument("--frame-timeout-secs", type=float, default=25.0)
    parser.add_argument("--slugs", default="", help="Optional comma-separated subset of corpus slugs")
    parser.add_argument("--merge", action="store_true", help="Merge bundled + third-party JSONs into CorpusReport")
    parser.add_argument("--bundled-json", type=Path, action="append", default=[])
    parser.add_argument("--third-party-json", type=Path, action="append", default=[])
    parser.add_argument("--out-merged", type=Path, default=None)
    parser.add_argument("--runtime-version", default="26.5")
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = _parse_args(argv)
    if args.merge:
        if not args.bundled_json or not args.third_party_json or args.out_merged is None:
            raise SystemExit("--merge requires --bundled-json, --third-party-json, and --out-merged")
        bundled = [json.loads(p.read_text(encoding="utf-8")) for p in args.bundled_json]
        third = [json.loads(p.read_text(encoding="utf-8")) for p in args.third_party_json]
        merged = merge_corpus_reports(
            bundled_reports=bundled,
            third_party_reports=third,
            runtime_version=args.runtime_version,
        )
        args.out_merged.parent.mkdir(parents=True, exist_ok=True)
        args.out_merged.write_text(json.dumps(merged, indent=2) + "\n", encoding="utf-8")
        print(
            f"Merged CorpusReport: bundled={merged['bundled_apps_passed']}/{merged['bundled_apps_total']} "
            f"third_party={merged['third_party_apps_passed']}/{merged['third_party_apps_total']} "
            f"xctest={merged['xctest_suites_passed']}/{merged['xctest_suites_total']} -> {args.out_merged}"
        )
        return 0

    if args.built_manifest is None or args.runtimes_dir is None or args.apple_store is None or args.out_dir is None:
        raise SystemExit("Live run requires --built-manifest, --runtimes-dir, --apple-store, and --out-dir")

    sdk_root = resolve_ios_sim_sdk(args.sdk_root) or default_sdk_root()
    slugs = {s.strip() for s in args.slugs.split(",") if s.strip()} if args.slugs else None
    backends = ("nvidia", "lavapipe") if args.backend == "both" else (args.backend,)
    results = [
        run_third_party_backend(
            backend=b,
            xsim_bin=args.xsim_bin,
            built_manifest_path=args.built_manifest,
            runtimes_dir=args.runtimes_dir,
            apple_store=args.apple_store,
            sdk_root=sdk_root,
            out_dir=args.out_dir,
            engine=args.engine,
            boot_timeout_secs=args.boot_timeout_secs,
            frame_timeout_secs=args.frame_timeout_secs,
            slugs_filter=slugs,
        )
        for b in backends
    ]
    print(json.dumps({"results": results}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
