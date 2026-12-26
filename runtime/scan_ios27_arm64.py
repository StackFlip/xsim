#!/usr/bin/env python3
"""Scan an iOS 27+ ARM64 Simulator Runtime DMG or RuntimeRoot for slices, subtypes, sysregs, and ISA usage."""

from __future__ import annotations

import argparse
import json
import os
import plistlib
import shutil
import struct
import subprocess
import tempfile
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import Any

MH_MAGIC_64 = 0xFEED_FACF
FAT_MAGIC = 0xCAFE_BABE
FAT_CIGAM = 0xBEBA_FECA
FAT_MAGIC_64 = 0xCAFE_BABF
FAT_CIGAM_64 = 0xBFBA_FECA

CPU_TYPE_X86_64 = 0x0100_0007
CPU_TYPE_ARM64 = 0x0100_000C
CPU_SUBTYPE_MASK = 0x00FF_FFFF
CPU_SUBTYPE_ARM64_ALL = 0
CPU_SUBTYPE_ARM64_V8 = 1
CPU_SUBTYPE_ARM64E = 2

LC_SEGMENT_64 = 0x19
LC_BUILD_VERSION = 0x32

DYLD_CACHE_MAGIC_PREFIX = b"dyld_v1"

SYSREG_NAMES = {
    0x5E83: "TPIDRRO_EL0",
    0x5E82: "TPIDR_EL0",
    0x5F02: "CNTVCT_EL0",
    0x5F00: "CNTFRQ_EL0",
    0x5801: "CTR_EL0",
    0x5807: "DCZID_EL0",
    0x5A10: "NZCV",
    0x5A20: "FPCR",
    0x5A21: "FPSR",
}

PRIORITY_BINARIES = (
    "usr/lib/dyld_sim",
    "sbin/launchd_sim",
    "usr/lib/system/libsystem_sim_kernel.dylib",
    "usr/lib/system/libdispatch.dylib",
    "usr/lib/libobjc.A.dylib",
    "System/Library/Frameworks/CoreFoundation.framework/CoreFoundation",
    "System/Library/Frameworks/Foundation.framework/Foundation",
    "System/Library/Frameworks/QuartzCore.framework/QuartzCore",
    "System/Library/Frameworks/Metal.framework/Metal",
    "System/Library/Frameworks/JavaScriptCore.framework/JavaScriptCore",
    "System/Library/PrivateFrameworks/UIKitCore.framework/UIKitCore",
    "System/Library/CoreServices/SpringBoard.app/SpringBoard",
)


@dataclass(frozen=True)
class MachOSliceInfo:
    """Parsed Mach-O64 slice header, subtype, platform, and __text location."""

    rel_path: str
    cputype: int
    arch_name: str
    cpusubtype_raw: int
    cpusubtype: int
    subtype_name: str
    ptrauth_abi: int
    filetype: int
    platform: int | None
    minos: str | None
    sdk: str | None
    text_fileoff: int | None
    text_filesize: int | None
    page_16k_aligned: bool


def _format_packed_version(val: int) -> str:
    return f"{(val >> 16) & 0xFFFF}.{(val >> 8) & 0xFF}.{val & 0xFF}"


def _arch_label(cputype: int, cpusubtype: int) -> tuple[str, str]:
    sub = cpusubtype & CPU_SUBTYPE_MASK
    if cputype == CPU_TYPE_X86_64:
        return "x86_64", f"x86_64({sub})"
    if cputype == CPU_TYPE_ARM64:
        if sub == CPU_SUBTYPE_ARM64E:
            return "arm64e", "ARM64E"
        if sub == CPU_SUBTYPE_ARM64_V8:
            return "arm64", "ARM64_V8"
        return "arm64", f"ARM64_ALL({sub})" if sub != CPU_SUBTYPE_ARM64_ALL else "ARM64_ALL"
    return f"cpu_0x{cputype:x}", f"sub_{sub}"


def parse_macho_slices(data: bytes, rel_path: str) -> list[MachOSliceInfo]:
    """Parse thin or fat Mach-O64 slices from raw file bytes."""
    if len(data) < 32:
        return []
    magic_be = struct.unpack_from(">I", data, 0)[0]
    slice_offsets: list[tuple[int, int]] = []
    if magic_be in (FAT_MAGIC, FAT_MAGIC_64):
        nfat = struct.unpack_from(">I", data, 4)[0]
        is_64 = magic_be == FAT_MAGIC_64
        stride = 32 if is_64 else 20
        for idx in range(min(nfat, 16)):
            entry_off = 8 + idx * stride
            if entry_off + stride > len(data):
                break
            if is_64:
                _ct, _st, off, sz, _align, _res = struct.unpack_from(">IIQQII", data, entry_off)
            else:
                _ct, _st, off, sz, _align = struct.unpack_from(">IIIII", data, entry_off)
            slice_offsets.append((off, sz))
    elif struct.unpack_from("<I", data, 0)[0] == MH_MAGIC_64:
        slice_offsets.append((0, len(data)))
    else:
        return []

    slices: list[MachOSliceInfo] = []
    for base_off, slice_sz in slice_offsets:
        if base_off + 32 > len(data):
            continue
        magic, cputype, subtype_raw, filetype, ncmds, sizeofcmds, _flags, _res = struct.unpack_from(
            "<IIIIIIII", data, base_off
        )
        if magic != MH_MAGIC_64:
            continue
        arch_name, subtype_name = _arch_label(cputype, subtype_raw)
        ptrauth_abi = (subtype_raw >> 24) & 0xFF
        platform: int | None = None
        minos: str | None = None
        sdk: str | None = None
        text_fileoff: int | None = None
        text_filesize: int | None = None
        aligned_16k = True

        cmd_off = base_off + 32
        cmd_end = min(len(data), base_off + min(slice_sz, 32 + sizeofcmds))
        for _ in range(ncmds):
            if cmd_off + 8 > cmd_end:
                break
            cmd, cmdsize = struct.unpack_from("<II", data, cmd_off)
            if cmdsize < 8 or cmd_off + cmdsize > cmd_end:
                break
            if cmd == LC_BUILD_VERSION and cmdsize >= 24:
                platform, minos_raw, sdk_raw, _ntools = struct.unpack_from("<IIII", data, cmd_off + 8)
                minos = _format_packed_version(minos_raw)
                sdk = _format_packed_version(sdk_raw)
            elif cmd == LC_SEGMENT_64 and cmdsize >= 72:
                seg_name, vmaddr, _vmsize, fileoff, filesize = struct.unpack_from(
                    "<16sQQQQ", data, cmd_off + 8
                )
                name = seg_name.split(b"\x00", 1)[0].decode("ascii", errors="replace")
                if name != "__PAGEZERO" and (vmaddr % 16384 != 0 or fileoff % 16384 != 0):
                    aligned_16k = False
                if name == "__TEXT" and cmdsize >= 72 + 80:
                    nsects = struct.unpack_from("<I", data, cmd_off + 64)[0]
                    sec_off = cmd_off + 72
                    for _s in range(nsects):
                        if sec_off + 80 > cmd_off + cmdsize:
                            break
                        secname = data[sec_off : sec_off + 16].split(b"\x00", 1)[0].decode(
                            "ascii", errors="replace"
                        )
                        if secname == "__text":
                            _s_addr, s_size, s_off = struct.unpack_from("<QQI", data, sec_off + 32)
                            text_fileoff = base_off + s_off
                            text_filesize = s_size
                            break
                        sec_off += 80
            cmd_off += cmdsize

        slices.append(
            MachOSliceInfo(
                rel_path=rel_path,
                cputype=cputype,
                arch_name=arch_name,
                cpusubtype_raw=subtype_raw,
                cpusubtype=subtype_raw & CPU_SUBTYPE_MASK,
                subtype_name=subtype_name,
                ptrauth_abi=ptrauth_abi,
                filetype=filetype,
                platform=platform,
                minos=minos,
                sdk=sdk,
                text_fileoff=text_fileoff,
                text_filesize=text_filesize,
                page_16k_aligned=aligned_16k,
            )
        )
    return slices


def classify_a64_word(word: int) -> tuple[str | None, str | None]:
    """Classify a 32-bit little-endian A64 instruction word into `(isa_category, detail)`."""
    # Supervisor calls & TPIDRRO/sysregs
    if (word & 0xFFE0_001F) == 0xD400_0001:
        return "svc", f"SVC #{(word >> 5) & 0xFFFF:#x}"
    # Architectural MRS sysreg reads (op0=3 -> bits[31:19]=1101010100111 -> 0xD538_0000)
    if (word & 0xFFF8_0000) == 0xD538_0000:
        sysreg_id = (word >> 5) & 0x7FFF
        return "sysreg_mrs", SYSREG_NAMES.get(sysreg_id, f"SYSREG_0x{sysreg_id:04x}")

    # BTI (ARMv8.5)
    if (word & 0xFFFF_FF3F) == 0xD503_241F:
        return "bti", "BTI"

    # PAuth (ARMv8.3): hint PACIA/AUTIA/XPACLRI, 1-src PAC/AUT, 2-src PACGA, RETAA/B, BRAA/BLRAA, LDRAA/B
    if (
        (word & 0xFFFF_FF1F) == 0xD503_231F
        or ((word & 0xFFFF_8000) == 0xDAC1_0000 and ((word >> 10) & 0x3F) <= 0x13)
        or (word & 0xFFE0_FC00) == 0x9AC0_3000
        or (word & 0xFFFF_FBFF) == 0xD65F_0BFF
        or (word & 0xFEDF_FC00) == 0xD61F_0800
        or (word & 0xFF60_0400) == 0xF820_0400
    ):
        return "pauth", "PAUTH"

    # MTE (ARMv8.5): IRG/GMI (0x9AC0_1000), STG/STZG/ST2G (0xD920_0800), LDG (0xD960_0000)
    if (
        (word & 0xFFE0_F800) == 0x9AC0_1000
        or (word & 0xFFA0_0C00) == 0xD920_0800
        or (word & 0xFFE0_0C00) == 0xD960_0000
    ):
        return "mte", "IRG/GMI/STG/LDG"

    # LSE atomics (ARMv8.1)
    if (word & 0x3FA0_7C00) == 0x08A0_7C00 or (word & 0xBFA0_7C00) == 0x0820_7C00:
        return "lse", "CAS/CASP"
    if (word & 0x3F20_0C00) == 0x3820_0000:
        if (word & 0x3FFF_FC00) == 0x38BF_C000:
            return "rcpc", "LDAPR"
        opc = (word >> 12) & 0xF
        if opc in (0, 1, 2, 3, 4, 5, 6, 7, 8):
            return "lse", "LDOP/SWP"

    # RCpc2 LDAPUR*/STLUR* (ARMv8.4)
    if (word & 0x3F20_0C00) == 0x1900_0000 and ((word >> 22) & 0x3) in (0, 1, 2):
        return "rcpc2", "LDAPUR/STLUR"

    # FJCVTZS (ARMv8.3-JSCVT)
    if (word & 0xFFFF_FC00) == 0x1E7E_0000:
        return "jscvt", "FJCVTZS"

    # Scalar FP16 (ARMv8.2-FP16): 1/2-src, cmp, csel, int<->fp (bit 29=0), 3-src FMADD H, and FCVT Hd, Sn/Dn
    if (
        (word & 0x7FC0_0000) == 0x1EC0_0000
        or (word & 0xFFC0_0000) == 0x1FC0_0000
        or (word & 0xFFBF_FC00) == 0x1E23_C000
    ):
        return "fp16_scalar", "FP16_SCALAR"

    # Vector FP16: three-same FP16 (bits[22:21]=10, bits[15:14]=00, bit10=1) and
    # two-reg misc FP16 (bits[22:17]=111100, bit15=1, bits[11:10]=10).
    if (word & 0x9F60_C400) == 0x0E40_0400 or (word & 0x9F7E_8C00) == 0x0E78_8800:
        return "fp16_vector", "FP16_VECTOR"

    # DotProd (ARMv8.2-DotProd)
    if (word & 0x9FE0_FC00) == 0x0E80_9400:
        return "dotprod", "UDOT/SDOT"

    # SHA512 & SHA3 (ARMv8.2-Crypto)
    if (word & 0xFFE0_FC00) == 0xCE60_8000:
        return "sha512", "SHA512"
    if (word & 0xFF80_0000) == 0xCE00_0000 and ((word >> 21) & 0x3) in (0, 1):
        return "sha3", "EOR3/BCAX"

    return None, None


def scan_arm64_text_bytes(text_bytes: bytes) -> dict[str, Any]:
    """Scan raw A64 `__text` bytes and return category + sysreg/SVC frequency maps."""
    counts: Counter[str] = Counter()
    sysregs: Counter[str] = Counter()
    svcs: Counter[str] = Counter()
    usable = (len(text_bytes) // 4) * 4
    mv = memoryview(text_bytes)[:usable]
    for (word,) in struct.iter_unpack("<I", mv):
        cat, detail = classify_a64_word(word)
        if cat is None:
            continue
        counts[cat] += 1
        if cat == "sysreg_mrs" and detail is not None:
            sysregs[detail] += 1
        elif cat == "svc" and detail is not None:
            svcs[detail] += 1
    return {
        "instructions_scanned": usable // 4,
        "categories": dict(counts),
        "sysregs": dict(sysregs),
        "svcs": dict(svcs),
    }


def scan_dyld_shared_cache_header(cache_path: Path) -> dict[str, Any] | None:
    """Parse Apple `dyld_v1` shared cache header metadata and list sub-caches."""
    if not cache_path.is_file():
        return None
    with cache_path.open("rb") as stream:
        header = stream.read(512)
    if not header.startswith(DYLD_CACHE_MAGIC_PREFIX):
        return None
    magic = header[:16].split(b"\x00", 1)[0].decode("ascii", errors="replace").strip()
    mapping_off, mapping_cnt, images_off, images_cnt = struct.unpack_from("<IIII", header, 16)
    subcache_cnt = struct.unpack_from("<I", header, 0x1C4)[0] if len(header) >= 0x1C8 else 0
    return {
        "file": cache_path.name,
        "magic": magic,
        "mapping_offset": mapping_off,
        "mapping_count": mapping_cnt,
        "images_offset": images_off,
        "images_count": images_cnt,
        "subcache_count": subcache_cnt,
        "size_bytes": cache_path.stat().st_size,
    }


def locate_runtime_root(mount_root: Path) -> Path:
    """Locate Apple `RuntimeRoot` inside a mounted cryptex DMG or RuntimeRoot directory."""
    if (mount_root / "System/Library/CoreServices/SystemVersion.plist").is_file():
        return mount_root
    for sub in mount_root.rglob("SystemVersion.plist"):
        if sub.parts[-4:-1] == ("System", "Library", "CoreServices"):
            return sub.parents[3]
    raise FileNotFoundError(f"could not locate RuntimeRoot under {mount_root}")


def _scan_macho_slices(fpath: Path, rel: str, *, need_text: bool) -> tuple[list[MachOSliceInfo], bytes | None]:
    """Load full Mach-O bytes when extracting `__text`, or 32 KiB per-slice headers otherwise."""
    if need_text:
        raw = fpath.read_bytes()
        return parse_macho_slices(raw, rel), raw
    with fpath.open("rb") as fh:
        prefix = fh.read(32768)
        if len(prefix) < 32:
            return [], None
        magic_be = struct.unpack_from(">I", prefix, 0)[0]
        if magic_be not in (FAT_MAGIC, FAT_MAGIC_64):
            return parse_macho_slices(prefix, rel), None
        nfat = min(struct.unpack_from(">I", prefix, 4)[0], 16)
        is_64 = magic_be == FAT_MAGIC_64
        stride = 32 if is_64 else 20
        all_slices: list[MachOSliceInfo] = []
        for idx in range(nfat):
            entry_off = 8 + idx * stride
            if entry_off + stride > len(prefix):
                break
            if is_64:
                _ct, _st, off, sz, _align, _res = struct.unpack_from(">IIQQII", prefix, entry_off)
            else:
                _ct, _st, off, sz, _align = struct.unpack_from(">IIIII", prefix, entry_off)
            fh.seek(off)
            all_slices.extend(parse_macho_slices(fh.read(min(sz, 32768)), rel))
        return all_slices, None


def scan_runtime_root(runtime_root: Path, *, max_macho_files: int = 400) -> dict[str, Any]:
    """Scan an iOS 27+ RuntimeRoot for SystemVersion, Mach-O arch/subtypes, shared cache, and A64 ISA."""
    if not runtime_root.is_dir():
        raise FileNotFoundError(f"RuntimeRoot directory does not exist: {runtime_root}")
    sysver_path = runtime_root / "System/Library/CoreServices/SystemVersion.plist"
    system_version = plistlib.loads(sysver_path.read_bytes()) if sysver_path.is_file() else {}

    arch_counts: Counter[str] = Counter()
    subtype_counts: Counter[str] = Counter()
    unaligned_16k_arm64: list[str] = []
    unaligned_16k_other: list[str] = []
    priority_reports: list[dict[str, Any]] = []
    isa_totals: Counter[str] = Counter()
    sysreg_totals: Counter[str] = Counter()
    scanned_paths: set[str] = set()

    def _scan_one(fpath: Path, rel: str, collect_text_isa: bool) -> None:
        if rel in scanned_paths or not fpath.is_file() or fpath.is_symlink():
            return
        scanned_paths.add(rel)
        try:
            slices, raw = _scan_macho_slices(fpath, rel, need_text=collect_text_isa)
        except OSError:
            return
        if not slices:
            return
        for sl in slices:
            arch_counts[sl.arch_name] += 1
            subtype_counts[sl.subtype_name] += 1
            if not sl.page_16k_aligned:
                if sl.cputype == CPU_TYPE_ARM64:
                    unaligned_16k_arm64.append(f"{rel} ({sl.arch_name})")
                else:
                    unaligned_16k_other.append(f"{rel} ({sl.arch_name})")
            if (
                collect_text_isa
                and raw is not None
                and sl.cputype == CPU_TYPE_ARM64
                and sl.text_fileoff is not None
                and sl.text_filesize is not None
            ):
                text_bytes = raw[sl.text_fileoff : sl.text_fileoff + sl.text_filesize]
                isa = scan_arm64_text_bytes(text_bytes)
                for k, v in isa["categories"].items():
                    isa_totals[k] += v
                for k, v in isa["sysregs"].items():
                    sysreg_totals[k] += v
                priority_reports.append({
                    "rel_path": rel,
                    "arch": sl.arch_name,
                    "subtype": sl.subtype_name,
                    "ptrauth_abi": sl.ptrauth_abi,
                    "platform": sl.platform,
                    "minos": sl.minos,
                    "sdk": sl.sdk,
                    "page_16k_aligned": sl.page_16k_aligned,
                    "isa": isa,
                })

    for rel in PRIORITY_BINARIES:
        _scan_one(runtime_root / rel, rel, collect_text_isa=True)

    binary_search_roots = (
        "usr/lib",
        "usr/bin",
        "usr/sbin",
        "sbin",
        "bin",
        "System/Library/Frameworks",
        "System/Library/PrivateFrameworks",
        "System/Library/CoreServices",
    )
    skip_suffixes = {
        ".plist",
        ".strings",
        ".loctable",
        ".png",
        ".jpg",
        ".jpeg",
        ".car",
        ".nib",
        ".storyboardc",
        ".ttf",
        ".otf",
        ".ttc",
        ".tbd",
        ".json",
        ".txt",
        ".xml",
        ".h",
        ".modulemap",
        ".metal",
        ".metallib",
        ".js",
        ".css",
        ".html",
        ".icns",
        ".pdf",
        ".wav",
        ".caf",
        ".m4a",
        ".der",
        ".pem",
        ".db",
        ".sqlite",
    }

    walk_count = 0
    for root_rel in binary_search_roots:
        sub_dir = runtime_root / root_rel
        if not sub_dir.is_dir():
            continue
        for fpath in sub_dir.rglob("*"):
            if walk_count >= max_macho_files:
                break
            if not fpath.is_file() or fpath.is_symlink():
                continue
            if fpath.suffix.lower() in skip_suffixes:
                continue
            rel = fpath.relative_to(runtime_root).as_posix()
            if rel in scanned_paths:
                continue
            try:
                with fpath.open("rb") as fh:
                    head = fh.read(4)
            except OSError:
                continue
            if head in (
                struct.pack("<I", MH_MAGIC_64),
                struct.pack(">I", FAT_MAGIC),
                struct.pack(">I", FAT_MAGIC_64),
            ):
                _scan_one(fpath, rel, collect_text_isa=False)
                walk_count += 1

    dyld_caches: list[dict[str, Any]] = []
    for cache_rel in (
        "System/Library/Caches/com.apple.dyld",
        "Library/Developer/CoreSimulator/Caches/dyld",
        "System/Cryptexes/OS/System/Library/Caches/com.apple.dyld",
    ):
        dyld_dir = runtime_root / cache_rel
        if dyld_dir.is_dir():
            for entry in sorted(dyld_dir.rglob("dyld_sim_shared_cache_*")):
                meta = scan_dyld_shared_cache_header(entry)
                if meta is not None:
                    dyld_caches.append(meta)

    return {
        "runtime_root": str(runtime_root),
        "system_version": system_version,
        "macho_files_scanned": len(scanned_paths),
        "arch_counts": dict(arch_counts),
        "x86_64_present": arch_counts.get("x86_64", 0) > 0,
        "arm64_only": (
            arch_counts.get("x86_64", 0) == 0
            and (arch_counts.get("arm64", 0) + arch_counts.get("arm64e", 0)) > 0
        ),
        "arm64e_present": arch_counts.get("arm64e", 0) > 0,
        "subtype_counts": dict(subtype_counts),
        "non_16k_aligned_arm64_slices": unaligned_16k_arm64,
        "non_16k_aligned_other_slices": unaligned_16k_other,
        "dyld_shared_caches": dyld_caches,
        "priority_isa_totals": dict(isa_totals),
        "priority_sysregs": dict(sysreg_totals),
        "priority_binaries": priority_reports,
    }


def _find_apfs_fuse(cli_path: Path | None) -> Path:
    candidates: list[Path] = []
    if cli_path is not None:
        candidates.append(cli_path)
    env_bin = os.environ.get("XSIM_APFS_FUSE", "").strip()
    if env_bin:
        candidates.append(Path(env_bin))
    found = shutil.which("apfs-fuse")
    if found:
        candidates.append(Path(found))
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand
    raise FileNotFoundError("apfs-fuse executable not found; pass --apfs-fuse or set XSIM_APFS_FUSE")


def scan_dmg_readonly(
    dmg_path: Path,
    *,
    apfs_fuse_bin: Path | None = None,
    max_macho_files: int = 400,
) -> dict[str, Any]:
    """Mount `dmg_path` read-only via `apfs-fuse`, run `scan_runtime_root`, and unmount cleanly."""
    fuse_bin = _find_apfs_fuse(apfs_fuse_bin)
    with tempfile.TemporaryDirectory(prefix="xsim-ios27-mnt-") as tmpdir:
        mnt = Path(tmpdir)
        proc = subprocess.run([str(fuse_bin), str(dmg_path), str(mnt)], capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"apfs-fuse mount failed ({proc.returncode}): {proc.stderr.strip()}")
        try:
            root = locate_runtime_root(mnt)
            report = scan_runtime_root(root, max_macho_files=max_macho_files)
            report["dmg_path"] = str(dmg_path)
            return report
        finally:
            umount = shutil.which("fusermount3") or shutil.which("fusermount") or "umount"
            args = [umount, "-u", str(mnt)] if "fusermount" in umount else [umount, str(mnt)]
            subprocess.run(args, capture_output=True, check=False)


def main() -> int:
    parser = argparse.ArgumentParser(description="Scan iOS 27+ ARM64 Runtime DMG/RuntimeRoot")
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--runtime-root", type=Path, help="Extracted or mounted RuntimeRoot path")
    group.add_argument("--dmg", type=Path, help="APFS Simulator Runtime DMG to mount read-only")
    parser.add_argument("--apfs-fuse", type=Path, help="Path to apfs-fuse binary (or set XSIM_APFS_FUSE)")
    parser.add_argument("--max-macho-files", type=int, default=400, help="Cap on extra Mach-O files walked")
    parser.add_argument("--out-json", type=Path, help="Optional file path to write JSON scan report")
    args = parser.parse_args()

    if args.runtime_root is not None:
        report = scan_runtime_root(args.runtime_root.resolve(), max_macho_files=args.max_macho_files)
    else:
        report = scan_dmg_readonly(
            args.dmg.resolve(),
            apfs_fuse_bin=args.apfs_fuse,
            max_macho_files=args.max_macho_files,
        )

    encoded = json.dumps(report, indent=2)
    if args.out_json is not None:
        args.out_json.parent.mkdir(parents=True, exist_ok=True)
        args.out_json.write_text(encoded + "\n", encoding="utf-8")
    print(encoded)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
