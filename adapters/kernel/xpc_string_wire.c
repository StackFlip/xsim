/* Opt-in correction for Darling's host XPC string serializer. Its declared
 * wire length must include the terminating NUL, which writeString: already
 * emits. This module is macOS-host-only and never replaces Apple methods. */
#include <stddef.h>
#include <stdint.h>

extern void *xpc_string_create(const char *), *object_getClass(void *);
extern void *sel_registerName(const char *), *class_getInstanceMethod(void *, void *);
extern void *method_getImplementation(void *), *method_setImplementation(void *, void *);
extern size_t xpc_string_get_length(void *);
extern const char *xpc_string_get_string_ptr(void *), *getenv(const char *);
extern void xpc_release(void *), exit(int);
extern int printf(const char *, ...), fflush(void *), strcmp(const char *, const char *);
extern void *objc_msgSend(void *, void *, ...);
struct ImageInfo { const char *name; void *base; const char *symbol; void *address; };
extern int dladdr(const void *, struct ImageInfo *);

static signed char serialize_string(void *self, void *selector, void *serializer)
{
    (void)selector;
    size_t length = xpc_string_get_length(self);
    const char *string = xpc_string_get_string_ptr(self);
    if (!string || length >= UINT32_MAX) return 0;
    signed char (*write_u32)(void *, void *, uint32_t) = (void *)objc_msgSend;
    signed char (*write_string)(void *, void *, const char *) = (void *)objc_msgSend;
    return write_u32(serializer, sel_registerName("writeU32:"), 0x9000) &&
           write_u32(serializer, sel_registerName("writeU32:"), (uint32_t)length + 1) &&
           write_string(serializer, sel_registerName("writeString:"), string);
}

__attribute__((constructor)) static void install_host_string_serializer(void)
{
    const char *enabled = getenv("XSIM_HOST_XPC_STRING_WIRE");
    if (!enabled) return;
    if (strcmp(enabled, "1")) exit(78);
    void *sample = xpc_string_create("");
    void *method = sample ? class_getInstanceMethod(object_getClass(sample),
                                                   sel_registerName("serialize:")) : 0;
    struct ImageInfo image = {0};
    /* serialize: is Darling's source-owned ObjC serializer contract. Apple's
     * XPC objects do not supply it. Refuse any unexpected implementation. */
    if (!method || !dladdr(method_getImplementation(method), &image) || !image.name ||
        strcmp(image.name, "/usr/lib/system/libxpc.dylib")) {
        printf("Host XPC string correction unavailable\n"); fflush(0); exit(78);
    }
    method_setImplementation(method, (void *)serialize_string);
    xpc_release(sample);
    printf("Host XPC string wire length includes the terminating NUL\n"); fflush(0);
}
