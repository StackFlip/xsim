#!/usr/bin/env python3
"""Compile StackFlip XSim adapters from source cleanly with multi-arch & provenance checks."""

from __future__ import annotations

import argparse
import hashlib
import json
import platform
import shutil
import struct
import subprocess
import sys
import tomllib
from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from pathlib import Path

LD64_LLD = shutil.which("ld64.lld-21") or "/usr/lib/llvm-21/bin/ld64.lld"

BANNED_SOURCE_SUFFIXES = frozenset({".S", ".s", ".dylib", ".so", ".o", ".a"})
BINARY_HEADER_MAGICS = (
    b"\xcf\xfa\xed\xfe",
    b"\xfe\xed\xfa\xcf",
    b"\xce\xfa\xed\xfe",
    b"\xfe\xed\xfa\xce",
    b"\xca\xfe\xba\xbe",
    b"\x7fELF",
)

MACHO_CPU_X86_64 = 0x01000007
MACHO_CPU_ARM64 = 0x0100000C
SUPPORTED_MACHO_CPUS = frozenset({MACHO_CPU_X86_64, MACHO_CPU_ARM64})

# `platform.machine()` names of the machines that build adapters.
MACHINE_ARCHES = {"x86_64": "x86_64", "aarch64": "arm64"}


@dataclass(frozen=True)
class ArchSpec:
    """Target architecture parameters for Mach-O adapters and Linux bridges."""

    name: str
    macho_arch: str
    cpu_type: int
    macos_target: str
    ios_sim_target: str
    tapi_sim_target: str
    elf_machine: int
    elf_target: str
    page_size: int
    metal_server_cflags: tuple[str, ...]

    def macos_cflags(self) -> tuple[str, ...]:
        return (
            "clang-21",
            f"--target={self.macos_target}",
            "-std=c11",
            "-ffreestanding",
            "-fPIC",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fno-stack-protector",
        )

    def sim_cflags(self) -> tuple[str, ...]:
        return (
            "clang-21",
            f"--target={self.ios_sim_target}",
            "-ffreestanding",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fno-stack-protector",
        )


ARCH_SPECS: dict[str, ArchSpec] = {
    "x86_64": ArchSpec(
        name="x86_64",
        macho_arch="x86_64",
        cpu_type=MACHO_CPU_X86_64,
        macos_target="x86_64-apple-macos11.0",
        ios_sim_target="x86_64-apple-ios26.5-simulator",
        tapi_sim_target="x86_64-ios-simulator",
        elf_machine=62,
        elf_target="x86_64-linux-gnu",
        page_size=4096,
        metal_server_cflags=("-msse4.2",),
    ),
    "arm64": ArchSpec(
        name="arm64",
        macho_arch="arm64",
        cpu_type=MACHO_CPU_ARM64,
        macos_target="arm64-apple-macos11.0",
        ios_sim_target="arm64-apple-ios26.5-simulator",
        tapi_sim_target="arm64-ios-simulator",
        elf_machine=183,
        elf_target="aarch64-linux-gnu",
        page_size=16384,
        metal_server_cflags=(),
    ),
}


def display_macho_arch(arch: ArchSpec, host_arch: ArchSpec) -> ArchSpec:
    """Return the architecture of the Darwin programs that serve the display, input and Metal of the simulator.

    They run beside the simulator, not in it, and load Apple's macOS frameworks. Those have x86_64 and arm64e slices
    only, so these programs are x86_64 wherever that runs, also next to an arm64 simulator on an x86_64 host.
    """
    return arch if arch == host_arch else ARCH_SPECS["x86_64"]


def host_elf_command(host_arch: ArchSpec) -> tuple[str, ...]:
    """Return the compiler command for Linux programs that run beside Darling on `host_arch`."""
    if ARCH_SPECS.get(MACHINE_ARCHES.get(platform.machine(), "")) == host_arch:
        return ("clang-21",)
    return ("clang-21", f"--target={host_arch.elf_target}")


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


def verify_adapter_sources(adapters_dir: Path) -> tuple[str, dict[str, str]]:
    """Enforce zero opaque Mach-O/ELF binaries or ASM shims under adapters/ and verify MANIFEST.toml."""
    manifest_path = adapters_dir / "MANIFEST.toml"
    if not manifest_path.is_file():
        raise FileNotFoundError(f"missing adapter manifest: {manifest_path}")
    manifest_sha256 = sha256_file(manifest_path)

    with manifest_path.open("rb") as handle:
        doc = tomllib.load(handle)
    if doc.get("schema_version") != 1:
        raise ValueError(f"unsupported adapters/MANIFEST.toml schema_version: {doc.get('schema_version')!r}")

    recorded: dict[str, str] = {}
    for entry in doc.get("files", []):
        rel = str(entry["path"])
        group = str(entry["group"])
        expected_sha = str(entry["sha256"])
        if not rel.startswith(f"{group}/") or ".." in Path(rel).parts:
            raise ValueError(f"invalid adapter manifest path {rel!r} for group {group!r}")
        if rel in recorded:
            raise ValueError(f"duplicate adapter manifest entry: {rel}")
        recorded[rel] = expected_sha

    on_disk: dict[str, str] = {}
    for group in ("display", "kernel", "networking"):
        group_dir = adapters_dir / group
        if not group_dir.is_dir():
            raise FileNotFoundError(f"missing adapter group directory: {group_dir}")
        for path in sorted(group_dir.rglob("*")):
            if not path.is_file():
                continue
            rel = path.relative_to(adapters_dir).as_posix()
            if path.suffix in BANNED_SOURCE_SUFFIXES:
                raise RuntimeError(f"disallowed binary or assembly artifact under adapters/: {rel}")
            with path.open("rb") as stream:
                head = stream.read(4)
            if head in BINARY_HEADER_MAGICS:
                raise RuntimeError(f"opaque binary magic {head.hex()} found in adapters/: {rel}")
            actual_sha = sha256_file(path)
            if rel not in recorded:
                raise RuntimeError(f"unlisted adapter source not pinned in MANIFEST.toml: {rel}")
            if recorded[rel] != actual_sha:
                raise RuntimeError(f"SHA-256 mismatch for {rel}: expected {recorded[rel]}, got {actual_sha}")
            on_disk[rel] = actual_sha

    missing = sorted(set(recorded) - set(on_disk))
    if missing:
        raise RuntimeError(f"MANIFEST.toml lists missing files on disk: {missing}")
    return manifest_sha256, on_disk


def set_macho_platform(
    path: Path,
    platform_id: int,
    minos: int = 0x0D0000,
    sdk: int = 0x0D0000,
    expected_cpu: int | None = None,
) -> None:
    """Rewrite LC_BUILD_VERSION / platform load commands on x86_64 or arm64 Mach-O binaries."""
    data = bytearray(path.read_bytes())
    magic, cpu, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", data, 0)
    if magic != 0xFEEDFACF or cpu not in SUPPORTED_MACHO_CPUS:
        raise ValueError(f"{path} is not a 64-bit x86_64/arm64 Mach-O (magic={magic:#x}, cpu={cpu:#x})")
    if expected_cpu is not None and cpu != expected_cpu:
        raise ValueError(f"{path} Mach-O CPU {cpu:#x} != expected {expected_cpu:#x}")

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

    build_version = struct.pack("<6I", 0x32, 24, platform_id, minos, sdk, 0)
    new_cmds = b"".join(kept) + build_version
    span = max(sizeofcmds, len(new_cmds))
    if len(new_cmds) > sizeofcmds and any(data[32 + sizeofcmds : 32 + len(new_cmds)]):
        raise ValueError(f"{path} has insufficient header padding for LC_BUILD_VERSION")
    data[32 : 32 + span] = new_cmds.ljust(span, b"\x00")
    struct.pack_into("<II", data, 16, len(kept) + 1, len(new_cmds))
    path.write_bytes(data)


def undefined_symbols(obj_paths: Iterable[Path]) -> list[str]:
    """Collect sorted unique undefined Mach-O symbols across object files."""
    syms: set[str] = set()
    for obj in obj_paths:
        out = subprocess.check_output(
            ["llvm-nm-21", "--undefined-only", "--just-symbol-name", str(obj)],
            text=True,
        )
        for line in out.splitlines():
            sym = line.strip()
            if sym:
                syms.add(sym)
    return sorted(syms)


def macho_slice(path: Path, arch: ArchSpec | None) -> bytes:
    """Return the `arch` image of a 64-bit Mach-O file, or a thin file's only image when `arch` is None."""
    data = path.read_bytes()
    if len(data) < 8:
        raise ValueError(f"{path} is not a 64-bit Mach-O or universal file")
    magic, count = struct.unpack_from(">2I", data)
    if magic == 0xCAFEBABE and arch is not None:
        if 8 + 20 * count > len(data):
            raise ValueError(f"{path} has a truncated universal header")
        rows = (struct.unpack_from(">5I", data, 8 + 20 * index) for index in range(count))
        offset, size = next(((row[2], row[3]) for row in rows if row[0] == arch.cpu_type), (0, 0))
        if offset + size > len(data):
            raise ValueError(f"{path} {arch.name} slice extends past EOF")
        data = data[offset : offset + size]
    cpus = SUPPORTED_MACHO_CPUS if arch is None else (arch.cpu_type,)
    if len(data) < 32 or data[:4] != b"\xcf\xfa\xed\xfe" or struct.unpack_from("<I", data, 4)[0] not in cpus:
        raise ValueError(f"{path} has no {arch.name if arch else 'x86_64 or arm64'} slice")
    return data


def defined_globals(dylib: Path, arch: ArchSpec) -> set[str]:
    """Return the global Mach-O symbols that the `arch` image of a dylib defines."""
    out = subprocess.check_output(
        ["llvm-nm-21", f"--arch={arch.macho_arch}", "--defined-only", "-g", "--just-symbol-name", str(dylib)],
        text=True,
    )
    return {line.strip() for line in out.splitlines() if line.strip()}


def reexported_dylib_paths(dylib: Path, arch: ArchSpec | None = None) -> list[str]:
    """Return all `LC_REEXPORT_DYLIB` install paths in the `arch` image of a dylib."""
    data = macho_slice(dylib, arch)
    ncmds, sizeofcmds = struct.unpack_from("<2I", data, 16)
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


def collect_reexported_globals(dylib: Path, sysroot: Path, arch: ArchSpec) -> set[str]:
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
        symbols.update(defined_globals(cur, arch))
        for raw_path in reexported_dylib_paths(cur, arch):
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


def generate_sim_tbds(
    obj_paths: Sequence[Path],
    stub_dir: Path,
    target: str = "x86_64-ios-simulator",
) -> list[Path]:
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
        write_tapi_v4_tbd(tbd_path, install_name, syms, target=target)
        tbds.append(tbd_path)
    return tbds


def build_section_a_kernel(
    *,
    darling_rootfs: Path,
    adapters_kernel: Path,
    out_dir: Path,
    work_dir: Path,
    arch: ArchSpec,
) -> dict[str, Path]:
    """Build thin reexport & filesystem interpose `libxsim_*.dylib` shims over M2-folded libsystem_kernel."""
    sysroot = darling_rootfs / "usr/libexec/darling"
    sys_lib_dir = sysroot / "usr/lib/system"
    libkernel_path = sys_lib_dir / "libsystem_kernel.dylib"
    if not libkernel_path.is_file():
        raise FileNotFoundError(f"missing Darling M2-folded kernel library: {libkernel_path}")

    sec_work = work_dir / "section-a"
    stage_out = sec_work / "host-system"
    sim_out = out_dir / "sim-system"
    sec_work.mkdir(parents=True, exist_ok=True)
    stage_out.mkdir(parents=True, exist_ok=True)
    sim_out.mkdir(parents=True, exist_ok=True)

    anchor_c = sec_work / "reexport_anchor.c"
    anchor_c.write_text("int xsim_reexport_anchor_v2(void) { return 2; }\n", encoding="utf-8")
    anchor_o = sec_work / "reexport_anchor.o"
    run_checked([*arch.macos_cflags(), "-c", anchor_c, "-o", anchor_o])

    base_link_flags = [
        LD64_LLD,
        "-dylib",
        "-arch",
        arch.macho_arch,
        "-platform_version",
        "macos",
        "11.0",
        "11.0",
        "-syslibroot",
        str(sysroot),
        f"-L{sys_lib_dir}",
        f"-L{sysroot / 'usr/lib'}",
    ]

    # 1. libxsim_kernel_base.dylib (reexports M2-folded /usr/lib/system/libsystem_kernel.dylib)
    base_host = stage_out / "libxsim_kernel_base.dylib"
    run_checked(
        [
            *base_link_flags,
            "-reexport_library",
            str(libkernel_path),
            "-install_name",
            "/usr/lib/system/libxsim_kernel_base.dylib",
            "-o",
            str(base_host),
            str(anchor_o),
        ]
    )
    installed_base = sys_lib_dir / "libxsim_kernel_base.dylib"
    shutil.copy2(base_host, installed_base)
    base_sim = sim_out / "libxsim_kernel_base.dylib"
    shutil.copy2(base_host, base_sim)
    set_macho_platform(base_sim, 7, expected_cpu=arch.cpu_type)

    # 2. libxsim_kernel.dylib (filesystem public interposition over M2-folded kernel exports)
    interpose_src = adapters_kernel / "filesystem_api_interpose.c"
    interpose_host_o = sec_work / "filesystem_api_interpose_host.o"
    interpose_sim_o = sec_work / "filesystem_api_interpose_sim.o"
    run_checked(
        [
            *arch.macos_cflags(),
            "-I",
            str(adapters_kernel),
            "-DXSIM_DISABLE_PUBLIC_INTERPOSE",
            "-c",
            str(interpose_src),
            "-o",
            str(interpose_host_o),
        ]
    )
    run_checked(
        [
            *arch.macos_cflags(),
            "-I",
            str(adapters_kernel),
            "-DXSIM_SIMULATOR_PUBLIC",
            "-c",
            str(interpose_src),
            "-o",
            str(interpose_sim_o),
        ]
    )

    for out_dylib, obj_path, platform_id in (
        (stage_out / "libxsim_kernel.dylib", interpose_host_o, None),
        (sim_out / "libxsim_kernel.dylib", interpose_sim_o, 7),
    ):
        run_checked(
            [
                *base_link_flags,
                "-lsystem_kernel",
                "-lsystem_c",
                "-lsystem_platform",
                "-lsystem_malloc",
                "-ldyld",
                "-weak_library",
                str(installed_base),
                "-reexport_library",
                str(installed_base),
                "-install_name",
                "/usr/lib/system/libxsim_kernel.dylib",
                "-o",
                str(out_dylib),
                str(obj_path),
            ]
        )
        if platform_id is not None:
            set_macho_platform(out_dylib, platform_id, expected_cpu=arch.cpu_type)

    # 3. Thin reexports preserving SIM_SYSTEM_LIBS surface (`mk_timer`, `process`, `remap`)
    for short_name in ("mk_timer", "process", "remap"):
        host_lib = stage_out / f"libxsim_{short_name}.dylib"
        run_checked(
            [
                *base_link_flags,
                "-reexport_library",
                str(libkernel_path),
                "-install_name",
                f"/usr/lib/system/libxsim_{short_name}.dylib",
                "-o",
                str(host_lib),
                str(anchor_o),
            ]
        )
        sim_lib = sim_out / f"libxsim_{short_name}.dylib"
        shutil.copy2(host_lib, sim_lib)
        set_macho_platform(sim_lib, 7, expected_cpu=arch.cpu_type)

    built: dict[str, Path] = {}
    for dylib in sorted(stage_out.glob("libxsim_*.dylib")):
        dst = sys_lib_dir / dylib.name
        shutil.copy2(dylib, dst)
        dst.chmod(0o555)
        built[f"host-system/{dylib.name}"] = dst
    for dylib in sorted(sim_out.glob("libxsim_*.dylib")):
        dylib.chmod(0o555)
        built[f"sim-system/{dylib.name}"] = dylib
    return built


def build_section_b_helpers_and_net(
    *,
    darling_rootfs: Path,
    adapters_dir: Path,
    out_dir: Path,
    work_dir: Path,
    arch: ArchSpec,
    host_arch: ArchSpec,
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
                *arch.macos_cflags(),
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
                arch.macho_arch,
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
            *host_elf_command(host_arch),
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
            *arch.sim_cflags(),
            "-std=c11",
            "-c",
            str(adapters_net / "xsim_configd_host.c"),
            "-o",
            str(cfg_obj),
        ]
    )
    cfg_tbd = sec_work / "configd_libSystem.tbd"
    write_tapi_v4_tbd(
        cfg_tbd,
        "/usr/lib/libSystem.B.dylib",
        undefined_symbols([cfg_obj]),
        target=arch.tapi_sim_target,
    )
    cfg_bin = net_out / "xsim_configd_host"
    run_checked(
        [
            LD64_LLD,
            "-arch",
            arch.macho_arch,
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
    arch: ArchSpec,
    host_arch: ArchSpec,
) -> dict[str, Path]:
    """Build host display Mach-O services/dylibs and platform-7 sim bridge dylibs; see display_macho_arch."""
    display_arch = display_macho_arch(arch, host_arch)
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

    def compile_host_obj(src: Path, name: str, extra: Sequence[str] = (), target_arch: ArchSpec = display_arch) -> Path:
        obj = sec_work / f"{name}.o"
        run_checked(
            [
                "clang-21",
                f"--target={target_arch.macos_target}",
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
        display_arch.macho_arch,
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
                    display_arch.metal_server_cflags,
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
        target_arch=arch,
    )
    shmem_interp_o = compile_host_obj(
        adapters_kernel / "xpc_shmem_interpose.c",
        "xpc_shmem_interp",
        ("-DXSIM_XPC_NO_PUBLIC_HOOKS", "-DXSIM_XPC_DYLD_INTERPOSE"),
        target_arch=arch,
    )
    shmem_sim_dylib = sim_out / "XsimXPCShmemSim.dylib"
    run_checked(
        [
            LD64_LLD,
            "-arch",
            arch.macho_arch,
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
    set_macho_platform(shmem_sim_dylib, 7, minos=ver_26_5, sdk=ver_26_5, expected_cpu=arch.cpu_type)
    shmem_sim_dylib.chmod(0o555)
    built["sim-bridge/XsimXPCShmemSim.dylib"] = shmem_sim_dylib

    # Platform-7 native iOS Simulator bridge dylibs (all C, zero ASM trampolines)
    sim_boot_legacy_o = sec_work / "sim_boot_legacy.o"
    run_checked(
        [
            *arch.sim_cflags(),
            "-fblocks",
            "-c",
            str(adapters_display / "bootstrap_legacy.c"),
            "-o",
            str(sim_boot_legacy_o),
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
            [sim_boot_legacy_o],
        ),
    ]

    for dylib_name, c_units, extra_objs in sim_targets:
        objs: list[Path] = []
        for src, obj_stem, extra in c_units:
            obj = sec_work / f"{obj_stem}.o"
            run_checked([*arch.sim_cflags(), *extra, "-c", str(src), "-o", str(obj)])
            objs.append(obj)
        all_objs = [*objs, *extra_objs]
        tbds = generate_sim_tbds(
            all_objs,
            sec_work / f"stubs_{Path(dylib_name).stem}",
            target=arch.tapi_sim_target,
        )
        dylib = sim_out / dylib_name
        run_checked(
            [
                LD64_LLD,
                "-arch",
                arch.macho_arch,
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
    """Append an empty 8-byte `LC_SEGMENT_SPLIT_INFO` load command to an x86_64/arm64 thin Mach-O."""
    data = bytearray(path.read_bytes())
    magic, cpu, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", data, 0)
    if magic != 0xFEEDFACF or cpu not in SUPPORTED_MACHO_CPUS:
        raise ValueError(f"{path} is not x86_64/arm64 thin Mach-O (magic={magic:#x}, cpu={cpu:#x})")
    page_align = 16384 if cpu == MACHO_CPU_ARM64 else 4096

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
    aligned_vmsize = ((new_filesize + page_align - 1) // page_align) * page_align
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
    arch: ArchSpec,
    host_arch: ArchSpec,
) -> dict[str, Path]:
    """Build self-contained `dyld-cache-tools` (redirector, sqlite3 with serialize, stub libs).

    Apple's cache builder is universal and runs on `host_arch`, so the libraries it loads are built for that. The stubs
    stand in for the host libraries that a simulator of `arch` links to.
    """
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
            "clang-21",
            f"--target={host_arch.macos_target}",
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
            host_arch.macho_arch,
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
            "clang-21",
            f"--target={host_arch.macos_target}",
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
            host_arch.macho_arch,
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
    if "_sqlite3_serialize" not in defined_globals(sqlite_dylib, host_arch):
        raise RuntimeError(f"{sqlite_dylib} missing required _sqlite3_serialize export")
    sqlite_dylib.chmod(0o555)
    sqlite_link = tools_out / "libsqlite3.dylib"
    sqlite_link.unlink(missing_ok=True)
    sqlite_link.symlink_to("libsqlite3.0.dylib")
    built["dyld-cache-tools/libsqlite3.0.dylib"] = sqlite_dylib

    # 3. Split-segment C stubs for host libsystem_{kernel,platform,pthread}.dylib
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
        export_set = collect_reexported_globals(sys_lib_dir / lib_name, sysroot, arch)
        missing_req = [sym for sym in required_stub_exports[lib_name] if sym not in export_set]
        if missing_req:
            raise RuntimeError(f"Stub exports for {lib_name} missing required symbols: {missing_req}")
        exports = sorted(export_set)
        if not exports:
            raise RuntimeError(f"No global exports found in {sys_lib_dir / lib_name}")

        c_lines: list[str] = []
        for idx, sym in enumerate(exports):
            escaped = sym.replace("\\", "\\\\").replace('"', '\\"')
            c_lines.append(f'void __xsim_stub_{idx}(void) __asm__("{escaped}");')
            c_lines.append(f"void __xsim_stub_{idx}(void) {{}}")
        stub_c_path = sec_work / f"{lib_name}.c"
        stub_c_path.write_text("\n".join(c_lines) + "\n", encoding="utf-8")
        obj_path = sec_work / f"{lib_name}.o"
        run_checked(
            [
                "clang-21",
                f"--target={arch.macos_target}",
                "-O2",
                "-ffreestanding",
                "-fno-stack-protector",
                "-c",
                str(stub_c_path),
                "-o",
                str(obj_path),
            ]
        )
        stub_dylib = stubs_out / lib_name
        run_checked(
            [
                LD64_LLD,
                "-arch",
                arch.macho_arch,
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


def validate_elf_header(path: Path, header: bytes, arch_name: str, expected_machine: int) -> int:
    """Check ELF magic, class, byte order and target machine before staging."""
    if len(header) < 20 or header[:6] != b"\x7fELF\x02\x01":
        raise RuntimeError(f"expected 64-bit little-endian ELF: {path}")
    e_machine = struct.unpack_from("<H", header, 18)[0]
    if e_machine != expected_machine:
        raise RuntimeError(f"ELF {path} built for e_machine={e_machine}, expected {expected_machine} ({arch_name})")
    return e_machine


def artifact_macho_arch(key: str, arch: ArchSpec, host_arch: ArchSpec) -> ArchSpec:
    """Return the Mach-O architecture of the built artifact `key`.

    See display_macho_arch and build_section_d_dyld_cache_tools.
    """
    if key.startswith("display/"):
        return display_macho_arch(arch, host_arch)
    host_tools = ("dyld-cache-tools/redirect_host_libs.dylib", "dyld-cache-tools/libsqlite3.0.dylib")
    return host_arch if key in host_tools else arch


def inspect_built_artifact(path: Path, arch: ArchSpec, host_arch: ArchSpec | None = None) -> dict[str, object]:
    """Verify the metadata of a compiled output: Mach-O files are for `arch`, ELF files for `host_arch`."""
    host_arch = host_arch or arch
    with path.open("rb") as handle:
        header = handle.read(24)
    if header[:4] == b"\x7fELF":
        e_machine = validate_elf_header(path, header, host_arch.name, host_arch.elf_machine)
        fmt = "elf_x86_64" if e_machine == 62 else "elf_aarch64"
    elif len(header) < 20:
        raise ValueError(f"built artifact too short: {path}")
    elif struct.unpack_from("<I", header, 0)[0] == 0xFEEDFACF:
        cpu = struct.unpack_from("<I", header, 4)[0]
        if cpu != arch.cpu_type:
            raise RuntimeError(f"Mach-O {path} built for CPU {cpu:#x}, expected {arch.cpu_type:#x} ({arch.name})")
        fmt = f"macho_{arch.name}"
    else:
        raise RuntimeError(f"built artifact has unexpected binary magic {header[:4].hex()}: {path}")
    return {
        "sha256": sha256_file(path),
        "format": fmt,
        "optimization": "-O2",
        "source_built": True,
    }


def compile_smoke_adapters(*, adapters_dir: Path, work_dir: Path, arch: ArchSpec) -> int:
    """Compile target-independent adapter sources at -O2 without requiring a Darling rootfs."""
    smoke_dir = work_dir / f"smoke-{arch.name}"
    if smoke_dir.exists():
        shutil.rmtree(smoke_dir)
    smoke_dir.mkdir(parents=True, exist_ok=True)
    adapters_display = adapters_dir / "display"
    adapters_kernel = adapters_dir / "kernel"
    adapters_net = adapters_dir / "networking"

    sim_units: tuple[tuple[Path, tuple[str, ...]], ...] = (
        (adapters_display / "metal_host_compat.c", ("-fblocks",)),
        (adapters_display / "iosurface_host_compat.c", ("-fblocks",)),
        (adapters_display / "ca_software_compat.c", ()),
        (adapters_display / "hid_host_compat.c", ()),
        (adapters_display / "runtime_host_init.c", ()),
        (adapters_display / "bootstrap_legacy.c", ("-fblocks",)),
        (adapters_display / "ulock_compat.c", ()),
        (adapters_display / "apple_log_compat.c", ()),
        (adapters_display / "sfb_fence_compat.c", ()),
        (adapters_display / "xsim_diag_stderr.c", ()),
        (adapters_display / "screen_client_sim.m", ("-fblocks", "-fno-objc-arc")),
        (adapters_display / "input_client_sim.m", ("-fblocks", "-fno-objc-arc")),
        (adapters_display / "spawn_stdio_sim.c", ()),
        (adapters_display / "audio_host_sim.c", ()),
        (adapters_display / "a11y_host_sim.c", ("-std=c11", "-fPIC")),
        (adapters_net / "xsim_configd_host.c", ("-std=c11",)),
    )
    host_units: tuple[tuple[Path, tuple[str, ...]], ...] = (
        (adapters_display / "bootstrap_host.c", ()),
        (adapters_display / "bootstrap_managed_launch.c", ()),
        (adapters_display / "iosurface_export.c", ()),
        (adapters_display / "iosurface_remote_server.c", ("-fblocks",)),
        (adapters_display / "sfb_listener.c", ()),
        (adapters_display / "screen_server.c", ()),
        (adapters_display / "indigo_input_bridge.c", ()),
        (adapters_display / "metal_sim_server.c", arch.metal_server_cflags),
        (adapters_display / "iosurface_cpu.m", ("-fblocks",)),
        (adapters_display / "weak_map_compat.m", ("-fblocks",)),
        (adapters_kernel / "xpc_shmem.c", ()),
        (adapters_kernel / "xpc_shmem_wire.c", ()),
        (adapters_kernel / "xpc_shmem_interpose.c", ()),
        (adapters_kernel / "xpc_string_wire.c", ()),
        (adapters_kernel / "bootstrap_host_rendezvous.c", ()),
        (adapters_kernel / "bootstrap_numeric_exec.c", ()),
        (adapters_kernel / "bootstrap_runtime_launch.c", ()),
        (adapters_kernel / "bootstrap_spawn.c", ()),
        (adapters_kernel / "filesystem_enumeration_bridge.c", ()),
        (adapters_kernel / "sim_kernel_init.c", ()),
        (adapters_kernel / "filesystem_api_interpose.c", ("-DXSIM_SIMULATOR_PUBLIC",)),
    )
    compiled = 0
    for src, extra in sim_units:
        obj = smoke_dir / f"sim_{src.stem}.o"
        run_checked([*arch.sim_cflags(), *extra, "-c", str(src), "-o", str(obj)])
        compiled += 1
    for src, extra in host_units:
        obj = smoke_dir / f"host_{src.stem}.o"
        run_checked(
            [
                *arch.macos_cflags(),
                "-fblocks",
                "-I",
                str(adapters_dir),
                "-I",
                str(adapters_display),
                "-I",
                str(adapters_kernel),
                *extra,
                "-c",
                str(src),
                "-o",
                str(obj),
            ]
        )
        compiled += 1
    return compiled


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments for build_adapters.py."""
    parser = argparse.ArgumentParser(
        description="Compile StackFlip XSim kernel, display, helper, and networking adapters.",
    )
    parser.add_argument(
        "--arch",
        choices=tuple(ARCH_SPECS),
        default="x86_64",
        help="Target Mach-O/adapter architecture (default: x86_64).",
    )
    parser.add_argument(
        "--host-arch",
        choices=tuple(ARCH_SPECS),
        default=None,
        help="Architecture of the Linux programs that run beside Darling (default: --arch).",
    )
    parser.add_argument("--darling-src", type=Path, default=None)
    parser.add_argument("--darling-build", type=Path, default=None)
    parser.add_argument("--darling-rootfs", type=Path, default=None)
    parser.add_argument("--adapters-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, default=None)
    parser.add_argument("--work-dir", type=Path, default=None)
    parser.add_argument(
        "--verify-sources-only",
        action="store_true",
        help="Only verify adapters/MANIFEST.toml & zero opaque binaries/ASM shims.",
    )
    parser.add_argument(
        "--compile-smoke-only",
        action="store_true",
        help="Verify adapter sources and compile all standalone units at -O2 for --arch.",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    """Build all adapters and emit adapters-manifest.json and xsim-provenance.json."""
    args = parse_args(argv)
    arch = ARCH_SPECS[args.arch]
    host_arch = ARCH_SPECS[args.host_arch or args.arch]
    adapters_dir = args.adapters_dir.resolve()
    manifest_sha256, source_hashes = verify_adapter_sources(adapters_dir)

    if args.verify_sources_only:
        print(f"Verified {len(source_hashes)} source-only adapters cleanly (manifest sha256={manifest_sha256[:12]})")
        return 0

    if args.compile_smoke_only:
        if args.work_dir is None:
            raise ValueError("--work-dir is required with --compile-smoke-only")
        count = compile_smoke_adapters(adapters_dir=adapters_dir, work_dir=args.work_dir.resolve(), arch=arch)
        print(f"Compiled {count} adapter translation units at -O2 for {arch.name}")
        return 0

    for flag, val in (
        ("--darling-src", args.darling_src),
        ("--darling-rootfs", args.darling_rootfs),
        ("--out-dir", args.out_dir),
        ("--work-dir", args.work_dir),
    ):
        if val is None:
            raise ValueError(f"{flag} is required for full adapter build")

    assert args.darling_src is not None
    assert args.darling_rootfs is not None
    assert args.out_dir is not None
    assert args.work_dir is not None

    darling_src = args.darling_src.resolve()
    darling_rootfs = args.darling_rootfs.resolve()
    out_dir = args.out_dir.resolve()
    work_dir = args.work_dir.resolve()

    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    work_dir.mkdir(parents=True, exist_ok=True)

    clang_res_inc = subprocess.check_output(["clang-21", "-print-resource-dir"], text=True).strip()

    built: dict[str, Path] = {}
    built.update(
        build_section_a_kernel(
            darling_rootfs=darling_rootfs,
            adapters_kernel=adapters_dir / "kernel",
            out_dir=out_dir,
            work_dir=work_dir,
            arch=arch,
        )
    )
    built.update(
        build_section_b_helpers_and_net(
            darling_rootfs=darling_rootfs,
            adapters_dir=adapters_dir,
            out_dir=out_dir,
            work_dir=work_dir,
            arch=arch,
            host_arch=host_arch,
        )
    )
    built.update(
        build_section_c_display_and_metal(
            darling_rootfs=darling_rootfs,
            adapters_dir=adapters_dir,
            out_dir=out_dir,
            work_dir=work_dir,
            arch=arch,
            host_arch=host_arch,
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
            arch=arch,
            host_arch=host_arch,
        )
    )

    provenance_artifacts = {
        key: inspect_built_artifact(path, artifact_macho_arch(key, arch, host_arch), host_arch)
        for key, path in sorted(built.items())
    }
    manifest = {
        "schema_version": 1,
        "arch": arch.name,
        "host_arch": host_arch.name,
        "artifact_count": len(built),
        "artifacts": {key: str(val["sha256"]) for key, val in provenance_artifacts.items()},
    }
    (out_dir / "adapters-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    provenance = {
        "schema_version": 1,
        "arch": arch.name,
        "host_arch": host_arch.name,
        "host_machine": platform.machine(),
        "macho_cpu_type": f"{arch.cpu_type:#x}",
        "optimization": "-O2",
        "opaque_binaries_rejected": True,
        "adapters_manifest_sha256": manifest_sha256,
        "adapter_sources": source_hashes,
        "built_artifacts": provenance_artifacts,
    }
    (out_dir / "xsim-provenance.json").write_text(json.dumps(provenance, indent=2) + "\n", encoding="utf-8")
    print(f"Built {len(built)} {arch.name} source-provenance adapter artifacts cleanly into {out_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
