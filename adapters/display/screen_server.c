/* Shows what iOS draws. The screen library inside iOS (screen_client_sim.m)
 * connects here, creates one swapchain and presents a surface per frame, with the
 * messages of screen_protocol.h. A frame goes to the host graphics process, or as
 * pixels to the viewer socket if that process does not take it.
 *
 * A reply to a presentation means that the surface may be drawn into again.
 * A session ends when the Mach right that its client sent dies. */
#include "bootstrap_legacy.h"
#include "gpud_present.h"
#include "screen_protocol.h"
#include "sfb_boot_pace.h"

extern uint32_t mach_task_self_, bootstrap_port;
extern int mach_port_allocate(uint32_t, uint32_t, uint32_t *);
extern int mach_port_insert_right(uint32_t, uint32_t, uint32_t, uint32_t);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern int mach_port_get_refs(uint32_t, uint32_t, uint32_t, uint32_t *);
extern int mach_port_mod_refs(uint32_t, uint32_t, uint32_t, int);
extern int mach_port_request_notification(uint32_t, uint32_t, int, uint32_t, uint32_t, uint32_t, uint32_t *);
extern int mach_msg(void *, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern void mach_msg_destroy(void *);
extern uint64_t mach_absolute_time(void);
extern int bootstrap_register(uint32_t, const char *, uint32_t);
extern xsim_iosurface_ref IOSurfaceLookupFromMachPort(uint32_t);
extern unsigned long IOSurfaceGetWidth(xsim_iosurface_ref), IOSurfaceGetHeight(xsim_iosurface_ref);
extern unsigned long IOSurfaceGetBytesPerRow(xsim_iosurface_ref);
extern uint32_t IOSurfaceGetPixelFormat(xsim_iosurface_ref), IOSurfaceGetID(xsim_iosurface_ref);
extern void CFRelease(const void *);
extern void uuid_generate_random(unsigned char *);
extern int memcmp(const void *, const void *, unsigned long);
extern int strcmp(const char *, const char *);
extern unsigned long strlen(const char *);
extern long strtol(const char *, char **, int);
extern const char *getenv(const char *);
extern int printf(const char *, ...);
extern int fflush(void *);
extern int clock_gettime(int, void *);

enum { SESSIONS = 16, SURFACES = 16, NOTIFY_DEAD_NAME = 72, INTERRUPTED = 0x10004005 };
enum { RIGHT_SEND = 0, RIGHT_RECEIVE = 1, RIGHT_DEAD_NAME = 4, TYPE_SEND = 0x10000, TYPE_DEAD_NAME = 0x100000 };
enum { MOVE_SEND = 17, MOVE_SEND_ONCE = 18, MAKE_SEND = 20, MAKE_SEND_ONCE = 21, IDENTITY_PRESENTATION = 24 };
#define COMPLEX 0x80000000u

struct surface { uint32_t id; xsim_iosurface_ref ref; };

struct session {
    unsigned char id[16];
    uint32_t alive, swapchain;
    struct surface surfaces[SURFACES];
    unsigned next_surface;
    struct xsim_frame_canvas canvas;
    uint64_t vsync_anchor;
    int shown_by_gpud;
};

struct server {
    uint32_t port, next_swapchain;
    int viewer, pacing, trace;
    const char *gpud, *pace_marker;
    uint64_t frames;
    struct xsim_screen_display display;
    struct session sessions[SESSIONS];
};

static struct server screen;

static uint64_t now_us(int clock)
{
    struct { long seconds, nanoseconds; } t = {0, 0};
    clock_gettime(clock, &t);
    return (uint64_t)t.seconds * 1000000u + (uint64_t)t.nanoseconds / 1000u;
}

static void forget_surfaces(struct session *s)
{
    for (unsigned i = 0; i < SURFACES; ++i)
        if (s->surfaces[i].ref) CFRelease(s->surfaces[i].ref);
    memset(s->surfaces, 0, sizeof(s->surfaces));
    xsim_display_clear_canvas(&s->canvas);
    s->shown_by_gpud = 0;
    s->vsync_anchor = 0;
}

/* Ends every session whose client is gone. The notification adds a reference to the dead name. */
static void end_dead_sessions(void)
{
    for (unsigned i = 0; i < SESSIONS; ++i) {
        struct session *s = &screen.sessions[i];
        uint32_t type = 0, refs = 0;
        if (!s->alive || mach_port_type(mach_task_self_, s->alive, &type) || !(type & TYPE_DEAD_NAME)) continue;
        if (!mach_port_get_refs(mach_task_self_, s->alive, RIGHT_DEAD_NAME, &refs) && refs)
            mach_port_mod_refs(mach_task_self_, s->alive, RIGHT_DEAD_NAME, -(int)refs);
        printf("Screen session %u ended\n", i); fflush(0);
        forget_surfaces(s);
        memset(s, 0, sizeof(*s));
    }
}

static struct session *find_session(const struct xsim_screen_request *r)
{
    for (unsigned i = 0; i < SESSIONS; ++i)
        if (screen.sessions[i].alive && !memcmp(screen.sessions[i].id, r->session, sizeof(r->session)))
            return &screen.sessions[i];
    return 0;
}

/* Keeps the client's right on success; otherwise the caller releases it with the message. */
static uint32_t connect_client(struct xsim_screen_request *r, struct xsim_screen_reply *reply)
{
    uint32_t type = 0, previous = 0, port = r->port.port;
    struct session *s = 0;
    for (unsigned i = 0; i < SESSIONS; ++i) {
        if (!screen.sessions[i].alive) { if (!s) s = &screen.sessions[i]; }
        else if (screen.sessions[i].alive == port) return XSIM_SCREEN_INVALID;
    }
    if (!s) return XSIM_SCREEN_TOO_MANY;
    if (!port || port == UINT32_MAX || mach_port_type(mach_task_self_, port, &type) || !(type & TYPE_SEND))
        return XSIM_SCREEN_INVALID;
    int watch = mach_port_request_notification(mach_task_self_, port, NOTIFY_DEAD_NAME, 0, screen.port,
                                               MAKE_SEND_ONCE, &previous);
    if (previous) mach_port_deallocate(mach_task_self_, previous);
    if (watch) return XSIM_SCREEN_INVALID;
    s->alive = port;
    r->port.port = 0;
    uuid_generate_random(s->id);
    memcpy(reply->session, s->id, sizeof(s->id));
    reply->display = screen.display;
    printf("Screen client connected\n"); fflush(0);
    return XSIM_SCREEN_OK;
}

static uint32_t create_swapchain(struct session *s, struct xsim_screen_reply *reply)
{
    for (unsigned i = 0; i < SESSIONS; ++i)
        if (screen.sessions[i].swapchain) return XSIM_SCREEN_BUSY;
    if (!++screen.next_swapchain) ++screen.next_swapchain;
    s->swapchain = reply->swapchain = screen.next_swapchain;
    printf("Screen swapchain created\n"); fflush(0);
    return XSIM_SCREEN_OK;
}

/* A surface that this session holds keeps its number, so the number is enough to find it again. */
static xsim_iosurface_ref find_surface(struct session *s, const struct xsim_screen_request *r, uint32_t *status)
{
    for (unsigned i = 0; i < SURFACES; ++i)
        if (s->surfaces[i].ref && s->surfaces[i].id == r->surface_id) return s->surfaces[i].ref;
    *status = r->port.port ? XSIM_SCREEN_INVALID : XSIM_SCREEN_UNKNOWN_SURFACE;
    if (!r->port.port) return 0;
    xsim_iosurface_ref ref = IOSurfaceLookupFromMachPort(r->port.port);
    if (!ref) return 0;
    if (IOSurfaceGetID(ref) != r->surface_id) { CFRelease(ref); return 0; }
    struct surface *slot = &s->surfaces[s->next_surface++ % SURFACES];
    if (slot->ref) CFRelease(slot->ref);
    *slot = (struct surface){r->surface_id, ref};
    return ref;
}

/* The first refresh of the display after the requested time, and the one after it. */
static void set_times(struct session *s, uint64_t requested, struct xsim_screen_reply *reply)
{
    long rate = screen.pacing && screen.frames >= 2 ? XSIM_BOOT_PACE_CENTIHZ : (long)screen.display.refresh_centihz;
    uint64_t now = mach_absolute_time(), base = requested > now ? requested : now;
    uint64_t period = 100000000000ull / (uint64_t)rate;
    if (!s->vsync_anchor) s->vsync_anchor = base;
    uint64_t passed = base > s->vsync_anchor ? base - s->vsync_anchor : 0;
    reply->present_time = s->vsync_anchor + (passed + period - 1) / period * period;
    reply->next_time = reply->present_time + period;
}

static uint32_t present(struct session *s, const struct xsim_screen_request *r, struct xsim_screen_reply *reply)
{
    uint64_t start = screen.trace ? now_us(6) : 0;
    uint32_t status = XSIM_SCREEN_INVALID;
    xsim_iosurface_ref surface = find_surface(s, r, &status);
    if (!surface) return status;
    uint32_t width = (uint32_t)IOSurfaceGetWidth(surface), height = (uint32_t)IOSurfaceGetHeight(surface);
    uint32_t stride = (uint32_t)IOSurfaceGetBytesPerRow(surface), format = IOSurfaceGetPixelFormat(surface);
    uint32_t damage[4] = {r->damage.x, r->damage.y, r->damage.width, r->damage.height};
    if (damage[0] > width || damage[1] > height || damage[2] > width - damage[0] || damage[3] > height - damage[1])
        return XSIM_SCREEN_INVALID;
    uint64_t found = screen.trace ? now_us(6) : 0, sequence = screen.frames + 1;
    int on_gpu = 0;
    if (screen.gpud && !gpud_present_iosurface(screen.gpud, r->surface_id, sequence, 0, format, width, height, stride,
                                               IDENTITY_PRESENTATION, damage, damage, &on_gpu) && on_gpu)
        s->shown_by_gpud = 1;
    if (!on_gpu) {
        /* The first frame of a canvas has to be a whole one. */
        if (s->shown_by_gpud && !s->canvas.pixels) {
            damage[0] = damage[1] = 0; damage[2] = width; damage[3] = height;
        }
        int sent = xsim_display_send_surface_identity_observed(screen.viewer, surface, sequence, 0, &s->canvas, damage,
                                                               damage, IDENTITY_PRESENTATION, 0, 0);
        if (sent) {
            printf("Frame %llu not shown: %d\n", (unsigned long long)sequence, sent); fflush(0);
            return sent == XSIM_IDENTITY_REJECTED ? XSIM_SCREEN_INVALID : XSIM_SCREEN_IO_ERROR;
        }
    }
    screen.frames = sequence;
    set_times(s, r->time, reply);
    if (screen.trace) {
        uint64_t copy = 0, send = 0, hash = 0, end = now_us(6);
        if (!on_gpu) xsim_display_get_last_export_timing(&copy, &send, &hash);
        printf("FRAME_TRACE sfb_listener ts_wall_us=%llu sfb_seq=%llu transport_seq=%llu surface_id=%u width=%u height=%u "
               "lookup_us=%llu export_us=%llu export_copy_us=%llu export_send_us=%llu export_sha256_us=%llu "
               "reply_destroy_us=0 cb_us=0 total_us=%llu payload_bytes=%llu\n",
               (unsigned long long)now_us(0), (unsigned long long)r->sequence, (unsigned long long)sequence,
               r->surface_id, width, height, (unsigned long long)(found - start), (unsigned long long)(end - found),
               (unsigned long long)copy, (unsigned long long)send, (unsigned long long)hash,
               (unsigned long long)(end - start), (unsigned long long)stride * height);
        fflush(0);
    }
    return XSIM_SCREEN_OK;
}

static uint32_t handle(struct xsim_screen_request *r, struct xsim_screen_reply *reply)
{
    if (r->version != XSIM_SCREEN_VERSION) return XSIM_SCREEN_INVALID;
    if (r->operation == XSIM_SCREEN_CONNECT) return connect_client(r, reply);
    struct session *s = find_session(r);
    if (!s) return XSIM_SCREEN_INVALID;
    if (r->operation == XSIM_SCREEN_CREATE_SWAPCHAIN) return create_swapchain(s, reply);
    if (!r->swapchain || r->swapchain != s->swapchain) return XSIM_SCREEN_INVALID;
    if (r->operation == XSIM_SCREEN_PRESENT) return present(s, r, reply);
    if (r->operation != XSIM_SCREEN_DESTROY_SWAPCHAIN) return XSIM_SCREEN_INVALID;
    s->swapchain = 0;
    forget_surfaces(s);
    printf("Screen swapchain destroyed\n"); fflush(0);
    return XSIM_SCREEN_OK;
}

/* Any iOS process can send here: only a message of exactly our shape is looked at. */
static int is_request(const struct xsim_screen_request *r)
{
    return r->header.id == XSIM_SCREEN_MESSAGE && r->header.size == sizeof(*r) && (r->header.bits & COMPLEX) &&
        r->descriptor_count == 1 && r->port.type == 0 && (!r->port.port || r->port.disposition == MOVE_SEND);
}

static int serve(void)
{
    union { struct xsim_screen_request request; unsigned char space[4096]; } m __attribute__((aligned(8)));
    for (;;) {
        memset(&m.request, 0, sizeof(m.request));
        int result = mach_msg(&m, 2, 0, sizeof(m), screen.port, 0, 0);
        if (result == INTERRUPTED) continue;
        /* Larger than the buffer: the kernel has destroyed it. */
        if (result == 0x10004004) continue;
        if (result) { printf("Screen receive failed: 0x%x\n", (unsigned)result); return 5; }
        if (!is_request(&m.request)) {
            if (m.request.header.id == NOTIFY_DEAD_NAME) end_dead_sessions();
            mach_msg_destroy(&m);
            continue;
        }
        if (m.request.operation == XSIM_SCREEN_CONNECT) end_dead_sessions();
        struct xsim_screen_reply reply;
        memset(&reply, 0, sizeof(reply));
        uint32_t operation = m.request.operation;
        reply.header = (struct xsim_mach_header){MOVE_SEND_ONCE, sizeof(reply), m.request.header.remote_port, 0, 0,
                                                 XSIM_SCREEN_MESSAGE};
        reply.version = XSIM_SCREEN_VERSION;
        reply.status = handle(&m.request, &reply);
        if (reply.status && reply.status != XSIM_SCREEN_UNKNOWN_SURFACE) {
            printf("Screen request %u refused: %u\n", operation, reply.status); fflush(0);
        }
        if (reply.header.remote_port && !mach_msg(&reply, 0x11, sizeof(reply), 0, 0, 100, 0))
            m.request.header.remote_port = 0;
        mach_msg_destroy(&m);
        if (operation == XSIM_SCREEN_PRESENT && !reply.status && screen.pacing && screen.frames >= 2) {
            uint64_t restart = 1;
            xsim_boot_pace_wait(screen.pace_marker, &screen.pacing, &restart);
            if (!restart)
                for (unsigned i = 0; i < SESSIONS; ++i) screen.sessions[i].vsync_anchor = 0;
        }
    }
}

static int number(const char *text, long low, long high, uint32_t *value)
{
    char *end = 0;
    long n = strtol(text, &end, 10);
    if (!*text || *end || n < low || n > high) return -1;
    *value = (uint32_t)n;
    return 0;
}

static int read_options(int argc, char **argv)
{
    struct xsim_screen_display *d = &screen.display;
    const char *name = "LCD";
    for (int i = 3; i < argc; i += 2) {
        int bad = i + 1 == argc;
        if (bad) return -1;
        const char *value = argv[i + 1];
        if (!strcmp(argv[i], "--width")) bad = number(value, 1, XSIM_FRAME_MAX_DIMENSION, &d->width);
        else if (!strcmp(argv[i], "--height")) bad = number(value, 1, XSIM_FRAME_MAX_DIMENSION, &d->height);
        else if (!strcmp(argv[i], "--canvas-width")) bad = number(value, 1, XSIM_FRAME_MAX_DIMENSION, &d->canvas_width);
        else if (!strcmp(argv[i], "--canvas-height")) bad = number(value, 1, XSIM_FRAME_MAX_DIMENSION, &d->canvas_height);
        else if (!strcmp(argv[i], "--scale")) bad = number(value, 1, 8, &d->scale);
        else if (!strcmp(argv[i], "--refresh-centihz")) bad = number(value, 3000, 100000, &d->refresh_centihz);
        else if (!strcmp(argv[i], "--display-name")) name = value;
        else bad = 1;
        if (bad) return -1;
    }
    if (!d->canvas_width) d->canvas_width = d->width;
    if (!d->canvas_height) d->canvas_height = d->height;
    /* iOS picks its main display by the name "LCD". */
    if (!*name || strlen(name) >= sizeof(d->name)) return -1;
    memcpy(d->name, name, strlen(name) + 1);
    memcpy(d->uid, "xsim-linux-display", sizeof("xsim-linux-display"));
    return d->width && d->height && d->scale && d->refresh_centihz ? 0 : -1;
}

int main(int argc, char **argv)
{
    if (argc < 3 || read_options(argc, argv)) {
        printf("Usage: screen-server <Mach service> <viewer socket> --width N --height N --scale N "
               "--refresh-centihz N [--canvas-width N] [--canvas-height N] [--display-name NAME]\n");
        return 2;
    }
    const char *trace = getenv("XSIM_FRAME_TRACE"), *ring = getenv("XSIM_FRAME_SHM_PATH");
    screen.trace = trace && !strcmp(trace, "1");
    if (screen.trace) xsim_display_set_export_trace(1);
    screen.gpud = getenv("XSIM_METAL_VULKAN_SOCKET");
    if (screen.gpud && !*screen.gpud) screen.gpud = 0;
    screen.pace_marker = getenv("XSIM_BOOT_PACE_MARKER");
    screen.pacing = screen.pace_marker && *screen.pace_marker;
    screen.viewer = xsim_display_connect(argv[2]);
    if (screen.viewer < 0) { printf("No viewer at %s\n", argv[2]); return 3; }
    if (ring && *ring && xsim_display_configure_shm_ring(ring)) { printf("No frame ring at %s\n", ring); return 3; }
    uint32_t context = 0;
    if (mach_port_allocate(mach_task_self_, RIGHT_RECEIVE, &screen.port) ||
        mach_port_insert_right(mach_task_self_, screen.port, screen.port, MAKE_SEND)) return 4;
    int result = xsim_bootstrap_host_context(bootstrap_port, &context);
    if (!result) result = bootstrap_register(context, argv[1], screen.port);
    if (context) mach_port_deallocate(mach_task_self_, context);
    if (result) { printf("Could not register %s: %d\n", argv[1], result); return 4; }
    printf("xsim screen server: presentation listener ready as %s, %ux%u at %ux, %u centihertz\n", argv[1],
           screen.display.width, screen.display.height, screen.display.scale, screen.display.refresh_centihz);
    fflush(0);
    return serve();
}
