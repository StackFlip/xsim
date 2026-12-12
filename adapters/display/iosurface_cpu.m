/* CPU storage for the IOSurface operations needed by a framebuffer bridge.
 * This is a Linux/Darling port, not Apple's IOSurface implementation. POSIX
 * shared memory stores the pixels. An opaque Mach-port RPC provides access
 * to that allocation without Darling's unsafe memory-entry stub. */
#include "protocol.h"
#include "iosurface_cpu.h"
#include <stdint.h>

@interface NSObject {
    Class isa;
}
+ (id)alloc;
+ (id)self;
- (id)init;
- (id)retain;
- (oneway void)release;
- (void)dealloc;
@end
@class NSString;

extern uint32_t mach_task_self_;
extern int mach_port_allocate(uint32_t, int, uint32_t *);
extern int mach_port_insert_right(uint32_t, uint32_t, uint32_t, int);
extern int mach_port_mod_refs(uint32_t, uint32_t, int, int);
extern int mach_port_move_member(uint32_t, uint32_t, uint32_t);
extern int mach_port_request_notification(uint32_t, uint32_t, int, uint32_t, uint32_t, int, uint32_t *);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern uint32_t mach_reply_port(void);
extern int mach_msg(void *, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern int pthread_create(unsigned long *, const void *, void *(*)(void *), void *);
extern int pthread_detach(unsigned long);
extern int shm_open(const char *, int, unsigned);
extern int shm_unlink(const char *);
extern int ftruncate(int, int64_t);
extern int close(int);
extern void *mmap(void *, unsigned long, int, int, int, int64_t);
extern int munmap(void *, unsigned long);
extern int snprintf(char *, unsigned long, const char *, ...);
extern const void *CFDictionaryGetValue(const void *, const void *);
extern unsigned long CFGetTypeID(const void *);
extern unsigned long CFNumberGetTypeID(void);
extern unsigned char CFNumberGetValue(const void *, int, void *);
extern int getpid(void);
extern int usleep(unsigned);
extern int atexit(void (*)(void));
extern int dprintf(int, const char *, ...);
extern int *__error(void);
extern uint64_t mach_absolute_time(void);
extern int mach_timebase_info(void *);
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern int mach_port_get_refs(uint32_t, uint32_t, int, uint32_t *);
extern unsigned long CFDictionaryGetTypeID(void);
extern unsigned long CFArrayGetTypeID(void);
extern long CFArrayGetCount(const void *);
extern const void *CFArrayGetValueAtIndex(const void *, long);
extern char *getenv(const char *);
extern int strcmp(const char *, const char *);

const void *kIOSurfaceWidth = @"IOSurfaceWidth";
const void *kIOSurfaceHeight = @"IOSurfaceHeight";
const void *kIOSurfaceBytesPerRow = @"IOSurfaceBytesPerRow";
const void *kIOSurfaceBytesPerElement = @"IOSurfaceBytesPerElement";
const void *kIOSurfacePixelFormat = @"IOSurfacePixelFormat";
const void *kIOSurfaceAllocSize = @"IOSurfaceAllocSize";
const void *kIOSurfaceElementWidth = @"IOSurfaceElementWidth";
const void *kIOSurfaceElementHeight = @"IOSurfaceElementHeight";
const void *kIOSurfacePlaneInfo = @"IOSurfacePlaneInfo";
const void *kIOSurfacePlaneWidth = @"IOSurfacePlaneWidth";
const void *kIOSurfacePlaneHeight = @"IOSurfacePlaneHeight";
const void *kIOSurfacePlaneBytesPerRow = @"IOSurfacePlaneBytesPerRow";
const void *kIOSurfacePlaneOffset = @"IOSurfacePlaneOffset";
const void *kIOSurfacePlaneSize = @"IOSurfacePlaneSize";
const void *kIOSurfacePlaneBytesPerElement = @"IOSurfacePlaneBytesPerElement";
const void *kIOSurfacePlaneElementWidth = @"IOSurfacePlaneElementWidth";
const void *kIOSurfacePlaneElementHeight = @"IOSurfacePlaneElementHeight";
static const void *const kClientAddress = @"IOSurfaceClientAddress";

#define XSIM_SURFACE_MAGIC 0x53535358u
#define XSIM_SURFACE_PAGE 4096u
#define XSIM_IOR_BAD_ARGUMENT ((int)0xe00002c2u)
#define XSIM_IOR_BUSY ((int)0xe00002d5u)
#define XSIM_IOR_TIMEOUT ((int)0xe00002d6u)

struct SurfaceStorage {
    uint32_t magic, version, width, height, stride, format;
    uint64_t mapping_bytes;
    uint32_t id, seed, locked;
    /* This word occupies the version-1 header's former tail padding. Older
     * readers retain every field offset and ignore it. Zero in an older
     * allocation means the original stride*height size. */
    uint32_t allocation_bytes;
};
_Static_assert(sizeof(struct SurfaceStorage) == 48, "preserve shared surface header size");
_Static_assert(__builtin_offsetof(struct SurfaceStorage, allocation_bytes) == 44,
               "allocation size uses only reserved header padding");

/* Header page: the version-1 fields and GPU-dirty word keep their offsets.
 * The layout record lives in formerly unused page bytes; a zero magic marks
 * a legacy packed allocation whose geometry derives from the pixel format. */
struct SurfaceHeaderPage {
    struct SurfaceStorage storage;
    uint32_t gpu_dirty;
    uint32_t reserved[3];
    struct xsim_surface_layout layout;
};
_Static_assert(__builtin_offsetof(struct SurfaceHeaderPage, gpu_dirty) == 48, "GPU dirty word offset");
_Static_assert(__builtin_offsetof(struct SurfaceHeaderPage, layout) == 64, "layout record offset");
_Static_assert(sizeof(struct SurfaceHeaderPage) <= XSIM_SURFACE_PAGE, "header fits its page");

static uint64_t storage_allocation_bytes(const struct SurfaceStorage *s)
{
    return s->allocation_bytes ? s->allocation_bytes : (uint64_t)s->stride * s->height;
}

/* A legacy header has no layout record: packed, format-derived geometry. */
static void effective_layout(const struct SurfaceHeaderPage *page, struct xsim_surface_layout *out)
{
    if (page->layout.magic == XSIM_SURFACE_LAYOUT_MAGIC) { *out = page->layout; return; }
    *out = (struct xsim_surface_layout){0};
    out->bytes_per_element = xsim_surface_format_bpe(page->storage.format);
    out->element_width = 1;
    out->element_height = 1;
}

int xsim_iosurface_diag_enabled(void)
{
    static int state = -1;
    int value = __atomic_load_n(&state, __ATOMIC_RELAXED);
    if (value < 0) {
        const char *env = getenv("XSIM_IOSURFACE_DIAG");
        value = env && env[0] && strcmp(env, "0") != 0;
        __atomic_store_n(&state, value, __ATOMIC_RELAXED);
    }
    return value;
}

static void fourcc_text(uint32_t code, char out[5])
{
    for (unsigned i = 0; i < 4; ++i) {
        char c = (char)(code >> (24 - 8 * i));
        out[i] = c >= 0x20 && c < 0x7f ? c : '.';
    }
    out[4] = 0;
}

struct MachHeader { uint32_t bits, size, remote, local, voucher; int32_t id; };
struct LookupRequest { struct MachHeader header; uint32_t magic, version; };
struct LookupReply { struct MachHeader header; uint32_t magic, length; char name[100]; };
static int mark_surface_port_deferred(uint32_t port, unsigned char unlink_on_reap);
static void unregister_surface_port(uint32_t port);
static void *serve_surface_set(void *context);

@interface IOSurface : NSObject {
@public
    struct SurfaceStorage *_storage;
    uint64_t _mappingBytes;
    uint32_t _memoryPort;
    /* Recursive lock depth held by this object; at most one read slot of
     * the shared rwlock word (_storage->locked) is taken per object. */
    uint32_t _readLockCount;
    uint32_t _writeLockCount;
    volatile int _lockGuard;
    unsigned char _ownsStorage;
    unsigned char _portRegistered;
    char _sharedName[100];
}
- (id)initWithProperties:(const void *)properties;
- (id)initWithMachPort:(uint32_t)port;
- (unsigned long)_cfTypeID;
- (unsigned long)width;
- (unsigned long)height;
- (unsigned long)bytesPerRow;
- (unsigned long)bytesPerElement;
- (uint32_t)pixelFormat;
- (void *)baseAddress;
- (int)tryLockWithOptions:(uint32_t)options seed:(uint32_t *)seed;
- (int)lockWithOptions:(uint32_t)options seed:(uint32_t *)seed;
- (int)unlockWithOptions:(uint32_t)options seed:(uint32_t *)seed;
@end

static uint32_t nextID;

static void cleanup_process_storage(void)
{
    /* Opaque port workers can retain owners until process exit. Remove only
     * this process's generated names then; existing peer mappings stay valid. */
    uint32_t last = __atomic_load_n(&nextID, __ATOMIC_RELAXED);
    for (uint32_t i = 1; i && i <= last; ++i) {
        char name[100];
        snprintf(name, sizeof(name), "/xsim-iosurface-%d-%u", getpid(), i);
        shm_unlink(name);
    }
}

__attribute__((constructor)) static void install_storage_cleanup(void)
{ atexit(cleanup_process_storage); }

static int number(const void *properties, const void *key, uint32_t *value, int required)
{
    const void *raw = CFDictionaryGetValue(properties, key);
    if (!raw) return !required;
    int64_t decoded;
    if (CFGetTypeID(raw) != CFNumberGetTypeID() ||
        !CFNumberGetValue(raw, 4, &decoded) || decoded < 0 || decoded > UINT32_MAX)
        return 0;
    *value = (uint32_t)decoded;
    return 1;
}

static int storage_valid(const struct SurfaceHeaderPage *page)
{
    const struct SurfaceStorage *storage = &page->storage;
    uint64_t allocationBytes = storage_allocation_bytes(storage);
    if (storage->magic != XSIM_SURFACE_MAGIC || storage->version != 1 ||
        !storage->width || !storage->height ||
        storage->width > XSIM_FRAME_MAX_DIMENSION || storage->height > XSIM_FRAME_MAX_DIMENSION ||
        !allocationBytes || allocationBytes > XSIM_FRAME_MAX_BYTES ||
        storage->mapping_bytes < XSIM_SURFACE_PAGE + allocationBytes ||
        storage->mapping_bytes > XSIM_FRAME_MAX_BYTES + XSIM_SURFACE_PAGE ||
        (storage->mapping_bytes % XSIM_SURFACE_PAGE)) return 0;
    struct xsim_surface_layout layout;
    effective_layout(page, &layout);
    if (page->layout.magic != XSIM_SURFACE_LAYOUT_MAGIC) layout.magic = XSIM_SURFACE_LAYOUT_MAGIC;
    return xsim_layout_valid(&layout, storage->width, storage->height, storage->stride, allocationBytes);
}

static struct SurfaceHeaderPage *surface_page(const struct SurfaceStorage *storage)
{
    return (struct SurfaceHeaderPage *)(uintptr_t)storage;
}

/* Decodes the creation dictionary. A non-zero return is a rejection reason. */
static const char *parse_plane(const void *dict, struct xsim_surface_request *req, uint32_t i)
{
    struct xsim_surface_plane *p = &req->planes[i];
    if (!dict || CFGetTypeID(dict) != CFDictionaryGetTypeID()) return "IOSurfacePlaneInfo entry is not a dictionary";
    if (!number(dict, kIOSurfacePlaneWidth, &p->width, 0) ||
        !number(dict, kIOSurfacePlaneHeight, &p->height, 0) ||
        !number(dict, kIOSurfacePlaneBytesPerRow, &p->bytes_per_row, 0) ||
        !number(dict, kIOSurfacePlaneOffset, &p->offset, 0) ||
        !number(dict, kIOSurfacePlaneSize, &p->size, 0) ||
        !number(dict, kIOSurfacePlaneBytesPerElement, &p->bytes_per_element, 0) ||
        !number(dict, kIOSurfacePlaneElementWidth, &req->plane_element_width[i], 0) ||
        !number(dict, kIOSurfacePlaneElementHeight, &req->plane_element_height[i], 0))
        return "non-numeric IOSurfacePlaneInfo property";
    if (CFDictionaryGetValue(dict, kIOSurfacePlaneOffset)) req->plane_offset_mask |= 1u << i;
    return 0;
}

static const char *parse_request(const void *properties, struct xsim_surface_request *req)
{
    *req = (struct xsim_surface_request){0};
    req->pixel_format = XSIM_FRAME_BGRA;
    req->has_bytes_per_element = CFDictionaryGetValue(properties, kIOSurfaceBytesPerElement) != 0;
    req->has_client_address = CFDictionaryGetValue(properties, kClientAddress) != 0;
    if (!number(properties, kIOSurfaceWidth, &req->width, 1) ||
        !number(properties, kIOSurfaceHeight, &req->height, 1)) return "missing or non-numeric width/height";
    if (!number(properties, kIOSurfaceBytesPerRow, &req->bytes_per_row, 0) ||
        !number(properties, kIOSurfacePixelFormat, &req->pixel_format, 0) ||
        !number(properties, kIOSurfaceBytesPerElement, &req->bytes_per_element, 0) ||
        !number(properties, kIOSurfaceElementWidth, &req->element_width, 0) ||
        !number(properties, kIOSurfaceElementHeight, &req->element_height, 0) ||
        !number(properties, kIOSurfaceAllocSize, &req->alloc_size, 0)) return "non-numeric geometry property";
    /* Client-provided memory is another process's address: never read it. */
    if (req->has_client_address) return "IOSurfaceClientAddress unsupported";
    const void *info = CFDictionaryGetValue(properties, kIOSurfacePlaneInfo);
    if (!info) return 0;
    req->has_plane_info = 1;
    if (CFGetTypeID(info) != CFArrayGetTypeID()) return "IOSurfacePlaneInfo is not an array";
    long count = CFArrayGetCount(info);
    req->plane_count = count <= 0 ? 0u : count > 0xffffL ? 0xffffu : (uint32_t)count;
    for (uint32_t i = 0; i < req->plane_count && i < XSIM_SURFACE_MAX_PLANES; ++i) {
        const char *why = parse_plane(CFArrayGetValueAtIndex(info, (long)i), req, i);
        if (why) return why;
    }
    return 0;
}

static void diag_reject(const struct xsim_surface_request *r, const char *why)
{
    if (!xsim_iosurface_diag_enabled()) return;
    char text[5];
    fourcc_text(r->pixel_format, text);
    dprintf(2, "IOSurface diag create_rejected pid=%d reason=\"%s\" format=0x%08x('%s') width=%u height=%u "
               "bytes_per_row=%u bytes_per_element=%u(%s) element_width=%u element_height=%u alloc_size=%u "
               "plane_info=%d plane_count=%u client_address=%d\n",
            getpid(), why, r->pixel_format, text, r->width, r->height, r->bytes_per_row,
            r->bytes_per_element, r->has_bytes_per_element ? "explicit" : "default", r->element_width,
            r->element_height, r->alloc_size, r->has_plane_info, r->plane_count, r->has_client_address);
    for (uint32_t i = 0; i < r->plane_count && i < XSIM_SURFACE_MAX_PLANES; ++i) {
        const struct xsim_surface_plane *p = &r->planes[i];
        dprintf(2, "IOSurface diag create_rejected_plane index=%u width=%u height=%u bytes_per_row=%u "
                   "offset=%u(%s) size=%u bytes_per_element=%u element_width=%u element_height=%u\n",
                i, p->width, p->height, p->bytes_per_row, p->offset,
                (r->plane_offset_mask >> i) & 1u ? "explicit" : "default", p->size, p->bytes_per_element,
                r->plane_element_width[i], r->plane_element_height[i]);
    }
}

/* LOOKUP_DIAGNOSTICS_BEGIN: also compiled against the fault-injection host. */
static uint64_t lookup_now(void)
{
    static uint32_t g_numer = 0;
    static uint32_t g_denom = 0;
    uint32_t numer = __atomic_load_n(&g_numer, __ATOMIC_ACQUIRE);
    uint32_t denom = __atomic_load_n(&g_denom, __ATOMIC_RELAXED);
    if (!denom) {
        struct { uint32_t numer, denom; } scale = {1, 1};
        mach_timebase_info(&scale);
        numer = scale.numer ? scale.numer : 1u;
        denom = scale.denom ? scale.denom : 1u;
        __atomic_store_n(&g_denom, denom, __ATOMIC_RELAXED);
        __atomic_store_n(&g_numer, numer, __ATOMIC_RELEASE);
    }
    return mach_absolute_time() * numer / denom;
}
static const char *const lookup_stages[] = {
    "rpc", "reply", "shm_open", "header_mmap", "header_validation",
    "storage_mmap", "storage_validation", "send_reference"
};
static uint64_t lookup_max[8], lookup_successes;
static void lookup_elapsed(unsigned stage, uint64_t start)
{
    uint64_t duration = lookup_now() - start;
    uint64_t old = __atomic_load_n(&lookup_max[stage], __ATOMIC_RELAXED);
    while (old < duration && !__atomic_compare_exchange_n(&lookup_max[stage],
        &old, duration, 0, __ATOMIC_RELAXED, __ATOMIC_RELAXED)) {}
}
static struct SurfaceStorage *lookup_storage(uint32_t port, uint64_t *mapping, char *name)
{
    union { struct LookupRequest request; struct LookupReply reply; unsigned char bytes[512]; } msg = {0};
    uint32_t replyPort = mach_reply_port();
    int status = -1, cleanup = -1, fd = -1, error = 0, valid = -1, refsResult = -1;
    unsigned stage = 0;
    uint32_t peerType = 0;
    int peerResult = 0;
    uint64_t tick = lookup_now(), rpc_ns = 0;
    struct SurfaceStorage *storage = 0;
    struct SurfaceHeaderPage header = {0};
    msg.request = (struct LookupRequest){{19 | (21 << 8), sizeof(struct LookupRequest),
        port, replyPort, 0, 0x58534901}, XSIM_SURFACE_MAGIC, 1};
    status = mach_msg(&msg, 1 | 2 | 0x100, sizeof(struct LookupRequest),
                      sizeof(msg), replyPort, 1000, 0);
    /* A slow, live worker is not a failed lookup. A receive timeout only
     * gives us a chance to check whether the destination has died. The send
     * above happens once; retries receive the same reply without resending.
     * This also avoids requiring a second notification right per lookup. */
    while (status == 0x10004003) { /* MACH_RCV_TIMED_OUT */
        peerResult = mach_port_type(mach_task_self_, port, &peerType);
        if (peerResult || !(peerType & 0x10000)) break; /* no send right */
        status = mach_msg(&msg, 2 | 0x100, 0, sizeof(msg), replyPort, 1000, 0);
    }
    rpc_ns = lookup_now() - tick;
    cleanup = mach_port_mod_refs(mach_task_self_, replyPort, 1, -1);
    lookup_elapsed(stage, tick);
    if (status) goto failed;
    stage = 1; tick = lookup_now();
    valid = msg.reply.header.size == sizeof(struct LookupReply) &&
        msg.reply.header.id == 0x58534965 && msg.reply.magic == XSIM_SURFACE_MAGIC &&
        msg.reply.length && msg.reply.length < sizeof(msg.reply.name) &&
        msg.reply.name[msg.reply.length] == 0;
    lookup_elapsed(stage, tick);
    if (!valid) goto failed;
    stage = 2; tick = lookup_now();
    fd = shm_open(msg.reply.name, 2, 0);
    error = fd < 0 ? *__error() : 0;
    lookup_elapsed(stage, tick);
    if (fd < 0) goto failed;
    stage = 3; tick = lookup_now();
    void *headerMap = mmap(0, XSIM_SURFACE_PAGE, 1, 1, fd, 0);
    error = headerMap == (void *)-1 ? *__error() : 0;
    lookup_elapsed(stage, tick);
    if (headerMap == (void *)-1) goto failed;
    header = *(struct SurfaceHeaderPage *)headerMap;
    munmap(headerMap, XSIM_SURFACE_PAGE);
    stage = 4; tick = lookup_now();
    valid = storage_valid(&header);
    lookup_elapsed(stage, tick);
    if (!valid) goto failed;
    stage = 5; tick = lookup_now();
    storage = mmap(0, (unsigned long)header.storage.mapping_bytes, 3, 1, fd, 0);
    error = storage == (void *)-1 ? *__error() : 0;
    lookup_elapsed(stage, tick);
    if (storage == (void *)-1) { storage = 0; goto failed; }
    stage = 6; tick = lookup_now();
    valid = storage_valid(surface_page(storage)) && storage->mapping_bytes == header.storage.mapping_bytes;
    lookup_elapsed(stage, tick);
    if (!valid) goto failed;
    stage = 7; tick = lookup_now();
    refsResult = mach_port_mod_refs(mach_task_self_, port, 0, 1);
    lookup_elapsed(stage, tick);
    if (refsResult) goto failed;
    close(fd);
    *mapping = header.storage.mapping_bytes;
    for (uint32_t i = 0; i <= msg.reply.length; ++i) name[i] = msg.reply.name[i];
    if (__atomic_add_fetch(&lookup_successes, 1, __ATOMIC_RELAXED) % 1000 == 0) {
        for (unsigned i = 0; i < 8; ++i)
            dprintf(2, "IOSurface lookup maximum: stage=%s ns=%llu interval=1000 cumulative=1\n",
                lookup_stages[i], (unsigned long long)__atomic_load_n(&lookup_max[i], __ATOMIC_RELAXED));
    }
    if (cleanup) dprintf(2, "IOSurface lookup reply cleanup failed: port=%u result=%d\n", replyPort, cleanup);
    return storage;
failed:;
    uint32_t type = 0, refs = 0;
    int typeResult = mach_port_type(mach_task_self_, port, &type);
    int getRefs = mach_port_get_refs(mach_task_self_, port, 0, &refs);
    dprintf(2, "IOSurface lookup failed: stage=%s port=%u rpc_result=%d rpc_ns=%llu deadline_ms=none death_poll_ms=1000 peer_check=%d peer_type=0x%x reply_bits=0x%x reply_size=%u reply_remote=%u reply_local=%u reply_voucher=%u reply_id=0x%x type_result=%d type=0x%x refs_result=%d send_refs=%u shm=%.*s errno=%d valid=%d mod_refs=%d reply_cleanup=%d\n",
        lookup_stages[stage], port, status, (unsigned long long)rpc_ns, peerResult, peerType,
        msg.reply.header.bits, msg.reply.header.size, msg.reply.header.remote,
        msg.reply.header.local, msg.reply.header.voucher, msg.reply.header.id,
        typeResult, type, getRefs, refs, 100, msg.reply.name, error, valid, refsResult, cleanup);
    if (storage) munmap(storage, (unsigned long)header.storage.mapping_bytes);
    if (fd >= 0) close(fd);
    return 0;
}
/* LOOKUP_DIAGNOSTICS_END */

static void spin_guard_acquire(volatile int *lock)
{
    while (__atomic_test_and_set(lock, __ATOMIC_ACQUIRE)) {
#if defined(__x86_64__) || defined(__i386__)
        __builtin_ia32_pause();
#endif
    }
}

static void spin_guard_release(volatile int *lock) { __atomic_clear(lock, __ATOMIC_RELEASE); }

static void diag_lock_conflict(IOSurface *s, uint32_t options, const char *outcome)
{
    if (!xsim_iosurface_diag_enabled()) return;
    uint32_t word = __atomic_load_n(&s->_storage->locked, __ATOMIC_RELAXED);
    dprintf(2, "IOSurface diag lock_conflict pid=%d id=%u options=%u outcome=%s shared_writer=%u "
               "shared_readers=%u local_reads=%u local_writes=%u\n",
            getpid(), s->_storage->id, options, outcome, (word & XSIM_RW_WRITER) ? 1u : 0u,
            word & XSIM_RW_READERS, s->_readLockCount, s->_writeLockCount);
}

@implementation IOSurface
- (id)initWithProperties:(const void *)properties
{
    self = [super init];
    if (!self || !properties) { [self release]; return 0; }
    struct xsim_surface_request request;
    struct xsim_surface_geometry geometry;
    const char *why = parse_request(properties, &request);
    if (!why) why = xsim_surface_compute(&request, &geometry);
    if (why) { diag_reject(&request, why); [self release]; return 0; }
    uint64_t allocationBytes = geometry.allocation_bytes;
    _mappingBytes = (XSIM_SURFACE_PAGE + allocationBytes + XSIM_SURFACE_PAGE - 1) &
                    ~(uint64_t)(XSIM_SURFACE_PAGE - 1);
    uint32_t identity = __atomic_add_fetch(&nextID, 1, __ATOMIC_RELAXED);
    snprintf(_sharedName, sizeof(_sharedName), "/xsim-iosurface-%d-%u", getpid(), identity);
    int fd = shm_open(_sharedName, 2 | 0x200 | 0x800, 0600); /* RDWR, CREAT, EXCL */
    if (fd < 0) { diag_reject(&request, "shm_open failed"); [self release]; return 0; }
    _ownsStorage = 1;
    if (ftruncate(fd, (int64_t)_mappingBytes)) {
        close(fd); diag_reject(&request, "ftruncate failed"); [self release]; return 0;
    }
    _storage = mmap(0, (unsigned long)_mappingBytes, 3, 1, fd, 0); /* READ|WRITE, SHARED */
    close(fd);
    if (_storage == (void *)-1) { _storage = 0; diag_reject(&request, "mmap failed"); [self release]; return 0; }
    /* Fresh pages are zero, like Apple's kernel-backed surfaces: YpCbCr
     * chroma is not pre-filled with 0x80. */
    struct SurfaceHeaderPage *page = surface_page(_storage);
    page->layout = geometry.layout;
    *_storage = (struct SurfaceStorage){XSIM_SURFACE_MAGIC, 1, request.width, request.height,
        geometry.bytes_per_row, request.pixel_format, _mappingBytes,
        ((uint32_t)getpid() << 16) ^ identity, 0, 0, (uint32_t)allocationBytes};
    __atomic_store_n(&page->gpu_dirty, 0u, __ATOMIC_RELEASE);
    return self;
}

- (id)initWithMachPort:(uint32_t)port
{
    self = [super init];
    if (!self || !port) { [self release]; return 0; }
    _storage = lookup_storage(port, &_mappingBytes, _sharedName);
    if (!_storage) { [self release]; return 0; }
    _memoryPort = port;
    return self;
}

- (void)dealloc
{
    if (_storage) munmap(_storage, (unsigned long)_mappingBytes);
    if (_memoryPort && _portRegistered) {
        int deferred = mark_surface_port_deferred(_memoryPort, _ownsStorage);
        mach_port_deallocate(mach_task_self_, _memoryPort);
        uint32_t prev = 0;
        int nrc = deferred
            ? mach_port_request_notification(mach_task_self_, _memoryPort, 70, 0, _memoryPort, 21, &prev)
            : -1;
        if (prev) mach_port_deallocate(mach_task_self_, prev);
        if (nrc != 0) {
            unregister_surface_port(_memoryPort);
            mach_port_move_member(mach_task_self_, _memoryPort, 0);
            mach_port_mod_refs(mach_task_self_, _memoryPort, 1, -1);
            if (_ownsStorage && _sharedName[0]) shm_unlink(_sharedName);
        }
    } else {
        if (_memoryPort) mach_port_deallocate(mach_task_self_, _memoryPort);
        if (_ownsStorage && _sharedName[0]) shm_unlink(_sharedName);
    }
    [super dealloc];
}
- (unsigned long)_cfTypeID { return (unsigned long)[IOSurface self]; }
- (unsigned long)width { return _storage->width; }
- (unsigned long)height { return _storage->height; }
- (unsigned long)bytesPerRow { return _storage->stride; }
- (unsigned long)bytesPerElement
{
    struct xsim_surface_layout layout;
    effective_layout(surface_page(_storage), &layout);
    return layout.bytes_per_element;
}
- (uint32_t)pixelFormat { return _storage->format; }
- (void *)baseAddress { return (unsigned char *)_storage + XSIM_SURFACE_PAGE; }
/* One non-blocking attempt. 0 = locked, 1 = contended, -1 = invalid. */
- (int)tryLockWithOptions:(uint32_t)options seed:(uint32_t *)seed
{
    if (options & ~3u) return -1;
    spin_guard_acquire(&_lockGuard);
    int rc = xsim_rw_try_lock(&_storage->locked, &_readLockCount, &_writeLockCount, options);
    spin_guard_release(&_lockGuard);
    if (!rc && seed) *seed = __atomic_load_n(&_storage->seed, __ATOMIC_RELAXED);
    return rc;
}
- (int)lockWithOptions:(uint32_t)options seed:(uint32_t *)seed
{
    unsigned tries = 0;
    for (;;) {
        int rc = [self tryLockWithOptions:options seed:seed];
        if (rc < 0) return XSIM_IOR_BAD_ARGUMENT;
        if (!rc) return 0;
        if ((options & 2) || ++tries == 2000) {
            diag_lock_conflict(self, options, (options & 2) ? "busy" : "timeout");
            return (options & 2) ? XSIM_IOR_BUSY : XSIM_IOR_TIMEOUT;
        }
        usleep(1000);
    }
}
- (int)unlockWithOptions:(uint32_t)options seed:(uint32_t *)seed
{
    if (options & ~3u) return XSIM_IOR_BAD_ARGUMENT;
    spin_guard_acquire(&_lockGuard);
    int rc = xsim_rw_unlock(&_storage->locked, &_readLockCount, &_writeLockCount, options);
    /* The seed advances when a write lock is released. */
    if (!rc && !(options & 1)) __atomic_add_fetch(&_storage->seed, 1, __ATOMIC_RELAXED);
    spin_guard_release(&_lockGuard);
    if (rc) return XSIM_IOR_BAD_ARGUMENT;
    if (seed) *seed = __atomic_load_n(&_storage->seed, __ATOMIC_RELAXED);
    return 0;
}
@end

#define SURFACE_PORT_CAP 8192u
struct SurfacePortEntry {
    uint32_t port;
    unsigned char deferred_unlink;
    char shared_name[100];
};
static struct SurfacePortEntry g_port_table[SURFACE_PORT_CAP];
static volatile int g_port_table_lock;
static volatile int g_create_port_lock;
static volatile int g_worker_init_state;
static uint32_t g_port_set;

static void spin_acquire(volatile int *lock)
{
    while (__atomic_test_and_set(lock, __ATOMIC_ACQUIRE)) {
#if defined(__x86_64__) || defined(__i386__)
        __builtin_ia32_pause();
#endif
    }
}

static void spin_release(volatile int *lock)
{
    __atomic_clear(lock, __ATOMIC_RELEASE);
}

static uint32_t surface_port_hash(uint32_t port)
{
    return (port * 2654435761u) & (SURFACE_PORT_CAP - 1u);
}

static int find_surface_slot_locked(uint32_t port, uint32_t *out_pos)
{
    uint32_t idx = surface_port_hash(port);
    for (uint32_t step = 0; step < SURFACE_PORT_CAP; ++step) {
        uint32_t pos = (idx + step) & (SURFACE_PORT_CAP - 1u);
        if (!g_port_table[pos].port) break;
        if (g_port_table[pos].port == port) {
            *out_pos = pos;
            return 1;
        }
    }
    return 0;
}

static void remove_surface_slot_locked(uint32_t pos)
{
    uint32_t hole = pos;
    uint32_t cur = (hole + 1u) & (SURFACE_PORT_CAP - 1u);
    while (g_port_table[cur].port) {
        uint32_t want = surface_port_hash(g_port_table[cur].port);
        if (((cur - want) & (SURFACE_PORT_CAP - 1u)) >= ((cur - hole) & (SURFACE_PORT_CAP - 1u))) {
            g_port_table[hole] = g_port_table[cur];
            hole = cur;
        }
        cur = (cur + 1u) & (SURFACE_PORT_CAP - 1u);
    }
    g_port_table[hole].port = 0;
    g_port_table[hole].deferred_unlink = 0;
    g_port_table[hole].shared_name[0] = 0;
}

static int register_surface_port(uint32_t port, const char *name)
{
    if (!port || !name || !name[0]) return -1;
    spin_acquire(&g_port_table_lock);
    uint32_t idx = surface_port_hash(port);
    for (uint32_t step = 0; step < SURFACE_PORT_CAP; ++step) {
        uint32_t pos = (idx + step) & (SURFACE_PORT_CAP - 1u);
        if (!g_port_table[pos].port || g_port_table[pos].port == port) {
            g_port_table[pos].port = port;
            g_port_table[pos].deferred_unlink = 0;
            for (unsigned i = 0; i < sizeof(g_port_table[pos].shared_name); ++i) {
                g_port_table[pos].shared_name[i] = name[i];
                if (!name[i]) break;
            }
            g_port_table[pos].shared_name[sizeof(g_port_table[pos].shared_name) - 1u] = 0;
            spin_release(&g_port_table_lock);
            return 0;
        }
    }
    spin_release(&g_port_table_lock);
    return -1;
}

static int mark_surface_port_deferred(uint32_t port, unsigned char unlink_on_reap)
{
    if (!port) return 0;
    spin_acquire(&g_port_table_lock);
    uint32_t pos = 0;
    int found = find_surface_slot_locked(port, &pos);
    if (found) {
        g_port_table[pos].deferred_unlink = unlink_on_reap ? 2u : 1u;
    }
    spin_release(&g_port_table_lock);
    return found;
}

static int reap_deferred_surface_port(uint32_t port, char out_name[100], unsigned char *out_unlink)
{
    if (!port) return 0;
    spin_acquire(&g_port_table_lock);
    uint32_t pos = 0;
    if (!find_surface_slot_locked(port, &pos) || g_port_table[pos].deferred_unlink == 0u) {
        spin_release(&g_port_table_lock);
        return 0;
    }
    for (unsigned i = 0; i < 100u; ++i) {
        out_name[i] = g_port_table[pos].shared_name[i];
        if (!out_name[i]) break;
    }
    out_name[99] = 0;
    *out_unlink = g_port_table[pos].deferred_unlink;
    remove_surface_slot_locked(pos);
    spin_release(&g_port_table_lock);
    return 1;
}

static int lookup_surface_port(uint32_t port, char out[100])
{
    if (!port) return 0;
    spin_acquire(&g_port_table_lock);
    uint32_t pos = 0;
    if (find_surface_slot_locked(port, &pos)) {
        for (unsigned i = 0; i < 100u; ++i) {
            out[i] = g_port_table[pos].shared_name[i];
            if (!out[i]) break;
        }
        out[99] = 0;
        spin_release(&g_port_table_lock);
        return 1;
    }
    spin_release(&g_port_table_lock);
    return 0;
}

static void unregister_surface_port(uint32_t port)
{
    if (!port) return;
    spin_acquire(&g_port_table_lock);
    uint32_t pos = 0;
    if (find_surface_slot_locked(port, &pos)) {
        remove_surface_slot_locked(pos);
    }
    spin_release(&g_port_table_lock);
}

static void *serve_surface_set(void *context)
{
    (void)context;
    uint32_t port_set = __atomic_load_n(&g_port_set, __ATOMIC_ACQUIRE);
    for (;;) {
        union { struct LookupRequest request; struct LookupReply reply; unsigned char bytes[512]; } msg;
        msg.request.header.bits = 0;
        msg.request.header.size = 0;
        msg.request.header.remote = 0;
        msg.request.header.local = 0;
        msg.request.header.voucher = 0;
        msg.request.header.id = 0;
        if (mach_msg(&msg, 2, 0, sizeof(msg), port_set, 0, 0)) break;
        uint32_t local = msg.request.header.local;
        if (msg.request.header.id == 70) {
            char dead_name[100];
            unsigned char unlink_flag = 0;
            if (reap_deferred_surface_port(local, dead_name, &unlink_flag)) {
                mach_port_move_member(mach_task_self_, local, 0);
                mach_port_mod_refs(mach_task_self_, local, 1, -1);
                if (unlink_flag == 2u && dead_name[0]) shm_unlink(dead_name);
            }
            continue;
        }
        uint32_t destination = msg.request.header.remote;
        if (msg.request.header.size != sizeof(struct LookupRequest) ||
            msg.request.header.id != 0x58534901 || msg.request.magic != XSIM_SURFACE_MAGIC ||
            msg.request.version != 1) continue;
        char shared_name[100];
        if (!lookup_surface_port(local, shared_name)) continue;
        struct LookupReply reply = {{18, sizeof(struct LookupReply), destination, 0, 0,
            0x58534965}, XSIM_SURFACE_MAGIC, 0, {0}};
        while (reply.length < sizeof(reply.name) - 1u && shared_name[reply.length]) {
            reply.name[reply.length] = shared_name[reply.length];
            ++reply.length;
        }
        uint64_t started = lookup_now();
        int sent = mach_msg(&reply, 1, sizeof(reply), 0, 0, 0, 0);
        if (sent) dprintf(2, "IOSurface worker reply failed: surface_port=%u destination=%u result=%d elapsed_ns=%llu\n",
            local, destination, sent, (unsigned long long)(lookup_now() - started));
    }
    return 0;
}

static int ensure_surface_worker(void)
{
    int state = __atomic_load_n(&g_worker_init_state, __ATOMIC_ACQUIRE);
    if (state == 2) return 0;
    int expected = 0;
    if (__atomic_compare_exchange_n(&g_worker_init_state, &expected, 1, 0,
                                    __ATOMIC_ACQUIRE, __ATOMIC_RELAXED)) {
        uint32_t set = 0;
        unsigned long thread = 0;
        if (mach_port_allocate(mach_task_self_, 3, &set)) {
            __atomic_store_n(&g_worker_init_state, 0, __ATOMIC_RELEASE);
            return -1;
        }
        __atomic_store_n(&g_port_set, set, __ATOMIC_RELEASE);
        if (pthread_create(&thread, 0, serve_surface_set, 0)) {
            __atomic_store_n(&g_port_set, 0, __ATOMIC_RELEASE);
            mach_port_mod_refs(mach_task_self_, set, 3, -1);
            __atomic_store_n(&g_worker_init_state, 0, __ATOMIC_RELEASE);
            return -1;
        }
        pthread_detach(thread);
        __atomic_store_n(&g_worker_init_state, 2, __ATOMIC_RELEASE);
        return 0;
    }
    while (__atomic_load_n(&g_worker_init_state, __ATOMIC_ACQUIRE) == 1) {
#if defined(__x86_64__) || defined(__i386__)
        __builtin_ia32_pause();
#endif
    }
    return __atomic_load_n(&g_worker_init_state, __ATOMIC_ACQUIRE) == 2 ? 0 : -1;
}

unsigned long IOSurfaceGetTypeID(void) { return (unsigned long)[IOSurface self]; }
const void *IOSurfaceCreate(const void *properties)
{ return [[IOSurface alloc] initWithProperties:properties]; }
const void *IOSurfaceLookupFromMachPort(uint32_t port)
{ return [[IOSurface alloc] initWithMachPort:port]; }
uint32_t IOSurfaceCreateMachPort(IOSurface *surface)
{
    if (!surface) return 0;
    if (!__atomic_load_n(&surface->_memoryPort, __ATOMIC_ACQUIRE)) {
        if (ensure_surface_worker()) return 0;
        spin_acquire(&g_create_port_lock);
        if (!surface->_memoryPort) {
            uint32_t port = 0;
            if (mach_port_allocate(mach_task_self_, 1, &port) ||
                mach_port_insert_right(mach_task_self_, port, port, 20) ||
                register_surface_port(port, surface->_sharedName) ||
                mach_port_move_member(mach_task_self_, port, g_port_set)) {
                if (port) {
                    unregister_surface_port(port);
                    mach_port_mod_refs(mach_task_self_, port, 1, -1);
                    mach_port_deallocate(mach_task_self_, port);
                }
                spin_release(&g_create_port_lock);
                return 0;
            }
            surface->_portRegistered = 1;
            __atomic_store_n(&surface->_memoryPort, port, __ATOMIC_RELEASE);
        }
        spin_release(&g_create_port_lock);
    }
    if (mach_port_mod_refs(mach_task_self_, surface->_memoryPort, 0, 1)) return 0;
    return surface->_memoryPort;
}
unsigned long IOSurfaceGetWidth(IOSurface *s) { return [s width]; }
unsigned long IOSurfaceGetHeight(IOSurface *s) { return [s height]; }
unsigned long IOSurfaceGetBytesPerRow(IOSurface *s) { return [s bytesPerRow]; }
unsigned long IOSurfaceGetBytesPerElement(IOSurface *s) { return [s bytesPerElement]; }
unsigned long IOSurfaceGetAllocSize(IOSurface *s)
{ return s ? (s->_storage->allocation_bytes ? s->_storage->allocation_bytes :
             (unsigned long)s->_storage->stride * s->_storage->height) : 0; }
uint32_t IOSurfaceGetPixelFormat(IOSurface *s) { return [s pixelFormat]; }
uint32_t IOSurfaceGetID(IOSurface *s) { return s ? s->_storage->id : 0; }
uint32_t IOSurfaceGetSeed(IOSurface *s)
{ return s ? __atomic_load_n(&s->_storage->seed, __ATOMIC_RELAXED) : 0; }
void *IOSurfaceGetBaseAddress(IOSurface *s) { return [s baseAddress]; }

static int surface_plane(IOSurface *s, unsigned long index, struct xsim_surface_plane *out)
{
    if (!s || !s->_storage || index >= XSIM_SURFACE_MAX_PLANES) return -1;
    const struct SurfaceHeaderPage *page = surface_page(s->_storage);
    struct xsim_surface_layout layout;
    effective_layout(page, &layout);
    return xsim_layout_plane(&layout, page->storage.width, page->storage.height, page->storage.stride,
                             storage_allocation_bytes(&page->storage), (uint32_t)index, out);
}

int xsim_iosurface_copy_plane(const void *raw, uint32_t index, struct xsim_surface_plane *out)
{
    return out ? surface_plane((IOSurface *)raw, index, out) : -1;
}

static int surface_layout(IOSurface *s, struct xsim_surface_layout *out)
{
    if (!s || !s->_storage) return -1;
    effective_layout(surface_page(s->_storage), out);
    return 0;
}
unsigned long IOSurfaceGetPlaneCount(IOSurface *s)
{ struct xsim_surface_layout l; return surface_layout(s, &l) ? 0 : l.plane_count; }
unsigned long IOSurfaceGetElementWidth(IOSurface *s)
{ struct xsim_surface_layout l; return surface_layout(s, &l) ? 0 : l.element_width; }
unsigned long IOSurfaceGetElementHeight(IOSurface *s)
{ struct xsim_surface_layout l; return surface_layout(s, &l) ? 0 : l.element_height; }
unsigned long IOSurfaceGetWidthOfPlane(IOSurface *s, unsigned long i)
{ struct xsim_surface_plane p; return surface_plane(s, i, &p) ? 0 : p.width; }
unsigned long IOSurfaceGetHeightOfPlane(IOSurface *s, unsigned long i)
{ struct xsim_surface_plane p; return surface_plane(s, i, &p) ? 0 : p.height; }
unsigned long IOSurfaceGetBytesPerRowOfPlane(IOSurface *s, unsigned long i)
{ struct xsim_surface_plane p; return surface_plane(s, i, &p) ? 0 : p.bytes_per_row; }
unsigned long IOSurfaceGetBytesPerElementOfPlane(IOSurface *s, unsigned long i)
{ struct xsim_surface_plane p; return surface_plane(s, i, &p) ? 0 : p.bytes_per_element; }
unsigned long IOSurfaceGetElementWidthOfPlane(IOSurface *s, unsigned long i)
{ struct xsim_surface_plane p; return surface_plane(s, i, &p) ? 0 : p.element_width; }
unsigned long IOSurfaceGetElementHeightOfPlane(IOSurface *s, unsigned long i)
{ struct xsim_surface_plane p; return surface_plane(s, i, &p) ? 0 : p.element_height; }
void *IOSurfaceGetBaseAddressOfPlane(IOSurface *s, unsigned long i)
{
    struct xsim_surface_plane p;
    return surface_plane(s, i, &p) ? 0 : (unsigned char *)[s baseAddress] + p.offset;
}
int IOSurfaceLock(IOSurface *s, uint32_t options, uint32_t *seed)
{ return s ? [s lockWithOptions:options seed:seed] : XSIM_IOR_BAD_ARGUMENT; }
int IOSurfaceUnlock(IOSurface *s, uint32_t options, uint32_t *seed)
{ return s ? [s unlockWithOptions:options seed:seed] : XSIM_IOR_BAD_ARGUMENT; }

int xsim_iosurface_try_lock(const void *raw, uint32_t options, uint32_t *seed)
{
    IOSurface *s = (IOSurface *)raw;
    if (!s) return XSIM_IOR_BAD_ARGUMENT;
    int rc = [s tryLockWithOptions:options seed:seed];
    return rc < 0 ? XSIM_IOR_BAD_ARGUMENT : rc ? XSIM_IOR_BUSY : 0;
}

int xsim_iosurface_copy_memory(const void *raw, struct xsim_surface_memory *out)
{
    IOSurface *surface = (IOSurface *)raw;
    if (!surface || !out || !surface->_storage || !surface->_sharedName[0] ||
        !storage_valid(surface_page(surface->_storage))) return -1;
    *out = (struct xsim_surface_memory){.mapping_bytes = surface->_mappingBytes,
                                     .pixel_offset = XSIM_SURFACE_PAGE};
    for (unsigned i = 0; i < sizeof(out->name); ++i) {
        out->name[i] = surface->_sharedName[i];
        if (!out->name[i]) return 0;
    }
    return -1;
}

static uint32_t *surface_gpu_dirty_ptr(const void *raw)
{
    IOSurface *surface = (IOSurface *)raw;
    if (!surface || !surface->_storage || !storage_valid(surface_page(surface->_storage))) return 0;
    return &surface_page(surface->_storage)->gpu_dirty;
}

void xsim_iosurface_set_gpu_dirty(const void *raw, uint32_t dirty)
{
    uint32_t *ptr = surface_gpu_dirty_ptr(raw);
    if (ptr) __atomic_store_n(ptr, dirty ? 1u : 0u, __ATOMIC_RELEASE);
}

uint32_t xsim_iosurface_get_gpu_dirty(const void *raw)
{
    uint32_t *ptr = surface_gpu_dirty_ptr(raw);
    return ptr ? __atomic_load_n(ptr, __ATOMIC_ACQUIRE) : 0u;
}
