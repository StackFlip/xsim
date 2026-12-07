/* Submit/list/remove through the real per-user launchd manager. launchctl's
 * normal LaunchKeepContext contract preserves our explicitly selected right. */
#include "bootstrap_legacy.h"
extern uint32_t mach_task_self_;
extern int task_get_special_port(uint32_t,int,uint32_t *),task_set_special_port(uint32_t,int,uint32_t);
extern int mach_port_deallocate(uint32_t,uint32_t),getpid(void),printf(const char *,...),fflush(void *);
extern unsigned getuid(void),geteuid(void);
extern int setenv(const char *,const char *,int),execv(const char *,char *const *);
extern int *__error(void);
int main(int argc,char **argv) {
    if(argc<2)return 2;
    uint32_t parent=0,context=0;
    int result=task_get_special_port(mach_task_self_,4,&parent);
    if(!result)result=xsim_bootstrap_legacy_user_context(parent,&context);
    if(!result)result=task_set_special_port(mach_task_self_,4,context);
    printf("Managed context launch: pid=%d uid=%u euid=%u parent=%u context=%u manager_pid_query=omitted result=%d\n",getpid(),getuid(),geteuid(),parent,context,result);fflush(0);
    if(parent)mach_port_deallocate(mach_task_self_,parent);
    if(context)mach_port_deallocate(mach_task_self_,context);
    if(result)return 3;
    if(setenv("LaunchKeepContext","1",1))return 4;
    argv[0]="/bin/launchctl";execv(argv[0],argv);
    printf("Managed launchctl exec failed: errno=%d\n",*__error());return 5;
}
