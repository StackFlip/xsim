#!/usr/bin/env python3
"""Cell 2 (ARM64x86_64 FEX) and Cell 3 (ARM64xARM64 Darling) qualification tests."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import tomllib
import unittest
from dataclasses import dataclass
from pathlib import Path

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent

X86_64_DARLING_COMMPAGE_BASE = 0x0000_7FFF_FFE0_0000
ARM64_COMMPAGE64_BASE = 0x0000_000F_FFFF_C000
ARM64_COMMPAGE64_RO_BASE = 0x0000_000F_FFFF_4000
COMMPAGE_USER_PAGE_SHIFT_64_OFFSET = 0x025
COMMPAGE_KERNEL_PAGE_SHIFT_OFFSET = 0x037

FEX_MAX_VA_BITS = 47
FEX_USER_VA_LIMIT = 1 << FEX_MAX_VA_BITS
FEX_DEFAULT_STACK_SIZE = 128 * 1024 * 1024
FEX_DEFAULT_STACK_BASE = FEX_USER_VA_LIMIT - FEX_DEFAULT_STACK_SIZE

PAGE_4K = 4096
PAGE_16K = 16384
PAGE_64K = 65536

# Mach-O magic & load commands used in synthetic Cell 3 page-alignment checks.
MH_MAGIC_64 = 0xFEED_FACF
CPU_TYPE_ARM64 = 0x0100_000C
LC_SEGMENT_64 = 0x19

# ELF64 header constants for inspecting clang-19 assembled .text sections.
ELF_MAGIC = b"\x7fELF"
ELFCLASS64 = 2
EM_AARCH64 = 183


@dataclass(frozen=True)
class FexHostCapabilities:
    host_va_bits: int
    host_page_bytes: int
    has_fp: bool
    has_crc32: bool
    procmap_query_supported: bool
    sigrtmin_delegated: bool


@dataclass(frozen=True)
class FexQualificationReport:
    execution_mode: str
    guest_va_limit: int
    stack_start: int
    stack_end: int
    commpage_overlaps_default_stack: bool
    requires_commpage_pre_reserve: bool
    config_json: dict[str, dict[str, str]]


def qualify_fex_host(
    caps: FexHostCapabilities,
    *,
    guest_rootfs: str,
    pre_reserve_commpage: bool = True,
    half_barrier_tso: bool = True,
) -> FexQualificationReport:
    """Qualify an ARM64 Linux host for Cell 2 (FEX x86_64 guest) execution."""
    if caps.host_va_bits < 48:
        raise ValueError(f"FEX + x86_64 commpage requires >=48-bit host VA, got {caps.host_va_bits}")
    if caps.host_page_bytes == PAGE_4K:
        mode = "direct_usermode"
    elif caps.host_page_bytes in (PAGE_16K, PAGE_64K):
        mode = "micro_vm_4k"
    else:
        raise ValueError(f"unsupported host page size {caps.host_page_bytes}")
    if not caps.has_fp or not caps.has_crc32:
        raise ValueError("ARM64 host missing FP or CRC32 required by FEX")
    if not caps.procmap_query_supported:
        raise ValueError("host lacks PROCMAP_QUERY ioctl support for FEX")
    if not caps.sigrtmin_delegated:
        raise ValueError("FEX SignalDelegator must forward Darling SIGRTMIN thread-suspension signals")

    stack_start = FEX_DEFAULT_STACK_BASE
    stack_end = FEX_USER_VA_LIMIT
    overlaps = stack_start <= X86_64_DARLING_COMMPAGE_BASE < stack_end
    if overlaps and not pre_reserve_commpage:
        raise ValueError("Darling commpage overlaps FEX 128 MiB stack without pre-reservation")

    return FexQualificationReport(
        execution_mode=mode,
        guest_va_limit=FEX_USER_VA_LIMIT,
        stack_start=stack_start,
        stack_end=stack_end,
        commpage_overlaps_default_stack=overlaps,
        requires_commpage_pre_reserve=overlaps,
        config_json={
            "Config": {
                "RootFS": guest_rootfs,
                "SMCChecks": "1",
                "TSOEnabled": "1",
                "HalfBarrierTSOEnabled": "1" if half_barrier_tso else "0",
                "Multiblock": "1",
                "SilentLog": "0",
            }
        },
    )


@dataclass(frozen=True)
class TpidrroDecodedFault:
    tpidr_reg: int
    masked_reg: int
    dest_reg: int
    base_reg: int
    tsd_offset: int
    width_bytes: int
    advance_pc: int


def is_mrs_tpidrro_el0(insn: int) -> int | None:
    """Return Rt (0..30) if `insn` is `mrs xRt, TPIDRRO_EL0`, else None."""
    if (insn & 0xFFFF_FFE0) != 0xD53B_D060:
        return None
    rt = insn & 0x1F
    return rt if rt <= 30 else None


def is_and_mask_low3_bits(insn: int) -> tuple[int, int] | None:
    """Return (Rd, Rn) if `insn` is `and xRd, xRn, #~0x7` (48-bit or 52-bit VA encoding)."""
    if (insn & 0xFFFF_FC00) not in (0x927D_B000, 0x927D_F000):
        return None
    rd = insn & 0x1F
    rn = (insn >> 5) & 0x1F
    if rd == 31 or rn == 31:
        return None
    return rd, rn


def decode_ldr_unsigned_imm(insn: int) -> tuple[int, int, int, int] | None:
    """Decode `ldr wRt/xRt, [xRn, #imm]` -> `(rt, rn, byte_offset, width_bytes)`."""
    top10 = (insn >> 22) & 0x3FF
    if top10 == 0b10_1110_0101:
        scale, width = 4, 4
    elif top10 == 0b11_1110_0101:
        scale, width = 8, 8
    else:
        return None
    rt = insn & 0x1F
    rn = (insn >> 5) & 0x1F
    imm12 = (insn >> 10) & 0xFFF
    if rt == 31 or rn == 31:
        return None
    return rt, rn, imm12 * scale, width


def decode_dyld_sim_tpidrro_fault(
    fault_addr: int,
    insn_at_pc: int,
    prev1: int | None,
    prev2: int | None,
) -> TpidrroDecodedFault | None:
    """Decode a Darwin ARM64 `mrs TPIDRRO_EL0 ; [and #~7] ; ldr wD/xD, [xBase, #imm]` fault."""
    if fault_addr >= PAGE_4K:
        return None
    ldr = decode_ldr_unsigned_imm(insn_at_pc)
    if ldr is None:
        return None
    dest_reg, base_reg, imm, width = ldr
    if imm != fault_addr:
        return None

    # Pattern A: direct 2-instruction sequence (`mrs xBase, TPIDRRO_EL0` ; `ldr ... [xBase, #imm]`).
    if prev1 is not None:
        direct_rt = is_mrs_tpidrro_el0(prev1)
        if direct_rt == base_reg:
            return TpidrroDecodedFault(
                tpidr_reg=direct_rt,
                masked_reg=base_reg,
                dest_reg=dest_reg,
                base_reg=base_reg,
                tsd_offset=imm,
                width_bytes=width,
                advance_pc=4,
            )

    # Pattern B: standard Darwin 3-instruction sequence (`mrs xA` ; `and xB, xA, #~7` ; `ldr ... [xB, #imm]`).
    if prev1 is not None and prev2 is not None:
        masked = is_and_mask_low3_bits(prev1)
        mrs_rt = is_mrs_tpidrro_el0(prev2)
        if masked is not None and mrs_rt is not None and masked[0] == base_reg and masked[1] == mrs_rt:
            return TpidrroDecodedFault(
                tpidr_reg=mrs_rt,
                masked_reg=masked[0],
                dest_reg=dest_reg,
                base_reg=base_reg,
                tsd_offset=imm,
                width_bytes=width,
                advance_pc=4,
            )

    return None


def emulate_tpidrro_sigsegv_step(
    *,
    regs: list[int],
    pc: int,
    code_words: dict[int, int],
    fault_addr: int,
    tsd_words: dict[int, int],
) -> tuple[list[int], int]:
    """Emulate Darling Cell 3 SIGSEGV handler step for unmodified `dyld_sim` TSD loads."""
    if len(regs) != 31:
        raise ValueError("expected 31 general-purpose registers (x0..x30)")
    insn_pc = code_words.get(pc)
    if insn_pc is None:
        raise ValueError(f"missing instruction at faulting pc=0x{pc:x}")
    decoded = decode_dyld_sim_tpidrro_fault(
        fault_addr=fault_addr,
        insn_at_pc=insn_pc,
        prev1=code_words.get(pc - 4),
        prev2=code_words.get(pc - 8),
    )
    if decoded is None:
        raise PermissionError(f"non-TSD SIGSEGV at fault_addr=0x{fault_addr:x} pc=0x{pc:x}")
    if (regs[decoded.base_reg] & ~0x7) != 0:
        raise PermissionError(
            f"unexpected non-zero base register x{decoded.base_reg}=0x{regs[decoded.base_reg]:x}"
        )
    if decoded.tsd_offset not in tsd_words:
        raise KeyError(f"unmapped Darling TSD slot offset 0x{decoded.tsd_offset:x}")

    out = list(regs)
    value = tsd_words[decoded.tsd_offset]
    if decoded.width_bytes == 4:
        value &= 0xFFFF_FFFF
    else:
        value &= 0xFFFF_FFFF_FFFF_FFFF
    out[decoded.dest_reg] = value
    return out, pc + decoded.advance_pc


def build_synthetic_arm64_macho(segments: list[tuple[str, int, int, int, int]]) -> bytes:
    """Build a minimal Mach-O64 ARM64 header + LC_SEGMENT_64 commands for alignment checks."""
    cmd_buf = bytearray()
    for name, vmaddr, vmsize, fileoff, filesize in segments:
        segname = name.encode("ascii")[:16].ljust(16, b"\x00")
        cmd_buf.extend(
            struct.pack(
                "<II16sQQQQiiii",
                LC_SEGMENT_64,
                72,
                segname,
                vmaddr,
                vmsize,
                fileoff,
                filesize,
                5,
                5,
                0,
                0,
            )
        )
    header = struct.pack(
        "<IIIIIIII",
        MH_MAGIC_64,
        CPU_TYPE_ARM64,
        0,  # CPU_SUBTYPE_ARM64_ALL
        2,  # MH_EXECUTE
        len(segments),
        len(cmd_buf),
        0,
        0,
    )
    return header + bytes(cmd_buf)


def qualify_macho_segment_pages(macho_bytes: bytes, host_page_bytes: int) -> tuple[bool, list[str]]:
    """Verify Mach-O64 LC_SEGMENT_64 `vmaddr` and `fileoff` compatibility with `host_page_bytes`."""
    if host_page_bytes not in (PAGE_4K, PAGE_16K, PAGE_64K):
        raise ValueError(f"unsupported host page size {host_page_bytes}")
    magic, cputype, _subtype, _filetype, ncmds, _sizeofcmds, _flags, _reserved = struct.unpack_from(
        "<IIIIIIII", macho_bytes, 0
    )
    if magic != MH_MAGIC_64 or cputype != CPU_TYPE_ARM64:
        raise ValueError("expected 64-bit ARM64 Mach-O header")
    issues: list[str] = []
    offset = 32
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack_from("<II", macho_bytes, offset)
        if cmd == LC_SEGMENT_64:
            raw_name, vmaddr, _vmsize, fileoff, _filesize = struct.unpack_from(
                "<16sQQQQ", macho_bytes, offset + 8
            )
            segname = raw_name.split(b"\x00", 1)[0].decode("ascii", errors="replace")
            if segname != "__PAGEZERO":
                if vmaddr % host_page_bytes != 0:
                    issues.append(f"{segname}: vmaddr 0x{vmaddr:x} not {host_page_bytes}-byte aligned")
                if fileoff % host_page_bytes != 0:
                    issues.append(f"{segname}: fileoff 0x{fileoff:x} not {host_page_bytes}-byte aligned")
        offset += cmdsize
    return len(issues) == 0, issues


def extract_elf_text_words(elf_path: Path) -> list[int]:
    """Parse an ELF64 ET_REL object generated by clang and return .text uint32 instruction words."""
    data = elf_path.read_bytes()
    if len(data) < 64 or data[:4] != ELF_MAGIC or data[4] != ELFCLASS64:
        raise ValueError("expected 64-bit little-endian ELF object")
    e_machine = struct.unpack_from("<H", data, 18)[0]
    if e_machine != EM_AARCH64:
        raise ValueError(f"expected EM_AARCH64 ({EM_AARCH64}), got {e_machine}")
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", data, 58)
    str_hdr_off = e_shoff + e_shstrndx * e_shentsize
    shstr_off, shstr_size = struct.unpack_from("<QQ", data, str_hdr_off + 24)
    shstr = data[shstr_off : shstr_off + shstr_size]

    for idx in range(e_shnum):
        hdr_off = e_shoff + idx * e_shentsize
        sh_name, _sh_type, _flags, _addr, sh_offset, sh_size = struct.unpack_from(
            "<IIQQQQ", data, hdr_off
        )
        end = shstr.find(b"\x00", sh_name)
        name = shstr[sh_name:end].decode("ascii", errors="replace")
        if name == ".text":
            sec = data[sh_offset : sh_offset + sh_size]
            return [word for (word,) in struct.iter_unpack("<I", sec)]
    raise ValueError("no .text section found in ELF object")


def find_aarch64_clang() -> str | None:
    """Locate clang capable of assembling `--target=aarch64-linux-gnu`."""
    for name in ("clang-19", "clang-18", "clang"):
        found = shutil.which(name)
        if found is not None:
            return found
    return None


def assemble_aarch64_words(asm_lines: list[str]) -> list[int] | None:
    """Assemble A64 instructions with clang if available, returning raw 32-bit opcode words."""
    clang = find_aarch64_clang()
    if clang is None:
        return None
    with tempfile.TemporaryDirectory(prefix="xsim-a64-probe-") as tmpdir:
        src = Path(tmpdir) / "probe.s"
        obj = Path(tmpdir) / "probe.o"
        src.write_text(".text\n" + "\n".join(asm_lines) + "\n", encoding="utf-8")
        proc = subprocess.run(
            [clang, "--target=aarch64-linux-gnu", "-c", str(src), "-o", str(obj)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"{clang} assembly failed: {proc.stderr}")
        return extract_elf_text_words(obj)


def verify_fex_upstream_checkout(fex_src_dir: Path) -> dict[str, str | bool]:
    """Validate an upstream FEX-Emu/FEX checkout against Cell 2 assumptions."""
    elf_loader = fex_src_dir / "Source/Tools/FEXInterpreter/ELFCodeLoader.h"
    fex_interp = fex_src_dir / "Source/Tools/FEXInterpreter/FEXInterpreter.cpp"
    config_schema = fex_src_dir / "FEXCore/Source/Interface/Config/Config.json.in"
    for req in (elf_loader, fex_interp, config_schema):
        if not req.is_file():
            raise FileNotFoundError(f"missing upstream FEX file: {req}")

    elf_text = elf_loader.read_text(encoding="utf-8", errors="replace")
    interp_text = fex_interp.read_text(encoding="utf-8", errors="replace")
    config_text = config_schema.read_text(encoding="utf-8", errors="replace")

    has_va47 = "if (VABits > 47)" in elf_text and "VABits = 47;" in elf_text
    has_128m_stack = (
        "FULL_STACK_SIZE = 128 * 1024 * 1024;" in elf_text
        and "StackHint = (1ULL << VABits) - FULL_STACK_SIZE;" in elf_text
    )
    has_tso_opt = "TSOEnabled" in interp_text and "TSOEnabled" in config_text
    has_half_barrier = "HalfBarrierTSOEnabled" in config_text
    has_unalign = "PR_ARM64_UNALIGN_ATOMIC" in interp_text
    return {
        "fex_src_dir": str(fex_src_dir),
        "va47_cap": has_va47,
        "stack_128mib": has_128m_stack,
        "tso_config": has_tso_opt,
        "half_barrier_tso": has_half_barrier,
        "unalign_atomic_prctl": has_unalign,
    }


def verify_darling_cell3_checkout(
    darling_src_dir: Path,
    darling_xnu_dir: Path | None = None,
    qemu_bin: Path | None = None,
) -> dict[str, str | bool]:
    """Validate Darling + darling-xnu Cell 3 (ARM64xARM64) ABI contracts and optional QEMU probe."""
    xnu_dir = darling_xnu_dir if darling_xnu_dir is not None else (darling_src_dir / "src/external/xnu")
    loader_c = darling_src_dir / "src/startup/mldr/loader.c"
    commpage_c = darling_src_dir / "src/startup/mldr/commpage.c"
    tsd_trap_h = xnu_dir / "darling/src/libsystem_kernel/emulation/include/linux_premigration/signal/tsd_trap.h"
    for req in (loader_c, commpage_c, tsd_trap_h):
        if not req.is_file():
            raise FileNotFoundError(f"missing Cell 3 Darling file: {req}")

    loader_text = loader_c.read_text(encoding="utf-8", errors="replace")
    commpage_text = commpage_c.read_text(encoding="utf-8", errors="replace")
    tsd_text = tsd_trap_h.read_text(encoding="utf-8", errors="replace")

    mldr_pages = (
        "mldr_get_host_page_size" in loader_text
        and "mldr_get_macho_page_size" in loader_text
        and "0x4000" in loader_text
    )
    commpage_hardened = "MAP_FIXED_NOREPLACE" in commpage_text and "PROT_READ" in commpage_text
    tsd_masks = (
        "DARLING_TSD_TRAP_BASE" in tsd_text
        and "0x927DB000u" in tsd_text
        and "0x927DF000u" in tsd_text
    )

    qemu_passed: bool | str = "skipped_no_tool"
    clang = find_aarch64_clang()
    lld = shutil.which("lld-19") or shutil.which("ld.lld")
    if clang is not None and lld is not None and qemu_bin is not None and qemu_bin.is_file():
        probe_c = f"""
#include <stdbool.h>
#include <stdint.h>
#include "{tsd_trap_h}"

static void halt_exit(int code) {{
    register long x8 __asm__("x8") = 93;
    register long x0 __asm__("x0") = code;
    __asm__ volatile("svc #0" :: "r"(x8), "r"(x0) : "memory");
    __builtin_unreachable();
}}

void _start(void) {{
    uint32_t dec = 99;
    if (!darling_tsd_trap_decode(darling_tsd_trap_encode(8), &dec) || dec != 8) halt_exit(1);
    if (darling_tsd_trap_decode(0xD53BD068u, &dec)) halt_exit(2);

    uint64_t regs[31] = {{0}};
    uint32_t rt = 99, rn = 99;
    uint64_t off = 99;
    bool is64 = false;

    const uint32_t seq_direct[2] = {{0xD53BD068u, 0xF9402500u}};
    if (!darling_tpidrro_sigsegv_decode(seq_direct, 2, regs, 0x48, &rt, &rn, &off, &is64)) halt_exit(3);
    if (rt != 0 || rn != 8 || off != 0x48 || !is64) halt_exit(4);

    const uint32_t seq_64mask[3] = {{0xD53BD068u, 0x927DF109u, 0xB9401122u}};
    if (!darling_tpidrro_sigsegv_decode(seq_64mask, 3, regs, 0x10, &rt, &rn, &off, &is64)) halt_exit(5);
    if (rt != 2 || rn != 9 || off != 0x10 || is64) halt_exit(6);

    const uint32_t seq_48mask[3] = {{0xD53BD068u, 0x927DB109u, 0xF9401121u}};
    if (!darling_tpidrro_sigsegv_decode(seq_48mask, 3, regs, 0x20, &rt, &rn, &off, &is64)) halt_exit(7);
    if (rt != 1 || rn != 9 || off != 0x20 || !is64) halt_exit(8);

    const uint32_t seq_mov_ldur[3] = {{0xD53BD068u, 0xAA0803EAu, 0xF8418143u}};
    if (!darling_tpidrro_sigsegv_decode(seq_mov_ldur, 3, regs, 0x18, &rt, &rn, &off, &is64)) halt_exit(9);
    if (rt != 3 || rn != 10 || off != 0x18 || !is64) halt_exit(10);

    if (darling_tpidrro_sigsegv_decode(seq_64mask, 3, regs, 0x2000, &rt, &rn, &off, &is64)) halt_exit(11);
    const uint32_t seq_non_tpidr[2] = {{0xD2800008u, 0xF9402500u}};
    if (darling_tpidrro_sigsegv_decode(seq_non_tpidr, 2, regs, 0x48, &rt, &rn, &off, &is64)) halt_exit(12);
    halt_exit(0);
}}
"""
        with tempfile.TemporaryDirectory(prefix="xsim-cell3-probe-") as tmp:
            src = Path(tmp) / "cell3_tsd_probe.c"
            elf = Path(tmp) / "cell3_tsd_probe.elf"
            src.write_text(probe_c, encoding="utf-8")
            subprocess.run(
                [
                    clang,
                    "--target=aarch64-linux-gnu",
                    "-ffreestanding",
                    "-O2",
                    f"-fuse-ld={Path(lld).name}",
                    "-nostdlib",
                    "-static",
                    str(src),
                    "-o",
                    str(elf),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            run_proc = subprocess.run([str(qemu_bin), str(elf)], check=False, capture_output=True, text=True)
            qemu_passed = run_proc.returncode == 0

    return {
        "darling_src_dir": str(darling_src_dir),
        "darling_xnu_dir": str(xnu_dir),
        "mldr_4k_16k_pages": mldr_pages,
        "commpage_hardening": commpage_hardened,
        "tsd_trap_64bit_and_48bit": tsd_masks,
        "qemu_tsd_probe_passed": qemu_passed,
    }


class CrossArchQualificationTests(unittest.TestCase):
    """Offline & tool-assisted tests for Cross-Arch Matrix Cells 2 and 3."""

    def test_cell2_fex_48bit_va_4k_page_and_commpage_overlap(self) -> None:
        caps_4k = FexHostCapabilities(
            host_va_bits=48,
            host_page_bytes=PAGE_4K,
            has_fp=True,
            has_crc32=True,
            procmap_query_supported=True,
            sigrtmin_delegated=True,
        )
        report = qualify_fex_host(caps_4k, guest_rootfs="/opt/xsim/rootfs-x64")
        self.assertEqual(report.execution_mode, "direct_usermode")
        self.assertEqual(report.guest_va_limit, FEX_USER_VA_LIMIT)
        self.assertEqual(report.stack_start, 0x0000_7FFF_F800_0000)
        self.assertEqual(report.stack_end, 0x0000_8000_0000_0000)
        self.assertTrue(report.commpage_overlaps_default_stack)
        self.assertTrue(report.requires_commpage_pre_reserve)
        self.assertEqual(report.config_json["Config"]["TSOEnabled"], "1")
        self.assertEqual(report.config_json["Config"]["HalfBarrierTSOEnabled"], "1")

        # 16K/64K host kernel forces MicroVM 4K guest fallback.
        caps_16k = FexHostCapabilities(
            host_va_bits=48,
            host_page_bytes=PAGE_16K,
            has_fp=True,
            has_crc32=True,
            procmap_query_supported=True,
            sigrtmin_delegated=True,
        )
        self.assertEqual(qualify_fex_host(caps_16k, guest_rootfs="/opt/xsim/rootfs-x64").execution_mode, "micro_vm_4k")

        # Reject missing commpage pre-reserve and <48-bit VA hosts truthfully.
        with self.assertRaises(ValueError):
            qualify_fex_host(caps_4k, guest_rootfs="/opt/xsim/rootfs-x64", pre_reserve_commpage=False)
        caps_39bit = FexHostCapabilities(
            host_va_bits=39,
            host_page_bytes=PAGE_4K,
            has_fp=True,
            has_crc32=True,
            procmap_query_supported=True,
            sigrtmin_delegated=True,
        )
        with self.assertRaises(ValueError):
            qualify_fex_host(caps_39bit, guest_rootfs="/opt/xsim/rootfs-x64")

    def test_cell3_unmodified_dyld_sim_tpidrro_el0_fault_emulation(self) -> None:
        # Clean synthetic A64 machine words verified against clang-19 --target=aarch64-linux-gnu:
        #   0x1000: mrs x8, TPIDRRO_EL0        -> 0xD53BD068
        #   0x1004: and x8, x8, #0xfffffffffff8 -> 0x927DB108
        #   0x1008: ldr w9, [x8, #0x18]        -> 0xB9401909
        #   0x2000: mrs x17, TPIDRRO_EL0       -> 0xD53BD071
        #   0x2004: and x16, x17, #0xfffffffffff8 -> 0x927DB230
        #   0x2008: ldr x0, [x16, #0x48]       -> 0xF9402600
        #   0x3000: mov x8, #0                 -> 0xD2800008 (NOT TPIDRRO_EL0!)
        #   0x3004: ldr w9, [x8, #0x18]        -> 0xB9401909
        probe_asm = [
            "mrs x8, TPIDRRO_EL0",
            "and x8, x8, #0xfffffffffff8",
            "ldr w9, [x8, #0x18]",
            "mrs x17, TPIDRRO_EL0",
            "and x16, x17, #0xfffffffffff8",
            "ldr x0, [x16, #0x48]",
            "mov x8, #0",
            "ldr w9, [x8, #0x18]",
        ]
        words = assemble_aarch64_words(probe_asm)
        if words is None:
            words = [
                0xD53B_D068,
                0x927D_B108,
                0xB940_1909,
                0xD53B_D071,
                0x927D_B230,
                0xF940_2600,
                0xD280_0008,
                0xB940_1909,
            ]
        self.assertEqual(len(words), 8)
        code_map = {0x1000 + idx * 4: word for idx, word in enumerate(words)}

        regs = [0] * 31
        tsd_words = {0x18: 0xABCD_1234, 0x48: 0x1122_3344_5566_7788}

        # 32-bit TSD load (`ldr w9, [x8, #0x18]`)
        regs_out, next_pc = emulate_tpidrro_sigsegv_step(
            regs=regs,
            pc=0x1008,
            code_words=code_map,
            fault_addr=0x18,
            tsd_words=tsd_words,
        )
        self.assertEqual(regs_out[9], 0xABCD_1234)
        self.assertEqual(next_pc, 0x100C)

        # 64-bit TSD load (`ldr x0, [x16, #0x48]`) at word[5] = 0x1014.
        regs_out64, next_pc64 = emulate_tpidrro_sigsegv_step(
            regs=regs,
            pc=0x1014,
            code_words=code_map,
            fault_addr=0x48,
            tsd_words=tsd_words,
        )
        self.assertEqual(regs_out64[0], 0x1122_3344_5566_7788)
        self.assertEqual(next_pc64, 0x1018)

        # Reject genuine NULL dereference (`mov x8, #0 ; ldr w9, [x8, #0x18]`) -> word[7] at 0x101C.
        with self.assertRaises(PermissionError):
            emulate_tpidrro_sigsegv_step(
                regs=regs,
                pc=0x101C,
                code_words=code_map,
                fault_addr=0x18,
                tsd_words=tsd_words,
            )

        # Reject faults >= 4096 bytes.
        with self.assertRaises(PermissionError):
            emulate_tpidrro_sigsegv_step(
                regs=regs,
                pc=0x1008,
                code_words=code_map,
                fault_addr=0x2000,
                tsd_words=tsd_words,
            )

    def test_cell3_4k_16k_page_size_and_commpage_alignment(self) -> None:
        # Check XNU ARM64 commpage addresses are 16K-aligned and distinct from x86_64 commpage.
        self.assertEqual(ARM64_COMMPAGE64_BASE % PAGE_16K, 0)
        self.assertEqual(ARM64_COMMPAGE64_RO_BASE % PAGE_16K, 0)
        self.assertEqual(ARM64_COMMPAGE64_BASE + COMMPAGE_USER_PAGE_SHIFT_64_OFFSET, 0x0000_000F_FFFF_C025)
        self.assertEqual(ARM64_COMMPAGE64_RO_BASE + COMMPAGE_KERNEL_PAGE_SHIFT_OFFSET, 0x0000_000F_FFFF_4037)
        self.assertNotEqual(ARM64_COMMPAGE64_BASE, X86_64_DARLING_COMMPAGE_BASE)

        macho_16k = build_synthetic_arm64_macho([
            ("__PAGEZERO", 0, 0x1_0000_0000, 0, 0),
            ("__TEXT", 0x1_0000_0000, 0x4000, 0, 0x4000),
            ("__DATA", 0x1_0000_4000, 0x4000, 0x4000, 0x4000),
        ])
        self.assertEqual(qualify_macho_segment_pages(macho_16k, PAGE_4K), (True, []))
        self.assertEqual(qualify_macho_segment_pages(macho_16k, PAGE_16K), (True, []))

        macho_4k = build_synthetic_arm64_macho([
            ("__PAGEZERO", 0, 0x1_0000_0000, 0, 0),
            ("__TEXT", 0x1_0000_0000, 0x1000, 0, 0x1000),
            ("__DATA", 0x1_0000_1000, 0x1000, 0x1000, 0x1000),
        ])
        self.assertEqual(qualify_macho_segment_pages(macho_4k, PAGE_4K), (True, []))
        ok_16k, issues_16k = qualify_macho_segment_pages(macho_4k, PAGE_16K)
        self.assertFalse(ok_16k)
        self.assertEqual(len(issues_16k), 2)

    def test_cross_module_rust_contract_and_oci_wiring_consistency(self) -> None:
        arch_rs = (REPO_ROOT / "crates/xsim-core/src/arch.rs").read_text(encoding="utf-8")
        guest_abi_rs = (REPO_ROOT / "crates/xsim-runtime/src/guest_abi.rs").read_text(encoding="utf-8")
        fex_rs = (REPO_ROOT / "crates/xsim-runtime/src/fex.rs").read_text(encoding="utf-8")
        oci_toml = (REPO_ROOT / "pins/oci.toml").read_text(encoding="utf-8")

        self.assertIn("0x0000_7fff_ffe0_0000", fex_rs.lower())
        self.assertIn("0x0000_000f_ffff_c000", arch_rs.lower())
        self.assertIn("0xd53b_d060", guest_abi_rs.lower())
        self.assertIn("0x927d_b000", guest_abi_rs.lower())
        self.assertIn("0x927d_f000", guest_abi_rs.lower())
        oci_meta = tomllib.loads(oci_toml)
        platform = oci_meta.get("platform")
        platforms = oci_meta.get("platforms")
        self.assertTrue(
            platform in ("linux/amd64", "linux/arm64")
            or (isinstance(platforms, list) and "linux/amd64" in platforms),
            f"unexpected pins/oci.toml platform wiring: {oci_meta}",
        )
        build_img_py = (REPO_ROOT / "oci/build_runtime_image.py").read_text(encoding="utf-8")
        if "ARCH_PLATFORMS" in build_img_py:
            self.assertIn('"arm64": "linux/arm64"', build_img_py)

    def test_optional_fex_upstream_checkout_spec(self) -> None:
        raw = os.environ.get("XSIM_FEX_SRC_DIR")
        if not raw:
            return
        report = verify_fex_upstream_checkout(Path(raw))
        self.assertTrue(report["va47_cap"])
        self.assertTrue(report["stack_128mib"])
        self.assertTrue(report["tso_config"])
        self.assertTrue(report["half_barrier_tso"])
        self.assertTrue(report["unalign_atomic_prctl"])

    def test_optional_darling_cell3_checkout_and_qemu_probe(self) -> None:
        raw_darling = os.environ.get("XSIM_DARLING_SRC_DIR")
        if not raw_darling:
            return
        raw_xnu = os.environ.get("XSIM_DARLING_XNU_SRC_DIR")
        raw_qemu = os.environ.get("XSIM_QEMU_AARCH64")
        report = verify_darling_cell3_checkout(
            Path(raw_darling),
            darling_xnu_dir=Path(raw_xnu) if raw_xnu else None,
            qemu_bin=Path(raw_qemu) if raw_qemu else None,
        )
        self.assertTrue(report["mldr_4k_16k_pages"])
        self.assertTrue(report["commpage_hardening"])
        self.assertTrue(report["tsd_trap_64bit_and_48bit"])
        if raw_qemu:
            self.assertIs(report["qemu_tsd_probe_passed"], True)

    def test_stage_f_ios27_downloader_aea1_pbzx_and_guards(self) -> None:
        import base64
        import ctypes
        import hashlib
        import hmac
        import lzma
        import plistlib

        from runtime.download_ios27_dmg import (
            PbzxAa01DmgExtractor,
            check_disk_floors,
            decode_pallas_jwt,
            enforce_ios27_only_guard,
            hkdf_sha256,
            hkdf_sha256_expand,
            hkdf_sha256_extract,
            iter_decrypted_aea1_segments,
            murmur64_aea,
            unpack_aar_to_dmg,
        )

        # Hard iOS-27-only guard prevents accidental multi-OS downloads.
        self.assertEqual(enforce_ios27_only_guard("iOS", False), "ios")
        for blocked in ("ipados", "tvos", "watchos", "visionos"):
            with self.assertRaises(PermissionError):
                enforce_ios27_only_guard(blocked, False)
            with self.assertRaises(PermissionError):
                enforce_ios27_only_guard(blocked, True)

        disk = check_disk_floors(Path("/tmp"), min_free_gib=5.0)
        self.assertEqual(disk.min_free_gib, 20.0)

        jwt_body = base64.urlsafe_b64encode(b'{"Assets":[{"Build":"24B8117"}]}').decode().rstrip("=")
        self.assertEqual(decode_pallas_jwt(f"hdr.{jwt_body}.sig")["Assets"][0]["Build"], "24B8117")
        self.assertEqual(murmur64_aea(b"xsim-arm64-jit"), murmur64_aea(b"xsim-arm64-jit"))

        synthetic_dmg = b"bvxn" + os.urandom(128) + b"koly" + struct.pack(">II", 4, 512) + (b"\x00" * 500)
        dmg_sha384 = hashlib.sha384(synthetic_dmg).digest()
        manifest_bytes = plistlib.dumps({
            "BuildIdentities": [{"Manifest": {"Cryptex1,GenericDmg": {"Digest": dmg_sha384}}}]
        })

        def make_aa01_entry(rel_path: str, payload: bytes) -> bytes:
            pat = rel_path.encode("utf-8")
            body = bytearray()
            body.extend(b"TYP1F")
            body.extend(b"PATP" + struct.pack("<H", len(pat)) + pat)
            body.extend(b"DATC" + struct.pack("<Q", len(payload)))
            hdr = b"AA01" + struct.pack("<H", 6 + len(body)) + body
            return hdr + payload

        inner_stream = make_aa01_entry("AssetData/Restore/BuildManifest.plist", manifest_bytes) + make_aa01_entry(
            "AssetData/Restore/iOSSimulatorRuntime_Cryptex.dmg", synthetic_dmg
        )
        xz_chunk = lzma.compress(inner_stream)
        pbzx_stream = (
            b"pbzx"
            + struct.pack(">Q", 0x40_0000)
            + struct.pack(">QQ", len(inner_stream), len(xz_chunk))
            + xz_chunk
        )
        outer_body = b"TYP1M" + b"LBLP" + struct.pack("<H", 4) + b"main" + b"DATC" + struct.pack("<Q", len(pbzx_stream))
        outer_aa = b"AA01" + struct.pack("<H", 6 + len(outer_body)) + outer_body + pbzx_stream

        with tempfile.TemporaryDirectory(prefix="xsim-pbzx-test-") as tmp:
            tmp_dir = Path(tmp)
            ext = PbzxAa01DmgExtractor(tmp_dir, "out.dmg")
            ext.feed(outer_aa[:17])
            ext.feed(outer_aa[17:])
            ext.finalize()
            self.assertEqual(ext.dmg_path.read_bytes(), synthetic_dmg)

            libcrypto = ctypes.CDLL("libcrypto.so.3")
            libcrypto.EVP_CIPHER_CTX_new.restype = ctypes.c_void_p
            libcrypto.EVP_aes_256_ctr.restype = ctypes.c_void_p
            libcrypto.EVP_EncryptInit_ex.argtypes = [
                ctypes.c_void_p,
                ctypes.c_void_p,
                ctypes.c_void_p,
                ctypes.c_char_p,
                ctypes.c_char_p,
            ]
            libcrypto.EVP_EncryptUpdate.argtypes = [
                ctypes.c_void_p,
                ctypes.c_char_p,
                ctypes.POINTER(ctypes.c_int),
                ctypes.c_char_p,
                ctypes.c_int,
            ]
            libcrypto.EVP_CIPHER_CTX_free.argtypes = [ctypes.c_void_p]

            def aes_enc(data: bytes, k: bytes, iv: bytes) -> bytes:
                ctx = libcrypto.EVP_CIPHER_CTX_new()
                libcrypto.EVP_EncryptInit_ex(ctx, libcrypto.EVP_aes_256_ctr(), None, k, iv)
                buf = ctypes.create_string_buffer(len(data) + 16)
                n = ctypes.c_int(0)
                libcrypto.EVP_EncryptUpdate(ctx, buf, ctypes.byref(n), data, len(data))
                libcrypto.EVP_CIPHER_CTX_free(ctx)
                return buf.raw[: n.value]

            def aea_mac(k: bytes, d: bytes, salt: bytes = b"") -> bytes:
                m = hmac.new(k, digestmod=hashlib.sha256)
                if salt:
                    m.update(salt)
                m.update(d)
                m.update(struct.pack("<Q", len(salt)))
                return m.digest()

            sym_key = hashlib.sha256(b"clean-room-test-key").digest()
            main_salt = b"S" * 32
            prof_scrypt = 1
            main_key = hkdf_sha256(main_salt, sym_key, b"AEA_AMK" + struct.pack("<I", prof_scrypt), 32)
            ck = hkdf_sha256(b"", main_key, b"AEA_CK" + struct.pack("<I", 0), 32)
            chek = hkdf_sha256(b"", ck, b"AEA_CHEK", 80)
            cprk = hkdf_sha256_extract(b"", ck)
            sk = hkdf_sha256_expand(cprk, b"AEA_SK" + struct.pack("<I", 0), 80)
            seg_ct = aes_enc(outer_aa, sk[32:64], sk[64:80])
            seg_mac = aea_mac(sk[:32], seg_ct)
            hdrs_pt = struct.pack("<II32s", len(outer_aa), len(seg_ct), hashlib.sha256(outer_aa).digest())
            hdrs_ct = aes_enc(hdrs_pt, chek[32:64], chek[64:80])
            macs_blob = (b"\x00" * 32) + seg_mac
            cl_mac = aea_mac(chek[:32], hdrs_ct, macs_blob)

            rhek = hkdf_sha256(b"", main_key, b"AEA_RHEK", 80)
            enc_size = 12 + 32 + 112 + len(hdrs_ct) + len(macs_blob) + len(seg_ct)
            root_pt = struct.pack("<QQIIBB22s", len(outer_aa), enc_size, 1048576, 1, ord("-"), 2, b"\x00" * 22)
            enc_root = aes_enc(root_pt, rhek[32:64], rhek[64:80])
            rh_mac = hmac.new(
                rhek[:32], cl_mac + enc_root + struct.pack("<Q", 32), hashlib.sha256
            ).digest()

            aar_path = tmp_dir / "test.aar"
            aar_path.write_bytes(
                b"AEA1"
                + struct.pack("<II", prof_scrypt, 0)
                + main_salt
                + rh_mac
                + enc_root
                + cl_mac
                + hdrs_ct
                + macs_blob
                + seg_ct
            )
            extracted_dmg, _ = unpack_aar_to_dmg(
                aar_path=aar_path,
                decryption_key_b64=base64.b64encode(sym_key).decode(),
                out_dir=tmp_dir / "out",
                dmg_filename="ios_27.2_arm64_24B8117.dmg",
            )
            self.assertEqual(extracted_dmg.read_bytes(), synthetic_dmg)

            tampered = bytearray(aar_path.read_bytes())
            tampered[-1] ^= 0xFF
            aar_path.write_bytes(bytes(tampered))
            with self.assertRaises(ValueError):
                list(iter_decrypted_aea1_segments(aar_path, sym_key))

    def test_cache_metadata_reads_only_the_header(self) -> None:
        from unittest.mock import MagicMock

        from runtime.scan_ios27_arm64 import scan_dyld_shared_cache_header

        path = MagicMock(spec=Path)
        path.name = "dyld_shared_cache_arm64"
        path.stat.return_value.st_size = 1 << 32
        stream = path.open.return_value.__enter__.return_value
        stream.read.return_value = b"dyld_v1   arm64".ljust(512, b"\0")
        report = scan_dyld_shared_cache_header(path)
        assert report is not None
        self.assertEqual(report["size_bytes"], 1 << 32)
        self.assertEqual(report["magic"], "dyld_v1   arm64")
        stream.read.assert_called_once_with(512)
        stream.read.return_value = b"not a cache"
        self.assertIsNone(scan_dyld_shared_cache_header(path))

    def test_stage_f_scan_ios27_arm64_and_multi_os_bringup(self) -> None:
        import plistlib

        from runtime.multi_os_bringup import build_bringup_plan, resolve_profile
        from runtime.scan_ios27_arm64 import classify_a64_word, scan_runtime_root

        self.assertEqual(classify_a64_word(0xD53B_D068), ("sysreg_mrs", "TPIDRRO_EL0"))
        self.assertEqual(classify_a64_word(0x1E7E_0020), ("jscvt", "FJCVTZS"))
        self.assertEqual(classify_a64_word(0xF8E0_0041), ("lse", "LDOP/SWP"))
        self.assertEqual(classify_a64_word(0xB8BF_C020), ("rcpc", "LDAPR"))
        self.assertEqual(classify_a64_word(0xD503_245F), ("bti", "BTI"))
        self.assertEqual(classify_a64_word(0xD503_233F), ("pauth", "PAUTH"))

        with tempfile.TemporaryDirectory(prefix="xsim-scan-root-") as tmp:
            root = Path(tmp)
            (root / "System/Library/CoreServices").mkdir(parents=True)
            (root / "System/Library/CoreServices/SystemVersion.plist").write_bytes(
                plistlib.dumps({"ProductVersion": "27.2", "ProductBuildVersion": "24B8117"})
            )
            (root / "usr/lib").mkdir(parents=True)
            text_code = struct.pack("<IIII", 0xD53B_D068, 0x1E7E_0020, 0xF8E0_0041, 0xD400_1001)
            text_off = 512
            sect = (
                b"__text".ljust(16, b"\x00")
                + b"__TEXT".ljust(16, b"\x00")
                + struct.pack("<QQI", 0x4000, len(text_code), text_off)
                + (b"\x00" * 28)
            )
            seg_cmd = (
                struct.pack("<II", 0x19, 72 + 80)
                + b"__TEXT".ljust(16, b"\x00")
                + struct.pack("<QQQQiiii", 0x4000, 0x4000, 0, 0x4000, 5, 5, 1, 0)
                + sect
            )
            build_cmd = struct.pack("<IIIIII", 0x32, 24, 7, (27 << 16) | (2 << 8), (27 << 16) | (2 << 8), 0)
            cmds = seg_cmd + build_cmd
            mach_hdr = struct.pack("<IIIIIIII", 0xFEED_FACF, 0x0100_000C, 0, 6, 2, len(cmds), 0, 0)
            blob = (mach_hdr + cmds).ljust(text_off, b"\x00") + text_code
            (root / "usr/lib/dyld_sim").write_bytes(blob)

            (root / "System/Library/Caches/com.apple.dyld").mkdir(parents=True)
            cache_hdr = (b"dyld_v1   arm64".ljust(16, b"\x00")) + struct.pack("<IIII", 0x200, 3, 0x300, 42)
            (root / "System/Library/Caches/com.apple.dyld/dyld_sim_shared_cache_arm64").write_bytes(
                cache_hdr.ljust(512, b"\x00")
            )

            report = scan_runtime_root(root)
            self.assertTrue(report["arm64_only"])
            self.assertFalse(report["x86_64_present"])
            self.assertFalse(report["arm64e_present"])
            self.assertEqual(report["priority_sysregs"].get("TPIDRRO_EL0"), 1)
            self.assertEqual(report["priority_isa_totals"].get("jscvt"), 1)
            self.assertEqual(report["dyld_shared_caches"][0]["images_count"], 42)

            for p_name, code in [("ios", 7), ("ipados", 7), ("tvos", 8), ("watchos", 9), ("xrOS", 12)]:
                self.assertEqual(resolve_profile(p_name).macho_platform_code, code)

            vis = build_bringup_plan(
                os_kind="visionos",
                udid="11111111-1111-4111-8111-111111111111",
                host_arch="x86_64",
                guest_arch="arm64",
                session_socket_dir=Path("/run/xsim/vis"),
                runtime_root=root,
            )
            self.assertEqual(vis.execution_backend, "mldr_arm64_jit")
            self.assertEqual(len(vis.display_routes), 2)
            self.assertEqual(vis.display_routes[0]["kind"], "vision_shared_space")
            self.assertIn("/ws?display_id=1", vis.serve_display_endpoints)
            self.assertIsNone(vis.truthful_refusal)

            ios_plan = build_bringup_plan(
                os_kind="ios",
                udid="33333333-3333-4333-8333-333333333333",
                host_arch="x86_64",
                guest_arch="arm64",
                session_socket_dir=Path("/run/xsim/ios"),
                companion_watch_udid="22222222-2222-4222-8222-222222222222",
            )
            self.assertEqual(ios_plan.display_routes[0]["width"], 1170)
            self.assertEqual(ios_plan.display_routes[0]["height"], 2532)
            assert ios_plan.paired_companion is not None
            self.assertEqual(
                ios_plan.paired_companion["watch_udid"],
                "22222222-2222-4222-8222-222222222222",
            )

            ipad_plan = resolve_profile("ipados")
            self.assertEqual((ipad_plan.displays[0].width, ipad_plan.displays[0].height), (2064, 2752))
            self.assertEqual(ipad_plan.displays[1].label, "External")

            watch = build_bringup_plan(
                os_kind="watchos",
                udid="22222222-2222-4222-8222-222222222222",
                host_arch="aarch64",
                guest_arch="arm64",
                session_socket_dir=Path("/run/xsim/watch"),
                companion_iphone_udid="33333333-3333-4333-8333-333333333333",
            )
            self.assertEqual(watch.execution_backend, "native_darling")
            self.assertIn("XSIM_NANOREGISTRY_SOCKET", watch.environment)
            self.assertIsNotNone(watch.truthful_refusal)

            with self.assertRaises(ValueError):
                build_bringup_plan(
                    os_kind="watchos",
                    udid="22222222-2222-4222-8222-222222222222",
                    host_arch="x86_64",
                    guest_arch="arm64",
                    session_socket_dir=Path("/run/xsim/watch"),
                )

            # Negative paths: wrong companion parameter direction & unknown OS & non-arm64 scan
            with self.assertRaises(ValueError):
                build_bringup_plan(
                    os_kind="ios",
                    udid="33333333-3333-4333-8333-333333333333",
                    host_arch="x86_64",
                    guest_arch="arm64",
                    session_socket_dir=Path("/run/xsim/ios"),
                    companion_iphone_udid="44444444-4444-4444-8444-444444444444",
                )
            with self.assertRaises(ValueError):
                resolve_profile("solaris")
            with self.assertRaises(FileNotFoundError):
                scan_runtime_root(root / "nonexistent-root")

            # Inject an x86_64 Mach-O binary into synthetic root and verify arm64_only flips False
            (root / "usr/lib/libx86.dylib").write_bytes(
                struct.pack("<IIIIIIII", 0xFEED_FACF, 0x0100_0007, 3, 6, 0, 0, 0, 0)
            )
            mixed_report = scan_runtime_root(root)
            self.assertFalse(mixed_report["arm64_only"])
            self.assertTrue(mixed_report["x86_64_present"])

    def test_stage_f_pallas_tls_pin_fail_closed(self) -> None:
        import http.client
        import ssl
        import urllib.error
        from unittest import mock

        from runtime.download_ios27_dmg import query_pallas_runtime

        class FakeSock:
            def __init__(self, cert_bytes: bytes | None) -> None:
                self._cert = cert_bytes

            def getpeercert(self, binary_form: bool = False) -> bytes | None:
                return self._cert if binary_form else None

        def make_fake_conn(cert_bytes: bytes | None) -> tuple[type, list[str]]:
            requests_sent: list[str] = []

            class FakeConn:
                def __init__(self, host: str, port: int, *, context: object = None, timeout: int = 30) -> None:
                    self.sock = FakeSock(cert_bytes) if cert_bytes is not None else None

                def connect(self) -> None:
                    return None

                def request(self, method: str, path: str, body: object = None, headers: object = None) -> None:
                    requests_sent.append(f"{method} {path}")

                def close(self) -> None:
                    return None

            return FakeConn, requests_sent

        with mock.patch("urllib.request.urlopen", side_effect=urllib.error.URLError("unknown ca")):
            wrong_conn, wrong_reqs = make_fake_conn(b"wrong-der-cert")
            with (
                mock.patch.object(http.client, "HTTPSConnection", wrong_conn),
                self.assertRaises(ssl.SSLError),
            ):
                query_pallas_runtime(platform="ios")
            self.assertEqual(wrong_reqs, [])

            missing_conn, missing_reqs = make_fake_conn(None)
            with (
                mock.patch.object(http.client, "HTTPSConnection", missing_conn),
                self.assertRaises(ssl.SSLError),
            ):
                query_pallas_runtime(platform="ios")
            self.assertEqual(missing_reqs, [])

    def test_stage_f_decoder_mask_regression_and_fat_scan(self) -> None:
        import plistlib

        from runtime.scan_ios27_arm64 import classify_a64_word, scan_runtime_root

        # Positive decoder regressions covering PAuth, MTE, scalar FP16 (inc. FCVT H<-S/D),
        # vector FP16 (both a=0/1 3-same and fneg/fabs/scvtf/fcvtzs 2-reg misc), DotProd, Crypto.
        positive_cases = [
            (0xD503_245F, "bti"),
            (0xD503_233F, "pauth"),       # paciasp
            (0xDAC1_0020, "pauth"),       # pacia x0, x1
            (0x9AC2_3020, "pauth"),       # pacga x0, x1, x2
            (0xD71F_0801, "pauth"),       # braa x0, x1
            (0xD73F_0801, "pauth"),       # blraa x0, x1
            (0xD61F_081F, "pauth"),       # braaz x0
            (0xD65F_0FFF, "pauth"),       # retab
            (0xF820_2C20, "pauth"),       # ldraa x0, [x1, #16]!
            (0xF8A0_2420, "pauth"),       # ldrab x0, [x1, #16]
            (0x9AC8_12D6, "mte"),         # irg x22, x22, x8
            (0xD960_0008, "mte"),         # ldg x8, [x0]
            (0x1EE1_2802, "fp16_scalar"), # fadd h2, h0, h1
            (0x1FC1_0C02, "fp16_scalar"), # fmadd h2, h0, h1, h3
            (0x1E23_C000, "fp16_scalar"), # fcvt h0, s0
            (0x1E63_C000, "fp16_scalar"), # fcvt h0, d0
            (0x4E41_1402, "fp16_vector"), # fadd v2.8h, v0.8h, v1.8h
            (0x4EC1_1402, "fp16_vector"), # fsub v2.8h, v0.8h, v1.8h
            (0x2E41_3C02, "fp16_vector"), # fdiv v2.4h, v0.4h, v1.4h
            (0x2EF8_FBBE, "fp16_vector"), # fneg v30.4h, v29.4h
            (0x6E79_D800, "fp16_vector"), # ucvtf v0.8h, v0.8h
            (0x6E85_9431, "dotprod"),     # udot v17.4s, v1.16b, v5.16b
            (0xCE62_8020, "sha512"),      # sha512h q0, q1, v2.2d
            (0xCE02_0080, "sha3"),        # eor3 v0.16b, v4.16b, v2.16b, v0.16b
        ]
        for word, expected in positive_cases:
            got, _det = classify_a64_word(word)
            self.assertEqual(got, expected, f"word 0x{word:08x} misclassified as {got!r}")

        negative_words = [
            0xD503_2300,  # hint with Rt != 31
            0xDAC1_FC00,  # unallocated pauth 1-src opcode (> 0x13)
            0x3EC0_0000,  # bit 29 = 1 non-scalar-FP word
            0x1E22_2820,  # fadd s0, s1, s2
            0x1E62_2820,  # fadd d0, d1, d2
            0x4E21_D402,  # fadd v2.4s, v0.4s, v1.4s
            0x4E61_8402,  # add v2.8h, v0.8h, v1.8h
            0x6EA0_F802,  # fneg v2.4s, v0.4s
            0x4E41_1802,  # uzp1 v2.8h, v0.8h, v1.8h
            0x0EE1_E002,  # pmull v2.1q, v0.1d, v1.1d
            0x3DC0_0420,  # ldr q0, [x1, #16]
            0x3CA2_6820,  # str q0, [x1, x2]
            0x4E28_5820,  # aesd v0.16b, v1.16b
            0x5E02_4020,  # sha256h q0, q1, v2.4s
        ]
        for word in negative_words:
            got, det = classify_a64_word(word)
            self.assertIsNone(got, f"false positive for 0x{word:08x}: {got}/{det}")

        # Verify fat Mach-O slices located beyond 32 KiB header prefix are parsed cleanly in header-only mode.
        with tempfile.TemporaryDirectory(prefix="xsim-fat-scan-") as tmp:
            root = Path(tmp)
            (root / "System/Library/CoreServices").mkdir(parents=True)
            (root / "System/Library/CoreServices/SystemVersion.plist").write_bytes(
                plistlib.dumps({"ProductVersion": "27.2", "ProductBuildVersion": "24B8117"})
            )
            (root / "usr/sbin").mkdir(parents=True)
            slice0_off = 0x4000
            slice1_off = 0xC000
            slice_arm64 = struct.pack(
                "<IIIIIIII", 0xFEED_FACF, 0x0100_000C, 0, 2, 0, 0, 0, 0
            ).ljust(0x4000, b"\x00")
            slice_arm64e = struct.pack(
                "<IIIIIIII", 0xFEED_FACF, 0x0100_000C, 0x8000_0002, 2, 0, 0, 0, 0
            ).ljust(0x4000, b"\x00")
            fat_hdr = (
                struct.pack(">II", 0xCAFE_BABE, 2)
                + struct.pack(">IIIII", 0x0100_000C, 0, slice0_off, len(slice_arm64), 14)
                + struct.pack(">IIIII", 0x0100_000C, 0x8000_0002, slice1_off, len(slice_arm64e), 14)
            ).ljust(slice0_off, b"\x00")
            pad_mid = b"\x00" * (slice1_off - slice0_off - len(slice_arm64))
            (root / "usr/sbin/host_helper").write_bytes(fat_hdr + slice_arm64 + pad_mid + slice_arm64e)

            rep = scan_runtime_root(root, max_macho_files=50)
            self.assertEqual(rep["arch_counts"], {"arm64": 1, "arm64e": 1})
            self.assertTrue(rep["arm64e_present"])
            self.assertFalse(rep["x86_64_present"])

        report_doc = (REPO_ROOT / "docs" / "ios27-arm64-scan.md").read_text(encoding="utf-8")
        for forbidden_tok in ("/home/" + "sal", "/mnt/" + "DATA", "xsim" + "-linux", "x86" + "sim"):
            self.assertNotIn(forbidden_tok, report_doc)

    def test_arm64_jit_clean_room_layout_and_patch(self) -> None:
        jit_dir = REPO_ROOT / "guest" / "arm64-jit"
        required_files = (
            jit_dir / "CMakeLists.txt",
            jit_dir / "include" / "mldr_arm64_jit.h",
            jit_dir / "patches" / "dynarmic-a4660158-arm64-v81-v83.patch",
            jit_dir / "src" / "aot_cache.cpp",
            jit_dir / "src" / "cold_interpreter.cpp",
            jit_dir / "src" / "elf_loader.cpp",
            jit_dir / "src" / "jit_runtime.cpp",
            jit_dir / "src" / "mldr_jit_cli.cpp",
            jit_dir / "tests" / "unit_tests.cpp",
            jit_dir / "tests" / "run_diff_against_qemu.py",
        )
        for path in required_files:
            self.assertTrue(path.is_file(), f"missing arm64-jit artifact: {path}")

        forbidden = (
            "/home/" + "sal",
            "/mnt/" + "DATA",
            "xsim" + "-linux",
            "xsim" + "-native",
            "x86" + "sim",
        )
        for path in jit_dir.rglob("*"):
            if not path.is_file():
                continue
            text = path.read_text(encoding="utf-8", errors="replace")
            for token in forbidden:
                self.assertNotIn(token, text, f"forbidden token {token!r} in {path}")
            if path.suffix in {".h", ".cpp", ".py"}:
                self.assertIn("SPDX-License-Identifier: 0BSD", text, f"missing 0BSD SPDX in {path}")

        patch_text = (jit_dir / "patches" / "dynarmic-a4660158-arm64-v81-v83.patch").read_text(encoding="utf-8")
        for expected_marker in (
            "diff --git a/src/dynarmic/common/fp/op/FP16Arith.h",
            "diff --git a/src/dynarmic/frontend/A64/translate/impl/load_store_exclusive.cpp",
            "diff --git a/src/dynarmic/backend/x64/a64_emit_x64_memory.cpp",
            "diff --git a/src/dynarmic/backend/x64/emit_x64_floating_point.cpp",
            "diff --git a/src/dynarmic/backend/x64/emit_x64_vector_floating_point.cpp",
            "FPToFixedJS_F64_S32",
            "A64AtomicCAS128",
        ):
            self.assertIn(expected_marker, patch_text)

    def test_arm64_jit_live_ctest_and_qemu_diff_when_env_present(self) -> None:
        jit_unit = os.environ.get("XSIM_MLDR_ARM64_JIT_TESTS")
        jit_bin = os.environ.get("XSIM_MLDR_ARM64_JIT")
        qemu_bin = os.environ.get("XSIM_QEMU_AARCH64")
        if not (jit_unit and jit_bin and qemu_bin):
            return
        unit_proc = subprocess.run([jit_unit], capture_output=True, text=True, check=False)
        self.assertEqual(unit_proc.returncode, 0, msg=unit_proc.stdout + unit_proc.stderr)
        diff_proc = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "guest" / "arm64-jit" / "tests" / "run_diff_against_qemu.py"),
                "--jit-bin",
                jit_bin,
                "--qemu-bin",
                qemu_bin,
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(diff_proc.returncode, 0, msg=diff_proc.stdout + diff_proc.stderr)


def _main() -> int:
    parser = argparse.ArgumentParser(description="Cross-arch Cell 2 & Cell 3 qualification harness")
    parser.add_argument("--fex-src-dir", type=Path, help="Optional upstream FEX checkout path to verify")
    parser.add_argument("--darling-src-dir", type=Path, help="Optional Darling checkout path for Cell 3 checks")
    parser.add_argument("--darling-xnu-dir", type=Path, help="Optional darling-xnu checkout path for Cell 3 checks")
    parser.add_argument("--qemu-bin", type=Path, help="Optional qemu-aarch64 oracle path")
    parser.add_argument("--check-rust-cross-compile", action="store_true", help="Run offline aarch64 cargo check")
    parser.add_argument("--json", action="store_true", help="Print JSON summary")
    args, remaining = parser.parse_known_args()

    if args.fex_src_dir is not None:
        os.environ["XSIM_FEX_SRC_DIR"] = str(args.fex_src_dir)
    if args.darling_src_dir is not None:
        os.environ["XSIM_DARLING_SRC_DIR"] = str(args.darling_src_dir)
    if args.darling_xnu_dir is not None:
        os.environ["XSIM_DARLING_XNU_SRC_DIR"] = str(args.darling_xnu_dir)
    if args.qemu_bin is not None:
        os.environ["XSIM_QEMU_AARCH64"] = str(args.qemu_bin)

    summary: dict[str, object] = {}
    if args.fex_src_dir is not None:
        summary["fex_upstream"] = verify_fex_upstream_checkout(args.fex_src_dir)
    if args.darling_src_dir is not None:
        summary["darling_cell3"] = verify_darling_cell3_checkout(
            args.darling_src_dir,
            darling_xnu_dir=args.darling_xnu_dir,
            qemu_bin=args.qemu_bin,
        )
    if args.check_rust_cross_compile:
        proc = subprocess.run(
            [
                "cargo",
                "check",
                "-p",
                "xsim-core",
                "-p",
                "xsim-runtime",
                "-p",
                "xsim-serve",
                "-p",
                "xsim-simctl",
                "-p",
                "xsim-gpud",
                "--target",
                "aarch64-unknown-linux-gnu",
                "--offline",
            ],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            check=False,
        )
        summary["rust_aarch64_check_rc"] = proc.returncode
        if proc.returncode != 0:
            raise RuntimeError(f"aarch64 cargo check failed:\n{proc.stderr}")

    if args.json:
        print(json.dumps(summary, indent=2))
        return 0

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(CrossArchQualificationTests)
    result = unittest.TextTestRunner(verbosity=2 if not remaining else 1).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(_main())
