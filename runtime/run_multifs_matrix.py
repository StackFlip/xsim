#!/usr/bin/env python3
"""Live Multi-FS (`btrfs`, `ext4`, `xfs`) + Dual-Engine (`Podman`, `Docker`) portability suite."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Sequence
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime.run_compat_suite import (  # noqa: E402
    _collect_logs_for_audit,
    _run_xsim,
    _wait_home_settled,
    analyze_png_metrics,
    read_shm_frame_metrics,
)
from runtime.run_third_party_corpus import (  # noqa: E402
    _parse_launch_pid,
    ensure_disk_floor,
    ensure_no_lingering_containers,
    wait_rendered_app_frame,
)

XFS_IMAGE_SIZE_BYTES = 2 * 1024 * 1024 * 1024
LOOP_DEV_RE = re.compile(r"(/dev/loop\d+)")
MOUNT_AT_RE = re.compile(r"\bat\s+(.+?)\.?\s*$")


def _unescape_mountinfo_path(raw: str) -> str:
    return (
        raw.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
    )


def parse_mountinfo_fs_type(mountinfo: str, target: Path) -> str | None:
    """Resolve the backing kernel filesystem type for `target` from `/proc/self/mountinfo`."""
    best: tuple[int, str] | None = None
    for line in mountinfo.splitlines():
        fields = line.split()
        if len(fields) < 7 or "-" not in fields:
            continue
        dash_idx = fields.index("-")
        if dash_idx + 1 >= len(fields):
            continue
        mount_point = _unescape_mountinfo_path(fields[4])
        fs_type = fields[dash_idx + 1]
        mount_path = Path(mount_point)
        if target == mount_path or mount_path in target.parents:
            depth = len(mount_point)
            if best is None or depth >= best[0]:
                best = (depth, fs_type)
    return best[1] if best is not None else None


def probe_filesystem_type(path: Path) -> str:
    """Return kernel filesystem type backing `path` (or its nearest existing ancestor)."""
    cur = path
    while not cur.exists():
        if cur.parent == cur:
            break
        cur = cur.parent
    resolved = cur.resolve()
    mountinfo = Path("/proc/self/mountinfo").read_text(encoding="utf-8")
    fs_type = parse_mountinfo_fs_type(mountinfo, resolved)
    if fs_type is None:
        raise RuntimeError(f"unable to determine kernel filesystem type for {resolved}")
    return fs_type


def build_xfs_protofile(uid: int, gid: int) -> str:
    """Build a 4-line `mkfs.xfs -p` protofile owning the root directory by `uid:gid`."""
    return f"/tmp/xsim-xfs-proto\n0 0\nd--755 {uid} {gid}\n$\n"


def parse_loop_setup_device(stdout: str) -> str:
    """Extract `/dev/loopN` device node from `udisksctl loop-setup` output."""
    m = LOOP_DEV_RE.search(stdout)
    if not m:
        raise RuntimeError(f"could not parse loop device from udisksctl output: {stdout!r}")
    return m.group(1)


def parse_mount_point(stdout: str) -> Path:
    """Extract mount directory path from `udisksctl mount` output."""
    m = MOUNT_AT_RE.search(stdout.strip())
    if not m:
        raise RuntimeError(f"could not parse mount point from udisksctl output: {stdout!r}")
    return Path(m.group(1).strip())


def _run_checked(cmd: Sequence[str], *, desc: str) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(list(cmd), capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"{desc} failed (rc={proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}")
    return proc


def _launch_app_with_retry(
    *,
    cell_id: str,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    bundle_id: str,
    shm_path: Path,
) -> tuple[int, int]:
    last_rc = 0
    last_err = ""
    for attempt in range(3):
        before = read_shm_frame_metrics(shm_path)
        before_seq = int(before[0]["seq"]) if before is not None else 0
        res = _run_xsim(xsim_bin, env, ["simctl", "launch", udid, bundle_id], timeout=45)
        last_rc = res.returncode
        last_err = res.stderr.strip()
        pid = _parse_launch_pid(res.stdout, bundle_id)
        if last_rc == 0 and pid > 0:
            return pid, before_seq
        transient = (
            "FBSOpenApplicationService" in last_err
            or "FBSSystemService" in last_err
            or "timeout" in last_err.lower()
        )
        if attempt < 2 and transient:
            print(f"[{cell_id}] retry launch {bundle_id} ({attempt + 1}/2) after transient FBS error", flush=True)
            time.sleep(8.0)
            continue
        break
    raise RuntimeError(f"[{cell_id}] launch {bundle_id} failed (rc={last_rc}): {last_err}")


def _remove_dir_with_engine(path: Path, engine: str) -> None:
    if not path.exists():
        return
    try:
        shutil.rmtree(path)
    except OSError:
        if engine == "podman":
            subprocess.run(["podman", "unshare", "rm", "-rf", str(path)], check=False)
        elif engine == "docker":
            subprocess.run(
                [
                    "docker",
                    "run",
                    "--rm",
                    "--user",
                    "0:0",
                    "-v",
                    f"{path}:/xsim-clean:rw",
                    "localhost/xsim-runtime:wave6.27e",
                    "find",
                    "/xsim-clean",
                    "-mindepth",
                    "1",
                    "-delete",
                ],
                capture_output=True,
                check=False,
            )
            shutil.rmtree(path, ignore_errors=True)


def run_portability_cell(
    *,
    cell_id: str,
    expected_fs: str,
    engine: str,
    state_dir: Path,
    xsim_bin: Path,
    runtimes_dir: Path,
    apple_store: Path,
    sample_app_path: Path,
    sample_bundle_id: str,
    sample_slug: str,
    artifacts_dir: Path,
    boot_timeout_secs: int = 360,
    frame_timeout_secs: float = 25.0,
    check_state_disk_floor: bool = True,
) -> dict[str, Any]:
    """Run one complete cold boot + app render + warm reboot + strict audit + delete cycle."""
    ensure_no_lingering_containers(engine)
    _remove_dir_with_engine(state_dir, engine)
    state_dir.mkdir(parents=True, exist_ok=True)
    if check_state_disk_floor:
        ensure_disk_floor([state_dir, artifacts_dir])
    else:
        ensure_disk_floor([artifacts_dir])
        loop_free_gib = shutil.disk_usage(state_dir).free / (1024**3)
        if loop_free_gib < 1.0:
            raise RuntimeError(
                f"[{cell_id}] insufficient free space on loopback mount {state_dir}: "
                f"{loop_free_gib:.2f} GiB < 1.00 GiB"
            )

    actual_fs = probe_filesystem_type(state_dir)
    if actual_fs != expected_fs:
        raise RuntimeError(f"[{cell_id}] expected fs {expected_fs!r}, got {actual_fs!r} at {state_dir}")

    cfg_dir = artifacts_dir / f"{cell_id}-cfg"
    logs_dir = artifacts_dir / f"{cell_id}-logs"
    shutil.rmtree(logs_dir, ignore_errors=True)
    shutil.rmtree(cfg_dir, ignore_errors=True)
    cfg_dir.mkdir(parents=True, exist_ok=True)
    logs_dir.mkdir(parents=True, exist_ok=True)

    env = dict(os.environ)
    env["XSIM_APPLE_STORE"] = str(apple_store)
    env["XSIM_RUNTIMES_DIR"] = str(runtimes_dir)
    env["XSIM_STATE_DIR"] = str(state_dir)
    env["XSIM_CONFIG_DIR"] = str(cfg_dir)
    env["XSIM_ENGINE"] = engine
    env["XSIM_GPU_BACKEND"] = "hardware"
    env["XSIM_BOOT_TIMEOUT_SECS"] = str(boot_timeout_secs)

    create_res = _run_xsim(xsim_bin, env, [f"--engine={engine}", "simctl", "create", f"Port-{cell_id}", "iPhone 17e"])
    if create_res.returncode != 0:
        raise RuntimeError(f"[{cell_id}] simctl create failed: {create_res.stderr}")
    udid = create_res.stdout.strip()
    container_name: str | None = None
    notes: list[str] = []
    deleted_clean = False

    try:
        # 1. Cold boot + Home screen settlement
        t_cold_0 = time.monotonic()
        boot_cold = _run_xsim(
            xsim_bin, env, [f"--engine={engine}", "simctl", "boot", udid], timeout=boot_timeout_secs + 60
        )
        if boot_cold.returncode != 0:
            raise RuntimeError(f"[{cell_id}] cold boot failed: {boot_cold.stderr}")
        cold_boot_ms = round((time.monotonic() - t_cold_0) * 1000.0, 2)

        bs1 = _run_xsim(xsim_bin, env, ["simctl", "bootstatus", udid], timeout=60)
        if bs1.returncode != 0:
            raise RuntimeError(f"[{cell_id}] cold bootstatus failed: {bs1.stderr}")

        session_json = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
        container_name = str(session_json["container_name"])
        sock_dir = Path(session_json["socket_dir"])
        serve_sock = sock_dir / "serve.sock"
        shm_path = sock_dir / "frames.shm"

        home_cold_shot = artifacts_dir / f"{cell_id}-home-cold.png"
        home_cold_metrics, home_grid = _wait_home_settled(xsim_bin, env, udid, shm_path, serve_sock, home_cold_shot)
        print(
            f"[{cell_id}] ({actual_fs}/{engine}) cold boot={cold_boot_ms}ms "
            f"home nonblack={home_cold_metrics['nonblack_frac']} luma={home_cold_metrics['mean_luma']}",
            flush=True,
        )

        # 2. Third-party app lifecycle
        print(f"[{cell_id}] installing {sample_slug}...", flush=True)
        inst = _run_xsim(xsim_bin, env, ["simctl", "install", udid, str(sample_app_path)], timeout=120)
        if inst.returncode != 0:
            raise RuntimeError(f"[{cell_id}] install failed: {inst.stderr}")
        c_app = _run_xsim(xsim_bin, env, ["simctl", "get_app_container", udid, sample_bundle_id, "app"], timeout=90)
        c_data = _run_xsim(xsim_bin, env, ["simctl", "get_app_container", udid, sample_bundle_id, "data"], timeout=90)
        if c_app.returncode != 0 or not Path(c_app.stdout.strip()).is_dir():
            raise RuntimeError(f"[{cell_id}] get_app_container(app) failed: {c_app.stdout!r} {c_app.stderr}")
        if c_data.returncode != 0 or not Path(c_data.stdout.strip()).is_dir():
            raise RuntimeError(f"[{cell_id}] get_app_container(data) failed: {c_data.stdout!r} {c_data.stderr}")
        print(f"[{cell_id}] launching {sample_slug}...", flush=True)

        _pid, before_seq = _launch_app_with_retry(
            cell_id=cell_id,
            xsim_bin=xsim_bin,
            env=env,
            udid=udid,
            bundle_id=sample_bundle_id,
            shm_path=shm_path,
        )
        rendered_ok, _shm_m, _shm_g, app_mad_home, _mad_p = wait_rendered_app_frame(
            shm_path=shm_path,
            before_seq=before_seq,
            home_grid=home_grid,
            prev_app_grid=None,
            settle_secs=2.0,
            timeout_secs=frame_timeout_secs,
        )
        if not rendered_ok:
            raise RuntimeError(f"[{cell_id}] app frame did not render distinctly from Home (mad={app_mad_home})")

        app_shot = artifacts_dir / f"{cell_id}-app.png"
        shot_res = _run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(app_shot)], timeout=30)
        if shot_res.returncode != 0 or not app_shot.is_file():
            raise RuntimeError(f"[{cell_id}] app screenshot failed: {shot_res.stderr}")
        app_png_m, _ = analyze_png_metrics(app_shot)
        app_nonblack = float(app_png_m["nonblack_frac"])

        term_res = _run_xsim(xsim_bin, env, ["simctl", "terminate", udid, sample_bundle_id], timeout=30)
        if term_res.returncode != 0:
            raise RuntimeError(f"[{cell_id}] terminate failed: {term_res.stderr}")
        uninst_res = _run_xsim(xsim_bin, env, ["simctl", "uninstall", udid, sample_bundle_id], timeout=60)
        if uninst_res.returncode != 0:
            raise RuntimeError(f"[{cell_id}] uninstall failed: {uninst_res.stderr}")

        # 3. Clean shutdown -> Warm reboot -> Home screenshot -> Logs + Strict Audit
        shut1 = _run_xsim(xsim_bin, env, [f"--engine={engine}", "simctl", "shutdown", udid], timeout=60)
        if shut1.returncode != 0:
            raise RuntimeError(f"[{cell_id}] shutdown #1 failed: {shut1.stderr}")

        t_warm_0 = time.monotonic()
        boot_warm = _run_xsim(
            xsim_bin, env, [f"--engine={engine}", "simctl", "boot", udid], timeout=boot_timeout_secs + 60
        )
        if boot_warm.returncode != 0:
            raise RuntimeError(f"[{cell_id}] warm boot failed: {boot_warm.stderr}")
        warm_boot_ms = round((time.monotonic() - t_warm_0) * 1000.0, 2)

        bs2 = _run_xsim(xsim_bin, env, ["simctl", "bootstatus", udid], timeout=60)
        if bs2.returncode != 0:
            raise RuntimeError(f"[{cell_id}] warm bootstatus failed: {bs2.stderr}")

        session_json_warm = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
        container_name = str(session_json_warm["container_name"])
        warm_sock_dir = Path(session_json_warm["socket_dir"])
        home_warm_shot = artifacts_dir / f"{cell_id}-home-warm.png"
        home_warm_metrics, _ = _wait_home_settled(
            xsim_bin,
            env,
            udid,
            warm_sock_dir / "frames.shm",
            warm_sock_dir / "serve.sock",
            home_warm_shot,
        )
        print(
            f"[{cell_id}] ({actual_fs}/{engine}) warm boot={warm_boot_ms}ms "
            f"app_mad={app_mad_home} nb={app_nonblack}",
            flush=True,
        )

        _collect_logs_for_audit(state_dir, udid, engine, container_name, logs_dir, include_container_logs=True)
        shut2 = _run_xsim(xsim_bin, env, [f"--engine={engine}", "simctl", "shutdown", udid], timeout=60)
        if shut2.returncode != 0:
            raise RuntimeError(f"[{cell_id}] shutdown #2 failed: {shut2.stderr}")
        _collect_logs_for_audit(state_dir, udid, engine, container_name, logs_dir, include_container_logs=False)

        audit_proc = _run_xsim(xsim_bin, env, ["compat", "audit", "--strict", "--json", str(logs_dir)], timeout=30)
        audit = json.loads(audit_proc.stdout)
        audit_path = artifacts_dir / f"audit-{cell_id}.json"
        audit_path.write_text(json.dumps(audit, indent=2) + "\n", encoding="utf-8")
        if audit_proc.returncode != 0 or not bool(audit.get("passed", False)):
            raise RuntimeError(f"[{cell_id}] strict compat audit failed: {audit}")

        # 4. Delete device and confirm host directory cleaned
        del_res = _run_xsim(xsim_bin, env, [f"--engine={engine}", "simctl", "delete", udid], timeout=60)
        if del_res.returncode != 0:
            raise RuntimeError(f"[{cell_id}] simctl delete failed: {del_res.stderr}")
        device_dir = state_dir / "devices" / udid
        deleted_clean = not device_dir.exists()
        if not deleted_clean:
            raise RuntimeError(f"[{cell_id}] device dir remained after simctl delete: {device_dir}")
        ensure_no_lingering_containers(engine)

        return {
            "cell_id": cell_id,
            "expected_fs": expected_fs,
            "actual_fs": actual_fs,
            "engine": engine,
            "udid": udid,
            "cold_boot_ms": cold_boot_ms,
            "warm_boot_ms": warm_boot_ms,
            "home_cold_metrics": home_cold_metrics,
            "home_warm_metrics": home_warm_metrics,
            "app_slug": sample_slug,
            "app_passed": True,
            "app_mad_vs_home": app_mad_home,
            "app_nonblack_frac": app_nonblack,
            "audit_passed": True,
            "fatal_fault_count": int(audit["fatal_fault_count"]),
            "tier1_blocking_count": int(audit["tier1_blocking_count"]),
            "tier2_blocking_count": int(audit["tier2_blocking_count"]),
            "tier3_expected_count": int(audit["tier3_expected_count"]),
            "delete_cleaned_dir": deleted_clean,
            "home_cold_screenshot": str(home_cold_shot),
            "home_warm_screenshot": str(home_warm_shot),
            "app_screenshot": str(app_shot),
            "audit_path": str(audit_path),
            "notes": notes,
        }
    except Exception:
        if container_name is not None and (state_dir / "devices" / udid).exists():
            with contextlib.suppress(Exception):
                _collect_logs_for_audit(state_dir, udid, engine, container_name, logs_dir, include_container_logs=True)
        raise
    finally:
        if not deleted_clean:
            with contextlib.suppress(Exception):
                _run_xsim(xsim_bin, env, [f"--engine={engine}", "simctl", "shutdown", udid], timeout=30)
            with contextlib.suppress(Exception):
                _run_xsim(xsim_bin, env, [f"--engine={engine}", "simctl", "delete", udid], timeout=30)
            if container_name:
                subprocess.run([engine, "rm", "-f", container_name], capture_output=True, check=False)


def run_xfs_loopback_cell(
    *,
    xfs_img_path: Path,
    **cell_kwargs: Any,
) -> dict[str, Any]:
    """Create a temporary `ftype=1` XFS loopback image via `udisksctl`, run the cell, and tear down."""
    xfs_img_path.parent.mkdir(parents=True, exist_ok=True)
    ensure_disk_floor([xfs_img_path.parent])
    if xfs_img_path.exists():
        xfs_img_path.unlink()

    proto_fd, proto_name = tempfile.mkstemp(prefix="xsim-xfs-", suffix=".proto")
    proto_path = Path(proto_name)
    loop_dev: str | None = None
    mounted = False
    try:
        os.close(proto_fd)
        proto_path.write_text(build_xfs_protofile(os.getuid(), os.getgid()), encoding="utf-8")
        with xfs_img_path.open("wb") as f:
            f.truncate(XFS_IMAGE_SIZE_BYTES)
        _run_checked(
            ["mkfs.xfs", "-f", "-n", "ftype=1", "-L", "xsimxfs", "-p", str(proto_path), str(xfs_img_path)],
            desc="mkfs.xfs",
        )
        loop_res = _run_checked(
            ["udisksctl", "loop-setup", "--no-user-interaction", "-f", str(xfs_img_path)],
            desc="udisksctl loop-setup",
        )
        loop_dev = parse_loop_setup_device(loop_res.stdout)
        mount_res = _run_checked(
            ["udisksctl", "mount", "--no-user-interaction", "-b", loop_dev],
            desc="udisksctl mount",
        )
        mount_point = parse_mount_point(mount_res.stdout)
        mounted = True
        state_dir = mount_point / "state"
        return run_portability_cell(
            state_dir=state_dir,
            check_state_disk_floor=False,
            **cell_kwargs,
        )
    finally:
        if mounted and loop_dev is not None:
            for _ in range(5):
                um = subprocess.run(
                    ["udisksctl", "unmount", "--no-user-interaction", "-b", loop_dev],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if um.returncode == 0:
                    break
                time.sleep(1.0)
        if loop_dev is not None:
            subprocess.run(
                ["udisksctl", "loop-delete", "--no-user-interaction", "-b", loop_dev],
                capture_output=True,
                text=True,
                check=False,
            )
        xfs_img_path.unlink(missing_ok=True)
        proto_path.unlink(missing_ok=True)


def _resolve_sample_app(built_manifest_path: Path, sample_slug: str) -> tuple[Path, str]:
    doc = json.loads(built_manifest_path.read_text(encoding="utf-8"))
    for item in doc.get("items", []):
        if item.get("slug") == sample_slug:
            app_path = Path(str(item["app_path"]))
            if not app_path.is_dir():
                raise FileNotFoundError(f"sample app missing on disk: {app_path}")
            return app_path, str(item["bundle_id"])
    raise ValueError(f"sample slug {sample_slug!r} not found in {built_manifest_path}")


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--xsim-bin", type=Path, required=True)
    parser.add_argument("--runtimes-dir", type=Path, required=True)
    parser.add_argument("--apple-store", type=Path, required=True)
    parser.add_argument("--built-manifest", type=Path, required=True)
    parser.add_argument("--sample-slug", default="kingfisher")
    parser.add_argument("--btrfs-dir", type=Path, required=True)
    parser.add_argument("--docker-dir", type=Path, required=True)
    parser.add_argument("--ext4-dir", type=Path, required=True)
    parser.add_argument("--xfs-img", type=Path, required=True)
    parser.add_argument("--out-json", type=Path, required=True)
    args = parser.parse_args(argv)

    artifacts_dir = args.out_json.resolve().parent / "multifs-artifacts"
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    sample_app_path, sample_bundle_id = _resolve_sample_app(args.built_manifest, args.sample_slug)
    common: dict[str, Any] = {
        "xsim_bin": args.xsim_bin.resolve(),
        "runtimes_dir": args.runtimes_dir.resolve(),
        "apple_store": args.apple_store.resolve(),
        "sample_app_path": sample_app_path,
        "sample_bundle_id": sample_bundle_id,
        "sample_slug": args.sample_slug,
        "artifacts_dir": artifacts_dir,
    }

    cells: list[dict[str, Any]] = []
    cells.append(
        run_portability_cell(
            cell_id="btrfs-podman", expected_fs="btrfs", engine="podman", state_dir=args.btrfs_dir.resolve(), **common
        )
    )
    cells.append(
        run_portability_cell(
            cell_id="btrfs-docker", expected_fs="btrfs", engine="docker", state_dir=args.docker_dir.resolve(), **common
        )
    )
    try:
        cells.append(
            run_portability_cell(
                cell_id="ext4-podman", expected_fs="ext4", engine="podman", state_dir=args.ext4_dir.resolve(), **common
            )
        )
    finally:
        _remove_dir_with_engine(args.ext4_dir.resolve(), "podman")

    cells.append(
        run_xfs_loopback_cell(
            xfs_img_path=args.xfs_img.resolve(),
            cell_id="xfs-podman",
            expected_fs="xfs",
            engine="podman",
            **common,
        )
    )

    report = {
        "schema": "xsim-multifs-portability-v1",
        "xsim_bin": str(args.xsim_bin.resolve()),
        "sample_app_slug": args.sample_slug,
        "sample_app_bundle_id": sample_bundle_id,
        "all_passed": all(
            bool(c["app_passed"] and c["audit_passed"] and c["delete_cleaned_dir"]) for c in cells
        ),
        "cells": cells,
    }
    args.out_json.parent.mkdir(parents=True, exist_ok=True)
    args.out_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(report, indent=2))
    return 0 if report["all_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
