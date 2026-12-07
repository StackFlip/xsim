/* Opt-in diagnostic stderr/os_log capture for untouched and dynamic Simulator
 * daemons. Dormant unless both XSIM_DIAG_STDERR_DIR and XSIM_DIAG_STDERR_PROGS
 * are set and non-empty, and the process basename matches a comma-separated
 * token (or "*") in XSIM_DIAG_STDERR_PROGS.
 *
 * Portable across iOS Simulator Mach-O (-ffreestanding) and Linux ELF shared
 * library builds for offline LD_PRELOAD testing.
 */
#if defined(__linux__) && !defined(_GNU_SOURCE)
#define _GNU_SOURCE
#endif

#include <stddef.h>
#include <stdint.h>

#ifdef __linux__
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#else
extern const char *getenv(const char *name);
extern const char *getprogname(void);
extern int getpid(void);
extern int open(const char *path, int oflag, ...);
extern int dup2(int oldfd, int newfd);
extern int close(int fd);
extern long write(int fd, const void *buf, size_t count);
extern int snprintf(char *str, size_t size, const char *format, ...);
extern int *__error(void);

#ifndef STDERR_FILENO
#define STDERR_FILENO 2
#endif
#ifndef O_WRONLY
#define O_WRONLY 0x0001
#endif
#ifndef O_APPEND
#define O_APPEND 0x0008
#endif
#ifndef O_CREAT
#define O_CREAT 0x0200
#endif
#ifndef O_CLOEXEC
#define O_CLOEXEC 0x01000000
#endif
#ifndef DARWIN_EINTR
#define DARWIN_EINTR 4
#endif
#endif

static size_t diag_strlen(const char *s)
{
    size_t n = 0;
    if (!s) {
        return 0;
    }
    while (s[n] != '\0') {
        ++n;
    }
    return n;
}

static const char *last_slash_basename(const char *s)
{
    if (!s) {
        return "";
    }
    const char *base = s;
    for (const char *p = s; *p != '\0'; ++p) {
        if (*p == '/') {
            base = p + 1;
        }
    }
    return base;
}

static int is_safe_prog_char(unsigned char c)
{
    return (c >= 'A' && c <= 'Z') ||
           (c >= 'a' && c <= 'z') ||
           (c >= '0' && c <= '9') ||
           c == '.' || c == '_' || c == '-';
}

static void sanitize_prog(const char *raw, char *out, size_t out_cap)
{
    size_t i = 0;
    if (raw && raw[0] != '\0') {
        for (; raw[i] != '\0' && i + 1 < out_cap; ++i) {
            unsigned char c = (unsigned char)raw[i];
            out[i] = is_safe_prog_char(c) ? (char)c : '_';
        }
    }
    if (i == 0) {
        static const char fallback[] = "unknown";
        for (size_t j = 0; fallback[j] != '\0' && j + 1 < out_cap; ++j) {
            out[j] = fallback[j];
            i = j + 1;
        }
    }
    if (out_cap > 0) {
        out[i] = '\0';
    }
}

static const char *detect_prog_basename(char *cmdline_buf, size_t cmdline_cap)
{
#ifdef __linux__
    if (program_invocation_short_name && program_invocation_short_name[0] != '\0') {
        const char *base = last_slash_basename(program_invocation_short_name);
        if (base[0] != '\0') {
            return base;
        }
    }
    int cmd_fd = open("/proc/self/cmdline", O_RDONLY | O_CLOEXEC);
    if (cmd_fd >= 0) {
        ssize_t n = read(cmd_fd, cmdline_buf, cmdline_cap - 1);
        close(cmd_fd);
        if (n > 0) {
            cmdline_buf[n] = '\0';
            if (cmdline_buf[0] != '\0') {
                const char *base = last_slash_basename(cmdline_buf);
                if (base[0] != '\0') {
                    return base;
                }
            }
        }
    }
    return "unknown";
#else
    (void)cmdline_buf;
    (void)cmdline_cap;
    const char *raw = getprogname();
    if (raw && raw[0] != '\0') {
        const char *base = last_slash_basename(raw);
        if (base[0] != '\0') {
            return base;
        }
    }
    return "unknown";
#endif
}

static int tok_equals(const char *tok, size_t tok_len, const char *s)
{
    if (!s) {
        return 0;
    }
    for (size_t i = 0; i < tok_len; ++i) {
        if (s[i] == '\0' || s[i] != tok[i]) {
            return 0;
        }
    }
    return s[tok_len] == '\0';
}

static int progs_list_matches(const char *progs, const char *raw_prog, const char *safe_prog)
{
    const char *p = progs;
    while (*p != '\0') {
        while (*p == ',') {
            ++p;
        }
        if (*p == '\0') {
            break;
        }
        const char *q = p;
        while (*q != '\0' && *q != ',') {
            ++q;
        }
        const char *start = p;
        const char *end = q;
        while (start < end && (*start == ' ' || *start == '\t')) {
            ++start;
        }
        while (end > start && (end[-1] == ' ' || end[-1] == '\t')) {
            --end;
        }
        size_t len = (size_t)(end - start);
        if (len > 0) {
            if ((len == 1 && start[0] == '*') ||
                tok_equals(start, len, raw_prog) ||
                tok_equals(start, len, safe_prog)) {
                return 1;
            }
        }
        p = q;
    }
    return 0;
}

static void write_all(int fd, const char *buf, size_t len)
{
    size_t off = 0;
    while (off < len) {
#ifdef __linux__
        ssize_t n = write(fd, buf + off, len - off);
        if (n > 0) {
            off += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
#else
        long n = write(fd, buf + off, len - off);
        if (n > 0) {
            off += (size_t)n;
            continue;
        }
        if (n < 0 && *__error() == DARWIN_EINTR) {
            continue;
        }
#endif
        break;
    }
}

__attribute__((constructor))
static void xsim_diag_stderr_init(void)
{
    const char *dir = getenv("XSIM_DIAG_STDERR_DIR");
    if (!dir || dir[0] == '\0') {
        return;
    }
    const char *progs = getenv("XSIM_DIAG_STDERR_PROGS");
    if (!progs || progs[0] == '\0') {
        return;
    }

    char cmdline_buf[1024];
    const char *raw_prog = detect_prog_basename(cmdline_buf, sizeof(cmdline_buf));
    char safe_prog[256];
    sanitize_prog(raw_prog, safe_prog, sizeof(safe_prog));

    if (!progs_list_matches(progs, raw_prog, safe_prog)) {
        return;
    }

    char path[4096];
    size_t dir_len = diag_strlen(dir);
    while (dir_len > 1 && dir[dir_len - 1] == '/') {
        --dir_len;
    }
    if (dir_len == 0 || dir_len >= sizeof(path)) {
        return;
    }

    int pid = getpid();
    int path_len;
    if (dir_len == 1 && dir[0] == '/') {
        path_len = snprintf(path, sizeof(path), "/diag-%s-%d.stderr.log", safe_prog, pid);
    } else {
        path_len = snprintf(path, sizeof(path), "%.*s/diag-%s-%d.stderr.log",
                            (int)dir_len, dir, safe_prog, pid);
    }
    if (path_len <= 0 || (size_t)path_len >= sizeof(path)) {
        return;
    }

    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
    if (fd < 0) {
        return;
    }
    if (dup2(fd, STDERR_FILENO) < 0) {
        if (fd != STDERR_FILENO) {
            close(fd);
        }
        return;
    }
    if (fd != STDERR_FILENO) {
        close(fd);
    }

    char banner[512];
    int banner_len = snprintf(banner, sizeof(banner),
                              "[xsim-diag-stderr] attached prog=%s pid=%d\n",
                              safe_prog, pid);
    if (banner_len > 0) {
        size_t to_write = (size_t)banner_len < sizeof(banner)
                              ? (size_t)banner_len
                              : sizeof(banner) - 1;
        write_all(STDERR_FILENO, banner, to_write);
    }
}
