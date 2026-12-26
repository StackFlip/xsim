// Live per-op XNU, Mach, IOSurface, Metal, and Tier-3 contract probe (ADR-0004 Part 3).

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
#include <pthread.h>
#include <spawn.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/attr.h>
#include <sys/event.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysctl.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <mach/mach.h>
#include <mach/mach_time.h>
#include <mach/semaphore.h>

#import <Foundation/Foundation.h>
#import <IOSurface/IOSurfaceRef.h>
#import <Metal/Metal.h>

extern char **environ;
extern int csops(pid_t pid, unsigned int ops, void *useraddr, size_t usersize);

#define MAX_CASES 64

typedef struct {
    char name[96];
    char tier[40];
    bool passed;
    char expected[128];
    char actual[160];
} ContractCase;

static ContractCase g_cases[MAX_CASES];
static size_t g_case_count = 0;

static void json_escape(const char *src, char *dst, size_t dst_sz) {
    size_t j = 0;
    for (size_t i = 0; src && src[i] != '\0' && j + 4 < dst_sz; i++) {
        unsigned char c = (unsigned char)src[i];
        if (c == '"' || c == '\\') {
            dst[j++] = '\\';
            dst[j++] = (char)c;
        } else if (c == '\n') {
            dst[j++] = '\\';
            dst[j++] = 'n';
        } else if (c == '\r') {
            dst[j++] = '\\';
            dst[j++] = 'r';
        } else if (c < 0x20) {
            dst[j++] = ' ';
        } else {
            dst[j++] = (char)c;
        }
    }
    dst[j] = '\0';
}

static void record_case(
    const char *name,
    const char *tier,
    bool passed,
    const char *expected,
    const char *actual
) {
    if (g_case_count >= MAX_CASES) {
        return;
    }
    ContractCase *c = &g_cases[g_case_count++];
    snprintf(c->name, sizeof(c->name), "%s", name ? name : "unknown");
    snprintf(c->tier, sizeof(c->tier), "%s", tier ? tier : "Tier1ReleaseBlocking");
    c->passed = passed;
    snprintf(c->expected, sizeof(c->expected), "%s", expected ? expected : "");
    snprintf(c->actual, sizeof(c->actual), "%s", actual ? actual : "");
}

static const char *get_tmpdir(void) {
    const char *td = getenv("TMPDIR");
    return (td && td[0] != '\0') ? td : "/tmp";
}

static void *thread_worker(void *arg) {
    int *val = (int *)arg;
    if (*val == 41) {
        *val = 42;
    }
    return NULL;
}

static void run_bsd_tier1_tests(void) {
    char actual[160];
    const char *tier1 = "Tier1ReleaseBlocking";

    pid_t pid = getpid();
    pid_t ppid = getppid();
    snprintf(actual, sizeof(actual), "pid=%d ppid=%d", (int)pid, (int)ppid);
    record_case("bsd.getpid_ppid", tier1, pid > 0 && ppid > 0, "pid>0 && ppid>0", actual);

    uid_t uid = getuid();
    uid_t euid = geteuid();
    gid_t gid = getgid();
    gid_t egid = getegid();
    snprintf(actual, sizeof(actual), "uid=%u euid=%u gid=%u egid=%u", uid, euid, gid, egid);
    record_case("bsd.credentials", tier1, uid == euid && gid == egid, "euid==uid && egid==gid", actual);

    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s/xsim-contract-%d.dat", get_tmpdir(), (int)pid);
    int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    const char msg[17] = "XSIM_CONTRACT_IO";
    char readbuf[32] = {0};
    struct stat st;
    memset(&st, 0, sizeof(st));
    ssize_t wr = (fd >= 0) ? write(fd, msg, 16) : -1;
    off_t sk = (fd >= 0) ? lseek(fd, 0, SEEK_SET) : -1;
    ssize_t rd = (fd >= 0) ? read(fd, readbuf, 16) : -1;
    int fsr = (fd >= 0) ? fstat(fd, &st) : -1;
    if (fd >= 0) {
        close(fd);
    }
    int ulr = unlink(path);
    bool io_ok = (fd >= 0 && wr == 16 && sk == 0 && rd == 16 && fsr == 0 && st.st_size == 16 &&
                  memcmp(msg, readbuf, 16) == 0 && ulr == 0);
    snprintf(actual, sizeof(actual), "fd=%d wr=%zd rd=%zd size=%lld", fd, wr, rd, (long long)st.st_size);
    record_case("bsd.file_io_roundtrip", tier1, io_ok, "wr=16 rd=16 st_size=16", actual);

    void *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
    bool mmap_ok = false;
    uint32_t mmap_val = 0;
    int mprot_rc = -1;
    if (page != MAP_FAILED) {
        *(volatile uint32_t *)page = 0xDEADBEEFu;
        mprot_rc = mprotect(page, 4096, PROT_READ);
        mmap_val = *(volatile uint32_t *)page;
        mmap_ok = (mprot_rc == 0 && mmap_val == 0xDEADBEEFu && munmap(page, 4096) == 0);
    }
    snprintf(actual, sizeof(actual), "mprotect=%d val=0x%x", mprot_rc, mmap_val);
    record_case("bsd.mmap_mprotect", tier1, mmap_ok, "mprotect=0 val=0xdeadbeef", actual);

    errno = 0;
    long suspend_rc = syscall(SYS_pid_suspend, 999999);
    snprintf(actual, sizeof(actual), "rc=%ld errno=%d", suspend_rc, errno);
    record_case("bsd.pid_suspend_unknown", tier1, suspend_rc == -1 && errno == ESRCH, "rc=-1 errno=ESRCH(3)", actual);

    errno = 0;
    long plain_rc = syscall(SYS_mremap_encrypted, NULL, 0, 0, 0, 0);
    long encrypted_rc = syscall(SYS_mremap_encrypted, NULL, 0, 1, 0, 0);
    char encrypted_actual[96];
    snprintf(encrypted_actual, sizeof(encrypted_actual), "plain=%ld encrypted=%ld errno=%d", plain_rc, encrypted_rc, errno);
    record_case(
        "bsd.mremap_encrypted",
        tier1,
        plain_rc == 0 && encrypted_rc == -1 && errno == ENOTSUP,
        "plain=0 encrypted=-1 errno=ENOTSUP(45)",
        encrypted_actual
    );

    int pfds[2] = {-1, -1};
    int prc = pipe(pfds);
    int fl = (prc == 0) ? fcntl(pfds[0], F_SETFD, FD_CLOEXEC) : -1;
    int gf = (prc == 0) ? fcntl(pfds[0], F_GETFD) : -1;
    char pbuf[8] = {0};
    ssize_t pwr = (prc == 0) ? write(pfds[1], "PIPE", 4) : -1;
    ssize_t prd = (prc == 0) ? read(pfds[0], pbuf, 4) : -1;
    if (prc == 0) {
        close(pfds[0]);
        close(pfds[1]);
    }
    bool pipe_ok = (prc == 0 && fl == 0 && (gf & FD_CLOEXEC) != 0 && pwr == 4 && prd == 4 &&
                    memcmp(pbuf, "PIPE", 4) == 0);
    snprintf(actual, sizeof(actual), "prc=%d getfd=0x%x rd=%zd", prc, gf, prd);
    record_case("bsd.pipe_fcntl_cloexec", tier1, pipe_ok, "cloexec set + 4-byte pipe io", actual);

    int sp[2] = {-1, -1};
    int sprc = socketpair(AF_UNIX, SOCK_STREAM, 0, sp);
    char sbuf[8] = "UNIX";
    char rbuf[8] = {0};
    struct iovec siov = {sbuf, 4};
    struct iovec riov = {rbuf, 4};
    struct msghdr smsg = {0};
    struct msghdr rmsg = {0};
    smsg.msg_iov = &siov;
    smsg.msg_iovlen = 1;
    rmsg.msg_iov = &riov;
    rmsg.msg_iovlen = 1;
    ssize_t ssent = (sprc == 0) ? sendmsg(sp[0], &smsg, 0) : -1;
    ssize_t srecv = (sprc == 0) ? recvmsg(sp[1], &rmsg, 0) : -1;
    if (sprc == 0) {
        close(sp[0]);
        close(sp[1]);
    }
    bool sp_ok = (sprc == 0 && ssent == 4 && srecv == 4 && memcmp(rbuf, "UNIX", 4) == 0);
    snprintf(actual, sizeof(actual), "rc=%d sent=%zd recv=%zd", sprc, ssent, srecv);
    record_case("bsd.unix_socketpair_sendmsg_recvmsg", tier1, sp_ok, "sent=4 recv=4", actual);

    int kq = kqueue();
    int kfds[2] = {-1, -1};
    int kev_n = -1;
    if (kq >= 0 && pipe(kfds) == 0) {
        struct kevent chg;
        struct kevent ev;
        EV_SET(&chg, (uintptr_t)kfds[0], EVFILT_READ, EV_ADD | EV_ONESHOT, 0, 0, NULL);
        if (write(kfds[1], "K", 1) == 1) {
            struct timespec ts = {1, 0};
            kev_n = kevent(kq, &chg, 1, &ev, 1, &ts);
        }
        close(kfds[0]);
        close(kfds[1]);
    }
    if (kq >= 0) {
        close(kq);
    }
    snprintf(actual, sizeof(actual), "kq=%d kevent=%d", kq, kev_n);
    record_case("bsd.kqueue_kevent_pipe", tier1, kq >= 0 && kev_n == 1, "kevent==1", actual);

    char ostype[64] = {0};
    size_t oslen = sizeof(ostype);
    int ncpu = 0;
    size_t ncpu_len = sizeof(ncpu);
    int r_os = sysctlbyname("kern.ostype", ostype, &oslen, NULL, 0);
    int r_cpu = sysctlbyname("hw.ncpu", &ncpu, &ncpu_len, NULL, 0);
    bool sysctl_ok = (r_os == 0 && strcmp(ostype, "Darwin") == 0 && r_cpu == 0 && ncpu >= 1);
    snprintf(actual, sizeof(actual), "ostype=%s ncpu=%d", ostype, ncpu);
    record_case("bsd.sysctlbyname_darwin", tier1, sysctl_ok, "Darwin ncpu>=1", actual);

    struct attrlist al = {0};
    al.bitmapcount = ATTR_BIT_MAP_COUNT;
    al.commonattr = ATTR_CMN_OBJTYPE;
    struct {
        uint32_t len;
        fsobj_type_t obj_type;
    } attr_resp = {0, 0};
    int garc = getattrlist(get_tmpdir(), &al, &attr_resp, sizeof(attr_resp), 0);
    snprintf(actual, sizeof(actual), "rc=%d obj_type=%u", garc, (unsigned)attr_resp.obj_type);
    record_case("bsd.getattrlist_objtype", tier1, garc == 0 && attr_resp.obj_type == 2u, "rc=0 VDIR(2)", actual);

    int dfd = open(get_tmpdir(), O_RDONLY);
    struct attrlist bulk_al = {0};
    bulk_al.bitmapcount = ATTR_BIT_MAP_COUNT;
    bulk_al.commonattr = ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_NAME | ATTR_CMN_OBJTYPE;
    char bulk_buf[4096];
    errno = 0;
    int bulk_rc = (dfd >= 0) ? getattrlistbulk(dfd, &bulk_al, bulk_buf, sizeof(bulk_buf), 0) : -1;
    snprintf(actual, sizeof(actual), "dfd=%d bulk_rc=%d errno=%d", dfd, bulk_rc, errno);
    record_case("bsd.getattrlistbulk_tmpdir", tier1, bulk_rc >= 0, "bulk_rc>=0", actual);

    struct attrlist bad_bulk_al = {0};
    bad_bulk_al.bitmapcount = ATTR_BIT_MAP_COUNT;
    bad_bulk_al.commonattr = ATTR_CMN_NAME;
    errno = 0;
    int bad_bulk_rc = (dfd >= 0) ? getattrlistbulk(dfd, &bad_bulk_al, bulk_buf, sizeof(bulk_buf), 0) : -1;
    int bad_bulk_err = errno;
    if (dfd >= 0) {
        close(dfd);
    }
    snprintf(actual, sizeof(actual), "rc=%d errno=%d", bad_bulk_rc, bad_bulk_err);
    record_case("bsd.getattrlistbulk_einval", tier1, bad_bulk_rc == -1 && bad_bulk_err == EINVAL, "rc=-1 errno=EINVAL(22)", actual);

    uint32_t cs_flags = 0;
    errno = 0;
    int csrc = csops(ppid, 0, &cs_flags, sizeof(cs_flags));
    int cserr = errno;
    snprintf(actual, sizeof(actual), "ppid=%d rc=%d errno=%d flags=0x%x", (int)ppid, csrc, cserr, cs_flags);
    record_case("bsd.csops_status", tier1, csrc == 0 && (cs_flags & 0x1u) != 0, "rc=0 CS_VALID(0x1)", actual);

    int pval = 41;
    pthread_t th;
    int pth_rc = pthread_create(&th, NULL, thread_worker, &pval);
    int j_rc = (pth_rc == 0) ? pthread_join(th, NULL) : -1;
    snprintf(actual, sizeof(actual), "create=%d join=%d val=%d", pth_rc, j_rc, pval);
    record_case("bsd.pthread_create_join", tier1, pth_rc == 0 && j_rc == 0 && pval == 42, "val=42", actual);

    const char *sim_root = getenv("IPHONE_SIMULATOR_ROOT");
    char launchctl_path[PATH_MAX];
    snprintf(
        launchctl_path,
        sizeof(launchctl_path),
        "%s/bin/launchctl",
        (sim_root && sim_root[0]) ? sim_root : "/Volumes/SystemRoot/var/lib/xsim/overlay"
    );
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_addopen(&fa, STDIN_FILENO, "/dev/null", O_RDONLY, 0);
    posix_spawn_file_actions_addopen(&fa, STDOUT_FILENO, "/dev/null", O_WRONLY, 0);
    posix_spawn_file_actions_addopen(&fa, STDERR_FILENO, "/dev/null", O_WRONLY, 0);
    char arg0[] = "launchctl";
    char arg1[] = "help";
    char *sargv[] = {arg0, arg1, NULL};
    pid_t child = -1;
    int psp_rc = posix_spawn(&child, launchctl_path, &fa, NULL, sargv, environ);
    posix_spawn_file_actions_destroy(&fa);
    int wstatus = -1;
    pid_t wpid = (psp_rc == 0) ? waitpid(child, &wstatus, 0) : -1;
    bool spw_ok = (psp_rc == 0 && wpid == child && WIFEXITED(wstatus));
    snprintf(actual, sizeof(actual), "rc=%d wpid=%d exit=%d", psp_rc, (int)wpid, WEXITSTATUS(wstatus));
    record_case("bsd.posix_spawn_launchctl", tier1, spw_ok, "posix_spawn+waitpid exited", actual);

    char src_p[PATH_MAX], dst_p[PATH_MAX];
    snprintf(src_p, sizeof(src_p), "%s/xsim-ren-a-%d", get_tmpdir(), (int)pid);
    snprintf(dst_p, sizeof(dst_p), "%s/xsim-ren-b-%d", get_tmpdir(), (int)pid);
    int rfd = open(src_p, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (rfd >= 0) {
        close(rfd);
    }
    int rnx_rc = (rfd >= 0) ? renameatx_np(AT_FDCWD, src_p, AT_FDCWD, dst_p, 0) : -1;
    bool rnx_ok = (rnx_rc == 0 && access(dst_p, F_OK) == 0 && access(src_p, F_OK) != 0);
    unlink(src_p);
    unlink(dst_p);
    snprintf(actual, sizeof(actual), "rnx_rc=%d errno=%d", rnx_rc, errno);
    record_case("bsd.renameatx_np", tier1, rnx_ok, "rc=0 dst exists", actual);

    int acc_rc = faccessat(AT_FDCWD, get_tmpdir(), R_OK | W_OK, 0);
    snprintf(actual, sizeof(actual), "rc=%d errno=%d", acc_rc, errno);
    record_case("bsd.faccessat_tmpdir", tier1, acc_rc == 0, "rc=0", actual);

    struct timespec t0 = {0, 0}, t1 = {0, 0};
    int c0 = clock_gettime(CLOCK_MONOTONIC, &t0);
    int c1 = clock_gettime(CLOCK_MONOTONIC, &t1);
    bool mono_ok = (c0 == 0 && c1 == 0 &&
                    (t1.tv_sec > t0.tv_sec || (t1.tv_sec == t0.tv_sec && t1.tv_nsec >= t0.tv_nsec)));
    snprintf(actual, sizeof(actual), "c0=%d c1=%d dt_ns=%lld", c0, c1,
             (long long)((t1.tv_sec - t0.tv_sec) * 1000000000LL + (t1.tv_nsec - t0.tv_nsec)));
    record_case("bsd.clock_monotonic", tier1, mono_ok, "t1>=t0", actual);
}

static void run_mach_tier1_tests(void) {
    char actual[160];
    const char *tier1 = "Tier1ReleaseBlocking";

    mach_port_t t = mach_task_self();
    mach_port_t th = mach_thread_self();
    mach_port_t h = mach_host_self();
    snprintf(actual, sizeof(actual), "task=0x%x thread=0x%x host=0x%x", t, th, h);
    record_case(
        "mach.self_ports",
        tier1,
        t != MACH_PORT_NULL && th != MACH_PORT_NULL && h != MACH_PORT_NULL,
        "all non-null",
        actual
    );
    if (th != MACH_PORT_NULL) mach_port_deallocate(t, th);
    if (h != MACH_PORT_NULL) mach_port_deallocate(t, h);

    mach_port_t rcv = MACH_PORT_NULL;
    kern_return_t kr_alloc = mach_port_allocate(t, MACH_PORT_RIGHT_RECEIVE, &rcv);
    kern_return_t kr_ins = (kr_alloc == KERN_SUCCESS)
        ? mach_port_insert_right(t, rcv, rcv, MACH_MSG_TYPE_MAKE_SEND)
        : KERN_FAILURE;
    kern_return_t kr_dealloc = (kr_ins == KERN_SUCCESS) ? mach_port_deallocate(t, rcv) : KERN_FAILURE;
    kern_return_t kr_dest = (kr_alloc == KERN_SUCCESS) ? mach_port_destroy(t, rcv) : KERN_FAILURE;
    bool port_ok = (kr_alloc == KERN_SUCCESS && kr_ins == KERN_SUCCESS &&
                    kr_dealloc == KERN_SUCCESS && kr_dest == KERN_SUCCESS);
    snprintf(actual, sizeof(actual), "alloc=%d ins=%d dealloc=%d dest=%d", kr_alloc, kr_ins, kr_dealloc, kr_dest);
    record_case("mach.port_allocate_lifecycle", tier1, port_ok, "all KERN_SUCCESS", actual);

    vm_address_t addr = 0;
    kern_return_t va = vm_allocate(t, &addr, 4096, VM_FLAGS_ANYWHERE);
    uint32_t rd_val = 0;
    kern_return_t vp = KERN_FAILURE;
    kern_return_t vd = KERN_FAILURE;
    if (va == KERN_SUCCESS && addr != 0) {
        *(volatile uint32_t *)addr = 0x12345678u;
        vp = vm_protect(t, addr, 4096, FALSE, VM_PROT_READ);
        rd_val = *(volatile uint32_t *)addr;
        vd = vm_deallocate(t, addr, 4096);
    }
    bool vm_ok = (va == KERN_SUCCESS && vp == KERN_SUCCESS && rd_val == 0x12345678u && vd == KERN_SUCCESS);
    snprintf(actual, sizeof(actual), "va=%d vp=%d val=0x%x vd=%d", va, vp, rd_val, vd);
    record_case("mach.vm_allocate_protect_deallocate", tier1, vm_ok, "val=0x12345678 all KERN_SUCCESS", actual);

    mach_timebase_info_data_t tb = {0, 0};
    kern_return_t kt = mach_timebase_info(&tb);
    snprintf(actual, sizeof(actual), "kr=%d %u/%u", kt, tb.numer, tb.denom);
    record_case("mach.timebase_info", tier1, kt == KERN_SUCCESS && tb.numer > 0 && tb.denom > 0, "numer/denom>0", actual);

    mach_port_t mport = MACH_PORT_NULL;
    kern_return_t km_a = mach_port_allocate(t, MACH_PORT_RIGHT_RECEIVE, &mport);
    kern_return_t km_i = (km_a == KERN_SUCCESS)
        ? mach_port_insert_right(t, mport, mport, MACH_MSG_TYPE_MAKE_SEND)
        : KERN_FAILURE;
    struct {
        mach_msg_header_t hdr;
        uint32_t cookie;
    } tx = {0};
    struct {
        mach_msg_header_t hdr;
        uint32_t cookie;
        mach_msg_trailer_t trailer;
    } rx = {0};
    tx.hdr.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
    tx.hdr.msgh_size = sizeof(tx);
    tx.hdr.msgh_remote_port = mport;
    tx.hdr.msgh_id = 0x4242;
    tx.cookie = 0xCAFEBABEu;
    mach_msg_return_t sret = (km_i == KERN_SUCCESS)
        ? mach_msg(&tx.hdr, MACH_SEND_MSG, sizeof(tx), 0, MACH_PORT_NULL, 1000, MACH_PORT_NULL)
        : KERN_FAILURE;
    mach_msg_return_t rret = (sret == MACH_MSG_SUCCESS)
        ? mach_msg(&rx.hdr, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof(rx), mport, 1000, MACH_PORT_NULL)
        : KERN_FAILURE;
    if (mport != MACH_PORT_NULL) {
        mach_port_deallocate(t, mport);
        mach_port_destroy(t, mport);
    }
    bool msg_ok = (sret == MACH_MSG_SUCCESS && rret == MACH_MSG_SUCCESS &&
                   rx.hdr.msgh_id == 0x4242 && rx.cookie == 0xCAFEBABEu);
    snprintf(actual, sizeof(actual), "send=%d rcv=%d id=0x%x cookie=0x%x", sret, rret, rx.hdr.msgh_id, rx.cookie);
    record_case("mach.msg_roundtrip", tier1, msg_ok, "id=0x4242 cookie=0xcafebabe", actual);

    semaphore_t sem = MACH_PORT_NULL;
    kern_return_t sc = semaphore_create(t, &sem, SYNC_POLICY_FIFO, 0);
    kern_return_t ss = (sc == KERN_SUCCESS) ? semaphore_signal(sem) : KERN_FAILURE;
    kern_return_t sw = (ss == KERN_SUCCESS) ? semaphore_wait(sem) : KERN_FAILURE;
    kern_return_t sd = (sc == KERN_SUCCESS) ? semaphore_destroy(t, sem) : KERN_FAILURE;
    snprintf(actual, sizeof(actual), "c=%d s=%d w=%d d=%d", sc, ss, sw, sd);
    record_case("mach.semaphore_signal_wait", tier1, sc == 0 && ss == 0 && sw == 0 && sd == 0, "all KERN_SUCCESS", actual);
}

static void run_iosurface_and_metal_tests(void) {
    char actual[160];
    const char *tier1 = "Tier1ReleaseBlocking";

    @autoreleasepool {
        NSDictionary *props = @{
            (__bridge NSString *)kIOSurfaceWidth: @64,
            (__bridge NSString *)kIOSurfaceHeight: @64,
            (__bridge NSString *)kIOSurfaceBytesPerElement: @4,
            (__bridge NSString *)kIOSurfacePixelFormat: @((int)'BGRA'),
        };
        IOSurfaceRef surf = IOSurfaceCreate((__bridge CFDictionaryRef)props);
        uint32_t sid = surf ? IOSurfaceGetID(surf) : 0;
        uint32_t px_rd = 0;
        bool io_ok = false;
        if (surf && sid > 0) {
            if (IOSurfaceLock(surf, 0, NULL) == KERN_SUCCESS) {
                uint32_t *base = (uint32_t *)IOSurfaceGetBaseAddress(surf);
                if (base) {
                    base[0] = 0xFFAABBCCu;
                }
                IOSurfaceUnlock(surf, 0, NULL);
            }
            if (IOSurfaceLock(surf, kIOSurfaceLockReadOnly, NULL) == KERN_SUCCESS) {
                uint32_t *base = (uint32_t *)IOSurfaceGetBaseAddress(surf);
                if (base) {
                    px_rd = base[0];
                }
                IOSurfaceUnlock(surf, kIOSurfaceLockReadOnly, NULL);
            }
            io_ok = (px_rd == 0xFFAABBCCu);
        }
        if (surf) CFRelease(surf);
        snprintf(actual, sizeof(actual), "sid=%u px=0x%x", sid, px_rd);
        record_case("iosurface.create_lock_id", tier1, io_ok, "sid>0 px=0xffaabbcc", actual);

        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        const char *dname = dev ? [[dev name] UTF8String] : NULL;
        bool dev_ok = (dev != nil && dname != NULL && dname[0] != '\0');
        snprintf(actual, sizeof(actual), "device=%s", dname ? dname : "nil");
        record_case("metal.default_device", tier1, dev_ok, "non-nil named MTLDevice", actual);

        id<MTLCommandQueue> queue = dev ? [dev newCommandQueue] : nil;

        bool blit_ok = false;
        uint8_t b0 = 0, blast = 0;
        if (dev && queue) {
            id<MTLBuffer> src = [dev newBufferWithLength:4096 options:MTLResourceStorageModeShared];
            id<MTLBuffer> dst = [dev newBufferWithLength:4096 options:MTLResourceStorageModeShared];
            id<MTLCommandBuffer> cb = [queue commandBuffer];
            id<MTLBlitCommandEncoder> blit = [cb blitCommandEncoder];
            [blit fillBuffer:src range:NSMakeRange(0, 4096) value:0x5A];
            [blit copyFromBuffer:src sourceOffset:0 toBuffer:dst destinationOffset:0 size:4096];
            [blit endEncoding];
            [cb commit];
            [cb waitUntilCompleted];
            uint8_t *p = (uint8_t *)[dst contents];
            if (p) {
                b0 = p[0];
                blast = p[4095];
                blit_ok = ([cb error] == nil && b0 == 0x5A && blast == 0x5A);
            }
        }
        snprintf(actual, sizeof(actual), "b0=0x%x b4095=0x%x", b0, blast);
        record_case("metal.blit_fill_and_copy", tier1, blit_ok, "b0=0x5a b4095=0x5a", actual);

        bool tex_ok = false;
        uint32_t tex_px = 0;
        if (dev && queue) {
            MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                          width:32
                                                                                         height:32
                                                                                      mipmapped:NO];
            td.storageMode = MTLStorageModeShared;
            td.usage = MTLTextureUsageShaderRead | MTLTextureUsageRenderTarget;
            id<MTLTexture> tex = [dev newTextureWithDescriptor:td];
            uint32_t src_pixels[32 * 32];
            uint32_t dst_pixels[32 * 32];
            for (int i = 0; i < 32 * 32; i++) {
                src_pixels[i] = 0xFF112233u;
                dst_pixels[i] = 0;
            }
            MTLRegion reg = MTLRegionMake2D(0, 0, 32, 32);
            [tex replaceRegion:reg mipmapLevel:0 withBytes:src_pixels bytesPerRow:32 * 4];
            [tex getBytes:dst_pixels bytesPerRow:32 * 4 fromRegion:reg mipmapLevel:0];
            tex_px = dst_pixels[0];
            tex_ok = (tex_px == 0xFF112233u && dst_pixels[32 * 32 - 1] == 0xFF112233u);
        }
        snprintf(actual, sizeof(actual), "px=0x%x", tex_px);
        record_case("metal.texture_replace_get_bytes", tier1, tex_ok, "px=0xff112233", actual);

        bool ren_ok = false;
        uint8_t r_bgra[4] = {0, 0, 0, 0};
        if (dev && queue) {
            MTLTextureDescriptor *rtd = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                           width:32
                                                                                          height:32
                                                                                       mipmapped:NO];
            rtd.storageMode = MTLStorageModeShared;
            rtd.usage = MTLTextureUsageShaderRead | MTLTextureUsageRenderTarget;
            id<MTLTexture> rtex = [dev newTextureWithDescriptor:rtd];
            MTLRenderPassDescriptor *rpd = [MTLRenderPassDescriptor renderPassDescriptor];
            rpd.colorAttachments[0].texture = rtex;
            rpd.colorAttachments[0].loadAction = MTLLoadActionClear;
            rpd.colorAttachments[0].storeAction = MTLStoreActionStore;
            rpd.colorAttachments[0].clearColor = MTLClearColorMake(0.25, 0.50, 0.75, 1.0);
            id<MTLCommandBuffer> rcb = [queue commandBuffer];
            id<MTLRenderCommandEncoder> renc = [rcb renderCommandEncoderWithDescriptor:rpd];
            [renc endEncoding];
            [rcb commit];
            [rcb waitUntilCompleted];
            uint8_t out_buf[32 * 32 * 4] = {0};
            [rtex getBytes:out_buf bytesPerRow:32 * 4 fromRegion:MTLRegionMake2D(0, 0, 32, 32) mipmapLevel:0];
            memcpy(r_bgra, out_buf, 4);
            ren_ok = ([rcb error] == nil &&
                      abs((int)r_bgra[0] - 191) <= 2 &&
                      abs((int)r_bgra[1] - 128) <= 2 &&
                      abs((int)r_bgra[2] - 64) <= 2 &&
                      abs((int)r_bgra[3] - 255) <= 2);
        }
        snprintf(actual, sizeof(actual), "bgra=(%u,%u,%u,%u)", r_bgra[0], r_bgra[1], r_bgra[2], r_bgra[3]);
        record_case("metal.render_pass_clear_readback", tier1, ren_ok, "bgra~(191,128,64,255)", actual);
    }
}

static void check_tier3(const char *name, long rc, int err, int wanted, const char *expected) {
    char actual[96];
    snprintf(actual, sizeof(actual), "rc=%ld errno=%d", rc, err);
    record_case(
        name,
        "Tier3IntentionalUnsupported",
        rc == -1 && err == wanted,
        expected,
        actual
    );
}

static void check_tier3_enosys(const char *name, long rc, int err) {
    check_tier3(name, rc, err, ENOSYS, "rc=-1 errno=ENOSYS(78)");
}

static void run_tier3_truthful_tests(void) {
    errno = 0;
    long rc440 = syscall(440, 0, 0, 0, NULL, 0);
    check_tier3("tier3.bsd_440_memorystatus_control", rc440, errno, EPERM, "rc=-1 errno=EPERM(1)");

    errno = 0;
    long rc494 = syscall(494, 0, 0, NULL, NULL, NULL, NULL);
    check_tier3_enosys("tier3.bsd_494_persona", rc494, errno);

    errno = 0;
    long rc242 = syscall(242, "/", 0, NULL, 0);
    check_tier3("tier3.bsd_242_fsctl_unknown_request", rc242, errno, ENOTTY, "rc=-1 errno=ENOTTY(25)");

    errno = 0;
    long rc439 = syscall(439, 0, NULL, NULL);
    check_tier3_enosys("tier3.bsd_439_kas_info", rc439, errno);

    errno = 0;
    long rc446 = syscall(446, 0, 0, NULL);
    check_tier3_enosys("tier3.bsd_446_proc_rlimit_control", rc446, errno);
}

int main(int argc, char **argv) {
    const char *backend = "unknown";
    const char *runtime_version = "26.5";
    for (int i = 1; i + 1 < argc; i++) {
        if (strcmp(argv[i], "--backend") == 0) {
            backend = argv[++i];
        } else if (strcmp(argv[i], "--runtime-version") == 0) {
            runtime_version = argv[++i];
        }
    }

    run_bsd_tier1_tests();
    run_mach_tier1_tests();
    run_iosurface_and_metal_tests();
    run_tier3_truthful_tests();

    size_t passed = 0, failed = 0, t1_pass = 0, t1_tot = 0, t3_pass = 0, t3_tot = 0;
    for (size_t i = 0; i < g_case_count; i++) {
        if (g_cases[i].passed) passed++;
        else failed++;
        if (strcmp(g_cases[i].tier, "Tier3IntentionalUnsupported") == 0) {
            t3_tot++;
            if (g_cases[i].passed) t3_pass++;
        } else {
            t1_tot++;
            if (g_cases[i].passed) t1_pass++;
        }
    }

    fflush(stderr);
    fflush(stdout);
    printf("<<<XSIM_CONTRACT_JSON_BEGIN>>>\n");
    printf("{\n");
    printf("  \"runtime_version\": \"%s\",\n", runtime_version);
    printf("  \"backend\": \"%s\",\n", backend);
    printf("  \"total_tests\": %zu,\n", g_case_count);
    printf("  \"passed_tests\": %zu,\n", passed);
    printf("  \"failed_tests\": %zu,\n", failed);
    printf("  \"tier1_passed\": %zu,\n", t1_pass);
    printf("  \"tier1_total\": %zu,\n", t1_tot);
    printf("  \"tier3_truthful_passed\": %zu,\n", t3_pass);
    printf("  \"tier3_truthful_total\": %zu,\n", t3_tot);
    printf("  \"cases\": [\n");
    for (size_t i = 0; i < g_case_count; i++) {
        char e_name[192], e_exp[256], e_act[320];
        json_escape(g_cases[i].name, e_name, sizeof(e_name));
        json_escape(g_cases[i].expected, e_exp, sizeof(e_exp));
        json_escape(g_cases[i].actual, e_act, sizeof(e_act));
        printf(
            "    {\"name\": \"%s\", \"tier\": \"%s\", \"passed\": %s, \"expected\": \"%s\", \"actual\": \"%s\"}%s\n",
            e_name,
            g_cases[i].tier,
            g_cases[i].passed ? "true" : "false",
            e_exp,
            e_act,
            (i + 1 < g_case_count) ? "," : ""
        );
    }
    printf("  ]\n");
    printf("}\n");
    printf("<<<XSIM_CONTRACT_JSON_END>>>\n");
    fflush(stdout);
    return failed == 0 ? 0 : 1;
}
