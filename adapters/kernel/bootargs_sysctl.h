#ifndef XSIM_BOOTARGS_SYSCTL_H
#define XSIM_BOOTARGS_SYSCTL_H
#include <stddef.h>
/* This is our registered emulation property, not an Apple fixed OID. */
#define XSIM_BOOTARGS_OID 0x5853494d
#define XSIM_BOOTSESSIONUUID_OID 0x5853494e
long xsim_sysctl_bootargs(const int *,unsigned int,void *,size_t *,void *,size_t);
#endif
