#ifndef XSIM_WATCHPORTS_H
#define XSIM_WATCHPORTS_H
#include <stdint.h>
/* Negative Darwin errno. The server authenticates every operation against the
 * caller process and retained task generation; tokens confer no authority. */
int xsim_watchports_rpc(uint32_t operation, uint64_t token,
                       const uint32_t *names, uint32_t count,
                       int32_t child_pid, uint64_t *value);
#endif
