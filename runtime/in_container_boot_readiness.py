"""Host service startup, frame sampling, Home UI readiness and deferred bootstrap."""

from __future__ import annotations

import concurrent.futures
import contextlib
import fcntl
import hashlib
import json
import os
import plistlib
import re
import select
import selectors
import shlex
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from typing import BinaryIO
from xml.parsers.expat import ExpatError

Ratios = tuple[float, float, int]
ShmCache = dict[str, tuple[int, Ratios]]
Sampler = Callable[[Path, ShmCache | None], Ratios | None]
PR_SET_THP_DISABLE = 41
PR_GET_THP_DISABLE = 42
PR_SET_MEMORY_MERGE = 67
IOSURFACE_DAEMON_JOBS = frozenset(
    (
        "com.apple.assetsd",
        "com.apple.photos.ImageConversionService",
        "com.apple.photos.VideoConversionService",
        "com.apple.TextInput.kbd",
        "com.apple.mediaanalysisd",
        "com.apple.quicklook.ThumbnailsAgent",
    )
)
NET_PROXY_DAEMON_JOBS = frozenset(
    (
        "com.apple.swcd",
        "com.apple.accountsd",
        "com.apple.Safari.SafeBrowsing.Service",
        "com.apple.Safari.History",
        "com.apple.webprivacyd",
        "com.apple.AppSSODaemon",
        "com.apple.nsurlsessiond",
    )
)

# Public frameworks of apps ask for these. Registering all of Apple's services costs over 1 GB of memory.
APP_SERVICE_JOBS = (
    "com.apple.usernotificationsd",
    "com.apple.AuthenticationServicesCore.AuthenticationServicesAgent",
    "com.apple.DragUI.druid",
    "com.apple.FamilyControlsAgent",
    "com.apple.FileProvider",
    "com.apple.ManagedSettingsAgent",
    "com.apple.UsageTrackingAgent",
    "com.apple.accessibility.axassetsd",
    "com.apple.akd",
    "com.apple.calaccessd",
    "com.apple.corespotlightservice",
    "com.apple.devicecheckd",
    "com.apple.financed",  # passd ends without it.
    "com.apple.gamed",
    "com.apple.healthd",
    "com.apple.linkd",
    "com.apple.mediaanalysisd",
    "com.apple.medialibraryd",  # Settings reads the media counts when opening General > About.
    "com.apple.mediaremoted",
    "com.apple.midiserver.sim",
    "com.apple.mobiletimerd",
    "com.apple.nsurlsessiond",
    "com.apple.passd",
    "com.apple.quicklook.ThumbnailsAgent",
    "com.apple.remindd",
    "com.apple.siriactionsd",
    "com.apple.storekitd",
    "com.apple.syncdefaultsd",
    "com.apple.telephonyutilities.callservicesd",
    "com.apple.translationd",
)
# Apple names every other job file after its label.
JOB_FILE_NAMES = {
    "com.apple.midiserver.sim": "com.apple.midiserver-sim.plist",
    "com.apple.splashboard": "com.apple.splashboardd.plist",
}

ZONEINFO_CONTAINER_DIR = Path("/usr/share/zoneinfo")
FALLBACK_TZ = "UTC"
_TZ_SEG = re.compile(r"[A-Za-z0-9_+-]+")


def is_valid_tz_name(zone: str) -> bool:
    return (
        bool(zone)
        and len(zone) <= 64
        and zone.isascii()
        and ".." not in zone
        and all(_TZ_SEG.fullmatch(s) for s in zone.split("/"))
    )


def resolve_host_tz(raw: str | None, zoneinfo_dir: Path = ZONEINFO_CONTAINER_DIR) -> tuple[str, str | None]:
    zone = (raw or "").strip()
    if not zone:
        return FALLBACK_TZ, None
    if not is_valid_tz_name(zone):
        return FALLBACK_TZ, f"invalid XSIM_HOST_TZ {zone[:80]!r}; using {FALLBACK_TZ}"
    if not (zoneinfo_dir / zone).is_file():
        return FALLBACK_TZ, f"XSIM_HOST_TZ {zone!r} not in {zoneinfo_dir}; using {FALLBACK_TZ}"
    return zone, None


def _ensure_owned_uid_gid(root: Path, uid: int = 1000, gid: int = 1000) -> None:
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


def stage_timezone(prefix: Path, zone: str, zoneinfo_dir: Path = ZONEINFO_CONTAINER_DIR) -> None:
    tz_root = prefix / "private/var/db/timezone"
    var_tz_root = prefix / "var/db/timezone"
    var_tz_zoneinfo = var_tz_root / "zoneinfo"
    links = (tz_root / "localtime", var_tz_root / "localtime", prefix / "private/etc/localtime")
    target = f"/var/db/timezone/zoneinfo/{zone}"
    copies = (tz_root / "zoneinfo" / zone, prefix / "usr/share/zoneinfo" / zone)
    data = (zoneinfo_dir / zone).read_bytes()
    if (
        var_tz_zoneinfo.is_symlink()
        and os.readlink(var_tz_zoneinfo) == "/usr/share/zoneinfo"
        and all(link.is_symlink() and os.readlink(link) == target for link in links)
        and all(dst.is_file() and dst.read_bytes() == data for dst in copies)
    ):
        return
    shutil.rmtree(tz_root / "zoneinfo", True)
    for dst in copies:
        if not dst.is_file() or dst.read_bytes() != data:
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.unlink(missing_ok=True)
            dst.write_bytes(data)
            os.chmod(dst, 0o644)
    var_tz_root.mkdir(parents=True, exist_ok=True)
    if var_tz_zoneinfo.is_symlink():
        if os.readlink(var_tz_zoneinfo) != "/usr/share/zoneinfo":
            var_tz_zoneinfo.unlink()
    elif var_tz_zoneinfo.is_dir():
        shutil.rmtree(var_tz_zoneinfo)
    elif var_tz_zoneinfo.exists():
        var_tz_zoneinfo.unlink()
    if not var_tz_zoneinfo.is_symlink():
        var_tz_zoneinfo.symlink_to("/usr/share/zoneinfo")
    for link in links:
        link.parent.mkdir(parents=True, exist_ok=True)
        link.unlink(missing_ok=True)
        link.symlink_to(target)
    uid, gid = os.geteuid() or 1000, os.getegid() or 1000
    for root_p in (tz_root, var_tz_root):
        _ensure_owned_uid_gid(root_p, uid, gid)
        for d, _, _ in os.walk(root_p):
            os.chmod(d, 0o755)


def open_server_pidfd(proc_root: Path = Path("/proc")) -> int | None:
    """Return a descriptor that becomes readable when darlingserver, which hosts every guest process, ends."""
    for entry in proc_root.iterdir():
        if not entry.name.isdigit():
            continue
        with contextlib.suppress(OSError):
            # "pid (comm) state ppid ..."; `darling` leaves the server to PID 1.
            name, _, rest = (entry / "stat").read_text().partition(" (")[2].rpartition(")")
            if name == "darlingserver" and rest.split()[1] == "1":
                return os.pidfd_open(int(entry.name))
    return None


def server_ended(server: int | None) -> bool:
    return server is not None and bool(select.select([server], [], [], 0)[0])


def report_server_end(prefix: Path) -> None:
    """Say why the server ended in the container's log, which outlives a deleted simulator."""
    print("[xsim-boot] darlingserver ended unexpectedly; see dserver.log", file=sys.stderr)
    with contextlib.suppress(OSError), (prefix / "private/var/log/dserver.log").open("rb") as log:
        log.seek(max(0, log.seek(0, os.SEEK_END) - 65_536))
        text = log.read()
        if (start := text.find(b"XSIM_DSERVER_")) >= 0:
            for line in text[start : start + 16_384].decode(errors="replace").splitlines():
                print(f"[xsim-boot] {line}", file=sys.stderr)
    sys.stderr.flush()


def read_cgroup_memory_limit_bytes() -> int | None:
    with contextlib.suppress(OSError):
        raw = Path("/sys/fs/cgroup/memory.max").read_text().strip()
        if raw.isdigit():
            return int(raw)
    return None


def record_memory_kills(events: str, seen: int, limit_bytes: int | None, log: Path) -> int:
    """Log it when the kernel's kill count in `events` (memory.events) rose above `seen`. Return the new count."""
    counters = dict(line.split(None, 1) for line in events.splitlines() if len(line.split()) == 2)
    kills = int(counters.get("oom_kill", "0"))
    if kills <= seen:
        return seen
    # The kernel also stops programs in here when the whole computer runs out. Only our own limit raises `max`.
    # `oom` counts it too, but it can still be 0 after several programs were stopped.
    cause = "limit" if int(counters.get("max", "0")) or int(counters.get("oom", "0")) else "host"
    limit_mib = (limit_bytes or 0) >> 20
    with log.open("a") as out:
        out.write(f"XSIM_MEMORY_KILL programs={kills} limit_mib={limit_mib} cause={cause} at={time.time():.3f}\n")
    return kills


def watch_memory_kills(
    log: Path,
    limit_bytes: int | None,
    events: Path = Path("/sys/fs/cgroup/memory.events"),
    changed: Callable[[int], bool] | None = None,
) -> None:
    """Record the programs that the kernel stops for lack of memory, until `changed` returns False."""

    def kernel_change(fd: int) -> bool:
        time.sleep(1)  # at the limit, the other counters in this file change all the time
        poller = select.poll()
        poller.register(fd, select.POLLPRI)
        poller.poll()
        return True

    seen = 0
    with contextlib.suppress(OSError, ValueError), events.open("rb", buffering=0) as source:
        while True:
            source.seek(0)
            seen = record_memory_kills(source.read(4096).decode(), seen, limit_bytes, log)
            if not (changed or kernel_change)(source.fileno()):
                return


def start_memory_watch(logs_dir: Path, limit_bytes: int | None) -> None:
    log = logs_dir / "memory.log"
    threading.Thread(target=watch_memory_kills, args=(log, limit_bytes), daemon=True).start()


@contextlib.contextmanager
def _install_stop_handlers(server: int | None = None):
    """Yield a wait function that returns True once a stop signal arrived or the server behind `server` ended."""
    # A signal can interrupt a wait while its lock is held. Never lock here.
    stop_requested = False

    def stop(_signum: int, _frame: object) -> None:
        nonlocal stop_requested
        stop_requested = True

    def wait(timeout: float) -> bool:
        if not stop_requested:
            with contextlib.suppress(InterruptedError, BlockingIOError):
                if r in select.select([r] if server is None else [r, server], [], [], timeout)[0]:
                    while os.read(r, 4096):
                        pass
        return stop_requested or server_ended(server)

    with contextlib.ExitStack() as cleanup:
        r, w = os.pipe()
        cleanup.callback(os.close, r)
        cleanup.callback(os.close, w)
        os.set_blocking(r, False)
        os.set_blocking(w, False)
        previous = signal.set_wakeup_fd(w, warn_on_full_buffer=False)
        try:
            for sig in (signal.SIGTERM, signal.SIGINT):
                cleanup.callback(signal.signal, sig, signal.signal(sig, stop))
            yield wait
        finally:
            signal.set_wakeup_fd(previous)


def mdns_socket_live(sock_path: Path, timeout: float = 0.5) -> bool:
    """Return True when an external bridge is actively listening on `sock_path`."""
    try:
        if not sock_path.is_socket():
            return False
    except OSError:
        return False
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        sock.settimeout(timeout)
        sock.connect(str(sock_path))
    except OSError:
        return False
    else:
        return True
    finally:
        sock.close()


def _ksm_merge_any(process: Path) -> bool | None:
    try:
        stats = (process / "ksm_stat").read_text()
    except OSError:
        return None
    return any(line.split() == ["ksm_merge_any:", "yes"] for line in stats.splitlines())


def disable_guest_thp() -> dict[str, int | bool]:
    """Keep sparse guest mappings on regular pages across fork and exec."""
    import ctypes

    libc = ctypes.CDLL(None, use_errno=True)
    libc.prctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
    libc.prctl.restype = ctypes.c_int
    rc = libc.prctl(PR_SET_THP_DISABLE, 1, 0, 0, 0)
    err = ctypes.get_errno()
    state = libc.prctl(PR_GET_THP_DISABLE, 0, 0, 0, 0)
    return {
        "rc": rc,
        "errno": err if rc != 0 else 0,
        "disabled": rc == 0 and state > 0 and (state & 1) == 1,
    }


def enable_guest_ksm_if_requested() -> dict[str, int | bool] | None:
    """Opt the supervisor and its future children into kernel same-page merging."""
    if os.getenv("XSIM_GUEST_KSM") != "1":
        return None

    import ctypes

    libc = ctypes.CDLL(None, use_errno=True)
    libc.prctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
    libc.prctl.restype = ctypes.c_int
    rc = libc.prctl(PR_SET_MEMORY_MERGE, 1, 0, 0, 0)
    err = ctypes.get_errno()
    return {
        "requested": True,
        "rc": rc,
        "errno": err if rc != 0 else 0,
        "pid1_merge_any": bool(_ksm_merge_any(Path("/proc/self"))),
    }


def sample_guest_ksm_inheritance(proc_root: Path = Path("/proc")) -> dict[str, int]:
    """Count readable guest processes and those reporting process-wide merging."""
    readable = enabled = 0
    with contextlib.suppress(OSError):
        for process in proc_root.iterdir():
            if process.name.isdecimal() and (merge_any := _ksm_merge_any(process)) is not None:
                readable += 1
                enabled += int(merge_any)
    return {"guest_procs_readable": readable, "guest_procs_merge_any": enabled}


def _sample_shm_ratios(
    shm_path: Path,
    cache: ShmCache | None = None,
) -> Ratios | None:
    """Return nonblack fraction, colorful fraction and color count."""
    with contextlib.suppress(OSError, ValueError, struct.error):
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
            if slot_off + payload_len > os.fstat(fh.fileno()).st_size:
                return None
            result = _sample_rows(fh, slot_off, w, h, bpr, pix_fmt == 0x42475241)
            if result is None:
                return None
        if cache is not None:
            cache[cache_key] = (seq, result)
        return result
    return None


def _sample_rows(fh: BinaryIO, slot_off: int, w: int, h: int, bpr: int, bgra: bool) -> Ratios | None:
    step_y = max(1, min(32, h // 16))
    step_x = max(1, min(32, w // 16))
    row_bytes = w * 4
    stride = step_x * 4
    black = bytes(len(range(0, w, step_x)))
    total = 0
    non_black = 0
    colorful = 0
    buckets: set[int] = set()
    for y in range(0, h, step_y):
        fh.seek(slot_off + y * bpr)
        row = fh.read(row_bytes)
        if len(row) != row_bytes:
            return None
        # Most splash rows are black. Compare only sampled RGB bytes in
        # bulk, ignoring alpha, and count black samples in the denominator.
        first, green, third = row[::stride], row[1::stride], row[2::stride]
        total += len(first)
        if first == green == third == black:
            buckets.add(0)
            continue
        red, blue = (third, first) if bgra else (first, third)
        for r, g, b in zip(red, green, blue, strict=True):
            hi = max(r, g, b)
            lo = min(r, g, b)
            if hi > 12:
                non_black += 1
            if hi - lo > 18:
                colorful += 1
            buckets.add(((r >> 4) << 8) | ((g >> 4) << 4) | (b >> 4))
    if total <= 0:
        return None
    return non_black / total, colorful / total, len(buckets)


def _shm_has_home_ui(
    shm_path: Path,
    cache: ShmCache | None = None,
    sample_ratios: Sampler = _sample_shm_ratios,
) -> bool:
    sampled = sample_ratios(shm_path, cache)
    if sampled is None:
        return False
    non_black_frac, colorful_frac, bucket_count = sampled
    return non_black_frac >= 0.002 and (colorful_frac >= 0.005 or bucket_count >= 16)


def _shm_has_full_wallpaper(
    shm_path: Path,
    cache: ShmCache | None = None,
    sample_ratios: Sampler = _sample_shm_ratios,
) -> bool:
    sampled = sample_ratios(shm_path, cache)
    if sampled is None:
        return False
    non_black, colorful, _ = sampled
    return non_black >= 0.85 and colorful >= 0.30


DEFAULT_DEFERRED_TIMEOUT_S = 120.0
MAX_POLL_TIMEOUT_S = (2**31 - 1) // 1000
HOME_WAIT_DIAG_S = 90.0
# Allow extra migration time while warning before the default 120 s bootstatus timeout.
HOME_WAIT_DIAG_COLD_S = 105.0
COLD_HOME_POLL_S = 0.1
DEFERRED_WALLPAPER_SETTLE_DELAY_S = 0.05
COLD_WALLPAPER_SETTLE_DELAY_S = 0.25
DEFERRED_NO_WALLPAPER_FALLBACK_S = 25.0


def _should_trigger_deferred_jobs(
    *,
    boot_profile: str,
    home_ready_exists: bool,
    home_seen_at: float | None,
    wallpaper_seen_at: float | None,
    now_mono: float,
    migration_ready: bool = True,
    live_home: bool = False,
    settle_delay: float = DEFERRED_WALLPAPER_SETTLE_DELAY_S,
) -> bool:
    if home_ready_exists:
        return True
    if home_seen_at is None:
        return False
    if boot_profile == "fast":
        return True
    if (
        (migration_ready or live_home)
        and wallpaper_seen_at is not None
        and now_mono >= wallpaper_seen_at + settle_delay
    ):
        return True
    return (now_mono - home_seen_at) >= DEFERRED_NO_WALLPAPER_FALLBACK_S


def launch_services_store_times(data: Path, start_ns: int, home_ms: float) -> dict[str, float]:
    """Record the last store writes before Home. Seeding may still be in progress."""
    result: dict[str, float] = {}
    pattern = re.compile(r"(SystemDataOnly-)?com\.apple\.LaunchServices-[0-9]+-v[0-9]+\.csstore")
    with contextlib.suppress(OSError), os.scandir(data / "var/db/lsd") as entries:
        for entry in entries:
            match = pattern.fullmatch(entry.name)
            if not match:
                continue
            try:
                info = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            elapsed_ms = (info.st_mtime_ns - start_ns) / 1_000_000
            if stat.S_ISREG(info.st_mode) and info.st_size and 0 <= elapsed_ms <= home_ms:
                key = "ls_system_store_mtime_ms" if match[1] else "ls_store_mtime_ms"
                result[key] = max(result.get(key, 0), round(elapsed_ms, 2))
    return result


def _ls_main_store_present(data: Path) -> bool:
    """Return True once the non-empty main LaunchServices store file exists."""
    pattern = re.compile(r"com\.apple\.LaunchServices-[0-9]+-v[0-9]+\.csstore")
    with contextlib.suppress(OSError), os.scandir(data / "var/db/lsd") as entries:
        for entry in entries:
            if not pattern.fullmatch(entry.name):
                continue
            try:
                info = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            if stat.S_ISREG(info.st_mode) and info.st_size > 0:
                return True
    return False


LIVE_HOME_RETRY_S = 3.0
LIVE_HOME_TIMEOUT_S = 3.0
MAX_HOME_SNAPSHOT_BYTES = 1024 * 1024


def _live_home(snapshot: dict, udid: str) -> bool:
    """Require the Home page control in the unlocked foreground SpringBoard tree."""
    if (
        not udid
        or snapshot.get("source") != "live_a11y"
        or str(snapshot.get("device_udid", "")).lower() != udid.lower()
        or snapshot.get("bundle_id") != "com.apple.springboard"
        or snapshot.get("locked") is not False
        or snapshot.get("cover_sheet") is not False
    ):
        return False
    for node in snapshot.get("nodes", []):
        if node.get("identifier") != "spotlight-pill" or node.get("enabled") is not True:
            continue
        rect = node.get("bounds_px", {})
        x, y = rect.get("x", -1), rect.get("y", -1)
        width, height = rect.get("width", 0), rect.get("height", 0)
        return 0 <= x < x + width <= snapshot.get("screen_width_px", 0) and 0 <= y < y + height <= snapshot.get(
            "screen_height_px", 0
        )
    return False


def _probe_live_home(device: Path, sock_path: Path) -> bool:
    import http.client

    try:
        udid = json.loads((device / "device.json").read_bytes())["device_udid"]
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(LIVE_HOME_TIMEOUT_S)
            sock.connect(str(sock_path))
            sock.sendall(b"GET /a11y/snapshot HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            with http.client.HTTPResponse(sock) as response:
                response.begin()
                if response.status != 200:
                    return False
                body = response.read(MAX_HOME_SNAPSHOT_BYTES + 1)
        return len(body) <= MAX_HOME_SNAPSHOT_BYTES and _live_home(json.loads(body), udid)
    except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError, AttributeError, RecursionError):
        return False


def _has_icon_state(device: Path) -> bool:
    from xml.parsers.expat import ExpatError

    try:
        with (device / "data/Library/SpringBoard/IconState.plist").open("rb") as stream:
            icons = plistlib.load(stream).get("iconLists")
            return isinstance(icons, list) and any(isinstance(page, list) and page for page in icons)
    except (OSError, ValueError, plistlib.InvalidFileException, AttributeError, ExpatError):
        return False


class _HomeProbe:
    """Check for an unlocked Home after the cold diagnostic, even without migration preferences."""

    def __init__(
        self,
        device: Path,
        deadline: float,
        shm: Path,
        profile: str,
        sample: Sampler,
        has_home: Callable[[Path, ShmCache, Sampler], bool],
        has_wallpaper: Callable[[Path, ShmCache, Sampler], bool],
        on_first_frame: Callable[[], None] | None,
    ):
        self.device = device
        self.shm = shm
        self.profile = profile
        self.sample_ratios = sample
        self.has_home = has_home
        self.has_wallpaper = has_wallpaper
        self.on_first_frame = on_first_frame
        self.next_probe = deadline
        self.confirmed = False
        self.cache: ShmCache = {}
        self.widgets_started = False

    def due(self) -> bool:
        now = time.monotonic()
        if now < self.next_probe or self.confirmed:
            return False
        self.next_probe = now + LIVE_HOME_RETRY_S
        return _has_icon_state(self.device)

    def sample(
        self,
        migration_ready: bool,
        exists: bool,
        phases: dict[str, float],
        mark_phase: Callable[[str], None],
    ) -> tuple[bool, bool]:
        home_seen = "home_ui_seen_ms" in phases
        wallpaper_seen = "wallpaper_seen_ms" in phases
        shm, profile = self.shm, self.profile
        probe = not migration_ready and profile == "full" and not home_seen and self.due()
        scan = not wallpaper_seen and (migration_ready or "first_frame_ms" not in phases or exists or probe)
        ratios = self.sample_ratios(shm, self.cache) if scan else None

        def current_frame(_path: Path, _cache: ShmCache | None) -> Ratios | None:
            return ratios

        if "first_frame_ms" not in phases and ratios is not None:
            mark_phase("first_frame_ms")
        if not self.widgets_started and self.on_first_frame and (ratios is not None or exists):
            self.on_first_frame()
            self.widgets_started = True
        home = (
            exists
            or home_seen
            or ((migration_ready or profile == "fast") and self.has_home(shm, self.cache, current_frame))
        )
        wallpaper = (
            (home or probe)
            and not exists
            and profile != "fast"
            and not wallpaper_seen
            and self.has_wallpaper(shm, self.cache, current_frame)
        )
        if probe and wallpaper and _probe_live_home(self.device, shm.with_name("serve.sock")):
            self.confirmed = True
            mark_phase("live_home_ms")
            home = True
        return home, home and wallpaper


def _wait_for_home(
    wait: Callable[[float], bool],
    phases: dict[str, float],
    write: Callable[[], None],
    start: float,
    marker: Path,
    shm: Path,
    profile: str,
    migration: Path | None,
    *,
    on_first_frame: Callable[[], None] | None = None,
    sample_ratios: Sampler | None = None,
    has_home_ui: Callable[[Path, ShmCache, Sampler], bool] = _shm_has_home_ui,
    has_full_wallpaper: Callable[[Path, ShmCache, Sampler], bool] = _shm_has_full_wallpaper,
    pace_marker: Path | None = None,
    ls_data_dir: Path | None = None,
) -> bool:
    if sample_ratios is None:
        sample_ratios = _sample_shm_ratios

    def mark_phase(key: str) -> None:
        phases[key] = round((time.monotonic() - start) * 1000, 2)
        write()

    if marker.is_file():
        if pace_marker is not None:
            pace_marker.unlink(missing_ok=True)
        if sample_ratios(shm, None) is not None:
            mark_phase("first_frame_ms")
        if on_first_frame:
            on_first_frame()
        mark_phase("home_ui_seen_ms")
        mark_phase("home_ready_ms")
        return not wait(0)
    home = wallpaper = None
    diag_s = HOME_WAIT_DIAG_COLD_S if migration is not None else HOME_WAIT_DIAG_S
    deadline = time.monotonic() + diag_s
    live = _HomeProbe(
        marker.parent / "device", deadline, shm, profile, sample_ratios, has_home_ui, has_full_wallpaper, on_first_frame
    )
    delay = 0.0
    pace_active = pace_marker is not None
    ls_seen_at: float | None = None
    while not wait(delay):
        migration_ready = migration is None or migration.is_file()
        if migration is not None and migration_ready and "migration_seen_ms" not in phases:
            mark_phase("migration_seen_ms")
        exists = marker.is_file()
        if pace_active and pace_marker is not None:
            now_pace = time.monotonic()
            if ls_seen_at is None and ls_data_dir is not None and _ls_main_store_present(ls_data_dir):
                ls_seen_at = now_pace
            if (
                exists
                or home is not None
                or (now_pace - start) >= 60.0
                or (ls_seen_at is not None and (now_pace - ls_seen_at) >= 3.0)
            ):
                pace_marker.unlink(missing_ok=True)
                pace_active = False
        seen, rendered = live.sample(migration_ready, exists, phases, mark_phase)
        now = time.monotonic()
        if home is None:
            if seen:
                home = now
                mark_phase("home_ui_seen_ms")
            elif now >= deadline and "home_wait_timeout_ms" not in phases:
                mark_phase("home_wait_timeout_ms")
                print(f"[xsim-boot] Home UI unseen after {diag_s}s, still polling", file=sys.stderr)
        # The migration plist can precede the first frame by several seconds.
        # Keep cold scans sparse until Home, then poll promptly for wallpaper.
        delay = 0.01
        if migration is not None and "first_frame_ms" in phases and home is None:
            delay = COLD_HOME_POLL_S if migration_ready else 0.2
        if rendered:
            wallpaper = now
            mark_phase("wallpaper_seen_ms")
        if _should_trigger_deferred_jobs(
            boot_profile=profile,
            home_ready_exists=exists,
            home_seen_at=home,
            wallpaper_seen_at=wallpaper,
            now_mono=now,
            migration_ready=migration_ready,
            live_home=live.confirmed,
            settle_delay=COLD_WALLPAPER_SETTLE_DELAY_S if migration is not None else DEFERRED_WALLPAPER_SETTLE_DELAY_S,
        ):
            if not exists:
                with contextlib.suppress(OSError):
                    marker.write_text("1\n")
            mark_phase("home_ready_ms")
            return True
    return False


def _sync_dserver_log(prefix: Path, session_dir: Path) -> None:
    src, dst = prefix / "private/var/log/dserver.log", session_dir / "dserver.log"
    with contextlib.suppress(OSError):
        if src.is_file():
            shutil.copyfile(src, dst)
            os.chmod(dst, 0o644)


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
    try:
        return subprocess.run(
            ["darling", *args],
            env=env,
            check=check,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as err:
        # The error report ends with this: how far the programs came.
        err.add_note(f"stdout={err.stdout!r} stderr={err.stderr!r}")
        raise


def _run_deferred(
    prefix: Path,
    args: list[str],
    run_darling_fn: Callable[..., subprocess.CompletedProcess] = run_darling,
) -> int:
    timeout = DEFAULT_DEFERRED_TIMEOUT_S
    if (raw := os.getenv("XSIM_DEFERRED_TIMEOUT_SECS")) is not None:
        try:
            value = float(raw)
            if not 0 < value <= MAX_POLL_TIMEOUT_S:
                raise ValueError
            timeout = value
        except ValueError:
            print(f"[xsim-boot] invalid XSIM_DEFERRED_TIMEOUT_SECS, using {timeout}s", file=sys.stderr)
    try:
        return run_darling_fn(
            prefix,
            "shell",
            "/usr/bin/env",
            "-i",
            "XSIM_BOOTSTRAP_SPAWN_DEFAULT_STDIO=1",
            *args,
            check=False,
            timeout=timeout,
        ).returncode
    except subprocess.TimeoutExpired:
        print(f"[xsim-boot] deferred bootstrap timed out after {timeout}s", file=sys.stderr)
        return 124


def run_together(run: Callable[[list[str]], int], groups: dict[str, list[str]]) -> dict[str, int]:
    """Run the command of each group at the same time and return the exit codes once all of them have ended.

    The groups after Home don't depend on each other, and each one mostly waits for its own `launchctl`.
    """
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(groups))) as pool:
        return dict(zip(groups, pool.map(run, groups.values()), strict=True))


HostService = tuple[str, str, str, list[str], list[str]]


IMAGE_KERNEL_LIBRARY = Path("/usr/libexec/darling/usr/lib/system/libxsim_kernel.dylib")


def check_image_arch(simulator_arch: str, library: Path = IMAGE_KERNEL_LIBRARY) -> None:
    """Refuse a runtime and an image of different architectures: launchd_sim would never start."""
    with library.open("rb") as handle:
        header = handle.read(8)
    cpus = {struct.pack("<2I", 0xFEEDFACF, 0x01000007): "x86_64", struct.pack("<2I", 0xFEEDFACF, 0x0100000C): "arm64"}
    image_arch = cpus.get(header)
    if image_arch is None:
        raise RuntimeError(f"Expected a thin x86_64 or arm64 library in the image: {library}")
    if image_arch != simulator_arch:
        raise RuntimeError(
            f"This runtime is prepared for {simulator_arch} simulators, and the image runs {image_arch} ones"
        )


HOST_LIBRARIES = Path("/usr/libexec/darling/usr/lib/system")


def load_commands(library: Path) -> list[bytes]:
    """Return the start of each architecture of a library."""
    with library.open("rb") as handle:
        header = handle.read(4096)
        magic, count = struct.unpack_from(">2I", header)
        starts = [0]
        if magic == 0xCAFEBABE:
            starts = [struct.unpack_from(">I", header, 16 + 20 * index)[0] for index in range(count)]
        commands = []
        for start in starts:
            handle.seek(start)
            commands.append(handle.read(32 * 1024))
    return commands


def stage_host_libraries(
    prefix: Path, sim_kernel: Path, cached: Mapping[str, Mapping[str, object]], libraries: Path = HOST_LIBRARIES
) -> bool:
    """Tell dyld whether the shared cache holds the kernel, platform and pthread libraries of this image.

    Without its record, dyld takes the libraries from the image and patches every use of them in every process.
    """
    copy = prefix / "usr/lib/system/libsystem_kernel.dylib"
    records = prefix / "private/var/db/dyld/sim-cache"
    copy.unlink(missing_ok=True)
    shutil.rmtree(records, ignore_errors=True)
    if b"_xsim_libc_functions_install" not in sim_kernel.read_bytes():
        # An older xsim prepared this runtime. The kernel library itself must then get the fork handlers of libSystem,
        # and dyld does that only for this section name. Apple's cache builder refuses a library that has it.
        kernel = (libraries / copy.name).read_bytes()
        renamed = kernel.replace(b"__libc_record\0\0\0", b"__interpose\0\0\0\0\0")
        if renamed != kernel:
            copy.parent.mkdir(parents=True, exist_ok=True)
            copy.write_bytes(renamed)
        return False
    for library, identity in cached.items():
        # LC_UUID and its size, then the UUID itself.
        command = struct.pack("<2I", 0x1B, 24) + bytes.fromhex(str(identity["uuid"]))
        if not any(command in commands for commands in load_commands(libraries / Path(library).name)):
            return False
    if cached:
        records.mkdir(parents=True)
    for library, identity in cached.items():
        inode, mtime = int(str(identity["inode"])), int(str(identity["mtime"]))
        (records / Path(library).name).symlink_to(f"{inode:#x},{mtime:#x}")
    return bool(cached)


def host_framebuffer(listener: Path) -> tuple[str, list[str]]:
    """Return Apple's SimFramebuffer below the CoreSimulator root for `listener`, and the environment it needs.

    The macOS library has x86_64 and arm64e slices only. The simulator's copy has the same functions and an arm64
    slice, but dyld loads a library of another platform only when it is told to.
    """
    framework = "/Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/"
    if listener.is_file():
        with listener.open("rb") as handle:
            if handle.read(8) == struct.pack("<2I", 0xFEEDFACF, 0x0100000C):
                platform = "Resources/Platforms/iphoneos/Library/PrivateFrameworks/"
                library = f"{framework}{platform}SimFramebuffer.framework/SimFramebuffer"
                return library, ["DARLING_ALLOW_SIMULATOR_DYLIBS=1"]
    return f"{framework}Frameworks/SimFramebuffer.framework/Versions/A/SimFramebuffer", []


def own_screen(bridges: Path) -> bool:
    """Whether the prepared runtime has xsim's own screen library and the server it talks to.

    Both come from one build and speak the same messages. Without them, a runtime prepared by an older xsim keeps
    using Apple's SimFramebuffer from Xcode.
    """
    return all((bridges / name).is_file() for name in ("XsimScreenSim.dylib", "screen-server"))


def own_libraries(bridges: Path, bridges_darwin: str) -> dict[str, str]:
    """Tell iOS to load xsim's own screen and input libraries, as far as the prepared runtime has them."""
    env = {}
    if own_screen(bridges):
        env["SIMULATOR_FRAMEBUFFER_FRAMEWORK"] = f"{bridges_darwin}/XsimScreenSim.dylib"
    if (bridges / "XsimInput.framework/XsimInput").is_file():
        env["SIMULATOR_HID_SYSTEM_MANAGER"] = f"{bridges_darwin}/XsimInput.framework"
    return env


def screen_server(
    bridges: Path,
    bridges_darwin: str,
    display_bin: str,
    coresim_darwin: str,
    arguments: Sequence[str],
    canvas: Sequence[int] | None = None,
) -> tuple[list[str], list[str]]:
    """Return the environment and the command of the server that receives the simulator's frames."""

    def inserts(*libs: str) -> str:
        return "DYLD_INSERT_LIBRARIES=" + ":".join(f"{display_bin}/{lib}.dylib" for lib in libs)

    if own_screen(bridges):
        drawn = ["--canvas-width", str(canvas[0]), "--canvas-height", str(canvas[1])] if canvas else []
        return [inserts("XsimUlock")], [f"{bridges_darwin}/screen-server", *arguments, *drawn]
    listener = bridges / "sfb-listener"
    library, library_env = host_framebuffer(listener)
    env = [
        "SIMULATOR_FRAMEBUFFER_FRAMEWORK=1",
        *library_env,
        inserts("XsimLog", "XsimWeakMap", "XsimFence", "XsimUlock"),
    ]
    command = f"{bridges_darwin if listener.is_file() else display_bin}/sfb-listener"
    # The listener takes its mode right after the service and the socket.
    target, display = arguments[:2], arguments[2:]
    apple = ["--trace-origin", "0", "--apple-library", f"{coresim_darwin}{library}"]
    return env, [command, *target, "--runtime", *display, *apple]


def wait_for_log_marker(
    log_path: Path,
    marker: str,
    timeout: float = 20.0,
    fail_markers: Sequence[str] = (),
) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if log_path.is_file():
            content = log_path.read_text(errors="replace")
            for fail in fail_markers:
                if fail in content:
                    tail = content[-1000:]
                    raise RuntimeError(f"Service failed early ({fail!r}) in {log_path}; tail={tail!r}")
            if marker in content:
                return
        time.sleep(0.005)
    tail = log_path.read_text(errors="replace")[-1000:] if log_path.is_file() else "<missing>"
    raise TimeoutError(f"Timed out waiting for {marker!r} in {log_path}; tail={tail!r}")


ICONS_CACHE_REL = Path(
    "Containers/Shared/SystemGroup/systemgroup.com.apple.lsd.iconscache/Library/Caches/com.apple.IconsCache"
)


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


def stand_in_viewer(socket_dir: Path) -> list[socket.socket]:
    """Take the connections of the screen and input servers, which end without a viewer. Nothing reads them."""
    listeners = []
    for name in ("display.sock", "input.sock"):
        path = socket_dir / name
        path.unlink(missing_ok=True)
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(path))
        path.chmod(0o666)
        listener.listen()
        listeners.append(listener)
    return listeners


def hold_for_programs(wait: Callable[[float], bool], session_dir: Path) -> None:
    """Stay up for `simctl spawn --standalone` until a stop signal, or until that `simctl` is gone.

    It holds a lock on the file as long as it runs, and the kernel releases it however it ends.
    """
    with (session_dir / "programs.lock").open("rb") as caller:
        (session_dir / "programs-ready").touch()
        while not wait(0.5):
            with contextlib.suppress(BlockingIOError):
                fcntl.flock(caller, fcntl.LOCK_SH | fcntl.LOCK_NB)
                return


def stage_host_jobs(jobs: Path, logs_darwin: str, services: Sequence[HostService]) -> None:
    jobs.mkdir(parents=True, exist_ok=True)
    jobs.chmod(0o755)
    if os.geteuid() == 0:
        os.chown(jobs, 1000, 1000)
    stale = set(jobs.iterdir())
    for name, label, _, env, argv in services:
        log = f"{logs_darwin}/{name}.log"
        payload = plistlib.dumps(
            {
                "Label": label,
                "RunAtLoad": True,
                "KeepAlive": True,
                "ProgramArguments": argv,
                "EnvironmentVariables": dict(entry.split("=", 1) for entry in env),
                "StandardOutPath": log,
                "StandardErrorPath": log,
            }
        )
        path = jobs / f"{name}.plist"
        stale.discard(path)
        if path.is_symlink() or not path.is_file() or path.read_bytes() != payload:
            path.unlink(missing_ok=True)
            path.write_bytes(payload)
            path.chmod(0o644)
            if os.geteuid() == 0:
                os.chown(path, 1000, 1000)
    for path in stale:
        path.unlink()


def build_host_and_parent_batch_script(
    *, session_darwin: str, metal: bool = False, mdns_socket: str | None = None
) -> str:
    config = shlex.quote(f"{session_darwin}/config")
    logs = shlex.quote(f"{session_darwin}/logs")
    require_metal = "XSIM_REQUIRE_METAL=1 " if metal else ""
    registrar = os.geteuid() or 1000
    # Darling's launchctl empties /var/run when it starts, so only a link made after that stays. A boot
    # without Bonjour is still useful: ln reports its error, and the boot continues.
    link_mdns = f"ln -sfn {shlex.quote(mdns_socket)} /var/run/mDNSResponder || :\n" if mdns_socket else ""
    return f"""set -e
{link_mdns}/Volumes/SystemRoot/usr/local/libexec/xsim/display/launchctl-context load {config}/host-jobs &
host=$!
/bin/launchctl load {config}/parent-job.plist
wait "$host"
: > {logs}/jobs-loaded
{require_metal}XSIM_BOOTSTRAP_FAIL_MARKER={logs}/services-failed \\
    XSIM_BOOTSTRAP_REGISTRAR_EUID={registrar} "$1" register-parent "$2" "$3"
"""


def wait_for_host_services_ready(
    *,
    logs_dir: Path,
    services: Sequence[HostService],
    timeout: float = 20.0,
) -> dict[str, float]:
    t0 = time.monotonic()

    def _wait_one(name: str, marker: str) -> float:
        fails = (
            ("Apple SFB initialization failed", "Apple SFB load failed", "Apple SFB library unreadable:")
            if name == "sfb-listener"
            else ()
        )
        wait_for_log_marker(logs_dir / f"{name}.log", marker, timeout=timeout, fail_markers=fails)
        return round((time.monotonic() - t0) * 1000.0, 2)

    timings: dict[str, float] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(services))) as pool:
        futs = {pool.submit(_wait_one, name, marker): name for name, _, marker, _, _ in services}
        for fut in futs:
            timings[futs[fut]] = fut.result()
    return timings


def launch_and_wait_for_services(
    logs_dir: Path, launch: Callable[[], None], check_services: Callable[[], dict[str, float]]
) -> dict[str, float]:
    """Check service logs concurrently with parent registration, including SFB failure markers."""
    loaded = logs_dir / "jobs-loaded"
    ready = logs_dir / "services-ready"
    failed = logs_dir / "services-failed"
    for marker in (loaded, ready, failed):
        marker.unlink(missing_ok=True)

    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as launcher:
        batch = launcher.submit(launch)
        try:
            while not loaded.is_file() and not batch.done():
                concurrent.futures.wait([batch], timeout=0.005)
            if batch.done():
                batch.result()
            timings = check_services()
            ready.touch()
        except BaseException:
            failed.touch()
            raise
        batch.result()
    return timings


def start_mdns_bridge(
    socket_dir: Path, logs_dir: Path, bridge_bin: Path, timeout: float
) -> subprocess.Popen[bytes] | None:
    sock_path = socket_dir / "mdns.sock"
    if os.environ.get("XSIM_HOST_MDNS") == "1":
        # Only the host owns this socket, including after a slow startup.
        deadline = time.monotonic() + 0.5
        for _ in range(100):
            if mdns_socket_live(sock_path, timeout=0.005) or time.monotonic() >= deadline:
                break
            time.sleep(0.005)
        return None
    if mdns_socket_live(sock_path):
        return None
    if not bridge_bin.is_file():
        return None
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
    _stop_mdns(proc)
    tail = log_path.read_text(errors="replace")[-1000:] if log_path.is_file() else ""
    raise TimeoutError(f"Timed out waiting for xsim_mdns_bridge ready; tail={tail!r}")


def _stop_mdns(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=0.4)
    except subprocess.TimeoutExpired:
        proc.kill()
        with contextlib.suppress(subprocess.TimeoutExpired):
            proc.wait(timeout=0.2)


MAX_ALLOWED_HOST_PORTS = 64
MAX_HOST_PORT_CONNS = 64


def parse_allow_host_ports(raw: str) -> list[int]:
    ports: set[int] = set()
    for token in raw.replace(",", " ").split():
        try:
            port = int(token)
        except ValueError:
            continue
        if 1 <= port <= 65535:
            ports.add(port)
            if len(ports) > MAX_ALLOWED_HOST_PORTS:
                break
    return sorted(ports)[:MAX_ALLOWED_HOST_PORTS]


class HostPortBridge:
    """Forwards container loopback TCP ports to host-authorized /run/xsim/host-port-<P>.sock sockets."""

    def __init__(self, listeners: list[tuple[socket.socket, Path]]) -> None:
        self._listeners = listeners
        self._stop = threading.Event()
        self._sem = threading.Semaphore(MAX_HOST_PORT_CONNS)
        self._selector = selectors.DefaultSelector()
        for sock, target in listeners:
            sock.setblocking(False)
            self._selector.register(sock, selectors.EVENT_READ, data=target)
        self._thread = threading.Thread(target=self._serve, name="xsim-host-ports", daemon=True)
        self._thread.start()

    def _serve(self) -> None:
        try:
            while not self._stop.is_set():
                for key, _ in self._selector.select(timeout=0.2):
                    if self._stop.is_set():
                        break
                    listener = key.fileobj
                    assert isinstance(listener, socket.socket)
                    target: Path = key.data
                    try:
                        client, _ = listener.accept()
                    except OSError:
                        continue
                    if not self._sem.acquire(blocking=False):
                        client.close()
                        continue
                    threading.Thread(
                        target=self._relay,
                        args=(client, target),
                        daemon=True,
                    ).start()
        finally:
            self._selector.close()

    def _relay(self, client: socket.socket, target: Path) -> None:
        upstream: socket.socket | None = None
        try:
            client.setblocking(True)
            with contextlib.suppress(OSError):
                client.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            upstream.connect(str(target))

            def pipe(src: socket.socket, dst: socket.socket) -> None:
                try:
                    while True:
                        chunk = src.recv(65536)
                        if not chunk:
                            break
                        dst.sendall(chunk)
                except OSError:
                    pass
                finally:
                    with contextlib.suppress(OSError):
                        dst.shutdown(socket.SHUT_WR)

            t = threading.Thread(target=pipe, args=(client, upstream), daemon=True)
            t.start()
            pipe(upstream, client)
            t.join(timeout=2.0)
        except OSError:
            pass
        finally:
            with contextlib.suppress(OSError):
                client.close()
            if upstream is not None:
                with contextlib.suppress(OSError):
                    upstream.close()
            self._sem.release()

    def close(self) -> None:
        self._stop.set()
        for sock, _ in self._listeners:
            with contextlib.suppress(OSError):
                sock.close()
        self._thread.join(timeout=1.0)


def own_ipv4_address() -> str | None:
    """Return the address of the interface that leads out, without sending anything."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
        try:
            probe.connect(("192.0.2.1", 80))
        except OSError:
            return None
        address: str = probe.getsockname()[0]
    return None if address.startswith("127.") or address == "0.0.0.0" else address


def _bind_host_port_listeners(port: int, target: Path, own_address: str | None) -> list[tuple[socket.socket, Path]]:
    bound: list[tuple[socket.socket, Path]] = []
    addresses = [(socket.AF_INET, ("127.0.0.1", port)), (socket.AF_INET6, ("::1", port))]
    if own_address is not None:
        addresses.append((socket.AF_INET, (own_address, port)))
    for family, addr in addresses:
        sock: socket.socket | None = None
        try:
            sock = socket.socket(family, socket.SOCK_STREAM)
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            if family == socket.AF_INET6:
                sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            sock.bind(addr)
            sock.listen(64)
            bound.append((sock, target))
        except OSError as exc:
            if sock is not None:
                with contextlib.suppress(OSError):
                    sock.close()
            if family == socket.AF_INET:
                print(
                    f"[xsim-boot] warning: could not bind {addr[0]}:{port} for allowed host port: {exc}",
                    file=sys.stderr,
                    flush=True,
                )
    return bound


def start_host_port_bridges(socket_dir: Path, raw_ports: str, *, host_address: bool = False) -> HostPortBridge | None:
    """Listen for each allowed port on loopback and, with host_address, on the container's own address.

    Podman's pasta gives the container the computer's LAN address. An app that uses that address, as with
    `expo start`, would otherwise connect to the container itself.
    """
    ports = parse_allow_host_ports(raw_ports)
    if not ports:
        return None
    own_address = own_ipv4_address() if host_address else None
    listeners: list[tuple[socket.socket, Path]] = []
    for port in ports:
        target = socket_dir / f"host-port-{port}.sock"
        deadline = time.monotonic() + 0.5
        while not target.is_socket() and time.monotonic() < deadline:
            time.sleep(0.01)
        if not target.is_socket():
            print(
                f"[xsim-boot] warning: missing host port bridge socket {target}",
                file=sys.stderr,
                flush=True,
            )
            continue
        listeners.extend(_bind_host_port_listeners(port, target, own_address))
    if not listeners:
        return None
    return HostPortBridge(listeners)


# A bridge with this symbol turns accessibility on itself for the first snapshot.
ACCESSIBILITY_ON_DEMAND = b"_AXSApplicationAccessibilitySetEnabled"


def set_application_accessibility(prefs_dir: Path, prepared: Path) -> None:
    """Boot with accessibility off, unless an older bridge needs it on from launch."""
    keys = ("ApplicationAccessibilityEnabled", "AccessibilityEnabled")
    plist_path = prefs_dir / "com.apple.Accessibility.plist"
    try:
        on = ACCESSIBILITY_ON_DEMAND not in (prepared / "bridges/XsimA11yHostSim.dylib").read_bytes()
    except OSError:
        on = False
    try:
        created = not plist_path.exists()
        prefs = {} if created else plistlib.loads(plist_path.read_bytes())
        if isinstance(prefs, dict) and any(bool(prefs.get(key)) != on for key in keys):
            plist_path.write_bytes(plistlib.dumps(prefs | dict.fromkeys(keys, on), fmt=plistlib.FMT_BINARY))
            if created:
                os.chmod(plist_path, 0o644)
    except (OSError, ValueError, ExpatError):
        return


def forget_loaded_voices(prefs_dir: Path) -> None:
    """Let iOS fill its voice database again: the database lasts one run, but this record of it stays."""
    plist_path = prefs_dir / "com.apple.SpeakSelection.plist"
    try:
        prefs = plistlib.loads(plist_path.read_bytes())
        if isinstance(prefs, dict) and prefs.pop("PreferencesLastLoadedOn", None) is not None:
            plist_path.write_bytes(plistlib.dumps(prefs, fmt=plistlib.FMT_BINARY))
    except (OSError, ValueError, ExpatError):
        return


def resolve_job_plist(runtime_root: Path, label: str) -> Path:
    filename = JOB_FILE_NAMES.get(label, f"{label}.plist")
    for rel in ("System/Library/LaunchDaemons", "System/Library/LaunchAngels"):
        candidate = runtime_root / rel / filename
        if candidate.is_file() or candidate.is_symlink():
            return candidate
    raise FileNotFoundError(f"Original job plist {filename} not found under {runtime_root}")


def present_daemons(runtime_root: Path, labels: Sequence[str]) -> list[str]:
    """Return the `labels` whose daemon this version of iOS has."""
    daemons = runtime_root / "System/Library/LaunchDaemons"
    return [label for label in labels if (daemons / JOB_FILE_NAMES.get(label, f"{label}.plist")).is_file()]


def launch_angels(runtime_root: Path, started: Sequence[str]) -> list[str]:
    """Return iOS's interface programs that start on request, such as the share sheet, without those already `started`.

    RunningBoard finds them only when `launchctl bootstrap --angel` has registered them.
    """
    jobs = (runtime_root / "System/Library/LaunchAngels").glob("*.plist")
    return sorted(job.stem for job in jobs if job.stem not in started)


def _stage_outputs(session: Path) -> str:
    # Include the complete job inventory so missing, added or replaced jobs invalidate the stamp.
    # The session spawn environment is regenerated on every launch.
    paths = [
        session / "config/parent-job.plist",
        session / "config/launchd_bootstrap.plist",
    ]
    for name in ("config", "ui-config", "config/first-frame", "config/angels", "deferred-config"):
        jobs = session / name / "jobs"
        paths.extend(sorted(jobs.iterdir()))
    digest = hashlib.sha256()
    for path in paths:
        # Runtime mounts can get new inode numbers across boots. Fingerprint the
        # staged link itself, and still reject it if its target has disappeared.
        info = path.lstat()
        if not (stat.S_ISREG(info.st_mode) or (stat.S_ISLNK(info.st_mode) and path.is_file())):
            raise ValueError(f"Invalid staged file: {path}")
        digest.update(str((path, info.st_ino, info.st_size, info.st_ctime_ns)).encode())
    return digest.hexdigest()


def _stage_matches(stamp: Path, fingerprint: str) -> bool:
    try:
        return stamp.read_text() == fingerprint + ":" + _stage_outputs(stamp.parent)
    except (OSError, ValueError):
        return False
