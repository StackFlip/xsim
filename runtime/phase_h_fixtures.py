# SPDX-License-Identifier: MIT OR Apache-2.0
"""Build the native phone and NSURLSession probes with a local Simulator SDK."""

import argparse
import plistlib
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path

APP = "NativePhoneApp"
TESTS = "NativePhoneUITests"
APP_ID = f"dev.stackflip.{APP}"
MIN_IOS = "17.0"

APP_SOURCE = r"""#import <UIKit/UIKit.h>

@interface PhoneDelegate : UIResponder <UIApplicationDelegate>
@property(nonatomic, strong) UIWindow *window;
@property(nonatomic, strong) UILabel *countLabel;
@property(nonatomic, strong) UILabel *echo;
@property(nonatomic, strong) UILabel *netResult;
@property(nonatomic, strong) UITextField *input;
@property(nonatomic, copy) NSString *probeURL;
@property(nonatomic) NSInteger count;
@end

@implementation PhoneDelegate
- (UILabel *)label:(NSString *)identifier text:(NSString *)text y:(CGFloat)y {
    UILabel *label = [[UILabel alloc] initWithFrame:CGRectMake(20, y, 350, 44)];
    label.accessibilityIdentifier = identifier;
    label.text = text;
    [self.window.rootViewController.view addSubview:label];
    return label;
}

- (void)button:(NSString *)title identifier:(NSString *)identifier y:(CGFloat)y action:(SEL)action {
    UIButton *button = [UIButton buttonWithType:UIButtonTypeSystem];
    button.frame = CGRectMake(20, y, 350, 48);
    [button setTitle:title forState:UIControlStateNormal];
    button.accessibilityIdentifier = identifier;
    button.accessibilityLabel = title;
    [button addTarget:self action:action forControlEvents:UIControlEventTouchUpInside];
    [self.window.rootViewController.view addSubview:button];
}

- (void)increment {
    self.count += 1;
    self.countLabel.text = [NSString stringWithFormat:@"Count: %ld", (long)self.count];
}

- (void)edited:(UITextField *)field {
    self.echo.text = field.text;
}

- (void)report:(NSData *)data response:(NSURLResponse *)response error:(NSError *)error {
    NSInteger code = [response isKindOfClass:NSHTTPURLResponse.class] ? [(NSHTTPURLResponse *)response statusCode] : 0;
    NSString *body = data ? [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding] : nil;
    NSString *status = error ? @"err" : @(code).stringValue;
    NSString *text = [NSString stringWithFormat:@"NET status=%@ body=%@", status, body ?: @""];
    NSString *address = response.URL.absoluteString ?: self.probeURL ?: @"";
    NSDictionary *result = @{@"url": address, @"status": @(code), @"body": body ?: @"",
                             @"error": @(error.code), @"domain": error.domain ?: @"", @"text": text};
    NSString *path = [NSTemporaryDirectory() stringByAppendingPathComponent:@"net-probe-result.json"];
    NSError *failure = nil;
    NSData *json = [NSJSONSerialization dataWithJSONObject:result options:0 error:&failure];
    if (![json writeToFile:path options:NSDataWritingAtomic error:&failure]) {
        NSLog(@"Cannot write probe result: %@", failure);
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        self.netResult.text = text;
        self.netResult.accessibilityLabel = text;
    });
}

- (void)fetch {
    if (self.input.text.length) self.probeURL = self.input.text;
    NSURL *url = [NSURL URLWithString:self.probeURL ?: @""];
    if (!url.scheme.length) {
        NSError *error = [NSError errorWithDomain:NSURLErrorDomain code:NSURLErrorBadURL userInfo:nil];
        [self report:nil response:nil error:error];
        return;
    }
    [[NSURLSession.sharedSession dataTaskWithURL:url completionHandler:
        ^(NSData *data, NSURLResponse *response, NSError *error) {
            [self report:data response:response error:error];
        }] resume];
}

- (BOOL)application:(UIApplication *)app didFinishLaunchingWithOptions:(NSDictionary *)options {
    (void)app;
    (void)options;
    UIScreen *screen = [UIScreen mainScreen];
    CGRect bounds = screen.bounds;
    self.window = [[UIWindow alloc] initWithFrame:bounds];
    self.window.rootViewController = [UIViewController new];
    UIView *view = self.window.rootViewController.view;
    view.backgroundColor = UIColor.systemBackgroundColor;
    NSString *size = [NSString stringWithFormat:@"bounds=%.0fx%.0f scale=%.1f",
                      bounds.size.width, bounds.size.height, screen.nativeScale];
    [self label:@"screenBounds" text:size y:82];
    [self button:@"Increment" identifier:@"incBtn" y:140 action:@selector(increment)];
    self.countLabel = [self label:@"countLabel" text:@"Count: 0" y:196];
    self.input = [[UITextField alloc] initWithFrame:CGRectMake(20, 254, 350, 46)];
    self.input.accessibilityIdentifier = @"inputField";
    self.input.accessibilityLabel = @"InputField";
    self.input.borderStyle = UITextBorderStyleRoundedRect;
    self.input.autocorrectionType = UITextAutocorrectionTypeNo;
    self.input.autocapitalizationType = UITextAutocapitalizationTypeNone;
    self.input.smartDashesType = UITextSmartDashesTypeNo;
    [self.input addTarget:self action:@selector(edited:) forControlEvents:UIControlEventEditingChanged];
    [view addSubview:self.input];
    self.echo = [self label:@"echoLabel" text:@"" y:310];
    [self button:@"FetchNet" identifier:@"fetchNet" y:366 action:@selector(fetch)];
    self.netResult = [self label:@"netResult" text:@"NET idle" y:424];
    self.netResult.frame = CGRectMake(20, 424, 350, 140);
    self.netResult.numberOfLines = 0;
    [self.window makeKeyAndVisible];
    NSProcessInfo *process = NSProcessInfo.processInfo;
    self.probeURL = process.environment[@"XSIM_NET_PROBE_URL"];
    NSArray *args = process.arguments;
    NSUInteger index = [args indexOfObject:@"-net-url"];
    if (index != NSNotFound && index + 1 < args.count) self.probeURL = args[index + 1];
    NSString *previous = [NSTemporaryDirectory() stringByAppendingPathComponent:@"net-probe-result.json"];
    [NSFileManager.defaultManager removeItemAtPath:previous error:nil];
    if (self.probeURL.length) [self fetch];
    return YES;
}
@end

int main(int argc, char **argv) {
    @autoreleasepool {
        return UIApplicationMain(argc, argv, nil, NSStringFromClass(PhoneDelegate.class));
    }
}
"""

TEST_SOURCE = r"""#import <XCTest/XCTest.h>

@interface NativePhoneUITests : XCTestCase
@end

@implementation NativePhoneUITests
- (void)testNativePhone {
    XCUIApplication *app = [[XCUIApplication alloc] initWithBundleIdentifier:@"dev.stackflip.NativePhoneApp"];
    [app launch];
    XCUIElement *bounds = app.staticTexts[@"screenBounds"];
    XCTAssertTrue([bounds waitForExistenceWithTimeout:10]);
    XCTAssertTrue([bounds.label containsString:@"390x844"]);
    XCTAssertTrue([bounds.label containsString:@"scale=3.0"]);
    XCTAssertEqualObjects(app.staticTexts[@"countLabel"].label, @"Count: 0");
    [app.buttons[@"Increment"] tap];
    XCTAssertTrue([app.staticTexts[@"Count: 1"] waitForExistenceWithTimeout:5]);
    XCTAssertEqualObjects(app.staticTexts[@"countLabel"].label, @"Count: 1");
    XCUIElement *input = app.textFields[@"InputField"];
    [input tap];
    [input typeText:@"phase-h-native"];
    XCTAssertTrue([app.staticTexts[@"phase-h-native"] waitForExistenceWithTimeout:10]);
    XCTAssertEqualObjects(app.staticTexts[@"echoLabel"].label, @"phase-h-native");
}
@end
"""


@dataclass(frozen=True)
class NativePhoneFixtures:
    app: Path
    tests: Path
    xctestrun: Path


def write_fixtures(out_dir: Path) -> NativePhoneFixtures:
    """Generate relocatable bundles, Objective-C sources and a v1 test plan."""
    result = NativePhoneFixtures(out_dir / f"{APP}.app", out_dir / f"{TESTS}.xctest", out_dir / f"{TESTS}.xctestrun")
    for bundle, source in ((result.app, APP_SOURCE), (result.tests, TEST_SOURCE)):
        bundle.mkdir(parents=True, exist_ok=True)
        name = bundle.stem
        info: dict[str, object] = {
            "CFBundleDevelopmentRegion": "en",
            "CFBundleExecutable": name,
            "CFBundleDisplayName": name,
            "CFBundleIdentifier": f"dev.stackflip.{name}",
            "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleName": name,
            "CFBundlePackageType": "APPL" if bundle == result.app else "BNDL",
            "CFBundleShortVersionString": "1.0",
            "CFBundleSupportedPlatforms": ["iPhoneSimulator"],
            "CFBundleVersion": "1",
            "MinimumOSVersion": MIN_IOS,
        }
        if bundle == result.app:
            info.update(LSRequiresIPhoneOS=True, UIDeviceFamily=[1], UILaunchScreen={})
        (bundle / "Info.plist").write_bytes(plistlib.dumps(info))
        (out_dir / f"{name}.m").write_text(source)
    plan = {
        "__xctestrun_metadata__": {"FormatVersion": 1},
        TESTS: {
            "BlueprintName": TESTS,
            "TestBundlePath": f"__TESTROOT__/{result.tests.name}",
            "IsUITestBundle": True,
            "UITargetAppPath": f"__TESTROOT__/{result.app.name}",
            "UITargetAppBundleIdentifier": APP_ID,
        },
    }
    result.xctestrun.write_bytes(plistlib.dumps(plan))
    return result


def _compile(bundle: Path, sdk: Path, arch: str, runtime_version: str) -> None:
    clang = shutil.which("clang-21") or "/usr/lib/llvm-21/bin/clang-21"
    linker = shutil.which("ld64.lld-21") or shutil.which("ld64.lld") or "/usr/lib/llvm-21/bin/ld64.lld"
    developer = sdk.parent.parent / "Library"
    source = bundle.parent / f"{bundle.stem}.m"
    obj = source.with_suffix(".o")
    search = [
        f"-F{developer / 'Frameworks'}",
        f"-F{developer / 'PrivateFrameworks'}",
    ]
    subframeworks = sdk / "System/Library/SubFrameworks"
    if subframeworks.is_dir():
        search.append(f"-F{subframeworks}")
    subprocess.run(
        [
            clang,
            f"--target={arch}-apple-ios{MIN_IOS}-simulator",
            "-isysroot",
            sdk,
            "-fobjc-arc",
            "-fblocks",
            "-O2",
            "-Wall",
            "-Werror",
            "-Wno-deprecated-declarations",
            *search,
            "-c",
            source,
            "-o",
            obj,
        ],
        check=True,
    )
    frameworks = ["-framework", "UIKit"]
    if bundle.suffix == ".xctest":
        frameworks = ["-bundle", "-framework", "XCTest", "-framework", "XCUIAutomation"]
    subprocess.run(
        [
            linker,
            "-arch",
            arch,
            "-platform_version",
            "ios-simulator",
            MIN_IOS,
            runtime_version,
            "-syslibroot",
            sdk,
            *search,
            *frameworks,
            "-framework",
            "Foundation",
            "-lobjc",
            "-lSystem",
            "-adhoc_codesign",
            "-o",
            bundle / bundle.stem,
            obj,
        ],
        check=True,
    )
    obj.unlink()


def build_native_phone_fixtures(
    sdk_root: Path, out_dir: Path, runtime_version: str = "26.5", *, arch: str = "x86_64"
) -> NativePhoneFixtures:
    """Compile only the generated sources. The supplied Simulator SDK is read-only."""
    if arch not in ("x86_64", "arm64"):
        raise ValueError(f"Unsupported simulator architecture: {arch}")
    if not sdk_root.is_dir():
        raise FileNotFoundError(f"Missing Simulator SDK at {sdk_root}")
    result = write_fixtures(out_dir)
    for bundle in (result.app, result.tests):
        _compile(bundle, sdk_root.absolute(), arch, runtime_version)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk-root", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--arch", choices=("x86_64", "arm64"), default="x86_64")
    args = parser.parse_args()
    build_native_phone_fixtures(args.sdk_root, args.out_dir, arch=args.arch)
