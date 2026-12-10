/* Opt-in native XPC shmem, large data, and OOL @XPC v5 body deserialization
 * for Darling's host libxpc.dylib. Mirrors xpc_string_wire.c: macOS-host-only
 * and never replaces Apple XPC methods. Handles mode-0 @XPC v5 tag 0xc000
 * ({ u32 tag, u64 length, mach_port_t send_right }) mapped with VM_INHERIT_NONE,
 * tag 0x8000 (> 16 KiB) Mach memory entries, and complex descriptor[0] OOL
 * @XPC bodies when inline message bytes are empty. */
#include <stddef.h>
#include <stdint.h>

#define DARWIN_EINVAL 22
#define DARWIN_ENOTSUP 45
#define DARWIN_EIO 5
#define XPC_WIRE_SHMEM_TAG 0xc000u
#define XPC_WIRE_DATA_TAG 0x8000u
#define XPC_DATA_INLINE_LIMIT 0x4000u
#define MACH_MSG_TYPE_PORT_SEND 0x11u
#define MACH_MSGH_BITS_COMPLEX 0x80000000u
#define MACH_MSG_OOL_DESCRIPTOR 1u
#define MACH_MSG_OOL_VOLATILE_DESCRIPTOR 3u
#define XPC_DESER_LENGTH_OFFSET 0x18u
#define XPC_DESER_OFFSET_OFFSET 0x20u
#define XPC_DESER_BUFFER_OFFSET 0x28u
#define VM_FLAGS_ANYWHERE 1
#define VM_PROT_IS_MASK_RW 0x43
#define VM_INHERIT_NONE 2
#define SHMEM_TABLE_CAPACITY 8192u
#define OOL_TABLE_CAPACITY 2048u
#define WIRE_FAIL_LOG_LIMIT 64u
#define OOL_UNPACK_LOG_LIMIT 8u

#pragma pack(push, 4)
typedef struct {
    uint32_t msgh_bits;
    uint32_t msgh_size;
    uint32_t msgh_remote_port;
    uint32_t msgh_local_port;
    uint32_t msgh_voucher_port;
    int32_t msgh_id;
} mach_msg_header_t;

typedef struct {
    uint32_t msgh_descriptor_count;
} mach_msg_body_t;

typedef struct {
    mach_msg_header_t header;
    mach_msg_body_t body;
} mach_msg_base_t;

typedef struct {
    uint64_t address;
    uint8_t deallocate;
    uint8_t copy;
    uint8_t pad1;
    uint8_t type;
    uint32_t size;
} mach_msg_ool_descriptor_t;
#pragma pack(pop)

_Static_assert(sizeof(mach_msg_header_t) == 24, "mach_msg_header_t must be 24 bytes");
_Static_assert(sizeof(mach_msg_base_t) == 28, "mach_msg_base_t must be 28 bytes");
_Static_assert(sizeof(mach_msg_ool_descriptor_t) == 16, "mach_msg_ool_descriptor_t must be 16 bytes");
_Static_assert(offsetof(mach_msg_ool_descriptor_t, address) == 0, "ool address offset");
_Static_assert(offsetof(mach_msg_ool_descriptor_t, deallocate) == 8, "ool deallocate offset");
_Static_assert(offsetof(mach_msg_ool_descriptor_t, copy) == 9, "ool copy offset");
_Static_assert(offsetof(mach_msg_ool_descriptor_t, type) == 11, "ool type offset");
_Static_assert(offsetof(mach_msg_ool_descriptor_t, size) == 12, "ool size offset");

extern uint32_t mach_task_self_;
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_vm_map(uint32_t, uint64_t *, uint64_t, uint64_t, int,
                       uint32_t, uint64_t, int, int, int, int);
extern int mach_vm_deallocate(uint32_t, uint64_t, uint64_t);
extern const void *dispatch_mach_msg_get_msg(void *message, size_t *size_ptr);

extern const unsigned char _xpc_type_shmem;
extern const void *xpc_get_type(void *);
extern void xpc_release(void *);

extern void *objc_getClass(const char *);
extern void *object_getClass(void *);
extern void *class_getSuperclass(void *);
extern void *sel_registerName(const char *);
extern void *class_getMethodImplementation(void *, void *);
extern int class_addMethod(void *, void *, void *, const char *);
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
extern int *__error(void);

struct ShmemSlot {
    void *obj;
    uint32_t port;
    uint64_t length;
};

struct OolSlot {
    void *deser;
    uint64_t addr;
    uint64_t size;
};

static struct ShmemSlot shmem_slots[SHMEM_TABLE_CAPACITY];
static volatile int shmem_lock;
static struct OolSlot ool_slots[OOL_TABLE_CAPACITY];
static volatile int ool_lock;
static unsigned int wire_fail_logs;
static unsigned int ool_unpack_logs;
static void (*super_dealloc)(void *, void *);
static void *(*orig_init_without_header)(void *, void *, void *);
static void (*orig_deserializer_dealloc)(void *, void *);
static int (*map_ro_dealloc_fn)(uint32_t, uint64_t, void **, size_t *, size_t *);
static void *(*dispatch_data_create_fn)(const void *, size_t, void *, void *);
static void *(*dispatch_data_create_subrange_fn)(void *, size_t, size_t);
static void (*dispatch_release_fn)(void *);
static void *(*xpc_data_create_with_dispatch_data_fn)(void *);
static void *destructor_munmap_block;
static void *sel_read_u32;
static void *sel_read_u64;
static void *sel_read_port;
static void *sel_consume_region;
static void *sel_alloc;
static void *sel_init;
static void *sel_init_with_bytes;

static size_t ptr_hash(const void *p, size_t cap)
{
    uintptr_t v = (uintptr_t)p >> 4;
    return (size_t)((v * 11400714819323198485ULL) & (uintptr_t)(cap - 1u));
}

static void spin_lock(volatile int *lock)
{
    while (__atomic_test_and_set(lock, __ATOMIC_ACQUIRE)) {
#if defined(__x86_64__) || defined(__i386__)
        __builtin_ia32_pause();
#endif
    }
}

static void spin_unlock(volatile int *lock)
{
    __atomic_clear(lock, __ATOMIC_RELEASE);
}

static int should_log_cap(unsigned int *counter, unsigned int limit)
{
    unsigned int prev = __atomic_load_n(counter, __ATOMIC_RELAXED);
    if (prev >= limit) return 0;
    return __atomic_fetch_add(counter, 1, __ATOMIC_RELAXED) < limit;
}

static int track_shmem(void *obj, uint32_t port, uint64_t length)
{
    if (!obj || !port || !length) return -1;
    spin_lock(&shmem_lock);
    size_t idx = ptr_hash(obj, SHMEM_TABLE_CAPACITY);
    for (size_t step = 0; step < SHMEM_TABLE_CAPACITY; ++step) {
        size_t pos = (idx + step) & (SHMEM_TABLE_CAPACITY - 1u);
        if (!shmem_slots[pos].obj || shmem_slots[pos].obj == obj) {
            shmem_slots[pos].obj = obj;
            shmem_slots[pos].port = port;
            shmem_slots[pos].length = length;
            spin_unlock(&shmem_lock);
            return 0;
        }
    }
    spin_unlock(&shmem_lock);
    return -1;
}

static int lookup_shmem(const void *obj, uint32_t *out_port, uint64_t *out_length)
{
    if (!obj) return 0;
    spin_lock(&shmem_lock);
    size_t idx = ptr_hash(obj, SHMEM_TABLE_CAPACITY);
    for (size_t step = 0; step < SHMEM_TABLE_CAPACITY; ++step) {
        size_t pos = (idx + step) & (SHMEM_TABLE_CAPACITY - 1u);
        if (!shmem_slots[pos].obj) break;
        if (shmem_slots[pos].obj == obj) {
            *out_port = shmem_slots[pos].port;
            *out_length = shmem_slots[pos].length;
            spin_unlock(&shmem_lock);
            return 1;
        }
    }
    spin_unlock(&shmem_lock);
    return 0;
}

static int take_shmem(const void *obj, uint32_t *out_port, uint64_t *out_length)
{
    if (!obj) return 0;
    spin_lock(&shmem_lock);
    size_t idx = ptr_hash(obj, SHMEM_TABLE_CAPACITY);
    for (size_t step = 0; step < SHMEM_TABLE_CAPACITY; ++step) {
        size_t pos = (idx + step) & (SHMEM_TABLE_CAPACITY - 1u);
        if (!shmem_slots[pos].obj) break;
        if (shmem_slots[pos].obj == obj) {
            *out_port = shmem_slots[pos].port;
            *out_length = shmem_slots[pos].length;
            size_t hole = pos;
            size_t cur = (hole + 1u) & (SHMEM_TABLE_CAPACITY - 1u);
            while (shmem_slots[cur].obj) {
                size_t want = ptr_hash(shmem_slots[cur].obj, SHMEM_TABLE_CAPACITY);
                if (((cur - want) & (SHMEM_TABLE_CAPACITY - 1u)) >=
                    ((cur - hole) & (SHMEM_TABLE_CAPACITY - 1u))) {
                    shmem_slots[hole] = shmem_slots[cur];
                    hole = cur;
                }
                cur = (cur + 1u) & (SHMEM_TABLE_CAPACITY - 1u);
            }
            shmem_slots[hole].obj = 0;
            shmem_slots[hole].port = 0;
            shmem_slots[hole].length = 0;
            spin_unlock(&shmem_lock);
            return 1;
        }
    }
    spin_unlock(&shmem_lock);
    return 0;
}

static int track_ool(void *deser, uint64_t addr, uint64_t size)
{
    if (!deser || !addr || !size) return -1;
    spin_lock(&ool_lock);
    size_t idx = ptr_hash(deser, OOL_TABLE_CAPACITY);
    for (size_t step = 0; step < OOL_TABLE_CAPACITY; ++step) {
        size_t pos = (idx + step) & (OOL_TABLE_CAPACITY - 1u);
        if (ool_slots[pos].deser == deser) {
            spin_unlock(&ool_lock);
            return -1;
        }
        if (!ool_slots[pos].deser) {
            ool_slots[pos].deser = deser;
            ool_slots[pos].addr = addr;
            ool_slots[pos].size = size;
            spin_unlock(&ool_lock);
            return 0;
        }
    }
    spin_unlock(&ool_lock);
    return -1;
}

static int take_ool(const void *deser, uint64_t *out_addr, uint64_t *out_size)
{
    if (!deser) return 0;
    spin_lock(&ool_lock);
    size_t idx = ptr_hash(deser, OOL_TABLE_CAPACITY);
    for (size_t step = 0; step < OOL_TABLE_CAPACITY; ++step) {
        size_t pos = (idx + step) & (OOL_TABLE_CAPACITY - 1u);
        if (!ool_slots[pos].deser) break;
        if (ool_slots[pos].deser == deser) {
            *out_addr = ool_slots[pos].addr;
            *out_size = ool_slots[pos].size;
            size_t hole = pos;
            size_t cur = (hole + 1u) & (OOL_TABLE_CAPACITY - 1u);
            while (ool_slots[cur].deser) {
                size_t want = ptr_hash(ool_slots[cur].deser, OOL_TABLE_CAPACITY);
                if (((cur - want) & (OOL_TABLE_CAPACITY - 1u)) >=
                    ((cur - hole) & (OOL_TABLE_CAPACITY - 1u))) {
                    ool_slots[hole] = ool_slots[cur];
                    hole = cur;
                }
                cur = (cur + 1u) & (OOL_TABLE_CAPACITY - 1u);
            }
            ool_slots[hole].deser = 0;
            ool_slots[hole].addr = 0;
            ool_slots[hole].size = 0;
            spin_unlock(&ool_lock);
            return 1;
        }
    }
    spin_unlock(&ool_lock);
    return 0;
}

static void *deserialize_shmem(void *self_cls, void *selector, void *deserializer)
{
    (void)selector;
    if (!deserializer) {
        if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
            printf("Host XPC shmem deserialize failed: null deserializer\n");
            fflush(0);
        }
        return 0;
    }

    signed char (*read_u32)(void *, void *, uint32_t *) = (void *)objc_msgSend;
    signed char (*read_u64)(void *, void *, uint64_t *) = (void *)objc_msgSend;
    signed char (*read_port)(void *, void *, uint32_t *, uint32_t) = (void *)objc_msgSend;
    void *(*send_void)(void *, void *) = (void *)objc_msgSend;

    uint32_t tag = 0;
    uint64_t length = 0;
    uint32_t port = 0;

    signed char tag_ok = read_u32(deserializer, sel_read_u32, &tag);
    signed char len_ok = (tag_ok && tag == XPC_WIRE_SHMEM_TAG)
                             ? read_u64(deserializer, sel_read_u64, &length)
                             : 0;
    if (!tag_ok || tag != XPC_WIRE_SHMEM_TAG || !len_ok ||
        !length || length > (uint64_t)SIZE_MAX) {
        if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
            printf("Host XPC shmem deserialize failed: tag_ok=%d tag=0x%x len_ok=%d length=%llu\n",
                   (int)tag_ok, tag, (int)len_ok, (unsigned long long)length);
            fflush(0);
        }
        return 0;
    }

    signed char port_ok = read_port(deserializer, sel_read_port,
                                    &port, MACH_MSG_TYPE_PORT_SEND);
    if (!port_ok || !port) {
        if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
            printf("Host XPC shmem readPort failed: ok=%d port=0x%x tag=0x%x length=%llu\n",
                   (int)port_ok, port, tag, (unsigned long long)length);
            fflush(0);
        }
        if (port) mach_port_deallocate(mach_task_self_, port);
        return 0;
    }

    void *obj = send_void(self_cls, sel_alloc);
    if (obj) obj = send_void(obj, sel_init);
    if (!obj || track_shmem(obj, port, length)) {
        if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
            printf("Host XPC shmem alloc/track failed: obj=%p port=0x%x tag=0x%x length=%llu\n",
                   obj, port, tag, (unsigned long long)length);
            fflush(0);
        }
        if (obj) xpc_release(obj);
        mach_port_deallocate(mach_task_self_, port);
        return 0;
    }
    return obj;
}

static void dealloc_shmem(void *self, void *selector)
{
    uint32_t port = 0;
    uint64_t length = 0;
    if (take_shmem(self, &port, &length) && port) {
        mach_port_deallocate(mach_task_self_, port);
    }
    if (super_dealloc) super_dealloc(self, selector);
}

size_t xpc_shmem_map(void *object, void **region)
{
    if (!region) {
        *__error() = DARWIN_EINVAL;
        return 0;
    }
    *region = 0;
    if (!object || xpc_get_type(object) != &_xpc_type_shmem) {
        *__error() = DARWIN_EINVAL;
        return 0;
    }
    uint32_t port = 0;
    uint64_t length = 0;
    if (!lookup_shmem(object, &port, &length) || !port || !length ||
        length > (uint64_t)SIZE_MAX) {
        *__error() = DARWIN_ENOTSUP;
        return 0;
    }
    uint64_t address = 0;
    int kr = mach_vm_map(mach_task_self_, &address, length, 0,
                         VM_FLAGS_ANYWHERE, port, 0, 0,
                         VM_PROT_IS_MASK_RW, VM_PROT_IS_MASK_RW,
                         VM_INHERIT_NONE);
    if (kr != 0 || !address) {
        printf("Host XPC shmem mach_vm_map failed kr=%d port=%u length=%llu\n",
               kr, port, (unsigned long long)length);
        fflush(0);
        *__error() = DARWIN_EIO;
        return 0;
    }
    *region = (void *)(uintptr_t)address;
    return (size_t)length;
}

size_t xpc_shmem_get_length(void *object)
{
    if (!object || xpc_get_type(object) != &_xpc_type_shmem) return 0;
    uint32_t port = 0;
    uint64_t length = 0;
    return lookup_shmem(object, &port, &length) ? (size_t)length : 0;
}

uint32_t _xpc_shmem_get_mach_port(void *object)
{
    if (!object || xpc_get_type(object) != &_xpc_type_shmem) return 0;
    uint32_t port = 0;
    uint64_t length = 0;
    return lookup_shmem(object, &port, &length) ? port : 0;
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

static void *init_without_header_deserializer(void *self, void *selector, void *message)
{
    if (!orig_init_without_header) return 0;

    size_t msg_size = 0;
    mach_msg_base_t *base = message
                                ? (mach_msg_base_t *)(uintptr_t)dispatch_mach_msg_get_msg(message, &msg_size)
                                : 0;
    mach_msg_ool_descriptor_t *desc0 = 0;
    uint64_t ool_addr = 0;
    uint32_t ool_size = 0;
    uint8_t orig_deallocate = 0;
    int has_ool_desc0 = 0;

    if (base &&
        msg_size >= sizeof(mach_msg_base_t) + sizeof(mach_msg_ool_descriptor_t) &&
        (base->header.msgh_bits & MACH_MSGH_BITS_COMPLEX) &&
        base->body.msgh_descriptor_count > 0) {
        desc0 = (mach_msg_ool_descriptor_t *)((unsigned char *)base + sizeof(mach_msg_base_t));
        if ((desc0->type == MACH_MSG_OOL_DESCRIPTOR ||
             desc0->type == MACH_MSG_OOL_VOLATILE_DESCRIPTOR) &&
            desc0->address != 0 && desc0->size > 0) {
            has_ool_desc0 = 1;
            ool_addr = desc0->address;
            ool_size = desc0->size;
            orig_deallocate = desc0->deallocate;
            /* Clear deallocate temporarily so Darling libxpc preserves the OOL
             * buffer while still populating port_arrays from descriptors 1..N-1. */
            desc0->deallocate = 0;
        }
    }

    void *obj = orig_init_without_header(self, selector, message);

    if (has_ool_desc0) {
        const unsigned char *base_bytes = (const unsigned char *)base;
        const unsigned char *cursor =
            obj ? *(const unsigned char *const *)((const char *)obj + XPC_DESER_BUFFER_OFFSET) : 0;
        size_t header_end = (size_t)base->header.msgh_size;
        int empty_inline_body =
            obj != 0 &&
            cursor != 0 &&
            cursor >= base_bytes &&
            header_end <= msg_size &&
            (size_t)(cursor - base_bytes) == header_end;
        if (empty_inline_body) {
            if (track_ool(obj, ool_addr, (uint64_t)ool_size)) {
                mach_vm_deallocate(mach_task_self_, ool_addr, (uint64_t)ool_size);
                if (should_log_cap(&wire_fail_logs, WIRE_FAIL_LOG_LIMIT)) {
                    printf("Host XPC OOL table full; dropping OOL body size=%u\n", ool_size);
                    fflush(0);
                }
                xpc_release(obj);
                return 0;
            }
            /* Keep desc0->deallocate cleared now that this deserializer owns the OOL mapping
             * (matches Apple __xpc_payload_create_from_mach_msg). */
            *(size_t *)((char *)obj + XPC_DESER_LENGTH_OFFSET) = (size_t)ool_size;
            *(size_t *)((char *)obj + XPC_DESER_OFFSET_OFFSET) = 0;
            *(const void **)((char *)obj + XPC_DESER_BUFFER_OFFSET) =
                (const void *)(uintptr_t)ool_addr;
            if (should_log_cap(&ool_unpack_logs, OOL_UNPACK_LOG_LIMIT)) {
                printf("Host XPC OOL body unpacked size=%u\n", ool_size);
                fflush(0);
            }
        } else {
            desc0->deallocate = orig_deallocate;
            if (orig_deallocate) {
                mach_vm_deallocate(mach_task_self_, ool_addr, (uint64_t)ool_size);
            }
        }
    }

    return obj;
}

static void dealloc_deserializer(void *self, void *selector)
{
    uint64_t ool_addr = 0;
    uint64_t ool_size = 0;
    if (take_ool(self, &ool_addr, &ool_size)) {
        mach_vm_deallocate(mach_task_self_, ool_addr, ool_size);
    }
    if (orig_deserializer_dealloc) {
        orig_deserializer_dealloc(self, selector);
    }
}

static void *require_libxpc_class(const char *class_name, void **out_meta, void **out_super)
{
    void *cls = objc_getClass(class_name);
    void *meta = cls ? object_getClass(cls) : 0;
    void *super_cls = cls ? class_getSuperclass(cls) : 0;
    void *inst_sel = sel_registerName("instanceSize");
    void *inst_imp = meta ? class_getMethodImplementation(meta, inst_sel) : 0;
    struct ImageInfo image = {0};

    if (!cls || !meta || (out_super && !super_cls) || !inst_imp ||
        !dladdr(inst_imp, &image) || !image.name ||
        strcmp(image.name, "/usr/lib/system/libxpc.dylib")) {
        printf("Host XPC shmem wire correction unavailable (%s provider=%s)\n",
               class_name, image.name ? image.name : "<none>");
        fflush(0);
        exit(78);
    }
    if (out_meta) *out_meta = meta;
    if (out_super) *out_super = super_cls;
    return cls;
}

__attribute__((constructor)) static void install_host_shmem_wire(void)
{
    const char *enabled = getenv("XSIM_HOST_XPC_SHMEM_WIRE");
    if (!enabled) return;
    if (strcmp(enabled, "1")) exit(78);

    void *meta = 0;
    void *super_cls = 0;
    void *cls = require_libxpc_class("OS_xpc_shmem", &meta, &super_cls);
    void *data_meta = 0;
    require_libxpc_class("OS_xpc_data", &data_meta, 0);
    void *deser_cls = require_libxpc_class("OS_xpc_deserializer", 0, 0);

    sel_read_u32 = sel_registerName("readU32:");
    sel_read_u64 = sel_registerName("readU64:");
    sel_read_port = sel_registerName("readPort:type:");
    sel_consume_region = sel_registerName("consume:region:");
    sel_alloc = sel_registerName("alloc");
    sel_init = sel_registerName("init");
    sel_init_with_bytes = sel_registerName("initWithBytes:length:");

    void *deser_sel = sel_registerName("deserialize:");
    void *dealloc_sel = sel_registerName("dealloc");
    void *init_without_hdr_sel = sel_registerName("initWithoutHeaderWithMessage:");
    super_dealloc = (void (*)(void *, void *))class_getMethodImplementation(super_cls, dealloc_sel);
    orig_init_without_header = (void *(*)(void *, void *, void *))class_replaceMethod(
        deser_cls, init_without_hdr_sel, (void *)init_without_header_deserializer, "@@:@");
    orig_deserializer_dealloc = (void (*)(void *, void *))class_replaceMethod(
        deser_cls, dealloc_sel, (void *)dealloc_deserializer, "v@:");
    if (!super_dealloc ||
        !class_addMethod(meta, deser_sel, (void *)deserialize_shmem, "@@:@") ||
        !class_addMethod(cls, dealloc_sel, (void *)dealloc_shmem, "v@:") ||
        !class_replaceMethod(data_meta, deser_sel, (void *)deserialize_data, "@@:@") ||
        !orig_init_without_header ||
        !orig_deserializer_dealloc) {
        printf("Host XPC shmem wire failed to register OS_xpc_shmem/OS_xpc_data/OS_xpc_deserializer methods\n");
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

    printf("Host XPC shmem+data+ool wire enabled (0xc000 + 0x8000>16KiB -> %s, OOL @XPC body)\n",
           (map_ro_dealloc_fn && dispatch_data_create_fn && dispatch_data_create_subrange_fn &&
            dispatch_release_fn && xpc_data_create_with_dispatch_data_fn && destructor_munmap_block)
               ? "zero_copy_munmap"
               : "mach_vm_map");
    fflush(0);
}
