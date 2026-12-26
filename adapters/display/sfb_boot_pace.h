#ifndef XSIM_SFB_BOOT_PACE_H
#define XSIM_SFB_BOOT_PACE_H

#include <stdint.h>

#ifndef XSIM_SFB_PACE_TEST_ONLY
extern int access(const char *, int);
extern int usleep(unsigned);
#endif

#define XSIM_BOOT_PACE_CENTIHZ 500L
#define XSIM_BOOT_PACE_SLICE_US 25000U
#define XSIM_BOOT_PACE_SLICES 8U

/* Pace cold boot-splash presentations while the supervisor holds its marker
 * during the LaunchServices scan. Deactivates permanently as soon as the
 * marker disappears, restoring full native refresh with zero per-frame checks. */
static void xsim_boot_pace_wait(const char *marker, int *active, uint64_t *vsync_anchor_ns)
{
    if (!active || !*active || !marker || !marker[0]) {
        return;
    }
    for (unsigned step = 0; step < XSIM_BOOT_PACE_SLICES; ++step) {
        if (access(marker, 0) != 0) {
            *active = 0;
            if (vsync_anchor_ns) {
                *vsync_anchor_ns = 0;
            }
            return;
        }
        usleep(XSIM_BOOT_PACE_SLICE_US);
    }
    if (access(marker, 0) != 0) {
        *active = 0;
        if (vsync_anchor_ns) {
            *vsync_anchor_ns = 0;
        }
    }
}

#endif
