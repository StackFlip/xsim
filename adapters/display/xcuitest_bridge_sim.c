/* SPDX-License-Identifier: MIT OR Apache-2.0
 * Opt-in simulator XCUIAutomation adapter. Only libSystem is linked.
 * Queries retain selectors, never nodes. Resolve against the foreground app
 * again on each access, including the final tap.
 */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef unsigned long Size;
typedef void *Id;
typedef void *Sel;
typedef struct { long sec, nsec; } Timespec;
typedef struct { long sec; int usec; } Timeval;
typedef struct { unsigned char length, family; char path[104]; } Address;

extern const char *getenv(const char *);
extern void *dlsym(void *, const char *);
extern Size strlen(const char *);
extern int strcmp(const char *, const char *);
extern char *strstr(const char *, const char *);
extern void *memcpy(void *, const void *, Size);
extern void *calloc(Size, Size);
extern void free(void *);
extern int snprintf(char *, Size, const char *, ...);
extern int socket(int, int, int);
extern int setsockopt(int, int, int, const void *, unsigned);
extern int connect(int, const void *, unsigned);
extern int close(int);
extern long read(int, void *, Size);
extern long write(int, const void *, Size);
extern int *__error(void);
extern int nanosleep(const Timespec *, Timespec *);
extern int clock_gettime(int, Timespec *);
extern void abort(void) __attribute__((noreturn));

#define RTLD_DEFAULT ((void *)-2)
#define SYMBOL(name) dlsym(RTLD_DEFAULT, name)
#define SEND(type, ...) ((type (*)(Id, Sel, ##__VA_ARGS__))message)
enum {
    MaxReply = 16 * 1024 * 1024, IOTimeout = 5, ActionTimeout = 15, FrontBoardTimeout = 35,
    LaunchA11yTimeout = 30, DarwinEintr = 4, DarwinMonotonic = 6, SocketLevel = 0xffff,
    NoSigpipe = 0x1022, SendTimeout = 0x1005, RecvTimeout = 0x1006,
    Any = 0, Other = 1, Button = 9, StaticText = 48, TextField = 49
};

static void *message;
static Id (*cls)(const char *);
static Sel (*sel)(const char *);
static void *(*pool_push)(void);
static void (*pool_pop)(void *);
static void (*associate)(Id, const void *, Id, Size);
static Id (*associated)(Id, const void *);
static void *(*replace)(Id, Sel, void *, const char *);
static void *(*implementation)(Id, Sel);
static char query_key;

static bool has(Id obj, const char *selector)
{
    return obj && SEND(bool, Sel)(obj, sel("respondsToSelector:"), sel(selector));
}

static Id get(Id obj, const char *selector)
{
    return has(obj, selector) ? SEND(Id)(obj, sel(selector)) : NULL;
}

static Id string(const char *value)
{
    return value ? SEND(Id, const char *)(cls("NSString"), sel("stringWithUTF8String:"), value) : NULL;
}

static bool isa(Id obj, const char *name)
{
    return obj && SEND(bool, Id)(obj, sel("isKindOfClass:"), cls(name));
}

static bool equal(Id a, Id b)
{
    return a && b && SEND(bool, Id)(a, sel("isEqual:"), b);
}

static Id field(Id dict, const char *key)
{
    if (!isa(dict, "NSDictionary")) return NULL;
    Id value = SEND(Id, Id)(dict, sel("objectForKey:"), string(key));
    return isa(value, "NSNull") ? NULL : value;
}

static void put(Id dict, const char *key, Id value)
{
    if (value) SEND(void, Id, Id)(dict, sel("setObject:forKey:"), value, string(key));
}

static Id number(double value)
{
    return SEND(Id, double)(cls("NSNumber"), sel("numberWithDouble:"), value);
}

static double decimal(Id dict, const char *key)
{
    Id value = field(dict, key);
    return isa(value, "NSNumber") ? SEND(double)(value, sel("doubleValue")) : __builtin_nan("");
}

static void failure(const char *reason)
{
    write(2, reason, strlen(reason));
    write(2, "\n", 1);
    Id exception = SEND(Id, Id, Id, Id)(cls("NSException"), sel("exceptionWithName:reason:userInfo:"),
                                        string("XsimXCUITestFailure"), string(reason), NULL);
    if (exception) SEND(void)(exception, sel("raise"));
    abort(); /* No exception runtime: never let an unperformed action pass. */
}

static double now(void)
{
    Timespec time;
    if (clock_gettime(DarwinMonotonic, &time)) failure("XCUI monotonic clock unavailable");
    return time.sec + time.nsec * 1e-9;
}

static int open_socket(double timeout)
{
    const char *path = getenv("XSIM_SERVE_SOCKET");
    if (!path) path = "/Volumes/SystemRoot/run/xsim/serve.sock";
    Address address = {0};
    Size n = strlen(path);
    if (!n || n >= sizeof(address.path)) return -1;
    address.family = 1;
    address.length = (unsigned char)(n + 3);
    memcpy(address.path, path, n + 1);
    int fd = socket(1, 1, 0);
    if (fd < 0) return -1;
    int one = 1;
    long seconds = (long)timeout;
    Timeval limit = {seconds, (int)((timeout - seconds) * 1e6)};
    if (!limit.sec && !limit.usec) limit.usec = 1;
    if (setsockopt(fd, SocketLevel, NoSigpipe, &one, sizeof(one)) ||
        setsockopt(fd, SocketLevel, SendTimeout, &limit, sizeof(limit)) ||
        setsockopt(fd, SocketLevel, RecvTimeout, &limit, sizeof(limit)) ||
        connect(fd, &address, address.length)) {
        close(fd);
        return -1;
    }
    return fd;
}

static bool write_all(int fd, const char *bytes, Size n)
{
    while (n) {
        long written = write(fd, bytes, n);
        if (written < 0 && *__error() == DarwinEintr) continue;
        if (written <= 0) return false;
        n -= (Size)written;
        bytes += written;
    }
    return true;
}

/* serve-sim replies with JSON and Connection: close. Never retry an action
 * on a broken stream, since the input could already have been delivered. */
typedef struct { Id body; bool ok; bool binary_only; } Response;

static Response read_reply(int fd, char *buffer, double deadline)
{
    Size used = 0;
    while (used < MaxReply && now() <= deadline) {
        long n = read(fd, buffer + used, MaxReply - used);
        if (n < 0 && *__error() == DarwinEintr) continue;
        if (n < 0) return (Response){0};
        if (!n) {
            char *body = strstr(buffer, "\r\n\r\n");
            if (!body) break;
            body += 4;
            Id data = SEND(Id, const void *, Size)(cls("NSData"), sel("dataWithBytes:length:"),
                                                    body, used - (Size)(body - buffer));
            Id json = SEND(Id, Id, Size, Id *)(cls("NSJSONSerialization"),
                sel("JSONObjectWithData:options:error:"), data, 0, NULL);
            if (!isa(json, "NSDictionary")) break;
            bool ok = strstr(buffer, "HTTP/1.1 200 ") == buffer && !field(json, "error");
            bool binary = strstr(buffer, "HTTP/1.1 400 ") == buffer &&
                          equal(field(json, "error"), string("invalid_input_event"));
            return (Response){json, ok, binary};
        }
        used += (Size)n;
    }
    return (Response){0};
}

static Response request(const char *route, const char *type, const void *body, Size n, double timeout)
{
    char header[256];
    int length = snprintf(header, sizeof(header), "%s HTTP/1.1\r\nHost: localhost\r\n"
                          "Connection: close\r\nContent-Type: %s\r\nContent-Length: %lu\r\n\r\n",
                          route, type, n);
    if (length <= 0 || (Size)length >= sizeof(header)) return (Response){0};
    double deadline = now() + timeout;
    int fd = open_socket(timeout);
    if (fd < 0) return (Response){0};
    Response response = {0};
    char *buffer = calloc(MaxReply + 1, 1);
    if (buffer && write_all(fd, header, (Size)length) && write_all(fd, body, n))
        response = read_reply(fd, buffer, deadline);
    free(buffer);
    close(fd);
    return response;
}

static Response input(Id event)
{
    Id data = SEND(Id, Id, Size, Id *)(cls("NSJSONSerialization"), sel("dataWithJSONObject:options:error:"),
                                        event, 0, NULL);
    if (!data) return (Response){0};
    return request("POST /input", "application/json", SEND(const void *)(data, sel("bytes")),
                   SEND(Size)(data, sel("length")), IOTimeout);
}

/* The original serve-sim /input protocol accepts only six-byte frames. */
static bool frame(unsigned char tag, unsigned a, unsigned b)
{
    unsigned char event[] = {tag, 0, a >> 8, a, b >> 8, b};
    Response reply = request("POST /input", "application/octet-stream", event, sizeof(event), IOTimeout);
    return reply.ok && decimal(reply.body, "forwarded") > 0;
}

static bool binary_tap(Id snapshot, double x, double y)
{
    double scale = decimal(snapshot, "scale");
    double u = x * scale * 10000 / decimal(snapshot, "screen_width_px");
    double v = y * scale * 10000 / decimal(snapshot, "screen_height_px");
    if (!(u >= 0 && u <= 10000 && v >= 0 && v <= 10000)) return false;
    unsigned a = (unsigned)(u + 0.5), b = (unsigned)(v + 0.5);
    return frame(1, a, b) && frame(3, a, b);
}

static bool binary_text(Id text)
{
    /* Preserve Unicode on binary-only servers via the simulator pasteboard
     * and Command-V. Always attempt to release both keys after key-down. */
    Id data = SEND(Id, Size)(text, sel("dataUsingEncoding:"), 4);
    if (!data) return false;
    Response copy = request("POST /clipboard", "text/plain", SEND(const void *)(data, sel("bytes")),
                            SEND(Size)(data, sel("length")), IOTimeout);
    if (!copy.ok || !equal(field(copy.body, "ok"), number(1))) return false;
    bool command = frame(5, 0xe3, 1);
    bool paste = command && frame(5, 0x19, 1);
    bool released = frame(5, 0x19, 0);
    return frame(5, 0xe3, 0) && released && paste;
}

/* Initialize lightweight proxies via NSObject. The normal XCUI initializers
 * create remote XCTest manager sessions which do not exist in this guest. */
static Id bind(Id obj, Id bundle, Id role, Id key, Id index)
{
    Id (*init)(Id, Sel) = implementation(cls("NSObject"), sel("init"));
    obj = init(obj, sel("init"));
    Id query = get(cls("NSMutableDictionary"), "dictionary");
    if (!obj || !query || !isa(bundle, "NSString"))
        failure("XCUI missing target bundle identifier or proxy class");
    put(query, "bundle", bundle);
    put(query, "role", role);
    put(query, "key", key);
    put(query, "index", index);
    associate(obj, &query_key, query, 1);
    return obj;
}

static Id query(Id obj)
{
    Id result = associated(obj, &query_key);
    if (!result) failure("XCUI unsupported query origin");
    return result;
}

static Id init_id(Id self, Sel cmd, Id bundle)
{
    (void)cmd;
    return bind(self, bundle, NULL, NULL, NULL);
}

static Id init_app(Id self, Sel cmd)
{
    return init_id(self, cmd, string(getenv("XSIM_UI_TARGET_BUNDLE_ID")));
}

static Id derive(Id obj, const char *name, Id role, Id key, Id index)
{
    Id parent = query(obj);
    Id proxy = get(cls(name), "alloc");
    Id bound = bind(proxy, field(parent, "bundle"), role ? role : field(parent, "role"),
                    key ? key : field(parent, "key"), index);
    return get(bound, "autorelease");
}

static Id category(Id self, Sel cmd)
{
    Size role = cmd == sel("buttons") ? Button : cmd == sel("staticTexts") ? StaticText :
                cmd == sel("textFields") ? TextField : Other;
    return derive(self, "XCUIElementQuery", number(role), NULL, NULL);
}

static Id matching(Id self, Sel cmd, Size role, Id key)
{
    (void)cmd;
    if (role != Any && role != Other && role != Button && role != StaticText && role != TextField)
        failure("XCUI unsupported element type");
    return derive(self, "XCUIElement", role == Any ? NULL : number(role), key, NULL);
}

static Id subscript(Id self, Sel cmd, Id key)
{
    return matching(self, cmd, Any, key);
}

static Id at_index(Id self, Sel cmd, Size index)
{
    (void)cmd;
    return derive(self, "XCUIElement", NULL, NULL, number(index));
}

static bool matches(Id node, Size role, Id key)
{
    Id type = field(node, "role");
    if (!type) return false;
    if (role == Button && !equal(type, string("button"))) return false;
    if (role == Other && !equal(type, string("other"))) return false;
    if (role == StaticText && !equal(type, string("static-text")) && !equal(type, string("statictext"))) return false;
    if (role == TextField && !equal(type, string("text-field")) && !equal(type, string("textfield"))) return false;
    return !key || equal(key, field(node, "identifier")) || equal(key, field(node, "label")) ||
           equal(key, field(node, "value"));
}

typedef struct { Id snapshot, node; Size count; const char *reason; } Match;

static Match resolve(Id self, double timeout)
{
    Id spec = query(self);
    Response reply = request("GET /a11y/snapshot", "application/json", NULL, 0, timeout);
    if (!reply.ok) return (Match){NULL, NULL, 0, "snapshot request failed"};
    if (!equal(field(reply.body, "source"), string("live_a11y")))
        return (Match){NULL, NULL, 0, "non-live a11y source"};
    if (!equal(field(reply.body, "bundle_id"), field(spec, "bundle")))
        return (Match){NULL, NULL, 0, "foreground bundle mismatch"};
    Id nodes = field(reply.body, "nodes");
    if (!isa(nodes, "NSArray")) return (Match){NULL, NULL, 0, "missing nodes array"};
    if (isa(self, "XCUIApplication")) return (Match){reply.body, reply.body, 1, NULL};
    Size role = SEND(Size)(field(spec, "role"), sel("unsignedIntegerValue"));
    Size index = SEND(Size)(field(spec, "index"), sel("unsignedIntegerValue"));
    Id key = field(spec, "key");
    Match result = {reply.body, NULL, 0, NULL};
    Size count = SEND(Size)(nodes, sel("count"));
    for (Size i = 0; i < count; ++i) {
        Id node = SEND(Id, Size)(nodes, sel("objectAtIndex:"), i);
        if (!matches(node, role, key)) continue;
        if (result.count == index) result.node = node;
        result.count++;
    }
    result.reason = result.node ? NULL : "element not found";
    return result;
}

static bool has_live_bounds(Id node, double *out_x, double *out_y)
{
    Id bounds = field(node, "bounds_pt");
    double w = decimal(bounds, "width"), h = decimal(bounds, "height");
    double x = decimal(bounds, "x") + w / 2, y = decimal(bounds, "y") + h / 2;
    if (!(w > 0 && h > 0 && __builtin_isfinite(x) && __builtin_isfinite(y))) return false;
    if (out_x) *out_x = x;
    if (out_y) *out_y = y;
    return true;
}

static Match resolve_wait(Id self, double timeout, bool require_node, bool require_bounds)
{
    double deadline = now() + timeout;
    const char *last_reason = "element not found";
    for (double left = timeout; left > 0; left = deadline - now()) {
        void *pool = pool_push();
        Match match = resolve(self, left < IOTimeout ? left : IOTimeout);
        bool ready = match.snapshot != NULL && (!require_node || match.node != NULL) &&
                     (!require_bounds || has_live_bounds(match.node, NULL, NULL));
        if (ready) {
            (void)SEND(Id)(match.snapshot, sel("retain"));
            if (match.node && match.node != match.snapshot) (void)SEND(Id)(match.node, sel("retain"));
            pool_pop(pool);
            (void)SEND(Id)(match.snapshot, sel("autorelease"));
            if (match.node && match.node != match.snapshot) (void)SEND(Id)(match.node, sel("autorelease"));
            return match;
        }
        last_reason = match.reason ? match.reason
                                   : (require_bounds ? "zero or non-finite bounds" : "element not found");
        pool_pop(pool);
        left = deadline - now();
        if (left <= 0) break;
        Timespec pause = {0, left > 0.1 ? 100000000L : (long)(left * 1e9)};
        nanosleep(&pause, NULL);
    }
    return (Match){NULL, NULL, 0, last_reason};
}

static Size count(Id self, Sel cmd)
{
    (void)cmd;
    Match match = resolve_wait(self, ActionTimeout, false, false);
    if (!match.snapshot) {
        char message[256];
        snprintf(message, sizeof(message), "XCUI target snapshot unavailable for count (%s)",
                 match.reason ? match.reason : "unknown");
        failure(message);
    }
    return match.count;
}

static bool exists(Id self, Sel cmd)
{
    (void)cmd;
    return resolve(self, IOTimeout).node != NULL;
}

static bool wait_exists(Id self, Sel cmd, double timeout)
{
    (void)cmd;
    if (!(timeout > 0) || !__builtin_isfinite(timeout)) return exists(self, cmd);
    double deadline = now() + timeout;
    for (double left = timeout; left > 0; left = deadline - now()) {
        void *pool = pool_push();
        bool found = resolve(self, left < IOTimeout ? left : IOTimeout).node != NULL;
        pool_pop(pool);
        if (found) return true;
        left = deadline - now();
        if (left <= 0) break;
        Timespec pause = {0, left > 0.05 ? 50000000 : (long)(left * 1e9)};
        nanosleep(&pause, NULL);
    }
    return false;
}

static Id attribute(Id self, Sel cmd)
{
    Match match = resolve_wait(self, ActionTimeout, true, false);
    if (!match.node) {
        char message[256];
        snprintf(message, sizeof(message), "XCUI element unavailable for attribute read (%s)",
                 match.reason ? match.reason : "unknown");
        failure(message);
    }
    return field(match.node, cmd == sel("label") ? "label" : "value");
}

static bool delivered(Response response)
{
    if (!response.ok) return false;
    if (field(response.body, "forwarded")) return decimal(response.body, "forwarded") > 0;
    return equal(field(response.body, "ok"), number(1));
}

static void tap(Id self, Sel cmd)
{
    (void)cmd;
    Match match = resolve_wait(self, ActionTimeout, true, true);
    double x = 0, y = 0;
    if (!match.node || !has_live_bounds(match.node, &x, &y)) {
        char message[256];
        snprintf(message, sizeof(message), "XCUI tap requires a live element with bounds (%s)",
                 match.reason ? match.reason : "unknown");
        failure(message);
    }
    Id event = get(cls("NSMutableDictionary"), "dictionary");
    put(event, "type", string("tap"));
    put(event, "x", number(x));
    put(event, "y", number(y));
    put(event, "scale", field(match.snapshot, "scale"));
    Response reply = input(event);
    if (!(reply.binary_only ? binary_tap(match.snapshot, x, y) : delivered(reply)))
        failure("XCUI tap delivery failed");
    Id role = field(match.node, "role");
    bool editable = equal(role, string("text-field")) || equal(role, string("textfield")) ||
                    equal(role, string("search-field"));
    Timespec pause = {0, editable ? 450000000L : 150000000L};
    nanosleep(&pause, NULL);
}

static void type_text(Id self, Sel cmd, Id text)
{
    (void)cmd;
    if (!isa(text, "NSString")) failure("XCUI text input requires an NSString");
    (void)resolve_wait(self, ActionTimeout, true, false);
    Id event = get(cls("NSMutableDictionary"), "dictionary");
    put(event, "type", string("text"));
    put(event, "text", text);
    Response reply = input(event);
    if (!(reply.binary_only ? binary_text(text) : delivered(reply)))
        failure("XCUI text delivery failed");
    Timespec pause = {0, 150000000L};
    nanosleep(&pause, NULL);
}

static const char *utf8(Id value)
{
    return isa(value, "NSString") ? SEND(const char *)(value, sel("UTF8String")) : NULL;
}

static Size state(Id self, Sel cmd)
{
    (void)cmd;
    Id bundle = field(query(self), "bundle");
    Response reply = request("GET /foreground", "application/json", NULL, 0, IOTimeout);
    if (reply.ok) {
        Id current = field(reply.body, "bundleId");
        if (!current) current = field(reply.body, "bundle_id");
        return equal(current, bundle) ? 4 : 1;
    }
    return resolve(self, IOTimeout).node ? 4 : 0;
}

static Response control_post(const char *route, Id body)
{
    Id data = SEND(Id, Id, Size, Id *)(cls("NSJSONSerialization"),
                                        sel("dataWithJSONObject:options:error:"), body, 0, NULL);
    if (!data) return (Response){0};
    return request(route, "application/json", SEND(const void *)(data, sel("bytes")),
                   SEND(Size)(data, sel("length")), FrontBoardTimeout);
}

static void fail_control(const char *prefix, Response reply)
{
    char message[512];
    const char *detail = utf8(field(reply.body, "error"));
    if (detail && *detail) snprintf(message, sizeof(message), "%s: %s", prefix, detail);
    else snprintf(message, sizeof(message), "%s", prefix);
    failure(message);
}

static void terminate(Id self, Sel cmd)
{
    (void)cmd;
    Id bundle = field(query(self), "bundle");
    Id body = get(cls("NSMutableDictionary"), "dictionary");
    put(body, "bundle_id", bundle);
    Response reply = control_post("POST /control/app/terminate", body);
    if (!reply.ok || !equal(field(reply.body, "ok"), number(1)))
        fail_control("XCUI terminate request failed", reply);
}

static void wait_foreground_a11y(Id bundle)
{
    double started = now();
    double deadline = started + LaunchA11yTimeout;
    bool nudged = false;
    while (now() < deadline) {
        void *pool = pool_push();
        Response snap = request("GET /a11y/snapshot", "application/json", NULL, 0, 1.0);
        bool ready = snap.ok && equal(field(snap.body, "bundle_id"), bundle);
        if (!ready && !nudged && (now() - started) >= 12.0) {
            nudged = true;
            Id body = get(cls("NSMutableDictionary"), "dictionary");
            put(body, "bundle_id", bundle);
            Id flag = SEND(Id, bool)(cls("NSNumber"), sel("numberWithBool:"), false);
            put(body, "terminate_running", flag);
            (void)control_post("POST /control/app/launch", body);
        }
        pool_pop(pool);
        if (ready) return;
        Timespec pause = {0, 100000000};
        nanosleep(&pause, NULL);
    }
}

static void open_app(Id self, Sel cmd)
{
    Id bundle = field(query(self), "bundle");
    Id body = get(cls("NSMutableDictionary"), "dictionary");
    put(body, "bundle_id", bundle);
    Id flag = SEND(Id, bool)(cls("NSNumber"), sel("numberWithBool:"), cmd == sel("launch"));
    put(body, "terminate_running", flag);
    Response reply = control_post("POST /control/app/launch", body);
    if (!reply.ok || !equal(field(reply.body, "ok"), number(1)))
        fail_control("XCUI launch request failed", reply);
    wait_foreground_a11y(bundle);
}

static void install_queries(Id type)
{
    replace(type, sel("buttons"), category, "@@:");
    replace(type, sel("staticTexts"), category, "@@:");
    replace(type, sel("textFields"), category, "@@:");
    replace(type, sel("otherElements"), category, "@@:");
    replace(type, sel("elementMatchingType:identifier:"), matching, "@@:Q@");
    replace(type, sel("objectForKeyedSubscript:"), subscript, "@@:@");
    replace(type, sel("elementBoundByIndex:"), at_index, "@@:Q");
    replace(type, sel("count"), count, "Q@:");
}

static void image_added(const void *image, long slide)
{
    (void)image;
    (void)slide;
    static bool installed;
    if (installed) return;
    Id app = cls("XCUIApplication"), element = cls("XCUIElement"), list = cls("XCUIElementQuery");
    if (!app || !element || !list) return;
    installed = true;
    replace(app, sel("init"), init_app, "@@:");
    replace(app, sel("initWithBundleIdentifier:"), init_id, "@@:@");
    replace(app, sel("launch"), open_app, "v@:");
    replace(app, sel("activate"), open_app, "v@:");
    replace(app, sel("terminate"), terminate, "v@:");
    replace(app, sel("state"), state, "Q@:");
    install_queries(app);
    install_queries(list);
    install_queries(element);
    replace(element, sel("exists"), exists, "B@:");
    replace(element, sel("waitForExistenceWithTimeout:"), wait_exists, "B@:d");
    replace(element, sel("label"), attribute, "@@:");
    replace(element, sel("value"), attribute, "@@:");
    replace(element, sel("tap"), tap, "v@:");
    replace(element, sel("typeText:"), type_text, "v@:@");
}

__attribute__((constructor))
static void start_bridge(void)
{
    const char *enabled = getenv("XSIM_XCUITEST_BRIDGE");
    if (!enabled || strcmp(enabled, "1")) return;
    message = SYMBOL("objc_msgSend");
    cls = SYMBOL("objc_getClass");
    sel = SYMBOL("sel_registerName");
    pool_push = SYMBOL("objc_autoreleasePoolPush");
    pool_pop = SYMBOL("objc_autoreleasePoolPop");
    associate = SYMBOL("objc_setAssociatedObject");
    associated = SYMBOL("objc_getAssociatedObject");
    replace = SYMBOL("class_replaceMethod");
    implementation = SYMBOL("class_getMethodImplementation");
    if (!message || !cls || !sel || !pool_push || !pool_pop || !associate ||
        !associated || !replace || !implementation) {
        const char error[] = "XCUI Objective-C runtime unavailable\n";
        write(2, error, sizeof(error) - 1);
        abort();
    }
    image_added(NULL, 0);
    void (*reg)(void (*)(const void *, long)) = SYMBOL("_dyld_register_func_for_add_image");
    if (reg) reg(image_added);
}
