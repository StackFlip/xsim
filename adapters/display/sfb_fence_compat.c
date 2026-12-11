/* Intel Xcode 26 SFB fence cancellation compatibility for Darling.
 * Apple's wait group leaves before dispatch cancellation releases its weakly
 * mapped fence object. On Darling that cleanup can lag behind an immediate
 * reuse. Preserve Apple's actual wait, then wait for its original cancellation
 * handler AND block disposal. No timeout is discarded and no fence is bypassed.
 * This module accepts only the supplied SFB's checked function offsets. */
#include <stdint.h>

typedef void *Object;
typedef void *Selector;
typedef void *Class;
struct DlInfo { const char *path; void *base; const char *symbol; void *address; };
struct Block { void *isa; int flags, reserved; void (*invoke)(struct Block *); void *descriptor; };
struct Context {
    Object fence;
    struct Block *original;
    void *completed;
    unsigned references;
    struct Context *next;
};
extern void *dlsym(void *, const char *);
extern int dladdr(const void *, struct DlInfo *);
extern Class objc_getClass(const char *);
extern Selector sel_registerName(const char *);
extern void *class_getInstanceMethod(Class, Selector);
extern void *method_getImplementation(void *);
extern void *method_setImplementation(void *, void *);
extern void *_Block_copy(const void *);
extern void _Block_release(const void *);
extern void *dispatch_group_create(void);
extern void dispatch_group_enter(void *);
extern void dispatch_group_leave(void *);
extern long dispatch_group_wait(void *, uint64_t);
extern void dispatch_release(void *);
extern void dispatch_set_context(void *, void *);
extern void dispatch_source_set_cancel_handler_f(void *, void (*)(void *));
extern void os_unfair_lock_lock(uint32_t *);
extern void os_unfair_lock_unlock(uint32_t *);
extern void *calloc(unsigned long, unsigned long);
extern void free(void *);
extern int printf(const char *, ...);
extern int fflush(void *);

static void (*originalSetCancel)(void *, const void *);
#if defined(__x86_64__)
static unsigned char (*originalWait)(Object, Selector, uint64_t);
static void (*originalDealloc)(Object, Selector);
#endif
static uintptr_t supportedCancelInvoke;
static struct Context *contexts;
static uint32_t contextLock;

static void releaseContext(struct Context *context)
{
    if (__atomic_sub_fetch(&context->references, 1, __ATOMIC_ACQ_REL) == 0) {
        dispatch_release(context->completed);
        free(context);
    }
}

static void cancelCompleted(void *opaque)
{
    struct Context *context = opaque;
    context->original->invoke(context->original);
    /* The copied block owns a captured reference to the original Apple
     * fence. Drop it before announcing completion to the reuse waiter. */
    _Block_release(context->original);
    context->original = 0;
    dispatch_group_leave(context->completed);
    releaseContext(context);
}

void dispatch_source_set_cancel_handler(void *source, const void *handler)
{
    if (!originalSetCancel) __builtin_trap();
    const struct Block *block = handler;
    if (!block || !supportedCancelInvoke || (uintptr_t)block->invoke != supportedCancelInvoke) {
        originalSetCancel(source, handler);
        return;
    }
    /* Verified supplied Intel block ABI: self at 48, receive port at 56. */
    Object fence = *(Object const *)((const unsigned char *)block + 48);
    struct Context *context = calloc(1, sizeof(*context));
    if (!context) __builtin_trap();
    context->fence = fence;
    context->original = _Block_copy(handler);
    context->completed = dispatch_group_create();
    context->references = 2; /* Weak-list owner and cancellation handler. */
    dispatch_group_enter(context->completed);
    os_unfair_lock_lock(&contextLock);
    context->next = contexts; contexts = context;
    os_unfair_lock_unlock(&contextLock);
    /* This private Apple source's event block does not use source context.
     * A C cancel callback avoids creating another captured fence reference. */
    dispatch_set_context(source, context);
    dispatch_source_set_cancel_handler_f(source, cancelCompleted);
}

#if defined(__x86_64__)
static unsigned char waitForCancellation(Object fence, Selector selector, uint64_t timeout)
{
    struct Context *context = 0;
    os_unfair_lock_lock(&contextLock);
    for (struct Context *c = contexts; c; c = c->next) {
        if (c->fence == fence) {
            context = c; __atomic_add_fetch(&c->references, 1, __ATOMIC_RELAXED); break;
        }
    }
    os_unfair_lock_unlock(&contextLock);
    unsigned char result = originalWait(fence, selector, timeout);
    if (result && context) result = dispatch_group_wait(context->completed, timeout) == 0;
    if (context) releaseContext(context);
    return result;
}

static void fenceDeallocated(Object fence, Selector selector)
{
    struct Context *removed = 0;
    os_unfair_lock_lock(&contextLock);
    struct Context **link = &contexts;
    while (*link) {
        if ((*link)->fence == fence) { removed = *link; *link = removed->next; break; }
        link = &(*link)->next;
    }
    os_unfair_lock_unlock(&contextLock);
    if (removed) releaseContext(removed);
    originalDealloc(fence, selector);
}
#endif

int xsim_sfb_prepare_fences(void *library)
{
#if defined(__x86_64__)
    if (supportedCancelInvoke) return 0;
    struct DlInfo image = {0};
    void *acquire = dlsym(library, "SFBSwapchainAcquireSurfaceFence");
    if (!acquire || !dladdr(acquire, &image) ||
        (uintptr_t)acquire - (uintptr_t)image.base != 0x9c6c) return -1;
    Class fence = objc_getClass("_SFBSwapSurfaceFence");
    void *wait = class_getInstanceMethod(fence, sel_registerName("waitWithTimeout:"));
    void *dealloc = class_getInstanceMethod(fence, sel_registerName("dealloc"));
    if (!wait || !dealloc ||
        (uintptr_t)method_getImplementation(wait) - (uintptr_t)image.base != 0xab7a ||
        (uintptr_t)method_getImplementation(dealloc) - (uintptr_t)image.base != 0xab40) return -1;
    originalWait = method_getImplementation(wait);
    originalDealloc = method_getImplementation(dealloc);
    method_setImplementation(wait, (void *)waitForCancellation);
    method_setImplementation(dealloc, (void *)fenceDeallocated);
    supportedCancelInvoke = (uintptr_t)image.base + 0xaa81;
    printf("Apple SFB original wait + cancellation completion adapter enabled\n"); fflush(0);
    return 0;
#else
    (void)library;
    return -1;
#endif
}

__attribute__((constructor)) static void loadOriginalCancel(void)
{
    /* Darwin RTLD_NEXT. Resolve once, before any intercepted source setup. */
    originalSetCancel = dlsym((void *)(intptr_t)-1, "dispatch_source_set_cancel_handler");
    if (!originalSetCancel) __builtin_trap();
}
