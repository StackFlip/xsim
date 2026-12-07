/* STATUS only. The server owns actual target, current-main policy, audit-token
 * copyin and checked four-byte copyout. This client never invents flags or
 * dereferences a guest pointer. Results are negative Darwin errno.
 */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
extern int xsim_csops_status_rpc(int32_t,uint32_t,uint64_t,uint64_t,uint64_t,bool);
/* Internal authenticated self-invalidation request, before a new writable
 * transition. It grants no status and uses the existing frozen RPC envelope. */
long xsim_signing_prepare_write(uint64_t address,uint64_t size)
{return xsim_csops_status_rpc(0,0x58535752U,address,size,0,false);}
static long status(int32_t pid,uint32_t operation,void *output,size_t size,const void *audit,bool with_audit)
{
    int result=xsim_csops_status_rpc(pid,operation,(uintptr_t)output,size,(uintptr_t)audit,with_audit);
    return result>0 || result < -1000 || result==-32 || result==-70 || result==-74 ? -5:result;
}
long xsim_sys_csops(int32_t pid,uint32_t operation,void *output,size_t size)
{return status(pid,operation,output,size,NULL,false);}
long xsim_sys_csops_audittoken(int32_t pid,uint32_t operation,void *output,size_t size,const void *audit)
{return status(pid,operation,output,size,audit,true);}
