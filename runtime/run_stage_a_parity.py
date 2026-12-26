#!/usr/bin/env python3
"""Stage A live parity verifier: default full Home, L2 networking, Maps 3D globe, Safari HTTPS, 17/17 apps."""

from __future__ import annotations

import argparse
import contextlib
import csv
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import time
from collections.abc import Callable
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import run_compat_suite as compat  # noqa: E402

MIN_FREE_BYTES = compat.MIN_FREE_BYTES

PAGE2_BUNDLED_APPS: tuple[tuple[str, str, str], ...] = (
    ("fitness", "Fitness", "com.apple.Fitness"),
    ("watch", "Watch", "com.apple.Bridge"),
    ("contacts", "Contacts", "com.apple.MobileAddressBook"),
    ("files", "Files", "com.apple.DocumentsApp"),
    ("preview", "Preview", "com.apple.Preview"),
    ("shortcuts", "Shortcuts", "com.apple.shortcuts"),
    ("passwords", "Passwords", "com.apple.Passwords"),
)


@dataclass(frozen=True)
class LaunchedAppOutcome:
    """Measured outcome for a `simctl launch` bundled app verification."""

    slug: str
    name: str
    bundle_id: str
    pid: int
    opened: bool
    elapsed_ms: float
    mad_vs_home: float
    nonblack_frac: float
    mean_luma: float
    screenshot_path: str
    note: str = ""


def encode_input_packet(tag: int, a: int = 0, b: int = 0) -> bytes:
    """Encode a 6-byte big-endian `xsim-serve` `/input` packet."""
    return struct.pack(">BBHH", tag, 0, a, b)


def swipe_norm(
    serve_sock: Path,
    start_norm: tuple[float, float],
    end_norm: tuple[float, float],
    *,
    steps: int = 12,
    duration_s: float = 0.25,
) -> None:
    """Send a normalized smooth touch swipe over `xsim-serve` Unix `/input`."""
    steps = max(1, steps)
    sx, sy = start_norm
    ex, ey = end_norm
    packets: list[bytes] = [
        encode_input_packet(1, max(0, min(10000, round(sx * 10000))), max(0, min(10000, round(sy * 10000))))
    ]
    step_delay = duration_s / float(steps)
    for idx in range(1, steps):
        frac = idx / float(steps)
        cx = sx + (ex - sx) * frac
        cy = sy + (ey - sy) * frac
        packets.append(
            encode_input_packet(2, max(0, min(10000, round(cx * 10000))), max(0, min(10000, round(cy * 10000))))
        )
    packets.append(encode_input_packet(3, max(0, min(10000, round(ex * 10000))), max(0, min(10000, round(ey * 10000)))))
    sock: socket.socket | None = None
    rx_buf = bytearray()
    try:
        for idx, pkt in enumerate(packets):
            code = 0
            if sock is None:
                try:
                    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    sock.settimeout(15.0)
                    sock.connect(str(serve_sock))
                except OSError:
                    if sock is not None:
                        sock.close()
                        sock = None
            if sock is not None:
                try:
                    hdr = (
                        f"POST /input HTTP/1.1\r\nHost: localhost\r\nContent-Length: {len(pkt)}\r\n"
                        "Connection: keep-alive\r\n\r\n"
                    ).encode("ascii")
                    sock.sendall(hdr + pkt)
                    while b"\r\n\r\n" not in rx_buf:
                        chunk = sock.recv(4096)
                        if not chunk:
                            raise OSError("unexpected EOF reading keep-alive HTTP header")
                        rx_buf.extend(chunk)
                    hdr_end = rx_buf.find(b"\r\n\r\n")
                    raw_hdr = bytes(rx_buf[:hdr_end]).decode("ascii", "replace")
                    del rx_buf[: hdr_end + 4]
                    lines = raw_hdr.split("\r\n")
                    parts = lines[0].split(" ", 2)
                    code = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
                    content_len = 0
                    close_after = False
                    for line in lines[1:]:
                        if ":" not in line:
                            continue
                        k, v = line.split(":", 1)
                        kl = k.strip().lower()
                        vl = v.strip()
                        if kl == "content-length" and vl.isdigit():
                            content_len = int(vl)
                        elif kl == "connection" and "close" in vl.lower():
                            close_after = True
                    while len(rx_buf) < content_len:
                        chunk = sock.recv(max(4096, content_len - len(rx_buf)))
                        if not chunk:
                            raise OSError("unexpected EOF reading keep-alive HTTP body")
                        rx_buf.extend(chunk)
                    if content_len > 0:
                        del rx_buf[:content_len]
                    if close_after:
                        sock.close()
                        sock = None
                        rx_buf.clear()
                except OSError:
                    if sock is not None:
                        sock.close()
                    sock = None
                    rx_buf.clear()
                    code, _ = compat._send_unix_http(serve_sock, "POST", "/input", pkt)
            else:
                code, _ = compat._send_unix_http(serve_sock, "POST", "/input", pkt)
            if code != 200:
                raise RuntimeError(f"swipe /input failed HTTP {code} at step {idx}")
            if idx + 1 < len(packets):
                time.sleep(step_delay)
    finally:
        if sock is not None:
            sock.close()


def send_key_combo(
    serve_sock: Path,
    hid_modifiers: tuple[int, ...],
    hid_key: int,
    *,
    hold_s: float = 0.05,
) -> None:
    """Press and release a USB HID modifier + key chord over `xsim-serve` Unix `/input`."""
    seq: list[bytes] = [encode_input_packet(5, mod, 1) for mod in hid_modifiers]
    seq.append(encode_input_packet(5, hid_key, 1))
    for pkt in seq:
        code, _ = compat._send_unix_http(serve_sock, "POST", "/input", pkt)
        if code != 200:
            raise RuntimeError(f"key down /input failed HTTP {code}")
    time.sleep(hold_s)
    release: list[bytes] = [encode_input_packet(5, hid_key, 0)]
    release.extend(encode_input_packet(5, mod, 0) for mod in reversed(hid_modifiers))
    for pkt in release:
        code, _ = compat._send_unix_http(serve_sock, "POST", "/input", pkt)
        if code != 200:
            raise RuntimeError(f"key up /input failed HTTP {code}")


def tap_norm(serve_sock: Path, gx: float, gy: float, hold_s: float = 0.06) -> None:
    """Send a normalized touch tap (down, hold, up) over `xsim-serve` Unix `/input`."""
    px = max(0, min(10000, round(gx * 10000)))
    py = max(0, min(10000, round(gy * 10000)))
    code, _ = compat._send_unix_http(serve_sock, "POST", "/input", encode_input_packet(1, px, py))
    if code != 200:
        raise RuntimeError(f"tap down /input failed HTTP {code}")
    time.sleep(hold_s)
    code, _ = compat._send_unix_http(serve_sock, "POST", "/input", encode_input_packet(3, px, py))
    if code != 200:
        raise RuntimeError(f"tap up /input failed HTTP {code}")


def _read_png_dimensions(frame_path: Path) -> tuple[int, int]:
    """Read `(width, height)` from a PNG IHDR header, or `(0, 0)` on failure."""
    try:
        with frame_path.open("rb") as stream:
            header = stream.read(24)
    except OSError:
        return 0, 0
    if len(header) < 24 or header[:8] != b"\x89PNG\r\n\x1a\n" or header[12:16] != b"IHDR":
        return 0, 0
    w, h = struct.unpack(">II", header[16:24])
    return int(w), int(h)


def _run_ocr_tsv(frame_path: Path) -> tuple[int, int, str]:
    """Run `tesseract` TSV OCR once on a PNG screenshot."""
    width, height = _read_png_dimensions(frame_path)
    if width <= 0 or height <= 0:
        return 0, 0, ""
    proc = subprocess.run(
        ["tesseract", str(frame_path), "stdout", "--psm", "6", "tsv"],
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    if proc.returncode != 0:
        return width, height, ""
    return width, height, proc.stdout


def _parse_ocr_tsv_lines(
    tsv_text: str,
    width: int,
    height: int,
    crop_y_frac: tuple[float, float] = (0.0, 1.0),
) -> list[list[dict[str, Any]]]:
    """Group Tesseract TSV words into left-to-right lines within a vertical band."""
    if width <= 0 or height <= 0 or not tsv_text.strip():
        return []
    lines: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    reader = csv.DictReader(tsv_text.splitlines(), delimiter="\t")
    for row in reader:
        raw_word = (row.get("text") or "").strip().lower().replace("\u2019", "'")
        if not raw_word:
            continue
        try:
            x = int(row["left"])
            y = int(row["top"])
            bw = int(row["width"])
            bh = int(row["height"])
        except (KeyError, TypeError, ValueError):
            continue
        if bw <= 0 or bh <= 0:
            continue
        cy = (y + bh / 2.0) / float(height)
        if not (crop_y_frac[0] <= cy <= crop_y_frac[1]):
            continue
        key = (row.get("block_num", ""), row.get("par_num", ""), row.get("line_num", ""))
        lines.setdefault(key, []).append({"word": raw_word, "x0": x, "y0": y, "x1": x + bw, "y1": y + bh})
    return [sorted(items, key=lambda it: int(it["x0"])) for items in lines.values()]


def _detect_location_permission_target(
    frame_path: Path,
    *,
    tsv_data: tuple[int, int, str] | None = None,
) -> tuple[float, float] | None:
    """Detect `Allow While Using App` or `Allow Once` on a location permission sheet."""
    width, height, tsv_text = tsv_data if tsv_data is not None else _run_ocr_tsv(frame_path)
    all_lines = _parse_ocr_tsv_lines(tsv_text, width, height, (0.0, 1.0))
    joined = " ".join(it["word"] for line in all_lines for it in line)
    if "allow" not in joined or ("location" not in joined and "maps" not in joined):
        return None

    band_lines = _parse_ocr_tsv_lines(tsv_text, width, height, (0.35, 0.88))
    best: tuple[int, float, float] | None = None
    for items in band_lines:
        line_text = " ".join(it["word"] for it in items)
        if "don't" in line_text or "dont" in line_text:
            continue
        prio: int | None = None
        if "while" in line_text and ("using" in line_text or "allow" in line_text or "app" in line_text):
            prio = 0
        elif "allow" in line_text and "once" in line_text:
            prio = 1
        elif any(it["word"] in ("while", "using") for it in items):
            prio = 2
        elif any(it["word"] == "once" for it in items):
            prio = 3
        if prio is None:
            continue
        mid_x = (min(int(it["x0"]) for it in items) + max(int(it["x1"]) for it in items)) / (2.0 * width)
        mid_y = (min(int(it["y0"]) for it in items) + max(int(it["y1"]) for it in items)) / (2.0 * height)
        if not (0.20 <= mid_x <= 0.80 and 0.35 <= mid_y <= 0.88):
            continue
        if best is None or prio < best[0]:
            best = (prio, mid_x, mid_y)
    return (best[1], best[2]) if best is not None else None


def _detect_not_now_target(
    frame_path: Path,
    *,
    tsv_data: tuple[int, int, str] | None = None,
) -> tuple[float, float] | None:
    """Detect bottom `Not Now` button on an onboarding sheet (e.g. Maps ETA notifications)."""
    width, height, tsv_text = tsv_data if tsv_data is not None else _run_ocr_tsv(frame_path)
    all_lines = _parse_ocr_tsv_lines(tsv_text, width, height, (0.0, 1.0))
    joined = " ".join(it["word"] for line in all_lines for it in line)
    if "notified" not in joined and "notifications" not in joined and not ("not" in joined and "now" in joined):
        return None

    for crop_y in ((0.75, 0.98), (0.0, 1.0)):
        for items in _parse_ocr_tsv_lines(tsv_text, width, height, crop_y):
            words = [it["word"].strip(".,!?:;\"'") for it in items]
            line_text = " ".join(words)
            if ("not" in words and "now" in words) or "not now" in line_text:
                if "enable" in words or "notifications" in words:
                    continue
                mid_x = (min(int(it["x0"]) for it in items) + max(int(it["x1"]) for it in items)) / (2.0 * width)
                mid_y = (min(int(it["y0"]) for it in items) + max(int(it["y1"]) for it in items)) / (2.0 * height)
                if 0.25 <= mid_x <= 0.75 and 0.80 <= mid_y <= 0.98:
                    return mid_x, mid_y
    return None


def _detect_widget_location_alert_target(
    frame_path: Path,
    *,
    tsv_data: tuple[int, int, str] | None = None,
) -> tuple[float, float] | None:
    """Detect right-side `Allow` button on `Allow widgets from <App> to use your location?`."""
    width, height, tsv_text = tsv_data if tsv_data is not None else _run_ocr_tsv(frame_path)
    all_lines = _parse_ocr_tsv_lines(tsv_text, width, height, (0.0, 1.0))
    joined = " ".join(it["word"] for line in all_lines for it in line)
    if "allow" not in joined or "widgets" not in joined or "location" not in joined:
        return None

    gap_px = 0.08 * width
    for items in _parse_ocr_tsv_lines(tsv_text, width, height, (0.45, 0.72)):
        clusters: list[list[dict[str, Any]]] = []
        for it in items:
            if not clusters or (int(it["x0"]) - int(clusters[-1][-1]["x1"])) > gap_px:
                clusters.append([it])
            else:
                clusters[-1].append(it)
        for cluster in clusters:
            cwords = [it["word"].strip(".,!?:;\"'\u201c\u201d") for it in cluster]
            ctext = " ".join(cwords)
            if any(bad in ctext for bad in ("don't", "dont", "widgets", "location", "from")):
                continue
            if "allow" not in cwords:
                continue
            mid_x = (min(int(it["x0"]) for it in cluster) + max(int(it["x1"]) for it in cluster)) / (2.0 * width)
            mid_y = (min(int(it["y0"]) for it in cluster) + max(int(it["y1"]) for it in cluster)) / (2.0 * height)
            if 0.50 <= mid_x <= 0.88 and 0.50 <= mid_y <= 0.70:
                return mid_x, mid_y
    return None


def _dismiss_modal_if_present(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    shm_path: Path,
    serve_sock: Path,
    probe_path: Path,
    detector: Callable[..., tuple[float, float] | None],
) -> bool:
    """Screenshot, run modal detector, tap target if found, and wait for transition settle."""
    compat._run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(probe_path)], timeout=30)
    target = detector(probe_path)
    if target is None:
        return False
    before = compat.read_shm_frame_metrics(shm_path)
    before_grid = before[1] if before is not None else None
    tap_norm(serve_sock, target[0], target[1])
    deadline = time.monotonic() + 8.0
    while before_grid is not None and time.monotonic() < deadline:
        time.sleep(0.25)
        cur = compat.read_shm_frame_metrics(shm_path)
        if cur is not None and compat.compute_grid_mad(before_grid, cur[1]) > 2.0:
            break
    _wait_frame_settled(shm_path, min_wait_s=1.0, max_wait_s=10.0, quiet_s=1.5)
    return True


def _dismiss_maps_modals(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    shm_path: Path,
    serve_sock: Path,
    tmp_dir: Path,
) -> dict[str, bool]:
    """Dismiss location permission, widget location, and ETA onboarding alerts in Maps."""
    dismissed = {"location_permission": False, "not_now": False, "widget_alert": False}
    detectors: tuple[tuple[str, Callable[..., tuple[float, float] | None]], ...] = (
        ("location_permission", _detect_location_permission_target),
        ("widget_alert", _detect_widget_location_alert_target),
        ("not_now", _detect_not_now_target),
    )
    for pass_idx in range(3):
        progressed = False
        for key, fn in detectors:
            if _dismiss_modal_if_present(
                xsim_bin=xsim_bin,
                env=env,
                udid=udid,
                shm_path=shm_path,
                serve_sock=serve_sock,
                probe_path=tmp_dir / f"maps-probe-{pass_idx}-{key}.png",
                detector=fn,
            ):
                dismissed[key] = True
                progressed = True
        if not progressed:
            break
    return dismissed


def _detect_any_location_or_widget_alert(frame_path: Path) -> tuple[float, float] | None:
    """Detect either a SpringBoard location alert or widget location alert during Home return."""
    tsv_data = _run_ocr_tsv(frame_path)
    return _detect_widget_location_alert_target(frame_path, tsv_data=tsv_data) or _detect_location_permission_target(
        frame_path, tsv_data=tsv_data
    )


def _is_transient_fbs_error(stderr: str) -> bool:
    return "FBSOpenApplicationService" in stderr or "FBSSystemService" in stderr or "timeout" in stderr.lower()


def is_full_wallpaper_metrics(metrics: dict[str, float | int]) -> bool:
    """Return True when frame metrics match settled `MercuryPoster` wallpaper + icons."""
    return (
        float(metrics.get("nonblack_frac", 0.0)) >= 0.88
        and float(metrics.get("colorful_frac", 0.0)) >= 0.35
        and float(metrics.get("mean_luma", 0.0)) >= 35.0
    )


def _wait_deferred_jobs(state_dir: Path, udid: str, engine: str, timeout_s: float = 5.0) -> None:
    """Wait briefly until `boot-phases.json` reports `deferred_rc == 0` before launching secondary apps."""
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        phases = compat._read_boot_phases(state_dir, udid, engine)
        phases_ms = phases.get("phases_ms") if isinstance(phases, dict) else None
        if isinstance(phases_ms, dict) and phases_ms.get("deferred_rc") == 0:
            return
        time.sleep(0.25)


def wait_full_home_settled(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    shm_path: Path,
    serve_sock: Path,
    shot_path: Path,
    t_boot_0: float,
    home_timeout_secs: float = 420.0,
    wallpaper_grace_secs: float = 90.0,
    require_wallpaper: bool = True,
) -> tuple[float, float, dict[str, float | int], list[tuple[int, int, int]], bool]:
    """Wait for Home UI and (if available or required) settled `MercuryPoster` wallpaper."""
    home_deadline = time.monotonic() + home_timeout_secs
    first_home_at: float | None = None
    first_home_ms: float | None = None
    wallpaper_at: float | None = None
    quiet_since: float | None = None
    prev_grid: list[tuple[int, int, int]] | None = None
    last_metrics: dict[str, float | int] = {}
    last_grid: list[tuple[int, int, int]] = []
    last_heartbeat = time.monotonic()

    while True:
        now = time.monotonic()
        if first_home_at is None and now >= home_deadline:
            raise RuntimeError(f"Home UI did not appear within {home_timeout_secs}s (last={last_metrics})")
        if first_home_at is not None and wallpaper_at is None and now >= first_home_at + wallpaper_grace_secs:
            if require_wallpaper:
                raise RuntimeError(
                    f"Full Home wallpaper did not settle within {wallpaper_grace_secs}s after Home UI "
                    f"(last={last_metrics})"
                )
            settled_ms = round((now - t_boot_0) * 1000.0, 2)
            compat._run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(shot_path)], timeout=30)
            latest = compat.read_shm_frame_metrics(shm_path)
            final_metrics, final_grid = latest if latest is not None else (last_metrics, last_grid)
            assert first_home_ms is not None
            return first_home_ms, settled_ms, final_metrics, final_grid, False

        code, body = compat._send_unix_http(serve_sock, "GET", "/health")
        if code == 200:
            health = json.loads(body.decode("utf-8"))
            if int(health.get("frames_received", 0)) >= 4 and health.get("input_connected"):
                sampled = compat.read_shm_frame_metrics(shm_path)
                if sampled is not None:
                    metrics, grid = sampled
                    last_metrics = metrics
                    last_grid = grid
                    now = time.monotonic()
                    if (now - last_heartbeat) >= 30.0:
                        last_heartbeat = now
                        print(
                            f"[stage-a] wait-home t={round(now - t_boot_0, 1)}s seq={metrics.get('seq')} "
                            f"nonblack={metrics.get('nonblack_frac')} colorful={metrics.get('colorful_frac')} "
                            f"luma={metrics.get('mean_luma')}",
                            flush=True,
                        )
                    if first_home_at is None and (
                        (float(metrics["nonblack_frac"]) >= 0.20 and float(metrics["icon_band_color_frac"]) >= 0.05)
                        or (float(metrics["nonblack_frac"]) >= 0.30 and float(metrics["mean_luma"]) >= 20.0)
                    ):
                        first_home_at = now
                        first_home_ms = round((now - t_boot_0) * 1000.0, 2)
                    if is_full_wallpaper_metrics(metrics):
                        if wallpaper_at is None:
                            wallpaper_at = now
                        if prev_grid is not None and compat.compute_grid_mad(prev_grid, grid) <= 1.2:
                            if quiet_since is None:
                                quiet_since = now
                        else:
                            quiet_since = None
                        if (quiet_since is not None and (now - quiet_since) >= 2.5) or (now - wallpaper_at) >= 35.0:
                            settled_ms = round((now - t_boot_0) * 1000.0, 2)
                            compat._run_xsim(
                                xsim_bin,
                                env,
                                ["simctl", "io", udid, "screenshot", str(shot_path)],
                                timeout=30,
                            )
                            latest = compat.read_shm_frame_metrics(shm_path)
                            final_metrics, final_grid = latest if latest is not None else (metrics, grid)
                            resolved_first = (
                                first_home_ms
                                if first_home_ms is not None
                                else round((wallpaper_at - t_boot_0) * 1000.0, 2)
                            )
                            return resolved_first, settled_ms, final_metrics, final_grid, True
                    prev_grid = grid
        time.sleep(0.25)


def _wait_frame_settled(
    shm_path: Path,
    *,
    min_wait_s: float = 3.0,
    max_wait_s: float = 25.0,
    quiet_s: float = 2.5,
    mad_thresh: float = 1.5,
) -> tuple[dict[str, float | int], list[tuple[int, int, int]]] | None:
    start = time.monotonic()
    deadline = start + max_wait_s
    prev_grid: list[tuple[int, int, int]] | None = None
    quiet_since: float | None = None
    last_sample: tuple[dict[str, float | int], list[tuple[int, int, int]]] | None = None
    while time.monotonic() < deadline:
        time.sleep(0.25)
        sampled = compat.read_shm_frame_metrics(shm_path)
        if sampled is None:
            continue
        last_sample = sampled
        metrics, grid = sampled
        now = time.monotonic()
        if prev_grid is not None and compat.compute_grid_mad(prev_grid, grid) <= mad_thresh:
            if quiet_since is None:
                quiet_since = now
        else:
            quiet_since = None
        prev_grid = grid
        if (now - start) >= min_wait_s and quiet_since is not None and (now - quiet_since) >= quiet_s:
            return metrics, grid
    return last_sample


def _run_page1_app(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    backend_dir: Path,
    shm_path: Path,
    serve_sock: Path,
    home_grid: list[tuple[int, int, int]],
    slug: str,
    name: str,
    bundle_id: str,
    gx: float,
    gy: float,
) -> tuple[compat.AppRunOutcome, dict[str, Any] | None, list[tuple[int, int, int]]]:
    t0 = time.monotonic()
    shot_path = backend_dir / f"{slug}.png"
    opened, best_mad, best_metrics = compat._tap_and_wait_app_open(
        backend="nvidia",
        shm_path=shm_path,
        serve_sock=serve_sock,
        home_grid=home_grid,
        gx=gx,
        gy=gy,
    )
    if slug == "maps" and opened:
        settled = _wait_frame_settled(shm_path, min_wait_s=5.0, max_wait_s=25.0, quiet_s=2.5)
        tmp_probe_dir = backend_dir / ".modal-probes"
        tmp_probe_dir.mkdir(parents=True, exist_ok=True)
        _dismiss_maps_modals(
            xsim_bin=xsim_bin,
            env=env,
            udid=udid,
            shm_path=shm_path,
            serve_sock=serve_sock,
            tmp_dir=tmp_probe_dir,
        )
        settled_after = _wait_frame_settled(shm_path, min_wait_s=1.0, max_wait_s=10.0, quiet_s=1.5)
        chosen = settled_after if settled_after is not None else settled
        if chosen is not None:
            best_metrics = chosen[0]
            best_mad = round(compat.compute_grid_mad(home_grid, chosen[1]), 2)
    compat._run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(shot_path)], timeout=30)
    elapsed_ms = round((time.monotonic() - t0) * 1000.0, 2)

    maps_globe: dict[str, Any] | None = None
    if slug == "maps" and opened:
        maps_globe = _verify_maps_globe(
            xsim_bin=xsim_bin,
            env=env,
            udid=udid,
            shm_path=shm_path,
            serve_sock=serve_sock,
            open_metrics=best_metrics,
            out_path=backend_dir / "maps-globe.png",
        )

    if not compat._wait_return_home(shm_path, serve_sock, home_grid):
        tmp_probe_dir = backend_dir / ".modal-probes"
        tmp_probe_dir.mkdir(parents=True, exist_ok=True)
        if _dismiss_modal_if_present(
            xsim_bin=xsim_bin,
            env=env,
            udid=udid,
            shm_path=shm_path,
            serve_sock=serve_sock,
            probe_path=tmp_probe_dir / f"{slug}-late-modal.png",
            detector=_detect_any_location_or_widget_alert,
        ):
            compat._wait_return_home(shm_path, serve_sock, home_grid)
    latest = compat.read_shm_frame_metrics(shm_path)
    updated_home = home_grid
    if (
        latest is not None
        and compat._is_home_frame(home_grid, latest[0], latest[1])
        and is_full_wallpaper_metrics(latest[0])
    ):
        updated_home = latest[1]

    outcome = compat.AppRunOutcome(
        slug=slug,
        name=name,
        bundle_id=bundle_id,
        opened=opened,
        elapsed_ms=elapsed_ms,
        mad_vs_home=best_mad,
        nonblack_frac=float(best_metrics["nonblack_frac"]),
        mean_luma=float(best_metrics["mean_luma"]),
        screenshot_path=str(shot_path),
        note="" if opened else "mad_or_luma_below_threshold",
    )
    return outcome, maps_globe, updated_home


def _verify_maps_globe(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    shm_path: Path,
    serve_sock: Path,
    open_metrics: dict[str, float | int],
    out_path: Path,
) -> dict[str, Any]:
    tmp_probe_dir = out_path.parent / ".modal-probes"
    tmp_probe_dir.mkdir(parents=True, exist_ok=True)
    modals_dismissed = _dismiss_maps_modals(
        xsim_bin=xsim_bin,
        env=env,
        udid=udid,
        shm_path=shm_path,
        serve_sock=serve_sock,
        tmp_dir=tmp_probe_dir,
    )
    swipe_norm(serve_sock, (0.50, 0.56), (0.50, 0.94), steps=12, duration_s=0.30)
    time.sleep(1.5)
    for _ in range(18):
        send_key_combo(serve_sock, (0xE3,), 0x2D)
        time.sleep(0.8)
    settled = _wait_frame_settled(shm_path, min_wait_s=2.0, max_wait_s=18.0, quiet_s=2.0)
    compat._run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(out_path)], timeout=30)
    globe_metrics = settled[0] if settled is not None else open_metrics
    return {
        "modals_dismissed": modals_dismissed,
        "zoom_steps": 18,
        "screenshot_path": str(out_path),
        "metrics": globe_metrics,
    }


def _run_launched_app(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    backend_dir: Path,
    shm_path: Path,
    serve_sock: Path,
    home_grid: list[tuple[int, int, int]],
    slug: str,
    name: str,
    bundle_id: str,
) -> LaunchedAppOutcome:
    t0 = time.monotonic()
    res = compat._run_xsim(xsim_bin, env, ["simctl", "launch", udid, bundle_id], timeout=45)
    if res.returncode != 0 and _is_transient_fbs_error(res.stderr):
        time.sleep(5.0)
        res = compat._run_xsim(xsim_bin, env, ["simctl", "launch", udid, bundle_id], timeout=45)
    pid = 0
    for token in res.stdout.strip().split():
        if token.isdigit():
            pid = int(token)
    if res.returncode != 0 or pid <= 0:
        return LaunchedAppOutcome(
            slug=slug,
            name=name,
            bundle_id=bundle_id,
            pid=pid,
            opened=False,
            elapsed_ms=round((time.monotonic() - t0) * 1000.0, 2),
            mad_vs_home=0.0,
            nonblack_frac=0.0,
            mean_luma=0.0,
            screenshot_path=str(backend_dir / f"{slug}.png"),
            note=f"launch failed rc={res.returncode}: {res.stderr.strip()}",
        )

    deadline = time.monotonic() + 45.0
    best_mad = 0.0
    best_metrics: dict[str, float | int] = {"nonblack_frac": 0.0, "mean_luma": 0.0}
    opened = False
    open_at: float | None = None
    quiet_since: float | None = None
    prev_grid = home_grid
    while time.monotonic() < deadline:
        time.sleep(0.25)
        sampled = compat.read_shm_frame_metrics(shm_path)
        if sampled is None:
            continue
        metrics, grid = sampled
        now = time.monotonic()
        is_open, mad = compat._is_app_open_frame(home_grid, metrics, grid)
        mad_prev = compat.compute_grid_mad(prev_grid, grid)
        prev_grid = grid
        if is_open:
            opened = True
            best_mad = max(best_mad, mad)
            best_metrics = metrics
            if open_at is None:
                open_at = now
            if mad_prev <= 2.0:
                if quiet_since is None:
                    quiet_since = now
            else:
                quiet_since = None
            if (now - open_at) >= 3.0 and (
                (quiet_since is not None and (now - quiet_since) >= 1.5) or (now - open_at) >= 10.0
            ):
                break
    shot_path = backend_dir / f"{slug}.png"
    compat._run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(shot_path)], timeout=30)
    compat._wait_return_home(shm_path, serve_sock, home_grid)
    return LaunchedAppOutcome(
        slug=slug,
        name=name,
        bundle_id=bundle_id,
        pid=pid,
        opened=opened,
        elapsed_ms=round((time.monotonic() - t0) * 1000.0, 2),
        mad_vs_home=best_mad,
        nonblack_frac=float(best_metrics["nonblack_frac"]),
        mean_luma=float(best_metrics["mean_luma"]),
        screenshot_path=str(shot_path),
        note="" if opened else "ui_did_not_transition",
    )


def _verify_safari_openurl(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    shm_path: Path,
    serve_sock: Path,
    home_grid: list[tuple[int, int, int]],
    url: str,
    out_path: Path,
) -> dict[str, Any]:
    t0 = time.monotonic()
    res = compat._run_xsim(xsim_bin, env, ["simctl", "openurl", udid, url], timeout=45)
    if res.returncode != 0 and _is_transient_fbs_error(res.stderr):
        time.sleep(5.0)
        res = compat._run_xsim(xsim_bin, env, ["simctl", "openurl", udid, url], timeout=45)
    if res.returncode != 0:
        raise RuntimeError(f"simctl openurl {url} failed ({res.returncode}): {res.stderr}")
    settled = _wait_frame_settled(shm_path, min_wait_s=6.0, max_wait_s=40.0, quiet_s=3.0)
    compat._run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(out_path)], timeout=30)
    compat._wait_return_home(shm_path, serve_sock, home_grid)
    metrics = settled[0] if settled is not None else {}
    return {
        "url": url,
        "elapsed_ms": round((time.monotonic() - t0) * 1000.0, 2),
        "screenshot_path": str(out_path),
        "metrics": metrics,
    }


def _copy_and_audit_logs(
    *,
    xsim_bin: Path,
    env: dict[str, str],
    state_dir: Path,
    udid: str,
    engine: str,
    container_name: str,
    logs_dir: Path,
    audit_path: Path,
) -> dict[str, Any]:
    compat._collect_logs_for_audit(state_dir, udid, engine, container_name, logs_dir, include_container_logs=True)
    res = compat._run_xsim(xsim_bin, env, ["compat", "audit", "--strict", "--json", str(logs_dir)], timeout=30)
    audit_path.write_text(res.stdout, encoding="utf-8")
    parsed = json.loads(res.stdout) if res.stdout.strip() else {}
    return {"passed": res.returncode == 0, "returncode": res.returncode, "audit": parsed}


def run_stage_a_parity(
    *,
    xsim_bin: Path,
    state_dir: Path,
    runtimes_dir: Path,
    apple_store: Path,
    out_dir: Path,
    engine: str = "podman",
    gpu_backend: str = "hardware",
    safari_url: str = "https://stackflip.dev",
    boot_timeout_secs: int = 360,
) -> dict[str, Any]:
    """Execute full Stage A parity check end-to-end against `xsim` on Podman/Docker."""
    state_dir.mkdir(parents=True, exist_ok=True)
    out_dir.mkdir(parents=True, exist_ok=True)
    if shutil.disk_usage(state_dir).free < MIN_FREE_BYTES:
        raise RuntimeError(f"Refusing live run: less than 20 GiB free on {state_dir}")

    env = dict(os.environ)
    env["XSIM_APPLE_STORE"] = str(apple_store)
    env["XSIM_RUNTIMES_DIR"] = str(runtimes_dir)
    env["XSIM_STATE_DIR"] = str(state_dir)
    env["XSIM_GPU_BACKEND"] = gpu_backend
    env["XSIM_BOOT_TIMEOUT_SECS"] = str(boot_timeout_secs)
    env.pop("XSIM_BOOT_PROFILE", None)

    create_res = compat._run_xsim(
        xsim_bin, env, [f"--engine={engine}", "simctl", "create", "StageA-Parity", "iPhone 17e"]
    )
    if create_res.returncode != 0:
        raise RuntimeError(f"simctl create failed: {create_res.stderr}")
    udid = create_res.stdout.strip()
    shots_dir = out_dir / "screenshots"
    shots_dir.mkdir(parents=True, exist_ok=True)
    active_container_name: str | None = None

    def _run_interactive_suite(
        sock_dir_cur: Path,
        home_grid_cur: list[tuple[int, int, int]],
    ) -> tuple[
        list[compat.AppRunOutcome],
        list[LaunchedAppOutcome],
        dict[str, Any] | None,
        dict[str, Any],
    ]:
        serve_sock_cur = sock_dir_cur / "serve.sock"
        shm_cur = sock_dir_cur / "frames.shm"
        swipe_norm(serve_sock_cur, (0.85, 0.50), (0.15, 0.50), steps=12, duration_s=0.25)
        time.sleep(1.5)
        compat._run_xsim(
            xsim_bin, env, ["simctl", "io", udid, "screenshot", str(shots_dir / "home-page2.png")], timeout=30
        )
        compat._wait_return_home(shm_cur, serve_sock_cur, home_grid_cur)

        p1_list: list[compat.AppRunOutcome] = []
        globe_info: dict[str, Any] | None = None
        for slug, name, bundle_id, (gx, gy) in compat.PAGE1_BUNDLED_APPS:
            outcome, maybe_globe, home_grid_cur = _run_page1_app(
                xsim_bin=xsim_bin,
                env=env,
                udid=udid,
                backend_dir=shots_dir,
                shm_path=shm_cur,
                serve_sock=serve_sock_cur,
                home_grid=home_grid_cur,
                slug=slug,
                name=name,
                bundle_id=bundle_id,
                gx=gx,
                gy=gy,
            )
            p1_list.append(outcome)
            print(
                f"[stage-a] page1 app={slug} opened={outcome.opened} mad={outcome.mad_vs_home} "
                f"luma={outcome.mean_luma} elapsed={outcome.elapsed_ms}ms",
                flush=True,
            )
            if maybe_globe is not None:
                globe_info = maybe_globe
                print(f"[stage-a] maps_globe metrics={maybe_globe['metrics']}", flush=True)

        p2_list: list[LaunchedAppOutcome] = []
        for slug, name, bundle_id in PAGE2_BUNDLED_APPS:
            outcome_p2 = _run_launched_app(
                xsim_bin=xsim_bin,
                env=env,
                udid=udid,
                backend_dir=shots_dir,
                shm_path=shm_cur,
                serve_sock=serve_sock_cur,
                home_grid=home_grid_cur,
                slug=slug,
                name=name,
                bundle_id=bundle_id,
            )
            print(
                f"[stage-a] page2 app={slug} pid={outcome_p2.pid} opened={outcome_p2.opened} "
                f"mad={outcome_p2.mad_vs_home} luma={outcome_p2.mean_luma} elapsed={outcome_p2.elapsed_ms}ms",
                flush=True,
            )
            p2_list.append(outcome_p2)

        safari_info = _verify_safari_openurl(
            xsim_bin=xsim_bin,
            env=env,
            udid=udid,
            shm_path=shm_cur,
            serve_sock=serve_sock_cur,
            home_grid=home_grid_cur,
            url=safari_url,
            out_path=shots_dir / "safari-stackflip.png",
        )
        print(f"[stage-a] safari_live url={safari_url} metrics={safari_info['metrics']}", flush=True)
        return p1_list, p2_list, globe_info, safari_info

    try:
        t_cold_0 = time.monotonic()
        cold_boot = compat._run_xsim(
            xsim_bin, env, [f"--engine={engine}", "simctl", "boot", udid], timeout=boot_timeout_secs + 60
        )
        if cold_boot.returncode != 0:
            raise RuntimeError(f"cold simctl boot failed: {cold_boot.stderr}")
        cold_boot_cmd_ms = round((time.monotonic() - t_cold_0) * 1000.0, 2)
        sess_json = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
        container_name = str(sess_json["container_name"])
        active_container_name = container_name
        sock_dir = Path(sess_json["socket_dir"])
        serve_sock = sock_dir / "serve.sock"
        shm_path = sock_dir / "frames.shm"

        cold_shot = shots_dir / "home-cold.png"
        cold_first_home_ms, cold_settled_home_ms, cold_metrics, cold_grid, cold_wallpaper_ready = (
            wait_full_home_settled(
                xsim_bin=xsim_bin,
                env=env,
                udid=udid,
                shm_path=shm_path,
                serve_sock=serve_sock,
                shot_path=cold_shot,
                t_boot_0=t_cold_0,
                home_timeout_secs=420.0,
                wallpaper_grace_secs=150.0,
                require_wallpaper=False,
            )
        )
        print(
            f"[stage-a] cold_boot_cmd={cold_boot_cmd_ms}ms first_home={cold_first_home_ms}ms "
            f"settled_home={cold_settled_home_ms}ms wallpaper={cold_wallpaper_ready} "
            f"nonblack={cold_metrics['nonblack_frac']} colorful={cold_metrics['colorful_frac']}",
            flush=True,
        )
        cold_phases = compat._read_boot_phases(state_dir, udid, engine)

        page1_outcomes: list[compat.AppRunOutcome] = []
        page2_outcomes: list[LaunchedAppOutcome] = []
        maps_globe: dict[str, Any] | None = None
        safari_live: dict[str, Any] | None = None
        if cold_wallpaper_ready:
            shutil.copy2(cold_shot, shots_dir / "home-settled.png")
            _wait_deferred_jobs(state_dir, udid, engine)
            page1_outcomes, page2_outcomes, maps_globe, safari_live = _run_interactive_suite(sock_dir, cold_grid)

        cold_logs_dir = out_dir / "cold-logs"
        cold_audit = _copy_and_audit_logs(
            xsim_bin=xsim_bin,
            env=env,
            state_dir=state_dir,
            udid=udid,
            engine=engine,
            container_name=container_name,
            logs_dir=cold_logs_dir,
            audit_path=out_dir / "audit-cold.json",
        )
        mdns_lines_cold = (
            (cold_logs_dir / "mdns-bridge.log").read_text(encoding="utf-8", errors="replace").splitlines()
            if (cold_logs_dir / "mdns-bridge.log").is_file()
            else []
        )

        shut1 = compat._run_xsim(xsim_bin, env, ["simctl", "shutdown", udid], timeout=60)
        if shut1.returncode != 0:
            raise RuntimeError(f"cold simctl shutdown failed: {shut1.stderr}")
        active_container_name = None

        t_warm_0 = time.monotonic()
        warm_boot = compat._run_xsim(
            xsim_bin, env, [f"--engine={engine}", "simctl", "boot", udid], timeout=boot_timeout_secs + 60
        )
        if warm_boot.returncode != 0:
            raise RuntimeError(f"warm simctl boot failed: {warm_boot.stderr}")
        warm_boot_cmd_ms = round((time.monotonic() - t_warm_0) * 1000.0, 2)
        sess_json2 = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
        warm_container = str(sess_json2["container_name"])
        active_container_name = warm_container
        sock_dir2 = Path(sess_json2["socket_dir"])
        warm_shot = shots_dir / "home-warm-settled.png"
        warm_first_home_ms, warm_settled_home_ms, warm_home_metrics, warm_home_grid, _ = wait_full_home_settled(
            xsim_bin=xsim_bin,
            env=env,
            udid=udid,
            shm_path=sock_dir2 / "frames.shm",
            serve_sock=sock_dir2 / "serve.sock",
            shot_path=warm_shot,
            t_boot_0=t_warm_0,
            home_timeout_secs=240.0,
            wallpaper_grace_secs=120.0,
            require_wallpaper=True,
        )
        shutil.copy2(warm_shot, shots_dir / "home-settled.png")
        print(
            f"[stage-a] warm_boot_cmd={warm_boot_cmd_ms}ms first_home={warm_first_home_ms}ms "
            f"settled_home={warm_settled_home_ms}ms nonblack={warm_home_metrics['nonblack_frac']} "
            f"colorful={warm_home_metrics['colorful_frac']}",
            flush=True,
        )
        if not cold_wallpaper_ready:
            _wait_deferred_jobs(state_dir, udid, engine)
            page1_outcomes, page2_outcomes, maps_globe, safari_live = _run_interactive_suite(sock_dir2, warm_home_grid)

        warm_logs_dir = out_dir / "warm-logs"
        warm_audit = _copy_and_audit_logs(
            xsim_bin=xsim_bin,
            env=env,
            state_dir=state_dir,
            udid=udid,
            engine=engine,
            container_name=warm_container,
            logs_dir=warm_logs_dir,
            audit_path=out_dir / "audit-warm.json",
        )
        mdns_lines_warm = (
            (warm_logs_dir / "mdns-bridge.log").read_text(encoding="utf-8", errors="replace").splitlines()
            if (warm_logs_dir / "mdns-bridge.log").is_file()
            else []
        )
        mdns_gai0_lines = [ln for ln in (*mdns_lines_cold, *mdns_lines_warm) if "gai=0" in ln]
        shut2 = compat._run_xsim(xsim_bin, env, ["simctl", "shutdown", udid], timeout=60)
        if shut2.returncode != 0:
            raise RuntimeError(f"warm simctl shutdown failed: {shut2.stderr}")
        active_container_name = None

        p1_pass = sum(1 for o in page1_outcomes if o.opened)
        p2_pass = sum(1 for o in page2_outcomes if o.opened)
        report = {
            "udid": udid,
            "engine": engine,
            "gpu_backend": gpu_backend,
            "cold_boot": {
                "boot_cmd_ms": cold_boot_cmd_ms,
                "first_home_ms": cold_first_home_ms,
                "settled_home_ms": cold_settled_home_ms,
                "wallpaper_ready": cold_wallpaper_ready,
                "home_metrics": cold_metrics,
                "boot_phases": cold_phases,
            },
            "warm_boot": {
                "boot_cmd_ms": warm_boot_cmd_ms,
                "first_home_ms": warm_first_home_ms,
                "settled_home_ms": warm_settled_home_ms,
                "home_metrics": warm_home_metrics,
            },
            "interactive_boot": "cold" if cold_wallpaper_ready else "warm",
            "page1_passed": p1_pass,
            "page1_total": len(page1_outcomes),
            "page2_passed": p2_pass,
            "page2_total": len(page2_outcomes),
            "total_passed": p1_pass + p2_pass,
            "total_apps": len(page1_outcomes) + len(page2_outcomes),
            "page1_apps": [asdict(o) for o in page1_outcomes],
            "page2_apps": [asdict(o) for o in page2_outcomes],
            "maps_globe": maps_globe,
            "safari_live": safari_live,
            "mdns_gai0_count": len(mdns_gai0_lines),
            "mdns_gai0_sample": mdns_gai0_lines[:20],
            "cold_audit": cold_audit,
            "warm_audit": warm_audit,
        }
        (out_dir / "stage-a-report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if p1_pass + p2_pass != len(page1_outcomes) + len(page2_outcomes):
            raise RuntimeError(f"Only {p1_pass + p2_pass}/17 bundled apps passed")
        if not cold_audit["passed"] or not warm_audit["passed"]:
            raise RuntimeError("Strict compat audit failed on cold or warm logs")
        return report
    except Exception:
        with contextlib.suppress(Exception):
            compat._run_xsim(
                xsim_bin, env, ["simctl", "io", udid, "screenshot", str(out_dir / "failure-screen.png")], timeout=20
            )
        if active_container_name is not None:
            with contextlib.suppress(Exception):
                _copy_and_audit_logs(
                    xsim_bin=xsim_bin,
                    env=env,
                    state_dir=state_dir,
                    udid=udid,
                    engine=engine,
                    container_name=active_container_name,
                    logs_dir=out_dir / "failure-logs",
                    audit_path=out_dir / "failure-audit.json",
                )
            with contextlib.suppress(Exception):
                compat._capture_freeze_diag(engine, active_container_name, out_dir / "failure-freeze-diag.txt")
        raise
    finally:
        with contextlib.suppress(Exception):
            compat._run_xsim(xsim_bin, env, ["simctl", "shutdown", udid], timeout=30)
        with contextlib.suppress(Exception):
            compat._run_xsim(xsim_bin, env, ["simctl", "delete", udid], timeout=60)


def main(argv: list[str] | None = None) -> int:
    """CLI entry point for running Stage A parity verification."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--xsim-bin", type=Path, required=True)
    parser.add_argument("--state-dir", type=Path, required=True)
    parser.add_argument("--runtimes-dir", type=Path, required=True)
    parser.add_argument("--apple-store", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--engine", choices=("podman", "docker"), default="podman")
    parser.add_argument("--gpu-backend", choices=("hardware", "lavapipe"), default="hardware")
    parser.add_argument("--safari-url", default="https://stackflip.dev")
    args = parser.parse_args(argv)
    report = run_stage_a_parity(
        xsim_bin=args.xsim_bin,
        state_dir=args.state_dir,
        runtimes_dir=args.runtimes_dir,
        apple_store=args.apple_store,
        out_dir=args.out_dir,
        engine=args.engine,
        gpu_backend=args.gpu_backend,
        safari_url=args.safari_url,
    )
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
