#ifndef XSIM_FILESYSTEM_PRIVATE_DISPATCH_H
#define XSIM_FILESYSTEM_PRIVATE_DISPATCH_H
#include <stddef.h>
#include <stdint.h>
/* Authored raw BSD boundary. These return negative Darwin errno, never errno.
 * ABI 0 is legacy LP64, ABI 1 is stat64/$INODE64. */
long xsim_identity_statat(int directory,const char *path,void *output,int flags,int abi);
long xsim_identity_fstat(int fd,void *output,int abi);
long xsim_identity_statfs(const char *path,void *output,int abi);
long xsim_identity_fstatfs(int fd,void *output,int abi);
long xsim_identity_getfsstat(void *output,size_t bytes,int flags,int abi);
long xsim_identity_fsgetpath(char *buf,size_t bufsize,const void *user_fsid,uint64_t objid);
#endif
