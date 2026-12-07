/* The installed Darling spawn backend does not consume Mach port actions.
 * This bounded adapter performs TASK_BOOTSTRAP_PORT only for real SETEXEC,
 * whose actual task inherits that special port across the same-PID exec. */
#include "bootstrap_spawn.h"
#include <stdatomic.h>
extern uint32_t mach_task_self_;
extern int mach_port_mod_refs(uint32_t,uint32_t,int,int),mach_port_deallocate(uint32_t,uint32_t);
extern int task_get_special_port(uint32_t,int,uint32_t *),task_set_special_port(uint32_t,int,uint32_t);
extern int posix_spawnattr_getflags(const void *,short *);
struct action {const void *attributes;uint32_t port;};
static struct action actions[8];
static atomic_flag action_lock=ATOMIC_FLAG_INIT;
static void lock(void){while(atomic_flag_test_and_set_explicit(&action_lock,memory_order_acquire)) {}}
static void unlock(void){atomic_flag_clear_explicit(&action_lock,memory_order_release);}
static int posix_error(int result)
{switch(result){case 0:return 0;case 2:return 13;case 3:return 12;case 4:case 15:case 16:case 17:return 22;default:return 5;}}
static int release(uint32_t port){return port?posix_error(mach_port_deallocate(mach_task_self_,port)):0;}
int xsim_bootstrap_spawn_capture(void *attributes,uint32_t port,int which)
{
    if(!attributes)return 22;
    if(which!=4)return 45;
    /* Validation and ownership come from the actual Mach right table. */
    if(port){int result=mach_port_mod_refs(mach_task_self_,port,0,1);if(result)return posix_error(result);}
    lock();int slot=-1;
    for(int i=0;i<8;i++)if(actions[i].attributes==attributes){slot=i;break;}
    if(slot<0)for(int i=0;i<8;i++)if(!actions[i].attributes){slot=i;break;}
    if(slot<0){unlock();int error=release(port);return error?error:12;}
    uint32_t prior=actions[slot].port;
    actions[slot]=(struct action){attributes,port};unlock();return release(prior);
}
int xsim_bootstrap_spawn_cancel(const void *attributes)
{
    lock();uint32_t port=0;
    for(int i=0;i<8;i++)if(actions[i].attributes==attributes){port=actions[i].port;actions[i]=(struct action){0};break;}
    unlock();return release(port);
}
unsigned int xsim_bootstrap_spawn_pending(void)
{lock();unsigned int count=0;for(int i=0;i<8;i++)count+=!!actions[i].attributes;unlock();return count;}
int xsim_bootstrap_spawn_invoke(xsim_spawn_function original,int *pid,const char *path,
                                const void *files,const void *attributes,
                                char *const *arguments,char *const *environment)
{
    if(!original)return 22;
    lock();struct action pending={0};
    for(int i=0;i<8;i++)if(actions[i].attributes==attributes){pending=actions[i];actions[i]=(struct action){0};break;}
    unlock();
    if(!pending.attributes)return original(pid,path,files,attributes,arguments,environment);
    short flags=0;int result=posix_spawnattr_getflags(attributes,&flags);
    if(result || !((unsigned short)flags&0x40)){int cleanup=release(pending.port);return result?result:cleanup?cleanup:45;}
    uint32_t previous=0;
    result=task_get_special_port(mach_task_self_,4,&previous);
    if(result){int cleanup=release(pending.port);return cleanup?cleanup:posix_error(result);}
    result=task_set_special_port(mach_task_self_,4,pending.port);
    if(result){int cleanup=release(previous),new_cleanup=release(pending.port);return cleanup?cleanup:new_cleanup?new_cleanup:posix_error(result);}
    int new_cleanup=release(pending.port);
    if(new_cleanup){int restored=task_set_special_port(mach_task_self_,4,previous);int cleanup=release(previous);return restored?posix_error(restored):cleanup?cleanup:new_cleanup;}
    result=original(pid,path,files,attributes,arguments,environment);
    /* A successful SETEXEC replaces this image and cannot reach this line. */
    int restored=task_set_special_port(mach_task_self_,4,previous);
    int old_cleanup=release(previous);
    if(restored)return posix_error(restored);
    if(old_cleanup)return old_cleanup;
    return result?result:5;
}
