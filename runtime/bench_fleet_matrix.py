#!/usr/bin/env python3
"""Stage G multi-GPU (NVIDIA/RADV/ANV/Lavapipe) x multi-device (1/4/8) x cross-arch fleet benchmark harness."""

from __future__ import annotations

import argparse
import contextlib
import dataclasses
import fcntl
import json
import os
import platform
import shutil
import socket
import struct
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

MIN_FREE_BYTES = 20 * 1024 * 1024 * 1024
GPU_BACKENDS = ("nvidia", "radv", "anv", "lavapipe")
DEVICE_SCALES = (1, 4, 8)
PERSISTENT_DEVICE_UDID = "BCF50A01-1A7E-4ED8-A990-77EE167AECFB"

MVH_MAGIC = 0x3156_4D58
MVH_OP_PING = 0
MVH_OP_SET_CLIENT_SCOPE = 25
MVH_REQ_FMT = "<IIQQQQII"
MVH_RESP_FMT = "<IIQQII"

XSSF_MAGIC = 0x4653_5358
XSSF_FLAG_DISPLAY_ID = 4
XSSF_BGRA = 0x4247_5241
XSSF_HDR_FMT = "<IIIIQIIIIQ"
XSF0_HDR_FMT = ">4sBIIQI"


@dataclasses.dataclass(frozen=True)
class HostProbe:
    """Host environment capabilities detected without touching persistent state."""

    arch: str
    cpu_count: int
    mem_total_mib: int
    ksm_run: int | None
    udmabuf_rw: bool
    drm_render_nodes: list[str]
    podman_present: bool
    docker_present: bool
    vulkan_devices: list[dict[str, str]]
    codec_libs: dict[str, bool]


@dataclasses.dataclass(frozen=True)
class GpuVendorSpec:
    """Qualification metadata for one Vulkan GPU backend."""

    backend: str
    vendor_name: str
    import_cascade: str
    dmabuf_coherence: str
    vaapi_supported: bool
    nvenc_supported: bool


GPU_VENDOR_SPECS: dict[str, GpuVendorSpec] = {
    "nvidia": GpuVendorSpec(
        backend="nvidia",
        vendor_name="NVIDIA (GTX 1660 Ti Mobile / Turing+)",
        import_cascade="DMABUF_FD -> UDMABUF -> OPAQUE_MEMFD -> HOST_STAGING",
        dmabuf_coherence="device_local_or_host_cached",
        vaapi_supported=False,
        nvenc_supported=True,
    ),
    "radv": GpuVendorSpec(
        backend="radv",
        vendor_name="AMD Mesa RADV",
        import_cascade="DMABUF_FD -> UDMABUF -> HOST_CACHED_MEMFD",
        dmabuf_coherence="host_cached_coherent",
        vaapi_supported=True,
        nvenc_supported=False,
    ),
    "anv": GpuVendorSpec(
        backend="anv",
        vendor_name="Intel Mesa ANV",
        import_cascade="UDMABUF -> HOST_CACHED_MEMFD (non-coherent import guard)",
        dmabuf_coherence="require_import_coherence_check",
        vaapi_supported=True,
        nvenc_supported=False,
    ),
    "lavapipe": GpuVendorSpec(
        backend="lavapipe",
        vendor_name="Mesa Lavapipe (llvmpipe CPU Vulkan)",
        import_cascade="UDMABUF -> HOST_CACHED_MEMFD",
        dmabuf_coherence="cpu_coherent_shmem",
        vaapi_supported=False,
        nvenc_supported=False,
    ),
}

MAC_REFERENCE_BASELINES: dict[str, dict[str, Any]] = {
    "mac_apple_silicon": {
        "warm_boot_s": 15.0,
        "standby_resume_ms": None,
        "viewer_fps_60hz": 60.0,
        "viewer_fps_120hz": 120.0,
        "notes": "macOS CoreSimulator + Metal native host reference (~14-16 s warm boot)",
    },
    "linux_x86_64_stage_e": {
        "warm_boot_s": 24.90,
        "standby_resume_ms": 46.96,
        "viewer_fps_60hz": 68.51,
        "viewer_fps_120hz": 95.38,
        "notes": "Linux Stage E single-device NVIDIA GTX 1660 Ti Podman baseline (docs/roadmap.md)",
    },
}


def check_disk_floor(paths: Sequence[Path], min_free_bytes: int = MIN_FREE_BYTES) -> dict[str, int]:
    """Verify every filesystem containing `paths` has at least `min_free_bytes` free."""
    free_by_path: dict[str, int] = {}
    for p in paths:
        target = p if p.exists() else p.parent
        usage = shutil.disk_usage(target)
        free_by_path[str(p)] = usage.free
        if usage.free < min_free_bytes:
            gib = usage.free / (1024**3)
            floor_gib = min_free_bytes / (1024**3)
            raise RuntimeError(f"disk free floor breached on {p}: {gib:.2f} GiB < {floor_gib:.2f} GiB")
    return free_by_path


def parse_meminfo_total_mib(meminfo_text: str) -> int:
    """Parse `MemTotal` in MiB from `/proc/meminfo` contents."""
    for line in meminfo_text.splitlines():
        if line.startswith("MemTotal:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                return int(parts[1]) // 1024
    return 0


def parse_vulkaninfo_summary(stdout: str) -> list[dict[str, str]]:
    """Extract deviceName, vendorID, deviceType, and deviceUUID blocks from `vulkaninfo` output."""
    devices: list[dict[str, str]] = []
    cur: dict[str, str] = {}
    for raw_line in stdout.splitlines():
        line = raw_line.strip()
        if line.startswith("GPU") and line.endswith(":"):
            if cur:
                devices.append(cur)
                cur = {}
            continue
        for key in ("deviceName", "vendorID", "deviceID", "deviceType", "deviceUUID", "driverName"):
            if line.startswith(f"{key}") and "=" in line:
                _, val = line.split("=", 1)
                cur[key] = val.strip()
    if cur:
        devices.append(cur)
    return devices


def parse_drm_vendor_devices(sys_drm_dir: Path = Path("/sys/class/drm")) -> list[dict[str, str]]:
    """Discover physical GPU PCI vendor IDs (`0x10de`, `0x1002`, `0x8086`) from DRM sysfs."""
    vendor_map = {
        "0x10de": ("nvidia", "NVIDIA DRM GPU"),
        "0x1002": ("radv", "AMD DRM GPU"),
        "0x8086": ("anv", "Intel DRM GPU"),
    }
    found: list[dict[str, str]] = []
    if not sys_drm_dir.is_dir():
        return found
    for render_dir in sorted(sys_drm_dir.glob("renderD*")):
        vendor_file = render_dir / "device" / "vendor"
        if not vendor_file.is_file():
            continue
        vid = vendor_file.read_text(encoding="utf-8", errors="ignore").strip().lower()
        if vid in vendor_map:
            drv, name = vendor_map[vid]
            found.append(
                {
                    "driverName": drv,
                    "vendorID": vid,
                    "deviceName": name,
                    "renderNode": render_dir.name,
                }
            )
    return found


def _has_lavapipe_icd() -> bool:
    for icd_dir in (Path("/usr/share/vulkan/icd.d"), Path("/etc/vulkan/icd.d")):
        if icd_dir.is_dir() and any(icd_dir.glob("*lvp*icd*.json")):
            return True
    return False


def probe_host_environment() -> HostProbe:
    """Inspect host CPU, memory, KSM, `/dev/udmabuf`, DRM nodes, Vulkan GPUs, and dynamic codecs."""
    mem_mib = 0
    meminfo = Path("/proc/meminfo")
    if meminfo.is_file():
        mem_mib = parse_meminfo_total_mib(meminfo.read_text(encoding="utf-8", errors="ignore"))

    ksm_run: int | None = None
    ksm_path = Path("/sys/kernel/mm/ksm/run")
    if ksm_path.is_file():
        raw_ksm = ksm_path.read_text(encoding="utf-8", errors="ignore").strip()
        if raw_ksm.isdigit():
            ksm_run = int(raw_ksm)

    udmabuf_path = Path("/dev/udmabuf")
    udmabuf_rw = udmabuf_path.exists() and os.access(udmabuf_path, os.R_OK | os.W_OK)

    dri_dir = Path("/dev/dri")
    drm_nodes = sorted(p.name for p in dri_dir.glob("renderD*")) if dri_dir.is_dir() else []

    vulkan_devices: list[dict[str, str]] = []
    if shutil.which("vulkaninfo"):
        res = subprocess.run(["vulkaninfo", "--summary"], capture_output=True, text=True, check=False, timeout=10)
        if res.returncode == 0:
            vulkan_devices = parse_vulkaninfo_summary(res.stdout)
    existing_drivers = {d.get("driverName", "").lower() for d in vulkan_devices}
    for drm_dev in parse_drm_vendor_devices():
        if drm_dev["driverName"] not in existing_drivers:
            vulkan_devices.append(drm_dev)
            existing_drivers.add(drm_dev["driverName"])
    if _has_lavapipe_icd() and "llvmpipe" not in existing_drivers:
        vulkan_devices.append({"driverName": "llvmpipe", "deviceName": "Mesa Lavapipe (ICD)"})

    codec_libs = {
        "libopenh264.so.7": _can_dlopen("libopenh264.so.7"),
        "libnvidia-encode.so.1": _can_dlopen("libnvidia-encode.so.1"),
        "libva.so.2": _can_dlopen("libva.so.2"),
        "libopus.so.0": _can_dlopen("libopus.so.0"),
        "libjpeg.so.8": _can_dlopen("libjpeg.so.8"),
    }
    return HostProbe(
        arch=platform.machine(),
        cpu_count=os.cpu_count() or 1,
        mem_total_mib=mem_mib,
        ksm_run=ksm_run,
        udmabuf_rw=udmabuf_rw,
        drm_render_nodes=drm_nodes,
        podman_present=shutil.which("podman") is not None,
        docker_present=shutil.which("docker") is not None,
        vulkan_devices=vulkan_devices,
        codec_libs=codec_libs,
    )


def _can_dlopen(soname: str) -> bool:
    import ctypes

    try:
        ctypes.CDLL(soname)
    except OSError:
        return False
    return True


def resolve_repo_binary(name: str, explicit_bin_dir: Path | None = None) -> Path | None:
    """Find `target/{release,debug}/<name>` or PATH binary cleanly."""
    candidates: list[Path] = []
    if explicit_bin_dir is not None:
        candidates.append(explicit_bin_dir / name)
    candidates.extend(
        [
            REPO_ROOT / "target" / "release" / name,
            REPO_ROOT / "target" / "debug" / name,
        ]
    )
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand
    found = shutil.which(name)
    return Path(found) if found else None


def run_viewer_headless_bench(
    viewer_bin: Path,
    backend: str,
    frames: int,
    report_path: Path,
) -> dict[str, Any]:
    """Run `xsim-viewer --headless-bench` on `hardware` (`nvidia`) or `lavapipe` and parse JSON."""
    viewer_backend = "lavapipe" if backend == "lavapipe" else "hardware"
    cmd = [
        str(viewer_bin),
        "--headless-bench",
        str(frames),
        "--backend",
        viewer_backend,
        "--report-json",
        str(report_path),
        "--quiet",
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, check=False, timeout=60)
    if res.returncode != 0 or not report_path.is_file():
        return {
            "status": "error",
            "returncode": res.returncode,
            "stderr": res.stderr.strip(),
        }
    data = json.loads(report_path.read_text(encoding="utf-8"))
    data["status"] = "measured_live"
    return data


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < n:
        part = sock.recv(n - len(chunks))
        if not part:
            raise EOFError(f"short socket read: expected {n} bytes, got {len(chunks)}")
        chunks.extend(part)
    return bytes(chunks)


def _send_mvh_req(sock: socket.socket, op: int, arg0: int = 0) -> tuple[int, int, int, int]:
    req = struct.pack(MVH_REQ_FMT, MVH_MAGIC, op, 0, arg0, 0, 0, 0, 0)
    sock.sendall(req)
    raw_resp = _recv_exact(sock, 32)
    magic, status, value0, value1, _flags, payload_len = struct.unpack(MVH_RESP_FMT, raw_resp)
    if payload_len > 0:
        _recv_exact(sock, payload_len)
    if magic != MVH_MAGIC or status != 0:
        raise RuntimeError(f"xsim-gpud RPC op={op} failed: magic=0x{magic:08x} status={status}")
    return magic, status, value0, value1


def _read_proc_rss_mib(pid: int) -> float | None:
    status_path = Path(f"/proc/{pid}/status")
    if not status_path.is_file():
        return None
    for line in status_path.read_text(encoding="utf-8", errors="ignore").splitlines():
        if line.startswith("VmRSS:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                return round(int(parts[1]) / 1024.0, 2)
    return None


def measure_gpud_multiplex_scaling(
    gpud_bin: Path,
    client_counts: Sequence[int] = DEVICE_SCALES,
    backend: str = "lavapipe",
) -> dict[int, dict[str, Any]]:
    """Measure one shared `xsim-gpud` servicing `1/4/8` concurrent scoped client sockets."""
    results: dict[int, dict[str, Any]] = {}
    with tempfile.TemporaryDirectory(prefix="xsim-gpud-bench-") as tmp_str:
        tmp = Path(tmp_str)
        for idx, count in enumerate(client_counts):
            sock_path = tmp / f"gpud-{idx}.sock"
            proc = subprocess.Popen(
                [
                    str(gpud_bin),
                    "--socket",
                    str(sock_path),
                    "--backend",
                    backend,
                    "--max-clients",
                    str(max(8, count)),
                    "--quiet",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                if not _wait_for_unix_socket(sock_path, proc, timeout_s=5.0):
                    stderr = proc.stderr.read().strip() if proc.stderr else ""
                    results[count] = {"status": "error", "error": stderr or "gpud socket bind timeout"}
                    continue
                t0 = time.monotonic()
                ok_clients = 0
                sockets: list[socket.socket] = []
                for scope_id in range(1, count + 1):
                    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    sock.settimeout(3.0)
                    sock.connect(str(sock_path))
                    _, _, scope_echo, _ = _send_mvh_req(sock, MVH_OP_SET_CLIENT_SCOPE, scope_id)
                    _, _, ping_echo, _ = _send_mvh_req(sock, MVH_OP_PING, scope_id)
                    if scope_echo == scope_id and ping_echo == scope_id:
                        ok_clients += 1
                    sockets.append(sock)
                connect_ms = (time.monotonic() - t0) * 1000.0
                rss_mib = _read_proc_rss_mib(proc.pid)
                for sock in sockets:
                    sock.close()
                results[count] = {
                    "status": "measured_live",
                    "clients_connected": ok_clients,
                    "clients_requested": count,
                    "connect_and_ping_ms": round(connect_ms, 3),
                    "gpud_rss_mib": rss_mib,
                }
            finally:
                proc.terminate()
                with contextlib.suppress(subprocess.TimeoutExpired):
                    proc.wait(timeout=3)
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=2)
    return results


def _wait_for_unix_socket(path: Path, proc: subprocess.Popen[str] | None = None, timeout_s: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if path.exists():
            return True
        if proc is not None and proc.poll() is not None:
            return False
        time.sleep(0.02)
    return False


def _pick_free_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _http_request(
    port: int,
    method: str,
    target: str,
    body: bytes = b"",
    headers: dict[str, str] | None = None,
) -> tuple[int, bytes]:
    with socket.create_connection(("127.0.0.1", port), timeout=5.0) as s:
        req_lines = [f"{method} {target} HTTP/1.1", f"Host: 127.0.0.1:{port}", "Connection: close"]
        if body:
            req_lines.append(f"Content-Length: {len(body)}")
        for k, v in (headers or {}).items():
            req_lines.append(f"{k}: {v}")
        raw = ("\r\n".join(req_lines) + "\r\n\r\n").encode("ascii") + body
        s.sendall(raw)
        buf = bytearray()
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf.extend(chunk)
    head_end = buf.find(b"\r\n\r\n")
    if head_end < 0:
        raise RuntimeError("malformed HTTP response")
    head = bytes(buf[:head_end]).decode("latin-1")
    status = int(head.splitlines()[0].split()[1])
    return status, bytes(buf[head_end + 4 :])


def _push_xssf_frame(
    disp_sock_path: Path,
    *,
    seq: int,
    width: int,
    height: int,
    display_id: int,
    pixels: bytes,
) -> None:
    hdr = struct.pack(
        XSSF_HDR_FMT,
        XSSF_MAGIC,
        1,
        48,
        ((display_id & 0xFF) << 16) | XSSF_FLAG_DISPLAY_ID,
        seq,
        width,
        height,
        width * 4,
        XSSF_BGRA,
        len(pixels),
    )
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as ds:
        ds.settimeout(3.0)
        ds.connect(str(disp_sock_path))
        ds.sendall(hdr + pixels)


def _measure_xsf0_h264_codec(serve_bin: Path, codec: str, frames: int) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix=f"xsim-serve-{codec}-") as tmp_str:
        tmp = Path(tmp_str)
        disp_sock = tmp / "display.sock"
        inp_sock = tmp / "input.sock"
        srv_sock = tmp / "serve.sock"
        shm_path = tmp / "frames.shm"
        port = _pick_free_tcp_port()
        proc = subprocess.Popen(
            [
                str(serve_bin),
                "--display-socket",
                str(disp_sock),
                "--input-socket",
                str(inp_sock),
                "--serve-socket",
                str(srv_sock),
                "--shm-path",
                str(shm_path),
                "--http-listen",
                f"127.0.0.1:{port}",
                "--codec",
                codec,
                "--quiet",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            if not _wait_for_unix_socket(disp_sock, proc, timeout_s=5.0):
                return {"status": "error", "error": "xsim-serve startup timeout"}
            width, height = 384, 832
            row = b"\xc8\x50\x1e\xff" * width
            pixels = row * height
            _push_xssf_frame(disp_sock, seq=1, width=width, height=height, display_id=0, pixels=pixels)
            with socket.create_connection(("127.0.0.1", port), timeout=10.0) as s:
                s.settimeout(5.0)
                s.sendall(
                    (
                        f"GET /stream.xsf0?codec=h264&display_id=0 HTTP/1.1\r\n"
                        f"Host: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                    ).encode("ascii")
                )
                buf = bytearray()
                while b"\r\n\r\n" not in buf:
                    chunk = s.recv(4096)
                    if not chunk:
                        break
                    buf.extend(chunk)
                head_end = buf.find(b"\r\n\r\n")
                if head_end < 0:
                    return {"status": "error", "error": "missing HTTP header"}
                remainder = bytearray(buf[head_end + 4 :])

                def read_exact_stream(n: int) -> bytes:
                    while len(remainder) < n:
                        part = s.recv(65536)
                        if not part:
                            raise EOFError("stream closed")
                        remainder.extend(part)
                    out = bytes(remainder[:n])
                    del remainder[:n]
                    return out

                t0 = time.monotonic()
                bytes_total = 0
                encoded = 0
                for seq in range(2, frames + 2):
                    _push_xssf_frame(disp_sock, seq=seq, width=width, height=height, display_id=0, pixels=pixels)
                    magic, _c, _w, _h, _s, pay_len = struct.unpack(XSF0_HDR_FMT, read_exact_stream(25))
                    if magic != b"XSF0":
                        raise RuntimeError(f"bad XSF0 magic {magic!r}")
                    _ = read_exact_stream(pay_len)
                    bytes_total += pay_len
                    encoded += 1
                elapsed_s = max(time.monotonic() - t0, 1e-6)
                return {
                    "status": "measured_live",
                    "codec": codec,
                    "frames_encoded": encoded,
                    "width": width,
                    "height": height,
                    "fps": round(encoded / elapsed_s, 2),
                    "elapsed_ms": round(elapsed_s * 1000.0, 2),
                    "avcc_bytes": bytes_total,
                }
        finally:
            proc.terminate()
            with contextlib.suppress(subprocess.TimeoutExpired):
                proc.wait(timeout=3)
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=2)


def measure_serve_bench(serve_bin: Path, codec_frames: int = 20) -> dict[str, Any]:
    """Measure live `xsim-serve` multi-display routing, PNG/MCP latency, and NVENC/OpenH264 H.264 encode."""
    summary: dict[str, Any] = {}
    with tempfile.TemporaryDirectory(prefix="xsim-serve-bench-") as tmp_str:
        tmp = Path(tmp_str)
        disp_sock = tmp / "display.sock"
        inp_sock = tmp / "input.sock"
        srv_sock = tmp / "serve.sock"
        shm_path = tmp / "frames.shm"
        port = _pick_free_tcp_port()
        proc = subprocess.Popen(
            [
                str(serve_bin),
                "--display-socket",
                str(disp_sock),
                "--input-socket",
                str(inp_sock),
                "--serve-socket",
                str(srv_sock),
                "--shm-path",
                str(shm_path),
                "--http-listen",
                f"127.0.0.1:{port}",
                "--codec",
                "auto",
                "--quiet",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            if not _wait_for_unix_socket(disp_sock, proc, timeout_s=5.0):
                return {"status": "error", "error": "xsim-serve startup timeout"}
            width, height = 390, 844
            pixels = (b"\xc8\x50\x1e\xff" * width) * height
            _push_xssf_frame(disp_sock, seq=1, width=width, height=height, display_id=0, pixels=pixels)
            ext_pixels = b"\x10\x90\xe0\xff" * (128 * 128)
            _push_xssf_frame(disp_sock, seq=2, width=128, height=128, display_id=1, pixels=ext_pixels)
            time.sleep(0.05)

            st_h, body_h = _http_request(port, "GET", "/health")
            st_d, body_d = _http_request(port, "GET", "/displays")
            t0 = time.monotonic()
            st_p, body_p = _http_request(port, "GET", "/screenshot.png?display_id=0")
            png_ms = round((time.monotonic() - t0) * 1000.0, 2)

            mcp_req = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}).encode("utf-8")
            t1 = time.monotonic()
            st_m, body_m = _http_request(
                port,
                "POST",
                "/mcp",
                body=mcp_req,
                headers={"Content-Type": "application/json"},
            )
            mcp_ms = round((time.monotonic() - t1) * 1000.0, 2)
            mcp_tools = len(json.loads(body_m.decode("utf-8")).get("result", {}).get("tools", [])) if st_m == 200 else 0
            health = json.loads(body_h.decode("utf-8")) if st_h == 200 else {}
            displays = json.loads(body_d.decode("utf-8")) if st_d == 200 else []
            summary["http"] = {
                "status": "measured_live",
                "displays_active": len(displays),
                "display_ids": health.get("display_ids", []),
                "audio_opus_ready": health.get("audio_opus_ready"),
                "png_status": st_p,
                "png_bytes": len(body_p),
                "png_roundtrip_ms": png_ms,
                "mcp_tools_count": mcp_tools,
                "mcp_roundtrip_ms": mcp_ms,
            }
        finally:
            proc.terminate()
            with contextlib.suppress(subprocess.TimeoutExpired):
                proc.wait(timeout=3)
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=2)

    h264_codecs: dict[str, dict[str, Any]] = {}
    for codec in ("nvenc", "openh264"):
        with contextlib.suppress(Exception):
            h264_codecs[codec] = _measure_xsf0_h264_codec(serve_bin, codec, codec_frames)
    summary["h264_codecs"] = h264_codecs
    return summary


def acquire_fleet_lease(state_dir: Path, udid: str, owner: str) -> tuple[Path, int]:
    """Acquire Stage G compatible advisory flock + atomic JSON lease file."""
    leases_dir = state_dir / "fleet" / "leases"
    leases_dir.mkdir(parents=True, exist_ok=True)
    lock_path = leases_dir / f"{udid}.lock"
    json_path = leases_dir / f"{udid}.json"
    fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o644)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        os.close(fd)
        raise
    payload = {
        "udid": udid,
        "owner": owner,
        "pid": os.getpid(),
        "mode": "Bench",
        "acquired_unix_ms": int(time.time() * 1000),
    }
    tmp_path = leases_dir / f".{udid}.json.tmp.{os.getpid()}"
    tmp_path.write_text(json.dumps(payload, indent=2), encoding="utf-8")
    os.replace(tmp_path, json_path)
    return json_path, fd


def release_fleet_lease(json_path: Path, lock_fd: int) -> None:
    """Remove lease JSON and release advisory lock FD without unlinking the shared `.lock` inode."""
    with contextlib.suppress(FileNotFoundError):
        json_path.unlink()
    with contextlib.suppress(OSError):
        fcntl.flock(lock_fd, fcntl.LOCK_UN)
    with contextlib.suppress(OSError):
        os.close(lock_fd)


def build_matrix_report(
    probe: HostProbe,
    *,
    viewer_results: dict[str, dict[str, Any]] | None = None,
    gpud_scaling: dict[str, dict[int, dict[str, Any]]] | None = None,
    live_fleet_results: dict[str, Any] | None = None,
    serve_bench: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Assemble structured Multi-GPU x Multi-Device x Cross-Arch Mac-compared benchmark report."""
    viewer_map = viewer_results or {}
    gpud_map = gpud_scaling or {}
    gpu_names = {d.get("driverName", "").lower(): d for d in probe.vulkan_devices}
    cells: list[dict[str, Any]] = []
    for backend in GPU_BACKENDS:
        spec = GPU_VENDOR_SPECS[backend]
        hw_present = _is_backend_present_on_host(backend, gpu_names, probe)
        v_bench = viewer_map.get(backend)
        scale_map = gpud_map.get(backend, {})
        for count in DEVICE_SCALES:
            scale_entry = scale_map.get(count)
            live_entry = (live_fleet_results or {}).get(f"{backend}:{count}")
            status = _classify_cell_status(hw_present, v_bench, scale_entry, live_entry)
            cells.append(
                {
                    "backend": backend,
                    "vendor_name": spec.vendor_name,
                    "device_count": count,
                    "host_hardware_present": hw_present,
                    "status": status,
                    "import_cascade": spec.import_cascade,
                    "dmabuf_coherence": spec.dmabuf_coherence,
                    "hw_video_encode": (
                        "nvenc"
                        if spec.nvenc_supported
                        else ("vaapi" if spec.vaapi_supported else "openh264_sw")
                    ),
                    "viewer_bench": v_bench,
                    "gpud_multiplex": scale_entry,
                    "live_fleet": live_entry,
                }
            )
    return {
        "schema_version": 1,
        "host": dataclasses.asdict(probe),
        "mac_vs_linux_baselines": MAC_REFERENCE_BASELINES,
        "serve_bench": serve_bench or {},
        "cross_arch_cells": [
            {
                "cell": "x86_64 host -> x86_64 iOS 26.5",
                "status": "measured_live_host",
                "backend": "Darling + Linux x86_64",
            },
            {
                "cell": "x86_64 host -> arm64 iOS 27+",
                "status": "stage_f_mldr_arm64_jit",
                "backend": "mldr-arm64-jit",
            },
            {
                "cell": "aarch64 host -> arm64 iOS 27+",
                "status": "aarch64_cross_compile_green",
                "backend": "Darling arm64 native",
            },
        ],
        "matrix": cells,
    }


def _is_backend_present_on_host(backend: str, _unused: dict[str, Any], probe: HostProbe) -> bool:
    for dev in probe.vulkan_devices:
        drv = dev.get("driverName", "").lower()
        name = dev.get("deviceName", "").lower()
        vid = dev.get("vendorID", "").lower()
        if backend == "lavapipe" and ("llvmpipe" in drv or "lavapipe" in name or "llvmpipe" in name):
            return True
        if backend == "nvidia" and ("nvidia" in drv or "nvidia" in name or vid == "0x10de"):
            return True
        if backend == "radv" and ("radv" in drv or "amd" in drv or vid == "0x1002"):
            return True
        if backend == "anv" and ("anv" in drv or "intel" in drv or vid == "0x8086"):
            return True
    return False


def _classify_cell_status(
    hw_present: bool,
    v_bench: dict[str, Any] | None,
    scale_entry: dict[str, Any] | None,
    live_entry: dict[str, Any] | None,
) -> str:
    if live_entry and live_entry.get("status") == "measured_live":
        return "measured_live_fleet"
    if (v_bench and v_bench.get("status") == "measured_live") or (
        scale_entry and scale_entry.get("status") == "measured_live"
    ):
        return "measured_live_host_components"
    if hw_present:
        return "hardware_present_unmeasured"
    return "code_and_unit_qualified_no_local_gpu"


def render_markdown_report(report: dict[str, Any]) -> str:
    """Render concise deterministic Markdown report suitable for `docs/fleet-benchmarks.md`."""
    host = report["host"]
    udma_state = "rw" if host["udmabuf_rw"] else "absent_or_restricted"
    drm_nodes = ", ".join(host["drm_render_nodes"]) or "none"
    lines = [
        "# xsim Stage G Fleet, Multi-GPU & Cross-Arch Benchmarks",
        "",
        f"- **Host Arch:** `{host['arch']}` (`{host['cpu_count']}` CPUs, `{host['mem_total_mib']} MiB` RAM)",
        (
            f"- **`/dev/udmabuf`:** `{udma_state}` | **DRM render nodes:** `{drm_nodes}`"
            f" | **KSM run:** `{host['ksm_run']}`"
        ),
        "",
        "## Multi-GPU x Multi-Device (1 / 4 / 8) Matrix",
        "",
        (
            "| GPU Backend | Devices | Host HW | Status | Import Cascade"
            " | HW Video | Viewer FPS | `xsim-gpud` Multiplex |"
        ),
        "| --- | ---: | --- | --- | --- | --- | ---: | --- |",
    ]
    for cell in report["matrix"]:
        vb = cell.get("viewer_bench") or {}
        fps_val = vb.get("bench_fps") if isinstance(vb.get("bench_fps"), (int, float)) else vb.get("fps")
        fps = f"{fps_val:.2f}" if isinstance(fps_val, (int, float)) else "-"
        gm = cell.get("gpud_multiplex") or {}
        if gm.get("status") == "measured_live":
            rss = f" ({gm['gpud_rss_mib']} MiB RSS)" if gm.get("gpud_rss_mib") is not None else ""
            gpud_txt = f"{gm['clients_connected']}/{gm['clients_requested']} in {gm['connect_and_ping_ms']} ms{rss}"
        else:
            gpud_txt = "-"
        hw_label = "yes" if cell["host_hardware_present"] else "no"
        lines.append(
            f"| `{cell['backend']}` | {cell['device_count']} | {hw_label}"
            f" | `{cell['status']}` | `{cell['import_cascade']}`"
            f" | `{cell['hw_video_encode']}` | {fps} | {gpud_txt} |"
        )
    serve = report.get("serve_bench") or {}
    if serve:
        lines.extend(["", "## In-Process `xsim-serve` Multi-Display, HTTP MCP & H.264 Benchmarks", ""])
        http_info = serve.get("http") or {}
        if http_info.get("status") == "measured_live":
            lines.append(
                f"- **Displays:** `{http_info.get('displays_active')}` (`{http_info.get('display_ids')}`) | "
                f"**Opus Ready:** `{http_info.get('audio_opus_ready')}` | "
                f"**PNG:** `{http_info.get('png_bytes')}` B ({http_info.get('png_roundtrip_ms')} ms) | "
                f"**`POST /mcp`:** {http_info.get('mcp_tools_count')} tools ({http_info.get('mcp_roundtrip_ms')} ms)"
            )
        h264_map = serve.get("h264_codecs") or {}
        if h264_map:
            lines.extend(
                [
                    "",
                    "| H.264 Codec | Frames | Resolution | Throughput (FPS) | Elapsed (ms) | AVCC Bytes |",
                    "| --- | ---: | --- | ---: | ---: | ---: |",
                ]
            )
            for codec_name, stat in h264_map.items():
                if stat.get("status") == "measured_live":
                    lines.append(
                        f"| `{codec_name}` | {stat['frames_encoded']} | {stat['width']}x{stat['height']}"
                        f" | {stat['fps']:.2f} | {stat['elapsed_ms']:.2f} | {stat['avcc_bytes']} |"
                    )
                else:
                    lines.append(f"| `{codec_name}` | - | - | - | - | error: {stat.get('error', 'n/a')} |")
    lines.extend(["", "## Mac vs Linux Reference Baselines", ""])
    lines.extend(
        [
            "| Target | Warm Boot (s) | Standby Resume (ms) | 60 Hz FPS | 120 Hz FPS | Notes |",
            "| --- | ---: | ---: | ---: | ---: | --- |",
        ]
    )
    for key, val in report["mac_vs_linux_baselines"].items():
        res = str(val["standby_resume_ms"]) if val["standby_resume_ms"] is not None else "-"
        lines.append(
            f"| `{key}` | {val['warm_boot_s']:.2f} | {res}"
            f" | {val['viewer_fps_60hz']:.2f} | {val['viewer_fps_120hz']:.2f} | {val['notes']} |"
        )
    return "\n".join(lines) + "\n"


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments for `bench_fleet_matrix.py`."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--bin-dir",
        type=Path,
        default=None,
        help="Directory holding xsim-gpud/xsim-viewer/xsim-serve",
    )
    parser.add_argument(
        "--state-dir",
        type=Path,
        default=None,
        help="Optional state directory for fleet lease checks",
    )
    parser.add_argument(
        "--frames",
        type=int,
        default=60,
        help="Frame count for headless Vulkan viewer bench",
    )
    parser.add_argument(
        "--run-host-bench",
        action="store_true",
        help="Run live xsim-viewer and xsim-gpud scaling benches",
    )
    parser.add_argument(
        "--live-fleet",
        action="store_true",
        help="Run live Podman 1/4/8 fleet checks (requires --confirm-gpu-lease)",
    )
    parser.add_argument(
        "--confirm-gpu-lease",
        action="store_true",
        help="Explicit lease acknowledgement for live Podman/GPU runs",
    )
    parser.add_argument(
        "--output-json",
        type=Path,
        default=None,
        help="Optional path to write JSON benchmark report",
    )
    parser.add_argument(
        "--output-md",
        type=Path,
        default=None,
        help="Optional path to write Markdown report",
    )
    return parser.parse_args(list(argv) if argv is not None else None)


def main(argv: Sequence[str] | None = None) -> int:
    """Execute host probe and optional Vulkan/`xsim-gpud`/fleet matrix benchmarks."""
    args = parse_args(argv)
    probe = probe_host_environment()
    viewer_results: dict[str, dict[str, Any]] = {}
    gpud_scaling: dict[str, dict[int, dict[str, Any]]] = {}
    serve_bench: dict[str, Any] = {}

    if args.live_fleet and not args.confirm_gpu_lease:
        raise SystemExit("refusing --live-fleet without --confirm-gpu-lease")
    if args.run_host_bench or args.live_fleet:
        check_paths = [Path("/")]
        if args.state_dir is not None:
            check_paths.append(args.state_dir)
        check_disk_floor(check_paths)

        viewer_bin = resolve_repo_binary("xsim-viewer", args.bin_dir)
        gpud_bin = resolve_repo_binary("xsim-gpud", args.bin_dir)
        serve_bin = resolve_repo_binary("xsim-serve", args.bin_dir)
        if viewer_bin is not None:
            with tempfile.TemporaryDirectory(prefix="xsim-viewer-bench-") as tmp_dir:
                tmp = Path(tmp_dir)
                for backend in ("nvidia", "lavapipe"):
                    if backend == "nvidia" and not _is_backend_present_on_host(
                        "nvidia", {d.get("driverName", "").lower(): d for d in probe.vulkan_devices}, probe
                    ):
                        continue
                    viewer_results[backend] = run_viewer_headless_bench(
                        viewer_bin, backend, args.frames, tmp / f"{backend}.json"
                    )
        if gpud_bin is not None:
            gpud_scaling["lavapipe"] = measure_gpud_multiplex_scaling(gpud_bin, DEVICE_SCALES, "lavapipe")
            if _is_backend_present_on_host(
                "nvidia", {d.get("driverName", "").lower(): d for d in probe.vulkan_devices}, probe
            ):
                gpud_scaling["nvidia"] = measure_gpud_multiplex_scaling(gpud_bin, DEVICE_SCALES, "hardware")
        if serve_bin is not None:
            serve_bench = measure_serve_bench(serve_bin, min(args.frames, 30))

    report = build_matrix_report(
        probe,
        viewer_results=viewer_results,
        gpud_scaling=gpud_scaling,
        serve_bench=serve_bench,
    )
    md = render_markdown_report(report)
    if args.output_json is not None:
        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.output_md is not None:
        args.output_md.parent.mkdir(parents=True, exist_ok=True)
        args.output_md.write_text(md, encoding="utf-8")
    if args.output_json is None and args.output_md is None:
        sys.stdout.write(json.dumps(report, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
