/* Typed current-process identity requests to the actual kernel state. */
#include "xsim-credentials.h"
extern uint32_t mach_task_self_,mig_get_reply_port(void),task_self_trap(void),mach_reply_port(void);
extern void mig_put_reply_port(uint32_t),mig_dealloc_reply_port(uint32_t);
extern int mach_msg(void *,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t);
extern int mach_port_mod_refs(uint32_t,uint32_t,uint32_t,int32_t);
extern void mach_msg_destroy(void *);
extern long __linux_syscall(long,long,long,long,long,long,long);
struct credential_header {uint32_t bits,size,remote,local,voucher;int32_t id;};
#pragma pack(push,4)
struct credential_request {struct credential_header header;unsigned char ndr[8];uint32_t operation,first,second;};
struct credential_reply {struct credential_header header;unsigned char ndr[8];int32_t code,result;uint32_t value;};
struct thread_request {struct credential_header header;unsigned char ndr[8];uint32_t operation,first,second;uint64_t address,extra;};
#pragma pack(pop)
_Static_assert(sizeof(struct credential_request)==44,"typed credential MIG request");
_Static_assert(sizeof(struct credential_reply)==44,"typed credential MIG reply");
_Static_assert(sizeof(struct thread_request)==60,"thread credential MIG request");
static long credentials(uint32_t operation,uint32_t first,uint32_t second)
{
    union {struct credential_request request;struct credential_reply reply;unsigned char bytes[128];} message={0};
    uint32_t port=mig_get_reply_port();
    uint32_t task=mach_task_self_?mach_task_self_:task_self_trap();
    message.request.header=(struct credential_header){19|(21<<8),44,task,port,0,716209};
    message.request.ndr[4]=1;message.request.operation=operation;message.request.first=first;message.request.second=second;
    int result=mach_msg(&message,1|2,44,sizeof(message),port,0,0);
    if(result) {
        if(result==0x10000002||result==0x10000003||result==0x10000010)mig_put_reply_port(port);
        else mig_dealloc_reply_port(port);
        return -5;
    }
    if(message.reply.header.id!=716309||message.reply.header.remote||(message.reply.header.bits&0x80000000U)||
       message.reply.header.size!=44||message.reply.ndr[4]!=1||message.reply.code) {
        mach_msg_destroy(&message);return -45;
    }
    return message.reply.result?message.reply.result:(long)message.reply.value;
}
static uint32_t overrides_seen;
static volatile int cred_cache_lock;
static uint32_t cred_cache_seq;
static uint32_t cred_cache_mask;
static uint32_t cred_cache_vals[4];

static inline void cred_lock_acquire(void)
{
    while (__atomic_test_and_set(&cred_cache_lock, __ATOMIC_ACQUIRE)) {
#if defined(__x86_64__) || defined(__i386__)
        __builtin_ia32_pause();
#endif
    }
}

static inline void cred_lock_release(void)
{
    __atomic_clear(&cred_cache_lock, __ATOMIC_RELEASE);
}

static long cached_get_cred(uint32_t op)
{
    if (op < 4u && !__atomic_load_n(&overrides_seen, __ATOMIC_ACQUIRE)) {
        uint32_t s1 = __atomic_load_n(&cred_cache_seq, __ATOMIC_ACQUIRE);
        if ((s1 & 1u) == 0u && (__atomic_load_n(&cred_cache_mask, __ATOMIC_ACQUIRE) & (1u << op))) {
            uint32_t v = __atomic_load_n(&cred_cache_vals[op], __ATOMIC_RELAXED);
            __atomic_thread_fence(__ATOMIC_ACQUIRE);
            if (__atomic_load_n(&cred_cache_seq, __ATOMIC_RELAXED) == s1) return (long)v;
        }
    }
    uint32_t s0 = __atomic_load_n(&cred_cache_seq, __ATOMIC_ACQUIRE);
    long r = credentials(op, 0, 0);
    if (op < 4u && r >= 0 && (s0 & 1u) == 0u && !__atomic_load_n(&overrides_seen, __ATOMIC_ACQUIRE)) {
        cred_lock_acquire();
        if (__atomic_load_n(&cred_cache_seq, __ATOMIC_RELAXED) == s0 &&
            !__atomic_load_n(&overrides_seen, __ATOMIC_ACQUIRE)) {
            __atomic_store_n(&cred_cache_vals[op], (uint32_t)r, __ATOMIC_RELAXED);
            __atomic_fetch_or(&cred_cache_mask, 1u << op, __ATOMIC_RELEASE);
        }
        cred_lock_release();
    }
    return r;
}

static long mutating_set_cred(uint32_t op, uint32_t first, uint32_t second)
{
    cred_lock_acquire();
    __atomic_fetch_add(&cred_cache_seq, 1u, __ATOMIC_ACQ_REL);
    __atomic_store_n(&cred_cache_mask, 0u, __ATOMIC_RELEASE);
    long r = credentials(op, first, second);
    __atomic_fetch_add(&cred_cache_seq, 1u, __ATOMIC_RELEASE);
    cred_lock_release();
    return r;
}

long xsim_sys_getuid(void){return cached_get_cred(XSIM_GETUID);}
long xsim_sys_geteuid(void){return cached_get_cred(XSIM_GETEUID);}
long xsim_sys_getgid(void){return cached_get_cred(XSIM_GETGID);}
long xsim_sys_getegid(void){return cached_get_cred(XSIM_GETEGID);}
long xsim_sys_setuid(uint32_t uid){return mutating_set_cred(XSIM_SETUID,uid,0);}
long xsim_sys_seteuid(uint32_t uid){return mutating_set_cred(XSIM_SETEUID,uid,0);}
long xsim_sys_setgid(uint32_t gid){return mutating_set_cred(XSIM_SETGID,gid,0);}
long xsim_sys_setegid(uint32_t gid){return mutating_set_cred(XSIM_SETEGID,gid,0);}
long xsim_sys_setreuid(uint32_t real,uint32_t effective){return mutating_set_cred(XSIM_SETREUID,real,effective);}
long xsim_sys_setregid(uint32_t real,uint32_t effective){return mutating_set_cred(XSIM_SETREGID,real,effective);}

/* Calling-thread requests. The server copies user memory, so a bad address
 * is EFAULT rather than a fault in this library. */
static long send_thread_request(uint32_t task,uint32_t port,uint32_t operation,uint32_t first,uint32_t second,uint64_t address,uint64_t extra)
{
    union {struct thread_request request;struct credential_reply reply;unsigned char bytes[128];} message={0};
    message.request.header=(struct credential_header){19|(21<<8),60,task,port,0,716210};
    message.request.ndr[4]=1;message.request.operation=operation;message.request.first=first;message.request.second=second;
    message.request.address=address;message.request.extra=extra;
    int forking=operation==XSIM_FORK_PREPARE||operation==XSIM_FORK_BIND||
        operation==XSIM_FORK_CLAIM||operation==XSIM_FORK_RETIRE;
    int result=mach_msg(&message,1|2|(forking?(0x10|0x100):0),60,sizeof(message),port,forking?1000:0,0);
    /* Transport failures are distinct from every server errno. */
    if(result)return result==0x10000002||result==0x10000003||result==0x10000010?-0x10000:-0x10001;
    if(message.reply.header.id!=716310||message.reply.header.remote||(message.reply.header.bits&0x80000000U)||
       message.reply.header.size!=44||message.reply.ndr[4]!=1||message.reply.code) {
        mach_msg_destroy(&message);return -45;
    }
    return message.reply.result?message.reply.result:(long)message.reply.value;
}
static long thread_credentials(uint32_t operation,uint32_t first,uint32_t second,uint64_t address,uint64_t extra)
{
    uint32_t port=mig_get_reply_port();
    long result=send_thread_request(mach_task_self_?mach_task_self_:task_self_trap(),port,operation,first,second,address,extra);
    if(result==-0x10000){mig_put_reply_port(port);return -5;}
    if(result==-0x10001){mig_dealloc_reply_port(port);return -5;}
    return result;
}
/* No thread of this image has had an override until settid succeeds; only
 * then can creation or fork need to carry one (overrides end at exec). */
long xsim_sys_gettid(uint32_t *uid,uint32_t *gid)
{
    if(!__atomic_load_n(&overrides_seen,__ATOMIC_ACQUIRE))return -3; /* -ESRCH */
    return thread_credentials(XSIM_GETTID,0,0,(uintptr_t)uid,(uintptr_t)gid);
}
long xsim_sys_settid(uint32_t uid,uint32_t gid)
{
    long result=thread_credentials(XSIM_SETTID,uid,gid,0,0);
    if(!result&&uid!=XSIM_KAUTH_UID_NONE) {
        cred_lock_acquire();
        __atomic_fetch_add(&cred_cache_seq,2u,__ATOMIC_ACQ_REL);
        __atomic_store_n(&cred_cache_mask,0u,__ATOMIC_RELEASE);
        __atomic_store_n(&overrides_seen,1,__ATOMIC_RELEASE);
        cred_lock_release();
    }
    return result;
}
long xsim_sys_getgroups(uint32_t size,uint32_t *groups){return thread_credentials(XSIM_GETGROUPS,size,0,(uintptr_t)groups,0);}
long xsim_sys_setgroups(uint32_t size,const uint32_t *groups){return thread_credentials(XSIM_SETGROUPS,size,0,(uintptr_t)groups,0);}
long xsim_sys_initgroups(uint32_t size,const uint32_t *groups,uint32_t gmuid)
{return thread_credentials(XSIM_INITGROUPS,size,gmuid,(uintptr_t)groups,0);}
#ifndef XSIM_BSDTHREAD_CREATE_POINTER_DELTA
#error build against a checked original bsdthread_create implementation
#endif
/* This library's own workqueue, workloop and manager threads. XNU gives
 * workqueue threads the process credential (kern_fork.c:1338-1346). The
 * creating Linux thread is marked only during its own synchronous creation;
 * a start routine's address says nothing about who created the thread. */
#define CREATORS 64
static long workqueue_creators[CREATORS];
extern int pthread_create(void *,const void *,void *(*)(void *),void *);
int xsim_workqueue_pthread_create(void *thread,void *(*start)(void *),void *argument)
{
    long tid=__linux_syscall(186,0,0,0,0,0,0);
    for(unsigned i=0;i<CREATORS;i++) {
        long expected=0;
        if(__atomic_compare_exchange_n(&workqueue_creators[i],&expected,tid,0,__ATOMIC_ACQ_REL,__ATOMIC_ACQUIRE)) {
            int result=pthread_create(thread,0,start,argument);
            __atomic_store_n(&workqueue_creators[i],0,__ATOMIC_RELEASE);
            return result;
        }
    }
    return 35; /* EAGAIN: never create one unmarked */
}
static int workqueue_creation(void)
{
    long tid=__linux_syscall(186,0,0,0,0,0,0);
    for(unsigned i=0;i<CREATORS;i++)if(__atomic_load_n(&workqueue_creators[i],__ATOMIC_ACQUIRE)==tid)return 1;
    return 0;
}
/* The new thread claims its creator's record by this pthread object when it
 * publishes its handles, before libpthread runs any user code. */
long xsim_sys_bsdthread_create(void *function,void *argument,void *stack,void *pthread,uint32_t flags)
{
    long (*original)(void *,void *,void *,void *,uint32_t)=
        (void *)((uintptr_t)(void *)__linux_syscall+(intptr_t)XSIM_BSDTHREAD_CREATE_POINTER_DELTA);
    int recorded=__atomic_load_n(&overrides_seen,__ATOMIC_ACQUIRE);
    if(recorded) {
        long result=thread_credentials(XSIM_THREAD_CREATE_PREPARE,workqueue_creation(),0,(uintptr_t)pthread,0);
        if(result)return result;
    }
    long result=original(function,argument,stack,pthread,flags);
    if(recorded&&result<0&&result>-4096)thread_credentials(XSIM_THREAD_CREATE_ABORT,0,0,(uintptr_t)pthread,0);
    return result;
}
/* Keep the accepted VM/Sandbox fork implementation. This entry surrounds it
 * with a credential transaction. Preparation errors return before Linux fork;
 * no user code runs in a child until its exact registration claims the record.
 * The server has 16 in-flight records per task, released on acknowledgement.
 */
extern long xsim_sys_fork(void);
static long linux_call(long n,long a,long b,long c,long d)
{return __linux_syscall(n,a,b,c,d,0,0);}
static uint64_t fork_clock(void)
{
    struct {long seconds,nanoseconds;} now={0};
    if(linux_call(228,1,(uintptr_t)&now,0,0))return 0; /* CLOCK_MONOTONIC */
    return (uint64_t)now.seconds*1000000000ull+(uint64_t)now.nanoseconds;
}
static void fork_pause(void)
{
    struct {long seconds,nanoseconds;} delay={0,1000000};
    linux_call(35,(uintptr_t)&delay,0,0,0);
}
static long fork_child_claim(uint64_t token)
{
    /* The copied cached ports are invalid until libSystem's child hooks. */
    uint32_t task=task_self_trap(),port=mach_reply_port();
    if(!task||!port)return -5;
    long result=send_thread_request(task,port,XSIM_FORK_CLAIM,0,0,token,0);
    mach_port_mod_refs(task,port,1,-1);
    mach_port_mod_refs(task,task,0,-1);
    return result==-0x10000||result==-0x10001?-5:result;
}
static void failed_fork_child(long pid)
{
    /* This is the Linux child just returned by the accepted fork entry. */
    linux_call(62,pid,9,0,0);
    uint64_t deadline=fork_clock()+1000000000ull;
    for(unsigned attempt=0;attempt<1000;attempt++) {
        long status=0;
        long waited=linux_call(61,pid,(uintptr_t)&status,1,0); /* wait4 WNOHANG */
        if(waited==pid||waited==-10)return;
        uint64_t now=fork_clock();
        if(!now||now>=deadline)return;
        fork_pause();
    }
}
/* Darling's checked BSD dispatcher enters syscall 2 with an eight-byte
 * stack displacement. Normalize it before C uses aligned stack objects. */
__attribute__((force_align_arg_pointer)) long xsim_credential_sys_fork(void)
{
    if(!__atomic_load_n(&overrides_seen,__ATOMIC_ACQUIRE)) {
        long r=xsim_sys_fork();
        if(r==0){cred_cache_lock=0;cred_cache_mask=0;cred_cache_seq=0;}
        return r;
    }
    uint64_t token=0;
    long prepared=thread_credentials(XSIM_FORK_PREPARE,0,0,(uintptr_t)&token,0);
    if(prepared)return prepared;
    if(!token)return -5;
    long result=xsim_sys_fork();
    if(result<0){thread_credentials(XSIM_FORK_RETIRE,0,0,token,0);return result;}
    uint64_t now=fork_clock(),deadline=now+3000000000ull;
    long status=-5;
    if(result>0) {
        if(now)for(unsigned attempt=0;attempt<3000;attempt++) {
            status=thread_credentials(XSIM_FORK_BIND,(uint32_t)result,0,token,0);
            if(status!=-35&&status!=-3)break;
            now=fork_clock();
            if(!now||now>=deadline)break;
            fork_pause();
        }
        thread_credentials(XSIM_FORK_RETIRE,0,0,token,0);
        if(!status)return result;
        failed_fork_child(result);
        return status==-35||status==-3?-35:status;
    }
    for(unsigned i=0;i<CREATORS;i++)workqueue_creators[i]=0;
    if(now)for(unsigned attempt=0;attempt<3000;attempt++) {
        status=fork_child_claim(token);
        if(status!=-35)break;
        now=fork_clock();
        if(!now||now>=deadline)break;
        fork_pause();
    }
    if(!status){cred_cache_lock=0;cred_cache_mask=0;cred_cache_seq=0;return 0;}
    /* A failed/unverifiable claim cannot expose the inherited process ID.
     * The parent observes the refusal or timeout and returns a fork error. */
    linux_call(231,127,0,0,0); /* exit_group, before libc returns to user code */
    __builtin_trap();
}
