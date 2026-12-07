/* Real POSIX storage carried by an explicitly typed compatibility XPC
 * dictionary. This does not implement the native XPC SHMEM wire type. */
#include "xpc_shmem.h"
#include <stdatomic.h>

#ifdef __APPLE__
extern int *__error(void);
#define errno (*__error())
#define EINVAL 22
#define ENOMEM 12
#define ENOENT 2
#define EEXIST 17
#define ENOTSUP 45
#define EALREADY 37
#define EOVERFLOW 84
#define EIO 5
#define O_RDWR 2
#define O_CREAT 0x200
#define O_EXCL 0x800
#define RTLD_NOW 2
#define RTLD_LOCAL 4
/* Pinned XNU bsd/sys/stat.h __DARWIN_STRUCT_STAT64, LP64. */
struct DarwinStat64 {
    int32_t device; uint16_t mode, links; uint64_t inode;
    uint32_t uid, gid; int32_t rdevice;
    int64_t times[8], size, blocks;
    int32_t block_size; uint32_t flags, generation; int32_t spare;
    int64_t quad_spare[2];
};
_Static_assert(offsetof(struct DarwinStat64, size) == 96, "Darwin stat64 size offset");
_Static_assert(sizeof(struct DarwinStat64) == 144, "Darwin stat64 size");
extern int fstat64(int, struct DarwinStat64 *);
#else
#include <errno.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <dlfcn.h>
#endif

extern void *malloc(size_t);
extern void free(void *);
extern void arc4random_buf(void *, size_t);
extern int shm_open(const char *, int, unsigned);
extern int shm_unlink(const char *);
extern int ftruncate(int, int64_t);
extern int close(int);
extern int getpagesize(void);
extern void *mmap(void *, size_t, int, int, int, int64_t);
extern int munmap(void *, size_t);
#ifdef __APPLE__
extern void *dlopen(const char *, int);
extern void *dlsym(void *, const char *);
extern int dlclose(void *);
#endif

#define NAME_CAPACITY 100u
#define PREFIX "/xsim-iosurface-"
#define TAG "XsimPOSIXSharedMemory"
#define NAME "Name"
#define LENGTH "Length"
#define OFFSET "Offset"

struct xsim_xpc_shmem_region {
    struct xsim_xpc_shmem_region *next;
    void *address;
    size_t length;
    int descriptor;
    char name[NAME_CAPACITY];
};

static struct xsim_xpc_shmem_api api;
static _Atomic int api_ready;
static atomic_flag api_lock = ATOMIC_FLAG_INIT;
static atomic_flag regions_lock = ATOMIC_FLAG_INIT;
static struct xsim_xpc_shmem_region *regions;
static void *provider_handle;

static int fail(int error) { errno = error; return -1; }
static void lock(atomic_flag *flag) { while (atomic_flag_test_and_set_explicit(flag, memory_order_acquire)) {} }
static void unlock(atomic_flag *flag) { atomic_flag_clear_explicit(flag, memory_order_release); }

static int valid_name(const char *name)
{
    if (!name) return 0;
    size_t i;
    for (i = 0; i < sizeof(PREFIX) - 1; ++i)
        if (name[i] != PREFIX[i]) return 0;
    size_t start = i;
    for (; i < NAME_CAPACITY; ++i) {
        char c = name[i];
        if (!c) return i > start;
        if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
              (c >= '0' && c <= '9') || c == '-' || c == '_')) return 0;
    }
    return 0;
}

static int backing_size(int descriptor, uint64_t *length)
{
#ifdef __APPLE__
    struct DarwinStat64 status;
    if (fstat64(descriptor, &status)) return -1;
    int64_t bytes = status.size;
#else
    struct stat status;
    if (fstat(descriptor, &status)) return -1;
    int64_t bytes = status.st_size;
#endif
    if (bytes < 0) return fail(EOVERFLOW);
    *length = (uint64_t)bytes;
    return 0;
}

static int open_checked(const char *name, uint64_t offset, uint64_t length)
{
    int page = getpagesize();
    if (!valid_name(name) || !length || length > XSIM_XPC_SHMEM_MAX_LENGTH ||
        page <= 0 || offset % (uint64_t)page || offset > INT64_MAX ||
        length > (uint64_t)INT64_MAX - offset) return fail(EINVAL);
    int descriptor = shm_open(name, O_RDWR, 0);
    if (descriptor < 0) return -1;
    uint64_t actual;
    if (backing_size(descriptor, &actual)) {
        int saved = errno;
        close(descriptor);
        return fail(saved);
    }
    if (offset > actual || length > actual - offset) {
        close(descriptor);
        return fail(EINVAL);
    }
    return descriptor;
}

int xsim_xpc_shmem_set_api(const struct xsim_xpc_shmem_api *candidate)
{
    if (!candidate || candidate->version != XSIM_XPC_SHMEM_API_VERSION ||
        candidate->size < sizeof(*candidate) || !candidate->dictionary_type ||
        !candidate->uint64_type || !candidate->string_type || !candidate->shmem_type ||
        !candidate->get_type || !candidate->dictionary_create ||
        !candidate->dictionary_set_uint64 || !candidate->dictionary_set_string ||
        !candidate->dictionary_get_uint64 || !candidate->dictionary_get_string ||
        !candidate->dictionary_get_value) return fail(EINVAL);
    lock(&api_lock);
    if (atomic_load_explicit(&api_ready, memory_order_relaxed)) {
        unlock(&api_lock);
        return fail(EALREADY);
    }
    api = *candidate;
    if (api.native_shmem_map == xsim_xpc_shmem_map
#ifndef XSIM_XPC_NO_PUBLIC_HOOKS
        || api.native_shmem_map == xpc_shmem_map
#endif
        )
        api.native_shmem_map = NULL;
    atomic_store_explicit(&api_ready, 1, memory_order_release);
    unlock(&api_lock);
    return 0;
}

int xsim_xpc_shmem_use_provider(const char *path)
{
    if (!path || path[0] != '/') return fail(EINVAL);
    void *handle = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    if (!handle) return fail(ENOENT);
    struct xsim_xpc_shmem_api candidate = { .version = 1, .size = sizeof(candidate) };
    candidate.dictionary_type = dlsym(handle, "_xpc_type_dictionary");
    candidate.uint64_type = dlsym(handle, "_xpc_type_uint64");
    candidate.string_type = dlsym(handle, "_xpc_type_string");
    candidate.shmem_type = dlsym(handle, "_xpc_type_shmem");
    candidate.get_type = dlsym(handle, "xpc_get_type");
    candidate.dictionary_create = dlsym(handle, "xpc_dictionary_create");
    candidate.dictionary_set_uint64 = dlsym(handle, "xpc_dictionary_set_uint64");
    candidate.dictionary_set_string = dlsym(handle, "xpc_dictionary_set_string");
    candidate.dictionary_get_uint64 = dlsym(handle, "xpc_dictionary_get_uint64");
    candidate.dictionary_get_string = dlsym(handle, "xpc_dictionary_get_string");
    candidate.dictionary_get_value = dlsym(handle, "xpc_dictionary_get_value");
    candidate.native_shmem_map = dlsym(handle, "xpc_shmem_map");
#ifdef XSIM_XPC_DYLD_INTERPOSE
    /* The interpose record retains the originally bound Apple function.
     * dlsym can itself return an interposed address, so use that record's
     * provider-bound original when compiling this simulator-only variant. */
    extern size_t xsim_xpc_shmem_original_map(void *, void **);
    candidate.native_shmem_map = xsim_xpc_shmem_original_map;
#endif
    if (xsim_xpc_shmem_set_api(&candidate)) {
        int saved = errno;
        dlclose(handle);
        return fail(saved);
    }
    provider_handle = handle; /* callbacks remain valid for the process lifetime */
    return 0;
}

void *xsim_xpc_shmem_create_posix_slice(const char *name, uint64_t offset, size_t length)
{
    if (!atomic_load_explicit(&api_ready, memory_order_acquire)) { fail(ENOTSUP); return NULL; }
    int descriptor = open_checked(name, offset, length);
    if (descriptor < 0) return NULL;
    if (close(descriptor)) return NULL;
    void *object = api.dictionary_create(NULL, NULL, 0);
    if (!object) { fail(ENOMEM); return NULL; }
    api.dictionary_set_uint64(object, TAG, 1);
    api.dictionary_set_string(object, NAME, name);
    api.dictionary_set_uint64(object, LENGTH, length);
    if (offset) api.dictionary_set_uint64(object, OFFSET, offset);
    return object;
}

void *xsim_xpc_shmem_create_posix(const char *name, size_t length)
{
    return xsim_xpc_shmem_create_posix_slice(name, 0, length);
}

static int numeric(void *object, const char *key, uint64_t *value, int optional)
{
    void *entry = api.dictionary_get_value(object, key);
    if (!entry && optional) { *value = 0; return 0; }
    if (!entry || api.get_type(entry) != api.uint64_type) return fail(EINVAL);
    *value = api.dictionary_get_uint64(object, key);
    return 0;
}

static size_t forward_native_map(size_t (*map_fn)(void *, void **), void *object, void **address)
{
    errno = 0;
    size_t size = map_fn(object, address);
    if (!size) { *address = NULL; if (!errno) fail(ENOTSUP); return 0; }
    if (!*address) { fail(EIO); return 0; }
    return size;
}

size_t xsim_xpc_shmem_map(void *object, void **address)
{
    if (!address) { fail(EINVAL); return 0; }
    *address = NULL;
    if (!object) { fail(EINVAL); return 0; }
    if (!atomic_load_explicit(&api_ready, memory_order_acquire)) {
#ifdef XSIM_XPC_DYLD_INTERPOSE
        extern size_t xsim_xpc_shmem_original_map(void *, void **);
        return forward_native_map(xsim_xpc_shmem_original_map, object, address);
#else
        fail(ENOTSUP); return 0;
#endif
    }
    const void *type = api.get_type(object);
    if (type != api.dictionary_type) {
        if (type == api.shmem_type && api.native_shmem_map)
            return forward_native_map(api.native_shmem_map, object, address);
        fail(EINVAL); return 0;
    }
    uint64_t version, length, offset;
    void *name_entry = api.dictionary_get_value(object, NAME);
    if (numeric(object, TAG, &version, 0) || version != 1 ||
        numeric(object, LENGTH, &length, 0) || numeric(object, OFFSET, &offset, 1) ||
        !name_entry || api.get_type(name_entry) != api.string_type) { fail(EINVAL); return 0; }
    const char *name = api.dictionary_get_string(object, NAME);
    int descriptor = open_checked(name, offset, length);
    if (descriptor < 0) return 0;
    void *mapping = mmap(NULL, (size_t)length, 3, 1, descriptor, (int64_t)offset);
    int saved = errno;
    int closed = close(descriptor);
    if (mapping == (void *)(uintptr_t)UINTPTR_MAX) { fail(saved); return 0; }
    if (closed) { saved = errno; munmap(mapping, (size_t)length); fail(saved); return 0; }
    *address = mapping;
    return (size_t)length;
}

int xsim_xpc_shmem_unmap(void *address, size_t length)
{
    if (!address || !length || length > XSIM_XPC_SHMEM_MAX_LENGTH) return fail(EINVAL);
    return munmap(address, length);
}

xsim_xpc_shmem_region *xsim_xpc_shmem_allocate(size_t length)
{
    if (!length || length > XSIM_XPC_SHMEM_MAX_LENGTH) { fail(EINVAL); return NULL; }
    struct xsim_xpc_shmem_region *region = malloc(sizeof(*region));
    if (!region) return NULL;
    region->descriptor = -1;
    for (unsigned attempt = 0; attempt != 16; ++attempt) {
        unsigned char random[6];
        arc4random_buf(random, sizeof(random));
        const char hex[] = "0123456789abcdef";
        size_t i;
        for (i = 0; i < sizeof(PREFIX) - 1; ++i) region->name[i] = PREFIX[i];
        for (unsigned j = 0; j < sizeof(random); ++j) {
            region->name[i++] = hex[random[j] >> 4];
            region->name[i++] = hex[random[j] & 15];
        }
        region->name[i] = 0;
        region->descriptor = shm_open(region->name, O_RDWR | O_CREAT | O_EXCL, 0600);
        if (region->descriptor >= 0 || errno != EEXIST) break;
    }
    if (region->descriptor < 0) { int saved = errno; free(region); fail(saved); return NULL; }
    if (ftruncate(region->descriptor, (int64_t)length)) goto failed;
    region->address = mmap(NULL, length, 3, 1, region->descriptor, 0);
    if (region->address == (void *)(uintptr_t)UINTPTR_MAX) goto failed;
    region->length = length;
    lock(&regions_lock);
    region->next = regions;
    regions = region;
    unlock(&regions_lock);
    return region;
failed: {
    int saved = errno;
    close(region->descriptor); shm_unlink(region->name); free(region); fail(saved);
    return NULL;
}
}

void *xsim_xpc_shmem_region_address(xsim_xpc_shmem_region *region) { return region ? region->address : NULL; }
size_t xsim_xpc_shmem_region_length(xsim_xpc_shmem_region *region) { return region ? region->length : 0; }
const char *xsim_xpc_shmem_region_name(xsim_xpc_shmem_region *region) { return region ? region->name : NULL; }

int xsim_xpc_shmem_region_release(xsim_xpc_shmem_region *region)
{
    lock(&regions_lock);
    struct xsim_xpc_shmem_region **slot = &regions;
    while (*slot && *slot != region) slot = &(*slot)->next;
    if (!*slot) { unlock(&regions_lock); return fail(EINVAL); }
    *slot = region->next;
    unlock(&regions_lock);
    int saved = 0;
    if (shm_unlink(region->name) && errno != ENOENT) saved = errno;
    if (munmap(region->address, region->length) && !saved) saved = errno;
    if (close(region->descriptor) && !saved) saved = errno;
    free(region);
    return saved ? fail(saved) : 0;
}

void *xsim_xpc_shmem_create(const void *address, size_t length)
{
    if (!address || !length) { fail(EINVAL); return NULL; }
    char name[NAME_CAPACITY];
    uint64_t offset = 0;
    int found = 0;
    lock(&regions_lock);
    for (struct xsim_xpc_shmem_region *region = regions; region; region = region->next) {
        uintptr_t at = (uintptr_t)address, base = (uintptr_t)region->address;
        if (at < base || at - base > region->length || length > region->length - (at - base)) continue;
        offset = at - base;
        for (size_t i = 0; i < NAME_CAPACITY; ++i) {
            name[i] = region->name[i];
            if (!name[i]) break;
        }
        found = 1; break;
    }
    unlock(&regions_lock);
    if (!found) { fail(ENOTSUP); return NULL; }
    return xsim_xpc_shmem_create_posix_slice(name, offset, length);
}

#ifndef XSIM_XPC_NO_PUBLIC_HOOKS
void *xpc_shmem_create(const void *address, size_t length) { return xsim_xpc_shmem_create(address, length); }
size_t xpc_shmem_map(void *object, void **address) { return xsim_xpc_shmem_map(object, address); }
#endif
