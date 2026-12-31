#![cfg(test)]
#![forbid(unsafe_code)]
//! Offline device state, guest command and input socket coverage.

#[path = "../../xsim-runtime/src/test_support.rs"]
mod test_support;

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_simctl::execute::{SimctlContext, SimctlOutcome, execute_simctl};
use xsim_simctl::store::{
    DeviceSet, SessionRecord, StoredDevice, device_layout, load_device_set, save_device_set,
    save_session_record,
};
use xsim_simctl::template::{capture_template, list_templates, templates_root};
use xsim_simctl::{EXIT_INVALID_STATE, EXIT_UNSUPPORTED, parse_simctl_args};

const ID: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
const APP: &str = "Containers/Bundle/Application/UUID/Sample.app";
const DOC: &str = "Containers/Data/Application/dev.test.Sample/Documents/item";
static SERIAL: AtomicU64 = AtomicU64::new(0);

fn temp() -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/xs-h2-{}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).unwrap();
    root
}

fn fixture(root: &Path) -> SimctlContext {
    let paths = XsimPaths {
        state_dir: root.join("state"),
        apple_store: root.join("apple"),
        runtimes_dir: root.join("runtimes"),
    };
    let mut set = DeviceSet::default();
    set.devices.push(StoredDevice {
        udid: ID.to_owned(),
        name: "Phone".to_owned(),
        device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
        runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
        created_at_epoch_s: 1,
        last_booted_at: None,
    });
    save_device_set(&paths, &set).unwrap();
    fs::create_dir_all(device_layout(&paths, ID).data_dir).unwrap();
    fs::create_dir_all(&paths.runtimes_dir).unwrap();
    SimctlContext {
        paths,
        engine: ContainerEngine::Docker,
        env_vars: std::collections::BTreeMap::new(),
        stdin_bytes: None,
    }
}

fn argv(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn run(ctx: &SimctlContext, line: &str) -> SimctlOutcome {
    execute_simctl(&parse_simctl_args(&argv(line)).unwrap(), ctx)
}

fn ok(ctx: &SimctlContext, line: &str) -> String {
    let out = run(ctx, line);
    assert_eq!(out.exit_code, 0, "{line}: {}", out.stderr);
    assert_eq!(out.stderr, "");
    out.stdout
}

fn json_ok(ctx: &SimctlContext, line: &str) -> Value {
    serde_json::from_str(&ok(ctx, line)).unwrap()
}

#[test]
fn invalid_names_flags_and_settings_are_rejected() {
    for name in ["", ".", "..", "a/b", "a b", "ç", &"a".repeat(65)] {
        let mut args = argv("snapshot delete");
        args.push(name.to_owned());
        assert!(parse_simctl_args(&args).is_err());
    }
    for name in ["abc-DEF_012.3", ".hidden", &"a".repeat(64)] {
        assert!(parse_simctl_args(&argv(&format!("snapshot delete {name}"))).is_ok());
    }
    for line in [
        "snapshot save d",
        "snapshot list --force",
        "snapshot restore d n --force",
        "snapshot delete a b",
        "snapshot save d n --bad",
        "preset d unknown",
        "preset d --appearance gray",
        "preset d --timezone ../tmp",
        "preset d --timezone --json",
        "preset d --locale /",
        "preset d --status-bar-time 25:30",
        "preset d --status-bar-time 9:60",
        "preset d --content-size increment",
        "preset d --grant camera",
        "preset d --grant :a",
        "preset d --reset-privacy --json",
        "preset d --location NaN,1",
        "preset d --location 1,181",
        "ui d button off",
        "ui d button home --hold-ms -1",
        "ui d gesture swipe --from 1,1",
        "ui d gesture swipe --from 0,0 --to 2,2 --normalized",
        "ui d text abc --mode quick",
        "ui d gesture back --normalized",
        "ui d gesture swipe --from 1,1 --to 0,NaN",
    ] {
        assert!(parse_simctl_args(&argv(line)).is_err(), "{line}");
    }
}

fn seed_data(data: &Path) {
    fs::create_dir_all(data.join(APP)).unwrap();
    let mut dict = plist::Dictionary::new();
    dict.insert("CFBundleIdentifier".into(), "dev.test.Sample".into());
    plist::Value::Dictionary(dict)
        .to_file_binary(data.join(APP).join("Info.plist"))
        .unwrap();
    for file in [
        DOC,
        "Library/MobileInstallation/db",
        "Library/Keychains/key",
        "Library/Preferences/prefs",
        "Media/DCIM/photo",
        "tmp/junk",
        "Library/Logs/log",
        "Library/Logs/DiagnosticReports/old.ips",
        "Library/PosterKit/readonly/item",
        "Containers/Data/Application/dev.test.Sample/tmp/keep",
    ] {
        let path = data.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"original").unwrap();
    }
    fs::set_permissions(
        data.join("Library/PosterKit/readonly"),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
}

#[test]
fn snapshot_keeps_apps_and_independent_user_data_after_repeated_uninstalls() {
    let root = temp();
    let ctx = fixture(&root);
    let data = device_layout(&ctx.paths, ID).data_dir;
    seed_data(&data);
    assert_eq!(run(&ctx, "preset Phone").exit_code, EXIT_INVALID_STATE);
    let meta = json_ok(&ctx, "snapshot save Phone clean -j");
    assert_eq!(meta["schema_version"], 1);
    assert_eq!(meta["source_udid"], ID);
    assert_eq!(meta["installed_apps"], json!(["dev.test.Sample"]));
    assert_eq!(json_ok(&ctx, "snapshot list --json"), json!([meta]));
    assert_ne!(run(&ctx, "snapshot save Phone clean").exit_code, 0);
    ok(&ctx, "snapshot save Phone clean --force");
    let copy = ctx.paths.state_dir.join("snapshots/clean/data");
    for junk in [
        "tmp/junk",
        "Library/Logs/log",
        "Library/Logs/DiagnosticReports/old.ips",
    ] {
        assert!(data.join(junk).is_file());
        assert!(!copy.join(junk).exists());
    }
    assert!(copy.join("Library/Logs/DiagnosticReports").is_dir());
    for _ in 0..2 {
        fs::write(data.join(DOC), "changed").unwrap();
        assert_eq!(fs::read(copy.join(DOC)).unwrap(), b"original");
        ok(&ctx, "uninstall Phone dev.test.Sample");
        assert!(!data.join(APP).exists());
        assert!(!data.join(DOC).exists());
        fs::write(data.join("stale"), "stale").unwrap();
        ok(&ctx, "snapshot restore Phone clean --json");
        assert!(!data.join("stale").exists());
        assert!(data.join(APP).join("Info.plist").is_file());
        assert!(data.join("Library/Logs/DiagnosticReports").is_dir());
        assert!(!data.join("Library/Logs/DiagnosticReports/old.ips").exists());
        assert!(!data.join("Library/Logs/log").exists());
        for file in [
            DOC,
            "Library/MobileInstallation/db",
            "Library/Keychains/key",
            "Library/Preferences/prefs",
            "Media/DCIM/photo",
            "Library/PosterKit/readonly/item",
            "Containers/Data/Application/dev.test.Sample/tmp/keep",
        ] {
            assert_eq!(fs::read(data.join(file)).unwrap(), b"original");
        }
    }
    ok(&ctx, "snapshot delete clean -j");
    assert_eq!(json_ok(&ctx, "snapshot list --json"), json!([]));
    xsim_simctl::session::remove_dir_tree(&root, ctx.engine).unwrap();
}

#[test]
fn failed_force_and_incompatible_restore_keep_previous_trees() {
    let root = temp();
    let ctx = fixture(&root);
    let data = device_layout(&ctx.paths, ID).data_dir;
    fs::write(data.join("file"), "saved").unwrap();
    let meta = json_ok(&ctx, "snapshot save Phone s -j");
    let snapshot = ctx.paths.state_dir.join("snapshots/s");
    fs::write(data.join("file"), "live").unwrap();
    symlink(&data, data.join("tmp")).unwrap();
    assert_ne!(run(&ctx, "snapshot save Phone s --force").exit_code, 0);
    assert_eq!(fs::read(snapshot.join("data/file")).unwrap(), b"saved");
    for (field, bad) in [
        ("engine", json!("podman")),
        ("runtime_identifier", json!("other")),
        ("device_type_identifier", json!("other")),
        ("name", json!("other")),
        ("schema_version", json!(2)),
    ] {
        let mut changed = meta.clone();
        changed[field] = bad;
        fs::write(snapshot.join("snapshot.json"), changed.to_string()).unwrap();
        assert_ne!(run(&ctx, "snapshot restore Phone s").exit_code, 0);
        assert_eq!(fs::read(data.join("file")).unwrap(), b"live");
    }
    fs::remove_dir_all(root).unwrap();
}

fn mock_serve(root: &Path) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(root.join("serve.sock")).unwrap();
    let file = root.join("input");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut socket = stream.unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let input = line.starts_with("POST /input ");
            let mut len = 0;
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some(raw) = line.strip_prefix("Content-Length: ") {
                    len = raw.trim().parse().unwrap();
                }
            }
            if input {
                let mut bytes = vec![0; len];
                reader.read_exact(&mut bytes).unwrap();
                fs::write(&file, bytes).unwrap();
            }
            let body = r#"{"ok":true,"frames_received":1,"input_connected":true}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if let Err(err) = socket.write_all(response.as_bytes()) {
                assert!(
                    matches!(
                        err.kind(),
                        ErrorKind::BrokenPipe
                            | ErrorKind::ConnectionReset
                            | ErrorKind::UnexpectedEof
                    ),
                    "mock response failed: {err}"
                );
            }
        }
    })
}

fn live_fixture(root: &Path, ctx: &SimctlContext) {
    let prep = ctx.paths.runtimes_dir.join("ios");
    fs::create_dir_all(prep.join("bridges")).unwrap();
    fs::write(prep.join("bridges/xsim-appctl"), "").unwrap();
    let manifest = json!({"schema":"xsim-prepared-runtime-v1","engine":"docker","image":"mock",
        "runtime_root":root,"runtime_version":"26.5","runtime_build":"23F77",
        "coresim":{"coresim_root":root,"device_type_name":"iPhone 17e"},
        "catalog":{"catalog_sha256":"hash","entitlements_sha256":"hash"},"overlay":{"overlay_dir":root}});
    fs::write(prep.join("prepared-manifest.json"), manifest.to_string()).unwrap();
    let layout = device_layout(&ctx.paths, ID);
    let env = json!({"sim_label":"mock","overlay_darwin":"/overlay","helpers_darwin":"/helpers",
        "liblaunch_sim":"lib","data_darwin":"/data","logs_darwin":"/logs","env":{}});
    fs::write(layout.session_dir.join("spawn-env.json"), env.to_string()).unwrap();
    let rec = SessionRecord {
        udid: ID.to_owned(),
        engine: "docker".to_owned(),
        container_name: "mock".to_owned(),
        gpud_pid: None,
        serve_pid: None,
        serve_starttime: None,
        power_pid: None,
        container_pid: None,
        container_starttime: None,
        cgroup_freeze_path: None,
        standby: false,
        socket_dir: root.to_owned(),
        session_dir: layout.session_dir,
    };
    save_session_record(&ctx.paths, &rec).unwrap();
}

fn appctl_calls(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once("/xsim-appctl "))
        .map(|(_, args)| args.split_once(" -- ").unwrap().0.to_owned())
        .collect()
}

fn check_missing_bridge(ctx: &SimctlContext) {
    let bridge = ctx.paths.runtimes_dir.join("ios/bridges/xsim-appctl");
    fs::remove_file(&bridge).unwrap();
    for (preset, standalone, label) in [
        ("preset Phone --json", "keychain Phone reset", "keychain"),
        (
            "preset Phone --no-reset-keychain",
            "ui Phone locale en_US",
            "ui",
        ),
    ] {
        let failed = run(ctx, preset);
        assert_eq!(failed, run(ctx, standalone));
        assert_eq!(failed.exit_code, EXIT_UNSUPPORTED);
        assert_eq!(failed.stdout, "");
        assert_eq!(
            failed.stderr,
            format!("simctl {label}: in-guest appctl bridge is unavailable\n")
        );
    }
    // Starting the program without SpringBoard would report success for an app that never shows.
    let launched = run(ctx, "launch Phone com.apple.Preferences");
    assert_eq!(launched.exit_code, EXIT_UNSUPPORTED);
    assert_eq!(launched.stdout, "");
    assert_eq!(
        launched.stderr,
        "simctl launch com.apple.Preferences: in-guest appctl bridge is unavailable\n"
    );
    let data = device_layout(&ctx.paths, ID).data_dir;
    assert!(
        !data
            .join("Library/Preferences/.GlobalPreferences.plist")
            .exists()
    );
    fs::write(bridge, "").unwrap();
}

fn check_preset_parity(ctx: &SimctlContext, root: &Path) {
    let calls = root.join("calls");
    let inspections = root.join("inspections");
    fs::write(&calls, "").unwrap();
    fs::write(&inspections, "").unwrap();
    let text = ok(
        ctx,
        "preset Phone --reset-privacy all --reset-privacy camera \
        --grant camera:dev.test.Sample --grant camera:dev.test.Sample",
    );
    assert_eq!(
        text,
        format!("Applied ci-default to {ID} (en_US, UTC, light, large)\n")
    );
    // One inspection to resolve the session and one for the timezone command.
    assert_eq!(fs::read_to_string(inspections).unwrap().lines().count(), 2);
    let preset = appctl_calls(&calls);
    fs::write(&calls, "").unwrap();
    let standalone = [
        "keychain Phone reset",
        "ui Phone locale en_US",
        "ui Phone appearance light",
        "ui Phone content_size large",
        "status_bar Phone override --time 9:41 --wifiMode active --cellularMode active \
         --batteryState charged --wifiBars 3 --cellularBars 4 --batteryLevel 100",
        "location Phone clear",
        "privacy Phone reset all",
        "privacy Phone reset camera",
        "privacy Phone grant camera dev.test.Sample",
        "privacy Phone grant camera dev.test.Sample",
    ];
    for line in standalone {
        assert_eq!(ok(ctx, line), "");
    }
    assert_eq!(preset.len(), standalone.len());
    assert_eq!(preset, appctl_calls(&calls));
    fs::write(calls, "").unwrap();
}

fn check_presets(ctx: &SimctlContext, root: &Path) {
    let log = root.join("calls");
    let clean = json_ok(ctx, "preset apply Phone ci-clean --json");
    assert_eq!(clean["ok"], true);
    assert_eq!(clean["preset"], "ci-clean");
    assert_eq!(clean["appearance"], "light");
    assert_eq!(clean["status_bar_time"], "9:41");
    fs::write(&log, "").unwrap();
    let direct_clean = json_ok(ctx, "preset Phone ci-clean --json");
    assert_eq!(direct_clean["preset"], "ci-clean");
    assert_eq!(direct_clean["appearance"], "light");
    fs::write(&log, "").unwrap();
    let default = json_ok(ctx, "preset booted --json");
    assert_eq!(
        default,
        json!({
            "ok":true, "udid":ID, "preset":"ci-default", "locale":"en_US",
            "timezone":"UTC", "appearance":"light", "content_size":"large",
            "status_bar_time":"9:41", "location":"clear", "reset_keychain":true,
            "reset_privacy":[], "grants":[]
        })
    );
    let calls = fs::read_to_string(&log).unwrap();
    let mut tail = calls.as_str();
    for expected in [
        "keychain-reset",
        "ui-locale en_US",
        "/private/var/db/timezone/localtime",
        "/var/db/timezone/localtime",
        "/private/etc/localtime",
        "ui-appearance light",
        "ui-content-size large",
        "status-bar-override --time 9:41",
        "--wifiMode active",
        "--wifiBars 3",
        "--cellularMode active",
        "--cellularBars 4",
        "--batteryState charged",
        "--batteryLevel 100",
        "location-clear",
    ] {
        tail = tail
            .split_once(expected)
            .unwrap_or_else(|| panic!("missing {expected}: {calls}"))
            .1;
    }
    check_dark_and_failed_presets(ctx, root);
}

fn check_dark_and_failed_presets(ctx: &SimctlContext, root: &Path) {
    let log = root.join("calls");
    fs::write(&log, "").unwrap();
    let dark = json_ok(
        ctx,
        "preset Phone dark-ci --no-reset-keychain --no-status-bar --locale fr_CA --timezone Asia/Tokyo --content-size small --location 12,-45 --grant camera:dev.test.Sample --reset-privacy all -j",
    );
    assert_eq!(dark["appearance"], "dark");
    let cfg = device_layout(&ctx.paths, ID)
        .device_dir
        .join("xsim-preset.json");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(cfg).unwrap()).unwrap(),
        json!({"timezone":"Asia/Tokyo"})
    );
    let calls = fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("keychain-reset") && !calls.contains("status-bar"));
    assert!(calls.contains("ui-locale fr_CA") && calls.contains("ui-content-size small"));
    assert!(calls.contains("location-set 12 -45"));
    assert!(
        calls
            .split_once("privacy reset all")
            .unwrap()
            .1
            .contains("privacy grant camera dev.test.Sample")
    );
    fs::write(&log, "").unwrap();
    fs::write(root.join("fail"), "").unwrap();
    let failed = run(ctx, "preset Phone --json");
    assert_eq!(failed, run(ctx, "ui Phone appearance light"));
    assert_eq!(failed.exit_code, 17);
    assert_eq!(failed.stdout, "");
    assert!(!fs::read_to_string(log).unwrap().contains("location-clear"));
}

fn check_inputs(ctx: &SimctlContext, root: &Path) {
    for (line, expected) in [
        (
            "ui Phone button home",
            json!({"type":"button","button":"home"}),
        ),
        (
            "ui Phone button lock",
            json!({"type":"button","button":"lock"}),
        ),
        (
            "ui Phone button volume-up",
            json!({"type":"button","button":"volume-up"}),
        ),
        (
            "ui Phone button volume-down",
            json!({"type":"button","button":"volume-down"}),
        ),
        (
            "ui Phone button volume-down --hold-ms 750",
            json!({"type":"button","button":"volume-down","hold_ms":750}),
        ),
        (
            "ui Phone gesture app-switcher",
            json!({"type":"gesture","gesture":"app-switcher"}),
        ),
        (
            "ui Phone gesture swipe --from 0.1,1 --to 0.1,0.2 --normalized --duration-ms 90 --hold-ms 55",
            json!({"type":"swipe","from_x":0.1,"from_y":1.0,"to_x":0.1,"to_y":0.2,"normalized":true,"duration_ms":90,"hold_ms":55}),
        ),
        (
            "ui Phone text été --mode paste",
            json!({"type":"text","text":"été","mode":"paste"}),
        ),
    ] {
        assert_eq!(ok(ctx, line), "");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(root.join("input")).unwrap()).unwrap(),
            expected
        );
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "read the isolated child test's mock engine directory"
)]
fn mock_engine_and_input() {
    let Some(dir) = std::env::var_os("XSIM_H2_MOCK_DIR") else {
        let root = temp();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "mock_engine_and_input", "--nocapture"])
            .env("XSIM_H2_MOCK_DIR", &root)
            .env("PATH", &root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        fs::remove_dir_all(root).unwrap();
        return;
    };
    let root = Path::new(&dir);
    let ctx = fixture(root);
    let script = root.join("docker");
    fs::write(
        &script,
        r#"#!/bin/sh
set -eu
cd "$XSIM_H2_MOCK_DIR"
case "$1" in
    inspect) echo inspect >> inspections
             if test -f paused; then echo 'true|true'; else echo 'true|false'; fi ;;
    exec) echo "$*" >> calls
          case "$*" in *ui-appearance*) if test -f fail; then exit 17; fi ;; esac ;;
    unshare) echo "$*" >> clones
             shift; test "$1 $2 $3" = "cp -a --reflink=auto"
             exec /bin/cp -a --reflink=auto "$4" "$5" ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    test_support::make_executable(&script).unwrap();
    symlink(&script, root.join("podman")).unwrap();
    let mut podman = ctx.clone();
    podman.engine = ContainerEngine::Podman;
    fs::write(
        device_layout(&ctx.paths, ID).data_dir.join("file"),
        "original",
    )
    .unwrap();
    ok(&podman, "snapshot save Phone pod");
    ok(&podman, "snapshot restore Phone pod");
    let clones = fs::read_to_string(root.join("clones")).unwrap();
    assert_eq!(clones.matches("unshare cp -a --reflink=auto").count(), 2);
    live_fixture(root, &ctx);
    let server = mock_serve(root);
    check_inputs(&ctx, root);
    check_missing_bridge(&ctx);
    check_preset_parity(&ctx, root);
    check_presets(&ctx, root);
    check_active_state_errors(&ctx, root);
    drop(std::os::unix::net::UnixStream::connect(root.join("serve.sock")).unwrap());
    server.join().unwrap();
}

fn check_active_state_errors(ctx: &SimctlContext, root: &Path) {
    for paused in [false, true] {
        if paused {
            fs::write(root.join("paused"), "").unwrap();
            assert_eq!(run(ctx, "preset Phone").exit_code, EXIT_INVALID_STATE);
            assert_eq!(
                run(ctx, "ui Phone locale").stderr,
                "simctl ui locale: session unavailable\n"
            );
            assert_eq!(
                run(ctx, "keychain Phone reset").stderr.lines().last(),
                Some("Unable to lookup in current state: Standby")
            );
        }
        for action in ["save", "restore"] {
            assert_eq!(
                run(ctx, &format!("snapshot {action} Phone name")).exit_code,
                EXIT_INVALID_STATE
            );
        }
    }
}

#[test]
fn concurrent_saves_publish_one_complete_snapshot() {
    let root = temp();
    let ctx = fixture(&root);
    let data = device_layout(&ctx.paths, ID).data_dir;
    fs::write(data.join("file"), "retained").unwrap();
    let barrier = std::sync::Barrier::new(2);
    let mut results = thread::scope(|scope| {
        let save = || {
            barrier.wait();
            run(&ctx, "snapshot save Phone same").exit_code
        };
        let one = scope.spawn(save);
        let two = scope.spawn(save);
        [one.join().unwrap(), two.join().unwrap()]
    });
    results.sort_unstable();
    assert_eq!(results, [0, 1]);
    assert_eq!(ok(&ctx, "snapshot list"), "same\n");
    fs::remove_file(data.join("file")).unwrap();
    ok(&ctx, "snapshot restore Phone same");
    assert_eq!(fs::read(data.join("file")).unwrap(), b"retained");
    fs::remove_dir_all(root).unwrap();
}

fn wait_for_lock_waiter(dir: &Path) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed().as_secs() < 3 {
        if fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .filter(|path| path == dir)
            .count()
            >= 2
        {
            return true;
        }
        thread::sleep(std::time::Duration::from_millis(1));
    }
    false
}

fn migrated_device(ctx: &SimctlContext) -> StoredDevice {
    let data = device_layout(&ctx.paths, ID).data_dir;
    fs::create_dir_all(data.join("Library/Preferences")).unwrap();
    fs::write(
        data.join("Library/Preferences/com.apple.migration.plist"),
        "done",
    )
    .unwrap();
    load_device_set(&ctx.paths).unwrap().devices.remove(0)
}

#[test]
fn template_replacement_preserves_previous_data_until_publication() {
    let root = temp();
    let ctx = fixture(&root);
    let dev = migrated_device(&ctx);
    let data = device_layout(&ctx.paths, ID).data_dir;
    let capture = |sha: &str| capture_template(&ctx.paths, ctx.engine, &dev, Some(sha.to_owned()));
    fs::write(data.join("value"), "original").unwrap();
    let original = capture("old").unwrap();
    let templates = templates_root(&ctx.paths);
    let backup = templates.join(format!(".previous-{}-{}", original.key, std::process::id()));
    let stage = templates.join(format!(".staging-{}-{}", original.key, std::process::id()));
    fs::write(data.join("value"), "updated").unwrap();

    // A previous recovery tree must never be overwritten or discarded.
    fs::create_dir(&backup).unwrap();
    fs::write(backup.join("keep"), "recovery").unwrap();
    assert!(capture("new").is_err());
    assert_eq!(
        fs::read(original.data_dir.join("value")).unwrap(),
        b"original"
    );
    assert_eq!(fs::read(backup.join("keep")).unwrap(), b"recovery");
    assert_eq!(list_templates(&ctx.paths).unwrap(), [original]);
    assert!(!stage.exists());

    fs::remove_dir_all(&backup).unwrap();
    let replacement = capture("new").unwrap();
    assert_eq!(
        fs::read(replacement.data_dir.join("value")).unwrap(),
        b"updated"
    );
    assert_eq!(list_templates(&ctx.paths).unwrap(), [replacement]);
    assert!(!backup.exists() && !stage.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn template_listing_waits_for_publication_even_between_renames() {
    let root = temp();
    let ctx = fixture(&root);
    let dev = migrated_device(&ctx);
    let entry = capture_template(&ctx.paths, ctx.engine, &dev, None).unwrap();
    let templates = templates_root(&ctx.paths);
    let lock = templates.join(format!(".{}.lock", entry.key));
    let guard = fs::File::open(&lock).unwrap();
    guard.lock().unwrap();
    let path = templates.join(&entry.key);
    let previous = templates.join(format!(".previous-{}-{}", entry.key, std::process::id()));
    fs::rename(&path, &previous).unwrap();
    thread::scope(|scope| {
        let reader = scope.spawn(|| list_templates(&ctx.paths));
        let waiting = wait_for_lock_waiter(&lock);
        fs::rename(&previous, &path).unwrap();
        drop(guard);
        assert!(waiting);
        assert_eq!(reader.join().unwrap().unwrap(), [entry]);
    });
    fs::remove_dir_all(root).unwrap();
}

fn mark_live(ctx: &SimctlContext, root: &Path) {
    let pid = std::process::id();
    let freeze = root.join("cgroup.freeze");
    fs::write(&freeze, "0").unwrap();
    // An engine that doesn't answer, so no test asks a real one to stop something.
    let engine = root.join("missing-engine");
    let rec: SessionRecord = serde_json::from_value(json!({
        "udid": ID, "engine": engine, "container_name":"mock",
        "session_dir":device_layout(&ctx.paths,ID).session_dir, "socket_dir": root,
        "container_pid":pid, "container_starttime":xsim_simctl::session::read_proc_starttime(pid),
        "cgroup_freeze_path":freeze,
    }))
    .unwrap();
    save_session_record(&ctx.paths, &rec).unwrap();
}

#[test]
fn bulk_preflight_leaves_first_device_intact_on_busy_or_live_second_device() {
    let root = temp();
    let ctx = fixture(&root);
    let second = device_layout(&ctx.paths, ID);
    let first_id = ok(&ctx, "clone Phone First");
    let first = device_layout(&ctx.paths, first_id.trim());
    let marker = first.data_dir.join("keep");
    fs::write(&marker, "untouched").unwrap();
    let mut set = load_device_set(&ctx.paths).unwrap();
    set.devices.reverse();
    save_device_set(&ctx.paths, &set).unwrap();
    let server = mock_serve(&root);
    for busy in [true, false] {
        let guard = fs::File::open(&second.device_dir).unwrap();
        if busy {
            guard.lock_shared().unwrap();
        } else {
            mark_live(&ctx, &root);
        }
        for line in [
            "erase all",
            "delete all",
            "delete unavailable",
            "erase Phone",
            "delete Phone",
        ] {
            let out = run(&ctx, line);
            // `delete` stops a running device, which fails here: this test is its container.
            let expected = if busy || line.starts_with("erase") {
                EXIT_INVALID_STATE
            } else {
                1
            };
            assert_eq!(out.exit_code, expected, "{line}: {}", out.stderr);
            assert!(marker.is_file());
            assert_eq!(load_device_set(&ctx.paths).unwrap(), set);
            fs::File::open(&first.device_dir).unwrap().lock().unwrap();
        }
    }
    drop(std::os::unix::net::UnixStream::connect(root.join("serve.sock")).unwrap());
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn offline_mutations_recheck_state_after_waiting_for_boot() {
    let root = temp();
    let ctx = fixture(&root);
    let layout = device_layout(&ctx.paths, ID);
    let server = mock_serve(&root);
    for line in [
        "clone Phone Other",
        "install Phone missing.app",
        "uninstall Phone dev.test.Sample",
        "keychain Phone reset",
    ] {
        let guard = fs::File::open(&layout.device_dir).unwrap();
        guard.lock_shared().unwrap();
        let result = thread::scope(|scope| {
            let job = scope.spawn(|| run(&ctx, line));
            let waiting = wait_for_lock_waiter(&layout.device_dir);
            mark_live(&ctx, &root);
            drop(guard);
            assert!(waiting);
            job.join().unwrap()
        });
        assert_eq!(
            result.exit_code, EXIT_INVALID_STATE,
            "{line}: {}",
            result.stderr
        );
        fs::remove_file(&layout.session_json).unwrap();
    }
    assert_eq!(load_device_set(&ctx.paths).unwrap().devices.len(), 1);
    drop(std::os::unix::net::UnixStream::connect(root.join("serve.sock")).unwrap());
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn waiting_save_and_restore_do_not_block_listing_or_another_device() {
    let root = temp();
    let ctx = fixture(&root);
    ok(&ctx, "clone Phone Other");
    ok(&ctx, "snapshot save Phone clean");
    let dir = device_layout(&ctx.paths, ID).device_dir;
    for action in ["save", "restore"] {
        let guard = fs::File::open(&dir).unwrap();
        guard.lock_shared().unwrap();
        thread::scope(|scope| {
            let job = scope.spawn(|| run(&ctx, &format!("snapshot {action} Phone clean")));
            let waiting = wait_for_lock_waiter(&dir);
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = &ctx;
            scope.spawn(move || {
                let list = run(ctx, "snapshot list");
                let save = run(ctx, "snapshot save Other independent --force");
                tx.send((list, save)).unwrap();
            });
            let other = rx.recv_timeout(std::time::Duration::from_secs(3));
            drop(guard);
            assert!(waiting);
            let (list, save) = other.unwrap();
            assert_eq!(list.exit_code, 0);
            assert_eq!(save.exit_code, 0);
            assert_eq!(job.join().unwrap().exit_code, i32::from(action == "save"));
        });
    }
    let reader = fs::File::open(ctx.paths.state_dir.join("snapshots")).unwrap();
    reader.lock_shared().unwrap();
    thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = &ctx;
        scope.spawn(move || tx.send(run(ctx, "snapshot list")).unwrap());
        let list = rx.recv_timeout(std::time::Duration::from_secs(3));
        drop(reader);
        assert_eq!(list.unwrap().exit_code, 0);
    });
    fs::remove_dir_all(root).unwrap();
}
