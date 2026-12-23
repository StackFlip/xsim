"""The signature catalogue reads the slice of the simulator's architecture. Synthetic images only."""

import hashlib
import importlib.util
import struct
import subprocess
import sys
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
SYSTEM_PYTHON = Path("/usr/bin/python3")
CPU_X86_64 = 0x01000007
CPU_ARM64 = 0x0100000C
CODE_BYTES = 0x4000


def code_directory(code: bytes) -> bytes:
    """A version 0x20400 SHA-256 directory without special slots."""
    ident = b"dev.test.sample\0"
    pages = [code[at : at + 4096] for at in range(0, len(code), 4096)]
    hash_offset = 88 + len(ident)
    length = hash_offset + 32 * len(pages)
    header = struct.pack(">9I", 0xFADE0C02, length, 0x20400, 0, hash_offset, 88, 0, len(pages), len(code))
    header += bytes([32, 2, 0, 12]) + struct.pack(">III", 0, 0, 0)
    return header.ljust(88, b"\0") + ident + b"".join(hashlib.sha256(page).digest() for page in pages)


def signed_image(cpu: int) -> bytes:
    """A thin executable whose signature has a directory and a CMS blob that nothing here trusts."""
    text = struct.pack("<II16s4Q4I", 0x19, 72, b"__TEXT", 0x100000000, CODE_BYTES, 0, CODE_BYTES, 5, 5, 0, 0)
    cms = struct.pack(">II", 0xFADE0B01, 12) + b"none"

    def signature(directory: bytes) -> bytes:
        first = 12 + 16
        total = first + len(directory) + len(cms)
        index = struct.pack(">IIII", 0, first, 65536, first + len(directory))
        return struct.pack(">III", 0xFADE0CC0, total, 2) + index + directory + cms

    size = len(signature(code_directory(bytes(CODE_BYTES))))
    commands = text + struct.pack("<IIII", 0x1D, 16, CODE_BYTES, size)
    header = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 2, 2, len(commands), 0, 0)
    code = (header + commands).ljust(CODE_BYTES, b"\x5a")
    return code + signature(code_directory(code))


def universal(*cpus: int) -> bytes:
    offset, table, body = 0x4000, b"", b""
    for cpu in cpus:
        image = signed_image(cpu)
        table += struct.pack(">5I", cpu, 0, offset + len(body), len(image), 14)
        body += image.ljust(0x8000, b"\0")
    return (struct.pack(">II", 0xCAFEBABE, len(cpus)) + table).ljust(offset, b"\0") + body


@unittest.skipIf(importlib.util.find_spec("cryptography") is None, "python3-cryptography unavailable")
class SliceArchitectureTests(unittest.TestCase):
    def setUp(self) -> None:
        from xsim_catalog import signature_catalog, validator

        self.catalog, self.validator = signature_catalog, validator

    def select(self, image: bytes, arch: str) -> dict[str, int]:
        checks: dict[str, dict[str, int]] = {}
        self.validator.image_components(image, checks, arch=arch)
        return checks["slice"]

    def test_picks_the_requested_slice(self) -> None:
        for cpus in ((CPU_X86_64, CPU_ARM64), (CPU_ARM64, CPU_X86_64)):
            image = universal(*cpus)
            for arch, cpu in (("x86_64", CPU_X86_64), ("arm64", CPU_ARM64)):
                with self.subTest(cpus=cpus, arch=arch):
                    chosen = self.select(image, arch)
                    self.assertEqual(chosen["cputype"], cpu)
                    self.assertEqual(chosen["offset"], 0x4000 + 0x8000 * cpus.index(cpu))

    def test_x86_64_is_the_default(self) -> None:
        checks: dict[str, dict[str, int]] = {}
        self.validator.image_components(universal(CPU_ARM64, CPU_X86_64), checks)
        self.assertEqual(checks["slice"]["cputype"], CPU_X86_64)

    def test_refuses_an_image_without_the_slice(self) -> None:
        for image, arch in (
            (signed_image(CPU_X86_64), "arm64"),
            (signed_image(CPU_ARM64), "x86_64"),
            (universal(CPU_X86_64), "arm64"),
            (universal(CPU_ARM64, CPU_ARM64), "arm64"),
        ):
            with self.subTest(arch=arch), self.assertRaises(self.validator.VerificationError) as caught:
                self.select(image, arch)
            self.assertEqual(caught.exception.verdict, "UNSUPPORTED")
        with self.assertRaises(ValueError):
            self.select(signed_image(CPU_ARM64), "ppc")

    def test_refuses_changed_code_in_the_selected_slice(self) -> None:
        image = bytearray(universal(CPU_X86_64, CPU_ARM64))
        image[0x4000 + 0x8000 + 0x2000] ^= 1
        with self.assertRaises(self.validator.VerificationError):
            self.select(bytes(image), "arm64")
        self.assertEqual(self.select(bytes(image), "x86_64")["cputype"], CPU_X86_64)

    def test_policy_names_the_architecture_and_keeps_the_x86_64_hash(self) -> None:
        policy = self.validator.policy
        digest = self.validator.digest(self.validator.canonical(policy("x86_64")))
        self.assertEqual(digest, "7d7e4c4950af227d2d9e5b7e43e7d16d6b94adde480cf2d423469f3a4e0995c0")
        self.assertIn("one arm64 MH_EXECUTE slice", policy("arm64")["image_format"])
        self.assertEqual({**policy("arm64"), "image_format": ""}, {**policy("x86_64"), "image_format": ""})


class SystemPythonTests(unittest.TestCase):
    """The image uses the distribution's binding, which the test environment need not have."""

    @unittest.skipUnless(
        importlib.util.find_spec("cryptography") is None and SYSTEM_PYTHON.exists(), "covered by the tests above"
    )
    def test_slice_selection_with_the_system_binding(self) -> None:
        if subprocess.run([SYSTEM_PYTHON, "-c", "import cryptography"], capture_output=True).returncode:
            self.skipTest("system python3-cryptography unavailable")
        run = subprocess.run(
            [SYSTEM_PYTHON, "-B", "-m", "unittest", "runtime.test_catalog_arch.SliceArchitectureTests"],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
        )
        self.assertEqual(run.returncode, 0, run.stderr)


if __name__ == "__main__":
    sys.exit(unittest.main())
