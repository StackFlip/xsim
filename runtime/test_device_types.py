"""Tests for xsim's own iPhone and iPad descriptions."""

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
    (1260, 2736, 420, 912, 62.0),
    (1320, 2868, 440, 956, 62.0),
    (1125, 2436, 375, 812, 39.0),
    (1125, 2436, 375, 812, 44.0),
    (1242, 2688, 414, 896, 39.0),
    (1284, 2778, 428, 926, 53.333),
    (1290, 2796, 430, 932, 55.0),
    (750, 1334, 375, 667, 0.0),
}
# The same for iPads, which all have a scale of 2.
UIKIT_PADS = {
    (1488, 2266, 21.5),
    (1536, 2048, 0.0),
    (1620, 2160, 0.0),
    (1640, 2360, 18.0),
    (1640, 2360, 25.0),
    (1668, 2224, 0.0),
    (1668, 2388, 18.0),
    (1668, 2420, 30.0),
    (2048, 2732, 18.0),
    (2064, 2752, 30.0),
}


class DeviceTypeTests(unittest.TestCase):
    def test_simctl_offers_exactly_these_devices(self) -> None:
        source = (ROOT / "crates/xsim-simctl/src/device_types.rs").read_text()
        for name, devices in (("IPHONES", device_types.PHONES), ("IPADS", device_types.PADS)):
            block = re.search(rf"const {name}: &\[\(&str, \[u8; 3\]\)\] = &\[(.*?)\n\];", source, re.DOTALL)
            assert block is not None
            self.assertEqual(re.findall(r'"([^"]+)"', block[1]), [device.name for device in devices])

    def test_every_ipad_follows_its_specification(self) -> None:
        for field in ("name", "slug"):
            self.assertEqual(len({getattr(pad, field) for pad in device_types.PADS}), 34, field)
        for pad in device_types.PADS:
            answers = pad.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            self.assertRegex(pad.model, r"\AiPad\d+,\d+\Z")
            self.assertIn((pad.width, pad.height, pad.corner_radius), UIKIT_PADS, pad.name)
            # Each iPad Pro without a Home button has Face ID, and every other iPad has Touch ID.
            self.assertEqual(pad.face_id, pad.name.startswith("iPad Pro"), pad.name)
            self.assertNotEqual(answers.get("pearl-id"), answers.get("touch-id"), pad.name)
            self.assertEqual(answers["HomeButtonType"], 2 if pad.corner_radius else 1, pad.name)
            self.assertEqual(answers["idiom"], "pad", pad.name)
            self.assertFalse({"telephony", "sms", "CellularTelephonyCapability"} & answers.keys(), pad.name)
            # The same iPad with more memory is a device type of its own.
            self.assertEqual(pad.name.endswith("(16GB)"), pad.memory == 16, pad.name)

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
        by_name = {phone.name: phone.identifier.rpartition(".")[2] for phone in device_types.PHONES}
        self.assertEqual(by_name["iPhone SE (2nd generation)"], "iPhone-SE--2nd-generation-")
        self.assertEqual(by_name["iPhone SE (3rd generation)"], "iPhone-SE-3rd-generation")

    def test_only_a_home_button_phone_has_a_square_screen(self) -> None:
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            square = phone.name.startswith("iPhone SE")
            self.assertEqual("DeviceCornerRadius" not in answers, square, phone.name)
            self.assertEqual(answers["HomeButtonType"], 1 if square else 2, phone.name)
            self.assertEqual(answers["subtype"], 569 if square else phone.panel[1], phone.name)

    def test_the_memory_class_follows_the_memory(self) -> None:
        classes = {3: 3, 4: 3, 6: 6, 8: 8, 12: 12}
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

    def test_every_phone_has_the_sensor_of_its_specification(self) -> None:
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            sensors = {name for name in ("pearl-id", "touch-id") if answers.get(name) is True}
            square = phone.name.startswith("iPhone SE")
            self.assertEqual(sensors, {"touch-id"} if square else {"pearl-id"}, phone.name)

    def test_every_graphics_chip_reads_astc_pictures(self) -> None:
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            self.assertIs(answers.get("ASTC"), True, phone.name)
            self.assertGreaterEqual(phone.gpu, 2, phone.name)  # Apple1 is the only family without it.

    def test_the_dynamic_island_follows_the_specification(self) -> None:
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            island = re.fullmatch(r"iPhone (14 Pro( Max)?|1[5-7]( Plus| Pro( Max)?)?|Air)", phone.name) is not None
            self.assertEqual(answers.get("DeviceSupportsDynamicIsland") is True, island, phone.name)

    def test_lists_have_the_margins_of_the_phone(self) -> None:
        wide = {}
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            wide[phone.name] = answers.get("IsLargeFormatPhone") is True
        # Published measurements: 20 points on the iPhone 11, 12 and 13, and 16 on phones with a Home button.
        self.assertTrue(wide["iPhone 11"] and wide["iPhone 13"])
        self.assertFalse(wide["iPhone SE (3rd generation)"])
        home_button = {"iPhone SE (2nd generation)", "iPhone SE (3rd generation)"}
        self.assertEqual({name for name, large in wide.items() if not large}, device_types.NARROW_LISTS | home_button)

    def test_cameras_are_not_promised(self) -> None:
        for phone in device_types.PHONES:
            answers = phone.capabilities()["capabilities"]
            assert isinstance(answers, dict)
            self.assertEqual([name for name in answers if "camera" in name], [], phone.name)

    def test_the_radius_fits_in_the_32_bits_that_ios_reads(self) -> None:
        for phone in device_types.PHONES:
            if not phone.corner_radius:
                continue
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
            self.assertEqual(len(bundles), len(device_types.PHONES) + len(device_types.PADS))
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
