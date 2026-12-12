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


def compile_xcuitest_bridge(
    sdk_root: Path, out_path: Path, runtime_version: str = "26.5", *, arch: str = "x86_64"
) -> dict[str, str]:
    """Compile one simulator slice. Link against the selected SDK's libSystem stub only."""
    if arch not in ("x86_64", "arm64"):
        raise ValueError(f"Unsupported simulator architecture: {arch}")
    source = Path(__file__).resolve().parents[1] / "adapters/display/xcuitest_bridge_sim.c"
    system = sdk_root / "usr/lib/libSystem.B.tbd"
    if not system.is_file():
        raise FileNotFoundError(f"Missing simulator libSystem stub {system}")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out_path.parent) as tmp:
        obj = Path(tmp) / "xcuitest_bridge_sim.o"
        dylib = Path(tmp) / "XsimXCUITestBridge.dylib"
        subprocess.run(
            [
                _tool("clang"),
                f"--target={arch}-apple-ios{runtime_version}-simulator",
                "-isysroot",
                str(sdk_root),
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
            ],
            check=True,
        )
        subprocess.run(
            [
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
                "-syslibroot",
                str(sdk_root),
                "-o",
                str(dylib),
                str(obj),
                str(system),
            ],
            check=True,
        )
        dylib.chmod(0o555)
        dylib.replace(out_path)
    return {"path": str(out_path), "sha256": hashlib.sha256(out_path.read_bytes()).hexdigest()}
