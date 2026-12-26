"""Offline signature inventory checks using the preparation image's distro dependency."""

import importlib
import multiprocessing
import os
import signal
import struct
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures.process import BrokenProcessPool
from pathlib import Path
from unittest import mock

CPU_X86_64 = 0x01000007
THIN = struct.pack("<8I", 0xFEEDFACF, CPU_X86_64, 3, 2, 0, 0, 0, 0)
FAT = struct.pack(">7I", 0xCAFEBABE, 1, CPU_X86_64, 3, 4096, len(THIN), 12).ljust(4096, b"\0") + THIN


class InventoryTests(unittest.TestCase):
    def test_inventory_with_system_python(self):
        python = Path("/usr/bin/python3")
        if (
            not python.exists()
            or subprocess.run([python, "-I", "-B", "-c", "import cryptography"], capture_output=True).returncode
        ):
            self.skipTest("system python3-cryptography unavailable")
        subprocess.run([python, "-I", "-B", __file__], check=True, timeout=60)


def kill_worker(*args):
    if multiprocessing.parent_process() is None:
        raise AssertionError("expected a worker process")
    os.kill(os.getpid(), signal.SIGKILL)


def load_tests(loader, tests, pattern):
    # The uv environment intentionally carries no cryptography binding.
    return loader.loadTestsFromTestCase(Inventory if __name__ == "__main__" else InventoryTests)


class Inventory(unittest.TestCase):
    def setUp(self):
        self.catalog = importlib.import_module("xsim_catalog.signature_catalog")
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.enterContext(mock.patch.object(self.catalog, "check_dependencies"))
        self.enterContext(mock.patch.object(self.catalog.v, "ROOT_SHA256", self.catalog.sha(b"test")))
        self.enterContext(mock.patch.object(self.catalog, "PROBE_BATCH", 1))
        self.count = self.catalog.worker_count
        self.workers = self.enterContext(mock.patch.object(self.catalog, "worker_count", return_value=2))

    def rows(self):
        return [row for row, _ in self.catalog.records(self.root, b"test", "x86_64")]

    def test_limits(self):
        with (
            mock.patch.object(os, "sched_getaffinity", return_value=set(range(32))),
            mock.patch.object(Path, "read_text", side_effect=["0::/group", "max 100000", "200000 100000"]),
        ):
            self.assertEqual(self.count(), 2)
        for available in (1, 2, 32):
            with (
                mock.patch.object(os, "sched_getaffinity", return_value=set(range(available))),
                mock.patch.object(Path, "read_text", side_effect=["0::/", "max 100000"]),
            ):
                self.assertEqual(self.count(), min(available, 8))

    def test_order_and_verdicts(self):
        files = {"unsigned": THIN, "truncated": THIN[:16], "fat": FAT, "tampered": FAT[:-1], "A/app": THIN}
        (self.root / "A").mkdir()
        for name, data in files.items():
            (self.root / name).write_bytes(data)
        (self.root / "short").write_bytes(THIN[:15])
        (self.root / "link").symlink_to("fat")
        (self.root / "dir").symlink_to("A")
        alias = self.root / "Z.app"
        alias.mkdir()
        (alias / "alias").hardlink_to(self.root / "fat")
        (alias / "Info.plist").symlink_to(self.root.parent)
        expected = []
        for name in ("fat", "tampered", "truncated", "unsigned", "A/app"):
            data = files[name]
            verdict = self.catalog.verify(data, b"test")
            self.assertNotEqual(verdict["verdict"], "ACCEPT")
            expected.append(dict(path=name, image_sha256=self.catalog.sha(data), file_size=len(data), **verdict))
        for count in (1, 2, 8):
            self.workers.return_value = count
            self.assertEqual(self.rows(), expected)

    def test_failed_reads(self):
        (self.root / "bad").write_bytes(THIN)
        with (
            mock.patch.object(os, "open", side_effect=PermissionError("permission denied")),
            self.assertRaisesRegex(ValueError, "Cannot inventory bad: permission denied"),
        ):
            self.rows()
        with (
            mock.patch.object(self.catalog, "read_regular", side_effect=OSError("I/O error")),
            self.assertRaisesRegex(ValueError, "Cannot inventory bad: I/O error"),
        ):
            self.rows()

    def test_failure_order(self):
        path = self.root / "first"
        path.write_bytes(THIN)

        def denied(root):
            yield str(path)
            raise PermissionError("later directory")

        with (
            mock.patch.object(self.catalog, "regular_files", denied),
            mock.patch.object(self.catalog, "read_regular", side_effect=OSError("earlier read")),
            self.assertRaisesRegex(ValueError, "Cannot inventory first: earlier read"),
        ):
            self.rows()
        with (
            mock.patch.object(self.catalog, "regular_files", denied),
            self.assertRaisesRegex(PermissionError, "later directory"),
        ):
            self.rows()

    def test_short_reads(self):
        path = self.root / "fat"
        path.write_bytes(FAT)
        read = os.read
        with mock.patch.object(os, "read", lambda fd, size: read(fd, min(7, size))):
            self.assertTrue(self.catalog.executable(path))

    def test_worker_failure(self):
        (self.root / "first").write_bytes(b"data")
        (self.root / "second").write_bytes(THIN)
        with (
            mock.patch.object(self.catalog, "verify", side_effect=RuntimeError("worker error")),
            self.assertRaisesRegex(RuntimeError, "worker error"),
        ):
            self.rows()
        with mock.patch.object(self.catalog, "verify", kill_worker), self.assertRaises(BrokenProcessPool):
            self.rows()

    def test_serial_fallback(self):
        (self.root / "file").write_bytes(THIN)
        with (
            mock.patch.object(self.catalog, "ProcessPoolExecutor", side_effect=OSError("no shared memory")),
            mock.patch.object(sys, "stderr") as stderr,
        ):
            self.assertEqual(len(self.rows()), 1)
            self.assertIn("no shared memory", str(stderr.write.call_args_list))

    def test_large_image(self):
        with (self.root / "huge").open("wb") as stream:
            stream.write(THIN)
            stream.truncate(512 * 1024 * 1024 + 1)
        with self.assertRaisesRegex(ValueError, "Cannot inventory huge: unsupported file type or size"):
            self.rows()


if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    unittest.main(verbosity=2)
