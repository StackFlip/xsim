/* SPDX-License-Identifier: MIT OR Apache-2.0
 * On-demand iOS Simulator accessibility snapshots. Only the socket worker
 * touches the stream. All UI objects stay on the main thread.
 */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef unsigned long Size;
typedef void *Id;
typedef void *Sel;
typedef struct { double x, y, w, h; } CGRect;
typedef struct { long sec, nsec; } Timespec;
typedef void (*Callback)(void *);

extern const char *getenv(const char *);
extern const char *getprogname(void);
extern int getpid(void);
extern void *dlsym(void *, const char *);
extern int strcmp(const char *, const char *);
extern char *strstr(const char *, const char *);
extern Size strlen(const char *);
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
extern int pthread_create(void **, const void *, void *(*)(void *), void *);
extern int pthread_detach(void *);
extern int pthread_mutex_init(void *, const void *);
extern int pthread_mutex_lock(void *);
extern int pthread_mutex_unlock(void *);
extern int pthread_cond_init(void *, const void *);
extern int pthread_cond_signal(void *);
extern int pthread_cond_timedwait(void *, void *, const Timespec *);

#define DARWIN_RTLD_DEFAULT ((void *)-2)
#define SYMBOL(name) dlsym(DARWIN_RTLD_DEFAULT, name)
#define SEND(type, ...) ((type (*)(Id, Sel, ##__VA_ARGS__))message)
#define BIT(n) (UINT64_C(1) << (n))

enum {
    MaxDepth = 64, MaxVisited = 4096, MaxNodes = 2048, MaxCandidates = 256,
    MaxPages = 64, MaxLine = 16384, MaxText = 4096, MaxReply = 8 * 1024 * 1024,
    MaxEdges = 16384, MainTimeout = 2, ConnectAttempts = 5,
    AccessibilityGraceMs = 45000, AccessibilitySettleMs = 800, AccessibilityIdleMs = 3000,
    AccessibilityGrowth = 4,
    DarwinEintr = 4, DarwinSocketLevel = 0xffff, DarwinNoSigpipe = 0x1022
};

typedef struct {
    uint64_t req_id;
    Size count;
    int candidates[MaxCandidates];
} Request;

typedef struct { char *bytes; Size length; } Packet;

static const char *program;
static void *message;
#if defined(__x86_64__)
static void *stret;
#endif
static Id (*cls)(const char *);
static const char *(*object_name)(Id);
static void *(*pool_push)(void);
static void (*pool_pop)(void *);

#define SELECTORS(X) \
    X(JSONObjectWithData_options_error, "JSONObjectWithData:options:error:") \
    X(UTF8String, "UTF8String") \
    X(_accessibilityFrontMostApplication, "_accessibilityFrontMostApplication") \
    X(_isBacklightOn, "_isBacklightOn") \
    X(_updateOrientationEventsEnabledState, "_updateOrientationEventsEnabledState") \
    X(_updateOrientationInputsDeferralAnimated, "_updateOrientationInputsDeferralAnimated:") \
    X(_webProcessIdentifier, "_webProcessIdentifier") \
    X(accessibilityChildren, "accessibilityChildren") \
    X(accessibilityElementAtIndex, "accessibilityElementAtIndex:") \
    X(accessibilityElementCount, "accessibilityElementCount") \
    X(accessibilityElements, "accessibilityElements") \
    X(accessibilityElementsHidden, "accessibilityElementsHidden") \
    X(accessibilityFrame, "accessibilityFrame") \
    X(accessibilityHint, "accessibilityHint") \
    X(accessibilityIdentifier, "accessibilityIdentifier") \
    X(accessibilityLabel, "accessibilityLabel") \
    X(accessibilityRootObjectWrapper, "accessibilityRootObjectWrapper") \
    X(accessibilityTraits, "accessibilityTraits") \
    X(accessibilityValue, "accessibilityValue") \
    X(addObject, "addObject:") \
    X(array, "array") \
    X(allObjects, "allObjects") \
    X(allWindowsIncludingInternalWindows_onlyVisibleWindows, "allWindowsIncludingInternalWindows:onlyVisibleWindows:") \
    X(alpha, "alpha") \
    X(bounds, "bounds") \
    X(bundleIdentifier, "bundleIdentifier") \
    X(characterAtIndex, "characterAtIndex:") \
    X(connectedScenes, "connectedScenes") \
    X(containsObject, "containsObject:") \
    X(convertRect_toCoordinateSpace, "convertRect:toCoordinateSpace:") \
    X(coordinateSpace, "coordinateSpace") \
    X(count, "count") \
    X(currentState, "currentState") \
    X(currentTitle, "currentTitle") \
    X(dataWithBytes_length, "dataWithBytes:length:") \
    X(dealloc, "dealloc") \
    X(endowmentInfos, "endowmentInfos") \
    X(endowmentNamespace, "endowmentNamespace") \
    X(environment, "environment") \
    X(handleForIdentifier, "handleForIdentifier:") \
    X(handleForIdentifier_error, "handleForIdentifier:error:") \
    X(hidden, "hidden") \
    X(identifierWithPid, "identifierWithPid:") \
    X(init, "init") \
    X(isAccessibilityElement, "isAccessibilityElement") \
    X(isEnabled, "isEnabled") \
    X(isForeground, "isForeground") \
    X(isHidden, "isHidden") \
    X(isKindOfClass, "isKindOfClass:") \
    X(isOn, "isOn") \
    X(isSecureTextEntry, "isSecureTextEntry") \
    X(isUILocked, "isUILocked") \
    X(length, "length") \
    X(lengthOfBytesUsingEncoding, "lengthOfBytesUsingEncoding:") \
    X(longLongValue, "longLongValue") \
    X(mainBundle, "mainBundle") \
    X(mainScreen, "mainScreen") \
    X(name, "name") \
    X(nativeScale, "nativeScale") \
    X(objCType, "objCType") \
    X(objectAtIndex, "objectAtIndex:") \
    X(objectForKey, "objectForKey:") \
    X(originalText, "originalText") \
    X(pid, "pid") \
    X(placeholder, "placeholder") \
    X(presentedViewController, "presentedViewController") \
    X(processState, "processState") \
    X(respondsToSelector, "respondsToSelector:") \
    X(rootViewController, "rootViewController") \
    X(runningApplications, "runningApplications") \
    X(scale, "scale") \
    X(setupDefaultPipelineForArbiter, "setupDefaultPipelineForArbiter:") \
    X(sharedApplication, "sharedApplication") \
    X(sharedInstanceIfExists, "sharedInstanceIfExists") \
    X(stringWithUTF8String, "stringWithUTF8String:") \
    X(substringToIndex, "substringToIndex:") \
    X(subviews, "subviews") \
    X(taskState, "taskState") \
    X(text, "text") \
    X(unsignedLongLongValue, "unsignedLongLongValue") \
    X(windows, "windows") \
    X(xsim_a11y_dealloc, "xsim_a11y_dealloc") \
    X(xsim_a11y_init, "xsim_a11y_init") \
    X(xsim_setupDefaultPipelineForArbiter, "xsim_setupDefaultPipelineForArbiter:")

#define FOUNDATION_CLASSES(X) \
    X(NSArray) \
    X(NSBundle) \
    X(NSData) \
    X(NSDictionary) \
    X(NSMutableArray) \
    X(NSJSONSerialization) \
    X(NSNumber) \
    X(NSString)

#define UI_CLASSES(X) \
    X(RBSProcessHandle) \
    X(RBSProcessIdentifier) \
    X(SBApplicationController) \
    X(SBLockScreenManager) \
    X(STUIStatusBarStringView) \
    X(UIApplication) \
    X(UIButton) \
    X(UICollectionViewCell) \
    X(UIImageView) \
    X(UILabel) \
    X(UIRemoteKeyboardWindow) \
    X(UIScreen) \
    X(UISearchBar) \
    X(UISlider) \
    X(UISwitch) \
    X(UITabBarItem) \
    X(UITableViewCell) \
    X(UITextEffectsWindow) \
    X(UITextField) \
    X(UITextView) \
    X(UIView) \
    X(UIWindow) \
    X(WKWebView) \
    X(_UIAlertControllerView) \
    X(_UIStatusBarStringView)

#define SELECTOR_FIELD(field, name) Sel field;
#define CLASS_FIELD(name) Id name;
static struct { SELECTORS(SELECTOR_FIELD) } selectors;
static struct {
    FOUNDATION_CLASSES(CLASS_FIELD)
    UI_CLASSES(CLASS_FIELD)
    Id WKAccessibilityWebPageObject;
} classes;
#undef SELECTOR_FIELD
#undef CLASS_FIELD

/* The worker finishes Foundation setup before it schedules any snapshots.
 * Only the main thread retries unresolved UI classes, once per request. */
#define GET_CLASS(name) if (!classes.name) classes.name = cls(#name);
static void load_foundation_classes(void)
{
    FOUNDATION_CLASSES(GET_CLASS)
}

static void refresh_ui_classes(void)
{
    UI_CLASSES(GET_CLASS)
}
#undef GET_CLASS

static bool load_runtime(void)
{
    message = SYMBOL("objc_msgSend");
#if defined(__x86_64__)
    stret = SYMBOL("objc_msgSend_stret");
    if (!stret) return false;
#endif
    cls = SYMBOL("objc_getClass");
    Sel (*register_name)(const char *) = SYMBOL("sel_registerName");
    object_name = SYMBOL("object_getClassName");
    pool_push = SYMBOL("objc_autoreleasePoolPush");
    pool_pop = SYMBOL("objc_autoreleasePoolPop");
    if (!message || !cls || !register_name || !object_name || !pool_push || !pool_pop) return false;
#define GET_SELECTOR(field, name) selectors.field = register_name(name);
    SELECTORS(GET_SELECTOR)
#undef GET_SELECTOR
    return true;
}

static bool has(Id obj, Sel name)
{
    return obj && SEND(unsigned char, Sel)(obj, selectors.respondsToSelector, name);
}

static Id get(Id obj, Sel name)
{
    return has(obj, name) ? SEND(Id)(obj, name) : NULL;
}

static Id with(Id obj, Sel name, Id arg)
{
    return arg && has(obj, name) ? SEND(Id, Id)(obj, name, arg) : NULL;
}

static bool flag(Id obj, Sel name)
{
    return has(obj, name) && SEND(unsigned char)(obj, name);
}

static bool isa(Id obj, Id type)
{
    return type && has(obj, selectors.isKindOfClass) && SEND(unsigned char, Id)(obj, selectors.isKindOfClass, type);
}

static Size size_of(Id obj, Sel name)
{
    return has(obj, name) ? SEND(Size)(obj, name) : 0;
}

static Size count(Id array)
{
    Size n = size_of(array, selectors.count);
    return n < MaxVisited ? n : MaxVisited;
}

static Id indexed(Id obj, Sel name, Size i)
{
    return has(obj, name) ? SEND(Id, Size)(obj, name, i) : NULL;
}

static Id at(Id array, Size index)
{
    return indexed(array, selectors.objectAtIndex, index);
}

static Id objects(Id collection)
{
    return has(collection, selectors.allObjects) ? get(collection, selectors.allObjects) : collection;
}

static void append(Id array, Id value)
{
    if (value && has(array, selectors.addObject)) SEND(void, Id)(array, selectors.addObject, value);
}

static Id string(const char *s)
{
    Id type = classes.NSString;
    return s && has(type, selectors.stringWithUTF8String) ?
        SEND(Id, const char *)(type, selectors.stringWithUTF8String, s) : NULL;
}

static const char *utf8(Id value)
{
    if (!isa(value, classes.NSString) || !has(value, selectors.UTF8String)) return "";
    const char *result = SEND(const char *)(value, selectors.UTF8String);
    return result ? result : "";
}

static Id text(Id obj, Sel key)
{
    Id value = get(obj, key);
    if (!isa(value, classes.NSString)) return NULL;
    Size n = size_of(value, selectors.length);
    if (n > MaxText) {
        uint16_t last = SEND(uint16_t, Size)(value, selectors.characterAtIndex, MaxText - 1);
        Size end = last >= 0xd800 && last <= 0xdbff ? MaxText - 1 : MaxText;
        return indexed(value, selectors.substringToIndex, end);
    }
    return n ? value : NULL;
}

/* The host reads one line of at most MaxReply bytes, including the newline.
 * Grow geometrically and discard the entire packet on any encoding error. */
typedef struct {
    char *bytes;
    Size length, capacity;
    bool failed;
} Json;

static void write_bytes(Json *out, const char *bytes, Size n)
{
    if (out->failed || !n) return;
    if (n > MaxReply - out->length) {
        out->failed = true;
        return;
    }
    if (out->length + n > out->capacity) {
        Size capacity = out->capacity ? out->capacity : 4096;
        while (capacity < out->length + n) capacity *= 2;
        char *grown = calloc(capacity, 1);
        if (!grown) {
            out->failed = true;
            return;
        }
        if (out->length) memcpy(grown, out->bytes, out->length);
        free(out->bytes);
        out->bytes = grown;
        out->capacity = capacity;
    }
    memcpy(out->bytes + out->length, bytes, n);
    out->length += n;
}

#define LITERAL(out, s) write_bytes(out, s, sizeof(s) - 1)

static void json_uint(Json *out, uint64_t n)
{
    char digits[20];
    Size pos = sizeof(digits);
    do {
        digits[--pos] = (char)('0' + n % 10);
        n /= 10;
    } while (n);
    write_bytes(out, digits + pos, sizeof(digits) - pos);
}

static void json_real(Json *out, double value)
{
    if (!__builtin_isfinite(value)) value = 0;
    if (value >= 0 && value <= UINT32_MAX && value == (uint32_t)value) {
        json_uint(out, (uint32_t)value);
        return;
    }
    char buf[48];
    int n = snprintf(buf, sizeof(buf), "%.17g", value);
    if (n <= 0 || (Size)n >= sizeof(buf)) {
        out->failed = true;
        return;
    }
    /* Decimal separator follows the process locale. Never change it globally. */
    for (int i = 0; i < n; i++) {
        char c = buf[i];
        if (c == ',') buf[i] = '.';
        else if ((c < '0' || c > '9') && c != '-' && c != '+' && c != '.' && c != 'e')
            out->failed = true;
    }
    write_bytes(out, buf, (Size)n);
}

static void json_bool(Json *out, bool value)
{
    if (value) LITERAL(out, "true");
    else LITERAL(out, "false");
}

/* Reject overlong encodings, surrogate code points and values above U+10FFFF. */
static Size utf8_width(const unsigned char *p, Size left)
{
    unsigned c = p[0];
    if (c < 128) return 1;
    if (c < 0xc2 || c > 0xf4) return 0;
    Size width = c < 0xe0 ? 2 : c < 0xf0 ? 3 : 4;
    if (width > left) return 0;
    for (Size i = 1; i < width; i++)
        if ((p[i] & 0xc0) != 0x80) return 0;
    if ((c == 0xe0 && p[1] < 0xa0) || (c == 0xed && p[1] >= 0xa0) ||
        (c == 0xf0 && p[1] < 0x90) || (c == 0xf4 && p[1] > 0x8f)) return 0;
    return width;
}

static void json_string(Json *out, const char *s, Size n)
{
    static const char hex[] = "0123456789abcdef";
    LITERAL(out, "\"");
    Size start = 0;
    for (Size i = 0; i < n && !out->failed;) {
        unsigned char c = (unsigned char)s[i];
        Size width = utf8_width((const unsigned char *)s + i, n - i);
        if (c < 32 || c == '"' || c == '\\' || !width) {
            write_bytes(out, s + start, i - start);
            if (!width) LITERAL(out, "\\ufffd");
            else if (c < 32) {
                char escape[] = {'\\', 'u', '0', '0', hex[c >> 4], hex[c & 15]};
                write_bytes(out, escape, sizeof(escape));
            } else {
                char escape[] = {'\\', (char)c};
                write_bytes(out, escape, sizeof(escape));
            }
            start = ++i;
        } else i += width;
    }
    write_bytes(out, s + start, n - start);
    LITERAL(out, "\"");
}

static void json_text(Json *out, Id value)
{
    if (!value) {
        LITERAL(out, "null");
        return;
    }
    /* NSString may contain embedded NULs. NSUTF8StringEncoding is 4. */
    Size n = SEND(Size, Size)(value, selectors.lengthOfBytesUsingEncoding, 4);
    const char *s = SEND(const char *)(value, selectors.UTF8String);
    if (!s || n > MaxReply) out->failed = true;
    else json_string(out, s, n);
}

static Packet finish(Json *out)
{
    LITERAL(out, "}\n");
    if (out->failed) {
        free(out->bytes);
        return (Packet){0};
    }
    return (Packet){out->bytes, out->length};
}

static bool unsigned_value(Id value, uint64_t *out)
{
    if (!isa(value, classes.NSNumber) || !has(value, selectors.objCType)) return false;
    const char *type = SEND(const char *)(value, selectors.objCType);
    if (!type || !*type || !strstr("iIlLqQsS", type)) return false;
    if (*type != 'Q' && has(value, selectors.longLongValue) && SEND(int64_t)(value, selectors.longLongValue) < 0)
        return false;
    if (!has(value, selectors.unsignedLongLongValue)) return false;
    *out = SEND(uint64_t)(value, selectors.unsignedLongLongValue);
    return true;
}

static bool decode(const char *line, Size length, Request *request)
{
    Id data = classes.NSData, json = classes.NSJSONSerialization;
    Sel parse = selectors.JSONObjectWithData_options_error;
    if (!has(data, selectors.dataWithBytes_length) || !has(json, parse)) return false;
    Id bytes = SEND(Id, const char *, Size)(data, selectors.dataWithBytes_length, line, length);
    if (!bytes) return false;
    Id dict = SEND(Id, Id, Size, Id *)(json, parse, bytes, 0, NULL);
    if (!isa(dict, classes.NSDictionary)) return false;
    Id op = with(dict, selectors.objectForKey, string("op"));
    Id rid = with(dict, selectors.objectForKey, string("req_id"));
    Id pids = with(dict, selectors.objectForKey, string("candidate_pids"));
    if (strcmp(utf8(op), "snapshot") || !unsigned_value(rid, &request->req_id)) return false;
    if (pids && !isa(pids, classes.NSArray)) return false;
    Size n = count(pids);
    for (Size i = 0; i < n && request->count < MaxCandidates; i++) {
        uint64_t pid;
        if (unsigned_value(at(pids, i), &pid) && pid && pid <= INT32_MAX)
            request->candidates[request->count++] = (int)pid;
    }
    return true;
}

typedef enum { App, SpringBoard, WebContent } Kind;

static Kind identify(Json *out)
{
    Id bundle = text(get(classes.NSBundle, selectors.mainBundle), selectors.bundleIdentifier);
    const char *bid = utf8(bundle);
    Size len = strlen(bid), suffix = sizeof(".WebContent") - 1;
    Kind kind = App;
    if (!strcmp(program, "SpringBoard") || !strcmp(bid, "com.apple.springboard"))
        kind = SpringBoard;
    else if (strstr(program, "WebContent") || (len >= suffix && !strcmp(bid + len - suffix, ".WebContent")))
        kind = WebContent;
    LITERAL(out, ",\"pid\":");
    json_uint(out, getpid());
    LITERAL(out, ",\"process\":");
    json_string(out, program, strlen(program));
    LITERAL(out, ",\"bundle_id\":");
    if (bundle) json_text(out, bundle);
    else LITERAL(out, "\"\"");
    LITERAL(out, ",\"kind\":");
    const char *name = kind == App ? "app" : kind == SpringBoard ? "springboard" : "webcontent";
    json_string(out, name, strlen(name));
    return kind;
}

/* CGRect uses an indirect result on x86_64 and four FP registers on arm64.
 * The by-value rectangle argument also requires a fixed, non-variadic ABI. */
static CGRect rectangle(Id obj, Sel name)
{
    CGRect result = {0};
    if (!has(obj, name)) return result;
#if defined(__x86_64__)
    ((void (*)(CGRect *, Id, Sel))stret)(&result, obj, name);
#elif defined(__aarch64__)
    result = SEND(CGRect)(obj, name);
#else
#error Unsupported simulator architecture
#endif
    return result;
}

static bool valid(CGRect r)
{
    return __builtin_isfinite(r.x) && __builtin_isfinite(r.y) &&
           __builtin_isfinite(r.w) && __builtin_isfinite(r.h) && r.w > 0 && r.h > 0;
}

static CGRect screen_frame(Id obj, Id space, bool prefer_bounds)
{
    CGRect frame = {0};
    if (!prefer_bounds) {
        frame = rectangle(obj, selectors.accessibilityFrame);
        if (valid(frame)) return frame;
    }
    Sel convert = selectors.convertRect_toCoordinateSpace;
    CGRect bounds = rectangle(obj, selectors.bounds);
    if (space && valid(bounds) && has(obj, convert)) {
#if defined(__x86_64__)
        ((void (*)(CGRect *, Id, Sel, CGRect, Id))stret)(&frame, obj, convert, bounds, space);
#elif defined(__aarch64__)
        frame = SEND(CGRect, CGRect, Id)(obj, convert, bounds, space);
#endif
    }
    if (!valid(frame) && prefer_bounds) frame = rectangle(obj, selectors.accessibilityFrame);
    return frame;
}

static void begin_rect(Json *out, CGRect r)
{
    LITERAL(out, "{\"x\":");
    json_real(out, r.x);
    LITERAL(out, ",\"y\":");
    json_real(out, r.y);
    LITERAL(out, ",\"w\":");
    json_real(out, r.w);
    LITERAL(out, ",\"h\":");
    json_real(out, r.h);
}

static bool hidden(Id obj)
{
    if (flag(obj, selectors.isHidden) || flag(obj, selectors.hidden)) return true;
    if (!has(obj, selectors.alpha)) return false;
    double alpha = SEND(double)(obj, selectors.alpha);
    return !__builtin_isfinite(alpha) || alpha <= 0.01;
}

static const char *class_name(Id obj)
{
    const char *name = object_name(obj);
    return name ? name : "";
}

static bool merge_windows(Id windows, Id source)
{
    bool primary = false;
    Size n = count(source);
    for (Size i = 0; i < n && count(windows) < MaxVisited; i++) {
        Id win = at(source, i);
        if (!win || hidden(win)) continue;
        if (!isa(win, classes.UITextEffectsWindow) && !isa(win, classes.UIRemoteKeyboardWindow)) primary = true;
        if (!has(windows, selectors.containsObject) || !SEND(unsigned char, Id)(windows, selectors.containsObject, win))
            append(windows, win);
    }
    return primary;
}

static Id app_windows(Id app)
{
    Id windows = get(classes.NSMutableArray, selectors.array);
    bool primary = merge_windows(windows, get(app, selectors.windows));
    Id scenes = objects(get(app, selectors.connectedScenes));
    Size n = count(scenes);
    for (Size i = 0; i < n; i++)
        primary |= merge_windows(windows, get(at(scenes, i), selectors.windows));
    Id type = classes.UIWindow;
    Sel all = selectors.allWindowsIncludingInternalWindows_onlyVisibleWindows;
    if (!primary && has(type, all))
        merge_windows(windows, SEND(Id, unsigned char, unsigned char)(type, all, 1, 1));
    return windows;
}

static const char *role(Id obj, Id view, uint64_t traits, const char *name)
{
    if (isa(view, classes.UISwitch) || strstr(name, "Toggle") ||
        ((traits & BIT(5)) && (has(obj, selectors.isOn) || strstr(name, "Switch")))) return "switch";
    if (traits & BIT(10) || isa(view, classes.UISearchBar)) return "search-field";
    if (traits & BIT(18) || isa(view, classes.UITextField) || isa(view, classes.UITextView)) return "text-field";
    if (strstr(name, "TabBarButton") || isa(obj, classes.UITabBarItem)) return "tab";
    if (isa(view, classes.UITableViewCell) || isa(view, classes.UICollectionViewCell)) return "cell";
    if (traits & BIT(5)) return "keyboard-key";
    if (traits & BIT(1)) return "link";
    if (traits & BIT(16)) return "header";
    if (traits & BIT(0) || isa(view, classes.UIButton)) return "button";
    if (traits & BIT(12) || isa(view, classes.UISlider)) return "adjustable";
    if (traits & BIT(2) || isa(view, classes.UIImageView)) return "image";
    if (traits & (BIT(6) | BIT(9)) || isa(view, classes.UILabel) || strstr(name, "StatusBarStringView"))
        return "static-text";
    return "other";
}

static bool collect_node(Id obj, Id view, Json *out, CGRect frame, bool leaf, bool status, bool alert, bool comma)
{
    uint64_t traits = has(obj, selectors.accessibilityTraits) ? SEND(uint64_t)(obj, selectors.accessibilityTraits) : 0;
    Id label = text(obj, selectors.accessibilityLabel);
    Id value = text(obj, selectors.accessibilityValue);
    Id identifier = text(obj, selectors.accessibilityIdentifier);
    const char *name = class_name(obj);
    if (status || (traits & BIT(9))) {
        Id shown = text(obj, selectors.text);
        if (!shown) shown = text(obj, selectors.originalText);
        if (shown) label = shown;
    }
    if (!label && isa(view, classes.UILabel)) label = text(obj, selectors.text);
    if (!label && isa(view, classes.UIButton)) label = text(obj, selectors.currentTitle);
    if (isa(view, classes.UITextField) || isa(view, classes.UITextView)) {
        if (!value && !flag(obj, selectors.isSecureTextEntry)) value = text(obj, selectors.text);
        if (!value) value = text(obj, selectors.placeholder);
        else if (!label) label = text(obj, selectors.placeholder);
    }
    if (!label && !value && !identifier && !traits && !leaf) return false;
    bool enabled = !(traits & BIT(8)) && (!has(obj, selectors.isEnabled) || SEND(unsigned char)(obj, selectors.isEnabled));
    if (comma) LITERAL(out, ",");
    begin_rect(out, frame);
    const char *node_role = role(obj, view, traits, name);
    LITERAL(out, ",\"role\":");
    json_string(out, node_role, strlen(node_role));
    LITERAL(out, ",\"label\":");
    if (label) json_text(out, label);
    else LITERAL(out, "\"\"");
    LITERAL(out, ",\"value\":");
    json_text(out, value);
    LITERAL(out, ",\"identifier\":");
    json_text(out, identifier);
    LITERAL(out, ",\"hint\":");
    json_text(out, text(obj, selectors.accessibilityHint));
    LITERAL(out, ",\"enabled\":");
    json_bool(out, enabled);
    LITERAL(out, ",\"traits\":");
    json_uint(out, traits);
    if (alert) LITERAL(out, ",\"alert\":true");
    LITERAL(out, "}");
    return true;
}

typedef struct {
    Json reply, webviews;
    Size node_count;
    Id space;
    Id visited[MaxVisited * 2];
    Size used, edges;
    Kind kind;
    bool alert; /* the walk is inside an alert or action sheet */
} Tree;

static bool seen(Tree *tree, Id obj)
{
    Size index = ((uintptr_t)obj >> 4) % (MaxVisited * 2);
    while (tree->visited[index]) {
        if (tree->visited[index] == obj) return true;
        index = (index + 1) % (MaxVisited * 2);
    }
    tree->visited[index] = obj;
    tree->used++;
    return false;
}

static bool full(Tree *tree)
{
    return tree->used >= MaxVisited || tree->edges >= MaxEdges || tree->node_count >= MaxNodes ||
           tree->reply.failed || tree->webviews.failed;
}

static int pid_field(Id obj, Sel name)
{
    int pid = has(obj, name) ? SEND(int)(obj, name) : 0;
    return pid > 0 ? pid : 0;
}

static void walk(Tree *tree, Id obj, unsigned depth);

static bool walk_list(Tree *tree, Id list, unsigned depth)
{
    Size n = count(list);
    for (Size i = 0; i < n && !full(tree); i++) walk(tree, at(list, i), depth);
    return n > 0;
}

static bool ui_noise_token(const char *s)
{
    if (!s || !*s) return false;
    if (strstr(s, "WebContent")) return false;
    static const char *const noise[] = {
        "Widget", "Poster", "IntentsExtension", "WebKit.GPU", "WebKit.Networking",
        "SearchHelper", "SafeBrowsing", "Safari.History", "ThumbnailsAgent",
        "QuickLook", "Spotlight", "Chrono", "InputUI", "AppPrediction"
    };
    for (Size i = 0; i < sizeof(noise) / sizeof(noise[0]); i++)
        if (strstr(s, noise[i])) return true;
    return false;
}

static bool status_view(Id obj)
{
    return isa(obj, classes.STUIStatusBarStringView) || isa(obj, classes._UIStatusBarStringView);
}

static bool simple_view(Id obj)
{
    return isa(obj, classes.UILabel) || isa(obj, classes.UIImageView) || isa(obj, classes.UIButton) ||
           isa(obj, classes.UITextField) || isa(obj, classes.UISwitch);
}

static void walk_visible(Tree *tree, Id obj, bool view, unsigned depth);

static void walk(Tree *tree, Id obj, unsigned depth)
{
    if (depth > MaxDepth || full(tree)) return;
    tree->edges++;
    if (!obj || seen(tree, obj)) return;
    bool view = isa(obj, classes.UIView);
    if ((view && hidden(obj)) || flag(obj, selectors.accessibilityElementsHidden)) return;
    bool outer = tree->alert;
    tree->alert = outer || (view && isa(obj, classes._UIAlertControllerView));
    walk_visible(tree, obj, view, depth);
    tree->alert = outer;
}

static void walk_visible(Tree *tree, Id obj, bool view, unsigned depth)
{
    bool web = tree->kind == App && view && isa(obj, classes.WKWebView);
    bool leaf = flag(obj, selectors.isAccessibilityElement);
    bool status = view && status_view(obj);
    if (web || leaf || status) {
        CGRect frame = screen_frame(obj, tree->space, web);
        if (!valid(frame) && tree->kind == WebContent) frame = rectangle(obj, selectors.bounds);
        if (web && valid(frame)) {
            Json *out = &tree->webviews;
            if (out->length) LITERAL(out, ",");
            begin_rect(out, frame);
            LITERAL(out, ",\"web_pid\":");
            json_uint(out, pid_field(obj, selectors._webProcessIdentifier));
            LITERAL(out, "}");
        }
        if ((leaf || status) && valid(frame) &&
            collect_node(obj, view ? obj : NULL, &tree->reply, frame, leaf, status, tree->alert,
                         tree->node_count > 0))
            tree->node_count++;
        if (leaf) return;
    }
    if (depth == MaxDepth || full(tree)) return;
    Id elems = get(obj, selectors.accessibilityElements);
    if (walk_list(tree, elems, depth + 1)) return;
    if (elems || !view || !simple_view(obj)) {
        Size n = size_of(obj, selectors.accessibilityElementCount);
        if (n && n != INT64_MAX && n != UINT64_MAX && has(obj, selectors.accessibilityElementAtIndex)) {
            for (Size i = 0; i < n && !full(tree); i++)
                walk(tree, SEND(Id, Size)(obj, selectors.accessibilityElementAtIndex, i), depth + 1);
            return;
        }
    }
    if ((tree->kind == WebContent || !view) &&
        walk_list(tree, get(obj, selectors.accessibilityChildren), depth + 1)) return;
    if (view) walk_list(tree, get(obj, selectors.subviews), depth + 1);
}

static bool cover_sheet(Id windows)
{
    Size n = count(windows);
    for (Size i = 0; i < n; i++) {
        Id win = at(windows, i);
        Id current = win;
        for (unsigned d = 0; current && d < MaxDepth; d++) {
            const char *name = class_name(current);
            if (strstr(name, "CoverSheet") || strstr(name, "LockScreen")) return true;
            current = get(current, d ? selectors.presentedViewController : selectors.rootViewController);
        }
    }
    return false;
}

static unsigned task_state(Id state)
{
    return has(state, selectors.taskState) ? SEND(unsigned char)(state, selectors.taskState) : 0;
}

static int foreground(Id app, Id *bundle)
{
    Id state = get(app, selectors.processState);
    Id bid = text(app, selectors.bundleIdentifier);
    const char *name = utf8(bid);
    if (!state || !bid || !*name || ui_noise_token(name)) return 0;
    if (!flag(state, selectors.isForeground) || task_state(state) == 3) return 0;
    int pid = pid_field(state, selectors.pid);
    if (!pid) pid = pid_field(app, selectors.pid);
    if (pid > 0 && pid != getpid()) {
        *bundle = bid;
        return pid;
    }
    return 0;
}

static int frontmost(Id app, Id *bundle)
{
    Id controller = get(classes.SBApplicationController, selectors.sharedInstanceIfExists);
    Id front = get(app, selectors._accessibilityFrontMostApplication);
    if (!front) front = get(controller, selectors._accessibilityFrontMostApplication);
    int pid = foreground(front, bundle);
    if (pid) return pid;
    Id apps = objects(get(controller, selectors.runningApplications));
    Size n = count(apps);
    for (Size i = 0; i < n; i++) {
        pid = foreground(at(apps, i), bundle);
        if (pid) break;
    }
    return pid;
}

static Id process_handle(int pid)
{
    Id type = classes.RBSProcessIdentifier;
    if (!has(type, selectors.identifierWithPid)) return NULL;
    Id identifier = SEND(Id, int)(type, selectors.identifierWithPid, pid);
    Id handles = classes.RBSProcessHandle;
    Id handle = with(handles, selectors.handleForIdentifier, identifier);
    if (!handle && identifier && has(handles, selectors.handleForIdentifier_error))
        handle = SEND(Id, Id, Id *)(handles, selectors.handleForIdentifier_error, identifier, NULL);
    return handle;
}

/* Require an explicit UISceneHosting visibility endowment to host app. */
static int visibility(Id state, int host)
{
    const char *space = "com.apple.frontboard.visibility";
    Id infos = objects(get(state, selectors.endowmentInfos));
    Size n = count(infos);
    char pfx_p[48], pfx_s[48];
    int lp = snprintf(pfx_p, sizeof(pfx_p), "UIScene:%d(", host);
    int ls = snprintf(pfx_s, sizeof(pfx_s), "UIScene:%d/", host);
    for (Size i = 0; i < n; i++) {
        Id info = at(infos, i);
        if (strcmp(utf8(get(info, selectors.endowmentNamespace)), space)) continue;
        const char *env = utf8(get(info, selectors.environment));
        if (!strstr(env, "UISceneHosting") || ui_noise_token(env)) continue;
        const char *m_p = lp > 0 ? strstr(env, pfx_p) : NULL;
        const char *m_s = ls > 0 ? strstr(env, pfx_s) : NULL;
        if (m_p || m_s) return 2;
    }
    return 0;
}

static int modal_pid(const Request *request, int host)
{
    for (Size i = 0; i < request->count; i++) {
        int pid = request->candidates[i];
        if (pid == host || pid == getpid()) continue;
        Id handle = process_handle(pid);
        const char *name = utf8(get(handle, selectors.name));
        if (strstr(name, "WebContent") || strstr(name, "WebKit") || ui_noise_token(name)) continue;
        Id state = get(handle, selectors.currentState);
        if (task_state(state) != 4) continue;
        if (visibility(state, host) == 2) return pid;
    }
    return 0;
}

static void metadata(Json *out, Kind kind, Id app, Id windows, const Request *request)
{
    bool locked = false, cover = false;
    Id bundle = NULL;
    int front = 0, modal = 0;
    if (kind == SpringBoard) {
        locked = flag(get(classes.SBLockScreenManager, selectors.sharedInstanceIfExists), selectors.isUILocked);
        cover = cover_sheet(windows);
        if (!locked && !cover) front = frontmost(app, &bundle);
        if (front) modal = modal_pid(request, front);
    }
    LITERAL(out, ",\"locked\":");
    json_bool(out, locked);
    LITERAL(out, ",\"cover_sheet\":");
    json_bool(out, cover);
    LITERAL(out, ",\"front_pid\":");
    json_uint(out, front);
    LITERAL(out, ",\"front_bundle\":");
    json_text(out, bundle);
    LITERAL(out, ",\"modal_pid\":");
    json_uint(out, modal);
}

/* Darwin LP64 pthread objects are opaque. Reserve aligned storage for the
 * 64-byte mutex and 48-byte condition variable, initialized by libSystem. */
typedef struct { uint64_t storage[8]; } Mutex;
typedef struct { uint64_t storage[6]; } Condition;
static Mutex page_lock;
static Id pages[MaxPages], page_identities[MaxPages], warm_pages[MaxPages];
static Id (*store_weak)(Id *, Id);
static Id (*load_retained)(Id *);
static void (*release)(Id);
static Id (*original_init)(Id, Sel);
static void (*original_dealloc)(Id, Sel);

static Id page_init(Id self, Sel cmd)
{
    Id result = original_init(self, cmd);
    if (result) {
        pthread_mutex_lock(&page_lock);
        for (int i = 0; i < MaxPages; i++) {
            if (!page_identities[i]) {
                page_identities[i] = store_weak(&pages[i], result);
                break;
            }
        }
        pthread_mutex_unlock(&page_lock);
    }
    return result;
}

static void page_dealloc(Id self, Sel cmd)
{
    pthread_mutex_lock(&page_lock);
    for (int i = 0; i < MaxPages; i++) {
        if (page_identities[i] == self) {
            store_weak(&pages[i], NULL);
            page_identities[i] = NULL;
        }
        if (warm_pages[i] == self) warm_pages[i] = NULL;
    }
    pthread_mutex_unlock(&page_lock);
    original_dealloc(self, cmd);
}

/* Materialize inherited methods locally before exchanging implementations.
 * Never modify an ancestor's init or dealloc. */
static bool install_page_hooks(void)
{
    if (!classes.WKAccessibilityWebPageObject)
        classes.WKAccessibilityWebPageObject = cls("WKAccessibilityWebPageObject");
    Id type = classes.WKAccessibilityWebPageObject;
    if (!type) return false;
    void *(*method)(Id, Sel) = SYMBOL("class_getInstanceMethod");
    Id (*superclass)(Id) = SYMBOL("class_getSuperclass");
    void *(*imp)(void *) = SYMBOL("method_getImplementation");
    const char *(*encoding)(void *) = SYMBOL("method_getTypeEncoding");
    unsigned char (*add)(Id, Sel, void *, const char *) = SYMBOL("class_addMethod");
    void (*exchange)(void *, void *) = SYMBOL("method_exchangeImplementations");
    store_weak = SYMBOL("objc_storeWeakOrNil");
    load_retained = SYMBOL("objc_loadWeakRetained");
    release = SYMBOL("objc_release");
    if (!method || !superclass || !imp || !encoding || !add || !exchange ||
        !store_weak || !load_retained || !release)
        return false;
    Sel init = selectors.init, dealloc = selectors.dealloc;
    Sel init_hook = selectors.xsim_a11y_init, dealloc_hook = selectors.xsim_a11y_dealloc;
    void *a = method(type, init), *b = method(type, dealloc);
    if (!a || !b || method(type, init_hook) || method(type, dealloc_hook)) return false;
    original_init = imp(a);
    original_dealloc = imp(b);
    if (!original_init || !original_dealloc || !encoding(a) || !encoding(b)) return false;
    add(type, init, original_init, encoding(a));
    add(type, dealloc, original_dealloc, encoding(b));
    Id parent = superclass(type);
    if (parent && (method(type, init) == method(parent, init) ||
                   method(type, dealloc) == method(parent, dealloc))) return false;
    if (!add(type, init_hook, page_init, encoding(a)) ||
        !add(type, dealloc_hook, page_dealloc, encoding(b))) return false;
    exchange(method(type, dealloc), method(type, dealloc_hook));
    exchange(method(type, init), method(type, init_hook));
    return true;
}

/* dyld image callbacks can race a main-thread snapshot or re-enter during
 * symbol lookup. Only one caller may install methods, and none may block dyld. */
static bool track_pages(void)
{
    enum { Missing, Installing, Installed };
    static int state;
    int expected = Missing;
    if (!__atomic_compare_exchange_n(&state, &expected, Installing, false, __ATOMIC_ACQUIRE, __ATOMIC_ACQUIRE))
        return expected == Installed;
    bool ready = install_page_hooks();
    __atomic_store_n(&state, ready ? Installed : Missing, __ATOMIC_RELEASE);
    return ready;
}

static void (*original_setup_pipeline)(Id, Sel, Id);

/* SpringBoard checks orientation-event readiness before reading screenIsOn when setting up
 * the embedded display pipeline; re-sync once backlight state is populated after respawns. */
static void hooked_setup_pipeline(Id self, Sel cmd, Id arbiter)
{
    original_setup_pipeline(self, cmd, arbiter);
    if (!self || !flag(self, selectors._isBacklightOn)) return;
    if (has(self, selectors._updateOrientationEventsEnabledState))
        SEND(void)(self, selectors._updateOrientationEventsEnabledState);
    if (has(self, selectors._updateOrientationInputsDeferralAnimated))
        SEND(void, unsigned char)(self, selectors._updateOrientationInputsDeferralAnimated, 0);
}

static bool install_springboard_orientation_hook(void)
{
    Id type = cls("SBTraitsEmbeddedDisplayPipelineManager");
    if (!type) return false;
    void *(*method)(Id, Sel) = SYMBOL("class_getInstanceMethod");
    Id (*superclass)(Id) = SYMBOL("class_getSuperclass");
    void *(*imp)(void *) = SYMBOL("method_getImplementation");
    const char *(*encoding)(void *) = SYMBOL("method_getTypeEncoding");
    unsigned char (*add)(Id, Sel, void *, const char *) = SYMBOL("class_addMethod");
    void (*exchange)(void *, void *) = SYMBOL("method_exchangeImplementations");
    if (!method || !superclass || !imp || !encoding || !add || !exchange) return false;
    Sel orig = selectors.setupDefaultPipelineForArbiter;
    Sel hook = selectors.xsim_setupDefaultPipelineForArbiter;
    void *m = method(type, orig);
    if (!m || method(type, hook) || !encoding(m)) return false;
    original_setup_pipeline = imp(m);
    if (!original_setup_pipeline) return false;
    add(type, orig, original_setup_pipeline, encoding(m));
    Id parent = superclass(type);
    if (parent && method(type, orig) == method(parent, orig)) return false;
    if (!add(type, hook, hooked_setup_pipeline, encoding(m))) return false;
    exchange(method(type, orig), method(type, hook));
    return true;
}

static bool track_springboard_orientation(void)
{
    enum { Missing, Installing, Installed };
    static int state;
    int expected = Missing;
    if (!__atomic_compare_exchange_n(&state, &expected, Installing, false, __ATOMIC_ACQUIRE, __ATOMIC_ACQUIRE))
        return expected == Installed;
    bool ready = install_springboard_orientation_hook();
    __atomic_store_n(&state, ready ? Installed : Missing, __ATOMIC_RELEASE);
    return ready;
}

typedef struct {
    void *message;
    void (*lock)(uint32_t *);
    void (*unlock)(uint32_t *);
    Id (*retain)(Id);
    void (*release)(Id);
    Sel setup_if_needed;
    Sel remote_object_proxy;
    ptrdiff_t lock_offset;
    ptrdiff_t conn_offset;
} WbSyncHook;

static WbSyncHook wb_sync;

/* WebBookmarks reads self->_connection without locking or retaining after
 * _setUpConnectionIfNeeded, racing its XPC invalidationHandler on a missing daemon. */
static Id hooked_wb_remote_object_proxy(Id self, Sel cmd)
{
    (void)cmd;
    if (!self) return NULL;
    ((void (*)(Id, Sel))wb_sync.message)(self, wb_sync.setup_if_needed);
    char *base = (char *)self;
    uint32_t *lock_ptr = (uint32_t *)(void *)(base + wb_sync.lock_offset);
    Id *conn_slot = (Id *)(void *)(base + wb_sync.conn_offset);
    wb_sync.lock(lock_ptr);
    Id conn = *conn_slot;
    if (conn) conn = wb_sync.retain(conn);
    wb_sync.unlock(lock_ptr);
    if (!conn) return NULL;
    Id proxy = ((Id (*)(Id, Sel))wb_sync.message)(conn, wb_sync.remote_object_proxy);
    wb_sync.release(conn);
    return proxy;
}

static bool wb_hook_excluded(const char *name)
{
    if (!name || !*name) return true;
    static const char *const skip[] = {
        "launchd_sim", "xpcproxy", "xpcproxy_sim", "SpringBoard", "backboardd", "runningboardd",
        "lsd", "installd", "containermanagerd", "cfprefsd", "notifyd",
        "syslogd", "aslmanager", "trustd", "securityd", "PosterBoard",
        "WidgetRenderer_Default", "MercuryPosterExtension", "MTLCompilerService",
        "geod", "navd", "assetsd", "searchd", "contactsd",
        "chronod", "sleepd", "iconservicesagent", "xsim-appctl", "CoreSimulator-Bridge", "simctl"
    };
    for (Size i = 0; i < sizeof(skip) / sizeof(skip[0]); i++)
        if (!strcmp(skip[i], name)) return true;
    return false;
}

static bool install_wb_sync_proxy_hook(void)
{
    static Id (*wb_look_up)(const char *);
    if (!wb_look_up) wb_look_up = SYMBOL("objc_lookUpClass");
    if (!wb_look_up) return false;
    Id type = wb_look_up("WBTabGroupSyncAgentProxy");
    if (!type) return false;
    void *msg = SYMBOL("objc_msgSend");
    Sel (*reg_sel)(const char *) = SYMBOL("sel_registerName");
    void *(*get_ivar)(Id, const char *) = SYMBOL("class_getInstanceVariable");
    ptrdiff_t (*ivar_offset)(void *) = SYMBOL("ivar_getOffset");
    const char *(*ivar_enc)(void *) = SYMBOL("ivar_getTypeEncoding");
    void *(*get_method)(Id, Sel) = SYMBOL("class_getInstanceMethod");
    Id (*superclass)(Id) = SYMBOL("class_getSuperclass");
    const char *(*method_enc)(void *) = SYMBOL("method_getTypeEncoding");
    void *(*set_imp)(void *, void *) = SYMBOL("method_setImplementation");
    void (*ulock_lock)(uint32_t *) = SYMBOL("os_unfair_lock_lock");
    void (*ulock_unlock)(uint32_t *) = SYMBOL("os_unfair_lock_unlock");
    Id (*retain_fn)(Id) = SYMBOL("objc_retain");
    void (*release_fn)(Id) = SYMBOL("objc_release");
    if (!msg || !reg_sel || !get_ivar || !ivar_offset || !ivar_enc ||
        !get_method || !superclass || !method_enc || !set_imp ||
        !ulock_lock || !ulock_unlock || !retain_fn || !release_fn) return false;

    void *lock_ivar = get_ivar(type, "_lock");
    void *conn_ivar = get_ivar(type, "_connection");
    if (!lock_ivar || !conn_ivar) return false;
    const char *lock_enc = ivar_enc(lock_ivar);
    const char *conn_enc = ivar_enc(conn_ivar);
    if (!lock_enc || !strstr(lock_enc, "os_unfair_lock_s")) return false;
    if (!conn_enc || conn_enc[0] != '@') return false;
    ptrdiff_t lock_offset = ivar_offset(lock_ivar);
    ptrdiff_t conn_offset = ivar_offset(conn_ivar);
    if (lock_offset < (ptrdiff_t)sizeof(void *) || (lock_offset % 4) != 0) return false;
    if (conn_offset < (ptrdiff_t)sizeof(void *) ||
        (conn_offset % (ptrdiff_t)sizeof(void *)) != 0 ||
        lock_offset == conn_offset) return false;

    Sel sel_setup = reg_sel("_setUpConnectionIfNeeded");
    Sel sel_target = reg_sel("_remoteObjectProxy");
    Sel sel_proxy = reg_sel("remoteObjectProxy");
    if (!sel_setup || !sel_target || !sel_proxy) return false;
    if (!get_method(type, sel_setup)) return false;
    void *m = get_method(type, sel_target);
    if (!m) return false;
    Id parent = superclass(type);
    if (parent && get_method(parent, sel_target) == m) return false;
    const char *m_enc = method_enc(m);
    if (!m_enc || m_enc[0] != '@') return false;

    wb_sync.message = msg;
    wb_sync.lock = ulock_lock;
    wb_sync.unlock = ulock_unlock;
    wb_sync.retain = retain_fn;
    wb_sync.release = release_fn;
    wb_sync.setup_if_needed = sel_setup;
    wb_sync.remote_object_proxy = sel_proxy;
    wb_sync.lock_offset = lock_offset;
    wb_sync.conn_offset = conn_offset;
    __atomic_thread_fence(__ATOMIC_RELEASE);
    set_imp(m, (void *)hooked_wb_remote_object_proxy);
    return true;
}

static bool track_wb_sync_proxy(void)
{
    enum { Missing, Installing, Installed };
    static int state;
    if (__atomic_load_n(&state, __ATOMIC_ACQUIRE) == Installed) return true;
    int expected = Missing;
    if (!__atomic_compare_exchange_n(&state, &expected, Installing, false, __ATOMIC_ACQUIRE, __ATOMIC_ACQUIRE))
        return expected == Installed;
    bool ready = install_wb_sync_proxy_hook();
    __atomic_store_n(&state, ready ? Installed : Missing, __ATOMIC_RELEASE);
    return ready;
}

static bool warm_cold_pages(Tree *tree)
{
    if (!track_pages()) return false;
    bool warmed = false;
    for (int i = 0; i < MaxPages; i++) {
        pthread_mutex_lock(&page_lock);
        Id raw_id = page_identities[i];
        Id root_page = raw_id ? load_retained(&pages[i]) : NULL;
        bool known = false;
        if (root_page) {
            for (int k = 0; k < MaxPages; k++)
                if (warm_pages[k] == raw_id) known = true;
            if (!known) {
                for (int k = 0; k < MaxPages; k++) {
                    if (!warm_pages[k]) {
                        warm_pages[k] = raw_id;
                        break;
                    }
                }
            }
        }
        pthread_mutex_unlock(&page_lock);
        if (!root_page) continue;
        if (!known) {
            Id ax_root = get(root_page, selectors.accessibilityRootObjectWrapper);
            if (!ax_root) ax_root = root_page;
            get(ax_root, selectors.accessibilityChildren);
            walk(tree, ax_root, 0);
            warmed = true;
        }
        release(root_page);
    }
    return warmed;
}

static void walk_page(Tree *tree)
{
    if (!track_pages()) return;
    for (int i = 0; i < MaxPages; i++) {
        pthread_mutex_lock(&page_lock);
        Id root_page = page_identities[i] ? load_retained(&pages[i]) : NULL;
        pthread_mutex_unlock(&page_lock);
        if (!root_page) continue;
        Id ax_root = get(root_page, selectors.accessibilityRootObjectWrapper);
        if (!ax_root) ax_root = root_page;
        get(ax_root, selectors.accessibilityChildren);
        walk(tree, ax_root, 0);
        release(root_page);
    }
}

static Packet snapshot(const Request *request, bool can_defer, bool *deferred)
{
    refresh_ui_classes();
    Tree *tree = calloc(1, sizeof(*tree));
    if (!tree) return (Packet){0};
    Json *out = &tree->reply;
    LITERAL(out, "{\"op\":\"snapshot_reply\",\"req_id\":");
    json_uint(out, request->req_id);
    Kind kind = identify(out);
    Id screen = get(classes.UIScreen, selectors.mainScreen);
    CGRect bounds = rectangle(screen, selectors.bounds);
    double scale = has(screen, selectors.scale) ? SEND(double)(screen, selectors.scale) : 0;
    double native_scale = has(screen, selectors.nativeScale) ? SEND(double)(screen, selectors.nativeScale) : scale;
    LITERAL(out, ",\"screen_w\":");
    json_real(out, valid(bounds) ? bounds.w : 0);
    LITERAL(out, ",\"screen_h\":");
    json_real(out, valid(bounds) ? bounds.h : 0);
    LITERAL(out, ",\"scale\":");
    json_real(out, scale > 0 ? scale : 0);
    LITERAL(out, ",\"native_scale\":");
    json_real(out, native_scale > 0 ? native_scale : 0);
    LITERAL(out, ",\"nodes\":[");
    tree->space = get(screen, selectors.coordinateSpace);
    tree->kind = kind;
    Id app = NULL, windows = NULL;
    if (kind == WebContent) {
        if (can_defer && deferred && warm_cold_pages(tree)) {
            free(out->bytes);
            free(tree->webviews.bytes);
            free(tree);
            *deferred = true;
            return (Packet){0};
        }
        walk_page(tree);
    } else {
        app = get(classes.UIApplication, selectors.sharedApplication);
        windows = app_windows(app);
        walk_list(tree, windows, 0);
    }
    LITERAL(out, "],\"webviews\":[");
    if (tree->webviews.failed) out->failed = true;
    write_bytes(out, tree->webviews.bytes, tree->webviews.length);
    free(tree->webviews.bytes);
    LITERAL(out, "]");
    metadata(out, kind, app, windows, request);
    Packet packet = finish(out);
    free(tree);
    return packet;
}

/* One reader, one outstanding request. A timed-out callback may still be in
 * UIKit. It owns its local copy and can only publish to its own generation. */
static struct {
    Mutex lock;
    Condition changed;
    uint64_t generation;
    Request request;
    Packet reply;
    bool pending, running, complete, starting, settling;
} slot;

typedef struct {
    long version;
    void *info, *retain, *release, *description, *equal, *hash, *schedule, *cancel;
    Callback perform;
} SourceContext;

static struct {
    void *loop, *source, *queue;
    void (*signal)(void *);
    void (*wake)(void *);
    void *(*current_mode)(void *);
    void (*release)(void *);
    void (*async)(void *, void *, Callback);
    void (*after)(uint64_t, void *, void *, Callback);
    uint64_t (*dispatch_time_fn)(uint64_t, int64_t);
    void (*remove)(void *, void *, void *);
    void *modes;
} main_thread;

static void publish_reply(uint64_t generation, Packet result)
{
    pthread_mutex_lock(&slot.lock);
    if (slot.generation == generation) {
        slot.reply = result;
        slot.complete = true;
        pthread_cond_signal(&slot.changed);
    } else {
        free(result.bytes);
    }
    pthread_mutex_unlock(&slot.lock);
}

static void perform_deferred_web(void *context)
{
    uint64_t generation = (uint64_t)(uintptr_t)context;
    pthread_mutex_lock(&slot.lock);
    if (slot.generation != generation) {
        pthread_mutex_unlock(&slot.lock);
        return;
    }
    Request request = slot.request;
    pthread_mutex_unlock(&slot.lock);
    void *pool = pool_push();
    Packet result = snapshot(&request, false, NULL);
    pool_pop(pool);
    publish_reply(generation, result);
}

/* Application accessibility starts with the first snapshot, not at boot.
 * While the preference is set, every UIKit process loads its accessibility
 * bundles during launch. The setter notifies running processes, which then
 * load one bundle per matching image. The tree is complete once the image
 * count, compared with the first request, stops growing. A process that never
 * settles answers with whatever tree it has when the grace period ends. */
static struct {
    unsigned char (*enabled)(void);
    void (*enable)(unsigned char);
    unsigned (*image_count)(void);
    bool resolved, requested, started;
    unsigned images, first_images;
    int64_t give_up, changed;
} accessibility;

static int64_t milliseconds(const Timespec *time)
{
    return (int64_t)time->sec * 1000 + time->nsec / 1000000;
}

static void resolve_accessibility(void)
{
    if (accessibility.resolved) return;
    accessibility.enabled = SYMBOL("_AXSApplicationAccessibilityEnabled");
    accessibility.enable = SYMBOL("_AXSApplicationAccessibilitySetEnabled");
    accessibility.image_count = SYMBOL("_dyld_image_count");
    accessibility.resolved = true;
}

/* A process launched with accessibility on has loaded its bundles already. */
static void note_launch_accessibility(void)
{
    resolve_accessibility();
    if (accessibility.enabled && accessibility.enabled()) accessibility.started = true;
}

static bool accessibility_started(bool web, int64_t now)
{
    if (accessibility.started) return true;
    resolve_accessibility();
    if (!accessibility.enabled || !accessibility.enable || !accessibility.image_count)
        return accessibility.started = true;
    if (!accessibility.give_up) {
        accessibility.give_up = now + AccessibilityGraceMs;
        accessibility.first_images = accessibility.image_count();
    }
    if (now > accessibility.give_up) return accessibility.started = true;
    if (!accessibility.enabled()) {
        if (!accessibility.requested) {
            accessibility.requested = true;
            accessibility.enable(1);
        }
        return false;
    }
    if (!web && !cls("UIApplicationAccessibility")) return false;
    unsigned images = accessibility.image_count();
    if (images != accessibility.images) {
        accessibility.images = images;
        accessibility.changed = now;
        return false;
    }
    /* The framework bundles follow UIKit's after a pause. */
    bool growing = images >= accessibility.first_images + AccessibilityGrowth;
    if (now - accessibility.changed >= (growing ? AccessibilitySettleMs : AccessibilityIdleMs))
        accessibility.started = true;
    return accessibility.started;
}

static void perform(void *context)
{
    (void)context;
    pthread_mutex_lock(&slot.lock);
    if (!slot.pending) {
        pthread_mutex_unlock(&slot.lock);
        return;
    }
    slot.pending = false;
    slot.running = true;
    uint64_t generation = slot.generation;
    Request request = slot.request;
    pthread_mutex_unlock(&slot.lock);

    Timespec now;
    bool web = program && strstr(program, "WebContent");
    bool started = clock_gettime(0, &now) || accessibility_started(web, milliseconds(&now));
    pthread_mutex_lock(&slot.lock);
    slot.settling = !started;
    if (!started) {
        slot.running = false;
        if (slot.generation == generation) {
            slot.starting = true;
            slot.complete = true;
            pthread_cond_signal(&slot.changed);
        }
    }
    pthread_mutex_unlock(&slot.lock);
    if (!started) return;

    bool can_defer = main_thread.after && main_thread.dispatch_time_fn && main_thread.queue;
    bool deferred = false;
    void *pool = pool_push();
    Packet result = snapshot(&request, can_defer, &deferred);
    pool_pop(pool);

    pthread_mutex_lock(&slot.lock);
    slot.running = false;
    pthread_mutex_unlock(&slot.lock);

    if (deferred) {
        uint64_t when = main_thread.dispatch_time_fn(0, 450000000LL);
        main_thread.after(when, main_thread.queue, (void *)(uintptr_t)generation, perform_deferred_web);
        return;
    }
    publish_reply(generation, result);
}

static void setup_main_thread(void)
{
    main_thread.queue = SYMBOL("_dispatch_main_q");
    main_thread.async = SYMBOL("dispatch_async_f");
    main_thread.after = SYMBOL("dispatch_after_f");
    main_thread.dispatch_time_fn = SYMBOL("dispatch_time");
    void *(*main_loop)(void) = SYMBOL("CFRunLoopGetMain");
    void *(*create)(void *, long, SourceContext *) = SYMBOL("CFRunLoopSourceCreate");
    void (*add)(void *, void *, void *) = SYMBOL("CFRunLoopAddSource");
    void **common = SYMBOL("kCFRunLoopCommonModes");
    main_thread.remove = SYMBOL("CFRunLoopRemoveSource");
    main_thread.signal = SYMBOL("CFRunLoopSourceSignal");
    main_thread.wake = SYMBOL("CFRunLoopWakeUp");
    main_thread.current_mode = SYMBOL("CFRunLoopCopyCurrentMode");
    main_thread.release = SYMBOL("CFRelease");
    if (!main_loop || !create || !add || !common || !*common || !main_thread.remove ||
        !main_thread.signal || !main_thread.wake || !main_thread.release) return;
    main_thread.loop = main_loop();
    if (!main_thread.loop) return;
    main_thread.modes = *common;
    SourceContext context = {.perform = perform};
    main_thread.source = create(NULL, 0, &context);
    if (main_thread.source) add(main_thread.loop, main_thread.source, main_thread.modes);
}

static bool schedule(void)
{
    bool active = main_thread.source != NULL;
    if (active && main_thread.current_mode) {
        void *mode = main_thread.current_mode(main_thread.loop);
        if (mode) main_thread.release(mode);
        else active = false;
    }
    if (!active && main_thread.queue && main_thread.async) {
        main_thread.async(main_thread.queue, NULL, perform);
        return true;
    }
    if (!main_thread.source) return false;
    main_thread.signal(main_thread.source);
    main_thread.wake(main_thread.loop);
    return true;
}

static bool send_all(int fd, const char *bytes, Size length)
{
    while (length) {
        long n = write(fd, bytes, length);
        if (n < 0 && *__error() == DarwinEintr) continue;
        if (n <= 0) return false;
        bytes += n;
        length -= (Size)n;
    }
    return true;
}

static bool send_packet(int fd, Packet packet)
{
    bool ok = packet.bytes && send_all(fd, packet.bytes, packet.length);
    free(packet.bytes);
    return ok;
}

static bool send_error(int fd, uint64_t req_id, const char *reason)
{
    char line[192];
    int n = snprintf(line, sizeof(line),
        "{\"op\":\"snapshot_reply\",\"req_id\":%llu,\"pid\":%d,\"error\":\"%s\"}\n",
        (unsigned long long)req_id, getpid(), reason);
    return n > 0 && (Size)n < sizeof(line) && send_all(fd, line, (Size)n);
}

/* Loading the bundles can keep the main thread busy for seconds. Until the
 * grace period ends, a request it cannot take is still accessibility starting. */
static int64_t starting_until;

static const char *unfinished(bool settling, int64_t now, const char *error)
{
    if (!settling) return error;
    if (!starting_until) starting_until = now + AccessibilityGraceMs;
    return now < starting_until ? "accessibility_starting" : error;
}

static bool serve_request(int fd, const Request *request)
{
    Timespec deadline;
    if (clock_gettime(0, &deadline)) return send_error(fd, request->req_id, "clock_unavailable");
    int64_t now = milliseconds(&deadline);
    deadline.sec += MainTimeout;
    pthread_mutex_lock(&slot.lock);
    if (slot.running) {
        bool settling = slot.settling;
        pthread_mutex_unlock(&slot.lock);
        return send_error(fd, request->req_id, unfinished(settling, now, "main_thread_busy"));
    }
    slot.request = *request;
    slot.pending = true;
    slot.complete = false;
    slot.starting = false;
    slot.reply = (Packet){0};
    pthread_mutex_unlock(&slot.lock);
    bool queued = schedule();
    pthread_mutex_lock(&slot.lock);
    while (queued && !slot.complete) {
        if (pthread_cond_timedwait(&slot.changed, &slot.lock, &deadline)) break;
    }
    Packet reply = slot.reply;
    bool complete = slot.complete;
    bool starting = slot.starting, settling = slot.settling;
    slot.pending = false;
    slot.generation++;
    pthread_mutex_unlock(&slot.lock);
    if (!queued) return send_error(fd, request->req_id, "main_thread_unavailable");
    if (!complete)
        return send_error(fd, request->req_id, unfinished(settling, now, "main_thread_timeout"));
    if (starting) return send_error(fd, request->req_id, "accessibility_starting");
    if (!reply.bytes) return send_error(fd, request->req_id, "snapshot_encoding_failed");
    return send_packet(fd, reply);
}

static void read_requests(int fd)
{
    char chunk[4096], line[MaxLine];
    Size used = 0;
    for (;;) {
        long n = read(fd, chunk, sizeof(chunk));
        if (n < 0 && *__error() == DarwinEintr) continue;
        if (n <= 0) return;
        for (long i = 0; i < n; i++) {
            if (chunk[i] != '\n') {
                if (used == MaxLine) return;
                line[used++] = chunk[i];
                continue;
            }
            Request request = {0};
            void *pool = pool_push();
            bool parsed = used && decode(line, used, &request);
            pool_pop(pool);
            used = 0;
            if (parsed && !serve_request(fd, &request)) return;
        }
    }
}

static struct {
    unsigned char length, family;
    char path[104];
} address;

static int connect_host(void)
{
    for (int attempt = 0; attempt < ConnectAttempts; attempt++) {
        if (attempt) {
            Timespec delay = {0, 50000000L * attempt};
            nanosleep(&delay, NULL);
        }
        int fd = socket(1, 1, 0); /* Darwin AF_UNIX, SOCK_STREAM */
        if (fd < 0) continue;
        int yes = 1;
        if (!setsockopt(fd, DarwinSocketLevel, DarwinNoSigpipe, &yes, sizeof(yes)) &&
            !connect(fd, &address, address.length)) return fd;
        close(fd);
    }
    return -1;
}

static void *worker(void *arg)
{
    (void)arg;
    int fd = connect_host();
    if (fd < 0) return NULL;
    void *pool = pool_push();
    load_foundation_classes();
    note_launch_accessibility();
    Json hello = {0};
    LITERAL(&hello, "{\"op\":\"hello\"");
    identify(&hello);
    Packet packet = finish(&hello);
    pool_pop(pool);
    if (send_packet(fd, packet)) {
        setup_main_thread();
        read_requests(fd);
        if (main_thread.source) {
            main_thread.remove(main_thread.loop, main_thread.source, main_thread.modes);
            main_thread.release(main_thread.source);
        }
    }
    close(fd);
    return NULL;
}

static bool excluded(const char *name)
{
    if (strstr(name, "WebContent")) return false;
    static const char *const skip[] = {
        "launchd_sim", "xpcproxy", "backboardd", "containermanagerd", "lsd",
        "installd", "mobileassetd", "nsurlsessiond", "securityd", "mediaplaybackd",
        "CoreSimulatorBridge", "simctl", "xctest", "PosterBoard", "MercuryPoster",
        "WidgetRenderer", "InputUI", "notifyd", "syslogd", "aslmanager", "MobileGestaltHelper"
    };
    for (Size i = 0; i < sizeof(skip) / sizeof(skip[0]); i++)
        if (!strcmp(skip[i], name)) return true;
    return ui_noise_token(name);
}

static bool should_attach_process(const char *name)
{
    if (!name || !*name) return false;
    if (!strcmp(name, "SpringBoard") || strstr(name, "WebContent")) return true;
    if (excluded(name)) return false;
    int (*exec_path_fn)(char *, uint32_t *) = SYMBOL("_NSGetExecutablePath");
    if (!exec_path_fn) return true;
    char exec_path[1024];
    uint32_t size = (uint32_t)sizeof(exec_path);
    if (exec_path_fn(exec_path, &size) != 0) return false;
    if (strstr(exec_path, ".app/") && !strstr(exec_path, ".appex/")) return true;
    if (strstr(exec_path, ".appex/") &&
        (strstr(name, "Picker") || strstr(name, "Sheet")) &&
        !ui_noise_token(name))
        return true;
    return false;
}

#if (defined(__APPLE__) && defined(__x86_64__)) || defined(XSIM_TEST_IMAGE_LOOKUP)
extern const void *_dyld_get_shared_cache_range(size_t *);
extern uint32_t _dyld_image_count(void);
extern const void *_dyld_get_image_header(uint32_t);
extern const char *_dyld_get_image_name(uint32_t);
extern const char *dyld_image_path_containing_address(const void *);

/* Home and its wallpaper providers enumerate loaded images during
 * startup. Keep the shortcut independent of UI hooks and app attachment. */
static bool uses_image_path_hint(const char *name)
{
    if (!name || !*name) return false;
    static const char *const programs[] = {
        "SpringBoard", "Spotlight", "WidgetRenderer_Default",
        "AegirPoster", "AmbientPhotoFramePosterProvider",
        "ClockPosterExtension", "CollectionsPoster", "EmojiPosterExtension",
        "ExtragalacticPoster", "GradientPosterExtension", "InfographPoster",
        "MercuryPosterExtension", "PhotosPosterProvider", "PridePosterExtension",
        "Unity2025Poster", "UnityPoster", "WeatherPoster"
    };
    for (Size i = 0; i < sizeof(programs) / sizeof(*programs); ++i)
        if (!strcmp(programs[i], name)) return true;
    return false;
}

static bool image_path_enabled;
static const char *image_path(const void *address);
#if defined(__APPLE__) && !defined(XSIM_TEST_IMAGE_LOOKUP)
__attribute__((used, section("__DATA,__interpose")))
#endif
static const struct {
    const void *replacement;
    const char *(*original)(const void *);
} image_path_api = { image_path, dyld_image_path_containing_address };

static const char *verified_image_name(uint32_t index, const void *address)
{
    const char *name = _dyld_get_image_name(index);
    return name && _dyld_get_image_header(index) == address ? name : NULL;
}

/* Accessibility enumerates images in load order. Looking up
 * each header by scanning every segment makes that pass quadratic. Keep
 * only an index hint, never a path or a pointer into an unloadable image.
 * Concurrent lookups may spoil the hint without changing the result. */
static const char *shared_header_path(const void *address)
{
    static uint32_t next;
    size_t length = 0;
    const void *base = _dyld_get_shared_cache_range(&length);
    if (!base || (uintptr_t)address - (uintptr_t)base >= length) return NULL;

    uint32_t first = __atomic_load_n(&next, __ATOMIC_RELAXED);
    for (uint32_t offset = 0; offset < 16; ++offset) {
        uint32_t index = first + offset;
        const void *header = _dyld_get_image_header(index);
        if (!header) break;
        if (header != address) continue;
        const char *name = verified_image_name(index, address);
        __atomic_store_n(&next, name ? index + 1 : 0, __ATOMIC_RELAXED);
        return name;
    }
    __atomic_store_n(&next, 0, __ATOMIC_RELAXED);

    /* Later load notifications repeat recent headers out of order. The count
     * is a hint too: an unload can already have shortened the list. */
    uint32_t count = _dyld_image_count();
    for (uint32_t offset = 0; offset < 16 && offset < count; ++offset) {
        uint32_t index = count - 1 - offset;
        if (_dyld_get_image_header(index) == address)
            return verified_image_name(index, address);
    }
    return NULL;
}

static const char *image_path(const void *address)
{
    if (address && __atomic_load_n(&image_path_enabled, __ATOMIC_RELAXED)) {
        const char *name = shared_header_path(address);
        if (name) return name;
    }
    const char *(*original)(const void *) =
        ((volatile __typeof__(image_path_api) *)&image_path_api)->original;
    return original(address);
}
#endif

static void on_image_added(const void *mh, long slide)
{
    (void)mh;
    (void)slide;
    track_pages();
}

static void on_springboard_image_added(const void *mh, long slide)
{
    (void)mh;
    (void)slide;
    track_springboard_orientation();
}

static void on_wb_image_added(const void *mh, long slide)
{
    (void)mh;
    (void)slide;
    track_wb_sync_proxy();
}

__attribute__((constructor))
static void start_accessibility(void)
{
    program = getprogname();
    bool runtime_loaded = false;
#if (defined(__APPLE__) && defined(__x86_64__)) || defined(XSIM_TEST_IMAGE_LOOKUP)
    __atomic_store_n(&image_path_enabled, uses_image_path_hint(program), __ATOMIC_RELAXED);
#endif
    if (program && !strcmp(program, "SpringBoard")) {
        runtime_loaded = load_runtime();
        if (runtime_loaded && !track_springboard_orientation()) {
            void (*reg)(void (*)(const void *, long)) = SYMBOL("_dyld_register_func_for_add_image");
            if (reg) reg(on_springboard_image_added);
        }
    }
    if (!wb_hook_excluded(program) && !track_wb_sync_proxy()) {
        void (*reg)(void (*)(const void *, long)) = SYMBOL("_dyld_register_func_for_add_image");
        if (reg) reg(on_wb_image_added);
    }
    const char *path = getenv("XSIM_A11Y_SOCKET");
    if (!path || !*path) return;
    if (!should_attach_process(program)) return;
    Size n = strlen(path);
    if (n >= sizeof(address.path)) return;
    if (!runtime_loaded && !load_runtime()) return;
    bool web = strstr(program, "WebContent") != NULL;
    classes.UIApplication = cls("UIApplication");
    if (!web && !SYMBOL("UIApplicationMain") && !SYMBOL("WKAccessibilityWebPageObject") &&
        !classes.UIApplication) return;
    if (pthread_mutex_init(&slot.lock, NULL) || pthread_cond_init(&slot.changed, NULL) ||
        pthread_mutex_init(&page_lock, NULL)) return;
    if (web && !track_pages()) {
        void (*reg)(void (*)(const void *, long)) = SYMBOL("_dyld_register_func_for_add_image");
        if (reg) reg(on_image_added);
    }
    address.family = 1;
    address.length = (unsigned char)(n + 3);
    memcpy(address.path, path, n + 1);
    void *thread;
    if (!pthread_create(&thread, NULL, worker, NULL)) pthread_detach(thread);
}
