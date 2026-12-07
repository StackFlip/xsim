/* Named workloop compatibility over the genuine Darling kqueue engine.
 * EVFILT_WORKLOOP state follows XNU filt_wlupdate/attach/touch; scheduling uses
 * real Darwin pthreads and Mach semaphores. Unsupported turnstile/sync IPC
 * operations fail explicitly. See docs/workloop-progress.md for its scope. */
#include "workloop.h"
#include "local_mutex.h"
#include "workloop_event_wait.h"
#include "workloop_handoff.h"
#include "xsim-credentials.h"
#include "workloop_priority.h"
#include "workloop_sync_ipc_refusal.h"
#include <stdatomic.h>
extern int *__error(void);
extern void *dlsym(void *,const char *);
extern void *calloc(size_t,size_t);
extern void free(void *);
extern int __linux_syscall(int,long,long,long,long,long,long);
extern uint32_t mach_task_self_;
extern int semaphore_create(uint32_t,uint32_t *,int,int);
extern int semaphore_signal(uint32_t);
extern int semaphore_wait(uint32_t);
extern int semaphore_timedwait(uint32_t,uint64_t);
extern int semaphore_destroy(uint32_t,uint32_t);
typedef struct _opaque_pthread_t *pthread_t;
extern int pthread_create(pthread_t *,const void *,void *(*)(void *),void *);
extern int pthread_detach(pthread_t);
extern int pthread_join(pthread_t,void **);
extern int pthread_atfork(void (*)(void),void (*)(void),void (*)(void));
extern void xsim_kqueue_spawn_prepare(void),xsim_kqueue_spawn_parent(void),xsim_kqueue_spawn_child(void);
extern pthread_t pthread_self(void);
extern uint32_t pthread_mach_thread_np(pthread_t);
extern void _pthread_setspecific_static(unsigned long,const void *);
extern unsigned int _pthread_qos_class_decode(unsigned long,int *,unsigned long *);
extern unsigned long _pthread_qos_class_encode(unsigned int,int,unsigned long);
extern int thread_info(uint32_t,int,int *,unsigned int *);
struct timespec {long sec,nsec;};
struct event64 {uint64_t ident;int16_t filter;uint16_t flags;uint32_t fflags;int64_t data;uint64_t udata,ext[2];};
/* The host kernel's public wrappers use coalesced weak libkqueue copies.
 * Call this module's linked engine explicitly so its receive and lifecycle
 * contracts apply to every named queue. */
extern int xsim_kqueue_impl(void);
extern int xsim_kevent64_impl(int,const struct event64 *,int,struct event64 *,int,unsigned int,const struct timespec *);
extern int xsim_kqueue_close(int);
extern void xsim_kqueue_closed_fd(int);
#define kqueue xsim_kqueue_impl
#define kevent64 xsim_kevent64_impl
#define close xsim_kqueue_close
extern void _simple_dprintf(int,const char *,...);
enum {SLAB_CAPACITY=64,MAX_NOTE_SLABS=64,EVENTS=32,ADD=1,DELETE=2,ENABLE=4,DISABLE=8,RECEIPT=0x40,ERROR=0x4000,
      WORKLOOP=0x400,IMMEDIATE=1,ERROR_EVENTS=2,MUST_EXIST=0x20000,MUST_NOT_EXIST=0x40000,
      REQUEST=1,SYNC_WAIT=4,SYNC_WAKE=8,UPDATE_QOS=0x10,END_OWNER=0x20,
      DISCOVER_OWNER=0x80,IGNORE_STALE=0x100,WORKLOOP_FILTER=-17};
struct note {int used,signalled,waiting,vanish_requested,detached,disabled,deferred;uint32_t wake;uint16_t last_flags;uint64_t changed_ns;struct xsim_kevent_qos event;};
struct note_slab {struct note notes[SLAB_CAPACITY];struct note_slab *next;};
struct loop {
    uint64_t id;int descriptor,error,stopping,active,request_pending;
    uint32_t wake,owner,servicer;unsigned int references,callbacks;
#ifdef XSIM_WORKLOOP_EVENT_WAIT
    struct xsim_event_wait event_wait;
    _Atomic uint64_t wake_generation;
#endif
    int ctl_retained,sched_priority;
    struct note_slab first_slab;
    unsigned int slab_count;
    struct xsim_kevent_qos pending[EVENTS];int count;
    struct xsim_workloop_lineage lineage;
#ifdef XSIM_SYNC_IPC_BACKEND
    int sync_ipc_registered;
    uint32_t sync_ipc_active;
    uint8_t sync_ipc_bound;
    int servicer_tid; /* diagnostic only: Linux TID of the bound servicer */
#endif
    unsigned long registrations[18][3],too_large[3],deliveries;
    uint64_t stats_at;
    int sched_policy,cpu_percent,cpu_refill_ms;
    int64_t cpu_tokens_ns;
    uint64_t cpu_last_ns;
    struct loop *next; /* registry link; state_lock */
};
struct callback_job {struct loop *loop;struct xsim_kevent_qos events[EVENTS];int count,error;unsigned long priority;int nice,target_nice,nice_result,start_nice;xsim_handoff started;int reused,fresh_nice,declined;unsigned char data[32768];};
/* XNU parks a workqueue thread when its callback returns and binds the next
 * thread request to an idle thread before creating one
 * (bsd/pthread/pthread_workqueue.c:3001-3029,3600-3700,3871-3960). An idle
 * thread dies after wq_reduce_pool_window, 5 s (workqueue_internal.h:292,
 * pthread_workqueue.c:866-883). A manager therefore keeps its one callback
 * worker parked between jobs for that window, and a manager whose loop was
 * retired idle waits that long for the next new loop. Loop lifetime itself is
 * unchanged. Lineage's worker fields and count now describe deliveries. */
#define IDLE_WINDOW_NS 5000000000ULL
enum {IDLE_MANAGERS=4};
struct servicer {
    struct servicer *next;      /* idle list; state_lock */
    struct loop *loop;          /* set by the thread that assigns it; state_lock */
    xsim_handoff assign,work,done;  /* created on first use */
    int creator_tid,creator_nice,nice;
    pthread_t worker;int worker_live;
    struct callback_job *job;   /* NULL tells a parked worker to exit */
    uint64_t idle_since;        /* CLOCK_MONOTONIC ns of the worker's last return */
};
/* Supported KQ_WORKLOOP_CREATE flags: SCHED_PRI (1), SCHED_POL (2), CPU_PERCENT (4). */
struct ctl_params {int version,flags;uint64_t id;int priority,policy,percent,refill;uint32_t work_interval;} __attribute__((packed));
_Static_assert(sizeof(struct ctl_params)==36,"XNU ctl layout");
/* Intrusive registry: allocation, lookup and removal hold state_lock.
 * Entries never move while managers, callbacks or syscall users retain them. */
static struct loop *loops;
#ifdef XSIM_WORKLOOP_EVENT_WAIT
static _Atomic unsigned long unannounced_work;
#endif
static xsim_local_mutex state_lock=XSIM_LOCAL_MUTEX_INIT;
static xsim_workloop_callback callback;
static int base_nice;
/* Manager creator; see create_manager_locked(). */
static xsim_handoff creator_request,creator_done;
static struct servicer *creator_servicer;
static int creator_result,creator_running;
static struct servicer *idle_servicers;
static unsigned int idle_servicer_count;
/* All named-queue engine calls hold state_lock. The hook must not acquire it:
 * it runs synchronously inside that same real engine call. Other engine users
 * retain their normal buffer; atomic ownership excludes their thread. */
static _Atomic(pthread_t) data_thread;
static uint64_t data_address,data_length;
static uint64_t data_message_qos,data_auxiliary_length;
/* kevent64 has only two ext words. Preserve the genuine four-word server
 * result across this synchronous engine boundary for kevent_id consumers. */
void xsim_workloop_set_mach_result(uint64_t qos,uint64_t auxiliary_length)
{
    pthread_t owner=atomic_load_explicit(&data_thread,memory_order_acquire);
    if(!owner || owner!=pthread_self())return;
    data_message_qos=qos;data_auxiliary_length=auxiliary_length;
}
int xsim_workloop_get_mach_data(uint64_t *address,uint64_t *length)
{
    pthread_t owner=atomic_load_explicit(&data_thread,memory_order_acquire);
    if(!owner || owner!=pthread_self())return 0;
    *address=data_address;*length=data_length;return 1;
}
/* Optional diagnostics use raw Linux file operations, avoiding close hooks
 * while the registry lock is held. Each line is a cumulative loop snapshot. */
extern char *getenv(const char *);
extern int snprintf(char *,size_t,const char *,...);
extern int atexit(void (*)(void));
static void stats_exit(void);
static int stats_exit_registered;
static uint64_t monotonic_ns(void);
static int thread_cputime_ns(uint64_t *out);
static int stats_class(unsigned flags){return flags&0x100?0:flags&0x20?1:2;}
#ifdef XSIM_WORKLOOP_EVENT_WAIT
static int unannounced_log_enabled(void)
{
    const char *value=getenv("XSIM_WORKLOOP_TRACE");
    if(!value || !*value || value[0]=='0')value=getenv("XSIM_WORKLOOP_COUNTER_DIR");
    return value && *value && value[0]!='0';
}
#endif
static int stats_open(void)
{
    const char *dir=getenv("XSIM_WORKLOOP_COUNTER_DIR");if(!dir || !*dir)return -1;
    char path[1024];int n=snprintf(path,sizeof(path),"%s/%d.log",dir,__linux_syscall(39,0,0,0,0,0,0));
    if(n<0 || (size_t)n>=sizeof(path))return -1;
    return __linux_syscall(257,-100,(long)path,0x80441,0644,0,0);
}
static void stats_dump(struct loop *loop,int force)
{
    if(!getenv("XSIM_WORKLOOP_COUNTER_DIR"))return;
    uint64_t now=monotonic_ns();if(!force && now-loop->stats_at<2000000000ULL)return;
    loop->stats_at=now;int fd=stats_open();if(fd<0)return;
    _simple_dprintf(fd,"loop=%llu deliveries=%lu too_large=%lu,%lu,%lu\n",
        (unsigned long long)loop->id,loop->deliveries,loop->too_large[0],loop->too_large[1],loop->too_large[2]);
    for(int f=0;f<18;f++)for(int c=0;c<3;c++)if(loop->registrations[f][c])
        _simple_dprintf(fd,"loop=%llu filter=%d class=%d registrations=%lu\n",
            (unsigned long long)loop->id,-f,c,loop->registrations[f][c]);
    __linux_syscall(3,fd,0,0,0,0,0);
}
static void stats_registration(struct loop *loop,const struct xsim_kevent_qos *event)
{
    for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next)
        for(int i=0;i<SLAB_CAPACITY;i++) {
            struct note *n=&slab->notes[i];
            if(n->used && n->event.ident==event->ident && n->event.filter==event->filter &&
               n->event.udata==event->udata) {n->last_flags=event->flags;n->changed_ns=monotonic_ns();}
        }
    if(!(event->flags&ADD) || (event->flags&DELETE))return;
    if(!getenv("XSIM_WORKLOOP_COUNTER_DIR"))return;
    /* Dyld forbids initializers in this low-level image, which does not
     * link libSystem. A Mach-O destructor creates such an initializer. Register
     * lazily on the first real queue operation (serialized by state_lock). */
    if(!stats_exit_registered && atexit(stats_exit)==0)stats_exit_registered=1;
    int f=-event->filter,c=stats_class(event->flags);if(f>=0 && f<18)loop->registrations[f][c]++;
    if(c!=0) {
        int fd=stats_open();if(fd>=0) {
            _simple_dprintf(fd,"nondispatch loop=%llu note=%llu filter=%d flags=0x%x udata=%llu\n",
                (unsigned long long)loop->id,(unsigned long long)event->ident,event->filter,event->flags,(unsigned long long)event->udata);
            __linux_syscall(3,fd,0,0,0,0,0);
        }
    }
    stats_dump(loop,1);
}
static int wake_loop(struct loop *loop)
{
#ifdef XSIM_WORKLOOP_EVENT_WAIT
    atomic_fetch_add_explicit(&loop->wake_generation,1,memory_order_relaxed);
    return xsim_event_post(&loop->event_wait);
#else
    return semaphore_signal(loop->wake);
#endif
}
static void lock(void){xsim_local_lock(&state_lock);}
static void unlock(void){xsim_local_unlock(&state_lock);}
static void stats_exit(void)
{
    if(!getenv("XSIM_WORKLOOP_COUNTER_DIR"))return;
    lock();for(struct loop *loop=loops;loop;loop=loop->next)stats_dump(loop,1);unlock();
}
/* Named queues are per-process. Lock before the real kqueue barrier; child
 * cleanup drops copied metadata, never destroys a parent's Mach semaphore. */
static _Atomic int fork_registration,registration_pid;
static xsim_local_mutex preflight_lock = XSIM_LOCAL_MUTEX_INIT;
static uint64_t preflight_ok[5];
static _Atomic uintptr_t cached_outside_qos_state; /* 0=unresolved, 1=absent, else fn ptr */
static void free_extra_slabs(struct loop *loop)
{
    struct note_slab *slab=loop->first_slab.next;
    loop->first_slab.next=0;
    loop->slab_count=1;
    while(slab){struct note_slab *next=slab->next;free(slab);slab=next;}
}
void xsim_workloop_fork_prepare(void){lock();}
void xsim_workloop_fork_parent(void){unlock();}
void xsim_workloop_fork_child(void)
{
    while(loops){struct loop *next=loops->next;
#ifdef XSIM_WORKLOOP_EVENT_WAIT
        xsim_event_wait_close(&loops->event_wait);
#endif
        free_extra_slabs(loops);
        free(loops);loops=next;}
    atomic_store_explicit(&data_thread,0,memory_order_relaxed);
    /* Only the forking thread survives; the manager creator did not, nor did
     * any parked manager or worker. Their semaphores belong to the parent. */
    creator_running=0;
    for(struct servicer *s=idle_servicers,*next;s;s=next){next=s->next;free(s);}
    idle_servicers=0;idle_servicer_count=0;
    data_address=data_length=data_message_qos=data_auxiliary_length=0;
    atomic_store_explicit(&registration_pid,__linux_syscall(39,0,0,0,0,0,0),memory_order_relaxed);
    /* This callback may run immediately after registration, before the
     * registering parent thread publishes its ready state. */
    atomic_store_explicit(&fork_registration,2,memory_order_release);
    xsim_local_reset(&state_lock);
    xsim_local_reset(&preflight_lock);
    for(int i=0;i<5;i++)preflight_ok[i]=0;
    atomic_store_explicit(&cached_outside_qos_state,0,memory_order_relaxed);
    /* Immutable callback registration and base_nice remain valid in child. */
}
static void workloop_atfork_prepare(void){xsim_workloop_fork_prepare();xsim_kqueue_spawn_prepare();}
static void workloop_atfork_parent(void){xsim_kqueue_spawn_parent();xsim_workloop_fork_parent();}
static void workloop_atfork_child(void){xsim_kqueue_spawn_child();xsim_workloop_fork_child();}
static int register_fork_handlers(void)
{
    int pid=__linux_syscall(39,0,0,0,0,0,0),previous=atomic_load_explicit(&registration_pid,memory_order_acquire);
    if(previous && previous!=pid) {
        /* A fork during the initial registration cannot inherit any queue:
         * publication is forbidden until pthread_atfork has returned. */
        atomic_store_explicit(&fork_registration,0,memory_order_relaxed);
        xsim_local_reset(&state_lock);
    }
    atomic_store_explicit(&registration_pid,pid,memory_order_release);
    for(;;) {
        int state=atomic_load_explicit(&fork_registration,memory_order_acquire);
        if(state==2)return 0;
        if(state==0 && atomic_compare_exchange_weak_explicit(&fork_registration,&state,1,memory_order_acq_rel,memory_order_acquire)) {
            int error=pthread_atfork(workloop_atfork_prepare,workloop_atfork_parent,workloop_atfork_child);
            atomic_store_explicit(&fork_registration,error?0:2,memory_order_release);
            return error;
        }
        __linux_syscall(24,0,0,0,0,0,0);
    }
}
static int copy_memory(void *destination,const void *source,size_t length,int write_remote)
{
    if(!length)return 0;
    struct {void *base;size_t length;} local={write_remote?(void *)source:destination,length},
                                     remote={write_remote?destination:(void *)source,length};
    int pid=__linux_syscall(39,0,0,0,0,0,0);
    int result=__linux_syscall(write_remote?311:310,pid,(long)&local,1,(long)&remote,1,0);
    return result==(int)length?0:14;
}
static int priority_nice(unsigned long priority)
{
    unsigned long flags=0;int relative=0;
    unsigned int qos=_pthread_qos_class_decode(priority,&relative,&flags);
    if(flags&~0x84000000UL || relative>0 || relative<-15)return -1;
    switch(qos){case 0x15:case 0x19:case 0x21:return base_nice;
        case 0x11:return base_nice>=18?base_nice:base_nice<17?base_nice+2:18;
        case 9:return base_nice>=18?base_nice:base_nice<15?base_nice+4:18;
        case 5:return 19;default:return -1;}
}
static struct loop *find(uint64_t id)
{for(struct loop *loop=loops;loop;loop=loop->next)if(loop->id==id)return loop;return 0;}
static void unlink_loop_locked(struct loop *loop)
{for(struct loop **p=&loops;*p;p=&(*p)->next)if(*p==loop){*p=loop->next;return;}}
static struct note *find_note(struct loop *loop,uint64_t ident,int filter)
{
    for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next)
        for(int i=0;i<SLAB_CAPACITY;i++)
            if(slab->notes[i].used&&slab->notes[i].event.ident==ident&&slab->notes[i].event.filter==filter)
                return &slab->notes[i];
    return 0;
}
/* Udata-specific registrations retain their identity after fd detachment.
 * A recycled descriptor may have a new live registration alongside the old
 * terminal note; never let deleting the old one touch that new backend. */
static struct note *find_ordinary(struct loop *loop,const struct xsim_kevent_qos *event)
{
    for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next) {
        for(int i=0;i<SLAB_CAPACITY;i++) {
            struct note *note=&slab->notes[i];
            if(!note->used || note->event.ident!=event->ident || note->event.filter!=event->filter)continue;
            if((event->flags&0x80)!=(note->event.flags&0x80))continue;
            if(!(event->flags&0x80) || event->udata==note->event.udata)return note;
        }
    }
    return 0;
}
/* The caller owns the default queue's event lock. The named state lock also
 * spans the actual backend close so no registration or collection can race
 * between detachment and the corresponding terminal state. */
void xsim_workloop_closed_fd(int fd)
{
    lock();
    xsim_kqueue_closed_fd(fd);
    for(struct loop *loop=loops;loop;loop=loop->next) {
        int changed=0;
        for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next) {
            for(int j=0;j<SLAB_CAPACITY;j++) {
                struct note *note=&slab->notes[j];
                if(!note->used || note->detached || note->event.ident!=(uint64_t)fd ||
                   (note->event.filter!=-1 && note->event.filter!=-2 && note->event.filter!=-13))continue;
                if(note->vanish_requested)note->detached=1;
                else *note=(struct note){0};
                changed=1;
            }
        }
        if(changed && wake_loop(loop))loop->error=5;
    }
    unlock();
}
static unsigned int note_count(struct loop *loop)
{
    unsigned int n=0;
    for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next)
        for(int i=0;i<SLAB_CAPACITY;i++)n+=!!slab->notes[i].used;
    return n;
}
static struct note *empty_note(struct loop *loop)
{
    for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next)
        for(int i=0;i<SLAB_CAPACITY;i++)if(!slab->notes[i].used)return &slab->notes[i];
    if(loop->slab_count>=MAX_NOTE_SLABS)return 0;
    struct note_slab *extra=calloc(1,sizeof(*extra));
    if(!extra)return 0;
    extra->next=loop->first_slab.next;
    loop->first_slab.next=extra;
    ++loop->slab_count;
    return &extra->notes[0];
}
static void fill_error(struct xsim_kevent_qos *event,int error){event->flags|=ERROR;event->data=error;}
static int owner_from_value(uint64_t value,uint32_t *owner)
{
    uint32_t name=(uint32_t)value&~3U;
    if(!name){*owner=0;return 0;}
    /* Darling's IPC namespace uses XNU's default generation low bits. */
    name|=3U;
    int info[16];unsigned int count=10;
    if(thread_info(name,3,info,&count))return 105; /* EOWNERDEAD */
    *owner=name;return 0;
}
#ifdef XSIM_SYNC_IPC_VALIDATION
extern int xsim_workloop_sync_ipc_rpc(uint32_t,int *,uint64_t *);
struct sync_ipc_trace {int branch,validation,backend;uint64_t port_state;const struct xsim_sync_ipc_bind_detail *bind;};
#ifdef XSIM_SYNC_IPC_BACKEND
extern int xsim_workloop_sync_ipc_backend_rpc(uint32_t,uint64_t,uint32_t,uint32_t,uint64_t);
static int sync_backend(unsigned int op,uint64_t id,uint32_t name,uint32_t servicer,uint64_t output)
{
    int result=xsim_workloop_sync_ipc_backend_rpc(op,id,name,servicer,output);
    return result>=0 && result<=105?result:5;
}
long xsim_sys_setpriority(int which,int who,int priority)
{return -sync_backend(7,(uint32_t)priority,(uint32_t)which,(uint32_t)who,0);}
int xsim_workloop_sync_ipc_backend_inspect(uint64_t id,uint64_t *state)
{return sync_backend(6,id,0,0,(uintptr_t)state);}
/* Read-only server answer: this loop's linked donors' actual Linux priority. */
int xsim_workloop_sync_ipc_donation(uint64_t id,struct xsim_sync_ipc_bind_detail *detail)
{return sync_backend(8,id,0,0,(uintptr_t)detail);}
/* The nice a new servicer takes: the request's, lowered to the most urgent
 * linked donor's. A failed query leaves the request's nice; BIND decides. */
static int donated_nice(uint64_t id,int nice)
{
    struct xsim_sync_ipc_bind_detail detail={-1,0,-1,-1,-1,-1,-1,-1};
    if(xsim_workloop_sync_ipc_donation(id,&detail) || detail.check<=0 ||
       detail.donor_priority<1 || detail.donor_priority>40)return nice;
    int donor=20-detail.donor_priority;
    return donor<nice?donor:nice;
}
/* Diagnostic only; see workloop_sync_ipc_refusal.h. Written under state_lock
 * after the answer is decided. Nothing reads it back into an answer. */
struct xsim_sync_ipc_refusal xsim_workloop_sync_ipc_refusal;
/* The refused loop's lineage at the latest branch-8 record, same rules. */
struct xsim_workloop_lineage xsim_workloop_refused_lineage;
static void record_refusal(struct loop *loop,const struct xsim_kevent_qos *event,
                           const struct sync_ipc_trace *trace,int error)
{
    struct xsim_sync_ipc_refusal *r=&xsim_workloop_sync_ipc_refusal;
    uint64_t count=r->count+1;int saved=*__error();
    *r=(struct xsim_sync_ipc_refusal){.magic=XSIM_SYNC_IPC_REFUSAL_MAGIC,.version=XSIM_SYNC_IPC_REFUSAL_VERSION,
        .count=count,.branch=trace->branch,.error=error,
        .gate=xsim_sync_ipc_gate(loop->owner,loop->active,loop->servicer,loop->sched_priority),
        .current=pthread_mach_thread_np(pthread_self()),.loop_id=loop->id,.ident=event->ident,
        .flags=event->flags,.fflags=event->fflags,.xflags=event->xflags,.owner=loop->owner,
        .servicer=loop->servicer,.active=loop->active,.sched_priority=loop->sched_priority,
        .validation=trace->validation,.backend=trace->backend,.port_state=trace->port_state,
        .inspect_error=-1,.servicer_tid=loop->servicer_tid,.base_nice=base_nice,.bind_check=-1};
    if(trace->bind) {
        /* Branch 8: the server's named BIND check; see the header. */
        r->bind_check=trace->bind->check;r->ident=trace->bind->name;
        r->validation=trace->bind->donor_priority;r->bind_donor_tid=(uint32_t)trace->bind->donor_tid;
        r->bind_turnstile=(uint16_t)((trace->bind->ts_priority&0xff)|((trace->bind->base_pri&0xff)<<8));
    }
    if(trace->backend>=0)r->inspect_error=sync_backend(6,loop->id,0,0,(uintptr_t)r->inspect);
    r->pid=__linux_syscall(39,0,0,0,0,0,0);
    r->current_tid=__linux_syscall(186,0,0,0,0,0,0);
    r->current_priority=__linux_syscall(140,0,0,0,0,0,0);
    r->current_policy=__linux_syscall(145,0,0,0,0,0,0);
    if(r->servicer_tid) {
        r->servicer_priority=__linux_syscall(140,0,r->servicer_tid,0,0,0,0);
        r->servicer_policy=__linux_syscall(145,r->servicer_tid,0,0,0,0,0);
    }
    struct {int64_t sec,nsec;} now={0};
    if(!__linux_syscall(228,0,(long)&now,0,0,0,0)){r->realtime_sec=now.sec;r->realtime_nsec=now.nsec;}
    _simple_dprintf(2,"xsim_sync_ipc_refusal count=%llu branch=%d error=%d gate=0x%x loop=0x%llx ident=%llu "
        "flags=0x%x fflags=0x%x xflags=0x%x owner=%u servicer=%u current=%u active=%d sched=%d validation=%d "
        "state=0x%llx backend=%d inspect=%d/%llu/%llu/%llu/%llu tid=%d prio=%d policy=%d servicer_tid=%d "
        "servicer_prio=%d servicer_policy=%d base_nice=%d bind_check=%d donor_tid=%u turnstile=0x%x\n",
        (unsigned long long)count,r->branch,error,r->gate,(unsigned long long)r->loop_id,
        (unsigned long long)r->ident,r->flags,r->fflags,r->xflags,r->owner,r->servicer,r->current,
        r->active,r->sched_priority,r->validation,(unsigned long long)r->port_state,r->backend,
        r->inspect_error,(unsigned long long)r->inspect[0],(unsigned long long)r->inspect[1],
        (unsigned long long)r->inspect[2],(unsigned long long)r->inspect[3],r->current_tid,
        r->current_priority,r->current_policy,r->servicer_tid,r->servicer_priority,r->servicer_policy,base_nice,
        r->bind_check,r->bind_donor_tid,r->bind_turnstile);
    *__error()=saved;
}
#endif
/* The server verifies actual right type and port inheritance state. It
 * returns ENOENT for a missing/ineligible chain, never a false attachment.
 * A live eligible chain remains ENOTSUP until it has a real turnstile backend. */
int xsim_workloop_sync_ipc_validate(uint32_t name,uint64_t *state)
{
    int error=5;
    int code=xsim_workloop_sync_ipc_rpc(name,&error,state);
    /* Transport failures cannot masquerade as a real ENOENT. */
    if(code)return 5;
    if(error==2 || error==3 || error==45)return error;
    return 5; /* includes an unexpected attachment success */
}
static int sync_ipc_change(struct loop *loop,struct xsim_kevent_qos *event,struct sync_ipc_trace *trace)
{
    trace->branch=XSIM_SYNC_IPC_BRANCH_SHAPE;
    struct note *note=find_note(loop,event->ident,WORKLOOP_FILTER);
    if(!note && (event->flags&DELETE))return event->flags&ADD?0:2;
    if(!note && !(event->flags&ADD))return 2;
    if(note && (note->event.fflags&0x8000000fU)!=0x80000000U)return 22;
#ifdef XSIM_SYNC_IPC_BACKEND
    if(note && (event->flags&DELETE)) {
        trace->branch=XSIM_SYNC_IPC_BRANCH_REMOVE;
        int error=trace->backend=sync_backend(2,loop->id,(uint32_t)event->ident,0,0);
        if(error)return error;
        if(note->used && loop->sync_ipc_active)loop->sync_ipc_active--;
        *note=(struct note){0};return 0;
    }
#endif
    if(!(event->flags&DISABLE) || (event->fflags&(UPDATE_QOS|DISCOVER_OWNER)))return 22;
    if(event->ext[1]) {
        if(event->ext[1]&7U)return 14;
        uint64_t value=0,expected=event->ext[3];
        int error=copy_memory(&value,(const void *)(uintptr_t)event->ext[1],8,0);
        if(error)return error;
        event->ext[3]=value;
        if((value&event->ext[2])!=(expected&event->ext[2]))
            return event->fflags&IGNORE_STALE?0:70;
    }
#ifdef XSIM_SYNC_IPC_BACKEND
    if(note){note->event=*event;return 0;}
    uint64_t port_state=0;
    trace->branch=XSIM_SYNC_IPC_BRANCH_VALIDATION;
    int eligibility=trace->validation=xsim_workloop_sync_ipc_validate((uint32_t)event->ident,&port_state);
    trace->port_state=port_state;
    if(eligibility!=45)return eligibility;
    trace->branch=XSIM_SYNC_IPC_BRANCH_GATE;
    /* XNU attaches without consulting a thread (ipc_pset.c:611-668) and
     * inherits through kqwl_owner ?: servicer (kern_event.c:2048-2054).
     * Only a fixed scheduling priority still has no backend. */
    if(loop->sched_priority)return 45;
    trace->branch=XSIM_SYNC_IPC_BRANCH_CAPACITY;
    note=empty_note(loop);if(!note)return 12;
    trace->branch=XSIM_SYNC_IPC_BRANCH_BACKEND;
    uint32_t inheritor=loop->owner?loop->owner:loop->servicer;
    int error=trace->backend=sync_backend(1,loop->id,(uint32_t)event->ident,inheritor,0);
    if(error)return error;
    loop->sync_ipc_registered=1;loop->sync_ipc_active++;if(inheritor)loop->sync_ipc_bound=1;note->used=1;note->event=*event;return 0;
#else
    uint64_t state=0;return xsim_workloop_sync_ipc_validate((uint32_t)event->ident,&state);
#endif
}
#endif
static int workloop_change(struct loop *loop,struct xsim_kevent_qos *event,struct note **blocked)
{
    unsigned int command=event->fflags&0x8000000fU;
#ifdef XSIM_SYNC_IPC_BACKEND
    struct sync_ipc_trace trace={.branch=XSIM_SYNC_IPC_BRANCH_CONTRACT,.validation=-1,.backend=-1};
    if(command==0x80000000U && (event->xflags || event->fflags&~0x800001ffU)) {
        record_refusal(loop,event,&trace,45);return 45;
    }
#endif
    if(event->xflags || event->fflags&~0x800001ffU)return 45;
    if(command==0x80000000U) {
#ifdef XSIM_SYNC_IPC_BACKEND
        int error=sync_ipc_change(loop,event,&trace);
        if(xsim_sync_ipc_fatal(error))record_refusal(loop,event,&trace,error);
        return error;
#elif defined(XSIM_SYNC_IPC_VALIDATION)
        struct sync_ipc_trace unused={0};return sync_ipc_change(loop,event,&unused);
#else
        return 45; /* no real turnstile sync IPC backend */
#endif
    }
    if(command!=REQUEST && command!=SYNC_WAIT && command!=SYNC_WAKE)return 22;
    if(command==REQUEST && event->ident!=loop->id)return 22;
    if(command!=REQUEST && event->ident==loop->id)return 22;
    if((event->fflags&DISCOVER_OWNER) && ((event->flags&DELETE)||!event->ext[1]))return 22;
    if((event->fflags&UPDATE_QOS) && (command!=REQUEST || (event->flags&DELETE)))return 22;
    if(command==SYNC_WAIT && (event->fflags&END_OWNER))return 22;
    if(command!=REQUEST && !(event->flags&(DISABLE|DELETE)))return 22;
    struct note *note=find_note(loop,event->ident,WORKLOOP_FILTER);
    if(!note && !(event->flags&ADD))return 2;
    if(note && (note->event.fflags&1U)!=(event->fflags&1U))return 22;
    int nice=-1;
    if(command==REQUEST && ((event->flags&ADD) && !(event->flags&DELETE))) {
        unsigned long priority=(uint32_t)((event->fflags&UPDATE_QOS)||!note?event->qos:note->event.qos);
        nice=priority_nice(priority);if(nice<0)return 34;
    }
    uint64_t actual=0;
    int error=0;uint32_t new_owner=loop->owner;
    if(event->ext[1]) {
        if(event->ext[1]&7U)return 14;
        error=copy_memory(&actual,(const void *)(uintptr_t)event->ext[1],8,0);
        if(error)return error;
        uint64_t expected=event->ext[3];event->ext[3]=actual;
        if((actual&event->ext[2])!=(expected&event->ext[2]))error=70;
        else if(event->fflags&DISCOVER_OWNER)error=owner_from_value(actual,&new_owner);
    }
    uint32_t current=pthread_mach_thread_np(pthread_self());
    if((event->fflags&END_OWNER) && new_owner==current) {
#ifdef XSIM_SYNC_IPC_BACKEND
        int had_owner=loop->owner!=0;
#endif
        loop->owner=0;
#ifdef XSIM_SYNC_IPC_BACKEND
        if(had_owner && (loop->sync_ipc_active || loop->sync_ipc_bound)) {
            int sync_err=sync_backend(9,loop->id,0,loop->servicer,0);
            if(sync_err) {
                trace.branch=XSIM_SYNC_IPC_BRANCH_BACKEND;
                trace.backend=sync_err;
                if(xsim_sync_ipc_fatal(sync_err))record_refusal(loop,event,&trace,sync_err);
                if(!error)error=sync_err;
            } else {
                loop->sync_ipc_bound=loop->servicer!=0;
            }
        }
#endif
#ifdef XSIM_WORKLOOP_EVENT_WAIT
        wake_loop(loop);
#endif
    }
    if(error)return error==70 && (event->fflags&IGNORE_STALE)?0:error;
    if(!note && (event->flags&DELETE))return 0; /* EV_ADD|EV_DELETE */
#ifdef XSIM_SYNC_IPC_BACKEND
    int created_note=0;
#endif
    if(!note) {
        note=empty_note(loop);if(!note)return 12;
        if(command!=REQUEST && semaphore_create(mach_task_self_,&note->wake,0,0))return 12;
        note->used=1;note->event=*event;
#ifdef XSIM_SYNC_IPC_BACKEND
        created_note=1;
#endif
    }
    if(new_owner==loop->servicer)new_owner=0;
    if((event->fflags&DISCOVER_OWNER) && !(event->fflags&END_OWNER)) {
        uint32_t prev_owner=loop->owner;
#ifdef XSIM_SYNC_IPC_BACKEND
        if(new_owner!=prev_owner && (loop->sync_ipc_active || loop->sync_ipc_bound)) {
            uint32_t next_inheritor=new_owner?new_owner:loop->servicer;
            int sync_err=sync_backend(9,loop->id,0,next_inheritor,0);
            if(sync_err) {
                if(created_note) {
                    if(note->wake)semaphore_destroy(mach_task_self_,note->wake);
                    *note=(struct note){0};
                }
                trace.branch=XSIM_SYNC_IPC_BRANCH_BACKEND;
                trace.backend=sync_err;
                if(xsim_sync_ipc_fatal(sync_err))record_refusal(loop,event,&trace,sync_err);
                return sync_err;
            }
            loop->sync_ipc_bound=next_inheritor!=0;
        }
#endif
        loop->owner=new_owner;
#ifdef XSIM_WORKLOOP_EVENT_WAIT
        if(prev_owner && !new_owner)wake_loop(loop);
#else
        (void)prev_owner;
#endif
    }
    if(event->flags&DELETE) {
        if(note->waiting){note->signalled=1;semaphore_signal(note->wake);note->event.flags|=DELETE;}
        else {if(note->wake)semaphore_destroy(mach_task_self_,note->wake);*note=(struct note){0};}
        if(command==REQUEST)loop->request_pending=0;
#ifdef XSIM_WORKLOOP_EVENT_WAIT
        wake_loop(loop);
#endif
        return 0;
    }
    uint32_t old_commands=note->event.fflags&0xfU;
    int old_qos=note->event.qos;
    note->event=*event;
    if(command==REQUEST) {
        if(!(event->fflags&UPDATE_QOS))note->event.qos=old_qos;
        if(event->flags&DISABLE)loop->request_pending=0;
        else loop->request_pending=1;
    }else {
        note->event.fflags|=old_commands;
        if(command==SYNC_WAKE) {
            /* XNU kern_event.c:2187-2195,2690-2700,2715-2760 accepts
             * repeated touches, retaining SYNC_WAKE until deletion. Owner
             * discovery and debounce above still apply on every touch.
             * A repeated wake must not accumulate semaphore credits. */
            int needs_wake=!note->signalled && note->waiting;
            note->signalled=1;
            if(needs_wake)semaphore_signal(note->wake);
        }else if(!note->signalled) {
            if(note->waiting)return 16;
            note->waiting=1;*blocked=note;
        }
    }
    if(wake_loop(loop)){loop->error=5;return 5;}
    stats_registration(loop,event);return 0;
}
static int ordinary_change(struct loop *loop,struct xsim_kevent_qos *event)
{
    if(event->xflags || event->ext[2] || event->ext[3])return 45;
    if(event->filter==-5) {
        _simple_dprintf(2,"xsim_proc ident=%llu flags=0x%x fflags=0x%x xflags=0x%x ext0=%llu ext1=%llu\n",
            (unsigned long long)event->ident,event->flags,event->fflags,event->xflags,
            (unsigned long long)event->ext[0],(unsigned long long)event->ext[1]);
        /* The server delivers actual fork, exec and process-death events.
         * Exit status/details and legacy child tracking have no backend. */
        if(event->fflags&~0xe0000000U || event->ext[0] || event->ext[1])return 45;
    }
    if(event->filter!=-1 && event->filter!=-2 && event->filter!=-4 && event->filter!=-5 && event->filter!=-6 && event->filter!=-7 && event->filter!=-8 && event->filter!=-9 && event->filter!=-10 && event->filter!=-13)return 45;
    if((event->flags&0x200) && (event->flags&0x181)!=0x181)return 22;
    if(event->flags&DISABLE)event->flags&=~ENABLE;
    struct note *note=find_ordinary(loop,event);
    if(!note && (!(event->flags&ADD) || (event->flags&DELETE)))return 2;
    if(note && !note->detached && event->filter==-8 && (note->event.flags&0x180)==0x180) {
        /* XNU kern_event.c:4211-4216 retains a disabled DISPATCH2 note
         * until its delivered event is acknowledged. Returning success here
         * would let the client free udata while a real callback still owns it. */
        if((event->flags&DELETE) && !(event->flags&ENABLE) && note->disabled) {
            note->deferred=1;return 36; /* EINPROGRESS */
        }
        if(note->deferred && !(event->flags&DELETE)) {
            if(!(event->flags&ENABLE))return 0;
            /* A deferred note's next enable delivers its terminal DELETE
             * event, with no further receive. Remove the actual backend now;
             * the retained identity supplies that acknowledgement below. */
            struct event64 deletion={.ident=event->ident,.filter=event->filter,
                .flags=0x186,.udata=event->udata},receipt={0};
            int result=kevent64(loop->descriptor,&deletion,1,&receipt,1,IMMEDIATE|ERROR_EVENTS,0);
            if(result<0)return *__error();
            if(result && (receipt.flags&ERROR) && receipt.data)return (int)receipt.data;
            note->detached=1;note->disabled=0;
            wake_loop(loop);return 0;
        }
    }
    if(note && note->detached) {
        if(event->flags&DELETE) {
            if(!(event->flags&ENABLE) && note->disabled) {note->deferred=1;return 36;}
            *note=(struct note){0};return 0;
        }
        if(event->flags&DISABLE)note->disabled=1;
        else if(event->flags&ENABLE)note->disabled=0;
        wake_loop(loop);return 0;
    }
    if(!note) {
        /* The linked engine keys live notes by ident/filter. Distinct live
         * udata registrations are unsupported, rather than silently merged. */
        for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next)
            for(int i=0;i<SLAB_CAPACITY;i++)if(slab->notes[i].used && !slab->notes[i].detached &&
                slab->notes[i].event.ident==event->ident && slab->notes[i].event.filter==event->filter)return 45;
        note=empty_note(loop);if(!note)return 12;
    }
    struct event64 change={.ident=event->ident,.filter=event->filter,.flags=event->flags,
        .fflags=event->fflags,.data=event->data,.udata=event->udata,.ext={event->ext[0],event->ext[1]}};
    struct event64 receipt={0};
    int result=kevent64(loop->descriptor,&change,1,&receipt,1,IMMEDIATE|ERROR_EVENTS,0);
    if(result<0)return *__error();
    if(result && (receipt.flags&ERROR) && receipt.data)return (int)receipt.data;
    if(event->flags&DELETE)*note=(struct note){0};
    else {
        int was_used=note->used;uint16_t registered_flags=note->event.flags;
        note->used=1;note->event=*event;
        if(!(event->flags&ADD) && was_used)note->event.flags=registered_flags;
        if(event->flags&0x200)note->vanish_requested=1;
        if(event->flags&DISABLE)note->disabled=1;
        else if(event->flags&ENABLE)note->disabled=0;
    }
    stats_registration(loop,event);wake_loop(loop);return 0;
}
static int collect(struct loop *loop,struct xsim_kevent_qos *output,int capacity,
                   uint64_t address,uint64_t *residual)
{
    int count=0;
    for(struct note_slab *slab=&loop->first_slab;slab && count<capacity;slab=slab->next)
        for(int i=0;i<SLAB_CAPACITY && count<capacity;i++) {
            struct note *note=&slab->notes[i];
        if(!note->used || !note->detached || note->disabled)continue;
        struct xsim_kevent_qos terminal={.ident=note->event.ident,.filter=note->event.filter,
            .flags=0x190|(note->deferred?DELETE:0x200),.udata=note->event.udata,.qos=note->event.qos};
        output[count++]=terminal;
        if(note->deferred)*note=(struct note){0};
        else {note->deferred=1;note->disabled=1;}
    }
    while(count<capacity) {
        struct event64 event={0};
        data_address=address;data_length=*residual;
        data_message_qos=data_auxiliary_length=0;
        atomic_store_explicit(&data_thread,pthread_self(),memory_order_release);
        int result=kevent64(loop->descriptor,0,0,&event,1,IMMEDIATE,0);
        atomic_store_explicit(&data_thread,0,memory_order_release);
        if(result<0)return -*__error();
        if(!result)break;
        struct xsim_kevent_qos identity={.ident=event.ident,.filter=event.filter,.flags=event.flags,.udata=event.udata};
        struct note *note=find_ordinary(loop,&identity);
        if(!note)return -2;
        struct xsim_kevent_qos delivered=note->event;
        delivered.flags=event.flags;delivered.fflags=event.fflags;delivered.data=event.data;
        delivered.udata=event.udata;delivered.ext[0]=event.ext[0];delivered.ext[1]=event.ext[1];
        delivered.ext[2]=data_message_qos;delivered.ext[3]=data_auxiliary_length;
        /* Genuine XNU receives into the supplied arena only for automatic
         * MACH_RCV_MSG notes. TOO_LARGE leaves the real message queued and
         * reports its required size instead of consuming arena bytes. */
        if(event.filter==-8 && (note->event.fflags&2U) && !note->event.ext[1] &&
           event.fflags!=0x10004004U) {
            if(data_auxiliary_length>UINT64_MAX-event.ext[1])return -5;
            uint64_t length=event.ext[1]+data_auxiliary_length;
            if(length>*residual || (length && event.ext[0]!=address))return -5;
            *residual-=length;address+=length;
        }
        loop->deliveries++;
        if(event.fflags==0x10004004U)loop->too_large[stats_class(note->event.flags)]++;
        output[count++]=delivered;
        if(event.flags&0x100)note->disabled=1;
        if(event.filter==-8 && (event.flags&0x190)==0x190)note->deferred=1;
        if((event.flags&0x10) && (event.flags&0x180)!=0x180)*note=(struct note){0};
        /* Level-triggered descriptors remain ready until the recipient
         * consumes them. Deliver one such event per callback/poll rather
         * than repeatedly report the same unread readiness in this drain. */
        if(event.filter!=-8)break;
        /* An overlarge message remains ready. Return its genuine notification
         * once rather than duplicating it repeatedly in a single drain. */
        if(event.filter==-8 && event.fflags==0x10004004U)break;
    }
    return count;
}
/* This bridge lives in the pinned Darling pthread implementation. Never
 * guess the pthread bitfield layout or write a fake workloop TSD pointer. */
typedef int (*outside_qos_fn)(int);
static outside_qos_fn resolve_outside_qos(void)
{
    uintptr_t s=atomic_load_explicit(&cached_outside_qos_state,memory_order_acquire);
    if(s==0) {
        void *fn=dlsym((void *)(intptr_t)-2,"xsim_pthread_workloop_outside_qos");
        s=fn ? (uintptr_t)fn : (uintptr_t)1;
        atomic_store_explicit(&cached_outside_qos_state,s,memory_order_release);
    }
    return s==(uintptr_t)1 ? (outside_qos_fn)0 : (outside_qos_fn)s;
}
struct scheduler_scope {int policy,priority,nice,policy_changed,nice_changed;};
static int scheduler_error(int result){return result==-38?78:result==-95?45:-result;}
static int scheduler_matches(int policy,int priority)
{
    struct {int priority;} observed={0};
    int result=__linux_syscall(145,0,0,0,0,0,0);
    if(result!=policy)return result<0?scheduler_error(result):5;
    result=__linux_syscall(143,0,(long)&observed,0,0,0,0);
    if(result<0)return scheduler_error(result);
    return observed.priority==priority?0:5;
}
static int timeshare_nice(int priority)
{
    int nice=base_nice+(31-priority);
    if(nice<-20)return -20;
    if(nice>19)return 19;
    return nice;
}
static int apply_schedule(int policy,int priority,struct scheduler_scope *scope,int *asked_nice,int *nice_result)
{
    struct {int priority;} before={0};
    int result=__linux_syscall(145,0,0,0,0,0,0);
    if(result<0)return scheduler_error(result);
    scope->policy=result;
    result=__linux_syscall(143,0,(long)&before,0,0,0,0);
    if(result<0)return scheduler_error(result);
    scope->priority=before.priority;
    if(policy==2 || policy==4) {
        int linux_policy=policy==4?1:2;
        struct {int priority;} parameter={priority};
        result=__linux_syscall(144,0,linux_policy,(long)&parameter,0,0,0);
        if(result<0)return scheduler_error(result);
        scope->policy_changed=1;
        return scheduler_matches(linux_policy,priority);
    }
    if(policy!=1)return 22;
    if(scope->policy!=0) {
        struct {int priority;} zero={0};
        result=__linux_syscall(144,0,0,(long)&zero,0,0,0);
        if(result<0)return scheduler_error(result);
        scope->policy_changed=1;
        int matched=scheduler_matches(0,0);
        if(matched)return matched;
    }
    if(priority>0) {
        int current_nice=__linux_syscall(140,0,0,0,0,0,0);
        if(current_nice<0)return scheduler_error(current_nice);
        scope->nice=20-current_nice;
        int target=timeshare_nice(priority);
        result=__linux_syscall(141,0,0,target,0,0,0);
        if(asked_nice)*asked_nice=target;
        if(nice_result)*nice_result=result;
        int nice_error=xsim_workloop_nice_error(result);
        if(nice_error)return nice_error;
        if(!result && target!=scope->nice)scope->nice_changed=1;
    }
    return 0;
}
static int restore_schedule(struct scheduler_scope *scope)
{
    if(scope->policy_changed) {
        struct {int priority;} parameter={scope->priority};
        int result=__linux_syscall(144,0,scope->policy,(long)&parameter,0,0,0);
        if(result<0)return scheduler_error(result);
        int matched=scheduler_matches(scope->policy,scope->priority);
        if(matched)return matched;
    }
    if(scope->nice_changed) {
        int result=__linux_syscall(141,0,0,scope->nice,0,0,0);
        int nice_error=xsim_workloop_nice_error(result);
        if(nice_error)return nice_error;
    }
    return 0;
}
struct schedule_check {int policy,priority,error;};
static void *check_schedule(void *context)
{
    struct schedule_check *check=context;
    struct scheduler_scope scope={0};
    check->error=apply_schedule(check->policy,check->priority,&scope,0,0);
    if(check->error)return 0;
    int restored=restore_schedule(&scope);
    if(restored){check->error=restored;return 0;}
    if(check->priority) {
        outside_qos_fn outside=(outside_qos_fn)dlsym((void *)(intptr_t)-2,"xsim_pthread_workloop_outside_qos");
        if(!outside){check->error=45;return 0;}
        int old=outside(1);
        if(old<0){check->error=45;return 0;}
        if(outside(old)<0)check->error=5;
    }
    return 0;
}
static int preflight_schedule(int policy,int priority)
{
    int cacheable=(policy>=0 && policy<5 && priority>=0 && priority<64);
    if(cacheable) {
        xsim_local_lock(&preflight_lock);
        int seen=(preflight_ok[policy]&(1ULL<<priority))!=0;
        xsim_local_unlock(&preflight_lock);
        if(seen) {
            if(priority && !dlsym((void *)(intptr_t)-2,"xsim_pthread_workloop_outside_qos"))return 45;
            return 0;
        }
    }
    struct schedule_check check={.policy=policy,.priority=priority};pthread_t thread;
    int result=xsim_workqueue_pthread_create(&thread,check_schedule,&check);
    if(result)return result;
    result=pthread_join(thread,0);
    int error=result?result:check.error;
    if(!error && cacheable) {
        xsim_local_lock(&preflight_lock);
        preflight_ok[policy]|=(1ULL<<priority);
        xsim_local_unlock(&preflight_lock);
    }
    return error;
}
/* A parked worker refuses a job it cannot start the way a new worker would.
 * Nothing has changed yet; its manager retires it and starts one. */
static void *decline(struct callback_job *job)
{
    job->declined=1;
    if(xsim_handoff_post(&job->started))__builtin_trap();
    return 0;
}
static void *deliver(void *context)
{
    struct callback_job *job=context;
    job->start_nice=20-__linux_syscall(140,0,0,0,0,0,0);
    /* A new worker starts at its manager's nice. A parked one that a
     * background job left higher keeps a fixed-priority loop's nice and
     * cannot lower its own without CAP_SYS_NICE. */
    if(job->reused && job->start_nice!=job->fresh_nice && job->loop->sched_priority)return decline(job);
    outside_qos_fn outside=0;int previous_outside=0;struct scheduler_scope scope={0};
    if(job->loop->sched_priority) {
        outside=resolve_outside_qos();
        if(!outside)job->error=45;
        else {
            previous_outside=outside(1);
            int policy=job->loop->sched_policy?job->loop->sched_policy:2;
            job->error=previous_outside<0?45:apply_schedule(policy,job->loop->sched_priority,&scope,&job->target_nice,&job->nice_result);
        }
    } else {
        int nice=job->nice;
#ifdef XSIM_SYNC_IPC_BACKEND
        /* XNU services a pushed workloop request at the waiting donor's
         * priority and the bound servicer inherits that push
         * (pthread_workqueue.c:3312-3318,4331-4336; kern_event.c:2036-2054,
         * 5662-5668). Do not raise this servicer's nice above a linked
         * donor's; BIND below still checks the actual result. */
        lock();
        if(job->loop->sync_ipc_active)nice=donated_nice(job->loop->id,nice);
#endif
        /* Raising nice always succeeds, so a parked worker away from its
         * manager's nice reaches the same nice and answer as a new worker
         * only when this nice is at or above both. */
        if(job->reused && job->start_nice!=job->fresh_nice && (nice<job->start_nice || nice<job->fresh_nice)) {
#ifdef XSIM_SYNC_IPC_BACKEND
            unlock();
#endif
            return decline(job);
        }
        int result=__linux_syscall(141,0,0,nice,0,0,0);
        job->target_nice=nice;job->nice_result=result;
        /* A refused nice lowering keeps the inherited nice; see header. */
        job->error=xsim_workloop_nice_error(result);
#ifdef XSIM_SYNC_IPC_BACKEND
        unlock();
#endif
    }
    lock();
    {
        struct xsim_workloop_lineage *l=&job->loop->lineage;
        l->worker_tid=__linux_syscall(186,0,0,0,0,0,0);l->worker_start_nice=job->start_nice;
        l->worker_asked_nice=job->target_nice;l->worker_setpriority=job->nice_result;
        l->worker_nice=20-__linux_syscall(140,0,0,0,0,0,0);++l->workers;
    }
    unlock();
    if(xsim_handoff_post(&job->started))__builtin_trap();
    if(job->error)goto done;
    /* Match pinned pthread.c:2397-2405 for real outside-QoS workers. */
    unsigned long priority=outside?_pthread_qos_class_encode(0x15,0,0x04000000):job->priority;
    _pthread_setspecific_static(4,(const void *)(uintptr_t)priority);
    lock();job->loop->servicer=pthread_mach_thread_np(pthread_self());
#ifdef XSIM_SYNC_IPC_BACKEND
    job->loop->servicer_tid=__linux_syscall(186,0,0,0,0,0,0);
    if(job->loop->sync_ipc_active) {
        struct xsim_sync_ipc_bind_detail detail={-1,0,-1,-1,-1,-1,-1,-1};
        job->error=sync_backend(3,job->loop->id,0,job->loop->servicer,(uintptr_t)&detail);
        if(!job->error)job->loop->sync_ipc_bound=1;
        else {
            struct sync_ipc_trace trace={.branch=XSIM_SYNC_IPC_BRANCH_BIND,.validation=-1,.backend=job->error,.bind=&detail,
                .port_state=(uint32_t)job->nice_result};
            /* Branch 8 carries the request's nice and the nice asked of Linux. */
            struct xsim_kevent_qos none={.filter=WORKLOOP_FILTER,.flags=(uint16_t)(job->nice+20),
                .xflags=(uint32_t)(job->target_nice+20)};
            record_refusal(job->loop,&none,&trace,job->error);
            xsim_workloop_refused_lineage=job->loop->lineage;
        }
    }
#endif
    unlock();if(job->error)goto done;
    void *events=job->events;int count=job->count;uint64_t id=job->loop->id;
    int callback_pid=__linux_syscall(39,0,0,0,0,0,0);
    int throttle=job->loop->cpu_percent>0 && job->loop->cpu_percent<100 && job->loop->cpu_refill_ms>0;
    uint64_t cpu_before=0,wall_before=0,budget_ns=0,refill_ns=0;
    if(throttle) {
        refill_ns=(uint64_t)job->loop->cpu_refill_ms*1000000ULL;
        budget_ns=(refill_ns*(uint64_t)job->loop->cpu_percent)/100ULL;
        if(!budget_ns)budget_ns=1;
        if(thread_cputime_ns(&cpu_before))throttle=0;
        else {
            wall_before=monotonic_ns();
            lock();
            if(!job->loop->cpu_last_ns)job->loop->cpu_tokens_ns=(int64_t)budget_ns;
            else {
                uint64_t idle_ns=wall_before>job->loop->cpu_last_ns?wall_before-job->loop->cpu_last_ns:0;
                uint64_t earned=idle_ns>=refill_ns?budget_ns:(idle_ns*(uint64_t)job->loop->cpu_percent)/100ULL;
                int64_t refilled=job->loop->cpu_tokens_ns+(int64_t)earned;
                job->loop->cpu_tokens_ns=refilled>(int64_t)budget_ns?(int64_t)budget_ns:refilled;
            }
            job->loop->cpu_last_ns=wall_before;
            unlock();
        }
    }
    callback(&id,&events,&count);
    if(__linux_syscall(39,0,0,0,0,0,0)!=callback_pid) {
        /* fork from inside the callback leaves only this real thread. The
         * child hook discarded the loop and its manager; never dereference
         * job (on that vanished manager's stack) or loop in this branch. */
        int error=restore_schedule(&scope);
        if(outside && previous_outside>=0 && outside(previous_outside)<0 && !error)error=5;
        if(error) {
            _simple_dprintf(2,"xsim workloop fork-child restoration error=%d\n",error);
            __linux_syscall(231,125,0,0,0,0,0);__builtin_trap();
        }
        return 0;
    }
    int64_t cpu_tokens=0;int cpu_stopping=0;
    if(throttle) {
        uint64_t cpu_after=0;
        if(!thread_cputime_ns(&cpu_after)) {
            uint64_t wall_after=monotonic_ns();
            uint64_t cpu_used=cpu_after>cpu_before?cpu_after-cpu_before:0;
            uint64_t wall_elapsed=wall_after>wall_before?wall_after-wall_before:0;
            uint64_t earned_during=wall_elapsed>=refill_ns?budget_ns:(wall_elapsed*(uint64_t)job->loop->cpu_percent)/100ULL;
            lock();
            cpu_tokens=job->loop->cpu_tokens_ns+(int64_t)earned_during-(int64_t)cpu_used;
            if(cpu_tokens>(int64_t)budget_ns)cpu_tokens=(int64_t)budget_ns;
            job->loop->cpu_tokens_ns=cpu_tokens;
            job->loop->cpu_last_ns=wall_after;
            cpu_stopping=job->loop->stopping;
            unlock();
        } else throttle=0;
    }
    if(id!=job->loop->id || count<0 || count>EVENTS || (count && !events)){job->error=22;goto done;}
    if(count) {
        struct xsim_kevent_qos receipts[EVENTS];
        long result=xsim_sys_kevent_id(id,events,count,receipts,EVENTS,0,0,WORKLOOP|IMMEDIATE|ERROR_EVENTS);
        if(result<0)job->error=(int)-result;
        else if(result) {
            /* ESTALE and other change receipts belong to the registered
             * callback, which owns its actual retry/state transition. Do
             * not terminate the manager merely because a comparison raced. */
            lock();
            if(result>EVENTS-job->loop->count)job->error=12;
            else {
                for(int i=0;i<result;i++)job->loop->pending[job->loop->count++]=receipts[i];
                if(wake_loop(job->loop))job->error=5;
            }
            unlock();
        }
    }
    if(throttle && !job->error && cpu_tokens<0 && !cpu_stopping) {
        uint64_t deficit=(uint64_t)(-cpu_tokens);
        uint64_t sleep_ns=(deficit<=UINT64_MAX/100ULL)?(deficit*100ULL)/(uint64_t)job->loop->cpu_percent:refill_ns;
        if(sleep_ns) {
            uint64_t sleep_start=monotonic_ns();
            struct timespec req={(long)(sleep_ns/1000000000ULL),(long)(sleep_ns%1000000000ULL)},rem={0};
            for(;;) {
                int sr=__linux_syscall(35,(long)&req,(long)&rem,0,0,0,0);
                if(sr==0 || sr!=-4)break;
                lock();cpu_stopping=job->loop->stopping;unlock();
                if(cpu_stopping)break;
                req=rem;
            }
            uint64_t settled=monotonic_ns();
            uint64_t slept=settled>sleep_start?settled-sleep_start:0;
            uint64_t repaid=slept>=sleep_ns?deficit:(slept*(uint64_t)job->loop->cpu_percent)/100ULL;
            lock();
            int64_t updated=job->loop->cpu_tokens_ns+(int64_t)repaid;
            if(updated>(int64_t)budget_ns)updated=(int64_t)budget_ns;
            job->loop->cpu_tokens_ns=updated;
            job->loop->cpu_last_ns=settled;
            unlock();
        }
    }
done:
#ifdef XSIM_SYNC_IPC_BACKEND
    lock();
    if(job->loop->sync_ipc_bound && job->loop->servicer==pthread_mach_thread_np(pthread_self())) {
        if(!job->loop->owner) {
            int unbind=sync_backend(4,job->loop->id,0,0,0);
            job->loop->sync_ipc_bound=0;
            if(!job->error)job->error=unbind;
        }
    }
    /* An unbound servicer must not be named by a later attach. */
    if(job->loop->servicer==pthread_mach_thread_np(pthread_self())) {
        job->loop->servicer=0;job->loop->servicer_tid=0;
    }
    unlock();
#endif
    {
        int restored=restore_schedule(&scope);
        if(!job->error)job->error=restored;
        if(outside && previous_outside>=0 && outside(previous_outside)<0 && !job->error)job->error=5;
    }
    return 0;
}
static void release_locked(struct loop *loop){if(!loop->references)__builtin_trap();--loop->references;}
static void free_loop(struct loop *loop)
{
    stats_dump(loop,1);
#ifdef XSIM_SYNC_IPC_BACKEND
    if(loop->sync_ipc_registered && sync_backend(5,loop->id,0,0,0))__builtin_trap();
#endif
    for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next)
        for(int i=0;i<SLAB_CAPACITY;i++)if(slab->notes[i].wake)semaphore_destroy(mach_task_self_,slab->notes[i].wake);
    free_extra_slabs(loop);
    close(loop->descriptor);
#ifdef XSIM_WORKLOOP_EVENT_WAIT
    xsim_event_wait_close(&loop->event_wait);
#else
    semaphore_destroy(mach_task_self_,loop->wake);
#endif
    free(loop);
}
/* A terminal backend failure remains observable while a control retain or
 * a real user is outstanding. Once all are gone, no manager can service notes;
 * close that failed backend and remove its ID rather than leave a refs0 entry. */
static void retire_terminal_locked(struct loop *loop)
{
    if(!loop->error || loop->stopping || loop->references || loop->ctl_retained)return;
    unlink_loop_locked(loop);
    free_loop(loop);
}
static void release_user_locked(struct loop *loop)
{release_locked(loop);retire_terminal_locked(loop);}
static uint64_t monotonic_ns(void)
{
    struct {int64_t sec,nsec;} now={0};
    if(__linux_syscall(228,1,(long)&now,0,0,0,0))__builtin_trap();
    return (uint64_t)now.sec*1000000000ULL+(uint64_t)now.nsec;
}
static int thread_cputime_ns(uint64_t *out)
{
    struct {int64_t sec,nsec;} now={0};
    int result=__linux_syscall(228,3,(long)&now,0,0,0,0);
    if(result<0)return -result;
    *out=(uint64_t)now.sec*1000000000ULL+(uint64_t)now.nsec;
    return 0;
}
/* Every job after the first starts with the signal mask this thread was
 * created with, as a new worker inherits it from the manager. XNU resets a
 * returning workqueue thread's mask too (pthread_workqueue.c:3620-3628). */
static void *worker(void *context)
{
    struct servicer *s=context;
    int pid=__linux_syscall(39,0,0,0,0,0,0);uint64_t mask=0;
    if(__linux_syscall(14,0,0,(long)&mask,8,0,0))__builtin_trap();
    for(;;) {
        if(xsim_handoff_wait(&s->work))__builtin_trap();
        struct callback_job *job=s->job;
        if(!job)return 0;
        deliver(job);
        /* A fork inside the callback leaves only this thread in the child.
         * It returns as before, touching neither its manager nor the job. */
        if(__linux_syscall(39,0,0,0,0,0,0)!=pid)return 0;
        if(__linux_syscall(14,2,(long)&mask,0,8,0,0))__builtin_trap();
        if(xsim_handoff_post(&s->done))__builtin_trap();
    }
}
static void retire_worker(struct servicer *s)
{
    if(!s->worker_live)return;
    s->job=0;
    if(xsim_handoff_post(&s->work) || pthread_join(s->worker,0))__builtin_trap();
    s->worker_live=0;
}
/* Returns after the callback has returned, as the former per-job create and
 * join did. The job stays on this manager's stack throughout. */
static int run_job(struct servicer *s,struct callback_job *job)
{
    for(;;) {
        job->reused=s->worker_live;
        if(!s->worker_live) {
            if(!s->work.initialized && xsim_handoff_init(&s->work))return 12;
            if(!s->done.initialized && xsim_handoff_init(&s->done))return 12;
            int result=xsim_workqueue_pthread_create(&s->worker,worker,s);
            if(result)return result;
            s->worker_live=1;
        }
        job->fresh_nice=s->nice;job->declined=0;s->job=job;
        if(xsim_handoff_post(&s->work))__builtin_trap();
        if(xsim_handoff_timed(&job->started,0,0))job->error=5;
        if(xsim_handoff_wait(&s->done))__builtin_trap();
        if(!job->declined)break;
        retire_worker(s);
    }
    s->idle_since=monotonic_ns();
    return 0;
}
static void free_servicer(struct servicer *s)
{
    retire_worker(s);
    if(s->work.initialized)xsim_handoff_destroy(&s->work);
    if(s->done.initialized)xsim_handoff_destroy(&s->done);
    if(s->assign.initialized)xsim_handoff_destroy(&s->assign);
    free(s);
}
/* After its loop was retired idle, a manager and its parked worker wait one
 * idle window for create_manager_locked() to assign the next new loop. */
static struct loop *park(struct servicer *s)
{
    if(!s->assign.initialized && xsim_handoff_init(&s->assign))return 0;
    lock();
    if(idle_servicer_count>=IDLE_MANAGERS){unlock();return 0;}
    s->loop=0;s->next=idle_servicers;idle_servicers=s;++idle_servicer_count;
    unlock();
    uint64_t start=monotonic_ns();
    for(;;) {
        uint64_t elapsed=monotonic_ns()-start;
        int waited=49; /* KERN_OPERATION_TIMED_OUT */
        if(elapsed<IDLE_WINDOW_NS) {
            uint64_t left=IDLE_WINDOW_NS-elapsed;
            waited=xsim_handoff_timed(&s->assign,(left/1000000000ULL)|((left%1000000000ULL)<<32),1);
        }
        lock();
        if(s->loop) {
            /* The assigner unlinked this manager and signalled under the
             * lock now held, so an unconsumed signal is already posted. */
            struct loop *loop=s->loop;
            loop->lineage.manager_tid=__linux_syscall(186,0,0,0,0,0,0);
            loop->lineage.manager_nice=s->nice;
            unlock();
            if(waited && xsim_handoff_wait(&s->assign))__builtin_trap();
            return loop;
        }
        if(waited && waited!=14) {
            for(struct servicer **p=&idle_servicers;*p;p=&(*p)->next)
                if(*p==s){*p=s->next;--idle_servicer_count;break;}
            unlock();return 0;
        }
        unlock();
    }
}
static void *manager(void *context)
{
    struct servicer *self=context;
    struct loop *loop=self->loop;
#ifdef XSIM_WORKLOOP_EVENT_WAIT
    int retained_readiness=0;
#endif
    lock();
    loop->lineage.manager_tid=__linux_syscall(186,0,0,0,0,0,0);
    loop->lineage.manager_nice=self->nice=20-__linux_syscall(140,0,0,0,0,0,0);
    unlock();
    for(;;) {
        /* Poll interval bounds syscall-to-worker wake latency even if a
         * registration's readiness arises after the semaphore wake. */
        #ifdef XSIM_WORKLOOP_EVENT_WAIT
        int wait=xsim_event_wait(&loop->event_wait,1000);
#else
        int wait=semaphore_timedwait(loop->wake,((uint64_t)20000000)<<32);
#endif
        if(wait && wait!=49){lock();loop->error=5;unlock();break;}
        if(self->worker_live && monotonic_ns()-self->idle_since>=IDLE_WINDOW_NS)retire_worker(self);
        lock();
        stats_dump(loop,0);
        if(loop->stopping){stats_dump(loop,1);unlock();break;}
        if(!note_count(loop) && !loop->count && !loop->owner && loop->references==1) {
            unlink_loop_locked(loop);
            release_locked(loop);free_loop(loop);unlock();
            loop=park(self);
#ifdef XSIM_WORKLOOP_EVENT_WAIT
            retained_readiness=0;
#endif
            if(!loop){free_servicer(self);return 0;}
            continue;
        }
        struct callback_job job={.loop=loop};
        /* An actual external owner consumes its own queue. Leave readiness
         * in the engine until ownership ends; never retain pointers into a
         * manager's temporary Mach receive arena across owner lifetimes. */
        if(loop->owner){unlock();continue;}
#ifdef XSIM_WORKLOOP_EVENT_WAIT
        if(wait==49 && retained_readiness){unlock();continue;}
        retained_readiness=0;
#endif
        for(int i=0;i<loop->count;i++)job.events[job.count++]=loop->pending[i];
        loop->count=0;
        if(job.count)job.priority=(uint32_t)job.events[0].qos;
        if(!loop->owner && loop->request_pending && job.count<EVENTS) {
            struct note *request=find_note(loop,loop->id,WORKLOOP_FILTER);
            if(request) {
                job.events[job.count++]=request->event;
                loop->request_pending=0;
                job.priority=(uint32_t)request->event.qos;
            }
        }
        uint64_t residual=sizeof(job.data);
        int count=collect(loop,job.events+job.count,EVENTS-job.count,(uintptr_t)job.data,&residual);
        if(count<0){loop->error=-count;unlock();break;}
        if(!job.priority && count)job.priority=(uint32_t)job.events[job.count].qos;
        job.count+=count;
        if(!job.count){
            unlock();continue;}
#ifdef XSIM_WORKLOOP_EVENT_WAIT
        if(wait==49)for(int i=0;i<job.count;i++) {
            unsigned long count_unannounced=atomic_fetch_add(&unannounced_work,1)+1;
            if(unannounced_log_enabled()) {
                struct note *n=find_ordinary(loop,&job.events[i]);
                _simple_dprintf(2,"xsim_workloop_unannounced_work count=%lu loop=%llu filter=%d ident=%llu flags=0x%x last_flags=0x%x age_ns=%llu\n",
                    count_unannounced,(unsigned long long)loop->id,
                    job.events[i].filter,(unsigned long long)job.events[i].ident,job.events[i].flags,
                    n?n->last_flags:0,(unsigned long long)(n && n->changed_ns?monotonic_ns()-n->changed_ns:0));
            }
        }
        /* A full batch can leave already-announced notifications queued. */
        if(job.count==EVENTS && wake_loop(loop)){loop->error=5;unlock();break;}
#endif
        if(!job.priority)job.priority=_pthread_qos_class_encode(0x15,0,0);
        job.nice=priority_nice(job.priority);
        if(job.nice<0){loop->error=34;unlock();break;}
        #ifdef XSIM_WORKLOOP_EVENT_WAIT
        for(int i=0;i<job.count;i++)
            if(job.events[i].filter!=WORKLOOP_FILTER && (job.events[i].filter!=-8 || job.events[i].fflags==0x10004004U))retained_readiness=1;
#endif
        loop->active=1;unlock();
        if(xsim_handoff_init(&job.started)){lock();loop->error=12;loop->active=0;unlock();break;}
        int result=run_job(self,&job);
        xsim_handoff_destroy(&job.started);
        lock();loop->active=0;loop->servicer=0;++loop->callbacks;
#ifdef XSIM_SYNC_IPC_BACKEND
        loop->servicer_tid=0;
#endif
        if(result||job.error)loop->error=result?result:job.error;
        int error=loop->error;unlock();if(error)break;
    }
    lock();
    if(loop->error)for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next)
        for(int i=0;i<SLAB_CAPACITY;i++)if(slab->notes[i].waiting)semaphore_signal(slab->notes[i].wake);
    release_user_locked(loop);unlock();
    /* Stopped or failed loops end their manager as before. A worker that
     * returned an error is never handed another job. */
    free_servicer(self);return 0;
}
/* XNU creates workqueue threads at the task's priority, never the caller's
 * (osfmk/kern/thread.c:1712 passes -1 to :1505-1513 via
 * bsd/pthread/pthread_workqueue.c:1067-1105), and resets each from the thread
 * request it binds to (pthread_workqueue.c:4629,697-822). A Linux thread starts
 * at its creator's nice and cannot lower it without CAP_SYS_NICE. So every
 * manager, and through it every worker, is created by one thread held at
 * base_nice since setup, not by the thread that first names the loop. */
struct creator_start {xsim_handoff ready;int nice,error;};
static void *creator(void *context)
{
    struct creator_start *start=context;
    int result=__linux_syscall(141,0,0,start->nice,0,0,0);
    start->error=result<0?-result:0;
    int error=start->error;
    if(xsim_handoff_post(&start->ready))__builtin_trap();
    if(error)return 0;
    for(;;) {
        int waited=xsim_handoff_wait(&creator_request);
        if(waited==14)continue; /* KERN_ABORTED */
        if(waited)__builtin_trap();
        /* The requester holds state_lock and waits on creator_done. */
        struct servicer *s=creator_servicer;struct loop *loop=s->loop;
        loop->lineage.creator_tid=s->creator_tid=__linux_syscall(186,0,0,0,0,0,0);
        loop->lineage.creator_nice=s->creator_nice=20-__linux_syscall(140,0,0,0,0,0,0);
        pthread_t thread;creator_result=xsim_workqueue_pthread_create(&thread,manager,s);
        if(!creator_result)pthread_detach(thread);
        if(xsim_handoff_post(&creator_done))__builtin_trap();
    }
}
static int start_creator_locked(int nice)
{
    struct creator_start start={.nice=nice};pthread_t thread;
    if(xsim_handoff_init(&creator_request))return 12;
    int result=xsim_handoff_init(&creator_done)?12:0;
    if(!result && xsim_handoff_init(&start.ready))result=12;
    if(!result)result=xsim_workqueue_pthread_create(&thread,creator,&start);
    if(!result) {
        pthread_detach(thread);
        if(xsim_handoff_timed(&start.ready,0,0))__builtin_trap();
        result=start.error;
    }
    if(start.ready.initialized)xsim_handoff_destroy(&start.ready);
    if(result) {
        xsim_handoff_destroy(&creator_request);
        if(creator_done.initialized)xsim_handoff_destroy(&creator_done);
        creator_request=(xsim_handoff){0};creator_done=(xsim_handoff){0};return result;
    }
    creator_running=1;return 0;
}
static int create_manager_locked(struct loop *loop)
{
    struct servicer *s=idle_servicers;
    if(s) {
        /* An idle manager has its creator's nice and lineage. */
        idle_servicers=s->next;--idle_servicer_count;s->next=0;s->loop=loop;
        loop->lineage.creator_tid=s->creator_tid;loop->lineage.creator_nice=s->creator_nice;
        if(xsim_handoff_post(&s->assign))__builtin_trap();
        return 0;
    }
    s=calloc(1,sizeof(*s));if(!s)return 12;
    s->loop=loop;
    if(!creator_running) {
        /* A fork child has no creator: its manager starts at the requester's
         * nice, and a worker that cannot reach a donor's nice is refused. */
        loop->lineage.creator_tid=s->creator_tid=loop->lineage.requester_tid;
        loop->lineage.creator_nice=s->creator_nice=loop->lineage.requester_nice;
        pthread_t thread;int result=xsim_workqueue_pthread_create(&thread,manager,s);
        if(!result)pthread_detach(thread);
        else free(s);
        return result;
    }
    creator_servicer=s;
    if(xsim_handoff_post(&creator_request)){free(s);return 5;}
    for(;;) {
        int waited=xsim_handoff_wait(&creator_done);
        if(!waited)break;
        if(waited!=14)__builtin_trap(); /* the creator may still use loop */
    }
    if(creator_result)free(s);
    return creator_result;
}
static struct loop *allocate_loop_locked(uint64_t id,int retained,int policy,int priority,int percent,int refill,int *error)
{
    struct loop *loop=calloc(1,sizeof(*loop));if(!loop){*error=12;return 0;}
    loop->id=id;loop->slab_count=1;loop->descriptor=kqueue();
    if(loop->descriptor<0){int allocation_error=*__error();free(loop);*error=allocation_error;return 0;}
    #ifdef XSIM_WORKLOOP_EVENT_WAIT
    if(xsim_event_wait_init(&loop->event_wait,loop->descriptor)){close(loop->descriptor);free(loop);*error=12;return 0;}
#else
    if(semaphore_create(mach_task_self_,&loop->wake,0,0)){close(loop->descriptor);free(loop);*error=12;return 0;}
#endif
    loop->next=loops;loops=loop;loop->references=1+(retained?1:0);loop->ctl_retained=retained;loop->sched_priority=priority;
    loop->sched_policy=policy;loop->cpu_percent=percent;loop->cpu_refill_ms=refill;
    loop->lineage.id=id;loop->lineage.requester_tid=__linux_syscall(186,0,0,0,0,0,0);
    loop->lineage.requester_nice=20-__linux_syscall(140,0,0,0,0,0,0);
    int result=create_manager_locked(loop);
    if(result){unlink_loop_locked(loop);close(loop->descriptor);
#ifdef XSIM_WORKLOOP_EVENT_WAIT
    xsim_event_wait_close(&loop->event_wait);
#else
    semaphore_destroy(mach_task_self_,loop->wake);
#endif
    free(loop);*error=result;return 0;}
    *error=0;return loop;
}
int xsim_workloop_setup(xsim_workloop_callback function,int inherited_nice)
{
    if(!function || inherited_nice<-20 || inherited_nice>19)return 22;
    int error=register_fork_handlers();if(error)return error;
    lock();if(callback){unlock();return 16;}
    error=start_creator_locked(inherited_nice);
    if(!error){callback=function;base_nice=inherited_nice;
#ifdef XSIM_WORKLOOP_EVENT_WAIT
        if(unannounced_log_enabled())_simple_dprintf(2,"xsim_workloop_unannounced_work count=0 initialized=1\n");
#endif
    }
    unlock();return error;
}
/* ctl create owns a separate lifetime reference. Destroy releases it;
 * registrations and an active callback continue to own the actual queue. */
long xsim_sys_kqueue_workloop_ctl(unsigned long command,unsigned long options,
                                 const void *address,unsigned long size)
{
    (void)options; /* XNU xnu-12377.1.9 ignores this argument. */
    struct ctl_params params={0};
    if(size<sizeof(params.version))return -22;
    if(copy_memory(&params,address,size<sizeof(params)?size:sizeof(params),0))return -14;
    if(params.version!=(int)size)return -22;
    if(command==1) {
        if(!params.flags)return -22;
        if((params.flags&1) && (params.priority<1 || params.priority>63))return -22;
        if((params.flags&2) && params.policy!=1 && params.policy!=2 && params.policy!=4)return -22;
        if((params.flags&4) && (params.percent<1 || params.percent>100 || params.refill<1 || params.refill>0xffffff))return -22;
        if(!params.id || params.id==UINT64_MAX)return -22;
        if(params.id>UINT64_MAX-4)return -45; /* backend-reserved identities */
        if(params.flags&~7U)return -45;
        int registration_error=register_fork_handlers();if(registration_error)return -registration_error;
        lock();int exists=find(params.id)!=0;unlock();if(exists)return -17;
        int policy=(params.flags&2)?params.policy:1;
        int priority=(params.flags&1)?params.priority:((policy==2||policy==4)?31:0);
        int percent=(params.flags&4)?params.percent:0;
        int refill=(params.flags&4)?params.refill:0;
        int error=preflight_schedule(policy,priority);if(error)return -error;
        lock();
        if(find(params.id)){unlock();return -17;}
        struct loop *loop=allocate_loop_locked(params.id,1,policy,priority,percent,refill,&error);
        unlock();return loop?0:-error;
    }
    if(command==2) {
        if(!params.id || params.id==UINT64_MAX)return -22;
        lock();struct loop *loop=find(params.id);
        if(!loop){unlock();return -2;}
        if(!loop->ctl_retained){unlock();return -22;}
        loop->ctl_retained=0;release_locked(loop);
        if(loop->error && !loop->references){retire_terminal_locked(loop);unlock();return 0;}
        /* Empty control queues retire synchronously so a following create
         * can reuse the released ID, without waiting for manager polling. */
        if(!note_count(loop) && !loop->count && !loop->owner && !loop->active && loop->references==1) {
            loop->stopping=1;
            unlink_loop_locked(loop);
            wake_loop(loop);unlock();
            for(;;){lock();if(!loop->references)break;unlock();
                struct timespec delay={0,1000000};extern int nanosleep(const struct timespec *,void *);nanosleep(&delay,0);}
            unlock();free_loop(loop);return 0;
        }
        wake_loop(loop);unlock();return 0;
    }
    return -45;
}
long xsim_sys_kevent_id(uint64_t id,const struct xsim_kevent_qos *changes,int nchanges,
                       struct xsim_kevent_qos *events,int nevents,void *data,
                       unsigned long *available,unsigned int flags)
{
    if(!id || id>UINT64_MAX-4 || nchanges<0 || nevents<0 || nchanges>EVENTS || nevents>EVENTS)return -22;
    if(!(flags&WORKLOOP) || (flags&~(WORKLOOP|IMMEDIATE|ERROR_EVENTS|MUST_EXIST|MUST_NOT_EXIST)))return -45;
    if((flags&MUST_EXIST)&&(flags&MUST_NOT_EXIST))return -22;
    if((nchanges&&!changes)||(nevents&&!events))return -14;
    uint64_t residual=0,original_size=0;
    if(data && available) {
        if(copy_memory(&residual,available,sizeof(residual),0)||copy_memory(available,&residual,sizeof(residual),1))return -14;
        if(residual>UINT32_MAX || (uintptr_t)data>UINT64_MAX-residual)return -22;
        original_size=residual;
    }
    /* Reject unavailable output modes before creating a named queue or
     * applying any registration. An unsupported call has no side effects. */
    int polling=!(flags&ERROR_EVENTS) && nevents;
    if(polling && !(flags&IMMEDIATE))return -45;
    struct xsim_kevent_qos input[EVENTS],output[EVENTS];int count=0;
    if(copy_memory(input,changes,(size_t)nchanges*sizeof(*input),0))return -14;
    lock();
    if(!callback){unlock();return -45;}
    struct loop *loop=find(id);
    if(polling) {
        uint32_t current=pthread_mach_thread_np(pthread_self());
        if(!loop || (loop->servicer!=current && loop->owner!=current)){unlock();return -45;}
    }
    if(loop && (flags&MUST_NOT_EXIST)){unlock();return -17;}
    if(!loop && (flags&MUST_EXIST)){unlock();return -2;}
    if(!loop) {
        int error=0;loop=allocate_loop_locked(id,0,0,0,0,0,&error);
        if(!loop){unlock();return -error;}
    }
    if(loop->stopping||loop->error){int error=loop->error?loop->error:2;unlock();return -error;}
    ++loop->references;
    for(int i=0;i<nchanges;i++) {
        struct xsim_kevent_qos event=input[i];struct note *blocked=0;
        int error=event.filter==WORKLOOP_FILTER?workloop_change(loop,&event,&blocked):ordinary_change(loop,&event);
        if(blocked) {
            uint32_t port=blocked->wake;
            unlock();int result=semaphore_wait(port);lock();
            blocked->waiting=0;
            if(result)error=4;
            else if(loop->error)error=loop->error;
            if(blocked->event.flags&DELETE){semaphore_destroy(mach_task_self_,blocked->wake);*blocked=(struct note){0};}
        }
        if(error || (event.flags&RECEIPT)) {
            if(count>=nevents){release_user_locked(loop);unlock();return -(error?error:22);}
            fill_error(&event,error);output[count++]=event;
        }
    }
    if(polling && count<nevents) {
        int received=collect(loop,output+count,nevents-count,(uintptr_t)data,&residual);
        if(received<0){release_user_locked(loop);unlock();return received;}
        count+=received;
    }
    release_user_locked(loop);unlock();
    if(copy_memory(events,output,(size_t)count*sizeof(*output),1))return -14;
    if(residual!=original_size && copy_memory(available,&residual,sizeof(residual),1))return -14;
    return count;
}
int xsim_workloop_inspect(uint64_t id,struct xsim_workloop_snapshot *out)
{
    if(!out)return 22;
    lock();struct loop *loop=find(id);if(!loop){unlock();return 2;}
    *out=(struct xsim_workloop_snapshot){.id=id,.owner=loop->owner,.notes=note_count(loop),
        .callbacks=loop->callbacks,.pending=loop->request_pending+(unsigned int)loop->count,
        .descriptor=loop->descriptor,.error=loop->error};unlock();return 0;
}
int xsim_workloop_lineage(uint64_t id,struct xsim_workloop_lineage *out)
{
    if(!out)return 22;
    lock();struct loop *loop=find(id);if(!loop){unlock();return 2;}
    *out=loop->lineage;unlock();return 0;
}
int xsim_workloop_destroy(uint64_t id)
{
    lock();struct loop *loop=find(id);if(!loop){unlock();return 2;}
    if(loop->stopping){unlock();return 16;}
    if(loop->servicer==pthread_mach_thread_np(pthread_self())){unlock();return 11;}
    for(struct note_slab *slab=&loop->first_slab;slab;slab=slab->next)
        for(int i=0;i<SLAB_CAPACITY;i++)if(slab->notes[i].waiting){unlock();return 16;}
    if(loop->ctl_retained){loop->ctl_retained=0;release_locked(loop);}
    loop->stopping=1;wake_loop(loop);unlock();
    /* Manager holds one reference; callers and synchronous waiters hold their
     * own. Explicit teardown waits without holding the shared state lock. */
    for(;;){lock();if(!loop->references)break;unlock();
        struct timespec delay={0,1000000};extern int nanosleep(const struct timespec *,void *);nanosleep(&delay,0);}
    unlink_loop_locked(loop);
    unlock();free_loop(loop);return 0;
}
