#!/usr/bin/env python3
"""Zero-dependency host XSSF frame receiver and Indigo HID input client."""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import queue
import socket
import struct
import threading
import time
import zlib
from collections.abc import Callable
from dataclasses import asdict, dataclass
from pathlib import Path

XSIM_FRAME_MAGIC = 0x46535358  # 'XSSF'
XSIM_FRAME_VERSION = 1
XSIM_FRAME_VERSION_SHM = 2
XSIM_FRAME_HEADER_SIZE = 48
XSIM_FRAME_HEADER_FMT = "<IIIIQIIIIQ"
XSIM_FRAME_BGRA = 0x42475241
XSIM_FRAME_RGBA = 0x52474241
XSIM_FRAME_DIAGNOSTIC = 1
XSIM_FRAME_FLAG_SHM_RING = 2
XSIM_FRAME_SHM_SLOT_SHIFT = 8
XSIM_FRAME_SHM_SLOT_MASK = 0xFF
XSIM_FRAME_MAX_DIMENSION = 16384
XSIM_FRAME_MAX_BYTES = 128 * 1024 * 1024

XSIM_FRAME_SHM_MAGIC = 0x52465358  # 'XSFR'
XSIM_FRAME_SHM_VERSION = 1
XSIM_FRAME_SHM_HEADER_SIZE = 64
XSIM_FRAME_SHM_HEADER_FMT = "<IIIIQQIIIIIQI"

XSIM_INPUT_MAGIC = 0x494D5358  # 'IMX'
XSIM_INPUT_VERSION = 1
XSIM_INPUT_SIZE = 48
XSIM_INPUT_FMT = "<IIIIQddII"
XSIM_INPUT_TOUCH = 1
XSIM_INPUT_KEYBOARD = 2
XSIM_INPUT_BUTTON = 3
XSIM_BUTTON_HOME = 0
XSIM_INPUT_DOWN = 1
XSIM_INPUT_UP = 2
XSIM_INPUT_MOVE = 3

assert struct.calcsize(XSIM_FRAME_HEADER_FMT) == XSIM_FRAME_HEADER_SIZE
assert struct.calcsize(XSIM_FRAME_SHM_HEADER_FMT) == XSIM_FRAME_SHM_HEADER_SIZE
assert struct.calcsize(XSIM_INPUT_FMT) == XSIM_INPUT_SIZE


@dataclass(frozen=True)
class FrameHeader:
    """Decoded 48-byte little-endian XSSF frame header."""

    magic: int
    version: int
    header_size: int
    flags: int
    sequence: int
    width: int
    height: int
    bytes_per_row: int
    pixel_format: int
    payload_bytes: int

    @classmethod
    def unpack(cls, raw: bytes) -> FrameHeader:
        if len(raw) != XSIM_FRAME_HEADER_SIZE:
            raise ValueError(f"Expected {XSIM_FRAME_HEADER_SIZE}-byte XSSF header, got {len(raw)}")
        hdr = cls(*struct.unpack(XSIM_FRAME_HEADER_FMT, raw))
        hdr.validate()
        return hdr

    def validate(self) -> None:
        if self.magic != XSIM_FRAME_MAGIC:
            raise ValueError(f"Invalid XSSF magic: {self.magic:#x}")
        if self.header_size != XSIM_FRAME_HEADER_SIZE:
            raise ValueError(f"Unsupported XSSF header size: size={self.header_size}")
        if self.version == XSIM_FRAME_VERSION:
            if self.flags & ~XSIM_FRAME_DIAGNOSTIC:
                raise ValueError(f"Invalid XSSF v1 flags: {self.flags:#x}")
        elif self.version == XSIM_FRAME_VERSION_SHM:
            allowed_v2 = (
                XSIM_FRAME_DIAGNOSTIC
                | XSIM_FRAME_FLAG_SHM_RING
                | (XSIM_FRAME_SHM_SLOT_MASK << XSIM_FRAME_SHM_SLOT_SHIFT)
            )
            if (self.flags & XSIM_FRAME_FLAG_SHM_RING) == 0 or (self.flags & ~allowed_v2) != 0:
                raise ValueError(f"Invalid XSSF v2 SHM flags: {self.flags:#x}")
        else:
            raise ValueError(f"Unsupported XSSF version: v={self.version}")
        if not (1 <= self.width <= XSIM_FRAME_MAX_DIMENSION and 1 <= self.height <= XSIM_FRAME_MAX_DIMENSION):
            raise ValueError(f"Invalid XSSF dimensions: {self.width}x{self.height}")
        if self.pixel_format not in (XSIM_FRAME_BGRA, XSIM_FRAME_RGBA):
            raise ValueError(f"Unsupported XSSF pixel format: {self.pixel_format:#x}")
        min_stride = self.width * 4
        expected_bytes = self.bytes_per_row * self.height
        if self.bytes_per_row < min_stride or self.payload_bytes != expected_bytes:
            raise ValueError(
                f"Invalid XSSF stride/payload: bpr={self.bytes_per_row} "
                f"payload={self.payload_bytes} expected={expected_bytes}"
            )
        if self.payload_bytes > XSIM_FRAME_MAX_BYTES:
            raise ValueError(f"XSSF payload exceeds max limit: {self.payload_bytes}")

    def shm_slot(self) -> int | None:
        if self.version != XSIM_FRAME_VERSION_SHM:
            return None
        return (self.flags >> XSIM_FRAME_SHM_SLOT_SHIFT) & XSIM_FRAME_SHM_SLOT_MASK


@dataclass(frozen=True)
class FrameMetrics:
    """Sampled pixel classification for distinguishing black, monochrome logo, and colorful Home UI."""

    non_black_ratio: float
    colorful_ratio: float
    distinct_buckets: int
    classification: str


@dataclass
class RecordedFrame:
    """Metadata recorded for a received display frame."""

    index: int
    sequence: int
    t_since_start_ms: float
    width: int
    height: int
    bytes_per_row: int
    pixel_format: int
    payload_bytes: int
    payload_sha256: str
    non_black_ratio: float
    colorful_ratio: float
    distinct_buckets: int
    classification: str
    saved_png: str | None = None


def analyze_frame_pixels(
    payload: bytes | bytearray | memoryview,
    width: int,
    height: int,
    bytes_per_row: int,
    pixel_format: int,
    sample_step: int = 16,
) -> FrameMetrics:
    """Sample pixels fast in CPython to classify `black`, `boot_logo`, or `home_or_ui`."""
    step_y = max(1, min(sample_step, height))
    step_x = max(1, min(sample_step, width))
    mv = memoryview(payload)
    bgra = pixel_format == XSIM_FRAME_BGRA

    total = 0
    non_black = 0
    colorful = 0
    buckets: set[int] = set()

    for y in range(0, height, step_y):
        row_base = y * bytes_per_row
        for x in range(0, width, step_x):
            off = row_base + x * 4
            if bgra:
                b, g, r = mv[off], mv[off + 1], mv[off + 2]
            else:
                r, g, b = mv[off], mv[off + 1], mv[off + 2]
            total += 1
            hi = max(r, g, b)
            lo = min(r, g, b)
            if hi > 12:
                non_black += 1
            if hi - lo > 18:
                colorful += 1
            buckets.add(((r >> 4) << 8) | ((g >> 4) << 4) | (b >> 4))

    if total == 0:
        return FrameMetrics(0.0, 0.0, 0, "black")
    non_black_ratio = non_black / total
    colorful_ratio = colorful / total
    distinct = len(buckets)
    if non_black_ratio < 0.002:
        kind = "black"
    elif colorful_ratio >= 0.005 or distinct >= 16:
        kind = "home_or_ui"
    else:
        kind = "boot_logo"
    return FrameMetrics(
        non_black_ratio=round(non_black_ratio, 5),
        colorful_ratio=round(colorful_ratio, 5),
        distinct_buckets=distinct,
        classification=kind,
    )


def _png_chunk(tag: bytes, payload: bytes) -> bytes:
    crc = zlib.crc32(tag + payload) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + tag + payload + struct.pack(">I", crc)


def encode_png(
    payload: bytes | bytearray | memoryview,
    width: int,
    height: int,
    bytes_per_row: int,
    pixel_format: int,
) -> bytes:
    """Encode BGRA/RGBA frame buffer to a standard PNG without external libraries."""
    row_bytes = width * 4
    bgra = pixel_format == XSIM_FRAME_BGRA
    scanlines = bytearray((row_bytes + 1) * height)
    dst_stride = row_bytes + 1
    mv = memoryview(payload)

    if not bgra and bytes_per_row == row_bytes:
        # Fast copy with filter byte 0 per row.
        for y in range(height):
            d_off = y * dst_stride
            s_off = y * bytes_per_row
            scanlines[d_off] = 0
            scanlines[d_off + 1 : d_off + dst_stride] = mv[s_off : s_off + row_bytes]
    else:
        for y in range(height):
            s_off = y * bytes_per_row
            row = bytearray(mv[s_off : s_off + row_bytes])
            if bgra:
                # Swizzle B <-> R in-place via C-speed bytearray slices.
                tmp_b = row[0::4]
                row[0::4] = row[2::4]
                row[2::4] = tmp_b
            d_off = y * dst_stride
            scanlines[d_off] = 0
            scanlines[d_off + 1 : d_off + dst_stride] = row

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(scanlines), level=1)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


def encode_input_packet(
    *,
    event_type: int,
    sequence: int,
    x: float = 0.0,
    y: float = 0.0,
    code: int = 0,
    state: int = XSIM_INPUT_DOWN,
) -> bytes:
    """Serialize a 48-byte little-endian Indigo input packet matching `input_protocol.h`."""
    if sequence < 1:
        raise ValueError(f"Indigo sequence must be >= 1, got {sequence}")
    if event_type not in (XSIM_INPUT_TOUCH, XSIM_INPUT_KEYBOARD, XSIM_INPUT_BUTTON):
        raise ValueError(f"Unsupported event_type {event_type}")
    return struct.pack(
        XSIM_INPUT_FMT,
        XSIM_INPUT_MAGIC,
        XSIM_INPUT_VERSION,
        XSIM_INPUT_SIZE,
        event_type,
        sequence,
        float(x),
        float(y),
        code,
        state,
    )


def _recv_exact(sock: socket.socket, count: int) -> bytes | None:
    buf = bytearray(count)
    mv = memoryview(buf)
    received = 0
    while received < count:
        try:
            n = sock.recv_into(mv[received:])
        except TimeoutError:
            continue
        except OSError:
            return None
        if n == 0:
            return None
        received += n
    return bytes(buf)


class FrameReceiverServer:
    """Threaded AF_UNIX server receiving XSSF frames and forwarding Indigo HID packets."""

    def __init__(
        self,
        *,
        display_socket: Path,
        input_socket: Path,
        output_dir: Path,
        shm_path: Path | None = None,
        on_home_ready: Callable[[RecordedFrame], None] | None = None,
    ) -> None:
        self.display_socket = Path(display_socket)
        self.input_socket = Path(input_socket)
        self.output_dir = Path(output_dir)
        self.shm_path = Path(shm_path) if shm_path is not None else self.display_socket.parent / "frames.shm"
        self.frames_dir = self.output_dir / "frames"
        self.on_home_ready = on_home_ready

        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._display_sock: socket.socket | None = None
        self._input_sock: socket.socket | None = None
        self._input_clients: list[socket.socket] = []
        self._input_seq = 0
        self._start_mono = 0.0

        self.frames: list[RecordedFrame] = []
        self.inline_frames = 0
        self.shm_frames = 0
        self.first_boot_logo_frame: RecordedFrame | None = None
        self.first_home_frame: RecordedFrame | None = None

        self._png_queue: queue.Queue[tuple[Path, FrameHeader, bytes] | None] = queue.Queue(maxsize=16)
        self._threads: list[threading.Thread] = []

    def start(self) -> None:
        self.output_dir.mkdir(parents=True, exist_ok=True)
        self.frames_dir.mkdir(parents=True, exist_ok=True)
        for sock_path in (self.display_socket, self.input_socket, self.shm_path):
            sock_path.unlink(missing_ok=True)

        self._display_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._display_sock.bind(str(self.display_socket))
        os.chmod(self.display_socket, 0o666)
        self._display_sock.listen(8)

        self._input_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._input_sock.bind(str(self.input_socket))
        os.chmod(self.input_socket, 0o666)
        self._input_sock.listen(8)

        self._start_mono = time.monotonic()

        for target, name in (
            (self._accept_display_loop, "xsim-display-accept"),
            (self._accept_input_loop, "xsim-input-accept"),
            (self._png_worker, "xsim-png-writer"),
        ):
            t = threading.Thread(target=target, name=name, daemon=True)
            t.start()
            self._threads.append(t)

    def reset_boot_clock(self) -> None:
        with self._lock:
            self._start_mono = time.monotonic()

    def stop(self) -> None:
        self._stop.set()
        for sock in (self._display_sock, self._input_sock):
            if sock is not None:
                with contextlib.suppress(OSError):
                    sock.close()
        with self._lock:
            clients = list(self._input_clients)
            self._input_clients.clear()
            self._cond.notify_all()
        for c in clients:
            with contextlib.suppress(OSError):
                c.close()
        with contextlib.suppress(queue.Full):
            self._png_queue.put_nowait(None)
        for t in self._threads:
            t.join(timeout=2.0)
        self._png_queue.join()
        self.save_timeline()
        for sock_path in (self.display_socket, self.input_socket, self.shm_path):
            sock_path.unlink(missing_ok=True)

    def save_timeline(self) -> Path:
        out = self.output_dir / "frames-timeline.json"
        with self._lock:
            payload = {
                "frame_count": len(self.frames),
                "inline_frames": self.inline_frames,
                "shm_frames": self.shm_frames,
                "first_boot_logo": asdict(self.first_boot_logo_frame) if self.first_boot_logo_frame else None,
                "first_home_frame": asdict(self.first_home_frame) if self.first_home_frame else None,
                "frames": [asdict(f) for f in self.frames],
            }
        out.write_text(json.dumps(payload, indent=2) + "\n")
        return out

    def wait_for_home_frame(self, timeout: float = 120.0) -> RecordedFrame | None:
        deadline = time.monotonic() + timeout
        with self._cond:
            while self.first_home_frame is None and not self._stop.is_set():
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return None
                self._cond.wait(timeout=min(rem, 0.25))
            return self.first_home_frame

    def wait_for_input_client(self, timeout: float = 20.0) -> bool:
        deadline = time.monotonic() + timeout
        with self._cond:
            while not self._input_clients and not self._stop.is_set():
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return False
                self._cond.wait(timeout=min(rem, 0.25))
            return bool(self._input_clients)

    def current_frame_count(self) -> int:
        with self._lock:
            return len(self.frames)

    def latest_frame(self) -> RecordedFrame | None:
        with self._lock:
            return self.frames[-1] if self.frames else None

    def flush_pngs(self) -> None:
        self._png_queue.join()

    def wait_for_new_frame(self, after_count: int, timeout: float = 10.0) -> RecordedFrame | None:
        deadline = time.monotonic() + timeout
        with self._cond:
            while len(self.frames) <= after_count and not self._stop.is_set():
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return None
                self._cond.wait(timeout=min(rem, 0.25))
            if len(self.frames) <= after_count:
                return None
            return self.frames[-1]

    def send_home_button_press(self, hold_seconds: float = 0.05) -> int:
        """Send a real Home button press + release through connected `indigo-input-bridge`."""
        self._send_input_event(event_type=XSIM_INPUT_BUTTON, code=XSIM_BUTTON_HOME, state=XSIM_INPUT_DOWN)
        time.sleep(hold_seconds)
        return self._send_input_event(event_type=XSIM_INPUT_BUTTON, code=XSIM_BUTTON_HOME, state=XSIM_INPUT_UP)

    def send_touch_tap(self, x: float = 0.5, y: float = 0.5, hold_seconds: float = 0.05) -> int:
        """Send a normalized touch down + up through connected `indigo-input-bridge`."""
        self._send_input_event(event_type=XSIM_INPUT_TOUCH, x=x, y=y, code=0, state=XSIM_INPUT_DOWN)
        time.sleep(hold_seconds)
        return self._send_input_event(event_type=XSIM_INPUT_TOUCH, x=x, y=y, code=0, state=XSIM_INPUT_UP)

    def _send_input_event(
        self,
        *,
        event_type: int,
        x: float = 0.0,
        y: float = 0.0,
        code: int = 0,
        state: int = XSIM_INPUT_DOWN,
    ) -> int:
        with self._lock:
            if not self._input_clients:
                raise RuntimeError("No connected indigo-input-bridge client")
            self._input_seq += 1
            seq = self._input_seq
            pkt = encode_input_packet(
                event_type=event_type,
                sequence=seq,
                x=x,
                y=y,
                code=code,
                state=state,
            )
            dead: list[socket.socket] = []
            sent = 0
            for client in self._input_clients:
                try:
                    client.sendall(pkt)
                    sent += 1
                except OSError:
                    dead.append(client)
            for client in dead:
                self._input_clients.remove(client)
                with contextlib.suppress(OSError):
                    client.close()
            if sent == 0:
                raise RuntimeError("Failed to deliver Indigo packet to any active client")
            return seq

    def _accept_input_loop(self) -> None:
        assert self._input_sock is not None
        self._input_sock.settimeout(0.25)
        while not self._stop.is_set():
            try:
                conn, _ = self._input_sock.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            conn.settimeout(1.0)
            with self._cond:
                self._input_clients.append(conn)
                self._cond.notify_all()

    def _accept_display_loop(self) -> None:
        assert self._display_sock is not None
        self._display_sock.settimeout(0.25)
        while not self._stop.is_set():
            try:
                conn, _ = self._display_sock.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            t = threading.Thread(
                target=self._handle_display_client,
                args=(conn,),
                name="xsim-display-client",
                daemon=True,
            )
            t.start()

    def _read_shm_slot(self, hdr: FrameHeader) -> bytes | None:
        slot = hdr.shm_slot()
        if slot is None:
            return None
        with self.shm_path.open("rb") as fh:
            ring_hdr = fh.read(XSIM_FRAME_SHM_HEADER_SIZE)
            if len(ring_hdr) != XSIM_FRAME_SHM_HEADER_SIZE:
                raise ValueError(f"Short XSFR header in {self.shm_path}: {len(ring_hdr)}")
            magic, ver, hdr_sz, slot_count, slot_cap, *_rest = struct.unpack(
                XSIM_FRAME_SHM_HEADER_FMT, ring_hdr
            )
            if (
                magic != XSIM_FRAME_SHM_MAGIC
                or ver != XSIM_FRAME_SHM_VERSION
                or hdr_sz != XSIM_FRAME_SHM_HEADER_SIZE
            ):
                raise ValueError(f"Invalid XSFR header in {self.shm_path}: magic={magic:#x} v={ver}")
            if slot >= slot_count or hdr.payload_bytes > slot_cap:
                raise ValueError(
                    f"XSFR slot bounds failed: slot={slot}/{slot_count} bytes={hdr.payload_bytes}/{slot_cap}"
                )
            fh.seek(XSIM_FRAME_SHM_HEADER_SIZE + slot * slot_cap)
            data = fh.read(hdr.payload_bytes)
            if len(data) != hdr.payload_bytes:
                raise ValueError(f"Short XSFR slot {slot} read: {len(data)} != {hdr.payload_bytes}")
            return data

    def _handle_display_client(self, conn: socket.socket) -> None:
        conn.settimeout(1.0)
        try:
            while not self._stop.is_set():
                hdr_bytes = _recv_exact(conn, XSIM_FRAME_HEADER_SIZE)
                if hdr_bytes is None:
                    break
                hdr = FrameHeader.unpack(hdr_bytes)
                is_shm = hdr.version == XSIM_FRAME_VERSION_SHM
                payload = self._read_shm_slot(hdr) if is_shm else _recv_exact(conn, hdr.payload_bytes)
                if payload is None:
                    break
                t_ms = (time.monotonic() - self._start_mono) * 1000.0
                metrics = analyze_frame_pixels(
                    payload,
                    hdr.width,
                    hdr.height,
                    hdr.bytes_per_row,
                    hdr.pixel_format,
                )
                digest = hashlib.sha256(payload).hexdigest()

                saved_name: str | None = None
                png_targets: list[Path] = []
                notify_home_frame: RecordedFrame | None = None

                with self._cond:
                    if is_shm:
                        self.shm_frames += 1
                    else:
                        self.inline_frames += 1
                    index = len(self.frames) + 1
                    rec = RecordedFrame(
                        index=index,
                        sequence=hdr.sequence,
                        t_since_start_ms=round(t_ms, 2),
                        width=hdr.width,
                        height=hdr.height,
                        bytes_per_row=hdr.bytes_per_row,
                        pixel_format=hdr.pixel_format,
                        payload_bytes=hdr.payload_bytes,
                        payload_sha256=digest,
                        non_black_ratio=metrics.non_black_ratio,
                        colorful_ratio=metrics.colorful_ratio,
                        distinct_buckets=metrics.distinct_buckets,
                        classification=metrics.classification,
                    )
                    if index == 1:
                        saved_name = f"frame-0001-seq{hdr.sequence}.png"
                        png_targets.append(self.frames_dir / saved_name)
                    if metrics.classification == "boot_logo" and self.first_boot_logo_frame is None:
                        self.first_boot_logo_frame = rec
                        saved_name = saved_name or f"frame-boot-logo-seq{hdr.sequence}.png"
                        png_targets.append(self.frames_dir / saved_name)
                    if metrics.classification == "home_or_ui" and self.first_home_frame is None:
                        self.first_home_frame = rec
                        saved_name = f"frame-home-seq{hdr.sequence}.png"
                        png_targets.append(self.frames_dir / saved_name)
                        notify_home_frame = rec
                    if metrics.classification != "black":
                        png_targets.append(self.frames_dir / "latest.png")
                        if not saved_name and index % 30 == 0:
                            saved_name = f"frame-{index:04d}-seq{hdr.sequence}.png"
                            png_targets.append(self.frames_dir / saved_name)
                    rec.saved_png = saved_name
                    self.frames.append(rec)
                    self._cond.notify_all()

                for target in dict.fromkeys(png_targets):
                    with contextlib.suppress(queue.Full):
                        self._png_queue.put_nowait((target, hdr, payload))

                if notify_home_frame is not None and self.on_home_ready is not None:
                    self.on_home_ready(notify_home_frame)
        finally:
            with contextlib.suppress(OSError):
                conn.close()

    def _png_worker(self) -> None:
        while True:
            item = self._png_queue.get()
            try:
                if item is None:
                    return
                target, hdr, payload = item
                png = encode_png(payload, hdr.width, hdr.height, hdr.bytes_per_row, hdr.pixel_format)
                tmp = target.with_suffix(".png.tmp")
                tmp.write_bytes(png)
                tmp.rename(target)
            finally:
                self._png_queue.task_done()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket-dir", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()

    srv = FrameReceiverServer(
        display_socket=args.socket_dir / "display.sock",
        input_socket=args.socket_dir / "input.sock",
        output_dir=args.output_dir,
    )
    srv.start()
    print(f"Frame receiver listening on {args.socket_dir}/display.sock and input.sock", flush=True)
    try:
        while True:
            time.sleep(0.5)
    except KeyboardInterrupt:
        pass
    finally:
        srv.stop()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
