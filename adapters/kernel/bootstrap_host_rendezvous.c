/* Persist genuine managed-host rights in original launchd_sim's namespace.
 * The original liblaunch_sim owns the wire protocol. No Apple file changes. */
#include <stddef.h>
#include <stdint.h>
#include "bootstrap_launch_timeout.h"

extern uint32_t mach_task_self_;
extern int task_get_special_port(uint32_t, int, uint32_t *);
extern int bootstrap_look_up(uint32_t, const char *, uint32_t *);
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern void *dlopen(const char *, int), *dlsym(void *, const char *);
extern char *dlerror(void);
extern int dlclose(void *), printf(const char *, ...), fflush(void *);
extern int getpid(void), getuid(void), geteuid(void), strcmp(const char *, const char *);
extern int seteuid(unsigned), *__error(void);
extern char *getenv(const char *);
extern unsigned long strtoul(const char *, char **, int);
extern int proc_pidinfo(int, int, uint64_t, void *, int);
extern int task_info(uint32_t, int, void *, uint32_t *);
extern unsigned alarm(unsigned);
extern void (*signal(int, void (*)(int)))(int);
extern long write(int, const void *, unsigned long);
extern void _exit(int);
extern int usleep(unsigned);
extern int access(const char *, int);

struct dl_info { const char *name; void *base; const char *symbol; void *address; };
extern int dladdr(const void *, struct dl_info *);

static const char *names[] = {
    "com.apple.CoreSimulator.host.bootstrap_port",
    "com.apple.IOSurface.Remote",
    "com.apple.CoreSimulator.SimFramebufferServer",
    "IndigoHIDRegistrationPort",
    "com.apple.metal.simulator"
};
struct registrar_identity {
    uint32_t pid, ppid, pgid, status;
    char command[16];
    uint32_t flags, uid, gid, ruid, rgid, suid, sgid, reserved;
};

static int verify_identity(unsigned euid, const struct registrar_identity *before)
{
    struct registrar_identity value = {0};
    int bytes = proc_pidinfo(getpid(), 13, 1, &value, sizeof(value));
    uint32_t token[8] = {0}, count = 8;
    int audit_error = task_info(mach_task_self_, 15, token, &count);
    int okay = bytes == 64 && value.pid == (unsigned)getpid() &&
        (unsigned)getuid() == before->ruid && (unsigned)geteuid() == euid && value.ruid == before->ruid &&
        value.uid == euid && value.suid == before->suid &&
        value.gid == before->gid && value.rgid == before->rgid && value.sgid == before->sgid &&
        !audit_error && count == 8 && token[1] == euid && token[2] == before->gid &&
        token[3] == before->ruid && token[4] == before->rgid && token[5] == (unsigned)getpid() && token[7];
    printf("registrar_identity expected_euid=%u proc_bytes=%d ruid=%u euid=%u suid=%u "
           "rgid=%u egid=%u sgid=%u verified=%d\n", euid, bytes,
           value.ruid, value.uid, value.suid, value.rgid, value.gid, value.sgid, okay);
    printf("registrar_audit error=%d count=%u euid=%u egid=%u ruid=%u rgid=%u "
           "pid=%u generation=%u\n", audit_error, count, token[1], token[2], token[3], token[4], token[5], token[7]);
    return okay;
}

static void result(const char *operation, const char *name, int error, uint32_t port)
{
    printf("operation=%s name=%s result=%d port=%u\n", operation, name, error, port);
    fflush(0);
}

static void xsim_on_alarm(int sig)
{
    static const char msg[] =
        "bootstrap-host-rendezvous: timed out waiting for the host services (SIGALRM); "
        "raise " XSIM_LAUNCH_TIMEOUT_ENV " (10..=900 seconds, 0 for no limit)\n";
    (void)sig;
    write(2, msg, sizeof msg - 1);
    _exit(XSIM_EXIT_LAUNCH_TIMEOUT);
}

int main(int argc, char **argv)
{
    if (argc != 4) return 64;
    int unregister = !strcmp(argv[1], "unregister") || !strcmp(argv[1], "unregister-parent");
    int parent_only = !strcmp(argv[1], "register-parent") || !strcmp(argv[1], "unregister-parent");
    if (!unregister && strcmp(argv[1], "register") && strcmp(argv[1], "register-parent")) return 64;
    const char *requested_euid = getenv("XSIM_BOOTSTRAP_REGISTRAR_EUID");
    char *euid_end = 0;
    unsigned long registrar_euid = requested_euid ? strtoul(requested_euid, &euid_end, 10) : 0;
    if (requested_euid && (euid_end == requested_euid || *euid_end || registrar_euid > 0x7fffffffUL)) return 64;
    int nonroot_registrar = registrar_euid != 0;
    int started_root = !getuid() && !geteuid();
    int started_nonroot = nonroot_registrar && (unsigned)getuid() == registrar_euid &&
        (unsigned)geteuid() == registrar_euid;
    if (!started_root && !started_nonroot) return 77;
    struct registrar_identity before = {0};
    unsigned expected_start = started_nonroot ? (unsigned)registrar_euid : 0u;
    if (nonroot_registrar &&
        (proc_pidinfo(getpid(), 13, 1, &before, sizeof(before)) != 64 ||
         before.pid != (unsigned)getpid() ||
         before.ruid != expected_start ||
         before.uid != expected_start ||
         before.suid != expected_start)) return 77;
    signal(14, xsim_on_alarm);
    alarm(xsim_parse_timeout(getenv(XSIM_LAUNCH_TIMEOUT_ENV)));
    /* Metal is checked only when staged and is never exported into the child namespace. */
    unsigned service_count = getenv("XSIM_REQUIRE_METAL") ? 5u : 4u;
    const char *fail_marker = getenv("XSIM_BOOTSTRAP_FAIL_MARKER");
    int failed = 0, registered[4] = {0};
    int changed_euid = 0;
    uint32_t parent = 0, ports[5] = {0};
    void *host = 0, *original = 0;
    int (*reg)(const char *, const char *, uint32_t) = 0;
    int (*find)(const char *, const char *, uint32_t *) = 0;
    int (*unreg)(const char *, const char *) = 0;
    printf("host_rendezvous pid=%d uid=%d euid=%d mode=%s\n", getpid(), getuid(), geteuid(), argv[1]);
    int error = task_get_special_port(mach_task_self_, 4, &parent);
    result("owned_host_bootstrap", "parent", error, parent);
    if (error || !parent) { failed = 1; goto cleanup; }
    host = dlopen("/usr/lib/system/liblaunch.dylib", 2);
    original = dlopen(argv[2], 2);
    if (!host || !original) { printf("dlopen_error=%s\n", dlerror()); failed = 1; goto cleanup; }
    int (*context)(uint32_t, uint32_t, uint32_t *) = dlsym(host, "vproc_mig_lookup_per_user_context");
    reg = dlsym(original, "launch_sim_register_endpoint");
    find = dlsym(original, "launch_sim_find_endpoint");
    unreg = dlsym(original, "launch_sim_unregister_endpoint");
    if (!context || !reg || !find || !unreg) {
        printf("dlsym_error=%s\n", dlerror()); failed = 1; goto cleanup;
    }
    struct dl_info info = {0};
    if (!dladdr((const void *)reg, &info)) { failed = 1; goto cleanup; }
    printf("original_client_image=%s\n", info.name);
    /* Pinned launchd/src/job.defs and independently verified v8 root context. */
    error = context(parent, 0, &ports[0]);
    result("real_managed_host_context", names[0], error, ports[0]);
    if (error || !ports[0]) { failed = 1; goto cleanup; }
    for (unsigned i = 1; i < service_count; ++i) {
        unsigned long long waited_us = 0;
        unsigned delay_us = 2000U;
        for (;;) {
            error = bootstrap_look_up(ports[0], names[i], &ports[i]);
            int done = (error != 1102 || waited_us >= 60000000ULL);
            if (waited_us == 0 || done) {
                result("direct_managed_host_lookup", names[i], error, ports[i]);
            }
            if (done) break;
            if (fail_marker && fail_marker[0] && access(fail_marker, 0) == 0) {
                printf("bootstrap_fail_marker_seen=%s\n", fail_marker);
                fflush(0);
                failed = 1;
                goto cleanup;
            }
            if (usleep(delay_us)) { failed = 1; goto cleanup; }
            waited_us += delay_us;
            if (delay_us < 5000U) {
                delay_us *= 2U;
                if (delay_us > 5000U) delay_us = 5000U;
            }
        }
        if (error || !ports[i]) { failed = 1; goto cleanup; }
    }
    for (unsigned i = 0; i < service_count; ++i) {
        uint32_t type = 0;
        error = mach_port_type(mach_task_self_, ports[i], &type);
        result("actual_right_type", names[i], error, type);
        if (error || !(type & 0x10000)) { failed = 1; goto cleanup; }
    }
    /* Retain the genuine root host rights before selecting the original
     * child's actual credential for its unchanged endpoint policy. */
    if (nonroot_registrar) {
        if (started_nonroot) {
            printf("registrar_credential select_result=0 errno=0 uid=%d euid=%d already_nonroot=1\n",
                   getuid(), geteuid());
            if (!verify_identity((unsigned)registrar_euid, &before)) { failed = 1; goto cleanup; }
        } else {
            error = seteuid((unsigned)registrar_euid);
            changed_euid = geteuid() != 0;
            printf("registrar_credential select_result=%d errno=%d uid=%d euid=%d\n",
                   error, *__error(), getuid(), geteuid());
            if (error || !verify_identity((unsigned)registrar_euid, &before)) { failed = 1; goto cleanup; }
        }
    }
    for (unsigned i = 0; i < (parent_only ? 1u : 4u); ++i) {
        uint32_t found = 0;
        error = find(argv[3], names[i], &found);
        result("original_find_before", names[i], error, found);
        int existing = !error && found;
        int same = existing && found == ports[i];
        if (found && mach_port_deallocate(mach_task_self_, found)) { failed = 1; goto cleanup; }
        if (existing && !same) {
            printf("Refusing to replace a different existing endpoint: %s\n", names[i]);
            failed = 1; goto cleanup;
        }
        if (unregister) {
            if (!same) { failed = 1; goto cleanup; }
            error = unreg(argv[3], names[i]);
            result("original_unregister", names[i], error, 0);
            if (error) { failed = 1; goto cleanup; }
            found = 0;
            error = find(argv[3], names[i], &found);
            result("original_find_after_unregister", names[i], error, found);
            if (found) mach_port_deallocate(mach_task_self_, found);
            if (!error || found) { failed = 1; goto cleanup; }
        } else {
            if (!same) {
                error = reg(argv[3], names[i], ports[i]);
                result("original_register", names[i], error, ports[i]);
                if (error) { failed = 1; goto cleanup; }
                registered[i] = 1;
            }
            found = 0;
            error = find(argv[3], names[i], &found);
            result("original_find_after", names[i], error, found);
            same = !error && found && found == ports[i];
            if (found && mach_port_deallocate(mach_task_self_, found)) same = 0;
            if (!same) { failed = 1; goto cleanup; }
        }
    }
cleanup:
    if (failed && unreg) {
        for (unsigned i = 0; i < 4; ++i) if (registered[i]) {
            error = unreg(argv[3], names[i]);
            result("rollback_original_registration", names[i], error, 0);
        }
    }
    if (changed_euid) {
        error = seteuid(0);
        printf("registrar_credential restore_result=%d errno=%d uid=%d euid=%d\n",
               error, *__error(), getuid(), geteuid());
        if (error || !verify_identity(0, &before)) failed = 1;
    }
    for (unsigned i = 0; i < service_count; ++i) if (ports[i]) {
        error = mach_port_deallocate(mach_task_self_, ports[i]);
        result("local_right_cleanup", names[i], error, ports[i]);
        if (error) failed = 1;
    }
    if (parent && mach_port_deallocate(mach_task_self_, parent)) failed = 1;
    if (original && dlclose(original)) failed = 1;
    if (host && dlclose(host)) failed = 1;
    alarm(0);
    printf("actual_managed_services_verified=%d original_endpoints_verified=%u mode=%s simulator_boot_verified=0\n",
           !failed, failed ? 0u : parent_only ? 1u : 4u, argv[1]);
    fflush(0);
    return failed ? 1 : 0;
}
