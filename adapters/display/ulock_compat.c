/* Correct the official Darling package's ULF_NO_ERRNO return contract.
 * Its syscall handler encodes negative errors with &~0x800, but its exported
 * wrapper still routes those values through cerror (e.g. timeout errno 2108).
 * Execute the original kernel wait/wake without that flag, then recover the
 * real Darwin errno and restore the caller's errno. Synchronization and
 * timeout remain the original kernel implementation. */
#include <stdint.h>
extern void *dlsym(void *, const char *);
extern int *__error(void);
static int (*originalWait)(uint32_t, void *, uint64_t, uint32_t);
static int (*originalWake)(uint32_t, void *, uint64_t);
enum { NO_ERRNO = 0x01000000 };

int __ulock_wait(uint32_t operation, void *address, uint64_t value, uint32_t timeout)
{
    if (!(operation & NO_ERRNO)) return originalWait(operation, address, value, timeout);
    int *error = __error(), saved = *error;
    int result = originalWait(operation & ~NO_ERRNO, address, value, timeout);
    if (result == -1) result = -*error;
    *error = saved;
    return result;
}

int __ulock_wake(uint32_t operation, void *address, uint64_t wakeValue)
{
    if (!(operation & NO_ERRNO)) return originalWake(operation, address, wakeValue);
    int *error = __error(), saved = *error;
    int result = originalWake(operation & ~NO_ERRNO, address, wakeValue);
    if (result == -1) result = -*error;
    *error = saved;
    return result;
}

__attribute__((constructor)) static void loadOriginalUlocks(void)
{
    originalWait = dlsym((void *)(intptr_t)-1, "__ulock_wait");
    originalWake = dlsym((void *)(intptr_t)-1, "__ulock_wake");
    if (!originalWait || !originalWake) __builtin_trap();
}
