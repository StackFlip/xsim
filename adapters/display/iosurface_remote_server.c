/* Host CPU implementation of the decoded iOS Simulator IOSurface.Remote
 * requests. XPC and Mach transport are real; MemoryObject uses the explicitly
 * tagged POSIX compatibility contract, rather than Apple's shmem wire type. */
#include "iosurface_cpu.h"
#include "iosurface_osserialize.h"
#include "metal_vulkan_ipc.h"
#include "protocol.h"
#include "xpc_abi.h"
#include "bootstrap_legacy.h"

extern const void *IOSurfaceCreate(const void *);
extern const void *IOSurfaceLookupFromMachPort(uint32_t);
extern uint32_t IOSurfaceCreateMachPort(const void *);
extern uint32_t IOSurfaceGetID(const void *), IOSurfaceGetSeed(const void *);
extern uint32_t IOSurfaceGetPixelFormat(const void *);
extern unsigned long IOSurfaceGetWidth(const void *), IOSurfaceGetHeight(const void *);
extern unsigned long IOSurfaceGetBytesPerRow(const void *), IOSurfaceGetBytesPerElement(const void *), IOSurfaceGetAllocSize(const void *);
extern unsigned long IOSurfaceGetPlaneCount(const void *);
extern unsigned long IOSurfaceGetElementWidth(const void *), IOSurfaceGetElementHeight(const void *);
extern int IOSurfaceLock(const void *, uint32_t, uint32_t *);
extern int IOSurfaceUnlock(const void *, uint32_t, uint32_t *);
extern const void *IOCFUnserializeBinary(const char *, unsigned long, const void *, unsigned long, const void **);
extern unsigned long CFGetTypeID(const void *), CFDictionaryGetTypeID(void), CFStringGetTypeID(void);
extern void CFRelease(const void *);
extern const void *IOCFSerialize(const void *, unsigned long);
extern const unsigned char *CFDataGetBytePtr(const void *);
extern long CFDataGetLength(const void *);
extern void *CFDictionaryCreateMutable(const void *, long, const void *, const void *);
extern const void *CFDictionaryGetValue(const void *, const void *);
extern void CFDictionarySetValue(void *, const void *, const void *);
extern void CFDictionaryRemoveValue(void *, const void *);
extern void CFDictionaryRemoveAllValues(void *);
extern void CFDictionaryApplyFunction(const void *, void (*)(const void *, const void *, void *), void *);
extern const void *CFStringCreateWithCString(const void *, const char *, uint32_t);
extern unsigned char CFStringGetCString(const void *, char *, long, uint32_t);
extern unsigned char CFEqual(const void *, const void *);
extern const void *kCFBooleanTrue;
extern const unsigned char kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks;
extern const unsigned char _xpc_type_data, _xpc_type_uint64;
extern uint64_t xpc_uint64_get_value(xpc_object_t);
extern const char *xpc_dictionary_get_string(xpc_object_t, const char *);
extern _Bool xpc_dictionary_apply(xpc_object_t, _Bool (^)(const char *, xpc_object_t));
extern int usleep(unsigned);
#ifdef XSIM_REMOTE_PROPERTIES_DIAGNOSTIC
extern void CFShow(const void *);
#endif
extern void *IOSurfaceGetBaseAddress(const void *);
extern void *calloc(size_t, size_t);
extern void *realloc(void *, size_t);
extern void free(void *);
extern void *memcpy(void *, const void *, size_t);
extern void *memset(void *, int, size_t);
extern size_t strlen(const char *);
extern char *getenv(const char *);
extern int printf(const char *, ...), fflush(void *), strcmp(const char *, const char *);
extern uint32_t bootstrap_port, mach_task_self_;
extern int bootstrap_register(uint32_t, const char *, uint32_t);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int socket(int, int, int);
extern int connect(int, const void *, unsigned);
extern int setsockopt(int, int, int, const void *, unsigned);
extern long read(int, void *, size_t);
extern long write(int, const void *, size_t);
extern int close(int);
extern int *__error(void);
extern void exit(int) __attribute__((noreturn));
#ifdef XSIM_REMOTE_NAMESPACE_DIAGNOSTIC
extern int bootstrap_look_up(uint32_t, const char *, uint32_t *);
extern int task_get_special_port(uint32_t, int, uint32_t *), getpid(void);
extern int task_set_special_port(uint32_t, int, uint32_t);
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern int pause(void);
extern unsigned getuid(void), geteuid(void);

static void namespace_lookup(const char *stage, uint32_t context,
                             const char *name, uint32_t listener_port)
{
    uint32_t public_port = 0, raw_port = 0, listener_type = 0;
    int public_result = bootstrap_look_up(context, name, &public_port);
    int raw_result = xsim_bootstrap_legacy_lookup(context, name, &raw_port);
    int type_result = mach_port_type(mach_task_self_, listener_port, &listener_type);
    printf("IOSurface.Remote namespace stage=%s pid=%d uid=%u euid=%u context=%u listener=%u type=%d/0x%x public=%d/%u raw=%d/%u same_listener=%d/%d\n",
           stage, getpid(), getuid(), geteuid(), context, listener_port,
           type_result, listener_type, public_result, public_port, raw_result, raw_port,
           !public_result && public_port == listener_port,
           !raw_result && raw_port == listener_port); fflush(0);
    if (public_port) mach_port_deallocate(mach_task_self_, public_port);
    if (raw_port) mach_port_deallocate(mach_task_self_, raw_port);
}
#endif

#define BAD_ARGUMENT 0xe00002c2u
#define UNSUPPORTED 0xe00002c7u
#define NO_MEMORY 0xe00002bdu
#define NOT_FOUND 0xe00002c0u
#define BUSY 0xe00002d5u
#ifndef XSIM_IOSURFACE_POOL_MAX_BYTES
#define XSIM_IOSURFACE_POOL_MAX_BYTES (1024ULL * 1024ULL * 1024ULL)
#endif

#define ALLOC_HASH_BUCKETS 1024u
#define PEER_REF_BUCKETS 64u

struct Peer;
struct Allocation {
    const void *surface;
    struct Allocation *next;
    struct Allocation *id_next;
    struct Allocation *port_next;
    /* write owner/count/options and total read locks across all peers */
    struct xsim_alloc_locks locks;
    uint32_t id, references;
    uint32_t mach_port;
    int cached_state_valid;
    uint32_t cached_state[XSIM_STATE_WORDS];
    struct xsim_surface_memory cached_memory;
    uint64_t bytes;
    uint64_t use_count;
    uint32_t purgeable_state;  /* IOSurfacePurgeableState set via method 13 */
    void *values;              /* CF dictionary set through methods 9, 11 and 12 */
    xpc_object_t attachments;  /* validated bulk attachment fields from method 20 */
};
struct Reference {
    struct Reference *next;
    struct Reference *bucket_next;
    struct Allocation *allocation;
    unsigned count;
    struct xsim_peer_locks locks; /* this peer's recursive read/write depth */
    uint64_t use_count[2];
};
struct Peer {
    xpc_connection_t connection;
    struct Reference *references;
    struct Reference *ref_buckets[PEER_REF_BUCKETS];
};
static struct Allocation *allocations;
static struct Allocation *alloc_id_buckets[ALLOC_HASH_BUCKETS];
static struct Allocation *alloc_port_buckets[ALLOC_HASH_BUCKETS];
static uint64_t allocated_bytes;
static int diagnostic;
static int iosurface_diag; /* XSIM_IOSURFACE_DIAG=1 */
static int quiet_logging;
static const char *g_vulkan_socket = 0;
static int g_gpud_fd = -1;
static unsigned char *g_rb_buf = 0;
static size_t g_rb_cap = 0;

#define DARWIN_EINTR        4
#define DARWIN_AF_UNIX      1
#define DARWIN_SOCK_STREAM  1
#define DARWIN_SOL_SOCKET   0xffff
#define DARWIN_SO_NOSIGPIPE 0x1022

static int gpud_write_all(int fd, const void *buf, size_t len)
{
    const unsigned char *p = buf;
    size_t off = 0;
    while (off < len) {
        long n = write(fd, p + off, len - off);
        if (n < 0) {
            if (*__error() == DARWIN_EINTR) continue;
            return -1;
        }
        if (n == 0) return -1;
        off += (size_t)n;
    }
    return 0;
}

static int gpud_read_all(int fd, void *buf, size_t len)
{
    unsigned char *p = buf;
    size_t off = 0;
    while (off < len) {
        long n = read(fd, p + off, len - off);
        if (n < 0) {
            if (*__error() == DARWIN_EINTR) continue;
            return -1;
        }
        if (n == 0) return -1;
        off += (size_t)n;
    }
    return 0;
}

static int gpud_connect(const char *sock_path)
{
    if (!sock_path || !sock_path[0]) return -1;
    size_t len = strlen(sock_path);
    struct {
        unsigned char sun_len;
        unsigned char sun_family;
        char sun_path[104];
    } addr;
    if (len >= sizeof(addr.sun_path)) return -1;
    int fd = socket(DARWIN_AF_UNIX, DARWIN_SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    if (setsockopt(fd, DARWIN_SOL_SOCKET, DARWIN_SO_NOSIGPIPE, &one, sizeof(one)) != 0) {
        close(fd);
        return -1;
    }
    memset(&addr, 0, sizeof(addr));
    addr.sun_len = (unsigned char)(len + 3);
    addr.sun_family = DARWIN_AF_UNIX;
    memcpy(addr.sun_path, sock_path, len + 1);
    if (connect(fd, &addr, addr.sun_len) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static void sync_gpu_surface_to_cpu_if_dirty(struct Allocation *a)
{
    if (!a || !a->surface || !g_vulkan_socket || !xsim_iosurface_get_gpu_dirty(a->surface)) {
        return;
    }
    unsigned long height = IOSurfaceGetHeight(a->surface);
    unsigned long bpr = IOSurfaceGetBytesPerRow(a->surface);
    unsigned long alloc_size = IOSurfaceGetAllocSize(a->surface);
    if (height == 0 || bpr == 0 || height > SIZE_MAX / bpr) {
        printf("IOSurface.Remote lazy_readback_error id=%u reason=size_overflow h=%lu bpr=%lu\n",
               a->id, height, bpr);
        fflush(0);
        return;
    }
    size_t want = (size_t)height * (size_t)bpr;
    if ((alloc_size > 0 && want > (size_t)alloc_size) || want > XSIM_MVH_MAX_RESP_PAYLOAD) {
        printf("IOSurface.Remote lazy_readback_error id=%u reason=size_bounds want=%zu alloc=%lu\n",
               a->id, want, alloc_size);
        fflush(0);
        return;
    }
    if (want > g_rb_cap) {
        unsigned char *grown = realloc(g_rb_buf, want);
        if (!grown) {
            printf("IOSurface.Remote lazy_readback_error id=%u reason=oom want=%zu\n", a->id, want);
            fflush(0);
            return;
        }
        g_rb_buf = grown;
        g_rb_cap = want;
    }

    struct XsimMvhReq req;
    memset(&req, 0, sizeof(req));
    req.magic = XSIM_MVH_MAGIC;
    req.op = XSIM_MVH_OP_READBACK_IOSURFACE;
    req.arg0 = (uint64_t)a->id;
    req.arg1 = (uint64_t)want;
    req.arg2 = (uint64_t)bpr;

    struct XsimMvhResp resp;
    int ok = 0;
    for (int attempt = 0; attempt < 2; ++attempt) {
        if (g_gpud_fd < 0) {
            g_gpud_fd = gpud_connect(g_vulkan_socket);
            if (g_gpud_fd < 0) {
                continue;
            }
        }
        memset(&resp, 0, sizeof(resp));
        if (gpud_write_all(g_gpud_fd, &req, sizeof(req)) != 0 ||
            gpud_read_all(g_gpud_fd, &resp, sizeof(resp)) != 0 ||
            resp.magic != XSIM_MVH_MAGIC) {
            close(g_gpud_fd);
            g_gpud_fd = -1;
            continue;
        }
        size_t keep = (size_t)resp.payload_len <= want ? (size_t)resp.payload_len : want;
        if (keep > 0 && gpud_read_all(g_gpud_fd, g_rb_buf, keep) != 0) {
            close(g_gpud_fd);
            g_gpud_fd = -1;
            continue;
        }
        size_t rem = (size_t)resp.payload_len - keep;
        unsigned char drain[4096];
        while (rem > 0) {
            size_t chunk = rem < sizeof(drain) ? rem : sizeof(drain);
            if (gpud_read_all(g_gpud_fd, drain, chunk) != 0) {
                close(g_gpud_fd);
                g_gpud_fd = -1;
                rem = 1;
                break;
            }
            rem -= chunk;
        }
        if (g_gpud_fd < 0) continue;
        ok = 1;
        break;
    }

    if (!ok || resp.status != 0) {
        printf("IOSurface.Remote lazy_readback_error id=%u ok=%d status=%u\n",
               a->id, ok, (unsigned)resp.status);
        fflush(0);
        return;
    }
    if (resp.payload_len > 0u) {
        size_t copy_len = (size_t)resp.payload_len <= want ? (size_t)resp.payload_len : want;
        void *base = IOSurfaceGetBaseAddress(a->surface);
        if (!base) {
            printf("IOSurface.Remote lazy_readback_error id=%u reason=null_base\n", a->id);
            fflush(0);
            return;
        }
        memcpy(base, g_rb_buf, copy_len);
    }
    xsim_iosurface_set_gpu_dirty(a->surface, 0u);
}

static void release_gpu_surface_if_dirty(struct Allocation *a)
{
    if (!a || !a->surface || !g_vulkan_socket || !xsim_iosurface_get_gpu_dirty(a->surface)) {
        return;
    }
    struct XsimMvhReq req;
    memset(&req, 0, sizeof(req));
    req.magic = XSIM_MVH_MAGIC;
    req.op = XSIM_MVH_OP_RELEASE_IOSURFACE;
    req.arg0 = (uint64_t)a->id;

    struct XsimMvhResp resp;
    for (int attempt = 0; attempt < 2; ++attempt) {
        if (g_gpud_fd < 0) {
            g_gpud_fd = gpud_connect(g_vulkan_socket);
            if (g_gpud_fd < 0) {
                continue;
            }
        }
        memset(&resp, 0, sizeof(resp));
        if (gpud_write_all(g_gpud_fd, &req, sizeof(req)) != 0 ||
            gpud_read_all(g_gpud_fd, &resp, sizeof(resp)) != 0 ||
            resp.magic != XSIM_MVH_MAGIC ||
            resp.payload_len != 0u) {
            close(g_gpud_fd);
            g_gpud_fd = -1;
            continue;
        }
        break;
    }
    xsim_iosurface_set_gpu_dirty(a->surface, 0u);
}

static struct Allocation *find(uint32_t id)
{
    for (struct Allocation *a = alloc_id_buckets[id & (ALLOC_HASH_BUCKETS - 1u)]; a; a = a->id_next) {
        if (a->id == id) return a;
    }
    return 0;
}

static struct Allocation *find_by_mach_port(uint32_t port)
{
    if (!port) return 0;
    for (struct Allocation *a = alloc_port_buckets[port & (ALLOC_HASH_BUCKETS - 1u)]; a; a = a->port_next) {
        if (a->mach_port == port) return a;
    }
    return 0;
}

static void link_allocation(struct Allocation *a)
{
    a->next = allocations;
    allocations = a;
    uint32_t b = a->id & (ALLOC_HASH_BUCKETS - 1u);
    a->id_next = alloc_id_buckets[b];
    alloc_id_buckets[b] = a;
    allocated_bytes += a->bytes;
}

static void register_allocation_port(struct Allocation *a, uint32_t port)
{
    if (!a || !port || a->mach_port == port) return;
    if (a->mach_port) return;
    a->mach_port = port;
    uint32_t b = port & (ALLOC_HASH_BUCKETS - 1u);
    a->port_next = alloc_port_buckets[b];
    alloc_port_buckets[b] = a;
}

static void unlink_allocation(struct Allocation *a)
{
    struct Allocation **link = &allocations;
    while (*link && *link != a) link = &(*link)->next;
    if (*link == a) *link = a->next;

    uint32_t ib = a->id & (ALLOC_HASH_BUCKETS - 1u);
    struct Allocation **ilink = &alloc_id_buckets[ib];
    while (*ilink && *ilink != a) ilink = &(*ilink)->id_next;
    if (*ilink == a) *ilink = a->id_next;

    if (a->mach_port) {
        uint32_t pb = a->mach_port & (ALLOC_HASH_BUCKETS - 1u);
        struct Allocation **plink = &alloc_port_buckets[pb];
        while (*plink && *plink != a) plink = &(*plink)->port_next;
        if (*plink == a) *plink = a->port_next;
        a->mach_port = 0;
    }
    allocated_bytes -= a->bytes;
}

static struct Reference *reference(struct Peer *peer, struct Allocation *allocation)
{
    if (!allocation) return 0;
    uint32_t b = allocation->id & (PEER_REF_BUCKETS - 1u);
    for (struct Reference *r = peer->ref_buckets[b]; r; r = r->bucket_next) {
        if (r->allocation == allocation) return r;
    }
    return 0;
}

static int add_reference(struct Peer *peer, struct Allocation *allocation)
{
    struct Reference *r = reference(peer, allocation);
    if (!r) {
        r = calloc(1, sizeof(*r));
        if (!r) return -1;
        r->allocation = allocation;
        r->next = peer->references;
        peer->references = r;
        uint32_t b = allocation->id & (PEER_REF_BUCKETS - 1u);
        r->bucket_next = peer->ref_buckets[b];
        peer->ref_buckets[b] = r;
    }
    ++r->count; ++allocation->references;
    return 0;
}

static void release_reference(struct Peer *peer, struct Reference *r)
{
    struct Allocation *a = r->allocation;
    if (--r->count == 0) {
        uint64_t held = r->use_count[0] + r->use_count[1];
        a->use_count = a->use_count > held ? a->use_count - held : 0;
        struct Reference **link = &peer->references;
        while (*link != r) link = &(*link)->next;
        *link = r->next;
        uint32_t b = a->id & (PEER_REF_BUCKETS - 1u);
        struct Reference **blink = &peer->ref_buckets[b];
        while (*blink != r) blink = &(*blink)->bucket_next;
        *blink = r->bucket_next;
        free(r);
    }
    if (--a->references == 0) {
        unlink_allocation(a);
        release_gpu_surface_if_dirty(a);
        if (a->values) CFRelease(a->values);
        if (a->attachments) xpc_release(a->attachments);
        CFRelease(a->surface); free(a);
    }
}

/* Values and bulk attachments are surface metadata kept by this host. The
 * request and reply keys follow the original simulator IOSurface client:
 * _IOSurfaceClientSetValue (method 9) serializes {key, value} or
 * {isSetValues: true, value: dictionary}; _IOSurfaceClientCopyAllValues (10)
 * deserializes the reply's PropertiesDictionary; _IOSurfaceClientRemoveValue
 * sends PropertyKey (11) or nothing for all values (12). */
static const void *key_string, *value_string, *set_values_string;

static void *values(struct Allocation *a)
{
    if (!a->values) a->values = CFDictionaryCreateMutable(0, 0, &kCFTypeDictionaryKeyCallBacks,
                                                          &kCFTypeDictionaryValueCallBacks);
    return a->values;
}

static void merge_value(const void *key, const void *value, void *target)
{
    CFDictionarySetValue(target, key, value);
}

static uint32_t set_value(struct Allocation *a, xpc_object_t request)
{
    size_t length = 0;
    const char *data = xpc_dictionary_get_data(request, "PropertiesDictionary", &length);
    if (!data || !length || length > 65536) return BAD_ARGUMENT;
    const void *update = xsim_osserialize_unserialize_cf(data, length);
    if (!update && !xsim_osser_has_binary_sig(data, length)) {
        const void *error = 0;
        update = IOCFUnserializeBinary(data, length, 0, 0, &error);
        if (error) CFRelease(error);
    }
    if (!update) return BAD_ARGUMENT;
    uint32_t result = BAD_ARGUMENT;
    if (CFGetTypeID(update) == CFDictionaryGetTypeID()) {
        const void *key = CFDictionaryGetValue(update, key_string);
        const void *value = CFDictionaryGetValue(update, value_string);
        const void *set_all = CFDictionaryGetValue(update, set_values_string);
        if (key && value && CFGetTypeID(key) == CFStringGetTypeID()) {
            if (!values(a)) result = NO_MEMORY;
            else { CFDictionarySetValue(a->values, key, value); result = 0; }
        } else if (!key && set_all && CFEqual(set_all, kCFBooleanTrue) && value &&
                   CFGetTypeID(value) == CFDictionaryGetTypeID()) {
            if (!values(a)) result = NO_MEMORY;
            else { CFDictionaryApplyFunction(value, merge_value, a->values); result = 0; }
        }
    }
    CFRelease(update);
    return result;
}

static uint32_t copy_values(struct Allocation *a, xpc_object_t reply)
{
    if (!a->values || !reply) return 0;
    const void *data = xsim_osserialize_serialize_cf(a->values);
    if (!data) data = IOCFSerialize(a->values, 1);
    if (!data) return NO_MEMORY;
    xpc_dictionary_set_data(reply, "PropertiesDictionary", CFDataGetBytePtr(data),
                            (size_t)CFDataGetLength(data));
    CFRelease(data);
    return 0;
}

static uint32_t remove_value(struct Allocation *a, xpc_object_t request, int all)
{
    if (all) { if (a->values) CFDictionaryRemoveAllValues(a->values); return 0; }
    const char *name = xpc_dictionary_get_string(request, "PropertyKey");
    if (!name) return BAD_ARGUMENT;
    const void *key = CFStringCreateWithCString(0, name, 0x08000100u);
    if (!key) return NO_MEMORY;
    if (a->values) CFDictionaryRemoveValue(a->values, key);
    CFRelease(key);
    return 0;
}

/* Field names, XPC types and exact data lengths from the original client's
 * _ioSurfaceSerializeBulkAttachmentsToXPCDictionary. Method 20 stores the
 * fields present in the request; method 21 returns every stored field. */
static const char *const bulk_data[] = {"CleanAperture", "PixelAspectRatio", "MasteringDisplayColorVolume",
                                        "GammaLevel", "EDRFactor", "ContentLightLevelInfo"};
static const size_t bulk_data_length[] = {0x28, 0x18, 0x20, 8, 8, 8};
static const char *const bulk_number[] = {"FieldCount", "FieldDetail", "YCbCrMatrixIndex", "ColorPrimariesIndex",
                                          "TransferFunctionIndex", "ChromaLocationTopField",
                                          "ChromaLocationBottomField", "ChromaSubsampling", "PremultipliedAlpha"};
#define BULK_DATA_COUNT (sizeof(bulk_data) / sizeof(*bulk_data))
#define BULK_NUMBER_COUNT (sizeof(bulk_number) / sizeof(*bulk_number))

static uint32_t set_attachments(struct Allocation *a, xpc_object_t request)
{
    for (unsigned i = 0; i < BULK_DATA_COUNT; ++i) {
        xpc_object_t field = xpc_dictionary_get_value(request, bulk_data[i]);
        size_t length = 0;
        if (field && (xpc_get_type(field) != &_xpc_type_data ||
                      !xpc_dictionary_get_data(request, bulk_data[i], &length) ||
                      length != bulk_data_length[i])) return BAD_ARGUMENT;
    }
    for (unsigned i = 0; i < BULK_NUMBER_COUNT; ++i) {
        xpc_object_t field = xpc_dictionary_get_value(request, bulk_number[i]);
        if (field && xpc_get_type(field) != &_xpc_type_uint64) return BAD_ARGUMENT;
    }
    if (!a->attachments && !(a->attachments = xpc_dictionary_create(0, 0, 0))) return NO_MEMORY;
    for (unsigned i = 0; i < BULK_DATA_COUNT + BULK_NUMBER_COUNT; ++i) {
        const char *name = i < BULK_DATA_COUNT ? bulk_data[i] : bulk_number[i - BULK_DATA_COUNT];
        xpc_object_t field = xpc_dictionary_get_value(request, name);
        if (field) xpc_dictionary_set_value(a->attachments, name, field);
    }
    return 0;
}

static uint32_t copy_attachments(struct Allocation *a, xpc_object_t reply)
{
    if (!a->attachments || !reply) return 0;
    for (unsigned i = 0; i < BULK_DATA_COUNT + BULK_NUMBER_COUNT; ++i) {
        const char *name = i < BULK_DATA_COUNT ? bulk_data[i] : bulk_number[i - BULK_DATA_COUNT];
        xpc_object_t field = xpc_dictionary_get_value(a->attachments, name);
        if (field) xpc_dictionary_set_value(reply, name, field);
    }
    return 0;
}

/* CoreVideo asks for the colour matrix (method 26) before it stores a new one. Without an answer it stores
 * nothing, and video that names BT.709 is shown with the matrix of BT.601. */
static uint32_t copy_matrix(struct Allocation *a, xpc_object_t reply)
{
    uint64_t matrix = a->attachments ? xpc_dictionary_get_uint64(a->attachments, "YCbCrMatrixIndex") : 0;
    if (reply) xpc_dictionary_set_uint64(reply, "YCbCrMatrixIndex", matrix);
    return 0;
}

static int ensure_cached_state(struct Allocation *a)
{
    if (a->cached_state_valid) return 0;
    if (xsim_iosurface_copy_memory(a->surface, &a->cached_memory)) return -1;
    memset(a->cached_state, 0, sizeof(a->cached_state));
    a->cached_state[XSIM_STATE_ID] = a->id;
    a->cached_state[XSIM_STATE_ALLOC_SIZE] = (uint32_t)IOSurfaceGetAllocSize(a->surface);
    a->cached_state[XSIM_STATE_WIDTH] = (uint32_t)IOSurfaceGetWidth(a->surface);
    a->cached_state[XSIM_STATE_HEIGHT] = (uint32_t)IOSurfaceGetHeight(a->surface);
    a->cached_state[XSIM_STATE_BYTES_PER_ROW] = (uint32_t)IOSurfaceGetBytesPerRow(a->surface);
    a->cached_state[XSIM_STATE_PIXEL_OFFSET] = a->cached_memory.pixel_offset;
    a->cached_state[XSIM_STATE_PIXEL_FORMAT] = IOSurfaceGetPixelFormat(a->surface);
    /* PlaneCount > 0 makes the client fetch each plane through Method 6. */
    a->cached_state[XSIM_STATE_PLANE_COUNT] = (uint32_t)IOSurfaceGetPlaneCount(a->surface);
    a->cached_state[XSIM_STATE_BYTES_PER_ELEMENT] = (uint32_t)IOSurfaceGetBytesPerElement(a->surface);
    a->cached_state[XSIM_STATE_ELEMENT_WIDTH] = (uint32_t)IOSurfaceGetElementWidth(a->surface);
    a->cached_state[XSIM_STATE_ELEMENT_HEIGHT] = (uint32_t)IOSurfaceGetElementHeight(a->surface);
    a->cached_state_valid = 1;
    return 0;
}

static void state(xpc_object_t reply, struct Allocation *a)
{
    if (!reply) return;
    if (ensure_cached_state(a)) return;
    /* Exact decoded state offsets. Unknown fields remain zero; planes are
     * served by Method 6. This is a CPU-backed allocation. */
    a->cached_state[XSIM_STATE_SEED] = IOSurfaceGetSeed(a->surface);
    xpc_dictionary_set_data(reply, "SurfaceState", a->cached_state, sizeof(a->cached_state));
}

static uint32_t memory_reply(xpc_object_t reply, struct Allocation *a)
{
    if (ensure_cached_state(a)) return BAD_ARGUMENT;
    if (!reply) return 0;
    xpc_object_t descriptor = xpc_dictionary_create(0, 0, 0);
    if (!descriptor) return NO_MEMORY;
    xpc_dictionary_set_uint64(descriptor, "XsimPOSIXSharedMemory", 1);
    xpc_dictionary_set_string(descriptor, "Name", a->cached_memory.name);
    xpc_dictionary_set_uint64(descriptor, "Length", a->cached_memory.mapping_bytes);
    xpc_dictionary_set_value(reply, "MemoryObject", descriptor);
    xpc_release(descriptor);
    state(reply, a);
    return 0;
}

static void copy_creation_property(const void *key, const void *value, void *target)
{
    if (!key || !value || CFGetTypeID(key) != CFStringGetTypeID()) return;
    char name[256];
    if (CFStringGetCString(key, name, (long)sizeof(name), 0x08000100u)) {
        static const char *const geometry_keys[] = {
            "IOSurfaceWidth",
            "IOSurfaceHeight",
            "IOSurfaceBytesPerElement",
            "IOSurfaceBytesPerRow",
            "IOSurfaceAllocSize",
            "IOSurfacePixelFormat",
            "IOSurfaceElementWidth",
            "IOSurfaceElementHeight",
            "IOSurfacePlaneInfo",
            "IOSurfaceMemoryRegion",
            "IOSurfaceIsGlobal",
            "IOSurfaceCacheMode",
            "IOSurfacePixelSizeCastingAllowed",
            "IOSurfaceSubsampling",
            "IOSurfaceAddress",
            "IOSurfaceName",
            "IOSurfacePoolName",
            "IOSurfaceOffset",
        };
        for (unsigned i = 0; i < sizeof(geometry_keys) / sizeof(*geometry_keys); ++i) {
            if (!strcmp(name, geometry_keys[i])) return;
        }
    }
    CFDictionarySetValue(target, key, value);
}

static void diag_keys(const char *what, struct Peer *peer, xpc_object_t request, uint64_t method)
{
    if (!iosurface_diag) return;
    printf("IOSurface.Remote diag %s peer=%p method=%llu keys=", what, (void *)peer,
           (unsigned long long)method);
    if (request && xpc_get_type(request) == &_xpc_type_dictionary) {
        xpc_dictionary_apply(request, ^_Bool(const char *key, xpc_object_t value) {
            (void)value;
            printf("%s,", key);
            return 1;
        });
    }
    printf("\n"); fflush(0);
}

static const void *client_address_string;

static uint32_t create_or_lookup(struct Peer *peer, xpc_object_t request, xpc_object_t reply)
{
    const void *surface = 0;
    const void *creation_properties = 0;
    struct Allocation *a = 0;
    xpc_object_t property = xpc_dictionary_get_value(request, "PropertiesDictionary");
    if (xpc_dictionary_get_value(request, "ClientProvidedShmem")) {
        diag_keys("create_unsupported reason=ClientProvidedShmem", peer, request, 2);
        return UNSUPPORTED;
    }
    if (property) {
        size_t length = 0;
        const char *data = xpc_dictionary_get_data(request, "PropertiesDictionary", &length);
#ifdef XSIM_REMOTE_PROPERTIES_DIAGNOSTIC
        printf("IOSurface.Remote allocation request properties_length=%llu serialized_hex=",
               (unsigned long long)length);
        if (data && length <= 65536)
            for (size_t i = 0; i < length; ++i) printf("%02x", (unsigned char)data[i]);
        printf("\n"); fflush(0);
#endif
        if (!data || !length || length > 65536) {
            diag_keys("create_rejected reason=PropertiesDictionary_length", peer, request, 2);
            return BAD_ARGUMENT;
        }
        const void *error = 0;
        const void *properties = xsim_osserialize_unserialize_cf(data, length);
        if (!properties && !xsim_osser_has_binary_sig(data, length)) {
            properties = IOCFUnserializeBinary(data, length, 0, 0, &error);
        }
#ifdef XSIM_REMOTE_PROPERTIES_DIAGNOSTIC
        printf("IOSurface.Remote allocation decode properties=%p error=%p\n", properties, error); fflush(0);
        if (properties) CFShow(properties);
        if (error) CFShow(error);
#endif
        if (error) CFRelease(error);
        if (!properties) {
            diag_keys("create_rejected reason=PropertiesDictionary_unserialize", peer, request, 2);
            return BAD_ARGUMENT;
        }
        if (CFGetTypeID(properties) == CFDictionaryGetTypeID() &&
            CFDictionaryGetValue(properties, client_address_string)) {
            /* A client address names another process's memory; never map it. */
            diag_keys("create_unsupported reason=IOSurfaceClientAddress", peer, request, 2);
            CFRelease(properties);
            return UNSUPPORTED;
        }
        if (CFGetTypeID(properties) == CFDictionaryGetTypeID()) {
            surface = IOSurfaceCreate(properties);
            creation_properties = properties;
        } else {
            CFRelease(properties);
        }
#ifdef XSIM_REMOTE_PROPERTIES_DIAGNOSTIC
        printf("IOSurface.Remote allocation original_host_IOSurfaceCreate_return=%p dictionary=%d\n",
               surface, creation_properties != 0); fflush(0);
#endif
        if (!surface) {
            int was_dictionary = creation_properties != 0;
            if (creation_properties) CFRelease(creation_properties);
            /* The IOSurface port logs the decoded geometry and the exact
             * reason as "IOSurface diag create_rejected" on stderr. */
            diag_keys(was_dictionary ? "create_rejected reason=IOSurfaceCreate"
                                     : "create_rejected reason=PropertiesDictionary_not_dictionary",
                      peer, request, 2);
            return BAD_ARGUMENT;
        }
    } else if (xpc_dictionary_get_value(request, "LookupID")) {
        uint64_t id = xpc_dictionary_get_uint64(request, "LookupID");
        if (id > UINT32_MAX || !(a = find((uint32_t)id))) {
            diag_keys("lookup_not_found reason=LookupID", peer, request, 2);
            return NOT_FOUND;
        }
    } else {
        uint32_t port = xpc_dictionary_copy_mach_send(request, "MachPort");
        if (!port) {
            diag_keys("lookup_invalid_machport", peer, request, 2);
            return BAD_ARGUMENT;
        }
        a = find_by_mach_port(port);
        if (a) {
            mach_port_deallocate(mach_task_self_, port);
        } else {
            surface = IOSurfaceLookupFromMachPort(port);
            mach_port_deallocate(mach_task_self_, port);
            if (!surface) {
                diag_keys("lookup_not_found reason=MachPort", peer, request, 2);
                return NOT_FOUND;
            }
            a = find(IOSurfaceGetID(surface));
            if (a) { CFRelease(surface); surface = 0; }
        }
    }
    if (!a) {
        struct xsim_surface_memory memory;
        if (xsim_iosurface_copy_memory(surface, &memory) ||
            memory.mapping_bytes > XSIM_IOSURFACE_POOL_MAX_BYTES ||
            allocated_bytes > XSIM_IOSURFACE_POOL_MAX_BYTES - memory.mapping_bytes) {
            if (creation_properties) CFRelease(creation_properties);
            CFRelease(surface); return NO_MEMORY;
        }
        a = calloc(1, sizeof(*a));
        if (!a) {
            if (creation_properties) CFRelease(creation_properties);
            CFRelease(surface); return NO_MEMORY;
        }
        a->surface = surface; a->id = IOSurfaceGetID(surface); a->bytes = memory.mapping_bytes;
        a->cached_memory = memory;
        (void)ensure_cached_state(a);
        if (creation_properties) {
            if (!values(a)) {
                CFRelease(creation_properties);
                CFRelease(a->surface);
                free(a);
                return NO_MEMORY;
            }
            CFDictionaryApplyFunction(creation_properties, copy_creation_property, a->values);
            CFRelease(creation_properties);
            creation_properties = 0;
        }
        link_allocation(a);
    }
    if (creation_properties) CFRelease(creation_properties);
    if (add_reference(peer, a)) {
        if (!a->references) {
            unlink_allocation(a);
            if (a->values) CFRelease(a->values);
            CFRelease(a->surface); free(a);
        }
        return NO_MEMORY;
    }
    uint32_t result = memory_reply(reply, a);
    if (result) release_reference(peer, reference(peer, a));
    return result;
}

static uint32_t handle_set_purgeable(struct Allocation *a, xpc_object_t request, xpc_object_t reply)
{
    xpc_object_t state_obj = xpc_dictionary_get_value(request, "NewState");
    if (!state_obj || xpc_get_type(state_obj) != &_xpc_type_uint64) return BAD_ARGUMENT;
    uint64_t new_state = xpc_uint64_get_value(state_obj);
    if (new_state > 3) return BAD_ARGUMENT;
    uint32_t old_state = a->purgeable_state;
    if (new_state != 3) a->purgeable_state = (uint32_t)new_state;
    if (reply) xpc_dictionary_set_uint64(reply, "OldState", old_state);
    return 0;
}

static uint32_t handle_use_count(struct Allocation *a, struct Reference *r, uint64_t method,
                                 xpc_object_t request, xpc_object_t reply)
{
    if (method == 17) {
        if (reply) xpc_dictionary_set_bool(reply, "IsInUse", a->use_count > 0);
        return 0;
    }
    uint64_t cat = 0;
    if (method == 22 || method == 23) {
        xpc_object_t cat_obj = xpc_dictionary_get_value(request, "Category");
        if (!cat_obj || xpc_get_type(cat_obj) != &_xpc_type_uint64) return BAD_ARGUMENT;
        cat = xpc_uint64_get_value(cat_obj);
        if (cat >= 2) return BAD_ARGUMENT;
    }
    if (method == 15 || method == 22) {
        ++r->use_count[cat];
        ++a->use_count;
        return 0;
    }
    if (r->use_count[cat] > 0) {
        --r->use_count[cat];
        if (a->use_count > 0) --a->use_count;
    }
    return 0;
}

static uint32_t handle(struct Peer *peer, xpc_object_t request, xpc_object_t reply, uint64_t *method_out)
{
    xpc_object_t method_obj = xpc_dictionary_get_value(request, "Method");
    if (!method_obj || xpc_get_type(method_obj) != &_xpc_type_uint64) return BAD_ARGUMENT;
    uint64_t method = xpc_uint64_get_value(method_obj);
    if (method_out) *method_out = method;
    if (method == 0) {
        if (xpc_dictionary_get_value(request, "XsimFinish") && (!diagnostic || allocated_bytes))
            return BAD_ARGUMENT;
        /* Masks and bounds decoded from the client's property accessors.
         * No client-memory, planar, Metal or event capabilities are advertised. */
        if (reply) {
            uint32_t limits[10] = {1, 4095, 63, XSIM_FRAME_MAX_BYTES,
                                  XSIM_FRAME_MAX_DIMENSION, XSIM_FRAME_MAX_DIMENSION, 0, 0, 0, 0};
            xpc_dictionary_set_data(reply, "Limits", limits, sizeof(limits));
        }
        return 0;
    }
    if (method == 2) return create_or_lookup(peer, request, reply);
    if (method != 3 && method != 4 && method != 5 && method != 6 &&
        (method < 9 || method > 17) && (method < 20 || method > 23) && method != 26) {
        diag_keys("unsupported_method", peer, request, method);
        return UNSUPPORTED;
    }
    uint64_t id = xpc_dictionary_get_uint64(request, "SurfaceID");
    struct Allocation *a = id <= UINT32_MAX ? find((uint32_t)id) : 0;
    struct Reference *r = a ? reference(peer, a) : 0;
    if (!a || !r) return NOT_FOUND;
    if (method == 3) {
        if (r->locks.read_count || r->locks.write_count) return BUSY;
        release_reference(peer, r); return 0;
    }
    if (method == 6) {
        xpc_object_t plane_obj = xpc_dictionary_get_value(request, "PlaneIndex");
        if (!plane_obj || xpc_get_type(plane_obj) != &_xpc_type_uint64) return BAD_ARGUMENT;
        uint64_t plane_index = xpc_uint64_get_value(plane_obj);
        if (plane_index > UINT32_MAX) return BAD_ARGUMENT;
        struct xsim_surface_plane plane;
        if (ensure_cached_state(a) || xsim_iosurface_copy_plane(a->surface, (uint32_t)plane_index, &plane))
            return BAD_ARGUMENT;
        if (reply) {
            struct xsim_plane_state ps;
            xsim_plane_state_fill(&ps, &plane, a->cached_memory.pixel_offset);
            xpc_dictionary_set_data(reply, "PlaneState", &ps, sizeof(ps));
        }
        return 0;
    }
    if (method == 9) return set_value(a, request);
    if (method == 10) return copy_values(a, reply);
    if (method == 11 || method == 12) return remove_value(a, request, method == 12);
    if ((method >= 15 && method <= 17) || method == 22 || method == 23)
        return handle_use_count(a, r, method, request, reply);
    if (method == 20) return set_attachments(a, request);
    if (method == 21) return copy_attachments(a, reply);
    if (method == 26) return copy_matrix(a, reply);
    if (method == 13) return handle_set_purgeable(a, request, reply);
    if (method == 14) {
        if (!reply) return 0;
        uint32_t port = IOSurfaceCreateMachPort(a->surface);
        if (!port) return NO_MEMORY;
        register_allocation_port(a, port);
        xpc_dictionary_set_mach_send(reply, "MachPort", port);
        mach_port_deallocate(mach_task_self_, port);
        return 0;
    }
    uint64_t options = xpc_dictionary_get_uint64(request, "Options");
    uint32_t eff_opts = (uint32_t)(options & 3u);
    if (options & ~3ull) {
        diag_keys("lock_unlock_extra_options", peer, request, method);
    }
    uint32_t seed = 0, result;
    if (method == 4) {
        int check = xsim_ledger_check_lock(&a->locks, &r->locks, peer, eff_opts);
        if (check == XSIM_LEDGER_BUSY) {
            result = BUSY;
        } else if (check != XSIM_LEDGER_OK) {
            result = BAD_ARGUMENT;
        } else {
            result = (uint32_t)xsim_iosurface_try_lock(a->surface, eff_opts, &seed);
            if (!result) {
                if (!(eff_opts & 2u)) sync_gpu_surface_to_cpu_if_dirty(a);
                xsim_ledger_commit_lock(&a->locks, &r->locks, peer, eff_opts);
            }
        }
    } else {
        uint32_t unlock_opts = eff_opts;
        if (xsim_ledger_resolve_unlock(&r->locks, eff_opts, &unlock_opts) != XSIM_LEDGER_OK) {
            result = BAD_ARGUMENT;
        } else {
            if (iosurface_diag && (unlock_opts & 1u) != (eff_opts & 1u)) {
                printf("IOSurface.Remote diag unlock_mode_fallback id=%u peer=%p req=0x%x eff=0x%x\n",
                       a->id, (void *)peer, eff_opts, unlock_opts);
                fflush(0);
            }
            result = (uint32_t)IOSurfaceUnlock(a->surface, unlock_opts, &seed);
            if (!result) xsim_ledger_commit_unlock(&a->locks, &r->locks, unlock_opts);
        }
    }
    if (result && iosurface_diag) {
        printf("IOSurface.Remote diag method=%llu id=%u peer=%p opts=0x%llx r_rw=%u/%u a_rw=%u/%u res=0x%x\n",
               (unsigned long long)method, a->id, (void *)peer, (unsigned long long)options,
               r->locks.read_count, r->locks.write_count,
               a->locks.total_reads, a->locks.write_count, result);
        fflush(0);
    }
    if (!result && reply) state(reply, a);
    return result;
}

static void event(struct Peer *peer, xpc_object_t request)
{
#ifdef XSIM_REMOTE_NAMESPACE_DIAGNOSTIC
    printf("IOSurface.Remote peer callback dictionary=%d connection=%d\n",
           xpc_get_type(request) == &_xpc_type_dictionary,
           xpc_get_type(request) == &_xpc_type_connection); fflush(0);
#endif
    if (xpc_get_type(request) != &_xpc_type_dictionary) {
        while (peer->references) {
            struct Reference *r = peer->references;
            struct Allocation *a = r->allocation;
            while (r->locks.read_count > 0) {
                IOSurfaceUnlock(a->surface, 1u, 0);
                xsim_ledger_commit_unlock(&a->locks, &r->locks, 1u);
            }
            while (r->locks.write_count > 0) {
                uint32_t write_opts = a->locks.write_options & 2u;
                IOSurfaceUnlock(a->surface, write_opts, 0);
                xsim_ledger_commit_unlock(&a->locks, &r->locks, write_opts);
            }
            release_reference(peer, r);
        }
        /* XPC may deliver both interruption and invalidation. Its finalizer
         * frees the peer only after the retained event block is disposed. */
        return;
    }
    xpc_object_t reply = xpc_dictionary_create_reply(request);
    uint64_t method = UINT64_MAX;
    uint32_t result = handle(peer, request, reply, &method);
    if (reply) xpc_dictionary_set_uint64(reply, "ErrorCode", result);
    if (!quiet_logging || result != 0 || diagnostic) {
        printf("IOSurface.Remote method=%llu result=0x%x allocations=%llu\n",
               (unsigned long long)(method == UINT64_MAX ? xpc_dictionary_get_uint64(request, "Method") : method),
               result,
               (unsigned long long)allocated_bytes); fflush(0);
    }
    /* Asynchronous releases carry no send-once reply port. Sending only when
     * create_reply succeeds avoids manufacturing an unsolicited event. */
    if (reply) {
        xpc_connection_send_message(peer->connection, reply);
        xpc_release(reply);
    }
    if (!result && diagnostic && xpc_dictionary_get_uint64(request, "XsimFinish") == 1) {
        printf("IOSurface.Remote diagnostic cleanup complete\n"); fflush(0);
        xpc_connection_send_barrier(peer->connection, ^{ exit(0); });
    }
}

int main(int argc, char **argv)
{
    const char *name = "com.apple.IOSurface.Remote";
    iosurface_diag = xsim_iosurface_diag_enabled();
    const char *quiet_env = getenv("XSIM_IOSURFACE_QUIET");
    if (quiet_env && quiet_env[0] && strcmp(quiet_env, "0") != 0) quiet_logging = 1;
    for (int i = 1; i < argc; ++i) {
        if (!strcmp(argv[i], "--service") && i + 1 < argc) {
            name = argv[++i];
        } else if (!strcmp(argv[i], "--diagnostic")) {
            diagnostic = 1;
        } else if (!strcmp(argv[i], "--quiet")) {
            quiet_logging = 1;
        } else if (!strcmp(argv[i], "--vulkan-socket") && i + 1 < argc) {
            g_vulkan_socket = argv[++i];
        } else {
            printf("Usage: iosurface-remote-server [--service name] [--diagnostic] [--quiet] [--vulkan-socket path]\n");
            return 2;
        }
    }
    key_string = CFStringCreateWithCString(0, "key", 0x08000100u);
    value_string = CFStringCreateWithCString(0, "value", 0x08000100u);
    set_values_string = CFStringCreateWithCString(0, "isSetValues", 0x08000100u);
    client_address_string = CFStringCreateWithCString(0, "IOSurfaceClientAddress", 0x08000100u);
    if (!key_string || !value_string || !set_values_string || !client_address_string) return 3;
    dispatch_queue_t queue = dispatch_queue_create("org.xsim.IOSurface.Remote", 0);
    xpc_connection_t listener = xpc_connection_create(0, queue);
    if (!listener) return 3;
    xpc_object_t endpoint = xpc_endpoint_create(listener);
    uint32_t port = xpc_endpoint_copy_listener_port_4sim(endpoint);
    uint32_t registration_context = 0;
    int context_result;
#ifdef XSIM_REMOTE_NAMESPACE_DIAGNOSTIC
    if (getenv("XSIM_REMOTE_REGISTER_INHERITED_CONTEXT"))
        context_result = task_get_special_port(mach_task_self_, 4, &registration_context);
    else
#endif
        context_result = xsim_bootstrap_host_context(bootstrap_port, &registration_context);
    int registration_result = context_result ? context_result :
        port ? bootstrap_register(registration_context, name, port) : 4;
#ifdef XSIM_REMOTE_NAMESPACE_DIAGNOSTIC
    uint32_t repeated_context = 0;
    int repeated_result = xsim_bootstrap_legacy_user_context(bootstrap_port, &repeated_context);
    printf("IOSurface.Remote registration context=%u acquired=%d register=%d repeated=%d/%u same_context=%d\n",
           registration_context, context_result, registration_result,
           repeated_result, repeated_context,
           !repeated_result && repeated_context == registration_context); fflush(0);
    if (!registration_result) namespace_lookup("registered", registration_context, name, port);
    if (!repeated_result) namespace_lookup("reacquired", repeated_context, name, port);
    if (!registration_result && getenv("XSIM_REMOTE_EXPORT_BOOTSTRAP_CONTEXT")) {
        int selected_result = task_set_special_port(mach_task_self_, 4, registration_context);
        printf("IOSurface.Remote exported own task context=%u result=%d\n",
               registration_context, selected_result); fflush(0);
        if (selected_result) return 5;
    }
    if (repeated_context) mach_port_deallocate(mach_task_self_, repeated_context);
#endif
    if (registration_context) mach_port_deallocate(mach_task_self_, registration_context);
    if (registration_result) return 4;
    mach_port_deallocate(mach_task_self_, port); xpc_release(endpoint);
    xpc_connection_set_event_handler(listener, ^(xpc_object_t connection) {
#ifdef XSIM_REMOTE_NAMESPACE_DIAGNOSTIC
        printf("IOSurface.Remote listener callback connection=%d dictionary=%d\n",
               xpc_get_type(connection) == &_xpc_type_connection,
               xpc_get_type(connection) == &_xpc_type_dictionary); fflush(0);
#endif
        if (xpc_get_type(connection) != &_xpc_type_connection) return;
        struct Peer *peer = calloc(1, sizeof(*peer));
        if (!peer) { xpc_connection_cancel(connection); return; }
        peer->connection = connection;
        xpc_connection_set_context(connection, peer);
        xpc_connection_set_finalizer_f(connection, free);
        xpc_connection_set_target_queue(connection, queue);
        xpc_connection_set_event_handler(connection, ^(xpc_object_t request) { event(peer, request); });
        xpc_connection_activate(connection);
    });
    xpc_connection_activate(listener);
#ifdef XSIM_REMOTE_NAMESPACE_DIAGNOSTIC
    uint32_t dedicated = 0, global_service = 0, owned_service = 0, active_context = 0;
    int task_result = task_get_special_port(mach_task_self_, 4, &dedicated);
    int global_result = bootstrap_look_up(bootstrap_port, name, &global_service);
    int owned_result = task_result ? task_result : bootstrap_look_up(dedicated, name, &owned_service);
    printf("IOSurface.Remote actual namespace pid=%d uid=%u euid=%u task=%u global=%u dedicated=%u task_result=%d global_lookup=%d/%u owned_lookup=%d/%u\n",
           getpid(), getuid(), geteuid(), mach_task_self_, bootstrap_port, dedicated, task_result,
           global_result, global_service, owned_result, owned_service); fflush(0);
    if (global_service) mach_port_deallocate(mach_task_self_, global_service);
    if (owned_service) mach_port_deallocate(mach_task_self_, owned_service);
    int active_result = task_result ? task_result :
        xsim_bootstrap_legacy_user_context(dedicated, &active_context);
    printf("IOSurface.Remote activated context=%d/%u\n", active_result, active_context); fflush(0);
    if (!active_result) namespace_lookup("activated", active_context, name, port);
    if (active_context) mach_port_deallocate(mach_task_self_, active_context);
    if (dedicated) mach_port_deallocate(mach_task_self_, dedicated);
#endif
    printf("IOSurface.Remote ready as %s with POSIX compatibility storage\n", name); fflush(0);
#ifdef XSIM_REMOTE_NAMESPACE_DIAGNOSTIC
    if (getenv("XSIM_REMOTE_MAIN_WAIT")) {
        printf("IOSurface.Remote diagnostic main waiting through public pause\n"); fflush(0);
        for (;;) pause();
    }
#endif
    dispatch_main();
}
