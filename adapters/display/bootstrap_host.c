/* Registration context for host services launched by the real manager. */
#include "bootstrap_legacy.h"
extern uint32_t mach_task_self_;

int xsim_bootstrap_host_context(uint32_t bootstrap, uint32_t *port)
{
    extern char *getenv(const char *);
    extern int strcmp(const char *, const char *);
    extern int task_get_special_port(uint32_t, int, uint32_t *);
    if (!port) return 4;
    *port = 0;
    const char *mode = getenv("XSIM_HOST_BOOTSTRAP_CONTEXT");
    if (!mode || !strcmp(mode, "per-user"))
        return xsim_bootstrap_legacy_user_context(bootstrap, port);
    if (strcmp(mode, "inherited")) return 4;
    return task_get_special_port(mach_task_self_, 4, port);
}
