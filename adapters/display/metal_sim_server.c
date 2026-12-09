/* Minimal com.apple.metal.simulator Mach XPC handshake & trace service.
 * Registers via Darling's host bootstrap context, answers messageType = 0
 * handshakes truthfully (without faking GPU execution), and logs/dumps any
 * subsequent serialized commands, functionIR blobs, segments, or shmem. */
#include "xpc_abi.h"
#include "bootstrap_legacy.h"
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
extern const void *IOSurfaceLookupFromMachPort(uint32_t);
extern unsigned long IOSurfaceGetWidth(const void *);
extern unsigned long IOSurfaceGetHeight(const void *);
extern unsigned long IOSurfaceGetBytesPerRow(const void *);
extern unsigned long IOSurfaceGetBytesPerElement(const void *);
extern unsigned long IOSurfaceGetAllocSize(const void *);
extern uint32_t IOSurfaceGetPixelFormat(const void *);
extern uint32_t IOSurfaceGetID(const void *);
extern uint32_t IOSurfaceGetSeed(const void *);
extern void *IOSurfaceGetBaseAddress(const void *);
extern int IOSurfaceLock(const void *, uint32_t, uint32_t *);
extern int IOSurfaceUnlock(const void *, uint32_t, uint32_t *);
extern void CFRelease(const void *);
extern void *malloc(size_t);
extern void *calloc(size_t, size_t);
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

#define XSIM_DARWIN_CLOCK_REALTIME  0

struct xsim_timespec {
    long tv_sec;
    long tv_nsec;
};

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

struct ClientLane {
    int active;
    int client_pid;
    uint32_t ref_count;
    dispatch_queue_t queue;
    int vulkan_fd;
};

struct ProcessPeers {
    uint64_t process_ref;
    uint32_t active_peers;
    struct Peer *main_peer;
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
    unsigned long alloc_size;
    uint32_t pixel_format;
    uint32_t last_seed;
    int synced_once;
    int gpu_shared;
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
    struct ClientLane *lane;
};

static const char *cfg_service = "com.apple.metal.simulator";
static const char *cfg_dump_dir = 0;
static const char *cfg_vulkan_socket = 0;
static uint64_t cfg_version = 3;
static uint64_t cfg_feature_profile = 0;
static int g_fast_mode = 0;
static int g_frame_trace = 0;
static char g_fast_stdout_buf[16384];
static unsigned g_map_file_err_logs = 0;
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
static struct TrackedIosurfaceTexture tracked_iosurface_textures[MAX_TRACKED_IOSURFACE_TEXTURES];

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

    int err = 0;
    if (send_fd >= 0) {
        struct xsim_iovec iov = { &req, sizeof(req) };
        struct {
            unsigned len;
            int level;
            int type;
            int fd;
        } cmsg = { 16u, DARWIN_SOL_SOCKET, DARWIN_SCM_RIGHTS, send_fd };
        struct xsim_msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        msg.msg_control = &cmsg;
        msg.msg_controllen = (unsigned)sizeof(cmsg);

        long sent = -1;
        for (;;) {
            *__error() = 0;
            sent = sendmsg(fd, &msg, 0);
            if (sent < 0 && *__error() == DARWIN_EINTR) continue;
            break;
        }
        if (sent <= 0 || (size_t)sent > sizeof(req)) {
            printf("metal-sim-server vulkan_sendmsg_failed op=%u fd=%d sent=%ld errno=%d\n",
                   (unsigned)op, send_fd, sent, *__error());
            fflush(0);
            return -1;
        }
        if ((size_t)sent < sizeof(req) &&
            write_all_counted(fd, (const unsigned char *)&req + sent,
                              sizeof(req) - (size_t)sent, 0, &err) != 0) {
            printf("metal-sim-server vulkan_write_rem_failed op=%u errno=%d\n",
                   (unsigned)op, err);
            fflush(0);
            return -1;
        }
    } else if (write_all_counted(fd, &req, sizeof(req), 0, &err) != 0) {
        printf("metal-sim-server vulkan_write_req_failed op=%u errno=%d\n",
               (unsigned)op, err);
        fflush(0);
        return -1;
    }

    if (prefix_len > 0 &&
        write_all_counted(fd, prefix_bytes, prefix_len, 0, &err) != 0) {
        printf("metal-sim-server vulkan_write_prefix_failed op=%u len=%zu errno=%d\n",
               (unsigned)op, prefix_len, err);
        fflush(0);
        return -1;
    }

    if (inline_len > 0 &&
        write_all_counted(fd, inline_bytes, inline_len, 0, &err) != 0) {
        printf("metal-sim-server vulkan_write_inline_failed op=%u len=%zu errno=%d\n",
               (unsigned)op, inline_len, err);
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
    if (peer && peer->lane && cfg_vulkan_socket) {
        if (peer->lane->vulkan_fd < 0) {
            peer->lane->vulkan_fd = connect_vulkan_fd_only(cfg_vulkan_socket);
        }
        if (peer->lane->vulkan_fd >= 0) {
            int rc = vulkan_rpc_fd_2part(peer->lane->vulkan_fd, op, process_ref,
                                         arg0, arg1, arg2, flags, send_fd,
                                         prefix_bytes, prefix_len,
                                         inline_bytes, inline_len,
                                         out_resp, out_payload, out_cap, out_payload_len);
            if (rc != 0) {
                close(peer->lane->vulkan_fd);
                peer->lane->vulkan_fd = -1;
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

static struct TrackedBuffer *find_tracked_buffer_locked(uint64_t process_ref, uint32_t buffer_ref)
{
    if (!process_ref || !buffer_ref) return 0;
    for (size_t i = 0; i < MAX_TRACKED_BUFFERS; ++i) {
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
        for (size_t i = 0; i < MAX_TRACKED_BUFFERS; ++i) {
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
            }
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
                                     unsigned long alloc_size,
                                     uint32_t pixel_format, uint32_t seed)
{
    if (!process_ref || !texture_ref || !surface) return -1;
    const void *old_surface = 0;
    int rc = -1;
    os_unfair_lock_lock(&g_metal_lock);
    struct TrackedIosurfaceTexture *existing = find_tracked_iosurface_texture_locked(process_ref, texture_ref);
    if (existing) {
        if (existing->surface && existing->surface != surface) {
            old_surface = existing->surface;
        }
        existing->iosurface_id = surf_id;
        existing->surface = surface;
        existing->width = width;
        existing->height = height;
        existing->bytes_per_row = bytes_per_row;
        existing->bytes_per_element = bytes_per_element;
        existing->alloc_size = alloc_size;
        existing->pixel_format = pixel_format;
        existing->last_seed = seed;
        existing->synced_once = 0;
        existing->gpu_shared = gpu_shared;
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
                tracked_iosurface_textures[i].alloc_size = alloc_size;
                tracked_iosurface_textures[i].pixel_format = pixel_format;
                tracked_iosurface_textures[i].last_seed = seed;
                tracked_iosurface_textures[i].synced_once = 0;
                tracked_iosurface_textures[i].gpu_shared = gpu_shared;
                tracked_iosurface_textures[i].active = 1;
                rc = 0;
                break;
            }
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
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
        size_t batch = 0;
        int more = 0;
        os_unfair_lock_lock(&g_metal_lock);
        for (size_t i = 0; i < MAX_TRACKED_IOSURFACE_TEXTURES; ++i) {
            if (tracked_iosurface_textures[i].active &&
                tracked_iosurface_textures[i].process_ref == process_ref &&
                (match_all || tracked_iosurface_textures[i].texture_ref == texture_ref)) {
                if (batch == 64u) {
                    more = 1;
                    break;
                }
                if (tracked_iosurface_textures[i].surface) {
                    rel_surfaces[batch++] = tracked_iosurface_textures[i].surface;
                }
                memset(&tracked_iosurface_textures[i], 0, sizeof(tracked_iosurface_textures[i]));
            }
        }
        os_unfair_lock_unlock(&g_metal_lock);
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
    os_unfair_lock_lock(&g_metal_lock);
    lane->queue = q;
    lane->vulkan_fd = -1;
    lane->client_pid = pid;
    lane->ref_count = 1u;
    lane->active = 1;
    os_unfair_lock_unlock(&g_metal_lock);
    return lane;
}

static void release_client_lane(struct ClientLane *lane)
{
    if (!lane) return;
    int close_fd = -1;
    os_unfair_lock_lock(&g_metal_lock);
    if (lane->ref_count > 1u) {
        lane->ref_count--;
    } else {
        close_fd = lane->vulkan_fd;
        lane->vulkan_fd = -1;
        lane->client_pid = 0;
        lane->ref_count = 0;
        lane->active = 0;
    }
    os_unfair_lock_unlock(&g_metal_lock);
    if (close_fd >= 0) {
        close(close_fd);
    }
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
    os_unfair_lock_unlock(&g_metal_lock);
    return 0;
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
        void *addr = 0;
        size_t mapped = map_and_dump_shmem(seq, 1, "sharedMem", shmem_obj, &addr);
        if (!addr || !mapped) {
            xpc_dictionary_set_string(reply, "error", "failed to allocate buffer");
            printf("metal-sim-server reply seq=%llu messageType=1 error=shmem_map_failed\n",
                   (unsigned long long)seq);
            return;
        }
        int map_fd = open_map_file_fd(seq, addr, mapped);
        if (map_fd >= 0) {
            shmem_mode = "map_files_fd";
            rpc_ok = (vulkan_rpc_peer(peer, XSIM_MVH_OP_NEW_BUFFER, peer->process_ref,
                                      length, options, (uint64_t)mapped,
                                      XSIM_MVH_FLAG_HAS_SHMEM_FD, map_fd, 0, 0,
                                      &resp, err_buf, sizeof(err_buf) - 1, &err_len) == 0);
            close(map_fd);
            munmap(addr, mapped);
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
    if (plane != 0u) {
        const char *emsg = "non-zero iosurface plane unsupported";
        set_new_object_failure_reply(reply, 1, emsg);
        printf("metal-sim-server reply seq=%llu messageType=13 op=%u plane=%u error=\"%s\"\n",
               (unsigned long long)seq, (unsigned)cmd_op, (unsigned)plane, emsg);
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
    unsigned long alloc_size = IOSurfaceGetAllocSize(surface);
    uint32_t fmt = IOSurfaceGetPixelFormat(surface);
    uint32_t seed = IOSurfaceGetSeed(surface);
    uint32_t surf_id = IOSurfaceGetID(surface);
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
                                    width, height, bpr, bpe, alloc_size, fmt, seed) != 0) {
            CFRelease(surface);
            const char *emsg = "iosurface texture table full";
            set_new_object_failure_reply(reply, 1, emsg);
            printf("metal-sim-server reply seq=%llu messageType=13 op=%u tex=%u error=\"%s\"\n",
                   (unsigned long long)seq, (unsigned)cmd_op, (unsigned)r32, emsg);
            return;
        }
        set_new_object_ref_reply_data(reply, 1, r32);
        printf("metal-sim-server reply seq=%llu messageType=13 op=%u iosurfaceTextureRef=%u width=%lu height=%lu surf=%lux%lu desc=%ux%u bpr=%lu bpe=%lu fmt=0x%08x alloc=%lu rot=%u\n",
               (unsigned long long)seq, (unsigned)cmd_op, (unsigned)r32,
               width, height, surf_w, surf_h, (unsigned)desc_w, (unsigned)desc_h,
               bpr, bpe, (unsigned)fmt, alloc_size, (unsigned)rotation);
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
    unsigned char *tmp = malloc(alloc_len);
    if (!tmp) {
        munmap(addr, mapped);
        const char *emsg = "out of memory for getBytes";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=10 op=5 error=\"malloc_failed\" bytes=%zu\n",
               (unsigned long long)seq, alloc_len);
        return;
    }

    struct XsimMvhResp resp;
    size_t out_len = 0;
    int rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_GET_BYTES, peer->process_ref,
                             (uint64_t)alloc_len, 0, 0,
                             XSIM_MVH_FLAG_INLINE_BYTES, -1,
                             cmd_ptr, 92u,
                             &resp, tmp, alloc_len, &out_len);
    if (rc == 0 && resp.status == 0 && resp.payload_len == out_len &&
        out_len <= alloc_len && out_len <= mapped) {
        uint32_t tex_ref = 0;
        memcpy(&tex_ref, (const unsigned char *)cmd_ptr + 8, 4);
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
        if (!g_fast_mode) {
            printf("metal-sim-server reply seq=%llu messageType=10 op=5 getBytes=ok bytes=%zu\n",
                   (unsigned long long)seq, out_len);
        }
    } else {
        char err_msg[512];
        err_msg[0] = 0;
        if (rc == 0 && resp.status != 0 && out_len > 0) {
            size_t copy_len = out_len < sizeof(err_msg) - 1 ? out_len : sizeof(err_msg) - 1;
            memcpy(err_msg, tmp, copy_len);
            err_msg[copy_len] = 0;
        }
        const char *emsg = err_msg[0] ? err_msg : "getBytes failed";
        xpc_dictionary_set_string(reply, "error", emsg);
        printf("metal-sim-server reply seq=%llu messageType=10 op=5 error=\"%s\" rc=%d status=%u payload_len=%u out_len=%zu\n",
               (unsigned long long)seq, emsg, rc, (unsigned)resp.status,
               (unsigned)resp.payload_len, out_len);
    }

    free(tmp);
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

static int send_command_buffer_status_msg(xpc_connection_t conn, uint64_t msg_type,
                                          uint64_t cmd_buf_ref, uint64_t status, uint64_t error)
{
    xpc_object_t msg = xpc_dictionary_create(0, 0, 0);
    if (!msg) return 0;
    xpc_dictionary_set_uint64(msg, "messageType", msg_type);
    xpc_dictionary_set_uint64(msg, "commandBufferRef", cmd_buf_ref);
    xpc_dictionary_set_uint64(msg, "status", status);
    xpc_dictionary_set_uint64(msg, "error", error);
    xpc_connection_send_message(conn, msg);
    xpc_release(msg);
    return 1;
}

static void handle_vulkan_submit_command_buffer(struct Peer *peer, uint64_t seq, xpc_object_t event)
{
    uint64_t t_total_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    uint64_t t_buf_in_0 = t_total_0;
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

    uint64_t cmd_queue = xpc_dictionary_get_uint64(event, "commandQueue");
    uint64_t cmd_buf_ref = xpc_dictionary_get_uint64(event, "commandBufferRef");
    xpc_object_t segments = xpc_dictionary_get_value(event, "segments");
    size_t seg_count = segments ? xpc_array_get_count(segments) : 0;

    int synced_bufs = 0;
    int skipped_bufs = 0;
    int skipped_iosurfaces = 0;
    uint16_t buf_slots[MAX_TRACKED_BUFFERS];
    size_t buf_slot_count = 0;
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < MAX_TRACKED_BUFFERS; ++i) {
        if (tracked_buffers[i].active &&
            tracked_buffers[i].process_ref == peer->process_ref) {
            buf_slots[buf_slot_count++] = (uint16_t)i;
        }
    }
    os_unfair_lock_unlock(&g_metal_lock);
    for (size_t si = 0; si < buf_slot_count; ++si) {
        struct TrackedBuffer *tb = &tracked_buffers[buf_slots[si]];
        if (!tb->active || tb->process_ref != peer->process_ref) continue;
        struct XsimMvhResp sresp;
        char ser_buf[256];
        size_t ser_len = 0;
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
        bytes_in += send_len;
        int src = vulkan_rpc_peer(peer, XSIM_MVH_OP_SYNC_BUFFER, peer->process_ref,
                                  (uint64_t)tb->buffer_ref, 0u, 0u,
                                  (send_len && tb->addr) ? XSIM_MVH_FLAG_INLINE_BYTES : 0u,
                                  -1, (send_len && tb->addr) ? tb->addr : 0, send_len,
                                  &sresp, ser_buf, sizeof(ser_buf) - 1, &ser_len);
        if (src == 0 && sresp.status == 0) {
            tb->last_hash_lo = h_lo;
            tb->last_hash_hi = h_hi;
            tb->last_synced_len = (uint64_t)send_len;
            tb->has_synced = 1;
            synced_bufs++;
        } else {
            ser_buf[ser_len] = 0;
            printf("metal-sim-server sync_in_error seq=%llu bufferRef=%u rc=%d status=%u msg=%s\n",
                   (unsigned long long)seq, (unsigned)tb->buffer_ref,
                   src, (unsigned)sresp.status, ser_len ? ser_buf : "<none>");
        }
    }
    uint64_t t_tex_in_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    if (g_frame_trace) {
        buf_in_us = xsim_us_diff(t_buf_in_0, t_tex_in_0);
    }

    uint16_t tex_slots[MAX_TRACKED_IOSURFACE_TEXTURES];
    size_t tex_slot_count = 0;
    os_unfair_lock_lock(&g_metal_lock);
    for (size_t i = 0; i < MAX_TRACKED_IOSURFACE_TEXTURES; ++i) {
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
            int src = vulkan_rpc_peer_2part(peer, XSIM_MVH_OP_REPLACE_REGION, peer->process_ref,
                                            (uint64_t)ti->texture_ref, 0u, 0u,
                                            XSIM_MVH_FLAG_INLINE_BYTES, -1,
                                            cmd92, sizeof(cmd92),
                                            base, copy_bytes,
                                            &sresp, ser_buf, sizeof(ser_buf) - 1, &ser_len);
            if (src == 0 && sresp.status == 0) {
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
    for (size_t i = 0; i < seg_count; ++i) {
        size_t seg_len = 0;
        const void *seg_ptr = xpc_array_get_data(segments, i, &seg_len);
        size_t send_len = compute_segment_send_len((const unsigned char *)seg_ptr, seg_len);
        if (send_len > XSIM_MVH_MAX_INLINE_BYTES ||
            4u + send_len > XSIM_MVH_MAX_INLINE_BYTES - total_pack_len) {
            pack_ok = 0;
            break;
        }
        total_pack_len += 4u + send_len;
    }

    unsigned char *pack_buf = 0;
    if (pack_ok && total_pack_len > 0) {
        pack_buf = malloc(total_pack_len);
        if (!pack_buf) {
            pack_ok = 0;
        } else {
            size_t pack_off = 0;
            for (size_t i = 0; i < seg_count; ++i) {
                size_t seg_len = 0;
                const void *seg_ptr = xpc_array_get_data(segments, i, &seg_len);
                size_t send_len = compute_segment_send_len((const unsigned char *)seg_ptr, seg_len);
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
    if (pack_ok) {
        vulkan_rc = vulkan_rpc_peer(peer, XSIM_MVH_OP_SUBMIT_COMMAND_BUFFER, peer->process_ref,
                                    cmd_queue, cmd_buf_ref, (uint64_t)seg_count,
                                    total_pack_len ? XSIM_MVH_FLAG_INLINE_BYTES : 0u,
                                    -1, pack_buf, total_pack_len,
                                    &submit_resp, out_pay, sizeof(out_pay), &out_len);
    }
    if (g_frame_trace) {
        rpc_us = xsim_us_diff(t_rpc_0, xsim_now_mono_us());
    }
    if (pack_buf) {
        free(pack_buf);
    }

    uint64_t cb_status = 5u;
    uint64_t cb_error = 1u;
    if (pack_ok && vulkan_rc == 0 && submit_resp.status == 0) {
        cb_status = submit_resp.value0;
        cb_error = submit_resp.value1;
        if (cb_status == 4u && out_len >= 4u) {
            size_t wcount = out_len / 4u;
            for (size_t wi = 0; wi < wcount; ++wi) {
                uint32_t wref = 0;
                memcpy(&wref, out_pay + wi * 4u, 4);
                os_unfair_lock_lock(&g_metal_lock);
                struct TrackedBuffer *tb = find_tracked_buffer_locked(peer->process_ref, wref);
                struct TrackedIosurfaceTexture *ti = (!tb || !tb->addr || !tb->mapped_len || !tb->logical_len)
                    ? find_tracked_iosurface_texture_locked(peer->process_ref, wref)
                    : 0;
                os_unfair_lock_unlock(&g_metal_lock);
                if (!tb || !tb->addr || !tb->mapped_len || !tb->logical_len) {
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
                    unsigned char *tmp_tex = malloc(want_bytes);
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
                            memcpy(base, tmp_tex, read_len);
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
                            free(tmp_tex);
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
                    free(tmp_tex);
                    continue;
                }
                void *tmp_read = malloc(tb->mapped_len);
                if (!tmp_read) {
                    printf("metal-sim-server sync_out_oom seq=%llu bufferRef=%u bytes=%zu\n",
                           (unsigned long long)seq, (unsigned)wref, tb->mapped_len);
                    continue;
                }
                struct XsimMvhResp rresp;
                size_t read_len = 0;
                uint64_t t_bo_0 = g_frame_trace ? xsim_now_mono_us() : 0;
                int rrc = vulkan_rpc_peer(peer, XSIM_MVH_OP_SYNC_BUFFER, peer->process_ref,
                                          (uint64_t)wref, 1u, (uint64_t)tb->logical_len,
                                          0u, -1, 0, 0,
                                          &rresp, tmp_read, tb->mapped_len, &read_len);
                if (rrc == 0 && rresp.status == 0 && read_len <= tb->logical_len) {
                    if (read_len > 0) {
                        memcpy(tb->addr, tmp_read, read_len);
                        bytes_out += read_len;
                    }
                    tb->has_synced = 0;
                    tb->last_synced_len = 0;
                    tb->last_hash_lo = 0;
                    tb->last_hash_hi = 0;
                } else {
                    printf("metal-sim-server sync_out_error seq=%llu bufferRef=%u rc=%d status=%u read_len=%zu logical_len=%zu\n",
                           (unsigned long long)seq, (unsigned)wref, rrc,
                           (unsigned)rresp.status, read_len, tb->logical_len);
                }
                if (g_frame_trace) {
                    buf_out_us += xsim_us_diff(t_bo_0, xsim_now_mono_us());
                }
                free(tmp_read);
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

    uint64_t t_st_0 = g_frame_trace ? xsim_now_mono_us() : 0;
    struct Peer *target_peer = find_main_peer_for_process(peer->process_ref);
    if (!target_peer || !target_peer->connection) {
        target_peer = peer;
    }
    int sent_100_101 = (target_peer && target_peer->connection) ? 1 : 0;
    if (sent_100_101) {
        int ok100 = send_command_buffer_status_msg(target_peer->connection, 100u, cmd_buf_ref, 3u, 0u);
        int ok101 = send_command_buffer_status_msg(target_peer->connection, 101u, cmd_buf_ref, cb_status, cb_error);
        sent_100_101 = (ok100 && ok101) ? 1 : 0;
    }
    if (g_frame_trace) {
        status_us = xsim_us_diff(t_st_0, xsim_now_mono_us());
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
        printf("FRAME_TRACE metal_sim ts_wall_us=%llu seq=%llu peer=%llu client_pid=%d cb_ref=%llu queue=%llu segs=%zu synced_bufs=%d skipped_bufs=%d skipped_iosurfaces=%d buf_hash_us=%llu buf_in_us=%llu tex_in_us=%llu sync_in_us=%llu pack_us=%llu rpc_us=%llu readback_us=%llu iosurface_copy_us=%llu buf_out_us=%llu status_us=%llu total_us=%llu bytes_in=%zu seg_bytes=%zu bytes_out=%zu status=%llu\n",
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
        handle_delete_object(peer, seq, event);
        return;
    }
    if (vulkan_fd >= 0 && has_msg_type && msg_type == 6) {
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

    if (has_msg_type && msg_type == 0) {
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
    } else if (vulkan_fd >= 0) {
        if (has_msg_type && (msg_type == 16 || msg_type == 17 ||
                             msg_type == 18 || msg_type == 21 || msg_type == 51)) {
            xpc_dictionary_set_string(reply, "error", "Unsupported in Step 3b Vulkan host");
            printf("metal-sim-server reply seq=%llu messageType=%llu unsupported_error_set=1\n",
                   (unsigned long long)seq, (unsigned long long)msg_type);
        } else if (!g_fast_mode) {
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
    uint32_t verify_port = 0;
    int verify_rc = (!reg_rc && reg_ctx) ? xsim_bootstrap_legacy_lookup(reg_ctx, cfg_service, &verify_port) : -1;
    printf("metal-sim-server registration pid=%d uid=%u euid=%u service=%s bootstrap_port=%u context=%u context_rc=%d listener_port=%u register_rc=%d self_lookup_rc=%d self_lookup_port=%u\n",
           getpid(), getuid(), geteuid(), cfg_service, bootstrap_port,
           reg_ctx, ctx_rc, port, reg_rc, verify_rc, verify_port);
    fflush(0);
    if (verify_port) mach_port_deallocate(mach_task_self_, verify_port);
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
        printf("metal-sim-server peer_connected peer=%llu client_pid=%d\n",
               (unsigned long long)peer->id, peer->client_pid);
        fflush(0);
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
