#!/usr/bin/env python3
"""Clean OCI builder and runtime image orchestrator for StackFlip XSim."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import stat
import struct
import subprocess
import sys
import tomllib
from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import TypedDict

import build_adapters

DEFAULT_MIN_FREE_GIB = 20
DEFAULT_BUILDER_TAG = "xsim-builder:24.04-llvm21"
CROSS_BUILDER_TAG = "xsim-builder-arm64-cross:24.04-llvm21"
CROSS_TOOLCHAIN = "/opt/xsim/aarch64-linux-gnu.cmake"
DEFAULT_RUNTIME_TAG = "localhost/xsim-runtime:v1-dev"
ARCH_TARGETARCH = {"x86_64": "amd64", "arm64": "arm64"}
ARCH_ELF_MACHINE = {"x86_64": 62, "arm64": 183}
ARCH_PLATFORMS = {
    "x86_64": "linux/amd64",
    "arm64": "linux/arm64",
}
DEFAULT_INSTALL_COMPONENTS = (
    "core",
    "core_native",
    "system",
    "cli",
    "cli_gui_common",
    "iokitd",
    "gui",
    "iosurface",
)

# Only these are needed to build FEXCore as a library.
FEX_SUBMODULES = (
    "External/fmt",
    "External/range-v3",
    "External/unordered_dense",
    "External/xxhash",
    "Source/Common/cpp-optparse",
)

OCI_DIR = Path(__file__).resolve().parent
REPO_ROOT = OCI_DIR.parent
sys.path.insert(0, str(REPO_ROOT))
from runtime import preparation_assets, prepare_runtime  # noqa: E402

DEFAULT_PINS_PATH = REPO_ROOT / "pins" / "forks.toml"
ADAPTERS_DIR = REPO_ROOT / "adapters"
BUILD_ADAPTERS_SCRIPT = OCI_DIR / "build_adapters.py"
CONFIGD_SOURCE = ADAPTERS_DIR / "networking" / "xsim_configd_host.c"


class PruneDenylist(TypedDict):
    schema_version: int
    directories: tuple[str, ...]
    files: tuple[str, ...]
    suffixes: tuple[str, ...]


DARLING_ROOTFS_PRUNE_DENYLIST: PruneDenylist = {
    "schema_version": 1,
    "directories": (
        "usr/share/man",
        "usr/share/doc",
        "usr/share/info",
        "Library/Documentation",
        "usr/share/dict",
        "usr/share/file",
        "usr/share/groff",
        "usr/share/zsh",
        # Character set tables for the host side's iconv; programs in the simulator use the runtime's.
        "usr/share/i18n",
        # Swift for macOS programs. Only the simulator runs Swift, with the runtime's own libraries.
        "usr/lib/swift",
        "Applications",
    ),
    "files": (
        "usr/bin/dig",
        "usr/bin/delv",
        "usr/bin/nslookup",
        "usr/bin/host",
        "usr/bin/nsupdate",
        "usr/sbin/ddns-confgen",
        "usr/sbin/tsig-keygen",
        "bin/zsh",
        "usr/bin/groff",
        "usr/bin/troff",
        "usr/bin/nroff",
        "usr/bin/groffer",
        "usr/bin/eqn",
        "usr/bin/neqn",
        "usr/bin/pic",
        "usr/bin/tbl",
        "usr/bin/refer",
        "usr/bin/soelim",
        "usr/bin/grodvi",
        "usr/bin/grolbp",
        "usr/bin/grolj4",
        "usr/bin/grops",
        "usr/bin/grotty",
        "usr/bin/pre-grohtml",
        "usr/bin/post-grohtml",
        "usr/bin/afmtodit",
        "usr/bin/hpftodit",
        "usr/bin/tfmtodit",
        "usr/bin/indxbib",
        "usr/bin/lkbib",
        "usr/bin/lookbib",
        "usr/bin/pfbtops",
        # It needs the host's Avahi, and its job replaces the socket that the boot links to the host bridge.
        "System/Library/LaunchDaemons/com.apple.mDNSResponder.plist",
        "usr/sbin/mDNSResponder",
    ),
    "suffixes": (".a", ".h"),
}

# Simulator services open these at their macOS path, without the root directory of the simulator.
HOST_FRAMEWORKS_FROM_RUNTIME = (
    # axassetsd lists the speech voices below its `TTSResources`.
    "TextToSpeechMauiSupport.framework",
)


@dataclass(frozen=True)
class ForkPin:
    """Single pinned repository entry from pins/forks.toml."""

    name: str
    repo: str
    branch: str
    tag: str
    commit: str


def load_fork_pins(pins_path: Path = DEFAULT_PINS_PATH) -> tuple[str, list[ForkPin]]:
    """Parse milestone and fork pins from pins/forks.toml."""
    with pins_path.open("rb") as handle:
        data = tomllib.load(handle)

    milestone = str(data["milestone"])
    raw_forks = data.get("forks", [])
    pins: list[ForkPin] = []
    for entry in raw_forks:
        pins.append(
            ForkPin(
                name=str(entry["name"]),
                repo=str(entry["repo"]),
                branch=str(entry["branch"]),
                tag=str(entry["tag"]),
                commit=str(entry["commit"]),
            )
        )
    if not pins:
        raise ValueError(f"no fork pins found in {pins_path}")
    return milestone, pins


def nearest_existing_anchor(path: Path) -> Path:
    """Find the closest existing ancestor directory for disk usage checks."""
    candidate = path.resolve()
    while not candidate.exists():
        parent = candidate.parent
        if parent == candidate:
            break
        candidate = parent
    return candidate


def check_disk_floor(target_dir: Path, min_free_gib: int) -> int:
    """Verify at least min_free_gib GiB are available on target_dir's filesystem."""
    if min_free_gib < 1:
        raise ValueError(f"min_free_gib must be >= 1, got {min_free_gib}")
    anchor = nearest_existing_anchor(target_dir)
    free_bytes = shutil.disk_usage(anchor).free
    min_bytes = min_free_gib * (1024**3)
    if free_bytes < min_bytes:
        free_gib = free_bytes / (1024**3)
        raise RuntimeError(
            f"insufficient disk space at {anchor}: {free_gib:.2f} GiB free < {min_free_gib} GiB required"
        )
    return free_bytes


def run_checked(
    cmd: Sequence[str],
    *,
    capture: bool = False,
    cwd: Path | None = None,
) -> subprocess.CompletedProcess[str]:
    """Execute a subprocess command and raise on non-zero exit."""
    return subprocess.run(
        list(cmd),
        cwd=cwd,
        check=True,
        text=True,
        capture_output=capture,
    )


def verify_forks(
    forks_dir: Path,
    pins: Iterable[ForkPin],
) -> dict[str, str]:
    """Verify every pinned fork exists, is clean, and matches its exact commit."""
    resolved: dict[str, str] = {}
    for pin in pins:
        fork_path = forks_dir / pin.name
        if not fork_path.is_dir():
            raise FileNotFoundError(f"missing fork directory {fork_path} for pin {pin.name}")
        head_proc = run_checked(
            ["git", "-C", str(fork_path), "rev-parse", "HEAD"],
            capture=True,
        )
        head = head_proc.stdout.strip()
        if head != pin.commit:
            raise RuntimeError(f"fork {pin.name} at {fork_path} has HEAD {head}, expected {pin.commit}")
        status_proc = run_checked(
            ["git", "-C", str(fork_path), "status", "--porcelain"],
            capture=True,
        )
        if status_proc.stdout.strip():
            raise RuntimeError(f"fork {pin.name} at {fork_path} has uncommitted changes:\n{status_proc.stdout}")
        resolved[pin.name] = head
    return resolved


def sha256_file(path: Path) -> str:
    """Compute hex SHA-256 of a file using streaming reads."""
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def ensure_builder_image(
    engine: str,
    builder_tag: str,
    builder_file: Path,
    *,
    platform_name: str | None = None,
    arch: str = "x86_64",
) -> None:
    """Ensure the Ubuntu 24.04 Darling + LLVM-21 builder image is present."""
    probe = subprocess.run(
        [engine, "image", "inspect", builder_tag],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if probe.returncode == 0 and platform_name is None:
        return

    cmd = [
        engine,
        "build",
        "--network=host",
        "--build-arg",
        f"TARGETARCH={ARCH_TARGETARCH[arch]}",
    ]
    if platform_name is not None:
        cmd.extend(["--platform", platform_name])
    cmd.extend(
        [
            "-f",
            str(builder_file),
            "-t",
            builder_tag,
            str(builder_file.parent),
        ]
    )
    run_checked(cmd)


def ensure_cross_builder_image(engine: str, builder_tag: str) -> None:
    """Add the ARM64 development packages to the native builder image."""
    run_checked(
        [
            engine,
            "build",
            "--network=host",
            "--build-arg",
            f"BUILDER_IMAGE={builder_tag}",
            "-f",
            str(OCI_DIR / "Builder.arm64-cross.Containerfile"),
            "-t",
            CROSS_BUILDER_TAG,
            str(OCI_DIR),
        ]
    )


def fex_build_steps(toolchain: str) -> str:
    """Return the script that builds FEXCore, which Darling's loader links to run x86_64 code on ARM64."""
    prefix = f"CMAKE_TOOLCHAIN_FILE={toolchain} " if toolchain else ""
    return f"""echo "Building FEXCore..."
{prefix}CC=clang-21 CXX=clang++-21 JOBS="${{JOBS}}" \\
    bash /src/darling/tests/mldr/build-fex-for-shim.sh /src/fex /work/build-fex

"""


def render_in_container_build_script(
    jobs: int,
    install_components: Sequence[str] = DEFAULT_INSTALL_COMPONENTS,
    arch: str = "x86_64",
    *,
    cross: bool = False,
    simulator_arch: str | None = None,
) -> str:
    """Generate the offline in-container shell script compiling all artifacts at -O2.

    `arch` is that of the Linux programs. For another `simulator_arch` Darling gets a translator and both slices.
    """
    simulator_arch = simulator_arch or arch
    for name in (arch, simulator_arch):
        if name not in ARCH_PLATFORMS:
            raise ValueError(f"unsupported target arch: {name!r}")
    if cross and arch != "arm64":
        raise ValueError(f"cross builds support arm64 only, not {arch!r}")
    setup = toolchain = darling_target = translator = ""
    slices = arch if simulator_arch == arch else f"{arch};{simulator_arch}"
    if cross:
        # Without this pkg-config reports the build machine's libraries.
        setup = "export PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig\n"
        # Keep the time of the build out of __DATE__, __TIME__ and the debug map that ld64 writes.
        setup += "export SOURCE_DATE_EPOCH=0 ZERO_AR_DATE=1\n"
        toolchain = f" \\\n    -DCMAKE_TOOLCHAIN_FILE={CROSS_TOOLCHAIN}"
        # The image has no Metal.framework. Detection would link QuartzCore to it if it found Vulkan and LLVM.
        darling_target = f' \\\n    "-DDARLING_ARCHS={slices}" \\\n    -DENABLE_METAL=OFF'
        # Darling sets this before project(), which drops it again in a new build folder only. Its libraries would
        # then name folders of this build.
        darling_target += " \\\n    -DCMAKE_SKIP_RPATH=ON"
    elif simulator_arch != arch:
        darling_target = f' \\\n    "-DDARLING_ARCHS={slices}"'
    if (arch, simulator_arch) == ("x86_64", "arm64"):
        darling_target += " \\\n    -DWITH_DYNARMIC=ON \\\n    -DDYNARMIC_USE_BUNDLED_EXTERNALS=ON"
    elif (arch, simulator_arch) == ("arm64", "x86_64"):
        translator = fex_build_steps(CROSS_TOOLCHAIN if cross else "")
        fmt = "/work/build-fex/fmt-prefix/lib/libfmt.so", "/work/build-fex/fmt-static/libfmt.a"
        options = ("DARLING_EMU_GUESTS=x86_64", "WITH_FEXCORE=ON", "FEXCORE_SOURCE_DIR=/src/fex")
        options += ("FEXCORE_BUILD_DIR=/work/build-fex",)
        options += (f"FEXCORE_FMT_LIBRARY={fmt[0]}", f"FEXCORE_FMT_STATIC_LIBRARY={fmt[1]}")
        # FEX also builds the xxhash it was compiled against, as position-independent code; the image has no other.
        xxhash = "/work/build-fex/External/xxhash/cmake_unofficial/libxxhash.a"
        options += (f"FEXCORE_XXHASH_LIBRARY={xxhash}", f"FEXCORE_XXHASH_STATIC_LIBRARY={xxhash}")
        darling_target += "".join(f" \\\n    -D{option}" for option in options)
    comp_list = " ".join(install_components)
    sys_proc = "aarch64" if arch == "arm64" else "x86_64"
    return f"""#!/usr/bin/env bash
set -euo pipefail

JOBS={jobs}
{setup}rm -rf /out/apfs-fuse /out/xsim_configd_host /out/xsim-adapters /out/darling-rootfs /out/darling
mkdir -p /out/darling-rootfs /work/build-apfs /work/build-darling /work/build-adapters

echo "[1/3] Building apfs-fuse (-O2)..."
cmake -G Ninja -S /src/apfs-fuse -B /work/build-apfs \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_C_COMPILER=clang-21 \
    -DCMAKE_CXX_COMPILER=clang++-21 \
    -DUSE_FUSE3=ON{toolchain}
cmake --build /work/build-apfs --target apfs-fuse -j "${{JOBS}}"
install -m 0755 /work/build-apfs/apfs-fuse /out/apfs-fuse

{translator}echo "[2/3] Building Darling core + cli;gui;gui_stubs + darlingserver + mldr (Release -O2, {arch})..."
env -u CFLAGS -u CXXFLAGS -u CPPFLAGS -u LDFLAGS \
    cmake -G "Unix Makefiles" -S /src/darling -B /work/build-darling \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_C_COMPILER=clang-21 \
    -DCMAKE_CXX_COMPILER=clang++-21 \
    -DCMAKE_ASM_COMPILER=clang-21 \
    -DLLVM_DIR=/usr/lib/llvm-21/lib/cmake/llvm \
    -DCMAKE_SYSTEM_PROCESSOR={sys_proc} \
    -DCMAKE_INSTALL_PREFIX=/usr \
    -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DDEBIAN_PACKAGING=ON \
    -DJSC_UNIFIED_BUILD=ON \
    "-DCOMPONENTS=cli;gui;gui_stubs" \
    -DTARGET_i386=OFF \
    -DCMAKE_EXPORT_COMPILE_COMMANDS=ON{toolchain}{darling_target}

for fm in \
    /work/build-darling/src/external/darlingserver/duct-tape/CMakeFiles/darlingserver_duct_tape.dir/flags.make \
    /work/build-darling/src/libsimple-linux/CMakeFiles/libsimple_darlingserver.dir/flags.make \
    /work/build-darling/src/startup/mldr/CMakeFiles/mldr.dir/flags.make \
    /work/build-darling/src/external/xnu/darling/src/libsystem_kernel/emulation/CMakeFiles/emulation.dir/flags.make \
    /work/build-darling/src/external/libkqueue/CMakeFiles/kqueue.dir/flags.make \
    /work/build-darling/src/external/libdispatch/CMakeFiles/libdispatch_shared_obj.dir/flags.make \
    /work/build-darling/src/external/libxpc/CMakeFiles/xpc.dir/flags.make \
    /work/build-darling/src/external/libc/CMakeFiles/system_c.dir/flags.make \
    /work/build-darling/src/external/libmalloc/CMakeFiles/system_malloc.dir/flags.make; do
    last_opt="$(grep -E '^C_FLAGS =' "${{fm}}" | grep -oE -- '-O[0-9s]+' | tail -n1 || true)"
    [ "${{last_opt}}" = "-O2" ] || {{ echo "Final opt flag is not -O2 in ${{fm}} (got ${{last_opt}})" >&2; exit 1; }}
done
if grep -q -- '-O2' /work/build-darling/src/external/libunwind/CMakeFiles/unwind_static.dir/flags.make; then
    echo "Unexpected -O2 in unwind_static flags.make" >&2
    exit 1
fi

cmake --build /work/build-darling -j "${{JOBS}}"

for comp in {comp_list}; do
    echo "Installing Darling component: ${{comp}}"
    DESTDIR=/out/darling-rootfs cmake --install /work/build-darling --component "${{comp}}"
done

echo "[3/3] Building StackFlip kernel, display, helper, and networking adapters ({simulator_arch}, -O2)..."
python3 /work/build_adapters.py \
    --arch {simulator_arch} \
    --host-arch {arch} \
    --darling-src /src/darling \
    --darling-build /work/build-darling \
    --darling-rootfs /out/darling-rootfs \
    --adapters-dir /src/adapters \
    --out-dir /out/xsim-adapters \
    --work-dir /work/build-adapters

if [ "$(id -u)" = "0" ] && [ -n "${{OUT_UID:-}}" ] && [ -n "${{OUT_GID:-}}" ]; then
    chown -R "${{OUT_UID}}:${{OUT_GID}}" /out /work/build-darling
fi
"""


def verify_apfs_fuse_submodule(forks_dir: Path) -> None:
    """Verify apfs-fuse 3rdparty/lzfse submodule is initialized before building."""
    lzfse_header = forks_dir / "apfs-fuse" / "3rdparty" / "lzfse" / "src" / "lzfse.h"
    if not lzfse_header.is_file():
        raise FileNotFoundError(
            f"missing {lzfse_header}; run `git -C {forks_dir / 'apfs-fuse'} submodule update --init --recursive` first"
        )


def verify_fex_source(fex_dir: Path, darling_dir: Path) -> str:
    """Require the FEX commit that Darling's adapter is written for, with the submodules the build needs."""
    wanted = (darling_dir / "src/startup/mldr/emu/fex/FEX_VERSION").read_text(encoding="utf-8").strip()
    if not (fex_dir / "FEXCore").is_dir():
        raise FileNotFoundError(f"missing FEX sources at {fex_dir}; clone https://github.com/FEX-Emu/FEX at {wanted}")
    commit = run_checked(["git", "-C", str(fex_dir), "rev-parse", "HEAD"], capture=True).stdout.strip()
    if commit != wanted:
        raise RuntimeError(f"FEX at {fex_dir} is {commit}, but Darling needs {wanted}")
    if changed := run_checked(["git", "-C", str(fex_dir), "status", "--porcelain"], capture=True).stdout.strip():
        raise RuntimeError(f"FEX at {fex_dir} has local changes:\n{changed}")
    for name in FEX_SUBMODULES:
        if not any((fex_dir / name).glob("*")):
            raise FileNotFoundError(f"run `git -C {fex_dir} submodule update --init {' '.join(FEX_SUBMODULES)}` first")
    return commit


def build_staged_artifacts(
    *,
    engine: str,
    builder_tag: str,
    forks_dir: Path,
    adapters_net_dir: Path,
    context_dir: Path,
    work_dir: Path,
    jobs: int,
    arch: str = "x86_64",
    platform_name: str | None = None,
    cross: bool = False,
    simulator_arch: str | None = None,
    fex_dir: Path | None = None,
) -> None:
    """Run the offline builder container to populate context_dir."""
    del adapters_net_dir
    verify_apfs_fuse_submodule(forks_dir)
    context_dir.mkdir(parents=True, exist_ok=True)
    work_dir.mkdir(parents=True, exist_ok=True)

    build_script = work_dir / "build_inside_container.sh"
    build_script.write_text(
        render_in_container_build_script(jobs=jobs, arch=arch, cross=cross, simulator_arch=simulator_arch),
        encoding="utf-8",
    )
    build_script.chmod(0o755)

    cmd = [
        engine,
        "run",
        "--rm",
        "--network=none",
    ]
    if platform_name is not None:
        cmd.extend(["--platform", platform_name])
    if engine == "podman":
        cmd.append("--userns=keep-id")
    build_apfs_dir = work_dir / "build-apfs"
    build_darling_dir = work_dir / "build-darling"
    build_adapters_dir = work_dir / "build-adapters"
    build_apfs_dir.mkdir(parents=True, exist_ok=True)
    build_darling_dir.mkdir(parents=True, exist_ok=True)
    build_adapters_dir.mkdir(parents=True, exist_ok=True)
    if fex_dir is not None:
        build_fex_dir = work_dir / "build-fex"
        build_fex_dir.mkdir(parents=True, exist_ok=True)
        cmd.extend(["-v", f"{fex_dir}:/src/fex:ro", "-v", f"{build_fex_dir}:/work/build-fex:rw"])
    cmd.extend(
        [
            "-e",
            f"OUT_UID={os.getuid()}",
            "-e",
            f"OUT_GID={os.getgid()}",
            "-v",
            f"{forks_dir / 'darling'}:/src/darling:ro",
            "-v",
            f"{forks_dir / 'apfs-fuse'}:/src/apfs-fuse:ro",
            "-v",
            f"{ADAPTERS_DIR}:/src/adapters:ro",
            "-v",
            f"{BUILD_ADAPTERS_SCRIPT}:/work/build_adapters.py:ro",
            "-v",
            f"{build_apfs_dir}:/work/build-apfs:rw",
            "-v",
            f"{build_darling_dir}:/work/build-darling:rw",
            "-v",
            f"{build_adapters_dir}:/work/build-adapters:rw",
            "-v",
            f"{build_script}:/work/build_inside_container.sh:ro",
            "-v",
            f"{context_dir}:/out:rw",
            builder_tag,
            "/bin/bash",
            "/work/build_inside_container.sh",
        ]
    )
    run_checked(cmd)


def validate_elf_e_machine(path: Path, arch: str) -> int:
    """Read just the ELF identification and machine fields of a staged executable."""
    with path.open("rb") as handle:
        return build_adapters.validate_elf_header(path, handle.read(20), arch, ARCH_ELF_MACHINE[arch])


def validate_staged_elf_arches(context_dir: Path, arch: str) -> dict[str, int]:
    """Check every Linux executable before modifying the builder output."""
    darling = "darling-rootfs/usr/bin/darling"
    if not (context_dir / darling).exists():
        darling = "darling"
    paths = (
        "apfs-fuse",
        darling,
        "darling-rootfs/usr/bin/darlingserver",
        "darling-rootfs/usr/libexec/darling/bin/mldr",
        "darling-rootfs/usr/libexec/darling/usr/libexec/darling/mldr",
        "xsim-adapters/networking/xsim_mdns_bridge",
    )
    return {path: validate_elf_e_machine(context_dir / path, arch) for path in paths}


def _macho_cpus(header: bytes) -> frozenset[int] | None:
    """Return the CPU types of a thin or fat Mach-O file, or None for any other file."""
    if len(header) < 8:
        return None
    if struct.unpack_from("<I", header)[0] in (0xFEEDFACE, 0xFEEDFACF):
        return frozenset((struct.unpack_from("<I", header, 4)[0],))
    magic, count = struct.unpack_from(">2I", header)
    # Java class files have the same magic, followed by a version of at least 45.
    if magic != 0xCAFEBABE or not 0 < count < 45 or len(header) < 8 + 20 * count:
        return None
    return frozenset(struct.unpack_from(">I", header, 8 + 20 * index)[0] for index in range(count))


# The hooks of Darling's tracer exist for Intel only (src/xtrace), whatever else a build contains.
INTEL_ONLY = "darling-rootfs/usr/libexec/darling/usr/lib/darling/libxtrace.dylib"


def verify_staged_binaries(context_dir: Path, arch: str, *, host_arch: str | None = None) -> dict[str, int]:
    """Require `host_arch` (default `arch`) in every ELF file, and in every Mach-O file the architecture it runs as."""
    host_arch = host_arch or arch
    counts = {"elf": 0, "macho": 0}
    adapters = context_dir / "xsim-adapters"
    specs = build_adapters.ARCH_SPECS[arch], build_adapters.ARCH_SPECS[host_arch]
    for top in ("apfs-fuse", "darling", "darling-rootfs", "xsim-adapters"):
        root = context_dir / top
        for path in sorted(root.rglob("*")) if root.is_dir() else (root,):
            if path.is_symlink() or not path.is_file():
                continue
            with path.open("rb") as handle:
                header = handle.read(1024)
            if header[:4] == b"\x7fELF":
                build_adapters.validate_elf_header(path, header, host_arch, ARCH_ELF_MACHINE[host_arch])
                counts["elf"] += 1
            elif (cpus := _macho_cpus(header)) is not None:
                key = path.relative_to(adapters).as_posix() if path.is_relative_to(adapters) else ""
                spec = build_adapters.artifact_macho_arch(key, *specs)
                if path.relative_to(context_dir).as_posix() == INTEL_ONLY:
                    spec = build_adapters.ARCH_SPECS["x86_64"]
                if spec.cpu_type not in cpus:
                    found = ", ".join(f"{value:#x}" for value in sorted(cpus))
                    raise RuntimeError(f"Mach-O {path} has no {spec.name} slice (found CPU types {found})")
                counts["macho"] += 1
    return counts


def _protected_darling_path(relative: Path) -> bool:
    if relative.is_relative_to("usr/lib/swift"):
        return False
    return (
        relative.name.endswith(".dylib")
        or any(part.endswith(".framework") for part in relative.parts)
        or relative.is_relative_to("usr/lib")
        or relative.is_relative_to("usr/share/icu")
        or relative.as_posix() in {"bin/sh", "bin/launchctl", "usr/bin/env"}
    )


def _remove_entry(path: Path, *, directory: bool) -> None:
    """Only the parent needs write permission to unlink even a read-only entry."""
    remove = path.rmdir if directory else path.unlink
    try:
        remove()
    except PermissionError:
        original = stat.S_IMODE(path.parent.stat().st_mode)
        path.parent.chmod(original | stat.S_IWUSR | stat.S_IXUSR)
        try:
            remove()
        finally:
            path.parent.chmod(original)


def _staging_path(base: Path, relative: str) -> Path:
    """Reject symlinks in paths the host will modify in the build context."""
    path = base
    for part in Path(relative).parts:
        path /= part
        if path.is_symlink():
            raise RuntimeError(f"refusing to modify a staging path through a symlink: {path}")
    return path


def prune_darling_rootfs(darling_rootfs: Path) -> dict[str, object]:
    """After adapter linking, plan and validate the entire removal before unlinking anything."""
    if darling_rootfs.is_symlink():
        raise RuntimeError(f"refusing to prune through a symlink: {darling_rootfs}")
    root = _staging_path(darling_rootfs, "usr/libexec/darling")
    policy = DARLING_ROOTFS_PRUNE_DENYLIST
    targets: list[str] = []
    files: list[Path] = []
    directories: list[Path] = []
    removed_bytes = 0
    pending = [(root, False)]
    while pending:
        parent, remove_tree = pending.pop()
        for path in parent.iterdir():
            relative = path.relative_to(root)
            name = relative.as_posix()
            entry = path.lstat()  # Never descend into a symlink, even a denylisted one.
            directory = stat.S_ISDIR(entry.st_mode)
            selected = remove_tree or name in policy["directories"]
            if not directory:
                selected |= name in policy["files"] or (
                    name.endswith(policy["suffixes"]) and not _protected_darling_path(relative)
                )
            if directory:
                pending.append((path, selected))
            if not selected:
                continue
            if not remove_tree:
                targets.append(name)
            if directory:
                directories.append(path)
            else:
                files.append(path)
                removed_bytes += entry.st_size

    for path in files + directories:
        if _protected_darling_path(path.relative_to(root)):
            raise RuntimeError(f"refusing to prune protected Darling path: {path}")
    for path in files:
        _remove_entry(path, directory=False)
    for path in reversed(directories):
        _remove_entry(path, directory=True)
    return {
        "schema_version": policy["schema_version"],
        "removed_files": len(files),
        "removed_dirs": len(directories),
        "removed_bytes": removed_bytes,
        "protected_checks_passed": True,
        "removed_targets": sorted(targets),
    }


def _normalize_adapter_modes(adapters: Path) -> None:
    for executable in (
        "networking/xsim_configd_host",
        "networking/xsim_mdns_bridge",
        "display/iosurface-remote-server",
        "display/sfb-listener",
        "display/indigo-input-bridge",
        "display/launchctl-context",
        "display/metal-sim-server",
    ):
        _staging_path(adapters, executable).chmod(0o755)
    for helper in _staging_path(adapters, "helpers").glob("*"):
        if not helper.is_symlink() and helper.is_file():
            helper.chmod(0o755)
    for folder in ("display", "sim-bridge", "sim-system", "dyld-cache-tools", "dyld-cache-tools/stub-host-libs"):
        for dylib in _staging_path(adapters, folder).glob("*.dylib"):
            if not dylib.is_symlink() and dylib.is_file():
                dylib.chmod(0o555)


def darling_headers(forks_dir: Path) -> Path:
    """`xsim-appctl` is compiled with the headers in Darling's source, so the image build needs no Apple SDK."""
    headers = forks_dir / "darling/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"
    # The frameworks are links into Darling's submodules.
    if not (headers / "System/Library/Frameworks/Foundation.framework/Headers/Foundation.h").is_file():
        raise FileNotFoundError(f"xsim-appctl needs Darling's headers with their submodules: {headers}")
    return headers


def stage_preparation(context: Path, headers: Path, arch: str = "x86_64") -> None:
    root = _staging_path(context, "preparation")
    if root.exists():
        shutil.rmtree(root)
    sources = preparation_assets.sources(REPO_ROOT)
    for name in ("__init__.py", "signature_catalog.py", "validator.py"):
        source = REPO_ROOT / "xsim_catalog" / name
        if source.is_symlink() or not source.is_file():
            raise ValueError(f"Expected regular catalog source: {source}")
        sources.append(source)
    for src in sources:
        dest = root / src.relative_to(REPO_ROOT)
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(src, dest)
        dest.chmod(0o644)
    prepare_runtime.compile_appctl_bridge(root / "prebuilt/xsim-appctl", headers=headers, arch=arch)


def link_host_frameworks(rootfs: Path) -> None:
    """Link macOS frameworks that simulator services open below `/` to the copies in the simulator runtime."""
    directory = _staging_path(rootfs, "usr/libexec/darling/System/Library/PrivateFrameworks")
    directory.mkdir(parents=True, exist_ok=True)
    for name in HOST_FRAMEWORKS_FROM_RUNTIME:
        link = directory / name
        if link.is_symlink():
            link.unlink()
        link.symlink_to(f"/Volumes/SystemRoot/var/lib/xsim/overlay/System/Library/PrivateFrameworks/{name}")


def stage_runtime_context(
    context_dir: Path, arch: str, *, headers: Path, host_arch: str | None = None
) -> dict[str, object]:
    """Finalize the COPY sources after build_adapters.py has consumed the full rootfs.

    `arch` is the simulator's architecture and `host_arch` that of the Linux programs, by default the same.
    """
    machines = validate_staged_elf_arches(context_dir, host_arch or arch)
    rootfs = context_dir / "darling-rootfs"
    prune = prune_darling_rootfs(rootfs)
    # Only what the image keeps has to match: Darling's Swift libraries exist for x86_64 alone.
    binaries = verify_staged_binaries(context_dir, arch, host_arch=host_arch)
    _staging_path(context_dir, "apfs-fuse").chmod(0o755)
    _normalize_adapter_modes(_staging_path(context_dir, "xsim-adapters"))
    tmp = _staging_path(rootfs, "usr/libexec/darling/private/var/tmp")
    tmp.mkdir(parents=True, exist_ok=True)
    tmp.chmod(0o1777)
    link_host_frameworks(rootfs)

    source = _staging_path(rootfs, "usr/bin/darling")
    destination = _staging_path(context_dir, "darling")
    if source.exists():
        shutil.move(source, destination)
    elif not destination.is_file():
        raise FileNotFoundError(f"missing staged Darling launcher: {destination}")
    destination.chmod(0o755)
    shutil.copyfile(OCI_DIR / "llvm21.sources", _staging_path(context_dir, "llvm21.sources"))
    stage_preparation(context_dir, headers, arch)
    return {"elf_machines": machines, "binaries": binaries, "darling_rootfs_prune": prune}


def build_runtime_image(
    *,
    engine: str,
    runtime_file: Path,
    runtime_tag: str,
    context_dir: Path,
    platform_name: str | None = None,
    arch: str = "x86_64",
    engine_argv: Sequence[str] = (),
) -> str:
    """Build the lean runtime OCI image and return its image ID."""
    # The private namespace of an emulated build may not create cgroups.
    options = ["--isolation=chroot"] if engine_argv else []
    engine_argv = engine_argv or (engine,)
    cmd = [
        *engine_argv,
        "build",
        *options,
        "--network=host",
        "--build-arg",
        f"TARGETARCH={ARCH_TARGETARCH[arch]}",
    ]
    if platform_name is not None:
        cmd.extend(["--platform", platform_name])
    cmd.extend(
        [
            "-f",
            str(runtime_file),
            "-t",
            runtime_tag,
            str(context_dir),
        ]
    )
    run_checked(cmd)
    id_proc = run_checked(
        [*engine_argv, "image", "inspect", "--format", "{{.Id}}", runtime_tag],
        capture=True,
    )
    return id_proc.stdout.strip()


RUNTIME_IMAGE_PROBE = r"""
set -eu
export LC_ALL=C
fail() { echo "Runtime image check failed: $*" >&2; exit 1; }
check_stat() {
    actual="$(stat -c "$1" "$2")"
    [ "$actual" = "$3" ] || fail "$2 has $actual, expected $3"
}

for tool in python3 clang-21 llvm-objdump-21 ld64.lld bash /bin/sh /usr/local/bin/apfs-fuse fusermount3 \
    /usr/bin/darling /usr/bin/darlingserver cp find head dirname mkdir rm chmod chown sleep true getent stat; do
    command -v "$tool" >/dev/null || fail "missing tool $tool"
done
python3 -I -B /opt/xsim/runtime/prepare_worker.py --help >/dev/null
check_stat '%a' /opt/xsim/prebuilt/xsim-appctl 555
python3 -I -B - <<'PYTHON'
import sys
sys.path.insert(0, "/opt/xsim")
from xsim_catalog.signature_catalog import check_dependencies
check_dependencies()
PYTHON
check_stat '%a %u:%g' /usr/bin/darling '4755 0:0'
check_stat '%a' /usr/libexec/darling/private/var/tmp 1777
for path in /run/xsim /ios-mount /var/lib/xsim/prefix; do
    check_stat '%a %u:%g' "$path" '755 1000:1000'
done
for database in passwd group; do
    case "$(getent "$database" 1000)" in
        xsim:*) ;;
        *) fail "expected xsim in $database for 1000" ;;
    esac
done
for path in /usr/share/zoneinfo/UTC /usr/share/zoneinfo/Asia/Beirut \
    /usr/libexec/darling/usr/share/icu/icudt78l.dat /usr/libexec/darling/usr/lib/libSystem.B.dylib \
    /usr/libexec/darling/usr/lib/system/libsystem_kernel.dylib /usr/libexec/darling/bin/sh \
    /usr/libexec/darling/bin/launchctl /usr/libexec/darling/usr/bin/env \
    /usr/libexec/darling/System/Library/Frameworks/Foundation.framework; do
    [ -e "$path" ] || fail "missing $path"
done
python3 - <<'PY'
import argparse, collections, concurrent.futures, contextlib, ctypes, glob, json, os, pathlib
import plistlib, re, shlex, shutil, signal, stat, struct, subprocess, sys, time, uuid, zlib
PY
for binary in /usr/bin/darling /usr/bin/darlingserver /usr/local/bin/apfs-fuse \
    /usr/local/libexec/xsim/networking/xsim_mdns_bridge /usr/bin/fusermount3 /usr/bin/python3; do
    deps="$(ldd "$binary" 2>&1)" || fail "ldd $binary: $deps"
    case "$deps" in *"not found"*) fail "unresolved dependencies for $binary: $deps" ;; esac
done
for pkg in python3 python3-cryptography fuse3 libfuse3-3 libbz2-1.0 libstdc++6 libxml2 \
    ca-certificates libssl3t64 tzdata; do
    [ "$(dpkg-query -W -f='${db:Status-Status}' "$pkg")" = installed ] || fail "missing $pkg"
done
# Note: libudev1 (required by util-linux/libapt-pkg6.0t64) and procps ship in base ubuntu:24.04.
for pkg in libavcodec60 libavformat60 libavutil58 libswresample4 libpulse0 libfontconfig1 libfreetype6 \
    libglib2.0-0t64 libfuse2t64 libc6-i386; do
    status="$(dpkg-query -W -f='${db:Status-Status}' "$pkg" 2>/dev/null)" || status=absent
    [ "$status" != installed ] || fail "unexpected package $pkg"
done
check_stat '%a' /usr/local/bin/apfs-fuse 755
check_stat '%a' /usr/local/libexec/xsim/display/metal-sim-server 755
for dylib in /usr/local/libexec/xsim/sim-system/*.dylib; do
    check_stat '%a' "$dylib" 555
done
"""


def verify_runtime_image_contract(
    engine: str, image_tag: str, arch: str = "x86_64", engine_argv: Sequence[str] = ()
) -> dict[str, object]:
    """Probe the final image once as its configured runtime user."""
    probe = RUNTIME_IMAGE_PROBE + f'[ "$(dpkg --print-architecture)" = "{ARCH_TARGETARCH[arch]}" ] || fail "wrong arch"'
    # An emulated run must not fall back to pulling another image under the same name.
    options = ["--pull=never", "--network=none", "--cgroups=disabled"] if engine_argv else []
    run_checked(
        [*(engine_argv or (engine,)), "run", "--rm", *options, "--entrypoint", "/bin/sh", image_tag, "-c", probe]
    )
    return {"image_tag": image_tag, "arch": arch, "verified": True}


def extract_qemu(engine: str, destination: Path) -> None:
    """Copy the static ARM64 user emulator out of the cross builder image."""
    destination.unlink(missing_ok=True)
    with destination.open("wb") as handle:
        subprocess.run(
            [engine, "run", "--rm", "--network=none", CROSS_BUILDER_TAG, "cat", "/usr/bin/qemu-aarch64-static"],
            stdout=handle,
            check=True,
        )
    destination.chmod(0o755)


# Podman refuses a longer path than 50 characters, which a build directory easily has. The namespace has
# an empty /run of its own, and nothing in here outlives a command.
EMULATED_RUN_ROOT = "/run/xsim-podman"


def emulated_podman_argv(qemu: Path, storage: Path) -> tuple[str, ...]:
    """Podman in a namespace of its own, where the kernel starts ARM64 programs through QEMU.

    It needs separate storage: Podman's normal rootless storage belongs to the user's other containers.
    """
    return (
        "unshare",
        "--user",
        "--map-root-user",
        "--map-auto",
        "--mount",
        "--fork",
        "--",
        "/bin/sh",
        str(OCI_DIR / "arm64_namespace.sh"),
        str(qemu),
        "podman",
        "--root",
        str(storage / "root"),
        "--runroot",
        EMULATED_RUN_ROOT,
        "--cgroup-manager=cgroupfs",
        "--events-backend=none",
    )


def import_emulated_image(engine_argv: Sequence[str], engine: str, tag: str, archive: Path) -> None:
    """Move the finished image from the emulated build's storage to the user's engine."""
    archive.unlink(missing_ok=True)
    try:
        run_checked([*engine_argv, "save", "--format", "oci-archive", "-o", str(archive), tag])
        run_checked([engine, "load", "-i", str(archive)])
    finally:
        archive.unlink(missing_ok=True)


def export_oci_archive(engine: str, runtime_tag: str, archive_path: Path, compression: str = "gzip") -> str:
    """Save the built runtime image to a portable tarball archive and return its SHA-256."""
    if compression not in ("gzip", "zstd") or (compression == "zstd" and engine != "podman"):
        raise ValueError(f"unsupported archive compression {compression!r} for {engine}")
    archive_path.parent.mkdir(parents=True, exist_ok=True)
    if archive_path.exists():
        archive_path.unlink()
    if compression == "zstd":
        cmd = [
            "podman",
            "push",
            "--compression-format",
            "zstd",
            "--force-compression",
            runtime_tag,
            f"oci-archive:{archive_path}:{runtime_tag}",
        ]
    elif engine == "podman":
        cmd = [
            "podman",
            "save",
            "--format",
            "oci-archive",
            "-o",
            str(archive_path),
            runtime_tag,
        ]
    else:
        cmd = ["docker", "save", "-o", str(archive_path), runtime_tag]
    run_checked(cmd)
    return sha256_file(archive_path)


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    """Parse CLI flags for build_runtime_image.py."""
    parser = argparse.ArgumentParser(
        description="Build the reproducible StackFlip XSim runtime OCI image.",
    )
    parser.add_argument(
        "--forks-dir",
        type=Path,
        required=True,
        help="Directory containing the 8 StackFlip fork checkouts.",
    )
    parser.add_argument(
        "--build-dir",
        type=Path,
        required=True,
        help="Scratch build and staging directory on disk.",
    )
    parser.add_argument(
        "--engine",
        choices=("podman", "docker"),
        default="podman",
        help="Container engine used for building and packaging.",
    )
    parser.add_argument(
        "--builder-tag",
        default=DEFAULT_BUILDER_TAG,
        help=f"Builder image tag (default: {DEFAULT_BUILDER_TAG}).",
    )
    parser.add_argument(
        "--tag",
        default=DEFAULT_RUNTIME_TAG,
        help=f"Runtime image tag (default: {DEFAULT_RUNTIME_TAG}).",
    )
    parser.add_argument(
        "--export-oci-archive",
        type=Path,
        default=None,
        help="Optional output tarball path to save the built image.",
    )
    parser.add_argument(
        "--compression",
        choices=("gzip", "zstd"),
        default="gzip",
        help="OCI archive compression (zstd requires Podman).",
    )
    parser.add_argument(
        "--verify-image",
        action="store_true",
        help="Check the built runtime image contract before exporting.",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=max(1, min(os.cpu_count() or 4, 16)),
        help="Parallel compiler jobs inside builder container.",
    )
    parser.add_argument(
        "--min-free-gib",
        type=int,
        default=DEFAULT_MIN_FREE_GIB,
        help=f"Minimum required free GiB before building (default: {DEFAULT_MIN_FREE_GIB}).",
    )
    parser.add_argument(
        "--pins-file",
        type=Path,
        default=DEFAULT_PINS_PATH,
        help="Path to pins/forks.toml manifest.",
    )
    parser.add_argument(
        "--arch",
        choices=tuple(ARCH_PLATFORMS),
        default="x86_64",
        help="Target container and adapter architecture (default: x86_64).",
    )
    parser.add_argument(
        "--simulator-arch",
        choices=tuple(ARCH_PLATFORMS),
        default=None,
        help="Architecture of the simulator (default: --arch). For another one Darling's loader translates its code, "
        "with Dynarmic on x86_64 and FEXCore on arm64.",
    )
    parser.add_argument(
        "--fex-dir",
        type=Path,
        default=None,
        help="FEX sources for an x86_64 simulator on arm64 (default: <forks-dir>/fex).",
    )
    parser.add_argument(
        "--platform",
        default=None,
        help="Optional explicit OCI platform (e.g. linux/amd64 or linux/arm64).",
    )
    parser.add_argument(
        "--skip-fork-check",
        action="store_true",
        help="Skip clean working tree / HEAD commit check against pins/forks.toml.",
    )
    return parser.parse_args(argv)


def build_machine_arch() -> str | None:
    """Return the build machine's architecture under the name used by --arch."""
    return {"x86_64": "x86_64", "amd64": "x86_64", "aarch64": "arm64", "arm64": "arm64"}.get(platform.machine().lower())


def is_cross_build(arch: str) -> bool:
    """Whether to compile ARM64 binaries on x86_64, where an emulated compiler would take days."""
    return arch == "arm64" and build_machine_arch() == "x86_64"


def resolve_target_platform(arch: str, explicit_platform: str | None) -> str | None:
    """Resolve OCI --platform argument when requested or targeting non-host arch."""
    if explicit_platform:
        return explicit_platform
    if build_machine_arch() != arch:
        return ARCH_PLATFORMS[arch]
    return None


def main(argv: Sequence[str] | None = None) -> int:
    """Entrypoint for StackFlip XSim OCI image construction."""
    args = parse_args(argv)
    if args.jobs < 1:
        raise ValueError(f"--jobs must be >= 1, got {args.jobs}")
    if args.export_oci_archive and args.compression == "zstd" and args.engine != "podman":
        raise ValueError("zstd archive export requires Podman")
    cross = is_cross_build(args.arch)
    if cross and args.engine != "podman":
        raise ValueError("building the arm64 image on x86_64 requires Podman")
    if not CONFIGD_SOURCE.is_file():
        raise FileNotFoundError(f"missing migrated adapter source {CONFIGD_SOURCE}")
    build_adapters.verify_adapter_sources(ADAPTERS_DIR)
    headers = darling_headers(args.forks_dir.resolve())
    # `xsim-appctl` is compiled on this computer after everything else. Look for its tools before the long build.
    for tool in ("clang", "ld64.lld"):
        prepare_runtime.bridge_tool(tool)

    check_disk_floor(args.build_dir, args.min_free_gib)

    milestone, pins = load_fork_pins(args.pins_file)
    if args.skip_fork_check:
        resolved_forks = {pin.name: pin.commit for pin in pins}
    else:
        resolved_forks = verify_forks(args.forks_dir.resolve(), pins)

    simulator_arch = args.simulator_arch or args.arch
    fex_dir: Path | None = None
    if (args.arch, simulator_arch) == ("arm64", "x86_64"):
        fex_dir = (args.fex_dir or args.forks_dir / "fex").resolve()
        resolved_forks["fex"] = verify_fex_source(fex_dir, args.forks_dir.resolve() / "darling")

    platform_name = resolve_target_platform(args.arch, args.platform)
    builder_file = OCI_DIR / "Builder.Containerfile"
    runtime_file = OCI_DIR / "Runtime.Containerfile"
    context_dir = args.build_dir / "context"
    work_dir = args.build_dir / "work"

    ensure_builder_image(
        args.engine,
        args.builder_tag,
        builder_file,
        platform_name=None if cross else platform_name,
        arch="x86_64" if cross else args.arch,
    )
    if cross:
        ensure_cross_builder_image(args.engine, args.builder_tag)
    builder_tag = CROSS_BUILDER_TAG if cross else args.builder_tag
    build_staged_artifacts(
        engine=args.engine,
        builder_tag=builder_tag,
        forks_dir=args.forks_dir.resolve(),
        adapters_net_dir=CONFIGD_SOURCE.parent,
        context_dir=context_dir,
        work_dir=work_dir,
        jobs=args.jobs,
        arch=args.arch,
        platform_name=None if cross else platform_name,
        cross=cross,
        simulator_arch=simulator_arch,
        fex_dir=fex_dir,
    )

    staged = stage_runtime_context(context_dir, simulator_arch, headers=headers, host_arch=args.arch)
    engine_argv: tuple[str, ...] = ()
    if cross:
        qemu = args.build_dir.resolve() / "qemu-aarch64-static"
        extract_qemu(args.engine, qemu)
        engine_argv = emulated_podman_argv(qemu, args.build_dir.resolve() / "arm64-storage")
    image_id = build_runtime_image(
        engine=args.engine,
        runtime_file=runtime_file,
        runtime_tag=args.tag,
        context_dir=context_dir,
        platform_name=platform_name,
        arch=args.arch,
        engine_argv=engine_argv,
    )
    contract = "not run"
    if args.verify_image:
        verify_runtime_image_contract(args.engine, args.tag, args.arch, engine_argv)
        contract = "passed under QEMU user emulation" if cross else "passed"
    if cross:
        import_emulated_image(engine_argv, args.engine, args.tag, args.build_dir.resolve() / "arm64-image.tar")

    archive_sha256: str | None = None
    if args.export_oci_archive is not None:
        archive_sha256 = export_oci_archive(
            args.engine,
            args.tag,
            args.export_oci_archive,
            compression=args.compression,
        )

    adapters_manifest_path = context_dir / "xsim-adapters" / "adapters-manifest.json"
    provenance_path = context_dir / "xsim-adapters" / "xsim-provenance.json"
    adapters_manifest = json.loads(adapters_manifest_path.read_text(encoding="utf-8"))
    receipt = {
        "schema_version": 1,
        "milestone": milestone,
        "arch": args.arch,
        "simulator_arch": simulator_arch,
        "platform": platform_name or ARCH_PLATFORMS[args.arch],
        "build_mode": "cross" if cross else "native",
        "image_contract": contract,
        "optimization": "-O2",
        "built_at_utc": datetime.now(UTC).isoformat(),
        "engine": args.engine,
        "builder_tag": builder_tag,
        "runtime_tag": args.tag,
        "runtime_image_id": image_id,
        "darling_rootfs_prune": staged["darling_rootfs_prune"],
        "staged_elf_machines": staged["elf_machines"],
        "staged_binaries": staged["binaries"],
        "export_oci_archive": str(args.export_oci_archive) if args.export_oci_archive else None,
        "export_oci_compression": args.compression if args.export_oci_archive else None,
        "export_oci_archive_sha256": archive_sha256,
        "forks": resolved_forks,
        "artifacts": {
            "apfs_fuse_sha256": sha256_file(context_dir / "apfs-fuse"),
            "xsim_configd_host_sha256": sha256_file(context_dir / "xsim-adapters/networking/xsim_configd_host"),
            "adapters_manifest_sha256": sha256_file(adapters_manifest_path),
            "xsim_provenance_sha256": sha256_file(provenance_path) if provenance_path.is_file() else None,
            "adapter_artifact_count": adapters_manifest["artifact_count"],
        },
    }
    receipt_path = args.build_dir / "oci-build-receipt.json"
    receipt_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(receipt, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
