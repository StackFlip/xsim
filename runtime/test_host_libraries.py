"""The image's kernel, platform and pthread libraries in the shared library cache of a simulator."""

import os
import struct
import tempfile
import unittest
from pathlib import Path
from typing import Any

from runtime import in_container_boot_readiness as readiness
from runtime import prepare_runtime

KERNEL, PLATFORM, PTHREAD = prepare_runtime.HOST_LIBRARIES
NEW_SIM_KERNEL = b"..._xsim_libc_functions_install..."


def library(number: int, extra: bytes = b"") -> bytes:
    """Return the start of a library whose UUID is `number` repeated."""
    return bytes(40) + struct.pack("<2I", 0x1B, 24) + bytes([number] * 16) + extra


def universal(x86_64: bytes, arm64: bytes) -> bytes:
    """Return a library with two architectures, as in an image that runs arm64 iOS on an x86_64 computer."""
    header = struct.pack(">2I", 0xCAFEBABE, 2)
    for index, cpu in enumerate((0x01000007, 0x0100000C), start=1):
        header += struct.pack(">5I", cpu, 3, index * 0x10000, 0x10000, 12)
    return header.ljust(0x10000, b"\0") + x86_64.ljust(0x10000, b"\0") + arm64


class StageHostLibrariesTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.prefix = self.root / "prefix"
        self.records = self.prefix / "private/var/db/dyld/sim-cache"
        self.copy = self.prefix / "usr/lib/system/libsystem_kernel.dylib"
        self.libraries = self.root / "system"
        self.libraries.mkdir()
        self.sim_kernel = self.root / "libsystem_sim_kernel.dylib"
        self.sim_kernel.write_bytes(NEW_SIM_KERNEL)
        self.cached = {}
        for number, path in enumerate(prepare_runtime.HOST_LIBRARIES, start=1):
            (self.libraries / Path(path).name).write_bytes(library(number, b"__libc_record\0\0\0"))
            self.cached[path] = {"inode": 255 + number, "mtime": 16, "uuid": bytes([number] * 16).hex()}

    def stage(self, cached: dict[str, Any]) -> bool:
        return readiness.stage_host_libraries(self.prefix, self.sim_kernel, cached, self.libraries)

    def test_records_how_the_cache_names_the_same_libraries(self) -> None:
        for _ in range(2):  # A restart uses the same prefix.
            self.assertTrue(self.stage(self.cached))
            links = {path.name: os.readlink(path) for path in self.records.iterdir()}
            names = [Path(path).name for path in (KERNEL, PLATFORM, PTHREAD)]
            self.assertEqual(links, dict(zip(names, ("0x100,0x10", "0x101,0x10", "0x102,0x10"), strict=True)))
            self.assertFalse(self.copy.exists())

    def test_one_other_library_in_the_image_removes_all_records(self) -> None:
        self.assertTrue(self.stage(self.cached))
        (self.libraries / "libsystem_pthread.dylib").write_bytes(library(9))
        self.assertFalse(self.stage(self.cached))
        self.assertFalse(self.records.exists())

    def test_finds_the_cached_library_in_a_universal_one(self) -> None:
        for number, path in enumerate(prepare_runtime.HOST_LIBRARIES, start=1):
            (self.libraries / Path(path).name).write_bytes(universal(library(9), library(number)))
        self.assertTrue(self.stage(self.cached))
        (self.libraries / "libsystem_pthread.dylib").write_bytes(universal(library(9), library(8)))
        self.assertFalse(self.stage(self.cached))

    def test_a_cache_with_stand_ins_has_no_records(self) -> None:
        self.assertFalse(self.stage({}))
        self.assertFalse(self.records.exists())

    def test_an_older_runtime_gets_a_kernel_library_that_interposes(self) -> None:
        self.sim_kernel.write_bytes(b"older")
        self.assertFalse(self.stage(self.cached))
        self.assertEqual(self.copy.read_bytes(), library(1, b"__interpose\0\0\0\0\0"))
        self.assertFalse(self.records.exists())
        # After a refresh the copy must go, and an older image has nothing to rename.
        self.sim_kernel.write_bytes(NEW_SIM_KERNEL)
        self.assertTrue(self.stage(self.cached))
        self.assertFalse(self.copy.exists())
        self.sim_kernel.write_bytes(b"older")
        (self.libraries / "libsystem_kernel.dylib").write_bytes(library(1, b"__interpose\0\0\0\0\0"))
        self.assertFalse(self.stage(self.cached))
        self.assertFalse(self.copy.exists())


class CachedHostLibrariesTests(unittest.TestCase):
    START = 0x7FF800000000

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        # Two libraries are in the first file, the third one in the second file.
        files = [bytearray(0x4000), bytearray(0x4000)]
        for index, data in enumerate(files):
            data[:15] = b"dyld_v1  x86_64"
            struct.pack_into("<2I", data, 16, 0x200, 1)
            struct.pack_into("<QQQII", data, 0x200, self.START + index * 0x100000, 0x3000, 0x1000, 5, 5)
        struct.pack_into("<2I", files[0], 0x1C0, 0x300, 3)
        for index, path in enumerate(prepare_runtime.HOST_LIBRARIES):
            file, place = divmod(index, 2)
            address = self.START + file * 0x100000 + place * 0x1000
            struct.pack_into(
                "<QQQII", files[0], 0x300 + index * 32, address, 70 + index, 80 + index, 0x400 + index * 64, 0
            )
            name = path.encode() + b"\0"
            files[0][0x400 + index * 64 : 0x400 + index * 64 + len(name)] = name
            content = library(index + 1)
            offset = 0x1000 + place * 0x1000
            files[file][offset : offset + len(content)] = content
        names = prepare_runtime.DYLD_CACHES["x86_64"].files
        for name in names:
            (self.root / name).write_bytes(b"\0" * 24)
        for name, data in zip(names, files, strict=False):
            (self.root / name).write_bytes(data)
        self.uuids = {
            path: bytes([number] * 16).hex() for number, path in enumerate(prepare_runtime.HOST_LIBRARIES, start=1)
        }

    def test_finds_the_libraries_in_all_files_of_the_cache(self) -> None:
        found = prepare_runtime.cached_host_libraries(self.root, "x86_64", self.uuids)
        self.assertEqual(found[KERNEL], {"inode": 80, "mtime": 70, "uuid": "01" * 16})
        self.assertEqual(found[PTHREAD], {"inode": 82, "mtime": 72, "uuid": "03" * 16})

    def test_a_cache_of_another_image_has_none(self) -> None:
        self.assertEqual(
            prepare_runtime.cached_host_libraries(self.root, "x86_64", {**self.uuids, PLATFORM: "ff" * 16}), {}
        )
        self.assertEqual(prepare_runtime.cached_host_libraries(self.root, "x86_64", {"/usr/lib/none": "01"}), {})
        self.assertEqual(prepare_runtime.cached_host_libraries(self.root, "x86_64", {}), {})

    def test_reads_the_libraries_of_the_image(self) -> None:
        system = self.root / "darling/usr/lib/system"
        system.mkdir(parents=True)
        for number, path in enumerate(prepare_runtime.HOST_LIBRARIES, start=1):
            (system / Path(path).name).write_bytes(library(number))
        self.assertEqual(prepare_runtime.image_host_libraries(self.root / "darling", "x86_64"), self.uuids)
        for number, path in enumerate(prepare_runtime.HOST_LIBRARIES, start=1):
            (system / Path(path).name).write_bytes(universal(library(9), library(number)))
        self.assertEqual(prepare_runtime.image_host_libraries(self.root / "darling", "arm64"), self.uuids)
        interposing = library(1, b"__interpose".ljust(16, b"\0") + b"__DATA".ljust(16, b"\0"))
        (system / "libsystem_kernel.dylib").write_bytes(universal(library(9), interposing))
        self.assertEqual(prepare_runtime.image_host_libraries(self.root / "darling", "arm64"), {})
        (system / "libsystem_kernel.dylib").write_bytes(bytes(100))
        with self.assertRaisesRegex(ValueError, "No UUID"):
            prepare_runtime.image_host_libraries(self.root / "darling", "x86_64")

    def test_interposing_kernel_uses_stand_ins_for_the_whole_set(self) -> None:
        system = self.root / "usr/lib/system"
        system.mkdir(parents=True)
        for number, path in enumerate(prepare_runtime.HOST_LIBRARIES, start=1):
            (system / Path(path).name).write_bytes(library(number))
        kernel = system / Path(KERNEL).name
        kernel.write_bytes(library(1, b"__interpose".ljust(16, b"\0") + b"__DATA".ljust(16, b"\0")))
        self.assertEqual(prepare_runtime.image_host_libraries(self.root, "x86_64"), {})
        script = prepare_runtime.dyld_cache_script("x86_64", darling_root=self.root)
        self.assertIn("XSIM_DYLD_STUB_LIBS_DIR=", script)

        kernel.write_bytes(library(1, b"__libc_record".ljust(16, b"\0") + b"__DATA".ljust(16, b"\0")))
        self.assertEqual(prepare_runtime.image_host_libraries(self.root, "x86_64"), self.uuids)
        script = prepare_runtime.dyld_cache_script("x86_64", darling_root=self.root)
        self.assertNotIn("XSIM_DYLD_STUB_LIBS_DIR", script)


if __name__ == "__main__":
    unittest.main()
