# SPDX-License-Identifier: MIT OR Apache-2.0
"""Build the freestanding simulator WebKit bridge without an Apple SDK."""

import shutil
import subprocess
import tempfile
from pathlib import Path

from runtime.common import CONTAINER_PREPARED_MOUNT, darwin_path, sha256_file

SOURCE = Path(__file__).resolve().parents[1] / "adapters" / "display" / "web_inspector_sim.c"
SYMBOLS = """
__NSConcreteStackBlock ___error _bzero _close _connect _dispatch_async_f _dispatch_queue_create
_dlsym _free _getenv _getpid _getprogname _malloc _memcpy _memset _pthread_create _pthread_detach
_read _setsockopt _shutdown _snprintf _socket _strcmp _strlen _strstr _write
"""


def compile_webinspector_bridge(
    output_path: Path, runtime_version: str = "26.5", *, arch: str = "x86_64"
) -> dict[str, object]:
    """Compile for the requested simulator architecture and atomically install."""
    if arch not in ("x86_64", "arm64"):
        raise ValueError(f"Unsupported simulator architecture: {arch}")
    clang = shutil.which("clang-21") or "/usr/lib/llvm-21/bin/clang-21"
    lld = shutil.which("ld64.lld-21") or shutil.which("ld64.lld") or "/usr/lib/llvm-21/bin/ld64.lld"
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        obj = Path(tmp) / "web_inspector_sim.o"
        dylib = Path(tmp) / "XsimWebInspectorSim.dylib"
        stub = Path(tmp) / "libSystem.B.tbd"
        subprocess.run(
            [
                clang,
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
                SOURCE,
                "-o",
                obj,
            ],
            check=True,
        )
        stub.write_text(
            "--- !tapi-tbd\ntbd-version: 4\n"
            f"targets: [ {arch}-ios-simulator ]\n"
            "install-name: '/usr/lib/libSystem.B.dylib'\nexports:\n"
            f"  - targets: [ {arch}-ios-simulator ]\n"
            f"    symbols: [ {', '.join(SYMBOLS.split())} ]\n...\n"
        )
        install = darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/{dylib.name}")
        subprocess.run(
            [
                lld,
                "-arch",
                arch,
                "-platform_version",
                "ios-simulator",
                runtime_version,
                runtime_version,
                "-dylib",
                "-install_name",
                install,
                "-o",
                dylib,
                obj,
                stub,
            ],
            check=True,
        )
        dylib.chmod(0o555)
        dylib.replace(output_path)
    return {"path": str(output_path), "sha256": sha256_file(output_path)}
