#include "xpc_shmem.h"

/* Compile with XSIM_XPC_NO_PUBLIC_HOOKS so the target binds Apple's original
 * export, rather than this module's replacement. Only map is intercepted. */
struct map_interpose {
    size_t (*replacement)(void *, void **);
    size_t (*original)(void *, void **);
};

__attribute__((used, section("__DATA,__interpose")))
static const struct map_interpose map_record = {xsim_xpc_shmem_map, xpc_shmem_map};

size_t xsim_xpc_shmem_original_map(void *object, void **address)
{
    /* Prevent folding this into a call through the symbol stub, which dyld
     * interposes. The table's target pointer is the retained original. */
    return ((const volatile struct map_interpose *)&map_record)->original(object, address);
}
