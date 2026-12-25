/* Simulator canonical filesystem entry points (INODE64 ABI) with
 * STATX_MNT_ID_UNIQUE-keyed fast paths for plain /Volumes/SystemRoot/ paths
 * and open descriptors. Every cache miss, error, non-plain path, symlink
 * traversal, or unsupported attribute set falls back directly to the checked
 * Darling/xsim producers without weakening any identity or error contract. */
#include <stddef.h>
#include <stdint.h>

#if defined(__x86_64__)
#define XSIM_NR_CLOSE 3L
#define XSIM_NR_STATFS 137L
#define XSIM_NR_FSTATFS 138L
#define XSIM_NR_READLINKAT 267L
#define XSIM_NR_STATX 332L
#define XSIM_NR_OPENAT2 437L
#elif defined(__aarch64__) || defined(__arm64__)
#define XSIM_NR_STATFS 43L
#define XSIM_NR_FSTATFS 44L
#define XSIM_NR_CLOSE 57L
#define XSIM_NR_READLINKAT 78L
#define XSIM_NR_STATX 291L
#define XSIM_NR_OPENAT2 437L
#else
#error "Unsupported Linux syscall architecture"
#endif

#define XSIM_AT_FDCWD (-100L)
#define XSIM_AT_SYMLINK_NOFOLLOW 0x100L
#define XSIM_AT_NO_AUTOMOUNT 0x800L
#define XSIM_AT_EMPTY_PATH 0x1000L
#define XSIM_STATX_BASIC_STATS 0x07ffU
#define XSIM_STATX_BTIME 0x0800U
#define XSIM_STATX_MNT_ID_UNIQUE 0x4000U
#define XSIM_STATX_REQ (XSIM_STATX_BASIC_STATS | XSIM_STATX_BTIME | XSIM_STATX_MNT_ID_UNIQUE)
#define XSIM_DEV_CACHE_SLOTS 64U
#define XSIM_FS_CACHE_SLOTS 32U

struct xsim_times {
    int64_t sec;
    int64_t nano;
};

struct xsim_sx_time {
    int64_t sec;
    uint32_t nano;
    uint32_t pad;
};

struct xsim_linux_statx {
    uint32_t mask;
    uint32_t blksize;
    uint64_t attrs;
    uint32_t links;
    uint32_t uid;
    uint32_t gid;
    uint16_t mode;
    uint16_t pad;
    uint64_t ino;
    uint64_t size;
    uint64_t blocks;
    uint64_t attrs_mask;
    struct xsim_sx_time atime;
    struct xsim_sx_time btime;
    struct xsim_sx_time ctime;
    struct xsim_sx_time mtime;
    uint32_t rmajor;
    uint32_t rminor;
    uint32_t major;
    uint32_t minor;
    uint64_t mnt_id;
    uint64_t rest[13];
};
_Static_assert(sizeof(struct xsim_linux_statx) == 256, "linux statx ABI");
_Static_assert(__builtin_offsetof(struct xsim_linux_statx, mnt_id) == 144, "statx mnt_id offset");

struct xsim_stat64 {
    uint32_t dev;
    uint16_t mode;
    uint16_t links;
    uint64_t ino;
    uint32_t uid;
    uint32_t gid;
    uint32_t rdev;
    struct xsim_times access;
    struct xsim_times modify;
    struct xsim_times change;
    struct xsim_times birth;
    int64_t size;
    int64_t blocks;
    int32_t blksize;
    uint32_t flags;
    uint32_t gen;
    uint32_t spare;
    int64_t reserved[2];
};
_Static_assert(sizeof(struct xsim_stat64) == 144, "Darwin stat64 ABI");

struct xsim_fs64 {
    uint32_t bsize;
    int32_t iosize;
    uint64_t blocks;
    uint64_t bfree;
    uint64_t bavail;
    uint64_t files;
    uint64_t ffree;
    uint32_t fsid[2];
    uint32_t owner;
    uint32_t type;
    uint32_t flags;
    uint32_t subtype;
    char typename[16];
    char on[1024];
    char from[1024];
    uint32_t reserved[8];
};
_Static_assert(sizeof(struct xsim_fs64) == 2168, "Darwin statfs64 ABI");

/* struct attrlist */
struct xsim_attrs {
    uint16_t count;
    uint16_t reserved;
    uint32_t common;
    uint32_t volume;
    uint32_t directory;
    uint32_t file;
    uint32_t fork;
};
#define XSIM_ATTR_CMN_FSID 4U

extern long xsim_sys_getattrlist(const char *, const void *, void *, size_t, unsigned long);
extern long xsim_sys_fgetattrlist(int, const void *, void *, size_t, unsigned long);
extern long xsim_identity_getfsstat(void *, size_t, int, int);
extern long xsim_identity_fstat(int, void *, int);
extern long xsim_identity_statat(int, const char *, void *, int, int);
extern long xsim_sys_getattrlistbulk(int, const struct xsim_attrs *, void *, size_t, uint64_t);
extern long __linux_syscall(long, long, long, long, long, long, long);
extern int *__error(void);

#if defined(__APPLE__) && (defined(__aarch64__) || defined(__arm64__))
/* arm64 has only the 64-bit inode ABI, so Darwin has no $INODE64 names there. */
extern int xsim_orig_statfs64(const char *, void *) __asm__("_statfs64");
extern int xsim_orig_fstatfs64(int, void *) __asm__("_fstatfs64");
#elif defined(__APPLE__)
extern int xsim_orig_statfs64(const char *, void *) __asm__("_statfs$INODE64");
extern int xsim_orig_fstatfs64(int, void *) __asm__("_fstatfs$INODE64");
#else
extern int xsim_orig_statfs64(const char *, void *);
extern int xsim_orig_fstatfs64(int, void *);
#endif

struct xsim_dev_slot {
    uint64_t mnt_id;
    uint32_t dev;
};

struct xsim_fs_slot {
    uint64_t mnt_id;
    struct xsim_fs64 tmpl;
};

static struct xsim_dev_slot xsim_dev_cache[XSIM_DEV_CACHE_SLOTS];
static unsigned char xsim_dev_lock;
static struct xsim_fs_slot xsim_fs_cache[XSIM_FS_CACHE_SLOTS];
static unsigned char xsim_fs_lock;

static void xsim_fs_copy(void *dst, const void *src, size_t n)
{
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    for (size_t i = 0; i < n; i++) {
        d[i] = s[i];
    }
}

static void xsim_fs_zero(void *dst, size_t n)
{
    unsigned char *d = (unsigned char *)dst;
    for (size_t i = 0; i < n; i++) {
        d[i] = 0;
    }
}

static int xsim_has_prefix(const char *s, const char *pfx)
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

static int xsim_is_exit_ci(const char *p)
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

/* Strip /Volumes/SystemRoot only for plain host paths with no ".." or nested
 * /Volumes/SystemRoot component (case-insensitive). */
static const char *xsim_host_path_from_darwin(const char *path)
{
    if (!path || !xsim_has_prefix(path, "/Volumes/SystemRoot/")) {
        return NULL;
    }
    const char *hp = path + 19;
    size_t len = 0;
    for (const char *p = hp; *p; p++) {
        if (++len >= 4096U) {
            return NULL;
        }
        if (*p != '/') {
            continue;
        }
        if (p[1] == '.' && p[2] == '.' && (p[3] == '/' || p[3] == '\0')) {
            return NULL;
        }
        if (xsim_is_exit_ci(p + 1)) {
            return NULL;
        }
    }
    return len > 0U ? hp : NULL;
}

static int xsim_is_simple_rel_name(const char *path)
{
    if (!path || !path[0] || path[0] == '/') {
        return 0;
    }
    if (path[0] == '.' && (path[1] == '\0' || (path[1] == '.' && path[2] == '\0'))) {
        return 0;
    }
    for (size_t i = 0; path[i]; i++) {
        if (path[i] == '/' || i >= 255U) {
            return 0;
        }
    }
    return 1;
}

static int xsim_dev_cache_lookup(uint64_t mnt_id, uint32_t *out_dev)
{
    uint32_t base = (uint32_t)((mnt_id ^ (mnt_id >> 6)) & (XSIM_DEV_CACHE_SLOTS - 1U));
    int found = 0;
    uint32_t dev = 0;
    while (__atomic_test_and_set(&xsim_dev_lock, __ATOMIC_ACQUIRE)) {
    }
    for (uint32_t i = 0; i < 4U; i++) {
        const struct xsim_dev_slot *s = &xsim_dev_cache[(base + i) & (XSIM_DEV_CACHE_SLOTS - 1U)];
        if (s->mnt_id == mnt_id && s->dev != 0U) {
            dev = s->dev;
            found = 1;
            break;
        }
    }
    __atomic_clear(&xsim_dev_lock, __ATOMIC_RELEASE);
    if (found) {
        *out_dev = dev;
    }
    return found;
}

static void xsim_dev_cache_store(uint64_t mnt_id, uint32_t dev)
{
    if (mnt_id == 0ULL || dev == 0U) {
        return;
    }
    uint32_t base = (uint32_t)((mnt_id ^ (mnt_id >> 6)) & (XSIM_DEV_CACHE_SLOTS - 1U));
    while (__atomic_test_and_set(&xsim_dev_lock, __ATOMIC_ACQUIRE)) {
    }
    uint32_t slot = base;
    for (uint32_t i = 0; i < 4U; i++) {
        uint32_t idx = (base + i) & (XSIM_DEV_CACHE_SLOTS - 1U);
        if (xsim_dev_cache[idx].mnt_id == mnt_id || xsim_dev_cache[idx].mnt_id == 0ULL) {
            slot = idx;
            break;
        }
    }
    xsim_dev_cache[slot].mnt_id = mnt_id;
    xsim_dev_cache[slot].dev = dev;
    __atomic_clear(&xsim_dev_lock, __ATOMIC_RELEASE);
}

static int xsim_fs_cache_lookup(uint64_t mnt_id, struct xsim_fs64 *out)
{
    uint32_t base = (uint32_t)((mnt_id ^ (mnt_id >> 5)) & (XSIM_FS_CACHE_SLOTS - 1U));
    int found = 0;
    while (__atomic_test_and_set(&xsim_fs_lock, __ATOMIC_ACQUIRE)) {
    }
    for (uint32_t i = 0; i < 4U; i++) {
        const struct xsim_fs_slot *s = &xsim_fs_cache[(base + i) & (XSIM_FS_CACHE_SLOTS - 1U)];
        if (s->mnt_id == mnt_id) {
            xsim_fs_copy(out, &s->tmpl, sizeof(*out));
            found = 1;
            break;
        }
    }
    __atomic_clear(&xsim_fs_lock, __ATOMIC_RELEASE);
    return found;
}

static void xsim_fs_cache_store(uint64_t mnt_id, const struct xsim_fs64 *src)
{
    if (mnt_id == 0ULL || !src) {
        return;
    }
    uint32_t base = (uint32_t)((mnt_id ^ (mnt_id >> 5)) & (XSIM_FS_CACHE_SLOTS - 1U));
    while (__atomic_test_and_set(&xsim_fs_lock, __ATOMIC_ACQUIRE)) {
    }
    uint32_t slot = base;
    for (uint32_t i = 0; i < 4U; i++) {
        uint32_t idx = (base + i) & (XSIM_FS_CACHE_SLOTS - 1U);
        if (xsim_fs_cache[idx].mnt_id == mnt_id || xsim_fs_cache[idx].mnt_id == 0ULL) {
            slot = idx;
            break;
        }
    }
    xsim_fs_cache[slot].mnt_id = mnt_id;
    xsim_fs_copy(&xsim_fs_cache[slot].tmpl, src, sizeof(*src));
    __atomic_clear(&xsim_fs_lock, __ATOMIC_RELEASE);
}

static int xsim_fill_stat64(const struct xsim_linux_statx *s, uint32_t dev, void *buffer)
{
    if ((s->mask & XSIM_STATX_BASIC_STATS) != XSIM_STATX_BASIC_STATS) {
        return -1;
    }
    if (s->links > 65535U || s->rmajor > 255U || s->rminor > 0xffffffU ||
        s->blksize > 0x7fffffffU || s->size > 0x7fffffffffffffffULL ||
        s->blocks > 0x7fffffffffffffffULL) {
        return -1;
    }
    struct xsim_stat64 r;
    xsim_fs_zero(&r, sizeof(r));
    r.dev = dev;
    r.mode = s->mode;
    r.links = (uint16_t)s->links;
    r.ino = s->ino;
    r.uid = s->uid;
    r.gid = s->gid;
    r.rdev = (s->rmajor << 24) | s->rminor;
    r.access.sec = s->atime.sec;
    r.access.nano = (int64_t)s->atime.nano;
    r.modify.sec = s->mtime.sec;
    r.modify.nano = (int64_t)s->mtime.nano;
    r.change.sec = s->ctime.sec;
    r.change.nano = (int64_t)s->ctime.nano;
    if (s->mask & XSIM_STATX_BTIME) {
        r.birth.sec = s->btime.sec;
        r.birth.nano = (int64_t)s->btime.nano;
    }
    r.size = (int64_t)s->size;
    r.blocks = (int64_t)s->blocks;
    r.blksize = (int32_t)s->blksize;
    xsim_fs_copy(buffer, &r, sizeof(r));
    return 0;
}

static int path_stat_result(long result)
{
    if (result < 0) {
        *__error() = (int)-result;
        return -1;
    }
    return (int)result;
}

int getfsstat(void *buffer, int bytes, int flags)
{
    long result = xsim_identity_getfsstat(buffer, (size_t)bytes, flags, 1);
    if (result < 0) {
        *__error() = (int)-result;
        return -1;
    }
    return (int)result;
}

int fstat(int fd, void *buffer)
{
    if (fd >= 0 && buffer != NULL) {
        struct xsim_linux_statx st;
        xsim_fs_zero(&st, sizeof(st));
        long sx = __linux_syscall(
            XSIM_NR_STATX, fd, (long)"", XSIM_AT_EMPTY_PATH | XSIM_AT_NO_AUTOMOUNT,
            (long)XSIM_STATX_REQ, (long)&st, 0);
        if (sx == 0 && (st.mask & XSIM_STATX_MNT_ID_UNIQUE) && st.mnt_id != 0ULL) {
            uint32_t dev = 0;
            if (xsim_dev_cache_lookup(st.mnt_id, &dev) && xsim_fill_stat64(&st, dev, buffer) == 0) {
                return 0;
            }
            long result = xsim_identity_fstat(fd, buffer, 1);
            if (result == 0) {
                struct xsim_stat64 out;
                xsim_fs_copy(&out, buffer, sizeof(out));
                xsim_dev_cache_store(st.mnt_id, out.dev);
                return 0;
            }
            return path_stat_result(result);
        }
    }
    return path_stat_result(xsim_identity_fstat(fd, buffer, 1));
}

static int xsim_fast_statat(int dirfd, const char *path, void *buffer, int flags)
{
    if (path != NULL && buffer != NULL && (flags & ~0x20) == 0) {
        int nofollow = (flags & 0x20) != 0;
        const char *hp = xsim_host_path_from_darwin(path);
        struct xsim_linux_statx st;
        long sx = -1;
        if (hp != NULL) {
            xsim_fs_zero(&st, sizeof(st));
            long sflags = XSIM_AT_NO_AUTOMOUNT | (nofollow ? XSIM_AT_SYMLINK_NOFOLLOW : 0L);
            sx = __linux_syscall(
                XSIM_NR_STATX, XSIM_AT_FDCWD, (long)hp, sflags, (long)XSIM_STATX_REQ, (long)&st, 0);
        } else if (dirfd >= 0 && xsim_is_simple_rel_name(path)) {
            xsim_fs_zero(&st, sizeof(st));
            sx = __linux_syscall(
                XSIM_NR_STATX, dirfd, (long)path, XSIM_AT_NO_AUTOMOUNT | XSIM_AT_SYMLINK_NOFOLLOW,
                (long)XSIM_STATX_REQ, (long)&st, 0);
            if (sx == 0 && !nofollow && (st.mode & 0170000U) == 0120000U) {
                sx = -1;
            }
        }
        if (sx == 0 && (st.mask & XSIM_STATX_MNT_ID_UNIQUE) && st.mnt_id != 0ULL) {
            uint32_t dev = 0;
            if (xsim_dev_cache_lookup(st.mnt_id, &dev) && xsim_fill_stat64(&st, dev, buffer) == 0) {
                return 0;
            }
            long result = xsim_identity_statat(dirfd, path, buffer, flags, 1);
            if (result == 0) {
                struct xsim_stat64 out;
                xsim_fs_copy(&out, buffer, sizeof(out));
                xsim_dev_cache_store(st.mnt_id, out.dev);
                return 0;
            }
            return path_stat_result(result);
        }
    }
    return path_stat_result(xsim_identity_statat(dirfd, path, buffer, flags, 1));
}

int stat(const char *path, void *buffer)
{
    return xsim_fast_statat(-2, path, buffer, 0);
}

int lstat(const char *path, void *buffer)
{
    return xsim_fast_statat(-2, path, buffer, 0x20);
}

int fstatat(int fd, const char *path, void *buffer, int flags)
{
    return xsim_fast_statat(fd, path, buffer, flags);
}

static int xsim_apply_linux_statfs(struct xsim_fs64 *out, const uint64_t lfs[15])
{
    if (lfs[1] > 0x7fffffffULL) {
        return -1;
    }
    out->bsize = (uint32_t)lfs[1];
    out->iosize = (int32_t)lfs[1];
    out->blocks = lfs[2];
    out->bfree = lfs[3];
    out->bavail = lfs[4];
    out->files = lfs[5];
    out->ffree = lfs[6];
    return 0;
}

/* Darling's statfs reports the Linux device number as f_fsid. stat(),
 * getattrlist() and getfsstat() report the simulator's own volume number, and
 * on Darwin all four agree. The path is used when it is not NULL. When the
 * number is not available, the answer keeps Darling's. */
static void xsim_set_volume_number(const char *path, int fd, void *buffer)
{
    static const struct xsim_attrs wanted = {.count = 5, .common = XSIM_ATTR_CMN_FSID};
    struct {
        uint32_t length;
        uint32_t fsid[2];
    } answer = {0, {0, 0}};
    long result = path != NULL ? xsim_sys_getattrlist(path, &wanted, &answer, sizeof(answer), 0)
                               : xsim_sys_fgetattrlist(fd, &wanted, &answer, sizeof(answer), 0);
    if (result == 0) {
        xsim_fs_copy((unsigned char *)buffer + offsetof(struct xsim_fs64, fsid), answer.fsid,
                     sizeof(answer.fsid));
    }
}

static int xsim_volume_statfs(const char *path, void *buffer)
{
    int rc = xsim_orig_statfs64(path, buffer);
    if (rc == 0) {
        xsim_set_volume_number(path, -1, buffer);
    }
    return rc;
}

static int xsim_volume_fstatfs(int fd, void *buffer)
{
    int rc = xsim_orig_fstatfs64(fd, buffer);
    if (rc == 0) {
        xsim_set_volume_number(NULL, fd, buffer);
    }
    return rc;
}

int statfs(const char *path, void *buffer)
{
    if (path != NULL && buffer != NULL) {
        const char *hp = xsim_host_path_from_darwin(path);
        if (hp != NULL) {
            struct xsim_linux_statx st;
            xsim_fs_zero(&st, sizeof(st));
            long sx = __linux_syscall(
                XSIM_NR_STATX, XSIM_AT_FDCWD, (long)hp, XSIM_AT_NO_AUTOMOUNT,
                (long)XSIM_STATX_MNT_ID_UNIQUE, (long)&st, 0);
            if (sx == 0 && (st.mask & XSIM_STATX_MNT_ID_UNIQUE) && st.mnt_id != 0ULL) {
                struct xsim_fs64 out;
                if (xsim_fs_cache_lookup(st.mnt_id, &out)) {
                    uint64_t lfs[15];
                    xsim_fs_zero(lfs, sizeof(lfs));
                    if (__linux_syscall(XSIM_NR_STATFS, (long)hp, (long)lfs, 0, 0, 0, 0) == 0 &&
                        xsim_apply_linux_statfs(&out, lfs) == 0) {
                        xsim_fs_copy(buffer, &out, sizeof(out));
                        return 0;
                    }
                } else {
                    int rc = xsim_volume_statfs(path, buffer);
                    if (rc == 0) {
                        xsim_fs_copy(&out, buffer, sizeof(out));
                        xsim_fs_cache_store(st.mnt_id, &out);
                    }
                    return rc;
                }
            }
        }
    }
    return xsim_volume_statfs(path, buffer);
}

int fstatfs(int fd, void *buffer)
{
    if (fd >= 0 && buffer != NULL) {
        struct xsim_linux_statx st;
        xsim_fs_zero(&st, sizeof(st));
        long sx = __linux_syscall(
            XSIM_NR_STATX, fd, (long)"", XSIM_AT_EMPTY_PATH | XSIM_AT_NO_AUTOMOUNT,
            (long)XSIM_STATX_MNT_ID_UNIQUE, (long)&st, 0);
        if (sx == 0 && (st.mask & XSIM_STATX_MNT_ID_UNIQUE) && st.mnt_id != 0ULL) {
            struct xsim_fs64 out;
            if (xsim_fs_cache_lookup(st.mnt_id, &out)) {
                uint64_t lfs[15];
                xsim_fs_zero(lfs, sizeof(lfs));
                if (__linux_syscall(XSIM_NR_FSTATFS, fd, (long)lfs, 0, 0, 0, 0) == 0 &&
                    xsim_apply_linux_statfs(&out, lfs) == 0) {
                    xsim_fs_copy(buffer, &out, sizeof(out));
                    return 0;
                }
            } else {
                int rc = xsim_volume_fstatfs(fd, buffer);
                if (rc == 0) {
                    xsim_fs_copy(&out, buffer, sizeof(out));
                    xsim_fs_cache_store(st.mnt_id, &out);
                }
                return rc;
            }
        }
    }
    return xsim_volume_fstatfs(fd, buffer);
}

#if defined(__APPLE__) && !defined(XSIM_TEST_FS_BRIDGE)
struct xsim_fs_interpose_tuple {
    const void *replacement;
    const void *original;
};

__attribute__((used, section("__DATA,__interpose")))
static const struct xsim_fs_interpose_tuple xsim_interpose_statfs64 = {
    (const void *)statfs,
    (const void *)xsim_orig_statfs64,
};

__attribute__((used, section("__DATA,__interpose")))
static const struct xsim_fs_interpose_tuple xsim_interpose_fstatfs64 = {
    (const void *)fstatfs,
    (const void *)xsim_orig_fstatfs64,
};
#endif

int getattrlistbulk(int fd, const void *attributes, void *buffer, size_t bytes,
                    uint64_t options)
{
    long result = xsim_sys_getattrlistbulk(fd, (const struct xsim_attrs *)attributes, buffer, bytes, options);
    if (result < 0) {
        *__error() = (int)-result;
        return -1;
    }
    return (int)result;
}
