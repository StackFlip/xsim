# SPDX-License-Identifier: MIT OR Apache-2.0
"""Real ptrace tests with a child owned exclusively by the test process."""

import json
import os
import platform
import signal
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

from runtime.ptrace_target import PtraceTarget, image_info, matches, resolve_pid

CHILD = """
import ctypes as c, mmap, sys, threading, struct
threading.Thread(target=threading.Event().wait, daemon=True).start()
mem = mmap.mmap(-1, 4096, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
mem.write(b'\\x90\\xc3')
pc = c.addressof(c.c_char.from_buffer(mem))
assert c.CDLL(None).mprotect(c.c_void_p(pc), 4096, 5) == 0
image = mmap.mmap(-1, 4096)
image.write(struct.pack('<8I', 0xfeedfacf, 0, 0, 6, 1, 40, 0, 0))
image.write(struct.pack('<6I16s', 13, 40, 24, 0, 0, 0, b'/demo.dylib'))
data = c.create_string_buffer(b'hello')
print(pc, c.addressof(data), c.addressof(c.c_char.from_buffer(image)), flush=True)
for line in sys.stdin:
    c.CFUNCTYPE(None)(pc)()
    print(data.value.decode(), flush=True)
"""


def hit(target: PtraceTarget) -> dict:
    stop = target.resume(target.pid, False, False)
    deadline = time.monotonic() + 3
    while stop is None and time.monotonic() < deadline:
        time.sleep(0.001)
        stop = target.poll()
    if stop is None:
        raise TimeoutError("child did not stop")
    return stop


@unittest.skipUnless(sys.platform == "linux" and platform.machine() == "x86_64", "Linux x86-64 ptrace")
class DebuggerTest(unittest.TestCase):
    def test_breakpoint_step_and_detach(self):
        bundle = f"dev.xsim.test.disposable.{os.getpid()}"
        with subprocess.Popen(
            [sys.executable, "-c", CHILD, bundle],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        ) as child:
            assert child.stdout and child.stdin
            try:
                pc, addr, image = map(int, child.stdout.readline().split())
                self.assertEqual(resolve_pid(None, bundle), child.pid)
                target = PtraceTarget(resolve_pid(child.pid, None))
                target.attach()
                try:
                    self.assertEqual(len(target.threads), 2)
                    regs = target.registers(child.pid)
                    self.assertEqual(len(regs), 24)
                    target.set_registers(child.pid, [123, *regs[1:]])
                    self.assertEqual(target.registers(child.pid)[0], 123)
                    target.set_registers(child.pid, regs)
                    self.assertEqual(target.memory(addr, 5), b"hello")
                    target.write(addr, b"world")
                    partial = target.memory(image, 8192)
                    self.assertGreaterEqual(len(partial), 4096)
                    self.assertTrue(partial.startswith(struct.pack("<I", 0xFEEDFACF)))
                    imgs = target.images()
                    self.assertTrue(
                        any(
                            img.get("name") == "/demo.dylib"
                            and img.get("base_addr") == image
                            and img.get("slide") == 0
                            and isinstance(img.get("mach_header"), dict)
                            for img in imgs
                        )
                    )
                    target.insert_bp(pc)
                    self.assertEqual(target.memory(pc, 1), b"\xcc")
                    child.stdin.write("go\ngo\n")
                    child.stdin.flush()
                    for _ in range(2):
                        stop = hit(target)
                        self.assertEqual(stop["signal"], signal.SIGTRAP)
                        self.assertEqual(target.registers(child.pid)[16], pc)
                    target.step(child.pid)
                    self.assertEqual(target.registers(child.pid)[16], pc + 1)
                    target.remove_bp(pc)
                    self.assertEqual(target.memory(pc, 1), b"\x90")
                    target.insert_bp(pc)
                finally:
                    target.detach()
                child.stdin.write("go\n")
                child.stdin.close()
                self.assertEqual(child.wait(timeout=3), 0)
                self.assertEqual(child.stdout.read(), "world\n" * 3)
            finally:
                child.kill()

    def test_clone_and_exit(self):
        code = "import sys,threading;print('ready',flush=True);input();threading.Thread(target=lambda:None).start()"
        with subprocess.Popen(
            [sys.executable, "-c", code], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
        ) as child:
            assert child.stdout and child.stdin
            self.assertEqual(child.stdout.readline().strip(), "ready")
            target = PtraceTarget(child.pid)
            try:
                target.attach()
                child.stdin.write("go\n")
                child.stdin.flush()
                self.assertEqual(hit(target), {"exit": 0, "signal": 0})
            finally:
                target.detach()
                child.kill()

    def test_embedded_protocol_fails_closed(self):
        source = Path(__file__).with_name("ptrace_target.py").read_text()
        bootstrap = f"exec({json.dumps(source)}); raise SystemExit\n"
        request = json.dumps({"op": "attach", "pid": 2147483647})
        reply = subprocess.run(
            [sys.executable, "-I", "-q", "-i", "-u", "-"],
            input=bootstrap + request + "\n",
            text=True,
            capture_output=True,
            timeout=5,
            check=True,
        )
        self.assertIn("unavailable process", json.loads(reply.stdout)["error"])
        with self.assertRaises(ValueError):
            resolve_pid(1, "ambiguous")

    def test_matches_volumes_systemroot_and_extracts_macho_metadata(self):
        import plistlib

        with tempfile.TemporaryDirectory() as tmp:
            proc = Path(tmp) / "proc"
            app = proc / "root/var/lib/xsim/session/device/data/Containers/Bundle/Application/U1/Target.app"
            app.mkdir(parents=True)
            (app / "Info.plist").write_bytes(plistlib.dumps({"CFBundleIdentifier": "dev.phaseg.Target"}))
            (proc / "comm").write_text("Target\n")
            (proc / "cmdline").write_bytes(
                b"/Volumes/SystemRoot/var/lib/xsim/session/device/data/Containers/Bundle/Application/U1/Target.app/Target\0"
            )
            self.assertTrue(matches(proc, "dev.phaseg.Target"))
            self.assertFalse(matches(proc, "dev.phaseg.Other"))

        raw_hdr = struct.pack("<8I", 0xFEEDFACF, 0x01000007, 3, 2, 2, 96, 0, 0)
        lc_uuid = struct.pack("<2I16s", 0x1B, 24, bytes(range(16)))
        lc_seg = struct.pack(
            "<2I16s4Q4I", 0x19, 72, b"__TEXT".ljust(16, b"\0"), 0x100000000, 0x4000, 0, 0x4000, 5, 5, 0, 0
        )
        info = image_info(0x100004000, "/app/Target", lc_uuid + lc_seg, header_raw=raw_hdr)
        assert info is not None
        self.assertEqual(info["slide"], 0x4000)
        self.assertEqual(info["uuid"], "00010203-0405-0607-0809-0A0B0C0D0E0F")
        self.assertEqual(info["mach_header"]["filetype"], 2)
        self.assertEqual(info["segments"][0]["name"], "__TEXT")
        stripped = image_info(
            0x100000000,
            "/Volumes/SystemRoot/var/lib/xsim/Target.app/Target",
            lc_uuid + lc_seg,
            header_raw=raw_hdr,
        )
        assert stripped is not None
        self.assertEqual(stripped["name"], "/var/lib/xsim/Target.app/Target")
