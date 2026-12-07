/* XNU fileport_makeport (430) and fileport_makefd (431) for Linux-backed
 * descriptors. These are raw BSD syscall-table entries: they return a result
 * or a negative Darwin errno.
 *
 * The descriptor itself travels to darlingserver by SCM_RIGHTS, so the port
 * names the caller's actual open file description; the server keeps it in a
 * real IKOT_FILEPORT kobject until the last send right is gone. makefd
 * receives a new reference to that same open file description.
 */
#include <stdint.h>

extern long __linux_syscall(int, long, long, long, long, long, long);
extern int xsim_fileport_rpc(uint32_t operation, int fd, uint32_t name, uint64_t address,
                             uint64_t *value, int *new_fd);

#define LINUX_CLOSE 3
#define LINUX_FSTAT 5
#define LINUX_FCNTL 72
#define LINUX_FSTATFS 138
#define LINUX_EVENTFD2 290
#define LINUX_F_SETFD 2
#define LINUX_FD_CLOEXEC 1
#define LINUX_O_CLOEXEC 02000000
#define LINUX_EBADF 9
#define LINUX_EMFILE 24
#define LINUX_ENFILE 23
#define LINUX_EBADMSG 74

#define DARWIN_EIO 5
#define DARWIN_EBADF 9
#define DARWIN_ENFILE 23
#define DARWIN_EMFILE 24
#define DARWIN_EINVAL 22

/* Linux pseudo-filesystems whose descriptors have no sendable XNU fileglob:
 * anon inodes (epoll, which is Darling's kqueue, eventfd, signalfd, timerfd,
 * inotify), pidfds and namespace descriptors. */
#define ANON_INODE_FS_MAGIC 0x09041934L
#define PID_FS_MAGIC 0x50494446L
#define NSFS_MAGIC 0x6e736673L

/* XNU kern_descrip.c:390-403 fg_sendable: vnodes (regular files, directories,
 * devices, FIFOs), sockets, pipes and POSIX shared memory. */
static int linux_sendable(int fd)
{
    unsigned char status[144], filesystem[120];
    long result = __linux_syscall(LINUX_FSTAT, fd, (long)status, 0, 0, 0, 0);
    if (result == -LINUX_EBADF) return -DARWIN_EBADF;
    if (result < 0) return -DARWIN_EBADF;
    unsigned int mode = *(unsigned int *)(status + 24) & 0170000;
    switch (mode) {
    case 0100000: case 0040000: case 0020000: case 0060000:
    case 0010000: case 0140000: case 0120000:
        break;
    default:
        return -DARWIN_EINVAL;
    }
    if (__linux_syscall(LINUX_FSTATFS, fd, (long)filesystem, 0, 0, 0, 0) < 0)
        return -DARWIN_EINVAL;
    long type = *(long *)filesystem;
    if (type == ANON_INODE_FS_MAGIC || type == PID_FS_MAGIC || type == NSFS_MAGIC)
        return -DARWIN_EINVAL;
    return 0;
}

/* kern_descrip.c:5880-5946: EBADF, EINVAL (unsendable type, copyout of the
 * name failed), EFAULT (portnamep), EAGAIN (port allocation). The server
 * performs the copyout into portnamep, so a bad address is EFAULT and the
 * name it created is deallocated, as XNU does. */
long xsim_sys_fileport_makeport(int fd, uint64_t portnamep)
{
    int sendable = linux_sendable(fd);
    if (sendable) return sendable;
    uint64_t name = 0;
    int unused = -1;
    int code = xsim_fileport_rpc(1, fd, 0, portnamep, &name, &unused);
    if (unused >= 0) __linux_syscall(LINUX_CLOSE, unused, 0, 0, 0, 0, 0);
    if (code > 0 || code < -1000) return -DARWIN_EIO;
    /* Server results are Darwin errno; the RPC transport's own failures are
     * Linux EPIPE/ECOMM/EBADMSG and cannot be any fileport result. */
    if (code == -32 || code == -70 || code == -LINUX_EBADMSG) return -DARWIN_EIO;
    return code;
}

/* kern_descrip.c:5978-6049: EINVAL for anything but a send right to an
 * active fileport; the caller's right is copied, not consumed. The new
 * descriptor is the lowest free one and close-on-exec (FP_CLOEXEC). */
long xsim_sys_fileport_makefd(uint32_t port)
{
    uint64_t unused = 0;
    int fd = -1;
    int code = xsim_fileport_rpc(2, -1, port, 0, &unused, &fd);
    if (code == 0 && fd >= 0) {
        long result = __linux_syscall(LINUX_FCNTL, fd, LINUX_F_SETFD, LINUX_FD_CLOEXEC, 0, 0, 0);
        if (result < 0) {
            __linux_syscall(LINUX_CLOSE, fd, 0, 0, 0, 0, 0);
            return -DARWIN_EIO;
        }
        return fd;
    }
    if (fd >= 0) __linux_syscall(LINUX_CLOSE, fd, 0, 0, 0, 0, 0);
    if (code == -LINUX_EBADMSG) {
        /* The reply arrived without its descriptor: Linux could not install
         * it in this process (fdalloc EMFILE in XNU terms). Confirm that
         * from the actual table instead of assuming it. */
        long probe = __linux_syscall(LINUX_EVENTFD2, 0, LINUX_O_CLOEXEC, 0, 0, 0, 0);
        if (probe >= 0) {
            __linux_syscall(LINUX_CLOSE, probe, 0, 0, 0, 0, 0);
            return -DARWIN_EIO;
        }
        if (probe == -LINUX_EMFILE) return -DARWIN_EMFILE;
        if (probe == -LINUX_ENFILE) return -DARWIN_ENFILE;
        return -DARWIN_EIO;
    }
    if (code == 0 || code > 0 || code < -1000 || code == -32 || code == -70) return -DARWIN_EIO;
    return code;
}
