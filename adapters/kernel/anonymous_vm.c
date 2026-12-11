/* Self-task anonymous mappings for the observed firehose allocation.
 * XNU xnu-12377.1.9 vm_map.c:3322-3383 gives each purgeable allocation its
 * own initially NONVOLATILE object. Only that initial state is implemented;
 * state changes require a reclamation backend and return NOT_SUPPORTED.
 * VM_INHERIT_NONE is backed by actual Linux MADV_DONTFORK, never ignored.
 * v40: the pages belong to an actual Linux memory file (memfd) mapped
 * shared, so a later MAP_MEM_VM_SHARE named entry (vm_memory_entry.c:742-751)
 * can share those very pages with another task instead of copying them. The
 * descriptor is closed right after mapping; the mapping keeps the file alive.
 * A named entry is mapped by the server into this task's address space; the
 * adapter applies the requested VM_INHERIT_NONE itself with MADV_DONTFORK.
 */
#include <stdint.h>
#include <stddef.h>
#include <stdatomic.h>
#ifdef XSIM_SANDBOX_BACKEND
#include "sandbox.h"
#endif
extern long __linux_syscall(long,long,long,long,long,long,long);
#ifdef XSIM_SOURCE_BINDINGS
extern void xsim_raw__kernelrpc_mach_vm_deallocate(void);
#define XSIM_VM_DEALLOCATE_ENTRY ((uintptr_t)&xsim_raw__kernelrpc_mach_vm_deallocate)
#else
#define XSIM_VM_DEALLOCATE_ENTRY ((uintptr_t)__linux_syscall+XSIM_VM_DEALLOCATE_MIG_DELTA)
#endif
extern uint32_t mach_task_self_;
extern int mach_port_deallocate(uint32_t,uint32_t);
extern int xsim_original_mach_vm_map(uint32_t,uint64_t *,uint64_t,uint64_t,int,uint32_t,uint64_t,int,int,int,int);
extern int xsim_original_mach_make_memory_entry_64(uint32_t,uint64_t *,uint64_t,int,uint32_t *,uint32_t);
extern int xsim_original_mach_vm_protect(uint32_t,uint64_t,uint64_t,int,int);
extern long xsim_original_sys_mprotect(void *,size_t,int);
extern int xsim_original_mach_vm_deallocate(uint32_t,uint64_t,uint64_t);
extern long xsim_original_sys_fork(void),xsim_original_sys_mmap(void *,size_t,int,int,int,int64_t);
extern long xsim_original_sys_munmap(void *,size_t);
enum { K_INVALID_ADDRESS=1,K_PROTECTION_FAILURE=2,K_NO_SPACE=3,K_INVALID_ARGUMENT=4,K_RESOURCE_SHORTAGE=6,K_NOT_SUPPORTED=46 };
enum { SYS_WRITE=1,SYS_CLOSE=3,SYS_FSTAT=5,SYS_MMAP=9,SYS_MPROTECT=10,SYS_MUNMAP=11,SYS_MSYNC=26,SYS_MADVISE=28,SYS_GETPID=39,
       SYS_SENDTO=44,SYS_SENDMSG=46,SYS_RECVMSG=47,SYS_FCNTL=72,SYS_FTRUNCATE=77,SYS_FSTATFS=138,SYS_GETTID=186,SYS_OPENAT=257,
       SYS_MEMFD_CREATE=319,MFD_CLOEXEC=1,MFD_ALLOW_SEALING=2,
       F_ADD_SEALS=1033,F_SEAL_SEAL=1,F_SEAL_SHRINK=2,F_SEAL_GROW=4,F_SEAL_WRITE=8,
       MAP_SHARED=1,MAP_PRIVATE=2,MAP_FIXED=0x10,MAP_ANONYMOUS=0x20,
       MAP_NORESERVE=0x4000,MADV_DONTFORK=10,VM_INHERIT_SHARE=0,VM_INHERIT_COPY=1,VM_INHERIT_NONE=2,
       VM_FLAGS_ANYWHERE=1,VM_FLAGS_OVERWRITE=0x4000,VM_FLAGS_ALIAS_MASK=0xFF000000U };
enum { PAGE=4096,COUNT=4096 };
struct object { uint64_t address,size;int pid,purgeable,maximum,named,converted,current,fixed_anon; };
struct xsim_vm_iovec { void *base;size_t size; };
static struct object objects[COUNT];
static unsigned int last_lock_pid;
static int max_used_slot;
static void obj_set(int slot,struct object value)
{
    objects[slot]=value;
    if(slot+1>max_used_slot)max_used_slot=slot+1;
}
static void obj_clear(int slot)
{
    objects[slot]=(struct object){0};
    while(max_used_slot>0&&!objects[max_used_slot-1].size&&!objects[max_used_slot-1].named)
        max_used_slot--;
}
static int obj_alloc_slot(void)
{
    for(int i=0;i<max_used_slot;i++)if(!objects[i].size&&!objects[i].named)return i;
    if(max_used_slot<COUNT)return max_used_slot;
    return -1;
}
#ifdef XSIM_SOURCE_BINDINGS
extern int xsim_raw___darling_fast_getpid(void);
extern int xsim_raw___darling_fast_gettid(void);
static inline long xsim_fast_pid(void) { return (long)xsim_raw___darling_fast_getpid(); }
static inline long xsim_fast_tid(void) { return (long)xsim_raw___darling_fast_gettid(); }
#else
static inline long xsim_fast_pid(void) { return __linux_syscall(SYS_GETPID, 0, 0, 0, 0, 0, 0); }
static inline long xsim_fast_tid(void) { return __linux_syscall(SYS_GETTID, 0, 0, 0, 0, 0, 0); }
#endif

struct xsim_map_named_capture {
    int active;
    int *fd_out;
    uint64_t *offset_out;
    uint64_t *within_page_out;
    uint64_t *map_size_out;
};
static _Thread_local struct xsim_map_named_capture g_xsim_map_named_cap;

__attribute__((visibility("default")))
void xsim_vm_map_named_capture_begin(int *fd_out, uint64_t *offset_out,
                                     uint64_t *within_page_out, uint64_t *map_size_out)
{
    if (fd_out) *fd_out = -1;
    if (offset_out) *offset_out = 0;
    if (within_page_out) *within_page_out = 0;
    if (map_size_out) *map_size_out = 0;
    g_xsim_map_named_cap.fd_out = fd_out;
    g_xsim_map_named_cap.offset_out = offset_out;
    g_xsim_map_named_cap.within_page_out = within_page_out;
    g_xsim_map_named_cap.map_size_out = map_size_out;
    g_xsim_map_named_cap.active = 1;
}

__attribute__((visibility("default")))
void xsim_vm_map_named_capture_end(void)
{
    g_xsim_map_named_cap.active = 0;
    g_xsim_map_named_cap.fd_out = 0;
    g_xsim_map_named_cap.offset_out = 0;
    g_xsim_map_named_cap.within_page_out = 0;
    g_xsim_map_named_cap.map_size_out = 0;
}

/* A fork child inherits this word but has a different real Linux PID. It
 * can clear a copied parent lock without waiting for a nonexistent thread.
 * The DONTFORK mappings themselves are absent from that child.
 */
struct lock_token { uint64_t mask,owner;unsigned int pid; };
static atomic_uint_least64_t lock_owner;
static unsigned int lock_depth;
static struct lock_token lock(void)
{
    struct lock_token token={0};uint64_t blocked=UINT64_MAX;
    /* A signal callback cannot replace the source while its own interrupted
     * thread awaits extraction. Nested internal allocator calls may reenter. */
    __linux_syscall(14,2,(long)&blocked,(long)&token.mask,8,0,0);
    token.pid=(unsigned int)xsim_fast_pid();
    unsigned int tid=(unsigned int)xsim_fast_tid();
    token.owner=((uint64_t)token.pid<<32)|tid;
    for(;;){
        uint64_t owner=0;
        if(atomic_compare_exchange_weak_explicit(&lock_owner,&owner,token.owner,
                    memory_order_acquire,memory_order_relaxed)){lock_depth=1;break;}
        if(owner==token.owner){lock_depth++;break;}
        if((unsigned int)(owner>>32)!=token.pid)atomic_compare_exchange_strong_explicit(
                    &lock_owner,&owner,0,memory_order_relaxed,memory_order_relaxed);
#if defined(__x86_64__) || defined(__i386__)
        __builtin_ia32_pause();
#endif
    }
    if(last_lock_pid!=token.pid){
        int new_max=0;
        for(int i=0;i<max_used_slot;i++){
            if(objects[i].pid!=(int)token.pid){
                if(objects[i].fixed_anon&&objects[i].size)objects[i].pid=(int)token.pid;
                else objects[i]=(struct object){0};
            }
            if(objects[i].size||objects[i].named)new_max=i+1;
        }
        max_used_slot=new_max;
        last_lock_pid=token.pid;
    }
    return token;
}
static void unlock(struct lock_token token)
{
    if(atomic_load_explicit(&lock_owner,memory_order_relaxed)==token.owner&&!--lock_depth)
        atomic_store_explicit(&lock_owner,0,memory_order_release);
    __linux_syscall(14,2,(long)&token.mask,0,8,0,0);
}
static int copy_memory(void *local,uint64_t remote,size_t size,int write)
{
    struct xsim_vm_iovec here={local,size},there={(void *)(uintptr_t)remote,size};
    long pid=xsim_fast_pid();
    return __linux_syscall(write?311:310,pid,(long)&here,1,(long)&there,1,0)==(long)size;
}
static int overlaps(uint64_t a,uint64_t size,const struct object *o)
{
    return o->size&&a<o->address+o->size&&o->address<a+size;
}
static void forget(uint64_t address,uint64_t size)
{
    if(size>UINT64_MAX-address)size=UINT64_MAX-address;
    int limit=max_used_slot;
    for(int i=0;i<limit;i++)if(overlaps(address,size,&objects[i]))obj_clear(i);
}
#include "memory_entry_share.h"
#include "private_vm_share.h"
static struct share_snapshot fork_snapshots[COUNT];
static char *xsim_append_hex(char *cursor,uint64_t v)
{
    char buf[16];int n=0;
    do{buf[n++]="0123456789abcdef"[v&0xf];v>>=4;}while(v);
    while(n)*cursor++=buf[--n];
    return cursor;
}
#ifdef XSIM_SOURCE_BINDINGS
extern int xsim_raw_mach_driver_get_fd(void);
extern const void *xsim_raw___dserver_socket_address(void);
extern long xsim_s2c_mmap(long,long,long,long,long,long);

#define XSIM_DSERVER_CALLNUM_REGISTER_BACKING_FD 0x5853000CU
#define XSIM_DSERVER_CALLNUM_UNTRACK_NAMED 0x5853000DU
#define XSIM_DSERVER_CALLNUM_MAP_NAMED 0x5853000EU
#define XSIM_DSERVER_CALLNUM_MAKE_NAMED_COPY 0x5853000FU
#define XSIM_DSERVER_CALLNUM_REGISTER_COPY_ARENA 0x58530010U
#define XSIM_DSERVER_CALLNUM_OPEN_COPY_ARENA 0x58530011U
#define XSIM_DSERVER_CALLNUM_RELEASE_COPY_SLOTS 0x58530012U
#define XSIM_DSERVER_CALLNUM_S2C 0x52CCA11
#define VM_FLAGS_RETURN_DATA_ADDR 0x00100000U
#define XSIM_MAP_NAMED_FLAG_FD_ONLY 0x80000000U
#define XSIM_MAP_NAMED_FLAG_FD_ONLY_RO 0x40000000U
#define XSIM_MAP_NAMED_FLAG_DEALLOC_PORT 0x20000000U
#define XSIM_MAP_NAMED_FLAG_ARENA_OK 0x10000000U
#define XSIM_COPY_ARENA_SLOT_SIZE 65536U
#define XSIM_COPY_ARENA_SLOTS 512U
#define XSIM_COPY_ARENA_STATUS_WORDS (XSIM_COPY_ARENA_SLOTS / 64U)
#define XSIM_COPY_ARENA_BYTES ((uint64_t)XSIM_COPY_ARENA_SLOT_SIZE * (uint64_t)XSIM_COPY_ARENA_SLOTS)
#define XSIM_MAX_PIGGYBACK_RELEASES 32U
#define XSIM_CONSUMER_ARENA_CACHE_SIZE 64U

struct xsim_linux_iovec {
    void *iov_base;
    size_t iov_len;
};
struct xsim_linux_msghdr {
    void *msg_name;
    uint32_t msg_namelen;
    uint32_t pad0;
    struct xsim_linux_iovec *msg_iov;
    size_t msg_iovlen;
    void *msg_control;
    size_t msg_controllen;
    uint32_t msg_flags;
    uint32_t pad1;
};
struct xsim_linux_cmsghdr {
    size_t cmsg_len;
    int32_t cmsg_level;
    int32_t cmsg_type;
};
struct xsim_reg_backing_req {
    uint32_t number;
    int32_t pid;
    int32_t tid;
    uint32_t architecture;
    uint64_t address;
    uint64_t size;
    uint32_t flags;
    int32_t fd_index;
};
struct xsim_untrack_named_req {
    uint32_t number;
    int32_t pid;
    int32_t tid;
    uint32_t architecture;
    uint64_t address;
    uint64_t size;
};
struct xsim_fast_reply {
    uint32_t number;
    int32_t code;
};
struct xsim_map_named_req {
    uint32_t number;
    int32_t pid;
    int32_t tid;
    uint32_t architecture;
    uint32_t port_name;
    uint32_t flags;
    uint64_t initial_size;
    uint64_t offset;
    uint64_t reserved_addr;
    uint64_t reserved_size;
    uint32_t copy;
    int32_t cur_protection;
    int32_t max_protection;
    int32_t inheritance;
    uint32_t mask;
    uint32_t pad0;
};
struct xsim_map_named_reply {
    uint32_t number;
    int32_t code;
    uint64_t file_offset;
    uint64_t map_size;
    uint64_t within_page;
    int32_t linux_prot;
    int32_t effective_max;
    int32_t fd_index;
    int32_t pad0;
};
struct xsim_make_named_copy_req {
    uint32_t number;
    int32_t pid;
    int32_t tid;
    uint32_t architecture;
    int32_t fd_index;
    uint32_t protections;
    uint64_t map_size;
    uint64_t data_offset;
};
struct xsim_make_named_copy_reply {
    uint32_t number;
    int32_t code;
    uint32_t port_name;
    uint32_t reserved;
};
struct xsim_s2c_callhdr {
    int32_t call_number;
    int32_t s2c_number;
};
struct xsim_s2c_replyhdr {
    int32_t call_number;
    int32_t pid;
    int32_t tid;
    int32_t architecture;
    int32_t s2c_number;
};
struct xsim_s2c_call_mmap {
    struct xsim_s2c_callhdr header;
    uint64_t address;
    uint64_t length;
    int32_t protection;
    int32_t flags;
    int32_t fd;
    int64_t offset;
};
struct xsim_s2c_reply_mmap {
    struct xsim_s2c_replyhdr header;
    uint64_t address;
    int32_t errno_result;
};
struct xsim_s2c_call_munmap {
    struct xsim_s2c_callhdr header;
    uint64_t address;
    uint64_t length;
};
struct xsim_s2c_reply_munmap {
    struct xsim_s2c_replyhdr header;
    int32_t return_value;
    int32_t errno_result;
};
struct xsim_s2c_call_mprotect {
    struct xsim_s2c_callhdr header;
    uint64_t address;
    uint64_t length;
    int32_t protection;
};
struct xsim_s2c_reply_mprotect {
    struct xsim_s2c_replyhdr header;
    int32_t return_value;
    int32_t errno_result;
};
struct xsim_s2c_call_msync {
    struct xsim_s2c_callhdr header;
    uint64_t address;
    uint64_t size;
    int32_t sync_flags;
};
struct xsim_s2c_reply_msync {
    struct xsim_s2c_replyhdr header;
    int32_t return_value;
    int32_t errno_result;
};

_Static_assert(sizeof(struct xsim_linux_msghdr) == 56, "msghdr size");
_Static_assert(sizeof(struct xsim_linux_cmsghdr) == 16, "cmsghdr size");
_Static_assert(sizeof(struct xsim_reg_backing_req) == 40, "reg_backing req size");
_Static_assert(sizeof(struct xsim_untrack_named_req) == 32, "untrack_named req size");
_Static_assert(sizeof(struct xsim_fast_reply) == 8, "fast reply size");
_Static_assert(sizeof(struct xsim_map_named_req) == 80, "map_named req size");
_Static_assert(sizeof(struct xsim_map_named_reply) == 48, "map_named reply size");
_Static_assert(sizeof(struct xsim_s2c_call_mmap) == 48, "s2c call mmap size");
_Static_assert(sizeof(struct xsim_s2c_reply_mmap) == 40, "s2c reply mmap size");
_Static_assert(sizeof(struct xsim_s2c_call_munmap) == 24, "s2c call munmap size");
_Static_assert(sizeof(struct xsim_s2c_reply_munmap) == 28, "s2c reply munmap size");

struct xsim_copy_arena_slot_ref {
    uint64_t arena_id;
    uint32_t slot_idx;
    uint32_t reserved;
};
struct xsim_map_named_releases_hdr {
    uint32_t release_count;
    uint32_t reserved;
};
struct xsim_map_named_arena_reply {
    struct xsim_map_named_reply base;
    uint64_t arena_id;
    uint32_t slot_idx;
    uint32_t arena_flags;
};
struct xsim_make_named_copy_arena_req {
    struct xsim_make_named_copy_req base;
    uint64_t arena_id;
    uint32_t slot_idx;
    uint32_t reserved;
};
struct xsim_register_copy_arena_req {
    uint32_t number;
    int32_t pid;
    int32_t tid;
    uint32_t architecture;
    int32_t fd_index;
    uint32_t reserved;
    uint64_t arena_bytes;
};
struct xsim_register_copy_arena_reply {
    uint32_t number;
    int32_t code;
    int32_t status_fd_index;
    uint32_t reserved;
    uint64_t arena_id;
};
struct xsim_open_copy_arena_req {
    uint32_t number;
    int32_t pid;
    int32_t tid;
    uint32_t architecture;
    uint64_t arena_id;
};
struct xsim_open_copy_arena_reply {
    uint32_t number;
    int32_t code;
    int32_t fd_index;
    uint32_t reserved;
    uint64_t arena_bytes;
};
struct xsim_release_copy_slots_req {
    uint32_t number;
    int32_t pid;
    int32_t tid;
    uint32_t architecture;
    uint32_t count;
    uint32_t reserved;
};
_Static_assert(sizeof(struct xsim_copy_arena_slot_ref) == 16, "slot ref size");
_Static_assert(sizeof(struct xsim_map_named_releases_hdr) == 8, "releases hdr size");
_Static_assert(sizeof(struct xsim_map_named_arena_reply) == 64, "map named arena reply size");
_Static_assert(sizeof(struct xsim_make_named_copy_arena_req) == 56, "make named copy arena req size");
_Static_assert(sizeof(struct xsim_register_copy_arena_req) == 32, "register arena req size");
_Static_assert(sizeof(struct xsim_register_copy_arena_reply) == 24, "register arena reply size");
_Static_assert(sizeof(struct xsim_open_copy_arena_req) == 24, "open arena req size");
_Static_assert(sizeof(struct xsim_open_copy_arena_reply) == 24, "open arena reply size");
_Static_assert(sizeof(struct xsim_release_copy_slots_req) == 24, "release copy slots req size");
_Static_assert(sizeof(struct xsim_s2c_call_mprotect) == 32, "s2c call mprotect size");
_Static_assert(sizeof(struct xsim_s2c_reply_mprotect) == 28, "s2c reply mprotect size");
_Static_assert(sizeof(struct xsim_s2c_call_msync) == 32, "s2c call msync size");
_Static_assert(sizeof(struct xsim_s2c_reply_msync) == 28, "s2c reply msync size");

static void xsim_zero_bytes(void *dst, size_t n)
{
    unsigned char *p = (unsigned char *)dst;
    for (size_t i = 0; i < n; ++i) p[i] = 0;
}

static void xsim_copy_bytes(void *dst, const void *src, size_t n)
{
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    for (size_t i = 0; i < n; ++i) d[i] = s[i];
}

static int xsim_consume_cmsg_fds(const unsigned char *ctrl, size_t ctrl_len, int keep_first)
{
    int kept = -1;
    size_t off = 0;
    while (off + sizeof(struct xsim_linux_cmsghdr) <= ctrl_len) {
        struct xsim_linux_cmsghdr hdr;
        xsim_copy_bytes(&hdr, ctrl + off, sizeof(hdr));
        if (hdr.cmsg_len < sizeof(hdr) || hdr.cmsg_len > ctrl_len - off) break;
        if (hdr.cmsg_level == 1 && hdr.cmsg_type == 1 && hdr.cmsg_len > sizeof(hdr)) {
            size_t data_len = hdr.cmsg_len - sizeof(hdr);
            size_t count = data_len / sizeof(int32_t);
            for (size_t i = 0; i < count; ++i) {
                int32_t rfd = -1;
                xsim_copy_bytes(&rfd, ctrl + off + sizeof(hdr) + i * sizeof(int32_t), sizeof(rfd));
                if (keep_first && kept < 0 && rfd >= 0) kept = rfd;
                else if (rfd >= 0) __linux_syscall(SYS_CLOSE, rfd, 0, 0, 0, 0, 0);
            }
        }
        size_t step = (hdr.cmsg_len + 7u) & ~(size_t)7u;
        if (step < sizeof(hdr) || step > ctrl_len - off) break;
        off += step;
    }
    return kept;
}

static long xsim_sendto_server(int sock, const void *addr, const void *buf, size_t len)
{
    long ret;
    do {
        ret = __linux_syscall(SYS_SENDTO, sock, (long)buf, (long)len, 0, (long)addr, 110);
    } while (ret == -4);
    return ret;
}

static int xsim_handle_s2c_message(int sock, const void *addr, const unsigned char *buf, size_t len,
                                   const unsigned char *ctrl, size_t ctrl_len)
{
    if (len < sizeof(struct xsim_s2c_callhdr)) return -5;
    struct xsim_s2c_callhdr chdr;
    xsim_copy_bytes(&chdr, buf, sizeof(chdr));
    int32_t pid = (int32_t)xsim_fast_pid();
    int32_t tid = (int32_t)xsim_fast_tid();
    if (chdr.s2c_number == 1 && len >= sizeof(struct xsim_s2c_call_mmap)) {
        struct xsim_s2c_call_mmap call;
        xsim_copy_bytes(&call, buf, sizeof(call));
        int mapped_fd = -1;
        if (call.fd == 0) mapped_fd = xsim_consume_cmsg_fds(ctrl, ctrl_len, 1);
        else xsim_consume_cmsg_fds(ctrl, ctrl_len, 0);
        struct xsim_s2c_reply_mmap rep;
        xsim_zero_bytes(&rep, sizeof(rep));
        rep.header = (struct xsim_s2c_replyhdr){ XSIM_DSERVER_CALLNUM_S2C, pid, tid, 2, 1 };
        if (call.fd == 0 && mapped_fd < 0) {
            rep.address = (uint64_t)-1;
            rep.errno_result = 9;
        } else {
            int use_fd = (call.fd == 0) ? mapped_fd : call.fd;
            long rc = xsim_s2c_mmap((long)call.address, (long)call.length, (long)call.protection,
                                    (long)call.flags, (long)use_fd, (long)call.offset);
            if (mapped_fd >= 0) __linux_syscall(SYS_CLOSE, mapped_fd, 0, 0, 0, 0, 0);
            if (rc < 0 && rc >= -4095) {
                rep.errno_result = -(int32_t)rc;
                rep.address = (uint64_t)-1;
            } else {
                rep.address = (uint64_t)rc;
            }
        }
        return xsim_sendto_server(sock, addr, &rep, sizeof(rep)) < 0 ? -5 : 0;
    }
    xsim_consume_cmsg_fds(ctrl, ctrl_len, 0);
    if (chdr.s2c_number == 2 && len >= sizeof(struct xsim_s2c_call_munmap)) {
        struct xsim_s2c_call_munmap call;
        xsim_copy_bytes(&call, buf, sizeof(call));
        long rc = __linux_syscall(SYS_MUNMAP, (long)call.address, (long)call.length, 0, 0, 0, 0);
        struct xsim_s2c_reply_munmap rep;
        xsim_zero_bytes(&rep, sizeof(rep));
        rep.header = (struct xsim_s2c_replyhdr){ XSIM_DSERVER_CALLNUM_S2C, pid, tid, 2, 2 };
        if (rc < 0) { rep.return_value = -1; rep.errno_result = -(int32_t)rc; }
        else rep.return_value = (int32_t)rc;
        return xsim_sendto_server(sock, addr, &rep, sizeof(rep)) < 0 ? -5 : 0;
    }
    if (chdr.s2c_number == 3 && len >= sizeof(struct xsim_s2c_call_mprotect)) {
        struct xsim_s2c_call_mprotect call;
        xsim_copy_bytes(&call, buf, sizeof(call));
        long rc = __linux_syscall(SYS_MPROTECT, (long)call.address, (long)call.length, (long)call.protection, 0, 0, 0);
        struct xsim_s2c_reply_mprotect rep;
        xsim_zero_bytes(&rep, sizeof(rep));
        rep.header = (struct xsim_s2c_replyhdr){ XSIM_DSERVER_CALLNUM_S2C, pid, tid, 2, 3 };
        if (rc < 0) { rep.return_value = -1; rep.errno_result = -(int32_t)rc; }
        else rep.return_value = (int32_t)rc;
        return xsim_sendto_server(sock, addr, &rep, sizeof(rep)) < 0 ? -5 : 0;
    }
    if (chdr.s2c_number == 4 && len >= sizeof(struct xsim_s2c_call_msync)) {
        struct xsim_s2c_call_msync call;
        xsim_copy_bytes(&call, buf, sizeof(call));
        long rc = __linux_syscall(SYS_MSYNC, (long)call.address, (long)call.size, (long)call.sync_flags, 0, 0, 0);
        struct xsim_s2c_reply_msync rep;
        xsim_zero_bytes(&rep, sizeof(rep));
        rep.header = (struct xsim_s2c_replyhdr){ XSIM_DSERVER_CALLNUM_S2C, pid, tid, 2, 4 };
        if (rc < 0) { rep.return_value = -1; rep.errno_result = -(int32_t)rc; }
        else rep.return_value = (int32_t)rc;
        return xsim_sendto_server(sock, addr, &rep, sizeof(rep)) < 0 ? -5 : 0;
    }
    return -5;
}

static int xsim_dserver_fast_rpc_ex(const void *req, size_t req_len, uint32_t expected_num, int send_fd,
                                      void *rep_buf, size_t rep_len, int *out_fd)
{
    if (out_fd) *out_fd = -1;
    int sock = xsim_raw_mach_driver_get_fd();
    const void *addr = xsim_raw___dserver_socket_address();
    if (sock < 0 || !addr) return -38;

    struct xsim_linux_iovec call_iov = { (void *)req, req_len };
    unsigned char send_cmsg[24];
    xsim_zero_bytes(send_cmsg, sizeof(send_cmsg));
    struct xsim_linux_msghdr callmsg;
    xsim_zero_bytes(&callmsg, sizeof(callmsg));
    callmsg.msg_name = (void *)addr;
    callmsg.msg_namelen = 110;
    callmsg.msg_iov = &call_iov;
    callmsg.msg_iovlen = 1;
    if (send_fd >= 0) {
        struct xsim_linux_cmsghdr *cm = (struct xsim_linux_cmsghdr *)&send_cmsg[0];
        cm->cmsg_len = 20;
        cm->cmsg_level = 1;
        cm->cmsg_type = 1;
        int32_t sfd = (int32_t)send_fd;
        xsim_copy_bytes(&send_cmsg[16], &sfd, sizeof(sfd));
        callmsg.msg_control = send_cmsg;
        callmsg.msg_controllen = 24;
    }

    long sret;
    do {
        sret = __linux_syscall(SYS_SENDMSG, sock, (long)&callmsg, 0, 0, 0, 0);
    } while (sret == -4);
    if (sret != (long)req_len) return -5;

    for (;;) {
        unsigned char recv_buf[128];
        unsigned char recv_ctrl[64];
        struct xsim_linux_iovec reply_iov = { recv_buf, sizeof(recv_buf) };
        struct xsim_linux_msghdr replymsg;
        xsim_zero_bytes(&replymsg, sizeof(replymsg));
        replymsg.msg_iov = &reply_iov;
        replymsg.msg_iovlen = 1;
        replymsg.msg_control = recv_ctrl;
        replymsg.msg_controllen = sizeof(recv_ctrl);

        long rret;
        do {
            replymsg.msg_controllen = sizeof(recv_ctrl);
            rret = __linux_syscall(SYS_RECVMSG, sock, (long)&replymsg, 0, 0, 0, 0);
        } while (rret == -4);
        if (rret < 0) return -5;
        if ((size_t)rret >= sizeof(struct xsim_s2c_callhdr)) {
            int32_t tag = 0;
            xsim_copy_bytes(&tag, recv_buf, sizeof(tag));
            if (tag == XSIM_DSERVER_CALLNUM_S2C) {
                if (xsim_handle_s2c_message(sock, addr, recv_buf, (size_t)rret,
                                            recv_ctrl, replymsg.msg_controllen) != 0)
                    return -5;
                continue;
            }
        }
        int kept = xsim_consume_cmsg_fds(recv_ctrl, replymsg.msg_controllen, out_fd != NULL);
        if ((size_t)rret == rep_len && rep_len >= sizeof(uint32_t)) {
            uint32_t rnum = 0;
            xsim_copy_bytes(&rnum, recv_buf, sizeof(rnum));
            if (rnum == expected_num) {
                xsim_copy_bytes(rep_buf, recv_buf, rep_len);
                if (out_fd) *out_fd = kept;
                else if (kept >= 0) __linux_syscall(SYS_CLOSE, kept, 0, 0, 0, 0, 0);
                return 0;
            }
        }
        if (kept >= 0) __linux_syscall(SYS_CLOSE, kept, 0, 0, 0, 0, 0);
        return -5;
    }
}

static int xsim_dserver_fast_rpc(const void *req, size_t req_len, uint32_t expected_num, int send_fd, int32_t *out_code)
{
    struct xsim_fast_reply reply;
    int rc = xsim_dserver_fast_rpc_ex(req, req_len, expected_num, send_fd, &reply, sizeof(reply), NULL);
    if (rc == 0 && out_code) *out_code = reply.code;
    return rc;
}

static int xsim_register_backing_fd(int fd, uint64_t address, uint64_t size)
{
    if (fd < 0 || !address || (address & (PAGE - 1))) return -22;
    struct xsim_reg_backing_req req;
    xsim_zero_bytes(&req, sizeof(req));
    req.number = XSIM_DSERVER_CALLNUM_REGISTER_BACKING_FD;
    req.pid = (int32_t)xsim_fast_pid();
    req.tid = (int32_t)xsim_fast_tid();
    req.architecture = 2u;
    req.address = address;
    req.size = size;
    req.flags = 0u;
    req.fd_index = 0;
    int32_t code = -5;
    int rpc_err = xsim_dserver_fast_rpc(&req, sizeof(req), XSIM_DSERVER_CALLNUM_REGISTER_BACKING_FD, fd, &code);
    return rpc_err ? rpc_err : (int)code;
}

static int xsim_untrack_named(uint64_t address, uint64_t size)
{
    if (!address || !size) return -22;
    struct xsim_untrack_named_req req;
    xsim_zero_bytes(&req, sizeof(req));
    req.number = XSIM_DSERVER_CALLNUM_UNTRACK_NAMED;
    req.pid = (int32_t)xsim_fast_pid();
    req.tid = (int32_t)xsim_fast_tid();
    req.architecture = 2u;
    req.address = address;
    req.size = size;
    int32_t code = -5;
    int rpc_err = xsim_dserver_fast_rpc(&req, sizeof(req), XSIM_DSERVER_CALLNUM_UNTRACK_NAMED, -1, &code);
    return rpc_err ? rpc_err : (int)code;
}

__attribute__((visibility("default")))
int xsim_extract_named_entry_fd(uint32_t port_name, uint64_t min_size, uint64_t *mapped_size_out)
{
    if (mapped_size_out) *mapped_size_out = 0;
    if (!port_name || !mach_task_self_) return -1;
    struct xsim_map_named_req mreq;
    xsim_zero_bytes(&mreq, sizeof(mreq));
    mreq.number = XSIM_DSERVER_CALLNUM_MAP_NAMED;
    mreq.pid = (int32_t)xsim_fast_pid();
    mreq.tid = (int32_t)xsim_fast_tid();
    mreq.architecture = 2u;
    mreq.port_name = port_name;
    mreq.flags = XSIM_MAP_NAMED_FLAG_FD_ONLY;
    mreq.initial_size = min_size;
    mreq.cur_protection = 3;
    mreq.max_protection = 3;
    mreq.inheritance = VM_INHERIT_SHARE;
    struct xsim_map_named_reply mrep;
    xsim_zero_bytes(&mrep, sizeof(mrep));
    int out_fd = -1;
    int rpc_err = xsim_dserver_fast_rpc_ex(&mreq, sizeof(mreq), XSIM_DSERVER_CALLNUM_MAP_NAMED,
                                           -1, &mrep, sizeof(mrep), &out_fd);
    if (rpc_err == 0 && mrep.code == 0 && out_fd >= 0 && mrep.fd_index == 0 &&
        mrep.file_offset == 0 && mrep.within_page == 0 && mrep.map_size >= min_size) {
        if (mapped_size_out) *mapped_size_out = mrep.map_size;
        return out_fd;
    }
    if (out_fd >= 0) __linux_syscall(SYS_CLOSE, out_fd, 0, 0, 0, 0, 0);
    return -1;
}

__attribute__((visibility("default")))
int xsim_map_readonly_named_entry_and_dealloc(
    uint32_t port_name,
    uint64_t length,
    void **base_out,
    size_t *map_size_out,
    size_t *within_page_out);

struct xsim_arena_spin {
    atomic_uint_least64_t owner;
};
static struct xsim_arena_spin xsim_prod_spin;
static struct xsim_arena_spin xsim_cons_spin;

static uint64_t xsim_arena_lock(struct xsim_arena_spin *s, unsigned int pid)
{
    uint64_t saved_mask = 0;
    uint64_t blocked = UINT64_MAX;
    __linux_syscall(14, 2, (long)&blocked, (long)&saved_mask, 8, 0, 0);
    unsigned int tid = (unsigned int)xsim_fast_tid();
    uint64_t me = ((uint64_t)pid << 32) | tid;
    for (;;) {
        uint64_t cur = 0;
        if (atomic_compare_exchange_weak_explicit(&s->owner, &cur, me,
                                                  memory_order_acquire, memory_order_relaxed)) {
            return saved_mask;
        }
        if ((unsigned int)(cur >> 32) != pid) {
            atomic_compare_exchange_strong_explicit(&s->owner, &cur, 0,
                                                    memory_order_relaxed, memory_order_relaxed);
        }
#if defined(__x86_64__) || defined(__i386__)
        __builtin_ia32_pause();
#endif
    }
}

static void xsim_arena_unlock(struct xsim_arena_spin *s, uint64_t saved_mask)
{
    atomic_store_explicit(&s->owner, 0, memory_order_release);
    __linux_syscall(14, 2, (long)&saved_mask, 0, 8, 0, 0);
}

static void xsim_fast_copy_pages(void *dst, const void *src, size_t len)
{
#ifdef __x86_64__
    size_t q = len >> 3;
    void *d = dst;
    const void *s = src;
    __asm__ volatile("rep movsq" : "+D"(d), "+S"(s), "+c"(q) :: "memory");
#else
    xsim_copy_bytes(dst, src, len);
#endif
}

struct xsim_prod_arena_state {
    unsigned int pid;
    int failed;
    uint64_t arena_id;
    uint64_t arena_base;
    const uint64_t *status_bits;
    uint64_t local_busy[XSIM_COPY_ARENA_STATUS_WORDS];
    uint32_t cursor;
};
static struct xsim_prod_arena_state g_prod_arena;

struct xsim_cons_arena_entry {
    uint64_t arena_id;
    uint64_t base;
    uint64_t last_use;
    uint32_t active_holds;
};
struct xsim_cons_arena_state {
    unsigned int pid;
    uint64_t use_seq;
    struct xsim_cons_arena_entry entries[XSIM_CONSUMER_ARENA_CACHE_SIZE];
    struct xsim_copy_arena_slot_ref pending[XSIM_MAX_PIGGYBACK_RELEASES];
    uint32_t pending_count;
};
static struct xsim_cons_arena_state g_cons_arena;

static int xsim_release_copy_slots_rpc(const struct xsim_copy_arena_slot_ref *items, uint32_t count)
{
    if (!items || count == 0) return 0;
    if (count > XSIM_MAX_PIGGYBACK_RELEASES) count = XSIM_MAX_PIGGYBACK_RELEASES;
    struct {
        struct xsim_release_copy_slots_req req;
        struct xsim_copy_arena_slot_ref items[XSIM_MAX_PIGGYBACK_RELEASES];
    } pkt;
    xsim_zero_bytes(&pkt, sizeof(pkt.req));
    pkt.req.number = XSIM_DSERVER_CALLNUM_RELEASE_COPY_SLOTS;
    pkt.req.pid = (int32_t)xsim_fast_pid();
    pkt.req.tid = (int32_t)xsim_fast_tid();
    pkt.req.architecture = 2u;
    pkt.req.count = count;
    xsim_copy_bytes(pkt.items, items, (size_t)count * sizeof(pkt.items[0]));
    int32_t code = -5;
    size_t pkt_len = sizeof(pkt.req) + (size_t)count * sizeof(pkt.items[0]);
    int rpc_err = xsim_dserver_fast_rpc(&pkt, pkt_len, XSIM_DSERVER_CALLNUM_RELEASE_COPY_SLOTS, -1, &code);
    return rpc_err ? rpc_err : (int)code;
}

static int xsim_consumer_arena_acquire(uint64_t arena_id, uint64_t *out_base)
{
    *out_base = 0;
    unsigned int pid = (unsigned int)xsim_fast_pid();
    uint64_t sm = xsim_arena_lock(&xsim_cons_spin, pid);
    if (g_cons_arena.pid != pid) {
        xsim_zero_bytes(&g_cons_arena, sizeof(g_cons_arena));
        g_cons_arena.pid = pid;
    }
    for (unsigned i = 0; i < XSIM_CONSUMER_ARENA_CACHE_SIZE; ++i) {
        if (g_cons_arena.entries[i].arena_id == arena_id && g_cons_arena.entries[i].base != 0) {
            g_cons_arena.entries[i].active_holds++;
            g_cons_arena.entries[i].last_use = ++g_cons_arena.use_seq;
            *out_base = g_cons_arena.entries[i].base;
            xsim_arena_unlock(&xsim_cons_spin, sm);
            return 0;
        }
    }
    xsim_arena_unlock(&xsim_cons_spin, sm);

    struct xsim_open_copy_arena_req oreq;
    xsim_zero_bytes(&oreq, sizeof(oreq));
    oreq.number = XSIM_DSERVER_CALLNUM_OPEN_COPY_ARENA;
    oreq.pid = (int32_t)pid;
    oreq.tid = (int32_t)xsim_fast_tid();
    oreq.architecture = 2u;
    oreq.arena_id = arena_id;
    struct xsim_open_copy_arena_reply orep;
    xsim_zero_bytes(&orep, sizeof(orep));
    int ro_fd = -1;
    int rpc_err = xsim_dserver_fast_rpc_ex(&oreq, sizeof(oreq), XSIM_DSERVER_CALLNUM_OPEN_COPY_ARENA,
                                           -1, &orep, sizeof(orep), &ro_fd);
    if (rpc_err != 0 || orep.code != 0 || ro_fd < 0 || orep.fd_index != 0 ||
        orep.arena_bytes != XSIM_COPY_ARENA_BYTES) {
        if (ro_fd >= 0) __linux_syscall(SYS_CLOSE, ro_fd, 0, 0, 0, 0, 0);
        return -1;
    }
    long mapped = __linux_syscall(SYS_MMAP, 0, (long)XSIM_COPY_ARENA_BYTES, 1, MAP_SHARED, ro_fd, 0);
    __linux_syscall(SYS_CLOSE, ro_fd, 0, 0, 0, 0, 0);
    if ((mapped < 0 && mapped >= -4095) || mapped == 0) {
        return -1;
    }
    if (__linux_syscall(SYS_MADVISE, mapped, (long)XSIM_COPY_ARENA_BYTES, MADV_DONTFORK, 0, 0, 0) != 0) {
        __linux_syscall(SYS_MUNMAP, mapped, (long)XSIM_COPY_ARENA_BYTES, 0, 0, 0, 0);
        return -1;
    }
    struct lock_token otoken = lock();
    forget((uint64_t)mapped, XSIM_COPY_ARENA_BYTES);
    unlock(otoken);

    uint64_t discard_base = 0;
    sm = xsim_arena_lock(&xsim_cons_spin, pid);
    if (g_cons_arena.pid != pid) {
        xsim_zero_bytes(&g_cons_arena, sizeof(g_cons_arena));
        g_cons_arena.pid = pid;
    }
    int found = -1;
    int free_idx = -1;
    int evict_idx = -1;
    uint64_t oldest_use = UINT64_MAX;
    for (unsigned i = 0; i < XSIM_CONSUMER_ARENA_CACHE_SIZE; ++i) {
        struct xsim_cons_arena_entry *e = &g_cons_arena.entries[i];
        if (e->arena_id == arena_id && e->base != 0) {
            found = (int)i;
            break;
        }
        if (e->arena_id == 0 && e->base == 0) {
            if (free_idx < 0) free_idx = (int)i;
        } else if (e->active_holds == 0 && e->last_use < oldest_use) {
            oldest_use = e->last_use;
            evict_idx = (int)i;
        }
    }
    if (found >= 0) {
        discard_base = (uint64_t)mapped;
        g_cons_arena.entries[found].active_holds++;
        g_cons_arena.entries[found].last_use = ++g_cons_arena.use_seq;
        *out_base = g_cons_arena.entries[found].base;
    } else if (free_idx >= 0 || evict_idx >= 0) {
        int slot = (free_idx >= 0) ? free_idx : evict_idx;
        if (free_idx < 0) {
            discard_base = g_cons_arena.entries[slot].base;
        }
        g_cons_arena.entries[slot].arena_id = arena_id;
        g_cons_arena.entries[slot].base = (uint64_t)mapped;
        g_cons_arena.entries[slot].last_use = ++g_cons_arena.use_seq;
        g_cons_arena.entries[slot].active_holds = 1;
        *out_base = (uint64_t)mapped;
    } else {
        discard_base = (uint64_t)mapped;
    }
    xsim_arena_unlock(&xsim_cons_spin, sm);

    if (discard_base != 0) {
        __linux_syscall(SYS_MUNMAP, (long)discard_base, (long)XSIM_COPY_ARENA_BYTES, 0, 0, 0, 0);
    }
    return (*out_base != 0) ? 0 : -1;
}

static int xsim_try_release_consumer_arena_addr(uint64_t addr, uint64_t size)
{
    if (!addr || size == 0 || size > XSIM_COPY_ARENA_SLOT_SIZE) {
        return 0;
    }
    unsigned int pid = (unsigned int)xsim_fast_pid();
    struct xsim_copy_arena_slot_ref flush_items[XSIM_MAX_PIGGYBACK_RELEASES];
    uint32_t flush_count = 0;
    int matched = 0;

    uint64_t sm = xsim_arena_lock(&xsim_cons_spin, pid);
    if (g_cons_arena.pid != pid) {
        xsim_zero_bytes(&g_cons_arena, sizeof(g_cons_arena));
        g_cons_arena.pid = pid;
        xsim_arena_unlock(&xsim_cons_spin, sm);
        return 0;
    }
    for (unsigned i = 0; i < XSIM_CONSUMER_ARENA_CACHE_SIZE; ++i) {
        struct xsim_cons_arena_entry *e = &g_cons_arena.entries[i];
        if (e->arena_id != 0 && e->base != 0 &&
            addr >= e->base && addr < e->base + XSIM_COPY_ARENA_BYTES) {
            uint64_t rel = addr - e->base;
            uint32_t slot_idx = (uint32_t)(rel >> 16);
            uint64_t in_slot = rel & (XSIM_COPY_ARENA_SLOT_SIZE - 1u);
            if (in_slot + size > XSIM_COPY_ARENA_SLOT_SIZE) {
                break;
            }
            matched = 1;
            if (e->active_holds > 0) {
                e->active_holds--;
            }
            e->last_use = ++g_cons_arena.use_seq;
            if (g_cons_arena.pending_count < XSIM_MAX_PIGGYBACK_RELEASES) {
                g_cons_arena.pending[g_cons_arena.pending_count++] =
                    (struct xsim_copy_arena_slot_ref){ e->arena_id, slot_idx, 0 };
            }
            if (g_cons_arena.pending_count >= 16u) {
                flush_count = g_cons_arena.pending_count;
                xsim_copy_bytes(flush_items, g_cons_arena.pending,
                                (size_t)flush_count * sizeof(flush_items[0]));
                g_cons_arena.pending_count = 0;
            }
            break;
        }
    }
    xsim_arena_unlock(&xsim_cons_spin, sm);

    if (flush_count > 0) {
        (void)xsim_release_copy_slots_rpc(flush_items, flush_count);
    }
    return matched;
}

__attribute__((visibility("default")))
int xsim_map_readonly_named_entry_and_dealloc(
    uint32_t port_name,
    uint64_t length,
    void **base_out,
    size_t *map_size_out,
    size_t *within_page_out)
{
    if (base_out) *base_out = NULL;
    if (map_size_out) *map_size_out = 0;
    if (within_page_out) *within_page_out = 0;
    if (!port_name || !mach_task_self_ || !length || !base_out || !map_size_out || !within_page_out) {
        return -1;
    }

    unsigned int pid = (unsigned int)xsim_fast_pid();
    struct {
        struct xsim_map_named_req req;
        struct xsim_map_named_releases_hdr rel_hdr;
        struct xsim_copy_arena_slot_ref rel_items[XSIM_MAX_PIGGYBACK_RELEASES];
    } mpkt;
    xsim_zero_bytes(&mpkt.req, sizeof(mpkt.req));
    mpkt.req.number = XSIM_DSERVER_CALLNUM_MAP_NAMED;
    mpkt.req.pid = (int32_t)pid;
    mpkt.req.tid = (int32_t)xsim_fast_tid();
    mpkt.req.architecture = 2u;
    mpkt.req.port_name = port_name;
    mpkt.req.flags = XSIM_MAP_NAMED_FLAG_FD_ONLY_RO | XSIM_MAP_NAMED_FLAG_DEALLOC_PORT |
                     XSIM_MAP_NAMED_FLAG_ARENA_OK;
    mpkt.req.initial_size = length;
    mpkt.req.cur_protection = 1;
    mpkt.req.max_protection = 1;
    mpkt.req.inheritance = VM_INHERIT_SHARE;

    uint32_t rel_count = 0;
    uint64_t sm = xsim_arena_lock(&xsim_cons_spin, pid);
    if (g_cons_arena.pid != pid) {
        xsim_zero_bytes(&g_cons_arena, sizeof(g_cons_arena));
        g_cons_arena.pid = pid;
    } else if (g_cons_arena.pending_count > 0) {
        rel_count = g_cons_arena.pending_count;
        if (rel_count > XSIM_MAX_PIGGYBACK_RELEASES) {
            rel_count = XSIM_MAX_PIGGYBACK_RELEASES;
        }
        mpkt.rel_hdr.release_count = rel_count;
        mpkt.rel_hdr.reserved = 0;
        xsim_copy_bytes(mpkt.rel_items, g_cons_arena.pending,
                        (size_t)rel_count * sizeof(mpkt.rel_items[0]));
        g_cons_arena.pending_count -= rel_count;
        if (g_cons_arena.pending_count > 0) {
            for (uint32_t k = 0; k < g_cons_arena.pending_count; ++k) {
                g_cons_arena.pending[k] = g_cons_arena.pending[k + rel_count];
            }
        }
    }
    xsim_arena_unlock(&xsim_cons_spin, sm);

    size_t req_len = (rel_count > 0)
        ? (sizeof(mpkt.req) + sizeof(mpkt.rel_hdr) + (size_t)rel_count * sizeof(mpkt.rel_items[0]))
        : sizeof(mpkt.req);
    struct xsim_map_named_arena_reply mrep;
    xsim_zero_bytes(&mrep, sizeof(mrep));
    int out_fd = -1;
    int rpc_err = xsim_dserver_fast_rpc_ex(&mpkt, req_len, XSIM_DSERVER_CALLNUM_MAP_NAMED,
                                           -1, &mrep, sizeof(mrep), &out_fd);
    if (rpc_err != 0 || mrep.base.code != 0 ||
        mrep.base.map_size == 0 || mrep.base.within_page >= mrep.base.map_size ||
        length > mrep.base.map_size - mrep.base.within_page) {
        if (out_fd >= 0) __linux_syscall(SYS_CLOSE, out_fd, 0, 0, 0, 0, 0);
        return -1;
    }

    if (mrep.arena_id != 0) {
        if (out_fd >= 0) __linux_syscall(SYS_CLOSE, out_fd, 0, 0, 0, 0, 0);
        if (mrep.slot_idx >= XSIM_COPY_ARENA_SLOTS ||
            mrep.base.file_offset < (uint64_t)mrep.slot_idx * XSIM_COPY_ARENA_SLOT_SIZE ||
            mrep.base.file_offset + mrep.base.map_size > (uint64_t)(mrep.slot_idx + 1U) * XSIM_COPY_ARENA_SLOT_SIZE) {
            struct xsim_copy_arena_slot_ref bad_ref = { mrep.arena_id, mrep.slot_idx, 0 };
            (void)xsim_release_copy_slots_rpc(&bad_ref, 1);
            return -2;
        }
        uint64_t arena_base = 0;
        if (xsim_consumer_arena_acquire(mrep.arena_id, &arena_base) != 0) {
            struct xsim_copy_arena_slot_ref bad_ref = { mrep.arena_id, mrep.slot_idx, 0 };
            (void)xsim_release_copy_slots_rpc(&bad_ref, 1);
            return -2;
        }
        *base_out = (void *)(uintptr_t)(arena_base + mrep.base.file_offset);
        *map_size_out = (size_t)mrep.base.map_size;
        *within_page_out = (size_t)mrep.base.within_page;
        return 0;
    }

    if (out_fd < 0 || mrep.base.fd_index != 0) {
        if (out_fd >= 0) __linux_syscall(SYS_CLOSE, out_fd, 0, 0, 0, 0, 0);
        return -1;
    }
    struct lock_token token = lock();
    long mapped = __linux_syscall(SYS_MMAP, 0, (long)mrep.base.map_size, 1, MAP_SHARED,
                                  out_fd, (long)mrep.base.file_offset);
    if (!(mapped < 0 && mapped >= -4095)) {
        forget((uint64_t)mapped, mrep.base.map_size);
    }
    unlock(token);
    __linux_syscall(SYS_CLOSE, out_fd, 0, 0, 0, 0, 0);
    if (mapped < 0 && mapped >= -4095) {
        /* Port was already deallocated on the server before returning. */
        return -2;
    }
    *base_out = (void *)(uintptr_t)mapped;
    *map_size_out = (size_t)mrep.base.map_size;
    *within_page_out = (size_t)mrep.base.within_page;
    return 0;
}

static int xsim_ensure_producer_arena(unsigned int pid)
{
    uint64_t sm = xsim_arena_lock(&xsim_prod_spin, pid);
    if (g_prod_arena.pid != pid) {
        xsim_zero_bytes(&g_prod_arena, sizeof(g_prod_arena));
        g_prod_arena.pid = pid;
    }
    if (g_prod_arena.arena_base != 0) {
        xsim_arena_unlock(&xsim_prod_spin, sm);
        return 0;
    }
    if (g_prod_arena.failed) {
        xsim_arena_unlock(&xsim_prod_spin, sm);
        return -1;
    }
    xsim_arena_unlock(&xsim_prod_spin, sm);

    long mfd = __linux_syscall(SYS_MEMFD_CREATE, (long)"xsim-copy-arena", MFD_CLOEXEC, 0, 0, 0, 0);
    if (mfd < 0) return -1;
    if (__linux_syscall(SYS_FTRUNCATE, mfd, (long)XSIM_COPY_ARENA_BYTES, 0, 0, 0, 0) != 0) {
        __linux_syscall(SYS_CLOSE, mfd, 0, 0, 0, 0, 0);
        return -1;
    }
    long base = __linux_syscall(SYS_MMAP, 0, (long)XSIM_COPY_ARENA_BYTES, 3, MAP_SHARED, mfd, 0);
    if ((base < 0 && base >= -4095) || base == 0) {
        __linux_syscall(SYS_CLOSE, mfd, 0, 0, 0, 0, 0);
        return -1;
    }
    if (__linux_syscall(SYS_MADVISE, base, (long)XSIM_COPY_ARENA_BYTES, MADV_DONTFORK, 0, 0, 0) != 0) {
        __linux_syscall(SYS_MUNMAP, base, (long)XSIM_COPY_ARENA_BYTES, 0, 0, 0, 0);
        __linux_syscall(SYS_CLOSE, mfd, 0, 0, 0, 0, 0);
        return -1;
    }
    struct lock_token otoken = lock();
    forget((uint64_t)base, XSIM_COPY_ARENA_BYTES);
    unlock(otoken);

    struct xsim_register_copy_arena_req rreq;
    xsim_zero_bytes(&rreq, sizeof(rreq));
    rreq.number = XSIM_DSERVER_CALLNUM_REGISTER_COPY_ARENA;
    rreq.pid = (int32_t)pid;
    rreq.tid = (int32_t)xsim_fast_tid();
    rreq.architecture = 2u;
    rreq.fd_index = 0;
    rreq.arena_bytes = XSIM_COPY_ARENA_BYTES;
    struct xsim_register_copy_arena_reply rrep;
    xsim_zero_bytes(&rrep, sizeof(rrep));
    int status_fd = -1;
    int rpc_err = xsim_dserver_fast_rpc_ex(&rreq, sizeof(rreq), XSIM_DSERVER_CALLNUM_REGISTER_COPY_ARENA,
                                           (int)mfd, &rrep, sizeof(rrep), &status_fd);
    __linux_syscall(SYS_CLOSE, mfd, 0, 0, 0, 0, 0);
    if (rpc_err != 0 || rrep.code != 0 || rrep.arena_id == 0 || status_fd < 0 || rrep.status_fd_index != 0) {
        if (status_fd >= 0) __linux_syscall(SYS_CLOSE, status_fd, 0, 0, 0, 0, 0);
        __linux_syscall(SYS_MUNMAP, base, (long)XSIM_COPY_ARENA_BYTES, 0, 0, 0, 0);
        sm = xsim_arena_lock(&xsim_prod_spin, pid);
        if (g_prod_arena.pid == pid && g_prod_arena.arena_base == 0 && rpc_err == 0) {
            g_prod_arena.failed = 1;
        }
        xsim_arena_unlock(&xsim_prod_spin, sm);
        return -1;
    }
    long sbits = __linux_syscall(SYS_MMAP, 0, 4096, 1, MAP_SHARED, status_fd, 0);
    __linux_syscall(SYS_CLOSE, status_fd, 0, 0, 0, 0, 0);
    if ((sbits < 0 && sbits >= -4095) || sbits == 0) {
        __linux_syscall(SYS_MUNMAP, base, (long)XSIM_COPY_ARENA_BYTES, 0, 0, 0, 0);
        return -1;
    }
    if (__linux_syscall(SYS_MADVISE, sbits, 4096, MADV_DONTFORK, 0, 0, 0) != 0) {
        __linux_syscall(SYS_MUNMAP, sbits, 4096, 0, 0, 0, 0);
        __linux_syscall(SYS_MUNMAP, base, (long)XSIM_COPY_ARENA_BYTES, 0, 0, 0, 0);
        return -1;
    }

    int raced = 0;
    sm = xsim_arena_lock(&xsim_prod_spin, pid);
    if (g_prod_arena.pid != pid) {
        xsim_zero_bytes(&g_prod_arena, sizeof(g_prod_arena));
        g_prod_arena.pid = pid;
    }
    if (g_prod_arena.arena_base == 0) {
        g_prod_arena.arena_id = rrep.arena_id;
        g_prod_arena.arena_base = (uint64_t)base;
        g_prod_arena.status_bits = (const uint64_t *)(uintptr_t)sbits;
        xsim_zero_bytes(g_prod_arena.local_busy, sizeof(g_prod_arena.local_busy));
        g_prod_arena.cursor = 0;
    } else {
        raced = 1;
    }
    xsim_arena_unlock(&xsim_prod_spin, sm);
    if (raced) {
        __linux_syscall(SYS_MUNMAP, sbits, 4096, 0, 0, 0, 0);
        __linux_syscall(SYS_MUNMAP, base, (long)XSIM_COPY_ARENA_BYTES, 0, 0, 0, 0);
    }
    return 0;
}

static int xsim_make_named_copy_arena_fast(uint64_t map_start, uint64_t map_size,
                                           uint64_t data_offset, int permission,
                                           uint64_t *size, uint32_t *handle)
{
    if ((permission & 0x2) != 0 || map_size == 0 || map_size > XSIM_COPY_ARENA_SLOT_SIZE) {
        return -1;
    }
    unsigned int pid = (unsigned int)xsim_fast_pid();
    if (xsim_ensure_producer_arena(pid) != 0) {
        return -1;
    }

    uint64_t arena_id = 0;
    uint64_t arena_base = 0;
    uint32_t chosen_slot = XSIM_COPY_ARENA_SLOTS;
    uint64_t sm = xsim_arena_lock(&xsim_prod_spin, pid);
    if (g_prod_arena.pid == pid && g_prod_arena.arena_base != 0 && g_prod_arena.status_bits != NULL) {
        uint32_t start = g_prod_arena.cursor & (XSIM_COPY_ARENA_SLOTS - 1u);
        for (uint32_t off = 0; off < XSIM_COPY_ARENA_SLOTS; ++off) {
            uint32_t slot = (start + off) & (XSIM_COPY_ARENA_SLOTS - 1u);
            uint32_t word = slot >> 6;
            uint64_t mask = 1ULL << (slot & 63u);
            if ((g_prod_arena.local_busy[word] & mask) != 0) {
                continue;
            }
            uint64_t sbits = __atomic_load_n(&g_prod_arena.status_bits[word], __ATOMIC_ACQUIRE);
            if ((sbits & mask) != 0) {
                continue;
            }
            g_prod_arena.local_busy[word] |= mask;
            g_prod_arena.cursor = (slot + 1u) & (XSIM_COPY_ARENA_SLOTS - 1u);
            arena_id = g_prod_arena.arena_id;
            arena_base = g_prod_arena.arena_base;
            chosen_slot = slot;
            break;
        }
    }
    xsim_arena_unlock(&xsim_prod_spin, sm);

    if (chosen_slot >= XSIM_COPY_ARENA_SLOTS || arena_id == 0 || arena_base == 0) {
        return -1;
    }

    void *dst = (void *)(uintptr_t)(arena_base + (uint64_t)chosen_slot * XSIM_COPY_ARENA_SLOT_SIZE);
    xsim_fast_copy_pages(dst, (const void *)(uintptr_t)map_start, (size_t)map_size);

    struct xsim_make_named_copy_arena_req areq;
    xsim_zero_bytes(&areq, sizeof(areq));
    areq.base.number = XSIM_DSERVER_CALLNUM_MAKE_NAMED_COPY;
    areq.base.pid = (int32_t)pid;
    areq.base.tid = (int32_t)xsim_fast_tid();
    areq.base.architecture = 2u;
    areq.base.fd_index = -1;
    areq.base.protections = (uint32_t)(permission & 0x7);
    areq.base.map_size = map_size;
    areq.base.data_offset = data_offset;
    areq.arena_id = arena_id;
    areq.slot_idx = chosen_slot;
    struct xsim_make_named_copy_reply rep;
    xsim_zero_bytes(&rep, sizeof(rep));
    int rpc_err = xsim_dserver_fast_rpc_ex(&areq, sizeof(areq), XSIM_DSERVER_CALLNUM_MAKE_NAMED_COPY,
                                           -1, &rep, sizeof(rep), NULL);

    sm = xsim_arena_lock(&xsim_prod_spin, pid);
    if (g_prod_arena.pid == pid && g_prod_arena.arena_id == arena_id) {
        g_prod_arena.local_busy[chosen_slot >> 6] &= ~(1ULL << (chosen_slot & 63u));
    }
    xsim_arena_unlock(&xsim_prod_spin, sm);

    if (rpc_err != 0 || rep.code != 0 || !rep.port_name) {
        return -1;
    }
    uint64_t reported_size = map_size - data_offset;
    uint32_t new_port = rep.port_name;
    if (!copy_memory(&reported_size, (uintptr_t)size, sizeof(reported_size), 1) ||
        !copy_memory(&new_port, (uintptr_t)handle, sizeof(new_port), 1)) {
        mach_port_deallocate(mach_task_self_, rep.port_name);
        return K_INVALID_ADDRESS;
    }
    return 0;
}

static int xsim_make_named_copy_fast(uint64_t *size, uint64_t offset, int permission, uint32_t *handle)
{
    uint64_t requested = 0;
    uint32_t initial_handle = 0;
    if (!copy_memory(&requested, (uintptr_t)size, sizeof(requested), 0) ||
        !copy_memory(&initial_handle, (uintptr_t)handle, sizeof(initial_handle), 0)) {
        return -1;
    }
    if (!requested || requested > SHARE_LIMIT || offset > UINT64_MAX - requested - (PAGE - 1)) {
        return -1;
    }
    uint64_t map_start = offset & ~(uint64_t)(PAGE - 1);
    uint64_t map_end = (offset + requested + PAGE - 1) & ~(uint64_t)(PAGE - 1);
    uint64_t map_size = map_end - map_start;
    if (!map_size || map_size > (uint64_t)SHARE_LIMIT + PAGE) {
        return -1;
    }
    uint64_t data_offset = (permission & 0x100000) ? (offset - map_start) : 0;
    if ((permission & 0x2) == 0 && map_size <= XSIM_COPY_ARENA_SLOT_SIZE) {
        int arena_rc = xsim_make_named_copy_arena_fast(
            map_start, map_size, data_offset, permission, size, handle);
        if (arena_rc >= 0) {
            return arena_rc;
        }
    }
    long memfd_flags = ((permission & 0x2) == 0) ? (MFD_CLOEXEC | MFD_ALLOW_SEALING) : MFD_CLOEXEC;
    long fd = __linux_syscall(SYS_MEMFD_CREATE, (long)"xsim-named-copy", memfd_flags, 0, 0, 0, 0);
    if (fd < 0) return -1;
    size_t written = 0;
    const char *src = (const char *)(uintptr_t)map_start;
    while (written < (size_t)map_size) {
        long n = __linux_syscall(SYS_WRITE, fd, (long)(src + written),
                                 (long)((size_t)map_size - written), 0, 0, 0);
        if (n < 0) {
            if (n == -4) continue;
            __linux_syscall(SYS_CLOSE, fd, 0, 0, 0, 0, 0);
            return -1;
        }
        if (n == 0) {
            __linux_syscall(SYS_CLOSE, fd, 0, 0, 0, 0, 0);
            return -1;
        }
        written += (size_t)n;
    }
    if ((permission & 0x2) == 0) {
        (void)__linux_syscall(SYS_FCNTL, fd, F_ADD_SEALS,
                              F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL,
                              0, 0, 0);
    }
    struct xsim_make_named_copy_req req;
    xsim_zero_bytes(&req, sizeof(req));
    req.number = XSIM_DSERVER_CALLNUM_MAKE_NAMED_COPY;
    req.pid = (int32_t)xsim_fast_pid();
    req.tid = (int32_t)xsim_fast_tid();
    req.architecture = 2u;
    req.fd_index = 0;
    req.protections = (uint32_t)(permission & 0x7);
    req.map_size = map_size;
    req.data_offset = data_offset;
    struct xsim_make_named_copy_reply rep;
    xsim_zero_bytes(&rep, sizeof(rep));
    int rpc_err = xsim_dserver_fast_rpc_ex(&req, sizeof(req), XSIM_DSERVER_CALLNUM_MAKE_NAMED_COPY,
                                           (int)fd, &rep, sizeof(rep), NULL);
    __linux_syscall(SYS_CLOSE, fd, 0, 0, 0, 0, 0);
    if (rpc_err != 0 || rep.code != 0 || !rep.port_name) {
        return -1;
    }
    uint64_t reported_size = map_size - data_offset;
    uint32_t new_port = rep.port_name;
    if (!copy_memory(&reported_size, (uintptr_t)size, sizeof(reported_size), 1) ||
        !copy_memory(&new_port, (uintptr_t)handle, sizeof(new_port), 1)) {
        mach_port_deallocate(mach_task_self_, rep.port_name);
        return K_INVALID_ADDRESS;
    }
    return 0;
}
#else
static int xsim_register_backing_fd(int fd, uint64_t address, uint64_t size)
{
    (void)fd;(void)address;(void)size;
    return -38;
}
static int xsim_untrack_named(uint64_t address, uint64_t size)
{
    (void)address;(void)size;
    return -38;
}
__attribute__((visibility("default")))
int xsim_extract_named_entry_fd(uint32_t port_name, uint64_t min_size, uint64_t *mapped_size_out)
{
    (void)port_name;(void)min_size;
    if (mapped_size_out) *mapped_size_out = 0;
    return -1;
}
__attribute__((visibility("default")))
int xsim_map_readonly_named_entry_and_dealloc(
    uint32_t port_name,
    uint64_t length,
    void **base_out,
    size_t *map_size_out,
    size_t *within_page_out)
{
    (void)port_name;(void)length;
    if (base_out) *base_out = NULL;
    if (map_size_out) *map_size_out = 0;
    if (within_page_out) *within_page_out = 0;
    return -1;
}
static int xsim_make_named_copy_fast(uint64_t *size, uint64_t offset, int permission, uint32_t *handle)
{
    (void)size;(void)offset;(void)permission;(void)handle;
    return -1;
}
static int xsim_try_release_consumer_arena_addr(uint64_t addr, uint64_t size)
{
    (void)addr;(void)size;
    return 0;
}
#endif

static int xsim_unmap_named_guard_locked(uint64_t addr, uint64_t rounded)
{
    long guard = __linux_syscall(SYS_MMAP, (long)addr, (long)rounded, 0,
                                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0);
    if ((uint64_t)guard != addr) {
        return -1;
    }
    if (xsim_untrack_named(addr, rounded) == 0) {
        __linux_syscall(SYS_MUNMAP, (long)addr, (long)rounded, 0, 0, 0, 0);
        return 0;
    }
    return 1;
}

static void xsim_maybe_register_shared_backing(uint32_t task,uint64_t allocated,uint64_t rounded,int current,int fd)
{
    static atomic_int map_files_state=0;
    int state=atomic_load_explicit(&map_files_state,memory_order_acquire);
    if(state==1)return;
    if(state==0){
        char path[96],*p=path;
        const char *pre="/proc/self/map_files/";
        while(*pre)*p++=*pre++;
        p=xsim_append_hex(p,allocated);
        *p++='-';
        p=xsim_append_hex(p,allocated+rounded);
        *p='\0';
        long probe=__linux_syscall(SYS_OPENAT,-100,(long)path,0x80000,0,0,0);
        if(probe>=0){
            __linux_syscall(SYS_CLOSE,probe,0,0,0,0,0);
            atomic_store_explicit(&map_files_state,1,memory_order_release);
            return;
        }
        if(probe==-1||probe==-13)atomic_store_explicit(&map_files_state,-1,memory_order_release);
    }
    if(fd>=0&&xsim_register_backing_fd(fd,allocated,rounded)==0)return;
    if(!(current&1))__linux_syscall(SYS_MPROTECT,(long)allocated,PAGE,(long)(current|1),0,0,0);
    uint32_t perm=(current&2)?0x400003U:0x400001U;
    uint64_t sz=PAGE;uint32_t tmp_port=0;
    if(xsim_original_mach_make_memory_entry_64(task,&sz,allocated,(int)perm,&tmp_port,0)!=0&&perm==0x400003U){
        sz=PAGE;tmp_port=0;
        xsim_original_mach_make_memory_entry_64(task,&sz,allocated,0x400001,&tmp_port,0);
    }
    if(tmp_port)mach_port_deallocate(task,tmp_port);
    if(!(current&1))__linux_syscall(SYS_MPROTECT,(long)allocated,PAGE,(long)current,0,0,0);
}
int xsim_mach_vm_map(uint32_t task,uint64_t *address,uint64_t size,uint64_t mask,
    int flags,uint32_t object,uint64_t offset,int copy,int current,int maximum,int inheritance)
{
    /* Other operations retain the checked existing implementation. The new
     * path accepts only a tuple whose whole mapping policy has a backend.
     * max=ALL imposes no extra restriction on later protection changes.
     */
    if(task!=mach_task_self_)return K_NOT_SUPPORTED;
    if(object){
        /* A named entry is mapped by the server (vm_map.c:4182-4199 checks)
         * as an actual Linux shared mapping, which fork children inherit:
         * VM_INHERIT_SHARE. NONE is applied here with MADV_DONTFORK under the
         * same fork lock. The server admits private mappings of COPY entries
         * and refuses private mappings of SHARE entries.
         */
        if((copy!=0&&copy!=1)||inheritance!=VM_INHERIT_NONE)return K_NOT_SUPPORTED;
        /* libxpc maps both large DATA (copy=1) and xpc_shmem (copy=0) with
         * paired VM_PROT_IS_MASK protections (0x43/0x43). When cur==max with
         * VM_PROT_IS_MASK, XNU vm_map.c:4176-4181 resolves both to the same
         * masked protection, so the actual VMA protection mapped by the server
         * equals the ceiling. Other mask shapes still lack a ceiling query. */
        int masked_equal=(current==maximum)&&((current&0x40)!=0);
        int recorded_maximum=maximum;
        int recorded_current=current;
        if(!masked_equal&&((current|maximum)&0x40))return K_NOT_SUPPORTED;
        if(!size||size>INT64_MAX-PAGE)return K_NOT_SUPPORTED;
        uint64_t rounded=0,mapped=0,hint=0;
        if(!copy_memory(&hint,(uintptr_t)address,sizeof(hint),0))return K_INVALID_ADDRESS;
        mapped=hint;
        struct lock_token token=lock();unsigned int pid=token.pid;int slot=obj_alloc_slot();
        if(slot<0){unlock(token);return K_RESOURCE_SHORTAGE;}
        obj_set(slot,(struct object){0,0,(int)pid,0,maximum,2,0,0,0});
#ifdef XSIM_SOURCE_BINDINGS
        if((flags&VM_FLAGS_ANYWHERE)&&
           !((uint32_t)flags&~(VM_FLAGS_ANYWHERE|VM_FLAGS_ALIAS_MASK|VM_FLAGS_RETURN_DATA_ADDR))&&
           mask<=PAGE-1&&!(mask&(mask+1))&&
           (uint64_t)size<=INT64_MAX-2*PAGE){
            uint64_t base_rounded=((uint64_t)size+PAGE-1)&~(uint64_t)(PAGE-1);
            uint64_t reserve_size=(flags&VM_FLAGS_RETURN_DATA_ADDR)?(base_rounded+PAGE):base_rounded;
            long rva=__linux_syscall(SYS_MMAP,(long)(hint&~(uint64_t)(PAGE-1)),(long)reserve_size,
                                     0,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
            if(!(rva<0&&rva>=-4095)&&(uint64_t)rva>=PAGE){
                struct xsim_map_named_req mreq;
                xsim_zero_bytes(&mreq,sizeof(mreq));
                mreq.number=XSIM_DSERVER_CALLNUM_MAP_NAMED;
                mreq.pid=(int32_t)xsim_fast_pid();
                mreq.tid=(int32_t)xsim_fast_tid();
                mreq.architecture=2u;
                mreq.port_name=object;
                mreq.flags=(uint32_t)flags;
                mreq.initial_size=size;
                mreq.offset=offset;
                mreq.reserved_addr=(uint64_t)rva;
                mreq.reserved_size=reserve_size;
                mreq.copy=(uint32_t)copy;
                mreq.cur_protection=current;
                mreq.max_protection=maximum;
                mreq.inheritance=VM_INHERIT_SHARE;
                mreq.mask=(uint32_t)mask;
                struct xsim_map_named_reply mrep;
                xsim_zero_bytes(&mrep,sizeof(mrep));
                int mapped_fd=-1;
                int rpc_err=xsim_dserver_fast_rpc_ex(&mreq,sizeof(mreq),XSIM_DSERVER_CALLNUM_MAP_NAMED,
                                                     -1,&mrep,sizeof(mrep),&mapped_fd);
                if(rpc_err==0&&mrep.code==0&&mapped_fd>=0&&mrep.fd_index==0&&
                   mrep.map_size>=PAGE&&mrep.map_size<=reserve_size&&
                   !(mrep.map_size&(PAGE-1))&&mrep.within_page<PAGE){
                    long mrc=__linux_syscall(SYS_MMAP,rva,(long)mrep.map_size,(long)mrep.linux_prot,
                                             MAP_SHARED|MAP_FIXED,(long)mapped_fd,(long)mrep.file_offset);
                    if(reserve_size>mrep.map_size){
                        __linux_syscall(SYS_MUNMAP,rva+(long)mrep.map_size,(long)(reserve_size-mrep.map_size),0,0,0,0);
                    }
                    if((uint64_t)mrc!=(uint64_t)rva){
                        __linux_syscall(SYS_CLOSE,mapped_fd,0,0,0,0,0);
                        xsim_untrack_named((uint64_t)rva,mrep.map_size);
                        __linux_syscall(SYS_MUNMAP,rva,(long)mrep.map_size,0,0,0,0);
                        obj_clear(slot);
                        unlock(token);return K_NO_SPACE;
                    }
                    uint64_t out_addr=(uint64_t)rva+mrep.within_page;
                    int advice=__linux_syscall(SYS_MADVISE,rva,(long)mrep.map_size,MADV_DONTFORK,0,0,0);
                    int copied=!advice&&copy_memory(&out_addr,(uintptr_t)address,sizeof(out_addr),1);
                    if(!copied){
                        __linux_syscall(SYS_CLOSE,mapped_fd,0,0,0,0,0);
                        if(xsim_unmap_named_guard_locked((uint64_t)rva,mrep.map_size)!=0){
                            __linux_syscall(SYS_MUNMAP,rva,(long)mrep.map_size,0,0,0,0);
                        }
                        copy_memory(&hint,(uintptr_t)address,sizeof(hint),1);
                        obj_clear(slot);
                        unlock(token);return advice?K_NOT_SUPPORTED:K_INVALID_ADDRESS;
                    }
                    if(g_xsim_map_named_cap.active&&g_xsim_map_named_cap.fd_out&&
                       mrep.file_offset==0&&mrep.within_page==0){
                        if(*g_xsim_map_named_cap.fd_out>=0){
                            __linux_syscall(SYS_CLOSE,*g_xsim_map_named_cap.fd_out,0,0,0,0,0);
                        }
                        *g_xsim_map_named_cap.fd_out=mapped_fd;
                        if(g_xsim_map_named_cap.offset_out)*g_xsim_map_named_cap.offset_out=mrep.file_offset;
                        if(g_xsim_map_named_cap.within_page_out)*g_xsim_map_named_cap.within_page_out=mrep.within_page;
                        if(g_xsim_map_named_cap.map_size_out)*g_xsim_map_named_cap.map_size_out=mrep.map_size;
                        mapped_fd=-1;
                    }
                    if(mapped_fd>=0)__linux_syscall(SYS_CLOSE,mapped_fd,0,0,0,0,0);
                    forget((uint64_t)rva,mrep.map_size);
                    obj_set(slot,(struct object){(uint64_t)rva,mrep.map_size,(int)pid,0,mrep.effective_max,1,0,mrep.linux_prot,0});
                    unlock(token);return 0;
                }
                if(mapped_fd>=0)__linux_syscall(SYS_CLOSE,mapped_fd,0,0,0,0,0);
                __linux_syscall(SYS_MUNMAP,rva,(long)reserve_size,0,0,0,0);
                if(rpc_err==0&&mrep.code!=0&&mrep.code!=K_NOT_SUPPORTED){
                    obj_clear(slot);
                    unlock(token);return mrep.code;
                }
            }
        }
#endif
        /* The generated stub receives our private slot. Caller copyout happens
         * only after inheritance is established and can be rolled back. */
        int result=xsim_original_mach_vm_map(task,&mapped,size,mask,flags,object,offset,copy,current,maximum,VM_INHERIT_SHARE);
        if(result){obj_clear(slot);unlock(token);return result;}
        uint64_t base=mapped&~(uint64_t)(PAGE-1);
        rounded=(size+(mapped-base)+PAGE-1)&~(uint64_t)(PAGE-1);
        if(masked_equal){
            struct share_region region;
            if(!share_region_at(base,&region)||region.address>base||region.end<base+rounded){
                uintptr_t entry=XSIM_VM_DEALLOCATE_ENTRY;
                int (*deallocate)(uint32_t,uint64_t,uint64_t)=(void *)entry;
                int cleanup=deallocate(task,base,rounded);
                obj_clear(slot);
                unlock(token);return cleanup?cleanup:K_NOT_SUPPORTED;
            }
            recorded_maximum=region.protection;
            recorded_current=region.protection;
        }
        int advice=__linux_syscall(SYS_MADVISE,(long)base,(long)rounded,MADV_DONTFORK,0,0,0);
        int copied=!advice&&copy_memory(&mapped,(uintptr_t)address,sizeof(mapped),1);
        if(!copied){
            uintptr_t entry=XSIM_VM_DEALLOCATE_ENTRY;
            int (*deallocate)(uint32_t,uint64_t,uint64_t)=(void *)entry;
            int cleanup=deallocate(task,base,rounded);
            copy_memory(&hint,(uintptr_t)address,sizeof(hint),1);
            obj_clear(slot);
            unlock(token);return cleanup?cleanup:(advice?K_NOT_SUPPORTED:K_INVALID_ADDRESS);
        }
        forget(base,rounded);
        obj_set(slot,(struct object){base,rounded,(int)pid,0,recorded_maximum,1,0,recorded_current,0});
        unlock(token);return 0;
    }
    if(offset||copy)return K_NOT_SUPPORTED;
    if(inheritance==VM_INHERIT_COPY&&!(flags&VM_FLAGS_ANYWHERE)&&(flags&VM_FLAGS_OVERWRITE)){
        /* Fixed zero-filled anonymous overwrite (used by WTF::makePagesFreezable
         * before lowering maximum protection via mach_vm_protect set_maximum=1).
         * VM_FLAGS_PERMANENT (0x80) and other unbacked flag bits return K_NOT_SUPPORTED
         * so callers fall back cleanly to ordinary VM_FLAGS_OVERWRITE (0x4000). */
        if(((uint32_t)flags&~(VM_FLAGS_OVERWRITE|VM_FLAGS_ALIAS_MASK))!=0)return K_NOT_SUPPORTED;
        if(mask>PAGE-1||(mask&(mask+1))||maximum<0||(maximum&~7)||current<0||(current&~maximum)||
           !size||size>INT64_MAX-PAGE)return K_NOT_SUPPORTED;
        uint64_t hint=0;
        if(!copy_memory(&hint,(uintptr_t)address,sizeof(hint),0))return K_INVALID_ADDRESS;
        uint64_t rounded=(size+PAGE-1)&~(uint64_t)(PAGE-1);
        if((hint&(PAGE-1))||(hint&mask)||hint>UINT64_MAX-rounded)return K_INVALID_ARGUMENT;
        struct lock_token token=lock();unsigned int pid=token.pid;
        for(int i=0;i<max_used_slot;i++)if((objects[i].named||objects[i].converted)&&overlaps(hint,rounded,&objects[i])){
            unlock(token);return K_NOT_SUPPORTED;
        }
        int slot=obj_alloc_slot();
        if(slot<0){unlock(token);return K_RESOURCE_SHORTAGE;}
        long allocated=__linux_syscall(SYS_MMAP,(long)hint,(long)rounded,current,MAP_PRIVATE|MAP_ANONYMOUS|MAP_FIXED,-1,0);
        if((uint64_t)allocated!=hint){unlock(token);return K_RESOURCE_SHORTAGE;}
        forget(hint,rounded);
        obj_set(slot,(struct object){hint,rounded,(int)pid,0,maximum,0,0,current,1});
        unlock(token);return 0;
    }
    if(inheritance==VM_INHERIT_COPY&&(flags&VM_FLAGS_ANYWHERE)&&!(flags&VM_FLAGS_OVERWRITE)&&
       ((uint32_t)flags&~(VM_FLAGS_ANYWHERE|VM_FLAGS_ALIAS_MASK))==0&&(maximum!=7||mask!=0)){
        /* Aligned/capped VM_INHERIT_COPY reservation (used by WTF::OSAllocator
         * and JSC StructureMemoryManager). Avoids Darling's MIG RPC refusal
         * when max != VM_PROT_ALL or a power-of-two alignment mask is requested. */
        if(maximum<0||(maximum&~7)||current<0||(current&~maximum)||
           !size||size>INT64_MAX-PAGE)return K_NOT_SUPPORTED;
        if(mask==UINT64_MAX||(mask&(mask+1)))return K_INVALID_ARGUMENT;
        uint64_t rounded=(size+PAGE-1)&~(uint64_t)(PAGE-1);
        uint64_t align=(mask>=PAGE)?(mask+1):PAGE;
        if(!align||rounded>(uint64_t)INT64_MAX-align)return K_INVALID_ARGUMENT;
        uint64_t hint=0;
        if(!copy_memory(&hint,(uintptr_t)address,sizeof(hint),0))return K_INVALID_ADDRESS;
        struct lock_token token=lock();unsigned int pid=token.pid;
        int slot=-1;
        if(maximum!=7){
            slot=obj_alloc_slot();
            if(slot<0){unlock(token);return K_RESOURCE_SHORTAGE;}
        }
        long raw=__linux_syscall(SYS_MMAP,(long)(hint&~(uint64_t)(PAGE-1)),(long)rounded,current,MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE,-1,0);
        if(raw<0&&raw>=-4095){unlock(token);return K_RESOURCE_SHORTAGE;}
        uint64_t result=(uint64_t)raw;
        if(mask&&(result&mask)!=0){
            __linux_syscall(SYS_MUNMAP,raw,(long)rounded,0,0,0,0);
            uint64_t span=rounded+align;
            raw=__linux_syscall(SYS_MMAP,0,(long)span,current,MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE,-1,0);
            if(raw<0&&raw>=-4095){unlock(token);return K_RESOURCE_SHORTAGE;}
            uint64_t base=(uint64_t)raw;
            result=(base+mask)&~mask;
            uint64_t prefix=result-base;
            uint64_t suffix=(base+span)-(result+rounded);
            if(prefix)__linux_syscall(SYS_MUNMAP,(long)base,(long)prefix,0,0,0,0);
            if(suffix)__linux_syscall(SYS_MUNMAP,(long)(result+rounded),(long)suffix,0,0,0,0);
        }
        if(!copy_memory(&result,(uintptr_t)address,sizeof(result),1)){
            __linux_syscall(SYS_MUNMAP,(long)result,(long)rounded,0,0,0,0);
            unlock(token);return K_INVALID_ADDRESS;
        }
        forget(result,rounded);
        if(slot>=0)obj_set(slot,(struct object){result,rounded,(int)pid,0,maximum,0,0,current,1});
        unlock(token);return 0;
    }
    if(inheritance!=2){
        struct lock_token token=lock();
        int result=xsim_original_mach_vm_map(task,address,size,mask,flags,object,offset,copy,current,maximum,inheritance);
        unlock(token);return result;
    }
    if(mask||(maximum!=7&&maximum!=3)||current<0||(current&~maximum)||
       ((uint32_t)flags&~0xff000003U)||!(flags&1)||!size||size>INT64_MAX-PAGE)return K_NOT_SUPPORTED;
    uint64_t hint=0;
    if(!copy_memory(&hint,(uintptr_t)address,sizeof(hint),0))return K_INVALID_ADDRESS;
    uint64_t rounded=(size+PAGE-1)&~(uint64_t)(PAGE-1);
    struct lock_token token=lock();unsigned int pid=token.pid;int slot=obj_alloc_slot();
    if(slot<0){unlock(token);return K_RESOURCE_SHORTAGE;}
    /* maxALL uses an executable-capable memory file. The exact original
     * logd maxRW tuple uses a fresh unlinked file on a NOEXEC tmpfs mount,
     * so even raw Linux mprotect cannot add executable permission. */
    long fd=maximum==7?
        __linux_syscall(SYS_MEMFD_CREATE,(long)"xsim-anonymous",MFD_CLOEXEC,0,0,0,0):
        __linux_syscall(SYS_OPENAT,-100,(long)"/dev/shm",0x490002,0600,0,0);
    if(fd<0){unlock(token);return K_RESOURCE_SHORTAGE;}
    if(maximum==3){
        uint64_t filesystem[16]={0};
        if(__linux_syscall(SYS_FSTATFS,fd,(long)filesystem,0,0,0,0)||
            !(filesystem[10]&8)){
            __linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);unlock(token);return K_NOT_SUPPORTED;
        }
    }
    if(__linux_syscall(SYS_FTRUNCATE,fd,(long)rounded,0,0,0,0)){
        __linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);unlock(token);return K_RESOURCE_SHORTAGE;
    }
    long allocated=__linux_syscall(SYS_MMAP,(long)(hint&~(uint64_t)(PAGE-1)),(long)rounded,current,MAP_SHARED,fd,0);
    if(allocated<0&&allocated>=-4095){__linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);unlock(token);return K_RESOURCE_SHORTAGE;}
    xsim_maybe_register_shared_backing(task,(uint64_t)allocated,rounded,current,(int)fd);
    __linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);
    if(__linux_syscall(SYS_MADVISE,allocated,(long)rounded,MADV_DONTFORK,0,0,0)){
        __linux_syscall(SYS_MUNMAP,allocated,(long)rounded,0,0,0,0);unlock(token);return K_NOT_SUPPORTED;
    }
    uint64_t result=(uint64_t)allocated;
    if(!copy_memory(&result,(uintptr_t)address,sizeof(result),1)){
        __linux_syscall(SYS_MUNMAP,allocated,(long)rounded,0,0,0,0);unlock(token);return K_INVALID_ADDRESS;
    }
    /* A new actual mapping can reuse a range that a raw unmap removed. */
    forget(result,rounded);
    obj_set(slot,(struct object){result,rounded,(int)pid,(flags&2)!=0,maximum,0,0,current,0});
    unlock(token);return 0;
}
/* The same self-task barrier covers extraction and every local mapping and
 * protection operation implemented here. The server must also serialize
 * remote VM operations before a general concurrent-use claim is valid. */
int xsim_mach_make_memory_entry_64(uint32_t task,uint64_t *size,uint64_t offset,
    int permission,uint32_t *handle,uint32_t parent)
{
    if(task!=mach_task_self_)return K_NOT_SUPPORTED;
    if(!parent&&(permission&0x200000)!=0&&(permission&~(0x7|0x40|0x100000|0x200000))==0&&
       (permission&0x7)!=0&&size!=0&&handle!=0){
        int fast_rc=xsim_make_named_copy_fast(size,offset,permission,handle);
        if(fast_rc>=0)return fast_rc;
    }
    struct lock_token token=lock();
    int share_eligible=!parent&&xsim_share_flags_supported((unsigned int)permission)&&(permission&0x3)&&!(permission&0x4);
    if(share_eligible){
        uint64_t requested=0;uint32_t initial=0;
        if(copy_memory(&requested,(uintptr_t)size,sizeof(requested),0)&&
           copy_memory(&initial,(uintptr_t)handle,sizeof(initial),0)&&
           requested&&requested<=SHARE_LIMIT&&offset<=UINT64_MAX-requested-(PAGE-1)){
            uint64_t base=offset&~(uint64_t)(PAGE-1);
            uint64_t extent=((offset+requested+PAGE-1)&~(uint64_t)(PAGE-1))-base;
            int known_private=0;
            for(int i=0;i<max_used_slot;i++){
                if(objects[i].fixed_anon&&!objects[i].converted&&!objects[i].named&&
                   objects[i].size&&base>=objects[i].address&&
                   extent<=objects[i].address+objects[i].size-base){
                    known_private=1;break;
                }
            }
            if(known_private){
                if(!copy_memory(&requested,(uintptr_t)size,sizeof(requested),1)||
                   !copy_memory(&initial,(uintptr_t)handle,sizeof(initial),1)){
                    unlock(token);return K_INVALID_ADDRESS;
                }
                long keep_fd=-1;
                if(!share_convert(base,extent,&keep_fd)){
                    if(keep_fd>=0)xsim_register_backing_fd((int)keep_fd,base,extent);
                    int fast_res=xsim_original_mach_make_memory_entry_64(task,size,offset,permission,handle,parent);
                    if(keep_fd>=0)__linux_syscall(SYS_CLOSE,keep_fd,0,0,0,0,0);
                    unlock(token);return fast_res;
                }
                if(keep_fd>=0)__linux_syscall(SYS_CLOSE,keep_fd,0,0,0,0,0);
            }
        }
    }
    int result=xsim_original_mach_make_memory_entry_64(task,size,offset,permission,handle,parent);
    if(result==K_NOT_SUPPORTED&&share_eligible){
        uint64_t requested=0;uint32_t initial=0;
        if(!copy_memory(&requested,(uintptr_t)size,sizeof(requested),0)||
           !copy_memory(&initial,(uintptr_t)handle,sizeof(initial),0)||
           !copy_memory(&requested,(uintptr_t)size,sizeof(requested),1)||
           !copy_memory(&initial,(uintptr_t)handle,sizeof(initial),1))result=K_INVALID_ADDRESS;
        else if(requested&&requested<=SHARE_LIMIT&&offset<=UINT64_MAX-requested-(PAGE-1)){
            uint64_t base=offset&~(uint64_t)(PAGE-1);
            uint64_t extent=((offset+requested+PAGE-1)&~(uint64_t)(PAGE-1))-base;
            long keep_fd=-1;
            result=share_convert(base,extent,&keep_fd);
            if(!result){
                if(keep_fd>=0)xsim_register_backing_fd((int)keep_fd,base,extent);
                result=xsim_original_mach_make_memory_entry_64(task,size,offset,permission,handle,parent);
            }
            if(keep_fd>=0)__linux_syscall(SYS_CLOSE,keep_fd,0,0,0,0,0);
        }
    }
    unlock(token);return result;
}
static int page_range_exact(uint64_t address,uint64_t size,uint64_t *base_out,uint64_t *rounded_out)
{
    if(!size||size>UINT64_MAX-(PAGE-1)||address>UINT64_MAX-size-(PAGE-1))return 0;
    uint64_t base=address&~(uint64_t)(PAGE-1);
    uint64_t end=(address+size+PAGE-1)&~(uint64_t)(PAGE-1);
    *base_out=base;
    *rounded_out=end-base;
    return 1;
}
static int find_exact_object(uint64_t base,uint64_t rounded)
{
    for(int i=0;i<max_used_slot;i++){
        if(objects[i].size==rounded&&objects[i].address==base)return i;
    }
    return -1;
}
static void update_exact_current(uint64_t address,uint64_t size,int protection)
{
    uint64_t base=0,rounded=0;
    if((protection&~7)||!page_range_exact(address,size,&base,&rounded))return;
    int idx=find_exact_object(base,rounded);
    if(idx>=0)objects[idx].current=protection;
}
static int exceeds_maximum(uint64_t address,uint64_t size,int protection)
{
    if(size>UINT64_MAX-address)return 1;
    for(int i=0;i<max_used_slot;i++)if(objects[i].size&&overlaps(address,size,&objects[i])&&
        (protection&~objects[i].maximum))return 1;
    return 0;
}
long xsim_sys_mprotect(void *address,size_t size,int protection)
{
    struct lock_token token=lock();
    if(exceeds_maximum((uintptr_t)address,size,protection)){unlock(token);return -13;}
    extern long xsim_signing_prepare_write(uint64_t,uint64_t) __attribute__((weak));
    if((protection&2)&&xsim_signing_prepare_write){
        long error=xsim_signing_prepare_write((uintptr_t)address,size);
        if(error){unlock(token);return error;}
    }
    long result=xsim_original_sys_mprotect(address,size,protection);
    if(!result)update_exact_current((uintptr_t)address,size,protection);
    unlock(token);return result;
}
int xsim_mach_vm_protect(uint32_t task,uint64_t address,uint64_t size,int maximum,int protection)
{
    if(task!=mach_task_self_)return K_NOT_SUPPORTED;
    struct lock_token token=lock();
    if(maximum){
        uint64_t base=0,rounded=0;
        if((protection&~7)||!page_range_exact(address,size,&base,&rounded)){
            unlock(token);return K_INVALID_ARGUMENT;
        }
        int idx=find_exact_object(base,rounded);
        if(idx<0){unlock(token);return K_NOT_SUPPORTED;}
        if(protection&~objects[idx].maximum){unlock(token);return K_PROTECTION_FAILURE;}
        int new_cur=objects[idx].current&protection;
        extern long xsim_signing_prepare_write(uint64_t,uint64_t) __attribute__((weak));
        if((new_cur&2)&&xsim_signing_prepare_write&&xsim_signing_prepare_write(base,rounded)){
            unlock(token);return K_NOT_SUPPORTED;
        }
        if(__linux_syscall(SYS_MPROTECT,(long)base,(long)rounded,(long)new_cur,0,0,0)){
            unlock(token);return K_INVALID_ADDRESS;
        }
        objects[idx].maximum=protection;
        objects[idx].current=new_cur;
        unlock(token);return 0;
    }
    if(exceeds_maximum(address,size,protection)){unlock(token);return K_PROTECTION_FAILURE;}
    extern long xsim_signing_prepare_write(uint64_t,uint64_t) __attribute__((weak));
    if((protection&2)&&xsim_signing_prepare_write&&xsim_signing_prepare_write(address,size)){
        unlock(token);return K_NOT_SUPPORTED;
    }
    int result=xsim_original_mach_vm_protect(task,address,size,maximum,protection);
    if(!result)update_exact_current(address,size,protection);
    unlock(token);return result;
}
int xsim_mach_vm_deallocate(uint32_t task,uint64_t address,uint64_t size)
{
    int (*call)(uint32_t,uint64_t,uint64_t)=xsim_original_mach_vm_deallocate;
    if(task!=mach_task_self_)return call(task,address,size);
    if(size&&size<=UINT64_MAX-(PAGE-1)&&address<=UINT64_MAX-size-(PAGE-1)){
        uint64_t end=(address+size+PAGE-1)&~(uint64_t)(PAGE-1);
        address&=~(uint64_t)(PAGE-1);size=end-address;
    }
    if(xsim_try_release_consumer_arena_addr(address,size))return 0;
    struct lock_token token=lock();
    int any_overlap=0,all_fixed_anon=1;
    if(size&&address<=UINT64_MAX-size){
        for(int i=0;i<max_used_slot;i++)if(overlaps(address,size,&objects[i])){
            any_overlap=1;
            if(!objects[i].fixed_anon||objects[i].named||objects[i].converted){all_fixed_anon=0;break;}
        }
    }
    if(any_overlap&&all_fixed_anon){
        uint64_t end=address+size;
        int splits_needed=0,used_slots=0;
        for(int i=0;i<max_used_slot;i++){
            if(objects[i].size&&overlaps(address,size,&objects[i])&&
               objects[i].address<address&&end<objects[i].address+objects[i].size)splits_needed++;
            if(objects[i].size||objects[i].named)used_slots++;
        }
        if(splits_needed>COUNT-used_slots){unlock(token);return K_RESOURCE_SHORTAGE;}
        int unmap_err=__linux_syscall(SYS_MUNMAP,(long)address,(long)size,0,0,0,0)?K_INVALID_ADDRESS:0;
        if(unmap_err){unlock(token);return unmap_err;}
        int limit=max_used_slot;
        for(int i=0;i<limit;i++)if(objects[i].size&&overlaps(address,size,&objects[i])){
            uint64_t oa=objects[i].address,oend=oa+objects[i].size;
            if(address<=oa&&oend<=end){
                obj_clear(i);
            }else if(oa<address&&oend<=end){
                objects[i].size=address-oa;
            }else if(address<=oa&&end<oend){
                objects[i].address=end;
                objects[i].size=oend-end;
            }else{
                struct object suffix={end,oend-end,objects[i].pid,0,objects[i].maximum,0,0,objects[i].current,1};
                objects[i].size=address-oa;
                int s=obj_alloc_slot();
                if(s>=0)obj_set(s,suffix);
            }
        }
        unlock(token);return 0;
    }
    for(int i=0;i<max_used_slot;i++)if(overlaps(address,size,&objects[i])){
        if(objects[i].converted){
            if(address>objects[i].address||address+size<objects[i].address+objects[i].size){unlock(token);return K_NOT_SUPPORTED;}
            for(int j=0;j<max_used_slot;j++)if(objects[j].named&&overlaps(address,size,&objects[j])){unlock(token);return K_NOT_SUPPORTED;}
            int result=__linux_syscall(SYS_MUNMAP,(long)address,(long)size,0,0,0,0)?K_INVALID_ADDRESS:0;
            if(!result)forget(address,size);
            unlock(token);return result;
        }
        if(address!=objects[i].address||size>UINT64_MAX-(PAGE-1)||
           ((size+PAGE-1)&~(uint64_t)(PAGE-1))!=objects[i].size){unlock(token);return K_NOT_SUPPORTED;}
        int result;
        if(objects[i].named){
            if(xsim_unmap_named_guard_locked(address,objects[i].size)==0)result=0;
            else{
                uintptr_t entry=XSIM_VM_DEALLOCATE_ENTRY;
                int (*deallocate)(uint32_t,uint64_t,uint64_t)=(void *)entry;
                result=deallocate(task,address,objects[i].size);
            }
        }else result=__linux_syscall(11,(long)address,(long)objects[i].size,0,0,0,0)?K_INVALID_ADDRESS:0;
        if(!result)obj_clear(i);
        unlock(token);return result;
    }
    if(!size){unlock(token);return 0;}
    if(address>UINT64_MAX-size){unlock(token);return K_INVALID_ARGUMENT;}
    int result=__linux_syscall(SYS_MUNMAP,(long)address,(long)size,0,0,0,0)?K_INVALID_ADDRESS:0;
    unlock(token);return result;
}
static int partial_named_overlap(uint64_t address,uint64_t size)
{
    if(size>UINT64_MAX-address)return 1;
    for(int i=0;i<max_used_slot;i++)if((objects[i].named||objects[i].converted)&&overlaps(address,size,&objects[i])&&
        (address>objects[i].address||address+size<objects[i].address+objects[i].size))return 1;
    return 0;
}
long xsim_sys_munmap(void *address,size_t size)
{
    if(xsim_try_release_consumer_arena_addr((uint64_t)(uintptr_t)address,(uint64_t)size))return 0;
    struct lock_token token=lock();
    if(partial_named_overlap((uintptr_t)address,size)){unlock(token);return -45;}
    for(int i=0;i<max_used_slot;i++)if(objects[i].named&&overlaps((uintptr_t)address,size,&objects[i])){
        uintptr_t entry=XSIM_VM_DEALLOCATE_ENTRY;
        int (*deallocate)(uint32_t,uint64_t,uint64_t)=(void *)entry;
        if(!((uintptr_t)address&(PAGE-1))&&size&&size<=UINT64_MAX-(PAGE-1)){
            uint64_t rounded=((uint64_t)size+PAGE-1)&~(uint64_t)(PAGE-1);
            if(xsim_unmap_named_guard_locked((uint64_t)(uintptr_t)address,rounded)==0){
                forget((uintptr_t)address,rounded);
                unlock(token);return 0;
            }
        }
        int result=deallocate(mach_task_self_,(uintptr_t)address,size);
        if(!result)forget((uintptr_t)address,size);
        unlock(token);return result?-45:0;
    }
    long result=xsim_original_sys_munmap(address,size);
    if(!result&&size)forget((uintptr_t)address,size);
    unlock(token);return result;
}
long xsim_sys_mmap(void *address,size_t size,int protection,int flags,int fd,int64_t offset)
{
    struct lock_token token=lock();
    if(flags&0x10)for(int i=0;i<max_used_slot;i++)if((objects[i].named||objects[i].converted)&&overlaps((uintptr_t)address,size,&objects[i])){unlock(token);return -45;}
    /* XNU bsd/kern/kern_mman.c:485-531 & vm_statistics.h:278-295: MAP_ANON
     * accepts VM_FLAGS_{ALIAS_MASK,SUPERPAGE_MASK,PURGABLE,4GB_CHUNK}
     * (0xFF070006) in fd and ignores offset. Back every MAP_SHARED|MAP_ANON
     * mapping with a memfd instead of Linux's fd-less /dev/zero (deleted). */
    if((flags&0x1003)==0x1001&&(fd==-1||((uint32_t)fd&~0xFF070006U)==0)&&
       size&&size<=(size_t)(INT64_MAX-PAGE)&&
       (protection&~7)==0&&mach_task_self_&&(!(flags&0x10)||!((uintptr_t)address&(PAGE-1)))){
        uint64_t rounded=((uint64_t)size+PAGE-1)&~(uint64_t)(PAGE-1);
        long mfd=__linux_syscall(SYS_MEMFD_CREATE,(long)"xsim-anon-shared",MFD_CLOEXEC,0,0,0,0);
        if(mfd>=0){
            if(!__linux_syscall(SYS_FTRUNCATE,mfd,(long)rounded,0,0,0,0)){
                int lflags=MAP_SHARED|((flags&0x10)?MAP_FIXED:0);
                long mapped=__linux_syscall(SYS_MMAP,(long)(uintptr_t)address,(long)rounded,protection&7,lflags,mfd,0);
                if(!(mapped<0&&mapped>=-4095)){
                    xsim_maybe_register_shared_backing(mach_task_self_,(uint64_t)mapped,rounded,protection&7,(int)mfd);
                    __linux_syscall(SYS_CLOSE,mfd,0,0,0,0,0);
                    forget((uintptr_t)mapped,rounded);
                    unlock(token);return mapped;
                }
            }
            __linux_syscall(SYS_CLOSE,mfd,0,0,0,0,0);
        }
    }
    long result=xsim_original_sys_mmap(address,size,protection,flags,fd,offset);
    /* In particular, a successful MAP_FIXED replacement is a new object.
     * Failed replacements retain the existing mapping and its state record.
     */
    if(result>=0&&size)forget((uintptr_t)result,size);
    if(result>0&&!(result<0&&result>=-4095)&&
       (flags&0x1003)==0x0001&&fd>=0&&size&&
       size<=(size_t)(INT64_MAX-PAGE)&&(protection&1)&&mach_task_self_){
        uint64_t st[18]={0},fs[16]={0};
        long fstat_rc=__linux_syscall(SYS_FSTAT,(long)fd,(long)st,0,0,0,0);
        int need_reg=(fstat_rc!=0||st[2]==0);
        if(!need_reg){
            long fstatfs_rc=__linux_syscall(SYS_FSTATFS,(long)fd,(long)fs,0,0,0,0);
            if(fstatfs_rc!=0||fs[0]==0x01021994ULL)need_reg=1;
        }
        if(need_reg){
            uint64_t rounded=((uint64_t)size+PAGE-1)&~(uint64_t)(PAGE-1);
            xsim_maybe_register_shared_backing(mach_task_self_,(uint64_t)result,rounded,protection&7,fd);
        }
    }
    unlock(token);return result;
}
long xsim_sys_fork(void)
{
    /* This is the actual checked fork entry, also used by vfork and spawn.
     * Fork cannot snapshot the interval between mmap and MADV_DONTFORK.
     * Child-side helpers may reacquire the copied lock using the new PID.
     */
#ifdef XSIM_SANDBOX_BACKEND
    struct xsim_sandbox_fork origin;
    xsim_sandbox_fork_prepare(&origin);
#endif
    struct lock_token token=lock();
    int snapshot_count=0;
    long prepared=share_snapshots_prepare(fork_snapshots,&snapshot_count);
    if(prepared){unlock(token);return prepared;}
#ifdef XSIM_SANDBOX_BACKEND
    xsim_sandbox_fork_arm(&origin);
#endif
    long result=xsim_original_sys_fork();
    share_snapshots_finish(fork_snapshots,snapshot_count,result==0);
#ifdef XSIM_SANDBOX_BACKEND
    xsim_sandbox_fork_after(&origin,result);
#endif
    unlock(token);
#ifdef XSIM_SANDBOX_BACKEND
    xsim_sandbox_fork_finish(&origin,result);
    token=lock();xsim_sandbox_fork_retire(&origin);unlock(token);
#endif
    return result;
}
int xsim_mach_vm_purgable_control(uint32_t task,uint64_t address,int control,int *state)
{
    /* No unsupported operation reaches the legacy aborting server stub. */
    if(task!=mach_task_self_||control!=1)return K_NOT_SUPPORTED;
    struct lock_token token=lock();int found=0;
    for(int i=0;i<max_used_slot;i++)if(objects[i].purgeable&&objects[i].size&&
        objects[i].address<=address&&address<objects[i].address+objects[i].size){found=1;break;}
    if(!found){unlock(token);return K_NOT_SUPPORTED;}
    int actual=0;
    int result=copy_memory(&actual,(uintptr_t)state,sizeof(actual),1)?0:K_INVALID_ADDRESS;
    unlock(token);return result;
}
