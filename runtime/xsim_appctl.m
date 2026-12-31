/* In-guest iOS simulator app lifecycle bridge for `xsim simctl`.
 *
 * Exercises unmodified Apple MobileInstallation (`MIInstallerClient`),
 * CoreServices (`LSApplicationWorkspace`), and FrontBoardServices
 * (`FBSOpenApplicationService` / `FBSSystemService`) frameworks inside the
 * booted `launchd_sim` domain. Requires valid ad-hoc `LC_CODE_SIGNATURE`
 * with matching simulator tool entitlements (`APPCTL_IDENTIFIER` in prepare_runtime.py).
 */
#import <Foundation/Foundation.h>
#import <Security/SecCertificate.h>
#import <dlfcn.h>
#import <errno.h>
#import <limits.h>
#import <mach-o/dyld.h>
#import <mach/mach.h>
#import <math.h>
#import <notify.h>
#import <objc/message.h>
#import <objc/runtime.h>
#import <poll.h>
#import <signal.h>
#import <spawn.h>
#import <stdint.h>
#import <stdio.h>
#import <stdlib.h>
#import <string.h>
#import <strings.h>
#import <sys/stat.h>
#import <sys/time.h>
#import <sys/wait.h>
#import <unistd.h>

extern char **environ;

static NSMutableDictionary<NSString *, NSString *> *collect_simctl_child_env(void) {
    NSMutableDictionary<NSString *, NSString *> *env = [NSMutableDictionary dictionary];
    const char *prefix = "SIMCTL_CHILD_";
    const size_t prefixLen = strlen(prefix);
    if (!environ) {
        return env;
    }
    for (char **p = environ; *p != NULL; ++p) {
        const char *entry = *p;
        if (strncmp(entry, prefix, prefixLen) != 0) {
            continue;
        }
        const char *eq = strchr(entry + prefixLen, '=');
        if (!eq || eq == entry + prefixLen) {
            continue;
        }
        NSString *key = [[NSString alloc] initWithBytes:(entry + prefixLen)
                                                 length:(NSUInteger)(eq - (entry + prefixLen))
                                               encoding:NSUTF8StringEncoding];
        NSString *val = [NSString stringWithUTF8String:(eq + 1)];
        if (key && val) {
            env[key] = val;
        }
    }
    NSString *extraDyld = env[@"DYLD_INSERT_LIBRARIES"];
    const char *baseDyldRaw = getenv("DYLD_INSERT_LIBRARIES");
    if (extraDyld && extraDyld.length > 0 && baseDyldRaw && baseDyldRaw[0] != '\0') {
        NSMutableArray<NSString *> *merged = [NSMutableArray array];
        NSString *baseDyld = [NSString stringWithUTF8String:baseDyldRaw];
        for (NSString *part in [baseDyld componentsSeparatedByString:@":"]) {
            if (part.length > 0 && ![merged containsObject:part]) {
                [merged addObject:part];
            }
        }
        for (NSString *part in [extraDyld componentsSeparatedByString:@":"]) {
            if (part.length > 0 && ![merged containsObject:part]) {
                [merged addObject:part];
            }
        }
        env[@"DYLD_INSERT_LIBRARIES"] = [merged componentsJoinedByString:@":"];
    }
    return env;
}

static BOOL load_fw(const char *path) {
    void *h = dlopen(path, RTLD_NOW | RTLD_GLOBAL);
    if (!h) {
        fprintf(stderr, "dlopen(%s) failed: %s\n", path, dlerror() ?: "unknown");
        return NO;
    }
    return YES;
}

static id get_default_workspace(void) {
    Class cls = objc_getClass("LSApplicationWorkspace");
    if (!cls) {
        return nil;
    }
    return ((id(*)(Class, SEL))objc_msgSend)(cls, sel_registerName("defaultWorkspace"));
}

static BOOL check_proxy_installed(NSString *bid) {
    Class proxyCls = objc_getClass("LSApplicationProxy");
    SEL proxySel = sel_registerName("applicationProxyForIdentifier:");
    if (!proxyCls || ![proxyCls respondsToSelector:proxySel]) {
        return NO;
    }
    id proxy = ((id(*)(Class, SEL, id))objc_msgSend)(proxyCls, proxySel, bid);
    if (!proxy) {
        return NO;
    }
    SEL isInstSel = sel_registerName("isInstalled");
    BOOL installed = [proxy respondsToSelector:isInstSel]
        ? ((BOOL(*)(id, SEL))objc_msgSend)(proxy, isInstSel)
        : YES;
    fprintf(stderr, "applicationProxyForIdentifier(%s)=%p installed=%d\n",
            [bid UTF8String], (__bridge void *)proxy, (int)installed);
    return installed;
}

static id build_install_options(NSString *bid) {
    Class optsCls = objc_getClass("MIInstallOptions");
    if (!optsCls) {
        return nil;
    }
    id opts = [[optsCls alloc] init];
    if (!opts) {
        return nil;
    }
    SEL setTargetSel = sel_registerName("setInstallTargetType:");
    if ([opts respondsToSelector:setTargetSel]) {
        ((void(*)(id, SEL, NSUInteger))objc_msgSend)(opts, setTargetSel, (NSUInteger)1);
    }
    SEL setDevSel = sel_registerName("setDeveloperInstall:");
    if ([opts respondsToSelector:setDevSel]) {
        ((void(*)(id, SEL, BOOL))objc_msgSend)(opts, setDevSel, YES);
    }
    SEL setUserSel = sel_registerName("setUserInitiated:");
    if ([opts respondsToSelector:setUserSel]) {
        ((void(*)(id, SEL, BOOL))objc_msgSend)(opts, setUserSel, YES);
    }
    SEL setBidSel = sel_registerName("setBundleIdentifier:");
    if ([opts respondsToSelector:setBidSel] && bid.length > 0) {
        ((void(*)(id, SEL, id))objc_msgSend)(opts, setBidSel, bid);
    }
    SEL setAllowLocal = sel_registerName("setAllowLocalProvisioned:");
    if ([opts respondsToSelector:setAllowLocal]) {
        ((void(*)(id, SEL, BOOL))objc_msgSend)(opts, setAllowLocal, YES);
    }
    return opts;
}

static int64_t install_wait_secs(void) {
    const char *raw = getenv("XSIM_APPCTL_INSTALL_TIMEOUT_SECS");
    char *end = NULL;
    long v = raw ? strtol(raw, &end, 10) : 300;
    if (raw && (end == raw || *end != '\0')) {
        v = 300;
    }
    if (v < 10 || v > 900) {
        v = 300;
    }
    return v;
}

static int cmd_terminate(const char *bundle_id);
static int query_fbs_pid(id sysSvc, NSString *bid);

// iOS ends the old version of an app when a new one is installed. That is the work of the install coordinator, and
// cmd_install() uses the installer below it. Without this, the next launch shows the old version again.
static void end_old_version(NSString *bid) {
    load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices");
    Class sysCls = objc_getClass("FBSSystemService");
    id sysSvc = sysCls ? ((id(*)(Class, SEL))objc_msgSend)(sysCls, sel_registerName("sharedService")) : nil;
    if (query_fbs_pid(sysSvc, bid) > 0) {
        (void)cmd_terminate([bid UTF8String]);
    }
}

static int cmd_install(const char *app_path, const char *bundle_id, BOOL allow_register_fallback) {
    if (!load_fw("/System/Library/Frameworks/CoreServices.framework/CoreServices")) {
        return 2;
    }
    load_fw("/System/Library/PrivateFrameworks/InstalledContentLibrary.framework/InstalledContentLibrary");
    BOOL has_mi = load_fw("/System/Library/PrivateFrameworks/MobileInstallation.framework/MobileInstallation");

    NSString *pathStr = [NSString stringWithUTF8String:app_path];
    NSURL *url = [NSURL fileURLWithPath:pathStr isDirectory:YES];
    NSString *bid = [NSString stringWithUTF8String:bundle_id];
    BOOL ok = NO;

    if (has_mi) {
        Class clientCls = objc_getClass("MIInstallerClient");
        Class idCls = objc_getClass("MIAppIdentity");
        id opts = build_install_options(bid);
        id ident = (idCls && [idCls instancesRespondToSelector:sel_registerName("initWithBundleID:")])
            ? ((id(*)(id, SEL, id))objc_msgSend)([idCls alloc], sel_registerName("initWithBundleID:"), bid)
            : nil;
        SEL instSel = sel_registerName(
            "installURL:identity:targetingDomain:withOptions:returningResultInfo:completion:"
        );
        if (clientCls && opts && [clientCls instancesRespondToSelector:instSel]) {
            const NSUInteger domain = 2;
            for (int attempt = 0; attempt < 4 && !ok; ++attempt) {
                if (attempt > 0) {
                    usleep(500000);
                }
                id client = [[clientCls alloc] init];
                __block BOOL cb_success = NO;
                __block NSError *cb_err = nil;
                __block NSArray *cb_records = nil;
                __block id cb_promise = nil;
                dispatch_semaphore_t sem = dispatch_semaphore_create(0);
                void (^cb)(BOOL, NSArray *, id, NSError *) = ^(BOOL success, NSArray *records, id promise, NSError *err) {
                    cb_success = success;
                    cb_records = records;
                    cb_promise = promise;
                    cb_err = err;
                    dispatch_semaphore_signal(sem);
                };
                ((void(*)(id, SEL, id, id, NSUInteger, id, BOOL, id))objc_msgSend)(
                    client, instSel, url, ident, domain, opts, YES, cb
                );
                long w = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, install_wait_secs() * NSEC_PER_SEC));
                fprintf(stderr, "MIInstallerClient(domain=%lu,try=%d) w=%ld success=%d records=%lu promise=%s err=%s\n",
                        (unsigned long)domain,
                        attempt + 1,
                        w,
                        (int)cb_success,
                        (unsigned long)[cb_records count],
                        cb_promise ? [[cb_promise description] UTF8String] : "nil",
                        cb_err ? [[cb_err description] UTF8String] : "nil");
                if (w == 0 && cb_success && cb_err == nil) {
                    ok = YES;
                } else if (!cb_err || ![cb_err.domain isEqualToString:NSCocoaErrorDomain] || cb_err.code != 4097) {
                    break;
                }
            }
        }
    }

    if (ok) {
        end_old_version(bid);
        for (int i = 0; i < 20; ++i) {
            if (check_proxy_installed(bid)) {
                return 0;
            }
            usleep(100000);
        }
        return 0;
    }

    id ws = get_default_workspace();
    if (allow_register_fallback && ws) {
        SEL regSel = sel_registerName("registerApplication:");
        if ([ws respondsToSelector:regSel]) {
            ok = ((BOOL(*)(id, SEL, id))objc_msgSend)(ws, regSel, url);
            fprintf(stderr, "registerApplication: -> %d\n", (int)ok);
        }
    }
    if (check_proxy_installed(bid)) {
        ok = YES;
    }
    return ok ? 0 : 1;
}

static int cmd_uninstall(const char *app_path, const char *bundle_id) {
    if (!load_fw("/System/Library/Frameworks/CoreServices.framework/CoreServices")) {
        return 2;
    }
    load_fw("/System/Library/PrivateFrameworks/InstalledContentLibrary.framework/InstalledContentLibrary");
    BOOL has_mi = load_fw("/System/Library/PrivateFrameworks/MobileInstallation.framework/MobileInstallation");
    NSString *bid = [NSString stringWithUTF8String:bundle_id];
    BOOL ok = NO;

    if (has_mi) {
        Class clientCls = objc_getClass("MIInstallerClient");
        NSDictionary *opts = @{};
        SEL uninstSel = sel_registerName("uninstallIdentifiers:withOptions:completion:");
        if (clientCls && [clientCls instancesRespondToSelector:uninstSel]) {
            for (int attempt = 0; attempt < 4 && !ok; ++attempt) {
                if (attempt > 0) {
                    usleep(500000);
                }
                id client = [[clientCls alloc] init];
                __block BOOL cb_ok = NO;
                __block NSError *cb_err = nil;
                dispatch_semaphore_t sem = dispatch_semaphore_create(0);
                void (^cb)(NSArray *, NSError *) = ^(NSArray *records, NSError *err) {
                    (void)records;
                    cb_err = err;
                    cb_ok = (err == nil);
                    dispatch_semaphore_signal(sem);
                };
                ((void(*)(id, SEL, id, id, id))objc_msgSend)(client, uninstSel, @[bid], opts, cb);
                long w = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_SEC));
                fprintf(stderr, "MIInstallerClient uninstall(try=%d) w=%ld ok=%d err=%s\n",
                        attempt + 1, w, (int)cb_ok, cb_err ? [[cb_err description] UTF8String] : "nil");
                if (w == 0 && cb_ok) {
                    ok = YES;
                } else if (!cb_err || ![cb_err.domain isEqualToString:NSCocoaErrorDomain] || cb_err.code != 4097) {
                    break;
                }
            }
        }
    }

    if (!ok) {
        id ws = get_default_workspace();
        if (ws && strlen(app_path) > 0) {
            NSURL *url = [NSURL fileURLWithPath:[NSString stringWithUTF8String:app_path] isDirectory:YES];
            SEL unregSel = sel_registerName("unregisterApplication:");
            if ([ws respondsToSelector:unregSel]) {
                ok = ((BOOL(*)(id, SEL, id))objc_msgSend)(ws, unregSel, url);
                fprintf(stderr, "unregisterApplication: -> %d\n", (int)ok);
            }
        }
    }
    return ok ? 0 : 1;
}

static int query_fbs_pid(id sysSvc, NSString *bid) {
    if (!sysSvc) {
        return -1;
    }
    SEL pidSel = sel_registerName("pidForApplication:");
    if (![sysSvc respondsToSelector:pidSel]) {
        return -1;
    }
    return ((int(*)(id, SEL, id))objc_msgSend)(sysSvc, pidSel, bid);
}

// The first start of a large app on a slow machine takes far longer than FrontBoard needs otherwise. Giving up early
// and asking again only adds work, so the first request may use this whole budget. It leaves time for the remaining
// requests before the 120-second launcher watchdog.
static const int64_t APP_START_SECS = 75;
static dispatch_time_t open_deadline = 0;

static void begin_open(void) {
    open_deadline = dispatch_time(DISPATCH_TIME_NOW, APP_START_SECS * (int64_t)NSEC_PER_SEC);
}

static BOOL open_timed_out(void) {
    return dispatch_time(DISPATCH_TIME_NOW, 0) >= open_deadline;
}

static BOOL wait_for_open(dispatch_semaphore_t sem) {
    dispatch_time_t minimum = dispatch_time(DISPATCH_TIME_NOW, 10 * (int64_t)NSEC_PER_SEC);
    return dispatch_semaphore_wait(sem, MAX(minimum, open_deadline)) == 0;
}

static int cmd_container(const char *bundle_id, const char *kind) {
    if (!load_fw("/System/Library/Frameworks/CoreServices.framework/CoreServices")) {
        return 2;
    }
    NSString *bid = [NSString stringWithUTF8String:bundle_id];
    Class proxyCls = objc_getClass("LSApplicationProxy");
    SEL proxySel = sel_registerName("applicationProxyForIdentifier:");
    if (!proxyCls || ![proxyCls respondsToSelector:proxySel]) {
        return 2;
    }
    id proxy = ((id(*)(Class, SEL, id))objc_msgSend)(proxyCls, proxySel, bid);
    if (!proxy) {
        fprintf(stderr, "application `%s` not found\n", bundle_id);
        return 1;
    }
    SEL isInstSel = sel_registerName("isInstalled");
    BOOL installed = [proxy respondsToSelector:isInstSel]
        ? ((BOOL(*)(id, SEL))objc_msgSend)(proxy, isInstSel)
        : YES;
    NSURL *bundleURL = [proxy respondsToSelector:sel_registerName("bundleURL")]
        ? ((id(*)(id, SEL))objc_msgSend)(proxy, sel_registerName("bundleURL"))
        : nil;
    if (!installed && !bundleURL) {
        fprintf(stderr, "application `%s` is not installed\n", bundle_id);
        return 1;
    }
    NSURL *targetURL = bundleURL;
    if (kind && strcmp(kind, "data") == 0) {
        targetURL = [proxy respondsToSelector:sel_registerName("dataContainerURL")]
            ? ((id(*)(id, SEL))objc_msgSend)(proxy, sel_registerName("dataContainerURL"))
            : nil;
    } else if (kind && strcmp(kind, "app") != 0) {
        fprintf(stderr, "unsupported container kind `%s`\n", kind);
        return 64;
    }
    NSString *pathStr = (targetURL && [targetURL respondsToSelector:sel_registerName("path")])
        ? ((id(*)(id, SEL))objc_msgSend)(targetURL, sel_registerName("path"))
        : nil;
    if (!pathStr || pathStr.length == 0) {
        fprintf(stderr, "container (%s) unavailable for `%s`\n", kind ?: "app", bundle_id);
        return 1;
    }
    printf("%s\n", [pathStr UTF8String]);
    return 0;
}

static BOOL is_fbs_not_found(NSError *error) {
    const int maxErrorDepth = 8;
    for (int depth = 0; error && depth < maxErrorDepth; ++depth) {
        if ([error.domain isEqualToString:@"FBSOpenApplicationErrorDomain"] && error.code == 4) {
            return YES;
        }
        error = error.userInfo[NSUnderlyingErrorKey];
    }
    return NO;
}

// FrontBoard can report a running app as exited when it recorded the process just before the exec that turned it into
// the app. Every later request to that process fails the same way, so only a new process helps.
static BOOL is_reported_exited(NSError *error) {
    const int maxErrorDepth = 8;
    for (int depth = 0; error && depth < maxErrorDepth; ++depth) {
        if ([error.domain isEqualToString:@"FBSOpenApplicationServiceErrorDomain"] && error.code == 3) {
            return YES;
        }
        error = error.userInfo[NSUnderlyingErrorKey];
    }
    return NO;
}

static NSString *fbs_string_const(const char *sym, NSString *fallback) {
    void *ptr = dlsym(RTLD_DEFAULT, sym);
    if (ptr) {
        NSString *val = *(NSString *__unsafe_unretained *)ptr;
        if (val && [val isKindOfClass:[NSString class]]) {
            return val;
        }
    }
    return fallback;
}

static int cmd_open(const char *bundle_id, int argc, const char *argv[], int arg_start, BOOL wait_for_debugger) {
    if (!load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices")) {
        return 2;
    }
    NSString *bid = [NSString stringWithUTF8String:bundle_id];
    Class svcCls = objc_getClass("FBSOpenApplicationService");
    Class sysCls = objc_getClass("FBSSystemService");
    id sysSvc = sysCls ? ((id(*)(Class, SEL))objc_msgSend)(sysCls, sel_registerName("sharedService")) : nil;

    begin_open();

    NSMutableDictionary<NSString *, NSString *> *childEnv = collect_simctl_child_env();
    NSMutableDictionary *openOptsDict = nil;
    id openOpts = nil;
    if (argc > arg_start || [childEnv count] > 0 || wait_for_debugger) {
        openOptsDict = [NSMutableDictionary dictionary];
        NSMutableDictionary *debugDict = [NSMutableDictionary dictionary];
        if (argc > arg_start) {
            NSMutableArray<NSString *> *argsArray = [NSMutableArray arrayWithCapacity:(NSUInteger)(argc - arg_start)];
            for (int i = arg_start; i < argc; ++i) {
                [argsArray addObject:[NSString stringWithUTF8String:argv[i]]];
            }
            debugDict[fbs_string_const("FBSDebugOptionKeyArguments", @"__Arguments")] = argsArray;
        }
        if ([childEnv count] > 0) {
            debugDict[fbs_string_const("FBSDebugOptionKeyEnvironment", @"__Environment")] = childEnv;
        }
        if (wait_for_debugger) {
            debugDict[fbs_string_const("FBSDebugOptionKeyWaitForDebugger", @"__WaitForDebugger")] = (__bridge id)kCFBooleanTrue;
        }
        openOptsDict[fbs_string_const("FBSOpenApplicationOptionKeyDebuggingOptions", @"__DebugOptions")] = debugDict;
        Class optsCls = objc_getClass("FBSOpenApplicationOptions");
        SEL optsSel = sel_registerName("optionsWithDictionary:");
        if (optsCls && [optsCls respondsToSelector:optsSel]) {
            openOpts = ((id(*)(Class, SEL, id))objc_msgSend)(optsCls, optsSel, openOptsDict);
        }
    }

    if (svcCls) {
        id svc = ((id(*)(Class, SEL))objc_msgSend)(svcCls, sel_registerName("serviceWithDefaultShellEndpoint"));
        SEL openSel = sel_registerName("openApplication:withOptions:completion:");
        if (svc && [svc respondsToSelector:openSel]) {
            int maxAttempts = 2;
            for (int attempt = 0; attempt < maxAttempts; ++attempt) {
                __block BOOL done = NO;
                __block NSError *openErr = nil;
                __block id handleOut = nil;
                dispatch_semaphore_t sem = dispatch_semaphore_create(0);
                void (^cb)(id, NSError *) = ^(id handle, NSError *error) {
                    handleOut = handle;
                    openErr = error;
                    done = YES;
                    dispatch_semaphore_signal(sem);
                };
                ((void(*)(id, SEL, id, id, id))objc_msgSend)(svc, openSel, bid, openOpts, cb);
                (void)wait_for_open(sem);
                if (done && !openErr) {
                    int pid = query_fbs_pid(sysSvc, bid);
                    if (pid <= 0 && handleOut && [handleOut respondsToSelector:sel_registerName("pid")]) {
                        pid = ((int(*)(id, SEL))objc_msgSend)(handleOut, sel_registerName("pid"));
                    }
                    fprintf(stderr, "FBSOpenApplicationService ok handle=%s pid=%d debug_env=%lu\n",
                            handleOut ? [[handleOut description] UTF8String] : "nil",
                            pid,
                            (unsigned long)[childEnv count]);
                    printf("pid=%d\n", pid > 0 ? pid : 0);
                    return 0;
                }
                fprintf(stderr, "FBSOpenApplicationService err=%s\n",
                        openErr ? [[openErr description] UTF8String] : "timeout");
                if (attempt + 1 < maxAttempts) {
                    if (is_reported_exited(openErr) && query_fbs_pid(sysSvc, bid) > 0) {
                        fprintf(stderr, "relaunch: terminating existing %s before retry\n", bundle_id);
                        (void)cmd_terminate(bundle_id);
                        usleep(300000);
                    } else {
                        fprintf(stderr, "launch: waiting before retrying %s\n", bundle_id);
                        usleep(1500000);
                    }
                    continue;
                }
                if (maxAttempts == 2 && is_fbs_not_found(openErr)
                    && load_fw("/System/Library/Frameworks/CoreServices.framework/CoreServices")
                    && check_proxy_installed(bid)) {
                    maxAttempts = 4;
                    fprintf(stderr, "launch: %s registered in LaunchServices; waiting for FrontBoard sync\n", bundle_id);
                    usleep(1500000);
                    continue;
                }
                break;
            }
        }
    }

    if (sysSvc) {
        SEL openSys = sel_registerName("openApplication:options:withResult:");
        if ([sysSvc respondsToSelector:openSys]) {
            dispatch_semaphore_t sem2 = dispatch_semaphore_create(0);
            __block NSError *sysErr = nil;
            void (^cb2)(NSError *) = ^(NSError *error) {
                sysErr = error;
                dispatch_semaphore_signal(sem2);
            };
            ((void(*)(id, SEL, id, id, id))objc_msgSend)(sysSvc, openSys, bid, openOptsDict, cb2);
            BOOL answered = wait_for_open(sem2);
            if (answered && !sysErr) {
                int pid = query_fbs_pid(sysSvc, bid);
                printf("pid=%d\n", pid > 0 ? pid : 0);
                return 0;
            }
            fprintf(stderr, "FBSSystemService openApplication err=%s\n",
                    sysErr ? [[sysErr description] UTF8String] : "timeout");
        }
    }
    return 1;
}

static int cmd_terminate(const char *bundle_id) {
    if (!load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices")) {
        return 2;
    }
    NSString *bid = [NSString stringWithUTF8String:bundle_id];
    Class sysCls = objc_getClass("FBSSystemService");
    id sysSvc = sysCls ? ((id(*)(Class, SEL))objc_msgSend)(sysCls, sel_registerName("sharedService")) : nil;
    if (!sysSvc) {
        return 3;
    }
    SEL termComp = sel_registerName("terminateApplication:forReason:andReport:withDescription:completion:");
    if ([sysSvc respondsToSelector:termComp]) {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block BOOL termOk = NO;
        __block NSError *termErr = nil;
        void (^cb)(BOOL, NSError *) = ^(BOOL ok, NSError *error) {
            termOk = ok;
            termErr = error;
            dispatch_semaphore_signal(sem);
        };
        ((void(*)(id, SEL, id, long, BOOL, id, id))objc_msgSend)(
            sysSvc, termComp, bid, 1L, NO, @"xsim simctl terminate", cb);
        long w = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC));
        fprintf(stderr, "terminateApplication -> w=%ld ok=%d err=%s\n",
                w, (int)termOk, termErr ? [[termErr description] UTF8String] : "nil");
        return (w == 0 && termOk) ? 0 : 1;
    }
    return 1;
}

typedef enum { OpenFailed, OpenRetry, OpenExited, OpenSucceeded } OpenResult;

static OpenResult url_failure(NSError *error) {
    if (is_reported_exited(error)) {
        return OpenExited;
    }
    // LaunchServices can wrap a FrontBoard failure in an underlying error.
    const int maxErrorDepth = 8;
    for (int depth = 0; error && depth < maxErrorDepth; ++depth) {
        if ([error.domain isEqualToString:@"FBSOpenApplicationServiceErrorDomain"] &&
            (error.code == 4 || error.code == 5)) {
            return OpenRetry;
        }
        if ([error.domain isEqualToString:NSPOSIXErrorDomain] &&
            (error.code == EBUSY || error.code == EAGAIN || error.code == ETIMEDOUT)) {
            return OpenRetry;
        }
        if ([error.domain isEqualToString:NSURLErrorDomain] && error.code == NSURLErrorTimedOut) {
            return OpenRetry;
        }
        NSString *desc = error.localizedDescription;
        if (desc && [desc rangeOfString:@"timed out" options:NSCaseInsensitiveSearch].location != NSNotFound) {
            return OpenRetry;
        }
        error = error.userInfo[NSUnderlyingErrorKey];
    }
    return OpenFailed;
}

static OpenResult open_workspace_options(id ws, NSURL *url, const char *selector) {
    SEL sel = sel_registerName(selector);
    if (![ws respondsToSelector:sel]) {
        return OpenFailed;
    }
    NSError *err = nil;
    BOOL ok = ((BOOL(*)(id, SEL, id, id, NSError *__autoreleasing *))objc_msgSend)(
        ws, sel, url, @{}, &err);
    fprintf(stderr, "%s -> ok=%d err=%s\n", selector, (int)ok, err ? err.description.UTF8String : "nil");
    return ok && !err ? OpenSucceeded : url_failure(err);
}

static OpenResult open_workspace_configured(id ws, NSURL *url) {
    SEL sel = sel_registerName("openURL:configuration:completionHandler:");
    if (![ws respondsToSelector:sel]) {
        return OpenFailed;
    }
    Class cfgCls = objc_getClass("_LSOpenConfiguration");
    id cfg = [[cfgCls alloc] init];
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block uintptr_t result = 0;
    __block NSError *err = nil;
    void (^cb)(uintptr_t, NSError *) = ^(uintptr_t raw, NSError *error) {
        result = raw;
        err = error;
        dispatch_semaphore_signal(sem);
    };
    ((void(*)(id, SEL, id, id, id))objc_msgSend)(ws, sel, url, cfg, cb);
    if (!wait_for_open(sem)) {
        fprintf(stderr, "openURL:configuration:completionHandler: timed out\n");
        return OpenRetry;
    }
    fprintf(stderr, "openURL:configuration:completionHandler: -> raw=0x%lx err=%s\n",
            (unsigned long)result, err ? err.description.UTF8String : "nil");
    return result && !err ? OpenSucceeded : url_failure(err);
}

static OpenResult open_url_via_workspace(NSURL *url, BOOL settings) {
    id ws = get_default_workspace();
    if (!ws) {
        return OpenFailed;
    }
    const char *sensitive = "openSensitiveURL:withOptions:error:";
    OpenResult first = settings ? open_workspace_options(ws, url, sensitive) : open_workspace_configured(ws, url);
    if (first == OpenSucceeded || first == OpenExited || open_timed_out()) {
        return first;
    }
    OpenResult second = settings ? open_workspace_configured(ws, url) : open_workspace_options(ws, url, sensitive);
    if (second == OpenSucceeded || second == OpenExited || open_timed_out()) {
        return second;
    }
    OpenResult failure = first == OpenRetry ? first : second;
    if (settings) {
        return failure;
    }
    OpenResult options = open_workspace_options(ws, url, "openURL:withOptions:error:");
    if (options == OpenSucceeded) {
        return options;
    }
    SEL legacySel = sel_registerName("openURL:");
    if ([ws respondsToSelector:legacySel] && ((BOOL(*)(id, SEL, id))objc_msgSend)(ws, legacySel, url)) {
        return OpenSucceeded;
    }
    return options == OpenRetry ? options : failure;
}

static OpenResult open_url_with_frontboard(NSURL *url, NSString *bundleId) {
    OpenResult failure = OpenFailed;
    NSString * const *symPtr = (NSString * const *)dlsym(RTLD_DEFAULT, "FBSOpenApplicationOptionKeyPayloadURL");
    NSString *payloadKey = (symPtr && *symPtr) ? *symPtr : @"__PayloadURL";
    NSDictionary *optsDict = @{ payloadKey: url };

    Class svcCls = objc_getClass("FBSOpenApplicationService");
    id svc = ((id(*)(Class, SEL))objc_msgSend)(svcCls, sel_registerName("serviceWithDefaultShellEndpoint"));
    SEL openSel = sel_registerName("openApplication:withOptions:completion:");
    if ([svc respondsToSelector:openSel]) {
        Class optsCls = objc_getClass("FBSOpenApplicationOptions");
        SEL optsSel = sel_registerName("optionsWithDictionary:");
        id openOpts = [optsCls respondsToSelector:optsSel]
            ? ((id(*)(Class, SEL, id))objc_msgSend)(optsCls, optsSel, optsDict)
            : optsDict;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block NSError *openErr = nil;
        void (^cb)(id, NSError *) = ^(id handle, NSError *error) {
            (void)handle;
            openErr = error;
            dispatch_semaphore_signal(sem);
        };
        ((void(*)(id, SEL, id, id, id))objc_msgSend)(svc, openSel, bundleId, openOpts, cb);
        if (wait_for_open(sem)) {
            if (!openErr) {
                return OpenSucceeded;
            }
            fprintf(stderr, "FBS openURL %s: %s\n", bundleId.UTF8String, openErr.description.UTF8String);
            failure = url_failure(openErr);
            if (failure == OpenExited) {
                return failure;
            }
        } else {
            fprintf(stderr, "FBS openURL %s timed out\n", bundleId.UTF8String);
            failure = OpenRetry;
        }
    }

    Class sysCls = objc_getClass("FBSSystemService");
    id sysSvc = ((id(*)(Class, SEL))objc_msgSend)(sysCls, sel_registerName("sharedService"));
    SEL openSys = sel_registerName("openApplication:options:withResult:");
    if ([sysSvc respondsToSelector:openSys]) {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block NSError *sysErr = nil;
        void (^cb)(NSError *) = ^(NSError *error) {
            sysErr = error;
            dispatch_semaphore_signal(sem);
        };
        ((void(*)(id, SEL, id, id, id))objc_msgSend)(sysSvc, openSys, bundleId, optsDict, cb);
        if (wait_for_open(sem)) {
            if (!sysErr) {
                return OpenSucceeded;
            }
            fprintf(stderr, "FBSSystemService openURL %s: %s\n", bundleId.UTF8String, sysErr.description.UTF8String);
            return failure == OpenRetry ? failure : url_failure(sysErr);
        }
        fprintf(stderr, "FBSSystemService openURL %s timed out\n", bundleId.UTF8String);
        return OpenRetry;
    }
    return failure;
}

static NSString *map_settings_section(NSString *root) {
    NSString *lower = root.lowercaseString;
    if ([lower isEqualToString:@"general"]) return @"General";
    if ([lower isEqualToString:@"wifi"]) return @"WiFi";
    if ([lower isEqualToString:@"bluetooth"]) return @"Bluetooth";
    if ([lower isEqualToString:@"privacy"]) return @"PrivacyAndSecurity";
    if ([lower isEqualToString:@"accessibility"]) return @"Accessibility";
    if ([lower isEqualToString:@"developer"]) return @"Developer";
    if ([lower isEqualToString:@"notifications"] || [lower isEqualToString:@"notifications_id"]) {
        return @"Notifications";
    }
    if ([lower isEqualToString:@"battery"] || [lower isEqualToString:@"battery_usage"]) {
        return @"Battery";
    }
    if ([lower isEqualToString:@"display"]) return @"Display";
    if ([lower isEqualToString:@"sounds"]) return @"Sounds";
    if ([lower isEqualToString:@"passcode"]) return @"Passcode";
    if ([lower isEqualToString:@"wallpaper"]) return @"Wallpaper";
    if ([lower isEqualToString:@"wallet"]) return @"Wallet";
    if ([lower isEqualToString:@"apps"]) return @"Apps";
    return root;
}

static NSURL *canonicalize_settings_url(NSURL *url) {
    NSString *scheme = url.scheme.lowercaseString;
    if ([scheme isEqualToString:@"settings-navigation"]) {
        return url;
    }
    if ([scheme isEqualToString:@"app-settings"]) {
        NSString *spec = url.resourceSpecifier ?: @"";
        while ([spec hasPrefix:@"/"]) {
            spec = [spec substringFromIndex:1];
        }
        NSString *target = spec.length > 0
            ? [NSString stringWithFormat:@"settings-navigation://com.apple.Settings.Apps/%@", spec]
            : @"settings-navigation://com.apple.Settings.Apps";
        return [NSURL URLWithString:target] ?: url;
    }
    if (![scheme isEqualToString:@"app-prefs"] && ![scheme isEqualToString:@"prefs"]) {
        return url;
    }
    NSString *spec = url.resourceSpecifier ?: @"";
    while ([spec hasPrefix:@"/"]) {
        spec = [spec substringFromIndex:1];
    }
    NSString *rootVal = nil;
    NSString *pathVal = nil;
    for (NSString *part in [spec componentsSeparatedByString:@"&"]) {
        NSRange eq = [part rangeOfString:@"="];
        if (eq.location == NSNotFound) {
            continue;
        }
        NSString *k = [[part substringToIndex:eq.location] lowercaseString];
        NSString *v = [[part substringFromIndex:eq.location + 1] stringByRemovingPercentEncoding];
        if ([k isEqualToString:@"root"] && v.length > 0) {
            rootVal = map_settings_section(v);
        } else if ([k isEqualToString:@"path"] && v.length > 0) {
            pathVal = v;
        }
    }
    if (!rootVal.length) {
        return [NSURL URLWithString:@"settings-navigation://com.apple.Settings.General"] ?: url;
    }
    NSString *nav = pathVal.length > 0
        ? [NSString stringWithFormat:@"settings-navigation://com.apple.Settings.%@/%@", rootVal, pathVal]
        : [NSString stringWithFormat:@"settings-navigation://com.apple.Settings.%@", rootVal];
    return [NSURL URLWithString:nav] ?: url;
}

// `simctl openurl` ends on a Mac while iOS still asks "Open in ...?", and the question stays until someone answers it.
static const int OPEN_ANSWER_MS = 3000;
static const int OPEN_ASK_MS = 60000;

/// Ask iOS to open a link in an app, and stay until it has an answer. Only failures of the start are repeated: after
/// "Cancel", another request would open the link all the same.
static int cmd_openurl_wait(const char *raw_url) {
    setsid(); // The session of `simctl openurl` ends before this process, and so does the reader of its output.
    signal(SIGPIPE, SIG_IGN);
    NSString *text = [NSString stringWithUTF8String:raw_url];
    NSURL *url = text ? [NSURL URLWithString:text] : nil;
    if (!url || !load_fw("/System/Library/Frameworks/CoreServices.framework/CoreServices")) {
        return 2;
    }
    id ws = get_default_workspace();
    if (!ws) {
        return 2;
    }
    open_deadline = DISPATCH_TIME_FOREVER;
    fprintf(stderr, "openurl: asking iOS\n");
    const int maxAttempts = 3;
    for (int attempt = 1; attempt <= maxAttempts; ++attempt) {
        OpenResult result = open_workspace_configured(ws, url);
        if (result == OpenSucceeded) {
            return 0;
        }
        if (result == OpenFailed) {
            return 1;
        }
        usleep(1500000);
    }
    return 1;
}

/// Open a link in an app. When iOS has not answered soon after the request, it asks the user, and that counts as done.
static int open_app_link(const char *raw_url) {
    char path[PATH_MAX];
    uint32_t size = sizeof(path);
    int ends[2];
    if (_NSGetExecutablePath(path, &size) != 0 || pipe(ends) != 0) {
        return 1;
    }
    const char *args[] = {path, "openurl-wait", raw_url, NULL};
    posix_spawn_file_actions_t files;
    posix_spawn_file_actions_init(&files);
    posix_spawn_file_actions_adddup2(&files, ends[1], STDOUT_FILENO);
    posix_spawn_file_actions_adddup2(&files, ends[1], STDERR_FILENO);
    posix_spawn_file_actions_addclose(&files, ends[0]);
    pid_t child = 0;
    int error = posix_spawn(&child, path, &files, NULL, (char *const *)args, environ);
    posix_spawn_file_actions_destroy(&files);
    close(ends[1]);
    if (error != 0) {
        close(ends[0]);
        fprintf(stderr, "openurl: %s\n", strerror(error));
        return 1;
    }
    struct pollfd output = {.fd = ends[0], .events = POLLIN};
    int patience = OPEN_ASK_MS;
    int code = 0;
    while (poll(&output, 1, patience) > 0) {
        char buffer[4096];
        ssize_t count = read(ends[0], buffer, sizeof(buffer));
        if (count <= 0) {
            int status = 0;
            code = waitpid(child, &status, 0) == child && WIFEXITED(status) ? WEXITSTATUS(status) : 1;
            break;
        }
        fwrite(buffer, 1, (size_t)count, stderr);
        patience = OPEN_ANSWER_MS;
    }
    close(ends[0]);
    return code;
}

static int cmd_openurl(const char *raw_url) {
    if (!raw_url || raw_url[0] == '\0') {
        fprintf(stderr, "openurl requires a non-empty URL\n");
        return 64;
    }
    NSString *urlStr = [NSString stringWithUTF8String:raw_url];
    NSURL *url = urlStr ? [NSURL URLWithString:urlStr] : nil;
    if (!url || url.scheme.length == 0) {
        fprintf(stderr, "invalid URL `%s` (expected URL with scheme)\n", raw_url);
        return 64;
    }
    NSString *scheme = url.scheme.lowercaseString;
    BOOL settings = [scheme isEqualToString:@"app-prefs"]
        || [scheme isEqualToString:@"prefs"]
        || [scheme isEqualToString:@"app-settings"]
        || [scheme isEqualToString:@"settings-navigation"];
    BOOL web = [scheme isEqualToString:@"http"] || [scheme isEqualToString:@"https"];
    if (!settings && !web) {
        return open_app_link(raw_url);
    }
    NSURL *primaryUrl = settings ? canonicalize_settings_url(url) : url;
    NSURL *fallbackUrl = (settings && ![primaryUrl.absoluteString isEqualToString:url.absoluteString])
        ? ([scheme isEqualToString:@"app-settings"]
            ? [NSURL URLWithString:@"App-prefs:root=Apps"]
            : url)
        : nil;
    if (!load_fw("/System/Library/Frameworks/CoreServices.framework/CoreServices")) {
        return 2;
    }
    begin_open();
    BOOL hasFrontBoard = load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices");
    Class sysCls = hasFrontBoard ? objc_getClass("FBSSystemService") : Nil;
    id sysSvc = sysCls ? ((id(*)(Class, SEL))objc_msgSend)(sysCls, sel_registerName("sharedService")) : nil;
    NSString *bundleId = settings ? @"com.apple.Preferences" : @"com.apple.mobilesafari";
    const int maxAttempts = 3;
    const NSTimeInterval retryDelay = 1.5;
    for (int attempt = 1; attempt <= maxAttempts; ++attempt) {
        OpenResult workspace = open_url_via_workspace(primaryUrl, settings);
        if (workspace == OpenSucceeded) {
            return 0;
        }
        BOOL exited = workspace == OpenExited;
        OpenResult frontBoard = hasFrontBoard && !exited && !open_timed_out()
            ? open_url_with_frontboard(primaryUrl, bundleId)
            : OpenFailed;
        if (frontBoard == OpenSucceeded) {
            return 0;
        }
        exited = exited || frontBoard == OpenExited;
        if (!exited && open_timed_out()) {
            // Leave the app running: the caller retries, and an app that is up by then takes the URL at once.
            fprintf(stderr, "openurl: %s timed out\n", bundleId.UTF8String);
            return 1;
        }
        int runningPid = query_fbs_pid(sysSvc, bundleId);
        BOOL shouldRetryPrimary = (exited || workspace == OpenRetry || frontBoard == OpenRetry || ((settings || web) && runningPid > 0));
        if (attempt < maxAttempts && shouldRetryPrimary) {
            if (exited && runningPid > 0) {
                fprintf(stderr, "openurl: terminating running %s (pid=%d) before retry\n",
                        bundleId.UTF8String, runningPid);
                if (cmd_terminate(bundleId.UTF8String) != 0) {
                    (void)kill(runningPid, SIGKILL);
                }
                usleep(350000);
            } else {
                [NSThread sleepForTimeInterval:retryDelay];
            }
            continue;
        }
        if (fallbackUrl) {
            if (open_url_via_workspace(fallbackUrl, settings) == OpenSucceeded) {
                return 0;
            }
            if (hasFrontBoard && open_url_with_frontboard(fallbackUrl, bundleId) == OpenSucceeded) {
                return 0;
            }
        }
        if (attempt == maxAttempts || !shouldRetryPrimary) {
            break;
        }
    }
    return 1;
}

static NSData *read_file_or_stdin(const char *path_or_null) {
    if (path_or_null && path_or_null[0] != '\0') {
        NSString *p = [NSString stringWithUTF8String:path_or_null];
        return p ? [NSData dataWithContentsOfFile:p] : nil;
    }
    NSMutableData *buf = [NSMutableData data];
    unsigned char tmp[8192];
    ssize_t n = 0;
    while ((n = read(STDIN_FILENO, tmp, sizeof(tmp))) > 0) {
        [buf appendBytes:tmp length:(NSUInteger)n];
    }
    return buf;
}

#define GENERAL_PASTEBOARD @"com.apple.UIKit.pboard.general"

static int cmd_pbcopy(const char *path_or_null, const char *type) {
    NSData *raw = read_file_or_stdin(path_or_null);
    NSString *kind = [NSString stringWithUTF8String:type];
    if (!raw || !kind) {
        fprintf(stderr, "pbcopy: failed reading input bytes\n");
        return 1;
    }
    if (!load_fw("/System/Library/PrivateFrameworks/Pasteboard.framework/Pasteboard")) {
        return 2;
    }
    Class itemCls = objc_getClass("PBItem");
    Class colCls = objc_getClass("PBItemCollection");
    Class connCls = objc_getClass("PBServerConnection");
    if (!itemCls || !colCls || !connCls) {
        fprintf(stderr, "pbcopy: Pasteboard classes unavailable\n");
        return 2;
    }
    id item = ((id(*)(Class, SEL, id, id))objc_msgSend)(
        itemCls, sel_registerName("itemWithData:type:"), raw, kind);
    NSArray *items = item ? @[item] : @[];
    id col = ((id(*)(id, SEL, id))objc_msgSend)([colCls alloc], sel_registerName("initWithItems:"), items);
    if (!col) {
        return 1;
    }
    ((void(*)(id, SEL, id))objc_msgSend)(col, sel_registerName("setName:"), GENERAL_PASTEBOARD);
    ((void(*)(id, SEL, BOOL))objc_msgSend)(col, sel_registerName("setPersistent:"), YES);
    id conn = ((id(*)(Class, SEL))objc_msgSend)(connCls, sel_registerName("defaultConnection"));
    id endpoint = ((id(*)(id, SEL))objc_msgSend)(col, sel_registerName("dataConsumersEndpoint"));
    NSError *err = nil;
    id saveResp = ((id(*)(id, SEL, id, id, NSError *__autoreleasing *))objc_msgSend)(
        conn, sel_registerName("savePasteboard:dataProviderEndpoint:error:"), col, endpoint, &err);
    ((void(*)(id, SEL))objc_msgSend)(col, sel_registerName("shutdown"));
    if (!saveResp || err != nil) {
        fprintf(stderr, "pbcopy savePasteboard failed: %s\n",
                err ? [[err description] UTF8String] : "nil response");
        return 1;
    }
    return 0;
}

static id general_pasteboard(id conn) {
    NSError *err = nil;
    return ((id(*)(id, SEL, id, BOOL, id, id, NSError *__autoreleasing *))objc_msgSend)(
        conn,
        sel_registerName("pasteboardWithName:createIfNeeded:authenticationBlock:dataOwnerBlock:error:"),
        GENERAL_PASTEBOARD,
        NO,
        nil,
        nil,
        &err);
}

static id first_item(id pasteboard) {
    NSArray *items = pasteboard ? ((id(*)(id, SEL))objc_msgSend)(pasteboard, sel_registerName("items")) : nil;
    return items.firstObject;
}

static NSData *first_item_data(id conn, id pasteboard, NSString *type) {
    NSUUID *uuid = ((id(*)(id, SEL))objc_msgSend)(pasteboard, sel_registerName("UUID"));
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block NSData *outData = nil;
    SEL reqSel = sel_registerName(
        "requestItemFromPasteboardWithName:UUID:authenticationMessage:itemIndex:typeIdentifier:dataOwner:loadContext:completionBlock:");
    void (^cb)(id, id, id, id) = ^(id dataObj, id urlWrap, id respMeta, id cbErr) {
        (void)respMeta;
        if ([dataObj isKindOfClass:[NSData class]]) {
            outData = (NSData *)dataObj;
        } else if (urlWrap && [urlWrap respondsToSelector:sel_registerName("url")]) {
            NSURL *u = ((id(*)(id, SEL))objc_msgSend)(urlWrap, sel_registerName("url"));
            if (u) {
                outData = [NSData dataWithContentsOfURL:u];
            }
        }
        if (cbErr) {
            fprintf(stderr, "pbpaste requestItem error: %s\n", [[cbErr description] UTF8String]);
        }
        dispatch_semaphore_signal(sem);
    };
    ((void(*)(id, SEL, id, id, id, NSUInteger, id, NSInteger, id, id))objc_msgSend)(
        conn, reqSel, GENERAL_PASTEBOARD, uuid, nil, 0, type, 0, nil, cb);
    dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC));
    return outData;
}

static id pasteboard_connection(void) {
    if (!load_fw("/System/Library/PrivateFrameworks/Pasteboard.framework/Pasteboard")) {
        return nil;
    }
    Class connCls = objc_getClass("PBServerConnection");
    return connCls ? ((id(*)(Class, SEL))objc_msgSend)(connCls, sel_registerName("defaultConnection")) : nil;
}

static int cmd_pbpaste(void) {
    id conn = pasteboard_connection();
    if (!conn) {
        return 2;
    }
    id pasteboard = general_pasteboard(conn);
    id first = first_item(pasteboard);
    if (!first) {
        return 0;
    }
    NSArray *types = ((id(*)(id, SEL))objc_msgSend)(first, sel_registerName("availableTypes"));
    NSString *chosen = nil;
    for (NSString *cand in @[@"public.utf8-plain-text", @"public.plain-text", @"public.text"]) {
        if ([types containsObject:cand]) {
            chosen = cand;
            break;
        }
    }
    if (!chosen && types.count > 0) {
        chosen = types.firstObject;
    }
    if (!chosen) {
        return 0;
    }
    NSData *outData = first_item_data(conn, pasteboard, chosen);
    if (outData && outData.length > 0) {
        fwrite(outData.bytes, 1, outData.length, stdout);
        fflush(stdout);
    }
    return 0;
}

// Writes the first of the given types that the pasteboard has into `path` and prints that type. Prints nothing when the
// pasteboard is empty.
static int cmd_pb_read(const char *path, int count, const char *types[]) {
    id conn = pasteboard_connection();
    if (!conn) {
        return 2;
    }
    id pasteboard = general_pasteboard(conn);
    id first = first_item(pasteboard);
    if (!first) {
        return 0;
    }
    NSArray *held = ((id(*)(id, SEL))objc_msgSend)(first, sel_registerName("availableTypes"));
    for (int i = 0; i < count; ++i) {
        NSString *type = [NSString stringWithUTF8String:types[i]];
        if (!type || ![held containsObject:type]) {
            continue;
        }
        NSData *data = first_item_data(conn, pasteboard, type);
        NSString *file = [NSString stringWithUTF8String:path];
        // Not atomically: the file belongs to the computer's user, and a new one might not.
        if (!data || !file || ![data writeToFile:file atomically:NO]) {
            fprintf(stderr, "cannot read %s from the clipboard\n", types[i]);
            return 1;
        }
        printf("%s\n", types[i]);
        fflush(stdout);
        return 0;
    }
    fprintf(stderr, "the clipboard has neither text nor a picture, only %s\n",
            [[held componentsJoinedByString:@", "] UTF8String]);
    return 1;
}

static int cmd_ui_appearance(const char *arg_or_null) {
    if (!load_fw("/System/Library/PrivateFrameworks/UIKitServices.framework/UIKitServices")) {
        return 2;
    }
    Class cls = objc_getClass("UISUserInterfaceStyleMode");
    if (!cls) {
        return 2;
    }
    id mode = ((id(*)(id, SEL, id))objc_msgSend)([cls alloc], sel_registerName("initWithDelegate:"), nil);
    if (!mode) {
        return 1;
    }
    if (!arg_or_null || strcmp(arg_or_null, "get") == 0) {
        long val = ((long(*)(id, SEL))objc_msgSend)(mode, sel_registerName("modeValue"));
        printf("%s\n", val == 2 ? "dark" : "light");
        fflush(stdout);
        return 0;
    }
    long target = 0;
    if (strcmp(arg_or_null, "light") == 0) {
        target = 1;
    } else if (strcmp(arg_or_null, "dark") == 0) {
        target = 2;
    } else {
        fprintf(stderr, "ui-appearance: expected get|light|dark, got `%s`\n", arg_or_null);
        return 64;
    }
    ((void(*)(id, SEL, long))objc_msgSend)(mode, sel_registerName("setModeValue:"), target);
    return 0;
}

typedef struct {
    const char *token;
    const char *category;
} ContentSizeEntry;

static const ContentSizeEntry kContentSizes[] = {
    {"extra-small", "UICTContentSizeCategoryXS"},
    {"small", "UICTContentSizeCategoryS"},
    {"medium", "UICTContentSizeCategoryM"},
    {"large", "UICTContentSizeCategoryL"},
    {"extra-large", "UICTContentSizeCategoryXL"},
    {"extra-extra-large", "UICTContentSizeCategoryXXL"},
    {"extra-extra-extra-large", "UICTContentSizeCategoryXXXL"},
    {"accessibility-medium", "UICTContentSizeCategoryAccessibilityM"},
    {"accessibility-large", "UICTContentSizeCategoryAccessibilityL"},
    {"accessibility-extra-large", "UICTContentSizeCategoryAccessibilityXL"},
    {"accessibility-extra-extra-large", "UICTContentSizeCategoryAccessibilityXXL"},
    {"accessibility-extra-extra-extra-large", "UICTContentSizeCategoryAccessibilityXXXL"},
};
#define CONTENT_SIZE_COUNT ((int)(sizeof(kContentSizes) / sizeof(kContentSizes[0])))

static BOOL load_libaccessibility(void) {
    return load_fw("/usr/lib/libAccessibility.dylib");
}

static int content_size_index_of_category(CFStringRef cat) {
    if (!cat) {
        return -1;
    }
    for (int i = 0; i < CONTENT_SIZE_COUNT; ++i) {
        NSString *name = [NSString stringWithUTF8String:kContentSizes[i].category];
        if ([(__bridge NSString *)cat isEqualToString:name]) {
            return i;
        }
    }
    return -1;
}

static int content_size_target_index(const char *arg, int current) {
    if (strcmp(arg, "increment") == 0) {
        return current < 0 ? -1 : (current + 1 < CONTENT_SIZE_COUNT ? current + 1 : current);
    }
    if (strcmp(arg, "decrement") == 0) {
        return current < 0 ? -1 : (current > 0 ? current - 1 : current);
    }
    for (int i = 0; i < CONTENT_SIZE_COUNT; ++i) {
        if (strcmp(arg, kContentSizes[i].token) == 0) {
            return i;
        }
    }
    return -2;
}

static int cmd_ui_content_size(const char *arg_or_null) {
    typedef CFStringRef (*CopyFn)(void);
    typedef void (*SetFn)(CFStringRef);
    if (!load_libaccessibility()) {
        fprintf(stderr, "ui-content-size: libAccessibility is unavailable\n");
        return 2;
    }
    CopyFn copyFn = (CopyFn)dlsym(RTLD_DEFAULT, "_AXSCopyPreferredContentSizeCategoryName");
    SetFn setFn = (SetFn)dlsym(RTLD_DEFAULT, "_AXSSetPreferredContentSizeCategoryName");
    if (!copyFn || !setFn) {
        fprintf(stderr, "ui-content-size: content size SPI is unavailable\n");
        return 2;
    }
    CFStringRef cur = copyFn();
    // Nothing is stored until somebody chooses a size, and iOS uses its standard size until then.
    int curIdx = content_size_index_of_category(cur ? cur : CFSTR("UICTContentSizeCategoryL"));
    if (!arg_or_null || strcmp(arg_or_null, "get") == 0) {
        printf("%s\n", curIdx >= 0 ? kContentSizes[curIdx].token : "unknown");
        fflush(stdout);
        if (cur) CFRelease(cur);
        return 0;
    }
    if (cur) CFRelease(cur);
    int target = content_size_target_index(arg_or_null, curIdx);
    if (target == -2) {
        fprintf(stderr, "ui-content-size: invalid content size `%s`\n", arg_or_null);
        return 64;
    }
    if (target < 0) {
        fprintf(stderr, "ui-content-size: current content size is unknown; cannot step\n");
        return 1;
    }
    setFn((__bridge CFStringRef)[NSString stringWithUTF8String:kContentSizes[target].category]);
    CFNotificationCenterPostNotification(
        CFNotificationCenterGetDarwinNotifyCenter(),
        CFSTR("ApplePreferredContentSizeCategoryChangedNotification"),
        NULL, NULL, true);
    return 0;
}

static int cmd_ui_increase_contrast(const char *arg_or_null) {
    typedef Boolean (*GetFn)(void);
    typedef void (*SetFn)(Boolean);
    if (!load_libaccessibility()) {
        fprintf(stderr, "ui-increase-contrast: libAccessibility is unavailable\n");
        return 2;
    }
    GetFn getFn = (GetFn)dlsym(RTLD_DEFAULT, "_AXDarkenSystemColors");
    SetFn setFn = (SetFn)dlsym(RTLD_DEFAULT, "_AXSSetDarkenSystemColors");
    if (!getFn || !setFn) {
        fprintf(stderr, "ui-increase-contrast: darken-system-colors SPI is unavailable\n");
        return 2;
    }
    if (!arg_or_null || strcmp(arg_or_null, "get") == 0) {
        printf("%s\n", getFn() ? "enabled" : "disabled");
        fflush(stdout);
        return 0;
    }
    if (strcmp(arg_or_null, "enabled") == 0) {
        setFn(1);
    } else if (strcmp(arg_or_null, "disabled") == 0) {
        setFn(0);
    } else {
        fprintf(stderr, "ui-increase-contrast: expected get|enabled|disabled, got `%s`\n", arg_or_null);
        return 64;
    }
    return 0;
}

static int cmd_ui_keyboard(const char *arg) {
    BOOL get = strcmp(arg, "get") == 0;
    BOOL hide = strcmp(arg, "hide") == 0;
    BOOL toggle = strcmp(arg, "toggle") == 0;
    if (!get && !hide && !toggle && strcmp(arg, "show") != 0) {
        fprintf(stderr, "ui-keyboard: expected get|show|hide|toggle\n");
        return 64;
    }
    if (!load_fw("/System/Library/PrivateFrameworks/GraphicsServices.framework/GraphicsServices")) {
        return 2;
    }
    typedef Boolean (*GetBoolFn)(void);
    typedef uint8_t (*GetByteFn)(void);
    typedef void (*SetFullFn)(Boolean, uint8_t, uint8_t);
    typedef void (*SetCompatFn)(Boolean, uint8_t);
    GetBoolFn isAttached = (GetBoolFn)dlsym(RTLD_DEFAULT, "GSEventIsHardwareKeyboardAttached");
    GetByteFn getCountry = (GetByteFn)dlsym(RTLD_DEFAULT, "GSEventGetHardwareKeyboardCountry");
    GetByteFn getType = (GetByteFn)dlsym(RTLD_DEFAULT, "GSEventGetHardwareKeyboardType");
    SetFullFn setFull = (SetFullFn)dlsym(
        RTLD_DEFAULT, "GSEventSetHardwareKeyboardAttachedWithCountryCodeAndType");
    SetCompatFn setCompat = (SetCompatFn)dlsym(RTLD_DEFAULT, "GSEventSetHardwareKeyboardAttached");
    if (!isAttached || (!setFull && !setCompat)) {
        fprintf(stderr, "ui-keyboard: GraphicsServices keyboard SPI is unavailable\n");
        return 2;
    }
    Boolean attached = isAttached();
    if (!get) {
        attached = toggle ? !attached : hide;
        uint8_t country = getCountry ? getCountry() : 0;
        uint8_t kbType = getType ? getType() : 0;
        if (!attached) {
            for (NSString *domain in @[@"com.apple.Preferences", @"com.apple.keyboard.preferences"]) {
                CFStringRef app = (__bridge CFStringRef)domain;
                CFPreferencesSetAppValue(CFSTR("AutomaticMinimizationEnabled"), kCFBooleanFalse, app);
                if (!CFPreferencesAppSynchronize(app)) {
                    fprintf(stderr, "ui-keyboard: could not synchronize %s\n", domain.UTF8String);
                    return 1;
                }
            }
        }
        if (setFull) {
            setFull(attached, country, kbType);
        } else {
            setCompat(attached, country);
        }
    }
    puts(attached ? "hidden" : "shown");
    fflush(stdout);
    return 0;
}

static int post_notification(const char *name) {
    uint32_t rc = notify_post(name);
    if (rc != NOTIFY_STATUS_OK) {
        fprintf(stderr, "notify_post %s failed: %u\n", name, rc);
        return 1;
    }
    return 0;
}

static NSString *current_locale(void) {
    id value = CFBridgingRelease(CFPreferencesCopyAppValue(CFSTR("AppleLocale"), kCFPreferencesAnyApplication));
    if (![value isKindOfClass:[NSString class]] || ![value length]) {
        id languages = CFBridgingRelease(
            CFPreferencesCopyAppValue(CFSTR("AppleLanguages"), kCFPreferencesAnyApplication));
        value = [languages isKindOfClass:[NSArray class]] ? [languages firstObject] : nil;
    }
    if (![value isKindOfClass:[NSString class]] || ![value length]) {
        return nil;
    }
    NSString *locale = [value stringByReplacingOccurrencesOfString:@"-" withString:@"_"];
    return [NSLocale canonicalLocaleIdentifierFromString:locale];
}

static int cmd_ui_locale(const char *arg) {
    if (strcmp(arg, "get") == 0) {
        NSString *locale = current_locale();
        if (!locale.length) {
            fprintf(stderr, "ui-locale: no locale or preferred language is configured\n");
            return 1;
        }
        puts(locale.UTF8String);
        fflush(stdout);
        return 0;
    }
    const size_t maxLocaleLength = 32;
    const char *allowed = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    size_t len = strlen(arg);
    if (len < 2 || len > maxLocaleLength || strspn(arg, allowed) != len) {
        fprintf(stderr, "ui-locale: expected a locale identifier of 2 to 32 letters, digits, '_' or '-'\n");
        return 64;
    }
    NSString *input = [NSString stringWithUTF8String:arg];
    NSString *localeVal = [input stringByReplacingOccurrencesOfString:@"-" withString:@"_"];
    NSString *langTag = [input stringByReplacingOccurrencesOfString:@"_" withString:@"-"];
    NSArray *languages = [langTag isEqualToString:@"en-US"] ? @[langTag] : @[langTag, @"en-US"];
    CFPreferencesSetValue(CFSTR("AppleLocale"), (__bridge CFStringRef)localeVal, kCFPreferencesAnyApplication,
                          kCFPreferencesCurrentUser, kCFPreferencesAnyHost);
    CFPreferencesSetValue(CFSTR("AppleLanguages"), (__bridge CFArrayRef)languages, kCFPreferencesAnyApplication,
                          kCFPreferencesCurrentUser, kCFPreferencesAnyHost);
    if (!CFPreferencesAppSynchronize(kCFPreferencesAnyApplication)) {
        fprintf(stderr, "ui-locale: could not synchronize global preferences\n");
        return 1;
    }
    // Avoid com.apple.language.changed, which forces SpringBoard, lsd, and locationd to kill-restart mid-session.
    int failed = post_notification("AppleLanguagePreferencesChangedNotification");
    failed |= post_notification("CFLocaleCurrentLocaleDidChangeNotification");
    if (failed) {
        return 1;
    }
    puts(localeVal.UTF8String);
    fflush(stdout);
    return 0;
}

static int cmd_ui_memory_warning(void) {
    const char *path = getenv("SIMULATOR_MEMORY_WARNINGS");
    if (!path || path[0] == '\0') {
        fprintf(stderr, "ui-memory-warning: SIMULATOR_MEMORY_WARNINGS is unset\n");
        return 2;
    }
    struct stat st;
    if (stat(path, &st) != 0) {
        perror("ui-memory-warning: stat");
        return 1;
    }
    if (!S_ISREG(st.st_mode)) {
        fprintf(stderr, "ui-memory-warning: expected a regular file\n");
        return 1;
    }
    // libdispatch watches this simulator file for EVFILT_VNODE / NOTE_ATTRIB.
    // One change is one warning.
    if (utimes(path, NULL) != 0) {
        perror("ui-memory-warning: updating file attributes");
        return 1;
    }
    return 0;
}

static void print_json_string(const char *s) {
    putchar('"');
    for (const unsigned char *p = (const unsigned char *)s; *p; ++p) {
        if (*p == '"' || *p == '\\') {
            printf("\\%c", *p);
        } else if (*p < 0x20) {
            printf("\\u%04x", *p);
        } else {
            putchar(*p);
        }
    }
    putchar('"');
}

static CFStringRef copy_frontmost_via_display_layout(void) {
    if (!load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices")) {
        return NULL;
    }
    Class cfgCls = objc_getClass("FBSDisplayLayoutMonitorConfiguration");
    Class monCls = objc_getClass("FBSDisplayLayoutMonitor");
    SEL cfgSel = sel_registerName("configurationForDefaultMainDisplayMonitor");
    SEL monSel = sel_registerName("monitorWithConfiguration:");
    SEL setHandlerSel = sel_registerName("setTransitionHandler:");
    SEL curLayoutSel = sel_registerName("currentLayout");
    SEL invSel = sel_registerName("invalidate");
    if (!cfgCls || !monCls ||
        ![cfgCls respondsToSelector:cfgSel] ||
        ![monCls respondsToSelector:monSel]) {
        return NULL;
    }
    id cfg = ((id(*)(Class, SEL))objc_msgSend)(cfgCls, cfgSel);
    if (!cfg) {
        return NULL;
    }

    __block id capturedLayout = nil;
    NSLock *lock = [[NSLock alloc] init];
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    if ([cfg respondsToSelector:setHandlerSel]) {
        void (^handler)(id, id, id) = ^(id monitorObj, id layoutObj, id ctxObj) {
            (void)monitorObj;
            (void)ctxObj;
            if (layoutObj) {
                [lock lock];
                if (!capturedLayout) {
                    capturedLayout = layoutObj;
                }
                [lock unlock];
                dispatch_semaphore_signal(sem);
            }
        };
        ((void(*)(id, SEL, id))objc_msgSend)(cfg, setHandlerSel, handler);
    }

    id monitor = ((id(*)(Class, SEL, id))objc_msgSend)(monCls, monSel, cfg);
    if (!monitor) {
        return NULL;
    }

    id layout = [monitor respondsToSelector:curLayoutSel]
        ? ((id(*)(id, SEL))objc_msgSend)(monitor, curLayoutSel)
        : nil;
    if (!layout) {
        (void)dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 500 * NSEC_PER_MSEC));
        [lock lock];
        layout = capturedLayout;
        [lock unlock];
        if (!layout && [monitor respondsToSelector:curLayoutSel]) {
            layout = ((id(*)(id, SEL))objc_msgSend)(monitor, curLayoutSel);
        }
    }

    NSString *best = nil;
    if (layout) {
        SEL elemsSel = sel_registerName("elements");
        SEL isAppSel = sel_registerName("isUIApplicationElement");
        SEL bidSel = sel_registerName("bundleIdentifier");
        SEL levelSel = sel_registerName("level");
        NSArray *elems = [layout respondsToSelector:elemsSel]
            ? ((id(*)(id, SEL))objc_msgSend)(layout, elemsSel)
            : nil;
        long bestLevel = LONG_MIN;
        for (id el in elems) {
            if (![el respondsToSelector:isAppSel] ||
                !((BOOL(*)(id, SEL))objc_msgSend)(el, isAppSel)) {
                continue;
            }
            NSString *elBid = [el respondsToSelector:bidSel]
                ? ((id(*)(id, SEL))objc_msgSend)(el, bidSel)
                : nil;
            if (!elBid || elBid.length == 0 ||
                [elBid isEqualToString:@"com.apple.springboard"]) {
                continue;
            }
            long lvl = [el respondsToSelector:levelSel]
                ? ((long(*)(id, SEL))objc_msgSend)(el, levelSel)
                : 0;
            if (!best || lvl >= bestLevel) {
                bestLevel = lvl;
                best = elBid;
            }
        }
    }

    if ([monitor respondsToSelector:invSel]) {
        ((void(*)(id, SEL))objc_msgSend)(monitor, invSel);
    }
    return best ? (__bridge_retained CFStringRef)best : NULL;
}

static int cmd_frontmost(void) {
    typedef CFStringRef (*FrontFn)(void);
    typedef Boolean (*PidFn)(CFStringRef, int *);
    typedef mach_port_t (*PortFn)(void);
    if (!load_fw("/System/Library/PrivateFrameworks/SpringBoardServices.framework/SpringBoardServices")) {
        fprintf(stderr, "frontmost: SpringBoardServices is unavailable\n");
        return 2;
    }
    FrontFn frontFn = (FrontFn)dlsym(RTLD_DEFAULT, "SBSCopyFrontmostApplicationDisplayIdentifier");
    PidFn pidFn = (PidFn)dlsym(RTLD_DEFAULT, "SBSProcessIDForDisplayIdentifier");
    PortFn portFn = (PortFn)dlsym(RTLD_DEFAULT, "SBSSpringBoardServerPort");
    if (!frontFn) {
        fprintf(stderr, "frontmost: SBSCopyFrontmostApplicationDisplayIdentifier is unavailable\n");
        return 2;
    }
    if (portFn && portFn() == MACH_PORT_NULL) {
        fprintf(stderr, "frontmost: SpringBoard IPC port is unreachable\n");
        return 1;
    }
    CFStringRef front = copy_frontmost_via_display_layout();
    if (!front) {
        front = frontFn();
    }
    if (!front || CFStringGetLength(front) == 0) {
        if (front) CFRelease(front);
        printf("{\"bundleId\":null}\n");
        fflush(stdout);
        return 0;
    }
    const char *bid = [(__bridge NSString *)front UTF8String];
    int pid = 0;
    BOOL havePid = pidFn && pidFn(front, &pid) && pid > 0;
    if (!havePid) {
        Class sysCls = objc_getClass("FBSSystemService");
        SEL shSel = sel_registerName("sharedService");
        SEL pidSel = sel_registerName("pidForApplication:");
        if (sysCls && [sysCls respondsToSelector:shSel]) {
            id svc = ((id(*)(Class, SEL))objc_msgSend)(sysCls, shSel);
            if (svc && [svc respondsToSelector:pidSel]) {
                int p2 = ((int(*)(id, SEL, id))objc_msgSend)(svc, pidSel, (__bridge NSString *)front);
                if (p2 > 0) {
                    pid = p2;
                    havePid = YES;
                }
            }
        }
    }
    printf("{\"bundleId\":");
    print_json_string(bid ? bid : "");
    if (havePid) {
        printf(",\"pid\":%d", pid);
    }
    printf("}\n");
    fflush(stdout);
    CFRelease(front);
    return 0;
}

static int cmd_shake(void) {
    uint32_t rc = notify_post("com.apple.UIKit.SimulatorShake");
    if (rc != 0) {
        fprintf(stderr, "notify_post SimulatorShake failed: %u\n", rc);
        return 1;
    }
    return 0;
}

static int cmd_rotate(const char *orient) {
    uint64_t code = 0;
    if (strcmp(orient, "portrait") == 0) {
        code = 1;
    } else if (strcmp(orient, "portrait-upside-down") == 0) {
        code = 2;
    } else if (strcmp(orient, "landscape-left") == 0) {
        code = 3;
    } else if (strcmp(orient, "landscape-right") == 0) {
        code = 4;
    } else {
        fprintf(stderr, "rotate: invalid orientation `%s`\n", orient);
        return 64;
    }
    if (load_fw("/System/Library/PrivateFrameworks/SpringBoardServices.framework/SpringBoardServices")) {
        Class sbsCls = objc_getClass("SBSTestAutomationService");
        SEL unlockSel = sel_registerName("setOrientationLockEnabled:");
        if (sbsCls && [sbsCls instancesRespondToSelector:unlockSel]) {
            id svc = [[sbsCls alloc] init];
            if (svc) {
                ((void(*)(id, SEL, BOOL))objc_msgSend)(svc, unlockSel, NO);
            }
        }
    }
    void *bbs = dlopen(
        "/System/Library/PrivateFrameworks/BackBoardServices.framework/BackBoardServices",
        RTLD_NOW | RTLD_LOCAL);
    if (bbs) {
        void (*unlock_fn)(void) =
            (void (*)(void))dlsym(bbs, "BKSHIDServicesUnlockOrientation");
        if (unlock_fn) {
            unlock_fn();
        }
        void (*set_orient_fn)(uint8_t) =
            (void (*)(uint8_t))dlsym(bbs, "BKSHIDServicesSetDeviceOrientationForAutomation");
        if (set_orient_fn) {
            long initial = 0;
            id observer = nil;
            SEL activeSel = sel_registerName("activeInterfaceOrientation");
            SEL setHandlerSel = sel_registerName("setHandler:");
            SEL orientSel = sel_registerName("orientation");
            SEL durSel = sel_registerName("duration");
            SEL invSel = sel_registerName("invalidate");
            dispatch_semaphore_t sem = NULL;
            __block double animDuration = 0.0;
            __block BOOL sent = NO;
            if (load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices")) {
                Class obsCls = objc_getClass("FBSOrientationObserver");
                if (obsCls && [obsCls instancesRespondToSelector:activeSel]) {
                    observer = [[obsCls alloc] init];
                    if (observer) {
                        initial = ((long(*)(id, SEL))objc_msgSend)(observer, activeSel);
                        if ([observer respondsToSelector:setHandlerSel]) {
                            sem = dispatch_semaphore_create(0);
                            dispatch_semaphore_t targetSem = sem;
                            void (^handler)(id) = ^(id update) {
                                if (!update || sent) {
                                    return;
                                }
                                long o = [update respondsToSelector:orientSel]
                                    ? ((long(*)(id, SEL))objc_msgSend)(update, orientSel)
                                    : 0;
                                if (o == (long)code) {
                                    sent = YES;
                                    animDuration = [update respondsToSelector:durSel]
                                        ? ((double(*)(id, SEL))objc_msgSend)(update, durSel)
                                        : 0.0;
                                    dispatch_semaphore_signal(targetSem);
                                }
                            };
                            ((void(*)(id, SEL, id))objc_msgSend)(observer, setHandlerSel, handler);
                        }
                    }
                }
            }
            set_orient_fn((uint8_t)code);
            if (observer) {
                if (initial == (long)code) {
                    usleep(100000);
                } else if (sem != NULL) {
                    long waited = dispatch_semaphore_wait(
                        sem, dispatch_time(DISPATCH_TIME_NOW, 2500 * NSEC_PER_MSEC));
                    if (waited == 0) {
                        double settle = (animDuration > 0.0) ? (animDuration + 0.45) : 0.25;
                        if (settle > 1.5) {
                            settle = 1.5;
                        }
                        usleep((useconds_t)(settle * 1000000.0));
                    }
                }
                if ([observer respondsToSelector:setHandlerSel]) {
                    ((void(*)(id, SEL, id))objc_msgSend)(observer, setHandlerSel, nil);
                }
                if ([observer respondsToSelector:invSel]) {
                    ((void(*)(id, SEL))objc_msgSend)(observer, invSel);
                }
            }
            return 0;
        }
    }
    const char *keys[3] = {
        "com.apple.backboardd.rawOrientation",
        "com.apple.backboardd.orientation",
        "com.apple.backboardd.unambiguousOrientation",
    };
    for (int i = 0; i < 3; ++i) {
        int tok = 0;
        if (notify_register_check(keys[i], &tok) == 0) {
            notify_set_state(tok, code);
            notify_cancel(tok);
        }
        notify_post(keys[i]);
    }
    return 0;
}

static int publish_status_bar_data(id pub, id domainData) {
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    SEL setSel = sel_registerName("setData:completion:");
    if (![pub respondsToSelector:setSel]) {
        return 2;
    }
    void (^done)(void) = ^{
        dispatch_semaphore_signal(sem);
    };
    ((void(*)(id, SEL, id, id))objc_msgSend)(pub, setSel, domainData, done);
    long w = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC));
    return w == 0 ? 0 : 1;
}

static int cmd_status_bar_clear(void) {
    if (!load_fw("/System/Library/PrivateFrameworks/SystemStatus.framework/SystemStatus")) {
        return 2;
    }
    Class pubCls = objc_getClass("STStatusBarOverridesStatusDomainPublisher");
    if (!pubCls) {
        return 2;
    }
    id emptyData = ((id(*)(Class, SEL))objc_msgSend)(pubCls, sel_registerName("emptyData"));
    id pub = [[pubCls alloc] init];
    return publish_status_bar_data(pub, emptyData);
}

static NSInteger parse_wifi_status(const char *s) {
    if (strcmp(s, "searching") == 0) return 4;
    if (strcmp(s, "failed") == 0) return 1;
    return 5; /* active */
}

static NSInteger parse_cell_status(const char *s) {
    if (strcmp(s, "notSupported") == 0) return 0;
    if (strcmp(s, "searching") == 0) return 4;
    if (strcmp(s, "failed") == 0) return 1;
    return 5; /* active */
}

static NSInteger parse_data_net(const char *s) {
    if (strcasecmp(s, "hide") == 0 || strcasecmp(s, "none") == 0) return 0;
    if (strcasecmp(s, "1x") == 0) return 1;
    if (strcasecmp(s, "gprs") == 0) return 2;
    if (strcasecmp(s, "edge") == 0) return 3;
    if (strcasecmp(s, "3g") == 0 || strcasecmp(s, "umts") == 0) return 4;
    if (strcasecmp(s, "4g") == 0) return 5;
    if (strcasecmp(s, "lte") == 0) return 6;
    if (strcasecmp(s, "5ge") == 0) return 7;
    if (strcasecmp(s, "lte-a") == 0) return 8;
    if (strcasecmp(s, "lte+") == 0) return 9;
    if (strcasecmp(s, "5g") == 0) return 10;
    if (strcasecmp(s, "5g+") == 0) return 11;
    if (strcasecmp(s, "5g-uwb") == 0) return 12;
    if (strcasecmp(s, "5g-uc") == 0) return 13;
    if (strcasecmp(s, "satellite") == 0) return 14;
    if (strcasecmp(s, "5ga") == 0) return 15;
    return 6; /* LTE */
}

static NSInteger parse_battery_state(const char *s) {
    if (strcmp(s, "charging") == 0) return 1;
    if (strcmp(s, "charged") == 0) return 2;
    return 0; /* discharging */
}

static int cmd_status_bar_override(int argc, const char *argv[], int start_idx) {
    if (!load_fw("/System/Library/PrivateFrameworks/SystemStatus.framework/SystemStatus")) {
        return 2;
    }
    Class pubCls = objc_getClass("STStatusBarOverridesStatusDomainPublisher");
    Class mutCls = objc_getClass("STMutableStatusBarData");
    Class dataCls = objc_getClass("STStatusBarOverridesStatusDomainData");
    Class strEntryCls = objc_getClass("STStatusBarDataStringEntry");
    Class wifiEntryCls = objc_getClass("STStatusBarDataWifiEntry");
    Class cellEntryCls = objc_getClass("STStatusBarDataCellularEntry");
    Class batEntryCls = objc_getClass("STStatusBarDataBatteryEntry");
    if (!pubCls || !mutCls || !dataCls) {
        return 2;
    }
    id sb = [[mutCls alloc] init];
    NSString *timeStr = nil;
    NSString *opName = nil;
    BOOL setWifi = NO;
    NSInteger wifiStatus = 5;
    NSInteger wifiBars = 3;
    BOOL setCell = NO;
    BOOL suppressWifiForCell = NO;
    NSInteger cellStatus = 5;
    NSInteger cellBars = 4;
    NSInteger dataNet = 6; /* LTE */
    BOOL setBattery = NO;
    NSInteger batState = 0;
    NSInteger batLevel = 100;

    for (int i = start_idx; i + 1 < argc; i += 2) {
        const char *k = argv[i];
        const char *v = argv[i + 1];
        if (strcmp(k, "--time") == 0) {
            timeStr = [NSString stringWithUTF8String:v];
        } else if (strcmp(k, "--operatorName") == 0) {
            opName = [NSString stringWithUTF8String:v];
            setCell = YES;
        } else if (strcmp(k, "--wifiMode") == 0) {
            wifiStatus = parse_wifi_status(v);
            setWifi = YES;
        } else if (strcmp(k, "--wifiBars") == 0) {
            wifiBars = strtol(v, NULL, 10);
            setWifi = YES;
        } else if (strcmp(k, "--cellularMode") == 0) {
            cellStatus = parse_cell_status(v);
            setCell = YES;
        } else if (strcmp(k, "--cellularBars") == 0) {
            cellBars = strtol(v, NULL, 10);
            setCell = YES;
        } else if (strcmp(k, "--dataNetwork") == 0) {
            if (strcasecmp(v, "wifi") == 0) {
                setWifi = YES;
            } else {
                dataNet = parse_data_net(v);
                setCell = YES;
                if (dataNet != 0) {
                    suppressWifiForCell = YES;
                }
            }
        } else if (strcmp(k, "--batteryState") == 0) {
            batState = parse_battery_state(v);
            setBattery = YES;
        } else if (strcmp(k, "--batteryLevel") == 0) {
            batLevel = strtol(v, NULL, 10);
            setBattery = YES;
        }
    }

    if (timeStr && strEntryCls) {
        id e = ((id(*)(Class, SEL, id))objc_msgSend)(
            strEntryCls, sel_registerName("entryWithStringValue:"), timeStr);
        ((void(*)(id, SEL, id))objc_msgSend)(sb, sel_registerName("setTimeEntry:"), e);
        SEL shortSel = sel_registerName("setShortTimeEntry:");
        if ([sb respondsToSelector:shortSel]) {
            ((void(*)(id, SEL, id))objc_msgSend)(sb, shortSel, e);
        }
    }
    if (setWifi && wifiEntryCls) {
        id e = ((id(*)(Class, SEL, NSInteger, NSInteger, BOOL, NSInteger, NSInteger, NSInteger))objc_msgSend)(
            wifiEntryCls,
            sel_registerName("entryWithType:status:lowDataMode:rawValue:displayValue:displayRawValue:"),
            0, wifiStatus, NO, wifiBars, wifiBars, wifiBars);
        ((void(*)(id, SEL, id))objc_msgSend)(sb, sel_registerName("setWifiEntry:"), e);
    } else if (suppressWifiForCell && wifiEntryCls) {
        SEL disSel = sel_registerName("disabledEntry");
        if ([wifiEntryCls respondsToSelector:disSel]) {
            id e = ((id(*)(Class, SEL))objc_msgSend)(wifiEntryCls, disSel);
            ((void(*)(id, SEL, id))objc_msgSend)(sb, sel_registerName("setWifiEntry:"), e);
        }
    }
    if (setCell && cellEntryCls) {
        NSString *badge = opName ?: @"";
        id e = ((id(*)(Class, SEL, NSInteger, id, id, id, BOOL, BOOL, BOOL, BOOL, BOOL, NSInteger, BOOL, NSInteger, NSInteger, NSInteger))objc_msgSend)(
            cellEntryCls,
            sel_registerName("entryWithType:stringValue:crossfadeStringValue:badgeStringValue:wifiCalling:callForwarding:showsSOSWhenDisabled:sosAvailable:isBootstrapCellular:status:lowDataMode:rawValue:displayValue:displayRawValue:"),
            dataNet, badge, badge, badge, NO, NO, NO, NO, NO, cellStatus, NO, cellBars, cellBars, cellBars);
        ((void(*)(id, SEL, id))objc_msgSend)(sb, sel_registerName("setCellularEntry:"), e);
    }
    if (setBattery && batEntryCls) {
        NSString *detail = [NSString stringWithFormat:@"%ld%%", (long)batLevel];
        id e = ((id(*)(Class, SEL, NSInteger, NSInteger, BOOL, BOOL, id))objc_msgSend)(
            batEntryCls,
            sel_registerName("entryWithCapacity:state:saverMode:prominentlyShowsDetailString:detailString:"),
            batLevel, batState, NO, NO, detail);
        ((void(*)(id, SEL, id))objc_msgSend)(sb, sel_registerName("setMainBatteryEntry:"), e);
    }

    id domainData = ((id(*)(id, SEL, id))objc_msgSend)(
        [dataCls alloc], sel_registerName("initWithCustomOverrides:"), sb);
    id pub = [[pubCls alloc] init];
    return publish_status_bar_data(pub, domainData);
}

typedef struct {
    double interval;
    double speed;
    double distance;
} LocationOptions;

static BOOL parse_finite_double(const char *arg, double *value) {
    char *end = NULL;
    *value = strtod(arg, &end);
    return end != arg && *end == '\0' && isfinite(*value);
}

static BOOL parse_location_options(int argc, const char *argv[], int *index, LocationOptions *options) {
    while (*index < argc && strncmp(argv[*index], "--", 2) == 0) {
        const char *flag = argv[(*index)++];
        double value;
        if (*index >= argc || !parse_finite_double(argv[(*index)++], &value) || value <= 0) {
            return NO;
        }
        if (strcmp(flag, "--interval") == 0) {
            options->interval = value;
        } else if (strcmp(flag, "--speed") == 0) {
            options->speed = value;
        } else if (strcmp(flag, "--distance") == 0) {
            options->distance = value;
        } else {
            return NO;
        }
    }
    return YES;
}

static BOOL supports_location_options(id mgr, LocationOptions options) {
    if (options.interval > 0 && ![mgr respondsToSelector:sel_registerName("setLocationInterval:")]) {
        fprintf(stderr, "location-start: interval is unavailable\n");
        return NO;
    }
    if (options.speed > 0 && ![mgr respondsToSelector:sel_registerName("setLocationSpeed:")]
        && ![mgr respondsToSelector:sel_registerName("setLocationTravellingSpeed:")]) {
        fprintf(stderr, "location-start: speed is unavailable\n");
        return NO;
    }
    if (options.distance > 0 && ![mgr respondsToSelector:sel_registerName("setLocationDistance:")]) {
        fprintf(stderr, "location-start: distance is unavailable\n");
        return NO;
    }
    return YES;
}

static void set_location_double(id mgr, const char *name, double value) {
    SEL sel = sel_registerName(name);
    if ([mgr respondsToSelector:sel]) {
        ((void(*)(id, SEL, double))objc_msgSend)(mgr, sel, value);
    }
}

static void configure_location_route(id mgr, LocationOptions options) {
    SEL repeat = sel_registerName("setLocationRepeatBehavior:");
    if ([mgr respondsToSelector:repeat]) {
        ((void(*)(id, SEL, NSInteger))objc_msgSend)(mgr, repeat, (NSInteger)0);
    }
    if (options.interval > 0) {
        SEL delivery = sel_registerName("setLocationDeliveryBehavior:");
        if ([mgr respondsToSelector:delivery]) {
            ((void(*)(id, SEL, NSInteger))objc_msgSend)(mgr, delivery, (NSInteger)1);
        }
        set_location_double(mgr, "setLocationInterval:", options.interval);
    }
    if (options.speed > 0) {
        set_location_double(mgr, "setLocationSpeed:", options.speed);
        set_location_double(mgr, "setLocationTravellingSpeed:", options.speed);
    }
    if (options.distance > 0) {
        set_location_double(mgr, "setLocationDistance:", options.distance);
    }
}

static int cmd_location(const char *mode, int argc, const char *argv[], int start_idx) {
    BOOL start = strcmp(mode, "location-start") == 0;
    BOOL clear = strcmp(mode, "location-clear") == 0;
    LocationOptions options = {0};
    if (start && !parse_location_options(argc, argv, &start_idx, &options)) {
        fprintf(stderr, "location-start: expected positive --interval, --speed or --distance and coordinate pairs\n");
        return 64;
    }
    if (!clear && (start_idx >= argc || (argc - start_idx) % 2 != 0)) {
        fprintf(stderr, "%s: expected latitude/longitude pairs\n", mode);
        return 64;
    }
    if (!load_fw("/System/Library/Frameworks/CoreLocation.framework/CoreLocation")) {
        return 2;
    }
    Class simCls = objc_getClass("CLSimulationManager");
    Class locCls = objc_getClass("CLLocation");
    if (!simCls || !locCls) {
        return 2;
    }
    // Validate the entire route before stopping a running simulation.
    NSMutableArray *locations = [NSMutableArray array];
    for (int i = start_idx; !clear && i < argc; i += 2) {
        double lat, lon;
        if (!parse_finite_double(argv[i], &lat) || !parse_finite_double(argv[i + 1], &lon)
            || fabs(lat) > 90 || fabs(lon) > 180) {
            fprintf(stderr, "%s: invalid latitude/longitude pair\n", mode);
            return 64;
        }
        id loc = ((id(*)(id, SEL, double, double))objc_msgSend)(
            [locCls alloc], sel_registerName("initWithLatitude:longitude:"), lat, lon);
        if (!loc) {
            return 1;
        }
        [locations addObject:loc];
    }
    id mgr = [[simCls alloc] init];
    if (!mgr) {
        return 1;
    }
    if (start && !supports_location_options(mgr, options)) {
        return 2;
    }
    ((void(*)(id, SEL))objc_msgSend)(mgr, sel_registerName("stopLocationSimulation"));
    ((void(*)(id, SEL))objc_msgSend)(mgr, sel_registerName("clearSimulatedLocations"));
    for (id loc in locations) {
        ((void(*)(id, SEL, id))objc_msgSend)(mgr, sel_registerName("appendSimulatedLocation:"), loc);
    }
    if (start) {
        configure_location_route(mgr, options);
    }
    if (!clear) {
        ((void(*)(id, SEL))objc_msgSend)(mgr, sel_registerName("startLocationSimulation"));
    }
    ((void(*)(id, SEL))objc_msgSend)(mgr, sel_registerName("flush"));
    return 0;
}

enum { PUSH_WAIT_SECS = 60, PUSH_ANSWER_SECS = 5, PUSH_WORK_SECS = 30 };

/// Whether the other side of an XPC connection is not running yet.
static BOOL is_missing_service(NSError *error) {
    return [error.domain isEqualToString:NSCocoaErrorDomain] && error.code == 4099;
}

static BOOL is_silent_push(NSDictionary *payload) {
    id aps = payload[@"aps"];
    id value = [aps isKindOfClass:[NSDictionary class]] ? aps[@"content-available"] : nil;
    return [value respondsToSelector:sel_registerName("intValue")] && [value intValue] == 1;
}

/// Whether an app asks for silent pushes while it is not in front.
static BOOL wakes_for_push(NSString *bid) {
    load_fw("/System/Library/Frameworks/CoreServices.framework/CoreServices");
    Class proxyCls = objc_getClass("LSApplicationProxy");
    SEL bundleSel = sel_registerName("bundleURL");
    id proxy = ((id(*)(Class, SEL, id))objc_msgSend)(
        proxyCls, sel_registerName("applicationProxyForIdentifier:"), bid);
    NSURL *bundle = [proxy respondsToSelector:bundleSel] ? ((id(*)(id, SEL))objc_msgSend)(proxy, bundleSel) : nil;
    NSDictionary *info = bundle
        ? [NSDictionary dictionaryWithContentsOfURL:[bundle URLByAppendingPathComponent:@"Info.plist"]]
        : nil;
    id modes = info[@"UIBackgroundModes"];
    return [modes isKindOfClass:[NSArray class]] && [modes containsObject:@"remote-notification"];
}

static BOOL is_in_front(NSString *bid) {
    NSString *front = (__bridge_transfer NSString *)copy_frontmost_via_display_layout();
    return [front isEqualToString:bid];
}

/// Keep an app from being paused, as iOS does for its background refresh. iOS ends this after 30 seconds.
static id keep_awake(int pid) {
    if (pid <= 0 || !load_fw("/System/Library/PrivateFrameworks/RunningBoardServices.framework/RunningBoardServices")) {
        return nil;
    }
    id target = ((id(*)(Class, SEL, int))objc_msgSend)(
        objc_getClass("RBSTarget"), sel_registerName("targetWithPid:"), pid);
    id limit = ((id(*)(Class, SEL, id, id))objc_msgSend)(
        objc_getClass("RBSDomainAttribute"), sel_registerName("attributeWithDomain:name:"), @"com.apple.dasd",
        @"BGAppRefreshTask");
    if (!target || !limit) {
        return nil;
    }
    id assertion = ((id(*)(id, SEL, id, id, id))objc_msgSend)(
        [objc_getClass("RBSAssertion") alloc], sel_registerName("initWithExplanation:target:attributes:"),
        @"xsim simctl push", target, @[limit]);
    NSError *error = nil;
    if (!((BOOL(*)(id, SEL, NSError **))objc_msgSend)(assertion, sel_registerName("acquireWithError:"), &error)) {
        fprintf(stderr, "push: the app may be paused before it is done: %s\n", error.description.UTF8String);
        return nil;
    }
    return assertion;
}

/// Hand a payload with `content-available` to the app itself, and wait until it is done with it. The notification
/// center only shows alerts, sounds and badges. SpringBoard starts the app in the background if necessary, and iOS
/// then calls its delegate. Report the result of the first part on standard output: "0" is success.
static int cmd_push_wake(const char *bid_cstr, const char *json) {
    setsid(); // The session of `simctl push` ends before this process.
    NSString *bid = [NSString stringWithUTF8String:bid_cstr];
    NSData *raw = [NSData dataWithBytes:json length:strlen(json)];
    id payload = [NSJSONSerialization JSONObjectWithData:raw options:0 error:NULL];
    if (!payload || !load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices")
        || !load_fw("/System/Library/PrivateFrameworks/UIKitServices.framework/UIKitServices")) {
        return 2;
    }
    dispatch_semaphore_t finished = dispatch_semaphore_create(0);
    void (^answered)(id) = ^(id response) {
        (void)response;
        dispatch_semaphore_signal(finished);
    };
    id action = ((id(*)(id, SEL, id, id))objc_msgSend)(
        [objc_getClass("UISHandleRemoteNotificationAction") alloc],
        sel_registerName("initWithRemoteNotificationPayload:withHandler:"), payload, answered);
    id service = ((id(*)(Class, SEL))objc_msgSend)(
        objc_getClass("FBSOpenApplicationService"), sel_registerName("serviceWithDefaultShellEndpoint"));
    if (!action || !service) {
        fprintf(stderr, "push: iOS offers no way to wake an app\n");
        return 2;
    }
    NSDictionary *options = @{
        fbs_string_const("FBSOpenApplicationOptionKeyActivateSuspended", @"__ActivateSuspended"):
            (__bridge id)kCFBooleanTrue,
        fbs_string_const("FBSOpenApplicationOptionKeyActions", @"__Actions"): @[action],
    };
    id open = ((id(*)(Class, SEL, id))objc_msgSend)(
        objc_getClass("FBSOpenApplicationOptions"), sel_registerName("optionsWithDictionary:"), options);
    dispatch_semaphore_t opened = dispatch_semaphore_create(0);
    __block NSError *failure = nil;
    void (^done)(id, NSError *) = ^(id handle, NSError *error) {
        (void)handle;
        failure = error;
        dispatch_semaphore_signal(opened);
    };
    begin_open();
    ((void(*)(id, SEL, id, id, id))objc_msgSend)(
        service, sel_registerName("openApplication:withOptions:completion:"), bid, open, done);
    if (!wait_for_open(opened) || failure) {
        fprintf(stderr, "push: waking %s failed: %s\n", bid_cstr,
                failure ? failure.description.UTF8String : "timeout");
        return 1;
    }
    id system = ((id(*)(Class, SEL))objc_msgSend)(
        objc_getClass("FBSSystemService"), sel_registerName("sharedService"));
    id assertion = keep_awake(query_fbs_pid(system, bid));
    putchar('0');
    fflush(stdout);
    (void)dispatch_semaphore_wait(finished, dispatch_time(DISPATCH_TIME_NOW, PUSH_WORK_SECS * NSEC_PER_SEC));
    if (assertion) {
        ((void(*)(id, SEL))objc_msgSend)(assertion, sel_registerName("invalidate"));
    }
    return 0;
}

/// Deliver a silent push. The app may work on it for up to 30 seconds, so a second process stays with it.
static int deliver_silent_push(NSString *bid, NSData *json) {
    if (!is_in_front(bid) && !wakes_for_push(bid)) {
        fprintf(stderr, "push: %s has no background mode `remote-notification`\n", bid.UTF8String);
        return 0;
    }
    NSString *text = [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
    char path[PATH_MAX];
    uint32_t size = sizeof(path);
    int ends[2];
    if (!text || _NSGetExecutablePath(path, &size) != 0 || pipe(ends) != 0) {
        return 1;
    }
    const char *args[] = {path, "push-wake", bid.UTF8String, text.UTF8String, NULL};
    posix_spawn_file_actions_t files;
    posix_spawn_file_actions_init(&files);
    posix_spawn_file_actions_adddup2(&files, ends[1], STDOUT_FILENO);
    posix_spawn_file_actions_addclose(&files, ends[0]);
    pid_t child = 0;
    int error = posix_spawn(&child, path, &files, NULL, (char *const *)args, environ);
    posix_spawn_file_actions_destroy(&files);
    close(ends[1]);
    char answer = 0;
    BOOL delivered = error == 0 && read(ends[0], &answer, 1) == 1 && answer == '0';
    close(ends[0]);
    return delivered ? 0 : 1;
}

static int cmd_push(const char *bid_cstr, const char *json_path) {
    NSData *raw = read_file_or_stdin(json_path);
    if (!raw || raw.length == 0) {
        fprintf(stderr, "push: failed reading payload from `%s`\n", json_path);
        return 1;
    }
    NSError *jsonErr = nil;
    id payload = [NSJSONSerialization JSONObjectWithData:raw options:0 error:&jsonErr];
    if (![payload isKindOfClass:[NSDictionary class]]) {
        fprintf(stderr, "push: invalid JSON payload: %s\n",
                jsonErr ? [[jsonErr description] UTF8String] : "expected JSON object");
        return 64;
    }
    if (!load_fw("/System/Library/Frameworks/UserNotifications.framework/UserNotifications")) {
        return 2;
    }
    Class centerCls = objc_getClass("UNUserNotificationCenter");
    Class reqCls = objc_getClass("UNNotificationRequest");
    if (!centerCls || !reqCls) {
        return 2;
    }
    NSString *bid = [NSString stringWithUTF8String:bid_cstr];
    id center = ((id(*)(id, SEL, id))objc_msgSend)(
        [centerCls alloc], sel_registerName("initWithBundleIdentifier:"), bid);
    NSString *reqId = [[NSUUID UUID] UUIDString];
    id req = ((id(*)(Class, SEL, id, id, id))objc_msgSend)(
        reqCls, sel_registerName("requestWithIdentifier:pushPayload:bundleIdentifier:"), reqId, payload, bid);
    if (!center || !req) {
        return 1;
    }
    // Until SpringBoard has started its notification service, a request fails or stays unanswered.
    // Repeating one with the same identifier shows a single notification.
    NSError *sendErr = nil;
    dispatch_time_t end = dispatch_time(DISPATCH_TIME_NOW, PUSH_WAIT_SECS * NSEC_PER_SEC);
    while (dispatch_time(DISPATCH_TIME_NOW, 0) < end) {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block NSError *answer = nil;
        void (^cb)(NSError *) = ^(NSError *error) {
            answer = error;
            dispatch_semaphore_signal(sem);
        };
        ((void(*)(id, SEL, id, id))objc_msgSend)(
            center, sel_registerName("addNotificationRequest:withCompletionHandler:"), req, cb);
        if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, PUSH_ANSWER_SECS * NSEC_PER_SEC)) != 0) {
            sendErr = nil;
            continue;
        }
        sendErr = answer;
        if (!sendErr) {
            return is_silent_push(payload) ? deliver_silent_push(bid, raw) : 0;
        }
        if (!is_missing_service(sendErr)) {
            break;
        }
        usleep(1000000);
    }
    fprintf(stderr, "push failed: %s\n", sendErr ? [[sendErr description] UTF8String] : "timeout");
    return 1;
}

static NSArray<NSString *> *resolve_tcc_symbols(const char *service) {
    if (strcmp(service, "all") == 0) {
        return @[
            @"kTCCServiceCalendar",
            @"kTCCServiceAddressBook",
            @"kTCCServicePhotos",
            @"kTCCServicePhotosAdd",
            @"kTCCServiceMediaLibrary",
            @"kTCCServiceMicrophone",
            @"kTCCServiceCamera",
            @"kTCCServiceMotion",
            @"kTCCServiceReminders",
            @"kTCCServiceSiri",
            @"kTCCServiceFaceID",
        ];
    }
    if (strcmp(service, "calendar") == 0) return @[@"kTCCServiceCalendar"];
    if (strcmp(service, "contacts") == 0 || strcmp(service, "contacts-limited") == 0) {
        return @[@"kTCCServiceAddressBook"];
    }
    if (strcmp(service, "photos") == 0) return @[@"kTCCServicePhotos"];
    if (strcmp(service, "photos-add") == 0) return @[@"kTCCServicePhotosAdd"];
    if (strcmp(service, "media-library") == 0) return @[@"kTCCServiceMediaLibrary"];
    if (strcmp(service, "microphone") == 0) return @[@"kTCCServiceMicrophone"];
    if (strcmp(service, "camera") == 0) return @[@"kTCCServiceCamera"];
    if (strcmp(service, "motion") == 0) return @[@"kTCCServiceMotion"];
    if (strcmp(service, "reminders") == 0) return @[@"kTCCServiceReminders"];
    if (strcmp(service, "siri") == 0) return @[@"kTCCServiceSiri"];
    if (strcmp(service, "faceid") == 0) return @[@"kTCCServiceFaceID"];
    return nil;
}

static BOOL is_location_service(const char *service) {
    return strcmp(service, "location") == 0 || strcmp(service, "location-always") == 0;
}

static int location_target_status(const char *action, const char *service) {
    if (strcmp(action, "grant") == 0) {
        return strcmp(service, "location-always") == 0 ? 3 : 4;
    }
    if (strcmp(action, "revoke") == 0) {
        return 2;
    }
    return strcmp(action, "reset") == 0 ? 0 : -1;
}

/* Truthful CoreLocation authorization via CLLocationManager SPI; no faked success. */
static int cmd_privacy_location(const char *action, const char *service, const char *bid_or_null) {
    int status = location_target_status(action, service);
    if (status < 0) {
        return 64;
    }
    if (!bid_or_null || bid_or_null[0] == '\0') {
        fprintf(stderr, "privacy: %s %s requires a bundle identifier (global location reset is unsupported)\n",
                action, service);
        return 2;
    }
    if (!load_fw("/System/Library/Frameworks/CoreLocation.framework/CoreLocation")) {
        fprintf(stderr, "privacy: CoreLocation is unavailable\n");
        return 2;
    }
    Class cls = objc_getClass("CLLocationManager");
    SEL byType = sel_registerName("setAuthorizationStatusByType:forBundleIdentifier:");
    SEL legacy = sel_registerName("setAuthorizationStatus:forBundleIdentifier:");
    NSString *bid = [NSString stringWithUTF8String:bid_or_null];
    SEL readBack = sel_registerName("authorizationStatusForBundleIdentifier:");
    BOOL setOk = YES;
    int lastNow = -1;
    /* locationd can accept "always" and stay at "when in use" (about 1 of 1,000 calls), so ask a second time. */
    for (int attempt = 0; attempt < 2; ++attempt) {
        if (cls && [cls respondsToSelector:byType]) {
            setOk = ((BOOL(*)(Class, SEL, int, id))objc_msgSend)(cls, byType, status, bid);
        } else if (cls && [cls respondsToSelector:legacy]) {
            ((void(*)(Class, SEL, BOOL, id))objc_msgSend)(cls, legacy, status == 3 || status == 4, bid);
        } else {
            fprintf(stderr, "privacy: CLLocationManager authorization SPI is unavailable\n");
            return 2;
        }
        if (![cls respondsToSelector:readBack]) {
            return setOk ? 0 : 1;
        }
        for (int i = 0; i < 20; ++i) {
            lastNow = ((int(*)(Class, SEL, id))objc_msgSend)(cls, readBack, bid);
            if (lastNow == status) {
                return 0;
            }
            usleep(50 * 1000);
        }
    }
    fprintf(stderr, "privacy: locationd did not apply %s %s for `%s` (setOk=%d want=%d got=%d)\n",
            action, service, bid_or_null, (int)setOk, status, lastNow);
    return 1;
}

/* TCC's functions write version 1 of an entry, from before iOS 14 knew limited access to photos. iOS then asks
   again when the app opens the library. Version 2 with value 2 is full access. No function sets the version. */
static BOOL grant_all_photos(const char *bid) {
    const char *home = getenv("SIMULATOR_SHARED_RESOURCES_DIRECTORY");
    void *lib = dlopen("/usr/lib/libsqlite3.dylib", RTLD_NOW);
    if (!home || !lib) {
        return NO;
    }
    int (*openDb)(const char *, void **, int, const char *) = dlsym(lib, "sqlite3_open_v2");
    int (*busyTimeout)(void *, int) = dlsym(lib, "sqlite3_busy_timeout");
    int (*prepare)(void *, const char *, int, void **, const char **) = dlsym(lib, "sqlite3_prepare_v2");
    int (*bindText)(void *, int, const char *, int, void *) = dlsym(lib, "sqlite3_bind_text");
    int (*step)(void *) = dlsym(lib, "sqlite3_step");
    int (*changes)(void *) = dlsym(lib, "sqlite3_changes");
    int (*finalize)(void *) = dlsym(lib, "sqlite3_finalize");
    int (*closeDb)(void *) = dlsym(lib, "sqlite3_close");
    if (!openDb || !busyTimeout || !prepare || !bindText || !step || !changes || !finalize || !closeDb) {
        return NO;
    }
    NSString *path = [[NSString stringWithUTF8String:home] stringByAppendingPathComponent:@"Library/TCC/TCC.db"];
    void *db = NULL;
    void *update = NULL;
    BOOL done = NO;
    if (openDb(path.fileSystemRepresentation, &db, 2 /* SQLITE_OPEN_READWRITE */, NULL) == 0) {
        busyTimeout(db, 5000);
        const char *sql = "UPDATE access SET auth_version = 2 WHERE service = 'kTCCServicePhotos'"
                          " AND client = ?1 AND auth_value = 2";
        done = prepare(db, sql, -1, &update, NULL) == 0 && bindText(update, 1, bid, -1, NULL) == 0
            && step(update) == 101 /* SQLITE_DONE */ && changes(db) == 1;
    }
    finalize(update);
    closeDb(db);
    return done;
}

static int cmd_privacy_tcc(const char *action, const char *service, const char *bid_or_null) {
    if (!load_fw("/System/Library/PrivateFrameworks/TCC.framework/TCC")) {
        return 2;
    }
    NSArray<NSString *> *syms = resolve_tcc_symbols(service);
    if (!syms) {
        fprintf(stderr, "privacy: unrecognized service `%s`\n", service);
        return 64;
    }
    typedef unsigned char (*TccSetFn)(CFStringRef, CFStringRef, unsigned char);
    typedef unsigned char (*TccResetBidFn)(CFStringRef, CFStringRef);
    typedef unsigned char (*TccResetFn)(CFStringRef);
    TccSetFn setFn = (TccSetFn)dlsym(RTLD_DEFAULT, "TCCAccessSetForBundleId");
    TccResetBidFn resetBidFn = (TccResetBidFn)dlsym(RTLD_DEFAULT, "TCCAccessResetForBundleId");
    TccResetFn resetFn = (TccResetFn)dlsym(RTLD_DEFAULT, "TCCAccessReset");
    NSString *bidStr = (bid_or_null && bid_or_null[0] != '\0')
        ? [NSString stringWithUTF8String:bid_or_null]
        : nil;

    for (NSString *symName in syms) {
        void *sym = dlsym(RTLD_DEFAULT, [symName UTF8String]);
        CFStringRef svcRef = sym ? *(CFStringRef *)sym : (__bridge CFStringRef)symName;
        if (strcmp(action, "grant") == 0) {
            if (!setFn || !bidStr || !setFn(svcRef, (__bridge CFStringRef)bidStr, 1)) return 1;
            if ([symName isEqualToString:@"kTCCServicePhotos"] && !grant_all_photos(bid_or_null)) {
                fprintf(stderr, "privacy: full access to the photos was not stored for `%s`\n", bid_or_null);
                return 1;
            }
        } else if (strcmp(action, "revoke") == 0) {
            if (!setFn || !bidStr || !setFn(svcRef, (__bridge CFStringRef)bidStr, 0)) return 1;
        } else if (strcmp(action, "reset") == 0) {
            if (bidStr) {
                if (!resetBidFn || !resetBidFn(svcRef, (__bridge CFStringRef)bidStr)) return 1;
            } else {
                if (!resetFn || !resetFn(svcRef)) return 1;
            }
        } else {
            return 64;
        }
    }
    return 0;
}

static int cmd_privacy(const char *action, const char *service, const char *bid_or_null) {
    if (is_location_service(service)) {
        return cmd_privacy_location(action, service, bid_or_null);
    }
    int rc = cmd_privacy_tcc(action, service, bid_or_null);
    if (rc != 0 || strcmp(service, "all") != 0) {
        return rc;
    }
    /* `all` also covers CoreLocation, which is not a TCC service. */
    if (!bid_or_null || bid_or_null[0] == '\0') {
        fprintf(stderr, "privacy: all: location not changed (CoreLocation needs a bundle identifier)\n");
        return 0;
    }
    return cmd_privacy_location(action, "location", bid_or_null);
}

static BOOL is_video_path(NSString *path) {
    NSString *ext = path.pathExtension.lowercaseString;
    return [ext isEqualToString:@"mov"] || [ext isEqualToString:@"mp4"] || [ext isEqualToString:@"m4v"];
}

static int cmd_addmedia(int argc, const char *argv[], int start_idx) {
    // APPCTL_IDENTIFIER in prepare_runtime.py
    static const char own_name[] = "com.apple.CoreSimulator.CoreSimulatorBridge";
    (void)cmd_privacy("grant", "photos", own_name);
    (void)cmd_privacy("grant", "photos-add", own_name);
    if (!load_fw("/System/Library/Frameworks/Photos.framework/Photos")) {
        return 2;
    }
    Class libCls = objc_getClass("PHPhotoLibrary");
    Class reqCls = objc_getClass("PHAssetChangeRequest");
    if (!libCls || !reqCls) {
        return 2;
    }
    id lib = ((id(*)(Class, SEL))objc_msgSend)(libCls, sel_registerName("sharedPhotoLibrary"));
    NSFileManager *fm = [NSFileManager defaultManager];
    NSString *tmpDir = NSTemporaryDirectory();
    NSMutableArray<NSURL *> *urls = [NSMutableArray array];
    for (int i = start_idx; i < argc; ++i) {
        NSString *p = [NSString stringWithUTF8String:argv[i]];
        if (!p || ![fm fileExistsAtPath:p]) {
            fprintf(stderr, "addmedia: missing file `%s`\n", argv[i]);
            return 1;
        }
        NSString *ext = p.pathExtension.length > 0 ? p.pathExtension : @"bin";
        NSString *dst = [tmpDir stringByAppendingPathComponent:
            [NSString stringWithFormat:@"xsim-addmedia-%d-%d.%@", (int)getpid(), i, ext]];
        (void)[fm removeItemAtPath:dst error:nil];
        NSError *cpErr = nil;
        if ([fm copyItemAtPath:p toPath:dst error:&cpErr]) {
            [urls addObject:[NSURL fileURLWithPath:dst]];
        } else {
            fprintf(stderr, "addmedia: copy `%s` -> `%s` failed: %s; using original\n",
                    [p UTF8String], [dst UTF8String],
                    cpErr ? [[cpErr description] UTF8String] : "unknown");
            [urls addObject:[NSURL fileURLWithPath:p]];
        }
    }
    NSError *err = nil;
    BOOL ok = ((BOOL(*)(id, SEL, id, NSError *__autoreleasing *))objc_msgSend)(
        lib,
        sel_registerName("performChangesAndWait:error:"),
        ^{
            for (NSURL *u in urls) {
                SEL s = is_video_path(u.path)
                    ? sel_registerName("creationRequestForAssetFromVideoAtFileURL:")
                    : sel_registerName("creationRequestForAssetFromImageAtFileURL:");
                ((id(*)(Class, SEL, id))objc_msgSend)(reqCls, s, u);
            }
        },
        &err);
    for (NSURL *u in urls) {
        if ([u.path hasPrefix:tmpDir]) {
            (void)[fm removeItemAtURL:u error:nil];
        }
    }
    if (!ok) {
        fprintf(stderr, "addmedia performChangesAndWait failed: %s\n",
                err ? [[err description] UTF8String] : "unknown");
        if (err && err.userInfo.count > 0) {
            fprintf(stderr, "addmedia userInfo: %s\n", [[err.userInfo description] UTF8String]);
            id under = err.userInfo[NSUnderlyingErrorKey];
            if (under) {
                fprintf(stderr, "addmedia underlyingError: %s\n", [[under description] UTF8String]);
            }
        }
        return 1;
    }
    return 0;
}

static int cmd_keychain(const char *derPath) {
    if (!load_fw("/System/Library/Frameworks/Security.framework/Security")) {
        return 2;
    }
    typedef CFTypeRef (*StoreFn)(int);
    typedef SecCertificateRef (*CreateFn)(CFAllocatorRef, CFDataRef);
    typedef OSStatus (*SetFn)(CFTypeRef, SecCertificateRef, CFTypeRef);
    typedef OSStatus (*RemoveFn)(CFTypeRef);
    StoreFn storeForDomain = (StoreFn)dlsym(RTLD_DEFAULT, "SecTrustStoreForDomain");
    CreateFn createCert = (CreateFn)dlsym(RTLD_DEFAULT, "SecCertificateCreateWithData");
    SetFn setTrust = (SetFn)dlsym(RTLD_DEFAULT, "SecTrustStoreSetTrustSettings");
    RemoveFn removeAll = (RemoveFn)dlsym(RTLD_DEFAULT, "SecTrustStoreRemoveAll");
    if (!storeForDomain || (derPath ? (!createCert || !setTrust) : !removeAll)) {
        fprintf(stderr, "keychain: Security trust store SPI is unavailable\n");
        return 2;
    }
    const int userDomain = 2; // 1=system (read-only), 2=user, 3=admin
    CFTypeRef store = storeForDomain(userDomain);
    if (!store) {
        fprintf(stderr, "SecTrustStoreForDomain: user trust store unavailable\n");
        return 1;
    }
    if (!derPath) {
        OSStatus st = removeAll(store);
        if (st != 0) {
            fprintf(stderr, "SecTrustStoreRemoveAll OSStatus=%d\n", (int)st);
            return 1;
        }
        return 0;
    }
    NSString *path = [NSString stringWithUTF8String:derPath];
    NSData *data = path ? [NSData dataWithContentsOfFile:path] : nil;
    if (!data.length) {
        fprintf(stderr, "keychain-add-root: cannot read DER certificate at %s\n", derPath);
        return 1;
    }
    SecCertificateRef cert = createCert(NULL, (__bridge CFDataRef)data);
    if (!cert) {
        fprintf(stderr, "keychain-add-root: invalid DER certificate\n");
        return 1;
    }
    OSStatus st = setTrust(store, cert, NULL);
    CFRelease(cert);
    if (st != 0) {
        fprintf(stderr, "SecTrustStoreSetTrustSettings OSStatus=%d\n", (int)st);
        return 1;
    }
    return 0;
}

static int biometric_enrollment(const char *action) {
    const char *name = "com.apple.BiometricKit.enrollmentChanged";
    BOOL query = strcmp(action, "status") == 0;
    uint64_t state = strcmp(action, "enroll") == 0;
    int token;
    uint32_t rc = notify_register_check(name, &token);
    if (rc != NOTIFY_STATUS_OK) {
        fprintf(stderr, "biometric: notify_register_check failed: %u\n", rc);
        return 1;
    }
    rc = query ? notify_get_state(token, &state) : notify_set_state(token, state);
    int failed = 0;
    if (rc != NOTIFY_STATUS_OK) {
        fprintf(stderr, "biometric: %s failed: %u\n", action, rc);
        failed = 1;
    } else if (!query) {
        failed = post_notification(name);
        failed |= post_notification("com.apple.LocalAuthentication.environment.StateDidChange");
    }
    rc = notify_cancel(token);
    if (rc != NOTIFY_STATUS_OK) {
        fprintf(stderr, "biometric: notify_cancel failed: %u\n", rc);
        return 1;
    }
    if (query && !failed) {
        puts(state ? "enrolled" : "unenrolled");
        fflush(stdout);
    }
    return failed;
}

static int cmd_biometric(const char *action, const char *kind) {
    if (strcmp(action, "enroll") == 0 || strcmp(action, "unenroll") == 0 || strcmp(action, "status") == 0) {
        if (kind && strcmp(kind, "auto") != 0 && strcmp(kind, "face") != 0 && strcmp(kind, "touch") != 0) {
            fprintf(stderr, "biometric: expected enroll|unenroll|status or match|nonmatch [face|touch|auto]\n");
            return 64;
        }
        return biometric_enrollment(action);
    }
    BOOL match = strcmp(action, "match") == 0;
    if (!kind) {
        kind = "auto";
    }
    BOOL both = strcmp(kind, "auto") == 0;
    BOOL face = both || strcmp(kind, "face") == 0;
    BOOL touch = both || strcmp(kind, "touch") == 0;
    if ((!match && strcmp(action, "nonmatch") != 0) || (!face && !touch)) {
        fprintf(stderr, "biometric: expected enroll|unenroll|status or match|nonmatch [face|touch|auto]\n");
        return 64;
    }
    int failed = 0;
    if (face) {
        failed = post_notification(match ? "com.apple.BiometricKit_Sim.pearl.match"
                                         : "com.apple.BiometricKit_Sim.pearl.nomatch");
    }
    if (touch) {
        failed |= post_notification(match ? "com.apple.BiometricKit_Sim.fingerTouch.match"
                                          : "com.apple.BiometricKit_Sim.fingerTouch.nomatch");
    }
    return failed;
}

static int dispatch_controls(const char *sub, int argc, const char *argv[]) {
    if (strcmp(sub, "ui-content-size") == 0) {
        return cmd_ui_content_size(argc >= 3 ? argv[2] : "get");
    }
    if (strcmp(sub, "ui-increase-contrast") == 0) {
        return cmd_ui_increase_contrast(argc >= 3 ? argv[2] : "get");
    }
    if (strcmp(sub, "frontmost") == 0) {
        return cmd_frontmost();
    }
    if (strcmp(sub, "ui-appearance") == 0) {
        return cmd_ui_appearance(argc >= 3 ? argv[2] : "get");
    }
    if (strcmp(sub, "shake") == 0) {
        return cmd_shake();
    }
    if (strcmp(sub, "rotate") == 0 && argc >= 3) {
        return cmd_rotate(argv[2]);
    }
    if (strcmp(sub, "status-bar-clear") == 0) {
        return cmd_status_bar_clear();
    }
    if (strcmp(sub, "status-bar-override") == 0) {
        return cmd_status_bar_override(argc, argv, 2);
    }
    if (strcmp(sub, "location-clear") == 0) {
        return cmd_location("location-clear", argc, argv, 2);
    }
    if ((strcmp(sub, "location-set") == 0 || strcmp(sub, "location-start") == 0) && argc >= 4) {
        return cmd_location(sub, argc, argv, 2);
    }
    if (strcmp(sub, "push") == 0 && argc >= 4) {
        return cmd_push(argv[2], argv[3]);
    }
    if (strcmp(sub, "openurl-wait") == 0 && argc >= 3) {
        return cmd_openurl_wait(argv[2]);
    }
    if (strcmp(sub, "push-wake") == 0 && argc >= 4) {
        return cmd_push_wake(argv[2], argv[3]);
    }
    if (strcmp(sub, "privacy") == 0 && argc >= 4) {
        return cmd_privacy(argv[2], argv[3], argc >= 5 ? argv[4] : NULL);
    }
    if (strcmp(sub, "addmedia") == 0 && argc >= 3) {
        return cmd_addmedia(argc, argv, 2);
    }
    fprintf(stderr, "invalid xsim-appctl invocation\n");
    return 64;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc < 2) {
            fprintf(stderr, "usage: xsim-appctl <subcommand> [args...]\n");
            return 64;
        }
        const char *sub = argv[1];
        if (strcmp(sub, "install") == 0 && argc >= 4) {
            return cmd_install(argv[2], argv[3], YES);
        }
        if (strcmp(sub, "register") == 0 && argc >= 4) {
            return cmd_install(argv[2], argv[3], YES);
        }
        if (strcmp(sub, "unregister") == 0 && argc >= 4) {
            return cmd_uninstall(argv[2], argv[3]);
        }
        if (strcmp(sub, "uninstall") == 0 && argc >= 3) {
            return cmd_uninstall("", argv[2]);
        }
        if (strcmp(sub, "container") == 0 && argc >= 3) {
            const char *kind = (argc >= 4) ? argv[3] : "app";
            return cmd_container(argv[2], kind);
        }
        if (strcmp(sub, "open") == 0 && argc >= 3) {
            return cmd_open(argv[2], argc, argv, 3, NO);
        }
        if (strcmp(sub, "open-waiting") == 0 && argc >= 3) {
            return cmd_open(argv[2], argc, argv, 3, YES);
        }
        if (strcmp(sub, "terminate") == 0 && argc >= 3) {
            return cmd_terminate(argv[2]);
        }
        if (strcmp(sub, "openurl") == 0 && argc >= 3) {
            return cmd_openurl(argv[2]);
        }
        if (strcmp(sub, "pbcopy") == 0) {
            return cmd_pbcopy(argc >= 3 ? argv[2] : NULL, "public.utf8-plain-text");
        }
        if (strcmp(sub, "pb-write") == 0 && argc == 4) {
            return cmd_pbcopy(argv[2], argv[3]);
        }
        if (strcmp(sub, "pb-read") == 0 && argc >= 4) {
            return cmd_pb_read(argv[2], argc - 3, argv + 3);
        }
        if (strcmp(sub, "pbpaste") == 0) {
            return cmd_pbpaste();
        }
        if (strcmp(sub, "ui-keyboard") == 0 && argc <= 3) {
            return cmd_ui_keyboard(argc == 3 ? argv[2] : "get");
        }
        if (strcmp(sub, "ui-locale") == 0 && argc <= 3) {
            return cmd_ui_locale(argc == 3 ? argv[2] : "get");
        }
        if (strcmp(sub, "ui-memory-warning") == 0 && argc == 2) {
            return cmd_ui_memory_warning();
        }
        if (strcmp(sub, "keychain-add-root") == 0 && argc >= 3) {
            return cmd_keychain(argv[2]);
        }
        if (strcmp(sub, "keychain-reset") == 0 && argc == 2) {
            return cmd_keychain(NULL);
        }
        if (strcmp(sub, "biometric") == 0 && argc >= 3 && argc <= 4) {
            return cmd_biometric(argv[2], argc == 4 ? argv[3] : NULL);
        }
        return dispatch_controls(sub, argc, argv);
    }
}
