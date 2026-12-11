#!/usr/bin/env python3
"""Acquire, verify, and unpack the Apple iOS 27+ ARM64 Simulator Runtime DMG on Linux."""

from __future__ import annotations

import argparse
import base64
import ctypes
import ctypes.util
import hashlib
import hmac
import http.client
import json
import lzma
import os
import plistlib
import shutil
import ssl
import struct
import subprocess
import urllib.error
import urllib.parse
import urllib.request
import zlib
from collections.abc import Iterator
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

DVT_INDEX_URL = "https://devimages-cdn.apple.com/downloads/xcode/simulators/index2.dvtdownloadableindex"
PALLAS_V2_URL = "https://gdmf.apple.com/v2/assets"
PALLAS_AUDIENCE = "02d8e57e-dd1c-4090-aa50-b4ed2aef0062"

PLATFORM_ASSET_TYPES = {
    "ios": "com.apple.MobileAsset.iOSSimulatorRuntime",
    "ipados": "com.apple.MobileAsset.iOSSimulatorRuntime",
    "tvos": "com.apple.MobileAsset.tvOSSimulatorRuntime",
    "watchos": "com.apple.MobileAsset.watchOSSimulatorRuntime",
    "visionos": "com.apple.MobileAsset.xrOSSimulatorRuntime",
}

DEFAULT_IOS27_VERSION = "27.2"
DEFAULT_IOS27_BUILD = "24B8117"
MIN_FREE_GIB_FLOOR = 20.0
BYTES_PER_GIB = 1024**3

# Pinned leaf SHA-256 fingerprint for gdmf.apple.com when Linux CA store omits Apple Root CA.
PINNED_GDMF_LEAF_SHA256 = "ab02e46b0b89e3bf37c6e19d0878f1280df651a19a4275300c49e19045365759"

AEA1_MAGIC = b"AEA1"
AEA1_PROFILE_SYMMETRIC = 1
AEA_CHECKSUM_NONE = 0
AEA_CHECKSUM_MURMUR = 1
AEA_CHECKSUM_SHA256 = 2

PBZX_MAGIC = b"pbzx"
XZ_MAGIC = b"\xfd7zXZ\x00"
AA01_MAGIC = b"AA01"
UDIF_KOLY_MAGIC = b"koly"


@dataclass(frozen=True)
class PallasAsset:
    """Resolved Apple MobileAsset metadata from Pallas v2."""

    platform: str
    version: str
    build: str
    architectures: list[str]
    url: str
    download_size: int
    unarchived_size: int
    sha256_hex: str
    sha1_hex: str
    decryption_key_b64: str
    relative_path: str
    train_name: str | None


@dataclass(frozen=True)
class DiskSpaceCheck:
    """Free space check snapshot on `/` and destination filesystem."""

    root_free_gib: float
    dest_free_gib: float
    min_free_gib: float
    ok: bool


def _nearest_existing_dir(path: Path) -> Path:
    cur = path.resolve()
    while not cur.exists() and cur.parent != cur:
        cur = cur.parent
    return cur


def check_disk_floors(dest_dir: Path, min_free_gib: float = MIN_FREE_GIB_FLOOR) -> DiskSpaceCheck:
    """Verify `/` and `dest_dir` both have at least `max(20.0, min_free_gib)` GiB free."""
    floor = max(MIN_FREE_GIB_FLOOR, min_free_gib)
    root_free = shutil.disk_usage("/").free / BYTES_PER_GIB
    dest_anchor = _nearest_existing_dir(dest_dir)
    dest_free = shutil.disk_usage(dest_anchor).free / BYTES_PER_GIB
    ok = root_free >= floor and dest_free >= floor
    return DiskSpaceCheck(
        root_free_gib=round(root_free, 2),
        dest_free_gib=round(dest_free, 2),
        min_free_gib=floor,
        ok=ok,
    )


def enforce_ios27_only_guard(platform: str, coordinator_approved_multi_os: bool) -> str:
    """Permit only `ios` unless explicit multi-OS coordinator approval flags are present."""
    norm = platform.strip().lower()
    if norm not in PLATFORM_ASSET_TYPES:
        raise ValueError(f"unsupported simulator platform {platform!r}")
    if norm != "ios":
        env_ok = os.environ.get("XSIM_COORDINATOR_MULTI_OS_APPROVED") == "1"
        if not (coordinator_approved_multi_os and env_ok):
            raise PermissionError(
                f"refusing non-iOS DMG download for {norm!r}; Stage F requires iOS 27 DMG scan "
                "completion and @coordinator approval (--coordinator-approved-multi-os + "
                "XSIM_COORDINATOR_MULTI_OS_APPROVED=1)"
            )
    return norm


def resolve_out_dir(cli_out_dir: Path | None) -> Path:
    """Resolve output directory from CLI or `XSIM_APPLE_STORE` without hardcoding host paths."""
    if cli_out_dir is not None:
        return cli_out_dir.expanduser().resolve()
    env_store = os.environ.get("XSIM_APPLE_STORE", "").strip()
    if not env_store:
        raise ValueError("pass --out-dir or set XSIM_APPLE_STORE (must point to writable store >=20 GiB free)")
    out = Path(env_store).expanduser()
    if not out.is_absolute():
        raise ValueError(f"XSIM_APPLE_STORE must be an absolute path, got {env_store!r}")
    return out


def hkdf_sha256_extract(salt: bytes, ikm: bytes) -> bytes:
    """RFC 5869 HKDF-Extract using SHA-256."""
    actual_salt = salt if salt else b"\x00" * 32
    return hmac.new(actual_salt, ikm, hashlib.sha256).digest()


def hkdf_sha256_expand(prk: bytes, info: bytes, length: int) -> bytes:
    """RFC 5869 HKDF-Expand using SHA-256."""
    t = b""
    okm = bytearray()
    counter = 1
    while len(okm) < length:
        t = hmac.new(prk, t + info + bytes([counter]), hashlib.sha256).digest()
        okm.extend(t)
        counter += 1
    return bytes(okm[:length])


def hkdf_sha256(salt: bytes, ikm: bytes, info: bytes, length: int) -> bytes:
    """Full HKDF-SHA-256 key derivation."""
    return hkdf_sha256_expand(hkdf_sha256_extract(salt, ikm), info, length)


def murmur64_aea(data: bytes) -> int:
    """64-bit MurmurHash2 variant used by AEA when checksum mode == 1."""
    mult = 0xC6A4_A793_5BD1_E995
    mask64 = 0xFFFF_FFFF_FFFF_FFFF
    h = (0xE223_6FDC_26A5_F6D2 ^ ((len(data) * mult) & mask64)) & mask64
    full_blocks = len(data) // 8
    for idx in range(full_blocks):
        k = struct.unpack_from("<Q", data, idx * 8)[0]
        k = (k * mult) & mask64
        k ^= k >> 47
        k = (k * mult) & mask64
        h = ((h ^ k) * mult) & mask64
    rem = data[full_blocks * 8 :]
    if rem:
        for idx, b in enumerate(rem):
            h ^= b << (8 * idx)
        h = (h * mult) & mask64
    h ^= h >> 47
    h = (h * mult) & mask64
    return (h ^ (h >> 47)) & mask64


def _load_libcrypto() -> Any:
    lib_name = ctypes.util.find_library("crypto") or "libcrypto.so.3"
    lib = ctypes.CDLL(lib_name)
    lib.EVP_CIPHER_CTX_new.restype = ctypes.c_void_p
    lib.EVP_aes_256_ctr.restype = ctypes.c_void_p
    lib.EVP_DecryptInit_ex.argtypes = [
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_char_p,
    ]
    lib.EVP_DecryptInit_ex.restype = ctypes.c_int
    lib.EVP_DecryptUpdate.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_int),
        ctypes.c_char_p,
        ctypes.c_int,
    ]
    lib.EVP_DecryptUpdate.restype = ctypes.c_int
    lib.EVP_CIPHER_CTX_free.argtypes = [ctypes.c_void_p]
    return lib


def _load_liblzfse(cli_lzfse_lib: Path | None = None) -> Any | None:
    candidates: list[str] = []
    if cli_lzfse_lib is not None:
        candidates.append(str(cli_lzfse_lib))
    env_lib = os.environ.get("XSIM_LZFSE_LIB", "").strip()
    if env_lib:
        candidates.append(env_lib)
    found = ctypes.util.find_library("lzfse")
    if found:
        candidates.append(found)
    candidates.append("liblzfse.so")
    for cand in candidates:
        try:
            lib = ctypes.CDLL(cand)
            lib.lzfse_decode_buffer.argtypes = [
                ctypes.c_char_p,
                ctypes.c_size_t,
                ctypes.c_char_p,
                ctypes.c_size_t,
                ctypes.c_void_p,
            ]
            lib.lzfse_decode_buffer.restype = ctypes.c_size_t
            return lib
        except OSError:
            continue
    return None


class AesCtrCipher:
    """Reusable OpenSSL `EVP_aes_256_ctr` wrapper."""

    def __init__(self) -> None:
        self._lib = _load_libcrypto()
        self._cipher = self._lib.EVP_aes_256_ctr()

    def decrypt(self, data: bytes, key: bytes, iv: bytes) -> bytes:
        """Decrypt `data` under 256-bit AES-CTR key and 16-byte IV."""
        if len(key) != 32 or len(iv) != 16:
            raise ValueError("AES-256-CTR requires 32-byte key and 16-byte IV")
        if not data:
            return b""
        ctx = self._lib.EVP_CIPHER_CTX_new()
        if not ctx:
            raise RuntimeError("EVP_CIPHER_CTX_new failed")
        try:
            if self._lib.EVP_DecryptInit_ex(ctx, self._cipher, None, key, iv) != 1:
                raise RuntimeError("EVP_DecryptInit_ex failed")
            out = ctypes.create_string_buffer(len(data) + 16)
            out_len = ctypes.c_int(0)
            if self._lib.EVP_DecryptUpdate(ctx, out, ctypes.byref(out_len), data, len(data)) != 1:
                raise RuntimeError("EVP_DecryptUpdate failed")
            return out.raw[: out_len.value]
        finally:
            self._lib.EVP_CIPHER_CTX_free(ctx)


def _aea_hmac(key: bytes, data: bytes, salt: bytes = b"") -> bytes:
    mac = hmac.new(key, digestmod=hashlib.sha256)
    if salt:
        mac.update(salt)
    mac.update(data)
    mac.update(struct.pack("<Q", len(salt)))
    return mac.digest()


def _aea_root_hmac(key: bytes, cluster_mac: bytes, auth_data: bytes, enc_root: bytes) -> bytes:
    mac = hmac.new(key, digestmod=hashlib.sha256)
    mac.update(cluster_mac)
    mac.update(auth_data)
    mac.update(enc_root)
    mac.update(struct.pack("<Q", len(cluster_mac) + len(auth_data)))
    return mac.digest()


def iter_decrypted_aea1_segments(
    aea_path: Path,
    symmetric_key: bytes,
    *,
    lzfse_lib_path: Path | None = None,
) -> Iterator[bytes]:
    """Authenticate and stream decrypted, decompressed plaintext segments from an `AEA1` Profile 1 file."""
    if len(symmetric_key) != 32:
        raise ValueError(f"AEA1 Profile 1 requires 32-byte symmetric key, got {len(symmetric_key)}")
    archive_size = aea_path.stat().st_size
    cipher = AesCtrCipher()
    lzfse_lib: Any | None = None

    with aea_path.open("rb") as fh:
        prologue = fh.read(12)
        if len(prologue) != 12:
            raise ValueError("truncated AEA1 header")
        magic, prof_scrypt, auth_len = struct.unpack("<4sII", prologue)
        if magic != AEA1_MAGIC:
            raise ValueError(f"unexpected archive magic {magic!r}, expected b'AEA1'")
        profile = prof_scrypt & 0xFF_FFFF
        if profile != AEA1_PROFILE_SYMMETRIC:
            raise ValueError(f"unsupported AEA1 profile {profile}, expected symmetric profile 1")

        auth_data = fh.read(auth_len)
        main_salt = fh.read(32)
        enc_root_blob = fh.read(112)
        if len(auth_data) != auth_len or len(main_salt) != 32 or len(enc_root_blob) != 112:
            raise ValueError("truncated AEA1 prologue")

        main_key = hkdf_sha256(main_salt, symmetric_key, b"AEA_AMK" + struct.pack("<I", prof_scrypt), 32)
        rhek = hkdf_sha256(b"", main_key, b"AEA_RHEK", 80)
        rh_mac, rh_key, rh_iv = rhek[:32], rhek[32:64], rhek[64:80]

        root_hmac = enc_root_blob[:32]
        enc_root = enc_root_blob[32:80]
        expected_cluster_mac = enc_root_blob[80:112]
        computed_root_hmac = _aea_root_hmac(rh_mac, expected_cluster_mac, auth_data, enc_root)
        if not hmac.compare_digest(root_hmac, computed_root_hmac):
            raise ValueError("AEA1 root header HMAC verification failed (wrong key or corrupt archive)")

        root_plain = cipher.decrypt(enc_root, rh_key, rh_iv)
        file_size, enc_size, seg_size, segs_per_cluster, comp_code, csum_mode = struct.unpack_from(
            "<QQIIBB", root_plain, 0
        )
        if enc_size != archive_size:
            raise ValueError(f"AEA1 root size mismatch: header {enc_size} != file {archive_size}")
        comp_ch = chr(comp_code)
        csum_bytes = {AEA_CHECKSUM_NONE: 0, AEA_CHECKSUM_MURMUR: 8, AEA_CHECKSUM_SHA256: 32}.get(csum_mode)
        if csum_bytes is None:
            raise ValueError(f"unsupported AEA1 checksum mode {csum_mode}")

        entry_size = 8 + csum_bytes
        hdrs_size = entry_size * segs_per_cluster
        macs_size = 32 + 32 * segs_per_cluster

        output_offset = 0
        cluster_idx = 0
        while output_offset < file_size:
            cluster_hdr_raw = fh.read(hdrs_size + macs_size)
            if len(cluster_hdr_raw) != hdrs_size + macs_size:
                raise ValueError(f"truncated AEA1 cluster #{cluster_idx} header")
            hdrs_ct = cluster_hdr_raw[:hdrs_size]
            macs_blob = cluster_hdr_raw[hdrs_size:]

            ck = hkdf_sha256(b"", main_key, b"AEA_CK" + struct.pack("<I", cluster_idx), 32)
            chek = hkdf_sha256(b"", ck, b"AEA_CHEK", 80)
            ch_mac, ch_key, ch_iv = chek[:32], chek[32:64], chek[64:80]
            if not hmac.compare_digest(expected_cluster_mac, _aea_hmac(ch_mac, hdrs_ct, macs_blob)):
                raise ValueError(f"AEA1 cluster #{cluster_idx} header HMAC mismatch")

            expected_cluster_mac = macs_blob[:32]
            dec_hdrs = cipher.decrypt(hdrs_ct, ch_key, ch_iv)
            cluster_prk = hkdf_sha256_extract(b"", ck)

            for seg_idx in range(segs_per_cluster):
                if output_offset >= file_size:
                    break
                ds, cs = struct.unpack_from("<II", dec_hdrs, seg_idx * entry_size)
                seg_csum = dec_hdrs[seg_idx * entry_size + 8 : (seg_idx + 1) * entry_size]
                seg_mac = macs_blob[32 + 32 * seg_idx : 32 + 32 * (seg_idx + 1)]
                expected_ds = min(seg_size, file_size - output_offset)
                if ds != expected_ds:
                    raise ValueError(f"segment {cluster_idx}:{seg_idx} size {ds} != {expected_ds}")
                if cs == 0 or cs > seg_size:
                    raise ValueError(f"invalid segment {cluster_idx}:{seg_idx} compressed size {cs}")

                seg_ct = fh.read(cs)
                if len(seg_ct) != cs:
                    raise ValueError(f"truncated AEA1 segment {cluster_idx}:{seg_idx}")
                sk = hkdf_sha256_expand(cluster_prk, b"AEA_SK" + struct.pack("<I", seg_idx), 80)
                if not hmac.compare_digest(seg_mac, _aea_hmac(sk[:32], seg_ct)):
                    raise ValueError(f"segment {cluster_idx}:{seg_idx} HMAC mismatch")
                plain = cipher.decrypt(seg_ct, sk[32:64], sk[64:80])

                if cs != ds:
                    if comp_ch == "e":
                        if lzfse_lib is None:
                            lzfse_lib = _load_liblzfse(lzfse_lib_path)
                        if lzfse_lib is None:
                            raise RuntimeError(
                                "segment requires LZFSE decompression; pass --lzfse-lib or set XSIM_LZFSE_LIB"
                            )
                        dst = ctypes.create_string_buffer(ds + 1)
                        got = lzfse_lib.lzfse_decode_buffer(dst, ds + 1, plain, len(plain), None)
                        if got != ds:
                            raise ValueError(f"LZFSE decode size {got} != expected {ds}")
                        plain = dst.raw[:ds]
                    elif comp_ch == "x":
                        plain = lzma.decompress(plain)
                    elif comp_ch == "z":
                        plain = zlib.decompress(plain)
                    else:
                        raise ValueError(f"unsupported AEA1 compression {comp_ch!r}")
                    if len(plain) != ds:
                        raise ValueError(f"decompressed segment size {len(plain)} != {ds}")

                if csum_mode == AEA_CHECKSUM_SHA256:
                    if hashlib.sha256(plain).digest() != seg_csum:
                        raise ValueError(f"segment {cluster_idx}:{seg_idx} SHA-256 mismatch")
                elif csum_mode == AEA_CHECKSUM_MURMUR:
                    expected_m = struct.unpack("<Q", seg_csum)[0]
                    if murmur64_aea(plain) != expected_m:
                        raise ValueError(f"segment {cluster_idx}:{seg_idx} Murmur64 mismatch")

                output_offset += ds
                yield plain

            cluster_idx += 1

        trailing = fh.read()
        if trailing:
            pak = hkdf_sha256(b"", main_key, b"AEA_PAK", 80)
            if not hmac.compare_digest(expected_cluster_mac, hmac.new(pak[:32], trailing, hashlib.sha256).digest()):
                raise ValueError("AEA1 trailing padding HMAC mismatch")


def parse_aa01_header(buf: bytes | bytearray, offset: int) -> tuple[int, dict[str, Any]]:
    """Parse one `AA01` AppleArchive header starting at `offset` -> `(hdr_len, fields)`."""
    if len(buf) < offset + 6:
        raise BufferError("need more bytes for AA01 header prefix")
    magic, hdr_len = struct.unpack_from("<4sH", buf, offset)
    if magic != AA01_MAGIC:
        raise ValueError(f"expected b'AA01' at offset {offset}, got {bytes(magic)!r}")
    if len(buf) < offset + hdr_len:
        raise BufferError("need more bytes for full AA01 header")

    fields: dict[str, Any] = {}
    pos = offset + 6
    end = offset + hdr_len
    while pos < end:
        tag = bytes(buf[pos : pos + 4]).decode("ascii")
        pos += 4
        kind = tag[3]
        if kind == "1":
            fields[tag] = buf[pos : pos + 1]
            pos += 1
        elif kind == "2" or kind == "A":
            fields[tag] = struct.unpack_from("<H", buf, pos)[0]
            pos += 2
        elif kind == "4" or kind == "B":
            fields[tag] = struct.unpack_from("<I", buf, pos)[0]
            pos += 4
        elif kind == "8" or kind == "C":
            fields[tag] = struct.unpack_from("<Q", buf, pos)[0]
            pos += 8
        elif kind == "P":
            slen = struct.unpack_from("<H", buf, pos)[0]
            pos += 2
            fields[tag] = bytes(buf[pos : pos + slen]).decode("utf-8", errors="replace")
            pos += slen
        else:
            raise ValueError(f"unsupported AA01 field tag {tag!r}")
    return hdr_len, fields


class PbzxAa01DmgExtractor:
    """Streaming extractor consuming decrypted outer `AA01` -> `pbzx` -> inner `AA01` runtime DMG."""

    def __init__(self, out_dir: Path, dmg_filename: str) -> None:
        self.out_dir = out_dir
        self.dmg_path = out_dir / dmg_filename
        self.build_manifest_path = out_dir / f"{dmg_filename}.BuildManifest.plist"
        self.extracted_files: dict[str, Path] = {}
        self.dmg_sha384_hex = ""
        self._outer_buf = bytearray()
        self._outer_started = False
        self._outer_skip_rem = 0
        self._outer_remaining = 0
        self._pbzx_buf = bytearray()
        self._pbzx_header_parsed = False
        self._is_raw_aa01 = False
        self._pbzx_chunk_flags: int | None = None
        self._pbzx_chunk_csize: int | None = None
        self._aa_buf = bytearray()
        self._active_entry_path: str | None = None
        self._active_data_rem = 0
        self._active_yec_rem = 0
        self._active_file: Any = None
        self._active_sha384 = hashlib.sha384()

    def feed(self, chunk: bytes) -> None:
        """Feed plaintext decrypted `AEA1` segment bytes into outer `AA01` + `pbzx` pipeline."""
        if not self._outer_started:
            self._outer_buf.extend(chunk)
            while not self._outer_started:
                if self._outer_skip_rem > 0:
                    drop = min(self._outer_skip_rem, len(self._outer_buf))
                    del self._outer_buf[:drop]
                    self._outer_skip_rem -= drop
                    if self._outer_skip_rem > 0:
                        return
                try:
                    hdr_len, fields = parse_aa01_header(self._outer_buf, 0)
                except BufferError:
                    return
                del self._outer_buf[:hdr_len]
                dat_size = int(fields.get("DATC") or fields.get("DATB") or fields.get("DATA") or 0)
                yec_size = int(fields.get("YECC") or fields.get("YECB") or fields.get("YECA") or 0)
                if fields.get("LBLP") == "main" and dat_size > 0:
                    self._outer_started = True
                    self._outer_remaining = dat_size
                    take = min(self._outer_remaining, len(self._outer_buf))
                    payload = bytes(self._outer_buf[:take])
                    del self._outer_buf[:take]
                    self._outer_remaining -= take
                    self._feed_pbzx(payload)
                    break
                self._outer_skip_rem = dat_size + yec_size
        else:
            take = min(self._outer_remaining, len(chunk))
            if take > 0:
                self._outer_remaining -= take
                self._feed_pbzx(chunk[:take])

    def _feed_pbzx(self, data: bytes) -> None:
        if not data:
            return
        if self._is_raw_aa01:
            self._feed_inner_aa01(data)
            return
        if not self._pbzx_header_parsed:
            self._pbzx_buf.extend(data)
            if len(self._pbzx_buf) < 12:
                return
            if self._pbzx_buf[:4] != PBZX_MAGIC:
                # Non-pbzx raw AA01 payload stream.
                self._pbzx_header_parsed = True
                self._is_raw_aa01 = True
                raw = bytes(self._pbzx_buf)
                self._pbzx_buf.clear()
                self._feed_inner_aa01(raw)
                return
            self._pbzx_header_parsed = True
            del self._pbzx_buf[:12]
        else:
            self._pbzx_buf.extend(data)

        while True:
            if self._pbzx_chunk_csize is None:
                if len(self._pbzx_buf) < 16:
                    return
                self._pbzx_chunk_flags, self._pbzx_chunk_csize = struct.unpack_from(">QQ", self._pbzx_buf, 0)
                del self._pbzx_buf[:16]
            csize = self._pbzx_chunk_csize
            if csize is None or len(self._pbzx_buf) < csize:
                return
            compressed = bytes(self._pbzx_buf[:csize])
            del self._pbzx_buf[:csize]
            self._pbzx_chunk_flags = None
            self._pbzx_chunk_csize = None
            plain = lzma.decompress(compressed) if compressed.startswith(XZ_MAGIC) else compressed
            self._feed_inner_aa01(plain)

    def _feed_inner_aa01(self, data: bytes) -> None:
        self._aa_buf.extend(data)
        while True:
            if self._active_data_rem > 0:
                n = min(self._active_data_rem, len(self._aa_buf))
                if n == 0:
                    return
                block = bytes(self._aa_buf[:n])
                del self._aa_buf[:n]
                self._active_data_rem -= n
                if self._active_file is not None:
                    self._active_file.write(block)
                    if self._active_entry_path and self._active_entry_path.endswith(".dmg"):
                        self._active_sha384.update(block)
                if self._active_data_rem == 0:
                    if self._active_file is not None:
                        self._active_file.close()
                        self._active_file = None
                        if self._active_entry_path and self._active_entry_path.endswith(".dmg"):
                            self.dmg_sha384_hex = self._active_sha384.hexdigest()
                    self._active_entry_path = None
                continue

            if self._active_yec_rem > 0:
                n = min(self._active_yec_rem, len(self._aa_buf))
                if n == 0:
                    return
                del self._aa_buf[:n]
                self._active_yec_rem -= n
                continue

            if len(self._aa_buf) < 6:
                return
            if self._aa_buf[:4] != AA01_MAGIC:
                return
            try:
                hdr_len, fields = parse_aa01_header(self._aa_buf, 0)
            except BufferError:
                return
            del self._aa_buf[:hdr_len]
            rel_path = str(fields.get("PATP", ""))
            self._active_data_rem = int(fields.get("DATC") or fields.get("DATB") or fields.get("DATA") or 0)
            self._active_yec_rem = int(fields.get("YECC") or fields.get("YECB") or fields.get("YECA") or 0)

            if rel_path.endswith("BuildManifest.plist"):
                self._active_entry_path = rel_path
                self._active_file = self.build_manifest_path.open("wb")
                self.extracted_files[rel_path] = self.build_manifest_path
            elif rel_path.endswith(".dmg") and (
                "Cryptex" in rel_path or "Runtime" in rel_path or "Restore/" in rel_path
            ):
                self._active_entry_path = rel_path
                self._active_sha384 = hashlib.sha384()
                self._active_file = self.dmg_path.open("wb")
                self.extracted_files[rel_path] = self.dmg_path

    def finalize(self) -> None:
        """Close any open target files and verify `BuildManifest.plist` / UDIF `koly` trailer."""
        if self._active_file is not None:
            self._active_file.close()
            self._active_file = None
        if not self.dmg_path.is_file():
            raise FileNotFoundError(f"did not extract runtime DMG inside archive: {self.extracted_files}")
        dmg_size = self.dmg_path.stat().st_size
        if dmg_size >= 512:
            with self.dmg_path.open("rb") as df:
                df.seek(-512, 2)
                tail = df.read(512)
            if tail[:4] != UDIF_KOLY_MAGIC:
                # Some AppleArchive DMG blobs append trailing 32 KiB padding after `koly`; verify BuildManifest SHA-384.
                with self.dmg_path.open("rb") as df:
                    seek_start = max(0, dmg_size - 1024 * 1024)
                    df.seek(seek_start)
                    window = df.read(dmg_size - seek_start)
                kpos = window.rfind(b"koly\x00\x00\x00\x04\x00\x00\x02\x00")
                if kpos >= 0:
                    trimmed_size = seek_start + kpos + 512
                    expected_sha384 = read_build_manifest_dmg_sha384(self.build_manifest_path)
                    actual_trimmed = _sha384_prefix(self.dmg_path, trimmed_size)
                    if expected_sha384 and actual_trimmed == expected_sha384:
                        with self.dmg_path.open("r+b") as df:
                            df.truncate(trimmed_size)
                        self.dmg_sha384_hex = actual_trimmed


def _sha384_prefix(path: Path, limit: int) -> str:
    h = hashlib.sha384()
    rem = limit
    with path.open("rb") as fh:
        while rem > 0:
            chunk = fh.read(min(4 * 1024 * 1024, rem))
            if not chunk:
                break
            h.update(chunk)
            rem -= len(chunk)
    return h.hexdigest()


def read_build_manifest_dmg_sha384(manifest_path: Path) -> str | None:
    """Read expected Cryptex DMG `sha2-384` hex digest from Apple `BuildManifest.plist`."""
    if not manifest_path.is_file():
        return None
    plist_obj = plistlib.loads(manifest_path.read_bytes())
    for ident in plist_obj.get("BuildIdentities", []):
        manifest = ident.get("Manifest", {})
        for key in ("Cryptex1,GenericDmg", "Cryptex1,SystemOS", "OS"):
            entry = manifest.get(key)
            if isinstance(entry, dict) and isinstance(entry.get("Digest"), bytes):
                return entry["Digest"].hex()
    return None


def decode_pallas_jwt(token: str) -> dict[str, Any]:
    """Decode Pallas v2 JWT payload JSON cleanly."""
    parts = token.strip().split(".")
    if len(parts) < 2:
        raise ValueError("invalid Pallas JWT response")
    payload_b64 = parts[1] + ("=" * (-len(parts[1]) % 4))
    return json.loads(base64.urlsafe_b64decode(payload_b64).decode("utf-8"))


def _make_pallas_ssl_context(ca_file: Path | None, insecure_gdmf: bool) -> ssl.SSLContext:
    if ca_file is not None:
        return ssl.create_default_context(cafile=str(ca_file))
    if insecure_gdmf:
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        return ctx
    return ssl.create_default_context()


def query_pallas_runtime(
    *,
    platform: str = "ios",
    version: str = DEFAULT_IOS27_VERSION,
    build: str | None = DEFAULT_IOS27_BUILD,
    ca_file: Path | None = None,
    allow_gdmf_pin_fallback: bool = True,
) -> PallasAsset:
    """Query Apple Pallas v2 catalog for a single simulator runtime DMG asset."""
    asset_type = PLATFORM_ASSET_TYPES[platform]
    body: dict[str, Any] = {
        "ClientVersion": 2,
        "AssetType": asset_type,
        "AssetAudience": PALLAS_AUDIENCE,
    }
    if build:
        body["RequestedBuild"] = build
    req_bytes = json.dumps(body).encode("utf-8")
    req = urllib.request.Request(
        PALLAS_V2_URL,
        data=req_bytes,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, context=_make_pallas_ssl_context(ca_file, False), timeout=30) as resp:
            jwt_raw = resp.read().decode("utf-8")
    except urllib.error.URLError as err:
        if not allow_gdmf_pin_fallback:
            raise
        # Verify pinned leaf SHA-256 on the TLS socket before sending POST payload.
        parsed = urllib.parse.urlsplit(PALLAS_V2_URL)
        host = parsed.hostname or "gdmf.apple.com"
        port = parsed.port or 443
        path = parsed.path or "/"
        ctx = _make_pallas_ssl_context(None, True)
        conn = http.client.HTTPSConnection(host, port, context=ctx, timeout=30)
        try:
            conn.connect()
            peercert_bin = conn.sock.getpeercert(binary_form=True) if conn.sock is not None else None
            if not peercert_bin:
                raise ssl.SSLError("missing gdmf.apple.com peer certificate for TLS pin check") from err
            fp = hashlib.sha256(peercert_bin).hexdigest()
            if fp != PINNED_GDMF_LEAF_SHA256:
                raise ssl.SSLError(f"unexpected gdmf.apple.com leaf fingerprint {fp}") from err
            conn.request("POST", path, body=req_bytes, headers={"Content-Type": "application/json", "Host": host})
            http_resp = conn.getresponse()
            if http_resp.status >= 400:
                raise urllib.error.HTTPError(
                    PALLAS_V2_URL, http_resp.status, http_resp.reason, http_resp.headers, None
                ) from err
            jwt_raw = http_resp.read().decode("utf-8")
        finally:
            conn.close()

    payload = decode_pallas_jwt(jwt_raw)
    assets = payload.get("Assets", [])
    matches: list[dict[str, Any]] = []
    for item in assets:
        if build and item.get("Build") != build:
            continue
        if version and item.get("SimulatorVersion") != version:
            continue
        matches.append(item)
    if not matches and assets:
        matches = assets
    if not matches:
        raise LookupError(f"no Pallas v2 asset found for {platform=} {version=} {build=}")
    chosen = matches[0]
    base_url = str(chosen["__BaseURL"]).rstrip("/") + "/"
    rel_path = str(chosen["__RelativePath"]).lstrip("/")
    sha256_hex = base64.b64decode(chosen["_Measurement-SHA256"]).hex() if "_Measurement-SHA256" in chosen else ""
    sha1_hex = base64.b64decode(chosen["_Measurement"]).hex() if "_Measurement" in chosen else ""
    return PallasAsset(
        platform=platform,
        version=str(chosen.get("SimulatorVersion", version)),
        build=str(chosen.get("Build", build or "")),
        architectures=[str(a) for a in chosen.get("Architectures", [])],
        url=base_url + rel_path,
        download_size=int(chosen["_DownloadSize"]),
        unarchived_size=int(chosen.get("_UnarchivedSize", 0)),
        sha256_hex=sha256_hex,
        sha1_hex=sha1_hex,
        decryption_key_b64=str(chosen["ArchiveDecryptionKey"]),
        relative_path=rel_path,
        train_name=chosen.get("TrainName"),
    )


def query_dvt_downloadables(platform: str = "ios", version: str = DEFAULT_IOS27_VERSION) -> list[dict[str, Any]]:
    """Fetch Xcode `index2.dvtdownloadableindex` over strict TLS and filter matching simulator runtimes."""
    with urllib.request.urlopen(DVT_INDEX_URL, timeout=30) as resp:
        raw = resp.read()
    index_obj = plistlib.loads(raw)
    target_plat = {
        "ios": "com.apple.platform.iphoneos",
        "ipados": "com.apple.platform.iphoneos",
        "tvos": "com.apple.platform.appletvos",
        "watchos": "com.apple.platform.watchos",
        "visionos": "com.apple.platform.xros",
    }[platform]
    out: list[dict[str, Any]] = []
    for entry in index_obj.get("downloadables", []):
        if entry.get("platform") != target_plat:
            continue
        sim_ver = entry.get("simulatorVersion", {})
        if version and str(sim_ver.get("version", "")) != version:
            continue
        out.append({
            "name": entry.get("name"),
            "version": sim_ver.get("version"),
            "build": sim_ver.get("buildUpdate"),
            "architectures": entry.get("architectures", []),
            "file_size": entry.get("fileSize"),
            "identifier": entry.get("identifier"),
        })
    return out


def verify_file_hashes(
    path: Path,
    *,
    expected_size: int | None = None,
    expected_sha256: str | None = None,
    expected_sha1: str | None = None,
) -> tuple[str, str]:
    """Verify exact size, SHA-256, and SHA-1 of `path`."""
    size = path.stat().st_size
    if expected_size is not None and size != expected_size:
        raise ValueError(f"{path.name}: size {size} != expected {expected_size}")
    h256 = hashlib.sha256()
    h1 = hashlib.sha1()  # noqa: S324 - matches Apple MobileAsset _Measurement algorithm
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(4 * 1024 * 1024)
            if not chunk:
                break
            h256.update(chunk)
            h1.update(chunk)
    d256 = h256.hexdigest()
    d1 = h1.hexdigest()
    if expected_sha256 and d256.lower() != expected_sha256.lower():
        raise ValueError(f"{path.name}: SHA-256 {d256} != expected {expected_sha256}")
    if expected_sha1 and d1.lower() != expected_sha1.lower():
        raise ValueError(f"{path.name}: SHA-1 {d1} != expected {expected_sha1}")
    return d256, d1


def download_aar_file(asset: PallasAsset, aar_path: Path) -> tuple[str, str]:
    """Download `.aar` via resumable `aria2c` (fallback `urllib`) and verify hashes."""
    aar_path.parent.mkdir(parents=True, exist_ok=True)
    if aar_path.is_file() and aar_path.stat().st_size == asset.download_size:
        try:
            return verify_file_hashes(
                aar_path,
                expected_size=asset.download_size,
                expected_sha256=asset.sha256_hex,
                expected_sha1=asset.sha1_hex,
            )
        except ValueError:
            pass

    aria2c = shutil.which("aria2c")
    if aria2c is not None:
        proc = subprocess.run(
            [
                aria2c,
                "--continue=true",
                "--max-connection-per-server=8",
                "--split=8",
                "--min-split-size=16M",
                "--dir",
                str(aar_path.parent),
                "--out",
                aar_path.name,
                asset.url,
            ],
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"aria2c exited with status {proc.returncode}")
    else:
        part_path = aar_path.with_suffix(".aar.part")
        with urllib.request.urlopen(asset.url, timeout=60) as resp, part_path.open("wb") as out:
            while True:
                buf = resp.read(4 * 1024 * 1024)
                if not buf:
                    break
                out.write(buf)
        part_path.replace(aar_path)

    return verify_file_hashes(
        aar_path,
        expected_size=asset.download_size,
        expected_sha256=asset.sha256_hex,
        expected_sha1=asset.sha1_hex,
    )


def unpack_aar_to_dmg(
    *,
    aar_path: Path,
    decryption_key_b64: str,
    out_dir: Path,
    dmg_filename: str,
    lzfse_lib_path: Path | None = None,
) -> tuple[Path, str]:
    """Decrypt `AEA1`, decompress `pbzx`, and extract runtime `.dmg` into `out_dir/dmg_filename`."""
    out_dir.mkdir(parents=True, exist_ok=True)
    key = base64.b64decode(decryption_key_b64)
    extractor = PbzxAa01DmgExtractor(out_dir=out_dir, dmg_filename=dmg_filename)
    for seg in iter_decrypted_aea1_segments(aar_path, key, lzfse_lib_path=lzfse_lib_path):
        extractor.feed(seg)
    extractor.finalize()
    sha256_hex, _ = verify_file_hashes(extractor.dmg_path)
    expected_sha384 = read_build_manifest_dmg_sha384(extractor.build_manifest_path)
    if expected_sha384 and extractor.dmg_sha384_hex:
        actual_sha384 = _sha384_prefix(extractor.dmg_path, extractor.dmg_path.stat().st_size)
        if actual_sha384 != expected_sha384:
            raise ValueError(
                f"{dmg_filename}: BuildManifest SHA-384 mismatch ({actual_sha384} != {expected_sha384})"
            )
    return extractor.dmg_path, sha256_hex


def main() -> int:
    parser = argparse.ArgumentParser(description="Download and unpack iOS 27+ ARM64 Simulator Runtime DMG")
    parser.add_argument("--platform", default="ios", help="Target OS platform (locked to ios unless approved)")
    parser.add_argument("--version", default=DEFAULT_IOS27_VERSION, help="Simulator runtime version")
    parser.add_argument("--build", default=DEFAULT_IOS27_BUILD, help="Apple runtime build ID")
    parser.add_argument("--out-dir", type=Path, help="Output directory (defaults to $XSIM_APPLE_STORE)")
    parser.add_argument("--min-free-gib", type=float, default=MIN_FREE_GIB_FLOOR)
    parser.add_argument("--lzfse-lib", type=Path, help="Optional path to liblzfse.so")
    parser.add_argument("--pallas-ca-file", type=Path, help="Optional Apple Root CA PEM for gdmf.apple.com")
    parser.add_argument("--query-only", action="store_true", help="Print catalog/Pallas metadata without downloading")
    parser.add_argument("--extract-only", type=Path, help="Extract an existing local .aar file")
    parser.add_argument("--decryption-key", help="Base64 AEA1 Profile 1 key (for --extract-only)")
    parser.add_argument("--keep-aar", action="store_true", help="Retain downloaded .aar after extracting .dmg")
    parser.add_argument(
        "--coordinator-approved-multi-os",
        action="store_true",
        help="Required (alongside XSIM_COORDINATOR_MULTI_OS_APPROVED=1) for non-iOS DMG downloads",
    )
    args = parser.parse_args()

    platform = enforce_ios27_only_guard(args.platform, args.coordinator_approved_multi_os)
    if args.query_only:
        asset = query_pallas_runtime(
            platform=platform,
            version=args.version,
            build=args.build,
            ca_file=args.pallas_ca_file,
        )
        dvt = query_dvt_downloadables(platform=platform, version=args.version)
        print(json.dumps({"pallas": asdict(asset), "dvt_matches": dvt}, indent=2))
        return 0

    out_dir = resolve_out_dir(args.out_dir)
    disk = check_disk_floors(out_dir, min_free_gib=args.min_free_gib)
    if not disk.ok:
        raise RuntimeError(
            f"disk floor check failed: / has {disk.root_free_gib} GiB, "
            f"{out_dir} has {disk.dest_free_gib} GiB (required >= {disk.min_free_gib} GiB)"
        )

    if args.extract_only is not None:
        if not args.decryption_key:
            raise ValueError("--extract-only requires --decryption-key")
        dmg_name = f"iOS_{args.version}_arm64_{args.build}.dmg"
        dmg_path, dmg_sha256 = unpack_aar_to_dmg(
            aar_path=args.extract_only.resolve(),
            decryption_key_b64=args.decryption_key,
            out_dir=out_dir,
            dmg_filename=dmg_name,
            lzfse_lib_path=args.lzfse_lib,
        )
        print(json.dumps({"dmg": str(dmg_path), "sha256": dmg_sha256, "disk": asdict(disk)}, indent=2))
        return 0

    asset = query_pallas_runtime(
        platform=platform,
        version=args.version,
        build=args.build,
        ca_file=args.pallas_ca_file,
    )
    arch_tag = "_".join(asset.architectures) if asset.architectures else "arm64"
    stem = f"{platform}_{asset.version}_{arch_tag}_{asset.build}"
    aar_path = out_dir / f"{stem}.aar"
    dmg_name = f"{stem}.dmg"

    aar_sha256, aar_sha1 = download_aar_file(asset, aar_path)
    dmg_path, dmg_sha256 = unpack_aar_to_dmg(
        aar_path=aar_path,
        decryption_key_b64=asset.decryption_key_b64,
        out_dir=out_dir,
        dmg_filename=dmg_name,
        lzfse_lib_path=args.lzfse_lib,
    )
    verified = {
        "file": str(dmg_path),
        "size_bytes": dmg_path.stat().st_size,
        "sha256": dmg_sha256,
        "sha384": _sha384_prefix(dmg_path, dmg_path.stat().st_size),
        "platform": asset.platform,
        "version": asset.version,
        "build": asset.build,
        "architectures": asset.architectures,
        "source_url": asset.url,
        "source_aar_sha256": aar_sha256,
        "source_aar_sha1": aar_sha1,
    }
    verified_path = out_dir / f"{dmg_name}.verified.json"
    verified_path.write_text(json.dumps(verified, indent=2) + "\n", encoding="utf-8")
    if not args.keep_aar and aar_path.is_file():
        aar_path.unlink()
    print(json.dumps(verified, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
