#ifndef XSIM_FILESYSTEM_IDENTITY_H
#define XSIM_FILESYSTEM_IDENTITY_H
#include <stdint.h>
/* Raw negative Darwin errno. Caller holds the descriptor until packing ends. */
int xsim_filesystem_identity(int fd, uint32_t pair[2]);
#endif
