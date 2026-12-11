#!/usr/bin/env python3
"""Multi-OS (iOS, iPadOS, tvOS, watchOS + paired iPhone, visionOS) runtime profiles and bringup harness."""

from __future__ import annotations

import argparse
import json
import os
import plistlib
import uuid
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

PRIMARY_DISPLAY_ID = 0
MAX_DISPLAY_DIMENSION = 16_384

# Mach-O LC_BUILD_VERSION platform codes verified against Apple XNU & LLVM MachO.def.
MACHO_PLATFORM_IOS_SIM = 7
MACHO_PLATFORM_TVOS_SIM = 8
MACHO_PLATFORM_WATCHOS_SIM = 9
MACHO_PLATFORM_VISIONOS_SIM = 12

OS_SHELL_PROCESSES: dict[str, tuple[str, ...]] = {
    "ios": ("SpringBoard", "backboardd"),
    "ipados": ("SpringBoard", "backboardd"),
    "tvos": ("PineBoard", "backboardd"),
    "watchos": ("Carousel", "backboardd", "nanoregistryd"),
    "visionos": ("SurfBoard", "backboardd"),
}


@dataclass(frozen=True)
class DisplaySurfaceProfile:
    """Display surface routing profile matching XSSF/XSFR `display_id: u32` contract."""

    display_id: int
    kind: str
    label: str
    width: int
    height: int
    scale: int
    refresh_centihz: int

    def socket_filename(self) -> str:
        return "display.sock" if self.display_id == PRIMARY_DISPLAY_ID else f"display.{self.display_id}.sock"

    def shm_filename(self) -> str:
        return "frames.shm" if self.display_id == PRIMARY_DISPLAY_ID else f"frames.{self.display_id}.shm"

    def validate(self) -> None:
        if not self.label.strip():
            raise ValueError("display label cannot be empty")
        if not (0 <= self.display_id <= 0xFFFF):
            raise ValueError(f"display_id {self.display_id} exceeds 16-bit XSSF wire limit")
        if not (1 <= self.width <= MAX_DISPLAY_DIMENSION and 1 <= self.height <= MAX_DISPLAY_DIMENSION):
            raise ValueError(f"invalid display geometry {self.width}x{self.height}")
        if not (1 <= self.scale <= 4):
            raise ValueError(f"invalid display scale {self.scale} (expected 1..=4)")
        if not (3000 <= self.refresh_centihz <= 12_000):
            raise ValueError(f"invalid refresh_centihz {self.refresh_centihz} (expected 3000..=12000)")


@dataclass(frozen=True)
class MultiOsProfile:
    """Canonical Apple simulator OS profile."""

    os_kind: str
    display_name: str
    coresim_platform: str
    device_type_prefix: str
    runtime_prefix: str
    asset_type: str
    macho_platform_code: int
    default_product_class: str
    shell_services: tuple[str, ...]
    paired_companion_os: str | None
    displays: tuple[DisplaySurfaceProfile, ...]

    def validate(self) -> None:
        if not self.displays:
            raise ValueError(f"{self.os_kind}: displays cannot be empty")
        seen_ids: set[int] = set()
        has_primary = False
        for disp in self.displays:
            disp.validate()
            if disp.display_id == PRIMARY_DISPLAY_ID and disp.kind in ("primary", "vision_shared_space"):
                has_primary = True
            if disp.display_id in seen_ids:
                raise ValueError(f"{self.os_kind}: duplicate display_id {disp.display_id}")
            seen_ids.add(disp.display_id)
        if not has_primary:
            raise ValueError(f"{self.os_kind}: primary display_id=0 missing")


CANONICAL_PROFILES: dict[str, MultiOsProfile] = {
    "ios": MultiOsProfile(
        os_kind="ios",
        display_name="iOS",
        coresim_platform="iOS",
        device_type_prefix="com.apple.CoreSimulator.SimDeviceType.iPhone-",
        runtime_prefix="com.apple.CoreSimulator.SimRuntime.iOS-",
        asset_type="com.apple.MobileAsset.iOSSimulatorRuntime",
        macho_platform_code=MACHO_PLATFORM_IOS_SIM,
        default_product_class="N94AP",
        shell_services=OS_SHELL_PROCESSES["ios"],
        paired_companion_os=None,
        displays=(DisplaySurfaceProfile(0, "primary", "LCD", 1170, 2532, 3, 6000),),
    ),
    "ipados": MultiOsProfile(
        os_kind="ipados",
        display_name="iPadOS",
        coresim_platform="iOS",
        device_type_prefix="com.apple.CoreSimulator.SimDeviceType.iPad-",
        runtime_prefix="com.apple.CoreSimulator.SimRuntime.iOS-",
        asset_type="com.apple.MobileAsset.iOSSimulatorRuntime",
        macho_platform_code=MACHO_PLATFORM_IOS_SIM,
        default_product_class="J720AP",
        shell_services=OS_SHELL_PROCESSES["ipados"],
        paired_companion_os=None,
        displays=(
            DisplaySurfaceProfile(0, "primary", "LCD", 2064, 2752, 2, 12_000),
            DisplaySurfaceProfile(1, "external", "External", 1920, 1080, 1, 6000),
        ),
    ),
    "tvos": MultiOsProfile(
        os_kind="tvos",
        display_name="tvOS",
        coresim_platform="tvOS",
        device_type_prefix="com.apple.CoreSimulator.SimDeviceType.Apple-TV-",
        runtime_prefix="com.apple.CoreSimulator.SimRuntime.tvOS-",
        asset_type="com.apple.MobileAsset.tvOSSimulatorRuntime",
        macho_platform_code=MACHO_PLATFORM_TVOS_SIM,
        default_product_class="J305AP",
        shell_services=OS_SHELL_PROCESSES["tvos"],
        paired_companion_os=None,
        displays=(DisplaySurfaceProfile(0, "primary", "TVOut", 1920, 1080, 1, 6000),),
    ),
    "watchos": MultiOsProfile(
        os_kind="watchos",
        display_name="watchOS",
        coresim_platform="watchOS",
        device_type_prefix="com.apple.CoreSimulator.SimDeviceType.Apple-Watch-",
        runtime_prefix="com.apple.CoreSimulator.SimRuntime.watchOS-",
        asset_type="com.apple.MobileAsset.watchOSSimulatorRuntime",
        macho_platform_code=MACHO_PLATFORM_WATCHOS_SIM,
        default_product_class="N217bAP",
        shell_services=OS_SHELL_PROCESSES["watchos"],
        paired_companion_os="ios",
        displays=(DisplaySurfaceProfile(0, "primary", "LCD", 416, 496, 2, 6000),),
    ),
    "visionos": MultiOsProfile(
        os_kind="visionos",
        display_name="visionOS",
        coresim_platform="xrOS",
        device_type_prefix="com.apple.CoreSimulator.SimDeviceType.Apple-Vision-",
        runtime_prefix="com.apple.CoreSimulator.SimRuntime.xrOS-",
        asset_type="com.apple.MobileAsset.xrOSSimulatorRuntime",
        macho_platform_code=MACHO_PLATFORM_VISIONOS_SIM,
        default_product_class="N301AP",
        shell_services=OS_SHELL_PROCESSES["visionos"],
        paired_companion_os=None,
        displays=(
            DisplaySurfaceProfile(0, "vision_shared_space", "LCD", 2560, 1440, 2, 9000),
            DisplaySurfaceProfile(1, "vision_right_eye", "VisionRightEye", 2560, 1440, 2, 9000),
        ),
    ),
}


def resolve_profile(raw_os: str) -> MultiOsProfile:
    """Resolve canonical OS identifier (`ios`, `ipados`, `tvos`, `watchos`, `visionos` / `xros`)."""
    norm = raw_os.strip().lower()
    if norm in ("xros", "vision"):
        norm = "visionos"
    elif norm in ("iphoneos",):
        norm = "ios"
    if norm not in CANONICAL_PROFILES:
        raise ValueError(f"unknown simulator OS platform {raw_os!r}")
    profile = CANONICAL_PROFILES[norm]
    profile.validate()
    return profile


def _validate_uuid(raw: str, field: str) -> str:
    parsed = uuid.UUID(raw.strip())
    return str(parsed).upper()


@dataclass(frozen=True)
class PairedCompanionWiring:
    """NanoRegistry bridge specification coupling a watchOS simulator with a paired iPhone simulator."""

    pair_id: str
    iphone_udid: str
    watch_udid: str
    nanoregistry_socket: Path
    active: bool = True

    def validate(self) -> None:
        _validate_uuid(self.pair_id, "pair_id")
        iphone = _validate_uuid(self.iphone_udid, "iphone_udid")
        watch = _validate_uuid(self.watch_udid, "watch_udid")
        if iphone == watch:
            raise ValueError("iphone_udid and watch_udid must be distinct")
        if not self.nanoregistry_socket.is_absolute():
            raise ValueError(f"nanoregistry_socket must be absolute, got {self.nanoregistry_socket}")


@dataclass(frozen=True)
class MultiOsBringupPlan:
    """Complete multi-OS bringup plan uniting OS profile, surface routing, pairing, and host readiness."""

    os_kind: str
    udid: str
    host_arch: str
    guest_arch: str
    execution_backend: str
    session_socket_dir: Path
    runtime_root: Path | None
    runtime_version: str
    runtime_build: str | None
    environment: dict[str, str]
    display_routes: list[dict[str, Any]]
    serve_display_endpoints: list[str]
    paired_companion: dict[str, Any] | None
    truthful_refusal: str | None


def classify_matrix_cell(host_arch: str, guest_arch: str) -> tuple[int, str]:
    """Classify `(host_arch, guest_arch)` into Cross-Arch Matrix cell number and default backend."""
    h = "x86_64" if host_arch.lower() in ("x86_64", "amd64", "x64") else "arm64"
    g = "x86_64" if guest_arch.lower() in ("x86_64", "amd64", "x64") else "arm64"
    table = {
        ("x86_64", "x86_64"): (1, "native_darling"),
        ("arm64", "x86_64"): (2, "fex_usermode"),
        ("arm64", "arm64"): (3, "native_darling"),
        ("x86_64", "arm64"): (4, "mldr_arm64_jit"),
    }
    return table[(h, g)]


def build_bringup_plan(
    *,
    os_kind: str,
    udid: str,
    host_arch: str,
    guest_arch: str,
    session_socket_dir: Path,
    runtime_root: Path | None = None,
    companion_iphone_udid: str | None = None,
    companion_watch_udid: str | None = None,
    pair_id: str | None = None,
    backend_override: str | None = None,
) -> MultiOsBringupPlan:
    """Build and validate a deterministic multi-OS bringup plan + truthful runtime readiness probe."""
    profile = resolve_profile(os_kind)
    norm_udid = _validate_uuid(udid, "udid")
    sock_dir = session_socket_dir.expanduser()
    if not sock_dir.is_absolute():
        raise ValueError(f"session_socket_dir must be absolute, got {sock_dir}")

    _cell_num, default_backend = classify_matrix_cell(host_arch, guest_arch)
    backend = backend_override or default_backend

    routes: list[dict[str, Any]] = []
    serve_endpoints: list[str] = []
    for disp in profile.displays:
        routes.append({
            "display_id": disp.display_id,
            "kind": disp.kind,
            "label": disp.label,
            "width": disp.width,
            "height": disp.height,
            "scale": disp.scale,
            "refresh_centihz": disp.refresh_centihz,
            "host_display_socket": str(sock_dir / disp.socket_filename()),
            "host_shm_path": str(sock_dir / disp.shm_filename()),
        })
        serve_endpoints.append(f"/ws?display_id={disp.display_id}")

    env: dict[str, str] = {
        "SIMULATOR_RUNTIME_PLATFORM": profile.coresim_platform,
        "SIMULATOR_PRODUCT_CLASS": profile.default_product_class,
        "SIMULATOR_UDID": norm_udid,
        "SIMULATOR_ARCHS": "arm64" if guest_arch.lower() in ("arm64", "aarch64") else "x86_64",
        "XSIM_GUEST_BACKEND": backend,
        "XSIM_DISPLAY_ROUTES": json.dumps(routes, separators=(",", ":")),
    }

    pairing_dict: dict[str, Any] | None = None
    if profile.os_kind == "watchos":
        if companion_watch_udid is not None:
            raise ValueError("watchos pairing takes companion_iphone_udid, not companion_watch_udid")
        if companion_iphone_udid is None:
            raise ValueError("watchos bringup requires --companion-iphone-udid (paired iPhone session)")
        resolved_pair = _validate_uuid(pair_id or str(uuid.uuid5(uuid.NAMESPACE_DNS, norm_udid)), "pair_id")
        wiring = PairedCompanionWiring(
            pair_id=resolved_pair,
            iphone_udid=_validate_uuid(companion_iphone_udid, "companion_iphone_udid"),
            watch_udid=norm_udid,
            nanoregistry_socket=sock_dir / "nanoregistry.sock",
        )
        companion_target = wiring.iphone_udid
    elif profile.os_kind == "ios":
        if companion_iphone_udid is not None:
            raise ValueError("ios pairing takes companion_watch_udid, not companion_iphone_udid")
        if companion_watch_udid is not None:
            resolved_pair = _validate_uuid(pair_id or str(uuid.uuid5(uuid.NAMESPACE_DNS, norm_udid)), "pair_id")
            wiring = PairedCompanionWiring(
                pair_id=resolved_pair,
                iphone_udid=norm_udid,
                watch_udid=_validate_uuid(companion_watch_udid, "companion_watch_udid"),
                nanoregistry_socket=sock_dir / "nanoregistry.sock",
            )
            companion_target = wiring.watch_udid
        else:
            wiring = None
            companion_target = ""
    else:
        if companion_iphone_udid is not None or companion_watch_udid is not None:
            raise ValueError(f"{profile.os_kind} does not support Watch+iPhone companion pairing")
        wiring = None
        companion_target = ""

    if wiring is not None:
        wiring.validate()
        pairing_dict = {
            "pair_id": wiring.pair_id,
            "iphone_udid": wiring.iphone_udid,
            "watch_udid": wiring.watch_udid,
            "nanoregistry_socket": str(wiring.nanoregistry_socket),
            "active": wiring.active,
        }
        env["XSIM_PAIR_ID"] = wiring.pair_id
        env["XSIM_PAIRED_COMPANION_UDID"] = companion_target
        env["XSIM_NANOREGISTRY_SOCKET"] = str(wiring.nanoregistry_socket)

    runtime_version = "unverified"
    runtime_build: str | None = None
    refusal: str | None = None
    if runtime_root is None:
        refusal = (
            f"ENOTSUP: no {profile.display_name} RuntimeRoot supplied; pass --runtime-root or stage via "
            "XSIM_RUNTIMES_DIR (Rule 2 truthful refusal)"
        )
    else:
        sysver = runtime_root / "System/Library/CoreServices/SystemVersion.plist"
        if not sysver.is_file():
            refusal = f"ENOENT: missing SystemVersion.plist under {runtime_root}"
        else:
            sv = plistlib.loads(sysver.read_bytes())
            runtime_version = str(sv.get("ProductVersion", "unknown"))
            runtime_build = str(sv.get("ProductBuildVersion", ""))
            dyld_sim = runtime_root / "usr/lib/dyld_sim"
            if not dyld_sim.is_file():
                refusal = f"ENOENT: missing usr/lib/dyld_sim under {runtime_root}"

    return MultiOsBringupPlan(
        os_kind=profile.os_kind,
        udid=norm_udid,
        host_arch=host_arch,
        guest_arch=guest_arch,
        execution_backend=backend,
        session_socket_dir=sock_dir,
        runtime_root=runtime_root,
        runtime_version=runtime_version,
        runtime_build=runtime_build,
        environment=env,
        display_routes=routes,
        serve_display_endpoints=serve_endpoints,
        paired_companion=pairing_dict,
        truthful_refusal=refusal,
    )


def plan_to_jsonable(plan: MultiOsBringupPlan) -> dict[str, Any]:
    """Serialize [`MultiOsBringupPlan`] cleanly with stringified paths."""
    raw = asdict(plan)
    raw["session_socket_dir"] = str(plan.session_socket_dir)
    raw["runtime_root"] = str(plan.runtime_root) if plan.runtime_root is not None else None
    return raw


def main() -> int:
    parser = argparse.ArgumentParser(description="Multi-OS Simulator Bringup Harness")
    parser.add_argument("--os", default="all", help="OS target (ios|ipados|tvos|watchos|visionos|all)")
    parser.add_argument("--host-arch", default=os.uname().machine, help="Host Linux arch")
    parser.add_argument("--guest-arch", default="arm64", help="Guest simulator arch (arm64|x86_64)")
    parser.add_argument("--backend", help="Optional explicit backend override")
    parser.add_argument("--udid", help="Device UUID (auto-generated deterministic UUID if omitted)")
    parser.add_argument("--companion-iphone-udid", help="Paired iPhone UUID for watchOS bringup")
    parser.add_argument("--companion-watch-udid", help="Optional paired Watch UUID for iOS bringup")
    parser.add_argument("--pair-id", help="Optional Watch+iPhone pair UUID")
    parser.add_argument(
        "--session-socket-dir",
        type=Path,
        default=Path("/run/xsim/session-preview"),
        help="Absolute host/container IPC socket directory",
    )
    parser.add_argument("--runtime-root", type=Path, help="Optional extracted/mounted RuntimeRoot path")
    args = parser.parse_args()

    targets = list(CANONICAL_PROFILES.keys()) if args.os == "all" else [resolve_profile(args.os).os_kind]
    default_iphone = args.companion_iphone_udid or str(
        uuid.uuid5(uuid.NAMESPACE_DNS, "xsim-paired-iphone-preview")
    ).upper()

    results: list[dict[str, Any]] = []
    for target in targets:
        dev_udid = args.udid or str(uuid.uuid5(uuid.NAMESPACE_DNS, f"xsim-preview-{target}")).upper()
        companion_iphone = default_iphone if target == "watchos" else None
        companion_watch = args.companion_watch_udid if target == "ios" else None
        plan = build_bringup_plan(
            os_kind=target,
            udid=dev_udid,
            host_arch=args.host_arch,
            guest_arch=args.guest_arch,
            session_socket_dir=args.session_socket_dir,
            runtime_root=args.runtime_root,
            companion_iphone_udid=companion_iphone,
            companion_watch_udid=companion_watch,
            pair_id=args.pair_id,
            backend_override=args.backend,
        )
        results.append(plan_to_jsonable(plan))

    print(json.dumps({"plans": results}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
