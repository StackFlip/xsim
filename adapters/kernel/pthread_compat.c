/* Callback ABI from Apple's published pthread/workgroup_private.h.
 * Cooperative workqueue requests (_pthread_workqueue_add_cooperativethreads)
 * dispatch via xsim_pthread_workqueue_add_cooperativethreads in workqueue.c.
 * The pinned Darling pool's bsdthread_ctl still always returns zero without
 * applying a signal-mask policy, so _pthread_workqueue_allow_send_signals
 * continues to return ENOTSUP truthfully.
 */
#include "pthread_compat.h"
#include "workqueue.h"
#include <stdatomic.h>
#include <stddef.h>

extern int *__error(void);
extern void abort(void) __attribute__((noreturn));
extern int swtch_pri(int);

enum { XSIM_EINVAL = 22, XSIM_ENOTSUP = 45 };
static _Atomic(const struct xsim_pthread_workgroup_functions *) workgroup_functions;

_Static_assert(offsetof(struct xsim_pthread_workgroup_functions, create_with_workgroup) == 8,
               "published x86_64 workgroup callback ABI changed");

void pthread_install_workgroup_functions_np(const struct xsim_pthread_workgroup_functions *functions)
{
    if (!functions || functions->version != 1 || !functions->create_with_workgroup)
        abort();
    const struct xsim_pthread_workgroup_functions *expected = NULL;
    if (!atomic_compare_exchange_strong_explicit(&workgroup_functions, &expected, functions,
                                                 memory_order_release, memory_order_relaxed))
        abort();
}

int pthread_create_with_workgroup_np(xsim_pthread_t *thread, xsim_workgroup_t group,
                                    const xsim_pthread_attr_t *attributes,
                                    void *(*start)(void *), void *context)
{
    const struct xsim_pthread_workgroup_functions *functions =
        atomic_load_explicit(&workgroup_functions, memory_order_acquire);
    if (!functions) abort();
    return functions->create_with_workgroup(thread, group, attributes, start, context);
}

int _pthread_workqueue_add_cooperativethreads(int count, unsigned long priority)
{
    return xsim_pthread_workqueue_add_cooperativethreads(count, priority);
}

int _pthread_workqueue_allow_send_signals(int signal)
{
    *__error() = signal < 1 || signal > 31 ? XSIM_EINVAL : XSIM_ENOTSUP;
    return -1;
}

void pthread_yield_np(void)
{
    (void)swtch_pri(0);
}
