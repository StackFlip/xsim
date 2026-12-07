#ifndef XSIM_XPC_SHMEM_H
#define XSIM_XPC_SHMEM_H

#include <stddef.h>
#include <stdint.h>

#define XSIM_XPC_SHMEM_API_VERSION 1u
#define XSIM_XPC_SHMEM_MAX_LENGTH (128u * 1024u * 1024u + 4096u)

/* All object accessors and type identities must belong to ONE active XPC
 * provider. Objects remain opaque; Apple/Darling layouts are never cast. */
struct xsim_xpc_shmem_api {
    uint32_t version, size;
    const void *dictionary_type, *uint64_type, *string_type, *shmem_type;
    const void *(*get_type)(void *);
    void *(*dictionary_create)(const char *const *, const void *const *, size_t);
    void (*dictionary_set_uint64)(void *, const char *, uint64_t);
    void (*dictionary_set_string)(void *, const char *, const char *);
    uint64_t (*dictionary_get_uint64)(void *, const char *);
    const char *(*dictionary_get_string)(void *, const char *);
    void *(*dictionary_get_value)(void *, const char *);
    size_t (*native_shmem_map)(void *, void **);
};

int xsim_xpc_shmem_set_api(const struct xsim_xpc_shmem_api *);
int xsim_xpc_shmem_use_provider(const char *dylib_path);

/* Existing storage: descriptor creation borrows the name; it does not take
 * unlink ownership. The actual owner must retain the allocation until peers
 * have opened it. Offset must be page-aligned. */
void *xsim_xpc_shmem_create_posix(const char *name, size_t length);
void *xsim_xpc_shmem_create_posix_slice(const char *name, uint64_t offset, size_t length);
size_t xsim_xpc_shmem_map(void *object, void **address);
int xsim_xpc_shmem_unmap(void *address, size_t length);

/* Registered storage makes the generic create hook genuinely share this
 * existing allocation; unregistered pointers return unsupported. */
typedef struct xsim_xpc_shmem_region xsim_xpc_shmem_region;
xsim_xpc_shmem_region *xsim_xpc_shmem_allocate(size_t length);
void *xsim_xpc_shmem_region_address(xsim_xpc_shmem_region *);
size_t xsim_xpc_shmem_region_length(xsim_xpc_shmem_region *);
const char *xsim_xpc_shmem_region_name(xsim_xpc_shmem_region *);
int xsim_xpc_shmem_region_release(xsim_xpc_shmem_region *);
void *xsim_xpc_shmem_create(const void *address, size_t length);

/* Exported replacements need actual dyld interposition/checked binding.
 * Merely compiling or loading this file does not replace existing exports. */
void *xpc_shmem_create(const void *address, size_t length);
size_t xpc_shmem_map(void *object, void **address);

#endif
