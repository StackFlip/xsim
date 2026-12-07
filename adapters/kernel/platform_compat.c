/* Platform ABI additions. The zero comparator follows the published
 * aligned-eight contract. Simple logs are formatted by Darling's existing
 * libsimple and written to stderr. Security config describes the real absence
 * of Darwin 26 memory protections in this backend; requesting those flags in
 * the loader's apple vector fails instead of advertising unapplied protection.
 */
#include "platform_compat.h"
#include <stdarg.h>

extern void abort(void) __attribute__((noreturn));
extern void _simple_vdprintf(int, const char *, va_list);
extern void _simple_dprintf(int, const char *, ...);

unsigned long _platform_memcmp_zero_aligned8(const void *buffer, size_t size)
{
    const uint64_t *words = buffer;
    uint64_t bits = 0;
    for (size_t index = 0; index < size / 8; index++) bits |= words[index];
    return bits != 0;
}

static int key_matches(const char *value)
{
    const char *key = "security_config=";
    while (*key && *value == *key) { key++; value++; }
    return !*key;
}

void xsim_platform_config_init(const char *const *apple)
{
    if (!apple) return;
    for (; *apple; apple++) {
        if (!key_matches(*apple)) continue;
        const char *value = *apple + sizeof("security_config=") - 1;
        if (value[0] != '0' || value[1] != 'x' || !value[2]) abort();
        uint64_t config = 0;
        for (value += 2; *value; value++) {
            unsigned int digit;
            if (*value >= '0' && *value <= '9') digit = *value - '0';
            else if (*value >= 'a' && *value <= 'f') digit = *value - 'a' + 10;
            else if (*value >= 'A' && *value <= 'F') digit = *value - 'A' + 10;
            else abort();
            if (config > UINT64_MAX / 16) abort();
            config = config * 16 + digit;
        }
        if (config) {
            _simple_dprintf(2, "xsim: requested Darwin security configuration is unsupported\n");
            abort();
        }
    }
}

extern void __libplatform_init(void);

#ifdef XSIM_PLATFORM_UNFAIR_LOCK_POINTER_DELTA
void xsim_os_unfair_lock_lock(void *lock)
{
    void (*original)(void *) = (void (*)(void *))
        ((uintptr_t)&__libplatform_init + XSIM_PLATFORM_UNFAIR_LOCK_POINTER_DELTA);
    original(lock);
}

void xsim_os_unfair_lock_unlock(void *lock)
{
    void (*original)(void *) = (void (*)(void *))
        ((uintptr_t)&__libplatform_init + XSIM_PLATFORM_UNFAIR_UNLOCK_POINTER_DELTA);
    original(lock);
}
#endif

void xsim_platform_pfz_setup(const char *const *apple)
{
#ifndef XSIM_PLATFORM_PFZ_POINTER_DELTA
#error The build must validate the original platform PFZ function offset
#endif
    void (*original)(const char *const *) =
        (void (*)(const char *const *))((uintptr_t)&__libplatform_init + XSIM_PLATFORM_PFZ_POINTER_DELTA);
    original(apple);
    xsim_platform_config_init(apple);
}

uint64_t os_security_config_get(void)
{
    /* The pinned loader/backend supplies no enabled Darwin security policies.
     * Nonzero supplied policy requests are rejected during platform init.
     */
    return 0;
}

void _os_log_simple(const void *sender, const uint8_t *sender_uuid, const uint8_t *cache_uuid,
                    uintptr_t cache_address, uint8_t type, const char *subsystem,
                    const char *format, ...)
{
    (void)sender; (void)sender_uuid; (void)cache_uuid; (void)cache_address;
    _simple_dprintf(2, "xsim log type=%u subsystem=%s: ", type, subsystem ? subsystem : "");
    va_list arguments;
    va_start(arguments, format);
    _simple_vdprintf(2, format, arguments);
    va_end(arguments);
    _simple_dprintf(2, "\n");
}
