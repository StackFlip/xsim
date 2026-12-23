#!/usr/bin/env python3
"""Pure-Python ad-hoc Mach-O (x86_64, arm64) LC_CODE_SIGNATURE generator for xsim."""

from __future__ import annotations

import hashlib
import plistlib
import struct
from pathlib import Path
from typing import Any

MH_MAGIC_64 = 0xFEEDFACF
LC_SEGMENT_64 = 0x19
LC_CODE_SIGNATURE = 0x1D

CSMAGIC_EMBEDDED_SIGNATURE = 0xFADE0CC0
CSMAGIC_CODEDIRECTORY = 0xFADE0C02
CSMAGIC_EMBEDDED_ENTITLEMENTS = 0xFADE7171
CSMAGIC_EMBEDDED_DER_ENTITLEMENTS = 0xFADE7172

CSSLOT_CODEDIRECTORY = 0
CSSLOT_ENTITLEMENTS = 5
CSSLOT_DER_ENTITLEMENTS = 7

CS_VALID = 0x00000001
CS_ADHOC = 0x00000002
CS_HASHTYPE_SHA256 = 2
CS_SHA256_LEN = 32
CS_PAGE_SHIFT = 12
CS_PAGE_SIZE = 1 << CS_PAGE_SHIFT
CS_CD_VERSION = 0x20400
CS_EXECSEG_MAIN_BINARY = 0x1
MH_EXECUTE = 2
# Virtual memory page size of each supported CPU type; code hashes always cover CS_PAGE_SIZE.
VM_PAGE_SIZES = {0x01000007: 0x1000, 0x0100000C: 0x4000}

_HEADER_FMT = "<IIIIIIII"
_HEADER_SIZE = struct.calcsize(_HEADER_FMT)
_SEG64_FMT = "<II16sQQQQiiii"
_SEG64_SIZE = struct.calcsize(_SEG64_FMT)
_SECT64_FMT = "<16s16sQQIIIIIIII"
_SECT64_SIZE = struct.calcsize(_SECT64_FMT)
_LINKEDIT_DATA_FMT = "<IIII"
_LINKEDIT_DATA_SIZE = struct.calcsize(_LINKEDIT_DATA_FMT)


def _align_up(value: int, align: int) -> int:
    return (value + align - 1) & ~(align - 1)


def _build_codedirectory(
    image_bytes: bytes,
    code_limit: int,
    identifier: str,
    exec_seg_base: int,
    exec_seg_limit: int,
    exec_seg_flags: int,
    entitlements_blob: bytes | None,
    der_entitlements_blob: bytes | None = None,
) -> bytes:
    ident_bytes = identifier.encode("utf-8") + b"\x00"
    n_special = (
        CSSLOT_DER_ENTITLEMENTS
        if der_entitlements_blob is not None
        else (CSSLOT_ENTITLEMENTS if entitlements_blob is not None else 0)
    )
    n_code_slots = (code_limit + CS_PAGE_SIZE - 1) // CS_PAGE_SIZE

    # Pad CodeDirectory fixed header area to 112 bytes before strings so both XNU and codesign.c accept it.
    cd_fixed_size = 112
    ident_offset = cd_fixed_size
    hash_offset = ident_offset + len(ident_bytes) + n_special * CS_SHA256_LEN
    cd_len = hash_offset + n_code_slots * CS_SHA256_LEN

    cd = bytearray(cd_len)
    struct.pack_into(
        ">IIIIIIIII4B",
        cd,
        0,
        CSMAGIC_CODEDIRECTORY,
        cd_len,
        CS_CD_VERSION,
        CS_ADHOC,
        hash_offset,
        ident_offset,
        n_special,
        n_code_slots,
        code_limit if code_limit <= 0xFFFFFFFF else 0,
        CS_SHA256_LEN,
        CS_HASHTYPE_SHA256,
        0,  # platform = 0 (never platform binary)
        CS_PAGE_SHIFT,
    )
    # version >= 0x20300 / 0x20400 fields at exact offsets matching XNU cs_blobs.h
    struct.pack_into(">QQQQ", cd, 56, code_limit, exec_seg_base, exec_seg_limit, exec_seg_flags)
    cd[ident_offset : ident_offset + len(ident_bytes)] = ident_bytes

    if entitlements_blob is not None:
        ent_hash = hashlib.sha256(entitlements_blob).digest()
        slot5_off = hash_offset - CSSLOT_ENTITLEMENTS * CS_SHA256_LEN
        cd[slot5_off : slot5_off + CS_SHA256_LEN] = ent_hash
    if der_entitlements_blob is not None:
        der_hash = hashlib.sha256(der_entitlements_blob).digest()
        slot7_off = hash_offset - CSSLOT_DER_ENTITLEMENTS * CS_SHA256_LEN
        cd[slot7_off : slot7_off + CS_SHA256_LEN] = der_hash

    for slot in range(n_code_slots):
        start = slot * CS_PAGE_SIZE
        end = min(code_limit, start + CS_PAGE_SIZE)
        digest = hashlib.sha256(image_bytes[start:end]).digest()
        pos = hash_offset + slot * CS_SHA256_LEN
        cd[pos : pos + CS_SHA256_LEN] = digest

    return bytes(cd)


def _assemble_superblob(
    codedirectory: bytes,
    entitlements_blob: bytes | None,
    der_entitlements_blob: bytes | None = None,
) -> bytes:
    blobs: list[tuple[int, bytes]] = [(CSSLOT_CODEDIRECTORY, codedirectory)]
    if entitlements_blob is not None:
        blobs.append((CSSLOT_ENTITLEMENTS, entitlements_blob))
    if der_entitlements_blob is not None:
        blobs.append((CSSLOT_DER_ENTITLEMENTS, der_entitlements_blob))
    header_size = 12 + len(blobs) * 8
    total_len = header_size + sum(len(b) for _, b in blobs)
    out = bytearray(total_len)
    struct.pack_into(">III", out, 0, CSMAGIC_EMBEDDED_SIGNATURE, total_len, len(blobs))
    cursor = header_size
    for idx, (slot_type, payload) in enumerate(blobs):
        struct.pack_into(">II", out, 12 + idx * 8, slot_type, cursor)
        out[cursor : cursor + len(payload)] = payload
        cursor += len(payload)
    return bytes(out)


def _der_len(n: int) -> bytes:
    if n < 0x80:
        return bytes((n,))
    encoded = n.to_bytes((n.bit_length() + 7) // 8, "big")
    return bytes((0x80 | len(encoded),)) + encoded


def _der_tlv(tag: int, body: bytes) -> bytes:
    return bytes((tag,)) + _der_len(len(body)) + body


def _der_encode_int(value: int) -> bytes:
    if value == 0:
        return _der_tlv(0x02, b"\x00")
    if value > 0:
        raw = value.to_bytes((value.bit_length() + 7) // 8, "big")
        if raw[0] & 0x80:
            raw = b"\x00" + raw
        return _der_tlv(0x02, raw)
    nbytes = max(1, ((-value - 1).bit_length() + 8) // 8)
    raw = value.to_bytes(nbytes, "big", signed=True)
    return _der_tlv(0x02, raw)


def _der_encode_value(value: Any) -> bytes:
    if isinstance(value, bool):
        return b"\x01\x01\xff" if value else b"\x01\x01\x00"
    if isinstance(value, int):
        return _der_encode_int(value)
    if isinstance(value, str):
        return _der_tlv(0x0C, value.encode("utf-8"))
    if isinstance(value, (list, tuple)):
        return _der_tlv(0x30, b"".join(_der_encode_value(item) for item in value))
    if isinstance(value, dict):
        pairs = []
        for k, v in sorted(value.items(), key=lambda kv: str(kv[0]).encode("utf-8")):
            pairs.append(_der_tlv(0x30, _der_tlv(0x0C, str(k).encode("utf-8")) + _der_encode_value(v)))
        return _der_tlv(0x30, b"".join(pairs))
    raise TypeError(f"unsupported entitlement value type for DER encoding: {type(value).__name__}")


def _make_der_entitlements_blob(entitlements: dict[str, Any] | None) -> bytes | None:
    if not entitlements:
        return None
    entries = b"".join(
        _der_tlv(0x30, _der_tlv(0x0C, str(k).encode("utf-8")) + _der_encode_value(v))
        for k, v in sorted(entitlements.items(), key=lambda kv: str(kv[0]).encode("utf-8"))
    )
    payload = _der_tlv(0x70, _der_encode_int(1) + _der_tlv(0xB0, entries))
    total_len = 8 + len(payload)
    return struct.pack(">II", CSMAGIC_EMBEDDED_DER_ENTITLEMENTS, total_len) + payload


def _make_entitlements_blob(entitlements: dict[str, Any] | None) -> bytes | None:
    if not entitlements:
        return None
    xml_bytes = plistlib.dumps(entitlements, fmt=plistlib.FMT_XML, sort_keys=True)
    total_len = 8 + len(xml_bytes)
    return struct.pack(">II", CSMAGIC_EMBEDDED_ENTITLEMENTS, total_len) + xml_bytes


def sign_macho_adhoc_bytes(
    raw_bytes: bytes,
    identifier: str,
    entitlements: dict[str, Any] | None = None,
) -> bytes:
    """Ad-hoc sign a thin x86_64 or arm64 Mach-O image with optional XML entitlements."""
    if not identifier or "\x00" in identifier:
        raise ValueError(f"invalid signing identifier: {identifier!r}")
    if len(raw_bytes) < _HEADER_SIZE:
        raise ValueError("Mach-O input truncated")
    magic, cputype, _cpusubtype, filetype, ncmds, sizeofcmds, _flags, _reserved = struct.unpack_from(
        _HEADER_FMT, raw_bytes, 0
    )
    if magic != MH_MAGIC_64:
        raise ValueError(f"expected 64-bit Mach-O MH_MAGIC_64, got 0x{magic:08x}")
    if cputype not in VM_PAGE_SIZES:
        raise ValueError(f"expected x86_64 or arm64 Mach-O slice, got cputype=0x{cputype:08x}")

    buf = bytearray(raw_bytes)
    linkedit_cmd_off: int | None = None
    existing_sig_off: int | None = None
    existing_sig_dataoff: int | None = None
    min_section_off = len(buf)
    exec_seg_base = 0
    exec_seg_limit = 0

    cursor = _HEADER_SIZE
    cmds_end = _HEADER_SIZE + sizeofcmds
    if cmds_end > len(buf):
        raise ValueError("Mach-O load commands exceed file size")

    for _ in range(ncmds):
        if cursor + 8 > cmds_end:
            raise ValueError("truncated Mach-O load command")
        cmd, cmdsize = struct.unpack_from("<II", buf, cursor)
        if cmdsize < 8 or cursor + cmdsize > cmds_end:
            raise ValueError(f"invalid Mach-O load command size={cmdsize}")
        if cmd == LC_SEGMENT_64 and cmdsize >= _SEG64_SIZE:
            _, _, segname_raw, _vmaddr, _vmsize, fileoff, filesize, _maxp, _initp, nsects, _sf = struct.unpack_from(
                _SEG64_FMT, buf, cursor
            )
            segname = segname_raw.split(b"\x00", 1)[0].decode("ascii", "replace")
            if segname == "__LINKEDIT":
                linkedit_cmd_off = cursor
            elif segname == "__TEXT":
                exec_seg_base = fileoff
                exec_seg_limit = filesize
            for s in range(nsects):
                sec_pos = cursor + _SEG64_SIZE + s * _SECT64_SIZE
                if sec_pos + _SECT64_SIZE <= cursor + cmdsize:
                    _, _, _saddr, ssize, soff = struct.unpack_from("<16s16sQQI", buf, sec_pos)
                    if ssize > 0 and soff > 0:
                        min_section_off = min(min_section_off, soff)
        elif cmd == LC_CODE_SIGNATURE and cmdsize >= _LINKEDIT_DATA_SIZE:
            _, _, sig_dataoff, _sig_datasize = struct.unpack_from(_LINKEDIT_DATA_FMT, buf, cursor)
            existing_sig_off = cursor
            existing_sig_dataoff = sig_dataoff
        cursor += cmdsize

    if linkedit_cmd_off is None:
        raise ValueError("Mach-O image missing __LINKEDIT segment")

    if existing_sig_off is not None:
        if existing_sig_off + _LINKEDIT_DATA_SIZE != cmds_end:
            raise ValueError("existing LC_CODE_SIGNATURE is not the final load command")
        if existing_sig_dataoff is not None and existing_sig_dataoff <= len(buf):
            del buf[existing_sig_dataoff:]
        sig_cmd_off = existing_sig_off
        new_ncmds = ncmds
        new_sizeofcmds = sizeofcmds
    else:
        if min_section_off - cmds_end < _LINKEDIT_DATA_SIZE:
            raise ValueError(
                f"insufficient Mach-O header padding ({min_section_off - cmds_end} < {_LINKEDIT_DATA_SIZE})"
            )
        sig_cmd_off = cmds_end
        new_ncmds = ncmds + 1
        new_sizeofcmds = sizeofcmds + _LINKEDIT_DATA_SIZE

    code_limit = _align_up(len(buf), 16)
    if code_limit > len(buf):
        buf.extend(b"\x00" * (code_limit - len(buf)))

    ent_blob = _make_entitlements_blob(entitlements)
    der_ent_blob = _make_der_entitlements_blob(entitlements)
    exec_flags = CS_EXECSEG_MAIN_BINARY if filetype == MH_EXECUTE else 0

    # Reserve exact signature size first with dummy hashes so __LINKEDIT & header updates stabilize before hashing.
    dummy_cd = _build_codedirectory(
        bytes(buf),
        code_limit,
        identifier,
        exec_seg_base,
        exec_seg_limit,
        exec_flags,
        ent_blob,
        der_entitlements_blob=der_ent_blob,
    )
    dummy_sig = _assemble_superblob(dummy_cd, ent_blob, der_entitlements_blob=der_ent_blob)
    sig_size = _align_up(len(dummy_sig), 16)

    struct.pack_into(
        _HEADER_FMT,
        buf,
        0,
        magic,
        cputype,
        _cpusubtype,
        filetype,
        new_ncmds,
        new_sizeofcmds,
        _flags,
        _reserved,
    )
    struct.pack_into(
        _LINKEDIT_DATA_FMT,
        buf,
        sig_cmd_off,
        LC_CODE_SIGNATURE,
        _LINKEDIT_DATA_SIZE,
        code_limit,
        sig_size,
    )

    _, lcmdsize, lsegname, lvmaddr, lvmsize, lfileoff, _lfilesize, lmaxp, linitp, lnsects, lflags = struct.unpack_from(
        _SEG64_FMT, buf, linkedit_cmd_off
    )
    new_linkedit_filesize = (code_limit + sig_size) - lfileoff
    new_linkedit_vmsize = max(lvmsize, _align_up(new_linkedit_filesize, VM_PAGE_SIZES[cputype]))
    struct.pack_into(
        _SEG64_FMT,
        buf,
        linkedit_cmd_off,
        LC_SEGMENT_64,
        lcmdsize,
        lsegname,
        lvmaddr,
        new_linkedit_vmsize,
        lfileoff,
        new_linkedit_filesize,
        lmaxp,
        linitp,
        lnsects,
        lflags,
    )

    final_cd = _build_codedirectory(
        bytes(buf[:code_limit]),
        code_limit,
        identifier,
        exec_seg_base,
        exec_seg_limit,
        exec_flags,
        ent_blob,
        der_entitlements_blob=der_ent_blob,
    )
    final_sig = _assemble_superblob(final_cd, ent_blob, der_entitlements_blob=der_ent_blob)
    if len(final_sig) > sig_size:
        raise RuntimeError("internal adhoc signature size mismatch")
    padded_sig = final_sig + b"\x00" * (sig_size - len(final_sig))
    buf.extend(padded_sig)
    return bytes(buf)


def sign_macho_adhoc(
    macho_path: Path,
    identifier: str,
    entitlements: dict[str, Any] | None = None,
) -> Path:
    """Sign a Mach-O executable or bundle binary in place using ad-hoc LC_CODE_SIGNATURE."""
    signed = sign_macho_adhoc_bytes(macho_path.read_bytes(), identifier=identifier, entitlements=entitlements)
    macho_path.write_bytes(signed)
    return macho_path
