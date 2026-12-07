/* The server owns actual root/no-profile state and delegated fork state.
 * Unsupported requests keep their negative Darwin errno. No profile installs
 * or policy grants are manufactured in the client. */
#include "sandbox.h"
extern int xsim_sandbox_rpc(uint32_t,uint64_t,int32_t,uint64_t,uint64_t,int32_t,uint64_t *);
extern long __linux_syscall(long,long,long,long,long,long,long);
enum { L_CLOSE=3,L_POLL=7,L_SOCKETPAIR=53,L_SENDTO=44,L_RECVFROM=45,L_NANOSLEEP=35,
       SOCK_SEQPACKET=5,SOCK_CLOEXEC=02000000,MSG_NOSIGNAL=0x4000 };
static long call(long n,long a,long b,long c,long d,long e,long f)
{return __linux_syscall(n,a,b,c,d,e,f);}
static int rpc(unsigned operation,uint64_t policy,int request,uint64_t address,uint64_t token,int pid,uint64_t *value)
{
    int result=xsim_sandbox_rpc(operation,policy,request,address,token,pid,value);
    return result==-32 || result==-70 || result==-74 || result>0 || result < -1000 ? -5:result;
}
long xsim_sys_sandbox_ms(const char *policy,int request,void *argument)
{
    uint64_t value=0;
    return rpc(0,(uintptr_t)policy,request,(uintptr_t)argument,0,0,&value);
}
static struct {int read,write,active;} gates[32];
void xsim_sandbox_fork_prepare(struct xsim_sandbox_fork *state)
{
    *state=(struct xsim_sandbox_fork){.gate={-1,-1},.slot=-1};
    if(rpc(1,0,0,0,0,0,&state->token))state->token=0;
}
void xsim_sandbox_fork_arm(struct xsim_sandbox_fork *state)
{
    if(!state->token)return;
    for(unsigned i=0;i<32;i++)if(!gates[i].active) {
        if(call(L_SOCKETPAIR,1,SOCK_SEQPACKET|SOCK_CLOEXEC,0,(uintptr_t)state->gate,0,0)<0)return;
        gates[i].read=state->gate[0];gates[i].write=state->gate[1];gates[i].active=1;state->slot=(int)i;return;
    }
}
void xsim_sandbox_fork_after(struct xsim_sandbox_fork *state,long result)
{
    if(!result)for(int i=0;i<32;i++)if(gates[i].active && i!=state->slot) {
        if(gates[i].read>=0)call(L_CLOSE,gates[i].read,0,0,0,0,0);
        if(gates[i].write>=0)call(L_CLOSE,gates[i].write,0,0,0,0,0);
        gates[i].active=0;
    }
    if(state->slot<0)return;
    int end=result>0?0:result==0?1:-1;
    if(end>=0) {
        call(L_CLOSE,state->gate[end],0,0,0,0,0);state->gate[end]=-1;
        if(end==0)gates[state->slot].read=-1;else gates[state->slot].write=-1;
    }
}
void xsim_sandbox_fork_retire(struct xsim_sandbox_fork *state)
{
    if(state->slot<0)return;
    if(state->gate[0]>=0)call(L_CLOSE,state->gate[0],0,0,0,0,0);
    if(state->gate[1]>=0)call(L_CLOSE,state->gate[1],0,0,0,0,0);
    gates[state->slot].active=0;
}
void xsim_sandbox_fork_finish(struct xsim_sandbox_fork *state,long fork_result)
{
    if(!state->token)return;
    uint64_t ignored=0;
    if(fork_result<0 || state->slot<0) {
        rpc(4,0,0,0,state->token,0,&ignored);return;
    }
    if(fork_result>0) {
        int status=-3;
        /* Original child checkin happens before its raw fork returns. Preserve
         * libc's later fork_wait semaphore; do not consume it here. */
        for(unsigned attempt=0;attempt<1000;attempt++) {
            status=rpc(2,0,0,0,state->token,(int)fork_result,&ignored);
            if(status!=-3)break;
            struct {long seconds,nanoseconds;} delay={0,1000000};
            call(L_NANOSLEEP,(uintptr_t)&delay,0,0,0,0,0);
        }
        long sent=call(L_SENDTO,state->gate[1],(uintptr_t)&status,sizeof(status),MSG_NOSIGNAL,0,0);
        if(status || sent!=(long)sizeof(status))rpc(4,0,0,0,state->token,0,&ignored);
    } else {
        struct {int fd;short events,revents;} pollfd={state->gate[0],1,0};
        long ready=call(L_POLL,(uintptr_t)&pollfd,1,3000,0,0,0);
        int status=-5;
        long received=ready>0?call(L_RECVFROM,state->gate[0],(uintptr_t)&status,sizeof(status),0,0,0):-1;
        if(received==(long)sizeof(status) && !status)rpc(3,0,0,0,state->token,0,&ignored);
        /* EOF, timeout and refused admission preserve UNKNOWN. Fork's actual
         * return is untouched; later unsupported queries report the boundary. */
    }
}
