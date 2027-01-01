#!/usr/bin/env python3
"""Prepare a clean per-runtime workspace from a user-supplied iOS Simulator DMG or RuntimeRoot."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import plistlib
import re
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
from collections.abc import Iterable, Iterator, Mapping, Sequence
from concurrent.futures import FIRST_COMPLETED, Future, ThreadPoolExecutor, as_completed, wait
from pathlib import Path
from typing import Any, NamedTuple

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime import catalog_refresh, coresim_archive  # noqa: E402
from runtime.adhoc_codesign import sign_macho_adhoc  # noqa: E402
from runtime.common import (  # noqa: E402
    CONTAINER_DYLD_CACHE_MOUNT,
    CONTAINER_PREPARED_MOUNT,
    CONTAINER_RUNTIME_MOUNT,
    DEFAULT_IMAGE,
    DEFAULT_MIN_FREE_GIB,
    MachOImage,
    build_oci_run_argv,
    check_disk_floor,
    darwin_path,
    set_macho_platform,
    sha256_bytes,
    sha256_file,
)
from runtime.device_types import write_device_types  # noqa: E402
from runtime.phase_g_webinspector_bridge import compile_webinspector_bridge  # noqa: E402
from runtime.phase_g_xcuitest_bridge import compile_xcuitest_bridge  # noqa: E402
from runtime.phase_h_net_bridge import compile_net_proxy_bridge  # noqa: E402

CPU_TYPES = {"x86_64": 0x01000007, "arm64": 0x0100000C}


class TrampolineCallsites(NamedTuple):
    """The last 8 bytes of code before two calls in Apple's `launchd_sim_trampoline`, and their addresses."""

    special_addr: int
    special_bytes: bytes
    spawn_addr: int
    spawn_bytes: bytes


TRAMPOLINE_CALLSITES = {
    "x86_64": TrampolineCallsites(
        0x10000169A, bytes.fromhex("4489fee807020000"), 0x1000016EA, bytes.fromhex("4989d8e893010000")
    ),
    "arm64": TrampolineCallsites(
        0x100001858, bytes.fromhex("82008052b0000094"), 0x10000189C, bytes.fromhex("e40313aa8d000094")
    ),
}

SIM_SYSTEM_LIBS = (
    "libxsim_kernel_base.dylib",
    "libxsim_kernel.dylib",
    "libxsim_mk_timer.dylib",
    "libxsim_process.dylib",
    "libxsim_remap.dylib",
)

EXPECTED_SIM_KERNEL_EXPORTS = (
    "___init_libsystem_sim_kernel",
    "_getfsstat",
    "_stat",
    "_fstat",
    "_lstat",
    "_fstatat",
    "_getattrlistbulk",
)


class DyldCacheFormat(NamedTuple):
    """What Apple's cache builder writes for one architecture."""

    magic: bytes
    files: tuple[str, ...]


DYLD_CACHES = {
    "x86_64": DyldCacheFormat(
        b"dyld_v1  x86_64",
        tuple(f"dyld_sim_shared_cache_x86_64{end}" for end in ("", ".01", ".02", ".03", ".04", ".05", ".map")),
    ),
    # The larger address range of arm64 needs fewer files.
    "arm64": DyldCacheFormat(
        b"dyld_v1   arm64",
        tuple(f"dyld_sim_shared_cache_arm64{end}" for end in ("", ".01", ".map")),
    ),
}

ENTITLEMENTS_MAGIC = b"XSIM_ENTITLEMENTS_V1\n"
SLOT5_MAGIC = 0xFADE7171
SLOT7_MAGIC = 0xFADE7172
# A refresh reuses both indexes. When a change to their builder alters the contents,
# also raise the version in their headers or refreshed runtimes keep the old ones.
INO_INDEX_MAGIC = b"XSIMINO1"
INO_INDEX_HEADER_FMT = "<8sIIQQQ"
INO_INDEX_RECORD_FMT = "<QII"
RO_HASH_INDEX_MAGIC = b"XSIMROH1"
RO_HASH_INDEX_HEADER_FMT = "<8sII32sQQ"
RO_HASH_INDEX_RECORD_FMT = "<QqqqqqQQ32s32s"


def find_llvm_tool(preferred_names: Sequence[str], fallback_paths: Sequence[str] = ()) -> str:
    """Locate an LLVM binary on PATH or standard distro paths."""
    for name in preferred_names:
        found = shutil.which(name)
        if found:
            return found
    for raw in fallback_paths:
        candidate = Path(raw)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    raise FileNotFoundError(f"Required LLVM tool not found: {list(preferred_names)}")


def bridge_tool(name: str) -> str:
    """Prefer LLVM 21 even if PATH also contains an older, unversioned linker."""
    explicit = os.environ.get("XSIM_LLVM_BIN_DIR", "").strip()
    if explicit:
        return find_llvm_tool((str(Path(explicit) / f"{name}-21"), str(Path(explicit) / name)))
    candidates = (f"{name}-21", f"/usr/lib/llvm-21/bin/{name}")
    if name == "ld64.lld":
        candidates += (name,)
    return find_llvm_tool(candidates)


def make_tree_readonly(root: Path) -> None:
    """Recursively clear write bits on regular files and directories without following symlinks."""
    for dirpath, _, filenames in os.walk(root, topdown=False, followlinks=False):
        d = Path(dirpath)
        for name in filenames:
            p = d / name
            if p.is_symlink():
                continue
            mode = p.lstat().st_mode & 0o7777
            os.chmod(p, mode & ~0o222)
        dmode = d.lstat().st_mode & 0o7777
        os.chmod(d, dmode & ~0o222)


def make_tree_writable_for_replace(root: Path) -> None:
    """Restore owner write bits top-down so a clean rebuild/removal can proceed."""
    if not root.exists():
        return
    for dirpath, _, filenames in os.walk(root, topdown=True, followlinks=False):
        d = Path(dirpath)
        if not d.is_symlink():
            dmode = d.lstat().st_mode & 0o7777
            os.chmod(d, dmode | 0o700)
        for name in filenames:
            p = d / name
            if not p.is_symlink():
                mode = p.lstat().st_mode & 0o7777
                os.chmod(p, mode | 0o200)


def build_sim_kernel_tbd(exports_trie_text: str, install_name: str, arch: str = "x86_64") -> tuple[str, list[str]]:
    """Parse `llvm-objdump --exports-trie` output and generate a TAPI v4 `.tbd` re-export stub."""
    names = re.findall(r"^0x[0-9A-Fa-f]+\s+(\S+)", exports_trie_text, re.MULTILINE)
    unique_names = list(dict.fromkeys(names))
    if "___init_libsystem_sim_kernel" not in unique_names:
        raise ValueError("Supplied libsystem_sim_kernel.dylib lacks ___init_libsystem_sim_kernel")
    tbd = (
        "--- !tapi-tbd\n"
        "tbd-version: 4\n"
        f"targets: [ {arch}-macos ]\n"
        f"install-name: {json.dumps(install_name)}\n"
        "exports:\n"
        f"  - targets: [ {arch}-macos ]\n"
        f"    symbols: [ {', '.join(unique_names)} ]\n"
        "...\n"
    )
    return tbd, unique_names


def extract_trampoline_macros(trampoline_bytes: bytes, arch: str = "x86_64") -> tuple[list[str], dict[str, str]]:
    """Validate Apple `launchd_sim_trampoline` UUID + callsites and emit compiler defines."""
    sites = TRAMPOLINE_CALLSITES[arch]
    image = MachOImage(trampoline_bytes, CPU_TYPES[arch])
    tramp_uuid = image.extract_uuid()
    special_off = image.file_offset(sites.special_addr)
    spawn_off = image.file_offset(sites.spawn_addr)
    actual_special = image.data[special_off : special_off + 8]
    actual_spawn = image.data[spawn_off : spawn_off + 8]
    if actual_special != sites.special_bytes or actual_spawn != sites.spawn_bytes:
        raise ValueError(
            "Supplied launchd_sim_trampoline ABI does not match expected SETEXEC callsites: "
            f"special={actual_special.hex()} spawn={actual_spawn.hex()}"
        )
    spawn_return = hex((sites.spawn_addr + 8) & 0xFFFFFFFF)
    macros = [
        "-DXSIM_TRAMPOLINE_UUID=" + ",".join(hex(b) for b in tramp_uuid),
        "-DXSIM_TRAMPOLINE_SPAWN_CALLSITE=" + ",".join(hex(b) for b in actual_spawn),
        f"-DXSIM_TRAMPOLINE_SPAWN_RETURN={spawn_return}",
    ]
    if arch != "x86_64":
        macros += [
            "-DXSIM_TRAMPOLINE_SPECIAL_CALLSITE=" + ",".join(hex(b) for b in actual_special),
            f"-DXSIM_TRAMPOLINE_SPECIAL_RETURN={hex((sites.special_addr + 8) & 0xFFFFFFFF)}",
        ]
    meta = {
        ("x86_uuid" if arch == "x86_64" else "uuid"): tramp_uuid.hex(),
        "special_addr": hex(sites.special_addr),
        "spawn_addr": hex(sites.spawn_addr),
        "spawn_return_offset": spawn_return,
    }
    if arch != "x86_64":
        meta["arch"] = arch
    return macros, meta


def sysroot_arch(sysroot_dir: Path) -> str:
    """Return the simulator architecture that the image's Darling libraries were built for."""
    library = sysroot_dir / "usr/lib/system/libxsim_kernel.dylib"
    with library.open("rb") as handle:
        header = handle.read(8)
    if len(header) == 8:
        magic, cpu = struct.unpack("<2I", header)
        for arch, cpu_type in CPU_TYPES.items():
            if magic == MachOImage.MH_MAGIC_64 and cpu == cpu_type:
                return arch
    raise ValueError(f"Expected a thin x86_64 or arm64 Mach-O library: {library}")


def _macho_slices(header: bytes) -> dict[int, int]:
    """Return where each CPU type starts in a thin or universal Mach-O file; empty when it is neither or cut short."""
    if len(header) < 8:
        return {}
    magic, cpu = struct.unpack_from("<2I", header)
    if magic == MachOImage.MH_MAGIC_64:
        return {cpu: 0}
    magic, count = struct.unpack_from(">2I", header)
    if magic != 0xCAFEBABE or len(header) < 8 + 20 * count:
        return {}
    entries = [struct.unpack_from(">3I", header, 8 + 20 * index) for index in range(count)]
    return {cpu: offset for cpu, _, offset in reversed(entries)}


def display_arch(sysroot_dir: Path) -> str:
    """Return the architecture of the display and input programs that run beside the simulator.

    They load Apple's macOS frameworks, which have x86_64 and arm64e slices only, so they are x86_64 wherever the
    image's Darling runs that, also next to an arm64 simulator.
    """
    library = sysroot_dir / "usr/lib/libSystem.B.dylib"
    with library.open("rb") as handle:
        cpus = _macho_slices(handle.read(4096))
    for arch in ("x86_64", "arm64"):
        if CPU_TYPES[arch] in cpus:
            return arch
    raise ValueError(f"Expected an x86_64 or arm64 Mach-O library: {library}")


def _is_hex(value: str, length: int) -> bool:
    return len(value) == length and all(c in "0123456789abcdef" for c in value)


def verify_and_install_catalog_v2(
    catalog_dir: Path, out_catalog_dir: Path, *, launchd_sim: Path | None = None
) -> dict[str, object]:
    """Validate XSIM_CATALOG_V2 (`server.v2.tsv` + `entitlements.bin`) and install `0444` copies."""
    catalog_dir = Path(catalog_dir)
    tsv_src = catalog_dir / "server.v2.tsv"
    ent_src = catalog_dir / "entitlements.bin"
    if not tsv_src.is_file() or not ent_src.is_file():
        raise FileNotFoundError(f"Expected server.v2.tsv and entitlements.bin in {catalog_dir}")

    with tsv_src.open("rb") as source:
        tsv_bytes = source.read(4 * 1024 * 1024)
    with ent_src.open("rb") as source:
        ent_bytes = source.read(32 * 1024 * 1024 + 1)
    if not tsv_bytes or len(tsv_bytes) >= 4 * 1024 * 1024:
        raise ValueError(f"Unexpected server.v2.tsv size: {len(tsv_bytes)}")
    if not ent_bytes or len(ent_bytes) > 32 * 1024 * 1024:
        raise ValueError(f"Unexpected entitlements.bin size: {len(ent_bytes)}")
    if not ent_bytes.startswith(ENTITLEMENTS_MAGIC):
        raise ValueError("entitlements.bin missing XSIM_ENTITLEMENTS_V1 header")

    lines = tsv_bytes.decode("utf-8").splitlines()
    if not lines:
        raise ValueError("Empty server.v2.tsv")
    header = lines[0].split("\t")
    if len(header) != 3 or header[0] != "XSIM_CATALOG_V2":
        raise ValueError(f"Invalid XSIM_CATALOG_V2 header: {lines[0]!r}")
    gen_sha, ent_sha = header[1], header[2]
    if not _is_hex(gen_sha, 64) or not _is_hex(ent_sha, 64):
        raise ValueError("Malformed SHA-256 in XSIM_CATALOG_V2 header")

    prefix = ENTITLEMENTS_MAGIC + gen_sha.encode("ascii") + b"\n"
    if not ent_bytes.startswith(prefix):
        raise ValueError("entitlements.bin generation does not match server.v2.tsv")
    actual_ent_sha = sha256_bytes(ent_bytes)
    if actual_ent_sha != ent_sha:
        raise ValueError(f"entitlements.bin SHA mismatch: header={ent_sha}, actual={actual_ent_sha}")

    if len(lines) < 2:
        raise ValueError("Signature catalog contains no records")
    for line_no, raw_line in enumerate(lines[1:], start=2):
        fields = raw_line.split("\t")
        if len(fields) != 24:
            raise ValueError(f"Line {line_no}: expected 24 fields, got {len(fields)}")
        if not (_is_hex(fields[0], 64) and _is_hex(fields[1], 64) and _is_hex(fields[6], 40)):
            raise ValueError(f"Line {line_no}: invalid image/slice/cdhash digest")
        if not (_is_hex(fields[9], 64) and _is_hex(fields[10], 64) and _is_hex(fields[11], 64)):
            raise ValueError(f"Line {line_no}: invalid verdict/policy/validator digest")
        file_size, offset, size, code_limit = map(int, fields[2:6])
        if offset < 0 or offset + size > file_size or not 0 < code_limit <= size:
            raise ValueError(f"Line {line_no}: invalid image slice or code limit")
        if not fields[7]:
            raise ValueError(f"Line {line_no}: empty bundle identifier")
        for idx, magic in ((12, SLOT5_MAGIC), (15, SLOT7_MAGIC), (18, None), (21, None)):
            off = int(fields[idx])
            length = int(fields[idx + 1])
            blob_sha = fields[idx + 2]
            if length == 0:
                if off != 0 or blob_sha != "-":
                    raise ValueError(f"Line {line_no}: invalid empty span at col {idx}")
                continue
            if not _is_hex(blob_sha, 64):
                raise ValueError(f"Line {line_no}: invalid blob sha at col {idx}")
            if off < len(prefix) or length < 0 or off > len(ent_bytes) or length > len(ent_bytes) - off:
                raise ValueError(f"Line {line_no}: span out of entitlements.bin bounds")
            blob = ent_bytes[off : off + length]
            if sha256_bytes(blob) != blob_sha:
                raise ValueError(f"Line {line_no}: blob SHA mismatch at col {idx}")
            if magic is not None and (len(blob) < 8 or struct.unpack_from(">II", blob, 0) != (magic, length)):
                raise ValueError(f"Line {line_no}: invalid slot magic {magic:#x} at col {idx}")

    if launchd_sim is not None:
        # A consistent pair can still belong to another runtime build. This checks
        # membership only. The catalog producer must validate the signatures.
        info = launchd_sim.stat()
        candidates = _catalog_candidates(lines[1:]).get(info.st_size)
        if candidates is None or _hash_candidate(launchd_sim, info, candidates) is None:
            raise ValueError("Signature catalog does not match this runtime's launchd_sim image and slice")

    make_tree_writable_for_replace(out_catalog_dir)
    if out_catalog_dir.exists():
        shutil.rmtree(out_catalog_dir)
    out_catalog_dir.mkdir(parents=True, exist_ok=True)
    tsv_dst = out_catalog_dir / "server.v2.tsv"
    ent_dst = out_catalog_dir / "entitlements.bin"
    tsv_dst.write_bytes(tsv_bytes)
    ent_dst.write_bytes(ent_bytes)
    os.chmod(tsv_dst, 0o444)
    os.chmod(ent_dst, 0o444)
    os.chmod(out_catalog_dir, 0o555)
    return {
        "catalog_path": str(tsv_dst),
        "catalog_sha256": sha256_bytes(tsv_bytes),
        "entitlements_path": str(ent_dst),
        "entitlements_sha256": actual_ent_sha,
        "generation_sha256": gen_sha,
        "record_count": len(lines) - 1,
    }


_MAX_WORKERS = 8
_HASH_WORKERS = min(_MAX_WORKERS, os.cpu_count() or 4)
_HASH_CHUNK_BYTES = 256 * 1024
_PENDING_PER_WORKER = 2
_Slice = tuple[int, int]
_ImageRecords = dict[bytes, tuple[bytes, int, int]]
_InoEntries = list[tuple[int, bytes]]
_HashRow = tuple[int, int, int, int, int, int, int, int, bytes, bytes]


class _Candidates(NamedTuple):
    by_image: _ImageRecords
    spans: set[_Slice]


def _cached_ino_index(out_path: Path, root_ino: int) -> dict[str, object] | None:
    if not out_path.is_file():
        return None
    header = struct.Struct(INO_INDEX_HEADER_FMT)
    try:
        with out_path.open("rb") as fh:
            magic, version, reserved, cached_root, count, strings = header.unpack(fh.read(header.size))
        expected = header.size + count * struct.calcsize(INO_INDEX_RECORD_FMT) + strings
        if (
            (magic, version, reserved) == (INO_INDEX_MAGIC, 1, 0)
            and cached_root == root_ino
            and out_path.stat().st_size == expected
        ):
            return {"path": str(out_path), "root_ino": root_ino, "entry_count": count, "size_bytes": expected}
    except (OSError, struct.error):
        pass
    return None


def _cached_ro_index(out_path: Path, root_ino: int, generation: bytes) -> dict[str, object] | None:
    if not out_path.is_file():
        return None
    header = struct.Struct(RO_HASH_INDEX_HEADER_FMT)
    try:
        with out_path.open("rb") as fh:
            magic, version, reserved, cached_gen, cached_root, count = header.unpack(fh.read(header.size))
        expected = header.size + count * struct.calcsize(RO_HASH_INDEX_RECORD_FMT)
        if (
            (magic, version, reserved) == (RO_HASH_INDEX_MAGIC, 1, 0)
            and cached_gen == generation
            and cached_root == root_ino
            and out_path.stat().st_size == expected
        ):
            return {
                "path": str(out_path),
                "sha256": sha256_file(out_path),
                "record_count": count,
                "size_bytes": expected,
            }
    except (OSError, struct.error):
        pass
    return None


def _write_ino_index(out_path: Path, root_ino: int, entries: _InoEntries) -> dict[str, object]:
    header_struct = struct.Struct(INO_INDEX_HEADER_FMT)
    rec_struct = struct.Struct(INO_INDEX_RECORD_FMT)
    entries.sort()
    count = len(entries)
    rec_buf = bytearray(count * rec_struct.size)
    str_parts: list[bytes] = []
    offset = 0
    for idx, (ino, rel) in enumerate(entries):
        rec_struct.pack_into(rec_buf, idx * rec_struct.size, ino, offset, len(rel))
        str_parts.append(rel)
        offset += len(rel) + 1
    str_blob = b"\x00".join(str_parts) + b"\x00"
    strings_bytes = len(str_blob)
    header_bytes = header_struct.pack(INO_INDEX_MAGIC, 1, 0, root_ino, count, strings_bytes)
    total_bytes = len(header_bytes) + len(rec_buf) + strings_bytes

    out_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = out_path.with_suffix(".bin.tmp")
    if tmp_path.exists():
        os.chmod(tmp_path, 0o600)
    with tmp_path.open("wb") as fh:
        fh.write(header_bytes)
        fh.write(rec_buf)
        fh.write(str_blob)
    os.chmod(tmp_path, 0o444)
    os.replace(tmp_path, out_path)
    return {
        "path": str(out_path),
        "root_ino": root_ino,
        "entry_count": count,
        "size_bytes": total_bytes,
    }


def _write_ro_index(out_path: Path, root_ino: int, gen_bytes: bytes, rows: list[_HashRow]) -> dict[str, object]:
    header_struct = struct.Struct(RO_HASH_INDEX_HEADER_FMT)
    rec_struct = struct.Struct(RO_HASH_INDEX_RECORD_FMT)
    rows.sort(key=lambda r: (r[0], r[6], r[7]))
    header_bytes = header_struct.pack(RO_HASH_INDEX_MAGIC, 1, 0, gen_bytes, root_ino, len(rows))
    rec_buf = bytearray(len(rows) * rec_struct.size)
    for idx, row in enumerate(rows):
        rec_struct.pack_into(rec_buf, idx * rec_struct.size, *row)
    payload = header_bytes + rec_buf

    out_path.parent.mkdir(parents=True, exist_ok=True)
    parent_mode = out_path.parent.stat().st_mode & 0o7777
    restored_parent = (parent_mode & 0o200) == 0
    if restored_parent:
        os.chmod(out_path.parent, parent_mode | 0o700)
    try:
        tmp_path = out_path.with_suffix(".bin.tmp")
        if tmp_path.exists():
            os.chmod(tmp_path, 0o600)
        tmp_path.write_bytes(payload)
        os.chmod(tmp_path, 0o444)
        os.replace(tmp_path, out_path)
    finally:
        if restored_parent:
            os.chmod(out_path.parent, parent_mode)

    return {
        "path": str(out_path),
        "sha256": sha256_bytes(payload),
        "record_count": len(rows),
        "size_bytes": len(payload),
    }


def _hash_file_full_and_slices(
    path: Path, slices: Iterable[_Slice], *, file_size: int
) -> tuple[bytes, dict[_Slice, bytes]]:
    """Hash every distinct requested extent in the same forward pass as the image."""
    spans = set(slices)
    full = (0, file_size)
    partial = spans - {full}
    for offset, size in spans:
        if offset < 0 or size < 0 or offset + size > file_size:
            raise OSError(f"Slice ({offset}, {size}) out of range for {path} ({file_size} bytes)")
    image = hashlib.sha256()
    hashers = {span: hashlib.sha256() for span in partial}
    pos = 0
    with path.open("rb") as fh:
        while chunk := fh.read(_HASH_CHUNK_BYTES):
            image.update(chunk)
            end = pos + len(chunk)
            for (offset, size), hasher in hashers.items():
                lo, hi = max(pos, offset), min(end, offset + size)
                if lo < hi:
                    hasher.update(memoryview(chunk)[lo - pos : hi - pos])
            pos = end
    if pos < file_size:
        raise OSError(f"Unexpected EOF hashing {path}")
    digest = image.digest()
    results = {span: hasher.digest() for span, hasher in hashers.items()}
    if full in spans:
        results[full] = digest
    return digest, results


def _hash_file_full_and_slice(
    path: Path,
    slice_offset: int,
    slice_size: int,
    *,
    file_size: int,
) -> tuple[bytes, bytes]:
    span = slice_offset, slice_size
    image, digests = _hash_file_full_and_slices(path, (span,), file_size=file_size)
    return image, digests[span]


def _read_catalog(catalog_tsv: Path) -> tuple[bytes, list[str]]:
    tsv_lines = catalog_tsv.read_text(encoding="utf-8").splitlines()
    if not tsv_lines:
        raise ValueError(f"Empty catalog TSV: {catalog_tsv}")
    hdr_fields = tsv_lines[0].split("\t")
    if len(hdr_fields) < 2 or hdr_fields[0] not in {"XSIM_CATALOG_V1", "XSIM_CATALOG_V2"}:
        raise ValueError(f"Invalid catalog TSV header in {catalog_tsv}: {tsv_lines[0]!r}")
    gen_hex = hdr_fields[1]
    if not _is_hex(gen_hex, 64):
        raise ValueError(f"Malformed catalog generation SHA-256 in {catalog_tsv}")
    return bytes.fromhex(gen_hex), tsv_lines[1:]


def _catalog_candidates(lines: list[str]) -> dict[int, _Candidates]:
    # Multiple rows can share an image. The last row for each (size, image) wins.
    records_by_size: dict[int, _ImageRecords] = {}
    for raw_line in lines:
        if not raw_line:
            continue
        fields = raw_line.split("\t")
        if len(fields) < 6:
            continue
        img_hex, slc_hex = fields[0], fields[1]
        if not _is_hex(img_hex, 64) or not _is_hex(slc_hex, 64):
            continue
        fsize = int(fields[2])
        soff = int(fields[3])
        ssize = int(fields[4])
        records_by_size.setdefault(fsize, {})[bytes.fromhex(img_hex)] = (bytes.fromhex(slc_hex), soff, ssize)
    # Defer bad ranges until the image matches. Unrelated files can have the same size.
    return {
        size: _Candidates(images, {(off, n) for _, off, n in images.values() if 0 <= off <= off + n <= size})
        for size, images in records_by_size.items()
    }


def _hash_candidate(path: Path, st: os.stat_result, candidates: _Candidates) -> _HashRow | None:
    image, digests = _hash_file_full_and_slices(path, candidates.spans, file_size=st.st_size)
    matched = candidates.by_image.get(image)
    if matched is None:
        return None
    expected, off, size = matched
    digest = digests.get((off, size))
    if digest is None:
        raise OSError(f"Slice ({off}, {size}) out of range for {path} ({st.st_size} bytes)")
    if digest != expected:
        return None
    mt_sec, mt_ns = divmod(st.st_mtime_ns, 1_000_000_000)
    ct_sec, ct_ns = divmod(st.st_ctime_ns, 1_000_000_000)
    return (st.st_ino, st.st_size, mt_sec, mt_ns, ct_sec, ct_ns, off, size, image, digest)


def _walk_runtime(
    runtime_root: Path,
    entries: _InoEntries | None,
    records_by_size: dict[int, _Candidates],
    inventory: catalog_refresh.Inventory | None,
) -> Iterator[tuple[Path, os.stat_result, _Candidates]]:
    """Collect raw relative paths if needed and yield only files worth hashing."""
    for item, prefix in catalog_refresh.walk(runtime_root, inventory):
        if entries is not None:
            entries.append((item.inode(), prefix + item.name))
        if records_by_size and item.is_file(follow_symlinks=False):
            st = item.stat(follow_symlinks=False)
            if candidates := records_by_size.get(st.st_size):
                yield Path(os.fsdecode(item.path)), st, candidates


def _scan_runtime(
    runtime_root: Path,
    entries: _InoEntries | None,
    records_by_size: dict[int, _Candidates],
    max_workers: int,
    inventory: catalog_refresh.Inventory | None = None,
) -> list[_HashRow]:
    """Bound both the worker count and queued files, even on very large trees."""
    workers = min(_MAX_WORKERS, max_workers)
    # Keep traversal order for ties in the stable (ino, offset, size) sort.
    results: list[_HashRow | None] = []
    pending: dict[Future[_HashRow | None], int] = {}
    links: dict[tuple[int, int], int] = {}
    aliases: list[tuple[int, int]] = []

    def collect(done: Iterable[Future[_HashRow | None]]) -> None:
        for job in done:
            results[pending.pop(job)] = job.result()

    pool = ThreadPoolExecutor(max_workers=workers)
    try:
        for path, st, candidates in _walk_runtime(runtime_root, entries, records_by_size, inventory):
            slot = len(results)
            results.append(None)
            if st.st_nlink > 1:
                # One record per directory entry, one read per underlying file.
                original = links.setdefault((st.st_dev, st.st_ino), slot)
                if original != slot:
                    aliases.append((slot, original))
                    continue
            pending[pool.submit(_hash_candidate, path, st, candidates)] = slot
            if len(pending) >= workers * _PENDING_PER_WORKER:
                done, _ = wait(pending, return_when=FIRST_COMPLETED)
                collect(done)
        collect(as_completed(pending))
    finally:
        pool.shutdown(cancel_futures=True)
    for slot, original in aliases:
        results[slot] = results[original]
    return [row for row in results if row is not None]


def build_runtime_ino_index(
    runtime_root: Path,
    out_path: Path,
    *,
    force: bool = False,
) -> dict[str, object]:
    """Build or reuse sorted binary inode->relative-path index (`XSIMINO1`) for `RuntimeRoot`."""
    runtime_root = Path(runtime_root).resolve()
    out_path = Path(out_path)
    root_ino = runtime_root.stat().st_ino
    if not force and (cached := _cached_ino_index(out_path, root_ino)) is not None:
        return cached
    entries = [(root_ino, b"")]
    _scan_runtime(runtime_root, entries, {}, _HASH_WORKERS)
    return _write_ino_index(out_path, root_ino, entries)


def build_ro_hash_index(
    runtime_root: Path,
    catalog_tsv: Path,
    out_path: Path,
    *,
    force: bool = False,
) -> dict[str, object]:
    """Build or reuse pinned binary RO executable SHA-256 index (`XSIMROH1`) for `SignatureCatalog`."""
    runtime_root = Path(runtime_root).resolve()
    out_path = Path(out_path)
    generation, lines = _read_catalog(Path(catalog_tsv))
    root_ino = runtime_root.stat().st_ino
    if not force and (cached := _cached_ro_index(out_path, root_ino, generation)) is not None:
        return cached
    rows = _scan_runtime(runtime_root, None, _catalog_candidates(lines), _HASH_WORKERS)
    return _write_ro_index(out_path, root_ino, generation, rows)


def build_runtime_indexes(
    runtime_root: Path,
    catalog_tsv: Path,
    ino_out_path: Path,
    ro_out_path: Path,
    *,
    force: bool = False,
    max_workers: int = _HASH_WORKERS,
    inventory: catalog_refresh.Inventory | None = None,
) -> tuple[dict[str, object], dict[str, object]]:
    """Reuse valid indexes independently and build missing ones in a single walk."""
    runtime_root = Path(runtime_root).resolve()
    ino_out_path, ro_out_path = Path(ino_out_path), Path(ro_out_path)
    generation, lines = _read_catalog(Path(catalog_tsv))
    root_ino = runtime_root.stat().st_ino
    ino = None if force else _cached_ino_index(ino_out_path, root_ino)
    ro = None if force else _cached_ro_index(ro_out_path, root_ino, generation)
    if ino is not None and ro is not None:
        return ino, ro

    entries = [(root_ino, b"")] if ino is None else None
    records = _catalog_candidates(lines) if ro is None else {}
    rows = _scan_runtime(runtime_root, entries, records, max_workers, inventory)
    if ro is None:
        ro = _write_ro_index(ro_out_path, root_ino, generation, rows)
    if entries is not None:
        ino = _write_ino_index(ino_out_path, root_ino, entries)
    assert ino is not None
    return ino, ro


def describe_devices(root: Path, device_profile: Path | None, version: str = "") -> dict[str, object]:
    """Choose the device type that a simulator gets by default, from the ones below `root`."""
    root = Path(root).resolve()
    if device_profile is None:
        devicetypes = root / "Library/Developer/CoreSimulator/Profiles/DeviceTypes"
        preferred = devicetypes / "iPhone 17e.simdevicetype/Contents/Resources/profile.plist"
        if preferred.is_file():
            device_profile = preferred
        else:
            candidates = sorted(devicetypes.glob("*.simdevicetype/Contents/Resources/profile.plist"))
            if not candidates:
                raise FileNotFoundError(f"No profile.plist found under {devicetypes}")
            device_profile = candidates[0]
    else:
        device_profile = Path(device_profile).resolve()
        if not device_profile.is_file():
            raise FileNotFoundError(f"Missing device profile plist: {device_profile}")
        if not device_profile.is_relative_to(root):
            raise ValueError(f"Device profile {device_profile} must live under --coresim-root {root}")

    profile = plistlib.loads(device_profile.read_bytes())
    return {
        "coresim_root": str(root),
        "coresimulator_version": version,
        "device_profile_rel": str(device_profile.relative_to(root)),
        "device_profile_sha256": sha256_file(device_profile),
        "device_type_name": device_profile.parent.parent.parent.name.removesuffix(".simdevicetype"),
        "model_identifier": str(profile.get("modelIdentifier", "")),
    }


def verify_coresim_root(coresim_root: Path, device_profile: Path | None) -> dict[str, object]:
    """Verify user-supplied CoreSimulator frameworks and device type profile exist readably."""
    coresim_root = Path(coresim_root).resolve()
    host_sfb = (
        coresim_root
        / "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Frameworks"
        / "SimFramebuffer.framework/Versions/A/SimFramebuffer"
    )
    sim_sfb = (
        coresim_root
        / "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources"
        / "Platforms/iphoneos/Library/PrivateFrameworks/SimFramebuffer.framework/SimFramebuffer"
    )
    sim_hid = (
        coresim_root
        / "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources"
        / "Platforms/iphoneos/Library/Frameworks/SimulatorHID.framework"
    )
    coresim_info = (
        coresim_root / "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Info.plist"
    )
    for required in (host_sfb, sim_sfb, coresim_info):
        if not required.is_file():
            raise FileNotFoundError(f"Missing CoreSimulator binary/resource: {required}")
    if not (sim_hid / "SimulatorHID").is_file():
        raise FileNotFoundError(f"Missing SimulatorHID binary under: {sim_hid}")

    cs_info = plistlib.loads(coresim_info.read_bytes())
    return describe_devices(coresim_root, device_profile, str(cs_info.get("CFBundleVersion", "")))


def verify_dyld_cache_dir(dyld_cache_dir: Path | None) -> dict[str, object] | None:
    """Validate an optional uncompressed `dyld_sim_shared_cache_<arch>*` directory of one architecture."""
    if dyld_cache_dir is None:
        return None
    cache_dir = Path(dyld_cache_dir).resolve()
    if not cache_dir.is_dir():
        raise FileNotFoundError(f"Missing dyld shared cache dir: {cache_dir}")
    found = [arch for arch, cache in DYLD_CACHES.items() if (cache_dir / cache.files[0]).is_file()]
    if not found:
        raise FileNotFoundError(f"Missing dyld shared cache file: {cache_dir}/dyld_sim_shared_cache_<arch>")
    if len(found) > 1:
        raise ValueError(f"dyld shared cache dir mixes {' and '.join(found)}: {cache_dir}")
    files: dict[str, int] = {}
    for rel in DYLD_CACHES[found[0]].files:
        p = cache_dir / rel
        if not p.is_file() or p.stat().st_size == 0:
            raise FileNotFoundError(f"Missing or empty dyld shared cache file: {p}")
        files[rel] = p.stat().st_size
    return {"path": str(cache_dir), "arch": found[0], "files": files}


DYLD_CACHE_VERIFY_PATHS = (
    "/usr/lib/libobjc.A.dylib",
    "/usr/lib/system/libdyld.dylib",
)
DYLD_SIM_RESOURCES_FILES = (
    "update_dyld_sim_shared_cache",
    "dylib-order.txt",
    "dirty-data-segments-order.txt",
)


class CachedImage(NamedTuple):
    """A library in the shared cache, and the file it was made from."""

    address: int
    mtime: int
    inode: int


def dyld_cache_images(header_path: Path, arch: str) -> dict[str, CachedImage]:
    """Return the libraries of a shared cache by their paths."""
    if not header_path.is_file():
        raise FileNotFoundError(f"Missing dyld shared cache header: {header_path}")
    with header_path.open("rb") as fh:
        hdr = fh.read(512)
        if len(hdr) < 512 or not hdr.startswith(DYLD_CACHES[arch].magic):
            raise ValueError(f"Unexpected dyld cache header magic in {header_path}: {hdr[:16]!r}")
        images_off, images_cnt = struct.unpack_from("<2I", hdr, 0x1C0)
        if images_off == 0 or images_cnt == 0:
            images_off, images_cnt = struct.unpack_from("<2I", hdr, 0x18)
        if images_off == 0 or images_cnt == 0:
            raise ValueError(f"Missing image table offsets in {header_path}")

        fh.seek(images_off)
        table = fh.read(images_cnt * 32)
        if len(table) != images_cnt * 32:
            raise ValueError(f"Truncated image table in {header_path}")
        images: dict[str, CachedImage] = {}
        for address, mtime, inode, path_off, _ in struct.iter_unpack("<QQQII", table):
            fh.seek(path_off)
            path = fh.read(1024).split(b"\x00", 1)[0].decode("utf-8", errors="replace")
            images[path] = CachedImage(address, mtime, inode)
    return images


# These come from the image, not from the iOS runtime.
HOST_LIBRARIES = tuple(f"/usr/lib/system/libsystem_{name}.dylib" for name in ("kernel", "platform", "pthread"))
UUID_COMMAND = re.compile(rb"\x1b\x00{3}\x18\x00{3}(.{16})", re.DOTALL)
LOAD_COMMANDS_LIMIT = 32 * 1024


def image_host_libraries(darling_root: Path, arch: str) -> dict[str, str]:
    """Return the UUIDs of the image's libraries that belong in the shared cache."""
    # Apple's builder excludes libraries that interpose. Without the kernel it drops every dependent library too.
    # Match the fixed-width section and segment names together in the Mach-O load commands.
    interposes = struct.pack("<16s16s", b"__interpose", b"__DATA")
    uuids: dict[str, str] = {}
    for library in HOST_LIBRARIES:
        path = darling_root / library.lstrip("/")
        with path.open("rb") as fh:
            # An image for arm64 on an x86_64 computer has universal libraries.
            start = _macho_slices(fh.read(4096)).get(CPU_TYPES[arch], 0)
            fh.seek(start)
            if library == HOST_LIBRARIES[0] and interposes in fh.read(LOAD_COMMANDS_LIMIT):
                return {}
        uuids[library] = _library_uuid(path, start)
    return uuids


def _library_uuid(path: Path, offset: int) -> str:
    with path.open("rb") as fh:
        fh.seek(offset)
        found = UUID_COMMAND.search(fh.read(LOAD_COMMANDS_LIMIT))
    if found is None:
        raise ValueError(f"No UUID in the library at offset {offset} of {path}")
    return found[1].hex()


def cached_host_libraries(cache_dir: Path, arch: str, expected: dict[str, str]) -> dict[str, dict[str, object]]:
    """Return how the cache identifies the `expected` libraries, or nothing when it holds others."""
    if not expected:
        return {}
    images = dyld_cache_images(cache_dir / DYLD_CACHES[arch].files[0], arch)
    found: dict[str, dict[str, object]] = {}
    for library, uuid in expected.items():
        image = images.get(library)
        if image is None or _library_uuid(*_cache_place(cache_dir, arch, image.address)) != uuid:
            return {}
        found[library] = {"inode": image.inode, "mtime": image.mtime, "uuid": uuid}
    return found


def _cache_place(cache_dir: Path, arch: str, address: int) -> tuple[Path, int]:
    """Return the file and offset that hold an address of the cache."""
    for name in DYLD_CACHES[arch].files:
        if name.endswith(".map"):
            continue
        with (cache_dir / name).open("rb") as fh:
            offset, count = struct.unpack_from("<2I", fh.read(24), 16)
            fh.seek(offset)
            for start, size, file_offset, _, _ in struct.iter_unpack("<QQQII", fh.read(count * 32)):
                if start <= address < start + size:
                    return cache_dir / name, file_offset + address - start
    raise ValueError(f"Address {address:#x} is not in the shared cache {cache_dir}")


def verify_dyld_cache_matches_runtime(cache_dir: Path, runtime_root: Path, arch: str) -> dict[str, object]:
    """Verify `dyld_sim_shared_cache_<arch>` image `(inode, mtime)` entries match `runtime_root`."""
    header_path = Path(cache_dir).resolve() / DYLD_CACHES[arch].files[0]
    rr = Path(runtime_root).resolve()
    entries = dyld_cache_images(header_path, arch)

    checked: dict[str, dict[str, int]] = {}
    for rel_path in DYLD_CACHE_VERIFY_PATHS:
        if rel_path not in entries:
            raise ValueError(f"dyld shared cache {header_path} missing required image entry {rel_path}")
        _, cached_mtime, cached_ino = entries[rel_path]
        host_target = rr / rel_path.lstrip("/")
        if not host_target.exists():
            raise FileNotFoundError(f"RuntimeRoot missing verified cache image {rel_path}: {host_target}")
        st = host_target.stat()
        expected_mtime = int(st.st_mtime)
        expected_ino = st.st_ino
        if cached_ino != expected_ino or cached_mtime != expected_mtime:
            raise ValueError(
                f"dyld shared cache {header_path} stale for {rel_path}: "
                f"cache=(ino={cached_ino}, mtime={cached_mtime}) != "
                f"runtime=(ino={expected_ino}, mtime={expected_mtime})"
            )
        checked[rel_path] = {"inode": cached_ino, "mtime": cached_mtime}
    return {"images_count": len(entries), "checked": checked}


def _ensure_uncompressed_dir_if_btrfs(target_dir: Path) -> None:
    """Require `compression=none` on an empty staging dir when backed by Btrfs."""
    stat_fs = subprocess.run(
        ["stat", "-f", "-c", "%T", str(target_dir)],
        capture_output=True,
        text=True,
        check=False,
    )
    if stat_fs.returncode != 0 or stat_fs.stdout.strip() != "btrfs":
        return
    btrfs_bin = shutil.which("btrfs")
    if not btrfs_bin:
        raise RuntimeError(f"{target_dir} is on btrfs but 'btrfs' CLI was not found")
    subprocess.run([btrfs_bin, "property", "set", str(target_dir), "compression", "none"], check=True)
    prop = subprocess.check_output([btrfs_bin, "property", "get", str(target_dir), "compression"], text=True).strip()
    if "compression=none" not in prop:
        raise RuntimeError(f"Expected compression=none on {target_dir}, got {prop!r}")


SIM_RESOURCES_MOUNT = "/var/lib/xsim/sim-resources"
DYLD_CACHE_PREFIX = "/tmp/xsim-dyld/pfx"


def dyld_cache_script(arch: str, *, darling_root: Path, force: bool = False, verbose: bool = True) -> str:
    """Return the in-container script that runs Apple's cache builder on the mounted runtime."""
    tools = darwin_path("/usr/local/libexec/xsim/dyld-cache-tools")
    resources = darwin_path(SIM_RESOURCES_MOUNT)
    flags = (" -verbose -stats" if verbose else "") + (" -force" if force else "")
    stand_ins = f"XSIM_DYLD_STUB_LIBS_DIR={shlex.quote(tools + '/stub-host-libs')} "
    if image_host_libraries(darling_root, arch):
        stand_ins = ""
    return (
        "set -eu\n"
        "trap 'darling shutdown >/dev/null 2>&1 || true' EXIT\n"
        # Not `darling shell`, which starts the login shell of the container user's account. Outside a
        # simulator boot that is the default /bin/zsh, which the image does not have.
        "darling exec /usr/libexec/darling/usr/bin/env "
        f"DYLD_LIBRARY_PATH={shlex.quote(tools)} "
        f"DYLD_FALLBACK_LIBRARY_PATH={shlex.quote(tools)} "
        f"DYLD_INSERT_LIBRARIES={shlex.quote(tools + '/redirect_host_libs.dylib')} "
        f"{stand_ins}"
        f"{shlex.quote(resources + '/update_dyld_sim_shared_cache')} "
        f"-root {shlex.quote(darwin_path(CONTAINER_RUNTIME_MOUNT))} "
        f"-cache_dir {shlex.quote(darwin_path(CONTAINER_DYLD_CACHE_MOUNT))} "
        f"-arch {shlex.quote(arch)} "
        f"-dylib_order_file {shlex.quote(resources + '/dylib-order.txt')} "
        f"-dirty_data_order_file {shlex.quote(resources + '/dirty-data-segments-order.txt')}"
        f"{flags}\n"
        f"chmod 0755 {shlex.quote(CONTAINER_DYLD_CACHE_MOUNT)}\n"
        f"chmod 0644 {shlex.quote(CONTAINER_DYLD_CACHE_MOUNT)}/*\n"
    )


def build_dyld_sim_shared_cache(
    *,
    runtime_root: Path,
    sim_resources_dir: Path,
    out_cache_dir: Path,
    image: str,
    engine: str,
    darling_root: Path,
    arch: str = "x86_64",
    force: bool = False,
    min_free_gib: int = DEFAULT_MIN_FREE_GIB,
) -> dict[str, object]:
    """Build an uncompressed `dyld_sim_shared_cache_<arch>*` directory matching `runtime_root`."""
    rr = Path(runtime_root).resolve()
    res_dir = Path(sim_resources_dir).resolve()
    cache_dir = Path(out_cache_dir).resolve()

    for req in DYLD_SIM_RESOURCES_FILES:
        req_path = res_dir / req
        if not req_path.is_file():
            raise FileNotFoundError(f"Missing simulator cache builder asset: {req_path}")

    if not force and cache_dir.is_dir():
        try:
            existing = verify_dyld_cache_dir(cache_dir)
            matched = verify_dyld_cache_matches_runtime(cache_dir, rr, arch)
        except (FileNotFoundError, ValueError):
            pass
        else:
            assert existing is not None
            existing["verified_against_runtime"] = matched
            existing["reused"] = True
            return existing

    cache_dir.parent.mkdir(parents=True, exist_ok=True)
    check_disk_floor(cache_dir.parent, min_free_gib)

    staged = cache_dir.with_name(cache_dir.name + ".staging")
    if staged.exists():
        make_tree_writable_for_replace(staged)
        shutil.rmtree(staged)
    staged.mkdir(parents=True, exist_ok=True)
    _ensure_uncompressed_dir_if_btrfs(staged)

    argv = build_oci_run_argv(
        engine=engine,
        image=image,
        session_id=f"dyldcache-{os.getpid()}",
        mounts=(
            (rr, CONTAINER_RUNTIME_MOUNT, "ro"),
            (res_dir, SIM_RESOURCES_MOUNT, "ro"),
            (staged, CONTAINER_DYLD_CACHE_MOUNT, "rw"),
        ),
        env_vars=(
            ("DPREFIX", DYLD_CACHE_PREFIX),
            ("DSERVER_LOG_LEVEL", "warning"),
        ),
        command=("bash", "-c", dyld_cache_script(arch, darling_root=darling_root, force=force)),
    )
    img_idx = argv.index(image)
    argv[img_idx:img_idx] = ["--tmpfs", "/tmp/xsim-dyld:rw,size=256m"]
    subprocess.run(argv, check=True)

    verify_dyld_cache_dir(staged)
    matched = verify_dyld_cache_matches_runtime(staged, rr, arch)

    old_dir = cache_dir.with_name(cache_dir.name + ".old")
    if old_dir.exists():
        make_tree_writable_for_replace(old_dir)
        shutil.rmtree(old_dir)
    if cache_dir.exists():
        make_tree_writable_for_replace(cache_dir)
        cache_dir.rename(old_dir)
    staged.rename(cache_dir)
    if old_dir.exists():
        shutil.rmtree(old_dir)

    verified = verify_dyld_cache_dir(cache_dir)
    assert verified is not None
    verified["verified_against_runtime"] = matched
    verified["reused"] = False
    return verified


def extract_toolchain_from_image(image: str, engine: str, toolchain_dir: Path) -> dict[str, object]:
    """Extract Darling usr/lib syslibroot + sim-system adapters once from the OCI image."""
    image_id = subprocess.check_output(
        [engine, "image", "inspect", image, "--format", "{{.Id}}"],
        text=True,
    ).strip()
    receipt_path = toolchain_dir / "toolchain-receipt.json"
    sysroot_dir = toolchain_dir / "darling-sysroot"
    sim_system_dir = toolchain_dir / "sim-system"
    if receipt_path.is_file() and sysroot_dir.is_dir() and sim_system_dir.is_dir():
        prior = json.loads(receipt_path.read_text())
        if prior.get("image_id") == image_id and prior.get("image") == image:
            return prior

    make_tree_writable_for_replace(toolchain_dir)
    if toolchain_dir.exists():
        shutil.rmtree(toolchain_dir)
    (sysroot_dir / "usr").mkdir(parents=True, exist_ok=True)
    sim_system_dir.mkdir(parents=True, exist_ok=True)

    cid = subprocess.check_output([engine, "create", image, "true"], text=True).strip()
    try:
        subprocess.run(
            [engine, "cp", f"{cid}:/usr/libexec/darling/usr/lib", str(sysroot_dir / "usr/lib")],
            check=True,
        )
        for lib_name in SIM_SYSTEM_LIBS:
            subprocess.run(
                [engine, "cp", f"{cid}:/usr/local/libexec/xsim/sim-system/{lib_name}", str(sim_system_dir / lib_name)],
                check=True,
            )
    finally:
        subprocess.run([engine, "rm", "-f", cid], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    for req in (
        sysroot_dir / "usr/lib/libSystem.B.dylib",
        sysroot_dir / "usr/lib/system/libsystem_kernel.dylib",
        sysroot_dir / "usr/lib/system/libdyld.dylib",
        sysroot_dir / "usr/lib/system/libxpc.dylib",
        *(sim_system_dir / n for n in SIM_SYSTEM_LIBS),
    ):
        if not req.exists():
            raise FileNotFoundError(f"Extracted OCI toolchain missing expected file: {req}")

    receipt = {
        "image": image,
        "image_id": image_id,
        "engine": engine,
        "sysroot": str(sysroot_dir),
        "sim_system": str(sim_system_dir),
    }
    receipt_path.write_text(json.dumps(receipt, indent=2) + "\n")
    return receipt


UNPACK_SCRIPT = """
set -eu
mkdir -p /tmp/ios-mount
apfs-fuse -o ro /ios.dmg /tmp/ios-mount
trap 'fusermount3 -u /tmp/ios-mount || true' EXIT
rr=""
for cand in \\
    /tmp/ios-mount/root/Library/Developer/CoreSimulator/Profiles/Runtimes/*.simruntime/Contents/Resources/RuntimeRoot \\
    /tmp/ios-mount/root/*.simruntime/Contents/Resources/RuntimeRoot \\
    /tmp/ios-mount/root/RuntimeRoot; do
  if [ -f "$cand/System/Library/CoreServices/SystemVersion.plist" ]; then
    rr="$cand"
    break
  fi
done
if [ -z "$rr" ]; then
  plist=$(find /tmp/ios-mount/root -maxdepth 15 \\
    -path '*/Contents/Resources/RuntimeRoot/System/Library/CoreServices/SystemVersion.plist' | head -n 1 || true)
  if [ -n "$plist" ]; then
    rr=$(dirname "$(dirname "$(dirname "$(dirname "$plist")")")")
  fi
fi
if [ -z "$rr" ]; then
  echo "RuntimeRoot SystemVersion.plist not found in DMG" >&2
  exit 2
fi
echo "Unpacking $rr ..." >&2
cp -dR --preserve=mode,timestamps "$rr"/. /var/lib/xsim/unpack/
if [ -d /var/lib/xsim/sim-resources ]; then
  for name in update_dyld_sim_shared_cache dylib-order.txt dirty-data-segments-order.txt; do
    if [ -f "$rr/../$name" ]; then
      cp --preserve=mode,timestamps "$rr/../$name" /var/lib/xsim/sim-resources/
    fi
  done
fi
"""


def unpack_runtime_root_from_dmg(
    *,
    dmg_path: Path,
    out_runtime_root: Path,
    image: str,
    engine: str,
    min_free_gib: int,
) -> Path:
    """Mount user's iOS Simulator DMG via `apfs-fuse -o ro` inside the OCI container and copy `RuntimeRoot`."""
    dmg_path = Path(dmg_path).resolve()
    if not dmg_path.is_file():
        raise FileNotFoundError(f"Simulator DMG not found: {dmg_path}")
    check_disk_floor(out_runtime_root.parent, min_free_gib)

    staged = out_runtime_root.with_name(out_runtime_root.name + ".staging")
    make_tree_writable_for_replace(staged)
    if staged.exists():
        shutil.rmtree(staged)
    staged.mkdir(parents=True, exist_ok=True)

    session_id = f"unpack-{os.getpid()}"
    argv = build_oci_run_argv(
        engine=engine,
        image=image,
        session_id=session_id,
        mounts=(
            (dmg_path, "/ios.dmg", "ro"),
            (staged, "/var/lib/xsim/unpack", "rw"),
        ),
        command=("bash", "-c", UNPACK_SCRIPT),
    )
    subprocess.run(argv, check=True)
    make_tree_readonly(staged)
    make_tree_writable_for_replace(out_runtime_root)
    if out_runtime_root.exists():
        shutil.rmtree(out_runtime_root)
    staged.rename(out_runtime_root)
    return out_runtime_root


def _reset_bridges_dir(bridges_dir: Path) -> None:
    make_tree_writable_for_replace(bridges_dir)
    if bridges_dir.exists():
        shutil.rmtree(bridges_dir)
    bridges_dir.mkdir(parents=True)


def build_per_runtime_bridges(
    *,
    runtime_root: Path,
    sysroot_dir: Path,
    sim_system_dir: Path,
    bridges_dir: Path,
    clean_dir: bool = True,
    arch: str = "x86_64",
) -> dict[str, object]:
    """Compile the two runtime-bound Mach-O adapters (`libsystem_sim_kernel.dylib` & `XsimBootstrapSpawn.dylib`)."""
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    objdump = bridge_tool("llvm-objdump")

    if clean_dir:
        _reset_bridges_dir(bridges_dir)
    else:
        bridges_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=bridges_dir) as tmp:
        return _compile_runtime_pair(runtime_root, sysroot_dir, bridges_dir, Path(tmp), clang, lld, objdump, arch)


def _compile_runtime_pair(
    runtime_root: Path,
    sysroot_dir: Path,
    bridges_dir: Path,
    work: Path,
    clang: str,
    lld: str,
    objdump: str,
    arch: str,
) -> dict[str, object]:
    link_dir = work / "sim-link"
    link_dir.mkdir()

    # 1. libsystem_sim_kernel.dylib (Mach-O platform 7, re-exporting user RuntimeRoot binary)
    orig_sim_kernel = runtime_root / "usr/lib/system/libsystem_sim_kernel.dylib"
    if not orig_sim_kernel.is_file():
        raise FileNotFoundError(f"Missing original simulator kernel dylib: {orig_sim_kernel}")
    exports_text = subprocess.check_output(
        [objdump, "--macho", f"--arch={arch}", "--exports-trie", str(orig_sim_kernel)],
        text=True,
    )
    orig_install_name = darwin_path(f"{CONTAINER_RUNTIME_MOUNT}/usr/lib/system/libsystem_sim_kernel.dylib")
    tbd_text, export_names = build_sim_kernel_tbd(exports_text, orig_install_name, arch)
    tbd_path = work / "original-sim-kernel.tbd"
    tbd_path.write_text(tbd_text)

    base_cflags = [
        clang,
        f"--target={arch}-apple-macos11.0",
        "-std=c11",
        "-O2",
        "-ffreestanding",
        "-fPIC",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-fno-stack-protector",
    ]
    sim_init_obj = work / "sim_kernel_init.o"
    enum_obj = work / "filesystem_enumeration_bridge.o"
    subprocess.run(
        [*base_cflags, "-c", str(REPO_ROOT / "adapters/kernel/sim_kernel_init.c"), "-o", str(sim_init_obj)],
        check=True,
    )
    subprocess.run(
        [*base_cflags, "-c", str(REPO_ROOT / "adapters/kernel/filesystem_enumeration_bridge.c"), "-o", str(enum_obj)],
        check=True,
    )

    for lib_name in ("libxsim_kernel.dylib", "libxsim_kernel_base.dylib"):
        shutil.copyfile(sysroot_dir / "usr/lib/system" / lib_name, link_dir / lib_name)

    sim_kernel_out = work / "libsystem_sim_kernel.dylib"
    subprocess.run(
        [
            lld,
            "-dylib",
            "-arch",
            arch,
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-syslibroot",
            str(sysroot_dir),
            f"-L{link_dir}",
            f"-L{sysroot_dir / 'usr/lib/system'}",
            f"-L{sysroot_dir / 'usr/lib'}",
            "-lxsim_kernel",
            "-lsystem_kernel",
            "-lsystem_c",
            "-ldyld",
            "-reexport_library",
            str(tbd_path),
            "-install_name",
            "/usr/lib/system/libsystem_sim_kernel.dylib",
            "-compatibility_version",
            "1.0",
            "-current_version",
            "1.0",
            "-o",
            str(sim_kernel_out),
            str(sim_init_obj),
            str(enum_obj),
        ],
        check=True,
    )
    set_macho_platform(sim_kernel_out, 7)

    built_exports = subprocess.check_output(
        [objdump, "--macho", f"--arch={arch}", "--exports-trie", str(sim_kernel_out)],
        text=True,
    )
    for sym in EXPECTED_SIM_KERNEL_EXPORTS:
        if sym not in built_exports:
            raise RuntimeError(f"Built libsystem_sim_kernel.dylib missing expected export {sym}")

    # 2. XsimBootstrapSpawn.dylib (Mach-O platform 1, SETEXEC action adapter for launchd_sim_trampoline)
    trampoline = runtime_root / "sbin/launchd_sim_trampoline"
    if not trampoline.is_file():
        raise FileNotFoundError(f"Missing Apple host trampoline: {trampoline}")
    tramp_macros, tramp_meta = extract_trampoline_macros(trampoline.read_bytes(), arch)

    spawn_objs: list[Path] = []
    for src_name, extra in (
        ("bootstrap_spawn.c", []),
        ("bootstrap_spawn_interpose.c", tramp_macros),
        ("bootstrap_trace.c", ["-DXSIM_TRACE_NO_SPAWN"]),
    ):
        obj = work / src_name.replace(".c", ".o")
        subprocess.run(
            [*base_cflags, *extra, "-c", str(REPO_ROOT / "adapters/kernel" / src_name), "-o", str(obj)],
            check=True,
        )
        spawn_objs.append(obj)

    bootstrap_spawn_out = work / "XsimBootstrapSpawn.dylib"
    install_name_spawn = darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/XsimBootstrapSpawn.dylib")
    subprocess.run(
        [
            lld,
            "-dylib",
            "-arch",
            arch,
            "-platform_version",
            "macos",
            "11.0",
            "11.0",
            "-syslibroot",
            str(sysroot_dir),
            f"-L{sysroot_dir / 'usr/lib'}",
            f"-L{sysroot_dir / 'usr/lib/system'}",
            "-lSystem",
            "-lxpc",
            "-install_name",
            install_name_spawn,
            *[str(p) for p in spawn_objs],
            "-o",
            str(bootstrap_spawn_out),
        ],
        check=True,
    )
    os.chmod(sim_kernel_out, 0o444)
    os.chmod(bootstrap_spawn_out, 0o555)
    sim_kernel_out = sim_kernel_out.replace(bridges_dir / sim_kernel_out.name)
    bootstrap_spawn_out = bootstrap_spawn_out.replace(bridges_dir / bootstrap_spawn_out.name)

    return {
        "libsystem_sim_kernel": {
            "path": str(sim_kernel_out),
            "sha256": sha256_file(sim_kernel_out),
            "original_sha256": sha256_file(orig_sim_kernel),
            "original_export_count": len(export_names),
        },
        "XsimBootstrapSpawn": {
            "path": str(bootstrap_spawn_out),
            "sha256": sha256_file(bootstrap_spawn_out),
            "trampoline_sha256": sha256_file(trampoline),
            **tramp_meta,
        },
    }


def pkg_config_flags(package: str) -> list[str]:
    """Query compiler and linker flags for a host pkg-config library."""
    pkg_config = shutil.which("pkg-config")
    if not pkg_config:
        raise FileNotFoundError("Required host tool `pkg-config` not found")
    proc = subprocess.run(
        [pkg_config, "--cflags", "--libs", package],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"pkg-config failed for {package} ({proc.returncode}): {proc.stderr.strip()}")
    return shlex.split(proc.stdout)


def compile_iokit_power_bridge(output_path: Path) -> dict[str, object]:
    """Compile the host IOKit power delay-inhibitor bridge from `adapters/kernel/iokit_power_bridge.c`."""
    cc = shutil.which("cc") or find_llvm_tool(("clang", "clang-21", "gcc"))
    kernel_dir = REPO_ROOT / "adapters" / "kernel"
    src = kernel_dir / "iokit_power_bridge.c"
    if not src.is_file():
        raise FileNotFoundError(f"Missing iokit_power_bridge source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        staged = Path(tmp) / output_path.name
        cmd = [
            cc,
            "-O2",
            "-Wall",
            "-Wextra",
            f"-I{kernel_dir}",
            str(src),
            *pkg_config_flags("libsystemd"),
            "-o",
            str(staged),
        ]
        subprocess.run(cmd, check=True)
        os.chmod(staged, 0o755)
        staged.replace(output_path)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


def compile_spawn_stdio_bridge(
    output_path: Path,
    runtime_version: str = "26.5",
    *,
    arch: str = "x86_64",
) -> dict[str, object]:
    """Compile opt-in iOS-simulator stdio capture dylib from `adapters/display/spawn_stdio_sim.c`."""
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    src = REPO_ROOT / "adapters" / "display" / "spawn_stdio_sim.c"
    if not src.is_file():
        raise FileNotFoundError(f"Missing spawn_stdio_sim source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        work = Path(tmp)
        staged = work / output_path.name
        obj = work / "spawn_stdio_sim.o"
        tbd = work / "libSystem.tbd"
        subprocess.run(
            [
                clang,
                f"--target={arch}-apple-ios{runtime_version}-simulator",
                "-std=c11",
                "-O2",
                "-ffreestanding",
                "-fPIC",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fno-stack-protector",
                "-c",
                str(src),
                "-o",
                str(obj),
            ],
            check=True,
        )
        tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            f"targets:         [ {arch}-ios-simulator ]\n"
            "install-name:    '/usr/lib/libSystem.B.dylib'\n"
            "current-version: 1.0.0\n"
            "compatibility-version: 1.0.0\n"
            "exports:\n"
            f"  - targets:         [ {arch}-ios-simulator ]\n"
            "    symbols:         [ ___stdoutp, _close, _dup2, _getenv, _open, _setvbuf, _unsetenv ]\n"
            "...\n"
        )
        install_name = darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/XsimSpawnStdioSim.dylib")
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
                install_name,
                "-o",
                str(staged),
                str(obj),
                str(tbd),
            ],
            check=True,
        )
        staged.chmod(0o555)
        staged.replace(output_path)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


def compile_indigo_input_bridge(
    output_path: Path,
    sysroot_dir: Path,
    *,
    arch: str = "x86_64",
) -> dict[str, object]:
    """Compile host Mach-O `indigo-input-bridge` from `adapters/display/indigo_input_bridge.c`."""
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    adapters_display = REPO_ROOT / "adapters" / "display"
    sources: tuple[tuple[Path, tuple[str, ...]], ...] = (
        (adapters_display / "indigo_input_bridge.c", ()),
        (adapters_display / "iosurface_export.c", ("-DXSIM_DYNAMIC_ONLY", "-Wno-unused-function")),
        (adapters_display / "bootstrap_legacy.c", ()),
        (adapters_display / "bootstrap_host.c", ()),
    )
    for src, _ in sources:
        if not src.is_file():
            raise FileNotFoundError(f"Missing indigo-input-bridge source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        work = Path(tmp)
        staged = work / output_path.name
        objs: list[str] = []
        for idx, (src, extra) in enumerate(sources):
            obj = work / f"obj-{idx}-{src.stem}.o"
            subprocess.run(
                [
                    clang,
                    f"--target={arch}-apple-macos11.0",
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
                ],
                check=True,
            )
            objs.append(str(obj))
        subprocess.run(
            [
                lld,
                "-arch",
                arch,
                "-platform_version",
                "macos",
                "11.0",
                "11.0",
                "-syslibroot",
                str(sysroot_dir),
                f"-L{sysroot_dir / 'usr/lib'}",
                "-lSystem",
                "-o",
                str(staged),
                *objs,
            ],
            check=True,
        )
        staged.chmod(0o555)
        staged.replace(output_path)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


def compile_sfb_listener_bridge(
    output_path: Path,
    sysroot_dir: Path,
    *,
    arch: str = "x86_64",
) -> dict[str, object]:
    """Compile host Mach-O `sfb-listener`, the display server for Apple's screen library."""
    return _compile_display_server("sfb_listener.c", output_path, sysroot_dir, arch=arch)


def compile_screen_server_bridge(
    output_path: Path,
    sysroot_dir: Path,
    *,
    arch: str = "x86_64",
) -> dict[str, object]:
    """Compile host Mach-O `screen-server`, the display server for xsim's own screen library."""
    return _compile_display_server("screen_server.c", output_path, sysroot_dir, arch=arch)


def _compile_display_server(source: str, output_path: Path, sysroot_dir: Path, *, arch: str) -> dict[str, object]:
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    adapters_display = REPO_ROOT / "adapters" / "display"
    sources: tuple[Path, ...] = (
        adapters_display / source,
        adapters_display / "iosurface_export.c",
        adapters_display / "bootstrap_legacy.c",
        adapters_display / "bootstrap_host.c",
    )
    for src in sources:
        if not src.is_file():
            raise FileNotFoundError(f"Missing {output_path.name} source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        work = Path(tmp)
        staged = work / output_path.name
        objs: list[str] = []
        for idx, src in enumerate(sources):
            obj = work / f"obj-{idx}-{src.stem}.o"
            subprocess.run(
                [
                    clang,
                    f"--target={arch}-apple-macos11.0",
                    "-ffreestanding",
                    "-O2",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-fno-stack-protector",
                    "-fblocks",
                    "-c",
                    str(src),
                    "-o",
                    str(obj),
                ],
                check=True,
            )
            objs.append(str(obj))
        cf_tbd = work / "CoreFoundation.tbd"
        cf_tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            f"targets:         [ {arch}-macos ]\n"
            "install-name:    '/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation'\n"
            "exports:\n"
            f"  - targets:         [ {arch}-macos ]\n"
            "    symbols:         [ _CFRelease ]\n"
            "...\n"
        )
        iosurf_tbd = work / "XsimIOSurface.tbd"
        iosurf_tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            f"targets:         [ {arch}-macos ]\n"
            "install-name:    '@rpath/XsimIOSurface.dylib'\n"
            "exports:\n"
            f"  - targets:         [ {arch}-macos ]\n"
            "    symbols:\n"
            "      - _IOSurfaceGetBaseAddress\n"
            "      - _IOSurfaceGetBytesPerRow\n"
            "      - _IOSurfaceGetHeight\n"
            "      - _IOSurfaceGetID\n"
            "      - _IOSurfaceGetPixelFormat\n"
            "      - _IOSurfaceGetWidth\n"
            "      - _IOSurfaceLock\n"
            "      - _IOSurfaceLookupFromMachPort\n"
            "      - _IOSurfaceUnlock\n"
            "...\n"
        )
        disp_rpath = "/Volumes/SystemRoot/usr/local/libexec/xsim/display"
        subprocess.run(
            [
                lld,
                "-arch",
                arch,
                "-platform_version",
                "macos",
                "11.0",
                "11.0",
                "-syslibroot",
                str(sysroot_dir),
                f"-L{sysroot_dir / 'usr/lib'}",
                "-lSystem",
                str(cf_tbd),
                str(iosurf_tbd),
                "-rpath",
                "@executable_path",
                "-rpath",
                disp_rpath,
                "-o",
                str(staged),
                *objs,
            ],
            check=True,
        )
        staged.chmod(0o555)
        staged.replace(output_path)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


def compile_fast_fs_bridge(
    output_path: Path,
    runtime_version: str = "26.5",
    *,
    arch: str = "x86_64",
) -> dict[str, object]:
    """Build `XsimFastFsSim.dylib` (realpath$DARWIN_EXTSN fast path) for simulator processes."""
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    src = REPO_ROOT / "adapters" / "kernel" / "realpath_fast_sim.c"
    if not src.is_file():
        raise FileNotFoundError(f"Missing realpath_fast_sim source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        work = Path(tmp)
        obj = work / "realpath_fast_sim.o"
        sys_tbd = work / "libSystem.B.tbd"
        kern_tbd = work / "libsystem_kernel.tbd"
        staged = work / output_path.name
        subprocess.run(
            [
                clang,
                f"--target={arch}-apple-ios{runtime_version}-simulator",
                "-std=c11",
                "-ffreestanding",
                "-O2",
                "-fPIC",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fno-stack-protector",
                "-c",
                str(src),
                "-o",
                str(obj),
            ],
            check=True,
        )
        sys_tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            f"targets:         [ {arch}-ios-simulator ]\n"
            "install-name:    '/usr/lib/system/libsystem_c.dylib'\n"
            "exports:\n"
            f"  - targets:         [ {arch}-ios-simulator ]\n"
            "    symbols:         [ '_realpath$DARWIN_EXTSN' ]\n"
            "...\n"
        )
        kern_tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            f"targets:         [ {arch}-ios-simulator ]\n"
            "install-name:    '/usr/lib/system/libsystem_kernel.dylib'\n"
            "exports:\n"
            f"  - targets:         [ {arch}-ios-simulator ]\n"
            "    symbols:         [ ___linux_syscall ]\n"
            "...\n"
        )
        install_name = darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/XsimFastFsSim.dylib")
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
                install_name,
                "-o",
                str(staged),
                str(obj),
                str(sys_tbd),
                str(kern_tbd),
            ],
            check=True,
        )
        staged.chmod(0o555)
        staged.replace(output_path)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


def compile_a11y_host_bridge(
    output_path: Path,
    runtime_version: str = "26.5",
    *,
    arch: str = "x86_64",
) -> dict[str, object]:
    """Build the live accessibility bridge against libSystem alone."""
    if arch not in ("x86_64", "arm64"):
        raise ValueError(f"Unsupported simulator architecture: {arch}")
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    src = REPO_ROOT / "adapters" / "display" / "a11y_host_sim.c"
    if not src.is_file():
        raise FileNotFoundError(f"Missing a11y_host_sim source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        obj = Path(tmp) / "a11y_host_sim.o"
        tbd = Path(tmp) / "libSystem.B.tbd"
        dylib = Path(tmp) / "XsimA11yHostSim.dylib"
        subprocess.run(
            [
                clang,
                f"--target={arch}-apple-ios{runtime_version}-simulator",
                "-std=c11",
                "-ffreestanding",
                "-O2",
                "-fPIC",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fno-stack-protector",
                "-c",
                str(src),
                "-o",
                str(obj),
            ],
            check=True,
        )
        symbols = (
            "__dyld_image_count",
            "__dyld_get_image_header",
            "__dyld_get_image_name",
            "__dyld_get_shared_cache_range",
            "_dyld_image_path_containing_address",
            "___error",
            "_bzero",
            "_calloc",
            "_clock_gettime",
            "_close",
            "_connect",
            "_dlsym",
            "_free",
            "_getenv",
            "_getpid",
            "_getprogname",
            "_memcpy",
            "_memset",
            "_nanosleep",
            "_pthread_cond_init",
            "_pthread_cond_signal",
            "_pthread_cond_timedwait",
            "_pthread_create",
            "_pthread_detach",
            "_pthread_mutex_init",
            "_pthread_mutex_lock",
            "_pthread_mutex_unlock",
            "_read",
            "_setsockopt",
            "_snprintf",
            "_socket",
            "_strcmp",
            "_strlen",
            "_strstr",
            "_write",
        )
        tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version: 4\n"
            f"targets: [ {arch}-ios-simulator ]\n"
            "install-name: '/usr/lib/libSystem.B.dylib'\n"
            "exports:\n"
            f"  - targets: [ {arch}-ios-simulator ]\n"
            f"    symbols: [ {', '.join(symbols)} ]\n"
            "...\n"
        )
        install_name = darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/{dylib.name}")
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
                install_name,
                "-o",
                str(dylib),
                str(obj),
                str(tbd),
            ],
            check=True,
        )
        dylib.chmod(0o555)
        dylib.replace(output_path)
    return {"path": str(output_path), "sha256": sha256_file(output_path)}


INPUT_CLIENT_IMPORTS: dict[str, tuple[str, ...]] = {
    "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation": (
        "_CFArrayCreate",
        "_CFDictionaryCreateMutable",
        "_CFDictionaryGetValue",
        "_CFDictionaryRemoveValue",
        "_CFDictionarySetValue",
        "_CFNumberCreate",
        "_CFRelease",
        "_CFRetain",
        "___CFConstantStringClassReference",
        "_kCFBooleanTrue",
        "_kCFTypeArrayCallBacks",
        "_kCFTypeDictionaryKeyCallBacks",
        "_kCFTypeDictionaryValueCallBacks",
    ),
    "/System/Library/Frameworks/IOKit.framework/Versions/A/IOKit": (
        "_IOHIDEventAppendEvent",
        "_IOHIDEventCreateDigitizerEvent",
        "_IOHIDEventCreateDigitizerFingerEvent",
        "_IOHIDEventCreateKeyboardEvent",
        "_IOHIDEventSetIntegerValue",
        "__IOHIDEventSystemAddService",
        "__IOHIDServiceCreateVirtual",
        "__IOHIDServiceDispatchEvent",
    ),
    "/usr/lib/libobjc.A.dylib": (
        "_OBJC_CLASS_$_NSObject",
        "_OBJC_METACLASS_$_NSObject",
        "__objc_empty_cache",
        "_objc_msgSendSuper2",
        "_objc_release",
    ),
    "/usr/lib/libSystem.B.dylib": (
        "_NDR_record",
        "_bootstrap_look_up",
        "_bootstrap_port",
        "_clock_gettime",
        "_dispatch_async_f",
        "_dispatch_release",
        "_dispatch_retain",
        "_fflush",
        "_free",
        "_mach_msg",
        "_mach_msg_destroy",
        "_mach_port_allocate",
        "_mach_port_deallocate",
        "_mach_port_destroy",
        "_mach_reply_port",
        "_mach_task_self_",
        "_malloc",
        "_memset",
        "_os_unfair_lock_lock",
        "_os_unfair_lock_unlock",
        "_printf",
        "_pthread_create",
        "_pthread_detach",
        "_usleep",
    ),
}

SCREEN_CLIENT_IMPORTS: dict[str, tuple[str, ...]] = {
    "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation": (
        "_CFArrayCreate",
        "_CFArrayGetCount",
        "_CFArrayGetValueAtIndex",
        "_CFDictionaryCreate",
        "_CFEqual",
        "_CFErrorCreate",
        "_CFRelease",
        "_CFRetain",
        "_CFSetApplyFunction",
        "_CFSetContainsValue",
        "_CFSetCreate",
        "_CFSetCreateMutable",
        "_CFSetCreateMutableCopy",
        "_CFSetRemoveValue",
        "_CFSetSetValue",
        "_CFStringCreateWithCString",
        "___CFConstantStringClassReference",
        "_kCFAllocatorDefault",
        "_kCFErrorLocalizedDescriptionKey",
        "_kCFTypeArrayCallBacks",
        "_kCFTypeDictionaryKeyCallBacks",
        "_kCFTypeDictionaryValueCallBacks",
        "_kCFTypeSetCallBacks",
    ),
    "/System/Library/Frameworks/IOSurface.framework/IOSurface": (
        "_IOSurfaceCreateMachPort",
        "_IOSurfaceGetHeight",
        "_IOSurfaceGetID",
        "_IOSurfaceGetWidth",
    ),
    "/usr/lib/libobjc.A.dylib": (
        "_OBJC_CLASS_$_NSObject",
        "_OBJC_METACLASS_$_NSObject",
        "__objc_empty_cache",
        "_objc_alloc_init",
        "_objc_msgSendSuper2",
    ),
    "/usr/lib/libSystem.B.dylib": (
        "__Block_copy",
        "__Block_object_assign",
        "__Block_object_dispose",
        "__Block_release",
        "__NSConcreteGlobalBlock",
        "__NSConcreteStackBlock",
        "_dispatch_async",
        "_dispatch_once",
        "_dispatch_queue_create",
        "_dispatch_release",
        "_dispatch_retain",
        "_mach_msg",
        "_mach_port_allocate",
        "_mach_port_deallocate",
        "_mach_port_mod_refs",
        "_mach_task_self_",
        "_memcpy",
        "_memset",
        "_mig_get_reply_port",
    ),
}


def write_library_stubs(directory: Path, imports: Mapping[str, Sequence[str]], arch: str) -> list[str]:
    """Write one linker stub for each library of iOS in `imports`, so that linking needs no Apple SDK."""
    stubs: list[str] = []
    for library, symbols in imports.items():
        stub = directory / f"{Path(library).name}.tbd"
        stub.write_text(
            "--- !tapi-tbd\n"
            "tbd-version: 4\n"
            f"targets: [ {arch}-ios-simulator ]\n"
            f"install-name: '{library}'\n"
            "exports:\n"
            f"  - targets: [ {arch}-ios-simulator ]\n"
            f"    symbols: [ {', '.join(symbols)} ]\n"
            "...\n"
        )
        stubs.append(str(stub))
    return stubs


def _compile_ios_library(
    sources: Sequence[str], imports: Mapping[str, Sequence[str]], output_path: Path, runtime_version: str, arch: str
) -> dict[str, object]:
    """Compile display adapters into one library that iOS loads by its path. `imports` lists the functions of iOS."""
    if arch not in ("x86_64", "arm64"):
        raise ValueError(f"Unsupported simulator architecture: {arch}")
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        work = Path(tmp)
        staged = work / output_path.name
        target = f"{arch}-apple-ios{runtime_version}-simulator"
        flags = [
            "-ffreestanding",
            "-O2",
            "-fPIC",
            "-fblocks",
            "-fno-objc-arc",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fno-stack-protector",
        ]
        inputs: list[str] = []
        for name in sources:
            src = REPO_ROOT / "adapters" / "display" / name
            if not src.is_file():
                raise FileNotFoundError(f"Missing source of {output_path.name}: {src}")
            obj = work / f"{src.stem}.o"
            subprocess.run([clang, f"--target={target}", *flags, "-c", str(src), "-o", str(obj)], check=True)
            inputs.append(str(obj))
        inputs += write_library_stubs(work, imports, arch)
        platform = ["-arch", arch, "-platform_version", "ios-simulator", runtime_version, runtime_version]
        inside = output_path.name if output_path.suffix else f"{output_path.parent.name}/{output_path.name}"
        name = ["-install_name", darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/{inside}")]
        subprocess.run([lld, *platform, "-dylib", *name, "-o", str(staged), *inputs], check=True)
        staged.chmod(0o555)
        staged.replace(output_path)
    return {"path": str(output_path), "sha256": sha256_file(output_path)}


def compile_screen_client_bridge(
    output_path: Path, runtime_version: str = "26.5", *, arch: str = "x86_64"
) -> dict[str, object]:
    """Compile the screen library that iOS loads, in place of Apple's SimFramebuffer from Xcode."""
    return _compile_ios_library(["screen_client_sim.m"], SCREEN_CLIENT_IMPORTS, output_path, runtime_version, arch)


def compile_input_client_bridge(
    framework: Path, runtime_version: str = "26.5", *, arch: str = "x86_64"
) -> dict[str, object]:
    """Compile the touch and key library that iOS loads as a bundle, in place of Apple's SimulatorHID from Xcode."""
    name = framework.stem
    sources = ["input_client_sim.m", "bootstrap_legacy.c"]
    result = _compile_ios_library(sources, INPUT_CLIENT_IMPORTS, framework / name, runtime_version, arch)
    info = {
        "CFBundleExecutable": name,
        "CFBundleIdentifier": f"org.xsim.{name}",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": name,
        "CFBundlePackageType": "FMWK",
        "CFBundleVersion": "1",
        "NSPrincipalClass": "XsimInput",
    }
    (framework / "Info.plist").write_bytes(plistlib.dumps(info))
    return result


def compile_audio_host_bridge(
    output_path: Path,
    runtime_version: str = "26.5",
    *,
    arch: str = "x86_64",
) -> dict[str, object]:
    """Compile iOS-simulator CoreAudio HAL interpose dylib from `adapters/display/audio_host_sim.c`."""
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    src = REPO_ROOT / "adapters" / "display" / "audio_host_sim.c"
    if not src.is_file():
        raise FileNotFoundError(f"Missing audio_host_sim source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        work = Path(tmp)
        staged = work / output_path.name
        obj = work / "audio_host_sim.o"
        sys_tbd = work / "libSystem.tbd"
        ca_tbd = work / "CoreAudio.tbd"
        subprocess.run(
            [
                clang,
                f"--target={arch}-apple-ios{runtime_version}-simulator",
                "-std=c11",
                "-O2",
                "-ffreestanding",
                "-fPIC",
                "-fblocks",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fno-stack-protector",
                "-c",
                str(src),
                "-o",
                str(obj),
            ],
            check=True,
        )
        sys_tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            f"targets:         [ {arch}-ios-simulator ]\n"
            "install-name:    '/usr/lib/libSystem.B.dylib'\n"
            "current-version: 1.0.0\n"
            "compatibility-version: 1.0.0\n"
            "exports:\n"
            f"  - targets:         [ {arch}-ios-simulator ]\n"
            "    symbols:\n"
            "      - ___error\n"
            "      - _close\n"
            "      - _connect\n"
            "      - _dlsym\n"
            "      - _getenv\n"
            "      - _mach_absolute_time\n"
            "      - _mach_timebase_info\n"
            "      - _memcpy\n"
            "      - _memset\n"
            "      - _nanosleep\n"
            "      - _pthread_create\n"
            "      - _pthread_join\n"
            "      - _pthread_mutex_init\n"
            "      - _pthread_mutex_lock\n"
            "      - _pthread_mutex_unlock\n"
            "      - _setsockopt\n"
            "      - _socket\n"
            "      - _strlen\n"
            "      - _write\n"
            "...\n"
        )
        ca_tbd.write_text(
            "--- !tapi-tbd\n"
            "tbd-version:     4\n"
            f"targets:         [ {arch}-ios-simulator ]\n"
            "install-name:    '/System/Library/Frameworks/CoreAudio.framework/CoreAudio'\n"
            "current-version: 1.0.0\n"
            "compatibility-version: 1.0.0\n"
            "exports:\n"
            f"  - targets:         [ {arch}-ios-simulator ]\n"
            "    symbols:\n"
            "      - _AudioDeviceCreateIOProcID\n"
            "      - _AudioDeviceCreateIOProcIDWithBlock\n"
            "      - _AudioDeviceDestroyIOProcID\n"
            "      - _AudioDeviceGetCurrentTime\n"
            "      - _AudioDeviceGetNearestStartTime\n"
            "      - _AudioDeviceStart\n"
            "      - _AudioDeviceStartAtTime\n"
            "      - _AudioDeviceStop\n"
            "      - _AudioDeviceTranslateTime\n"
            "      - _AudioHardwareCreateAggregateDevice\n"
            "      - _AudioHardwareDestroyAggregateDevice\n"
            "      - _AudioObjectAddPropertyListener\n"
            "      - _AudioObjectExists\n"
            "      - _AudioObjectGetPropertyData\n"
            "      - _AudioObjectGetPropertyDataSize\n"
            "      - _AudioObjectHasProperty\n"
            "      - _AudioObjectIsPropertySettable\n"
            "      - _AudioObjectRemovePropertyListener\n"
            "      - _AudioObjectSetPropertyData\n"
            "...\n"
        )
        install_name = darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/XsimAudioHostSim.dylib")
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
                install_name,
                "-o",
                str(staged),
                str(obj),
                str(sys_tbd),
                str(ca_tbd),
            ],
            check=True,
        )
        staged.chmod(0o555)
        staged.replace(output_path)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


# iOS stores the answer to "Open in <app>?" under the name of the program that sent the link. Expo and other tools write
# it in advance for the helper of Apple's simulators, so ours has the same name.
APPCTL_IDENTIFIER = "com.apple.CoreSimulator.CoreSimulatorBridge"
APPCTL_ENTITLEMENTS: dict[str, object] = {
    "application-identifier": APPCTL_IDENTIFIER,
    "com.apple.Pasteboard.background-access": True,
    "com.apple.Pasteboard.paste-unchecked": True,
    "com.apple.UIKit.status-bar-override-allow": True,
    "com.apple.application-identifier": APPCTL_IDENTIFIER,
    "com.apple.backboardd.debugapplications": True,
    "com.apple.backboardd.launchapplications": True,
    "com.apple.backboardd.setDeviceOrientation": True,
    "com.apple.das.bgassertions": True,
    "com.apple.frontboard.debugapplications": True,
    "com.apple.frontboard.launchapplications": True,
    "com.apple.frontboard.open": True,
    "com.apple.frontboard.shutdown": True,
    "com.apple.frontboardservices.display-layout-monitor": True,
    "com.apple.locationd.authorizeapplications": True,
    "com.apple.locationd.clearauthorizations": True,
    "com.apple.locationd.effective_bundle": True,
    "com.apple.locationd.read_authorizations": True,
    "com.apple.locationd.simulation": True,
    "com.apple.locationd.status": True,
    "com.apple.lsapplicationworkspace.rebuildappdatabases": True,
    "com.apple.multitasking.termination": True,
    "com.apple.private.MobileContainerManager.allowed": True,
    "com.apple.private.MobileInstallationHelperService.InstallDaemonOpsEnabled": True,
    "com.apple.private.MobileInstallationHelperService.allowed": True,
    "com.apple.private.coreservices.can-register-install-results": True,
    "com.apple.private.coreservices.openURL": True,
    "com.apple.private.mobileinstall.allowedSPI": [
        "Install",
        "InstallForLaunchServices",
        "Uninstall",
        "UninstallForLaunchServices",
        "Lookup",
        "Browse",
        "CheckCapabilitiesMatch",
        "StageForInstall",
    ],
    "com.apple.private.mobileinstall.upgrade-enabled": True,
    "com.apple.private.security.storage.AppBundles": True,
    "com.apple.private.tcc.allow": [
        "kTCCServicePhotos",
        "kTCCServicePhotosAdd",
        "kTCCServiceAddressBook",
    ],
    "com.apple.private.tcc.manager": True,
    "com.apple.private.uninstall.deletion": True,
    "com.apple.private.usernotifications.notification-simulator": True,
    "com.apple.runningboard.terminateprocess": True,
    "com.apple.springboard.debugapplications": True,
    "com.apple.springboard.launchapplications": True,
    "com.apple.springboard.opensensitiveurl": True,
    "com.apple.systemstatus.domains": ["status-bar-overrides"],
    "com.apple.systemstatus.publisher.domains": ["status-bar-overrides"],
    "modify-anchor-certificates": True,
}


def resolve_ios_sim_sdk(sdk_root: Path | None = None) -> Path | None:
    """Locate local `iPhoneSimulator.sdk` when available on the build host."""
    candidates: list[Path] = []
    if sdk_root is not None:
        candidates.append(sdk_root)
    env_sdk = os.environ.get("XSIM_IOS_SDK", "").strip()
    if env_sdk:
        candidates.append(Path(env_sdk))
    candidates.append(
        Path.home()
        / ".swiftpm"
        / "swift-sdks"
        / "darwin.artifactbundle"
        / "Developer"
        / "Platforms"
        / "iPhoneSimulator.platform"
        / "Developer"
        / "SDKs"
        / "iPhoneSimulator.sdk"
    )
    for cand in candidates:
        if cand.is_dir() and (cand / "SDKSettings.plist").is_file():
            return cand
    return None


# What `xsim_appctl.m` uses of iOS. A new function in the source needs its name here.
APPCTL_IMPORTS: dict[str, tuple[str, ...]] = {
    "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation": (
        "_CFNotificationCenterGetDarwinNotifyCenter",
        "_CFNotificationCenterPostNotification",
        "_CFPreferencesAppSynchronize",
        "_CFPreferencesCopyAppValue",
        "_CFPreferencesSetAppValue",
        "_CFPreferencesSetValue",
        "_CFRelease",
        "_CFStringGetLength",
        "_OBJC_CLASS_$_NSArray",
        "_OBJC_CLASS_$_NSData",
        "_OBJC_CLASS_$_NSDictionary",
        "_OBJC_CLASS_$_NSLocale",
        "_OBJC_CLASS_$_NSMutableArray",
        "_OBJC_CLASS_$_NSMutableData",
        "_OBJC_CLASS_$_NSMutableDictionary",
        "_OBJC_CLASS_$_NSURL",
        "___CFConstantStringClassReference",
        "___NSArray0__",
        "___NSDictionary0__",
        "_kCFBooleanFalse",
        "_kCFBooleanTrue",
        "_kCFPreferencesAnyApplication",
        "_kCFPreferencesAnyHost",
        "_kCFPreferencesCurrentUser",
    ),
    "/System/Library/Frameworks/Foundation.framework/Foundation": (
        "_NSCocoaErrorDomain",
        "_NSPOSIXErrorDomain",
        "_NSTemporaryDirectory",
        "_NSURLErrorDomain",
        "_NSUnderlyingErrorKey",
        "_OBJC_CLASS_$_NSFileManager",
        "_OBJC_CLASS_$_NSJSONSerialization",
        "_OBJC_CLASS_$_NSLock",
        "_OBJC_CLASS_$_NSString",
        "_OBJC_CLASS_$_NSThread",
        "_OBJC_CLASS_$_NSUUID",
    ),
    "/usr/lib/libobjc.A.dylib": (
        "___objc_personality_v0",
        "_objc_alloc",
        "_objc_alloc_init",
        "_objc_autoreleasePoolPop",
        "_objc_autoreleasePoolPush",
        "_objc_autoreleaseReturnValue",
        "_objc_enumerationMutation",
        "_objc_getClass",
        "_objc_msgSend",
        "_objc_release",
        "_objc_retain",
        "_objc_retainAutorelease",
        "_objc_retainAutoreleasedReturnValue",
        "_objc_retainBlock",
        "_objc_storeStrong",
        "_objc_unsafeClaimAutoreleasedReturnValue",
        "_sel_registerName",
    ),
    "/usr/lib/libSystem.B.dylib": (
        "__Block_object_assign",
        "__Block_object_dispose",
        "__NSConcreteGlobalBlock",
        "__NSConcreteStackBlock",
        "__NSGetExecutablePath",
        "__Unwind_Resume",
        "___stack_chk_fail",
        "___stack_chk_guard",
        "___stderrp",
        "___stdoutp",
        "_close",
        "_dispatch_semaphore_create",
        "_dispatch_semaphore_signal",
        "_dispatch_semaphore_wait",
        "_dispatch_time",
        "_dlerror",
        "_dlopen",
        "_dlsym",
        "_environ",
        "_fflush",
        "_fprintf",
        "_fwrite",
        "_getenv",
        "_getpid",
        "_kill",
        "_notify_cancel",
        "_notify_get_state",
        "_notify_post",
        "_notify_register_check",
        "_notify_set_state",
        "_perror",
        "_pipe",
        "_poll",
        "_posix_spawn",
        "_posix_spawn_file_actions_addclose",
        "_posix_spawn_file_actions_adddup2",
        "_posix_spawn_file_actions_destroy",
        "_posix_spawn_file_actions_init",
        "_printf",
        "_putchar",
        "_puts",
        "_read",
        "_setsid",
        "_signal",
        "_stat",
        "_strcasecmp",
        "_strchr",
        "_strcmp",
        "_strerror",
        "_strlen",
        "_strncmp",
        "_strspn",
        "_strtod",
        "_strtol",
        "_usleep",
        "_utimes",
        "_waitpid",
        "dyld_stub_binder",
    ),
}


def compile_appctl_bridge(
    output_path: Path,
    runtime_version: str = "26.5",
    headers: Path | None = None,
    *,
    arch: str = "x86_64",
) -> dict[str, object] | None:
    """Compile and ad-hoc sign `runtime/xsim_appctl.m` for in-guest lifecycle control.

    `headers` is an SDK directory. Darling's own is enough and the image build passes it. Without it, preparation
    outside the image looks for Apple's.
    """
    if arch not in ("x86_64", "arm64"):
        raise ValueError(f"Unsupported simulator architecture: {arch}")
    headers = headers or resolve_ios_sim_sdk()
    if headers is None:
        print(
            "warning: xsim-appctl was not built because iPhoneSimulator.sdk was not found (set XSIM_IOS_SDK). "
            "App launch, installs on a booted device, clipboard, push and `simctl ui` will not work.",
            file=sys.stderr,
        )
        return None
    clang = bridge_tool("clang")
    lld = bridge_tool("ld64.lld")
    src = REPO_ROOT / "runtime" / "xsim_appctl.m"
    if not src.is_file():
        raise FileNotFoundError(f"Missing xsim_appctl source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent) as tmp:
        work = Path(tmp)
        staged = work / output_path.name
        obj = work / "xsim_appctl.o"
        info_plist = work / "Info.plist"
        info_plist.write_bytes(
            plistlib.dumps(
                {
                    "CFBundleIdentifier": APPCTL_IDENTIFIER,
                    "CFBundleExecutable": "xsim-appctl",
                    "CFBundleName": "xsim-appctl",
                    "CFBundleVersion": "1",
                    "CFBundleShortVersionString": "1.0",
                    "NSPhotoLibraryUsageDescription": "xsim addmedia",
                    "NSPhotoLibraryAddUsageDescription": "xsim addmedia",
                },
                sort_keys=False,
            )
        )
        subprocess.run(
            [
                clang,
                f"--target={arch}-apple-ios17.0-simulator",
                "-isysroot",
                str(headers),
                # Darling's headers are for macOS. This name selects the simulator's variant of `stat`.
                "-Wno-incompatible-sysroot",
                "-DPLATFORM_iPhoneSimulator",
                "-fobjc-arc",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-c",
                str(src),
                "-o",
                str(obj),
            ],
            check=True,
        )
        subprocess.run(
            [
                lld,
                "-arch",
                arch,
                "-platform_version",
                "ios-simulator",
                "17.0",
                runtime_version,
                "-sectcreate",
                "__TEXT",
                "__info_plist",
                str(info_plist),
                "-o",
                str(staged),
                str(obj),
                *write_library_stubs(work, APPCTL_IMPORTS, arch),
            ],
            check=True,
        )
        sign_macho_adhoc(staged, identifier=APPCTL_IDENTIFIER, entitlements=APPCTL_ENTITLEMENTS)
        staged.chmod(0o555)
        staged.replace(output_path)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


class ImageInputs(NamedTuple):
    image_id: str
    sysroot: Path
    sim_system: Path
    power_bridge: Path
    # The image has no headers for it, so it carries a compiled `xsim-appctl`.
    appctl: Path


# iOS asks "App would like to paste from <this file name>" after `simctl pbcopy`, as on a Mac.
CLIPBOARD_BRIDGE_NAME = "CoreSimulator-Bridge"


def install_prebuilt_bridge(source: Path, destination: Path) -> dict[str, object]:
    shutil.copyfile(source, destination)
    destination.chmod(0o755)
    return {"path": str(destination), "sha256": sha256_file(destination)}


def _build_bridges(
    *,
    runtime_root: Path,
    sysroot_dir: Path,
    sim_system_dir: Path,
    bridges_dir: Path,
    runtime_version: str,
    power_bridge: Path | None = None,
    appctl: Path | None = None,
) -> dict[str, object]:
    """Clean once, compile independently, then assemble receipts in manifest order."""
    arch = sysroot_arch(sysroot_dir)
    host_arch = display_arch(sysroot_dir)
    guest: dict[str, Any] = {"runtime_version": runtime_version, "arch": arch}
    _reset_bridges_dir(bridges_dir)
    pool = ThreadPoolExecutor(max_workers=_MAX_WORKERS)
    try:
        pair = pool.submit(
            build_per_runtime_bridges,
            runtime_root=runtime_root,
            sysroot_dir=sysroot_dir,
            sim_system_dir=sim_system_dir,
            bridges_dir=bridges_dir,
            clean_dir=False,
            arch=arch,
        )
        power = bridges_dir / "iokit-power-bridge"
        jobs = {
            "iokit_power_bridge": pool.submit(compile_iokit_power_bridge, power)
            if power_bridge is None
            else pool.submit(install_prebuilt_bridge, power_bridge, power),
            "spawn_stdio_sim": pool.submit(
                compile_spawn_stdio_bridge, bridges_dir / "XsimSpawnStdioSim.dylib", **guest
            ),
            "audio_host_sim": pool.submit(compile_audio_host_bridge, bridges_dir / "XsimAudioHostSim.dylib", **guest),
            "a11y_host_sim": pool.submit(compile_a11y_host_bridge, bridges_dir / "XsimA11yHostSim.dylib", **guest),
            "webinspector_sim": pool.submit(
                compile_webinspector_bridge, bridges_dir / "XsimWebInspectorSim.dylib", **guest
            ),
            "xcuitest_bridge": pool.submit(
                compile_xcuitest_bridge, None, bridges_dir / "XsimXCUITestBridge.dylib", **guest
            ),
            "net_proxy_sim": pool.submit(compile_net_proxy_bridge, bridges_dir / "XsimNetProxySim.dylib", **guest),
            "indigo_input_bridge": pool.submit(
                compile_indigo_input_bridge, bridges_dir / "indigo-input-bridge", sysroot_dir, arch=host_arch
            ),
            "sfb_listener": pool.submit(
                compile_sfb_listener_bridge, bridges_dir / "sfb-listener", sysroot_dir, arch=host_arch
            ),
            "screen_client_sim": pool.submit(
                compile_screen_client_bridge, bridges_dir / "XsimScreenSim.dylib", **guest
            ),
            "input_client_sim": pool.submit(compile_input_client_bridge, bridges_dir / "XsimInput.framework", **guest),
            "screen_server": pool.submit(
                compile_screen_server_bridge, bridges_dir / "screen-server", sysroot_dir, arch=host_arch
            ),
            "fast_fs_sim": pool.submit(compile_fast_fs_bridge, bridges_dir / "XsimFastFsSim.dylib", **guest),
            "appctl": pool.submit(compile_appctl_bridge, bridges_dir / "xsim-appctl", **guest)
            if appctl is None
            else pool.submit(install_prebuilt_bridge, appctl, bridges_dir / "xsim-appctl"),
        }
        for job in as_completed([pair, *jobs.values()]):
            job.result()
        bridges = pair.result()
        for name, job in jobs.items():
            if (info := job.result()) is not None:
                bridges[name] = info
        if (appctl_bridge := bridges_dir / "xsim-appctl").is_file():
            (bridges_dir / CLIPBOARD_BRIDGE_NAME).hardlink_to(appctl_bridge)
        return bridges
    finally:
        pool.shutdown(cancel_futures=True)


def build_overlay(
    *,
    runtime_root: Path,
    sim_system_dir: Path,
    bridges_dir: Path,
    overlay_dir: Path,
) -> dict[str, object]:
    """Construct clean read-only simulator root overlay pointing at `/Volumes/SystemRoot/ios-mount`."""
    make_tree_writable_for_replace(overlay_dir)
    if overlay_dir.exists():
        shutil.rmtree(overlay_dir)
    overlay_dir.mkdir(parents=True, exist_ok=True)

    runtime_guest = darwin_path(CONTAINER_RUNTIME_MOUNT)

    for entry in sorted(runtime_root.iterdir(), key=lambda p: p.name):
        if entry.name == "Applications":
            # Empty directory mountpoint so runtime/Applications bind-mounts RO with ST_RDONLY.
            (overlay_dir / "Applications").mkdir(mode=0o755)
        elif entry.name == "usr":
            continue
        else:
            (overlay_dir / entry.name).symlink_to(f"{runtime_guest}/{entry.name}")

    usr_src = runtime_root / "usr"
    usr_dst = overlay_dir / "usr"
    usr_dst.mkdir(mode=0o755)
    for entry in sorted(usr_src.iterdir(), key=lambda p: p.name):
        if entry.name == "lib":
            continue
        (usr_dst / entry.name).symlink_to(f"{runtime_guest}/usr/{entry.name}")

    lib_src = usr_src / "lib"
    lib_dst = usr_dst / "lib"
    lib_dst.mkdir(mode=0o755)
    for entry in sorted(lib_src.iterdir(), key=lambda p: p.name):
        if entry.name == "system":
            continue
        (lib_dst / entry.name).symlink_to(f"{runtime_guest}/usr/lib/{entry.name}")

    sys_src = lib_src / "system"
    sys_dst = lib_dst / "system"
    sys_dst.mkdir(mode=0o755)

    overrides: dict[str, Path] = {
        "libsystem_sim_kernel.dylib": bridges_dir / "libsystem_sim_kernel.dylib",
        **{name: sim_system_dir / name for name in SIM_SYSTEM_LIBS},
    }
    for entry in sorted(sys_src.iterdir(), key=lambda p: p.name):
        if entry.name in overrides:
            continue
        (sys_dst / entry.name).symlink_to(f"{runtime_guest}/usr/lib/system/{entry.name}")

    installed_overrides: dict[str, str] = {}
    for name, src in overrides.items():
        dst = sys_dst / name
        shutil.copyfile(src, dst)
        os.chmod(dst, 0o444)
        installed_overrides[name] = sha256_file(dst)

    return {
        "overlay_dir": str(overlay_dir),
        "runtime_guest_root": runtime_guest,
        "system_overrides": installed_overrides,
    }


def prepare_runtime(
    *,
    out_dir: Path,
    coresim_root: Path | None = None,
    dmg_path: Path | None = None,
    runtime_root: Path | None = None,
    unpack_runtime_root: bool = False,
    reunpack: bool = False,
    device_profile: Path | None = None,
    catalog_dir: Path | None = None,
    dyld_cache_dir: Path | None = None,
    build_dyld_cache: bool = False,
    rebuild_dyld_cache: bool = False,
    sim_resources_dir: Path | None = None,
    image: str = DEFAULT_IMAGE,
    engine: str = "podman",
    min_free_gib: int = DEFAULT_MIN_FREE_GIB,
    worker: ImageInputs | None = None,
    verified_indexes: Path | None = None,
    inventory: catalog_refresh.Inventory | None = None,
) -> dict[str, object]:
    """Prepare bridges, catalog, and clean read-only overlay for a simulator runtime."""
    if (dmg_path is None) == (runtime_root is None):
        raise ValueError("Specify exactly one of --dmg or --runtime-root")
    if catalog_dir is None:
        raise ValueError("--catalog-dir is required (XSIM_CATALOG_V2 server.v2.tsv + entitlements.bin)")

    want_build_cache = build_dyld_cache or rebuild_dyld_cache
    if worker and (want_build_cache or dmg_path is not None or unpack_runtime_root):
        raise ValueError("Image worker requires an extracted RuntimeRoot and does not launch engines")
    if dyld_cache_dir is not None and want_build_cache:
        raise ValueError("Cannot combine --dyld-cache-dir with --build-dyld-cache or --rebuild-dyld-cache")

    resolved_sim_res: Path | None = None
    if sim_resources_dir is not None:
        resolved_sim_res = Path(sim_resources_dir).resolve()
    elif want_build_cache and runtime_root is not None:
        cand = Path(runtime_root).resolve().parent
        if (cand / "update_dyld_sim_shared_cache").is_file():
            resolved_sim_res = cand
    if want_build_cache:
        if resolved_sim_res is None:
            raise ValueError(
                "--build-dyld-cache requires --sim-resources-dir (directory containing update_dyld_sim_shared_cache)"
            )
        for req in DYLD_SIM_RESOURCES_FILES:
            if not (resolved_sim_res / req).is_file():
                raise FileNotFoundError(f"Missing simulator cache builder asset: {resolved_sim_res / req}")

    out_dir = Path(out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    check_disk_floor(out_dir, min_free_gib)

    own_devices = out_dir / "devices"
    write_device_types(own_devices)
    if coresim_root is None:
        coresim_info = describe_devices(own_devices, device_profile)
    else:
        if coresim_root.is_file():
            source = coresim_root
            coresim_root = out_dir / "CoreSimulator"
            coresim_archive.extract(source, coresim_root)
            coresim_root.chmod(0o555)
        coresim_info = verify_coresim_root(coresim_root, device_profile)
    dyld_cache_info = verify_dyld_cache_dir(dyld_cache_dir)

    if dmg_path is not None:
        if not unpack_runtime_root:
            raise ValueError("--dmg currently requires --unpack-runtime-root for local RO RuntimeRoot binding")
        local_rr = out_dir / "RuntimeRoot"
        if reunpack or not (local_rr / "System/Library/CoreServices/SystemVersion.plist").is_file():
            resolved_rr = unpack_runtime_root_from_dmg(
                dmg_path=dmg_path,
                out_runtime_root=local_rr,
                image=image,
                engine=engine,
                min_free_gib=min_free_gib,
            )
        else:
            resolved_rr = local_rr
    else:
        assert runtime_root is not None
        source_rr = Path(runtime_root).resolve()
        if unpack_runtime_root:
            local_rr = out_dir / "RuntimeRoot"
            if reunpack or not (local_rr / "System/Library/CoreServices/SystemVersion.plist").is_file():
                staged = out_dir / "RuntimeRoot.staging"
                make_tree_writable_for_replace(staged)
                if staged.exists():
                    shutil.rmtree(staged)
                shutil.copytree(source_rr, staged, symlinks=True)
                make_tree_readonly(staged)
                make_tree_writable_for_replace(local_rr)
                if local_rr.exists():
                    shutil.rmtree(local_rr)
                staged.rename(local_rr)
            resolved_rr = local_rr
        else:
            resolved_rr = source_rr

    sys_ver_path = resolved_rr / "System/Library/CoreServices/SystemVersion.plist"
    launchd_sim = resolved_rr / "sbin/launchd_sim"
    if not sys_ver_path.is_file() or not launchd_sim.is_file():
        raise FileNotFoundError(f"Invalid RuntimeRoot (missing SystemVersion.plist or launchd_sim): {resolved_rr}")
    sys_ver = plistlib.loads(sys_ver_path.read_bytes())

    if (worker is not None or dmg_path is not None) and sys_ver.get("ProductVersion") != "26.5":
        raise ValueError("DMG preparation only supports iOS 26.5 simulator bridges")
    if worker is not None:
        toolchain = {"image_id": worker.image_id, "sysroot": worker.sysroot, "sim_system": worker.sim_system}
    else:
        toolchain = extract_toolchain_from_image(image, engine, out_dir / "toolchain-cache")
    arch = sysroot_arch(Path(str(toolchain["sysroot"])))
    if dyld_cache_info is not None and dyld_cache_info["arch"] != arch:
        raise ValueError(f"{dyld_cache_dir} is for {dyld_cache_info['arch']} simulators, this image runs {arch} ones")
    with ThreadPoolExecutor(max_workers=2) as cache_pool:
        cache_job = None
        if want_build_cache:
            assert resolved_sim_res is not None
            cache_job = cache_pool.submit(
                build_dyld_sim_shared_cache,
                runtime_root=resolved_rr,
                sim_resources_dir=resolved_sim_res,
                out_cache_dir=out_dir / "dyld-cache",
                image=image,
                engine=engine,
                darling_root=Path(str(toolchain["sysroot"])),
                arch=arch,
                force=rebuild_dyld_cache,
                min_free_gib=min_free_gib,
            )
        catalog_info = verify_and_install_catalog_v2(catalog_dir, out_dir / "catalog", launchd_sim=launchd_sim)
        if verified_indexes is not None:
            catalog = out_dir / "catalog"
            catalog.chmod(0o755)
            try:
                for name in ("ino-index.bin", "catalog/ro-hash-index.bin"):
                    source = verified_indexes / name
                    source.chmod(0o444)
                    source.replace(out_dir / name)
            finally:
                catalog.chmod(0o555)
        index_job = cache_pool.submit(
            build_runtime_indexes,
            resolved_rr,
            Path(str(catalog_info["catalog_path"])),
            out_dir / "ino-index.bin",
            out_dir / "catalog" / "ro-hash-index.bin",
            force=reunpack or inventory is not None,
            inventory=inventory,
        )
        power = worker.power_bridge if worker else REPO_ROOT / "iokit-power-bridge"
        bridges = _build_bridges(
            runtime_root=resolved_rr,
            sysroot_dir=Path(str(toolchain["sysroot"])),
            sim_system_dir=Path(str(toolchain["sim_system"])),
            bridges_dir=out_dir / "bridges",
            runtime_version=str(sys_ver.get("ProductVersion", "26.5")),
            power_bridge=power if worker or power.is_file() else None,
            appctl=worker.appctl if worker else None,
        )
        overlay_info = build_overlay(
            runtime_root=resolved_rr,
            sim_system_dir=Path(str(toolchain["sim_system"])),
            bridges_dir=out_dir / "bridges",
            overlay_dir=out_dir / "overlay",
        )
        ino_index_info, ro_hash_info = index_job.result()
        if cache_job is not None:
            dyld_cache_info = cache_job.result()
        elif dyld_cache_info is not None and dyld_cache_dir is not None:
            dyld_cache_info["verified_against_runtime"] = verify_dyld_cache_matches_runtime(
                Path(dyld_cache_dir).resolve(),
                resolved_rr,
                arch,
            )
        if dyld_cache_info is not None:
            dyld_cache_info["host_libraries"] = cached_host_libraries(
                Path(str(dyld_cache_info["path"])), arch, image_host_libraries(Path(str(toolchain["sysroot"])), arch)
            )

    manifest = {
        "schema": "xsim-prepared-runtime-v1",
        "engine": engine,
        "image": image,
        "image_id": toolchain["image_id"],
        "runtime_root": str(resolved_rr),
        "runtime_version": str(sys_ver.get("ProductVersion", "")),
        "simulator_arch": arch,
        "runtime_build": str(sys_ver.get("ProductBuildVersion", "")),
        "system_version_sha256": sha256_file(sys_ver_path),
        "launchd_sim_sha256": sha256_file(launchd_sim),
        "ro_hash_index_sha256": str(ro_hash_info["sha256"]),
        "coresim": coresim_info,
        "dyld_cache": dyld_cache_info,
        "catalog": catalog_info,
        "bridges": bridges,
        "overlay": overlay_info,
        "ino_index": ino_index_info,
    }
    manifest_path = out_dir / "prepared-manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
    return manifest


def rebuild_bridges_only(
    out_dir: Path,
    *,
    image: str | None = None,
    engine: str | None = None,
) -> dict[str, object]:
    """Recompile repo-owned bridges and refresh overlay in an existing prepared runtime."""
    out_dir = Path(out_dir).resolve()
    manifest_path = out_dir / "prepared-manifest.json"
    if not manifest_path.is_file():
        raise FileNotFoundError(f"Missing prepared-manifest.json in {out_dir}")
    manifest = json.loads(manifest_path.read_text())
    resolved_rr = Path(str(manifest["runtime_root"])).resolve()
    sys_ver_path = resolved_rr / "System/Library/CoreServices/SystemVersion.plist"
    if not sys_ver_path.is_file():
        raise FileNotFoundError(f"Missing SystemVersion.plist in {resolved_rr}")
    sys_ver = plistlib.loads(sys_ver_path.read_bytes())
    runtime_version = str(sys_ver.get("ProductVersion", manifest.get("runtime_version", "26.5")))

    resolved_image = image or str(manifest.get("image") or "")
    resolved_engine = engine or str(manifest.get("engine") or "")
    if resolved_image and resolved_engine:
        toolchain = extract_toolchain_from_image(resolved_image, resolved_engine, out_dir / "toolchain-cache")
        manifest["image"] = resolved_image
        manifest["engine"] = resolved_engine
        manifest["image_id"] = toolchain["image_id"]
    else:
        receipt_path = out_dir / "toolchain-cache" / "toolchain-receipt.json"
        if not receipt_path.is_file():
            raise FileNotFoundError(f"Missing toolchain-receipt.json in {out_dir / 'toolchain-cache'}")
        toolchain = json.loads(receipt_path.read_text())
    sysroot_dir = Path(str(toolchain["sysroot"]))
    sim_system_dir = Path(str(toolchain["sim_system"]))

    bridges = _build_bridges(
        runtime_root=resolved_rr,
        sysroot_dir=sysroot_dir,
        sim_system_dir=sim_system_dir,
        bridges_dir=out_dir / "bridges",
        runtime_version=runtime_version,
    )
    overlay_info = build_overlay(
        runtime_root=resolved_rr,
        sim_system_dir=sim_system_dir,
        bridges_dir=out_dir / "bridges",
        overlay_dir=out_dir / "overlay",
    )
    write_device_types(out_dir / "devices")
    manifest["bridges"] = bridges
    manifest["overlay"] = overlay_info
    tsv_path = out_dir / "catalog" / "server.v2.tsv"
    if tsv_path.is_file():
        ro_hash_info = build_ro_hash_index(resolved_rr, tsv_path, out_dir / "catalog" / "ro-hash-index.bin")
        manifest["ro_hash_index_sha256"] = str(ro_hash_info["sha256"])
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
    return manifest


def _rewrite_under_root(raw_path: str, src_candidates: Sequence[Path], dst_root: Path) -> str:
    abs_path = Path(os.path.abspath(raw_path))
    resolved_path = Path(raw_path).resolve()
    for base in src_candidates:
        for cand in (abs_path, resolved_path):
            try:
                rel = cand.relative_to(base)
                return str(dst_root / rel)
            except ValueError:
                continue
    return raw_path


def _copy_hot_dir(src: Path, dst: Path) -> None:
    if dst.exists() or dst.is_symlink():
        make_tree_writable_for_replace(dst)
        if dst.is_symlink() or dst.is_file():
            dst.unlink()
        else:
            shutil.rmtree(dst)
    shutil.copytree(src, dst, symlinks=True)


def stage_nvme_from(
    src_dir: Path,
    out_dir: Path,
    *,
    coresim_root: Path | None = None,
    min_free_gib: int = DEFAULT_MIN_FREE_GIB,
) -> dict[str, Any]:
    """Copy hot runtime assets to NVMe `--out-dir` and symlink cold `RuntimeRoot`."""
    src_raw = Path(os.path.abspath(src_dir))
    src_res = Path(src_dir).resolve()
    out_res = Path(out_dir).resolve()
    if out_res == src_res:
        raise ValueError(f"--out-dir must differ from --stage-nvme-from ({src_res})")
    manifest_src = src_res / "prepared-manifest.json"
    if not manifest_src.is_file():
        raise FileNotFoundError(f"Missing prepared-manifest.json in {src_res}")

    out_res.mkdir(parents=True, exist_ok=True)
    check_disk_floor(out_res, min_free_gib)

    manifest = json.loads(manifest_src.read_text(encoding="utf-8"))
    resolved_rr = Path(str(manifest["runtime_root"])).resolve()
    if not (resolved_rr / "sbin/launchd_sim").is_file():
        raise FileNotFoundError(f"Invalid runtime_root in manifest: {resolved_rr}")

    for name in ("dyld-cache", "catalog", "bridges", "overlay", "toolchain-cache"):
        src_item = src_res / name
        if src_item.is_dir():
            _copy_hot_dir(src_item, out_res / name)

    src_ino = src_res / "ino-index.bin"
    dst_ino = out_res / "ino-index.bin"
    if src_ino.is_file():
        if dst_ino.exists() or dst_ino.is_symlink():
            if not dst_ino.is_symlink():
                os.chmod(dst_ino, 0o600)
            dst_ino.unlink()
        shutil.copy2(src_ino, dst_ino)

    dst_rr = out_res / "RuntimeRoot"
    if dst_rr.exists() and not dst_rr.is_symlink():
        make_tree_writable_for_replace(dst_rr)
        shutil.rmtree(dst_rr)
    else:
        dst_rr.unlink(missing_ok=True)
    dst_rr.symlink_to(resolved_rr)

    src_candidates = tuple(dict.fromkeys((src_raw, src_res)))
    manifest["runtime_root"] = str(resolved_rr)
    if isinstance(manifest.get("dyld_cache"), dict) and isinstance(manifest["dyld_cache"].get("path"), str):
        manifest["dyld_cache"]["path"] = _rewrite_under_root(manifest["dyld_cache"]["path"], src_candidates, out_res)
    if isinstance(manifest.get("ino_index"), dict) and isinstance(manifest["ino_index"].get("path"), str):
        manifest["ino_index"]["path"] = _rewrite_under_root(manifest["ino_index"]["path"], src_candidates, out_res)
    if isinstance(manifest.get("catalog"), dict):
        for key in ("catalog_path", "entitlements_path"):
            val = manifest["catalog"].get(key)
            if isinstance(val, str):
                manifest["catalog"][key] = _rewrite_under_root(val, src_candidates, out_res)
    ro_dst = out_res / "catalog" / "ro-hash-index.bin"
    tsv_dst = out_res / "catalog" / "server.v2.tsv"
    if ro_dst.is_file():
        manifest["ro_hash_index_sha256"] = sha256_file(ro_dst)
    elif tsv_dst.is_file() and tsv_dst.read_bytes().startswith(b"XSIM_CATALOG_V2\t"):
        ro_hash_info = build_ro_hash_index(resolved_rr, tsv_dst, ro_dst)
        manifest["ro_hash_index_sha256"] = str(ro_hash_info["sha256"])
    if isinstance(manifest.get("overlay"), dict) and isinstance(manifest["overlay"].get("overlay_dir"), str):
        manifest["overlay"]["overlay_dir"] = _rewrite_under_root(
            manifest["overlay"]["overlay_dir"], src_candidates, out_res
        )
    if isinstance(manifest.get("bridges"), dict):
        for bridge in manifest["bridges"].values():
            if isinstance(bridge, dict) and isinstance(bridge.get("path"), str):
                bridge["path"] = _rewrite_under_root(bridge["path"], src_candidates, out_res)
    if coresim_root is not None:
        if not isinstance(manifest.get("coresim"), dict):
            manifest["coresim"] = {}
        manifest["coresim"]["coresim_root"] = str(Path(coresim_root).resolve())

    receipt_path = out_res / "toolchain-cache" / "toolchain-receipt.json"
    if receipt_path.is_file():
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        for key in ("sysroot", "sim_system"):
            val = receipt.get(key)
            if isinstance(val, str):
                receipt[key] = _rewrite_under_root(val, src_candidates, out_res)
        receipt_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")

    (out_res / "prepared-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return manifest


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    src = parser.add_mutually_exclusive_group(required=False)
    src.add_argument("--dmg", type=Path, help="Path to Apple iOS Simulator .dmg")
    src.add_argument("--runtime-root", type=Path, help="Path to extracted read-only RuntimeRoot directory")
    parser.add_argument(
        "--rebuild-bridges-only",
        action="store_true",
        help="Recompile repo-owned bridges and refresh overlay in an existing --out-dir",
    )
    parser.add_argument(
        "--stage-nvme-from",
        type=Path,
        help="Copy hot prepared runtime assets from <src-dir> into --out-dir and symlink cold RuntimeRoot",
    )
    parser.add_argument(
        "--unpack-runtime-root",
        action="store_true",
        help="Copy RuntimeRoot into <out-dir>/RuntimeRoot (read-only) to avoid FUSE overhead during boot",
    )
    parser.add_argument("--reunpack", action="store_true", help="Force re-unpacking RuntimeRoot if already present")
    parser.add_argument(
        "--coresim-root",
        type=Path,
        help="Optional: Apple's own parts from a CoreSimulator tree, universal Xcode XIP or XcodeSystemResources.pkg",
    )
    parser.add_argument("--device-profile", type=Path, help="Explicit device profile.plist under --coresim-root")
    parser.add_argument("--catalog-dir", type=Path, help="Verified XSIM_CATALOG_V2 directory")
    parser.add_argument("--dyld-cache-dir", type=Path, help="Optional uncompressed dyld_sim_shared_cache_<arch> dir")
    parser.add_argument(
        "--build-dyld-cache",
        action="store_true",
        help="Build matching uncompressed dyld_sim_shared_cache_<arch> in <out-dir>/dyld-cache",
    )
    parser.add_argument(
        "--rebuild-dyld-cache",
        action="store_true",
        help="Force rebuild of <out-dir>/dyld-cache even if already matching RuntimeRoot",
    )
    parser.add_argument(
        "--sim-resources-dir",
        type=Path,
        help="Simulator runtime Contents/Resources dir containing update_dyld_sim_shared_cache",
    )
    parser.add_argument("--out-dir", type=Path, required=True, help="Destination prepared-runtime directory")
    parser.add_argument("--image", default=DEFAULT_IMAGE, help=f"OCI runtime image (default: {DEFAULT_IMAGE})")
    parser.add_argument("--engine", choices=("podman", "docker"), default="podman")
    parser.add_argument("--min-free-gib", type=int, default=DEFAULT_MIN_FREE_GIB)
    args = parser.parse_args(argv)
    if args.rebuild_bridges_only and args.stage_nvme_from is not None:
        parser.error("--rebuild-bridges-only and --stage-nvme-from are mutually exclusive")
    if not args.rebuild_bridges_only and args.stage_nvme_from is None:
        if (args.dmg is None) == (args.runtime_root is None):
            parser.error("one of --dmg or --runtime-root is required unless --rebuild-bridges-only is passed")
        if args.catalog_dir is None:
            parser.error("--catalog-dir is required unless --rebuild-bridges-only is passed")
    return args


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    if args.stage_nvme_from is not None:
        manifest = stage_nvme_from(
            args.stage_nvme_from,
            args.out_dir,
            coresim_root=args.coresim_root,
            min_free_gib=args.min_free_gib,
        )
    elif args.rebuild_bridges_only:
        manifest = rebuild_bridges_only(args.out_dir, image=args.image, engine=args.engine)
    else:
        manifest = prepare_runtime(
            out_dir=args.out_dir,
            coresim_root=args.coresim_root,
            dmg_path=args.dmg,
            runtime_root=args.runtime_root,
            unpack_runtime_root=args.unpack_runtime_root,
            reunpack=args.reunpack,
            device_profile=args.device_profile,
            catalog_dir=args.catalog_dir,
            dyld_cache_dir=args.dyld_cache_dir,
            build_dyld_cache=args.build_dyld_cache,
            rebuild_dyld_cache=args.rebuild_dyld_cache,
            sim_resources_dir=args.sim_resources_dir,
            image=args.image,
            engine=args.engine,
            min_free_gib=args.min_free_gib,
        )
    print(json.dumps(manifest, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
