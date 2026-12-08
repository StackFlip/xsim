/* Redirect update_dyld_sim_shared_cache reads of host libsystem dylibs to
 * split-segment stubs when XSIM_DYLD_STUB_LIBS_DIR is set.
 */
#include <stdarg.h>
#include <stddef.h>

extern int open(const char *path, int oflag, ...);
extern const char *getprogname(void);
extern const char *getenv(const char *name);

static size_t cstr_len(const char *s)
{
    size_t n = 0;
    while (s[n]) {
        ++n;
    }
    return n;
}

static int cstr_eq(const char *a, const char *b)
{
    if (!a || !b) {
        return 0;
    }
    while (*a && *a == *b) {
        ++a;
        ++b;
    }
    return *a == *b;
}

static const char *match_target_basename(const char *path)
{
    if (cstr_eq(path, "/usr/lib/system/libsystem_kernel.dylib")) {
        return "libsystem_kernel.dylib";
    }
    if (cstr_eq(path, "/usr/lib/system/libsystem_platform.dylib")) {
        return "libsystem_platform.dylib";
    }
    if (cstr_eq(path, "/usr/lib/system/libsystem_pthread.dylib")) {
        return "libsystem_pthread.dylib";
    }
    return NULL;
}

static const char *maybe_redirect(const char *path, int oflag, char *buf, size_t cap)
{
    if (!path || (oflag & 3) != 0) {
        return path;
    }
    if (!cstr_eq(getprogname(), "update_dyld_sim_shared_cache")) {
        return path;
    }
    const char *base = match_target_basename(path);
    if (!base) {
        return path;
    }
    const char *stub_dir = getenv("XSIM_DYLD_STUB_LIBS_DIR");
    if (!stub_dir || !stub_dir[0]) {
        return path;
    }
    size_t dlen = cstr_len(stub_dir);
    while (dlen > 1 && stub_dir[dlen - 1] == '/') {
        --dlen;
    }
    size_t blen = cstr_len(base);
    int need_slash = !(dlen == 1 && stub_dir[0] == '/');
    size_t total = dlen + (size_t)need_slash + blen;
    if (total >= cap) {
        return path;
    }
    size_t pos = 0;
    for (size_t i = 0; i < dlen; ++i) {
        buf[pos++] = stub_dir[i];
    }
    if (need_slash) {
        buf[pos++] = '/';
    }
    for (size_t i = 0; i < blen; ++i) {
        buf[pos++] = base[i];
    }
    buf[pos] = '\0';
    return buf;
}

static int redirected_open(const char *path, int oflag, ...)
{
    char buf[4096];
    const char *target = maybe_redirect(path, oflag, buf, sizeof(buf));
    if (oflag & 0x0200 /* O_CREAT */) {
        va_list ap;
        va_start(ap, oflag);
        int mode = va_arg(ap, int);
        va_end(ap);
        return open(target, oflag, mode);
    }
    return open(target, oflag);
}

struct interpose_entry {
    const void *replacement;
    const void *original;
};

__attribute__((used, section("__DATA,__interpose")))
static const struct interpose_entry xsim_dyld_cache_interpose_open = {
    (const void *)&redirected_open,
    (const void *)&open,
};
