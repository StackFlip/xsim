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

const void *kIOSurfaceWidth = @"IOSurfaceWidth";
const void *kIOSurfaceHeight = @"IOSurfaceHeight";
const void *kIOSurfaceBytesPerRow = @"IOSurfaceBytesPerRow";
const void *kIOSurfaceBytesPerElement = @"IOSurfaceBytesPerElement";
const void *kIOSurfacePixelFormat = @"IOSurfacePixelFormat";
const void *kIOSurfaceAllocSize = @"IOSurfaceAllocSize";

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

static inline unsigned xsim_surface_format_bpe(uint32_t format)
{
    switch (format) {
    case 0x4c303038u: /* 'L008' */
    case 0x41303038u: /* 'A008' */
        return 1u;
    case 0x4c353535u: /* 'L555' */
    case 0x4c353635u: /* 'L565' */
    case 0x34343434u: /* '4444' */
    case 0x32433038u: /* '2C08' */
    case 0x4c413038u: /* 'LA08' */
    case 0x4c413838u: /* 'LA88' */
    case 0x4c303136u: /* 'L016' */
    case 0x4c303068u: /* 'L00h' */
        return 2u;
    case 0x42475241u: /* 'BGRA' */
    case 0x52474241u: /* 'RGBA' */
    case 0x5231306bu: /* 'R10k' */
    case 0x6c313072u: /* 'l10r' */
    case 0x32433068u: /* '2C0h' */
    case 0x32433136u: /* '2C16' */
    case 0x4c303066u: /* 'L00f' */
    case 0x77333072u: /* 'w30r' */
        return 4u;
    case 0x52476841u: /* 'RGhA' */
    case 0x52476861u: /* 'RGha' */
    case 0x6c363472u: /* 'l64r' */
    case 0x77343061u: /* 'w40a' */
        return 8u;
    case 0x52476641u: /* 'RGfA' */
    case 0x52476661u: /* 'RGfa' */
        return 16u;
    default:
        return 0u;
    }
}

struct MachHeader { uint32_t bits, size, remote, local, voucher; int32_t id; };
struct LookupRequest { struct MachHeader header; uint32_t magic, version; };
struct LookupReply { struct MachHeader header; uint32_t magic, length; char name[100]; };
static void *serve_surface(void *context);

@interface IOSurface : NSObject {
@public
    struct SurfaceStorage *_storage;
    uint64_t _mappingBytes;
    uint32_t _memoryPort;
    unsigned _lockOptions;
    unsigned char _isLocked;
    unsigned char _ownsStorage;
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

static int storage_valid(const struct SurfaceStorage *storage)
{
    uint64_t pixelBytes = (uint64_t)storage->stride * storage->height;
    uint64_t allocationBytes = storage->allocation_bytes ? storage->allocation_bytes : pixelBytes;
    unsigned bpe = xsim_surface_format_bpe(storage->format);
    return storage->magic == XSIM_SURFACE_MAGIC && storage->version == 1 &&
        storage->width && storage->height &&
        storage->width <= XSIM_FRAME_MAX_DIMENSION &&
        storage->height <= XSIM_FRAME_MAX_DIMENSION &&
        bpe != 0 && (uint64_t)storage->stride >= (uint64_t)storage->width * bpe &&
        allocationBytes >= pixelBytes && allocationBytes <= XSIM_FRAME_MAX_BYTES &&
        storage->mapping_bytes >= XSIM_SURFACE_PAGE + allocationBytes &&
        storage->mapping_bytes <= XSIM_FRAME_MAX_BYTES + XSIM_SURFACE_PAGE &&
        !(storage->mapping_bytes % XSIM_SURFACE_PAGE);
}

/* LOOKUP_DIAGNOSTICS_BEGIN: also compiled against the fault-injection host. */
static uint64_t lookup_now(void)
{
    struct { uint32_t numer, denom; } scale = {1, 1};
    mach_timebase_info(&scale);
    return mach_absolute_time() * scale.numer / scale.denom;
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
    struct SurfaceStorage header = {0};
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
    header = *(struct SurfaceStorage *)headerMap;
    munmap(headerMap, XSIM_SURFACE_PAGE);
    stage = 4; tick = lookup_now();
    valid = storage_valid(&header);
    lookup_elapsed(stage, tick);
    if (!valid) goto failed;
    stage = 5; tick = lookup_now();
    storage = mmap(0, (unsigned long)header.mapping_bytes, 3, 1, fd, 0);
    error = storage == (void *)-1 ? *__error() : 0;
    lookup_elapsed(stage, tick);
    if (storage == (void *)-1) { storage = 0; goto failed; }
    stage = 6; tick = lookup_now();
    valid = storage_valid(storage) && storage->mapping_bytes == header.mapping_bytes;
    lookup_elapsed(stage, tick);
    if (!valid) goto failed;
    stage = 7; tick = lookup_now();
    refsResult = mach_port_mod_refs(mach_task_self_, port, 0, 1);
    lookup_elapsed(stage, tick);
    if (refsResult) goto failed;
    close(fd);
    *mapping = header.mapping_bytes;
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
    if (storage) munmap(storage, (unsigned long)header.mapping_bytes);
    if (fd >= 0) close(fd);
    return 0;
}
/* LOOKUP_DIAGNOSTICS_END */

@implementation IOSurface
- (id)initWithProperties:(const void *)properties
{
    self = [super init];
    if (!self || !properties) { [self release]; return 0; }
    uint32_t width = 0, height = 0, stride = 0, format = XSIM_FRAME_BGRA;
    uint32_t elementWidth = 1, elementHeight = 1, allocSize = 0;
    if (!number(properties, kIOSurfaceWidth, &width, 1) ||
        !number(properties, kIOSurfaceHeight, &height, 1) ||
        !number(properties, kIOSurfaceBytesPerRow, &stride, 0) ||
        !number(properties, kIOSurfacePixelFormat, &format, 0) ||
        !number(properties, @"IOSurfaceElementWidth", &elementWidth, 0) ||
        !number(properties, @"IOSurfaceElementHeight", &elementHeight, 0) ||
        !number(properties, kIOSurfaceAllocSize, &allocSize, 0)) {
        [self release]; return 0;
    }
    unsigned expectedElement = xsim_surface_format_bpe(format);
    uint32_t element = expectedElement;
    if (!number(properties, kIOSurfaceBytesPerElement, &element, 0) ||
        CFDictionaryGetValue(properties, @"IOSurfacePlaneInfo") ||
        CFDictionaryGetValue(properties, @"IOSurfaceClientAddress") ||
        !width || !height || width > XSIM_FRAME_MAX_DIMENSION ||
        height > XSIM_FRAME_MAX_DIMENSION || !expectedElement || element != expectedElement ||
        elementWidth != 1 || elementHeight != 1) {
        [self release]; return 0;
    }
    if (!stride) stride = (width * element + 63u) & ~63u;
    uint64_t bytes = (uint64_t)stride * height;
    uint64_t allocationBytes = allocSize ? allocSize : bytes;
    if ((uint64_t)stride < (uint64_t)width * element || bytes > XSIM_FRAME_MAX_BYTES || allocationBytes < bytes ||
        allocationBytes > XSIM_FRAME_MAX_BYTES) {
        [self release]; return 0;
    }
    _mappingBytes = (XSIM_SURFACE_PAGE + allocationBytes + XSIM_SURFACE_PAGE - 1) &
                    ~(uint64_t)(XSIM_SURFACE_PAGE - 1);
    uint32_t identity = __atomic_add_fetch(&nextID, 1, __ATOMIC_RELAXED);
    snprintf(_sharedName, sizeof(_sharedName), "/xsim-iosurface-%d-%u", getpid(), identity);
    int fd = shm_open(_sharedName, 2 | 0x200 | 0x800, 0600); /* RDWR, CREAT, EXCL */
    if (fd < 0) { [self release]; return 0; }
    _ownsStorage = 1;
    if (ftruncate(fd, (int64_t)_mappingBytes)) { close(fd); [self release]; return 0; }
    _storage = mmap(0, (unsigned long)_mappingBytes, 3, 1, fd, 0); /* READ|WRITE, SHARED */
    close(fd);
    if (_storage == (void *)-1) { _storage = 0; [self release]; return 0; }
    *_storage = (struct SurfaceStorage){XSIM_SURFACE_MAGIC, 1, width, height,
        stride, format, _mappingBytes,
        ((uint32_t)getpid() << 16) ^ identity, 0, 0, (uint32_t)allocationBytes};
    __atomic_store_n((uint32_t *)((unsigned char *)_storage + sizeof(struct SurfaceStorage)),
                     0u, __ATOMIC_RELEASE);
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
    if (_memoryPort) mach_port_deallocate(mach_task_self_, _memoryPort);
    if (_storage) munmap(_storage, (unsigned long)_mappingBytes);
    if (_ownsStorage && _sharedName[0]) shm_unlink(_sharedName);
    [super dealloc];
}
- (unsigned long)_cfTypeID { return (unsigned long)[IOSurface self]; }
- (unsigned long)width { return _storage->width; }
- (unsigned long)height { return _storage->height; }
- (unsigned long)bytesPerRow { return _storage->stride; }
- (unsigned long)bytesPerElement { return xsim_surface_format_bpe(_storage->format); }
- (uint32_t)pixelFormat { return _storage->format; }
- (void *)baseAddress { return (unsigned char *)_storage + XSIM_SURFACE_PAGE; }
- (int)lockWithOptions:(uint32_t)options seed:(uint32_t *)seed
{
    if (options & ~3u || _isLocked) return XSIM_IOR_BAD_ARGUMENT;
    unsigned tries = 0;
    for (;;) {
        uint32_t unlocked = 0;
        if (__atomic_compare_exchange_n(&_storage->locked, &unlocked, 1, 0,
                                         __ATOMIC_ACQUIRE, __ATOMIC_RELAXED)) break;
        if (options & 2) return XSIM_IOR_BUSY;
        if (++tries == 2000) return XSIM_IOR_TIMEOUT;
        usleep(1000);
    }
    _isLocked = 1;
    _lockOptions = options;
    if (seed) *seed = __atomic_load_n(&_storage->seed, __ATOMIC_RELAXED);
    return 0;
}
- (int)unlockWithOptions:(uint32_t)options seed:(uint32_t *)seed
{
    if (!_isLocked || (options & ~3u) || (options & 1) != (_lockOptions & 1))
        return XSIM_IOR_BAD_ARGUMENT;
    if (!(options & 1)) __atomic_add_fetch(&_storage->seed, 1, __ATOMIC_RELAXED);
    if (seed) *seed = __atomic_load_n(&_storage->seed, __ATOMIC_RELAXED);
    _isLocked = 0;
    __atomic_store_n(&_storage->locked, 0, __ATOMIC_RELEASE);
    return 0;
}
@end

static void *serve_surface(void *context)
{
    IOSurface *surface = context;
    for (;;) {
        union { struct LookupRequest request; struct LookupReply reply; unsigned char bytes[512]; } msg = {0};
        if (mach_msg(&msg, 2, 0, sizeof(msg), surface->_memoryPort, 0, 0)) break;
        uint32_t destination = msg.request.header.remote;
        if (msg.request.header.size != sizeof(struct LookupRequest) ||
            msg.request.header.id != 0x58534901 || msg.request.magic != XSIM_SURFACE_MAGIC ||
            msg.request.version != 1) continue;
        struct LookupReply reply = {{18, sizeof(struct LookupReply), destination, 0, 0,
            0x58534965}, XSIM_SURFACE_MAGIC, 0, {0}};
        while (surface->_sharedName[reply.length]) {
            reply.name[reply.length] = surface->_sharedName[reply.length];
            ++reply.length;
        }
        uint64_t started = lookup_now();
        int sent = mach_msg(&reply, 1, sizeof(reply), 0, 0, 0, 0);
        if (sent) dprintf(2, "IOSurface worker reply failed: surface_port=%u destination=%u result=%d elapsed_ns=%llu\n",
            surface->_memoryPort, destination, sent, (unsigned long long)(lookup_now() - started));
    }
    [surface release];
    return 0;
}

unsigned long IOSurfaceGetTypeID(void) { return (unsigned long)[IOSurface self]; }
const void *IOSurfaceCreate(const void *properties)
{ return [[IOSurface alloc] initWithProperties:properties]; }
const void *IOSurfaceLookupFromMachPort(uint32_t port)
{ return [[IOSurface alloc] initWithMachPort:port]; }
uint32_t IOSurfaceCreateMachPort(IOSurface *surface)
{
    if (!surface) return 0;
    if (!surface->_memoryPort) {
        uint32_t port = 0;
        if (mach_port_allocate(mach_task_self_, 1, &port) ||
            mach_port_insert_right(mach_task_self_, port, port, 20)) return 0;
        surface->_memoryPort = port;
        [surface retain];
        unsigned long thread;
        if (pthread_create(&thread, 0, serve_surface, surface)) {
            [surface release]; surface->_memoryPort = 0;
            mach_port_mod_refs(mach_task_self_, port, 1, -1);
            return 0;
        }
        pthread_detach(thread);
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
unsigned long IOSurfaceGetPlaneCount(IOSurface *s) { (void)s; return 0; }
int IOSurfaceLock(IOSurface *s, uint32_t options, uint32_t *seed)
{ return s ? [s lockWithOptions:options seed:seed] : XSIM_IOR_BAD_ARGUMENT; }
int IOSurfaceUnlock(IOSurface *s, uint32_t options, uint32_t *seed)
{ return s ? [s unlockWithOptions:options seed:seed] : XSIM_IOR_BAD_ARGUMENT; }

int xsim_iosurface_copy_memory(const void *raw, struct xsim_surface_memory *out)
{
    IOSurface *surface = (IOSurface *)raw;
    if (!surface || !out || !surface->_storage || !surface->_sharedName[0] ||
        !storage_valid(surface->_storage)) return -1;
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
    if (!surface || !surface->_storage || !storage_valid(surface->_storage)) return 0;
    return (uint32_t *)((unsigned char *)surface->_storage + sizeof(struct SurfaceStorage));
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
