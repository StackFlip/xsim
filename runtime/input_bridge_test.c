/* Runs the real main loop of indigo_input_bridge.c against a scripted Mach port. */
#define main input_bridge_main
#include "../adapters/display/indigo_input_bridge.c"
#undef main
extern void abort(void), *memcpy(void *, const void *, unsigned long), *memset(void *, int, unsigned long);
#define CHECK(condition) do { if (!(condition)) { printf("line %d: %s\n", __LINE__, #condition); fflush(0); abort(); } } while (0)

enum { LISTENER = 10, INPUT = 11, PORT_SET = 12, OWN = 40, APPLE = 41 };
uint32_t mach_task_self_ = 1, bootstrap_port = 2;
static uint32_t next_port = LISTENER;
static unsigned char script[16][128], sent[16][XSIM_INDIGO_MULTITOUCH_SIZE];
static uint32_t sent_size[16];
static int scripted, played, sends;
static uint64_t sequence;

int mach_port_allocate(uint32_t t, int r, uint32_t *n) { (void)t; (void)r; *n = next_port++; return 0; }
int mach_port_insert_right(uint32_t t, uint32_t a, uint32_t b, int d) { (void)t; (void)a; (void)b; (void)d; return 0; }
int mach_port_deallocate(uint32_t t, uint32_t n) { (void)t; (void)n; return 0; }
int mach_port_destroy(uint32_t t, uint32_t n) { (void)t; (void)n; return 0; }
int mach_port_move_member(uint32_t t, uint32_t n, uint32_t s) { (void)t; (void)n; (void)s; return 0; }
int mach_port_type(uint32_t t, uint32_t n, uint32_t *type) { (void)t; (void)n; *type = 0x10000; return 0; }
int mach_port_get_refs(uint32_t t, uint32_t n, int r, uint32_t *refs) { (void)t; (void)n; (void)r; *refs = 1; return 0; }
int mach_port_mod_refs(uint32_t t, uint32_t n, int r, int d) { (void)t; (void)n; (void)r; (void)d; return 0; }
int mach_port_request_notification(uint32_t t, uint32_t n, int i, uint32_t s, uint32_t p, int d, uint32_t *o)
{ (void)t; (void)n; (void)i; (void)s; (void)p; (void)d; *o = 0; return 0; }
int mach_port_get_attributes(uint32_t t, uint32_t n, int f, void *o, uint32_t *c) { (void)t; (void)n; (void)f; (void)o; (void)c; return 1; }
int bootstrap_register(uint32_t b, const char *n, uint32_t p) { (void)b; (void)n; CHECK(p == LISTENER); return 0; }
int xsim_bootstrap_host_context(uint32_t b, uint32_t *p) { *p = b; return 0; }
void mach_msg_destroy(void *m) { (void)m; }
uint64_t mach_absolute_time(void) { return 1000; }
int xsim_display_connect(const char *p) { (void)p; return 9; }
int *__error(void) { static int e; return &e; }
int pthread_create(void **t, const void *a, void *(*f)(void *), void *x) { (void)t; (void)a; (void)f; (void)x; return 0; }
int pthread_join(void *t, void **r) { (void)t; (void)r; return 0; }
int shutdown(int fd, int how) { (void)fd; (void)how; return 0; }
int close(int fd) { (void)fd; return 0; }
int mach_msg(void *m, uint32_t option, uint32_t size, uint32_t room, uint32_t port, uint32_t t, uint32_t n)
{
    (void)t; (void)n;
    if (option & 1) {
        CHECK(sends < 16 && size <= sizeof(sent[0]) && xsim_read_u32((unsigned char *)m + 4) == size);
        memcpy(sent[sends], m, size);
        sent_size[sends++] = size;
        return 0;
    }
    CHECK(port == PORT_SET && room >= sizeof(script[0]) && played < scripted);
    memcpy(m, script[played++], sizeof(script[0]));
    return 0;
}

static unsigned char *add(uint32_t bits, uint32_t size, uint32_t remote, uint32_t local, uint32_t id)
{
    unsigned char *m = script[scripted++];
    xsim_write_u32(m, bits); xsim_write_u32(m + 4, size); xsim_write_u32(m + 8, remote);
    xsim_write_u32(m + 12, local); xsim_write_u32(m + 20, id);
    return m;
}

static void add_input(uint32_t type, double x, double y, uint32_t code, uint32_t state)
{
    unsigned char *p = add(17, 24 + XSIM_INPUT_SIZE, 0, INPUT, FORWARDED_PACKET) + 24;
    uint32_t head[4] = {XSIM_INPUT_MAGIC, XSIM_INPUT_VERSION, XSIM_INPUT_SIZE, type}, tail[2] = {code, state};
    double place[2] = {x, y};
    ++sequence;
    memcpy(p, head, 16); memcpy(p + 16, &sequence, 8); memcpy(p + 24, place, 16); memcpy(p + 40, tail, 8);
}

int main(void)
{
    char *arguments[] = {"bridge", "/socket", 0};
    add(17, 24, OWN, LISTENER, XSIM_INPUT_REGISTER);
    add_input(XSIM_INPUT_TOUCH, 0.25, 0.75, 0, XSIM_INPUT_DOWN);
    add_input(XSIM_INPUT_TOUCH, 0.5, 0.5, 1, XSIM_INPUT_DOWN);
    add_input(XSIM_INPUT_BUTTON, 0, 0, XSIM_BUTTON_LOCK, XSIM_INPUT_DOWN);
    add(17, 24, 42, LISTENER, XSIM_INPUT_REGISTER + 1); /* A library from another build does not take over. */
    add_input(XSIM_INPUT_KEYBOARD, 0, 0, 4, XSIM_INPUT_DOWN);
    add(17, 24, APPLE, LISTENER, 0);
    add_input(XSIM_INPUT_KEYBOARD, 0, 0, 4, XSIM_INPUT_UP);
    add(17, 28, 0, INPUT, FORWARDED_END);
    CHECK(input_bridge_main(2, arguments) == 0 && played == scripted);

    const struct xsim_input_event *event = (const void *)sent[0];
    CHECK(sent_size[0] == sizeof(*event) && event->id == XSIM_INPUT_EVENT && event->remote_port == OWN);
    CHECK(event->type == XSIM_INPUT_TOUCH && event->code == 0 && event->state == XSIM_INPUT_DOWN && event->time);
    CHECK(event->touching[0] == 1 && event->touching[1] == 0 && event->x[0] == 0.25 && event->y[0] == 0.75);
    event = (const void *)sent[1];
    CHECK(event->code == 1 && event->touching[0] == 1 && event->touching[1] == 1 && event->x[0] == 0.25 && event->x[1] == 0.5);
    CHECK(event->time > ((const struct xsim_input_event *)(const void *)sent[0])->time);
    event = (const void *)sent[2];
    CHECK(event->type == XSIM_INPUT_BUTTON && event->code == XSIM_BUTTON_LOCK && event->state == XSIM_INPUT_DOWN);
    event = (const void *)sent[3];
    CHECK(event->type == XSIM_INPUT_KEYBOARD && event->code == 4 && event->remote_port == OWN);
    CHECK(sent_size[4] == XSIM_INDIGO_KEYBOARD_SIZE && xsim_read_u32(sent[4] + 8) == APPLE);
    /* What is still held goes up at the end: two fingers and the lock button, now in Apple's format. */
    CHECK(sends == 8);
    for (int i = 5; i < sends; ++i) CHECK(xsim_read_u32(sent[i] + 8) == APPLE && xsim_read_u32(sent[i] + 20) != XSIM_INPUT_EVENT);
    return 0;
}
