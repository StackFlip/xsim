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

import build_adapters  # noqa: E402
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
        self.assertEqual(milestone, "xsim-wave6.29")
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
        for arch, sys_proc in (("x86_64", "x86_64"), ("arm64", "aarch64")):
            script = oci_build.render_in_container_build_script(jobs=8, arch=arch)
            self.assertIn("JOBS=8", script)
            self.assertIn("/work/build_adapters.py", script)
            self.assertIn(f"--arch {arch}", script)
            self.assertIn(f"-DCMAKE_SYSTEM_PROCESSOR={sys_proc}", script)
            self.assertNotIn("xsim-opt-o2.cmake", script)
            darling_section = script.split("[2/3]")[1]
            self.assertIn("-DCMAKE_BUILD_TYPE=Release", darling_section)
            self.assertIn("-DCOMPONENTS=cli;gui", script)
            self.assertIn("apfs-fuse", script)

        with self.assertRaises(ValueError):
            oci_build.render_in_container_build_script(jobs=4, arch="riscv64")

    def test_verify_adapter_sources_and_rejects_opaque_binaries(self) -> None:
        import hashlib
        import shutil

        manifest_sha, hashes = build_adapters.verify_adapter_sources(OCI_DIR.parent / "adapters")
        self.assertEqual(len(manifest_sha), 64)
        self.assertEqual(len(hashes), 60)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "adapters"
            for grp in ("display", "kernel", "networking"):
                (root / grp).mkdir(parents=True)
            sample = root / "kernel" / "sample.c"
            sample.write_text("int ok(void) { return 0; }\n", encoding="utf-8")
            digest = hashlib.sha256(sample.read_bytes()).hexdigest()
            manifest = root / "MANIFEST.toml"
            manifest.write_text(
                'schema_version = 1\nmilestone = "xsim-wave6.29"\n'
                f'[[files]]\npath = "kernel/sample.c"\ngroup = "kernel"\nsha256 = "{digest}"\n',
                encoding="utf-8",
            )
            self.assertEqual(build_adapters.verify_adapter_sources(root)[1], {"kernel/sample.c": digest})

            opaque = root / "display" / "opaque.macho"
            opaque.write_bytes(b"\xcf\xfa\xed\xfe" + b"\x00" * 60)
            with self.assertRaises(RuntimeError):
                build_adapters.verify_adapter_sources(root)
            opaque.unlink()

            asm = root / "kernel" / "stub.S"
            asm.write_text(".text\n", encoding="utf-8")
            with self.assertRaises(RuntimeError):
                build_adapters.verify_adapter_sources(root)
            asm.unlink()

            shutil.rmtree(root)

    def test_set_macho_platform_updates_build_version_x86_and_arm64(self) -> None:
        import struct

        for cpu in (build_adapters.MACHO_CPU_X86_64, build_adapters.MACHO_CPU_ARM64):
            with tempfile.TemporaryDirectory() as tmp:
                macho = Path(tmp) / "test.dylib"
                lc = struct.pack("<6I", 0x32, 24, 1, 0x0B0000, 0x0B0000, 0)
                hdr = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 1, len(lc), 0, 0)
                macho.write_bytes(hdr + lc + b"\x00" * 64)
                build_adapters.set_macho_platform(macho, 7, minos=0x1A0500, sdk=0x1A0500, expected_cpu=cpu)
                raw = macho.read_bytes()
                cmd, sz, plat, minos, sdk, ntools = struct.unpack_from("<6I", raw, 32)
                self.assertEqual((cmd, sz, plat, minos, sdk, ntools), (0x32, 24, 7, 0x1A0500, 0x1A0500, 0))
                with self.assertRaises(ValueError):
                    build_adapters.set_macho_platform(macho, 7, expected_cpu=cpu ^ 1)

    def test_append_empty_segment_split_info(self) -> None:
        import struct

        for cpu, align in (
            (build_adapters.MACHO_CPU_X86_64, 4096),
            (build_adapters.MACHO_CPU_ARM64, 16384),
        ):
            with tempfile.TemporaryDirectory() as tmp:
                macho = Path(tmp) / "stub.dylib"
                segname = b"__LINKEDIT".ljust(16, b"\x00")
                le_cmd = struct.pack("<2I16s4Q4I", 0x19, 72, segname, 0x4000, align, 4096, 16, 1, 1, 0, 0)
                hdr = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 1, len(le_cmd), 0, 0)
                blob = hdr + le_cmd + b"\x00" * (4096 - 32 - len(le_cmd)) + b"\x11" * 16 + b"\x22" * 5
                macho.write_bytes(blob)

                build_adapters.append_empty_segment_split_info(macho)
                updated = macho.read_bytes()
                _, _, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", updated, 0)
                self.assertEqual(ncmds, 2)
                self.assertEqual(sizeofcmds, 72 + 16)
                split_cmd, split_sz, dataoff, datasize = struct.unpack_from("<4I", updated, 32 + 72)
                self.assertEqual((split_cmd, split_sz, datasize), (0x1E, 16, 8))
                self.assertEqual(dataoff % 8, 0)
                self.assertEqual(len(updated), dataoff + 8)
                self.assertEqual(updated[dataoff:], b"\x00" * 8)
                _, _, new_vmsize, new_fileoff, new_filesize = struct.unpack_from("<16s4Q", updated, 32 + 8)
                self.assertEqual(new_filesize, (dataoff + 8) - new_fileoff)
                self.assertEqual(new_vmsize % align, 0)
                self.assertGreaterEqual(new_vmsize, new_filesize)

                with self.assertRaises(ValueError):
                    build_adapters.append_empty_segment_split_info(macho)

    def test_reexported_dylib_paths_and_arch_provenance_validation(self) -> None:
        import struct

        for cpu, arch_name in (
            (build_adapters.MACHO_CPU_X86_64, "x86_64"),
            (build_adapters.MACHO_CPU_ARM64, "arm64"),
        ):
            with tempfile.TemporaryDirectory() as tmp:
                macho = Path(tmp) / "reexp.dylib"
                target_bytes = b"/usr/lib/system/libxsim_kernel.dylib\x00"
                cmdsize = ((24 + len(target_bytes) + 7) // 8) * 8
                lc = struct.pack("<6I", 0x8000001F, cmdsize, 24, 2, 0x10000, 0x10000) + target_bytes
                lc = lc.ljust(cmdsize, b"\x00")
                hdr = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 1, len(lc), 0, 0)
                macho.write_bytes(hdr + lc)
                self.assertEqual(
                    build_adapters.reexported_dylib_paths(macho),
                    ["/usr/lib/system/libxsim_kernel.dylib"],
                )
                meta = build_adapters.inspect_built_artifact(macho, build_adapters.ARCH_SPECS[arch_name])
                self.assertEqual(meta["format"], f"macho_{arch_name}")
                self.assertEqual(meta["optimization"], "-O2")
                self.assertTrue(meta["source_built"])
                other = "arm64" if arch_name == "x86_64" else "x86_64"
                with self.assertRaises(RuntimeError):
                    build_adapters.inspect_built_artifact(macho, build_adapters.ARCH_SPECS[other])

        self.assertEqual(build_adapters.ARCH_SPECS["arm64"].metal_server_cflags, ())
        self.assertEqual(oci_build.resolve_target_platform("arm64", "linux/arm64"), "linux/arm64")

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
