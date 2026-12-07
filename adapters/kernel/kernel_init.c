/* Bridge the real Apple libSystem initialization table to Darling's old ABI.
 * The ELF callback pointer comes from mldr's existing apple-vector contract.
 * No allocator or loader callback is synthesized as a successful operation.
 */
#include "kernel_init.h"
#ifdef XSIM_KERNEL_INIT_SPAWNATTR
#include "spawnattr.h"
#include "spawn_ports.h"
#endif
#include <stdatomic.h>

extern long __linux_syscall(long, long, long, long, long, long, long);
extern int mach_msg(void *, unsigned int, unsigned int, unsigned int,
                    unsigned int, unsigned int, unsigned int);

static struct xsim_kernel_functions translated;
static void *elf_calls;
static _Atomic(const struct xsim_libc_functions *) libc_functions;
static _Atomic int modern_kernel;

_Static_assert(offsetof(struct xsim_kernel_functions, dyld_func_lookup) == 0x68,
               "legacy Darling callback ABI changed");
_Static_assert(offsetof(struct xsim_libc_functions, atfork_prepare_v2) == 0x28,
               "published x86_64 Libc callback ABI changed");

/* This documented flag retains genuine Libsystem internal fork work while
 * excluding client pthread_atfork handlers, as posix_spawn requires. */
enum { LIBSYSTEM_ATFORK_HANDLERS_ONLY_FLAG=1 };
#ifdef XSIM_KERNEL_INIT_KQUEUE
extern void xsim_kqueue_spawn_prepare(void),xsim_kqueue_spawn_parent(void),xsim_kqueue_spawn_child(void);
#ifdef __APPLE__
#define XSIM_OPTIONAL_HOOK __attribute__((weak_import))
#else
#define XSIM_OPTIONAL_HOOK __attribute__((weak))
#endif
extern void xsim_workqueue_fork_prepare(void) XSIM_OPTIONAL_HOOK;
extern void xsim_workqueue_fork_parent(void) XSIM_OPTIONAL_HOOK;
extern void xsim_workqueue_fork_child(void) XSIM_OPTIONAL_HOOK;
extern void xsim_workloop_fork_prepare(void) XSIM_OPTIONAL_HOOK;
extern void xsim_workloop_fork_parent(void) XSIM_OPTIONAL_HOOK;
extern void xsim_workloop_fork_child(void) XSIM_OPTIONAL_HOOK;
extern void xsim_workqueue_closed_fd(int);
extern int xsim_kqueue_close(int);
extern int xsim_kqueue_owns_fd(int);
extern void kqueue_closed_fd(int);
extern int kqueue_close(int);
extern int *__error(void);
static void queue_closed_fd(int fd)
{
    /* Both registries may issue unsuccessful EV_DELETE checks. This void
     * notification runs inside close cleanup and must not replace the
     * caller's errno, including an earlier failure being cleaned up. */
    int *error=__error();
    int saved_error=*error;
    xsim_workqueue_closed_fd(fd);
    kqueue_closed_fd(fd);
    *error=saved_error;
}
static int queue_close(int fd)
{
    return xsim_kqueue_owns_fd(fd)?xsim_kqueue_close(fd):kqueue_close(fd);
}
#endif
static void spawn_prepare(void)
{
#ifdef XSIM_KERNEL_INIT_KQUEUE
    if(xsim_workqueue_fork_prepare)xsim_workqueue_fork_prepare();
    if(xsim_workloop_fork_prepare)xsim_workloop_fork_prepare();
    xsim_kqueue_spawn_prepare();
#endif
    atomic_load_explicit(&libc_functions,memory_order_acquire)->atfork_prepare_v2(LIBSYSTEM_ATFORK_HANDLERS_ONLY_FLAG);
}
static void spawn_parent(void)
{
    atomic_load_explicit(&libc_functions,memory_order_acquire)->atfork_parent_v2(LIBSYSTEM_ATFORK_HANDLERS_ONLY_FLAG);
#ifdef XSIM_KERNEL_INIT_KQUEUE
    xsim_kqueue_spawn_parent();
    if(xsim_workloop_fork_parent)xsim_workloop_fork_parent();
    if(xsim_workqueue_fork_parent)xsim_workqueue_fork_parent();
#endif
}
static void spawn_child(void)
{
    atomic_load_explicit(&libc_functions,memory_order_acquire)->atfork_child_v2(LIBSYSTEM_ATFORK_HANDLERS_ONLY_FLAG);
#ifdef XSIM_KERNEL_INIT_KQUEUE
    xsim_kqueue_spawn_child();
    if(xsim_workloop_fork_child)xsim_workloop_fork_child();
    if(xsim_workqueue_fork_child)xsim_workqueue_fork_child();
#endif
}

int xsim_libc_functions_install(const struct xsim_libc_functions *functions)
{
    if(!functions||functions->version<2)return 45;
    if(!functions->atfork_prepare_v2||!functions->atfork_parent_v2||!functions->atfork_child_v2)return 22;
    if(!atomic_load_explicit(&modern_kernel,memory_order_acquire))return 45;
    translated.posix_spawn_prepare=spawn_prepare;
    translated.posix_spawn_parent=spawn_parent;
    translated.posix_spawn_child=spawn_child;
    atomic_store_explicit(&libc_functions,functions,memory_order_release);
    return 0;
}
const struct xsim_libc_functions *xsim_libc_functions_registered(void)
{return atomic_load_explicit(&libc_functions,memory_order_acquire);}

long xsim_sys_posix_spawn(int *pid,const char *path,const void *description,char **arguments,char **environment)
{
    if(atomic_load_explicit(&modern_kernel,memory_order_acquire)&&!xsim_libc_functions_registered())return -45;
#if defined(XSIM_KERNEL_INIT_SPAWNATTR) && defined(XSIM_KERNEL_INIT_TEST)
    int attr_error=xsim_spawnattr_check_description(description);
    if(attr_error)return -attr_error;
#endif
#ifdef XSIM_KERNEL_INIT_TEST
    extern long xsim_test_original_spawn(int *,const char *,const void *,char **,char **);
    return xsim_test_original_spawn(pid,path,description,arguments,environment);
#else
    typedef long (*spawn_function)(int *,const char *,const void *,char **,char **);
    spawn_function original=(spawn_function)((intptr_t)__linux_syscall+XSIM_SYS_POSIX_SPAWN_POINTER_DELTA);
#ifdef XSIM_KERNEL_INIT_SPAWNATTR
    return xsim_spawn_ports_invoke(original,pid,path,description,arguments,environment);
#else
    return original(pid,path,description,arguments,environment);
#endif
#endif
}

static int equal(const char *left, const char *right)
{
    while (*left && *left == *right) { ++left; ++right; }
    return *left == *right;
}

static uintptr_t elf_pointer(const char *const apple[])
{
    static const char prefix[] = "elf_calls=";
    if (!apple) return 0;
    for (size_t i = 0; apple[i]; ++i) {
        const char *value = apple[i];
        size_t j = 0;
        while (j < sizeof(prefix)-1 && value[j] == prefix[j]) ++j;
        if (j != sizeof(prefix)-1) continue;
        value += j;
        if (value[0] == '0' && (value[1] == 'x' || value[1] == 'X')) value += 2;
        uintptr_t pointer = 0;
        size_t digits = 0;
        while (*value) {
            unsigned int digit;
            if (*value >= '0' && *value <= '9') digit = *value-'0';
            else if (*value >= 'a' && *value <= 'f') digit = *value-'a'+10;
            else if (*value >= 'A' && *value <= 'F') digit = *value-'A'+10;
            else return 0;
            if (pointer > UINTPTR_MAX / 16) return 0;
            pointer = pointer*16+digit;
            ++value; ++digits;
        }
        return digits && !(pointer & (sizeof(void *)-1)) ? pointer : 0;
    }
    return 0;
}

static void *get_elf_calls(void) { return elf_calls; }

static int dyld_lookup(const char *name, void **function)
{
    if (!name || !function) return 0;
    if (!equal(name, "__dyld_get_elfcalls")) { *function = NULL; return 0; }
    *function = (void *)get_elf_calls;
    return 1;
}

const struct xsim_kernel_functions *xsim_kernel_functions_prepare(
    const struct xsim_kernel_functions *functions, const char *const apple[])
{
    if (!functions || functions->version < 5) return functions;
    uintptr_t pointer = elf_pointer(apple);
    if (!pointer) return NULL;
    translated.version = 4;
    for (size_t i = 0; i < 12; ++i) translated.callbacks[i] = functions->callbacks[i];
    translated.dyld_func_lookup = dyld_lookup;
    translated.posix_spawn_prepare = NULL;
    translated.posix_spawn_parent = NULL;
    translated.posix_spawn_child = NULL;
#ifdef XSIM_KERNEL_INIT_KQUEUE
    translated.kqueue_closed_fd = queue_closed_fd;
    translated.kqueue_close = queue_close;
#else
    translated.kqueue_closed_fd = NULL;
    translated.kqueue_close = NULL;
#endif
    elf_calls = (void *)pointer;
    atomic_store_explicit(&modern_kernel,1,memory_order_release);
    return &translated;
}

#ifndef XSIM_KERNEL_INIT_TEST
#define XSIM_STRING_INNER(value) #value
#define XSIM_STRING(value) XSIM_STRING_INNER(value)
extern void _libc_initializer(const struct xsim_libc_functions *,const char *const *,const char *const *,const void *);
typedef void (*libc_initializer)(const struct xsim_libc_functions *,const char *const *,const char *const *,const void *);
static void observe_libc_initializer(const struct xsim_libc_functions *,const char *const *,const char *const *,const void *);
struct libc_interpose {libc_initializer replacement,original;};
__attribute__((used,section("__DATA,__interpose")))
static const struct libc_interpose libc_record={observe_libc_initializer,_libc_initializer};
static void observe_libc_initializer(const struct xsim_libc_functions *functions,const char *const *environment,
                                    const char *const *apple,const void *variables)
{
    /* The original initializer receives its original table and arguments.
     * Publish the supplied callbacks only after its own registration returns. */
    ((const volatile struct libc_interpose *)&libc_record)->original(functions,environment,apple,variables);
    (void)xsim_libc_functions_install(functions);
}
/* The builder derives this offset from the pinned binary and verifies the
 * exact eight-byte prologue before redirecting its public entry point.
 */
__attribute__((naked)) static void original_init(
    const struct xsim_kernel_functions *functions __attribute__((unused)),
    const char *const envp[] __attribute__((unused)),
    const char *const apple[] __attribute__((unused)),
    const void *vars __attribute__((unused)))
{
    __asm__("movq _mach_msg@GOTPCREL(%rip), %rax\n\t"
            "addq $" XSIM_STRING(XSIM_KERNEL_INIT_CONTINUATION_DELTA) ", %rax\n\t"
            "pushq %rbp\n\tmovq %rsp, %rbp\n\tsubq $0x30, %rsp\n\t"
            "jmpq *%rax");
}

void xsim_libkernel_init(const struct xsim_kernel_functions *functions,
                        const char *const envp[], const char *const apple[],
                        const void *vars)
{
    const struct xsim_kernel_functions *adapted = xsim_kernel_functions_prepare(functions, apple);
    if (!adapted) {
        static const char message[] = "xsim: modern kernel initialization lacks a valid mldr ELF handoff\n";
        (void)__linux_syscall(1, 2, (long)message, sizeof(message)-1, 0, 0, 0);
        (void)__linux_syscall(231, 1, 0, 0, 0, 0, 0);
        __builtin_trap();
    }
    original_init(adapted, envp, apple, vars);
}
#endif
