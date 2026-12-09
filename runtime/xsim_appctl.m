/* In-guest iOS simulator app lifecycle bridge for `xsim simctl`.
 *
 * Exercises unmodified Apple MobileInstallation (`MIInstallerClient`),
 * CoreServices (`LSApplicationWorkspace`), and FrontBoardServices
 * (`FBSOpenApplicationService` / `FBSSystemService`) frameworks inside the
 * booted `launchd_sim` domain. Requires valid ad-hoc `LC_CODE_SIGNATURE`
 * with matching simulator tool entitlements (`dev.stackflip.xsim-appctl`).
 */
#import <Foundation/Foundation.h>
#import <dlfcn.h>
#import <objc/message.h>
#import <objc/runtime.h>
#import <stdio.h>
#import <string.h>
#import <unistd.h>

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
                long w = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC));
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

static int cmd_open(const char *bundle_id, int argc, const char *argv[], int arg_start) {
    if (!load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices")) {
        return 2;
    }
    NSString *bid = [NSString stringWithUTF8String:bundle_id];
    Class svcCls = objc_getClass("FBSOpenApplicationService");
    Class sysCls = objc_getClass("FBSSystemService");
    id sysSvc = sysCls ? ((id(*)(Class, SEL))objc_msgSend)(sysCls, sel_registerName("sharedService")) : nil;

    NSDictionary *openOptsDict = nil;
    id openOpts = nil;
    if (argc > arg_start) {
        NSMutableArray<NSString *> *argsArray = [NSMutableArray arrayWithCapacity:(NSUInteger)(argc - arg_start)];
        for (int i = arg_start; i < argc; ++i) {
            [argsArray addObject:[NSString stringWithUTF8String:argv[i]]];
        }
        openOptsDict = @{ @"__Arguments": argsArray };
        Class optsCls = objc_getClass("FBSOpenApplicationOptions");
        SEL optsSel = sel_registerName("optionsWithDictionary:");
        if (optsCls && [optsCls respondsToSelector:optsSel]) {
            openOpts = ((id(*)(Class, SEL, id))objc_msgSend)(optsCls, optsSel, openOptsDict);
        }
    }

    __block BOOL done = NO;
    __block NSError *openErr = nil;
    __block id handleOut = nil;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);

    if (svcCls) {
        id svc = ((id(*)(Class, SEL))objc_msgSend)(svcCls, sel_registerName("serviceWithDefaultShellEndpoint"));
        SEL openSel = sel_registerName("openApplication:withOptions:completion:");
        if (svc && [svc respondsToSelector:openSel]) {
            void (^cb)(id, NSError *) = ^(id handle, NSError *error) {
                handleOut = handle;
                openErr = error;
                done = YES;
                dispatch_semaphore_signal(sem);
            };
            ((void(*)(id, SEL, id, id, id))objc_msgSend)(svc, openSel, bid, openOpts, cb);
            dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_SEC));
            if (done && !openErr) {
                int pid = query_fbs_pid(sysSvc, bid);
                if (pid <= 0 && handleOut && [handleOut respondsToSelector:sel_registerName("pid")]) {
                    pid = ((int(*)(id, SEL))objc_msgSend)(handleOut, sel_registerName("pid"));
                }
                fprintf(stderr, "FBSOpenApplicationService ok handle=%s pid=%d\n",
                        handleOut ? [[handleOut description] UTF8String] : "nil", pid);
                printf("pid=%d\n", pid > 0 ? pid : 0);
                return 0;
            }
            fprintf(stderr, "FBSOpenApplicationService err=%s\n",
                    openErr ? [[openErr description] UTF8String] : "timeout");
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
            long w = dispatch_semaphore_wait(sem2, dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_SEC));
            if (w == 0 && !sysErr) {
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

static BOOL open_url_via_workspace(NSURL *url) {
    id ws = get_default_workspace();
    if (!ws) {
        return NO;
    }

    SEL cfgOpenSel = sel_registerName("openURL:configuration:completionHandler:");
    if ([ws respondsToSelector:cfgOpenSel]) {
        Class cfgCls = objc_getClass("_LSOpenConfiguration");
        id cfg = cfgCls ? [[cfgCls alloc] init] : nil;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block uintptr_t cb_raw = 0;
        __block NSError *cb_err = nil;
        void (^cb)(uintptr_t, NSError *) = ^(uintptr_t raw, NSError *error) {
            cb_raw = raw;
            cb_err = error;
            dispatch_semaphore_signal(sem);
        };
        ((void(*)(id, SEL, id, id, id))objc_msgSend)(ws, cfgOpenSel, url, cfg, cb);
        long w = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC));
        fprintf(stderr, "openURL:configuration:completionHandler: -> w=%ld raw=0x%lx err=%s\n",
                w, (unsigned long)cb_raw, cb_err ? [[cb_err description] UTF8String] : "nil");
        if (w == 0 && cb_raw != 0 && cb_err == nil) {
            return YES;
        }
    }

    SEL sensSel = sel_registerName("openSensitiveURL:withOptions:error:");
    if ([ws respondsToSelector:sensSel]) {
        NSError *err = nil;
        BOOL ok = ((BOOL(*)(id, SEL, id, id, NSError *__autoreleasing *))objc_msgSend)(
            ws, sensSel, url, @{}, &err);
        fprintf(stderr, "openSensitiveURL:withOptions:error: -> ok=%d err=%s\n",
                (int)ok, err ? [[err description] UTF8String] : "nil");
        if (ok && err == nil) {
            return YES;
        }
    }

    SEL optsSel = sel_registerName("openURL:withOptions:error:");
    if ([ws respondsToSelector:optsSel]) {
        NSError *err = nil;
        BOOL ok = ((BOOL(*)(id, SEL, id, id, NSError *__autoreleasing *))objc_msgSend)(
            ws, optsSel, url, @{}, &err);
        fprintf(stderr, "openURL:withOptions:error: -> ok=%d err=%s\n",
                (int)ok, err ? [[err description] UTF8String] : "nil");
        if (ok && err == nil) {
            return YES;
        }
    }

    SEL legacySel = sel_registerName("openURL:");
    if ([ws respondsToSelector:legacySel]) {
        BOOL ok = ((BOOL(*)(id, SEL, id))objc_msgSend)(ws, legacySel, url);
        fprintf(stderr, "openURL: -> ok=%d\n", (int)ok);
        if (ok) {
            return YES;
        }
    }
    return NO;
}

static BOOL open_http_url_via_frontboard(NSURL *url) {
    NSString * const *symPtr = (NSString * const *)dlsym(RTLD_DEFAULT, "FBSOpenApplicationOptionKeyPayloadURL");
    NSString *payloadKey = (symPtr && *symPtr) ? *symPtr : @"__PayloadURL";
    NSDictionary *optsDict = @{ payloadKey: url };

    Class svcCls = objc_getClass("FBSOpenApplicationService");
    if (svcCls) {
        id svc = ((id(*)(Class, SEL))objc_msgSend)(svcCls, sel_registerName("serviceWithDefaultShellEndpoint"));
        SEL openSel = sel_registerName("openApplication:withOptions:completion:");
        if (svc && [svc respondsToSelector:openSel]) {
            Class optsCls = objc_getClass("FBSOpenApplicationOptions");
            SEL optsSel = sel_registerName("optionsWithDictionary:");
            id openOpts = (optsCls && [optsCls respondsToSelector:optsSel])
                ? ((id(*)(Class, SEL, id))objc_msgSend)(optsCls, optsSel, optsDict)
                : optsDict;
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            __block id handleOut = nil;
            __block NSError *openErr = nil;
            void (^cb)(id, NSError *) = ^(id handle, NSError *error) {
                handleOut = handle;
                openErr = error;
                dispatch_semaphore_signal(sem);
            };
            ((void(*)(id, SEL, id, id, id))objc_msgSend)(
                svc, openSel, @"com.apple.mobilesafari", openOpts, cb);
            long w = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_SEC));
            fprintf(stderr, "FBS openURL mobilesafari -> w=%ld handle=%s err=%s\n",
                    w, handleOut ? [[handleOut description] UTF8String] : "nil",
                    openErr ? [[openErr description] UTF8String] : "nil");
            if (w == 0 && openErr == nil) {
                return YES;
            }
        }
    }

    Class sysCls = objc_getClass("FBSSystemService");
    id sysSvc = sysCls ? ((id(*)(Class, SEL))objc_msgSend)(sysCls, sel_registerName("sharedService")) : nil;
    if (sysSvc) {
        SEL openSys = sel_registerName("openApplication:options:withResult:");
        if ([sysSvc respondsToSelector:openSys]) {
            dispatch_semaphore_t sem2 = dispatch_semaphore_create(0);
            __block NSError *sysErr = nil;
            void (^cb2)(NSError *) = ^(NSError *error) {
                sysErr = error;
                dispatch_semaphore_signal(sem2);
            };
            ((void(*)(id, SEL, id, id, id))objc_msgSend)(
                sysSvc, openSys, @"com.apple.mobilesafari", optsDict, cb2);
            long w = dispatch_semaphore_wait(sem2, dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_SEC));
            fprintf(stderr, "FBSSystemService openURL mobilesafari -> w=%ld err=%s\n",
                    w, sysErr ? [[sysErr description] UTF8String] : "nil");
            if (w == 0 && sysErr == nil) {
                return YES;
            }
        }
    }
    return NO;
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
    if (!load_fw("/System/Library/Frameworks/CoreServices.framework/CoreServices")) {
        return 2;
    }
    load_fw("/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices");

    if (open_url_via_workspace(url)) {
        return 0;
    }
    NSString *scheme = url.scheme.lowercaseString;
    if ([scheme isEqualToString:@"http"] || [scheme isEqualToString:@"https"]) {
        if (open_http_url_via_frontboard(url)) {
            return 0;
        }
    }
    return 1;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc < 3) {
            fprintf(stderr, "usage: xsim-appctl <install <path> <bid> | register <path> <bid> | unregister <path> <bid> | uninstall <bid> | container <bid> [app|data] | open <bid> [args...] | terminate <bid> | openurl <url>>\n");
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
        if (strcmp(sub, "uninstall") == 0) {
            return cmd_uninstall("", argv[2]);
        }
        if (strcmp(sub, "container") == 0) {
            const char *kind = (argc >= 4) ? argv[3] : "app";
            return cmd_container(argv[2], kind);
        }
        if (strcmp(sub, "open") == 0) {
            return cmd_open(argv[2], argc, argv, 3);
        }
        if (strcmp(sub, "terminate") == 0) {
            return cmd_terminate(argv[2]);
        }
        if (strcmp(sub, "openurl") == 0) {
            return cmd_openurl(argv[2]);
        }
        fprintf(stderr, "invalid xsim-appctl invocation\n");
        return 64;
    }
}
