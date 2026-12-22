"""No real image, Apple files or installed simulator required."""

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from runtime import prepare_worker  # noqa: E402


class GenerationTests(unittest.TestCase):
    def test_unpack_mounts_the_dmg_below_tmp(self) -> None:
        # Ubuntu applies its host fusermount3 policy inside the container and rejects other mount points.
        script = prepare_worker.prep.UNPACK_SCRIPT
        self.assertIn("apfs-fuse -o ro /ios.dmg /tmp/ios-mount\n", script)
        self.assertNotIn(" /ios-mount", script)

    def test_writable_runtime_refused_before_publication(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "RuntimeRoot").mkdir()
            with self.assertRaisesRegex(ValueError, "read-only"):
                prepare_worker.generate_catalog(out)
            self.assertFalse((out / "catalog").exists())

    def test_missing_explicit_catalog_never_falls_back(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            missing = out / "missing"
            with self.assertRaisesRegex(FileNotFoundError, "server.v2.tsv"):
                prepare_worker.prepare(out, missing, "podman", "image", "id")
            self.assertFalse((out / "catalog").exists())

    def test_rejects_malformed_or_unpinned_signatures(self) -> None:
        # The OCI package uses the distro Python binding, independent of the uv test environment.
        check = Path(__file__).resolve().parents[1] / "xsim_catalog"
        self.assertTrue((check / "signature_catalog.py").is_file())
        python = Path("/usr/bin/python3")
        if (
            not python.exists()
            or subprocess.run([python, "-I", "-B", "-c", "import cryptography"], capture_output=True).returncode
        ):
            self.skipTest("system python3-cryptography unavailable")
        subprocess.run(
            [
                python,
                "-I",
                "-B",
                "-c",
                """
import sys
sys.path.insert(0,sys.argv[1])
from xsim_catalog import signature_catalog as c
for data in (b"", b"invalid signer"):
    try:
        assert c.verify(data,b"untrusted")["verdict"] != "ACCEPT"
    except RuntimeError as error:
        assert str(error).startswith("Unsupported catalog ")
    try:
        c.pinned_root(data)
    except c.v.VerificationError:
        pass
    else:
        raise AssertionError("invalid root accepted")
""",
                os.fspath(check.parent),
            ],
            check=True,
        )
