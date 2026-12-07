/* Private MIG transports original task addresses; actual ipc_kmsg owns bytes. */
#include <stdint.h>
struct header { uint32_t bits,size,remote,local,voucher; int32_t id; };
#pragma pack(push,4)
struct request {
    struct header header; unsigned char ndr[8]; uint64_t message;
    uint32_t option,send_size,receive_size,receive_port,timeout,priority;
    uint64_t receive_message,send_aux;
    uint32_t send_aux_size; uint64_t receive_aux; uint32_t receive_aux_size;
};
struct reply { struct header header; unsigned char ndr[8]; int32_t code,result; };
#pragma pack(pop)
_Static_assert(sizeof(struct request)==96,"auxiliary MIG request ABI");
_Static_assert(sizeof(struct reply)==40,"auxiliary MIG reply ABI");
extern uint32_t mach_task_self_,mig_get_reply_port(void);
extern void mig_put_reply_port(uint32_t),mig_dealloc_reply_port(uint32_t);
extern int mach_msg(void *,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t);
extern void mach_msg_destroy(void *);

int xsim_mach_msg_aux_transport(void* message,uint32_t option,uint32_t send_size,
    uint32_t receive_size,uint32_t receive_port,uint32_t timeout,uint32_t priority,
    void* receive_message,void* send_aux,uint32_t send_aux_size,
    void* receive_aux,uint32_t receive_aux_size)
{
    union {struct request request;struct reply reply;unsigned char bytes[128];} rpc={0};
    uint32_t port=mig_get_reply_port();
    rpc.request.header=(struct header){19|(21<<8),96,mach_task_self_,port,0,716207};
    rpc.request.ndr[4]=1;
    rpc.request.message=(uintptr_t)message;rpc.request.option=option;
    rpc.request.send_size=send_size;rpc.request.receive_size=receive_size;
    rpc.request.receive_port=receive_port;rpc.request.timeout=timeout;rpc.request.priority=priority;
    rpc.request.receive_message=(uintptr_t)receive_message;rpc.request.send_aux=(uintptr_t)send_aux;
    rpc.request.send_aux_size=send_aux_size;rpc.request.receive_aux=(uintptr_t)receive_aux;
    rpc.request.receive_aux_size=receive_aux_size;
    int result=mach_msg(&rpc,3,96,sizeof(rpc),port,0,0);
    if(result) {
        if(result==0x10000002||result==0x10000003||result==0x10000010)mig_put_reply_port(port);
        else mig_dealloc_reply_port(port);
        return result;
    }
    if(rpc.reply.header.id!=716307||rpc.reply.header.remote||
       (rpc.reply.header.bits&0x80000000U)||rpc.reply.header.size!=40||
       rpc.reply.ndr[4]!=1||rpc.reply.code) {mach_msg_destroy(&rpc);return 0x10000013;}
    return rpc.reply.result;
}
