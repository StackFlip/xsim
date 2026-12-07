/* Private S2C mmap extension. These bits are stripped before Linux mmap.
 * Only the S2C mmap call site uses this helper; ordinary syscalls are intact.
 */
#ifndef XSIM_REMAP_MMAP_H
#define XSIM_REMAP_MMAP_H
#define XSIM_REMAP_NONE 0x40000000
#define XSIM_REMAP_COPY 0x20000000

/* Use raw Linux return values throughout (negative errno, never libc errno). */
static long xsim_remap_mmap(long address, long size, long protection,
                           long flags, long fd, long offset)
{
    int nofork = (protection & XSIM_REMAP_NONE) != 0;
    int private_copy = (protection & XSIM_REMAP_COPY) != 0;
    protection &= ~(XSIM_REMAP_NONE | XSIM_REMAP_COPY);
    if (private_copy) flags = (flags & ~1L) | 2; /* MAP_SHARED -> MAP_PRIVATE */
    /* Establish inheritance before a destructive replacement. mremap moves
     * this prepared VMA (including DONTFORK) into precisely the target span.
     * Failed preparation leaves the old target mapping untouched.
     */
    int replace = nofork && (flags & 0x10); /* MAP_FIXED */
    long result = __linux_syscall(9, replace ? 0 : address, size, protection,
                                  replace ? flags & ~0x10L : flags, fd, offset);
    if (result < 0 && result >= -4095) return result;
    if (nofork) {
        long error = __linux_syscall(28, result, size, 10, 0, 0, 0); /* MADV_DONTFORK */
        if (error) {
            __linux_syscall(11, result, size, 0, 0, 0, 0);
            return error;
        }
    }
    if (replace) {
        long moved = __linux_syscall(25, result, size, size, 3, address, 0);
        if (moved < 0 && moved >= -4095) __linux_syscall(11, result, size, 0, 0, 0, 0);
        return moved;
    }
    return result;
}
#endif
