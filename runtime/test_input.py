"""Tests for xsim's own touch and key library and the bridge that feeds it, which replace Apple's SimulatorHID."""

from __future__ import annotations

import plistlib
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from runtime import in_container_boot_readiness, prepare_runtime

RUNTIME = Path(__file__).resolve().parent
NM = shutil.which("llvm-nm-19") or "/usr/lib/llvm-19/bin/llvm-nm"
CLANG = shutil.which("clang-19") or "/usr/lib/llvm-19/bin/clang-19"
HAVE_LLVM = all(Path(tool).is_file() for tool in (NM, CLANG))


class ChoiceTests(unittest.TestCase):
    def test_ios_loads_ours_only_when_the_runtime_has_it(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bridges = Path(tmp)
            self.assertEqual(in_container_boot_readiness.own_libraries(bridges, "/b"), {})
            framework = bridges / "XsimInput.framework"
            framework.mkdir()
            self.assertEqual(in_container_boot_readiness.own_libraries(bridges, "/b"), {})
            (framework / "XsimInput").touch()
            self.assertEqual(
                in_container_boot_readiness.own_libraries(bridges, "/b"),
                {"SIMULATOR_HID_SYSTEM_MANAGER": "/b/XsimInput.framework"},
            )


@unittest.skipUnless(HAVE_LLVM, "requires LLVM 19")
class InputLibraryTests(unittest.TestCase):
    def test_bundle_names_the_class_that_the_library_has(self) -> None:
        for arch in ("x86_64", "arm64"):
            with self.subTest(arch=arch), tempfile.TemporaryDirectory() as tmp:
                framework = Path(tmp) / "XsimInput.framework"
                prepare_runtime.compile_input_client_bridge(framework, arch=arch)
                self.assertEqual({path.name for path in framework.iterdir()}, {"Info.plist", "XsimInput"})
                info = plistlib.loads((framework / "Info.plist").read_bytes())
                listing = subprocess.run(
                    [NM, "-g", "--defined-only", str(framework / info["CFBundleExecutable"])],
                    check=True,
                    capture_output=True,
                    text=True,
                ).stdout
                self.assertIn(f"_OBJC_CLASS_$_{info['NSPrincipalClass']}", listing)

    def run_c_test(self, name: str, *flags: str) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            program = Path(tmp) / "test"
            source = str(RUNTIME / name)
            command = [CLANG, "-fblocks", "-fno-builtin", "-Wall", "-Wextra", "-Werror", *flags]
            subprocess.run([*command, source, "-o", str(program)], check=True)
            done = subprocess.run([str(program)], capture_output=True, text=True, timeout=30, check=False)
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_bridge_speaks_the_format_of_the_registered_library(self) -> None:
        self.run_c_test("input_bridge_test.c", "-fsanitize=address,undefined", "-fno-sanitize-recover=all")

    def test_library_turns_messages_into_events(self) -> None:
        # The class at the end of the file needs a real Objective-C runtime, which this test does not use.
        self.run_c_test(
            "input_client_test.c",
            "-xobjective-c",
            "-fobjc-runtime=gcc",
            "-fno-pie",
            "-no-pie",
            "-Wl,--unresolved-symbols=ignore-all",
            "-Wl,-z,lazy",
        )


if __name__ == "__main__":
    unittest.main()
