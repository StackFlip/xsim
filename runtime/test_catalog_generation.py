"""No real image, Apple files or installed simulator required."""

import contextlib
import io
import os
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from runtime import prepare_worker  # noqa: E402


class GenerationTests(unittest.TestCase):
    def test_unpack_mounts_the_dmg_below_tmp(self) -> None:
        # Ubuntu applies its host fusermount3 policy inside the container and rejects other mount points.
        script = prepare_worker.prep.UNPACK_SCRIPT
        self.assertIn("apfs-fuse -o ro /ios.dmg /tmp/ios-mount\n", script)
        self.assertNotIn(" /ios-mount", script)

    def test_unpack_keeps_the_cache_builder_only_where_its_directory_exists(self) -> None:
        script = prepare_worker.prep.UNPACK_SCRIPT
        copy = script[script.index("if [ -d /var/lib/xsim/sim-resources ]") :]
        names = prepare_worker.prep.DYLD_SIM_RESOURCES_FILES
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Resources/RuntimeRoot").mkdir(parents=True)
            for name in (*names, "profile.plist"):
                (root / "Resources" / name).write_text(name)
            command = f'set -eu; rr="{root}/Resources/RuntimeRoot"\n' + copy.replace("/var/lib/xsim", str(root))
            subprocess.run(["bash", "-c", command], check=True)
            self.assertFalse((root / "sim-resources").exists())
            (root / "sim-resources").mkdir()
            subprocess.run(["bash", "-c", command], check=True)
            self.assertEqual(sorted(os.listdir(root / "sim-resources")), sorted(names))
            # Other runtimes may lack the builder. That must not fail the extraction.
            (root / "Resources" / names[0]).unlink()
            subprocess.run(["bash", "-c", command], check=True)

    def test_cache_builder_needs_no_login_shell(self) -> None:
        # The image has no /bin/zsh, the default login shell of accounts other than root.
        with mock.patch.object(prepare_worker.prep, "image_host_libraries", return_value={}):
            script = prepare_worker.prep.dyld_cache_script("arm64", darling_root=Path("/unused"))
        self.assertIn(" -arch arm64 ", script)
        self.assertNotIn("darling shell", script)
        self.assertIn("darling exec /usr/libexec/darling/usr/bin/env DYLD_LIBRARY_PATH=", script)

    def test_failed_cache_build_reports_the_last_lines(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            script = "seq 1 100; echo 'ERROR: no dylibs' >&2; exit 3"
            with (
                mock.patch.object(prepare_worker, "CACHE_FREE_GIB", 1),
                mock.patch.object(prepare_worker.prep, "sysroot_arch", return_value="x86_64"),
                mock.patch.object(prepare_worker.prep, "dyld_cache_script", return_value=script),
                contextlib.redirect_stderr(io.StringIO()) as shown,
                self.assertRaisesRegex(SystemExit, "exit code 3"),
            ):
                prepare_worker.build_shared_cache(Path(tmp), Path(tmp))
            self.assertIn("ERROR: no dylibs", shown.getvalue())
            self.assertNotIn("\n42\n", shown.getvalue())

    def test_cache_build_without_output_is_refused(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(prepare_worker, "CACHE_FREE_GIB", 1),
            mock.patch.object(prepare_worker.prep, "sysroot_arch", return_value="x86_64"),
            mock.patch.object(prepare_worker.prep, "dyld_cache_script", return_value="true"),
            contextlib.redirect_stderr(io.StringIO()),
            self.assertRaisesRegex(FileNotFoundError, "dyld shared cache file"),
        ):
            prepare_worker.build_shared_cache(Path(tmp), Path(tmp))

    def test_the_loader_of_the_image_translates_the_cache(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            loader = Path(tmp) / "usr/libexec/darling/mldr"
            loader.parent.mkdir(parents=True)
            with (
                mock.patch.object(prepare_worker, "DARLING", Path(tmp)),
                mock.patch.object(prepare_worker, "TRANSLATIONS_FREE_GIB", 1),
            ):
                for code in (0, 3):
                    loader.write_text(f'#!/bin/sh\necho "$*" >"{tmp}/args"\nexit {code}\n')
                    loader.chmod(0o755)
                    refused = self.assertRaisesRegex(SystemExit, "exit code 3") if code else contextlib.nullcontext()
                    with refused:
                        prepare_worker.translate_shared_cache(Path(tmp))
                    self.assertEqual((Path(tmp) / "args").read_text(), f"--translate-arm64-shared-cache {tmp}\n")

    def test_writable_runtime_refused_before_publication(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "RuntimeRoot").mkdir()
            with self.assertRaisesRegex(ValueError, "read-only"):
                prepare_worker.generate_catalog(out)
            self.assertFalse((out / "catalog").exists())

    def test_catalog_uses_the_architecture_of_the_images_darling(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "RuntimeRoot").mkdir()
            catalog = mock.Mock()
            catalog.prepare.return_value = {"ACCEPT": 1}
            package = types.SimpleNamespace(signature_catalog=catalog)
            read_only = types.SimpleNamespace(f_flag=os.ST_RDONLY)
            with (
                mock.patch.dict(sys.modules, {"xsim_catalog": package}),
                mock.patch.object(prepare_worker.os, "statvfs", return_value=read_only),
                mock.patch.object(prepare_worker.prep, "sysroot_arch", return_value="arm64") as arch,
            ):
                dest = prepare_worker.generate_catalog(out)
            arch.assert_called_once_with(Path("/usr/libexec/darling"))
            catalog.prepare.assert_called_once_with(out / "RuntimeRoot", dest, "arm64")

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
