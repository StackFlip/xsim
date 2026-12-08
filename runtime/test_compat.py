"""Offline unit tests for Stage 4.3a static iOS symbol scanner and compatibility catalog."""

from __future__ import annotations

import json
import re
import struct
import sys
import tempfile
import unittest
from pathlib import Path

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import scan_ios_symbols  # noqa: E402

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

        rust_compat = (REPO_ROOT / "crates/xsim-core/src/compat.rs").read_text(encoding="utf-8")
        rust_tier3 = {int(m.group(1)) for m in re.finditer(r"rule_bsd\(\s*(\d+),", rust_compat)}
        rust_tier2 = {int(m.group(1)) for m in re.finditer(r"rule_bsd_tier2\(\s*(\d+),", rust_compat)}
        self.assertEqual(scan_ios_symbols.TIER3_BSD_SYSCALLS, rust_tier3)
        self.assertEqual(scan_ios_symbols.TIER2_BSD_SYSCALLS, rust_tier2)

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
        for rel in ("runtime/scan_ios_symbols.py", "runtime/test_compat.py"):
            content = (REPO_ROOT / rel).read_text(encoding="utf-8")
            for token in BANNED_HOST_TOKENS:
                self.assertNotIn(token, content)


if __name__ == "__main__":
    unittest.main()
