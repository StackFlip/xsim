/* Minimal com.apple.metal.simulator Mach XPC handshake & trace service.
 * Registers via Darling's host bootstrap context, answers messageType = 0
 * handshakes truthfully (without faking GPU execution), and logs/dumps any
 * subsequent serialized commands, functionIR blobs, segments, or shmem. */
#include "xpc_abi.h"
#include "bootstrap_legacy.h"
#include "iosurface_cpu.h"
#include "metal_vulkan_ipc.h"
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

extern const unsigned char _xpc_type_array, _xpc_type_bool, _xpc_type_data,
    _xpc_type_error, _xpc_type_int64, _xpc_type_mach_send, _xpc_type_shmem,
    _xpc_type_string, _xpc_type_uint64;
extern const char *xpc_dictionary_get_string(xpc_object_t, const char *);
extern int64_t xpc_dictionary_get_int64(xpc_object_t, const char *);
extern bool xpc_dictionary_apply(xpc_object_t, bool (^)(const char *, xpc_object_t));
extern size_t xpc_array_get_count(xpc_object_t);
extern xpc_object_t xpc_array_get_value(xpc_object_t, size_t);
extern const void *xpc_array_get_data(xpc_object_t, size_t, size_t *);
extern const void *xpc_data_get_bytes_ptr(xpc_object_t);
extern size_t xpc_data_get_length(xpc_object_t);
extern uint64_t xpc_uint64_get_value(xpc_object_t);
extern int64_t xpc_int64_get_value(xpc_object_t);
extern bool xpc_bool_get_value(xpc_object_t);
extern const char *xpc_string_get_string_ptr(xpc_object_t);
extern int xpc_connection_get_pid(xpc_connection_t);
extern size_t xpc_shmem_get_length(xpc_object_t);
extern uint32_t _xpc_shmem_get_mach_port(xpc_object_t);

extern uint32_t bootstrap_port, mach_task_self_;
extern int bootstrap_register(uint32_t, const char *, uint32_t);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_port_allocate(uint32_t, uint32_t, uint32_t *);
extern int mach_port_insert_right(uint32_t, uint32_t, uint32_t, uint32_t);
extern int mach_port_mod_refs(uint32_t, uint32_t, uint32_t, int);
extern int mach_port_request_notification(uint32_t, uint32_t, int, uint32_t, uint32_t, uint32_t, uint32_t *);
extern int mach_msg(void *, int, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern const unsigned char _dispatch_source_type_mach_recv;
extern void *dispatch_source_create(const void *, uintptr_t, uintptr_t, dispatch_queue_t);
extern void dispatch_source_set_event_handler_f(void *, void (*)(void *));
extern void dispatch_source_set_cancel_handler_f(void *, void (*)(void *));
extern void dispatch_source_cancel(void *);
extern void dispatch_set_context(void *, void *);
extern void dispatch_resume(void *);
#define DARWIN_PORT_RIGHT_RECEIVE 1u
#define DARWIN_MSG_MAKE_SEND 20u
#define DARWIN_MSG_MAKE_SEND_ONCE 21u
#define DARWIN_NOTIFY_NO_SENDERS 70
#define DARWIN_RCV_MSG_NOW 0x102 /* MACH_RCV_MSG | MACH_RCV_TIMEOUT */
extern const void *IOSurfaceLookupFromMachPort(uint32_t);
extern unsigned long IOSurfaceGetWidth(const void *);
extern unsigned long IOSurfaceGetHeight(const void *);
extern unsigned long IOSurfaceGetBytesPerRow(const void *);
extern unsigned long IOSurfaceGetBytesPerElement(const void *);
extern unsigned long IOSurfaceGetAllocSize(const void *);
extern unsigned long IOSurfaceGetPlaneCount(const void *);
extern uint32_t IOSurfaceGetPixelFormat(const void *);
extern uint32_t IOSurfaceGetID(const void *);
extern uint32_t IOSurfaceGetSeed(const void *);
extern void *IOSurfaceGetBaseAddress(const void *);
extern int IOSurfaceLock(const void *, uint32_t, uint32_t *);
extern int IOSurfaceUnlock(const void *, uint32_t, uint32_t *);
extern void CFRelease(const void *);
extern int shm_open(const char *, int, unsigned);
extern void *malloc(size_t);
extern void *calloc(size_t, size_t);
extern void *realloc(void *, size_t);
extern void free(void *);
extern void *memcpy(void *, const void *, size_t);
extern void *memset(void *, int, size_t);
extern size_t strlen(const char *);
extern int printf(const char *, ...), fflush(void *);
extern int setvbuf(void *, char *, int, size_t);
extern void *__stdoutp;
extern const char *getenv(const char *);
extern int snprintf(char *, size_t, const char *, ...);
extern int strcmp(const char *, const char *);
extern unsigned long long strtoull(const char *, char **, int);
extern int getpid(void);
extern unsigned getuid(void), geteuid(void);
extern int mkdir(const char *, uint16_t);
extern int open(const char *, int, ...);
extern long read(int, void *, size_t);
extern long write(int, const void *, size_t);
extern int close(int);
extern int munmap(void *, size_t);
extern int socket(int, int, int);
extern int connect(int, const void *, unsigned);
extern int setsockopt(int, int, int, const void *, unsigned);
extern long sendmsg(int, const void *, int);
extern uint64_t mach_absolute_time(void);
extern int clock_gettime(int, void *);
extern int *__error(void);
extern void os_unfair_lock_lock(uint32_t *);
extern void os_unfair_lock_unlock(uint32_t *);
extern xpc_object_t xpc_retain(xpc_object_t);
extern void dispatch_async_f(dispatch_queue_t, void *, void (*)(void *));
extern void dispatch_sync_f(dispatch_queue_t, void *, void (*)(void *));
extern void *dispatch_group_create(void);
extern void dispatch_group_enter(void *);
extern void dispatch_group_leave(void *);
extern long dispatch_group_wait(void *, uint64_t);
extern void *dispatch_semaphore_create(long);
extern long dispatch_semaphore_signal(void *);
extern long dispatch_semaphore_wait(void *, uint64_t);
extern uint64_t dispatch_time(uint64_t, int64_t);
extern void dispatch_release(void *);
extern void *dlsym(void *, const char *);
#define DARWIN_RTLD_DEFAULT ((void *)(intptr_t)-2)

#define XSIM_DARWIN_CLOCK_REALTIME  0

struct xsim_timespec {
    long tv_sec;
    long tv_nsec;
};

#define DARWIN_O_RDONLY     0x0000
#define DARWIN_O_RDWR       0x0002
#define DARWIN_O_WRONLY     0x0001
#define DARWIN_O_CREAT      0x0200
#define DARWIN_O_TRUNC      0x0400
#define DARWIN_EINTR        4
#define DARWIN_EEXIST       17
#define DARWIN_AF_UNIX      1
#define DARWIN_SOCK_STREAM  1
#define DARWIN_SOL_SOCKET   0xffff
#define DARWIN_SO_NOSIGPIPE 0x1022
#define DARWIN_SCM_RIGHTS   1

struct xsim_iovec {
    void *iov_base;
    size_t iov_len;
};
extern long writev(int, const struct xsim_iovec *, int);

struct xsim_msghdr {
    void *msg_name;
    unsigned msg_namelen;
    struct xsim_iovec *msg_iov;
    int msg_iovlen;
    void *msg_control;
    unsigned msg_controllen;
    int msg_flags;
};

typedef char xsim_msghdr_size_check[sizeof(struct xsim_msghdr) == 48 ? 1 : -1];

#define MAX_TRACKED_PROCESSES 64
#define MAX_TRACKED_BUFFERS 2048
#define MAX_TRACKED_IOSURFACE_TEXTURES 1024
#define MAX_CLIENT_LANES 64

struct Peer;

/* Each serial worker owns one reusable transport. All PIDs share this fixed
 * pool, while completion fences belong to the submitting PID. */
#define COMPILE_WORKERS 4u
static struct CompileWorker {
    dispatch_queue_t queue;
    int fd;
} compile_workers[COMPILE_WORKERS];
static unsigned next_compile_worker;

struct ClientLane {
    int active;
    int client_pid;
    uint32_t ref_count;
    dispatch_queue_t queue;
    int vulkan_fd;
    void *compile_group;
    unsigned compile_batch;
    uint64_t compile_type;
    unsigned char *readback_scratch;
    size_t readback_scratch_cap;
    unsigned char *pack_scratch;
    size_t pack_scratch_cap;
    dispatch_queue_t writeback_queue;
    int writeback_vulkan_fd;
    unsigned char *writeback_scratch;
    size_t writeback_scratch_cap;
    uint32_t pending_writebacks;
    uint32_t pending_lane_jobs;
    uint32_t wb_refs_lock;
    uint32_t pending_wb_refs[64];
    uint32_t pending_wb_ref_count;
    int pending_wb_refs_overflow;
};

#define MAX_LANE_SCRATCH_CACHE (32u * 1024u * 1024u)

struct ProcessPeers {
    uint64_t process_ref;
    uint32_t active_peers;
    struct Peer *main_peer;
    int listens_to_events;
};

struct TrackedBuffer {
    uint64_t process_ref;
    uint32_t buffer_ref;
    void *addr;
    size_t mapped_len;
    size_t logical_len;
    uint64_t last_hash_lo;
    uint64_t last_hash_hi;
    uint64_t last_synced_len;
    int has_synced;
    int active;
};

struct TrackedIosurfaceTexture {
    uint64_t process_ref;
    uint32_t texture_ref;
    uint32_t iosurface_id;
    const void *surface;
    unsigned long width;
    unsigned long height;
    unsigned long bytes_per_row;
    unsigned long bytes_per_element;
    /* Start of the plane in the pixels, and the bytes from there to the end of the surface. */
    unsigned long plane_offset;
    unsigned long alloc_size;
    uint32_t pixel_format;
    uint32_t last_seed;
    int synced_once;
    int gpu_shared;
    int shm_fd;
    uint64_t shm_pixel_offset;
    uint64_t shm_mapping_bytes;
    int shm_open_tried;
    int active;
};

#define MAX_GPU_SURFACE_SEEDS 1024u

struct GpuSurfaceSeedEntry {
    uint32_t surf_id;
    uint32_t seed;
    int valid;
};

static struct GpuSurfaceSeedEntry g_gpu_surface_seeds[MAX_GPU_SURFACE_SEEDS];
static size_t g_gpu_surface_seed_cursor = 0;

struct Peer {
    uint64_t id;
    xpc_connection_t connection;
    uint64_t process_ref;
    uint64_t connection_type;
    int client_pid;
    int peer_counted;
    int *compile_fd;
    struct ClientLane *lane;
};

static const char *cfg_service = "com.apple.metal.simulator";
static const char *cfg_dump_dir = 0;
static const char *cfg_vulkan_socket = 0;
/* From version 4 on the driver asks for the limits of threadgroups, from 5 on for the values and handles of events. */
static uint64_t cfg_version = 5;
static uint64_t cfg_feature_profile = 0;
static int g_fast_mode = 0;
static int g_frame_trace = 0;
static char g_fast_stdout_buf[16384];
static unsigned g_map_file_err_logs = 0;
static unsigned g_refs_fallback_logs = 0;
static int vulkan_fd = -1;
static uint32_t g_metal_lock = 0;
static uint32_t g_fallback_rpc_lock = 0;
static struct ClientLane g_client_lanes[MAX_CLIENT_LANES];

static uint64_t xsim_now_wall_us(void)
{
    struct xsim_timespec ts = {0, 0};
    if (clock_gettime(XSIM_DARWIN_CLOCK_REALTIME, &ts) != 0) {
        return 0;
    }
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)(ts.tv_nsec / 1000L);
}

static uint64_t xsim_now_mono_us(void)
{
    return mach_absolute_time() / 1000ULL;
}

static inline uint64_t xsim_us_diff(uint64_t start, uint64_t end)
{
    return end >= start ? (end - start) : 0ULL;
}

static inline void maybe_flush(void)
{
    if (!g_fast_mode) fflush(0);
}
static uint64_t next_peer_id = 0;
static uint64_t next_process_ref = 0;
static uint64_t next_message_seq = 0;
static unsigned sync_in_dumps_written = 0;
static unsigned sync_in_logs_written = 0;
static unsigned getbytes_dumps_written = 0;
static unsigned iosurface_wb_dumps_written = 0;
static struct ProcessPeers tracked_processes[MAX_TRACKED_PROCESSES];
static struct TrackedBuffer tracked_buffers[MAX_TRACKED_BUFFERS];
static size_t g_max_tracked_buf_slot = 0;
static size_t g_active_tracked_buf_count = 0;
static struct TrackedIosurfaceTexture tracked_iosurface_textures[MAX_TRACKED_IOSURFACE_TEXTURES];
static size_t g_max_iosurface_slot = 0;

static inline uint16_t read_u16_le(const unsigned char *p)
{
    uint16_t v = 0;
    memcpy(&v, p, sizeof(v));
    return v;
}

static inline uint32_t read_u32_le(const unsigned char *p)
{
    uint32_t v = 0;
    memcpy(&v, p, sizeof(v));
    return v;
}

static inline uint64_t read_u64_le(const unsigned char *p)
{
    uint64_t v = 0;
    memcpy(&v, p, sizeof(v));
    return v;
}

static int parse_u64(const char *arg, uint64_t *out)
{
    if (!arg || !arg[0]) return -1;
    char *end = 0;
    *__error() = 0;
    unsigned long long val = strtoull(arg, &end, 0);
    if (*__error() || !end || *end) return -1;
    *out = (uint64_t)val;
    return 0;
}

static void print_hex_prefix(const char *label, const unsigned char *bytes, size_t len, size_t max_bytes)
{
    size_t n = len < max_bytes ? len : max_bytes;
    printf(" %s=", label);
    for (size_t i = 0; i < n; ++i) printf("%02x", bytes[i]);
    if (len > n) printf("...");
}

static size_t count_nonzero_bytes(const unsigned char *buf, size_t len, size_t *out_first_nz)
{
    size_t nz = 0;
    size_t first = len;
    if (buf) {
        for (size_t i = 0; i < len; ++i) {
            if (buf[i] != 0) {
                if (first == len) first = i;
                nz++;
            }
        }
    }
    if (out_first_nz) *out_first_nz = first;
    return nz;
}

static int has_any_nonzero_byte(const unsigned char *buf, size_t len)
{
    if (!buf || len == 0) return 0;
    size_t i = 0;
    while (i < len && (((uintptr_t)(buf + i)) & (sizeof(uint64_t) - 1u)) != 0u) {
        if (buf[i] != 0) return 1;
        ++i;
    }
    size_t aligned_end = i + ((len - i) & ~(sizeof(uint64_t) - 1u));
    for (; i < aligned_end; i += sizeof(uint64_t)) {
        uint64_t w = 0;
        memcpy(&w, buf + i, sizeof(w));
        if (w != 0) return 1;
    }
    while (i < len) {
        if (buf[i] != 0) return 1;
        ++i;
    }
    return 0;
}

static void sanitize_name(const char *src, char *dst, size_t cap)
{
    if (!cap) return;
    size_t i = 0;
    for (; src && src[i] && i + 1 < cap; ++i) {
        char c = src[i];
        int ok = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                 (c >= '0' && c <= '9') || c == '-' || c == '_';
        dst[i] = ok ? c : '_';
    }
    dst[i] = 0;
}

static int write_all_counted(int fd, const void *buf, size_t len,
                             size_t *out_written, int *out_errno)
{
    const unsigned char *p = buf;
    size_t off = 0;
    int err = 0;
    while (off < len) {
        long n = write(fd, p + off, len - off);
        if (n < 0) {
            if (*__error() == DARWIN_EINTR) continue;
            err = *__error();
            break;
        }
        if (n == 0) {
            err = 5;
            break;
        }
        off += (size_t)n;
    }
    if (out_written) *out_written = off;
    if (out_errno) *out_errno = err;
    return (off == len && err == 0) ? 0 : -1;
}

static int writev_all_iovecs(int fd, struct xsim_iovec *iovs, int iov_cnt, int *out_errno)
{
    int idx = 0;
    int err = 0;
    while (idx < iov_cnt) {
        if (iovs[idx].iov_len == 0) {
            idx++;
            continue;
        }
        int rem_cnt = iov_cnt - idx;
        long n = (rem_cnt == 1)
            ? write(fd, iovs[idx].iov_base, iovs[idx].iov_len)
            : writev(fd, &iovs[idx], rem_cnt);
        if (n < 0) {
            if (*__error() == DARWIN_EINTR) continue;
            err = *__error();
            break;
        }
        if (n == 0) {
            err = 5;
            break;
        }
        size_t adv = (size_t)n;
        while (idx < iov_cnt && adv > 0) {
            if (adv >= iovs[idx].iov_len) {
                adv -= iovs[idx].iov_len;
                idx++;
            } else {
                iovs[idx].iov_base = (void *)((const unsigned char *)iovs[idx].iov_base + adv);
                iovs[idx].iov_len -= adv;
                adv = 0;
            }
        }
    }
    if (out_errno) *out_errno = err;
    return (idx >= iov_cnt && err == 0) ? 0 : -1;
}

static int read_all(int fd, void *buf, size_t len, int *out_errno)
{
    unsigned char *p = buf;
    size_t off = 0;
    int err = 0;
    while (off < len) {
        long n = read(fd, p + off, len - off);
        if (n < 0) {
            if (*__error() == DARWIN_EINTR) continue;
            err = *__error();
            break;
        }
        if (n == 0) {
            err = 54;
            break;
        }
        off += (size_t)n;
    }
    if (out_errno) *out_errno = err;
    return (off == len && err == 0) ? 0 : -1;
}

static int g_map_files_eperm = 0;

static int open_map_file_fd(uint64_t seq, const void *addr, size_t len)
{
    if (__atomic_load_n(&g_map_files_eperm, __ATOMIC_RELAXED)) return -1;
    char path[256];
    uintptr_t start = (uintptr_t)addr;
    if (!addr || !len || len > (size_t)(~(uintptr_t)0) - start) {
        printf("metal-sim-server map_files seq=%llu path=<invalid> fd=-1 errno=22\n",
               (unsigned long long)seq);
        fflush(0);
        return -1;
    }
    uintptr_t end = start + len;
    int n = snprintf(path, sizeof(path),
                     "/Volumes/SystemRoot/proc/self/map_files/%llx-%llx",
                     (unsigned long long)start, (unsigned long long)end);
    if (n < 0 || (size_t)n >= sizeof(path)) {
        printf("metal-sim-server map_files seq=%llu path=<path_too_long> fd=-1 errno=63\n",
               (unsigned long long)seq);
        fflush(0);
        return -1;
    }
    *__error() = 0;
    int fd = open(path, DARWIN_O_RDWR);
    int err = (fd < 0) ? *__error() : 0;
    int is_eperm = __atomic_load_n(&g_map_files_eperm, __ATOMIC_RELAXED);
    if (fd < 0 && err == 1) {
        __atomic_store_n(&g_map_files_eperm, 1, __ATOMIC_RELAXED);
        is_eperm = 1;
    }
    int should_log = !g_fast_mode ||
                     (fd < 0 && __atomic_load_n(&g_map_file_err_logs, __ATOMIC_RELAXED) < 8u);
    if (should_log) {
        unsigned err_idx = 0;
        int suppress_notice = 0;
        if (g_fast_mode && fd < 0) {
            err_idx = __atomic_add_fetch(&g_map_file_err_logs, 1u, __ATOMIC_RELAXED);
            if (err_idx > 8u) should_log = 0;
            suppress_notice = (err_idx == 8u);
        }
        if (should_log) {
            printf("metal-sim-server map_files seq=%llu path=%s fd=%d errno=%d%s\n",
                   (unsigned long long)seq, path, fd, err,
                   is_eperm ? " (caching EPERM)" : "");
            if (suppress_notice) {
                printf("metal-sim-server map_files suppressing further fast-mode errors\n");
            }
            if (fd < 0) {
                fflush(0);
            } else {
                maybe_flush();
            }
        }
    }
    return fd;
}

static int vulkan_rpc_fd_2part(int fd, uint32_t op, uint64_t process_ref,
                               uint64_t arg0, uint64_t arg1, uint64_t arg2,
                               uint32_t flags, int send_fd,
                               const void *prefix_bytes, size_t prefix_len,
                               const void *inline_bytes, size_t inline_len,
                               struct XsimMvhResp *out_resp,
                               void *out_payload, size_t out_cap, size_t *out_payload_len)
{
    if (out_resp) memset(out_resp, 0, sizeof(*out_resp));
    if (out_payload_len) *out_payload_len = 0;
    if (fd < 0 || !out_resp ||
        prefix_len > XSIM_MVH_MAX_INLINE_BYTES ||
        inline_len > XSIM_MVH_MAX_INLINE_BYTES - prefix_len ||
        (prefix_len > 0 && !prefix_bytes) ||
        (inline_len > 0 && !inline_bytes)) {
        return -1;
    }

    size_t total_inline = prefix_len + inline_len;
    struct XsimMvhReq req;
    memset(&req, 0, sizeof(req));
    req.magic = XSIM_MVH_MAGIC;
    req.op = op;
    req.process_ref = process_ref;
    req.arg0 = arg0;
    req.arg1 = arg1;
    req.arg2 = arg2;
    req.flags = flags;
    req.payload_len = (uint32_t)total_inline;

    struct xsim_iovec iovs[3];
    int iov_cnt = 0;
    iovs[iov_cnt].iov_base = &req;
    iovs[iov_cnt].iov_len = sizeof(req);
    iov_cnt++;
    if (prefix_len > 0) {
        iovs[iov_cnt].iov_base = (void *)prefix_bytes;
        iovs[iov_cnt].iov_len = prefix_len;
        iov_cnt++;
    }
    if (inline_len > 0) {
        iovs[iov_cnt].iov_base = (void *)inline_bytes;
        iovs[iov_cnt].iov_len = inline_len;
        iov_cnt++;
    }
    size_t total_send = sizeof(req) + total_inline;

    int err = 0;
    if (send_fd >= 0) {
        struct {
            unsigned len;
            int level;
            int type;
            int fd;
        } cmsg = { 16u, DARWIN_SOL_SOCKET, DARWIN_SCM_RIGHTS, send_fd };
        struct xsim_msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov = iovs;
        msg.msg_iovlen = iov_cnt;
        msg.msg_control = &cmsg;
        msg.msg_controllen = (unsigned)sizeof(cmsg);

        long sent = -1;
        for (;;) {
            *__error() = 0;
            sent = sendmsg(fd, &msg, 0);
            if (sent < 0 && *__error() == DARWIN_EINTR) continue;
            break;
        }
        if (sent <= 0 || (size_t)sent > total_send) {
            printf("metal-sim-server vulkan_sendmsg_failed op=%u fd=%d sent=%ld errno=%d\n",
                   (unsigned)op, send_fd, sent, *__error());
            fflush(0);
            return -1;
        }
        size_t adv = (size_t)sent;
        int rem_idx = 0;
        while (rem_idx < iov_cnt && adv > 0) {
            if (adv >= iovs[rem_idx].iov_len) {
                adv -= iovs[rem_idx].iov_len;
                rem_idx++;
            } else {
                iovs[rem_idx].iov_base = (void *)((const unsigned char *)iovs[rem_idx].iov_base + adv);
                iovs[rem_idx].iov_len -= adv;
                adv = 0;
            }
        }
        if (rem_idx < iov_cnt &&
            writev_all_iovecs(fd, &iovs[rem_idx], iov_cnt - rem_idx, &err) != 0) {
            printf("metal-sim-server vulkan_write_rem_failed op=%u errno=%d\n",
                   (unsigned)op, err);
            fflush(0);
            return -1;
        }
    } else if (writev_all_iovecs(fd, iovs, iov_cnt, &err) != 0) {
        printf("metal-sim-server vulkan_writev_req_failed op=%u errno=%d\n",
               (unsigned)op, err);
        fflush(0);
        return -1;
    }

    struct XsimMvhResp resp;
    memset(&resp, 0, sizeof(resp));
    if (read_all(fd, &resp, sizeof(resp), &err) != 0) {
        printf("metal-sim-server vulkan_read_resp_failed op=%u errno=%d\n",
               (unsigned)op, err);
        fflush(0);
        return -1;
    }
    if (resp.magic != XSIM_MVH_MAGIC) {
        printf("metal-sim-server vulkan_bad_magic op=%u magic=0x%x\n",
               (unsigned)op, (unsigned)resp.magic);
        fflush(0);
        return -1;
    }
    if (resp.payload_len > XSIM_MVH_MAX_RESP_PAYLOAD) {
        printf("metal-sim-server vulkan_resp_oversized op=%u payload_len=%u\n",
               (unsigned)op, (unsigned)resp.payload_len);
        fflush(0);
        return -1;
    }

    size_t total_payload = resp.payload_len;
    size_t keep = (out_payload && out_cap > 0)
        ? (total_payload < out_cap ? total_payload : out_cap)
        : 0;
    if (keep > 0 && read_all(fd, out_payload, keep, &err) != 0) {
        printf("metal-sim-server vulkan_read_payload_failed op=%u len=%zu errno=%d\n",
               (unsigned)op, keep, err);
        fflush(0);
        return -1;
    }
    size_t rem = total_payload - keep;
    while (rem > 0) {
        unsigned char scratch[256];
        size_t chunk = rem < sizeof(scratch) ? rem : sizeof(scratch);
        if (read_all(fd, scratch, chunk, &err) != 0) {
            printf("metal-sim-server vulkan_drain_payload_failed op=%u rem=%zu errno=%d\n",
                   (unsigned)op, rem, err);
            fflush(0);
            return -1;
        }
        rem -= chunk;
    }

    if (out_payload_len) *out_payload_len = keep;
    *out_resp = resp;
    return 0;
}

static int vulkan_rpc_fd(int fd, uint32_t op, uint64_t process_ref,
                         uint64_t arg0, uint64_t arg1, uint64_t arg2,
                         uint32_t flags, int send_fd,
                         const void *inline_bytes, size_t inline_len,
                         struct XsimMvhResp *out_resp,
                         void *out_payload, size_t out_cap, size_t *out_payload_len)
{
    return vulkan_rpc_fd_2part(fd, op, process_ref, arg0, arg1, arg2, flags, send_fd,
                               0, 0, inline_bytes, inline_len,
                               out_resp, out_payload, out_cap, out_payload_len);
}

static int vulkan_rpc(uint32_t op, uint64_t process_ref,
                      uint64_t arg0, uint64_t arg1, uint64_t arg2,
                      uint32_t flags, int send_fd,
                      const void *inline_bytes, size_t inline_len,
                      struct XsimMvhResp *out_resp,
                      void *out_payload, size_t out_cap, size_t *out_payload_len)
{
    os_unfair_lock_lock(&g_fallback_rpc_lock);
    int rc = vulkan_rpc_fd(vulkan_fd, op, process_ref, arg0, arg1, arg2, flags, send_fd,
                           inline_bytes, inline_len, out_resp, out_payload, out_cap,
                           out_payload_len);
    os_unfair_lock_unlock(&g_fallback_rpc_lock);
    return rc;
}

static int connect_vulkan_fd_only(const char *sock_path)
{
    if (!sock_path || !sock_path[0]) {
        printf("metal-sim-server vulkan_connect_failed reason=empty_path\n");
        fflush(0);
        return -1;
    }
    size_t len = strlen(sock_path);
    struct {
        unsigned char sun_len;
        unsigned char sun_family;
        char sun_path[104];
    } addr;
    if (len >= sizeof(addr.sun_path)) {
        printf("metal-sim-server vulkan_connect_failed socket=%s reason=path_too_long len=%zu\n",
               sock_path, len);
        fflush(0);
        return -1;
    }

    *__error() = 0;
    int fd = socket(DARWIN_AF_UNIX, DARWIN_SOCK_STREAM, 0);
    if (fd < 0) {
        printf("metal-sim-server vulkan_socket_failed socket=%s errno=%d\n",
               sock_path, *__error());
        fflush(0);
        return -1;
    }

    int one = 1;
    if (setsockopt(fd, DARWIN_SOL_SOCKET, DARWIN_SO_NOSIGPIPE, &one, sizeof(one)) != 0) {
        printf("metal-sim-server vulkan_setsockopt_failed socket=%s errno=%d\n",
               sock_path, *__error());
        fflush(0);
        close(fd);
        return -1;
    }

    memset(&addr, 0, sizeof(addr));
    addr.sun_len = (unsigned char)(len + 3);
    addr.sun_family = DARWIN_AF_UNIX;
    memcpy(addr.sun_path, sock_path, len + 1);

    if (connect(fd, &addr, addr.sun_len) != 0) {
        printf("metal-sim-server vulkan_connect_failed socket=%s errno=%d\n",
               sock_path, *__error());
        fflush(0);
        close(fd);
        return -1;
    }

    return fd;
}

static int connect_vulkan_host(const char *sock_path)
{
    int fd = connect_vulkan_fd_only(sock_path);
    if (fd < 0) {
        return -1;
    }

    vulkan_fd = fd;
    struct XsimMvhResp resp;
    char err_buf[256];
    size_t err_len = 0;
    if (vulkan_rpc_fd(fd, XSIM_MVH_OP_PING, 0, 0, 0, 0, 0, -1, 0, 0,
                      &resp, err_buf, sizeof(err_buf) - 1, &err_len) != 0 ||
        resp.magic != XSIM_MVH_MAGIC || resp.status != 0) {
        err_buf[err_len] = 0;
        printf("metal-sim-server vulkan_ping_failed socket=%s magic=0x%x status=%u msg=%s\n",
               sock_path, (unsigned)resp.magic, (unsigned)resp.status,
               err_len ? err_buf : "<none>");
        fflush(0);
        close(fd);
        vulkan_fd = -1;
        return -1;
    }

    printf("metal-sim-server vulkan_connected socket=%s\n", sock_path);
    fflush(0);
    return 0;
}

static int vulkan_rpc_peer_2part(struct Peer *peer, uint32_t op, uint64_t process_ref,
                                 uint64_t arg0, uint64_t arg1, uint64_t arg2,
                                 uint32_t flags, int send_fd,
                                 const void *prefix_bytes, size_t prefix_len,
                                 const void *inline_bytes, size_t inline_len,
                                 struct XsimMvhResp *out_resp,
                                 void *out_payload, size_t out_cap, size_t *out_payload_len)
{
    int *fd = peer ? peer->compile_fd : 0;
    if (!fd && peer && peer->lane) fd = &peer->lane->vulkan_fd;
    if (fd && cfg_vulkan_socket) {
        if (*fd < 0) *fd = connect_vulkan_fd_only(cfg_vulkan_socket);
        if (*fd >= 0) {
            int rc = vulkan_rpc_fd_2part(*fd, op, process_ref,
                                         arg0, arg1, arg2, flags, send_fd,
                                         prefix_bytes, prefix_len,
                                         inline_bytes, inline_len,
                                         out_resp, out_payload, out_cap, out_payload_len);
            if (rc != 0) {
                close(*fd);
                *fd = -1;
            }
            return rc;
        }
    }
    if (prefix_len == 0) {
        return vulkan_rpc(op, process_ref, arg0, arg1, arg2, flags, send_fd,
                          inline_bytes, inline_len, out_resp, out_payload, out_cap, out_payload_len);
    }
    os_unfair_lock_lock(&g_fallback_rpc_lock);
    int rc = vulkan_rpc_fd_2part(vulkan_fd, op, process_ref, arg0, arg1, arg2, flags, send_fd,
                                 prefix_bytes, prefix_len, inline_bytes, inline_len,
                                 out_resp, out_payload, out_cap, out_payload_len);
    os_unfair_lock_unlock(&g_fallback_rpc_lock);
    return rc;
}

static int vulkan_rpc_peer(struct Peer *peer, uint32_t op, uint64_t process_ref,
                           uint64_t arg0, uint64_t arg1, uint64_t arg2,
                           uint32_t flags, int send_fd,
                           const void *inline_bytes, size_t inline_len,
                           struct XsimMvhResp *out_resp,
                           void *out_payload, size_t out_cap, size_t *out_payload_len)
{
    return vulkan_rpc_peer_2part(peer, op, process_ref, arg0, arg1, arg2, flags, send_fd,
                                 0, 0, inline_bytes, inline_len,
                                 out_resp, out_payload, out_cap, out_payload_len);
}

static int vulkan_rpc_wb(struct ClientLane *lane, uint32_t op, uint64_t process_ref,
                         uint64_t arg0, uint64_t arg1, uint64_t arg2,
                         uint32_t flags, int send_fd,
                         const void *inline_bytes, size_t inline_len,
                         struct XsimMvhResp *out_resp,
                         void *out_payload, size_t out_cap, size_t *out_payload_len)
{
    if (lane && cfg_vulkan_socket) {
        if (lane->writeback_vulkan_fd < 0) {
            lane->writeback_vulkan_fd = connect_vulkan_fd_only(cfg_vulkan_socket);
        }
        if (lane->writeback_vulkan_fd >= 0) {
            int rc = vulkan_rpc_fd(lane->writeback_vulkan_fd, op, process_ref,
                                   arg0, arg1, arg2, flags, send_fd,
                                   inline_bytes, inline_len,
                                   out_resp, out_payload, out_cap, out_payload_len);
            if (rc != 0) {
                close(lane->writeback_vulkan_fd);
                lane->writeback_vulkan_fd = -1;
            }
            return rc;
        }
    }
    return vulkan_rpc(op, process_ref, arg0, arg1, arg2, flags, send_fd,
                      inline_bytes, inline_len, out_resp, out_payload, out_cap, out_payload_len);
}

static void dump_blob(uint64_t seq, uint64_t msg_type, const char *tag,
                      const void *bytes, size_t len)
{
    const unsigned char *p = bytes;
    printf("metal-sim-server blob seq=%llu messageType=%llu tag=%s bytes=%zu",
           (unsigned long long)seq, (unsigned long long)msg_type, tag, len);
    if (p && len) print_hex_prefix("head", p, len, 32);
    if (!cfg_dump_dir) {
        printf("\n");
        maybe_flush();
        return;
    }
    char safe_tag[128];
    sanitize_name(tag, safe_tag, sizeof(safe_tag));
    char path[1024];
    int path_len = snprintf(path, sizeof(path), "%s/msg-%06llu-t%llu-%s.bin",
                            cfg_dump_dir, (unsigned long long)seq,
                            (unsigned long long)msg_type, safe_tag);
    if (path_len < 0 || (size_t)path_len >= sizeof(path)) {
        printf(" dump_error=path_too_long\n");
        fflush(0);
        return;
    }
    int fd = open(path, DARWIN_O_WRONLY | DARWIN_O_CREAT | DARWIN_O_TRUNC, 0644);
    if (fd < 0) {
        printf(" dump_error=open_errno_%d path=%s\n", *__error(), path);
        fflush(0);
        return;
    }
    size_t off = 0;
    int write_err = 0;
    write_all_counted(fd, p, len, &off, &write_err);
    close(fd);
    printf(" dump_path=%s written=%zu write_err=%d\n", path, off, write_err);
    maybe_flush();
}

static size_t map_and_dump_shmem(uint64_t seq, uint64_t msg_type, const char *key,
                                 xpc_object_t obj, void **out_addr)
{
    void *addr = 0;
    *__error() = 0;
    uint32_t port = _xpc_shmem_get_mach_port(obj);
    size_t declared_len = xpc_shmem_get_length(obj);
    size_t mapped = xpc_shmem_map(obj, &addr);
    int err = mapped ? 0 : *__error();
    if (!addr || !mapped) {
        printf("metal-sim-server shmem seq=%llu key=%s port=%u declared_len=%zu mapped_bytes=%zu addr=%p errno=%d\n",
               (unsigned long long)seq, key, port, declared_len, mapped, addr, err);
        fflush(0);
        *out_addr = 0;
        return 0;
    }
    if (!g_fast_mode) {
        printf("metal-sim-server shmem seq=%llu key=%s port=%u declared_len=%zu mapped_bytes=%zu addr=%p errno=%d",
               (unsigned long long)seq, key, port, declared_len, mapped, addr, err);
        print_hex_prefix("head", (const unsigned char *)addr, mapped, 32);
        printf("\n");
        maybe_flush();
    }
    if (cfg_dump_dir) {
        char tag[128];
        snprintf(tag, sizeof(tag), "shmem-%s", key);
        dump_blob(seq, msg_type, tag, addr, mapped < 65536u ? mapped : 65536u);
    }
    *out_addr = addr;
    return mapped;
}

static void inspect_shmem(uint64_t seq, uint64_t msg_type, const char *key, xpc_object_t obj)
{
    void *addr = 0;
    size_t mapped = map_and_dump_shmem(seq, msg_type, key, obj, &addr);
    if (addr && mapped) {
        munmap(addr, mapped);
    }
}

static void inspect_request_fields(uint64_t seq, uint64_t msg_type,
                                   xpc_object_t request, int skip_shmem)
{
    xpc_dictionary_apply(request, ^bool(const char *key, xpc_object_t val) {
        const void *type = xpc_get_type(val);
        if (type == &_xpc_type_uint64) {
            if (!g_fast_mode) {
                printf("metal-sim-server field seq=%llu key=%s type=uint64 val=%llu (0x%llx)\n",
                       (unsigned long long)seq, key,
                       (unsigned long long)xpc_uint64_get_value(val),
                       (unsigned long long)xpc_uint64_get_value(val));
            }
        } else if (type == &_xpc_type_int64) {
            if (!g_fast_mode) {
                printf("metal-sim-server field seq=%llu key=%s type=int64 val=%lld\n",
                       (unsigned long long)seq, key,
                       (long long)xpc_int64_get_value(val));
            }
        } else if (type == &_xpc_type_bool) {
            if (!g_fast_mode) {
                printf("metal-sim-server field seq=%llu key=%s type=bool val=%d\n",
                       (unsigned long long)seq, key, xpc_bool_get_value(val) ? 1 : 0);
            }
        } else if (type == &_xpc_type_string) {
            if (!g_fast_mode) {
                printf("metal-sim-server field seq=%llu key=%s type=string val=\"%s\"\n",
                       (unsigned long long)seq, key, xpc_string_get_string_ptr(val));
            }
        } else if (type == &_xpc_type_data) {
            size_t len = xpc_data_get_length(val);
            const void *ptr = xpc_data_get_bytes_ptr(val);
            if (!g_fast_mode) {
                printf("metal-sim-server field seq=%llu key=%s type=data len=%zu\n",
                       (unsigned long long)seq, key, len);
            }
            if (!g_fast_mode || cfg_dump_dir) {
                dump_blob(seq, msg_type, key, ptr, len);
            }
        } else if (type == &_xpc_type_array) {
            size_t count = xpc_array_get_count(val);
            if (!g_fast_mode) {
                printf("metal-sim-server field seq=%llu key=%s type=array count=%zu\n",
                       (unsigned long long)seq, key, count);
            }
            for (size_t i = 0; i < count; ++i) {
                xpc_object_t elem = xpc_array_get_value(val, i);
                if (elem && xpc_get_type(elem) == &_xpc_type_data) {
                    if (!g_fast_mode || cfg_dump_dir) {
                        char tag[64];
                        snprintf(tag, sizeof(tag), "%s-%zu", key, i);
                        dump_blob(seq, msg_type, tag,
                                  xpc_data_get_bytes_ptr(elem),
                                  xpc_data_get_length(elem));
                    }
                } else if (!g_fast_mode) {
                    char *desc = elem ? xpc_copy_description(elem) : 0;
                    printf("metal-sim-server array_elem seq=%llu key=%s idx=%zu desc=%s\n",
                           (unsigned long long)seq, key, i, desc ? desc : "<null>");
                    if (desc) free(desc);
                }
            }
        } else if (type == &_xpc_type_shmem) {
            if (!g_fast_mode) {
                printf("metal-sim-server field seq=%llu key=%s type=shmem\n",
                       (unsigned long long)seq, key);
            }
            if ((!g_fast_mode || cfg_dump_dir) &&
                (!skip_shmem || strcmp(key, "sharedMem") != 0)) {
                inspect_shmem(seq, msg_type, key, val);
            }
        } else if (type == &_xpc_type_dictionary) {
            if (!g_fast_mode) {
                char *desc = xpc_copy_description(val);
                printf("metal-sim-server field seq=%llu key=%s type=dictionary desc=%s\n",
                       (unsigned long long)seq, key, desc ? desc : "<null>");
                if (desc) free(desc);
            }
            if ((!g_fast_mode || cfg_dump_dir) &&
                (!skip_shmem || strcmp(key, "sharedMem") != 0) &&
                xpc_dictionary_get_value(val, "XsimPOSIXSharedMemory")) {
                inspect_shmem(seq, msg_type, key, val);
            }
        } else if (!g_fast_mode) {
            char *desc = xpc_copy_description(val);
            printf("metal-sim-server field seq=%llu key=%s type=%p desc=%s\n",
                   (unsigned long long)seq, key, type, desc ? desc : "<null>");
            if (desc) free(desc);
        }
        maybe_flush();
        return true;
    });
}

#ifdef __SSE4_2__
static inline uint64_t splitmix64(uint64_t x)
{
    x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ULL;
    x = (x ^ (x >> 27)) * 0x94d049bb133111ebULL;
    return x ^ (x >> 31);
}

static void hash_buffer_128(const uint8_t *data, size_t len, uint64_t *out_lo, uint64_t *out_hi)
{
    unsigned long long c0 = 0x9e3779b97f4a7c15ULL ^ (unsigned long long)len;
    unsigned long long c1 = 0xbf58476d1ce4e5b9ULL ^ (unsigned long long)len;
    unsigned long long c2 = 0x94d049bb133111ebULL ^ (unsigned long long)len;
    unsigned long long c3 = 0x517cc1b727220a95ULL ^ (unsigned long long)len;
    if (data && len) {
        size_t i = 0;
        while (i + 32u <= len) {
            uint64_t v0 = 0, v1 = 0, v2 = 0, v3 = 0;
            memcpy(&v0, data + i + 0u, 8u);
            memcpy(&v1, data + i + 8u, 8u);
            memcpy(&v2, data + i + 16u, 8u);
            memcpy(&v3, data + i + 24u, 8u);
            c0 = __builtin_ia32_crc32di(c0, (unsigned long long)v0);
            c1 = __builtin_ia32_crc32di(c1, (unsigned long long)v1);
            c2 = __builtin_ia32_crc32di(c2, (unsigned long long)v2);
            c3 = __builtin_ia32_crc32di(c3, (unsigned long long)v3);
            i += 32u;
        }
        while (i + 8u <= len) {
            uint64_t v = 0;
            memcpy(&v, data + i, 8u);
            c0 = __builtin_ia32_crc32di(c0, (unsigned long long)v);
            i += 8u;
        }
        unsigned int tail = (unsigned int)(c1 & 0xffffffffu);
        while (i < len) {
            tail = __builtin_ia32_crc32qi(tail, (unsigned char)data[i]);
            i++;
        }
        c1 = (c1 & ~0xffffffffULL) | (unsigned long long)tail;
    }
    uint64_t m0 = (uint64_t)c0 ^ ((uint64_t)c2 << 32);
    uint64_t m1 = (uint64_t)c1 ^ ((uint64_t)c3 << 32);
    *out_lo = splitmix64(m0 ^ splitmix64(m1));
    *out_hi = splitmix64(m1 ^ (*out_lo));
}
#else
typedef uint64_t xsim_v2u64 __attribute__((vector_size(16)));

static void hash_buffer_128(const uint8_t *data, size_t len, uint64_t *out_lo, uint64_t *out_hi)
{
    xsim_v2u64 a0 = {
        0x9e3779b97f4a7c15ULL ^ (uint64_t)len,
        0xbf58476d1ce4e5b9ULL ^ ((uint64_t)len * 0x94d049bb133111ebULL),
    };
    xsim_v2u64 a1 = {
        0x517cc1b727220a95ULL ^ (uint64_t)len,
        0xd6e8feb86659fd93ULL ^ ((uint64_t)len * 0x9e3779b97f4a7c15ULL),
    };
    xsim_v2u64 a2 = { 0x94d049bb133111ebULL ^ (uint64_t)len, 0x9e3779b97f4a7c15ULL };
    xsim_v2u64 a3 = { 0xbf58476d1ce4e5b9ULL, 0x517cc1b727220a95ULL ^ (uint64_t)len };
    if (data && len) {
        size_t i = 0;
        while (i + 64u <= len) {
            xsim_v2u64 v0, v1, v2, v3;
            memcpy(&v0, data + i + 0u, 16u);
            memcpy(&v1, data + i + 16u, 16u);
            memcpy(&v2, data + i + 32u, 16u);
            memcpy(&v3, data + i + 48u, 16u);
            a0 ^= v0;
            a0 += (a0 << 13) ^ (a0 >> 7);
            a1 ^= v1;
            a1 += (a1 << 17) ^ (a1 >> 11);
            a2 ^= v2;
            a2 += (a2 << 23) ^ (a2 >> 13);
            a3 ^= v3;
            a3 += (a3 << 29) ^ (a3 >> 19);
            i += 64u;
        }
        while (i + 16u <= len) {
            xsim_v2u64 v;
            memcpy(&v, data + i, 16u);
            a0 ^= v;
            a0 += (a0 << 13) ^ (a0 >> 7);
            i += 16u;
        }
        a0 ^= a2;
        a1 ^= a3;
        a0 += (a1 << 7) ^ (a1 >> 9);
        uint64_t h1 = a0[0] ^ a1[0];
        uint64_t h2 = a0[1] ^ a1[1];
        while (i + 8u <= len) {
            uint64_t v = 0;
            memcpy(&v, data + i, 8u);
            h1 = (h1 ^ v) * 0xbf58476d1ce4e5b9ULL;
            h2 += v ^ (h1 >> 17);
            i += 8u;
        }
        if (i < len) {
            uint64_t tail = 0;
            memcpy(&tail, data + i, len - i);
            h1 = (h1 ^ tail) * 0xbf58476d1ce4e5b9ULL;
            h2 += tail ^ (h1 >> 17);
        }
        h1 *= 0xbf58476d1ce4e5b9ULL;
        h2 *= 0x94d049bb133111ebULL;
        h1 ^= h1 >> 31;
        h2 ^= h2 >> 29;
        h1 *= 0x94d049bb133111ebULL;
        h2 *= 0xbf58476d1ce4e5b9ULL;
        h1 ^= h1 >> 31;
        h2 ^= h2 >> 29;
        *out_lo = h1;
        *out_hi = h2;
        return;
    }
    *out_lo = a0[0];
    *out_hi = a0[1];
}
#endif

static struct TrackedBuffer *find_tracked_buffer_locked(uint64_t process_ref, uint32_t buffer_ref)
{
    if (!process_ref || !buffer_ref) return 0;
    for (size_t i = 0; i < g_max_tracked_buf_slot; ++i) {
        if (tracked_buffers[i].active &&
            tracked_buffers[i].process_ref == process_ref &&
            tracked_buffers[i].buffer_ref == buffer_ref) {
            return &tracked_buffers[i];
        }
    }
    return 0;
}

static int track_inline_buffer(uint64_t process_ref, uint32_t buffer_ref,
                               void *addr, size_t mapped_len, size_t logical_len)
{
    if (!process_ref || !buffer_ref || !addr || !mapped_len) return -1;
    void *old_addr = 0;
    size_t old_mapped = 0;
    int rc = -1;
    os_unfair_lock_lock(&g_metal_lock);
    struct TrackedBuffer *existing = find_tracked_buffer_locked(process_ref, buffer_ref);
    if (existing) {
        if (existing->addr && existing->addr != addr && existing->mapped_len) {
            old_addr = existing->addr;
            old_mapped = existing->mapped_len;
        }
        existing->addr = addr;
        existing->mapped_len = mapped_len;
        existing->logical_len = logical_len;
        existing->last_hash_lo = 0;
        existing->last_hash_hi = 0;
        existing->last_synced_len = 0;
        existing->has_synced = 0;
        rc = 0;
    } else {
        for (size_t i = 0; i < MAX_TRACKED_BUFFERS; ++i) {
            if (!tracked_buffers[i].active) {
                tracked_buffers[i].process_ref = process_ref;
                tracked_buffers[i].buffer_ref = buffer_ref;
                tracked_buffers[i].addr = addr;
                tracked_buffers[i].mapped_len = mapped_len;
                tracked_buffers[i].logical_len = logical_len;
                tracked_buffers[i].last_hash_lo = 0;
                tracked_buffers[i].last_hash_hi = 0;
                tracked_buffers[i].last_synced_len = 0;
                tracked_buffers[i].has_synced = 0;
                tracked_buffers[i].active = 1;
                __atomic_add_fetch(&g_active_tracked_buf_count, 1u, __ATOMIC_RELEASE);
                if (i + 1u > g_max_tracked_buf_slot) g_max_tracked_buf_slot = i + 1u;
                rc = 0;
                break;
            }
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    if (old_addr && old_mapped) {
        munmap(old_addr, old_mapped);
    }
    return rc;
}

static void untrack_buffers(uint64_t process_ref, uint32_t buffer_ref, int match_all)
{
    if (!process_ref || (!match_all && !buffer_ref)) return;
    for (;;) {
        void *unmap_addrs[64];
        size_t unmap_lens[64];
        size_t batch = 0;
        int more = 0;
        os_unfair_lock_lock(&g_metal_lock);
        for (size_t i = 0; i < g_max_tracked_buf_slot; ++i) {
            if (tracked_buffers[i].active &&
                tracked_buffers[i].process_ref == process_ref &&
                (match_all || tracked_buffers[i].buffer_ref == buffer_ref)) {
                if (batch == 64u) {
                    more = 1;
                    break;
                }
                if (tracked_buffers[i].addr && tracked_buffers[i].mapped_len) {
                    unmap_addrs[batch] = tracked_buffers[i].addr;
                    unmap_lens[batch] = tracked_buffers[i].mapped_len;
                    ++batch;
                }
                memset(&tracked_buffers[i], 0, sizeof(tracked_buffers[i]));
                __atomic_sub_fetch(&g_active_tracked_buf_count, 1u, __ATOMIC_RELEASE);
            }
        }
        while (g_max_tracked_buf_slot > 0u &&
               !tracked_buffers[g_max_tracked_buf_slot - 1u].active) {
            g_max_tracked_buf_slot--;
        }
        os_unfair_lock_unlock(&g_metal_lock);
        for (size_t k = 0; k < batch; ++k) {
            munmap(unmap_addrs[k], unmap_lens[k]);
        }
        if (!more) break;
    }
}

static void untrack_buffer(uint64_t process_ref, uint32_t buffer_ref)
{
    untrack_buffers(process_ref, buffer_ref, 0);
}

static void untrack_buffers_for_process(uint64_t process_ref)
{
    untrack_buffers(process_ref, 0, 1);
}

static struct TrackedIosurfaceTexture *find_tracked_iosurface_texture_locked(uint64_t process_ref,
                                                                             uint32_t texture_ref)
{
    if (!process_ref || !texture_ref) return 0;
    for (size_t i = 0; i < MAX_TRACKED_IOSURFACE_TEXTURES; ++i) {
        if (tracked_iosurface_textures[i].active &&
            tracked_iosurface_textures[i].process_ref == process_ref &&
            tracked_iosurface_textures[i].texture_ref == texture_ref) {
            return &tracked_iosurface_textures[i];
        }
    }
    return 0;
}

static void gpu_surface_seed_set(uint32_t surf_id, uint32_t seed)
{
    if (surf_id == 0u) return;
    os_unfair_lock_lock(&g_metal_lock);
    size_t empty_idx = MAX_GPU_SURFACE_SEEDS;
    for (size_t i = 0; i < MAX_GPU_SURFACE_SEEDS; ++i) {
        if (g_gpu_surface_seeds[i].valid && g_gpu_surface_seeds[i].surf_id == surf_id) {
            g_gpu_surface_seeds[i].seed = seed;
            os_unfair_lock_unlock(&g_metal_lock);
            return;
        }
        if (!g_gpu_surface_seeds[i].valid && empty_idx == MAX_GPU_SURFACE_SEEDS) {
            empty_idx = i;
        }
    }
    size_t slot = (empty_idx < MAX_GPU_SURFACE_SEEDS)
        ? empty_idx
        : (g_gpu_surface_seed_cursor++ % MAX_GPU_SURFACE_SEEDS);
    g_gpu_surface_seeds[slot].surf_id = surf_id;
    g_gpu_surface_seeds[slot].seed = seed;
    g_gpu_surface_seeds[slot].valid = 1;
    os_unfair_lock_unlock(&g_metal_lock);
}

static int gpu_surface_seed_matches(uint32_t surf_id, uint32_t seed)
{
    if (surf_id == 0u) return 0;
    os_unfair_lock_lock(&g_metal_lock);
    int matched = 0;
    for (size_t i = 0; i < MAX_GPU_SURFACE_SEEDS; ++i) {
        if (g_gpu_surface_seeds[i].valid && g_gpu_surface_seeds[i].surf_id == surf_id) {
            matched = (g_gpu_surface_seeds[i].seed == seed) ? 1 : 0;
            break;
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    return matched;
}

static void gpu_surface_seed_clear(uint32_t surf_id)
{
    if (surf_id == 0u) return;
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < MAX_GPU_SURFACE_SEEDS; ++i) {
        if (g_gpu_surface_seeds[i].valid && g_gpu_surface_seeds[i].surf_id == surf_id) {
            g_gpu_surface_seeds[i].valid = 0;
            g_gpu_surface_seeds[i].surf_id = 0u;
            g_gpu_surface_seeds[i].seed = 0u;
            break;
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
}

static int track_iosurface_texture(uint64_t process_ref, uint32_t texture_ref,
                                     uint32_t surf_id, int gpu_shared,
                                     const void *surface,
                                     unsigned long width, unsigned long height,
                                     unsigned long bytes_per_row,
                                     unsigned long bytes_per_element,
                                     unsigned long plane_offset,
                                     unsigned long alloc_size,
                                     uint32_t pixel_format, uint32_t seed)
{
    if (!process_ref || !texture_ref || !surface) return -1;
    const void *old_surface = 0;
    int old_shm_fd = -1;
    int rc = -1;
    os_unfair_lock_lock(&g_metal_lock);
    struct TrackedIosurfaceTexture *existing = find_tracked_iosurface_texture_locked(process_ref, texture_ref);
    if (existing) {
        if (existing->surface && existing->surface != surface) {
            old_surface = existing->surface;
        }
        old_shm_fd = existing->shm_fd;
        existing->iosurface_id = surf_id;
        existing->surface = surface;
        existing->width = width;
        existing->height = height;
        existing->bytes_per_row = bytes_per_row;
        existing->bytes_per_element = bytes_per_element;
        existing->plane_offset = plane_offset;
        existing->alloc_size = alloc_size;
        existing->pixel_format = pixel_format;
        existing->last_seed = seed;
        existing->synced_once = 0;
        existing->gpu_shared = gpu_shared;
        existing->shm_fd = -1;
        existing->shm_pixel_offset = 0;
        existing->shm_mapping_bytes = 0;
        existing->shm_open_tried = 0;
        rc = 0;
    } else {
        for (size_t i = 0; i < MAX_TRACKED_IOSURFACE_TEXTURES; ++i) {
            if (!tracked_iosurface_textures[i].active) {
                tracked_iosurface_textures[i].process_ref = process_ref;
                tracked_iosurface_textures[i].texture_ref = texture_ref;
                tracked_iosurface_textures[i].iosurface_id = surf_id;
                tracked_iosurface_textures[i].surface = surface;
                tracked_iosurface_textures[i].width = width;
                tracked_iosurface_textures[i].height = height;
                tracked_iosurface_textures[i].bytes_per_row = bytes_per_row;
                tracked_iosurface_textures[i].bytes_per_element = bytes_per_element;
                tracked_iosurface_textures[i].plane_offset = plane_offset;
                tracked_iosurface_textures[i].alloc_size = alloc_size;
                tracked_iosurface_textures[i].pixel_format = pixel_format;
                tracked_iosurface_textures[i].last_seed = seed;
                tracked_iosurface_textures[i].synced_once = 0;
                tracked_iosurface_textures[i].gpu_shared = gpu_shared;
                tracked_iosurface_textures[i].shm_fd = -1;
                tracked_iosurface_textures[i].shm_pixel_offset = 0;
                tracked_iosurface_textures[i].shm_mapping_bytes = 0;
                tracked_iosurface_textures[i].shm_open_tried = 0;
                tracked_iosurface_textures[i].active = 1;
                if (i + 1u > g_max_iosurface_slot) g_max_iosurface_slot = i + 1u;
                rc = 0;
                break;
            }
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    if (old_shm_fd >= 0) {
        close(old_shm_fd);
    }
    if (old_surface) {
        CFRelease(old_surface);
    }
    return rc;
}

static void untrack_iosurface_textures(uint64_t process_ref, uint32_t texture_ref, int match_all)
{
    if (!process_ref || (!match_all && !texture_ref)) return;
    for (;;) {
        const void *rel_surfaces[64];
        int rel_fds[64];
        size_t batch = 0;
        size_t fd_batch = 0;
        int more = 0;
        os_unfair_lock_lock(&g_metal_lock);
        for (size_t i = 0; i < g_max_iosurface_slot; ++i) {
            if (tracked_iosurface_textures[i].active &&
                tracked_iosurface_textures[i].process_ref == process_ref &&
                (match_all || tracked_iosurface_textures[i].texture_ref == texture_ref)) {
                if (batch == 64u || fd_batch == 64u) {
                    more = 1;
                    break;
                }
                if (tracked_iosurface_textures[i].surface) {
                    rel_surfaces[batch++] = tracked_iosurface_textures[i].surface;
                }
                if (tracked_iosurface_textures[i].shm_fd >= 0) {
                    rel_fds[fd_batch++] = tracked_iosurface_textures[i].shm_fd;
                    tracked_iosurface_textures[i].shm_fd = -1;
                }
                memset(&tracked_iosurface_textures[i], 0, sizeof(tracked_iosurface_textures[i]));
                tracked_iosurface_textures[i].shm_fd = -1;
            }
        }
        while (g_max_iosurface_slot > 0u &&
               !tracked_iosurface_textures[g_max_iosurface_slot - 1u].active) {
            g_max_iosurface_slot--;
        }
        os_unfair_lock_unlock(&g_metal_lock);
        for (size_t k = 0; k < fd_batch; ++k) {
            close(rel_fds[k]);
        }
        for (size_t k = 0; k < batch; ++k) {
            CFRelease(rel_surfaces[k]);
        }
        if (!more) break;
    }
}

static void untrack_iosurface_texture(uint64_t process_ref, uint32_t texture_ref)
{
    untrack_iosurface_textures(process_ref, texture_ref, 0);
}

static void untrack_iosurface_textures_for_process(uint64_t process_ref)
{
    untrack_iosurface_textures(process_ref, 0, 1);
}

static struct ClientLane *acquire_client_lane(int pid)
{
    if (pid <= 0) return 0;
    size_t free_idx = MAX_CLIENT_LANES;
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < MAX_CLIENT_LANES; ++i) {
        if (g_client_lanes[i].active && g_client_lanes[i].client_pid == pid) {
            g_client_lanes[i].ref_count++;
            os_unfair_lock_unlock(&g_metal_lock);
            return &g_client_lanes[i];
        }
        if (free_idx == MAX_CLIENT_LANES && !g_client_lanes[i].active) {
            free_idx = i;
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    if (free_idx == MAX_CLIENT_LANES) {
        return 0;
    }
    struct ClientLane *lane = &g_client_lanes[free_idx];
    dispatch_queue_t q = lane->queue;
    if (!q) {
        char qname[48];
        snprintf(qname, sizeof(qname), "org.xsim.metal.lane.%zu", free_idx);
        q = dispatch_queue_create(qname, 0);
        if (!q) return 0;
    }
    dispatch_queue_t wb_q = lane->writeback_queue;
    if (!wb_q) {
        char wname[48];
        snprintf(wname, sizeof(wname), "org.xsim.metal.wb.%zu", free_idx);
        wb_q = dispatch_queue_create(wname, 0);
        if (!wb_q) {
            os_unfair_lock_lock(&g_metal_lock);
            lane->queue = q;
            os_unfair_lock_unlock(&g_metal_lock);
            return 0;
        }
    }
    /* Publish a stable group with the lane. A connection finalizer can read
     * the group even when no compile has been submitted yet. */
    if (cfg_vulkan_socket && !lane->compile_group) lane->compile_group = dispatch_group_create();
    os_unfair_lock_lock(&g_metal_lock);
    lane->queue = q;
    lane->compile_batch = 0;
    lane->compile_type = 0;
    lane->writeback_queue = wb_q;
    lane->vulkan_fd = -1;
    lane->writeback_vulkan_fd = -1;
    lane->readback_scratch = 0;
    lane->readback_scratch_cap = 0;
    lane->pack_scratch = 0;
    lane->pack_scratch_cap = 0;
    lane->writeback_scratch = 0;
    lane->writeback_scratch_cap = 0;
    lane->pending_writebacks = 0u;
    lane->pending_lane_jobs = 0u;
    lane->wb_refs_lock = 0u;
    memset(lane->pending_wb_refs, 0, sizeof(lane->pending_wb_refs));
    lane->pending_wb_ref_count = 0u;
    lane->pending_wb_refs_overflow = 0;
    lane->client_pid = pid;
    lane->ref_count = 1u;
    lane->active = 1;
    os_unfair_lock_unlock(&g_metal_lock);
    return lane;
}

static void noop_sync_fn(void *ctx)
{
    (void)ctx;
}

static void drain_compiles(struct ClientLane *lane)
{
    if (lane && lane->compile_group) dispatch_group_wait(lane->compile_group, UINT64_MAX);
}

static void drain_lane_writebacks(struct ClientLane *lane)
{
    if (!lane || !lane->writeback_queue) return;
    if (__atomic_load_n(&lane->pending_writebacks, __ATOMIC_ACQUIRE) == 0u) return;
    dispatch_sync_f(lane->writeback_queue, 0, noop_sync_fn);
}

static void drain_lane_all_jobs(struct ClientLane *lane)
{
    if (!lane || !lane->writeback_queue) return;
    if (__atomic_load_n(&lane->pending_lane_jobs, __ATOMIC_ACQUIRE) == 0u) return;
    dispatch_sync_f(lane->writeback_queue, 0, noop_sync_fn);
}

static void release_client_lane(struct ClientLane *lane)
{
    if (!lane) return;
    int close_fd = -1;
    int close_wb_fd = -1;
    unsigned char *free_rb = 0;
    unsigned char *free_pk = 0;
    unsigned char *free_wb = 0;
    int should_drain = 0;
    os_unfair_lock_lock(&g_metal_lock);
    if (lane->ref_count > 1u) {
        lane->ref_count--;
        os_unfair_lock_unlock(&g_metal_lock);
        return;
    }
    if (lane->ref_count == 1u) {
        should_drain = 1;
    }
    os_unfair_lock_unlock(&g_metal_lock);
    if (should_drain) {
        drain_lane_all_jobs(lane);
    }
    os_unfair_lock_lock(&g_metal_lock);
    if (lane->ref_count > 1u) {
        lane->ref_count--;
    } else if (lane->active && lane->ref_count <= 1u) {
        close_fd = lane->vulkan_fd;
        lane->vulkan_fd = -1;
        close_wb_fd = lane->writeback_vulkan_fd;
        lane->writeback_vulkan_fd = -1;
        free_rb = lane->readback_scratch;
        lane->readback_scratch = 0;
        lane->readback_scratch_cap = 0;
        free_pk = lane->pack_scratch;
        lane->pack_scratch = 0;
        lane->pack_scratch_cap = 0;
        free_wb = lane->writeback_scratch;
        lane->writeback_scratch = 0;
        lane->writeback_scratch_cap = 0;
        lane->pending_writebacks = 0u;
        lane->pending_lane_jobs = 0u;
        lane->client_pid = 0;
        lane->ref_count = 0;
        lane->active = 0;
    }
    os_unfair_lock_unlock(&g_metal_lock);
    if (close_fd >= 0) {
        close(close_fd);
    }
    if (close_wb_fd >= 0) {
        close(close_wb_fd);
    }
    if (free_rb) free(free_rb);
    if (free_pk) free(free_pk);
    if (free_wb) free(free_wb);
}

static unsigned char *acquire_lane_wb_scratch(struct ClientLane *lane, size_t need, int *needs_free_out)
{
    *needs_free_out = 0;
    if (need == 0) return 0;
    if (lane && need <= MAX_LANE_SCRATCH_CACHE) {
        if (need > lane->writeback_scratch_cap) {
            size_t next_cap = need < 65536u ? 65536u : need;
            unsigned char *grown = realloc(lane->writeback_scratch, next_cap);
            if (!grown) return 0;
            lane->writeback_scratch = grown;
            lane->writeback_scratch_cap = next_cap;
        }
        return lane->writeback_scratch;
    }
    unsigned char *tmp = malloc(need);
    if (tmp) *needs_free_out = 1;
    return tmp;
}

static unsigned char *acquire_lane_scratch(struct ClientLane *lane, int is_pack,
                                           size_t need, int *needs_free_out)
{
    *needs_free_out = 0;
    if (need == 0) return 0;
    if (lane && need <= MAX_LANE_SCRATCH_CACHE) {
        unsigned char **buf_ptr = is_pack ? &lane->pack_scratch : &lane->readback_scratch;
        size_t *cap_ptr = is_pack ? &lane->pack_scratch_cap : &lane->readback_scratch_cap;
        if (need > *cap_ptr) {
            size_t next_cap = need < 65536u ? 65536u : need;
            unsigned char *grown = realloc(*buf_ptr, next_cap);
            if (!grown) return 0;
            *buf_ptr = grown;
            *cap_ptr = next_cap;
        }
        return *buf_ptr;
    }
    unsigned char *tmp = malloc(need);
    if (tmp) *needs_free_out = 1;
    return tmp;
}

static void handle_delete_object(struct Peer *peer, uint64_t seq, xpc_object_t event)
{
    size_t cmd_len = 0;
    const void *cmd_ptr = xpc_dictionary_get_data(event, "command", &cmd_len);
    if (cmd_ptr && cmd_len >= 12) {
        uint32_t del_op = 0, total_size = 0, obj_ref = 0;
        memcpy(&del_op, (const unsigned char *)cmd_ptr + 0, 4);
        memcpy(&total_size, (const unsigned char *)cmd_ptr + 4, 4);
        memcpy(&obj_ref, (const unsigned char *)cmd_ptr + 8, 4);
        if (!g_fast_mode) {
            printf("metal-sim-server delete seq=%llu peer=%llu processRef=%llu op=%u total_size=%u ref=%u\n",
                   (unsigned long long)seq, (unsigned long long)peer->id,
                   (unsigned long long)peer->process_ref,
                   (unsigned)del_op, (unsigned)total_size, (unsigned)obj_ref);
            maybe_flush();
        }
        if (del_op == 1000u && peer->process_ref != 0) {
            drain_lane_writebacks(peer->lane);
            untrack_buffer(peer->process_ref, obj_ref);
        } else if (del_op == 1001u && peer->process_ref != 0) {
            untrack_iosurface_texture(peer->process_ref, obj_ref);
        }
        if (vulkan_fd >= 0 && peer->process_ref != 0) {
            struct XsimMvhResp resp;
            char err_buf[256];
            size_t err_len = 0;
            int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_DELETE_OBJECT, peer->process_ref,
                                     (uint64_t)del_op, (uint64_t)obj_ref, 0,
                                     0, -1, 0, 0,
                                     &resp, err_buf, sizeof(err_buf) - 1, &err_len);
            if (rc != 0 || resp.status != 0) {
                err_buf[err_len] = 0;
                printf("metal-sim-server delete_rpc_error seq=%llu op=%u ref=%u rc=%d status=%u msg=%s\n",
                       (unsigned long long)seq, (unsigned)del_op, (unsigned)obj_ref,
                       rc, (unsigned)resp.status, err_len ? err_buf : "<none>");
                fflush(0);
            }
        }
    } else {
        printf("metal-sim-server delete seq=%llu peer=%llu processRef=%llu malformed_command len=%zu\n",
               (unsigned long long)seq, (unsigned long long)peer->id,
               (unsigned long long)peer->process_ref, cmd_len);
        fflush(0);
    }

    xpc_object_t reply = xpc_dictionary_create_reply(event);
    if (reply) {
        xpc_connection_send_message(peer->connection, reply);
        xpc_release(reply);
    }
}

static struct Peer *find_main_peer_for_process(uint64_t process_ref)
{
    if (!process_ref) return 0;
    struct Peer *result = 0;
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < MAX_TRACKED_PROCESSES; ++i) {
        if (tracked_processes[i].process_ref == process_ref) {
            struct Peer *mp = tracked_processes[i].main_peer;
            result = (mp && mp->connection) ? mp : 0;
            break;
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    return result;
}

static int retain_process_peer(uint64_t pref)
{
    if (!pref) return -1;
    os_unfair_lock_lock(&g_metal_lock);
    size_t empty_idx = MAX_TRACKED_PROCESSES;
    for (size_t i = 0; i < MAX_TRACKED_PROCESSES; ++i) {
        if (tracked_processes[i].process_ref == pref) {
            tracked_processes[i].active_peers++;
            os_unfair_lock_unlock(&g_metal_lock);
            return 0;
        }
        if (empty_idx == MAX_TRACKED_PROCESSES && tracked_processes[i].process_ref == 0) {
            empty_idx = i;
        }
    }
    if (empty_idx == MAX_TRACKED_PROCESSES) {
        os_unfair_lock_unlock(&g_metal_lock);
        printf("metal-sim-server tracked_processes full pref=%llu\n",
               (unsigned long long)pref);
        fflush(0);
        return -1;
    }
    tracked_processes[empty_idx].process_ref = pref;
    tracked_processes[empty_idx].active_peers = 1u;
    tracked_processes[empty_idx].main_peer = 0;
    tracked_processes[empty_idx].listens_to_events = 0;
    os_unfair_lock_unlock(&g_metal_lock);
    return 0;
}

/* `newSharedEventHandle` gives an app a port, which `newSharedEventWithHandle:` of any app brings back.
 * Each handle has a port of its own, for as long as somebody has a right to send to it. */
struct EventHandle {
    uint32_t port;
    uint32_t handle_ref;
    uint64_t process_ref;
    void *source;
    struct EventHandle *next;
};

static struct EventHandle *g_event_handles;
static uint32_t g_event_handles_lock;

static void event_handle_cancelled(void *ctx)
{
    struct EventHandle *handle = ctx;
    mach_port_mod_refs(mach_task_self_, handle->port, DARWIN_PORT_RIGHT_RECEIVE, -1);
    free(handle);
}

/* Takes the handle out of the list. Whoever gets 1 has to end it. */
static int unlink_event_handle(struct EventHandle *handle)
{
    int found = 0;
    os_unfair_lock_lock(&g_event_handles_lock);
    for (struct EventHandle **at = &g_event_handles; *at; at = &(*at)->next) {
        if (*at != handle) continue;
        *at = handle->next;
        found = 1;
        break;
    }
    os_unfair_lock_unlock(&g_event_handles_lock);
    return found;
}

static void end_event_handle(struct EventHandle *handle)
{
    void *source = handle->source;
    dispatch_source_cancel(source);
    dispatch_release(source);
}

static void event_handle_message(void *ctx)
{
    struct EventHandle *handle = ctx;
    struct { uint32_t bits, size, remote, local, voucher; int id; unsigned char rest[232]; } message;
    memset(&message, 0, sizeof(message));
    int rc = mach_msg(&message, DARWIN_RCV_MSG_NOW, 0, (uint32_t)sizeof(message), handle->port, 0, 0);
    if (rc != 0 || message.id != DARWIN_NOTIFY_NO_SENDERS || !unlink_event_handle(handle)) return;
    struct XsimMvhResp resp;
    char err_buf[256];
    size_t err_len = 0;
    /* The process may be gone already, and its handles with it. */
    (void)vulkan_rpc(XSIM_MVH_OP_DELETE_EVENT_HANDLE, handle->process_ref, handle->handle_ref, 0, 0, 0, -1,
                     0, 0, &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    end_event_handle(handle);
}

/* The caller gets a right to send, or 0. */
static uint32_t open_event_handle(uint64_t process_ref, uint32_t handle_ref)
{
    struct EventHandle *handle = calloc(1, sizeof(*handle));
    if (!handle) return 0;
    if (mach_port_allocate(mach_task_self_, DARWIN_PORT_RIGHT_RECEIVE, &handle->port) != 0) {
        free(handle);
        return 0;
    }
    uint32_t port = handle->port;
    uint32_t previous = 0;
    handle->process_ref = process_ref;
    handle->handle_ref = handle_ref;
    if (mach_port_insert_right(mach_task_self_, port, port, DARWIN_MSG_MAKE_SEND) != 0 ||
        mach_port_request_notification(mach_task_self_, port, DARWIN_NOTIFY_NO_SENDERS, 0, port,
                                       DARWIN_MSG_MAKE_SEND_ONCE, &previous) != 0 ||
        !(handle->source = dispatch_source_create(&_dispatch_source_type_mach_recv, port, 0, 0))) {
        mach_port_deallocate(mach_task_self_, port);
        event_handle_cancelled(handle);
        return 0;
    }
    dispatch_set_context(handle->source, handle);
    dispatch_source_set_event_handler_f(handle->source, event_handle_message);
    dispatch_source_set_cancel_handler_f(handle->source, event_handle_cancelled);
    os_unfair_lock_lock(&g_event_handles_lock);
    handle->next = g_event_handles;
    g_event_handles = handle;
    os_unfair_lock_unlock(&g_event_handles_lock);
    dispatch_resume(handle->source);
    return port;
}

/* The process and the reference of the handle with this port. */
static int find_event_handle(uint32_t port, uint64_t *process_ref, uint32_t *handle_ref)
{
    int found = 0;
    os_unfair_lock_lock(&g_event_handles_lock);
    for (struct EventHandle *handle = g_event_handles; handle && !found; handle = handle->next) {
        if (handle->port != port) continue;
        *process_ref = handle->process_ref;
        *handle_ref = handle->handle_ref;
        found = 1;
    }
    os_unfair_lock_unlock(&g_event_handles_lock);
    return found;
}

static void end_event_handles_of_process(uint64_t process_ref)
{
    for (;;) {
        struct EventHandle *handle;
        os_unfair_lock_lock(&g_event_handles_lock);
        struct EventHandle **at = &g_event_handles;
        while (*at && (*at)->process_ref != process_ref) at = &(*at)->next;
        handle = *at;
        if (handle) *at = handle->next;
        os_unfair_lock_unlock(&g_event_handles_lock);
        if (!handle) return;
        end_event_handle(handle);
    }
}

static int release_process_peer(uint64_t pref)
{
    if (!pref) return 0;
    int last = 0;
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < MAX_TRACKED_PROCESSES; ++i) {
        if (tracked_processes[i].process_ref == pref) {
            if (tracked_processes[i].active_peers > 1u) {
                tracked_processes[i].active_peers--;
                last = 0;
            } else {
                tracked_processes[i].process_ref = 0;
                tracked_processes[i].active_peers = 0;
                tracked_processes[i].main_peer = 0;
                last = 1;
            }
            break;
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    return last;
}

static void release_peer_process(struct Peer *peer, uint64_t seq)
{
    if (!peer) return;
    drain_compiles(peer->lane);
    drain_lane_writebacks(peer->lane);
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < MAX_TRACKED_PROCESSES; ++i) {
        if (tracked_processes[i].main_peer == peer) {
            tracked_processes[i].main_peer = 0;
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    if (!peer->peer_counted || peer->process_ref == 0) {
        return;
    }
    peer->peer_counted = 0;
    uint64_t released_ref = peer->process_ref;
    peer->process_ref = 0;
    int last = release_process_peer(released_ref);
    if (last) {
        untrack_buffers_for_process(released_ref);
        untrack_iosurface_textures_for_process(released_ref);
        end_event_handles_of_process(released_ref);
        if (vulkan_fd >= 0) {
            struct XsimMvhResp resp;
            char err_buf[256];
            size_t err_len = 0;
            int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_RELEASE_PROCESS, released_ref,
                                     0, 0, 0, 0, -1, 0, 0,
                                     &resp, err_buf, sizeof(err_buf) - 1, &err_len);
            printf("metal-sim-server release_process seq=%llu peer=%llu processRef=%llu rc=%d status=%u\n",
                   (unsigned long long)seq, (unsigned long long)peer->id,
                   (unsigned long long)released_ref, rc, (unsigned)resp.status);
            fflush(0);
        }
    }
}

static void finalize_peer(void *ctx)
{
    struct Peer *peer = ctx;
    if (!peer) return;
    release_peer_process(peer, 0);
    struct ClientLane *lane = peer->lane;
    free(peer);
    if (lane) {
        release_client_lane(lane);
    }
}

static void handle_handshake(struct Peer *peer, uint64_t seq, uint64_t conn_type,
                             uint64_t in_pref, xpc_object_t reply)
{
    if (conn_type == 0) {
        uint64_t pref = 0;
        uint64_t reg_id = 0x100000001ULL;
        if (vulkan_fd >= 0) {
            struct XsimMvhResp resp;
            char err_buf[256];
            size_t err_len = 0;
            int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_PROCESS, 0, 0, 0, 0,
                                     0, -1, 0, 0,
                                     &resp, err_buf, sizeof(err_buf) - 1, &err_len);
            if (rc != 0 || resp.status != 0 || resp.value0 == 0) {
                err_buf[err_len] = 0;
                const char *emsg = err_len ? err_buf : "failed to create Vulkan host process";
                xpc_dictionary_set_string(reply, "error", emsg);
                printf("metal-sim-server reply seq=%llu handshake connType=0 new_process_failed rc=%d status=%u msg=%s\n",
                       (unsigned long long)seq, rc, (unsigned)resp.status, emsg);
                return;
            }
            pref = resp.value0;
            if (resp.value1 != 0) reg_id = resp.value1;
        } else {
            pref = __atomic_add_fetch(&next_process_ref, 1ULL, __ATOMIC_RELAXED);
        }
        peer->process_ref = pref;
        peer->connection_type = 0;
        if (!peer->peer_counted && retain_process_peer(peer->process_ref) == 0) {
            peer->peer_counted = 1;
        }
        os_unfair_lock_lock(&g_metal_lock);
        for (size_t i = 0; i < MAX_TRACKED_PROCESSES; ++i) {
            if (tracked_processes[i].process_ref == peer->process_ref) {
                tracked_processes[i].main_peer = peer;
                break;
            }
        }
        os_unfair_lock_unlock(&g_metal_lock);
        xpc_dictionary_set_uint64(reply, "processRef", pref);
        xpc_dictionary_set_uint64(reply, "version", cfg_version);
        xpc_dictionary_set_uint64(reply, "registryID", reg_id);
        xpc_dictionary_set_uint64(reply, "hostFeatureProfile", cfg_feature_profile);
        if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu handshake connType=0 processRef=%llu version=%llu registryID=0x%llx hostFeatureProfile=%llu\n",
                   (unsigned long long)seq, (unsigned long long)pref,
                   (unsigned long long)cfg_version, (unsigned long long)reg_id,
                   (unsigned long long)cfg_feature_profile);
        }
    } else if (conn_type == 1 || conn_type == 2) {
        peer->process_ref = in_pref;
        peer->connection_type = conn_type;
        if (in_pref != 0 && !peer->peer_counted &&
            retain_process_peer(peer->process_ref) == 0) {
            peer->peer_counted = 1;
        }
        xpc_dictionary_set_uint64(reply, "error", 0);
        if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu handshake connType=%llu processRef=%llu error=0\n",
                   (unsigned long long)seq, (unsigned long long)conn_type,
                   (unsigned long long)in_pref);
        }
    } else {
        xpc_dictionary_set_uint64(reply, "error", 1);
        printf("metal-sim-server reply seq=%llu handshake unknown_connType=%llu error=1\n",
               (unsigned long long)seq, (unsigned long long)conn_type);
    }
}

static void handle_vulkan_new_buffer(struct Peer *peer, uint64_t seq,
                                     xpc_object_t event, xpc_object_t reply)
{
    uint64_t length = xpc_dictionary_get_uint64(event, "length");
    uint64_t options = xpc_dictionary_get_uint64(event, "options");
    xpc_object_t shmem_obj = xpc_dictionary_get_value(event, "sharedMem");

    struct XsimMvhResp resp;
    memset(&resp, 0, sizeof(resp));
    resp.status = 1;
    char err_buf[256];
    err_buf[0] = 0;
    size_t err_len = 0;
    const char *shmem_mode = "none";
    int rpc_ok = 0;
    void *inline_addr = 0;
    size_t inline_mapped = 0;
    size_t inline_logical_len = 0;

    if (shmem_obj) {
        typedef void (*xsim_cap_begin_fn)(int *, uint64_t *, uint64_t *, uint64_t *);
        typedef void (*xsim_cap_end_fn)(void);
        typedef int (*xsim_extract_fd_fn)(uint32_t, uint64_t, uint64_t *);
        static xsim_cap_begin_fn cap_begin = 0;
        static xsim_cap_end_fn cap_end = 0;
        static xsim_extract_fd_fn extract_fd_fn = 0;
        static int cap_resolved = 0;
        if (!__atomic_load_n(&cap_resolved, __ATOMIC_ACQUIRE)) {
            xsim_cap_begin_fn b = (xsim_cap_begin_fn)dlsym(DARWIN_RTLD_DEFAULT,
                                                          "xsim_vm_map_named_capture_begin");
            xsim_cap_end_fn e = (xsim_cap_end_fn)dlsym(DARWIN_RTLD_DEFAULT,
                                                      "xsim_vm_map_named_capture_end");
            xsim_extract_fd_fn xf = (xsim_extract_fd_fn)dlsym(DARWIN_RTLD_DEFAULT,
                                                              "xsim_extract_named_entry_fd");
            if (b && e) {
                cap_begin = b;
                cap_end = e;
            }
            if (xf) {
                extract_fd_fn = xf;
            }
            __atomic_store_n(&cap_resolved, 1, __ATOMIC_RELEASE);
        }
        int map_fd = -1;
        size_t mapped = 0;
        void *addr = 0;
        if (!cfg_dump_dir && extract_fd_fn) {
            uint32_t shmem_port = _xpc_shmem_get_mach_port(shmem_obj);
            uint64_t ext_mapped = 0;
            if (shmem_port) {
                int ext_fd = extract_fd_fn(shmem_port, length, &ext_mapped);
                if (ext_fd >= 0 && ext_mapped >= length && (uint64_t)(size_t)ext_mapped == ext_mapped) {
                    map_fd = ext_fd;
                    mapped = (size_t)ext_mapped;
                    shmem_mode = "xsim_memfd_direct";
                } else if (ext_fd >= 0) {
                    close(ext_fd);
                }
            }
        }
        if (map_fd < 0) {
            int captured_fd = -1;
            uint64_t cap_off = 0, cap_wp = 0, cap_sz = 0;
            if (cap_begin) {
                cap_begin(&captured_fd, &cap_off, &cap_wp, &cap_sz);
            }
            mapped = map_and_dump_shmem(seq, 1, "sharedMem", shmem_obj, &addr);
            if (cap_end) {
                cap_end();
            }
            if (!addr || !mapped) {
                if (captured_fd >= 0) close(captured_fd);
                xpc_dictionary_set_string(reply, "error", "failed to allocate buffer");
                printf("metal-sim-server reply seq=%llu messageType=1 error=shmem_map_failed\n",
                       (unsigned long long)seq);
                return;
            }
            if (captured_fd >= 0 && cap_off == 0 && cap_wp == 0 && cap_sz >= (uint64_t)mapped) {
                map_fd = captured_fd;
                captured_fd = -1;
                shmem_mode = "xsim_memfd";
            } else {
                if (captured_fd >= 0) close(captured_fd);
                map_fd = open_map_file_fd(seq, addr, mapped);
                if (map_fd >= 0) shmem_mode = "map_files_fd";
            }
        }
        if (map_fd >= 0) {
            static unsigned g_memfd_logs = 0;
            if (!g_fast_mode && __atomic_load_n(&g_memfd_logs, __ATOMIC_RELAXED) < 8u &&
                __atomic_fetch_add(&g_memfd_logs, 1u, __ATOMIC_RELAXED) < 8u) {
                printf("metal-sim-server new_buffer seq=%llu pid=%d length=%llu mapped=%zu mode=%s\n",
                       (unsigned long long)seq, peer->client_pid,
                       (unsigned long long)length, mapped, shmem_mode);
                fflush(0);
            }
            rpc_ok = (vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_BUFFER, peer->process_ref,
                                      length, options, (uint64_t)mapped,
                                      XSIM_MVH_FLAG_HAS_SHMEM_FD, map_fd, 0, 0,
                                      &resp, err_buf, sizeof(err_buf) - 1, &err_len) == 0);
            close(map_fd);
            if (addr) munmap(addr, mapped);
        } else if (length <= XSIM_MVH_MAX_INLINE_BYTES) {
            size_t inline_len = (length <= (uint64_t)mapped) ? (size_t)length : mapped;
            shmem_mode = "inline";
            rpc_ok = (vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_BUFFER, peer->process_ref,
                                      length, options, (uint64_t)mapped,
                                      XSIM_MVH_FLAG_INLINE_BYTES, -1, addr, inline_len,
                                      &resp, err_buf, sizeof(err_buf) - 1, &err_len) == 0);
            inline_addr = addr;
            inline_mapped = mapped;
            inline_logical_len = inline_len;
        } else {
            int n = snprintf(err_buf, sizeof(err_buf), "failed to allocate buffer");
            err_len = (n > 0 && (size_t)n < sizeof(err_buf)) ? (size_t)n : 0;
            munmap(addr, mapped);
        }
    } else {
        rpc_ok = (vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_BUFFER, peer->process_ref,
                                  length, options, 0,
                                  0, -1, 0, 0,
                                  &resp, err_buf, sizeof(err_buf) - 1, &err_len) == 0);
    }

    if (rpc_ok && resp.status == 0) {
        int retained = 0;
        if (inline_addr && inline_mapped) {
            drain_lane_writebacks(peer->lane);
            if ((uint64_t)inline_mapped >= length &&
                resp.value0 != 0 && resp.value0 <= 0xffffffffULL &&
                track_inline_buffer(peer->process_ref, (uint32_t)resp.value0,
                                    inline_addr, inline_mapped, inline_logical_len) == 0) {
                retained = 1;
            } else {
                munmap(inline_addr, inline_mapped);
            }
        }
        xpc_dictionary_set_uint64(reply, "bufferRef", resp.value0);
        if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu messageType=1 bufferRef=%llu shmem_mode=%s shmem_retained=%d\n",
                   (unsigned long long)seq, (unsigned long long)resp.value0, shmem_mode, retained);
        }
    } else {
        if (inline_addr && inline_mapped) {
            munmap(inline_addr, inline_mapped);
        }
        err_buf[err_len] = 0;
        const char *emsg = err_len ? err_buf : "failed to allocate buffer";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=1 error=\"%s\" shmem_mode=%s rpc_ok=%d status=%u\n",
               (unsigned long long)seq, emsg, shmem_mode, rpc_ok, (unsigned)resp.status);
    }
}

static void handle_vulkan_new_command_queue(struct Peer *peer, uint64_t seq,
                                            xpc_object_t event, xpc_object_t reply)
{
    uint64_t max_cmd_bufs = xpc_dictionary_get_uint64(event, "maxCommandBufferCount");
    struct XsimMvhResp resp;
    char err_buf[256];
    err_buf[0] = 0;
    size_t err_len = 0;
    int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_COMMAND_QUEUE, peer->process_ref,
                             max_cmd_bufs, 0, 0,
                             0, -1, 0, 0,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    if (rc == 0 && resp.status == 0) {
        xpc_dictionary_set_uint64(reply, "commandQueueRef", resp.value0);
        if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu messageType=7 commandQueueRef=%llu\n",
                   (unsigned long long)seq, (unsigned long long)resp.value0);
        }
    } else {
        err_buf[err_len] = 0;
        const char *emsg = err_len ? err_buf : "failed to create command queue";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=7 error=\"%s\" rc=%d status=%u\n",
               (unsigned long long)seq, emsg, rc, (unsigned)resp.status);
    }
}

static void set_new_object_error_reply_data(xpc_object_t reply, const char *emsg)
{
    const char *msg = (emsg && emsg[0]) ? emsg : "object creation failed";
    unsigned char buf[512];
    uint32_t zero = 0;
    uint32_t one = 1;
    size_t max_len = sizeof(buf) - 8 - 1;
    size_t msg_len = strlen(msg);
    if (msg_len > max_len) {
        msg_len = max_len;
        while (msg_len > 0 && ((unsigned char)msg[msg_len] & 0xc0u) == 0x80u) {
            --msg_len;
        }
    }
    memcpy(buf + 0, &zero, 4);
    memcpy(buf + 4, &one, 4);
    if (msg_len > 0) {
        memcpy(buf + 8, msg, msg_len);
    }
    buf[8 + msg_len] = 0;
    xpc_dictionary_set_data(reply, "replyData", buf, 8 + msg_len + 1);
}

static void set_new_object_ref_reply_data(xpc_object_t reply, int reply_is_8b, uint32_t ref)
{
    if (!reply_is_8b) {
        xpc_dictionary_set_data(reply, "replyData", &ref, 4);
    } else {
        uint32_t pair[2] = { ref, 0u };
        xpc_dictionary_set_data(reply, "replyData", pair, 8);
    }
}

static void set_new_object_failure_reply(xpc_object_t reply, int reply_is_8b, const char *emsg)
{
    if (!reply_is_8b) {
        xpc_dictionary_set_data(reply, "replyData", "", 0);
    } else {
        set_new_object_error_reply_data(reply, emsg);
    }
}

static void handle_vulkan_object_command(struct Peer *peer, uint64_t seq,
                                         uint64_t msg_type, int reply_is_8b,
                                         xpc_object_t event, xpc_object_t reply)
{
    size_t cmd_len = 0;
    const void *cmd_ptr = xpc_dictionary_get_data(event, "command", &cmd_len);
    if (!cmd_ptr || cmd_len < 12) {
        const char *emsg = "malformed object command";
        set_new_object_failure_reply(reply, reply_is_8b, emsg);
        printf("metal-sim-server reply seq=%llu messageType=%llu malformed_command len=%zu\n",
               (unsigned long long)seq, (unsigned long long)msg_type, cmd_len);
        return;
    }

    const unsigned char *cmd_bytes = (const unsigned char *)cmd_ptr;
    uint32_t cmd_op = 0;
    uint32_t client_ref = 0;
    memcpy(&cmd_op, cmd_bytes + 0, 4);
    memcpy(&client_ref, cmd_bytes + 8, 4);

    if (cmd_op == 1u || cmd_op == 3u || cmd_op == 4u) {
        static const struct {
            uint32_t cmd_op;
            uint32_t mvh_op;
            size_t payload_len;
            const char *ref_label;
            const char *default_err;
        } table[] = {
            { 1u, XSIM_MVH_OP_NEW_TEXTURE, 32u, "textureRef", "newTexture failed" },
            { 3u, XSIM_MVH_OP_NEW_SAMPLER, 24u, "samplerRef", "newSampler failed" },
            { 4u, XSIM_MVH_OP_NEW_DEPTH_STENCIL, 28u, "depthStencilRef", "newDepthStencil failed" },
        };
        size_t idx = 0;
        for (size_t i = 0; i < sizeof(table) / sizeof(table[0]); ++i) {
            if (table[i].cmd_op == cmd_op) {
                idx = i;
                break;
            }
        }
        size_t min_len = 12u + table[idx].payload_len;
        if (cmd_len < min_len) {
            set_new_object_failure_reply(reply, reply_is_8b, table[idx].default_err);
            printf("metal-sim-server reply seq=%llu messageType=%llu op=%u error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, (unsigned long long)msg_type,
                   (unsigned)cmd_op, table[idx].default_err, -1, 1u);
            return;
        }

        struct XsimMvhResp resp;
        char err_buf[512];
        err_buf[0] = 0;
        size_t err_len = 0;
        int rc = vulkan_rpc_peer(peer, table[idx].mvh_op, peer->process_ref,
                                 (uint64_t)client_ref, 0, 0,
                                 XSIM_MVH_FLAG_INLINE_BYTES, -1,
                                 cmd_bytes + 12, table[idx].payload_len,
                                 &resp, err_buf, sizeof(err_buf) - 1, &err_len);
        if (rc == 0 && resp.status == 0 && resp.value0 != 0 &&
            resp.value0 <= 0xffffffffULL) {
            uint32_t r32 = (uint32_t)resp.value0;
            set_new_object_ref_reply_data(reply, reply_is_8b, r32);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=%llu op=%u %s=%u\n",
                       (unsigned long long)seq, (unsigned long long)msg_type,
                       (unsigned)cmd_op, table[idx].ref_label, (unsigned)r32);
            }
        } else {
            err_buf[err_len] = 0;
            const char *emsg = err_len ? err_buf : table[idx].default_err;
            set_new_object_failure_reply(reply, reply_is_8b, emsg);
            printf("metal-sim-server reply seq=%llu messageType=%llu op=%u error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, (unsigned long long)msg_type,
                   (unsigned)cmd_op, emsg, rc, (unsigned)resp.status);
        }
        return;
    }

    if (cmd_op == 2u) {
        if (cmd_len < 92u || cmd_len > XSIM_MVH_MAX_INLINE_BYTES) {
            const char *emsg = "invalid replaceRegion command length";
            xpc_dictionary_set_string(reply, "error", emsg);
            printf("metal-sim-server reply seq=%llu messageType=%llu op=2 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, (unsigned long long)msg_type,
                   emsg, -1, 1u);
            return;
        }
        struct XsimMvhResp resp;
        char err_buf[512];
        err_buf[0] = 0;
        size_t err_len = 0;
        int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_REPLACE_REGION, peer->process_ref,
                                 (uint64_t)client_ref, 0, 0,
                                 XSIM_MVH_FLAG_INLINE_BYTES, -1,
                                 cmd_ptr, cmd_len,
                                 &resp, err_buf, sizeof(err_buf) - 1, &err_len);
        if (rc == 0 && resp.status == 0) {
            uint64_t written_bytes = resp.value1 ? resp.value1 : (uint64_t)(cmd_len - 92u);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=%llu op=2 replaceRegion=ok bytes=%llu\n",
                       (unsigned long long)seq, (unsigned long long)msg_type,
                       (unsigned long long)written_bytes);
            }
        } else {
            err_buf[err_len] = 0;
            const char *emsg = err_len ? err_buf : "replaceRegion failed";
            xpc_dictionary_set_string(reply, "error", emsg);
            printf("metal-sim-server reply seq=%llu messageType=%llu op=2 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, (unsigned long long)msg_type,
                   emsg, rc, (unsigned)resp.status);
        }
        return;
    }

    xpc_dictionary_set_string(reply, "error", "Unsupported in Step 3b Vulkan host");
    printf("metal-sim-server reply seq=%llu messageType=%llu op=%u unsupported_error_set=1\n",
           (unsigned long long)seq, (unsigned long long)msg_type, (unsigned)cmd_op);
}

static void handle_vulkan_new_iosurface_texture(struct Peer *peer, uint64_t seq,
                                                xpc_object_t event, xpc_object_t reply)
{
    size_t cmd_len = 0;
    const void *cmd_ptr = xpc_dictionary_get_data(event, "command", &cmd_len);
    if (!cmd_ptr || cmd_len < 48u) {
        const char *emsg = "malformed iosurface texture command";
        set_new_object_failure_reply(reply, 1, emsg);
        printf("metal-sim-server reply seq=%llu messageType=13 error=\"%s\" len=%zu\n",
               (unsigned long long)seq, emsg, cmd_len);
        return;
    }

    const unsigned char *cmd_bytes = (const unsigned char *)cmd_ptr;
    uint32_t cmd_op = 0;
    uint32_t client_ref = 0;
    uint16_t plane = 0;
    uint16_t rotation = 0;
    memcpy(&cmd_op, cmd_bytes + 0, 4);
    memcpy(&client_ref, cmd_bytes + 8, 4);
    memcpy(&plane, cmd_bytes + 44, 2);
    memcpy(&rotation, cmd_bytes + 46, 2);
    if (cmd_op != 47u && cmd_op != 12u) {
        const char *emsg = "unsupported iosurface texture command op";
        set_new_object_failure_reply(reply, 1, emsg);
        printf("metal-sim-server reply seq=%llu messageType=13 op=%u error=\"%s\"\n",
               (unsigned long long)seq, (unsigned)cmd_op, emsg);
        return;
    }
    uint32_t port = xpc_dictionary_copy_mach_send(event, "iosurface");
    if (!port) {
        const char *emsg = "missing iosurface mach port";
        set_new_object_failure_reply(reply, 1, emsg);
        printf("metal-sim-server reply seq=%llu messageType=13 op=%u error=\"%s\"\n",
               (unsigned long long)seq, (unsigned)cmd_op, emsg);
        return;
    }

    const void *surface = IOSurfaceLookupFromMachPort(port);
    mach_port_deallocate(mach_task_self_, port);
    if (!surface) {
        const char *emsg = "IOSurfaceLookupFromMachPort failed";
        set_new_object_failure_reply(reply, 1, emsg);
        printf("metal-sim-server reply seq=%llu messageType=13 op=%u error=\"%s\"\n",
               (unsigned long long)seq, (unsigned)cmd_op, emsg);
        return;
    }

    unsigned long surf_w = IOSurfaceGetWidth(surface);
    unsigned long surf_h = IOSurfaceGetHeight(surface);
    unsigned long bpr = IOSurfaceGetBytesPerRow(surface);
    unsigned long bpe = IOSurfaceGetBytesPerElement(surface);
    unsigned long plane_offset = 0;
    unsigned long alloc_size = IOSurfaceGetAllocSize(surface);
    uint32_t fmt = IOSurfaceGetPixelFormat(surface);
    uint32_t seed = IOSurfaceGetSeed(surface);
    uint32_t surf_id = IOSurfaceGetID(surface);
    unsigned long planes = IOSurfaceGetPlaneCount(surface);
    struct xsim_surface_plane part;
    if (planes ? xsim_iosurface_copy_plane(surface, plane, &part) != 0 || part.offset > alloc_size : plane != 0u) {
        CFRelease(surface);
        const char *emsg = "the iosurface does not have this plane";
        set_new_object_failure_reply(reply, 1, emsg);
        printf("metal-sim-server reply seq=%llu messageType=13 op=%u plane=%u planes=%lu error=\"%s\"\n",
               (unsigned long long)seq, (unsigned)cmd_op, (unsigned)plane, planes, emsg);
        return;
    }
    if (planes) {
        surf_w = part.width;
        surf_h = part.height;
        bpr = part.bytes_per_row;
        bpe = part.bytes_per_element;
        plane_offset = part.offset;
        alloc_size -= part.offset;
        /* Vulkan textures are shared by surface ID, and the planes of a surface are different textures. */
        surf_id = 0;
    }
    uint32_t desc_w = 0;
    uint32_t desc_h = 0;
    memcpy(&desc_w, cmd_bytes + 16, 4);
    memcpy(&desc_h, cmd_bytes + 20, 4);
    /* IOSurface backing dimensions may be tile-aligned larger than the logical MTLTextureDescriptor. */
    unsigned long width = (desc_w > 0u && (unsigned long)desc_w < surf_w) ? (unsigned long)desc_w : surf_w;
    unsigned long height = (desc_h > 0u && (unsigned long)desc_h < surf_h) ? (unsigned long)desc_h : surf_h;

    struct XsimMvhResp resp;
    char err_buf[512];
    err_buf[0] = 0;
    size_t err_len = 0;
    int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_TEXTURE, peer->process_ref,
                             (uint64_t)client_ref, 1ULL, (uint64_t)surf_id,
                             XSIM_MVH_FLAG_INLINE_BYTES, -1,
                             cmd_bytes + 12, 32u,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    if (rc == 0 && resp.status == 0 && resp.value0 != 0) {
        uint32_t r32 = (uint32_t)resp.value0;
        int gpu_shared = ((resp.value1 >> 32) & 1ULL) != 0;
        int reused_existing = ((resp.value1 >> 33) & 1ULL) != 0;
        if (!reused_existing && surf_id != 0u) {
            gpu_surface_seed_clear(surf_id);
        }
        if (track_iosurface_texture(peer->process_ref, r32, surf_id, gpu_shared, surface,
                                    width, height, bpr, bpe, plane_offset, alloc_size, fmt, seed) != 0) {
            CFRelease(surface);
            const char *emsg = "iosurface texture table full";
            set_new_object_failure_reply(reply, 1, emsg);
            printf("metal-sim-server reply seq=%llu messageType=13 op=%u tex=%u error=\"%s\"\n",
                   (unsigned long long)seq, (unsigned)cmd_op, (unsigned)r32, emsg);
            return;
        }
        set_new_object_ref_reply_data(reply, 1, r32);
        if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu messageType=13 op=%u iosurfaceTextureRef=%u width=%lu height=%lu surf=%lux%lu desc=%ux%u bpr=%lu bpe=%lu fmt=0x%08x alloc=%lu rot=%u\n",
                   (unsigned long long)seq, (unsigned)cmd_op, (unsigned)r32,
                   width, height, surf_w, surf_h, (unsigned)desc_w, (unsigned)desc_h,
                   bpr, bpe, (unsigned)fmt, alloc_size, (unsigned)rotation);
        }
    } else {
        CFRelease(surface);
        err_buf[err_len] = 0;
        const char *emsg = err_len ? err_buf : "newIOSurfaceTexture failed";
        set_new_object_failure_reply(reply, 1, emsg);
        printf("metal-sim-server reply seq=%llu messageType=13 op=%u error=\"%s\" rc=%d status=%u\n",
               (unsigned long long)seq, (unsigned)cmd_op, emsg, rc, (unsigned)resp.status);
    }
}

static void handle_vulkan_get_bytes(struct Peer *peer, uint64_t seq,
                                    xpc_object_t event, xpc_object_t reply)
{
    size_t cmd_len = 0;
    const void *cmd_ptr = xpc_dictionary_get_data(event, "command", &cmd_len);
    uint32_t cmd_op = 0;
    if (cmd_ptr && cmd_len >= 4) {
        memcpy(&cmd_op, cmd_ptr, 4);
    }
    if (!cmd_ptr || cmd_len < 92u || cmd_op != 5u) {
        const char *emsg = "invalid getBytes command";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=10 op=%u error=\"%s\" rc=%d status=%u\n",
               (unsigned long long)seq, (unsigned)cmd_op, emsg, -1, 1u);
        return;
    }

    xpc_object_t shmem_obj = xpc_dictionary_get_value(event, "sharedMem");
    if (!shmem_obj) {
        const char *emsg = "missing sharedMem for getBytes";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=10 op=5 error=\"%s\" rc=%d status=%u\n",
               (unsigned long long)seq, emsg, -1, 1u);
        return;
    }

    void *addr = 0;
    size_t mapped = map_and_dump_shmem(seq, 10, "sharedMem", shmem_obj, &addr);
    if (!addr || !mapped) {
        const char *emsg = "failed to map sharedMem for getBytes";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=10 op=5 error=\"shmem_map_failed\" rc=%d status=%u\n",
               (unsigned long long)seq, -1, 1u);
        return;
    }

    size_t alloc_len = mapped <= XSIM_MVH_MAX_RESP_PAYLOAD ? mapped : XSIM_MVH_MAX_RESP_PAYLOAD;
    const int direct_shmem = (g_fast_mode && !cfg_dump_dir);
    unsigned char *tmp = direct_shmem ? 0 : malloc(alloc_len);
    if (!direct_shmem && !tmp) {
        munmap(addr, mapped);
        const char *emsg = "out of memory for getBytes";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=10 op=5 error=\"malloc_failed\" bytes=%zu\n",
               (unsigned long long)seq, alloc_len);
        return;
    }
    void *recv_dst = direct_shmem ? addr : (void *)tmp;

    drain_lane_writebacks(peer->lane);
    struct XsimMvhResp resp;
    size_t out_len = 0;
    int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_GET_BYTES, peer->process_ref,
                             (uint64_t)alloc_len, 0, 0,
                             XSIM_MVH_FLAG_INLINE_BYTES, -1,
                             cmd_ptr, 92u,
                             &resp, recv_dst, alloc_len, &out_len);
    if (rc == 0 && resp.status == 0 && resp.payload_len == out_len &&
        out_len <= alloc_len && out_len <= mapped) {
        uint32_t tex_ref = 0;
        memcpy(&tex_ref, (const unsigned char *)cmd_ptr + 8, 4);
        if (!direct_shmem) {
            if (!g_fast_mode) {
                size_t tmp_first_nz = out_len;
                size_t tmp_nz = out_len > 0
                    ? count_nonzero_bytes(tmp, out_len, &tmp_first_nz)
                    : 0;
                size_t pre_first_nz = out_len;
                size_t shmem_pre_nz = out_len > 0
                    ? count_nonzero_bytes((const unsigned char *)addr, out_len, &pre_first_nz)
                    : 0;
                if (out_len > 0) {
                    memcpy(addr, tmp, out_len);
                }
                size_t post_first_nz = out_len;
                size_t shmem_post_nz = out_len > 0
                    ? count_nonzero_bytes((const unsigned char *)addr, out_len, &post_first_nz)
                    : 0;
                printf("metal-sim-server getbytes_stats seq=%llu tex=%u bytes=%zu tmp_nz=%zu tmp_first_nz=%zu shmem_pre_nz=%zu shmem_post_nz=%zu",
                       (unsigned long long)seq, (unsigned)tex_ref, out_len,
                       tmp_nz, tmp_first_nz, shmem_pre_nz, shmem_post_nz);
                if (tmp_nz > 0 && tmp_first_nz < out_len) {
                    print_hex_prefix("nz_head", tmp + tmp_first_nz, out_len - tmp_first_nz, 16);
                }
                printf("\n");
                fflush(0);
            } else if (out_len > 0) {
                memcpy(addr, tmp, out_len);
            }
            if (cfg_dump_dir && out_len > 0 &&
                __atomic_load_n(&getbytes_dumps_written, __ATOMIC_RELAXED) < 6u &&
                __atomic_fetch_add(&getbytes_dumps_written, 1u, __ATOMIC_RELAXED) < 6u) {
                char tag[64];
                snprintf(tag, sizeof(tag), "getbytes-tex%u", (unsigned)tex_ref);
                dump_blob(seq, 10, tag, tmp, out_len);
            }
        }
        if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu messageType=10 op=5 getBytes=ok bytes=%zu\n",
                   (unsigned long long)seq, out_len);
        }
    } else {
        char err_msg[512];
        err_msg[0] = 0;
        if (rc == 0 && resp.status != 0 && out_len > 0) {
            size_t copy_len = out_len < sizeof(err_msg) - 1 ? out_len : sizeof(err_msg) - 1;
            memcpy(err_msg, recv_dst, copy_len);
            err_msg[copy_len] = 0;
        }
        const char *emsg = err_msg[0] ? err_msg : "getBytes failed";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=10 op=5 error=\"%s\" rc=%d status=%u payload_len=%u out_len=%zu\n",
               (unsigned long long)seq, emsg, rc, (unsigned)resp.status,
               (unsigned)resp.payload_len, out_len);
    }

    if (tmp) free(tmp);
    munmap(addr, mapped);
}

static void handle_vulkan_new_function(struct Peer *peer, uint64_t seq,
                                       xpc_object_t event, xpc_object_t reply)
{
    size_t cmd_len = 0;
    const void *cmd_ptr = xpc_dictionary_get_data(event, "command", &cmd_len);
    uint32_t cmd_op = 0;
    uint32_t client_ref = 0;
    if (cmd_ptr && cmd_len >= 12) {
        const unsigned char *cmd_bytes = (const unsigned char *)cmd_ptr;
        memcpy(&cmd_op, cmd_bytes + 0, 4);
        memcpy(&client_ref, cmd_bytes + 8, 4);
    }
    if (!cmd_ptr || cmd_len < 12 || cmd_op != 15u) {
        const char *emsg = "invalid newFunction command";
        set_new_object_error_reply_data(reply, emsg);
        printf("metal-sim-server reply seq=%llu messageType=15 op=%u error=\"%s\" rc=%d status=%u\n",
               (unsigned long long)seq, (unsigned)cmd_op, emsg, -1, 1u);
        return;
    }

    size_t ir_len = 0;
    const void *ir_ptr = xpc_dictionary_get_data(event, "functionIR", &ir_len);
    if (!ir_ptr || ir_len == 0 || ir_len > XSIM_MVH_MAX_INLINE_BYTES) {
        const char *emsg = "invalid functionIR payload";
        set_new_object_error_reply_data(reply, emsg);
        printf("metal-sim-server reply seq=%llu messageType=15 op=15 error=\"%s\" rc=%d status=%u ir_len=%zu\n",
               (unsigned long long)seq, emsg, -1, 1u, ir_len);
        return;
    }

    struct XsimMvhResp resp;
    char err_buf[512];
    err_buf[0] = 0;
    size_t err_len = 0;
    int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_FUNCTION, peer->process_ref,
                             (uint64_t)client_ref, 0, 0,
                             XSIM_MVH_FLAG_INLINE_BYTES, -1,
                             ir_ptr, ir_len,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    if (rc == 0 && resp.status == 0 && resp.value0 != 0 &&
        resp.value0 <= 0xffffffffULL) {
        uint32_t r32 = (uint32_t)resp.value0;
        set_new_object_ref_reply_data(reply, 1, r32);
        if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu messageType=15 op=15 functionRef=%u\n",
                   (unsigned long long)seq, (unsigned)r32);
        }
    } else {
        err_buf[err_len] = 0;
        const char *emsg = err_len ? err_buf : "newFunction failed";
        set_new_object_error_reply_data(reply, emsg);
        printf("metal-sim-server reply seq=%llu messageType=15 op=15 error=\"%s\" rc=%d status=%u\n",
               (unsigned long long)seq, emsg, rc, (unsigned)resp.status);
    }
}

/* Tells an app that an event reached a value it asked for. */
#define EVENT_REACHED_MESSAGE 16u
/* An app may signal the event that its own earlier work waits for, so a wait for that work must end. */
#define EVENT_TURN_NS 100000000LL

struct EventListener {
    int fd;
    xpc_connection_t connection;
    struct ClientLane *lane;
    dispatch_queue_t queue;
};

struct EventTurn {
    dispatch_queue_t writebacks;
    void *done;
    uint32_t refs;
};

static void release_event_turn(struct EventTurn *turn)
{
    if (__atomic_sub_fetch(&turn->refs, 1u, __ATOMIC_ACQ_REL) != 0u) return;
    dispatch_release(turn->done);
    free(turn);
}

static void event_turn_after_writebacks(void *ctx)
{
    struct EventTurn *turn = ctx;
    dispatch_semaphore_signal(turn->done);
    release_event_turn(turn);
}

static void event_turn_after_submits(void *ctx)
{
    struct EventTurn *turn = ctx;
    dispatch_async_f(turn->writebacks, turn, event_turn_after_writebacks);
}

/* The app may read a buffer as soon as it hears of the signal that follows the work on it. Let the
 * submissions that already arrived copy their results back first. */
static void wait_for_event_turn(struct ClientLane *lane)
{
    if (!lane || !lane->queue || !lane->writeback_queue) return;
    struct EventTurn *turn = calloc(1, sizeof(*turn));
    if (!turn) return;
    turn->writebacks = lane->writeback_queue;
    turn->done = dispatch_semaphore_create(0);
    turn->refs = 2u;
    dispatch_async_f(lane->queue, turn, event_turn_after_submits);
    dispatch_semaphore_wait(turn->done, dispatch_time(0, EVENT_TURN_NS));
    release_event_turn(turn);
}

static void forward_events(void *ctx)
{
    struct EventListener *listener = ctx;
    struct XsimMvhResp reached;
    while (read_all(listener->fd, &reached, sizeof(reached), 0) == 0 &&
           reached.magic == XSIM_MVH_MAGIC && reached.payload_len == 0u) {
        uint64_t reached_us = g_frame_trace ? xsim_now_mono_us() : 0;
        wait_for_event_turn(listener->lane);
        if (g_frame_trace) {
            printf("FRAME_TRACE metal_sim_event ts_wall_us=%llu notification=%llu turn_us=%llu\n",
                   (unsigned long long)xsim_now_wall_us(), (unsigned long long)reached.value0,
                   (unsigned long long)xsim_us_diff(reached_us, xsim_now_mono_us()));
        }
        xpc_object_t msg = xpc_dictionary_create(0, 0, 0);
        if (!msg) continue;
        xpc_dictionary_set_uint64(msg, "messageType", EVENT_REACHED_MESSAGE);
        xpc_dictionary_set_uint64(msg, "notificationRef", reached.value0);
        xpc_connection_send_message(listener->connection, msg);
        xpc_release(msg);
    }
    close(listener->fd);
    xpc_release(listener->connection);
    dispatch_release(listener->queue);
    free(listener);
}

/* The host sends reached values over a connection of their own, which ends with the process. */
static int listen_to_events(struct Peer *peer)
{
    struct Peer *main_peer = find_main_peer_for_process(peer->process_ref);
    struct ProcessPeers *process = 0;
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < MAX_TRACKED_PROCESSES; ++i) {
        if (tracked_processes[i].process_ref == peer->process_ref) process = &tracked_processes[i];
    }
    int listening = process && process->listens_to_events;
    os_unfair_lock_unlock(&g_metal_lock);
    if (listening) return 0;
    if (!main_peer || !process || !peer->process_ref) return -1;

    struct EventListener *listener = calloc(1, sizeof(*listener));
    if (!listener) return -1;
    listener->queue = dispatch_queue_create("org.xsim.metal.events", 0);
    listener->fd = listener->queue ? connect_vulkan_fd_only(cfg_vulkan_socket) : -1;
    struct XsimMvhResp resp = {0};
    char err_buf[256];
    size_t err_len = 0;
    if (listener->fd < 0 ||
        vulkan_rpc_fd(listener->fd, XSIM_MVH_OP_LISTEN_EVENTS, peer->process_ref, 0, 0, 0, 0, -1, 0, 0,
                      &resp, err_buf, sizeof(err_buf) - 1, &err_len) != 0 || resp.status != 0) {
        if (listener->fd >= 0) close(listener->fd);
        if (listener->queue) dispatch_release(listener->queue);
        free(listener);
        return -1;
    }
    listener->connection = xpc_retain(main_peer->connection);
    listener->lane = main_peer->lane;
    os_unfair_lock_lock(&g_metal_lock);
    process->listens_to_events = 1;
    os_unfair_lock_unlock(&g_metal_lock);
    dispatch_async_f(listener->queue, listener, forward_events);
    return 0;
}

/* The operations of Metal heaps, by the length of their command. */
static int is_heap_command(uint32_t cmd_op, size_t cmd_len)
{
    switch (cmd_op) {
    case 20u: return cmd_len >= 24u; /* new heap */
    case 21u: return cmd_len >= 48u; /* new texture in a heap */
    case 22u: return cmd_len >= 40u; /* size and alignment of a texture */
    case 23u: return cmd_len >= 16u; /* size and alignment of a buffer */
    case 24u: return cmd_len >= 40u; /* new buffer in a heap */
    case 25u: return cmd_len >= 12u; /* make a resource aliasable */
    case 31u: return cmd_len >= 12u; /* size, allocated and used bytes of a heap */
    case 32u: return cmd_len >= 20u; /* the largest free space of an alignment */
    default: return 0;
    }
}

static void handle_heap_command(struct Peer *peer, uint64_t seq, const unsigned char *cmd,
                                uint32_t cmd_op, xpc_object_t reply)
{
    int new_object = cmd_op == 20u || cmd_op == 21u || cmd_op == 24u;
    uint32_t op = XSIM_MVH_OP_HEAP_USAGE;
    uint64_t arg0 = read_u32_le(cmd + 8), arg1 = 0, arg2 = 0;
    const unsigned char *descriptor = 0;
    switch (cmd_op) {
    case 20u: op = XSIM_MVH_OP_NEW_HEAP; arg0 = read_u64_le(cmd + 12); break;
    case 21u: op = XSIM_MVH_OP_NEW_IN_HEAP; arg0 = read_u32_le(cmd + 12); descriptor = cmd + 16; break;
    case 22u: op = XSIM_MVH_OP_HEAP_SIZE_AND_ALIGN; arg0 = 0; descriptor = cmd + 8; break;
    case 23u: op = XSIM_MVH_OP_HEAP_SIZE_AND_ALIGN; arg0 = read_u64_le(cmd + 8); break;
    case 24u:
        op = XSIM_MVH_OP_NEW_IN_HEAP;
        arg0 = read_u32_le(cmd + 12);
        arg1 = read_u64_le(cmd + 16);
        arg2 = read_u64_le(cmd + 32);
        break;
    case 25u: op = XSIM_MVH_OP_MAKE_ALIASABLE; break;
    default: break;
    }
    struct XsimMvhResp resp = {0};
    char err_buf[256];
    size_t err_len = 0;
    int rc = vulkan_rpc_peer(peer, op, peer->process_ref, arg0, arg1, arg2,
                             descriptor ? XSIM_MVH_FLAG_INLINE_BYTES : 0, -1,
                             descriptor, descriptor ? 32u : 0u,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    if (rc != 0 || resp.status != 0) {
        err_buf[err_len] = 0;
        const char *emsg = err_len ? err_buf : "heap command failed";
        if (new_object) {
            set_new_object_error_reply_data(reply, emsg);
        } else {
            /* The app reads sizes without looking at the error first. */
            static const uint64_t nothing[3];
            xpc_dictionary_set_string(reply, "error", emsg);
            xpc_dictionary_set_data(reply, "replyData", nothing, sizeof(nothing));
        }
        printf("metal-sim-server reply seq=%llu messageType=12 op=%u error=\"%s\" rc=%d status=%u\n",
               (unsigned long long)seq, (unsigned)cmd_op, emsg, rc, (unsigned)resp.status);
        return;
    }
    if (new_object) {
        set_new_object_ref_reply_data(reply, 1, (uint32_t)resp.value0);
        return;
    }
    if (cmd_op == 25u) return;
    uint64_t values[3] = {resp.value0, resp.value1, 0};
    size_t count = 2u;
    if (cmd_op == 31u) {
        /* Size, allocated, used: a heap has all its memory from the start. */
        values[1] = resp.value0;
        values[2] = resp.value1;
        count = 3u;
    } else if (cmd_op == 32u) {
        uint64_t align = read_u64_le(cmd + 12);
        values[0] = resp.value0 - resp.value1;
        if (align > 1u) values[0] -= values[0] % align;
        count = 1u;
    }
    xpc_dictionary_set_data(reply, "replyData", values, count * sizeof(values[0]));
}

/* The operations of argument buffers, by the length of their command. */
static int is_argument_command(uint32_t cmd_op, size_t cmd_len)
{
    switch (cmd_op) {
    case 16u: return cmd_len >= 20u; /* new layout, from a description */
    case 17u: return cmd_len >= 16u; /* new encoder of a layout */
    case 19u: return cmd_len >= 44u; /* set the argument buffer or arguments */
    case 35u: return cmd_len >= 24u; /* the place of a constant */
    case 38u: return cmd_len >= 12u; /* GPU address of a buffer */
    case 39u: return cmd_len >= 16u; /* resource ID of a sampler */
    default: return 0;
    }
}

static void handle_argument_command(struct Peer *peer, uint64_t seq, const unsigned char *cmd,
                                    size_t cmd_len, xpc_object_t reply)
{
    uint32_t cmd_op = read_u32_le(cmd);
    int new_object = cmd_op == 16u || cmd_op == 17u;
    uint32_t op = XSIM_MVH_OP_GPU_RESOURCE_ID;
    uint64_t arg0 = read_u32_le(cmd + 8), arg1 = 0, arg2 = 0;
    const unsigned char *payload = 0;
    size_t payload_len = 0;
    switch (cmd_op) {
    case 16u:
        op = XSIM_MVH_OP_NEW_ARGUMENT_LAYOUT;
        arg0 = 0;
        payload = cmd + 20;
        payload_len = read_u32_le(cmd + 12);
        /* Too short a description is refused by the reader. */
        if (payload_len > cmd_len - 20u) payload_len = cmd_len - 20u;
        break;
    case 17u: op = XSIM_MVH_OP_NEW_ARGUMENT_ENCODER; arg0 = read_u32_le(cmd + 12); break;
    case 19u:
        op = XSIM_MVH_OP_SET_ARGUMENTS;
        payload = cmd + 12;
        payload_len = cmd_len - 12u;
        break;
    case 35u:
        op = XSIM_MVH_OP_CONSTANT_DATA_OFFSET;
        arg1 = read_u32_le(cmd + 12);
        arg2 = read_u64_le(cmd + 16);
        break;
    case 38u: op = XSIM_MVH_OP_GPU_ADDRESS; break;
    default: break;
    }
    struct XsimMvhResp resp = {0};
    char err_buf[256];
    size_t err_len = 0;
    int rc = vulkan_rpc_peer(peer, op, peer->process_ref, arg0, arg1, arg2,
                             payload ? XSIM_MVH_FLAG_INLINE_BYTES : 0, -1, payload, payload_len,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    if (rc != 0 || resp.status != 0) {
        err_buf[err_len] = 0;
        const char *emsg = err_len ? err_buf : "argument command failed";
        if (new_object) {
            set_new_object_error_reply_data(reply, emsg);
        } else {
            /* The app reads the value without looking at the error first. */
            static const uint64_t nothing;
            xpc_dictionary_set_string(reply, "error", emsg);
            xpc_dictionary_set_data(reply, "replyData", &nothing, sizeof(nothing));
        }
        printf("metal-sim-server reply seq=%llu messageType=12 op=%u error=\"%s\" rc=%d status=%u\n",
               (unsigned long long)seq, (unsigned)cmd_op, emsg, rc, (unsigned)resp.status);
        return;
    }
    if (cmd_op == 16u) {
        set_new_object_ref_reply_data(reply, 1, (uint32_t)resp.value0);
    } else if (cmd_op == 17u) {
        /* The ref, then the alignment in 16 bits and the length in 32, without padding. */
        unsigned char made[16] = {0};
        uint32_t ref = (uint32_t)resp.value0, length = (uint32_t)resp.value1;
        uint16_t alignment = (uint16_t)(resp.value1 >> 32);
        memcpy(made, &ref, sizeof(ref));
        memcpy(made + 8, &alignment, sizeof(alignment));
        memcpy(made + 10, &length, sizeof(length));
        xpc_dictionary_set_data(reply, "replyData", made, sizeof(made));
    } else if (cmd_op != 19u) {
        xpc_dictionary_set_data(reply, "replyData", &resp.value0, sizeof(resp.value0));
    }
}

/* Operation 41: the value that the GPU or an app gave the event. */
static void handle_event_value(struct Peer *peer, uint64_t seq, uint32_t event_ref, xpc_object_t reply)
{
    struct XsimMvhResp resp = {0};
    char err_buf[256];
    size_t err_len = 0;
    int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_EVENT_VALUE, peer->process_ref, event_ref, 0, 0, 0, -1, 0, 0,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    if (rc != 0 || resp.status != 0) {
        err_buf[err_len] = 0;
        xpc_dictionary_set_string(reply, "error", err_len ? err_buf : "event value failed");
        printf("metal-sim-server reply seq=%llu event op=41 rc=%d status=%u\n",
               (unsigned long long)seq, rc, (unsigned)resp.status);
        return;
    }
    /* The app may read what the GPU wrote before this value. */
    if (resp.value1) wait_for_event_turn(peer->lane);
    xpc_dictionary_set_data(reply, "replyData", &resp.value0, sizeof(resp.value0));
}

/* Message 17: a port for the event. */
static void handle_new_event_handle(struct Peer *peer, uint64_t seq, xpc_object_t event, xpc_object_t reply)
{
    struct XsimMvhResp resp = {0};
    char err_buf[256];
    size_t err_len = 0;
    uint32_t port = 0;
    int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_EVENT_HANDLE, peer->process_ref,
                             xpc_dictionary_get_uint64(event, "eventRef"), 0, 0, 0, -1, 0, 0,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    if (rc == 0 && resp.status == 0) port = open_event_handle(peer->process_ref, (uint32_t)resp.value0);
    if (!port) {
        err_buf[err_len] = 0;
        xpc_dictionary_set_string(reply, "error", err_len ? err_buf : "new event handle failed");
        printf("metal-sim-server reply seq=%llu messageType=17 rc=%d status=%u\n",
               (unsigned long long)seq, rc, (unsigned)resp.status);
        return;
    }
    xpc_dictionary_set_mach_send(reply, "eventPort", port);
    xpc_dictionary_set_uint64(reply, "labelTraceID", 0);
    mach_port_deallocate(mach_task_self_, port);
}

/* Message 18: an event of this app from the port of a handle. */
static void handle_new_event_with_handle(struct Peer *peer, uint64_t seq, xpc_object_t event, xpc_object_t reply)
{
    struct XsimMvhResp resp = {0};
    char err_buf[256];
    size_t err_len = 0;
    uint64_t owner_ref = 0;
    uint32_t handle_ref = 0;
    int rc = -1;
    uint32_t port = xpc_dictionary_copy_mach_send(event, "eventPort");
    if (port && find_event_handle(port, &owner_ref, &handle_ref)) {
        rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_EVENT_WITH_HANDLE, peer->process_ref, owner_ref, handle_ref,
                             0, 0, -1, 0, 0, &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    }
    if (port) mach_port_deallocate(mach_task_self_, port);
    if (rc == 0 && resp.status == 0 && resp.value0 != 0 && resp.value0 <= 0xffffffffULL) {
        set_new_object_ref_reply_data(reply, 1, (uint32_t)resp.value0);
        return;
    }
    err_buf[err_len] = 0;
    set_new_object_error_reply_data(reply, err_len ? err_buf : "unknown event handle");
    printf("metal-sim-server reply seq=%llu messageType=18 port=%u rc=%d status=%u\n",
           (unsigned long long)seq, (unsigned)port, rc, (unsigned)resp.status);
}

/* Operations 28 (new), 29 (notify at a value) and 30 (set the value) on events. */
static void handle_event_command(struct Peer *peer, uint64_t seq, const unsigned char *cmd,
                                 size_t cmd_len, xpc_object_t reply)
{
    uint32_t cmd_op = read_u32_le(cmd);
    struct XsimMvhResp resp = {0};
    char err_buf[256];
    size_t err_len = 0;
    int rc = -1;
    if (cmd_op == 28u) {
        rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_EVENT, peer->process_ref, 0, 0, 0, 0, -1, 0, 0,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
        if (rc == 0 && resp.status == 0 && resp.value0 != 0 && resp.value0 <= 0xffffffffULL) {
            set_new_object_ref_reply_data(reply, 1, (uint32_t)resp.value0);
            return;
        }
    } else if (cmd_op == 30u && cmd_len >= 20u) {
        rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_SET_EVENT_VALUE, peer->process_ref,
                             read_u32_le(cmd + 8), read_u64_le(cmd + 12), 0, 0, -1, 0, 0,
                             &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    } else if (cmd_op == 29u && cmd_len >= 24u && listen_to_events(peer) == 0) {
        rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NOTIFY_EVENT, peer->process_ref,
                             read_u32_le(cmd + 8), read_u64_le(cmd + 16), read_u32_le(cmd + 12),
                             0, -1, 0, 0, &resp, err_buf, sizeof(err_buf) - 1, &err_len);
    }
    if (rc == 0 && resp.status == 0 && cmd_op != 28u) return;
    err_buf[err_len] = 0;
    const char *emsg = err_len ? err_buf : "event command failed";
    if (cmd_op == 28u) {
        set_new_object_error_reply_data(reply, emsg);
    } else {
        xpc_dictionary_set_string(reply, "error", emsg);
    }
    printf("metal-sim-server reply seq=%llu event op=%u error=\"%s\" rc=%d status=%u\n",
           (unsigned long long)seq, (unsigned)cmd_op, emsg, rc, (unsigned)resp.status);
}

static void handle_vulkan_dispatch(struct Peer *peer, uint64_t seq,
                                 xpc_object_t event, xpc_object_t reply)
{
    size_t cmd_len = 0;
    const void *cmd_ptr = xpc_dictionary_get_data(event, "command", &cmd_len);
    uint32_t cmd_op = 0;
    if (cmd_ptr && cmd_len >= 4) {
        memcpy(&cmd_op, cmd_ptr, 4);
    }
    if (cmd_ptr && cmd_len >= 12 && cmd_op >= 1u && cmd_op <= 4u) {
        handle_vulkan_object_command(peer, seq, 12, 1, event, reply);
        return;
    }
    if (cmd_ptr && cmd_len >= 12 && cmd_op == 41u) {
        handle_event_value(peer, seq, read_u32_le((const unsigned char *)cmd_ptr + 8), reply);
        return;
    }
    if (cmd_ptr && cmd_len >= 12 && (cmd_op == 28u || cmd_op == 30u)) {
        handle_event_command(peer, seq, cmd_ptr, cmd_len, reply);
        return;
    }
    if (cmd_ptr && cmd_op == 7u) {
        if (cmd_len < 20u) {
            const char *emsg = "invalid newTextureView command";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=7 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, emsg, -1, 1u);
            return;
        }
        const unsigned char *cmd_bytes = (const unsigned char *)cmd_ptr;
        uint32_t base_tex_ref = 0;
        uint16_t pixel_format = 0;
        memcpy(&base_tex_ref, cmd_bytes + 12, 4);
        memcpy(&pixel_format, cmd_bytes + 16, 2);
        struct XsimMvhResp resp;
        char err_buf[512];
        err_buf[0] = 0;
        size_t err_len = 0;
        int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_TEXTURE_VIEW, peer->process_ref,
                                 (uint64_t)base_tex_ref, (uint64_t)pixel_format, 0,
                                 0, -1, 0, 0,
                                 &resp, err_buf, sizeof(err_buf) - 1, &err_len);
        if (rc == 0 && resp.status == 0 && resp.value0 != 0 &&
            resp.value0 <= 0xffffffffULL) {
            set_new_object_ref_reply_data(reply, 1, (uint32_t)resp.value0);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=%llu op=7 textureViewRef=%llu baseRef=%u pf=%u\n",
                       (unsigned long long)seq, 12ULL, (unsigned long long)resp.value0,
                       (unsigned)base_tex_ref, (unsigned)pixel_format);
            }
        } else {
            err_buf[err_len] = 0;
            const char *emsg = err_len ? err_buf : "newTextureView failed";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=7 error=\"%s\" rc=%d status=%u baseRef=%u pf=%u\n",
                   (unsigned long long)seq, emsg, rc, (unsigned)resp.status,
                   (unsigned)base_tex_ref, (unsigned)pixel_format);
        }
        return;
    }
    if (cmd_ptr && cmd_op == 8u) {
        if (cmd_len < 52u) {
            const char *emsg = "invalid newTextureViewEx command";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=8 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, emsg, -1, 1u);
            return;
        }
        const unsigned char *cmd_bytes = (const unsigned char *)cmd_ptr;
        uint32_t base_tex_ref = read_u32_le(cmd_bytes + 0x0c);
        uint16_t pixel_format = read_u16_le(cmd_bytes + 0x10);
        uint16_t texture_type = read_u16_le(cmd_bytes + 0x12);
        uint64_t levels_loc = read_u64_le(cmd_bytes + 0x14);
        uint64_t levels_len = read_u64_le(cmd_bytes + 0x1c);
        uint64_t slices_loc = read_u64_le(cmd_bytes + 0x24);
        uint64_t slices_len = read_u64_le(cmd_bytes + 0x2c);
        if (levels_len == 0u || slices_len == 0u ||
            levels_loc > (uint64_t)UINT32_MAX || levels_len > (uint64_t)UINT32_MAX ||
            slices_loc > (uint64_t)UINT32_MAX || slices_len > (uint64_t)UINT32_MAX) {
            const char *emsg = "invalid newTextureViewEx range";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=8 error=\"%s\" rc=%d status=%u baseRef=%u pf=%u tt=%u levels=%llu/%llu slices=%llu/%llu\n",
                   (unsigned long long)seq, emsg, -1, 1u,
                   (unsigned)base_tex_ref, (unsigned)pixel_format, (unsigned)texture_type,
                   (unsigned long long)levels_loc, (unsigned long long)levels_len,
                   (unsigned long long)slices_loc, (unsigned long long)slices_len);
            return;
        }
        xsim_mvh_texture_view_ex_req_t mvh_req;
        memset(&mvh_req, 0, sizeof(mvh_req));
        mvh_req.base_ref = base_tex_ref;
        mvh_req.pixel_format = (uint32_t)pixel_format;
        mvh_req.texture_type = (uint32_t)texture_type;
        mvh_req.reserved = 0u;
        mvh_req.level_start = (uint32_t)levels_loc;
        mvh_req.level_len = (uint32_t)levels_len;
        mvh_req.slice_start = (uint32_t)slices_loc;
        mvh_req.slice_len = (uint32_t)slices_len;

        struct XsimMvhResp resp;
        char err_buf[512];
        err_buf[0] = 0;
        size_t err_len = 0;
        int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_TEXTURE_VIEW_EX, peer->process_ref,
                                 0, 0, 0,
                                 XSIM_MVH_FLAG_INLINE_BYTES, -1,
                                 &mvh_req, sizeof(mvh_req),
                                 &resp, err_buf, sizeof(err_buf) - 1, &err_len);
        if (rc == 0 && resp.status == 0 && resp.value0 != 0 &&
            resp.value0 <= 0xffffffffULL) {
            set_new_object_ref_reply_data(reply, 1, (uint32_t)resp.value0);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=12 op=8 texRef=%llu pf=%u tt=%u levels=%u/%u slices=%u/%u\n",
                       (unsigned long long)seq, (unsigned long long)resp.value0,
                       (unsigned)pixel_format, (unsigned)texture_type,
                       (unsigned)mvh_req.level_start, (unsigned)mvh_req.level_len,
                       (unsigned)mvh_req.slice_start, (unsigned)mvh_req.slice_len);
            }
        } else {
            err_buf[err_len] = 0;
            const char *emsg = err_len ? err_buf : "newTextureViewEx failed";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=8 error=\"%s\" rc=%d status=%u baseRef=%u pf=%u tt=%u levels=%u/%u slices=%u/%u\n",
                   (unsigned long long)seq, emsg, rc, (unsigned)resp.status,
                   (unsigned)base_tex_ref, (unsigned)pixel_format, (unsigned)texture_type,
                   (unsigned)mvh_req.level_start, (unsigned)mvh_req.level_len,
                   (unsigned)mvh_req.slice_start, (unsigned)mvh_req.slice_len);
        }
        return;
    }
    if (cmd_ptr && cmd_op == 11u) {
        const unsigned char *cmd_bytes = (const unsigned char *)cmd_ptr;
        uint32_t client_ref = 0;
        uint32_t raw_len = 0;
        int valid = (cmd_len >= 16u);
        if (valid) {
            memcpy(&client_ref, cmd_bytes + 8, 4);
            memcpy(&raw_len, cmd_bytes + 12, 4);
            valid = (raw_len > 0 &&
                     (size_t)raw_len <= cmd_len - 16u &&
                     (size_t)raw_len <= XSIM_MVH_MAX_INLINE_BYTES);
        }
        if (!valid) {
            const char *emsg = "invalid newComputePipeline command";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=11 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, emsg, -1, 1u);
            return;
        }
        struct XsimMvhResp resp;
        unsigned char reply_buf[512];
        size_t reply_len = 0;
        int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_COMPUTE_PIPELINE, peer->process_ref,
                                 (uint64_t)client_ref, 0, 0,
                                 XSIM_MVH_FLAG_INLINE_BYTES, -1,
                                 cmd_bytes + 16, (size_t)raw_len,
                                 &resp, reply_buf, sizeof(reply_buf) - 1, &reply_len);
        if (rc == 0 && resp.status == 0 && resp.value0 != 0 &&
            resp.value0 <= 0xffffffffULL && resp.payload_len == 24u && reply_len == 24u) {
            xpc_dictionary_set_data(reply, "replyData", reply_buf, 24u);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=12 op=11 computePipelineRef=%llu replyData=24\n",
                       (unsigned long long)seq, (unsigned long long)resp.value0);
            }
        } else {
            reply_buf[reply_len] = 0;
            const char *emsg = (reply_len > 0 && resp.status != 0)
                ? (const char *)reply_buf
                : "newComputePipeline failed";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=11 error=\"%s\" rc=%d status=%u payload_len=%u reply_len=%zu\n",
                   (unsigned long long)seq, emsg, rc, (unsigned)resp.status,
                   (unsigned)resp.payload_len, reply_len);
        }
        return;
    }
    if (cmd_ptr && cmd_op == 13u) {
        if (cmd_len < 12u) {
            const char *emsg = "invalid newFence command";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=13 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, emsg, -1, 1u);
            return;
        }
        const unsigned char *cmd_bytes = (const unsigned char *)cmd_ptr;
        uint32_t client_ref = 0;
        memcpy(&client_ref, cmd_bytes + 8, 4);
        struct XsimMvhResp resp;
        char err_buf[512];
        err_buf[0] = 0;
        size_t err_len = 0;
        int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_FENCE, peer->process_ref,
                                 (uint64_t)client_ref, 0, 0,
                                 0, -1, 0, 0,
                                 &resp, err_buf, sizeof(err_buf) - 1, &err_len);
        if (rc == 0 && resp.status == 0 && resp.value0 != 0 &&
            resp.value0 <= 0xffffffffULL) {
            uint32_t r32 = (uint32_t)resp.value0;
            set_new_object_ref_reply_data(reply, 1, r32);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=12 op=13 fenceRef=%u\n",
                       (unsigned long long)seq, (unsigned)r32);
            }
        } else {
            err_buf[err_len] = 0;
            const char *emsg = err_len ? err_buf : "newFence failed";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=13 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, emsg, rc, (unsigned)resp.status);
        }
        return;
    }
    if (cmd_ptr && cmd_op == 14u) {
        const unsigned char *cmd_bytes = (const unsigned char *)cmd_ptr;
        uint32_t client_ref = 0;
        uint32_t raw_len = 0;
        int valid = (cmd_len >= 16u);
        if (valid) {
            memcpy(&client_ref, cmd_bytes + 8, 4);
            memcpy(&raw_len, cmd_bytes + 12, 4);
            valid = (raw_len > 0 &&
                     (size_t)raw_len <= cmd_len - 16u &&
                     (size_t)raw_len <= XSIM_MVH_MAX_INLINE_BYTES);
        }
        if (!valid) {
            const char *emsg = "invalid newRenderPipeline command";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=14 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, emsg, -1, 1u);
            return;
        }
        struct XsimMvhResp resp;
        char err_buf[512];
        err_buf[0] = 0;
        size_t err_len = 0;
        int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_RENDER_PIPELINE, peer->process_ref,
                                 (uint64_t)client_ref, 0, 0,
                                 XSIM_MVH_FLAG_INLINE_BYTES, -1,
                                 cmd_bytes + 16, (size_t)raw_len,
                                 &resp, err_buf, sizeof(err_buf) - 1, &err_len);
        if (rc == 0 && resp.status == 0 && resp.value0 != 0 &&
            resp.value0 <= 0xffffffffULL) {
            uint32_t r32 = (uint32_t)resp.value0;
            set_new_object_ref_reply_data(reply, 1, r32);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=12 op=14 renderPipelineRef=%u\n",
                       (unsigned long long)seq, (unsigned)r32);
            }
        } else {
            err_buf[err_len] = 0;
            const char *emsg = err_len ? err_buf : "newRenderPipeline failed";
            set_new_object_error_reply_data(reply, emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=14 error=\"%s\" rc=%d status=%u\n",
                   (unsigned long long)seq, emsg, rc, (unsigned)resp.status);
        }
        return;
    }
    if (cmd_ptr && is_heap_command(cmd_op, cmd_len)) {
        handle_heap_command(peer, seq, cmd_ptr, cmd_op, reply);
        return;
    }
    if (cmd_ptr && is_argument_command(cmd_op, cmd_len)) {
        handle_argument_command(peer, seq, cmd_ptr, cmd_len, reply);
        return;
    }
    if (cmd_ptr && cmd_len >= 12 && (cmd_op == 33u || cmd_op == 34u)) {
        uint32_t raw_pf = 0;
        memcpy(&raw_pf, (const unsigned char *)cmd_ptr + 8, 4);
        uint64_t kind = (cmd_op == 34u) ? 1ULL : 0ULL;
        struct XsimMvhResp resp;
        char err_buf[256];
        err_buf[0] = 0;
        size_t err_len = 0;
        int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_TEXTURE_ALIGNMENT, peer->process_ref,
                                 kind, (uint64_t)raw_pf, 0,
                                 0, -1, 0, 0,
                                 &resp, err_buf, sizeof(err_buf) - 1, &err_len);
        if (rc == 0 && resp.status == 0) {
            uint64_t align = resp.value0;
            xpc_dictionary_set_data(reply, "replyData", &align, 8);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=12 op=%u pf=%u alignment=%llu\n",
                       (unsigned long long)seq, (unsigned)cmd_op, (unsigned)raw_pf,
                       (unsigned long long)align);
            }
        } else {
            err_buf[err_len] = 0;
            const char *emsg = err_len ? err_buf : "texture alignment query failed";
            xpc_dictionary_set_string(reply, "error", emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=%u error=\"%s\" rc=%d status=%u pf=%u\n",
                   (unsigned long long)seq, (unsigned)cmd_op, emsg, rc,
                   (unsigned)resp.status, (unsigned)raw_pf);
        }
        return;
    }
    if (cmd_ptr && cmd_len >= 12 && cmd_op == 37) {
        struct XsimMvhResp resp;
        char payload_buf[512];
        payload_buf[0] = 0;
        size_t payload_len = 0;
        int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_COMPUTE_INFO, peer->process_ref,
                                 0, 0, 0, 0, -1, 0, 0,
                                 &resp, payload_buf, sizeof(payload_buf) - 1, &payload_len);
        if (rc == 0 && resp.status == 0 && resp.payload_len == 32 && payload_len == 32) {
            xpc_dictionary_set_data(reply, "replyData", payload_buf, 32);
            if (!g_fast_mode) {
                printf("metal-sim-server reply seq=%llu messageType=12 op=37 replyData=32\n",
                       (unsigned long long)seq);
            }
        } else {
            payload_buf[payload_len] = 0;
            const char *emsg = payload_len ? payload_buf : "compute info failed";
            xpc_dictionary_set_string(reply, "error", emsg);
            printf("metal-sim-server reply seq=%llu messageType=12 op=37 error=\"%s\" rc=%d status=%u payload_len=%zu\n",
                   (unsigned long long)seq, emsg, rc, (unsigned)resp.status, payload_len);
        }
    } else {
        xpc_dictionary_set_string(reply, "error", "Unsupported in Step 3b Vulkan host");
        printf("metal-sim-server reply seq=%llu messageType=12 op=%u unsupported_error_set=1\n",
               (unsigned long long)seq, (unsigned)cmd_op);
    }
}

static size_t compute_segment_send_len(const unsigned char *seg_ptr, size_t seg_len)
{
    if (!seg_ptr || seg_len == 0) return 0;
    if (seg_len >= 8) {
        uint32_t h0 = 0;
        memcpy(&h0, seg_ptr, 4);
        if (h0 >= 8u && (size_t)h0 <= seg_len) {
            return (size_t)h0;
        }
    }
    return seg_len;
}

/* When a command buffer arrived here and when it went on to the host, in microseconds of host time. */
struct CommandBufferTimes {
    uint64_t arrived;
    uint64_t submitted;
};

/* Message 100 tells that a command buffer is scheduled and carries its kernel times, message 101
 * that it is completed and carries its GPU times. The app reads seconds of host time. The GPU times
 * are those this server sees: they include the way to the host and back. */
static int send_command_buffer_status_msg(xpc_connection_t conn, uint64_t msg_type,
                                          uint64_t cmd_buf_ref, uint64_t status, uint64_t error,
                                          struct CommandBufferTimes times)
{
    xpc_object_t msg = xpc_dictionary_create(0, 0, 0);
    if (!msg) return 0;
    xpc_dictionary_set_uint64(msg, "messageType", msg_type);
    xpc_dictionary_set_uint64(msg, "commandBufferRef", cmd_buf_ref);
    xpc_dictionary_set_uint64(msg, "status", status);
    xpc_dictionary_set_uint64(msg, "error", error);
    int completed = msg_type == 101u;
    uint64_t start = completed ? times.submitted : times.arrived;
    uint64_t end = completed ? xsim_now_mono_us() : times.submitted;
    xpc_dictionary_set_double(msg, "startTime", (double)start / 1e6);
    xpc_dictionary_set_double(msg, "endTime", (double)end / 1e6);
    xpc_connection_send_message(conn, msg);
    xpc_release(msg);
    return 1;
}

struct SegmentRefSet {
    uint32_t table[2048];
    size_t count;
};

static inline int ref_set_add(struct SegmentRefSet *set, uint32_t ref)
{
    if (ref == 0u) return 1;
    uint32_t idx = (ref * 2654435761u) & 2047u;
    for (size_t probe = 0; probe < 2048u; ++probe) {
        uint32_t cur = set->table[idx];
        if (cur == ref) return 1;
        if (cur == 0u) {
            if (set->count >= 1024u) return 0;
            set->table[idx] = ref;
            set->count++;
            return 1;
        }
        idx = (idx + 1u) & 2047u;
    }
    return 0;
}

static inline int ref_set_contains(const struct SegmentRefSet *set, uint32_t ref)
{
    if (ref == 0u) return 0;
    uint32_t idx = (ref * 2654435761u) & 2047u;
    for (size_t probe = 0; probe < 2048u; ++probe) {
        uint32_t cur = set->table[idx];
        if (cur == ref) return 1;
        if (cur == 0u) return 0;
        idx = (idx + 1u) & 2047u;
    }
    return 0;
}

static int refs_fail(int *out_enc, uint32_t *out_cmd, int *out_reason,
                     int enc, uint32_t cmd, int reason)
{
    if (out_enc) *out_enc = enc;
    if (out_cmd) *out_cmd = cmd;
    if (out_reason) *out_reason = reason;
    return 0;
}

static int collect_segment_buffer_refs(xpc_object_t segments, size_t seg_count,
                                       struct SegmentRefSet *set,
                                       int *out_fail_enc, uint32_t *out_fail_cmd,
                                       int *out_fail_reason)
{
    memset(set, 0, sizeof(*set));
    if (out_fail_enc) *out_fail_enc = -1;
    if (out_fail_cmd) *out_fail_cmd = 0u;
    if (out_fail_reason) *out_fail_reason = 0;
    if (!segments || seg_count == 0u) return 1;
    for (size_t si = 0; si < seg_count; ++si) {
        size_t seg_len = 0;
        const unsigned char *seg = (const unsigned char *)xpc_array_get_data(segments, si, &seg_len);
        if (!seg || seg_len < 8u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, -1, 0u, 1);
        uint32_t used_bytes = read_u32_le(seg + 0);
        unsigned char enc_type = seg[4];
        if (used_bytes < 8u || (size_t)used_bytes > seg_len || enc_type > 3u) {
            return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, (int)enc_type, 0u, 1);
        }
        size_t off = 8u;
        while (off < (size_t)used_bytes) {
            if (off + 8u > (size_t)used_bytes) {
                return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, (int)enc_type, 0u, 1);
            }
            uint32_t cmd_id = read_u32_le(seg + off);
            uint32_t total_size = read_u32_le(seg + off + 4u);
            if (total_size < 8u || (size_t)total_size > (size_t)used_bytes - off) {
                return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, (int)enc_type, cmd_id, 1);
            }
            const unsigned char *pay = seg + off + 8u;
            size_t pay_len = (size_t)total_size - 8u;
            if (enc_type == 0u) {
                switch (cmd_id) {
                    case 26u:
                        if (pay_len != 584u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 0x22cu))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 3);
                        break;
                    case 6u: case 7u: case 8u: case 9u: case 10u: case 11u: case 28u: case 29u:
                        if (pay_len < 8u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 4u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 3);
                        break;
                    case 16u:
                        if (pay_len < 12u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 8u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 3);
                        break;
                    case 17u:
                        if (pay_len < 12u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 4u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 3);
                        if (!ref_set_add(set, read_u32_le(pay + 8u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 3);
                        break;
                    case 110u: case 125u: {
                        if (pay_len < 8u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        uint32_t cnt = read_u32_le(pay + 4u);
                        if ((size_t)cnt > (pay_len - 8u) / 12u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        for (uint32_t j = 0; j < cnt; ++j) {
                            if (!ref_set_add(set, read_u32_le(pay + 8u + (size_t)j * 12u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 3);
                        }
                        break;
                    }
                    case 122u:
                        if (pay_len < 4u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 0u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 3);
                        break;
                    case 135u: case 137u: {
                        if (pay_len < 8u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        uint32_t cnt = read_u32_le(pay + 0u);
                        if ((size_t)cnt > (pay_len - 8u) / 4u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 1);
                        for (uint32_t j = 0; j < cnt; ++j) {
                            if (!ref_set_add(set, read_u32_le(pay + 8u + (size_t)j * 4u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 3);
                        }
                        break;
                    }
                    case 0u: case 1u: case 2u: case 3u: case 4u: case 5u:
                    case 22u: case 23u: case 24u: case 25u:
                    case 101u: case 102u: case 103u: case 104u: case 105u: case 106u:
                    case 107u: case 108u: case 109u: case 111u: case 112u: case 113u: case 114u:
                    case 115u: case 116u: case 117u: case 118u: case 119u: case 120u: case 121u:
                    case 124u: case 126u: case 127u: case 128u: case 129u: case 130u: case 131u:
                    case 132u: case 133u: case 134u: case 136u: case 138u: case 141u: case 142u:
                    case 148u: case 149u:
                        break;
                    default:
                        return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 0, cmd_id, 2);
                }
            } else if (enc_type == 1u) {
                switch (cmd_id) {
                    case 135u: {
                        if (pay_len < 8u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 1);
                        uint32_t cnt = read_u32_le(pay + 0u);
                        if ((size_t)cnt > (pay_len - 8u) / 4u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 1);
                        for (uint32_t j = 0; j < cnt; ++j) {
                            if (!ref_set_add(set, read_u32_le(pay + 8u + (size_t)j * 4u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 3);
                        }
                        break;
                    }
                    case 201u:
                        if (pay_len < 36u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 32u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 3);
                        break;
                    case 203u: {
                        if (pay_len < 8u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 1);
                        uint32_t cnt = read_u32_le(pay + 4u);
                        if ((size_t)cnt > (pay_len - 8u) / 12u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 1);
                        for (uint32_t j = 0; j < cnt; ++j) {
                            if (!ref_set_add(set, read_u32_le(pay + 8u + (size_t)j * 12u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 3);
                        }
                        break;
                    }
                    case 210u:
                        if (pay_len < 4u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 0u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 3);
                        break;
                    case 134u: case 200u: case 202u: case 204u: case 205u: case 206u:
                    case 207u: case 208u: case 209u: case 211u: case 212u: case 213u:
                    case 214u: case 215u:
                        break;
                    default:
                        return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 1, cmd_id, 2);
                }
            } else if (enc_type == 3u) {
                /* Between encoders: 400 waits for an event, 401 signals one. */
                if (cmd_id != 400u && cmd_id != 401u) {
                    return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 3, cmd_id, 2);
                }
            } else {
                switch (cmd_id) {
                    case 300u: case 306u: case 314u:
                        if (pay_len < 4u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 2, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 0u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 2, cmd_id, 3);
                        break;
                    case 301u:
                        if (pay_len < 8u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 2, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 0u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 2, cmd_id, 3);
                        if (!ref_set_add(set, read_u32_le(pay + 4u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 2, cmd_id, 3);
                        break;
                    case 302u:
                        if (pay_len < 8u) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 2, cmd_id, 1);
                        if (!ref_set_add(set, read_u32_le(pay + 4u))) return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 2, cmd_id, 3);
                        break;
                    case 303u: case 304u: case 307u: case 308u: case 309u:
                    case 315u: case 316u: case 317u: case 318u:
                        break;
                    default:
                        return refs_fail(out_fail_enc, out_fail_cmd, out_fail_reason, 2, cmd_id, 2);
                }
            }
            off += (size_t)total_size;
        }
    }
    return 1;
}

#define MAX_ASYNC_WB_BUFS 64u

struct AsyncWritebackBuf {
    size_t slot_idx;
    uint32_t buf_ref;
    int is_shmem;
    void *addr;
    size_t mapped_len;
    size_t logical_len;
};

struct AsyncWritebackJob {
    struct ClientLane *lane;
    xpc_connection_t conn;
    uint64_t seq;
    uint64_t process_ref;
    uint64_t cmd_buf_ref;
    uint64_t cb_status;
    uint64_t cb_error;
    struct CommandBufferTimes times;
    int client_pid;
    int send_100;
    int counted_wb;
    size_t count;
    struct AsyncWritebackBuf bufs[MAX_ASYNC_WB_BUFS];
};

static void sync_tracked_buffer_out(struct Peer *peer, struct ClientLane *lane, int async_wb,
                                    uint64_t seq, uint64_t process_ref,
                                    const struct AsyncWritebackBuf *b, size_t *bytes_out_acc)
{
    if (b->is_shmem) {
        struct XsimMvhResp rresp;
        memset(&rresp, 0, sizeof(rresp));
        int rrc = async_wb
            ? vulkan_rpc_wb(lane, XSIM_MVH_OP_SYNC_BUFFER, process_ref,
                            (uint64_t)b->buf_ref, 1u, 0u,
                            XSIM_MVH_FLAG_SYNC_TO_SHMEM, -1, 0, 0,
                            &rresp, 0, 0, 0)
            : vulkan_rpc_peer(peer, XSIM_MVH_OP_SYNC_BUFFER, process_ref,
                              (uint64_t)b->buf_ref, 1u, 0u,
                              XSIM_MVH_FLAG_SYNC_TO_SHMEM, -1, 0, 0,
                              &rresp, 0, 0, 0);
        if (rrc == 0 && rresp.status == 0) {
            if (bytes_out_acc) *bytes_out_acc += (size_t)rresp.value0;
        } else {
            printf("metal-sim-server shmem_sync_out_error seq=%llu bufferRef=%u rc=%d status=%u\n",
                   (unsigned long long)seq, (unsigned)b->buf_ref, rrc, (unsigned)rresp.status);
        }
        return;
    }
    int tmp_read_owned = 0;
    void *tmp_read = async_wb
        ? acquire_lane_wb_scratch(lane, b->mapped_len, &tmp_read_owned)
        : acquire_lane_scratch(lane, 0, b->mapped_len, &tmp_read_owned);
    if (!tmp_read) {
        printf("metal-sim-server sync_out_oom seq=%llu bufferRef=%u bytes=%zu\n",
               (unsigned long long)seq, (unsigned)b->buf_ref, b->mapped_len);
        return;
    }
    struct XsimMvhResp rresp;
    size_t read_len = 0;
    int rrc = async_wb
        ? vulkan_rpc_wb(lane, XSIM_MVH_OP_SYNC_BUFFER, process_ref,
                        (uint64_t)b->buf_ref, 1u, (uint64_t)b->logical_len,
                        0u, -1, 0, 0,
                        &rresp, tmp_read, b->mapped_len, &read_len)
        : vulkan_rpc_peer(peer, XSIM_MVH_OP_SYNC_BUFFER, process_ref,
                          (uint64_t)b->buf_ref, 1u, (uint64_t)b->logical_len,
                          0u, -1, 0, 0,
                          &rresp, tmp_read, b->mapped_len, &read_len);
    struct TrackedBuffer *tb = &tracked_buffers[b->slot_idx];
    if (rrc == 0 && rresp.status == 0 && read_len <= b->logical_len) {
        if (read_len > 0) {
            memcpy(b->addr, tmp_read, read_len);
            if (bytes_out_acc) *bytes_out_acc += read_len;
        }
        size_t sync_len = b->logical_len <= XSIM_MVH_MAX_INLINE_BYTES
            ? b->logical_len
            : XSIM_MVH_MAX_INLINE_BYTES;
        uint64_t h_lo = 0, h_hi = 0;
        hash_buffer_128((const uint8_t *)b->addr, sync_len, &h_lo, &h_hi);
        if (tb->active && tb->process_ref == process_ref && tb->buffer_ref == b->buf_ref) {
            tb->last_hash_lo = h_lo;
            tb->last_hash_hi = h_hi;
            tb->last_synced_len = (uint64_t)sync_len;
            tb->has_synced = 1;
        }
    } else {
        if (tb->active && tb->process_ref == process_ref && tb->buffer_ref == b->buf_ref) {
            tb->has_synced = 0;
            tb->last_synced_len = 0;
            tb->last_hash_lo = 0;
            tb->last_hash_hi = 0;
        }
        printf("metal-sim-server sync_out_error seq=%llu bufferRef=%u rc=%d status=%u read_len=%zu logical_len=%zu\n",
               (unsigned long long)seq, (unsigned)b->buf_ref, rrc,
               (unsigned)rresp.status, read_len, b->logical_len);
    }
    if (tmp_read_owned) free(tmp_read);
}

static void run_async_writeback(void *ctx)
{
    struct AsyncWritebackJob *job = (struct AsyncWritebackJob *)ctx;
    uint64_t t_wb_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    size_t bytes_out = 0;
    if (job->send_100) {
        send_command_buffer_status_msg(job->conn, 100u, job->cmd_buf_ref, 3u, 0u, job->times);
    }
    for (size_t k = 0; k < job->count; ++k) {
        sync_tracked_buffer_out(0, job->lane, 1, job->seq, job->process_ref,
                                &job->bufs[k], &bytes_out);
    }
    uint64_t t_st_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    send_command_buffer_status_msg(job->conn, 101u, job->cmd_buf_ref,
                                   job->cb_status, job->cb_error, job->times);
    if (g_frame_trace && job->count > 0u) {
        uint64_t t_end = xsim_now_mono_us();
        uint64_t wb_us = xsim_us_diff(t_wb_0, t_st_0);
        uint64_t status_us = xsim_us_diff(t_st_0, t_end);
        printf("FRAME_TRACE metal_sim_wb ts_wall_us=%llu seq=%llu client_pid=%d cb_ref=%llu bufs=%zu bytes_out=%zu wb_us=%llu status_us=%llu\n",
               (unsigned long long)xsim_now_wall_us(),
               (unsigned long long)job->seq,
               job->client_pid,
               (unsigned long long)job->cmd_buf_ref,
               job->count,
               bytes_out,
               (unsigned long long)wb_us,
               (unsigned long long)status_us);
        fflush(0);
    }
    xpc_release(job->conn);
    if (job->counted_wb) {
        os_unfair_lock_lock(&job->lane->wb_refs_lock);
        uint32_t rem = __atomic_sub_fetch(&job->lane->pending_writebacks, 1u, __ATOMIC_ACQ_REL);
        if (rem == 0u) {
            job->lane->pending_wb_ref_count = 0u;
            job->lane->pending_wb_refs_overflow = 0;
        }
        os_unfair_lock_unlock(&job->lane->wb_refs_lock);
    }
    __atomic_sub_fetch(&job->lane->pending_lane_jobs, 1u, __ATOMIC_RELEASE);
    free(job);
}

static void handle_vulkan_submit_command_buffer(struct Peer *peer, uint64_t seq, xpc_object_t event)
{
    uint64_t t_total_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    uint64_t wb_drain_us = 0;
    uint64_t buf_hash_us = 0;
    uint64_t buf_in_us = 0;
    uint64_t tex_in_us = 0;
    uint64_t pack_us = 0;
    uint64_t rpc_us = 0;
    uint64_t readback_us = 0;
    uint64_t iosurface_copy_us = 0;
    uint64_t buf_out_us = 0;
    uint64_t status_us = 0;
    size_t bytes_in = 0;
    size_t bytes_out = 0;
    size_t wb_async = 0;

    uint64_t cmd_queue = xpc_dictionary_get_uint64(event, "commandQueue");
    uint64_t cmd_buf_ref = xpc_dictionary_get_uint64(event, "commandBufferRef");
    struct CommandBufferTimes times = {xsim_now_mono_us(), 0};
    xpc_object_t segments = xpc_dictionary_get_value(event, "segments");
    size_t seg_count = segments ? xpc_array_get_count(segments) : 0;

    struct SegmentRefSet ref_set;
    memset(&ref_set, 0, sizeof(ref_set));
    int fail_enc = -1;
    uint32_t fail_cmd = 0u;
    int fail_reason = 0;
    int refs_exact = 1;
    int synced_bufs = 0;
    int skipped_bufs = 0;
    int skipped_iosurfaces = 0;
    size_t active_tracked_bufs = __atomic_load_n(&g_active_tracked_buf_count, __ATOMIC_ACQUIRE);
    uint32_t pending_wb_before = peer->lane
        ? __atomic_load_n(&peer->lane->pending_writebacks, __ATOMIC_ACQUIRE)
        : 0u;
    if (active_tracked_bufs > 0u || pending_wb_before > 0u) {
        refs_exact = collect_segment_buffer_refs(segments, seg_count, &ref_set,
                                                 &fail_enc, &fail_cmd, &fail_reason);
        if (!refs_exact &&
            __atomic_load_n(&g_refs_fallback_logs, __ATOMIC_RELAXED) < 8u &&
            __atomic_fetch_add(&g_refs_fallback_logs, 1u, __ATOMIC_RELAXED) < 8u) {
            printf("metal-sim-server refs_exact_fallback seq=%llu client_pid=%d segs=%zu enc=%d cmd=%u reason=%d count=%zu\n",
                   (unsigned long long)seq, peer->client_pid, seg_count,
                   fail_enc, (unsigned)fail_cmd, fail_reason, ref_set.count);
            fflush(0);
        }
    }
    if (pending_wb_before > 0u) {
        int need_drain = !refs_exact;
        if (!need_drain) {
            os_unfair_lock_lock(&peer->lane->wb_refs_lock);
            if (__atomic_load_n(&peer->lane->pending_writebacks, __ATOMIC_ACQUIRE) > 0u) {
                if (peer->lane->pending_wb_refs_overflow) {
                    need_drain = 1;
                } else {
                    for (uint32_t j = 0; j < peer->lane->pending_wb_ref_count; ++j) {
                        if (ref_set_contains(&ref_set, peer->lane->pending_wb_refs[j])) {
                            need_drain = 1;
                            break;
                        }
                    }
                }
            }
            os_unfair_lock_unlock(&peer->lane->wb_refs_lock);
        }
        if (need_drain) {
            uint64_t t_d0 = g_frame_trace ? xsim_now_mono_us() : 0;
            drain_lane_writebacks(peer->lane);
            if (g_frame_trace) {
                wb_drain_us = xsim_us_diff(t_d0, xsim_now_mono_us());
            }
        }
    }
    uint64_t t_buf_in_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    uint16_t buf_slots[MAX_TRACKED_BUFFERS];
    size_t buf_slot_count = 0;
    if (active_tracked_bufs > 0u) {
        os_unfair_lock_lock(&g_metal_lock);
        for (size_t i = 0; i < g_max_tracked_buf_slot; ++i) {
            if (tracked_buffers[i].active &&
                tracked_buffers[i].process_ref == peer->process_ref &&
                (!refs_exact || ref_set_contains(&ref_set, tracked_buffers[i].buffer_ref))) {
                buf_slots[buf_slot_count++] = (uint16_t)i;
            }
        }
        os_unfair_lock_unlock(&g_metal_lock);
    }
    struct DirtyBufSlot {
        size_t slot_idx;
        size_t send_len;
        uint64_t h_lo;
        uint64_t h_hi;
    };
    struct DirtyBufSlot dirty_bufs[MAX_TRACKED_BUFFERS];
    size_t dirty_count = 0;

    for (size_t si = 0; si < buf_slot_count; ++si) {
        struct TrackedBuffer *tb = &tracked_buffers[buf_slots[si]];
        if (!tb->active || tb->process_ref != peer->process_ref) continue;
        size_t send_len = tb->logical_len <= XSIM_MVH_MAX_INLINE_BYTES
            ? tb->logical_len
            : XSIM_MVH_MAX_INLINE_BYTES;
        uint64_t h_lo = 0, h_hi = 0;
        uint64_t t_h0 = g_frame_trace ? xsim_now_mono_us() : 0;
        hash_buffer_128((const uint8_t *)tb->addr, send_len, &h_lo, &h_hi);
        if (g_frame_trace) {
            buf_hash_us += xsim_us_diff(t_h0, xsim_now_mono_us());
        }
        if (tb->has_synced && tb->last_synced_len == (uint64_t)send_len &&
            tb->last_hash_lo == h_lo && tb->last_hash_hi == h_hi) {
            skipped_bufs++;
            continue;
        }
        if (!g_fast_mode &&
            __atomic_load_n(&sync_in_logs_written, __ATOMIC_RELAXED) < 64u &&
            __atomic_fetch_add(&sync_in_logs_written, 1u, __ATOMIC_RELAXED) < 64u) {
            size_t first_nz = send_len;
            size_t nz = (send_len && tb->addr)
                ? count_nonzero_bytes((const unsigned char *)tb->addr, send_len, &first_nz)
                : 0;
            printf("metal-sim-server sync_in seq=%llu bufferRef=%u bytes=%zu nz=%zu first_nz=%zu",
                   (unsigned long long)seq, (unsigned)tb->buffer_ref, send_len, nz, first_nz);
            if (nz > 0 && tb->addr && first_nz < send_len) {
                print_hex_prefix("nz_head", (const unsigned char *)tb->addr + first_nz,
                                 send_len - first_nz, 16);
            }
            printf("\n");
            fflush(0);
        }
        if (cfg_dump_dir && send_len > 0 && tb->addr &&
            __atomic_load_n(&sync_in_dumps_written, __ATOMIC_RELAXED) < 12u &&
            __atomic_fetch_add(&sync_in_dumps_written, 1u, __ATOMIC_RELAXED) < 12u) {
            char tag[64];
            snprintf(tag, sizeof(tag), "sync-in-buf%u", (unsigned)tb->buffer_ref);
            dump_blob(seq, 6, tag, tb->addr, send_len);
        }
        dirty_bufs[dirty_count++] = (struct DirtyBufSlot){ buf_slots[si], send_len, h_lo, h_hi };
    }

    size_t di = 0;
    while (di < dirty_count) {
        size_t batch_end = di;
        size_t batch_bytes = 4u;
        while (batch_end < dirty_count) {
            struct TrackedBuffer *tb = &tracked_buffers[dirty_bufs[batch_end].slot_idx];
            size_t actual_len = (dirty_bufs[batch_end].send_len && tb->addr)
                ? dirty_bufs[batch_end].send_len
                : 0u;
            size_t entry_bytes = 8u + actual_len;
            if (batch_end > di && entry_bytes > XSIM_MVH_MAX_INLINE_BYTES - batch_bytes) {
                break;
            }
            if (batch_end == di && entry_bytes > XSIM_MVH_MAX_INLINE_BYTES - batch_bytes) {
                batch_end++;
                break;
            }
            batch_bytes += entry_bytes;
            batch_end++;
        }

        size_t batch_cnt = batch_end - di;
        if (batch_cnt == 1u) {
            struct DirtyBufSlot *d = &dirty_bufs[di];
            struct TrackedBuffer *tb = &tracked_buffers[d->slot_idx];
            struct XsimMvhResp sresp;
            char ser_buf[256];
            size_t ser_len = 0;
            bytes_in += d->send_len;
            int src = vulkan_rpc_peer(peer, XSIM_MVH_OP_SYNC_BUFFER, peer->process_ref,
                                      (uint64_t)tb->buffer_ref, 0u, 0u,
                                      (d->send_len && tb->addr) ? XSIM_MVH_FLAG_INLINE_BYTES : 0u,
                                      -1, (d->send_len && tb->addr) ? tb->addr : 0, d->send_len,
                                      &sresp, ser_buf, sizeof(ser_buf) - 1, &ser_len);
            if (src == 0 && sresp.status == 0) {
                tb->last_hash_lo = d->h_lo;
                tb->last_hash_hi = d->h_hi;
                tb->last_synced_len = (uint64_t)d->send_len;
                tb->has_synced = 1;
                synced_bufs++;
            } else {
                ser_buf[ser_len] = 0;
                printf("metal-sim-server sync_in_error seq=%llu bufferRef=%u rc=%d status=%u msg=%s\n",
                       (unsigned long long)seq, (unsigned)tb->buffer_ref,
                       src, (unsigned)sresp.status, ser_len ? ser_buf : "<none>");
            }
        } else {
            int batch_owned = 0;
            unsigned char *batch_buf = acquire_lane_scratch(peer->lane, 1, batch_bytes, &batch_owned);
            if (!batch_buf) {
                printf("metal-sim-server sync_in_batch_oom seq=%llu count=%zu bytes=%zu\n",
                       (unsigned long long)seq, batch_cnt, batch_bytes);
                fflush(0);
            } else {
                uint32_t cnt32 = (uint32_t)batch_cnt;
                memcpy(batch_buf, &cnt32, 4u);
                size_t boff = 4u;
                for (size_t k = di; k < batch_end; ++k) {
                    struct TrackedBuffer *tb = &tracked_buffers[dirty_bufs[k].slot_idx];
                    uint32_t actual_len = (dirty_bufs[k].send_len && tb->addr)
                        ? (uint32_t)dirty_bufs[k].send_len
                        : 0u;
                    memcpy(batch_buf + boff, &tb->buffer_ref, 4u);
                    memcpy(batch_buf + boff + 4u, &actual_len, 4u);
                    boff += 8u;
                    if (actual_len > 0u) {
                        memcpy(batch_buf + boff, tb->addr, (size_t)actual_len);
                        boff += (size_t)actual_len;
                        bytes_in += (size_t)actual_len;
                    }
                }
                struct XsimMvhResp sresp;
                char ser_buf[256];
                size_t ser_len = 0;
                int src = vulkan_rpc_peer(peer, XSIM_MVH_OP_SYNC_BUFFERS_BATCH, peer->process_ref,
                                          0u, 0u, 0u,
                                          XSIM_MVH_FLAG_INLINE_BYTES, -1, batch_buf, boff,
                                          &sresp, ser_buf, sizeof(ser_buf) - 1, &ser_len);
                if (batch_owned) free(batch_buf);
                if (src == 0 && sresp.status == 0) {
                    for (size_t k = di; k < batch_end; ++k) {
                        struct DirtyBufSlot *d = &dirty_bufs[k];
                        struct TrackedBuffer *tb = &tracked_buffers[d->slot_idx];
                        tb->last_hash_lo = d->h_lo;
                        tb->last_hash_hi = d->h_hi;
                        tb->last_synced_len = (uint64_t)d->send_len;
                        tb->has_synced = 1;
                        synced_bufs++;
                    }
                } else {
                    ser_buf[ser_len] = 0;
                    printf("metal-sim-server sync_in_batch_error seq=%llu count=%zu rc=%d status=%u msg=%s\n",
                           (unsigned long long)seq, batch_cnt,
                           src, (unsigned)sresp.status, ser_len ? ser_buf : "<none>");
                }
            }
        }
        di = batch_end;
    }
    uint64_t t_tex_in_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    if (g_frame_trace) {
        buf_in_us = xsim_us_diff(t_buf_in_0, t_tex_in_0);
    }

    uint16_t tex_slots[MAX_TRACKED_IOSURFACE_TEXTURES];
    size_t tex_slot_count = 0;
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < g_max_iosurface_slot; ++i) {
        if (tracked_iosurface_textures[i].active &&
            tracked_iosurface_textures[i].process_ref == peer->process_ref &&
            tracked_iosurface_textures[i].surface) {
            tex_slots[tex_slot_count++] = (uint16_t)i;
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    for (size_t si = 0; si < tex_slot_count; ++si) {
        struct TrackedIosurfaceTexture *ti = &tracked_iosurface_textures[tex_slots[si]];
        if (!ti->active || ti->process_ref != peer->process_ref || !ti->surface) continue;
        uint32_t cur_seed = IOSurfaceGetSeed(ti->surface);
        if (ti->synced_once && cur_seed == ti->last_seed) continue;
        if (ti->gpu_shared && ti->iosurface_id != 0 &&
            gpu_surface_seed_matches(ti->iosurface_id, cur_seed)) {
            ti->last_seed = cur_seed;
            ti->synced_once = 1;
            skipped_iosurfaces++;
            continue;
        }
        if (ti->width == 0 || ti->height == 0 || ti->bytes_per_row == 0 ||
            ti->height > SIZE_MAX / (size_t)ti->bytes_per_row) {
            ti->synced_once = 1;
            ti->last_seed = cur_seed;
            continue;
        }
        size_t copy_bytes = (size_t)ti->height * (size_t)ti->bytes_per_row;
        if ((ti->alloc_size > 0 && copy_bytes > (size_t)ti->alloc_size) ||
            copy_bytes > XSIM_MVH_MAX_INLINE_BYTES - 92u) {
            printf("metal-sim-server iosurface_sync_in_error seq=%llu tex=%u reason=size_bounds bytes=%zu alloc=%lu\n",
                   (unsigned long long)seq, (unsigned)ti->texture_ref, copy_bytes, ti->alloc_size);
            fflush(0);
            continue;
        }
        if (IOSurfaceLock(ti->surface, 1u, 0) != 0) {
            printf("metal-sim-server iosurface_sync_in_error seq=%llu tex=%u reason=lock_failed\n",
                   (unsigned long long)seq, (unsigned)ti->texture_ref);
            fflush(0);
            continue;
        }
        const unsigned char *base = (const unsigned char *)IOSurfaceGetBaseAddress(ti->surface);
        if (base) base += ti->plane_offset;
        if (base && !ti->synced_once && cur_seed == ti->last_seed &&
            !has_any_nonzero_byte(base, copy_bytes)) {
            IOSurfaceUnlock(ti->surface, 1u, 0);
            ti->last_seed = cur_seed;
            ti->synced_once = 1;
            skipped_iosurfaces++;
            continue;
        }
        size_t first_nz = copy_bytes;
        size_t nz = (!g_fast_mode && base) ? count_nonzero_bytes(base, copy_bytes, &first_nz) : 0;
        if (base && (g_fast_mode || cur_seed != ti->last_seed || nz > 0)) {
            unsigned char cmd92[92];
            uint32_t op2 = 2u;
            uint32_t total2 = (uint32_t)(92u + copy_bytes);
            uint64_t zero64 = 0u;
            uint64_t w64 = (uint64_t)ti->width;
            uint64_t h64 = (uint64_t)ti->height;
            uint64_t d64 = 1u;
            uint64_t bpr64 = (uint64_t)ti->bytes_per_row;
            uint64_t bpi64 = (uint64_t)copy_bytes;
            memcpy(cmd92 + 0, &op2, 4);
            memcpy(cmd92 + 4, &total2, 4);
            memcpy(cmd92 + 8, &ti->texture_ref, 4);
            memcpy(cmd92 + 12, &zero64, 8);
            memcpy(cmd92 + 20, &zero64, 8);
            memcpy(cmd92 + 28, &zero64, 8);
            memcpy(cmd92 + 36, &w64, 8);
            memcpy(cmd92 + 44, &h64, 8);
            memcpy(cmd92 + 52, &d64, 8);
            memcpy(cmd92 + 60, &zero64, 8);
            memcpy(cmd92 + 68, &zero64, 8);
            memcpy(cmd92 + 76, &bpr64, 8);
            memcpy(cmd92 + 84, &bpi64, 8);
            struct XsimMvhResp sresp;
            char ser_buf[256];
            size_t ser_len = 0;
            bytes_in += copy_bytes;
            int src = -1;
            int used_shm_fd = 0;
            if (copy_bytes >= 65536u) {
                if (!ti->shm_open_tried) {
                    ti->shm_open_tried = 1;
                    struct xsim_surface_memory smem;
                    memset(&smem, 0, sizeof(smem));
                    if (xsim_iosurface_copy_memory(ti->surface, &smem) == 0 &&
                        smem.name[0] != '\0' &&
                        (uint64_t)smem.pixel_offset + ti->plane_offset <= smem.mapping_bytes) {
                        int sfd = shm_open(smem.name, DARWIN_O_RDONLY, 0);
                        if (sfd >= 0) {
                            ti->shm_fd = sfd;
                            ti->shm_pixel_offset = (uint64_t)smem.pixel_offset + ti->plane_offset;
                            ti->shm_mapping_bytes = smem.mapping_bytes;
                        }
                    }
                }
                if (ti->shm_fd >= 0 &&
                    (uint64_t)copy_bytes <= ti->shm_mapping_bytes - ti->shm_pixel_offset) {
                    src = vulkan_rpc_peer(peer, XSIM_MVH_OP_REPLACE_REGION, peer->process_ref,
                                          (uint64_t)ti->texture_ref,
                                          ti->shm_pixel_offset,
                                          (uint64_t)copy_bytes,
                                          XSIM_MVH_FLAG_HAS_SHMEM_FD, ti->shm_fd,
                                          cmd92, sizeof(cmd92),
                                          &sresp, ser_buf, sizeof(ser_buf) - 1, &ser_len);
                    used_shm_fd = 1;
                }
            }
            if (!used_shm_fd) {
                src = vulkan_rpc_peer_2part(peer, XSIM_MVH_OP_REPLACE_REGION, peer->process_ref,
                                            (uint64_t)ti->texture_ref, 0u, 0u,
                                            XSIM_MVH_FLAG_INLINE_BYTES, -1,
                                            cmd92, sizeof(cmd92),
                                            base, copy_bytes,
                                            &sresp, ser_buf, sizeof(ser_buf) - 1, &ser_len);
            }
            if (src == 0 && sresp.status == 0) {
                if (!g_fast_mode && used_shm_fd) {
                    static unsigned g_iosurface_shm_fd_logs = 0;
                    if (__atomic_load_n(&g_iosurface_shm_fd_logs, __ATOMIC_RELAXED) < 4u &&
                        __atomic_fetch_add(&g_iosurface_shm_fd_logs, 1u, __ATOMIC_RELAXED) < 4u) {
                        printf("metal-sim-server iosurface_shm_fd seq=%llu tex=%u bytes=%zu offset=%llu\n",
                               (unsigned long long)seq, (unsigned)ti->texture_ref,
                               copy_bytes, (unsigned long long)ti->shm_pixel_offset);
                        fflush(0);
                    }
                }
                xsim_iosurface_set_gpu_dirty(ti->surface, 0u);
                if (ti->gpu_shared && ti->iosurface_id != 0) {
                    gpu_surface_seed_set(ti->iosurface_id, cur_seed);
                }
                if (!g_fast_mode) {
                    printf("metal-sim-server iosurface_sync_in seq=%llu tex=%u bytes=%zu nz=%zu first_nz=%zu seed=%u\n",
                           (unsigned long long)seq, (unsigned)ti->texture_ref, copy_bytes, nz, first_nz,
                           (unsigned)cur_seed);
                    fflush(0);
                }
            } else {
                ser_buf[ser_len] = 0;
                printf("metal-sim-server iosurface_sync_in_error seq=%llu tex=%u rc=%d status=%u msg=%s\n",
                       (unsigned long long)seq, (unsigned)ti->texture_ref, src,
                       (unsigned)sresp.status, ser_len ? ser_buf : "<none>");
                fflush(0);
            }
        }
        IOSurfaceUnlock(ti->surface, 1u, 0);
        ti->last_seed = cur_seed;
        ti->synced_once = 1;
    }
    uint64_t t_pack_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    if (g_frame_trace) {
        tex_in_us = xsim_us_diff(t_tex_in_0, t_pack_0);
    }

    size_t total_pack_len = 0;
    int pack_ok = 1;
    const void *seg_ptrs_stack[128];
    size_t seg_lens_stack[128];
    const void **seg_ptrs = seg_ptrs_stack;
    size_t *seg_lens = seg_lens_stack;
    int seg_cache_heap = 0;
    if (seg_count > 128u) {
        seg_ptrs = (const void **)malloc(seg_count * sizeof(*seg_ptrs));
        seg_lens = (size_t *)malloc(seg_count * sizeof(*seg_lens));
        if (!seg_ptrs || !seg_lens) {
            free((void *)seg_ptrs);
            free(seg_lens);
            seg_ptrs = 0;
            seg_lens = 0;
            pack_ok = 0;
        } else {
            seg_cache_heap = 1;
        }
    }
    if (pack_ok) {
        for (size_t i = 0; i < seg_count; ++i) {
            size_t seg_len = 0;
            const void *seg_ptr = xpc_array_get_data(segments, i, &seg_len);
            size_t send_len = compute_segment_send_len((const unsigned char *)seg_ptr, seg_len);
            if (send_len > XSIM_MVH_MAX_INLINE_BYTES ||
                4u + send_len > XSIM_MVH_MAX_INLINE_BYTES - total_pack_len) {
                pack_ok = 0;
                break;
            }
            seg_ptrs[i] = seg_ptr;
            seg_lens[i] = send_len;
            total_pack_len += 4u + send_len;
        }
    }

    unsigned char *pack_buf = 0;
    int pack_buf_owned = 0;
    if (pack_ok && total_pack_len > 0) {
        pack_buf = acquire_lane_scratch(peer->lane, 1, total_pack_len, &pack_buf_owned);
        if (!pack_buf) {
            pack_ok = 0;
        } else {
            size_t pack_off = 0;
            for (size_t i = 0; i < seg_count; ++i) {
                const void *seg_ptr = seg_ptrs[i];
                size_t send_len = seg_lens[i];
                if (4u + send_len > total_pack_len - pack_off) {
                    pack_ok = 0;
                    break;
                }
                uint32_t sl32 = (uint32_t)send_len;
                memcpy(pack_buf + pack_off, &sl32, 4);
                pack_off += 4u;
                if (send_len > 0 && seg_ptr) {
                    memcpy(pack_buf + pack_off, seg_ptr, send_len);
                    pack_off += send_len;
                }
            }
        }
    }
    if (seg_cache_heap) {
        free((void *)seg_ptrs);
        free(seg_lens);
    }
    uint64_t t_rpc_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    if (g_frame_trace) {
        pack_us = xsim_us_diff(t_pack_0, t_rpc_0);
    }

    struct XsimMvhResp submit_resp;
    memset(&submit_resp, 0, sizeof(submit_resp));
    submit_resp.status = 1;
    unsigned char out_pay[4096];
    size_t out_len = 0;
    int vulkan_rc = -1;
    times.submitted = xsim_now_mono_us();
    if (pack_ok) {
        uint32_t submit_flags = XSIM_MVH_FLAG_ASYNC_SHMEM_WRITEBACK |
                                (total_pack_len ? XSIM_MVH_FLAG_INLINE_BYTES : 0u);
        vulkan_rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_SUBMIT_COMMAND_BUFFER, peer->process_ref,
                                    cmd_queue, cmd_buf_ref, (uint64_t)seg_count,
                                    submit_flags,
                                    -1, pack_buf, total_pack_len,
                                    &submit_resp, out_pay, sizeof(out_pay), &out_len);
    }
    if (g_frame_trace) {
        rpc_us = xsim_us_diff(t_rpc_0, xsim_now_mono_us());
    }
    if (pack_buf && pack_buf_owned) {
        free(pack_buf);
    }

    uint64_t cb_status = 5u;
    uint64_t cb_error = 1u;
    struct AsyncWritebackBuf wb_list[MAX_ASYNC_WB_BUFS];
    size_t wb_count = 0;
    int has_cpu_wb = 0;
    int wb_overflow = 0;
    if (pack_ok && vulkan_rc == 0 && submit_resp.status == 0) {
        cb_status = submit_resp.value0;
        cb_error = submit_resp.value1;
        if (cb_status == 4u && out_len >= 4u) {
            size_t wcount = out_len / 4u;
            for (size_t wi = 0; wi < wcount; ++wi) {
                uint32_t wref = 0;
                memcpy(&wref, out_pay + wi * 4u, 4);
                if ((wref & XSIM_MVH_WRITTEN_LAZY_GPU_BIT) != 0u) {
                    uint32_t tref = wref & ~XSIM_MVH_WRITTEN_LAZY_GPU_BIT;
                    os_unfair_lock_lock(&g_metal_lock);
                    struct TrackedIosurfaceTexture *ti =
                        find_tracked_iosurface_texture_locked(peer->process_ref, tref);
                    os_unfair_lock_unlock(&g_metal_lock);
                    if (ti && ti->surface) {
                        xsim_iosurface_set_gpu_dirty(ti->surface, 1u);
                        ti->last_seed = IOSurfaceGetSeed(ti->surface);
                        ti->synced_once = 1;
                        if (ti->gpu_shared && ti->iosurface_id != 0) {
                            gpu_surface_seed_set(ti->iosurface_id, ti->last_seed);
                        }
                    }
                    continue;
                }
                if ((wref & (XSIM_MVH_WRITTEN_SHMEM_BUF_BIT | XSIM_MVH_WRITTEN_HOST_IMPORTED_BIT)) != 0u) {
                    struct AsyncWritebackBuf wb_cand;
                    memset(&wb_cand, 0, sizeof(wb_cand));
                    if ((wref & XSIM_MVH_WRITTEN_SHMEM_BUF_BIT) != 0u) {
                        has_cpu_wb = 1;
                    }
                    wb_cand.buf_ref = wref & ~(XSIM_MVH_WRITTEN_SHMEM_BUF_BIT | XSIM_MVH_WRITTEN_HOST_IMPORTED_BIT);
                    wb_cand.is_shmem = 1;
                    if (!wb_overflow && wb_count < MAX_ASYNC_WB_BUFS) {
                        wb_list[wb_count++] = wb_cand;
                    } else {
                        wb_overflow = 1;
                        uint64_t t_bo_0 = g_frame_trace ? xsim_now_mono_us() : 0;
                        sync_tracked_buffer_out(peer, peer->lane, 0, seq, peer->process_ref,
                                                &wb_cand, &bytes_out);
                        if (g_frame_trace) {
                            buf_out_us += xsim_us_diff(t_bo_0, xsim_now_mono_us());
                        }
                    }
                    continue;
                }
                struct AsyncWritebackBuf wb_cand;
                memset(&wb_cand, 0, sizeof(wb_cand));
                int has_tb = 0;
                os_unfair_lock_lock(&g_metal_lock);
                struct TrackedBuffer *tb = find_tracked_buffer_locked(peer->process_ref, wref);
                if (tb && tb->addr && tb->mapped_len && tb->logical_len) {
                    has_tb = 1;
                    wb_cand.slot_idx = (size_t)(tb - tracked_buffers);
                    wb_cand.buf_ref = wref;
                    wb_cand.addr = tb->addr;
                    wb_cand.mapped_len = tb->mapped_len;
                    wb_cand.logical_len = tb->logical_len;
                }
                struct TrackedIosurfaceTexture *ti = !has_tb
                    ? find_tracked_iosurface_texture_locked(peer->process_ref, wref)
                    : 0;
                os_unfair_lock_unlock(&g_metal_lock);
                if (!has_tb) {
                    if (!ti || !ti->surface) {
                        continue;
                    }
                    if (ti->width == 0 || ti->height == 0 || ti->bytes_per_row == 0 ||
                        ti->height > SIZE_MAX / (size_t)ti->bytes_per_row) {
                        continue;
                    }
                    size_t want_bytes = (size_t)ti->height * (size_t)ti->bytes_per_row;
                    if (want_bytes == 0 || (ti->alloc_size > 0 && want_bytes > (size_t)ti->alloc_size) ||
                        want_bytes > XSIM_MVH_MAX_RESP_PAYLOAD) {
                        printf("metal-sim-server iosurface_writeback_error seq=%llu tex=%u reason=size_bounds want=%zu alloc=%lu\n",
                               (unsigned long long)seq, (unsigned)ti->texture_ref, want_bytes, ti->alloc_size);
                        fflush(0);
                        continue;
                    }
                    int tmp_tex_owned = 0;
                    unsigned char *tmp_tex = acquire_lane_scratch(peer->lane, 0, want_bytes, &tmp_tex_owned);
                    if (!tmp_tex) {
                        printf("metal-sim-server iosurface_writeback_error seq=%llu tex=%u reason=oom want=%zu\n",
                               (unsigned long long)seq, (unsigned)ti->texture_ref, want_bytes);
                        fflush(0);
                        continue;
                    }
                    unsigned char cmd92[92];
                    uint32_t op5 = 5u;
                    uint32_t total5 = 92u;
                    uint64_t zero64 = 0u;
                    uint64_t w64 = (uint64_t)ti->width;
                    uint64_t h64 = (uint64_t)ti->height;
                    uint64_t d64 = 1u;
                    uint64_t bpr64 = (uint64_t)ti->bytes_per_row;
                    uint64_t bpi64 = (uint64_t)want_bytes;
                    memcpy(cmd92 + 0, &op5, 4);
                    memcpy(cmd92 + 4, &total5, 4);
                    memcpy(cmd92 + 8, &ti->texture_ref, 4);
                    memcpy(cmd92 + 12, &zero64, 8);
                    memcpy(cmd92 + 20, &zero64, 8);
                    memcpy(cmd92 + 28, &zero64, 8);
                    memcpy(cmd92 + 36, &w64, 8);
                    memcpy(cmd92 + 44, &h64, 8);
                    memcpy(cmd92 + 52, &d64, 8);
                    memcpy(cmd92 + 60, &zero64, 8);
                    memcpy(cmd92 + 68, &zero64, 8);
                    memcpy(cmd92 + 76, &bpr64, 8);
                    memcpy(cmd92 + 84, &bpi64, 8);
                    struct XsimMvhResp rresp;
                    memset(&rresp, 0, sizeof(rresp));
                    size_t read_len = 0;
                    uint64_t t_rb_0 = g_frame_trace ? xsim_now_mono_us() : 0;
                    int rrc = vulkan_rpc_peer(peer, XSIM_MVH_OP_GET_BYTES, peer->process_ref,
                                              (uint64_t)want_bytes, 0u, 0u,
                                              XSIM_MVH_FLAG_INLINE_BYTES, -1,
                                              cmd92, sizeof(cmd92),
                                              &rresp, tmp_tex, want_bytes, &read_len);
                    if (g_frame_trace) {
                        readback_us += xsim_us_diff(t_rb_0, xsim_now_mono_us());
                    }
                    if (rrc == 0 && rresp.status == 0 && rresp.payload_len == read_len &&
                        read_len > 0 && read_len <= want_bytes) {
                        bytes_out += read_len;
                        uint64_t t_io_0 = g_frame_trace ? xsim_now_mono_us() : 0;
                        int lrc = IOSurfaceLock(ti->surface, 0u, 0);
                        void *base = (lrc == 0) ? IOSurfaceGetBaseAddress(ti->surface) : 0;
                        if (base) {
                            memcpy((unsigned char *)base + ti->plane_offset, tmp_tex, read_len);
                        }
                        if (lrc == 0) {
                            IOSurfaceUnlock(ti->surface, 0u, 0);
                        }
                        if (g_frame_trace) {
                            iosurface_copy_us += xsim_us_diff(t_io_0, xsim_now_mono_us());
                        }
                        if (lrc != 0 || !base) {
                            printf("metal-sim-server iosurface_writeback_error seq=%llu tex=%u reason=surface_lock lrc=%d base=%d\n",
                                   (unsigned long long)seq, (unsigned)ti->texture_ref, lrc, base != 0);
                            fflush(0);
                            if (tmp_tex_owned) free(tmp_tex);
                            continue;
                        }
                        ti->last_seed = IOSurfaceGetSeed(ti->surface);
                        ti->synced_once = 1;
                        if (ti->gpu_shared && ti->iosurface_id != 0) {
                            gpu_surface_seed_set(ti->iosurface_id, ti->last_seed);
                        }
                        if (!g_fast_mode) {
                            size_t first_nz = read_len;
                            size_t nz = count_nonzero_bytes(tmp_tex, read_len, &first_nz);
                            printf("metal-sim-server iosurface_writeback seq=%llu tex=%u width=%lu height=%lu bpr=%lu fmt=0x%08x bytes=%zu nz=%zu first_nz=%zu",
                                   (unsigned long long)seq, (unsigned)ti->texture_ref,
                                   ti->width, ti->height, ti->bytes_per_row,
                                   (unsigned)ti->pixel_format, read_len, nz, first_nz);
                            if (nz > 0 && first_nz < read_len) {
                                print_hex_prefix("nz_head", tmp_tex + first_nz, read_len - first_nz, 16);
                            }
                            printf("\n");
                            fflush(0);
                            if (cfg_dump_dir && nz > 0 &&
                                __atomic_load_n(&iosurface_wb_dumps_written, __ATOMIC_RELAXED) < 6u &&
                                __atomic_fetch_add(&iosurface_wb_dumps_written, 1u, __ATOMIC_RELAXED) < 6u) {
                                char tag[64];
                                snprintf(tag, sizeof(tag), "iosurface-wb-tex%u", (unsigned)ti->texture_ref);
                                dump_blob(seq, 6, tag, tmp_tex, read_len);
                            }
                        } else if (cfg_dump_dir &&
                                   __atomic_load_n(&iosurface_wb_dumps_written, __ATOMIC_RELAXED) < 6u &&
                                   __atomic_fetch_add(&iosurface_wb_dumps_written, 1u, __ATOMIC_RELAXED) < 6u) {
                            char tag[64];
                            snprintf(tag, sizeof(tag), "iosurface-wb-tex%u", (unsigned)ti->texture_ref);
                            dump_blob(seq, 6, tag, tmp_tex, read_len);
                        }
                    } else {
                        printf("metal-sim-server iosurface_writeback_error seq=%llu tex=%u rc=%d status=%u read_len=%zu want=%zu\n",
                               (unsigned long long)seq, (unsigned)ti->texture_ref,
                               rrc, (unsigned)rresp.status, read_len, want_bytes);
                        fflush(0);
                    }
                    if (tmp_tex_owned) free(tmp_tex);
                    continue;
                }
                if (!wb_overflow && wb_count < MAX_ASYNC_WB_BUFS) {
                    has_cpu_wb = 1;
                    wb_list[wb_count++] = wb_cand;
                } else {
                    wb_overflow = 1;
                    uint64_t t_bo_0 = g_frame_trace ? xsim_now_mono_us() : 0;
                    sync_tracked_buffer_out(peer, peer->lane, 0, seq, peer->process_ref,
                                            &wb_cand, &bytes_out);
                    if (g_frame_trace) {
                        buf_out_us += xsim_us_diff(t_bo_0, xsim_now_mono_us());
                    }
                }
            }
        }
    } else {
        cb_status = 5u;
        cb_error = 1u;
        char err_msg[512];
        err_msg[0] = 0;
        if (pack_ok && vulkan_rc == 0 && out_len > 0) {
            size_t copy_len = out_len < sizeof(err_msg) - 1 ? out_len : sizeof(err_msg) - 1;
            memcpy(err_msg, out_pay, copy_len);
            err_msg[copy_len] = 0;
        }
        printf("metal-sim-server submit_error seq=%llu commandBufferRef=%llu pack_ok=%d rc=%d rpc_status=%u msg=%s\n",
               (unsigned long long)seq, (unsigned long long)cmd_buf_ref,
               pack_ok, vulkan_rc, (unsigned)submit_resp.status,
               err_msg[0] ? err_msg : "<none>");
    }

    struct Peer *target_peer = find_main_peer_for_process(peer->process_ref);
    if (!target_peer || !target_peer->connection) {
        target_peer = peer;
    }
    int sent_100_101 = (target_peer && target_peer->connection) ? 1 : 0;
    int queued_async_wb = 0;
    if (!wb_overflow && peer->lane && peer->lane->writeback_queue && sent_100_101) {
        struct AsyncWritebackJob *job = calloc(1, sizeof(*job));
        if (job) {
            job->lane = peer->lane;
            job->conn = xpc_retain(target_peer->connection);
            job->seq = seq;
            job->process_ref = peer->process_ref;
            job->cmd_buf_ref = cmd_buf_ref;
            job->cb_status = cb_status;
            job->cb_error = cb_error;
            job->times = times;
            job->client_pid = peer->client_pid;
            job->count = wb_count;
            if (wb_count > 0u) {
                memcpy(job->bufs, wb_list, wb_count * sizeof(wb_list[0]));
                job->send_100 = 0;
                job->counted_wb = has_cpu_wb ? 1 : 0;
                uint64_t t_st_0 = g_frame_trace ? xsim_now_mono_us() : 0;
                int ok100 = send_command_buffer_status_msg(target_peer->connection, 100u,
                                                           cmd_buf_ref, 3u, 0u, times);
                if (g_frame_trace) {
                    status_us = xsim_us_diff(t_st_0, xsim_now_mono_us());
                }
                sent_100_101 = ok100 ? 1 : 0;
                if (has_cpu_wb) {
                    os_unfair_lock_lock(&peer->lane->wb_refs_lock);
                    if (!peer->lane->pending_wb_refs_overflow) {
                        for (size_t k = 0; k < wb_count; ++k) {
                            uint32_t r = wb_list[k].buf_ref;
                            if (r == 0u) continue;
                            int seen = 0;
                            for (uint32_t j = 0; j < peer->lane->pending_wb_ref_count; ++j) {
                                if (peer->lane->pending_wb_refs[j] == r) {
                                    seen = 1;
                                    break;
                                }
                            }
                            if (!seen) {
                                if (peer->lane->pending_wb_ref_count < 64u) {
                                    peer->lane->pending_wb_refs[peer->lane->pending_wb_ref_count++] = r;
                                } else {
                                    peer->lane->pending_wb_refs_overflow = 1;
                                    break;
                                }
                            }
                        }
                    }
                    __atomic_add_fetch(&peer->lane->pending_writebacks, 1u, __ATOMIC_RELEASE);
                    os_unfair_lock_unlock(&peer->lane->wb_refs_lock);
                }
            } else {
                job->send_100 = 1;
                job->counted_wb = 0;
                uint64_t t_st_0 = g_frame_trace ? xsim_now_mono_us() : 0;
                __atomic_add_fetch(&peer->lane->pending_lane_jobs, 1u, __ATOMIC_RELEASE);
                dispatch_async_f(peer->lane->writeback_queue, job, run_async_writeback);
                if (g_frame_trace) {
                    status_us = xsim_us_diff(t_st_0, xsim_now_mono_us());
                }
                queued_async_wb = 1;
            }
            if (!queued_async_wb) {
                __atomic_add_fetch(&peer->lane->pending_lane_jobs, 1u, __ATOMIC_RELEASE);
                dispatch_async_f(peer->lane->writeback_queue, job, run_async_writeback);
                wb_async = wb_count;
                queued_async_wb = 1;
            }
        }
    }
    if (!queued_async_wb) {
        if (wb_count > 0u) {
            uint64_t t_bo_0 = g_frame_trace ? xsim_now_mono_us() : 0;
            for (size_t k = 0; k < wb_count; ++k) {
                sync_tracked_buffer_out(peer, peer->lane, 0, seq, peer->process_ref,
                                        &wb_list[k], &bytes_out);
            }
            if (g_frame_trace) {
                buf_out_us += xsim_us_diff(t_bo_0, xsim_now_mono_us());
            }
        }
        uint64_t t_st_0 = g_frame_trace ? xsim_now_mono_us() : 0;
        if (sent_100_101) {
            int ok100 = send_command_buffer_status_msg(target_peer->connection, 100u, cmd_buf_ref,
                                                       3u, 0u, times);
            int ok101 = send_command_buffer_status_msg(target_peer->connection, 101u, cmd_buf_ref,
                                                       cb_status, cb_error, times);
            sent_100_101 = (ok100 && ok101) ? 1 : 0;
        }
        if (g_frame_trace) {
            status_us = xsim_us_diff(t_st_0, xsim_now_mono_us());
        }
    }

    if (!g_fast_mode || vulkan_rc != 0 || cb_status != 4u || cb_error != 0u) {
        printf("metal-sim-server submit seq=%llu commandBufferRef=%llu commandQueue=%llu segments=%zu synced_bufs=%d vulkan_rc=%d status=%llu error=%llu sent_100_101=%d skipped_bufs=%d\n",
               (unsigned long long)seq,
               (unsigned long long)cmd_buf_ref,
               (unsigned long long)cmd_queue,
               seg_count,
               synced_bufs,
               vulkan_rc,
               (unsigned long long)cb_status,
               (unsigned long long)cb_error,
               sent_100_101,
               skipped_bufs);
    }
    if (g_frame_trace) {
        uint64_t t_end = xsim_now_mono_us();
        uint64_t ts_wall_us = xsim_now_wall_us();
        uint64_t sync_in_us = buf_in_us + tex_in_us;
        uint64_t total_us = xsim_us_diff(t_total_0, t_end);
        printf("FRAME_TRACE metal_sim ts_wall_us=%llu seq=%llu peer=%llu client_pid=%d cb_ref=%llu queue=%llu segs=%zu synced_bufs=%d skipped_bufs=%d skipped_iosurfaces=%d buf_hash_us=%llu buf_in_us=%llu tex_in_us=%llu sync_in_us=%llu pack_us=%llu rpc_us=%llu readback_us=%llu iosurface_copy_us=%llu buf_out_us=%llu wb_drain_us=%llu wb_async=%zu refs_exact=%d status_us=%llu total_us=%llu bytes_in=%zu seg_bytes=%zu bytes_out=%zu status=%llu\n",
               (unsigned long long)ts_wall_us,
               (unsigned long long)seq,
               (unsigned long long)peer->id,
               peer->client_pid,
               (unsigned long long)cmd_buf_ref,
               (unsigned long long)cmd_queue,
               seg_count,
               synced_bufs,
               skipped_bufs,
               skipped_iosurfaces,
               (unsigned long long)buf_hash_us,
               (unsigned long long)buf_in_us,
               (unsigned long long)tex_in_us,
               (unsigned long long)sync_in_us,
               (unsigned long long)pack_us,
               (unsigned long long)rpc_us,
               (unsigned long long)readback_us,
               (unsigned long long)iosurface_copy_us,
               (unsigned long long)buf_out_us,
               (unsigned long long)wb_drain_us,
               wb_async,
               refs_exact,
               (unsigned long long)status_us,
               (unsigned long long)total_us,
               bytes_in,
               total_pack_len,
               bytes_out,
               (unsigned long long)cb_status);
        fflush(0);
    }
    maybe_flush();
}

struct CompileJob {
    struct Peer client;
    uint64_t seq;
    uint64_t type;
    xpc_object_t event, reply;
    void *group;
    dispatch_queue_t origin;
};

static void run_compile(void *context)
{
    struct CompileJob *job = context;
    if (job->type == 15)
        handle_vulkan_new_function(&job->client, job->seq, job->event, job->reply);
    else
        handle_vulkan_dispatch(&job->client, job->seq, job->event, job->reply);
    maybe_flush();
    xpc_connection_send_message(job->client.connection, job->reply);
    xpc_release(job->reply);
    xpc_release(job->event);
    /* Finalization can drain this group. Drop the last connection reference on
     * the originating queue so the worker never waits for itself. */
    dispatch_async_f(job->origin, job->client.connection, xpc_release);
    dispatch_group_leave(job->group);
    free(job);
}

static int is_compile_request(uint64_t type, xpc_object_t event)
{
    if (type == 15) return 1;
    if (type != 12) return 0;
    size_t length = 0;
    const unsigned char *bytes = xpc_dictionary_get_data(event, "command", &length);
    if (!bytes || length < 4) return 0;
    uint32_t op = read_u32_le(bytes);
    return op == 11u || op == 14u;
}

static int enqueue_compile(struct Peer *peer, uint64_t seq, uint64_t type,
                           xpc_object_t event, xpc_object_t reply)
{
    struct ClientLane *lane = peer->lane;
    if (!lane || !peer->process_ref || !is_compile_request(type, event)) return 0;
    /* Only the serial PID queue submits work. Bound retained IR per PID and
     * finish function creation before any pipeline that may refer to it. */
    if (lane->compile_type != type || lane->compile_batch == COMPILE_WORKERS) {
        drain_compiles(lane);
        lane->compile_batch = 0;
        lane->compile_type = type;
    }
    unsigned index = __atomic_fetch_add(&next_compile_worker, 1u, __ATOMIC_RELAXED) % COMPILE_WORKERS;
    struct CompileWorker *worker = &compile_workers[index];
    struct CompileJob *job = worker->queue && lane->compile_group ? calloc(1, sizeof(*job)) : 0;
    if (!job) {
        drain_compiles(lane);
        return 0; /* Use the existing synchronous implementation. */
    }
    job->client.connection = xpc_retain(peer->connection);
    job->client.process_ref = peer->process_ref;
    job->client.compile_fd = &worker->fd;
    job->seq = seq;
    job->type = type;
    job->event = xpc_retain(event);
    job->reply = reply;
    job->group = lane->compile_group;
    job->origin = lane->queue;
    lane->compile_batch++;
    dispatch_group_enter(job->group);
    dispatch_async_f(worker->queue, job, run_compile);
    return 1;
}

static int is_event_request(xpc_object_t event)
{
    size_t cmd_len = 0;
    const void *cmd = xpc_dictionary_get_data(event, "command", &cmd_len);
    return cmd && cmd_len >= 12u && read_u32_le(cmd) == 29u;
}

/* An app that misses an answer fails later and elsewhere, so name each unknown message once. */
static int first_unknown_message(uint64_t msg_type)
{
    static uint64_t seen;
    uint64_t bit = 1ULL << (msg_type & 63u);
    return !(__atomic_fetch_or(&seen, bit, __ATOMIC_RELAXED) & bit);
}

static void handle_peer_event(struct Peer *peer, xpc_object_t event)
{
    uint64_t seq = __atomic_add_fetch(&next_message_seq, 1ULL, __ATOMIC_RELAXED);
    const void *type = event ? xpc_get_type(event) : 0;
    if (type != &_xpc_type_dictionary) {
        char *desc = event ? xpc_copy_description(event) : 0;
        printf("metal-sim-server peer_event seq=%llu peer=%llu type=%p desc=%s\n",
               (unsigned long long)seq, (unsigned long long)peer->id, type,
               desc ? desc : "<null>");
        fflush(0);
        if (desc) free(desc);
        if (type == &_xpc_type_error) {
            release_peer_process(peer, seq);
        }
        return;
    }

    int has_msg_type = xpc_dictionary_get_value(event, "messageType") != 0;
    uint64_t msg_type = xpc_dictionary_get_uint64(event, "messageType");
    uint64_t conn_type = xpc_dictionary_get_uint64(event, "connectionType");
    uint64_t in_pref = xpc_dictionary_get_uint64(event, "processRef");
    uint64_t in_ver = xpc_dictionary_get_uint64(event, "version");

    if (!g_fast_mode) {
        printf("metal-sim-server recv seq=%llu peer=%llu client_pid=%d has_messageType=%d messageType=%llu connectionType=%llu in_processRef=%llu in_version=%llu\n",
               (unsigned long long)seq, (unsigned long long)peer->id,
               xpc_connection_get_pid(peer->connection),
               has_msg_type, (unsigned long long)msg_type,
               (unsigned long long)conn_type, (unsigned long long)in_pref,
               (unsigned long long)in_ver);
        maybe_flush();
    }

    if (!g_fast_mode || cfg_dump_dir) {
        inspect_request_fields(seq, msg_type, event,
                               vulkan_fd >= 0 && has_msg_type && (msg_type == 1 || msg_type == 10));
    }

    if (has_msg_type && msg_type == 14) {
        drain_compiles(peer->lane);
        handle_delete_object(peer, seq, event);
        return;
    }
    if (vulkan_fd >= 0 && has_msg_type && msg_type == 6) {
        drain_compiles(peer->lane);
        handle_vulkan_submit_command_buffer(peer, seq, event);
        return;
    }

    xpc_object_t reply = xpc_dictionary_create_reply(event);
    if (!reply) {
        printf("metal-sim-server no_reply_port seq=%llu messageType=%llu\n",
               (unsigned long long)seq, (unsigned long long)msg_type);
        fflush(0);
        return;
    }

    if (vulkan_fd >= 0 && has_msg_type && (msg_type == 15 || msg_type == 12) &&
        enqueue_compile(peer, seq, msg_type, event, reply)) return;

    if (has_msg_type && msg_type == 0) {
        drain_compiles(peer->lane);
        handle_handshake(peer, seq, conn_type, in_pref, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 1) {
        handle_vulkan_new_buffer(peer, seq, event, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 7) {
        handle_vulkan_new_command_queue(peer, seq, event, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && (msg_type == 8 || msg_type == 9)) {
        handle_vulkan_object_command(peer, seq, msg_type, 0, event, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 10) {
        handle_vulkan_get_bytes(peer, seq, event, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 12) {
        handle_vulkan_dispatch(peer, seq, event, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 13) {
        handle_vulkan_new_iosurface_texture(peer, seq, event, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 15) {
        handle_vulkan_new_function(peer, seq, event, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 16 && is_event_request(event)) {
        size_t cmd_len = 0;
        const void *cmd = xpc_dictionary_get_data(event, "command", &cmd_len);
        handle_event_command(peer, seq, cmd, cmd_len, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 17) {
        handle_new_event_handle(peer, seq, event, reply);
    } else if (vulkan_fd >= 0 && has_msg_type && msg_type == 18) {
        handle_new_event_with_handle(peer, seq, event, reply);
    } else if (vulkan_fd >= 0) {
        if (has_msg_type && (msg_type == 16 || msg_type == 21 || msg_type == 51)) {
            xpc_dictionary_set_string(reply, "error", "Unsupported in Step 3b Vulkan host");
            printf("metal-sim-server reply seq=%llu messageType=%llu unsupported_error_set=1\n",
                   (unsigned long long)seq, (unsigned long long)msg_type);
        } else if (!g_fast_mode || first_unknown_message(msg_type)) {
            printf("metal-sim-server reply seq=%llu messageType=%llu minimal_empty_reply=1\n",
                   (unsigned long long)seq, (unsigned long long)msg_type);
        }
    } else {
        /* Truthful minimal reply: never set fatalError, never fake GPU execution results. */
        if (has_msg_type && (msg_type == 1 || msg_type == 7 || msg_type == 10 ||
                             msg_type == 12 || msg_type == 13 || msg_type == 15)) {
            xpc_dictionary_set_string(reply, "error", "Unsupported in Step 2 trace server");
            printf("metal-sim-server reply seq=%llu messageType=%llu unsupported_error_set=1\n",
                   (unsigned long long)seq, (unsigned long long)msg_type);
        } else if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu messageType=%llu minimal_empty_reply=1\n",
                   (unsigned long long)seq, (unsigned long long)msg_type);
        }
    }
    maybe_flush();
    xpc_connection_send_message(peer->connection, reply);
    xpc_release(reply);
}

static void usage(void)
{
    printf("Usage: metal-sim-server [--service NAME] [--version N] [--feature-profile N] [--dump-dir DIR] [--vulkan-socket PATH] [--fast] [--frame-trace]\n");
    fflush(0);
}

int main(int argc, char **argv)
{
    const char *fast_env = getenv("XSIM_METAL_SERVER_FAST");
    if (fast_env && !strcmp(fast_env, "1")) {
        g_fast_mode = 1;
    }
    const char *trace_env = getenv("XSIM_FRAME_TRACE");
    if (trace_env && !strcmp(trace_env, "1")) {
        g_frame_trace = 1;
    }

    for (int i = 1; i < argc; ++i) {
        if (!strcmp(argv[i], "--service") && i + 1 < argc) {
            cfg_service = argv[++i];
        } else if (!strcmp(argv[i], "--version") && i + 1 < argc) {
            if (parse_u64(argv[++i], &cfg_version)) { usage(); return 2; }
        } else if (!strcmp(argv[i], "--feature-profile") && i + 1 < argc) {
            if (parse_u64(argv[++i], &cfg_feature_profile)) { usage(); return 2; }
        } else if (!strcmp(argv[i], "--dump-dir") && i + 1 < argc) {
            cfg_dump_dir = argv[++i];
        } else if (!strcmp(argv[i], "--vulkan-socket") && i + 1 < argc) {
            cfg_vulkan_socket = argv[++i];
        } else if (!strcmp(argv[i], "--fast")) {
            g_fast_mode = 1;
        } else if (!strcmp(argv[i], "--frame-trace")) {
            g_frame_trace = 1;
        } else {
            usage();
            return 2;
        }
    }

    if (g_fast_mode) {
        setvbuf(__stdoutp, g_fast_stdout_buf, 0, sizeof(g_fast_stdout_buf));
    }

    if (cfg_dump_dir) {
        if (mkdir(cfg_dump_dir, 0755) && *__error() != DARWIN_EEXIST) {
            printf("metal-sim-server mkdir_failed dir=%s errno=%d\n",
                   cfg_dump_dir, *__error());
            fflush(0);
            return 3;
        }
    }

    if (cfg_vulkan_socket) {
        if (connect_vulkan_host(cfg_vulkan_socket) != 0) {
            return 5;
        }
    }

    if (cfg_vulkan_socket) {
        for (unsigned i = 0; i < COMPILE_WORKERS; ++i) {
            compile_workers[i].fd = -1;
            compile_workers[i].queue = dispatch_queue_create("org.xsim.metal.compile", 0);
        }
    }
    dispatch_queue_t queue = dispatch_queue_create("org.xsim.metal.simulator", 0);
    xpc_connection_t listener = xpc_connection_create(0, queue);
    if (!listener) {
        printf("metal-sim-server xpc_connection_create failed\n");
        fflush(0);
        return 3;
    }
    xpc_object_t endpoint = xpc_endpoint_create(listener);
    if (!endpoint) {
        printf("metal-sim-server xpc_endpoint_create failed\n");
        fflush(0);
        return 3;
    }
    uint32_t port = xpc_endpoint_copy_listener_port_4sim(endpoint);
    uint32_t reg_ctx = 0;
    int ctx_rc = xsim_bootstrap_host_context(bootstrap_port, &reg_ctx);
    int reg_rc = ctx_rc ? ctx_rc : (port ? bootstrap_register(reg_ctx, cfg_service, port) : 4);
    printf("metal-sim-server registration pid=%d uid=%u euid=%u service=%s bootstrap_port=%u context=%u context_rc=%d listener_port=%u register_rc=%d\n",
           getpid(), getuid(), geteuid(), cfg_service, bootstrap_port,
           reg_ctx, ctx_rc, port, reg_rc);
    fflush(0);
    if (reg_ctx) mach_port_deallocate(mach_task_self_, reg_ctx);
    if (port) mach_port_deallocate(mach_task_self_, port);
    xpc_release(endpoint);
    if (reg_rc) return 4;

    xpc_connection_set_event_handler(listener, ^(xpc_object_t obj) {
        const void *type = obj ? xpc_get_type(obj) : 0;
        if (type != &_xpc_type_connection) {
            char *desc = obj ? xpc_copy_description(obj) : 0;
            printf("metal-sim-server listener_event type=%p desc=%s\n",
                   type, desc ? desc : "<null>");
            fflush(0);
            if (desc) free(desc);
            return;
        }
        struct Peer *peer = calloc(1, sizeof(*peer));
        if (!peer) {
            xpc_connection_cancel(obj);
            return;
        }
        peer->id = __atomic_add_fetch(&next_peer_id, 1ULL, __ATOMIC_RELAXED);
        peer->connection = obj;
        peer->client_pid = xpc_connection_get_pid(obj);
        peer->lane = acquire_client_lane(peer->client_pid);
        dispatch_queue_t target_q = (peer->lane && peer->lane->queue) ? peer->lane->queue : queue;
        if (!g_fast_mode) {
            printf("metal-sim-server peer_connected peer=%llu client_pid=%d\n",
                   (unsigned long long)peer->id, peer->client_pid);
            fflush(0);
        }
        xpc_connection_set_context(obj, peer);
        xpc_connection_set_finalizer_f(obj, finalize_peer);
        xpc_connection_set_target_queue(obj, target_q);
        xpc_connection_set_event_handler(obj, ^(xpc_object_t event) {
            handle_peer_event(peer, event);
        });
        xpc_connection_activate(obj);
    });
    xpc_connection_activate(listener);

    printf("metal-sim-server ready service=%s\n", cfg_service);
    fflush(0);
    dispatch_main();
}
