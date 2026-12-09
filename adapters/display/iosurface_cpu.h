#ifndef XSIM_IOSURFACE_CPU_H
#define XSIM_IOSURFACE_CPU_H
#include <stdint.h>

/* Private port API. This descriptor is not an Apple IOSurface ABI. */
struct xsim_surface_memory {
    char name[100];
    uint64_t mapping_bytes;
    uint32_t pixel_offset;
};
int xsim_iosurface_copy_memory(const void *surface, struct xsim_surface_memory *out);
void xsim_iosurface_set_gpu_dirty(const void *surface, uint32_t dirty);
uint32_t xsim_iosurface_get_gpu_dirty(const void *surface);
#endif
