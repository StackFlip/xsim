//! Integration tests for Stage I `simctl` verbs and Mac-reference fixtures.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_runtime::manifest::SpawnEnv;
use xsim_simctl::execute::{SimctlContext, SimctlOutcome, execute_simctl, refuse};
use xsim_simctl::session::read_proc_starttime;
use xsim_simctl::store::{
    DeviceSet, SessionRecord, StoredDevice, device_layout, load_device_set, save_device_set,
    save_session_record,
};
use xsim_simctl::{
    EXIT_INVALID_DEVICE, EXIT_INVALID_STATE, EXIT_OK, parse_simctl_args, simctl_command_reads_stdin,
};

fn fresh_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/xs-{label}-{}-{nanos}", std::process::id()));
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

fn make_ctx(root: &Path) -> SimctlContext {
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

fn run_cmd(ctx: &SimctlContext, args: &[&str]) -> SimctlOutcome {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let Ok(parsed) = parse_simctl_args(&owned) else {
        return SimctlOutcome {
            exit_code: -1,
            stdout: String::new(),
            stderr: format!("parse failed for {args:?}"),
            raw_stdout: None,
        };
    };
    execute_simctl(&parsed, ctx)
}

fn spawn_mock_serve_health(sock_path: &Path) -> (Arc<AtomicBool>, Option<thread::JoinHandle<()>>) {
    if let Some(parent) = sock_path.parent() {
        assert!(fs::create_dir_all(parent).is_ok());
    }
    drop(fs::remove_file(sock_path));
    let Ok(listener) = UnixListener::bind(sock_path) else {
        return (Arc::new(AtomicBool::new(true)), None);
    };
    assert!(listener.set_nonblocking(true).is_ok());
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = thread::spawn(move || serve_health_loop(&listener, &flag));
    (stop, Some(handle))
}

fn serve_health_loop(listener: &UnixListener, flag: &AtomicBool) {
    while !flag.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut buf = [0u8; 512];
                drop(stream.read(&mut buf));
                let body = r#"{"ok":true,"frames_received":0,"input_connected":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                drop(stream.write_all(resp.as_bytes()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn seed_booted_session(
    ctx: &SimctlContext,
    root: &Path,
    udid: &str,
) -> (Arc<AtomicBool>, Option<thread::JoinHandle<()>>, PathBuf) {
    let short_id = udid.get(..8).unwrap_or(udid);
    let sock_dir = root.join(format!("s-{short_id}"));
    let layout = device_layout(&ctx.paths, udid);
    assert!(fs::create_dir_all(&layout.session_dir).is_ok());
    assert!(fs::create_dir_all(&layout.data_dir).is_ok());
    let (stop, handle) = spawn_mock_serve_health(&sock_dir.join("serve.sock"));
    assert!(handle.is_some());
    let pid = std::process::id();
    let starttime = read_proc_starttime(pid);
    let rec = SessionRecord {
        udid: udid.to_owned(),
        engine: "podman".to_owned(),
        container_name: format!("xsim-test-{udid}"),
        gpud_pid: None,
        serve_pid: Some(pid),
        serve_starttime: starttime,
        power_pid: None,
        container_pid: Some(pid),
        container_starttime: starttime,
        cgroup_freeze_path: None,
        standby: false,
        socket_dir: sock_dir,
        session_dir: layout.session_dir.clone(),
    };
    assert!(save_session_record(&ctx.paths, &rec).is_ok());
    (stop, handle, layout.session_dir)
}

fn stop_mock_serve(stop: &AtomicBool, handle: Option<thread::JoinHandle<()>>) {
    stop.store(true, Ordering::Relaxed);
    if let Some(h) = handle {
        assert!(h.join().is_ok());
    }
}

fn write_mcm_metadata(dir: &Path, identifier: &str) {
    assert!(fs::create_dir_all(dir).is_ok());
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "MCMMetadataIdentifier".to_owned(),
        plist::Value::String(identifier.to_owned()),
    );
    let path = dir.join(".com.apple.mobile_container_manager.metadata.plist");
    assert!(plist::Value::Dictionary(dict).to_file_xml(path).is_ok());
}

fn seed_plist_app(app_dir: &Path, bundle_id: &str, name: &str, exec: &str, version: &str) {
    assert!(fs::create_dir_all(app_dir).is_ok());
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "CFBundleIdentifier".to_owned(),
        plist::Value::String(bundle_id.to_owned()),
    );
    dict.insert(
        "CFBundleName".to_owned(),
        plist::Value::String(name.to_owned()),
    );
    dict.insert(
        "CFBundleDisplayName".to_owned(),
        plist::Value::String(name.to_owned()),
    );
    dict.insert(
        "CFBundleExecutable".to_owned(),
        plist::Value::String(exec.to_owned()),
    );
    dict.insert(
        "CFBundleVersion".to_owned(),
        plist::Value::String(version.to_owned()),
    );
    assert!(
        plist::Value::Dictionary(dict)
            .to_file_xml(app_dir.join("Info.plist"))
            .is_ok()
    );
}

fn assert_json_keys_match(expected: &Value, actual: &Value) {
    if let (Some(exp_obj), Some(act_obj)) = (expected.as_object(), actual.as_object()) {
        for key in exp_obj.keys() {
            assert!(
                act_obj.contains_key(key),
                "missing expected JSON key '{key}' in {act_obj:?}"
            );
        }
    }
}

fn parse_json(raw: &str) -> Value {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Value::Null;
    };
    val
}

fn stored_dev(udid: &str, name: &str, dev_type: &str, runtime: &str) -> StoredDevice {
    StoredDevice {
        udid: udid.to_owned(),
        name: name.to_owned(),
        device_type_identifier: dev_type.to_owned(),
        runtime_identifier: runtime.to_owned(),
        created_at_epoch_s: 1,
        last_booted_at: None,
    }
}

#[test]
fn clone_copies_data_dir_and_rejects_booted_device() {
    let root = fresh_temp_dir("clone");
    let ctx = make_ctx(&root);
    let src_udid = "11111111-1111-4111-8111-111111111111";
    let mut src = stored_dev(
        src_udid,
        "SourcePhone",
        "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
        "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
    );
    src.last_booted_at = Some("99".to_owned());
    let set = DeviceSet {
        devices: vec![src],
        ..DeviceSet::default()
    };
    assert!(save_device_set(&ctx.paths, &set).is_ok());

    let src_prefs = device_layout(&ctx.paths, src_udid)
        .data_dir
        .join("Library/Preferences");
    assert!(fs::create_dir_all(&src_prefs).is_ok());
    assert!(fs::write(src_prefs.join("marker.txt"), "cloned-payload").is_ok());

    let cloned = run_cmd(&ctx, &["clone", src_udid, "ClonedPhone"]);
    assert_eq!(cloned.exit_code, EXIT_OK, "stderr: {}", cloned.stderr);
    let new_udid = cloned.stdout.trim();
    assert_ne!(new_udid, src_udid);
    assert_eq!(new_udid.len(), 36);
    let copied = device_layout(&ctx.paths, new_udid)
        .data_dir
        .join("Library/Preferences/marker.txt");
    assert_eq!(
        fs::read_to_string(copied).ok().as_deref(),
        Some("cloned-payload")
    );

    let (stop, handle, _) = seed_booted_session(&ctx, &root, src_udid);
    let booted_fail = run_cmd(&ctx, &["clone", src_udid, "FailBooted"]);
    stop_mock_serve(&stop, handle);
    assert_eq!(booted_fail.exit_code, EXIT_INVALID_STATE);
    assert!(booted_fail.stderr.contains("Booted"));
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn diagnose_takes_the_booted_devices_and_no_secret_settings() {
    let root = fresh_temp_dir("diagnose");
    let mut ctx = make_ctx(&root);
    for (key, value) in [
        ("XSIM_CI_PROFILE", "lavapipe-2x"),
        ("XSIM_SERVE_AUTH_TOKEN", "hunter2"),
        ("PASSWORD", "hunter2"),
    ] {
        ctx.env_vars.insert(key.to_owned(), value.to_owned());
    }
    let (on, off) = (
        "11111111-1111-4111-8111-111111111111",
        "22222222-2222-4222-8222-222222222222",
    );
    let set = DeviceSet {
        devices: [on, off]
            .map(|udid| {
                stored_dev(
                    udid,
                    "Phone",
                    "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
                    "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
                )
            })
            .to_vec(),
        ..DeviceSet::default()
    };
    assert!(save_device_set(&ctx.paths, &set).is_ok());
    for udid in [on, off] {
        let logs = device_layout(&ctx.paths, udid).logs_dir;
        assert!(fs::create_dir_all(&logs).is_ok());
        assert!(fs::write(logs.join("a.log"), udid).is_ok());
    }
    let mut number = 0;
    let mut diagnose = |ctx: &SimctlContext, extra: &[&str]| {
        number += 1;
        let out = root.join(format!("report{number}"));
        let output = format!("--output={}", out.display());
        let args = [&["diagnose", "--no-archive", &output], extra].concat();
        let outcome = run_cmd(ctx, &args);
        assert_eq!(outcome.exit_code, EXIT_OK, "stderr: {}", outcome.stderr);
        assert_eq!(outcome.stdout, format!("{}\n", out.display()));
        assert!(outcome.stderr.contains("before you share"));
        let has = |udid: &str| out.join(udid).join("logs/a.log").is_file();
        let facts = fs::read_to_string(out.join("host.txt")).unwrap_or_default();
        assert!(facts.contains("XSIM_CI_PROFILE=lavapipe-2x"), "{facts}");
        assert!(!facts.contains("hunter2"), "{facts}");
        assert!(out.join("list.json").is_file());
        (has(on), has(off))
    };
    assert_eq!(diagnose(&ctx, &[]), (true, true), "none is booted");
    assert_eq!(diagnose(&ctx, &["--udid", off]), (false, true));
    let (stop, handle, _) = seed_booted_session(&ctx, &root, on);
    assert_eq!(diagnose(&ctx, &[]), (true, false));
    assert_eq!(diagnose(&ctx, &["--all-logs"]), (true, true));
    let unknown = run_cmd(&ctx, &["diagnose", "--udid=nobody"]);
    assert_ne!(unknown.exit_code, EXIT_OK);
    stop_mock_serve(&stop, handle);
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn rename_changes_only_the_name_and_also_while_booted() {
    let root = fresh_temp_dir("rename");
    let ctx = make_ctx(&root);
    let (udid, other) = (
        "11111111-1111-4111-8111-111111111111",
        "22222222-2222-4222-8222-222222222222",
    );
    let phone = |udid: &str, name: &str| {
        stored_dev(
            udid,
            name,
            "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
            "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
        )
    };
    let set = DeviceSet {
        devices: vec![phone(udid, "Old Name"), phone(other, "Other")],
        ..DeviceSet::default()
    };
    assert!(save_device_set(&ctx.paths, &set).is_ok());
    let devices = || load_device_set(&ctx.paths).unwrap_or_default().devices;

    let renamed = run_cmd(&ctx, &["rename", "Old Name", "New Name"]);
    assert_eq!(renamed.exit_code, EXIT_OK, "stderr: {}", renamed.stderr);
    assert_eq!(renamed.stdout, "");
    assert_eq!(
        devices(),
        vec![phone(udid, "New Name"), phone(other, "Other")]
    );

    let (stop, handle, _) = seed_booted_session(&ctx, &root, udid);
    let booted = run_cmd(&ctx, &["rename", "booted", "Running"]);
    stop_mock_serve(&stop, handle);
    assert_eq!(booted.exit_code, EXIT_OK, "stderr: {}", booted.stderr);
    assert_eq!(devices().first().map(|d| d.name.as_str()), Some("Running"));

    let before = devices();
    assert_ne!(
        run_cmd(&ctx, &["rename", "Missing", "X"]).exit_code,
        EXIT_OK
    );
    assert_eq!(devices(), before);
    assert!(fs::remove_dir_all(&root).is_ok());
}

fn seed_pair_devices(ctx: &SimctlContext, watch: &str, p1: &str, p2: &str) {
    let set = DeviceSet {
        devices: vec![
            stored_dev(
                watch,
                "Apple Watch Series 10 (46mm)",
                "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm",
                "com.apple.CoreSimulator.SimRuntime.watchOS-26-5",
            ),
            stored_dev(
                p1,
                "iPhone 16",
                "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
                "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
            ),
            stored_dev(
                p2,
                "iPhone 16 Pro",
                "com.apple.CoreSimulator.SimDeviceType.iPhone-16-Pro",
                "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
            ),
        ],
        ..DeviceSet::default()
    };
    assert!(save_device_set(&ctx.paths, &set).is_ok());
}

fn verify_pairs_fixtures(ctx: &SimctlContext, pair1: &str) {
    let json_list = run_cmd(ctx, &["list", "pairs", "--json"]);
    assert_eq!(json_list.exit_code, EXIT_OK);
    let actual_json = parse_json(&json_list.stdout);
    let fixture_json = parse_json(include_str!("../fixtures/list_pairs.json"));
    let exp_pair = fixture_json
        .get("pairs")
        .and_then(Value::as_object)
        .and_then(|m| m.values().next());
    assert!(exp_pair.is_some());
    if let Some(exp) = exp_pair
        && let Some(act_pair) = actual_json.get("pairs").and_then(|p| p.get(pair1))
    {
        assert_json_keys_match(exp, act_pair);
        if let (Some(ew), Some(aw)) = (exp.get("watch"), act_pair.get("watch")) {
            assert_json_keys_match(ew, aw);
        }
        if let (Some(ep), Some(ap)) = (exp.get("phone"), act_pair.get("phone")) {
            assert_json_keys_match(ep, ap);
            assert_eq!(ap.get("state").and_then(Value::as_str), Some("Booted"));
        }
        assert_eq!(
            act_pair.get("state").and_then(Value::as_str),
            Some("(active, disconnected)")
        );
    } else {
        assert_eq!(
            actual_json.get("pairs").and_then(|p| p.get(pair1)),
            Some(&Value::Null)
        );
    }

    let txt_list = run_cmd(ctx, &["list", "pairs"]);
    let fixture_txt = include_str!("../fixtures/list_pairs.txt");
    let exp_first = fixture_txt.lines().next().unwrap_or("");
    assert_eq!(txt_list.stdout.lines().next().unwrap_or(""), exp_first);
    assert!(
        txt_list
            .stdout
            .contains("Watch: Apple Watch Series 10 (46mm)")
    );
    assert!(txt_list.stdout.contains("Phone: iPhone 16"));
}

#[test]
fn concurrent_pairing_commits_once_and_preserves_selector_errors() {
    let root = fresh_temp_dir("pair-race");
    let ctx = make_ctx(&root);
    seed_pair_devices(&ctx, "W", "P", "Q");
    for args in [
        ["pair", "missing", "P"],
        ["pair", "W", "missing"],
        ["pair", "W", "booted"],
    ] {
        assert_eq!(run_cmd(&ctx, &args).exit_code, EXIT_INVALID_DEVICE);
    }
    assert_eq!(run_cmd(&ctx, &["pair", "P", "W"]).exit_code, 147);
    let start = Barrier::new(8);
    let results = thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    run_cmd(&ctx, &["pair", "W", "iPhone 16"])
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(results.iter().filter(|r| r.exit_code == EXIT_OK).count(), 1);
    for rejected in results.iter().filter(|r| r.exit_code != EXIT_OK) {
        assert_eq!(rejected.exit_code, 147);
        assert!(rejected.stderr.contains("already paired"));
    }
    let set = load_device_set(&ctx.paths).unwrap();
    assert_eq!(set.pairs.len(), 1);
    assert_eq!(set.pairs[0].watch_udid, "W");
    assert_eq!(set.pairs[0].phone_udid, "P");
    assert!(set.pairs[0].active);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pair_unpair_pair_activate_and_list_pairs_fixtures_parity() {
    let root = fresh_temp_dir("pairs");
    let ctx = make_ctx(&root);
    let watch = "11111111-1111-4111-8111-111111111111";
    let p1 = "22222222-2222-4222-8222-222222222222";
    let p2 = "33333333-3333-4333-8333-333333333333";
    seed_pair_devices(&ctx, watch, p1, p2);
    let (stop, handle, _) = seed_booted_session(&ctx, &root, p1);

    assert_ne!(run_cmd(&ctx, &["pair", p1, watch]).exit_code, EXIT_OK);
    let pair1_res = run_cmd(&ctx, &["pair", watch, p1]);
    assert_eq!(pair1_res.exit_code, EXIT_OK, "stderr: {}", pair1_res.stderr);
    let pair1 = pair1_res.stdout.trim().to_owned();
    assert_ne!(run_cmd(&ctx, &["pair", watch, p1]).exit_code, EXIT_OK);

    verify_pairs_fixtures(&ctx, &pair1);

    let pair2 = run_cmd(&ctx, &["pair", watch, p2]).stdout.trim().to_owned();
    let after_p2 = parse_json(&run_cmd(&ctx, &["list", "pairs", "--json"]).stdout);
    assert_eq!(
        after_p2
            .get("pairs")
            .and_then(|p| p.get(&pair1))
            .and_then(|v| v.get("state")),
        Some(&Value::String("(inactive)".to_owned()))
    );
    assert_eq!(
        after_p2
            .get("pairs")
            .and_then(|p| p.get(&pair2))
            .and_then(|v| v.get("state")),
        Some(&Value::String("(active, disconnected)".to_owned()))
    );

    assert_eq!(run_cmd(&ctx, &["pair_activate", &pair1]).exit_code, EXIT_OK);
    let after_act = parse_json(&run_cmd(&ctx, &["list", "pairs", "--json"]).stdout);
    assert_eq!(
        after_act
            .get("pairs")
            .and_then(|p| p.get(&pair1))
            .and_then(|v| v.get("state")),
        Some(&Value::String("(active, disconnected)".to_owned()))
    );
    assert_eq!(
        after_act
            .get("pairs")
            .and_then(|p| p.get(&pair2))
            .and_then(|v| v.get("state")),
        Some(&Value::String("(inactive)".to_owned()))
    );

    assert_eq!(run_cmd(&ctx, &["unpair", &pair2]).exit_code, EXIT_OK);
    assert_eq!(
        run_cmd(&ctx, &["unpair", "NONEXISTENT"]).exit_code,
        EXIT_INVALID_DEVICE
    );
    assert_eq!(run_cmd(&ctx, &["delete", watch]).exit_code, EXIT_OK);
    let after_del = parse_json(&run_cmd(&ctx, &["list", "pairs", "--json"]).stdout);
    assert_eq!(
        after_del
            .get("pairs")
            .and_then(Value::as_object)
            .map(serde_json::Map::len),
        Some(0)
    );

    stop_mock_serve(&stop, handle);
    assert!(fs::remove_dir_all(&root).is_ok());
}

// Self-signed P-256 certificate with PrintableString C=us and UTF8String CN=Xsim Test.
const TEST_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBgzCCASqgAwIBAgIBATAKBggqhkjOPQQDAjAhMQswCQYDVQQGEwJ1czESMBAG
A1UEAwwJWHNpbSBUZXN0MB4XDTI2MTIxMjE4MDYwNloXDTM2MTIwOTE4MDYwNlow
ITELMAkGA1UEBhMCdXMxEjAQBgNVBAMMCVhzaW0gVGVzdDBZMBMGByqGSM49AgEG
CCqGSM49AwEHA0IABNmwTGX4680vQxSWLo+wqzaVyR6G+rDDfcwSz+LaOLObpiKc
Wn3g22PwqC3H0g+l2gqFbXg7JoV4wYR0nrTT2B2jUzBRMB0GA1UdDgQWBBTvk9OU
wxc6y3z0l5hXHfz/EhSdVTAfBgNVHSMEGDAWgBTvk9OUwxc6y3z0l5hXHfz/EhSd
VTAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cAMEQCIBv6atpfOyidd0n5
UbUYkf3iK3uMUSVk9m6BRBCqRqZFAiBzVDbVnT372IzNAN54/cnEt+KHSXopG52g
q0V6085OQA==
-----END CERTIFICATE-----
";

fn prepare_test_der(root: &Path, udid: &str) -> std::io::Result<PathBuf> {
    let der_file = root.join("root.der");
    let decoded = std::process::Command::new("python3")
        .args([
            "-I",
            "-c",
            "import ssl,sys; sys.stdout.buffer.write(ssl.PEM_cert_to_DER_cert(sys.argv[1]))",
            TEST_PEM,
        ])
        .output()?;
    assert!(decoded.status.success());
    fs::write(&der_file, decoded.stdout)?;
    let der_arg = der_file.display().to_string();
    assert!(!simctl_command_reads_stdin(&[
        "keychain".to_owned(),
        udid.to_owned(),
        "add-root-cert".to_owned(),
        der_arg,
    ]));
    assert!(simctl_command_reads_stdin(&[
        "keychain".to_owned(),
        udid.to_owned(),
        "add-cert".to_owned(),
        "-".to_owned(),
    ]));

    Ok(der_file)
}

fn check_legacy_der_staging(ctx: &SimctlContext, udid: &str) {
    let mut input = ctx.clone();
    let dir = device_layout(&ctx.paths, udid)
        .data_dir
        .join("Library/Keychains");
    input.stdin_bytes = Some(b"\x30\x08\x02\x01\x01\x04\x03abc".to_vec());
    let staged = run_cmd(&input, &["keychain", udid, "add-root-cert", "-"]);
    assert_eq!(staged.exit_code, EXIT_OK);
    assert!(staged.stderr.contains("trust store unchanged"));
    assert!(dir.join("xsim-certs/index.json").is_file());
    assert!(!dir.join("TrustStore.sqlite3").exists());
    for malformed in [
        b"\x30\x08\x30\x06\x02\x01\x01\x04\x01a".as_slice(),
        b"\x30\x82\x01\x00\x01",
        b"\x30\x80\x00\x00",
    ] {
        input.stdin_bytes = Some(malformed.to_vec());
        assert_ne!(
            run_cmd(&input, &["keychain", udid, "add-root-cert", "-"]).exit_code,
            EXIT_OK
        );
    }
    assert_eq!(
        run_cmd(ctx, &["keychain", udid, "reset"]).exit_code,
        EXIT_OK
    );
}

fn assert_trust_store(db: &Path, der: &Path) -> std::io::Result<()> {
    let script = r"
import hashlib, pathlib, plistlib, sqlite3, sys
db, cert = map(pathlib.Path, sys.argv[1:])
assert db.stat().st_mode & 0o777 == 0o666
con = sqlite3.connect(db)
assert con.execute('PRAGMA index_info(isubj)').fetchone()[2] == 'subj'
(row,) = con.execute('SELECT sha256, subj, tset, data, uuid FROM tsettings').fetchall()
digest, subject, settings, data, uuid = row
assert data == cert.read_bytes() and digest == hashlib.sha256(data).digest()
assert subject.hex() == '310b30090603550406130255533112301006035504030c095873696d2054657374'
assert settings.startswith(b'<?xml') and plistlib.loads(settings) == [] and uuid == b''
";
    let out = std::process::Command::new("python3")
        .args(["-I", "-c", script])
        .arg(db)
        .arg(der)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn keychain_serializes_imports_and_preserves_previous_files() {
    let root = fresh_temp_dir("keychain-race");
    let ctx = make_ctx(&root);
    seed_pair_devices(&ctx, "W", "P", "Q");
    let dir = device_layout(&ctx.paths, "P")
        .data_dir
        .join("Library/Keychains");
    let certs = dir.join("xsim-certs");
    let pem = certs.join("extra-roots.pem");
    let index = certs.join("index.json");
    let import = |id: u8| {
        let mut input = ctx.clone();
        input.stdin_bytes = Some(vec![0x30, 8, 2, 1, id, 4, 3, b'a', b'b', b'c']);
        run_cmd(&input, &["keychain", "P", "add-root-cert", "-"])
    };
    assert_eq!(import(1).exit_code, EXIT_OK);
    let original_pem = root.join("original.pem");
    let original_index = root.join("original.json");
    fs::hard_link(&pem, &original_pem).unwrap();
    fs::hard_link(&index, &original_index).unwrap();
    let start = Barrier::new(8);
    thread::scope(|scope| {
        for i in 1..=8 {
            let start = &start;
            scope.spawn(move || {
                start.wait();
                let result = import(i);
                assert_eq!(result.exit_code, EXIT_OK, "{}", result.stderr);
            });
        }
    });
    let count_entries = |path: &Path| {
        let data: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        data["entries"].as_array().unwrap().len()
    };
    let count_certs = |path: &Path| {
        fs::read_to_string(path)
            .unwrap()
            .matches("BEGIN CERTIFICATE")
            .count()
    };
    assert_eq!(count_entries(&original_index), 1);
    assert_eq!(count_certs(&original_pem), 1);
    assert_eq!(count_entries(&index), 8);
    assert_eq!(count_certs(&pem), 8);

    let before = fs::read(&index).unwrap();
    fs::write(&pem, [0xff]).unwrap();
    let failed = import(9);
    assert_eq!(failed.exit_code, 1);
    assert!(failed.stderr.contains("read extra-roots.pem"));
    assert_eq!(fs::read(&pem).unwrap(), [0xff]);
    assert_eq!(fs::read(&index).unwrap(), before);
    let lock = dir.join(".xsim-keychain.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert_eq!(run_cmd(&ctx, &["keychain", "P", "reset"]).exit_code, 1);
    assert_eq!(fs::read(&index).unwrap(), before);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn keychain_adds_pem_der_certs_and_resets_cleanly() {
    let root = fresh_temp_dir("keychain");
    let mut ctx = make_ctx(&root);
    let udid = "44444444-4444-4444-8444-444444444444";
    let dev = stored_dev(
        udid,
        "KeychainPhone",
        "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
        "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
    );
    assert!(
        save_device_set(
            &ctx.paths,
            &DeviceSet {
                devices: vec![dev],
                ..DeviceSet::default()
            }
        )
        .is_ok()
    );

    check_legacy_der_staging(&ctx, udid);
    let der_file = prepare_test_der(&root, udid).unwrap();
    let der_arg = der_file.display().to_string();
    let add_root = run_cmd(&ctx, &["keychain", udid, "add-root-cert", &der_arg]);
    assert_eq!(add_root.exit_code, EXIT_OK, "stderr: {}", add_root.stderr);

    assert_ne!(
        run_cmd(&ctx, &["keychain", udid, "add-root-cert", "-"]).exit_code,
        EXIT_OK
    );

    let bogus = root.join("bad.der");
    assert!(fs::write(&bogus, b"not-a-cert").is_ok());
    let bogus_arg = bogus.display().to_string();
    assert_ne!(
        run_cmd(&ctx, &["keychain", udid, "add-cert", &bogus_arg]).exit_code,
        EXIT_OK
    );

    let unterminated_pem = "-----BEGIN CERTIFICATE-----\nMAgCAQEEAWFiYw==";
    ctx.stdin_bytes = Some(unterminated_pem.as_bytes().to_vec());
    assert_ne!(
        run_cmd(&ctx, &["keychain", udid, "add-cert", "-"]).exit_code,
        EXIT_OK
    );

    ctx.stdin_bytes = Some(TEST_PEM.as_bytes().to_vec());
    let add_stdin = run_cmd(&ctx, &["keychain", udid, "add-cert", "-"]);
    assert_eq!(add_stdin.exit_code, EXIT_OK, "stderr: {}", add_stdin.stderr);

    let certs_dir = device_layout(&ctx.paths, udid)
        .data_dir
        .join("Library/Keychains/xsim-certs");
    assert!(certs_dir.join("extra-roots.pem").is_file());
    assert!(certs_dir.join("extra-certs.pem").is_file());
    assert!(certs_dir.join("index.json").is_file());
    let db = certs_dir.with_file_name("TrustStore.sqlite3");
    assert_trust_store(&db, &der_file).unwrap();
    let keychain = certs_dir.with_file_name("keychain-2.db");
    fs::write(&keychain, b"fixture").unwrap();

    ctx.stdin_bytes = None;
    assert_eq!(
        run_cmd(&ctx, &["keychain", udid, "reset"]).exit_code,
        EXIT_OK
    );
    assert!(!certs_dir.exists());
    assert!(!db.exists());
    assert!(!keychain.exists());
    assert!(fs::remove_dir_all(&root).is_ok());
}

fn verify_appinfo(ctx: &SimctlContext, udid: &str) {
    let info = run_cmd(ctx, &["appinfo", udid, "com.example.SampleApp"]);
    assert_eq!(info.exit_code, EXIT_OK, "stderr: {}", info.stderr);
    assert!(info.stdout.starts_with("{\n    ApplicationType = User;\n"));
    assert!(info.stdout.ends_with(";\n}\n"));
    assert!(info.stdout.contains("    CFBundleName = SampleApp;\n"));
    assert!(
        info.stdout
            .contains("        \"group.com.example.shared\" = ")
    );
    let unknown = run_cmd(ctx, &["appinfo", udid, "com.example.Absent"]);
    assert_eq!(unknown.exit_code, EXIT_OK);
    assert_eq!(
        unknown.stdout,
        "{\n    CFBundleIdentifier = \"com.example.Absent\";\n}\n"
    );
    assert_eq!(unknown.stderr, "");
}

fn verify_listapps_and_env(ctx: &SimctlContext, udid: &str, session_dir: &Path) {
    let list_json = run_cmd(ctx, &["listapps", udid, "--json"]);
    assert_eq!(list_json.exit_code, EXIT_OK, "stderr: {}", list_json.stderr);
    let actual_apps = parse_json(&list_json.stdout);
    let fixture_apps = parse_json(include_str!("../fixtures/listapps.json"));
    let exp_app = fixture_apps.get("com.example.SampleApp");
    let act_app = actual_apps.get("com.example.SampleApp");
    assert!(exp_app.is_some());
    assert!(act_app.is_some());
    if let (Some(exp), Some(act)) = (exp_app, act_app) {
        assert_json_keys_match(exp, act);
        assert_eq!(
            act.get("ApplicationType").and_then(Value::as_str),
            Some("User")
        );
        assert!(
            act.get("GroupContainers")
                .and_then(|g| g.get("group.com.example.shared"))
                .is_some_and(Value::is_string)
        );
    }

    let list_plist = run_cmd(ctx, &["listapps", udid]);
    assert_eq!(list_plist.exit_code, EXIT_OK);
    let fixture_plist = include_str!("../fixtures/listapps.plist");
    assert!(fixture_plist.contains("ApplicationType = User;"));
    assert!(
        list_plist
            .stdout
            .contains("\"com.example.SampleApp\" =     {")
    );
    assert!(list_plist.stdout.contains("ApplicationType = User;"));
    // Every line begins like the one in the recording.
    let keys = |text: &str| -> Vec<String> {
        let lines = text.lines();
        lines
            .map(|line| line.split(" = ").next().unwrap_or(line).to_owned())
            .collect()
    };
    assert_eq!(keys(&list_plist.stdout), keys(fixture_plist));
    assert!(
        list_plist
            .stdout
            .contains("CFBundleIdentifier = \"com.example.SampleApp\";")
    );

    let mut env_map = BTreeMap::new();
    env_map.insert("XSIM_TEST_KEY".to_owned(), "hello-xsim".to_owned());
    let spawn_env = SpawnEnv {
        sim_label: "test".to_owned(),
        overlay_darwin: "/overlay".to_owned(),
        helpers_darwin: "/helpers".to_owned(),
        liblaunch_sim: "/usr/lib/system/liblaunch_sim.dylib".to_owned(),
        data_darwin: "/data".to_owned(),
        logs_darwin: "/logs".to_owned(),
        env: env_map,
    };
    assert!(
        fs::write(
            session_dir.join("spawn-env.json"),
            serde_json::to_string(&spawn_env).unwrap_or_default(),
        )
        .is_ok()
    );

    let hit = run_cmd(ctx, &["getenv", udid, "XSIM_TEST_KEY"]);
    assert_eq!(hit.exit_code, EXIT_OK);
    assert_eq!(hit.stdout, "hello-xsim\n");
    assert_eq!(hit.stderr, "");

    let miss = run_cmd(ctx, &["getenv", udid, "ABSENT_KEY"]);
    assert_eq!(miss.exit_code, EXIT_OK);
    assert_eq!(miss.stdout, "");
    assert_eq!(miss.stderr, "'ABSENT_KEY' not found\n");
}

#[test]
fn listapps_and_getenv_enforce_booted_state_and_match_fixtures() {
    let root = fresh_temp_dir("listapps-getenv");
    let ctx = make_ctx(&root);
    let udid = "55555555-5555-4555-8555-555555555555";
    let dev = stored_dev(
        udid,
        "AppsPhone",
        "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
        "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
    );
    assert!(
        save_device_set(
            &ctx.paths,
            &DeviceSet {
                devices: vec![dev],
                ..DeviceSet::default()
            }
        )
        .is_ok()
    );

    assert_eq!(
        run_cmd(&ctx, &["listapps", udid]).exit_code,
        EXIT_INVALID_STATE
    );
    assert_eq!(
        run_cmd(&ctx, &["appinfo", udid, "com.example.SampleApp"]).exit_code,
        EXIT_INVALID_STATE
    );
    let home = run_cmd(&ctx, &["getenv", udid, "HOME"]);
    let data = device_layout(&ctx.paths, udid).data_dir;
    assert_eq!(home.stdout, format!("{}\n", data.display()));

    let (stop, handle, session_dir) = seed_booted_session(&ctx, &root, udid);
    let data_dir = device_layout(&ctx.paths, udid).data_dir;
    let app_dir = data_dir.join("Containers/Bundle/Application/APP1/SampleApp.app");
    seed_plist_app(
        &app_dir,
        "com.example.SampleApp",
        "SampleApp",
        "SampleApp",
        "1.0",
    );
    write_mcm_metadata(
        &data_dir.join("Containers/Data/Application/DATA1"),
        "com.example.SampleApp",
    );
    write_mcm_metadata(
        &data_dir.join("Containers/Shared/AppGroup/GRP1"),
        "group.com.example.shared",
    );
    write_mcm_metadata(
        &data_dir.join("Containers/Shared/AppGroup/GRP2"),
        "group.com.example.other",
    );
    let program = app_dir.join("SampleApp");
    assert!(fs::write(program, program_with_groups(&["group.com.example.shared"])).is_ok());

    verify_listapps_and_env(&ctx, udid, &session_dir);
    verify_appinfo(&ctx, udid);
    verify_group_containers(&ctx, udid, &data_dir);
    stop_mock_serve(&stop, handle);
    assert!(fs::remove_dir_all(&root).is_ok());
}

/// The smallest program with entitlements: a header and one segment with one section.
fn program_with_groups(groups: &[&str]) -> Vec<u8> {
    let list = groups.join("</string><string>");
    let xml = format!(
        "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>com.apple.security.application-groups</key><array><string>{list}</string></array></dict></plist>"
    );
    let words =
        |values: &[u32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
    let mut out = words(&[0xfeed_facf, 0x0100_0007, 3, 2, 1, 152, 0, 0, 0x19, 152]);
    out.resize(104, 0);
    out.extend(b"__entitlements\0\0__TEXT\0\0\0\0\0\0\0\0\0\0");
    out.extend(words(&[
        0,
        0,
        u32::try_from(xml.len()).unwrap_or(0),
        0,
        184,
    ]));
    out.resize(184, 0);
    out.extend(xml.into_bytes());
    out
}

fn verify_group_containers(ctx: &SimctlContext, udid: &str, data_dir: &Path) {
    let app = "com.example.SampleApp";
    let shared = data_dir.join("Containers/Shared/AppGroup/GRP1");
    let groups = run_cmd(ctx, &["get_app_container", udid, app, "groups"]);
    assert_eq!(groups.exit_code, EXIT_OK, "stderr: {}", groups.stderr);
    let line = format!("group.com.example.shared\t{}\n", shared.display());
    assert_eq!(groups.stdout, line, "only the groups of this app");
    let one = ["get_app_container", udid, app, "group.com.example.shared"];
    assert_eq!(run_cmd(ctx, &one).stdout, format!("{}\n", shared.display()));
    let other = ["get_app_container", udid, app, "group.com.example.other"];
    let refused = run_cmd(ctx, &other);
    assert_eq!((refused.exit_code, refused.stdout.as_str()), (117, ""));
    assert!(refused.stderr.contains("group.com.example.other"));
    let listed = parse_json(&run_cmd(ctx, &["listapps", udid, "--json"]).stdout);
    let listed = listed.pointer("/com.example.SampleApp/GroupContainers");
    assert_eq!(
        listed.and_then(Value::as_object).map(serde_json::Map::len),
        Some(1)
    );
}

fn parse_err_for(args: &[&str]) -> bool {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    parse_simctl_args(&owned).is_err()
}

#[test]
fn rejects_invalid_args_and_negative_space_states_across_stage_i_verbs() {
    for bad in [
        &["clone"][..],
        &["clone", "dev", "  "],
        &["clone", "dev", "name", "extra"],
        &["rename", "dev"],
        &["rename", "dev", "  "],
        &["rename", "dev", "name", "extra"],
        &["appinfo", "dev"],
        &["pair", "watch"],
        &["pair", "w", "p", "extra"],
        &["unpair"],
        &["unpair", "id", "extra"],
        &["pair_activate"],
        &["keychain", "dev"],
        &["keychain", "dev", "add-root-cert"],
        &["keychain", "dev", "bogus"],
        &["listapps", "dev", "--unknown"],
        &["getenv", "dev"],
        &["getenv", "dev", "  "],
    ] {
        assert!(parse_err_for(bad), "expected parse failure for {bad:?}");
    }

    let root = fresh_temp_dir("neg");
    let ctx = make_ctx(&root);
    let watch = "66666666-6666-4666-8666-666666666666";
    let ipad = "77777777-7777-4777-8777-777777777777";
    assert!(
        save_device_set(
            &ctx.paths,
            &DeviceSet {
                devices: vec![
                    stored_dev(
                        watch,
                        "Watch",
                        "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm",
                        "com.apple.CoreSimulator.SimRuntime.watchOS-26-5",
                    ),
                    stored_dev(
                        ipad,
                        "iPad Air",
                        "com.apple.CoreSimulator.SimDeviceType.iPad-Air",
                        "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
                    ),
                ],
                ..DeviceSet::default()
            }
        )
        .is_ok()
    );
    assert_ne!(run_cmd(&ctx, &["pair", watch, ipad]).exit_code, EXIT_OK);
    assert_ne!(run_cmd(&ctx, &["pair", watch, watch]).exit_code, EXIT_OK);
    assert_eq!(
        run_cmd(&ctx, &["clone", "MISSING", "N"]).exit_code,
        EXIT_INVALID_DEVICE
    );
    assert_eq!(
        run_cmd(&ctx, &["pair", "MISSING", "P"]).exit_code,
        EXIT_INVALID_DEVICE
    );
    assert_eq!(
        run_cmd(&ctx, &["pair_activate", "MISSING"]).exit_code,
        EXIT_INVALID_DEVICE
    );
    assert_eq!(
        run_cmd(&ctx, &["keychain", "MISSING", "reset"]).exit_code,
        EXIT_INVALID_DEVICE
    );
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn pair_validates_device_type_over_name_and_help_reads_command_table() {
    let root = fresh_temp_dir("pair-family-help");
    let ctx = make_ctx(&root);
    let sneaky_phone = "88888888-8888-4888-8888-888888888888";
    let sneaky_watch = "99999999-9999-4999-8999-999999999999";
    assert!(
        save_device_set(
            &ctx.paths,
            &DeviceSet {
                devices: vec![
                    stored_dev(
                        sneaky_phone,
                        "Watch Tester",
                        "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
                        "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
                    ),
                    stored_dev(
                        sneaky_watch,
                        "iPhone Mirror",
                        "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm",
                        "com.apple.CoreSimulator.SimRuntime.watchOS-26-5",
                    ),
                ],
                ..DeviceSet::default()
            }
        )
        .is_ok()
    );
    assert_ne!(
        run_cmd(&ctx, &["pair", sneaky_phone, sneaky_phone]).exit_code,
        EXIT_OK
    );
    assert_ne!(
        run_cmd(&ctx, &["pair", sneaky_watch, sneaky_watch]).exit_code,
        EXIT_OK
    );

    let help_all = run_cmd(&ctx, &["help"]);
    assert_eq!(help_all.exit_code, EXIT_OK);
    assert!(help_all.stdout.contains("Subcommands:"));
    assert!(help_all.stdout.contains("clone"));
    assert!(help_all.stdout.contains("listapps"));

    let help_clone = run_cmd(&ctx, &["help", "clone"]);
    assert_eq!(help_clone.exit_code, EXIT_OK);
    assert!(
        help_clone
            .stderr
            .contains("simctl clone <device> <new name>")
    );
    assert_eq!(help_clone.stdout, "");
    assert_eq!(run_cmd(&ctx, &["help", "unknown_verb"]).exit_code, 117);
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn sdk_framework_matrix_and_stage_i_contracts_fixtures_match_runtime() {
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let matrix_raw = fs::read_to_string(fixtures_dir.join("sdk_framework_matrix.json"));
    assert!(matrix_raw.is_ok(), "read sdk_framework_matrix.json failed");
    let matrix = parse_json(&matrix_raw.unwrap_or_default());
    assert_eq!(
        matrix.get("schema").and_then(Value::as_str),
        Some("xsim-sdk-framework-matrix-v1")
    );
    assert_eq!(
        matrix.get("framework_total").and_then(Value::as_u64),
        Some(288)
    );
    let frameworks = matrix.get("frameworks").and_then(Value::as_array);
    assert_eq!(frameworks.map(Vec::len), Some(288));

    let contracts = parse_json(include_str!("../fixtures/stage_i_contracts.json"));
    assert_eq!(
        contracts.get("schema").and_then(Value::as_str),
        Some("xsim-mac-ref-contracts-v1")
    );
    assert_eq!(
        contracts
            .get("exit_codes")
            .and_then(|c| c.get("EXIT_INVALID_DEVICE"))
            .and_then(Value::as_u64),
        Some(148)
    );
    assert_eq!(
        contracts
            .get("exit_codes")
            .and_then(|c| c.get("EXIT_INVALID_STATE"))
            .and_then(Value::as_u64),
        Some(149)
    );
    assert!(
        contracts
            .get("verb_contracts")
            .and_then(Value::as_array)
            .is_some_and(|v| v.len() >= 9)
    );
}

fn two_stopped_devices(label: &str) -> (PathBuf, SimctlContext) {
    let root = fresh_temp_dir(label);
    let ctx = make_ctx(&root);
    let device = |udid: &str, name: &str| StoredDevice {
        udid: udid.to_owned(),
        name: name.to_owned(),
        device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
        runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
        created_at_epoch_s: 0,
        last_booted_at: None,
    };
    let set = DeviceSet {
        devices: vec![
            device("0BADC0DE-0000-4000-8000-000000000001", "One"),
            device("0BADC0DE-0000-4000-8000-000000000002", ""),
        ],
        ..DeviceSet::default()
    };
    assert!(save_device_set(&ctx.paths, &set).is_ok());
    (root, ctx)
}

#[test]
fn stopped_devices_answer_as_on_a_mac() {
    let (root, ctx) = two_stopped_devices("stopped");
    let second = "0BADC0DE-0000-4000-8000-000000000002";
    for (args, code, text) in [
        (
            &["getenv", "One", "TZ"][..],
            149,
            "Unable to getenv(\"TZ\") while not booting or booted.  Current state: Shutdown",
        ),
        (
            &["logverbose", "One", "enable"],
            149,
            "Device One is not booted!\n",
        ),
        (
            &["shutdown", "One", second],
            149,
            "Errors encountered while erasing multiple devices.",
        ),
        (&["shutdown", "One", "Two"], 148, "Invalid device: Two\n"),
        (&["erase", "One", "all"], 148, "Invalid device: all\n"),
        (
            &["delete", "all", "unavailable"],
            148,
            "Invalid device: all\n",
        ),
        // The second device has no name, and an empty variable in a script must not delete it.
        (&["delete", ""], 148, "Invalid device: \n"),
        (
            &["pbsync", "host", "host"],
            117,
            "Source and destination device must not be the same.\n",
        ),
    ] {
        let outcome = run_cmd(&ctx, args);
        assert_eq!(outcome.exit_code, code, "{args:?}: {}", outcome.stderr);
        assert!(
            outcome.stderr.contains(text),
            "{args:?}: {}",
            outcome.stderr
        );
    }
    for setting in ["appearance", "content_size", "increase_contrast"] {
        let outcome = run_cmd(&ctx, &["ui", "One", setting]);
        assert_eq!(
            (outcome.exit_code, outcome.stdout.as_str()),
            (EXIT_OK, "unknown\n")
        );
    }
    assert_eq!(load_device_set(&ctx.paths).unwrap().devices.len(), 2);
    let help = run_cmd(&ctx, &["help", "help"]);
    assert_eq!(help.exit_code, EXIT_OK);
    assert!(help.stderr.contains("Usage: simctl help <subcommand>"));
    assert!(fs::remove_dir_all(root).is_ok());
}

#[test]
fn an_unknown_device_is_named_before_a_wrong_action() {
    let (root, ctx) = two_stopped_devices("refuse");
    for (command, device, code) in [
        ("location", "None", EXIT_INVALID_DEVICE),
        ("status_bar", "None", EXIT_INVALID_DEVICE),
        ("location", "One", 117),
        ("status_bar", "One", 117),
        ("rename", "None", 117),
    ] {
        let args: Vec<String> = [command, device, "frobnicate", "x"]
            .map(str::to_owned)
            .to_vec();
        let args = if command == "rename" {
            &args[..2]
        } else {
            &args[..]
        };
        let error = parse_simctl_args(args).unwrap_err();
        assert_eq!(refuse(&error, args, &ctx.paths).exit_code, code, "{args:?}");
    }
    assert!(fs::remove_dir_all(root).is_ok());
}
