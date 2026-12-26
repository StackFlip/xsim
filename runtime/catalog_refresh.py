"""All-or-nothing reuse of a locally generated catalog and its two indexes."""

import hashlib
import os
import shutil
import stat
import struct
import sys
from collections.abc import Iterator
from pathlib import Path

from runtime.common import sha256_file

RECORD = "catalog-refresh.sha256"
ARTIFACTS = ("catalog/server.v2.tsv", "catalog/entitlements.bin", "catalog/ro-hash-index.bin", "ino-index.bin")


class Inventory:
    """Include every name, even data files that might become executables.

    On refresh a file altered while preserving inode, size and timestamps will
    NOT be noticed. utimensat can restore mtime but cannot set Linux ctime.
    A privileged clock rollback or offline filesystem edits can defeat that
    check. As with preparation, the host must keep the read-only tree stable.
    """

    def __init__(self, root: Path, arch: str) -> None:
        # A rename changes the root's ctime. Remounting a Btrfs subvolume can
        # change st_dev, so compare devices within a walk, never across boots.
        info = root.stat()
        self.device = info.st_dev
        self.single_device = True
        self.header = inputs(arch)
        self.digest = hashlib.sha256(struct.pack("<Q", info.st_ino))
        self.fingerprint: bytes | None = None

    def observe(self, entry: os.DirEntry[bytes]) -> None:
        st = entry.stat(follow_symlinks=False)
        if st.st_dev != self.device:
            self.single_device = False
        self.digest.update(entry.name + b"\0")
        self.digest.update(
            IDENTITY.pack(st.st_mode, st.st_dev == self.device, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)
        )
        if stat.S_ISLNK(st.st_mode):
            self.digest.update(os.readlink(entry.path) + b"\0")


IDENTITY = struct.Struct("<I?QQqq")


def walk(root: Path, inventory: Inventory | None) -> Iterator[tuple[os.DirEntry[bytes], bytes]]:
    """Share the index walk and DirEntry stat cache when full verification is required."""
    stack = [(os.fsencode(root), b"")]
    while stack:
        directory, prefix = stack.pop()
        with os.scandir(directory) as entries:
            for entry in sorted(entries, key=lambda item: item.name) if inventory else entries:
                if inventory:
                    inventory.observe(entry)
                if entry.is_dir(follow_symlinks=False):
                    stack.append((entry.path, prefix + entry.name + b"/"))
                yield entry, prefix
        if inventory:
            # An empty name ends each directory in the canonical traversal.
            inventory.digest.update(b"\0")
    if inventory:
        inventory.fingerprint = inventory.header + inventory.digest.hexdigest().encode()


def inputs(arch: str) -> bytes:
    from xsim_catalog import signature_catalog, validator

    signature_catalog.check_dependencies()
    policy = validator.canonical((arch, validator.policy(arch), validator.dependencies()))
    generator = sha256_file(Path(signature_catalog.__file__))
    verifier = sha256_file(Path(validator.__file__))
    return f"v2 {generator} {verifier} {hashlib.sha256(policy).hexdigest()} ".encode()


def record(directory: Path, fingerprint: bytes) -> bytes:
    # Bind all outputs to these exact inputs, including the generator hash.
    seal = hashlib.sha256(fingerprint)
    for name in ARTIFACTS:
        seal.update(bytes.fromhex(sha256_file(directory / name)))
    return fingerprint + b" " + seal.hexdigest().encode() + b"\n"


def reuse(previous: Path, staged: Path, root: Path, inventory: Inventory) -> bool:
    """Check the exact bytes we will install, never a subset of an old generation."""
    try:
        receipt = previous / RECORD
        # Two hexadecimal SHA-256 digests, a space and a newline.
        expected_size = len(inventory.header) + 2 * 64 + 2
        if not stat.S_ISREG(receipt.lstat().st_mode) or receipt.stat().st_size != expected_size:
            raise ValueError("invalid refresh record")
        saved = receipt.read_bytes()
        if not saved.startswith(inventory.header):
            raise ValueError("verification inputs or record version changed")
    except (OSError, ValueError) as error:
        return fallback(error)

    # Errors reading the tree must fail preparation, even on a cache miss.
    for _ in walk(root, inventory):
        pass
    try:
        fingerprint = inventory.fingerprint
        if not inventory.single_device or fingerprint is None or not saved.startswith(fingerprint + b" "):
            raise ValueError("runtime changed or spans multiple filesystems")
        if not stat.S_ISDIR((previous / "catalog").lstat().st_mode):
            raise ValueError("invalid catalog directory")
        (staged / "catalog").mkdir()
        for name in ARTIFACTS:
            source = previous / name
            if not stat.S_ISREG(source.lstat().st_mode):
                raise ValueError(f"invalid {name}")
            shutil.copyfile(source, staged / name)
        if record(staged, fingerprint) != saved:
            raise ValueError("catalog or indexes disagree with the refresh record")
    except (OSError, ValueError) as error:
        return fallback(error)
    print("Reusing verified signature catalog and indexes.", file=sys.stderr)
    return True


def fallback(error: Exception) -> bool:
    print(f"Cannot reuse signature catalog ({error}). Verifying the entire runtime.", file=sys.stderr)
    return False


def publish(out: Path, inventory: Inventory) -> None:
    fingerprint = inventory.fingerprint
    if fingerprint is None:
        raise ValueError("Incomplete runtime inventory")
    temporary = out / (RECORD + ".tmp")
    with temporary.open("xb") as stream:
        stream.write(record(out, fingerprint))
        stream.flush()
        os.fsync(stream.fileno())
    temporary.replace(out / RECORD)
