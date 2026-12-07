/* Public activity IDs come from XNU's actual server-wide range allocator.
 * The private MIG transport passes the original count/output address through
 * to the calling task; it neither invents IDs nor copies success locally. */
#include <stdint.h>

struct header {uint32_t bits,size,remote,local,voucher;int32_t id;};
#pragma pack(push,4)
struct request {struct header header;unsigned char ndr[8];uint32_t target;int32_t count;uint64_t address;};
struct reply {struct header header;unsigned char ndr[8];int32_t result;};
#pragma pack(pop)
_Static_assert(sizeof(struct request)==48,"activity MIG request ABI");
_Static_assert(sizeof(struct reply)==36,"activity MIG reply ABI");
extern uint32_t mach_task_self_,mig_get_reply_port(void);
extern void mig_put_reply_port(uint32_t),mig_dealloc_reply_port(uint32_t);
extern int mach_msg(void *,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t);
extern void mach_msg_destroy(void *);

int xsim_mach_generate_activity_id(uint32_t target,int count,uint64_t *activity_id)
{
    union {struct request request;struct reply reply;unsigned char bytes[128];} message={0};
    uint32_t reply=mig_get_reply_port();
    message.request.header=(struct header){19|(21<<8),48,mach_task_self_,reply,0,716205};
    message.request.ndr[4]=1;
    message.request.target=target;message.request.count=count;
    message.request.address=(uint64_t)(uintptr_t)activity_id;
    int result=mach_msg(&message,1|2,48,sizeof(message),reply,0,0);
    if (result) {
        if (result==0x10000002 || result==0x10000003 || result==0x10000010) mig_put_reply_port(reply);
        else mig_dealloc_reply_port(reply);
        return result;
    }
    if (message.reply.header.id!=716305) {
        result=message.reply.header.id==71 ? -308:-301;
    } else if (message.reply.header.bits&0x80000000U || message.reply.header.remote ||
        message.reply.header.size!=36 || message.reply.ndr[4]!=1) result=-300;
    else return message.reply.result;
    mach_msg_destroy(&message);
    return result;
}
