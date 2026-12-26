# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline, bounded Darling SoftwareSigning-v2 verification. Grants no process status.

Policy source: Apple Security db15acbe, SecPolicy.c:1344-1355,4147-4187;
SecPolicyLeafCallbacks.c:683-700. CMS signed-attribute math: RFC5652 section5.4.
Versioned copy of v1 source SHA256
75f2eb56f89cfce4291f8a2f035dd0d5b21e1e122d4444c998b59c32bbe2a2e9.
Supports raw same-image __TEXT,__info_plist for slot 1.
API default representation is explicitly standalone-file. Callers assert this
file-only contract; this code does not implement Apple's runtime/bundle selector.
Callers supply external bundle metadata only when bound to the same image.
Section contract: Security db15acbe machorep.cpp:275-282,354-370;
macho++.cpp:535-540; cdbuilder.cpp:99-104; diskrep.cpp:145-153.
XNU xnu-12377.1.9 osfmk/kern/cs_blobs.h:110-116 and
bsd/kern/ubc_subr.c:738-745 define the special-slot layout.
Unknown formats are unsupported. No network, trust-store lookup or Apple-file writes.
"""

import base64
import datetime as dt
import hashlib
import json
import math
import platform
import struct
import sys
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import cryptography
from cryptography import x509
from cryptography.exceptions import InvalidSignature, UnsupportedAlgorithm
from cryptography.hazmat.backends.openssl.backend import backend
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, padding, rsa
from cryptography.x509 import ocsp
from cryptography.x509.oid import CRLEntryExtensionOID, ExtendedKeyUsageOID, ExtensionOID, NameOID

V1_SOURCE_SHA256 = "75f2eb56f89cfce4291f8a2f035dd0d5b21e1e122d4444c998b59c32bbe2a2e9"
REPRESENTATION = "standalone-file"
ROOT_SHA256 = "b0b1730ecbc7ff4505142c49f1295e6eda6bcaed7e2c68c5be91b5a11001f024"
SHA256_OID = "2.16.840.1.101.3.4.2.1"
DATA_OID = "1.2.840.113549.1.7.1"
SIGNED_DATA_OID = "1.2.840.113549.1.7.2"
CONTENT_TYPE = "1.2.840.113549.1.9.3"
MESSAGE_DIGEST = "1.2.840.113549.1.9.4"
SIGNING_TIME = "1.2.840.113549.1.9.5"
AGILITY1 = "1.2.840.113635.100.9.1"
AGILITY2 = "1.2.840.113635.100.9.2"
CPU_TYPES = {"x86_64": 0x01000007, "arm64": 0x0100000C}
MARKER = x509.ObjectIdentifier("1.2.840.113635.100.6.22")
POLICY: dict[str, Any] = {
    "id": "darling-production-software-signing-v2",
    "version": 2,
    "root_der_sha256": ROOT_SHA256,
    "Security_commit": "db15acbe6a7f257a859ad9a3bb86097bfe0679d9",
    "image_format": (
        "one x86_64 MH_EXECUTE slice; loaded executable/non-LINKEDIT extents covered, "
        "codeLimit==signature offset; CodeDirectory v0x20400 SHA256/page4096; no alternates/scatter; "
        "only nonzero external slot 1 may use a unique bounded regular same-image __TEXT,__info_plist "
        "section with signed section/header/code-page coverage; all other external nonzero slots "
        "unsupported"
    ),
    "representation": (
        "explicit standalone-file contract, including the documented API default; no bundle inference, "
        "external Info file or runtime selector claim"
    ),
    "metadata_bytes": (
        "raw exact section offset/size in selected slice, including all declared padding; no parsing, "
        "trimming, rounding or serialization"
    ),
    "source_ancestor_sha256": V1_SOURCE_SHA256,
    "cms_format": (
        "bounded BER SEQUENCE/[0] envelope or DER detached SignedData v1; certificates, SignerInfo and "
        "signedAttrs strictly DER; exactly three X509 certificates; one issuer+serial RSA/SHA256 "
        "signer; authenticated content/digest and both Apple agility attributes"
    ),
    "certificate_policy": (
        "official root; issuer CN Apple Code Signing Certification Authority; production leaf "
        "marker1.2.840.113635.100.6.22; CodeSigning EKU; BasicCert constraints, linkage, usages, "
        "critical/duplicate extensions; RSA2048 minimum; RSA PKCS1 v1.5 SHA1/SHA256/SHA384/SHA512 "
        "signatures"
    ),
    "weak_signature": (
        "MD2/MD4/MD5 forbidden on non-self-signed certificates; other unimplemented algorithms "
        "unsupported; no SHA1 exception"
    ),
    "temporal_certificate_validity": "not evaluated: pinned SoftwareSigning BasicCert omits TemporalValidity",
    "revocation": (
        "supplied issuer-signed CRL or direct-issuer OCSP only; no network; best effort "
        "non-response-required; missing/stale/unusable UNKNOWN accepted, never GOOD; authenticated "
        "applicable fresh REVOKED rejected"
    ),
    "classification": "production_apple_software_signing",
    "runtime_status_authority": False,
    "dependencies": {"cryptography": "41.0.7", "openssl_backend": "OpenSSL 3.0.13 30 Jan 2024"},
}


def policy(arch: str) -> dict[str, Any]:
    """The policy for records of simulators of architecture `arch`."""
    text = POLICY["image_format"].replace("one x86_64 ", f"one {arch} ", 1)
    return {**POLICY, "image_format": text}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()


class VerificationError(ValueError):
    def __init__(self, code, verdict="REJECT"):
        self.code, self.verdict = code, verdict
        super().__init__(code)


def require(condition, code, unsupported=False):
    if not condition:
        raise VerificationError(code, "UNSUPPORTED" if unsupported else "REJECT")


@dataclass(frozen=True)
class DER:
    tag: int
    value: bytes
    raw: bytes


def der(tag, value):
    length = len(value)
    encoded = (
        bytes([length])
        if length < 128
        else bytes([0x80 | ((length.bit_length() + 7) // 8)]) + length.to_bytes((length.bit_length() + 7) // 8, "big")
    )
    return bytes([tag]) + encoded + value


def tlv(data, offset=0):
    require(len(data) <= 16 * 1024 * 1024 and 0 <= offset < len(data), "der_bounds")
    start = offset
    tag = data[offset]
    require(tag & 31 != 31 and tag != 0, "der_tag", True)
    offset += 1
    require(offset < len(data), "der_length")
    size = data[offset]
    offset += 1
    if size & 128:
        count = size & 127
        require(1 <= count <= 4 and offset + count <= len(data), "der_length")
        require(data[offset] != 0, "der_nonminimal_length")
        size = int.from_bytes(data[offset : offset + count], "big")
        require(size >= 128, "der_nonminimal_length")
        offset += count
    end = offset + size
    require(end <= len(data), "der_truncated")
    value = data[offset:end]
    if tag == 2:
        require(
            value
            and not (len(value) > 1 and (value[0] == 0 and not value[1] & 128 or value[0] == 255 and value[1] & 128)),
            "der_nonminimal_integer",
        )
    if tag == 5:
        require(not value, "der_null")
    return DER(tag, value, data[start:end]), end


def one(data, tag=None):
    node, end = tlv(data)
    require(end == len(data), "der_trailing_bytes")
    require(tag is None or node.tag == tag, "der_unexpected_tag", True)
    return node


def children(node, tag=None, ordered=False):
    require(tag is None or node.tag == tag, "der_container_tag", True)
    result, pos = [], 0
    while pos < len(node.value):
        item, pos = tlv(node.value, pos)
        result.append(item)
        require(len(result) <= 4096, "der_node_budget", True)
    if ordered:
        require([item.raw for item in result] == sorted(item.raw for item in result), "der_set_order")
    return result


def integer(node):
    require(node.tag == 2 and node.value and not node.value[0] & 128, "der_positive_integer")
    return int.from_bytes(node.value, "big")


def oid(node):
    require(node.tag == 6 and node.value, "der_oid")
    arcs, value, start = [], 0, True
    for byte in node.value:
        require(not (start and byte == 128), "der_nonminimal_oid")
        value = (value << 7) | (byte & 127)
        require(value.bit_length() <= 40, "der_oid_size", True)
        if not byte & 128:
            arcs.append(value)
            value, start = 0, True
        else:
            start = False
    require(start and arcs, "der_oid_truncated")
    first = arcs.pop(0)
    return ".".join(map(str, [min(first // 40, 2), first - (min(first // 40, 2) * 40), *arcs]))


def algorithm(node):
    parts = children(node, 0x30)
    require(len(parts) in (1, 2), "algorithm_parameters", True)
    if len(parts) == 2:
        require(parts[1].tag == 5 and not parts[1].value, "algorithm_parameters", True)
    return oid(parts[0])


def macho_name(raw):
    """Accept one canonical fixed-width Mach-O name, without hidden suffixes."""
    name, separator, padding_bytes = raw.partition(b"\0")
    require(name and (not separator or not any(padding_bytes)), "macho_name")
    require(all(32 <= byte < 127 for byte in name), "macho_name")
    return name.decode("ascii")


def disjoint_ranges(ranges, error):
    ordered = sorted((start, end) for start, end in ranges if start != end)
    require(all(a[1] <= b[0] for a, b in zip(ordered, ordered[1:], strict=False)), error)


def parse_sections(
    thin, command_offset, command_index, segment_name, vmaddr, vmsize, fileoff, filesize, count, segment_flags
):
    """Read only the bounded section table in the enclosing LC_SEGMENT_64."""
    require(not segment_flags & 1, "unsupported_highvm_segment", True)
    result = []
    for section_index in range(count):
        header = command_offset + 72 + 80 * section_index
        fields = struct.unpack_from("<16s16s2Q8I", thin, header)
        raw_name, raw_segment, address, size, at, align, reloff, nreloc, flags, r1, r2, r3 = fields
        name = macho_name(raw_name)
        require(macho_name(raw_segment) == segment_name, "macho_section_segment")
        require(
            address + size <= (1 << 64) - 1 and vmaddr <= address and address + size <= vmaddr + vmsize,
            "macho_section_vm_bounds",
        )
        require(align <= 63 and address % (1 << align) == 0, "macho_section_alignment")
        zerofill = (flags & 255) in (1, 12, 18)
        if not zerofill and size:
            require(
                fileoff <= at and at + size <= fileoff + filesize and at + size <= len(thin),
                "macho_section_file_bounds",
            )
            require(address - vmaddr == at - fileoff, "macho_section_mapping")
            require(at % (1 << align) == 0, "macho_section_alignment")
        require(
            nreloc <= len(thin) // 8 and (not nreloc or reloff + 8 * nreloc <= len(thin)),
            "macho_section_relocation_bounds",
        )
        result.append(
            dict(
                segment=segment_name,
                section=name,
                address=address,
                offset=at,
                size=size,
                alignment=align,
                flags=flags,
                zerofill=zerofill,
                relocation_offset=reloff,
                relocation_count=nreloc,
                reserved=[r1, r2, r3],
                load_command_index=command_index,
                load_command_offset=command_offset,
                section_index=section_index,
                section_header_offset=header,
            )
        )
    return result


def check_segment_associations(segments):
    require(len({segment["name"] for segment in segments}) == len(segments), "duplicate_segment_name")
    disjoint_ranges(
        [(s["file_offset"], s["file_offset"] + s["file_size"]) for s in segments], "overlapping_segment_files"
    )
    disjoint_ranges([(s["vmaddr"], s["vmaddr"] + s["vmsize"]) for s in segments], "overlapping_segment_addresses")


def embedded_info_source(image, thin, slice_offset, sections, segments, command_end, code_limit):
    """Qualify a unique regular same-image section under the file-only contract.

    Structural facts and page hashes alone do not authenticate a signer. The
    source record starts cms_authenticated=False; validate changes it only
    after all unchanged CMS/chain predicates pass. No parsed plist is consumed.
    """
    require(len({(s["segment"], s["section"]) for s in sections}) == len(sections), "duplicate_section_name")
    disjoint_ranges([(s["address"], s["address"] + s["size"]) for s in sections], "overlapping_section_addresses")
    disjoint_ranges(
        [(s["offset"], s["offset"] + s["size"]) for s in sections if not s["zerofill"]], "overlapping_section_files"
    )
    candidates = [s for s in sections if s["section"] == "__info_plist"]
    require(len(candidates) <= 1, "ambiguous_info_section")
    if not candidates:
        return None
    section = candidates[0]
    require(section["segment"] == "__TEXT", "info_section_segment")
    require(
        section["flags"] == 0
        and not section["zerofill"]
        and not section["relocation_count"]
        and not section["relocation_offset"]
        and not any(section["reserved"]),
        "unsupported_info_section_format",
        True,
    )
    require(0 < section["size"] <= 16 * 1024 * 1024, "info_section_size", True)
    start, end = section["offset"], section["offset"] + section["size"]
    text = next(s for s in segments if s["name"] == "__TEXT")
    require(
        text["file_offset"] == 0 and text["file_size"] >= command_end and text["initial_protection"] & 4,
        "info_segment_header_association",
    )
    require(command_end <= start < end <= code_limit, "unsigned_info_section")
    raw = thin[start:end]
    return dict(
        source_kind="macho_section",
        representation=REPRESENTATION,
        segment="__TEXT",
        section="__info_plist",
        load_command_index=section["load_command_index"],
        load_command_offset=section["load_command_offset"],
        section_index=section["section_index"],
        section_header_offset=section["section_header_offset"],
        section_header_file_offset=slice_offset + section["section_header_offset"],
        section_header_size=80,
        section_header_sha256=digest(thin[section["section_header_offset"] : section["section_header_offset"] + 80]),
        offset=start,
        size=section["size"],
        file_offset=slice_offset + start,
        file_end=slice_offset + end,
        sha256=digest(raw),
        image_sha256=digest(image),
        slice_sha256=digest(thin),
        slice_offset=slice_offset,
        slice_size=len(thin),
        byte_policy="exact_declared_extent_including_padding",
        external_files_used=False,
        runtime_selector_evaluated=False,
        header_commands_signed_range=[0, command_end],
        metadata_signed_range=[start, end],
        code_limit=code_limit,
        header_command_code_pages=list(range((command_end + 4095) // 4096)),
        metadata_code_pages=list(range(start // 4096, (end + 4095) // 4096)),
        code_page_hashes_verified=False,
        cms_authenticated=False,
    )


def image_components(image, checks, *, representation=REPRESENTATION, bundle_components=None, arch="x86_64"):
    """Parse the standalone-file contract for the slice of `arch`. No path or bundle selector is inferred."""
    if arch not in CPU_TYPES:
        raise ValueError(f"unknown simulator architecture: {arch}")
    wanted_cpu = CPU_TYPES[arch]
    require(representation == REPRESENTATION, "unsupported_representation", True)
    checks["representation"] = dict(
        kind=representation,
        selection="explicit_file_only_contract",
        api_default=REPRESENTATION,
        runtime_selector_evaluated=False,
    )
    require(len(image) >= 32 and len(image) <= 512 * 1024 * 1024, "image_size", True)
    offset, size, subtype = 0, len(image), None
    if image[:4] == b"\xca\xfe\xba\xbe":
        count = struct.unpack_from(">I", image, 4)[0]
        require(1 <= count <= 32 and 8 + 20 * count <= len(image), "fat_table")
        ranges, candidates = [], []
        for index in range(count):
            cpu, sub, off, length, align = struct.unpack_from(">IIIII", image, 8 + 20 * index)
            require(
                length
                and off >= 8 + 20 * count
                and off + length <= len(image)
                and align <= 30
                and off % (1 << align) == 0,
                "fat_slice_bounds",
            )
            require(all(off + length <= a or off >= b for a, b in ranges), "fat_overlap")
            ranges.append((off, off + length))
            if cpu == wanted_cpu:
                candidates.append((off, length, sub))
        require(len(candidates) == 1, "fat_ambiguous_" + arch, True)
        offset, size, subtype = candidates[0]
    thin = image[offset : offset + size]
    require(len(thin) >= 32, "macho_header_bounds")
    require(thin[:4] == b"\xcf\xfa\xed\xfe", "macho_format", True)
    magic, cpu, sub, filetype, count, command_size, flags, reserved = struct.unpack_from("<8I", thin)
    require(
        cpu == wanted_cpu and filetype == 2 and (subtype is None or subtype == sub),
        "macho_execution_architecture",
        True,
    )
    require(1 <= count <= 1024 and 32 + command_size <= len(thin), "macho_commands")
    position, signatures, segments = 32, [], []
    section_rows = []
    for command_index in range(count):
        require(position + 8 <= 32 + command_size, "macho_command_bounds")
        cmd, length = struct.unpack_from("<II", thin, position)
        require(length >= 8 and length % 4 == 0 and position + length <= 32 + command_size, "macho_command_length")
        require(cmd != 0x1, "unsupported_32bit_segment", True)
        if cmd == 0x19:
            require(length >= 72, "macho_segment_header")
            vmaddr, vmsize, fileoff, filesize, maxprot, initprot, sections, segflags = struct.unpack_from(
                "<4Q4I", thin, position + 24
            )
            require(
                length == 72 + 80 * sections
                and vmaddr + vmsize <= (1 << 64) - 1
                and fileoff + filesize <= len(thin)
                and filesize <= vmsize
                and not initprot & ~maxprot,
                "macho_segment_bounds",
            )
            name = macho_name(thin[position + 8 : position + 24])
            require(sections <= 4096 and len(section_rows) + sections <= 8192, "macho_section_budget", True)
            section_rows.extend(
                parse_sections(
                    thin, position, command_index, name, vmaddr, vmsize, fileoff, filesize, sections, segflags
                )
            )
            segments.append(
                dict(
                    name=name,
                    vmaddr=vmaddr,
                    vmsize=vmsize,
                    file_offset=fileoff,
                    file_size=filesize,
                    initial_protection=initprot,
                )
            )
        if cmd == 0x1D:
            require(length == 16, "macho_signature_command")
            signatures.append(struct.unpack_from("<II", thin, position + 8))
        position += length
    require(position == 32 + command_size and len(signatures) == 1, "macho_signature_ambiguity")
    sigoff, sigsize = signatures[0]
    require(
        sigoff >= position and 12 <= sigsize <= 16 * 1024 * 1024 and sigoff + sigsize <= len(thin), "signature_bounds"
    )
    signature = thin[sigoff : sigoff + sigsize]
    magic, length, count = struct.unpack_from(">III", signature)
    require(magic == 0xFADE0CC0 and 12 + count * 8 <= length <= len(signature) and 1 <= count <= 32, "superblob_header")
    require(not any(signature[length:]), "signature_padding", True)
    blobs, ranges = {}, []
    for index in range(count):
        kind, at = struct.unpack_from(">II", signature, 12 + 8 * index)
        require(kind not in blobs, "duplicate_superblob_slot")
        require(at >= 12 + 8 * count and at + 8 <= length, "superblob_entry_bounds")
        blobmagic, bloblen = struct.unpack_from(">II", signature, at)
        require(
            bloblen >= 8 and at + bloblen <= length and all(at + bloblen <= a or at >= b for a, b in ranges),
            "superblob_overlap_bounds",
        )
        ranges.append((at, at + bloblen))
        require(kind in (0, 2, 5, 7, 65536), "unsupported_superblob_slot", True)
        require(
            blobmagic == {0: 0xFADE0C02, 2: 0xFADE0C01, 5: 0xFADE7171, 7: 0xFADE7172, 65536: 0xFADE0B01}[kind],
            "superblob_magic",
        )
        blobs[kind] = signature[at : at + bloblen]
    require(0 in blobs and 65536 in blobs, "missing_directory_or_cms")
    cd = blobs[0]
    require(len(cd) >= 88, "codedirectory_header")
    _, _, version, claimed, hash_offset, ident, special, pages, code_limit = struct.unpack_from(">9I", cd)
    hash_size, hash_type, platform_byte, page_exp = cd[36:40]
    scatter, team, spare = struct.unpack_from(">III", cd, 44)
    code_limit64 = struct.unpack_from(">Q", cd, 56)[0]
    require(
        version == 0x20400
        and hash_size == 32
        and hash_type == 2
        and page_exp == 12
        and scatter == 0
        and spare == 0
        and code_limit64 == 0,
        "codedirectory_format",
        True,
    )
    require(
        special <= 7 and pages == math.ceil(code_limit / 4096) and position <= code_limit == sigoff,
        "codedirectory_code_bounds",
    )
    require(
        segments and any(segment["file_size"] and segment["initial_protection"] & 4 for segment in segments),
        "missing_executable_segment",
    )
    for segment in segments:
        end = segment["file_offset"] + segment["file_size"]
        if segment["file_size"] and (segment["initial_protection"] & 4 or segment["name"] != "__LINKEDIT"):
            require(end <= code_limit, "unsigned_loaded_segment")
    check_segment_associations(segments)
    info_source = embedded_info_source(image, thin, offset, section_rows, segments, position, code_limit)
    if bundle_components is not None:
        require(set(bundle_components) <= {1, 3}, "unsupported_bundle_component", True)
        require(info_source is None, "ambiguous_bundle_info")
    checks["segments"] = segments
    require(hash_offset - special * 32 >= 88 and hash_offset + pages * 32 == len(cd), "codedirectory_hash_bounds")
    require(
        88 <= ident < hash_offset - special * 32 and b"\0" in cd[ident : hash_offset - special * 32],
        "codedirectory_identifier",
    )
    if team:
        require(
            88 <= team < hash_offset - special * 32 and b"\0" in cd[team : hash_offset - special * 32],
            "codedirectory_team",
        )
    page_results = []
    for index in range(pages):
        actual = hashlib.sha256(thin[index * 4096 : min((index + 1) * 4096, code_limit)]).digest()
        expected = cd[hash_offset + index * 32 : hash_offset + (index + 1) * 32]
        page_results.append(
            dict(
                index=index,
                offset=index * 4096,
                size=min(4096, code_limit - index * 4096),
                sha256=actual.hex(),
                matched=actual == expected,
            )
        )
        checks["code_pages"] = page_results
        require(actual == expected, "code_page_hash_" + str(index))
    if info_source is not None:
        require(special >= 1, "uncovered_info_section")
        info_source["code_page_hashes_verified"] = True
        checks["metadata_sources"] = [info_source]
    else:
        checks["metadata_sources"] = []
    special_results = []
    for slot in range(1, special + 1):
        expected = cd[hash_offset - slot * 32 : hash_offset - (slot - 1) * 32]
        blob = blobs.get(slot)
        source: dict[str, Any] | None = info_source if slot == 1 else None
        if bundle_components is not None and slot in bundle_components:
            source = dict(
                source_kind="external_bundle_component",
                slot=slot,
                sha256=digest(bundle_components[slot]),
                size=len(bundle_components[slot]),
                cms_authenticated=False,
            )
            checks["metadata_sources"].append(source)
        if source is not None:
            actual = bytes.fromhex(source["sha256"])
        else:
            actual = hashlib.sha256(blob).digest() if blob is not None else None
        row = dict(
            slot=slot,
            expected_sha256=expected.hex(),
            embedded=blob is not None,
            actual_sha256=actual.hex() if actual else None,
        )
        if source:
            require(blob is None, "ambiguous_info_component")
            source["expected_sha256"] = expected.hex()
            row.update(source_kind="macho_section", representation=representation, same_image=True)
        special_results.append(row)
        checks["special_slots"] = special_results
        if not any(expected):
            require(source is None, "unsigned_embedded_info_section")
            require(blob is None, "unsigned_embedded_special_slot")
            row["result"] = "ABSENT"
        else:
            require(blob is not None or source is not None, "external_nonzero_special_slot", True)
            require(actual == expected, "special_slot_hash_" + str(slot))
            row["result"] = "MATCH"
    require(all(kind in (0, 65536) or kind <= special for kind in blobs), "uncovered_special_blob")
    checks["slice"] = dict(offset=offset, size=size, cputype=cpu, cpusubtype=sub, sha256=digest(thin))
    checks["codedirectory"] = dict(
        sha256=digest(cd),
        code_limit=code_limit,
        hash_algorithm="SHA256",
        code_slots=pages,
        special_slots=special,
        claimed_flags=claimed,
        platform_byte=platform_byte,
        claims_used_for_classification=False,
    )
    checks["embedded_blobs"] = {str(kind): digest(blob) for kind, blob in blobs.items()}
    if bundle_components is not None:
        checks["representation"]["kind"] = "bundle-components"
    checks["catalog_payload"] = dict(
        directory=base64.b64encode(cd).decode(),
        blobs={str(k): base64.b64encode(v).decode() for k, v in blobs.items() if k in (2, 5, 7)},
    )
    return cd, blobs[65536][8:]


def verify_rsa(key, signature, data, hash_algorithm):
    require(isinstance(key, rsa.RSAPublicKey), "unsupported_signature_key", True)
    require(key.key_size >= 2048, "weak_rsa_key")
    try:
        key.verify(signature, data, padding.PKCS1v15(), hash_algorithm)
    except InvalidSignature as error:
        raise VerificationError("signature_math") from error


def certificate_hash(cert, self_signed=False):
    oid_value = cert.signature_algorithm_oid.dotted_string
    if oid_value in ("1.2.840.113549.1.1.2", "1.2.840.113549.1.1.3", "1.2.840.113549.1.1.4"):
        require(self_signed, "weak_certificate_signature")
        raise VerificationError("unsupported_self_signed_legacy_signature", "UNSUPPORTED")
    allowed = {
        "1.2.840.113549.1.1.5": hashes.SHA1,
        "1.2.840.113549.1.1.11": hashes.SHA256,
        "1.2.840.113549.1.1.12": hashes.SHA384,
        "1.2.840.113549.1.1.13": hashes.SHA512,
    }
    require(oid_value in allowed, "unsupported_certificate_signature", True)
    return allowed[oid_value]()


def certificate_chain(cert_der, signer, root_der, checks):
    """Internal predicate evaluator; the catalog verifier independently pins the root."""
    require(len(cert_der) == 3 and len(set(cert_der)) == 3, "chain_length_or_duplicates")
    certs = [x509.load_der_x509_certificate(value) for value in cert_der]
    leaf_candidates = [
        cert for cert in certs if cert.serial_number == signer[1] and cert.issuer.public_bytes() == signer[0]
    ]
    require(len(leaf_candidates) == 1, "ambiguous_cms_signer")
    leaf = leaf_candidates[0]
    issuer_candidates = [cert for cert in certs if cert != leaf and cert.subject == leaf.issuer]
    require(len(issuer_candidates) == 1, "ambiguous_intermediate")
    intermediate = issuer_candidates[0]
    roots = [cert for cert in certs if cert not in (leaf, intermediate)]
    require(len(roots) == 1, "ambiguous_root")
    root = roots[0]
    require(root.public_bytes(serialization.Encoding.DER) == root_der, "root_der_binding")
    require(intermediate.issuer == root.subject and root.issuer == root.subject, "issuer_linkage")
    cn = intermediate.subject.get_attributes_for_oid(NameOID.COMMON_NAME)
    require(len(cn) == 1 and cn[0].value == "Apple Code Signing Certification Authority", "intermediate_common_name")
    chain = [leaf, intermediate, root]
    records = []
    for index, cert in enumerate(chain):
        row = dict(
            der_sha256=digest(cert.public_bytes(serialization.Encoding.DER)),
            subject=cert.subject.rfc4514_string(),
            issuer=cert.issuer.rfc4514_string(),
            serial=str(cert.serial_number),
            signature_oid=cert.signature_algorithm_oid.dotted_string,
        )
        records.append(row)
        checks["certificates"] = records
        require(len(cert.subject) > 0, "empty_certificate_subject")
        key = cert.public_key()
        if isinstance(key, ec.EllipticCurvePublicKey):
            require(key.key_size >= 256, "weak_ec_key")
            raise VerificationError("unsupported_ec_chain", "UNSUPPORTED")
        if not isinstance(key, rsa.RSAPublicKey):
            raise VerificationError("unsupported_certificate_key", "UNSUPPORTED")
        require(key.key_size >= 2048, "weak_rsa_key")
        extensions = cert.extensions  # Eager decoding rejects malformed and duplicate extensions.
        supported_critical = {
            ExtensionOID.BASIC_CONSTRAINTS,
            ExtensionOID.KEY_USAGE,
            ExtensionOID.EXTENDED_KEY_USAGE,
            MARKER,
        }
        for extension in extensions:
            require(
                not extension.critical or extension.oid in supported_critical, "unsupported_critical_extension", True
            )
            if isinstance(extension.value, x509.UnrecognizedExtension):
                require(
                    extension.oid == MARKER and extension.value.value == b"\x05\x00",
                    "unsupported_extension_encoding",
                    True,
                )
            require(
                extension.oid
                not in {
                    ExtensionOID.NAME_CONSTRAINTS,
                    ExtensionOID.POLICY_CONSTRAINTS,
                    ExtensionOID.INHIBIT_ANY_POLICY,
                },
                "unsupported_path_constraint",
                True,
            )
        bc = extensions.get_extension_for_class(x509.BasicConstraints).value
        ku = extensions.get_extension_for_class(x509.KeyUsage).value
        require(bc.ca == (index > 0), "basic_constraints_ca")
        if index > 0:
            require(
                ku.key_cert_sign and (bc.path_length is None or bc.path_length >= index - 1), "ca_usage_or_path_length"
            )
        else:
            require(ku.digital_signature and not ku.key_cert_sign, "leaf_key_usage")
        try:
            eku = extensions.get_extension_for_class(x509.ExtendedKeyUsage).value
            require(ExtendedKeyUsageOID.CODE_SIGNING in eku, "codesigning_eku")
        except x509.ExtensionNotFound:
            require(index > 0, "missing_codesigning_eku")
        if index == 0:
            marker = extensions.get_extension_for_oid(MARKER).value
            require(isinstance(marker, x509.UnrecognizedExtension) and marker.value == b"\x05\x00", "production_marker")
        issuer = chain[min(index + 1, 2)]
        try:
            aki = extensions.get_extension_for_class(x509.AuthorityKeyIdentifier).value
        except x509.ExtensionNotFound:
            aki = None
        if aki is not None:
            if aki.key_identifier is not None:
                try:
                    ski = issuer.extensions.get_extension_for_class(x509.SubjectKeyIdentifier).value.digest
                except x509.ExtensionNotFound as error:
                    raise VerificationError("unsupported_missing_issuer_ski", "UNSUPPORTED") from error
                require(aki.key_identifier == ski, "authority_key_linkage")
            if aki.authority_cert_serial_number is not None:
                require(aki.authority_cert_serial_number == issuer.serial_number, "authority_serial_linkage")
            require(aki.authority_cert_issuer is None, "unsupported_authority_issuer_names", True)
        cert_parts = children(one(cert.public_bytes(serialization.Encoding.DER), 0x30))
        tbs = children(cert_parts[0], 0x30)
        sigindex = 2 if tbs[0].tag == 0xA0 else 1
        require(tbs[sigindex].raw == cert_parts[1].raw, "certificate_algorithm_mismatch")
        verify_rsa(issuer.public_key(), cert.signature, cert.tbs_certificate_bytes, certificate_hash(cert, index == 2))
        row.update(
            key_bits=key.key_size,
            signature_verified=True,
            constraints_verified=True,
            extension_oids=[ext.oid.dotted_string for ext in extensions],
            temporal_validity_evaluated=False,
        )
    checks["chain_predicates"] = "PASS"
    return chain


def cms_envelope_tlv(data, offset=0, depth=0, budget=None):
    """BER is allowed only by callers at the four CMS envelope positions.

    Certificate, signer, algorithm and signed-attribute readers remain strict
    DER. An indefinite primitive/SET, missing EOC or excessive nesting refuses.
    """
    budget = [4096] if budget is None else budget
    budget[0] -= 1
    require(
        budget[0] >= 0 and depth <= 8 and offset + 2 <= len(data) and len(data) <= 16 * 1024 * 1024,
        "cms_ber_bounds",
        True,
    )
    if data[offset + 1] != 128:
        return tlv(data, offset)
    require(data[offset] in (0x30, 0xA0), "unsupported_indefinite_cms_tag", True)
    start = offset
    position = offset + 2
    while True:
        require(position + 2 <= len(data), "cms_missing_eoc")
        if data[position : position + 2] == b"\0\0":
            return DER(data[start], data[start + 2 : position], data[start : position + 2]), position + 2
        _, position = cms_envelope_tlv(data, position, depth + 1, budget)


def cms_envelope_children(node, tag):
    require(node.tag == tag, "cms_envelope_tag", True)
    result = []
    position = 0
    budget = [4096]
    while position < len(node.value):
        value, position = cms_envelope_tlv(node.value, position, budget=budget)
        result.append(value)
    return result


def signed_data(cms):
    envelope, end = cms_envelope_tlv(cms)
    require(end == len(cms), "cms_trailing_bytes")
    outer = cms_envelope_children(envelope, 0x30)
    require(len(outer) == 2 and oid(outer[0]) == SIGNED_DATA_OID, "cms_content_type")
    wrapper = cms_envelope_children(outer[1], 0xA0)
    require(len(wrapper) == 1, "cms_wrapper")
    signed = cms_envelope_children(wrapper[0], 0x30)
    require(len(signed) == 5 and integer(signed[0]) == 1, "cms_signeddata_format", True)
    algorithms = children(signed[1], 0x31, ordered=True)
    require(len(algorithms) == 1 and algorithm(algorithms[0]) == SHA256_OID, "cms_digest_algorithm", True)
    content = cms_envelope_children(signed[2], 0x30)
    require(len(content) == 1 and oid(content[0]) == DATA_OID, "cms_detached_content", True)
    require(signed[3].raw[1] != 128, "unsupported_indefinite_certificate_set", True)
    certificates = children(signed[3], 0xA0, ordered=True)
    require(all(cert.tag == 0x30 for cert in certificates), "cms_certificate_choice", True)
    return signed, certificates


def cms_components(cms, cd, root_der, checks):
    signed, certificates = signed_data(cms)
    signers = children(signed[4], 0x31, ordered=True)
    require(len(signers) == 1, "cms_ambiguous_signers")
    info = children(signers[0], 0x30)
    require(len(info) == 6 and integer(info[0]) == 1, "cms_signer_format", True)
    sid = children(info[1], 0x30)
    require(len(sid) == 2, "cms_signer_identity")
    signer = (sid[0].raw, integer(sid[1]))
    require(algorithm(info[2]) == SHA256_OID, "cms_signer_digest", True)
    require(
        algorithm(info[4]) in ("1.2.840.113549.1.1.11", "1.2.840.113549.1.1.1") and info[5].tag == 4,
        "cms_signature_algorithm",
        True,
    )
    attrs = {}
    for node in children(info[3], 0xA0, ordered=True):
        pair = children(node, 0x30)
        require(len(pair) == 2, "cms_attribute_structure")
        name = oid(pair[0])
        require(name not in attrs, "duplicate_cms_attribute")
        values = children(pair[1], 0x31, ordered=True)
        require(len(values) == 1, "ambiguous_cms_attribute")
        attrs[name] = values[0]
    require(
        {CONTENT_TYPE, MESSAGE_DIGEST, AGILITY1, AGILITY2} <= set(attrs)
        and set(attrs) <= {CONTENT_TYPE, MESSAGE_DIGEST, AGILITY1, AGILITY2, SIGNING_TIME},
        "cms_signed_attributes",
        True,
    )
    require(oid(attrs[CONTENT_TYPE]) == DATA_OID, "cms_authenticated_content_type")
    cdhash = hashlib.sha256(cd).digest()
    require(attrs[MESSAGE_DIGEST].tag == 4 and attrs[MESSAGE_DIGEST].value == cdhash, "cms_authenticated_digest")
    if SIGNING_TIME in attrs:
        node = attrs[SIGNING_TIME]
        require(node.tag in (23, 24), "cms_signing_time_format", True)
        dt.datetime.strptime(node.value.decode("ascii"), "%y%m%d%H%M%SZ" if node.tag == 23 else "%Y%m%d%H%M%SZ")
    require(attrs[AGILITY1].tag == 4, "cms_agility1_format", True)
    xml = ET.fromstring(attrs[AGILITY1].value)
    require(
        xml.tag == "plist"
        and len(xml) == 1
        and xml[0].tag == "dict"
        and len(xml[0]) == 2
        and xml[0][0].tag == "key"
        and xml[0][0].text == "cdhashes"
        and xml[0][1].tag == "array"
        and len(xml[0][1]) == 1
        and xml[0][1][0].tag == "data",
        "cms_agility1_structure",
        True,
    )
    data = "".join((xml[0][1][0].text or "").split())
    require(base64.b64decode(data, validate=True) == cdhash[:20], "cms_agility1_digest")
    agility = children(attrs[AGILITY2], 0x30)
    require(
        len(agility) == 2 and oid(agility[0]) == SHA256_OID and agility[1].tag == 4 and agility[1].value == cdhash,
        "cms_agility2_digest",
    )
    chain = certificate_chain([cert.raw for cert in certificates], signer, root_der, checks)
    signed_attrs = der(0x31, info[3].value)
    verify_rsa(chain[0].public_key(), info[5].value, signed_attrs, hashes.SHA256())
    checks["cms"] = dict(
        sha256=digest(cms),
        signed_attributes_sha256=digest(signed_attrs),
        attribute_oids=sorted(attrs),
        attribute_der_sha256={key: digest(value.raw) for key, value in attrs.items()},
        signature_math=True,
        authenticated_content_digest=True,
        signed_agility1=True,
        signed_agility2=True,
        signer_serial=str(signer[1]),
        exact_primary_cd_sha256=cdhash.hex(),
    )
    return chain


def utc(value):
    return value.replace(tzinfo=dt.UTC) if value.tzinfo is None else value.astimezone(dt.UTC)


def revocation(chain, evidence, evaluation_time):
    """Only supplied, fresh, directly issuer-authenticated full CRL/OCSP evidence.

    Missing, stale, delegated, indirect, delta, malformed and unauthenticated
    responses stay UNKNOWN. This function performs no fetch or trust-store use.
    """
    cert_results = []
    for cert, issuer in zip(chain[:-1], chain[1:], strict=True):
        responses = []
        for kind, data in evidence:
            row = dict(kind=kind, sha256=digest(data), state="UNKNOWN", reason=None)
            responses.append(row)
            try:
                require(len(data) <= 4 * 1024 * 1024, "revocation_size", True)
                one(data, 0x30)
                if kind == "crl":
                    response = x509.load_der_x509_crl(data)
                    require(response.issuer == issuer.subject, "crl_issuer")
                    require(issuer.extensions.get_extension_for_class(x509.KeyUsage).value.crl_sign, "crl_sign_usage")
                    for extension in response.extensions:
                        require(not extension.critical, "crl_critical_extension", True)
                        require(
                            extension.oid
                            not in {ExtensionOID.DELTA_CRL_INDICATOR, ExtensionOID.ISSUING_DISTRIBUTION_POINT},
                            "crl_scope",
                            True,
                        )
                        if extension.oid == ExtensionOID.AUTHORITY_KEY_IDENTIFIER:
                            require(
                                extension.value.key_identifier
                                == issuer.extensions.get_extension_for_oid(
                                    ExtensionOID.SUBJECT_KEY_IDENTIFIER
                                ).value.digest,
                                "crl_authority_key",
                            )
                    require(
                        response.signature_hash_algorithm is not None
                        and response.signature_hash_algorithm.name in ("sha1", "sha256", "sha384", "sha512"),
                        "crl_algorithm",
                        True,
                    )
                    verify_rsa(
                        issuer.public_key(),
                        response.signature,
                        response.tbs_certlist_bytes,
                        response.signature_hash_algorithm,
                    )
                    row["authenticated"] = True
                    require(
                        response.next_update is not None
                        and utc(response.last_update) <= evaluation_time <= utc(response.next_update),
                        "stale_crl",
                    )
                    serials = set()
                    for entry in response:
                        require(entry.serial_number not in serials, "duplicate_crl_serial")
                        serials.add(entry.serial_number)
                        for extension in entry.extensions:
                            require(
                                not extension.critical
                                and extension.oid
                                in {CRLEntryExtensionOID.CRL_REASON, CRLEntryExtensionOID.INVALIDITY_DATE},
                                "crl_entry_scope",
                                True,
                            )
                            if extension.oid == CRLEntryExtensionOID.CRL_REASON:
                                require(
                                    extension.value.reason != x509.ReasonFlags.remove_from_crl,
                                    "remove_from_crl_scope",
                                    True,
                                )
                    target = response.get_revoked_certificate_by_serial_number(cert.serial_number)
                    row["state"] = "REVOKED" if target and utc(target.revocation_date) <= evaluation_time else "GOOD"
                elif kind == "ocsp":
                    response = ocsp.load_der_ocsp_response(data)
                    require(response.response_status == ocsp.OCSPResponseStatus.SUCCESSFUL, "ocsp_unsuccessful")
                    require(len(response.certificates) == 0, "delegated_ocsp_unsupported", True)
                    require(
                        not list(response.extensions) and not list(response.single_extensions),
                        "ocsp_extensions_unsupported",
                        True,
                    )
                    require(len(list(response.responses)) == 1, "ocsp_multiple_responses_unsupported", True)
                    require(response.hash_algorithm.name in ("sha1", "sha256"), "ocsp_certid_algorithm", True)
                    request = ocsp.OCSPRequestBuilder().add_certificate(cert, issuer, response.hash_algorithm).build()
                    require(
                        response.serial_number == cert.serial_number
                        and response.issuer_name_hash == request.issuer_name_hash
                        and response.issuer_key_hash == request.issuer_key_hash,
                        "ocsp_certid_binding",
                    )
                    if response.responder_name is not None:
                        require(response.responder_name == issuer.subject, "ocsp_responder_name")
                    else:
                        require(
                            response.responder_key_hash
                            == x509.SubjectKeyIdentifier.from_public_key(issuer.public_key()).digest,
                            "ocsp_responder_key",
                        )
                    require(
                        response.signature_hash_algorithm is not None
                        and response.signature_hash_algorithm.name in ("sha1", "sha256", "sha384", "sha512"),
                        "ocsp_signature_algorithm",
                        True,
                    )
                    verify_rsa(
                        issuer.public_key(),
                        response.signature,
                        response.tbs_response_bytes,
                        response.signature_hash_algorithm,
                    )
                    row["authenticated"] = True
                    require(
                        response.next_update is not None
                        and utc(response.this_update) <= evaluation_time <= utc(response.next_update)
                        and utc(response.produced_at) <= evaluation_time,
                        "stale_ocsp",
                    )
                    if response.certificate_status == ocsp.OCSPCertStatus.REVOKED:
                        row["state"] = "REVOKED" if utc(response.revocation_time) <= evaluation_time else "UNKNOWN"
                    elif response.certificate_status == ocsp.OCSPCertStatus.GOOD:
                        row["state"] = "GOOD"
                else:
                    raise VerificationError("unknown_revocation_format", "UNSUPPORTED")
                row["reason"] = None if row["state"] != "UNKNOWN" else "issuer_reports_unknown"
            except (
                VerificationError,
                ValueError,
                TypeError,
                UnsupportedAlgorithm,
                x509.ExtensionNotFound,
                x509.DuplicateExtension,
            ) as error:
                row["state"] = "UNKNOWN"
                row["reason"] = str(error)
        state = (
            "REVOKED"
            if any(row["state"] == "REVOKED" for row in responses)
            else "GOOD"
            if any(row["state"] == "GOOD" for row in responses)
            else "UNKNOWN"
        )
        cert_results.append(
            dict(
                certificate_der_sha256=digest(cert.public_bytes(serialization.Encoding.DER)),
                issuer_der_sha256=digest(issuer.public_bytes(serialization.Encoding.DER)),
                state=state,
                responses=responses,
            )
        )
    overall = (
        "REVOKED"
        if any(row["state"] == "REVOKED" for row in cert_results)
        else "GOOD"
        if cert_results and all(row["state"] == "GOOD" for row in cert_results)
        else "UNKNOWN"
    )
    return dict(
        state=overall,
        best_effort=True,
        response_required=False,
        unknown_is_accepted=True,
        network_performed=False,
        evaluation_time=evaluation_time.isoformat(),
        certificates=cert_results,
    )


def dependencies():
    return dict(
        python=platform.python_version(),
        python_executable_sha256=digest(Path(sys.executable).read_bytes()),
        cryptography=cryptography.__version__,
        openssl_backend=backend.openssl_version_text(),
    )
