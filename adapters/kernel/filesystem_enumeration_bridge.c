/* Simulator canonical getfsstat has the INODE64 layout (2168 byte records).
 * Override the authored bridge's reexport, before Apple's resolver selects the
 * host raw syscall. Keep all descriptor/epoch/table refusals in the producer. */
#include <stddef.h>
#include <stdint.h>
extern long xsim_identity_getfsstat(void *,size_t,int,int);
extern long xsim_identity_fstat(int,void *,int);
extern int *__error(void);
int getfsstat(void *buffer,int bytes,int flags)
{
    long result=xsim_identity_getfsstat(buffer,(size_t)bytes,flags,1);
    if(result<0){*__error()=(int)-result;return -1;}
    return (int)result;
}
/* The Simulator's canonical fstat is INODE64, just like its root FSID
 * consumer. Define it here before the original shim's reexport can forward
 * to host syscall339. The producer pins the real descriptor and supplies
 * the entire checked144-byte record; this boundary only converts errno. */
int fstat(int fd,void *buffer)
{
    long result=xsim_identity_fstat(fd,buffer,1);
    if(result<0){*__error()=(int)-result;return -1;}
    return (int)result;
}
/* Keep the path and descriptor stat families in one device namespace.
 * Libc getcwd verifies F_GETPATH with stat and its fallback compares all four.
 */
extern long xsim_identity_statat(int,const char *,void *,int,int);
static int path_stat_result(long result)
{
    if(result<0){*__error()=(int)-result;return -1;}
    return (int)result;
}
int stat(const char *path,void *buffer)
{
    return path_stat_result(xsim_identity_statat(-2,path,buffer,0,1));
}
int lstat(const char *path,void *buffer)
{
    return path_stat_result(xsim_identity_statat(-2,path,buffer,0x20,1));
}
int fstatat(int fd,const char *path,void *buffer,int flags)
{
    return path_stat_result(xsim_identity_statat(fd,path,buffer,flags,1));
}
/* Canonical Simulator count ABI; the producer owns cookies and record copyout.
 * Preserve options0 from InstalledContentLibrary's catalog scanner (0x3fb4).
 * XNU enables extended mode inside bulk, not at this public ABI boundary.
 * Negative syscall errors become -1/__error. Per-entry errors remain in
 * their records and the public return remains the copied record count. */
struct xsim_attrs;
extern long xsim_sys_getattrlistbulk(int,const struct xsim_attrs *,void *,size_t,uint64_t);
int getattrlistbulk(int fd,const void *attributes,void *buffer,size_t bytes,
                   uint64_t options)
{
    long result=xsim_sys_getattrlistbulk(fd,attributes,buffer,bytes,options);
    if(result<0){*__error()=(int)-result;return -1;}
    return (int)result;
}
