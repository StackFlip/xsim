"""Real catalog installation and index generation with a deterministic test verifier."""

import contextlib
import hashlib
import io
import os
import plistlib
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

from runtime import catalog_refresh as refresh
from runtime import prepare_runtime as prep
from runtime import prepare_worker as worker


def generate(root: Path, dest: Path, arch: str) -> dict[str, int]:
    dest.mkdir()
    generation = "1" * 64
    entitlements = prep.ENTITLEMENTS_MAGIC + generation.encode() + b"\n"
    (dest / "entitlements.bin").write_bytes(entitlements)
    rows = [f"XSIM_CATALOG_V2\t{generation}\t{hashlib.sha256(entitlements).hexdigest()}"]
    for path in sorted(root.rglob("*")):
        if not path.is_file() or not path.read_bytes().startswith(b"exe"):
            continue
        digest = prep.sha256_file(path)
        size = str(path.stat().st_size)
        fields = [digest, digest, size, "0", size, size, digest[:40], path.name, "-", digest, digest, digest]
        rows.append("\t".join(fields + ["0", "0", "-"] * 4))
    (dest / "server.v2.tsv").write_text("\n".join(rows) + "\n")
    return {"ACCEPT": len(rows) - 1}


class RefreshTests(unittest.TestCase):
    def setUp(self) -> None:
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.root = self.base / "tree"
        version = self.root / "System/Library/CoreServices/SystemVersion.plist"
        version.parent.mkdir(parents=True)
        version.write_bytes(plistlib.dumps({"ProductVersion": "26.5"}))
        (self.root / "sbin").mkdir()
        (self.root / "sbin/launchd_sim").write_bytes(b"exe-launchd")
        self.data = self.root / "data"
        self.data.write_bytes(b"raw")
        self.app = self.root / "app"
        self.app.write_bytes(b"exe-app")
        self.generate = mock.Mock(side_effect=generate)
        self.generator = self.base / "generator"
        self.validator = self.base / "validator"
        self.generator.write_bytes(b"generator")
        self.validator.write_bytes(b"validator")
        catalog = mock.Mock(__file__=str(self.generator), prepare=self.generate)
        validator = mock.Mock(__file__=str(self.validator), canonical=lambda value: repr(value).encode())
        validator.policy.return_value = "policy"
        validator.dependencies.return_value = "crypto"
        self.package = types.SimpleNamespace(signature_catalog=catalog, validator=validator)
        self.enterContext(mock.patch.dict(sys.modules, {"xsim_catalog": self.package}))
        self.enterContext(mock.patch.object(os, "statvfs", return_value=types.SimpleNamespace(f_flag=os.ST_RDONLY)))
        self.arch = self.enterContext(mock.patch.object(prep, "sysroot_arch", return_value="x86_64"))
        for method in ("check_disk_floor", "_build_bridges", "build_overlay"):
            self.enterContext(mock.patch.object(prep, method, return_value={}))
        self.log = self.enterContext(contextlib.redirect_stderr(io.StringIO()))
        self.old = self.prepare()
        self.generate.reset_mock()

    def prepare(self, previous: Path | None = None) -> Path:
        out = Path(tempfile.mkdtemp(dir=self.base))
        (out / "RuntimeRoot").symlink_to(self.root)
        worker.prepare(out, None, "podman", "image", "id", previous)
        return out

    def compare(self, *, hit: bool = False) -> None:
        self.generate.reset_mock()
        self.log.truncate(0)
        self.log.seek(0)
        refreshed = self.prepare(self.old)
        self.assertEqual(self.generate.call_count, int(not hit))
        self.assertIn("Reusing" if hit else "Verifying the entire runtime", self.log.getvalue())
        with mock.patch.object(refresh, "reuse", side_effect=AssertionError("install consulted record")):
            full = self.prepare()
        for name in (*refresh.ARTIFACTS, refresh.RECORD):
            self.assertEqual((refreshed / name).read_bytes(), (full / name).read_bytes(), name)
        self.old = refreshed

    def test_entire_inventory(self) -> None:
        self.compare(hit=True)
        self.data.write_bytes(b"larger")
        self.compare()
        os.utime(self.app, ns=(0, 0))
        self.compare()
        (self.root / "new-data").touch()
        self.compare()
        (self.root / "new-app").write_bytes(b"exe-new")
        self.compare()
        self.app.unlink()
        self.compare()
        original = self.data.stat()
        self.data.write_bytes(b"exe-xx")
        os.utime(self.data, ns=(original.st_atime_ns, original.st_mtime_ns))
        self.compare()
        self.compare(hit=True)

    def test_missing_truncated_wrong_version_and_inconsistent(self) -> None:
        (self.old / refresh.RECORD).unlink()
        self.compare()
        for name in (refresh.RECORD, *refresh.ARTIFACTS):
            path = self.old / name
            path.chmod(0o600)
            path.write_bytes(path.read_bytes()[:-1])
            self.compare()
        receipt = self.old / refresh.RECORD
        receipt.write_bytes(b"v1" + receipt.read_bytes()[2:])
        self.compare()
        path = self.old / "ino-index.bin"
        path.chmod(0o600)
        path.write_bytes(path.read_bytes()[:-1] + b"!")
        self.compare()

    def test_device_renumbering_and_nested_filesystem(self) -> None:
        initialize = refresh.Inventory.__init__
        observe = refresh.Inventory.observe

        def remount(inventory: refresh.Inventory, root: Path, arch: str) -> None:
            initialize(inventory, root, arch)
            inventory.device += 1

        def renumber(inventory: refresh.Inventory, entry: os.DirEntry[bytes]) -> None:
            info = entry.stat(follow_symlinks=False)
            device = inventory.device + int(entry.name == foreign)
            fields = ("st_mode", "st_ino", "st_size", "st_mtime_ns", "st_ctime_ns")
            mapped = types.SimpleNamespace(st_dev=device, **{key: getattr(info, key) for key in fields})
            proxy = mock.Mock(path=entry.path)
            proxy.name = entry.name
            proxy.stat.return_value = mapped
            observe(inventory, proxy)

        with (
            mock.patch.object(refresh.Inventory, "__init__", remount),
            mock.patch.object(refresh.Inventory, "observe", renumber),
        ):
            foreign = None
            self.compare(hit=True)
            foreign = b"data"
            self.compare()
            self.compare()  # A multi-device installation must never become a hit.
        self.compare()  # Previously foreign entry is local again.
        self.compare(hit=True)

    def test_unusable_headers_defer_inventory_until_indexing(self) -> None:
        receipt = self.old / refresh.RECORD
        saved = receipt.read_bytes()
        for bad in (None, saved[:-1], b"v1" + saved[2:], b"v2 !" + saved[4:]):
            if bad is None:
                receipt.unlink()
            else:
                receipt.write_bytes(bad)
            with mock.patch.object(refresh, "walk", wraps=refresh.walk) as walk:
                self.prepare(self.old)
                walk.assert_called_once()
                self.assertIsNotNone(walk.call_args.args[1])

    def test_inventory_errors_never_publish(self) -> None:
        for previous in (None, self.old):
            with (
                mock.patch.object(refresh.Inventory, "observe", side_effect=OSError("stat failed")),
                self.assertRaisesRegex(OSError, "stat failed"),
            ):
                self.prepare(previous)
            self.assertEqual(list(self.base.glob(f"*/{refresh.RECORD}")), [self.old / refresh.RECORD])

    def test_verification_inputs(self) -> None:
        self.generator.write_bytes(b"new generator")
        self.compare()
        self.validator.write_bytes(b"new validator")
        self.compare()
        self.package.validator.policy.return_value = "new policy"
        self.compare()
        self.package.validator.dependencies.return_value = "new crypto"
        self.compare()
        self.arch.return_value = "arm64"
        self.compare()

    def test_interrupted_before_record_rename_keeps_installed_generation(self) -> None:
        with mock.patch.object(os, "fsync", side_effect=InterruptedError), self.assertRaises(InterruptedError):
            self.prepare(self.old)
        self.assertEqual(list(self.base.glob(f"*/{refresh.RECORD}")), [self.old / refresh.RECORD])
        self.compare(hit=True)
