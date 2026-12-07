#ifndef XSIM_SANDBOX_H
#define XSIM_SANDBOX_H
#include <stdint.h>
struct xsim_sandbox_fork { uint64_t token; int gate[2], slot; };
void xsim_sandbox_fork_prepare(struct xsim_sandbox_fork *);
/* These three helpers run under the existing VM fork lock. They issue no
 * RPC or waits; the child closes unrelated concurrent internal gate fds. */
void xsim_sandbox_fork_arm(struct xsim_sandbox_fork *);
void xsim_sandbox_fork_after(struct xsim_sandbox_fork *, long);
void xsim_sandbox_fork_retire(struct xsim_sandbox_fork *);
void xsim_sandbox_fork_finish(struct xsim_sandbox_fork *, long);
#endif
