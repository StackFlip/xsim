#!/usr/bin/env python3
"""Stage B live interactive animation FPS benchmark and host frame-time attribution profiler."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import shutil
import statistics
import struct
import subprocess
import sys
import threading
import time
from collections.abc import Sequence
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import run_compat_suite as compat  # noqa: E402
from runtime import run_stage_a_parity as parity  # noqa: E402

MIN_FREE_BYTES = compat.MIN_FREE_BYTES
XSFR_MAGIC = compat.XSIM_FRAME_SHM_MAGIC
XSFR_SEQ_OFFSET = 24
ACTIVE_INTERVAL_MIN_MS = 0.5
ACTIVE_INTERVAL_MAX_MS = 1000.0

SFB_FIELDS = (
    "lookup_us",
    "export_us",
    "export_copy_us",
    "export_send_us",
    "export_sha256_us",
    "reply_destroy_us",
    "cb_us",
    "total_us",
    "payload_bytes",
)
METAL_SIM_FIELDS = (
    "buf_hash_us",
    "buf_in_us",
    "tex_in_us",
    "sync_in_us",
    "pack_us",
    "rpc_us",
    "readback_us",
    "iosurface_copy_us",
    "buf_out_us",
    "status_us",
    "total_us",
    "bytes_in",
    "bytes_out",
)
GPUD_SUBMIT_FIELDS = (
    "lock_wait_us",
    "sync_in_us",
    "encode_us",
    "wait_us",
    "sync_out_us",
    "total_us",
    "segs",
    "passes",
    "draws",
    "blits",
    "dispatches",
    "written_tex",
    "written_buf",
)
GPUD_GET_BYTES_FIELDS = ("lock_wait_us", "get_bytes_us", "total_us", "bytes")
GPUD_PRESENT_FIELDS = ("gpu_direct", "dmabuf", "lock_wait_us", "present_us", "total_us", "rect_bytes")
GPUD_PIPELINE_FIELDS = ("lock_wait_us", "compile_us", "total_us")
GPUD_PIPELINE_FINISH_FIELDS = ("finish_us",)
SERVE_INGEST_FIELDS = ("ingest_us", "bytes")


def _nearest_rank_percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    idx = min(len(sorted_vals) - 1, max(0, int((len(sorted_vals) - 1) * pct)))
    return float(sorted_vals[idx])


def compute_active_fps_stats(timestamps: Sequence[float]) -> dict[str, Any]:
    """Compute active-burst interval distribution and FPS from frame arrival timestamps (seconds)."""
    ordered = sorted(float(ts) for ts in timestamps)
    intervals_ms = [
        (t1 - t0) * 1000.0
        for t0, t1 in zip(ordered, ordered[1:], strict=False)
        if ACTIVE_INTERVAL_MIN_MS <= (t1 - t0) * 1000.0 <= ACTIVE_INTERVAL_MAX_MS
    ]
    if not intervals_ms:
        return {
            "frame_count": len(ordered),
            "interval_count": 0,
            "median_dt_ms": 0.0,
            "p90_dt_ms": 0.0,
            "mean_dt_ms": 0.0,
            "active_fps": 0.0,
        }
    sorted_dt = sorted(intervals_ms)
    median_dt = float(statistics.median(sorted_dt))
    p90_dt = _nearest_rank_percentile(sorted_dt, 0.90)
    mean_dt = sum(sorted_dt) / float(len(sorted_dt))
    return {
        "frame_count": len(ordered),
        "interval_count": len(sorted_dt),
        "median_dt_ms": round(median_dt, 2),
        "p90_dt_ms": round(p90_dt, 2),
        "mean_dt_ms": round(mean_dt, 2),
        "active_fps": round(1000.0 / median_dt, 2) if median_dt > 0.0 else 0.0,
    }


def _parse_kv_ints(line: str) -> dict[str, int]:
    fields: dict[str, int] = {}
    for token in line.split():
        if "=" not in token:
            continue
        key, val = token.split("=", 1)
        if val.isdigit():
            fields[key] = int(val)
        elif val == "true":
            fields[key] = 1
        elif val == "false":
            fields[key] = 0
    return fields


def _summarize_trace_records(records: list[dict[str, int]], fields: tuple[str, ...]) -> dict[str, Any]:
    summary: dict[str, Any] = {"count": len(records)}
    if not records:
        return summary
    metrics: dict[str, dict[str, float]] = {}
    for field in fields:
        vals = [float(rec[field]) for rec in records if field in rec]
        if not vals:
            continue
        vals_sorted = sorted(vals)
        mean_v = sum(vals_sorted) / float(len(vals_sorted))
        med_v = float(statistics.median(vals_sorted))
        p90_v = _nearest_rank_percentile(vals_sorted, 0.90)
        if field.endswith("_bytes") or field in ("bytes", "bytes_in", "bytes_out"):
            metrics[field] = {
                "mean_bytes": round(mean_v, 1),
                "total_mb": round(sum(vals_sorted) / (1024.0 * 1024.0), 2),
            }
        else:
            metrics[field] = {
                "mean": round(mean_v, 2),
                "median": round(med_v, 2),
                "p90": round(p90_v, 2),
                "total_ms": round(sum(vals_sorted) / 1000.0, 2),
            }
    summary["metrics"] = metrics
    return summary


def _field_mean(section: dict[str, Any], field: str) -> float:
    metrics = section.get("metrics")
    if not isinstance(metrics, dict):
        return 0.0
    entry = metrics.get(field)
    if not isinstance(entry, dict):
        return 0.0
    return float(entry.get("mean", entry.get("mean_bytes", 0.0)))


def _field_total(section: dict[str, Any], field: str, key: str = "total_ms") -> float:
    metrics = section.get("metrics")
    if not isinstance(metrics, dict):
        return 0.0
    entry = metrics.get(field)
    if not isinstance(entry, dict):
        return 0.0
    return float(entry.get(key, 0.0))


def parse_frame_trace_logs(logs_dir: Path) -> dict[str, Any]:
    """Parse `FRAME_TRACE` lines from `sfb-listener`, `metal-sim-server`, `gpud`, and `serve` logs."""
    sfb_records: list[dict[str, int]] = []
    metal_records: list[dict[str, int]] = []
    gpud_submit_records: list[dict[str, int]] = []
    gpud_get_bytes_records: list[dict[str, int]] = []
    gpud_present_records: list[dict[str, int]] = []
    gpud_pipeline_records: list[dict[str, int]] = []
    gpud_finish_records: list[dict[str, int]] = []
    gpud_cache_records: list[dict[str, int]] = []
    serve_ingest_records: list[dict[str, int]] = []

    log_specs: tuple[tuple[str, str, list[dict[str, int]]], ...] = (
        ("sfb-listener.log", "FRAME_TRACE sfb_listener ", sfb_records),
        ("metal-sim-server.log", "FRAME_TRACE metal_sim ", metal_records),
        ("gpud.log", "FRAME_TRACE vulkan_host ", gpud_submit_records),
        ("gpud.log", "FRAME_TRACE vulkan_get_bytes ", gpud_get_bytes_records),
        ("gpud.log", "FRAME_TRACE gpud_present ", gpud_present_records),
        ("gpud.log", "FRAME_TRACE gpud_pipeline ", gpud_pipeline_records),
        ("gpud.log", "FRAME_TRACE gpud_pipeline_finish ", gpud_finish_records),
        ("gpud.log", "FRAME_TRACE gpud_cache_metrics ", gpud_cache_records),
        ("serve.log", "xsim-serve ingest ", serve_ingest_records),
    )
    by_file: dict[str, list[tuple[str, list[dict[str, int]]]]] = {}
    for fname, marker, dest in log_specs:
        by_file.setdefault(fname, []).append((marker, dest))

    for fname, extractors in by_file.items():
        path = logs_dir / fname
        if not path.is_file():
            continue
        for raw_line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            for marker, dest in extractors:
                if marker in raw_line:
                    dest.append(_parse_kv_ints(raw_line))
                    break

    sfb_sum = _summarize_trace_records(sfb_records, SFB_FIELDS)
    metal_sum = _summarize_trace_records(metal_records, METAL_SIM_FIELDS)
    gpud_submit_sum = _summarize_trace_records(gpud_submit_records, GPUD_SUBMIT_FIELDS)
    gpud_gb_sum = _summarize_trace_records(gpud_get_bytes_records, GPUD_GET_BYTES_FIELDS)
    gpud_present_sum = _summarize_trace_records(gpud_present_records, GPUD_PRESENT_FIELDS)
    gpud_pipeline_sum = _summarize_trace_records(gpud_pipeline_records, GPUD_PIPELINE_FIELDS)
    gpud_finish_sum = _summarize_trace_records(gpud_finish_records, GPUD_PIPELINE_FINISH_FIELDS)
    gpud_cache_metrics = gpud_cache_records[-1] if gpud_cache_records else {}
    serve_sum = _summarize_trace_records(serve_ingest_records, SERVE_INGEST_FIELDS)

    return {
        "sfb_listener": sfb_sum,
        "metal_sim": metal_sum,
        "gpud_submit": gpud_submit_sum,
        "gpud_get_bytes": gpud_gb_sum,
        "gpud_present": gpud_present_sum,
        "gpud_pipeline": gpud_pipeline_sum,
        "gpud_pipeline_finish": gpud_finish_sum,
        "gpud_cache_metrics": gpud_cache_metrics,
        "serve_ingest": serve_sum,
        "attribution_summary": {
            "sfb_listener_count": int(sfb_sum["count"]),
            "sfb_listener_total_mean_us": _field_mean(sfb_sum, "total_us"),
            "sfb_listener_lookup_mean_us": _field_mean(sfb_sum, "lookup_us"),
            "sfb_listener_export_mean_us": _field_mean(sfb_sum, "export_us"),
            "sfb_listener_export_copy_mean_us": _field_mean(sfb_sum, "export_copy_us"),
            "sfb_listener_export_send_mean_us": _field_mean(sfb_sum, "export_send_us"),
            "sfb_listener_reply_destroy_mean_us": _field_mean(sfb_sum, "reply_destroy_us"),
            "sfb_listener_cb_mean_us": _field_mean(sfb_sum, "cb_us"),
            "metal_sim_count": int(metal_sum["count"]),
            "metal_sim_skipped_iosurfaces_count": sum(rec.get("skipped_iosurfaces", 0) for rec in metal_records),
            "metal_sim_total_mean_us": _field_mean(metal_sum, "total_us"),
            "metal_sim_readback_mean_us": _field_mean(metal_sum, "readback_us"),
            "metal_sim_rpc_mean_us": _field_mean(metal_sum, "rpc_us"),
            "metal_sim_iosurface_copy_mean_us": _field_mean(metal_sum, "iosurface_copy_us"),
            "metal_sim_buf_hash_mean_us": _field_mean(metal_sum, "buf_hash_us"),
            "metal_sim_bytes_out_mb": _field_total(metal_sum, "bytes_out", "total_mb"),
            "gpud_submit_count": int(gpud_submit_sum["count"]),
            "gpud_submit_total_mean_us": _field_mean(gpud_submit_sum, "total_us"),
            "gpud_submit_wait_mean_us": _field_mean(gpud_submit_sum, "wait_us"),
            "gpud_submit_encode_mean_us": _field_mean(gpud_submit_sum, "encode_us"),
            "gpud_submit_sync_in_mean_us": _field_mean(gpud_submit_sum, "sync_in_us"),
            "gpud_submit_lock_wait_mean_us": _field_mean(gpud_submit_sum, "lock_wait_us"),
            "gpud_get_bytes_count": int(gpud_gb_sum["count"]),
            "gpud_get_bytes_mean_us": _field_mean(gpud_gb_sum, "get_bytes_us"),
            "gpud_get_bytes_total_us": _field_mean(gpud_gb_sum, "total_us"),
            "gpud_get_bytes_total_mb": _field_total(gpud_gb_sum, "bytes", "total_mb"),
            "gpud_present_count": int(gpud_present_sum["count"]),
            "gpud_present_gpu_direct_count": sum(rec.get("gpu_direct", 0) for rec in gpud_present_records),
            "gpud_present_dmabuf_count": sum(rec.get("dmabuf", 0) for rec in gpud_present_records),
            "gpud_present_lock_wait_mean_us": _field_mean(gpud_present_sum, "lock_wait_us"),
            "gpud_present_lock_wait_total_ms": _field_total(gpud_present_sum, "lock_wait_us", "total_ms"),
            "gpud_present_mean_us": _field_mean(gpud_present_sum, "present_us"),
            "gpud_present_total_mean_us": _field_mean(gpud_present_sum, "total_us"),
            "gpud_pipeline_count": int(gpud_pipeline_sum["count"]),
            "gpud_pipeline_compile_mean_us": _field_mean(gpud_pipeline_sum, "compile_us"),
            "gpud_pipeline_compile_total_ms": _field_total(gpud_pipeline_sum, "compile_us", "total_ms"),
            "gpud_pipeline_lock_wait_mean_us": _field_mean(gpud_pipeline_sum, "lock_wait_us"),
            "gpud_pipeline_total_mean_us": _field_mean(gpud_pipeline_sum, "total_us"),
            "gpud_pipeline_finish_count": int(gpud_finish_sum["count"]),
            "gpud_pipeline_finish_ok_count": sum(rec.get("ok", 0) for rec in gpud_finish_records),
            "gpud_pipeline_finish_mean_us": _field_mean(gpud_finish_sum, "finish_us"),
            "gpud_pipeline_finish_total_ms": _field_total(gpud_finish_sum, "finish_us", "total_ms"),
            "serve_ingest_count": int(serve_sum["count"]),
            "serve_ingest_mean_us": _field_mean(serve_sum, "ingest_us"),
        },
    }


def parse_sfb_wall_timestamps_us(logs_dir: Path) -> list[int]:
    """Extract sorted `ts_wall_us` integers from `FRAME_TRACE sfb_listener` lines."""
    path = logs_dir / "sfb-listener.log"
    if not path.is_file():
        return []
    timestamps: list[int] = []
    for raw_line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if "FRAME_TRACE sfb_listener " not in raw_line:
            continue
        ts_us = _parse_kv_ints(raw_line).get("ts_wall_us")
        if ts_us is not None:
            timestamps.append(ts_us)
    timestamps.sort()
    return timestamps


def compute_source_timing_for_window(
    sfb_timestamps_us: Sequence[int],
    start_wall_us: int,
    end_wall_us: int,
) -> dict[str, Any]:
    """Compute unquantized FPS statistics from container `sfb-listener` timestamps inside `[start, end]`."""
    window_secs = [
        float(ts) / 1_000_000.0
        for ts in sfb_timestamps_us
        if start_wall_us <= ts <= end_wall_us
    ]
    return compute_active_fps_stats(window_secs)


def parse_dserver_call_stats(stats_path: Path, top_n: int = 30) -> dict[str, Any] | None:
    """Parse `darlingserver` JSON call frequency and timing histogram if present."""
    if not stats_path.is_file():
        return None
    try:
        loaded = json.loads(stats_path.read_text(encoding="utf-8", errors="replace"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(loaded, dict):
        return None
    raw_calls = loaded.get("calls")
    top_calls = raw_calls[:top_n] if isinstance(raw_calls, list) else []
    result: dict[str, Any] = {
        "total": int(loaded.get("total", 0)),
        "other": int(loaded.get("other", 0)),
        "top_calls": top_calls,
    }
    if isinstance(loaded.get("kernel_async"), dict):
        result["kernel_async"] = loaded["kernel_async"]
    if isinstance(loaded.get("fiber_resumes"), dict):
        result["fiber_resumes"] = loaded["fiber_resumes"]
    if isinstance(loaded.get("top_pids"), list):
        result["top_pids"] = loaded["top_pids"][:40]
    if isinstance(loaded.get("top_mig"), list):
        result["top_mig"] = loaded["top_mig"][:30]
    return result


def _read_dserver_call_stats_json(stats_path: Path, engine: str) -> dict[str, Any] | None:
    raw = ""
    try:
        if not stats_path.is_file():
            return None
        raw = stats_path.read_text(encoding="utf-8", errors="replace")
    except PermissionError:
        if engine == "podman":
            res = subprocess.run(
                ["podman", "unshare", "cat", str(stats_path)],
                capture_output=True,
                text=True,
                timeout=5,
                check=False,
            )
            if res.returncode != 0:
                return None
            raw = res.stdout
    except OSError:
        return None
    if not raw.strip():
        return None
    try:
        loaded = json.loads(raw)
    except json.JSONDecodeError:
        return None
    return loaded if isinstance(loaded, dict) else None


def _diff_dserver_call_stats(before: dict[str, Any], after: dict[str, Any], top_n: int = 30) -> dict[str, Any]:
    def _counter_delta(key: str) -> dict[str, Any]:
        raw_b = before.get(key)
        raw_a = after.get(key)
        b: dict[str, Any] = raw_b if isinstance(raw_b, dict) else {}
        a: dict[str, Any] = raw_a if isinstance(raw_a, dict) else {}
        dc = max(0, int(a.get("count", 0)) - int(b.get("count", 0)))
        dns = max(0, int(a.get("total_ns", 0)) - int(b.get("total_ns", 0)))
        return {"count": dc, "total_ns": dns, "total_ms": round(dns / 1_000_000.0, 2)}

    b_calls: dict[str, dict[str, Any]] = {}
    for c in before.get("calls") or []:
        if isinstance(c, dict) and "name" in c:
            b_calls[str(c.get("number", c["name"]))] = c
    call_deltas: list[dict[str, Any]] = []
    for c in after.get("calls") or []:
        if not isinstance(c, dict) or "name" not in c:
            continue
        k = str(c.get("number", c["name"]))
        bc = b_calls.get(k, {})
        dc = max(0, int(c.get("count", 0)) - int(bc.get("count", 0)))
        de = max(0, int(c.get("exec_count", 0)) - int(bc.get("exec_count", 0)))
        dns = max(0, int(c.get("total_ns", 0)) - int(bc.get("total_ns", 0)))
        di = max(0, int(c.get("inline_count", 0)) - int(bc.get("inline_count", 0)))
        df = max(0, int(c.get("fiber_count", 0)) - int(bc.get("fiber_count", 0)))
        if dc == 0 and de == 0 and dns == 0:
            continue
        call_deltas.append(
            {
                "number": c.get("number"),
                "raw": c.get("raw"),
                "name": c.get("name"),
                "count": dc,
                "exec_count": de,
                "total_ns": dns,
                "total_ms": round(dns / 1_000_000.0, 2),
                "inline_count": di,
                "fiber_count": df,
            }
        )
    call_deltas.sort(key=lambda r: (r["total_ns"], r["count"]), reverse=True)

    b_pids: dict[int, dict[str, Any]] = {}
    for p in before.get("top_pids") or []:
        if isinstance(p, dict) and "linux_pid" in p:
            b_pids[int(p["linux_pid"])] = p
    pid_deltas: list[dict[str, Any]] = []
    for p in after.get("top_pids") or []:
        if not isinstance(p, dict) or "linux_pid" not in p:
            continue
        lpid = int(p["linux_pid"])
        bp = b_pids.get(lpid, {})
        dc = max(0, int(p.get("count", 0)) - int(bp.get("count", 0)))
        dns = max(0, int(p.get("total_ns", 0)) - int(bp.get("total_ns", 0)))
        if dc == 0 and dns == 0:
            continue
        pid_deltas.append(
            {
                "linux_pid": lpid,
                "darwin_pid": p.get("darwin_pid"),
                "comm": p.get("comm"),
                "count": dc,
                "total_ns": dns,
                "total_ms": round(dns / 1_000_000.0, 2),
            }
        )
    pid_deltas.sort(key=lambda r: (r["total_ns"], r["count"]), reverse=True)

    b_mig: dict[int, dict[str, Any]] = {}
    for m in before.get("top_mig") or []:
        if isinstance(m, dict) and "msgh_id" in m:
            b_mig[int(m["msgh_id"])] = m
    mig_deltas: list[dict[str, Any]] = []
    for m in after.get("top_mig") or []:
        if not isinstance(m, dict) or "msgh_id" not in m:
            continue
        mid = int(m["msgh_id"])
        bm = b_mig.get(mid, {})
        dc = max(0, int(m.get("count", 0)) - int(bm.get("count", 0)))
        dns = max(0, int(m.get("total_ns", 0)) - int(bm.get("total_ns", 0)))
        if dc == 0 and dns == 0:
            continue
        mig_deltas.append(
            {
                "msgh_id": mid,
                "count": dc,
                "total_ns": dns,
                "total_ms": round(dns / 1_000_000.0, 2),
            }
        )
    mig_deltas.sort(key=lambda r: (r["total_ns"], r["count"]), reverse=True)

    return {
        "total": max(0, int(after.get("total", 0)) - int(before.get("total", 0))),
        "other": max(0, int(after.get("other", 0)) - int(before.get("other", 0))),
        "kernel_async": _counter_delta("kernel_async"),
        "fiber_resumes": _counter_delta("fiber_resumes"),
        "calls": call_deltas[:top_n],
        "top_pids": pid_deltas[:top_n],
        "top_mig": mig_deltas[:top_n],
    }


def _parse_proc_stat_line(stat_line: str, cmdline: str = "") -> tuple[int, str, int, int] | None:
    lparen = stat_line.find("(")
    rparen = stat_line.rfind(")")
    if lparen < 0 or rparen <= lparen:
        return None
    rest = stat_line[rparen + 2 :].split()
    if len(rest) < 13:
        return None
    try:
        pid = int(stat_line[:lparen].strip())
        utime = int(rest[11])
        stime = int(rest[12])
    except ValueError:
        return None
    comm = stat_line[lparen + 1 : rparen]
    cmd = cmdline.strip()
    label = f"{comm} [{cmd}]" if cmd and comm not in cmd else cmd or comm
    return (pid, label, utime, stime)


def _extract_proc_comm(stat_line: str) -> str:
    lparen = stat_line.find("(")
    rparen = stat_line.rfind(")")
    if lparen < 0 or rparen <= lparen:
        return ""
    return stat_line[lparen + 1 : rparen]


def _snapshot_container_proc(engine: str, container_name: str) -> dict[tuple[str, int], tuple[str, int]]:
    script = (
        "for d in /proc/[0-9]*; do "
        '[ -r "$d/stat" ] || continue; '
        's=$(cat "$d/stat" 2>/dev/null) || continue; '
        'c=$(tr "\\0" " " < "$d/cmdline" 2>/dev/null | cut -c1-80); '
        'printf "%s\\t%s\\n" "$s" "$c"; '
        "done"
    )
    res = subprocess.run(
        [engine, "exec", container_name, "sh", "-c", script],
        capture_output=True,
        text=True,
        timeout=5,
        check=False,
    )
    if res.returncode != 0:
        return {}
    snap: dict[tuple[str, int], tuple[str, int]] = {}
    for raw in res.stdout.splitlines():
        stat_part, _, cmdline = raw.partition("\t")
        parsed = _parse_proc_stat_line(stat_part, cmdline)
        if parsed is not None:
            pid, label, utime, stime = parsed
            snap[("container", pid)] = (label, utime + stime)
    return snap


def _snapshot_dserver_threads(engine: str, container_name: str) -> dict[int, tuple[str, int]]:
    script = (
        "for p in /proc/[0-9]*/comm; do "
        '[ -r "$p" ] || continue; '
        'c=$(cat "$p" 2>/dev/null) || continue; '
        'if [ "$c" = "darlingserver" ]; then '
        "d=${p%/comm}; "
        'for t in "$d"/task/[0-9]*/stat; do '
        '[ -r "$t" ] && cat "$t" 2>/dev/null; '
        "done; "
        "break; "
        "fi; "
        "done"
    )
    res = subprocess.run(
        [engine, "exec", container_name, "sh", "-c", script],
        capture_output=True,
        text=True,
        timeout=5,
        check=False,
    )
    if res.returncode != 0:
        return {}
    snap: dict[int, tuple[str, int]] = {}
    for raw in res.stdout.splitlines():
        parsed = _parse_proc_stat_line(raw, "")
        if parsed is not None:
            tid, comm, utime, stime = parsed
            snap[tid] = (comm, utime + stime)
    return snap


def _diff_thread_snapshots(
    before: dict[int, tuple[str, int]],
    after: dict[int, tuple[str, int]],
    wall_s: float,
    top_n: int = 16,
) -> list[dict[str, Any]]:
    clk_tck = float(os.sysconf("SC_CLK_TCK")) if hasattr(os, "sysconf") else 100.0
    rows: list[tuple[int, dict[str, Any]]] = []
    for tid, (comm, ticks_after) in after.items():
        prev = before.get(tid)
        delta = ticks_after if (prev is None or ticks_after < prev[1]) else (ticks_after - prev[1])
        if delta <= 0:
            continue
        cpu_ms = round(1000.0 * float(delta) / clk_tck, 1)
        cpu_pct = round(100.0 * float(delta) / (clk_tck * wall_s), 1) if wall_s > 0.0 else 0.0
        rows.append((delta, {"tid": tid, "comm": comm, "ticks": delta, "cpu_ms": cpu_ms, "cpu_pct": cpu_pct}))
    rows.sort(key=lambda item: item[0], reverse=True)
    return [item[1] for item in rows[:top_n]]


def _snapshot_host_proc() -> dict[tuple[str, int], tuple[str, int]]:
    snap: dict[tuple[str, int], tuple[str, int]] = {}
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return snap
    for entry in proc_root.iterdir():
        if not entry.name.isdigit():
            continue
        try:
            stat_line = (entry / "stat").read_text(encoding="utf-8", errors="replace")
            raw_cmd = (entry / "cmdline").read_bytes()
        except OSError:
            continue
        cmdline = raw_cmd.replace(b"\x00", b" ").decode("utf-8", errors="replace")[:80]
        comm = _extract_proc_comm(stat_line)
        first_tok = cmdline.strip().split(" ", 1)[0]
        tok_name = first_tok.rsplit("/", 1)[-1]
        if not (
            comm.startswith("xsim") or tok_name.startswith("xsim") or tok_name in ("conmon", "apfs-fuse", "podman")
        ):
            continue
        parsed = _parse_proc_stat_line(stat_line, cmdline)
        if parsed is not None:
            pid, label, utime, stime = parsed
            snap[("host", pid)] = (label, utime + stime)
    return snap


def _diff_proc_snapshots(
    before: dict[tuple[str, int], tuple[str, int]],
    after: dict[tuple[str, int], tuple[str, int]],
    wall_s: float,
    top_n: int = 12,
) -> list[dict[str, Any]]:
    clk_tck = float(os.sysconf("SC_CLK_TCK")) if hasattr(os, "sysconf") else 100.0
    rows: list[tuple[int, dict[str, Any]]] = []
    for key, (label, ticks_after) in after.items():
        prev = before.get(key)
        delta = ticks_after if (prev is None or ticks_after < prev[1]) else (ticks_after - prev[1])
        if delta <= 0:
            continue
        cpu_ms = round(1000.0 * float(delta) / clk_tck, 1)
        cpu_pct = round(100.0 * float(delta) / (clk_tck * wall_s), 1) if wall_s > 0.0 else 0.0
        scope, pid = key
        rows.append(
            (
                delta,
                {
                    "scope": scope,
                    "pid": pid,
                    "proc": label,
                    "ticks": delta,
                    "cpu_ms": cpu_ms,
                    "cpu_pct": cpu_pct,
                },
            )
        )
    rows.sort(key=lambda item: item[0], reverse=True)
    return [item[1] for item in rows[:top_n]]


def _read_shm_seq(fd: int) -> int | None:
    hdr = os.pread(fd, 32, 0)
    if len(hdr) != 32:
        return None
    magic, ver = struct.unpack("<II", hdr[:8])
    if magic != XSFR_MAGIC or ver != 1:
        return None
    return int(struct.unpack("<Q", hdr[XSFR_SEQ_OFFSET:32])[0])


class ShmFrameSampler:
    """High-frequency `frames.shm` `XSFR` sequence poller for live animation FPS measurement."""

    def __init__(self, shm_path: Path, poll_interval_s: float = 0.002) -> None:
        """Initialize poller targeting `shm_path` at `poll_interval_s` cadence."""
        self.shm_path = shm_path
        self.poll_interval_s = poll_interval_s
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._samples: list[tuple[float, int]] = []
        self._last_seq = 0
        self._thread: threading.Thread | None = None

    @property
    def last_seq(self) -> int:
        """Return the highest `XSFR` sequence number observed."""
        with self._lock:
            return self._last_seq

    def start(self) -> None:
        """Start the background sampler thread after recording any pre-existing sequence."""
        if self._thread is not None:
            return
        if self.shm_path.is_file():
            with contextlib.suppress(OSError):
                fd = os.open(self.shm_path, os.O_RDONLY)
                try:
                    cur_seq = _read_shm_seq(fd)
                finally:
                    os.close(fd)
                if cur_seq is not None:
                    with self._lock:
                        self._last_seq = cur_seq
        self._thread = threading.Thread(target=self._run, name="shm-frame-sampler", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        """Stop the background sampler thread and wait briefly for exit."""
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=2.0)

    def mark(self) -> int:
        """Return the current sample count as a window boundary marker."""
        with self._lock:
            return len(self._samples)

    def slice_timestamps(self, start_idx: int, end_idx: int) -> list[float]:
        """Return timestamps captured in `[start_idx, end_idx)`."""
        with self._lock:
            return [ts for ts, _seq in self._samples[start_idx:end_idx]]

    def _run(self) -> None:
        fd: int | None = None
        fd_ino: int | None = None
        poll_count = 0
        try:
            while not self._stop.is_set():
                if fd is None:
                    if self.shm_path.is_file():
                        try:
                            new_fd = os.open(self.shm_path, os.O_RDONLY)
                            try:
                                fd_ino = os.fstat(new_fd).st_ino
                            except OSError:
                                os.close(new_fd)
                                raise
                            fd = new_fd
                        except OSError:
                            fd = None
                            fd_ino = None
                    if fd is None:
                        time.sleep(self.poll_interval_s)
                        continue
                poll_count += 1
                try:
                    if poll_count % 50 == 0 and os.stat(self.shm_path).st_ino != fd_ino:
                        os.close(fd)
                        fd = None
                        fd_ino = None
                        continue
                    seq = _read_shm_seq(fd)
                    if seq is None:
                        with contextlib.suppress(OSError):
                            if os.stat(self.shm_path).st_ino != fd_ino:
                                os.close(fd)
                                fd = None
                                fd_ino = None
                                continue
                    elif seq > self._last_seq:
                        now = time.monotonic()
                        with self._lock:
                            self._last_seq = seq
                            self._samples.append((now, seq))
                except OSError:
                    with contextlib.suppress(OSError):
                        os.close(fd)
                    fd = None
                    fd_ino = None
                time.sleep(self.poll_interval_s)
        finally:
            if fd is not None:
                with contextlib.suppress(OSError):
                    os.close(fd)


def _resolve_or_create_persistent_device(
    *,
    xsim_bin: Path,
    base_env: dict[str, str],
    engine: str,
    out_dir: Path,
    reuse_udid: str | None,
) -> tuple[str, bool]:
    udid_file = out_dir / "device-udid.txt"
    if reuse_udid is not None:
        udid = reuse_udid.strip()
        udid_file.write_text(f"{udid}\n", encoding="utf-8")
        return udid, False
    if udid_file.is_file():
        saved = udid_file.read_text(encoding="utf-8").strip()
        if saved:
            return saved, False
    create_res = compat._run_xsim(
        xsim_bin, base_env, [f"--engine={engine}", "simctl", "create", "StageB-Bench", "iPhone 17e"]
    )
    if create_res.returncode != 0:
        raise RuntimeError(f"simctl create failed: {create_res.stderr}")
    udid = create_res.stdout.strip()
    udid_file.write_text(f"{udid}\n", encoding="utf-8")
    return udid, True


def _boot_and_settle_home(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    engine: str,
    state_dir: Path,
    udid: str,
    shot_path: Path,
    boot_timeout_secs: int,
    home_timeout_secs: float,
    wallpaper_grace_secs: float,
    require_wallpaper: bool,
) -> tuple[float, float, float, dict[str, float | int], list[tuple[int, int, int]], bool, str, Path]:
    t0 = time.monotonic()
    boot = compat._run_xsim(
        xsim_bin,
        env,
        [f"--engine={engine}", "simctl", "boot", udid],
        timeout=boot_timeout_secs + 60,
    )
    if boot.returncode != 0:
        raise RuntimeError(f"simctl boot failed: {boot.stderr}")
    boot_cmd_ms = round((time.monotonic() - t0) * 1000.0, 2)
    sess_json = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
    container_name = str(sess_json["container_name"])
    sock_dir = Path(sess_json["socket_dir"])
    serve_sock = sock_dir / "serve.sock"
    shm_path = sock_dir / "frames.shm"
    first_ms, settled_ms, metrics, grid, wallpaper_ok = parity.wait_full_home_settled(
        xsim_bin=xsim_bin,
        env=env,
        udid=udid,
        shm_path=shm_path,
        serve_sock=serve_sock,
        shot_path=shot_path,
        t_boot_0=t0,
        home_timeout_secs=home_timeout_secs,
        wallpaper_grace_secs=wallpaper_grace_secs,
        require_wallpaper=require_wallpaper,
    )
    parity._wait_deferred_jobs(state_dir, udid, engine)
    return boot_cmd_ms, first_ms, settled_ms, metrics, grid, wallpaper_ok, container_name, sock_dir


def _run_home_swipes(serve_sock: Path) -> None:
    for _ in range(3):
        parity.swipe_norm(serve_sock, (0.85, 0.50), (0.15, 0.50), steps=16, duration_s=0.35)
        time.sleep(1.2)
        parity.swipe_norm(serve_sock, (0.15, 0.50), (0.85, 0.50), steps=16, duration_s=0.35)
        time.sleep(1.2)


def _launch_app_with_retry(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    bundle_id: str,
    label: str,
) -> None:
    res = compat._run_xsim(xsim_bin, env, ["simctl", "launch", udid, bundle_id], timeout=45)
    if res.returncode != 0 and parity._is_transient_fbs_error(res.stderr):
        time.sleep(5.0)
        res = compat._run_xsim(xsim_bin, env, ["simctl", "launch", udid, bundle_id], timeout=45)
    if res.returncode != 0:
        raise RuntimeError(f"{label} launch failed: {res.stderr}")


def _run_settings_scroll(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    serve_sock: Path,
    shm_path: Path,
    home_grid: list[tuple[int, int, int]],
) -> None:
    _launch_app_with_retry(
        xsim_bin=xsim_bin,
        env=env,
        udid=udid,
        bundle_id="com.apple.Preferences",
        label="Settings",
    )
    time.sleep(3.0)
    for _ in range(3):
        parity.swipe_norm(serve_sock, (0.50, 0.78), (0.50, 0.25), steps=14, duration_s=0.25)
        time.sleep(1.0)
    parity.swipe_norm(serve_sock, (0.50, 0.25), (0.50, 0.78), steps=14, duration_s=0.25)
    time.sleep(1.0)
    compat._wait_return_home(shm_path, serve_sock, home_grid)


def _run_app_transitions(
    *,
    serve_sock: Path,
    shm_path: Path,
    home_grid: list[tuple[int, int, int]],
) -> None:
    by_slug = {slug: coords for slug, _, _, coords in compat.PAGE1_BUNDLED_APPS}
    cal_x, cal_y = by_slug["calendar"]
    wal_x, wal_y = by_slug["wallet"]
    parity.tap_norm(serve_sock, cal_x, cal_y)
    time.sleep(4.0)
    compat._wait_return_home(shm_path, serve_sock, home_grid)
    time.sleep(3.0)
    parity.tap_norm(serve_sock, wal_x, wal_y)
    time.sleep(4.0)
    compat._wait_return_home(shm_path, serve_sock, home_grid)


def _run_maps_pan_zoom(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    serve_sock: Path,
    shm_path: Path,
    home_grid: list[tuple[int, int, int]],
    probe_dir: Path,
) -> None:
    _launch_app_with_retry(
        xsim_bin=xsim_bin,
        env=env,
        udid=udid,
        bundle_id="com.apple.Maps",
        label="Maps",
    )
    time.sleep(4.0)
    parity._dismiss_maps_modals(
        xsim_bin=xsim_bin,
        env=env,
        udid=udid,
        shm_path=shm_path,
        serve_sock=serve_sock,
        tmp_dir=probe_dir,
    )
    parity.swipe_norm(serve_sock, (0.50, 0.56), (0.50, 0.94), steps=12, duration_s=0.30)
    time.sleep(1.0)
    for _ in range(3):
        parity.swipe_norm(serve_sock, (0.70, 0.45), (0.30, 0.45), steps=14, duration_s=0.30)
        time.sleep(0.8)
    for _ in range(6):
        parity.send_key_combo(serve_sock, (0xE3,), 0x2D)
        time.sleep(0.6)
    compat._wait_return_home(shm_path, serve_sock, home_grid)


def _gpud_log_path(state_dir: Path, dev_dir: Path) -> Path:
    dedicated = dev_dir / "host-logs" / "gpud.log"
    if not dedicated.is_file():
        with contextlib.suppress(OSError, ValueError):
            binding = json.loads((dev_dir / "session" / "fleet-gpud.json").read_text(encoding="utf-8"))
            key = binding.get("registry_key") if isinstance(binding, dict) else None
            if isinstance(key, str) and key and Path(key).name == key and "\0" not in key:
                return state_dir / "fleet" / "gpud" / f"{key}.log"
    return dedicated


def run_stage_b_bench(
    *,
    xsim_bin: Path,
    state_dir: Path,
    runtimes_dir: Path,
    apple_store: Path,
    out_dir: Path,
    engine: str = "podman",
    gpu_backend: str = "hardware",
    reuse_udid: str | None = None,
    warm_boot: bool = True,
    boot_timeout_secs: int = 420,
    report_name: str = "stage-b-baseline.json",
) -> dict[str, Any]:
    """Measure interactive animation FPS and `XSIM_FRAME_TRACE=1` host attribution on warm Home."""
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

    udid, created = _resolve_or_create_persistent_device(
        xsim_bin=xsim_bin,
        base_env=base_env,
        engine=engine,
        out_dir=out_dir,
        reuse_udid=reuse_udid,
    )
    device_data_stamp = state_dir / "devices" / udid / "session" / "device" / "data" / ".xsim-owned"
    needs_warmup = warm_boot and (created or not device_data_stamp.exists())

    warmup_boot_info: dict[str, Any] | None = None
    active_container: str | None = None
    try:
        if needs_warmup:
            print(f"[stage-b] warming newly created device {udid} before traced run...", flush=True)
            cmd_ms, first_ms, settled_ms, metrics, _grid, wall_ok, _cname, _sdir = _boot_and_settle_home(
                xsim_bin=xsim_bin,
                env=base_env,
                engine=engine,
                state_dir=state_dir,
                udid=udid,
                shot_path=out_dir / "home-warmup.png",
                boot_timeout_secs=boot_timeout_secs,
                home_timeout_secs=420.0,
                wallpaper_grace_secs=150.0,
                require_wallpaper=False,
            )
            warmup_boot_info = {
                "boot_cmd_ms": cmd_ms,
                "first_home_ms": first_ms,
                "settled_home_ms": settled_ms,
                "wallpaper_ready": wall_ok,
                "home_metrics": metrics,
            }
            shut_warm = compat._run_xsim(xsim_bin, base_env, ["simctl", "shutdown", udid], timeout=60)
            if shut_warm.returncode != 0:
                raise RuntimeError(f"warmup simctl shutdown failed: {shut_warm.stderr}")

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
                    subprocess.run(
                        ["podman", "unshare", "rm", "-f", str(stale_log)],
                        check=False,
                    )

        traced_env = dict(base_env)
        traced_env["XSIM_FRAME_TRACE"] = "1"
        cmd_ms, first_ms, settled_ms, home_metrics, home_grid, _wall, container_name, sock_dir = _boot_and_settle_home(
            xsim_bin=xsim_bin,
            env=traced_env,
            engine=engine,
            state_dir=state_dir,
            udid=udid,
            shot_path=out_dir / "home-traced.png",
            boot_timeout_secs=boot_timeout_secs,
            home_timeout_secs=360.0,
            wallpaper_grace_secs=150.0,
            require_wallpaper=True,
        )
        active_container = container_name
        print(
            f"[stage-b] traced warm boot settled_home={settled_ms}ms nonblack={home_metrics['nonblack_frac']} "
            f"colorful={home_metrics['colorful_frac']}",
            flush=True,
        )

        serve_sock = sock_dir / "serve.sock"
        shm_path = sock_dir / "frames.shm"
        probe_dir = out_dir / "modal-probes"
        probe_dir.mkdir(parents=True, exist_ok=True)
        home_modals = parity._dismiss_maps_modals(
            xsim_bin=xsim_bin,
            env=traced_env,
            udid=udid,
            shm_path=shm_path,
            serve_sock=serve_sock,
            tmp_dir=probe_dir,
        )
        if any(home_modals.values()):
            print(f"[stage-b] dismissed pre-benchmark Home modal(s): {home_modals}", flush=True)
            time.sleep(1.5)
            compat._run_xsim(
                xsim_bin,
                traced_env,
                ["simctl", "io", udid, "screenshot", str(out_dir / "home-traced.png")],
                timeout=30,
            )
            latest_home = compat.read_shm_frame_metrics(shm_path)
            if latest_home is not None:
                home_metrics, home_grid = latest_home

        sampler = ShmFrameSampler(shm_path, poll_interval_s=0.002)
        sampler.start()
        workload_stats: dict[str, dict[str, Any]] = {}
        try:
            workloads: tuple[tuple[str, Any], ...] = (
                ("home_swipes", lambda: _run_home_swipes(serve_sock)),
                (
                    "settings_scroll",
                    lambda: _run_settings_scroll(
                        xsim_bin=xsim_bin,
                        env=traced_env,
                        udid=udid,
                        serve_sock=serve_sock,
                        shm_path=shm_path,
                        home_grid=home_grid,
                    ),
                ),
                (
                    "app_transitions",
                    lambda: _run_app_transitions(
                        serve_sock=serve_sock,
                        shm_path=shm_path,
                        home_grid=home_grid,
                    ),
                ),
                (
                    "maps_pan_zoom",
                    lambda: _run_maps_pan_zoom(
                        xsim_bin=xsim_bin,
                        env=traced_env,
                        udid=udid,
                        serve_sock=serve_sock,
                        shm_path=shm_path,
                        home_grid=home_grid,
                        probe_dir=probe_dir,
                    ),
                ),
            )
            overall_start = sampler.mark()
            overall_wall_start_us = int(time.time() * 1_000_000)
            workload_wall_bounds: dict[str, tuple[int, int]] = {}
            cpu_profile: dict[str, list[dict[str, Any]]] = {}
            dserver_thread_profile: dict[str, list[dict[str, Any]]] = {}
            dserver_call_stats_delta: dict[str, dict[str, Any]] = {}
            profile_workloads = {"home_swipes", "settings_scroll", "app_transitions", "maps_pan_zoom"}
            live_call_stats_path = state_dir / "devices" / udid / "session" / "logs" / "dserver-call-stats.txt"
            for name, fn in workloads:
                snap_before: dict[tuple[str, int], tuple[str, int]] | None = None
                thr_before: dict[int, tuple[str, int]] | None = None
                calls_before: dict[str, Any] | None = None
                if name in profile_workloads:
                    with contextlib.suppress(Exception):
                        snap_before = {
                            **_snapshot_container_proc(engine, container_name),
                            **_snapshot_host_proc(),
                        }
                        thr_before = _snapshot_dserver_threads(engine, container_name)
                        calls_before = _read_dserver_call_stats_json(live_call_stats_path, engine)
                w_start = sampler.mark()
                w_wall_start_us = int(time.time() * 1_000_000)
                t_w0 = time.monotonic()
                fn()
                t_w_ms = round((time.monotonic() - t_w0) * 1000.0, 2)
                w_wall_end_us = int(time.time() * 1_000_000)
                w_end = sampler.mark()
                workload_wall_bounds[name] = (w_wall_start_us, w_wall_end_us)
                if name in profile_workloads and snap_before is not None:
                    with contextlib.suppress(Exception):
                        snap_after = {
                            **_snapshot_container_proc(engine, container_name),
                            **_snapshot_host_proc(),
                        }
                        cpu_profile[name] = _diff_proc_snapshots(snap_before, snap_after, t_w_ms / 1000.0)
                        if thr_before is not None:
                            thr_after = _snapshot_dserver_threads(engine, container_name)
                            dserver_thread_profile[name] = _diff_thread_snapshots(
                                thr_before, thr_after, t_w_ms / 1000.0
                            )
                        if calls_before is not None:
                            calls_after = _read_dserver_call_stats_json(live_call_stats_path, engine)
                            if calls_after is not None:
                                dserver_call_stats_delta[name] = _diff_dserver_call_stats(calls_before, calls_after)
                stats = compute_active_fps_stats(sampler.slice_timestamps(w_start, w_end))
                stats["wall_ms"] = t_w_ms
                workload_stats[name] = stats
                print(
                    f"[stage-b] workload={name} frames={stats['frame_count']} "
                    f"active_fps={stats['active_fps']} median_dt_ms={stats['median_dt_ms']} "
                    f"p90_dt_ms={stats['p90_dt_ms']}",
                    flush=True,
                )
            overall_wall_end_us = int(time.time() * 1_000_000)
            overall_end = sampler.mark()
            overall_stats = compute_active_fps_stats(sampler.slice_timestamps(overall_start, overall_end))
        finally:
            sampler.stop()
        overall_stats["sampler_last_seq"] = sampler.last_seq

        logs_dir = out_dir / "traced-logs"
        audit_info = parity._copy_and_audit_logs(
            xsim_bin=xsim_bin,
            env=traced_env,
            state_dir=state_dir,
            udid=udid,
            engine=engine,
            container_name=container_name,
            logs_dir=logs_dir,
            audit_path=out_dir / "audit-traced.json",
        )
        # Shutdown removes the fleet binding. Resolve it now and copy the flushed log afterwards.
        dev_dir = state_dir / "devices" / udid
        gpud_post = _gpud_log_path(state_dir, dev_dir)
        shut = compat._run_xsim(xsim_bin, traced_env, ["simctl", "shutdown", udid], timeout=60)
        if shut.returncode != 0:
            raise RuntimeError(f"traced simctl shutdown failed: {shut.stderr}")
        active_container = None

        if gpud_post.is_file():
            compat._copy_session_artifact(gpud_post, logs_dir / "gpud.log", engine)
        call_stats_src = dev_dir / "session" / "logs" / "dserver-call-stats.txt"
        call_stats_dst = logs_dir / "dserver-call-stats.txt"
        compat._copy_session_artifact(call_stats_src, call_stats_dst, engine)

        attribution = parse_frame_trace_logs(logs_dir)
        sfb_timestamps_us = parse_sfb_wall_timestamps_us(logs_dir)
        overall_stats["source_timing"] = compute_source_timing_for_window(
            sfb_timestamps_us, overall_wall_start_us, overall_wall_end_us
        )
        for name, (w_lo, w_hi) in workload_wall_bounds.items():
            src = compute_source_timing_for_window(sfb_timestamps_us, w_lo, w_hi)
            workload_stats[name]["source_timing"] = src
            print(
                f"[stage-b] source_timing={name} frames={src['frame_count']} "
                f"source_fps={src['active_fps']} median_dt_ms={src['median_dt_ms']} "
                f"p90_dt_ms={src['p90_dt_ms']}",
                flush=True,
            )
        dserver_call_stats = parse_dserver_call_stats(call_stats_dst)
        report = {
            "udid": udid,
            "engine": engine,
            "gpu_backend": gpu_backend,
            "warmup_boot": warmup_boot_info,
            "traced_boot": {
                "boot_cmd_ms": cmd_ms,
                "first_home_ms": first_ms,
                "settled_home_ms": settled_ms,
                "home_metrics": home_metrics,
            },
            "overall": overall_stats,
            "workloads": workload_stats,
            "attribution": attribution,
            "cpu_profile": cpu_profile,
            "dserver_thread_profile": dserver_thread_profile,
            "dserver_call_stats": dserver_call_stats,
            "dserver_call_stats_delta": dserver_call_stats_delta,
            "audit": audit_info,
        }
        (out_dir / report_name).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if not audit_info["passed"]:
            raise RuntimeError("Strict compat audit failed during Stage B benchmark")
        return report
    except Exception:
        if active_container is not None:
            with contextlib.suppress(Exception):
                parity._copy_and_audit_logs(
                    xsim_bin=xsim_bin,
                    env=base_env,
                    state_dir=state_dir,
                    udid=udid,
                    engine=engine,
                    container_name=active_container,
                    logs_dir=out_dir / "failure-logs",
                    audit_path=out_dir / "failure-audit.json",
                )
        raise
    finally:
        with contextlib.suppress(Exception):
            compat._run_xsim(xsim_bin, base_env, ["simctl", "shutdown", udid], timeout=30)


def main(argv: list[str] | None = None) -> int:
    """CLI entry point for Stage B interactive animation FPS & attribution benchmark."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--xsim-bin", type=Path, required=True)
    parser.add_argument("--state-dir", type=Path, required=True)
    parser.add_argument("--runtimes-dir", type=Path, required=True)
    parser.add_argument("--apple-store", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--engine", choices=("podman", "docker"), default="podman")
    parser.add_argument("--gpu-backend", choices=("hardware", "lavapipe"), default="hardware")
    parser.add_argument("--reuse-udid", default=None)
    parser.add_argument("--no-warm-boot", action="store_true")
    parser.add_argument("--report-name", default="stage-b-baseline.json")
    args = parser.parse_args(argv)
    report = run_stage_b_bench(
        xsim_bin=args.xsim_bin,
        state_dir=args.state_dir,
        runtimes_dir=args.runtimes_dir,
        apple_store=args.apple_store,
        out_dir=args.out_dir,
        engine=args.engine,
        gpu_backend=args.gpu_backend,
        reuse_udid=args.reuse_udid,
        warm_boot=not args.no_warm_boot,
        report_name=args.report_name,
    )
    print(json.dumps(report["overall"], indent=2))
    print(json.dumps(report["attribution"]["attribution_summary"], indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
