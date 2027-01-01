"""Tests for xsim's own screen library and the server it talks to, which replace Apple's SimFramebuffer from Xcode."""

from __future__ import annotations

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from runtime import in_container_boot, prepare_runtime

RUNTIME = Path(__file__).resolve().parent
NM = shutil.which("llvm-nm-21") or "/usr/lib/llvm-21/bin/llvm-nm"
CLANG = shutil.which("clang-21") or "/usr/lib/llvm-21/bin/clang-21"
HAVE_LLVM = all(Path(tool).is_file() for tool in (NM, CLANG))

# iOS looks up all of these by name when its SimFramebufferClient loads the library, and aborts if one is missing.
NEEDED = [
    "SFBConnectionConnect",
    "SFBConnectionCopyDisplay",
    "SFBConnectionCopyDisplayByUID",
    "SFBConnectionCopyDisplays",
    "SFBConnectionCreate",
    "SFBConnectionCreateDisplay",
    "SFBConnectionGetID",
    "SFBConnectionGetTypeID",
    "SFBConnectionRemoveDisplay",
    "SFBConnectionSetDisplayConnectedHandler",
    "SFBConnectionSetDisplayDisconnectedHandler",
    "SFBConnectionSetDisplayUpdatedHandler",
    "SFBConnectionUpdateDisplay",
    "SFBDisplayCopyExtendedPropertyProtocols",
    "SFBDisplayCreateSwapchain",
    "SFBDisplayGetCanvasSize",
    "SFBDisplayGetCanvasSizeCount",
    "SFBDisplayGetConnectionID",
    "SFBDisplayGetCurrentCanvasSize",
    "SFBDisplayGetCurrentMode",
    "SFBDisplayGetDeviceSize",
    "SFBDisplayGetDisplayUID",
    "SFBDisplayGetDotPitch",
    "SFBDisplayGetExtendedProperties",
    "SFBDisplayGetFlags",
    "SFBDisplayGetID",
    "SFBDisplayGetMaskPath",
    "SFBDisplayGetMaxLayerCount",
    "SFBDisplayGetMaxSwapchainCount",
    "SFBDisplayGetMode",
    "SFBDisplayGetModeCount",
    "SFBDisplayGetName",
    "SFBDisplayGetPowerState",
    "SFBDisplayGetPreferredMode",
    "SFBDisplayGetSupportedPresentationModes",
    "SFBDisplayGetSupportedSurfaceFlags",
    "SFBDisplayGetType",
    "SFBDisplayGetTypeID",
    "SFBDisplaySetBacklightState",
    "SFBDisplaySetBrightnessFactor",
    "SFBDisplaySetCanvasSize",
    "SFBDisplaySetCurrentMode",
    "SFBDisplaySetCurrentUIOrientation",
    "SFBSwapchainAcquireSurfaceFence",
    "SFBSwapchainGetColorspace",
    "SFBSwapchainGetConnectionID",
    "SFBSwapchainGetDisplayID",
    "SFBSwapchainGetFramebufferSize",
    "SFBSwapchainGetHDRMode",
    "SFBSwapchainGetID",
    "SFBSwapchainGetMaxSurfacesPerOperation",
    "SFBSwapchainGetPixelFormat",
    "SFBSwapchainGetPresentationMode",
    "SFBSwapchainGetTypeID",
    "SFBSwapchainSwapAddSurface",
    "SFBSwapchainSwapBegin",
    "SFBSwapchainSwapCancel",
    "SFBSwapchainSwapSetCallback",
    "SFBSwapchainSwapSubmit",
]


class ScreenChoiceTests(unittest.TestCase):
    """One prepared runtime uses one pair: Apple's library with sfb-listener, or ours with screen-server."""

    def service(self, *files: str, canvas: tuple[int, int] | None = None) -> tuple[list[str], list[str]]:
        with tempfile.TemporaryDirectory() as tmp:
            bridges = Path(tmp) / "bridges"
            bridges.mkdir()
            for name in files:
                (bridges / name).touch()
            with mock.patch.object(in_container_boot, "CONTAINER_PREPARED_MOUNT", tmp):
                specs = in_container_boot.build_host_services_spec(
                    width=1170, height=2532, scale=3, refresh_centihz=6000, canvas=canvas
                )
        found = [(env, command) for name, _, _, env, command in specs if name == "sfb-listener"]
        self.assertEqual(len(found), 1)
        return found[0]

    def test_own_server_needs_nothing_from_apple(self) -> None:
        env, command = self.service("XsimScreenSim.dylib", "screen-server")
        self.assertTrue(command[0].endswith("/bridges/screen-server"))
        self.assertNotIn("--apple-library", command)
        self.assertFalse([word for word in [*env, *command] if "CoreSimulator.framework" in word])
        size = command[command.index("--width") :]
        self.assertEqual(size[:8], ["--width", "1170", "--height", "2532", "--scale", "3", "--refresh-centihz", "6000"])

    def test_server_hears_of_a_picture_larger_than_the_screen(self) -> None:
        _, command = self.service("XsimScreenSim.dylib", "screen-server", canvas=(1125, 2436))
        self.assertEqual(command[-4:], ["--canvas-width", "1125", "--canvas-height", "2436"])
        for files in ((), ("XsimScreenSim.dylib", "screen-server")):
            _, command = self.service(*files)
            self.assertNotIn("--canvas-width", command)
        _, command = self.service(canvas=(1125, 2436))  # Apple's library would refuse the option.
        self.assertNotIn("--canvas-width", command)

    def test_half_a_pair_keeps_apples_library(self) -> None:
        for files in ((), ("XsimScreenSim.dylib",), ("screen-server",)):
            _, command = self.service(*files)
            self.assertTrue(command[0].endswith("/sfb-listener"), files)
            self.assertEqual(command[3], "--runtime")
            self.assertIn("--apple-library", command)


@unittest.skipUnless(HAVE_LLVM, "requires LLVM 21")
class ScreenLibraryTests(unittest.TestCase):
    def test_library_has_every_function_ios_asks_for(self) -> None:
        for arch in ("x86_64", "arm64"):
            with self.subTest(arch=arch), tempfile.TemporaryDirectory() as tmp:
                library = Path(tmp) / "XsimScreenSim.dylib"
                prepare_runtime.compile_screen_client_bridge(library, arch=arch)
                listing = subprocess.run(
                    [NM, "-g", "--defined-only", str(library)], check=True, capture_output=True, text=True
                ).stdout
                exported = {line.split()[-1].removeprefix("_") for line in listing.splitlines() if line.strip()}
                self.assertEqual(set(NEEDED) - exported, set())
                # The guest startup code uses these three to hand over the server port.
                handover = {"_SFBSetServerPort", "_SFBGetServerPort", "xsim_screen_version"}
                self.assertEqual(handover - exported, set())

    def test_unknown_architecture_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, self.assertRaisesRegex(ValueError, "armv7"):
            prepare_runtime.compile_screen_client_bridge(Path(tmp) / "x.dylib", arch="armv7")

    def run_c_test(self, name: str, *flags: str) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            program = Path(tmp) / "test"
            source = str(RUNTIME / name)
            subprocess.run([CLANG, "-fblocks", "-fno-builtin", *flags, source, "-o", str(program)], check=True)
            done = subprocess.run([str(program)], capture_output=True, text=True, timeout=30, check=False)
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_server_answers_good_and_bad_requests(self) -> None:
        self.run_c_test(
            "screen_server_test.c", "-fsanitize=address,undefined", "-fno-sanitize-recover=all", "-Wall", "-Wextra"
        )

    def test_only_a_known_library_gets_the_server_port(self) -> None:
        # `constructor=used` keeps the load-time setup from running outside a simulator.
        self.run_c_test(
            "screen_handover_test.c",
            "-w",
            "-fno-pie",
            "-no-pie",
            "-Dconstructor=used",
            "-Wl,--unresolved-symbols=ignore-all",
            "-Wl,-z,lazy",
        )


if __name__ == "__main__":
    unittest.main()
