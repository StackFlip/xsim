#!/usr/bin/env python3
"""Compile runtime-independent StackFlip XSim C/ASM/ObjC adapters cleanly."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import struct
import subprocess
import sys
from collections.abc import Iterable, Sequence
from pathlib import Path

KQUEUE_PUBLIC_SYMBOLS = (
    "kqueue_impl",
    "kevent_impl",
    "kevent64_impl",
    "kqueue_close",
    "kqueue_closed_fd",
    "kqueue_dup",
    "kqueue_atfork",
)

SOURCE_BINDING_MAP: dict[str, str] = {
    "XSIM_VCHROOT_POINTER_DELTA": "xsim_raw_vchroot_expand",
    "XSIM_ATFD_POINTER_DELTA": "xsim_raw_atfd",
    "XSIM_UNEXPAND_POINTER_DELTA": "xsim_raw_vchroot_unexpand",
    "XSIM_GETATTRLISTAT_POINTER_DELTA": "xsim_raw_sys_getattrlistat",
    "XSIM_FGETATTRLIST_POINTER_DELTA": "xsim_raw_sys_fgetattrlist",
    "XSIM_ERRNO_POINTER_DELTA": "xsim_raw_errno_linux_to_bsd",
    "XSIM_ERRNO_DELTA": "xsim_raw_errno_linux_to_bsd",
    "XSIM_VOUCHER_POINTER_DELTA": "xsim_raw__libkernel_voucher_functions",
    "XSIM_PLATFORM_PFZ_POINTER_DELTA": "xsim_raw_pfz_setup",
    "XSIM_PLATFORM_UNFAIR_LOCK_POINTER_DELTA": "xsim_platform_unfair_lock",
    "XSIM_PLATFORM_UNFAIR_UNLOCK_POINTER_DELTA": "xsim_platform_unfair_unlock",
    "XSIM_ULOCK_WAIT_DELTA": "xsim_raw_sys_ulock_wait",
    "XSIM_ULOCK_WAKE_DELTA": "xsim_raw_sys_ulock_wake",
    "XSIM_PROC_INFO_POINTER_DELTA": "sys_proc_info",
    "XSIM_PROC_INFO_CONTINUATION": "xsim_proc_info_continuation",
    "XSIM_BSDTHREAD_CREATE_POINTER_DELTA": "xsim_raw_sys_bsdthread_create",
    "XSIM_SYSCTL_POINTER_DELTA": "xsim_raw_sys_sysctlbyname",
    "XSIM_SYSCTL_MIB_POINTER_DELTA": "xsim_raw_sys_sysctl",
    "XSIM_SYS_POSIX_SPAWN_POINTER_DELTA": "xsim_raw_sys_posix_spawn",
    "XSIM_VM_DEALLOCATE_MIG_DELTA": "xsim_raw__kernelrpc_mach_vm_deallocate",
    "XSIM_AF_EXPAND": "xsim_raw_vchroot_expand",
    "XSIM_AF_UNEXPAND": "xsim_raw_vchroot_unexpand",
    "XSIM_AF_ATFD": "xsim_raw_atfd",
    "XSIM_AF_ERRNO": "xsim_raw_errno_linux_to_bsd",
    "XSIM_AF_CANCELED": "xsim_raw_sys_pthread_canceled",
    "XSIM_AF_BIND": "xsim_raw_sys_bind",
    "XSIM_AF_CONNECT": "xsim_raw_sys_connect_nocancel",
    "XSIM_AF_GETSOCKNAME": "xsim_raw_sys_getsockname",
    "XSIM_AF_GETPEERNAME": "xsim_raw_sys_getpeername",
    "XSIM_AF_ACCEPT": "xsim_raw_sys_accept_nocancel",
    "XSIM_AF_SENDTO": "xsim_raw_sys_sendto_nocancel",
    "XSIM_AF_RECVFROM": "xsim_raw_sys_recvfrom_nocancel",
    "XSIM_AF_SENDMSG": "xsim_raw_sys_sendmsg_nocancel",
    "XSIM_AF_RECVMSG": "xsim_raw_sys_recvmsg_nocancel",
    "XSIM_AF_FLAGS": "xsim_raw_msgflags_bsd_to_linux",
}

MACOS_HOST_CFLAGS = (
    "clang-19",
    "--target=x86_64-apple-macos11.0",
    "-std=c11",
    "-ffreestanding",
    "-fPIC",
    "-O2",
    "-Wall",
    "-Wextra",
    "-Werror",
    "-fno-stack-protector",
)

SIM_CFLAGS = (
    "clang-19",
    "--target=x86_64-apple-ios26.5-simulator",
    "-ffreestanding",
    "-O2",
    "-Wall",
    "-Wextra",
    "-Werror",
    "-fno-stack-protector",
)

LD64_LLD = "/usr/lib/llvm-19/bin/ld64.lld"


def sha256_file(path: Path) -> str:
    """Compute SHA-256 hex digest of a file."""
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def run_checked(cmd: Sequence[str | Path], *, cwd: Path | None = None) -> None:
    """Execute a subprocess command strictly."""
    argv = [str(part) for part in cmd]
    subprocess.run(argv, cwd=cwd, check=True)


def set_macho_platform(
    path: Path,
    platform: int,
    minos: int = 0x0D0000,
    sdk: int = 0x0D0000,
) -> None:
    """Rewrite LC_BUILD_VERSION / platform load commands on our Mach-O binaries."""
    data = bytearray(path.read_bytes())
    magic, cpu, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", data, 0)
    if magic != 0xFEEDFACF or cpu != 0x01000007:
        raise ValueError(f"{path} is not x86_64 Mach-O (magic={magic:#x}, cpu={cpu:#x})")

    platform_commands = {0x24, 0x25, 0x2F, 0x30, 0x32}
    kept: list[bytes] = []
    cursor = 32
    end = 32 + sizeofcmds
    if end > len(data):
        raise ValueError(f"{path} load commands extend past EOF")
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack_from("<2I", data, cursor)
        if cmdsize < 8 or cursor + cmdsize > end:
            raise ValueError(f"{path} invalid load command at {cursor}")
        if cmd not in platform_commands:
            kept.append(bytes(data[cursor : cursor + cmdsize]))
        cursor += cmdsize

    build_version = struct.pack("<6I", 0x32, 24, platform, minos, sdk, 0)
    new_cmds = b"".join(kept) + build_version
    span = max(sizeofcmds, len(new_cmds))
    if len(new_cmds) > sizeofcmds and any(data[32 + sizeofcmds : 32 + len(new_cmds)]):
        raise ValueError(f"{path} has insufficient header padding for LC_BUILD_VERSION")
    data[32 : 32 + span] = new_cmds.ljust(span, b"\x00")
    struct.pack_into("<II", data, 16, len(kept) + 1, len(new_cmds))
    path.write_bytes(data)


def rewrite_kernel_source_bindings(filename: str, src_text: str) -> str:
    """Convert raw pointer-delta expressions to direct source-bound extern symbols."""
    if filename == "anonymous_vm_forward.S":
        return ".text\n"

    before = src_text
    out = src_text

    if filename == "afunix.c":
        decls = "".join(
            f"extern void {target}(void);\n#define {key} {target}\n"
            for key, target in SOURCE_BINDING_MAP.items()
            if key.startswith("XSIM_AF_")
        )
        out = decls + out
        out = out.replace(
            "#define HELPER(name,type) ((type)((uintptr_t)&__linux_syscall + XSIM_AF_##name))",
            "#define HELPER(name,type) ((type)XSIM_AF_##name)",
        )
        return out

    if filename == "kernel_init.c":
        start_marker = "__attribute__((naked)) static void original_init"
        end_marker = "\nvoid xsim_libkernel_init"
        if start_marker in out and end_marker in out:
            start = out.index(start_marker)
            end = out.index(end_marker, start)
            decl = (
                "extern void xsim_original___libkernel_init("
                "const struct xsim_kernel_functions *, "
                "const char *const *, const char *const *, const void *);\n"
                "#define original_init xsim_original___libkernel_init\n"
            )
            out = out[:start] + decl + out[end:]

    for key, target in SOURCE_BINDING_MAP.items():
        if key.startswith("XSIM_AF_") or key == "XSIM_VOUCHER_POINTER_DELTA":
            continue
        pat = (
            r"\(\s*(?:u?intptr_t)\s*\)\s*(?:\(\s*void\s*\*\s*\)\s*)?&?__linux_syscall"
            r"\s*\+\s*(?:\(\s*intptr_t\s*\)\s*)?" + re.escape(key)
        )
        out = re.sub(pat, f"((uintptr_t)&{target})", out)

    if filename == "voucher.c":
        out = out.replace(
            "(uintptr_t)&mach_msg+XSIM_VOUCHER_POINTER_DELTA",
            "(uintptr_t)&xsim_raw__libkernel_voucher_functions",
        )

    if filename == "platform_compat.c":
        for key, target in SOURCE_BINDING_MAP.items():
            if key.startswith("XSIM_PLATFORM_"):
                out = out.replace(
                    f"((uintptr_t)&__libplatform_init + {key})",
                    f"((uintptr_t)&{target})",
                )

    used = [
        target
        for target in dict.fromkeys(SOURCE_BINDING_MAP.values())
        if re.search(r"\b" + re.escape(target) + r"\b", out)
        and not re.search(r"\b" + re.escape(target) + r"\b", before)
    ]
    if used:
        out = "\n".join(f"extern void {sym}(void);" for sym in sorted(set(used))) + "\n" + out

    for key in SOURCE_BINDING_MAP:
        if not key.startswith("XSIM_AF_") and key != "XSIM_KERNEL_INIT_CONTINUATION_DELTA":
            out = out.replace(key, "XSIM_SOURCE_BINDINGS")
    return out


def undefined_symbols(obj_paths: Iterable[Path]) -> list[str]:
    """Collect sorted unique undefined Mach-O symbols across object files."""
    syms: set[str] = set()
    for obj in obj_paths:
        out = subprocess.check_output(
            ["llvm-nm-19", "--undefined-only", "--just-symbol-name", str(obj)],
            text=True,
        )
        for line in out.splitlines():
            sym = line.strip()
            if sym:
                syms.add(sym)
    return sorted(syms)


def defined_globals(dylib: Path) -> set[str]:
    """Return exported global Mach-O symbols defined by a dylib."""
    out = subprocess.check_output(
        ["llvm-nm-19", "--defined-only", "-g", "--just-symbol-name", str(dylib)],
        text=True,
    )
    return {line.strip() for line in out.splitlines() if line.strip()}


def reexported_dylib_paths(dylib: Path) -> list[str]:
    """Return all `LC_REEXPORT_DYLIB` install paths referenced by an x86_64 Mach-O."""
    data = dylib.read_bytes()
    if len(data) < 32:
        raise ValueError(f"{dylib} truncated before Mach-O header")
    magic, cpu, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", data, 0)
    if magic != 0xFEEDFACF or cpu != 0x01000007:
        raise ValueError(f"{dylib} is not an x86_64 Mach-O (magic={magic:#x}, cpu={cpu:#x})")
    end = 32 + sizeofcmds
    if end > len(data):
        raise ValueError(f"{dylib} load commands extend past EOF")

    paths: list[str] = []
    cursor = 32
    for _ in range(ncmds):
        if cursor + 8 > end:
            raise ValueError(f"{dylib} truncated load command at {cursor}")
        cmd, cmdsize = struct.unpack_from("<2I", data, cursor)
        if cmdsize < 8 or cursor + cmdsize > end:
            raise ValueError(f"{dylib} invalid load command at {cursor}")
        if cmd == 0x8000001F and cmdsize >= 24:
            name_off = struct.unpack_from("<I", data, cursor + 8)[0]
            if name_off < 24 or name_off >= cmdsize:
                raise ValueError(f"{dylib} invalid LC_REEXPORT_DYLIB name offset {name_off}")
            raw_path = data[cursor + name_off : cursor + cmdsize].split(b"\x00", 1)[0]
            paths.append(raw_path.decode("utf-8"))
        cursor += cmdsize
    return paths


def collect_reexported_globals(dylib: Path, sysroot: Path) -> set[str]:
    """Collect global symbols defined by `dylib` and any transitive `LC_REEXPORT_DYLIB` under `sysroot`."""
    resolved_root = sysroot.resolve()
    symbols: set[str] = set()
    visited: set[Path] = set()
    stack: list[Path] = [dylib.resolve()]
    while stack:
        cur = stack.pop()
        if cur in visited:
            continue
        visited.add(cur)
        if not cur.is_file():
            continue
        symbols.update(defined_globals(cur))
        for raw_path in reexported_dylib_paths(cur):
            if raw_path.startswith("/"):
                target = (resolved_root / raw_path.lstrip("/")).resolve()
                if target not in visited and target.is_file():
                    stack.append(target)
    return symbols


def write_tapi_v4_tbd(
    path: Path,
    install_name: str,
    symbols: Sequence[str],
    target: str = "x86_64-ios-simulator",
) -> None:
    """Emit a TAPI v4 YAML .tbd stub for Mach-O linking."""
    sym_block = ", ".join(symbols)
    path.write_text(
        "--- !tapi-tbd\n"
        "tbd-version:     4\n"
        f"targets:         [ {target} ]\n"
        f"install-name:    '{install_name}'\n"
        "current-version: 1.0.0\n"
        "compatibility-version: 1.0.0\n"
        "exports:\n"
        f"  - targets:         [ {target} ]\n"
        f"    symbols:         [ {sym_block} ]\n"
        "...\n",
        encoding="utf-8",
    )


def generate_sim_tbds(obj_paths: Sequence[Path], stub_dir: Path) -> list[Path]:
    """Auto-classify undefined symbols across simulator objects into Apple TAPI stubs."""
    stub_dir.mkdir(parents=True, exist_ok=True)
    buckets: dict[str, tuple[str, list[str]]] = {
        "libSystem": ("/usr/lib/libSystem.B.dylib", []),
        "libdyld": ("/usr/lib/system/libdyld.dylib", []),
        "libxpc": ("/usr/lib/system/libxpc.dylib", []),
        "libobjc": ("/usr/lib/libobjc.A.dylib", []),
        "CoreFoundation": (
            "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation",
            [],
        ),
        "Metal": ("/System/Library/Frameworks/Metal.framework/Metal", []),
        "IOSurface": (
            "/System/Library/Frameworks/IOSurface.framework/IOSurface",
            [],
        ),
    }

    for sym in undefined_symbols(obj_paths):
        if sym.startswith("_dyld_") or sym.startswith("__dyld_"):
            buckets["libdyld"][1].append(sym)
        elif sym.startswith("_xpc_") or sym.startswith("__xpc_"):
            buckets["libxpc"][1].append(sym)
        elif (
            sym.startswith("_objc_")
            or sym.startswith("_class_")
            or sym.startswith("_object_")
            or sym.startswith("_sel_")
        ):
            buckets["libobjc"][1].append(sym)
        elif sym.startswith("_CF") or sym.startswith("_kCF"):
            buckets["CoreFoundation"][1].append(sym)
        elif sym.startswith("_MTL"):
            buckets["Metal"][1].append(sym)
        elif sym.startswith("_IOSurface"):
            buckets["IOSurface"][1].append(sym)
        else:
            buckets["libSystem"][1].append(sym)

    tbds: list[Path] = []
    for name, (install_name, syms) in buckets.items():
        if not syms:
            continue
        tbd_path = stub_dir / f"{name}.tbd"
        write_tapi_v4_tbd(tbd_path, install_name, syms)
        tbds.append(tbd_path)
    return tbds


def build_rpc_table(generator: Path, out_dir: Path) -> Path:
    """Run darlingserver generate-rpc-wrappers.py and return generated rpc.c."""
    inc_dir = out_dir / "darlingserver"
    inc_dir.mkdir(parents=True, exist_ok=True)
    rpc_c = out_dir / "rpc.c"
    run_checked(
        [
            sys.executable,
            str(generator),
            str(inc_dir / "rpc.h"),
            str(inc_dir / "rpc.internal.h"),
            str(rpc_c),
            '"darlingserver/rpc.h"',
        ]
    )
    return rpc_c


def resolve_kernel_helper_aliases(
    obj_path: Path,
    libkernel_exports: set[str],
    skip_symbols: set[str],
) -> dict[str, str]:
    """Map undefined Mach-O helpers in an object to libsystem_kernel raw/original exports."""
    aliases: dict[str, str] = {}
    for sym in undefined_symbols([obj_path]):
        if sym in skip_symbols or sym.startswith("_xsim_"):
            continue
        c_name = sym[1:] if sym.startswith("_") else sym
        raw_sym = f"_xsim_raw_{c_name}"
        orig_sym = f"_xsim_original_{c_name}"
        if raw_sym in libkernel_exports:
            aliases[c_name] = raw_sym[1:]
        elif orig_sym in libkernel_exports:
            aliases[c_name] = orig_sym[1:]
        elif sym in libkernel_exports:
            continue
        else:
            raise RuntimeError(
                f"unresolved helper {sym} in {obj_path.name}; "
                "not exported as raw/original/direct symbol in libsystem_kernel.dylib"
            )
    return aliases


def compile_aliased_source(
    *,
    source: Path,
    obj_path: Path,
    prep_flags: Sequence[str],
    compile_flags: Sequence[str],
    aliases: dict[str, str],
) -> None:
    """Preprocess with macro aliases and compile .i -> .o without changing line layout."""
    pp = obj_path.with_suffix(".i")
    alias_defs = [f"-D{k}={v}" for k, v in sorted(aliases.items())]
    run_checked(["clang-19", *prep_flags, *alias_defs, "-E", source, "-o", pp])
    run_checked(["clang-19", *compile_flags, "-x", "cpp-output", "-c", pp, "-o", obj_path])


def build_watchports_objects(
    *,
    darling_src: Path,
    darling_build: Path,
    adapters_kernel: Path,
    work_dir: Path,
    libkernel_exports: set[str],
    clang_res_inc: str,
) -> tuple[Path, Path]:
    """Patch posix_spawn.c for watchports and generate/compile watchports_rpc.c."""
    wp_dir = work_dir / "watchports"
    if wp_dir.exists():
        shutil.rmtree(wp_dir)
    wp_dir.mkdir(parents=True)

    raw_src = (
        darling_src
        / "src/external/xnu/darling/src/libsystem_kernel/emulation/src/xnu_syscall/bsd/impl/process/posix_spawn.c"
    )
    spawn_c = wp_dir / "posix_spawn.c"
    spawn_text = raw_src.read_text(encoding="utf-8").replace(
        'long __attribute__((visibility("default"))) sys_posix_spawn(',
        "long sys_posix_spawn(",
    )
    spawn_c.write_text(spawn_text, encoding="utf-8")

    patch_file = wp_dir / "darling-spawn-watchports.patch"
    shutil.copy2(adapters_kernel / "patches" / "darling-spawn-watchports.patch", patch_file)
    run_checked(
        [
            "patch",
            "--batch",
            "--fuzz=0",
            "-p1",
            "-d",
            str(wp_dir),
            "-i",
            str(patch_file),
        ]
    )

    shutil.copy2(adapters_kernel / "spawnattr.h", wp_dir / "spawnattr.h")
    shutil.copy2(adapters_kernel / "watchports.h", wp_dir / "watchports.h")

    spawn = '#include "spawnattr.h"\n' + spawn_c.read_text(encoding="utf-8")
    spawn = spawn.replace(
        "ret = LINUX_SYSCALL(__NR_socketpair, 1, 5 | 02000000, 0, gate);",
        "ret = watch_token ? LINUX_SYSCALL(__NR_socketpair, 1, 5 | 02000000, 0, gate) : 0;",
    )
    spawn = spawn.replace(
        "  close_internal(gate[1]);\n  int admitted;",
        "  if (watch_token) {\n  close_internal(gate[1]);\n  int admitted;",
    )
    spawn = spawn.replace(
        "  if (ret) goto fail;\n\nno_fork:",
        "  if (ret) goto fail;\n  }\n\nno_fork:",
    )
    spawn = spawn.replace(
        "  close_internal(gate[0]);\n\t\tif (my_pid < 0)",
        "  if (watch_token) close_internal(gate[0]);\n\t\tif (my_pid < 0)",
    )
    spawn = spawn.replace(
        "  int bound = xsim_watchports_rpc(2, watch_token, NULL, 0, my_pid, &ignored);",
        "  int bound = 0, sent = sizeof(bound);\n"
        "  if (watch_token) {\n"
        "  bound = xsim_watchports_rpc(2, watch_token, NULL, 0, my_pid, &ignored);",
    )
    spawn = spawn.replace(
        "  int sent;\n  do { sent = LINUX_SYSCALL",
        "  do { sent = LINUX_SYSCALL",
    )
    spawn = spawn.replace(
        "  close_internal(gate[1]);\n\n\t\tif (pid != NULL)",
        "  close_internal(gate[1]);\n  }\n\n\t\tif (pid != NULL)",
    )
    spawn = spawn.replace(
        "\t\tret = sys_execve((char*) path, argvp, envp);",
        "\n        if (desc && desc->attrp) {\n"
        "            const struct xsim_spawnattr_legacy* legacy = (const struct xsim_spawnattr_legacy*)desc->attrp;\n"
        "            ret = xsim_watchports_rpc(\n"
        "                6, xsim_spawnattr_metadata_flags(legacy),\n"
        "                NULL, desc->attrp->psa_apptype, legacy->darwin_role, &ignored);\n"
        "            if (ret) goto fail;\n"
        "        }\n"
        "        ret = sys_execve((char*) path, argvp, envp);\n"
        "        if (desc && desc->attrp) {\n"
        "            int cleanup = xsim_watchports_rpc(7, 0, NULL, 0, 0, &ignored);\n"
        "            if (cleanup) ret = cleanup;\n"
        "        }",
    )
    spawn = spawn.replace(
        "#define _libkernel_functions (*(_libkernel_functions_t*)"
        "((char*)__linux_syscall + XSIM_LIBKERNEL_FUNCTIONS_DELTA))",
        "extern _libkernel_functions_t xsim_raw__libkernel_functions;\n"
        "#define _libkernel_functions xsim_raw__libkernel_functions",
    )
    spawn_c.write_text(spawn, encoding="utf-8")

    dserver_src = darling_src / "src/external/darlingserver"
    gen_dir = wp_dir / "generated"
    rpc_full = build_rpc_table(dserver_src / "scripts/generate-rpc-wrappers.py", gen_dir).read_text(encoding="utf-8")
    prefix = rpc_full[: rpc_full.index("int dserver_rpc_explicit_checkin(")]
    body = rpc_full[rpc_full.index("int dserver_rpc_explicit_watchports(") :]
    renames = "#define dserver_rpc_watchports xsim_watchports_rpc\n"
    for rpc_name, xsim_base in (
        ("kqchan_mach_port_io", "xsim_kqchan"),
        ("fileport", "xsim_fileport"),
        ("workloop_sync_ipc", "xsim_workloop_sync_ipc"),
        ("workloop_sync_ipc_backend", "xsim_workloop_sync_ipc_backend"),
        ("sandbox", "xsim_sandbox"),
        ("csops_status", "xsim_csops_status"),
        ("filesystem_identity", "xsim_filesystem_identity"),
    ):
        if f"int dserver_rpc_explicit_{rpc_name}(" in rpc_full:
            if rpc_name == "kqchan_mach_port_io":
                renames += (
                    "#define dserver_rpc_kqchan_mach_port_io xsim_kqchan_io_rpc\n"
                    "#define dserver_rpc_explicit_kqchan_mach_port_io xsim_kqchan_explicit_io_rpc\n"
                )
            else:
                renames += (
                    f"#define dserver_rpc_{rpc_name} {xsim_base}_rpc\n"
                    f"#define dserver_rpc_explicit_{rpc_name} {xsim_base}_explicit_rpc\n"
                )
    rpc_c = wp_dir / "watchports_rpc.c"
    rpc_c.write_text(renames + prefix + body, encoding="utf-8")

    sdk_inc = darling_src / "Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk/usr/include"
    xnu_dir = darling_src / "src/external/xnu"
    rpc_defs = (
        xnu_dir / "darling/src/libsystem_kernel/emulation/include/linux_premigration/resources/dserver-rpc-defs.h"
    )
    elfcalls_inc = darling_src / "src/startup/mldr/elfcalls"
    startup_inc = darling_src / "src/startup"

    prep_flags = [
        "--target=x86_64-apple-macos11.0",
        "-std=gnu11",
        "-O2",
        "-fPIC",
        "-fno-stack-protector",
        "-nostdinc",
        "-D_DARWIN_C_SOURCE",
        "-DDARLING",
        "-DPLATFORM_MacOSX=1",
        "-Wno-nullability-completeness",
        "-Wno-expansion-to-defined",
        "-Wno-macro-redefined",
        "-Wno-availability",
        "-Wno-error=int-conversion",
        "-I",
        str(gen_dir),
        "-I",
        str(wp_dir),
        "-I",
        str(sdk_inc),
        "-I",
        str(xnu_dir),
        "-I",
        str(dserver_src / "include"),
        "-I",
        str(elfcalls_inc),
        "-I",
        str(startup_inc),
        "-I",
        str(darling_build / "src/startup"),
        "-isystem",
        f"{clang_res_inc}/include",
    ]
    c_flags = [
        "--target=x86_64-apple-macos11.0",
        "-O2",
        "-fPIC",
        "-fno-stack-protector",
        "-Wno-error=int-conversion",
    ]

    spawn_obj = wp_dir / "posix_spawn.o"
    run_checked(["clang-19", *prep_flags, "-O2", "-c", spawn_c, "-o", spawn_obj])
    spawn_aliases = resolve_kernel_helper_aliases(spawn_obj, libkernel_exports, set())
    if spawn_aliases:
        compile_aliased_source(
            source=spawn_c,
            obj_path=spawn_obj,
            prep_flags=prep_flags,
            compile_flags=c_flags,
            aliases=spawn_aliases,
        )

    rpc_obj = wp_dir / "watchports_rpc.o"
    rpc_prep = [*prep_flags, "-include", str(rpc_defs)]
    run_checked(["clang-19", *rpc_prep, "-O2", "-c", rpc_c, "-o", rpc_obj])
    rpc_aliases = resolve_kernel_helper_aliases(
        rpc_obj,
        libkernel_exports,
        {"_xsim_s2c_mmap"},
    )
    if rpc_aliases:
        compile_aliased_source(
            source=rpc_c,
            obj_path=rpc_obj,
            prep_flags=rpc_prep,
            compile_flags=c_flags,
            aliases=rpc_aliases,
        )
    return spawn_obj, rpc_obj


def build_kqueue_objects(
    *,
    darling_src: Path,
    darling_build: Path,
    work_dir: Path,
    clang_res_inc: str,
) -> list[Path]:
    """Compile all 17 darling-libkqueue translation units with XSIM_WORKLOOP_DATA."""
    kq_work = work_dir / "kqueue"
    kq_work.mkdir(parents=True, exist_ok=True)
    kq_src = darling_src / "src/external/libkqueue"
    xnu_dir = darling_src / "src/external/xnu"
    ext_inc = xnu_dir / "darling/src/libsystem_kernel/emulation/include/linux_premigration/ext"
    sdk_inc = darling_src / "Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk/usr/include"
    dserver_src = darling_src / "src/external/darlingserver"
    dserver_build_inc = darling_build / "src/external/darlingserver/include"

    flags = [
        "clang-19",
        "--target=x86_64-apple-macos11.0",
        "-DXSIM_WORKLOOP_DATA=1",
        "-DDARLING=1",
        "-DPLATFORM_MacOSX=1",
        "-D_DARWIN_C_SOURCE=1",
        "-D__linux__",
        "-DHAVE_SYS_EVENTFD_H",
        "-DHAVE_SYS_SIGNALFD_H",
        "-DHAVE_SYS_TIMERFD_H",
        "-D_XOPEN_SOURCE=600",
        "-std=c99",
        "-O2",
        "-fPIC",
        "-fvisibility=hidden",
        "-fno-stack-protector",
        "-nostdinc",
        "-Wno-nullability-completeness",
        "-Wno-expansion-to-defined",
        "-Wno-macro-redefined",
        "-Wno-availability",
        "-Wno-error=int-conversion",
        "-I",
        str(ext_inc),
        "-I",
        str(sdk_inc),
        "-I",
        str(xnu_dir),
        "-I",
        str(kq_src / "src/common"),
        "-I",
        str(kq_src / "src"),
        "-I",
        str(kq_src / "include"),
        "-I",
        str(dserver_src / "include"),
        "-I",
        str(dserver_build_inc),
        "-I",
        str(darling_build / "src/startup"),
        "-isystem",
        f"{clang_res_inc}/include",
        *[f"-D{name}=xsim_{name}" for name in KQUEUE_PUBLIC_SYMBOLS],
    ]

    sources = [kq_src / "src/posix/platform.c"]
    sources.extend(
        kq_src / f"src/linux/{name}.c"
        for name in (
            "platform",
            "signal",
            "timer",
            "user",
            "vnode",
            "write",
            "read",
            "proc",
            "machport",
            "fs",
        )
    )
    sources.extend(kq_src / f"src/common/{name}.c" for name in ("filter", "knote", "map", "kevent", "kqueue"))
    sources.append(kq_src / "src/darling/listenregistry.c")

    objs: list[Path] = []
    for src in sources:
        obj = kq_work / f"{src.parent.name}_{src.stem}.o"
        run_checked([*flags, "-c", src, "-o", obj])
        objs.append(obj)
    return objs


def build_section_a_kernel(
    *,
    darling_src: Path,
    darling_build: Path,
    darling_rootfs: Path,
    adapters_kernel: Path,
    out_dir: Path,
    work_dir: Path,
    clang_res_inc: str,
) -> dict[str, Path]:
    """Compile all 10 kernel Mach-O adapter dylibs (5 host + 5 sim)."""
    sysroot = darling_rootfs / "usr/libexec/darling"
    sys_lib_dir = sysroot / "usr/lib/system"
    libkernel_path = sys_lib_dir / "libsystem_kernel.dylib"
    libkernel_exports = defined_globals(libkernel_path)
    stubs_dir = darling_build / "xsim-link-stubs"
    dserver_xsim = darling_src / "src/external/darlingserver/xsim"

    sec_work = work_dir / "section-a"
    rewritten_dir = sec_work / "rewritten"
    obj_dir = sec_work / "objs"
    rewritten_dir.mkdir(parents=True, exist_ok=True)
    obj_dir.mkdir(parents=True, exist_ok=True)

    spawn_obj, watchports_rpc_obj = build_watchports_objects(
        darling_src=darling_src,
        darling_build=darling_build,
        adapters_kernel=adapters_kernel,
        work_dir=sec_work,
        libkernel_exports=libkernel_exports,
        clang_res_inc=clang_res_inc,
    )
    kqueue_objs = build_kqueue_objects(
        darling_src=darling_src,
        darling_build=darling_build,
        work_dir=sec_work,
        clang_res_inc=clang_res_inc,
    )

    extra_flags: dict[str, list[str]] = {
        "filesystem": ["-DXSIM_FILEPORT_BACKEND"],
        "spawnattr": ["-DXSIM_WATCHPORTS_ENABLED"],
        "spawn_ports": ["-DXSIM_WATCHPORTS_ENABLED"],
        "kernel_init": ["-DXSIM_KERNEL_INIT_SPAWNATTR", "-DXSIM_KERNEL_INIT_KQUEUE"],
        "workqueue": [
            "-DXSIM_WORKQUEUE_ENABLE_FEATURES",
            "-DXSIM_WORKLOOP_ENABLE_FEATURES",
            "-DXSIM_WORKQUEUE_EVENT_WAIT",
        ],
        "workloop": [
            "-DXSIM_SYNC_IPC_VALIDATION",
            "-DXSIM_SYNC_IPC_BACKEND",
            "-DXSIM_WORKLOOP_EVENT_WAIT",
            "-DXSIM_WORKLOOP_LOCAL_HANDOFF",
        ],
        "anonymous_vm": ["-mstackrealign", "-DXSIM_SANDBOX_BACKEND"],
    }

    base_c_units = (
        "mach_msg2",
        "mach_msg_aux",
        "voucher",
        "pthread_compat",
        "platform_compat",
        "filesystem",
        "afunix",
        "fileport",
        "sandbox",
        "csops_status",
        "channel",
        "kernel_init",
        "spawnattr",
        "spawn_ports",
        "workqueue",
        "ulock",
        "workloop",
        "voucher_trap",
        "bootargs",
        "bootargs_sysctl",
        "activity",
        "proc_info",
        "credentials",
        "anonymous_vm",
        "proc_info_platform_trace",
    )

    inc_flags = [
        "-DXSIM_SOURCE_BINDINGS=1",
        "-I",
        str(dserver_xsim),
        "-I",
        str(adapters_kernel),
    ]

    base_objs: list[Path] = []
    for unit in base_c_units:
        src = adapters_kernel / f"{unit}.c"
        rewritten = rewritten_dir / f"base_{unit}.c"
        rewritten.write_text(
            rewrite_kernel_source_bindings(src.name, src.read_text(encoding="utf-8")),
            encoding="utf-8",
        )
        obj = obj_dir / f"base_{unit}.o"
        run_checked(
            [
                *MACOS_HOST_CFLAGS,
                *extra_flags.get(unit, []),
                *inc_flags,
                "-c",
                rewritten,
                "-o",
                obj,
            ]
        )
        if unit == "proc_info":
            run_checked(
                [
                    "llvm-objcopy-19",
                    "--redefine-sym",
                    "_xsim_sys_proc_info=_xsim_retained_proc_info",
                    obj,
                ]
            )
        base_objs.append(obj)

    fwd_asm = rewritten_dir / "anonymous_vm_forward.S"
    fwd_asm.write_text(
        rewrite_kernel_source_bindings(
            "anonymous_vm_forward.S",
            (adapters_kernel / "anonymous_vm_forward.S").read_text(encoding="utf-8"),
        ),
        encoding="utf-8",
    )
    fwd_obj = obj_dir / "anonymous_vm_forward.o"
    run_checked(["clang-19", "--target=x86_64-apple-macos11.0", "-fPIC", "-c", fwd_asm, "-o", fwd_obj])

    all_base_objs = [*base_objs, fwd_obj, spawn_obj, watchports_rpc_obj, *kqueue_objs]

    stage_out = out_dir / "host-system"
    sim_out = out_dir / "sim-system"
    stage_out.mkdir(parents=True, exist_ok=True)
    sim_out.mkdir(parents=True, exist_ok=True)

    base_host = stage_out / "libxsim_kernel_base.dylib"
    run_checked(
        [
            LD64_LLD,
            "-dylib",
            "-arch",
            "x86_64",
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-syslibroot",
            str(sysroot),
            f"-L{stubs_dir}",
            f"-L{sys_lib_dir}",
            f"-L{sysroot / 'usr/lib'}",
            "-lsystem_kernel",
            "-ldyld",
            "-lsystem_c",
            "-lsystem_malloc",
            "-lsystem_pthread",
            "-lsystem_platform",
            "-current_version",
            "1.0",
            "-compatibility_version",
            "1.0",
            "-install_name",
            "/usr/lib/system/libxsim_kernel_base.dylib",
            "-o",
            str(base_host),
            *all_base_objs,
        ]
    )
    base_sim = sim_out / "libxsim_kernel_base.dylib"
    shutil.copy2(base_host, base_sim)
    set_macho_platform(base_sim, 7)

    # libxsim_kernel{,_sim}.dylib
    kernel_units = (
        ("filesystem", "filesystem.c", ["-DXSIM_FILESYSTEM_IDENTITY", "-DXSIM_FILEPORT_BACKEND"]),
        (
            "filesystem_identity",
            "filesystem_identity.c",
            ["-DXSIM_FILESYSTEM_IDENTITY", "-DXSIM_FILESYSTEM_IDENTITY_CACHE", "-DXSIM_FILEPORT_BACKEND"],
        ),
        (
            "filesystem_private_dispatch",
            "filesystem_private_dispatch.c",
            ["-DXSIM_FILESYSTEM_IDENTITY", "-DXSIM_FILEPORT_BACKEND"],
        ),
        ("interpose_host", "filesystem_api_interpose.c", ["-DXSIM_DISABLE_PUBLIC_INTERPOSE"]),
        ("interpose_sim", "filesystem_api_interpose.c", ["-DXSIM_SIMULATOR_PUBLIC"]),
    )
    kernel_objs: dict[str, Path] = {}
    for label, src_name, extra in kernel_units:
        src = adapters_kernel / src_name
        rewritten = rewritten_dir / f"kern_{label}.c"
        rewritten.write_text(
            rewrite_kernel_source_bindings(src.name, src.read_text(encoding="utf-8")),
            encoding="utf-8",
        )
        obj = obj_dir / f"kern_{label}.o"
        run_checked([*MACOS_HOST_CFLAGS, *extra, *inc_flags, "-c", rewritten, "-o", obj])
        kernel_objs[label] = obj

    kern_host = stage_out / "libxsim_kernel.dylib"
    run_checked(
        [
            LD64_LLD,
            "-dylib",
            "-arch",
            "x86_64",
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-syslibroot",
            str(sysroot),
            f"-L{stubs_dir}",
            f"-L{sys_lib_dir}",
            f"-L{sysroot / 'usr/lib'}",
            "-lsystem_kernel",
            "-lsystem_c",
            "-lsystem_platform",
            "-lsystem_malloc",
            "-ldyld",
            "-weak_library",
            str(base_host),
            "-reexport_library",
            str(base_host),
            "-install_name",
            "/usr/lib/system/libxsim_kernel.dylib",
            "-o",
            str(kern_host),
            str(watchports_rpc_obj),
            str(kernel_objs["filesystem"]),
            str(kernel_objs["filesystem_identity"]),
            str(kernel_objs["filesystem_private_dispatch"]),
            str(kernel_objs["interpose_host"]),
        ]
    )

    kern_sim = sim_out / "libxsim_kernel.dylib"
    run_checked(
        [
            LD64_LLD,
            "-dylib",
            "-arch",
            "x86_64",
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-syslibroot",
            str(sysroot),
            f"-L{stubs_dir}",
            f"-L{sys_lib_dir}",
            f"-L{sysroot / 'usr/lib'}",
            "-lsystem_kernel",
            "-lsystem_c",
            "-lsystem_platform",
            "-lsystem_malloc",
            "-ldyld",
            "-weak_library",
            str(base_host),
            "-reexport_library",
            str(base_host),
            "-install_name",
            "/usr/lib/system/libxsim_kernel.dylib",
            "-o",
            str(kern_sim),
            str(watchports_rpc_obj),
            str(kernel_objs["filesystem"]),
            str(kernel_objs["filesystem_identity"]),
            str(kernel_objs["filesystem_private_dispatch"]),
            str(kernel_objs["interpose_sim"]),
        ]
    )
    set_macho_platform(kern_sim, 7)

    # libxsim_process and libxsim_remap
    for short_name, src_name in (
        ("process", "process_lifecycle.c"),
        ("remap", "remap_mmap.c"),
    ):
        src = adapters_kernel / src_name
        rewritten = rewritten_dir / f"small_{src_name}"
        rewritten.write_text(
            rewrite_kernel_source_bindings(src.name, src.read_text(encoding="utf-8")),
            encoding="utf-8",
        )
        obj = obj_dir / f"small_{short_name}.o"
        run_checked([*MACOS_HOST_CFLAGS, *inc_flags, "-c", rewritten, "-o", obj])
        host_lib = stage_out / f"libxsim_{short_name}.dylib"
        run_checked(
            [
                LD64_LLD,
                "-dylib",
                "-arch",
                "x86_64",
                "-platform_version",
                "macos",
                "11.0",
                "11.0",
                "-install_name",
                f"/usr/lib/system/libxsim_{short_name}.dylib",
                f"-L{stubs_dir}",
                f"-L{sys_lib_dir}",
                f"-L{sysroot / 'usr/lib'}",
                "-lsystem_kernel",
                "-ldyld",
                "-o",
                str(host_lib),
                str(obj),
            ]
        )
        sim_lib = sim_out / f"libxsim_{short_name}.dylib"
        shutil.copy2(host_lib, sim_lib)
        set_macho_platform(sim_lib, 7)

    # libxsim_mk_timer{,_sim}.dylib
    timer_work = sec_work / "mk_timer"
    timer_work.mkdir(parents=True, exist_ok=True)
    dserver_src = darling_src / "src/external/darlingserver"
    timer_gen = timer_work / "protocol"
    rpc_text = build_rpc_table(dserver_src / "scripts/generate-rpc-wrappers.py", timer_gen).read_text(encoding="utf-8")
    prefix = rpc_text[: rpc_text.index("int dserver_rpc_explicit_checkin(")]
    body = rpc_text[rpc_text.index("int dserver_rpc_explicit_mk_timer_arm_leeway(") :]
    timer_rpc_c = timer_work / "rpc.c"
    timer_rpc_c.write_text(prefix + body, encoding="utf-8")
    timer_entry_c = timer_work / "mk_timer_arm_leeway.c"
    shutil.copy2(adapters_kernel / "mk_timer_arm_leeway.c", timer_entry_c)

    sdk_inc = darling_src / "Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk/usr/include"
    xnu_dir = darling_src / "src/external/xnu"
    rpc_defs = (
        xnu_dir / "darling/src/libsystem_kernel/emulation/include/linux_premigration/resources/dserver-rpc-defs.h"
    )
    timer_prep = [
        "--target=x86_64-apple-macos11.0",
        "-std=gnu11",
        "-O2",
        "-fPIC",
        "-fno-stack-protector",
        "-nostdinc",
        "-D_DARWIN_C_SOURCE",
        "-DDARLING",
        "-DPLATFORM_MacOSX=1",
        "-Wno-nullability-completeness",
        "-Wno-expansion-to-defined",
        "-Wno-macro-redefined",
        "-Wno-availability",
        "-Wno-error=int-conversion",
        "-I",
        str(timer_gen),
        "-I",
        str(sdk_inc),
        "-I",
        str(xnu_dir),
        "-I",
        str(dserver_src / "include"),
        "-I",
        str(darling_src / "src/startup/mldr/elfcalls"),
        "-I",
        str(darling_src / "src/startup"),
        "-I",
        str(darling_build / "src/startup"),
        "-isystem",
        f"{clang_res_inc}/include",
    ]
    timer_cflags = [
        "--target=x86_64-apple-macos11.0",
        "-O2",
        "-fPIC",
        "-fno-stack-protector",
        "-Wno-error=int-conversion",
    ]
    timer_objs: list[Path] = []
    for src, extra in ((timer_rpc_c, ["-include", str(rpc_defs)]), (timer_entry_c, [])):
        obj = timer_work / f"{src.stem}.o"
        run_checked(["clang-19", *timer_prep, *extra, "-c", src, "-o", obj])
        aliases = resolve_kernel_helper_aliases(
            obj,
            libkernel_exports,
            {"_dserver_rpc_mk_timer_arm_leeway", "_xsim_s2c_mmap"},
        )
        if aliases:
            compile_aliased_source(
                source=src,
                obj_path=obj,
                prep_flags=[*timer_prep, *extra],
                compile_flags=timer_cflags,
                aliases=aliases,
            )
        timer_objs.append(obj)

    timer_host = stage_out / "libxsim_mk_timer.dylib"
    run_checked(
        [
            LD64_LLD,
            "-dylib",
            "-arch",
            "x86_64",
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-install_name",
            "/usr/lib/system/libxsim_mk_timer.dylib",
            f"-L{stubs_dir}",
            f"-L{sys_lib_dir}",
            f"-L{sysroot / 'usr/lib'}",
            str(sys_lib_dir / "libdyld.dylib"),
            "-lsystem_kernel",
            "-o",
            str(timer_host),
            *timer_objs,
        ]
    )
    timer_sim = sim_out / "libxsim_mk_timer.dylib"
    shutil.copy2(timer_host, timer_sim)
    set_macho_platform(timer_sim, 7)

    # Install host platform-1 kernel adapters into darling-rootfs
    built: dict[str, Path] = {}
    for dylib in stage_out.glob("libxsim_*.dylib"):
        dst = sys_lib_dir / dylib.name
        shutil.copy2(dylib, dst)
        dst.chmod(0o444)
        built[f"host-system/{dylib.name}"] = dst
    for dylib in sim_out.glob("libxsim_*.dylib"):
        dylib.chmod(0o444)
        built[f"sim-system/{dylib.name}"] = dylib
    return built


def build_section_b_helpers_and_net(
    *,
    darling_rootfs: Path,
    adapters_dir: Path,
    out_dir: Path,
    work_dir: Path,
) -> dict[str, Path]:
    """Build bootstrap host helpers and Linux/Mach-O networking bridges."""
    sysroot = darling_rootfs / "usr/libexec/darling"
    adapters_kernel = adapters_dir / "kernel"
    adapters_net = adapters_dir / "networking"

    helpers_out = out_dir / "helpers"
    net_out = out_dir / "networking"
    sec_work = work_dir / "section-b"
    helpers_out.mkdir(parents=True, exist_ok=True)
    net_out.mkdir(parents=True, exist_ok=True)
    sec_work.mkdir(parents=True, exist_ok=True)

    built: dict[str, Path] = {}

    for src_stem in (
        "bootstrap_host_rendezvous",
        "bootstrap_numeric_exec",
        "bootstrap_runtime_launch",
    ):
        obj = sec_work / f"{src_stem}.o"
        run_checked(
            [
                *MACOS_HOST_CFLAGS,
                "-I",
                str(adapters_dir),
                "-I",
                str(adapters_kernel),
                "-c",
                str(adapters_kernel / f"{src_stem}.c"),
                "-o",
                str(obj),
            ]
        )
        exe = helpers_out / src_stem.replace("_", "-")
        run_checked(
            [
                LD64_LLD,
                "-arch",
                "x86_64",
                "-platform_version",
                "macos",
                "11.0",
                "11.0",
                "-syslibroot",
                str(sysroot),
                f"-L{sysroot / 'usr/lib'}",
                "-lSystem",
                str(obj),
                "-o",
                str(exe),
            ]
        )
        exe.chmod(0o755)
        built[f"helpers/{exe.name}"] = exe

    # Linux ELF mDNS bridge
    mdns_bin = net_out / "xsim_mdns_bridge"
    run_checked(
        [
            "clang-19",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-pthread",
            str(adapters_net / "xsim_mdns_bridge.c"),
            "-lresolv",
            "-o",
            str(mdns_bin),
        ]
    )
    mdns_bin.chmod(0o755)
    built["networking/xsim_mdns_bridge"] = mdns_bin

    # Mach-O platform-7 xsim_configd_host
    cfg_obj = sec_work / "xsim_configd_host.o"
    run_checked(
        [
            *SIM_CFLAGS,
            "-std=c11",
            "-c",
            str(adapters_net / "xsim_configd_host.c"),
            "-o",
            str(cfg_obj),
        ]
    )
    cfg_tbd = sec_work / "configd_libSystem.tbd"
    write_tapi_v4_tbd(cfg_tbd, "/usr/lib/libSystem.B.dylib", undefined_symbols([cfg_obj]))
    cfg_bin = net_out / "xsim_configd_host"
    run_checked(
        [
            LD64_LLD,
            "-arch",
            "x86_64",
            "-platform_version",
            "ios-simulator",
            "26.5",
            "26.5",
            "-e",
            "_main",
            "-o",
            str(cfg_bin),
            str(cfg_obj),
            str(cfg_tbd),
        ]
    )
    cfg_bin.chmod(0o755)
    built["networking/xsim_configd_host"] = cfg_bin
    return built


def build_section_c_display_and_metal(
    *,
    darling_rootfs: Path,
    adapters_dir: Path,
    out_dir: Path,
    work_dir: Path,
) -> dict[str, Path]:
    """Build host display Mach-O services/dylibs and platform-7 sim bridge dylibs."""
    sysroot = darling_rootfs / "usr/libexec/darling"
    adapters_kernel = adapters_dir / "kernel"
    adapters_display = adapters_dir / "display"

    disp_out = out_dir / "display"
    sim_out = out_dir / "sim-bridge"
    sec_work = work_dir / "section-c"
    disp_out.mkdir(parents=True, exist_ok=True)
    sim_out.mkdir(parents=True, exist_ok=True)
    sec_work.mkdir(parents=True, exist_ok=True)

    built: dict[str, Path] = {}

    def compile_host_obj(src: Path, name: str, extra: Sequence[str] = ()) -> Path:
        obj = sec_work / f"{name}.o"
        run_checked(
            [
                "clang-19",
                "--target=x86_64-apple-macos11.0",
                "-ffreestanding",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fno-stack-protector",
                "-fblocks",
                *extra,
                "-c",
                str(src),
                "-o",
                str(obj),
            ]
        )
        return obj

    base_host_link = [
        LD64_LLD,
        "-arch",
        "x86_64",
        "-platform_version",
        "macos",
        "11.0",
        "11.0",
        "-syslibroot",
        str(sysroot),
        f"-L{sysroot / 'usr/lib'}",
        f"-F{sysroot / 'System/Library/Frameworks'}",
        "-lSystem",
        "-framework",
        "Foundation",
        "-framework",
        "CoreFoundation",
    ]

    # Host dylibs
    iosurface_cpu_o = compile_host_obj(adapters_display / "iosurface_cpu.m", "iosurface_cpu")
    iosurface_dylib = disp_out / "XsimIOSurface.dylib"
    run_checked(
        [
            *base_host_link,
            "-dylib",
            "-install_name",
            "@rpath/XsimIOSurface.dylib",
            "-o",
            str(iosurface_dylib),
            str(iosurface_cpu_o),
        ]
    )
    iosurface_dylib.chmod(0o555)
    built["display/XsimIOSurface.dylib"] = iosurface_dylib

    fw_a = disp_out / "IOSurface.framework/Versions/A"
    fw_a.mkdir(parents=True, exist_ok=True)
    for rel, target in (
        ("Versions/A/IOSurface", "../../../XsimIOSurface.dylib"),
        ("IOSurface", "Versions/A/IOSurface"),
    ):
        link_path = disp_out / "IOSurface.framework" / rel
        if link_path.is_symlink() or link_path.exists():
            link_path.unlink()
        link_path.symlink_to(target)

    for dylib_name, src_path, extra_libs in (
        ("XsimLog.dylib", adapters_display / "apple_log_compat.c", []),
        ("XsimWeakMap.dylib", adapters_display / "weak_map_compat.m", []),
        ("XsimFence.dylib", adapters_display / "sfb_fence_compat.c", []),
        ("XsimUlock.dylib", adapters_display / "ulock_compat.c", []),
        (
            "XsimXPCStringWire.dylib",
            adapters_kernel / "xpc_string_wire.c",
            ["-lobjc", f"-L{sysroot / 'usr/lib/system'}", "-lxpc"],
        ),
        ("XsimXPCShmem.dylib", adapters_kernel / "xpc_shmem.c", []),
        (
            "XsimXPCShmemWire.dylib",
            adapters_kernel / "xpc_shmem_wire.c",
            ["-lobjc", f"-L{sysroot / 'usr/lib/system'}", "-lxpc"],
        ),
    ):
        obj = compile_host_obj(src_path, Path(dylib_name).stem)
        dylib = disp_out / dylib_name
        run_checked(
            [
                *base_host_link,
                "-dylib",
                "-install_name",
                f"@rpath/{dylib_name}",
                *extra_libs,
                "-o",
                str(dylib),
                str(obj),
            ]
        )
        dylib.chmod(0o555)
        built[f"display/{dylib_name}"] = dylib

    # Shared host display objects
    boot_legacy_o = compile_host_obj(adapters_display / "bootstrap_legacy.c", "disp_boot_legacy")
    boot_host_o = compile_host_obj(adapters_display / "bootstrap_host.c", "disp_boot_host")
    iosurf_exp_o = compile_host_obj(adapters_display / "iosurface_export.c", "disp_iosurf_exp")
    iosurf_exp_dyn_o = compile_host_obj(
        adapters_display / "iosurface_export.c",
        "disp_iosurf_exp_dyn",
        ("-DXSIM_DYNAMIC_ONLY", "-Wno-unused-function"),
    )

    disp_rpath = "/Volumes/SystemRoot/usr/local/libexec/xsim/display"

    # Host Mach-O executables
    for exe_name, extra_libs, objs in (
        (
            "iosurface-remote-server",
            [
                "-framework",
                "IOKit",
                f"-L{sysroot / 'usr/lib/system'}",
                "-lxpc",
                str(iosurface_dylib),
                "-rpath",
                "@executable_path",
                "-rpath",
                disp_rpath,
            ],
            [
                compile_host_obj(adapters_display / "iosurface_remote_server.c", "iosurf_remote_srv"),
                iosurf_exp_o,
                boot_legacy_o,
                boot_host_o,
            ],
        ),
        (
            "sfb-listener",
            [str(iosurface_dylib), "-rpath", "@executable_path", "-rpath", disp_rpath],
            [
                compile_host_obj(adapters_display / "sfb_listener.c", "sfb_listener"),
                iosurf_exp_o,
                boot_legacy_o,
                boot_host_o,
            ],
        ),
        (
            "indigo-input-bridge",
            [],
            [
                compile_host_obj(adapters_display / "indigo_input_bridge.c", "indigo_bridge"),
                iosurf_exp_dyn_o,
                boot_legacy_o,
                boot_host_o,
            ],
        ),
        (
            "launchctl-context",
            [],
            [
                compile_host_obj(adapters_display / "bootstrap_managed_launch.c", "boot_managed_launch"),
                boot_legacy_o,
            ],
        ),
        (
            "metal-sim-server",
            [
                f"-L{sysroot / 'usr/lib/system'}",
                "-lxpc",
                str(iosurface_dylib),
                "-rpath",
                "@executable_path",
                "-rpath",
                disp_rpath,
            ],
            [
                compile_host_obj(
                    adapters_display / "metal_sim_server.c",
                    "metal_sim_srv",
                    ("-msse4.2",),
                ),
                boot_legacy_o,
                boot_host_o,
            ],
        ),
    ):
        exe = disp_out / exe_name
        run_checked([*base_host_link, *extra_libs, "-o", str(exe), *[str(o) for o in objs]])
        exe.chmod(0o755)
        built[f"display/{exe_name}"] = exe

    # Sim bridge XsimXPCShmemSim.dylib (linked as macOS -lSystem, then tagged platform 7 26.5)
    shmem_sim_o = compile_host_obj(
        adapters_kernel / "xpc_shmem.c",
        "xpc_shmem_sim",
        ("-DXSIM_XPC_NO_PUBLIC_HOOKS", "-DXSIM_XPC_DYLD_INTERPOSE"),
    )
    shmem_interp_o = compile_host_obj(
        adapters_kernel / "xpc_shmem_interpose.c",
        "xpc_shmem_interp",
        ("-DXSIM_XPC_NO_PUBLIC_HOOKS", "-DXSIM_XPC_DYLD_INTERPOSE"),
    )
    shmem_sim_dylib = sim_out / "XsimXPCShmemSim.dylib"
    run_checked(
        [
            LD64_LLD,
            "-arch",
            "x86_64",
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-dylib",
            "-install_name",
            "@rpath/XsimXPCShmemSim.dylib",
            "-syslibroot",
            str(sysroot),
            f"-L{sysroot / 'usr/lib'}",
            "-lSystem",
            "-o",
            str(shmem_sim_dylib),
            str(shmem_sim_o),
            str(shmem_interp_o),
        ]
    )
    ver_26_5 = (26 << 16) | (5 << 8)
    set_macho_platform(shmem_sim_dylib, 7, minos=ver_26_5, sdk=ver_26_5)
    shmem_sim_dylib.chmod(0o555)
    built["sim-bridge/XsimXPCShmemSim.dylib"] = shmem_sim_dylib

    # Platform-7 native iOS Simulator bridge dylibs
    sim_boot_legacy_o = sec_work / "sim_boot_legacy.o"
    run_checked(
        [
            *SIM_CFLAGS,
            "-fblocks",
            "-c",
            str(adapters_display / "bootstrap_legacy.c"),
            "-o",
            str(sim_boot_legacy_o),
        ]
    )

    sim_tramp_o = sec_work / "sim_metal_trampoline.o"
    run_checked(
        [
            "clang-19",
            "--target=x86_64-apple-ios26.5-simulator",
            "-c",
            str(adapters_display / "metal_host_trampoline.S"),
            "-o",
            str(sim_tramp_o),
        ]
    )

    sim_targets: list[tuple[str, list[tuple[Path, str, tuple[str, ...]]], list[Path]]] = [
        (
            "XsimIOSurfaceHostSim.dylib",
            [(adapters_display / "iosurface_host_compat.c", "sim_iosurf_host", ("-fblocks",))],
            [sim_boot_legacy_o],
        ),
        (
            "XsimHIDHostSim.dylib",
            [(adapters_display / "hid_host_compat.c", "sim_hid_host", ())],
            [sim_boot_legacy_o],
        ),
        (
            "XsimRuntimeHostInitSim.dylib",
            [(adapters_display / "runtime_host_init.c", "sim_runtime_init", ())],
            [sim_boot_legacy_o],
        ),
        (
            "XsimCASoftwareSim.dylib",
            [(adapters_display / "ca_software_compat.c", "sim_ca_software", ())],
            [],
        ),
        (
            "XsimMetalHostSim.dylib",
            [(adapters_display / "metal_host_compat.c", "sim_metal_host", ("-fblocks",))],
            [sim_boot_legacy_o, sim_tramp_o],
        ),
    ]

    for dylib_name, c_units, extra_objs in sim_targets:
        objs: list[Path] = []
        for src, obj_stem, extra in c_units:
            obj = sec_work / f"{obj_stem}.o"
            run_checked([*SIM_CFLAGS, *extra, "-c", str(src), "-o", str(obj)])
            objs.append(obj)
        all_objs = [*objs, *extra_objs]
        tbds = generate_sim_tbds(all_objs, sec_work / f"stubs_{Path(dylib_name).stem}")
        dylib = sim_out / dylib_name
        run_checked(
            [
                LD64_LLD,
                "-arch",
                "x86_64",
                "-platform_version",
                "ios-simulator",
                "26.5",
                "26.5",
                "-dylib",
                "-install_name",
                f"@rpath/{dylib_name}",
                "-o",
                str(dylib),
                *[str(o) for o in all_objs],
                *[str(t) for t in tbds],
            ]
        )
        dylib.chmod(0o555)
        built[f"sim-bridge/{dylib_name}"] = dylib

    return built


def append_empty_segment_split_info(path: Path) -> None:
    """Append an empty 8-byte `LC_SEGMENT_SPLIT_INFO` load command to an x86_64 thin Mach-O."""
    data = bytearray(path.read_bytes())
    magic, cpu, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", data, 0)
    if magic != 0xFEEDFACF or cpu != 0x01000007:
        raise ValueError(f"{path} is not x86_64 thin Mach-O (magic={magic:#x}, cpu={cpu:#x})")

    cursor = 32
    end = 32 + sizeofcmds
    if end > len(data):
        raise ValueError(f"{path} load commands extend past EOF")

    linkedit_off: int | None = None
    linkedit_vmsize = 0
    linkedit_fileoff = 0
    for _ in range(ncmds):
        if cursor + 8 > end:
            raise ValueError(f"{path} truncated load command at {cursor}")
        cmd, cmdsize = struct.unpack_from("<2I", data, cursor)
        if cmdsize < 8 or cursor + cmdsize > end:
            raise ValueError(f"{path} invalid load command at {cursor}")
        if cmd == 0x1E:
            raise ValueError(f"{path} already contains LC_SEGMENT_SPLIT_INFO")
        if cmd == 0x19 and cmdsize >= 72:
            segname = data[cursor + 8 : cursor + 24].split(b"\x00", 1)[0]
            if segname == b"__LINKEDIT":
                linkedit_off = cursor
                _, linkedit_vmsize, linkedit_fileoff, _ = struct.unpack_from("<4Q", data, cursor + 24)
        cursor += cmdsize

    if linkedit_off is None:
        raise ValueError(f"{path} lacks __LINKEDIT LC_SEGMENT_64")

    new_cmds_end = 32 + sizeofcmds + 16
    if new_cmds_end > len(data) or any(data[32 + sizeofcmds : new_cmds_end]):
        raise ValueError(f"{path} lacks 16 bytes of zero header padding for LC_SEGMENT_SPLIT_INFO")

    split_off = (len(data) + 7) & ~7
    data.extend(b"\x00" * (split_off - len(data) + 8))

    new_filesize = (split_off + 8) - linkedit_fileoff
    aligned_vmsize = ((new_filesize + 4095) // 4096) * 4096
    new_vmsize = max(linkedit_vmsize, aligned_vmsize)
    struct.pack_into("<Q", data, linkedit_off + 32, new_vmsize)
    struct.pack_into("<Q", data, linkedit_off + 48, new_filesize)
    struct.pack_into("<4I", data, 32 + sizeofcmds, 0x1E, 16, split_off, 8)
    struct.pack_into("<2I", data, 16, ncmds + 1, sizeofcmds + 16)
    path.write_bytes(data)


def build_section_d_dyld_cache_tools(
    *,
    darling_src: Path,
    darling_rootfs: Path,
    adapters_kernel: Path,
    out_dir: Path,
    work_dir: Path,
    clang_res_inc: str,
) -> dict[str, Path]:
    """Build self-contained `dyld-cache-tools` (redirector, sqlite3 with serialize, stub libs)."""
    sysroot = darling_rootfs / "usr/libexec/darling"
    sdk_inc = darling_src / "Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk/usr/include"
    sys_lib_dir = sysroot / "usr/lib/system"

    tools_out = out_dir / "dyld-cache-tools"
    stubs_out = tools_out / "stub-host-libs"
    sec_work = work_dir / "section-d"
    tools_out.mkdir(parents=True, exist_ok=True)
    stubs_out.mkdir(parents=True, exist_ok=True)
    sec_work.mkdir(parents=True, exist_ok=True)

    built: dict[str, Path] = {}

    # 1. redirect_host_libs.dylib
    redir_obj = sec_work / "redirect_host_libs.o"
    run_checked(
        [
            "clang-19",
            "--target=x86_64-apple-macos11.0",
            "-std=c11",
            "-O2",
            "-fPIC",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fno-stack-protector",
            "-nostdinc",
            "-isystem",
            str(sdk_inc),
            "-isystem",
            f"{clang_res_inc}/include",
            "-c",
            str(adapters_kernel / "dyld_cache_redirect.c"),
            "-o",
            str(redir_obj),
        ]
    )
    redir_dylib = tools_out / "redirect_host_libs.dylib"
    run_checked(
        [
            LD64_LLD,
            "-arch",
            "x86_64",
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-dylib",
            "-install_name",
            "@rpath/redirect_host_libs.dylib",
            "-syslibroot",
            str(sysroot),
            f"-L{sysroot / 'usr/lib'}",
            "-lSystem",
            str(redir_obj),
            "-o",
            str(redir_dylib),
        ]
    )
    redir_dylib.chmod(0o555)
    built["dyld-cache-tools/redirect_host_libs.dylib"] = redir_dylib

    # 2. libsqlite3.0.dylib with SQLITE_ENABLE_DESERIALIZE (needed for sqlite3_serialize)
    sqlite_src_dir = darling_src / "src/external/sqlite"
    sqlite_obj = sec_work / "sqlite3.o"
    run_checked(
        [
            "clang-19",
            "--target=x86_64-apple-macos11.0",
            "-O2",
            "-fPIC",
            "-w",
            "-nostdinc",
            "-DDARLING",
            "-DDARWIN",
            "-DHAVE_CONFIG_H",
            "-DPLATFORM_MacOSX",
            "-DTARGET_OS_MAC=1",
            "-D_DARWIN_C_SOURCE",
            "-D_LIBC_NO_FEATURE_VERIFICATION",
            "-D_POSIX_C_SOURCE",
            "-D__APPLE__",
            "-D__DYNAMIC__",
            "-D__MACH__",
            "-D__DARWIN_UNIX03",
            "-DSQLITE_ENABLE_FTS5",
            "-DSQLITE_ENABLE_DESERIALIZE",
            "-Dsqlite3_EXPORTS",
            "-I",
            str(sqlite_src_dir),
            "-I",
            str(sdk_inc),
            "-isystem",
            f"{clang_res_inc}/include",
            "-c",
            str(sqlite_src_dir / "sqlite3.c"),
            "-o",
            str(sqlite_obj),
        ]
    )
    sqlite_dylib = tools_out / "libsqlite3.0.dylib"
    run_checked(
        [
            LD64_LLD,
            "-arch",
            "x86_64",
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-dylib",
            "-compatibility_version",
            "9.0.0",
            "-current_version",
            "252.0.0",
            "-install_name",
            "/usr/lib/libsqlite3.0.dylib",
            "-syslibroot",
            str(sysroot),
            f"-L{sysroot / 'usr/lib'}",
            "-lSystem",
            str(sqlite_obj),
            "-o",
            str(sqlite_dylib),
        ]
    )
    if "_sqlite3_serialize" not in defined_globals(sqlite_dylib):
        raise RuntimeError(f"{sqlite_dylib} missing required _sqlite3_serialize export")
    sqlite_dylib.chmod(0o555)
    sqlite_link = tools_out / "libsqlite3.dylib"
    sqlite_link.unlink(missing_ok=True)
    sqlite_link.symlink_to("libsqlite3.0.dylib")
    built["dyld-cache-tools/libsqlite3.0.dylib"] = sqlite_dylib

    # 3. Split-segment stub host libsystem_{kernel,platform,pthread}.dylib
    required_stub_exports: dict[str, tuple[str, ...]] = {
        "libsystem_kernel.dylib": (
            "_mach_msg2_internal",
            "_openat_authenticated_np",
            "_voucher_mach_msg_clear",
            "_os_channel_create_extended",
            "_mkfifoat",
            "_mknodat",
        ),
        "libsystem_platform.dylib": ("__platform_memcmp_zero_aligned8",),
        "libsystem_pthread.dylib": (
            "__pthread_workqueue_add_cooperativethreads",
            "_pthread_install_workgroup_functions_np",
        ),
    }
    for lib_name, cur_ver in (
        ("libsystem_kernel.dylib", "10002.1.13"),
        ("libsystem_platform.dylib", "306.0.1"),
        ("libsystem_pthread.dylib", "519.0.0"),
    ):
        export_set = collect_reexported_globals(sys_lib_dir / lib_name, sysroot)
        missing_req = [sym for sym in required_stub_exports[lib_name] if sym not in export_set]
        if missing_req:
            raise RuntimeError(f"Stub exports for {lib_name} missing required symbols: {missing_req}")
        exports = sorted(export_set)
        if not exports:
            raise RuntimeError(f"No global exports found in {sys_lib_dir / lib_name}")
        asm_lines = [".text", ".p2align 12"]
        for sym in exports:
            escaped = sym.replace("\\", "\\\\").replace('"', '\\"')
            asm_lines.append(f'.globl "{escaped}"')
            asm_lines.append(f'"{escaped}":')
            asm_lines.append("    ret")
        asm_path = sec_work / f"{lib_name}.S"
        asm_path.write_text("\n".join(asm_lines) + "\n", encoding="utf-8")
        obj_path = sec_work / f"{lib_name}.o"
        run_checked(
            [
                "clang-19",
                "--target=x86_64-apple-macos11.0",
                "-c",
                str(asm_path),
                "-o",
                str(obj_path),
            ]
        )
        stub_dylib = stubs_out / lib_name
        run_checked(
            [
                LD64_LLD,
                "-arch",
                "x86_64",
                "-platform_version",
                "macos",
                "11.0",
                "11.0",
                "-dylib",
                "-no_fixup_chains",
                "-compatibility_version",
                "1.0.0",
                "-current_version",
                cur_ver,
                "-install_name",
                f"/usr/lib/system/{lib_name}",
                "-headerpad_max_install_names",
                str(obj_path),
                "-o",
                str(stub_dylib),
            ]
        )
        append_empty_segment_split_info(stub_dylib)
        stub_dylib.chmod(0o555)
        built[f"dyld-cache-tools/stub-host-libs/{lib_name}"] = stub_dylib

    return built


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments for build_adapters.py."""
    parser = argparse.ArgumentParser(
        description="Compile StackFlip XSim kernel, display, helper, and networking adapters."
    )
    parser.add_argument("--darling-src", type=Path, required=True)
    parser.add_argument("--darling-build", type=Path, required=True)
    parser.add_argument("--darling-rootfs", type=Path, required=True)
    parser.add_argument("--adapters-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    """Build all adapters and emit adapters-manifest.json."""
    args = parse_args(argv)
    darling_src = args.darling_src.resolve()
    darling_build = args.darling_build.resolve()
    darling_rootfs = args.darling_rootfs.resolve()
    adapters_dir = args.adapters_dir.resolve()
    out_dir = args.out_dir.resolve()
    work_dir = args.work_dir.resolve()

    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    work_dir.mkdir(parents=True, exist_ok=True)

    clang_res_inc = subprocess.check_output(["clang-19", "-print-resource-dir"], text=True).strip()

    built: dict[str, Path] = {}
    built.update(
        build_section_a_kernel(
            darling_src=darling_src,
            darling_build=darling_build,
            darling_rootfs=darling_rootfs,
            adapters_kernel=adapters_dir / "kernel",
            out_dir=out_dir,
            work_dir=work_dir,
            clang_res_inc=clang_res_inc,
        )
    )
    built.update(
        build_section_b_helpers_and_net(
            darling_rootfs=darling_rootfs,
            adapters_dir=adapters_dir,
            out_dir=out_dir,
            work_dir=work_dir,
        )
    )
    built.update(
        build_section_c_display_and_metal(
            darling_rootfs=darling_rootfs,
            adapters_dir=adapters_dir,
            out_dir=out_dir,
            work_dir=work_dir,
        )
    )
    built.update(
        build_section_d_dyld_cache_tools(
            darling_src=darling_src,
            darling_rootfs=darling_rootfs,
            adapters_kernel=adapters_dir / "kernel",
            out_dir=out_dir,
            work_dir=work_dir,
            clang_res_inc=clang_res_inc,
        )
    )

    manifest = {
        "schema_version": 1,
        "artifact_count": len(built),
        "artifacts": {key: sha256_file(path) for key, path in sorted(built.items())},
    }
    manifest_path = out_dir / "adapters-manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"Built {len(built)} adapter artifacts cleanly into {out_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
