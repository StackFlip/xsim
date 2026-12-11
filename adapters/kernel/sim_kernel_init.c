/* Apple's simulator kernel initializer has only a macOS-version assertion.
 * This Linux port validates actual task-port IPC instead. All of Apple's
 * interposition/resolver/entitlement functions are reexported unchanged.
 */
#include <stdint.h>

#if defined(__x86_64__)
#define XSIM_LINUX_SYS_WRITE 1L
#define XSIM_LINUX_SYS_EXIT_GROUP 231L
#elif defined(__aarch64__) || defined(__arm64__)
#define XSIM_LINUX_SYS_WRITE 64L
#define XSIM_LINUX_SYS_EXIT_GROUP 94L
#else
#error "Unsupported host Linux syscall architecture"
#endif

extern uint32_t mach_task_self_;
extern int mach_port_type(uint32_t, uint32_t, uint32_t *);
extern long __linux_syscall(long, long, long, long, long, long, long);

void __init_libsystem_sim_kernel(const void *functions, const char *const envp[],
                               const char *const apple[], const void *vars)
{
    (void)functions; (void)envp; (void)apple; (void)vars;
    uint32_t type = 0;
    int result = mach_port_type(mach_task_self_, mach_task_self_, &type);
    if (!mach_task_self_ || result != 0 || !(type & (1u << 16))) {
        static const char message[] = "xsim: simulator kernel initialization requires a real Mach task send right\n";
        (void)__linux_syscall(XSIM_LINUX_SYS_WRITE, 2, (long)message, sizeof(message)-1, 0, 0, 0);
        (void)__linux_syscall(XSIM_LINUX_SYS_EXIT_GROUP, 1, 0, 0, 0, 0, 0);
        __builtin_trap();
    }
}
