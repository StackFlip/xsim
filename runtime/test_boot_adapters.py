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
