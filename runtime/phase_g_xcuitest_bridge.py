# SPDX-License-Identifier: MIT OR Apache-2.0
"""Build the optional simulator XCUITest bridge in a prepared runtime's bridges directory."""

from __future__ import annotations

import hashlib
import shutil
import subprocess
import tempfile
from pathlib import Path


def _tool(name: str) -> str:
    for candidate in (f"{name}-19", f"/usr/lib/llvm-19/bin/{name}", name):
        if path := shutil.which(candidate):
            return path
    raise FileNotFoundError(f"Missing LLVM tool {name}")


XCUITEST_LIBSYSTEM_SYMBOLS = (
    "__Block_object_assign __Block_object_dispose __NSConcreteStackBlock ___error "
    "_abort _calloc _clock_gettime _close _connect _dlopen _dlsym _free _getenv "
    "_memcpy _nanosleep _read _setsockopt _snprintf _socket _strcmp _strlen _strstr _write"
)


def compile_xcuitest_bridge(
    sdk_root: Path | None, out_path: Path, runtime_version: str = "26.5", *, arch: str = "x86_64"
) -> dict[str, str]:
    """Compile one simulator slice, using the selected SDK stub or a synthetic libSystem TBD."""
    if arch not in ("x86_64", "arm64"):
        raise ValueError(f"Unsupported simulator architecture: {arch}")
    source = Path(__file__).resolve().parents[1] / "adapters/display/xcuitest_bridge_sim.c"
    if sdk_root is not None:
        system = sdk_root / "usr/lib/libSystem.B.tbd"
        if not system.is_file():
            raise FileNotFoundError(f"Missing simulator libSystem stub {system}")
    else:
        system = None
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out_path.parent) as tmp:
        obj = Path(tmp) / "xcuitest_bridge_sim.o"
        dylib = Path(tmp) / "XsimXCUITestBridge.dylib"
        if system is None:
            system = Path(tmp) / "libSystem.B.tbd"
            system.write_text(
                "--- !tapi-tbd\ntbd-version: 4\n"
                f"targets: [ {arch}-ios-simulator ]\n"
                "install-name: '/usr/lib/libSystem.B.dylib'\nexports:\n"
                f"  - targets: [ {arch}-ios-simulator ]\n"
                f"    symbols: [ {', '.join(XCUITEST_LIBSYSTEM_SYMBOLS.split())} ]\n...\n"
            )
        clang_cmd = [
            _tool("clang"),
            f"--target={arch}-apple-ios{runtime_version}-simulator",
            "-std=c11",
            "-ffreestanding",
            "-fblocks",
            "-O2",
            "-fPIC",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fno-stack-protector",
            "-c",
            str(source),
            "-o",
            str(obj),
        ]
        if sdk_root is not None:
            clang_cmd[2:2] = ["-isysroot", str(sdk_root)]
        subprocess.run(clang_cmd, check=True)
        link_cmd = [
            _tool("ld64.lld"),
            "-arch",
            arch,
            "-platform_version",
            "ios-simulator",
            runtime_version,
            runtime_version,
            "-dylib",
            "-install_name",
            f"@rpath/{dylib.name}",
            "-o",
            str(dylib),
            str(obj),
            str(system),
        ]
        if sdk_root is not None:
            link_cmd[8:8] = ["-syslibroot", str(sdk_root)]
        subprocess.run(link_cmd, check=True)
        dylib.chmod(0o555)
        dylib.replace(out_path)
    return {"path": str(out_path), "sha256": hashlib.sha256(out_path.read_bytes()).hexdigest()}
