#ifndef XSIM_DISPLAY_XPC_ABI_H
#define XSIM_DISPLAY_XPC_ABI_H
#include <stdint.h>
#include <stddef.h>
typedef void *xpc_object_t;
typedef void *xpc_connection_t;
typedef void *dispatch_queue_t;
extern const unsigned char _xpc_type_dictionary, _xpc_type_connection;
extern const void *xpc_get_type(xpc_object_t);
extern xpc_connection_t xpc_connection_create(const char *, dispatch_queue_t);
extern xpc_connection_t xpc_connection_create_mach_service(const char *, dispatch_queue_t, uint64_t);
extern void xpc_connection_set_event_handler(xpc_connection_t, void (^)(xpc_object_t));
extern void xpc_connection_set_target_queue(xpc_connection_t, dispatch_queue_t);
extern void xpc_connection_activate(xpc_connection_t);
extern void xpc_connection_cancel(xpc_connection_t);
extern void xpc_connection_set_context(xpc_connection_t, void *);
extern void xpc_connection_set_finalizer_f(xpc_connection_t, void (*)(void *));
extern void xpc_connection_send_message(xpc_connection_t, xpc_object_t);
extern void xpc_connection_send_barrier(xpc_connection_t, void (^)(void));
extern xpc_object_t xpc_connection_send_message_with_reply_sync(xpc_connection_t, xpc_object_t);
extern xpc_object_t xpc_endpoint_create(xpc_connection_t);
extern uint32_t xpc_endpoint_copy_listener_port_4sim(xpc_object_t);
extern xpc_object_t xpc_dictionary_create(const char *const *, const xpc_object_t *, size_t);
extern xpc_object_t xpc_dictionary_create_reply(xpc_object_t);
extern void xpc_dictionary_set_uint64(xpc_object_t, const char *, uint64_t);
extern void xpc_dictionary_set_double(xpc_object_t, const char *, double);
extern void xpc_dictionary_set_bool(xpc_object_t, const char *, _Bool);
extern uint64_t xpc_dictionary_get_uint64(xpc_object_t, const char *);
extern void xpc_dictionary_set_string(xpc_object_t, const char *, const char *);
extern void xpc_dictionary_set_data(xpc_object_t, const char *, const void *, size_t);
extern const void *xpc_dictionary_get_data(xpc_object_t, const char *, size_t *);
extern xpc_object_t xpc_dictionary_get_value(xpc_object_t, const char *);
extern void xpc_dictionary_set_value(xpc_object_t, const char *, xpc_object_t);
extern void xpc_dictionary_set_mach_send(xpc_object_t, const char *, uint32_t);
extern uint32_t xpc_dictionary_copy_mach_send(xpc_object_t, const char *);
extern char *xpc_copy_description(xpc_object_t);
extern void xpc_release(xpc_object_t);
extern size_t xpc_shmem_map(xpc_object_t, void **);
extern dispatch_queue_t dispatch_queue_create(const char *, void *);
extern void dispatch_main(void) __attribute__((noreturn));
#endif
