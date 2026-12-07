#ifndef XSIM_LOCAL_MUTEX_H
#define XSIM_LOCAL_MUTEX_H
#include <stdatomic.h>
/* Raw Linux syscalls preserve Darwin errno. This process-private lock keeps
 * fork/signal policy at the call site: it is not recursive or robust. */
extern int __linux_syscall(int,long,long,long,long,long,long);
typedef _Atomic int xsim_local_mutex;
#define XSIM_LOCAL_MUTEX_INIT 0
static inline void xsim_local_lock(xsim_local_mutex *lock)
{
    int expected=0;
    if(atomic_compare_exchange_strong_explicit(lock,&expected,1,memory_order_acquire,memory_order_relaxed))return;
    for(;;) {
        if(atomic_exchange_explicit(lock,2,memory_order_acquire)==0)return;
        int result=__linux_syscall(202,(long)lock,128,2,0,0,0);
        if(result && result!=-4 && result!=-11)__builtin_trap();
    }
}
static inline void xsim_local_unlock(xsim_local_mutex *lock)
{
    if(atomic_exchange_explicit(lock,0,memory_order_release)==2)
        if(__linux_syscall(202,(long)lock,129,1,0,0,0)<0)__builtin_trap();
}
/* Caller must already have quiesced state with its fork-prepare barrier. */
static inline void xsim_local_reset(xsim_local_mutex *lock)
{atomic_store_explicit(lock,0,memory_order_relaxed);}
#endif
