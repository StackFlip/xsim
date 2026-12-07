/* Linux's Darwin compatibility environment has no Darwin kernel boot flags.
 * Return its real empty argument string with complete BSD copyout semantics;
 * Linux /proc/cmdline is a different interface and is not passed off as Darwin
 * boot configuration. Unrelated sysctls retain the actual original backend. */
#include "bootargs.h"
#include <stdatomic.h>
#include <stdint.h>
extern long __linux_syscall(int,long,long,long,long,long,long);
static _Atomic(xsim_sysctlbyname_function) original;
static int copy_memory(void *destination,const void *source,size_t bytes,int remote_write)
{
    if(!bytes)return 0;
    struct {void *base;size_t size;} local={remote_write?(void *)source:destination,bytes},
                                  remote={remote_write?destination:(void *)source,bytes};
    long pid=__linux_syscall(39,0,0,0,0,0,0);
    long result=__linux_syscall(remote_write?311:310,pid,(long)&local,1,(long)&remote,1,0);
    return result==(long)bytes?0:14;
}
int xsim_bootargs_set_fallback(xsim_sysctlbyname_function function)
{
    if(!function || function==xsim_sysctlbyname_bootargs)return 22;
    xsim_sysctlbyname_function empty=0;
    if(atomic_compare_exchange_strong_explicit(&original,&empty,function,memory_order_release,memory_order_acquire))return 0;
    return empty==function?0:16;
}
/* The Linux kernel owns this UUID for its entire boot. Read the real proc
 * property on each request, so no adapter-generated identity or fork cache
 * can diverge across processes. The direct Linux path bypasses guest vchroot. */
static int linux_error(long result)
{
    int error=(int)-result;
    switch(error) {
        case 1:case 2:case 4:case 5:case 9:case 12:case 13:case 14:
        case 20:case 21:case 22:case 23:case 24:return error;
        case 36:return 63;
        case 38:return 78;
        case 40:return 62;
        default:return 5;
    }
}
static int boot_uuid(char value[37])
{
    static const char path[]="/proc/sys/kernel/random/boot_id";
    long fd;
    do {fd=__linux_syscall(257,-100,(long)path,0x80000,0,0,0);} while(fd==-4);
    if(fd<0)return linux_error(fd);
    char text[38];size_t used=0;int error=0;
    while(used<sizeof(text)) {
        long got=__linux_syscall(0,fd,(long)(text+used),sizeof(text)-used,0,0,0);
        if(got==-4)continue;
        if(got<0){error=linux_error(got);break;}
        if(!got)break;
        used+=(size_t)got;
    }
    long closed=__linux_syscall(3,fd,0,0,0,0,0);
    if(!error && closed<0)error=linux_error(closed);
    if(error)return error;
    if(used!=37 || text[36]!='\n')return 5;
    for(size_t i=0;i<36;i++) {
        char c=text[i];
        if(i==8 || i==13 || i==18 || i==23) {if(c!='-')return 5;}
        else if(!((c>='0'&&c<='9')||(c>='a'&&c<='f')||(c>='A'&&c<='F')))return 5;
        value[i]=c;
    }
    value[36]=0;return 0;
}
long xsim_sysctlbyname_bootargs(const char *name,size_t name_length,void *old,size_t *old_length,
                              void *new_value,size_t new_length)
{
    static const char arguments[]="kern.bootargs",uuid[]="kern.bootsessionuuid";
    const char *target=0;int is_uuid=0;
    if(name_length==sizeof(arguments)-1)target=arguments;
    else if(name_length==sizeof(uuid)-1){target=uuid;is_uuid=1;}
    int match=target!=0;
    if(target) {
        char copied[sizeof(uuid)-1];
        if(copy_memory(copied,name,name_length,0))return -14;
        for(size_t i=0;i<name_length;i++)if(copied[i]!=target[i])match=0;
    }
    if(!match) {
        xsim_sysctlbyname_function fallback=atomic_load_explicit(&original,memory_order_acquire);
#ifdef XSIM_SYSCTL_POINTER_DELTA
        if(!fallback)fallback=(xsim_sysctlbyname_function)((uintptr_t)__linux_syscall+XSIM_SYSCTL_POINTER_DELTA);
#endif
        if(!fallback)return -78;
        return fallback(name,name_length,old,old_length,new_value,new_length);
    }
    if(new_value)return -1;
    if(new_length)return -22;
    if(!old_length)return old?-14:0;
    char value[37]={0};size_t actual=is_uuid?sizeof(value):1;
    if(is_uuid){int error=boot_uuid(value);if(error)return -error;}
    if(!old)return copy_memory(old_length,&actual,sizeof(actual),1)?-14:0;
    size_t capacity=0;
    if(copy_memory(&capacity,old_length,sizeof(capacity),0))return -14;
    if(capacity<actual) {
        /* XNU sysctl_old_user rejects the entire string before copyout.
         * userland_sysctl reports the unchanged output cursor, zero. */
        actual=0;
        if(copy_memory(old_length,&actual,sizeof(actual),1))return -14;
        return -12;
    }
    if(copy_memory(old,value,actual,1))return -14;
    if(copy_memory(old_length,&actual,sizeof(actual),1))return -14;
    return 0;
}
