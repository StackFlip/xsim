#include "bootstrap_legacy.h"
/* Receives real Apple SFB messages. Packed CPU identity presentations and
 * basic connection/display control RPCs support independent live sessions.
 * One swapchain owns the display at a time; each session ends on callback death.
 * Unsupported composition fails explicitly instead of acknowledging. SFB's
 * receive-right fence is released only after the synchronous pixel copy. */
#include "iosurface_export.h"
#include "metal_vulkan_ipc.h"
#include "protocol.h"
#include "sfb_boot_pace.h"
#include <stdint.h>

extern uint32_t mach_task_self_, bootstrap_port;
extern int mach_port_allocate(uint32_t, int, uint32_t *);
extern int mach_port_insert_right(uint32_t, uint32_t, uint32_t, int);
extern int bootstrap_register(uint32_t, const char *, uint32_t);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern int mach_msg(void *, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern void mach_msg_destroy(void *);
extern uint64_t mach_absolute_time(void);
extern xsim_iosurface_ref IOSurfaceLookupFromMachPort(uint32_t);
extern unsigned long IOSurfaceGetWidth(xsim_iosurface_ref);
extern unsigned long IOSurfaceGetHeight(xsim_iosurface_ref);
extern unsigned long IOSurfaceGetBytesPerRow(xsim_iosurface_ref);
extern uint32_t IOSurfaceGetPixelFormat(xsim_iosurface_ref);
extern uint32_t IOSurfaceGetID(xsim_iosurface_ref);
extern void CFRelease(const void *);
extern int printf(const char *, ...);
extern int fflush(void *);
extern int close(int);
extern int access(const char *, int);
#define R_OK 4
#define RTLD_LAZY 1
extern int usleep(unsigned);
extern int strcmp(const char *, const char *);
extern unsigned long strlen(const char *);
extern long strtol(const char *, char **, int);
extern void *dlopen(const char *, int);
extern void *dlsym(void *, const char *);
extern const char *dlerror(void);
extern void uuid_generate_random(unsigned char *);
extern int mach_port_mod_refs(uint32_t, uint32_t, int, int);
extern int mach_port_get_refs(uint32_t, uint32_t, int, uint32_t *);
extern int mach_port_request_notification(uint32_t, uint32_t, int, uint32_t,
                                          uint32_t, int, uint32_t *);
extern int getpid(void);
extern const char *getenv(const char *);
extern int clock_gettime(int, void *);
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

#define XSIM_DARWIN_CLOCK_REALTIME  0

struct xsim_timespec {
    long tv_sec;
    long tv_nsec;
};

static uint64_t xsim_now_wall_us(void)
{
    struct xsim_timespec ts = {0, 0};
    if (clock_gettime(XSIM_DARWIN_CLOCK_REALTIME, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)(ts.tv_nsec / 1000L);
}

static uint64_t xsim_now_mono_us(void)
{
    return mach_absolute_time() / 1000ULL;
}

static inline uint64_t xsim_us_diff(uint64_t start, uint64_t end)
{
    return end >= start ? (end - start) : 0ULL;
}

static int trace_wire;
static void report_wire(const char *direction, const unsigned char *bytes)
{
    if (!trace_wire) return;
    uint32_t size = xsim_read_u32(bytes + 4);
    if (size < 24 || size > 65536) return;
    printf("SFB wire: direction=%s host_pid=%d bytes=%u hex=", direction, getpid(), size);
    for (uint32_t i = 0; i < size; ++i) printf("%02x", bytes[i]);
    printf("\n"); fflush(0);
}

struct FrameOrigin {
    int audit_available;
    uint32_t audit[8], surface_id;
    uint64_t original_sequence, timestamp, presentation_flags;
};

static int read_audit(const unsigned char *bytes, unsigned capacity, struct FrameOrigin *origin)
{
    uint32_t size = xsim_read_u32(bytes + 4);
    if (size > capacity || size > UINT32_MAX - 3) return 0;
    uint32_t offset = (size + 3) & ~3u;
    if (offset > capacity || capacity - offset < 52 || xsim_read_u32(bytes + offset) ||
        xsim_read_u32(bytes + offset + 4) < 52 || xsim_read_u32(bytes + offset + 4) > capacity - offset) return 0;
    for (unsigned i = 0; i < 8; ++i) origin->audit[i] = xsim_read_u32(bytes + offset + 20 + i * 4);
    origin->audit_available = 1;
    return 1;
}

/* The segment and descriptor bounds are checked before this diagnostic runs.
 * Keep the rectangles unnamed until the original producer's mapping is proved. */
static void report_presentation(const unsigned char *bytes, const unsigned char *data,
                                uint32_t size, uint32_t descriptors, uint32_t length)
{
    printf("SFB presentation raw: host_pid=%d message_size=%u descriptors=%u segment_length=%u sequence=%llu timestamp=%llu presentation_flags=%llu rect0_u32=%u,%u,%u,%u rect1_u32=%u,%u,%u,%u words_56_60_64_76=%u,%u,%u,%u surface_descriptor_index=%u fence_descriptor_index=%u\n",
           getpid(), size, descriptors, length,
           (unsigned long long)xsim_read_u64(data), (unsigned long long)xsim_read_u64(data + 8),
           (unsigned long long)xsim_read_u64(data + 16),
           xsim_read_u32(data + 24), xsim_read_u32(data + 28), xsim_read_u32(data + 32), xsim_read_u32(data + 36),
           xsim_read_u32(data + 40), xsim_read_u32(data + 44), xsim_read_u32(data + 48), xsim_read_u32(data + 52),
           xsim_read_u32(data + 56), xsim_read_u32(data + 60), xsim_read_u32(data + 64), xsim_read_u32(data + 76),
           xsim_read_u32(data + 68), xsim_read_u32(data + 72));
    for (uint32_t i = 0; i < descriptors; ++i) {
        printf("SFB descriptor raw: host_pid=%d sequence=%llu index=%u bytes=", getpid(),
               (unsigned long long)xsim_read_u64(data), i);
        for (unsigned j = 0; j < 12; ++j) printf("%02x", bytes[28 + i * 12 + j]);
        printf("\n");
    }
    fflush(0);
}

static void report_frame(const struct xsim_frame_trace *trace, void *opaque)
{
    const struct FrameOrigin *origin = opaque;
    char hash[65];
    const char *hex = "0123456789abcdef";
    for (unsigned i = 0; i < 32; ++i) {
        hash[i * 2] = hex[trace->payload_sha256[i] >> 4]; hash[i * 2 + 1] = hex[trace->payload_sha256[i] & 15];
    }
    hash[64] = 0;
    printf("SFB frame provenance: host_pid=%d transport_sequence=%llu sfb_sequence=%llu timestamp=%llu presentation_flags=%llu surface_id=%u seed=%u width=%lu height=%lu stride=%lu format=0x%x flags=%u identity_canvas=%d payload_bytes=%llu payload_sha256=%s transfer_result=%d audit_available=%d",
           getpid(), (unsigned long long)trace->sequence, (unsigned long long)origin->original_sequence,
           (unsigned long long)origin->timestamp, (unsigned long long)origin->presentation_flags,
           origin->surface_id, trace->seed, trace->width, trace->height,
           trace->stride, trace->format, trace->flags, trace->identity_canvas, (unsigned long long)trace->payload_bytes, hash,
           trace->transfer_result, origin->audit_available);
    if (origin->audit_available) {
        printf(" audit_pid=%u audit_generation=%u audit=%u,%u,%u,%u,%u,%u,%u,%u",
               origin->audit[5], origin->audit[7], origin->audit[0], origin->audit[1], origin->audit[2], origin->audit[3],
               origin->audit[4], origin->audit[5], origin->audit[6], origin->audit[7]);
    } else printf(" audit_pid=unavailable");
    printf("\n"); fflush(0);
}

struct AppleSFB {
    void *(*create)(int, const void *);
    void (*checkinReply)(void *, const void *);
    void (*display)(void *, const void *);
    void (*mode)(void *, const void *);
    void (*swapchain)(void *, const void *);
    void (*presentCallback)(void *, const void *);
    void (*error)(void *, uint64_t, const char *, const int *, const long *);
    void (*deallocate)(void *, int, int);
    int (*reply)(uint32_t, void *);
    const unsigned char *(*header)(void *);
};

static int load_apple(struct AppleSFB *api, const char *path)
{
    void *library = dlopen(path, RTLD_LAZY);
    if (!library) { printf("Apple SFB load failed: %s\n", dlerror()); return -1; }
    api->create = dlsym(library, "simFramebufferMessageCreate");
    api->checkinReply = dlsym(library, "simFramebufferMessageAddCheckinReply");
    api->display = dlsym(library, "simFramebufferMessageAddDisplayProperties");
    api->mode = dlsym(library, "simFramebufferMessageAddDisplayMode");
    api->swapchain = dlsym(library, "simFramebufferMessageAddSwapchain");
    api->presentCallback = dlsym(library, "simFramebufferMessageAddSwapchainPresentCallback");
    api->error = dlsym(library, "simFramebufferMessageAddErrorReply");
    api->reply = dlsym(library, "simFramebufferMessageSendReply");
    api->deallocate = dlsym(library, "simFramebufferMessageDealloc");
    api->header = dlsym(library, "simFramebufferMessageGetMachHeader");
    return !(api->create && api->checkinReply && api->display && api->mode &&
             api->swapchain && api->error && api->reply && api->deallocate && api->header) ? -1 : 0;
}

/* XNU ipc_right_check adds the notification's reference when it converts a
 * send right to a dead name (osfmk/ipc/ipc_right.c:704-735). Query the actual
 * right before releasing it, including when a check-in beats the notification
 * to this receive queue. Only this listener owns references to callbackPort. */
static int reap_client(uint32_t *callbackPort, uint32_t *swapchainID,
                       struct xsim_frame_canvas *canvas)
{
    if (!*callbackPort) return 0;
    uint32_t type = 0, refs = 0;
    int result = mach_port_type(mach_task_self_, *callbackPort, &type);
    if (result) return -1;
    if (!(type & 0x00100000u)) return 0; /* MACH_PORT_TYPE_DEAD_NAME */
    uint32_t old = *callbackPort, oldSwapchain = *swapchainID;
    int hadCanvas = canvas->pixels != 0;
    result = mach_port_get_refs(mach_task_self_, old, 4, &refs);
    if (result || !refs || refs > INT32_MAX) return -1;
    result = mach_port_mod_refs(mach_task_self_, old, 4, -(int)refs);
    if (result) return -1;
    *callbackPort = 0; *swapchainID = 0;
    xsim_display_clear_canvas(canvas);
    type = 0;
    result = mach_port_type(mach_task_self_, old, &type);
    printf("SFB client retired: host_pid=%d callback_port=%u dead_refs_released=%u old_swapchain=%u canvas_released=%d type_after_result=%d type_after=0x%x\n",
           getpid(), old, refs, oldSwapchain, hadCanvas, result, type);
    fflush(0);
    return result == 15 ? 1 : -1; /* KERN_INVALID_NAME after final release. */
}

static int refuse(struct AppleSFB *api, unsigned char *bytes, void *reply,
                   int error, const char *reason)
{
    long posixError = error;
    api->error(reply, 1001, reason, 0, &posixError);
    int result = api->reply(xsim_read_u32(bytes + 8), reply);
    report_wire("reply", api->header(reply));
    api->deallocate(reply, 0, 1);
    xsim_write_u32(bytes + 8, 0);
    mach_msg_destroy(bytes);
    printf("SFB request refused: host_pid=%d error=%d reason=%s reply_result=%d\n",
           getpid(), error, reason, result); fflush(0);
    return result;
}

/* Original QuartzCore names each SimDisplay's render server with
 * SFBDisplayGetName, and client +[CADisplay mainDisplay] picks only the
 * display whose kCADisplayName is "LCD" (query_displays, VM 0x19754). */
static void add_display(struct AppleSFB *api, void *reply, const char *name, uint32_t width,
                        uint32_t height, uint32_t scale, uint32_t refresh)
{
    unsigned char properties[180] = {0};
    const char uid[] = "xsim-linux-display";
    for (unsigned i = 0; i < sizeof(uid); ++i) properties[i] = uid[i];
    for (unsigned i = 0; name[i]; ++i) properties[64 + i] = name[i];
    xsim_write_u64(properties + 136, 1); /* Display is powered on. */
    xsim_write_u32(properties + 148, width); xsim_write_u32(properties + 152, height);
    xsim_write_u32(properties + 156, width); xsim_write_u32(properties + 160, height);
    xsim_write_u32(properties + 164, 1); /* Display ID. */
    api->display(reply, properties);
    unsigned char mode[35] = {0};
    xsim_write_u32(mode, 1); /* Display ID used to associate this mode. */
    xsim_write_u32(mode + 4, width); xsim_write_u32(mode + 8, height);
    /* Original SimFramebufferServer DisplayMode(mode:) and QuartzCore's
     * SimDisplay consume these packed words. Refresh is hundredths of Hz;
     * leaving it zero makes Apple's map_surfaces publish empty modes/size. */
    xsim_write_u32(mode + 12, scale);
    xsim_write_u32(mode + 20, XSIM_FRAME_BGRA);
    xsim_write_u32(mode + 24, 1); /* QuartzCore's supported CPU color space. */
    xsim_write_u32(mode + 28, refresh);
    mode[32] = mode[34] = 1; /* Preferred/current mode. */
    api->mode(reply, mode);
}

/* SimulatorHID opens a display-query connection while QuartzCore retains its
 * rendering connection. Session UUIDs and callback lifetimes must be separate;
 * a query connection neither replaces nor acquires the current swapchain. */
#define SFB_CLIENT_LIMIT 16u
#define SFB_SURFACE_CACHE_SIZE 16u
struct SFBSurfaceEntry {
    uint32_t port;
    uint32_t surface_id;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t format;
    uint32_t hits;
    uint32_t pending_send_refs;
    xsim_iosurface_ref surface;
};

struct SFBClient {
    unsigned char session[16];
    uint32_t callbackPort, swapchainID;
    struct xsim_frame_canvas canvas;
    struct SFBSurfaceEntry surface_cache[SFB_SURFACE_CACHE_SIZE];
    unsigned surface_cache_next;
    uint64_t vsync_anchor_ns;
    int gpud_seeded;
    unsigned char cached_cb_buf[512] __attribute__((aligned(8)));
    uint32_t cached_cb_size;
    uint32_t cached_cb_payload_off;
    int cached_cb_valid;
    unsigned char cached_pres_reply_buf[256] __attribute__((aligned(8)));
    uint32_t cached_pres_reply_size;
    int cached_pres_reply_valid;
};

static void flush_surface_send_refs(struct SFBSurfaceEntry *e)
{
    if (!e || !e->port || !e->pending_send_refs) return;
    int n = (int)e->pending_send_refs;
    e->pending_send_refs = 0;
    int rc = mach_port_mod_refs(mach_task_self_, e->port, 0, -n);
    if (rc == 21) { /* KERN_INVALID_RIGHT -> already dead name */
        (void)mach_port_mod_refs(mach_task_self_, e->port, 4, -n);
    }
}

static void clear_surface_cache(struct SFBClient *client)
{
    if (!client) return;
    for (unsigned i = 0; i < SFB_SURFACE_CACHE_SIZE; ++i) {
        if (client->surface_cache[i].surface) {
            flush_surface_send_refs(&client->surface_cache[i]);
            CFRelease(client->surface_cache[i].surface);
            memset(&client->surface_cache[i], 0, sizeof(client->surface_cache[i]));
        }
    }
    client->surface_cache_next = 0;
    client->gpud_seeded = 0;
    client->cached_cb_valid = 0;
    client->cached_cb_size = 0;
    client->cached_cb_payload_off = 0;
    client->cached_pres_reply_valid = 0;
    client->cached_pres_reply_size = 0;
}

static void send_present_callback(const struct AppleSFB *api,
                                  struct SFBClient *client,
                                  uint64_t orig_seq,
                                  uint64_t orig_timestamp,
                                  long refresh_centihz,
                                  int traceOrigin)
{
    if (!client || !api->presentCallback || !client->callbackPort || !client->swapchainID) return;
    uint32_t callbackPort = client->callbackPort;
    uint32_t swapchainID = client->swapchainID;
    uint64_t now_ns = mach_absolute_time();
    uint64_t base_ns = orig_timestamp > now_ns ? orig_timestamp : now_ns;
    uint64_t period_ns = refresh_centihz > 0
        ? (100000000000ULL / (uint64_t)refresh_centihz)
        : 16666667ULL;
    uint64_t anchor = client->vsync_anchor_ns ? client->vsync_anchor_ns : base_ns;
    if (!client->vsync_anchor_ns) client->vsync_anchor_ns = anchor;
    uint64_t diff = base_ns >= anchor ? (base_ns - anchor) : 0ULL;
    uint64_t ticks = (diff + period_ns - 1ULL) / period_ns;
    uint64_t present_ns = anchor + ticks * period_ns;
    uint64_t deadline_ns = present_ns + period_ns;
    unsigned char cb28[28];
    xsim_write_u64(cb28 + 0, orig_seq);
    xsim_write_u64(cb28 + 8, present_ns);
    xsim_write_u64(cb28 + 16, deadline_ns);
    xsim_write_u32(cb28 + 24, swapchainID);

    int rc = 0;
    if (client->cached_cb_valid && client->cached_cb_size >= 24u &&
        client->cached_cb_payload_off + 28u <= client->cached_cb_size) {
        unsigned char *hdr = client->cached_cb_buf;
        xsim_write_u32(hdr + 0, 0x80000013u);
        xsim_write_u32(hdr + 8, callbackPort);
        xsim_write_u32(hdr + 12, 0);
        memcpy(hdr + client->cached_cb_payload_off, cb28, sizeof(cb28));
        /* MACH_SEND_MSG (0x1) | MACH_SEND_TIMEOUT (0x10), 100 ms timeout. */
        rc = mach_msg(hdr, 0x11u, client->cached_cb_size, 0, 0, 100, 0);
    } else {
        void *cb_msg = api->create(12, client->session);
        if (!cb_msg) return;
        api->presentCallback(cb_msg, cb28);
        unsigned char *hdr = (unsigned char *)(uintptr_t)api->header(cb_msg);
        /* _simFramebufferMessageSendOneShot header layout (complex | COPY_SEND). */
        xsim_write_u32(hdr + 0, 0x80000013u);
        xsim_write_u32(hdr + 8, callbackPort);
        xsim_write_u32(hdr + 12, 0);
        uint32_t msg_size = xsim_read_u32(hdr + 4);
        if (msg_size >= 52u && msg_size <= sizeof(client->cached_cb_buf)) {
            unsigned hits = 0u;
            uint32_t found_off = 0u;
            for (uint32_t off = 24u; off + 28u <= msg_size; ++off) {
                if (hdr[off] == cb28[0] && hdr[off + 8] == cb28[8]) {
                    int eq = 1;
                    for (uint32_t k = 0; k < 28u; ++k) {
                        if (hdr[off + k] != cb28[k]) { eq = 0; break; }
                    }
                    if (eq) {
                        found_off = off;
                        hits++;
                    }
                }
            }
            if (hits == 1u) {
                memcpy(client->cached_cb_buf, hdr, msg_size);
                client->cached_cb_size = msg_size;
                client->cached_cb_payload_off = found_off;
                client->cached_cb_valid = 1;
            }
        }
        /* MACH_SEND_MSG (0x1) | MACH_SEND_TIMEOUT (0x10), 100 ms timeout. */
        rc = mach_msg(hdr, 0x11u, msg_size, 0, 0, 100, 0);
        api->deallocate(cb_msg, 0, 1);
    }
    if (rc != 0 || traceOrigin) {
        printf("SFB present callback: port=%u swapchain=%u seq=%llu present_ns=%llu deadline_ns=%llu rc=0x%x\n",
               callbackPort, swapchainID, (unsigned long long)orig_seq,
               (unsigned long long)present_ns, (unsigned long long)deadline_ns, (unsigned)rc);
        fflush(0);
    }
}

static void cleanup_all_clients(struct SFBClient *clients)
{
    for (unsigned i = 0; i < SFB_CLIENT_LIMIT; ++i) {
        clear_surface_cache(&clients[i]);
        xsim_display_clear_canvas(&clients[i].canvas);
    }
    gpud_close_conn();
}

static struct SFBSurfaceEntry *lookup_cached_surface(struct SFBClient *client,
                                                     uint32_t surfacePort)
{
    if (!client || !surfacePort) return 0;
    unsigned free_slot = SFB_SURFACE_CACHE_SIZE;
    for (unsigned i = 0; i < SFB_SURFACE_CACHE_SIZE; ++i) {
        struct SFBSurfaceEntry *e = &client->surface_cache[i];
        if (!e->surface) {
            if (free_slot == SFB_SURFACE_CACHE_SIZE) free_slot = i;
            continue;
        }
        if (e->port == surfacePort) {
            if ((++e->hits & 4095u) != 0u) {
                return e;
            }
            uint32_t ptype = 0;
            if (mach_port_type(mach_task_self_, surfacePort, &ptype) == 0 && !(ptype & 0x00100000u)) {
                return e;
            }
            flush_surface_send_refs(e);
            CFRelease(e->surface);
            memset(e, 0, sizeof(*e));
            if (free_slot == SFB_SURFACE_CACHE_SIZE) free_slot = i;
        }
    }
    xsim_iosurface_ref surface = IOSurfaceLookupFromMachPort(surfacePort);
    if (!surface) return 0;
    if (free_slot == SFB_SURFACE_CACHE_SIZE) {
        free_slot = client->surface_cache_next % SFB_SURFACE_CACHE_SIZE;
        ++client->surface_cache_next;
        if (client->surface_cache[free_slot].surface) {
            flush_surface_send_refs(&client->surface_cache[free_slot]);
            CFRelease(client->surface_cache[free_slot].surface);
        }
    }
    struct SFBSurfaceEntry *dst = &client->surface_cache[free_slot];
    dst->port = surfacePort;
    dst->surface_id = IOSurfaceGetID(surface);
    dst->width = (uint32_t)IOSurfaceGetWidth(surface);
    dst->height = (uint32_t)IOSurfaceGetHeight(surface);
    dst->stride = (uint32_t)IOSurfaceGetBytesPerRow(surface);
    dst->format = IOSurfaceGetPixelFormat(surface);
    dst->hits = 1u;
    dst->pending_send_refs = 0u;
    dst->surface = surface;
    return dst;
}

static int reap_clients(struct SFBClient *clients)
{
    for (unsigned i = 0; i < SFB_CLIENT_LIMIT; ++i) {
        int r = reap_client(&clients[i].callbackPort, &clients[i].swapchainID, &clients[i].canvas);
        if (r < 0) return -1;
        if (r > 0) {
            clear_surface_cache(&clients[i]);
            clients[i].vsync_anchor_ns = 0;
        }
    }
    return 0;
}

static int any_client(const struct SFBClient *clients)
{
    for (unsigned i = 0; i < SFB_CLIENT_LIMIT; ++i) if (clients[i].callbackPort) return 1;
    return 0;
}

int main(int argc, char **argv)
{
    const char *wire = getenv("XSIM_SFB_TRACE_WIRE");
    trace_wire = wire && wire[0] == '1' && !wire[1];
    const char *ft = getenv("XSIM_FRAME_TRACE");
    int frameTrace = ft && ft[0] == '1' && !ft[1];
    if (frameTrace) xsim_display_set_export_trace(1);
    const char *gpudSocket = getenv("XSIM_METAL_VULKAN_SOCKET");
    const char *bootPaceMarker = getenv("XSIM_BOOT_PACE_MARKER");
    if (argc < 4) {
        printf("Usage: sfb-listener <Mach-service> <Darling-viewer-socket> "
               "--diagnostic|--runtime [--frames N] [--apple-library PATH] "
               "[--width N --height N --scale N --refresh-centihz N] "
               "[--diagnostic-timeout-ms N] [--trace-origin 0|1] [--display-name NAME]\n"); return 2;
    }
    uint32_t flags;
    if (!strcmp(argv[3], "--diagnostic")) flags = XSIM_FRAME_DIAGNOSTIC;
    else if (!strcmp(argv[3], "--runtime")) flags = 0;
    else return 2;
    long limit = 0, width = 16, height = 16, diagnosticHold = 0;
    long diagnosticTimeout = 10000;
    long scale = 1, refresh = 0;
    int traceOrigin = 0;
    const char *displayName = "Linux CPU display";
    struct AppleSFB api = {0};
    const char *apple_lib_path = 0;
    for (int i = 4; i < argc; i += 2) {
        if (i + 1 == argc) return 2;
        if (!strcmp(argv[i], "--frames")) limit = strtol(argv[i + 1], 0, 10);
        else if (!strcmp(argv[i], "--width")) width = strtol(argv[i + 1], 0, 10);
        else if (!strcmp(argv[i], "--height")) height = strtol(argv[i + 1], 0, 10);
        else if (!strcmp(argv[i], "--scale")) scale = strtol(argv[i + 1], 0, 10);
        else if (!strcmp(argv[i], "--refresh-centihz")) refresh = strtol(argv[i + 1], 0, 10);
        else if (!strcmp(argv[i], "--hold-fence-ms") && flags)
            diagnosticHold = strtol(argv[i + 1], 0, 10);
        else if (!strcmp(argv[i], "--diagnostic-timeout-ms") && flags)
            diagnosticTimeout = strtol(argv[i + 1], 0, 10);
        else if (!strcmp(argv[i], "--trace-origin")) {
            if (strcmp(argv[i + 1], "0") && strcmp(argv[i + 1], "1")) return 2;
            traceOrigin = !strcmp(argv[i + 1], "1");
        }
        else if (!strcmp(argv[i], "--display-name")) {
            displayName = argv[i + 1];
            if (!displayName[0] || strlen(displayName) > 63) return 2;
        }
        else if (!strcmp(argv[i], "--apple-library")) {
            apple_lib_path = argv[i + 1];
            if (access(apple_lib_path, R_OK)) {
                printf("Apple SFB library unreadable: %s\n", apple_lib_path);
                return 3;
            }
        } else return 2;
    }
    if (diagnosticTimeout <= 0 || diagnosticTimeout > 120000 ||
        limit < 0 || diagnosticHold < 0 || diagnosticHold > 5000 || width <= 0 || height <= 0 || width > XSIM_FRAME_MAX_DIMENSION ||
        height > XSIM_FRAME_MAX_DIMENSION) return 2;
    if (scale < 1 || scale > 8 || refresh < 0 || refresh > 100000 ||
        (refresh && refresh < 3000)) return 2;
    if (!flags && !refresh) {
        printf("Runtime display refresh is unavailable; supply measured --refresh-centihz\n");
        return 2;
    }
    if (!flags && !apple_lib_path) return 2;
    int fd = xsim_display_connect(argv[2]);
    if (fd < 0) return 3;
    const char *shmPath = getenv("XSIM_FRAME_SHM_PATH");
    if (shmPath && shmPath[0] && xsim_display_configure_shm_ring(shmPath) != 0) return 3;
    uint32_t port;
    if (mach_port_allocate(mach_task_self_, 1, &port) ||
        mach_port_insert_right(mach_task_self_, port, port, 20)) return 4;
    uint32_t context = 0;
    int registration = xsim_bootstrap_host_context(bootstrap_port, &context);
    if (!registration) registration = bootstrap_register(context, argv[1], port);
    if (context) mach_port_deallocate(mach_task_self_, context);
    if (registration) return 4;
    printf("SimFramebuffer presentation listener ready as %s\n", argv[1]); fflush(0);
    struct SFBClient clients[SFB_CLIENT_LIMIT] = {0};
    uint32_t nextSwapchainID = 1;
    uint64_t frames = 0;
    int bootPaceActive = (!flags && bootPaceMarker && bootPaceMarker[0]) ? 1 : 0;
    /* Registered Mach requests can queue while the framework binds its exports. */
    if (apple_lib_path && load_apple(&api, apple_lib_path)) {
        printf("Apple SFB initialization failed: %s\n", apple_lib_path);
        fflush(0);
        return 3;
    }
    for (;;) {
    unsigned char bytes[65536] __attribute__((aligned(8)));
    memset(bytes, 0, 32);
    int status = mach_msg(bytes, 2 | (flags ? 0x100 : 0) | (traceOrigin ? 0x03000000 : 0), 0, sizeof(bytes), port,
                          flags ? (uint32_t)diagnosticTimeout : 0, 0);
    if (status) { printf("Presentation receive failed: %x\n", status); return 5; }
    report_wire("request", bytes);
    struct FrameOrigin origin = {0};
    if (traceOrigin) {
        read_audit(bytes, sizeof(bytes), &origin);
        printf("SFB message provenance: host_pid=%d message_id=%u audit_available=%d", getpid(), xsim_read_u32(bytes + 20), origin.audit_available);
        if (origin.audit_available) printf(" audit_pid=%u audit_generation=%u", origin.audit[5], origin.audit[7]);
        else printf(" audit_pid=unavailable");
        printf("\n"); fflush(0);
    }
    if (flags) {
        printf("Received Mach message id=%u size=%u\n", xsim_read_u32(bytes + 20),
               xsim_read_u32(bytes + 4)); fflush(0);
    }
    if (xsim_read_u32(bytes + 20) == 72) {
        /* Treat notifications as hints, and query each actual callback right. */
        int result = reap_clients(clients);
        mach_msg_destroy(bytes);
        if (result < 0) return 6;
        if (limit && frames >= (uint64_t)limit && !any_client(clients)) {
            cleanup_all_clients(clients);
            close(fd); printf("Apple SFB client teardown observed\n"); return 0;
        }
        continue;
    }
    uint32_t size = xsim_read_u32(bytes + 4), descriptors = xsim_read_u32(bytes + 24);
    uint64_t metadata = 28 + (uint64_t)descriptors * 12 + ((descriptors * 12) & 4);
    if (size > sizeof(bytes) || size < 56 || !(xsim_read_u32(bytes) & 0x80000000u) ||
        descriptors > 64 || metadata + 28 > size ||
        xsim_read_u64(bytes + metadata) != 0x00ace0ace0face01ull) return 6;
    uint32_t segments = xsim_read_u32(bytes + metadata + 24);
    if (segments > 256) { mach_msg_destroy(bytes); return 6; }
    uint32_t messageID = xsim_read_u32(bytes + 20), replyPort = xsim_read_u32(bytes + 8);
    if ((messageID == 1 || messageID == 72 || (frames & 63u) == 0u) && reap_clients(clients) < 0) {
        mach_msg_destroy(bytes);
        return 6;
    }
    struct SFBClient *client = 0;
    for (unsigned i = 0; i < SFB_CLIENT_LIMIT; ++i) {
        if (messageID == 1) {
            if (!clients[i].callbackPort && !client) client = &clients[i];
        } else if (clients[i].callbackPort) {
            int matches = 1;
            for (unsigned j = 0; j < 16; ++j)
                if (bytes[metadata + 8 + j] != clients[i].session[j]) matches = 0;
            if (matches) client = &clients[i];
        }
    }
    if (flags && !client) client = &clients[0];
    if (messageID == 1 && client) uuid_generate_random(client->session);
    int use_cached_pres_reply = (messageID == 11 && client && replyPort &&
                                 client->cached_pres_reply_valid && !trace_wire && !traceOrigin);
    void *reply = (api.create && replyPort && !use_cached_pres_reply) ? api.create((int)messageID,
        client ? client->session : bytes + metadata + 8) : 0;
    if (!client) {
        if (reply) refuse(&api, bytes, reply, messageID == 1 ? 24 : 22,
            messageID == 1 ? "SFB connection limit reached" : "No live SFB connection for this session");
        else mach_msg_destroy(bytes);
        continue;
    }
    if (messageID != 1 && messageID != 2 && messageID != 9 && messageID != 11 && messageID != 13) {
        if (reply) refuse(&api, bytes, reply, 45, "Unsupported SFB control operation");
        else mach_msg_destroy(bytes);
        continue;
    }
    if (messageID == 2 && reply) {
        add_display(&api, reply, displayName, (uint32_t)width, (uint32_t)height, (uint32_t)scale,
                    (uint32_t)refresh);
        printf("SFB configured mode: width=%ld height=%ld preferred_ui_scale=%ld pixel_format=0x%x colorspace=1 hdr=0 refresh_centihz=%ld\n",
               width, height, scale, XSIM_FRAME_BGRA, refresh);
        printf("SFB display name: %s\n", displayName); fflush(0);
    }
    unsigned presentations = 0;
    int refused = 0;
    struct SFBSurfaceEntry *cached_pres_entry = 0;
    uint32_t cached_pres_desc_index = UINT32_MAX;
    uint32_t diagnosticFencePort = 0;
    uint64_t presStartUs = 0, lookupUs = 0, exportUs = 0, replyDestroyUs = 0, cbUs = 0;
    uint64_t exportCopyUs = 0, exportSendUs = 0, exportSha256Us = 0;
    uint64_t payloadBytes = 0;
    uint32_t presWidth = 0, presHeight = 0;
    uint64_t offset = metadata + 28;
    for (uint32_t i = 0; i < segments; ++i) {
        if (offset + 16 > size || xsim_read_u64(bytes + offset) != 0xfadecafe00007777ull)
            return 6;
        uint32_t type = xsim_read_u32(bytes + offset + 8);
        uint32_t length = xsim_read_u32(bytes + offset + 12);
        if (length < 16 || length > size - offset) return 6;
        const unsigned char *data = bytes + offset + 16;
        if (type == 14 && reply) {
            if (messageID != 1 || length < 88 || client->callbackPort || segments != 1) return 6;
            uint32_t index = xsim_read_u32(data);
            if (index >= descriptors || bytes[28 + index * 12 + 11] != 0) return 6;
            uint32_t callback = xsim_read_u32(bytes + 28 + index * 12);
            int duplicate = 0;
            for (unsigned j = 0; j < SFB_CLIENT_LIMIT; ++j)
                if (&clients[j] != client && clients[j].callbackPort == callback) duplicate = 1;
            if (duplicate) {
                refuse(&api, bytes, reply, 16, "This SFB callback already has a connection");
                refused = 1;
                break;
            }
            client->callbackPort = xsim_read_u32(bytes + 28 + index * 12);
            uint32_t callbackType = 0;
            if (mach_port_type(mach_task_self_, client->callbackPort, &callbackType) ||
                !(callbackType & 0x00010000u)) {
                client->callbackPort = 0;
                refuse(&api, bytes, reply, 22, "The SFB callback is not a live send right");
                refused = 1;
                break;
            }
            if (mach_port_mod_refs(mach_task_self_, client->callbackPort, 0, 1)) return 6;
            uint32_t previous = 0;
            int watch = mach_port_request_notification(mach_task_self_, client->callbackPort, 72, 0,
                                                        port, 21, &previous);
            if (previous) mach_port_deallocate(mach_task_self_, previous);
            if (watch) {
                /* An already dead name cannot acquire a dead-name request
                 * (XNU ipc_right.c:587-622). Do not acknowledge that client. */
                int retired = reap_client(&client->callbackPort, &client->swapchainID, &client->canvas);
                if (retired > 0) {
                    clear_surface_cache(client);
                    client->vsync_anchor_ns = 0;
                }
                if (!retired) { mach_port_deallocate(mach_task_self_, client->callbackPort); client->callbackPort = 0; }
                if (retired < 0) return 6;
                refuse(&api, bytes, reply, 45, "Could not watch the SFB callback port");
                refused = 1;
                break;
            }
            api.checkinReply(reply, client->session);
            if (traceOrigin) {
                uint32_t refs = 0;
                int result = mach_port_get_refs(mach_task_self_, client->callbackPort, 0, &refs);
                printf("SFB client lifetime: host_pid=%d callback_port=%u send_refs_result=%d send_refs=%u death_watch=1\n",
                       getpid(), client->callbackPort, result, refs); fflush(0);
            }
            printf("Apple SFB client checked in\n"); fflush(0);
        } else if (type == 7 && reply) {
            if (messageID == 13) {
                if (length < 48) return 6;
                if (!client->swapchainID || xsim_read_u32(data + 8) != 1 ||
                    xsim_read_u32(data + 12) != client->swapchainID) {
                    refuse(&api, bytes, reply, 22, "No current SFB swapchain for this handle");
                    refused = 1;
                    break;
                }
                client->swapchainID = 0;
                xsim_display_clear_canvas(&client->canvas);
                clear_surface_cache(client);
                printf("Apple SFB swapchain destroyed\n"); fflush(0);
                offset += length;
                continue;
            }
            if (messageID != 9 || length < 48 || !client->callbackPort ||
                xsim_read_u32(data + 8) != 1 || client->swapchainID) return 6;
            int busy = 0;
            for (unsigned j = 0; j < SFB_CLIENT_LIMIT; ++j)
                if (&clients[j] != client && clients[j].swapchainID) busy = 1;
            if (busy) {
                refuse(&api, bytes, reply, 16, "A live SFB swapchain already owns this display");
                refused = 1;
                break;
            }
            unsigned char swapchain[32];
            for (unsigned j = 0; j < sizeof(swapchain); ++j) swapchain[j] = data[j];
            if (!nextSwapchainID) return 6;
            client->swapchainID = nextSwapchainID++;
            xsim_display_clear_canvas(&client->canvas);
            clear_surface_cache(client);
            client->vsync_anchor_ns = 0;
            xsim_write_u32(swapchain + 12, client->swapchainID);
            xsim_write_u32(swapchain + 16, XSIM_FRAME_BGRA);
            api.swapchain(reply, swapchain);
            printf("Apple SFB swapchain created\n"); fflush(0);
        }
        if (type == 10) {
            if (messageID != 11 || length < 96 || !client->swapchainID || presentations++) return 6;
            if (frameTrace) presStartUs = xsim_now_mono_us();
            if (traceOrigin) report_presentation(bytes, data, size, descriptors, length);
            uint32_t fence = xsim_read_u32(data + 72);
            if (fence != 0xffffffffu && (fence >= descriptors ||
                bytes[28 + fence * 12 + 11] != 0 || bytes[28 + fence * 12 + 10] != 16)) {
                printf("Invalid SFB receive-right reuse fence\n");
                mach_msg_destroy(bytes); return 8;
            }
            if (flags) {
                uint32_t kind = 0, portType = 0;
                int query = -1;
                if (fence != 0xffffffffu) {
                    diagnosticFencePort = xsim_read_u32(bytes + 28 + fence * 12);
                    kind = bytes[28 + fence * 12 + 10];
                    query = mach_port_type(mach_task_self_, diagnosticFencePort, &portType);
                }
                printf("SFB diagnostic fence: index=%u descriptors=%u disposition=%u port=%u type_result=%d rights=0x%x\n",
                       fence, descriptors, kind, diagnosticFencePort, query, portType);
                fflush(0);
            }
            uint32_t index = xsim_read_u32(data + 68);
            if (index >= descriptors || bytes[28 + index * 12 + 11] != 0) return 6;
            uint32_t surfacePort = xsim_read_u32(bytes + 28 + index * 12);
            uint64_t tLookup0 = frameTrace ? xsim_now_mono_us() : 0;
            struct SFBSurfaceEntry *cached = lookup_cached_surface(client, surfacePort);
            if (!cached) {
                printf("Presented IOSurface lookup failed: stage=lookup surface_port=%u sequence=%llu; refusing request\n",
                       surfacePort, (unsigned long long)xsim_read_u64(data)); fflush(0);
                if (!reply && api.create && replyPort) {
                    reply = api.create((int)messageID, client->session);
                }
                if (reply) refuse(&api, bytes, reply, 5, "Presented IOSurface lookup failed");
                else mach_msg_destroy(bytes);
                refused = 1;
                break;
            }
            cached_pres_entry = cached;
            cached_pres_desc_index = index;
            xsim_iosurface_ref surface = cached->surface;
            uint32_t width = cached->width;
            uint32_t height = cached->height;
            unsigned long stride = (unsigned long)cached->stride;
            if (frameTrace) {
                lookupUs = xsim_us_diff(tLookup0, xsim_now_mono_us());
                presWidth = width;
                presHeight = height;
                payloadBytes = (uint64_t)height * (uint64_t)stride;
            }
            if (traceOrigin) {
                printf("SFB presentation surface: host_pid=%d sequence=%llu surface_port=%u surface_id=%u width=%u height=%u stride=%lu format=0x%x\n",
                       getpid(), (unsigned long long)xsim_read_u64(data), surfacePort,
                        cached->surface_id, width, height, stride,
                        cached->format); fflush(0);
            }
            uint32_t rect0[4], rect1[4];
            for (unsigned j = 0; j < 4; ++j) {
                rect0[j] = xsim_read_u32(data + 24 + 4 * j);
                rect1[j] = xsim_read_u32(data + 40 + 4 * j);
            }
            origin.surface_id = cached->surface_id;
            origin.original_sequence = xsim_read_u64(data);
            origin.timestamp = xsim_read_u64(data + 8);
            origin.presentation_flags = xsim_read_u64(data + 16);
            uint64_t tExport0 = frameTrace ? xsim_now_mono_us() : 0;
            int gpuDirect = 0;
            if (!traceOrigin && gpudSocket && gpudSocket[0]) {
                int gres = gpud_present_iosurface(
                    gpudSocket, cached->surface_id, frames + 1, flags,
                    cached->format, width, height, cached->stride,
                    (uint32_t)origin.presentation_flags, rect0, rect1, &gpuDirect);
                if (gres == 0 && gpuDirect) {
                    status = 0;
                    client->gpud_seeded = 1;
                }
            }
            if (!gpuDirect) {
                uint32_t fullRect[4] = {0u, 0u, width, height};
                const uint32_t *cpuRect0 = rect0;
                const uint32_t *cpuRect1 = rect1;
                if (client->gpud_seeded && !client->canvas.pixels) {
                    cpuRect0 = fullRect;
                    cpuRect1 = fullRect;
                }
                status = xsim_display_send_surface_identity_observed(fd, surface, frames + 1, flags,
                    &client->canvas, cpuRect0, cpuRect1, origin.presentation_flags,
                    traceOrigin ? report_frame : 0, &origin);
            }
            if (frameTrace) {
                exportUs = xsim_us_diff(tExport0, xsim_now_mono_us());
                if (!gpuDirect) {
                    xsim_display_get_last_export_timing(&exportCopyUs, &exportSendUs, &exportSha256Us);
                } else {
                    exportCopyUs = 0;
                    exportSendUs = 0;
                    exportSha256Us = 0;
                }
            }
            if (status != 0 || traceOrigin) {
                printf("Apple SimFramebuffer presentation exported: %d\n", status);
                fflush(0);
            }
            if (status == XSIM_IDENTITY_REJECTED) {
                /* No transport bytes were written. Refuse only this request;
                 * destroying its received descriptors also releases its fence. */
                if (!reply && api.create && replyPort) {
                    reply = api.create((int)messageID, client->session);
                }
                if (reply) refuse(&api, bytes, reply, 45, "Unsupported SFB identity presentation");
                else mach_msg_destroy(bytes);
                refused = 1;
                break;
            }
            if (status) { mach_msg_destroy(bytes); return 9; }
            ++frames;
        }
        offset += length;
    }
    if (refused) continue;
    uint64_t tAfterSeg = (frameTrace && presentations) ? xsim_now_mono_us() : 0;
    if (reply) {
        status = api.reply(replyPort, reply);
        if (status == 0 && messageID == 11 && client && !client->cached_pres_reply_valid &&
            !trace_wire && !traceOrigin && api.header) {
            const unsigned char *rhdr = (const unsigned char *)(uintptr_t)api.header(reply);
            if (rhdr) {
                uint32_t mbits = xsim_read_u32(rhdr + 0);
                uint32_t msize = xsim_read_u32(rhdr + 4);
                if ((mbits & 0x80000000u) == 0u &&
                    (mbits & 0x1fu) == 18u &&
                    msize >= 24u &&
                    msize <= sizeof(client->cached_pres_reply_buf)) {
                    memcpy(client->cached_pres_reply_buf, rhdr, msize);
                    client->cached_pres_reply_size = msize;
                    client->cached_pres_reply_valid = 1;
                }
            }
        }
        report_wire("reply", api.header(reply));
        api.deallocate(reply, 0, 1);
        /* SendReply consumes the receive-side send-once right. */
        xsim_write_u32(bytes + 8, 0);
        if (status) { mach_msg_destroy(bytes); return 10; }
    } else if (messageID == 11 && client && client->cached_pres_reply_valid &&
               replyPort && !trace_wire && !traceOrigin) {
        unsigned char *hdr = client->cached_pres_reply_buf;
        xsim_write_u32(hdr + 8, replyPort);
        xsim_write_u32(hdr + 12, 0);
        status = mach_msg(hdr, 0x11u, client->cached_pres_reply_size, 0, 0, 100, 0);
        xsim_write_u32(bytes + 8, 0);
        if (status) { mach_msg_destroy(bytes); return 10; }
    } else if (!presentations) {
        printf("Unsupported SFB control message %u\n", messageID);
        mach_msg_destroy(bytes); return 10;
    }
    /* The actual Apple client's fence waits for MACH_SEND_DEAD. Its receive
     * right was transferred in this message. Destroy it after copying pixels,
     * allowing SFBSwapchainAcquireSurfaceFence to permit safe producer reuse.
     * This is a consumer reuse fence, not a renderer's GPU completion fence. */
    if (presentations && diagnosticHold) usleep((unsigned)diagnosticHold * 1000);
    if (presentations && cached_pres_entry && cached_pres_desc_index < descriptors &&
        bytes[28 + cached_pres_desc_index * 12 + 11] == 0 &&
        bytes[28 + cached_pres_desc_index * 12 + 10] == 17u &&
        xsim_read_u32(bytes + 28 + cached_pres_desc_index * 12) == cached_pres_entry->port &&
        cached_pres_entry->port != 0) {
        cached_pres_entry->pending_send_refs++;
        xsim_write_u32(bytes + 28 + cached_pres_desc_index * 12, 0);
        if (cached_pres_entry->pending_send_refs >= 64u) {
            flush_surface_send_refs(cached_pres_entry);
        }
    }
    mach_msg_destroy(bytes);
    if (frameTrace && presentations) {
        replyDestroyUs = xsim_us_diff(tAfterSeg, xsim_now_mono_us());
    }
    if (presentations && bootPaceActive && frames >= 2u) {
        xsim_boot_pace_wait(bootPaceMarker, &bootPaceActive,
                            client ? &client->vsync_anchor_ns : 0);
    }
    if (presentations && client && client->callbackPort && client->swapchainID) {
        uint64_t tCb0 = frameTrace ? xsim_now_mono_us() : 0;
        long cbRefresh = (bootPaceActive && frames >= 2u) ? XSIM_BOOT_PACE_CENTIHZ : refresh;
        send_present_callback(&api, client, origin.original_sequence,
                              origin.timestamp, cbRefresh, traceOrigin);
        if (frameTrace) cbUs = xsim_us_diff(tCb0, xsim_now_mono_us());
    }
    if (frameTrace && presentations) {
        uint64_t totalUs = xsim_us_diff(presStartUs, xsim_now_mono_us());
        uint64_t tsWallUs = xsim_now_wall_us();
        printf("FRAME_TRACE sfb_listener ts_wall_us=%llu sfb_seq=%llu transport_seq=%llu surface_id=%u width=%u height=%u lookup_us=%llu export_us=%llu export_copy_us=%llu export_send_us=%llu export_sha256_us=%llu reply_destroy_us=%llu cb_us=%llu total_us=%llu payload_bytes=%llu\n",
               (unsigned long long)tsWallUs,
               (unsigned long long)origin.original_sequence,
               (unsigned long long)frames,
               origin.surface_id,
               presWidth,
               presHeight,
               (unsigned long long)lookupUs,
               (unsigned long long)exportUs,
               (unsigned long long)exportCopyUs,
               (unsigned long long)exportSendUs,
               (unsigned long long)exportSha256Us,
               (unsigned long long)replyDestroyUs,
               (unsigned long long)cbUs,
               (unsigned long long)totalUs,
               (unsigned long long)payloadBytes);
        fflush(0);
    }
    if (flags && diagnosticFencePort) {
        uint32_t portType = 0;
        int query = mach_port_type(mach_task_self_, diagnosticFencePort, &portType);
        printf("SFB diagnostic after mach_msg_destroy (void API): port=%u type_result=%d rights=0x%x; waiter completion not observed by host\n",
               diagnosticFencePort, query, portType); fflush(0);
    }
    if (limit && frames >= (uint64_t)limit && !any_client(clients)) {
        cleanup_all_clients(clients);
        close(fd); return 0;
    }
    }
}
