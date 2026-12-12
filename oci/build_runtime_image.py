#!/usr/bin/env python3
"""Clean OCI builder and runtime image orchestrator for StackFlip XSim."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tomllib
from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path

import build_adapters

DEFAULT_MIN_FREE_GIB = 20
DEFAULT_BUILDER_TAG = "xsim-builder:24.04"
DEFAULT_RUNTIME_TAG = "localhost/xsim-runtime:wave6.29"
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

OCI_DIR = Path(__file__).resolve().parent
REPO_ROOT = OCI_DIR.parent
DEFAULT_PINS_PATH = REPO_ROOT / "pins" / "forks.toml"
ADAPTERS_DIR = REPO_ROOT / "adapters"
BUILD_ADAPTERS_SCRIPT = OCI_DIR / "build_adapters.py"
CONFIGD_SOURCE = ADAPTERS_DIR / "networking" / "xsim_configd_host.c"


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
) -> None:
    """Ensure the Ubuntu 24.04 Darling + LLVM-19 builder image is present."""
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


def render_in_container_build_script(
    jobs: int,
    install_components: Sequence[str] = DEFAULT_INSTALL_COMPONENTS,
    arch: str = "x86_64",
) -> str:
    """Generate the offline in-container shell script compiling all artifacts at -O2."""
    if arch not in ARCH_PLATFORMS:
        raise ValueError(f"unsupported target arch: {arch!r}")
    comp_list = " ".join(install_components)
    sys_proc = "aarch64" if arch == "arm64" else "x86_64"
    return f"""#!/usr/bin/env bash
set -euo pipefail

JOBS={jobs}
rm -rf /out/apfs-fuse /out/xsim_configd_host /out/darling-rootfs
mkdir -p /out/darling-rootfs /work/build-apfs /work/build-darling /work/build-adapters

echo "[1/3] Building apfs-fuse (-O2)..."
mkdir -p /work/build-darling /work/build-adapters
rm -rf /out/apfs-fuse /out/xsim_configd_host /out/xsim-adapters /out/darling-rootfs
cmake -G Ninja -S /src/apfs-fuse -B /work/build-apfs \
    -DCMAKE_BUILD_TYPE=Release \
    -DUSE_FUSE3=ON
cmake --build /work/build-apfs --target apfs-fuse -j "${{JOBS}}"
install -m 0755 /work/build-apfs/apfs-fuse /out/apfs-fuse

echo "[2/3] Building Darling core + cli;gui;gui_stubs + darlingserver + mldr (native Release -O2, {arch})..."
env -u CFLAGS -u CXXFLAGS -u CPPFLAGS -u LDFLAGS \
    cmake -G "Unix Makefiles" -S /src/darling -B /work/build-darling \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_SYSTEM_PROCESSOR={sys_proc} \
    -DCMAKE_INSTALL_PREFIX=/usr \
    -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DDEBIAN_PACKAGING=ON \
    -DJSC_UNIFIED_BUILD=ON \
    "-DCOMPONENTS=cli;gui;gui_stubs" \
    -DTARGET_i386=OFF \
    -DCMAKE_EXPORT_COMPILE_COMMANDS=ON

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

mkdir -p /out/darling-rootfs
for comp in {comp_list}; do
    echo "Installing Darling component: ${{comp}}"
    DESTDIR=/out/darling-rootfs cmake --install /work/build-darling --component "${{comp}}"
done

echo "[3/3] Building StackFlip kernel, display, helper, and networking adapters ({arch}, -O2)..."
python3 /work/build_adapters.py \
    --arch {arch} \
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
) -> None:
    """Run the offline builder container to populate context_dir."""
    del adapters_net_dir
    verify_apfs_fuse_submodule(forks_dir)
    context_dir.mkdir(parents=True, exist_ok=True)
    work_dir.mkdir(parents=True, exist_ok=True)

    build_script = work_dir / "build_inside_container.sh"
    build_script.write_text(
        render_in_container_build_script(jobs=jobs, arch=arch),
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


def build_runtime_image(
    *,
    engine: str,
    runtime_file: Path,
    runtime_tag: str,
    context_dir: Path,
    platform_name: str | None = None,
) -> str:
    """Build the lean runtime OCI image and return its image ID."""
    cmd = [
        engine,
        "build",
        "--network=host",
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
        "--arch",
        choices=tuple(ARCH_PLATFORMS),
        default="x86_64",
        help="Target container and adapter architecture (default: x86_64).",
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


def resolve_target_platform(arch: str, explicit_platform: str | None) -> str | None:
    """Resolve OCI --platform argument when requested or targeting non-host arch."""
    if explicit_platform:
        return explicit_platform
    host_arch = {"x86_64": "x86_64", "amd64": "x86_64", "aarch64": "arm64", "arm64": "arm64"}.get(
        platform.machine().lower()
    )
    if host_arch != arch:
        return ARCH_PLATFORMS[arch]
    return None


def main(argv: Sequence[str] | None = None) -> int:
    """Entrypoint for StackFlip XSim OCI image construction."""
    args = parse_args(argv)
    if args.jobs < 1:
        raise ValueError(f"--jobs must be >= 1, got {args.jobs}")
    if not CONFIGD_SOURCE.is_file():
        raise FileNotFoundError(f"missing migrated adapter source {CONFIGD_SOURCE}")
    build_adapters.verify_adapter_sources(ADAPTERS_DIR)

    check_disk_floor(args.build_dir, args.min_free_gib)

    milestone, pins = load_fork_pins(args.pins_file)
    if args.skip_fork_check:
        resolved_forks = {pin.name: pin.commit for pin in pins}
    else:
        resolved_forks = verify_forks(args.forks_dir.resolve(), pins)

    platform_name = resolve_target_platform(args.arch, args.platform)
    builder_file = OCI_DIR / "Builder.Containerfile"
    runtime_file = OCI_DIR / "Runtime.Containerfile"
    context_dir = args.build_dir / "context"
    work_dir = args.build_dir / "work"

    ensure_builder_image(
        args.engine,
        args.builder_tag,
        builder_file,
        platform_name=platform_name,
    )
    build_staged_artifacts(
        engine=args.engine,
        builder_tag=args.builder_tag,
        forks_dir=args.forks_dir.resolve(),
        adapters_net_dir=CONFIGD_SOURCE.parent,
        context_dir=context_dir,
        work_dir=work_dir,
        jobs=args.jobs,
        arch=args.arch,
        platform_name=platform_name,
    )

    image_id = build_runtime_image(
        engine=args.engine,
        runtime_file=runtime_file,
        runtime_tag=args.tag,
        context_dir=context_dir,
        platform_name=platform_name,
    )

    archive_sha256: str | None = None
    if args.export_oci_archive is not None:
        archive_sha256 = export_oci_archive(
            args.engine,
            args.tag,
            args.export_oci_archive,
        )

    adapters_manifest_path = context_dir / "xsim-adapters" / "adapters-manifest.json"
    provenance_path = context_dir / "xsim-adapters" / "xsim-provenance.json"
    adapters_manifest = json.loads(adapters_manifest_path.read_text(encoding="utf-8"))
    receipt = {
        "schema_version": 1,
        "milestone": milestone,
        "arch": args.arch,
        "platform": platform_name or ARCH_PLATFORMS[args.arch],
        "optimization": "-O2",
        "built_at_utc": datetime.now(UTC).isoformat(),
        "engine": args.engine,
        "builder_tag": args.builder_tag,
        "runtime_tag": args.tag,
        "runtime_image_id": image_id,
        "export_oci_archive": str(args.export_oci_archive) if args.export_oci_archive else None,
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
