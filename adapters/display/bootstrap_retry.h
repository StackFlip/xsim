#ifndef XSIM_BOOTSTRAP_RETRY_H
#define XSIM_BOOTSTRAP_RETRY_H
#include <stdint.h>

extern int usleep(unsigned);
extern int clock_gettime(int, void *);

static inline uint64_t xsim_lookup_time_us(void)
{
    struct { long sec, nsec; } now;
    if (clock_gettime(6 /* Darwin CLOCK_MONOTONIC */, &now)) return 0;
    return (uint64_t)now.sec * 1000000 + (uint64_t)now.nsec / 1000;
}

/* UI jobs now start concurrently with the registrar. Bound both elapsed time
 * and total sleep even when the monotonic clock is unavailable. */
static inline int xsim_retry_lookup(int (*lookup)(uint32_t, const char *, uint32_t *),
                                    uint32_t parent, const char *name, uint32_t *port,
                                    unsigned budget_us)
{
    uint64_t start = xsim_lookup_time_us();
    unsigned delay = 2000, slept = 0;
    for (;;) {
        int rc = lookup(parent, name, port);
        if (rc != 1102 /* BOOTSTRAP_UNKNOWN_SERVICE */) return rc;
        uint64_t elapsed = xsim_lookup_time_us() - start;
        if (elapsed < slept) elapsed = slept;
        if (elapsed >= budget_us) return rc;
        if (delay > budget_us - elapsed) delay = (unsigned)(budget_us - elapsed);
        if (usleep(delay)) return rc;
        slept += delay;
        delay = delay < 2500 ? delay * 2 : 5000;
    }
}
#endif
