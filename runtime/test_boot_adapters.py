"""Exercise guest boot policy with stubbed Linux syscalls and Mach lookup."""

import shutil
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from runtime.in_container_boot import BACKGROUND_PROGRAMS

ADAPTERS = Path(__file__).resolve().parents[1] / "adapters"


class BootAdapters(unittest.TestCase):
    @unittest.skipUnless(shutil.which("clang"), "requires clang")
    def test_priority_and_retry(self) -> None:
        source = r"""
#include "kernel/sim_kernel_init.c"
#include "display/bootstrap_retry.h"
#include <assert.h>

static unsigned calls, delays, elapsed, attempts;
static int reply;
long __linux_syscall(long nr, long a, long b, long c, long d, long e, long f) {
    assert(!b && !d && !e && !f);
    if (calls++ == 0) assert(nr == XSIM_LINUX_SYS_SETPRIORITY && a == 0 && c == 10);
    else assert(nr == XSIM_LINUX_SYS_IOPRIO_SET && a == 1 && c == 16391);
    return -1;
}
int clock_gettime(int id, void *now) { return -1; }
int usleep(unsigned delay) {
    assert(delay <= 5000 && (delays || delay == 2000));
    delays++;
    elapsed += delay;
    return 0;
}
static int lookup(uint32_t parent, const char *name, uint32_t *port) {
    return ++attempts < 3 ? 1102 : reply;
}
int main(void) {
    const char *env[] = {"XSIM_BG_NICE_PROGS=chronod,navd,sleepd", 0};
    xsim_background_priority(env, "/bin/chrono");
    xsim_background_priority(env, "/bin/chronod.app");
    xsim_background_priority(env, "/bin/SpringBoard");
    xsim_background_priority(0, "navd");
    assert(!calls);
    xsim_background_priority(env, "/bin/navd");
    assert(calls == 2);
    uint32_t port = 0;
    assert(!xsim_retry_lookup(lookup, 1, "test", &port, 10000000));
    assert(attempts == 3 && elapsed == 6000);
    reply = 5;
    assert(xsim_retry_lookup(lookup, 1, "test", &port, 10000000) == 5 && attempts == 4);
    reply = 1102;
    elapsed = 0;
    assert(xsim_retry_lookup(lookup, 1, "test", &port, 10000000) == 1102);
    assert(elapsed <= 10000000 && elapsed >= 9900000);
}
"""
        with TemporaryDirectory() as tmp:
            binary = Path(tmp) / "policy"
            subprocess.run(
                ["clang", "-I", ADAPTERS, "-ffunction-sections", "-Wl,--gc-sections", "-x", "c", "-", "-o", binary],
                input=source,
                text=True,
                check=True,
            )
            subprocess.run([binary], check=True, timeout=5)

    def test_background_and_hook_exclusions(self) -> None:
        self.assertTrue({"chronod", "GeneralMapsWidget", "CalendarWidgetExtension"} <= set(BACKGROUND_PROGRAMS))
        self.assertFalse(
            set(BACKGROUND_PROGRAMS)
            & {
                "SpringBoard",
                "backboardd",
                "runningboardd",
                "launchd_sim",
                "lsd",
                "cfprefsd",
                "containermanagerd",
                "iconservicesagent",
                "PosterBoard",
                "MTLCompilerService",
            }
        )
        for file, function in (("net_proxy_sim", "start_proxy(void)"), ("a11y_host_sim", "wb_hook_excluded(")):
            body = (ADAPTERS / f"display/{file}.c").read_text().split(function, 1)[1].split("};", 1)[0]
            for name in (
                "WidgetRenderer_Default",
                "MercuryPosterExtension",
                "MTLCompilerService",
                "chronod",
                "geod",
                "lsd",
                "navd",
                "sleepd",
                "assetsd",
                "searchd",
                "contactsd",
            ):
                self.assertIn(f'"{name}"', body)

    @unittest.skipUnless(shutil.which("clang"), "requires clang")
    def test_filesystem_fast_paths_and_fallbacks(self) -> None:
        source = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdint.h>
#include <string.h>

#define XSIM_TEST_FS_BRIDGE 1
#include "kernel/filesystem_enumeration_bridge.c"

static int mock_errno;
int *__error(void) { return &mock_errno; }

static unsigned id_statat_calls, id_fstat_calls, orig_statfs_calls, orig_fstatfs_calls;
static unsigned statx_calls, lstatfs_calls, lfstatfs_calls;
static int mock_statx_rc, mock_lstatfs_rc;
static struct xsim_linux_statx mock_stx;
static uint64_t mock_lfs[15];

long __linux_syscall(long nr, long a, long b, long c, long d, long e, long f) {
    (void)a; (void)c; (void)d; (void)f;
    if (nr == XSIM_NR_STATX) {
        statx_calls++;
        if (mock_statx_rc < 0) return mock_statx_rc;
        memcpy((void *)(uintptr_t)e, &mock_stx, sizeof(mock_stx));
        return 0;
    }
    if (nr == XSIM_NR_STATFS) {
        lstatfs_calls++;
        if (mock_lstatfs_rc < 0) return mock_lstatfs_rc;
        memcpy((void *)(uintptr_t)b, mock_lfs, sizeof(mock_lfs));
        return 0;
    }
    if (nr == XSIM_NR_FSTATFS) {
        lfstatfs_calls++;
        if (mock_lstatfs_rc < 0) return mock_lstatfs_rc;
        memcpy((void *)(uintptr_t)b, mock_lfs, sizeof(mock_lfs));
        return 0;
    }
    return -38;
}

long xsim_identity_getfsstat(void *b, size_t n, int fl, int abi) {
    (void)b; (void)n; (void)fl; (void)abi; return 0;
}
long xsim_identity_fstat(int fd, void *buf, int abi) {
    (void)fd; (void)abi;
    id_fstat_calls++;
    struct xsim_stat64 *r = (struct xsim_stat64 *)buf;
    memset(r, 0, sizeof(*r));
    r->dev = 0x11223344U;
    r->ino = mock_stx.ino;
    return 0;
}
long xsim_identity_statat(int dir, const char *p, void *buf, int fl, int abi) {
    (void)dir; (void)p; (void)fl; (void)abi;
    id_statat_calls++;
    if (!buf) return -14;
    struct xsim_stat64 *r = (struct xsim_stat64 *)buf;
    memset(r, 0, sizeof(*r));
    r->dev = 0x55667788U;
    r->ino = mock_stx.ino;
    return 0;
}
long xsim_sys_getattrlistbulk(int fd, const struct xsim_attrs *a, void *b, size_t n, uint64_t o) {
    (void)fd; (void)a; (void)b; (void)n; (void)o; return 0;
}
static long mock_fsid_rc;
static long give_fsid(const void *attrs, void *buf, size_t n) {
    const struct xsim_attrs *a = attrs;
    assert(a->count == 5 && a->common == 4U && !a->volume && !a->directory && !a->file && !a->fork);
    assert(n == 12);
    if (mock_fsid_rc < 0) return mock_fsid_rc;
    const uint32_t record[3] = {12, 0x55667788U, 9};
    memcpy(buf, record, sizeof(record));
    return 0;
}
long xsim_sys_getattrlist(const char *p, const void *a, void *b, size_t n, unsigned long o) {
    assert(p && !o); return give_fsid(a, b, n);
}
long xsim_sys_fgetattrlist(int fd, const void *a, void *b, size_t n, unsigned long o) {
    assert(fd >= 0 && !o); return give_fsid(a, b, n);
}
int xsim_orig_statfs64(const char *p, void *buf) {
    (void)p;
    orig_statfs_calls++;
    struct xsim_fs64 *r = (struct xsim_fs64 *)buf;
    memset(r, 0, sizeof(*r));
    r->bsize = 4096; r->iosize = 4096; r->blocks = 100; r->fsid[0] = 77;
    memcpy(r->typename, "apfs", 5);
    memcpy(r->on, "/Volumes/SystemRoot/ios-mount", 30);
    return 0;
}
int xsim_orig_fstatfs64(int fd, void *buf) {
    (void)fd;
    orig_fstatfs_calls++;
    return xsim_orig_statfs64("/x", buf);
}

int main(void) {
    memset(&mock_stx, 0, sizeof(mock_stx));
    mock_stx.mask = 0x4fffU;
    mock_stx.blksize = 4096;
    mock_stx.links = 2;
    mock_stx.uid = 1000;
    mock_stx.gid = 1000;
    mock_stx.mode = 0100644;
    mock_stx.ino = 99999;
    mock_stx.size = 12345;
    mock_stx.blocks = 32;
    mock_stx.mtime.sec = 1700000000;
    mock_stx.btime.sec = 1600000000;
    mock_stx.mnt_id = 424242ULL;

    struct xsim_stat64 sb;
    /* 1. stat cache miss populates cache via fallback; second call hits fast path */
    assert(stat("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Foo", &sb) == 0);
    assert(id_statat_calls == 1 && sb.dev == 0x55667788U);
    assert(stat("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Foo", &sb) == 0);
    assert(id_statat_calls == 1 && sb.dev == 0x55667788U && sb.ino == 99999);
    assert(sb.size == 12345 && sb.birth.sec == 1600000000);

    /* 2. fstat hits same mnt_id cache with zero fallback */
    assert(fstat(5, &sb) == 0);
    assert(id_fstat_calls == 0 && sb.dev == 0x55667788U);

    /* 3. Negative-space stat fallbacks */
    assert(stat("/System/Library/Foo", &sb) == 0 && id_statat_calls == 2);
    assert(stat("/Volumes/SystemRoot/var/../etc", &sb) == 0 && id_statat_calls == 3);
    assert(stat("/Volumes/SystemRoot/var/Volumes/SystemRoot/x", &sb) == 0 && id_statat_calls == 4);
    assert(stat("/Volumes/SystemRoot/var/volumes/systemroot/x", &sb) == 0 && id_statat_calls == 5);
    assert(fstatat(5, "rel/sub", &sb, 0) == 0 && id_statat_calls == 6);
    assert(fstatat(5, "..", &sb, 0) == 0 && id_statat_calls == 7);
    assert(fstatat(5, "/Volumes/SystemRoot/var/x", &sb, 0x40) == 0 && id_statat_calls == 8);
    mock_stx.mode = 0120777; /* symlink: follow=1 on relative fstatat must fall back */
    assert(fstatat(5, "sym", &sb, 0) == 0 && id_statat_calls == 9);
    assert(fstatat(5, "sym", &sb, 0x20) == 0 && id_statat_calls == 9); /* nofollow hits */
    mock_stx.mode = 0100644;
    mock_statx_rc = -2;
    assert(stat("/Volumes/SystemRoot/var/missing", &sb) == 0 && id_statat_calls == 10);
    mock_statx_rc = 0;

    /* 4. statfs / fstatfs cache miss then hit with refreshed dynamic counts */
    struct xsim_fs64 fsb;
    mock_lfs[1] = 8192; mock_lfs[2] = 500; mock_lfs[3] = 200; mock_lfs[4] = 150; mock_lfs[5] = 1000; mock_lfs[6] = 900;
    assert(statfs("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Foo", &fsb) == 0);
    assert(orig_statfs_calls == 1 && fsb.fsid[0] == 0x55667788U && fsb.fsid[1] == 9);
    assert(statfs("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Foo", &fsb) == 0);
    assert(orig_statfs_calls == 1 && fsb.fsid[0] == 0x55667788U);
    assert(fsb.bsize == 8192 && fsb.blocks == 500 && fsb.bfree == 200);
    assert(strcmp(fsb.typename, "apfs") == 0);
    assert(fstatfs(5, &fsb) == 0 && orig_fstatfs_calls == 0 && fsb.bavail == 150);
    assert(statfs("/System/Library/Foo", &fsb) == 0 && orig_statfs_calls == 2);
    /* 5. The volume number is the st_dev of stat, also without the cache */
    assert(fsb.fsid[0] == 0x55667788U && fsb.fsid[1] == 9 && fsb.blocks == 100);
    mock_stx.mnt_id = 434343ULL;
    assert(fstatfs(5, &fsb) == 0 && orig_fstatfs_calls == 1 && fsb.fsid[0] == 0x55667788U);
    mock_fsid_rc = -2;
    assert(statfs("/System/Library/Foo", &fsb) == 0 && fsb.fsid[0] == 77 && mock_errno == 0);
    return 0;
}
"""
        with TemporaryDirectory() as tmp:
            binary = Path(tmp) / "fs_bridge_test"
            subprocess.run(
                ["clang", "-I", ADAPTERS, "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", binary],
                input=source,
                text=True,
                check=True,
            )
            subprocess.run([binary], check=True, timeout=5)

    @unittest.skipUnless(shutil.which("clang"), "requires clang")
    def test_boottime_cache_and_zero_retry(self) -> None:
        source = r"""
#include "kernel/sim_kernel_init.c"
#include <assert.h>
#include <string.h>

static unsigned bt_calls, sysctl_calls;
static uint64_t bt_val;
static int mock_sysctl_rc;
static struct { int64_t sec; int32_t usec; int32_t pad; } mock_tv;

uint64_t xsim_orig_mach_boottime_usec(void) {
    bt_calls++;
    return bt_val;
}
int xsim_orig_sysctl(int *name, unsigned int namelen, void *oldp, size_t *oldlenp, void *newp, size_t newlen) {
    (void)name; (void)namelen; (void)newp; (void)newlen;
    sysctl_calls++;
    if (mock_sysctl_rc != 0) return mock_sysctl_rc;
    if (oldp && oldlenp && *oldlenp >= sizeof(mock_tv)) {
        memcpy(oldp, &mock_tv, sizeof(mock_tv));
        *oldlenp = sizeof(mock_tv);
    }
    return 0;
}
long __linux_syscall(long nr, long a, long b, long c, long d, long e, long f) {
    (void)nr; (void)a; (void)b; (void)c; (void)d; (void)e; (void)f;
    return -38;
}
int main(void) {
    bt_val = 0;
    assert(xsim_interposed_mach_boottime_usec() == 0 && bt_calls == 1);
    assert(xsim_interposed_mach_boottime_usec() == 0 && bt_calls == 2);
    bt_val = 1797714589000000ULL;
    assert(xsim_interposed_mach_boottime_usec() == 1797714589000000ULL && bt_calls == 3);
    assert(xsim_interposed_mach_boottime_usec() == 1797714589000000ULL && bt_calls == 3);

    int mib[2] = {1, 21};
    struct { int64_t sec; int32_t usec; int32_t pad; } out = {0, 0, 0};
    size_t len = sizeof(out);
    /* Error must not be cached */
    mock_sysctl_rc = -1;
    assert(xsim_interposed_sysctl(mib, 2, &out, &len, NULL, 0) == -1 && sysctl_calls == 1);
    /* Zero tv_sec must not be cached */
    mock_sysctl_rc = 0;
    mock_tv.sec = 0; mock_tv.usec = 0;
    assert(xsim_interposed_sysctl(mib, 2, &out, &len, NULL, 0) == 0 && sysctl_calls == 2);
    /* Valid boottime is cached and served on subsequent calls */
    mock_tv.sec = 1797714589; mock_tv.usec = 123456;
    assert(xsim_interposed_sysctl(mib, 2, &out, &len, NULL, 0) == 0 && sysctl_calls == 3);
    assert(out.sec == 1797714589 && out.usec == 123456 && len == 16);
    out.sec = 0; out.usec = 0; len = 32;
    assert(xsim_interposed_sysctl(mib, 2, &out, &len, NULL, 0) == 0 && sysctl_calls == 3);
    assert(out.sec == 1797714589 && out.usec == 123456 && len == 16);
    /* Negative space: other MIB, newp != NULL, short buffer, oldp == NULL must fall through */
    int other[2] = {1, 1};
    assert(xsim_interposed_sysctl(other, 2, &out, &len, NULL, 0) == 0 && sysctl_calls == 4);
    assert(xsim_interposed_sysctl(mib, 2, &out, &len, &out, 4) == 0 && sysctl_calls == 5);
    len = 8;
    assert(xsim_interposed_sysctl(mib, 2, &out, &len, NULL, 0) == 0 && sysctl_calls == 6);
    assert(xsim_interposed_sysctl(mib, 2, NULL, &len, NULL, 0) == 0 && sysctl_calls == 7);
    return 0;
}
"""
        with TemporaryDirectory() as tmp:
            binary = Path(tmp) / "bt_test"
            subprocess.run(
                ["clang", "-I", ADAPTERS, "-ffunction-sections", "-Wl,--gc-sections", "-x", "c", "-", "-o", binary],
                input=source,
                text=True,
                check=True,
            )
            subprocess.run([binary], check=True, timeout=5)

    @unittest.skipUnless(shutil.which("clang"), "requires clang")
    def test_sfb_boot_pace_helper(self) -> None:
        source = r"""
#include <assert.h>
#include <stdint.h>

static unsigned access_calls, sleep_calls, total_sleep_us;
static unsigned disappear_after;

int access(const char *path, int mode) {
    (void)path; (void)mode;
    access_calls++;
    return (disappear_after > 0 && access_calls >= disappear_after) ? -1 : 0;
}
int usleep(unsigned usec) {
    sleep_calls++;
    total_sleep_us += usec;
    return 0;
}

#define XSIM_SFB_PACE_TEST_ONLY 1
#include "display/sfb_boot_pace.h"

int main(void) {
    int active = 1;
    uint64_t anchor = 999999ULL;
    /* Inactive or missing marker must do nothing */
    int inactive = 0;
    xsim_boot_pace_wait("/tmp/m", &inactive, &anchor);
    assert(access_calls == 0 && sleep_calls == 0 && anchor == 999999ULL);

    /* Marker stays present: sleeps full 200ms in 25ms slices, stays active */
    disappear_after = 0;
    xsim_boot_pace_wait("/tmp/m", &active, &anchor);
    assert(active == 1 && sleep_calls == 8 && total_sleep_us == 200000 && anchor == 999999ULL);

    /* Marker disappears mid-wait (on 3rd access): wakes early, clears active & anchor */
    access_calls = sleep_calls = total_sleep_us = 0;
    disappear_after = 3;
    xsim_boot_pace_wait("/tmp/m", &active, &anchor);
    assert(active == 0 && sleep_calls == 2 && total_sleep_us == 50000 && anchor == 0ULL);

    /* Once deactivated, subsequent calls do zero syscalls */
    access_calls = sleep_calls = 0;
    xsim_boot_pace_wait("/tmp/m", &active, &anchor);
    assert(access_calls == 0 && sleep_calls == 0);
    return 0;
}
"""
        with TemporaryDirectory() as tmp:
            binary = Path(tmp) / "pace_test"
            subprocess.run(
                ["clang", "-I", ADAPTERS, "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", binary],
                input=source,
                text=True,
                check=True,
            )
            subprocess.run([binary], check=True, timeout=5)

    @unittest.skipUnless(shutil.which("clang"), "requires clang")
    def test_realpath_fast_and_fallbacks(self) -> None:
        source = r"""
#include <assert.h>
#include <stdint.h>
#include <string.h>

#define XSIM_TEST_REALPATH 1
#include "kernel/realpath_fast_sim.c"

static unsigned orig_calls, openat2_calls;
static int mock_openat2_rc;
static const char *mock_link = "/var/lib/xsim/overlay/System/Library/CoreServices";

long __linux_syscall(long nr, long a, long b, long c, long d, long e, long f) {
    (void)a; (void)b; (void)e; (void)f;
    if (nr == XSIM_RP_NR_OPENAT2) {
        openat2_calls++;
        return mock_openat2_rc;
    }
    if (nr == XSIM_RP_NR_READLINKAT) {
        size_t n = strlen(mock_link);
        if (n > (size_t)d) n = (size_t)d;
        memcpy((void *)(uintptr_t)c, mock_link, n);
        return (long)n;
    }
    if (nr == XSIM_RP_NR_CLOSE) return 0;
    return -38;
}

char *xsim_orig_realpath(const char *path, char *resolved) {
    orig_calls++;
    if (resolved) {
        strcpy(resolved, "/FALLBACK");
        return resolved;
    }
    (void)path;
    return (char *)"/FALLBACK_ALLOC";
}

int main(void) {
    char out[1024];
    mock_openat2_rc = 9;
    /* 1. Fast path succeeds on plain runtime path */
    char *r = xsim_fast_realpath("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Library/CoreServices", out);
    assert(r == out && orig_calls == 0 && openat2_calls == 1);
    assert(strcmp(out, "/Volumes/SystemRoot/var/lib/xsim/overlay/System/Library/CoreServices") == 0);

    /* 2. Negative space: NULL resolved_name must fall back */
    r = xsim_fast_realpath("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Foo", NULL);
    assert(strcmp(r, "/FALLBACK_ALLOC") == 0 && orig_calls == 1);

    /* 3. Negative space: prefix path must fall back */
    r = xsim_fast_realpath("/Volumes/SystemRoot/var/lib/xsim/session/prefix/etc/hosts", out);
    assert(strcmp(r, "/FALLBACK") == 0 && orig_calls == 2);

    /* 4. Negative space: ".." traversal must fall back */
    r = xsim_fast_realpath("/Volumes/SystemRoot/var/lib/xsim/overlay/System/../Library", out);
    assert(strcmp(r, "/FALLBACK") == 0 && orig_calls == 3);

    /* 5. Negative space: non-SystemRoot path must fall back */
    r = xsim_fast_realpath("/System/Library/CoreServices", out);
    assert(strcmp(r, "/FALLBACK") == 0 && orig_calls == 4);

    /* 6. Negative space: openat2 ELOOP must fall back */
    mock_openat2_rc = -40;
    r = xsim_fast_realpath("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Link", out);
    assert(strcmp(r, "/FALLBACK") == 0 && orig_calls == 5);

    /* 7. Negative space: readlink returning prefix path must fall back */
    mock_openat2_rc = 9;
    mock_link = "/var/lib/xsim/session/prefix/var/tmp";
    r = xsim_fast_realpath("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Foo", out);
    assert(strcmp(r, "/FALLBACK") == 0 && orig_calls == 6);

    /* 8. Negative space: path >= PATH_MAX (1024) must fall back */
    char huge[1050];
    memcpy(huge, "/var/lib/xsim/overlay/", 22);
    memset(huge + 22, 'a', 1000);
    huge[1022] = '\0';
    mock_link = huge;
    r = xsim_fast_realpath("/Volumes/SystemRoot/var/lib/xsim/overlay/System/Foo", out);
    assert(strcmp(r, "/FALLBACK") == 0 && orig_calls == 7);
    return 0;
}
"""
        with TemporaryDirectory() as tmp:
            binary = Path(tmp) / "realpath_test"
            subprocess.run(
                ["clang", "-I", ADAPTERS, "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", binary],
                input=source,
                text=True,
                check=True,
            )
            subprocess.run([binary], check=True, timeout=5)
