#ifndef XSIM_METAL_HOST_COMPAT_H
#define XSIM_METAL_HOST_COMPAT_H
#include <stdint.h>

/* Configure before MTLCreateSystemDefaultDevice(), clear after connection setup.
 * Caller retains ownership of its own parent-host bootstrap send right; this
 * module retains an explicit reference when configured. When unset and
 * XSIM_METAL_HOST_STANDALONE=1, lookups use the process's task bootstrap port. */
int xsim_metal_host_use_parent_port(uint32_t parent);
void xsim_metal_host_clear_parent_port(void);
int xsim_metal_host_check_xpc_image(const void *base);
int xsim_metal_host_check_driver_image(const void *base);
#endif
