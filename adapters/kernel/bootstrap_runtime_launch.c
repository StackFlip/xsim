/* Ask original liblaunch_sim to spawn and wait in its actual original child.
 * Private ABI inferred from the pinned Intel export disassembly. Observed with a
 * test program: flag 1 leaves the child stopped before its first instruction,
 * flags 2 and 4 change nothing visible. No bootstrap replacement. */
#include "display/apple_image.h"
#include "bootstrap_launch_timeout.h"
#include "bootstrap_runtime_launch_gate.h"
extern int getuid(void), geteuid(void), printf(const char *, ...), fflush(void *);
extern int open(const char *, int, ...), close(int), strcmp(const char *, const char *);
extern int *__error(void);
extern char *getenv(const char *);
extern void *dlopen(const char *, int), *dlsym(void *, const char *);
extern int dlclose(void *);
/* The UUID and export offsets identify the exact liblaunch_sim slice whose
 * private calls this program makes. Another build of it is refused. */
#if defined(__aarch64__) || defined(__arm64__)
#define XSIM_SPAWN_CPUTYPE 0x0100000c
#define XSIM_LIBLAUNCH_UUID "bba9357d799937cc84cf7d6f302848b9"
#define XSIM_LIBLAUNCH_SPAWN_OFFSET 0xeac
#define XSIM_LIBLAUNCH_WAIT_OFFSET 0x11cc
#elif defined(__x86_64__)
#define XSIM_SPAWN_CPUTYPE 0x1000007
#define XSIM_LIBLAUNCH_UUID "fe19548732943c048c3286d3b8ea3735"
#define XSIM_LIBLAUNCH_SPAWN_OFFSET 0xdc5
#define XSIM_LIBLAUNCH_WAIT_OFFSET 0x1148
#else
#error "Unsupported simulator architecture"
#endif

#define XSIM_LAUNCH_STOPPED 1
#define XSIM_WAIT_FOR_DEBUGGER_ENV "XSIM_SPAWN_WAIT_FOR_DEBUGGER"

extern unsigned alarm(unsigned);
extern void (*signal(int, void (*)(int)))(int);
extern long write(int, const void *, unsigned long);
extern void _exit(int);

/* The launcher runs under `env -i`; the timeout travels in the child envp after `--`. */
static const char *xsim_child_setting(char *const *envp, const char *key)
{
    for (; envp && *envp; ++envp) {
        const char *entry = *envp;
        unsigned i = 0;
        while (key[i] && entry[i] == key[i]) ++i;
        if (!key[i] && entry[i] == '=') return entry + i + 1;
    }
    return 0;
}

static unsigned xsim_launch_timeout(char *const *envp)
{
    const char *seconds = xsim_child_setting(envp, XSIM_LAUNCH_TIMEOUT_ENV);
    return xsim_parse_timeout(seconds ? seconds : getenv(XSIM_LAUNCH_TIMEOUT_ENV));
}

static void xsim_on_alarm(int sig)
{
    static const char msg[] =
        "bootstrap-runtime-launch: timed out waiting for the spawned child (SIGALRM); "
        "raise " XSIM_LAUNCH_TIMEOUT_ENV " (10..=900 seconds, 0 for no limit)\n";
    (void)sig;
    write(1, msg, sizeof msg - 1);
    write(2, msg, sizeof msg - 1);
    _exit(XSIM_EXIT_LAUNCH_TIMEOUT);
}

int main(int argc, char **argv)
{
    if (argc < 9) return 64;
    /* The arguments of the child can contain "--" too. Its environment cannot. */
    int split = argc - 1;
    while (split >= 7 && strcmp(argv[split], "--")) --split;
    if (split < 7) return 64;
    argv[split] = 0;
    void *client = dlopen(argv[1], 2);
    int (*spawn)(const char *, const char *, char *const *, char *const *, const char *,
                 int, int, int, int, uint64_t, int *) = client ? dlsym(client, "launch_sim_spawn") : 0;
    int (*wait)(const char *, int, int *) = client ? dlsym(client, "launch_sim_waitpid") : 0;
    struct xsim_dl_info image = {0};
    if (!spawn || !wait || !dladdr(spawn, &image) ||
        !xsim_apple_image_uuid(spawn, XSIM_LIBLAUNCH_UUID) ||
        (uintptr_t)spawn - (uintptr_t)image.base != XSIM_LIBLAUNCH_SPAWN_OFFSET ||
        (uintptr_t)wait - (uintptr_t)image.base != XSIM_LIBLAUNCH_WAIT_OFFSET) return 78;
    if (xsim_prelookup_gate(argc, argv)) return 78;
    const char *default_stdio = getenv("XSIM_BOOTSTRAP_SPAWN_DEFAULT_STDIO");
    int use_default_stdio = default_stdio && !strcmp(default_stdio, "1");
    int output = use_default_stdio ? -1 : open(argv[4], 1 | 0x200 | 0x400, 0600);
    int error = use_default_stdio ? -1 : open(argv[5], 1 | 0x200 | 0x400, 0600);
    if (!use_default_stdio && (output < 0 || error < 0)) {
        printf("Owned child log open errno=%d\n", *__error()); return 78;
    }
    signal(14, xsim_on_alarm);
    alarm(xsim_launch_timeout(argv + split + 1));
    int pid = -1;
    const uint64_t flags = xsim_child_setting(argv + split + 1, XSIM_WAIT_FOR_DEBUGGER_ENV) ? XSIM_LAUNCH_STOPPED : 0;
    printf("Original launch_sim_spawn image=%s label=%s path=%s flags=%llu cpu=0x%x stdin_fd=-1 stdout_fd=%d stderr_fd=%d default_stdio=%d\n",
           image.path, argv[2], argv[6], (unsigned long long)flags, XSIM_SPAWN_CPUTYPE, output, error, use_default_stdio); fflush(0);
    int result = spawn(argv[2], argv[6], argv + 6, argv + split + 1, argv[3],
                       -1, output, error, XSIM_SPAWN_CPUTYPE, flags, &pid);
    printf("Original launch_sim_spawn result=%d actual_child_pid=%d\n", result, pid); fflush(0);
    if (output >= 0) close(output);
    if (error >= 0) close(error);
    int status = -1;
    if (!result && pid > 0) {
        result = wait(argv[2], pid, &status);
        printf("Original launch_sim_waitpid result=%d actual_child_pid=%d wait_status=%d\n", result, pid, status);
    }
    alarm(0); dlclose(client); fflush(0);
    if (result || pid <= 0 || status < 0 || (status & 0x7f)) return 78;
    return (status >> 8) & 255;
}
