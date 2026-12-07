/* Registry-backed identity queries and proc_info(7). Other behavior remains
 * in the checked original raw implementation, including timed OFD changes. */
#include <stdint.h>
extern long __linux_syscall(long,long,long,long,long,long,long);
extern int getpid(void);
extern uint32_t mach_task_self_,mig_get_reply_port(void);
extern void mig_put_reply_port(uint32_t),mig_dealloc_reply_port(uint32_t);
extern int mach_msg(void *,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t);
extern void mach_msg_destroy(void *);
struct header{uint32_t bits,size,remote,local,voucher;int32_t id;};
#pragma pack(push,4)
struct request{struct header header;unsigned char ndr[8];int32_t pid;uint64_t address;int32_t size;};
struct terminate_request{struct header header;unsigned char ndr[8];int32_t pid;};
struct reply{struct header header;unsigned char ndr[8];int32_t code,result;};
#pragma pack(pop)
_Static_assert(sizeof(struct request)==48,"unique-info MIG request");
_Static_assert(sizeof(struct reply)==40,"unique-info MIG reply");
#ifndef XSIM_PROC_INFO_POINTER_DELTA
#error build against a checked original proc_info implementation
#endif
long xsim_sys_proc_info(uint32_t call,int32_t pid,uint32_t flavor,uint64_t arg,void *buffer,int32_t size)
{
    if(call!=7&&(call!=2||(flavor!=30&&flavor!=13&&(flavor!=17||pid!=getpid())))){
        long (*original)(uint32_t,int32_t,uint32_t,uint64_t,void *,int32_t)=
            (void *)((uintptr_t)(void *)__linux_syscall+(intptr_t)XSIM_PROC_INFO_POINTER_DELTA);
        return original(call,pid,flavor,arg,buffer,size);
    }
    union{struct request request;struct terminate_request terminate;struct reply reply;unsigned char bytes[128];} message={0};
    uint32_t reply=mig_get_reply_port();
    int32_t routine=call==7?716211:(flavor==30?716213:(flavor==13?716208:716206));
    uint32_t request_size=call==7?sizeof(struct terminate_request):sizeof(struct request);
    message.request.header=(struct header){19|(21<<8),request_size,mach_task_self_,reply,0,routine};
    message.request.ndr[4]=1;message.request.pid=pid;
    message.request.address=(uint64_t)(uintptr_t)buffer;message.request.size=size;
    int result=mach_msg(&message,1|2,request_size,sizeof(message),reply,0,0);
    if(result){
        if(result==0x10000002||result==0x10000003||result==0x10000010)mig_put_reply_port(reply);
        else mig_dealloc_reply_port(reply);
        return -5;
    }
    if(message.reply.header.id!=routine+100||message.reply.header.remote||
       (message.reply.header.bits&0x80000000U)||message.reply.header.size!=40||
       message.reply.ndr[4]!=1||message.reply.code){mach_msg_destroy(&message);return -5;}
    return message.reply.result;
}
