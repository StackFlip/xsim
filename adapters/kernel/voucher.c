/* Forward voucher clearing to the callback table registered with libkernel.
 * Darling's release deliberately omits the public clear wrapper. The table is
 * private, so the checked adapter build obtains its address relative to the
 * exported mach_msg function from this exact kernel dylib's symbol table.
 */
#include <stdint.h>

extern int mach_msg(void *,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t);

struct voucher_functions {
    unsigned long version;
    int (*set)(void *message);
    void (*clear)(void *message);
    void *(*adopt)(void *message);
    void (*revert)(void *state);
};

void voucher_mach_msg_clear(void *message) {
    uintptr_t address=(uintptr_t)&mach_msg+XSIM_VOUCHER_POINTER_DELTA;
    struct voucher_functions **slot=(void *)address;
    struct voucher_functions *functions=*slot;
    if (functions && functions->clear) {
        functions->clear(message);
    }
}
