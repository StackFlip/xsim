/* The touch and key library that iOS loads through SIMULATOR_HID_SYSTEM_MANAGER.
 *
 * SimulatorClient, a part of iOS, opens this bundle inside backboardd and makes
 * one instance of its principal class. The instance adds virtual input services
 * to the event system of iOS, as real hardware would: the touch screen, the
 * buttons on the case and a keyboard. Events come from indigo-input-bridge with
 * our own messages (input_protocol.h).
 *
 * Not yet: the proximity sensor, game controllers, a pencil and a mouse. */
#include <stdint.h>
#include "bootstrap_legacy.h"
#include "bootstrap_retry.h"
#include "input_protocol.h"

typedef unsigned char Boolean8;
typedef const void *CFRef;
typedef void *Service;
typedef void *EventSystem;
typedef void *Queue;

/* What IOKit asks a virtual service, in its order. Version 2 has the last one. */
struct ServiceCallbacks {
    uint64_t version;
    Boolean8 (*open)(void *target, void *context, uint32_t options);
    void (*close)(void *target, void *context, uint32_t options);
    CFRef (*copy_property)(void *target, void *context, CFRef key);
    Boolean8 (*set_property)(void *target, void *context, CFRef key, CFRef value);
    void (*set_event_callback)(void *target, void *context, void *callback, Service service);
    void (*schedule)(void *target, void *context, Queue queue);
    void (*unschedule)(void *target, void *context, Queue queue);
    CFRef (*copy_event)(void *target, void *context, uint32_t type, CFRef matching, uint32_t options);
    int (*set_output_event)(void *target, void *context, CFRef event);
    CFRef (*copy_matching_event)(void *target, void *context, CFRef matching);
};
_Static_assert(sizeof(struct ServiceCallbacks) == 88, "service callbacks");

extern Service _IOHIDServiceCreateVirtual(CFRef allocator, uint64_t sender, const struct ServiceCallbacks *callbacks,
                                          void *target, void *context);
extern void _IOHIDEventSystemAddService(EventSystem, Service);
extern void _IOHIDServiceDispatchEvent(Service, CFRef event);
extern CFRef IOHIDEventCreateDigitizerEvent(CFRef, uint64_t time, uint32_t transducer, uint32_t index, uint32_t identity,
                                            uint32_t mask, uint32_t buttons, double x, double y, double z,
                                            double pressure, double barrel, int range, int touch, uint32_t options);
extern CFRef IOHIDEventCreateDigitizerFingerEvent(CFRef, uint64_t time, uint32_t index, uint32_t identity, uint32_t mask,
                                                  double x, double y, double z, double pressure, double twist, int range,
                                                  int touch, uint32_t options);
extern CFRef IOHIDEventCreateKeyboardEvent(CFRef, uint64_t time, uint32_t page, uint32_t usage, int down,
                                           uint32_t options);
extern void IOHIDEventSetIntegerValue(CFRef event, uint32_t field, long value);
extern void IOHIDEventAppendEvent(CFRef parent, CFRef child, uint32_t options);

enum { DIGITIZER_RANGE = 1, DIGITIZER_TOUCH = 2, DIGITIZER_POSITION = 4, DIGITIZER_IDENTITY = 32 };
enum { TRANSDUCER_HAND = 3, FIELD_DISPLAY_INTEGRATED = (11 << 16) + 25 };
enum { PAGE_DESKTOP = 1, PAGE_KEYBOARD = 7, PAGE_TELEPHONY = 11, PAGE_CONSUMER = 12, PAGE_DIGITIZER = 13 };
enum { NUMBER_INT32 = 3, UTF8 = 0x08000100 };
enum { RIGHT_RECEIVE = 1, MAKE_SEND = 20, COPY_SEND = 19, SEND = 1, RECEIVE = 2, SEND_TIMEOUT = 0x10 };

extern const struct DictionaryKeyCallBacks kCFTypeDictionaryKeyCallBacks;
extern const struct DictionaryValueCallBacks kCFTypeDictionaryValueCallBacks;
extern const struct ArrayCallBacks kCFTypeArrayCallBacks;
extern const CFRef kCFBooleanTrue;
extern CFRef CFRetain(CFRef);
extern void CFRelease(CFRef);
extern CFRef CFNumberCreate(CFRef, long, const void *);
extern CFRef CFArrayCreate(CFRef, const void **, long, const struct ArrayCallBacks *);
extern void *CFDictionaryCreateMutable(CFRef, long, const struct DictionaryKeyCallBacks *,
                                       const struct DictionaryValueCallBacks *);
extern void CFDictionarySetValue(void *, CFRef, CFRef);
extern void CFDictionaryRemoveValue(void *, CFRef);
extern CFRef CFDictionaryGetValue(const void *, CFRef);
#define CFSTR(text) ((CFRef)__builtin___CFStringMakeConstantString(text))

extern uint32_t mach_task_self_, bootstrap_port;
extern int mach_port_allocate(uint32_t, uint32_t, uint32_t *), mach_port_deallocate(uint32_t, uint32_t);
extern int mach_port_mod_refs(uint32_t, uint32_t, uint32_t, int);
extern int mach_msg(void *, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern int bootstrap_look_up(uint32_t, const char *, uint32_t *);
extern int pthread_create(void **, const void *, void *(*)(void *), void *), pthread_detach(void *);
extern void dispatch_async_f(Queue, void *, void (*)(void *)), dispatch_retain(void *), dispatch_release(void *);
extern void *malloc(unsigned long);
extern void free(void *);
extern void os_unfair_lock_lock(uint32_t *), os_unfair_lock_unlock(uint32_t *);
extern int printf(const char *, ...), fflush(void *);

struct Input {
    const char *name;
    uint32_t usage_page, usage;
    Service service;
    void *properties;
    Queue queue; /* Where iOS wants the events. None before it opens the service. */
    uint32_t lock;
};
enum { SCREEN, BUTTONS, KEYBOARD, INPUTS };
static struct Input inputs[INPUTS] = {
    [SCREEN] = {.name = "touch screen", .usage_page = PAGE_DIGITIZER, .usage = 4},
    [BUTTONS] = {.name = "buttons", .usage_page = PAGE_TELEPHONY, .usage = 1},
    [KEYBOARD] = {.name = "keyboard", .usage_page = PAGE_DESKTOP, .usage = 6},
};
static uint32_t event_port;

static void set_number(void *dictionary, CFRef key, int32_t value)
{
    CFRef number = CFNumberCreate(0, NUMBER_INT32, &value);
    CFDictionarySetValue(dictionary, key, number);
    CFRelease(number);
}

static void *new_dictionary(void)
{
    return CFDictionaryCreateMutable(0, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
}

static Boolean8 service_open(void *target, void *context, uint32_t options)
{
    (void)target; (void)context; (void)options;
    return 1;
}

static void service_close(void *target, void *context, uint32_t options)
{
    (void)target; (void)context; (void)options;
}

static CFRef service_copy_property(void *target, void *context, CFRef key)
{
    (void)context;
    struct Input *input = target;
    os_unfair_lock_lock(&input->lock);
    CFRef value = key ? CFDictionaryGetValue(input->properties, key) : 0;
    if (value) CFRetain(value);
    os_unfair_lock_unlock(&input->lock);
    return value;
}

static Boolean8 service_set_property(void *target, void *context, CFRef key, CFRef value)
{
    (void)context;
    struct Input *input = target;
    if (!key) return 0;
    os_unfair_lock_lock(&input->lock);
    if (value) CFDictionarySetValue(input->properties, key, value);
    else CFDictionaryRemoveValue(input->properties, key);
    os_unfair_lock_unlock(&input->lock);
    return 1;
}

static void set_queue(struct Input *input, Queue queue)
{
    if (queue) dispatch_retain(queue);
    os_unfair_lock_lock(&input->lock);
    Queue old = input->queue;
    input->queue = queue;
    os_unfair_lock_unlock(&input->lock);
    if (old) dispatch_release(old);
}

static void service_schedule(void *target, void *context, Queue queue)
{
    (void)context;
    set_queue(target, queue);
}

static void service_unschedule(void *target, void *context, Queue queue)
{
    (void)context; (void)queue;
    set_queue(target, 0);
}

static CFRef service_copy_event(void *target, void *context, uint32_t type, CFRef matching, uint32_t options)
{
    (void)target; (void)context; (void)type; (void)matching; (void)options;
    return 0; /* None of these inputs has a state that iOS may ask for between events. */
}

static int service_set_output_event(void *target, void *context, CFRef event)
{
    (void)target; (void)context; (void)event;
    return (int)0xe00002c7; /* kIOReturnUnsupported. Not yet: the Caps Lock light of the keyboard. */
}

static CFRef service_copy_matching_event(void *target, void *context, CFRef matching)
{
    (void)target; (void)context; (void)matching;
    return 0;
}

static const struct ServiceCallbacks service_callbacks = {
    .version = 2,
    .open = service_open,
    .close = service_close,
    .copy_property = service_copy_property,
    .set_property = service_set_property,
    .schedule = service_schedule,
    .unschedule = service_unschedule,
    .copy_event = service_copy_event,
    .set_output_event = service_set_output_event,
    .copy_matching_event = service_copy_matching_event,
};

/* The touch screen reports the whole hand, with one child for each finger that is down or has just moved up. */
static CFRef touch_event(const struct xsim_input_event *message)
{
    int hand = message->touching[0] || message->touching[1];
    uint32_t changed = message->state == XSIM_INPUT_MOVE ? DIGITIZER_POSITION : DIGITIZER_RANGE | DIGITIZER_TOUCH;
    CFRef parent = IOHIDEventCreateDigitizerEvent(0, message->time, TRANSDUCER_HAND, 0, 0, changed, 0, 0, 0, 0, 0, 0,
                                                  hand, hand, 0);
    if (!parent) return 0;
    IOHIDEventSetIntegerValue(parent, FIELD_DISPLAY_INTEGRATED, 1);
    for (uint32_t finger = 0; finger < 2; ++finger) {
        int down = message->touching[finger] != 0, now = message->code == finger;
        if (!down && !now) continue;
        CFRef child = IOHIDEventCreateDigitizerFingerEvent(0, message->time, finger + 1, finger + 2, now ? changed : 0,
                                                           message->x[finger], message->y[finger], 0, 0, 0, down, down,
                                                           0);
        if (!child) continue;
        IOHIDEventSetIntegerValue(child, FIELD_DISPLAY_INTEGRATED, 1);
        IOHIDEventAppendEvent(parent, child, 0);
        CFRelease(child);
    }
    return parent;
}

/* The buttons as the HID usage tables name them. */
static CFRef button_event(const struct xsim_input_event *message)
{
    uint32_t page = PAGE_CONSUMER, usage = 0;
    switch (message->code) {
    case XSIM_BUTTON_HOME: usage = 0x40; break; /* Menu */
    case XSIM_BUTTON_LOCK: usage = 0x30; break; /* Power */
    case XSIM_BUTTON_VOLUME_UP: usage = 0xe9; break;
    case XSIM_BUTTON_VOLUME_DOWN: usage = 0xea; break;
    case XSIM_BUTTON_RINGER: page = PAGE_DESKTOP; usage = 0x86; break; /* As the Action button of a phone does. */
    default: return 0;
    }
    return IOHIDEventCreateKeyboardEvent(0, message->time, page, usage, message->state == XSIM_INPUT_DOWN, 0);
}

struct Delivery { struct Input *input; CFRef event; };

static void deliver(void *argument)
{
    struct Delivery *delivery = argument;
    _IOHIDServiceDispatchEvent(delivery->input->service, delivery->event);
    CFRelease(delivery->event);
    free(delivery);
}

static void handle(const struct xsim_input_event *message)
{
    struct Input *input = 0;
    CFRef event = 0;
    if (message->type == XSIM_INPUT_TOUCH) {
        input = &inputs[SCREEN];
        event = touch_event(message);
    } else if (message->type == XSIM_INPUT_BUTTON) {
        input = &inputs[BUTTONS];
        event = button_event(message);
    } else if (message->type == XSIM_INPUT_KEYBOARD) {
        input = &inputs[KEYBOARD];
        event = IOHIDEventCreateKeyboardEvent(0, message->time, PAGE_KEYBOARD, message->code,
                                              message->state == XSIM_INPUT_DOWN, 0);
    }
    struct Delivery *delivery = event ? malloc(sizeof(*delivery)) : 0;
    if (delivery) {
        *delivery = (struct Delivery){input, event};
        os_unfair_lock_lock(&input->lock);
        Queue queue = input->queue;
        if (queue) dispatch_async_f(queue, delivery, deliver);
        os_unfair_lock_unlock(&input->lock);
        if (queue) return;
        free(delivery);
    }
    if (event) CFRelease(event);
    printf("xsim input dropped: type=%u code=%u state=%u\n", message->type, message->code, message->state);
    fflush(0);
}

static void *receive(void *argument)
{
    (void)argument;
    for (;;) {
        struct { struct xsim_input_event event; unsigned char trailer[128]; } message;
        int result = mach_msg(&message, RECEIVE, 0, sizeof(message), event_port, 0, 0);
        if (result) {
            printf("xsim input stopped: result=0x%x\n", result);
            fflush(0);
            return 0;
        }
        if (message.event.id == XSIM_INPUT_EVENT && message.event.size == sizeof(message.event)) handle(&message.event);
    }
}

/* Tell the bridge outside iOS where to send events. It keeps the newest port and notices when this process ends. */
static int register_port(void)
{
    uint32_t host = 0, bridge = 0;
    int result = xsim_retry_lookup(bootstrap_look_up, bootstrap_port, "com.apple.CoreSimulator.host.bootstrap_port",
                                   &host, 25000000U);
    if (!result) {
        result = xsim_retry_lookup(xsim_bootstrap_legacy_lookup, host, "IndigoHIDRegistrationPort", &bridge, 25000000U);
        mach_port_deallocate(mach_task_self_, host);
    }
    if (result) return result;
    uint32_t message[6] = {COPY_SEND | MAKE_SEND << 8, sizeof(message), bridge, event_port, 0, XSIM_INPUT_REGISTER};
    result = mach_msg(message, SEND | SEND_TIMEOUT, sizeof(message), 0, 0, 5000, 0);
    mach_port_deallocate(mach_task_self_, bridge);
    return result;
}

static int add_service(EventSystem system, struct Input *input, uint64_t sender)
{
    void *pair = new_dictionary();
    set_number(pair, CFSTR("DeviceUsagePage"), (int32_t)input->usage_page);
    set_number(pair, CFSTR("DeviceUsage"), (int32_t)input->usage);
    CFRef pairs = CFArrayCreate(0, (const void **)&pair, 1, &kCFTypeArrayCallBacks);
    input->properties = new_dictionary();
    CFDictionarySetValue(input->properties, CFSTR("DeviceUsagePairs"), pairs);
    set_number(input->properties, CFSTR("PrimaryUsagePage"), (int32_t)input->usage_page);
    set_number(input->properties, CFSTR("PrimaryUsage"), (int32_t)input->usage);
    if (input != &inputs[KEYBOARD]) CFDictionarySetValue(input->properties, CFSTR("Built-In"), kCFBooleanTrue);
    if (input == &inputs[SCREEN]) CFDictionarySetValue(input->properties, CFSTR("DisplayIntegrated"), kCFBooleanTrue);
    if (input == &inputs[BUTTONS]) CFDictionarySetValue(input->properties, CFSTR("Authenticated"), kCFBooleanTrue);
    CFRelease(pairs);
    CFRelease(pair);
    input->service = _IOHIDServiceCreateVirtual(0, sender, &service_callbacks, input, 0);
    if (!input->service) return -1;
    _IOHIDEventSystemAddService(system, input->service);
    return 0;
}

__attribute__((objc_root_class))
@interface NSObject { Class isa; }
+ (id)alloc;
- (id)init;
- (void)release;
@end

/* SimulatorClient refuses a class that does not say it follows this protocol of iOS. */
@protocol SimulatorClientHIDSystemManager
- (id)initUsingHIDService:(EventSystem)system error:(id *)error;
@end

@interface XsimInput : NSObject <SimulatorClientHIDSystemManager>
@end

@implementation XsimInput
- (id)initUsingHIDService:(EventSystem)system error:(id *)error
{
    if (error) *error = 0;
    if (!(self = [super init])) return 0;
    const char *failed = 0;
    for (unsigned i = 0; i < INPUTS && !failed; ++i)
        if (add_service(system, &inputs[i], 0x5853494d00000001ull + i)) failed = inputs[i].name;
    void *thread = 0;
    int result = 0;
    if (!failed && mach_port_allocate(mach_task_self_, RIGHT_RECEIVE, &event_port)) failed = "event port";
    if (!failed && pthread_create(&thread, 0, receive, 0)) failed = "receiving thread";
    if (!failed) {
        pthread_detach(thread);
        /* The services exist now, so an event can no longer come too early. */
        if ((result = register_port())) failed = "registration";
    }
    printf("xsim input library: %s%s result=0x%x\n", failed ? "no " : "ready", failed ? failed : "", result);
    fflush(0);
    if (!failed) return self;
    [self release];
    return 0;
}
@end
