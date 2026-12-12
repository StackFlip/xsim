#!/usr/bin/env python3
"""In-container boot supervisor executed inside `localhost/xsim-runtime` OCI containers."""

from __future__ import annotations

import argparse
import concurrent.futures
import contextlib
import copy
import json
import os
import plistlib
import re
import shlex
import shutil
import signal
import stat
import struct
import subprocess
import sys
import time
import uuid
from collections.abc import Sequence
from pathlib import Path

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
    "com.apple.distnoted.xpc.daemon",
    "com.apple.geod",
)


ZONEINFO_CONTAINER_DIR = Path("/usr/share/zoneinfo")
FALLBACK_TZ = "UTC"
_TZ_SEGMENT_RE = re.compile(r"[A-Za-z0-9_+-]+")


def is_valid_tz_name(zone: str) -> bool:
    """Return True for safe IANA names: <=64 ASCII bytes, no `..`, `/`-separated `[A-Za-z0-9_+-]+`."""
    if not zone or len(zone) > 64 or not zone.isascii() or ".." in zone:
        return False
    return all(_TZ_SEGMENT_RE.fullmatch(seg) for seg in zone.split("/"))


def resolve_host_tz(raw: str | None, zoneinfo_dir: Path = ZONEINFO_CONTAINER_DIR) -> tuple[str, str | None]:
    """Validate `XSIM_HOST_TZ`; return `(zone, warning)`, falling back to `UTC` when invalid."""
    zone = (raw or "").strip()
    if not zone:
        return FALLBACK_TZ, None
    if not is_valid_tz_name(zone):
        return FALLBACK_TZ, f"invalid XSIM_HOST_TZ {zone[:80]!r}; using {FALLBACK_TZ}"
    if not (zoneinfo_dir / zone).is_file():
        return FALLBACK_TZ, f"XSIM_HOST_TZ {zone!r} not in {zoneinfo_dir}; using {FALLBACK_TZ}"
    return zone, None


def stage_timezone(prefix: Path, zone: str, zoneinfo_dir: Path = ZONEINFO_CONTAINER_DIR) -> None:
    """Copy `zone` into the prefix; link `/var/db/timezone/localtime` and `/etc/localtime` to it."""
    tz_root = prefix / "private/var/db/timezone"
    shutil.rmtree(tz_root / "zoneinfo", ignore_errors=True)
    for dst in (tz_root / "zoneinfo" / zone, prefix / "usr/share/zoneinfo" / zone):
        if not dst.exists():
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(zoneinfo_dir / zone, dst)
            os.chmod(dst, 0o644)
    for link in (tz_root / "localtime", prefix / "private/etc/localtime"):
        link.parent.mkdir(parents=True, exist_ok=True)
        link.unlink(missing_ok=True)
        link.symlink_to(f"/var/db/timezone/zoneinfo/{zone}")
    uid, gid = os.geteuid(), os.getegid()
    _ensure_owned_uid_gid(tz_root, uid or 1000, gid or 1000)
    for dirpath, _dirs, _files in os.walk(tz_root):
        os.chmod(dirpath, 0o755)


def read_cgroup_memory_limit_bytes() -> int | None:
    """Return the cgroup v2 memory ceiling in bytes, or `None` when unlimited/unknown."""
    with contextlib.suppress(OSError):
        raw = Path("/sys/fs/cgroup/memory.max").read_text().strip()
        if raw.isdigit():
            return int(raw)
    return None


def darwin_path(container_path: str) -> str:
    """Translate an absolute container path to its Darwin `/Volumes/SystemRoot` path."""
    if not container_path.startswith("/"):
        raise ValueError(f"Expected absolute container path, got {container_path!r}")
    return f"/Volumes/SystemRoot{container_path}"


def _account(name: str, uid: str, gecos: str, home: str, shell: str) -> tuple[str, str, dict[str, str]]:
    """Build a `(name, uid, {passwd, master.passwd, group})` system account record."""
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

FULL_ONLY_SYMLINK_JOBS = (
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

FULL_ONDEMAND_EAGER_JOBS = (
    "com.apple.fontservicesd",
    "com.apple.sleepd",
)

# Daemons logged under `logs/` with `--debug-logs` or `XSIM_CAPTURE_UI_DAEMON_LOGS=1`.
CAPTURE_LOG_JOBS = (
    "com.apple.iconservices.iconservicesagent",
    "com.apple.PosterBoard",
    "com.apple.chronod",
)

FULL_OPTIONAL_ONDEMAND_JOBS = (
    "com.apple.usernotificationsd",
    "com.apple.logd",
)

FULL_DEFERRED_SYMLINK_JOBS = tuple(
    label
    for label in FULL_ONLY_SYMLINK_JOBS
    if label not in FULL_EAGER_SYMLINK_JOBS and label not in FULL_ONDEMAND_EAGER_JOBS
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

RUNTIME_JOB_DIRS = ("System/Library/LaunchDaemons", "System/Library/LaunchAngels")


_STALE_RUN_SOCKETS = ("mDNSResponder", "shellspawn.sock")


def _unlink_stale_run_entries(run_dir: Path) -> None:
    """Remove stale Darling daemon sockets/symlinks before boot starts."""
    for sock_name in _STALE_RUN_SOCKETS:
        target = run_dir / sock_name
        if target.is_symlink() or target.exists():
            with contextlib.suppress(OSError):
                target.unlink()


def _merge_tree_into(src: Path, dst: Path) -> None:
    """Merge any prefix/var subtree into prefix/private/var without overwriting existing files."""
    if src.is_dir() and not src.is_symlink():
        if dst.is_dir() and not dst.is_symlink():
            for child in list(src.iterdir()):
                _merge_tree_into(child, dst / child.name)
            src.rmdir()
            return
        if not dst.is_symlink() and not dst.exists():
            shutil.move(str(src), str(dst))
            return
        shutil.rmtree(src)
        return
    if not dst.is_symlink() and not dst.exists():
        shutil.move(str(src), str(dst))
        return
    with contextlib.suppress(OSError):
        src.unlink()


def ensure_prefix_accounts(prefix: Path) -> list[str]:
    """Idempotently populate UID 1000, Apple system accounts, resolv.conf, and iokitd override."""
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
    for account_name, account_id, entries in SYSTEM_ACCOUNTS:
        for fname, entry in entries.items():
            path = etc_dir / fname
            if not path.is_file():
                continue
            text = path.read_text()
            lines = text.splitlines()
            exists = any(
                len(parts := line.split(":")) > 2 and (parts[0] == account_name or parts[2] == account_id)
                for line in lines
            )
            if not exists:
                nl = "\n" if text and not text.endswith("\n") else ""
                with path.open("a") as fh:
                    fh.write(nl + entry + "\n")
                updated.append(f"{fname}:{account_name}")

    resolv_src = Path("/etc/resolv.conf")
    resolv_dst = etc_dir / "resolv.conf"
    if resolv_src.is_file():
        src_bytes = resolv_src.read_bytes()
        if resolv_dst.is_symlink():
            resolv_dst.unlink()
        if not resolv_dst.is_file() or resolv_dst.read_bytes() != src_bytes:
            resolv_dst.write_bytes(src_bytes)
            os.chmod(resolv_dst, 0o644)

    priv_var = prefix / "private/var"
    priv_run = priv_var / "run"
    for subdir in ("run", "log", "tmp"):
        (priv_var / subdir).mkdir(parents=True, exist_ok=True)
    os.chmod(priv_run, 0o777)
    _unlink_stale_run_entries(priv_run)

    # Fresh darling --help (setupPrefix) creates real prefix/var/{run,log,tmp} dirs.
    # Leave any real directory at prefix/var and it shadows lowerdir's /var -> private/var
    # symlink in overlayfs, hiding private/var/run and breaking shellspawn.sock.
    var_dir = prefix / "var"
    if var_dir.is_dir() and not var_dir.is_symlink():
        var_run = var_dir / "run"
        if var_run.is_dir() and not var_run.is_symlink():
            _unlink_stale_run_entries(var_run)
        for child in list(var_dir.iterdir()):
            _merge_tree_into(child, priv_var / child.name)
        var_dir.rmdir()
    elif var_dir.is_symlink():
        if os.readlink(var_dir) != "private/var":
            var_dir.unlink()
    elif var_dir.exists():
        var_dir.unlink()

    if not var_dir.is_symlink():
        var_dir.symlink_to("private/var")

    overrides_path = prefix / "private/var/db/launchd.db/com.apple.launchd/overrides.plist"
    overrides_path.parent.mkdir(parents=True, exist_ok=True)
    existing: dict = {}
    if overrides_path.is_file():
        loaded = plistlib.loads(overrides_path.read_bytes())
        if isinstance(loaded, dict):
            existing = dict(loaded)
    if existing.get("org.darlinghq.iokitd") != {"Disabled": True}:
        existing["org.darlinghq.iokitd"] = {"Disabled": True}
        overrides_path.write_bytes(plistlib.dumps(existing, sort_keys=False))
        os.chmod(overrides_path, 0o644)

    return updated


def ensure_networking_writable_dirs(data_dir: Path) -> None:
    """Ensure L2 networking/trustd/locationd directories stay traversable and writable across daemon UIDs."""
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
    """Create Simulator device data hierarchy and default preferences idempotently."""
    for rel in DEVICE_DATA_DIRS:
        (data_dir / rel).mkdir(parents=True, exist_ok=True)
    ensure_networking_writable_dirs(data_dir)
    prefs_dir = data_dir / "Library/Preferences"
    prefs_dir.mkdir(parents=True, exist_ok=True)
    assistant_plists: tuple[tuple[str, dict[str, object]], ...] = (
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
    for filename, payload in assistant_plists:
        plist_path = prefs_dir / filename
        if not plist_path.exists():
            plist_path.write_bytes(plistlib.dumps(payload, fmt=plistlib.FMT_BINARY))
            os.chmod(plist_path, 0o644)
    warning = data_dir / "var/run/memory_warning_simulation"
    if not warning.exists():
        warning.touch(mode=0o644)


def _strip_acl_xattrs(target: Path) -> None:
    for attr in ("system.posix_acl_access", "system.posix_acl_default"):
        with contextlib.suppress(OSError):
            os.removexattr(target, attr, follow_symlinks=False)


def ensure_icons_cache_ownership(data_dir: Path) -> bool:
    """Ensure `com.apple.IconsCache` is `240:1000`, `0o775`/`0o664`, with no ACL xattrs."""
    cache_dir = data_dir / ICONS_CACHE_REL
    if not cache_dir.is_dir() or cache_dir.is_symlink():
        return False
    stamp = cache_dir / ".xsim-icons-owned"
    if stamp.is_file():
        st = cache_dir.stat()
        if st.st_uid == 240 and st.st_gid == 1000 and stat.S_IMODE(st.st_mode) == 0o775:
            return True
    try:
        subprocess.run(["chown", "-Rh", "240:1000", str(cache_dir)], check=True)
    except (subprocess.CalledProcessError, OSError):
        if os.geteuid() == 0:
            raise
    _strip_acl_xattrs(cache_dir)
    with contextlib.suppress(PermissionError):
        os.chmod(cache_dir, 0o775)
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
    with contextlib.suppress(PermissionError):
        os.chown(stamp, 240, 1000)
    with contextlib.suppress(PermissionError):
        os.chmod(stamp, 0o664)
    return True


def resolve_job_plist(runtime_root: Path, label: str) -> Path:
    """Locate original Apple LaunchDaemon/LaunchAngel plist under `runtime_root`."""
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
    """Construct CoreSimulator-parity base simulator environment dictionary."""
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
        "SIMULATOR_ARCHS": "x86_64",
        "SIMULATOR_LOG_ROOT": f"{data_darwin}/Library/Logs",
        "SIMULATOR_HOST_HOME": host_home_darwin,
        "SIMULATOR_MEMORY_WARNINGS": f"{data_darwin}/var/run/memory_warning_simulation",
        "XPC_SIMULATOR_LAUNCHD_NAME": label,
        "LS_ENABLE_BUNDLE_LOCALIZATION_CACHING": "1",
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
        f"{CONTAINER_SESSION_MOUNT}:{CONTAINER_OVERLAY_MOUNT}:{CONTAINER_CORESIM_MOUNT}"
    )
    if (Path(CONTAINER_PREPARED_MOUNT) / "ino-index.bin").is_file() or manifest.get("ino_index"):
        env["XSIM_RUNTIME_INO_INDEX"] = f"{CONTAINER_PREPARED_MOUNT}/ino-index.bin"

    coresim_meta = manifest["coresim"]
    profile_path = coresim_root / coresim_meta["device_profile_rel"]
    profile = plistlib.loads(profile_path.read_bytes())
    env["SIMULATOR_MAINSCREEN_WIDTH"] = str(profile["mainScreenWidth"])
    env["SIMULATOR_MAINSCREEN_HEIGHT"] = str(profile["mainScreenHeight"])
    env["SIMULATOR_MAINSCREEN_SCALE"] = str(profile["mainScreenScale"])
    env["SIMULATOR_MODEL_IDENTIFIER"] = str(profile["modelIdentifier"])
    if "productClass" in profile:
        env["SIMULATOR_PRODUCT_CLASS"] = str(profile["productClass"])
    if "mainScreenHeightDPI" in profile:
        env["SIMULATOR_MAINSCREEN_PITCH"] = f"{float(profile['mainScreenHeightDPI']):f}"
    caps_path = profile_path.with_name("capabilities.plist")
    if caps_path.is_file():
        env["SIMULATOR_CAPABILITIES"] = f"{coresim_darwin}/{caps_path.relative_to(coresim_root)}"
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
    """Generate `config/`, `ui-config/`, and optional `deferred-config/` job plists."""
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

    dylibs = (*SIM_BRIDGE_DYLIBS, METAL_SIM_BRIDGE_DYLIB) if metal_enabled else SIM_BRIDGE_DYLIBS
    sim_inject_paths = [f"/Volumes/SystemRoot/usr/local/libexec/xsim/sim-bridge/{name}" for name in dylibs]
    bridges_meta = manifest.get("bridges")
    has_stdio_bridge = (Path(CONTAINER_PREPARED_MOUNT) / "bridges/XsimSpawnStdioSim.dylib").is_file() or (
        isinstance(bridges_meta, dict) and bool(bridges_meta.get("spawn_stdio_sim"))
    )
    if has_stdio_bridge:
        sim_inject_paths.append(f"{prepared_darwin}/bridges/XsimSpawnStdioSim.dylib")
    sim_inject = ":".join(sim_inject_paths)
    has_audio_bridge = (Path(CONTAINER_PREPARED_MOUNT) / "bridges/XsimAudioHostSim.dylib").is_file() or (
        isinstance(bridges_meta, dict) and bool(bridges_meta.get("audio_host_sim"))
    )
    audio_bridge_darwin: str | None = f"{prepared_darwin}/bridges/XsimAudioHostSim.dylib" if has_audio_bridge else None
    if has_audio_bridge:
        base_env["XSIM_AUDIO_HOST_BRIDGE"] = "1"
        base_env["XSIM_AUDIO_SOCKET"] = f"{darwin_path(CONTAINER_SOCKET_MOUNT)}/audio.sock"
    child_env: dict[str, str] = {
        **base_env,
        "XSIM_IOSURFACE_HOST_BRIDGE": "1",
    }
    # launchd_sim locks Bootstrap.Child keys against per-job and launch_sim_spawn overrides;
    # keep DYLD_INSERT_LIBRARIES in ChildDefaults so Audio-enabled jobs/spawns append XsimAudioHostSim.
    child_defaults_env: dict[str, str] = {
        "DYLD_INSERT_LIBRARIES": sim_inject,
    }
    if metal_enabled:
        child_env["XSIM_METAL_HOST_BRIDGE"] = "1"
        cleaned_target = metal_target_prog.strip()
        if cleaned_target:
            child_env["XSIM_METAL_HOST_TARGET_PROG"] = cleaned_target
        # Omit XSIM_CA_SOFTWARE_RENDERER here: launchd_sim locks Bootstrap.Child keys against per-job overrides.
    else:
        child_env["XSIM_CA_SOFTWARE_RENDERER"] = "1"
    # Without dyld_sim_shared_cache, every launchd_sim spawn needs SIM_BRIDGE_DYLIBS;
    # with an active shared cache, keep Bootstrap.Self minimal so launchd_sim skips eager inserts.
    if dyld_cache_darwin:
        self_env = {
            **base_env,
            "XSIM_RUNTIME_HOST_INIT": "0",
        }
    else:
        self_env = {
            **child_env,
            "DYLD_INSERT_LIBRARIES": sim_inject,
            "XSIM_RUNTIME_HOST_INIT": "0",
        }
    if os.environ.get("XSIM_IOSURFACE_DIAG") == "1":
        child_env["XSIM_IOSURFACE_DIAG"] = "1"
    if debug_logs:
        self_env["ACTIVITY_LOG_STDERR"] = "1"
        child_env["ACTIVITY_LOG_STDERR"] = "1"
    else:
        self_env["OS_ACTIVITY_MODE"] = "off"
        child_env["OS_ACTIVITY_MODE"] = "off"

    def write_rewritten_job(
        jobs_dir: Path,
        label: str,
        extra_env: dict[str, str],
        *,
        ondemand: bool = False,
        capture: bool = False,
    ) -> None:
        verbose = debug_logs or capture
        src = resolve_job_plist(runtime_root, label)
        job = copy.deepcopy(plistlib.loads(src.read_bytes()))
        if job.get("Label") != label:
            raise ValueError(f"Unexpected Label in {src}: {job.get('Label')!r}")
        job["RootedSimulatorPath"] = True
        if "Program" in job:
            job["Program"] = overlay_darwin + "/" + str(job["Program"]).lstrip("/")
        if "ProgramArguments" in job and job["ProgramArguments"]:
            job["ProgramArguments"][0] = overlay_darwin + "/" + str(job["ProgramArguments"][0]).lstrip("/")
        if ondemand:
            job["RunAtLoad"] = False
            job.pop("KeepAlive", None)
            job.pop("StartInterval", None)
        merged = {**job.get("EnvironmentVariables", {}), **child_env, **extra_env}
        merged.pop("OS_ACTIVITY_DT_MODE", None)
        if verbose:
            merged.pop("OS_ACTIVITY_MODE", None)
            merged["ACTIVITY_LOG_STDERR"] = "1"
            merged["OBJC_PRINT_EXCEPTIONS"] = "YES"
            merged["OBJC_PRINT_EXCEPTION_THROW"] = "YES"
        else:
            merged["OS_ACTIVITY_MODE"] = "off"
        job["EnvironmentVariables"] = merged
        job["StandardOutPath"] = f"{logs_darwin}/{label}.stdout.log"
        job["StandardErrorPath"] = f"{logs_darwin}/{label}.stderr.log"
        dst = jobs_dir / f"{label}.plist"
        dst.write_bytes(plistlib.dumps(job, sort_keys=False))
        os.chmod(dst, 0o644)

    def write_symlink_job(jobs_dir: Path, label: str) -> None:
        src = resolve_job_plist(runtime_root, label)
        dst = jobs_dir / f"{label}.plist"
        dst.unlink(missing_ok=True)
        # Relative target preserves Darling's `/Volumes/SystemRoot` root translation.
        dst.symlink_to(os.path.relpath(src.resolve(), jobs_dir.resolve()))

    def write_ondemand_job(jobs_dir: Path, label: str) -> None:
        src = resolve_job_plist(runtime_root, label)
        job = copy.deepcopy(plistlib.loads(src.read_bytes()))
        if job.get("Label") != label:
            raise ValueError(f"Unexpected Label in {src}: {job.get('Label')!r}")
        job["RunAtLoad"] = False
        job.pop("KeepAlive", None)
        job.pop("StartInterval", None)
        dst = jobs_dir / f"{label}.plist"
        dst.unlink(missing_ok=True)
        dst.write_bytes(plistlib.dumps(job, sort_keys=False))
        os.chmod(dst, 0o644)

    config_dir = session_dir / "config"
    config_jobs = config_dir / "jobs"
    ui_config_dir = session_dir / "ui-config"
    ui_jobs = ui_config_dir / "jobs"
    deferred_dir = session_dir / "deferred-config"
    deferred_jobs = deferred_dir / "jobs"

    for d in (config_jobs, ui_jobs, deferred_jobs):
        d.mkdir(parents=True, exist_ok=True)
        for old in d.iterdir():
            old.unlink(missing_ok=True)

    base_extra = {"XSIM_RUNTIME_HOST_INIT": "0"}
    if metal_enabled:
        base_extra["XSIM_CA_SOFTWARE_RENDERER"] = "1"
    for label in REWRITTEN_BASE_JOBS:
        write_rewritten_job(
            config_jobs,
            label,
            base_extra,
            ondemand=(label == "com.apple.diagnosticd"),
        )

    base_symlinks = list(CORE_SYMLINK_JOBS)
    deferred_list = list(DEFERRED_SYMLINK_JOBS)
    if boot_profile == "full":
        base_symlinks.extend(FULL_EAGER_SYMLINK_JOBS)
        deferred_list.extend(FULL_DEFERRED_SYMLINK_JOBS)
        for label in FULL_ONDEMAND_EAGER_JOBS:
            write_ondemand_job(config_jobs, label)
        for label in FULL_OPTIONAL_ONDEMAND_JOBS:
            if (runtime_root / "System/Library/LaunchDaemons" / f"{label}.plist").is_file():
                write_ondemand_job(config_jobs, label)
        sound_daemon = "com.apple.audio.systemsoundserver-simd"
        if (
            audio_bridge_darwin is not None
            and (runtime_root / "System/Library/LaunchDaemons" / f"{sound_daemon}.plist").is_file()
        ):
            write_rewritten_job(
                config_jobs,
                sound_daemon,
                {
                    **base_extra,
                    "DYLD_INSERT_LIBRARIES": f"{sim_inject}:{audio_bridge_darwin}",
                },
            )
    if device_unmigrated:
        for label in deferred_list:
            write_ondemand_job(config_jobs, label)
        print(
            "[xsim-boot] cold_unmigrated=true: "
            f"registered {len(deferred_list)} deferred jobs on-demand in initial config",
            flush=True,
        )
        deferred_list = []
    else:
        for label in deferred_list:
            write_symlink_job(deferred_jobs, label)
    for label in base_symlinks:
        write_symlink_job(config_jobs, label)
    if capture_ui_logs:
        for label in CAPTURE_LOG_JOBS:
            for jobs_dir in (config_jobs, deferred_jobs):
                existing = jobs_dir / f"{label}.plist"
                if not (existing.is_symlink() or existing.is_file()):
                    continue
                ondemand = not existing.is_symlink()  # regular files here are cold-boot on-demand jobs
                existing.unlink()
                write_rewritten_job(jobs_dir, label, {}, ondemand=ondemand, capture=True)

    configd_host_plist = {
        "Label": CONFIGD_HOST_ADAPTER_LABEL,
        "ProgramArguments": [darwin_path(CONFIGD_HOST_BIN_CONTAINER)],
        "RootedSimulatorPath": True,
        "MachServices": {"com.apple.SystemConfiguration.configd": True},
        "LimitLoadToSessionType": "System",
        "StandardOutPath": f"{logs_darwin}/{CONFIGD_HOST_ADAPTER_LABEL}.stdout.log",
        "StandardErrorPath": f"{logs_darwin}/{CONFIGD_HOST_ADAPTER_LABEL}.stderr.log",
    }
    configd_job_path = config_jobs / f"{CONFIGD_HOST_ADAPTER_LABEL}.plist"
    configd_job_path.write_bytes(plistlib.dumps(configd_host_plist, sort_keys=False))
    os.chmod(configd_job_path, 0o644)

    for label in UI_JOBS:
        ui_extra = {"XSIM_RUNTIME_HOST_INIT": "1"}
        if metal_enabled:
            ui_extra["XSIM_CA_SOFTWARE_RENDERER"] = "0" if label == "com.apple.backboardd" else "1"
        if label == "com.apple.SpringBoard" and audio_bridge_darwin is not None:
            ui_extra["DYLD_INSERT_LIBRARIES"] = f"{sim_inject}:{audio_bridge_darwin}"
        write_rewritten_job(ui_jobs, label, ui_extra)

    sim_label = f"org.xsim.device.{udid}.launchd_sim"
    bootstrap_plist = {
        "Bootstrap": {
            "Self": self_env,
            "Child": child_env,
            "ChildDefaults": child_defaults_env,
            "Paths": [f"{session_darwin}/config/jobs"],
            "SimulatorRuntimeRoot": overlay_darwin,
        },
        "LogAllBootstrapErrors": bool(debug_logs),
        "LogToFlatFile": bool(debug_logs),
    }
    (config_dir / "launchd_bootstrap.plist").write_bytes(plistlib.dumps(bootstrap_plist, sort_keys=False))
    os.chmod(config_dir / "launchd_bootstrap.plist", 0o644)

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
    (config_dir / "parent-job.plist").write_bytes(plistlib.dumps(parent_job, sort_keys=False))
    os.chmod(config_dir / "parent-job.plist", 0o644)

    spawn_env = {
        "sim_label": sim_label,
        "overlay_darwin": overlay_darwin,
        "helpers_darwin": "/Volumes/SystemRoot/usr/local/libexec/xsim/helpers",
        "liblaunch_sim": f"{overlay_darwin}/usr/lib/system/host/liblaunch_sim.dylib",
        "data_darwin": data_darwin,
        "logs_darwin": logs_darwin,
        "env": {
            **self_env,
            "DYLD_INSERT_LIBRARIES": sim_inject,
        },
        "audio_dylib_darwin": audio_bridge_darwin,
    }
    spawn_env_path = session_dir / "spawn-env.json"
    spawn_env_path.write_text(json.dumps(spawn_env, indent=2) + "\n")
    os.chmod(spawn_env_path, 0o644)

    return {
        "udid": udid,
        "sim_label": sim_label,
        "overlay_darwin": overlay_darwin,
        "session_darwin": session_darwin,
        "data_darwin": data_darwin,
        "boot_profile": boot_profile,
        "self_env": self_env,
        "child_env": child_env,
        "deferred_jobs": deferred_list,
        "capture_ui_logs": capture_ui_logs,
    }


def run_darling(
    prefix: Path,
    *args: str,
    env_extra: dict[str, str] | None = None,
    check: bool = True,
    timeout: float | None = None,
) -> subprocess.CompletedProcess:
    env = dict(os.environ)
    env["DPREFIX"] = str(prefix)
    if env_extra:
        env.update(env_extra)
    return subprocess.run(
        ["darling", *args],
        env=env,
        check=check,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def wait_for_log_marker(log_path: Path, marker: str, timeout: float = 20.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if log_path.is_file():
            content = log_path.read_text(errors="replace")
            if marker in content:
                return
        time.sleep(0.005)
    tail = log_path.read_text(errors="replace")[-1000:] if log_path.is_file() else "<missing>"
    raise TimeoutError(f"Timed out waiting for {marker!r} in {log_path}; tail={tail!r}")


def start_mdns_bridge(
    socket_dir: Path,
    logs_dir: Path,
    timeout: float = 10.0,
) -> subprocess.Popen[bytes] | None:
    """Start in-container `xsim_mdns_bridge` listening on `<socket_dir>/mdns.sock` if packaged."""
    bridge_bin = Path(MDNS_BRIDGE_BIN_CONTAINER)
    if not bridge_bin.is_file():
        return None
    sock_path = socket_dir / "mdns.sock"
    sock_path.unlink(missing_ok=True)
    log_path = logs_dir / "mdns-bridge.log"
    log_path.write_text("", encoding="utf-8")
    proc = subprocess.Popen(
        [str(bridge_bin), "--socket", str(sock_path), "--log", str(log_path)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            err_bytes = proc.stderr.read() if proc.stderr is not None else b""
            err_text = err_bytes.decode("utf-8", errors="replace")
            tail = log_path.read_text(errors="replace")[-1000:] if log_path.is_file() else ""
            raise RuntimeError(f"xsim_mdns_bridge exited early rc={proc.returncode}: {err_text} {tail}".strip())
        if (
            log_path.is_file()
            and "xsim-mdns-bridge ready " in log_path.read_text(errors="replace")
            and sock_path.is_socket()
        ):
            return proc
        time.sleep(0.01)
    proc.terminate()
    with contextlib.suppress(subprocess.TimeoutExpired):
        proc.wait(timeout=2.0)
    tail = log_path.read_text(errors="replace")[-1000:] if log_path.is_file() else ""
    raise TimeoutError(f"Timed out waiting for xsim_mdns_bridge ready; tail={tail!r}")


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
) -> list[tuple[str, str, str, list[str], list[str]]]:
    """Build `(name, label, ready_marker, env_list, argv)` tuples for display/Metal host services."""
    display_bin = "/Volumes/SystemRoot/usr/local/libexec/xsim/display"
    socket_darwin = darwin_path(CONTAINER_SOCKET_MOUNT)
    coresim_darwin = darwin_path(CONTAINER_CORESIM_MOUNT)
    host_sfb = (
        f"{coresim_darwin}/Library/Developer/PrivateFrameworks/CoreSimulator.framework"
        "/Versions/A/Frameworks/SimFramebuffer.framework/Versions/A/SimFramebuffer"
    )
    trace_env = ["XSIM_FRAME_TRACE=1"] if frame_trace else []

    prepared_indigo = Path(CONTAINER_PREPARED_MOUNT) / "bridges" / "indigo-input-bridge"
    indigo_bin = (
        f"{darwin_path(CONTAINER_PREPARED_MOUNT)}/bridges/indigo-input-bridge"
        if prepared_indigo.is_file()
        else f"{display_bin}/indigo-input-bridge"
    )
    services = [
        (
            "iosurface-remote-server",
            "org.xsim.display.iosurface-remote-server",
            "IOSurface.Remote ready",
            [
                "XSIM_HOST_BOOTSTRAP_CONTEXT=inherited",
                "DYLD_FORCE_FLAT_NAMESPACE=1",
                f"DYLD_FRAMEWORK_PATH={display_bin}",
                f"DYLD_LIBRARY_PATH={display_bin}",
                "XSIM_HOST_XPC_STRING_WIRE=1",
                "XSIM_IOSURFACE_QUIET=1",
                *(["XSIM_IOSURFACE_DIAG=1"] if iosurface_diag else []),
                "DYLD_INSERT_LIBRARIES="
                + ":".join(
                    f"{display_bin}/{lib}"
                    for lib in ("XsimUlock.dylib", "XsimXPCShmem.dylib", "XsimXPCStringWire.dylib")
                ),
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
                "XSIM_HOST_BOOTSTRAP_CONTEXT=inherited",
                "DYLD_FORCE_FLAT_NAMESPACE=1",
                f"DYLD_FRAMEWORK_PATH={display_bin}",
                f"DYLD_LIBRARY_PATH={display_bin}",
                "SIMULATOR_FRAMEBUFFER_FRAMEWORK=1",
                *([] if disable_shm_ring else [f"XSIM_FRAME_SHM_PATH={socket_darwin}/frames.shm"]),
                *(
                    [f"XSIM_METAL_VULKAN_SOCKET={darwin_path(metal_socket_container)}"]
                    if metal_socket_container
                    else []
                ),
                *trace_env,
                "DYLD_INSERT_LIBRARIES="
                + ":".join(
                    f"{display_bin}/{lib}"
                    for lib in ("XsimLog.dylib", "XsimWeakMap.dylib", "XsimFence.dylib", "XsimUlock.dylib")
                ),
            ],
            [
                f"{display_bin}/sfb-listener",
                "com.apple.CoreSimulator.SimFramebufferServer",
                f"{socket_darwin}/display.sock",
                "--runtime",
                "--width",
                str(width),
                "--height",
                str(height),
                "--scale",
                str(scale),
                "--refresh-centihz",
                str(refresh_centihz),
                "--display-name",
                "LCD",
                "--trace-origin",
                "0",
                "--apple-library",
                host_sfb,
            ],
        ),
        (
            "indigo-input-bridge",
            "org.xsim.display.indigo-input-bridge",
            "registration listener ready",
            [
                "XSIM_HOST_BOOTSTRAP_CONTEXT=inherited",
                "DYLD_FORCE_FLAT_NAMESPACE=1",
                f"DYLD_FRAMEWORK_PATH={display_bin}",
                f"DYLD_LIBRARY_PATH={display_bin}",
            ],
            [indigo_bin, f"{socket_darwin}/input.sock"],
        ),
    ]
    if metal_socket_container:
        metal_env = [
            "XSIM_HOST_BOOTSTRAP_CONTEXT=inherited",
            "DYLD_FORCE_FLAT_NAMESPACE=1",
            f"DYLD_FRAMEWORK_PATH={display_bin}",
            f"DYLD_LIBRARY_PATH={display_bin}",
            "XSIM_HOST_XPC_STRING_WIRE=1",
            "XSIM_HOST_XPC_SHMEM_WIRE=1",
            *trace_env,
            "DYLD_INSERT_LIBRARIES="
            + ":".join(
                f"{display_bin}/{lib}"
                for lib in ("XsimUlock.dylib", "XsimXPCStringWire.dylib", "XsimXPCShmemWire.dylib")
            ),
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


def build_host_and_parent_batch_script(
    *,
    services: Sequence[tuple[str, str, str, list[str], list[str]]],
    logs_darwin: str,
    launchctl_ctx_darwin: str,
    parent_plist_darwin: str,
    mdns_sock_darwin: str | None = None,
) -> str:
    """Build a single Darling `/bin/sh -c` script launching all host services and `parent-job.plist`."""
    lines = ["pids=''"]
    if mdns_sock_darwin:
        quoted_sock = shlex.quote(mdns_sock_darwin)
        lines.append("mkdir -p /private/var/run")
        lines.append(f"ln -sf {quoted_sock} /private/var/run/mDNSResponder")
        lines.append(f"if [ -d /var/run ] && [ ! -L /var ]; then ln -sf {quoted_sock} /var/run/mDNSResponder; fi")
    for name, label, _marker, env_list, cmd_args in services:
        darwin_log = f"{logs_darwin}/{name}.log"
        argv = [
            launchctl_ctx_darwin,
            "submit",
            "-l",
            label,
            "-o",
            darwin_log,
            "-e",
            darwin_log,
            "--",
            "/usr/bin/env",
            *env_list,
            *cmd_args,
        ]
        lines.append(f"{shlex.join(argv)} &")
        lines.append('pids="$pids $!"')
    lines.append(f"/bin/launchctl load {shlex.quote(parent_plist_darwin)} &")
    lines.append('pids="$pids $!"')
    lines.append("rc=0")
    lines.append('for pid in $pids; do wait "$pid" || rc=$?; done')
    lines.append('exit "$rc"')
    return "\n".join(lines)


def wait_for_host_services_ready(
    *,
    logs_dir: Path,
    services: Sequence[tuple[str, str, str, list[str], list[str]]],
    timeout: float = 20.0,
) -> dict[str, float]:
    """Wait concurrently for all host service logs to emit their ready markers."""
    t0 = time.monotonic()

    def _wait_one(name: str, marker: str) -> float:
        wait_for_log_marker(logs_dir / f"{name}.log", marker, timeout=timeout)
        return round((time.monotonic() - t0) * 1000.0, 2)

    timings: dict[str, float] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(services))) as pool:
        futs = {pool.submit(_wait_one, name, marker): name for name, _, marker, _, _ in services}
        for fut in futs:
            timings[futs[fut]] = fut.result()
    return timings


def _sample_shm_ratios(
    shm_path: Path,
    cache: dict[str, tuple[int, tuple[float, float, int]]] | None = None,
) -> tuple[float, float, int] | None:
    """Sample latest `frames.shm` (`XSFR` v1) ring slot returning `(nonblack_frac, colorful_frac, bucket_count)`."""
    if not shm_path.is_file():
        return None
    with contextlib.suppress(OSError, ValueError, struct.error):
        file_size = shm_path.stat().st_size
        if file_size < 64:
            return None
        with shm_path.open("rb") as fh:
            hdr = fh.read(64)
            if len(hdr) != 64:
                return None
            magic, ver, hdr_sz, slot_cnt, slot_cap, seq, slot, w, h, bpr, pix_fmt, payload_len, _ = struct.unpack(
                "<IIIIQQIIIIIQI", hdr
            )
            if (
                magic != 0x52465358
                or ver != 1
                or hdr_sz != 64
                or seq < 1
                or slot >= slot_cnt
                or w == 0
                or h == 0
                or bpr < w * 4
                or payload_len != bpr * h
                or payload_len > slot_cap
                or pix_fmt not in (0x42475241, 0x52474241)
            ):
                return None
            cache_key = str(shm_path)
            if cache is not None:
                cached = cache.get(cache_key)
                if cached is not None and cached[0] == seq:
                    return cached[1]
            slot_off = 64 + slot * slot_cap
            if slot_off + payload_len > file_size:
                return None
            step_y = max(1, min(32, h // 16))
            step_x = max(1, min(32, w // 16))
            bgra = pix_fmt == 0x42475241
            row_bytes = w * 4
            total = 0
            non_black = 0
            colorful = 0
            buckets: set[int] = set()
            for y in range(0, h, step_y):
                fh.seek(slot_off + y * bpr)
                row = fh.read(row_bytes)
                if len(row) != row_bytes:
                    return None
                for x in range(0, w, step_x):
                    off = x * 4
                    if bgra:
                        b, g, r = row[off], row[off + 1], row[off + 2]
                    else:
                        r, g, b = row[off], row[off + 1], row[off + 2]
                    total += 1
                    hi = max(r, g, b)
                    lo = min(r, g, b)
                    if hi > 12:
                        non_black += 1
                    if hi - lo > 18:
                        colorful += 1
                    buckets.add(((r >> 4) << 8) | ((g >> 4) << 4) | (b >> 4))
        if total <= 0:
            return None
        result = (non_black / total, colorful / total, len(buckets))
        if cache is not None:
            cache[cache_key] = (seq, result)
        return result
    return None


def _shm_has_home_ui(
    shm_path: Path,
    cache: dict[str, tuple[int, tuple[float, float, int]]] | None = None,
) -> bool:
    """Return True when the latest `frames.shm` slot looks like a rendered Home UI frame."""
    sampled = _sample_shm_ratios(shm_path, cache=cache)
    if sampled is None:
        return False
    non_black_frac, colorful_frac, bucket_count = sampled
    return non_black_frac >= 0.002 and (colorful_frac >= 0.005 or bucket_count >= 16)


def _ensure_owned_uid_gid(root: Path, uid: int = 1000, gid: int = 1000) -> None:
    """Recursively ensure `root` and its descendants belong to `uid:gid` without subprocess overhead."""
    stack: list[Path] = [root]
    while stack:
        cur = stack.pop()
        try:
            st = os.lstat(cur)
        except OSError:
            continue
        if st.st_uid != uid or st.st_gid != gid:
            with contextlib.suppress(OSError):
                os.lchown(cur, uid, gid)
        if stat.S_ISDIR(st.st_mode):
            with contextlib.suppress(OSError), os.scandir(cur) as it:
                for entry in it:
                    stack.append(Path(entry.path))


def _shm_has_full_wallpaper(
    shm_path: Path,
    cache: dict[str, tuple[int, tuple[float, float, int]]] | None = None,
) -> bool:
    """Return True when the latest `frames.shm` slot shows settled full-screen wallpaper colors."""
    sampled = _sample_shm_ratios(shm_path, cache=cache)
    if sampled is None:
        return False
    non_black_frac, colorful_frac, _ = sampled
    return non_black_frac >= 0.85 and colorful_frac >= 0.30


DEFERRED_WALLPAPER_SETTLE_DELAY_S = 0.5
DEFERRED_NO_WALLPAPER_FALLBACK_S = 25.0


def _should_trigger_deferred_jobs(
    *,
    boot_profile: str,
    home_ready_exists: bool,
    home_seen_at: float | None,
    wallpaper_seen_at: float | None,
    now_mono: float,
) -> bool:
    """Return True when deferred daemon bootstrap should start without racing initial Home settle."""
    if home_ready_exists:
        return True
    if home_seen_at is None:
        return False
    if boot_profile == "fast":
        return True
    if wallpaper_seen_at is not None and (now_mono - wallpaper_seen_at) >= DEFERRED_WALLPAPER_SETTLE_DELAY_S:
        return True
    return (now_mono - home_seen_at) >= DEFERRED_NO_WALLPAPER_FALLBACK_S


def main(argv: Sequence[str] | None = None) -> int:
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
    phases: dict[str, float] = {}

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
    dyld_cache_darwin = (
        darwin_path(CONTAINER_DYLD_CACHE_MOUNT) if (dyld_cache_dir / "dyld_sim_shared_cache_x86_64").is_file() else None
    )

    device_dir = session_dir / "device"
    data_dir = device_dir / "data"
    logs_dir = session_dir / "logs"
    host_home_dir = session_dir / "host-home"
    device_dir.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    logs_dir.mkdir(parents=True, exist_ok=True)
    host_home_dir.mkdir(parents=True, exist_ok=True)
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

    # 1. Start L2 mDNS bridge in parallel with prefix/device/job staging
    mdns_proc: subprocess.Popen[bytes] | None = None
    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as mdns_pool:
        mdns_fut = mdns_pool.submit(start_mdns_bridge, socket_dir, logs_dir)
        accounts_updated = ensure_prefix_accounts(prefix)
        ensure_device_data(data_dir)
        try:
            stage_timezone(prefix, host_tz)
        except OSError as exc:
            print(f"[xsim-boot] warning: staging timezone {host_tz!r} failed: {exc}", file=sys.stderr, flush=True)
        device_unmigrated = not (data_dir / "Library/Preferences/com.apple.migration.plist").is_file()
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
        target_uid = 1000 if os.geteuid() == 0 else os.geteuid()
        target_gid = 1000 if os.getegid() == 0 else os.getegid()
        for owned_root in (
            session_dir / "config",
            session_dir / "ui-config",
            session_dir / "deferred-config",
            logs_dir,
            host_home_dir,
        ):
            _ensure_owned_uid_gid(owned_root, target_uid, target_gid)
        ensure_networking_writable_dirs(data_dir)
        mdns_proc = mdns_fut.result()
    phases["prepare_stage_ms"] = round((time.monotonic() - t_start) * 1000.0, 2)

    # 2. Start darlingserver, link /var/run/mDNSResponder inside overlayfs, and launch host services
    try:
        prefix_tmp = prefix / "private/var/tmp"
        prefix_tmp.mkdir(parents=True, exist_ok=True)
        os.chmod(prefix_tmp, 0o1777)

        t_srv = time.monotonic()
        dserver_env = (
            {"XSIM_DSERVER_CALL_STATS": str(logs_dir / "dserver-call-stats.txt")}
            if os.environ.get("XSIM_FRAME_TRACE") == "1"
            else None
        )
        mdns_sock_darwin = f"{darwin_path(CONTAINER_SOCKET_MOUNT)}/mdns.sock" if mdns_proc is not None else None
        phases["mdns_link_ms"] = 0.0

        self_env = staged["self_env"]
        assert isinstance(self_env, dict)
        display_bin = "/Volumes/SystemRoot/usr/local/libexec/xsim/display"
        launchctl_ctx = f"{display_bin}/launchctl-context"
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
        )
        for svc_name, _, _, _, _ in services:
            (logs_dir / f"{svc_name}.log").unlink(missing_ok=True)
        batch_script = build_host_and_parent_batch_script(
            services=services,
            logs_darwin=logs_darwin,
            launchctl_ctx_darwin=launchctl_ctx,
            parent_plist_darwin=f"{staged['session_darwin']}/config/parent-job.plist",
            mdns_sock_darwin=mdns_sock_darwin,
        )
        res_batch = run_darling(
            prefix,
            "shell",
            "/bin/sh",
            "-c",
            batch_script,
            env_extra=dserver_env,
            check=False,
        )
        if res_batch.returncode != 0:
            raise RuntimeError(
                f"darlingserver/host/parent startup failed: rc={res_batch.returncode} "
                f"stdout={res_batch.stdout!r} stderr={res_batch.stderr!r}"
            )
        batch_ms = round((time.monotonic() - t_srv) * 1000.0, 2)
        phases["darlingserver_ready_ms"] = batch_ms
        phases["load_parent_ms"] = batch_ms
        host_svc_timings = wait_for_host_services_ready(
            logs_dir=logs_dir,
            services=services,
            timeout=20.0,
        )
        phases["host_services_ms"] = round((time.monotonic() - t_srv) * 1000.0, 2)

        liblaunch_sim = f"{staged['overlay_darwin']}/usr/lib/system/host/liblaunch_sim.dylib"
        helpers_darwin = "/Volumes/SystemRoot/usr/local/libexec/xsim/helpers"
        t_imp = time.monotonic()
        sorted_env = [f"{k}={v}" for k, v in sorted(self_env.items())]
        res_imp = run_darling(
            prefix,
            "shell",
            "/bin/sh",
            "-c",
            (
                'XSIM_BOOTSTRAP_REGISTRAR_EUID=1000 "$1" register-parent "$2" "$3" && '
                'shift 3 && exec /usr/bin/env -i XSIM_BOOTSTRAP_SPAWN_DEFAULT_STDIO=1 "$@"'
            ),
            "_",
            f"{helpers_darwin}/bootstrap-host-rendezvous",
            liblaunch_sim,
            str(staged["sim_label"]),
            f"{helpers_darwin}/bootstrap-numeric-exec",
            f"{helpers_darwin}/bootstrap-runtime-launch",
            liblaunch_sim,
            str(staged["sim_label"]),
            str(staged["data_darwin"]),
            f"{staged['session_darwin']}/logs/import.stdout.log",
            f"{staged['session_darwin']}/logs/import.stderr.log",
            f"{staged['overlay_darwin']}/bin/launchctl",
            "bootstrap",
            "system",
            f"{staged['session_darwin']}/ui-config/jobs",
            "--",
            *sorted_env,
            check=False,
        )
        if res_imp.returncode != 0:
            raise RuntimeError(f"register-and-import-ui failed: {res_imp.stdout!r} {res_imp.stderr!r}")
        imp_ms = round((time.monotonic() - t_imp) * 1000.0, 2)
        phases["register_and_import_ui_ms"] = imp_ms
        phases["register_host_ms"] = 0.0
        phases["import_ui_ms"] = imp_ms
        phases["total_in_container_launch_ms"] = round((time.monotonic() - t_start) * 1000.0, 2)

        phases_file = session_dir / "boot-phases.json"
        memory_limit_bytes = read_cgroup_memory_limit_bytes()

        def write_boot_phases() -> None:
            payload = {
                "boot_profile": args.boot_profile,
                "metal_enabled": metal_enabled,
                "networking_l2": mdns_proc is not None,
                "icons_cache_owned": icons_cache_owned,
                "accounts_updated": accounts_updated,
                "host_tz": host_tz,
                "memory_limit_bytes": memory_limit_bytes,
                "phases_ms": phases,
                "host_services_ms": host_svc_timings,
                "deferred_jobs": staged["deferred_jobs"],
            }
            phases_file.write_text(json.dumps(payload, indent=2) + "\n")
            os.chmod(phases_file, 0o644)

        write_boot_phases()

        def mark_phase(key: str) -> None:
            if key not in phases:
                phases[key] = round((time.monotonic() - t_start) * 1000.0, 2)
                write_boot_phases()

        print("XSIM_BOOT_DISPATCHED", json.dumps(phases), flush=True)

        stopping = False

        def _on_signal(_signum: int, _frame: object) -> None:
            nonlocal stopping
            stopping = True

        signal.signal(signal.SIGTERM, _on_signal)
        signal.signal(signal.SIGINT, _on_signal)

        home_ready_marker = session_dir / "home-ready"
        home_ready_written = home_ready_marker.is_file()
        deferred_loaded = not staged["deferred_jobs"]
        home_seen_at: float | None = None
        wallpaper_seen_at: float | None = None
        shm_path = socket_dir / "frames.shm"
        shm_ratio_cache: dict[str, tuple[int, tuple[float, float, int]]] = {}
        while not stopping:
            if not home_ready_written or not deferred_loaded:
                home_ready_exists = home_ready_marker.is_file()
                if "first_frame_ms" not in phases and _sample_shm_ratios(shm_path, cache=shm_ratio_cache) is not None:
                    mark_phase("first_frame_ms")
                if home_seen_at is None and (home_ready_exists or _shm_has_home_ui(shm_path, cache=shm_ratio_cache)):
                    home_seen_at = time.monotonic()
                    mark_phase("home_ui_seen_ms")
                if (
                    not home_ready_exists
                    and home_seen_at is not None
                    and args.boot_profile != "fast"
                    and wallpaper_seen_at is None
                    and _shm_has_full_wallpaper(shm_path, cache=shm_ratio_cache)
                ):
                    wallpaper_seen_at = time.monotonic()
                    mark_phase("wallpaper_seen_ms")
                now_mono = time.monotonic()
                should_trigger = _should_trigger_deferred_jobs(
                    boot_profile=str(args.boot_profile),
                    home_ready_exists=home_ready_exists,
                    home_seen_at=home_seen_at,
                    wallpaper_seen_at=wallpaper_seen_at,
                    now_mono=now_mono,
                )
                if should_trigger:
                    if not home_ready_written:
                        home_ready_written = True
                        if not home_ready_exists:
                            with contextlib.suppress(OSError):
                                home_ready_marker.write_text("1\n")
                        mark_phase("home_ready_ms")
                    if not deferred_loaded:
                        deferred_loaded = True
                        t_def = time.monotonic()
                        res_def = run_darling(
                            prefix,
                            "shell",
                            "/usr/bin/env",
                            "-i",
                            "XSIM_BOOTSTRAP_SPAWN_DEFAULT_STDIO=1",
                            f"{helpers_darwin}/bootstrap-numeric-exec",
                            f"{helpers_darwin}/bootstrap-runtime-launch",
                            liblaunch_sim,
                            str(staged["sim_label"]),
                            str(staged["data_darwin"]),
                            f"{staged['session_darwin']}/logs/deferred.stdout.log",
                            f"{staged['session_darwin']}/logs/deferred.stderr.log",
                            f"{staged['overlay_darwin']}/bin/launchctl",
                            "bootstrap",
                            "system",
                            f"{staged['session_darwin']}/deferred-config/jobs",
                            "--",
                            *sorted_env,
                            check=False,
                        )
                        phases["deferred_jobs_ms"] = round((time.monotonic() - t_def) * 1000.0, 2)
                        phases["deferred_rc"] = res_def.returncode
                        write_boot_phases()
            time.sleep(0.5 if (home_ready_written and deferred_loaded) else 0.1)

        with contextlib.suppress(subprocess.TimeoutExpired):
            run_darling(
                prefix,
                "shutdown",
                env_extra={"XSIM_FAST_SHUTDOWN": "1"},
                check=False,
                timeout=2.0,
            )
        return 0
    finally:
        if mdns_proc is not None and mdns_proc.poll() is None:
            mdns_proc.terminate()
            try:
                mdns_proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                mdns_proc.kill()
                mdns_proc.wait(timeout=2.0)


if __name__ == "__main__":
    raise SystemExit(main())
