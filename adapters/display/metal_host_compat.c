/* Connect MTLSimDriver's com.apple.metal.simulator* lookups across the
 * iOS 26.5 Simulator-to-Darling boundary without modifying Apple binaries.
 * Follows iosurface_host_compat.c: resolve host endpoints via MIG 404
 * (xsim_bootstrap_legacy_lookup) and select Apple's mode-0 @XPC v5
 * serializer before xpc_connection_activate(). */
#include "bootstrap_legacy.h"
#include "xpc_abi.h"
#include "metal_host_compat.h"

struct DlInfo { const char *path; void *base; const char *symbol; void *address; };
extern int dladdr(const void *, struct DlInfo *), printf(const char *, ...), fflush(void *);
extern void *dlsym(void *, const char *);
extern const char *getenv(const char *), *getprogname(void);
extern int getpid(void);
extern uint32_t bootstrap_port, mach_task_self_;
extern int bootstrap_look_up(uint32_t, const char *, uint32_t *);
extern int task_get_special_port(uint32_t, int, uint32_t *);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern int mach_port_mod_refs(uint32_t, uint32_t, int, int);
extern xpc_object_t xpc_endpoint_create_mach_port_4sim(uint32_t);
extern xpc_connection_t xpc_connection_create_from_endpoint(xpc_object_t);
extern void xpc_connection_enable_sim2host_4sim(xpc_connection_t);

#define MAX_ADAPTED_CONNECTIONS 64

static int xsim_metal_tramp_lookup(uint32_t, const char *, uint32_t *);
static xpc_connection_t xsim_metal_tramp_create(const char *, dispatch_queue_t, uint64_t);
static void xsim_metal_tramp_enable(xpc_connection_t);

__attribute__((used, visibility("hidden"), section("__DATA,__interpose")))
static struct { const void *replacement; int (*original)(uint32_t, const char *, uint32_t *); }
xsim_metal_lookup_interpose = { xsim_metal_tramp_lookup, bootstrap_look_up };

__attribute__((used, visibility("hidden"), section("__DATA,__interpose")))
static struct { const void *replacement; xpc_connection_t (*original)(const char *, dispatch_queue_t, uint64_t); }
xsim_metal_create_interpose = { xsim_metal_tramp_create, xpc_connection_create_mach_service };

__attribute__((used, visibility("hidden"), section("__DATA,__interpose")))
static struct { const void *replacement; void (*original)(xpc_connection_t); }
xsim_metal_enable_interpose = { xsim_metal_tramp_enable, xpc_connection_enable_sim2host_4sim };

static uint32_t parent_bootstrap;
static xpc_connection_t adapted_connections[MAX_ADAPTED_CONNECTIONS];
static volatile int adapted_lock;
static volatile int adapted_count;
static volatile int iosurface_bridge_configured;
static volatile int xpc_shmem_provider_lock;
static int xpc_shmem_provider_ready;

static void lock_adapted(void)
{
    while (__atomic_test_and_set(&adapted_lock, __ATOMIC_ACQUIRE)) {}
}

static void unlock_adapted(void)
{
    __atomic_clear(&adapted_lock, __ATOMIC_RELEASE);
}

static void track_connection(xpc_connection_t conn)
{
    if (!conn) return;
    lock_adapted();
    int empty = -1;
    for (int i = 0; i < MAX_ADAPTED_CONNECTIONS; ++i) {
        if (adapted_connections[i] == conn) { unlock_adapted(); return; }
        if (!adapted_connections[i] && empty < 0) empty = i;
    }
    if (empty >= 0) {
        adapted_connections[empty] = conn;
        __atomic_add_fetch(&adapted_count, 1, __ATOMIC_RELEASE);
    }
    unlock_adapted();
}

static int is_tracked_connection(xpc_connection_t conn)
{
    if (!conn || __atomic_load_n(&adapted_count, __ATOMIC_ACQUIRE) <= 0) return 0;
    lock_adapted();
    int found = 0;
    for (int i = 0; i < MAX_ADAPTED_CONNECTIONS; ++i) {
        if (adapted_connections[i] == conn) {
            found = 1;
            break;
        }
    }
    unlock_adapted();
    return found;
}

static int consume_tracked_connection(xpc_connection_t conn)
{
    if (!conn) return 0;
    lock_adapted();
    for (int i = 0; i < MAX_ADAPTED_CONNECTIONS; ++i) {
        if (adapted_connections[i] == conn) {
            adapted_connections[i] = 0;
            __atomic_sub_fetch(&adapted_count, 1, __ATOMIC_RELEASE);
            unlock_adapted();
            return 1;
        }
    }
    unlock_adapted();
    return 0;
}

int xsim_metal_host_use_parent_port(uint32_t parent)
{
    uint32_t type = 0;
    if (parent_bootstrap || !parent || parent == UINT32_MAX ||
        mach_port_type(mach_task_self_, parent, &type) || !(type & 0x10000u) ||
        mach_port_mod_refs(mach_task_self_, parent, 0, 1)) return -1;
    parent_bootstrap = parent;
    return 0;
}

void xsim_metal_host_clear_parent_port(void)
{
    uint32_t parent = parent_bootstrap;
    parent_bootstrap = 0;
    if (parent) mach_port_deallocate(mach_task_self_, parent);
}

#if defined(__x86_64__)
static int matches(const unsigned char *a, const unsigned char *b, size_t length)
{
    for (size_t i = 0; i < length; ++i)
        if (a[i] != b[i]) return 0;
    return 1;
}
#endif

static int flag_enabled(const char *name)
{
    const char *s = getenv(name);
    return s && s[0] == '1' && !s[1];
}

static int prog_is_xpcproxy(void)
{
    const char *prog = getprogname();
    static const char target[] = "xpcproxy_sim";
    if (!prog) return 0;
    size_t i = 0;
    for (; target[i]; ++i)
        if (prog[i] != target[i]) return 0;
    return prog[i] == 0;
}

static int target_prog_matches(void)
{
    const char *target = getenv("XSIM_METAL_HOST_TARGET_PROG");
    if (!target || !target[0]) return 1;
    const char *prog = getprogname();
    if (!prog) return 0;
    const char *p = target;
    while (*p) {
        while (*p == ',') ++p;
        if (!*p) break;
        const char *q = p;
        while (*q && *q != ',') ++q;
        size_t len = (size_t)(q - p);
        size_t i = 0;
        while (i < len && prog[i] == p[i]) ++i;
        if (i == len && prog[len] == 0) return 1;
        p = q;
    }
    return 0;
}

static int matches_metal_service(const char *name)
{
    static const char prefix[] = "com.apple.metal.simulator";
    if (!name) return 0;
    size_t i = 0;
    for (; prefix[i]; ++i)
        if (name[i] != prefix[i]) return 0;
    return name[i] == 0 || (name[i] == '.' && name[i + 1] != 0);
}

#if defined(__x86_64__)
static int segname_equals(const unsigned char *seg, const char *expected)
{
    size_t i = 0;
    for (; i < 16 && expected[i]; ++i) {
        if (seg[i] != (unsigned char)expected[i]) return 0;
    }
    return expected[i] == 0 && (i == 16 || seg[i] == 0);
}

static int image_uuid(const unsigned char *base, const unsigned char *uuid, size_t offset, size_t length)
{
    if (!base) return 0;
    const uint32_t *header = (const void *)base;
    if (header[0] != 0xfeedfacfu || header[1] != 0x01000007u || header[4] > 256 || header[5] > 65536) return 0;
    size_t cursor = 32, end = cursor + header[5];
    int found_uuid = 0, have_text = 0;
    uint64_t text_vmaddr = 0;
    for (uint32_t i = 0; i < header[4]; ++i) {
        if (cursor + 8 > end) return 0;
        const uint32_t *command = (const void *)(base + cursor);
        if (command[1] < 8 || cursor + command[1] > end) return 0;
        if (command[0] == 0x1bu && command[1] == 24)
            found_uuid = matches(base + cursor + 8, uuid, 16);
        if (command[0] == 0x19u && command[1] >= 72 && segname_equals(base + cursor + 8, "__TEXT")) {
            const uint64_t *segment = (const void *)(base + cursor + 24);
            text_vmaddr = segment[0];
            have_text = 1;
        }
        cursor += command[1];
    }
    if (!found_uuid || !have_text) return 0;
    cursor = 32;
    for (uint32_t i = 0; i < header[4]; ++i) {
        const uint32_t *command = (const void *)(base + cursor);
        if (command[0] == 0x19u && command[1] >= 72) {
            const uint64_t *segment = (const void *)(base + cursor + 24);
            uint32_t protection = *(const uint32_t *)(base + cursor + 60);
            if ((protection & 4u) && segment[0] >= text_vmaddr) {
                uint64_t rel = segment[0] - text_vmaddr;
                if (rel <= offset && segment[1] >= length && offset - rel <= segment[1] - length)
                    return 1;
            }
        }
        cursor += command[1];
    }
    return 0;
}
#endif

int xsim_metal_host_check_xpc_image(const void *base)
{
#if defined(__x86_64__)
    static const unsigned char uuid[] = {0x5c,0x74,0xd9,0x4f,0xa6,0x5c,0x39,0xd3,0x82,0x3c,0x1f,0x19,0xb9,0x94,0xdb,0x3d};
    static const unsigned char getter[] = {0x8b,0x87,0xc0,0,0,0,0xc3};
    static const unsigned char setter[] = {0xc7,0x83,0xc0,0,0,0,2,0,0,0};
    static const unsigned char magic[] = {0x43,0x50,0x58,0x40,0x3f,0x63,0x70,0x78,0x21,0x43,0x50,0x58};
    const unsigned char *image = base;
    if (!image_uuid(image, uuid, 0xb541, sizeof(getter)) ||
        !image_uuid(image, uuid, 0xe45e, sizeof(setter)) ||
        !image_uuid(image, uuid, 0x36ca0, sizeof(magic))) return -1;
    return matches(image + 0xb541, getter, sizeof(getter)) &&
           matches(image + 0xe45e, setter, sizeof(setter)) &&
           matches(image + 0x36ca0, magic, sizeof(magic)) ? 0 : -1;
#else
    (void)base;
    return -1;
#endif
}

int xsim_metal_host_check_driver_image(const void *base)
{
#if defined(__x86_64__)
    static const unsigned char uuid[] = {0x1b,0x77,0xa2,0x23,0xcc,0x08,0x3c,0x90,0xac,0xf2,0x40,0x1d,0xf0,0xd4,0xb1,0x4a};
    static const unsigned char lookup_call[] = {0xe8,0x59,0x0c,0x02,0x00};
    static const unsigned char create_call[] = {0xe8,0xe4,0x0c,0x02,0x00};
    static const unsigned char enable_call[] = {0xe8,0xd0,0x0c,0x02,0x00};
    const unsigned char *image = base;
    if (!image_uuid(image, uuid, 0x31b2, sizeof(lookup_call)) ||
        !image_uuid(image, uuid, 0x3259, sizeof(create_call)) ||
        !image_uuid(image, uuid, 0x3273, sizeof(enable_call))) return -1;
    return matches(image + 0x31b2, lookup_call, sizeof(lookup_call)) &&
           matches(image + 0x3259, create_call, sizeof(create_call)) &&
           matches(image + 0x3273, enable_call, sizeof(enable_call)) ? 0 : -1;
#else
    (void)base;
    return -1;
#endif
}

static int driver_caller(void *caller, size_t expected_return_offset)
{
    struct DlInfo info = {0};
    if (!dladdr(caller, &info) || (uintptr_t)caller - (uintptr_t)info.base != expected_return_offset)
        return 0;
    return xsim_metal_host_check_driver_image(info.base) == 0;
}

static int ensure_xpc_shmem_provider(void)
{
    if (flag_enabled("XSIM_RUNTIME_HOST_INIT") ||
        __atomic_load_n(&xpc_shmem_provider_ready, __ATOMIC_ACQUIRE)) {
        return 0;
    }
    while (__atomic_test_and_set(&xpc_shmem_provider_lock, __ATOMIC_ACQUIRE)) {}
    int rc = 0;
    if (!xpc_shmem_provider_ready) {
        int (*use_xpc)(const char *) = dlsym((void *)(intptr_t)-2, "xsim_xpc_shmem_use_provider");
        rc = use_xpc ? use_xpc("/usr/lib/system/libxpc.dylib") : -1;
        if (rc == 0) {
            __atomic_store_n(&xpc_shmem_provider_ready, 1, __ATOMIC_RELEASE);
        }
    }
    __atomic_clear(&xpc_shmem_provider_lock, __ATOMIC_RELEASE);
    return rc;
}

static void configure_iosurface_bridge(uint32_t parent)
{
    if (!parent || flag_enabled("XSIM_RUNTIME_HOST_INIT") ||
        __atomic_exchange_n(&iosurface_bridge_configured, 1, __ATOMIC_ACQ_REL)) {
        return;
    }
    int xrc = ensure_xpc_shmem_provider();
    int use_xpc_fn = __atomic_load_n(&xpc_shmem_provider_ready, __ATOMIC_ACQUIRE) ||
        dlsym((void *)(intptr_t)-2, "xsim_xpc_shmem_use_provider") != 0;
    int (*use_surface)(uint32_t) = dlsym((void *)(intptr_t)-2, "xsim_iosurface_host_use_parent_port");
    int irc = use_surface ? use_surface(parent) : -1;
    const char *prog = getprogname();
    printf("Metal host bridge configured IOSurface+shmem bridge: pid=%d prog=%s parent=%u xpc_fn=%d xpc_rc=%d surf_fn=%d surf_rc=%d\n",
           getpid(), prog ? prog : "<null>", parent,
           use_xpc_fn, xrc, use_surface != 0, irc);
    fflush(0);
}

static int resolve_parent_bootstrap(uint32_t *out_port, int *out_owned)
{
    *out_port = 0;
    *out_owned = 0;
    if (parent_bootstrap) {
        *out_port = parent_bootstrap;
        return 0;
    }
    uint32_t type = 0;
    if (flag_enabled("XSIM_METAL_HOST_STANDALONE")) {
        uint32_t bp = 0;
        if (task_get_special_port(mach_task_self_, 4, &bp) || !bp || bp == UINT32_MAX ||
            mach_port_type(mach_task_self_, bp, &type) || !(type & 0x10000u)) {
            if (bp && bp != UINT32_MAX) mach_port_deallocate(mach_task_self_, bp);
            return -1;
        }
        *out_port = bp;
        *out_owned = 1;
        return 0;
    }
    uint32_t child_bp = 0, parent = 0;
    if (task_get_special_port(mach_task_self_, 4, &child_bp) || !child_bp ||
        child_bp == UINT32_MAX) {
        if (child_bp && child_bp != UINT32_MAX) mach_port_deallocate(mach_task_self_, child_bp);
        return -1;
    }
    int (*original_lookup)(uint32_t, const char *, uint32_t *) =
        ((volatile __typeof__(xsim_metal_lookup_interpose) *)&xsim_metal_lookup_interpose)->original;
    int rc = original_lookup(child_bp, "com.apple.CoreSimulator.host.bootstrap_port", &parent);
    mach_port_deallocate(mach_task_self_, child_bp);
    const char *prog = getprogname();
    printf("Metal host bridge resolved parent bootstrap via launchd_sim: pid=%d prog=%s child=%u rc=%d parent=%u\n",
           getpid(), prog ? prog : "<null>", child_bp, rc, parent);
    fflush(0);
    if (rc || !parent || parent == UINT32_MAX ||
        mach_port_type(mach_task_self_, parent, &type) || !(type & 0x10000u)) {
        if (parent && parent != UINT32_MAX) mach_port_deallocate(mach_task_self_, parent);
        return -1;
    }
    configure_iosurface_bridge(parent);
    *out_port = parent;
    *out_owned = 1;
    return 0;
}

__attribute__((constructor)) static void xsim_metal_host_early_iosurface_init(void)
{
    if (prog_is_xpcproxy()) {
        return;
    }
    (void)ensure_xpc_shmem_provider();
    if (!flag_enabled("XSIM_METAL_HOST_BRIDGE") ||
        flag_enabled("XSIM_METAL_HOST_STANDALONE") ||
        flag_enabled("XSIM_RUNTIME_HOST_INIT") ||
        !target_prog_matches()) {
        return;
    }
    uint32_t parent = 0;
    int owned = 0;
    if (resolve_parent_bootstrap(&parent, &owned) == 0 && owned && parent) {
        mach_port_deallocate(mach_task_self_, parent);
    }
}

static int select_host_mode(xpc_connection_t connection)
{
    struct DlInfo info = {0};
    /* Resolve Apple's libxpc.dylib via _xpc_type_connection rather than
     * enable_interpose.original, which dyld chains to prior adapters. */
    if (!connection || !dladdr(&_xpc_type_connection, &info) || xsim_metal_host_check_xpc_image(info.base) ||
        xpc_get_type(connection) != &_xpc_type_connection) return -1;
    uint32_t *state = (void *)((unsigned char *)connection + 0x40);
    uint32_t *platform = (void *)((unsigned char *)connection + 0xc0);
    if (*state || *platform != 2u) return -1;
    *platform = 0u;
    const char *prog = getprogname();
    printf("Metal host bridge selected original Apple XPC mode0, wire version5 (pid=%d prog=%s)\n",
           getpid(), prog ? prog : "<null>");
    fflush(0);
    return 0;
}

static int xsim_metal_should_intercept_lookup(const char *name, void *caller)
{
    return matches_metal_service(name) &&
           flag_enabled("XSIM_METAL_HOST_BRIDGE") &&
           target_prog_matches() &&
           driver_caller(caller, 0x31b7);
}

static int xsim_metal_should_intercept_create(const char *name, uint64_t flags, void *caller)
{
    return !flags &&
           matches_metal_service(name) &&
           flag_enabled("XSIM_METAL_HOST_BRIDGE") &&
           target_prog_matches() &&
           driver_caller(caller, 0x325e);
}

static int xsim_metal_should_intercept_enable(xpc_connection_t connection, void *caller)
{
    return is_tracked_connection(connection) &&
           flag_enabled("XSIM_METAL_HOST_BRIDGE") &&
           target_prog_matches() &&
           driver_caller(caller, 0x3278);
}

static int xsim_metal_bridged_lookup(uint32_t bootstrap, const char *name, uint32_t *port)
{
    int (*original)(uint32_t, const char *, uint32_t *) =
        ((volatile __typeof__(xsim_metal_lookup_interpose) *)&xsim_metal_lookup_interpose)->original;
    uint32_t parent = 0;
    int owned = 0;
    const char *prog = getprogname();
    if (resolve_parent_bootstrap(&parent, &owned)) {
        printf("Metal host bridge lookup unavailable (no parent bootstrap): pid=%d prog=%s service=%s\n",
               getpid(), prog ? prog : "<null>", name);
        fflush(0);
        return original(bootstrap, name, port);
    }
    int result = xsim_bootstrap_legacy_lookup(parent, name, port);
    printf("Metal host bridge MIG404 lookup: pid=%d prog=%s parent=%u service=%s result=%d port=%u\n",
           getpid(), prog ? prog : "<null>", parent, name, result, port ? *port : 0);
    fflush(0);
    if (owned) mach_port_deallocate(mach_task_self_, parent);
    return result;
}

static xpc_connection_t xsim_metal_create_host_service(const char *name, dispatch_queue_t queue, uint64_t flags)
{
    xpc_connection_t (*original)(const char *, dispatch_queue_t, uint64_t) =
        ((volatile __typeof__(xsim_metal_create_interpose) *)&xsim_metal_create_interpose)->original;
    void (*original_enable)(xpc_connection_t) =
        ((volatile __typeof__(xsim_metal_enable_interpose) *)&xsim_metal_enable_interpose)->original;
    struct DlInfo xpc_info = {0};
    uint32_t parent = 0;
    int owned = 0;
    const char *prog = getprogname();
    if (!dladdr(&_xpc_type_connection, &xpc_info) || xsim_metal_host_check_xpc_image(xpc_info.base) ||
        resolve_parent_bootstrap(&parent, &owned)) {
        printf("Metal host bridge unavailable for pid=%d prog=%s service=%s; forwarding to original\n",
               getpid(), prog ? prog : "<null>", name);
        fflush(0);
        return original(name, queue, flags);
    }
    uint32_t port = 0;
    int result = xsim_bootstrap_legacy_lookup(parent, name, &port);
    if (owned) mach_port_deallocate(mach_task_self_, parent);
    printf("Metal host bridge connect lookup: pid=%d prog=%s service=%s result=%d port=%u\n",
           getpid(), prog ? prog : "<null>", name, result, port);
    fflush(0);
    if (result || !port) return 0;

    xpc_object_t endpoint = xpc_endpoint_create_mach_port_4sim(port);
    if (!endpoint) { mach_port_deallocate(mach_task_self_, port); return 0; }
    xpc_connection_t conn = xpc_connection_create_from_endpoint(endpoint);
    xpc_release(endpoint);
    if (!conn) return 0;
    if (queue) xpc_connection_set_target_queue(conn, queue);
    original_enable(conn);
    if (select_host_mode(conn)) {
        printf("Metal host bridge failed mode0 setup on pid=%d prog=%s conn=%p\n",
               getpid(), prog ? prog : "<null>", conn);
        fflush(0);
        xpc_release(conn);
        return 0;
    }
    track_connection(conn);
    return conn;
}

static void xsim_metal_enable_host_mode(xpc_connection_t connection)
{
    void (*original)(xpc_connection_t) =
        ((volatile __typeof__(xsim_metal_enable_interpose) *)&xsim_metal_enable_interpose)->original;
    original(connection);
    if (consume_tracked_connection(connection) && select_host_mode(connection)) {
        const char *prog = getprogname();
        printf("Metal host bridge refused unexpected connection state on pid=%d prog=%s conn=%p\n",
               getpid(), prog ? prog : "<null>", connection);
        fflush(0);
    }
}

/* Tail-call trampolines preserve the original caller's return address across
 * dyld interpose chains (`XsimIOSurfaceHostSim`, `XsimHIDHostSim`) cleanly
 * on both x86_64 and arm64 without architecture-specific `.S` stubs. */
static int xsim_metal_tramp_lookup(uint32_t bootstrap, const char *name, uint32_t *port)
{
    if (xsim_metal_should_intercept_lookup(name, __builtin_return_address(0))) {
        __attribute__((musttail))
        return xsim_metal_bridged_lookup(bootstrap, name, port);
    }
    int (*original)(uint32_t, const char *, uint32_t *) =
        ((volatile __typeof__(xsim_metal_lookup_interpose) *)&xsim_metal_lookup_interpose)->original;
    __attribute__((musttail))
    return original(bootstrap, name, port);
}

static xpc_connection_t xsim_metal_tramp_create(const char *name, dispatch_queue_t queue, uint64_t flags)
{
    if (xsim_metal_should_intercept_create(name, flags, __builtin_return_address(0))) {
        __attribute__((musttail))
        return xsim_metal_create_host_service(name, queue, flags);
    }
    xpc_connection_t (*original)(const char *, dispatch_queue_t, uint64_t) =
        ((volatile __typeof__(xsim_metal_create_interpose) *)&xsim_metal_create_interpose)->original;
    __attribute__((musttail))
    return original(name, queue, flags);
}

static void xsim_metal_tramp_enable(xpc_connection_t connection)
{
    if (xsim_metal_should_intercept_enable(connection, __builtin_return_address(0))) {
        __attribute__((musttail))
        return xsim_metal_enable_host_mode(connection);
    }
    void (*original)(xpc_connection_t) =
        ((volatile __typeof__(xsim_metal_enable_interpose) *)&xsim_metal_enable_interpose)->original;
    __attribute__((musttail))
    return original(connection);
}
