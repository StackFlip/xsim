#!/usr/bin/env python3
"""xsim ADR-0004 Part 3 + Part 4 compatibility harness (NVIDIA Vulkan & Mesa Lavapipe)."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import plistlib
import shutil
import socket
import struct
import subprocess
import sys
import time
import zlib
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime.adhoc_codesign import sign_macho_adhoc  # noqa: E402
from runtime.frame_receiver import (  # noqa: E402
    XSIM_FRAME_BGRA,
    XSIM_FRAME_RGBA,
    XSIM_FRAME_SHM_HEADER_FMT,
    XSIM_FRAME_SHM_HEADER_SIZE,
    XSIM_FRAME_SHM_MAGIC,
    XSIM_FRAME_SHM_VERSION,
)

MIN_FREE_BYTES = 20 * 1024 * 1024 * 1024
CONTRACT_BEGIN = "<<<XSIM_CONTRACT_JSON_BEGIN>>>"
CONTRACT_END = "<<<XSIM_CONTRACT_JSON_END>>>"

PAGE1_BUNDLED_APPS: tuple[tuple[str, str, str, tuple[float, float]], ...] = (
    ("calendar", "Calendar", "com.apple.mobilecal", (0.152, 0.349)),
    ("photos", "Photos", "com.apple.mobileslideshow", (0.384, 0.349)),
    ("reminders", "Reminders", "com.apple.reminders", (0.616, 0.349)),
    ("news", "News", "com.apple.news", (0.848, 0.349)),
    ("maps", "Maps", "com.apple.Maps", (0.152, 0.465)),
    ("health", "Health", "com.apple.Health", (0.384, 0.465)),
    ("wallet", "Wallet", "com.apple.Passbook", (0.616, 0.465)),
    ("settings", "Settings", "com.apple.Preferences", (0.848, 0.465)),
    ("safari", "Safari", "com.apple.mobilesafari", (0.384, 0.915)),
    ("messages", "Messages", "com.apple.MobileSMS", (0.616, 0.915)),
)


@dataclass(frozen=True)
class AppRunOutcome:
    """Measured outcome for one bundled app tap & Home-return cycle."""

    slug: str
    name: str
    bundle_id: str
    opened: bool
    elapsed_ms: float
    mad_vs_home: float
    nonblack_frac: float
    mean_luma: float
    screenshot_path: str
    note: str = ""


def _find_tool(names: tuple[str, ...], extra_paths: tuple[str, ...]) -> str:
    for name in names:
        hit = shutil.which(name)
        if hit:
            return hit
    for cand in extra_paths:
        if Path(cand).is_file():
            return cand
    raise FileNotFoundError(f"Required toolchain binary not found: {names}")


def default_sdk_root() -> Path:
    """Locate local Apple iPhoneSimulator.sdk under the SwiftPM Darwin SDK bundle."""
    return Path.home().joinpath(
        ".swiftpm",
        "swift-sdks",
        "darwin.artifactbundle",
        "Developer",
        "Platforms",
        "iPhoneSimulator.platform",
        "Developer",
        "SDKs",
        "iPhoneSimulator.sdk",
    )


def compile_xnu_contract_probe(sdk_root: Path, output_path: Path, runtime_version: str = "26.5") -> Path:
    """Compile `runtime/xnu_contract_probe.m` as an x86_64 iOS Simulator Mach-O binary."""
    if not sdk_root.is_dir():
        raise FileNotFoundError(f"Missing iPhoneSimulator.sdk at {sdk_root}")
    clang = _find_tool(("clang-21", "clang"), ("/usr/lib/llvm-21/bin/clang-21", "/usr/lib/llvm-21/bin/clang"))
    lld = _find_tool(("ld64.lld-21", "ld64.lld"), ("/usr/lib/llvm-21/bin/ld64.lld",))
    src = REPO_ROOT / "runtime" / "xnu_contract_probe.m"
    if not src.is_file():
        raise FileNotFoundError(f"Missing contract probe source: {src}")

    output_path.parent.mkdir(parents=True, exist_ok=True)
    obj = output_path.with_suffix(".o")
    subprocess.run(
        [
            clang,
            "--target=x86_64-apple-ios17.0-simulator",
            "-isysroot",
            str(sdk_root),
            "-fobjc-arc",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wno-deprecated-declarations",
            "-c",
            str(src),
            "-o",
            str(obj),
        ],
        check=True,
    )
    subprocess.run(
        [
            lld,
            "-arch",
            "x86_64",
            "-platform_version",
            "ios-simulator",
            "17.0",
            runtime_version,
            "-syslibroot",
            str(sdk_root),
            "-framework",
            "Foundation",
            "-framework",
            "IOSurface",
            "-framework",
            "Metal",
            "-lobjc",
            "-lSystem",
            "-o",
            str(output_path),
            str(obj),
        ],
        check=True,
    )
    obj.unlink(missing_ok=True)
    os.chmod(output_path, 0o755)
    return output_path


def build_smoke_test_app(sdk_root: Path, app_dir: Path, runtime_version: str = "26.5") -> Path:
    """Compile and ad-hoc sign a minimal x86_64 UIKit `.app` bundle for `simctl` lifecycle checks."""
    clang = _find_tool(("clang-21", "clang"), ("/usr/lib/llvm-21/bin/clang-21", "/usr/lib/llvm-21/bin/clang"))
    lld = _find_tool(("ld64.lld-21", "ld64.lld"), ("/usr/lib/llvm-21/bin/ld64.lld",))
    app_dir.mkdir(parents=True, exist_ok=True)
    src = app_dir.parent / "mini_main.m"
    obj = app_dir.parent / "mini_main.o"
    exe = app_dir / "CompatSmokeApp"
    src.write_text(
        "#import <UIKit/UIKit.h>\n"
        "@interface XsimSmokeDelegate : UIResponder <UIApplicationDelegate>\n"
        "@property (nonatomic, strong) UIWindow *window;\n"
        "@end\n"
        "@implementation XsimSmokeDelegate\n"
        "- (BOOL)application:(UIApplication *)app didFinishLaunchingWithOptions:(NSDictionary *)opts {\n"
        "    (void)app; (void)opts;\n"
        '    NSLog(@"XSIM_SMOKE_APP_OK");\n'
        "    self.window = [[UIWindow alloc] initWithFrame:[UIScreen mainScreen].bounds];\n"
        "    UIViewController *vc = [UIViewController new];\n"
        "    vc.view.backgroundColor = [UIColor systemTealColor];\n"
        "    self.window.rootViewController = vc;\n"
        "    [self.window makeKeyAndVisible];\n"
        "    return YES;\n"
        "}\n"
        "@end\n"
        "int main(int argc, char *argv[]) {\n"
        "    @autoreleasepool {\n"
        "        return UIApplicationMain(argc, argv, nil, NSStringFromClass([XsimSmokeDelegate class]));\n"
        "    }\n"
        "}\n",
        encoding="utf-8",
    )
    subprocess.run(
        [
            clang,
            "--target=x86_64-apple-ios17.0-simulator",
            "-isysroot",
            str(sdk_root),
            "-fobjc-arc",
            "-O2",
            "-c",
            str(src),
            "-o",
            str(obj),
        ],
        check=True,
    )
    subprocess.run(
        [
            lld,
            "-arch",
            "x86_64",
            "-platform_version",
            "ios-simulator",
            "17.0",
            runtime_version,
            "-syslibroot",
            str(sdk_root),
            "-framework",
            "UIKit",
            "-framework",
            "Foundation",
            "-lobjc",
            "-lSystem",
            "-o",
            str(exe),
            str(obj),
        ],
        check=True,
    )
    src.unlink(missing_ok=True)
    obj.unlink(missing_ok=True)
    sign_macho_adhoc(exe, identifier="dev.stackflip.CompatSmokeApp")
    os.chmod(exe, 0o755)
    info = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": "CompatSmokeApp",
        "CFBundleExecutable": "CompatSmokeApp",
        "CFBundleIdentifier": "dev.stackflip.CompatSmokeApp",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "CompatSmokeApp",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": "1.0",
        "CFBundleSupportedPlatforms": ["iPhoneSimulator"],
        "CFBundleVersion": "1.0",
        "LSRequiresIPhoneOS": True,
        "MinimumOSVersion": "17.0",
        "UILaunchScreen": {},
    }
    (app_dir / "Info.plist").write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_XML))
    return app_dir


def parse_contract_probe_output(stdout: str) -> dict[str, Any]:
    """Extract and validate JSON payload bounded by `CONTRACT_BEGIN`..`CONTRACT_END`."""
    start = stdout.find(CONTRACT_BEGIN)
    if start < 0:
        raise ValueError("missing CONTRACT_BEGIN marker in probe stdout")
    after_start = start + len(CONTRACT_BEGIN)
    end = stdout.find(CONTRACT_END, after_start)
    if end < 0:
        raise ValueError("missing CONTRACT_END marker in probe stdout")
    raw_json = stdout[after_start:end].strip()
    data = json.loads(raw_json)
    if not isinstance(data, dict) or "cases" not in data or "total_tests" not in data:
        raise ValueError("invalid ContractSuiteReport payload")
    return data


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa = abs(p - a)
    pb = abs(p - b)
    pc = abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def _unfilter_scanlines(raw: bytes, width: int, height: int, bpp: int) -> bytearray:
    stride = width * bpp
    expected_len = height * (1 + stride)
    if len(raw) < expected_len:
        raise ValueError(f"truncated PNG IDAT stream ({len(raw)} < {expected_len})")
    out = bytearray(height * stride)
    pos = 0
    zero_row = bytes(stride)
    for y in range(height):
        filt = raw[pos]
        pos += 1
        row_out = y * stride
        prev_out = (y - 1) * stride
        # NoFilter stores the row verbatim. Zero residuals for Up or Paeth
        # reproduce the previous row (for Paeth, left equals upper left).
        if filt == 0:
            out[row_out : row_out + stride] = raw[pos : pos + stride]
            pos += stride
            continue
        if filt in (2, 4) and raw.startswith(zero_row, pos):
            if y:
                out[row_out : row_out + stride] = out[prev_out:row_out]
            pos += stride
            continue
        for x in range(stride):
            val = raw[pos + x]
            left = out[row_out + x - bpp] if x >= bpp else 0
            up = out[prev_out + x] if y > 0 else 0
            up_left = out[prev_out + x - bpp] if (y > 0 and x >= bpp) else 0
            if filt == 1:
                recon = (val + left) & 0xFF
            elif filt == 2:
                recon = (val + up) & 0xFF
            elif filt == 3:
                recon = (val + ((left + up) >> 1)) & 0xFF
            elif filt == 4:
                recon = (val + _paeth(left, up, up_left)) & 0xFF
            else:
                raise ValueError(f"unsupported PNG scanline filter {filt}")
            out[row_out + x] = recon
        pos += stride
    return out


def analyze_png_metrics(
    png_path: Path, sample_step: int = 12
) -> tuple[dict[str, float | int], list[tuple[int, int, int]]]:
    """Decode an 8-bit RGB/RGBA PNG using pure stdlib `zlib` and compute luma, nonblack, and grid samples."""
    data = png_path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"not a PNG file: {png_path}")
    pos = 8
    width = 0
    height = 0
    bit_depth = 0
    color_type = 0
    idat_parts: list[bytes] = []
    while pos + 8 <= len(data):
        length, ctype = struct.unpack_from(">I4s", data, pos)
        pos += 8
        chunk = data[pos : pos + length]
        pos += length + 4
        if ctype == b"IHDR":
            width, height, bit_depth, color_type, _comp, _filt, inter = struct.unpack(">IIBBBBB", chunk)
            if bit_depth != 8 or color_type not in (2, 6) or inter != 0:
                raise ValueError(f"unsupported PNG format depth={bit_depth} type={color_type} inter={inter}")
        elif ctype == b"IDAT":
            idat_parts.append(chunk)
        elif ctype == b"IEND":
            break
    if width <= 0 or height <= 0 or not idat_parts:
        raise ValueError(f"missing PNG IHDR/IDAT in {png_path}")

    bpp = 3 if color_type == 2 else 4
    decompressed = zlib.decompress(b"".join(idat_parts))
    stride = width * bpp
    # For an entirely unfiltered screenshot sample the IDAT buffer directly.
    row_bytes = stride + 1
    if len(decompressed) == height * row_bytes and not any(decompressed[::row_bytes]):
        pixels = memoryview(decompressed)[1:]
        stride = row_bytes
    else:
        pixels = memoryview(_unfilter_scanlines(decompressed, width, height, bpp))

    nonblack = 0
    luma_sum = 0.0
    grid: list[tuple[int, int, int]] = []
    for y in range(0, height, sample_step):
        row = y * stride
        for x in range(0, width, sample_step):
            idx = row + x * bpp
            r, g, b = pixels[idx], pixels[idx + 1], pixels[idx + 2]
            if max(r, g, b) >= 20:
                nonblack += 1
            luma_sum += 0.299 * r + 0.587 * g + 0.114 * b
            grid.append((r, g, b))
    total = max(1, len(grid))
    return (
        {
            "width": width,
            "height": height,
            "nonblack_frac": round(nonblack / total, 4),
            "mean_luma": round(luma_sum / total, 2),
        },
        grid,
    )


def compute_grid_mad(grid_a: list[tuple[int, int, int]], grid_b: list[tuple[int, int, int]]) -> float:
    """Compute mean absolute RGB channel difference across two decoded sample grids."""
    count = min(len(grid_a), len(grid_b))
    if count == 0:
        return 0.0
    diff_sum = 0
    for i in range(count):
        ra, ga, ba = grid_a[i]
        rb, gb, bb = grid_b[i]
        diff_sum += abs(ra - rb) + abs(ga - gb) + abs(ba - bb)
    return round(diff_sum / (count * 3.0), 2)


def compute_grid_lower_mad(
    grid_a: list[tuple[int, int, int]],
    grid_b: list[tuple[int, int, int]],
    start_frac: float = 0.30,
) -> float:
    """Compute grid MAD over the lower region so top widget redraws do not mimic app launch."""
    count = min(len(grid_a), len(grid_b))
    if count == 0:
        return 0.0
    start = max(0, min(count - 1, int(count * start_frac)))
    return compute_grid_mad(grid_a[start:count], grid_b[start:count])


def _is_home_frame(
    home_grid: list[tuple[int, int, int]],
    metrics: dict[str, float | int],
    grid: list[tuple[int, int, int]],
) -> bool:
    if compute_grid_mad(home_grid, grid) <= 24.0:
        return True
    return (
        compute_grid_lower_mad(home_grid, grid) <= 16.0
        and float(metrics.get("icon_band_color_frac", 0.0)) >= 0.05
        and float(metrics.get("mean_luma", 0.0)) <= 90.0
    )


def _is_app_open_frame(
    home_grid: list[tuple[int, int, int]],
    metrics: dict[str, float | int],
    grid: list[tuple[int, int, int]],
) -> tuple[bool, float]:
    mad = compute_grid_mad(home_grid, grid)
    lower_mad = compute_grid_lower_mad(home_grid, grid)
    nonblack = float(metrics.get("nonblack_frac", 0.0))
    luma = float(metrics.get("mean_luma", 0.0))
    opened = (
        not _is_home_frame(home_grid, metrics, grid)
        and mad >= 20.0
        and lower_mad >= 20.0
        and nonblack >= 0.05
        and luma >= 8.0
    )
    return opened, mad


def _sample_pixel_rows(
    rows: list[bytes],
    width: int,
    height: int,
    pixel_format: int,
    sample_step: int = 16,
) -> tuple[dict[str, float | int], list[tuple[int, int, int]]]:
    bgra = pixel_format == XSIM_FRAME_BGRA
    bpp = 4
    nonblack = 0
    colorful = 0
    band_total = 0
    band_color = 0
    luma_sum = 0.0
    grid: list[tuple[int, int, int]] = []
    band_y0 = int(height * 0.30)
    band_y1 = int(height * 0.52)

    for row_index, mv in enumerate(rows):
        y = row_index * sample_step
        in_band = band_y0 <= y <= band_y1
        for x in range(0, width, sample_step):
            idx = x * bpp
            if bgra:
                b, g, r = mv[idx], mv[idx + 1], mv[idx + 2]
            else:
                r, g, b = mv[idx], mv[idx + 1], mv[idx + 2]
            hi = max(r, g, b)
            lo = min(r, g, b)
            if hi >= 20:
                nonblack += 1
            is_colorful = (hi - lo) > 18
            if is_colorful:
                colorful += 1
            if in_band:
                band_total += 1
                if is_colorful:
                    band_color += 1
            luma_sum += 0.299 * r + 0.587 * g + 0.114 * b
            grid.append((r, g, b))
    total = max(1, len(grid))
    metrics: dict[str, float | int] = {
        "width": width,
        "height": height,
        "nonblack_frac": round(nonblack / total, 4),
        "mean_luma": round(luma_sum / total, 2),
        "colorful_frac": round(colorful / total, 4),
        "icon_band_color_frac": round(band_color / max(1, band_total), 4),
    }
    return metrics, grid


def read_shm_frame_metrics(
    shm_path: Path, sample_step: int = 16
) -> tuple[dict[str, float | int], list[tuple[int, int, int]]] | None:
    """Read the latest `XSFR` `frames.shm` slot and compute luma, chroma, and sampled RGB grid."""
    if not shm_path.is_file():
        return None
    for _attempt in range(2):
        try:
            with shm_path.open("rb") as fh:
                ring_hdr = fh.read(XSIM_FRAME_SHM_HEADER_SIZE)
                if len(ring_hdr) != XSIM_FRAME_SHM_HEADER_SIZE:
                    return None
                (
                    magic,
                    ver,
                    hdr_sz,
                    slot_count,
                    slot_cap,
                    seq,
                    slot,
                    width,
                    height,
                    stride,
                    fmt,
                    size,
                    _reserved,
                ) = struct.unpack(XSIM_FRAME_SHM_HEADER_FMT, ring_hdr)
                if (
                    magic != XSIM_FRAME_SHM_MAGIC
                    or ver != XSIM_FRAME_SHM_VERSION
                    or hdr_sz != XSIM_FRAME_SHM_HEADER_SIZE
                    or seq == 0
                    or slot >= slot_count
                    or width == 0
                    or height == 0
                    or fmt not in (XSIM_FRAME_BGRA, XSIM_FRAME_RGBA)
                    or stride < width * 4
                    or size == 0
                    or size > slot_cap
                    or size < stride * height
                ):
                    return None
                # Check even the unsampled tail. Only copy the rows used by the grid.
                start = XSIM_FRAME_SHM_HEADER_SIZE + slot * slot_cap
                fd = fh.fileno()
                if start + size > os.fstat(fd).st_size:
                    return None
                row_bytes = width * 4
                rows = []
                for y in range(0, height, sample_step):
                    row = os.pread(fd, row_bytes, start + y * stride)
                    if len(row) != row_bytes:
                        return None
                    rows.append(row)
                # Bypass the initial buffered header read to detect a writer advance.
                seq_raw = os.pread(fd, 8, 24)
                if len(seq_raw) != 8 or struct.unpack("<Q", seq_raw)[0] != seq:
                    continue
        except OSError:
            return None
        metrics, grid = _sample_pixel_rows(rows, width, height, fmt, sample_step=sample_step)
        metrics["seq"] = int(seq)
        return metrics, grid
    return None


def _send_unix_http(sock_path: Path, method: str, target: str, body: bytes = b"") -> tuple[int, bytes]:
    req = (
        f"{method} {target} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n"
    ).encode("ascii") + body
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(15.0)
        sock.connect(str(sock_path))
        sock.sendall(req)
        chunks: list[bytes] = []
        while True:
            part = sock.recv(65536)
            if not part:
                break
            chunks.append(part)
    raw = b"".join(chunks)
    hdr_end = raw.find(b"\r\n\r\n")
    if hdr_end < 0:
        raise RuntimeError(f"invalid HTTP response from {sock_path}")
    status_line = raw[:hdr_end].split(b"\r\n", 1)[0].decode("ascii", "replace")
    parts = status_line.split(" ", 2)
    code = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
    return code, raw[hdr_end + 4 :]


def tap_norm(serve_sock: Path, x_norm: float, y_norm: float) -> None:
    """Send normalized TouchDown + TouchUp tap over `xsim-serve` Unix `/input`."""
    x_bp = max(0, min(10000, round(x_norm * 10000)))
    y_bp = max(0, min(10000, round(y_norm * 10000)))
    down = struct.pack(">BBHH", 1, 0, x_bp, y_bp)
    up = struct.pack(">BBHH", 3, 0, x_bp, y_bp)
    code1, _ = _send_unix_http(serve_sock, "POST", "/input", down)
    time.sleep(0.05)
    code2, _ = _send_unix_http(serve_sock, "POST", "/input", up)
    if code1 != 200 or code2 != 200:
        raise RuntimeError(f"tap /input failed HTTP ({code1}, {code2})")


def press_home(serve_sock: Path) -> None:
    """Send `HomeButton` event over `xsim-serve` Unix `/input`."""
    code, _ = _send_unix_http(serve_sock, "POST", "/input", struct.pack(">BBHH", 4, 0, 0, 0))
    if code != 200:
        raise RuntimeError(f"HomeButton /input failed HTTP {code}")


def _run_xsim(
    xsim_bin: Path, env: dict[str, str], args: list[str], timeout: int = 300
) -> subprocess.CompletedProcess[str]:
    return subprocess.run([str(xsim_bin), *args], env=env, capture_output=True, text=True, timeout=timeout, check=False)


def _wait_home_settled(
    xsim_bin: Path,
    env: dict[str, str],
    udid: str,
    shm_path: Path,
    serve_sock: Path,
    home_path: Path,
    timeout_secs: float = 300.0,
) -> tuple[dict[str, float | int], list[tuple[int, int, int]]]:
    deadline = time.monotonic() + timeout_secs
    last_metrics: dict[str, float | int] = {}
    first_ui_at: float | None = None
    icons_at: float | None = None
    quiet_since: float | None = None
    prev_grid: list[tuple[int, int, int]] | None = None

    while time.monotonic() < deadline:
        code, body = _send_unix_http(serve_sock, "GET", "/health")
        if code == 200:
            health = json.loads(body.decode("utf-8"))
            if int(health.get("frames_received", 0)) >= 4 and health.get("input_connected"):
                sampled = read_shm_frame_metrics(shm_path)
                if sampled is not None:
                    metrics, grid = sampled
                    last_metrics = metrics
                    now = time.monotonic()
                    ui_ok = float(metrics["nonblack_frac"]) >= 0.20 and float(metrics["mean_luma"]) >= 20.0
                    if ui_ok and first_ui_at is None:
                        first_ui_at = now
                    icons_ready = (
                        first_ui_at is not None
                        and ui_ok
                        and (float(metrics["icon_band_color_frac"]) >= 0.05 or (now - first_ui_at) >= 135.0)
                    )
                    if icons_ready:
                        if icons_at is None:
                            icons_at = now
                        if prev_grid is not None and compute_grid_mad(prev_grid, grid) <= 1.0:
                            if quiet_since is None:
                                quiet_since = now
                        else:
                            quiet_since = None
                        if (quiet_since is not None and (now - quiet_since) >= 2.5) or (now - icons_at) >= 15.0:
                            _run_xsim(
                                xsim_bin,
                                env,
                                ["simctl", "io", udid, "screenshot", str(home_path)],
                                timeout=30,
                            )
                            latest = read_shm_frame_metrics(shm_path)
                            return latest if latest is not None else (metrics, grid)
                    prev_grid = grid
        time.sleep(0.25)
    raise RuntimeError(f"Home Screen failed to settle within {timeout_secs}s (last={last_metrics})")


def _wait_return_home(
    shm_path: Path,
    serve_sock: Path,
    home_grid: list[tuple[int, int, int]],
    timeout_secs: float = 20.0,
) -> bool:
    per_press = max(4.0, timeout_secs / 2.0)
    for _press_idx in range(2):
        press_home(serve_sock)
        deadline = time.monotonic() + per_press
        while time.monotonic() < deadline:
            time.sleep(0.25)
            sampled = read_shm_frame_metrics(shm_path)
            if sampled is not None and _is_home_frame(home_grid, sampled[0], sampled[1]):
                time.sleep(1.0)
                return True
    return False


def _copy_session_artifact(src: Path, dst: Path, engine: str) -> None:
    try:
        if not src.is_file():
            return
        shutil.copy2(src, dst)
    except PermissionError:
        if engine == "podman":
            subprocess.run(
                [
                    "podman",
                    "unshare",
                    "sh",
                    "-c",
                    'if [ -f "$1" ]; then cp "$1" "$2" && chmod 0644 "$2"; fi',
                    "_",
                    str(src),
                    str(dst),
                ],
                check=False,
            )


def _read_boot_phases(state_dir: Path, udid: str, engine: str) -> dict[str, Any] | None:
    phases_path = state_dir / "devices" / udid / "session" / "boot-phases.json"
    raw = ""
    try:
        if not phases_path.is_file():
            return None
        raw = phases_path.read_text(encoding="utf-8")
    except PermissionError:
        if engine == "podman":
            res = subprocess.run(
                ["podman", "unshare", "cat", str(phases_path)],
                capture_output=True,
                text=True,
                check=False,
            )
            if res.returncode == 0:
                raw = res.stdout
    except OSError:
        return None
    if not raw.strip():
        return None
    with contextlib.suppress(json.JSONDecodeError):
        parsed = json.loads(raw)
        if isinstance(parsed, dict):
            return parsed
    return None


_FREEZE_DIAG_PROBE_PY = r"""
import ctypes
import glob
import os
import signal
import time

def read_text(path: str, fallback: str | None = None) -> str:
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            return fh.read()
    except OSError as exc:
        return fallback if fallback is not None else f"<err:{exc}>"

def stat_fields(path: str) -> tuple[str, list[str]]:
    # The parenthesized comm can itself contain spaces and closing parentheses.
    prefix, _, rest = read_text(path, "").rpartition(")")
    return prefix.partition("(")[2], rest.split()

def parse_stat(path: str) -> tuple[str, int] | None:
    _, fields = stat_fields(path)
    if len(fields) <= 12:
        return None
    try:
        return fields[0], int(fields[11]) + int(fields[12])
    except ValueError:
        return None

print("=== PS ===")
print("PID PPID STAT WCHAN CMD")
dpids: list[str] = []
for pid in sorted(filter(str.isdigit, os.listdir("/proc")), key=int):
    comm, fields = stat_fields(f"/proc/{pid}/stat")
    if len(fields) < 2:
        continue
    state, ppid = fields[:2]
    wchan = read_text(f"/proc/{pid}/wchan", "?").strip() or "-"
    cmdline = read_text(f"/proc/{pid}/cmdline", "").rstrip("\x00").replace("\x00", " ")
    command = (cmdline or f"[{comm}]").replace("\n", "\\n").replace("\r", "\\r")
    print(f"{pid} {ppid} {state} {wchan:<24.24} {command}")
    if "darlingserver" in cmdline:
        dpids.append(pid)

print("=== DARLINGSERVER MAPS & THREADS (t=0) ===")
sample0: dict[tuple[str, str], tuple[str, int]] = {}
for dpid in dpids:
    print(f"--- pid={dpid} ---")
    for line in read_text(f"/proc/{dpid}/maps").splitlines():
        if "darlingserver" in line:
            print(line)
    for task_dir in sorted(glob.glob(f"/proc/{dpid}/task/[0-9]*")):
        tid = os.path.basename(task_dir)
        comm = read_text(f"{task_dir}/comm").strip()
        wchan = read_text(f"{task_dir}/wchan").strip()
        parsed = parse_stat(f"{task_dir}/stat")
        state = parsed[0] if parsed else "?"
        ticks = parsed[1] if parsed else -1
        if tid != dpid and parsed is not None:
            sample0[(dpid, tid)] = (state, ticks)
        print(f"tid={tid} comm={comm} state={state} ticks={ticks} wchan={wchan}")
        stack_lines = read_text(f"{task_dir}/stack").splitlines()[:12]
        for sline in stack_lines:
            print(f"  {sline}")

time.sleep(2.0)

print("=== DARLINGSERVER THREAD SAMPLE (t=+2s) ===")
spin_targets: list[tuple[str, str, int]] = []
for (dpid, tid), (_state0, ticks0) in sorted(sample0.items()):
    task_dir = f"/proc/{dpid}/task/{tid}"
    wchan = read_text(f"{task_dir}/wchan").strip()
    parsed = parse_stat(f"{task_dir}/stat")
    if parsed is None:
        continue
    state1, ticks1 = parsed
    delta = ticks1 - ticks0
    print(f"dpid={dpid} tid={tid} state={state1} wchan={wchan} delta_ticks={delta}")
    if state1 == "R" and wchan in {"0", "-", ""} and delta >= 100:
        spin_targets.append((dpid, tid, delta))

if spin_targets:
    try:
        libc = ctypes.CDLL(None, use_errno=True)
    except OSError:
        libc = None
    signaled_dpids: set[str] = set()
    for dpid, tid, delta in spin_targets:
        print(f"DARLINGSERVER_SPIN_DETECTED dpid={dpid} tid={tid} delta_ticks={delta}")
        if libc is None or dpid in signaled_dpids:
            continue
        signaled_dpids.add(dpid)
        try:
            tgkill_fn = getattr(libc, "tgkill", None)
            if tgkill_fn is not None:
                rc = tgkill_fn(
                    ctypes.c_int(int(dpid)),
                    ctypes.c_int(int(tid)),
                    ctypes.c_int(signal.SIGSEGV),
                )
            else:
                rc = libc.syscall(
                    ctypes.c_long(234),
                    ctypes.c_int(int(dpid)),
                    ctypes.c_int(int(tid)),
                    ctypes.c_int(signal.SIGSEGV),
                )
            print(f"tgkill({dpid}, {tid}, SIGSEGV) -> rc={rc} errno={ctypes.get_errno()}")
        except Exception as exc:
            print(f"tgkill({dpid}, {tid}, SIGSEGV) failed: {exc}")
    time.sleep(0.5)
    print("=== DSERVER.LOG TAIL ===")
    dlog_lines = read_text("/var/lib/xsim/session/prefix/private/var/log/dserver.log").splitlines()[-120:]
    for line in dlog_lines:
        print(line)

print("=== BOOT PHASES ===")
print(read_text("/var/lib/xsim/session/boot-phases.json"))
"""


def _capture_freeze_diag(engine: str, container_name: str, out_path: Path) -> bool:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    try:
        res = subprocess.run(
            [engine, "exec", "-i", container_name, "python3", "-"],
            input=_FREEZE_DIAG_PROBE_PY,
            timeout=25,
            capture_output=True,
            text=True,
            check=False,
        )
        text = (res.stdout or "") + (res.stderr or "")
    except subprocess.TimeoutExpired as exc:
        out = exc.stdout.decode("utf-8", "replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        err = exc.stderr.decode("utf-8", "replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        text = out + err + "\n[freeze-diag exec timed out after 25s]\n"
    out_path.write_text(text, encoding="utf-8")
    return "DARLINGSERVER_SPIN_DETECTED " in text


def _collect_logs_for_audit(
    state_dir: Path,
    udid: str,
    engine: str,
    container_name: str,
    dest_logs_dir: Path,
    include_container_logs: bool = True,
) -> None:
    dest_logs_dir.mkdir(parents=True, exist_ok=True)
    if include_container_logs:
        c_logs = subprocess.run([engine, "logs", container_name], capture_output=True, text=True, check=False)
        (dest_logs_dir / "container.log").write_text(c_logs.stdout + c_logs.stderr, encoding="utf-8")
    dev_dir = state_dir / "devices" / udid
    _copy_session_artifact(dev_dir / "session" / "boot-phases.json", dest_logs_dir / "boot-phases.json", engine)
    _copy_session_artifact(dev_dir / "session" / "dserver.log", dest_logs_dir / "dserver.log", engine)
    if not (dest_logs_dir / "dserver.log").is_file():
        _copy_session_artifact(
            dev_dir / "session" / "prefix" / "private" / "var" / "log" / "dserver.log",
            dest_logs_dir / "dserver.log",
            engine,
        )
    for src_dir in (dev_dir / "host-logs", dev_dir / "session" / "logs"):
        if not src_dir.is_dir():
            continue
        for item in sorted(src_dir.glob("*.log")):
            _copy_session_artifact(item, dest_logs_dir / item.name, engine)


def _check_host_simctl_tier3_cases(xsim_bin: Path, env: dict[str, str], udid: str) -> list[dict[str, Any]]:
    checks = (
        ("simctl.tier3_openurl_exit2", ["simctl", "openurl", udid, "https://example.org"]),
        ("simctl.tier3_record_video_exit2", ["simctl", "io", udid, "recordVideo", "/tmp/unused.mov"]),
    )
    out: list[dict[str, Any]] = []
    for name, args in checks:
        res = _run_xsim(xsim_bin, env, args, timeout=30)
        out.append(
            {
                "name": name,
                "tier": "Tier3IntentionalUnsupported",
                "passed": res.returncode == 2,
                "expected": "exit=2",
                "actual": f"exit={res.returncode}",
            }
        )
    return out


def _verify_smoke_app_lifecycle(xsim_bin: Path, env: dict[str, str], udid: str, smoke_app: Path) -> None:
    inst = _run_xsim(xsim_bin, env, ["simctl", "install", udid, str(smoke_app)], timeout=60)
    if inst.returncode != 0:
        raise RuntimeError(f"simctl install failed ({inst.returncode}): {inst.stderr}")
    cont = _run_xsim(xsim_bin, env, ["simctl", "get_app_container", udid, "dev.stackflip.CompatSmokeApp"], timeout=30)
    if cont.returncode != 0 or not cont.stdout.strip():
        raise RuntimeError(f"simctl get_app_container failed ({cont.returncode}): {cont.stderr}")
    launch = _run_xsim(xsim_bin, env, ["simctl", "launch", udid, "dev.stackflip.CompatSmokeApp"], timeout=30)
    if launch.returncode != 0 or "dev.stackflip.CompatSmokeApp:" not in launch.stdout:
        raise RuntimeError(
            f"simctl launch CompatSmokeApp failed ({launch.returncode}): {launch.stdout} {launch.stderr}"
        )
    term = _run_xsim(xsim_bin, env, ["simctl", "terminate", udid, "dev.stackflip.CompatSmokeApp"], timeout=30)
    if term.returncode != 0:
        raise RuntimeError(f"simctl terminate failed ({term.returncode}): {term.stderr}")
    uninst = _run_xsim(xsim_bin, env, ["simctl", "uninstall", udid, "dev.stackflip.CompatSmokeApp"], timeout=60)
    if uninst.returncode != 0:
        raise RuntimeError(f"simctl uninstall failed ({uninst.returncode}): {uninst.stderr}")


def _tap_and_wait_app_open(
    *,
    backend: str,
    shm_path: Path,
    serve_sock: Path,
    home_grid: list[tuple[int, int, int]],
    gx: float,
    gy: float,
) -> tuple[bool, float, dict[str, float | int]]:
    best_mad = 0.0
    best_metrics: dict[str, float | int] = {"nonblack_frac": 0.0, "mean_luma": 0.0}
    open_timeout = 80.0 if backend == "lavapipe" else 45.0
    for attempt in range(2):
        if attempt > 0:
            _wait_return_home(shm_path, serve_sock, home_grid)
        before = read_shm_frame_metrics(shm_path)
        if before is not None and not _is_home_frame(home_grid, before[0], before[1]):
            _wait_return_home(shm_path, serve_sock, home_grid)
            before = read_shm_frame_metrics(shm_path)

        tap_norm(serve_sock, gx, gy)
        deadline = time.monotonic() + open_timeout
        post_splash_at: float | None = None
        quiet_since: float | None = None
        drop_streak = 0
        last_is_open = False
        prev_grid = before[1] if before is not None else home_grid
        while time.monotonic() < deadline:
            time.sleep(0.25)
            sampled = read_shm_frame_metrics(shm_path)
            if sampled is None:
                continue
            metrics, grid = sampled
            now = time.monotonic()
            is_open, mad = _is_app_open_frame(home_grid, metrics, grid)
            mad_prev = compute_grid_mad(prev_grid, grid)
            prev_grid = grid
            last_is_open = is_open

            if is_open:
                drop_streak = 0
                best_mad = max(best_mad, mad)
                best_metrics = metrics
                if post_splash_at is None:
                    post_splash_at = now
                if mad_prev <= 2.0:
                    if quiet_since is None:
                        quiet_since = now
                else:
                    quiet_since = None
                colorful = float(metrics.get("colorful_frac", 0.0))
                min_post = 3.0 if colorful >= 0.008 else 12.0
                max_post = 8.0 if colorful >= 0.008 else 22.0
                settled = (now - post_splash_at) >= min_post and (
                    (quiet_since is not None and (now - quiet_since) >= 1.5) or (now - post_splash_at) >= max_post
                )
                if settled:
                    return True, best_mad, best_metrics
            else:
                drop_streak += 1
                if drop_streak >= 4:
                    post_splash_at = None
                    quiet_since = None
        if post_splash_at is not None and last_is_open:
            return True, best_mad, best_metrics
    return False, best_mad, best_metrics


def _select_bundled_apps(
    app_slugs: tuple[str, ...] | None,
) -> tuple[tuple[str, str, str, tuple[float, float]], ...]:
    if not app_slugs:
        return PAGE1_BUNDLED_APPS
    by_slug = {row[0]: row for row in PAGE1_BUNDLED_APPS}
    selected: list[tuple[str, str, str, tuple[float, float]]] = []
    for slug in app_slugs:
        if slug not in by_slug:
            raise ValueError(f"Unknown bundled app slug: {slug!r} (valid: {', '.join(by_slug)})")
        if by_slug[slug] not in selected:
            selected.append(by_slug[slug])
    return tuple(selected)


def run_backend_suite(
    *,
    backend: str,
    xsim_bin: Path,
    state_dir: Path,
    runtimes_dir: Path,
    apple_store: Path,
    sdk_root: Path,
    out_dir: Path,
    engine: str = "podman",
    runtime_version: str = "26.5",
    boot_timeout_secs: int = 360,
    app_slugs: tuple[str, ...] | None = None,
    skip_contracts: bool = False,
) -> dict[str, Any]:
    """Run live XNU contract suite + 10 bundled apps + strict refusal ledger audit on one GPU backend."""
    selected_apps = _select_bundled_apps(app_slugs)
    state_dir.mkdir(parents=True, exist_ok=True)
    out_dir.mkdir(parents=True, exist_ok=True)
    if shutil.disk_usage(state_dir).free < MIN_FREE_BYTES:
        raise RuntimeError(f"Refusing live run: less than 20 GiB free on {state_dir}")

    gpu_flag = "hardware" if backend == "nvidia" else "lavapipe"
    env = dict(os.environ)
    env["XSIM_APPLE_STORE"] = str(apple_store)
    env["XSIM_RUNTIMES_DIR"] = str(runtimes_dir)
    env["XSIM_STATE_DIR"] = str(state_dir)
    env["XSIM_GPU_BACKEND"] = gpu_flag
    env["XSIM_BOOT_TIMEOUT_SECS"] = str(boot_timeout_secs)

    backend_dir = out_dir / backend
    backend_dir.mkdir(parents=True, exist_ok=True)
    probe_bin = (
        None
        if skip_contracts
        else compile_xnu_contract_probe(sdk_root, out_dir / "bin" / "xnu-contract-probe", runtime_version)
    )
    smoke_app = (
        None
        if skip_contracts
        else build_smoke_test_app(sdk_root, out_dir / "bin" / "CompatSmokeApp.app", runtime_version)
    )

    create_res = _run_xsim(xsim_bin, env, [f"--engine={engine}", "simctl", "create", f"Compat-{backend}", "iPhone 17e"])
    if create_res.returncode != 0:
        raise RuntimeError(f"simctl create failed: {create_res.stderr}")
    udid = create_res.stdout.strip()
    container_name: str | None = None
    logs_collected = False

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

        bs = _run_xsim(xsim_bin, env, ["simctl", "bootstatus", udid], timeout=boot_timeout_secs + 60)
        if bs.returncode != 0:
            raise RuntimeError(f"simctl bootstatus failed: {bs.stderr}")

        session_json = json.loads((state_dir / "devices" / udid / "session.json").read_text(encoding="utf-8"))
        container_name = str(session_json["container_name"])
        sock_dir = Path(session_json["socket_dir"])
        serve_sock = sock_dir / "serve.sock"
        shm_path = sock_dir / "frames.shm"

        home_png = backend_dir / "home.png"
        home_metrics, home_grid = _wait_home_settled(xsim_bin, env, udid, shm_path, serve_sock, home_png)
        print(
            f"[{backend}] home settled nonblack={home_metrics['nonblack_frac']} "
            f"luma={home_metrics['mean_luma']} icon_color={home_metrics['icon_band_color_frac']}",
            flush=True,
        )
        boot_phases = _read_boot_phases(state_dir, udid, engine)
        phases_ms = boot_phases.get("phases_ms", {}) if isinstance(boot_phases, dict) else {}
        print(
            f"[{backend}] boot-phases deferred_rc={phases_ms.get('deferred_rc')} "
            f"deferred_jobs_ms={phases_ms.get('deferred_jobs_ms')}",
            flush=True,
        )

        contracts_passed = 0
        contracts_total = 0
        contracts_failed = 0
        contracts_spawn_rc = 0
        contracts_path: Path | None = None
        if not skip_contracts:
            assert probe_bin is not None
            assert smoke_app is not None
            subprocess.run(
                [engine, "cp", str(probe_bin), f"{container_name}:/var/lib/xsim/session/xnu-contract-probe"],
                check=True,
            )
            subprocess.run(
                [engine, "exec", container_name, "chmod", "0755", "/var/lib/xsim/session/xnu-contract-probe"],
                check=True,
            )
            spawn_res = _run_xsim(
                xsim_bin,
                env,
                [
                    "simctl",
                    "spawn",
                    udid,
                    "/Volumes/SystemRoot/var/lib/xsim/session/xnu-contract-probe",
                    "--backend",
                    backend,
                    "--runtime-version",
                    runtime_version,
                ],
                timeout=120,
            )
            contract_report = parse_contract_probe_output(spawn_res.stdout)
            host_tier3 = _check_host_simctl_tier3_cases(xsim_bin, env, udid)
            contract_report["cases"].extend(host_tier3)
            contract_report["total_tests"] = len(contract_report["cases"])
            contract_report["passed_tests"] = sum(1 for c in contract_report["cases"] if c["passed"])
            contract_report["failed_tests"] = contract_report["total_tests"] - contract_report["passed_tests"]
            contract_report["tier3_truthful_total"] = sum(
                1 for c in contract_report["cases"] if c["tier"] == "Tier3IntentionalUnsupported"
            )
            contract_report["tier3_truthful_passed"] = sum(
                1 for c in contract_report["cases"] if c["tier"] == "Tier3IntentionalUnsupported" and c["passed"]
            )
            contracts_path = out_dir / f"contracts-{backend}.json"
            contracts_path.write_text(json.dumps(contract_report, indent=2) + "\n", encoding="utf-8")
            contracts_passed = int(contract_report["passed_tests"])
            contracts_total = int(contract_report["total_tests"])
            contracts_failed = int(contract_report["failed_tests"])
            contracts_spawn_rc = spawn_res.returncode
            print(f"[{backend}] contracts {contracts_passed}/{contracts_total} passed", flush=True)

            _verify_smoke_app_lifecycle(xsim_bin, env, udid, smoke_app)
            print(f"[{backend}] CompatSmokeApp lifecycle ok", flush=True)

        refreshed = read_shm_frame_metrics(shm_path)
        if refreshed is not None and float(refreshed[0]["nonblack_frac"]) >= 0.20:
            if compute_grid_mad(home_grid, refreshed[1]) > 1.0:
                _run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(home_png)], timeout=30)
            home_metrics, home_grid = refreshed

        app_outcomes: list[AppRunOutcome] = []
        for slug, name, bundle_id, (gx, gy) in selected_apps:
            t_app_0 = time.monotonic()
            shot_path = backend_dir / f"{slug}.png"
            opened, best_mad, best_metrics = _tap_and_wait_app_open(
                backend=backend,
                shm_path=shm_path,
                serve_sock=serve_sock,
                home_grid=home_grid,
                gx=gx,
                gy=gy,
            )
            _run_xsim(xsim_bin, env, ["simctl", "io", udid, "screenshot", str(shot_path)], timeout=30)
            elapsed_ms = round((time.monotonic() - t_app_0) * 1000.0, 2)
            print(
                f"[{backend}] app={slug} opened={opened} mad={best_mad} "
                f"luma={best_metrics['mean_luma']} elapsed={elapsed_ms}ms",
                flush=True,
            )
            app_outcomes.append(
                AppRunOutcome(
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
            )
            diag_path = backend_dir / "logs" / f"freeze-{slug}.txt"
            try:
                returned = _wait_return_home(shm_path, serve_sock, home_grid)
            except Exception:
                with contextlib.suppress(Exception):
                    _capture_freeze_diag(engine, container_name, diag_path)
                print(
                    f"[{backend}] error during _wait_return_home after app={slug}; captured {diag_path}",
                    flush=True,
                )
                raise
            if not returned:
                spin_detected = False
                with contextlib.suppress(Exception):
                    spin_detected = _capture_freeze_diag(engine, container_name, diag_path)
                if spin_detected:
                    raise RuntimeError(f"[{backend}] darlingserver spin detected after app={slug}; see {diag_path}")
                print(
                    f"[{backend}] warning: _wait_return_home failed after app={slug}; captured {diag_path}",
                    flush=True,
                )
            else:
                latest = read_shm_frame_metrics(shm_path)
                if (
                    latest is not None
                    and _is_home_frame(home_grid, latest[0], latest[1])
                    and float(latest[0]["icon_band_color_frac"]) >= 0.05
                    and float(latest[0]["mean_luma"]) <= 90.0
                ):
                    home_grid = latest[1]

        logs_dir = backend_dir / "logs"
        _collect_logs_for_audit(state_dir, udid, engine, container_name, logs_dir, include_container_logs=True)
        logs_collected = True
        shut = _run_xsim(xsim_bin, env, ["simctl", "shutdown", udid], timeout=60)
        if shut.returncode != 0:
            raise RuntimeError(f"simctl shutdown failed: {shut.stderr}")
        _collect_logs_for_audit(state_dir, udid, engine, container_name, logs_dir, include_container_logs=False)

        audit_res = _run_xsim(xsim_bin, env, ["compat", "audit", "--strict", "--json", str(logs_dir)], timeout=30)
        audit_path = out_dir / f"audit-{backend}.json"
        audit_path.write_text(audit_res.stdout, encoding="utf-8")

        passed_apps = sum(1 for a in app_outcomes if a.opened)
        summary = {
            "backend": backend,
            "udid": udid,
            "boot_ms": boot_ms,
            "home_metrics": home_metrics,
            "contracts_passed": contracts_passed,
            "contracts_total": contracts_total,
            "bundled_passed": passed_apps,
            "bundled_total": len(app_outcomes),
            "apps": [asdict(a) for a in app_outcomes],
            "audit_path": str(audit_path),
        }
        (out_dir / f"bundled-{backend}.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
        if contracts_spawn_rc != 0 or contracts_failed != 0:
            raise RuntimeError(f"XNU contract probe failed on {backend}: {contracts_path}")
        if audit_res.returncode != 0:
            raise RuntimeError(f"strict compat audit failed on {backend}: {audit_res.stdout}")
        if passed_apps != len(app_outcomes):
            raise RuntimeError(f"Only {passed_apps}/{len(app_outcomes)} bundled apps opened on {backend}")
        return summary
    finally:
        if container_name is not None and not logs_collected:
            with contextlib.suppress(Exception):
                _collect_logs_for_audit(
                    state_dir, udid, engine, container_name, backend_dir / "logs", include_container_logs=True
                )
        _run_xsim(xsim_bin, env, ["simctl", "shutdown", udid], timeout=30)
        _run_xsim(xsim_bin, env, ["simctl", "delete", udid], timeout=60)


def main(argv: list[str] | None = None) -> int:
    """CLI entry point for running Stage 4.3b compatibility suites."""
    parser = argparse.ArgumentParser(description="Run xsim Stage 4.3b XNU contract + bundled app audit")
    parser.add_argument("--backend", choices=("nvidia", "lavapipe", "both"), default="both")
    parser.add_argument("--xsim-bin", type=Path, default=REPO_ROOT / "target/release/xsim")
    parser.add_argument("--state-dir", type=Path, required=True)
    parser.add_argument("--runtimes-dir", type=Path, required=True)
    parser.add_argument("--apple-store", type=Path, required=True)
    parser.add_argument("--sdk-root", type=Path, default=default_sdk_root())
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--engine", choices=("podman", "docker"), default="podman")
    parser.add_argument("--apps", default="")
    parser.add_argument("--skip-contracts", action="store_true")
    args = parser.parse_args(argv)

    app_slugs = tuple(s.strip() for s in args.apps.split(",") if s.strip()) or None
    backends = ("nvidia", "lavapipe") if args.backend == "both" else (args.backend,)
    results = [
        run_backend_suite(
            backend=b,
            xsim_bin=args.xsim_bin,
            state_dir=args.state_dir,
            runtimes_dir=args.runtimes_dir,
            apple_store=args.apple_store,
            sdk_root=args.sdk_root,
            out_dir=args.out_dir,
            engine=args.engine,
            app_slugs=app_slugs,
            skip_contracts=args.skip_contracts,
        )
        for b in backends
    ]
    print(json.dumps({"results": results}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
