/* SPDX-License-Identifier: MIT OR Apache-2.0
 * Simulator-only, opt-in WKWebView inspection. No SDK headers or framework
 * load commands. UIKit and WebKit objects never leave the main queue.
 */
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <stdatomic.h>

typedef void *Id;
typedef void *Sel;
typedef unsigned long Size;
typedef struct { double x, y, w, h; } Rect;
typedef void (*Work)(void *);
typedef Id (*Initializer)(Id, Sel, Rect, Id);
typedef void (^Completion)(Id, Id);
typedef struct { Size length; char bytes[]; } Packet;

extern void *dlsym(void *, const char *);
extern const char *getenv(const char *);
extern const char *getprogname(void);
extern int getpid(void);
extern Size strlen(const char *);
extern int strcmp(const char *, const char *);
extern char *strstr(const char *, const char *);
extern void *memcpy(void *, const void *, Size);
extern int snprintf(char *, Size, const char *, ...);
extern void *malloc(Size);
extern void free(void *);
extern int socket(int, int, int);
extern int connect(int, const void *, unsigned);
extern int setsockopt(int, int, int, const void *, unsigned);
extern int close(int);
extern int shutdown(int, int);
extern long read(int, void *, Size);
extern long write(int, const void *, Size);
extern int *__error(void);
extern int pthread_create(void **, const void *, void *(*)(void *), void *);
extern int pthread_detach(void *);
extern void dispatch_async_f(void *, void *, Work);
extern void *dispatch_queue_create(const char *, void *);

#define SYMBOL(name) dlsym((void *)-2, name)
#define SEND(type, ...) ((type (*)(Id, Sel, ##__VA_ARGS__))message)
enum { MaxFrame = 4 * 1024 * 1024, MaxViews = 16384, DarwinEintr = 4,
       SocketLevel = 0xffff, NoSigpipe = 0x1022, RetainNonatomic = 1 };

static void *message, *main_queue, *writer_queue;
static Id (*cls)(const char *);
static Sel (*sel)(const char *);
static void *(*push_pool)(void);
static void (*pop_pool)(void *);
static Id (*associated)(Id, const void *);
static void (*associate)(Id, const void *, Id, Size);
static char script_key, view_key;
static unsigned next_view;
static _Atomic(Initializer) original;
static atomic_flag installing = ATOMIC_FLAG_INIT;
static struct { unsigned char length, family; char path[104]; } address;
static int writer_fd = -1;

static bool has(Id obj, const char *key)
{
    return obj && SEND(unsigned char, Sel)(obj, sel("respondsToSelector:"), sel(key));
}

static Id get(Id obj, const char *key)
{
    return has(obj, key) ? SEND(Id)(obj, sel(key)) : NULL;
}

static Id with(Id obj, const char *key, Id arg)
{
    return arg && has(obj, key) ? SEND(Id, Id)(obj, sel(key), arg) : NULL;
}

static bool isa(Id obj, const char *name)
{
    Id type = cls(name);
    return type && obj && SEND(unsigned char, Id)(obj, sel("isKindOfClass:"), type);
}

static Id string(const char *s)
{
    return SEND(Id, const char *)(cls("NSString"), sel("stringWithUTF8String:"), s);
}

static const char *utf8(Id s)
{
    const char *value = isa(s, "NSString") ? SEND(const char *)(s, sel("UTF8String")) : NULL;
    return value ? value : "";
}

static Id field(Id dict, const char *key)
{
    return with(dict, "objectForKey:", string(key));
}

static Id dictionary(void)
{
    return get(cls("NSMutableDictionary"), "dictionary");
}

static void put(Id dict, const char *name, Id value)
{
    if (!value) value = get(cls("NSNull"), "null");
    SEND(void, Id, Id)(dict, sel("setObject:forKey:"), value, string(name));
}

static Size number(Id obj, const char *name)
{
    return has(obj, name) ? SEND(Size)(obj, sel(name)) : 0;
}

static Id at(Id array, Size i)
{
    return SEND(Id, Size)(array, sel("objectAtIndex:"), i);
}

static void append(Id array, Id item)
{
    if (item) SEND(void, Id)(array, sel("addObject:"), item);
}

/* Install once per shared userContentController, at document start. */
static const char console_script[] =
    "(()=>{if(Array.isArray(window.__xsimConsole))return;"
    "const q=window.__xsimConsole=[];"
    "for(const level of ['log','info','warn','error','debug']){"
    "const orig=console[level];if(typeof orig!=='function')continue;"
    "console[level]=function(...args){try{"
    "const text=args.slice(0,32).map(a=>String(a).slice(0,1024)).join(' ').slice(0,2048);"
    "if(q.length>=256)q.splice(0,q.length-255);q.push({level,text,timestamp:Date.now()})"
    "}catch(_){}return Reflect.apply(orig,this,args)}}})()";

static void install_script(Id configuration)
{
    Id controller = get(configuration, "userContentController");
    if (!has(controller, "addUserScript:") || associated(controller, &script_key)) return;
    Id script = get(cls("WKUserScript"), "alloc");
    Sel init = sel("initWithSource:injectionTime:forMainFrameOnly:");
    if (script) {
        script = SEND(Id, Id, long, unsigned char)(script, init, string(console_script), 0, 1);
        if (!script) return;
        SEND(void, Id)(controller, sel("addUserScript:"), script);
        associate(controller, &script_key, script, RetainNonatomic);
        SEND(void)(script, sel("release"));
    }
}

static Id initialize_view(Id view, Sel selector, Rect frame, Id configuration)
{
    install_script(configuration);
    return atomic_load(&original)(view, selector, frame, configuration);
}

static void image_added(const void *header, long slide)
{
    (void)header;
    (void)slide;
    if (atomic_load(&original) || atomic_flag_test_and_set(&installing)) return;
    Id type = cls("WKWebView");
    if (type) {
        Id (*method)(Id, Sel) = SYMBOL("class_getInstanceMethod");
        Initializer (*implementation)(Id) = SYMBOL("method_getImplementation");
        const char *(*encoding)(Id) = SYMBOL("method_getTypeEncoding");
        Initializer (*replace)(Id, Sel, Initializer, const char *) = SYMBOL("class_replaceMethod");
        Sel selector = sel("initWithFrame:configuration:");
        Id entry = method ? method(type, selector) : NULL;
        if (entry && implementation && encoding && replace) {
            Initializer previous = implementation(entry);
            if (previous && previous != initialize_view) {
                atomic_store(&original, previous);
                replace(type, selector, initialize_view, encoding(entry));
            }
        }
    }
    atomic_flag_clear(&installing);
}

/* Keep a stable index when windows are reordered or a sibling disappears. */
static Id target_id(Id view)
{
    Id value = associated(view, &view_key);
    if (!value) {
        char id[64];
        snprintf(id, sizeof(id), "wv-%d-%u", getpid(), next_view++);
        value = string(id);
        associate(view, &view_key, value, RetainNonatomic);
    }
    return value;
}

static void enqueue(Id queue, Id array, bool unique)
{
    Size n = number(array, "count");
    for (Size i = 0; i < n && number(queue, "count") < MaxViews; i++) {
        Id obj = at(array, i);
        if (!unique || !SEND(unsigned char, Id)(queue, sel("containsObject:"), obj))
            append(queue, obj);
    }
}

static Id web_views(void)
{
    Id app = get(cls("UIApplication"), "sharedApplication");
    Id queue = get(cls("NSMutableArray"), "array");
    Id views = get(cls("NSMutableArray"), "array");
    enqueue(queue, get(app, "windows"), true);
    Id scenes = get(get(app, "connectedScenes"), "allObjects");
    for (Size i = 0; i < number(scenes, "count") && i < MaxViews; i++)
        enqueue(queue, get(at(scenes, i), "windows"), true);
    for (Size i = 0; i < number(queue, "count"); i++) {
        Id view = at(queue, i);
        if (isa(view, "WKWebView")) append(views, view);
        enqueue(queue, get(view, "subviews"), false);
    }
    return views;
}

static void instrument(Id view)
{
    install_script(get(view, "configuration"));
    if (has(view, "evaluateJavaScript:completionHandler:"))
        SEND(void, Id, Completion)(view, sel("evaluateJavaScript:completionHandler:"), string(console_script), NULL);
}

static Id targets(Id views)
{
    Id pages = get(cls("NSMutableArray"), "array");
    Id bundle = get(get(cls("NSBundle"), "mainBundle"), "bundleIdentifier");
    for (Size i = 0; i < number(views, "count"); i++) {
        Id view = at(views, i);
        instrument(view);
        Id page = dictionary();
        put(page, "target_id", target_id(view));
        put(page, "app_id", bundle ? bundle : string(""));
        put(page, "title", get(view, "title") ?: string(""));
        put(page, "url", get(get(view, "URL"), "absoluteString") ?: string(""));
        put(page, "kind", string("page"));
        append(pages, page);
    }
    return pages;
}

static bool write_bytes(int fd, const char *bytes, Size n)
{
    while (n) {
        long sent = write(fd, bytes, n);
        if (sent < 0 && *__error() == DarwinEintr) continue;
        if (sent <= 0) return false;
        bytes += sent;
        n -= (Size)sent;
    }
    return true;
}

/* Only the serial writer accesses writer_fd after the initial hello. */
static void send_reply(void *context)
{
    Packet *packet = context;
    if (writer_fd >= 0 && !write_bytes(writer_fd, packet->bytes, packet->length))
        shutdown(writer_fd, 2);
    free(packet);
}

static Id encode(Id obj)
{
    Id json = cls("NSJSONSerialization");
    if (!SEND(unsigned char, Id)(json, sel("isValidJSONObject:"), obj)) return NULL;
    return SEND(Id, Id, Size, Id *)(json, sel("dataWithJSONObject:options:error:"), obj, 0, NULL);
}

static void reply(Size seq, Id result, Id error)
{
    Id dict = dictionary();
    put(dict, "req_id", SEND(Id, Size)(cls("NSNumber"), sel("numberWithUnsignedLong:"), seq));
    put(dict, error ? "error" : "result", error ? error : result);
    Id data = encode(dict);
    if (!data || number(data, "length") >= MaxFrame) {
        SEND(void, Id)(dict, sel("removeObjectForKey:"), string("result"));
        put(dict, "error", string("WebKit response is too large or not JSON serializable"));
        data = encode(dict);
    }
    Size n = number(data, "length");
    if (!n || n >= MaxFrame) return;
    Packet *packet = malloc(sizeof(*packet) + n + 1);
    if (!packet) return;
    packet->length = n + 1;
    memcpy(packet->bytes, get(data, "bytes"), n);
    packet->bytes[n] = '\n';
    dispatch_async_f(writer_queue, packet, send_reply);
}

static Id dom_script(Size depth)
{
    char script[1024];
    snprintf(script, sizeof(script),
        "(()=>{let left=2048,budget=200000;"
        "const str=s=>{const t=String(s ?? '').slice(0,Math.min(1024,budget));budget-=t.length;return t};"
        "function walk(n,d){left--;const attributes=Object.create(null),children=[];"
        "for(const a of Array.from(n.attributes||[]).slice(0,32))attributes[str(a.name)]=str(a.value);"
        "const out={nodeName:str(n.nodeName),nodeType:n.nodeType,id:str(n.id),className:str(n.className),"
        "attributes,text:str(n.nodeValue),children};"
        "if(d)for(let c=n.firstChild;c&&left>0&&budget>0;c=c.nextSibling)children.push(walk(c,d-1));"
        "return out}return {root:walk(document,%lu)}})()", depth > 64 ? 64UL : depth);
    return string(script);
}

static void evaluate(Id view, Size seq, Id expression)
{
    if (!isa(expression, "NSString") || !has(view, "evaluateJavaScript:completionHandler:")) {
        reply(seq, NULL, string("JavaScript evaluation unavailable"));
        return;
    }
    Completion completion = ^(Id value, Id error) {
        void *pool = push_pool();
        Id reason = error ? get(error, "localizedDescription") : NULL;
        reply(seq, value, error ? (reason ?: string("JavaScript exception")) : NULL);
        pop_pool(pool);
    };
    SEND(void, Id, Completion)(view, sel("evaluateJavaScript:completionHandler:"), expression, completion);
}

static void navigate(Id view, Size seq, Id url)
{
    Id destination = isa(url, "NSString") ? with(cls("NSURL"), "URLWithString:", url) : NULL;
    Id request = get(destination, "scheme") ? with(cls("NSURLRequest"), "requestWithURL:", destination) : NULL;
    if (!with(view, "loadRequest:", request)) {
        reply(seq, NULL, string("Invalid URL or navigation rejected"));
        return;
    }
    Id result = dictionary();
    put(result, "url", url);
    reply(seq, result, NULL);
}

static void handle(Id req)
{
    Size seq = number(field(req, "req_id"), "unsignedLongValue");
    const char *op = utf8(field(req, "op"));
    Id views = web_views();
    if (!strcmp(op, "targets")) {
        reply(seq, targets(views), NULL);
        return;
    }
    const char *target = utf8(field(req, "target_id"));
    for (Size i = 0; i < number(views, "count"); i++) {
        Id view = at(views, i);
        if (strcmp(target, utf8(target_id(view)))) continue;
        instrument(view);
        if (!strcmp(op, "eval")) evaluate(view, seq, field(req, "expression"));
        else if (!strcmp(op, "dom")) evaluate(view, seq, dom_script(number(field(req, "depth"), "unsignedLongValue")));
        else if (!strcmp(op, "navigate")) navigate(view, seq, field(req, "url"));
        else if (!strcmp(op, "console")) evaluate(view, seq, string("({messages:window.__xsimConsole.slice(-256)})"));
        else reply(seq, NULL, string("Unsupported WebKit operation"));
        return;
    }
    reply(seq, NULL, string("No matching WKWebView"));
}

static void perform(void *context)
{
    Packet *packet = context;
    void *pool = push_pool();
    Id data = SEND(Id, const void *, Size)(cls("NSData"), sel("dataWithBytes:length:"), packet->bytes, packet->length);
    free(packet);
    Id req = SEND(Id, Id, Size, Id *)(cls("NSJSONSerialization"), sel("JSONObjectWithData:options:error:"), data, 0, NULL);
    if (isa(req, "NSDictionary")) handle(req);
    pop_pool(pool);
}

static void read_requests(int fd)
{
    char chunk[2048];
    char *line = malloc(MaxFrame);
    if (!line) return;
    Size used = 0;
    while (true) {
        long n = read(fd, chunk, sizeof(chunk));
        if (n < 0 && *__error() == DarwinEintr) continue;
        if (n <= 0) break;
        for (long i = 0; i < n; i++) {
            if (used == MaxFrame) goto done;
            if (chunk[i] != '\n') {
                line[used++] = chunk[i];
                continue;
            }
            Packet *packet = malloc(sizeof(*packet) + used);
            if (!packet) goto done;
            packet->length = used;
            memcpy(packet->bytes, line, used);
            used = 0;
            dispatch_async_f(main_queue, packet, perform);
        }
    }
done:
    free(line);
}

static void close_writer(void *context)
{
    (void)context;
    close(writer_fd);
    writer_fd = -1;
}

static void *worker(void *context)
{
    (void)context;
    int fd = socket(1, 1, 0); /* Darwin AF_UNIX, SOCK_STREAM */
    if (fd < 0) return NULL;
    int yes = 1;
    char hello[96];
    snprintf(hello, sizeof(hello), "{\"op\":\"hello\",\"pid\":%d}\n", getpid());
    if (setsockopt(fd, SocketLevel, NoSigpipe, &yes, sizeof(yes)) ||
        connect(fd, &address, address.length) || !write_bytes(fd, hello, strlen(hello))) {
        close(fd);
        return NULL;
    }
    writer_fd = fd;
    read_requests(fd);
    dispatch_async_f(writer_queue, NULL, close_writer);
    return NULL;
}

static bool is_app_executable(void)
{
    const char *name = getprogname();
    if (!name || !strcmp(name, "SpringBoard") || !strcmp(name, "PosterBoard") ||
        !strcmp(name, "WidgetRenderer_Default") || strstr(name, "WebContent")) return false;
    int (*executable)(char *, uint32_t *) = SYMBOL("_NSGetExecutablePath");
    char path[1024];
    uint32_t size = sizeof(path);
    if (!executable || executable(path, &size) || strstr(path, ".appex/") || strstr(path, ".xpc/")) return false;
    const char *app = strstr(path, ".app/");
    return app && !strcmp(app + 5, name);
}

__attribute__((constructor))
static void start_inspector(void)
{
    const char *path = getenv("XSIM_WEBINSPECTOR_SOCKET");
    if (!path || !*path || strlen(path) >= sizeof(address.path)) return;
    if (!is_app_executable()) return;
    cls = SYMBOL("objc_lookUpClass");
    if (!cls || (!SYMBOL("UIApplicationMain") && !cls("UIApplication"))) return;
    sel = SYMBOL("sel_registerName");
    message = SYMBOL("objc_msgSend");
    push_pool = SYMBOL("objc_autoreleasePoolPush");
    pop_pool = SYMBOL("objc_autoreleasePoolPop");
    associated = SYMBOL("objc_getAssociatedObject");
    associate = SYMBOL("objc_setAssociatedObject");
    main_queue = SYMBOL("_dispatch_main_q");
    if (!sel || !message || !push_pool || !pop_pool || !associated || !associate || !main_queue) return;
    writer_queue = dispatch_queue_create("dev.stackflip.xsim.webinspector", NULL);
    if (!writer_queue) return;
    void (*reg)(void (*)(const void *, long)) = SYMBOL("_dyld_register_func_for_add_image");
    image_added(NULL, 0);
    if (!atomic_load(&original) && reg) reg(image_added);
    address.length = (unsigned char)(strlen(path) + 3);
    address.family = 1;
    memcpy(address.path, path, strlen(path) + 1);
    void *thread;
    if (!pthread_create(&thread, NULL, worker, NULL)) pthread_detach(thread);
}
