/* Tells the host graphics process that a finished IOSurface goes to the screen.
 * One connection per process, kept open; after a failure the next 60 frames take
 * the caller's other path before it tries again. */
#ifndef XSIM_GPUD_PRESENT_H
#define XSIM_GPUD_PRESENT_H

#include "iosurface_export.h"
#include "metal_vulkan_ipc.h"
#include "protocol.h"

extern int close(int);
extern long read(int, void *, unsigned long);
extern long write(int, const void *, unsigned long);
extern int *__error(void);
extern void *memset(void *, int, unsigned long);
extern void *memcpy(void *, const void *, unsigned long);

static int g_gpud_fd = -1;
static unsigned g_gpud_retry_cooldown = 0;

static int gpud_rw_fd(int fd, void *buf, unsigned long len, int is_write)
{
    unsigned char *p = (unsigned char *)buf;
    unsigned long off = 0;
    while (off < len) {
        long n = is_write ? write(fd, p + off, len - off) : read(fd, p + off, len - off);
        if (n < 0 && *__error() == 4) continue; /* Darwin EINTR */
        if (n <= 0) return -1;
        off += (unsigned long)n;
    }
    return 0;
}

static void gpud_close_conn(void)
{
    if (g_gpud_fd >= 0) {
        close(g_gpud_fd);
        g_gpud_fd = -1;
    }
}

static int gpud_present_iosurface(const char *sock_path,
                                  uint32_t surface_id,
                                  uint64_t seq,
                                  uint32_t flags,
                                  uint32_t pixel_format,
                                  uint32_t width,
                                  uint32_t height,
                                  uint32_t stride,
                                  uint32_t pres_flags,
                                  const uint32_t rect0[4],
                                  const uint32_t rect1[4],
                                  int *out_gpu_direct)
{
    if (out_gpu_direct) *out_gpu_direct = 0;
    if (!sock_path || !sock_path[0]) return -1;
    if (g_gpud_fd < 0) {
        if (g_gpud_retry_cooldown > 0) {
            --g_gpud_retry_cooldown;
            return -1;
        }
        g_gpud_fd = xsim_display_connect(sock_path);
        if (g_gpud_fd < 0) {
            g_gpud_retry_cooldown = 60u;
            return -1;
        }
    }

    struct XsimMvhReq req;
    memset(&req, 0, sizeof(req));
    req.magic = XSIM_MVH_MAGIC;
    req.op = XSIM_MVH_OP_PRESENT_IOSURFACE;
    req.process_ref = 0;
    req.arg0 = (uint64_t)surface_id;
    req.arg1 = seq;
    req.arg2 = ((uint64_t)pixel_format << 32) | (uint64_t)flags;
    req.flags = XSIM_MVH_FLAG_INLINE_BYTES;
    req.payload_len = 48u;

    unsigned char payload[48];
    xsim_write_u32(payload + 0, width);
    xsim_write_u32(payload + 4, height);
    xsim_write_u32(payload + 8, stride);
    xsim_write_u32(payload + 12, pres_flags);
    for (unsigned i = 0; i < 4; ++i) {
        xsim_write_u32(payload + 16u + i * 4u, rect0[i]);
        xsim_write_u32(payload + 32u + i * 4u, rect1[i]);
    }

    unsigned char wire[sizeof(req) + sizeof(payload)];
    memcpy(wire, &req, sizeof(req));
    memcpy(wire + sizeof(req), payload, sizeof(payload));
    if (gpud_rw_fd(g_gpud_fd, wire, sizeof(wire), 1) != 0) {
        gpud_close_conn();
        g_gpud_retry_cooldown = 60u;
        return -1;
    }

    struct XsimMvhResp resp;
    memset(&resp, 0, sizeof(resp));
    if (gpud_rw_fd(g_gpud_fd, &resp, sizeof(resp), 0) != 0 || resp.magic != XSIM_MVH_MAGIC) {
        gpud_close_conn();
        g_gpud_retry_cooldown = 60u;
        return -1;
    }
    uint32_t rem = resp.payload_len;
    unsigned char drain[256];
    while (rem > 0) {
        uint32_t chunk = rem < (uint32_t)sizeof(drain) ? rem : (uint32_t)sizeof(drain);
        if (gpud_rw_fd(g_gpud_fd, drain, chunk, 0) != 0) {
            gpud_close_conn();
            g_gpud_retry_cooldown = 60u;
            return -1;
        }
        rem -= chunk;
    }
    if (resp.status != 0) return -2;
    if (out_gpu_direct) *out_gpu_direct = (resp.value1 != 0) ? 1 : 0;
    return 0;
}

#endif
