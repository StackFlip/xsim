//! Staging fixtures shared by the CLI suite and hosted watchdog tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{simctl, test_support};
use simctl::execute::{SimctlContext, SimctlOutcome};
use simctl::store::{DeviceSet, StoredDevice, save_device_set};
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;

pub(super) fn fresh_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/xxct-{label}-{}-{nanos}", std::process::id()));
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

pub(super) fn make_ctx(root: &Path) -> SimctlContext {
    let paths = XsimPaths {
        apple_store: root.join("apple"),
        runtimes_dir: root.join("runtimes"),
        state_dir: root.join("state"),
    };
    assert!(fs::create_dir_all(&paths.apple_store).is_ok());
    assert!(fs::create_dir_all(&paths.runtimes_dir).is_ok());
    assert!(fs::create_dir_all(&paths.state_dir).is_ok());
    SimctlContext {
        paths,
        engine: ContainerEngine::Podman,
        env_vars: BTreeMap::new(),
        stdin_bytes: None,
    }
}

pub(super) fn seed_pool_devices(ctx: &SimctlContext, d1: &str, d2: &str) {
    seed_devices(ctx, &[d1, d2]);
}

pub(super) fn seed_devices(ctx: &SimctlContext, ids: &[&str]) {
    let set = DeviceSet {
        devices: ids
            .iter()
            .zip(1_u64..)
            .map(|(&udid, number)| StoredDevice {
                udid: udid.to_owned(),
                name: format!("PoolPhone{number}"),
                device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-16"
                    .to_owned(),
                runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
                created_at_epoch_s: number,
                last_booted_at: None,
            })
            .collect(),
        ..DeviceSet::default()
    };
    assert!(save_device_set(&ctx.paths, &set).is_ok());
}

pub(super) fn staged_context(root: &Path) -> std::io::Result<SimctlContext> {
    let mut ctx = make_ctx(root);
    ctx.engine = ContainerEngine::Docker;
    seed_pool_devices(&ctx, "D", "E");
    fs::create_dir_all(ctx.paths.state_dir.join("devices/D/session/device/data"))?;
    let dev = &ctx.paths.apple_store;
    for name in ["XCTest", "XCUIAutomation", "Testing"] {
        fs::create_dir_all(dev.join(format!("Library/Frameworks/{name}.framework")))?;
    }
    for name in [
        "XCTestCore",
        "XCTAutomationSupport",
        "XCTestSupport",
        "XCUnit",
        "ResultDataPublisher",
    ] {
        fs::create_dir_all(dev.join(format!("Library/PrivateFrameworks/{name}.framework")))?;
    }
    for name in [
        "libXCTestBundleInject",
        "libXCTestSwiftSupport",
        "lib_TestingInterop",
    ] {
        fs::create_dir_all(dev.join("usr/lib"))?;
        fs::write(dev.join(format!("usr/lib/{name}.dylib")), [])?;
    }
    fs::create_dir_all(dev.join("usr/bin"))?;
    fs::write(dev.join("usr/bin/xctest"), [])?;
    Ok(ctx)
}

pub(super) fn run_staged_fixture(
    ctx: &SimctlContext,
    root: &Path,
    script: &str,
    extra: &[&str],
    run_cmd: impl FnOnce(&SimctlContext, &[&str]) -> SimctlOutcome,
) -> std::io::Result<SimctlOutcome> {
    let bin = root.join("xsim");
    fs::write(
        &bin,
        format!(
            "#!/bin/sh\nset -eu\ncd \"$XSIM_STATE_DIR\"\nbase=devices/D/session/device/data/tmp\n{script}\n"
        ),
    )?;
    test_support::make_executable(&bin)?;
    let plan = root.join("plan.xctestrun");
    let result = root.join("result.xcresult");
    let junit = root.join("result.xml");
    let mut args = vec![
        "xctest",
        "run",
        "D",
        "--xctestrun",
        plan.to_str().unwrap_or_default(),
        "--xsim-bin",
        bin.to_str().unwrap_or_default(),
        "--sdk-root",
        ctx.paths.apple_store.to_str().unwrap_or_default(),
        "--result-bundle",
        result.to_str().unwrap_or_default(),
        "--junit",
        junit.to_str().unwrap_or_default(),
        "--json",
    ];
    args.extend_from_slice(extra);
    let run = run_cmd(ctx, &args);
    let tmp = ctx
        .paths
        .state_dir
        .join("devices/D/session/device/data/tmp");
    assert_eq!(tmp.read_dir()?.count(), 0, "{}", run.stderr);
    Ok(run)
}

pub(super) fn hosted_fixture(root: &Path) -> std::io::Result<SimctlContext> {
    let ctx = staged_context(root)?;
    fs::create_dir_all(root.join("Host.app/PlugIns/HostTests.xctest"))?;
    fs::write(root.join("Host.app/Host"), [])?;
    fs::write(
        root.join("Host.app/Info.plist"),
        "<plist><dict><key>CFBundleIdentifier</key><string>dev.test.Host</string><key>CFBundleExecutable</key><string>Host</string></dict></plist>",
    )?;
    fs::write(
        root.join("plan.xctestrun"),
        r"<plist><dict><key>HostTests</key><dict>
    <key>TestHostPath</key><string>Host.app</string>
    <key>TestBundlePath</key><string>__TESTHOST__/PlugIns/HostTests.xctest</string></dict></dict></plist>",
    )?;
    Ok(ctx)
}
