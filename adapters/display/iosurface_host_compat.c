/* Connect only IOSurface.Remote across the Simulator-to-Darling boundary.
 * Apple retains ownership of its endpoint, connection, objects, serializers
 * and received rights. Select its existing mode0 serializer before activation,
 * because Darling's host service implements that mode rather than mode2. */
#include "bootstrap_legacy.h"
#include "xpc_abi.h"
#include "iosurface_host_compat.h"
#if defined(__aarch64__)
#define APPLE_CPU_TYPE 0x0100000cu
#elif defined(__x86_64__)
#define APPLE_CPU_TYPE 0x01000007u
#else
#error "Unsupported simulator architecture"
#endif
/* Return addresses of the two libxpc calls in Apple's IOSurface framework. */
#if defined(__aarch64__)
enum { CREATE_RETURN = 0x8dc0, ENABLE_RETURN = 0x8dc8 };
#else
enum { CREATE_RETURN = 0x8afa, ENABLE_RETURN = 0x8b05 };
#endif
struct DlInfo { const char *path; void *base; const char *symbol; void *address; };
extern int dladdr(const void *, struct DlInfo *), printf(const char *, ...), fflush(void *);
extern void *dlsym(void *, const char *);
extern const char *getenv(const char *);
extern uint32_t bootstrap_port, mach_task_self_;
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern int mach_port_mod_refs(uint32_t, uint32_t, int, int);
extern xpc_object_t xpc_endpoint_create_mach_port_4sim(uint32_t);
extern xpc_connection_t xpc_connection_create_from_endpoint(xpc_object_t);
extern void xpc_connection_enable_sim2host_4sim(xpc_connection_t);

static xpc_connection_t createHostService(const char *, dispatch_queue_t, uint64_t);
static void enableHostMode(xpc_connection_t);
__attribute__((used, section("__DATA,__interpose")))
static struct { const void *replacement; xpc_connection_t (*original)(const char *, dispatch_queue_t, uint64_t); }
createInterpose = { createHostService, xpc_connection_create_mach_service };
__attribute__((used, section("__DATA,__interpose")))
static struct { const void *replacement; void (*original)(xpc_connection_t); }
enableInterpose = { enableHostMode, xpc_connection_enable_sim2host_4sim };
static xpc_connection_t adaptedConnection;
static uint32_t parentBootstrap;

int xsim_iosurface_host_use_parent_port(uint32_t parent)
{
    uint32_t type = 0;
    if (parentBootstrap || !parent || parent == UINT32_MAX ||
        mach_port_type(mach_task_self_, parent, &type) || !(type & 0x10000u) ||
        mach_port_mod_refs(mach_task_self_, parent, 0, 1)) return -1;
    parentBootstrap = parent;
    return 0;
}

void xsim_iosurface_host_clear_parent_port(void)
{
    uint32_t parent = parentBootstrap;
    parentBootstrap = 0;
    if (parent) mach_port_deallocate(mach_task_self_, parent);
}

static int matches(const unsigned char *a, const unsigned char *b, size_t length)
{ for (size_t i = 0; i < length; ++i) if (a[i] != b[i]) return 0; return 1; }
static int enabled(void)
{ const char *s = getenv("XSIM_IOSURFACE_HOST_BRIDGE"); return s && s[0] == '1' && !s[1]; }

static int segname_equals(const unsigned char *seg, const char *expected)
{
    size_t i = 0;
    for (; i < 16 && expected[i]; ++i)
        if (seg[i] != (unsigned char)expected[i]) return 0;
    return expected[i] == 0 && (i == 16 || seg[i] == 0);
}

static int imageUUID(const unsigned char *base, const unsigned char *uuid, size_t offset, size_t length)
{
    if (!base) return 0;
    const uint32_t *header = (const void *)base;
    if (header[0] != 0xfeedfacf || header[1] != APPLE_CPU_TYPE || header[4] > 256 || header[5] > 65536) return 0;
    size_t cursor = 32, end = cursor + header[5];
    int foundUUID = 0, haveText = 0;
    uint64_t textVMAddr = 0;
    for (uint32_t i = 0; i < header[4]; ++i) {
        if (cursor + 8 > end) return 0;
        const uint32_t *command = (const void *)(base + cursor);
        if (command[1] < 8 || cursor + command[1] > end) return 0;
        if (command[0] == 0x1b && command[1] == 24)
            foundUUID = matches(base + cursor + 8, uuid, 16);
        if (command[0] == 0x19 && command[1] >= 72 && segname_equals(base + cursor + 8, "__TEXT")) {
            const uint64_t *segment = (const void *)(base + cursor + 24);
            textVMAddr = segment[0];
            haveText = 1;
        }
        cursor += command[1];
    }
    if (!foundUUID || !haveText) return 0;
    cursor = 32;
    for (uint32_t i = 0; i < header[4]; ++i) {
        const uint32_t *command = (const void *)(base + cursor);
        if (command[0] == 0x19 && command[1] >= 72) {
            const uint64_t *segment = (const void *)(base + cursor + 24);
            /* Standalone images have __TEXT at VM address 0, while dyld
             * shared-cache images place __TEXT at their cache VM base.
             * Require the gate bytes inside the loaded executable segment. */
            uint32_t protection = *(const uint32_t *)(base + cursor + 60);
            if ((protection & 4u) && segment[0] >= textVMAddr) {
                uint64_t rel = segment[0] - textVMAddr;
                if (rel <= offset && segment[1] >= length && offset - rel <= segment[1] - length)
                    return 1;
            }
        }
        cursor += command[1];
    }
    return 0;
}

int xsim_iosurface_host_check_xpc_image(const void *base)
{
#if defined(__aarch64__)
    static const unsigned char uuid[] = {0xff,0x60,0x3b,0x08,0x46,0x1e,0x35,0xc4,0x82,0xe6,0x3a,0xd8,0xe5,0xd1,0x28,0x48};
    static const unsigned char getter[] = {0x00,0xc0,0x40,0xb9,0xc0,0x03,0x5f,0xd6};
    static const unsigned char setter[] = {0x48,0x00,0x80,0x52,0x68,0xc2,0x00,0xb9};
    enum { GETTER = 0xcd24, SETTER = 0x10028, MAGIC = 0x387c0 };
#else
    static const unsigned char uuid[] = {0x5c,0x74,0xd9,0x4f,0xa6,0x5c,0x39,0xd3,0x82,0x3c,0x1f,0x19,0xb9,0x94,0xdb,0x3d};
    static const unsigned char getter[] = {0x8b,0x87,0xc0,0,0,0,0xc3};
    static const unsigned char setter[] = {0xc7,0x83,0xc0,0,0,0,2,0,0,0};
    enum { GETTER = 0xb541, SETTER = 0xe45e, MAGIC = 0x36ca0 };
#endif
    static const unsigned char magic[] = {0x43,0x50,0x58,0x40,0x3f,0x63,0x70,0x78,0x21,0x43,0x50,0x58};
    const unsigned char *image = base;
    if (!imageUUID(image, uuid, GETTER, sizeof(getter)) ||
        !imageUUID(image, uuid, SETTER, sizeof(setter)) ||
        !imageUUID(image, uuid, MAGIC, sizeof(magic))) return -1;
    return matches(image + GETTER, getter, sizeof(getter)) &&
           matches(image + SETTER, setter, sizeof(setter)) &&
           matches(image + MAGIC, magic, sizeof(magic)) ? 0 : -1;
}

static int appleCaller(void *caller, size_t offset)
{
#if defined(__aarch64__)
    static const unsigned char uuid[] = {0x53,0x5a,0xd6,0xac,0x99,0xaa,0x33,0x36,0x93,0x81,0x4b,0x68,0x76,0xdd,0x37,0x56};
    static const unsigned char create[] = {0xb1,0x17,0x00,0x94};
    static const unsigned char enable[] = {0xb2,0x17,0x00,0x94};
#else
    static const unsigned char uuid[] = {0xde,0x6d,0x90,0x11,0x87,0x27,0x39,0x41,0xae,0x18,0x00,0x12,0xfc,0x70,0x8e,0x0f};
    static const unsigned char create[] = {0xe8,0x0e,0x60,0,0};
    static const unsigned char enable[] = {0xe8,0x09,0x60,0,0};
#endif
    enum { CREATE = CREATE_RETURN - sizeof(create), ENABLE = ENABLE_RETURN - sizeof(enable) };
    static uintptr_t verified_base;
    uintptr_t cached = __atomic_load_n(&verified_base, __ATOMIC_ACQUIRE);
    if (cached) return (uintptr_t)caller - cached == offset;
    struct DlInfo info;
    if (!dladdr(caller, &info) || (uintptr_t)caller - (uintptr_t)info.base != offset ||
        !imageUUID(info.base, uuid, CREATE, ENABLE + sizeof(enable) - CREATE)) return 0;
    const unsigned char *base = info.base;
    if (!matches(base + CREATE, create, sizeof(create)) || !matches(base + ENABLE, enable, sizeof(enable))) return 0;
    __atomic_store_n(&verified_base, (uintptr_t)base, __ATOMIC_RELEASE);
    return 1;
}

static int verifiedXpc(void)
{
    static int verified;
    if (__atomic_load_n(&verified, __ATOMIC_ACQUIRE)) return 1;
    void (*original)(xpc_connection_t) = ((volatile __typeof__(enableInterpose) *)&enableInterpose)->original;
    struct DlInfo info;
    if (!dladdr(original, &info) || xsim_iosurface_host_check_xpc_image(info.base)) return 0;
    __atomic_store_n(&verified, 1, __ATOMIC_RELEASE);
    return 1;
}

static int selectHostMode(xpc_connection_t connection)
{
    if (!connection || !verifiedXpc() || xpc_get_type(connection) != &_xpc_type_connection) return -1;
    /* These fields are checked by the original enable function. Never change
     * an active connection or any object from the Darling provider. */
    uint32_t *state = (void *)((unsigned char *)connection + 0x40);
    uint32_t *platform = (void *)((unsigned char *)connection + 0xc0);
    if (*state || *platform != 2) return -1;
    *platform = 0;
    printf("IOSurface host bridge selected original Apple XPC mode0, wire version5\n"); fflush(0);
    return 0;
}

int xsim_iosurface_host_diagnose(void)
{
    void (*original)(xpc_connection_t) = ((volatile __typeof__(enableInterpose) *)&enableInterpose)->original;
    struct DlInfo info = {0};
    int found = dladdr(original, &info);
    int checked = found ? xsim_iosurface_host_check_xpc_image(info.base) : -1;
    printf("IOSurface host bridge diagnostic: enabled=%d provider=%s UUID/bytes=%d bootstrap=%u task=%u\n",
           enabled(), found ? info.path : "unresolved", checked, bootstrap_port, mach_task_self_); fflush(0);
    return enabled() && found && !checked ? 0 : -1;
}

xpc_connection_t xsim_iosurface_host_connection(dispatch_queue_t queue)
{
    if (!enabled() || !verifiedXpc()) return 0;
    void (*original)(xpc_connection_t) = ((volatile __typeof__(enableInterpose) *)&enableInterpose)->original;
    /* Preserve Apple's lazy bootstrap global. Actual child startup must first
     * obtain its host endpoint through the original modern child protocol. */
    uint32_t parent = __atomic_load_n(&parentBootstrap, __ATOMIC_ACQUIRE), port = 0;
    if (!parent) {
        int (*resolve_parent)(uint32_t *) = dlsym((void *)(intptr_t)-2, "xsim_metal_host_resolve_parent_port");
        uint32_t resolved = 0;
        if (resolve_parent && !resolve_parent(&resolved) && resolved) {
            (void)xsim_iosurface_host_use_parent_port(resolved);
            parent = __atomic_load_n(&parentBootstrap, __ATOMIC_ACQUIRE);
        }
    }
    printf("IOSurface host bridge explicit parent bootstrap: port=%u global=%u task=%u\n",
           parent, bootstrap_port, mach_task_self_); fflush(0);
    if (!parent) return 0;
    int result = xsim_bootstrap_legacy_lookup(parent, "com.apple.IOSurface.Remote", &port);
    printf("IOSurface host bridge real MIG404 lookup: result=%d port=%u\n", result, port); fflush(0);
    if (result) return 0;
    /* This public constructor consumes the actual send right. The connection
     * copies it, then releasing the endpoint drops its owned right. */
    xpc_object_t endpoint = xpc_endpoint_create_mach_port_4sim(port);
    xpc_connection_t connection = xpc_connection_create_from_endpoint(endpoint);
    xpc_release(endpoint);
    if (!connection) return 0;
    if (queue) xpc_connection_set_target_queue(connection, queue);
    original(connection);
    if (selectHostMode(connection)) { xpc_release(connection); return 0; }
    return connection;
}

static xpc_connection_t createHostService(const char *name, dispatch_queue_t queue, uint64_t flags)
{
    xpc_connection_t (*original)(const char *, dispatch_queue_t, uint64_t) =
        ((volatile __typeof__(createInterpose) *)&createInterpose)->original;
    static const char service[] = "com.apple.IOSurface.Remote";
    size_t length = 0;
    if (name) while (length < sizeof(service) && name[length]) ++length;
    const char *diag = getenv("XSIM_IOSURFACE_DIAG");
    if (diag && diag[0] == '1' && !diag[1] && enabled() && name && length == sizeof(service) - 1 &&
        matches((const void *)name, (const void *)service, sizeof(service))) {
        struct DlInfo info = {0};
        void *caller = __builtin_return_address(0);
        int resolved = dladdr(caller, &info);
        printf("IOSurface host bridge creator reached: flags=%llu caller=%s+0x%lx gate=%d\n",
               (unsigned long long)flags, resolved ? info.path : "unresolved",
               resolved ? (unsigned long)((uintptr_t)caller - (uintptr_t)info.base) : 0ul,
               appleCaller(caller, CREATE_RETURN)); fflush(0);
    }
    if (enabled() && !flags && name && length == sizeof(service) - 1 &&
        matches((const void *)name, (const void *)service, sizeof(service)) &&
        appleCaller(__builtin_return_address(0), CREATE_RETURN)) {
        xpc_connection_t connection = xsim_iosurface_host_connection(queue);
        if (connection) {
            __atomic_store_n(&adaptedConnection, connection, __ATOMIC_RELEASE);
            return connection;
        }
        printf("IOSurface host bridge unavailable; forwarding to the original connector\n"); fflush(0);
    }
    return original(name, queue, flags);
}

static void enableHostMode(xpc_connection_t connection)
{
    void (*original)(xpc_connection_t) = ((volatile __typeof__(enableInterpose) *)&enableInterpose)->original;
    original(connection);
    if (enabled() && connection == __atomic_load_n(&adaptedConnection, __ATOMIC_ACQUIRE) &&
        appleCaller(__builtin_return_address(0), ENABLE_RETURN) && selectHostMode(connection)) {
        printf("IOSurface host bridge refused an unexpected connection state\n"); fflush(0);
    }
}
