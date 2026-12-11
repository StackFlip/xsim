#ifndef XSIM_DISPLAY_APPLE_IMAGE_H
#define XSIM_DISPLAY_APPLE_IMAGE_H
#include <stdint.h>
#include <stddef.h>
struct xsim_dl_info { const char *path; void *base; const char *symbol; void *address; };
extern int dladdr(const void *, struct xsim_dl_info *);
#if defined(__x86_64__)
#define XSIM_APPLE_IMAGE_CPUTYPE 0x01000007u
#elif defined(__aarch64__) || defined(__arm64__)
#define XSIM_APPLE_IMAGE_CPUTYPE 0x0100000cu
#else
#error "Unsupported Mach-O CPU architecture"
#endif
/* Only image identity is read here. No private object layout is assumed. */
static inline int xsim_apple_image_uuid(const void *symbol, const char *expected)
{
    struct xsim_dl_info info = {0};
    if (!symbol || !dladdr(symbol, &info) || !expected) return 0;
    unsigned length = 0;
    while (length < 33 && expected[length]) ++length;
    if (length != 32) return 0;
    const uint32_t *header = info.base;
    if (!header || header[0] != 0xfeedfacf || header[1] != XSIM_APPLE_IMAGE_CPUTYPE ||
        header[4] > 256 || header[5] > 1048576) return 0;
    const unsigned char *cursor = (const void *)(header + 8);
    const unsigned char *end = cursor + header[5];
    const unsigned char *uuid = 0;
    for (uint32_t i = 0; i < header[4]; ++i) {
        if ((size_t)(end - cursor) < 8) return 0;
        const uint32_t *command = (const void *)cursor;
        if (command[1] < 8 || command[1] > (size_t)(end - cursor)) return 0;
        if (command[0] == 0x1b && command[1] == 24) uuid = cursor + 8;
        cursor += command[1];
    }
    if (!uuid) return 0;
    const char *hex = "0123456789abcdef";
    for (unsigned i = 0; i < 16; ++i)
        if (expected[i * 2] != hex[uuid[i] >> 4] || expected[i * 2 + 1] != hex[uuid[i] & 15]) return 0;
    return 1;
}
#endif
