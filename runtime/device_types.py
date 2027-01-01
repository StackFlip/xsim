"""xsim's own descriptions of the iPhones and iPads it offers, so that a simulator needs none from Xcode.

Every value is a published fact:
- pixels and pixels per inch: the "Tech Specs" page of each device on support.apple.com and apple.com;
- model and board names: the public firmware index (api.ipsw.me/v4/devices), the board without its "AP" ending;
- the Action button, solid-state Home button, Face ID, Touch ID and Dynamic Island: the same specification pages;
- memory: the published teardowns and benchmark listings of each iPhone, as Apple does not state it;
- the generation of the graphics chip, and that each reads ASTC pictures: Apple's "Metal Feature Set Tables";
- the features every iPhone has: "Required device capabilities" in Apple's developer documentation;
- wide or narrow margins of lists: published measurements (20 points on the iPhone 11 and 12, 16 on the iPhone 8:
  engineering.monday.com/?p=9972; 20 on the iPhone 12 and 13: developer.apple.com/forums/thread/697910), and for the
  iPhone 17e the position of its lists on the screen;
- corner radius: the table inside UIKit in Apple's iOS runtime, which looks a screen up by its size and radius.
The identifiers and the model of each iPad are the ones that `simctl list` prints on a Mac.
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
# The ones every iPad here has. Most have no cellular modem, and none makes calls.
PAD_FEATURES = tuple(name for name in FEATURES if name not in ("cellular-data", "gps", "sms", "telephony"))
# The ones without a Home button whose lists begin 16 points from the edge, not 20: screens 375 points wide, and the
# iPhone 17e. The iPhone 16e has the same screen and is assumed to be like it.
NARROW_LISTS = frozenset(
    ("iPhone 11 Pro", "iPhone 12 mini", "iPhone 13 mini", "iPhone 16e", "iPhone 17e"),
)


def graphics_fallbacks(gpu: int) -> str:
    """The older kinds of pictures and shaders a graphics chip can also use, best first."""
    older = [f"APPLE{family}" for family in range(gpu - 1, 0, -1)]
    older.insert(older.index("APPLE3") + 1, "APPLE3v1")
    return ":".join([*older, "GLES2,0"])


def float32(value: float) -> float:
    """iOS reads some numbers as 32-bit ones, and stops the process when digits would be lost."""
    return struct.unpack("<f", struct.pack("<f", value))[0]


@dataclass(frozen=True)
class Phone:
    name: str
    model: str
    board: str
    width: int  # Pixels that iOS draws, like the height.
    height: int
    scale: int
    ppi: int
    gpu: int  # The Metal family: 8 is Apple8.
    memory: int  # GB.
    corner_radius: float  # Points. 0 is a square screen with a Home button below it.
    action_button: bool = False

    @property
    def dynamic_island(self) -> bool:
        """The screens with the rounder corners are the ones that have it."""
        return self.corner_radius >= 55

    @property
    def identifier(self) -> str:
        if self.name == "iPhone SE (2nd generation)":
            return IDENTIFIER + "iPhone-SE--2nd-generation-"  # As `simctl list` on a Mac prints it.
        words = self.name.replace("(", "").replace(")", "")
        return IDENTIFIER + words.replace(" ", "-")

    @property
    def panel(self) -> tuple[int, int]:
        """The pixels of the screen. iOS draws more of them on a mini, and the picture is scaled down."""
        return (1080, 2340) if self.name.endswith(" mini") else (self.width, self.height)

    def profile(self) -> dict[str, object]:
        width, height = self.panel
        drawn = {} if self.panel == (self.width, self.height) else {"xsimCanvasSize": [self.width, self.height]}
        return {
            "modelIdentifier": self.model,
            "productClass": self.board,
            "mainScreenWidth": width,
            "mainScreenHeight": height,
            **drawn,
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
        if self.dynamic_island:
            answers["DeviceSupportsDynamicIsland"] = True
        if self.corner_radius:
            answers |= {
                "HomeButtonType": 2,  # No Home button.
                "pearl-id": True,  # Face ID.
                "IsLargeFormatPhone": self.name not in NARROW_LISTS,
                "DeviceCornerRadius": float32(self.corner_radius),
                # iOS tells the notches and the Dynamic Island apart by the height of the screen in pixels.
                "subtype": self.panel[1],
            }
        else:
            # A solid-state Home button, and the number iOS uses for every 4.7-inch screen.
            answers |= {"HomeButtonType": 1, "subtype": 569, "touch-id": True}
        return {"capabilities": answers}


@dataclass(frozen=True)
class Pad:
    name: str
    slug: str  # The end of its identifier.
    model: str
    board: str
    width: int
    height: int
    ppi: int
    gpu: int
    memory: int
    corner_radius: float  # 0 is a square screen with a Home button below it.
    face_id: bool = False
    scale: int = 2

    @property
    def identifier(self) -> str:
        return IDENTIFIER + self.slug

    @property
    def panel(self) -> tuple[int, int]:
        return (self.width, self.height)

    def profile(self) -> dict[str, object]:
        return {
            "modelIdentifier": self.model,
            "productClass": self.board,
            "mainScreenWidth": self.width,
            "mainScreenHeight": self.height,
            "mainScreenScale": float(self.scale),
            "mainScreenWidthDPI": self.ppi,
            "mainScreenHeightDPI": self.ppi,
        }

    def capabilities(self) -> dict[str, object]:
        answers: dict[str, object] = dict.fromkeys(PAD_FEATURES, True)
        answers |= {
            "marketing-name": self.name,
            "idiom": "pad",
            "displayGamut": "P3",
            "memoryClass": 3 if self.memory == 4 else self.memory,
            "graphicsFeatureSetClass": f"APPLE{self.gpu}",
            "graphicsFeatureSetFallbacks": graphics_fallbacks(self.gpu),
            "ASTC": True,
            "ipad": True,
            "HomeButtonType": 2 if self.corner_radius else 1,
            "pearl-id" if self.face_id else "touch-id": True,
        }
        if self.corner_radius:
            answers |= {"HasThinBezel": True, "DeviceCornerRadius": float32(self.corner_radius)}
        return {"capabilities": answers}


# In the order of `simctl list` on a Mac.
PHONES = (
    Phone("iPhone 17 Pro", "iPhone18,1", "V53", 1206, 2622, 3, 460, 10, 12, 62.0, action_button=True),
    Phone("iPhone 17 Pro Max", "iPhone18,2", "V54", 1320, 2868, 3, 460, 10, 12, 62.0, action_button=True),
    Phone("iPhone 17e", "iPhone18,5", "V159", 1170, 2532, 3, 460, 10, 8, 142 / 3, action_button=True),
    Phone("iPhone Air", "iPhone18,4", "D23", 1260, 2736, 3, 460, 10, 12, 62.0, action_button=True),
    Phone("iPhone 17", "iPhone18,3", "V57", 1206, 2622, 3, 460, 10, 8, 62.0, action_button=True),
    Phone("iPhone 16 Pro", "iPhone17,1", "D93", 1206, 2622, 3, 460, 9, 8, 62.0, action_button=True),
    Phone("iPhone 16 Pro Max", "iPhone17,2", "D94", 1320, 2868, 3, 460, 9, 8, 62.0, action_button=True),
    Phone("iPhone 16e", "iPhone17,5", "V59", 1170, 2532, 3, 460, 9, 8, 142 / 3, action_button=True),
    Phone("iPhone 16", "iPhone17,3", "D47", 1179, 2556, 3, 460, 9, 8, 55.0, action_button=True),
    Phone("iPhone 16 Plus", "iPhone17,4", "D48", 1290, 2796, 3, 460, 9, 8, 55.0, action_button=True),
    Phone("iPhone 15 Pro", "iPhone16,1", "D83", 1179, 2556, 3, 460, 9, 8, 55.0, action_button=True),
    Phone("iPhone 15 Pro Max", "iPhone16,2", "D84", 1290, 2796, 3, 460, 9, 8, 55.0, action_button=True),
    Phone("iPhone 15", "iPhone15,4", "D37", 1179, 2556, 3, 460, 8, 6, 55.0),
    Phone("iPhone 15 Plus", "iPhone15,5", "D38", 1290, 2796, 3, 460, 8, 6, 55.0),
    Phone("iPhone 14 Pro", "iPhone15,2", "D73", 1179, 2556, 3, 460, 8, 6, 55.0),
    Phone("iPhone 14 Pro Max", "iPhone15,3", "D74", 1290, 2796, 3, 460, 8, 6, 55.0),
    Phone("iPhone 14", "iPhone14,7", "D27", 1170, 2532, 3, 460, 8, 6, 142 / 3),
    Phone("iPhone 14 Plus", "iPhone14,8", "D28", 1284, 2778, 3, 458, 8, 6, 160 / 3),
    Phone("iPhone SE (3rd generation)", "iPhone14,6", "D49", 750, 1334, 2, 326, 8, 4, 0.0),
    Phone("iPhone 13 Pro", "iPhone14,2", "D63", 1170, 2532, 3, 460, 8, 6, 142 / 3),
    Phone("iPhone 13 Pro Max", "iPhone14,3", "D64", 1284, 2778, 3, 458, 8, 6, 160 / 3),
    Phone("iPhone 13", "iPhone14,5", "D17", 1170, 2532, 3, 460, 8, 4, 142 / 3),
    Phone("iPhone 13 mini", "iPhone14,4", "D16", 1125, 2436, 3, 476, 8, 4, 44.0),
    Phone("iPhone 12 Pro", "iPhone13,3", "D53p", 1170, 2532, 3, 460, 7, 6, 142 / 3),
    Phone("iPhone 12 Pro Max", "iPhone13,4", "D54p", 1284, 2778, 3, 458, 7, 6, 160 / 3),
    Phone("iPhone 12", "iPhone13,2", "D53g", 1170, 2532, 3, 460, 7, 4, 142 / 3),
    Phone("iPhone 12 mini", "iPhone13,1", "D52g", 1125, 2436, 3, 476, 7, 4, 44.0),
    Phone("iPhone SE (2nd generation)", "iPhone12,8", "D79", 750, 1334, 2, 326, 6, 3, 0.0),
    Phone("iPhone 11 Pro", "iPhone12,3", "D421", 1125, 2436, 3, 458, 6, 4, 39.0),
    Phone("iPhone 11 Pro Max", "iPhone12,5", "D431", 1242, 2688, 3, 458, 6, 4, 39.0),
    Phone("iPhone 11", "iPhone12,1", "N104", 828, 1792, 2, 326, 6, 4, 41.5),
)

PADS = (
    Pad(
        "iPad Pro 13-inch (M5) (16GB)",
        "iPad-Pro-13-inch-M5-16GB",
        "iPad17,4",
        "J821",
        2064,
        2752,
        264,
        10,
        16,
        30.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro 13-inch (M5)",
        "iPad-Pro-13-inch-M5-12GB",
        "iPad17,4",
        "J821",
        2064,
        2752,
        264,
        10,
        12,
        30.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro 11-inch (M5) (16GB)",
        "iPad-Pro-11-inch-M5-16GB",
        "iPad17,2",
        "J818",
        1668,
        2420,
        264,
        10,
        16,
        30.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro 11-inch (M5)",
        "iPad-Pro-11-inch-M5-12GB",
        "iPad17,2",
        "J818",
        1668,
        2420,
        264,
        10,
        12,
        30.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro 11-inch (M4) (16GB)",
        "iPad-Pro-11-inch-M4-16GB",
        "iPad16,4",
        "J718",
        1668,
        2420,
        264,
        9,
        16,
        30.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro 11-inch (M4)",
        "iPad-Pro-11-inch-M4-8GB",
        "iPad16,4",
        "J718",
        1668,
        2420,
        264,
        9,
        8,
        30.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro 13-inch (M4) (16GB)",
        "iPad-Pro-13-inch-M4-16GB",
        "iPad16,6",
        "J721",
        2064,
        2752,
        264,
        9,
        16,
        30.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro 13-inch (M4)",
        "iPad-Pro-13-inch-M4-8GB",
        "iPad16,6",
        "J721",
        2064,
        2752,
        264,
        9,
        8,
        30.0,
        face_id=True,
    ),
    Pad("iPad Air 13-inch (M4)", "iPad-Air-13-inch-M4", "iPad16,11", "J738", 2048, 2732, 264, 9, 12, 18.0),
    Pad("iPad Air 11-inch (M4)", "iPad-Air-11-inch-M4", "iPad16,9", "J708", 1640, 2360, 264, 9, 12, 18.0),
    Pad("iPad (A16)", "iPad-A16", "iPad15,7", "J481", 1640, 2360, 264, 8, 6, 25.0),
    Pad("iPad Air 13-inch (M3)", "iPad-Air-13-inch-M3", "iPad15,5", "J637", 2048, 2732, 264, 9, 8, 18.0),
    Pad("iPad Air 11-inch (M3)", "iPad-Air-11-inch-M3", "iPad15,3", "J607", 1640, 2360, 264, 9, 8, 18.0),
    Pad("iPad Air 11-inch (M2)", "iPad-Air-11-inch-M2", "iPad14,9", "J508", 1640, 2360, 264, 8, 8, 18.0),
    Pad("iPad Air 13-inch (M2)", "iPad-Air-13-inch-M2", "iPad14,11", "J538", 2048, 2732, 264, 8, 8, 18.0),
    Pad("iPad mini (A17 Pro)", "iPad-mini-A17-Pro", "iPad16,2", "J411", 1488, 2266, 326, 9, 8, 21.5),
    Pad(
        "iPad Pro (11-inch) (4th generation) (16GB)",
        "iPad-Pro-11-inch-4th-generation-16GB",
        "iPad14,4",
        "J618",
        1668,
        2388,
        264,
        8,
        16,
        18.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro (11-inch) (4th generation)",
        "iPad-Pro-11-inch-4th-generation-8GB",
        "iPad14,3",
        "J617",
        1668,
        2388,
        264,
        8,
        8,
        18.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro (12.9-inch) (6th generation) (16GB)",
        "iPad-Pro-12-9-inch-6th-generation-16GB",
        "iPad14,5",
        "J620",
        2048,
        2732,
        264,
        8,
        16,
        18.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro (12.9-inch) (6th generation)",
        "iPad-Pro-12-9-inch-6th-generation-8GB",
        "iPad14,5",
        "J620",
        2048,
        2732,
        264,
        8,
        8,
        18.0,
        face_id=True,
    ),
    Pad("iPad (10th generation)", "iPad-10th-generation", "iPad13,18", "J271", 1640, 2360, 264, 7, 4, 25.0),
    Pad("iPad Air (5th generation)", "iPad-Air-5th-generation", "iPad13,17", "J408", 1640, 2360, 264, 7, 8, 18.0),
    Pad("iPad mini (6th generation)", "iPad-mini-6th-generation", "iPad14,1", "J310", 1488, 2266, 326, 8, 4, 21.5),
    Pad(
        "iPad Pro (11-inch) (3rd generation)",
        "iPad-Pro-11-inch-3rd-generation",
        "iPad13,5",
        "J517x",
        1668,
        2388,
        264,
        7,
        8,
        18.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro (12.9-inch) (5th generation)",
        "iPad-Pro-12-9-inch-5th-generation",
        "iPad13,10",
        "J523",
        2048,
        2732,
        264,
        7,
        8,
        18.0,
        face_id=True,
    ),
    Pad("iPad (9th generation)", "iPad-9th-generation", "iPad12,2", "J182", 1620, 2160, 264, 6, 3, 0.0),
    Pad("iPad Air (4th generation)", "iPad-Air--4th-generation-", "iPad13,2", "J308", 1640, 2360, 264, 7, 4, 18.0),
    Pad("iPad (8th generation)", "iPad--8th-generation-", "iPad11,7", "J172a", 1620, 2160, 264, 5, 3, 0.0),
    Pad("iPad Air (3rd generation)", "iPad-Air--3rd-generation-", "iPad11,3", "J217", 1668, 2224, 264, 5, 3, 0.0),
    Pad("iPad mini (5th generation)", "iPad-mini--5th-generation-", "iPad11,1", "J210", 1536, 2048, 326, 5, 3, 0.0),
    Pad(
        "iPad Pro (11-inch) (2nd generation)",
        "iPad-Pro--11-inch---2nd-generation-",
        "iPad8,9",
        "J417",
        1668,
        2388,
        264,
        5,
        6,
        18.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro (12.9-inch) (4th generation)",
        "iPad-Pro--12-9-inch---4th-generation-",
        "iPad8,12",
        "J421",
        2048,
        2732,
        264,
        5,
        6,
        18.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro (11-inch) (1st generation)",
        "iPad-Pro--11-inch-",
        "iPad8,1",
        "J317",
        1668,
        2388,
        264,
        5,
        4,
        18.0,
        face_id=True,
    ),
    Pad(
        "iPad Pro (12.9-inch) (3rd generation)",
        "iPad-Pro--12-9-inch---3rd-generation-",
        "iPad8,5",
        "J320",
        2048,
        2732,
        264,
        5,
        4,
        18.0,
        face_id=True,
    ),
)


def write_device_types(root: Path) -> None:
    """Write every device below `root`, in the folders where CoreSimulator keeps its device types."""
    for device in (*PHONES, *PADS):
        contents = root / PROFILES / f"{device.name}.simdevicetype/Contents"
        resources = contents / "Resources"
        resources.mkdir(parents=True, exist_ok=True)
        for path, value in (
            (contents / "Info.plist", {"CFBundleIdentifier": device.identifier, "CFBundleName": device.name}),
            (resources / "profile.plist", device.profile()),
            (resources / "capabilities.plist", device.capabilities()),
        ):
            path.write_bytes(plistlib.dumps(value))
