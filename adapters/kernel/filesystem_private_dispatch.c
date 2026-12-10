/* Descriptor-pinned producers. XNU stat.h:167-183,209-237 and mount.h:114-172
 * define the two LP64 layouts. No Apple implementation or table is modified.
 * An authored build must route its private dispatch explicitly to these names.
 */
#include "filesystem_private_dispatch.h"
#include "filesystem_identity.h"
#include <stdint.h>
#include <limits.h>
extern long __linux_syscall(int,long,long,long,long,long,long);
extern void *malloc(size_t);
extern void free(void *);
struct times {int64_t sec,nano;};
struct sx_time {int64_t sec;uint32_t nano,pad;};
struct sx {
 uint32_t mask,blksize;uint64_t attrs;uint32_t links,uid,gid;uint16_t mode,pad;
 uint64_t ino,size,blocks,attrs_mask;struct sx_time atime,btime,ctime,mtime;
 uint32_t rmajor,rminor,major,minor;uint64_t mount_id,rest[13];
};
struct stat64_record {
 uint32_t dev;uint16_t mode,links;uint64_t ino;uint32_t uid,gid,rdev;
 struct times access,modify,change,birth;int64_t size,blocks;int32_t blksize;
 uint32_t flags,gen,spare;int64_t reserved[2];
};
struct stat_record {
 uint32_t dev,ino;uint16_t mode,links;uint32_t uid,gid,rdev;
 struct times access,modify,change;int64_t size,blocks;int32_t blksize;
 uint32_t flags,gen,spare;int64_t reserved[2];
};
struct fs64_record {
 uint32_t bsize;int32_t iosize;uint64_t blocks,bfree,bavail,files,ffree;
 uint32_t fsid[2],owner,type,flags,subtype;char typename[16],on[1024],from[1024];uint32_t reserved[8];
};
struct fs_record {
 int16_t otype,oflags;int64_t bsize,iosize,blocks,bfree,bavail,files,ffree;
 uint32_t fsid[2],owner;int16_t reserved1,type;int64_t flags,reserved2[2];
 char typename[16],on[90],from[90],reserved3;int64_t reserved4[4];
};
_Static_assert(sizeof(struct sx)==256,"statx");
_Static_assert(sizeof(struct stat64_record)==144,"stat64");
_Static_assert(sizeof(struct stat_record)==120,"legacy stat");
_Static_assert(sizeof(struct fs64_record)==2168,"statfs64");
_Static_assert(sizeof(struct fs_record)==336,"legacy statfs");
struct path_args {char path[4096];unsigned flags;int directory;};
static int translate(int result) {
 int (*fn)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ERRNO_POINTER_DELTA);
 return fn(result);
}
static int copy(void *out,const void *in,size_t n,int write) {
 struct {void *p;size_t n;} local={write?(void *)in:out,n}, remote={write?out:(void *)in,n};
 int pid=__linux_syscall(39,0,0,0,0,0,0);
 return __linux_syscall(write?311:310,pid,(long)&local,1,(long)&remote,1,0)==(int)n?0:-14;
}
static int pin(int directory,const char *path,int nofollow) {
 struct path_args args;size_t i;
 if(!path)return -14;
 for(i=0;i<4096;) {
  size_t n=4096-(((uintptr_t)path+i)&4095);
  if(n>4096-i)n=4096-i;
  if(copy(args.path+i,path+i,n,0))return -14;
  size_t j=0;
  for(;j<n;j++)if(!args.path[i+j])break;
  if(j<n){i+=j;break;}
  i+=n;
 }
 if(i>=4096)return -63;
 if(!i)return -2;
 int (*atfd)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ATFD_POINTER_DELTA);
 int (*expand)(void *)=(void *)((uintptr_t)&__linux_syscall+XSIM_VCHROOT_POINTER_DELTA);
 args.directory=atfd(directory);args.flags=nofollow?0:1;
 if(args.path[0]!='/' && args.directory!=-100 && __linux_syscall(72,args.directory,1,0,0,0,0)<0)return -9;
 int rc=expand(&args);if(rc<0)return translate(rc);
 rc=__linux_syscall(257,args.directory,(long)args.path,0x280000|(nofollow?0x20000:0),0,0,0);
 return rc<0?translate(rc):rc;
}
static int sx(int fd,struct sx *s) {
 int rc=__linux_syscall(332,fd,(long)"",0x1100,0x1fff,(long)s,0);
 return rc<0?translate(rc):0;
}
static struct times time_value(struct sx_time t) {struct times r={t.sec,t.nano};return r;}
static long stat_fd(int fd,void *output,int abi) {
 struct sx s={0};uint32_t pair[2];int rc=sx(fd,&s);
 if(rc)return rc;
 if((s.mask&0x7ff)!=0x7ff)return -45;
 if(s.links>65535 || s.rmajor>255 || s.rminor>0xffffff || s.blksize>INT32_MAX)return -84;
 if(s.size>INT64_MAX || s.blocks>INT64_MAX)return -84;
 rc=xsim_filesystem_identity(fd,pair);if(rc)return rc;
 struct stat64_record r={0};r.dev=pair[0];r.mode=s.mode;r.links=(uint16_t)s.links;r.ino=s.ino;
 r.uid=s.uid;r.gid=s.gid;r.rdev=(s.rmajor<<24)|s.rminor;
 r.access=time_value(s.atime);r.modify=time_value(s.mtime);r.change=time_value(s.ctime);
 if(s.mask&0x800)r.birth=time_value(s.btime);
 r.size=(int64_t)s.size;r.blocks=(int64_t)s.blocks;r.blksize=(int32_t)s.blksize;
 if(abi==1)return copy(output,&r,sizeof(r),1);
 if(abi!=0)return -22;
 if(s.ino>UINT32_MAX)return -84;
 struct stat_record old={0};old.dev=r.dev;old.ino=(uint32_t)r.ino;old.mode=r.mode;old.links=r.links;
 old.uid=r.uid;old.gid=r.gid;old.rdev=r.rdev;old.access=r.access;old.modify=r.modify;old.change=r.change;
 old.size=r.size;old.blocks=r.blocks;old.blksize=r.blksize;
 return copy(output,&old,sizeof(old),1);
}
long xsim_identity_statat(int directory,const char *path,void *output,int flags,int abi) {
 if(flags&~0x20)return -45;
 int fd=pin(directory,path,flags&0x20);if(fd<0)return fd;
 long rc=stat_fd(fd,output,abi);__linux_syscall(3,fd,0,0,0,0,0);return rc;
}
long xsim_identity_fstat(int fd,void *output,int abi) {
 int held=__linux_syscall(72,fd,1030,0,0,0,0);if(held<0)return translate(held);
 long rc=stat_fd(held,output,abi);__linux_syscall(3,held,0,0,0,0,0);return rc;
}

#define MOUNT_LIMIT (1024U*1024U)
static size_t length(const char *p) {size_t n=0;while(p[n])n++;return n;}
static int equal(const char *a,const char *b,size_t n) {for(size_t i=0;i<n;i++)if(a[i]!=b[i])return 0;return 1;}
static int mount_table(char **out,size_t *size) {
 char *p=malloc(MOUNT_LIMIT+1);if(!p)return -12;
 int fd=__linux_syscall(257,-100,(long)"/proc/self/mountinfo",0x80000,0,0,0);
 if(fd<0){free(p);return translate(fd);}
 size_t n=0;int error=0;
 while(n<MOUNT_LIMIT) {int rc=__linux_syscall(0,fd,(long)(p+n),MOUNT_LIMIT-n,0,0,0);
  if(rc<0){error=translate(rc);break;}if(!rc)break;n+=(size_t)rc;}
 __linux_syscall(3,fd,0,0,0,0,0);
 if(n==MOUNT_LIMIT)error=-84;
 if(error){free(p);return error;}p[n]=0;*out=p;*size=n;return 0;
}
static int unchanged(const char *before,size_t n) {
 char *after;size_t m;int rc=mount_table(&after,&m);if(rc)return rc;
 rc=(m==n && equal(before,after,n))?0:-70;free(after);return rc;
}
struct mount_row {uint64_t id;char root[4096],on[4096],from[4096],type[64];};
static int decode(char *out,size_t capacity,const char *start,const char *end) {
 size_t n=0;
 while(start<end) {
  unsigned c=(unsigned char)*start++;
  if(c=='\\') {
   if(end-start<3)return -5;
   c=0;for(unsigned i=0;i<3;i++){if(start[i]<'0'||start[i]>'7')return -5;c=(c<<3)|(unsigned)(start[i]-'0');}
   start+=3;if(!c || c>255)return -5;
  }
  if(n+1>=capacity)return -63;
  out[n++]=(char)c;
 }
 out[n]=0;return 0;
}
static int row(const char *start,const char *end,struct mount_row *r) {
 const char *token[128],*stop[128];size_t count=0;
 while(start<end) {
  if(count==128)return -84;
  while(start<end && *start==' ')start++;
  if(start==end)break;
  token[count]=start;
  while(start<end && *start!=' ')start++;
  stop[count++]=start;
 }
 if(count<10)return -5;
 r->id=0;
 for(const char *p=token[0];p<stop[0];p++) {
  if(*p<'0'||*p>'9'||r->id>(UINT64_MAX-9)/10)return -5;
  r->id=r->id*10+(unsigned)(*p-'0');
 }
 size_t dash=6;while(dash<count && !(stop[dash]-token[dash]==1 && *token[dash]=='-'))dash++;
 if(dash+3>=count)return -5;
 int rc=decode(r->root,sizeof(r->root),token[3],stop[3]);if(rc)return rc;
 rc=decode(r->on,sizeof(r->on),token[4],stop[4]);if(rc)return rc;
 rc=decode(r->type,sizeof(r->type),token[dash+1],stop[dash+1]);if(rc)return rc;
 return decode(r->from,sizeof(r->from),token[dash+2],stop[dash+2]);
}
/* A pathname-visible table excludes an attachment only with positive proof:
 * opening its recorded path reached a different mount in this same table,
 * whose mountpoint covers that path. Failed opens are never omissions.
 * This is narrower than XNU's global mount-object list. Bind aliases remain
 * separate rows when each path still reaches its own attachment. */
static int visible_row(const char *table,size_t n,const struct mount_row *r,uint64_t actual) {
 if(actual==r->id)return 1;
 int found=0,covered=0;
 for(const char *p=table;p<table+n;) {
  const char *end=p;while(end<table+n && *end!='\n')end++;
  struct mount_row other;int rc=row(p,end,&other);if(rc)return rc;
  if(other.id==actual) {
   found++;size_t m=length(other.on),k=length(r->on);
   covered=m<=k && equal(other.on,r->on,m) &&
    (m==k || (m==1 && other.on[0]=='/') || r->on[m]=='/');
  }
  p=end<table+n?end+1:end;
 }
 return found==1 && covered?0:-70;
}
static int namespace_name(char *out,size_t capacity,const char *in,int convert) {
 char scratch[4120]={0};size_t n=length(in);if(n>=4096)return -63;
 for(size_t i=0;i<=n;i++)scratch[i]=in[i];
 if(convert) {
  int (*fn)(void *)=(void *)((uintptr_t)&__linux_syscall+XSIM_UNEXPAND_POINTER_DELTA);
  int rc=fn(scratch);if(rc<0)return translate(rc);
 }
 n=length(scratch);if(n>=capacity)return -63;
 for(size_t i=0;i<=n;i++)out[i]=scratch[i];
 return 0;
}
/* XNU bsd/sys/mount.h:296-339 exported mount flags. */
#define XSIM_MNT_RDONLY      0x00000001U
#define XSIM_MNT_SYNCHRONOUS 0x00000002U
#define XSIM_MNT_NOEXEC      0x00000004U
#define XSIM_MNT_NOSUID      0x00000008U
#define XSIM_MNT_NODEV       0x00000010U
#define XSIM_MNT_LOCAL       0x00001000U
#define XSIM_MNT_NOATIME     0x10000000U

static int str_equal(const char *a,const char *b) {
 size_t i=0;
 while(a[i] && b[i]){if(a[i]!=b[i])return 0;i++;}
 return a[i]==b[i];
}
/* Truthful MNT_LOCAL classification from Linux statfs.f_type (<linux/magic.h>).
 * Network filesystems (NFS, CIFS, SMB2, 9P, remote FUSE) return 0. */
static int is_local_fs(uint64_t f_type,const char *fstype) {
 switch(f_type) {
  case 0xef53ULL:     /* EXT2/EXT3/EXT4_SUPER_MAGIC */
  case 0x9123683eULL: /* BTRFS_SUPER_MAGIC */
  case 0x58465342ULL: /* XFS_SUPER_MAGIC */
  case 0x01021994ULL: /* TMPFS_MAGIC */
  case 0x858458f6ULL: /* RAMFS_MAGIC */
  case 0x794c7630ULL: /* OVERLAYFS_SUPER_MAGIC */
  case 0xf2f52010ULL: /* F2FS_SUPER_MAGIC */
  case 0x73717368ULL: /* SQUASHFS_MAGIC */
  case 0xe0f5e1e2ULL: /* EROFS_SUPER_MAGIC_V1 */
  case 0x2fc12fc1ULL: /* ZFS_SUPER_MAGIC */
  case 0xca451a4eULL: /* BCACHEFS_SUPER_MAGIC */
  case 0x4d44ULL:     /* MSDOS_SUPER_MAGIC */
  case 0x2011bab0ULL: /* EXFAT_SUPER_MAGIC */
  case 0x482bULL:     /* HFSPLUS_SUPER_MAGIC */
  case 0x1cd1ULL:     /* DEVPTS_SUPER_MAGIC */
   return 1;
  case 0x65735546ULL: /* FUSE_SUPER_MAGIC: only local image-backed apfs-fuse */
   return str_equal(fstype,"fuse.apfs-fuse");
  default:
   return 0;
 }
}
static int fs_fd(int fd,const struct mount_row *r,struct fs64_record *out) {
 struct sx st={0};int rc=sx(fd,&st);if(rc)return rc;
 if(!(st.mask&0x1000) || st.mount_id!=r->id)return -70;
 uint64_t fs[15]={0};rc=__linux_syscall(138,fd,(long)fs,0,0,0,0);
 if(rc<0)return translate(rc);
 uint32_t pair[2];rc=xsim_filesystem_identity(fd,pair);if(rc)return rc;
 struct fs64_record value={0};
 if(fs[1]>INT32_MAX)return -84;
 value.bsize=(uint32_t)fs[1];value.iosize=(int32_t)fs[1];
 value.blocks=fs[2];value.bfree=fs[3];value.bavail=fs[4];value.files=fs[5];value.ffree=fs[6];
 value.fsid[0]=pair[0];value.fsid[1]=pair[1];
 value.flags=(fs[10]&0x1U?XSIM_MNT_RDONLY:0U)
  |(fs[10]&0x2U?XSIM_MNT_NOSUID:0U)
  |(fs[10]&0x4U?XSIM_MNT_NODEV:0U)
  |(fs[10]&0x8U?XSIM_MNT_NOEXEC:0U)
  |(fs[10]&0x10U?XSIM_MNT_SYNCHRONOUS:0U)
  |(fs[10]&0x400U?XSIM_MNT_NOATIME:0U)
  |(is_local_fs(fs[0],r->type)?XSIM_MNT_LOCAL:0U);
 rc=namespace_name(value.on,sizeof(value.on),r->on,1);if(rc)return rc;
 rc=namespace_name(value.from,sizeof(value.from),r->from,r->from[0]=='/');if(rc)return rc;
 rc=namespace_name(value.typename,sizeof(value.typename),r->type,0);if(rc)return rc;
 *out=value;return 0;
}
static int legacy_fs_error(const struct fs64_record *r) {
 if(length(r->on)>=90 || length(r->from)>=90)return -63;
 if(r->blocks>INT64_MAX || r->bfree>INT64_MAX || r->bavail>INT64_MAX || r->files>INT64_MAX || r->ffree>INT64_MAX)return -84;
 return 0;
}
static int pack_fs(void *output,const struct fs64_record *r,int abi) {
 if(abi==1)return copy(output,r,sizeof(*r),1);
 if(abi!=0)return -22;
 int rc=legacy_fs_error(r);if(rc)return rc;
 struct fs_record old={0};old.bsize=r->bsize;old.iosize=r->iosize;
 old.blocks=r->blocks;old.bfree=r->bfree;old.bavail=r->bavail;old.files=r->files;old.ffree=r->ffree;
 old.fsid[0]=r->fsid[0];old.fsid[1]=r->fsid[1];old.flags=r->flags;
 for(size_t i=0;i<16;i++)old.typename[i]=r->typename[i];
 for(size_t i=0;i<=length(r->on);i++)old.on[i]=r->on[i];
 for(size_t i=0;i<=length(r->from);i++)old.from[i]=r->from[i];
 return copy(output,&old,sizeof(old),1);
}
static long pack_fs_table(void *output,size_t bytes,const struct fs64_record *records,size_t count,int abi) {
 if(bytes>INT_MAX || (abi!=0 && abi!=1))return -22;
 size_t stride=abi?sizeof(struct fs64_record):sizeof(struct fs_record);
 size_t copied=output?(bytes/stride<count?bytes/stride:count):0;
 // Reject deterministic legacy conversion failures before copying any row.
 if(!abi)for(size_t i=0;i<copied;i++){int rc=legacy_fs_error(&records[i]);if(rc)return rc;}
 for(size_t i=0;i<copied;i++){int rc=pack_fs((char *)output+i*stride,&records[i],abi);if(rc)return rc;}
 return (long)(output?copied:count);
}
static long statfs_fd(int fd,void *output,int abi) {
 struct sx st={0};int rc=sx(fd,&st);if(rc)return rc;
 if(!(st.mask&0x1000))return -45;
 char *table;size_t n;rc=mount_table(&table,&n);if(rc)return rc;
 struct fs64_record packed={0};int found=0;
 for(const char *p=table;p<table+n;) {
  const char *end=p;while(end<table+n && *end!='\n')end++;
  struct mount_row r;rc=row(p,end,&r);if(rc)break;
  if(r.id==st.mount_id){found++;rc=fs_fd(fd,&r,&packed);if(rc)break;}
  p=end<table+n?end+1:end;
 }
 if(!rc && found!=1)rc=-70;
 if(!rc)rc=unchanged(table,n);
 free(table);return rc?rc:pack_fs(output,&packed,abi);
}
long xsim_identity_statfs(const char *path,void *output,int abi) {
 int fd=pin(-2,path,0);if(fd<0)return fd;
 long rc=statfs_fd(fd,output,abi);__linux_syscall(3,fd,0,0,0,0,0);return rc;
}
long xsim_identity_fstatfs(int fd,void *output,int abi) {
 int held=__linux_syscall(72,fd,1030,0,0,0,0);if(held<0)return translate(held);
 long rc=statfs_fd(held,output,abi);__linux_syscall(3,held,0,0,0,0,0);return rc;
}
long xsim_identity_getfsstat(void *output,size_t bytes,int flags,int abi) {
 if(bytes>INT_MAX || (flags!=1 && flags!=2) || (abi!=0 && abi!=1))return -22;
 char *table;size_t n;int rc=mount_table(&table,&n);if(rc)return rc;
 size_t count=0;for(size_t i=0;i<n;i++)if(table[i]=='\n')count++;
 if(count>4096){free(table);return -23;}
 struct fs64_record *records=malloc((count?count:1)*sizeof(*records));
 if(!records){free(table);return -12;}
 size_t index=0;
 for(const char *p=table;p<table+n;) {
  const char *end=p;while(end<table+n && *end!='\n')end++;
  struct mount_row r;rc=row(p,end,&r);if(rc)break;
  // Linux namespace lookup, without translating the already-Linux mount path.
  int fd=__linux_syscall(257,-100,(long)r.on,0x280000,0,0,0);
  if(fd<0){rc=translate(fd);break;}
  struct sx st={0};rc=sx(fd,&st);
  int visible=rc?rc:(!(st.mask&0x1000)?-45:visible_row(table,n,&r,st.mount_id));
  if(visible<0)rc=visible;
  else if(visible)rc=fs_fd(fd,&r,&records[index]);
  __linux_syscall(3,fd,0,0,0,0,0);
  if(rc)break;
  if(visible)index++;
  p=end<table+n?end+1:end;
 }
 if(!rc)rc=unchanged(table,n);
 free(table);
 // Unsupported rows fail the whole query, including count queries. No raw
 // IDs pass through; only positively covered rows are outside this domain.
 long result=rc?rc:pack_fs_table(output,bytes,records,index,abi);
 free(records);return result;
}
static int join_mount_suffix(const char *mount_on,const char *suffix,char out[4096]) {
 size_t mlen=length(mount_on),slen=length(suffix);
 if(mlen==1 && mount_on[0]=='/' && suffix[0]=='/') {
  if(slen>=4096)return -63;
  for(size_t i=0;i<=slen;i++)out[i]=suffix[i];
  return 0;
 }
 if(mlen+slen>=4096)return -63;
 for(size_t i=0;i<mlen;i++)out[i]=mount_on[i];
 for(size_t i=0;i<=slen;i++)out[mlen+i]=suffix[i];
 return 0;
}
static int join_mount_rel(const char *mount_on,const char *rel,size_t rlen,char out[4096]) {
 size_t mlen=length(mount_on);
 size_t prefix=(mlen==1 && mount_on[0]=='/')?1:mlen+1;
 if(prefix+rlen>=4096)return -63;
 if(!(mlen==1 && mount_on[0]=='/'))for(size_t i=0;i<mlen;i++)out[i]=mount_on[i];
 out[prefix-1]='/';
 for(size_t i=0;i<rlen;i++)out[prefix+i]=rel[i];
 out[prefix+rlen]=0;
 return 0;
}
static int verify_and_output_path(const struct mount_row *r,uint64_t objid,
                                  const char *linux_path,char *darwin_path,
                                  char *user_buf,size_t bufsize,long *out_result) {
 struct sx vst={0};
 int vrc=__linux_syscall(332,-100,(long)linux_path,0x100,0x1100,(long)&vst,0);
 if(vrc<0 || (vst.mask&0x1100)!=0x1100 || vst.ino!=objid || vst.mount_id!=r->id)
  return 0;
 int nrc=namespace_name(darwin_path,4096,linux_path,1);
 if(nrc<0){*out_result=nrc;return -1;}
 if(darwin_path[0]!='/') {
  static const char outside[]="/Volumes/SystemRoot";
  size_t olen=sizeof(outside)-1,llen=length(linux_path);
  if(olen+llen>=4096){*out_result=-63;return -1;}
  for(size_t i=0;i<olen;i++)darwin_path[i]=outside[i];
  for(size_t i=0;i<=llen;i++)darwin_path[olen+i]=linux_path[i];
 }
 size_t out_len=length(darwin_path)+1;
 if(out_len>bufsize){*out_result=-28;return -1;}
 if(copy(user_buf,darwin_path,out_len,1)){*out_result=-14;return -1;}
 *out_result=(long)out_len;
 return 1;
}
static void format_apfs_id_xattr(uint64_t objid,char out[64]) {
 static const char pfx[]="user.xsim.apfs.path_from_id.";
 size_t n=sizeof(pfx)-1;
 for(size_t i=0;i<n;i++)out[i]=pfx[i];
 char digits[24];size_t c=0;
 do {digits[c++]=(char)('0'+(objid%10));objid/=10;}while(objid);
 while(c)out[n++]=digits[--c];
 out[n]=0;
}
struct xsim_ino_header {
 char magic[8];
 uint32_t version;
 uint32_t reserved;
 uint64_t root_ino;
 uint64_t count;
 uint64_t strings_bytes;
};
_Static_assert(sizeof(struct xsim_ino_header)==40,"xsim_ino_header");
struct xsim_ino_record {
 uint64_t ino;
 uint32_t path_off;
 uint32_t path_len;
};
_Static_assert(sizeof(struct xsim_ino_record)==16,"xsim_ino_record");

static unsigned char g_path_cfg_lock;
static int g_path_cfg_loaded;
static const unsigned char *g_ino_base;
static const struct xsim_ino_header *g_ino_hdr;
static const struct xsim_ino_record *g_ino_recs;
static const char *g_ino_strs;

#define XSIM_WALK_ROOTS_MAX 8U
static char g_walk_roots[XSIM_WALK_ROOTS_MAX][4096];
static size_t g_walk_root_count;

struct xsim_mnt_cap_entry {
 uint64_t mount_id;
 int valid;
 int supported;
};
#define XSIM_MNT_CAP_SLOTS 32U
static unsigned char g_mnt_cap_lock;
static struct xsim_mnt_cap_entry g_mnt_cap[XSIM_MNT_CAP_SLOTS];

#define XSIM_ENVIRON_LIMIT (131072U)
#define XSIM_WALK_DIR_CAP 16384U
#define XSIM_WALK_ENTRY_CAP 131072U
#define XSIM_WALK_STR_CAP (16U*1024U*1024U)
#define XSIM_WALK_CACHE_SLOTS 4U
#define XSIM_WALK_CAND_MAX 8U
#define XSIM_DENTS_BUF 16384U

struct xsim_walk_cache_slot {
 uint64_t mount_id;
 int valid;
 int readonly;
 int truncated;
 uint64_t count;
 struct xsim_ino_record *recs;
 char *strs;
 uint64_t strs_len;
};

static unsigned char g_walk_cache_lock;
static struct xsim_walk_cache_slot g_walk_cache[XSIM_WALK_CACHE_SLOTS];
static uint32_t g_walk_cache_next;

static void *walk_grow_buf(void *old_ptr,size_t old_bytes,size_t new_bytes) {
 void *p=malloc(new_bytes);
 if(!p)return 0;
 unsigned char *dst=(unsigned char *)p;
 const unsigned char *src=(const unsigned char *)old_ptr;
 for(size_t i=0;i<old_bytes && i<new_bytes;i++)dst[i]=src[i];
 free(old_ptr);
 return p;
}

static int ino_rec_less(const struct xsim_ino_record *a,const struct xsim_ino_record *b) {
 if(a->ino!=b->ino)return a->ino<b->ino;
 return a->path_off<b->path_off;
}

static void sift_down_ino_recs(struct xsim_ino_record *recs,uint64_t start,uint64_t end) {
 uint64_t root=start;
 for(;;) {
  uint64_t child=root*2ULL+1ULL;
  if(child>=end)break;
  uint64_t swap=root;
  if(ino_rec_less(&recs[swap],&recs[child]))swap=child;
  if(child+1ULL<end && ino_rec_less(&recs[swap],&recs[child+1ULL]))swap=child+1ULL;
  if(swap==root)return;
  struct xsim_ino_record tmp=recs[root];
  recs[root]=recs[swap];
  recs[swap]=tmp;
  root=swap;
 }
}

static void sort_ino_records(struct xsim_ino_record *recs,uint64_t n) {
 if(!recs || n<2ULL)return;
 for(uint64_t start=n/2ULL;start>0ULL;) {
  --start;
  sift_down_ino_recs(recs,start,n);
 }
 for(uint64_t end=n;end>1ULL;) {
  --end;
  struct xsim_ino_record tmp=recs[0];
  recs[0]=recs[end];
  recs[end]=tmp;
  sift_down_ino_recs(recs,0ULL,end);
 }
}

static uint64_t walk_cache_find_first(const struct xsim_ino_record *recs,uint64_t count,uint64_t ino) {
 if(!recs || !count)return 0;
 uint64_t lo=0,hi=count;
 while(lo<hi) {
  uint64_t mid=lo+(hi-lo)/2ULL;
  if(recs[mid].ino<ino)lo=mid+1ULL;
  else hi=mid;
 }
 return lo;
}

static int format_walk_candidate(const struct mount_row *r,const char *strs,uint64_t strs_len,
                                 const struct xsim_ino_record *rec,char out[4096]) {
 if(rec->path_off>=strs_len)return -1;
 if((uint64_t)rec->path_len>=strs_len-(uint64_t)rec->path_off)return -1;
 const char *rel=strs+rec->path_off;
 if(rel[rec->path_len]!=0)return -1;
 return rec->path_len==0?
  join_mount_suffix(r->on,"",out):
  join_mount_rel(r->on,rel,(size_t)rec->path_len,out);
}

static void parse_walk_roots(const char *val) {
 const char *p=val;
 while(*p && g_walk_root_count<XSIM_WALK_ROOTS_MAX) {
  const char *end=p;
  while(*end && *end!=':')end++;
  size_t len=(size_t)(end-p);
  if(len>0 && len<4096U) {
   char *dst=g_walk_roots[g_walk_root_count++];
   for(size_t i=0;i<len;i++)dst[i]=p[i];
   dst[len]=0;
  }
  if(!*end)break;
  p=end+1;
 }
}

static void load_path_from_id_config_locked(void) {
 char *ebuf=malloc(XSIM_ENVIRON_LIMIT+1U);
 if(!ebuf)return;
 int efd=(int)__linux_syscall(257,-100,(long)"/proc/self/environ",0x80000,0,0,0);
 if(efd<0){free(ebuf);return;}
 size_t total=0;
 while(total<XSIM_ENVIRON_LIMIT) {
  long n=__linux_syscall(0,efd,(long)(ebuf+total),(long)(XSIM_ENVIRON_LIMIT-total),0,0,0);
  if(n==-4)continue;
  if(n<=0)break;
  total+=(size_t)n;
 }
 __linux_syscall(3,efd,0,0,0,0,0);
 ebuf[total]=0;
 const char *ino_path=0;
 const char *walk_roots=0;
 for(size_t off=0;off<total;) {
  const char *entry=ebuf+off;
  size_t elen=length(entry);
  if(elen>23U && equal(entry,"XSIM_RUNTIME_INO_INDEX=",23U))ino_path=entry+23U;
  else if(elen>29U && equal(entry,"XSIM_PATH_FROM_ID_WALK_ROOTS=",29U))walk_roots=entry+29U;
  off+=elen+1U;
 }
 if(walk_roots && walk_roots[0])parse_walk_roots(walk_roots);
 if(ino_path && ino_path[0]=='/') {
  int fd=(int)__linux_syscall(257,-100,(long)ino_path,0x80000,0,0,0);
  if(fd>=0) {
   struct sx st={0};
   if(sx(fd,&st)==0 && (st.mask&0x201U)==0x201U &&
      (st.mode&0170000U)==0100000U && st.size>=40ULL &&
      st.size<=(512ULL*1024ULL*1024ULL)) {
    long mrc=__linux_syscall(9,0,(long)st.size,1,2,fd,0);
    if(mrc>0 && (uint64_t)mrc<(uint64_t)-4095ULL) {
     const struct xsim_ino_header *hdr=(const struct xsim_ino_header *)(uintptr_t)mrc;
     uint64_t rec_bytes=hdr->count*16ULL;
     if(equal(hdr->magic,"XSIMINO1",8) && hdr->version==1U &&
        hdr->count<=10000000ULL && rec_bytes<=st.size-40ULL &&
        hdr->strings_bytes==st.size-40ULL-rec_bytes) {
      g_ino_base=(const unsigned char *)(uintptr_t)mrc;
      g_ino_hdr=hdr;
      g_ino_recs=(const struct xsim_ino_record *)(g_ino_base+40U);
      g_ino_strs=(const char *)(g_ino_base+40U+rec_bytes);
     } else {
      __linux_syscall(11,mrc,(long)st.size,0,0,0,0);
     }
    }
   }
   __linux_syscall(3,fd,0,0,0,0,0);
  }
 }
 free(ebuf);
}

static void ensure_path_from_id_config(void) {
 if(__atomic_load_n(&g_path_cfg_loaded,__ATOMIC_ACQUIRE))return;
 while(__atomic_test_and_set(&g_path_cfg_lock,__ATOMIC_ACQUIRE)){}
 if(!__atomic_load_n(&g_path_cfg_loaded,__ATOMIC_RELAXED)) {
  load_path_from_id_config_locked();
  __atomic_store_n(&g_path_cfg_loaded,1,__ATOMIC_RELEASE);
 }
 __atomic_clear(&g_path_cfg_lock,__ATOMIC_RELEASE);
}

static uint64_t ino_index_find_first(uint64_t ino) {
 if(!g_ino_hdr || !g_ino_hdr->count)return 0;
 uint64_t lo=0,hi=g_ino_hdr->count;
 while(lo<hi) {
  uint64_t mid=lo+(hi-lo)/2ULL;
  if(g_ino_recs[mid].ino<ino)lo=mid+1ULL;
  else hi=mid;
 }
 return lo;
}

static int ino_index_record_str(const struct xsim_ino_record *rec,const char **out_s,size_t *out_len) {
 if(!g_ino_hdr || rec->path_off>=g_ino_hdr->strings_bytes)return 0;
 if((uint64_t)rec->path_len>=g_ino_hdr->strings_bytes-(uint64_t)rec->path_off)return 0;
 const char *s=g_ino_strs+rec->path_off;
 if(s[rec->path_len]!=0)return 0;
 *out_s=s;*out_len=(size_t)rec->path_len;
 return 1;
}

static int ino_index_mount_prefix(uint64_t mount_root_ino,const char **out_pfx,size_t *out_len) {
 if(!g_ino_hdr)return 0;
 if(mount_root_ino==g_ino_hdr->root_ino) {
  *out_pfx="";*out_len=0;return 1;
 }
 uint64_t idx=ino_index_find_first(mount_root_ino);
 for(;idx<g_ino_hdr->count && g_ino_recs[idx].ino==mount_root_ino;idx++) {
  const char *s=0;size_t slen=0;
  if(ino_index_record_str(&g_ino_recs[idx],&s,&slen)) {
   *out_pfx=s;*out_len=slen;return 1;
  }
 }
 return 0;
}

static int walk_root_allowed(const char *mount_on) {
 if(!mount_on || !mount_on[0])return 0;
 size_t mlen=length(mount_on);
 for(size_t i=0;i<g_walk_root_count;i++) {
  if(length(g_walk_roots[i])==mlen && equal(g_walk_roots[i],mount_on,mlen))return 1;
 }
 return 0;
}

int xsim_path_from_id_fd_supported(int held_fd) {
 ensure_path_from_id_config();
 if(!g_ino_hdr && g_walk_root_count==0U)return 0;
 struct sx st={0};
 if(sx(held_fd,&st)!=0 || !(st.mask&0x1000U))return 0;
 uint64_t mid=st.mount_id;
 while(__atomic_test_and_set(&g_mnt_cap_lock,__ATOMIC_ACQUIRE)){}
 for(size_t i=0;i<XSIM_MNT_CAP_SLOTS;i++) {
  if(g_mnt_cap[i].valid && g_mnt_cap[i].mount_id==mid) {
   int sup=g_mnt_cap[i].supported;
   __atomic_clear(&g_mnt_cap_lock,__ATOMIC_RELEASE);
   return sup;
  }
 }
 __atomic_clear(&g_mnt_cap_lock,__ATOMIC_RELEASE);

 int supported=0;
 char *table=0;size_t n=0;
 if(mount_table(&table,&n)==0) {
  struct mount_row *r=malloc(sizeof(*r));
  if(r) {
   for(const char *p=table;p<table+n;) {
    const char *end=p;while(end<table+n && *end!='\n')end++;
    if(row(p,end,r)==0 && r->id==mid) {
     if(walk_root_allowed(r->on)) {
      supported=1;
     } else if(g_ino_hdr) {
      struct sx rst={0};
      int srx=(int)__linux_syscall(332,-100,(long)r->on,0x100,0x100,(long)&rst,0);
      const char *pfx=0;size_t pfx_len=0;
      if(srx==0 && (rst.mask&0x100U) && ino_index_mount_prefix(rst.ino,&pfx,&pfx_len))
       supported=1;
     }
     break;
    }
    p=end<table+n?end+1:end;
   }
   free(r);
  }
  free(table);
 }

 while(__atomic_test_and_set(&g_mnt_cap_lock,__ATOMIC_ACQUIRE)){}
 uint32_t slot=(uint32_t)(mid&(XSIM_MNT_CAP_SLOTS-1U));
 for(size_t i=0;i<XSIM_MNT_CAP_SLOTS;i++) {
  if(!g_mnt_cap[i].valid || g_mnt_cap[i].mount_id==mid){slot=(uint32_t)i;break;}
 }
 g_mnt_cap[slot].mount_id=mid;
 g_mnt_cap[slot].valid=1;
 g_mnt_cap[slot].supported=supported;
 __atomic_clear(&g_mnt_cap_lock,__ATOMIC_RELEASE);
 return supported;
}

static int fsgetpath_from_ino_index(const struct mount_row *r,uint64_t mst_ino,
                                    uint64_t objid,char *linux_path,char *darwin_path,
                                    char *buf,size_t bufsize,long *out_result) {
 const char *pfx=0;size_t pfx_len=0;
 if(!ino_index_mount_prefix(mst_ino,&pfx,&pfx_len))return -1;
 uint64_t idx=ino_index_find_first(objid);
 for(;idx<g_ino_hdr->count && g_ino_recs[idx].ino==objid;idx++) {
  const char *rel=0;size_t rlen=0;
  if(!ino_index_record_str(&g_ino_recs[idx],&rel,&rlen))continue;
  int ok=-1;
  if(pfx_len==0) {
   ok=(rlen==0)?join_mount_suffix(r->on,"",linux_path):join_mount_rel(r->on,rel,rlen,linux_path);
  } else {
   if(rlen==pfx_len && equal(rel,pfx,pfx_len))ok=join_mount_suffix(r->on,"",linux_path);
   else if(rlen>pfx_len && equal(rel,pfx,pfx_len) && rel[pfx_len]=='/')
    ok=join_mount_rel(r->on,rel+pfx_len+1U,rlen-pfx_len-1U,linux_path);
  }
  if(ok==0) {
   int vres=verify_and_output_path(r,objid,linux_path,darwin_path,buf,bufsize,out_result);
   if(vres!=0)return 1;
  }
 }
 return 0;
}

static int fsgetpath_walk_mount(const struct mount_row *r,uint64_t mst_ino,
                                uint64_t objid,int readonly,char *linux_path,
                                char *darwin_path,char *buf,size_t bufsize,
                                long *out_result) {
 if(!walk_root_allowed(r->on))return -1;
 char (*cands)[4096]=0;
 size_t ncands=0;
 int cached_found=0,cached_ro=0,cached_trunc=0;
 while(__atomic_test_and_set(&g_walk_cache_lock,__ATOMIC_ACQUIRE)){}
 for(size_t i=0;i<XSIM_WALK_CACHE_SLOTS;i++) {
  const struct xsim_walk_cache_slot *slot=&g_walk_cache[i];
  if(!slot->valid || slot->mount_id!=r->id)continue;
  cached_found=1;
  cached_ro=slot->readonly;
  cached_trunc=slot->truncated;
  uint64_t idx=walk_cache_find_first(slot->recs,slot->count,objid);
  if(idx<slot->count && slot->recs[idx].ino==objid) {
   cands=malloc(XSIM_WALK_CAND_MAX*sizeof(*cands));
   if(cands) {
    for(;idx<slot->count && slot->recs[idx].ino==objid && ncands<XSIM_WALK_CAND_MAX;idx++) {
     if(format_walk_candidate(r,slot->strs,slot->strs_len,&slot->recs[idx],cands[ncands])==0)
      ncands++;
    }
   }
  }
  break;
 }
 __atomic_clear(&g_walk_cache_lock,__ATOMIC_RELEASE);
 if(cands) {
  for(size_t i=0;i<ncands;i++) {
   for(size_t j=0;j<4096 && (linux_path[j]=cands[i][j])!=0;j++){}
   int vres=verify_and_output_path(r,objid,linux_path,darwin_path,buf,bufsize,out_result);
   if(vres!=0){free(cands);return 1;}
  }
  free(cands);
 }
 if(cached_found && cached_ro && !cached_trunc)return 0;

 size_t recs_cap=4096U,strs_cap=131072U;
 struct xsim_ino_record *recs=malloc(recs_cap*sizeof(*recs));
 char *strs=malloc(strs_cap);
 char **queue=malloc(XSIM_WALK_DIR_CAP*sizeof(*queue));
 unsigned char *dbuf=malloc(XSIM_DENTS_BUF);
 if(!recs || !strs || !queue || !dbuf) {
  free(recs);free(strs);free(queue);free(dbuf);
  if(objid==mst_ino && join_mount_suffix(r->on,"",linux_path)==0) {
   int vres=verify_and_output_path(r,objid,linux_path,darwin_path,buf,bufsize,out_result);
   if(vres!=0)return 1;
  }
  return 0;
 }
 uint64_t rec_count=0,strs_len=1ULL;
 strs[0]=0;
 recs[rec_count++]=(struct xsim_ino_record){mst_ino,0U,0U};

 size_t mlen=length(r->on);
 size_t qhead=0,qtail=0,entries_seen=0;
 int truncated=0,oom=0;
 char *root_rel=malloc(1U);
 if(!root_rel)oom=1;
 else {root_rel[0]=0;queue[qtail++]=root_rel;}

 while(qhead<qtail && !oom && !truncated) {
  const char *rel_dir=queue[qhead++];
  size_t rlen=length(rel_dir);
  int jrc=rlen==0?
   join_mount_suffix(r->on,"",linux_path):
   join_mount_rel(r->on,rel_dir,rlen,linux_path);
  if(jrc!=0)continue;
  int dfd=(int)__linux_syscall(257,-100,(long)linux_path,0xb0000,0,0,0);
  if(dfd<0)continue;
  struct sx dst={0};
  if(sx(dfd,&dst)!=0 || !(dst.mask&0x1000U) || dst.mount_id!=r->id) {
   __linux_syscall(3,dfd,0,0,0,0,0);continue;
  }
  for(;;) {
   long nread=__linux_syscall(217,dfd,(long)dbuf,(long)XSIM_DENTS_BUF,0,0,0);
   if(nread<0){if(nread==-4)continue;break;}
   if(nread==0)break;
   long pos=0;
   while(pos+20<=nread) {
    uint64_t d_ino=0;uint16_t d_reclen=0;unsigned char d_type=0;
    for(size_t b=0;b<8;b++)((unsigned char *)&d_ino)[b]=dbuf[pos+b];
    for(size_t b=0;b<2;b++)((unsigned char *)&d_reclen)[b]=dbuf[pos+16+b];
    d_type=dbuf[pos+18];
    if(d_reclen<20 || pos+(long)d_reclen>nread)break;
    const char *d_name=(const char *)(dbuf+pos+19);
    size_t max_name=(size_t)d_reclen-19U,nlen=0;
    while(nlen<max_name && d_name[nlen])nlen++;
    pos+=(long)d_reclen;
    if(nlen==0 || nlen>=max_name)continue;
    if((nlen==1 && d_name[0]=='.') || (nlen==2 && d_name[0]=='.' && d_name[1]=='.'))continue;
    if(++entries_seen>XSIM_WALK_ENTRY_CAP){truncated=1;break;}
    size_t child_rel_len=rlen+(rlen?1U:0U)+nlen;
    size_t full_need=mlen+1U+child_rel_len;
    if(full_need>=4096U)continue;
    if(rec_count>=XSIM_WALK_ENTRY_CAP){truncated=1;break;}
    if(rec_count==recs_cap) {
     size_t next_cap=recs_cap*2U;
     if(next_cap>XSIM_WALK_ENTRY_CAP)next_cap=XSIM_WALK_ENTRY_CAP;
     struct xsim_ino_record *nr=walk_grow_buf(recs,recs_cap*sizeof(*recs),next_cap*sizeof(*recs));
     if(!nr){oom=1;break;}
     recs=nr;recs_cap=next_cap;
    }
    if(strs_len+child_rel_len+1ULL>XSIM_WALK_STR_CAP){truncated=1;break;}
    if(strs_len+child_rel_len+1ULL>strs_cap) {
     size_t next_sc=strs_cap*2U;
     while(next_sc<strs_len+child_rel_len+1ULL && next_sc<XSIM_WALK_STR_CAP)next_sc*=2U;
     if(next_sc>XSIM_WALK_STR_CAP)next_sc=XSIM_WALK_STR_CAP;
     char *ns=walk_grow_buf(strs,strs_cap,next_sc);
     if(!ns){oom=1;break;}
     strs=ns;strs_cap=next_sc;
    }
    uint32_t off=(uint32_t)strs_len;
    if(rlen>0) {
     for(size_t i=0;i<rlen;i++)strs[strs_len+i]=rel_dir[i];
     strs[strs_len+rlen]='/';
     for(size_t i=0;i<nlen;i++)strs[strs_len+rlen+1U+i]=d_name[i];
    } else {
     for(size_t i=0;i<nlen;i++)strs[strs_len+i]=d_name[i];
    }
    strs[strs_len+child_rel_len]=0;
    strs_len+=child_rel_len+1ULL;
    recs[rec_count++]=(struct xsim_ino_record){d_ino,off,(uint32_t)child_rel_len};

    int is_dir=(d_type==4);
    if(!is_dir && d_type==0) {
     struct sx est={0};
     if((int)__linux_syscall(332,dfd,(long)d_name,0x100,1,(long)&est,0)==0 &&
        (est.mask&1U) && (est.mode&0170000U)==0040000U)
      is_dir=1;
    }
    if(is_dir) {
     if(qtail>=XSIM_WALK_DIR_CAP){truncated=1;break;}
     char *child=malloc(child_rel_len+1U);
     if(!child){oom=1;break;}
     const char *src_rel=strs+off;
     for(size_t i=0;i<=child_rel_len;i++)child[i]=src_rel[i];
     queue[qtail++]=child;
    }
   }
   if(oom || truncated)break;
  }
  __linux_syscall(3,dfd,0,0,0,0,0);
 }
 for(size_t i=0;i<qtail;i++)free(queue[i]);
 free(queue);free(dbuf);

 if(oom) {
  free(recs);free(strs);
  return 0;
 }
 sort_ino_records(recs,rec_count);

 int found=0;
 uint64_t idx=walk_cache_find_first(recs,rec_count,objid);
 for(;idx<rec_count && recs[idx].ino==objid;idx++) {
  if(format_walk_candidate(r,strs,strs_len,&recs[idx],linux_path)==0) {
   int vres=verify_and_output_path(r,objid,linux_path,darwin_path,buf,bufsize,out_result);
   if(vres!=0){found=1;break;}
  }
 }

 while(__atomic_test_and_set(&g_walk_cache_lock,__ATOMIC_ACQUIRE)){}
 uint32_t slot_idx=XSIM_WALK_CACHE_SLOTS;
 for(uint32_t i=0;i<XSIM_WALK_CACHE_SLOTS;i++) {
  if(g_walk_cache[i].valid && g_walk_cache[i].mount_id==r->id){slot_idx=i;break;}
 }
 if(slot_idx==XSIM_WALK_CACHE_SLOTS) {
  for(uint32_t i=0;i<XSIM_WALK_CACHE_SLOTS;i++) {
   if(!g_walk_cache[i].valid){slot_idx=i;break;}
  }
 }
 if(slot_idx==XSIM_WALK_CACHE_SLOTS) {
  slot_idx=g_walk_cache_next%XSIM_WALK_CACHE_SLOTS;
  g_walk_cache_next++;
 }
 struct xsim_walk_cache_slot *target=&g_walk_cache[slot_idx];
 free(target->recs);
 free(target->strs);
 target->mount_id=r->id;
 target->valid=1;
 target->readonly=readonly?1:0;
 target->truncated=truncated?1:0;
 target->count=rec_count;
 target->recs=recs;
 target->strs=strs;
 target->strs_len=strs_len;
 __atomic_clear(&g_walk_cache_lock,__ATOMIC_RELEASE);

 return found?1:0;
}
long xsim_identity_fsgetpath(char *buf,size_t bufsize,const void *user_fsid,uint64_t objid) {
 if(!buf)return -12;
 if(bufsize==0 || bufsize>4096)return -22;
 uint32_t fsid[2]={0};
 if(!user_fsid || copy(fsid,user_fsid,sizeof(fsid),0))return -14;
 char *table=0;size_t n=0;
 int rc=mount_table(&table,&n);
 if(rc<0)return rc;
 struct mount_row *r=malloc(sizeof(*r));
 char *linux_path=malloc(4096);
 char *darwin_path=malloc(4096);
 char *scratch=malloc(4096);
 if(!r || !linux_path || !darwin_path || !scratch) {
  free(r);free(linux_path);free(darwin_path);free(scratch);free(table);
  return -12;
 }
 int matched_mount=0,saw_enoent=0,saw_unsupported=0;
 long final_rc=0;
 for(const char *p=table;p<table+n;) {
  const char *end=p;while(end<table+n && *end!='\n')end++;
  if(row(p,end,r)){p=end<table+n?end+1:end;continue;}
  int fd=__linux_syscall(257,-100,(long)r->on,0x280000,0,0,0);
  if(fd<0){p=end<table+n?end+1:end;continue;}
  struct sx st={0};
  int vis=sx(fd,&st)==0 && (st.mask&0x1000) && visible_row(table,n,r,st.mount_id)==1;
  uint32_t pair[2]={0};
  int id_rc=vis?xsim_filesystem_identity(fd,pair):-1;
  __linux_syscall(3,fd,0,0,0,0,0);
  if(!vis || id_rc!=0 || pair[0]!=fsid[0] || (fsid[1]!=0 && pair[1]!=fsid[1])) {
   p=end<table+n?end+1:end;continue;
  }
  matched_mount=1;
  int held=__linux_syscall(257,-100,(long)r->on,0x80800,0,0,0);
  if(held<0){if(!final_rc)final_rc=translate(held);p=end<table+n?end+1:end;continue;}
  uint64_t fs[15]={0};
  int fs_rc=__linux_syscall(138,held,(long)fs,0,0,0,0);
  if(fs_rc<0){if(!final_rc)final_rc=translate(fs_rc);__linux_syscall(3,held,0,0,0,0,0);p=end<table+n?end+1:end;continue;}
  ensure_path_from_id_config();
  int mount_unsupported=0;
  if(fs[0]==0x65735546ULL) {
   char xname[64];format_apfs_id_xattr(objid,xname);
   int xrc=(int)__linux_syscall(193,held,(long)xname,(long)scratch,4095,0,0);
   if(xrc==-61 || xrc==-95)mount_unsupported=1;
   else if(xrc==-2 || (xrc==-22 && objid==0))saw_enoent=1;
   else if(xrc<0){if(!final_rc)final_rc=translate(xrc);}
   else if(xrc>=1 && xrc<4096) {
    scratch[xrc]=0;
    size_t root_len=length(r->root);
    const char *suf=0;
    if(root_len==1 && r->root[0]=='/')suf=(scratch[1]==0)?"":scratch;
    else if((size_t)xrc==root_len && equal(scratch,r->root,root_len))suf="";
    else if((size_t)xrc>root_len && equal(scratch,r->root,root_len) && scratch[root_len]=='/')suf=scratch+root_len;
    if(suf && join_mount_suffix(r->on,suf,linux_path)==0) {
     long out_res=0;
     int vres=verify_and_output_path(r,objid,linux_path,darwin_path,buf,bufsize,&out_res);
     if(vres!=0){__linux_syscall(3,held,0,0,0,0,0);final_rc=out_res;goto done;}
     saw_enoent=1;
    } else if(!suf)saw_enoent=1;
   }
  } else if(fs[0]==0x9123683eULL) {
   const char *root_rel=r->root[0]=='/'?r->root+1:r->root;
   size_t root_len=length(root_rel);
   if(objid==256) {
    if(root_len==0 && join_mount_suffix(r->on,"",linux_path)==0) {
     long out_res=0;
     int vres=verify_and_output_path(r,objid,linux_path,darwin_path,buf,bufsize,&out_res);
     if(vres!=0){__linux_syscall(3,held,0,0,0,0,0);final_rc=out_res;goto done;}
    }
    saw_enoent=1;
   } else {
    for(size_t i=0;i<4096;i++)scratch[i]=0;
    struct {uint64_t inum,size,reserved[4],fspath;} args={
     objid,4096,{0,0,0,0},(uint64_t)(uintptr_t)scratch};
    int irc=(int)__linux_syscall(16,held,0xc0389423UL,(long)&args,0,0,0);
    if(irc==-2)saw_enoent=1;
    else if(irc==-1 || irc==-13 || irc==-25 || irc==-38 || irc==-95)mount_unsupported=1;
    else if(irc<0){if(!final_rc)final_rc=translate(irc);}
    else {
     uint32_t elem_cnt=0;
     for(size_t i=0;i<4;i++)((unsigned char *)&elem_cnt)[i]=(unsigned char)scratch[8+i];
     for(uint32_t i=0;i<elem_cnt && 16ULL+(uint64_t)i*8ULL+8ULL<=4096ULL;i++) {
      uint64_t off=0;
      for(size_t b=0;b<8;b++)((unsigned char *)&off)[b]=(unsigned char)scratch[16+i*8+b];
      if(off>=4096ULL-16ULL)continue;
      const char *rel_i=scratch+16+off;
      size_t rem=4096ULL-16ULL-(size_t)off,rlen=0;
      while(rlen<rem && rel_i[rlen])rlen++;
      if(rlen>=rem || !rlen)continue;
      int ok=-1;
      if(root_len==0)ok=join_mount_rel(r->on,rel_i,rlen,linux_path);
      else if(rlen==root_len && equal(rel_i,root_rel,root_len))ok=join_mount_suffix(r->on,"",linux_path);
      else if(rlen>root_len && equal(rel_i,root_rel,root_len) && rel_i[root_len]=='/')ok=join_mount_suffix(r->on,rel_i+root_len,linux_path);
      if(ok==0) {
       long out_res=0;
       int vres=verify_and_output_path(r,objid,linux_path,darwin_path,buf,bufsize,&out_res);
       if(vres!=0){__linux_syscall(3,held,0,0,0,0,0);final_rc=out_res;goto done;}
      }
     }
     saw_enoent=1;
    }
   }
  } else {
   mount_unsupported=1;
  }
  if(mount_unsupported) {
   struct sx mst={0};
   int fallback_rc=-1;
   if(sx(held,&mst)==0 && (mst.mask&0x100U)) {
    fallback_rc=fsgetpath_from_ino_index(r,mst.ino,objid,linux_path,darwin_path,buf,bufsize,&final_rc);
    if(fallback_rc<0)
     fallback_rc=fsgetpath_walk_mount(r,mst.ino,objid,(fs[10]&1ULL)!=0,linux_path,darwin_path,buf,bufsize,&final_rc);
   }
   if(fallback_rc>0){__linux_syscall(3,held,0,0,0,0,0);goto done;}
   else if(fallback_rc==0)saw_enoent=1;
   else saw_unsupported=1;
  }
  __linux_syscall(3,held,0,0,0,0,0);
  p=end<table+n?end+1:end;
 }
 if(!matched_mount || saw_enoent)final_rc=-2;
 else if(saw_unsupported)final_rc=-45;
 else if(!final_rc)final_rc=-2;
done:
 free(r);free(linux_path);free(darwin_path);free(scratch);free(table);
 return final_rc;
}
