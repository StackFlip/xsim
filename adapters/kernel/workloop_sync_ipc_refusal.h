#ifndef XSIM_WORKLOOP_SYNC_IPC_REFUSAL_H
#define XSIM_WORKLOOP_SYNC_IPC_REFUSAL_H
#include <stdint.h>
/* Diagnostic only. libdispatch __dispatch_sync_ipc_handoff_begin accepts 0 and
 * ENOENT from its EVFILT_WORKLOOP NOTE_WL_SYNC_IPC registration and traps on
 * any other receipt. The adapter records the most recent such answer and the
 * branch that produced it. Recording never changes an answer. Field offsets
 * are fixed so an observer can read the record from a stopped process. */
enum {
    XSIM_SYNC_IPC_REFUSAL_MAGIC=0x31637973U, /* "syc1" */
    XSIM_SYNC_IPC_REFUSAL_VERSION=2,   /* 2: branch 8 names its BIND check */
    XSIM_SYNC_IPC_BRANCH_CONTRACT=1,   /* xflags or fflags outside the workloop contract */
    XSIM_SYNC_IPC_BRANCH_SHAPE=2,      /* note/flag shape or debounce read */
    XSIM_SYNC_IPC_BRANCH_VALIDATION=3, /* server port validation other than eligible */
    XSIM_SYNC_IPC_BRANCH_GATE=4,       /* client loop gate: owner or sched priority */
    XSIM_SYNC_IPC_BRANCH_CAPACITY=5,   /* client note table full */
    XSIM_SYNC_IPC_BRANCH_BACKEND=6,    /* server attach, backend op 1 */
    XSIM_SYNC_IPC_BRANCH_REMOVE=7,     /* server remove, backend op 2 */
    XSIM_SYNC_IPC_BRANCH_BIND=8,       /* servicer bind, backend op 3; ident 0, the
                                        * loop latches this error for later kevents */
    XSIM_SYNC_IPC_GATE_OWNER=1,        /* loop has a discovered owner */
    XSIM_SYNC_IPC_GATE_INACTIVE=2,     /* no callback is active */
    XSIM_SYNC_IPC_GATE_NO_SERVICER=4,  /* no bound servicer thread */
    XSIM_SYNC_IPC_GATE_SCHED_PRIORITY=8 /* loop has a scheduling priority */
};
struct xsim_sync_ipc_refusal {
    uint32_t magic,version;       /* 0 */
    uint64_t count;               /* 8: fatal answers recorded so far */
    int32_t branch,error;         /* 16 */
    uint32_t gate,current;        /* 24: gate mask; caller's Mach thread name */
    uint64_t loop_id;             /* 32 */
    uint64_t ident;               /* 40: port name */
    uint16_t flags,bind_turnstile;/* 48: branch 8: flags is the callback request's nice+20;
                                   * turnstile priority | base_pri<<8 */
    uint32_t fflags;              /* 52 */
    uint32_t xflags,bind_donor_tid;/* 56: branch 8: xflags is the nice asked of Linux+20;
                                   * refusing note's donor Linux TID */
    uint32_t owner,servicer;      /* 64 */
    int32_t active,sched_priority;/* 72 */
    int32_t validation;           /* 80: server validation answer, -1 if not asked;
                                   * branch 8: donor Linux raw priority (20-nice) */
    int32_t backend;              /* 84: backend answer, -1 if not asked */
    uint64_t port_state;          /* 88: rights | link state<<32 | special reply<<40 | kobject<<41;
                                   * branch 8: that Linux setpriority result (uint32) */
    int32_t inspect_error,pid;    /* 96: server loop inspection after a backend answer */
    uint64_t inspect[4];          /* 104: server loops, notes, inheritor thread id, bound loops */
    int32_t current_tid,current_priority;   /* 136: Linux getpriority raw: 20-nice, or -errno */
    int32_t current_policy,servicer_tid;    /* 144: Linux sched_getscheduler, or -errno */
    int32_t servicer_priority,servicer_policy; /* 152 */
    int32_t base_nice,bind_check; /* 160: branch 8: XSIM_SYNC_IPC_BIND_* or -1 */
    int64_t realtime_sec,realtime_nsec; /* 168: Linux CLOCK_REALTIME */
};
_Static_assert(sizeof(struct xsim_sync_ipc_refusal)==184,"fixed observer layout");
/* Server answer to BIND (op 3) and the read-only DONATION query (op 8).
 * Values not examined are -1. For BIND, check names the refusing check and
 * name is that note's port name (0 for loop-level checks). For DONATION,
 * check is the number of linked notes with a waiting donor and the donor
 * fields name the one with the highest Linux priority (lowest nice). */
enum {
    XSIM_SYNC_IPC_BIND_BOUND=0,
    XSIM_SYNC_IPC_BIND_OWNER=1,            /* another thread owns the loop */
    XSIM_SYNC_IPC_BIND_LOOP_TURNSTILE=2,   /* loop turnstile priority > servicer base_pri */
    XSIM_SYNC_IPC_BIND_SERVICER_POLICY=3,  /* servicer dead, not SCHED_OTHER or unreadable */
    XSIM_SYNC_IPC_BIND_NOTE_TURNSTILE=4,   /* note donation turnstile > servicer base_pri */
    XSIM_SYNC_IPC_BIND_DONOR_POLICY=5,     /* donor dead, not SCHED_OTHER or unreadable */
    XSIM_SYNC_IPC_BIND_DONOR_NICE=6,       /* donor's nice is below the servicer's */
    XSIM_SYNC_IPC_BIND_TARGET=7            /* servicer is not the live calling thread */
};
struct xsim_sync_ipc_bind_detail {
    int32_t check;uint32_t name;
    int32_t donor_tid,donor_priority;      /* Linux raw priority: 20-nice */
    int32_t servicer_tid,servicer_priority;
    int32_t ts_priority,base_pri;
};
_Static_assert(sizeof(struct xsim_sync_ipc_bind_detail)==32,"server copyout layout");
static inline uint32_t xsim_sync_ipc_gate(uint32_t owner,int active,uint32_t servicer,int sched_priority)
{
    return (owner?XSIM_SYNC_IPC_GATE_OWNER:0U)|(!active?XSIM_SYNC_IPC_GATE_INACTIVE:0U)|
        (!servicer?XSIM_SYNC_IPC_GATE_NO_SERVICER:0U)|(sched_priority?XSIM_SYNC_IPC_GATE_SCHED_PRIORITY:0U);
}
/* The answers libdispatch traps on (it accepts 0 and ENOENT). */
static inline int xsim_sync_ipc_fatal(int error){return error!=0 && error!=2;}
#endif
