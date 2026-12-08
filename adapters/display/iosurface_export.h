#ifndef XSIM_IOSURFACE_EXPORT_H
#define XSIM_IOSURFACE_EXPORT_H

#include <stdint.h>

typedef const void *xsim_iosurface_ref;

struct xsim_iosurface_api {
    int (*lock)(xsim_iosurface_ref, uint32_t, uint32_t *);
    int (*unlock)(xsim_iosurface_ref, uint32_t, uint32_t *);
    unsigned long (*width)(xsim_iosurface_ref);
    unsigned long (*height)(xsim_iosurface_ref);
    unsigned long (*stride)(xsim_iosurface_ref);
    uint32_t (*format)(xsim_iosurface_ref);
    void *(*pixels)(xsim_iosurface_ref);
};

struct xsim_frame_trace {
    uint64_t sequence, payload_bytes;
    unsigned long width, height, stride;
    uint32_t format, flags, seed;
    unsigned char payload_sha256[32];
    int transfer_result;
    int identity_canvas;
};
typedef void (*xsim_frame_observer)(const struct xsim_frame_trace *, void *);

/* The path belongs to Darling's filesystem, for example
 * /Volumes/SystemRoot/workspace/.cache/display.sock. */
int xsim_display_connect(const char *path);

/* Configure a shared-memory ring file (`frames.shm`) for zero-copy XSSF v2
 * frame export. Pass NULL or "" to disable and keep inline v1 socket copies. */
int xsim_display_configure_shm_ring(const char *path);

/* Sends completed packed pixels from a renderer-owned allocation. The caller
 * must keep those bytes stable until this synchronous transfer completes. */
int xsim_display_send_pixels(int socket_fd, const void *pixels,
                             unsigned long width, unsigned long height,
                             unsigned long stride, uint32_t pixel_format,
                             uint64_t sequence, uint32_t flags);

/* Locks and reads an actual IOSurface. Call after the renderer's completion
 * fence. Returns zero only after transmitting the complete frame.
 * The caller owns the socket and surface. This function is synchronous. */
int xsim_display_send_surface(int socket_fd, xsim_iosurface_ref surface,
                              uint64_t sequence, uint32_t flags);
/* Explicit bindings allow callers to read Apple's runtime IOSurface without
 * substituting its Objective-C classes or depending on global interposition. */
int xsim_display_send_surface_with_api(int socket_fd, xsim_iosurface_ref surface,
                                      uint64_t sequence, uint32_t flags,
                                      const struct xsim_iosurface_api *api);

/* Optional observation hashes bytes while the actual surface remains locked.
 * No frame flag, payload, right ownership or rendering operation changes. */
int xsim_display_send_surface_observed(int socket_fd, xsim_iosurface_ref surface,
                                      uint64_t sequence, uint32_t flags,
                                      xsim_frame_observer observer, void *context);

/* Canvas bytes originate only in locked real surfaces. The first accepted
 * update must cover the entire surface; later patches preserve other bytes. */
struct xsim_frame_canvas {
    unsigned char *pixels;
    unsigned long width, height, stride;
    uint32_t format;
};
void xsim_display_clear_canvas(struct xsim_frame_canvas *canvas);
/* A rejected identity presentation writes no transport bytes and leaves the
 * seeded canvas unchanged. A backend/transfer failure is terminal, since the
 * receiver may hold an incomplete frame. Zero means a complete transfer. */
enum { XSIM_IDENTITY_REJECTED = -1, XSIM_IDENTITY_FAILED = -2 };
int xsim_display_send_surface_identity_observed(int socket_fd, xsim_iosurface_ref surface,
    uint64_t sequence, uint32_t flags, struct xsim_frame_canvas *canvas,
    const uint32_t rect0[4], const uint32_t rect1[4], uint64_t presentation_flags,
    xsim_frame_observer observer, void *context);

/* Opt-in measure-only sub-stage timing for identity export (default OFF). */
void xsim_display_set_export_trace(int enabled);
void xsim_display_get_last_export_timing(uint64_t *copy_us, uint64_t *send_us, uint64_t *sha256_us);

#endif
