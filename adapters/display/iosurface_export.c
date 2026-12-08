#include "iosurface_export.h"
#include "protocol.h"
#include "frame_sha256.h"
#include "identity_rect.h"

extern void *malloc(unsigned long);
extern void free(void *);
#ifndef XSIM_DYNAMIC_ONLY
extern int open(const char *, int, ...);
extern int ftruncate(int, long long);
extern int fchmod(int, unsigned short);
extern void *mmap(void *, unsigned long, int, int, int, long long);
extern int munmap(void *, unsigned long);
extern void *memcpy(void *, const void *, unsigned long);
#endif

/* Public Darwin ABI declarations keep this adapter independent of Foundation
 * and C++ headers. IOSurface functions are provided by the active runtime. */
extern int socket(int, int, int);
extern int connect(int, const void *, unsigned);
extern int close(int);
extern long write(int, const void *, unsigned long);
extern int *__error(void);
extern int setsockopt(int, int, int, const void *, unsigned);
extern int IOSurfaceLock(xsim_iosurface_ref, uint32_t, uint32_t *);
extern int IOSurfaceUnlock(xsim_iosurface_ref, uint32_t, uint32_t *);
extern unsigned long IOSurfaceGetWidth(xsim_iosurface_ref);
extern unsigned long IOSurfaceGetHeight(xsim_iosurface_ref);
extern unsigned long IOSurfaceGetBytesPerRow(xsim_iosurface_ref);
extern uint32_t IOSurfaceGetPixelFormat(xsim_iosurface_ref);
extern void *IOSurfaceGetBaseAddress(xsim_iosurface_ref);

static int g_export_trace_timing;
static uint64_t g_last_copy_us;
static uint64_t g_last_send_us;
static uint64_t g_last_sha256_us;

#ifdef __APPLE__
extern uint64_t mach_absolute_time(void);
static uint64_t xsim_export_now_us(void)
{
    return mach_absolute_time() / 1000ULL;
}
#else
static uint64_t xsim_export_now_us(void)
{
    return 0ULL;
}
#endif

static inline uint64_t xsim_export_diff(uint64_t start, uint64_t end)
{
    return end >= start ? (end - start) : 0ULL;
}

void xsim_display_set_export_trace(int enabled)
{
    g_export_trace_timing = enabled ? 1 : 0;
}

void xsim_display_get_last_export_timing(uint64_t *copy_us, uint64_t *send_us, uint64_t *sha256_us)
{
    if (copy_us) *copy_us = g_last_copy_us;
    if (send_us) *send_us = g_last_send_us;
    if (sha256_us) *sha256_us = g_last_sha256_us;
}

int xsim_display_connect(const char *path)
{
    struct { unsigned char length, family; char path[104]; } address = {0};
    unsigned length = 0;
    while (path[length]) {
        if (length == sizeof(address.path) - 1) return -1;
        address.path[length] = path[length];
        ++length;
    }
    address.length = (unsigned char)(length + 3);
    address.family = 1; /* Darwin AF_UNIX */
    int fd = socket(1, 1, 0);
    if (fd < 0) return -1;
    int enabled = 1;
    /* SO_NOSIGPIPE, because a closing viewer must not terminate the runtime. */
    if (setsockopt(fd, 0xffff, 0x1022, &enabled, sizeof(enabled)) != 0 ||
        connect(fd, &address, address.length) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int write_all(int fd, const unsigned char *bytes, unsigned long size)
{
    while (size) {
        long count = write(fd, bytes, size);
        if (count < 0 && *__error() == 4) continue; /* EINTR */
        if (count <= 0 || (unsigned long)count > size) return -1;
        bytes += count;
        size -= (unsigned long)count;
    }
    return 0;
}

#ifndef XSIM_DYNAMIC_ONLY
enum {
    XSIM_O_RDWR_CREAT = 0x0202, /* XNU O_RDWR (0x0002) | O_CREAT (0x0200) */
    XSIM_PROT_RW = 0x03,        /* XNU PROT_READ (0x01) | PROT_WRITE (0x02) */
    XSIM_MAP_SHARED = 0x0001    /* XNU MAP_SHARED (0x0001) */
};

static char g_shm_path[1024];
static int g_shm_enabled;
static int g_shm_fd = -1;
static unsigned char *g_shm_map;
static unsigned long g_shm_map_len;
static uint64_t g_shm_slot_capacity;

static void close_shm_ring(void)
{
    if (g_shm_map && g_shm_map != (unsigned char *)-1 && g_shm_map_len) {
        munmap(g_shm_map, g_shm_map_len);
    }
    g_shm_map = 0;
    g_shm_map_len = 0;
    g_shm_slot_capacity = 0;
    if (g_shm_fd >= 0) {
        close(g_shm_fd);
        g_shm_fd = -1;
    }
}

int xsim_display_configure_shm_ring(const char *path)
{
    close_shm_ring();
    g_shm_enabled = 0;
    g_shm_path[0] = 0;
    if (!path || !path[0]) return 0;
    unsigned i = 0;
    while (path[i]) {
        if (i + 1 >= sizeof(g_shm_path)) return -1;
        g_shm_path[i] = path[i];
        ++i;
    }
    g_shm_path[i] = 0;
    g_shm_enabled = 1;
    return 0;
}

static int ensure_shm_ring(uint64_t payload_bytes)
{
    if (!g_shm_enabled || !g_shm_path[0]) return -1;
    uint64_t align = (uint64_t)XSIM_FRAME_SHM_SLOT_ALIGN;
    uint64_t needed_cap = (payload_bytes + align - 1u) & ~(align - 1u);
    if (needed_cap == 0) needed_cap = align;
    if (g_shm_map && g_shm_slot_capacity >= needed_cap) return 0;

    close_shm_ring();
    uint64_t total64 = (uint64_t)XSIM_FRAME_SHM_HEADER_SIZE +
                       (uint64_t)XSIM_FRAME_SHM_SLOTS * needed_cap;
    if (total64 > (uint64_t)XSIM_FRAME_MAX_BYTES * 4u) return -1;

    int fd = open(g_shm_path, XSIM_O_RDWR_CREAT, 0644);
    if (fd < 0) return -1;
    (void)fchmod(fd, 0644);
    if (ftruncate(fd, (long long)total64) != 0) {
        close(fd);
        return -1;
    }
    void *mapped = mmap(0, (unsigned long)total64, XSIM_PROT_RW, XSIM_MAP_SHARED, fd, 0);
    if (mapped == (void *)-1 || !mapped) {
        close(fd);
        return -1;
    }
    unsigned char *hdr = (unsigned char *)mapped;
    for (unsigned i = 0; i < XSIM_FRAME_SHM_HEADER_SIZE; ++i) hdr[i] = 0;
    xsim_write_u32(hdr + 0, XSIM_FRAME_SHM_MAGIC);
    xsim_write_u32(hdr + 4, XSIM_FRAME_SHM_VERSION);
    xsim_write_u32(hdr + 8, XSIM_FRAME_SHM_HEADER_SIZE);
    xsim_write_u32(hdr + 12, XSIM_FRAME_SHM_SLOTS);
    xsim_write_u64(hdr + 16, needed_cap);
    __atomic_thread_fence(__ATOMIC_RELEASE);

    g_shm_fd = fd;
    g_shm_map = hdr;
    g_shm_map_len = (unsigned long)total64;
    g_shm_slot_capacity = needed_cap;
    return 0;
}

static int send_shm_ring_frame(int fd, const void *pixels,
                               unsigned long width, unsigned long height,
                               unsigned long stride, uint32_t format,
                               uint64_t sequence, uint32_t flags, uint64_t size)
{
    if (ensure_shm_ring(size) != 0) return -1;
    uint32_t slot = (uint32_t)(sequence % XSIM_FRAME_SHM_SLOTS);
    unsigned char *dst = g_shm_map + XSIM_FRAME_SHM_HEADER_SIZE +
                         (unsigned long)slot * (unsigned long)g_shm_slot_capacity;
    memcpy(dst, pixels, (unsigned long)size);

    unsigned char *hdr = g_shm_map;
    xsim_write_u32(hdr + 32, slot);
    xsim_write_u32(hdr + 36, (uint32_t)width);
    xsim_write_u32(hdr + 40, (uint32_t)height);
    xsim_write_u32(hdr + 44, (uint32_t)stride);
    xsim_write_u32(hdr + 48, format);
    xsim_write_u64(hdr + 52, size);
    xsim_write_u32(hdr + 60, 0u);
    __atomic_thread_fence(__ATOMIC_RELEASE);
    __atomic_store_n((uint64_t *)(void *)(hdr + 24), sequence, __ATOMIC_RELEASE);

    unsigned char doorbell[XSIM_FRAME_HEADER_SIZE] = {0};
    uint32_t v2_flags = (flags & XSIM_FRAME_DIAGNOSTIC) | XSIM_FRAME_FLAG_SHM_RING | ((slot & 0xffu) << 8);
    xsim_write_u32(doorbell, XSIM_FRAME_MAGIC);
    xsim_write_u32(doorbell + 4, XSIM_FRAME_VERSION_SHM);
    xsim_write_u32(doorbell + 8, XSIM_FRAME_HEADER_SIZE);
    xsim_write_u32(doorbell + 12, v2_flags);
    xsim_write_u64(doorbell + 16, sequence);
    xsim_write_u32(doorbell + 24, (uint32_t)width);
    xsim_write_u32(doorbell + 28, (uint32_t)height);
    xsim_write_u32(doorbell + 32, (uint32_t)stride);
    xsim_write_u32(doorbell + 36, format);
    xsim_write_u64(doorbell + 40, size);
    return write_all(fd, doorbell, sizeof(doorbell)) == 0 ? 0 : -2;
}
#endif

static int valid_pixels(const void *pixels, unsigned long width, unsigned long height,
                        unsigned long stride, uint32_t format, uint32_t flags)
{
    return pixels && !(flags & ~XSIM_FRAME_DIAGNOSTIC) && width && height &&
        width <= XSIM_FRAME_MAX_DIMENSION && height <= XSIM_FRAME_MAX_DIMENSION &&
        stride >= width * 4 && stride <= UINT32_MAX &&
        (uint64_t)stride * height <= XSIM_FRAME_MAX_BYTES &&
        (format == XSIM_FRAME_BGRA || format == XSIM_FRAME_RGBA);
}

int xsim_display_send_pixels(int fd, const void *pixels,
                             unsigned long width, unsigned long height,
                             unsigned long stride, uint32_t format,
                             uint64_t sequence, uint32_t flags)
{
    if (flags & ~XSIM_FRAME_DIAGNOSTIC || height > XSIM_FRAME_MAX_DIMENSION ||
        stride > UINT32_MAX) return -1;
    uint64_t size = (uint64_t)stride * height;
    int status = -1;
    if (valid_pixels(pixels, width, height, stride, format, flags)) {
#ifndef XSIM_DYNAMIC_ONLY
        int shm_rc = send_shm_ring_frame(fd, pixels, width, height, stride, format, sequence, flags, size);
        if (shm_rc == 0) return 0;
        if (shm_rc == -2) return -1;
#endif
        unsigned char header[XSIM_FRAME_HEADER_SIZE] = {0};
        xsim_write_u32(header, XSIM_FRAME_MAGIC);
        xsim_write_u32(header + 4, XSIM_FRAME_VERSION);
        xsim_write_u32(header + 8, XSIM_FRAME_HEADER_SIZE);
        xsim_write_u32(header + 12, flags);
        xsim_write_u64(header + 16, sequence);
        xsim_write_u32(header + 24, (uint32_t)width);
        xsim_write_u32(header + 28, (uint32_t)height);
        xsim_write_u32(header + 32, (uint32_t)stride);
        xsim_write_u32(header + 36, format);
        xsim_write_u64(header + 40, size);
        if (!write_all(fd, header, sizeof(header)) &&
            !write_all(fd, pixels, (unsigned long)size)) status = 0;
    }
    return status;
}

static int send_surface(int fd, xsim_iosurface_ref surface, uint64_t sequence, uint32_t flags,
                        const struct xsim_iosurface_api *api, xsim_frame_observer observer, void *context)
{
    if (!surface || flags & ~XSIM_FRAME_DIAGNOSTIC || !api || !api->lock ||
        !api->unlock || !api->width || !api->height || !api->stride ||
        !api->format || !api->pixels) return -1;
    uint32_t seed = 0;
    if (api->lock(surface, 1, &seed)) return -1; /* kIOSurfaceLockReadOnly */
    const void *pixels = api->pixels(surface);
    struct xsim_frame_trace trace = {.sequence = sequence, .width = api->width(surface),
        .height = api->height(surface), .stride = api->stride(surface), .format = api->format(surface),
        .flags = flags, .seed = seed};
    int trace_valid = observer && valid_pixels(pixels, trace.width, trace.height, trace.stride, trace.format, flags);
    if (trace_valid) {
        trace.payload_bytes = (uint64_t)trace.stride * trace.height;
        xsim_frame_sha256(pixels, (unsigned long)trace.payload_bytes, trace.payload_sha256);
    }
    int status = xsim_display_send_pixels(fd, pixels, trace.width, trace.height, trace.stride, trace.format, sequence, flags);
    if (trace_valid) { trace.transfer_result = status; observer(&trace, context); }
    if (api->unlock(surface, 1, &seed)) return -1;
    return status;
}

int xsim_display_send_surface_with_api(int fd, xsim_iosurface_ref surface,
                                      uint64_t sequence, uint32_t flags,
                                      const struct xsim_iosurface_api *api)
{ return send_surface(fd, surface, sequence, flags, api, 0, 0); }

void xsim_display_clear_canvas(struct xsim_frame_canvas *canvas)
{
    free(canvas->pixels);
    *canvas = (struct xsim_frame_canvas){0};
}

#ifndef XSIM_DYNAMIC_ONLY
int xsim_display_send_surface_identity_observed(int fd, xsim_iosurface_ref surface,
    uint64_t sequence, uint32_t flags, struct xsim_frame_canvas *canvas,
    const uint32_t rect0[4], const uint32_t rect1[4], uint64_t presentation_flags,
    xsim_frame_observer observer, void *context)
{
    g_last_copy_us = 0;
    g_last_send_us = 0;
    g_last_sha256_us = 0;
    if (!surface || !canvas) return XSIM_IDENTITY_REJECTED;
    uint64_t t_copy0 = g_export_trace_timing ? xsim_export_now_us() : 0;
    uint32_t seed = 0;
    if (IOSurfaceLock(surface, 1, &seed)) return XSIM_IDENTITY_FAILED;
    struct xsim_frame_trace trace = {.sequence = sequence, .width = IOSurfaceGetWidth(surface),
        .height = IOSurfaceGetHeight(surface), .stride = IOSurfaceGetBytesPerRow(surface),
        .format = IOSurfaceGetPixelFormat(surface), .flags = flags, .seed = seed,
        .identity_canvas = 1};
    const unsigned char *source = IOSurfaceGetBaseAddress(surface);
    int result = XSIM_IDENTITY_REJECTED, seeded = canvas->pixels != 0;
    if (!valid_pixels(source, trace.width, trace.height, trace.stride, trace.format, flags)) goto done;
    if (seeded && (canvas->width != trace.width || canvas->height != trace.height ||
        canvas->stride != trace.stride || canvas->format != trace.format)) goto done;
    trace.payload_bytes = (uint64_t)trace.stride * trace.height;
    if (!seeded) {
        canvas->pixels = malloc((unsigned long)trace.payload_bytes);
        if (!canvas->pixels) { result = XSIM_IDENTITY_FAILED; goto done; }
    }
    if (xsim_identity_rect_copy(canvas->pixels, source, trace.width, trace.height, trace.stride,
                               rect0, rect1, presentation_flags, seeded)) {
        if (!seeded) xsim_display_clear_canvas(canvas);
        goto done;
    }
    canvas->width = trace.width; canvas->height = trace.height;
    canvas->stride = trace.stride; canvas->format = trace.format;
    uint64_t t_send0 = g_export_trace_timing ? xsim_export_now_us() : 0;
    if (g_export_trace_timing) {
        g_last_copy_us = xsim_export_diff(t_copy0, t_send0);
    }
    result = xsim_display_send_pixels(fd, canvas->pixels, trace.width, trace.height, trace.stride,
                                      trace.format, sequence, flags);
    uint64_t t_sha0 = g_export_trace_timing ? xsim_export_now_us() : 0;
    if (g_export_trace_timing) {
        g_last_send_us = xsim_export_diff(t_send0, t_sha0);
    }
    if (result) result = XSIM_IDENTITY_FAILED;
    if (observer) {
        xsim_frame_sha256(canvas->pixels, (unsigned long)trace.payload_bytes, trace.payload_sha256);
        trace.transfer_result = result;
        observer(&trace, context);
        if (g_export_trace_timing) {
            g_last_sha256_us = xsim_export_diff(t_sha0, xsim_export_now_us());
        }
    }
done:
    if (IOSurfaceUnlock(surface, 1, &seed)) return XSIM_IDENTITY_FAILED;
    return result;
}
#endif

#ifndef XSIM_DYNAMIC_ONLY
int xsim_display_send_surface(int fd, xsim_iosurface_ref surface,
                              uint64_t sequence, uint32_t flags)
{
    const struct xsim_iosurface_api api = {IOSurfaceLock, IOSurfaceUnlock,
        IOSurfaceGetWidth, IOSurfaceGetHeight, IOSurfaceGetBytesPerRow,
        IOSurfaceGetPixelFormat, IOSurfaceGetBaseAddress};
    return xsim_display_send_surface_with_api(fd, surface, sequence, flags, &api);
}

int xsim_display_send_surface_observed(int fd, xsim_iosurface_ref surface, uint64_t sequence,
                                      uint32_t flags, xsim_frame_observer observer, void *context)
{
    const struct xsim_iosurface_api api = {IOSurfaceLock, IOSurfaceUnlock,
        IOSurfaceGetWidth, IOSurfaceGetHeight, IOSurfaceGetBytesPerRow,
        IOSurfaceGetPixelFormat, IOSurfaceGetBaseAddress};
    return send_surface(fd, surface, sequence, flags, &api, observer, context);
}
#endif
