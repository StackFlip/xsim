#!/usr/bin/env python3
"""xsim container boot supervisor."""

from __future__ import annotations

import argparse
import concurrent.futures
import contextlib
import hashlib
import json
import os
import plistlib
import resource
import stat
import subprocess
import sys
import time
import uuid
from collections.abc import Callable, Sequence
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING or __package__:
    from . import in_container_boot_readiness as _readiness
else:
    import in_container_boot_readiness as _readiness

ShmCache = _readiness.ShmCache
DEFAULT_DEFERRED_TIMEOUT_S = _readiness.DEFAULT_DEFERRED_TIMEOUT_S
MAX_POLL_TIMEOUT_S = _readiness.MAX_POLL_TIMEOUT_S
HOME_WAIT_DIAG_S = _readiness.HOME_WAIT_DIAG_S
DEFERRED_WALLPAPER_SETTLE_DELAY_S = _readiness.DEFERRED_WALLPAPER_SETTLE_DELAY_S
DEFERRED_NO_WALLPAPER_FALLBACK_S = _readiness.DEFERRED_NO_WALLPAPER_FALLBACK_S
_sample_shm_ratios = _readiness._sample_shm_ratios
_shm_has_home_ui = _readiness._shm_has_home_ui
_shm_has_full_wallpaper = _readiness._shm_has_full_wallpaper
_should_trigger_deferred_jobs = _readiness._should_trigger_deferred_jobs
run_darling = _readiness.run_darling

CONTAINER_SOCKET_MOUNT = "/run/xsim"
CONTAINER_RUNTIME_MOUNT = "/ios-mount"
CONTAINER_SESSION_MOUNT = "/var/lib/xsim/session"
CONTAINER_PREFIX_MOUNT = "/var/lib/xsim/session/prefix"
CONTAINER_CORESIM_MOUNT = "/var/lib/xsim/coresim"
CONTAINER_PREPARED_MOUNT = "/var/lib/xsim/prepared"
CONTAINER_OVERLAY_MOUNT = "/var/lib/xsim/overlay"
CONTAINER_DYLD_CACHE_MOUNT = "/var/lib/xsim/dyld-cache"

CONFIGD_HOST_ADAPTER_LABEL = "org.xsim.configd-host"
CONFIGD_HOST_BIN_CONTAINER = "/usr/local/libexec/xsim/networking/xsim_configd_host"
MDNS_BRIDGE_BIN_CONTAINER = "/usr/local/libexec/xsim/networking/xsim_mdns_bridge"
NETWORKING_L2_SYMLINK_JOBS = (
    "com.apple.configd_sim",
    "com.apple.trustd",
    "com.apple.securityd",
    "com.apple.distnoted.xpc.daemon",
)


ZONEINFO_CONTAINER_DIR = _readiness.ZONEINFO_CONTAINER_DIR
FALLBACK_TZ = _readiness.FALLBACK_TZ
is_valid_tz_name = _readiness.is_valid_tz_name
resolve_host_tz = _readiness.resolve_host_tz
stage_timezone = _readiness.stage_timezone
_ensure_owned_uid_gid = _readiness._ensure_owned_uid_gid


def read_cgroup_memory_limit_bytes() -> int | None:
    with contextlib.suppress(OSError):
        raw = Path("/sys/fs/cgroup/memory.max").read_text().strip()
        if raw.isdigit():
            return int(raw)
    return None


def darwin_path(container_path: str) -> str:
    if not container_path.startswith("/"):
        raise ValueError(f"Expected absolute container path, got {container_path!r}")
    return f"/Volumes/SystemRoot{container_path}"


def _account(name: str, uid: str, gecos: str, home: str, shell: str) -> tuple[str, str, dict[str, str]]:
    return (
        name,
        uid,
        {
            "passwd": f"{name}:*:{uid}:{uid}:{gecos}:{home}:{shell}",
            "master.passwd": f"{name}:*:{uid}:{uid}::0:0:{gecos}:{home}:{shell}",
            "group": f"{name}:*:{uid}:",
        },
    )


_NOLOGIN = "/usr/bin/false"
SYSTEM_ACCOUNTS: tuple[tuple[str, str, dict[str, str]], ...] = (
    _account("xsim", "1000", "Host service account", "/home/xsim", "/bin/bash"),
    _account("_iconservices", "240", "IconServices", "/var/empty", _NOLOGIN),
    _account("_trustd", "282", "Trust Evaluation Agent", "/var/empty", _NOLOGIN),
    _account("_securityd", "64", "securityd", "/var/empty", _NOLOGIN),
    _account("_distnote", "241", "DistNote", "/var/empty", _NOLOGIN),
    _account("_locationd", "205", "Location Services", "/var/db/locationd", _NOLOGIN),
)

REWRITTEN_BASE_JOBS = (
    "com.apple.notifyd",
    "com.apple.cfprefsd.xpc.daemon",
    "com.apple.cfprefsd.xpc.daemon.system",
    "com.apple.containermanagerd",
    "com.apple.containermanagerd.system",
    "com.apple.lsd",
    "com.apple.diagnosticd",
    "com.apple.mobile.installd",
    # SpringBoard routes Delete App through InstallCoordination before installd.
    "com.apple.installcoordinationd",
)

# containermanagerd.system stays on demand. Both container managers create folders in Containers/Staging, and
# containermanagerd empties that folder as it starts: starting them together can lose the folder lsd is waiting for.
BOOTSTRAP_DEPENDENCIES = (
    "com.apple.cfprefsd.xpc.daemon",
    "com.apple.containermanagerd",
    "com.apple.lsd",
)

CORE_SYMLINK_JOBS = (
    "com.apple.systemstatusd",
    "com.apple.iconservices.iconservicesagent",
    "com.apple.PosterBoard",
    "com.apple.pluginkit.pkd",
    "com.apple.FileCoordination",
    *NETWORKING_L2_SYMLINK_JOBS,
)

DEFERRED_SYMLINK_JOBS = (
    "com.apple.assetsd",
    "com.apple.tccd",
    "com.apple.pasteboard.pasted",
    "com.apple.contactsd",
    "com.apple.ABDatabaseDoctor",
    "com.apple.accountsd",
    "com.apple.searchd",
)

DEFERRED_ONDEMAND_JOBS = (
    "com.apple.geod",
    "com.apple.locationd",
    "com.apple.navd",
    "com.apple.sleepd",
)

FULL_ONLY_SYMLINK_JOBS = (
    "com.apple.geod",
    "com.apple.chronod",
    "com.apple.locationd",
    "com.apple.navd",
    "com.apple.nanoregistryd",
    "com.apple.swcd",
    "com.apple.dmd",
    "com.apple.AppSSODaemon",
    "com.apple.Safari.SafeBrowsing.Service",
    "com.apple.fontservicesd",
    "com.apple.TextInput.kbd",
    "com.apple.webprivacyd",
    "com.apple.Safari.History",
    "com.apple.managedconfiguration.profiled",
    "com.apple.sleepd",
    "com.apple.photos.ImageConversionService",
    "com.apple.photos.VideoConversionService",
)

FULL_EAGER_SYMLINK_JOBS = ()

FULL_ONDEMAND_EAGER_JOBS = ("com.apple.fontservicesd",)

FULL_UI_JOBS = (
    "com.apple.iconservices.iconservicesagent",
    "com.apple.PosterBoard",
)

FIRST_FRAME_JOB = "com.apple.chronod"
MIGRATION_JOBS = ("com.apple.tccd", "com.apple.managedconfiguration.profiled", "com.apple.accountsd")
BACKGROUND_PROGRAMS = (
    "chronod",
    "Spotlight",
    "WidgetRenderer_Default",
    "geod",
    "navd",
    "sleepd",
    "assetsd",
    "searchd",
    "contactsd",
    "NewsToday2",
    "CalendarWidgetExtension",
    "GeneralMapsWidget",
    "PhotosReliveWidget",
    "ABDatabaseDoctor",
    "ImageConversionService",
    "VideoConversionService",
)

FULL_OPTIONAL_ONDEMAND_JOBS = (
    "com.apple.CoreAuthentication.daemon",
    "com.apple.logd",
    # Collects the texts of log messages for logd. Without them, `log show` prints "compose failure".
    "com.apple.logd_helper",
    # SpringBoard connects only at its start.
    "com.apple.liveactivitiesd",
)

DEFERRED_OPTIONAL_ONDEMAND_JOBS = (
    "com.apple.usernotificationsd",
    # Public frameworks of apps ask for these. Registering all of Apple's services costs over 1 GB of memory.
    "com.apple.DragUI.druid",
    "com.apple.accessibility.axassetsd",
    "com.apple.akd",
    "com.apple.calaccessd",
    "com.apple.corespotlightservice",
    "com.apple.healthd",
    "com.apple.mediaremoted",
    "com.apple.nsurlsessiond",
    "com.apple.remindd",
    "com.apple.sharingd",
    "com.apple.storekitd",
)

FULL_DEFERRED_SYMLINK_JOBS = tuple(
    label
    for label in FULL_ONLY_SYMLINK_JOBS
    if label not in FULL_EAGER_SYMLINK_JOBS + FULL_ONDEMAND_EAGER_JOBS + DEFERRED_ONDEMAND_JOBS + (FIRST_FRAME_JOB,)
)

UI_JOBS = (
    "com.apple.runningboardd",
    "com.apple.backboardd",
    "com.apple.SpringBoard",
)

DEVICE_DATA_DIRS = (
    "tmp",
    "var/run",
    "var/db/lsd",
    "Library/Logs",
    "Library/Logs/DiagnosticReports",
    "Library/Preferences/Logging",
    "Library/Preferences/Logging/Subsystems",
    "Library/MobileInstallation",
    "Library/MobileInstallation/BackedUpState",
    "Library/MobileInstallation/Journal",
    "Library/MobileInstallation/LaunchServicesOperations",
    "Library/Caches",
    "Library/Logs/MobileInstallation",
    "Library/Application Support/Simulator",
    "var/db/com.apple.dt.automationmode",
    "Containers",
    "private/var/protected/trustd/private",
    "Library/Keychains/Analytics",
    "Library/Caches/locationd",
    "private/var/root/Library/Caches/locationd",
    "private/var/db/locationd",
    "Library/Caches/GeoServices/Navd",
)

SIM_BRIDGE_DYLIBS = (
    "XsimXPCShmemSim.dylib",
    "XsimIOSurfaceHostSim.dylib",
    "XsimHIDHostSim.dylib",
    "XsimRuntimeHostInitSim.dylib",
    "XsimCASoftwareSim.dylib",
)

METAL_SIM_BRIDGE_DYLIB = "XsimMetalHostSim.dylib"
METAL_SERVICE_NAME = "com.apple.metal.simulator"
ICONS_CACHE_REL = Path(
    "Containers/Shared/SystemGroup/systemgroup.com.apple.lsd.iconscache/Library/Caches/com.apple.IconsCache"
)

HOME_KEYS = ("HOME", "CFFIXED_USER_HOME", "TMPDIR")
RUNTIME_JOB_DIRS = ("System/Library/LaunchDaemons", "System/Library/LaunchAngels")


_STALE_RUN_SOCKETS = ("mDNSResponder", "shellspawn.sock")


def _unlink_stale_run_entries(run_dir: Path) -> None:
    for sock_name in _STALE_RUN_SOCKETS:
        with contextlib.suppress(OSError):
            (run_dir / sock_name).unlink()


def ensure_prefix_accounts(prefix: Path) -> list[str]:
    etc_dir = prefix / "private/etc"
    if not (etc_dir / "passwd").is_file():
        subprocess.run(
            ["darling", "--help"],
            env={**os.environ, "DPREFIX": str(prefix)},
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )

    updated: list[str] = []
    for fname in ("passwd", "master.passwd", "group"):
        path = etc_dir / fname
        if not path.is_file():
            continue
        original = text = path.read_text()
        if fname != "group" and ":/bin/zsh" in text:
            text = text.replace(":/bin/zsh", ":/bin/sh")
            updated.append(f"{fname}:shell->sh")
        fields = [line.split(":") for line in text.splitlines()]
        names = {row[0] for row in fields if len(row) > 2}
        ids = {row[2] for row in fields if len(row) > 2}
        for name, uid, entries in SYSTEM_ACCOUNTS:
            if name in names or uid in ids:
                continue
            if text and not text.endswith("\n"):
                text += "\n"
            text += entries[fname] + "\n"
            names.add(name)
            ids.add(uid)
            updated.append(f"{fname}:{name}")
        if text != original:
            path.write_text(text)

    resolv_src = Path("/etc/resolv.conf")
    resolv_dst = etc_dir / "resolv.conf"
    if resolv_src.is_file():
        src_bytes = resolv_src.read_bytes()
        if resolv_dst.is_symlink():
            resolv_dst.unlink()
        if not resolv_dst.is_file() or resolv_dst.read_bytes() != src_bytes:
            resolv_dst.write_bytes(src_bytes)
            os.chmod(resolv_dst, 0o644)

    # darlingClassifyPrefix checks both var directories with lstat().
    for base_rel in ("private/var", "var"):
        var_base = prefix / base_rel
        if var_base.is_symlink() or (var_base.exists() and not var_base.is_dir()):
            var_base.unlink()
        for subdir in ("run", "log", "tmp"):
            sub_dir = var_base / subdir
            if sub_dir.is_symlink() or (sub_dir.exists() and not sub_dir.is_dir()):
                sub_dir.unlink()
            sub_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(var_base / "run", 0o777)
        os.chmod(var_base / "tmp", 0o1777)
        _unlink_stale_run_entries(var_base / "run")

    path = prefix / "private/var/db/launchd.db/com.apple.launchd/overrides.plist"
    path.parent.mkdir(parents=True, exist_ok=True)
    existing = plistlib.loads(path.read_bytes()) if path.is_file() else {}
    if not isinstance(existing, dict):
        existing = {}
    disabled = (
        "org.darlinghq.iokitd",
        "com.apple.mediaremoted",
        "com.apple.usernoted",
        "com.apple.locationd",
        "com.apple.coreservices.launchservicesd",
        # Only macOS programs use these two. securityd needs root, and crashes on ARM64.
        "com.apple.configd",
        "com.apple.securityd",
        "org.darlinghq.hostcerts",
        "com.darlinghq.settingsd",
        "org.darlinghq.eventmonitor",
        "com.apple.aslmanager",
        "com.apple.syslogd",
    )
    desired = {label: {"Disabled": True} for label in disabled}
    overrides = existing | desired
    if overrides != existing:
        path.write_bytes(plistlib.dumps(overrides, sort_keys=False))
        os.chmod(path, 0o644)

    return updated


def ensure_networking_writable_dirs(data_dir: Path) -> None:
    specs: tuple[tuple[str, int], ...] = (
        ("private/var/protected/trustd/private", 2),
        ("Library/Keychains/Analytics", 2),
        ("Library/Caches/locationd", 1),
        ("private/var/root/Library/Caches/locationd", 1),
        ("private/var/db/locationd", 1),
        ("Library/Caches/GeoServices/Navd", 2),
    )
    for rel, tail_writable_count in specs:
        cur = data_dir
        parts = Path(rel).parts
        writable_start = len(parts) - tail_writable_count
        for idx, part in enumerate(parts):
            cur = cur / part
            cur.mkdir(exist_ok=True)
            if idx >= writable_start:
                os.chmod(cur, 0o777)
            else:
                mode = stat.S_IMODE(cur.stat().st_mode)
                if (mode & 0o755) != 0o755:
                    os.chmod(cur, mode | 0o755)


def ensure_device_data(data_dir: Path) -> None:
    for rel in DEVICE_DATA_DIRS:
        (data_dir / rel).mkdir(parents=True, exist_ok=True)
    ensure_networking_writable_dirs(data_dir)
    prefs_dir = data_dir / "Library/Preferences"
    prefs_dir.mkdir(parents=True, exist_ok=True)
    defaults: tuple[tuple[str, dict[str, object]], ...] = (
        # Set the locale before PosterBoard starts.
        (".GlobalPreferences.plist", {"AppleLocale": "en_US", "AppleLanguages": ["en-US"]}),
        (
            "com.apple.assistant.support.plist",
            {
                "Assistant Enabled": False,
                "Dictation Enabled": False,
                "Dictation SLS Enabled": False,
                "Offline Dictation Status": {},
                "Session Language": "en-US",
            },
        ),
        (
            "com.apple.assistant.backedup.plist",
            {"Session Language": "en-US"},
        ),
    )
    for filename, payload in defaults:
        plist_path = prefs_dir / filename
        if not plist_path.exists():
            plist_path.write_bytes(plistlib.dumps(payload, fmt=plistlib.FMT_BINARY))
            os.chmod(plist_path, 0o644)
    _readiness.set_application_accessibility(prefs_dir, Path(CONTAINER_PREPARED_MOUNT))
    warning = data_dir / "var/run/memory_warning_simulation"
    if not warning.exists():
        warning.touch(mode=0o644)


def _strip_acl_xattrs(target: Path) -> None:
    for attr in ("system.posix_acl_access", "system.posix_acl_default"):
        with contextlib.suppress(OSError):
            os.removexattr(target, attr, follow_symlinks=False)


def ensure_icons_cache_ownership(data_dir: Path) -> bool:
    cache_dir = data_dir / ICONS_CACHE_REL
    if not cache_dir.is_dir() or cache_dir.is_symlink():
        return False
    euid = os.geteuid()
    is_root = euid == 0
    owner = (240, 1000) if is_root else (euid, os.getegid())
    mode = 0o775 if is_root else 0o700
    stamp = cache_dir.parent / ".xsim-icons-owned"
    if stamp.is_file():
        st = cache_dir.stat()
        if (st.st_uid, st.st_gid) == owner and stat.S_IMODE(st.st_mode) == mode:
            return True
    if is_root:
        subprocess.run(["chown", "-Rh", "240:1000", str(cache_dir)], check=True)
    _strip_acl_xattrs(cache_dir)
    with contextlib.suppress(PermissionError):
        os.chmod(cache_dir, mode)
    for root, dirnames, filenames in os.walk(cache_dir, followlinks=False):
        root_path = Path(root)
        for name in dirnames:
            dpath = root_path / name
            _strip_acl_xattrs(dpath)
            if not dpath.is_symlink() and dpath.is_dir():
                with contextlib.suppress(PermissionError):
                    os.chmod(dpath, 0o775)
        for name in filenames:
            fpath = root_path / name
            _strip_acl_xattrs(fpath)
            if not fpath.is_symlink() and fpath.is_file():
                with contextlib.suppress(PermissionError):
                    os.chmod(fpath, 0o664)
    stamp.write_text("1\n", encoding="utf-8")
    if is_root:
        with contextlib.suppress(PermissionError):
            os.chown(stamp, 240, 1000)
    with contextlib.suppress(PermissionError):
        os.chmod(stamp, 0o664)
    return True


def resolve_job_plist(runtime_root: Path, label: str) -> Path:
    filename = f"{label}.plist"
    for rel in RUNTIME_JOB_DIRS:
        candidate = runtime_root / rel / filename
        if candidate.is_file() or candidate.is_symlink():
            return candidate
    raise FileNotFoundError(f"Original job plist {filename} not found under {runtime_root}")


def build_base_environment(
    *,
    runtime_root: Path,
    coresim_root: Path,
    manifest: dict,
    data_darwin: str,
    host_home_darwin: str,
    udid: str,
    dyld_cache_darwin: str | None,
    host_tz: str | None = None,
) -> dict[str, str]:
    overlay_darwin = darwin_path(CONTAINER_OVERLAY_MOUNT)
    coresim_darwin = darwin_path(CONTAINER_CORESIM_MOUNT)
    label = f"org.xsim.device.{udid}.launchd_sim"

    env: dict[str, str] = {
        "DYLD_ROOT_PATH": overlay_darwin,
        "IPHONE_SIMULATOR_ROOT": overlay_darwin,
        "SIMULATOR_ROOT": overlay_darwin,
        "DYLD_FALLBACK_FRAMEWORK_PATH": f"{overlay_darwin}/System/Library/Frameworks",
        "DYLD_FALLBACK_LIBRARY_PATH": f"{overlay_darwin}/usr/lib",
        "PATH": ":".join(
            f"{overlay_darwin}{suffix}" for suffix in ("/usr/bin", "/bin", "/usr/sbin", "/sbin", "/usr/local/bin")
        ),
        "HOME": data_darwin,
        "CFFIXED_USER_HOME": data_darwin,
        "SIMULATOR_SHARED_RESOURCES_DIRECTORY": data_darwin,
        "IPHONE_SHARED_RESOURCES_DIRECTORY": data_darwin,
        "TMPDIR": f"{data_darwin}/tmp/",
        "SIMULATOR_UDID": udid,
        "SIMULATOR_ARCHS": str(manifest.get("simulator_arch", "x86_64")),
        "SIMULATOR_LOG_ROOT": f"{data_darwin}/Library/Logs",
        "SIMULATOR_HOST_HOME": host_home_darwin,
        "SIMULATOR_MEMORY_WARNINGS": f"{data_darwin}/var/run/memory_warning_simulation",
        "XPC_SIMULATOR_LAUNCHD_NAME": label,
        "SIMULATOR_FRAMEBUFFER_FRAMEWORK": (
            f"{coresim_darwin}/Library/Developer/PrivateFrameworks/CoreSimulator.framework"
            "/Versions/A/Resources/Platforms/iphoneos/Library/PrivateFrameworks"
            "/SimFramebuffer.framework/SimFramebuffer"
        ),
        "SIMULATOR_HID_SYSTEM_MANAGER": (
            f"{coresim_darwin}/Library/Developer/PrivateFrameworks/CoreSimulator.framework"
            "/Versions/A/Resources/Platforms/iphoneos/Library/Frameworks/SimulatorHID.framework"
        ),
        "SIMULATOR_RUNTIME_VERSION": str(manifest.get("runtime_version", "")),
        "SIMULATOR_RUNTIME_BUILD_VERSION": str(manifest.get("runtime_build", "")),
    }
    if host_tz:
        env["TZ"] = host_tz
    if dyld_cache_darwin:
        env["DYLD_SHARED_CACHE_DIR"] = dyld_cache_darwin
        env["DYLD_SHARED_REGION"] = "use"
    env["XSIM_PATH_FROM_ID_WALK_ROOTS"] = (
        f"{CONTAINER_SESSION_MOUNT}:{CONTAINER_OVERLAY_MOUNT}:{CONTAINER_CORESIM_MOUNT}:"
        f"{CONTAINER_PREPARED_MOUNT}:{CONTAINER_DYLD_CACHE_MOUNT}:{CONTAINER_SOCKET_MOUNT}"
    )
    if (Path(CONTAINER_PREPARED_MOUNT) / "ino-index.bin").is_file() or manifest.get("ino_index"):
        env["XSIM_RUNTIME_INO_INDEX"] = f"{CONTAINER_PREPARED_MOUNT}/ino-index.bin"

    bridges = f"{CONTAINER_PREPARED_MOUNT}/bridges"
    env.update(_readiness.own_libraries(Path(bridges), darwin_path(bridges)))

    coresim_meta = manifest["coresim"]
    if selected := os.environ.get("XSIM_DEVICE_TYPE_NAME"):
        if not selected.startswith("iPhone ") or Path(selected).name != selected:
            raise ValueError("Invalid device type name")
        bundle = Path("Library/Developer/CoreSimulator/Profiles/DeviceTypes") / f"{selected}.simdevicetype"
        coresim_meta = {
            **coresim_meta,
            "device_type_name": selected,
            "device_profile_rel": str(bundle / "Contents/Resources/profile.plist"),
        }
    profile_root, profile_darwin = coresim_root, coresim_darwin
    own_devices = Path(CONTAINER_PREPARED_MOUNT) / "devices"
    if (own_devices / coresim_meta["device_profile_rel"]).is_file():
        profile_root, profile_darwin = own_devices, darwin_path(str(own_devices))
    profile_path = profile_root / coresim_meta["device_profile_rel"]
    profile = plistlib.loads(profile_path.read_bytes())
    native_scale = max(1, int(float(profile["mainScreenScale"])))
    scale_env = os.environ.get("XSIM_DISPLAY_SCALE", "").strip()
    scale = int(scale_env) if scale_env in ("1", "2", "3") else native_scale
    env["SIMULATOR_MAINSCREEN_WIDTH"] = str(max(2, round(int(profile["mainScreenWidth"]) * scale / native_scale)))
    env["SIMULATOR_MAINSCREEN_HEIGHT"] = str(max(2, round(int(profile["mainScreenHeight"]) * scale / native_scale)))
    env["SIMULATOR_MAINSCREEN_SCALE"] = str(scale)
    env["SIMULATOR_MODEL_IDENTIFIER"] = str(profile["modelIdentifier"])
    if "productClass" in profile:
        env["SIMULATOR_PRODUCT_CLASS"] = str(profile["productClass"])
    if "mainScreenHeightDPI" in profile:
        env["SIMULATOR_MAINSCREEN_PITCH"] = f"{float(profile['mainScreenHeightDPI']):f}"
    caps_path = profile_path.with_name("capabilities.plist")
    if caps_path.is_file():
        env["SIMULATOR_CAPABILITIES"] = f"{profile_darwin}/{caps_path.relative_to(profile_root)}"
    if profile.get("supportedFeaturesConditionalOnRuntime", {}).get("com.apple.carplay"):
        ext = f"{data_darwin}/Library/Application Support/Simulator/extended_display.plist"
        env["IPHONE_TVOUT_EXTENDED_PROPERTIES"] = ext
        env["SIMULATOR_EXTENDED_DISPLAY_PROPERTIES"] = ext
    for k, v in profile.get("environment", {}).items():
        env[str(k)] = str(v)

    device_name = str(profile.get("name", coresim_meta.get("device_type_name", "iPhone")))
    env["SIMULATOR_DEVICE_NAME"] = device_name
    cs_ver = str(coresim_meta.get("coresimulator_version", ""))
    if cs_ver:
        dt_name = str(coresim_meta.get("device_type_name", device_name))
        env["SIMULATOR_VERSION_INFO"] = (
            f"CoreSimulator {cs_ver} - Device: {device_name} ({udid.upper()}) - "
            f"Runtime: iOS {env['SIMULATOR_RUNTIME_VERSION']} ({env['SIMULATOR_RUNTIME_BUILD_VERSION']}) - "
            f"DeviceType: {dt_name}"
        )
    return env


def stage_boot_configurations(
    *,
    session_dir: Path,
    runtime_root: Path,
    coresim_root: Path,
    manifest: dict,
    udid: str,
    boot_profile: str,
    dyld_cache_darwin: str | None,
    debug_logs: bool,
    metal_enabled: bool = False,
    metal_target_prog: str = "",
    device_unmigrated: bool = False,
    host_tz: str | None = None,
) -> dict[str, object]:
    session_darwin = darwin_path(CONTAINER_SESSION_MOUNT)
    overlay_darwin = darwin_path(CONTAINER_OVERLAY_MOUNT)
    prepared_darwin = darwin_path(CONTAINER_PREPARED_MOUNT)
    data_darwin = f"{session_darwin}/device/data"
    logs_darwin = f"{session_darwin}/logs"
    host_home_darwin = f"{session_darwin}/host-home"

    base_env = build_base_environment(
        runtime_root=runtime_root,
        coresim_root=coresim_root,
        manifest=manifest,
        data_darwin=data_darwin,
        host_home_darwin=host_home_darwin,
        udid=udid,
        dyld_cache_darwin=dyld_cache_darwin,
        host_tz=host_tz,
    )
    capture_ui_logs = debug_logs or os.environ.get("XSIM_CAPTURE_UI_DAEMON_LOGS") == "1"

    # Launched apps exit at startup without XsimCASoftwareSim.dylib, also under Metal.
    dylibs = (*SIM_BRIDGE_DYLIBS, METAL_SIM_BRIDGE_DYLIB) if metal_enabled else SIM_BRIDGE_DYLIBS
    sim_inject_paths = [f"/Volumes/SystemRoot/usr/local/libexec/xsim/sim-bridge/{name}" for name in dylibs]
    bridges_meta = manifest.get("bridges")
    bridges_dir = Path(CONTAINER_PREPARED_MOUNT) / "bridges"

    def has_bridge(name: str, key: str) -> bool:
        return (bridges_dir / name).is_file() or (isinstance(bridges_meta, dict) and bool(bridges_meta.get(key)))

    fast_fs_name = "XsimFastFsSim.dylib"
    if has_bridge(fast_fs_name, "fast_fs_sim"):
        sim_inject_paths.append(f"{prepared_darwin}/bridges/{fast_fs_name}")
    if has_bridge("XsimSpawnStdioSim.dylib", "spawn_stdio_sim"):
        sim_inject_paths.append(f"{prepared_darwin}/bridges/XsimSpawnStdioSim.dylib")
    sock_root = darwin_path(CONTAINER_SOCKET_MOUNT)
    for lib, socket in (("XsimA11yHostSim.dylib", "a11y"), ("XsimWebInspectorSim.dylib", "webinspector")):
        if (bridges_dir / lib).is_file():
            sim_inject_paths.append(f"{prepared_darwin}/bridges/{lib}")
            base_env[f"XSIM_{socket.upper()}_SOCKET"] = f"{sock_root}/{socket}.sock"
    if (bridges_dir / "XsimNetProxySim.dylib").is_file():
        sim_inject_paths.append(f"{prepared_darwin}/bridges/XsimNetProxySim.dylib")
        base_env["XSIM_NET_ACTIVE_FLAG"] = f"{sock_root}/net-active"
        base_env["XSIM_SERVE_SOCKET"] = f"{sock_root}/serve.sock"
    # An app plays and records in its own process.
    has_audio = has_bridge("XsimAudioHostSim.dylib", "audio_host_sim")
    if has_audio:
        sim_inject_paths.append(f"{prepared_darwin}/bridges/XsimAudioHostSim.dylib")
        base_env["XSIM_AUDIO_HOST_BRIDGE"] = "1"
        base_env["XSIM_AUDIO_SOCKET"] = f"{sock_root}/audio.sock"
    sim_inject = ":".join(sim_inject_paths)
    child_env: dict[str, str] = {
        **{key: value for key, value in base_env.items() if key not in HOME_KEYS},
        "XSIM_IOSURFACE_HOST_BRIDGE": "1",
    }
    # Child keys are locked. An app gets its own container as home.
    child_defaults_env = {
        **{key: base_env[key] for key in HOME_KEYS},
        "DYLD_INSERT_LIBRARIES": sim_inject,
        "XSIM_BG_NICE_PROGS": ",".join(BACKGROUND_PROGRAMS),
    }
    if metal_enabled:
        child_env["XSIM_METAL_HOST_BRIDGE"] = "1"
        cleaned_target = metal_target_prog.strip()
        if cleaned_target:
            child_env["XSIM_METAL_HOST_TARGET_PROG"] = cleaned_target
        # Leave XSIM_CA_SOFTWARE_RENDERER overridable per job.
    else:
        child_env["XSIM_CA_SOFTWARE_RENDERER"] = "1"
    # With a shared cache, launchd_sim itself needs no eager inserts.
    inserts = base_env if dyld_cache_darwin else {**child_env, **child_defaults_env}
    self_env = {**inserts, "XSIM_RUNTIME_HOST_INIT": "0"}
    for flag in ("XSIM_IOSURFACE_DIAG", "XSIM_METAL_DIAG"):
        if os.environ.get(flag) == "1":
            child_env[flag] = "1"
    if debug_logs:
        self_env["ACTIVITY_LOG_STDERR"] = child_env["ACTIVITY_LOG_STDERR"] = "1"
    else:
        # The system log of the daemons costs start time. Apps, extensions and spawned programs write to it.
        self_env["OS_ACTIVITY_MODE"] = "off"

    sim_label = f"org.xsim.device.{udid}.launchd_sim"
    binary_order = str(manifest.get("simulator_arch", "x86_64"))
    deferred_list = list(DEFERRED_SYMLINK_JOBS)
    deferred_optional: list[str] = []
    if boot_profile == "full":
        deferred_optional = [
            label
            for label in DEFERRED_OPTIONAL_ONDEMAND_JOBS
            if (runtime_root / "System/Library/LaunchDaemons" / f"{label}.plist").is_file()
        ]
        deferred_list.extend(FULL_DEFERRED_SYMLINK_JOBS)
        deferred_list.extend(DEFERRED_ONDEMAND_JOBS)
        deferred_list.extend(deferred_optional)
    migration_jobs = [label for label in deferred_list if device_unmigrated and label in MIGRATION_JOBS]
    deferred_list = [label for label in deferred_list if label not in migration_jobs]
    staged: dict[str, object] = {
        "udid": udid,
        "sim_label": sim_label,
        "overlay_darwin": overlay_darwin,
        "session_darwin": session_darwin,
        "data_darwin": data_darwin,
        "boot_profile": boot_profile,
        "self_env": self_env,
        "child_env": child_env,
        "deferred_jobs": deferred_list,
        "first_frame_job": boot_profile == "full",
        "capture_ui_logs": capture_ui_logs,
    }
    manifest_file = Path(CONTAINER_PREPARED_MOUNT) / "prepared-manifest.json"
    inputs = [
        hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        hashlib.sha256(manifest_file.read_bytes()).hexdigest() if manifest_file.is_file() else None,
        manifest,
        udid,
        boot_profile,
        metal_enabled,
        metal_target_prog,
        debug_logs,
        capture_ui_logs,
        device_unmigrated,
        host_tz,
        dyld_cache_darwin,
        os.getenv("XSIM_DEVICE_TYPE_NAME"),
        os.getenv("XSIM_DISPLAY_SCALE"),
        os.getenv("XSIM_IOSURFACE_DIAG"),
        self_env,
        child_env,
        sim_inject,
        binary_order,
        deferred_optional,
        os.geteuid(),
        os.getegid(),
        str(runtime_root),
        str(coresim_root),
    ]
    fingerprint = hashlib.sha256(json.dumps(inputs, sort_keys=True).encode()).hexdigest()
    stamp = session_dir / ".boot-stage"
    spawn_env = {
        "sim_label": sim_label,
        "overlay_darwin": overlay_darwin,
        "helpers_darwin": "/Volumes/SystemRoot/usr/local/libexec/xsim/helpers",
        "liblaunch_sim": f"{overlay_darwin}/usr/lib/system/host/liblaunch_sim.dylib",
        "data_darwin": data_darwin,
        "logs_darwin": logs_darwin,
        "env": {
            **{key: value for key, value in self_env.items() if key != "OS_ACTIVITY_MODE"},
            "DYLD_INSERT_LIBRARIES": sim_inject,
        },
    }
    session_dir.mkdir(parents=True, exist_ok=True)
    spawn_env_path = session_dir / "spawn-env.json"
    spawn_env_path.unlink(missing_ok=True)
    with spawn_env_path.open("x") as stream:
        json.dump(spawn_env, stream, indent=2)
        stream.write("\n")
    os.chmod(spawn_env_path, 0o644)

    if _readiness._stage_matches(stamp, fingerprint):
        return staged
    stamp.unlink(missing_ok=True)

    def load_job(label: str, *, ondemand: bool, run_at_load: bool) -> dict:
        src = resolve_job_plist(runtime_root, label)
        job = plistlib.loads(src.read_bytes())
        if job.get("Label") != label:
            raise ValueError(f"Unexpected Label in {src}: {job.get('Label')!r}")
        if ondemand:
            job["RunAtLoad"] = run_at_load
            job.pop("KeepAlive", None)
            job.pop("StartInterval", None)
        elif run_at_load:
            job["RunAtLoad"] = True
        return job

    def write_plist(dst: Path, payload: dict) -> None:
        dst.write_bytes(plistlib.dumps(payload, sort_keys=False))
        os.chmod(dst, 0o644)

    def write_rewritten_job(
        jobs_dir: Path,
        label: str,
        extra_env: dict[str, str],
        *,
        ondemand: bool = False,
        capture: bool = False,
        run_at_load: bool = False,
    ) -> None:
        verbose = debug_logs or capture
        job = load_job(label, ondemand=ondemand, run_at_load=run_at_load)
        job["RootedSimulatorPath"] = True
        if "Program" in job:
            job["Program"] = overlay_darwin + "/" + str(job["Program"]).lstrip("/")
        if "ProgramArguments" in job and job["ProgramArguments"]:
            job["ProgramArguments"][0] = overlay_darwin + "/" + str(job["ProgramArguments"][0]).lstrip("/")
        merged = {**job.get("EnvironmentVariables", {}), **child_env, **extra_env}
        merged.pop("OS_ACTIVITY_DT_MODE", None)
        if verbose:
            merged.pop("OS_ACTIVITY_MODE", None)
            merged["ACTIVITY_LOG_STDERR"] = "1"
            if debug_logs:
                merged["OBJC_PRINT_EXCEPTIONS"] = "YES"
                merged["OBJC_PRINT_EXCEPTION_THROW"] = "YES"
        else:
            merged["OS_ACTIVITY_MODE"] = "off"
        job["EnvironmentVariables"] = merged
        job["StandardOutPath"] = f"{logs_darwin}/{label}.stdout.log"
        job["StandardErrorPath"] = f"{logs_darwin}/{label}.stderr.log"
        write_plist(jobs_dir / f"{label}.plist", job)

    def stage_job(jobs_dir: Path, label: str, *, ondemand: bool = False, run_at_load: bool = False) -> None:
        extra = (
            poster_extra
            if label in FULL_UI_JOBS
            else io_extra
            if label in _readiness.IOSURFACE_DAEMON_JOBS
            else net_extra
            if label in _readiness.NET_PROXY_DAEMON_JOBS
            else base_extra
        )
        if capture_ui_logs and label in (*FULL_UI_JOBS, FIRST_FRAME_JOB):
            write_rewritten_job(jobs_dir, label, extra, ondemand=ondemand, capture=True, run_at_load=run_at_load)
            return
        job = load_job(label, ondemand=ondemand, run_at_load=run_at_load)
        quiet = {} if debug_logs else {"OS_ACTIVITY_MODE": "off"}
        job["EnvironmentVariables"] = {**job.get("EnvironmentVariables", {}), **quiet, **extra}
        write_plist(jobs_dir / f"{label}.plist", job)

    config_dir = session_dir / "config"
    config_jobs = config_dir / "jobs"
    ui_jobs = session_dir / "ui-config/jobs"
    deferred_jobs = session_dir / "deferred-config/jobs"

    first_frame_jobs = config_dir / "first-frame/jobs"
    for d in (config_jobs, ui_jobs, deferred_jobs, first_frame_jobs):
        d.mkdir(parents=True, exist_ok=True)
        for old in d.iterdir():
            old.unlink(missing_ok=True)

    def inserts_for(names: Sequence[str]) -> str:
        return ":".join(path for path in sim_inject_paths if Path(path).name in names)

    def extra_for(names: Sequence[str]) -> dict[str, str]:
        return {"XSIM_RUNTIME_HOST_INIT": "0", "DYLD_INSERT_LIBRARIES": inserts_for(names)}

    rt_init = "XsimRuntimeHostInitSim.dylib"
    base_names = (rt_init, fast_fs_name)
    base_extra = extra_for(base_names)
    io_extra = extra_for((*base_names, "XsimIOSurfaceHostSim.dylib", "XsimXPCShmemSim.dylib"))
    net_extra = extra_for((*base_names, "XsimNetProxySim.dylib"))
    poster_extra = extra_for([*base_names, *(lib for lib in dylibs if lib != "XsimHIDHostSim.dylib")])
    # Start installd and securityd before migration requests them.
    initial = device_unmigrated and boot_profile == "full"
    for label in REWRITTEN_BASE_JOBS:
        ondemand = label in ("com.apple.diagnosticd", "com.apple.installcoordinationd")
        extra = base_extra
        if device_unmigrated and label == "com.apple.lsd":
            extra = {**base_extra, "LS_ENABLE_BUNDLE_LOCALIZATION_CACHING": "0"}
        eager = label in BOOTSTRAP_DEPENDENCIES or (initial and label == "com.apple.mobile.installd")
        write_rewritten_job(config_jobs, label, extra, ondemand=ondemand, run_at_load=eager)

    eager_ui_jobs = FULL_UI_JOBS if boot_profile == "full" else ()
    base_symlinks = list(CORE_SYMLINK_JOBS)
    if boot_profile == "full":
        base_symlinks.extend(FULL_EAGER_SYMLINK_JOBS)
        for label in FULL_ONDEMAND_EAGER_JOBS:
            stage_job(config_jobs, label, ondemand=True)
        # chronod needs a locale token for its widget cache.
        for label in (*FULL_OPTIONAL_ONDEMAND_JOBS, "com.apple.localizationswitcherd"):
            if (runtime_root / "System/Library/LaunchDaemons" / f"{label}.plist").is_file():
                stage_job(config_jobs, label, ondemand=True)
        sound_daemon = "com.apple.audio.systemsoundserver-simd"
        if has_audio and (runtime_root / "System/Library/LaunchDaemons" / f"{sound_daemon}.plist").is_file():
            sound_extra = {**base_extra, "DYLD_INSERT_LIBRARIES": sim_inject}
            write_rewritten_job(config_jobs, sound_daemon, sound_extra, ondemand=True)
        # Warm Home may not retry for 30 s.
        stage_job(first_frame_jobs, FIRST_FRAME_JOB, ondemand=True, run_at_load=not device_unmigrated)
    for label in migration_jobs:
        stage_job(config_jobs, label, ondemand=True)
    for label in deferred_list:
        stage_job(deferred_jobs, label, ondemand=label in DEFERRED_ONDEMAND_JOBS + DEFERRED_OPTIONAL_ONDEMAND_JOBS)
    for label in base_symlinks:
        if label in eager_ui_jobs:
            stage_job(ui_jobs, label, ondemand=True, run_at_load=True)
        else:
            stage_job(config_jobs, label, run_at_load=initial and label == "com.apple.securityd")

    configd_host_plist = {
        "Label": CONFIGD_HOST_ADAPTER_LABEL,
        "ProgramArguments": [darwin_path(CONFIGD_HOST_BIN_CONTAINER)],
        "RootedSimulatorPath": True,
        "MachServices": {"com.apple.SystemConfiguration.configd": True},
        "LimitLoadToSessionType": "System",
        "StandardOutPath": f"{logs_darwin}/{CONFIGD_HOST_ADAPTER_LABEL}.stdout.log",
        "StandardErrorPath": f"{logs_darwin}/{CONFIGD_HOST_ADAPTER_LABEL}.stderr.log",
    }
    write_plist(config_jobs / f"{CONFIGD_HOST_ADAPTER_LABEL}.plist", configd_host_plist)

    for label in UI_JOBS:
        if label == "com.apple.runningboardd":
            write_rewritten_job(ui_jobs, label, base_extra)
            continue
        ui_extra = {"XSIM_RUNTIME_HOST_INIT": "1"}
        if label == "com.apple.backboardd":
            ui_extra["DYLD_INSERT_LIBRARIES"] = inserts_for(dylibs)
        if metal_enabled:
            ui_extra["XSIM_CA_SOFTWARE_RENDERER"] = "0" if label == "com.apple.backboardd" else "1"
        if label == "com.apple.SpringBoard":
            # Both constructors explicitly skip SpringBoard. Keep app defaults intact.
            app_only = {"XsimWebInspectorSim.dylib", "XsimNetProxySim.dylib"}
            paths = [path for path in sim_inject_paths if Path(path).name not in app_only]
            ui_extra["DYLD_INSERT_LIBRARIES"] = ":".join(paths)
        write_rewritten_job(ui_jobs, label, ui_extra)

    bootstrap_plist = {
        "Bootstrap": {
            "Self": self_env,
            "Child": child_env,
            "ChildDefaults": child_defaults_env,
            "Paths": [f"{session_darwin}/config/jobs", f"{session_darwin}/ui-config/jobs"],
            "BinaryOrderPreference": binary_order,
            "SimulatorRuntimeRoot": overlay_darwin,
        },
        "LogAllBootstrapErrors": bool(debug_logs),
        "LogToFlatFile": bool(debug_logs),
    }
    write_plist(config_dir / "launchd_bootstrap.plist", bootstrap_plist)

    parent_job = {
        "Label": sim_label,
        "MachServices": {sim_label: True},
        "LaunchOnlyOnce": True,
        "RunAtLoad": True,
        "ProgramArguments": [
            "/Volumes/SystemRoot/usr/local/libexec/xsim/helpers/bootstrap-numeric-exec",
            f"{overlay_darwin}/sbin/launchd_sim_trampoline",
            f"{overlay_darwin}/sbin/launchd_sim",
            f"{session_darwin}/config/launchd_bootstrap.plist",
        ],
        "EnvironmentVariables": {
            "HOME": data_darwin,
            "TMPDIR": f"{data_darwin}/tmp/",
            "XPC_SIMULATOR_LAUNCHD_NAME": sim_label,
            "DYLD_INSERT_LIBRARIES": f"{prepared_darwin}/bridges/XsimBootstrapSpawn.dylib",
        },
        "WorkingDirectory": data_darwin,
        "StandardOutPath": f"{data_darwin}/Library/Logs/launchd_sim.stdout.log",
        "StandardErrorPath": f"{data_darwin}/Library/Logs/launchd_sim.stderr.log",
    }
    write_plist(config_dir / "parent-job.plist", parent_job)

    for directory in (config_dir, ui_jobs.parent, deferred_jobs.parent):
        _ensure_owned_uid_gid(directory, os.geteuid() or 1000, os.getegid() or 1000)
    stamp.write_text(fingerprint + ":" + _readiness._stage_outputs(session_dir))
    return staged


def start_mdns_bridge(
    socket_dir: Path,
    logs_dir: Path,
    timeout: float = 10.0,
) -> subprocess.Popen[bytes] | None:
    return _readiness.start_mdns_bridge(socket_dir, logs_dir, Path(MDNS_BRIDGE_BIN_CONTAINER), timeout)


_stop_mdns = _readiness._stop_mdns
HostService = _readiness.HostService


def build_host_services_spec(
    *,
    width: int,
    height: int,
    scale: int,
    refresh_centihz: int,
    metal_socket_container: str | None = None,
    debug_logs: bool = False,
    frame_trace: bool = False,
    disable_shm_ring: bool = False,
    iosurface_diag: bool = False,
    boot_pace_marker: str | None = None,
) -> list[HostService]:
    display_bin = "/Volumes/SystemRoot/usr/local/libexec/xsim/display"
    socket_darwin = darwin_path(CONTAINER_SOCKET_MOUNT)
    coresim_darwin = darwin_path(CONTAINER_CORESIM_MOUNT)
    trace_env = ["XSIM_FRAME_TRACE=1"] if frame_trace else []

    prepared_indigo = Path(CONTAINER_PREPARED_MOUNT) / "bridges" / "indigo-input-bridge"
    indigo_bin = (
        f"{darwin_path(CONTAINER_PREPARED_MOUNT)}/bridges/indigo-input-bridge"
        if prepared_indigo.is_file()
        else f"{display_bin}/indigo-input-bridge"
    )
    host_base_env = [
        "XSIM_HOST_BOOTSTRAP_CONTEXT=inherited",
        "DYLD_FORCE_FLAT_NAMESPACE=1",
        f"DYLD_FRAMEWORK_PATH={display_bin}",
        f"DYLD_LIBRARY_PATH={display_bin}",
    ]

    def inserts(*libs: str) -> str:
        return "DYLD_INSERT_LIBRARIES=" + ":".join(f"{display_bin}/{lib}.dylib" for lib in libs)

    screen_env, screen_command = _readiness.screen_server(
        Path(CONTAINER_PREPARED_MOUNT) / "bridges",
        f"{darwin_path(CONTAINER_PREPARED_MOUNT)}/bridges",
        display_bin,
        coresim_darwin,
        [
            *("com.apple.CoreSimulator.SimFramebufferServer", f"{socket_darwin}/display.sock"),
            *("--width", str(width), "--height", str(height), "--scale", str(scale)),
            *("--refresh-centihz", str(refresh_centihz), "--display-name", "LCD"),
        ],
    )

    services = [
        (
            "iosurface-remote-server",
            "org.xsim.display.iosurface-remote-server",
            "IOSurface.Remote ready",
            [
                *host_base_env,
                "XSIM_HOST_XPC_STRING_WIRE=1",
                "XSIM_IOSURFACE_QUIET=1",
                *(["XSIM_IOSURFACE_DIAG=1"] if iosurface_diag else []),
                inserts("XsimUlock", "XsimXPCShmem", "XsimXPCStringWire"),
            ],
            [
                f"{display_bin}/iosurface-remote-server",
                "--service",
                "com.apple.IOSurface.Remote",
                *(["--vulkan-socket", darwin_path(metal_socket_container)] if metal_socket_container else []),
            ],
        ),
        (
            "sfb-listener",
            "org.xsim.display.sfb-listener",
            "presentation listener ready",
            [
                *host_base_env,
                *([] if disable_shm_ring else [f"XSIM_FRAME_SHM_PATH={socket_darwin}/frames.shm"]),
                *(
                    [f"XSIM_METAL_VULKAN_SOCKET={darwin_path(metal_socket_container)}"]
                    if metal_socket_container
                    else []
                ),
                *([f"XSIM_BOOT_PACE_MARKER={boot_pace_marker}"] if boot_pace_marker else []),
                *trace_env,
                *screen_env,
            ],
            screen_command,
        ),
        (
            "indigo-input-bridge",
            "org.xsim.display.indigo-input-bridge",
            "registration listener ready",
            list(host_base_env),
            [indigo_bin, f"{socket_darwin}/input.sock"],
        ),
    ]
    if metal_socket_container:
        metal_env = [
            *host_base_env,
            "XSIM_HOST_XPC_STRING_WIRE=1",
            "XSIM_HOST_XPC_SHMEM_WIRE=1",
            *trace_env,
            inserts("XsimUlock", "XsimXPCStringWire", "XsimXPCShmemWire"),
        ]
        metal_args = [
            f"{display_bin}/metal-sim-server",
            "--service",
            METAL_SERVICE_NAME,
            "--vulkan-socket",
            darwin_path(metal_socket_container),
            "--version",
            "3",
        ]
        if not debug_logs:
            metal_env.append("XSIM_METAL_SERVER_FAST=1")
            metal_args.append("--fast")
        services.append(
            (
                "metal-sim-server",
                "org.xsim.display.metal-sim-server",
                f"metal-sim-server ready service={METAL_SERVICE_NAME}",
                metal_env,
                metal_args,
            )
        )
    return services


stage_host_jobs = _readiness.stage_host_jobs
build_host_and_parent_batch_script = _readiness.build_host_and_parent_batch_script
wait_for_host_services_ready = _readiness.wait_for_host_services_ready


def _wait_for_home(
    wait: Callable[[float], bool],
    phases: dict[str, float],
    write: Callable[[], None],
    start: float,
    marker: Path,
    shm: Path,
    profile: str,
    migration: Path | None,
    on_first_frame: Callable[[], None] | None = None,
    pace_marker: Path | None = None,
    ls_data_dir: Path | None = None,
) -> bool:
    return _readiness._wait_for_home(
        wait,
        phases,
        write,
        start,
        marker,
        shm,
        profile,
        migration,
        on_first_frame=on_first_frame,
        sample_ratios=_sample_shm_ratios,
        has_home_ui=_shm_has_home_ui,
        has_full_wallpaper=_shm_has_full_wallpaper,
        pace_marker=pace_marker,
        ls_data_dir=ls_data_dir,
    )


def _run_deferred(prefix: Path, args: list[str]) -> int:
    return _readiness._run_deferred(prefix, args, run_darling_fn=run_darling)


def _raise_nofile_soft_limit(min_soft: int = 65536) -> None:
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    target = min_soft if hard == resource.RLIM_INFINITY else min(hard, min_soft)
    if soft < target:
        with contextlib.suppress(OSError, ValueError):
            resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))


_sync_dserver_log = _readiness._sync_dserver_log
_install_stop_handlers = _readiness._install_stop_handlers


def main(argv: Sequence[str] | None = None) -> int:
    _raise_nofile_soft_limit()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--boot-profile", choices=("fast", "full"), default="full")
    parser.add_argument("--udid", default=None)
    parser.add_argument("--debug-logs", action="store_true")
    parser.add_argument("--refresh-centihz", type=int, default=12000)
    parser.add_argument("--metal-socket", default=None)
    parser.add_argument("--metal-target-prog", default="")
    args = parser.parse_args(argv)
    metal_enabled = bool(args.metal_socket)

    t_start = time.monotonic()
    start_unix_ns = time.time_ns()
    phases: dict[str, float] = {}

    def elapsed(start: float = t_start) -> float:
        return round((time.monotonic() - start) * 1000.0, 2)

    session_dir = Path(CONTAINER_SESSION_MOUNT)
    prefix = Path(CONTAINER_PREFIX_MOUNT)
    runtime_root = Path(CONTAINER_RUNTIME_MOUNT)
    prepared_dir = Path(CONTAINER_PREPARED_MOUNT)
    overlay_dir = Path(CONTAINER_OVERLAY_MOUNT)
    coresim_root = Path(CONTAINER_CORESIM_MOUNT)
    dyld_cache_dir = Path(CONTAINER_DYLD_CACHE_MOUNT)
    socket_dir = Path(CONTAINER_SOCKET_MOUNT)

    for req in (runtime_root, prepared_dir, overlay_dir, coresim_root, socket_dir):
        if not req.is_dir():
            raise FileNotFoundError(f"Required container mount absent: {req}")

    manifest = json.loads((prepared_dir / "prepared-manifest.json").read_text())
    # Runtimes prepared before this field existed are all x86_64.
    simulator_arch = str(manifest.get("simulator_arch", "x86_64"))
    _readiness.check_image_arch(simulator_arch)
    dyld_cache_darwin = (
        darwin_path(CONTAINER_DYLD_CACHE_MOUNT)
        if (dyld_cache_dir / f"dyld_sim_shared_cache_{simulator_arch}").is_file()
        else None
    )

    device_dir = session_dir / "device"
    data_dir = device_dir / "data"
    logs_dir = session_dir / "logs"
    host_home_dir = session_dir / "host-home"
    for directory in (data_dir, logs_dir, host_home_dir):
        directory.mkdir(parents=True, exist_ok=True)
    (prefix / "private/var/log/dserver.log").unlink(missing_ok=True)
    for stale_log in logs_dir.glob("*.log"):
        stale_log.unlink(missing_ok=True)

    id_path = device_dir / "device.json"
    if args.udid:
        udid = str(uuid.UUID(args.udid))
    elif id_path.is_file():
        udid = str(uuid.UUID(json.loads(id_path.read_text())["device_udid"]))
    else:
        udid = str(uuid.uuid4())
    id_path.write_text(json.dumps({"device_udid": udid}, indent=2) + "\n")

    host_tz, tz_warning = resolve_host_tz(os.environ.get("XSIM_HOST_TZ"))
    if tz_warning:
        print(f"[xsim-boot] warning: {tz_warning}", file=sys.stderr, flush=True)

    guest_thp = _readiness.disable_guest_thp()
    if guest_thp["rc"] != 0:
        print(
            f"[xsim-boot] warning: failed to disable guest transparent huge pages (errno={guest_thp['errno']})",
            file=sys.stderr,
            flush=True,
        )
    guest_ksm = _readiness.enable_guest_ksm_if_requested()

    dserver_env = (
        {"XSIM_DSERVER_CALL_STATS": str(logs_dir / "dserver-call-stats.txt")}
        if os.environ.get("XSIM_FRAME_TRACE") == "1"
        else None
    )

    def prepare_prefix() -> list[str]:
        # Initialize DPREFIX before touching prefix timezone directories.
        accounts_updated = ensure_prefix_accounts(prefix)
        try:
            stage_timezone(prefix, host_tz)
        except OSError as exc:
            print(f"[xsim-boot] warning: staging timezone {host_tz!r} failed: {exc}", file=sys.stderr, flush=True)
        return accounts_updated

    mdns_proc: subprocess.Popen[bytes] | None = None
    host_ports_bridge: _readiness.HostPortBridge | None = None
    with contextlib.ExitStack() as cleanup, concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:

        def start_mdns() -> subprocess.Popen[bytes] | None:
            proc = start_mdns_bridge(socket_dir, logs_dir)
            cleanup.callback(_stop_mdns, proc)
            return proc

        host_ports_bridge = _readiness.start_host_port_bridges(
            socket_dir,
            os.environ.get("XSIM_ALLOW_HOST_PORTS", ""),
            host_address=os.environ.get("XSIM_HAS_HOST_ADDRESS") == "1",
        )
        if host_ports_bridge is not None:
            cleanup.callback(host_ports_bridge.close)
        mdns_fut = pool.submit(start_mdns)
        data_fut = pool.submit(ensure_device_data, data_dir)
        migration_plist = data_dir / "Library/Preferences/com.apple.migration.plist"
        device_unmigrated = not migration_plist.is_file()
        acct_fut = pool.submit(prepare_prefix)
        staged = stage_boot_configurations(
            session_dir=session_dir,
            runtime_root=runtime_root,
            coresim_root=coresim_root,
            manifest=manifest,
            udid=udid,
            boot_profile=args.boot_profile,
            dyld_cache_darwin=dyld_cache_darwin,
            debug_logs=args.debug_logs,
            metal_enabled=metal_enabled,
            metal_target_prog=args.metal_target_prog,
            device_unmigrated=device_unmigrated,
            host_tz=host_tz,
        )
        data_fut.result()
        device_owned_stamp = data_dir / ".xsim-owned"
        if not device_owned_stamp.exists():
            if os.geteuid() == 0:
                subprocess.run(["chown", "-R", "1000:1000", str(device_dir)], check=True)
                device_owned_stamp.write_text("1\n")
                subprocess.run(["chown", "1000:1000", str(device_owned_stamp)], check=True)
            else:
                _ensure_owned_uid_gid(device_dir, os.geteuid(), os.getegid())
                device_owned_stamp.write_text("1\n")
        icons_cache_owned = ensure_icons_cache_ownership(data_dir)
        target_uid, target_gid = os.geteuid() or 1000, os.getegid() or 1000
        for owned_root in (logs_dir, host_home_dir):
            _ensure_owned_uid_gid(owned_root, target_uid, target_gid)
        accounts_updated = acct_fut.result()
        mdns_proc = mdns_fut.result()
        cleanup.pop_all()
    phases["prepare_stage_ms"] = elapsed()

    pace_marker = session_dir / ".boot-splash-pace"
    if device_unmigrated and args.boot_profile == "full":
        pace_marker.write_text("1\n")
        os.chmod(pace_marker, 0o644)
        pace_marker_darwin: str | None = f"{staged['session_darwin']}/.boot-splash-pace"
    else:
        pace_marker.unlink(missing_ok=True)
        pace_marker_darwin = None

    try:
        t_srv = time.monotonic()
        phases["services_start_ms"] = elapsed()
        mdns_ready = (
            mdns_proc is not None
            or os.environ.get("XSIM_HOST_MDNS") == "1"
            or _readiness.mdns_socket_live(socket_dir / "mdns.sock")
        )
        mdns_sock_darwin = f"{darwin_path(CONTAINER_SOCKET_MOUNT)}/mdns.sock" if mdns_ready else None

        self_env = staged["self_env"]
        assert isinstance(self_env, dict)
        logs_darwin = f"{staged['session_darwin']}/logs"
        services = build_host_services_spec(
            width=int(self_env["SIMULATOR_MAINSCREEN_WIDTH"]),
            height=int(self_env["SIMULATOR_MAINSCREEN_HEIGHT"]),
            scale=int(float(self_env["SIMULATOR_MAINSCREEN_SCALE"])),
            refresh_centihz=args.refresh_centihz,
            metal_socket_container=args.metal_socket,
            debug_logs=args.debug_logs,
            frame_trace=os.environ.get("XSIM_FRAME_TRACE") == "1",
            disable_shm_ring=os.environ.get("XSIM_DISABLE_SHM_RING") == "1",
            iosurface_diag=os.environ.get("XSIM_IOSURFACE_DIAG") == "1",
            boot_pace_marker=pace_marker_darwin,
        )
        stage_host_jobs(session_dir / "config/host-jobs", logs_darwin, services)
        batch_script = build_host_and_parent_batch_script(
            session_darwin=str(staged["session_darwin"]), metal=metal_enabled, mdns_socket=mdns_sock_darwin
        )
        liblaunch_sim = f"{staged['overlay_darwin']}/usr/lib/system/host/liblaunch_sim.dylib"
        helpers_darwin = "/Volumes/SystemRoot/usr/local/libexec/xsim/helpers"
        sorted_env = [f"{k}={v}" for k, v in sorted(self_env.items())]

        def bootstrap_args(group: str, log: str) -> list[str]:
            return [
                f"{helpers_darwin}/bootstrap-numeric-exec",
                f"{helpers_darwin}/bootstrap-runtime-launch",
                liblaunch_sim,
                str(staged["sim_label"]),
                str(staged["data_darwin"]),
                f"{staged['session_darwin']}/logs/{log}.stdout.log",
                f"{staged['session_darwin']}/logs/{log}.stderr.log",
                f"{staged['overlay_darwin']}/bin/launchctl",
                "bootstrap",
                "system",
                f"{staged['session_darwin']}/{group}/jobs",
                "--",
                *sorted_env,
            ]

        def launch() -> None:
            result = run_darling(
                prefix,
                "shell",
                "/bin/sh",
                "-c",
                batch_script,
                "_",
                f"{helpers_darwin}/bootstrap-host-rendezvous",
                liblaunch_sim,
                str(staged["sim_label"]),
                env_extra=dserver_env,
                timeout=90,
                check=False,
            )
            if result.returncode:
                raise RuntimeError(
                    f"Darling startup or host registration failed: rc={result.returncode} "
                    f"stdout={result.stdout!r} stderr={result.stderr!r}"
                )

        services_ready_at = [t_srv]

        def check_services() -> dict[str, float]:
            phases["darlingserver_ready_ms"] = phases["load_parent_ms"] = elapsed(t_srv)
            phases["service_wait_start_ms"] = elapsed()
            timings = wait_for_host_services_ready(logs_dir=logs_dir, services=services)
            phases["host_services_ms"] = elapsed(t_srv)
            services_ready_at[0] = time.monotonic()
            return timings

        host_svc_timings = _readiness.launch_and_wait_for_services(logs_dir, launch, check_services)
        imp_ms = elapsed(services_ready_at[0])
        phases["register_and_import_ui_ms"] = imp_ms
        phases["register_host_ms"] = imp_ms
        phases["import_ui_ms"] = 0.0
        phases["total_in_container_launch_ms"] = elapsed()

        phases_file = session_dir / "boot-phases.json"
        memory_limit_bytes = read_cgroup_memory_limit_bytes()

        def write_boot_phases() -> None:
            payload = {
                "boot_start_unix_ms": start_unix_ns // 1_000_000,
                "boot_start_monotonic_ms": round(t_start * 1000, 2),
                "boot_profile": args.boot_profile,
                "metal_enabled": metal_enabled,
                "networking_l2": mdns_ready,
                "icons_cache_owned": icons_cache_owned,
                "accounts_updated": accounts_updated,
                "host_tz": host_tz,
                "memory_limit_bytes": memory_limit_bytes,
                "guest_thp": guest_thp,
                "phases_ms": phases,
                "host_services_ms": host_svc_timings,
                "deferred_jobs": staged["deferred_jobs"],
            }
            if guest_ksm is not None:
                payload["guest_ksm"] = guest_ksm
            staging = phases_file.with_suffix(".tmp")
            staging.write_text(json.dumps(payload, indent=2) + "\n")
            os.chmod(staging, 0o644)
            staging.replace(phases_file)

        write_boot_phases()

        print("XSIM_BOOT_DISPATCHED", json.dumps(phases), flush=True)
        _sync_dserver_log(prefix, session_dir)
        server = _readiness.open_server_pidfd()
        with _install_stop_handlers(server) as wait:
            if _wait_for_home(
                wait,
                phases,
                write_boot_phases,
                t_start,
                session_dir / "home-ready",
                socket_dir / "frames.shm",
                args.boot_profile,
                migration_plist if device_unmigrated else None,
                pace_marker=pace_marker if pace_marker_darwin is not None else None,
                ls_data_dir=data_dir if pace_marker_darwin is not None else None,
            ):
                if device_unmigrated:
                    stores = _readiness.launch_services_store_times(data_dir, start_unix_ns, phases["home_ready_ms"])
                    if stores:
                        phases.update(stores)
                        write_boot_phases()
                if staged.get("first_frame_job"):
                    phases["chronod_rc"] = _run_deferred(prefix, bootstrap_args("config/first-frame", "chronod"))
                    write_boot_phases()
                if guest_ksm is not None:
                    guest_ksm.update(_readiness.sample_guest_ksm_inheritance())
                    write_boot_phases()
                if staged["deferred_jobs"]:
                    t_def = time.monotonic()
                    phases["deferred_rc"] = _run_deferred(prefix, bootstrap_args("deferred-config", "deferred"))
                    phases["deferred_jobs_ms"] = elapsed(t_def)
                    phases["deferred_done_ms"] = elapsed()
                    write_boot_phases()
                _sync_dserver_log(prefix, session_dir)
                while not wait(MAX_POLL_TIMEOUT_S):
                    pass
            if _readiness.server_ended(server):
                # Nothing of the guest is left. End the container, so that the device shows as shut down.
                print("[xsim-boot] darlingserver ended unexpectedly; see dserver.log", file=sys.stderr, flush=True)
                return 1
            with contextlib.suppress(subprocess.TimeoutExpired):
                run_darling(prefix, "shutdown", check=False, timeout=1.8)
        return 0
    finally:
        pace_marker.unlink(missing_ok=True)
        if host_ports_bridge is not None:
            host_ports_bridge.close()
        _stop_mdns(mdns_proc)
        _sync_dserver_log(prefix, session_dir)


if __name__ == "__main__":
    raise SystemExit(main())
