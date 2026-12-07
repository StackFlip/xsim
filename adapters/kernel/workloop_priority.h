#ifndef XSIM_WORKLOOP_PRIORITY_H
#define XSIM_WORKLOOP_PRIORITY_H
/* XNU applies a servicer's workqueue priority with no failure path
 * (osfmk/kern/thread_policy.c:864-898 thread_set_workq_pri is void), so a
 * parked sync wait only ends with 0 or EINTR (bsd/kern/kern_event.c:2520-2550).
 * Linux refuses to lower nice without CAP_SYS_NICE with EACCES and leaves the
 * thread at its actual inherited nice. That refusal is not a workloop error.
 * Every other setpriority error, and any real-time policy request, remains
 * an error. */
static inline int xsim_workloop_nice_error(int result)
{
    return result==-13 ? 0 : result<0 ? -result : 0;
}
#endif
