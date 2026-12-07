#ifndef XSIM_BOOTSTRAP_SPAWN_H
#define XSIM_BOOTSTRAP_SPAWN_H
#include <stdint.h>
typedef int (*xsim_spawn_function)(int *,const char *,const void *,const void *,char *const *,char *const *);
/* Own one actual send-right reference per captured attribute action. */
int xsim_bootstrap_spawn_capture(void *attributes,uint32_t port,int which);
int xsim_bootstrap_spawn_cancel(const void *attributes);
unsigned int xsim_bootstrap_spawn_pending(void);
/* Apply only SETEXEC bootstrap actions, then delegate to the real spawn.
 * Restore the previous actual task special port on failure. */
int xsim_bootstrap_spawn_invoke(xsim_spawn_function,int *,const char *,const void *,
                                const void *,char *const *,char *const *);
#endif
