/* Darling's GNUstep NSConcreteMapTable backend does not register Objective-C
 * weak slots. Apple's SFB uses weak maps for both swaps and reuse fences.
 * Adapt only its supported object/integer-key, weak-value configurations.
 * Strong tables and unsupported pointer personalities keep their original
 * implementation. The actual objc weak runtime owns zeroing/lifetime checks. */
#include <stdint.h>

@interface NSObject { Class isa; }
+ (id)alloc;
- (id)init;
- (id)retain;
- (oneway void)release;
- (id)autorelease;
- (unsigned long)retainCount;
- (void)dealloc;
- (unsigned char)isEqual:(id)other;
@end
@interface NSMapTable : NSObject
- (id)initWithKeyOptions:(unsigned long)keys valueOptions:(unsigned long)values
                capacity:(unsigned long)capacity;
@end
@interface NSMutableArray : NSObject
- (void)addObject:(id)object;
- (id)objectEnumerator;
@end

extern Class objc_getClass(const char *);
extern Class object_getClass(id);
extern const char *class_getName(Class);
extern SEL sel_registerName(const char *);
extern void *class_getInstanceMethod(Class, SEL);
extern void *method_getImplementation(void *);
extern void *method_setImplementation(void *, void *);
extern unsigned char class_addMethod(Class, SEL, void *, const char *);
extern id objc_storeWeak(id *, id);
extern id objc_loadWeakRetained(id *);
extern void objc_destroyWeak(id *);
extern void *calloc(unsigned long, unsigned long);
extern void free(void *);
extern void os_unfair_lock_lock(uint32_t *);
extern void os_unfair_lock_unlock(uint32_t *);
extern int printf(const char *, ...);
extern int fflush(void *);
extern char *getenv(const char *);
extern const void *_CFTryRetain(const void *);
extern unsigned char _CFIsDeallocating(const void *);
extern long CFGetRetainCount(const void *);

/* Darling's default CF bridge class __NSCFType implements retain/release,
 * but inherits NSObject's separate side-table weak retention. Built-in CF
 * collection bridge classes supply these hooks; custom registered CF types
 * (including Apple's SFB objects) need the same CF-aware behavior. */
static unsigned char cfAllowsWeak(id object, SEL selector)
{ (void)selector; return !_CFIsDeallocating(object); }
static unsigned char cfRetainWeak(id object, SEL selector)
{ (void)selector; return _CFTryRetain(object) != 0; }
static unsigned char cfIsDeallocating(id object, SEL selector)
{ (void)selector; return _CFIsDeallocating(object); }
static unsigned long cfRetainCount(id object, SEL selector)
{ (void)selector; return (unsigned long)CFGetRetainCount(object); }

struct Entry { id key; id value; struct Entry *next; };
@interface XsimWeakMap : NSMapTable {
    struct Entry *_entries;
    unsigned long _keyOptions;
    unsigned long _valueOptions;
    uint32_t _mutex;
}
@end

@implementation XsimWeakMap
- (id)initWithKeyOptions:(unsigned long)keys valueOptions:(unsigned long)values
                capacity:(unsigned long)capacity
{
    if (getenv("XSIM_WEAK_MAP_TRACE")) {
        printf("weak map initializer keys=%lx values=%lx\n", keys, values); fflush(0);
    }
    (void)capacity;
    self = [super init];
    if (self) { _keyOptions = keys; _valueOptions = values; _entries = 0; _mutex = 0; }
    return self;
}
- (unsigned char)matches:(id)a other:(id)b
{
    return a == b || (_keyOptions == 0 && [a isEqual:b]);
}
- (id)objectForKey:(id)key
{
    if (!key) return (id)0;
    os_unfair_lock_lock(&_mutex);
    id value = (id)0;
    for (struct Entry *e = _entries; e; e = e->next) {
        if ([self matches:key other:e->key]) { value = objc_loadWeakRetained(&e->value); break; }
    }
    os_unfair_lock_unlock(&_mutex);
    if (getenv("XSIM_WEAK_MAP_TRACE")) {
        printf("weak map lookup map=%p key=%p value=%p class=%s retained-count=%lu\n",
            self, key, value, value ? class_getName(object_getClass(value)) : "nil",
            value ? [value retainCount] : 0); fflush(0);
    }
    return [value autorelease];
}
- (void)setObject:(id)object forKey:(id)key
{
    if (!key || !object) return;
    /* Allocate a stable slot: moving registered weak addresses is invalid. */
    struct Entry *fresh = calloc(1, sizeof(*fresh));
    if (!fresh) __builtin_trap();
    fresh->key = _keyOptions == 0 ? [key retain] : key;
    os_unfair_lock_lock(&_mutex);
    struct Entry *entry;
    for (entry = _entries; entry; entry = entry->next)
        if ([self matches:key other:entry->key]) break;
    if (!entry) { entry = fresh; entry->next = _entries; _entries = entry; fresh = 0; }
    objc_storeWeak(&entry->value, object);
    os_unfair_lock_unlock(&_mutex);
    if (getenv("XSIM_WEAK_MAP_TRACE")) {
        printf("weak map store map=%p key=%p value=%p class=%s retained-count=%lu\n",
            self, key, object, class_getName(object_getClass(object)), [object retainCount]); fflush(0);
    }
    if (fresh) { if (_keyOptions == 0) [fresh->key release]; free(fresh); }
}
- (void)removeObjectForKey:(id)key
{
    os_unfair_lock_lock(&_mutex);
    struct Entry **link = &_entries, *removed = 0;
    while (*link) {
        if ([self matches:key other:(*link)->key]) { removed = *link; *link = removed->next; break; }
        link = &(*link)->next;
    }
    if (removed) objc_destroyWeak(&removed->value);
    os_unfair_lock_unlock(&_mutex);
    if (removed) { if (_keyOptions == 0) [removed->key release]; free(removed); }
}
- (unsigned long)count
{
    os_unfair_lock_lock(&_mutex);
    unsigned long count = 0;
    for (struct Entry *e = _entries; e; e = e->next) {
        id value = objc_loadWeakRetained(&e->value);
        if (value) { ++count; [value autorelease]; }
    }
    os_unfair_lock_unlock(&_mutex);
    return count;
}
- (void)removeAllObjects
{
    os_unfair_lock_lock(&_mutex);
    struct Entry *entries = _entries; _entries = 0;
    for (struct Entry *e = entries; e; e = e->next) objc_destroyWeak(&e->value);
    os_unfair_lock_unlock(&_mutex);
    while (entries) {
        struct Entry *next = entries->next;
        if (_keyOptions == 0) [entries->key release];
        free(entries); entries = next;
    }
}
- (id)objectEnumerator
{
    NSMutableArray *array = [[NSMutableArray alloc] init];
    os_unfair_lock_lock(&_mutex);
    for (struct Entry *e = _entries; e; e = e->next) {
        id value = objc_loadWeakRetained(&e->value);
        if (value) { [array addObject:value]; [value autorelease]; }
    }
    os_unfair_lock_unlock(&_mutex);
    id enumerator = [[array objectEnumerator] retain];
    [array release];
    return [enumerator autorelease];
}
- (void)dealloc
{
    [self removeAllObjects];
    [super dealloc];
}
@end

static id (*originalInit)(id, SEL, unsigned long, unsigned long, unsigned long);
static id initializeWeakMap(id self, SEL selector, unsigned long keys,
                            unsigned long values, unsigned long capacity)
{
    if (getenv("XSIM_WEAK_MAP_TRACE")) {
        printf("weak map dispatch keys=%lx values=%lx\n", keys, values); fflush(0);
    }
    if ((keys == 0 || keys == 0x502) && (values == 5 || values == 0x205)) {
        [self release];
        return [[XsimWeakMap alloc] initWithKeyOptions:keys valueOptions:values capacity:capacity];
    }
    return originalInit(self, selector, keys, values, capacity);
}

__attribute__((constructor)) static void installWeakMaps(void)
{
    Class cf = objc_getClass("__NSCFType");
    if (!cf) __builtin_trap();
    class_addMethod(cf, sel_registerName("allowsWeakReference"), (void *)cfAllowsWeak, "c@:");
    class_addMethod(cf, sel_registerName("retainWeakReference"), (void *)cfRetainWeak, "c@:");
    class_addMethod(cf, sel_registerName("_tryRetain"), (void *)cfRetainWeak, "c@:");
    class_addMethod(cf, sel_registerName("_isDeallocating"), (void *)cfIsDeallocating, "c@:");
    class_addMethod(cf, sel_registerName("retainCount"), (void *)cfRetainCount, "Q@:");
    Class concrete = objc_getClass("NSConcreteMapTable");
    void *method = class_getInstanceMethod(concrete,
        sel_registerName("initWithKeyOptions:valueOptions:capacity:"));
    if (!method) __builtin_trap();
    originalInit = method_getImplementation(method);
    method_setImplementation(method, (void *)initializeWeakMap);
    if (getenv("XSIM_WEAK_MAP_TRACE")) { printf("weak map adapter installed\n"); fflush(0); }
}
