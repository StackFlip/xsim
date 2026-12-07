/* The pinned Darling package has no trap70 handler, but its genuine MIG
 * client/server implements host_create_mach_voucher. Route the trap API to
 * that existing backend and propagate its actual port/error result. */
#include <stdint.h>
extern int _kernelrpc_host_create_mach_voucher(uint32_t,const void *,uint32_t,uint32_t *);
int xsim_host_create_mach_voucher_trap(uint32_t host,const void *recipes,uint32_t size,uint32_t *voucher)
{
    return _kernelrpc_host_create_mach_voucher(host,recipes,size,voucher);
}
