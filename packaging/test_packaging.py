"""Unit tests for Stage 4.4 packaging metadata, Ed25519 signing, tarball safety, and PolicyKit XML."""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import build_release
else:
    import build_release

REPO_ROOT = Path(__file__).resolve().parent.parent
PACKAGING_DIR = REPO_ROOT / "packaging"


def _write_oci_archive(path: Path, config_digest: str, diff_ids: list[str], media_types: list[str]) -> None:
    manifest_digest = "sha256:" + "a" * 64
    documents = {
        "index.json": {"manifests": [{"digest": manifest_digest}]},
        "blobs/" + manifest_digest.replace(":", "/"): {
            "config": {"digest": config_digest},
            "layers": [{"mediaType": media_type} for media_type in media_types],
        },
        "blobs/" + config_digest.replace(":", "/"): {"rootfs": {"diff_ids": diff_ids}},
    }
    with tarfile.open(path, "w") as archive:
        for name, document in documents.items():
            data = json.dumps(document).encode("utf-8")
            member = tarfile.TarInfo(name)
            member.size = len(data)
            archive.addfile(member, io.BytesIO(data))


class PackagingTests(unittest.TestCase):
    def test_workspace_version_required_before_packaging(self) -> None:
        for command in (
            build_release.cmd_package_host,
            build_release.cmd_package_deb,
            build_release.cmd_build_manifest,
        ):
            with self.subTest(command=command.__name__), self.assertRaisesRegex(ValueError, "workspace version"):
                command(argparse.Namespace(version="wrong"))

    def test_oci_export_defaults_to_gzip(self) -> None:
        self._check_oci_export("gzip", [])

    def test_oci_export_zstd(self) -> None:
        self._check_oci_export("zstd", ["--compression", "zstd"])

    def _check_oci_export(self, compression: str, flags: list[str]) -> None:
        pin = tomllib.loads(build_release.OCI_TOML_PATH.read_text(encoding="utf-8"))
        tag = pin["local_tag"]
        config_digest = "sha256:" + pin["image_id"]
        diff_ids = ["sha256:" + char * 64 for char in "bc"]
        inspected = json.dumps([{"Id": config_digest, "Digest": pin["digest"]}])
        parser = build_release._build_parser()
        with tempfile.TemporaryDirectory() as tmp:
            args = parser.parse_args(["export-oci", "--out-dir", tmp, "--load-docker", *flags])
            self.assertEqual(args.compression, compression)
            archive = Path(tmp).resolve() / f"xsim-runtime-{pin['tag']}-oci.tar"
            media_types = [f"application/vnd.oci.image.layer.v1.tar+{compression}"] * len(diff_ids)
            inspect = ["podman", "image", "inspect", tag]
            export = ["podman", "save", "--format", "oci-archive", "-o", str(archive), tag]
            if compression == "zstd":
                dest = f"oci-archive:{archive}:{tag}"
                export = ["podman", "push", "--compression-format", "zstd", "--force-compression", tag, dest]

            def run(cmd: list[str]) -> subprocess.CompletedProcess[str]:
                if cmd == inspect:
                    return subprocess.CompletedProcess(cmd, 0, stdout=inspected)
                self.assertEqual(cmd, export)
                _write_oci_archive(archive, config_digest, diff_ids, media_types)
                return subprocess.CompletedProcess(cmd, 0, stdout="")

            with (
                patch.object(build_release, "run_checked", side_effect=run),
                patch.object(build_release, "_load_podman_image_into_docker", return_value=config_digest) as load,
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(build_release.cmd_export_oci(args), 0)
            load.assert_called_once_with(tag, diff_ids)
            identity = build_release._read_oci_archive_config_digest_and_layers(archive)
            self.assertEqual(identity, (config_digest, diff_ids))
            receipt = json.loads((Path(tmp) / "oci-export.json").read_text(encoding="utf-8"))
            self.assertEqual(receipt["compression"], compression)
            self.assertEqual(receipt["layer_media_types"], media_types)
            self.assertEqual(receipt["rootfs_diff_ids"], diff_ids)

    def test_oci_export_rejects_unknown_compression(self) -> None:
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exc:
            build_release._build_parser().parse_args(["export-oci", "--out-dir", ".", "--compression", "xz"])
        self.assertEqual(exc.exception.code, 2)

    def test_deterministic_tarball_and_unsafe_member_rejection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src_a = root / "a.txt"
            src_b = root / "b.txt"
            src_a.write_text("alpha\n", encoding="utf-8")
            src_b.write_text("beta\n", encoding="utf-8")

            entries = [("bin/b", src_b, 0o755), ("share/a", src_a, 0o644)]
            tar_1 = root / "one.tar.gz"
            tar_2 = root / "two.tar.gz"
            build_release._write_deterministic_tar_gz(entries, tar_1)
            build_release._write_deterministic_tar_gz(entries, tar_2)
            self.assertEqual(tar_1.read_bytes(), tar_2.read_bytes())
            members = build_release.inspect_tarball_safety(tar_1)
            self.assertEqual(members, ["bin/b", "share/a"])

            bad_trav = root / "bad_trav.tar"
            with tarfile.open(bad_trav, "w") as tf:
                ti = tarfile.TarInfo("../escape")
                ti.size = 1
                tf.addfile(ti, io.BytesIO(b"x"))
            with self.assertRaises(RuntimeError):
                build_release.inspect_tarball_safety(bad_trav)

            bad_sym = root / "bad_sym.tar"
            with tarfile.open(bad_sym, "w") as tf:
                ti = tarfile.TarInfo("bin/link")
                ti.type = tarfile.SYMTYPE
                ti.linkname = "/etc/passwd"
                tf.addfile(ti)
            with self.assertRaises(RuntimeError):
                build_release.inspect_tarball_safety(bad_sym)

    def test_ldd_allowlist_and_elf_checks(self) -> None:
        ok_ldd = """
            linux-vdso.so.1 (0x00007fff)
            libgcc_s.so.1 => /lib/x86_64-linux-gnu/libgcc_s.so.1 (0x00007f01)
            libm.so.6 => /lib/x86_64-linux-gnu/libm.so.6 (0x00007f02)
            libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f03)
            /lib64/ld-linux-x86-64.so.2 (0x00007f04)
        """
        libs = build_release.parse_ldd_libs(ok_ldd)
        self.assertIn("libc.so.6", libs)
        disallowed = [
            name for name in libs if not any(name.startswith(pref) for pref in build_release.ALLOWED_LDD_PREFIXES)
        ]
        self.assertEqual(disallowed, [])

        bad_ldd = ok_ldd + "\n\tlibvulkan.so.1 => /lib/x86_64-linux-gnu/libvulkan.so.1 (0x00007f05)\n"
        bad_libs = build_release.parse_ldd_libs(bad_ldd)
        bad_disallowed = [
            name for name in bad_libs if not any(name.startswith(pref) for pref in build_release.ALLOWED_LDD_PREFIXES)
        ]
        self.assertEqual(bad_disallowed, ["libvulkan.so.1"])

        bin_self = Path("/bin/sh")
        if bin_self.is_file():
            build_release.verify_elf_x86_64(bin_self)

    def test_apple_url_and_placeholder_sha_rejection(self) -> None:
        build_release.validate_url_not_apple("https://releases.stackflip.dev/xsim/xsim-0.1.0.tar.gz")
        build_release.validate_url_not_apple("http://127.0.0.1:8080/xsim.tar.gz")
        for bad_url in (
            "https://example.com/iOS_Simulator.dmg",
            "https://example.com/Xcode.xip?token=abc#frag",
            "http://example.com/non-loopback.tar.gz",
        ):
            with self.assertRaises(ValueError):
                build_release.validate_url_not_apple(bad_url)

        with self.assertRaises(ValueError):
            build_release.validate_digest_and_size("0" * 64, 1024, "placeholder")
        with self.assertRaises(ValueError):
            build_release.validate_digest_and_size("a" * 64, 1, "tiny")
        build_release.validate_digest_and_size("a" * 64, 4096, "valid")

    def test_openssl_ed25519_sign_verify_and_tamper_detection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            keys = root / "keys"
            ns = build_release._build_parser().parse_args(["keygen", "--out-dir", str(keys)])
            self.assertEqual(build_release.cmd_keygen(ns), 0)
            priv = keys / "release.key"
            pub = keys / "release.pub.pem"
            self.assertEqual(os.stat(priv).st_mode & 0o777, 0o600)

            payload = root / "manifest.json"
            payload.write_text(json.dumps({"hello": "xsim"}) + "\n", encoding="utf-8")
            sig = root / "manifest.json.sig"
            build_release._sign_ed25519(payload, priv, sig)
            build_release._verify_ed25519(payload, pub, sig)

            signature = sig.read_text()
            sig.write_text("!" + signature)
            with self.assertRaises(ValueError):
                build_release._verify_ed25519(payload, pub, sig)
            sig.write_text(signature)
            payload.write_text(json.dumps({"hello": "tampered"}) + "\n", encoding="utf-8")
            with self.assertRaises(RuntimeError):
                build_release._verify_ed25519(payload, pub, sig)

    def test_distro_templates_polkit_xml_and_zero_lab_tokens(self) -> None:
        deb_ctl = (PACKAGING_DIR / "debian/control.in").read_text(encoding="utf-8")
        self.assertIn("podman | docker.io", deb_ctl)
        rpm_spec = (PACKAGING_DIR / "rpm/xsim.spec.in").read_text(encoding="utf-8")
        self.assertIn("(podman or docker-ce or moby-engine)", rpm_spec)
        pkgbuild = (PACKAGING_DIR / "arch/PKGBUILD.in").read_text(encoding="utf-8")
        self.assertIn("podman:", pkgbuild)
        self.assertIn("(MIT OR Apache-2.0) AND (LGPL-3.0-or-later OR GPL-2.0-or-later)", rpm_spec)
        self.assertIn("%license /usr/share/licenses/%{name}/*", rpm_spec)
        self.assertIn("'LGPL-3.0-or-later' 'GPL-2.0-or-later'", pkgbuild)
        for template in (pkgbuild, rpm_spec):
            for binary in build_release.HOST_BINARIES:
                self.assertIn(f"bin/{binary}", template)
            self.assertIn("share/xsim/packaging/polkit/dev.stackflip.xsim.policy", template)
            self.assertIn("share/xsim/licenses/*", template)

        policy_xml = (PACKAGING_DIR / "polkit/dev.stackflip.xsim.policy").read_text(encoding="utf-8")
        root = ET.fromstring(policy_xml)
        action = root.find("./action")
        self.assertIsNotNone(action)
        assert action is not None
        self.assertEqual(action.attrib.get("id"), "dev.stackflip.xsim.install-engine")
        allow_active = action.find("./defaults/allow_active")
        self.assertIsNotNone(allow_active)
        assert allow_active is not None
        self.assertEqual(allow_active.text, "auth_admin_keep")

        banned = re.compile("/home/" + "sal|/mnt/" + "DATA|xsim-" + "linux")
        for p in sorted(PACKAGING_DIR.rglob("*")):
            if p.is_file() and "__pycache__" not in p.parts:
                self.assertIsNone(banned.search(p.read_text(encoding="utf-8", errors="ignore")), msg=str(p))


class ReleaseVerificationTests(unittest.TestCase):
    """Sign inconsistent releases to exercise checks beyond signature verification."""

    @classmethod
    def setUpClass(cls) -> None:
        # Build both real packages once, including the native preparation helper.
        root = Path(cls.enterClassContext(tempfile.TemporaryDirectory())).resolve()
        cls.packages = root / "packages"
        for binary in build_release.HOST_BINARIES:
            shutil.copy2("/bin/true", root / binary)
        args = argparse.Namespace(version=build_release._workspace_version(), target_dir=root, out_dir=cls.packages)
        with contextlib.redirect_stdout(io.StringIO()):
            build_release.cmd_package_host(args)
            build_release.cmd_package_deb(args)

    def setUp(self) -> None:
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.dist = self.root / "dist"
        self.secret = self.root / "release.key"
        self.version = build_release._workspace_version()
        self.manifest = self.dist / "xsim-release-manifest.json"
        self.sums = self.dist / "SHA256SUMS"
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        build_release.cmd_keygen(argparse.Namespace(out_dir=self.root, force=False))
        # Some tests rewrite or delete packages. Give each a private copy, never a hard link.
        shutil.copytree(self.packages, self.dist)
        pins = tomllib.loads(build_release.FORKS_TOML_PATH.read_text())
        oci = tomllib.loads(build_release.OCI_TOML_PATH.read_text())
        self.files = build_release._release_files(self.dist, self.version, pins["milestone"], oci["tag"])
        self.files.oci.write_bytes(b"oci archive")
        self.files.gpl.write_bytes(b"source archive")
        self.files.gpl_manifest.write_text(
            json.dumps(
                {
                    "milestone": pins["milestone"],
                    "archive_filename": self.files.gpl.name,
                    "sha256": build_release.sha256_file(self.files.gpl),
                    "bytes": self.files.gpl.stat().st_size,
                    "fork_count": len(pins["forks"]),
                    "forks": pins["forks"],
                }
            )
        )
        self.build()

    def build(self) -> None:
        build_release.cmd_build_manifest(
            argparse.Namespace(
                version=self.version, dist_dir=self.dist, secret_key=self.secret, release_base_url="https://example.org"
            )
        )

    def verify(self) -> int:
        return build_release.cmd_verify_release(
            argparse.Namespace(dist_dir=self.dist, public_key=self.root / "release.pub.pem")
        )

    def sign_sums(self, contents: str) -> None:
        self.sums.write_text(contents)
        build_release._sign_ed25519(self.sums, self.secret, self.dist / "SHA256SUMS.sig")

    def sign_manifest(self, document: dict) -> None:
        self.manifest.write_text(json.dumps(document))
        build_release._sign_ed25519(self.manifest, self.secret, self.dist / "xsim-release-manifest.json.sig")
        self.sign_sums("".join(f"{build_release.sha256_file(p)}  {p.name}\n" for p in (*self.files, self.manifest)))

    def test_manifest_hashes_each_artifact_once_and_verification_reads_again(self) -> None:
        with patch.object(build_release, "sha256_file", wraps=build_release.sha256_file) as digest:
            self.build()
        self.assertCountEqual([call.args[0] for call in digest.call_args_list], [*self.files, self.manifest])
        self.files.oci.write_bytes(b"tampered after signing")
        with self.assertRaisesRegex(RuntimeError, "SHA256SUMS mismatch"):
            self.verify()

    def test_verified_receipt_and_both_sets_of_binaries(self) -> None:
        with (
            contextlib.redirect_stdout(io.StringIO()) as output,
            patch.object(build_release, "verify_ldd_allowlist", wraps=build_release.verify_ldd_allowlist) as ldd,
        ):
            self.assertEqual(self.verify(), 0)
        receipt = json.loads(output.getvalue())
        self.assertTrue(receipt["verified"])
        self.assertEqual(receipt["version"], self.version)
        if (REPO_ROOT / ".git").exists():
            self.assertEqual(receipt["git_commit"], _git(REPO_ROOT, "rev-parse", "HEAD"))
        with patch.object(build_release, "REPO_ROOT", self.root):
            self.assertIsNone(build_release._git_commit())
        self.assertEqual(ldd.call_count, 2 * len(build_release.HOST_BINARIES))
        for prefix in ("host/bin", "deb/usr/bin"):
            for name in build_release.HOST_BINARIES:
                self.assertTrue(
                    any(call.args[0].as_posix().endswith(f"/{prefix}/{name}") for call in ldd.call_args_list)
                )

    def test_signed_deb_must_contain_valid_binaries_and_dependencies(self) -> None:
        stage = self.root / "repack"
        build_release.run_checked(["dpkg-deb", "-R", str(self.files.deb), str(stage)])
        (stage / "usr/bin/xsim").write_bytes(b"invalid")
        build_release.run_checked(["dpkg-deb", "--build", str(stage), str(self.files.deb)])
        self.build()
        with self.assertRaisesRegex(RuntimeError, "not a valid ELF"):
            self.verify()
        control = stage / "DEBIAN/control"
        control.write_text(control.read_text().replace("docker.io", "docker.io-fake"))
        build_release.run_checked(["dpkg-deb", "--build", str(stage), str(self.files.deb)])
        self.build()
        with self.assertRaisesRegex(RuntimeError, "Depends"):
            self.verify()

    def test_signed_empty_incomplete_and_duplicate_checksums(self) -> None:
        lines = self.sums.read_text().splitlines(keepends=True)
        self.assertEqual(len(lines), 6)
        for missing in lines:
            with self.subTest(missing=missing), self.assertRaisesRegex(RuntimeError, "missing required"):
                self.sign_sums("".join(line for line in lines if line != missing))
                self.verify()
        self.sums.write_bytes(b"")
        with self.assertRaisesRegex(RuntimeError, "missing required"):
            build_release._verify_sums(self.sums, self.files)
        self.sign_sums(" \n")
        with self.assertRaisesRegex(RuntimeError, "missing required"):
            self.verify()
        self.sign_sums("".join(lines + lines[:1]))
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.verify()

    def test_checksums_reject_traversal_and_symlink_escape(self) -> None:
        valid = self.sums.read_text()
        (self.dist / "escape").symlink_to(self.secret)
        for name in ("../release.key", "sub/file", r"sub\file", "a..b", str(self.secret), "escape"):
            self.sign_sums(valid + f"{build_release.sha256_file(self.secret)}  {name}\n")
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "unsafe SHA256SUMS"):
                self.verify()

    def test_workspace_version_and_all_oci_pins(self) -> None:
        doc = json.loads(self.manifest.read_text())
        doc["version"] = "different"
        self.sign_manifest(doc)
        with self.assertRaisesRegex(ValueError, "workspace version"):
            self.verify()
        doc["version"] = self.version
        for key in ("repository", "tag", "local_tag", "platform", "pinned_ref", "digest", "image_id"):
            self.sign_manifest({**doc, "oci": {**doc["oci"], key: "wrong"}})
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, f"OCI {key}"):
                self.verify()

    def test_signed_assets_must_match_verified_files(self) -> None:
        original = self.manifest.read_text()
        for path in ("deb", "oci.archive", "gpl_source", "gpl_source.manifest", "assets.linux-x86_64"):
            for key, value in (("sha256", "a" * 64), ("bytes", 2), ("filename", "../other")):
                doc = json.loads(original)
                asset = doc
                for field in path.split("."):
                    asset = asset[field]
                asset[key] = value
                self.sign_manifest(doc)
                with self.subTest(path=path, key=key), self.assertRaisesRegex(RuntimeError, "filename/digest/size"):
                    self.verify()

    def test_tampered_or_missing_files(self) -> None:
        for path in self.files:
            original = path.read_bytes()
            path.write_bytes(original + b"changed")
            with self.subTest(path=path), self.assertRaisesRegex(RuntimeError, "SHA256SUMS mismatch"):
                self.verify()
            path.unlink()
            with self.subTest(path=path), self.assertRaisesRegex(RuntimeError, "missing file"):
                self.verify()
            path.write_bytes(original)

    def test_release_manifest_forks_must_also_match(self) -> None:
        doc = json.loads(self.manifest.read_text())
        doc["gpl_source"]["forks"][0]["commit"] = "f" * 40
        self.sign_manifest(doc)
        with self.assertRaisesRegex(RuntimeError, "fork pin mismatch"):
            self.verify()

    def test_source_manifest_must_match_archive_and_pins(self) -> None:
        original = self.files.gpl_manifest.read_text()
        for key, value in (
            ("sha256", "a" * 64),
            ("bytes", 2),
            ("milestone", "other"),
            ("archive_filename", "other"),
            ("fork_count", 7),
        ):
            self.files.gpl_manifest.write_text(json.dumps({**json.loads(original), key: value}))
            self.build()
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, "mismatch"):
                self.verify()
        for field in ("name", "repo", "commit", "license", "duplicate"):
            source = json.loads(original)
            if field == "duplicate":
                source["forks"][-1] = source["forks"][0]
            else:
                source["forks"][-1][field] = "different"
            self.files.gpl_manifest.write_text(json.dumps(source))
            self.build()
            with self.subTest(field=field), self.assertRaisesRegex(RuntimeError, "fork pin mismatch"):
                self.verify()

    def test_install_templates_against_tarball(self) -> None:
        src = self.root / "src"
        with tarfile.open(self.files.host) as tf:
            tf.extractall(src, filter="data")
        spec = (PACKAGING_DIR / "rpm/xsim.spec.in").read_text()
        install = spec.split("%install")[1].split("%files")[0]
        rpm = install.replace("%{buildroot}", '"$pkgdir"').replace("%{name}", "xsim")
        arch = "source share/xsim/packaging/arch/PKGBUILD.in && package"
        for distro, script in (("arch", arch), ("rpm", rpm)):
            dest = self.root / distro
            env = dict(os.environ, srcdir=str(src), pkgdir=str(dest))
            subprocess.run(["bash", "-eu", "-c", script], cwd=src, env=env, check=True)
            for binary in build_release.HOST_BINARIES:
                self.assertTrue((dest / "usr/bin" / binary).is_file())
            shared = dest / "usr/share/xsim"
            self.assertTrue(os.access(shared / "iokit-power-bridge", os.X_OK))
            self.assertTrue((shared / "adapters/kernel/sim_kernel_init.c").is_file())
            subprocess.run(
                ["python3", "-I", "-B", str(shared / "runtime/prepare_runtime.py"), "--help"],
                cwd=dest,
                check=True,
                capture_output=True,
            )
            policy = dest / "usr/share/polkit-1/actions/dev.stackflip.xsim.policy"
            self.assertTrue(policy.is_file())
            for license_file in (src / "share/xsim/licenses").iterdir():
                self.assertEqual(
                    (dest / "usr/share/licenses/xsim" / license_file.name).read_bytes(), license_file.read_bytes()
                )


def _git(repo: Path, *args: str) -> str:
    return build_release.run_checked(
        [
            "git",
            "-C",
            str(repo),
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            *args,
        ]
    ).stdout.strip()


def _test_repo(root: Path, files: tuple[str, ...], submodule: str | None = None) -> str:
    root.mkdir(parents=True)
    _git(root, "init", "-q")
    for name in files:
        file = root / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text("committed")
    _git(root, "add", ".")
    if submodule:
        commit = _test_repo(root / submodule, ("source.c",))
        (root / ".gitmodules").write_text(f'[submodule "lib"]\n path = {submodule}\n url = ../lib\n')
        _git(root, "add", ".gitmodules")
        _git(root, "update-index", "--add", "--cacheinfo", f"160000,{commit},{submodule}")
    _git(root, "commit", "-qm", "Test snapshot")
    return _git(root, "rev-parse", "HEAD")


class SourceArchiveTests(unittest.TestCase):
    def setUp(self) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.repo = root / "workspace"
        self.dist = root / "dist"
        self.forks = root / "forks"
        self.paths = ("adapters/example.c", "oci/build.py", "crates/xsim-gpud/src/lib.rs", "Cargo.toml", "Cargo.lock")
        _test_repo(self.repo, self.paths)
        self.enterContext(patch.object(build_release, "REPO_ROOT", self.repo))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.args = argparse.Namespace(forks_dir=self.forks, out_dir=self.dist)

    def test_rejects_dirty_tracked_and_untracked_recipes(self) -> None:
        for name in self.paths[:2]:
            path = self.repo / name
            for dirty in (path, path.with_suffix(".extra")):
                dirty.write_text("local change")
                with self.subTest(path=dirty), self.assertRaisesRegex(RuntimeError, "dirty working tree"):
                    build_release.cmd_package_gpl_source(self.args)
                if dirty == path:
                    path.write_text("committed")
                else:
                    dirty.unlink()

    def test_committed_inputs_and_only_lzfse_submodule(self) -> None:
        pins = self.repo / "forks.toml"
        data = 'milestone = "test"\n'
        for name, submodule in (("darling", "upstream/lib"), ("apfs-fuse", "3rdparty/lzfse")):
            head = _test_repo(self.forks / name, ("fork.c",), submodule)
            data += (
                f'[[forks]]\nname = "{name}"\ncommit = "{head}"\nrepo = "test"\n'
                'upstream = "test"\ntag = "test"\nbranch = "test"\nlicense = "GPL-3.0"\n'
            )
        pins.write_text(data)
        self.enterContext(patch.object(build_release, "FORKS_TOML_PATH", pins))
        for name in self.paths[2:]:
            (self.repo / name).write_text("uncommitted")
        (self.repo / "crates/xsim-gpud/untracked").write_text("private")
        self.assertEqual(build_release.cmd_package_gpl_source(self.args), 0)
        manifest = json.loads((self.dist / "gpl-source-manifest.json").read_text())
        darling, apfs = manifest["forks"]
        self.assertEqual(
            darling["submodules"], {"upstream/lib": _git(self.forks / "darling/upstream/lib", "rev-parse", "HEAD")}
        )
        compressed = self.dist / manifest["archive_filename"]
        unpacked = subprocess.check_output(["zstd", "-dc", str(compressed)])
        with tarfile.open(fileobj=io.BytesIO(unpacked)) as archive:
            names = archive.getnames()
            self.assertIn(darling["archive_prefix"] + "/.gitmodules", names)
            self.assertNotIn(darling["archive_prefix"] + "/upstream/lib/source.c", names)
            self.assertIn(apfs["archive_prefix"] + "/3rdparty/lzfse/source.c", names)
            self.assertNotIn("xsim-gpl-source-test/crates/xsim-gpud/untracked", names)
            for name in self.paths:
                member = archive.extractfile(f"xsim-gpl-source-test/{name}")
                assert member is not None
                self.assertEqual(member.read(), b"committed")
        (self.forks / "apfs-fuse/3rdparty/lzfse/source.c").write_text("dirty")
        with self.assertRaisesRegex(RuntimeError, "dirty working tree"):
            build_release.cmd_package_gpl_source(self.args)


if __name__ == "__main__":
    unittest.main()
