"""Offline tests for adapter architecture selection and the bootstrap spawn adapter."""

from __future__ import annotations

import os
import platform
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from unittest.mock import patch

OCI_DIR = Path(__file__).resolve().parent
KERNEL_ADAPTERS = OCI_DIR.parent / "adapters" / "kernel"
if str(OCI_DIR) not in sys.path:
    sys.path.insert(0, str(OCI_DIR))

import build_adapters  # noqa: E402

X86_64 = build_adapters.ARCH_SPECS["x86_64"]
ARM64 = build_adapters.ARCH_SPECS["arm64"]
ELF_X86_64 = 62
ELF_AARCH64 = 183


def write_elf(path: Path, machine: int) -> Path:
    path.write_bytes(b"\x7fELF\x02\x01" + bytes(12) + struct.pack("<H", machine) + bytes(4))
    return path


def write_macho(path: Path, cpu: int) -> Path:
    path.write_bytes(struct.pack("<6I", 0xFEEDFACF, cpu, 0, 6, 0, 0))
    return path


class HostArchTests(unittest.TestCase):
    """The simulator's Mach-O code and the Linux programs beside it may differ in architecture."""

    def test_host_arch_defaults_to_the_adapter_arch(self) -> None:
        for arch in ("x86_64", "arm64"):
            args = build_adapters.parse_args(["--arch", arch, "--adapters-dir", "a"])
            self.assertEqual((args.arch, args.host_arch), (arch, None))
        args = build_adapters.parse_args(["--arch", "arm64", "--host-arch", "x86_64", "--adapters-dir", "a"])
        self.assertEqual((args.arch, args.host_arch), ("arm64", "x86_64"))

    def test_unknown_host_arch_is_rejected(self) -> None:
        with patch("sys.stderr"), self.assertRaises(SystemExit) as caught:
            build_adapters.parse_args(["--host-arch", "riscv64", "--adapters-dir", "a"])
        self.assertEqual(caught.exception.code, 2)

    def test_elf_compiler_targets_the_host_only_when_cross_compiling(self) -> None:
        native = ("clang-21",)
        cases = (
            ("x86_64", X86_64, native),
            ("x86_64", ARM64, (*native, "--target=aarch64-linux-gnu")),
            ("aarch64", ARM64, native),
            ("aarch64", X86_64, (*native, "--target=x86_64-linux-gnu")),
            ("riscv64", X86_64, (*native, "--target=x86_64-linux-gnu")),
        )
        for machine, host, expected in cases:
            with self.subTest(machine=machine, host=host.name), patch("platform.machine", return_value=machine):
                self.assertEqual(build_adapters.host_elf_command(host), expected)

    def test_artifacts_are_checked_against_their_own_architecture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            elf_x86 = write_elf(Path(tmp) / "x86", ELF_X86_64)
            elf_arm = write_elf(Path(tmp) / "arm", ELF_AARCH64)
            macho_x86 = write_macho(Path(tmp) / "mx86", build_adapters.MACHO_CPU_X86_64)
            macho_arm = write_macho(Path(tmp) / "marm", build_adapters.MACHO_CPU_ARM64)
            inspect = build_adapters.inspect_built_artifact
            self.assertEqual(inspect(elf_x86, ARM64, X86_64)["format"], "elf_x86_64")
            self.assertEqual(inspect(macho_arm, ARM64, X86_64)["format"], "macho_arm64")
            self.assertEqual(inspect(elf_arm, ARM64)["format"], "elf_aarch64")
            with self.assertRaisesRegex(RuntimeError, "e_machine=183"):
                inspect(elf_arm, ARM64, X86_64)
            with self.assertRaisesRegex(RuntimeError, "expected 0x100000c"):
                inspect(macho_x86, ARM64, X86_64)
            with self.assertRaisesRegex(RuntimeError, "e_machine=62"):
                inspect(elf_x86, ARM64)


def macho_reexporting(cpu: int, *install_names: str) -> bytes:
    commands = b""
    for name in install_names:
        text = name.encode() + b"\0"
        size = (24 + len(text) + 7) // 8 * 8
        commands += struct.pack("<6I", 0x8000001F, size, 24, 0, 0, 0) + text.ljust(size - 24, b"\0")
    return struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, len(install_names), len(commands), 0, 0) + commands


def universal(*slices: tuple[int, bytes]) -> bytes:
    table, body = struct.pack(">2I", 0xCAFEBABE, len(slices)), b""
    start = 0x1000
    for cpu, data in slices:
        table += struct.pack(">5I", cpu, 0, start + len(body), len(data), 12)
        body += data
    return table.ljust(start, b"\0") + body


def command_recorder(targets: dict[str, str]) -> Callable[..., None]:
    """Stand in for run_checked: write each output empty and note its compiler target or linker architecture."""

    def record(command: list[str], **_: object) -> None:
        output = Path(command[command.index("-o") + 1])
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_bytes(b"")
        target = [item.removeprefix("--target=") for item in command if item.startswith("--target=")]
        targets[output.name] = target[0] if target else command[command.index("-arch") + 1]

    return record


class DyldCacheToolArchTests(unittest.TestCase):
    """Apple's cache builder runs on the host architecture and reads stand-ins for libraries of the simulator."""

    TOOLS = ("dyld-cache-tools/libsqlite3.0.dylib", "dyld-cache-tools/redirect_host_libs.dylib")
    STUB_EXPORTS = frozenset(
        {
            "_mach_msg2_internal",
            "_openat_authenticated_np",
            "_voucher_mach_msg_clear",
            "_os_channel_create_extended",
            "_mkfifoat",
            "_mknodat",
            "__platform_memcmp_zero_aligned8",
            "__pthread_workqueue_add_cooperativethreads",
            "_pthread_install_workgroup_functions_np",
        }
    )

    def test_builder_libraries_are_for_the_host(self) -> None:
        for key in self.TOOLS:
            with self.subTest(key=key):
                self.assertIs(build_adapters.artifact_macho_arch(key, ARM64, X86_64), X86_64)
                self.assertIs(build_adapters.artifact_macho_arch(key, ARM64, ARM64), ARM64)

    def test_everything_else_is_for_the_simulator(self) -> None:
        for key in ("dyld-cache-tools/stub-host-libs/libsystem_kernel.dylib", "libxsim_kernel.dylib"):
            with self.subTest(key=key):
                self.assertIs(build_adapters.artifact_macho_arch(key, ARM64, X86_64), ARM64)

    def test_section_compiles_each_part_for_its_architecture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            targets = self._built_targets(Path(tmp))
        self.assertEqual(targets["redirect_host_libs.o"], X86_64.macos_target)
        self.assertEqual(targets["sqlite3.o"], X86_64.macos_target)
        self.assertEqual(targets["redirect_host_libs.dylib"], X86_64.macho_arch)
        self.assertEqual(targets["libsqlite3.0.dylib"], X86_64.macho_arch)
        stubs = [value for name, value in targets.items() if re.fullmatch(r"libsystem_\w+\.dylib", name)]
        self.assertEqual(stubs, [ARM64.macho_arch] * 3)

    def _built_targets(self, root: Path) -> dict[str, str]:
        """Run the section with recorded commands; return each output's compiler target or linker architecture."""
        targets: dict[str, str] = {}

        with (
            patch.object(build_adapters, "run_checked", command_recorder(targets)),
            patch.object(build_adapters, "defined_globals", return_value={"_sqlite3_serialize"}),
            patch.object(build_adapters, "collect_reexported_globals", return_value=self.STUB_EXPORTS),
            patch.object(build_adapters, "append_empty_segment_split_info"),
        ):
            build_adapters.build_section_d_dyld_cache_tools(
                darling_src=root / "src",
                darling_rootfs=root / "rootfs",
                adapters_kernel=KERNEL_ADAPTERS,
                out_dir=root / "out",
                work_dir=root / "work",
                clang_res_inc="/clang",
                arch=ARM64,
                host_arch=X86_64,
            )
        return targets


class DisplayArchTests(unittest.TestCase):
    """The host side of the display loads Apple's macOS frameworks, which have no plain arm64 half."""

    def test_only_an_arm64_host_with_arm64_simulators_uses_arm64(self) -> None:
        cases = ((X86_64, X86_64, X86_64), (ARM64, X86_64, X86_64), (X86_64, ARM64, X86_64), (ARM64, ARM64, ARM64))
        for arch, host, expected in cases:
            with self.subTest(simulator=arch.name, host=host.name):
                self.assertIs(build_adapters.artifact_macho_arch("display/sfb-listener", arch, host), expected)
                self.assertIs(build_adapters.artifact_macho_arch("display/XsimUlock.dylib", arch, host), expected)

    def test_code_that_runs_in_the_simulator_keeps_its_architecture(self) -> None:
        for key in ("sim-bridge/XsimMetalHostSim.dylib", "helpers/bootstrap-numeric-exec", "display-x/other"):
            with self.subTest(key=key):
                self.assertIs(build_adapters.artifact_macho_arch(key, ARM64, X86_64), ARM64)

    def test_section_compiles_each_side_for_its_architecture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            built, targets = self._build(Path(tmp))
        self.assertIn("display/metal-sim-server", built)
        self.assertIn("sim-bridge/XsimXPCShmemSim.dylib", built)
        for key in built:
            with self.subTest(key=key):
                expected = ARM64 if key.startswith("sim-bridge/") else X86_64
                self.assertEqual(targets[Path(key).name], expected.macho_arch)
        self.assertEqual(targets["metal_sim_srv.o"], X86_64.macos_target)
        self.assertEqual(targets["XsimXPCShmem.o"], X86_64.macos_target)
        self.assertEqual(targets["xpc_shmem_sim.o"], ARM64.macos_target)
        self.assertEqual(targets["xpc_shmem_interp.o"], ARM64.macos_target)

    def _build(self, root: Path) -> tuple[dict[str, Path], dict[str, str]]:
        targets: dict[str, str] = {}
        with (
            patch.object(build_adapters, "run_checked", command_recorder(targets)),
            patch.object(build_adapters, "set_macho_platform"),
            patch.object(build_adapters, "generate_sim_tbds", return_value=[]),
        ):
            built = build_adapters.build_section_c_display_and_metal(
                darling_rootfs=root / "rootfs",
                adapters_dir=KERNEL_ADAPTERS.parent,
                out_dir=root / "out",
                work_dir=root / "work",
                arch=ARM64,
                host_arch=X86_64,
            )
        return built, targets


class UniversalLibraryTests(unittest.TestCase):
    """Darling's libraries are thin in a one-architecture build and universal in a two-architecture build."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.sysroot = Path(tmp.name).resolve()
        self.library = self.sysroot / "usr/lib/a.dylib"
        self.library.parent.mkdir(parents=True)

    def test_reexports_come_from_the_requested_slice(self) -> None:
        x86 = macho_reexporting(build_adapters.MACHO_CPU_X86_64, "/usr/lib/x.dylib")
        arm = macho_reexporting(build_adapters.MACHO_CPU_ARM64, "/usr/lib/b.dylib", "/usr/lib/c.dylib")
        self.library.write_bytes(
            universal((build_adapters.MACHO_CPU_X86_64, x86), (build_adapters.MACHO_CPU_ARM64, arm))
        )
        paths = build_adapters.reexported_dylib_paths
        self.assertEqual(paths(self.library, X86_64), ["/usr/lib/x.dylib"])
        self.assertEqual(paths(self.library, ARM64), ["/usr/lib/b.dylib", "/usr/lib/c.dylib"])
        self.library.write_bytes(arm)
        self.assertEqual(paths(self.library, ARM64), ["/usr/lib/b.dylib", "/usr/lib/c.dylib"])

    def test_missing_and_truncated_slices_are_rejected(self) -> None:
        x86 = macho_reexporting(build_adapters.MACHO_CPU_X86_64, "/usr/lib/x.dylib")
        whole = universal((build_adapters.MACHO_CPU_X86_64, x86))
        for data, message in (
            (whole, "no arm64 slice"),
            (x86, "no arm64 slice"),
            (universal((build_adapters.MACHO_CPU_ARM64, x86)), "no arm64 slice"),
            (whole[:20], "truncated universal"),
            (universal((build_adapters.MACHO_CPU_ARM64, x86))[:-8], "past EOF"),
            (b"\xca\xfe", "not a 64-bit"),
        ):
            with self.subTest(message=message, size=len(data)):
                self.library.write_bytes(data)
                with self.assertRaisesRegex(ValueError, message):
                    build_adapters.reexported_dylib_paths(self.library, ARM64)

    def test_symbols_are_read_for_one_architecture(self) -> None:
        arm = build_adapters.MACHO_CPU_ARM64
        self.library.write_bytes(universal((arm, macho_reexporting(arm, "/usr/lib/b.dylib"))))
        (self.sysroot / "usr/lib/b.dylib").write_bytes(macho_reexporting(arm))
        symbols = {"a.dylib": "_a\n", "b.dylib": "_b\n\n"}
        with patch("subprocess.check_output", side_effect=lambda cmd, **_: symbols[Path(cmd[-1]).name]) as call:
            found = build_adapters.collect_reexported_globals(self.library, self.sysroot, ARM64)
        self.assertEqual(found, {"_a", "_b"})
        for entry in call.call_args_list:
            self.assertIn("--arch=arm64", entry.args[0])


SPAWN_HARNESS = r"""
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include "bootstrap_spawn_interpose.c"
void *__stderrp;
static unsigned char image[0x4000];
static int captured, invoked, spawned, special_result;
int dladdr(const void *address, struct image_info *info) {
    const unsigned char *at = address;
    if (at < image || at >= image + sizeof(image)) return 0;
    info->base = image; return 1;
}
int posix_spawn(int *p,const char *a,const void *b,const void *c,char *const *d,char *const *e)
{ (void)p;(void)a;(void)b;(void)c;(void)d;(void)e; spawned++; return 0; }
int posix_spawnattr_setspecialport_np(void *a, uint32_t p, int w)
{ (void)a;(void)p;(void)w; return special_result; }
int fprintf(void *f, const char *format, ...) { (void)f; (void)format; return 0; }
int xsim_bootstrap_spawn_capture(void *a, uint32_t p, int w) { (void)a;(void)p;(void)w; captured++; return 0; }
int xsim_bootstrap_spawn_invoke(xsim_spawn_function f,int *p,const char *a,const void *b,const void *c,
    char *const *d,char *const *e)
{ (void)f;(void)p;(void)a;(void)b;(void)c;(void)d;(void)e; invoked++; return 0; }
#define CHECK(condition) do { if (!(condition)) exit(__LINE__ % 250 + 1); } while (0)
static void make_image(size_t offset, const unsigned char *bytes, size_t length) {
    static const unsigned char uuid[16] = {XSIM_TRAMPOLINE_UUID};
    uint32_t header[] = {0xfeedfacfU, 0, 0, 2, 1, 24, 0, 0, 0x1b, 24};
    memset(image, 0, sizeof(image));
    memcpy(image, header, sizeof(header));
    memcpy(image + sizeof(header), uuid, sizeof(uuid));
    memcpy(image + offset - length, bytes, length);
}
static void check_site(size_t offset, const unsigned char *bytes, size_t length) {
    make_image(offset, bytes, length);
    CHECK(caller(image + offset, offset, bytes, length));
    CHECK(!caller(image + offset + 4, offset, bytes, length));
    CHECK(!caller(&captured, offset, bytes, length));
    image[offset - 1] ^= 1;
    CHECK(!caller(image + offset, offset, bytes, length));
    image[offset - 1] ^= 1;
    image[40] ^= 1;
    CHECK(!caller(image + offset, offset, bytes, length));
    image[40] ^= 1;
    image[0] ^= 1;
    CHECK(!caller(image + offset, offset, bytes, length));
    image[0] ^= 1;
    image[36] = 4;
    CHECK(!caller(image + offset, offset, bytes, length));
}
int main(void) {
    static const unsigned char special_bytes[] = {XSIM_TRAMPOLINE_SPECIAL_CALLSITE};
    static const unsigned char spawn_bytes[] = {XSIM_TRAMPOLINE_SPAWN_CALLSITE};
    CHECK(sizeof(special_bytes) == 8 && XSIM_TRAMPOLINE_SPECIAL_RETURN == EXPECT_SPECIAL_RETURN);
    CHECK(special_bytes[0] == EXPECT_SPECIAL_FIRST_BYTE);
    check_site(XSIM_TRAMPOLINE_SPECIAL_RETURN, special_bytes, sizeof(special_bytes));
    check_site(XSIM_TRAMPOLINE_SPAWN_RETURN, spawn_bytes, sizeof(spawn_bytes));
    /* This program is not the trampoline, so its own calls must reach the real functions. */
    CHECK(spawn(0, "x", 0, 0, 0, 0) == 0 && spawned == 1 && invoked == 0);
    CHECK(special(0, 1, 4) == 0 && captured == 0);
    special_result = 22;
    CHECK(special(0, 1, 4) == 22 && captured == 0);
    return 0;
}
"""

UUID_DEFINE = "-DXSIM_TRAMPOLINE_UUID=" + ",".join(str(value) for value in range(1, 17))
X86_DEFINES = (
    "-DXSIM_TRAMPOLINE_SPAWN_CALLSITE=0x49,0x89,0xd8,0xe8,0x93,0x01,0x00,0x00",
    "-DXSIM_TRAMPOLINE_SPAWN_RETURN=0x16f2",
    "-DEXPECT_SPECIAL_RETURN=0x16a2",
    "-DEXPECT_SPECIAL_FIRST_BYTE=0x44",
)
ARM64_DEFINES = (
    "-DXSIM_TRAMPOLINE_SPAWN_CALLSITE=0xe4,0x03,0x13,0xaa,0x8d,0x00,0x00,0x94",
    "-DXSIM_TRAMPOLINE_SPAWN_RETURN=0x18a4",
    "-DXSIM_TRAMPOLINE_SPECIAL_CALLSITE=0x82,0x00,0x80,0x52,0xb0,0x00,0x00,0x94",
    "-DXSIM_TRAMPOLINE_SPECIAL_RETURN=0x1860",
    "-DEXPECT_SPECIAL_RETURN=0x1860",
    "-DEXPECT_SPECIAL_FIRST_BYTE=0x82",
)


class BootstrapSpawnCallsiteTests(unittest.TestCase):
    """Only the checked calls in Apple's trampoline may activate the bootstrap adapter."""

    clang = shutil.which("clang-21") or shutil.which("clang")

    def run_harness(self, defines: tuple[str, ...]) -> None:
        assert self.clang is not None
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "harness.c"
            source.write_text(SPAWN_HARNESS, encoding="utf-8")
            program = Path(tmp) / "harness"
            command = [self.clang, "-std=gnu11", "-fno-builtin", "-I", KERNEL_ADAPTERS, UUID_DEFINE, *defines]
            subprocess.run([*command, source, "-o", program], check=True)
            self.assertEqual(subprocess.run([program], check=False, env=dict(os.environ)).returncode, 0)

    @unittest.skipUnless(clang, "requires clang")
    def test_x86_64_defaults_keep_the_original_callsite(self) -> None:
        assert self.clang is not None
        # Ask the x86_64 preprocessor for the defaults even when the harness runs on ARM.
        source = KERNEL_ADAPTERS / "bootstrap_spawn_interpose.c"
        command = [self.clang, "--target=x86_64-apple-macos11.0", "-ffreestanding", "-E", "-dM", source]
        macros = subprocess.check_output(command, text=True).splitlines()
        defaults = tuple(
            "-D" + line.removeprefix("#define ").replace(" ", "=", 1)
            for line in macros
            if line.startswith("#define XSIM_TRAMPOLINE_SPECIAL_")
        )
        self.assertEqual(len(defaults), 2)
        self.run_harness((*X86_DEFINES, *defaults))

    @unittest.skipUnless(clang, "requires clang")
    def test_arm64_callsites_come_from_the_defines(self) -> None:
        self.run_harness(ARM64_DEFINES)

    @unittest.skipUnless(clang, "requires clang")
    def test_arm64_build_without_a_special_callsite_is_rejected(self) -> None:
        assert self.clang is not None
        defines = ARM64_DEFINES[:2]
        source = KERNEL_ADAPTERS / "bootstrap_spawn_interpose.c"
        command = [self.clang, "--target=arm64-apple-macos11.0", "-ffreestanding", "-fsyntax-only", UUID_DEFINE]
        failed = subprocess.run([*command, *defines, source], capture_output=True, text=True, check=False)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("XSIM_TRAMPOLINE_SPECIAL_CALLSITE", failed.stderr)
        subprocess.run([*command, *ARM64_DEFINES, source], check=True)


class RuntimeLaunchIdentityTests(unittest.TestCase):
    """The launcher calls a private function, so it must know the exact Apple library it calls."""

    clang = shutil.which("clang-21") or shutil.which("clang")

    @unittest.skipUnless(clang, "requires clang")
    def test_each_architecture_checks_its_own_library(self) -> None:
        assert self.clang is not None
        source = KERNEL_ADAPTERS / "bootstrap_runtime_launch.c"
        uuids = {"x86_64": "fe19548732943c048c3286d3b8ea3735", "arm64": "bba9357d799937cc84cf7d6f302848b9"}
        cpus = {"x86_64": "0x01000007", "arm64": "0x0100000c"}
        include = ["-I", KERNEL_ADAPTERS, "-I", KERNEL_ADAPTERS.parent]
        for arch, uuid in uuids.items():
            with self.subTest(arch=arch):
                command = [self.clang, f"--target={arch}-apple-macos11.0", "-ffreestanding", *include]
                ir = subprocess.run(
                    [*command, "-S", "-emit-llvm", "-O1", source, "-o", "-"], check=True, capture_output=True, text=True
                ).stdout
                self.assertIn(uuid, ir)
                self.assertNotIn(uuids["arm64" if arch == "x86_64" else "x86_64"], ir)
                self.assertIn(f"i32 noundef {int(cpus[arch], 16)}", ir)
                self.assertIn("Original launch_sim_spawn result", ir)


class SurfaceModelTests(unittest.TestCase):
    clang = shutil.which("clang-21") or shutil.which("clang")

    @unittest.skipUnless(clang, "requires clang")
    def test_layout_of_shared_surfaces(self) -> None:
        assert self.clang is not None
        display = KERNEL_ADAPTERS.parent / "display"
        with tempfile.TemporaryDirectory() as directory:
            program = Path(directory) / "model"
            source = display / "iosurface_model_test.c"
            subprocess.run([self.clang, "-std=gnu11", "-Wall", "-Werror", source, "-o", program], check=True)
            subprocess.run([program], check=True, stdout=subprocess.DEVNULL)


class HelperTimeLimitTests(unittest.TestCase):
    """Both boot helpers take their time limit from one setting, so a slow computer needs only one change."""

    clang = shutil.which("clang-21") or shutil.which("clang")

    @unittest.skipUnless(clang, "requires clang")
    def test_the_setting_is_read_strictly(self) -> None:
        assert self.clang is not None
        driver = (
            "extern char *getenv(const char *); extern int printf(const char *, ...);\n"
            '#include "bootstrap_launch_timeout.h"\n'
            'int main(void) { printf("%u", xsim_parse_timeout(getenv(XSIM_LAUNCH_TIMEOUT_ENV))); return 0; }\n'
        )
        cases = {None: 120, "": 120, "0": 0, "10": 10, "900": 900, "9": 120, "901": 120, "00": 120, "-1": 120}
        cases |= {" 20": 120, "20s": 120, "99999999999999999999999": 120}
        with tempfile.TemporaryDirectory() as directory:
            program = Path(directory) / "limit"
            command = [self.clang, "-std=c11", "-Wall", "-Werror", "-I", KERNEL_ADAPTERS, "-x", "c", "-", "-o", program]
            subprocess.run(command, input=driver, text=True, check=True)
            for value, seconds in cases.items():
                with self.subTest(value=value):
                    env = {} if value is None else {"XSIM_BOOTSTRAP_LAUNCH_TIMEOUT_SECS": value}
                    result = subprocess.run([program], env=env, capture_output=True, text=True, check=True)
                    self.assertEqual(result.stdout, str(seconds))

    def test_no_helper_has_its_own_fixed_limit(self) -> None:
        for name in ("bootstrap_runtime_launch.c", "bootstrap_host_rendezvous.c"):
            with self.subTest(name=name):
                source = (KERNEL_ADAPTERS / name).read_text()
                self.assertTrue('#include "bootstrap_launch_timeout.h"' in source)
                self.assertEqual(re.findall(r"alarm\([1-9]\d*\)", source), [])
                self.assertTrue("signal(14, xsim_on_alarm);\n    alarm(xsim_" in source)


class FilesystemSymbolNameTests(unittest.TestCase):
    """Only x86_64 Darwin has $INODE64 variants; arm64 started with the 64-bit inode ABI."""

    clang = shutil.which("clang-21") or shutil.which("clang")

    @unittest.skipUnless(clang, "requires clang")
    def test_statfs_uses_the_names_of_the_architecture(self) -> None:
        assert self.clang is not None
        source = KERNEL_ADAPTERS / "filesystem_enumeration_bridge.c"
        wanted = {
            "x86_64": ("_statfs$INODE64", "_fstatfs$INODE64"),
            "arm64": ("_statfs64", "_fstatfs64"),
        }
        for arch, names in wanted.items():
            with self.subTest(arch=arch):
                command = [self.clang, f"--target={arch}-apple-macos11.0", "-std=c11", "-ffreestanding", "-S", "-O1"]
                assembly = subprocess.run(
                    [*command, source, "-o", "-"], check=True, capture_output=True, text=True
                ).stdout
                for name in names:
                    self.assertRegex(assembly, rf"{re.escape(name)}(?![\w$])")
                self.assertEqual("$INODE64" in assembly, arch == "x86_64")


IMAGE_CHECK_DRIVER = r"""
#include <stdio.h>
#include <stdlib.h>
int xsim_iosurface_host_check_xpc_image(const void *);
int xsim_metal_host_check_xpc_image(const void *);
int xsim_metal_host_check_driver_image(const void *);
int xsim_ca_software_check_image(const void *);
int xsim_runtime_host_check_xpc_lookup_gate(const void *, const unsigned char **);
int main(int argc, char **argv) {
    static unsigned char image[0x400000];
    FILE *file = argc == 3 ? fopen(argv[2], "rb") : 0;
    if (!file || !fread(image, 1, sizeof(image), file)) return 99;
    const unsigned char *lookup = 0;
    int result = 98;
    switch (argv[1][0]) {
    case 's': result = xsim_iosurface_host_check_xpc_image(image); break;
    case 'm': result = xsim_metal_host_check_xpc_image(image); break;
    case 'd': result = xsim_metal_host_check_driver_image(image); break;
    case 'c': result = xsim_ca_software_check_image(image); break;
    case 'l': result = xsim_runtime_host_check_xpc_lookup_gate(image, &lookup);
              if (!result != !!lookup) return 97; break;
    }
    return result == 0 ? 0 : result == -1 ? 1 : 96;
}
"""

XPC_MAGIC = b"CPX@?cpx!CPX"
IMAGE_CHECK_SOURCES = ("iosurface_host_compat", "metal_host_compat", "ca_software_compat", "runtime_host_init")


def words(*values: int) -> bytes:
    return struct.pack(f"<{len(values)}I", *values)


@dataclass(frozen=True)
class AppleImage:
    """The parts of one Apple image that the adapters check: its UUID and the bytes at some offsets."""

    checks: str
    uuid: str
    sites: tuple[tuple[int, bytes], ...]

    def build(self, cpu: int) -> bytearray:
        """Return a file with the same load commands and checked bytes, and nothing else from Apple."""
        size = 0x380000
        uuid = struct.pack("<2I", 0x1B, 24) + bytes.fromhex(self.uuid)
        text = struct.pack("<2I16s4Q4I", 0x19, 72, b"__TEXT", 0, size, 0, size, 5, 5, 0, 0)
        data = struct.pack("<2I16s4Q4I", 0x19, 72, b"__DATA_CONST", size, 0x8000, size, 0, 3, 3, 0, 0)
        image = bytearray(size)
        commands = uuid + text + data
        header = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 6, 3, len(commands), 0, 0)
        image[: len(header) + len(commands)] = header + commands
        for offset, content in self.sites:
            image[offset : offset + len(content)] = content
        return image


ARM64_IMAGES = (
    AppleImage(
        "sm",
        "ff603b08461e35c482e63ad8e5d12848",
        (
            (0xCD24, words(0xB940C000, 0xD65F03C0)),
            (0x10028, words(0x52800048, 0xB900C268)),
            (0x387C0, XPC_MAGIC),
        ),
    ),
    AppleImage(
        "l",
        "ff603b08461e35c482e63ad8e5d12848",
        ((0x1894C, words(0xD100C3FF, 0xA9027BFD, 0x910083FD)), (0x18960, words(0xF9400108, 0xF81F83A8, 0xA900FFFF))),
    ),
    AppleImage(
        "d",
        "8339ca77398635889df98b8d511ae608",
        ((0x2F80, words(0x94005FDD)), (0x301C, words(0x9400607F)), (0x3038, words(0x9400607B))),
    ),
    AppleImage(
        "c",
        "8be360dff68a37c799eeddaf3da9a99f",
        (
            (0x28CC4C, words(0x94009870)),
            (0x16D80C, words(0xAA1603E0, 0xAA1303E1, 0xA9427BFD, 0xA9414FF4, 0xA8C357F6, 0x1402F869)),
            (0x16D918, words(0x1402F83F)),
            (0x22BAB8, words(0xA9BD57F6, 0xA9014FF4, 0xA9027BFD, 0x910083FD, 0xAA0003F3)),
        ),
    ),
)
X86_64_IMAGES = (
    AppleImage(
        "sm",
        "5c74d94fa65c39d3823c1f19b994db3d",
        (
            (0xB541, bytes.fromhex("8b87c0000000c3")),
            (0xE45E, bytes.fromhex("c783c000000002000000")),
            (0x36CA0, XPC_MAGIC),
        ),
    ),
    AppleImage(
        "l",
        "5c74d94fa65c39d3823c1f19b994db3d",
        (
            (0x161CA, bytes.fromhex("554889e54883ec20488b05")),
            (0x161D9, bytes.fromhex("488b00488945f80f57c04c8d45e0410f29")),
        ),
    ),
    AppleImage(
        "d",
        "1b77a223cc083c90acf2401df0d4b14a",
        (
            (0x31B2, bytes.fromhex("e8590c0200")),
            (0x3259, bytes.fromhex("e8e40c0200")),
            (0x3273, bytes.fromhex("e8d00c0200")),
        ),
    ),
)
DATA_CONST = 0x380000
TEXT_ONLY = 0x300000


def point_lookup_at(image: bytearray, arch: str, target: int) -> bytearray:
    """Make the lookup function's code load its stack guard through a pointer at `target`."""
    changed = bytearray(image)
    if arch == "arm64":
        pc = 0x18958
        pages = (target >> 12) - (pc >> 12)
        adrp_x8 = 0x90000008 | (pages & 3) << 29 | ((pages >> 2) & 0x7FFFF) << 5
        changed[pc : pc + 8] = words(adrp_x8, 0xF9421908)
    else:
        struct.pack_into("<i", changed, 0x161D5, target - 0x161D9)
    return changed


class AppleImageCheckTests(unittest.TestCase):
    """The display adapters change behavior only inside the exact Apple images they were checked with."""

    clang = shutil.which("clang-21") or shutil.which("clang")

    def compile_checks(self, tmp: Path, arch: str) -> Path:
        assert self.clang is not None
        # The checks only read bytes, so they run here with the constants of either architecture.
        # `constructor=used` keeps the adapters' load-time setup from running outside a simulator.
        defines = ["-U__x86_64__", "-D__aarch64__"] if arch == "arm64" else []
        flags = ["-O1", "-ffreestanding", "-fblocks", "-fno-pie", "-Dconstructor=used", "-w", "-c"]
        objects = []
        for stem in IMAGE_CHECK_SOURCES:
            objects.append(tmp / f"{arch}-{stem}.o")
            source = KERNEL_ADAPTERS.parent / "display" / f"{stem}.c"
            subprocess.run([self.clang, *defines, *flags, source, "-o", objects[-1]], check=True)
        driver, program = tmp / "driver.c", tmp / f"check-{arch}"
        driver.write_text(IMAGE_CHECK_DRIVER, encoding="utf-8")
        link = ["-no-pie", "-w", "-Wl,--unresolved-symbols=ignore-all", "-Wl,-z,lazy"]
        subprocess.run([self.clang, *link, driver, *objects, "-o", program], check=True)
        return program

    def assert_check(self, program: Path, check: str, image: bytearray, accepted: bool) -> None:
        path = program.with_suffix(".image")
        path.write_bytes(image)
        result = subprocess.run([program, check, path], check=False).returncode
        self.assertEqual(result, 0 if accepted else 1, f"check={check}")

    def check_images(self, images: tuple[AppleImage, ...], arch: str, other_cpu: int) -> None:
        cpu = build_adapters.ARCH_SPECS[arch].cpu_type
        with tempfile.TemporaryDirectory() as tmp:
            program = self.compile_checks(Path(tmp), arch)
            for apple in images:
                for check in apple.checks:
                    pristine = point_lookup_at(apple.build(cpu), arch, DATA_CONST) if check == "l" else apple.build(cpu)
                    self.assert_check(program, check, pristine, True)
                    self.assert_check(program, check, self.with_cpu(pristine, other_cpu), False)
                    for offset in (40, *(offset for offset, _ in apple.sites)):
                        changed = bytearray(pristine)
                        changed[offset] ^= 1
                        self.assert_check(program, check, changed, False)
                    if check == "l":
                        self.assert_check(program, check, point_lookup_at(pristine, arch, TEXT_ONLY), False)

    @staticmethod
    def with_cpu(image: bytearray, cpu: int) -> bytearray:
        changed = bytearray(image)
        struct.pack_into("<I", changed, 4, cpu)
        return changed

    @unittest.skipUnless(clang, "requires clang")
    def test_arm64_images(self) -> None:
        self.check_images(ARM64_IMAGES, "arm64", build_adapters.MACHO_CPU_X86_64)

    @unittest.skipUnless(clang and platform.machine() == "x86_64", "requires clang on x86_64")
    def test_x86_64_images(self) -> None:
        self.check_images(X86_64_IMAGES, "x86_64", build_adapters.MACHO_CPU_ARM64)

    def test_functions_with_optional_arguments_are_declared_so(self) -> None:
        # Darwin on ARM64 passes them on the stack. With a fixed argument in the declaration the callee reads
        # whatever is there, which gave shared pictures a random access mode on ARM64 Linux.
        root = Path(__file__).resolve().parent.parent
        names = "open openat shm_open sem_open semctl fcntl ioctl syscall printf fprintf dprintf snprintf sscanf execl"
        declared = re.compile(rf"\b({'|'.join(names.split())})\s*\(([^()]*)\)")
        sources = [path for folder in ("adapters", "runtime") for path in (root / folder).rglob("*.[chm]")]
        found = {}
        for path in sources:
            for statement in re.findall(r"^extern\b[^;{]*;", path.read_text(), re.MULTILINE):
                for name, arguments in declared.findall(statement):
                    found[f"{path.relative_to(root)}: {name}"] = arguments.rstrip().endswith("...")
        self.assertGreater(len(found), 20)
        self.assertEqual([place for place, optional in found.items() if not optional], [])


if __name__ == "__main__":
    unittest.main()
