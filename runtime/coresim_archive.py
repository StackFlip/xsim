"""Read selected CoreSimulator assets from a user-verified universal Xcode archive.

Only the XAR / PBZX / portable ASCII cpio layout is supported. Never execute
installer scripts, restore ownership, create links or unpack the whole SDK.
"""

import lzma
import os
import shutil
import stat
import struct
import tempfile
import xml.etree.ElementTree as ET
import zlib
from collections.abc import Iterator
from pathlib import Path, PurePosixPath
from typing import BinaryIO

_MIB = 1024 * 1024
_PACKAGE = "Xcode.app/Contents/Resources/Packages/XcodeSystemResources.pkg"
_FRAMEWORK = "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/"
_PLATFORM = _FRAMEWORK + "Resources/Platforms/iphoneos/Library/"
_PREFIXES = (
    "Library/Developer/CoreSimulator/Profiles/DeviceTypes/",
    _FRAMEWORK + "Frameworks/SimFramebuffer.framework/Versions/A/",
    _PLATFORM + "Frameworks/SimulatorHID.framework/",
    _PLATFORM + "PrivateFrameworks/SimFramebuffer.framework/",
)


def _read(stream: BinaryIO, n: int) -> bytes:
    data = stream.read(n)
    if len(data) != n:
        raise ValueError("Truncated Xcode archive")
    return data


def _member(stream: BinaryIO, allowed: set[str]) -> tuple[str, int]:
    magic, header, version, packed, size, _ = struct.unpack(">4sHHQQI", _read(stream, 28))
    if magic != b"xar!" or version != 1 or header < 28 or not 0 < packed <= _MIB or not 0 < size <= 4 * _MIB:
        raise ValueError("Unsupported XAR header")
    stream.seek(header)
    decoder = zlib.decompressobj()
    xml = decoder.decompress(_read(stream, packed), size + 1)
    if len(xml) != size or not decoder.eof or b"<!DOCTYPE" in xml or b"\x00" in xml:
        raise ValueError("Malformed XAR table of contents")
    entries = [node for node in ET.fromstring(xml).findall("toc/file") if node.findtext("name") in allowed]
    if len(entries) != 1:
        raise ValueError("Expected a single Xcode Content or system resources Payload")
    node = entries[0]
    offset = int(node.findtext("data/offset", "-1"))
    length = int(node.findtext("data/length", "-1"))
    start = header + packed + offset
    if offset < 0 or length < 12 or start + length > os.fstat(stream.fileno()).st_size:
        raise ValueError("XAR member outside input file")
    stream.seek(start)
    return str(node.findtext("name")), length


def _chunks(stream: BinaryIO, length: int, limit: int) -> Iterator[bytes]:
    end = stream.tell() + length
    magic, block = struct.unpack(">4sQ", _read(stream, 12))
    if magic != b"pbzx" or not 0 < block <= 32 * _MIB:
        raise ValueError("Expected a PBZX payload")
    while stream.tell() < end:
        size, packed = struct.unpack(">QQ", _read(stream, 16))
        if not 0 < size <= min(block, limit) or not 0 < packed <= min(32 * _MIB, end - stream.tell()):
            raise ValueError("Invalid PBZX chunk size")
        data = _read(stream, packed)
        if data.startswith(b"\xfd7zXZ\0"):
            decoder = lzma.LZMADecompressor(format=lzma.FORMAT_XZ, memlimit=128 * _MIB)
            data = decoder.decompress(data, max_length=size + 1)
            if not decoder.eof or decoder.unused_data:
                raise ValueError("Incomplete PBZX chunk")
        if len(data) != size:
            raise ValueError("Incorrect PBZX chunk length")
        limit -= size
        yield data


class _Reader:
    def __init__(self, chunks: Iterator[bytes]):
        self.chunks = chunks
        self.buf = memoryview(b"")

    def read(self, n: int, *, discard: bool = False) -> bytes:
        parts = []
        while n:
            if not self.buf:
                chunk = next(self.chunks, None)
                if chunk is None:
                    raise ValueError("Truncated cpio payload")
                self.buf = memoryview(chunk)
            part = self.buf[:n]
            self.buf = self.buf[len(part) :]
            n -= len(part)
            if not discard:
                parts.append(part)
        return b"".join(parts)

    def entries(self) -> Iterator[tuple[str, int, int]]:
        for _ in range(1_000_000):
            header = self.read(76)
            if not header.startswith(b"070707") or header.strip(b"01234567"):
                raise ValueError("Expected portable ASCII cpio header")
            mode = int(header[18:24], 8)
            length = int(header[59:65], 8)
            size = int(header[65:76], 8)
            if not 1 <= length <= 4096:
                raise ValueError("Invalid cpio name length")
            raw = self.read(length)
            if raw[-1] or b"\0" in raw[:-1]:
                raise ValueError("Invalid cpio name")
            path = PurePosixPath(os.fsdecode(raw[:-1]))
            if path.is_absolute() or ".." in path.parts:
                raise ValueError("Unsafe cpio path")
            if str(path) == "TRAILER!!!":
                return
            yield str(path), mode, size
        raise ValueError("Too many cpio entries")


def _payload(stream: BinaryIO, length: int, dest: Path) -> None:
    reader = _Reader(_chunks(stream, length, 2 * 1024 * _MIB))
    seen: set[str] = set()
    remaining = 128 * _MIB
    for name, mode, size in reader.entries():
        if stat.S_ISDIR(mode) or not (name == _FRAMEWORK + "Resources/Info.plist" or name.startswith(_PREFIXES)):
            reader.read(size, discard=True)
            continue
        if not stat.S_ISREG(mode) or name in seen or size > remaining or len(seen) >= 16384:
            raise ValueError(f"Invalid or duplicate CoreSimulator resource: {name}")
        seen.add(name)
        remaining -= size
        path = dest / name
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("xb") as output:
            output.write(reader.read(size))
        path.chmod(0o555 if mode & 0o111 else 0o444)
    if not seen:
        raise ValueError("Missing CoreSimulator resources in Xcode package")


def _unpack(stream: BinaryIO, dest: Path) -> None:
    name, length = _member(stream, {"Content", "Payload"})
    if name == "Payload":
        _payload(stream, length, dest)
        return
    reader = _Reader(_chunks(stream, length, 64 * 1024 * _MIB))
    for path, mode, size in reader.entries():
        if path != _PACKAGE:
            reader.read(size, discard=True)
            continue
        if not stat.S_ISREG(mode) or not 0 < size <= 512 * _MIB:
            raise ValueError("Invalid XcodeSystemResources.pkg")
        with tempfile.TemporaryFile(dir=dest.parent) as package:
            while size:
                count = min(size, _MIB)
                package.write(reader.read(count))
                size -= count
            package.seek(0)
            _, length = _member(package, {"Payload"})
            _payload(package, length, dest)
        return
    raise ValueError("XcodeSystemResources.pkg not found in Xcode archive")


def extract(source: Path, dest: Path) -> None:
    """Create a private subtree in the caller's unpublished runtime staging directory."""
    dest.mkdir(mode=0o700)
    try:
        with source.open("rb") as stream:
            _unpack(stream, dest)
    except (ET.ParseError, zlib.error, lzma.LZMAError) as exc:
        shutil.rmtree(dest)
        raise ValueError("Malformed compressed Xcode archive") from exc
    except BaseException:
        shutil.rmtree(dest)
        raise
