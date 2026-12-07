#ifndef XSIM_WORKQUEUE_H
#define XSIM_WORKQUEUE_H
#include <stddef.h>
#include <stdint.h>
struct xsim_workqueue_config {
    uint32_t flags,version;
    void (*kevent_callback)(void **,int *);
    void (*workloop_callback)(uint64_t *,void **,int *);
    void (*worker_callback)(unsigned long);
    uint64_t queue_serial_offset,queue_label_offset;
};
struct xsim_kevent_qos {
    uint64_t ident;
    int16_t filter;uint16_t flags;int32_t qos;
    uint64_t udata;uint32_t fflags,xflags;
    int64_t data;uint64_t ext[4];
};
int xsim_pthread_workqueue_setup(const struct xsim_workqueue_config *,size_t);
int xsim_pthread_workqueue_addthreads(int,unsigned long);
int xsim_pthread_workqueue_add_cooperativethreads(int,unsigned long);
int xsim_pthread_workqueue_supported(void);
int xsim_pthread_workqueue_set_event_manager_priority(unsigned long);
long xsim_sys_kevent_qos(int,const struct xsim_kevent_qos *,int,struct xsim_kevent_qos *,int,
                         void *,unsigned long *,unsigned int);
#endif
