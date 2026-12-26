/* Permanently select an actual Darwin credential before the original exec.
 * Linux host credentials stay unchanged. This uses the accepted task backend. */
#include <stdint.h>
extern unsigned getuid(void), geteuid(void), getgid(void), getegid(void);
extern int getpid(void), setuid(unsigned), seteuid(unsigned), setgid(unsigned);
extern int setgroups(int, const unsigned *), getgroups(int, unsigned *);
extern int proc_pidinfo(int, int, uint64_t, void *, int), *__error(void);
extern uint32_t mach_task_self_;
extern int task_info(uint32_t, int, void *, uint32_t *);
extern int execv(const char *, char *const *), fork(void), waitpid(int, int *, int);
extern int strcmp(const char *, const char *), printf(const char *, ...), fflush(void *);
extern void _exit(int);
struct identity {
    uint32_t pid, ppid, pgid, status;
    char command[16];
    uint32_t flags, uid, gid, ruid, rgid, suid, sgid, reserved;
};

/* The simulator's own user: 1000:1000 when started as root, otherwise the user that started it. */
static unsigned want_uid = 1000, want_gid = 1000;

static int verify(const char *phase, int require_single_group)
{
    struct identity value = {0};
    int bytes = proc_pidinfo(getpid(), 13, 1, &value, sizeof(value));
    uint32_t token[8] = {0}, count = 8;
    int audit_error = task_info(mach_task_self_, 15, token, &count);
    unsigned groups[64] = {0};
    *__error() = 0;
    int group_count = getgroups(64, groups);
    int groups_errno = group_count < 0 ? *__error() : 0;
    int groups_unknown_at_entry = group_count == -1 && groups_errno == 45;
    int has_primary = 0;
    int has_root_gid = 0;
    for (int i = 0; i < group_count && i < 64; ++i) {
        if (groups[i] == want_gid) has_primary = 1;
        if (groups[i] == 0u) has_root_gid = 1;
    }
    int groups_okay = require_single_group
        ? (group_count == 1 && groups[0] == want_gid)
        : (groups_unknown_at_entry || (group_count >= 1 && group_count <= 64 && has_primary && !has_root_gid));
    int okay = groups_okay && bytes == 64 && value.pid == (unsigned)getpid() &&
        getuid() == want_uid && geteuid() == want_uid && getgid() == want_gid && getegid() == want_gid &&
        value.uid == want_uid && value.ruid == want_uid && value.suid == want_uid &&
        value.gid == want_gid && value.rgid == want_gid && value.sgid == want_gid &&
        !audit_error && count == 8 && token[1] == want_uid && token[2] == want_gid &&
        token[3] == want_uid && token[4] == want_gid && token[5] == (unsigned)getpid() && token[7];
    printf("numeric_darwin_exec phase=%s pid=%d uid=%u euid=%u gid=%u egid=%u "
           "proc_bytes=%d proc_ruid=%u proc_euid=%u proc_suid=%u proc_rgid=%u "
           "proc_egid=%u proc_sgid=%u verified=%d linux_credentials_changed=0\n",
           phase, getpid(), getuid(), geteuid(), getgid(), getegid(), bytes,
           value.ruid, value.uid, value.suid, value.rgid, value.gid, value.sgid, okay);
    printf("numeric_darwin_exec groups_count=%d groups_errno=%d primary=%u has_primary=%d has_root_gid=%d\n",
           group_count, groups_errno, group_count > 0 ? groups[0] : 0u, has_primary, has_root_gid);
    fflush(0);
    printf("numeric_darwin_audit error=%d count=%u euid=%u egid=%u ruid=%u rgid=%u "
           "pid=%u generation=%u\n", audit_error, count, token[1], token[2], token[3], token[4], token[5], token[7]);
    fflush(0);
    return okay;
}

int main(int argc, char **argv)
{
    if (argc < 2) return 64;
    int started_root = !getuid() && !geteuid();
    int started_nonroot = getuid() && geteuid() == getuid() && getgid() && getegid() == getgid();
    if (!started_root && !started_nonroot) return 77;
    if (started_nonroot) {
        want_uid = getuid();
        want_gid = getgid();
    }
    if (!strcmp(argv[1], "--inherited")) return started_nonroot && verify("after-fork-exec", 0) ? 0 : 77;
    if (started_root) {
        const unsigned groups[] = {want_gid};
        if (setgroups(1, groups) || setgid(want_gid) || setuid(want_uid)) {
            printf("numeric_darwin_exec transition_failed errno=%d\n", *__error());
            return 77;
        }
    }
    if (!verify("before-exec", started_root)) return 77;
    int result = seteuid(0), error = *__error();
    printf("numeric_darwin_exec root_regain_result=%d errno=%d\n", result, error);
    fflush(0);
    if (result != -1 || error != 1 || !verify("after-denied-root-regain", started_root)) return 77;
    if (!strcmp(argv[1], "--verify")) {
        int child = fork();
        if (child < 0) return 78;
        if (!child) {
            if (!verify("after-fork", started_root)) _exit(77);
            char *args[] = {argv[0], "--inherited", 0};
            execv(argv[0], args);
            _exit(126);
        }
        int status = -1;
        int waited = waitpid(child, &status, 0);
        printf("numeric_darwin_exec child=%d waited=%d status=%d\n", child, waited, status);
        return waited == child && status == 0 && verify("parent-after-child", started_root) ? 0 : 78;
    }
    execv(argv[1], argv + 1);
    printf("numeric_darwin_exec exec_failed errno=%d\n", *__error());
    return 126;
}
