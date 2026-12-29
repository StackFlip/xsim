"""Offline unit tests for Stage 4.3a static iOS symbol scanner and compatibility catalog."""

from __future__ import annotations

import json
import math
import mmap
import os
import plistlib
import re
import struct
import subprocess
import sys
import tempfile
import time
import unittest
import zlib
from pathlib import Path
from unittest import mock

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import (  # noqa: E402
    adhoc_codesign,
    bench_stage_b_fps,
    bench_stage_c_boot,
    corpus_sources,
    in_container_boot,
    run_compat_suite,
    run_multifs_matrix,
    run_stage_a_parity,
    run_third_party_corpus,
    scan_ios_symbols,
    verify_stage_d,
)

BANNED_HOST_TOKENS = (
    "/home/" + "sal",
    "/mnt/" + "DATA",
    "xsim-" + "linux",
)


def _build_thin_x86_64_macho(undef_symbols: list[str], fixup_symbols: list[str] | None = None) -> bytes:
    """Build a minimal valid x86_64 Mach-O binary containing LC_SYMTAB and optional LC_DYLD_CHAINED_FIXUPS."""
    sym_table_bytes = bytearray()
    str_table_bytes = bytearray(b"\x00")
    for sym in undef_symbols:
        strx = len(str_table_bytes)
        str_table_bytes.extend(sym.encode("ascii") + b"\x00")
        # N_UNDF (0x00) | N_EXT (0x01)
        sym_table_bytes.extend(struct.pack("<IBBHQ", strx, 0x01, 0, 0, 0))

    fixup_blob = bytearray()
    if fixup_symbols:
        sym_strings = b"".join(s.encode("ascii") + b"\x00" for s in fixup_symbols)
        header_len = 28
        fixup_blob.extend(struct.pack("<7I", 0, header_len, header_len, header_len, len(fixup_symbols), 1, 0))
        fixup_blob.extend(sym_strings)

    ncmds = 1 + (1 if fixup_blob else 0)
    sizeofcmds = 24 + (16 if fixup_blob else 0)
    payload_start = 32 + sizeofcmds
    # Pad payload_start to 8-byte boundary
    payload_start = (payload_start + 7) & ~7

    symoff = payload_start
    stroff = symoff + len(sym_table_bytes)
    fixup_off = stroff + len(str_table_bytes)

    cmds = bytearray()
    cmds.extend(
        struct.pack("<6I", scan_ios_symbols.LC_SYMTAB, 24, symoff, len(undef_symbols), stroff, len(str_table_bytes))
    )
    if fixup_blob:
        cmds.extend(struct.pack("<4I", scan_ios_symbols.LC_DYLD_CHAINED_FIXUPS, 16, fixup_off, len(fixup_blob)))

    hdr = struct.pack(
        "<8I", scan_ios_symbols.MH_MAGIC_64, scan_ios_symbols.CPU_TYPE_X86_64, 3, 2, ncmds, len(cmds), 0, 0
    )
    buf = bytearray(fixup_off + len(fixup_blob))
    buf[:32] = hdr
    buf[32 : 32 + len(cmds)] = cmds
    buf[symoff : symoff + len(sym_table_bytes)] = sym_table_bytes
    buf[stroff : stroff + len(str_table_bytes)] = str_table_bytes
    if fixup_blob:
        buf[fixup_off : fixup_off + len(fixup_blob)] = fixup_blob
    return bytes(buf)


def _wrap_universal_macho(x86_slice: bytes) -> bytes:
    """Wrap an x86_64 Mach-O slice behind an arm64 header inside a FAT_MAGIC universal binary."""
    arm64_offset = 4096
    x86_offset = 8192
    buf = bytearray(x86_offset + len(x86_slice))
    buf[:8] = struct.pack(">II", scan_ios_symbols.FAT_MAGIC, 2)
    buf[8:28] = struct.pack(">IIIII", 0x0100000C, 0, arm64_offset, 16, 12)
    buf[28:48] = struct.pack(">IIIII", scan_ios_symbols.CPU_TYPE_X86_64, 3, x86_offset, len(x86_slice), 12)
    buf[x86_offset : x86_offset + len(x86_slice)] = x86_slice
    return bytes(buf)


class CompatScannerTests(unittest.TestCase):
    def test_extracts_symbols_from_thin_and_universal_x86_64_macho(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            thin = root / "thin"
            thin.write_bytes(_build_thin_x86_64_macho(["_open$NOCANCEL", "_fstat$INODE64"], ["_memorystatus_control"]))
            ok_thin, syms_thin = scan_ios_symbols.extract_macho_undef_symbols(thin)
            self.assertTrue(ok_thin)
            self.assertEqual(syms_thin, {"_open$NOCANCEL", "_fstat$INODE64", "_memorystatus_control"})

            fat = root / "fat"
            fat.write_bytes(_wrap_universal_macho(_build_thin_x86_64_macho(["_csops", "_mach_msg_trap"])))
            ok_fat, syms_fat = scan_ios_symbols.extract_macho_undef_symbols(fat)
            self.assertTrue(ok_fat)
            self.assertEqual(syms_fat, {"_csops", "_mach_msg_trap"})

            self.assertEqual(scan_ios_symbols.normalize_bsd_symbol_name("_open$NOCANCEL"), "open")
            self.assertEqual(scan_ios_symbols.normalize_bsd_symbol_name("_fstat$INODE64"), "fstat")
            self.assertIsNone(scan_ios_symbols.normalize_bsd_symbol_name("objc_msgSend"))

    def test_parses_bsd_table_honoring_ifndef_variant_dyld(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            c_path = Path(tmp) / "bsd_syscall_table.c"
            c_path.write_text(
                """
void* __bsd_syscall_table[600] = {
    [3] = sys_read,
#ifndef VARIANT_DYLD
    [23] = xsim_sys_setuid,
#else
    [23] = sys_setuid,
#endif
    [494] = sys_persona,
};
""",
                encoding="utf-8",
            )
            table = scan_ios_symbols.parse_darling_bsd_table(c_path)
            self.assertEqual(table[3], "sys_read")
            self.assertEqual(table[23], "xsim_sys_setuid")
            self.assertEqual(table[494], "sys_persona")

    def test_parses_repo_adapters_and_syncs_tier_sets_with_rust_compat(self) -> None:
        methods = scan_ios_symbols.parse_iosurface_methods(REPO_ROOT / "adapters/display/iosurface_remote_server.c")
        self.assertGreaterEqual(len(methods), 18)
        self.assertIn(9, methods)
        self.assertIn(20, methods)

        rpc_ops, server_ops, cmd_opcodes = scan_ios_symbols.parse_metal_ops(REPO_ROOT)
        self.assertIn("OP_PING", rpc_ops)
        self.assertIn("OP_SUBMIT_COMMAND_BUFFER", rpc_ops)
        self.assertIn(1, server_ops)
        self.assertIn(300, cmd_opcodes)
        self.assertIn(200, cmd_opcodes)
        self.assertIn(0, cmd_opcodes)
        # after an arm that takes several lines, and up to the last one
        self.assertIn(135, cmd_opcodes)
        self.assertIn(215, cmd_opcodes)

        rust_compat = (REPO_ROOT / "crates/xsim-core/src/compat.rs").read_text(encoding="utf-8")
        rust_tier3 = {int(m.group(1)) for m in re.finditer(r"rule_bsd(?:_errno)?\(\s*(\d+),", rust_compat)}
        rust_tier2 = {int(m.group(1)) for m in re.finditer(r"rule_bsd_tier2\(\s*(\d+),", rust_compat)}
        self.assertEqual(scan_ios_symbols.TIER3_BSD_SYSCALLS, rust_tier3)
        self.assertEqual(scan_ios_symbols.TIER2_BSD_SYSCALLS, rust_tier2)
        rust_methods = re.search(r"IMPLEMENTED_IOSURFACE_METHODS: &\[u32\] = &\[([^]]*)\]", rust_compat)
        assert rust_methods is not None
        self.assertEqual(methods, [int(m) for m in re.findall(r"\d+", rust_methods.group(1))])

    def test_scan_ios_runtime_end_to_end_synthetic_tree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rt_dir = root / "prepared"
            bin_dir = rt_dir / "RuntimeRoot/usr/libexec"
            bin_dir.mkdir(parents=True)
            (rt_dir / "prepared-manifest.json").write_text(json.dumps({"runtime_version": "26.5"}), encoding="utf-8")
            (bin_dir / "demo").write_bytes(
                _build_thin_x86_64_macho(
                    ["_read", "_memorystatus_control", "_mach_msg_trap", "_IOSurfaceCreate"],
                    ["_MTLCreateSystemDefaultDevice"],
                )
            )
            xnu_master = root / "syscalls.master"
            xnu_master.write_text(
                "3 AUE_READ ALL { user_ssize_t read(int fd, user_addr_t cbuf, user_size_t nbyte); }\n"
                "440 AUE_NULL ALL { int memorystatus_control(uint32_t command, int32_t pid); }\n",
                encoding="utf-8",
            )
            darling = root / "darling"
            bsd_dir = darling / "src/external/xnu/darling/src/libsystem_kernel/emulation/src/xnu_syscall/bsd"
            mach_dir = darling / "src/external/xnu/darling/src/libsystem_kernel/emulation/src/xnu_syscall/mach"
            bsd_dir.mkdir(parents=True)
            mach_dir.mkdir(parents=True)
            (bsd_dir / "bsd_syscall_table.c").write_text(
                "void* __bsd_syscall_table[600] = {\n[3] = sys_read,\n};", encoding="utf-8"
            )
            (mach_dir / "mach_syscall_table.c").write_text(
                "void* __mach_syscall_table[128] = {\n[31] = mach_msg_trap_impl,\n};", encoding="utf-8"
            )

            report = scan_ios_symbols.scan_ios_runtime(
                runtime_dir=rt_dir,
                darling_root=darling,
                xsim_root=REPO_ROOT,
                xnu_syscalls_master=xnu_master,
            )
            self.assertEqual(report["runtime_version"], "26.5")
            self.assertEqual(report["binaries_scanned"], 1)
            self.assertEqual(report["bsd_syscalls_referenced_in_runtime"], 2)
            self.assertEqual(report["bsd_syscalls_uncovered_tier1"], [])

    def test_no_lab_tokens_in_compat_python_files(self) -> None:
        for rel in (
            "runtime/scan_ios_symbols.py",
            "runtime/test_compat.py",
            "runtime/run_compat_suite.py",
            "runtime/xnu_contract_probe.m",
            "runtime/adhoc_codesign.py",
            "runtime/xsim_appctl.m",
            "runtime/build_corpus.py",
            "runtime/corpus_sources.py",
            "runtime/run_third_party_corpus.py",
            "runtime/corpus_manifest.json",
            "runtime/verify_stage_d.py",
        ):
            content = (REPO_ROOT / rel).read_text(encoding="utf-8")
            for token in BANNED_HOST_TOKENS:
                self.assertNotIn(token, content)

    @unittest.skipUnless(Path("/proc/self/stat").is_file(), "requires Linux procfs")
    def test_freeze_probe_lists_processes_without_ps(self) -> None:
        probe = run_compat_suite._FREEZE_DIAG_PROBE_PY
        self.assertNotIn("subprocess", probe)
        # Never signal a host process during the probe's spin diagnostics.
        setup = (
            "from unittest.mock import patch\n"
            "patch('ctypes.CDLL', side_effect=OSError).start()\n"
            "patch('time.sleep').start()\n"
        )
        result = subprocess.run(
            [sys.executable, "-c", setup + probe],
            env={**os.environ, "PATH": ""},
            capture_output=True,
            text=True,
            check=True,
            timeout=25,
        )
        table, _, _ = result.stdout.partition("\n=== DARLINGSERVER MAPS")
        self.assertTrue(table.startswith("=== PS ===\nPID PPID STAT WCHAN CMD\n"))
        row = re.compile(rf"^{os.getpid()} {os.getppid()} \S+ \S+\s+\S")
        self.assertTrue(any(row.match(line) for line in table.splitlines()))

    def test_parses_contract_probe_output_with_mixed_syscall_logs(self) -> None:
        sample = (
            "Unimplemented syscall (440)\n"
            f"{run_compat_suite.CONTRACT_BEGIN}\n"
            '{"runtime_version":"26.5","backend":"nvidia","total_tests":1,"passed_tests":1,'
            '"failed_tests":0,"tier1_passed":1,"tier1_total":1,"tier3_truthful_passed":0,'
            '"tier3_truthful_total":0,"cases":[{"name":"bsd.getpid_ppid",'
            '"tier":"Tier1ReleaseBlocking","passed":true,"expected":"ok","actual":"pid=1"}]}\n'
            f"{run_compat_suite.CONTRACT_END}\n"
            "Unimplemented syscall (446)\n"
        )
        parsed = run_compat_suite.parse_contract_probe_output(sample)
        self.assertEqual(parsed["backend"], "nvidia")
        self.assertEqual(parsed["passed_tests"], 1)
        with self.assertRaises(ValueError):
            run_compat_suite.parse_contract_probe_output("no markers")

    def test_png_mixed_filters_and_invalid_rows(self) -> None:
        unpack = run_compat_suite._unfilter_scanlines
        for bpp in (3, 4):
            row = bytes(range(1, bpp * 2 + 1))
            zeros = bytes(len(row))
            raw = b"\x04" + zeros + b"\x00" + row + b"\x04" + zeros + b"\x02" + zeros
            self.assertEqual(unpack(raw, 2, 4, bpp), zeros + row * 3)
            # A non-zero residual must still go through the predictor.
            self.assertEqual(unpack(b"\x00" + row + b"\x02" + row, 2, 2, bpp), row + bytes(2 * v for v in row))
            with self.assertRaisesRegex(ValueError, "truncated"):
                unpack(raw[:-1], 2, 4, bpp)
            with self.assertRaisesRegex(ValueError, "unsupported"):
                unpack(b"\x05" + zeros, 2, 1, bpp)

    def test_stdlib_png_metrics_and_grid_mad(self) -> None:
        def make_png(path: Path, rgb: tuple[int, int, int]) -> None:
            w, h = 24, 24
            r, g, b = rgb
            row = bytes([0]) + bytes([r, g, b]) * w
            raw = row * h

            def chunk(ctype: bytes, payload: bytes) -> bytes:
                return (
                    struct.pack(">I", len(payload)) + ctype + payload + struct.pack(">I", zlib.crc32(ctype + payload))
                )

            ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
            idat = zlib.compress(raw)
            path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b""))

        with tempfile.TemporaryDirectory() as tmp:
            p1 = Path(tmp) / "dark.png"
            p2 = Path(tmp) / "bright.png"
            make_png(p1, (0, 0, 0))
            make_png(p2, (200, 100, 50))
            m1, g1 = run_compat_suite.analyze_png_metrics(p1, sample_step=4)
            m2, g2 = run_compat_suite.analyze_png_metrics(p2, sample_step=4)
            self.assertEqual(g2, [(200, 100, 50)] * 36)
            self.assertEqual(m1["nonblack_frac"], 0.0)
            self.assertEqual(m2["nonblack_frac"], 1.0)
            self.assertGreater(run_compat_suite.compute_grid_mad(g1, g2), 100.0)

    def test_png_dimensions_read_only_the_header(self) -> None:
        path = mock.MagicMock(spec=Path)
        stream = path.open.return_value.__enter__.return_value
        stream.read.return_value = b"\x89PNG\r\n\x1a\n" + struct.pack(">I4sII", 13, b"IHDR", 1170, 2532)
        self.assertEqual(run_stage_a_parity._read_png_dimensions(path), (1170, 2532))
        stream.read.assert_called_once_with(24)
        stream.read.return_value = b"short"
        self.assertEqual(run_stage_a_parity._read_png_dimensions(path), (0, 0))

    def test_read_shm_frame_metrics_distinguishes_grey_and_colorful_icon_band(self) -> None:
        from runtime import frame_receiver

        w, h = 64, 100
        stride = w * 4 + 12
        size = stride * h
        slot_cap = (size + 4095) & ~4095

        def write_shm(path: Path, seq: int, color_band: bool) -> None:
            buf = bytearray(frame_receiver.XSIM_FRAME_SHM_HEADER_SIZE + slot_cap)
            struct.pack_into(
                frame_receiver.XSIM_FRAME_SHM_HEADER_FMT,
                buf,
                0,
                frame_receiver.XSIM_FRAME_SHM_MAGIC,
                frame_receiver.XSIM_FRAME_SHM_VERSION,
                frame_receiver.XSIM_FRAME_SHM_HEADER_SIZE,
                1,
                slot_cap,
                seq,
                0,
                w,
                h,
                stride,
                frame_receiver.XSIM_FRAME_BGRA,
                size,
                0,
            )
            base = frame_receiver.XSIM_FRAME_SHM_HEADER_SIZE
            for y in range(h):
                row = base + y * stride
                in_band = int(h * 0.30) <= y <= int(h * 0.52)
                for x in range(w):
                    off = row + x * 4
                    if color_band and in_band:
                        buf[off : off + 4] = bytes((20, 40, 220, 255))
                    else:
                        buf[off : off + 4] = bytes((90, 90, 90, 255))
            path.write_bytes(bytes(buf))

        with tempfile.TemporaryDirectory() as tmp:
            shm_path = Path(tmp) / "frames.shm"
            write_shm(shm_path, seq=1, color_band=False)
            grey = run_compat_suite.read_shm_frame_metrics(shm_path, sample_step=4)
            assert grey is not None
            self.assertEqual(grey[0]["icon_band_color_frac"], 0.0)
            self.assertEqual(grey[0]["seq"], 1)

            write_shm(shm_path, seq=2, color_band=True)
            with mock.patch.object(os, "pread", wraps=os.pread) as reads:
                colorful = run_compat_suite.read_shm_frame_metrics(shm_path, sample_step=4)
            self.assertEqual(sum(call.args[1] for call in reads.call_args_list), 25 * w * 4 + 8)
            assert colorful is not None
            self.assertGreater(float(colorful[0]["icon_band_color_frac"]), 0.5)
            self.assertGreater(run_compat_suite.compute_grid_mad(grey[1], colorful[1]), 5.0)
            pread = os.pread

            def advance(fd: int, count: int, offset: int) -> bytes:
                return struct.pack("<Q", 3) if offset == 24 else pread(fd, count, offset)

            with mock.patch.object(os, "pread", side_effect=advance):
                self.assertIsNone(run_compat_suite.read_shm_frame_metrics(shm_path))
            with shm_path.open("r+b") as stream:
                stream.truncate(frame_receiver.XSIM_FRAME_SHM_HEADER_SIZE + size - 1)
            self.assertIsNone(run_compat_suite.read_shm_frame_metrics(shm_path))

    def test_ensure_device_data_and_deferred_daemon_set(self) -> None:
        expected_core = {
            "com.apple.systemstatusd",
            "com.apple.iconservices.iconservicesagent",
            "com.apple.PosterBoard",
            "com.apple.pluginkit.pkd",
            "com.apple.FileCoordination",
            "com.apple.configd_sim",
            "com.apple.trustd",
            "com.apple.securityd",
            "com.apple.distnoted.xpc.daemon",
        }
        expected_deferred = {
            "com.apple.assetsd",
            "com.apple.tccd",
            "com.apple.pasteboard.pasted",
            "com.apple.contactsd",
            "com.apple.ABDatabaseDoctor",
            "com.apple.accountsd",
            "com.apple.searchd",
        }
        expected_full_only = (
            "com.apple.geod",
            "com.apple.chronod",
            "com.apple.locationd",
            "com.apple.navd",
            "com.apple.nanoregistryd",
            "com.apple.swcd",
            "com.apple.dmd",
            "com.apple.AppSSODaemon",
            "com.apple.Safari.SafeBrowsing.Service",
            "com.apple.fontservicesd",
            "com.apple.TextInput.kbd",
            "com.apple.webprivacyd",
            "com.apple.Safari.History",
            "com.apple.managedconfiguration.profiled",
            "com.apple.sleepd",
            "com.apple.photos.ImageConversionService",
            "com.apple.photos.VideoConversionService",
        )
        self.assertEqual(set(in_container_boot.CORE_SYMLINK_JOBS), expected_core)
        self.assertEqual(len(in_container_boot.DEFERRED_SYMLINK_JOBS), 7)
        self.assertEqual(set(in_container_boot.DEFERRED_SYMLINK_JOBS), expected_deferred)
        self.assertEqual(in_container_boot.FULL_ONLY_SYMLINK_JOBS, expected_full_only)
        self.assertEqual(
            in_container_boot.FULL_ONDEMAND_EAGER_JOBS,
            ("com.apple.fontservicesd",),
        )
        self.assertEqual(
            in_container_boot.DEFERRED_ONDEMAND_JOBS,
            ("com.apple.geod", "com.apple.locationd", "com.apple.navd", "com.apple.sleepd"),
        )
        self.assertEqual(
            in_container_boot.FULL_OPTIONAL_ONDEMAND_JOBS,
            (
                "com.apple.CoreAuthentication.daemon",
                "com.apple.logd",
                "com.apple.logd_helper",
                "com.apple.liveactivitiesd",
                "com.apple.splashboard",
            ),
        )
        self.assertEqual(
            in_container_boot.DEFERRED_OPTIONAL_ONDEMAND_JOBS,
            (
                "com.apple.usernotificationsd",
                "com.apple.AuthenticationServicesCore.AuthenticationServicesAgent",
                "com.apple.DragUI.druid",
                "com.apple.FamilyControlsAgent",
                "com.apple.FileProvider",
                "com.apple.ManagedSettingsAgent",
                "com.apple.UsageTrackingAgent",
                "com.apple.accessibility.axassetsd",
                "com.apple.akd",
                "com.apple.calaccessd",
                "com.apple.corespotlightservice",
                "com.apple.devicecheckd",
                "com.apple.financed",
                "com.apple.gamed",
                "com.apple.healthd",
                "com.apple.linkd",
                "com.apple.mediaanalysisd",
                "com.apple.medialibraryd",
                "com.apple.mediaremoted",
                "com.apple.midiserver.sim",
                "com.apple.mobiletimerd",
                "com.apple.nsurlsessiond",
                "com.apple.passd",
                "com.apple.quicklook.ThumbnailsAgent",
                "com.apple.remindd",
                "com.apple.sharingd",
                "com.apple.siriactionsd",
                "com.apple.storekitd",
                "com.apple.syncdefaultsd",
                "com.apple.telephonyutilities.callservicesd",
                "com.apple.translationd",
            ),
        )
        self.assertIn("com.apple.diagnosticd", in_container_boot.REWRITTEN_BASE_JOBS)
        self.assertCountEqual(
            in_container_boot.FULL_ONDEMAND_EAGER_JOBS
            + in_container_boot.FULL_DEFERRED_SYMLINK_JOBS
            + in_container_boot.DEFERRED_ONDEMAND_JOBS
            + (in_container_boot.FIRST_FRAME_JOB,),
            expected_full_only,
        )
        self.assertIn("var/db/lsd", in_container_boot.DEVICE_DATA_DIRS)

        with tempfile.TemporaryDirectory() as tmp:
            data_dir = Path(tmp) / "data"
            in_container_boot.ensure_device_data(data_dir)
            in_container_boot.ensure_device_data(data_dir)
            self.assertTrue((data_dir / "var/db/lsd").is_dir())

            for writable_rel in (
                "private/var/protected/trustd",
                "private/var/protected/trustd/private",
                "Library/Keychains",
                "Library/Keychains/Analytics",
                "Library/Caches/locationd",
                "private/var/root/Library/Caches/locationd",
                "private/var/db/locationd",
                "Library/Caches/GeoServices",
                "Library/Caches/GeoServices/Navd",
            ):
                self.assertEqual((data_dir / writable_rel).stat().st_mode & 0o777, 0o777, writable_rel)

            prefs = data_dir / "Library/Preferences"
            support = plistlib.loads((prefs / "com.apple.assistant.support.plist").read_bytes())
            backedup = plistlib.loads((prefs / "com.apple.assistant.backedup.plist").read_bytes())
            self.assertFalse((prefs / "com.apple.migration.plist").exists())
            self.assertFalse(support["Assistant Enabled"])
            self.assertEqual(support["Offline Dictation Status"], {})
            self.assertEqual(backedup, {"Session Language": "en-US"})

    def test_compute_grid_lower_mad_ignores_top_widget_redraw(self) -> None:
        home_grid = [(255, 255, 255)] * 30 + [(40, 120, 200)] * 70
        home_metrics: dict[str, float | int] = {"icon_band_color_frac": 0.12, "mean_luma": 55.0, "nonblack_frac": 0.50}
        widget_drop_grid = [(0, 0, 0)] * 30 + [(40, 120, 200)] * 70
        app_grid = [(250, 250, 250)] * 100
        app_metrics: dict[str, float | int] = {"icon_band_color_frac": 0.0, "mean_luma": 250.0, "nonblack_frac": 1.0}

        self.assertGreater(run_compat_suite.compute_grid_mad(home_grid, widget_drop_grid), 20.0)
        self.assertLess(run_compat_suite.compute_grid_lower_mad(home_grid, widget_drop_grid), 5.0)
        self.assertTrue(run_compat_suite._is_home_frame(home_grid, home_metrics, widget_drop_grid))
        self.assertFalse(run_compat_suite._is_app_open_frame(home_grid, home_metrics, home_grid)[0])
        self.assertFalse(run_compat_suite._is_app_open_frame(home_grid, home_metrics, widget_drop_grid)[0])

        self.assertGreater(run_compat_suite.compute_grid_mad(home_grid, app_grid), 20.0)
        self.assertGreater(run_compat_suite.compute_grid_lower_mad(home_grid, app_grid), 20.0)
        self.assertFalse(run_compat_suite._is_home_frame(home_grid, app_metrics, app_grid))
        self.assertTrue(run_compat_suite._is_app_open_frame(home_grid, app_metrics, app_grid)[0])

    def test_adhoc_codesign_signs_and_resigns_with_entitlements(self) -> None:
        raw_macho = _build_thin_x86_64_macho(["_NSLog"])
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
        header = struct.pack("<IIIIIIII", adhoc_codesign.MH_MAGIC_64, 0x01000007, 3, 2, 2, len(cmds), 0, 0)
        padded = header + cmds + b"\x00" * (4096 - len(header) - len(cmds))
        assert len(raw_macho) > 0
        signed = adhoc_codesign.sign_macho_adhoc_bytes(
            padded,
            identifier="dev.stackflip.unit-test",
            entitlements={"dev.stackflip.test": True},
        )
        magic, _cputype, _sub, _ft, ncmds, sizeofcmds, _fl, _res = struct.unpack_from("<IIIIIIII", signed, 0)
        self.assertEqual(magic, adhoc_codesign.MH_MAGIC_64)
        self.assertEqual(ncmds, 3)
        cmd_id, cmd_sz, data_off, data_size = struct.unpack_from(
            "<IIII", signed, 32 + sizeofcmds - adhoc_codesign._LINKEDIT_DATA_SIZE
        )
        self.assertEqual(cmd_id, adhoc_codesign.LC_CODE_SIGNATURE)
        self.assertEqual(cmd_sz, 16)
        self.assertEqual(data_off, 4096)
        self.assertGreater(data_size, 112)
        sb_magic, _sb_len, sb_count = struct.unpack_from(">III", signed, data_off)
        self.assertEqual(sb_magic, adhoc_codesign.CSMAGIC_EMBEDDED_SIGNATURE)
        self.assertEqual(sb_count, 3)
        resigned = adhoc_codesign.sign_macho_adhoc_bytes(
            signed,
            identifier="dev.stackflip.unit-test",
            entitlements={"dev.stackflip.test": True},
        )
        self.assertEqual(signed, resigned)

        # __LINKEDIT has to cover whole pages, which are 16 KiB for arm64 images.
        for cpu, page in ((0x01000007, 0x1000), (0x0100000C, 0x4000)):
            image = bytearray(padded)
            struct.pack_into("<I", image, 4, cpu)
            image = bytearray(adhoc_codesign.sign_macho_adhoc_bytes(bytes(image), identifier="dev.stackflip.unit-test"))
            self.assertEqual(struct.unpack_from("<I", image, 4)[0], cpu)
            self.assertEqual(struct.unpack_from("<Q", image, 32 + 72 + 32)[0] % page, 0)
        for cpu in (7, 0x0200000C):
            image = bytearray(padded)
            struct.pack_into("<I", image, 4, cpu)
            with self.assertRaisesRegex(ValueError, "cputype"):
                adhoc_codesign.sign_macho_adhoc_bytes(bytes(image), identifier="dev.stackflip.unit-test")

    def test_corpus_manifest_integrity_and_specs_parity(self) -> None:
        manifest = json.loads((REPO_ROOT / "runtime/corpus_manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["runtime_version"], "26.5")
        apps = manifest["apps"]
        self.assertGreaterEqual(len(apps), 42)
        oss = [a for a in apps if a["category"] == "github-oss"]
        fw = [a for a in apps if a["category"] == "framework-probe"]
        shipping = [a for a in apps if a["category"] == "shipping-ios-app"]
        self.assertEqual(len(oss), 20)
        self.assertEqual(len(fw), 16)
        self.assertGreaterEqual(len(shipping), 6)
        self.assertEqual(len(oss) + len(fw) + len(shipping), len(apps))
        for entry in [*oss, *shipping]:
            self.assertRegex(entry["commit"], r"^[0-9a-f]{40}$")
            self.assertTrue(entry["url"].startswith("https://github.com/"))
            self.assertTrue(bool(entry.get("license")))
            self.assertTrue(isinstance(entry.get("frameworks"), list) and len(entry["frameworks"]) >= 3)
            for dep in entry.get("dependencies", []):
                self.assertRegex(dep["commit"], r"^[0-9a-f]{40}$")
        slugs = [a["slug"] for a in apps]
        bundle_ids = [a["bundle_id"] for a in apps]
        self.assertEqual(len(set(slugs)), len(apps))
        self.assertEqual(len(set(bundle_ids)), len(apps))
        self.assertEqual(set(slugs), set(corpus_sources.CORPUS_SPECS.keys()))

    def test_merge_corpus_reports_builds_valid_schema(self) -> None:
        bundled = [
            {
                "backend": "nvidia",
                "apps": [{"name": "Calendar", "bundle_id": "com.apple.mobilecal", "opened": True}],
            },
            {
                "backend": "lavapipe",
                "apps": [{"name": "Calendar", "bundle_id": "com.apple.mobilecal", "opened": True}],
            },
        ]
        third = [
            {
                "backend": "nvidia",
                "apps": [
                    {
                        "name": "Collections",
                        "bundle_id": "dev.stackflip.corpus.swift-collections",
                        "category": "github-oss",
                        "tier1_passed": True,
                        "xctest_passed": True,
                        "blocking_refusals": 0,
                    }
                ],
            },
            {
                "backend": "lavapipe",
                "apps": [
                    {
                        "name": "Metal Probe",
                        "bundle_id": "dev.stackflip.corpus.fw-metal",
                        "category": "framework-probe",
                        "tier1_passed": True,
                        "xctest_passed": False,
                        "blocking_refusals": 0,
                    }
                ],
            },
        ]
        merged = run_third_party_corpus.merge_corpus_reports(bundled_reports=bundled, third_party_reports=third)
        self.assertEqual(merged["runtime_version"], "26.5")
        self.assertEqual(merged["backends"], ["nvidia", "lavapipe"])
        self.assertEqual(merged["bundled_apps_passed"], 2)
        self.assertEqual(merged["bundled_apps_total"], 2)
        self.assertEqual(merged["third_party_apps_passed"], 2)
        self.assertEqual(merged["third_party_apps_total"], 2)
        self.assertEqual(merged["xctest_suites_passed"], 1)
        self.assertEqual(merged["xctest_suites_total"], 2)
        self.assertEqual(len(merged["entries"]), 4)
        self.assertEqual(merged["entries"][0]["category"], "bundled")
        for row in merged["entries"]:
            self.assertEqual(
                set(row.keys()),
                {"name", "bundle_id", "category", "backend", "tier1_passed", "xctest_passed", "blocking_refusals"},
            )

    def test_multifs_mountinfo_xfs_protofile_and_udisksctl_parsers(self) -> None:
        sample = (
            "28 1 259:6 / / rw,relatime - ext4 /dev/nvme0n1p6 rw\n"
            "47 28 0:34 / /mnt/cache rw,relatime - btrfs /dev/sdb1 rw,compress=zstd:3\n"
            "91 28 7:5 / /media/user/xsimxfs rw,nosuid - xfs /dev/loop5 rw,attr2\n"
        )
        self.assertEqual(run_multifs_matrix.parse_mountinfo_fs_type(sample, Path("/tmp/xsim/state")), "ext4")
        self.assertEqual(run_multifs_matrix.parse_mountinfo_fs_type(sample, Path("/mnt/cache/state")), "btrfs")
        self.assertEqual(
            run_multifs_matrix.parse_mountinfo_fs_type(sample, Path("/media/user/xsimxfs/state")),
            "xfs",
        )
        proto = run_multifs_matrix.build_xfs_protofile(1000, 1000)
        self.assertEqual(proto.splitlines(), ["/tmp/xsim-xfs-proto", "0 0", "d--755 1000 1000", "$"])
        self.assertEqual(
            run_multifs_matrix.parse_loop_setup_device("Mapped file /tmp/x.img as /dev/loop14."),
            "/dev/loop14",
        )
        self.assertEqual(
            run_multifs_matrix.parse_mount_point("Mounted /dev/loop14 at /media/dev/xsimxfs."),
            Path("/media/dev/xsimxfs"),
        )

    def test_stage_a_parity_helpers_and_17_app_inventory(self) -> None:
        self.assertEqual(len(run_compat_suite.PAGE1_BUNDLED_APPS), 10)
        self.assertEqual(len(run_stage_a_parity.PAGE2_BUNDLED_APPS), 7)
        all_bids = [row[2] for row in run_compat_suite.PAGE1_BUNDLED_APPS] + [
            row[2] for row in run_stage_a_parity.PAGE2_BUNDLED_APPS
        ]
        self.assertEqual(len(set(all_bids)), 17)
        self.assertEqual(run_stage_a_parity.encode_input_packet(5, 0xE3, 1), b"\x05\x00\x00\xe3\x00\x01")
        self.assertFalse(
            run_stage_a_parity.is_full_wallpaper_metrics(
                {"nonblack_frac": 0.35, "colorful_frac": 0.01, "mean_luma": 55}
            )
        )
        self.assertTrue(
            run_stage_a_parity.is_full_wallpaper_metrics(
                {"nonblack_frac": 0.99, "colorful_frac": 0.74, "mean_luma": 120}
            )
        )

    def test_stage_a_modal_ocr_detectors(self) -> None:
        header = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n"
        maps_tsv = header + "\n".join(
            [
                "5\t1\t1\t1\t2\t1\t197\t813\t127\t39\t96\tAllow",
                "5\t1\t1\t1\t2\t2\t341\t815\t173\t45\t76\t“Maps”",
                "5\t1\t1\t1\t3\t2\t317\t878\t211\t40\t95\tlocation?",
                "5\t1\t1\t1\t9\t1\t455\t1360\t124\t39\t96\tAllow",
                "5\t1\t1\t1\t9\t2\t595\t1361\t120\t38\t96\tOnce",
                "5\t1\t1\t1\t10\t1\t324\t1528\t124\t39\t96\tAllow",
                "5\t1\t1\t1\t10\t2\t463\t1527\t128\t40\t96\tWhile",
                "5\t1\t1\t1\t10\t3\t609\t1527\t128\t49\t96\tUsing",
                "5\t1\t1\t1\t11\t1\t430\t1696\t140\t39\t96\tDon’t",
                "5\t1\t1\t1\t11\t2\t593\t1696\t125\t39\t96\tAllow",
                "5\t1\t1\t1\t14\t1\t350\t2173\t156\t38\t96\tEnable",
                "5\t1\t1\t1\t14\t2\t523\t2172\t299\t39\t96\tNotifications",
                "5\t1\t1\t1\t15\t1\t486\t2322\t81\t37\t96\tNot",
                "5\t1\t1\t1\t15\t2\t584\t2322\t102\t37\t96\tNow",
            ]
        )
        loc_pt = run_stage_a_parity._detect_location_permission_target(
            Path("unused.png"), tsv_data=(1170, 2532, maps_tsv)
        )
        self.assertIsNotNone(loc_pt)
        assert loc_pt is not None
        self.assertAlmostEqual(loc_pt[0], (324 + 737) / (2 * 1170), places=3)
        self.assertAlmostEqual(loc_pt[1], (1527 + 1576) / (2 * 2532), places=3)

        not_now_pt = run_stage_a_parity._detect_not_now_target(Path("unused.png"), tsv_data=(1170, 2532, maps_tsv))
        self.assertIsNotNone(not_now_pt)
        assert not_now_pt is not None
        self.assertAlmostEqual(not_now_pt[0], (486 + 686) / (2 * 1170), places=3)
        self.assertAlmostEqual(not_now_pt[1], (2322 + 2359) / (2 * 2532), places=3)

        # Reject Don't Allow and Enable Notifications when positive buttons are absent.
        negative_tsv = header + "\n".join(
            [
                "5\t1\t1\t1\t2\t1\t197\t813\t127\t39\t96\tAllow",
                "5\t1\t1\t1\t2\t2\t341\t815\t173\t45\t76\tMaps",
                "5\t1\t1\t1\t3\t2\t317\t878\t211\t40\t95\tlocation?",
                "5\t1\t1\t1\t11\t1\t430\t1696\t140\t39\t96\tDon’t",
                "5\t1\t1\t1\t11\t2\t593\t1696\t125\t39\t96\tAllow",
                "5\t1\t1\t1\t14\t1\t350\t2173\t156\t38\t96\tEnable",
                "5\t1\t1\t1\t14\t2\t523\t2172\t299\t39\t96\tNotifications",
            ]
        )
        self.assertIsNone(
            run_stage_a_parity._detect_location_permission_target(
                Path("unused.png"), tsv_data=(1170, 2532, negative_tsv)
            )
        )
        self.assertIsNone(
            run_stage_a_parity._detect_not_now_target(Path("unused.png"), tsv_data=(1170, 2532, negative_tsv))
        )

        widget_tsv = header + "\n".join(
            [
                "5\t1\t1\t1\t1\t1\t200\t1050\t120\t36\t96\tAllow",
                "5\t1\t1\t1\t1\t2\t340\t1050\t140\t36\t96\twidgets",
                "5\t1\t1\t1\t1\t3\t500\t1050\t140\t36\t96\tlocation",
                "5\t1\t1\t2\t2\t1\t240\t1460\t210\t40\t96\tDon't",
                "5\t1\t1\t2\t2\t2\t460\t1460\t110\t40\t96\tAllow",
                "5\t1\t1\t2\t2\t3\t760\t1460\t130\t40\t96\tAllow",
            ]
        )
        widget_pt = run_stage_a_parity._detect_widget_location_alert_target(
            Path("unused.png"), tsv_data=(1170, 2532, widget_tsv)
        )
        self.assertIsNotNone(widget_pt)
        assert widget_pt is not None
        self.assertAlmostEqual(widget_pt[0], (760 + 890) / (2 * 1170), places=3)
        self.assertAlmostEqual(widget_pt[1], (1460 + 1500) / (2 * 2532), places=3)

        # Reject widget alert when only Don't Allow exists in the right-side/bottom band.
        widget_neg_tsv = header + "\n".join(
            [
                "5\t1\t1\t1\t1\t1\t200\t1050\t120\t36\t96\tAllow",
                "5\t1\t1\t1\t1\t2\t340\t1050\t140\t36\t96\twidgets",
                "5\t1\t1\t1\t1\t3\t500\t1050\t140\t36\t96\tlocation",
                "5\t1\t1\t2\t2\t1\t700\t1460\t110\t40\t96\tDon't",
                "5\t1\t1\t2\t2\t2\t820\t1460\t110\t40\t96\tAllow",
            ]
        )
        self.assertIsNone(
            run_stage_a_parity._detect_widget_location_alert_target(
                Path("unused.png"), tsv_data=(1170, 2532, widget_neg_tsv)
            )
        )

    def test_stage_b_fps_stats_and_trace_parser(self) -> None:
        empty_stats = bench_stage_b_fps.compute_active_fps_stats([])
        self.assertEqual(empty_stats["frame_count"], 0)
        self.assertEqual(empty_stats["active_fps"], 0.0)

        # Includes a 2.5s idle gap between two 50 ms / 20 ms bursts that must be ignored.
        timestamps = [1.000, 1.050, 1.100, 1.120, 3.620, 3.670, 3.720]
        stats = bench_stage_b_fps.compute_active_fps_stats(timestamps)
        self.assertEqual(stats["frame_count"], 7)
        self.assertEqual(stats["interval_count"], 5)
        self.assertEqual(stats["median_dt_ms"], 50.0)
        self.assertEqual(stats["active_fps"], 20.0)

        with tempfile.TemporaryDirectory() as tmp:
            logs_dir = Path(tmp)
            (logs_dir / "sfb-listener.log").write_text(
                "FRAME_TRACE sfb_listener ts_wall_us=100 sfb_seq=1 transport_seq=1 surface_id=7 "
                "width=1170 height=2532 lookup_us=120 export_us=4500 export_copy_us=2100 "
                "export_send_us=2000 export_sha256_us=0 reply_destroy_us=400 cb_us=180 "
                "total_us=5200 payload_bytes=12300672\n",
                encoding="utf-8",
            )
            (logs_dir / "metal-sim-server.log").write_text(
                "FRAME_TRACE metal_sim ts_wall_us=101 seq=2 peer=1 client_pid=10 cb_ref=3 queue=1 "
                "segs=1 synced_bufs=1 skipped_bufs=0 skipped_iosurfaces=2 buf_hash_us=300 buf_in_us=50 "
                "tex_in_us=120 sync_in_us=470 pack_us=200 rpc_us=15000 readback_us=9000 iosurface_copy_us=1400 "
                "buf_out_us=100 status_us=250 total_us=26500 bytes_in=4096 seg_bytes=1024 "
                "bytes_out=10485760 status=4\n",
                encoding="utf-8",
            )
            (logs_dir / "gpud.log").write_text(
                "FRAME_TRACE vulkan_host ts_wall_us=102 process_ref=1 queue=1 cb_ref=3 segs=1 passes=1 "
                "draws=2 blits=0 dispatches=0 written_tex=1 written_buf=0 lock_wait_us=100 sync_in_us=200 "
                "encode_us=500 wait_us=11000 sync_out_us=100 total_us=12000 status=4\n"
                "FRAME_TRACE vulkan_get_bytes ts_wall_us=103 process_ref=1 tex_ref=4 lock_wait_us=50 "
                "get_bytes_us=8500 total_us=8800 bytes=10485760\n"
                "FRAME_TRACE gpud_present ts_wall_us=104 surface_id=7 seq=1 gpu_direct=1 full=true "
                "dmabuf=true shm_queued=false rect_bytes=12300672 lock_wait_us=15 present_us=90 total_us=120\n"
                "FRAME_TRACE gpud_pipeline ts_wall_us=105 op=new_render_pipeline process_ref=1 ref=9 "
                "lock_wait_us=20 compile_us=14000 total_us=14050\n"
                "FRAME_TRACE gpud_pipeline_finish ts_wall_us=106 kind=render finish_us=3200 ok=1\n"
                "FRAME_TRACE gpud_cache_metrics translations=10 translations_loaded=45 translation_ms=120 "
                "render_records_read=30 render_records_stale=1 creations_before_seed=0 finished_pipelines=12 "
                "finished_ms=800 failed_finishes=0 first_use_unfinished_waits=2 first_use_wait_ms=15 "
                "cache_writes_dropped=0 cache_bytes_written=65536\n",
                encoding="utf-8",
            )
            (logs_dir / "dserver-call-stats.txt").write_text(
                json.dumps(
                    {
                        "total": 5000,
                        "other": 12,
                        "calls": [
                            {"number": "0x2", "raw": 2, "name": "mach_msg_overwrite", "count": 2100},
                            {"number": "0x7", "raw": 7, "name": "vchroot", "count": 900},
                        ],
                    }
                ),
                encoding="utf-8",
            )
            (logs_dir / "serve.log").write_text(
                "xsim-serve ingest seq=1 transport=shm_ring 1170x2532 bytes=12300672 ingest_us=1800\n",
                encoding="utf-8",
            )
            parsed = bench_stage_b_fps.parse_frame_trace_logs(logs_dir)
            attr = parsed["attribution_summary"]
            self.assertEqual(attr["sfb_listener_count"], 1)
            self.assertEqual(attr["sfb_listener_total_mean_us"], 5200.0)
            self.assertEqual(attr["metal_sim_count"], 1)
            self.assertEqual(attr["metal_sim_skipped_iosurfaces_count"], 2)
            self.assertEqual(attr["metal_sim_readback_mean_us"], 9000.0)
            self.assertEqual(attr["metal_sim_bytes_out_mb"], 10.0)
            self.assertEqual(attr["gpud_submit_count"], 1)
            self.assertEqual(attr["gpud_submit_wait_mean_us"], 11000.0)
            self.assertEqual(attr["gpud_get_bytes_count"], 1)
            self.assertEqual(attr["gpud_get_bytes_total_mb"], 10.0)
            self.assertEqual(attr["gpud_present_count"], 1)
            self.assertEqual(attr["gpud_present_gpu_direct_count"], 1)
            self.assertEqual(attr["gpud_present_dmabuf_count"], 1)
            self.assertEqual(attr["gpud_present_lock_wait_mean_us"], 15.0)
            self.assertEqual(attr["gpud_pipeline_count"], 1)
            self.assertEqual(attr["gpud_pipeline_compile_mean_us"], 14000.0)
            self.assertEqual(attr["gpud_pipeline_finish_count"], 1)
            self.assertEqual(attr["gpud_pipeline_finish_ok_count"], 1)
            self.assertEqual(attr["gpud_pipeline_finish_mean_us"], 3200.0)
            self.assertEqual(parsed["gpud_cache_metrics"]["translations_loaded"], 45)
            self.assertEqual(parsed["gpud_cache_metrics"]["render_records_read"], 30)
            call_stats = bench_stage_b_fps.parse_dserver_call_stats(logs_dir / "dserver-call-stats.txt")
            assert call_stats is not None
            self.assertEqual(call_stats["total"], 5000)
            self.assertEqual(call_stats["top_calls"][0]["name"], "mach_msg_overwrite")
            self.assertEqual(attr["serve_ingest_count"], 1)
            self.assertEqual(attr["serve_ingest_mean_us"], 1800.0)

    def test_proc_stat_line_and_snapshot_diff(self) -> None:
        line = "42 (Web Content (1)) S 1 42 42 0 -1 4194304 100 0 0 0 15 5 0 0 20 0 1 0 100 0 0"
        parsed = bench_stage_b_fps._parse_proc_stat_line(line, "")
        self.assertEqual(parsed, (42, "Web Content (1)", 15, 5))
        pref_line = "55 (Preferences) S 1 55 55 0 -1 4194304 100 0 0 0 10 2 0 0 20 0 1 0 100 0 0"
        self.assertEqual(
            bench_stage_b_fps._parse_proc_stat_line(pref_line, "mldr"),
            (55, "Preferences [mldr]", 10, 2),
        )
        before = {("container", 42): ("Web Content (1)", 20)}
        after = {("container", 42): ("Web Content (1)", 70), ("host", 99): ("xsim-gpud", 30)}
        diff = bench_stage_b_fps._diff_proc_snapshots(before, after, wall_s=1.0)
        self.assertEqual(diff[0]["pid"], 42)
        self.assertEqual(diff[0]["ticks"], 50)
        self.assertEqual(diff[1]["pid"], 99)

    def test_shm_frame_sampler_observes_in_place_updates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            shm_path = Path(tmp) / "frames.shm"
            hdr = bytearray(64)
            struct.pack_into("<IIIIQ", hdr, 0, bench_stage_b_fps.XSFR_MAGIC, 1, 64, 3, 4096)
            struct.pack_into("<Q", hdr, bench_stage_b_fps.XSFR_SEQ_OFFSET, 10)
            shm_path.write_bytes(bytes(hdr) + b"\x00" * (3 * 4096))

            sampler = bench_stage_b_fps.ShmFrameSampler(shm_path, poll_interval_s=0.002)
            sampler.start()
            try:
                self.assertEqual(sampler.mark(), 0)
                self.assertEqual(sampler.last_seq, 10)
                start_idx = sampler.mark()
                with shm_path.open("r+b") as fh, mmap.mmap(fh.fileno(), 64, access=mmap.ACCESS_WRITE) as mm:
                    for seq in (11, 12, 13, 14):
                        time.sleep(0.015)
                        mm[bench_stage_b_fps.XSFR_SEQ_OFFSET : bench_stage_b_fps.XSFR_SEQ_OFFSET + 8] = struct.pack(
                            "<Q", seq
                        )
                    time.sleep(0.020)
                end_idx = sampler.mark()
            finally:
                sampler.stop()

            timestamps = sampler.slice_timestamps(start_idx, end_idx)
            self.assertEqual(len(timestamps), 4)
            self.assertEqual(sampler.last_seq, 14)
            stats = bench_stage_b_fps.compute_active_fps_stats(timestamps)
            self.assertEqual(stats["interval_count"], 3)
            self.assertGreater(stats["active_fps"], 0.0)

    def test_stage_c_cpu_stat_parser_and_shm_seq_advance(self) -> None:
        text = "usage_usec 123456\nuser_usec 100000\nsystem_usec 23456\n"
        self.assertEqual(bench_stage_c_boot.parse_cgroup_cpu_usage_usec(text), 123456)
        self.assertIsNone(bench_stage_c_boot.parse_cgroup_cpu_usage_usec("user_usec 5\n"))

        with tempfile.TemporaryDirectory() as tmp:
            shm_path = Path(tmp) / "frames.shm"
            hdr = bytearray(64)
            struct.pack_into("<IIIIQ", hdr, 0, bench_stage_b_fps.XSFR_MAGIC, 1, 64, 3, 4096)
            struct.pack_into("<Q", hdr, bench_stage_b_fps.XSFR_SEQ_OFFSET, 7)
            shm_path.write_bytes(bytes(hdr) + b"\x00" * (3 * 4096))
            self.assertEqual(bench_stage_c_boot.read_shm_seq_now(shm_path), 7)
            struct.pack_into("<Q", hdr, bench_stage_b_fps.XSFR_SEQ_OFFSET, 9)
            with shm_path.open("r+b") as fh:
                fh.write(hdr[:64])
            adv = bench_stage_c_boot.wait_for_shm_seq_advance(shm_path, 7, timeout_s=1.0)
            assert adv is not None
            self.assertEqual(adv[0], 9)

    def test_stage_d_input_pcm_and_png_helpers(self) -> None:
        self.assertEqual(
            verify_stage_d.encode_input_event(3, 1, 500, 600),
            struct.pack(">BBHH", 3, 1, 500, 600),
        )

        pcm = bytearray()
        for i in range(8192):
            sample = 0.25 * math.sin(2.0 * math.pi * 440.0 * i / 48000.0)
            pcm.extend(struct.pack("<ff", sample, sample))
        metrics = verify_stage_d.analyze_pcm_440hz(bytes(pcm))
        self.assertGreaterEqual(metrics["estimated_hz"], 430.0)
        self.assertLessEqual(metrics["estimated_hz"], 450.0)
        self.assertGreater(metrics["rms"], 0.1)

        with self.assertRaises(ValueError):
            verify_stage_d.analyze_pcm_440hz(b"\x00" * 16384)

        with tempfile.TemporaryDirectory() as tmp:
            png_path = Path(tmp) / "test.png"
            verify_stage_d.make_test_png(png_path, width=64, height=64)
            raw = png_path.read_bytes()
            self.assertTrue(raw.startswith(b"\x89PNG\r\n\x1a\n"))
            width, height = struct.unpack(">II", raw[16:24])
            self.assertEqual((width, height), (64, 64))

    def test_copy_session_artifact_handles_stat_permission_error_for_podman(self) -> None:
        src = Path("/tmp/nonexistent-rootless-prefix/dserver.log")
        dst = Path("/tmp/copied-dserver.log")
        calls: list[list[str]] = []

        def fake_run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append(list(cmd))
            return subprocess.CompletedProcess(cmd, 0)

        with (
            mock.patch.object(Path, "is_file", side_effect=PermissionError("subuid 0700 parent")),
            mock.patch.object(run_compat_suite.subprocess, "run", side_effect=fake_run),
        ):
            run_compat_suite._copy_session_artifact(src, dst, "podman")

        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:3], ["podman", "unshare", "sh"])
        self.assertEqual(calls[0][-2:], [str(src), str(dst)])


if __name__ == "__main__":
    unittest.main()
