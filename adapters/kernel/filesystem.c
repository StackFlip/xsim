/* Descriptor-relative FIFO creation using Darling's actual path translator
 * and Linux mknodat. Private helper offsets are validated against the pinned
 * host image by the build, preserving its namespace and errno conventions.
 */
#include <stddef.h>
#include <stdint.h>
#ifdef XSIM_FILESYSTEM_IDENTITY
#include "filesystem_identity.h"
#endif

extern int __linux_syscall(int, long, long, long, long, long, long);
extern int *__error(void);
extern int fcntl(int, int, ...);

/* XNU kern_descrip.c:6035-6049 rejects failed typed FILEPORT copyin with
 * EINVAL. Original logd passes MACH_PORT_NULL here. No descriptor backend
 * exists for other names; preserve a truthful unsupported result for them.
 * This is a raw BSD syscall-table entry, so return negative Darwin errno.
 */
#ifndef XSIM_FILEPORT_BACKEND
long xsim_sys_fileport_makefd(uint32_t port)
{
    if (port == 0 || port == UINT32_MAX) return -22;
    return -45;
}
#endif

#ifndef XSIM_VCHROOT_POINTER_DELTA
#error The build must validate filesystem helper offsets
#endif

struct xsim_vchroot_args {
    char path[4096];
    unsigned int flags;
    int directory;
};

static int failure(int error)
{
    *__error() = error;
    return -1;
}

static int create_node(int directory, const char *path, unsigned short mode, uint64_t device)
{
    if (!path) return failure(14);
    /* Relative lookup requires a valid descriptor. The pinned path translator
     * otherwise converts an invalid descriptor into an ENOENT path failure.
     * Absolute paths ignore directory as required by the at-style API.
     */
    if (path[0] != '/' && directory != -2 && fcntl(directory, 1) == -1) return -1;
    struct xsim_vchroot_args arguments;
    size_t index;
    for (index = 0; index < sizeof(arguments.path); index++) {
        arguments.path[index] = path[index];
        if (!path[index]) break;
    }
    if (index == sizeof(arguments.path)) return failure(63);
    int (*atfd)(int) = (int (*)(int))((uintptr_t)&__linux_syscall + XSIM_ATFD_POINTER_DELTA);
    int (*expand)(struct xsim_vchroot_args *) =
        (int (*)(struct xsim_vchroot_args *))((uintptr_t)&__linux_syscall + XSIM_VCHROOT_POINTER_DELTA);
    int (*translate_errno)(int) =
        (int (*)(int))((uintptr_t)&__linux_syscall + XSIM_ERRNO_POINTER_DELTA);
    arguments.flags = 0;
    arguments.directory = atfd(directory);
    int result = expand(&arguments);
    if (result < 0) return failure(-translate_errno(result));
    result = __linux_syscall(259, arguments.directory, (long)arguments.path,
                            mode, device, 0, 0);
    return result < 0 ? failure(-translate_errno(result)) : result;
}

int mkfifoat(int directory, const char *path, unsigned short mode)
{
    return create_node(directory, path, (mode & 07777) | 0010000, 0);
}

int mknodat(int directory, const char *path, unsigned short mode, int device)
{
    uint64_t major = (uint32_t)device >> 24;
    uint64_t minor = (uint32_t)device & 0xffffff;
    uint64_t translated = ((major & 0xfff) << 8) | (minor & 0xff) |
                          ((major & ~0xfffULL) << 32) | ((minor & ~0xffULL) << 12);
    return create_node(directory, path, mode, translated);
}

int openat_authenticated_np(int directory, const char *path, int flags, int authentication)
{
    (void)directory;
    /* Published XNU wrapper validation. O_DP_AUTHENTICATE requires an actual
     * data-protection backend even when AUTH_OPEN_NOAUTHFD is supplied; a
     * normal openat would falsely claim an authenticated file descriptor.
     */
    if (flags & 0x200) return failure(22);
    if (authentication < -1) return failure(9);
    if (!path) return failure(14);
    return failure(45);
}

/* Full-path attributes are resolved from a pinned Linux object, then converted
 * by the checked Darling inverse namespace helper. Other attribute sets retain
 * the original backend. These entry points return raw negative Darwin errors. */
struct xsim_attrs {
    uint16_t count, reserved;
    uint32_t common, volume, directory, file, fork;
};
static int attr_copy(void *destination,const void *source,size_t bytes,int output)
{
    struct {void *base;size_t size;} local={output?(void *)source:destination,bytes},
                                  remote={output?destination:(void *)source,bytes};
    int pid=__linux_syscall(39,0,0,0,0,0,0);
    return __linux_syscall(output?311:310,pid,(long)&local,1,(long)&remote,1,0)==(int)bytes?0:14;
}
static int attr_path(char *destination,const char *source)
{
    /* Page-bounded reads do not fault on an inaccessible page past the NUL. */
    for(size_t i=0;i<4096;) {
        size_t n=4096-(((uintptr_t)source+i)&4095);
        if(n>4096-i)n=4096-i;
        if(attr_copy(destination+i,source+i,n,0))return 14;
        for(size_t j=0;j<n;j++)if(!destination[i+j])return 0;
        i+=n;
    }
    return 63;
}
/* Narrow modern common-attribute backend. XNU xnu-12377.1.9:
 * bsd/sys/attr.h:415-478,529-593 defines masks and extended fork usage;
 * bsd/vfs/vfs_attrlist.c:2868-2909 omits unsupported fields with RETURNED_ATTRS,
 * :3029-3110 packs common, type-specific, then extended fields, at 4-byte
 * alignment, and reports full required size only with REPORT_FULLSIZE.
 * This uses Linux x86-64 syscall structs, independent of Darwin libc stat. */
struct attr_linux_time {int64_t seconds; uint32_t nanoseconds; int32_t reserved;};
struct attr_linux_statx {
    uint32_t mask, blocksize;
    uint64_t attributes;
    uint32_t links, uid, gid;
    uint16_t mode, spare;
    uint64_t inode, size, blocks, attributes_mask;
    struct attr_linux_time access, birth, change, modify;
    uint32_t rdev_major, rdev_minor, dev_major, dev_minor;
    uint64_t mount_id, rest[13];
};
_Static_assert(sizeof(struct attr_linux_statx)==256,"Linux statx ABI");
/* Full path + NAME + all recognized fixed slots, including the preflight's
 * Finder info/ACL/GUID reservations, fit even at the namespace path limit. */
struct attr_record {unsigned char bytes[5120]; size_t cursor;};
static void attr_bytes(struct attr_record *r,const void *source,size_t size)
{
    const unsigned char *p=source;
    for(size_t i=0;i<size;i++)r->bytes[r->cursor++]=p[i];
}
static void attr_u32(struct attr_record *r,uint32_t value) {attr_bytes(r,&value,4);}
static void attr_time(struct attr_record *r,struct attr_linux_time value)
{
    int64_t nano=value.nanoseconds;
    attr_bytes(r,&value.seconds,8);attr_bytes(r,&nano,8);
}
static void attr_fdpath(int fd,char path[48])
{
    static const char prefix[]="/proc/self/fd/";
    size_t n=sizeof(prefix)-1,count=0;char digits[12];unsigned value=(unsigned)fd;
    for(size_t i=0;i<n;i++)path[i]=prefix[i];
    do {digits[count++]=(char)('0'+value%10);value/=10;}while(value);
    while(count)path[n++]=digits[--count];
    path[n]=0;
}
#ifdef XSIM_FILESYSTEM_IDENTITY
extern int xsim_path_from_id_fd_supported(int held_fd);
#endif
static void attr_volume_capabilities(int fd,uint32_t out[8])
{
    for(size_t i=0;i<8;i++)out[i]=0;
    uint64_t fs[15]={0};
    if(__linux_syscall(138,fd,(long)fs,0,0,0,0)<0)return;
    char fdpath[48];attr_fdpath(fd,fdpath);
    int held=__linux_syscall(257,-100,(long)fdpath,0x80800,0,0,0);
    if(held<0)return;
    if(fs[0]==0x9123683eULL) {
        struct attr_linux_statx st={0};
        if(__linux_syscall(332,held,(long)"",0x1000,0x100,(long)&st,0)==0 && (st.mask&0x100)) {
            uint64_t probe_buf[64]={0};
            struct {uint64_t inum,size,reserved[4],fspath;} args={
                st.inode,sizeof(probe_buf),{0,0,0,0},(uint64_t)(uintptr_t)probe_buf};
            _Static_assert(sizeof(args)==56,"btrfs_ioctl_ino_path_args");
            int rc=__linux_syscall(16,held,0xc0389423UL,(long)&args,0,0,0);
            if(rc==0 || rc==-75 || (rc==-2 && st.inode==256)) {
                uint32_t fmt=0x00000001U|0x00000002U|0x00000004U|0x00000100U|
                             0x00000200U|0x00004000U|0x00020000U;
                out[0]=fmt;out[4]=fmt;
            }
        }
    } else if(fs[0]==0x65735546ULL) {
        char cap=0;
        int rc=__linux_syscall(193,held,(long)"user.xsim.apfs.path_from_id_cap",(long)&cap,1,0,0);
        if(rc==1 && (cap=='1' || cap=='2')) {
            uint32_t fmt=0x00000001U|0x00000002U|0x00000004U|0x00000200U|
                         0x00004000U|0x00020000U;
            if(cap=='2')fmt|=0x00000100U;
            out[0]=fmt;out[4]=fmt;
        }
    }
#ifdef XSIM_FILESYSTEM_IDENTITY
    if(out[0]==0 && xsim_path_from_id_fd_supported(held)) {
        uint32_t fmt=0x00000001U|0x00000002U|0x00000004U|0x00000100U|
                     0x00000200U|0x00004000U|0x00020000U;
        out[0]=fmt;out[4]=fmt;
    }
#endif
    __linux_syscall(3,held,0,0,0,0,0);
}
/* Volume records follow XNU bsd/vfs/vfs_attrlist.c:370-432,1157-1178,
 * 1665-1691. Unknown mounted-volume metadata is never taken from file statx.
 * Descriptor presence does not assert any individual filesystem capability. */
static long attr_volume(int fd,struct xsim_attrs a,void *buffer,size_t capacity,unsigned long options)
{
    static const struct {uint32_t bit;unsigned width,string;} common[]={
        {0x20000000,4,0},{1,8,1},{2,4,0},{4,8,0},{8,4,0},{16,4,0},
        {32,8,0},{64,8,0},{128,8,0},{256,4,0},{512,16,0},
        {1024,16,0},{2048,16,0},{4096,16,0},{8192,16,0},
        {16384,32,0},{32768,4,0},{65536,4,0},{131072,4,0},
        {262144,4,0},{0x200000,4,0}};
    static const struct {uint32_t bit;unsigned width,string;} volume[]={
        {1,4,0},{0x100000,8,1},{0x200000,4,0},{0x400000,4,0},
        {2,4,0},{4,8,0},{8,8,0},{16,8,0},{32,8,0},{64,8,0},
        {128,4,0},{256,4,0},{512,4,0},{1024,4,0},{2048,4,0},
        {4096,8,1},{8192,8,1},{16384,4,0},{32768,8,1},
        {65536,8,0},{131072,32,0},{262144,16,0},{524288,4,0},
        {0x800000,8,0},{0x10000000,8,0},{0x20000000,8,0},{0x40000000,40,0}};
    uint32_t recognized=0x80000000U;
    for(size_t i=0;i<sizeof(common)/sizeof(common[0]);i++)recognized|=common[i].bit;
    if((a.common&~recognized) || (a.volume&~0xf0ffffffU) ||
       a.directory || a.file || a.fork)return -22;
    uint32_t actual=a.volume&0x20000U;
    uint32_t identity[2]={0}, actual_common=0, vol_caps[8]={0};
#ifdef XSIM_FILESYSTEM_IDENTITY
    if(a.common&4) {
        int error=xsim_filesystem_identity(fd,identity);
        if(error)return error;
        actual_common=4;
    }
#endif
    if(actual&0x20000U)attr_volume_capabilities(fd,vol_caps);
    if(!(a.common&0x80000000U) &&
       ((a.common&~actual_common) || (a.volume&~(actual|0x80000000U))))return -22;
    struct attr_record r={{0},4};
    if(a.common&0x80000000U){
        attr_u32(&r,0x80000000U|actual_common);attr_u32(&r,actual);
        attr_u32(&r,0);attr_u32(&r,0);attr_u32(&r,0);
    }
    size_t references[6],count=0;
    for(unsigned group=0;group<2;group++) {
        size_t n=group?sizeof(volume)/sizeof(volume[0]):sizeof(common)/sizeof(common[0]);
        uint32_t mask=group?((options&8)?a.volume:actual):((options&8)?a.common:actual_common);
        for(size_t i=0;i<n;i++) {
            uint32_t bit=group?volume[i].bit:common[i].bit;
            unsigned width=group?volume[i].width:common[i].width;
            unsigned string=group?volume[i].string:common[i].string;
            if(!(mask&bit))continue;
            if(string)references[count++]=r.cursor;
            if(!group && bit==4 && (actual_common&4))attr_bytes(&r,identity,8);
            else if(group && bit==0x20000U && (actual&0x20000U))attr_bytes(&r,vol_caps,32);
            else r.cursor+=width;
        }
    }
    for(size_t i=0;i<count;i++) {
        size_t ref=references[i];uint32_t delta=(uint32_t)(r.cursor-ref),length=1;
        for(size_t j=0;j<4;j++) {
            r.bytes[ref+j]=((unsigned char *)&delta)[j];
            r.bytes[ref+4+j]=((unsigned char *)&length)[j];
        }
        r.cursor+=4; /* Empty, NUL-inclusive string rounded to four bytes. */
    }
    size_t copied=capacity<r.cursor?capacity:r.cursor;
    uint32_t length=(uint32_t)((options&4)?r.cursor:copied);
    for(size_t i=0;i<4;i++)r.bytes[i]=((unsigned char *)&length)[i];
    return attr_copy(buffer,r.bytes,copied,1)?-14:0;
}
/* Checked namespace inversion on the same O_PATH descriptor used for type.
 * XNU xnu-12377.1.9 (26.0 reference, not verified 26.5 equivalence):
 * bsd/vfs/vfs_attrlist.c:2091-2095,3045-3051 supplies FULLPATH. */
static int attr_fullpath(int fd,char canonical[4120])
{
    int (*unexpand)(void *)=(void *)((uintptr_t)&__linux_syscall+XSIM_UNEXPAND_POINTER_DELTA);
    /* Linux x86-64 struct stat: st_nlink at offset 16. A deleted object's
     * procfs pseudo-name must not become a purported Darwin filesystem path. */
    uint64_t status[18];
    int error=__linux_syscall(5,fd,(long)status,0,0,0,0);
    if(error>=0 && !status[2])error=-2;
    if(error>=0) {
        char linkname[48]="/proc/self/fd/", digits[12], hostpath[4096];
        size_t count=0, pos=sizeof("/proc/self/fd/")-1;
        unsigned value=(unsigned)fd;
        do {digits[count++]=(char)('0'+value%10);value/=10;} while(value);
        while(count)linkname[pos++]=digits[--count];
        linkname[pos]=0;
        int length=__linux_syscall(89,(long)linkname,(long)hostpath,sizeof(hostpath)-1,0,0,0);
        if(length<0)error=length;
        else if(length==(int)sizeof(hostpath)-1)error=-36;
        else {
            hostpath[length]=0;
            for(int i=0;i<=length;i++)canonical[i]=hostpath[i];
            /* unexpand reads no filesystem state: map this single checked
             * object path using the namespace initialized by expand above.
             * Its historical implementation may prepend 19 bytes without a
             * capacity check; the zeroed scratch has room for that maximum. */
            error=unexpand(canonical);
            /* The pinned helper predates its prefix component-boundary fix.
             * A sibling prefix produces a relative suffix; preserve the real
             * outside object under the helper's /Volumes/SystemRoot namespace. */
            if(error>=0 && canonical[0]!='/') {
                static const char outside[]="/Volumes/SystemRoot";
                if(sizeof(outside)+(size_t)length>4120)error=-36;
                else {
                    for(size_t i=0;i<sizeof(outside)-1;i++)canonical[i]=outside[i];
                    for(int i=0;i<=length;i++)canonical[sizeof(outside)-1+i]=hostpath[i];
                }
            }
            if(error>=0)error=__linux_syscall(5,fd,(long)status,0,0,0,0);
            if(error>=0 && !status[2])error=-2;
        }
    }
    return error;
}
static int attr_same(const struct attr_linux_statx *a,const struct attr_linux_statx *b)
{
    return (a->mask&0x7ff)==0x7ff && (b->mask&0x7ff)==0x7ff &&
        a->inode==b->inode && a->dev_major==b->dev_major && a->dev_minor==b->dev_minor &&
        a->mount_id==b->mount_id && a->mode==b->mode && a->links==b->links &&
        a->uid==b->uid && a->gid==b->gid && a->change.seconds==b->change.seconds &&
        a->change.nanoseconds==b->change.nanoseconds && a->modify.seconds==b->modify.seconds &&
        a->modify.nanoseconds==b->modify.nanoseconds;
}
/* Generic inode flags. XNU kpi_vfs.c:2923-2924 defaults an unsupported
 * va_flags to zero. Only ENOTTY/EOPNOTSUPP mean no flag interface; other
 * errors remain errors. Keep the held-object, xattr and stability checks. */
static int attr_read_flags(int fd,uint64_t *flags)
{
    int rc=__linux_syscall(16,fd,0x80086601UL,(long)flags,0,0,0);
    if(rc==-25 || rc==-95) {*flags=0;return 0;}
    return rc;
}
static int attr_flags(int fd,const struct attr_linux_statx *before,uint32_t *flags)
{
    if((before->mask&0x7ff)!=0x7ff)return 1;
    unsigned type=before->mode&0170000;
    if(type!=0040000 && type!=0100000)return 1;
    int rc;
    char path[48];attr_fdpath(fd,path);
    int held=__linux_syscall(257,-100,(long)path,0x80800,0,0,0);
    /* Linux O_RDONLY requires read permission on the inode (unlike XNU
     * READ_ATTRIBUTES); on EACCES omit ATTR_CMN_FLAGS via RETURNED_ATTRS
     * instead of failing USERACCESS/stat queries on 0000 objects. */
    if(held<0)return held==-13?1:held;
    struct attr_linux_statx after={0};uint64_t first=0,second=0;
    rc=__linux_syscall(332,held,(long)"",0x1100,0x1fff,(long)&after,0);
    if(rc>=0 && !attr_same(before,&after))rc=-116;
    if(rc>=0)rc=attr_read_flags(held,&first);
    if(rc>=0)rc=__linux_syscall(196,held,0,0,0,0,0);
    if(rc>0)rc=1; /* Unmodeled xattrs: unavailable, not a zero answer. */
    else if(rc==0) {
        rc=attr_read_flags(held,&second);
        if(rc>=0 && first!=second)rc=-11;
        if(rc>=0)rc=__linux_syscall(332,fd,(long)"",0x1100,0x1fff,(long)&after,0);
        if(rc>=0 && !attr_same(before,&after))rc=-116;
        /* Translate only shared semantics. Allocation/compression hints and
         * other Linux-only flags do not describe BSD flags. */
    }
    __linux_syscall(3,held,0,0,0,0,0);
    if(rc==0)*flags=((first&0x10)?0x20000:0)|((first&0x20)?0x40000:0)|((first&0x40)?1:0);
    return rc;
}
/* STATX_ATTR_MOUNT_ROOT is a descriptor fact. Before publishing a negative,
 * require that the descriptor's current canonical namespace path still opens
 * this same mount/object, refusing a covered/moved attachment rather than
 * guessing from the pathname. Visible stacked/bind roots report mountpoint. */
static int attr_mount(int fd,const struct attr_linux_statx *before,uint32_t *status)
{
    if(!(before->attributes_mask&0x2000) || !(before->mask&0x1000))return 1;
    char link[48],path[4096];attr_fdpath(fd,link);
    int n=__linux_syscall(89,(long)link,(long)path,sizeof(path)-1,0,0,0);
    if(n<0)return n;
    if(n==(int)sizeof(path)-1)return -36;
    path[n]=0;
    int current=__linux_syscall(257,-100,(long)path,0x2a0000,0,0,0);
    if(current<0)return current;
    struct attr_linux_statx after={0};
    int rc=__linux_syscall(332,current,(long)"",0x1100,0x1fff,(long)&after,0);
    if(rc>=0 && !attr_same(before,&after))rc=-116;
    __linux_syscall(3,current,0,0,0,0,0);
    if(rc>=0)*status=(before->attributes&0x2000)?1:0;
    return rc;
}
/* Real Linux faccessat2(fd, "", mode, AT_EMPTY_PATH|AT_EACCESS) query for
 * ATTR_CMN_USERACCESS. Only ENOSYS triggers RETURNED_ATTRS omission; ordinary
 * denials leave that mode bit clear and unexpected errors propagate. */
static int attr_useraccess(int fd,uint32_t *perms)
{
    *perms=0;
    for(unsigned mode=4;mode;mode>>=1) {
        int rc=__linux_syscall(439,fd,(long)"",mode,0x1200,0,0);
        if(rc==0)*perms|=mode;
        else if(rc==-38){*perms=0;return 1;}
        else if(rc!=-13 && rc!=-30 && rc!=-2 && rc!=-40)return rc<0?rc:-5;
    }
    return 0;
}
/* XNU vfs_attrlist.c:385,565,1929-1953 backs ATTR_CMN_FNDRINFO with the
 * 32-byte FinderInfo extended attribute (user.com.apple.FinderInfo on Linux).
 * Absence or wrong length is omitted via RETURNED_ATTRS rather than failing. */
static int attr_finderinfo(int fd,const struct attr_linux_statx *st,unsigned char out[32])
{
    if((st->mode&0170000)==0120000)return 1;
    char p[48];attr_fdpath(fd,p);
    long rc=__linux_syscall(191,(long)p,(long)"user.com.apple.FinderInfo",(long)out,32,0,0);
    if(rc==32)return 0;
    if(rc>=0 || rc==-61 || rc==-95 || rc==-1 || rc==-13)return 1;
    return (int)rc;
}
static void attr_patch_u32(struct attr_record *r,size_t at,uint32_t value)
{
    for(size_t i=0;i<4;i++)r->bytes[at+i]=((const unsigned char *)&value)[i];
}
static unsigned attr_objtype(uint16_t mode)
{
    unsigned t=mode&0170000;
    return t==0100000?1:t==0040000?2:t==0060000?3:t==0020000?4:
           t==0120000?5:t==0140000?6:t==0010000?7:0;
}
static void attr_statx_common(const struct attr_linux_statx *st,unsigned type,
                              uint32_t *common,uint32_t *files,uint32_t *extended)
{
    /* The opened descriptor selects the object in the exposed filesystem
     * namespace, including a FUSE wrapper inode. Never substitute physical
     * APFS IDs. XNU vfs_attrlist.c:2082-2088,2445-2455 uses va_fileid and
     * explicitly falls back to it for LINKID. STATX_INO is required. No
     * pinned parent or clone metadata backend exists here. */
    if(st->mask&0x100){*common|=0x02000000U;*extended|=0x10U;}
    if(st->mask&0x800)*common|=0x200U;
    if(st->mask&0x40)*common|=0x400U;
    if(st->mask&0x80)*common|=0x800U;
    if(st->mask&0x20)*common|=0x1000U;
    if(st->mask&8)*common|=0x8000U;
    if(st->mask&0x10)*common|=0x10000U;
    if(st->mask&2)*common|=0x20000U;
    if(type!=2 && (st->mask&4))*files|=1U;
    /* STATX_SIZE and STATX_BLOCKS describe the held regular file's data.
     * Resource-fork allocation, Finder info, ACLs and GUIDs have no checked
     * translation here. Do not assert their absence or manufacture values.
     * XNU vfs_attrlist.c:2362-2386 permits data/total metadata substitutes. */
    if(type==1 && (st->mask&0x200))*files|=0x200U;
    if(type==1 && (st->mask&0x400) && st->blocks<=INT64_MAX/512)*files|=0x400U;
}
/* XNU vnode.h:741 va_nchildren is the number of items, not st_nlink.
 * Count actual non-dot entries on an independent open description so this
 * never changes the caller's enumeration cookie. Validate the pinned object
 * before and after; lookup/read failures become named error records. */
static int bulk_children(int fd,const struct attr_linux_statx *before,uint32_t *count)
{
    int held=__linux_syscall(257,fd,(long)".",0x90800,0,0,0);
    if(held<0)return held;
    struct attr_linux_statx st={0};uint32_t total=0;
    int rc=__linux_syscall(332,held,(long)"",0x1100,0x1fff,(long)&st,0);
    if(rc>=0 && !attr_same(before,&st))rc=-116;
    unsigned char entries[8192];
    while(rc>=0) {
        int bytes=__linux_syscall(217,held,(long)entries,sizeof(entries),0,0,0);
        if(bytes<=0){rc=bytes;break;}
        size_t pos=0;
        while(pos<(size_t)bytes) {
            uint16_t width;
            if((size_t)bytes-pos<20){rc=-5;break;}
            for(size_t i=0;i<2;i++)((unsigned char *)&width)[i]=entries[pos+16+i];
            if(width<20 || width>(size_t)bytes-pos){rc=-5;break;}
            const char *name=(const char *)entries+pos+19;size_t length=0;
            while(length<(size_t)width-19 && name[length])length++;
            if(!length || length==(size_t)width-19){rc=-5;break;}
            if(!((length==1 && name[0]=='.') ||
                 (length==2 && name[0]=='.' && name[1]=='.'))) {
                if(total==UINT32_MAX){rc=-75;break;}
                total++;
            }
            pos+=width;
        }
        if(rc<0)break;
    }
    if(rc>=0) {
        rc=__linux_syscall(332,held,(long)"",0x1100,0x1fff,(long)&st,0);
        if(rc>=0 && !attr_same(before,&st))rc=-116;
    }
    __linux_syscall(3,held,0,0,0,0,0);
    if(rc>=0)*count=total;
    return rc;
}
/* XNU vfs_attrlist.c:2225-2253 adds resource-fork length and rounded
 * block allocation when the ResourceFork xattr is present on regular files. */
static int attr_rsrc_size(int fd,const struct attr_linux_statx *st,
                          uint64_t *rlength,uint64_t *ralloc)
{
    if((st->mode&0170000)!=0100000){*rlength=0;*ralloc=0;return 0;}
    char p[48];attr_fdpath(fd,p);
    long rc=__linux_syscall(191,(long)p,(long)"user.com.apple.ResourceFork",0,0,0,0);
    if(rc<0) {
        if(rc==-61 || rc==-95 || rc==-1 || rc==-13 || rc==-2){*rlength=0;*ralloc=0;return 0;}
        return (int)rc;
    }
    uint64_t rlen=(uint64_t)rc;
    uint64_t blk=st->blocksize?(uint64_t)st->blocksize:512ULL;
    if(rlen>UINT64_MAX-(blk-1))return -75;
    *rlength=rlen;
    *ralloc=rlen?(((rlen+blk-1)/blk)*blk):0;
    return 0;
}
struct attr_values {
    struct xsim_attrs req;
    uint32_t common,dirs,files,extended;
    uint32_t type,devid,flags,useraccess,children,mountstatus,realdev;
    uint32_t fsid[2];
    uint64_t totalsize,totalalloc;
    unsigned char fndrinfo[32];
    const struct attr_linux_statx *st;
    const char *name;
    size_t namelen;
    const char *fullpath;
    size_t pathlen;
    uint64_t options;
};
/* XNU retains the original requested fixed-size reservation even after
 * fixupattrs omits unsupported fields (vfs_attrlist.c:2899-2909,
 * 2948,3040-3047). Compact valid fields precede zeroed unused space;
 * variable data starts at that original boundary. */
static size_t attr_fixed_size(struct xsim_attrs a,unsigned type)
{
    static const struct {uint32_t bit;unsigned size;} widths[]={
        {0x20000000,4},{1,8},{2,4},{4,8},{8,4},{0x200,16},{0x400,16},{0x800,16},{0x1000,16},
        {0x4000,32},{0x8000,4},{0x10000,4},{0x20000,4},{0x40000,4},{0x80000,4},
        {0x100000,4},{0x200000,4},{0x400000,8},{0x800000,16},{0x1000000,16},
        {0x02000000,8},{0x04000000,8},{0x08000000,8},{0x10000000,16},{0x40000000,4},{0x80000000U,20}};
    size_t fixed=4;
    for(size_t i=0;i<sizeof(widths)/sizeof(widths[0]);i++)
        if(a.common&widths[i].bit)fixed+=widths[i].size;
    if(type==2) {
        if(a.directory&1)fixed+=4;
        if(a.directory&2)fixed+=4;
        if(a.directory&4)fixed+=4;
    } else {
        if(a.file&1)fixed+=4;
        if(a.file&2)fixed+=8;
        if(a.file&4)fixed+=8;
        if(a.file&0x200)fixed+=8;
        if(a.file&0x400)fixed+=8;
        if(a.file&0x1000)fixed+=8;
        if(a.file&0x2000)fixed+=8;
    }
    if(a.fork&0x10)fixed+=8;
    if(a.fork&0x40)fixed+=4;
    if(a.fork&0x100)fixed+=8;
    if(a.fork&0x200)fixed+=8;
    return fixed;
}
static void attr_pack_record(struct attr_record *r,const struct attr_values *v)
{
    r->cursor=0;
    attr_u32(r,0);
    if(v->req.common&0x80000000U) {
        attr_u32(r,v->common);attr_u32(r,0);attr_u32(r,v->dirs);
        attr_u32(r,v->files);attr_u32(r,v->extended);
    }
    uint32_t pack=(v->options&8)?v->req.common:v->common;
    if(pack&0x20000000U)attr_u32(r,0); /* This operation completed successfully. */
    size_t name_reference=0;
    if(pack&1){name_reference=r->cursor;attr_u32(r,0);attr_u32(r,(uint32_t)v->namelen);}
    /* Builds without the guest identity backend retain XNU's invalid slot. */
    if(pack&2)attr_u32(r,(v->common&2)?v->devid:0);
    if(pack&4)attr_bytes(r,v->fsid,8);
    if(pack&8)attr_u32(r,v->type);
    struct attr_linux_time zero={0};
    if(pack&0x200)attr_time(r,(v->common&0x200)?v->st->birth:zero);
    if(pack&0x400)attr_time(r,(v->common&0x400)?v->st->modify:zero);
    if(pack&0x800)attr_time(r,(v->common&0x800)?v->st->change:zero);
    if(pack&0x1000)attr_time(r,(v->common&0x1000)?v->st->access:zero);
    if(pack&0x4000) {
        static const unsigned char zero32[32]={0};
        attr_bytes(r,(v->common&0x4000U)?v->fndrinfo:zero32,32);
    }
    if(pack&0x8000)attr_u32(r,(v->common&0x8000)?v->st->uid:0);
    if(pack&0x10000)attr_u32(r,(v->common&0x10000)?v->st->gid:0);
    if(pack&0x20000)attr_u32(r,(v->common&0x20000)?v->st->mode:0);
    if(pack&0x40000)attr_u32(r,(v->common&0x40000)?v->flags:0);
    if(pack&0x80000)attr_u32(r,0);
    if(pack&0x100000)attr_u32(r,0);
    if(pack&0x200000U)attr_u32(r,(v->common&0x200000U)?v->useraccess:0);
    size_t security_reference=0;
    if(pack&0x400000){security_reference=r->cursor;attr_u32(r,0);attr_u32(r,0);}
    if(pack&0x800000)r->cursor+=16; /* invalid owner GUID */
    if(pack&0x1000000)r->cursor+=16; /* invalid group GUID */
    uint64_t fileid=(v->common&0x02000000)?v->st->inode:0, zero64=0;
    if(pack&0x02000000)attr_bytes(r,&fileid,8);
    if(pack&0x04000000)attr_bytes(r,&zero64,8);
    size_t path_reference=0;
    if(pack&0x08000000U){path_reference=r->cursor;attr_u32(r,0);attr_u32(r,(uint32_t)v->pathlen);}
    if(pack&0x10000000)attr_time(r,zero);
    if(pack&0x40000000)attr_u32(r,0);
    if(v->type==2) {
        uint32_t d=(v->options&8)?v->req.directory:v->dirs;
        if(d&1)attr_u32(r,0);
        if(d&2)attr_u32(r,(v->dirs&2)?v->children:0);
        if(d&4)attr_u32(r,(v->dirs&4)?v->mountstatus:0);
    } else {
        uint32_t f=(v->options&8)?v->req.file:v->files;
        if(f&1)attr_u32(r,(v->files&1)?v->st->links:0);
        uint64_t totalsize=(v->files&2)?v->totalsize:0,totalalloc=(v->files&4)?v->totalalloc:0;
        if(f&2)attr_bytes(r,&totalsize,8);
        if(f&4)attr_bytes(r,&totalalloc,8);
        uint64_t data=(v->files&0x200)?v->st->size:0, allocation=(v->files&0x400)?v->st->blocks*512:0;
        if(f&0x200)attr_bytes(r,&data,8);
        if(f&0x400)attr_bytes(r,&allocation,8);
        if(f&0x1000)attr_bytes(r,&zero64,8);
        if(f&0x2000)attr_bytes(r,&zero64,8);
    }
    uint32_t e=(v->options&8)?v->req.fork:v->extended;
    uint64_t linkid=(v->extended&0x10)?v->st->inode:0;
    if(e&0x10)attr_bytes(r,&linkid,8);
    if(e&0x40)attr_u32(r,(v->extended&0x40)?v->realdev:0);
    if(e&0x100)attr_bytes(r,&zero64,8);
    if(e&0x200)attr_bytes(r,&zero64,8);
    r->cursor=attr_fixed_size(v->req,v->type);
    if(name_reference) {
        attr_patch_u32(r,name_reference,(uint32_t)(r->cursor-name_reference));
        attr_bytes(r,v->name,v->namelen);
        while(r->cursor&3)r->bytes[r->cursor++]=0;
    }
    if(security_reference) {
        /* XNU attr_pack_common:2051-2064 packs a zero-length invalid ACL
         * reference when PACK_INVAL is requested; its validity bit stays off. */
        attr_patch_u32(r,security_reference,(uint32_t)(r->cursor-security_reference));
    }
    if(path_reference) {
        attr_patch_u32(r,path_reference,(uint32_t)(r->cursor-path_reference));
        attr_bytes(r,v->fullpath,v->pathlen);
        while(r->cursor&3)r->bytes[r->cursor++]=0;
    }
}
static long attr_modern_fd(int fd,struct xsim_attrs a,void *buffer,size_t capacity,
                           unsigned long options,int require_linked)
{
    int (*translate)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ERRNO_POINTER_DELTA);
    if(options&~0x2dUL)return -45;
    long result=0;
    struct attr_linux_statx st={0};
    int error=__linux_syscall(332,fd,(long)"",0x1100,((a.directory&6U)||(a.common&0x40000U))?0x1fff:0xfff,(long)&st,0);
    if(error<0)return translate(error);
    if(require_linked && (st.mask&4) && !st.links)return -2;
    if(capacity<4)return -34;
    if(a.count!=5 || a.reserved)return -22;
    /* Never reinterpret legacy fork bits as extended common attributes.
     * XNU vfs_attrlist.c:3338-3374 also requires extended mode for the
     * recycled GEN_COUNT/DOCUMENT_ID bits and RETURNED_ATTRS for PACK_INVAL. */
    if((a.common&0x180000 && !(options&0x20)) ||
       (a.fork && !(options&0x20)) ||
       ((options&0x20) && (a.fork&3)) ||
       ((options&8) && !(a.common&0x80000000U))) return -22;
    /* XNU vfs_attrlist.c:2091-2096 packs FULLPATH with other common,
     * type-specific and extended attributes. Reuse this held descriptor and
     * the existing validity/slot packer. The separate volume backend has no
     * FULLPATH implementation; do not silently omit it there. */
    if((a.common&0x08000000U) && a.volume)return -45;
    if(a.volume)return attr_volume(fd,a,buffer,capacity,options);
    /* CSI and InstalledContentLibrary request Finder info, ACL and owner
     * GUIDs, directory entry counts, and file total/alloc sizes. Recognize
     * their actual layouts; unavailable metadata is omitted with
     * RETURNED_ATTRS, not ENOTSUP (XNU vfs_attrlist.c:2868-2910,3096-3108). */
    if((a.common&~0xffffde0fU) || (a.directory&~7U) ||
       (a.file&~0x3607U) || (a.fork&~0x350U)) return -45;
    if(!(st.mask&1))return -45;
    unsigned type=attr_objtype(st.mode);
    if(!type)return -45;
    struct attr_values v={0};
    v.req=a;v.common=0x80000008U;v.type=type;v.st=&st;v.options=options;
    /* XNU vfs_attrlist.c:1725-1728: successful nonbulk ERROR is packed
     * before NAME only without RETURNED_ATTRS or with PACK_INVAL. */
    if((a.common&0x20000000U) && (!(a.common&0x80000000U) || (options&8)))v.common|=0x20000000U;
    if(a.common&0x4000U) {
        error=attr_finderinfo(fd,&st,v.fndrinfo);
        if(error<0)return translate(error);
        if(!error)v.common|=0x4000U;
    }
    if(a.common&0x40000U) {
        error=attr_flags(fd,&st,&v.flags);
        if(error<0)return translate(error);
        if(!error)v.common|=0x40000U;
    }
    if(a.common&0x200000U) {
        error=attr_useraccess(fd,&v.useraccess);
        if(error<0)return translate(error);
        if(!error)v.common|=0x200000U;
    }
    char canonical[4120]={0};
    if(a.common&0x08000000U) {
        error=attr_fullpath(fd,canonical);
        if(error<0)return translate(error);
        while(v.pathlen<4096 && canonical[v.pathlen])v.pathlen++;
        if(v.pathlen==4096)return -63;
        v.pathlen++;v.fullpath=canonical;v.common|=0x08000000U;
    }
    char name[4096];
    if(a.common&1) {
        char link[48];attr_fdpath(fd,link);
        int length=__linux_syscall(89,(long)link,(long)name,sizeof(name)-1,0,0,0);
        if(length<0)return translate(length);
        if(length==(int)sizeof(name)-1)return -63;
        name[length]=0;
        size_t first=0;
        for(int i=0;i<length;i++)if(name[i]=='/' && i+1<length)first=(size_t)i+1;
        v.namelen=(size_t)length-first+1;
        for(size_t i=0;i<v.namelen;i++)name[i]=name[first+i];
        v.name=name;v.common|=1;
    }
    uint64_t fs[15]={0}; /* Linux struct statfs, f_fsid at offset 56. */
    if((a.common&4) || (a.fork&0x40)) {
        error=__linux_syscall(138,fd,(long)fs,0,0,0,0);
        if(error<0)return translate(error);
    }
    uint32_t identity[2]={0};
#ifdef XSIM_FILESYSTEM_IDENTITY
    /* XNU kpi_vfs.c:2992-2994 defaults va_fsid to the mount FSID low word;
     * vfs_attrlist.c:1734-1748 and vfs_vnops.c:1568-1573 use it for DEVID
     * and st_dev. Use the same checked guest identity as our stat producers,
     * on this held descriptor, never a Linux device or mount-ID truncation. */
    if((a.common&6) || (a.fork&0x40)) {
        error=xsim_filesystem_identity(fd,identity);
        if(error)return error;
    }
    if(a.common&2) {
        /* dev_t is a 32-bit bit pattern; NODEV (-1) is reserved. */
        if(!identity[0] || identity[0]==UINT32_MAX)return -84;
        v.common|=2;
    }
#endif
    if((a.common&4) || (a.fork&0x40)) {
#ifdef XSIM_FILESYSTEM_IDENTITY
        for(size_t i=0;i<8;i++)((unsigned char *)&fs[7])[i]=((unsigned char *)identity)[i];
#endif
        v.common|=4;v.extended|=0x40;
    }
    v.devid=identity[0];
    for(size_t i=0;i<8;i++)((unsigned char *)v.fsid)[i]=((unsigned char *)&fs[7])[i];
    v.realdev=v.fsid[0];
    attr_statx_common(&st,type,&v.common,&v.files,&v.extended);
    /* Linux st_nlink includes '.' and child '..' references. It cannot be
     * substituted for va_dirlinkcount (vnode.h:742). Omit it. Mount-root
     * status is available only when statx explicitly supports that flag. */
    if(type==2 && (a.directory&2U)) {
        error=bulk_children(fd,&st,&v.children);
        if(error<0)return translate(error);
        v.dirs|=2U;
    }
    if(type==2 && (a.directory&4)) {
        error=attr_mount(fd,&st,&v.mountstatus);
        if(error<0)return translate(error);
        if(!error)v.dirs|=4;
    }
    if(type==1 && (a.file&6U)) {
        uint64_t rlength=0,ralloc=0;
        error=attr_rsrc_size(fd,&st,&rlength,&ralloc);
        if(error<0)return translate(error);
        if((a.file&2U) && (st.mask&0x200) && st.size<=(uint64_t)INT64_MAX-rlength) {
            v.totalsize=st.size+rlength;v.files|=2U;
        }
        if((a.file&4U) && (st.mask&0x400) && st.blocks<=(uint64_t)INT64_MAX/512 &&
           st.blocks*512<=(uint64_t)INT64_MAX-ralloc) {
            v.totalalloc=st.blocks*512+ralloc;v.files|=4U;
        }
    }
    v.common&=a.common;v.dirs&=a.directory;v.files&=a.file;v.extended&=a.fork;
    /* Outside the checked FLAGS/USERACCESS backends above, no flags value is
     * claimed. No backend for generation/document IDs, added time, protection
     * class or extended flags. No validity bit or purported value for them.
     * PACK_INVAL emits their specified zero placeholders with clear bits.
     * Without RETURNED_ATTRS, XNU returns EINVAL for unavailable metadata. */
    if(!(a.common&0x80000000U) &&
       ((a.common&~v.common) || ((type==2?a.directory:a.file)&~(type==2?v.dirs:v.files)) ||
        (a.fork&~v.extended))) return -22;
    struct attr_record r={{0},0};
    attr_pack_record(&r,&v);
    size_t size=r.cursor;
    /* XNU nonbulk allocated==needed here (vfs_attrlist.c:2948,3051).
     * Its length word uses allocation/needed, not copy_size (:3094,3108). */
    attr_patch_u32(&r,0,(uint32_t)size);
    if(capacity>size)capacity=size;
    result=attr_copy(buffer,r.bytes,capacity,1)?-14:0;
    return result;
}
static long attr_modern(int directory,const char *path,struct xsim_attrs a,
                        void *buffer,size_t capacity,unsigned long options)
{
    struct xsim_vchroot_args lookup;
    int error=attr_path(lookup.path,path);
    if(error)return -error;
    if(!lookup.path[0])return -2;
    int (*atfd)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ATFD_POINTER_DELTA);
    int (*expand)(struct xsim_vchroot_args *)=(void *)((uintptr_t)&__linux_syscall+XSIM_VCHROOT_POINTER_DELTA);
    int (*translate)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ERRNO_POINTER_DELTA);
    lookup.directory=atfd(directory);
    if(lookup.path[0]!='/' && lookup.directory!=-100 &&
       __linux_syscall(72,lookup.directory,1,0,0,0,0)<0)return -9;
    if(options&~0x2dUL)return -45;
    lookup.flags=(options&1)?0:1;
    error=expand(&lookup);
    if(error<0)return translate(error);
    int fd=__linux_syscall(257,lookup.directory,(long)lookup.path,
                          0x200000|0x80000|((options&1)?0x20000:0),0,0,0);
    if(fd<0)return translate(fd);
    long result=attr_modern_fd(fd,a,buffer,capacity,options,1);
    __linux_syscall(3,fd,0,0,0,0,0);
    return result;
}

long xsim_sys_fgetattrlist(int fd,const struct xsim_attrs *attributes,
                           void *buffer,size_t capacity,unsigned long options)
{
    if(fd<0)return -9;
    struct xsim_attrs a;
    if(attr_copy(&a,attributes,sizeof(a),0))return -14;
    if(!(a.common&0x08000000U)) {
        if(a.volume || (a.common&~0x4010U) || (a.directory&~2U) ||
           (a.file&~0x1000U) || a.fork)
            return attr_modern_fd(fd,a,buffer,capacity,options,0);
        long (*original)(int,const struct xsim_attrs *,void *,size_t,unsigned long)=
            (void *)((uintptr_t)&__linux_syscall+XSIM_FGETATTRLIST_POINTER_DELTA);
        return original(fd,attributes,buffer,capacity,options);
    }
    return attr_modern_fd(fd,a,buffer,capacity,options,0);
}

long xsim_sys_getattrlistat(int directory,const char *path,const struct xsim_attrs *attributes,
                           void *buffer,size_t capacity,unsigned long options)
{
    struct xsim_attrs a;
    if(attr_copy(&a,attributes,sizeof(a),0))return -14;
    if(!(a.common&0x08000000)) {
        if(a.volume || (a.common&~0x4010U) || (a.directory&~2U) ||
           (a.file&~0x1000U) || a.fork)
            return attr_modern(directory,path,a,buffer,capacity,options);
        long (*original)(int,const char *,const struct xsim_attrs *,void *,size_t,unsigned long)=
            (void *)((uintptr_t)&__linux_syscall+XSIM_GETATTRLISTAT_POINTER_DELTA);
        return original(directory,path,attributes,buffer,capacity,options);
    }
    return attr_modern(directory,path,a,buffer,capacity,options);
}
long xsim_sys_getattrlist(const char *path,const struct xsim_attrs *attributes,
                         void *buffer,size_t capacity,unsigned long options)
{
    return xsim_sys_getattrlistat(-2,path,attributes,buffer,capacity,options);
}

/* Darwin syscall488. XNU vfs_syscalls.c:9533-9535 requires both swap
 * names to exist; :9717-9725 rejects different mounts with EXDEV; :10240-
 * 10251 validates flags. Linux renameat2 performs the actual atomic exchange
 * and returns its real filesystem/permission errors, with no copy fallback. */
long xsim_sys_renameatx_np(int fromfd,const char *from,int tofd,const char *to,unsigned flags)
{
    if((flags&~0x37U) || (flags&6)==6)return -22;
    if(flags&~6U)return -45; /* no SECLUDE/NOFOLLOW_ANY/RESOLVE_BENEATH backend */
    struct xsim_vchroot_args source,target;
    int error=attr_path(source.path,from);
    if(!error)error=attr_path(target.path,to);
    if(error)return -error;
    int (*atfd)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ATFD_POINTER_DELTA);
    int (*expand)(struct xsim_vchroot_args *)=(void *)((uintptr_t)&__linux_syscall+XSIM_VCHROOT_POINTER_DELTA);
    int (*translate)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ERRNO_POINTER_DELTA);
    source.directory=atfd(fromfd);target.directory=atfd(tofd);
    if((source.path[0]!='/' && source.directory!=-100 && __linux_syscall(72,source.directory,1,0,0,0,0)<0) ||
       (target.path[0]!='/' && target.directory!=-100 && __linux_syscall(72,target.directory,1,0,0,0,0)<0))return -9;
    source.flags=target.flags=0; /* rename names the symlink itself */
    error=expand(&source);if(error<0)return translate(error);
    error=expand(&target);if(error<0)return translate(error);
    error=__linux_syscall(316,source.directory,(long)source.path,target.directory,
                          (long)target.path,(flags&2)?2:(flags&4)?1:0,0);
    return error<0?translate(error):error;
}

/* The measured INODE64 bulk tuple, via the same held-descriptor metadata and
 * identity backends as getattrlist. XNU vfs_attrlist.c:3970-4185 consumes whole
 * entries only after copyout; :4420-4436 returns count, EOF0 or ERANGE.
 * Linux d_off is an opaque64-bit continuation cookie, not an entry count. */
#ifdef XSIM_FILESYSTEM_IDENTITY
static unsigned char bulk_busy;
static long bulk_seek(int fd,int64_t offset,int whence)
{
#ifdef XSIM_BULK_SEEK
    return XSIM_BULK_SEEK(fd,offset,whence);
#else
    long (*raw)(int,long,long,long,long,long,long)=(void *)&__linux_syscall;
    return raw(8,fd,offset,whence,0,0,0);
#endif
}
static int bulk_packet(int directory,const char *name,size_t namelen,uint64_t inode,
                       uint64_t mount,const struct xsim_attrs *a,uint64_t options,
                       struct attr_record *r)
{
    int (*translate)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ERRNO_POINTER_DELTA);
    int fd=__linux_syscall(257,directory,(long)name,0x2a0000,0,0,0);
    int error=fd<0?(int)-translate(fd):0;
    struct attr_linux_statx st={0},after={0};
    uint32_t pair[2]={0};
    struct attr_values v={0};
    v.req=*a;v.common=0x80000009U;v.st=&st;v.name=name;v.namelen=namelen+1;v.options=options;
    if(!error) {
        int rc=__linux_syscall(332,fd,(long)"",0x1100,0x1fff,(long)&st,0);
        if(rc<0)error=(int)-translate(rc);
        else if((st.mask&0x17ff)!=0x17ff)error=45;
        /* NOCROSSMOUNT in XNU's fallback: the mounted-on vnode's metadata
         * is unavailable through Linux openat. Retain the named error row,
         * never silently substitute a different mount's object/FSID. */
        else if(st.mount_id!=mount)error=45;
        else if(st.inode!=inode)error=70;
    }
    if(!error) {
        v.type=attr_objtype(st.mode);
        if(!v.type)error=45;
        else if((a->common&6U) || (a->fork&0x40U)) {
            int rc=xsim_filesystem_identity(fd,pair);
            if(rc)error=-rc;
            else if((a->common&2U) && (!pair[0] || pair[0]==UINT32_MAX))error=84;
            else {
                v.devid=pair[0];v.fsid[0]=pair[0];v.fsid[1]=pair[1];v.realdev=pair[0];
                if(a->common&2U)v.common|=2U;
                if(a->common&4U)v.common|=4U;
                if(a->fork&0x40U)v.extended|=0x40U;
            }
        }
    }
    if(!error) {
        int rc;
        if((a->common&0x20000000U) && (options&8))v.common|=0x20000000U;
        if(a->common&0x4000U) {
            rc=attr_finderinfo(fd,&st,v.fndrinfo);
            if(rc<0)error=(int)-translate(rc);
            else if(!rc)v.common|=0x4000U;
        }
        if(!error && (a->common&0x40000U)) {
            rc=attr_flags(fd,&st,&v.flags);
            if(rc<0)error=(int)-translate(rc);
            else if(!rc)v.common|=0x40000U;
        }
        if(!error && (a->common&0x200000U)) {
            rc=attr_useraccess(fd,&v.useraccess);
            if(rc<0)error=(int)-translate(rc);
            else if(!rc)v.common|=0x200000U;
        }
        if(!error && v.type==2 && (a->directory&2U)) {
            rc=bulk_children(fd,&st,&v.children);
            if(rc<0)error=(int)-translate(rc);else v.dirs|=2U;
        }
        if(!error && v.type==2 && (a->directory&4U)) {
            rc=attr_mount(fd,&st,&v.mountstatus);
            if(rc<0)error=(int)-translate(rc);
            else if(!rc)v.dirs|=4U;
        }
        if(!error && v.type==1 && (a->file&6U)) {
            uint64_t rlength=0,ralloc=0;
            rc=attr_rsrc_size(fd,&st,&rlength,&ralloc);
            if(rc<0)error=(int)-translate(rc);
            else {
                if((a->file&2U) && (st.mask&0x200) && st.size<=(uint64_t)INT64_MAX-rlength) {
                    v.totalsize=st.size+rlength;v.files|=2U;
                }
                if((a->file&4U) && (st.mask&0x400) && st.blocks<=(uint64_t)INT64_MAX/512 &&
                   st.blocks*512<=(uint64_t)INT64_MAX-ralloc) {
                    v.totalalloc=st.blocks*512+ralloc;v.files|=4U;
                }
            }
        }
        if(!error) {
            rc=__linux_syscall(332,fd,(long)"",0x1100,0x1fff,(long)&after,0);
            if(rc<0)error=(int)-translate(rc);
            else if(!attr_same(&st,&after))error=70;
        }
    }
    if(fd>=0)__linux_syscall(3,fd,0,0,0,0,0);
    if(error) {
        /* XNU get_error_attributes(:3850-3946): compact NAME+ERROR only.
         * Successful RETURNED_ATTRS/nonPACK rows omit ERROR (:1725-1728),
         * retaining the requested fixed reservation before variable NAME. */
        r->cursor=0;attr_u32(r,0);
        attr_u32(r,0xa0000001U);attr_u32(r,0);attr_u32(r,0);attr_u32(r,0);attr_u32(r,0);
        attr_u32(r,(uint32_t)error);
        size_t reference=r->cursor;attr_u32(r,0);attr_u32(r,(uint32_t)namelen+1);
        attr_patch_u32(r,reference,(uint32_t)(r->cursor-reference));
        attr_bytes(r,name,namelen+1);
        while(r->cursor&3)r->bytes[r->cursor++]=0;
        return error;
    }
    attr_statx_common(&st,v.type,&v.common,&v.files,&v.extended);
    v.common&=a->common;v.dirs&=a->directory;v.files&=a->file;v.extended&=a->fork;
    attr_pack_record(r,&v);
    return 0;
}
#endif
long xsim_sys_getattrlistbulk(int directory,const struct xsim_attrs *attributes,
                             void *buffer,size_t capacity,uint64_t options)
{
#ifndef XSIM_FILESYSTEM_IDENTITY
    (void)directory;(void)attributes;(void)buffer;(void)capacity;(void)options;
    return -45;
#else
    struct xsim_attrs a;
    if(attr_copy(&a,attributes,sizeof(a),0))return -14;
    if(a.count!=5 || a.reserved || a.volume || (a.common&0x80000001U)!=0x80000001U || (a.fork&3U))return -22;
    /* Support the full modern non-FULLPATH attribute set across Foundation,
     * InstalledContentLibrary, and CoreServicesInternal callers. Bulk
     * implicitly enables extended mode in XNU vfs_attrlist.c:4283. */
    if((options&~0x28ULL) || (a.common&~0xf7ffde0fU) || (a.directory&~7U) ||
       (a.file&~0x3607U) || (a.fork&~0x350U))return -45;
    if(capacity<=32)return -34;
    if(capacity>1024*1024)return -45;
    if(__atomic_test_and_set(&bulk_busy,__ATOMIC_ACQUIRE))return -35;
    int (*translate)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ERRNO_POINTER_DELTA);
    int held=__linux_syscall(72,directory,1030,0,0,0,0);
    long result=0;int count=0;int64_t committed=-1;
    if(held<0){result=translate(held);goto done;}
    struct attr_linux_statx parent={0},current={0};uint32_t pair[2],again[2];
    int rc=__linux_syscall(332,held,(long)"",0x1100,0x1fff,(long)&parent,0);
    if(rc<0){result=translate(rc);goto done;}
    if((parent.mode&0170000)!=0040000){result=-20;goto done;}
    if((parent.mask&0x17ff)!=0x17ff){result=-45;goto done;}
    rc=xsim_filesystem_identity(held,pair);if(rc){result=rc;goto done;}
    committed=bulk_seek(held,0,1);
    if(committed<0){result=translate((int)committed);goto done;}
    unsigned char entries[8192];size_t used=0;
    for(;;) {
        int n=__linux_syscall(217,held,(long)entries,sizeof(entries),0,0,0);
        if(n<0){result=translate(n);break;}
        if(!n){result=count;break;} /* Zero is backed by actual EOF. */
        size_t pos=0;
        while(pos<(size_t)n) {
            uint64_t inode;int64_t cookie;uint16_t length;
            if((size_t)n-pos<20){result=-5;goto done;}
            for(size_t j=0;j<8;j++){((unsigned char *)&inode)[j]=entries[pos+j];((unsigned char *)&cookie)[j]=entries[pos+8+j];}
            for(size_t j=0;j<2;j++)((unsigned char *)&length)[j]=entries[pos+16+j];
            if(length<20 || length>(size_t)n-pos || cookie<0){result=-5;goto done;}
            const char *name=(const char *)entries+pos+19;size_t len=0;
            while(len<(size_t)length-19 && name[len])len++;
            if(!len || len==(size_t)length-19 || len>255){result=-5;goto done;}
            for(size_t j=0;j<len;j++)if(name[j]=='/'){result=-5;goto done;}
            if((len==1 && name[0]=='.') || (len==2 && name[0]=='.' && name[1]=='.')) {
                committed=cookie;pos+=length;continue;
            }
            if(!inode){result=-5;goto done;}
            struct attr_record record={{0},0};
            (void)bulk_packet(held,name,len,inode,parent.mount_id,&a,options,&record);
            size_t bytes=record.cursor,padded=(bytes+7)&~(size_t)7;
            if(bytes>capacity-used){result=count?count:-34;goto done;}
            if(padded<=capacity-used)record.cursor=padded;
            attr_patch_u32(&record,0,(uint32_t)record.cursor);
            rc=__linux_syscall(332,held,(long)"",0x1100,0x1fff,(long)&current,0);
            if(rc<0){result=translate(rc);goto done;}
            if(!attr_same(&parent,&current)){result=-70;goto done;}
            rc=xsim_filesystem_identity(held,again);
            if(rc){result=rc;goto done;}
            if(pair[0]!=again[0] || pair[1]!=again[1]){result=-70;goto done;}
            if(attr_copy((unsigned char *)buffer+used,record.bytes,record.cursor,1)){result=-14;goto done;}
            count++;used+=record.cursor;committed=cookie;pos+=length;
            if(capacity-used<=32){result=count;goto done;}
        }
        /* getdents advanced to the end of this batch; continue there. */
    }
done:
    if(held>=0) {
        if(committed>=0) {
            long seek=bulk_seek(held,committed,0);
            if(seek<0)result=translate((int)seek);
        }
        __linux_syscall(3,held,0,0,0,0,0);
    }
    __atomic_clear(&bulk_busy,__ATOMIC_RELEASE);
    /* XNU gives successfully copied records precedence over a later error. */
    return count?count:result;
#endif
}

/* Bulk access uses the server's selected real credential, including groups.
 * No Linux credentials of the calling thread are changed. The raw-fork worker
 * makes no libc/Mach calls and exits before returning into Darling. */
extern long xsim_sys_getuid(void) __attribute__((weak)),xsim_sys_getgid(void) __attribute__((weak));
extern long xsim_sys_gettid(uint32_t *,uint32_t *) __attribute__((weak)),xsim_sys_getgroups(uint32_t,uint32_t *) __attribute__((weak));
static int accessx_probe(int directory,const char *path,int flags,int (*translate)(int))
{
    int answer=0;
    long rc=__linux_syscall(439,directory,(long)path,0,0,0,0);
    if(rc<0)return -translate(rc);
    unsigned f=(unsigned)flags,mode=f&7;
    if(f&0x3ffe00U) {
        /* Linux R/W/X are equivalent for these three rights only.
         * ACL deletion/append/metadata/ownership are not guessed. */
        if(f&~0xe00U)answer=45;
        mode=((f&0x200)?4:0)|((f&0x400)?2:0)|((f&0x800)?1:0);
    } else if(f&~7U)answer=45;
    if(!answer) {
        rc=__linux_syscall(439,directory,(long)path,mode,0,0,0);
        if(rc<0)answer=-translate(rc);
    }
    return answer;
}
static int accessx_check(const char *path,int flags)
{
    struct xsim_vchroot_args a;
    int e=attr_path(a.path,path);if(e)return e;
    int (*expand)(struct xsim_vchroot_args *)=(void *)((uintptr_t)&__linux_syscall+XSIM_VCHROOT_POINTER_DELTA);
    int (*translate)(int)=(void *)((uintptr_t)&__linux_syscall+XSIM_ERRNO_POINTER_DELTA);
    a.flags=1; /* VCHROOT_FOLLOW, matching XNU FOLLOW lookup. */
    a.directory=-100;e=expand(&a);if(e<0)return -translate(e);
    if(!xsim_sys_getuid || !xsim_sys_getgid || !xsim_sys_gettid || !xsim_sys_getgroups)return 45;
    uint32_t uid,gid,groups[16];
    long r=xsim_sys_gettid(&uid,&gid);
    if(r==-3) {
        r=xsim_sys_getuid();if(r<0)return -r;uid=(uint32_t)r;
        r=xsim_sys_getgid();if(r<0)return -r;gid=(uint32_t)r;
    } else if(r<0)return -r;
    long n=xsim_sys_getgroups(16,groups);if(n<=0 || n>16)return n<0?-n:45;
    /* kauth_cred_copy_real replaces groups[0], swapping if already present. */
    for(long i=1;i<n;i++)if(groups[i]==gid){groups[i]=groups[0];break;}
    groups[0]=gid;
    uint32_t linux_groups[16];
    int ln=__linux_syscall(115,16,(long)linux_groups,0,0,0,0);
    int same=ln>=0 && __linux_syscall(102,0,0,0,0,0,0)==(int)uid &&
        __linux_syscall(104,0,0,0,0,0,0)==(int)gid;
    for(int i=0;i<ln && same;i++) {
        int found=linux_groups[i]==gid;
        for(long j=1;j<n;j++)if(linux_groups[i]==groups[j])found=1;
        if(!found)same=0;
    }
    for(long i=1;i<n && same;i++) {
        int found=groups[i]==gid;
        for(int j=0;j<ln;j++)if(groups[i]==linux_groups[j])found=1;
        if(!found)same=0;
    }
    if(same)return accessx_probe(a.directory,a.path,flags,translate);
    int pipefd[2];r=__linux_syscall(293,(long)pipefd,02000000,0,0,0,0);
    if(r<0)return -translate(r);
    unsigned long all_signals=~0UL,old_signals=0;
    long masked=__linux_syscall(14,0,(long)&all_signals,(long)&old_signals,8,0,0);
    if(masked<0) {
        __linux_syscall(3,pipefd[0],0,0,0,0,0);
        __linux_syscall(3,pipefd[1],0,0,0,0,0);
        return -translate(masked);
    }
    r=__linux_syscall(57,0,0,0,0,0,0);
    if(r==0) {
        __linux_syscall(3,pipefd[0],0,0,0,0,0);
        int answer=0;
        long rc=__linux_syscall(116,n,(long)groups,0,0,0,0);
        if(!rc)rc=__linux_syscall(119,gid,gid,gid,0,0,0);
        if(!rc)rc=__linux_syscall(117,uid,uid,uid,0,0,0);
        if(rc<0)answer=45; /* credentials cannot be installed, not an access denial */
        else answer=accessx_probe(a.directory,a.path,flags,translate);
        __linux_syscall(1,pipefd[1],(long)&answer,sizeof(answer),0,0,0);
        __linux_syscall(60,0,0,0,0,0,0);
        __builtin_unreachable();
    }
    __linux_syscall(3,pipefd[1],0,0,0,0,0);
    int answer=5,status=0;long bytes=-1,waited=-1;
    if(r>0) {
        do {bytes=__linux_syscall(0,pipefd[0],(long)&answer,sizeof(answer),0,0,0);}while(bytes==-4);
        do {waited=__linux_syscall(61,r,(long)&status,0,0,0,0);}while(waited==-4);
    }
    __linux_syscall(3,pipefd[0],0,0,0,0,0);
    __linux_syscall(14,2,(long)&old_signals,0,8,0,0);
    if(r<0)return -translate(r);
    return bytes==sizeof(answer)&&waited==r&&status==0?answer:5;
}
#define AX_COPY attr_copy
#define AX_CHECK accessx_check
#include "access_extended.h"
long xsim_sys_access_extended(const void *entries,size_t size,int *results,uint32_t uid)
{return accessx_run(entries,size,results,uid);}
#undef AX_COPY
#undef AX_CHECK
