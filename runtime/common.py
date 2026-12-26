"""Shared OCI, Mach-O, hashing, and disk-floor utilities for xsim runtime tooling."""

from __future__ import annotations

import hashlib
import os
import shutil
import struct
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

CONTAINER_SOCKET_MOUNT = "/run/xsim"
CONTAINER_RUNTIME_MOUNT = "/ios-mount"
CONTAINER_SESSION_MOUNT = "/var/lib/xsim/session"
CONTAINER_PREFIX_MOUNT = "/var/lib/xsim/session/prefix"
CONTAINER_CORESIM_MOUNT = "/var/lib/xsim/coresim"
CONTAINER_PREPARED_MOUNT = "/var/lib/xsim/prepared"
CONTAINER_OVERLAY_MOUNT = "/var/lib/xsim/overlay"
CONTAINER_DYLD_CACHE_MOUNT = "/var/lib/xsim/dyld-cache"
CONTAINER_BOOT_SCRIPT_MOUNT = "/usr/local/libexec/xsim/in_container_boot.py"
CONTAINER_BOOT_READINESS_MOUNT = "/usr/local/libexec/xsim/in_container_boot_readiness.py"

DEFAULT_IMAGE = "localhost/xsim-runtime:v1-dev"
DEFAULT_MIN_FREE_GIB = 20
MAX_DARLING_PREFIX_BYTES = 65

CONTAINER_SECURITY_FLAGS: tuple[str, ...] = (
    "--device",
    "/dev/fuse",
    "--cap-add",
    "SYS_ADMIN",
    "--cap-add",
    "SYS_PTRACE",
    "--cap-add",
    "SYS_NICE",
    "--security-opt",
    "apparmor=unconfined",
    "--security-opt",
    "seccomp=unconfined",
    "--shm-size",
    "2g",
    "--pids-limit",
    "8192",
)


def darwin_path(container_path: str) -> str:
    """Translate an absolute container path to its Darwin `/Volumes/SystemRoot` path."""
    if not container_path.startswith("/"):
        raise ValueError(f"Expected absolute container path, got {container_path!r}")
    return f"/Volumes/SystemRoot{container_path}"


def check_disk_floor(target_dir: Path, min_free_gib: int = DEFAULT_MIN_FREE_GIB) -> int:
    """Verify at least `min_free_gib` GiB are free on the target filesystem."""
    if min_free_gib < 1:
        raise ValueError(f"min_free_gib must be >= 1, got {min_free_gib}")
    probe = Path(target_dir).resolve()
    while not probe.exists() and probe != probe.parent:
        probe = probe.parent
    usage = shutil.disk_usage(probe)
    min_bytes = min_free_gib * (1024**3)
    if usage.free < min_bytes:
        free_gib = usage.free / (1024**3)
        raise RuntimeError(f"Insufficient free space at {probe}: {free_gib:.2f} GiB free, {min_free_gib} GiB required")
    return usage.free


def sha256_bytes(data: bytes) -> str:
    """Return lowercase hexadecimal SHA-256 of raw bytes."""
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    """Return lowercase hexadecimal SHA-256 of a file."""
    digest = hashlib.sha256()
    with Path(path).open("rb") as handle:
        while chunk := handle.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


@dataclass(frozen=True)
class MachOSegment:
    """64-bit Mach-O segment mapping."""

    name: str
    vm_addr: int
    vm_size: int
    file_offset: int
    file_size: int


class MachOImage:
    """Minimal bounds-checked 64-bit thin/fat Mach-O parser."""

    CPU_TYPE_X86_64 = 0x01000007
    CPU_TYPE_ARM64 = 0x0100000C
    MH_MAGIC_64 = 0xFEEDFACF
    FAT_MAGIC = 0xCAFEBABE
    LC_SEGMENT_64 = 0x19
    LC_UUID = 0x1B

    def __init__(self, data: bytes, cpu: int = CPU_TYPE_X86_64) -> None:
        raw = data
        if raw[:4] == struct.pack(">I", self.FAT_MAGIC):
            if len(raw) < 8:
                raise ValueError("Truncated fat Mach-O header")
            count = struct.unpack_from(">I", raw, 4)[0]
            if count > (len(raw) - 8) // 20:
                raise ValueError("Truncated fat architecture table")
            for idx in range(count):
                arch, _, offset, size, _ = struct.unpack_from(">5I", raw, 8 + 20 * idx)
                if arch == cpu:
                    if offset > len(raw) or size > len(raw) - offset:
                        raise ValueError("Fat slice extends past EOF")
                    raw = raw[offset : offset + size]
                    break
            else:
                raise ValueError(f"Requested CPU architecture {cpu:#x} missing from fat binary")

        if len(raw) < 32 or struct.unpack_from("<I", raw, 0)[0] != self.MH_MAGIC_64:
            raise ValueError("Expected little-endian 64-bit Mach-O slice")
        if struct.unpack_from("<I", raw, 4)[0] != cpu:
            raise ValueError("Unexpected Mach-O CPU architecture")

        self.data = raw
        self.ncmds, self.sizeofcmds = struct.unpack_from("<II", raw, 16)
        end = 32 + self.sizeofcmds
        if end > len(raw):
            raise ValueError("Load commands extend past EOF")

        self.commands: list[tuple[int, int, int]] = []
        self.segments: list[MachOSegment] = []
        cursor = 32
        for _ in range(self.ncmds):
            if end - cursor < 8:
                raise ValueError("Truncated Mach-O load command")
            cmd, cmdsize = struct.unpack_from("<II", raw, cursor)
            if cmdsize < 8 or cmdsize > end - cursor:
                raise ValueError(f"Invalid Mach-O load command size {cmdsize}")
            self.commands.append((cmd, cursor, cmdsize))
            if cmd == self.LC_SEGMENT_64:
                if cmdsize < 72:
                    raise ValueError("Truncated LC_SEGMENT_64")
                name = raw[cursor + 8 : cursor + 24].split(b"\0", 1)[0].decode("ascii", errors="replace")
                vm_addr, vm_size, file_off, file_size = struct.unpack_from("<4Q", raw, cursor + 24)
                if file_off > len(raw) or file_size > len(raw) - file_off or file_size > vm_size:
                    raise ValueError(f"Segment {name} outside file bounds")
                self.segments.append(MachOSegment(name, vm_addr, vm_size, file_off, file_size))
            cursor += cmdsize
        if cursor != end:
            raise ValueError("Mach-O load command cursor mismatch")

    @classmethod
    def open(cls, path: Path) -> MachOImage:
        return cls(Path(path).read_bytes())

    def extract_uuid(self) -> bytes:
        """Return the 16-byte `LC_UUID` payload."""
        for cmd, offset, size in self.commands:
            if cmd == self.LC_UUID:
                if size < 24:
                    raise ValueError("Truncated LC_UUID command")
                return self.data[offset + 8 : offset + 24]
        raise ValueError("LC_UUID load command not found")

    def file_offset(self, vm_address: int) -> int:
        """Translate a VM address backed by file data to a slice file offset."""
        for seg in self.segments:
            rel = vm_address - seg.vm_addr
            if 0 <= rel < seg.file_size:
                return seg.file_offset + rel
        raise ValueError(f"VM address {vm_address:#x} is not backed by file data")


def set_macho_platform(
    path: Path,
    platform: int,
    minos: int = 0x0D0000,
    sdk: int = 0x0D0000,
) -> None:
    """Rewrite platform load commands on a thin x86_64 or arm64 Mach-O binary to `LC_BUILD_VERSION`."""
    data = bytearray(Path(path).read_bytes())
    magic, cpu, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", data, 0)
    if magic != MachOImage.MH_MAGIC_64 or cpu not in (MachOImage.CPU_TYPE_X86_64, MachOImage.CPU_TYPE_ARM64):
        raise ValueError(f"{path} is not a thin x86_64 or arm64 Mach-O")

    platform_cmds = {0x24, 0x25, 0x2F, 0x30, 0x32}
    kept: list[bytes] = []
    cursor = 32
    end = 32 + sizeofcmds
    if end > len(data):
        raise ValueError(f"{path} load commands extend past EOF")
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack_from("<2I", data, cursor)
        if cmdsize < 8 or cursor + cmdsize > end:
            raise ValueError(f"{path} invalid load command at {cursor}")
        if cmd not in platform_cmds:
            kept.append(bytes(data[cursor : cursor + cmdsize]))
        cursor += cmdsize

    build_version = struct.pack("<6I", 0x32, 24, platform, minos, sdk, 0)
    new_cmds = b"".join(kept) + build_version
    span = max(sizeofcmds, len(new_cmds))
    if len(new_cmds) > sizeofcmds and any(data[32 + sizeofcmds : 32 + len(new_cmds)]):
        raise ValueError(f"{path} lacks header padding for LC_BUILD_VERSION")
    data[32 : 32 + span] = new_cmds.ljust(span, b"\x00")
    struct.pack_into("<II", data, 16, len(kept) + 1, len(new_cmds))
    Path(path).write_bytes(data)


def validate_session_id(session_id: str) -> str:
    """Ensure container session identifiers are safe ASCII tokens."""
    if not session_id or any(not (ch.isascii() and (ch.isalnum() or ch in "-_")) for ch in session_id):
        raise ValueError(f"Invalid session_id {session_id!r}")
    return session_id


def build_oci_run_argv(
    *,
    engine: str,
    image: str,
    session_id: str,
    mounts: Sequence[tuple[Path | str, str, str]],
    env_vars: Sequence[tuple[str, str]] = (),
    detach: bool = False,
    remove: bool = True,
    command: Sequence[str] = (),
) -> list[str]:
    """Construct consistent rootless Podman or non-privileged Docker `run` argv without GPUs."""
    if engine not in ("podman", "docker"):
        raise ValueError(f"Unsupported engine {engine!r}: expected 'podman' or 'docker'")
    sid = validate_session_id(session_id)
    argv: list[str] = [engine, "run"]
    if remove:
        argv.append("--rm")
    if detach:
        argv.append("-d")
    argv.extend(["--name", f"xsim-{sid}", "--user", "0:0", *CONTAINER_SECURITY_FLAGS])

    for host_path, container_path, mode in mounts:
        host_str = str(Path(host_path).resolve()) if not isinstance(host_path, str) else os.path.abspath(host_path)
        if mode not in ("ro", "rw"):
            raise ValueError(f"Unsupported bind mode {mode!r}")
        if not container_path.startswith("/"):
            raise ValueError(f"Container mount target must be absolute: {container_path!r}")
        if engine == "podman" and container_path == CONTAINER_SOCKET_MOUNT and mode == "rw":
            bind_opts = f"{mode},Z"
        else:
            bind_opts = mode
        argv.extend(["-v", f"{host_str}:{container_path}:{bind_opts}"])

    for key, val in env_vars:
        argv.extend(["-e", f"{key}={val}"])

    argv.append(image)
    argv.extend(command)
    return argv
