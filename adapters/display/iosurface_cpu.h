#ifndef XSIM_IOSURFACE_CPU_H
#define XSIM_IOSURFACE_CPU_H
#include <stdint.h>
#include "iosurface_model.h"

/* Private port API. This descriptor is not an Apple IOSurface ABI. */
struct xsim_surface_memory {
    char name[100];
    uint64_t mapping_bytes;
    uint32_t pixel_offset;
};
int xsim_iosurface_copy_memory(const void *surface, struct xsim_surface_memory *out);
void xsim_iosurface_set_gpu_dirty(const void *surface, uint32_t dirty);
uint32_t xsim_iosurface_get_gpu_dirty(const void *surface);
/* Non-blocking IOSurfaceLock: returns 0xe00002d5 (busy) instead of waiting
 * when another process holds a conflicting lock on the shared surface. */
int xsim_iosurface_try_lock(const void *surface, uint32_t options, uint32_t *seed);
/* Plane geometry of the shared layout. Index 0 of a non-planar surface is
 * the surface itself. Returns 0 on success, -1 for an invalid index. */
int xsim_iosurface_copy_plane(const void *surface, uint32_t index, struct xsim_surface_plane *out);
/* Returns 1 when XSIM_IOSURFACE_DIAG=1 (read once per process). */
int xsim_iosurface_diag_enabled(void);
#endif
