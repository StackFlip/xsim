#!/usr/bin/env python3
"""Stage C live boot & instant cgroup v2 standby/resume verification benchmark."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import bench_stage_b_fps as bench_b  # noqa: E402
from runtime import run_compat_suite as compat  # noqa: E402
from runtime import run_stage_a_parity as parity  # noqa: E402

MIN_FREE_BYTES = compat.MIN_FREE_BYTES


def parse_cgroup_cpu_usage_usec(cpu_stat_text: str) -> int | None:
    """Extract `usage_usec` from a Linux cgroup v2 `cpu.stat` payload."""
    for line in cpu_stat_text.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0] == "usage_usec" and parts[1].isdigit():
            return int(parts[1])
    return None


def probe_simctl_device_state(xsim_bin: Path, env: dict[str, str], udid: str, engine: str) -> str:
    """Query `xsim simctl list devices --json` and return `state` for `udid`."""
    res = compat._run_xsim(
        xsim_bin,
        env,
        [f"--engine={engine}", "simctl", "list", "devices", "--json"],
        timeout=30,
    )
    if res.returncode != 0:
        raise RuntimeError(f"simctl list devices failed: {res.stderr}")
    payload = json.loads(res.stdout)
    for entries in payload.get("devices", {}).values():
        if not isinstance(entries, list):
            continue
        for dev in entries:
            if isinstance(dev, dict) and str(dev.get("udid", "")).upper() == udid.upper():
                return str(dev.get("state", "Unknown"))
    raise RuntimeError(f"Device {udid} not found in simctl list output")


def read_shm_seq_now(shm_path: Path) -> int | None:
    """Read current `XSFR` sequence number from `frames.shm`."""
    if not shm_path.is_file():
        return None
    fd = os.open(shm_path, os.O_RDONLY)
    try:
        return bench_b._read_shm_seq(fd)
    finally:
        os.close(fd)


def wait_for_shm_seq_advance(
    shm_path: Path,
    min_exclusive_seq: int,
    *,
    timeout_s: float = 5.0,
) -> tuple[int, float] | None:
    """Tightly poll `frames.shm` header until `seq > min_exclusive_seq`, returning `(new_seq, monotonic_s)`."""
    fd = os.open(shm_path, os.O_RDONLY)
    try:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            cur = bench_b._read_shm_seq(fd)
            if cur is not None and cur > min_exclusive_seq:
                return cur, time.monotonic()
            time.sleep(0.0005)
        return None
    finally:
        os.close(fd)


def _wait_shm_quiescent(shm_path: Path, *, quiet_ms: float = 250.0, timeout_s: float = 3.0) -> None:
    """Wait until `frames.shm` sequence number stays unchanged for `quiet_ms` before standby."""
    if not shm_path.is_file():
        return
    fd = os.open(shm_path, os.O_RDONLY)
    try:
        last_seq = bench_b._read_shm_seq(fd)
        now = time.monotonic()
        stable_since = now
        deadline = now + timeout_s
        quiet_s = quiet_ms / 1000.0
        while now < deadline:
            if now - stable_since >= quiet_s:
                return
            time.sleep(0.02)
            now = time.monotonic()
            cur_seq = bench_b._read_shm_seq(fd)
            if cur_seq != last_seq:
                last_seq = cur_seq
                stable_since = now
    finally:
        os.close(fd)


def _clear_dserver_trace_logs(state_dir: Path, udid: str, engine: str) -> None:
    session_dir = state_dir / "devices" / udid / "session"
    for stale_log in (
        session_dir / "prefix" / "private" / "var" / "log" / "dserver.log",
        session_dir / "logs" / "dserver-call-stats.txt",
        session_dir / "logs" / "dserver-call-stats.txt.tmp",
    ):
        try:
            stale_log.unlink(missing_ok=True)
        except PermissionError:
            if engine == "podman":
                subprocess.run(["podman", "unshare", "rm", "-f", str(stale_log)], check=False)


def _run_boot_trial(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    engine: str,
    state_dir: Path,
    udid: str,
    shot_path: Path,
    boot_timeout_secs: int,
    fresh: bool = False,
) -> dict[str, Any]:
    t0 = time.monotonic()
    argv = [f"--engine={engine}", "simctl", "boot", udid]
    if fresh:
        argv.append("--fresh")
    boot = compat._run_xsim(xsim_bin, env, argv, timeout=boot_timeout_secs + 60)
    if boot.returncode != 0:
        raise RuntimeError(f"simctl boot failed: {boot.stderr}")
    boot_cmd_ms = round((time.monotonic() - t0) * 1000.0, 2)
    sess_json = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
    sock_dir = Path(sess_json["socket_dir"])
    serve_sock = sock_dir / "serve.sock"
    shm_path = sock_dir / "frames.shm"
    first_ms, settled_ms, metrics, grid, wall_ok = parity.wait_full_home_settled(
        xsim_bin=xsim_bin,
        env=env,
        udid=udid,
        shm_path=shm_path,
        serve_sock=serve_sock,
        shot_path=shot_path,
        t_boot_0=t0,
        home_timeout_secs=360.0,
        wallpaper_grace_secs=150.0,
        require_wallpaper=True,
    )
    parity._wait_deferred_jobs(state_dir, udid, engine)
    boot_phases = compat._read_boot_phases(state_dir, udid, engine)
    return {
        "boot_cmd_ms": boot_cmd_ms,
        "first_home_ms": first_ms,
        "settled_home_ms": settled_ms,
        "wallpaper_ready": wall_ok,
        "home_metrics": metrics,
        "home_grid": grid,
        "boot_phases": boot_phases,
        "session_json": sess_json,
    }


def _run_standby_cycle(
    *,
    cycle_idx: int,
    use_shutdown_flag: bool,
    xsim_bin: Path,
    env: dict[str, str],
    engine: str,
    state_dir: Path,
    udid: str,
    serve_sock: Path,
    shm_path: Path,
    out_dir: Path,
) -> dict[str, Any]:
    _wait_shm_quiescent(shm_path)
    standby_args = (
        [f"--engine={engine}", "simctl", "shutdown", "--standby", udid]
        if use_shutdown_flag
        else [f"--engine={engine}", "simctl", "standby", udid]
    )
    t_sb0 = time.monotonic()
    sb_res = compat._run_xsim(xsim_bin, env, standby_args, timeout=30)
    if sb_res.returncode != 0:
        raise RuntimeError(f"standby cycle {cycle_idx} failed: {sb_res.stderr}")
    standby_cli_ms = round((time.monotonic() - t_sb0) * 1000.0, 2)

    state_after_sb = probe_simctl_device_state(xsim_bin, env, udid, engine)
    if state_after_sb != "Standby":
        raise RuntimeError(f"Cycle {cycle_idx}: expected Standby state, got {state_after_sb!r}")

    sess_json = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
    freeze_raw = sess_json.get("cgroup_freeze_path")
    cpu_delta_usec: int | None = None
    if isinstance(freeze_raw, str) and freeze_raw:
        cpu_stat_path = Path(freeze_raw).with_name("cpu.stat")
        if cpu_stat_path.is_file():
            u0 = parse_cgroup_cpu_usage_usec(cpu_stat_path.read_text(encoding="utf-8"))
            time.sleep(2.0)
            u1 = parse_cgroup_cpu_usage_usec(cpu_stat_path.read_text(encoding="utf-8"))
            if u0 is not None and u1 is not None:
                cpu_delta_usec = max(0, u1 - u0)
        else:
            time.sleep(2.0)
    else:
        time.sleep(2.0)

    before_seq = read_shm_seq_now(shm_path) or 0
    t_res0 = time.monotonic()
    res_boot = compat._run_xsim(
        xsim_bin,
        env,
        [f"--engine={engine}", "simctl", "boot", udid],
        timeout=30,
    )
    t_after_cli = time.monotonic()
    if res_boot.returncode != 0:
        raise RuntimeError(f"resume cycle {cycle_idx} failed: {res_boot.stderr}")
    resume_cli_ms = round((t_after_cli - t_res0) * 1000.0, 2)

    retained_seq = read_shm_seq_now(shm_path)
    retained_frame_available_ms = (
        round((time.monotonic() - t_after_cli) * 1000.0, 2)
        if retained_seq is not None and retained_seq > 0
        else None
    )
    swipe_errors: list[Exception] = []

    def _run_wake_swipe() -> None:
        try:
            parity.swipe_norm(serve_sock, (0.82, 0.50), (0.20, 0.50), steps=14, duration_s=0.18)
        except Exception as exc:
            swipe_errors.append(exc)

    swipe_thread = threading.Thread(target=_run_wake_swipe, daemon=True)
    swipe_thread.start()
    adv = wait_for_shm_seq_advance(shm_path, before_seq, timeout_s=5.0)
    swipe_thread.join(timeout=5.0)
    if swipe_errors:
        raise RuntimeError(f"Cycle {cycle_idx}: swipe failed: {swipe_errors[0]}") from swipe_errors[0]
    if adv is None:
        raise RuntimeError(f"Cycle {cycle_idx}: resumed simulator emitted no frame within 5s after swipe")
    new_seq, t_frame = adv
    resume_to_first_frame_ms = round((t_frame - t_res0) * 1000.0, 2)
    after_thaw_to_frame_ms = round((t_frame - t_after_cli) * 1000.0, 2)

    time.sleep(0.8)
    parity.swipe_norm(serve_sock, (0.20, 0.50), (0.82, 0.50), steps=14, duration_s=0.18)
    time.sleep(1.0)

    state_after_resume = probe_simctl_device_state(xsim_bin, env, udid, engine)
    if state_after_resume != "Booted":
        raise RuntimeError(f"Cycle {cycle_idx}: expected Booted state after resume, got {state_after_resume!r}")

    if cycle_idx == 3:
        compat._run_xsim(
            xsim_bin,
            env,
            [f"--engine={engine}", "simctl", "io", udid, "screenshot", str(out_dir / "post-resume.png")],
            timeout=30,
        )

    return {
        "cycle": cycle_idx,
        "command": "shutdown --standby" if use_shutdown_flag else "standby",
        "standby_cli_ms": standby_cli_ms,
        "state_after_standby": state_after_sb,
        "cgroup_freeze_path": freeze_raw,
        "standby_cpu_delta_usec_2s": cpu_delta_usec,
        "resume_cli_ms": resume_cli_ms,
        "retained_frame_available_ms": retained_frame_available_ms,
        "resume_to_first_frame_ms": resume_to_first_frame_ms,
        "after_thaw_to_frame_ms": after_thaw_to_frame_ms,
        "seq_before": before_seq,
        "seq_after": new_seq,
        "state_after_resume": state_after_resume,
    }


def run_stage_c_bench(
    *,
    xsim_bin: Path,
    state_dir: Path,
    runtimes_dir: Path,
    apple_store: Path,
    out_dir: Path,
    engine: str = "podman",
    gpu_backend: str = "hardware",
    reuse_udid: str | None = None,
    boot_timeout_secs: int = 360,
    report_name: str = "stage-c-report.json",
) -> dict[str, Any]:
    """Run Stage C fast `full` boot, 3x cgroup v2 standby/resume, and `--fresh` verification."""
    state_dir.mkdir(parents=True, exist_ok=True)
    out_dir.mkdir(parents=True, exist_ok=True)
    if shutil.disk_usage(state_dir).free < MIN_FREE_BYTES:
        raise RuntimeError(f"Refusing live run: less than 20 GiB free on {state_dir}")

    base_env = dict(os.environ)
    base_env["XSIM_APPLE_STORE"] = str(apple_store)
    base_env["XSIM_RUNTIMES_DIR"] = str(runtimes_dir)
    base_env["XSIM_STATE_DIR"] = str(state_dir)
    base_env["XSIM_GPU_BACKEND"] = gpu_backend
    base_env["XSIM_BOOT_TIMEOUT_SECS"] = str(boot_timeout_secs)
    base_env.pop("XSIM_BOOT_PROFILE", None)
    base_env.pop("XSIM_FRAME_TRACE", None)

    udid, _created = bench_b._resolve_or_create_persistent_device(
        xsim_bin=xsim_bin,
        base_env=base_env,
        engine=engine,
        out_dir=out_dir,
        reuse_udid=reuse_udid,
    )

    try:
        print(f"[stage-c] 1/4 warmup full boot on {udid}...", flush=True)
        warmup = _run_boot_trial(
            xsim_bin=xsim_bin,
            env=base_env,
            engine=engine,
            state_dir=state_dir,
            udid=udid,
            shot_path=out_dir / "home-warmup.png",
            boot_timeout_secs=boot_timeout_secs,
        )
        warmup.pop("home_grid", None)
        shut0 = compat._run_xsim(xsim_bin, base_env, [f"--engine={engine}", "simctl", "shutdown", udid], timeout=60)
        if shut0.returncode != 0:
            raise RuntimeError(f"warmup shutdown failed: {shut0.stderr}")

        print("[stage-c] 2/4 measured warm full boot #1...", flush=True)
        warm1 = _run_boot_trial(
            xsim_bin=xsim_bin,
            env=base_env,
            engine=engine,
            state_dir=state_dir,
            udid=udid,
            shot_path=out_dir / "home-warm1.png",
            boot_timeout_secs=boot_timeout_secs,
        )
        warm1.pop("home_grid", None)
        print(
            f"[stage-c] warm #1 cmd={warm1['boot_cmd_ms']}ms first_home={warm1['first_home_ms']}ms "
            f"settled={warm1['settled_home_ms']}ms",
            flush=True,
        )
        shut1 = compat._run_xsim(xsim_bin, base_env, [f"--engine={engine}", "simctl", "shutdown", udid], timeout=60)
        if shut1.returncode != 0:
            raise RuntimeError(f"warm #1 shutdown failed: {shut1.stderr}")

        print("[stage-c] 3/4 measured traced warm full boot #2 + 3x standby/resume...", flush=True)
        _clear_dserver_trace_logs(state_dir, udid, engine)
        traced_env = dict(base_env)
        traced_env["XSIM_FRAME_TRACE"] = "1"
        warm2 = _run_boot_trial(
            xsim_bin=xsim_bin,
            env=traced_env,
            engine=engine,
            state_dir=state_dir,
            udid=udid,
            shot_path=out_dir / "home-stage-c.png",
            boot_timeout_secs=boot_timeout_secs,
        )
        home_grid = warm2.pop("home_grid")
        sess2 = warm2["session_json"]
        sock_dir = Path(sess2["socket_dir"])
        serve_sock = sock_dir / "serve.sock"
        shm_path = sock_dir / "frames.shm"
        container_name = str(sess2["container_name"])
        print(
            f"[stage-c] warm #2 cmd={warm2['boot_cmd_ms']}ms first_home={warm2['first_home_ms']}ms "
            f"settled={warm2['settled_home_ms']}ms",
            flush=True,
        )

        # Ensure initial Home has no blocking permission modal before standby cycles
        probe_dir = out_dir / "modal-probes"
        probe_dir.mkdir(parents=True, exist_ok=True)
        if any(
            parity._dismiss_maps_modals(
                xsim_bin=xsim_bin,
                env=traced_env,
                udid=udid,
                shm_path=shm_path,
                serve_sock=serve_sock,
                tmp_dir=probe_dir,
            ).values()
        ):
            compat._run_xsim(
                xsim_bin,
                traced_env,
                [f"--engine={engine}", "simctl", "io", udid, "screenshot", str(out_dir / "home-stage-c.png")],
                timeout=30,
            )
            _ = home_grid

        # Let newly-bootstrapped deferred daemons finish spawning before measuring steady-state standby/resume.
        time.sleep(3.0)

        cycles: list[dict[str, Any]] = []
        for idx, use_flag in ((1, False), (2, False), (3, True)):
            cyc = _run_standby_cycle(
                cycle_idx=idx,
                use_shutdown_flag=use_flag,
                xsim_bin=xsim_bin,
                env=traced_env,
                engine=engine,
                state_dir=state_dir,
                udid=udid,
                serve_sock=serve_sock,
                shm_path=shm_path,
                out_dir=out_dir,
            )
            cycles.append(cyc)
            print(
                f"[stage-c] standby cycle {idx} ({cyc['command']}): standby_cli={cyc['standby_cli_ms']}ms "
                f"cpu_delta_2s={cyc['standby_cpu_delta_usec_2s']}us resume_cli={cyc['resume_cli_ms']}ms "
                f"resume_to_frame={cyc['resume_to_first_frame_ms']}ms",
                flush=True,
            )

        traced_logs_dir = out_dir / "traced-logs"
        warm_audit = parity._copy_and_audit_logs(
            xsim_bin=xsim_bin,
            env=traced_env,
            state_dir=state_dir,
            udid=udid,
            engine=engine,
            container_name=container_name,
            logs_dir=traced_logs_dir,
            audit_path=out_dir / "audit-warm.json",
        )
        call_stats_src = state_dir / "devices" / udid / "session" / "logs" / "dserver-call-stats.txt"
        call_stats_dst = traced_logs_dir / "dserver-call-stats.txt"
        compat._copy_session_artifact(call_stats_src, call_stats_dst, engine)
        dserver_call_stats = bench_b.parse_dserver_call_stats(call_stats_dst)

        print("[stage-c] 4/4 standby -> --fresh clean Tier A boot check...", flush=True)
        sb_pre_fresh = compat._run_xsim(
            xsim_bin, base_env, [f"--engine={engine}", "simctl", "standby", udid], timeout=30
        )
        if sb_pre_fresh.returncode != 0:
            raise RuntimeError(f"pre-fresh standby failed: {sb_pre_fresh.stderr}")
        fresh_trial = _run_boot_trial(
            xsim_bin=xsim_bin,
            env=base_env,
            engine=engine,
            state_dir=state_dir,
            udid=udid,
            shot_path=out_dir / "home-fresh.png",
            boot_timeout_secs=boot_timeout_secs,
            fresh=True,
        )
        fresh_trial.pop("home_grid", None)
        fresh_audit = parity._copy_and_audit_logs(
            xsim_bin=xsim_bin,
            env=base_env,
            state_dir=state_dir,
            udid=udid,
            engine=engine,
            container_name=str(fresh_trial["session_json"]["container_name"]),
            logs_dir=out_dir / "fresh-logs",
            audit_path=out_dir / "audit-fresh.json",
        )
        shut_final = compat._run_xsim(
            xsim_bin, base_env, [f"--engine={engine}", "simctl", "shutdown", udid], timeout=60
        )
        if shut_final.returncode != 0:
            raise RuntimeError(f"final shutdown failed: {shut_final.stderr}")

        report = {
            "udid": udid,
            "engine": engine,
            "gpu_backend": gpu_backend,
            "warmup_boot": warmup,
            "warm_boot_1": warm1,
            "warm_boot_2": warm2,
            "standby_cycles": cycles,
            "fresh_from_standby_boot": fresh_trial,
            "dserver_call_stats": dserver_call_stats,
            "audit_warm": warm_audit,
            "audit_fresh": fresh_audit,
        }
        (out_dir / report_name).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if not warm_audit["passed"] or not fresh_audit["passed"]:
            raise RuntimeError("Strict compat audit failed during Stage C verification")
        return report
    finally:
        with contextlib.suppress(Exception):
            compat._run_xsim(xsim_bin, base_env, [f"--engine={engine}", "simctl", "shutdown", udid], timeout=30)


def main(argv: list[str] | None = None) -> int:
    """CLI entry point for Stage C fast boot & standby/resume benchmark."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--xsim-bin", type=Path, required=True)
    parser.add_argument("--state-dir", type=Path, required=True)
    parser.add_argument("--runtimes-dir", type=Path, required=True)
    parser.add_argument("--apple-store", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--engine", choices=("podman", "docker"), default="podman")
    parser.add_argument("--gpu-backend", choices=("hardware", "lavapipe"), default="hardware")
    parser.add_argument("--reuse-udid", default=None)
    parser.add_argument("--report-name", default="stage-c-report.json")
    args = parser.parse_args(argv)
    report = run_stage_c_bench(
        xsim_bin=args.xsim_bin,
        state_dir=args.state_dir,
        runtimes_dir=args.runtimes_dir,
        apple_store=args.apple_store,
        out_dir=args.out_dir,
        engine=args.engine,
        gpu_backend=args.gpu_backend,
        reuse_udid=args.reuse_udid,
        report_name=args.report_name,
    )
    print(
        json.dumps(
            {
                "warm_boot_1": {
                    "boot_cmd_ms": report["warm_boot_1"]["boot_cmd_ms"],
                    "first_home_ms": report["warm_boot_1"]["first_home_ms"],
                    "settled_home_ms": report["warm_boot_1"]["settled_home_ms"],
                },
                "warm_boot_2": {
                    "boot_cmd_ms": report["warm_boot_2"]["boot_cmd_ms"],
                    "first_home_ms": report["warm_boot_2"]["first_home_ms"],
                    "settled_home_ms": report["warm_boot_2"]["settled_home_ms"],
                },
                "standby_cycles": report["standby_cycles"],
                "fresh_from_standby_boot": {
                    "boot_cmd_ms": report["fresh_from_standby_boot"]["boot_cmd_ms"],
                    "first_home_ms": report["fresh_from_standby_boot"]["first_home_ms"],
                    "settled_home_ms": report["fresh_from_standby_boot"]["settled_home_ms"],
                },
            },
            indent=2,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
