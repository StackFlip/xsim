/* Apple's simulator kernel initializer has only a macOS-version assertion.
 * This Linux port validates actual task-port IPC, seals unmapped holes inside
 * the dyld_sim shared cache region so later mmap/dlopen calls cannot collide
 * with DyldSharedCache::mappedSize(), and repairs /proc/self/environ +
 * /proc/self/cmdline when x86_64 ASLR lands near the shared cache range.
 * All of Apple's interposition/resolver/entitlement functions are reexported unchanged.
 */
#include <stddef.h>
#include <stdint.h>

#if defined(__x86_64__)
#define XSIM_LINUX_SYS_READ 0L
#define XSIM_LINUX_SYS_WRITE 1L
#define XSIM_LINUX_SYS_CLOSE 3L
#define XSIM_LINUX_SYS_MMAP 9L
#define XSIM_LINUX_SYS_MPROTECT 10L
#define XSIM_LINUX_SYS_MUNMAP 11L
#define XSIM_LINUX_SYS_BRK 12L
#define XSIM_LINUX_SYS_SETPRIORITY 141L
#define XSIM_LINUX_SYS_IOPRIO_SET 251L
#define XSIM_LINUX_SYS_READLINKAT 267L
#define XSIM_LINUX_SYS_PRCTL 157L
#define XSIM_LINUX_SYS_EXIT_GROUP 231L
#define XSIM_LINUX_SYS_OPENAT 257L
#elif defined(__aarch64__) || defined(__arm64__)
#define XSIM_LINUX_SYS_OPENAT 56L
#define XSIM_LINUX_SYS_CLOSE 57L
#define XSIM_LINUX_SYS_READ 63L
#define XSIM_LINUX_SYS_WRITE 64L
#define XSIM_LINUX_SYS_EXIT_GROUP 94L
#define XSIM_LINUX_SYS_SETPRIORITY 140L
#define XSIM_LINUX_SYS_IOPRIO_SET 30L
#define XSIM_LINUX_SYS_READLINKAT 78L
#define XSIM_LINUX_SYS_PRCTL 167L
#define XSIM_LINUX_SYS_BRK 214L
#define XSIM_LINUX_SYS_MUNMAP 215L
#define XSIM_LINUX_SYS_MMAP 222L
#define XSIM_LINUX_SYS_MPROTECT 226L
#else
#error "Unsupported host Linux syscall architecture"
#endif

#define XSIM_AT_FDCWD (-100L)
#define XSIM_O_CLOEXEC 0x80000L
#define XSIM_PROT_NONE 0L
#define XSIM_PROT_READ 1L
#define XSIM_PROT_RW 3L
#define XSIM_MAP_PRIV_ANON 0x22L
#define XSIM_MAP_GUARD 0x104022L
#define XSIM_PR_SET_MM 35L
#define XSIM_PR_SET_MM_MAP 14L
#define XSIM_ENV_CAP 131072U
#define XSIM_ENTRY_CAP 512U
#define XSIM_MAX_CACHE_GAPS 64U

struct xsim_prctl_mm_map {
    uint64_t start_code;
    uint64_t end_code;
    uint64_t start_data;
    uint64_t end_data;
    uint64_t start_brk;
    uint64_t brk;
    uint64_t start_stack;
    uint64_t arg_start;
    uint64_t arg_end;
    uint64_t env_start;
    uint64_t env_end;
    uint64_t auxv;
    uint32_t auxv_size;
    uint32_t exe_fd;
};
_Static_assert(sizeof(struct xsim_prctl_mm_map) == 104, "prctl_mm_map ABI");

struct xsim_proc_check {
    const char *want_ino;
    const char *want_walk;
    const char *want_first;
    int seen_ino;
    int seen_walk;
    int seen_first;
    int cmdline_ok;
};

struct xsim_stat_fields {
    uint64_t start_code;
    uint64_t end_code;
    uint64_t start_data;
    uint64_t end_data;
    uint64_t start_brk;
    uint64_t arg_start;
    uint64_t arg_end;
};

extern uint32_t mach_task_self_;
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern long __linux_syscall(long, long, long, long, long, long, long);

struct xsim_kevent_qos {
    uint64_t ident;
    int16_t filter;
    uint16_t flags;
    int32_t qos;
    uint64_t udata;
    uint32_t fflags;
    uint32_t xflags;
    int64_t data;
    uint64_t ext[4];
};
_Static_assert(sizeof(struct xsim_kevent_qos) == 72, "kevent_qos_s ABI");

extern int xsim_orig_kevent_id(uint64_t, const struct xsim_kevent_qos *, int,
                               struct xsim_kevent_qos *, int, void *,
                               size_t *, unsigned int) __asm__("_kevent_id");

static size_t xsim_str_len(const char *s)
{
    size_t n = 0;
    while (s[n]) {
        n++;
    }
    return n;
}

static int xsim_starts_with(const char *s, const char *pfx)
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

static int xsim_str_eq(const char *a, const char *b)
{
    size_t i = 0;
    while (a[i] && b[i]) {
        if (a[i] != b[i]) {
            return 0;
        }
        i++;
    }
    return a[i] == b[i];
}

static void xsim_zero_bytes(void *dst, size_t n)
{
    volatile unsigned char *p = (volatile unsigned char *)dst;
    for (size_t i = 0; i < n; i++) {
        p[i] = 0;
    }
}

static void xsim_copy_bytes(void *dst, const void *src, size_t n)
{
    volatile unsigned char *d = (volatile unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    for (size_t i = 0; i < n; i++) {
        d[i] = s[i];
    }
}

static int xsim_check_cmdline_ok(void)
{
    int fd = (int)__linux_syscall(
        XSIM_LINUX_SYS_OPENAT, XSIM_AT_FDCWD, (long)"/proc/self/cmdline", XSIM_O_CLOEXEC, 0, 0, 0);
    if (fd < 0) {
        return 0;
    }
    char buf[4];
    long n;
    do {
        n = __linux_syscall(XSIM_LINUX_SYS_READ, fd, (long)buf, (long)sizeof(buf), 0, 0, 0);
    } while (n == -4);
    (void)__linux_syscall(XSIM_LINUX_SYS_CLOSE, fd, 0, 0, 0, 0, 0);
    return n > 0 && buf[0] != '\0';
}

static void xsim_match_env_entry(const char *entry, struct xsim_proc_check *chk)
{
    if (chk->want_ino && xsim_str_eq(entry, chk->want_ino)) {
        chk->seen_ino = 1;
    }
    if (chk->want_walk && xsim_str_eq(entry, chk->want_walk)) {
        chk->seen_walk = 1;
    }
    if (chk->want_first && xsim_str_eq(entry, chk->want_first)) {
        chk->seen_first = 1;
    }
}

static void xsim_scan_proc_environ(struct xsim_proc_check *chk)
{
    int fd = (int)__linux_syscall(
        XSIM_LINUX_SYS_OPENAT, XSIM_AT_FDCWD, (long)"/proc/self/environ", XSIM_O_CLOEXEC, 0, 0, 0);
    if (fd < 0) {
        return;
    }
    char rbuf[1024];
    char entry[XSIM_ENTRY_CAP];
    size_t elen = 0;
    int overflow = 0;
    for (;;) {
        long n = __linux_syscall(XSIM_LINUX_SYS_READ, fd, (long)rbuf, (long)sizeof(rbuf), 0, 0, 0);
        if (n == -4) {
            continue;
        }
        if (n <= 0) {
            break;
        }
        for (long i = 0; i < n; i++) {
            char c = rbuf[i];
            if (c == '\0') {
                if (!overflow && elen > 0) {
                    entry[elen] = '\0';
                    xsim_match_env_entry(entry, chk);
                }
                elen = 0;
                overflow = 0;
            } else if (elen + 1U < sizeof(entry)) {
                entry[elen++] = c;
            } else {
                overflow = 1;
            }
        }
    }
    (void)__linux_syscall(XSIM_LINUX_SYS_CLOSE, fd, 0, 0, 0, 0, 0);
}

static int xsim_parse_proc_stat(struct xsim_stat_fields *out)
{
    int fd = (int)__linux_syscall(
        XSIM_LINUX_SYS_OPENAT, XSIM_AT_FDCWD, (long)"/proc/self/stat", XSIM_O_CLOEXEC, 0, 0, 0);
    if (fd < 0) {
        return -1;
    }
    char buf[1024];
    size_t total = 0;
    while (total + 1U < sizeof(buf)) {
        long n = __linux_syscall(
            XSIM_LINUX_SYS_READ, fd, (long)(buf + total), (long)(sizeof(buf) - 1U - total), 0, 0, 0);
        if (n == -4) {
            continue;
        }
        if (n <= 0) {
            break;
        }
        total += (size_t)n;
    }
    (void)__linux_syscall(XSIM_LINUX_SYS_CLOSE, fd, 0, 0, 0, 0, 0);
    buf[total] = '\0';

    size_t rp = total;
    while (rp > 0 && buf[rp - 1U] != ')') {
        rp--;
    }
    if (rp == 0) {
        return -1;
    }
    size_t pos = rp;
    xsim_zero_bytes(out, sizeof(*out));
    size_t tok = 0;
    while (pos < total) {
        while (pos < total && (buf[pos] == ' ' || buf[pos] == '\n')) {
            pos++;
        }
        if (pos >= total) {
            break;
        }
        uint64_t val = 0;
        while (pos < total && buf[pos] != ' ' && buf[pos] != '\n') {
            if (buf[pos] >= '0' && buf[pos] <= '9') {
                val = val * 10ULL + (uint64_t)(buf[pos] - '0');
            }
            pos++;
        }
        if (tok == 23U) out->start_code = val;
        else if (tok == 24U) out->end_code = val;
        else if (tok == 42U) out->start_data = val;
        else if (tok == 43U) out->end_data = val;
        else if (tok == 44U) out->start_brk = val;
        else if (tok == 45U) out->arg_start = val;
        else if (tok == 46U) out->arg_end = val;
        tok++;
    }
    return tok > 48U ? 0 : -1;
}

static const char *xsim_extract_cmd_str(const char *const apple[])
{
    if (apple) {
        for (size_t i = 0; apple[i]; i++) {
            if (xsim_starts_with(apple[i], "executable_path=") && apple[i][16] != '\0') {
                return apple[i] + 16;
            }
        }
    }
    /* The guest executable_path precedes the loader's Linux executable.
     * Older loaders supply the path directly as apple[0]. */
    if (apple && apple[0] && apple[0][0] == '/') return apple[0];
    return NULL;
}

static void xsim_background_priority(const char *const envp[], const char *path)
{
    static const char key[] = "XSIM_BG_NICE_PROGS=";
    const char *list = NULL;
    for (size_t i = 0; envp && envp[i]; ++i) {
        if (xsim_starts_with(envp[i], key)) {
            list = envp[i] + sizeof(key) - 1;
            break;
        }
    }
    if (!list || !*list) return;
    char exe[4096];
    if (!path) {
        long n = __linux_syscall(XSIM_LINUX_SYS_READLINKAT, XSIM_AT_FDCWD,
            (long)"/proc/self/exe", (long)exe, sizeof(exe), 0, 0);
        if (n <= 0 || (size_t)n >= sizeof(exe)) return;
        exe[n] = 0;
        path = exe;
    }
    const char *name = path;
    for (; *path; ++path) if (*path == '/') name = path + 1;
    if (!*name) return;
    size_t len = xsim_str_len(name);
    while (*list) {
        const char *end = list;
        while (*end && *end != ',') ++end;
        if ((size_t)(end - list) == len && xsim_starts_with(list, name)) {
            /* Before worker threads inherit base_nice. Both hints are best effort. */
            (void)__linux_syscall(XSIM_LINUX_SYS_SETPRIORITY, 0 /* PRIO_PROCESS */, 0, 10, 0, 0, 0);
            (void)__linux_syscall(XSIM_LINUX_SYS_IOPRIO_SET, 1 /* WHO_PROCESS */, 0,
                                  (2L /* CLASS_BE */ << 13) | 7, 0, 0, 0);
            return;
        }
        list = *end ? end + 1 : end;
    }
}

static int xsim_apply_proc_mm_map(
    uintptr_t mrc, size_t cmd_bytes, size_t env_bytes, int keep_arg)
{
    struct xsim_stat_fields st;
    long cur_brk = __linux_syscall(XSIM_LINUX_SYS_BRK, 0, 0, 0, 0, 0, 0);
    if (xsim_parse_proc_stat(&st) != 0 || cur_brk <= 0 || (uint64_t)cur_brk < st.start_brk) {
        return -1;
    }

    struct xsim_prctl_mm_map mm;
    xsim_zero_bytes(&mm, sizeof(mm));
    mm.start_code = st.start_code;
    mm.end_code = st.end_code;
    mm.start_data = st.start_data;
    mm.end_data = st.end_data;
    mm.start_brk = st.start_brk;
    mm.brk = (uint64_t)cur_brk;
    mm.start_stack = (uint64_t)(uintptr_t)&mm;
    mm.arg_start = keep_arg ? st.arg_start : (uint64_t)mrc;
    mm.arg_end = keep_arg ? st.arg_end : ((uint64_t)mrc + (uint64_t)cmd_bytes);
    mm.env_start = (uint64_t)mrc + (uint64_t)cmd_bytes;
    mm.env_end = mm.env_start + (uint64_t)env_bytes;
    mm.auxv = 0;
    mm.auxv_size = 0;
    mm.exe_fd = 0xffffffffU;

    return __linux_syscall(
        XSIM_LINUX_SYS_PRCTL, XSIM_PR_SET_MM, XSIM_PR_SET_MM_MAP, (long)&mm, (long)sizeof(mm), 0, 0) == 0
        ? 0
        : -1;
}

static void xsim_repair_proc_env_if_needed(const char *const envp[], const char *const apple[])
{
    if (!envp || !envp[0]) {
        return;
    }
    struct xsim_proc_check chk;
    xsim_zero_bytes(&chk, sizeof(chk));
    for (size_t i = 0; envp[i]; i++) {
        size_t len = xsim_str_len(envp[i]);
        if (!chk.want_first && len >= 1U && len < XSIM_ENTRY_CAP) {
            chk.want_first = envp[i];
        }
        if (!chk.want_ino && len < XSIM_ENTRY_CAP &&
            xsim_starts_with(envp[i], "XSIM_RUNTIME_INO_INDEX=")) {
            chk.want_ino = envp[i];
        }
        if (!chk.want_walk && len < XSIM_ENTRY_CAP &&
            xsim_starts_with(envp[i], "XSIM_PATH_FROM_ID_WALK_ROOTS=")) {
            chk.want_walk = envp[i];
        }
    }
    chk.cmdline_ok = xsim_check_cmdline_ok();
    xsim_scan_proc_environ(&chk);
    if (chk.cmdline_ok && (!chk.want_ino || chk.seen_ino) &&
        (!chk.want_walk || chk.seen_walk) && (!chk.want_first || chk.seen_first)) {
        return;
    }

    size_t env_bytes = 0;
    size_t env_count = 0;
    while (envp[env_count]) {
        size_t item = xsim_str_len(envp[env_count]) + 1U;
        if (env_bytes + item > XSIM_ENV_CAP) {
            break;
        }
        env_bytes += item;
        env_count++;
    }
    if (env_bytes == 0) {
        return;
    }

    const char *cmd_str = xsim_extract_cmd_str(apple);
    if (!cmd_str) cmd_str = "/usr/libexec/xsim-sim";
    size_t cmd_bytes = chk.cmdline_ok ? 0U : (xsim_str_len(cmd_str) + 1U);
    size_t map_size = (cmd_bytes + env_bytes + 4095U) & ~(size_t)4095U;
    long mrc = __linux_syscall(
        XSIM_LINUX_SYS_MMAP, 0, (long)map_size, XSIM_PROT_RW, XSIM_MAP_PRIV_ANON, -1, 0);
    if (mrc <= 0 || (uint64_t)mrc >= (uint64_t)-4095ULL) {
        return;
    }

    unsigned char *dst = (unsigned char *)(uintptr_t)mrc;
    if (!chk.cmdline_ok) {
        xsim_copy_bytes(dst, cmd_str, cmd_bytes);
    }
    size_t off = cmd_bytes;
    for (size_t i = 0; i < env_count; i++) {
        size_t item = xsim_str_len(envp[i]) + 1U;
        xsim_copy_bytes(dst + off, envp[i], item);
        off += item;
    }
    (void)__linux_syscall(XSIM_LINUX_SYS_MPROTECT, mrc, (long)map_size, XSIM_PROT_READ, 0, 0, 0);

    if (xsim_apply_proc_mm_map((uintptr_t)mrc, cmd_bytes, env_bytes, chk.cmdline_ok) != 0) {
        (void)__linux_syscall(XSIM_LINUX_SYS_MUNMAP, mrc, (long)map_size, 0, 0, 0, 0);
    }
}

static void xsim_seal_shared_cache_gaps(void);

void __init_libsystem_sim_kernel(const void *functions, const char *const envp[],
                               const char *const apple[], const void *vars)
{
    (void)functions;
    (void)vars;
    uint32_t type = 0;
    int result = mach_port_type(mach_task_self_, mach_task_self_, &type);
    if (!mach_task_self_ || result != 0 || !(type & (1u << 16))) {
        static const char message[] = "xsim: simulator kernel initialization requires a real Mach task send right\n";
        (void)__linux_syscall(XSIM_LINUX_SYS_WRITE, 2, (long)message, sizeof(message)-1, 0, 0, 0);
        (void)__linux_syscall(XSIM_LINUX_SYS_EXIT_GROUP, 1, 0, 0, 0, 0, 0);
        __builtin_trap();
    }
    xsim_background_priority(envp, xsim_extract_cmd_str(apple));
    xsim_seal_shared_cache_gaps();
    xsim_repair_proc_env_if_needed(envp, apple);
}

static void xsim_copy_kevent_qos(struct xsim_kevent_qos *dst, const struct xsim_kevent_qos *src)
{
    xsim_copy_bytes(dst, src, sizeof(*dst));
}

static int32_t xsim_normalize_kevent_qos(int32_t raw_qos, int16_t filter,
                                         uint16_t flags, uint32_t fflags)
{
    (void)flags;
    const uint32_t k_default_qos = 0x08ffU;
    const uint32_t k_allowed_flags = 0x84000000U;
    const uint32_t k_reject_flags = 0x22000000U;
    const uint32_t k_valid_qos_mask = 0x00003f00U;
    const uint32_t k_invalid_qos_mask = 0x003fc000U;
    const uint32_t k_relpri_mask = 0x000000ffU;

    uint32_t pp = (uint32_t)raw_qos;
    if (pp == 0U) {
        if (filter == -17 && (fflags & 0x8000000fU) == 1U) {
            return (int32_t)k_default_qos;
        }
        return 0;
    }
    uint32_t kept_flags = pp & k_allowed_flags;
    uint32_t qos_bits = pp & k_valid_qos_mask;
    if ((pp & k_reject_flags) != 0U || (pp & k_invalid_qos_mask) != 0U || qos_bits == 0U) {
        return (int32_t)(kept_flags | k_default_qos);
    }
    uint32_t pri = pp & k_relpri_mask;
    if (pri < 0xf0U) {
        pri = 0xffU;
    }
    return (int32_t)(kept_flags | qos_bits | pri);
}

struct xsim_va_gap {
    uint64_t start;
    uint64_t len;
};

static int xsim_contains(const char *haystack, const char *needle)
{
    size_t nlen = xsim_str_len(needle);
    if (nlen == 0U) {
        return 1;
    }
    for (size_t i = 0; haystack[i]; i++) {
        if (xsim_starts_with(haystack + i, needle)) {
            return 1;
        }
    }
    return 0;
}

static uint32_t xsim_read_u32_le(const unsigned char *p)
{
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) |
           ((uint32_t)p[3] << 24);
}

static uint64_t xsim_read_u64_le(const unsigned char *p)
{
    return (uint64_t)xsim_read_u32_le(p) | ((uint64_t)xsim_read_u32_le(p + 4) << 32);
}

static int xsim_parse_hex_u64(const char *s, size_t *pos, uint64_t *out)
{
    size_t i = *pos;
    uint64_t val = 0;
    size_t digits = 0;
    while (s[i]) {
        unsigned char c = (unsigned char)s[i];
        uint64_t nibble;
        if (c >= '0' && c <= '9') {
            nibble = (uint64_t)(c - '0');
        } else if (c >= 'a' && c <= 'f') {
            nibble = (uint64_t)(c - 'a' + 10U);
        } else if (c >= 'A' && c <= 'F') {
            nibble = (uint64_t)(c - 'A' + 10U);
        } else {
            break;
        }
        val = (val << 4) | nibble;
        digits++;
        i++;
    }
    if (digits == 0U) {
        return -1;
    }
    *pos = i;
    *out = val;
    return 0;
}

static int xsim_parse_maps_line(const char *line, uint64_t *start, uint64_t *end, char *perm0)
{
    size_t pos = 0;
    if (xsim_parse_hex_u64(line, &pos, start) != 0 || line[pos] != '-') {
        return -1;
    }
    pos++;
    if (xsim_parse_hex_u64(line, &pos, end) != 0 || line[pos] != ' ' || *end <= *start) {
        return -1;
    }
    pos++;
    if (perm0) {
        *perm0 = line[pos];
    }
    return line[pos] != '\0' ? 0 : -1;
}

static int xsim_read_maps_line(int fd, char *rbuf, size_t *rpos, size_t *rlen, char *line,
                               size_t line_cap)
{
    size_t len = 0;
    int got_any = 0;
    for (;;) {
        if (*rpos >= *rlen) {
            long n = __linux_syscall(XSIM_LINUX_SYS_READ, fd, (long)rbuf, 1024L, 0, 0, 0);
            if (n == -4) {
                continue;
            }
            if (n <= 0) {
                if (!got_any) {
                    return 0;
                }
                line[len] = '\0';
                return 1;
            }
            *rpos = 0;
            *rlen = (size_t)n;
        }
        char c = rbuf[(*rpos)++];
        got_any = 1;
        if (c == '\n') {
            line[len] = '\0';
            return 1;
        }
        if (len + 1U < line_cap) {
            line[len++] = c;
        }
    }
}

static int xsim_find_shared_cache_region(uint64_t *out_start, uint64_t *out_end)
{
    int fd = (int)__linux_syscall(
        XSIM_LINUX_SYS_OPENAT, XSIM_AT_FDCWD, (long)"/proc/self/maps", XSIM_O_CLOEXEC, 0, 0, 0);
    if (fd < 0) {
        return 0;
    }
    char rbuf[1024];
    char line[1024];
    size_t rpos = 0;
    size_t rlen = 0;
    uint64_t min_start = UINT64_MAX;
    uint64_t max_end = 0;
    int found = 0;
    int min_readable = 0;

    while (xsim_read_maps_line(fd, rbuf, &rpos, &rlen, line, sizeof(line)) > 0) {
        if (!xsim_contains(line, "dyld_sim_shared_cache")) {
            continue;
        }
        uint64_t s = 0, e = 0;
        char p0 = '\0';
        if (xsim_parse_maps_line(line, &s, &e, &p0) != 0) {
            continue;
        }
        if (!found || s < min_start) {
            min_start = s;
            min_readable = (p0 == 'r');
        }
        if (!found || e > max_end) {
            max_end = e;
        }
        found = 1;
    }
    (void)__linux_syscall(XSIM_LINUX_SYS_CLOSE, fd, 0, 0, 0, 0, 0);

    if (!found || !min_readable || max_end <= min_start || (max_end - min_start) < 0x200ULL) {
        return 0;
    }

    uint64_t region_end = max_end;
    const unsigned char *hdr = (const unsigned char *)(uintptr_t)min_start;
    if (xsim_starts_with((const char *)hdr, "dyld_v1 ")) {
        uint32_t mapping_offset = xsim_read_u32_le(hdr + 0x10);
        if (mapping_offset >= 0x18cU) {
            uint64_t shared_size = xsim_read_u64_le(hdr + 0xe8);
            if (shared_size > 0ULL && shared_size <= 0x1000000000ULL &&
                shared_size <= (UINT64_MAX - min_start)) {
                uint64_t hdr_end = (min_start + shared_size) & ~4095ULL;
                if (hdr_end >= max_end) {
                    region_end = hdr_end;
                }
            }
        }
    }

    *out_start = min_start;
    *out_end = region_end;
    return region_end > min_start;
}

static void xsim_seal_shared_cache_gaps(void)
{
    uint64_t region_start = 0;
    uint64_t region_end = 0;
    if (!xsim_find_shared_cache_region(&region_start, &region_end)) {
        return;
    }

    int fd = (int)__linux_syscall(
        XSIM_LINUX_SYS_OPENAT, XSIM_AT_FDCWD, (long)"/proc/self/maps", XSIM_O_CLOEXEC, 0, 0, 0);
    if (fd < 0) {
        return;
    }

    struct xsim_va_gap gaps[XSIM_MAX_CACHE_GAPS];
    size_t gap_count = 0;
    uint64_t cursor = region_start;
    char rbuf[1024];
    char line[1024];
    size_t rpos = 0;
    size_t rlen = 0;

    while (xsim_read_maps_line(fd, rbuf, &rpos, &rlen, line, sizeof(line)) > 0) {
        uint64_t s = 0, e = 0;
        if (xsim_parse_maps_line(line, &s, &e, NULL) != 0) {
            continue;
        }
        if (e <= cursor) {
            continue;
        }
        if (s >= region_end) {
            break;
        }
        if (s > cursor && gap_count < XSIM_MAX_CACHE_GAPS) {
            uint64_t len = (s - cursor) & ~4095ULL;
            if (len > 0ULL) {
                gaps[gap_count].start = cursor;
                gaps[gap_count].len = len;
                gap_count++;
            }
        }
        cursor = e > region_end ? region_end : e;
    }
    (void)__linux_syscall(XSIM_LINUX_SYS_CLOSE, fd, 0, 0, 0, 0, 0);

    if (cursor < region_end && gap_count < XSIM_MAX_CACHE_GAPS) {
        uint64_t len = (region_end - cursor) & ~4095ULL;
        if (len > 0ULL) {
            gaps[gap_count].start = cursor;
            gaps[gap_count].len = len;
            gap_count++;
        }
    }

    for (size_t i = 0; i < gap_count; i++) {
        (void)__linux_syscall(XSIM_LINUX_SYS_MMAP, (long)gaps[i].start, (long)gaps[i].len,
                              XSIM_PROT_NONE, XSIM_MAP_GUARD, -1, 0);
    }
}

static __attribute__((noinline)) int xsim_kevent_id_normalized(
    uint64_t id, const struct xsim_kevent_qos *changelist, int nchanges,
    struct xsim_kevent_qos *eventlist, int nevents, void *data_out,
    size_t *data_available, unsigned int flags)
{
    struct xsim_kevent_qos normalized[32];
    for (int i = 0; i < nchanges; i++) {
        xsim_copy_kevent_qos(&normalized[i], &changelist[i]);
        normalized[i].qos = xsim_normalize_kevent_qos(
            normalized[i].qos, normalized[i].filter, normalized[i].flags, normalized[i].fflags);
    }
    return xsim_orig_kevent_id(id, normalized, nchanges, eventlist, nevents, data_out, data_available, flags);
}

static int xsim_interposed_kevent_id(
    uint64_t id, const struct xsim_kevent_qos *changelist, int nchanges,
    struct xsim_kevent_qos *eventlist, int nevents, void *data_out,
    size_t *data_available, unsigned int flags)
{
    if (changelist != NULL && nchanges > 0 && nchanges <= 32) {
        for (int i = 0; i < nchanges; i++) {
            int32_t norm_qos = xsim_normalize_kevent_qos(
                changelist[i].qos, changelist[i].filter, changelist[i].flags, changelist[i].fflags);
            if (norm_qos != changelist[i].qos) {
                return xsim_kevent_id_normalized(
                    id, changelist, nchanges, eventlist, nevents, data_out, data_available, flags);
            }
        }
    }
    return xsim_orig_kevent_id(
        id, changelist, nchanges, eventlist, nevents, data_out, data_available, flags);
}

struct xsim_interpose_tuple {
    const void *replacement;
    const void *original;
};

__attribute__((used, section("__DATA,__interpose")))
static const struct xsim_interpose_tuple xsim_interpose_kevent_id = {
    (const void *)xsim_interposed_kevent_id,
    (const void *)xsim_orig_kevent_id,
};

typedef void (*xsim_workloop_cb_t)(uint64_t *, void **, int *);
static xsim_workloop_cb_t xsim_real_workloop_cb;

struct xsim_workqueue_config {
    uint32_t flags;
    uint32_t version;
    void (*kevent_callback)(void **, int *);
    xsim_workloop_cb_t workloop_callback;
    void (*worker_callback)(unsigned long);
    uint64_t queue_serial_offset;
    uint64_t queue_label_offset;
};
_Static_assert(sizeof(struct xsim_workqueue_config) == 48, "workqueue_config ABI");

extern int xsim_orig_workqueue_setup(const struct xsim_workqueue_config *, size_t)
    __asm__("_xsim_pthread_workqueue_setup");

static void xsim_wrapped_workloop_cb(uint64_t *id, void **events, int *count)
{
    xsim_workloop_cb_t cb = __atomic_load_n(&xsim_real_workloop_cb, __ATOMIC_ACQUIRE);
    if (!cb) {
        return;
    }
    cb(id, events, count);
    if (events && *events && count && *count > 0 && *count <= 32) {
        struct xsim_kevent_qos *ev = (struct xsim_kevent_qos *)(*events);
        int n = *count;
        for (int i = 0; i < n; i++) {
            int32_t norm_qos = xsim_normalize_kevent_qos(
                ev[i].qos, ev[i].filter, ev[i].flags, ev[i].fflags);
            if (norm_qos != ev[i].qos) {
                ev[i].qos = norm_qos;
            }
        }
    }
}

static int xsim_interposed_workqueue_setup(
    const struct xsim_workqueue_config *candidate, size_t size)
{
    if (!candidate || size < 40U || size > sizeof(struct xsim_workqueue_config) ||
        !candidate->workloop_callback) {
        return xsim_orig_workqueue_setup(candidate, size);
    }
    xsim_workloop_cb_t prev = NULL;
    if (!__atomic_compare_exchange_n(
            &xsim_real_workloop_cb, &prev, candidate->workloop_callback, 0,
            __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE) &&
        prev != candidate->workloop_callback) {
        return xsim_orig_workqueue_setup(candidate, size);
    }
    struct xsim_workqueue_config wrapped;
    xsim_zero_bytes(&wrapped, sizeof(wrapped));
    xsim_copy_bytes(&wrapped, candidate, size);
    wrapped.workloop_callback = xsim_wrapped_workloop_cb;
    int rc = xsim_orig_workqueue_setup(&wrapped, size);
    if (rc != 0 && prev == NULL) {
        __atomic_store_n(&xsim_real_workloop_cb, (xsim_workloop_cb_t)NULL, __ATOMIC_RELEASE);
    }
    return rc;
}

__attribute__((used, section("__DATA,__interpose")))
static const struct xsim_interpose_tuple xsim_interpose_workqueue_setup = {
    (const void *)xsim_interposed_workqueue_setup,
    (const void *)xsim_orig_workqueue_setup,
};

#ifdef __APPLE__
extern uint64_t xsim_orig_mach_boottime_usec(void) __asm__("_mach_boottime_usec");
extern int xsim_orig_sysctl(int *, unsigned int, void *, size_t *, void *, size_t)
    __asm__("___sysctl");
#else
extern uint64_t xsim_orig_mach_boottime_usec(void);
extern int xsim_orig_sysctl(int *, unsigned int, void *, size_t *, void *, size_t);
#endif

struct xsim_boottime_tv {
    int64_t tv_sec;
    int32_t tv_usec;
    int32_t pad;
};
_Static_assert(sizeof(struct xsim_boottime_tv) == 16, "LP64 timeval ABI");

static uint64_t xsim_cached_boottime_usec;
static struct xsim_boottime_tv xsim_cached_boottime_tv;
static int xsim_cached_boottime_tv_ready;

static uint64_t xsim_interposed_mach_boottime_usec(void)
{
    uint64_t cached = __atomic_load_n(&xsim_cached_boottime_usec, __ATOMIC_RELAXED);
    if (cached != 0ULL) {
        return cached;
    }
    uint64_t val = xsim_orig_mach_boottime_usec();
    if (val != 0ULL) {
        __atomic_store_n(&xsim_cached_boottime_usec, val, __ATOMIC_RELAXED);
    }
    return val;
}

static int xsim_interposed_sysctl(int *name, unsigned int namelen, void *oldp,
                                  size_t *oldlenp, void *newp, size_t newlen)
{
    if (namelen == 2U && name != NULL && name[0] == 1 && name[1] == 21 &&
        newp == NULL && newlen == 0U && oldp != NULL && oldlenp != NULL &&
        *oldlenp >= sizeof(struct xsim_boottime_tv)) {
        if (__atomic_load_n(&xsim_cached_boottime_tv_ready, __ATOMIC_ACQUIRE) != 0) {
            xsim_copy_bytes(oldp, &xsim_cached_boottime_tv, sizeof(struct xsim_boottime_tv));
            *oldlenp = sizeof(struct xsim_boottime_tv);
            return 0;
        }
        int rc = xsim_orig_sysctl(name, namelen, oldp, oldlenp, newp, newlen);
        if (rc == 0 && *oldlenp == sizeof(struct xsim_boottime_tv)) {
            struct xsim_boottime_tv tv;
            xsim_copy_bytes(&tv, oldp, sizeof(tv));
            if (tv.tv_sec > 0) {
                xsim_cached_boottime_tv = tv;
                __atomic_store_n(&xsim_cached_boottime_tv_ready, 1, __ATOMIC_RELEASE);
            }
        }
        return rc;
    }
    return xsim_orig_sysctl(name, namelen, oldp, oldlenp, newp, newlen);
}

#ifdef __APPLE__
__attribute__((used, section("__DATA,__interpose")))
static const struct xsim_interpose_tuple xsim_interpose_mach_boottime_usec = {
    (const void *)xsim_interposed_mach_boottime_usec,
    (const void *)xsim_orig_mach_boottime_usec,
};

__attribute__((used, section("__DATA,__interpose")))
static const struct xsim_interpose_tuple xsim_interpose_sysctl = {
    (const void *)xsim_interposed_sysctl,
    (const void *)xsim_orig_sysctl,
};
#endif

/*
 * Darling's posix_spawn forks, so it needs the fork handlers of libSystem. libSystem hands them only to libsystem_c.
 * Give the kernel library the same table, after libsystem_c has it. The kernel library cannot interpose this call by
 * itself: Apple's cache builder refuses a library that interposes.
 */
struct xsim_libc_functions;
extern int xsim_libc_functions_install(const struct xsim_libc_functions *);
extern void _libc_initializer(const struct xsim_libc_functions *, const char *const *, const char *const *,
                              const void *);

static void xsim_interposed_libc_initializer(const struct xsim_libc_functions *functions, const char *const *envp,
                                             const char *const *apple, const void *vars)
{
    _libc_initializer(functions, envp, apple, vars);
    (void)xsim_libc_functions_install(functions);
}

#ifdef __APPLE__
__attribute__((used, section("__DATA,__interpose")))
static const struct xsim_interpose_tuple xsim_interpose_libc_initializer = {
    (const void *)xsim_interposed_libc_initializer,
    (const void *)_libc_initializer,
};
#endif
