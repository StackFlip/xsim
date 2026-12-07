/* Translate the modern packed Mach message ABI to Darling's real Mach trap.
 * Scalar messages and vectors preserve send/receive dispositions,
 * separate buffers, descriptor counts, timeout, priority and retry behavior.
 * Auxiliary vectors travel through a private task-validated MIG trap to the
 * real ipc_kmsg queue; the kernel owns their copyin/copyout and lifetime.
 */
#include "mach_msg2.h"

extern int mach_msg_overwrite_trap(void *,uint32_t,uint32_t,uint32_t,
                                  uint32_t,uint32_t,uint32_t,void *,uint32_t);
extern int __linux_syscall(int,long,long,long,long,long,long);
extern int xsim_mach_msg_aux_transport(void *,uint32_t,uint32_t,uint32_t,uint32_t,
    uint32_t,uint32_t,void *,void *,uint32_t,void *,uint32_t);

enum {
    SEND=1, RECEIVE=2, SEND_INTERRUPT=0x40, RECEIVE_INTERRUPT=0x400,
    SYNC_WAIT=0x4000, COMPLEX=0x80000000u,
    INVALID_SEND_DATA=0x10000002, TOO_SMALL=0x10000008,
    INVALID_SEND_OPTIONS=0x10000013, INVALID_RECEIVE_ARGS=0x10004013,
    INVALID_RECEIVE_DATA=0x10004008,
    SEND_INTERRUPTED=0x10000007, RECEIVE_INTERRUPTED=0x10004005,
    AUX_TOO_SMALL=0x10000018, AUX_TOO_LARGE=0x10000019,
};

#define VECTOR (1ULL<<32)
#define ROUTING_HINTS (14ULL<<32) /* KOBJECT_CALL, MQ_CALL and SEND_ANY */

static int copy_memory(void *destination,const void *source,unsigned long length,int write_remote) {
    struct {void *base;unsigned long length;} local={write_remote?(void *)source:destination,length},
        remote={write_remote?destination:(void *)source,length};
    int pid=__linux_syscall(39,0,0,0,0,0,0);
    int result=__linux_syscall(write_remote?311:310,pid,(long)&local,1,(long)&remote,1,0);
    return result==(int)length;
}

int mach_msg2_internal(void *data, uint64_t options, uint64_t bits_and_send_size,
                       uint64_t remote_and_local, uint64_t voucher_and_id,
                       uint64_t descriptors_and_receive_port,
                       uint64_t receive_size_and_priority, uint64_t timeout) {
    if (options&~(0xffffffffULL|VECTOR|ROUTING_HINTS)) {
        return options&SEND ? INVALID_SEND_OPTIONS : INVALID_RECEIVE_ARGS;
    }
    if (!(options&(SEND|RECEIVE))) return 0;
    if (!data) return options&SEND ? INVALID_SEND_DATA : INVALID_RECEIVE_ARGS;
    struct xsim_mach_header *message=data;
    void *receive_message=data;
    void *receive_auxiliary=0;
    void *send_auxiliary=0;
    uint32_t send_auxiliary_size=0,receive_auxiliary_size=0;
    uint32_t send_size=(uint32_t)(bits_and_send_size>>32);
    uint32_t receive_size=(uint32_t)receive_size_and_priority;
    if (options&VECTOR) {
        unsigned int count=0;
        if (options&SEND) {
            if (!send_size) return TOO_SMALL;
            if (send_size>2) return INVALID_SEND_DATA;
            count=send_size;
        }
        if (options&RECEIVE) {
            if (!receive_size || receive_size>2) return INVALID_RECEIVE_ARGS;
            if (receive_size>count) count=receive_size;
        }
        struct xsim_mach_vector vectors[2]={0};
        if (!copy_memory(vectors,data,count*sizeof(*vectors),0))
            return options&SEND ? INVALID_SEND_DATA : INVALID_RECEIVE_ARGS;
        if ((options&SEND) && send_size==2) {
            send_auxiliary_size=vectors[1].send_size;
            send_auxiliary=(void *)(uintptr_t)vectors[1].data;
            if (send_auxiliary_size && !send_auxiliary) return INVALID_SEND_DATA;
            if (send_auxiliary_size && send_auxiliary_size<8) return AUX_TOO_SMALL;
            if (send_auxiliary_size>1024) return AUX_TOO_LARGE;
        }
        if ((options&RECEIVE) && receive_size==2) {
            receive_auxiliary=(void *)(uintptr_t)(vectors[1].receive_address ?
                vectors[1].receive_address:vectors[1].data);
            if (!receive_auxiliary || vectors[1].receive_size<8) return INVALID_RECEIVE_ARGS;
            receive_auxiliary_size=vectors[1].receive_size;
        }
        message=(void *)(uintptr_t)vectors[0].data;
        receive_message=(void *)(uintptr_t)(vectors[0].receive_address ?
                                             vectors[0].receive_address : vectors[0].data);
        send_size=vectors[0].send_size;
        receive_size=vectors[0].receive_size;
    }
    if (options&SEND) {
        if (!message) return INVALID_SEND_DATA;
        if (send_size<sizeof(*message)) return TOO_SMALL;
        uint32_t bits=(uint32_t)bits_and_send_size;
        if ((bits&COMPLEX) && send_size<sizeof(*message)+sizeof(uint32_t)) {
            return TOO_SMALL;
        }
        struct xsim_mach_header header={bits,send_size,(uint32_t)remote_and_local,
                   (uint32_t)(remote_and_local>>32),(uint32_t)voucher_and_id,
                   (int32_t)(voucher_and_id>>32)};
        if (!copy_memory(message,&header,sizeof(header),1)) return INVALID_SEND_DATA;
        if (bits&COMPLEX) {
            uint32_t count=(uint32_t)descriptors_and_receive_port;
            if (!copy_memory(message+1,&count,sizeof(count),1)) return INVALID_SEND_DATA;
        }
    }
    if ((options&RECEIVE) && !receive_message) return INVALID_RECEIVE_ARGS;
    uint32_t flags=(uint32_t)options&~(SEND_INTERRUPT|RECEIVE_INTERRUPT);
    uint32_t receive_port=(uint32_t)(descriptors_and_receive_port>>32);
    uint32_t priority=(uint32_t)(receive_size_and_priority>>32);
    int has_auxiliary=send_auxiliary_size||receive_auxiliary_size;
#define TRAP(sz) (has_auxiliary ? xsim_mach_msg_aux_transport(message,flags,sz,receive_size, \
    receive_port,(uint32_t)timeout,priority,receive_message,send_auxiliary, \
    (flags&SEND)?send_auxiliary_size:0,receive_auxiliary,receive_auxiliary_size) : \
    mach_msg_overwrite_trap(message,flags,sz,receive_size,receive_port, \
    (uint32_t)timeout,priority,receive_message,0))
    int result=TRAP(send_size);
    while (result==SEND_INTERRUPTED && !(options&SEND_INTERRUPT)) {
        result=TRAP(send_size);
    }
    if (result==RECEIVE_INTERRUPTED && !(options&RECEIVE_INTERRUPT)) {
        if ((flags&(SEND|RECEIVE))==(SEND|RECEIVE)) flags&=~SYNC_WAIT;
        flags&=~SEND;
        do {
            result=TRAP(0);
        } while (result==RECEIVE_INTERRUPTED);
    }
#undef TRAP
    return result;
}
