#include "bootstrap_legacy.h"
/* Receives real Apple SFB messages. Packed CPU identity presentations and
 * basic connection/display control RPCs support independent live sessions.
 * One swapchain owns the display at a time; each session ends on callback death.
 * Unsupported composition fails explicitly instead of acknowledging. SFB's
 * receive-right fence is released only after the synchronous pixel copy. */
#include "iosurface_export.h"
#include "protocol.h"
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
    void *library = dlopen(path, 2);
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

static void send_present_callback(const struct AppleSFB *api,
                                  const unsigned char session[16],
                                  uint32_t callbackPort,
                                  uint32_t swapchainID,
                                  uint64_t orig_seq,
                                  uint64_t orig_timestamp,
                                  long refresh_centihz,
                                  int traceOrigin)
{
    if (!api->presentCallback || !callbackPort || !swapchainID) return;
    void *cb_msg = api->create(12, session);
    if (!cb_msg) return;
    uint64_t present_ns = mach_absolute_time();
    if (orig_timestamp > present_ns) present_ns = orig_timestamp;
    uint64_t period_ns = refresh_centihz > 0
        ? (100000000000ULL / (uint64_t)refresh_centihz)
        : 16666667ULL;
    uint64_t deadline_ns = present_ns + period_ns;
    unsigned char cb28[28];
    xsim_write_u64(cb28 + 0, orig_seq);
    xsim_write_u64(cb28 + 8, present_ns);
    xsim_write_u64(cb28 + 16, deadline_ns);
    xsim_write_u32(cb28 + 24, swapchainID);
    api->presentCallback(cb_msg, cb28);
    unsigned char *hdr = (unsigned char *)(uintptr_t)api->header(cb_msg);
    /* _simFramebufferMessageSendOneShot header layout (complex | COPY_SEND). */
    xsim_write_u32(hdr + 0, 0x80000013u);
    xsim_write_u32(hdr + 8, callbackPort);
    xsim_write_u32(hdr + 12, 0);
    uint32_t msg_size = xsim_read_u32(hdr + 4);
    /* MACH_SEND_MSG (0x1) | MACH_SEND_TIMEOUT (0x10), 100 ms timeout. */
    int rc = mach_msg(hdr, 0x11u, msg_size, 0, 0, 100, 0);
    if (rc != 0 || traceOrigin) {
        printf("SFB present callback: port=%u swapchain=%u seq=%llu present_ns=%llu deadline_ns=%llu rc=0x%x\n",
               callbackPort, swapchainID, (unsigned long long)orig_seq,
               (unsigned long long)present_ns, (unsigned long long)deadline_ns, (unsigned)rc);
        fflush(0);
    }
    api->deallocate(cb_msg, 0, 1);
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
struct SFBClient {
    unsigned char session[16];
    uint32_t callbackPort, swapchainID;
    struct xsim_frame_canvas canvas;
};

static int reap_clients(struct SFBClient *clients)
{
    for (unsigned i = 0; i < SFB_CLIENT_LIMIT; ++i)
        if (reap_client(&clients[i].callbackPort, &clients[i].swapchainID, &clients[i].canvas) < 0)
            return -1;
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
            if (load_apple(&api, argv[i + 1])) return 3;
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
    if (!flags && !api.create) return 2;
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
    for (;;) {
    unsigned char bytes[65536] __attribute__((aligned(8))) = {0};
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
    if (reap_clients(clients) < 0) { mach_msg_destroy(bytes); return 6; }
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
    void *reply = api.create && replyPort ? api.create((int)messageID,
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
            xsim_iosurface_ref surface = IOSurfaceLookupFromMachPort(surfacePort);
            if (!surface) {
                printf("Presented IOSurface lookup failed: stage=lookup surface_port=%u sequence=%llu; refusing request\n",
                       surfacePort, (unsigned long long)xsim_read_u64(data)); fflush(0);
                if (reply) refuse(&api, bytes, reply, 5, "Presented IOSurface lookup failed");
                else mach_msg_destroy(bytes);
                refused = 1;
                break;
            }
            uint32_t width = (uint32_t)IOSurfaceGetWidth(surface);
            uint32_t height = (uint32_t)IOSurfaceGetHeight(surface);
            unsigned long stride = IOSurfaceGetBytesPerRow(surface);
            if (frameTrace) {
                lookupUs = xsim_us_diff(tLookup0, xsim_now_mono_us());
                presWidth = width;
                presHeight = height;
                payloadBytes = (uint64_t)height * (uint64_t)stride;
            }
            if (traceOrigin) {
                printf("SFB presentation surface: host_pid=%d sequence=%llu surface_port=%u surface_id=%u width=%u height=%u stride=%lu format=0x%x\n",
                       getpid(), (unsigned long long)xsim_read_u64(data), surfacePort,
                        IOSurfaceGetID(surface), width, height, stride,
                        IOSurfaceGetPixelFormat(surface)); fflush(0);
            }
            uint32_t rect0[4], rect1[4];
            for (unsigned j = 0; j < 4; ++j) {
                rect0[j] = xsim_read_u32(data + 24 + 4 * j);
                rect1[j] = xsim_read_u32(data + 40 + 4 * j);
            }
            origin.surface_id = IOSurfaceGetID(surface);
            origin.original_sequence = xsim_read_u64(data);
            origin.timestamp = xsim_read_u64(data + 8);
            origin.presentation_flags = xsim_read_u64(data + 16);
            uint64_t tExport0 = frameTrace ? xsim_now_mono_us() : 0;
            status = xsim_display_send_surface_identity_observed(fd, surface, frames + 1, flags,
                &client->canvas, rect0, rect1, origin.presentation_flags,
                traceOrigin ? report_frame : 0, &origin);
            CFRelease(surface);
            if (frameTrace) {
                exportUs = xsim_us_diff(tExport0, xsim_now_mono_us());
                xsim_display_get_last_export_timing(&exportCopyUs, &exportSendUs, &exportSha256Us);
            }
            printf("Apple SimFramebuffer presentation exported: %d\n", status);
            fflush(0);
            if (status == XSIM_IDENTITY_REJECTED) {
                /* No transport bytes were written. Refuse only this request;
                 * destroying its received descriptors also releases its fence. */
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
        report_wire("reply", api.header(reply));
        api.deallocate(reply, 0, 1);
        /* SendReply consumes the receive-side send-once right. */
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
    mach_msg_destroy(bytes);
    if (frameTrace && presentations) {
        replyDestroyUs = xsim_us_diff(tAfterSeg, xsim_now_mono_us());
    }
    if (presentations && client && client->callbackPort && client->swapchainID) {
        uint64_t tCb0 = frameTrace ? xsim_now_mono_us() : 0;
        send_present_callback(&api, client->session, client->callbackPort, client->swapchainID,
                              origin.original_sequence, origin.timestamp, refresh, traceOrigin);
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
        close(fd); return 0;
    }
    }
}
