/* Decline unavailable Metal only at the checked Apple compositor callsite.
 * Apple's existing SimServer NULL-renderer branches construct and use its
 * own SWContext. This library does not construct a renderer, alter layer
 * trees, modify Apple code, or claim that an MTLDevice exists. */
#include <stdint.h>
#include <stddef.h>

#if defined(__aarch64__)
#define APPLE_CPU_TYPE 0x0100000cu
#elif defined(__x86_64__)
#define APPLE_CPU_TYPE 0x01000007u
#else
#error "Unsupported simulator architecture"
#endif
/* Return address of the device request in QuartzCore's CAMetalContextCreate. */
#if defined(__aarch64__)
enum { CONTEXT_RETURN = 0x28cc50 };
#else
enum { CONTEXT_RETURN = 0x2ed2a7 };
#endif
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

static int equals(const unsigned char *a, const unsigned char *b, size_t size)
{
    for (size_t i = 0; i < size; ++i) if (a[i] != b[i]) return 0;
    return 1;
}

int xsim_ca_software_check_image(const void *address)
{
    /* The real context selection and both existing CPU fallbacks. */
#if defined(__aarch64__)
    static const unsigned char uuid[16] = {
        0x8b,0xe3,0x60,0xdf,0xf6,0x8a,0x37,0xc7,
        0x99,0xee,0xdd,0xaf,0x3d,0xa9,0xa9,0x9f
    };
    static const unsigned char contextCall[] = {0x70,0x98,0x00,0x94};
    static const unsigned char updateFallback[] = {
        0xe0,0x03,0x16,0xaa,0xe1,0x03,0x13,0xaa,0xfd,0x7b,0x42,0xa9,
        0xf4,0x4f,0x41,0xa9,0xf6,0x57,0xc3,0xa8,0x69,0xf8,0x02,0x14
    };
    static const unsigned char surfaceFallback[] = {0x3f,0xf8,0x02,0x14};
    static const unsigned char cpuConstructor[] = {
        0xf6,0x57,0xbd,0xa9,0xf4,0x4f,0x01,0xa9,0xfd,0x7b,0x02,0xa9,
        0xfd,0x83,0x00,0x91,0xf3,0x03,0x00,0xaa
    };
    enum { UPDATE = 0x16d80c, SURFACE_AT = 0x16d918, CONSTRUCTOR = 0x22bab8 };
#else
    static const unsigned char uuid[16] = {
        0xcf,0xc8,0xfd,0xdc,0x7c,0x8a,0x33,0x7e,
        0x85,0x11,0x9c,0x20,0x1e,0x36,0x02,0x79
    };
    static const unsigned char contextCall[] = {0xe8,0xfb,0x87,0x02,0x00};
    static const unsigned char updateFallback[] = {
        0x4c,0x89,0xe7,0x48,0x89,0xde,0x5b,0x41,0x5c,
        0x41,0x5e,0x41,0x5f,0x5d,0xe9,0x27,0x80,0x0d,0x00
    };
    static const unsigned char surfaceFallback[] = {0xe9,0x76,0x7f,0x0d,0x00};
    static const unsigned char cpuConstructor[] = {
        0x55,0x48,0x89,0xe5,0x41,0x56,0x53,0x48,0x89,0xfb
    };
    enum { UPDATE = 0x1a853a, SURFACE_AT = 0x1a8637, CONSTRUCTOR = 0x280648 };
#endif
    const unsigned char *base = address;
    if (!base) return -1;
    const uint32_t *header = address;
    if (header[0] != 0xfeedfacf || header[1] != APPLE_CPU_TYPE ||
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
    return equals(base + CONTEXT_RETURN - sizeof(contextCall), contextCall, sizeof(contextCall)) &&
           equals(base + UPDATE, updateFallback, sizeof(updateFallback)) &&
           equals(base + SURFACE_AT, surfaceFallback, sizeof(surfaceFallback)) &&
           equals(base + CONSTRUCTOR, cpuConstructor, sizeof(cpuConstructor)) ? 0 : -1;
}

static void *declineCompositorMetal(void)
{
    const char *enabled = getenv("XSIM_CA_SOFTWARE_RENDERER");
    if (enabled && enabled[0] == '1' && enabled[1] == '\0') {
        struct DlInfo info;
        void *caller = __builtin_return_address(0);
        if (dladdr(caller, &info) &&
            (uintptr_t)caller - (uintptr_t)info.base == CONTEXT_RETURN &&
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
