/* The screen library that iOS loads through SIMULATOR_FRAMEBUFFER_FRAMEWORK.
 *
 * SimFramebufferClient, a part of iOS, resolves these functions by name and
 * aborts if one is missing. QuartzCore uses about a third of them: it lists the
 * displays, reads their modes and hands over one finished surface per frame.
 * Those come first here. Where a function is not complete yet, it says so with
 * "Not yet" (extra displays, changing modes, several surfaces per frame).
 *
 * Written from how iOS calls these functions. It talks to screen_server.c with
 * our own messages. Presenting is synchronous: when SFBSwapchainSwapSubmit
 * returns, the server no longer needs the surface and iOS may draw into it. */
#include "screen_protocol.h"

typedef unsigned char Boolean8;
typedef const void *CFRef;
typedef struct { double width, height; } Size;
typedef struct { double x, y, width, height; } Rect;
typedef void (^PresentCallback)(CFRef swapchain, uint64_t sequence, uint64_t present_time, uint64_t next_time,
                                void *context);

/* Size of the caller's buffer: 35 bytes, without padding. */
struct __attribute__((packed)) DisplayMode {
    uint32_t display_id, width, height, scale, reserved, pixel_format, colorspace, refresh_centihz;
    uint8_t preferred, reserved2, current;
};
_Static_assert(sizeof(struct DisplayMode) == 35, "display mode");

enum { DISPLAY_ID = 1, POWERED_ON = 1, PIXELS_BGRA = 0x42475241, COLORSPACE_SRGB = 1, PRESENT_MODE = 2 };
enum { PORT_RIGHT_RECEIVE = 1, MOVE_SEND = 17, COPY_SEND = 19, MAKE_SEND = 20, MAKE_SEND_ONCE = 21 };
enum { SEND_AND_RECEIVE = 3, COMPLEX = 0x80000000u, UTF8 = 0x08000100 };

extern uint32_t mach_task_self_;
extern int mach_msg(void *, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern int mach_port_allocate(uint32_t, uint32_t, uint32_t *);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_port_mod_refs(uint32_t, uint32_t, uint32_t, int);
extern uint32_t mig_get_reply_port(void);
extern uint32_t IOSurfaceCreateMachPort(CFRef);
extern uint32_t IOSurfaceGetID(CFRef);
extern unsigned long IOSurfaceGetWidth(CFRef), IOSurfaceGetHeight(CFRef);

extern const CFRef kCFAllocatorDefault;
extern const struct ArrayCallBacks kCFTypeArrayCallBacks;
extern const struct SetCallBacks kCFTypeSetCallBacks;
extern CFRef CFRetain(CFRef);
extern void CFRelease(CFRef);
extern Boolean8 CFEqual(CFRef, CFRef);
extern CFRef CFStringCreateWithCString(CFRef, const char *, uint32_t);
extern CFRef CFArrayCreate(CFRef, const void **, long, const struct ArrayCallBacks *);
extern CFRef CFSetCreate(CFRef, const void **, long, const struct SetCallBacks *);
extern CFRef CFErrorCreate(CFRef, CFRef, long, CFRef);
extern CFRef CFDictionaryCreate(CFRef, const void *const *, const void *const *, long, const void *, const void *);
extern const struct DictionaryKeyCallBacks kCFTypeDictionaryKeyCallBacks;
extern const struct DictionaryValueCallBacks kCFTypeDictionaryValueCallBacks;
extern const CFRef kCFErrorLocalizedDescriptionKey;
#define CFSTR(text) ((CFRef)__builtin___CFStringMakeConstantString(text))

typedef struct dispatch_queue_s *Queue;
extern Queue dispatch_queue_create(const char *, const void *);
extern void dispatch_async(Queue, void (^)(void));
extern void dispatch_retain(void *);
extern void dispatch_release(void *);
extern void *_Block_copy(const void *);
extern void _Block_release(const void *);
extern void *memcpy(void *, const void *, unsigned long);
extern void *memset(void *, int, unsigned long);

const CFRef kSFBErrorDomain = CFSTR("SFBErrorDomain");
const CFRef kSFBDisplayOptionKeyApplyMask = CFSTR("SFBDisplayOptionKeyApplyMask");
const CFRef kSFBDisplayOptionKeyMaskPath = CFSTR("SFBDisplayOptionKeyMaskPath");
const CFRef kSFBSwapchainOptionUseFences = CFSTR("SFBSwapchainOptionUseFences");

__attribute__((objc_root_class))
@interface NSObject { Class isa; }
+ (id)alloc;
- (id)init;
- (void)dealloc;
@end

@interface XsimScreenConnection : NSObject {
@public
    uint32_t server, alive;
    unsigned char session[16];
    struct xsim_screen_display info;
    Queue callbacks;
}
@end

@interface XsimScreenDisplay : NSObject {
@public
    XsimScreenConnection *connection;
    CFRef name, uid;
}
@end

@interface XsimScreenSwapchain : NSObject {
@public
    XsimScreenConnection *connection;
    uint32_t identifier;
    uint64_t sequence, time;
    CFRef surface;
    struct xsim_screen_rect damage;
    PresentCallback callback;
    void *context;
    Queue queue;
}
@end

/* The server lives outside the simulator's own service names, so runtime_host_init.c finds it and hands over the port
 * before any client connects. Apple's library has the same two calls. */
const uint32_t xsim_screen_version = XSIM_SCREEN_VERSION;
static uint32_t server_port;

uint32_t _SFBGetServerPort(void) { return server_port; }
void _SFBSetServerPort(uint32_t port)
{
    if (port == server_port) return;
    if (port && mach_port_mod_refs(mach_task_self_, port, 0, 1)) return;
    if (server_port) mach_port_deallocate(mach_task_self_, server_port);
    server_port = port;
}

static Boolean8 fail(CFRef *error, long code, CFRef reason)
{
    if (error) {
        CFRef info = CFDictionaryCreate(kCFAllocatorDefault, &kCFErrorLocalizedDescriptionKey, &reason, 1,
                                        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        *error = CFErrorCreate(kCFAllocatorDefault, kSFBErrorDomain, code, info);
        if (info) CFRelease(info);
    }
    return 0;
}

/* Sends one request and waits for its reply. `port` moves to the server. Returns a screen status. */
static uint32_t ask(XsimScreenConnection *c, struct xsim_screen_request *request, uint32_t port, uint8_t disposition,
                    struct xsim_screen_reply *reply)
{
    union { struct xsim_screen_request request; struct xsim_screen_reply reply; unsigned char space[320]; } m;
    uint32_t reply_port = mig_get_reply_port();
    memset(&m, 0, sizeof(m));
    m.request = *request;
    m.request.header = (struct xsim_mach_header){COMPLEX | COPY_SEND | MAKE_SEND_ONCE << 8, sizeof(m.request),
                                                 c->server, reply_port, 0, XSIM_SCREEN_MESSAGE};
    m.request.descriptor_count = 1;
    m.request.port = (struct xsim_mach_port_descriptor){port, 0, 0, disposition, 0};
    m.request.version = XSIM_SCREEN_VERSION;
    memcpy(m.request.session, c->session, sizeof(m.request.session));
    int result = mach_msg(&m, SEND_AND_RECEIVE, sizeof(m.request), sizeof(m), reply_port, 0, 0);
    if (result) {
        /* A message that was not sent leaves the moved right with us. */
        if (port && disposition == MOVE_SEND && (result & 0xffffff00) == 0x10000000)
            mach_port_deallocate(mach_task_self_, port);
        return XSIM_SCREEN_IO_ERROR;
    }
    if (m.reply.header.id != XSIM_SCREEN_MESSAGE || m.reply.header.size != sizeof(m.reply) ||
        m.reply.version != XSIM_SCREEN_VERSION) return XSIM_SCREEN_IO_ERROR;
    *reply = m.reply;
    return m.reply.status;
}

@implementation XsimScreenConnection
- (void)dealloc
{
    /* The server ends the session when this right dies. */
    if (alive) mach_port_mod_refs(mach_task_self_, alive, PORT_RIGHT_RECEIVE, -1);
    if (server) mach_port_deallocate(mach_task_self_, server);
    if (callbacks) dispatch_release(callbacks);
    [super dealloc];
}
@end

@implementation XsimScreenDisplay
- (void)dealloc
{
    if (name) CFRelease(name);
    if (uid) CFRelease(uid);
    if (connection) CFRelease(connection);
    [super dealloc];
}
@end

static void forget_swap(XsimScreenSwapchain *s)
{
    if (s->surface) CFRelease(s->surface);
    if (s->callback) _Block_release(s->callback);
    if (s->queue) dispatch_release(s->queue);
    s->surface = 0; s->callback = 0; s->queue = 0; s->context = 0;
}

@implementation XsimScreenSwapchain
- (void)dealloc
{
    forget_swap(self);
    if (connection) {
        struct xsim_screen_request request = {.operation = XSIM_SCREEN_DESTROY_SWAPCHAIN, .swapchain = identifier};
        struct xsim_screen_reply reply;
        if (identifier) ask(connection, &request, 0, COPY_SEND, &reply);
        CFRelease(connection);
    }
    [super dealloc];
}
@end

/* Connection */

long SFBConnectionGetTypeID(void) { return 0; }
long SFBDisplayGetTypeID(void) { return 0; }
long SFBSwapchainGetTypeID(void) { return 0; }

XsimScreenConnection *SFBConnectionCreate(CFRef allocator, CFRef name)
{
    (void)allocator; (void)name;
    XsimScreenConnection *c = [[XsimScreenConnection alloc] init];
    if (c) c->callbacks = dispatch_queue_create("dev.stackflip.xsim.screen", 0);
    return c;
}

Boolean8 SFBConnectionConnect(XsimScreenConnection *c, CFRef *error)
{
    if (error) *error = 0;
    if (!c) return fail(error, XSIM_SCREEN_INVALID, CFSTR("No screen connection"));
    if (c->alive) return 1;
    if (!c->server) {
        if (!server_port || mach_port_mod_refs(mach_task_self_, server_port, 0, 1))
            return fail(error, XSIM_SCREEN_IO_ERROR, CFSTR("The xsim screen server is not running"));
        c->server = server_port;
    }
    uint32_t alive = 0;
    if (mach_port_allocate(mach_task_self_, PORT_RIGHT_RECEIVE, &alive))
        return fail(error, XSIM_SCREEN_IO_ERROR, CFSTR("No Mach port for the screen connection"));
    struct xsim_screen_request request = {.operation = XSIM_SCREEN_CONNECT};
    struct xsim_screen_reply reply;
    uint32_t status = ask(c, &request, alive, MAKE_SEND, &reply);
    if (status) {
        mach_port_mod_refs(mach_task_self_, alive, PORT_RIGHT_RECEIVE, -1);
        return fail(error, status, CFSTR("The xsim screen server refused the connection"));
    }
    c->alive = alive;
    c->info = reply.display;
    c->info.name[XSIM_SCREEN_NAME_SIZE - 1] = c->info.uid[XSIM_SCREEN_NAME_SIZE - 1] = 0;
    memcpy(c->session, reply.session, sizeof(c->session));
    return 1;
}

uint64_t SFBConnectionGetID(XsimScreenConnection *c) { return c ? c->alive : 0; }

/* Not yet: the server never adds, changes or removes a display, so nothing would call these. */
void SFBConnectionSetDisplayConnectedHandler(XsimScreenConnection *c, Queue q, CFRef h) { (void)c; (void)q; (void)h; }
void SFBConnectionSetDisplayUpdatedHandler(XsimScreenConnection *c, Queue q, CFRef h) { (void)c; (void)q; (void)h; }
void SFBConnectionSetDisplayDisconnectedHandler(XsimScreenConnection *c, Queue q, CFRef h) { (void)c; (void)q; (void)h; }

static XsimScreenDisplay *copy_display(XsimScreenConnection *c)
{
    if (!c || !c->alive) return 0;
    XsimScreenDisplay *d = [[XsimScreenDisplay alloc] init];
    if (!d) return 0;
    d->connection = (XsimScreenConnection *)CFRetain(c);
    d->name = CFStringCreateWithCString(kCFAllocatorDefault, c->info.name, UTF8);
    d->uid = CFStringCreateWithCString(kCFAllocatorDefault, c->info.uid, UTF8);
    if (d->name && d->uid) return d;
    CFRelease(d);
    return 0;
}

CFRef SFBConnectionCopyDisplays(XsimScreenConnection *c, CFRef *error)
{
    if (error) *error = 0;
    XsimScreenDisplay *d = copy_display(c);
    if (!d) { fail(error, XSIM_SCREEN_INVALID, CFSTR("The screen connection is not open")); return 0; }
    const void *values[] = {d};
    CFRef displays = CFArrayCreate(kCFAllocatorDefault, values, 1, &kCFTypeArrayCallBacks);
    CFRelease(d);
    return displays;
}

XsimScreenDisplay *SFBConnectionCopyDisplay(XsimScreenConnection *c, uint32_t identifier)
{
    return identifier == DISPLAY_ID ? copy_display(c) : 0;
}

XsimScreenDisplay *SFBConnectionCopyDisplayByUID(XsimScreenConnection *c, CFRef uid)
{
    XsimScreenDisplay *d = uid ? copy_display(c) : 0;
    if (d && !CFEqual(d->uid, uid)) { CFRelease(d); d = 0; }
    return d;
}

/* Not yet: displays that iOS itself adds. */
void *SFBConnectionCreateDisplay(void) { return 0; }
Boolean8 SFBConnectionUpdateDisplay(void) { return 0; }
Boolean8 SFBConnectionRemoveDisplay(void) { return 0; }

/* Display */

CFRef SFBDisplayGetName(XsimScreenDisplay *d) { return d ? d->name : 0; }
CFRef SFBDisplayGetDisplayUID(XsimScreenDisplay *d) { return d ? d->uid : 0; }
uint64_t SFBDisplayGetConnectionID(XsimScreenDisplay *d) { return d ? SFBConnectionGetID(d->connection) : 0; }
uint32_t SFBDisplayGetID(XsimScreenDisplay *d) { return d ? DISPLAY_ID : 0; }
uint32_t SFBDisplayGetType(XsimScreenDisplay *d) { (void)d; return 0; } /* Built in. */
uint64_t SFBDisplayGetPowerState(XsimScreenDisplay *d) { return d ? POWERED_ON : 0; }
uint64_t SFBDisplayGetFlags(XsimScreenDisplay *d) { (void)d; return 0; }
uint64_t SFBDisplayGetSupportedSurfaceFlags(XsimScreenDisplay *d) { (void)d; return 0; }
uint64_t SFBDisplayGetSupportedPresentationModes(XsimScreenDisplay *d) { return d ? PRESENT_MODE : 0; }
uint32_t SFBDisplayGetMaxLayerCount(XsimScreenDisplay *d) { return d ? 1 : 0; }
uint32_t SFBDisplayGetMaxSwapchainCount(XsimScreenDisplay *d) { return d ? 1 : 0; }
CFRef SFBDisplayGetMaskPath(XsimScreenDisplay *d) { (void)d; return 0; }
CFRef SFBDisplayGetExtendedProperties(XsimScreenDisplay *d) { (void)d; return 0; }
CFRef SFBDisplayCopyExtendedPropertyProtocols(XsimScreenDisplay *d) { (void)d; return 0; }

long SFBDisplayGetModeCount(XsimScreenDisplay *d) { return d ? 1 : 0; }

Boolean8 SFBDisplayGetCurrentMode(XsimScreenDisplay *d, struct DisplayMode *mode)
{
    if (!d || !mode) return 0;
    const struct xsim_screen_display *i = &d->connection->info;
    *mode = (struct DisplayMode){DISPLAY_ID, i->width, i->height, i->scale, 0, PIXELS_BGRA, COLORSPACE_SRGB,
                                 i->refresh_centihz, 1, 0, 1};
    return 1;
}
Boolean8 SFBDisplayGetPreferredMode(XsimScreenDisplay *d, struct DisplayMode *mode)
{
    return SFBDisplayGetCurrentMode(d, mode);
}
Boolean8 SFBDisplayGetMode(XsimScreenDisplay *d, long index, struct DisplayMode *mode)
{
    return !index && SFBDisplayGetCurrentMode(d, mode);
}

Size SFBDisplayGetDeviceSize(XsimScreenDisplay *d)
{
    return d ? (Size){d->connection->info.width, d->connection->info.height} : (Size){0, 0};
}
/* iOS draws this many pixels, and UIKit takes the ratio to the panel for the native scale. */
Size SFBDisplayGetCurrentCanvasSize(XsimScreenDisplay *d)
{
    return d ? (Size){d->connection->info.canvas_width, d->connection->info.canvas_height} : (Size){0, 0};
}
long SFBDisplayGetCanvasSizeCount(XsimScreenDisplay *d) { return d ? 1 : 0; }
Size SFBDisplayGetCanvasSize(XsimScreenDisplay *d, long index) { return SFBDisplayGetCurrentCanvasSize(index ? 0 : d); }
Size SFBDisplayGetDotPitch(XsimScreenDisplay *d) { (void)d; return (Size){0, 0}; }

/* Not yet: other modes and sizes. xsim learns the orientation elsewhere, and has no backlight. */
Boolean8 SFBDisplaySetCurrentMode(void) { return 0; }
Boolean8 SFBDisplaySetCanvasSize(void) { return 0; }
Boolean8 SFBDisplaySetCurrentUIOrientation(void) { return 1; }
Boolean8 SFBDisplaySetBacklightState(void) { return 1; }
Boolean8 SFBDisplaySetBrightnessFactor(void) { return 1; }

/* Swapchain */

XsimScreenSwapchain *SFBDisplayCreateSwapchain(XsimScreenDisplay *d, uint64_t mode, CFRef options, CFRef *error)
{
    (void)mode; (void)options;
    if (error) *error = 0;
    if (!d) { fail(error, XSIM_SCREEN_INVALID, CFSTR("No display")); return 0; }
    struct xsim_screen_request request = {.operation = XSIM_SCREEN_CREATE_SWAPCHAIN};
    struct xsim_screen_reply reply;
    uint32_t status = ask(d->connection, &request, 0, COPY_SEND, &reply);
    if (status) { fail(error, status, CFSTR("The xsim screen server refused a swapchain")); return 0; }
    XsimScreenSwapchain *s = [[XsimScreenSwapchain alloc] init];
    if (!s) return 0;
    s->connection = (XsimScreenConnection *)CFRetain(d->connection);
    s->identifier = reply.swapchain;
    return s;
}

uint32_t SFBSwapchainGetID(XsimScreenSwapchain *s) { return s ? s->identifier : 0; }
uint32_t SFBSwapchainGetDisplayID(XsimScreenSwapchain *s) { return s ? DISPLAY_ID : 0; }
uint64_t SFBSwapchainGetConnectionID(XsimScreenSwapchain *s) { return s ? SFBConnectionGetID(s->connection) : 0; }
Size SFBSwapchainGetFramebufferSize(XsimScreenSwapchain *s)
{
    return s ? (Size){s->connection->info.width, s->connection->info.height} : (Size){0, 0};
}
uint32_t SFBSwapchainGetPixelFormat(XsimScreenSwapchain *s) { return s ? PIXELS_BGRA : 0; }
uint32_t SFBSwapchainGetColorspace(XsimScreenSwapchain *s) { return s ? COLORSPACE_SRGB : 0; }
uint32_t SFBSwapchainGetHDRMode(XsimScreenSwapchain *s) { (void)s; return 0; }
uint32_t SFBSwapchainGetPresentationMode(XsimScreenSwapchain *s) { return s ? PRESENT_MODE : 0; }
uint32_t SFBSwapchainGetMaxSurfacesPerOperation(void) { return 1; }
/* Nothing to wait for: a surface is free again as soon as its frame was submitted. */
Boolean8 SFBSwapchainAcquireSurfaceFence(XsimScreenSwapchain *s) { return s != 0; }

Boolean8 SFBSwapchainSwapBegin(XsimScreenSwapchain *s, uint64_t time, CFRef *error)
{
    if (error) *error = 0;
    if (!s) return fail(error, XSIM_SCREEN_INVALID, CFSTR("No swapchain"));
    forget_swap(s);
    s->time = time;
    return 1;
}

/* Whole pixels that contain [low, low + length), within the surface. */
static void whole_pixels(double low, double length, unsigned long limit, uint32_t *start, uint32_t *count)
{
    double high = low + length;
    if (!(low > 0)) low = 0;
    if (!(high < (double)limit)) high = (double)limit;
    if (!(high > low)) { *start = *count = 0; return; }
    uint32_t first = (uint32_t)low, last = (uint32_t)high;
    if ((double)last < high) ++last;
    *start = first; *count = last - first;
}

Boolean8 SFBSwapchainSwapAddSurface(XsimScreenSwapchain *s, CFRef surface, uint64_t options, uint32_t flags,
                                    CFRef *error, Rect source, Rect destination)
{
    (void)options; (void)flags;
    if (error) *error = 0;
    if (!s || !surface) return fail(error, XSIM_SCREEN_INVALID, CFSTR("No surface to show"));
    if (s->surface) return fail(error, XSIM_SCREEN_TOO_MANY, CFSTR("A frame has one surface"));
    if (source.x != destination.x || source.y != destination.y || source.width != destination.width ||
        source.height != destination.height)
        return fail(error, XSIM_SCREEN_INVALID, CFSTR("A surface is shown unscaled and in place"));
    whole_pixels(source.x, source.width, IOSurfaceGetWidth(surface), &s->damage.x, &s->damage.width);
    whole_pixels(source.y, source.height, IOSurfaceGetHeight(surface), &s->damage.y, &s->damage.height);
    s->surface = CFRetain(surface);
    return 1;
}

void SFBSwapchainSwapSetCallback(XsimScreenSwapchain *s, void *context, Queue queue, PresentCallback callback)
{
    if (!s) return;
    if (s->callback) _Block_release(s->callback);
    if (s->queue) dispatch_release(s->queue);
    if (queue) dispatch_retain(queue);
    s->queue = queue;
    s->context = context;
    s->callback = callback ? (PresentCallback)_Block_copy(callback) : 0;
}

Boolean8 SFBSwapchainSwapSubmit(XsimScreenSwapchain *s, CFRef *error)
{
    if (error) *error = 0;
    if (!s || !s->surface) return fail(error, XSIM_SCREEN_INVALID, CFSTR("No frame to show"));
    struct xsim_screen_request request = {.operation = XSIM_SCREEN_PRESENT, .swapchain = s->identifier,
        .surface_id = IOSurfaceGetID(s->surface), .sequence = ++s->sequence, .time = s->time, .damage = s->damage};
    struct xsim_screen_reply reply;
    uint32_t status = ask(s->connection, &request, 0, COPY_SEND, &reply);
    if (status == XSIM_SCREEN_UNKNOWN_SURFACE) {
        uint32_t port = IOSurfaceCreateMachPort(s->surface);
        status = port ? ask(s->connection, &request, port, MOVE_SEND, &reply) : XSIM_SCREEN_IO_ERROR;
    }
    if (status) {
        forget_swap(s);
        return fail(error, status, CFSTR("The xsim screen server did not show the frame"));
    }
    if (s->callback) {
        PresentCallback callback = s->callback;
        void *context = s->context;
        uint64_t sequence = request.sequence, present = reply.present_time, next = reply.next_time;
        s->callback = 0;
        CFRetain(s);
        dispatch_async(s->queue ? s->queue : s->connection->callbacks, ^{
            callback(s, sequence, present, next, context);
            _Block_release(callback);
            CFRelease(s);
        });
    }
    forget_swap(s);
    return 1;
}

Boolean8 SFBSwapchainSwapCancel(XsimScreenSwapchain *s, CFRef *error)
{
    if (error) *error = 0;
    if (s) forget_swap(s);
    return s != 0;
}

/* Sets, as CFSet has no functions to combine them. */
extern CFRef CFSetCreateMutableCopy(CFRef, long, CFRef);
extern CFRef CFSetCreateMutable(CFRef, long, const struct SetCallBacks *);
extern void CFSetApplyFunction(CFRef, void (*)(CFRef, void *), void *);
extern void CFSetSetValue(CFRef, CFRef), CFSetRemoveValue(CFRef, CFRef);
extern Boolean8 CFSetContainsValue(CFRef, CFRef);
extern long CFArrayGetCount(CFRef);
extern CFRef CFArrayGetValueAtIndex(CFRef, long);

CFRef SFBSetGetEmpty(void)
{
    static CFRef empty;
    static long once;
    extern void dispatch_once(long *, void (^)(void));
    dispatch_once(&once, ^{ empty = CFSetCreate(kCFAllocatorDefault, 0, 0, &kCFTypeSetCallBacks); });
    return empty;
}
CFRef SFBSetCreateFromArray(CFRef array)
{
    CFRef set = CFSetCreateMutable(kCFAllocatorDefault, 0, &kCFTypeSetCallBacks);
    for (long i = 0, n = array ? CFArrayGetCount(array) : 0; set && i < n; ++i)
        CFSetSetValue(set, CFArrayGetValueAtIndex(array, i));
    return set;
}
static void add_value(CFRef value, void *set) { CFSetSetValue(set, value); }
static void remove_value(CFRef value, void *set) { CFSetRemoveValue(set, value); }
struct Common { CFRef other, result; };
static void add_common(CFRef value, void *opaque)
{
    struct Common *common = opaque;
    if (CFSetContainsValue(common->other, value)) CFSetSetValue(common->result, value);
}
CFRef SFBSetCreateByAddingSet(CFRef a, CFRef b)
{
    CFRef set = CFSetCreateMutableCopy(kCFAllocatorDefault, 0, a ? a : SFBSetGetEmpty());
    if (set && b) CFSetApplyFunction(b, add_value, (void *)set);
    return set;
}
CFRef SFBSetCreateBySubtractingSet(CFRef a, CFRef b)
{
    CFRef set = CFSetCreateMutableCopy(kCFAllocatorDefault, 0, a ? a : SFBSetGetEmpty());
    if (set && b) CFSetApplyFunction(b, remove_value, (void *)set);
    return set;
}
CFRef SFBSetCreateByIntersectingSet(CFRef a, CFRef b)
{
    struct Common common = {b, CFSetCreateMutable(kCFAllocatorDefault, 0, &kCFTypeSetCallBacks)};
    if (common.result && a && b) CFSetApplyFunction(a, add_common, &common);
    return common.result;
}

/* Not yet: names for Apple's message types. This library does not send them. */
const char *simFramebufferGetStructName(uint32_t type) { (void)type; return "unknown"; }
