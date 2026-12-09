"""Unit tests for Stage 4.4 packaging metadata, Ed25519 signing, tarball safety, and PolicyKit XML."""

from __future__ import annotations

import io
import json
import os
import re
import tarfile
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

import build_release

REPO_ROOT = Path(__file__).resolve().parent.parent
PACKAGING_DIR = REPO_ROOT / "packaging"


class PackagingTests(unittest.TestCase):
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
            name
            for name in bad_libs
            if not any(name.startswith(pref) for pref in build_release.ALLOWED_LDD_PREFIXES)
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


if __name__ == "__main__":
    unittest.main()
