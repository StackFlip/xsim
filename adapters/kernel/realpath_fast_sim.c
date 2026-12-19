/* Fast-path interposer for realpath$DARWIN_EXTSN on plain /Volumes/SystemRoot/
 * paths outside the Darling prefix. Replaces statfs64 + getattrlist + lstat
 * component walks with openat2(RESOLVE_NO_SYMLINKS) + readlinkat + close.
 * Any symlink, non-plain path, prefix path, error, or NULL buffer falls back
 * directly to Apple's original realpath$DARWIN_EXTSN. */
#include <stddef.h>
#include <stdint.h>

#if defined(__x86_64__)
#define XSIM_RP_NR_CLOSE 3L
#define XSIM_RP_NR_READLINKAT 267L
#define XSIM_RP_NR_OPENAT2 437L
#elif defined(__aarch64__) || defined(__arm64__)
#define XSIM_RP_NR_CLOSE 57L
#define XSIM_RP_NR_READLINKAT 78L
#define XSIM_RP_NR_OPENAT2 437L
#else
#error "Unsupported Linux syscall architecture"
#endif

#define XSIM_RP_AT_FDCWD (-100L)
#define XSIM_RP_O_CLOEXEC 0x80000ULL
#define XSIM_RP_O_PATH 0x200000ULL
#define XSIM_RP_RESOLVE_NO_MAGICLINKS 0x02ULL
#define XSIM_RP_RESOLVE_NO_SYMLINKS 0x04ULL
#define XSIM_RP_PATH_MAX 1024U

struct xsim_rp_open_how {
    uint64_t flags;
    uint64_t mode;
    uint64_t resolve;
};

extern long __linux_syscall(long, long, long, long, long, long, long);
#if defined(__APPLE__) && !defined(XSIM_TEST_REALPATH)
extern char *xsim_orig_realpath(const char *, char *) __asm__("_realpath$DARWIN_EXTSN");
#else
extern char *xsim_orig_realpath(const char *, char *);
#endif

static void xsim_rp_copy(void *dst, const void *src, size_t n)
{
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    for (size_t i = 0; i < n; i++) {
        d[i] = s[i];
    }
}

static int xsim_rp_has_prefix(const char *s, const char *pfx)
{
    size_t i = 0;
    while (pfx[i]) {
        if (s[i] != pfx[i]) {
            return 0;
        }
        i++;
    }
    return 1;
}

static int xsim_rp_is_exit_ci(const char *p)
{
    static const char tag[] = "volumes/systemroot";
    for (size_t i = 0; i < sizeof(tag) - 1U; i++) {
        unsigned char c = (unsigned char)p[i];
        if (c >= 'A' && c <= 'Z') {
            c = (unsigned char)(c + ('a' - 'A'));
        }
        if (c != (unsigned char)tag[i]) {
            return 0;
        }
    }
    char next = p[sizeof(tag) - 1U];
    return next == '/' || next == '\0';
}

static int xsim_rp_is_outside_runtime_path(const char *hp)
{
    return xsim_rp_has_prefix(hp, "/var/lib/xsim/overlay/") ||
           xsim_rp_has_prefix(hp, "/ios-mount/") ||
           xsim_rp_has_prefix(hp, "/var/lib/xsim/coresim/") ||
           xsim_rp_has_prefix(hp, "/var/lib/xsim/session/device/");
}

static const char *xsim_rp_plain_host_path(const char *path)
{
    if (!path || !xsim_rp_has_prefix(path, "/Volumes/SystemRoot/")) {
        return NULL;
    }
    const char *hp = path + 19;
    if (!xsim_rp_is_outside_runtime_path(hp)) {
        return NULL;
    }
    size_t len = 0;
    for (const char *p = hp; *p; p++) {
        if (++len >= XSIM_RP_PATH_MAX) {
            return NULL;
        }
        if (*p != '/') {
            continue;
        }
        if (p[1] == '.' && p[2] == '.' && (p[3] == '/' || p[3] == '\0')) {
            return NULL;
        }
        if (xsim_rp_is_exit_ci(p + 1)) {
            return NULL;
        }
    }
    return len > 0U ? hp : NULL;
}

static void xsim_rp_format_fd(int fd, char out[48])
{
    static const char pfx[] = "/proc/self/fd/";
    size_t pos = sizeof(pfx) - 1U;
    xsim_rp_copy(out, pfx, pos);
    char digits[16];
    size_t n = 0;
    unsigned v = (unsigned)fd;
    do {
        digits[n++] = (char)('0' + (v % 10U));
        v /= 10U;
    } while (v != 0U);
    while (n > 0U) {
        out[pos++] = digits[--n];
    }
    out[pos] = '\0';
}

char *xsim_fast_realpath(const char *path, char *resolved_name)
{
    if (resolved_name != NULL) {
        const char *hp = xsim_rp_plain_host_path(path);
        if (hp != NULL) {
            struct xsim_rp_open_how how;
            how.flags = XSIM_RP_O_PATH | XSIM_RP_O_CLOEXEC;
            how.mode = 0ULL;
            how.resolve = XSIM_RP_RESOLVE_NO_MAGICLINKS | XSIM_RP_RESOLVE_NO_SYMLINKS;
            int fd = (int)__linux_syscall(
                XSIM_RP_NR_OPENAT2, XSIM_RP_AT_FDCWD, (long)hp, (long)&how, (long)sizeof(how), 0, 0);
            if (fd >= 0) {
                char proc_fd[48];
                char link[XSIM_RP_PATH_MAX];
                xsim_rp_format_fd(fd, proc_fd);
                long rlen = __linux_syscall(
                    XSIM_RP_NR_READLINKAT, XSIM_RP_AT_FDCWD, (long)proc_fd, (long)link,
                    (long)(sizeof(link) - 1U), 0, 0);
                (void)__linux_syscall(XSIM_RP_NR_CLOSE, fd, 0, 0, 0, 0, 0);
                if (rlen > 0 && (size_t)rlen + 20U <= XSIM_RP_PATH_MAX) {
                    link[rlen] = '\0';
                    if (xsim_rp_is_outside_runtime_path(link)) {
                        xsim_rp_copy(resolved_name, "/Volumes/SystemRoot", 19U);
                        xsim_rp_copy(resolved_name + 19U, link, (size_t)rlen + 1U);
                        return resolved_name;
                    }
                }
            }
        }
    }
    return xsim_orig_realpath(path, resolved_name);
}

#if defined(__APPLE__) && !defined(XSIM_TEST_REALPATH)
struct xsim_rp_interpose_tuple {
    const void *replacement;
    const void *original;
};

__attribute__((used, section("__DATA,__interpose")))
static const struct xsim_rp_interpose_tuple xsim_interpose_realpath = {
    (const void *)xsim_fast_realpath,
    (const void *)xsim_orig_realpath,
};
#endif
