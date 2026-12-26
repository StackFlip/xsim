/* Runs the check in runtime_host_init.c that decides which screen library may get the server port. */
#include <stdint.h>
extern void abort(void);
extern int strcmp(const char *, const char *);

static const char *path = "/bridges/XsimScreenSim.dylib";
static int opens = 1, has_setter = 1, has_getter = 1;
static const uint32_t *version;
static void setter(uint32_t port) { (void)port; }
static uint32_t getter(void) { return 0; }
static void *fake_dlopen(const char *name, int mode) { (void)mode; return opens && name == path ? &opens : 0; }
static void *fake_dlsym(void *library, const char *name)
{
    if (library != &opens) return 0;
    if (!strcmp(name, "_SFBSetServerPort")) return has_setter ? (void *)(uintptr_t)setter : 0;
    if (!strcmp(name, "_SFBGetServerPort")) return has_getter ? (void *)(uintptr_t)getter : 0;
    if (!strcmp(name, "xsim_screen_version")) return (void *)(uintptr_t)version;
    return 0;
}
static const char *fake_getenv(const char *name) { return strcmp(name, "SIMULATOR_FRAMEBUFFER_FRAMEWORK") ? 0 : path; }

#define dlopen(name, mode) fake_dlopen(name, mode)
#define dlsym(library, name) fake_dlsym(library, name)
#define getenv(name) fake_getenv(name)
#include "../adapters/display/runtime_host_init.c"

#define CHECK(condition) do { if (!(condition)) { printf("line %d: %s\n", __LINE__, #condition); fflush(0); abort(); } } while (0)

int main(void)
{
    static const uint32_t same = XSIM_SCREEN_VERSION, newer = XSIM_SCREEN_VERSION + 1;
    uint32_t (*get)(void) = 0;
    /* A library that is neither ours nor the exact Apple image gets nothing. */
    CHECK(open_screen_library(&get) == 45 && !get && !set_sfb);
    version = &newer;
    CHECK(open_screen_library(&get) == 45 && !get && !set_sfb);
    version = &same;
    has_getter = 0;
    CHECK(open_screen_library(&get) == 45 && !set_sfb);
    has_getter = 1, has_setter = 0;
    CHECK(open_screen_library(&get) == 45 && !set_sfb);
    has_setter = 1, opens = 0;
    CHECK(open_screen_library(&get) == 45 && !set_sfb);
    opens = 1;
    CHECK(open_screen_library(&get) == 0 && get == getter && set_sfb == setter);
    path = "relative.dylib";
    CHECK(open_screen_library(&get) == 22);
    path = 0;
    CHECK(open_screen_library(&get) == 22);
    return 0;
}
