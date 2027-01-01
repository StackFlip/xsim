/* Runs the real request handling of screen_server.c against a few pretend kernel calls. */
#define main screen_server_main
#include "../adapters/display/screen_server.c"
#undef main
extern void abort(void);
#define CHECK(condition) do { if (!(condition)) { printf("line %d: %s\n", __LINE__, #condition); fflush(0); abort(); } } while (0)

uint32_t mach_task_self_ = 1, bootstrap_port = 2;
static uint32_t dead_port, looked_up;
static int released, on_gpu = 1, sent_frames, last_damage[4], watch_fails;
static uint64_t clock_now = 1000;
static unsigned char ids;

int mach_port_allocate(uint32_t t, uint32_t r, uint32_t *n) { (void)t; (void)r; *n = 7; return 0; }
int mach_port_insert_right(uint32_t t, uint32_t a, uint32_t b, uint32_t d) { (void)t; (void)a; (void)b; (void)d; return 0; }
int mach_port_deallocate(uint32_t t, uint32_t n) { (void)t; (void)n; return 0; }
int mach_port_type(uint32_t t, uint32_t n, uint32_t *type) { (void)t; *type = n == dead_port ? TYPE_DEAD_NAME : n >= 1000 ? 0x40000 : TYPE_SEND; return 0; }
int mach_port_get_refs(uint32_t t, uint32_t n, uint32_t r, uint32_t *refs) { (void)t; (void)n; (void)r; *refs = 2; return 0; }
int mach_port_mod_refs(uint32_t t, uint32_t n, uint32_t r, int d) { (void)t; (void)r; CHECK(n == dead_port && d == -2); return 0; }
int mach_port_request_notification(uint32_t t, uint32_t n, int id, uint32_t s, uint32_t p, uint32_t d, uint32_t *o)
{ (void)t; (void)n; (void)id; (void)s; (void)p; (void)d; *o = 0; return watch_fails; }
int mach_msg(void *m, uint32_t o, uint32_t s, uint32_t r, uint32_t p, uint32_t t, uint32_t n)
{ (void)m; (void)o; (void)s; (void)r; (void)p; (void)t; (void)n; return 1; }
void mach_msg_destroy(void *m) { (void)m; }
uint64_t mach_absolute_time(void) { return clock_now; }
int bootstrap_register(uint32_t b, const char *n, uint32_t p) { (void)b; (void)n; (void)p; return 0; }
int xsim_bootstrap_host_context(uint32_t b, uint32_t *p) { *p = b; return 0; }
void uuid_generate_random(unsigned char *id) { ++ids; for (int i = 0; i < 16; ++i) id[i] = ids; }
/* A surface is its number: 40 is 40x80 pixels. Ports are the number plus 100; port 199 leads nowhere. */
xsim_iosurface_ref IOSurfaceLookupFromMachPort(uint32_t p) { ++looked_up; return p == 199 ? 0 : (xsim_iosurface_ref)(uintptr_t)(p - 100); }
unsigned long IOSurfaceGetWidth(xsim_iosurface_ref s) { (void)s; return 40; }
unsigned long IOSurfaceGetHeight(xsim_iosurface_ref s) { (void)s; return 80; }
unsigned long IOSurfaceGetBytesPerRow(xsim_iosurface_ref s) { (void)s; return 160; }
uint32_t IOSurfaceGetPixelFormat(xsim_iosurface_ref s) { (void)s; return XSIM_FRAME_BGRA; }
uint32_t IOSurfaceGetID(xsim_iosurface_ref s) { return (uint32_t)(uintptr_t)s; }
void CFRelease(const void *s) { (void)s; ++released; }
void xsim_display_clear_canvas(struct xsim_frame_canvas *c) { c->pixels = 0; }
void xsim_display_set_export_trace(int e) { (void)e; }
void xsim_display_get_last_export_timing(uint64_t *a, uint64_t *b, uint64_t *c) { *a = *b = *c = 0; }
int xsim_display_configure_shm_ring(const char *p) { (void)p; return 0; }
int *__error(void) { static int e; return &e; }
int xsim_display_connect(const char *p) { (void)p; return 9; }
long read(int fd, void *b, unsigned long n)
{ (void)fd; struct XsimMvhResp r; memset(&r, 0, sizeof(r)); r.magic = XSIM_MVH_MAGIC; r.value1 = (uint64_t)on_gpu; CHECK(n == sizeof(r)); memcpy(b, &r, n); return (long)n; }
long write(int fd, const void *b, unsigned long n) { (void)fd; (void)b; return (long)n; }
int close(int fd) { (void)fd; return 0; }
int access(const char *p, int m) { (void)p; (void)m; return -1; }
int usleep(unsigned u) { (void)u; return 0; }
int xsim_display_send_surface_identity_observed(int fd, xsim_iosurface_ref s, uint64_t n, uint32_t f, struct xsim_frame_canvas *c,
    const uint32_t a[4], const uint32_t b[4], uint64_t p, xsim_frame_observer o, void *x)
{
    (void)s; (void)n; (void)f; (void)c; (void)b; (void)o; (void)x;
    CHECK(fd == 9 && p == IDENTITY_PRESENTATION);
    for (int i = 0; i < 4; ++i) last_damage[i] = (int)a[i];
    ++sent_frames;
    return 0;
}

static struct xsim_screen_request message(uint32_t operation, uint32_t port, unsigned char id)
{
    struct xsim_screen_request r;
    memset(&r, 0, sizeof(r));
    r.header.bits = COMPLEX; r.header.size = sizeof(r); r.header.id = XSIM_SCREEN_MESSAGE;
    r.descriptor_count = 1; r.port.port = port; r.port.disposition = MOVE_SEND;
    r.version = XSIM_SCREEN_VERSION; r.operation = operation;
    for (int i = 0; i < 16; ++i) r.session[i] = id;
    return r;
}
static struct xsim_screen_reply reply;
static uint32_t send(struct xsim_screen_request r) { memset(&reply, 0, sizeof(reply)); return handle(&r, &reply); }

static void only_whole_requests_are_read(void)
{
    struct xsim_screen_request good = message(XSIM_SCREEN_CONNECT, 11, 0), bad;
    CHECK(is_request(&good));
    bad = good; bad.header.size -= 4; CHECK(!is_request(&bad));
    bad = good; bad.header.size += 4; CHECK(!is_request(&bad));
    bad = good; bad.header.bits = 0; CHECK(!is_request(&bad));
    bad = good; bad.header.id = 1; CHECK(!is_request(&bad));
    bad = good; bad.descriptor_count = 2; CHECK(!is_request(&bad));
    bad = good; bad.port.type = 1; CHECK(!is_request(&bad));
    bad = good; bad.port.disposition = 16; CHECK(!is_request(&bad));
}

static void sessions(void)
{
    struct xsim_screen_request r = message(XSIM_SCREEN_CONNECT, 11, 0);
    r.version = XSIM_SCREEN_VERSION + 1; CHECK(send(r) == XSIM_SCREEN_INVALID);
    CHECK(send(message(XSIM_SCREEN_CONNECT, 0, 0)) == XSIM_SCREEN_INVALID);
    CHECK(send(message(XSIM_SCREEN_CONNECT, 1000, 0)) == XSIM_SCREEN_INVALID);
    watch_fails = 1; CHECK(send(message(XSIM_SCREEN_CONNECT, 11, 0)) == XSIM_SCREEN_INVALID); watch_fails = 0;
    CHECK(send(message(XSIM_SCREEN_CONNECT, 11, 0)) == XSIM_SCREEN_OK && reply.session[0] == 1);
    CHECK(reply.display.width == 40 && !strcmp(reply.display.name, "LCD"));
    CHECK(send(message(XSIM_SCREEN_CONNECT, 11, 0)) == XSIM_SCREEN_INVALID);
    CHECK(send(message(XSIM_SCREEN_CONNECT, 12, 0)) == XSIM_SCREEN_OK && reply.session[0] == 2);
    CHECK(send(message(XSIM_SCREEN_CREATE_SWAPCHAIN, 0, 9)) == XSIM_SCREEN_INVALID);
    CHECK(send(message(XSIM_SCREEN_CREATE_SWAPCHAIN, 0, 0)) == XSIM_SCREEN_INVALID);
    CHECK(send(message(XSIM_SCREEN_CREATE_SWAPCHAIN, 0, 1)) == XSIM_SCREEN_OK && reply.swapchain == 1);
    CHECK(send(message(XSIM_SCREEN_CREATE_SWAPCHAIN, 0, 2)) == XSIM_SCREEN_BUSY);
    CHECK(send(message(77, 0, 1)) == XSIM_SCREEN_INVALID);
    for (uint32_t i = 3; i <= SESSIONS; ++i) CHECK(send(message(XSIM_SCREEN_CONNECT, 10 + i, 0)) == XSIM_SCREEN_OK);
    CHECK(send(message(XSIM_SCREEN_CONNECT, 60, 0)) == XSIM_SCREEN_TOO_MANY);
}

static struct xsim_screen_request frame(uint32_t surface, uint32_t port, unsigned char id, uint32_t chain)
{
    struct xsim_screen_request r = message(XSIM_SCREEN_PRESENT, port, id);
    r.swapchain = chain; r.surface_id = surface; r.damage.width = 40; r.damage.height = 80;
    return r;
}

static void frames(void)
{
    CHECK(send(frame(5, 0, 1, 1)) == XSIM_SCREEN_UNKNOWN_SURFACE);
    CHECK(send(frame(5, 106, 1, 1)) == XSIM_SCREEN_INVALID && released == 1); /* The port of another surface. */
    CHECK(send(frame(99, 199, 1, 1)) == XSIM_SCREEN_INVALID);
    CHECK(send(frame(5, 105, 2, 1)) == XSIM_SCREEN_INVALID); /* The swapchain of another session. */
    CHECK(send(frame(5, 105, 1, 0)) == XSIM_SCREEN_INVALID);
    CHECK(send(frame(5, 105, 1, 1)) == XSIM_SCREEN_OK && screen.frames == 1 && !sent_frames);
    uint32_t before = looked_up;
    clock_now += 100;
    CHECK(send(frame(5, 0, 1, 1)) == XSIM_SCREEN_OK && looked_up == before);
    CHECK(reply.present_time >= clock_now && reply.next_time - reply.present_time == 100000000000ull / 6000);
    struct xsim_screen_request r = frame(5, 0, 1, 1);
    r.damage.x = 1; CHECK(send(r) == XSIM_SCREEN_INVALID);
    r.damage.x = UINT32_MAX; CHECK(send(r) == XSIM_SCREEN_INVALID);
    r.damage.x = 0; r.damage.y = 81; r.damage.height = 0; CHECK(send(r) == XSIM_SCREEN_INVALID);
    /* When the graphics process stops taking frames, the viewer first needs a whole one. */
    on_gpu = 0;
    r = frame(5, 0, 1, 1); r.damage = (struct xsim_screen_rect){2, 3, 4, 5};
    CHECK(send(r) == XSIM_SCREEN_OK && sent_frames == 1);
    CHECK(!last_damage[0] && !last_damage[1] && last_damage[2] == 40 && last_damage[3] == 80);
    on_gpu = 1;
    /* More surfaces than fit: the oldest is let go and asked for again. */
    released = 0;
    for (uint32_t i = 10; i < 10 + SURFACES; ++i) CHECK(send(frame(i, 100 + i, 1, 1)) == XSIM_SCREEN_OK);
    CHECK(released == 1 && send(frame(5, 0, 1, 1)) == XSIM_SCREEN_UNKNOWN_SURFACE);
}

static void endings(void)
{
    released = 0;
    struct xsim_screen_request r = message(XSIM_SCREEN_DESTROY_SWAPCHAIN, 0, 1);
    r.swapchain = 1;
    CHECK(send(r) == XSIM_SCREEN_OK && released == SURFACES);
    CHECK(send(r) == XSIM_SCREEN_INVALID);
    CHECK(send(message(XSIM_SCREEN_CREATE_SWAPCHAIN, 0, 2)) == XSIM_SCREEN_OK && reply.swapchain == 2);
    dead_port = 12;
    end_dead_sessions();
    CHECK(send(message(XSIM_SCREEN_CREATE_SWAPCHAIN, 0, 2)) == XSIM_SCREEN_INVALID);
    CHECK(send(message(XSIM_SCREEN_CREATE_SWAPCHAIN, 0, 1)) == XSIM_SCREEN_OK && reply.swapchain == 3);
}

static void options(void)
{
    char *good[] = {"s", "service", "socket", "--width", "40", "--height", "80", "--scale", "2", "--refresh-centihz", "6000"};
    CHECK(!read_options(11, good));
    CHECK(screen.display.canvas_width == 40 && screen.display.canvas_height == 80);
    char *mini[] = {"s", "service", "socket", "--width", "40", "--height", "80", "--scale", "2", "--refresh-centihz", "6000",
                    "--canvas-width", "50", "--canvas-height", "100"};
    CHECK(!read_options(15, mini) && screen.display.width == 40);
    CHECK(screen.display.canvas_width == 50 && screen.display.canvas_height == 100);
    char *unpaired[] = {"s", "service", "socket", "--width"}, *text[] = {"s", "service", "socket", "--width", "4x"};
    char *unknown[] = {"s", "service", "socket", "--depth", "1"}, *zero[] = {"s", "service", "socket", "--scale", "0"};
    CHECK(read_options(4, unpaired) && read_options(5, text) && read_options(5, unknown) && read_options(5, zero));
}

int main(void)
{
    options();
    screen.gpud = "/gpud";
    screen.viewer = 9;
    only_whole_requests_are_read();
    sessions();
    frames();
    endings();
    return 0;
}
