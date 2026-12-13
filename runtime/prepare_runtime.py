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
from collections.abc import Sequence
from pathlib import Path
from typing import Any

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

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
from runtime.phase_g_webinspector_bridge import compile_webinspector_bridge  # noqa: E402
from runtime.phase_g_xcuitest_bridge import compile_xcuitest_bridge  # noqa: E402
from runtime.phase_h_net_bridge import compile_net_proxy_bridge  # noqa: E402

EXPECTED_TRAMPOLINE_SPECIAL_ADDR = 0x10000169A
EXPECTED_TRAMPOLINE_SPAWN_ADDR = 0x1000016EA
EXPECTED_TRAMPOLINE_SPECIAL_BYTES = bytes.fromhex("4489fee807020000")
EXPECTED_TRAMPOLINE_SPAWN_BYTES = bytes.fromhex("4989d8e893010000")
EXPECTED_TRAMPOLINE_SPAWN_RETURN = "0x16f2"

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

EXPECTED_DYLD_CACHE_FILES = (
    "dyld_sim_shared_cache_x86_64",
    "dyld_sim_shared_cache_x86_64.01",
    "dyld_sim_shared_cache_x86_64.02",
    "dyld_sim_shared_cache_x86_64.03",
    "dyld_sim_shared_cache_x86_64.04",
    "dyld_sim_shared_cache_x86_64.05",
    "dyld_sim_shared_cache_x86_64.map",
)

ENTITLEMENTS_MAGIC = b"XSIM_ENTITLEMENTS_V1\n"
SLOT5_MAGIC = 0xFADE7171
SLOT7_MAGIC = 0xFADE7172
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


def build_sim_kernel_tbd(exports_trie_text: str, install_name: str) -> tuple[str, list[str]]:
    """Parse `llvm-objdump --exports-trie` output and generate a TAPI v4 `.tbd` re-export stub."""
    names = re.findall(r"^0x[0-9A-Fa-f]+\s+(\S+)", exports_trie_text, re.MULTILINE)
    unique_names = list(dict.fromkeys(names))
    if "___init_libsystem_sim_kernel" not in unique_names:
        raise ValueError("Supplied libsystem_sim_kernel.dylib lacks ___init_libsystem_sim_kernel")
    tbd = (
        "--- !tapi-tbd\n"
        "tbd-version: 4\n"
        "targets: [ x86_64-macos ]\n"
        f"install-name: {json.dumps(install_name)}\n"
        "exports:\n"
        "  - targets: [ x86_64-macos ]\n"
        f"    symbols: [ {', '.join(unique_names)} ]\n"
        "...\n"
    )
    return tbd, unique_names


def extract_trampoline_macros(trampoline_bytes: bytes) -> tuple[list[str], dict[str, str]]:
    """Validate Apple `launchd_sim_trampoline` UUID + callsites and emit compiler defines."""
    image = MachOImage(trampoline_bytes)
    tramp_uuid = image.extract_uuid()
    special_off = image.file_offset(EXPECTED_TRAMPOLINE_SPECIAL_ADDR)
    spawn_off = image.file_offset(EXPECTED_TRAMPOLINE_SPAWN_ADDR)
    actual_special = image.data[special_off : special_off + 8]
    actual_spawn = image.data[spawn_off : spawn_off + 8]
    if actual_special != EXPECTED_TRAMPOLINE_SPECIAL_BYTES or actual_spawn != EXPECTED_TRAMPOLINE_SPAWN_BYTES:
        raise ValueError(
            "Supplied launchd_sim_trampoline ABI does not match expected SETEXEC callsites: "
            f"special={actual_special.hex()} spawn={actual_spawn.hex()}"
        )
    macros = [
        "-DXSIM_TRAMPOLINE_UUID=" + ",".join(hex(b) for b in tramp_uuid),
        "-DXSIM_TRAMPOLINE_SPAWN_CALLSITE=" + ",".join(hex(b) for b in actual_spawn),
        f"-DXSIM_TRAMPOLINE_SPAWN_RETURN={EXPECTED_TRAMPOLINE_SPAWN_RETURN}",
    ]
    meta = {
        "x86_uuid": tramp_uuid.hex(),
        "special_addr": hex(EXPECTED_TRAMPOLINE_SPECIAL_ADDR),
        "spawn_addr": hex(EXPECTED_TRAMPOLINE_SPAWN_ADDR),
        "spawn_return_offset": EXPECTED_TRAMPOLINE_SPAWN_RETURN,
    }
    return macros, meta


def _is_hex(value: str, length: int) -> bool:
    return len(value) == length and all(c in "0123456789abcdef" for c in value)


def verify_and_install_catalog_v2(catalog_dir: Path, out_catalog_dir: Path) -> dict[str, object]:
    """Validate XSIM_CATALOG_V2 (`server.v2.tsv` + `entitlements.bin`) and install `0444` copies."""
    catalog_dir = Path(catalog_dir)
    tsv_src = catalog_dir / "server.v2.tsv"
    ent_src = catalog_dir / "entitlements.bin"
    if not tsv_src.is_file() or not ent_src.is_file():
        raise FileNotFoundError(f"Expected server.v2.tsv and entitlements.bin in {catalog_dir}")

    tsv_bytes = tsv_src.read_bytes()
    ent_bytes = ent_src.read_bytes()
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

    actual_ent_sha = sha256_bytes(ent_bytes)
    if actual_ent_sha != ent_sha:
        raise ValueError(f"entitlements.bin SHA mismatch: header={ent_sha}, actual={actual_ent_sha}")

    for line_no, raw_line in enumerate(lines[1:], start=2):
        fields = raw_line.split("\t")
        if len(fields) != 24:
            raise ValueError(f"Line {line_no}: expected 24 fields, got {len(fields)}")
        if not (_is_hex(fields[0], 64) and _is_hex(fields[1], 64) and _is_hex(fields[6], 40)):
            raise ValueError(f"Line {line_no}: invalid image/slice/cdhash digest")
        if not (_is_hex(fields[9], 64) and _is_hex(fields[10], 64) and _is_hex(fields[11], 64)):
            raise ValueError(f"Line {line_no}: invalid verdict/policy/validator digest")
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
            if off > len(ent_bytes) or length > len(ent_bytes) - off:
                raise ValueError(f"Line {line_no}: span out of entitlements.bin bounds")
            blob = ent_bytes[off : off + length]
            if sha256_bytes(blob) != blob_sha:
                raise ValueError(f"Line {line_no}: blob SHA mismatch at col {idx}")
            if magic is not None and (len(blob) < 8 or struct.unpack_from(">II", blob, 0) != (magic, length)):
                raise ValueError(f"Line {line_no}: invalid slot magic {magic:#x} at col {idx}")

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
    header_struct = struct.Struct(INO_INDEX_HEADER_FMT)
    rec_struct = struct.Struct(INO_INDEX_RECORD_FMT)

    if not force and out_path.is_file():
        try:
            with out_path.open("rb") as fh:
                hdr_bytes = fh.read(header_struct.size)
            if len(hdr_bytes) == header_struct.size:
                magic, version, reserved, cached_root_ino, count, strings_bytes = header_struct.unpack(hdr_bytes)
                expected_bytes = header_struct.size + count * rec_struct.size + strings_bytes
                if (
                    magic == INO_INDEX_MAGIC
                    and version == 1
                    and reserved == 0
                    and cached_root_ino == root_ino
                    and out_path.stat().st_size == expected_bytes
                ):
                    return {
                        "path": str(out_path),
                        "root_ino": root_ino,
                        "entry_count": count,
                        "size_bytes": expected_bytes,
                    }
        except OSError:
            pass

    entries: list[tuple[int, bytes]] = [(root_ino, b"")]
    stack: list[tuple[bytes, bytes]] = [(os.fsencode(runtime_root), b"")]
    while stack:
        dir_path, rel_prefix = stack.pop()
        with os.scandir(dir_path) as it:
            for item in it:
                rel = item.name if not rel_prefix else rel_prefix + b"/" + item.name
                entries.append((item.inode(), rel))
                if item.is_dir(follow_symlinks=False):
                    stack.append((item.path, rel))

    entries.sort(key=lambda pair: (pair[0], pair[1]))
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


def _hash_file_full_and_slice(
    path: Path,
    slice_offset: int,
    slice_size: int,
    *,
    file_size: int,
) -> tuple[bytes, bytes]:
    img_hasher = hashlib.sha256()
    with path.open("rb") as fh:
        while chunk := fh.read(262144):
            img_hasher.update(chunk)
        img_digest = img_hasher.digest()
        if slice_offset == 0 and slice_size == file_size:
            return img_digest, img_digest
        slice_hasher = hashlib.sha256()
        fh.seek(slice_offset)
        remaining = slice_size
        while remaining > 0:
            block = fh.read(min(262144, remaining))
            if not block:
                raise OSError(f"Unexpected EOF hashing slice of {path}")
            slice_hasher.update(block)
            remaining -= len(block)
        return img_digest, slice_hasher.digest()


def build_ro_hash_index(
    runtime_root: Path,
    catalog_tsv: Path,
    out_path: Path,
    *,
    force: bool = False,
) -> dict[str, object]:
    """Build or reuse pinned binary RO executable SHA-256 index (`XSIMROH1`) for `SignatureCatalog`."""
    runtime_root = Path(runtime_root).resolve()
    catalog_tsv = Path(catalog_tsv)
    out_path = Path(out_path)
    tsv_lines = catalog_tsv.read_text(encoding="utf-8").splitlines()
    if not tsv_lines:
        raise ValueError(f"Empty catalog TSV: {catalog_tsv}")
    hdr_fields = tsv_lines[0].split("\t")
    if len(hdr_fields) < 2 or hdr_fields[0] not in {"XSIM_CATALOG_V1", "XSIM_CATALOG_V2"}:
        raise ValueError(f"Invalid catalog TSV header in {catalog_tsv}: {tsv_lines[0]!r}")
    gen_hex = hdr_fields[1]
    if not _is_hex(gen_hex, 64):
        raise ValueError(f"Malformed catalog generation SHA-256 in {catalog_tsv}")
    gen_bytes = bytes.fromhex(gen_hex)

    root_ino = runtime_root.stat().st_ino
    header_struct = struct.Struct(RO_HASH_INDEX_HEADER_FMT)
    rec_struct = struct.Struct(RO_HASH_INDEX_RECORD_FMT)

    if not force and out_path.is_file():
        try:
            with out_path.open("rb") as fh:
                hdr_bytes = fh.read(header_struct.size)
            if len(hdr_bytes) == header_struct.size:
                magic, version, reserved, cached_gen, cached_root_ino, count = header_struct.unpack(hdr_bytes)
                expected_bytes = header_struct.size + count * rec_struct.size
                if (
                    magic == RO_HASH_INDEX_MAGIC
                    and version == 1
                    and reserved == 0
                    and cached_gen == gen_bytes
                    and cached_root_ino == root_ino
                    and out_path.stat().st_size == expected_bytes
                ):
                    return {
                        "path": str(out_path),
                        "sha256": sha256_file(out_path),
                        "record_count": count,
                        "size_bytes": expected_bytes,
                    }
        except OSError:
            pass

    records_by_size: dict[int, dict[bytes, tuple[bytes, int, int]]] = {}
    for raw_line in tsv_lines[1:]:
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

    rows: list[tuple[int, int, int, int, int, int, int, int, bytes, bytes]] = []
    stack: list[Path] = [runtime_root]
    while stack:
        dir_path = stack.pop()
        with os.scandir(dir_path) as it:
            for item in it:
                if item.is_symlink():
                    continue
                if item.is_dir(follow_symlinks=False):
                    stack.append(Path(item.path))
                    continue
                if not item.is_file(follow_symlinks=False):
                    continue
                st = item.stat(follow_symlinks=False)
                candidates = records_by_size.get(st.st_size)
                if not candidates:
                    continue
                fpath = Path(item.path)
                img_sha = hashlib.sha256()
                with fpath.open("rb") as fh:
                    while chunk := fh.read(262144):
                        img_sha.update(chunk)
                img_digest = img_sha.digest()
                matched = candidates.get(img_digest)
                if matched is None:
                    continue
                exp_slc_digest, soff, ssize = matched
                if soff == 0 and ssize == st.st_size:
                    slc_digest = img_digest
                else:
                    _, slc_digest = _hash_file_full_and_slice(fpath, soff, ssize, file_size=st.st_size)
                if slc_digest != exp_slc_digest:
                    continue
                mtim_sec, mtim_nsec = divmod(st.st_mtime_ns, 1_000_000_000)
                ctim_sec, ctim_nsec = divmod(st.st_ctime_ns, 1_000_000_000)
                rows.append(
                    (
                        st.st_ino,
                        st.st_size,
                        mtim_sec,
                        mtim_nsec,
                        ctim_sec,
                        ctim_nsec,
                        soff,
                        ssize,
                        img_digest,
                        slc_digest,
                    )
                )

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

    if device_profile is None:
        devicetypes = coresim_root / "Library/Developer/CoreSimulator/Profiles/DeviceTypes"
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
        if not device_profile.is_relative_to(coresim_root):
            raise ValueError(f"Device profile {device_profile} must live under --coresim-root {coresim_root}")

    profile = plistlib.loads(device_profile.read_bytes())
    cs_info = plistlib.loads(coresim_info.read_bytes())
    return {
        "coresim_root": str(coresim_root),
        "coresimulator_version": str(cs_info.get("CFBundleVersion", "")),
        "device_profile_rel": str(device_profile.relative_to(coresim_root)),
        "device_profile_sha256": sha256_file(device_profile),
        "device_type_name": device_profile.parent.parent.parent.name.removesuffix(".simdevicetype"),
        "model_identifier": str(profile.get("modelIdentifier", "")),
    }


def verify_dyld_cache_dir(dyld_cache_dir: Path | None) -> dict[str, object] | None:
    """Validate optional uncompressed `dyld_sim_shared_cache_x86_64*` directory."""
    if dyld_cache_dir is None:
        return None
    cache_dir = Path(dyld_cache_dir).resolve()
    if not cache_dir.is_dir():
        raise FileNotFoundError(f"Missing dyld shared cache dir: {cache_dir}")
    files: dict[str, int] = {}
    for rel in EXPECTED_DYLD_CACHE_FILES:
        p = cache_dir / rel
        if not p.is_file() or p.stat().st_size == 0:
            raise FileNotFoundError(f"Missing or empty dyld shared cache file: {p}")
        files[rel] = p.stat().st_size
    return {"path": str(cache_dir), "files": files}


DYLD_CACHE_HEADER_MAGIC = b"dyld_v1  x86_64"
DYLD_CACHE_VERIFY_PATHS = (
    "/usr/lib/libobjc.A.dylib",
    "/usr/lib/system/libdyld.dylib",
)
DYLD_SIM_RESOURCES_FILES = (
    "update_dyld_sim_shared_cache",
    "dylib-order.txt",
    "dirty-data-segments-order.txt",
)


def verify_dyld_cache_matches_runtime(cache_dir: Path, runtime_root: Path) -> dict[str, object]:
    """Verify `dyld_sim_shared_cache_x86_64` image `(inode, mtime)` entries match `runtime_root`."""
    header_path = Path(cache_dir).resolve() / "dyld_sim_shared_cache_x86_64"
    rr = Path(runtime_root).resolve()
    if not header_path.is_file():
        raise FileNotFoundError(f"Missing dyld shared cache header: {header_path}")

    with header_path.open("rb") as fh:
        hdr = fh.read(512)
        if len(hdr) < 512 or not hdr.startswith(DYLD_CACHE_HEADER_MAGIC):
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

        records: list[tuple[int, int, int]] = []
        min_path_off: int | None = None
        max_path_off = 0
        for idx in range(images_cnt):
            _, mtime, inode, path_off, _ = struct.unpack_from("<QQQII", table, idx * 32)
            records.append((mtime, inode, path_off))
            if min_path_off is None or path_off < min_path_off:
                min_path_off = path_off
            if path_off > max_path_off:
                max_path_off = path_off

        entries: dict[str, tuple[int, int]] = {}
        if min_path_off is not None and (max_path_off - min_path_off) < 16 * 1024 * 1024:
            fh.seek(min_path_off)
            str_blob = fh.read((max_path_off - min_path_off) + 512)
            for mtime, inode, path_off in records:
                rel = path_off - min_path_off
                end = str_blob.find(b"\x00", rel)
                raw_path = str_blob[rel:] if end == -1 else str_blob[rel:end]
                entries[raw_path.decode("utf-8", errors="replace")] = (mtime, inode)
        else:
            for mtime, inode, path_off in records:
                fh.seek(path_off)
                chunk = fh.read(1024)
                raw_path = chunk.split(b"\x00", 1)[0]
                entries[raw_path.decode("utf-8", errors="replace")] = (mtime, inode)

    checked: dict[str, dict[str, int]] = {}
    for rel_path in DYLD_CACHE_VERIFY_PATHS:
        if rel_path not in entries:
            raise ValueError(f"dyld shared cache {header_path} missing required image entry {rel_path}")
        cached_mtime, cached_ino = entries[rel_path]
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
    return {"images_count": images_cnt, "checked": checked}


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


def build_dyld_sim_shared_cache(
    *,
    runtime_root: Path,
    sim_resources_dir: Path,
    out_cache_dir: Path,
    image: str,
    engine: str,
    force: bool = False,
    min_free_gib: int = DEFAULT_MIN_FREE_GIB,
) -> dict[str, object]:
    """Build an uncompressed `dyld_sim_shared_cache_x86_64*` directory matching `runtime_root`."""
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
            matched = verify_dyld_cache_matches_runtime(cache_dir, rr)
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

    res_mount = "/var/lib/xsim/sim-resources"
    tools_darwin = "/Volumes/SystemRoot/usr/local/libexec/xsim/dyld-cache-tools"
    res_darwin = darwin_path(res_mount)
    rr_darwin = darwin_path(CONTAINER_RUNTIME_MOUNT)
    cache_darwin = darwin_path(CONTAINER_DYLD_CACHE_MOUNT)
    force_flag = " -force" if force else ""
    container_script = (
        "set -eu\n"
        "trap 'darling shutdown >/dev/null 2>&1 || true' EXIT\n"
        "darling shell /usr/bin/env "
        f"DYLD_LIBRARY_PATH={shlex.quote(tools_darwin)} "
        f"DYLD_FALLBACK_LIBRARY_PATH={shlex.quote(tools_darwin)} "
        f"DYLD_INSERT_LIBRARIES={shlex.quote(tools_darwin + '/redirect_host_libs.dylib')} "
        f"XSIM_DYLD_STUB_LIBS_DIR={shlex.quote(tools_darwin + '/stub-host-libs')} "
        f"{shlex.quote(res_darwin + '/update_dyld_sim_shared_cache')} "
        f"-root {shlex.quote(rr_darwin)} "
        f"-cache_dir {shlex.quote(cache_darwin)} "
        "-arch x86_64 "
        f"-dylib_order_file {shlex.quote(res_darwin + '/dylib-order.txt')} "
        f"-dirty_data_order_file {shlex.quote(res_darwin + '/dirty-data-segments-order.txt')} "
        f"-verbose -stats{force_flag}\n"
        f"chmod 0755 {shlex.quote(CONTAINER_DYLD_CACHE_MOUNT)}\n"
        f"chmod 0644 {shlex.quote(CONTAINER_DYLD_CACHE_MOUNT)}/*\n"
    )
    argv = build_oci_run_argv(
        engine=engine,
        image=image,
        session_id=f"dyldcache-{os.getpid()}",
        mounts=(
            (rr, CONTAINER_RUNTIME_MOUNT, "ro"),
            (res_dir, res_mount, "ro"),
            (staged, CONTAINER_DYLD_CACHE_MOUNT, "rw"),
        ),
        env_vars=(
            ("DPREFIX", "/tmp/xsim-dyld/pfx"),
            ("DSERVER_LOG_LEVEL", "warning"),
        ),
        command=("bash", "-c", container_script),
    )
    img_idx = argv.index(image)
    argv[img_idx:img_idx] = ["--tmpfs", "/tmp/xsim-dyld:rw,size=256m"]
    subprocess.run(argv, check=True)

    verify_dyld_cache_dir(staged)
    matched = verify_dyld_cache_matches_runtime(staged, rr)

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

    container_script = """
set -eu
mkdir -p /ios-mount
apfs-fuse -o ro /ios.dmg /ios-mount
trap 'fusermount3 -u /ios-mount || true' EXIT
rr=""
for cand in \\
    /ios-mount/root/Library/Developer/CoreSimulator/Profiles/Runtimes/*.simruntime/Contents/Resources/RuntimeRoot \\
    /ios-mount/root/*.simruntime/Contents/Resources/RuntimeRoot \\
    /ios-mount/root/RuntimeRoot; do
  if [ -f "$cand/System/Library/CoreServices/SystemVersion.plist" ]; then
    rr="$cand"
    break
  fi
done
if [ -z "$rr" ]; then
  plist=$(find /ios-mount/root -maxdepth 15 \\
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
"""
    session_id = f"unpack-{os.getpid()}"
    argv = build_oci_run_argv(
        engine=engine,
        image=image,
        session_id=session_id,
        mounts=(
            (dmg_path, "/ios.dmg", "ro"),
            (staged, "/var/lib/xsim/unpack", "rw"),
        ),
        command=("bash", "-c", container_script),
    )
    subprocess.run(argv, check=True)
    make_tree_readonly(staged)
    make_tree_writable_for_replace(out_runtime_root)
    if out_runtime_root.exists():
        shutil.rmtree(out_runtime_root)
    staged.rename(out_runtime_root)
    return out_runtime_root


def build_per_runtime_bridges(
    *,
    runtime_root: Path,
    sysroot_dir: Path,
    sim_system_dir: Path,
    bridges_dir: Path,
) -> dict[str, object]:
    """Compile the two runtime-bound Mach-O adapters (`libsystem_sim_kernel.dylib` & `XsimBootstrapSpawn.dylib`)."""
    clang = find_llvm_tool(("clang-19",), ("/usr/lib/llvm-19/bin/clang-19",))
    lld = find_llvm_tool(("ld64.lld",), ("/usr/lib/llvm-19/bin/ld64.lld",))
    objdump = find_llvm_tool(("llvm-objdump-19",), ("/usr/lib/llvm-19/bin/llvm-objdump-19",))

    make_tree_writable_for_replace(bridges_dir)
    if bridges_dir.exists():
        shutil.rmtree(bridges_dir)
    work = bridges_dir / "work"
    link_dir = work / "sim-link"
    work.mkdir(parents=True, exist_ok=True)
    link_dir.mkdir(parents=True, exist_ok=True)

    # 1. libsystem_sim_kernel.dylib (Mach-O platform 7, re-exporting user RuntimeRoot binary)
    orig_sim_kernel = runtime_root / "usr/lib/system/libsystem_sim_kernel.dylib"
    if not orig_sim_kernel.is_file():
        raise FileNotFoundError(f"Missing original simulator kernel dylib: {orig_sim_kernel}")
    exports_text = subprocess.check_output(
        [objdump, "--macho", "--arch=x86_64", "--exports-trie", str(orig_sim_kernel)],
        text=True,
    )
    orig_install_name = darwin_path(f"{CONTAINER_RUNTIME_MOUNT}/usr/lib/system/libsystem_sim_kernel.dylib")
    tbd_text, export_names = build_sim_kernel_tbd(exports_text, orig_install_name)
    tbd_path = work / "original-sim-kernel.tbd"
    tbd_path.write_text(tbd_text)

    base_cflags = [
        clang,
        "--target=x86_64-apple-macos11.0",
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

    sim_kernel_out = bridges_dir / "libsystem_sim_kernel.dylib"
    subprocess.run(
        [
            lld,
            "-dylib",
            "-arch",
            "x86_64",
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
        [objdump, "--macho", "--arch=x86_64", "--exports-trie", str(sim_kernel_out)],
        text=True,
    )
    for sym in EXPECTED_SIM_KERNEL_EXPORTS:
        if sym not in built_exports:
            raise RuntimeError(f"Built libsystem_sim_kernel.dylib missing expected export {sym}")

    # 2. XsimBootstrapSpawn.dylib (Mach-O platform 1, SETEXEC action adapter for launchd_sim_trampoline)
    trampoline = runtime_root / "sbin/launchd_sim_trampoline"
    if not trampoline.is_file():
        raise FileNotFoundError(f"Missing Apple host trampoline: {trampoline}")
    tramp_macros, tramp_meta = extract_trampoline_macros(trampoline.read_bytes())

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

    bootstrap_spawn_out = bridges_dir / "XsimBootstrapSpawn.dylib"
    install_name_spawn = darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/XsimBootstrapSpawn.dylib")
    subprocess.run(
        [
            lld,
            "-dylib",
            "-arch",
            "x86_64",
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
    shutil.rmtree(work)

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
    cc = shutil.which("cc") or find_llvm_tool(("clang", "clang-19", "gcc"))
    kernel_dir = REPO_ROOT / "adapters" / "kernel"
    src = kernel_dir / "iokit_power_bridge.c"
    if not src.is_file():
        raise FileNotFoundError(f"Missing iokit_power_bridge source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    if output_path.exists():
        os.chmod(output_path, 0o755)
        output_path.unlink()
    cmd = [
        cc,
        "-O2",
        "-Wall",
        "-Wextra",
        f"-I{kernel_dir}",
        str(src),
        *pkg_config_flags("libsystemd"),
        "-o",
        str(output_path),
    ]
    subprocess.run(cmd, check=True)
    os.chmod(output_path, 0o755)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


def compile_spawn_stdio_bridge(
    output_path: Path,
    runtime_version: str = "26.5",
) -> dict[str, object]:
    """Compile opt-in iOS-simulator stdio capture dylib from `adapters/display/spawn_stdio_sim.c`."""
    clang = find_llvm_tool(("clang-19",), ("/usr/lib/llvm-19/bin/clang-19",))
    lld = find_llvm_tool(("ld64.lld",), ("/usr/lib/llvm-19/bin/ld64.lld",))
    src = REPO_ROOT / "adapters" / "display" / "spawn_stdio_sim.c"
    if not src.is_file():
        raise FileNotFoundError(f"Missing spawn_stdio_sim source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    if output_path.exists():
        os.chmod(output_path, 0o755)
        output_path.unlink()
    work = output_path.parent / f".work-{output_path.stem}"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True, exist_ok=True)
    try:
        obj = work / "spawn_stdio_sim.o"
        tbd = work / "libSystem.tbd"
        subprocess.run(
            [
                clang,
                f"--target=x86_64-apple-ios{runtime_version}-simulator",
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
            "targets:         [ x86_64-ios-simulator ]\n"
            "install-name:    '/usr/lib/libSystem.B.dylib'\n"
            "current-version: 1.0.0\n"
            "compatibility-version: 1.0.0\n"
            "exports:\n"
            "  - targets:         [ x86_64-ios-simulator ]\n"
            "    symbols:         [ _close, _dup2, _getenv, _open, _unsetenv ]\n"
            "...\n"
        )
        install_name = darwin_path(f"{CONTAINER_PREPARED_MOUNT}/bridges/XsimSpawnStdioSim.dylib")
        subprocess.run(
            [
                lld,
                "-arch",
                "x86_64",
                "-platform_version",
                "ios-simulator",
                runtime_version,
                runtime_version,
                "-dylib",
                "-install_name",
                install_name,
                "-o",
                str(output_path),
                str(obj),
                str(tbd),
            ],
            check=True,
        )
    finally:
        shutil.rmtree(work, ignore_errors=True)
    os.chmod(output_path, 0o555)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


def compile_indigo_input_bridge(
    output_path: Path,
    sysroot_dir: Path,
) -> dict[str, object]:
    """Compile host Mach-O `indigo-input-bridge` from `adapters/display/indigo_input_bridge.c`."""
    clang = find_llvm_tool(("clang-19",), ("/usr/lib/llvm-19/bin/clang-19",))
    lld = find_llvm_tool(("ld64.lld",), ("/usr/lib/llvm-19/bin/ld64.lld",))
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
    if output_path.exists():
        os.chmod(output_path, 0o755)
        output_path.unlink()
    work = output_path.parent / f".work-{output_path.stem}"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True, exist_ok=True)
    try:
        objs: list[str] = []
        for idx, (src, extra) in enumerate(sources):
            obj = work / f"obj-{idx}-{src.stem}.o"
            subprocess.run(
                [
                    clang,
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
                ],
                check=True,
            )
            objs.append(str(obj))
        subprocess.run(
            [
                lld,
                "-arch",
                "x86_64",
                "-platform_version",
                "macos",
                "11.0",
                "11.0",
                "-syslibroot",
                str(sysroot_dir),
                f"-L{sysroot_dir / 'usr/lib'}",
                "-lSystem",
                "-o",
                str(output_path),
                *objs,
            ],
            check=True,
        )
    finally:
        shutil.rmtree(work, ignore_errors=True)
    os.chmod(output_path, 0o555)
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
    clang = find_llvm_tool(("clang-19",), ("/usr/lib/llvm-19/bin/clang-19",))
    lld = find_llvm_tool(("ld64.lld",), ("/usr/lib/llvm-19/bin/ld64.lld",))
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


def compile_audio_host_bridge(
    output_path: Path,
    runtime_version: str = "26.5",
) -> dict[str, object]:
    """Compile iOS-simulator CoreAudio HAL interpose dylib from `adapters/display/audio_host_sim.c`."""
    clang = find_llvm_tool(("clang-19",), ("/usr/lib/llvm-19/bin/clang-19",))
    lld = find_llvm_tool(("ld64.lld",), ("/usr/lib/llvm-19/bin/ld64.lld",))
    src = REPO_ROOT / "adapters" / "display" / "audio_host_sim.c"
    if not src.is_file():
        raise FileNotFoundError(f"Missing audio_host_sim source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    if output_path.exists():
        os.chmod(output_path, 0o755)
        output_path.unlink()
    work = output_path.parent / f".work-{output_path.stem}"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True, exist_ok=True)
    try:
        obj = work / "audio_host_sim.o"
        sys_tbd = work / "libSystem.tbd"
        ca_tbd = work / "CoreAudio.tbd"
        subprocess.run(
            [
                clang,
                f"--target=x86_64-apple-ios{runtime_version}-simulator",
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
            "targets:         [ x86_64-ios-simulator ]\n"
            "install-name:    '/usr/lib/libSystem.B.dylib'\n"
            "current-version: 1.0.0\n"
            "compatibility-version: 1.0.0\n"
            "exports:\n"
            "  - targets:         [ x86_64-ios-simulator ]\n"
            "    symbols:\n"
            "      - ___error\n"
            "      - _close\n"
            "      - _connect\n"
            "      - _dlsym\n"
            "      - _getenv\n"
            "      - _mach_absolute_time\n"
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
            "targets:         [ x86_64-ios-simulator ]\n"
            "install-name:    '/System/Library/Frameworks/CoreAudio.framework/CoreAudio'\n"
            "current-version: 1.0.0\n"
            "compatibility-version: 1.0.0\n"
            "exports:\n"
            "  - targets:         [ x86_64-ios-simulator ]\n"
            "    symbols:\n"
            "      - _AudioDeviceCreateIOProcID\n"
            "      - _AudioDeviceCreateIOProcIDWithBlock\n"
            "      - _AudioDeviceDestroyIOProcID\n"
            "      - _AudioDeviceGetCurrentTime\n"
            "      - _AudioDeviceStart\n"
            "      - _AudioDeviceStop\n"
            "      - _AudioObjectAddPropertyListener\n"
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
                "x86_64",
                "-platform_version",
                "ios-simulator",
                runtime_version,
                runtime_version,
                "-dylib",
                "-install_name",
                install_name,
                "-o",
                str(output_path),
                str(obj),
                str(sys_tbd),
                str(ca_tbd),
            ],
            check=True,
        )
    finally:
        shutil.rmtree(work, ignore_errors=True)
    os.chmod(output_path, 0o555)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


APPCTL_ENTITLEMENTS: dict[str, object] = {
    "application-identifier": "dev.stackflip.xsim-appctl",
    "com.apple.Pasteboard.background-access": True,
    "com.apple.Pasteboard.paste-unchecked": True,
    "com.apple.UIKit.status-bar-override-allow": True,
    "com.apple.application-identifier": "dev.stackflip.xsim-appctl",
    "com.apple.backboardd.debugapplications": True,
    "com.apple.backboardd.launchapplications": True,
    "com.apple.backboardd.setDeviceOrientation": True,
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


def compile_appctl_bridge(
    output_path: Path,
    runtime_version: str = "26.5",
    sdk_root: Path | None = None,
) -> dict[str, object] | None:
    """Compile and ad-hoc sign `runtime/xsim_appctl.m` for in-guest lifecycle control."""
    sdk = resolve_ios_sim_sdk(sdk_root)
    if sdk is None:
        return None
    clang = find_llvm_tool(("clang-19",), ("/usr/lib/llvm-19/bin/clang-19",))
    lld = find_llvm_tool(("ld64.lld",), ("/usr/lib/llvm-19/bin/ld64.lld",))
    src = REPO_ROOT / "runtime" / "xsim_appctl.m"
    if not src.is_file():
        raise FileNotFoundError(f"Missing xsim_appctl source: {src}")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    if output_path.exists():
        os.chmod(output_path, 0o755)
        output_path.unlink()
    work = output_path.parent / f".work-{output_path.stem}"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True, exist_ok=True)
    try:
        obj = work / "xsim_appctl.o"
        info_plist = work / "Info.plist"
        info_plist.write_bytes(
            plistlib.dumps(
                {
                    "CFBundleIdentifier": "dev.stackflip.xsim-appctl",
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
                "--target=x86_64-apple-ios17.0-simulator",
                "-isysroot",
                str(sdk),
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
                "x86_64",
                "-platform_version",
                "ios-simulator",
                "17.0",
                runtime_version,
                "-syslibroot",
                str(sdk),
                "-sectcreate",
                "__TEXT",
                "__info_plist",
                str(info_plist),
                "-framework",
                "Foundation",
                "-lobjc",
                "-lSystem",
                "-o",
                str(output_path),
                str(obj),
            ],
            check=True,
        )
    finally:
        shutil.rmtree(work, ignore_errors=True)
    sign_macho_adhoc(output_path, identifier="dev.stackflip.xsim-appctl", entitlements=APPCTL_ENTITLEMENTS)
    os.chmod(output_path, 0o555)
    return {
        "path": str(output_path),
        "sha256": sha256_file(output_path),
    }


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
    coresim_root: Path,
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
) -> dict[str, object]:
    """Prepare bridges, catalog, and clean read-only overlay for a simulator runtime."""
    if (dmg_path is None) == (runtime_root is None):
        raise ValueError("Specify exactly one of --dmg or --runtime-root")
    if catalog_dir is None:
        raise ValueError("--catalog-dir is required (XSIM_CATALOG_V2 server.v2.tsv + entitlements.bin)")

    want_build_cache = build_dyld_cache or rebuild_dyld_cache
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

    toolchain = extract_toolchain_from_image(image, engine, out_dir / "toolchain-cache")
    bridges = build_per_runtime_bridges(
        runtime_root=resolved_rr,
        sysroot_dir=Path(str(toolchain["sysroot"])),
        sim_system_dir=Path(str(toolchain["sim_system"])),
        bridges_dir=out_dir / "bridges",
    )
    bridges["iokit_power_bridge"] = compile_iokit_power_bridge(out_dir / "bridges" / "iokit-power-bridge")
    bridges["spawn_stdio_sim"] = compile_spawn_stdio_bridge(
        out_dir / "bridges" / "XsimSpawnStdioSim.dylib",
        runtime_version=str(sys_ver.get("ProductVersion", "26.5")),
    )
    bridges["audio_host_sim"] = compile_audio_host_bridge(
        out_dir / "bridges" / "XsimAudioHostSim.dylib",
        runtime_version=str(sys_ver.get("ProductVersion", "26.5")),
    )
    bridges["a11y_host_sim"] = compile_a11y_host_bridge(
        out_dir / "bridges" / "XsimA11yHostSim.dylib",
        runtime_version=str(sys_ver.get("ProductVersion", "26.5")),
    )
    bridges["webinspector_sim"] = compile_webinspector_bridge(
        out_dir / "bridges" / "XsimWebInspectorSim.dylib",
        runtime_version=str(sys_ver.get("ProductVersion", "26.5")),
    )
    bridges["xcuitest_bridge"] = compile_xcuitest_bridge(
        None,
        out_dir / "bridges" / "XsimXCUITestBridge.dylib",
        runtime_version=str(sys_ver.get("ProductVersion", "26.5")),
    )
    bridges["net_proxy_sim"] = compile_net_proxy_bridge(
        out_dir / "bridges" / "XsimNetProxySim.dylib",
        runtime_version=str(sys_ver.get("ProductVersion", "26.5")),
    )
    bridges["indigo_input_bridge"] = compile_indigo_input_bridge(
        out_dir / "bridges" / "indigo-input-bridge",
        Path(str(toolchain["sysroot"])),
    )
    appctl_info = compile_appctl_bridge(
        out_dir / "bridges" / "xsim-appctl",
        runtime_version=str(sys_ver.get("ProductVersion", "26.5")),
    )
    if appctl_info is not None:
        bridges["appctl"] = appctl_info
    catalog_info = verify_and_install_catalog_v2(catalog_dir, out_dir / "catalog")
    ro_hash_info = build_ro_hash_index(
        resolved_rr,
        Path(str(catalog_info["catalog_path"])),
        out_dir / "catalog" / "ro-hash-index.bin",
        force=reunpack,
    )
    overlay_info = build_overlay(
        runtime_root=resolved_rr,
        sim_system_dir=Path(str(toolchain["sim_system"])),
        bridges_dir=out_dir / "bridges",
        overlay_dir=out_dir / "overlay",
    )
    ino_index_info = build_runtime_ino_index(resolved_rr, out_dir / "ino-index.bin", force=reunpack)

    if dyld_cache_info is not None and dyld_cache_dir is not None:
        dyld_cache_info["verified_against_runtime"] = verify_dyld_cache_matches_runtime(
            Path(dyld_cache_dir).resolve(),
            resolved_rr,
        )
    elif want_build_cache:
        assert resolved_sim_res is not None
        dyld_cache_info = build_dyld_sim_shared_cache(
            runtime_root=resolved_rr,
            sim_resources_dir=resolved_sim_res,
            out_cache_dir=out_dir / "dyld-cache",
            image=image,
            engine=engine,
            force=rebuild_dyld_cache,
            min_free_gib=min_free_gib,
        )

    manifest = {
        "schema": "xsim-prepared-runtime-v1",
        "engine": engine,
        "image": image,
        "image_id": toolchain["image_id"],
        "runtime_root": str(resolved_rr),
        "runtime_version": str(sys_ver.get("ProductVersion", "")),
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

    bridges = build_per_runtime_bridges(
        runtime_root=resolved_rr,
        sysroot_dir=sysroot_dir,
        sim_system_dir=sim_system_dir,
        bridges_dir=out_dir / "bridges",
    )
    bridges["iokit_power_bridge"] = compile_iokit_power_bridge(out_dir / "bridges" / "iokit-power-bridge")
    bridges["spawn_stdio_sim"] = compile_spawn_stdio_bridge(
        out_dir / "bridges" / "XsimSpawnStdioSim.dylib",
        runtime_version=runtime_version,
    )
    bridges["audio_host_sim"] = compile_audio_host_bridge(
        out_dir / "bridges" / "XsimAudioHostSim.dylib",
        runtime_version=runtime_version,
    )
    bridges["a11y_host_sim"] = compile_a11y_host_bridge(
        out_dir / "bridges" / "XsimA11yHostSim.dylib",
        runtime_version=runtime_version,
    )
    bridges["webinspector_sim"] = compile_webinspector_bridge(
        out_dir / "bridges" / "XsimWebInspectorSim.dylib",
        runtime_version=runtime_version,
    )
    bridges["xcuitest_bridge"] = compile_xcuitest_bridge(
        None,
        out_dir / "bridges" / "XsimXCUITestBridge.dylib",
        runtime_version=runtime_version,
    )
    bridges["net_proxy_sim"] = compile_net_proxy_bridge(
        out_dir / "bridges" / "XsimNetProxySim.dylib",
        runtime_version=runtime_version,
    )
    bridges["indigo_input_bridge"] = compile_indigo_input_bridge(
        out_dir / "bridges" / "indigo-input-bridge",
        sysroot_dir,
    )
    appctl_info = compile_appctl_bridge(
        out_dir / "bridges" / "xsim-appctl",
        runtime_version=runtime_version,
    )
    if appctl_info is not None:
        bridges["appctl"] = appctl_info
    overlay_info = build_overlay(
        runtime_root=resolved_rr,
        sim_system_dir=sim_system_dir,
        bridges_dir=out_dir / "bridges",
        overlay_dir=out_dir / "overlay",
    )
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
    parser.add_argument("--coresim-root", type=Path, help="CoreSimulator framework + profiles tree")
    parser.add_argument("--device-profile", type=Path, help="Explicit device profile.plist under --coresim-root")
    parser.add_argument("--catalog-dir", type=Path, help="Verified XSIM_CATALOG_V2 directory")
    parser.add_argument("--dyld-cache-dir", type=Path, help="Optional uncompressed dyld_sim_shared_cache_x86_64 dir")
    parser.add_argument(
        "--build-dyld-cache",
        action="store_true",
        help="Build matching uncompressed dyld_sim_shared_cache_x86_64 in <out-dir>/dyld-cache",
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
        if args.coresim_root is None:
            parser.error("--coresim-root is required unless --rebuild-bridges-only is passed")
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
