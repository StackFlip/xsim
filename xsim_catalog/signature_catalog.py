# SPDX-License-Identifier: MIT OR Apache-2.0
"""Prepare immutable signature evidence. No crypto or mutable trust lookup at boot.

Reuses the established v2 page, CMS and pinned Apple-chain predicates. External
bundle metadata is raw, descriptor-read input, never a plist reserialization.
At-load only: no continuous memory integrity or AMFI authorization is claimed.
"""

import base64
import datetime as dt
import hashlib
import json
import os
import stat
import struct
import time
from collections import Counter
from functools import cache
from pathlib import Path
from typing import Any

from . import validator as v

POLICY = "xsim-catalog-at-load-v1"
ENTITLEMENTS_MAGIC = b"XSIM_ENTITLEMENTS_V1\n"
ENTITLEMENTS_HEADER_LEN = len(ENTITLEMENTS_MAGIC) + 64 + 1
MAX_ENTITLEMENT_WRAP_LEN = 1024 * 1024


def sha(data):
    return hashlib.sha256(data).hexdigest()


def read_regular(path, limit=512 * 1024 * 1024):
    with path.open("rb") as stream:
        before = os.fstat(stream.fileno())
        if not stat.S_ISREG(before.st_mode) or before.st_size > limit:
            raise ValueError("unsupported file type or size")
        data = stream.read(limit + 1)
        after = os.fstat(stream.fileno())
        if (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (
            after.st_dev,
            after.st_ino,
            after.st_size,
            after.st_mtime_ns,
            after.st_ctime_ns,
        ):
            raise ValueError("input changed during read")
        return data


def executable(path, arch="x86_64"):
    """Inventory MH_EXECUTE even if its format later proves unsupported."""
    with path.open("rb") as f:
        head = f.read(4096)
        if head[:4] == b"\xca\xfe\xba\xbe" and len(head) >= 8:
            count = struct.unpack_from(">I", head, 4)[0]
            if not 0 < count <= 32 or 8 + 20 * count > len(head):
                return False
            for i in range(count):
                cpu, _, offset, _, _ = struct.unpack_from(">5I", head, 8 + 20 * i)
                if cpu == v.CPU_TYPES[arch]:
                    f.seek(offset)
                    head = f.read(16)
                    break
        return len(head) >= 16 and head[:4] == b"\xcf\xfa\xed\xfe" and struct.unpack_from("<I", head, 12)[0] == 2


def components(path, root):
    """Only adjacent unambiguous flat Simulator bundle layouts are supported."""
    parent = path.parent
    if parent.suffix not in (".app", ".xpc", ".appex", ".bundle"):
        return None
    result = {}
    for slot, relative in ((1, "Info.plist"), (3, "_CodeSignature/CodeResources")):
        p = parent / relative
        if p.exists():
            if not p.resolve().is_relative_to(root.resolve()):
                raise ValueError("bundle component escapes runtime")
            result[slot] = read_regular(p, 16 * 1024 * 1024)
    return result or None


def verify(image, root_der, bundle=None, arch="x86_64"):
    checks = {}
    try:
        check_dependencies()
        v.require(sha(root_der) == v.ROOT_SHA256, "official_root_pin")
        cd, cms = v.image_components(image, checks, bundle_components=bundle, arch=arch)
        chain = v.cms_components(cms, cd, root_der, checks)
        checks["revocation"] = v.revocation(chain, (), dt.datetime.now(dt.UTC))
        v.require(checks["revocation"]["state"] != "REVOKED", "authenticated_revocation")
        for source in checks.get("metadata_sources", []):
            source["cms_authenticated"] = True
        ident, team = struct.unpack_from(">I", cd, 20)[0], struct.unpack_from(">I", cd, 48)[0]

        def string(at):
            if not at:
                return None
            value = cd[at : cd.index(b"\0", at)].decode("utf-8")
            v.require(
                bool(value) and all(ord(c) >= 32 and c not in "\t\r\n" for c in value),
                "unsupported_identity_encoding",
                True,
            )
            return value

        return dict(
            verdict="ACCEPT",
            checks=checks,
            identifier=string(ident),
            team=string(team),
            cdhash=sha(cd)[:40],
            status=0x20000001,
        )
    except v.VerificationError as e:
        return dict(verdict=e.verdict, reason=e.code, checks=checks)
    except (ValueError, TypeError, IndexError, KeyError, struct.error, UnicodeError) as e:
        return dict(verdict="REJECT", reason="malformed_input", detail=str(e), checks=checks)


def extract_entitlement_sections(slice_bytes, code_limit):
    """Extract CodeDirectory-covered __TEXT,__entitlements and __TEXT,__ents_der."""
    if len(slice_bytes) < 32 or slice_bytes[:4] != b"\xcf\xfa\xed\xfe":
        return {}
    _, _, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", slice_bytes, 0)
    pos = 32
    end_cmds = min(len(slice_bytes), 32 + sizeofcmds)
    found = {}
    for _ in range(ncmds):
        if pos + 8 > end_cmds:
            break
        cmd, cmdsize = struct.unpack_from("<II", slice_bytes, pos)
        if cmdsize < 8 or pos + cmdsize > end_cmds:
            break
        if cmd == 0x19 and cmdsize >= 72:
            seg_name = slice_bytes[pos + 8 : pos + 24].split(b"\0", 1)[0]
            if seg_name == b"__TEXT":
                nsects = struct.unpack_from("<I", slice_bytes, pos + 64)[0]
                if 72 + 80 * nsects <= cmdsize:
                    for i in range(nsects):
                        sh = pos + 72 + 80 * i
                        (
                            raw_sect,
                            raw_seg,
                            _addr,
                            sect_size,
                            sect_offset,
                            _align,
                            _reloff,
                            _nreloc,
                            sflags,
                            _r1,
                            _r2,
                            _r3,
                        ) = struct.unpack_from("<16s16s2Q8I", slice_bytes, sh)
                        sect_name = raw_sect.split(b"\0", 1)[0]
                        sect_seg = raw_seg.split(b"\0", 1)[0]
                        zerofill = (sflags & 255) in (1, 12, 18)
                        if sect_seg == b"__TEXT" and not zerofill and sect_name in (b"__entitlements", b"__ents_der"):
                            key = "sec_xml" if sect_name == b"__entitlements" else "sec_der"
                            if (
                                sect_offset >= 0
                                and sect_size > 0
                                and sect_offset + sect_size <= code_limit
                                and sect_offset + sect_size <= len(slice_bytes)
                                and 8 + sect_size <= MAX_ENTITLEMENT_WRAP_LEN
                            ):
                                raw = slice_bytes[sect_offset : sect_offset + sect_size]
                                if key != "sec_der" or raw[0] == 0x70:
                                    found[key] = dict(
                                        segment="__TEXT",
                                        section=sect_name.decode("ascii"),
                                        sect_offset=sect_offset,
                                        sect_size=sect_size,
                                        data=raw,
                                    )
        pos += cmdsize
    return found


@cache
def check_dependencies():
    actual = v.dependencies()
    for key, value in v.POLICY["dependencies"].items():
        if actual[key] != value:
            raise RuntimeError(f"Unsupported catalog {key}: expected {value}, found {actual[key]}")


def pinned_root(image, arch="x86_64"):
    """Obtain DER bytes from CMS, trusting only the independent policy pin."""
    _, cms = v.image_components(image, {}, arch=arch)
    _, certificates = v.signed_data(cms)
    roots = [cert.raw for cert in certificates if sha(cert.raw) == v.ROOT_SHA256]
    v.require(len(roots) == 1, "official_root_pin")
    return roots[0]


def fail_inventory(error):
    raise error


def prepare(root, output, arch="x86_64"):
    """Write the catalogue of the runtime at `root` for simulators of architecture `arch`."""
    policy = v.policy(arch)
    started = time.monotonic()
    root = root.resolve()
    if not os.statvfs(root).f_flag & os.ST_RDONLY:
        raise ValueError("runtime must be mounted read-only")
    output.mkdir(parents=True, exist_ok=False)
    check_dependencies()
    launchd = root / "sbin/launchd_sim"
    if launchd.resolve() != launchd or not launchd.is_file():
        raise ValueError("Missing regular launchd_sim in read-only runtime")
    root_der = pinned_root(read_regular(launchd), arch)
    rows, seen = [], set()
    pack_body = bytearray()
    blob_index = {}
    verdict_shas = []
    entitlement_spans = []

    def add_blob(raw):
        digest = sha(raw)
        if digest in blob_index:
            off, length = blob_index[digest]
        else:
            off = ENTITLEMENTS_HEADER_LEN + len(pack_body)
            length = len(raw)
            pack_body.extend(raw)
            blob_index[digest] = (off, length)
        return off, length, digest

    for directory, dirs, files in os.walk(root, onerror=fail_inventory):
        dirs.sort()
        for name in sorted(files):
            path = Path(directory) / name
            try:
                if not stat.S_ISREG(path.lstat().st_mode) or not executable(path, arch):
                    continue
                st = path.stat()
                key = (st.st_dev, st.st_ino)
                if key in seen:
                    continue
                seen.add(key)
                image = read_regular(path)
                row: dict[str, Any] = dict(
                    path=str(path.relative_to(root)), image_sha256=sha(image), file_size=len(image)
                )
                row.update(verify(image, root_der, components(path, root), arch))
                if row["verdict"] == "ACCEPT":
                    verdict_shas.append(sha(v.canonical(row)))
                    c = row["checks"]
                    sl = c["slice"]
                    code_limit = c["codedirectory"]["code_limit"]
                    blobs = c["catalog_payload"]["blobs"]
                    slice_bytes = image[sl["offset"] : sl["offset"] + sl["size"]]
                    secs = extract_entitlement_sections(slice_bytes, code_limit)

                    sources_meta = {}
                    row_spans = []
                    for slot_key, field_name, magic in (("5", "slot5", 0xFADE7171), ("7", "slot7", 0xFADE7172)):
                        if slot_key in blobs:
                            raw = base64.b64decode(blobs[slot_key])
                            if len(raw) >= 8 and struct.unpack_from(">II", raw, 0) == (magic, len(raw)):
                                off, length, digest = add_blob(raw)
                                sources_meta[field_name] = dict(offset=off, length=length, sha256=digest)
                                row_spans.append((off, length, digest))
                            else:
                                sources_meta[field_name] = None
                                row_spans.append((0, 0, "-"))
                        else:
                            sources_meta[field_name] = None
                            row_spans.append((0, 0, "-"))

                    for sec_key in ("sec_xml", "sec_der"):
                        sec = secs.get(sec_key)
                        if sec is not None:
                            off, length, digest = add_blob(sec["data"])
                            sources_meta[sec_key] = dict(
                                segment=sec["segment"],
                                section=sec["section"],
                                sect_offset=sec["sect_offset"],
                                sect_size=sec["sect_size"],
                                code_limit=code_limit,
                                offset=off,
                                length=length,
                                sha256=digest,
                            )
                            row_spans.append((off, length, digest))
                        else:
                            sources_meta[sec_key] = None
                            row_spans.append((0, 0, "-"))

                    row["entitlement_sources"] = sources_meta
                    entitlement_spans.append(row_spans)
                rows.append(row)
            except (OSError, ValueError) as e:
                raise ValueError(f"Cannot inventory {path.relative_to(root)}: {e}") from e
    accepted = {r["path"] for r in rows if r["verdict"] == "ACCEPT"}
    if "sbin/launchd_sim" not in accepted or not any(p.endswith("/SpringBoard.app/SpringBoard") for p in accepted):
        raise ValueError("Catalog validation did not accept both launchd_sim and SpringBoard")
    counts = Counter(r["verdict"] for r in rows)
    catalog: dict[str, Any] = dict(
        schema=1,
        policy=POLICY,
        guarantee="AT_LOAD",
        root_sha256=sha(root_der),
        validator_sha256=sha(Path(v.__file__).read_bytes()),
        generator_sha256=sha(Path(__file__).read_bytes()),
        dependencies=v.dependencies(),
        runtime=str(root),
        records=rows,
        inventory_errors=[],
        counts=dict(counts),
        elapsed_seconds=time.monotonic() - started,
    )
    payload = json.dumps(catalog, sort_keys=True, indent=2).encode() + b"\n"
    (output / "catalog.json").write_bytes(payload)
    catalog_sha = sha(payload)
    entitlements_bytes = ENTITLEMENTS_MAGIC + catalog_sha.encode("ascii") + b"\n" + bytes(pack_body)
    (output / "entitlements.bin").write_bytes(entitlements_bytes)
    entitlements_sha = sha(entitlements_bytes)
    # Compact, bounded server input. JSON remains the complete phase-two evidence.
    v2_lines = ["XSIM_CATALOG_V2\t" + catalog_sha + "\t" + entitlements_sha]
    policy_sha = sha(v.canonical(policy))
    accept_idx = 0
    for r in rows:
        if r["verdict"] != "ACCEPT":
            continue
        c = r["checks"]
        sl = c["slice"]
        fields: list[str] = [
            r["image_sha256"],
            sl["sha256"],
            str(r["file_size"]),
            str(sl["offset"]),
            str(sl["size"]),
            str(c["codedirectory"]["code_limit"]),
            r["cdhash"],
            r["identifier"],
            r["team"] or "-",
            verdict_shas[accept_idx],
            policy_sha,
            catalog["validator_sha256"],
        ]
        v2_fields = list(fields)
        for off, length, digest in entitlement_spans[accept_idx]:
            v2_fields.extend((str(off), str(length), digest))
        v2_lines.append("\t".join(v2_fields))
        accept_idx += 1
    (output / "server.v2.tsv").write_text("\n".join(v2_lines) + "\n")
    for p in output.iterdir():
        p.chmod(0o444)

    return dict(counts)
