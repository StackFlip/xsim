/* Forward only the checked original SimulatorHID host-registration lookup.
 * Child IOHID services remain in the original child launchd namespace. */
#include "apple_image.h"
#include "bootstrap_legacy.h"
#include "hid_host_compat.h"
extern uint32_t mach_task_self_;
extern int mach_port_type(uint32_t,uint32_t,uint32_t *);
extern int mach_port_mod_refs(uint32_t,uint32_t,int,int);
extern int mach_port_deallocate(uint32_t,uint32_t);
extern int bootstrap_look_up(uint32_t,const char *,uint32_t *);
extern int printf(const char *,...), fflush(void *);

static uint32_t parent_port;
static int lookup_registration(uint32_t,const char *,uint32_t *);
__attribute__((used,section("__DATA,__interpose")))
static struct { const void *replacement; int (*original)(uint32_t,const char *,uint32_t *); }
lookup_interpose={lookup_registration,bootstrap_look_up};

int xsim_hid_host_use_parent_port(uint32_t parent)
{
    uint32_t type=0;
    if(parent_port || !parent || parent==UINT32_MAX ||
       mach_port_type(mach_task_self_,parent,&type) || !(type&0x10000) ||
       mach_port_mod_refs(mach_task_self_,parent,0,1)) return -1;
    parent_port=parent;
    return 0;
}
void xsim_hid_host_clear_parent_port(void)
{
    uint32_t port=parent_port;
    parent_port=0;
    if(port) mach_port_deallocate(mach_task_self_,port);
}
static int checked_caller(void *caller)
{
    /* The lookup call and the branch on its result, in Apple's SimulatorHID. */
#if defined(__aarch64__)
    static const char uuid[]="a7f108fdbe9036428e8d2e6f24f16174";
    static const unsigned char gate[]={0x4c,0x1f,0x00,0x94,0x40,0x10,0x00,0x35};
    enum { CALL=0x557c, CALL_RETURN=0x5580 };
#else
    static const char uuid[]="61c8520fd96231dea5c480bcd7a4efc4";
    static const unsigned char gate[]={0xe8,0xa7,0x90,0,0,0x85,0xc0,0x0f,0x85,0x67,2,0,0};
    enum { CALL=0x5584, CALL_RETURN=0x5589 };
#endif
    struct xsim_dl_info info={0};
    if(!dladdr(caller,&info) || (uintptr_t)caller-(uintptr_t)info.base!=CALL_RETURN ||
       !xsim_apple_image_uuid(caller,uuid)) return 0;
    const unsigned char *entry=(const unsigned char *)info.base+CALL;
    for(unsigned i=0;i<sizeof(gate);++i) if(entry[i]!=gate[i]) return 0;
    return 1;
}
static int lookup_registration(uint32_t bootstrap,const char *name,uint32_t *port)
{
    int (*original)(uint32_t,const char *,uint32_t *)=
        ((volatile __typeof__(lookup_interpose) *)&lookup_interpose)->original;
    static const char expected[]="IndigoHIDRegistrationPort";
    unsigned length=0;
    if(name) while(length<sizeof(expected) && name[length]) ++length;
    int same=name && length==sizeof(expected)-1;
    if(same) for(unsigned i=0;i<sizeof(expected);++i) if(name[i]!=expected[i]) same=0;
    if(parent_port && same && checked_caller(__builtin_return_address(0))) {
        int result=xsim_bootstrap_legacy_lookup(parent_port,name,port);
        printf("Original SimHIDSystem host registration lookup: parent=%u result=%d port=%u\n",
               parent_port,result,port?*port:0); fflush(0);
        return result;
    }
    return original(bootstrap,name,port);
}
