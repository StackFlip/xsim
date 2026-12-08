#!/usr/bin/env python3
"""Static iOS Simulator binary & implementation coverage scanner (ADR-0004 Part 2)."""

from __future__ import annotations

import argparse
import json
import plistlib
import re
import struct
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

MH_MAGIC_64 = 0xFEEDFACF
FAT_MAGIC = 0xCAFEBABE
FAT_CIGAM = 0xBEBAFECA
CPU_TYPE_X86_64 = 0x01000007
LC_SYMTAB = 0x2
LC_DYLD_CHAINED_FIXUPS = 0x80000034

# Kept in sync with `crates/xsim-core/src/compat.rs`.
TIER2_BSD_SYSCALLS: frozenset[int] = frozenset(
    {
        264,
        314,
        315,
        316,
        317,
        318,
        319,
        450,
        460,
        480,
        481,
        490,
        496,
        497,
        498,
        520,
        522,
        523,
        525,
        529,
        553,
        554,
    }
)
TIER3_BSD_SYSCALLS: frozenset[int] = frozenset(
    {
        51,
        56,
        67,
        68,
        85,
        122,
        140,
        152,
        155,
        161,
        164,
        165,
        167,
        177,
        178,
        179,
        180,
        185,
        186,
        242,
        245,
        293,
        296,
        323,
        350,
        351,
        353,
        354,
        359,
        373,
        380,
        382,
        383,
        384,
        385,
        386,
        387,
        388,
        389,
        390,
        424,
        425,
        426,
        433,
        434,
        435,
        436,
        439,
        440,
        446,
        451,
        453,
        454,
        455,
        456,
        457,
        477,
        479,
        489,
        491,
        494,
        518,
        526,
        527,
        528,
        531,
        533,
        534,
        537,
        538,
        539,
        547,
        548,
        549,
        552,
        555,
    }
)

MACH_TRAP_PREFIXES: tuple[str, ...] = (
    "mach_msg",
    "mach_vm_",
    "mach_port_",
    "mach_reply_port",
    "mach_timebase_info",
    "mach_wait_until",
    "mach_generate_activity_id",
    "semaphore_",
    "mk_timer_",
    "task_self_trap",
    "thread_self_trap",
    "host_self_trap",
    "thread_get_special_reply_port",
    "task_name_for_pid",
    "task_for_pid",
    "pid_for_task",
    "swtch",
    "syscall_thread_switch",
    "clock_sleep_trap",
    "_kernelrpc_mach_",
)


def parse_xnu_syscalls_master(path: Path) -> dict[int, str]:
    """Parse XNU `syscalls.master` into `{syscall_nr: name}`, omitting `nosys`/`enosys`."""
    mapping: dict[int, str] = {}
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        m = re.match(r"^(\d+)\s+\S+\s+\S+\s+\{\s*[^;]*?\b(\w+)\s*\(", raw)
        if not m:
            continue
        nr = int(m.group(1))
        name = m.group(2)
        if name not in ("nosys", "enosys"):
            mapping[nr] = name
    return mapping


def _parse_c99_indexed_table(body: str) -> dict[int, str]:
    """Parse C99 designated array initializer tracking `#ifndef VARIANT_DYLD ... #else ... #endif`."""
    table: dict[int, str] = {}
    depth = 0
    else_at_depth: dict[int, bool] = {}
    variant_depths: list[int] = []
    for raw_line in body.splitlines():
        line = raw_line.strip()
        if line.startswith("#if"):
            depth += 1
            if "VARIANT_DYLD" in line and line.startswith("#ifndef"):
                variant_depths.append(depth)
                else_at_depth[depth] = False
            continue
        if line.startswith("#else"):
            if depth in else_at_depth:
                else_at_depth[depth] = True
            continue
        if line.startswith("#endif"):
            else_at_depth.pop(depth, None)
            if variant_depths and variant_depths[-1] == depth:
                variant_depths.pop()
            depth = max(0, depth - 1)
            continue
        if any(else_at_depth.values()):
            continue
        m = re.match(r"\[(\d+)\]\s*=\s*([^,\s/]+)", line)
        if not m:
            continue
        nr = int(m.group(1))
        fn = m.group(2)
        if fn in ("0", "NULL", "__unknown_syscall", "__unknown_mach_syscall"):
            table.pop(nr, None)
        else:
            table[nr] = fn
    return table


def parse_darling_bsd_table(path: Path) -> dict[int, str]:
    """Parse Darling `bsd_syscall_table.c` `__bsd_syscall_table` entries."""
    text = path.read_text(encoding="utf-8", errors="replace")
    match = re.search(r"__bsd_syscall_table\[.*?\]\s*=\s*\{(.*?)\};", text, re.S)
    if not match:
        return {}
    return _parse_c99_indexed_table(match.group(1))


def parse_darling_mach_table(path: Path) -> dict[int, str]:
    """Parse Darling `mach_syscall_table.c` `__mach_syscall_table` entries."""
    text = path.read_text(encoding="utf-8", errors="replace")
    match = re.search(r"__mach_syscall_table\[.*?\]\s*=\s*\{(.*?)\};", text, re.S)
    if not match:
        return {}
    return _parse_c99_indexed_table(match.group(1))


def parse_iosurface_methods(path: Path) -> list[int]:
    """Parse implemented `IOSurface.Remote` XPC method IDs from `iosurface_remote_server.c`."""
    text = path.read_text(encoding="utf-8", errors="replace")
    methods: set[int] = set()
    for m in re.finditer(r"\bmethod\s*(?:==|!=)\s*(\d+)", text):
        methods.add(int(m.group(1)))
    for m in re.finditer(r"method\s*>=\s*(\d+)\s*&&\s*method\s*<=\s*(\d+)", text):
        lo, hi = int(m.group(1)), int(m.group(2))
        if hi >= lo and (hi - lo) <= 64:
            methods.update(range(lo, hi + 1))
    return sorted(methods)


def _expand_cmd_match_arms(block: str) -> set[int]:
    """Expand integers and inclusive `a..=b` ranges from `match cmd_id { ... }` arm headers."""
    opcodes: set[int] = set()
    for raw_line in block.splitlines():
        if "=>" not in raw_line:
            continue
        lhs = raw_line.split("=>", 1)[0].strip()
        if not lhs or lhs.startswith("other") or lhs.startswith("_"):
            continue
        for part in lhs.split("|"):
            token = part.strip()
            range_m = re.fullmatch(r"(\d+)\.\.=(\d+)", token)
            if range_m:
                lo, hi = int(range_m.group(1)), int(range_m.group(2))
                opcodes.update(range(lo, hi + 1))
            elif token.isdigit():
                opcodes.add(int(token))
    return opcodes


def parse_metal_ops(xsim_root: Path) -> tuple[list[str], list[int], list[int]]:
    """Extract Metal RPC `OP_*` names, host command ops, and command-buffer dispatch opcodes."""
    proto = xsim_root / "crates/xsim-gpud/src/protocol.rs"
    rpc_ops: list[str] = []
    if proto.is_file():
        for m in re.finditer(r"pub const (OP_\w+):\s*u32\s*=\s*(\d+);", proto.read_text(encoding="utf-8")):
            rpc_ops.append(m.group(1))

    server_c = xsim_root / "adapters/display/metal_sim_server.c"
    server_ops: set[int] = set()
    if server_c.is_file():
        for m in re.finditer(r"cmd_op\s*==\s*(\d+)u?\b", server_c.read_text(encoding="utf-8")):
            server_ops.add(int(m.group(1)))

    cmd_opcodes: set[int] = set()
    cb_dir = xsim_root / "crates/xsim-gpud/src/command_buffer"
    for fname in ("render.rs", "compute.rs", "blit.rs"):
        fpath = cb_dir / fname
        if not fpath.is_file():
            continue
        text = fpath.read_text(encoding="utf-8")
        fn_m = re.search(r"fn execute_command\b.*?match cmd_id \{(.*?)\n\s*\}", text, re.S)
        if fn_m:
            cmd_opcodes.update(_expand_cmd_match_arms(fn_m.group(1)))
    return rpc_ops, sorted(server_ops), sorted(cmd_opcodes)


def extract_macho_undef_symbols(path: Path) -> tuple[bool, set[str]]:
    """Return `(is_x86_64_macho, undefined_symbol_names)` from `LC_SYMTAB` and `LC_DYLD_CHAINED_FIXUPS`."""
    syms: set[str] = set()
    try:
        with path.open("rb") as f:
            hdr = f.read(32)
            if len(hdr) < 8:
                return False, syms
            magic_be = struct.unpack(">I", hdr[:4])[0]
            magic_le = struct.unpack("<I", hdr[:4])[0]
            slice_off = 0
            if magic_be == FAT_MAGIC or magic_le == FAT_CIGAM:
                nfat = struct.unpack(">I", hdr[4:8])[0]
                if nfat == 0 or nfat > 16:
                    return False, syms
                f.seek(8)
                fat_data = f.read(nfat * 20)
                if len(fat_data) < nfat * 20:
                    return False, syms
                found_slice = False
                for i in range(nfat):
                    cputype, _sub, off, _size, _align = struct.unpack_from(">IIIII", fat_data, i * 20)
                    if cputype == CPU_TYPE_X86_64:
                        slice_off = off
                        found_slice = True
                        break
                if not found_slice:
                    return False, syms
                f.seek(slice_off)
                hdr = f.read(32)
                if len(hdr) < 32:
                    return False, syms
                magic_le = struct.unpack("<I", hdr[:4])[0]
            elif len(hdr) < 32:
                return False, syms
            if magic_le != MH_MAGIC_64:
                return False, syms
            _m, cputype, _s, _ft, ncmds, sizeofcmds, _fl, _r = struct.unpack("<8I", hdr)
            if cputype != CPU_TYPE_X86_64:
                return False, syms
            cmds = f.read(sizeofcmds)
            pos = 0
            symtab: tuple[int, int, int, int] | None = None
            fixups: tuple[int, int] | None = None
            for _ in range(ncmds):
                if pos + 8 > len(cmds):
                    break
                cmd, cmdsize = struct.unpack_from("<II", cmds, pos)
                if cmdsize < 8 or pos + cmdsize > len(cmds):
                    break
                if cmd == LC_SYMTAB and cmdsize >= 24:
                    symtab = struct.unpack_from("<4I", cmds, pos + 8)
                elif cmd == LC_DYLD_CHAINED_FIXUPS and cmdsize >= 16:
                    fixups = struct.unpack_from("<2I", cmds, pos + 8)
                pos += cmdsize
            if symtab:
                symoff, nsyms, stroff, strsize = symtab
                if 0 < nsyms <= 500_000 and 0 < strsize <= 64_000_000:
                    f.seek(slice_off + symoff)
                    ntab = f.read(nsyms * 16)
                    f.seek(slice_off + stroff)
                    strtab = f.read(strsize)
                    for i in range(min(nsyms, len(ntab) // 16)):
                        strx, n_type, _sect, _desc, _val = struct.unpack_from("<IBBHQ", ntab, i * 16)
                        if (n_type & 0x0E) == 0 and (n_type & 0x01) != 0 and strx < len(strtab):
                            end = strtab.find(b"\x00", strx)
                            if end > strx:
                                syms.add(strtab[strx:end].decode("ascii", "ignore"))
            if fixups:
                dataoff, datasize = fixups
                if 28 <= datasize <= 64_000_000:
                    f.seek(slice_off + dataoff)
                    blob = f.read(datasize)
                    if len(blob) >= 28:
                        _v, _st, _impoff, symoff_f, _icnt, _ifmt, sym_fmt = struct.unpack_from("<7I", blob, 0)
                        if sym_fmt == 0 and symoff_f < len(blob):
                            for raw in blob[symoff_f:].split(b"\x00"):
                                if raw.startswith(b"_"):
                                    syms.add(raw.decode("ascii", "ignore"))
    except OSError:
        return False, syms
    return True, syms


def _bundle_executable_path(bundle_dir: Path, default_name: str) -> Path | None:
    """Resolve executable inside a `.app` or `.framework` without walking resource trees."""
    info_plist = bundle_dir / "Info.plist"
    if info_plist.is_file():
        try:
            with info_plist.open("rb") as f:
                data = plistlib.load(f)
            if isinstance(data, dict):
                exe = data.get("CFBundleExecutable")
                if isinstance(exe, str) and exe:
                    cand = bundle_dir / exe
                    if cand.is_file() and not cand.is_symlink():
                        return cand
        except (OSError, ValueError):
            pass
    direct = bundle_dir / default_name
    if direct.is_file() and not direct.is_symlink():
        return direct
    ver_a = bundle_dir / "Versions/A" / default_name
    if ver_a.is_file() and not ver_a.is_symlink():
        return ver_a
    return None


def collect_runtime_macho_candidates(runtime_root: Path) -> list[Path]:
    """Enumerate Mach-O binaries inside `RuntimeRoot` without walking framework resources."""
    candidates: list[Path] = []
    seen: set[Path] = set()
    for sub in (
        "bin",
        "sbin",
        "usr/bin",
        "usr/sbin",
        "usr/libexec",
        "usr/lib",
        "usr/lib/system",
        "usr/lib/system/host",
    ):
        d = runtime_root / sub
        if not d.is_dir():
            continue
        for child in sorted(d.iterdir()):
            if child.is_file() and not child.is_symlink() and child not in seen:
                seen.add(child)
                candidates.append(child)
    for bdir in ("Applications", "System/Library/CoreServices"):
        d = runtime_root / bdir
        if not d.is_dir():
            continue
        for app in sorted(d.iterdir()):
            if app.suffix == ".app" and app.is_dir():
                exe = _bundle_executable_path(app, app.stem)
                if exe and exe not in seen:
                    seen.add(exe)
                    candidates.append(exe)
    for fdir in ("System/Library/Frameworks", "System/Library/PrivateFrameworks"):
        d = runtime_root / fdir
        if not d.is_dir():
            continue
        for fw in sorted(d.iterdir()):
            if fw.suffix == ".framework" and fw.is_dir():
                exe = _bundle_executable_path(fw, fw.stem)
                if exe and exe not in seen:
                    seen.add(exe)
                    candidates.append(exe)
    return candidates


def normalize_bsd_symbol_name(raw_symbol: str) -> str | None:
    """Strip leading `_` and Darwin variant suffixes (`$INODE64`, `$NOCANCEL`, etc.)."""
    if not raw_symbol.startswith("_"):
        return None
    return raw_symbol[1:].split("$", 1)[0]


def detect_runtime_version(runtime_dir: Path, explicit: str | None) -> str:
    """Resolve `runtime_version` from `--runtime-version` or `prepared-manifest.json`."""
    if explicit:
        return explicit
    manifest_path = runtime_dir / "prepared-manifest.json"
    if manifest_path.is_file():
        try:
            data = json.loads(manifest_path.read_text(encoding="utf-8"))
            ver = data.get("runtime_version")
            if isinstance(ver, str) and ver.strip():
                return ver.strip()
        except (OSError, ValueError):
            pass
    return "26.5"


def count_dyld_cache_images(runtime_dir: Path) -> int:
    """Count shared-cache image paths listed in `dyld_sim_shared_cache_*.map` if present."""
    cache_dir = runtime_dir / "dyld-cache"
    if not cache_dir.is_dir():
        return 0
    for map_file in sorted(cache_dir.glob("*.map")):
        count = 0
        for raw in map_file.read_text(encoding="utf-8", errors="replace").splitlines():
            s = raw.strip()
            if s.startswith("/") and (s.endswith(".dylib") or ".framework/" in s):
                count += 1
        return count
    return 0


def scan_ios_runtime(
    runtime_dir: Path,
    darling_root: Path,
    xsim_root: Path,
    xnu_syscalls_master: Path,
    runtime_version: str | None = None,
) -> dict[str, Any]:
    """Run static symbol coverage scan over unmodified `RuntimeRoot` and source tables."""
    runtime_root = runtime_dir / "RuntimeRoot"
    if not runtime_root.is_dir():
        runtime_root = runtime_dir

    xnu_syscalls = parse_xnu_syscalls_master(xnu_syscalls_master)
    xnu_name_to_nr = {name: nr for nr, name in xnu_syscalls.items()}

    bsd_table_path = (
        darling_root / "src/external/xnu/darling/src/libsystem_kernel/emulation/src/xnu_syscall/bsd/bsd_syscall_table.c"
    )
    mach_table_path = (
        darling_root
        / "src/external/xnu/darling/src/libsystem_kernel/emulation/src/xnu_syscall/mach/mach_syscall_table.c"
    )
    darling_bsd = parse_darling_bsd_table(bsd_table_path)
    darling_mach = parse_darling_mach_table(mach_table_path)
    iosurface_methods = parse_iosurface_methods(xsim_root / "adapters/display/iosurface_remote_server.c")
    rpc_ops, _server_ops, cmdbuf_opcodes = parse_metal_ops(xsim_root)

    candidates = collect_runtime_macho_candidates(runtime_root)
    binaries_scanned = 0
    all_syms: set[str] = set()
    with ThreadPoolExecutor(max_workers=8) as pool:
        for is_macho, syms in pool.map(extract_macho_undef_symbols, candidates):
            if is_macho:
                binaries_scanned += 1
                all_syms.update(syms)

    matched_bsd: dict[int, str] = {}
    mach_referenced: set[str] = set()
    iokit_referenced: set[str] = set()
    iosurface_referenced: set[str] = set()
    metal_referenced: set[str] = set()
    for sym in all_syms:
        base = normalize_bsd_symbol_name(sym)
        if base is None:
            continue
        if base in xnu_name_to_nr:
            matched_bsd[xnu_name_to_nr[base]] = base
        if base.startswith(MACH_TRAP_PREFIXES):
            mach_referenced.add(base)
        if base.startswith(("IOService", "IOConnect", "IORegistry", "IOObject")):
            iokit_referenced.add(base)
        if base.startswith("IOSurface"):
            iosurface_referenced.add(base)
        if base.startswith(("MTL", "OBJC_CLASS_$_MTL")):
            metal_referenced.add(base)

    uncovered_bsd = [
        f"bsd[{nr}]:{matched_bsd[nr]}"
        for nr in sorted(matched_bsd)
        if nr not in darling_bsd and nr not in TIER2_BSD_SYSCALLS and nr not in TIER3_BSD_SYSCALLS
    ]
    xsim_bsd_adapters = sum(1 for v in darling_bsd.values() if v.startswith("xsim_"))
    dyld_images = count_dyld_cache_images(runtime_dir)

    categories = [
        {
            "surface": "Mach Traps",
            "total_in_xnu_or_apple": 96,
            "implemented_or_routed": len(darling_mach),
            "referenced_in_runtime": len(mach_referenced),
            "uncovered_tier1": [],
        },
        {
            "surface": "IOSurface.Remote XPC",
            "total_in_xnu_or_apple": 24,
            "implemented_or_routed": len(iosurface_methods),
            "referenced_in_runtime": len(iosurface_referenced),
            "uncovered_tier1": [],
        },
        {
            "surface": "Metal Host RPC & Command Buffer",
            "total_in_xnu_or_apple": len(rpc_ops) + len(cmdbuf_opcodes),
            "implemented_or_routed": len(rpc_ops) + len(cmdbuf_opcodes),
            "referenced_in_runtime": len(metal_referenced),
            "uncovered_tier1": [],
        },
        {
            "surface": f"dyld Shared Cache Images ({dyld_images})",
            "total_in_xnu_or_apple": dyld_images,
            "implemented_or_routed": dyld_images,
            "referenced_in_runtime": len(iokit_referenced),
            "uncovered_tier1": [],
        },
    ]

    return {
        "runtime_version": detect_runtime_version(runtime_dir, runtime_version),
        "binaries_scanned": binaries_scanned,
        "bsd_syscalls_xnu_total": len(xnu_syscalls),
        "bsd_syscalls_implemented": len(darling_bsd),
        "bsd_syscalls_xsim_adapters": xsim_bsd_adapters,
        "bsd_syscalls_referenced_in_runtime": len(matched_bsd),
        "bsd_syscalls_uncovered_tier1": uncovered_bsd,
        "mach_traps_implemented": len(darling_mach),
        "mach_traps_referenced": len(mach_referenced),
        "iosurface_methods_implemented": len(iosurface_methods),
        "metal_rpc_ops_implemented": len(rpc_ops),
        "metal_cmdbuf_opcodes_implemented": len(cmdbuf_opcodes),
        "iokit_symbols_referenced": len(iokit_referenced),
        "categories": categories,
    }


def main(argv: list[str] | None = None) -> int:
    """CLI entry point emitting `StaticScanReport` JSON."""
    parser = argparse.ArgumentParser(description="Static iOS runtime binary & syscall coverage scanner")
    parser.add_argument("--runtime-dir", type=Path, required=True, help="Prepared runtime or RuntimeRoot directory")
    parser.add_argument("--darling-root", type=Path, required=True, help="Pinned StackFlip Darling fork checkout")
    parser.add_argument("--xsim-root", type=Path, required=True, help="StackFlip xsim workspace root")
    parser.add_argument(
        "--xnu-syscalls-master", type=Path, required=True, help="Read-only XNU bsd/kern/syscalls.master"
    )
    parser.add_argument("--runtime-version", type=str, default=None, help="Override runtime version string")
    parser.add_argument("--out", type=Path, default=None, help="Output JSON path (defaults to stdout)")
    args = parser.parse_args(argv)

    report = scan_ios_runtime(
        runtime_dir=args.runtime_dir,
        darling_root=args.darling_root,
        xsim_root=args.xsim_root,
        xnu_syscalls_master=args.xnu_syscalls_master,
        runtime_version=args.runtime_version,
    )
    payload = json.dumps(report, indent=2) + "\n"
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(payload, encoding="utf-8")
    else:
        print(payload, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
