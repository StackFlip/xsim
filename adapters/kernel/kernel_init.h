#ifndef XSIM_KERNEL_INIT_H
#define XSIM_KERNEL_INIT_H
#include <stddef.h>
#include <stdint.h>

/* Apple's version 1–4 prefix is unchanged. Darling appended private callbacks
 * at the location later used by Apple's version 5 typed allocation callbacks.
 * This declaration describes the old Darling table, not the modern Apple one.
 */
struct xsim_kernel_functions {
    unsigned long version;
    uintptr_t callbacks[12];
    int (*dyld_func_lookup)(const char *, void **);
    void (*posix_spawn_prepare)(void);
    void (*posix_spawn_parent)(void);
    void (*posix_spawn_child)(void);
    void (*kqueue_closed_fd)(int);
    int (*kqueue_close)(int);
};

/* Published Libc initializer ABI. Version2 passes flags to the genuine
 * Libsystem callbacks; its original registration table remains read-only. */
struct xsim_libc_functions {
    unsigned long version;
    void (*atfork_prepare)(void);
    void (*atfork_parent)(void);
    void (*atfork_child)(void);
    char *(*dirhelper)(int,char *,size_t);
    void (*atfork_prepare_v2)(unsigned int,...);
    void (*atfork_parent_v2)(unsigned int,...);
    void (*atfork_child_v2)(unsigned int,...);
};

int xsim_libc_functions_install(const struct xsim_libc_functions *);
const struct xsim_libc_functions *xsim_libc_functions_registered(void);
long xsim_sys_posix_spawn(int *,const char *,const void *,char **,char **);

const struct xsim_kernel_functions *xsim_kernel_functions_prepare(
    const struct xsim_kernel_functions *, const char *const []);

#endif
