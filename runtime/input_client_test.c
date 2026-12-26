/* Runs the real event handling of input_client_sim.m against pretend parts of iOS. */
#include "../adapters/display/input_client_sim.m"
extern void abort(void);
#define CHECK(condition) do { if (!(condition)) { printf("line %d: %s\n", __LINE__, #condition); fflush(0); abort(); } } while (0)

struct Event { int kind, children; uint64_t time; uint32_t page, usage, mask, index, integrated; double x, y; int down; struct Event *child[4]; };
enum { HAND = 1, FINGER, KEY };
static struct Event events[32], *dispatched[32];
static Service dispatched_by[32];
static int made, dispatches, added, releases;
static struct { CFRef key, value; } stored[32];
static int entries;
uint32_t mach_task_self_ = 1, bootstrap_port = 2;
const CFRef kCFBooleanTrue = "yes";
static char types; /* The callback tables of CoreFoundation are only handed on. */

static struct Event *make(struct Event event) { CHECK(made < 32); events[made] = event; return &events[made++]; }
CFRef IOHIDEventCreateDigitizerEvent(CFRef a, uint64_t time, uint32_t transducer, uint32_t index, uint32_t identity, uint32_t mask,
    uint32_t buttons, double x, double y, double z, double p, double b, int range, int touch, uint32_t options)
{ (void)a; (void)index; (void)identity; (void)buttons; (void)x; (void)y; (void)z; (void)p; (void)b; (void)options; CHECK(transducer == 3 && range == touch);
  return make((struct Event){.kind = HAND, .time = time, .mask = mask, .down = touch}); }
CFRef IOHIDEventCreateDigitizerFingerEvent(CFRef a, uint64_t time, uint32_t index, uint32_t identity, uint32_t mask, double x, double y,
    double z, double p, double t, int range, int touch, uint32_t options)
{ (void)a; (void)identity; (void)z; (void)p; (void)t; (void)options; CHECK(range == touch);
  return make((struct Event){.kind = FINGER, .time = time, .index = index, .mask = mask, .x = x, .y = y, .down = touch}); }
CFRef IOHIDEventCreateKeyboardEvent(CFRef a, uint64_t time, uint32_t page, uint32_t usage, int down, uint32_t options)
{ (void)a; (void)options; return make((struct Event){.kind = KEY, .time = time, .page = page, .usage = usage, .down = down}); }
void IOHIDEventSetIntegerValue(CFRef e, uint32_t field, long v) { CHECK(field == 0xb0019); ((struct Event *)e)->integrated = (uint32_t)v; }
void IOHIDEventAppendEvent(CFRef p, CFRef c, uint32_t o) { (void)o; struct Event *e = (void *)p; e->child[e->children++] = (void *)c; }
void _IOHIDServiceDispatchEvent(Service s, CFRef e) { dispatched_by[dispatches] = s; dispatched[dispatches++] = (void *)e; }
Service _IOHIDServiceCreateVirtual(CFRef a, uint64_t sender, const struct ServiceCallbacks *c, void *target, void *context)
{ (void)a; (void)context; CHECK(sender && c == &service_callbacks && c->version == 2); return target; }
void _IOHIDEventSystemAddService(EventSystem s, Service v) { CHECK(s == (void *)5 && v); ++added; }
CFRef CFRetain(CFRef v) { return v; }
void CFRelease(CFRef v) { (void)v; ++releases; }
CFRef CFNumberCreate(CFRef a, long t, const void *v) { (void)a; CHECK(t == 3); return (CFRef)(uintptr_t)(1000 + *(const int *)v); }
CFRef CFArrayCreate(CFRef a, const void **v, long n, const struct ArrayCallBacks *c) { (void)a; (void)v; (void)c; CHECK(n == 1); return "pairs"; }
void *CFDictionaryCreateMutable(CFRef a, long n, const struct DictionaryKeyCallBacks *k, const struct DictionaryValueCallBacks *v)
{ (void)a; (void)n; (void)k; (void)v; return &types; }
void CFDictionarySetValue(void *d, CFRef k, CFRef v) { (void)d; CHECK(entries < 32); stored[entries].key = k; stored[entries++].value = v; }
void CFDictionaryRemoveValue(void *d, CFRef k) { (void)d; for (int i = 0; i < entries; ++i) if (stored[i].key == k) stored[i].value = 0; }
CFRef CFDictionaryGetValue(const void *d, CFRef k) { (void)d; for (int i = entries; i--;) if (stored[i].key == k) return stored[i].value; return 0; }
void os_unfair_lock_lock(uint32_t *l) { CHECK(!*l); *l = 1; }
void os_unfair_lock_unlock(uint32_t *l) { CHECK(*l); *l = 0; }
void dispatch_retain(void *q) { (void)q; }
void dispatch_release(void *q) { (void)q; }
void dispatch_async_f(Queue q, void *c, void (*f)(void *)) { CHECK(q == (void *)7); f(c); }
void __objc_exec_class(void *m) { (void)m; }

static struct xsim_input_event input(uint32_t type, uint32_t code, uint32_t state)
{ return (struct xsim_input_event){.size = 88, .id = XSIM_INPUT_EVENT, .time = 9, .type = type, .code = code, .state = state}; }

int main(void)
{
    for (int i = 0; i < INPUTS; ++i) CHECK(add_service((void *)5, &inputs[i], 1u + (unsigned)i) == 0);
    CHECK(added == INPUTS);
    struct xsim_input_event e = input(XSIM_INPUT_KEYBOARD, 4, XSIM_INPUT_DOWN);
    handle(&e);
    CHECK(dispatches == 0); /* iOS has not opened the service yet. */
    for (int i = 0; i < INPUTS; ++i) service_callbacks.schedule(&inputs[i], 0, (void *)7);
    handle(&e);
    CHECK(dispatches == 1 && dispatched_by[0] == &inputs[KEYBOARD] && dispatched[0]->page == 7 && dispatched[0]->usage == 4 && dispatched[0]->down);

    static const struct { uint32_t code, page, usage; } buttons[] = {{XSIM_BUTTON_HOME, 12, 0x40}, {XSIM_BUTTON_LOCK, 12, 0x30},
        {XSIM_BUTTON_VOLUME_UP, 12, 0xe9}, {XSIM_BUTTON_VOLUME_DOWN, 12, 0xea}, {XSIM_BUTTON_RINGER, 1, 0x86}};
    for (int i = 0; i < 5; ++i) {
        e = input(XSIM_INPUT_BUTTON, buttons[i].code, XSIM_INPUT_UP);
        handle(&e);
        struct Event *got = dispatched[dispatches - 1];
        CHECK(dispatches == 2 + i && dispatched_by[1 + i] == &inputs[BUTTONS]);
        CHECK(got->page == buttons[i].page && got->usage == buttons[i].usage && !got->down);
    }
    e = input(XSIM_INPUT_BUTTON, 77, XSIM_INPUT_DOWN);
    handle(&e);
    CHECK(dispatches == 6); /* An unknown button is dropped. */

    /* A second finger goes down while the first one rests: the first is reported, but has not changed. */
    e = input(XSIM_INPUT_TOUCH, 1, XSIM_INPUT_DOWN);
    e.touching[0] = e.touching[1] = 1; e.x[0] = 0.25; e.y[0] = 0.5; e.x[1] = 0.75; e.y[1] = 1;
    handle(&e);
    struct Event *hand = dispatched[6];
    CHECK(hand->kind == HAND && hand->down && hand->integrated && hand->time == 9 && hand->children == 2);
    CHECK(hand->child[0]->mask == 0 && hand->child[0]->down && hand->child[0]->x == 0.25);
    CHECK(hand->child[1]->mask == hand->mask && hand->mask == (DIGITIZER_RANGE | DIGITIZER_TOUCH) && hand->child[1]->y == 1);
    CHECK(hand->child[0]->index != hand->child[1]->index);
    e.state = XSIM_INPUT_MOVE;
    handle(&e);
    CHECK(dispatched[7]->mask == DIGITIZER_POSITION);
    e.state = XSIM_INPUT_UP; e.touching[0] = e.touching[1] = 0;
    handle(&e);
    CHECK(!dispatched[8]->down && dispatched[8]->children == 1 && !dispatched[8]->child[0]->down);

    static const char key[] = "k", value[] = "v";
    CHECK(service_callbacks.set_property(&inputs[SCREEN], 0, key, value));
    CHECK(service_callbacks.copy_property(&inputs[SCREEN], 0, key) == value);
    CHECK(service_callbacks.set_property(&inputs[SCREEN], 0, key, 0) && !service_callbacks.copy_property(&inputs[SCREEN], 0, key));
    CHECK(!service_callbacks.set_property(&inputs[SCREEN], 0, 0, value) && !service_callbacks.copy_property(&inputs[SCREEN], 0, 0));
    service_callbacks.unschedule(&inputs[SCREEN], 0, (void *)7);
    handle(&e);
    CHECK(dispatches == 9 && releases > 9);
    return 0;
}
