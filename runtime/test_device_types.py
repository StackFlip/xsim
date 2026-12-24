"""Tests for xsim's own iPhone descriptions."""

from __future__ import annotations

import plistlib
import re
import struct
import tempfile
import unittest
from pathlib import Path

from runtime import device_types

ROOT = Path(__file__).resolve().parent.parent

# Pixels, points and corner radius of the screens that UIKit knows. UIKit stops an app whose screen has rounded
# corners but is not in its table, so a phone with other values would open no apps.
UIKIT_SCREENS = {
    (828, 1792, 414, 896, 41.5),
    (1170, 2532, 390, 844, 47.333),
    (1179, 2556, 393, 852, 55.0),
    (1206, 2622, 402, 874, 62.0),
    (1320, 2868, 440, 956, 62.0),
    (750, 1334, 375, 667, 0.0),
}


class DeviceTypeTests(unittest.TestCase):
    def test_simctl_offers_exactly_these_phones(self) -> None:
        source = (ROOT / "crates/xsim-simctl/src/device_types.rs").read_text()
        block = re.search(r"const IPHONES: &\[&str\] = &\[(.*?)\];", source, re.DOTALL)
        assert block is not None
        self.assertEqual(re.findall(r'"([^"]+)"', block[1]), [phone.name for phone in device_types.PHONES])

    def test_uikit_knows_every_screen(self) -> None:
        for phone in device_types.PHONES:
            points = (phone.width // phone.scale, phone.height // phone.scale)
            self.assertEqual((phone.width % phone.scale, phone.height % phone.scale), (0, 0), phone.name)
            self.assertIn(
                (phone.width, phone.height, *points, round(phone.corner_radius, 3)), UIKIT_SCREENS, phone.name
            )

    def test_models_boards_and_identifiers_are_unique(self) -> None:
        for field in ("name", "model", "board", "identifier"):
            values = [getattr(phone, field) for phone in device_types.PHONES]
            self.assertEqual(len(set(values)), len(values), field)
        for phone in device_types.PHONES:
            self.assertRegex(phone.model, r"\AiPhone\d+,\d+\Z")
            self.assertFalse(phone.board.endswith("AP"), phone.name)
            self.assertRegex(phone.identifier, r"\Acom\.apple\.CoreSimulator\.SimDeviceType\.iPhone-[\w-]+\Z")

    def test_only_a_home_button_phone_has_a_square_screen(self) -> None:
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            square = phone.name.startswith("iPhone SE")
            self.assertEqual("DeviceCornerRadius" not in answers, square, phone.name)
            self.assertEqual(answers["HomeButtonType"], 1 if square else 2, phone.name)
            self.assertEqual(answers["subtype"], 569 if square else phone.height, phone.name)

    def test_the_memory_class_follows_the_memory(self) -> None:
        classes = {4: 3, 6: 6, 8: 8, 12: 12}
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            self.assertEqual(answers["memoryClass"], classes[phone.memory], phone.name)

    def test_a_phone_has_a_ringer_switch_or_an_action_button(self) -> None:
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            self.assertNotEqual(answers["ringer-switch"], "RingerButtonCapability" in answers, phone.name)

    def test_graphics_fall_back_to_every_older_kind(self) -> None:
        self.assertEqual(device_types.graphics_fallbacks(6), "APPLE5:APPLE4:APPLE3:APPLE3v1:APPLE2:APPLE1:GLES2,0")
        for phone in device_types.PHONES:
            fallbacks = device_types.graphics_fallbacks(phone.gpu).split(":")
            self.assertEqual(len(fallbacks), phone.gpu + 1, phone.name)
            self.assertNotIn(f"APPLE{phone.gpu}", fallbacks, phone.name)

    def test_cameras_are_not_promised(self) -> None:
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            self.assertEqual([name for name in answers if "camera" in name], [], phone.name)

    def test_the_radius_fits_in_the_32_bits_that_ios_reads(self) -> None:
        for phone in device_types.PHONES[:-1]:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            radius = answers["DeviceCornerRadius"]
            self.assertEqual(struct.unpack("<f", struct.pack("<f", radius))[0], radius, phone.name)
            self.assertAlmostEqual(radius, phone.corner_radius, places=4)

    def test_files_are_written_where_coresimulator_keeps_them(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            device_types.write_device_types(Path(tmp))
            device_types.write_device_types(Path(tmp))  # A second preparation replaces the first.
            bundles = sorted((Path(tmp) / device_types.PROFILES).iterdir())
            self.assertEqual(len(bundles), len(device_types.PHONES))
            for bundle in bundles:
                info = plistlib.loads((bundle / "Contents/Info.plist").read_bytes())
                self.assertEqual(f"{info['CFBundleName']}.simdevicetype", bundle.name)
                profile = plistlib.loads((bundle / "Contents/Resources/profile.plist").read_bytes())
                self.assertGreater(profile["mainScreenWidth"], 0)
                self.assertIn(
                    "capabilities", plistlib.loads((bundle / "Contents/Resources/capabilities.plist").read_bytes())
                )


if __name__ == "__main__":
    unittest.main()
