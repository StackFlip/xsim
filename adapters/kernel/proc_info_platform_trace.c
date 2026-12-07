/* Diagnostic wrapper around the authenticated v66 object. No guest reads. */
#include <stdint.h>
extern long __linux_syscall(long,long,long,long,long,long,long);
extern long xsim_retained_proc_info(uint32_t,int32_t,uint32_t,uint64_t,void *,int32_t);
static uint64_t sequence;
static char *literal(char *p,const char *s){while(*s)*p++=*s++;return p;}
static char *number(char *p,uint64_t n,unsigned base){char b[32];unsigned i=0;do{b[i++]="0123456789abcdef"[n%base];n/=base;}while(n);while(i)*p++=b[--i];return p;}
static char *signed_number(char *p,long n){if(n<0){*p++='-';return number(p,0-(uint64_t)n,10);}return number(p,(uint64_t)n,10);}
static void event(const char *phase,uint64_t seq,long host,long tid,uintptr_t pc,uint32_t call,int32_t pid,uint32_t flavor,uint64_t arg,void *buffer,int32_t size,long result){
    long ts[2]={0,0};long clock_result=__linux_syscall(228,1,(long)ts,0,0,0,0);
    char line[512],*p=line;
    p=literal(p,"XSIM_PROC_PLATFORM phase=");p=literal(p,phase);
#define U(k,v,b) p=literal(p," " k "=");p=number(p,(uint64_t)(v),b)
#define S(k,v) p=literal(p," " k "=");p=signed_number(p,(long)(v))
    U("seq",seq,10);S("host_pid",host);S("host_tid",tid);S("clock_result",clock_result);S("mono_sec",ts[0]);S("mono_nsec",ts[1]);U("caller_pc",pc,16);
    U("call",call,10);S("pid",pid);U("flavor",flavor,10);U("arg",arg,16);U("buffer",(uintptr_t)buffer,16);S("size",size);
    if(phase[0]=='e'&&phase[1]=='x'){S("result",result);}
    *p++='\n';
    /* A single bounded raw write, no stdio lock/errno or output-pointer access. */
    (void)__linux_syscall(1,2,(long)line,p-line,0,0,0);
#undef U
#undef S
}
long xsim_sys_proc_info(uint32_t call,int32_t pid,uint32_t flavor,uint64_t arg,void *buffer,int32_t size){
    if(call!=2||flavor!=30)return xsim_retained_proc_info(call,pid,flavor,arg,buffer,size);
    uint64_t seq=__atomic_add_fetch(&sequence,1,__ATOMIC_RELAXED);
    long host=__linux_syscall(39,0,0,0,0,0,0),tid=__linux_syscall(186,0,0,0,0,0,0);
    uintptr_t pc=(uintptr_t)__builtin_return_address(0);
    event("entry",seq,host,tid,pc,call,pid,flavor,arg,buffer,size,0);
    long result=xsim_retained_proc_info(call,pid,flavor,arg,buffer,size);
    event("exit",seq,host,tid,pc,call,pid,flavor,arg,buffer,size,result);
    return result;
}
