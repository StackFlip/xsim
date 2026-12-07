#ifndef XSIM_BOOTARGS_H
#define XSIM_BOOTARGS_H
#include <stddef.h>
typedef long (*xsim_sysctlbyname_function)(const char *,size_t,void *,size_t *,void *,size_t);
int xsim_bootargs_set_fallback(xsim_sysctlbyname_function);
/* Raw Darwin syscall274 ABI: counts/result zero or negative Darwin errno.
 * kern.bootargs and real Linux boot-session identity are adapted; other names
 * reach the original handler. */
long xsim_sysctlbyname_bootargs(const char *,size_t,void *,size_t *,void *,size_t);
#endif
