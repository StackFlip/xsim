/* The checked legacy spawn backend ignores its Mach action block. Implement
 * the observed same-task SETEXEC SPECIAL/Task4 transaction using real Mach
 * rights. Ordinary child transfers and other port action kinds are unsupported.
 */
#include "spawn_ports.h"
#include "spawnattr.h"
#ifdef XSIM_WATCHPORTS_ENABLED
#include "watchports.h"
extern long xsim_watchports_raw_spawn(int *,const char *,const void *,char **,char **,uint64_t);
#endif
#include <stdint.h>
#include <stdatomic.h>
extern long __linux_syscall(long,long,long,long,long,long,long);
extern uint32_t mach_task_self_;
extern int mach_port_mod_refs(uint32_t,uint32_t,int,int),mach_port_deallocate(uint32_t,uint32_t);
extern int task_get_special_port(uint32_t,int,uint32_t *),task_set_special_port(uint32_t,int,uint32_t);
struct description {
    size_t attr_size;const void *attr;
    size_t file_size;const void *files;
    size_t port_size;const void *ports;
};
struct action {uint32_t type,mask,port,behavior,flavor;int32_t which;};
struct action_header {int32_t allocated,count;};
_Static_assert(sizeof(struct description)==48,"checked legacy syscall descriptor");
_Static_assert(sizeof(struct action)==24,"published Mach action ABI");
static int copyin(void *out,const void *in,size_t size)
{
    struct {void *base;size_t size;} local={out,size},remote={(void *)in,size};
    long pid=__linux_syscall(39,0,0,0,0,0,0);
    return __linux_syscall(310,pid,(long)&local,1,(long)&remote,1,0)==(long)size?0:14;
}
static int posix_error(int code)
{
    switch(code) {case 0:return 0;case 2:return 13;case 3:return 12;
    case 4:case 15:case 16:case 17:return 22;default:return 5;}
}
static int release(uint32_t port)
{return port?posix_error(mach_port_deallocate(mach_task_self_,port)):0;}
static int release_actions(struct action *actions,int count)
{
    int error=0;
    for(int i=0;i<count;i++) {int value=release(actions[i].port);if(!error)error=value;}
    return error;
}
/* PID in the high half permits a fork child to discard inherited admission.
 * Low half counts ordinary calls; bit31 marks an exclusive action transaction. */
static _Atomic uint64_t admission;
#define EXCLUSIVE UINT32_C(0x80000000)
static int enter(unsigned exclusive)
{
    uint64_t pid=(uint64_t)(unsigned)__linux_syscall(39,0,0,0,0,0,0)<<32;
    uint64_t current=atomic_load_explicit(&admission,memory_order_relaxed);
    for(;;) {
        uint32_t state=(current>>32)==(pid>>32)?(uint32_t)current:0;
        if((exclusive&&state)||(!exclusive&&(state&EXCLUSIVE))||state==EXCLUSIVE-1)return 16;
        uint64_t next=pid|(exclusive?EXCLUSIVE:state+1);
        if(atomic_compare_exchange_weak_explicit(&admission,&current,next,
                memory_order_acquire,memory_order_relaxed))return 0;
    }
}
static void leave(unsigned exclusive)
{
    if(exclusive)atomic_store_explicit(&admission,0,memory_order_release);
    else atomic_fetch_sub_explicit(&admission,1,memory_order_release);
}
static long ordinary(xsim_spawn_backend original,int *pid,const char *path,
                     const void *description,char **arguments,char **environment)
{
    (void)original;
    int error=enter(0);if(error)return -error;
    long result;
#ifdef XSIM_WATCHPORTS_ENABLED
    const struct description *desc=description;
    const struct xsim_spawnattr_legacy *attr=desc&&desc->attr_size?desc->attr:0;
    if(attr&&(attr->apptype||attr->darwin_role||(attr->options & XSIM_SPAWN_OPTION_DATALESS_IOPOLICY)||((uint16_t)attr->flags&0x200)))
        result=xsim_watchports_raw_spawn(pid,path,description,arguments,environment,0);
    else result=original(pid,path,description,arguments,environment);
#else
    result=original(pid,path,description,arguments,environment);
#endif
    leave(0);return result;
}
static long transaction(xsim_spawn_backend original,int *pid,const char *path,
                         struct description desc,struct action *actions,int count,
                         char **arguments,char **environment)
{
    (void)original;
    int error;
    /* Validate every send right before changing Task4. Each successful retain
     * has a matching release on every returning path. Explicit NULL is valid. */
    for(int i=0;i<count;i++) {
        error=actions[i].port?posix_error(mach_port_mod_refs(mach_task_self_,actions[i].port,0,1)):0;
        if(error) {int cleanup=release_actions(actions,i);return -(cleanup?cleanup:error);}
    }
    uint32_t prior=0;
    error=posix_error(task_get_special_port(mach_task_self_,4,&prior));
    if(error) {int cleanup=release_actions(actions,count);return -(cleanup?cleanup:error);}
    if(prior==UINT32_MAX) {int cleanup=release_actions(actions,count);return -(cleanup?cleanup:45);}
    int changed=0;
    for(int i=0;i<count;i++) {
        error=posix_error(task_set_special_port(mach_task_self_,4,actions[i].port));
        if(error)break;
        changed=1;
    }
    int cleanup=release_actions(actions,count);
    if(!error)error=cleanup;
    long result=-error;
    if(!error) {
        /* Both descriptor and attributes are private copies. A caller changing
         * its SETEXEC flag concurrently cannot turn this into a child spawn
         * after this task's port has been changed. The old backend need not
         * see actions that have already been applied. */
        desc.port_size=0;desc.ports=0;
#ifdef XSIM_WATCHPORTS_ENABLED
        result=xsim_watchports_raw_spawn(pid,path,&desc,arguments,environment,0);
#else
        result=original(pid,path,&desc,arguments,environment);
#endif
        if(!result)result=-5; /* Successful SETEXEC cannot return. */
    }
    int restored=changed?posix_error(task_set_special_port(mach_task_self_,4,prior)):0;
    cleanup=release(prior);
    if(restored)return -restored;
    if(cleanup)return -cleanup;
    return result;
}
long xsim_spawn_ports_invoke(xsim_spawn_backend original,int *pid,const char *path,
                              const void *input,char **arguments,char **environment)
{
    if(!input)return ordinary(original,pid,path,input,arguments,environment);
    struct description desc;
    if(copyin(&desc,input,sizeof(desc)))return -14;
    struct xsim_spawnattr_legacy attr={0};
    if(desc.attr_size) {
        if(!desc.attr)return -14;
        if(desc.attr_size!=sizeof(attr))return -45;
        if(copyin(&attr,desc.attr,sizeof(attr)))return -14;
        desc.attr=&attr;
    } else if(desc.attr)return -22;
    int error=xsim_spawnattr_check_description(&desc);
    if(error)return error==45?-45: -error;
    if(!desc.port_size&&!desc.ports)return ordinary(original,pid,path,&desc,arguments,environment);
    if(!desc.ports)return -14;
    if(desc.port_size<sizeof(struct action_header))return -22;
    struct action_header header;
    if(copyin(&header,desc.ports,sizeof(header)))return -14;
    if(header.count<0||header.allocated<header.count)return -22;
    if((size_t)header.count>(SIZE_MAX-sizeof(header))/sizeof(struct action)||
       desc.port_size!=sizeof(header)+(size_t)header.count*sizeof(struct action))return -22;
    if(!header.count)return ordinary(original,pid,path,&desc,arguments,environment);
    enum {MAX_ACTIONS=128};
    if(header.count>MAX_ACTIONS)return -22;
    struct action actions[MAX_ACTIONS];
    if(copyin(actions,(const unsigned char *)desc.ports+sizeof(header),header.count*sizeof(*actions)))return -14;
    /* Never alter a spawning parent's Task4 to emulate child inheritance. */
    if(!desc.attr_size||!((uint16_t)attr.flags&0x40)) {
#ifdef XSIM_WATCHPORTS_ENABLED
        if(!desc.attr_size||(attr.apptype!=0x100&&attr.apptype!=0x200&&attr.apptype!=0x400&&attr.apptype!=0x600))return -45;
        /* Raw spawn submits Darwin roles 1..4 through metadata RPC 6 before exec, just
         * as for unwatched App spawns. No caller-fd diagnostic is safe here.
         * App and the measured stored daemon policies are supported; reject
         * policy/extension fields not handled by the raw backend. */
        if(((uint16_t)attr.flags&~0x400cu)||attr.pcontrol||attr.cpumonitor_percent||
           attr.cpumonitor_interval||attr.reserved>1||attr.jetsam_flags||
           attr.priority!=-1||attr.memlimit_active!=-1||attr.memlimit_inactive!=-1||
           attr.qos_clamp||(attr.darwin_role<0 || attr.darwin_role>4)||attr.thread_limit||attr.max_addr||
           attr.no_smt||attr.tecs||attr.platform||(attr.options & ~XSIM_SPAWN_OPTION_DATALESS_IOPOLICY)||
           attr.mac_extensions||attr.coalition_info||attr.persona_info||
           attr.posix_cred_info||attr.subsystem_root_path)return -45;
        for(int i=0;i<4;i++)if(attr.subcpuprefs[i]!=-1)return -45;
        uint32_t names[MAX_ACTIONS];
        for(int i=0;i<header.count;i++) {
            if(actions[i].type!=3)return -45;
            names[i]=actions[i].port;
        }
        error=enter(0);if(error)return -error;
        uint64_t token=0,ignored=0;
        long result=xsim_watchports_rpc(1,0,names,(uint32_t)header.count,0,&token);
        if(!result) {
            desc.port_size=0;desc.ports=0;
            result=xsim_watchports_raw_spawn(pid,path,&desc,arguments,environment,token);
            int cleanup=xsim_watchports_rpc(4,token,0,0,0,&ignored);
            /* EINVAL means claim or child death consumed this single-use set. */
            if(cleanup&&cleanup!=-22)result=cleanup;
        }
        leave(0);return result;
#else
        return -45;
#endif
    }
    if(header.count>32)return -45;
    for(int i=0;i<header.count;i++) {
        if(actions[i].type!=0||actions[i].which!=4||actions[i].port==UINT32_MAX)return -45;
    }
    /* Ordinary backend calls and action transactions cannot observe one
     * another's temporary Task4. Ordinary calls may still run in parallel. */
    error=enter(1);if(error)return -error;
    long result=transaction(original,pid,path,desc,actions,header.count,arguments,environment);
    leave(1);
    return result;
}
