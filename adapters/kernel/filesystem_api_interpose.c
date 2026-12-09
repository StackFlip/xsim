/* Optional public boundary for the authored producers. The build must emit one
 * tuple per distinct replacee address; 64 and $INODE64 are aliases on the pinned
 * host. Simulator canonical names use the 64-bit layout. Private direct calls
 * are outside this boundary until the authored dispatch is integrated. */
#include "filesystem_private_dispatch.h"
extern int *__error(void);
static int public_result(long value) {if(value<0){*__error()=(int)-value;return -1;}return (int)value;}
struct tuple {void *replacement,*original;};
#ifdef XSIM_SIMULATOR_PUBLIC
#define LEGACY_ABI 1
#else
#define LEGACY_ABI 0
#endif
#ifdef XSIM_DISABLE_PUBLIC_INTERPOSE
#define EMIT_TUPLE(name)
#else
#define EMIT_TUPLE(name) \
 __attribute__((used,section("__DATA,__interpose"))) \
 static const struct tuple pair_##name={(void *)xsim_identity_public_##name,(void *)original_##name};
#endif
#if defined(XSIM_ENUMERATION_PUBLIC_ONLY) && !defined(XSIM_SIMULATOR_PUBLIC)
#define EMIT_STAT_TUPLE(name)
#else
#define EMIT_STAT_TUPLE(name) EMIT_TUPLE(name)
#endif
#define WRAP_STAT(name,decl,body) \
 extern int original_##name decl __asm__("_" #name); \
 int xsim_identity_public_##name decl {return public_result(body);} \
 EMIT_STAT_TUPLE(name)
#define WRAP(name,decl,body) \
 extern int original_##name decl __asm__("_" #name); \
 int xsim_identity_public_##name decl {return public_result(body);} \
 EMIT_TUPLE(name)
WRAP_STAT(stat,(const char *p,void *b),xsim_identity_statat(-2,p,b,0,LEGACY_ABI))
WRAP_STAT(lstat,(const char *p,void *b),xsim_identity_statat(-2,p,b,0x20,LEGACY_ABI))
WRAP_STAT(fstat,(int f,void *b),xsim_identity_fstat(f,b,LEGACY_ABI))
WRAP_STAT(fstatat,(int f,const char *p,void *b,int flags),xsim_identity_statat(f,p,b,flags,LEGACY_ABI))
WRAP_STAT(statfs,(const char *p,void *b),xsim_identity_statfs(p,b,LEGACY_ABI))
WRAP_STAT(fstatfs,(int f,void *b),xsim_identity_fstatfs(f,b,LEGACY_ABI))
WRAP(getfsstat,(void *b,int n,int flags),xsim_identity_getfsstat(b,(size_t)n,flags,LEGACY_ABI))
#ifndef XSIM_SIMULATOR_PUBLIC
WRAP_STAT(stat64,(const char *p,void *b),xsim_identity_statat(-2,p,b,0,1))
WRAP_STAT(lstat64,(const char *p,void *b),xsim_identity_statat(-2,p,b,0x20,1))
WRAP_STAT(fstat64,(int f,void *b),xsim_identity_fstat(f,b,1))
WRAP_STAT(fstatat64,(int f,const char *p,void *b,int flags),xsim_identity_statat(f,p,b,flags,1))
WRAP_STAT(statfs64,(const char *p,void *b),xsim_identity_statfs(p,b,1))
WRAP_STAT(fstatfs64,(int f,void *b),xsim_identity_fstatfs(f,b,1))
WRAP(getfsstat64,(void *b,int n,int flags),xsim_identity_getfsstat(b,(size_t)n,flags,1))
#endif
/* The known CSI public metadata route. */
extern long xsim_sys_getattrlist(const char *,const void *,void *,size_t,unsigned long);
extern long xsim_sys_getattrlistat(int,const char *,const void *,void *,size_t,unsigned long);
extern long xsim_sys_fgetattrlist(int,const void *,void *,size_t,unsigned long);
WRAP(getattrlist,(const char *p,const void *a,void *b,size_t n,unsigned long o),xsim_sys_getattrlist(p,a,b,n,o))
WRAP(getattrlistat,(int f,const char *p,const void *a,void *b,size_t n,unsigned long o),xsim_sys_getattrlistat(f,p,a,b,n,o))
WRAP(fgetattrlist,(int f,const void *a,void *b,size_t n,unsigned long o),xsim_sys_fgetattrlist(f,a,b,n,o))
extern long original_fsgetpath(char *,size_t,const void *,uint64_t) __asm__("_fsgetpath");
long xsim_identity_public_fsgetpath(char *b,size_t n,const void *fsid,uint64_t objid) {
 long value=xsim_identity_fsgetpath(b,n,fsid,objid);
 if(value<0){*__error()=(int)-value;return -1;}
 return value;
}
EMIT_TUPLE(fsgetpath)
#if defined(XSIM_SIMULATOR_PUBLIC) && (!defined(XSIM_DISABLE_PUBLIC_INTERPOSE) || defined(XSIM_TEST_STATX_NP))
#define WRAP_STATX_PATH(name,atflags) \
 extern int original_##name(const char *,void *,void *) __asm__("_" #name); \
 int xsim_identity_public_##name(const char *p,void *b,void *fsec){ \
  if(!fsec)return public_result(xsim_identity_statat(-2,p,b,(atflags),LEGACY_ABI)); \
  int rc=original_##name(p,b,fsec); \
  if(rc!=0)return rc; \
  return b?public_result(xsim_identity_statat(-2,p,b,(atflags),LEGACY_ABI)):0; \
 } \
 EMIT_STAT_TUPLE(name)
WRAP_STATX_PATH(statx_np,0)
WRAP_STATX_PATH(lstatx_np,0x20)
extern int original_fstatx_np(int,void *,void *) __asm__("_fstatx_np");
int xsim_identity_public_fstatx_np(int f,void *b,void *fsec){
 if(!fsec)return public_result(xsim_identity_fstat(f,b,LEGACY_ABI));
 int rc=original_fstatx_np(f,b,fsec);
 if(rc!=0)return rc;
 return b?public_result(xsim_identity_fstat(f,b,LEGACY_ABI)):0;
}
EMIT_STAT_TUPLE(fstatx_np)
#endif
