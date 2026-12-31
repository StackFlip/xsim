/* SPDX-License-Identifier: MIT OR Apache-2.0
 * Freestanding simulator URL protocol. Resolve Objective-C at image load so
 * executables without Foundation need no additional framework dependencies.
 */
#include <stdbool.h>
#include <stddef.h>
#include <stdatomic.h>
#include <stdint.h>

typedef void *Id;
typedef void *Sel;
typedef void (*Imp)(void);
typedef void (^Completion)(Id, Id, Id);
typedef struct { long sec, nsec; } Time;
typedef struct { unsigned char length, family; char path[104]; } Address;

extern void *dlsym(void *, const char *);
extern const char *getprogname(void);
extern const char *getenv(const char *);
extern int access(const char *, int);
extern size_t strlen(const char *);
extern int strcmp(const char *, const char *);
extern int strncmp(const char *, const char *, size_t);
extern char *strstr(const char *, const char *);
extern void *memcpy(void *, const void *, size_t);
extern void *realloc(void *, size_t);
extern void free(void *);
extern int snprintf(char *, size_t, const char *, ...);
extern int clock_gettime(unsigned, Time *);
extern int nanosleep(const Time *, Time *);
extern int socket(int, int, int);
extern int connect(int, const void *, unsigned);
extern int setsockopt(int, int, int, const void *, unsigned);
extern int close(int);
extern long read(int, void *, size_t);
extern long write(int, const void *, size_t);
extern int *__error(void);
extern void *dispatch_queue_create(const char *, void *);
extern void dispatch_async(void *, void (^)(void));

#define SYMBOL(name) dlsym((void *)-2, name)
#define SEND(type, ...) ((type (*)(Id, Sel, ##__VA_ARGS__))message)
enum { SocketLevel = 0xffff, NoSigpipe = 0x1022, SendTimeout = 0x1005, RecvTimeout = 0x1006,
       DarwinEintr = 4, Monotonic = 6, Realtime = 0, TimeoutSeconds = 2,
       InitialReply = 4096, MaxReply = 4 * 1024 * 1024, MaxDelayMs = 30000, SleepSliceMs = 50,
       RetainAtomic = 01401, Utf8 = 4, CacheNotAllowed = 2 };

static void *message, *queue;
static Id (*cls)(const char *);
static Sel (*sel)(const char *);
static Id (*associated)(Id, const void *);
static void (*associate)(Id, const void *, Id, unsigned long);
static void *(*push_pool)(void);
static void (*pop_pool)(void *);
static Id protocol;
static Imp original_session, original_delegate;
static char internal_key, stopped_key, task_key;
static atomic_flag installing = ATOMIC_FLAG_INIT;
static atomic_ulong sequence;

static Id get(Id obj, const char *key)
{
    return SEND(Id)(obj, sel(key));
}

static Id with(Id obj, const char *key, Id arg)
{
    return SEND(Id, Id)(obj, sel(key), arg);
}

static void release(Id obj)
{
    SEND(void)(obj, sel("release"));
}

static bool isa(Id obj, const char *type)
{
    return obj && SEND(bool, Id)(obj, sel("isKindOfClass:"), cls(type));
}

static Id string(const char *s)
{
    return SEND(Id, const char *)(cls("NSString"), sel("stringWithUTF8String:"), s);
}

static const char *utf8(Id obj)
{
    const char *s = isa(obj, "NSString") ? SEND(const char *)(obj, sel("UTF8String")) : NULL;
    return s ? s : "";
}

static Id field(Id obj, const char *key)
{
    return with(obj, "objectForKey:", string(key));
}

static void put(Id obj, const char *key, Id value)
{
    if (value) SEND(void, Id, Id)(obj, sel("setObject:forKey:"), value, string(key));
}

static Id number(unsigned long n)
{
    return SEND(Id, unsigned long)(cls("NSNumber"), sel("numberWithUnsignedLong:"), n);
}

static unsigned long integer(Id obj)
{
    return isa(obj, "NSNumber") ? SEND(unsigned long)(obj, sel("unsignedLongValue")) : 0;
}

static unsigned long length(Id data)
{
    return SEND(unsigned long)(data, sel("length"));
}

static unsigned long now_ms(unsigned clock)
{
    Time t;
    if (clock_gettime(clock, &t)) return 0;
    return (unsigned long)t.sec * 1000 + (unsigned long)t.nsec / 1000000;
}

static const char *path_or(const char *key, const char *fallback)
{
    const char *path = getenv(key);
    return path && *path ? path : fallback;
}

static int open_socket(void)
{
    const char *path = path_or("XSIM_SERVE_SOCKET", "/Volumes/SystemRoot/run/xsim/serve.sock");
    Address address = {0};
    size_t n = strlen(path);
    if (n >= sizeof(address.path)) return -1;
    address.length = (unsigned char)(n + 3);
    address.family = 1; /* Darwin AF_UNIX */
    memcpy(address.path, path, n + 1);
    int fd = socket(1, 1, 0);
    if (fd < 0) return -1;
    int yes = 1;
    struct { long sec; int usec; } timeout = { TimeoutSeconds, 0 };
    if (setsockopt(fd, SocketLevel, NoSigpipe, &yes, sizeof(yes)) ||
        setsockopt(fd, SocketLevel, SendTimeout, &timeout, sizeof(timeout)) ||
        setsockopt(fd, SocketLevel, RecvTimeout, &timeout, sizeof(timeout)) ||
        connect(fd, &address, address.length)) {
        close(fd);
        return -1;
    }
    return fd;
}

static bool write_all(int fd, const char *bytes, size_t length)
{
    while (length) {
        long n = write(fd, bytes, length);
        if (n < 0 && *__error() == DarwinEintr) continue;
        if (n <= 0) return false;
        bytes += n;
        length -= (size_t)n;
    }
    return true;
}

static Id decode_reply(char *buffer, size_t used)
{
    buffer[used] = 0;
    char *body = strstr(buffer, "\r\n\r\n");
    if (!body || strncmp(buffer, "HTTP/1.1 200 ", 13)) return NULL;
    body += 4;
    Id data = SEND(Id, const void *, size_t)(cls("NSData"), sel("dataWithBytes:length:"),
                                            body, used - (size_t)(body - buffer));
    Id reply = SEND(Id, Id, size_t, Id *)(cls("NSJSONSerialization"),
        sel("JSONObjectWithData:options:error:"), data, 0, NULL);
    return isa(reply, "NSDictionary") ? reply : NULL;
}

static Id read_reply(int fd)
{
    char *buffer = NULL;
    size_t used = 0, capacity = 0;
    Id reply = NULL;
    while (used < MaxReply) {
        if (used == capacity) {
            capacity = capacity ? capacity * 2 : InitialReply;
            char *larger = realloc(buffer, capacity + 1);
            if (!larger) break;
            buffer = larger;
        }
        long n = read(fd, buffer + used, capacity - used);
        if (n < 0 && *__error() == DarwinEintr) continue;
        if (n <= 0) {
            if (!n) reply = decode_reply(buffer, used);
            break;
        }
        used += (size_t)n;
    }
    free(buffer);
    return reply;
}

static Id post(const char *endpoint, Id payload)
{
    Id data = SEND(Id, Id, size_t, Id *)(cls("NSJSONSerialization"),
        sel("dataWithJSONObject:options:error:"), payload, 0, NULL);
    if (!data) return NULL;
    char header[256];
    int n = snprintf(header, sizeof(header), "POST %s HTTP/1.1\r\nHost: localhost\r\n"
        "Content-Type: application/json\r\nContent-Length: %lu\r\nConnection: close\r\n\r\n",
        endpoint, length(data));
    if (n <= 0 || (size_t)n >= sizeof(header)) return NULL;
    int fd = open_socket();
    if (fd < 0) return NULL;
    Id result = NULL;
    if (write_all(fd, header, (size_t)n) &&
        write_all(fd, SEND(const char *)(data, sel("bytes")), length(data)))
        result = read_reply(fd);
    close(fd);
    return result;
}

static bool active(void)
{
    const char *flag = path_or("XSIM_NET_ACTIVE_FLAG", "/Volumes/SystemRoot/run/xsim/net-active");
    return access(flag, 0) == 0;
}

static bool eligible(Id request)
{
    const char *scheme = utf8(get(get(get(request, "URL"), "scheme"), "lowercaseString"));
    if (strcmp(scheme, "http") && strcmp(scheme, "https")) return false;
    Id handled = SEND(Id, Id, Id)(protocol, sel("propertyForKey:inRequest:"),
                                  string("XsimNetHandled"), request);
    return !handled || (isa(handled, "NSNumber") && !SEND(bool)(handled, sel("boolValue")));
}

static bool can_request(Id type, Sel cmd, Id request)
{
    (void)type; (void)cmd;
    return active() && eligible(request);
}

static bool can_task(Id type, Sel cmd, Id task)
{
    (void)type; (void)cmd;
    if (!active()) return false;
    Id request = get(task, "currentRequest");
    return eligible(request ? request : get(task, "originalRequest"));
}

static Id canonical(Id type, Sel cmd, Id request)
{
    (void)type; (void)cmd;
    return request;
}

static bool stopped(Id self)
{
    return associated(self, &stopped_key) != NULL;
}

static void stop(Id self, Sel cmd)
{
    (void)cmd;
    associate(self, &stopped_key, number(1), RetainAtomic);
    SEND(void)(associated(self, &task_key), sel("cancel"));
}

static void delay(Id self, unsigned long ms)
{
    if (ms > MaxDelayMs) ms = MaxDelayMs;
    while (ms && !stopped(self)) {
        long slice = ms < SleepSliceMs ? (long)ms : SleepSliceMs;
        Time remain = {0, slice * 1000000};
        while (nanosleep(&remain, &remain) && *__error() == DarwinEintr) {}
        ms -= (unsigned long)slice;
    }
}

static Id request_info(Id request)
{
    Id info = get(cls("NSMutableDictionary"), "dictionary");
    Id method = get(request, "HTTPMethod");
    put(info, "method", method ? method : string("GET"));
    put(info, "url", get(get(request, "URL"), "absoluteString"));
    Id body = get(request, "HTTPBody");
    unsigned long bytes = length(body);
    if (!body && get(request, "HTTPBodyStream")) {
        Id header = with(request, "valueForHTTPHeaderField:", string("Content-Length"));
        long long declared = SEND(long long)(header, sel("longLongValue"));
        if (declared > 0) bytes = (unsigned long)declared;
    }
    put(info, "req_bytes", number(bytes));
    return info;
}

typedef struct { Id self, info; unsigned long start; } Load;

static void complete(Load load, Id response, Id data, Id error)
{
    Id self = load.self;
    associate(self, &task_key, NULL, RetainAtomic);
    if (stopped(self)) return;
    unsigned long end = now_ms(Monotonic);
    unsigned long status = isa(response, "NSHTTPURLResponse")
        ? SEND(unsigned long)(response, sel("statusCode")) : 0;
    put(load.info, "status", number(status));
    put(load.info, "resp_bytes", number(length(data)));
    put(load.info, "latency_ms", number(end >= load.start ? end - load.start : 0));
    Id client = get(self, "client");
    if (error) {
        SEND(void, Id, Id)(client, sel("URLProtocol:didFailWithError:"), self, error);
    } else {
        SEND(void, Id, Id, unsigned long)(client, sel("URLProtocol:didReceiveResponse:cacheStoragePolicy:"),
                                          self, response, CacheNotAllowed);
        if (!stopped(self) && data)
            SEND(void, Id, Id)(client, sel("URLProtocol:didLoadData:"), self, data);
        if (!stopped(self)) SEND(void, Id)(client, sel("URLProtocolDidFinishLoading:"), self);
    }
    post("/net/record", load.info);
}

static Id url_error(long code)
{
    return SEND(Id, Id, long, Id)(cls("NSError"), sel("errorWithDomain:code:userInfo:"),
                                  string("NSURLErrorDomain"), code, NULL);
}

static void forward(Load load, Id request)
{
    Id copy = get(request, "mutableCopy");
    Id yes = SEND(Id, bool)(cls("NSNumber"), sel("numberWithBool:"), true);
    SEND(void, Id, Id, Id)(protocol, sel("setProperty:forKey:inRequest:"),
                            yes, string("XsimNetHandled"), copy);
    Id config = get(cls("NSURLSessionConfiguration"), "ephemeralSessionConfiguration");
    associate(config, &internal_key, number(1), RetainAtomic);
    Id session = with(cls("NSURLSession"), "sessionWithConfiguration:", config);
    /* Plain C block captures are unretained. Hold both until task completion. */
    get(load.self, "retain");
    get(load.info, "retain");
    Completion done = ^(Id data, Id response, Id error) {
        void *pool = push_pool();
        complete(load, response, data, error);
        release(load.info);
        release(load.self);
        pop_pool(pool);
    };
    Id task = SEND(Id, Id, Completion)(session, sel("dataTaskWithRequest:completionHandler:"), copy, done);
    release(copy);
    if (task) {
        associate(load.self, &task_key, task, RetainAtomic);
        SEND(void)(task, sel(stopped(load.self) ? "cancel" : "resume"));
    } else {
        done(NULL, NULL, url_error(-1));
    }
    SEND(void)(session, sel("finishTasksAndInvalidate"));
}

static bool mock(Load load, Id request, Id decision)
{
    unsigned long code = integer(field(decision, "status"));
    Id headers = field(decision, "headers");
    Id body = field(decision, "body");
    if (code < 100 || code > 599 || !isa(headers, "NSDictionary")) return false;
    Id keys = get(headers, "allKeys");
    size_t count = SEND(size_t)(keys, sel("count"));
    for (size_t i = 0; i < count; ++i) {
        Id key = SEND(Id, size_t)(keys, sel("objectAtIndex:"), i);
        if (!isa(with(headers, "objectForKey:", key), "NSString")) return false;
    }
    if (!body || isa(body, "NSNull")) body = string("");
    if (!isa(body, "NSString")) return false;
    Id response = SEND(Id, Id, long, Id, Id)(get(cls("NSHTTPURLResponse"), "alloc"),
        sel("initWithURL:statusCode:HTTPVersion:headerFields:"),
        get(request, "URL"), (long)code, string("HTTP/1.1"), headers);
    if (!response) return false;
    Id data = SEND(Id, unsigned long)(body, sel("dataUsingEncoding:"), Utf8);
    complete(load, response, data, NULL);
    release(response);
    return true;
}

static void perform(Id self)
{
    if (stopped(self)) return;
    Id request = get(self, "request");
    Load load = {self, request_info(request), now_ms(Monotonic)};
    unsigned long timestamp = now_ms(Realtime);
    put(load.info, "seq", number(atomic_fetch_add(&sequence, 1)));
    Id decision = post("/net/evaluate", load.info);
    SEND(void, Id)(load.info, sel("removeObjectForKey:"), string("seq"));
    put(load.info, "timestamp_ms", number(timestamp));
    Id rule = field(decision, "matched_rule_id");
    if (isa(rule, "NSString")) put(load.info, "matched_rule_id", rule);
    const char *action = utf8(field(decision, "action"));
    delay(self, integer(field(decision, "delay_ms")));
    if (stopped(self)) return;
    if (!strcmp(action, "mock") && mock(load, request, decision)) return;
    bool reset = !strcmp(action, "reset");
    if ((reset || !strcmp(action, "offline") || !strcmp(action, "drop")) &&
        integer(field(decision, "fault_triggered"))) {
        put(load.info, "fault", string(action));
        complete(load, NULL, NULL, url_error(reset ? -1005 : -1009));
        return;
    }
    forward(load, request);
}

static void start(Id self, Sel cmd)
{
    (void)cmd;
    get(self, "retain");
    dispatch_async(queue, ^{
        void *pool = push_pool();
        perform(self);
        release(self);
        pop_pool(pool);
    });
}

/* Don't mutate a caller's reusable configuration or reorder it twice when
 * the short factory invokes the delegate factory. */
static Id configured(Id config)
{
    if (!config || !protocol || associated(config, &internal_key)) return config;
    Id classes = get(config, "protocolClasses");
    if (get(classes, "firstObject") == protocol) return config;
    Id copy = get(get(config, "copy"), "autorelease");
    Id list = get(cls("NSMutableArray"), "array");
    if (classes) SEND(void, Id)(list, sel("addObjectsFromArray:"), classes);
    SEND(void, Id)(list, sel("removeObject:"), protocol);
    SEND(void, Id, size_t)(list, sel("insertObject:atIndex:"), protocol, 0);
    SEND(void, Id)(copy, sel("setProtocolClasses:"), list);
    return copy;
}

static Id session(Id type, Sel cmd, Id config)
{
    return ((Id (*)(Id, Sel, Id))original_session)(type, cmd, configured(config));
}

static Id session_delegate(Id type, Sel cmd, Id config, Id delegate, Id delegate_queue)
{
    return ((Id (*)(Id, Sel, Id, Id, Id))original_delegate)(
        type, cmd, configured(config), delegate, delegate_queue);
}

static bool install_methods(Id base, Id sessions)
{
    Id (*allocate)(Id, const char *, size_t) = SYMBOL("objc_allocateClassPair");
    Id (*meta)(Id) = SYMBOL("object_getClass");
    bool (*add)(Id, Sel, Imp, const char *) = SYMBOL("class_addMethod");
    void (*register_pair)(Id) = SYMBOL("objc_registerClassPair");
    void (*dispose)(Id) = SYMBOL("objc_disposeClassPair");
    Id (*method)(Id, Sel) = SYMBOL("class_getClassMethod");
    Imp (*implementation)(Id) = SYMBOL("method_getImplementation");
    Imp (*replace)(Id, Imp) = SYMBOL("method_setImplementation");
    if (!allocate || !meta || !add || !register_pair || !dispose || !method ||
        !implementation || !replace) return false;
    Id simple = method(sessions, sel("sessionWithConfiguration:"));
    Id full = method(sessions, sel("sessionWithConfiguration:delegate:delegateQueue:"));
    if (!simple || !full) return false;
    Id type = allocate(base, "XsimNetURLProtocol", 0);
    if (!type) return false;
    Id metaclass = meta(type);
    if (!add(metaclass, sel("canInitWithRequest:"), (Imp)can_request, "B@:@") ||
        !add(metaclass, sel("canInitWithTask:"), (Imp)can_task, "B@:@") ||
        !add(metaclass, sel("canonicalRequestForRequest:"), (Imp)canonical, "@@:@") ||
        !add(type, sel("startLoading"), (Imp)start, "v@:") ||
        !add(type, sel("stopLoading"), (Imp)stop, "v@:")) {
        dispose(type);
        return false;
    }
    register_pair(type);
    protocol = type;
    original_session = implementation(simple);
    original_delegate = implementation(full);
    replace(simple, (Imp)session);
    replace(full, (Imp)session_delegate);
    void *pool = push_pool();
    SEND(bool, Id)(base, sel("registerClass:"), type);
    pop_pool(pool);
    return true;
}

static void image_added(const void *header, long slide)
{
    (void)header; (void)slide;
    if (atomic_flag_test_and_set(&installing)) return;
    cls = SYMBOL("objc_lookUpClass");
    Id base = cls ? cls("NSURLProtocol") : NULL;
    Id sessions = cls ? cls("NSURLSession") : NULL;
    if (base && sessions && cls("NSJSONSerialization") && cls("NSURLSessionConfiguration")) {
        sel = SYMBOL("sel_registerName");
        message = SYMBOL("objc_msgSend");
        associated = SYMBOL("objc_getAssociatedObject");
        associate = SYMBOL("objc_setAssociatedObject");
        push_pool = SYMBOL("objc_autoreleasePoolPush");
        pop_pool = SYMBOL("objc_autoreleasePoolPop");
        if (sel && message && associated && associate && push_pool && pop_pool) {
            if (!queue) queue = dispatch_queue_create("dev.stackflip.xsim.net",
                                                       SYMBOL("_dispatch_queue_attr_concurrent"));
            if (queue && install_methods(base, sessions)) return;
        }
    }
    atomic_flag_clear(&installing);
}

__attribute__((constructor))
static void start_proxy(void)
{
    static const char *const excluded[] = {
        "launchd_sim", "xpcproxy", "xpcproxy_sim", "SpringBoard", "backboardd", "runningboardd", "lsd", "installd",
        "containermanagerd", "cfprefsd", "notifyd", "trustd", "securityd", "PosterBoard",
        "WidgetRenderer_Default", "MercuryPosterExtension", "MTLCompilerService",
        "geod", "navd", "assetsd", "searchd", "contactsd",
        "iconservicesagent", "xsim-appctl", "CoreSimulator-Bridge", "syslogd", "aslmanager", "distnoted", "UserEventAgent",
        "fseventsd", "deleted", "mobileactivationd", "CommCenter", "mediaremoted", "audiomxd",
        "corespeechd", "biometrickitd", "MobileGestaltHelper", "chronod", "localizationswitcherd",
        "sleepd", "fontservicesd", "usernotificationsd", "configd_sim", "logd", "diagnosticd",
        "pkd", "extensionkitservice", "containermanagerd_system", "systemstatusd", "datamigrator",
        "xsim_configd_host"
    };
    const char *name = getprogname();
    for (size_t i = 0; name && i < sizeof(excluded) / sizeof(*excluded); ++i)
        if (!strcmp(name, excluded[i])) return;
    void (*reg)(void (*)(const void *, long)) = SYMBOL("_dyld_register_func_for_add_image");
    /* dyld immediately enumerates loaded images, then reports later loads. */
    if (reg) reg(image_added);
    else image_added(NULL, 0);
}
