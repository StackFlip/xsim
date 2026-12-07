#ifndef XSIM_PTHREAD_COMPAT_H
#define XSIM_PTHREAD_COMPAT_H

#include <stdint.h>

typedef void *xsim_pthread_t;
typedef void xsim_pthread_attr_t;
typedef void *xsim_workgroup_t;

struct xsim_pthread_workgroup_functions {
    int version;
    int (*create_with_workgroup)(xsim_pthread_t *, xsim_workgroup_t,
                                 const xsim_pthread_attr_t *,
                                 void *(*)(void *), void *);
};

void pthread_install_workgroup_functions_np(const struct xsim_pthread_workgroup_functions *);
int pthread_create_with_workgroup_np(xsim_pthread_t *, xsim_workgroup_t,
                                    const xsim_pthread_attr_t *, void *(*)(void *), void *);
int _pthread_workqueue_add_cooperativethreads(int, unsigned long);
int _pthread_workqueue_allow_send_signals(int);
void pthread_yield_np(void);

#endif
