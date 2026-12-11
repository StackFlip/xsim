#!/usr/bin/env python3
"""Cell 2 (ARM64x86_64 FEX) and Cell 3 (ARM64xARM64 Darling) qualification tests."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import struct
import subprocess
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


def _main() -> int:
    parser = argparse.ArgumentParser(description="Cross-arch Cell 2 & Cell 3 qualification harness")
    parser.add_argument("--fex-src-dir", type=Path, help="Optional upstream FEX checkout path to verify")
    parser.add_argument("--check-rust-cross-compile", action="store_true", help="Run offline aarch64 cargo check")
    parser.add_argument("--json", action="store_true", help="Print JSON summary")
    args, remaining = parser.parse_known_args()

    if args.fex_src_dir is not None:
        os.environ["XSIM_FEX_SRC_DIR"] = str(args.fex_src_dir)

    summary: dict[str, object] = {}
    if args.fex_src_dir is not None:
        summary["fex_upstream"] = verify_fex_upstream_checkout(args.fex_src_dir)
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
