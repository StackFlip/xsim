/* Pre-guest descriptor/mapping observation only. No signing or process authority.
 * The static loader owns the descriptor opened for its actual MH_EXECUTE load.
 * Neither an O_RDONLY descriptor nor a read-only mount proves trust policy.
 */
#ifndef XSIM_MAIN_IMAGE_DESCRIPTOR_H
#define XSIM_MAIN_IMAGE_DESCRIPTOR_H
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/sysmacros.h>
#include <unistd.h>

struct xsim_main_descriptor {
    uint64_t device, inode, file_size, slice_offset, slice_size;
    uintptr_t header;
    int mount_readonly;
};

static int xsim_main_descriptor_observe(int fd, uint64_t offset, uint64_t size,
        uintptr_t header_address, struct xsim_main_descriptor *result)
{
    struct stat file;
    struct statvfs mount;
    uint32_t header[8];
    if (!result) return EINVAL;
    memset(result, 0, sizeof(*result));
    if (fd < 0 || !header_address) return EINVAL;
    if (fstat(fd, &file) || fstatvfs(fd, &mount)) return errno;
    if (!S_ISREG(file.st_mode) || file.st_size < 0 ||
            offset > (uint64_t)file.st_size || size < sizeof(header) ||
            size > (uint64_t)file.st_size - offset || offset > INT64_MAX)
        return ENOEXEC;
    ssize_t count;
    do { count = pread(fd, header, sizeof(header), (off_t)offset); }
    while (count < 0 && errno == EINTR);
    if (count != sizeof(header)) return count < 0 ? errno : EIO;
    if (header[0] != 0xfeedfacf || header[1] != 0x01000007 || header[3] != 2 ||
            !header[4] || header[4] > 1024 || header[5] > 1024 * 1024 ||
            header[5] > size - sizeof(header)) return ENOEXEC;
    size_t covered = sizeof(header) + header[5];
    if (header_address > UINTPTR_MAX - covered) return EINVAL;
    FILE *maps = fopen("/proc/self/maps", "re");
    if (!maps) return errno;
    char line[4096];
    int matched = 0;
    while (fgets(line, sizeof(line), maps)) {
        unsigned long begin, end, map_offset;
        unsigned dev_major, dev_minor;
        unsigned long long inode;
        char permissions[5] = {0};
        if (sscanf(line, "%lx-%lx %4s %lx %x:%x %llu", &begin, &end,
                permissions, &map_offset, &dev_major, &dev_minor, &inode) != 7)
            continue;
        if (header_address < begin || header_address >= end) continue;
        if (header_address + covered > end || permissions[0] != 'r' ||
                permissions[2] != 'x' || permissions[3] != 'p' ||
                inode != file.st_ino || dev_major != major(file.st_dev) ||
                dev_minor != minor(file.st_dev) || offset < header_address - begin ||
                map_offset != offset - (header_address - begin)) break;
        matched = 1;
        break;
    }
    int error = ferror(maps) ? EIO : matched ? 0 : ESTALE;
    fclose(maps);
    if (error) return error;
    /* Compare every command byte through the actual current memory descriptor.
     * This is before guest execution and does not certify later page integrity.
     */
    int memory = open("/proc/self/mem", O_RDONLY | O_CLOEXEC);
    if (memory < 0) return errno;
    unsigned char disk[4096], mapped[4096];
    for (size_t at = 0; !error && at < covered;) {
        size_t amount = covered - at;
        if (amount > sizeof(disk)) amount = sizeof(disk);
        do { count = pread(fd, disk, amount, (off_t)(offset + at)); }
        while (count < 0 && errno == EINTR);
        if (count != (ssize_t)amount) { error = count < 0 ? errno : EIO; break; }
        do { count = pread(memory, mapped, amount, (off_t)(header_address + at)); }
        while (count < 0 && errno == EINTR);
        if (count != (ssize_t)amount) { error = count < 0 ? errno : EIO; break; }
        if (memcmp(disk, mapped, amount)) error = ESTALE;
        at += amount;
    }
    close(memory);
    if (error) return error;
    *result = (struct xsim_main_descriptor){file.st_dev, file.st_ino,
        (uint64_t)file.st_size, offset, size, header_address,
        !!(mount.f_flag & ST_RDONLY)};
    return 0;
}
#endif
