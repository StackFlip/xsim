#!/usr/bin/env python3
"""Clean OCI builder and runtime image orchestrator for StackFlip XSim."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tomllib
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Iterable, Sequence

DEFAULT_MIN_FREE_GIB = 20
DEFAULT_BUILDER_TAG = "xsim-builder:24.04"
DEFAULT_RUNTIME_TAG = "localhost/xsim-runtime:wave6.27e"
DEFAULT_INSTALL_COMPONENTS = (
    "core",
    "system",
    "cli",
    "cli_gui_common",
    "iokitd",
    "gui",
    "iosurface",
)

OCI_DIR = Path(__file__).resolve().parent
REPO_ROOT = OCI_DIR.parent
DEFAULT_PINS_PATH = REPO_ROOT / "pins" / "forks.toml"
CONFIGD_SOURCE = REPO_ROOT / "adapters" / "networking" / "xsim_configd_host.c"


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
            f"insufficient disk space at {anchor}: {free_gib:.2f} GiB free < "
            f"{min_free_gib} GiB required"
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
            raise FileNotFoundError(
                f"missing fork directory {fork_path} for pin {pin.name}"
            )
        head_proc = run_checked(
            ["git", "-C", str(fork_path), "rev-parse", "HEAD"],
            capture=True,
        )
        head = head_proc.stdout.strip()
        if head != pin.commit:
            raise RuntimeError(
                f"fork {pin.name} at {fork_path} has HEAD {head}, "
                f"expected {pin.commit}"
            )
        status_proc = run_checked(
            ["git", "-C", str(fork_path), "status", "--porcelain"],
            capture=True,
        )
        if status_proc.stdout.strip():
            raise RuntimeError(
                f"fork {pin.name} at {fork_path} has uncommitted changes:\n"
                f"{status_proc.stdout}"
            )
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
) -> None:
    """Ensure the Ubuntu 24.04 Darling + LLVM-19 builder image is present."""
    probe = subprocess.run(
        [engine, "image", "inspect", builder_tag],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if probe.returncode == 0:
        return

    cmd = [
        engine,
        "build",
        "--network=host",
        "-f",
        str(builder_file),
        "-t",
        builder_tag,
        str(builder_file.parent),
    ]
    run_checked(cmd)


def render_in_container_build_script(
    jobs: int,
    install_components: Sequence[str] = DEFAULT_INSTALL_COMPONENTS,
) -> str:
    """Generate the offline in-container shell script compiling all artifacts."""
    comp_list = " ".join(install_components)
    return f"""#!/usr/bin/env bash
set -euo pipefail

JOBS={jobs}
rm -rf /out/apfs-fuse /out/xsim_configd_host /out/darling-rootfs
mkdir -p /out/darling-rootfs /work/build-apfs /work/build-darling /work/net

echo "[1/3] Building apfs-fuse..."
cmake -G Ninja -S /src/apfs-fuse -B /work/build-apfs \
    -DCMAKE_BUILD_TYPE=Release \
    -DUSE_FUSE3=ON
cmake --build /work/build-apfs --target apfs-fuse -j "${{JOBS}}"
install -m 0755 /work/build-apfs/apfs-fuse /out/apfs-fuse

echo "[2/3] Building Mach-O xsim_configd_host..."
clang-19 \
    --target=x86_64-apple-ios26.5-simulator \
    -ffreestanding \
    -std=c11 \
    -O2 \
    -Wall \
    -Wextra \
    -Werror \
    -fno-stack-protector \
    -c /src/adapters-net/xsim_configd_host.c \
    -o /work/net/xsim_configd_host.o

python3 - <<'PY'
import subprocess

nm_out = subprocess.check_output(
    ["llvm-nm-19", "--undefined-only", "--just-symbol-name", "/work/net/xsim_configd_host.o"],
    text=True,
)
syms = sorted(set(line.strip() for line in nm_out.splitlines() if line.strip()))
sym_block = ", ".join(syms)
tbd = (
    "--- !tapi-tbd\\n"
    "tbd-version:     4\\n"
    "targets:         [ x86_64-ios-simulator ]\\n"
    "install-name:    '/usr/lib/libSystem.B.dylib'\\n"
    "current-version: 1.0.0\\n"
    "compatibility-version: 1.0.0\\n"
    "exports:\\n"
    "  - targets:         [ x86_64-ios-simulator ]\\n"
    f"    symbols:         [ {{sym_block}} ]\\n"
    "...\\n"
)
with open("/work/net/libSystem.B.tbd", "w", encoding="utf-8") as fh:
    fh.write(tbd)
PY

/usr/lib/llvm-19/bin/ld64.lld \
    -arch x86_64 \
    -platform_version ios-simulator 26.5 26.5 \
    -e _main \
    -o /out/xsim_configd_host \
    /work/net/xsim_configd_host.o \
    /work/net/libSystem.B.tbd
chmod 0755 /out/xsim_configd_host

echo "[3/3] Building Darling core + cli;gui + darlingserver + mldr..."
env -u CFLAGS -u CXXFLAGS -u CPPFLAGS -u LDFLAGS \
    cmake -G "Unix Makefiles" -S /src/darling -B /work/build-darling \
    -DCMAKE_INSTALL_PREFIX=/usr \
    -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DDEBIAN_PACKAGING=ON \
    -DJSC_UNIFIED_BUILD=ON \
    "-DCOMPONENTS=cli;gui" \
    -DTARGET_i386=OFF \
    -DCMAKE_EXPORT_COMPILE_COMMANDS=ON

cmake --build /work/build-darling -j "${{JOBS}}"

for comp in {comp_list}; do
    echo "Installing Darling component: ${{comp}}"
    DESTDIR=/out/darling-rootfs cmake --install /work/build-darling --component "${{comp}}"
done

if [ "$(id -u)" = "0" ] && [ -n "${{OUT_UID:-}}" ] && [ -n "${{OUT_GID:-}}" ]; then
    chown -R "${{OUT_UID}}:${{OUT_GID}}" /out
fi
"""


def verify_apfs_fuse_submodule(forks_dir: Path) -> None:
    """Verify apfs-fuse 3rdparty/lzfse submodule is initialized before building."""
    lzfse_header = forks_dir / "apfs-fuse" / "3rdparty" / "lzfse" / "src" / "lzfse.h"
    if not lzfse_header.is_file():
        raise FileNotFoundError(
            f"missing {lzfse_header}; run `git -C {forks_dir / 'apfs-fuse'} "
            "submodule update --init --recursive` first"
        )


def build_staged_artifacts(
    *,
    engine: str,
    builder_tag: str,
    forks_dir: Path,
    adapters_net_dir: Path,
    context_dir: Path,
    work_dir: Path,
    jobs: int,
) -> None:
    """Run the offline builder container to populate context_dir."""
    verify_apfs_fuse_submodule(forks_dir)
    context_dir.mkdir(parents=True, exist_ok=True)
    work_dir.mkdir(parents=True, exist_ok=True)

    build_script = work_dir / "build_inside_container.sh"
    build_script.write_text(
        render_in_container_build_script(jobs=jobs),
        encoding="utf-8",
    )
    build_script.chmod(0o755)

    cmd = [
        engine,
        "run",
        "--rm",
        "--network=none",
    ]
    if engine == "podman":
        cmd.append("--userns=keep-id")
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
            f"{adapters_net_dir}:/src/adapters-net:ro",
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


def build_runtime_image(
    *,
    engine: str,
    runtime_file: Path,
    runtime_tag: str,
    context_dir: Path,
) -> str:
    """Build the lean runtime OCI image and return its image ID."""
    cmd = [
        engine,
        "build",
        "--network=host",
        "-f",
        str(runtime_file),
        "-t",
        runtime_tag,
        str(context_dir),
    ]
    run_checked(cmd)
    id_proc = run_checked(
        [engine, "image", "inspect", "--format", "{{.Id}}", runtime_tag],
        capture=True,
    )
    return id_proc.stdout.strip()


def export_oci_archive(engine: str, runtime_tag: str, archive_path: Path) -> str:
    """Save the built runtime image to a portable tarball archive and return its SHA-256."""
    archive_path.parent.mkdir(parents=True, exist_ok=True)
    if archive_path.exists():
        archive_path.unlink()
    if engine == "podman":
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
        "--skip-fork-check",
        action="store_true",
        help="Skip clean working tree / HEAD commit check against pins/forks.toml.",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    """Entrypoint for StackFlip XSim OCI image construction."""
    args = parse_args(argv)
    if args.jobs < 1:
        raise ValueError(f"--jobs must be >= 1, got {args.jobs}")
    if not CONFIGD_SOURCE.is_file():
        raise FileNotFoundError(f"missing migrated adapter source {CONFIGD_SOURCE}")

    check_disk_floor(args.build_dir, args.min_free_gib)

    milestone, pins = load_fork_pins(args.pins_file)
    if args.skip_fork_check:
        resolved_forks = {pin.name: pin.commit for pin in pins}
    else:
        resolved_forks = verify_forks(args.forks_dir.resolve(), pins)

    builder_file = OCI_DIR / "Builder.Containerfile"
    runtime_file = OCI_DIR / "Runtime.Containerfile"
    context_dir = args.build_dir / "context"
    work_dir = args.build_dir / "work"

    ensure_builder_image(args.engine, args.builder_tag, builder_file)
    build_staged_artifacts(
        engine=args.engine,
        builder_tag=args.builder_tag,
        forks_dir=args.forks_dir.resolve(),
        adapters_net_dir=CONFIGD_SOURCE.parent,
        context_dir=context_dir,
        work_dir=work_dir,
        jobs=args.jobs,
    )

    image_id = build_runtime_image(
        engine=args.engine,
        runtime_file=runtime_file,
        runtime_tag=args.tag,
        context_dir=context_dir,
    )

    archive_sha256: str | None = None
    if args.export_oci_archive is not None:
        archive_sha256 = export_oci_archive(
            args.engine,
            args.tag,
            args.export_oci_archive,
        )

    receipt = {
        "schema_version": 1,
        "milestone": milestone,
        "built_at_utc": datetime.now(timezone.utc).isoformat(),
        "engine": args.engine,
        "builder_tag": args.builder_tag,
        "runtime_tag": args.tag,
        "runtime_image_id": image_id,
        "export_oci_archive": str(args.export_oci_archive) if args.export_oci_archive else None,
        "export_oci_archive_sha256": archive_sha256,
        "forks": resolved_forks,
        "artifacts": {
            "apfs_fuse_sha256": sha256_file(context_dir / "apfs-fuse"),
            "xsim_configd_host_sha256": sha256_file(context_dir / "xsim_configd_host"),
        },
    }
    receipt_path = args.build_dir / "oci-build-receipt.json"
    receipt_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(receipt, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
