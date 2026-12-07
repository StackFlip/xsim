#ifndef XSIM_BOOTSTRAP_RUNTIME_LAUNCH_GATE_H
#define XSIM_BOOTSTRAP_RUNTIME_LAUNCH_GATE_H
/* Diagnostic helper-only rendezvous. No operation calls an Apple image.
 * Darwin ABI: XNU bsd/sys/stat.h:166-183, fcntl.h:125,156,171.
 * Linux qualification uses the real host ABI, not Darwin stat/flag answers. */
#include <stddef.h>
#include <stdint.h>
#ifdef __APPLE__
struct xsim_gate_timespec { long tv_sec, tv_nsec; };
struct xsim_gate_stat {
    int32_t st_dev; uint16_t st_mode, st_nlink; uint64_t st_ino;
    uint32_t st_uid, st_gid; int32_t st_rdev;
    struct xsim_gate_timespec times[4];
    int64_t st_size, st_blocks; int32_t st_blksize;
    uint32_t st_flags, st_gen; int32_t spare; int64_t qspare[2];
};
extern int fstat64(int, struct xsim_gate_stat *);
extern int openat(int, const char *, int, ...), linkat(int, const char *, int, const char *, int);
extern int unlinkat(int, const char *, int), close(int), getpid(void), geteuid(void);
extern long read(int, void *, size_t), write(int, const void *, size_t);
extern int clock_gettime(int, struct xsim_gate_timespec *), nanosleep(const struct xsim_gate_timespec *, void *);
extern int open(const char *, int, ...), fsync(int), snprintf(char *, size_t, const char *, ...);
extern int fchown(int, unsigned, unsigned);
extern int strcmp(const char *, const char *), *__error(void);
extern char *getenv(const char *);
#define XG_STAT struct xsim_gate_stat
#define XG_TIME struct xsim_gate_timespec
#define XG_FSTAT fstat64
#define XG_RDONLY 0
#define XG_WRITE 1
#define XG_CREATE 0x200
#define XG_EXCL 0x800
#define XG_NOFOLLOW 0x100
#define XG_DIRECTORY 0x100000
#define XG_CLOEXEC 0x1000000
#define XG_NONBLOCK 4
#define XG_CLOCK 6
#define XG_ERRNO (*__error())
#else
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#define XG_STAT struct stat
#define XG_TIME struct timespec
#define XG_FSTAT fstat
#define XG_RDONLY O_RDONLY
#define XG_WRITE O_WRONLY
#define XG_CREATE O_CREAT
#define XG_EXCL O_EXCL
#define XG_NOFOLLOW O_NOFOLLOW
#define XG_DIRECTORY O_DIRECTORY
#define XG_CLOEXEC O_CLOEXEC
#define XG_NONBLOCK O_NONBLOCK
#define XG_CLOCK CLOCK_MONOTONIC
#define XG_ERRNO errno
#endif

/* The request digest is an exact-serialization checksum, not authentication.
 * The unpredictable nonce is bound to the full request and live owner by the
 * controller. Length boundaries and the NULL argv separator are included. */
static uint64_t xsim_gate_request(int argc, char **argv)
{
    uint64_t h = UINT64_C(14695981039346656037);
    for (int i = 1; i < argc; ++i) {
        const unsigned char *p = (const unsigned char *)argv[i];
        uint64_t n = 0;
        if (p) while (p[n]) ++n;
        for (unsigned j = 0; j < 8; ++j) { h ^= (n >> (j * 8)) & 255; h *= UINT64_C(1099511628211); }
        h ^= p ? 1 : 0; h *= UINT64_C(1099511628211);
        for (uint64_t j = 0; j < n; ++j) { h ^= p[j]; h *= UINT64_C(1099511628211); }
    }
    return h;
}

static int xsim_gate_stat_ok(int fd, int directory, XG_STAT *s)
{
    return !XG_FSTAT(fd, s) && (s->st_mode & 0170000) == (directory ? 0040000 : 0100000)
        && (s->st_mode & 07777) == (directory ? 0700 : 0600)
        && s->st_uid == (unsigned)geteuid() && (directory || s->st_nlink == 1);
}

static int xsim_gate_same(const char *path, const XG_STAT *expected)
{
    int fd = open(path, XG_RDONLY | XG_DIRECTORY | XG_NOFOLLOW | XG_CLOEXEC);
    XG_STAT s;
    if (fd < 0) return 0;
    int ok = xsim_gate_stat_ok(fd, 1, &s) && s.st_dev == expected->st_dev && s.st_ino == expected->st_ino;
    if (close(fd)) ok = 0;
    return ok;
}

/* 0 absent, 1 exact regular record, -1 malformed, inaccessible or changed. */
static int xsim_gate_record(int dir, const char *name, const char *expected)
{
    int fd = openat(dir, name, XG_RDONLY | XG_NOFOLLOW | XG_CLOEXEC | XG_NONBLOCK);
    if (fd < 0) return XG_ERRNO == 2 ? 0 : -1;
    char data[256]; XG_STAT s;
    long n = read(fd, data, sizeof(data) - 1);
    int ok = xsim_gate_stat_ok(fd, 0, &s) && n > 0 && n < (long)sizeof(data) - 1 && s.st_size == n;
    if (close(fd)) ok = 0;
    if (!ok) return -1;
    data[n] = 0;
    if (!expected) return -1;
    size_t length = 0; while (expected[length]) ++length;
    if ((size_t)n != length) return -1;
    for (size_t i = 0; i < length; ++i) if (data[i] != expected[i]) return -1;
    return 1;
}

static int xsim_gate_publish(int dir, const char *name, const char *text)
{
    XG_STAT owner;
    if (!xsim_gate_stat_ok(dir, 1, &owner)) return -1;
    int fd = openat(dir, ".publishing", XG_WRITE | XG_CREATE | XG_EXCL | XG_NOFOLLOW | XG_CLOEXEC, 0600);
    if (fd < 0) return -1;
    size_t n = 0; while (text[n]) ++n;
    /* Darwin credentials can differ from the host filesystem credentials.
     * Assign and verify the exclusive inode before exposing either record. */
    XG_STAT s;
    int ok = !fchown(fd, owner.st_uid, owner.st_gid) &&
        xsim_gate_stat_ok(fd, 0, &s) && s.st_gid == owner.st_gid &&
        /* Live PID/nonce rendezvous, with no crash-recovery consumer. Full
         * write and close precede exclusive publication; disk durability is
         * unnecessary and must not delay readiness. */
        write(fd, text, n) == (long)n;
    int failure_errno = ok ? 0 : XG_ERRNO;
    if (close(fd)) ok = 0;
    if (ok && linkat(dir, ".publishing", dir, name, 0)) ok = 0;
    if (unlinkat(dir, ".publishing", 0)) ok = 0;
    if (!ok && failure_errno) XG_ERRNO = failure_errno;
    return ok ? 0 : -1;
}

static int xsim_prelookup_gate(int argc, char **argv)
{
    const char *path = getenv("XSIM_BOOTSTRAP_PRELOOKUP_DIR");
    const char *nonce = getenv("XSIM_BOOTSTRAP_PRELOOKUP_NONCE");
    if (!path && !nonce) return 0;
    int saved_errno = XG_ERRNO;
    if (!path || !nonce || path[0] != '/') return -1;
    unsigned length = 0;
    while (nonce[length] && length < 65) {
        if (!((nonce[length] >= '0' && nonce[length] <= '9') || (nonce[length] >= 'a' && nonce[length] <= 'f'))) return -1;
        ++length;
    }
    if (length != 64) return -1;
    XG_TIME start, now, pause = {0, 10000000};
    if (clock_gettime(XG_CLOCK, &start)) return -1;
    int dir = open(path, XG_RDONLY | XG_DIRECTORY | XG_NOFOLLOW | XG_CLOEXEC);
    if (dir < 0) return -1;
    XG_STAT identity;
    int result = -1;
    char ready[256], go[256], abort_record[256];
    uint64_t request = xsim_gate_request(argc, argv);
    int inner_pid = getpid();
    snprintf(ready, sizeof(ready), "xsim-prelookup-v1 %s %d %016llx before-launch_sim_spawn\n", nonce, inner_pid, (unsigned long long)request);
    snprintf(go, sizeof(go), "xsim-prelookup-v1 %s %d %016llx go\n", nonce, inner_pid, (unsigned long long)request);
    snprintf(abort_record, sizeof(abort_record), "xsim-prelookup-v1 %s %d %016llx abort\n", nonce, inner_pid, (unsigned long long)request);
    if (!xsim_gate_stat_ok(dir, 1, &identity) || !xsim_gate_same(path, &identity)) goto done;
    const char *names[] = {"ready", "go", "abort", "consumed", ".publishing"};
    for (unsigned i = 0; i < sizeof(names) / sizeof(names[0]); ++i)
        if (xsim_gate_record(dir, names[i], 0)) goto done;
    if (xsim_gate_publish(dir, "ready", ready)) goto done;
    for (;;) {
        if (!xsim_gate_same(path, &identity) || clock_gettime(XG_CLOCK, &now) ||
            now.tv_sec - start.tv_sec > 30 ||
            (now.tv_sec - start.tv_sec == 30 && now.tv_nsec >= start.tv_nsec)) goto done;
        if (xsim_gate_record(dir, "abort", abort_record)) goto done;
        int released = xsim_gate_record(dir, "go", go);
        if (released < 0) goto done;
        if (released) {
            if (xsim_gate_record(dir, "abort", abort_record) || !xsim_gate_same(path, &identity) ||
                clock_gettime(XG_CLOCK, &now) || now.tv_sec - start.tv_sec > 30 ||
                (now.tv_sec - start.tv_sec == 30 && now.tv_nsec >= start.tv_nsec)) goto done;
            if (xsim_gate_publish(dir, "consumed", go)) goto done;
            result = 0; break;
        }
        if (nanosleep(&pause, 0)) goto done;
    }
done:
    if (close(dir)) result = -1;
    if (!result) XG_ERRNO = saved_errno;
    return result;
}
#endif
