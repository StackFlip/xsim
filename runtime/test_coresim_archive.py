"""Synthetic XAR/PBZX/odc fixtures. No SDK, Apple archive or installation required."""

import lzma
import struct
import tempfile
import unittest
import zlib
from pathlib import Path

from runtime import coresim_archive as archive

INFO = "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Info.plist"
PACKAGE = "Xcode.app/Contents/Resources/Packages/XcodeSystemResources.pkg"


def record(name: str, data: bytes = b"", mode: int = 0o100644) -> bytes:
    path = name.encode() + b"\0"
    return f"070707{0:012o}{mode:06o}{0:024o}{0:011o}{len(path):06o}{len(data):011o}".encode() + path + data


def xar(member: str, entries: bytes) -> bytes:
    data = entries + record("TRAILER!!!")
    chunks = bytearray(b"pbzx" + struct.pack(">Q", 1 << 24))
    for part in (data[:35], data[35:]):
        packed = lzma.compress(part) if len(part) > 35 else part
        chunks.extend(struct.pack(">QQ", len(part), len(packed)) + packed)
    xml = (
        f"<xar><toc><file><name>{member}</name><data><offset>0</offset><length>{len(chunks)}</length>"
        f'<encoding style="application/octet-stream"/></data></file></toc></xar>'
    ).encode()
    compressed = zlib.compress(xml)
    return struct.pack(">4sHHQQI", b"xar!", 28, 1, len(compressed), len(xml), 0) + compressed + chunks


class ArchiveTests(unittest.TestCase):
    def setUp(self) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.source = root / "input"
        self.dest = root / "output"

    def test_refuses_unsafe_ambiguous_or_incomplete_payloads(self) -> None:
        valid = record(INFO, b"data")
        for source in (
            xar("Payload", record("../escape", b"bad")),
            xar("Payload", record(INFO, b"target", 0o120777)),
            xar("Payload", valid * 2),
            xar("Payload", valid)[:-1],
            xar("Content", record("unrelated.pkg", b"bad")),
            xar("Content", record(PACKAGE, b"bad")),
            b"xar!short",
        ):
            self.source.write_bytes(source)
            with self.assertRaises(ValueError):
                archive.extract(self.source, self.dest)
            self.assertFalse(self.dest.exists())
            self.assertFalse((self.dest.parent / "escape").exists())

    def test_nested_or_direct_package_keeps_only_requested_files(self) -> None:
        pkg = xar("Payload", record("./" + INFO, b"data") + record("Scripts/postinstall", b"skip"))
        for raw in (pkg, xar("Content", record("./" + PACKAGE, pkg))):
            self.source.write_bytes(raw)
            dest = self.dest / str(len(raw))
            self.dest.mkdir(exist_ok=True)
            archive.extract(self.source, dest)
            self.assertEqual((dest / INFO).read_bytes(), b"data")
            self.assertFalse((dest / "Scripts").exists())
            self.assertEqual(self.source.read_bytes(), raw)
            with self.assertRaises(FileExistsError):
                archive.extract(self.source, dest)
