#ifndef XSIM_IOSURFACE_HOST_COMPAT_H
#define XSIM_IOSURFACE_HOST_COMPAT_H
#include <stdint.h>
/* Configure before creating connections, clear after the last lookup. The
 * caller supplies the actual parent-host bootstrap send right; this module
 * retains its own reference. A child task bootstrap right is not the parent. */
int xsim_iosurface_host_use_parent_port(uint32_t parent);
void xsim_iosurface_host_clear_parent_port(void);
#endif
