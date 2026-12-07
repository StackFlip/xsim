#ifndef XSIM_PLATFORM_COMPAT_H
#define XSIM_PLATFORM_COMPAT_H
#include <stddef.h>
#include <stdint.h>
unsigned long _platform_memcmp_zero_aligned8(const void *, size_t);
uint64_t os_security_config_get(void);
void xsim_platform_config_init(const char *const *);
void _os_log_simple(const void *, const uint8_t *, const uint8_t *, uintptr_t,
                    uint8_t, const char *, const char *, ...);
#endif
