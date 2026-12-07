"""Offline unit tests for StackFlip XSim OCI build helpers and hygiene rules."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

OCI_DIR = Path(__file__).resolve().parent
if str(OCI_DIR) not in sys.path:
    sys.path.insert(0, str(OCI_DIR))

import build_runtime_image as oci_build  # noqa: E402

BANNED_HOST_TOKENS = (
    "/home/" + "sal",
    "/mnt/" + "DATA",
    "xsim-" + "linux",
)


class BuildRuntimeImageTests(unittest.TestCase):
    """Offline tests for OCI configuration, pins, disk checks, and hygiene."""

    def test_default_disk_floor_is_20_gib(self) -> None:
        self.assertEqual(oci_build.DEFAULT_MIN_FREE_GIB, 20)
        args = oci_build.parse_args(["--forks-dir", "/tmp/f", "--build-dir", "/tmp/b"])
        self.assertEqual(args.min_free_gib, 20)
        self.assertEqual(args.engine, "podman")

    def test_load_fork_pins_matches_eight_wave_forks(self) -> None:
        milestone, pins = oci_build.load_fork_pins()
        self.assertEqual(milestone, "xsim-wave6.27e")
        self.assertEqual(len(pins), 8)
        names = {pin.name for pin in pins}
        self.assertIn("darling", names)
        self.assertIn("darlingserver", names)
        self.assertIn("apfs-fuse", names)
        for pin in pins:
            self.assertEqual(len(pin.commit), 40)

    def test_verify_forks_rejects_missing_or_wrong_head_or_dirty_tree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "darling"
            repo.mkdir()
            subprocess.run(["git", "init", str(repo)], check=True, stdout=subprocess.DEVNULL)
            subprocess.run(
                ["git", "-C", str(repo), "config", "user.email", "test@example.com"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", str(repo), "config", "user.name", "Test"],
                check=True,
            )
            readme = repo / "README.md"
            readme.write_text("clean\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "README.md"], check=True)
            subprocess.run(
                ["git", "-C", str(repo), "-c", "commit.gpgsign=false", "commit", "-m", "init"],
                check=True,
                stdout=subprocess.DEVNULL,
            )
            head = subprocess.check_output(
                ["git", "-C", str(repo), "rev-parse", "HEAD"],
                text=True,
            ).strip()

            pin_ok = oci_build.ForkPin("darling", "x", "main", "t", head)
            resolved = oci_build.verify_forks(root, [pin_ok])
            self.assertEqual(resolved["darling"], head)

            # Wrong SHA fails
            pin_bad_sha = oci_build.ForkPin("darling", "x", "main", "t", "0" * 40)
            with self.assertRaises(RuntimeError):
                oci_build.verify_forks(root, [pin_bad_sha])

            # Dirty tree fails
            readme.write_text("dirty\n", encoding="utf-8")
            with self.assertRaises(RuntimeError):
                oci_build.verify_forks(root, [pin_ok])

            # Missing fork fails
            missing = oci_build.ForkPin("missing", "x", "main", "t", head)
            with self.assertRaises(FileNotFoundError):
                oci_build.verify_forks(root, [missing])

    def test_render_build_script_uses_expected_toolchain(self) -> None:
        script = oci_build.render_in_container_build_script(jobs=8)
        self.assertIn("JOBS=8", script)
        self.assertIn("clang-19", script)
        self.assertIn("/usr/lib/llvm-19/bin/ld64.lld", script)
        self.assertIn("-DCOMPONENTS=cli;gui", script)
        self.assertIn("apfs-fuse", script)

    def test_no_lab_paths_hardcoded_in_oci_files(self) -> None:
        for path in OCI_DIR.iterdir():
            if path.is_file() and path.suffix in {".py", ".Containerfile", ""}:
                content = path.read_text(encoding="utf-8", errors="ignore")
                for token in BANNED_HOST_TOKENS:
                    self.assertNotIn(
                        token,
                        content,
                        f"banned token {token!r} found in {path.name}",
                    )


if __name__ == "__main__":
    unittest.main()
