/* Opt-in zero-copy receive of large XPC data for Darling's host libxpc.dylib.
 * Mirrors xpc_string_wire.c: macOS-host-only and never replaces Apple XPC
 * methods. libxpc reads shared memory, out-of-line message bodies and large
 * data itself, but it copies the bytes of a data object above 16 KiB out of
 * the sender's memory entry. Here the entry stays mapped, read-only, for as
 * long as the data object lives. */
#include <stddef.h>
#include <stdint.h>

#define XPC_WIRE_DATA_TAG 0x8000u
#define XPC_DATA_INLINE_LIMIT 0x4000u
#define MACH_MSG_TYPE_PORT_SEND 0x11u
#define VM_FLAGS_ANYWHERE 1
#define VM_PROT_IS_MASK_RW 0x43
#define VM_INHERIT_NONE 2
#define WIRE_FAIL_LOG_LIMIT 64u

extern uint32_t mach_task_self_;
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_vm_map(uint32_t, uint64_t *, uint64_t, uint64_t, int,
                       uint32_t, uint64_t, int, int, int, int);
extern int mach_vm_deallocate(uint32_t, uint64_t, uint64_t);

extern void *objc_getClass(const char *);
extern void *object_getClass(void *);
extern void *sel_registerName(const char *);
extern void *class_getMethodImplementation(void *, void *);
extern void *class_replaceMethod(void *, void *, void *, const char *);
extern void *objc_msgSend(void *, void *, ...);

struct ImageInfo {
    const char *name;
    void *base;
    const char *symbol;
    void *address;
};
extern int dladdr(const void *, struct ImageInfo *);
extern void *dlsym(void *, const char *);
#define DARWIN_RTLD_DEFAULT ((void *)(intptr_t)-2)
extern const char *getenv(const char *);
extern int strcmp(const char *, const char *);
extern int printf(const char *, ...), fflush(void *);
extern void exit(int);

static unsigned int wire_fail_logs;
static int (*map_ro_dealloc_fn)(uint32_t, uint64_t, void **, size_t *, size_t *);
static void *(*dispatch_data_create_fn)(const void *, size_t, void *, void *);
static void *(*dispatch_data_create_subrange_fn)(void *, size_t, size_t);
static void (*dispatch_release_fn)(void *);
static void *(*xpc_data_create_with_dispatch_data_fn)(void *);
static void *destructor_munmap_block;
static void *sel_read_u32;
static void *sel_read_port;
static void *sel_consume_region;
static void *sel_alloc;
static void *sel_init_with_bytes;

static int should_log_cap(unsigned int *counter, unsigned int limit)
{
    unsigned int prev = __atomic_load_n(counter, __ATOMIC_RELAXED);
    if (prev >= limit) return 0;
    return __atomic_fetch_add(counter, 1, __ATOMIC_RELAXED) < limit;
}

static void *alloc_xpc_data(void *self_cls, const void *bytes, size_t length)
{
    void *(*send_void)(void *, void *) = (void *)objc_msgSend;
    void *(*init_bytes)(void *, void *, const void *, size_t) = (void *)objc_msgSend;
    void *obj = send_void(self_cls, sel_alloc);
    if (!obj) {
        if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
            printf("Host XPC data alloc failed length=%zu\n", length);
            fflush(0);
        }
        return 0;
    }
    void *inited = init_bytes(obj, sel_init_with_bytes, bytes, length);
    if (!inited && should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
        printf("Host XPC data initWithBytes failed length=%zu\n", length);
        fflush(0);
    }
    return inited;
}

static void *deserialize_data(void *self_cls, void *selector, void *deserializer)
{
    (void)selector;
    if (!deserializer) {
        if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
            printf("Host XPC data deserialize failed: null deserializer\n");
            fflush(0);
        }
        return 0;
    }

    signed char (*read_u32)(void *, void *, uint32_t *) = (void *)objc_msgSend;
    signed char (*consume_region)(void *, void *, size_t, const void **) = (void *)objc_msgSend;
    signed char (*read_port)(void *, void *, uint32_t *, uint32_t) = (void *)objc_msgSend;

    uint32_t tag = 0;
    uint32_t length = 0;

    signed char tag_ok = read_u32(deserializer, sel_read_u32, &tag);
    signed char len_ok = (tag_ok && tag == XPC_WIRE_DATA_TAG)
                             ? read_u32(deserializer, sel_read_u32, &length)
                             : 0;
    if (!tag_ok || tag != XPC_WIRE_DATA_TAG || !len_ok) {
        if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
            printf("Host XPC data deserialize failed: tag_ok=%d tag=0x%x len_ok=%d length=%u\n",
                   (int)tag_ok, tag, (int)len_ok, length);
            fflush(0);
        }
        return 0;
    }

    if (length <= XPC_DATA_INLINE_LIMIT) {
        if (length == 0) {
            unsigned char dummy = 0;
            return alloc_xpc_data(self_cls, &dummy, 0);
        }
        const void *bytes = 0;
        signed char consume_ok = consume_region(deserializer, sel_consume_region,
                                                (size_t)length, &bytes);
        if (!consume_ok || !bytes) {
            if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
                printf("Host XPC data consume failed: ok=%d bytes=%p tag=0x%x length=%u\n",
                       (int)consume_ok, bytes, tag, length);
                fflush(0);
            }
            return 0;
        }
        return alloc_xpc_data(self_cls, bytes, (size_t)length);
    }

    uint32_t port = 0;
    signed char port_ok = read_port(deserializer, sel_read_port,
                                    &port, MACH_MSG_TYPE_PORT_SEND);
    if (!port_ok || !port) {
        if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
            printf("Host XPC data readPort failed: ok=%d port=0x%x tag=0x%x length=%u\n",
                   (int)port_ok, port, tag, length);
            fflush(0);
        }
        if (port) mach_port_deallocate(mach_task_self_, port);
        return 0;
    }

    if (map_ro_dealloc_fn && dispatch_data_create_fn && dispatch_data_create_subrange_fn &&
        dispatch_release_fn && xpc_data_create_with_dispatch_data_fn && destructor_munmap_block) {
        void *base = 0;
        size_t map_size = 0;
        size_t within_page = 0;
        int map_rc = map_ro_dealloc_fn(port, (uint64_t)length, &base, &map_size, &within_page);
        if (map_rc == 0 && base && (size_t)length <= map_size &&
            within_page <= map_size - (size_t)length) {
            void *leaf = dispatch_data_create_fn(base, map_size, 0, destructor_munmap_block);
            if (!leaf) {
                mach_vm_deallocate(mach_task_self_, (uint64_t)(uintptr_t)base, (uint64_t)map_size);
                return 0;
            }
            void *ddata = leaf;
            if (within_page != 0 || (size_t)length != map_size) {
                ddata = dispatch_data_create_subrange_fn(leaf, within_page, (size_t)length);
                dispatch_release_fn(leaf);
                if (!ddata) return 0;
            }
            void *obj = xpc_data_create_with_dispatch_data_fn(ddata);
            dispatch_release_fn(ddata);
            return obj;
        }
        if (map_rc == 0 && base) {
            mach_vm_deallocate(mach_task_self_, (uint64_t)(uintptr_t)base, (uint64_t)map_size);
            return 0;
        }
        if (map_rc == -2) {
            if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
                printf("Host XPC data mmap failed after port dealloc port=%u length=%u\n",
                       port, length);
                fflush(0);
            }
            return 0;
        }
    }

    uint64_t address = 0;
    int kr = mach_vm_map(mach_task_self_, &address, (uint64_t)length, 0,
                         VM_FLAGS_ANYWHERE, port, 0, 0,
                         VM_PROT_IS_MASK_RW, VM_PROT_IS_MASK_RW,
                         VM_INHERIT_NONE);
    if (kr != 0 || !address) {
        printf("Host XPC data mach_vm_map failed kr=%d port=%u length=%u\n",
               kr, port, length);
        fflush(0);
        mach_port_deallocate(mach_task_self_, port);
        return 0;
    }

    void *obj = alloc_xpc_data(self_cls, (const void *)(uintptr_t)address, (size_t)length);
    mach_vm_deallocate(mach_task_self_, address, (uint64_t)length);
    mach_port_deallocate(mach_task_self_, port);
    return obj;
}

static void *require_libxpc_metaclass(const char *class_name)
{
    void *cls = objc_getClass(class_name);
    void *meta = cls ? object_getClass(cls) : 0;
    void *inst_imp = meta ? class_getMethodImplementation(meta, sel_registerName("instanceSize")) : 0;
    struct ImageInfo image = {0};

    if (!meta || !inst_imp || !dladdr(inst_imp, &image) || !image.name ||
        strcmp(image.name, "/usr/lib/system/libxpc.dylib")) {
        printf("Host XPC large data receive unavailable (%s provider=%s)\n",
               class_name, image.name ? image.name : "<none>");
        fflush(0);
        exit(78);
    }
    return meta;
}

__attribute__((constructor)) static void install_host_shmem_wire(void)
{
    const char *enabled = getenv("XSIM_HOST_XPC_SHMEM_WIRE");
    if (!enabled) return;
    if (strcmp(enabled, "1")) exit(78);

    void *data_meta = require_libxpc_metaclass("OS_xpc_data");
    sel_read_u32 = sel_registerName("readU32:");
    sel_read_port = sel_registerName("readPort:type:");
    sel_consume_region = sel_registerName("consume:region:");
    sel_alloc = sel_registerName("alloc");
    sel_init_with_bytes = sel_registerName("initWithBytes:length:");

    /* A null result means libxpc had no reader of its own to replace. */
    if (!class_replaceMethod(data_meta, sel_registerName("deserialize:"),
                             (void *)deserialize_data, "@@:@")) {
        printf("Host XPC large data receive found no OS_xpc_data reader\n");
        fflush(0);
        exit(78);
    }
    map_ro_dealloc_fn = (int (*)(uint32_t, uint64_t, void **, size_t *, size_t *))dlsym(
        DARWIN_RTLD_DEFAULT, "xsim_map_readonly_named_entry_and_dealloc");
    dispatch_data_create_fn = (void *(*)(const void *, size_t, void *, void *))dlsym(
        DARWIN_RTLD_DEFAULT, "dispatch_data_create");
    dispatch_data_create_subrange_fn = (void *(*)(void *, size_t, size_t))dlsym(
        DARWIN_RTLD_DEFAULT, "dispatch_data_create_subrange");
    dispatch_release_fn = (void (*)(void *))dlsym(
        DARWIN_RTLD_DEFAULT, "dispatch_release");
    xpc_data_create_with_dispatch_data_fn = (void *(*)(void *))dlsym(
        DARWIN_RTLD_DEFAULT, "xpc_data_create_with_dispatch_data");
    void *const *munmap_slot = (void *const *)dlsym(
        DARWIN_RTLD_DEFAULT, "_dispatch_data_destructor_munmap");
    destructor_munmap_block = munmap_slot ? *munmap_slot : 0;

    printf("Host XPC large data receive enabled (0x8000>16KiB -> %s)\n",
           (map_ro_dealloc_fn && dispatch_data_create_fn && dispatch_data_create_subrange_fn &&
            dispatch_release_fn && xpc_data_create_with_dispatch_data_fn && destructor_munmap_block)
               ? "zero_copy_munmap"
               : "mach_vm_map");
    fflush(0);
}
