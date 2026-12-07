#ifndef XSIM_WORKLOOP_HANDOFF_H
#define XSIM_WORKLOOP_HANDOFF_H
#include <stdatomic.h>
#include <stdint.h>
extern int __linux_syscall(int,long,long,long,long,long,long);
extern uint32_t mach_task_self_;
extern int semaphore_create(uint32_t,uint32_t *,int,int),semaphore_destroy(uint32_t,uint32_t),semaphore_signal(uint32_t),semaphore_wait(uint32_t),semaphore_timedwait(uint32_t,uint64_t);
/* Only adapter-owned handoffs use this type. No address or Mach name escapes
 * to Apple callers or another process. Fork drops the registry and creator;
 * a callback child returns before touching its vanished manager's job. */
typedef struct { _Atomic int count; uint32_t initialized; } xsim_handoff;
static inline int xsim_handoff_init(xsim_handoff *s)
{
#ifdef XSIM_WORKLOOP_LOCAL_HANDOFF
    atomic_store_explicit(&s->count,0,memory_order_relaxed);s->initialized=1;return 0;
#else
    return semaphore_create(mach_task_self_,&s->initialized,0,0);
#endif
}
static inline int xsim_handoff_destroy(xsim_handoff *s)
{
#ifdef XSIM_WORKLOOP_LOCAL_HANDOFF
    s->initialized=0;return 0;
#else
    return semaphore_destroy(mach_task_self_,s->initialized);
#endif
}
static inline int xsim_handoff_post(xsim_handoff *s)
{
#ifdef XSIM_WORKLOOP_LOCAL_HANDOFF
    atomic_fetch_add_explicit(&s->count,1,memory_order_release);
    if(__linux_syscall(202,(long)&s->count,129,1,0,0,0)<0)__builtin_trap();
    return 0;
#else
    return semaphore_signal(s->initialized);
#endif
}
#ifdef XSIM_WORKLOOP_LOCAL_HANDOFF
static inline uint64_t xsim_handoff_now(void)
{struct {long s,n;} t;if(__linux_syscall(228,1,(long)&t,0,0,0,0))__builtin_trap();return t.s*1000000000ULL+t.n;}
#endif
static inline int xsim_handoff_timed(xsim_handoff *s,uint64_t packed,int timed)
{
#ifdef XSIM_WORKLOOP_LOCAL_HANDOFF
    uint64_t end=timed?xsim_handoff_now()+(uint32_t)packed*1000000000ULL+(packed>>32):0;
    for(;;) {
        int count=atomic_load_explicit(&s->count,memory_order_acquire);
        while(count>0)if(atomic_compare_exchange_weak_explicit(&s->count,&count,count-1,memory_order_acquire,memory_order_relaxed))return 0;
        struct {long s,n;} remaining;long timeout=0;
        if(timed){uint64_t now=xsim_handoff_now();if(now>=end)return 49;uint64_t left=end-now;remaining.s=left/1000000000;remaining.n=left%1000000000;timeout=(long)&remaining;}
        int r=__linux_syscall(202,(long)&s->count,128,0,timeout,0,0);
        if(r && r!=-4 && r!=-11 && r!=-110)return 5;
    }
#else
    return timed?semaphore_timedwait(s->initialized,packed):semaphore_wait(s->initialized);
#endif
}
static inline int xsim_handoff_wait(xsim_handoff *s)
{int r;do r=xsim_handoff_timed(s,0,0);while(r==14);return r;}
#endif
