/* The actual loader gate. RPC closure must be acknowledged before guest entry.
 * A valid UNKNOWN reply closes the phase without granting any signing status.
 */
#ifndef XSIM_STARTUP_COMMIT_H
#define XSIM_STARTUP_COMMIT_H
#include <stdint.h>
#include <unistd.h>
static int xsim_startup_commit(int fd, uint64_t offset, uint64_t size, uint64_t header)
{
    uint64_t epoch = 0;
    uint32_t pid = 0, version = 0, closed = 0;
    (void)dserver_rpc_main_image_commit(fd, offset, size, header, &epoch, &pid, &version, &closed);
    if (fd >= 0) close(fd);
    return closed == 1 ? 0 : 125;
}
#endif
