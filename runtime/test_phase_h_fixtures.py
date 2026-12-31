# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline Phase H fixture and freestanding Mach-O checks."""

import hashlib
import plistlib
import shutil
import struct
import subprocess
import tempfile
import unittest
from pathlib import Path

from runtime.phase_h_fixtures import APP_ID, build_native_phone_fixtures, write_fixtures
from runtime.phase_h_net_bridge import SOURCE, compile_net_proxy_bridge
from runtime.xctest_runner import parse_xctestrun


def dependencies(binary: bytes) -> list[str]:
    """Read dylib load commands directly, excluding the image's own LC_ID_DYLIB."""
    count = struct.unpack_from("<I", binary, 16)[0]
    offset = 32
    libraries = []
    for _ in range(count):
        cmd, size = struct.unpack_from("<II", binary, offset)
        if cmd in (0xC, 0x80000018, 0x8000001F, 0x20, 0x80000023):
            start = offset + struct.unpack_from("<I", binary, offset + 8)[0]
            libraries.append(binary[start : offset + size].split(b"\0", 1)[0].decode())
        offset += size
    return libraries


class PhaseHFixturesTests(unittest.TestCase):
    def test_fullscreen_phone_and_probe(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            fixtures = write_fixtures(out)
            info = plistlib.loads((fixtures.app / "Info.plist").read_bytes())
            self.assertEqual(info["UILaunchScreen"], {})
            self.assertEqual(info["UIDeviceFamily"], [1])
            self.assertEqual(info["CFBundleIdentifier"], APP_ID)
            self.assertEqual(info["CFBundleExecutable"], "NativePhoneApp")
            source = (out / "NativePhoneApp.m").read_text()
            for term in (
                "[UIScreen mainScreen]",
                "screen.bounds",
                "screen.nativeScale",
                "screenBounds",
                "Increment",
                "incBtn",
                "Count: 0",
                "countLabel",
                "InputField",
                "inputField",
                "echoLabel",
                "FetchNet",
                "XSIM_NET_PROBE_URL",
                "-net-url",
                "NSURLSession.sharedSession",
                "dataTaskWithURL:",
                "netResult",
                "NET status=%@ body=%@",
                "NSTemporaryDirectory()",
                "net-probe-result.json",
                "NSDataWritingAtomic",
            ):
                self.assertIn(term, source)
            self.assertNotIn("390x844", source)

    def test_plan_resolves_in_guest_runner(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            fixtures = write_fixtures(out)
            info = plistlib.loads((fixtures.tests / "Info.plist").read_bytes())
            self.assertEqual(info["CFBundlePackageType"], "BNDL")
            self.assertEqual(info["CFBundleExecutable"], "NativePhoneUITests")
            self.assertNotIn(tmp.encode(), fixtures.xctestrun.read_bytes())
            version, (target,) = parse_xctestrun(fixtures.xctestrun, guest=True)
            self.assertEqual(version, 1)
            self.assertEqual(target.framework, "xcuitest")
            self.assertEqual(target.test_bundle_path, fixtures.tests)
            self.assertEqual(target.ui_target_app_path, fixtures.app)
            self.assertEqual(target.env_vars["XSIM_UI_TARGET_BUNDLE_ID"], APP_ID)
            source = (out / "NativePhoneUITests.m").read_text()
            for term in (
                "XCTestCase",
                APP_ID,
                "[app launch]",
                "390x844",
                "scale=3.0",
                'buttons[@"Increment"] tap',
                "Count: 1",
                'textFields[@"InputField"]',
                '[input typeText:@"phase-h-native"]',
                "echoLabel",
            ):
                self.assertIn(term, source)

    def test_invalid_build_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            with self.assertRaises(FileNotFoundError):
                build_native_phone_fixtures(out / "missing.sdk", out)
            with self.assertRaises(ValueError):
                compile_net_proxy_bridge(out / "unsupported.dylib", arch="unknown")
            self.assertEqual(list(out.iterdir()), [])

    def test_daemon_exclusions_and_inactive_fast_path(self) -> None:
        # Run the real constructor and eligibility predicates on Linux. Stub
        # dyld lookup and count socket calls without loading any frameworks.
        harness = r"""
#define dlsym test_lookup
#define socket test_socket
#define getprogname test_name
#include "net_proxy_sim.c"
static unsigned lookups, sockets;
static const char *name = "SpringBoard";
const char *test_name(void) { return name; }
void *test_lookup(void *handle, const char *symbol) { lookups++; return NULL; }
int test_socket(int domain, int type, int proto) { sockets++; return -1; }
void *_NSConcreteStackBlock[32];
int *__error(void) { static int error; return &error; }
void *dispatch_queue_create(const char *label, void *attr) { return NULL; }
void dispatch_async(void *target, void (^block)(void)) { __builtin_trap(); }
int main(void) {
    const char *daemons[] = {
        "launchd_sim", "SpringBoard", "backboardd", "runningboardd", "lsd", "installd",
        "containermanagerd", "cfprefsd", "notifyd", "trustd", "securityd", "PosterBoard",
        "iconservicesagent", "xsim-appctl", "CoreSimulator-Bridge"
    };
    for (size_t i = 0; i < sizeof(daemons) / sizeof(*daemons); i++) {
        name = daemons[i];
        start_proxy();
        if (lookups) return 1;
    }
    const char *apps[] = {"xctest", "MobileSafari", "com.apple.WebKit.Networking", "NativePhoneApp", "worker"};
    for (size_t i = 0; i < sizeof(apps) / sizeof(*apps); i++) {
        name = apps[i];
        lookups = 0;
        start_proxy();
        if (!lookups) return 2;
    }
    if (can_request(NULL, NULL, NULL) || can_task(NULL, NULL, NULL) || sockets) return 3;
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src, exe = root / "check.c", root / "check"
            src.write_text(harness)
            clang = shutil.which("clang-21") or "/usr/lib/llvm-21/bin/clang-21"
            subprocess.run(
                [clang, "-std=c11", "-ffreestanding", "-fblocks", "-I", SOURCE.parent, src, "-o", exe],
                check=True,
            )
            subprocess.run([exe], env={"XSIM_NET_ACTIVE_FLAG": str(root / "missing")}, check=True)

    def test_bridge_builds_for_both_simulator_architectures(self) -> None:
        for arch, cpu_type in (("x86_64", 0x01000007), ("arm64", 0x0100000C)):
            with self.subTest(arch=arch), tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "bridges" / "XsimNetProxySim.dylib"
                metadata = compile_net_proxy_bridge(path, arch=arch)
                binary = path.read_bytes()
                magic, cpu, _, kind = struct.unpack_from("<IIII", binary)
                self.assertEqual((magic, cpu, kind), (0xFEEDFACF, cpu_type, 6))
                self.assertEqual(metadata["sha256"], hashlib.sha256(binary).hexdigest())
                self.assertEqual(dependencies(binary), ["/usr/lib/libSystem.B.dylib"])
                self.assertIn(b"XsimNetURLProtocol", binary)
                self.assertIn(b"/net/evaluate", binary)
                self.assertIn(b"/net/record", binary)


if __name__ == "__main__":
    unittest.main()
