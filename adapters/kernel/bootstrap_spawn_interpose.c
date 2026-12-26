/* Only two checked callsites in Apple's supplied host trampoline activate this
 * adapter. Other programs keep their original spawn APIs. The callsites differ
 * per architecture: a build passes the bytes before each call returns and the
 * offset it returns to. */
#include "bootstrap_spawn.h"
#include <stddef.h>
extern int posix_spawn(int *,const char *,const void *,const void *,char *const *,char *const *);
extern int posix_spawnattr_setspecialport_np(void *,uint32_t,int);
extern int fprintf(void *,const char *,...);
extern void *__stderrp;
#if defined(__x86_64__) && !defined(XSIM_TRAMPOLINE_SPECIAL_CALLSITE)
#define XSIM_TRAMPOLINE_SPECIAL_CALLSITE 0x44,0x89,0xfe,0xe8,0x07,0x02,0x00,0x00
#define XSIM_TRAMPOLINE_SPECIAL_RETURN 0x16a2
#endif
struct image_info {const char *path;void *base;const char *symbol;void *address;};
extern int dladdr(const void *,struct image_info *);
static int caller(const void *address,size_t offset,const unsigned char *bytes,size_t length)
{
    struct image_info info={0};if(!dladdr(address,&info)||!info.base)return 0;
    const unsigned char *base=info.base;
    if((const unsigned char *)address!=base+offset||*(const uint32_t *)base!=0xfeedfacfU)return 0;
    const unsigned char *cursor=base+32;uint32_t count=*(const uint32_t *)(base+16);int uuid=0;
    static const unsigned char expected[16]={XSIM_TRAMPOLINE_UUID};
    for(uint32_t i=0;i<count;i++) {
        uint32_t kind=*(const uint32_t *)cursor,size=*(const uint32_t *)(cursor+4);
        if(size<8)return 0;
        if(kind==0x1b){uuid=1;for(int j=0;j<16;j++)if(cursor[8+j]!=expected[j])uuid=0;}
        cursor+=size;
    }
    if(!uuid||offset<length)return 0;
    for(size_t i=0;i<length;i++)if(base[offset-length+i]!=bytes[i])return 0;
    return 1;
}
static int spawn(int *,const char *,const void *,const void *,char *const *,char *const *);
static int special(void *,uint32_t,int);
struct spawn_record {xsim_spawn_function replacement,original;};
struct special_record {int (*replacement)(void *,uint32_t,int);int (*original)(void *,uint32_t,int);};
__attribute__((used,section("__DATA,__interpose")))
static const struct spawn_record spawn_record={spawn,posix_spawn};
__attribute__((used,section("__DATA,__interpose")))
static const struct special_record special_record={special,posix_spawnattr_setspecialport_np};
static int special(void *attributes,uint32_t port,int which)
{
    static const unsigned char callsite[]={XSIM_TRAMPOLINE_SPECIAL_CALLSITE};
    int result=((const volatile struct special_record *)&special_record)->original(attributes,port,which);
    if(result||!caller(__builtin_return_address(0),XSIM_TRAMPOLINE_SPECIAL_RETURN,callsite,sizeof(callsite)))return result;
    result=xsim_bootstrap_spawn_capture(attributes,port,which);
    fprintf(__stderrp,"XSIM_SETEXEC_CAPTURE actual_send_right=%u which=%d result=%d\n",port,which,result);return result;
}
static int spawn(int *pid,const char *path,const void *files,const void *attributes,char *const *arguments,char *const *environment)
{
    static const unsigned char callsite[]={XSIM_TRAMPOLINE_SPAWN_CALLSITE};
    xsim_spawn_function original=((const volatile struct spawn_record *)&spawn_record)->original;
    if(!caller(__builtin_return_address(0),XSIM_TRAMPOLINE_SPAWN_RETURN,callsite,sizeof(callsite)))return original(pid,path,files,attributes,arguments,environment);
    fprintf(__stderrp,"XSIM_SETEXEC_APPLY real_task_bootstrap_action=1\n");
    return xsim_bootstrap_spawn_invoke(original,pid,path,files,attributes,arguments,environment);
}
