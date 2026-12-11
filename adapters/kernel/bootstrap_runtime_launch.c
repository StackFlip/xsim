/* Ask original liblaunch_sim to spawn and wait in its actual original child.
 * Private ABI inferred from the pinned Intel export disassembly. Flag bit1
 * remains unused until its meaning is proved. No bootstrap replacement. */
#include "display/apple_image.h"
#include "bootstrap_runtime_launch_gate.h"
extern int getuid(void), geteuid(void), printf(const char *, ...), fflush(void *);
extern int open(const char *, int, ...), close(int), strcmp(const char *, const char *);
extern int *__error(void);
extern char *getenv(const char *);
extern void *dlopen(const char *, int), *dlsym(void *, const char *);
extern int dlclose(void *);
#if defined(__aarch64__) || defined(__arm64__)
#define XSIM_SPAWN_CPUTYPE 0x0100000c
#else
#define XSIM_SPAWN_CPUTYPE 0x1000007
#endif

extern unsigned alarm(unsigned);

int main(int argc, char **argv)
{
    if (argc < 9) return 64;
    int split = 7;
    while (split < argc && strcmp(argv[split], "--")) ++split;
    if (split == argc) return 64;
    argv[split] = 0;
    void *client = dlopen(argv[1], 2);
    int (*spawn)(const char *, const char *, char *const *, char *const *, const char *,
                 int, int, int, int, uint64_t, int *) = client ? dlsym(client, "launch_sim_spawn") : 0;
    int (*wait)(const char *, int, int *) = client ? dlsym(client, "launch_sim_waitpid") : 0;
    struct xsim_dl_info image = {0};
#if defined(__x86_64__)
    if (!spawn || !wait || !dladdr(spawn, &image) ||
        !xsim_apple_image_uuid(spawn, "fe19548732943c048c3286d3b8ea3735") ||
        (uintptr_t)spawn - (uintptr_t)image.base != 0xdc5 ||
        (uintptr_t)wait - (uintptr_t)image.base != 0x1148) return 78;
#else
    (void)spawn; (void)wait; (void)image;
    return 78;
#endif
    if (xsim_prelookup_gate(argc, argv)) return 78;
    const char *default_stdio = getenv("XSIM_BOOTSTRAP_SPAWN_DEFAULT_STDIO");
    int use_default_stdio = default_stdio && !strcmp(default_stdio, "1");
    int output = use_default_stdio ? -1 : open(argv[4], 1 | 0x200 | 0x400, 0600);
    int error = use_default_stdio ? -1 : open(argv[5], 1 | 0x200 | 0x400, 0600);
    if (!use_default_stdio && (output < 0 || error < 0)) {
        printf("Owned child log open errno=%d\n", *__error()); return 78;
    }
    alarm(120);
    int pid = -1;
    printf("Original launch_sim_spawn image=%s label=%s path=%s flags=0 cpu=0x%x stdin_fd=-1 stdout_fd=%d stderr_fd=%d default_stdio=%d\n",
           image.path, argv[2], argv[6], XSIM_SPAWN_CPUTYPE, output, error, use_default_stdio); fflush(0);
    int result = spawn(argv[2], argv[6], argv + 6, argv + split + 1, argv[3],
                       -1, output, error, XSIM_SPAWN_CPUTYPE, 0, &pid);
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
