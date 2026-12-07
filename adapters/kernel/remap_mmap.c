#include <stdint.h>
extern long __linux_syscall(long,long,long,long,long,long,long);
#include "remap_mmap.h"
/* The checked Darling _linux_syscall call site has the syscall number as
 * argument seven. Its first six arguments are mmap's unmodified arguments.
 */
long xsim_s2c_remap_mmap(long address,long size,long prot,long flags,long fd,long offset)
{
    return xsim_remap_mmap(address,size,prot,flags,fd,offset);
}
