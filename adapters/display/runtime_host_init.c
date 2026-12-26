/* Configure real host endpoints before an original Simulator child main.
 * The child keeps its original bootstrap namespace. No standalone fallback
 * is permitted. Existing adapters retain actual parent send references. */
#include "apple_image.h"
#include "bootstrap_legacy.h"
#include "bootstrap_retry.h"
#include "screen_protocol.h"

extern uint32_t mach_task_self_;
extern int task_get_special_port(uint32_t, int, uint32_t *);
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern int mach_port_get_refs(uint32_t, uint32_t, int, uint32_t *);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern void *dlopen(const char *, int), *dlsym(void *, const char *);
extern const char *getenv(const char *), *getprogname(void);
extern int getpid(void), printf(const char *, ...), fflush(void *), *__error(void);
extern unsigned getuid(void), geteuid(void);
extern void _exit(int);

static int ready, attempted, last_result;
static void (*clear_surface)(void), (*clear_hid)(void), (*clear_metal)(void), (*set_sfb)(uint32_t);

int xsim_runtime_host_status(void) { return ready ? 7 : 0; }
int xsim_runtime_host_result(void) { return last_result; }

/* The arm64 and x86_64 slices of the same Apple libraries, by UUID and offset. */
#if defined(__aarch64__)
#define XPC_UUID "ff603b08461e35c482e63ad8e5d12848"
#define SFB_UUID "87dccce5fd793976919452f6c46a74d1"
enum { XPC_LOOKUP = 0x1894c, XPC_LOOKUP_BYTES = 32, SFB_SET_PORT = 0x97a0, SFB_GET_PORT = 0x9838 };
#else
#define XPC_UUID "5c74d94fa65c39d3823c1f19b994db3d"
#define SFB_UUID "2558e10ed0373bedabcdf81a7285e6c9"
enum { XPC_LOOKUP = 0x161ca, XPC_LOOKUP_BYTES = 32, SFB_SET_PORT = 0x9533, SFB_GET_PORT = 0x95a0 };
#endif

/* Read the stack-guard pointer address that the checked preamble of Apple's
 * bootstrap_look_up loads, or 0 when the code is not that preamble. */
#if defined(__aarch64__)
static uint64_t lookup_guard_address(const unsigned char *lookup, uint64_t address)
{
    uint32_t code[8];
    for (unsigned i = 0; i < 8; ++i)
        code[i] = (uint32_t)lookup[i * 4] | (uint32_t)lookup[i * 4 + 1] << 8 |
                  (uint32_t)lookup[i * 4 + 2] << 16 | (uint32_t)lookup[i * 4 + 3] << 24;
    /* sub sp; stp x29, x30; add x29; adrp x8; ldr x8, [x8, #n]; ldr x8, [x8]; stur x8; stp xzr, xzr */
    if (code[0] != 0xd100c3ffu || code[1] != 0xa9027bfdu || code[2] != 0x910083fdu ||
        (code[3] & 0x9f00001fu) != 0x90000008u || (code[4] & 0xffc003ffu) != 0xf9400108u ||
        code[5] != 0xf9400108u || code[6] != 0xf81f83a8u || code[7] != 0xa900ffffu) return 0;
    uint64_t pages = (uint64_t)(code[3] >> 29 & 3u) | (uint64_t)(code[3] >> 5 & 0x7ffffu) << 2;
    if (pages & 0x100000u) pages |= ~(uint64_t)0x1fffff; /* Sign-extend the 21-bit page count. */
    return ((address + 12u) & ~(uint64_t)0xfff) + (pages << 12) + (code[4] >> 10 & 0xfffu) * 8u;
}
#else
static uint64_t lookup_guard_address(const unsigned char *lookup, uint64_t address)
{
    static const unsigned char prefix[11] = {
        0x55,0x48,0x89,0xe5,0x48,0x83,0xec,0x20,0x48,0x8b,0x05
    };
    static const unsigned char suffix[17] = {
        0x48,0x8b,0x00,0x48,0x89,0x45,0xf8,0x0f,0x57,0xc0,0x4c,0x8d,0x45,0xe0,0x41,0x0f,0x29
    };
    for (unsigned i = 0; i < sizeof(prefix); ++i)
        if (lookup[i] != prefix[i]) return 0;
    for (unsigned i = 0; i < sizeof(suffix); ++i)
        if (lookup[15u + i] != suffix[i]) return 0;
    uint32_t displacement = (uint32_t)lookup[11] | ((uint32_t)lookup[12] << 8) |
                            ((uint32_t)lookup[13] << 16) | ((uint32_t)lookup[14] << 24);
    int64_t target = (int64_t)(address + 15u) + (int32_t)displacement;
    return target < 0 ? 0 : (uint64_t)target;
}
#endif

static int equal(const char *a, const char *b)
{
    if (!a || !b) return 0;
    while (*a && *a == *b) { ++a; ++b; }
    return *a == *b;
}

static int segname_equals(const unsigned char *seg, const char *expected)
{
    size_t i = 0;
    for (; i < 16 && expected[i]; ++i) {
        if (seg[i] != (unsigned char)expected[i]) return 0;
    }
    return expected[i] == 0 && (i == 16 || seg[i] == 0);
}

static int uuid_equals(const unsigned char *uuid, const char *expected)
{
    static const char hex[] = "0123456789abcdef";
    for (unsigned i = 0; i < 16; ++i)
        if (expected[i * 2] != hex[uuid[i] >> 4] || expected[i * 2 + 1] != hex[uuid[i] & 15]) return 0;
    return 1;
}

/* Verify Apple's original libxpc.dylib UUID and bootstrap_look_up preamble
 * across both standalone (__TEXT.vmaddr=0) and dyld_sim shared-cache
 * (split __TEXT/__DATA_CONST) layouts without rewriting Apple binaries. */
int xsim_runtime_host_check_xpc_lookup_gate(const void *base, const unsigned char **lookup_out)
{
    if (lookup_out) *lookup_out = 0;
    if (!base) return -1;
    const uint32_t *header = base;
    if (header[0] != 0xfeedfacfu || header[1] != XSIM_APPLE_IMAGE_CPUTYPE ||
        header[4] > 256 || header[5] > 1048576) return -1;
    const unsigned char *image = base;
    size_t cursor = 32, end = cursor + header[5];
    int found_uuid = 0, have_text = 0, have_data_const = 0;
    uint64_t text_vmaddr = 0, text_vmsize = 0, dc_vmaddr = 0, dc_vmsize = 0;
    uint32_t text_prot = 0;
    for (uint32_t i = 0; i < header[4]; ++i) {
        if (cursor + 8 > end) return -1;
        const uint32_t *command = (const void *)(image + cursor);
        if (command[1] < 8 || cursor + command[1] > end) return -1;
        if (command[0] == 0x1bu && command[1] == 24) {
            found_uuid = uuid_equals(image + cursor + 8, XPC_UUID);
        } else if (command[0] == 0x19u && command[1] >= 72) {
            const uint64_t *segment = (const void *)(image + cursor + 24);
            uint32_t initprot = *(const uint32_t *)(image + cursor + 60);
            if (segname_equals(image + cursor + 8, "__TEXT")) {
                have_text = 1;
                text_vmaddr = segment[0];
                text_vmsize = segment[1];
                text_prot = initprot;
            } else if (segname_equals(image + cursor + 8, "__DATA_CONST")) {
                have_data_const = 1;
                dc_vmaddr = segment[0];
                dc_vmsize = segment[1];
            }
        }
        cursor += command[1];
    }
    if (!found_uuid || !have_text || !have_data_const) return -1;
    if (!(text_prot & 4u) || text_vmsize < (uint64_t)XPC_LOOKUP + XPC_LOOKUP_BYTES) return -1;

    const unsigned char *lookup = image + XPC_LOOKUP;
    uint64_t target = lookup_guard_address(lookup, text_vmaddr + XPC_LOOKUP);
    if (target < dc_vmaddr || dc_vmsize < 8 || target - dc_vmaddr > dc_vmsize - 8) return -1;

    if (lookup_out) *lookup_out = lookup;
    return 0;
}

/* Load the screen library and find the calls that hand it the server port. xsim's own library says which messages it
 * speaks. Any other library must be the exact Apple image whose setter was checked. */
static int open_screen_library(uint32_t (**get_port)(void))
{
    const char *path = getenv("SIMULATOR_FRAMEBUFFER_FRAMEWORK");
    if (!path || path[0] != '/') return 22;
    void *library = dlopen(path, 2);
    if (!library) return 45;
    void *setter = dlsym(library, "_SFBSetServerPort"), *getter = dlsym(library, "_SFBGetServerPort");
    if (!setter || !getter) return 45;
    const uint32_t *own_version = dlsym(library, "xsim_screen_version");
    if (own_version) {
        if (*own_version != XSIM_SCREEN_VERSION) return 45;
    } else {
        struct xsim_dl_info info = {0};
        if (!dladdr(setter, &info) || !xsim_apple_image_uuid(setter, SFB_UUID) ||
            (uintptr_t)setter - (uintptr_t)info.base != SFB_SET_PORT ||
            (uintptr_t)getter - (uintptr_t)info.base != SFB_GET_PORT) return 45;
    }
    set_sfb = setter;
    *get_port = getter;
    return 0;
}

int xsim_runtime_host_initialize(void)
{
    if (ready) return 0;
    if (attempted) return last_result ? last_result : 16;
    attempted = 1;
    uint32_t child = 0, parent = 0, server = 0, after = 0, type = 0;
    uint32_t refs_before = 0, refs_configured = 0;
    int surface_configured = 0, hid_configured = 0, sfb_configured = 0;
    int result = 0;
    const char *phase = "adapter_api";
    int (*use_surface)(uint32_t) = dlsym((void *)(intptr_t)-2, "xsim_iosurface_host_use_parent_port");
    int (*use_hid)(uint32_t) = dlsym((void *)(intptr_t)-2, "xsim_hid_host_use_parent_port");
    int (*use_metal)(uint32_t) = dlsym((void *)(intptr_t)-2, "xsim_metal_host_use_parent_port");
    void (*release_metal)(void) = dlsym((void *)(intptr_t)-2, "xsim_metal_host_clear_parent_port");
    int (*use_xpc)(const char *) = dlsym((void *)(intptr_t)-2, "xsim_xpc_shmem_use_provider");
    clear_surface = dlsym((void *)(intptr_t)-2, "xsim_iosurface_host_clear_parent_port");
    clear_hid = dlsym((void *)(intptr_t)-2, "xsim_hid_host_clear_parent_port");
    if (!use_surface || !use_hid || !use_xpc || !clear_surface || !clear_hid) { result = 45; goto done; }

    phase = "original_xpc_image";
    void *xpc = dlopen("/usr/lib/system/libxpc.dylib", 2);
    void *dictionary_type = xpc ? dlsym(xpc, "_xpc_type_dictionary") : 0;
    struct xsim_dl_info info = {0};
    const unsigned char *lookup = 0;
    if (!dictionary_type || !dladdr(dictionary_type, &info) ||
        !xsim_apple_image_uuid(dictionary_type, XPC_UUID) ||
        xsim_runtime_host_check_xpc_lookup_gate(info.base, &lookup)) { result = 45; goto done; }
    /* An inserted HID adapter interposes bootstrap_look_up. Read the original
     * export from this UUID-checked image so the canonical child lookup always
     * executes Apple's actual modern bootstrap implementation. */
    int (*original_lookup)(uint32_t, const char *, uint32_t *) = (void *)(uintptr_t)lookup;
    phase = "original_xpc_shmem_provider";
    if (use_xpc("/usr/lib/system/libxpc.dylib")) { result = *__error(); goto done; }

    phase = "child_bootstrap";
    result = task_get_special_port(mach_task_self_, 4, &child);
    if (result || !child) { if (!result) result = 15; goto done; }
    phase = "original_parent_endpoint_lookup";
    result = xsim_retry_lookup(original_lookup, child, "com.apple.CoreSimulator.host.bootstrap_port", &parent, 25000000U);
    printf("Runtime host initializer original endpoint lookup: pid=%d uid=%u euid=%u child=%u result=%d parent=%u UUID=" XPC_UUID "\n",
           getpid(), getuid(), geteuid(), child, result, parent); fflush(0);
    if (result || !parent) { if (!result) result = 15; goto done; }
    phase = "actual_parent_send_right";
    result = mach_port_type(mach_task_self_, parent, &type);
    if (result || !(type & 0x10000)) { if (!result) result = 17; goto done; }
    result = mach_port_get_refs(mach_task_self_, parent, 0, &refs_before);
    if (result) goto done;

    phase = "iosurface_parent_configuration";
    result = use_surface(parent);
    if (result) goto done;
    surface_configured = 1;
    phase = "hid_parent_configuration";
    result = use_hid(parent);
    if (result) goto done;
    hid_configured = 1;
    /* An absent or already configured Metal bridge can still use its lazy lookup. */
    if (use_metal && release_metal && !use_metal(parent)) clear_metal = release_metal;
    result = mach_port_get_refs(mach_task_self_, parent, 0, &refs_configured);
    if (result) goto done;

    phase = "original_sfb_image";
    uint32_t (*get_sfb)(void) = 0;
    result = open_screen_library(&get_sfb);
    if (result) goto done;
    phase = "actual_sfb_host_lookup";
    result = xsim_retry_lookup(xsim_bootstrap_legacy_lookup, parent, "com.apple.CoreSimulator.SimFramebufferServer", &server, 25000000U);
    if (result || !server) { if (!result) result = 15; goto done; }
    result = mach_port_type(mach_task_self_, server, &type);
    if (result || !(type & 0x10000)) { if (!result) result = 17; goto done; }
    /* The original setter returns before unlock when given its current port.
     * Initialization calls it exactly once, before original consumer startup. */
    phase = "original_sfb_setter";
    set_sfb(server);
    sfb_configured = 1;
    if (get_sfb() != server) { result = 15; goto done; }
    phase = "child_namespace_unchanged";
    result = task_get_special_port(mach_task_self_, 4, &after);
    if (result || after != child) { if (!result) result = 15; goto done; }
    printf("Runtime host initializer configured actual authorities: pid=%d parent=%u refs_before=%u refs_after_adapters=%u sfb=%u child_before=%u child_after=%u unchanged=1; rendering_and_input_verified=0\n",
           getpid(), parent, refs_before, refs_configured, server, child, after); fflush(0);
    ready = 1;

done:
    if (result) {
        if (sfb_configured) set_sfb(0);
        if (clear_metal) clear_metal();
        if (hid_configured) clear_hid();
        if (surface_configured) clear_surface();
    }
    if (server) mach_port_deallocate(mach_task_self_, server);
    if (parent) mach_port_deallocate(mach_task_self_, parent);
    if (after) mach_port_deallocate(mach_task_self_, after);
    if (child) mach_port_deallocate(mach_task_self_, child);
    last_result = result;
    printf("Runtime host initializer completed: pid=%d phase=%s result=%d ready_mask=%d\n",
           getpid(), phase, result, xsim_runtime_host_status()); fflush(0);
    return result;
}

/* This explicit cleanup API is for bounded authority probes after consumers
 * finish. Injected original daemons retain their configuration for task life. */
void xsim_runtime_host_clear(void)
{
    if (!ready) return;
    set_sfb(0);
    if (clear_metal) clear_metal();
    clear_hid(); clear_surface(); ready = 0;
}

extern _Bool dyld_shared_cache_some_image_overridden(void);

static _Bool xsim_dyld_shared_cache_some_image_overridden(void)
{
    return 0;
}

__attribute__((used, section("__DATA,__interpose")))
static const struct {
    const void *replacement;
    const void *replacee;
} xsim_dyld_overridden_interpose = {
    (const void *)xsim_dyld_shared_cache_some_image_overridden,
    (const void *)dyld_shared_cache_some_image_overridden,
};

__attribute__((constructor)) static void configure_runtime_child(void)
{
    if (equal(getprogname(), "xpcproxy_sim")) return;
    const char *enabled = getenv("XSIM_RUNTIME_HOST_INIT");
    if (!enabled || equal(enabled, "0")) return;
    int result = equal(enabled, "1") ? xsim_runtime_host_initialize() : 22;
    if (result) {
        printf("Runtime host initializer required initialization failed: result=%d exit=78\n", result); fflush(0);
        _exit(78);
    }
}
