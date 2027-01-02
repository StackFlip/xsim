"""Offline unit tests and zero-lab-path audit for StackFlip XSim runtime tooling."""

from __future__ import annotations

import argparse
import ast
import contextlib
import ctypes
import errno
import hashlib
import io
import json
import os
import plistlib
import re
import resource
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import zlib
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from io import BytesIO, StringIO
from pathlib import Path
from unittest import mock

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import (  # noqa: E402
    adhoc_codesign,
    bench_lavapipe_ci,
    bench_stage_b_fps,
    boot_session,
    common,
    frame_receiver,
    in_container_boot,
    in_container_boot_readiness,
    prepare_runtime,
    profile_boot_timeline,
    xctest_runner,
)
from runtime.device_types import PROFILES, write_device_types  # noqa: E402

BANNED_HOST_TOKENS = (
    "/home/" + "sal",
    "/mnt/" + "DATA",
    "xsim-" + "linux",
)


def _make_trampoline_macho(tramp_uuid: bytes) -> bytes:
    """Construct minimal valid x86_64 Mach-O containing LC_UUID + __TEXT LC_SEGMENT_64 at 0x100000000."""
    # File offsets: 0..4096 headers, 4096..12288 mapped at 0x100000000..0x100002000
    text_seg = struct.pack(
        "<II16s4Q4I",
        0x19,  # LC_SEGMENT_64
        72,
        b"__TEXT".ljust(16, b"\x00"),
        0x100000000,
        0x3000,
        0,
        0x3000,
        5,
        5,
        0,
        0,
    )
    uuid_cmd = struct.pack("<II", 0x1B, 24) + tramp_uuid
    cmds = text_seg + uuid_cmd
    hdr = struct.pack("<8I", 0xFEEDFACF, 0x01000007, 3, 2, 2, len(cmds), 0, 0)
    buf = bytearray(0x3000)
    buf[: len(hdr)] = hdr
    buf[len(hdr) : len(hdr) + len(cmds)] = cmds
    buf[0x169A : 0x169A + 8] = prepare_runtime.TRAMPOLINE_CALLSITES["x86_64"].special_bytes
    buf[0x16EA : 0x16EA + 8] = prepare_runtime.TRAMPOLINE_CALLSITES["x86_64"].spawn_bytes
    return bytes(buf)


def _make_test_catalog(src_dir: Path) -> tuple[str, str]:
    slot5 = struct.pack(">II", prepare_runtime.SLOT5_MAGIC, 16) + b"slot5abc"
    ent_body = slot5
    stub_sha = "1" * 64
    ent_bytes = prepare_runtime.ENTITLEMENTS_MAGIC + stub_sha.encode("ascii") + b"\n" + ent_body
    off = len(prepare_runtime.ENTITLEMENTS_MAGIC) + 65
    ent_sha = hashlib.sha256(ent_bytes).hexdigest()
    slot5_sha = hashlib.sha256(slot5).hexdigest()
    fields = [
        "a" * 64,
        "b" * 64,
        "4096",
        "0",
        "4096",
        "2048",
        "c" * 40,
        "com.example.App",
        "-",
        "d" * 64,
        "e" * 64,
        "f" * 64,
        str(off),
        str(len(slot5)),
        slot5_sha,
        "0",
        "0",
        "-",
        "0",
        "0",
        "-",
        "0",
        "0",
        "-",
    ]
    tsv = f"XSIM_CATALOG_V2\t{stub_sha}\t{ent_sha}\n" + "\t".join(fields) + "\n"
    (src_dir / "entitlements.bin").write_bytes(ent_bytes)
    (src_dir / "server.v2.tsv").write_text(tsv)
    return hashlib.sha256(tsv.encode()).hexdigest(), ent_sha


class RuntimeIndexTests(unittest.TestCase):
    def setUp(self) -> None:
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.rr = self.base / "RuntimeRoot"
        self.rr.mkdir()
        self.tsv = self.base / "server.v2.tsv"
        self.tsv.write_text(f"XSIM_CATALOG_V2\t{'a' * 64}\t{'b' * 64}\n")
        self.ino = self.base / "ino-index.bin"
        self.ro = self.base / "ro-hash-index.bin"

    def add_row(self, data: bytes, offset: int, size: int, *, wrong_slice: bool = False) -> None:
        img = hashlib.sha256(data).hexdigest()
        digest = "0" * 64 if wrong_slice else hashlib.sha256(data[offset : offset + size]).hexdigest()
        with self.tsv.open("a") as fh:
            fh.write(f"{img}\t{digest}\t{len(data)}\t{offset}\t{size}\t0\n")

    def test_single_pass_overlapping_and_empty_slices(self) -> None:
        data = bytes(range(256)) * 2400
        chunk = 256 * 1024
        spans = [(0, len(data)), (chunk - 5, 22), (10, 2 * chunk), (0, 1), (len(data), 0), (10, 2 * chunk)]
        path = self.rr / "fat"
        stream = BytesIO(data)
        with (
            mock.patch.object(Path, "open", return_value=stream) as opened,
            mock.patch.object(stream, "seek", side_effect=AssertionError("second pass")),
            mock.patch.object(stream, "read", wraps=stream.read) as read,
        ):
            image, slices = prepare_runtime._hash_file_full_and_slices(path, spans, file_size=len(data))
        opened.assert_called_once_with("rb")
        self.assertTrue(read.called)
        for call in read.call_args_list:
            self.assertEqual(call.args, (chunk,))
        self.assertEqual(image, hashlib.sha256(data).digest())
        self.assertEqual(slices, {(o, n): hashlib.sha256(data[o : o + n]).digest() for o, n in spans})
        path.write_bytes(b"")
        empty = hashlib.sha256(b"").digest()
        self.assertEqual(prepare_runtime._hash_file_full_and_slice(path, 0, 0, file_size=0), (empty, empty))

    def test_slice_bounds_and_truncation(self) -> None:
        path = self.rr / "fat"
        path.write_bytes(b"abcd")
        for off, size in ((-1, 1), (2, -1), (5, 0), (2, 3)):
            with self.subTest(off=off, size=size), self.assertRaises((ValueError, OSError)):
                prepare_runtime._hash_file_full_and_slice(path, off, size, file_size=4)
        for off, size in ((0, 5), (1, 1), (2, 3)):
            with self.subTest(off=off, size=size), self.assertRaisesRegex(OSError, "Unexpected EOF"):
                prepare_runtime._hash_file_full_and_slice(path, off, size, file_size=5)

    def test_fused_matches_standalone_and_reads_each_candidate_once(self) -> None:
        folder = self.rr / "usr/bin"
        folder.mkdir(parents=True)
        thin = _make_trampoline_macho(b"a" * 16)
        fat = struct.pack(">7I", 0xCAFEBABE, 1, 0x01000007, 3, 4096, len(thin), 12).ljust(4096, b"\0") + thin
        other = b"x" * len(fat)
        (folder / "thin").write_bytes(thin)
        (folder / "fat").write_bytes(fat)
        (folder / "other").write_bytes(other)
        (folder / "ignored").write_bytes(b"short")
        (self.rr / "alias").symlink_to("usr/bin")
        (self.rr / "link").symlink_to("usr/bin/fat")
        (self.rr / "hard").hardlink_to(folder / "fat")
        self.add_row(thin, 0, len(thin))
        self.add_row(fat, 0, 8)
        self.add_row(other, 7, 200)
        self.add_row(fat, 4096, len(thin))
        expected_ino = prepare_runtime.build_runtime_ino_index(self.rr, self.ino)
        expected_ro = prepare_runtime.build_ro_hash_index(self.rr, self.tsv, self.ro)
        expected = self.ino.read_bytes(), self.ro.read_bytes()
        self.assertEqual(expected_ino["entry_count"], 10)
        self.assertEqual(expected_ro["record_count"], 4)
        rows = list(struct.iter_unpack("<QqqqqqQQ32s32s", expected[1][64:]))
        self.assertCountEqual([r[6:8] for r in rows], [(0, len(thin)), (7, 200), (4096, len(thin)), (4096, len(thin))])
        with (
            mock.patch.object(os, "scandir", wraps=os.scandir) as scan,
            mock.patch.object(Path, "open", autospec=True, side_effect=Path.open) as opened,
        ):
            info = prepare_runtime.build_runtime_indexes(
                self.rr, self.tsv, self.ino, self.ro, force=True, max_workers=2
            )
        self.assertEqual(scan.call_count, 3)
        candidates = [c.args[0] for c in opened.call_args_list if c.args[0].is_relative_to(self.rr)]
        self.assertCountEqual([p.stat().st_ino for p in candidates], list({r[0] for r in rows}))
        self.assertEqual(info, (expected_ino, expected_ro))
        self.assertEqual((self.ino.read_bytes(), self.ro.read_bytes()), expected)
        for path in (self.ino, self.ro):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o444)

    def test_mismatches_and_unrelated_invalid_slice(self) -> None:
        (self.rr / "exe").write_bytes(b"test")
        self.add_row(b"xxxx", 1, 2)
        self.add_row(b"yyyy", 0, 5)
        self.assertEqual(prepare_runtime.build_ro_hash_index(self.rr, self.tsv, self.ro)["record_count"], 0)
        self.add_row(b"test", 0, 4)
        self.add_row(b"test", 1, 2, wrong_slice=True)
        info = prepare_runtime.build_ro_hash_index(self.rr, self.tsv, self.ro, force=True)
        self.assertEqual(info["record_count"], 0)
        self.add_row(b"test", 2, 3)
        with self.assertRaises(OSError):
            prepare_runtime.build_runtime_indexes(self.rr, self.tsv, self.ino, self.ro, force=True)
        self.assertFalse(self.ino.exists())
        self.assertEqual(common.sha256_file(self.ro), info["sha256"])

    def test_parallel_hashes_are_bounded_and_deterministic(self) -> None:
        args = self.rr, self.tsv, self.ino, self.ro
        for i in range(40):
            data = bytes([i]) * 16
            (self.rr / str(i)).write_bytes(data)
            self.add_row(data, i % 8, 8)
        expected = prepare_runtime.build_runtime_indexes(*args, max_workers=1)
        original = self.ro.read_bytes()
        rendezvous = threading.Barrier(2, timeout=5)
        hash_file = prepare_runtime._hash_file_full_and_slices

        def hash_together(path: Path, spans: set[tuple[int, int]], *, file_size: int):
            rendezvous.wait()
            return hash_file(path, spans, file_size=file_size)

        with mock.patch.object(prepare_runtime, "_hash_file_full_and_slices", side_effect=hash_together):
            self.assertEqual(prepare_runtime.build_runtime_indexes(*args, max_workers=2, force=True), expected)
        self.assertEqual(self.ro.read_bytes(), original)
        with mock.patch.object(prepare_runtime, "ThreadPoolExecutor", wraps=ThreadPoolExecutor) as executor:
            self.assertEqual(prepare_runtime.build_runtime_indexes(*args, max_workers=32, force=True), expected)
        executor.assert_called_once_with(max_workers=8)

    def test_read_only_catalog_mode_restored_on_publish_error(self) -> None:
        catalog = self.base / "catalog"
        catalog.mkdir()
        catalog.chmod(0o555)
        self.addCleanup(catalog.chmod, 0o755)
        with (
            mock.patch.object(os, "replace", side_effect=OSError("publish failed")),
            self.assertRaisesRegex(OSError, "publish failed"),
        ):
            prepare_runtime.build_runtime_indexes(self.rr, self.tsv, self.ino, catalog / self.ro.name)
        self.assertEqual(stat.S_IMODE(catalog.stat().st_mode), 0o555)
        self.assertFalse((catalog / self.ro.name).exists())

    def test_cache_combinations_and_force(self) -> None:
        (self.rr / "exe").write_bytes(b"abcd")
        self.add_row(b"abcd", 0, 4)
        args = self.rr, self.tsv, self.ino, self.ro
        expected = prepare_runtime.build_runtime_indexes(*args)
        for ino_hit, ro_hit, force in (
            (True, True, False),
            (False, True, False),
            (True, False, False),
            (False, False, False),
            (True, True, True),
        ):
            if not ino_hit:
                self.ino.unlink()
            if not ro_hit:
                self.ro.unlink()
            with (
                self.subTest(ino_hit=ino_hit, ro_hit=ro_hit, force=force),
                mock.patch.object(os, "scandir", wraps=os.scandir) as scan,
                mock.patch.object(os, "replace", wraps=os.replace) as replace,
                mock.patch.object(
                    prepare_runtime, "_hash_file_full_and_slices", wraps=prepare_runtime._hash_file_full_and_slices
                ) as hash_file,
            ):
                self.assertEqual(prepare_runtime.build_runtime_indexes(*args, force=force), expected)
                self.assertEqual(scan.call_count, int(force or not (ino_hit and ro_hit)))
                self.assertEqual(hash_file.call_count, int(force or not ro_hit))
                writes = [path for path, hit in ((self.ino, ino_hit), (self.ro, ro_hit)) if force or not hit]
                self.assertCountEqual([call.args[1] for call in replace.call_args_list], writes)

    def test_cache_header_validation(self) -> None:
        args = self.rr, self.tsv, self.ino, self.ro
        prepare_runtime.build_runtime_indexes(*args)
        self.ino.chmod(0o644)
        self.ino.write_bytes(b"short")
        self.tsv.write_text(f"XSIM_CATALOG_V1\t{'c' * 64}\n")
        prepare_runtime.build_runtime_indexes(*args)
        self.assertEqual(self.ino.read_bytes()[:8], b"XSIMINO1")
        self.assertEqual(self.ro.read_bytes()[16:48], bytes.fromhex("c" * 64))
        self.tsv.write_text("bad header\n")
        with self.assertRaisesRegex(ValueError, "Invalid catalog"):
            prepare_runtime.build_runtime_indexes(*args)


def write_sysroot(root: Path, cpu: int) -> Path:
    library = root / "usr/lib/system/libxsim_kernel.dylib"
    library.parent.mkdir(parents=True, exist_ok=True)
    header = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 0, 0, 0, 0)
    library.write_bytes(header)
    (root / "usr/lib/libSystem.B.dylib").write_bytes(header)
    return library


class ParallelPreparationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.rr = self.base / "RuntimeRoot"
        self.bridges = self.base / "bridges"
        write_sysroot(self.base, 0x01000007)

    def test_reject_incomplete_catalog_before_publication(self) -> None:
        catalog = self.base / "input"
        catalog.mkdir()
        _make_test_catalog(catalog)
        tsv = catalog / "server.v2.tsv"
        header, row = tsv.read_text().splitlines()
        for data in (header, header + "\n" + row.replace("4096\t0\t4096", "4096\t1\t4096")):
            tsv.write_text(data + "\n")
            with self.assertRaises(ValueError):
                prepare_runtime.verify_and_install_catalog_v2(catalog, self.base / "published")
            self.assertFalse((self.base / "published").exists())

    def test_image_worker_no_engine_or_borrowed_cache(self) -> None:
        version = self.rr / "System/Library/CoreServices/SystemVersion.plist"
        version.parent.mkdir(parents=True)
        (self.rr / "sbin").mkdir()
        (self.rr / "sbin/launchd_sim").touch()
        (self.rr / "usr/lib/system").mkdir(parents=True)
        catalog = self.base / "input"
        catalog.mkdir()
        _make_test_catalog(catalog)
        for name in prepare_runtime.SIM_SYSTEM_LIBS:
            (self.base / name).touch()
        self.bridges.mkdir()
        (self.bridges / "libsystem_sim_kernel.dylib").touch()
        apple = self.enterContext(mock.patch.object(prepare_runtime, "verify_coresim_root", return_value={}))
        self.enterContext(mock.patch.object(prepare_runtime, "_build_bridges", return_value={}))
        self.enterContext(mock.patch.object(subprocess, "run", side_effect=AssertionError("unexpected command")))
        prepare = partial(
            prepare_runtime.prepare_runtime,
            out_dir=self.base,
            runtime_root=self.rr,
            catalog_dir=catalog,
            coresim_root=self.base,
            min_free_gib=1,
            worker=prepare_runtime.ImageInputs(
                "image-id", self.base, self.base, self.base / "power", self.base / "appctl"
            ),
        )
        version.write_bytes(plistlib.dumps({"ProductVersion": "26.4"}))
        with self.assertRaisesRegex(ValueError, "26.5"):
            prepare()
        version.write_bytes(plistlib.dumps({"ProductVersion": "26.5", "ProductBuildVersion": "fixture"}))
        with self.assertRaisesRegex(ValueError, "launchd_sim"):
            prepare()
        self.assertFalse((self.base / "prepared-manifest.json").exists())
        launchd = b"test" * 1024
        (self.rr / "sbin/launchd_sim").write_bytes(launchd)
        table = catalog / "server.v2.tsv"
        digest = hashlib.sha256(launchd).hexdigest()
        table.write_text(table.read_text().replace("a" * 64, digest).replace("b" * 64, digest))
        receipt = prepare()
        self.assertEqual(receipt["image_id"], "image-id")
        self.assertIsNone(receipt["dyld_cache"])
        self.assertEqual(receipt["simulator_arch"], "x86_64")
        write_sysroot(self.base, 0x0100000C)
        self.assertEqual(prepare()["simulator_arch"], "arm64")
        # A cache of the other architecture would leave dyld_sim without any cache.
        cache = self.base / "x86-cache"
        cache.mkdir()
        for name in prepare_runtime.DYLD_CACHES["x86_64"].files:
            (cache / name).write_bytes(b"cache")
        with self.assertRaisesRegex(ValueError, "x86_64.*arm64"):
            prepare(dyld_cache_dir=cache)
        self.assertTrue((self.base / "overlay/usr/lib/system/libsystem_sim_kernel.dylib").is_file())
        self.assertTrue((self.base / "catalog/ro-hash-index.bin").is_file())
        self.assertFalse((self.base / "toolchain-cache").exists())
        # Without Xcode the simulator parts are xsim's own, so nothing of Apple's is looked for.
        apple.assert_called()
        apple.reset_mock()
        own = prepare(coresim_root=None)["coresim"]
        apple.assert_not_called()
        assert isinstance(own, dict)
        self.assertEqual(own["coresim_root"], str((self.base / "devices").resolve()))
        self.assertEqual((own["device_type_name"], own["coresimulator_version"]), ("iPhone 17e", ""))
        self.assertTrue((self.base / "devices" / str(own["device_profile_rel"])).is_file())
        self.assertFalse((self.base / "CoreSimulator").exists())

    def build_bridges(self, appctl: Path | None = None) -> dict[str, object]:
        return prepare_runtime._build_bridges(
            runtime_root=self.rr,
            sysroot_dir=self.base,
            sim_system_dir=self.base,
            bridges_dir=self.bridges,
            runtime_version="26.4",
            appctl=appctl,
        )

    def test_bridge_order_overlap_and_failure(self) -> None:
        self.bridges.mkdir()
        (self.bridges / "stale").touch()
        ready = threading.Event()

        def runtime_pair(**kwargs: object) -> dict[str, object]:
            self.assertFalse(kwargs["clean_dir"])
            self.assertFalse((self.bridges / "stale").exists())
            self.assertTrue(ready.wait(timeout=5))
            return {"libsystem_sim_kernel": {}, "XsimBootstrapSpawn": {}}

        def power(path: Path) -> dict[str, str]:
            self.assertEqual(path, self.bridges / "iokit-power-bridge")
            ready.set()
            return {"path": str(path)}

        self.enterContext(mock.patch.object(prepare_runtime, "build_per_runtime_bridges", side_effect=runtime_pair))
        self.enterContext(mock.patch.object(prepare_runtime, "compile_iokit_power_bridge", side_effect=power))
        for name in (
            "spawn_stdio",
            "audio_host",
            "a11y_host",
            "webinspector",
            "xcuitest",
            "net_proxy",
            "indigo_input",
            "sfb_listener",
            "screen_client",
            "input_client",
            "screen_server",
            "fast_fs",
        ):
            self.enterContext(mock.patch.object(prepare_runtime, f"compile_{name}_bridge", return_value={}))
        appctl = self.enterContext(mock.patch.object(prepare_runtime, "compile_appctl_bridge", return_value=None))
        keys = [
            "libsystem_sim_kernel",
            "XsimBootstrapSpawn",
            "iokit_power_bridge",
            "spawn_stdio_sim",
            "audio_host_sim",
            "a11y_host_sim",
            "webinspector_sim",
            "xcuitest_bridge",
            "net_proxy_sim",
            "indigo_input_bridge",
            "sfb_listener",
            "screen_client_sim",
            "input_client_sim",
            "screen_server",
            "fast_fs_sim",
        ]
        self.assertEqual(list(self.build_bridges()), keys)
        appctl.assert_called_once_with(self.bridges / "xsim-appctl", runtime_version="26.4", arch="x86_64")
        appctl.return_value = {"sha256": "ok"}
        self.assertEqual(list(self.build_bridges()), [*keys, "appctl"])
        appctl.side_effect = RuntimeError("compile failed")
        with self.assertRaisesRegex(RuntimeError, "compile failed"):
            self.build_bridges()

        # The preparation image has no Apple SDK, so it must use its own copy or fail.
        appctl.reset_mock(side_effect=True)
        with self.assertRaisesRegex(FileNotFoundError, "appctl"):
            self.build_bridges(appctl=self.base / "appctl")
        (self.base / "appctl").write_bytes(b"prebuilt")
        receipt = self.build_bridges(appctl=self.base / "appctl")["appctl"]
        installed = self.bridges / "xsim-appctl"
        self.assertEqual(installed.read_bytes(), b"prebuilt")
        self.assertEqual(receipt, {"path": str(installed), "sha256": hashlib.sha256(b"prebuilt").hexdigest()})
        self.assertTrue(installed.stat().st_mode & 0o100)
        # iOS names the program that copied by its file when an app wants to paste.
        self.assertTrue(installed.samefile(self.bridges / "CoreSimulator-Bridge"))
        appctl.assert_not_called()

    def test_bridges_follow_the_architecture_of_the_image(self) -> None:
        names = [name for name in dir(prepare_runtime) if re.fullmatch(r"compile_\w+_bridge", name)]
        guest = [name for name in names if name != "compile_iokit_power_bridge"]
        self.assertEqual(len(guest), 13)
        compilers = {
            name: self.enterContext(mock.patch.object(prepare_runtime, name, return_value={})) for name in names
        }
        pair = self.enterContext(mock.patch.object(prepare_runtime, "build_per_runtime_bridges"))
        pair.return_value = {}
        for arch, cpu in (("x86_64", 0x01000007), ("arm64", 0x0100000C)):
            write_sysroot(self.base, cpu)
            self.build_bridges()
            for call in (pair, *(compilers[name] for name in guest)):
                self.assertEqual(call.call_args.kwargs["arch"], arch)

        both = struct.pack(">2I", 0xCAFEBABE, 2)
        for cpu in (0x01000007, 0x0100000C):
            both += struct.pack(">5I", cpu, 0, 4096, 32, 12)
        (self.base / "usr/lib/libSystem.B.dylib").write_bytes(both)
        self.build_bridges()
        display = ("compile_sfb_listener_bridge", "compile_screen_server_bridge", "compile_indigo_input_bridge")
        for name in guest:
            expected = "x86_64" if name in display else "arm64"
            self.assertEqual(compilers[name].call_args.kwargs["arch"], expected, name)

    def test_display_programs_are_x86_64_wherever_darling_runs_it(self) -> None:
        """Apple's macOS frameworks, which sfb-listener loads, have x86_64 and arm64e slices only."""
        write_sysroot(self.base, 0x0100000C)
        library = self.base / "usr/lib/libSystem.B.dylib"
        thin = {cpu: struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 0, 0, 0, 0) for cpu in (0x01000007, 0x0100000C)}
        both = struct.pack(">2I", 0xCAFEBABE, 2)
        for cpu in thin:
            both += struct.pack(">5I", cpu, 0, 4096, 32, 12)
        for data, expected in ((thin[0x01000007], "x86_64"), (both, "x86_64"), (thin[0x0100000C], "arm64")):
            library.write_bytes(data)
            self.assertEqual(prepare_runtime.display_arch(self.base), expected)
        for bad in (b"", b"\x7fELF" + bytes(28), both[:20]):
            library.write_bytes(bad)
            with self.assertRaisesRegex(ValueError, "libSystem"):
                prepare_runtime.display_arch(self.base)

    def test_sysroot_architecture_is_never_guessed(self) -> None:
        library = write_sysroot(self.base, 0x0100000C)
        self.assertEqual(prepare_runtime.sysroot_arch(self.base), "arm64")
        both = struct.pack(">2I", 0xCAFEBABE, 2)
        for cpu in (0x01000007, 0x0100000C):
            both += struct.pack(">5I", cpu, 0, 4096, 32, 12)
        for bad in (both, struct.pack("<8I", 0xFEEDFACF, 7, 0, 6, 0, 0, 0, 0), b"", b"\x7fELF" + bytes(28)):
            library.write_bytes(bad)
            with self.assertRaisesRegex(ValueError, "libxsim_kernel"):
                prepare_runtime.sysroot_arch(self.base)
        library.unlink()
        with self.assertRaises(FileNotFoundError):
            prepare_runtime.sysroot_arch(self.base)

    def test_missing_simulator_sdk_is_reported(self) -> None:
        with (
            mock.patch.object(prepare_runtime, "resolve_ios_sim_sdk", return_value=None),
            mock.patch.object(sys, "stderr", new_callable=StringIO) as err,
        ):
            self.assertIsNone(prepare_runtime.compile_appctl_bridge(self.bridges / "xsim-appctl"))
        self.assertIn("XSIM_IOS_SDK", err.getvalue())

    def test_appctl_has_the_name_that_approvals_of_links_are_stored_under(self) -> None:
        name = "com.apple.CoreSimulator.CoreSimulatorBridge"
        self.assertEqual(prepare_runtime.APPCTL_IDENTIFIER, name)
        for key in ("application-identifier", "com.apple.application-identifier"):
            self.assertEqual(prepare_runtime.APPCTL_ENTITLEMENTS[key], name)
        source = (prepare_runtime.REPO_ROOT / "runtime/xsim_appctl.m").read_text()
        self.assertIn(f'own_name[] = "{name}"', source)

    def test_appctl_is_compiled_for_the_requested_architecture(self) -> None:
        def run(cmd: list[str], **_kwargs: object) -> None:
            Path(cmd[cmd.index("-o") + 1]).write_bytes(b"x")

        output = self.bridges / "xsim-appctl"
        for arch in ("x86_64", "arm64"):
            with (
                mock.patch.object(prepare_runtime, "resolve_ios_sim_sdk", return_value=self.base),
                mock.patch.object(prepare_runtime, "find_llvm_tool", return_value="tool"),
                mock.patch.object(prepare_runtime, "sign_macho_adhoc"),
                mock.patch.object(prepare_runtime.subprocess, "run", side_effect=run) as commands,
            ):
                prepare_runtime.compile_appctl_bridge(output, arch=arch)
                prepare_runtime.compile_appctl_bridge(output, headers=Path("/darling/MacOSX.sdk"), arch=arch)
            compile_cmd, link_cmd, own_cmd, _ = (call.args[0] for call in commands.call_args_list)
            self.assertIn(f"--target={arch}-apple-ios17.0-simulator", compile_cmd)
            self.assertEqual(compile_cmd[compile_cmd.index("-isysroot") + 1], str(self.base))
            self.assertEqual(own_cmd[own_cmd.index("-isysroot") + 1], "/darling/MacOSX.sdk")
            self.assertEqual(link_cmd[link_cmd.index("-arch") + 1], arch)
            # Linking must not depend on an SDK.
            self.assertNotIn("-syslibroot", link_cmd)
            self.assertEqual(sum(part.endswith(".tbd") for part in link_cmd), len(prepare_runtime.APPCTL_IMPORTS))
        with self.assertRaisesRegex(ValueError, "riscv64"):
            prepare_runtime.compile_appctl_bridge(output, arch="riscv64")

    def test_concurrent_compilers_stage_isolated_outputs_and_preserve_previous_file(self) -> None:
        self.bridges.mkdir()
        outputs = [self.bridges / "same.one", self.bridges / "same.two"]
        for path in outputs:
            path.write_bytes(b"previous")
        staged: set[Path] = set()
        both = threading.Barrier(2, timeout=5)

        def compile_cmd(argv: list[str], *, check: bool) -> None:
            out = Path(argv[argv.index("-o") + 1])
            out.write_bytes(b"compiled")
            if "-c" in argv:
                return
            staged.add(out.parent)
            both.wait()
            self.assertEqual((self.bridges / out.name).read_bytes(), b"previous")
            if out.name == "same.two":
                raise RuntimeError("link failed")

        with (
            mock.patch.object(prepare_runtime, "find_llvm_tool", return_value="fake"),
            mock.patch.object(subprocess, "run", side_effect=compile_cmd),
            ThreadPoolExecutor(max_workers=2) as pool,
        ):
            first, second = [pool.submit(prepare_runtime.compile_spawn_stdio_bridge, path) for path in outputs]
            self.assertEqual(first.result()["path"], str(outputs[0]))
            with self.assertRaisesRegex(RuntimeError, "link failed"):
                second.result()
        self.assertEqual(len(staged), 2)
        self.assertCountEqual(self.bridges.iterdir(), outputs)
        self.assertEqual(outputs[0].read_bytes(), b"compiled")
        self.assertEqual(stat.S_IMODE(outputs[0].stat().st_mode), 0o555)
        self.assertEqual(outputs[1].read_bytes(), b"previous")

    def test_dyld_build_overlaps_host_after_extraction_and_joins_before_manifest(self) -> None:
        version = self.rr / "System/Library/CoreServices/SystemVersion.plist"
        version.parent.mkdir(parents=True)
        version.write_bytes(plistlib.dumps({"ProductVersion": "26.4"}))
        (self.rr / "sbin").mkdir()
        (self.rr / "sbin/launchd_sim").touch()
        for name in prepare_runtime.DYLD_SIM_RESOURCES_FILES:
            (self.base / name).touch()
        out = self.base / "out"
        manifest = out / "prepared-manifest.json"
        extracted = threading.Event()
        started = threading.Event()
        host_done = threading.Event()
        indexing = threading.Event()

        def extract(*args: object) -> dict[str, str]:
            self.assertFalse(started.is_set())
            extracted.set()
            return {"sysroot": str(self.base), "sim_system": "sim", "image_id": "id"}

        def cache(**kwargs: object) -> dict[str, str]:
            self.assertTrue(extracted.is_set())
            self.assertEqual(kwargs["darling_root"], self.base)
            started.set()
            self.assertTrue(host_done.wait(timeout=5))
            self.assertFalse(manifest.exists())
            if kwargs["force"]:
                raise RuntimeError("dyld failed")
            return {"path": "cache"}

        def indexes(*args: object, **kwargs: object) -> tuple[dict, dict]:
            indexing.set()
            self.assertTrue(host_done.wait(timeout=5))
            return {}, {"sha256": "sha"}

        def overlay(**kwargs: object) -> dict[str, object]:
            self.assertTrue(indexing.wait(timeout=5))
            self.assertTrue(started.wait(timeout=5))
            host_done.set()
            return {}

        with (
            mock.patch.object(subprocess, "run", side_effect=AssertionError("unexpected command")),
            mock.patch.object(prepare_runtime, "check_disk_floor"),
            mock.patch.object(prepare_runtime, "verify_coresim_root", return_value={}),
            mock.patch.object(prepare_runtime, "extract_toolchain_from_image", side_effect=extract),
            mock.patch.object(prepare_runtime, "build_dyld_sim_shared_cache", side_effect=cache),
            mock.patch.object(prepare_runtime, "image_host_libraries", return_value={}),
            mock.patch.object(prepare_runtime, "_build_bridges", return_value={}),
            mock.patch.object(prepare_runtime, "verify_and_install_catalog_v2", return_value={"catalog_path": "tsv"}),
            mock.patch.object(prepare_runtime, "build_runtime_indexes", side_effect=indexes),
            mock.patch.object(prepare_runtime, "build_overlay", side_effect=overlay),
        ):
            prepare = partial(
                prepare_runtime.prepare_runtime,
                out_dir=out,
                runtime_root=self.rr,
                coresim_root=self.base,
                catalog_dir=self.base,
            )
            prepare(build_dyld_cache=True)
            self.assertEqual(json.loads(manifest.read_text())["dyld_cache"], {"path": "cache", "host_libraries": {}})
            manifest.unlink()
            for event in (started, extracted, host_done, indexing):
                event.clear()
            with self.assertRaisesRegex(RuntimeError, "dyld failed"):
                prepare(rebuild_dyld_cache=True)
            self.assertFalse(manifest.exists())


def _stress_stop_wait() -> None:
    main = threading.get_ident()

    def burst() -> None:
        for _ in range(64):
            signal.pthread_kill(main, signal.SIGTERM)
            signal.pthread_kill(main, signal.SIGINT)

    before = set(os.listdir("/proc/self/fd"))
    for _ in range(32):
        with in_container_boot._install_stop_handlers() as wait:
            sender = threading.Timer(0.001, burst)
            sender.start()
            try:
                start = time.monotonic()
                if not wait(5) or time.monotonic() - start >= 1:
                    raise AssertionError("shutdown wait did not wake promptly")
            finally:
                sender.join()
    if set(os.listdir("/proc/self/fd")) != before:
        raise AssertionError("shutdown wait leaked descriptors")


class RuntimeUnitTests(unittest.TestCase):
    def test_bridge_tool_prefers_versioned_llvm_and_respects_explicit_bin_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            for name in ("ld64.lld", "ld64.lld-21", "llvm-objdump"):
                tool = directory / name
                tool.touch(mode=0o755)
            with mock.patch.dict(os.environ, {"PATH": tmp, "XSIM_LLVM_BIN_DIR": tmp}):
                self.assertEqual(prepare_runtime.bridge_tool("ld64.lld"), str(directory / "ld64.lld-21"))
                self.assertEqual(prepare_runtime.bridge_tool("llvm-objdump"), str(directory / "llvm-objdump"))
                with self.assertRaises(FileNotFoundError):
                    prepare_runtime.bridge_tool("clang")

    """Offline tests covering preparation, frame protocol, boot staging, and hygiene."""

    def test_macho_trampoline_and_platform_rewrite(self) -> None:
        raw_uuid = bytes(range(16))
        tramp = _make_trampoline_macho(raw_uuid)
        macros, meta = prepare_runtime.extract_trampoline_macros(tramp)
        self.assertEqual(meta["x86_uuid"], raw_uuid.hex())
        self.assertEqual(len(macros), 3)
        self.assertIn("XSIM_TRAMPOLINE_UUID=", macros[0])

        # Fat Mach-O wrapper around same slice
        fat = struct.pack(">II5I", 0xCAFEBABE, 1, 0x01000007, 3, 4096, len(tramp), 12)
        fat_blob = fat.ljust(4096, b"\x00") + tramp
        macros_fat, _ = prepare_runtime.extract_trampoline_macros(fat_blob)
        self.assertEqual(macros_fat, macros)

        # The arm64 slice has its own callsites; a slice of the other architecture is not accepted.
        with self.assertRaises(ValueError):
            prepare_runtime.extract_trampoline_macros(tramp, "arm64")
        arm = bytearray(tramp)
        struct.pack_into("<I", arm, 4, 0x0100000C)
        arm[0x1858:0x1860] = bytes.fromhex("82008052b0000094")
        arm[0x189C:0x18A4] = bytes.fromhex("e40313aa8d000094")
        macros_arm, meta_arm = prepare_runtime.extract_trampoline_macros(bytes(arm), "arm64")
        self.assertEqual(meta_arm["arch"], "arm64")
        self.assertIn("-DXSIM_TRAMPOLINE_SPAWN_RETURN=0x18a4", macros_arm)
        self.assertIn("-DXSIM_TRAMPOLINE_SPECIAL_RETURN=0x1860", macros_arm)
        arm[0x18A0] ^= 0xFF
        with self.assertRaises(ValueError):
            prepare_runtime.extract_trampoline_macros(bytes(arm), "arm64")

        # Mutated callsite fails fast
        bad = bytearray(tramp)
        bad[0x16EA] ^= 0xFF
        with self.assertRaises(ValueError):
            prepare_runtime.extract_trampoline_macros(bytes(bad))

        with tempfile.TemporaryDirectory() as tmp:
            dylib = Path(tmp) / "lib.dylib"
            lc = struct.pack("<6I", 0x32, 24, 1, 0x0B0000, 0x0B0000, 0)
            hdr = struct.pack("<8I", 0xFEEDFACF, 0x01000007, 3, 6, 1, len(lc), 0, 0)
            dylib.write_bytes(hdr + lc + b"\x00" * 32)
            for cpu, supported in ((0x0100000C, True), (7, False)):
                other = Path(tmp) / f"{cpu:x}.dylib"
                other.write_bytes(struct.pack("<8I", 0xFEEDFACF, cpu, 3, 6, 1, len(lc), 0, 0) + lc + bytes(32))
                if supported:
                    common.set_macho_platform(other, 7)
                    self.assertEqual(struct.unpack_from("<6I", other.read_bytes(), 32)[2], 7)
                else:
                    with self.assertRaises(ValueError):
                        common.set_macho_platform(other, 7)
            common.set_macho_platform(dylib, 7)
            cmd, sz, plat, minos, sdk, _ = struct.unpack_from("<6I", dylib.read_bytes(), 32)
            self.assertEqual((cmd, sz, plat, minos, sdk), (0x32, 24, 7, 0x0D0000, 0x0D0000))

    def test_tbd_generation_and_catalog_v2_verification(self) -> None:
        sample = (
            "Exports trie:\n"
            "0x00001000  ___init_libsystem_sim_kernel\n"
            "0x00001100  _objc_msgSend_shim\n"
            "0x00001100  _objc_msgSend_shim\n"
        )
        tbd, names = prepare_runtime.build_sim_kernel_tbd(
            sample, "/Volumes/SystemRoot/ios-mount/usr/lib/system/libsystem_sim_kernel.dylib"
        )
        self.assertEqual(names, ["___init_libsystem_sim_kernel", "_objc_msgSend_shim"])
        self.assertIn("tbd-version: 4", tbd)
        self.assertIn("targets: [ x86_64-macos ]", tbd)
        arm_tbd, _ = prepare_runtime.build_sim_kernel_tbd(sample, "/a", "arm64")
        self.assertEqual(arm_tbd.count("arm64-macos"), 2)
        self.assertNotIn("x86_64", arm_tbd)

        with self.assertRaises(ValueError):
            prepare_runtime.build_sim_kernel_tbd("0x100 _other\n", "/a")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cat_in = root / "in"
            cat_out = root / "out"
            cat_in.mkdir()
            cat_sha, ent_sha = _make_test_catalog(cat_in)
            res = prepare_runtime.verify_and_install_catalog_v2(cat_in, cat_out)
            self.assertEqual(res["catalog_sha256"], cat_sha)
            self.assertEqual(res["entitlements_sha256"], ent_sha)
            self.assertEqual(res["record_count"], 1)
            self.assertEqual((cat_out / "server.v2.tsv").stat().st_mode & 0o777, 0o444)

            # Each generation has its own entitlement pack, even if its full digest is correct.
            table = cat_in / "server.v2.tsv"
            original = table.read_text()
            table.write_text(original.replace("1" * 64, "2" * 64, 1))
            with self.assertRaisesRegex(ValueError, "generation"):
                prepare_runtime.verify_and_install_catalog_v2(cat_in, root / "mismatched")
            self.assertFalse((root / "mismatched").exists())
            table.write_text(original)

            # Corrupt entitlements rejects cleanly
            (cat_in / "entitlements.bin").write_bytes(b"corrupt")
            with self.assertRaises(ValueError):
                prepare_runtime.verify_and_install_catalog_v2(cat_in, root / "bad_out")
            prepare_runtime.make_tree_writable_for_replace(cat_out)

    def test_build_overlay_structure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr = root / "RuntimeRoot"
            (rr / "Applications/SpringBoard.app").mkdir(parents=True)
            (rr / "System/Library").mkdir(parents=True)
            (rr / "usr/bin").mkdir(parents=True)
            (rr / "usr/lib/system/host").mkdir(parents=True)
            (rr / "usr/lib/system/libsystem_sim_kernel.dylib").write_bytes(b"orig")
            (rr / "usr/lib/system/libsystem_c.dylib").write_bytes(b"libc")

            sim_sys = root / "sim-system"
            sim_sys.mkdir()
            for name in prepare_runtime.SIM_SYSTEM_LIBS:
                (sim_sys / name).write_bytes(name.encode())

            bridges = root / "bridges"
            bridges.mkdir()
            (bridges / "libsystem_sim_kernel.dylib").write_bytes(b"bridge-sim-kernel")

            overlay = root / "overlay"
            info = prepare_runtime.build_overlay(
                runtime_root=rr,
                sim_system_dir=sim_sys,
                bridges_dir=bridges,
                overlay_dir=overlay,
            )
            self.assertTrue((overlay / "Applications").is_dir())
            self.assertFalse((overlay / "Applications").is_symlink())
            self.assertEqual(list((overlay / "Applications").iterdir()), [])
            self.assertEqual(
                (overlay / "usr/lib/system/host").readlink().as_posix(),
                "/Volumes/SystemRoot/ios-mount/usr/lib/system/host",
            )
            self.assertEqual(
                (overlay / "usr/lib/system/libsystem_c.dylib").readlink().as_posix(),
                "/Volumes/SystemRoot/ios-mount/usr/lib/system/libsystem_c.dylib",
            )
            self.assertFalse((overlay / "usr/lib/system/libsystem_sim_kernel.dylib").is_symlink())
            self.assertEqual(
                (overlay / "usr/lib/system/libsystem_sim_kernel.dylib").read_bytes(),
                b"bridge-sim-kernel",
            )
            sys_overrides = info["system_overrides"]
            assert isinstance(sys_overrides, dict)
            self.assertIn("libxsim_kernel.dylib", sys_overrides)

    def test_frame_receiver_classification_png_and_indigo(self) -> None:
        w, h, bpr = 32, 32, 32 * 4 + 16
        hdr_bytes = struct.pack(
            frame_receiver.XSIM_FRAME_HEADER_FMT,
            frame_receiver.XSIM_FRAME_MAGIC,
            frame_receiver.XSIM_FRAME_VERSION,
            frame_receiver.XSIM_FRAME_HEADER_SIZE,
            0,
            7,
            w,
            h,
            bpr,
            frame_receiver.XSIM_FRAME_BGRA,
            bpr * h,
        )
        hdr = frame_receiver.FrameHeader.unpack(hdr_bytes)
        self.assertEqual((hdr.sequence, hdr.width, hdr.height), (7, 32, 32))

        black = bytearray(bpr * h)
        self.assertEqual(
            frame_receiver.analyze_frame_pixels(
                black, w, h, bpr, frame_receiver.XSIM_FRAME_BGRA, sample_step=2
            ).classification,
            "black",
        )

        # Monochrome white logo on black
        logo = bytearray(black)
        for y in range(8, 24):
            for x in range(8, 24):
                off = y * bpr + x * 4
                logo[off : off + 4] = b"\xfa\xfa\xfa\xff"
        self.assertEqual(
            frame_receiver.analyze_frame_pixels(
                logo, w, h, bpr, frame_receiver.XSIM_FRAME_BGRA, sample_step=2
            ).classification,
            "boot_logo",
        )

        # Colorful Home Screen UI
        home = bytearray(black)
        for y in range(h):
            for x in range(w):
                off = y * bpr + x * 4
                home[off : off + 4] = bytes([(x * 8) & 0xFF, (y * 8) & 0xFF, 220, 255])  # BGRA -> red-heavy colorful
        metrics = frame_receiver.analyze_frame_pixels(home, w, h, bpr, frame_receiver.XSIM_FRAME_BGRA, sample_step=2)
        self.assertEqual(metrics.classification, "home_or_ui")

        # Verify pure-stdlib XSFR frames.shm Home-UI self-detection in in_container_boot.
        with tempfile.TemporaryDirectory() as tmp_shm:
            shm_file = Path(tmp_shm) / "frames.shm"
            self.assertFalse(in_container_boot._shm_has_home_ui(shm_file))
            cap = len(home)
            xsfr_hdr = struct.pack(
                frame_receiver.XSIM_FRAME_SHM_HEADER_FMT,
                frame_receiver.XSIM_FRAME_SHM_MAGIC,
                frame_receiver.XSIM_FRAME_SHM_VERSION,
                frame_receiver.XSIM_FRAME_SHM_HEADER_SIZE,
                3,
                cap,
                1,
                0,
                w,
                h,
                bpr,
                frame_receiver.XSIM_FRAME_BGRA,
                len(logo),
                0,
            )
            shm_file.write_bytes(xsfr_hdr + bytes(logo) + b"\x00" * (2 * cap))
            self.assertFalse(in_container_boot._shm_has_home_ui(shm_file))
            self.assertFalse(in_container_boot._shm_has_full_wallpaper(shm_file))
            shm_file.write_bytes(xsfr_hdr + bytes(home) + b"\x00" * (2 * cap))
            self.assertTrue(in_container_boot._shm_has_home_ui(shm_file))
            self.assertTrue(in_container_boot._shm_has_full_wallpaper(shm_file))
            # Sparse colorful strip (12.5% of frame, no full wallpaper) passes home_ui but not full_wallpaper.
            sparse_ui = bytearray(black)
            for y in range(4):
                for x in range(w):
                    off = y * bpr + x * 4
                    sparse_ui[off : off + 4] = bytes([0, 200, 220, 255])
            shm_file.write_bytes(xsfr_hdr + bytes(sparse_ui) + b"\x00" * (2 * cap))
            self.assertTrue(in_container_boot._shm_has_home_ui(shm_file))
            self.assertFalse(in_container_boot._shm_has_full_wallpaper(shm_file))

        png = frame_receiver.encode_png(bytes(home), w, h, bpr, frame_receiver.XSIM_FRAME_BGRA)
        self.assertTrue(png.startswith(b"\x89PNG\r\n\x1a\n"))
        # Verify IHDR width/height and un-swizzled first pixel RGB = (220, 0, 0)
        self.assertEqual(struct.unpack_from(">II", png, 16), (w, h))
        idat_pos = png.index(b"IDAT")
        idat_len = struct.unpack_from(">I", png, idat_pos - 4)[0]
        raw_scan = zlib.decompress(png[idat_pos + 4 : idat_pos + 4 + idat_len])
        self.assertEqual(raw_scan[0], 0)
        self.assertEqual(list(raw_scan[1:5]), [220, 0, 0, 255])

        pkt = frame_receiver.encode_input_packet(
            event_type=frame_receiver.XSIM_INPUT_BUTTON,
            sequence=1,
            code=frame_receiver.XSIM_BUTTON_HOME,
            state=frame_receiver.XSIM_INPUT_DOWN,
        )
        self.assertEqual(len(pkt), 48)
        magic, ver, sz, etype, seq, _, _, code, st = struct.unpack(frame_receiver.XSIM_INPUT_FMT, pkt)
        self.assertEqual((magic, ver, sz, etype, seq, code, st), (0x494D5358, 1, 48, 3, 1, 0, 1))

    def test_frame_receiver_shm_v2_ring_and_v1_inline(self) -> None:
        import socket as std_socket

        w, h, bpr = 16, 16, 16 * 4
        pixels = bytearray(bpr * h)
        for y in range(h):
            for x in range(w):
                off = y * bpr + x * 4
                pixels[off : off + 4] = bytes([(x * 16) & 0xFF, 40, 210, 255])
        raw_pixels = bytes(pixels)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sock_dir = root / "sock"
            sock_dir.mkdir()
            disp_sock = sock_dir / "display.sock"
            in_sock = sock_dir / "input.sock"
            shm_path = sock_dir / "frames.shm"
            out_dir = root / "out"

            srv = frame_receiver.FrameReceiverServer(
                display_socket=disp_sock,
                input_socket=in_sock,
                output_dir=out_dir,
            )
            encode = self.enterContext(mock.patch.object(frame_receiver, "encode_png", wraps=frame_receiver.encode_png))
            srv.start()
            try:
                slot_cap = 4096
                slot = 1
                ring = bytearray(frame_receiver.XSIM_FRAME_SHM_HEADER_SIZE + 3 * slot_cap)
                struct.pack_into(
                    frame_receiver.XSIM_FRAME_SHM_HEADER_FMT,
                    ring,
                    0,
                    frame_receiver.XSIM_FRAME_SHM_MAGIC,
                    frame_receiver.XSIM_FRAME_SHM_VERSION,
                    frame_receiver.XSIM_FRAME_SHM_HEADER_SIZE,
                    3,
                    slot_cap,
                    1,
                    slot,
                    w,
                    h,
                    bpr,
                    frame_receiver.XSIM_FRAME_BGRA,
                    len(raw_pixels),
                    0,
                )
                slot_off = frame_receiver.XSIM_FRAME_SHM_HEADER_SIZE + slot * slot_cap
                ring[slot_off : slot_off + len(raw_pixels)] = raw_pixels
                shm_path.write_bytes(bytes(ring))

                cli = std_socket.socket(std_socket.AF_UNIX, std_socket.SOCK_STREAM)
                cli.connect(str(disp_sock))
                try:
                    v2_flags = frame_receiver.XSIM_FRAME_FLAG_SHM_RING | (slot << 8)
                    hdr_v2 = struct.pack(
                        frame_receiver.XSIM_FRAME_HEADER_FMT,
                        frame_receiver.XSIM_FRAME_MAGIC,
                        frame_receiver.XSIM_FRAME_VERSION_SHM,
                        frame_receiver.XSIM_FRAME_HEADER_SIZE,
                        v2_flags,
                        1,
                        w,
                        h,
                        bpr,
                        frame_receiver.XSIM_FRAME_BGRA,
                        len(raw_pixels),
                    )
                    cli.sendall(hdr_v2)

                    hdr_v1 = struct.pack(
                        frame_receiver.XSIM_FRAME_HEADER_FMT,
                        frame_receiver.XSIM_FRAME_MAGIC,
                        frame_receiver.XSIM_FRAME_VERSION,
                        frame_receiver.XSIM_FRAME_HEADER_SIZE,
                        0,
                        2,
                        w,
                        h,
                        bpr,
                        frame_receiver.XSIM_FRAME_BGRA,
                        len(raw_pixels),
                    )
                    cli.sendall(hdr_v1 + raw_pixels)
                    second = srv.wait_for_new_frame(1, timeout=5.0)
                    self.assertIsNotNone(second)
                finally:
                    cli.close()
            finally:
                srv.stop()

            self.assertEqual(encode.call_count, 2)
            frames = out_dir / "frames"
            latest = (frames / "latest.png").read_bytes()
            self.assertEqual((frames / "frame-0001-seq1.png").read_bytes(), latest)
            self.assertEqual((frames / "frame-home-seq1.png").read_bytes(), latest)
            timeline = json.loads((out_dir / "frames-timeline.json").read_text())
            self.assertEqual(timeline["frame_count"], 2)
            self.assertEqual(timeline["shm_frames"], 1)
            self.assertEqual(timeline["inline_frames"], 1)
            self.assertEqual(
                timeline["frames"][0]["payload_sha256"],
                timeline["frames"][1]["payload_sha256"],
            )

    def test_compile_a11y_host_bridge(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "bridges/XsimA11yHostSim.dylib"
            for arch in ("x86_64", "arm64"):
                with self.subTest(arch=arch):
                    self._check_a11y_build(output, arch)
            with self.assertRaises(ValueError):
                prepare_runtime.compile_a11y_host_bridge(output, arch="invalid")

    def _check_a11y_build(self, output: Path, arch: str) -> None:
        def tool(args: list[str], *, check: bool) -> None:
            self.assertTrue(check)
            target = Path(args[args.index("-o") + 1])
            if args[0] == "clang-21":
                self.assertIn(f"--target={arch}-apple-ios26.4-simulator", args)
                self.assertIn(str(REPO_ROOT / "adapters/display/a11y_host_sim.c"), args)
                for flag in (
                    "-std=c11",
                    "-ffreestanding",
                    "-O2",
                    "-fPIC",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-fno-stack-protector",
                ):
                    self.assertIn(flag, args)
                self.assertNotIn("-fblocks", args)
            else:
                self.assertEqual(
                    args[:7], ["ld64.lld", "-arch", arch, "-platform_version", "ios-simulator", "26.4", "26.4"]
                )
                self.assertIn("-dylib", args)
                self.assertNotIn("-framework", args)
                self.assertEqual(
                    args[args.index("-install_name") + 1],
                    "/Volumes/SystemRoot/var/lib/xsim/prepared/bridges/XsimA11yHostSim.dylib",
                )
                stubs = [Path(arg) for arg in args if arg.endswith(".tbd")]
                self.assertEqual([p.name for p in stubs], ["libSystem.B.tbd"])
                stub = stubs[0].read_text()
                self.assertIn(f"targets: [ {arch}-ios-simulator ]", stub)
                self.assertIn("install-name: '/usr/lib/libSystem.B.dylib'", stub)
                for symbol in (
                    "__dyld_image_count",
                    "__dyld_get_image_header",
                    "__dyld_get_image_name",
                    "__dyld_get_shared_cache_range",
                    "_dyld_image_path_containing_address",
                    "_dlsym",
                    "_getprogname",
                    "_pthread_create",
                    "_pthread_cond_timedwait",
                    "_socket",
                    "_connect",
                    "_read",
                    "_write",
                    "___error",
                ):
                    self.assertIn(symbol, stub)
                for symbol in ("objc_", "CFRunLoop", "dispatch_", "UIKit", "Block_"):
                    self.assertNotIn(symbol, stub)
            target.write_bytes(b"fixture")

        with (
            mock.patch.object(prepare_runtime, "find_llvm_tool", side_effect=["clang-21", "ld64.lld"]),
            mock.patch.object(prepare_runtime.subprocess, "run", side_effect=tool) as run,
        ):
            info = prepare_runtime.compile_a11y_host_bridge(output, "26.4", arch=arch)
        self.assertEqual(run.call_count, 2)
        self.assertEqual(info, {"path": str(output), "sha256": hashlib.sha256(b"fixture").hexdigest()})
        self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o555)
        self.assertEqual(list(output.parent.iterdir()), [output])

    def test_a11y_bridge_injection_requires_prepared_dylib(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prepared = root / "prepared"
            bridge = prepared / "bridges/XsimA11yHostSim.dylib"
            bridge.parent.mkdir(parents=True)
            path = in_container_boot.darwin_path(str(bridge))
            with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", str(prepared)):
                missing = self._stage(root, "missing")
                bridge.touch()
                ready = self._stage(root, "ready")
            absent = json.loads((missing / "spawn-env.json").read_text())["env"]
            self.assertNotIn("XSIM_A11Y_SOCKET", absent)
            self.assertNotIn(bridge.name, absent["DYLD_INSERT_LIBRARIES"])
            boot = plistlib.loads((ready / "config/launchd_bootstrap.plist").read_bytes())["Bootstrap"]
            spawn = json.loads((ready / "spawn-env.json").read_text())["env"]
            sb = plistlib.loads((ready / "ui-config/jobs/com.apple.SpringBoard.plist").read_bytes())
            for env in (boot["Child"], boot["Self"], spawn, sb["EnvironmentVariables"]):
                self.assertEqual(env["XSIM_A11Y_SOCKET"], "/Volumes/SystemRoot/run/xsim/a11y.sock")
            for env in (boot["ChildDefaults"], boot["Self"], spawn):
                self.assertEqual(env["DYLD_INSERT_LIBRARIES"].split(":").count(path), 1)

    def test_webinspector_bridge_injection_requires_prepared_dylib(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prepared = root / "prepared"
            bridge = prepared / "bridges/XsimWebInspectorSim.dylib"
            bridge.parent.mkdir(parents=True)
            path = in_container_boot.darwin_path(str(bridge))
            with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", str(prepared)):
                missing = self._stage(root, "missing")
                bridge.touch()
                ready = self._stage(root, "ready")
            absent = json.loads((missing / "spawn-env.json").read_text())["env"]
            self.assertNotIn("XSIM_WEBINSPECTOR_SOCKET", absent)
            self.assertNotIn(bridge.name, absent["DYLD_INSERT_LIBRARIES"])
            boot = plistlib.loads((ready / "config/launchd_bootstrap.plist").read_bytes())["Bootstrap"]
            spawn = json.loads((ready / "spawn-env.json").read_text())["env"]
            for env in (boot["Child"], boot["Self"], spawn):
                self.assertEqual(env["XSIM_WEBINSPECTOR_SOCKET"], "/Volumes/SystemRoot/run/xsim/webinspector.sock")
            for env in (boot["ChildDefaults"], boot["Self"], spawn):
                self.assertEqual(env["DYLD_INSERT_LIBRARIES"].split(":").count(path), 1)

    def test_net_proxy_bridge_injection_requires_prepared_dylib(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prepared = root / "prepared"
            bridge = prepared / "bridges/XsimNetProxySim.dylib"
            bridge.parent.mkdir(parents=True)
            path = in_container_boot.darwin_path(str(bridge))
            with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", str(prepared)):
                missing = self._stage(root, "missing")
                bridge.touch()
                ready = self._stage(root, "ready")
            absent = json.loads((missing / "spawn-env.json").read_text())["env"]
            self.assertNotIn("XSIM_NET_ACTIVE_FLAG", absent)
            self.assertNotIn("XSIM_SERVE_SOCKET", absent)
            self.assertNotIn(bridge.name, absent["DYLD_INSERT_LIBRARIES"])
            boot = plistlib.loads((ready / "config/launchd_bootstrap.plist").read_bytes())["Bootstrap"]
            spawn = json.loads((ready / "spawn-env.json").read_text())["env"]
            for env in (boot["Child"], boot["Self"], spawn):
                self.assertEqual(env["XSIM_NET_ACTIVE_FLAG"], "/Volumes/SystemRoot/run/xsim/net-active")
                self.assertEqual(env["XSIM_SERVE_SOCKET"], "/Volumes/SystemRoot/run/xsim/serve.sock")
            for env in (boot["ChildDefaults"], boot["Self"], spawn):
                self.assertEqual(env["DYLD_INSERT_LIBRARIES"].split(":").count(path), 1)

    def test_springboard_skips_app_only_bridges(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prepared = root / "prepared"
            bridges = prepared / "bridges"
            bridges.mkdir(parents=True)
            omitted = {"XsimWebInspectorSim.dylib", "XsimNetProxySim.dylib"}
            for name in (*omitted, "XsimA11yHostSim.dylib", "XsimSpawnStdioSim.dylib"):
                (bridges / name).touch()
            with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", str(prepared)):
                for cold in (False, True):
                    if cold:
                        (bridges / "XsimAudioHostSim.dylib").touch()
                    sess = self._stage(root, str(cold), device_unmigrated=cold)
                    boot = plistlib.loads((sess / "config/launchd_bootstrap.plist").read_bytes())["Bootstrap"]
                    defaults = boot["ChildDefaults"]["DYLD_INSERT_LIBRARIES"]
                    self.assertEqual(
                        json.loads((sess / "spawn-env.json").read_text())["env"]["DYLD_INSERT_LIBRARIES"], defaults
                    )
                    self.assertTrue(all(name in defaults for name in omitted))
                    expected = [path for path in defaults.split(":") if Path(path).name not in omitted]
                    sb = plistlib.loads((sess / "ui-config/jobs/com.apple.SpringBoard.plist").read_bytes())
                    self.assertEqual(sb["EnvironmentVariables"]["DYLD_INSERT_LIBRARIES"].split(":"), expected)

    def test_spawn_stdio_adapter_redirects_and_buffers_by_line(self) -> None:
        source = REPO_ROOT / "adapters/display/spawn_stdio_sim.c"
        program = "#include <stdio.h>\n#include <unistd.h>\nint main(void) {"
        program += 'printf("line\\npart"); fprintf(stderr, "bad\\n"); _exit(0); }'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            flags = ["-Wall", "-Wextra", "-Werror", "-o"]
            subprocess.run(["cc", "-shared", "-fPIC", str(source), *flags, str(root / "stdio.so")], check=True)
            subprocess.run(["cc", "-x", "c", "-", *flags, str(root / "app")], input=program, text=True, check=True)

            def run(stdout: str, stderr: str, **env: str) -> list[str]:
                paths = {"XSIM_SPAWN_STDOUT_PATH": str(root / stdout), "XSIM_SPAWN_STDERR_PATH": str(root / stderr)}
                result = subprocess.run(
                    [str(root / "app")],
                    env={"LD_PRELOAD": str(root / "stdio.so"), **paths, **env},
                    capture_output=True,
                    check=True,
                )
                self.assertEqual((result.stdout, result.stderr), (b"", b""))
                return [(root / name).read_text() for name in (stdout, stderr)]

            self.assertEqual(run("out", "err"), ["", "bad\n"])
            self.assertEqual(run("out", "err", XSIM_SPAWN_LINE_BUFFERED="1"), ["line\n", "bad\n"])
            self.assertEqual(run("both", "both", XSIM_SPAWN_LINE_BUFFERED="1")[0], "line\nbad\n")

    def test_spawn_stdio_adapter_reads_a_named_pipe(self) -> None:
        source = REPO_ROOT / "adapters/display/spawn_stdio_sim.c"
        with tempfile.TemporaryDirectory() as tmp:
            library, pipe = Path(tmp) / "stdio.so", Path(tmp) / "in"
            subprocess.run(["cc", "-shared", "-fPIC", str(source), "-Wall", "-Werror", "-o", str(library)], check=True)
            os.mkfifo(pipe)
            # `env` starts a second program: the variable must be gone there, and the input still open.
            env = {"LD_PRELOAD": str(library), "XSIM_SPAWN_STDIN_PATH": str(pipe), "PATH": os.environ["PATH"]}
            command = ["sh", "-c", 'echo "path=$XSIM_SPAWN_STDIN_PATH"; exec cat']
            with subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE) as child:
                pipe.write_text("one\ntwo\n")
                self.assertEqual(child.communicate(timeout=20)[0], b"path=\none\ntwo\n")

    def test_apps_may_replace_the_home_directory(self) -> None:
        """launchd_sim does not let a job replace a `Child` value, so an app would share the device's home."""
        with tempfile.TemporaryDirectory() as tmp:
            staged = self._stage(Path(tmp), "home")
            boot = plistlib.loads((staged / "config/launchd_bootstrap.plist").read_bytes())["Bootstrap"]
            spawn = json.loads((staged / "spawn-env.json").read_text())["env"]
            for key in ("HOME", "CFFIXED_USER_HOME", "TMPDIR"):
                with self.subTest(key=key):
                    self.assertNotIn(key, boot["Child"])
                    self.assertEqual(boot["ChildDefaults"][key], boot["Self"][key])
                    self.assertEqual(spawn[key], boot["Self"][key])
            self.assertIn("SIMULATOR_SHARED_RESOURCES_DIRECTORY", boot["Child"])

    def test_display_scale_overrides_resolution(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for tag, scale_env, expected in (
                ("native", "", ("1170", "2532", "3")),
                ("scale-1x", "1", ("390", "844", "1")),
                ("scale-2x", "2", ("780", "1688", "2")),
            ):
                patch = {"XSIM_DISPLAY_SCALE": scale_env} if scale_env else {"XSIM_DISPLAY_SCALE": ""}
                with mock.patch.dict(os.environ, patch, clear=False):
                    staged = self._stage(root, tag)
                env = json.loads((staged / "spawn-env.json").read_text())["env"]
                self.assertEqual(
                    (
                        env["SIMULATOR_MAINSCREEN_WIDTH"],
                        env["SIMULATOR_MAINSCREEN_HEIGHT"],
                        env["SIMULATOR_MAINSCREEN_SCALE"],
                    ),
                    expected,
                )

    def test_harness_bootstatus_allows_boot_budget_plus_grace(self) -> None:
        for name, count in (("run_compat_suite.py", 1), ("run_multifs_matrix.py", 2), ("run_third_party_corpus.py", 1)):
            with self.subTest(script=name):
                tree = ast.parse((RUNTIME_DIR / name).read_text())
                calls = [
                    node
                    for node in ast.walk(tree)
                    if isinstance(node, ast.Call)
                    and isinstance(node.func, ast.Name)
                    and node.func.id == "_run_xsim"
                    and any(isinstance(arg, ast.Constant) and arg.value == "bootstatus" for arg in ast.walk(node))
                ]
                self.assertEqual(len(calls), count)
                for call in calls:
                    keywords = {arg.arg: ast.unparse(arg.value) for arg in call.keywords}
                    self.assertEqual(keywords.get("timeout"), "boot_timeout_secs + 60")

    def test_boot_script_fits_clippy_include_limit(self) -> None:
        self.assertLessEqual((RUNTIME_DIR / "in_container_boot.py").stat().st_size, 60_000)
        self.assertLessEqual((RUNTIME_DIR / "in_container_boot_readiness.py").stat().st_size, 65_536)

    def test_guest_ksm_disabled_skips_libc_and_proc(self) -> None:
        for raw in (None, "0", "true"):
            env = {} if raw is None else {"XSIM_GUEST_KSM": raw}
            with (
                self.subTest(raw=raw),
                mock.patch.dict(os.environ, env, clear=True),
                mock.patch.object(ctypes, "CDLL") as load,
                mock.patch.object(Path, "read_text") as read,
            ):
                self.assertIsNone(in_container_boot_readiness.enable_guest_ksm_if_requested())
                load.assert_not_called()
                read.assert_not_called()

    def test_guest_ksm_reports_prctl_and_pid1_state(self) -> None:
        ready = in_container_boot_readiness
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for rc in (-1, 0):
                if rc == 0:
                    (root / "ksm_stat").write_text("ksm_rmap_items: 4\nksm_merge_any: yes\n")
                with (
                    self.subTest(rc=rc),
                    mock.patch.dict(os.environ, {"XSIM_GUEST_KSM": "1"}),
                    mock.patch.object(ctypes, "CDLL") as load,
                    mock.patch.object(ctypes, "get_errno", return_value=errno.EINVAL),
                    mock.patch.object(ready, "Path", return_value=root) as path,
                ):
                    prctl = load.return_value.prctl
                    prctl.return_value = rc
                    result = ready.enable_guest_ksm_if_requested()
                    load.assert_called_once_with(None, use_errno=True)
                    self.assertEqual(prctl.argtypes, [ctypes.c_int] + [ctypes.c_ulong] * 4)
                    self.assertEqual(prctl.restype, ctypes.c_int)
                    prctl.assert_called_once_with(67, 1, 0, 0, 0)
                    path.assert_called_once_with("/proc/self")
                    self.assertEqual(
                        result,
                        {"requested": True, "rc": rc, "errno": errno.EINVAL if rc else 0, "pid1_merge_any": rc == 0},
                    )

    def test_guest_ksm_inheritance_ignores_vanished_and_unreadable_pids(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            proc = Path(tmp)
            for pid, value in (("1", "yes"), ("2", "no"), ("3", "yes"), ("self", "yes")):
                (proc / pid).mkdir()
                (proc / pid / "ksm_stat").write_text(f"ksm_merge_any: {value}\n")
            (proc / "4").mkdir()
            (proc / "5/ksm_stat").mkdir(parents=True)
            self.assertEqual(
                in_container_boot_readiness.sample_guest_ksm_inheritance(proc),
                {"guest_procs_readable": 3, "guest_procs_merge_any": 2},
            )

    def test_readiness_imports_standalone_and_beside_staged_entrypoint(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shutil.copy(RUNTIME_DIR / "in_container_boot_readiness.py", root)
            subprocess.run(
                [
                    sys.executable,
                    "-E",
                    "-c",
                    "import in_container_boot_readiness as ready\n"
                    "from unittest.mock import patch\n"
                    "from pathlib import Path\n"
                    "assert ready._sample_shm_ratios(Path('missing')) is None\n"
                    "with patch('subprocess.run') as run:\n"
                    "    run.return_value.returncode = 7\n"
                    "    assert ready._run_deferred(Path('prefix'), ['job']) == 7\n",
                ],
                cwd=root,
                check=True,
            )
            script = shutil.copy(RUNTIME_DIR / "in_container_boot.py", root)
            result = subprocess.run([sys.executable, "-E", script, "--help"], check=True, capture_output=True)
            self.assertIn(b"--boot-profile", result.stdout)

    def test_home_wait_diagnoses_once_and_continues_until_home(self) -> None:
        boot = in_container_boot
        with tempfile.TemporaryDirectory() as tmp, mock.patch("sys.stderr", new_callable=StringIO) as err:
            marker = Path(tmp) / "home-ready"
            phases: dict[str, float] = {}
            writes = []
            wait = mock.Mock(side_effect=[False, False, False])
            with (
                mock.patch.object(time, "monotonic", side_effect=[0, 90, 90, 91, 92, 92, 92]),
                mock.patch.object(boot, "_shm_has_home_ui", side_effect=[False, False, True]),
            ):
                self.assertTrue(
                    boot._wait_for_home(
                        wait, phases, lambda: writes.append(phases.copy()), 0, marker, Path(tmp) / "shm", "fast", None
                    )
                )
            self.assertEqual(writes[0], {"home_wait_timeout_ms": 90000})
            self.assertEqual(err.getvalue().count("Home UI unseen"), 1)
            self.assertEqual(phases["home_ready_ms"], 92000)
            self.assertTrue(marker.is_file())

    def test_launch_services_store_times_are_scoped_to_the_boot(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            stores = root / "var/db/lsd"
            start = 1_700_000_000_000_000_000

            def times() -> dict[str, float]:
                return in_container_boot_readiness.launch_services_store_times(root, start, 2000)

            def store(name: str, elapsed_ns: int, data: bytes = b"data") -> None:
                path = stores / name
                path.write_bytes(data)
                os.utime(path, ns=(start, start + elapsed_ns))

            self.assertEqual(times(), {})
            stores.mkdir(parents=True)
            name = "com.apple.LaunchServices-20971544-v2.csstore"
            store(name, -1)
            store("SystemDataOnly-" + name, 2_000_000_001)
            store("com.apple.LaunchServices-1-v1.csstore", 300_000_000, b"")
            store("tmp-" + name, 500_000_000)
            (stores / "com.apple.LaunchServices-2-v1.csstore").symlink_to("tmp-" + name)
            (stores / "com.apple.LaunchServices-3-v1.csstore").mkdir()
            self.assertEqual(times(), {})
            store(name, 1_234_560_000)
            store("com.apple.LaunchServices-4-v3.csstore", 400_000_000)
            store("SystemDataOnly-" + name, 950_000_000)
            self.assertEqual(times(), {"ls_store_mtime_ms": 1234.56, "ls_system_store_mtime_ms": 950})

    def test_existing_home_marker_and_deferred_timeout_persist_before_shutdown(self) -> None:
        boot = in_container_boot
        staged = {
            "self_env": {f"SIMULATOR_MAINSCREEN_{key}": "1" for key in ("WIDTH", "HEIGHT", "SCALE")},
            "sim_label": "test",
            "data_darwin": "/data",
            "session_darwin": "/session",
            "overlay_darwin": "/overlay",
            "deferred_jobs": ["job"],
            "angels": ["ui"],
            "first_frame_job": True,
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "prepared-manifest.json").write_text("{}")
            (root / "home-ready").touch()
            (root / "device/data").mkdir(parents=True)
            (root / "device/data/.xsim-owned").touch()
            mounts = {key: tmp for key in vars(boot) if key.startswith("CONTAINER_") and key.endswith("_MOUNT")}
            ok = subprocess.CompletedProcess([], 0)
            initial = {"requested": True, "rc": 0, "errno": 0, "pid1_merge_any": True}
            counts = {"guest_procs_readable": 3, "guest_procs_merge_any": 2}

            # The three groups after Home run at the same time: each waits until all have started.
            together = threading.Barrier(3, timeout=10)

            def run_darling(*args: str, **_options: object) -> subprocess.CompletedProcess:
                if args[-1] != "shutdown" and "register-parent" not in args[4]:
                    together.wait()
                if "/session/deferred-config/jobs" in args:
                    raise subprocess.TimeoutExpired("job", 3)
                return ok

            def sample_ksm() -> dict[str, int]:
                payload = json.loads((root / "boot-phases.json").read_text())
                self.assertEqual(payload["guest_ksm"], initial)
                self.assertIn("home_ready_ms", payload["phases_ms"])
                return counts

            with (
                mock.patch.dict(vars(boot), mounts),
                mock.patch.object(
                    in_container_boot_readiness, "enable_guest_ksm_if_requested", return_value=initial.copy()
                ),
                mock.patch.object(in_container_boot_readiness, "sample_guest_ksm_inheritance", side_effect=sample_ksm),
                mock.patch.object(boot, "_raise_nofile_soft_limit"),
                mock.patch.object(boot._readiness, "check_image_arch"),
                mock.patch.object(boot, "start_mdns_bridge", return_value=None),
                mock.patch.object(boot, "ensure_prefix_accounts", return_value=[]),
                mock.patch.multiple(boot, ensure_device_data=mock.DEFAULT, stage_timezone=mock.DEFAULT),
                mock.patch.object(in_container_boot_readiness, "stage_host_libraries"),
                mock.patch.object(boot, "_ensure_owned_uid_gid"),
                mock.patch.object(boot, "stage_boot_configurations", return_value=staged),
                mock.patch.object(boot, "wait_for_host_services_ready", return_value={}),
                mock.patch.object(boot, "_install_stop_handlers") as handlers,
                mock.patch.object(boot, "_sync_dserver_log") as sync,
                mock.patch.object(boot, "_sample_shm_ratios", return_value=(1, 1, 32)),
                mock.patch.object(boot, "run_darling", side_effect=run_darling) as run,
                mock.patch.dict(os.environ, {"XSIM_DEFERRED_TIMEOUT_SECS": "3"}),
                mock.patch("sys.stderr", new_callable=StringIO) as err,
                mock.patch("sys.stdout", new_callable=StringIO),
            ):
                wait = handlers.return_value.__enter__.return_value
                wait.side_effect = [False, False, True]
                self.assertEqual(boot.main([]), 0)
                self.assertEqual(wait.call_count, 3)
                self.assertEqual(run.call_count, 5)
                late = {
                    group: call
                    for call in run.call_args_list[1:4]
                    for group in call.args
                    if str(group).endswith("/jobs")
                }
                self.assertEqual(
                    set(late),
                    {f"/session/{group}/jobs" for group in ("config/first-frame", "config/angels", "deferred-config")},
                )
                self.assertNotIn("--angel", late["/session/config/first-frame/jobs"].args)
                angels = late["/session/config/angels/jobs"].args
                start = angels.index("bootstrap")
                self.assertEqual(
                    angels[start : start + 4], ("bootstrap", "--angel", "system", "/session/config/angels/jobs")
                )
                self.assertIn("register-parent", run.call_args_list[0].args[4])
                self.assertNotIn("/session/ui-config/jobs", run.call_args_list[0].args)
                self.assertEqual(run.call_args_list[1].kwargs["timeout"], 3)
                self.assertEqual(run.call_args.args[1], "shutdown")
                self.assertIn("deferred bootstrap timed out", err.getvalue())
                self.assertEqual(sync.call_count, 3)
            payload = json.loads((root / "boot-phases.json").read_text())
            self.assertEqual(payload["guest_ksm"], {**initial, **counts})
            phases = payload["phases_ms"]
            self.assertLessEqual(phases["first_frame_ms"], phases["home_ready_ms"])
            for key in (
                "prepare_stage_ms",
                "services_start_ms",
                "darlingserver_ready_ms",
                "load_parent_ms",
                "service_wait_start_ms",
                "host_services_ms",
                "register_and_import_ui_ms",
                "register_host_ms",
                "import_ui_ms",
                "total_in_container_launch_ms",
            ):
                self.assertIn(key, phases)
            self.assertEqual((phases["chronod_rc"], phases["angels_rc"], phases["deferred_rc"]), (0, 0, 124))
            self.assertGreaterEqual(phases["deferred_jobs_ms"], 0)
            self.assertGreaterEqual(phases["deferred_done_ms"], phases["home_ready_ms"])

    def test_end_of_the_server_ends_the_wait(self) -> None:
        readiness = in_container_boot_readiness
        if not hasattr(os, "pidfd_open"):  # the standalone builds of Python that uv installs lack it
            patch = mock.patch.object(os, "pidfd_open", lambda pid: ctypes.CDLL(None).syscall(434, pid, 0), create=True)
            patch.start()
            self.addCleanup(patch.stop)
        with subprocess.Popen(["sleep", "30"]) as server, tempfile.TemporaryDirectory() as tmp:
            for pid, comm, parent in ((1, "python3", 0), (server.pid, "darlingserver", 7)):
                (Path(tmp) / str(pid)).mkdir()
                (Path(tmp) / str(pid) / "stat").write_text(f"{pid} ({comm}) S {parent} 1 1 0\n")
            (Path(tmp) / "self").mkdir()
            self.assertIsNone(readiness.open_server_pidfd(Path(tmp)))  # not left to PID 1: some other container's
            (Path(tmp) / str(server.pid) / "stat").write_text(f"{server.pid} (darlingserver) S 1 1 1 0\n")
            pidfd = readiness.open_server_pidfd(Path(tmp))
            assert pidfd is not None
            try:
                with readiness._install_stop_handlers(pidfd) as wait:
                    self.assertFalse(wait(0.01))
                    self.assertFalse(readiness.server_ended(pidfd))
                    server.kill()
                    self.assertTrue(wait(5))
                    self.assertTrue(readiness.server_ended(pidfd))
            finally:
                os.close(pidfd)
        self.assertFalse(readiness.server_ended(None))

    def test_the_reason_of_the_servers_end_is_in_the_containers_log(self) -> None:
        def report(prefix: Path) -> list[str]:
            with contextlib.redirect_stderr(io.StringIO()) as output:
                in_container_boot_readiness.report_server_end(prefix)
            return output.getvalue().splitlines()

        ended = "[xsim-boot] darlingserver ended unexpectedly; see dserver.log"
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "private/var/log/dserver.log"
            self.assertEqual(report(Path(tmp)), [ended])
            log.parent.mkdir(parents=True)
            log.write_text("[1](thread, Error) an ordinary line\n")
            self.assertEqual(report(Path(tmp)), [ended])
            log.write_bytes(b"ordinary \xff\n" * 9000 + b"XSIM_DSERVER_FATAL sig=11 rip=0x1\nXSIM_DSERVER_STACK 1 2\n")
            crash = ["[xsim-boot] XSIM_DSERVER_FATAL sig=11 rip=0x1", "[xsim-boot] XSIM_DSERVER_STACK 1 2"]
            self.assertEqual(report(Path(tmp)), [ended, *crash])
            log.write_text("XSIM_DSERVER_FATAL " + "x" * 60_000)
            self.assertLess(len("".join(report(Path(tmp)))), 17_000)

    def test_programs_stopped_for_lack_of_memory_are_logged_once(self) -> None:
        readiness = in_container_boot_readiness
        with tempfile.TemporaryDirectory() as tmp:
            events, log = Path(tmp) / "memory.events", Path(tmp) / "memory.log"
            events.write_text("low 0\nmax 9\noom 0\noom_kill 0\n")
            steps = iter(
                [
                    "max 90\noom 0\noom_kill 0\n",
                    "max 99\noom 1\noom_kill 2\n",
                    "max 120\noom 1\noom_kill 2\n",
                    "max 130\noom 2\noom_kill 3\n",
                ]
            )
            logged = []

            def changed(_fd: int) -> bool:
                logged.append(len(log.read_text().splitlines()) if log.exists() else 0)
                text = next(steps, None)
                if text is not None:
                    events.write_text(text)
                return text is not None

            readiness.watch_memory_kills(log, 4096 << 20, events, changed)
            self.assertEqual(logged, [0, 0, 1, 1, 2])
            first, second = log.read_text().splitlines()
            self.assertRegex(first, r"^XSIM_MEMORY_KILL programs=2 limit_mib=4096 cause=limit at=\d+\.\d{3}$")
            self.assertIn("programs=3 ", second)

    def test_memory_kills_of_a_full_computer_and_a_missing_counter(self) -> None:
        readiness = in_container_boot_readiness
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "memory.log"
            self.assertEqual(readiness.record_memory_kills("oom 0\noom_kill 1\n", 0, None, log), 1)
            self.assertIn("programs=1 limit_mib=0 cause=host ", log.read_text())
            log.unlink()
            # Seen with a limit of 2 GiB: five programs were stopped before `oom` rose.
            self.assertEqual(readiness.record_memory_kills("max 7\noom 0\noom_kill 5\n", 0, 2048 << 20, log), 5)
            self.assertIn("programs=5 limit_mib=2048 cause=limit ", log.read_text())
            log.unlink()
            for text in ("", "oom_kill\n", "low 0\n"):
                self.assertEqual(readiness.record_memory_kills(text, 0, None, log), 0)
            readiness.watch_memory_kills(log, None, Path(tmp) / "missing")
            (Path(tmp) / "bad").write_text("oom_kill many\n")
            readiness.watch_memory_kills(log, None, Path(tmp) / "bad")
            self.assertFalse(log.exists())

    def test_stage_timezone_waits_for_prefix_accounts_initialization(self) -> None:
        boot = in_container_boot
        order: list[str] = []
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "prepared-manifest.json").write_text("{}")
            (root / "home-ready").touch()
            (root / "device/data").mkdir(parents=True)
            (root / "device/data/.xsim-owned").touch()
            mounts = {key: tmp for key in vars(boot) if key.startswith("CONTAINER_") and key.endswith("_MOUNT")}
            staged = {
                "self_env": {f"SIMULATOR_MAINSCREEN_{key}": "1" for key in ("WIDTH", "HEIGHT", "SCALE")},
                "sim_label": "test",
                "data_darwin": "/data",
                "session_darwin": "/session",
                "overlay_darwin": "/overlay",
                "deferred_jobs": [],
            }

            (root / ".boot-stage").touch()
            (root / "device/data/Library/Preferences").mkdir(parents=True)
            (root / "device/data/Library/Preferences/com.apple.migration.plist").touch()

            def run(_prefix: Path, *args: str, **kwargs: object) -> subprocess.CompletedProcess:
                self.assertNotEqual(args, ("shell", "/bin/sh", "-c", ":"))
                return ok

            staged_event = threading.Event()

            def stage(**kwargs: object) -> dict:
                staged_event.set()
                return staged

            def record_accounts(_prefix: Path) -> list[str]:
                self.assertTrue(staged_event.wait(timeout=5))
                order.append("accounts")
                return []

            def record_timezone(_prefix: Path, _zone: str) -> None:
                order.append("timezone")

            ok = subprocess.CompletedProcess([], 0)
            with (
                mock.patch.dict(vars(boot), mounts),
                mock.patch.object(in_container_boot_readiness, "enable_guest_ksm_if_requested", return_value={}),
                mock.patch.object(in_container_boot_readiness, "sample_guest_ksm_inheritance", return_value={}),
                mock.patch.object(boot, "_raise_nofile_soft_limit"),
                mock.patch.object(boot._readiness, "check_image_arch"),
                mock.patch.object(boot, "start_mdns_bridge", return_value=None),
                mock.patch.object(boot, "ensure_prefix_accounts", side_effect=record_accounts),
                mock.patch.object(boot, "ensure_device_data"),
                mock.patch.object(boot, "stage_timezone", side_effect=record_timezone),
                mock.patch.object(in_container_boot_readiness, "stage_host_libraries"),
                mock.patch.object(boot, "_ensure_owned_uid_gid"),
                mock.patch.object(boot, "stage_boot_configurations", side_effect=stage),
                mock.patch.object(boot, "wait_for_host_services_ready", return_value={}),
                mock.patch.object(boot, "_install_stop_handlers") as handlers,
                mock.patch.object(boot, "_sync_dserver_log") as sync,
                mock.patch.object(boot, "_sample_shm_ratios", return_value=(1, 1, 32)),
                mock.patch.object(boot, "run_darling", side_effect=run),
                mock.patch("sys.stderr", new_callable=StringIO),
                mock.patch("sys.stdout", new_callable=StringIO),
            ):
                handlers.return_value.__enter__.return_value.side_effect = [False, True]
                self.assertEqual(boot.main([]), 0)
                self.assertEqual(sync.call_count, 3)
            self.assertEqual(order, ["accounts", "timezone"])

    def test_deferred_timeout_defaults_to_finite_poll_budget(self) -> None:
        boot = in_container_boot
        for raw in (None, "", "NaN", "inf", "-2", "1e300", "0.25"):
            env = {} if raw is None else {"XSIM_DEFERRED_TIMEOUT_SECS": raw}
            with (
                self.subTest(raw=raw),
                mock.patch.dict(os.environ, env, clear=True),
                mock.patch.object(boot, "run_darling", return_value=subprocess.CompletedProcess([], 7)) as run,
                mock.patch("sys.stderr", new_callable=StringIO) as err,
            ):
                self.assertEqual(boot._run_deferred(Path("prefix"), ["job"]), 7)
                self.assertEqual(run.call_args.kwargs["timeout"], 0.25 if raw == "0.25" else 120)
                self.assertEqual("invalid" in err.getvalue(), raw not in (None, "0.25"))

    def test_shutdown_signals_interrupt_settled_wait(self) -> None:
        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(sig=sig), in_container_boot._install_stop_handlers() as wait:
                self.assertFalse(wait(0))
                sender = threading.Timer(0.01, signal.pthread_kill, args=(threading.get_ident(), sig))
                sender.start()
                try:
                    start = time.monotonic()
                    self.assertTrue(wait(5))
                    self.assertLess(time.monotonic() - start, 1)
                    self.assertTrue(wait(0))
                finally:
                    sender.join()

    def test_shutdown_signal_bursts_cannot_deadlock(self) -> None:
        # Bound a regression even if the signal handler wedges the interpreter.
        subprocess.run(
            [sys.executable, "-c", "from runtime.test_runtime import _stress_stop_wait; _stress_stop_wait()"],
            cwd=REPO_ROOT,
            check=True,
            timeout=10,
        )

    def test_stop_wait_drains_unrelated_signals_and_restores_state_on_error(self) -> None:
        handlers = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT)}
        self.addCleanup(signal.signal, signal.SIGUSR1, signal.signal(signal.SIGUSR1, lambda *_: None))
        r, w = os.pipe()
        self.addCleanup(os.close, r)
        self.addCleanup(os.close, w)
        os.set_blocking(w, False)
        self.addCleanup(signal.set_wakeup_fd, signal.set_wakeup_fd(w))
        with self.assertRaisesRegex(RuntimeError, "cleanup"), in_container_boot._install_stop_handlers() as wait:
            with mock.patch.object(in_container_boot_readiness.select, "select", side_effect=InterruptedError):
                self.assertFalse(wait(0))
            signal.raise_signal(signal.SIGUSR1)
            self.assertFalse(wait(0))
            with mock.patch.object(os, "read", side_effect=AssertionError("pipe still readable")):
                self.assertFalse(wait(0))
            raise RuntimeError("cleanup")
        self.assertEqual(signal.set_wakeup_fd(-1), w)
        for sig, handler in handlers.items():
            self.assertEqual(signal.getsignal(sig), handler)

    def test_core_authentication_is_optional_and_on_demand(self) -> None:
        label = "com.apple.CoreAuthentication.daemon"
        self.assertIn(label, in_container_boot.FULL_OPTIONAL_ONDEMAND_JOBS)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runtime_root, _, _ = self._stage_fixture(root)
            job = Path("config/jobs") / f"{label}.plist"
            self.assertFalse((self._stage(root, "missing") / job).exists())
            daemon = runtime_root / "System/Library/LaunchDaemons" / job.name
            services = {f"{label}.service": True}
            daemon.write_bytes(
                plistlib.dumps({"Label": label, "RunAtLoad": True, "KeepAlive": True, "MachServices": services})
            )
            staged = self._assert_ondemand_job(self._stage(root, "present") / job)
            self.assertEqual(staged["MachServices"], services)

    def test_springboard_finds_the_launch_screen_service_and_it_can_draw(self) -> None:
        label = in_container_boot.LAUNCH_SCREEN_JOB
        self.assertIn(label, in_container_boot.FULL_OPTIONAL_ONDEMAND_JOBS)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runtime_root, _, _ = self._stage_fixture(root)
            job = Path("config/jobs") / f"{label}.plist"
            self.assertFalse((self._stage(root, "missing") / job).exists())
            services = {label: True}
            # iOS names this file after the program, not after the label.
            (runtime_root / "System/Library/LaunchDaemons/com.apple.splashboardd.plist").write_bytes(
                plistlib.dumps({"Label": label, "MachServices": services})
            )
            session = self._stage(root, "present")
            staged = self._assert_ondemand_job(session / job)
            self.assertEqual(staged["MachServices"], services)
            drawing = plistlib.loads((session / "ui-config/jobs/com.apple.PosterBoard.plist").read_bytes())
            self.assertEqual(staged["EnvironmentVariables"], drawing["EnvironmentVariables"])

    def test_services_of_app_frameworks_are_optional_and_deferred_on_demand(self) -> None:
        for label in in_container_boot.DEFERRED_OPTIONAL_ONDEMAND_JOBS:
            with self.subTest(label):
                self._assert_optional_and_deferred(label)

    def test_interface_programs_of_ios_start_on_request_and_can_draw(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runtime_root, _, _ = self._stage_fixture(root)
            angels = runtime_root / "System/Library/LaunchAngels"
            poster = "com.apple.PosterBoard"
            (angels / f"{poster}.plist").write_bytes(plistlib.dumps({"Label": poster}))
            missing = self._stage(root, "missing")
            self.assertEqual(list((missing / "config/angels/jobs").iterdir()), [])
            label = "com.apple.sharinguiservice"
            services = {f"{label}.services": True}
            (angels / f"{label}.plist").write_bytes(
                plistlib.dumps({"Label": label, "RunAtLoad": True, "KeepAlive": True, "MachServices": services})
            )
            for name, unmigrated in (("warm", False), ("cold", True)):
                with self.subTest(name):
                    session = self._stage(root, name, device_unmigrated=unmigrated)
                    # SpringBoard needs PosterBoard at its start; it has its own place.
                    jobs = session / "config/angels/jobs"
                    self.assertEqual([p.name for p in jobs.iterdir()], [f"{label}.plist"])
                    staged = self._assert_ondemand_job(jobs / f"{label}.plist")
                    self.assertEqual(staged["MachServices"], services)
                    drawing = plistlib.loads((session / f"ui-config/jobs/{poster}.plist").read_bytes())
                    self.assertEqual(staged["EnvironmentVariables"], drawing["EnvironmentVariables"])
                    self.assertFalse((session / "deferred-config/jobs" / f"{label}.plist").exists())

    def test_background_downloads_go_through_the_network_proxy(self) -> None:
        self.assertIn("com.apple.nsurlsessiond", in_container_boot._readiness.NET_PROXY_DAEMON_JOBS)

    def _assert_optional_and_deferred(self, label: str) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runtime_root, _, _ = self._stage_fixture(root)
            name = f"{label}.plist"
            missing = self._stage(root, "missing")
            self.assertFalse((missing / "config/jobs" / name).exists())
            self.assertFalse((missing / "deferred-config/jobs" / name).exists())
            file_name = "com.apple.midiserver-sim.plist" if label == "com.apple.midiserver.sim" else name
            daemon = runtime_root / "System/Library/LaunchDaemons" / file_name
            services = {f"{label}.service": True}
            daemon.write_bytes(
                plistlib.dumps({"Label": label, "RunAtLoad": True, "KeepAlive": True, "MachServices": services})
            )
            warm = self._stage(root, "warm")
            self.assertFalse((warm / "config/jobs" / name).exists())
            self.assertFalse((warm / "ui-config/jobs" / name).exists())
            staged = self._assert_ondemand_job(warm / "deferred-config/jobs" / name)
            self.assertEqual(staged["MachServices"], services)
            cold = self._stage(root, "cold", device_unmigrated=True)
            self.assertFalse((cold / "config/jobs" / name).exists())
            cold_staged = self._assert_ondemand_job(cold / "deferred-config/jobs" / name)
            self.assertEqual(cold_staged["MachServices"], services)

    def test_widget_locale_lookup_available_for_template_capture_and_reuse(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runtime_root, _, _ = self._stage_fixture(root)
            label = "com.apple.localizationswitcherd"
            name = f"{label}.plist"
            self.assertFalse((self._stage(root, "missing") / "config/jobs" / name).exists())
            daemon = runtime_root / "System/Library/LaunchDaemons" / name
            services = {label: True}
            daemon.write_bytes(plistlib.dumps({"Label": label, "MachServices": services, "KeepAlive": True}))
            staged = self._stage(root, "present")
            job = self._assert_ondemand_job(staged / "config/jobs" / name)
            self.assertEqual(job["MachServices"], services)
            self.assertFalse((staged / "deferred-config/jobs" / name).exists())
            cold = self._stage(root, "cold", device_unmigrated=True)
            self.assertEqual(self._assert_ondemand_job(cold / "config/jobs" / name)["MachServices"], services)

    def test_appctl_can_modify_trust_anchors(self) -> None:
        self.assertIs(prepare_runtime.APPCTL_ENTITLEMENTS["modify-anchor-certificates"], True)
        for key in (
            "com.apple.backboardd.debugapplications",
            "com.apple.backboardd.setDeviceOrientation",
            "com.apple.frontboard.debugapplications",
            "com.apple.springboard.debugapplications",
        ):
            self.assertIs(prepare_runtime.APPCTL_ENTITLEMENTS[key], True)
        appctl_src = (RUNTIME_DIR / "xsim_appctl.m").read_text()
        self.assertIn("BKSHIDServicesSetDeviceOrientationForAutomation", appctl_src)
        self.assertIn("GSEventSetHardwareKeyboardAttachedWithCountryCodeAndType", appctl_src)
        self.assertIn("GSEventGetHardwareKeyboardCountry", appctl_src)

    def test_appctl_phase_f_subcommands(self) -> None:
        source = (RUNTIME_DIR / "xsim_appctl.m").read_text()
        for command in (
            "pb-read",
            "pb-write",
            "openurl",
            "ui-keyboard",
            "ui-locale",
            "ui-memory-warning",
            "location-start",
            "keychain-add-root",
            "keychain-reset",
            "biometric",
        ):
            with self.subTest(command=command):
                self.assertIn(f'strcmp(sub, "{command}") == 0', source)

    def test_appctl_run3_fixes(self) -> None:
        source = (RUNTIME_DIR / "xsim_appctl.m").read_text()
        self.assertNotIn('post_notification("com.apple.language.changed")', source)
        self.assertIn("is_fbs_not_found", source)
        self.assertIn("openurl: terminating running", source)
        for token, enum_val in (
            ("5g", 10),
            ("5ge", 7),
            ("lte", 6),
            ("4g", 5),
            ("3g", 4),
        ):
            with self.subTest(data_network=token):
                self.assertIn(f'strcasecmp(s, "{token}") == 0', source)
                self.assertIn(f"return {enum_val};", source)

    def test_appctl_repeats_a_push_until_springboard_can_take_it(self) -> None:
        # The notification service starts after `simctl boot` returns, and an early request gets lost.
        source = (RUNTIME_DIR / "xsim_appctl.m").read_text()
        body = source.split("static int cmd_push(", 1)[1].split("\n}\n", 1)[0]
        before, loop = body.split("while (dispatch_time(DISPATCH_TIME_NOW, 0) < end) {", 1)
        self.assertIn("NSString *reqId = ", before)  # The same identifier, so that one notification appears.
        self.assertIn("addNotificationRequest:withCompletionHandler:", loop)
        self.assertIn("if (!is_missing_service(sendErr)) {\n            break;", loop)

    def test_appctl_keeps_an_app_awake_while_it_handles_a_silent_push(self) -> None:
        # The notification center drops a push without an alert, so the app gets it from SpringBoard. iOS would pause
        # the app again at once. A second process holds iOS's own assertion for this, so `simctl push` need not wait.
        source = (RUNTIME_DIR / "xsim_appctl.m").read_text()
        wake = source.split("static int cmd_push_wake(", 1)[1].split("\n}\n", 1)[0]
        steps = ("setsid()", "wait_for_open(", "keep_awake(", "putchar('0')", "PUSH_WORK_SECS")
        places = [wake.index(step) for step in steps]
        self.assertEqual(places, sorted(places))
        self.assertIs(prepare_runtime.APPCTL_ENTITLEMENTS["com.apple.das.bgassertions"], True)
        deliver = source.split("static int deliver_silent_push(", 1)[1].split("\n}\n", 1)[0]
        self.assertIn("!is_in_front(bid) && !wakes_for_push(bid)", deliver)
        self.assertNotIn("waitpid(", deliver)

    def test_appctl_leaves_the_question_about_a_link_open(self) -> None:
        # iOS asks "Open in ...?" for a link that nobody allowed yet, and `simctl openurl` ends on a Mac without the
        # answer. A second process waits for it. After "Cancel" nothing may ask again or open the link another way.
        source = (RUNTIME_DIR / "xsim_appctl.m").read_text()
        wait = source.split("static int cmd_openurl_wait(", 1)[1].split("\n}\n", 1)[0]
        steps = ("setsid()", "SIG_IGN", "DISPATCH_TIME_FOREVER", "asking iOS", "open_workspace_configured(")
        places = [wait.index(step) for step in steps]
        self.assertEqual(places, sorted(places))
        self.assertIn("if (result == OpenFailed) {\n            return 1;", wait)
        for other in ("open_url_via_workspace(", "open_workspace_options(", "open_url_with_frontboard("):
            self.assertNotIn(other, wait)
        opened = source.split("static int cmd_openurl(", 1)[1].split("\n}\n", 1)[0]
        self.assertLess(opened.index("return open_app_link(raw_url);"), opened.index("open_url_via_workspace("))

    def test_appctl_waits_for_a_slow_app_and_replaces_only_an_exited_one(self) -> None:
        # A slow machine can take a minute to start an app. Terminating it after a timeout restarts the slow work,
        # so every request shares one long budget and a timeout never ends the app.
        source = (RUNTIME_DIR / "xsim_appctl.m").read_text()
        for name in ("cmd_open", "open_workspace_configured", "open_url_with_frontboard"):
            with self.subTest(function=name):
                body = source.split(f" {name}(", 1)[1].split("\n}\n", 1)[0]
                self.assertIn("wait_for_open(", body)
                self.assertNotIn("dispatch_semaphore_wait(", body)
        for name in ("cmd_open", "cmd_openurl"):
            with self.subTest(command=name):
                body = source.split(f"static int {name}(", 1)[1].split("\n}\n", 1)[0]
                self.assertIn("begin_open(", body)
        # An app that FrontBoard reports as exited never recovers, so both commands replace it at once.
        self.assertIn("if (is_reported_exited(openErr) && query_fbs_pid(sysSvc, bid) > 0) {", source)
        self.assertIn("if (exited && runningPid > 0) {", source)
        launcher = (REPO_ROOT / "adapters" / "kernel" / "bootstrap_launch_timeout.h").read_text()
        (budget,) = re.findall(r"APP_START_SECS = (\d+);", source)
        (watchdog,) = re.findall(r"#define XSIM_LAUNCH_TIMEOUT_DEFAULT (\d+)u", launcher)
        self.assertLess(int(budget) + 30, int(watchdog))

    @unittest.skipUnless(shutil.which("clang"), "Clang with blocks support required")
    def test_bridge_constructors_skip_symbol_lookups_for_ineligible_processes(self) -> None:
        # Count symbol requests made by the real constructors before main.
        harness = r"""
#define dlsym lookup
#include BRIDGE
static int calls;
const char *getprogname(void) { return getenv("PROG"); }
static int executable(char *path, uint32_t *size) {
    const char *src = getenv("EXE");
    return !src || snprintf(path, *size, "%s", src) >= (int)*size;
}
static Id no_class(const char *name) { (void)name; return NULL; }
void *lookup(void *handle, const char *name) {
    (void)handle;
    calls++;
    if (!strcmp(name, "_NSGetExecutablePath")) return executable;
    if (!strcmp(name, "objc_lookUpClass")) return no_class;
    return NULL;
}
int main(void) { return calls; }
"""
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "probe"

            def build(source: str) -> None:
                subprocess.run(
                    [
                        "clang",
                        "-O2",
                        "-fblocks",
                        "-I",
                        REPO_ROOT / "adapters/display",
                        f'-DBRIDGE="{source}"',
                        "-x",
                        "c",
                        "-",
                        "-o",
                        binary,
                    ],
                    input=harness.encode(),
                    check=True,
                )

            def calls(name: str, path: str = "") -> int:
                env = {"PROG": name, "EXE": path, "XSIM_WEBINSPECTOR_SOCKET": "mock"}
                return subprocess.run([binary], env=env, check=False).returncode

            build("net_proxy_sim.c")
            self.assertEqual(calls("xpcproxy_sim"), 0)
            self.assertGreater(calls("Demo"), 0)
            build("web_inspector_sim.c")
            self.assertEqual(calls("SpringBoard"), 0)
            self.assertEqual(calls("com.apple.WebContent"), 0)
            # Only _NSGetExecutablePath is needed to reject these candidates.
            for path in (
                "/usr/bin/Demo",
                "/Widget.appex/Demo.app/Demo",
                "/Helper.xpc/Demo.app/Demo",
                "/Demo.app/Other",
            ):
                self.assertEqual(calls("Demo", path), 1, path)
            # A matching app without UIKit stops after objc_lookUpClass and UIApplicationMain.
            self.assertEqual(calls("Demo", "/Demo.app/Demo"), 3)

    def test_post_respawn_orientation_and_web_openurl_hardening(self) -> None:
        a11y_src = (REPO_ROOT / "adapters" / "display" / "a11y_host_sim.c").read_text()
        for sym in (
            "SBTraitsEmbeddedDisplayPipelineManager",
            "setupDefaultPipelineForArbiter:",
            "_updateOrientationEventsEnabledState",
            "_updateOrientationInputsDeferralAnimated:",
            "_isBacklightOn",
        ):
            self.assertIn(sym, a11y_src)
        appctl_src = (RUNTIME_DIR / "xsim_appctl.m").read_text()
        for token in (
            "FBSOrientationObserver",
            "setHandler:",
            "SBSTestAutomationService",
            "((settings || web) && runningPid > 0)",
        ):
            self.assertIn(token, appctl_src)

    HOME_DEPENDENCIES = ("com.apple.iconservices.iconservicesagent", "com.apple.PosterBoard")

    def _assert_ondemand_job(self, path: Path, *, run_at_load: bool = False) -> dict:
        self.assertTrue(path.is_file(), path)
        self.assertFalse(path.is_symlink(), path)
        job = plistlib.loads(path.read_bytes())
        self.assertIs(job["RunAtLoad"], run_at_load, path)
        self.assertNotIn("KeepAlive", job, path)
        self.assertNotIn("StartInterval", job, path)
        return job

    @mock.patch.dict(os.environ, {"XSIM_CAPTURE_UI_DAEMON_LOGS": "0"})
    def test_boot_refuses_an_image_of_another_architecture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            library = Path(tmp) / "libxsim_kernel.dylib"
            for cpu, arch, other in ((0x01000007, "x86_64", "arm64"), (0x0100000C, "arm64", "x86_64")):
                library.write_bytes(struct.pack("<2I", 0xFEEDFACF, cpu) + bytes(24))
                in_container_boot._readiness.check_image_arch(arch, library)
                with self.assertRaisesRegex(RuntimeError, f"prepared for {other} simulators.*runs {arch} ones"):
                    in_container_boot._readiness.check_image_arch(other, library)
            for damaged in (b"", b"\x7fELF" + bytes(28), struct.pack("<2I", 0xFEEDFACF, 7) + bytes(24)):
                library.write_bytes(damaged)
                with self.assertRaisesRegex(RuntimeError, "libxsim_kernel.dylib"):
                    in_container_boot._readiness.check_image_arch("arm64", library)

    def test_stage_boot_configurations_and_oci_command(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr = root / "prepared/RuntimeRoot"
            daemons = rr / "System/Library/LaunchDaemons"
            angels = rr / "System/Library/LaunchAngels"
            daemons.mkdir(parents=True)
            angels.mkdir(parents=True)

            base_symlinks = (
                *in_container_boot.REWRITTEN_BASE_JOBS,
                *in_container_boot.CORE_SYMLINK_JOBS,
                *in_container_boot.DEFERRED_SYMLINK_JOBS,
                *in_container_boot.FULL_ONLY_SYMLINK_JOBS,
                "com.apple.logd",
            )
            deferred_ondemand = in_container_boot.DEFERRED_ONDEMAND_JOBS
            for label in base_symlinks:
                payload: dict[str, object] = {"Label": label, "Program": f"/usr/libexec/{label}"}
                if label in in_container_boot.FULL_ONDEMAND_EAGER_JOBS + deferred_ondemand + ("com.apple.chronod",):
                    payload.update(
                        {
                            "RunAtLoad": True,
                            "KeepAlive": {"SuccessfulExit": False},
                            "StartInterval": 60,
                            "MachServices": {f"{label}.service": True},
                        }
                    )
                (daemons / f"{label}.plist").write_bytes(plistlib.dumps(payload))
            for label in in_container_boot.UI_JOBS:
                parent_dir = angels if label == "com.apple.SpringBoard" else daemons
                (parent_dir / f"{label}.plist").write_bytes(
                    plistlib.dumps({"Label": label, "ProgramArguments": [f"/usr/libexec/{label}"]})
                )

            cs = root / "coresim"
            dt_res = (
                cs
                / "Library/Developer/CoreSimulator/Profiles/DeviceTypes"
                / "iPhone 17e.simdevicetype/Contents/Resources"
            )
            dt_res.mkdir(parents=True)
            profile_path = dt_res / "profile.plist"
            profile_path.write_bytes(
                plistlib.dumps(
                    {
                        "name": "iPhone 17e",
                        "mainScreenWidth": 1170,
                        "mainScreenHeight": 2532,
                        "mainScreenScale": 3,
                        "modelIdentifier": "iPhone18,5",
                    }
                )
            )

            overlay = root / "prepared/overlay"
            overlay.mkdir(parents=True)
            manifest = {
                "runtime_root": str(rr),
                "runtime_version": "26.5",
                "runtime_build": "23F77",
                "coresim": {
                    "coresim_root": str(cs),
                    "coresimulator_version": "1051.55",
                    "device_profile_rel": str(profile_path.relative_to(cs)),
                    "device_type_name": "iPhone 17e",
                },
                "dyld_cache": {"path": str(root / "dyld-cache")},
                "catalog": {"catalog_sha256": "a" * 64, "entitlements_sha256": "b" * 64},
                "overlay": {"overlay_dir": str(overlay)},
                "ino_index": {"path": str(root / "prepared/ino-index.bin"), "entry_count": 1},
            }
            (root / "prepared/prepared-manifest.json").write_text(json.dumps(manifest))

            sess_fast = root / "sess-fast"
            sess_fast.mkdir()
            staged = in_container_boot.stage_boot_configurations(
                session_dir=sess_fast,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest,
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="fast",
                dyld_cache_darwin="/Volumes/SystemRoot/var/lib/xsim/dyld-cache",
                debug_logs=False,
            )
            deferred = staged["deferred_jobs"]
            assert isinstance(deferred, list)
            self.assertEqual(len(deferred), 7)
            self.assertTrue((sess_fast / "config/jobs/com.apple.diagnosticd.plist").is_file())
            self.assertFalse((sess_fast / "deferred-config/jobs/com.apple.diagnosticd.plist").exists())
            self._assert_ondemand_job(sess_fast / "config/jobs/com.apple.installcoordinationd.plist")
            diag_fast = plistlib.loads((sess_fast / "config/jobs/com.apple.diagnosticd.plist").read_bytes())
            self.assertIs(diag_fast["RunAtLoad"], False)
            bp = plistlib.loads((sess_fast / "config/launchd_bootstrap.plist").read_bytes())
            # The guest's architecture decides, not the host's: arm64 simulators also run on x86_64 Linux.
            self.assertEqual(bp["Bootstrap"]["BinaryOrderPreference"], "x86_64")
            in_container_boot.stage_boot_configurations(
                session_dir=sess_fast,
                runtime_root=rr,
                coresim_root=cs,
                manifest={**manifest, "simulator_arch": "arm64"},
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="fast",
                dyld_cache_darwin="/Volumes/SystemRoot/var/lib/xsim/dyld-cache",
                debug_logs=False,
            )
            bp_arm64 = plistlib.loads((sess_fast / "config/launchd_bootstrap.plist").read_bytes())
            self.assertEqual(bp_arm64["Bootstrap"]["BinaryOrderPreference"], "arm64")
            self.assertEqual(bp["Bootstrap"]["Self"]["XSIM_RUNTIME_HOST_INIT"], "0")
            self.assertNotIn("XSIM_RUNTIME_HOST_INIT", bp["Bootstrap"]["Child"])
            self.assertNotIn("DYLD_INSERT_LIBRARIES", bp["Bootstrap"]["Self"])
            self.assertNotIn("XSIM_METAL_HOST_BRIDGE", bp["Bootstrap"]["Self"])
            self.assertNotIn("DYLD_INSERT_LIBRARIES", bp["Bootstrap"]["Child"])
            self.assertIn("DYLD_INSERT_LIBRARIES", bp["Bootstrap"]["ChildDefaults"])
            self.assertEqual(
                bp["Bootstrap"]["Child"]["DYLD_SHARED_CACHE_DIR"],
                "/Volumes/SystemRoot/var/lib/xsim/dyld-cache",
            )
            self.assertEqual(bp["Bootstrap"]["Child"]["DYLD_SHARED_REGION"], "use")
            expected_walk_roots = (
                f"{in_container_boot.CONTAINER_SESSION_MOUNT}:"
                f"{in_container_boot.CONTAINER_OVERLAY_MOUNT}:"
                f"{in_container_boot.CONTAINER_CORESIM_MOUNT}:"
                f"{in_container_boot.CONTAINER_PREPARED_MOUNT}:"
                f"{in_container_boot.CONTAINER_DYLD_CACHE_MOUNT}:"
                f"{in_container_boot.CONTAINER_SOCKET_MOUNT}"
            )
            expected_ino_index = f"{in_container_boot.CONTAINER_PREPARED_MOUNT}/ino-index.bin"
            self.assertEqual(bp["Bootstrap"]["Self"]["XSIM_PATH_FROM_ID_WALK_ROOTS"], expected_walk_roots)
            self.assertEqual(bp["Bootstrap"]["Child"]["XSIM_PATH_FROM_ID_WALK_ROOTS"], expected_walk_roots)
            self.assertEqual(bp["Bootstrap"]["Self"]["XSIM_RUNTIME_INO_INDEX"], expected_ino_index)
            self.assertEqual(bp["Bootstrap"]["Child"]["XSIM_RUNTIME_INO_INDEX"], expected_ino_index)
            sb = plistlib.loads((sess_fast / "ui-config/jobs/com.apple.SpringBoard.plist").read_bytes())
            self.assertEqual(sb["EnvironmentVariables"]["XSIM_RUNTIME_HOST_INIT"], "1")
            self.assertEqual(sb["EnvironmentVariables"]["OS_ACTIVITY_MODE"], "off")
            # Apps and spawned programs write to the system log, daemons do not.
            for section in ("Child", "ChildDefaults"):
                self.assertNotIn("OS_ACTIVITY_MODE", bp["Bootstrap"][section])
            spawn_env = json.loads((sess_fast / "spawn-env.json").read_text())["env"]
            self.assertNotIn("OS_ACTIVITY_MODE", spawn_env)
            for label in ("com.apple.configd_sim", "com.apple.trustd", "com.apple.notifyd"):
                job = plistlib.loads((sess_fast / f"config/jobs/{label}.plist").read_bytes())
                self.assertEqual(job["EnvironmentVariables"]["OS_ACTIVITY_MODE"], "off", label)
            self.assertFalse((sess_fast / "config/jobs/com.apple.configd_sim.plist").is_symlink())
            self.assertFalse((sess_fast / "config/jobs/com.apple.trustd.plist").is_symlink())
            self.assertFalse((sess_fast / "config/jobs/com.apple.securityd.plist").is_symlink())
            self.assertFalse((sess_fast / "config/jobs/com.apple.distnoted.xpc.daemon.plist").is_symlink())
            self.assertFalse((sess_fast / "config/jobs/com.apple.geod.plist").exists())
            self.assertFalse((sess_fast / "deferred-config/jobs/com.apple.tccd.plist").is_symlink())
            self.assertFalse((sess_fast / "config/jobs/com.apple.tccd.plist").exists())
            self.assertFalse((sess_fast / "deferred-config/jobs/com.apple.FileProvider.plist").exists())
            self.assertFalse((sess_fast / "config/jobs/com.apple.FileProvider.plist").exists())
            self.assertFalse((sess_fast / "deferred-config/jobs/com.apple.chronod.plist").exists())
            self.assertFalse((sess_fast / "config/jobs/com.apple.chronod.plist").exists())
            self.assertFalse((sess_fast / "config/jobs/com.apple.locationd.plist").exists())
            self.assertFalse((sess_fast / "config/jobs/com.apple.navd.plist").exists())
            self.assertFalse((sess_fast / "deferred-config/jobs/com.apple.locationd.plist").exists())
            self.assertFalse((sess_fast / "deferred-config/jobs/com.apple.navd.plist").exists())
            cfg_host = plistlib.loads(
                (sess_fast / "config/jobs" / f"{in_container_boot.CONFIGD_HOST_ADAPTER_LABEL}.plist").read_bytes()
            )
            self.assertEqual(cfg_host["MachServices"], {"com.apple.SystemConfiguration.configd": True})
            self.assertEqual(
                cfg_host["ProgramArguments"],
                ["/Volumes/SystemRoot/usr/local/libexec/xsim/networking/xsim_configd_host"],
            )
            spawn_env = json.loads((sess_fast / "spawn-env.json").read_text())
            self.assertEqual(spawn_env["sim_label"], staged["sim_label"])
            self.assertEqual(spawn_env["overlay_darwin"], staged["overlay_darwin"])
            self.assertEqual(spawn_env["helpers_darwin"], "/Volumes/SystemRoot/usr/local/libexec/xsim/helpers")
            self.assertTrue(str(spawn_env["liblaunch_sim"]).endswith("/usr/lib/system/host/liblaunch_sim.dylib"))
            self.assertEqual(spawn_env["env"]["XSIM_RUNTIME_HOST_INIT"], "0")
            self.assertIn("DYLD_INSERT_LIBRARIES", spawn_env["env"])

            sess_full = root / "sess-full"
            sess_full.mkdir()
            staged_full = in_container_boot.stage_boot_configurations(
                session_dir=sess_full,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest,
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="full",
                dyld_cache_darwin=None,
                debug_logs=True,
            )
            bp_full = plistlib.loads((sess_full / "config/launchd_bootstrap.plist").read_bytes())
            self.assertNotIn("DYLD_SHARED_REGION", bp_full["Bootstrap"]["Child"])
            self.assertIn("DYLD_INSERT_LIBRARIES", bp_full["Bootstrap"]["Self"])
            self.assertNotIn("OS_ACTIVITY_MODE", bp_full["Bootstrap"]["Child"])
            self.assertFalse((sess_full / "config/jobs/com.apple.fontservicesd.plist").is_symlink())
            self.assertTrue((sess_full / "config/jobs/com.apple.fontservicesd.plist").is_file())
            self.assertTrue((sess_full / "config/jobs/com.apple.logd.plist").is_file())
            self.assertFalse((sess_full / "deferred-config/jobs/com.apple.logd.plist").exists())
            logd_pl = plistlib.loads((sess_full / "config/jobs/com.apple.logd.plist").read_bytes())
            self.assertIs(logd_pl["RunAtLoad"], False)
            for ondemand_label in in_container_boot.FULL_ONDEMAND_EAGER_JOBS:
                ondemand_dst = sess_full / "config/jobs" / f"{ondemand_label}.plist"
                self.assertFalse((sess_full / f"ui-config/jobs/{ondemand_label}.plist").exists())
                self.assertFalse((sess_full / f"deferred-config/jobs/{ondemand_label}.plist").exists())
                ondemand_pl = self._assert_ondemand_job(ondemand_dst)
                self.assertEqual(ondemand_pl["MachServices"], {f"{ondemand_label}.service": True})
            self.assertFalse((sess_full / "config/jobs/com.apple.dmd.plist").exists())
            deferred_full = staged_full["deferred_jobs"]
            assert isinstance(deferred_full, list)
            links = in_container_boot.DEFERRED_SYMLINK_JOBS + in_container_boot.FULL_DEFERRED_SYMLINK_JOBS
            self.assertCountEqual(deferred_full, links + deferred_ondemand)
            for label in links:
                self.assertFalse((sess_full / f"deferred-config/jobs/{label}.plist").is_symlink(), label)
            self.assertFalse((sess_full / "config/jobs/com.apple.tccd.plist").exists())
            self.assertFalse((sess_full / "config/jobs/com.apple.FileProvider.plist").exists())
            self.assertTrue((sess_full / "config/jobs/org.xsim.configd-host.plist").is_file())

            sess_cold = root / "sess-cold"
            sess_cold.mkdir()
            staged_cold = in_container_boot.stage_boot_configurations(
                session_dir=sess_cold,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest,
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="full",
                dyld_cache_darwin=None,
                debug_logs=False,
                device_unmigrated=True,
            )
            for label in self.HOME_DEPENDENCIES:
                self._assert_ondemand_job(sess_cold / f"ui-config/jobs/{label}.plist", run_at_load=True)
                self.assertTrue((sess_fast / f"config/jobs/{label}.plist").is_file())
            for sess in (sess_full, sess_cold):
                job = self._assert_ondemand_job(
                    sess / "config/first-frame/jobs/com.apple.chronod.plist", run_at_load=sess == sess_full
                )
                self.assertEqual(job["MachServices"], {"com.apple.chronod.service": True})
                self.assertFalse((sess / "deferred-config/jobs/com.apple.chronod.plist").exists())
                self.assertFalse((sess / "config/jobs/com.apple.chronod.plist").exists())
            migration = {"com.apple.tccd", "com.apple.managedconfiguration.profiled", "com.apple.accountsd"}
            cold_deferred = staged_cold["deferred_jobs"]
            assert isinstance(cold_deferred, list)
            self.assertCountEqual(cold_deferred, set(deferred_full) - migration)
            for label in migration:
                self._assert_ondemand_job(sess_cold / f"config/jobs/{label}.plist")
            jobs = sess_full / "deferred-config/jobs"
            self.assertCountEqual((path.stem for path in jobs.iterdir()), deferred_full)
            for label in deferred_ondemand:
                self.assertFalse((sess_full / f"config/jobs/{label}.plist").exists())
                for directory in (jobs, sess_cold / "deferred-config/jobs"):
                    job = self._assert_ondemand_job(directory / f"{label}.plist")
                    self.assertEqual(job["MachServices"], {f"{label}.service": True})
            cold_diag = plistlib.loads((sess_cold / "config/jobs/com.apple.diagnosticd.plist").read_bytes())
            self.assertIs(cold_diag["RunAtLoad"], False)
            cold_logd = plistlib.loads((sess_cold / "config/jobs/com.apple.logd.plist").read_bytes())
            self.assertIs(cold_logd["RunAtLoad"], False)
            cold_tccd = plistlib.loads((sess_cold / "config/jobs/com.apple.tccd.plist").read_bytes())
            self.assertIs(cold_tccd["RunAtLoad"], False)
            self.assertNotIn("KeepAlive", cold_tccd)
            cold_dmd = plistlib.loads((sess_cold / "deferred-config/jobs/com.apple.dmd.plist").read_bytes())
            self.assertNotIn("RunAtLoad", cold_dmd)

            self.assertFalse(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="full",
                    home_ready_exists=False,
                    home_seen_at=None,
                    wallpaper_seen_at=None,
                    now_mono=10.0,
                )
            )
            self.assertFalse(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="full",
                    home_ready_exists=False,
                    home_seen_at=10.0,
                    wallpaper_seen_at=12.0,
                    now_mono=12.0 + in_container_boot.DEFERRED_WALLPAPER_SETTLE_DELAY_S - 0.01,
                )
            )
            self.assertFalse(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="full",
                    home_ready_exists=False,
                    home_seen_at=10.0,
                    wallpaper_seen_at=12.0,
                    now_mono=12.0 + in_container_boot.DEFERRED_WALLPAPER_SETTLE_DELAY_S,
                    migration_ready=False,
                )
            )
            self.assertTrue(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="full",
                    home_ready_exists=False,
                    home_seen_at=10.0,
                    wallpaper_seen_at=12.0,
                    now_mono=12.0 + in_container_boot.DEFERRED_WALLPAPER_SETTLE_DELAY_S,
                    migration_ready=True,
                )
            )
            self.assertTrue(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="full",
                    home_ready_exists=False,
                    home_seen_at=10.0,
                    wallpaper_seen_at=12.0,
                    now_mono=10.0 + in_container_boot.DEFERRED_NO_WALLPAPER_FALLBACK_S,
                    migration_ready=False,
                )
            )
            self.assertFalse(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="full",
                    home_ready_exists=False,
                    home_seen_at=10.0,
                    wallpaper_seen_at=None,
                    now_mono=10.0 + in_container_boot.DEFERRED_NO_WALLPAPER_FALLBACK_S - 1.0,
                )
            )
            self.assertTrue(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="full",
                    home_ready_exists=False,
                    home_seen_at=10.0,
                    wallpaper_seen_at=None,
                    now_mono=10.0 + in_container_boot.DEFERRED_NO_WALLPAPER_FALLBACK_S,
                )
            )
            self.assertTrue(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="fast",
                    home_ready_exists=False,
                    home_seen_at=10.0,
                    wallpaper_seen_at=None,
                    now_mono=10.0,
                )
            )
            self.assertTrue(
                in_container_boot._should_trigger_deferred_jobs(
                    boot_profile="full",
                    home_ready_exists=True,
                    home_seen_at=None,
                    wallpaper_seen_at=None,
                    now_mono=10.0,
                )
            )

            captured_darling: dict[str, object] = {}

            def _fake_darling_run(
                cmd: list[str], **kwargs: object
            ) -> in_container_boot.subprocess.CompletedProcess[str]:
                captured_darling["cmd"] = cmd
                captured_darling["timeout"] = kwargs.get("timeout")
                return in_container_boot.subprocess.CompletedProcess(cmd, 0, "", "")

            with mock.patch.object(in_container_boot.subprocess, "run", side_effect=_fake_darling_run):
                res_sd = in_container_boot.run_darling(
                    Path("/tmp/prefix"),
                    "shutdown",
                    check=False,
                    timeout=2.0,
                )
            self.assertEqual(res_sd.returncode, 0)
            self.assertEqual(captured_darling["cmd"], ["darling", "shutdown"])
            self.assertEqual(captured_darling["timeout"], 2.0)

            self.assertEqual(boot_session.sanitize_power_owner("Xsim_Boot.01"), "xsim-boot-01")
            self.assertEqual(boot_session.sanitize_power_owner("___"), "xsim")
            self.assertEqual(len(boot_session.sanitize_power_owner("a" * 50)), 32)
            parsed = boot_session.parse_args(
                [
                    "--prepared-dir",
                    str(root / "prepared"),
                    "--session-dir",
                    str(sess_fast),
                    "--out-dir",
                    str(root / "out"),
                    "--standby-timeout-ms",
                    "2500",
                ]
            )
            self.assertEqual(parsed.standby_timeout_ms, 2500.0)
            self.assertFalse(parsed.software_ca)
            self.assertEqual(parsed.gpu_backend, "auto")
            self.assertEqual(parsed.settle_seconds, 0.0)
            self.assertEqual(parsed.boot_profile, "full")

            parsed_sw = boot_session.parse_args(
                [
                    "--prepared-dir",
                    str(root / "prepared"),
                    "--session-dir",
                    str(sess_fast),
                    "--out-dir",
                    str(root / "out"),
                    "--software-ca",
                    "--gpu-backend",
                    "lavapipe",
                    "--settle-seconds",
                    "12",
                ]
            )
            self.assertTrue(parsed_sw.software_ca)
            self.assertEqual(parsed_sw.gpu_backend, "lavapipe")
            self.assertEqual(parsed_sw.settle_seconds, 12.0)

            # Stage Metal-enabled boot configuration and check per-job CA overrides
            sess_metal = root / "sess-metal"
            sess_metal.mkdir()
            in_container_boot.stage_boot_configurations(
                session_dir=sess_metal,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest,
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="full",
                dyld_cache_darwin=None,
                debug_logs=False,
                metal_enabled=True,
                metal_target_prog="backboardd,SpringBoard",
            )
            bp_metal = plistlib.loads((sess_metal / "config/launchd_bootstrap.plist").read_bytes())
            self.assertEqual(bp_metal["Bootstrap"]["Child"]["XSIM_METAL_HOST_BRIDGE"], "1")
            self.assertEqual(
                bp_metal["Bootstrap"]["Child"]["XSIM_METAL_HOST_TARGET_PROG"],
                "backboardd,SpringBoard",
            )
            self.assertIn(
                in_container_boot.METAL_SIM_BRIDGE_DYLIB,
                bp_metal["Bootstrap"]["ChildDefaults"]["DYLD_INSERT_LIBRARIES"],
            )
            # A launched app exits at startup without the display compatibility library.
            spawn_metal = json.loads((sess_metal / "spawn-env.json").read_text())
            sb_metal = plistlib.loads((sess_metal / "ui-config/jobs/com.apple.SpringBoard.plist").read_bytes())
            for inserts in (
                bp_metal["Bootstrap"]["ChildDefaults"]["DYLD_INSERT_LIBRARIES"],
                spawn_metal["env"]["DYLD_INSERT_LIBRARIES"],
                sb_metal["EnvironmentVariables"]["DYLD_INSERT_LIBRARIES"],
            ):
                names = [Path(item).name for item in inserts.split(":")]
                self.assertEqual(names.count("XsimCASoftwareSim.dylib"), 1, names)
            manifest_stdio = {
                **manifest,
                "bridges": {"spawn_stdio_sim": {"path": str(root / "prepared/bridges/XsimSpawnStdioSim.dylib")}},
            }
            sess_stdio = root / "sess-stdio"
            sess_stdio.mkdir()
            in_container_boot.stage_boot_configurations(
                session_dir=sess_stdio,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest_stdio,
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="full",
                dyld_cache_darwin=None,
                debug_logs=False,
                metal_enabled=True,
            )
            bp_stdio = plistlib.loads((sess_stdio / "config/launchd_bootstrap.plist").read_bytes())
            self.assertTrue(
                bp_stdio["Bootstrap"]["ChildDefaults"]["DYLD_INSERT_LIBRARIES"].endswith(
                    "/Volumes/SystemRoot/var/lib/xsim/prepared/bridges/XsimSpawnStdioSim.dylib"
                )
            )
            self.assertNotIn("XSIM_CA_SOFTWARE_RENDERER", bp_metal["Bootstrap"]["Child"])
            self.assertNotIn("XSIM_CA_SOFTWARE_RENDERER", bp_metal["Bootstrap"]["Self"])
            bb_metal = plistlib.loads((sess_metal / "ui-config/jobs/com.apple.backboardd.plist").read_bytes())
            bootstrap = bp_metal["Bootstrap"]
            self.assertEqual([p.split("/")[-2] for p in bootstrap["Paths"]], ["config", "ui-config"])
            self.assertIn("chronod", bootstrap["ChildDefaults"]["XSIM_BG_NICE_PROGS"].split(","))
            child_libs = {Path(item).name for item in bootstrap["ChildDefaults"]["DYLD_INSERT_LIBRARIES"].split(":")}
            iosurface_daemons = {
                "com.apple.assetsd",
                "com.apple.photos.ImageConversionService",
                "com.apple.photos.VideoConversionService",
                "com.apple.TextInput.kbd",
            }
            net_proxy_daemons = {
                "com.apple.swcd",
                "com.apple.accountsd",
                "com.apple.Safari.SafeBrowsing.Service",
                "com.apple.Safari.History",
                "com.apple.webprivacyd",
                "com.apple.AppSSODaemon",
            }
            for path in sess_metal.glob("**/jobs/*.plist"):
                label = path.stem
                if label in ("com.apple.SpringBoard", in_container_boot.CONFIGD_HOST_ADAPTER_LABEL):
                    continue
                env = plistlib.loads(path.read_bytes())["EnvironmentVariables"]
                libs = {Path(item).name for item in env["DYLD_INSERT_LIBRARIES"].split(":")}
                if label in (
                    "com.apple.backboardd",
                    "com.apple.PosterBoard",
                    "com.apple.iconservices.iconservicesagent",
                ):
                    self.assertIn("XsimMetalHostSim.dylib", libs)
                    self.assertEqual("XsimHIDHostSim.dylib" in libs, label == "com.apple.backboardd")
                    self.assertNotIn("XsimSpawnStdioSim.dylib", libs)
                elif label in iosurface_daemons:
                    self.assertEqual(
                        libs,
                        child_libs
                        & {
                            "XsimRuntimeHostInitSim.dylib",
                            "XsimIOSurfaceHostSim.dylib",
                            "XsimXPCShmemSim.dylib",
                            # Without it, the surface library does not find the host.
                            "XsimMetalHostSim.dylib",
                        },
                        label,
                    )
                    self.assertEqual("XsimMetalHostSim.dylib" in libs, "XsimMetalHostSim.dylib" in child_libs, label)
                    self.assertEqual(env["XSIM_RUNTIME_HOST_INIT"], "0")
                elif label in net_proxy_daemons:
                    self.assertEqual(
                        libs,
                        child_libs & {"XsimRuntimeHostInitSim.dylib", "XsimNetProxySim.dylib"},
                        label,
                    )
                    self.assertEqual(env["XSIM_RUNTIME_HOST_INIT"], "0")
                else:
                    self.assertEqual(libs, {"XsimRuntimeHostInitSim.dylib"}, label)
                    self.assertEqual(env["XSIM_RUNTIME_HOST_INIT"], "0")
            self.assertEqual(bb_metal["EnvironmentVariables"]["XSIM_CA_SOFTWARE_RENDERER"], "0")
            sb_plist = plistlib.loads((sess_metal / "ui-config/jobs/com.apple.SpringBoard.plist").read_bytes())
            self.assertEqual(sb_plist["EnvironmentVariables"]["XSIM_CA_SOFTWARE_RENDERER"], "1")
            for minimal_job in (
                sess_metal / "ui-config/jobs/com.apple.runningboardd.plist",
                sess_metal / "config/jobs/com.apple.notifyd.plist",
            ):
                job_plist = plistlib.loads(minimal_job.read_bytes())
                self.assertNotIn("XSIM_CA_SOFTWARE_RENDERER", job_plist["EnvironmentVariables"])

            manifest_audio = {
                **manifest,
                "bridges": {
                    "spawn_stdio_sim": {"path": str(root / "prepared/bridges/XsimSpawnStdioSim.dylib")},
                    "audio_host_sim": {"path": str(root / "prepared/bridges/XsimAudioHostSim.dylib")},
                },
            }
            sess_audio = root / "sess-audio"
            sess_audio.mkdir()
            in_container_boot.stage_boot_configurations(
                session_dir=sess_audio,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest_audio,
                udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
                boot_profile="full",
                dyld_cache_darwin="/Volumes/SystemRoot/var/lib/xsim/dyld-cache",
                debug_logs=False,
                metal_enabled=True,
            )
            bp_audio = plistlib.loads((sess_audio / "config/launchd_bootstrap.plist").read_bytes())
            self.assertNotIn("DYLD_INSERT_LIBRARIES", bp_audio["Bootstrap"]["Child"])
            audio_sim_inject = bp_audio["Bootstrap"]["ChildDefaults"]["DYLD_INSERT_LIBRARIES"]
            audio_bridge = "/Volumes/SystemRoot/var/lib/xsim/prepared/bridges/XsimAudioHostSim.dylib"
            self.assertEqual(audio_sim_inject.split(":").count(audio_bridge), 1)
            sb_audio = plistlib.loads((sess_audio / "ui-config/jobs/com.apple.SpringBoard.plist").read_bytes())
            sb_insert = sb_audio["EnvironmentVariables"]["DYLD_INSERT_LIBRARIES"]
            self.assertEqual(sb_insert, audio_sim_inject)
            spawn_env_audio = json.loads((sess_audio / "spawn-env.json").read_text())
            self.assertEqual(spawn_env_audio["env"]["DYLD_INSERT_LIBRARIES"], audio_sim_inject)

            # Verify IconsCache ownership logic and gpud binary resolution
            data_dir = root / "device-data"
            data_dir.mkdir()
            self.assertFalse(in_container_boot.ensure_icons_cache_ownership(data_dir))
            cache_dir = data_dir / in_container_boot.ICONS_CACHE_REL
            cache_dir.mkdir(parents=True)
            nested_dir = cache_dir / "v1"
            nested_dir.mkdir()
            top_icon = cache_dir / "entry.isdata"
            nested_icon = nested_dir / "entry.isdata"
            top_icon.write_bytes(b"icon")
            nested_icon.write_bytes(b"icon")
            os.chmod(cache_dir, 0o700)
            os.chmod(nested_dir, 0o700)
            os.chmod(top_icon, 0o600)
            os.chmod(nested_icon, 0o600)
            with (
                mock.patch("os.geteuid", return_value=0),
                mock.patch("subprocess.run") as run_mock,
                mock.patch("os.chown") as chown,
            ):
                self.assertTrue(in_container_boot.ensure_icons_cache_ownership(data_dir))
                run_mock.assert_called_once_with(["chown", "-Rh", "240:1000", str(cache_dir)], check=True)
                chown.assert_called_once_with(cache_dir.parent / ".xsim-icons-owned", 240, 1000)
            self.assertEqual(stat.S_IMODE(cache_dir.stat().st_mode), 0o775)
            self.assertEqual(stat.S_IMODE(nested_dir.stat().st_mode), 0o775)
            self.assertEqual(stat.S_IMODE(top_icon.stat().st_mode), 0o664)
            self.assertEqual(stat.S_IMODE(nested_icon.stat().st_mode), 0o664)

            fake_gpud = root / "fake-gpud"
            fake_gpud.write_text("#!/bin/sh\n")
            os.chmod(fake_gpud, 0o755)
            self.assertEqual(boot_session.resolve_gpud_binary(fake_gpud), fake_gpud.resolve())
            env_gpud = root / "env-gpud"
            env_gpud.write_text("#!/bin/sh\n")
            os.chmod(env_gpud, 0o755)
            with mock.patch.dict(os.environ, {"XSIM_GPUD_BIN": str(env_gpud)}):
                self.assertEqual(boot_session.resolve_gpud_binary(None), env_gpud.resolve())

            # Test OCI command generation on both engines
            for engine in ("podman", "docker"):
                argv = boot_session.build_session_container_argv(
                    engine=engine,
                    image=common.DEFAULT_IMAGE,
                    session_id="test-boot",
                    prepared_dir=root / "prepared",
                    session_dir=sess_fast,
                    socket_dir=root / "sock",
                )
                self.assertEqual(argv[0], engine)
                self.assertNotIn("--privileged", argv)
                self.assertFalse(any("/dev/dri" in tok or "nvidia" in tok for tok in argv))
                self.assertTrue(any("XSIM_CATALOG_PATH=" in tok for tok in argv))
                self.assertIn(f"XSIM_IOKIT_POWER_BRIDGE={common.CONTAINER_SOCKET_MOUNT}/power.sock", argv)
                self.assertIn("DSERVER_LOG_LEVEL=warning", argv)
                self.assertIn("full", argv)
                sock_suffix = ":rw,Z" if engine == "podman" else ":rw"
                self.assertTrue(any(tok.endswith(f":{common.CONTAINER_SOCKET_MOUNT}{sock_suffix}") for tok in argv))
                self.assertIn(f"{rr}:{common.CONTAINER_OVERLAY_MOUNT}:ro", argv)
                self.assertIn(
                    f"{overlay / 'usr/lib/system'}:{common.CONTAINER_OVERLAY_MOUNT}/usr/lib/system:ro",
                    argv,
                )
                self.assertNotIn(f"{overlay}:{common.CONTAINER_OVERLAY_MOUNT}:ro", argv)
                self.assertNotIn(
                    f"{rr / 'Applications'}:{common.CONTAINER_OVERLAY_MOUNT}/Applications:ro",
                    argv,
                )
                for filename, target in (
                    ("in_container_boot.py", common.CONTAINER_BOOT_SCRIPT_MOUNT),
                    ("in_container_boot_readiness.py", common.CONTAINER_BOOT_READINESS_MOUNT),
                ):
                    self.assertIn(f"{boot_session.RUNTIME_DIR / filename}:{target}:ro", argv)

                argv_metal = boot_session.build_session_container_argv(
                    engine=engine,
                    image=common.DEFAULT_IMAGE,
                    session_id="test-metal",
                    prepared_dir=root / "prepared",
                    session_dir=sess_metal,
                    socket_dir=root / "sock",
                    metal_enabled=True,
                    metal_target_prog="backboardd",
                )
                self.assertNotIn("--privileged", argv_metal)
                self.assertFalse(any("/dev/dri" in tok or "nvidia" in tok for tok in argv_metal))
                self.assertIn("--metal-socket", argv_metal)
                self.assertIn(f"{common.CONTAINER_SOCKET_MOUNT}/gpud.sock", argv_metal)
                self.assertIn("--metal-target-prog", argv_metal)
                self.assertIn("backboardd", argv_metal)

    def test_runtime_ino_index_build_and_reuse(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr = root / "RuntimeRoot"
            ext_dir = rr / "System/Library/ExtensionKit/Extensions"
            ext_dir.mkdir(parents=True)
            app_dir = rr / "Applications/MobileCal.app/PlugIns"
            app_dir.mkdir(parents=True)
            target_bin = ext_dir / "MercuryPosterExtension.appex"
            target_bin.write_bytes(b"appex")
            cal_widget = app_dir / "CalendarWidgetExtension.appex"
            cal_widget.write_bytes(b"widget")
            symlink_entry = rr / "LatestCal"
            symlink_entry.symlink_to("Applications/MobileCal.app")

            idx_path = root / "ino-index.bin"
            info = prepare_runtime.build_runtime_ino_index(rr, idx_path)
            self.assertEqual(info["root_ino"], rr.stat().st_ino)
            raw = idx_path.read_bytes()
            self.assertEqual(info["size_bytes"], len(raw))

            magic, version, reserved, root_ino, count, strings_bytes = struct.unpack_from(
                prepare_runtime.INO_INDEX_HEADER_FMT,
                raw,
                0,
            )
            self.assertEqual(magic, b"XSIMINO1")
            self.assertEqual(version, 1)
            self.assertEqual(reserved, 0)
            self.assertEqual(root_ino, rr.stat().st_ino)
            self.assertEqual(count, info["entry_count"])
            self.assertEqual(40 + count * 16 + strings_bytes, len(raw))

            recs_offset = 40
            str_base = recs_offset + count * 16
            parsed: list[tuple[int, str]] = []
            for i in range(count):
                ino, path_off, path_len = struct.unpack_from("<QII", raw, recs_offset + i * 16)
                rel_bytes = raw[str_base + path_off : str_base + path_off + path_len]
                self.assertEqual(raw[str_base + path_off + path_len], 0)
                parsed.append((ino, rel_bytes.decode("utf-8")))

            self.assertEqual(parsed, sorted(parsed, key=lambda item: (item[0], item[1].encode("utf-8"))))
            rel_map = {rel: ino for ino, rel in parsed}
            self.assertEqual(rel_map[""], rr.stat().st_ino)
            self.assertEqual(
                rel_map["System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex"],
                target_bin.lstat().st_ino,
            )
            self.assertEqual(
                rel_map["Applications/MobileCal.app/PlugIns/CalendarWidgetExtension.appex"],
                cal_widget.lstat().st_ino,
            )
            self.assertEqual(rel_map["LatestCal"], symlink_entry.lstat().st_ino)

            # Reuse skips rewrite when root_ino and file size match
            os.chmod(idx_path, 0o600)
            stale_marker = 1234567890
            os.utime(idx_path, ns=(stale_marker, stale_marker))
            info_reuse = prepare_runtime.build_runtime_ino_index(rr, idx_path)
            self.assertEqual(info_reuse["entry_count"], count)
            self.assertEqual(idx_path.stat().st_mtime_ns, stale_marker)

            # Adding an entry with force=True rebuilds the index
            extra = rr / "ExtraFile"
            extra.write_bytes(b"extra")
            info_rebuilt = prepare_runtime.build_runtime_ino_index(rr, idx_path, force=True)
            self.assertEqual(info_rebuilt["entry_count"], count + 1)

    def test_dyld_cache_files_belong_to_one_architecture(self) -> None:
        for arch, other in (("x86_64", "arm64"), ("arm64", "x86_64")):
            with self.subTest(arch=arch), tempfile.TemporaryDirectory() as tmp:
                cache_dir = Path(tmp)
                with self.assertRaisesRegex(FileNotFoundError, "dyld shared cache"):
                    prepare_runtime.verify_dyld_cache_dir(cache_dir)
                files = prepare_runtime.DYLD_CACHES[arch].files
                for name in files:
                    self.assertTrue(name.startswith(f"dyld_sim_shared_cache_{arch}"))
                    (cache_dir / name).write_bytes(b"cache")
                info = prepare_runtime.verify_dyld_cache_dir(cache_dir)
                assert info is not None
                sizes = info["files"]
                assert isinstance(sizes, dict)
                self.assertEqual((info["arch"], tuple(sizes)), (arch, files))
                (cache_dir / files[-1]).unlink()
                with self.assertRaisesRegex(FileNotFoundError, re.escape(files[-1])):
                    prepare_runtime.verify_dyld_cache_dir(cache_dir)
                (cache_dir / files[-1]).write_bytes(b"cache")
                (cache_dir / prepare_runtime.DYLD_CACHES[other].files[0]).write_bytes(b"cache")
                with self.assertRaisesRegex(ValueError, "x86_64 and arm64"):
                    prepare_runtime.verify_dyld_cache_dir(cache_dir)

    def test_dyld_cache_header_names_its_architecture(self) -> None:
        self.assertEqual(prepare_runtime.DYLD_CACHES["x86_64"].magic, b"dyld_v1  x86_64")
        self.assertEqual(prepare_runtime.DYLD_CACHES["arm64"].magic, b"dyld_v1   arm64")
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "dyld_sim_shared_cache_arm64"
            cache.write_bytes(b"dyld_v1  x86_64".ljust(512, b"\0"))
            with self.assertRaisesRegex(ValueError, "header magic"):
                prepare_runtime.verify_dyld_cache_matches_runtime(cache.parent, Path(tmp), "arm64")
            cache.write_bytes(b"dyld_v1   arm64".ljust(512, b"\0"))
            with self.assertRaisesRegex(ValueError, "image table"):
                prepare_runtime.verify_dyld_cache_matches_runtime(cache.parent, Path(tmp), "arm64")

    def test_verify_dyld_cache_matches_runtime(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr = root / "RuntimeRoot"
            objc = rr / "usr/lib/libobjc.A.dylib"
            dyld = rr / "usr/lib/system/libdyld.dylib"
            objc.parent.mkdir(parents=True)
            dyld.parent.mkdir(parents=True)
            objc.write_bytes(b"objc")
            dyld.write_bytes(b"dyld")
            st_objc = objc.stat()
            st_dyld = dyld.stat()

            cache_dir = root / "dyld-cache"
            cache_dir.mkdir()
            str_base = 512 + 64
            p1 = b"/usr/lib/libobjc.A.dylib\x00"
            p2 = b"/usr/lib/system/libdyld.dylib\x00"
            hdr = bytearray(512)
            hdr[:15] = b"dyld_v1  x86_64"
            struct.pack_into("<2I", hdr, 0x1C0, 512, 2)
            rec1 = struct.pack("<QQQII", 0, int(st_objc.st_mtime), st_objc.st_ino, str_base, 0)
            rec2 = struct.pack("<QQQII", 0, int(st_dyld.st_mtime), st_dyld.st_ino, str_base + len(p1), 0)
            (cache_dir / "dyld_sim_shared_cache_x86_64").write_bytes(bytes(hdr) + rec1 + rec2 + p1 + p2)

            verified = prepare_runtime.verify_dyld_cache_matches_runtime(cache_dir, rr, "x86_64")
            self.assertEqual(verified["images_count"], 2)

            # Replacing libobjc.A.dylib changes its inode, so verification must reject the stale cache.
            objc2 = rr / "usr/lib/libobjc.A.dylib.new"
            objc2.write_bytes(b"objc2")
            objc2.replace(objc)
            with self.assertRaises(ValueError):
                prepare_runtime.verify_dyld_cache_matches_runtime(cache_dir, rr, "x86_64")

    def test_prepare_runtime_cli_dyld_cache_flags(self) -> None:
        args = prepare_runtime.parse_args(
            [
                "--runtime-root",
                "/tmp/rr",
                "--coresim-root",
                "/tmp/cs",
                "--catalog-dir",
                "/tmp/cat",
                "--out-dir",
                "/tmp/out",
                "--build-dyld-cache",
                "--sim-resources-dir",
                "/tmp/res",
            ]
        )
        self.assertTrue(args.build_dyld_cache)
        self.assertFalse(args.rebuild_dyld_cache)
        self.assertEqual(args.sim_resources_dir, Path("/tmp/res"))
        with self.assertRaises(ValueError):
            prepare_runtime.prepare_runtime(
                out_dir=Path("/tmp/out"),
                coresim_root=Path("/tmp/cs"),
                runtime_root=Path("/tmp/rr"),
                catalog_dir=Path("/tmp/cat"),
                dyld_cache_dir=Path("/tmp/dc"),
                build_dyld_cache=True,
            )

    def _stage_fixture(self, root: Path) -> tuple[Path, Path, dict]:
        """Create (once per `root`) a minimal RuntimeRoot/CoreSim tree; return `(rr, cs, manifest)`."""
        rr = root / "prepared/RuntimeRoot"
        cs = root / "coresim"
        manifest = {
            "runtime_version": "26.5",
            "runtime_build": "23F77",
            "coresim": {
                "device_profile_rel": "dt/Contents/Resources/profile.plist",
                "device_type_name": "iPhone 17e",
            },
        }
        if rr.exists():
            return rr, cs, manifest
        daemons = rr / "System/Library/LaunchDaemons"
        angels = rr / "System/Library/LaunchAngels"
        daemons.mkdir(parents=True)
        angels.mkdir(parents=True)
        labels = (
            *in_container_boot.REWRITTEN_BASE_JOBS,
            *in_container_boot.CORE_SYMLINK_JOBS,
            *in_container_boot.DEFERRED_SYMLINK_JOBS,
            *in_container_boot.FULL_ONLY_SYMLINK_JOBS,
            "com.apple.logd",
        )
        for label in labels:
            payload = {"Label": label, "Program": f"/usr/libexec/{label}", "RunAtLoad": True}
            (daemons / f"{label}.plist").write_bytes(plistlib.dumps(payload))
        for label in in_container_boot.UI_JOBS:
            parent_dir = angels if label == "com.apple.SpringBoard" else daemons
            (parent_dir / f"{label}.plist").write_bytes(
                plistlib.dumps({"Label": label, "ProgramArguments": [f"/usr/libexec/{label}"]})
            )
        res = cs / "dt/Contents/Resources"
        res.mkdir(parents=True)
        (res / "profile.plist").write_bytes(
            plistlib.dumps(
                {
                    "name": "iPhone 17e",
                    "mainScreenWidth": 1170,
                    "mainScreenHeight": 2532,
                    "mainScreenScale": 3,
                    "modelIdentifier": "iPhone18,5",
                }
            )
        )
        return rr, cs, manifest

    def _stage(
        self,
        root: Path,
        name: str,
        host_tz: str | None = None,
        *,
        device_unmigrated: bool = False,
        boot_profile: str = "full",
    ) -> Path:
        rr, cs, manifest = self._stage_fixture(root)
        sess = root / name
        sess.mkdir(exist_ok=True)
        in_container_boot.stage_boot_configurations(
            session_dir=sess,
            runtime_root=rr,
            coresim_root=cs,
            manifest=manifest,
            udid="43b7326b-fa62-45de-8bdf-7836e1d245ca",
            boot_profile=boot_profile,
            dyld_cache_darwin=None,
            debug_logs=False,
            host_tz=host_tz,
            device_unmigrated=device_unmigrated,
        )
        return sess

    def test_installcoordinationd_available_before_springboard_on_demand(self) -> None:
        label = "com.apple.installcoordinationd"
        program = "/System/Library/PrivateFrameworks/InstallCoordination.framework/Support/installcoordinationd"
        services = {label: True, f"{label}.CacheDelete": True, "com.apple.InstallProgress.xpc": True}
        job = {
            "Label": label,
            "ProgramArguments": [program],
            "UserName": "mobile",
            "MachServices": services,
            "KeepAlive": {"PathState": {"/private/var/PendingWork.plist": True}},
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr, _, _ = self._stage_fixture(root)
            source = rr / f"System/Library/LaunchDaemons/{label}.plist"
            source.write_bytes(plistlib.dumps(job))
            for cold in (True, False):
                sess = self._stage(root, f"boot-{cold}", device_unmigrated=cold)
                staged = self._assert_ondemand_job(sess / f"config/jobs/{label}.plist")
                self.assertEqual(staged["MachServices"], services)
                self.assertEqual(staged["UserName"], "mobile")
                self.assertEqual(staged["ProgramArguments"], [f"/Volumes/SystemRoot/var/lib/xsim/overlay{program}"])
                self.assertEqual(staged["EnvironmentVariables"]["XSIM_RUNTIME_HOST_INIT"], "0")
                self.assertFalse((sess / f"deferred-config/jobs/{label}.plist").exists())
            self.assertEqual(plistlib.loads(source.read_bytes()), job)

    def test_unmigrated_locationd_is_deferred(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            sess = self._stage(Path(tmp), "cold", device_unmigrated=True)
            self._assert_ondemand_job(sess / "deferred-config/jobs/com.apple.locationd.plist")
            self.assertFalse((sess / "config/jobs/com.apple.locationd.plist").exists())

    def test_locationd_deferred_and_navd_on_demand(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("XSIM_CAPTURE_UI_DAEMON_LOGS", None)
            sess = self._stage(Path(tmp), "full")
            self._assert_ondemand_job(sess / "deferred-config/jobs/com.apple.locationd.plist")
            self.assertFalse((sess / "config/jobs/com.apple.locationd.plist").exists())
            self._assert_ondemand_job(sess / "deferred-config/jobs/com.apple.navd.plist")
            self.assertFalse((sess / "config/jobs/com.apple.navd.plist").exists())
            self.assertEqual(in_container_boot.DEFERRED_WALLPAPER_SETTLE_DELAY_S, 0.05)

    def test_host_readiness_poll(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            logs = Path(tmp)
            service = ("display", "label", "display ready", [], [])

            def publish(delay: float) -> None:
                self.assertEqual(delay, 0.005)
                (logs / "display.log").write_text("display ready")

            with mock.patch.object(in_container_boot.time, "sleep", side_effect=publish) as sleep:
                timings = in_container_boot.wait_for_host_services_ready(logs_dir=logs, services=[service])
            sleep.assert_called_once_with(0.005)
            self.assertIn("display", timings)

    def test_audio_ondemand_preserves_services_and_injection(self) -> None:
        label = "com.apple.audio.systemsoundserver-simd"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr, _, _ = self._stage_fixture(root)
            source = rr / f"System/Library/LaunchDaemons/{label}.plist"
            job = {
                "Label": label,
                "RunAtLoad": True,
                "KeepAlive": True,
                "StartInterval": 60,
                "MachServices": {"audio.service": True},
                "ProgramArguments": ["/usr/libexec/systemsoundserver-simd"],
            }
            source.write_bytes(plistlib.dumps(job))
            with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", str(root / "prepared")):
                absent = self._stage(root, "no-audio")
                self.assertFalse((absent / f"config/jobs/{label}.plist").exists())
                bridge = root / "prepared/bridges/XsimAudioHostSim.dylib"
                bridge.parent.mkdir()
                bridge.touch()
                sess = self._stage(root, "audio")
            staged = self._assert_ondemand_job(sess / f"config/jobs/{label}.plist")
            self.assertEqual(staged["MachServices"], job["MachServices"])
            self.assertIn(bridge.name, staged["EnvironmentVariables"]["DYLD_INSERT_LIBRARIES"])
            self.assertEqual(staged["EnvironmentVariables"]["XSIM_AUDIO_HOST_BRIDGE"], "1")
            self.assertEqual(plistlib.loads(source.read_bytes()), job)

    def test_initial_full_boot_overlaps_daemon_startup_with_migration(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr, _, _ = self._stage_fixture(root)
            early = ("com.apple.mobile.installd", "com.apple.securityd")
            jobs = {}
            for label in (*early, "com.apple.trustd"):
                source = rr / f"System/Library/LaunchDaemons/{label}.plist"
                job = {"Label": label, "MachServices": {label: True}, "KeepAlive": {"SuccessfulExit": False}}
                source.write_bytes(plistlib.dumps(job))
                jobs[label] = (source, job)
            for profile, cold in (("full", True), ("full", False), ("fast", True), ("fast", False)):
                stage = self._stage(root, f"{profile}-{cold}", device_unmigrated=cold, boot_profile=profile)
                for label, (source, job) in jobs.items():
                    payload = plistlib.loads((stage / f"config/jobs/{label}.plist").read_bytes())
                    if cold and profile == "full" and label in early:
                        self.assertIs(payload.get("RunAtLoad"), True, label)
                    else:
                        self.assertNotIn("RunAtLoad", payload)
                    self.assertEqual(payload["MachServices"], job["MachServices"])
                    self.assertEqual(payload["KeepAlive"], job["KeepAlive"])
                    self.assertEqual(plistlib.loads(source.read_bytes()), job)

    def test_launch_services_dependencies_start_with_bootstrap(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr, _, _ = self._stage_fixture(root)
            labels = ("com.apple.cfprefsd.xpc.daemon", "com.apple.containermanagerd", "com.apple.lsd")
            system_containers = "com.apple.containermanagerd.system"
            for label in (*labels, system_containers):
                source = rr / f"System/Library/LaunchDaemons/{label}.plist"
                source.write_bytes(plistlib.dumps({"Label": label, "MachServices": {label: True}}))
            for cold in (True, False):
                stage = self._stage(root, str(cold), device_unmigrated=cold)
                boot = plistlib.loads((stage / "config/launchd_bootstrap.plist").read_bytes())["Bootstrap"]
                spawn = json.loads((stage / "spawn-env.json").read_text())["env"]
                for env in (boot["Self"], boot["Child"], boot["ChildDefaults"], spawn):
                    self.assertNotIn("LS_ENABLE_BUNDLE_LOCALIZATION_CACHING", env)
                for label in labels:
                    job = plistlib.loads((stage / f"config/jobs/{label}.plist").read_bytes())
                    self.assertIs(job["RunAtLoad"], True)
                    self.assertEqual(job["MachServices"], {label: True})
                    self.assertNotIn("KeepAlive", job)
                    policy = job["EnvironmentVariables"].get("LS_ENABLE_BUNDLE_LOCALIZATION_CACHING")
                    self.assertEqual(policy, "0" if cold and label == "com.apple.lsd" else None)
                self._assert_ondemand_job(stage / "config/jobs/com.apple.installcoordinationd.plist")
                # It shares Containers/Staging with containermanagerd, which empties that folder as it starts.
                job = plistlib.loads((stage / f"config/jobs/{system_containers}.plist").read_bytes())
                self.assertNotIn("RunAtLoad", job)
                self.assertEqual(job["MachServices"], {system_containers: True})

    def test_warm_full_starts_home_dependencies_with_ui(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"XSIM_CAPTURE_UI_DAEMON_LOGS": "0"}):
            sess = self._stage(Path(tmp), "quiet")
            self._assert_ondemand_job(sess / "config/first-frame/jobs/com.apple.chronod.plist", run_at_load=True)
            self.assertFalse((sess / "config/jobs/com.apple.chronod.plist").exists())
            self.assertFalse((sess / "ui-config/jobs/com.apple.chronod.plist").exists())
            for label in self.HOME_DEPENDENCIES:
                self.assertFalse((sess / f"config/jobs/{label}.plist").exists(), label)
                self.assertFalse((sess / f"deferred-config/jobs/{label}.plist").exists(), label)
                job = self._assert_ondemand_job(sess / f"ui-config/jobs/{label}.plist", run_at_load=True)
                self.assertEqual(job["Label"], label)
                self.assertNotIn("StandardErrorPath", job)

    def test_logverbose_lets_every_program_log_debug_messages(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            for name, settings, mode in (("quiet", {}, "off"), ("verbose", {"System": {"Enable": "debug"}}, "debug")):
                folder = Path(tmp) / name / "device/data/Library/Preferences/Logging"
                folder.mkdir(parents=True)
                (folder / "com.apple.system.logging.plist").write_bytes(plistlib.dumps(settings))
                sess = self._stage(Path(tmp), name)
                bootstrap = plistlib.loads((sess / "config/launchd_bootstrap.plist").read_bytes())["Bootstrap"]
                self.assertEqual(bootstrap["Self"]["OS_ACTIVITY_MODE"], mode)
                self.assertEqual(bootstrap["ChildDefaults"].get("OS_ACTIVITY_MODE", "off"), mode)
                job = plistlib.loads((sess / "ui-config/jobs/com.apple.SpringBoard.plist").read_bytes())
                self.assertEqual(job["EnvironmentVariables"]["OS_ACTIVITY_MODE"], mode)

    def test_capture_ui_daemon_logs_preserves_home_staging(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"XSIM_CAPTURE_UI_DAEMON_LOGS": "1"}):
            root = Path(tmp)
            sess = self._stage(root, "capture")
            cold = self._stage(root, "cold", device_unmigrated=True)
            logs = "/Volumes/SystemRoot/var/lib/xsim/session/logs"
            for stage in (sess, cold):
                job = self._assert_ondemand_job(
                    stage / "config/first-frame/jobs/com.apple.chronod.plist", run_at_load=stage == sess
                )
                self.assertEqual(job["StandardErrorPath"], f"{logs}/com.apple.chronod.stderr.log")
            for label in self.HOME_DEPENDENCIES:
                self.assertFalse((sess / f"config/jobs/{label}.plist").exists(), label)
                job = self._assert_ondemand_job(sess / f"ui-config/jobs/{label}.plist", run_at_load=True)
                self.assertEqual(job["StandardOutPath"], f"{logs}/{label}.stdout.log")
                self.assertEqual(job["StandardErrorPath"], f"{logs}/{label}.stderr.log")
                self.assertNotIn("OS_ACTIVITY_MODE", job["EnvironmentVariables"])
                self.assertEqual(job["EnvironmentVariables"]["ACTIVITY_LOG_STDERR"], "1")
                self.assertNotIn("OBJC_PRINT_EXCEPTION_THROW", job["EnvironmentVariables"])
                cold_job = plistlib.loads((cold / f"ui-config/jobs/{label}.plist").read_bytes())
                self.assertEqual(cold_job["StandardErrorPath"], f"{logs}/{label}.stderr.log")
                self.assertIs(cold_job["RunAtLoad"], True)
            self.assertFalse((sess / "config/jobs/com.apple.systemstatusd.plist").is_symlink())

    def test_host_tz_validation_positive_and_negative(self) -> None:
        for ok in ("UTC", "Europe/Paris", "Etc/GMT+5", "America/Argentina/Buenos_Aires"):
            self.assertTrue(in_container_boot.is_valid_tz_name(ok), ok)
        for bad in ("", "/etc/passwd", "../x", "a/../b", "a//b", "a/", "a b", "a.b", "Zürich", "A" * 65):
            self.assertFalse(in_container_boot.is_valid_tz_name(bad), bad)
        with tempfile.TemporaryDirectory() as tmp:
            zi = Path(tmp)
            (zi / "Europe").mkdir()
            (zi / "Europe/Paris").write_bytes(b"TZif")
            self.assertEqual(in_container_boot.resolve_host_tz("Europe/Paris", zi), ("Europe/Paris", None))
            self.assertEqual(in_container_boot.resolve_host_tz(None, zi), ("UTC", None))
            for bad in ("../../etc/passwd", "Mars/Olympus", "Europe/Paris;reboot"):
                zone, warning = in_container_boot.resolve_host_tz(bad, zi)
                self.assertEqual(zone, "UTC", bad)
                self.assertIsNotNone(warning, bad)

    def test_stage_timezone_links_localtime_and_replaces_stale_zone(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            zi = root / "zoneinfo"
            for zone in ("Europe/Paris", "Asia/Tokyo"):
                (zi / zone).parent.mkdir(parents=True, exist_ok=True)
                (zi / zone).write_bytes(f"TZif-{zone}".encode())
            prefix = root / "prefix"
            in_container_boot.stage_timezone(prefix, "Europe/Paris", zi)
            target = "/var/db/timezone/zoneinfo/Europe/Paris"
            for link in (
                prefix / "private/var/db/timezone/localtime",
                prefix / "var/db/timezone/localtime",
                prefix / "private/etc/localtime",
            ):
                self.assertTrue(link.is_symlink())
                self.assertEqual(os.readlink(link), target)
            self.assertTrue((prefix / "var/db/timezone/zoneinfo").is_symlink())
            self.assertEqual(os.readlink(prefix / "var/db/timezone/zoneinfo"), "/usr/share/zoneinfo")
            copied = prefix / "private/var/db/timezone/zoneinfo/Europe/Paris"
            self.assertEqual(copied.read_bytes(), b"TZif-Europe/Paris")
            self.assertEqual(stat.S_IMODE(copied.stat().st_mode), 0o644)
            self.assertEqual(stat.S_IMODE((prefix / "private/var/db/timezone").stat().st_mode), 0o755)
            with (
                mock.patch("shutil.rmtree") as remove,
                mock.patch("os.walk") as walk,
                mock.patch("shutil.copyfile") as copy,
            ):
                in_container_boot.stage_timezone(prefix, "Europe/Paris", zi)
                remove.assert_not_called()
                walk.assert_not_called()
                copy.assert_not_called()
            (prefix / "private/etc/localtime").unlink()
            (prefix / "usr/share/zoneinfo/Europe/Paris").write_bytes(b"stale")
            in_container_boot.stage_timezone(prefix, "Europe/Paris", zi)
            self.assertEqual(os.readlink(prefix / "private/etc/localtime"), target)
            self.assertEqual((prefix / "usr/share/zoneinfo/Europe/Paris").read_bytes(), copied.read_bytes())
            in_container_boot.stage_timezone(prefix, "Asia/Tokyo", zi)
            self.assertFalse((prefix / "private/var/db/timezone/zoneinfo/Europe").exists())
            self.assertEqual(os.readlink(prefix / "private/etc/localtime"), "/var/db/timezone/zoneinfo/Asia/Tokyo")

    def test_arm64_framebuffer_listener_loads_the_library_it_can_run(self) -> None:
        """Apple's macOS SimFramebuffer has x86_64 and arm64e slices only, and the simulator's copy has arm64."""
        framework = "/Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/"
        macos = framework + "Frameworks/SimFramebuffer.framework/Versions/A/SimFramebuffer"
        simulator = framework + (
            "Resources/Platforms/iphoneos/Library/PrivateFrameworks/SimFramebuffer.framework/SimFramebuffer"
        )
        allow = "DARLING_ALLOW_SIMULATOR_DYLIBS=1"
        with tempfile.TemporaryDirectory() as tmp:
            listener = Path(tmp) / "bridges/sfb-listener"
            listener.parent.mkdir()
            for cpu, library, allowed in (
                (None, macos, False),
                (0x01000007, macos, False),
                (0x0100000C, simulator, True),
            ):
                if cpu is not None:
                    listener.write_bytes(struct.pack("<8I", 0xFEEDFACF, cpu, 0, 2, 0, 0, 0, 0))
                with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", tmp):
                    specs = in_container_boot.build_host_services_spec(
                        width=1170, height=2532, scale=3, refresh_centihz=6000
                    )
                services = {name: (env, argv) for name, _, _, env, argv in specs}
                env, argv = services["sfb-listener"]
                self.assertTrue(argv[argv.index("--apple-library") + 1].endswith(library), cpu)
                self.assertEqual(allow in env, allowed)
                # Nothing else may load a library of another platform.
                for name, (other_env, _) in services.items():
                    if name != "sfb-listener":
                        self.assertNotIn(allow, other_env)

    def test_host_tz_and_iosurface_diag_reach_guest_env(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"XSIM_IOSURFACE_DIAG": "1"}):
                sess = self._stage(Path(tmp), "tz", host_tz="Europe/Paris")
            bp = plistlib.loads((sess / "config/launchd_bootstrap.plist").read_bytes())
            self.assertEqual(bp["Bootstrap"]["Child"]["TZ"], "Europe/Paris")
            self.assertEqual(bp["Bootstrap"]["Self"]["TZ"], "Europe/Paris")
            self.assertEqual(bp["Bootstrap"]["Child"]["XSIM_IOSURFACE_DIAG"], "1")
            sess2 = self._stage(Path(tmp), "no-tz")
            bp2 = plistlib.loads((sess2 / "config/launchd_bootstrap.plist").read_bytes())
            self.assertNotIn("TZ", bp2["Bootstrap"]["Child"])
        for diag in (False, True):
            svcs = {
                name: env_list
                for name, _, _, env_list, _ in in_container_boot.build_host_services_spec(
                    width=1170, height=2532, scale=3, refresh_centihz=6000, iosurface_diag=diag
                )
            }
            self.assertEqual("XSIM_IOSURFACE_DIAG=1" in svcs["iosurface-remote-server"], diag)
            self.assertNotIn("XSIM_IOSURFACE_DIAG=1", svcs["sfb-listener"])

    def test_metal_service_states_its_own_version(self) -> None:
        specs = in_container_boot.build_host_services_spec(
            width=1170, height=2532, scale=3, refresh_centihz=6000, metal_socket_container="/run/xsim/gpud.sock"
        )
        args = {name: command for name, _, _, _, command in specs}["metal-sim-server"]
        self.assertIn("--vulkan-socket", args)
        # An option here would hide the version that the image's service was built for.
        self.assertNotIn("--version", args)

    def test_display_host_services_frame_trace_opt_in(self) -> None:
        default_svcs = {
            name: env_list
            for name, _, _, env_list, _ in in_container_boot.build_host_services_spec(
                width=1170,
                height=2532,
                scale=3,
                refresh_centihz=6000,
                metal_socket_container="/run/xsim/gpud.sock",
                frame_trace=False,
            )
        }
        self.assertNotIn("XSIM_FRAME_TRACE=1", default_svcs["sfb-listener"])
        self.assertNotIn("XSIM_FRAME_TRACE=1", default_svcs["metal-sim-server"])
        self.assertIn(
            "XSIM_METAL_VULKAN_SOCKET=/Volumes/SystemRoot/run/xsim/gpud.sock",
            default_svcs["sfb-listener"],
        )

        no_gpu_svcs = {
            name: env_list
            for name, _, _, env_list, _ in in_container_boot.build_host_services_spec(
                width=1170,
                height=2532,
                scale=3,
                refresh_centihz=6000,
                metal_socket_container=None,
                frame_trace=False,
            )
        }
        self.assertFalse(any(item.startswith("XSIM_METAL_VULKAN_SOCKET=") for item in no_gpu_svcs["sfb-listener"]))

        traced_svcs = {
            name: env_list
            for name, _, _, env_list, _ in in_container_boot.build_host_services_spec(
                width=1170,
                height=2532,
                scale=3,
                refresh_centihz=6000,
                metal_socket_container="/run/xsim/gpud.sock",
                frame_trace=True,
            )
        }
        self.assertIn("XSIM_FRAME_TRACE=1", traced_svcs["sfb-listener"])
        self.assertIn("XSIM_FRAME_TRACE=1", traced_svcs["metal-sim-server"])
        self.assertNotIn("XSIM_FRAME_TRACE=1", traced_svcs["iosurface-remote-server"])

    def test_build_host_and_parent_batch_script(self) -> None:
        svcs = in_container_boot.build_host_services_spec(
            width=1170,
            height=2532,
            scale=3,
            refresh_centihz=12000,
            metal_socket_container="/run/xsim/gpud.sock",
            frame_trace=False,
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            jobs = root / "config/host-jobs"
            in_container_boot.stage_host_jobs(jobs, "/logs", svcs)
            self.assertEqual(len(list(jobs.iterdir())), 4)
            for name, label, _, env, args in svcs:
                job = plistlib.loads((jobs / f"{name}.plist").read_bytes())
                self.assertEqual(job["Label"], label)
                self.assertEqual(job["ProgramArguments"], args)
                self.assertEqual(job["EnvironmentVariables"], dict(item.split("=", 1) for item in env))
                self.assertEqual(job["StandardOutPath"], f"/logs/{name}.log")
                self.assertEqual(job["StandardErrorPath"], f"/logs/{name}.log")
                self.assertIs(job["RunAtLoad"], True)
            with mock.patch.object(Path, "write_bytes") as write:
                in_container_boot.stage_host_jobs(jobs, "/logs", svcs[:-1])
                write.assert_not_called()
            self.assertFalse((jobs / "metal-sim-server.plist").exists())
        script = in_container_boot.build_host_and_parent_batch_script(session_darwin="/session")
        self.assertEqual(script.count("launchctl-context load /session/config/host-jobs"), 1)
        self.assertNotIn("submit", script)
        self.assertNotIn("ln -sf", script)
        self.assertIn("/bin/launchctl load /session/config/parent-job.plist", script)
        self.assertIn("register-parent", script)
        self.assertNotIn("exec /usr/bin/env", script)
        subprocess.run(["/bin/sh", "-n", "-c", script], check=True)

    def test_batch_script_links_the_mdns_socket_before_any_job_starts(self) -> None:
        script = in_container_boot.build_host_and_parent_batch_script(
            session_darwin="/session", mdns_socket="/Volumes/SystemRoot/run/xsim/mdns.sock"
        )
        lines = script.splitlines()
        self.assertEqual(lines[0], "set -e")
        self.assertEqual(lines[1], "ln -sfn /Volumes/SystemRoot/run/xsim/mdns.sock /var/run/mDNSResponder || :")
        self.assertIn("launchctl-context load", lines[2])
        subprocess.run(["/bin/sh", "-n", "-c", script], check=True)

    def test_stage_cache_invalidates_on_inputs_and_missing_outputs(self) -> None:
        boot = in_container_boot
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {}, clear=True):
            root = Path(tmp)
            rr, cs, manifest = self._stage_fixture(root)
            sess = root / "session"
            args = dict(
                session_dir=sess,
                runtime_root=rr,
                coresim_root=cs,
                manifest=manifest,
                udid="device",
                boot_profile="full",
                dyld_cache_darwin=None,
                debug_logs=False,
                metal_enabled=True,
                metal_target_prog="",
                device_unmigrated=False,
                host_tz="UTC",
            )
            bridges = root / "prepared/bridges"
            bridges.mkdir()
            for lib in ("A11yHost", "WebInspector", "NetProxy", "SpawnStdio"):
                (bridges / f"Xsim{lib}Sim.dylib").touch()
            manifest_path = root / "prepared/prepared-manifest.json"
            manifest_path.write_text(json.dumps(manifest))
            with (
                mock.patch.object(boot, "CONTAINER_PREPARED_MOUNT", str(root / "prepared")),
                mock.patch.object(boot, "_ensure_owned_uid_gid") as own,
            ):

                def stage(**changes) -> dict:
                    options: dict = {**args, **changes}
                    return boot.stage_boot_configurations(**options)

                original = stage()
                for label in boot.REWRITTEN_BASE_JOBS:
                    job = plistlib.loads((sess / f"config/jobs/{label}.plist").read_bytes())
                    libs = job["EnvironmentVariables"]["DYLD_INSERT_LIBRARIES"].split(":")
                    self.assertEqual(
                        {Path(lib).name for lib in libs},
                        {"XsimRuntimeHostInitSim.dylib"},
                    )
                bp = plistlib.loads((sess / "config/launchd_bootstrap.plist").read_bytes())
                self.assertIn("XsimMetalHostSim", bp["Bootstrap"]["ChildDefaults"]["DYLD_INSERT_LIBRARIES"])
                own.reset_mock()
                with mock.patch.object(Path, "write_bytes") as write:
                    self.assertEqual(stage(), original)
                    write.assert_not_called()
                    own.assert_not_called()
                # Normal shutdown removes the session environment but retains the job inventory.
                spawn = sess / "spawn-env.json"
                expected = spawn.read_bytes()
                for stale in (False, True):
                    if stale:
                        spawn.write_text("{}")
                    else:
                        spawn.unlink()
                    self.assertEqual(stage(), original)
                    self.assertEqual(spawn.read_bytes(), expected)
                    own.assert_not_called()
                target = root / "unrelated"
                target.write_bytes(b"unchanged")
                spawn.unlink()
                spawn.symlink_to(target)
                self.assertEqual(stage(), original)
                self.assertFalse(spawn.is_symlink())
                self.assertEqual(spawn.read_bytes(), expected)
                self.assertEqual(target.read_bytes(), b"unchanged")
                own.assert_not_called()
                for key, value in (
                    ("udid", "other"),
                    ("boot_profile", "fast"),
                    ("metal_enabled", False),
                    ("metal_target_prog", "SpringBoard"),
                    ("debug_logs", True),
                    ("device_unmigrated", True),
                    ("host_tz", "Europe/Paris"),
                    ("dyld_cache_darwin", "/cache"),
                ):
                    with self.subTest(key=key):
                        own.reset_mock()
                        stage(**{key: value})
                        self.assertEqual(own.call_count, 3)
                        stage()
                for key in (
                    "XSIM_CAPTURE_UI_DAEMON_LOGS",
                    "XSIM_DISPLAY_SCALE",
                    "XSIM_IOSURFACE_DIAG",
                    "XSIM_METAL_DIAG",
                ):
                    with mock.patch.dict(os.environ, {key: "1"}):
                        own.reset_mock()
                        stage()
                        self.assertEqual(own.call_count, 3)
                    stage()
                with mock.patch.dict(os.environ, {"XSIM_DEVICE_TYPE_NAME": "invalid"}), self.assertRaises(ValueError):
                    stage()
                script = root / "boot.py"
                script.write_text("# changed")
                with mock.patch.object(boot, "__file__", str(script)):
                    own.reset_mock()
                    stage()
                    self.assertEqual(own.call_count, 3)
                stage()
                manifest_path.write_text(json.dumps(manifest, indent=2))
                own.reset_mock()
                stage()
                self.assertEqual(own.call_count, 3)
                for rel in (
                    "spawn-env.json",
                    "config/parent-job.plist",
                    "ui-config/jobs/com.apple.SpringBoard.plist",
                    "config/jobs/com.apple.fontservicesd.plist",
                    "config/first-frame/jobs/com.apple.chronod.plist",
                    "deferred-config/jobs/com.apple.locationd.plist",
                ):
                    (sess / rel).unlink()
                    stage()
                    self.assertTrue((sess / rel).is_file())

                shutil.rmtree(sess / "deferred-config")
                self.assertEqual(stage(), original)
                self.assertTrue((sess / "deferred-config/jobs/com.apple.locationd.plist").exists())
                (sess / "config/jobs/stale.plist").touch()
                stage()
                self.assertFalse((sess / "config/jobs/stale.plist").exists())

    def test_prefix_accounts_single_read_and_id_collisions(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            prefix = Path(tmp)
            etc = prefix / "private/etc"
            etc.mkdir(parents=True)
            names = ("passwd", "master.passwd", "group")
            for name in names:
                (etc / name).write_text("occupied:*:1000:1000::/var/empty:/bin/zsh")
            original = Path.read_text
            with mock.patch.object(Path, "read_text", autospec=True, side_effect=original) as read:
                in_container_boot.ensure_prefix_accounts(prefix)
                self.assertCountEqual([c.args[0].name for c in read.call_args_list], names)
            for name in names:
                text = (etc / name).read_text()
                self.assertNotIn("xsim:", text)
                self.assertEqual(text.count("_locationd:"), 1)
                if name != "group":
                    self.assertIn(":/bin/sh\n", text)
            self.assertEqual(in_container_boot.ensure_prefix_accounts(prefix), [])

    def test_non_root_icons_cache_skips_chown_and_warm_walk(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch("os.geteuid", return_value=1000),
            mock.patch("os.getegid", return_value=1001),
            mock.patch("subprocess.run") as run,
            mock.patch("os.chown") as chown,
        ):
            data_dir = Path(tmp)
            cache = data_dir / in_container_boot.ICONS_CACHE_REL
            cache.mkdir(parents=True)
            self.assertTrue(in_container_boot.ensure_icons_cache_ownership(data_dir))
            self.assertTrue((cache.parent / ".xsim-icons-owned").is_file())
            self.assertFalse((cache / ".xsim-icons-owned").exists())
            self.assertEqual(stat.S_IMODE(cache.stat().st_mode), 0o700)
            real_stat = Path.stat

            def container_stat(path: Path, *, follow_symlinks: bool = True) -> os.stat_result:
                info = real_stat(path, follow_symlinks=follow_symlinks)
                if path == cache:
                    return os.stat_result((*info[:4], 1000, 1001, *info[6:]))
                return info

            with mock.patch.object(Path, "stat", container_stat), mock.patch("os.walk") as walk:
                self.assertTrue(in_container_boot.ensure_icons_cache_ownership(data_dir))
                walk.assert_not_called()
                cache.chmod(0o775)
                self.assertTrue(in_container_boot.ensure_icons_cache_ownership(data_dir))
                walk.assert_called_once_with(cache, followlinks=False)
            run.assert_not_called()
            chown.assert_not_called()

    def test_prefix_launchd_overrides_disables_expected_daemons(self) -> None:
        for euid in (0, 1000):
            with (
                self.subTest(euid=euid),
                tempfile.TemporaryDirectory() as tmp,
                mock.patch("os.geteuid", return_value=euid),
            ):
                prefix = Path(tmp)
                (prefix / "private/etc").mkdir(parents=True)
                (prefix / "private/etc/passwd").touch()
                path = prefix / "private/var/db/launchd.db/com.apple.launchd/overrides.plist"
                path.parent.mkdir(parents=True)
                existing = {"other.job": {"Disabled": False}}
                path.write_bytes(plistlib.dumps(existing))
                in_container_boot.ensure_prefix_accounts(prefix)
                disabled = (
                    "org.darlinghq.iokitd",
                    "com.apple.mediaremoted",
                    "com.apple.usernoted",
                    "com.apple.locationd",
                    "com.apple.coreservices.launchservicesd",
                    "com.apple.configd",
                    "com.apple.securityd",
                    "org.darlinghq.hostcerts",
                    "com.darlinghq.settingsd",
                    "org.darlinghq.eventmonitor",
                    "com.apple.aslmanager",
                    "com.apple.syslogd",
                )
                expected = existing | {label: {"Disabled": True} for label in disabled}
                self.assertEqual(plistlib.loads(path.read_bytes()), expected)
                with mock.patch.object(Path, "write_bytes") as write:
                    in_container_boot.ensure_prefix_accounts(prefix)
                    write.assert_not_called()

    def test_ensure_prefix_accounts_keeps_var_real_and_migrates_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            prefix = Path(tmp) / "prefix"
            etc_dir = prefix / "private/etc"
            etc_dir.mkdir(parents=True)
            for fname in ("passwd", "master.passwd", "group"):
                (etc_dir / fname).write_text("", encoding="utf-8")
            (prefix / "var/log").mkdir(parents=True)
            (prefix / "var/tmp/launchd").mkdir(parents=True)
            (prefix / "var/tmp/launchd/state").write_text("ok", encoding="utf-8")
            stale_var_run = prefix / "var/run"
            stale_var_run.mkdir(parents=True)
            (stale_var_run / "mDNSResponder").symlink_to("/stale/mdns.sock")
            (stale_var_run / "shellspawn.sock").write_text("", encoding="utf-8")
            stale_priv_run = prefix / "private/var/run"
            stale_priv_run.mkdir(parents=True)
            (stale_priv_run / "mDNSResponder").symlink_to("/stale/mdns.sock")
            (stale_priv_run / "shellspawn.sock").write_text("", encoding="utf-8")

            in_container_boot.ensure_prefix_accounts(prefix)
            for base_rel in ("var", "private/var"):
                base = prefix / base_rel
                self.assertTrue(base.is_dir())
                self.assertFalse(base.is_symlink())
                for sub in ("run", "log", "tmp"):
                    sub_dir = base / sub
                    self.assertTrue(sub_dir.is_dir())
                    self.assertFalse(sub_dir.is_symlink())
                self.assertFalse((base / "run/mDNSResponder").is_symlink())
                self.assertFalse((base / "run/mDNSResponder").exists())
                self.assertFalse((base / "run/shellspawn.sock").exists())
            self.assertEqual(
                (prefix / "var/tmp/launchd/state").read_text(encoding="utf-8"),
                "ok",
            )

            # Legacy var -> private/var symlink migrates cleanly back to real var/{run,log,tmp}.
            prefix_legacy = Path(tmp) / "prefix-legacy"
            (prefix_legacy / "private/etc").mkdir(parents=True)
            for fname in ("passwd", "master.passwd", "group"):
                (prefix_legacy / "private/etc" / fname).write_text("", encoding="utf-8")
            (prefix_legacy / "private/var/run").mkdir(parents=True)
            (prefix_legacy / "private/var/run/mDNSResponder").symlink_to("/stale/mdns.sock")
            (prefix_legacy / "var").symlink_to("private/var")

            in_container_boot.ensure_prefix_accounts(prefix_legacy)
            self.assertTrue((prefix_legacy / "var").is_dir())
            self.assertFalse((prefix_legacy / "var").is_symlink())
            for sub in ("run", "log", "tmp"):
                self.assertTrue((prefix_legacy / "var" / sub).is_dir())
                self.assertFalse((prefix_legacy / "var" / sub).is_symlink())
            self.assertFalse((prefix_legacy / "private/var/run/mDNSResponder").is_symlink())
            self.assertFalse((prefix_legacy / "private/var/run/mDNSResponder").exists())

            prefix_zsh = Path(tmp) / "prefix-zsh"
            (prefix_zsh / "private/etc").mkdir(parents=True)
            (prefix_zsh / "private/etc/passwd").write_text(
                "root:*:0:0:System Administrator:/var/root:/bin/sh\nxsim:*:1000:1000:xsim:/Users/xsim:/bin/zsh\n",
                encoding="utf-8",
            )
            (prefix_zsh / "private/etc/master.passwd").write_text(
                "root:*:0:0::0:0:System Administrator:/var/root:/bin/sh\n"
                "xsim:*:1000:1000::0:0:xsim:/Users/xsim:/bin/zsh\n",
                encoding="utf-8",
            )
            (prefix_zsh / "private/etc/group").write_text("xsim:*:1000:\n", encoding="utf-8")
            updated_zsh = in_container_boot.ensure_prefix_accounts(prefix_zsh)
            self.assertIn("passwd:shell->sh", updated_zsh)
            self.assertIn("master.passwd:shell->sh", updated_zsh)
            passwd_txt = (prefix_zsh / "private/etc/passwd").read_text(encoding="utf-8")
            self.assertNotIn(":/bin/zsh", passwd_txt)
            self.assertIn("xsim:*:1000:1000:xsim:/Users/xsim:/bin/sh", passwd_txt)
            self.assertEqual(passwd_txt.count(":1000:"), 1)
            master_txt = (prefix_zsh / "private/etc/master.passwd").read_text(encoding="utf-8")
            self.assertNotIn(":/bin/zsh", master_txt)
            self.assertEqual(master_txt.count(":1000:"), 1)

    def test_ensure_owned_uid_gid_walks_and_skips_matching(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "owned"
            sub = root / "sub"
            sub.mkdir(parents=True)
            f = sub / "item.plist"
            f.write_text("ok")
            link = root / "link.plist"
            link.symlink_to("sub/item.plist")

            calls: list[tuple[str, int, int]] = []
            uid_now = os.getuid()
            gid_now = os.getgid()
            with mock.patch("os.lchown", side_effect=lambda p, u, g: calls.append((str(p), u, g))):
                in_container_boot._ensure_owned_uid_gid(root, uid_now, gid_now)
                self.assertEqual(calls, [])
                in_container_boot._ensure_owned_uid_gid(root, uid_now + 1, gid_now + 1)
                self.assertEqual(
                    {Path(p) for p, u, g in calls if u == uid_now + 1 and g == gid_now + 1},
                    {root, sub, f, link},
                )

    def test_sparse_splash_keeps_black_samples_and_color_buckets(self) -> None:
        # Width 33 samples even pixels including the final pixel. Alpha, odd
        # pixels and row padding must not affect either fraction or the buckets.
        row = bytes.fromhex("000000ff ffffffff") * 16 + bytes.fromhex("00000080")
        padding = b"padding"
        pitch = len(row) + len(padding)
        for bgra in (True, False):
            for channel in range(3):
                last = bytearray(row)
                last[-4 + channel] = 19
                data = b"start" + row + padding + last
                sample = in_container_boot_readiness._sample_rows
                self.assertEqual(sample(BytesIO(data), 5, 33, 2, pitch, bgra), (1 / 34, 1 / 34, 2))
                self.assertIsNone(sample(BytesIO(data[:-1]), 5, 33, 2, pitch, bgra))

    def test_sample_shm_ratios_row_sampled_and_cached_by_seq(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            shm = Path(tmp) / "frames.shm"
            w, h = 64, 64
            bpr = w * 4
            payload_len = bpr * h
            slot_cap = payload_len
            hdr = struct.pack(
                "<IIIIQQIIIIIQI",
                0x52465358,
                1,
                64,
                1,
                slot_cap,
                7,
                0,
                w,
                h,
                bpr,
                0x42475241,
                payload_len,
                0,
            )
            pixels = bytearray(b"\x10\x80\xff\xff" * (w * h))
            shm.write_bytes(hdr + pixels)
            cache: dict[str, tuple[int, tuple[float, float, int]]] = {}
            first = in_container_boot._sample_shm_ratios(shm, cache=cache)
            self.assertIsNotNone(first)
            assert first is not None
            self.assertEqual(first[0], 1.0)
            self.assertEqual(first[1], 1.0)
            # With explicit cache, same seq returns cached value even before overwrite is seen
            shm.write_bytes(hdr + bytearray(payload_len))
            cached = in_container_boot._sample_shm_ratios(shm, cache=cache)
            self.assertEqual(cached, first)
            # Stateless default reads updated payload immediately even with same seq
            self.assertEqual(in_container_boot._sample_shm_ratios(shm), (0.0, 0.0, 1))
            # Advancing seq invalidates explicit cache and reads updated rows
            hdr2 = struct.pack(
                "<IIIIQQIIIIIQI",
                0x52465358,
                1,
                64,
                1,
                slot_cap,
                8,
                0,
                w,
                h,
                bpr,
                0x42475241,
                payload_len,
                0,
            )
            shm.write_bytes(hdr2 + bytearray(payload_len))
            updated = in_container_boot._sample_shm_ratios(shm, cache=cache)
            self.assertEqual(updated, (0.0, 0.0, 1))

    def test_stage_nvme_from_copies_hot_assets_and_symlinks_runtime_root(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr = root / "cold/RuntimeRoot"
            (rr / "sbin").mkdir(parents=True)
            (rr / "sbin/launchd_sim").write_bytes(b"launchd")
            src = root / "cold/prepared-ios26.5"
            for sub in ("dyld-cache", "catalog", "bridges", "overlay", "toolchain-cache"):
                (src / sub).mkdir(parents=True)
            (src / "dyld-cache/dyld_sim_shared_cache_x86_64").write_bytes(b"cache")
            (src / "catalog/server.v2.tsv").write_text("tsv", encoding="utf-8")
            (src / "catalog/entitlements.bin").write_bytes(b"ent")
            (src / "bridges/xsim-appctl").write_bytes(b"app")
            (src / "overlay/bin").mkdir(parents=True)
            (src / "ino-index.bin").write_bytes(b"ino")
            (src / "toolchain-cache/toolchain-receipt.json").write_text(
                json.dumps(
                    {
                        "image": "localhost/xsim-runtime:v1-dev",
                        "sysroot": str(src / "toolchain-cache/darling-sysroot"),
                        "sim_system": str(src / "toolchain-cache/sim-system"),
                    }
                )
            )
            src_manifest = {
                "schema": "xsim-prepared-runtime-v1",
                "engine": "podman",
                "image": "localhost/xsim-runtime:v1-dev",
                "runtime_root": str(rr),
                "runtime_version": "26.5",
                "runtime_build": "23F77",
                "coresim": {"coresim_root": str(root / "cold/coresim"), "device_type_name": "iPhone 17e"},
                "dyld_cache": {"path": str(src / "dyld-cache")},
                "ino_index": {"path": str(src / "ino-index.bin")},
                "catalog": {
                    "catalog_path": str(src / "catalog/server.v2.tsv"),
                    "catalog_sha256": "aa",
                    "entitlements_path": str(src / "catalog/entitlements.bin"),
                    "entitlements_sha256": "bb",
                },
                "overlay": {"overlay_dir": str(src / "overlay")},
                "bridges": {"appctl": {"path": str(src / "bridges/xsim-appctl")}},
            }
            (src / "prepared-manifest.json").write_text(json.dumps(src_manifest))

            nvme_coresim = root / "nvme/apple-system26"
            nvme_coresim.mkdir(parents=True)
            dst = root / "nvme/prepared-ios26.5"
            args = prepare_runtime.parse_args(
                [
                    "--stage-nvme-from",
                    str(src),
                    "--coresim-root",
                    str(nvme_coresim),
                    "--out-dir",
                    str(dst),
                    "--min-free-gib",
                    "1",
                ]
            )
            self.assertEqual(args.stage_nvme_from, src)

            out_manifest = prepare_runtime.stage_nvme_from(src, dst, coresim_root=nvme_coresim, min_free_gib=1)
            self.assertTrue((dst / "RuntimeRoot").is_symlink())
            self.assertEqual((dst / "RuntimeRoot").resolve(), rr.resolve())
            self.assertEqual(out_manifest["runtime_root"], str(rr.resolve()))
            self.assertEqual(out_manifest["dyld_cache"]["path"], str(dst / "dyld-cache"))
            self.assertEqual(out_manifest["ino_index"]["path"], str(dst / "ino-index.bin"))
            self.assertEqual(out_manifest["catalog"]["catalog_path"], str(dst / "catalog/server.v2.tsv"))
            self.assertEqual(out_manifest["overlay"]["overlay_dir"], str(dst / "overlay"))
            self.assertEqual(out_manifest["bridges"]["appctl"]["path"], str(dst / "bridges/xsim-appctl"))
            self.assertEqual(out_manifest["coresim"]["coresim_root"], str(nvme_coresim.resolve()))
            receipt = json.loads((dst / "toolchain-cache/toolchain-receipt.json").read_text())
            self.assertEqual(receipt["sysroot"], str(dst / "toolchain-cache/darling-sysroot"))
            self.assertEqual(receipt["sim_system"], str(dst / "toolchain-cache/sim-system"))

    def test_ro_hash_index_build_reuse_and_validation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rr = root / "RuntimeRoot"
            (rr / "bin").mkdir(parents=True)
            exe = rr / "bin/demo"
            payload = b"prefix" + b"SLICE_BYTES" + b"suffix"
            exe.write_bytes(payload)
            img_hex = hashlib.sha256(payload).hexdigest()
            slc_off = len(b"prefix")
            slc_len = len(b"SLICE_BYTES")
            slc_hex = hashlib.sha256(b"SLICE_BYTES").hexdigest()
            gen_hex = hashlib.sha256(b"gen1").hexdigest()
            ent_hex = hashlib.sha256(b"ent1").hexdigest()
            z64 = "0" * 64
            z40 = "0" * 40
            row = "\t".join(
                [
                    img_hex,
                    slc_hex,
                    str(len(payload)),
                    str(slc_off),
                    str(slc_len),
                    str(len(payload)),
                    z40,
                    "com.apple.demo",
                    "-",
                    z64,
                    z64,
                    z64,
                    "0",
                    "0",
                    "-",
                    "0",
                    "0",
                    "-",
                    "0",
                    "0",
                    "-",
                    "0",
                    "0",
                    "-",
                ]
            )
            cat_dir = root / "catalog"
            cat_dir.mkdir()
            tsv = cat_dir / "server.v2.tsv"
            tsv.write_text(f"XSIM_CATALOG_V2\t{gen_hex}\t{ent_hex}\n{row}\n", encoding="utf-8")
            os.chmod(cat_dir, 0o555)
            try:
                out_bin = cat_dir / "ro-hash-index.bin"
                info1 = prepare_runtime.build_ro_hash_index(rr, tsv, out_bin)
                self.assertEqual(info1["record_count"], 1)
                self.assertEqual(info1["size_bytes"], 64 + 128)
                self.assertEqual(os.stat(cat_dir).st_mode & 0o777, 0o555)
                self.assertEqual(os.stat(out_bin).st_mode & 0o777, 0o444)
                info2 = prepare_runtime.build_ro_hash_index(rr, tsv, out_bin)
                self.assertEqual(info2["sha256"], info1["sha256"])
                raw = out_bin.read_bytes()
                magic, ver, res, cgen, cino, cnt = struct.unpack_from(prepare_runtime.RO_HASH_INDEX_HEADER_FMT, raw, 0)
                self.assertEqual(magic, b"XSIMROH1")
                self.assertEqual((ver, res, cnt), (1, 0, 1))
                self.assertEqual(cgen.hex(), gen_hex)
                self.assertEqual(cino, rr.stat().st_ino)
                rec = struct.unpack_from(prepare_runtime.RO_HASH_INDEX_RECORD_FMT, raw, 64)
                self.assertEqual(rec[0], exe.stat().st_ino)
                self.assertEqual(rec[1], len(payload))
                self.assertEqual((rec[6], rec[7]), (slc_off, slc_len))
                self.assertEqual(rec[8].hex(), img_hex)
                self.assertEqual(rec[9].hex(), slc_hex)
            finally:
                os.chmod(cat_dir, 0o755)

    def test_zero_lab_paths_across_repo_code(self) -> None:
        for rel_dir in ("oci", "runtime", "crates"):
            base = REPO_ROOT / rel_dir
            for path in base.rglob("*"):
                if not path.is_file() or path.suffix not in {".py", ".rs", ".toml", ".Containerfile", ""}:
                    continue
                if path.name == "test_runtime.py" or path.name == "test_build_runtime_image.py":
                    continue
                content = path.read_text(encoding="utf-8", errors="ignore")
                for token in BANNED_HOST_TOKENS:
                    self.assertNotIn(
                        token,
                        content,
                        f"banned lab token {token!r} found in {path.relative_to(REPO_ROOT)}",
                    )

    def test_initial_locale_matches_simctl_and_preserves_saved_preferences(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp)
            prefs = data / "Library/Preferences/.GlobalPreferences.plist"
            in_container_boot.ensure_device_data(data)
            self.assertEqual(plistlib.loads(prefs.read_bytes()), {"AppleLocale": "en_US", "AppleLanguages": ["en-US"]})
            custom = plistlib.dumps({"AppleLanguages": ["fr-FR"], "AppleLocale": "fr_FR", "Other": True})
            prefs.write_bytes(custom)
            in_container_boot.ensure_device_data(data)
            self.assertEqual(prefs.read_bytes(), custom)

    def test_lsd_db_dir_stays_non_world_writable_after_device_data_setup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp)
            lsd = data / "var/db/lsd"
            lsd.mkdir(parents=True)
            os.chmod(lsd, 0o755)
            in_container_boot.ensure_device_data(data)
            self.assertEqual(stat.S_IMODE(lsd.stat().st_mode), 0o755)
            self.assertEqual(stat.S_IMODE((data / "var/db").stat().st_mode) & 0o755, 0o755)

    def test_application_accessibility_is_off_before_every_boot(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp) / "data"
            prepared = Path(tmp) / "prepared"
            bridge = prepared / "bridges/XsimA11yHostSim.dylib"
            bridge.parent.mkdir(parents=True)
            marker = in_container_boot_readiness.ACCESSIBILITY_ON_DEMAND
            self.assertIn(marker.decode(), (REPO_ROOT / "adapters/display/a11y_host_sim.c").read_text())
            bridge.write_bytes(b"\xcf\xfa\xed\xfe" + marker + b"\0")
            ax_plist = data / "Library/Preferences/com.apple.Accessibility.plist"
            setup = partial(in_container_boot.ensure_device_data, data)
            with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", str(prepared)):
                setup()
                self.assertFalse(ax_plist.exists())

                saved = {
                    "ApplicationAccessibilityEnabled": True,
                    "AccessibilityEnabled": True,
                    "ReduceMotionEnabled": 1,
                }
                ax_plist.write_bytes(plistlib.dumps(saved, fmt=plistlib.FMT_BINARY))
                os.chmod(ax_plist, 0o600)
                setup()
                off = {
                    "ApplicationAccessibilityEnabled": False,
                    "AccessibilityEnabled": False,
                    "ReduceMotionEnabled": 1,
                }
                self.assertEqual(plistlib.loads(ax_plist.read_bytes()), off)
                self.assertEqual(stat.S_IMODE(ax_plist.stat().st_mode), 0o600)

                for untouched in (
                    plistlib.dumps(
                        {"ApplicationAccessibilityEnabled": False, "AccessibilityEnabled": 0, "Other": True}
                    ),
                    plistlib.dumps({"ReduceMotionEnabled": 1}, fmt=plistlib.FMT_BINARY),
                    plistlib.dumps(["ApplicationAccessibilityEnabled"]),
                    b"bplist00 truncated",
                    b"<?xml version='1.0'?><plist><dict>",
                    b"",
                ):
                    ax_plist.write_bytes(untouched)
                    setup()
                    self.assertEqual(ax_plist.read_bytes(), untouched)

                # A runtime without the bridge has no use for accessibility.
                ax_plist.write_bytes(plistlib.dumps(saved))
                bridge.unlink()
                setup()
                self.assertEqual(plistlib.loads(ax_plist.read_bytes()), off)

    def test_application_accessibility_stays_on_for_a_bridge_that_cannot_start_it(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp) / "data"
            prepared = Path(tmp) / "prepared"
            bridge = prepared / "bridges/XsimA11yHostSim.dylib"
            bridge.parent.mkdir(parents=True)
            bridge.write_bytes(b"\xcf\xfa\xed\xfe_AXSApplicationAccessibilityEnabled\0")
            ax_plist = data / "Library/Preferences/com.apple.Accessibility.plist"
            on = {"ApplicationAccessibilityEnabled": True, "AccessibilityEnabled": True}
            with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", str(prepared)):
                in_container_boot.ensure_device_data(data)
                self.assertEqual(plistlib.loads(ax_plist.read_bytes()), on)
                self.assertEqual(stat.S_IMODE(ax_plist.stat().st_mode), 0o644)
                created = ax_plist.read_bytes()
                in_container_boot.ensure_device_data(data)
                self.assertEqual(ax_plist.read_bytes(), created)

                # A device last booted with a newer bridge has it switched off.
                ax_plist.write_bytes(plistlib.dumps({"ApplicationAccessibilityEnabled": False, "Other": 2}))
                os.chmod(ax_plist, 0o600)
                in_container_boot.ensure_device_data(data)
                self.assertEqual(plistlib.loads(ax_plist.read_bytes()), on | {"Other": 2})
                self.assertEqual(stat.S_IMODE(ax_plist.stat().st_mode), 0o600)

                for untouched in (b"bplist00 truncated", b"", plistlib.dumps(["AccessibilityEnabled"])):
                    ax_plist.write_bytes(untouched)
                    in_container_boot.ensure_device_data(data)
                    self.assertEqual(ax_plist.read_bytes(), untouched)

    def test_each_start_lets_ios_fill_its_voice_database_again(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp) / "data"
            in_container_boot.ensure_device_data(data)
            voices = data / "Library/Preferences/com.apple.SpeakSelection.plist"
            self.assertFalse(voices.exists())
            voices.write_bytes(plistlib.dumps({"PreferencesLastLoadedOn": {"OnDisk": 1.0}, "SpeakingRate": 0.4}))
            os.chmod(voices, 0o600)
            in_container_boot.ensure_device_data(data)
            self.assertEqual(plistlib.loads(voices.read_bytes()), {"SpeakingRate": 0.4})
            self.assertEqual(stat.S_IMODE(voices.stat().st_mode), 0o600)

            for untouched in (
                b"bplist00 truncated",
                b"",
                plistlib.dumps(["PreferencesLastLoadedOn"]),
                plistlib.dumps({"SpeakingRate": 0.4}),
            ):
                voices.write_bytes(untouched)
                in_container_boot.ensure_device_data(data)
                self.assertEqual(voices.read_bytes(), untouched)

    def test_adhoc_codesign_emits_slot7_der_entitlements_and_hashes(self) -> None:
        # Minimal thin x86_64 Mach-O with __TEXT + __LINKEDIT and header room for LC_CODE_SIGNATURE
        text_seg = struct.pack(
            "<II16sQQQQiiii",
            adhoc_codesign.LC_SEGMENT_64,
            72,
            b"__TEXT".ljust(16, b"\x00"),
            0x100000000,
            4096,
            0,
            4096,
            5,
            5,
            0,
            0,
        )
        linkedit_seg = struct.pack(
            "<II16sQQQQiiii",
            adhoc_codesign.LC_SEGMENT_64,
            72,
            b"__LINKEDIT".ljust(16, b"\x00"),
            0x100001000,
            4096,
            4096,
            0,
            1,
            1,
            0,
            0,
        )
        cmds = text_seg + linkedit_seg
        hdr = struct.pack("<IIIIIIII", adhoc_codesign.MH_MAGIC_64, 0x01000007, 3, 2, 2, len(cmds), 0, 0)
        raw = hdr + cmds + b"\x00" * (4096 - len(hdr) - len(cmds))
        ents = {
            "application-identifier": "dev.stackflip.test",
            "com.apple.locationd.authorizeapplications": True,
            "disabled-flag": False,
            "numeric-limit": 42,
            "com.apple.private.tcc.allow": ["kTCCServicePhotos", "kTCCServiceCamera"],
        }
        signed = adhoc_codesign.sign_macho_adhoc_bytes(raw, identifier="dev.stackflip.test", entitlements=ents)
        sizeofcmds = struct.unpack_from("<I", signed, 20)[0]
        cmd_id, _, sig_off, _ = struct.unpack_from(
            "<IIII", signed, 32 + sizeofcmds - adhoc_codesign._LINKEDIT_DATA_SIZE
        )
        self.assertEqual(cmd_id, adhoc_codesign.LC_CODE_SIGNATURE)
        sb_magic, _, sb_count = struct.unpack_from(">III", signed, sig_off)
        self.assertEqual((sb_magic, sb_count), (adhoc_codesign.CSMAGIC_EMBEDDED_SIGNATURE, 3))
        slots: dict[int, bytes] = {}
        for i in range(sb_count):
            stype, soff = struct.unpack_from(">II", signed, sig_off + 12 + i * 8)
            smagic, slen = struct.unpack_from(">II", signed, sig_off + soff)
            slots[stype] = signed[sig_off + soff : sig_off + soff + slen]
            if stype == 0:
                self.assertEqual(smagic, adhoc_codesign.CSMAGIC_CODEDIRECTORY)
            elif stype == 5:
                self.assertEqual(smagic, adhoc_codesign.CSMAGIC_EMBEDDED_ENTITLEMENTS)
            elif stype == 7:
                self.assertEqual(smagic, adhoc_codesign.CSMAGIC_EMBEDDED_DER_ENTITLEMENTS)
        self.assertEqual(set(slots.keys()), {0, 5, 7})
        cd = slots[0]
        hash_off, _ident_off, n_special, _n_code = struct.unpack_from(">IIII", cd, 16)
        self.assertEqual(n_special, 7)
        self.assertEqual(cd[hash_off - 5 * 32 : hash_off - 4 * 32], hashlib.sha256(slots[5]).digest())
        self.assertEqual(cd[hash_off - 7 * 32 : hash_off - 6 * 32], hashlib.sha256(slots[7]).digest())
        # Verify slot 7 DER payload structure and encoded values
        der_payload = slots[7][8:]
        self.assertEqual(der_payload[0], 0x70)
        self.assertIn(b"\x0c)com.apple.locationd.authorizeapplications\x01\x01\xff", der_payload)
        self.assertIn(b"\x0c\rdisabled-flag\x01\x01\x00", der_payload)
        self.assertIn(b"\x0c\rnumeric-limit\x02\x01*", der_payload)
        self.assertIn(b"\x0c\x11kTCCServicePhotos", der_payload)

    def test_raise_nofile_soft_limit(self) -> None:
        cases = (
            ((1024, 524288), (65536, 524288)),
            ((1024, 32768), (32768, 32768)),
            ((1024, resource.RLIM_INFINITY), (65536, resource.RLIM_INFINITY)),
        )
        for current, expected in cases:
            with (
                mock.patch.object(resource, "getrlimit", return_value=current),
                mock.patch.object(resource, "setrlimit") as setrlimit_mock,
            ):
                in_container_boot._raise_nofile_soft_limit()
                setrlimit_mock.assert_called_once_with(resource.RLIMIT_NOFILE, expected)
        with (
            mock.patch.object(resource, "getrlimit", return_value=(1048576, 1048576)),
            mock.patch.object(resource, "setrlimit") as setrlimit_mock,
        ):
            in_container_boot._raise_nofile_soft_limit()
            setrlimit_mock.assert_not_called()


class AccessibilityBridgeTests(unittest.TestCase):
    def test_macho_linkage(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            for arch, cpu in (("x86_64", 0x01000007), ("arm64", 0x0100000C)):
                output = Path(tmp) / arch
                try:
                    prepare_runtime.compile_a11y_host_bridge(output, arch=arch)
                except FileNotFoundError as exc:
                    if "Required LLVM tool not found" in str(exc):
                        self.skipTest(str(exc))
                    raise
                data = output.read_bytes()
                magic, actual_cpu, _, _, commands = struct.unpack_from("<5I", data)
                self.assertEqual((magic, actual_cpu), (0xFEEDFACF, cpu))
                offset = 32
                dependencies = []
                for _ in range(commands):
                    kind, size, name = struct.unpack_from("<3I", data, offset)
                    if kind == 0xC:  # LC_LOAD_DYLIB
                        dependencies.append(data[offset + name : offset + size].split(b"\0")[0])
                    offset += size
                self.assertEqual(dependencies, [b"/usr/lib/libSystem.B.dylib"])

    @unittest.skipUnless(shutil.which("cc"), "native C compiler required")
    def test_shared_image_path_uses_only_stable_exact_headers(self) -> None:
        harness = r"""
#define XSIM_TEST_IMAGE_LOOKUP 1
#include "a11y_host_sim.c"
#include <assert.h>
const char *getprogname(void) { return ""; }
int *__error(void) { static int err; return &err; }
static char region[128];
static unsigned probes, forwards, counts;
static uint32_t loaded = 40, invalidate = 3;
uint32_t _dyld_image_count(void) { ++counts; return loaded; }
static bool changed, missing, uncached;
const void *_dyld_get_shared_cache_range(size_t *length) {
    *length = sizeof(region);
    return uncached ? NULL : region;
}
const void *_dyld_get_image_header(uint32_t i) {
    ++probes;
    if (changed || i >= 40) return NULL;
    return region + i * 2;
}
const char *_dyld_get_image_name(uint32_t i) {
    if (i == invalidate) changed = true;
    return missing ? NULL : region + i * 2 + 1;
}
const char *dyld_image_path_containing_address(const void *address) {
    ++forwards;
    return address;
}
int main(void) {
    assert(!uses_image_path_hint(NULL));
    assert(!uses_image_path_hint("PosterBoard"));
    assert(!uses_image_path_hint("MyWeatherPoster"));
    assert(!uses_image_path_hint("MercuryPosterExtensionHelper"));
    assert(uses_image_path_hint("SpringBoard"));
    assert(uses_image_path_hint("MercuryPosterExtension"));
    assert(uses_image_path_hint("WeatherPoster"));
    assert(uses_image_path_hint("WidgetRenderer_Default"));
    assert(uses_image_path_hint("Spotlight"));
    assert(!uses_image_path_hint("SpotlightHelper"));
    assert(!uses_image_path_hint("MTLCompilerService"));
    assert(uses_image_path_hint("PhotosPosterProvider"));
    assert(image_path(region) == region && !probes);
    image_path_enabled = uses_image_path_hint("ClockPosterExtension");
    uncached = true;
    assert(image_path(region) == region && !probes);
    uncached = false;
    assert(image_path(NULL) == NULL && !probes);
    assert(image_path(region + sizeof(region)) == region + sizeof(region) && !probes);
    assert(image_path(region) == region + 1);
    assert(image_path(region + 2) == region + 3);
    assert(probes == 4 && forwards == 4 && !counts);
    missing = true;
    assert(image_path(region + 4) == region + 4);
    missing = false;
    assert(image_path(region + 6) == region + 6 && changed);
    changed = false;
    probes = 0;
    assert(image_path(region + 1) == region + 1 && probes <= 32);
    /* Late notifications repeat the newest header or arrive out of order. */
    assert(image_path(region + 78) == region + 79);
    assert(image_path(region + 78) == region + 79);
    assert(image_path(region + 48) == region + 49);
    assert(image_path(region) == region + 1 && forwards == 7);
    /* Never extend the search across the whole list or trust a stale count. */
    assert(image_path(region + 40) == region + 40);
    loaded = 0;
    assert(image_path(region + 78) == region + 78);
    loaded = 42;
    assert(image_path(region + 78) == region + 79);
    missing = true;
    assert(image_path(region + 76) == region + 76);
    missing = false;
    invalidate = 38;
    assert(image_path(region + 76) == region + 76 && changed);
    assert(forwards == 11);
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "image-path"
            subprocess.run(
                ["cc", "-std=c11", "-O2", "-I", REPO_ROOT / "adapters/display", "-x", "c", "-", "-ldl", "-o", binary],
                input=harness.encode(),
                check=True,
            )
            subprocess.run([binary], env={}, check=True)

    @unittest.skipUnless(shutil.which("cc"), "native C compiler required")
    def test_native_walk_and_ndjson(self) -> None:
        # Include the actual encoder in a native executable. No Darwin library or socket is needed.
        harness = r"""
#include "a11y_host_sim.c"
const char *getprogname(void) { return ""; }
int *__error(void) { static int err; return &err; }
static Id missing(const char *name) { (void)name; return NULL; }
static const char *node_name(Id obj) { (void)obj; return "AccessibilityNode"; }
/* Model a non-UIView container with 17 leaves. Each successful probe
 * selects a function matching the exact ABI of the next message send. */
static int root, list, leaves[17], unexpected, measurements;
static bool dom;
static unsigned char probe(Id obj, Sel cmd, Sel key);
static Id children(Id obj, Sel cmd) { message = probe; return &list; }
static Size length(Id obj, Sel cmd) { message = probe; return 17; }
static Id element(Id obj, Sel cmd, Size index) { message = probe; return &leaves[index]; }
static unsigned char is_leaf(Id obj, Sel cmd) { message = probe; return obj != &root; }
static CGRect frame(Id obj, Sel cmd) {
    message = probe;
    measurements++;
    return (CGRect){1, 2, 3, 4};
}
#if defined(__x86_64__)
static void indirect_frame(CGRect *out, Id obj, Sel cmd) { *out = frame(obj, cmd); }
#endif
static unsigned char probe(Id obj, Sel cmd, Sel key) {
    if (key == selectors.alpha || key == selectors.isHidden || key == selectors.hidden ||
        key == selectors.subviews || key == selectors.bounds ||
        (obj == &root && (key == selectors.accessibilityFrame ||
                          (!dom && key == selectors.accessibilityElementCount)))) unexpected++;
    if (key == selectors.isAccessibilityElement) message = is_leaf;
    else if (obj == &root && key == (dom ? selectors.accessibilityChildren : selectors.accessibilityElements))
        message = children;
    else if (obj == &list && key == selectors.count) message = length;
    else if (obj == &list && key == selectors.objectAtIndex) message = element;
    else if (key == selectors.accessibilityFrame) message = frame;
    else return 0;
    return 1;
}
static bool check_tree(bool web) {
    dom = web;
    measurements = 0;
    message = probe;
#if defined(__x86_64__)
    stret = indirect_frame;
#endif
    Tree tree = {.kind = web ? WebContent : App};
    walk(&tree, &root, 0);
    free(tree.reply.bytes);
    return !unexpected && tree.node_count == 17 && measurements == 17;
}
/* A screen with an alert view between two other elements. Only the alert's own button is marked. */
static int screen, alert_view, screen_list, alert_list, view_type, alert_type;
static unsigned char probe_alert(Id obj, Sel cmd, Sel key);
static Id alert_children(Id obj, Sel cmd) { message = probe_alert; return obj == &screen ? &screen_list : &alert_list; }
static Size alert_length(Id obj, Sel cmd) { message = probe_alert; return obj == &screen_list ? 3 : 1; }
static Id alert_element(Id obj, Sel cmd, Size index)
{
    message = probe_alert;
    if (obj == &alert_list) return &leaves[3];
    return index == 1 ? (Id)&alert_view : (Id)&leaves[index];
}
static unsigned char alert_leaf(Id obj, Sel cmd) { message = probe_alert; return obj != &screen && obj != &alert_view; }
static unsigned char alert_kind(Id obj, Sel cmd, Id type) { message = probe_alert; return obj == &alert_view; }
static CGRect alert_frame(Id obj, Sel cmd) { message = probe_alert; return (CGRect){1, 2, 3, 4}; }
#if defined(__x86_64__)
static void indirect_alert_frame(CGRect *out, Id obj, Sel cmd) { *out = alert_frame(obj, cmd); }
#endif
static unsigned char probe_alert(Id obj, Sel cmd, Sel key)
{
    bool list_object = obj == &screen_list || obj == &alert_list;
    if (list_object && key == selectors.count) message = alert_length;
    else if (list_object && key == selectors.objectAtIndex) message = alert_element;
    else if (key == selectors.isAccessibilityElement) message = alert_leaf;
    else if (key == selectors.isKindOfClass) message = alert_kind;
    else if (key == selectors.accessibilityElements) message = alert_children;
    else if (key == selectors.accessibilityFrame) message = alert_frame;
    else return 0;
    return 1;
}
static bool print_alert(void)
{
    classes.UIView = &view_type;
    classes._UIAlertControllerView = &alert_type;
    message = probe_alert;
#if defined(__x86_64__)
    stret = indirect_alert_frame;
#endif
    Tree tree = {.kind = SpringBoard};
    LITERAL(&tree.reply, "{\"nodes\":[");
    walk(&tree, &screen, 0);
    LITERAL(&tree.reply, "]");
    return send_packet(1, finish(&tree.reply));
}
int main(void) {
#define SET_SELECTOR(field, name) selectors.field = &selectors.field;
    SELECTORS(SET_SELECTOR)
    program = "Preferences";
    cls = missing;
    object_name = node_name;
    Request request = {.req_id = UINT64_MAX};
    if (!send_packet(1, snapshot(&request, false, NULL))) return 1;

    Json out = {0};
    LITERAL(&out, "{\"text\":");
    const char sample[] = "\x00\t\r\n\x1f\"\\é🧭\x80\xf0";
    json_string(&out, sample, sizeof(sample) - 1);
    LITERAL(&out, ",\"numbers\":[");
    json_real(&out, -3.125);
    LITERAL(&out, ",");
    json_real(&out, __builtin_inf());
    LITERAL(&out, ",");
    json_real(&out, __builtin_nan(""));
    LITERAL(&out, "],\"nodes\":[");
    for (int i = 0; i < 40; i++)
        if (!collect_node(NULL, NULL, &out, (CGRect){1,2,3,4}, true, false, i == 1, i != 0)) return 2;
    LITERAL(&out, "]");
    if (out.length <= 4096 || !send_packet(1, finish(&out))) return 3;

    Json overflow = {0};
    LITERAL(&overflow, "{");
    write_bytes(&overflow, "", MaxReply);
    if (!overflow.failed || finish(&overflow).bytes) return 4;
    if (!check_tree(false) || !check_tree(true)) return 5;
    if (!print_alert()) return 6;
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "encode"
            subprocess.run(
                ["cc", "-std=c11", "-O2", "-I", REPO_ROOT / "adapters/display", "-x", "c", "-", "-ldl", "-o", binary],
                input=harness.encode(),
                check=True,
            )
            data = subprocess.check_output([binary], env={})
        self.assertEqual(data.count(b"\n"), 3)
        snapshot, encoded, dialog = map(json.loads, data.splitlines())
        self.assertEqual([node.get("alert") for node in dialog["nodes"]], [None, True, None])
        self.assertEqual(snapshot.pop("op"), "snapshot_reply")
        self.assertEqual(snapshot.pop("req_id"), 2**64 - 1)
        self.assertGreater(snapshot.pop("pid"), 0)
        self.assertEqual(
            snapshot,
            dict(
                process="Preferences",
                bundle_id="",
                kind="app",
                screen_w=0,
                screen_h=0,
                scale=0,
                native_scale=0,
                locked=False,
                cover_sheet=False,
                front_pid=0,
                front_bundle=None,
                modal_pid=0,
                nodes=[],
                webviews=[],
            ),
        )
        self.assertEqual(encoded["text"], '\x00\t\r\n\x1f"\\é🧭��')
        self.assertEqual(encoded["numbers"], [-3.125, 0, 0])
        self.assertEqual(len(encoded["nodes"]), 40)
        self.assertEqual([i for i, node in enumerate(encoded["nodes"]) if "alert" in node], [1])
        self.assertIs(encoded["nodes"][1]["alert"], True)
        self.assertEqual(
            encoded["nodes"][0],
            dict(
                x=1,
                y=2,
                w=3,
                h=4,
                role="other",
                label="",
                value=None,
                identifier=None,
                hint=None,
                enabled=True,
                traits=0,
            ),
        )

    @unittest.skipUnless(shutil.which("cc"), "native C compiler required")
    def test_first_snapshot_starts_application_accessibility(self) -> None:
        harness = r"""
#include "a11y_host_sim.c"
extern void *memset(void *, int, Size);
const char *getprogname(void) { return ""; }
int *__error(void) { static int err; return &err; }
static unsigned char on;
static int enables;
static unsigned images;
static bool loaded;
static unsigned char is_enabled(void) { return on; }
static void set_enabled(unsigned char value) { enables += value == 1; }
static unsigned image_count(void) { return images; }
static Id find_class(const char *name)
{
    return loaded && !strcmp(name, "UIApplicationAccessibility") ? (Id)&loaded : NULL;
}
static const char *node_name(Id obj) { (void)obj; return "AccessibilityNode"; }
static void run_now(void *queue, void *context, Callback callback) { (void)queue; callback(context); }
static void run_never(void *queue, void *context, Callback callback) { (void)queue, (void)context, (void)callback; }
static void *push_pool(void) { return NULL; }
static void pop_pool(void *pool) { (void)pool; }
static void reset(void)
{
    memset(&accessibility, 0, sizeof(accessibility));
    accessibility.resolved = true;
    accessibility.enabled = is_enabled;
    accessibility.enable = set_enabled;
    accessibility.image_count = image_count;
    on = 0, enables = 0, images = 100, loaded = false;
}
int main(void) {
#define SET_SELECTOR(field, name) selectors.field = &selectors.field;
    SELECTORS(SET_SELECTOR)
    program = "Preferences";
    cls = find_class;
    object_name = node_name;
    pool_push = push_pool;
    pool_pop = pop_pool;

    /* The preference is requested once and nothing is reported until UIKit loads. */
    reset();
    if (accessibility_started(false, 1000) || accessibility_started(false, 1100) || enables != 1) return 1;
    on = 1;
    if (accessibility_started(false, 1200)) return 2;
    /* Framework bundles follow UIKit's. Wait until the image count is quiet. */
    loaded = true, images = 103;
    if (accessibility_started(false, 1300) || accessibility_started(false, 2200)) return 3;
    images = 110;
    if (accessibility_started(false, 2300) || accessibility_started(false, 3099)) return 4;
    if (!accessibility_started(false, 3100)) return 5;
    on = 0, loaded = false;
    if (!accessibility_started(false, 3200) || enables != 1) return 6;

    /* Without later bundles, a longer quiet period ends the wait. */
    reset();
    on = 1, loaded = true;
    if (accessibility_started(false, 1000) || accessibility_started(false, 3999)) return 7;
    if (!accessibility_started(false, 4000)) return 8;

    /* Bundles loaded between two requests count as growth from the first one. */
    reset();
    if (accessibility_started(false, 1000)) return 18;
    on = 1, loaded = true, images = 250;
    if (accessibility_started(false, 5000) || accessibility_started(false, 5799)) return 19;
    if (!accessibility_started(false, 5800)) return 20;

    /* WebContent has no UIKit application bundle. */
    reset();
    on = 1;
    if (accessibility_started(false, 1000) || accessibility_started(false, 9000)) return 9;
    if (accessibility_started(true, 9100) || !accessibility_started(true, 12100)) return 10;

    /* A preference that never takes effect stops delaying snapshots. */
    reset();
    if (accessibility_started(false, 1000) || accessibility_started(false, 46000)) return 11;
    if (!accessibility_started(false, 46001) || enables != 1) return 12;

    /* Runtimes without the preference keep their previous behavior. */
    reset();
    accessibility.enable = NULL;
    if (!accessibility_started(false, 1000) || enables) return 13;

    /* A process launched with accessibility on has its bundles already. */
    reset();
    note_launch_accessibility();
    if (accessibility.started) return 14;
    on = 1;
    note_launch_accessibility();
    if (!accessibility_started(false, 1000) || enables) return 15;

    /* The host sees a distinct retryable error, then the tree. */
    reset();
    main_thread.queue = &main_thread;
    main_thread.async = run_now;
    Request request = {.req_id = 7};
    if (!serve_request(1, &request) || enables != 1 || !slot.settling) return 16;

    /* Loading bundles keeps the main thread busy. That is still starting, for a while. */
    if (strcmp(unfinished(true, 5000, "main_thread_timeout"), "accessibility_starting")) return 21;
    if (strcmp(unfinished(true, 49999, "main_thread_busy"), "accessibility_starting")) return 22;
    if (strcmp(unfinished(true, 50000, "main_thread_timeout"), "main_thread_timeout")) return 23;
    if (strcmp(unfinished(false, 5000, "main_thread_busy"), "main_thread_busy")) return 24;
    starting_until = 0;
    slot.running = true;
    request.req_id = 9;
    if (!serve_request(1, &request)) return 25;
    slot.running = false;
    main_thread.async = run_never;
    request.req_id = 10;
    if (!serve_request(1, &request)) return 26;
    main_thread.async = run_now;

    accessibility.started = true;
    request.req_id = 8;
    if (!serve_request(1, &request) || slot.settling) return 17;
    slot.running = true;
    request.req_id = 11;
    if (!serve_request(1, &request)) return 27;
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "start"
            subprocess.run(
                ["cc", "-std=c11", "-O2", "-I", REPO_ROOT / "adapters/display", "-x", "c", "-", "-ldl", "-o", binary],
                input=harness.encode(),
                check=True,
            )
            data = subprocess.check_output([binary], env={})
        starting, busy, late, snapshot, hung = map(json.loads, data.splitlines())
        self.assertEqual(starting.pop("pid"), snapshot["pid"])
        self.assertEqual(starting, {"op": "snapshot_reply", "req_id": 7, "error": "accessibility_starting"})
        self.assertEqual((busy["req_id"], busy["error"]), (9, "accessibility_starting"))
        self.assertEqual((late["req_id"], late["error"]), (10, "accessibility_starting"))
        self.assertEqual((snapshot["req_id"], snapshot["nodes"]), (8, []))
        self.assertNotIn("error", snapshot)
        self.assertEqual((hung["req_id"], hung["error"]), (11, "main_thread_busy"))

    @unittest.skipUnless(shutil.which("cc"), "native C compiler required")
    def test_wb_sync_proxy_hook_locks_and_retains_connection(self) -> None:
        harness = r"""
#include "a11y_host_sim.c"
const char *getprogname(void) { return ""; }
int *__error(void) { static int err; return &err; }

typedef struct {
    void *isa;
    uint32_t lock;
    uint32_t pad;
    Id conn;
} FakeSyncProxy;

typedef struct {
    int refcount;
    bool invalidated;
} FakeConnection;

static FakeSyncProxy g_proxy;
static FakeConnection g_conn;
static int g_distant_proxy;
static int g_sel_setup, g_sel_target, g_sel_proxy;
static int g_lock_calls, g_unlock_calls, g_retain_calls, g_release_calls;
static int g_setup_calls, g_proxy_calls;
static bool g_fail_setup;

static void mock_lock(uint32_t *lock_ptr)
{
    if (lock_ptr != &g_proxy.lock || *lock_ptr != 0) __builtin_abort();
    *lock_ptr = 1;
    g_lock_calls++;
}

static void mock_unlock(uint32_t *lock_ptr)
{
    if (lock_ptr != &g_proxy.lock || *lock_ptr != 1) __builtin_abort();
    *lock_ptr = 0;
    g_unlock_calls++;
}

static Id mock_retain(Id obj)
{
    if (obj != &g_conn || g_proxy.lock != 1 || g_conn.refcount <= 0) __builtin_abort();
    g_conn.refcount++;
    g_retain_calls++;
    return obj;
}

static void mock_release(Id obj)
{
    if (obj != &g_conn || g_proxy.lock != 0 || g_conn.refcount <= 0) __builtin_abort();
    g_conn.refcount--;
    g_release_calls++;
}

static Id mock_msg_send(Id receiver, Sel cmd)
{
    if (cmd == &g_sel_setup) {
        if (receiver != &g_proxy || g_proxy.lock != 0) __builtin_abort();
        g_setup_calls++;
        if (g_fail_setup) g_proxy.conn = NULL;
        return NULL;
    }
    if (cmd == &g_sel_proxy) {
        if (receiver != &g_conn || g_proxy.lock != 0 || g_conn.refcount < 1) __builtin_abort();
        g_proxy_calls++;
        /* Simulate concurrent invalidationHandler clearing _connection while _remoteObjectProxy runs. */
        mock_lock(&g_proxy.lock);
        g_proxy.conn = NULL;
        g_conn.invalidated = true;
        g_conn.refcount--;
        mock_unlock(&g_proxy.lock);
        if (g_conn.refcount < 1) __builtin_abort();
        return &g_distant_proxy;
    }
    __builtin_abort();
}

int main(void)
{
    if (!wb_hook_excluded(NULL) || !wb_hook_excluded("") ||
        !wb_hook_excluded("SpringBoard") || !wb_hook_excluded("launchd_sim") ||
        !wb_hook_excluded("xpcproxy") || !wb_hook_excluded("xpcproxy_sim") ||
        !wb_hook_excluded("xsim-appctl") || wb_hook_excluded("ShareExtension") ||
        wb_hook_excluded("MobileSafari") || wb_hook_excluded("Preferences")) {
        return 1;
    }

    wb_sync.message = (void *)mock_msg_send;
    wb_sync.lock = mock_lock;
    wb_sync.unlock = mock_unlock;
    wb_sync.retain = mock_retain;
    wb_sync.release = mock_release;
    wb_sync.setup_if_needed = &g_sel_setup;
    wb_sync.remote_object_proxy = &g_sel_proxy;
    wb_sync.lock_offset = (ptrdiff_t)offsetof(FakeSyncProxy, lock);
    wb_sync.conn_offset = (ptrdiff_t)offsetof(FakeSyncProxy, conn);

    /* Case 1: Active connection survives concurrent invalidation during remoteObjectProxy. */
    g_conn = (FakeConnection){.refcount = 1, .invalidated = false};
    g_proxy = (FakeSyncProxy){.isa = (void *)1, .lock = 0, .conn = &g_conn};
    Id result = hooked_wb_remote_object_proxy(&g_proxy, &g_sel_target);
    if (result != &g_distant_proxy) return 2;
    if (!g_conn.invalidated || g_conn.refcount != 0) return 3;
    if (g_setup_calls != 1 || g_lock_calls != 2 || g_unlock_calls != 2 ||
        g_retain_calls != 1 || g_proxy_calls != 1 || g_release_calls != 1) return 4;

    /* Case 2: _connection is NULL when _lock is acquired; returns NULL without retain/proxy/release. */
    g_fail_setup = true;
    g_proxy.conn = &g_conn;
    Id nil_result = hooked_wb_remote_object_proxy(&g_proxy, &g_sel_target);
    if (nil_result != NULL) return 5;
    if (g_setup_calls != 2 || g_lock_calls != 3 || g_unlock_calls != 3 ||
        g_retain_calls != 1 || g_proxy_calls != 1 || g_release_calls != 1) return 6;

    /* Case 3: Nil self returns NULL immediately. */
    if (hooked_wb_remote_object_proxy(NULL, &g_sel_target) != NULL) return 7;
    if (g_setup_calls != 2) return 8;
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "wb_sync_hook"
            subprocess.run(
                [
                    "cc",
                    "-std=c11",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-O2",
                    "-I",
                    REPO_ROOT / "adapters/display",
                    "-x",
                    "c",
                    "-",
                    "-ldl",
                    "-o",
                    binary,
                ],
                input=harness.encode(),
                check=True,
            )
            subprocess.run([binary], env={}, check=True)


class BootTimelineTests(unittest.TestCase):
    def test_migration_durations_are_separate_from_rendering_phases(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prefs = root / "device/data/Library/Preferences/com.apple.migration.plist"
            prefs.parent.mkdir(parents=True)
            phases = {"migration_seen_ms": 100, "first_frame_ms": 200, "home_ready_ms": 2000}
            data = {"boot_start_unix_ms": 10000, "phases_ms": phases}
            (root / "boot-phases.json").write_text(json.dumps(data))
            duration = "kDMMigrationPluginResultsDuration"
            results = {
                "com.apple.small": {duration: 0.01234},
                "com.apple.large": {duration: 1.25, "kDMMigrationPluginResultsBundlePathKey": "/private/example"},
                "bad": {duration: True},
                "nan": {duration: float("nan")},
                "bad/name": {duration: 1},
                "unrelated": "not a record",
            }
            payload = {"DMLastMigrationResults": {"success": True}, "DMMigrationPluginResults": results}
            prefs.write_bytes(plistlib.dumps(payload, fmt=plistlib.FMT_BINARY))
            os.utime(prefs, (11.5, 11.5))
            report = profile_boot_timeline.profile_session(root)
            self.assertEqual(
                report["migration_plugins"],
                [{"name": "com.apple.large", "duration_ms": 1250}, {"name": "com.apple.small", "duration_ms": 12.34}],
            )
            self.assertNotIn("/private/example", json.dumps(report))
            self.assertIn("com.apple.large 1250.00 ms", profile_boot_timeline.format_table(report))
            self.assertEqual(report["largest_phases"][0], {"name": "home_ready", "duration_ms": 1800})
            by_name = {event["name"]: event["elapsed_ms"] for event in report["milestones"]}
            self.assertEqual(by_name["migration_results_mtime"], 1500)
            for timestamp in (9, 12.1):
                os.utime(prefs, (timestamp, timestamp))
                self.assertEqual(profile_boot_timeline.profile_session(root)["migration_plugins"], [])
            os.utime(prefs, (11, 11))
            target = root / "other.plist"
            prefs.rename(target)
            prefs.symlink_to(target)
            self.assertEqual(profile_boot_timeline.profile_session(root)["migration_plugins"], [])
            prefs.unlink()
            target.rename(prefs)
            del phases["migration_seen_ms"]
            (root / "boot-phases.json").write_text(json.dumps(data))
            self.assertEqual(profile_boot_timeline.profile_session(root)["migration_plugins"], [])

    def test_migration_report_skips_incomplete_or_invalid_preferences(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prefs = root / "device/data/Library/Preferences/com.apple.migration.plist"
            prefs.parent.mkdir(parents=True)
            data = {"boot_start_unix_ms": 10000, "phases_ms": {"migration_seen_ms": 100, "home_ready_ms": 2000}}
            (root / "boot-phases.json").write_text(json.dumps(data))
            for contents in (
                b"bplist00",
                b"<?xml version='1.0'?><plist><dict>",
                plistlib.dumps({"DMUserDataDisposition": {}}),
                plistlib.dumps([]),
            ):
                prefs.write_bytes(contents)
                os.utime(prefs, (11, 11))
                report = profile_boot_timeline.profile_session(root)
                self.assertEqual(report["migration_plugins"], [])
                self.assertNotIn("migration_results_mtime", profile_boot_timeline.format_table(report))

    def test_local_guest_timestamps_and_ui_import_duration(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            data = {
                "boot_start_unix_ms": 1700000000000,
                "host_tz": "Etc/GMT-2",
                "phases_ms": {"import_ui_ms": 12, "total_in_container_launch_ms": 100},
            }
            (root / "boot-phases.json").write_text(json.dumps(data))
            logs = root / "logs"
            logs.mkdir()
            line = "2023-11-15 00:13:20.123 backboardd[1:1] Initialized Simulator HID System Manager: <SimHIDSystem>"
            (logs / "backboardd.log").write_text(line)
            report = profile_boot_timeline.profile_session(root)
            self.assertEqual(report["import_ui_ms"], 12)
            self.assertIn("UI import", profile_boot_timeline.format_table(report))
            by_name = {event["name"]: event["elapsed_ms"] for event in report["milestones"]}
            self.assertEqual(by_name["backboardd HID initialized"], 123)
            for zone in ("../UTC", "Missing/Zone", None):
                self.assertEqual(profile_boot_timeline.timestamp(line, {"host_tz": zone}), (None, None))

    def test_inline_call_failure_and_springboard_exit_before_home(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            phases = root / "boot-phases.json"
            phases.write_text('{"phases_ms":{"first_frame_ms":100}}')
            (root / "dserver.log").write_text(
                "[200ms](thread, Error) a call threw (Attempt to suspend during inline call); "
                "its process is ended, not the server\n"
                "[250ms](process, Warning) XSIM_SB_DYING state=Z exit_code=9\n"
            )
            report = profile_boot_timeline.profile_session(root)
            self.assertEqual(report["warnings"], ["SpringBoard exited without a recorded Home readiness marker"])
            self.assertIn("Attempt to suspend during inline call", profile_boot_timeline.format_table(report))
            phases.write_text('{"phases_ms":{"home_ready_ms":150}}')
            self.assertEqual(profile_boot_timeline.profile_session(root)["warnings"], [])

    def test_guest_exec_and_migration_markers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "dserver.log"
            log.write_text(
                "[100ms] execve expand /overlay/sbin/launchd_sim -> /ios-mount/sbin/launchd_sim, ret 0\n"
                "[110ms] execve expand /overlay/usr/libexec/lsd -> /ios-mount/usr/libexec/lsd, ret 2\n"
                "[120ms] execve expand /overlay/usr/libexec/lsd -> /ios-mount/usr/libexec/lsd, ret 0\n"
                "[125ms] launching SpringBoard\n"
                "[130ms] Starting services: _LSDReadService\n"
                "[140ms] [SystemShell] checkIn(first): (waits for migration:YES)\n"
                "[150ms] #LSDatabaseBuilder Seeding database with UID: 1000\n"
                "[160ms] LSDatabaseBuilder: posting LSNotificationDatabaseSeedingComplete for UID 1000\n"
                "[170ms] [SystemShell] checkIn(first): complete\n"
                "[180ms] Error obtaining remote object proxy, service named com.apple.localizationswitcherd\n"
                "[190ms] Reloading extension: widget descriptors that do not match current locale token: nil\n"
                "[200ms] Reloading extension: widget descriptors that do not match current locale token: nil\n"
                "[210ms] [Migration] Reaping snapshots for reasons: language change\n"
                "[220ms] [DataStore] Dynamic descriptors have exceeded expiration interval '28800'\n"
                "[230ms] XSIM_SB_DYING exit_code=139\n"
            )
            events = profile_boot_timeline.log_events(log, {}, [])
            self.assertEqual(
                [(e.name, e.elapsed_ms) for e in events],
                [
                    ("launch launchd_sim", 100),
                    ("launch lsd", 120),
                    ("launch SpringBoard", 125),
                    ("SpringBoard first check-in started", 140),
                    ("LaunchServices seeding started", 150),
                    ("LaunchServices seeding complete", 160),
                    ("SpringBoard first check-in complete", 170),
                    ("localizationswitcherd lookup failed", 180),
                    ("widget descriptor reload (missing locale token)", 190),
                    ("PosterBoard discarding snapshots (language change)", 210),
                    ("PosterBoard dynamic descriptors expired", 220),
                    ("SpringBoard exited", 230),
                ],
            )

    def test_repeated_markers_keep_first_timestamp_and_count_per_log(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "boot-phases.json").write_text("{}")
            (root / "dserver.log").write_text(
                "[20ms] launch daemon com.apple.lsd\n"
                "[30ms] XSIM_SB_DYING\n"
                "[40ms] launch daemon com.apple.lsd\n"
                "[50ms] XSIM_SB_DYING\n"
                "[60ms] launch daemon com.apple.lsd\n"
            )
            (root / "logs").mkdir()
            (root / "logs/ui.log").write_text(
                "[10ms] launch daemon com.apple.lsd\n[70ms] launching SpringBoard\n[80ms] launch daemon com.apple.lsd\n"
            )
            report = profile_boot_timeline.profile_session(root)
            self.assertEqual(
                [(e["name"], e["source"], e["elapsed_ms"], e["occurrences"]) for e in report["milestones"]],
                [
                    ("launch com.apple.lsd", "ui.log", 10, 2),
                    ("launch com.apple.lsd", "dserver.log", 20, 3),
                    ("SpringBoard exited", "dserver.log", 30, 2),
                    ("launch SpringBoard", "ui.log", 70, 1),
                ],
            )
            self.assertEqual(
                report["repeated_markers"],
                [
                    {"name": "launch com.apple.lsd", "source": "dserver.log", "count": 3},
                    {"name": "SpringBoard exited", "source": "dserver.log", "count": 2},
                    {"name": "launch com.apple.lsd", "source": "ui.log", "count": 2},
                ],
            )
            text = profile_boot_timeline.format_table(report)
            self.assertIn("Repeated markers", text)
            self.assertIn("3x  dserver.log  launch com.apple.lsd", text)

    def test_marker_limit_still_counts_existing_markers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "dserver.log"
            log.write_text("launch a\nlaunch b\nlaunch c\nlaunch a\n")
            warnings: list[str] = []
            with mock.patch.object(profile_boot_timeline, "MAX_EVENTS_PER_LOG", 2):
                events = profile_boot_timeline.log_events(log, {}, warnings)
            self.assertEqual([(e.name, e.occurrences) for e in events], [("launch a", 2), ("launch b", 1)])
            self.assertEqual(warnings, ["dserver.log reached the event limit"])

    def test_inaccessible_server_log_preserves_readable_timings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "boot-phases.json").write_text('{"phases_ms":{"first_frame_ms":100}}')
            (root / "dserver.log").write_text("[20ms] launch daemon com.apple.lsd\n")
            original = Path.is_file

            def restricted(path: Path) -> bool:
                if "prefix" in path.parts:
                    raise PermissionError
                return original(path)

            with mock.patch.object(Path, "is_file", restricted):
                report = profile_boot_timeline.profile_session(root)
            self.assertEqual(report["first_frame_ms"], 100)
            self.assertEqual(report["repeated_markers"], [])
            self.assertNotIn("Repeated markers", profile_boot_timeline.format_table(report))
            self.assertEqual(report["milestones"][0]["name"], "launch com.apple.lsd")

    def test_session_clocks_and_phase_durations(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            data = {
                "boot_profile": "full",
                "boot_start_unix_ms": 1700000000000,
                "boot_start_monotonic_ms": 5000,
                "phases_ms": {
                    "prepare_stage_ms": 100,
                    "services_start_ms": 105,
                    "load_parent_ms": 50,
                    "darlingserver_ready_ms": 50,
                    "host_services_ms": 80,
                    "service_wait_start_ms": 156,
                    "register_and_import_ui_ms": 15,
                    "import_ui_ms": 15,
                    "total_in_container_launch_ms": 200,
                    "migration_seen_ms": 650,
                    "ls_store_mtime_ms": 884,
                    "ls_system_store_mtime_ms": 813,
                    "first_frame_ms": 810,
                    "home_ui_seen_ms": 890,
                    "wallpaper_seen_ms": 900,
                    "home_ready_ms": 1150,
                    "deferred_jobs_ms": 32,
                    "deferred_rc": 0,
                },
                "host_services_ms": {"display": 20, "input": 12},
            }
            (root / "boot-phases.json").write_text(json.dumps(data))
            server = root / "prefix/private/var/log/dserver.log"
            server.parent.mkdir(parents=True)
            server.write_text(
                "[1700000000.135000](call, Error)[P:14(2)] XSIM_EXECUTABLE_PATH pid=14(2) birth=1 "
                "path=/usr/libexec/runningboardd\n"
                "[1700000000.405123](process, Warning)[P:31(4)] XSIM_SPRINGBOARD_LOAD_VALID pid=31 epoch=1 valid=1\n"
                "[1700000000.244000](process, Warning) XSIM_LSD_LOAD_VALID pid=12\n"
                "[1700000000.250000](process, Warning) XSIM_INSTALLD_LOAD_VALID pid=13\n"
                "[1700000000.550000](process, Warning) XSIM_LSD_LOAD_VALID pid=42\n"
                "[1700000000.150000](process, Info) launching daemon com.apple.backboardd\n"
            )
            logs = root / "logs"
            logs.mkdir()
            (logs / "sfb.log").write_bytes(
                b"\xff\nmono_ms=5160 presentation listener ready\n[780ms] SFB frame provenance: host_pid=1\n"
            )
            (logs / "ui.log").write_text("2023-11-14T22:13:20.500Z Runtime host initializer completed\n")
            report = profile_boot_timeline.profile_session(root)
            self.assertFalse(report["warnings"])
            rows = report["milestones"]
            times = [row["elapsed_ms"] for row in rows]
            self.assertEqual(times, sorted(times))
            by_name = {row["name"]: row["elapsed_ms"] for row in rows}
            self.assertEqual(len(rows), len(by_name))
            self.assertEqual(by_name["migration_seen"], 650)
            self.assertEqual(by_name["ls_store_mtime"], 884)
            self.assertEqual(by_name["ls_system_store_mtime"], 813)
            self.assertEqual(by_name["display ready"], 176)
            self.assertEqual(by_name["host_services"], 185)
            self.assertEqual(by_name["launch com.apple.backboardd"], 150)
            self.assertEqual(by_name["launch runningboardd"], 135)
            self.assertEqual(by_name["XSIM_SPRINGBOARD_LOAD_VALID"], 405.123)
            self.assertEqual(by_name["XSIM_LSD_LOAD_VALID"], 244)
            self.assertEqual(by_name["XSIM_INSTALLD_LOAD_VALID"], 250)
            self.assertEqual(by_name["sfb ready"], 160)
            self.assertEqual(by_name["sfb first frame"], 780)
            self.assertEqual(by_name["ui initialized"], 500)
            self.assertEqual(by_name["deferred_jobs"], 1182)
            self.assertEqual(sum(row["duration_ms"] or 0 for row in rows), 1182)
            self.assertEqual(report["largest_phases"][0], {"name": "first_frame", "duration_ms": 610})
            command = [sys.executable, RUNTIME_DIR / "profile_boot_timeline.py", "--session-dir", root]
            self.assertEqual(json.loads(subprocess.check_output([*command, "--json"])), report)
            self.assertIsNone(report["boot_cli_ms"])
            measured = json.loads(subprocess.check_output([*command, "--boot-cli-ms", "940.5", "--json"]))
            self.assertEqual(measured["boot_cli_ms"], 940.5)
            for name in ("first_frame", "home_ui_seen", "wallpaper_seen", "home_ready"):
                self.assertEqual(measured[name + "_ms"], by_name[name])
            self.assertEqual(measured["milestones"], rows)
            invalid = subprocess.run([*command, "--boot-cli-ms", "nan"], capture_output=True)
            self.assertEqual(invalid.returncode, 2)
            self.assertIn("Largest phases  first_frame 610.00 ms", subprocess.check_output(command, text=True))

    def test_frame_ring_has_no_first_frame_timestamp(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            parent = Path(tmp)
            root = parent / "session"
            root.mkdir()
            (root / "boot-phases.json").write_text('{"boot_start_unix_ms":1700000000000}')
            sockets = parent / "run"
            sockets.mkdir()
            (parent / "session.json").write_text(json.dumps({"socket_dir": str(sockets)}))
            ring = sockets / "frames.shm"
            header = struct.pack("<4sIIIQQIIIIIQI", b"XSFR", 1, 64, 2, 16, 23, 1, 2, 2, 8, 0x42475241, 16, 0)
            for broken in (header[:32], header + bytes(31), b"bad!" + header[4:] + bytes(32)):
                ring.write_bytes(broken)
                report = profile_boot_timeline.profile_session(root)
                self.assertFalse(report["milestones"])
                self.assertTrue(any("frames.shm" in message for message in report["warnings"]))
            ring.write_bytes(header + bytes(32))
            os.utime(ring, (1700000001, 1700000001))
            (event,) = profile_boot_timeline.profile_session(root)["milestones"]
            self.assertEqual(event["name"], "ring mtime (seq=23, 2x2)")
            self.assertEqual(event["elapsed_ms"], 1000)
            self.assertIsNone(event["duration_ms"])

    def test_failed_deferred_bootstrap_and_exact_completion(self) -> None:
        warnings: list[str] = []
        phases = {"home_ready_ms": 125, "deferred_jobs_ms": 50, "deferred_done_ms": 180, "deferred_rc": 7}
        events = profile_boot_timeline.phase_events({"phases_ms": phases}, warnings)
        self.assertEqual(events[-1].elapsed_ms, 180)
        self.assertEqual(events[-1].duration_ms, 55)
        self.assertIn("rc=7", warnings[0])

    def test_partial_and_invalid_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(ValueError):
                profile_boot_timeline.profile_session(root / "absent")
            self.assertFalse(profile_boot_timeline.profile_session(root)["milestones"])
            (root / "dserver.log").write_text(
                "[1700000000.100000](process, Warning) XSIM_LSD_LOAD_VALID pid=31 epoch=23 valid=0\n"
                "XSIM_INSTALLD_LOAD_VALID pid=17 epoch=111 valid=1\n"
            )
            for content in ("{", "[]", '{"phases_ms":[]}', '{"phases_ms":{"first_frame_ms":NaN,"home_ready_ms":-1}}'):
                (root / "boot-phases.json").write_text(content)
                report = profile_boot_timeline.profile_session(root)
                self.assertTrue(report["warnings"])
                self.assertIsNone(report["home_ready_ms"])
                first, second = report["milestones"]
                self.assertEqual(first["name"], "XSIM_LSD_LOAD_VALID (invalid)")
                self.assertEqual(first["unix_ms"], 1700000000100)
                self.assertIsNone(first["elapsed_ms"])
                self.assertIsNone(second["elapsed_ms"])
                self.assertIsNone(second["unix_ms"])
                self.assertFalse(report["largest_phases"])

    def test_positional_session_dir_and_unreadable_nested_dserver_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            other = root / "other"
            other.mkdir()
            sess = root / "session"
            nested = sess / "prefix/private/var/log/dserver.log"
            nested.parent.mkdir(parents=True)
            nested.write_text("[999ms] launch nested_ignored\n")
            fallback = sess / "dserver.log"
            fallback.write_text("[25ms] launch com.apple.lsd\n")
            (sess / "boot-phases.json").write_text('{"phases_ms":{"first_frame_ms":90}}')
            try:
                os.chmod(nested, 0o000)
                if not os.access(nested, os.R_OK):
                    report = profile_boot_timeline.profile_session(sess)
                    self.assertEqual(report["warnings"], [])
                    names = [item["name"] for item in report["milestones"]]
                    self.assertIn("launch com.apple.lsd", names)
                    self.assertNotIn("launch nested_ignored", names)
            finally:
                os.chmod(nested, 0o644)

            script = str(RUNTIME_DIR / "profile_boot_timeline.py")
            pos_cmd = [sys.executable, script, str(sess), "--json"]
            opt_cmd = [sys.executable, script, "--session-dir", str(sess), "--json"]
            self.assertEqual(json.loads(subprocess.check_output(pos_cmd)), json.loads(subprocess.check_output(opt_cmd)))
            self.assertEqual(subprocess.run([sys.executable, script], capture_output=True).returncode, 2)
            self.assertEqual(
                subprocess.run(
                    [sys.executable, script, str(sess), "--session-dir", str(other)], capture_output=True
                ).returncode,
                2,
            )


class WatchdogAndTelemetryTests(unittest.TestCase):
    def test_xctest_reuses_expired_live_handoff_and_rejects_pid_reuse(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "fleet/leases/A.json"
            path.parent.mkdir(parents=True)
            lease = dict(
                owner_kind="simctl",
                holder_pid=os.getpid(),
                holder_start_ticks=boot_session.proc_starttime(os.getpid()),
                external_process_lease=True,
                expires_unix_ms=0,
            )
            path.write_text(json.dumps(lease))
            guard = xctest_runner.acquire_fleet_lease(root, "A", "run", 0)
            guard.release()
            self.assertEqual(json.loads(path.read_text()), lease)
            lease["holder_start_ticks"] = 0
            path.write_text(json.dumps(lease))
            guard = xctest_runner.acquire_fleet_lease(root, "A", "run", 0)
            self.assertEqual(guard.payload["owner_kind"], "xctest")
            guard.release()
            self.assertFalse(path.exists())

    def test_cleanup_uses_only_the_container_id_from_this_launch(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(subprocess, "run") as command:
            cidfile = Path(tmp) / "container.id"
            boot_session._cleanup_owned_container("podman", cidfile)
            cidfile.write_text("unrelated-name")
            boot_session._cleanup_owned_container("podman", cidfile)
            command.assert_not_called()
            cid = "a" * 64
            cidfile.write_text(cid + "\n")
            boot_session._cleanup_owned_container("podman", cidfile)
            self.assertEqual(
                [c.args[0] for c in command.call_args_list],
                [["podman", "stop", "-t", "3", cid], ["podman", "rm", "-f", cid]],
            )
            self.assertFalse(cidfile.exists())

    def test_container_watch_checks_process_identity_and_freeze_before_inspect(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            freeze = Path(tmp) / "cgroup.freeze"
            freeze.write_text("0")
            watch = boot_session.ContainerWatch("docker", "fixture")
            deadline = time.monotonic() + 5
            with (
                mock.patch.object(boot_session, "_freeze_path", return_value=freeze),
                mock.patch.object(boot_session, "proc_starttime", return_value=42) as ticks,
                mock.patch.object(
                    subprocess, "run", return_value=subprocess.CompletedProcess([], 0, "true|false|9")
                ) as inspect,
            ):
                self.assertTrue(watch.running(deadline))
                self.assertTrue(watch.running(deadline))
                freeze.write_text("1")
                self.assertFalse(watch.running(deadline))
                freeze.write_text("0")
                ticks.return_value = 43
                self.assertFalse(watch.running(deadline))
                inspect.assert_called_once()
                ticks.return_value = None
                self.assertTrue(watch.running(deadline))
                self.assertEqual(inspect.call_count, 2)
            for status, expected in [("S", 42), ("Z", 0), ("X", 0)]:
                raw = f"9 (name) with spaces) {status} " + "0 " * 18 + "42 0"
                with mock.patch.object(Path, "read_bytes", return_value=raw.encode()):
                    self.assertEqual(boot_session.proc_starttime(9), expected)
            with mock.patch.object(Path, "read_bytes", return_value=b"malformed"):
                self.assertIsNone(boot_session.proc_starttime(9))

    def test_container_watch_timeout_and_log_failures_are_bounded(self) -> None:
        watch = boot_session.ContainerWatch("docker", "fixture")
        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(subprocess, "run", side_effect=subprocess.TimeoutExpired("docker", 5)) as command,
        ):
            self.assertFalse(watch.running(time.monotonic() + 2))
            self.assertLessEqual(command.call_args.kwargs["timeout"], 2)
            logs = boot_session._container_logs("docker", "fixture", Path(tmp))
            self.assertIn("timed out", logs)
            self.assertEqual(command.call_args.kwargs["timeout"], 8)
            self.assertEqual((Path(tmp) / "container.log").read_text(), logs)
            command.side_effect = PermissionError("denied")
            logs = boot_session._container_logs("docker", "fixture", Path(tmp) / "missing")
            self.assertIn("denied", logs)
            self.assertIn("Cannot write", logs)

    def test_xctest_command_and_guest_wait_share_optional_deadline(self) -> None:
        runner = xctest_runner
        key = "XSIM_XCTEST_HOSTED_TIMEOUT_SECS"
        args = argparse.Namespace(replace_dead=False, watchdog_timeout=10, command_timeout=None)
        with mock.patch.object(subprocess, "Popen") as popen:
            proc = popen.return_value.__enter__.return_value
            proc.returncode = 0
            proc.communicate.return_value = ("finished", "")
            result = runner._run_command(args, "D", ["runner"], {})
            proc.communicate.assert_called_once_with(timeout=None)
            self.assertEqual(result.stdout, "finished")
        for recovery, env, expected in [
            (False, {}, "inf"),
            (False, {key: "0"}, "inf"),
            (True, {}, "120"),
            (True, {key: "bad"}, "120"),
            (False, {"XSIM_XCTEST_TIMEOUT_SECS": "900"}, "900"),
            (False, {key: " 3600 ", "XSIM_XCTEST_TIMEOUT_SECS": "900"}, "3600"),
            (True, {key: "601"}, "601"),
        ]:
            args.replace_dead = recovery
            with mock.patch("sys.stderr", new_callable=StringIO) as err:
                args.command_timeout = runner._hosted_timeout(recovery, env)
            self.assertEqual(f"warning: invalid {key}" in err.getvalue(), env.get(key) in ("0", "bad"))
            with mock.patch.object(runner, "_run_command") as run:
                runner._wait_hosted_app(args, "xsim", "D", "app", Path("Host.app"), "podman", "device", env)
                self.assertEqual(run.call_args.args[2][-3], expected)
                self.assertEqual(run.call_args.kwargs["limit"], None if expected == "inf" else int(expected) + 15)

    def test_xctest_invalid_hosted_limit_warns_and_uses_legacy_limit(self) -> None:
        key = "XSIM_XCTEST_HOSTED_TIMEOUT_SECS"
        legacy = "XSIM_XCTEST_TIMEOUT_SECS"
        for raw in ("", "0", "-1", "bad", str(2**64)):
            with mock.patch("sys.stderr", new_callable=StringIO) as err:
                self.assertEqual(xctest_runner._hosted_timeout(True, {key: raw, legacy: "7"}), 7)
                self.assertIn(f"warning: invalid {key}", err.getvalue())
                self.assertIn(legacy, err.getvalue())

    def test_xctest_invalid_timeouts_warn_only_once_per_run(self) -> None:
        runner = xctest_runner
        env = {"XSIM_XCTEST_HOSTED_TIMEOUT_SECS": "bad", "XSIM_XCTEST_TIMEOUT_SECS": "-1"}
        with (
            mock.patch.dict(os.environ, env),
            mock.patch("sys.stderr", new_callable=StringIO) as err,
            mock.patch.object(subprocess, "Popen") as popen,
        ):
            args, _ = runner._parse_args(["--xctestrun", "plan", "--state-dir", ".", "--devices", "D"])
            proc = popen.return_value.__enter__.return_value
            proc.communicate.return_value = ("", "")
            proc.returncode = 0
            for _ in range(2):
                runner._run_command(args, "D", ["runner"], env)
                runner._wait_hosted_app(args, "xsim", "D", "app", Path("Host.app"), "podman", "device", env)
            self.assertIsNone(args.command_timeout)
            for key in env:
                self.assertEqual(err.getvalue().count(f"warning: invalid {key}"), 1)

    def test_xctest_hosted_exit_124_terminates_and_collects_before_cleanup(self) -> None:
        self._assert_hosted_timeout(outer=False)

    def test_xctest_hosted_outer_watchdog_terminates_and_collects_before_cleanup(self) -> None:
        self._assert_hosted_timeout(outer=True)
        self._assert_hosted_timeout(outer=True, before_launch=True)

    def _assert_hosted_timeout(self, *, outer: bool, before_launch: bool = False) -> None:
        runner = xctest_runner
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            output = root / "devices/D/session/device/data/tmp/xsim-tests/output"
            output.mkdir(parents=True)
            for name in ("host.stdout.log", "host.stderr.log", "events.jsonl", "sample.profraw"):
                (output / name).write_text(name)
            args = argparse.Namespace(
                state_dir=root,
                runtimes_dir=None,
                replace_dead=False,
                watchdog_timeout=60,
                xsim_bin=None,
                command_timeout=1,
            )
            target = mock.Mock(framework="xctest", command_line_args=[])
            stage = ([], "podman", "device", "dev.test.Host", Path("Host.app"))
            ticks = [0] * 4 + [17] * 3 if before_launch else [0] * 8 + [16] * 3
            with (
                mock.patch.object(os, "killpg") as kill,
                mock.patch.object(runner, "_stage_device", return_value=stage),
                mock.patch.object(runner, "_device_shell", side_effect=lambda *_: shutil.rmtree(output)) as cleanup,
                mock.patch.object(time, "monotonic", side_effect=ticks),
                mock.patch.object(subprocess, "Popen") as popen,
            ):
                proc = popen.return_value.__enter__.return_value
                expected = [1, 17, 1, 16, 1]
                if outer:
                    expected = [1, 17, 0.5, 1] if before_launch else [1, 17, 1, 16, 0.5, 1]
                    proc.communicate.side_effect = [("", "")] * (len(expected) - 3) + [
                        subprocess.TimeoutExpired("wait", expected[-3]),
                        ("partial", ""),
                        ("", ""),
                    ]
                    proc.returncode = 0
                else:
                    proc.communicate.return_value = ("", "")
                    type(proc).returncode = mock.PropertyMock(side_effect=[0, 0, 0, 124, 0])
                code, raw = runner._invoke(args, target, "test", "D", 0, root)
                self.assertEqual(code, 124)
                self.assertEqual(kill.called, outer)
                self.assertEqual("hosted wait watchdog" in raw, outer)
                self.assertEqual([c.kwargs["timeout"] for c in proc.communicate.call_args_list], expected)
                self.assertEqual(popen.call_args.args[0], ["xsim", "simctl", "terminate", "D", "dev.test.Host"])
                cleanup.assert_called_once()
            for marker in ("host.stdout.log", "host.stderr.log", "events.jsonl", "timed out"):
                self.assertIn(marker, raw)
            self.assertEqual([p.read_text() for p in root.glob("*.profraw")], ["sample.profraw"])

    def test_xctest_recovery_and_explicit_command_deadlines(self) -> None:
        runner = xctest_runner
        for recovery, limit in [(True, 120), (False, 1), (True, 601)]:
            args = argparse.Namespace(replace_dead=recovery, watchdog_timeout=10)
            env = {} if limit == 120 else {"XSIM_XCTEST_HOSTED_TIMEOUT_SECS": str(limit)}
            args.command_timeout = runner._hosted_timeout(recovery, env)
            with (
                mock.patch.object(subprocess, "Popen") as popen,
                mock.patch.object(time, "monotonic", side_effect=[0, 0, limit]),
                mock.patch.object(os, "killpg") as kill,
            ):
                proc = popen.return_value.__enter__.return_value
                proc.communicate.side_effect = [subprocess.TimeoutExpired("runner", limit), ("partial", "")]
                with self.assertRaisesRegex(runner.RunFailure, "timed out") as failure:
                    runner._run_command(args, "D", ["runner"], env)
                self.assertEqual(failure.exception.kind, runner.Failure.RUNNER_TIMEOUT)
                self.assertIn("partial", str(failure.exception))
                kill.assert_called_once_with(proc.pid, signal.SIGTERM)

    def test_watchdog_no_inspect_on_valid_pid_and_rejects_stale_or_invalid_health(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            freeze = state / "cgroup.freeze"
            freeze.write_text("0")
            rec = dict(
                socket_dir=tmp,
                engine="docker",
                container_name="fixture",
                container_pid=9,
                container_starttime=42,
                serve_pid=10,
                serve_starttime=42,
                cgroup_freeze_path=str(freeze),
            )
            with (
                mock.patch.object(xctest_runner, "_session", return_value=rec),
                mock.patch.object(Path, "is_socket", return_value=True),
                mock.patch.object(boot_session, "proc_starttime", return_value=42),
                mock.patch.object(
                    subprocess, "run", return_value=subprocess.CompletedProcess([], 0, "true|false")
                ) as inspect,
                mock.patch.object(xctest_runner, "unix_get", return_value=b'{"ok":true}') as get,
            ):
                xctest_runner.probe_device_watchdog(state, "A", 1)
                for field in ("serve_starttime", "container_starttime"):
                    with mock.patch.dict(rec, {field: 43}), self.assertRaises(xctest_runner.RunFailure):
                        xctest_runner.probe_device_watchdog(state, "A", 1)
                for body in (b"", b"invalid", b"[]", b'{"ok":false}'):
                    get.return_value = body
                    with self.assertRaises(xctest_runner.RunFailure):
                        xctest_runner.probe_device_watchdog(state, "A", 1)
                inspect.assert_not_called()
                freeze.unlink()
                get.return_value = b'{"ok":true}'
                xctest_runner.probe_device_watchdog(state, "A", 1)
                inspect.assert_called_once()

    def test_recovery_classification_and_failed_artifacts_do_not_destroy_results(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            args = mock.Mock(
                state_dir=state, devices="pool", replace_dead=True, watchdog_timeout=1, artifacts_dir=state
            )
            worker = xctest_runner._Shard(args, 0, "A", None, None)
            target = xctest_runner.XctestTarget("T", "xctest", state, None, state, None, [], {}, [], [])
            failure = xctest_runner.Failure
            with (
                mock.patch.object(worker, "prepare"),
                mock.patch.object(worker, "replace_dead") as replace_dead,
                mock.patch.object(xctest_runner, "_session", return_value={}),
                mock.patch.object(xctest_runner, "probe_device_watchdog") as probe,
                mock.patch.object(xctest_runner, "_artifacts", side_effect=PermissionError("readonly")),
                mock.patch.object(xctest_runner, "_invoke") as invoke,
                mock.patch("sys.stderr") as err,
            ):
                for kind in (failure.CONFIG, failure.STAGING, failure.ARTIFACT):
                    invoke.side_effect = xctest_runner.RunFailure(kind, "runner died")
                    self.assertEqual(worker.attempt(target, "S/a", 1)[0].status, "failed")
                probe.assert_not_called()
                invoke.side_effect = TimeoutError("deadline")
                self.assertEqual(worker.attempt(target, "S/a", 1)[0].status, "failed")
                probe.assert_called_once()
                replace_dead.assert_not_called()
                self.assertIn("ARTIFACT capture failed", str(err.write.call_args_list))
                probe.side_effect = xctest_runner.RunFailure(failure.DEVICE_LOSS, "lost")
                invoke.side_effect = [
                    TimeoutError("Test Case '-[S early]' passed (0.1 seconds)."),
                    (0, "Test Case '-[S a]' passed (0.1 seconds)."),
                ]
                replace_dead.return_value = True
                cases = worker.attempt(target, "S/a", 1)
                self.assertEqual([(c.name, c.attempts) for c in cases], [("early", 1), ("a", 2)])
                replace_dead.assert_called_once()

    def test_mdns_teardown_is_bounded_even_when_kill_does_not_reap(self) -> None:
        proc = mock.Mock()
        proc.poll.return_value = None
        proc.wait.side_effect = subprocess.TimeoutExpired("mdns", 1)
        in_container_boot._stop_mdns(proc)
        proc.terminate.assert_called_once()
        proc.kill.assert_called_once()
        self.assertLess(sum(call.kwargs["timeout"] for call in proc.wait.call_args_list), 1.0)

    def test_start_mdns_bridge_reuses_live_host_socket_without_unlinking(self) -> None:
        import socket as py_socket

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sock_dir = root / "run"
            logs_dir = root / "logs"
            sock_dir.mkdir()
            logs_dir.mkdir()
            sock_path = sock_dir / "mdns.sock"
            srv = py_socket.socket(py_socket.AF_UNIX, py_socket.SOCK_STREAM)
            try:
                srv.bind(str(sock_path))
                srv.listen(2)
                with (
                    mock.patch.object(in_container_boot.Path, "is_file", return_value=True),
                    mock.patch.object(subprocess, "Popen") as popen_mock,
                ):
                    proc = in_container_boot.start_mdns_bridge(sock_dir, logs_dir)
                self.assertIsNone(proc)
                self.assertTrue(sock_path.is_socket())
                popen_mock.assert_not_called()
            finally:
                srv.close()

    def test_start_mdns_bridge_unlinks_stale_dead_socket_when_container_bin_exists(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sock_dir = root / "run"
            logs_dir = root / "logs"
            sock_dir.mkdir()
            logs_dir.mkdir()
            stale = sock_dir / "mdns.sock"
            stale.write_text("stale")
            with (
                mock.patch.object(in_container_boot, "MDNS_BRIDGE_BIN_CONTAINER", "/bin/true"),
                mock.patch.object(subprocess, "Popen", side_effect=RuntimeError("stop-here")),
                self.assertRaisesRegex(RuntimeError, "stop-here"),
            ):
                in_container_boot.start_mdns_bridge(sock_dir, logs_dir)
            self.assertFalse(stale.exists())

    def test_lavapipe_gesture_windows_keep_long_stalls_and_exclude_settling(self) -> None:
        bench = bench_lavapipe_ci
        with (
            mock.patch.object(bench, "health", side_effect=[(1, 1, 10), (1, 1, 16)]),
            mock.patch.object(bench, "unix_post_json"),
            mock.patch.object(time, "sleep"),
            mock.patch.object(time, "monotonic", side_effect=[1, 3]),
            mock.patch.object(
                time, "monotonic_ns", side_effect=[1_000_000_000, 1_220_000_000, 2_000_000_000, 2_220_000_000]
            ),
        ):
            _, _, windows = bench.active_swipes(Path("serve.sock"))
        stats = bench.frame_timing([1, 1.0333, 1.0453, 2, 2.15, 2.18329], windows)
        self.assertEqual(stats["raw_intervals_ms"], [33.3, 12, 954.7, 150, 33.29])
        self.assertEqual(stats["inter_frame_ms_p95"], 954.7)
        self.assertEqual(stats["in_run_inter_frame_ms_p50"], 33.29)
        self.assertEqual(stats["in_run_inter_frame_ms_p95"], 150)
        self.assertEqual(stats["hitches_2vsync_count"], 2)
        idle = bench.frame_timing([1.4, 1.41], windows)
        self.assertIsNone(idle["in_run_inter_frame_ms_p95"])
        self.assertEqual(idle["hitches_2vsync_count"], 0)

    def test_lavapipe_deceleration_stops_at_idle_gap_or_cap(self) -> None:
        bench = bench_lavapipe_ci
        times = [1, 1.04, 1.2, 1.21, 1.345, 1.745, 1.749, 2, 2.02, 2.185, 2.19, 2.35, 2.51, 2.67, 2.75, 2.76]
        stats = bench.frame_timing(times, [(1, 1.2), (2, 2.2)])
        self.assertEqual(stats["request_intervals_ms"], [40, 160, 20, 165, 5])
        self.assertEqual(stats["request_inter_frame_ms_p50"], 40)
        self.assertEqual(stats["request_inter_frame_ms_p95"], 165)
        self.assertEqual(stats["request_hitches_2vsync_count"], 3)
        self.assertEqual(stats["decel_intervals_ms"], [10, 135, 160, 160, 160, 80])
        self.assertEqual(stats["decel_inter_frame_ms_p50"], 135)
        self.assertEqual(stats["decel_inter_frame_ms_p95"], 160)
        self.assertEqual(stats["decel_hitches_2vsync_count"], 5)
        self.assertEqual(stats["in_run_intervals_ms"], [40, 160, 10, 135, 20, 165, 5, 160, 160, 160, 80])
        self.assertEqual(stats["in_run_inter_frame_ms_p50"], 135)
        self.assertEqual(stats["in_run_inter_frame_ms_p95"], 165)
        self.assertEqual(stats["hitches_2vsync_count"], 8)
        self.assertIn(400, stats["raw_intervals_ms"])
        # Even a brief burst after an idle gap inside the cap is excluded.
        self.assertEqual(bench.frame_timing([0.2, 0.21, 0.38, 0.4], [(0, 0.2)])["decel_intervals_ms"], [10])

    def test_stage_b_gpud_log_prefers_device_then_fleet_binding(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            device = state / "devices/D"
            binding = device / "session/fleet-gpud.json"
            binding.parent.mkdir(parents=True)
            dedicated = device / "host-logs/gpud.log"
            shared = state / "fleet/gpud/default-lavapipe.log"
            shared.parent.mkdir(parents=True)
            shared.touch()
            for raw in ("{", "[]", "{}", '{"registry_key":"../outside"}'):
                binding.write_text(raw)
                self.assertEqual(bench_stage_b_fps._gpud_log_path(state, device), dedicated)
            binding.write_text('{"registry_key":"default-lavapipe"}')
            self.assertEqual(bench_stage_b_fps._gpud_log_path(state, device), shared)
            dedicated.parent.mkdir()
            dedicated.touch()
            self.assertEqual(bench_stage_b_fps._gpud_log_path(state, device), dedicated)

    def test_lavapipe_deferred_timings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "boot-phases.json"
            phases = {"deferred_done_ms": 643.5, "deferred_rc": 124}
            path.write_text(json.dumps({"phases_ms": phases}))
            self.assertEqual(bench_lavapipe_ci._boot_timings(path), phases)
            path.write_text(json.dumps({"phases_ms": phases, "deferred_rc": 0}))
            self.assertEqual(bench_lavapipe_ci._boot_timings(path), {**phases, "deferred_rc": 0})
            path.write_text('{"phases_ms":{"deferred_done_ms":-1,"deferred_rc":false}}')
            self.assertEqual(bench_lavapipe_ci._boot_timings(path), {})

    def test_lavapipe_single_device_boot_and_host_baseline(self) -> None:
        bench = bench_lavapipe_ci
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            session = root / "devices/D/session"
            session.mkdir(parents=True)
            phases = session / "boot-phases.json"

            def simctl(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
                if cmd[2] == "boot":
                    session.with_suffix(".json").write_text(
                        json.dumps({"socket_dir": tmp, "session_dir": str(session)})
                    )
                    phases.write_text(json.dumps({"phases_ms": {"first_frame_ms": 310, "home_ready_ms": 501.5}}))
                return subprocess.CompletedProcess(cmd, 0)

            with (
                mock.patch.object(subprocess, "run", side_effect=simctl),
                mock.patch.object(bench, "wait_for_home_settled", return_value=0.2),
                mock.patch.object(bench, "health", side_effect=[(1, 1, 10), (1, 1, 20)]),
                mock.patch.object(bench, "unix_get", return_value=b"png"),
                mock.patch.object(bench, "analyze_png_metrics", return_value=({"width": 1, "height": 1}, [(1, 2, 3)])),
                mock.patch.object(bench, "memory", return_value={}),
                mock.patch.object(os, "cpu_count", return_value=12),
                mock.patch.object(time, "sleep"),
                mock.patch.object(time, "monotonic", side_effect=[1, 1.125, 1.5, 1.7, 2, 3]),
            ):
                result = bench.measure("xsim", root, "D", "lavapipe-1x", root, 1)
            self.assertEqual(result["schema_version"], 2)
            self.assertEqual(result["host_nproc"], 12)
            self.assertEqual(result["boot_cli_ms"], 125)
            self.assertEqual(result["bootstatus_ms"], 375)
            self.assertEqual(result["home_settle_s"], 0.575)
            self.assertEqual(result["first_frame_ms"], 310)
            self.assertEqual(result["home_ready_ms"], 501.5)
            for malformed in ("{", "[]", '{"phases_ms":{"first_frame_ms":true,"home_ready_ms":NaN}}'):
                phases.write_text(malformed)
                self.assertEqual(bench._boot_timings(phases), {})

    def test_lavapipe_repeats_discard_warmup_and_count_only_observed_sequence_gaps(self) -> None:
        bench = bench_lavapipe_ci
        pairs = [(999, 999.0, []), (40, 20.0, [(1, 1.04)]), (20, 10.0, [(2, 2.2)]), (80, 40.0, [(4, 4.1)])]
        with (
            mock.patch.object(bench, "ShmFrameSampler") as sampler,
            mock.patch.object(bench, "active_swipes", side_effect=pairs) as swipe,
        ):
            sampler.side_effect = [
                mock.Mock(last_seq=100, _samples=[(1, 101), (1.04, 104), (1.175, 105)]),
                mock.Mock(last_seq=200, _samples=[(2, 201), (2.01, 202)]),
                mock.Mock(last_seq=0, _samples=[(4, 301), (4.2, 305)]),
            ]
            stats = bench._swipe_metrics(Path("serve.sock"), 3)
            self.assertEqual(swipe.call_count, 4)
            self.assertEqual(sampler.call_count, 3)
            self.assertEqual(stats["repeat_summary"]["active_fps"], {"min": 10, "median": 20, "max": 40})
            self.assertEqual(stats["active_fps"], 20)
            self.assertEqual(stats["active_frames"], 140)
            self.assertEqual(stats["shm_drop_count"], 5)
            self.assertEqual(stats["raw_intervals_ms"], [40, 135, 10, 200])
            self.assertEqual(stats["request_intervals_ms"], [40, 10])
            self.assertEqual(stats["decel_intervals_ms"], [135, 200])
            self.assertEqual(stats["in_run_intervals_ms"], [40, 135, 10, 200])
            self.assertEqual(stats["hitches_2vsync_count"], 3)
            self.assertEqual(stats["in_run_inter_frame_ms_p95"], 200)
            summary = stats["repeat_summary"]
            self.assertFalse(any(key.endswith("_intervals_ms") for key in summary))
            self.assertEqual(summary["request_inter_frame_ms_p95"]["max"], 40)
            self.assertEqual(summary["decel_inter_frame_ms_p95"]["median"], 167.5)
            self.assertEqual(summary["hitches_2vsync_count"]["max"], 2)

    def test_lavapipe_span_intervals_and_optional_memory_counters(self) -> None:
        bench = bench_lavapipe_ci
        empty = bench.frame_timing([1], [])
        self.assertEqual(empty.pop("raw_intervals_ms"), [])
        self.assertEqual(empty.pop("in_run_intervals_ms"), [])
        self.assertEqual(empty.pop("hitches_2vsync_count"), 0)
        for phase in ("request", "decel"):
            self.assertEqual(empty.pop(f"{phase}_intervals_ms"), [])
            self.assertEqual(empty.pop(f"{phase}_hitches_2vsync_count"), 0)
        self.assertTrue(all(v is None for v in empty.values()))
        stats = bench.frame_timing([1, 1.010, 1.030, 1.060], [])
        self.assertEqual(stats["active_span_fps"], 50.0)
        self.assertEqual(stats["inter_frame_ms_p50"], 20.0)
        self.assertEqual(stats["inter_frame_ms_p95"], 30.0)
        files = {
            "memory.current": "1234",
            "memory.stat": "anon 100\nfile 200\nshmem 33\nbad value",
            "smaps_rollup": "Pss: 1536 kB\nPss_Anon: 7 kB",
            "ksm_stat": "ksm_merging_pages 9",
            "pages_shared": "12",
            "pages_sharing": "13",
            "full_scans": "42",
        }

        def read(path: Path) -> str:
            if path.name not in files:
                raise PermissionError
            return files[path.name]

        with mock.patch.object(Path, "read_text", read), mock.patch.object(bench, "_read_proc_rss_mib", return_value=2):
            counters = bench.memory({"gpud_pid": 1, "cgroup_freeze_path": "cg/cgroup.freeze"})
            self.assertEqual(
                counters,
                {
                    "cgroup_memory_bytes": 1234,
                    "cgroup_memory_limit_bytes": None,
                    "cgroup_memory_peak_bytes": None,
                    "cgroup_memory_events": {},
                    "process_rss_mib": {"gpud_pid": 2},
                    "cgroup_anon_bytes": 100,
                    "cgroup_file_bytes": 200,
                    "cgroup_shmem_bytes": 33,
                    "gpud_pss_mib": 1.5,
                    "gpud_shared": False,
                    "ksm_pages_shared": 12,
                    "ksm_pages_sharing": 13,
                    "ksm_full_scans": 42,
                    "gpud_pages_shared": 9,
                },
            )
            files.clear()
            missing = bench.memory({})
            self.assertEqual(missing.pop("process_rss_mib"), {})
            self.assertEqual(missing.pop("cgroup_memory_events"), {})
            self.assertIs(missing.pop("gpud_shared"), False)
            self.assertTrue(all(v is None for v in missing.values()))


class DeviceProfileTests(unittest.TestCase):
    def test_guest_uses_selected_screen_and_model_without_mutating_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = {"coresim": {"device_profile_rel": "default.plist", "device_type_name": "iPhone 17e"}}
            for name, model, width, height, scale in (
                ("iPhone 11", "iPhone12,1", 828, 1792, 2),
                ("iPhone 16 Pro Max", "iPhone17,2", 1320, 2868, 3),
                ("iPad Pro (11-inch) (4th generation)", "iPad14,3", 1668, 2388, 2),
            ):
                folder = (
                    root
                    / "Library/Developer/CoreSimulator/Profiles/DeviceTypes"
                    / f"{name}.simdevicetype/Contents/Resources"
                )
                folder.mkdir(parents=True)
                (folder / "profile.plist").write_bytes(
                    plistlib.dumps(
                        {
                            "modelIdentifier": model,
                            "mainScreenWidth": width,
                            "mainScreenHeight": height,
                            "mainScreenScale": scale,
                        }
                    )
                )
                with mock.patch.dict(os.environ, {"XSIM_DEVICE_TYPE_NAME": name, "XSIM_DISPLAY_SCALE": ""}):
                    env = in_container_boot.build_base_environment(
                        runtime_root=root,
                        coresim_root=root,
                        manifest=manifest,
                        data_darwin="/data",
                        host_home_darwin="/home",
                        udid="sample",
                        dyld_cache_darwin=None,
                    )
                self.assertEqual(env["SIMULATOR_DEVICE_NAME"], name)
                self.assertEqual(env["SIMULATOR_MODEL_IDENTIFIER"], model)
                self.assertEqual(
                    [env[f"SIMULATOR_MAINSCREEN_{k}"] for k in ("WIDTH", "HEIGHT", "SCALE")],
                    [str(width), str(height), str(scale)],
                )
                self.assertEqual(manifest["coresim"]["device_type_name"], "iPhone 17e")
                self.assertEqual(env["SIMULATOR_ARCHS"], "x86_64")

    def test_a_mini_draws_more_than_its_screen_shows(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            write_device_types(Path(tmp))
            for name, scale, panel, canvas in (
                ("iPhone 13 mini", "", ["1080", "2340", "3"], "1125x2436"),
                ("iPhone 13 mini", "1", ["360", "780", "1"], "375x812"),
                ("iPhone 13", "", ["1170", "2532", "3"], None),
            ):
                manifest = {"coresim": {"device_profile_rel": "unused"}}
                with mock.patch.dict(os.environ, {"XSIM_DEVICE_TYPE_NAME": name, "XSIM_DISPLAY_SCALE": scale}):
                    env = in_container_boot.build_base_environment(
                        runtime_root=Path(tmp),
                        coresim_root=Path(tmp),
                        manifest=manifest,
                        data_darwin="/data",
                        host_home_darwin="/home",
                        udid="sample",
                        dyld_cache_darwin=None,
                    )
                self.assertEqual([env[f"SIMULATOR_MAINSCREEN_{k}"] for k in ("WIDTH", "HEIGHT", "SCALE")], panel)
                self.assertEqual(env.get(in_container_boot.CANVAS_KEY), canvas)

    def test_own_description_comes_before_the_one_from_xcode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            prepared, xcode = Path(tmp) / "prepared", Path(tmp) / "xcode"
            write_device_types(prepared / "devices")
            write_device_types(xcode)
            resources = PROFILES / "iPhone 13.simdevicetype/Contents/Resources"
            manifest = {"coresim": {"device_profile_rel": str(resources / "profile.plist")}}

            def environment() -> dict[str, str]:
                with (
                    mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", str(prepared)),
                    mock.patch.dict(os.environ, {"XSIM_DEVICE_TYPE_NAME": "", "XSIM_DISPLAY_SCALE": ""}),
                ):
                    return in_container_boot.build_base_environment(
                        runtime_root=xcode,
                        coresim_root=xcode,
                        manifest=manifest,
                        data_darwin="/data",
                        host_home_darwin="/home",
                        udid="sample",
                        dyld_cache_darwin=None,
                    )

            own = environment()
            self.assertEqual(own["SIMULATOR_PRODUCT_CLASS"], "D17")
            self.assertEqual(
                own["SIMULATOR_CAPABILITIES"],
                f"{in_container_boot.darwin_path(str(prepared))}/devices/{resources}/capabilities.plist",
            )
            self.assertIn("SIMULATOR_EXTENDED_DISPLAY_PROPERTIES", own)
            self.assertNotIn("SIMULATOR_VERSION_INFO", own)

            shutil.rmtree(prepared / "devices")
            coresim = in_container_boot.darwin_path(in_container_boot.CONTAINER_CORESIM_MOUNT)
            self.assertEqual(environment()["SIMULATOR_CAPABILITIES"], f"{coresim}/{resources}/capabilities.plist")


class HomeSamplingTests(unittest.TestCase):
    def test_each_poll_observes_one_consistent_frame(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sample = mock.Mock(return_value=(0.9, 0.8, 100))
            stopped = mock.Mock(side_effect=[False, True])
            in_container_boot_readiness._wait_for_home(
                stopped, {}, lambda: None, 0, root / "marker", root / "frame", "full", None, sample_ratios=sample
            )
            sample.assert_called_once()


class HostPortBridgeTests(unittest.TestCase):
    def test_forwards_loopback_tcp_to_authorized_unix_socket(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            sock_dir = Path(tmp)
            # Pick a free TCP port, then release it for the guest bridge to bind.
            probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
            probe.close()

            unix_path = sock_dir / f"host-port-{port}.sock"
            upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            upstream.bind(str(unix_path))
            upstream.listen(4)

            def serve_twice() -> None:
                for _ in range(2):
                    conn, _ = upstream.accept()
                    data = conn.recv(64)
                    conn.sendall(b"echo:" + data)
                    conn.close()

            t = threading.Thread(target=serve_twice, daemon=True)
            t.start()
            with mock.patch.object(in_container_boot_readiness, "own_ipv4_address", return_value="127.0.0.2"):
                bridge = in_container_boot_readiness.start_host_port_bridges(
                    sock_dir, f"{port},{port}", host_address=True
                )
            self.assertIsNotNone(bridge)
            assert bridge is not None
            try:
                for address in ("127.0.0.1", "127.0.0.2"):
                    with socket.create_connection((address, port), timeout=2.0) as client:
                        client.sendall(b"metro")
                        client.shutdown(socket.SHUT_WR)
                        reply = client.recv(64)
                    self.assertEqual(reply, b"echo:metro", address)
            finally:
                bridge.close()
                upstream.close()
                t.join(timeout=2.0)

    def test_stays_on_loopback_unless_the_container_has_the_host_address(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(in_container_boot_readiness, "own_ipv4_address") as own_address,
            mock.patch.object(in_container_boot_readiness, "_bind_host_port_listeners", return_value=[]) as bind,
            socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as upstream,
        ):
            target = Path(tmp) / "host-port-8081.sock"
            upstream.bind(str(target))
            self.assertIsNone(in_container_boot_readiness.start_host_port_bridges(Path(tmp), "8081"))
            own_address.assert_not_called()
            bind.assert_called_once_with(8081, target, None)


class PowerBridgeTests(unittest.TestCase):
    def test_serves_the_simulator_on_computers_without_logind(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary, path, log = root / "bridge", root / "power.sock", root / "log"
            try:
                prepare_runtime.compile_iokit_power_bridge(binary)
            except (FileNotFoundError, RuntimeError) as exc:
                self.skipTest(str(exc))
            bus = f"unix:path={root}/missing"
            bridge = subprocess.Popen([binary, "--socket", path, "--log", log, "--owner", "test", "--bus", bus])
            self.addCleanup(bridge.kill)
            deadline = time.monotonic() + 10
            while not path.exists() and bridge.poll() is None and time.monotonic() < deadline:
                time.sleep(0.01)
            with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as server:
                server.settimeout(10)
                server.connect(str(path))
                _, _, kind, flags, status, sequence, delay = struct.unpack("=IHHIiQQ", server.recv(32))
                self.assertEqual((kind, flags, status, sequence, delay), (1, 0, 0, 0, 0))
                # The connection stays open: the simulator would treat its end as an error.
                server.settimeout(0.2)
                with self.assertRaises(TimeoutError):
                    server.recv(32)
            bridge.terminate()
            self.assertEqual(bridge.wait(10), 0, log.read_text())


if __name__ == "__main__":
    unittest.main()
