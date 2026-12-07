#include "filesystem_identity.h"
extern int xsim_filesystem_identity_rpc(int, uint64_t, uint64_t *, uint32_t *, uint32_t *);
/* Shared across threads, inherited by fork, never reset after disconnect.
 * Exec drops this state together with the executable's filesystem caches. */
static uint64_t owner_epoch;

#ifdef XSIM_FILESYSTEM_IDENTITY_CACHE
extern int __linux_syscall(int, long, long, long, long, long, long);

struct xsim_id_sx_time {
    int64_t sec;
    uint32_t nano;
    uint32_t pad;
};
struct xsim_id_statx {
    uint32_t mask;
    uint32_t blksize;
    uint64_t attrs;
    uint32_t links;
    uint32_t uid;
    uint32_t gid;
    uint16_t mode;
    uint16_t pad;
    uint64_t ino;
    uint64_t size;
    uint64_t blocks;
    uint64_t attrs_mask;
    struct xsim_id_sx_time atime;
    struct xsim_id_sx_time btime;
    struct xsim_id_sx_time ctime;
    struct xsim_id_sx_time mtime;
    uint32_t rmajor;
    uint32_t rminor;
    uint32_t major;
    uint32_t minor;
    uint64_t mount_id;
    uint64_t rest[13];
};
_Static_assert(sizeof(struct xsim_id_statx) == 256, "statx");
_Static_assert(__builtin_offsetof(struct xsim_id_statx, mount_id) == 144, "mount_id offset");

#define XSIM_FSID_CACHE_SLOTS 64U
struct xsim_fsid_cache_entry {
    uint64_t mount_id;
    uint64_t f_type;
    uint64_t epoch;
    uint32_t low;
    uint32_t high;
};
static struct xsim_fsid_cache_entry fsid_cache[XSIM_FSID_CACHE_SLOTS];
static unsigned char fsid_cache_lock;
#endif

int xsim_filesystem_identity(int fd, uint32_t pair[2])
{
    uint64_t expected=__atomic_load_n(&owner_epoch,__ATOMIC_ACQUIRE), observed=0;
    uint32_t low=0, high=0;
    if(!pair)return -14;
#ifdef XSIM_FILESYSTEM_IDENTITY_CACHE
    struct xsim_id_statx stx={0};
    int sx_rc=__linux_syscall(332,fd,(long)"",0x1000,0x4000,(long)&stx,0);
    int has_mnt_id=(sx_rc==0 && (stx.mask&0x4000U) && stx.mount_id!=0);
    uint32_t base=has_mnt_id
        ?(uint32_t)((stx.mount_id^(stx.mount_id>>6))&(XSIM_FSID_CACHE_SLOTS-1U))
        :0U;
    if(expected && has_mnt_id) {
        uint64_t hit_f_type=0;
        uint32_t hit_low=0, hit_high=0;
        int found=0;
        while(__atomic_test_and_set(&fsid_cache_lock,__ATOMIC_ACQUIRE)) {
        }
        for(uint32_t i=0;i<4U;i++) {
            const struct xsim_fsid_cache_entry *e=
                &fsid_cache[(base+i)&(XSIM_FSID_CACHE_SLOTS-1U)];
            if(e->mount_id==stx.mount_id && e->epoch==expected && e->low!=0U) {
                hit_f_type=e->f_type;
                hit_low=e->low;
                hit_high=e->high;
                found=1;
                break;
            }
        }
        __atomic_clear(&fsid_cache_lock,__ATOMIC_RELEASE);
        if(found) {
            uint64_t fs[15]={0};
            int fs_rc=__linux_syscall(138,fd,(long)fs,0,0,0,0);
            if(fs_rc==0 && fs[0]==hit_f_type) {
                pair[0]=hit_low;pair[1]=hit_high;
                return 0;
            }
        }
    }
#endif
    int code=xsim_filesystem_identity_rpc(fd,expected,&observed,&low,&high);
    if(code)return (code>0 || code < -106)?-5:code;
    if(!observed || !low)return -5;
    if(!expected) {
        uint64_t zero=0;
        if(!__atomic_compare_exchange_n(&owner_epoch,&zero,observed,0,
                                       __ATOMIC_ACQ_REL,__ATOMIC_ACQUIRE) && zero!=observed)
            return -70; /* Darwin ESTALE */
    } else if(expected!=observed)return -70;
#ifdef XSIM_FILESYSTEM_IDENTITY_CACHE
    if(has_mnt_id) {
        uint64_t fs[15]={0};
        if(__linux_syscall(138,fd,(long)fs,0,0,0,0)==0) {
            while(__atomic_test_and_set(&fsid_cache_lock,__ATOMIC_ACQUIRE)) {
            }
            uint32_t slot=base, empty=XSIM_FSID_CACHE_SLOTS;
            for(uint32_t i=0;i<4U;i++) {
                uint32_t idx=(base+i)&(XSIM_FSID_CACHE_SLOTS-1U);
                if(fsid_cache[idx].mount_id==stx.mount_id) {
                    slot=idx;empty=XSIM_FSID_CACHE_SLOTS;break;
                }
                if(empty==XSIM_FSID_CACHE_SLOTS && fsid_cache[idx].mount_id==0U)
                    empty=idx;
            }
            if(empty<XSIM_FSID_CACHE_SLOTS)slot=empty;
            fsid_cache[slot]=(struct xsim_fsid_cache_entry){
                stx.mount_id,fs[0],observed,low,high};
            __atomic_clear(&fsid_cache_lock,__ATOMIC_RELEASE);
        }
    }
#endif
    pair[0]=low;pair[1]=high;
    return 0;
}
