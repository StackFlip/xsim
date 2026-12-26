"""xsim's own descriptions of the iPhones it offers, so that a simulator needs none from Xcode.

Every value is a published fact:
- pixels and pixels per inch: the "Tech Specs" page of each iPhone on support.apple.com and apple.com;
- model and board names: the public firmware index (api.ipsw.me/v4/devices), the board without its "AP" ending;
- the Action button, solid-state Home button, Face ID, Touch ID and Dynamic Island: the same specification pages;
- memory: the published teardowns and benchmark listings of each iPhone, as Apple does not state it;
- the generation of the graphics chip, and that each reads ASTC pictures: Apple's "Metal Feature Set Tables";
- the features every iPhone has: "Required device capabilities" in Apple's developer documentation;
- wide or narrow margins of lists: published measurements (20 points on the iPhone 11 and 12, 16 on the iPhone 8:
  engineering.monday.com/?p=9972; 20 on the iPhone 12 and 13: developer.apple.com/forums/thread/697910), and for the
  iPhone 17e the position of its lists on the screen;
- corner radius: the table inside UIKit in Apple's iOS runtime, which looks a screen up by its size and radius.
"""

from __future__ import annotations

import plistlib
import struct
from dataclasses import dataclass
from pathlib import Path

PROFILES = Path("Library/Developer/CoreSimulator/Profiles/DeviceTypes")
IDENTIFIER = "com.apple.CoreSimulator.SimDeviceType."
# The names an app may list under UIRequiredDeviceCapabilities. The simulator has no cameras, so those are left out.
FEATURES = (
    "accelerometer",
    "arm64",
    "bluetooth-le",
    "cellular-data",
    "gamekit",
    "gps",
    "location-services",
    "metal",
    "microphone",
    "sms",
    "telephony",
    "wifi",
)
NARROW_LISTS = "iPhone 17e"  # The only one without a Home button whose lists begin 16 points from the edge, not 20.
DYNAMIC_ISLAND = frozenset(
    ("iPhone 15", "iPhone 16", "iPhone 16 Pro", "iPhone 16 Pro Max", "iPhone 17", "iPhone 17 Pro"),
)


def graphics_fallbacks(gpu: int) -> str:
    """The older kinds of pictures and shaders a graphics chip can also use, best first."""
    older = [f"APPLE{family}" for family in range(gpu - 1, 0, -1)]
    older.insert(older.index("APPLE3") + 1, "APPLE3v1")
    return ":".join([*older, "GLES2,0"])


@dataclass(frozen=True)
class Phone:
    name: str
    model: str
    board: str
    width: int
    height: int
    scale: int
    ppi: int
    gpu: int  # The Metal family: 8 is Apple8.
    memory: int  # GB.
    corner_radius: float  # Points. 0 is a square screen with a Home button below it.
    action_button: bool = False

    @property
    def identifier(self) -> str:
        words = self.name.replace("(", "").replace(")", "")
        return IDENTIFIER + words.replace(" ", "-")

    def profile(self) -> dict[str, object]:
        return {
            "modelIdentifier": self.model,
            "productClass": self.board,
            "mainScreenWidth": self.width,
            "mainScreenHeight": self.height,
            "mainScreenScale": float(self.scale),
            "mainScreenWidthDPI": self.ppi,
            "mainScreenHeightDPI": self.ppi,
            "supportedFeaturesConditionalOnRuntime": {"com.apple.carplay": True},
        }

    def capabilities(self) -> dict[str, object]:
        """What iOS asks its MobileGestalt library about the phone. A question without an answer means no."""
        answers: dict[str, object] = dict.fromkeys(FEATURES, True)
        answers |= {
            "CellularTelephonyCapability": True,
            "ringer-switch": not self.action_button,
            # What an app's pictures are chosen by. iOS puts its "ArtworkTraits" together from these.
            "marketing-name": self.name,
            "idiom": "phone",
            "displayGamut": "P3",
            "memoryClass": 3 if self.memory == 4 else self.memory,  # 4 GB has no class of its own.
            "graphicsFeatureSetClass": f"APPLE{self.gpu}",
            "graphicsFeatureSetFallbacks": graphics_fallbacks(self.gpu),
            "HasThinBezel": True,
            # Without it iOS stores its pictures and gradients in formats with fewer colours.
            "ASTC": True,
        }
        if self.action_button:
            answers["RingerButtonCapability"] = True
        if self.name in DYNAMIC_ISLAND:
            answers["DeviceSupportsDynamicIsland"] = True
        if self.corner_radius:
            answers |= {
                "HomeButtonType": 2,  # No Home button.
                "pearl-id": True,  # Face ID.
                "IsLargeFormatPhone": self.name != NARROW_LISTS,
                # iOS reads this as a 32-bit number, and stops the process when digits would be lost.
                "DeviceCornerRadius": struct.unpack("<f", struct.pack("<f", self.corner_radius))[0],
                # iOS tells the notches and the Dynamic Island apart by the height of the screen in pixels.
                "subtype": self.height,
            }
        else:
            # A solid-state Home button, and the number iOS uses for every 4.7-inch screen.
            answers |= {"HomeButtonType": 1, "subtype": 569, "touch-id": True}
        return {"capabilities": answers}


PHONES = (
    Phone("iPhone 11", "iPhone12,1", "N104", 828, 1792, 2, 326, 6, 4, 41.5),
    Phone("iPhone 13", "iPhone14,5", "D17", 1170, 2532, 3, 460, 8, 4, 142 / 3),
    Phone("iPhone 14", "iPhone14,7", "D27", 1170, 2532, 3, 460, 8, 6, 142 / 3),
    Phone("iPhone 15", "iPhone15,4", "D37", 1179, 2556, 3, 460, 8, 6, 55.0),
    Phone("iPhone 16", "iPhone17,3", "D47", 1179, 2556, 3, 460, 9, 8, 55.0, action_button=True),
    Phone("iPhone 16 Pro", "iPhone17,1", "D93", 1206, 2622, 3, 460, 9, 8, 62.0, action_button=True),
    Phone("iPhone 16 Pro Max", "iPhone17,2", "D94", 1320, 2868, 3, 460, 9, 8, 62.0, action_button=True),
    Phone("iPhone 17", "iPhone18,3", "V57", 1206, 2622, 3, 460, 10, 8, 62.0, action_button=True),
    Phone("iPhone 17 Pro", "iPhone18,1", "V53", 1206, 2622, 3, 460, 10, 12, 62.0, action_button=True),
    Phone("iPhone 17e", "iPhone18,5", "V159", 1170, 2532, 3, 460, 10, 8, 142 / 3, action_button=True),
    Phone("iPhone SE (3rd generation)", "iPhone14,6", "D49", 750, 1334, 2, 326, 8, 4, 0.0),
)


def write_device_types(root: Path) -> None:
    """Write every phone below `root`, in the folders where CoreSimulator keeps its device types."""
    for phone in PHONES:
        contents = root / PROFILES / f"{phone.name}.simdevicetype/Contents"
        resources = contents / "Resources"
        resources.mkdir(parents=True, exist_ok=True)
        for path, value in (
            (contents / "Info.plist", {"CFBundleIdentifier": phone.identifier, "CFBundleName": phone.name}),
            (resources / "profile.plist", phone.profile()),
            (resources / "capabilities.plist", phone.capabilities()),
        ):
            path.write_bytes(plistlib.dumps(value))
