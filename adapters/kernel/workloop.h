#ifndef XSIM_WORKLOOP_H
#define XSIM_WORKLOOP_H
#include "workqueue.h"
typedef void (*xsim_workloop_callback)(uint64_t *,void **,int *);
/* Set once before kevent_id. No capabilities are advertised by this module. */
int xsim_workloop_setup(xsim_workloop_callback,int inherited_nice);
/* Detach real fd registrations and preserve requested terminal notifications. */
void xsim_workloop_closed_fd(int);
long xsim_sys_kevent_id(uint64_t,const struct xsim_kevent_qos *,int,
                       struct xsim_kevent_qos *,int,void *,unsigned long *,unsigned int);
long xsim_sys_kqueue_workloop_ctl(unsigned long,unsigned long,const void *,unsigned long);
/* Optional genuine libkqueue hook, invoked only during its Mach receive.
 * 1 supplies the active workloop arena (including a real zero-sized arena);
 * 0 leaves ordinary kevent64's existing default-buffer behavior unchanged. */
int xsim_workloop_get_mach_data(uint64_t *address,uint64_t *length);
/* Diagnostic lifecycle API: waits for real callbacks and releases backing
 * descriptors/semaphores. It rejects outstanding synchronous waiters. */
int xsim_workloop_destroy(uint64_t);
struct xsim_workloop_snapshot {
    uint64_t id; uint32_t owner; unsigned int notes,callbacks,pending;
    int descriptor,error;
};
int xsim_workloop_inspect(uint64_t,struct xsim_workloop_snapshot *);
/* Diagnostic only: the real thread whose call created a loop, the thread
 * that created its manager, the manager, and the loop's latest worker, each
 * with the Linux nice it measured for itself. Nothing reads it into an answer. */
struct xsim_workloop_lineage {
    uint64_t id;
    int requester_tid,requester_nice,creator_tid,creator_nice,manager_tid,manager_nice;
    int worker_tid,worker_start_nice,worker_asked_nice,worker_setpriority,worker_nice;
    unsigned int workers;
};
int xsim_workloop_lineage(uint64_t,struct xsim_workloop_lineage *);
/* Internal fork barrier; caller orders these around the real kqueue barrier. */
void xsim_workloop_fork_prepare(void);
void xsim_workloop_fork_parent(void);
void xsim_workloop_fork_child(void);

#endif
