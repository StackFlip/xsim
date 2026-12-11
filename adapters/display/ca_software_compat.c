/* Decline unavailable Metal only at the checked Apple compositor callsite.
 * Apple's existing SimServer NULL-renderer branches construct and use its
 * own SWContext. This library does not construct a renderer, alter layer
 * trees, modify Apple code, or claim that an MTLDevice exists. */
#include <stdint.h>
#include <stddef.h>

struct DlInfo { const char *path; void *base; const char *symbol; void *address; };
extern int dladdr(const void *, struct DlInfo *);
extern char *getenv(const char *);
extern int printf(const char *, ...);
extern int fflush(void *);
extern void *MTLCreateSystemDefaultDevice(void);

static void *declineCompositorMetal(void);
/* Retain the original two-level target. Reading it through volatile storage
 * avoids resolving the fallback through an already interposed dlsym symbol. */
__attribute__((used, section("__DATA,__interpose")))
static struct { const void *replacement; void *(*original)(void); }
interpose = { declineCompositorMetal, MTLCreateSystemDefaultDevice };

#if defined(__x86_64__)
static int equals(const unsigned char *a, const unsigned char *b, size_t size)
{
    for (size_t i = 0; i < size; ++i) if (a[i] != b[i]) return 0;
    return 1;
}
#endif

int xsim_ca_software_check_image(const void *address)
{
#if defined(__x86_64__)
    static const unsigned char uuid[16] = {
        0xcf,0xc8,0xfd,0xdc,0x7c,0x8a,0x33,0x7e,
        0x85,0x11,0x9c,0x20,0x1e,0x36,0x02,0x79
    };
    const unsigned char *base = address;
    if (!base) return -1;
    const uint32_t *header = address;
    if (header[0] != 0xfeedfacf || header[1] != 0x01000007 ||
        header[4] > 512 || header[5] > 65536) return -1;
    size_t cursor = 32, end = cursor + header[5];
    int correctUUID = 0;
    for (uint32_t i = 0; i < header[4]; ++i) {
        if (cursor + 8 > end) return -1;
        const uint32_t *command = (const void *)(base + cursor);
        if (command[1] < 8 || cursor + command[1] > end) return -1;
        if (command[0] == 0x1b && command[1] == 24)
            correctUUID = equals(base + cursor + 8, uuid, sizeof(uuid));
        cursor += command[1];
    }
    if (!correctUUID) return -1;
    /* Check the real context selection and both existing CPU fallbacks. */
    static const unsigned char contextCall[] = {0xe8,0xfb,0x87,0x02,0x00};
    static const unsigned char updateFallback[] = {
        0x4c,0x89,0xe7,0x48,0x89,0xde,0x5b,0x41,0x5c,
        0x41,0x5e,0x41,0x5f,0x5d,0xe9,0x27,0x80,0x0d,0x00
    };
    static const unsigned char surfaceFallback[] = {0xe9,0x76,0x7f,0x0d,0x00};
    static const unsigned char cpuConstructor[] = {
        0x55,0x48,0x89,0xe5,0x41,0x56,0x53,0x48,0x89,0xfb
    };
    return equals(base + 0x2ed2a2, contextCall, sizeof(contextCall)) &&
           equals(base + 0x1a853a, updateFallback, sizeof(updateFallback)) &&
           equals(base + 0x1a8637, surfaceFallback, sizeof(surfaceFallback)) &&
           equals(base + 0x280648, cpuConstructor, sizeof(cpuConstructor)) ? 0 : -1;
#else
    (void)address;
    return -1;
#endif
}

static void *declineCompositorMetal(void)
{
    const char *enabled = getenv("XSIM_CA_SOFTWARE_RENDERER");
    if (enabled && enabled[0] == '1' && enabled[1] == '\0') {
        struct DlInfo info;
        void *caller = __builtin_return_address(0);
        if (dladdr(caller, &info) &&
            (uintptr_t)caller - (uintptr_t)info.base == 0x2ed2a7 &&
            xsim_ca_software_check_image(info.base) == 0) {
            printf("xsim_ca_software: checked QuartzCore compositor has no Metal device; using Apple's NULL-renderer fallback\n");
            fflush(0);
            return 0;
        }
    }
    void *(*original)(void) =
        ((volatile __typeof__(interpose) *)&interpose)->original;
    return original();
}
