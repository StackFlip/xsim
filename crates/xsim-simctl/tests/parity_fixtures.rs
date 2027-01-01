//! Golden Apple `xcrun simctl` schema parity, offline lifecycle, and live screenshot integration tests.

#[path = "../../xsim-runtime/src/test_support.rs"]
mod test_support;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use xsim_core::env::XsimPaths;
use xsim_runtime::{
    CatalogMeta, ContainerEngine, CoreSimMeta, OverlayMeta, PreparedRuntimeManifest,
};
use xsim_serve::config::{AudioBackendKind, LogVerbosity, ServeConfig};
use xsim_serve::ingest::{
    XSIM_FRAME_BGRA, XSIM_FRAME_HEADER_SIZE, XSIM_FRAME_MAGIC, XSIM_FRAME_VERSION_INLINE,
};
use xsim_serve::server::ServeHandle;
use xsim_simctl::capture::{ImageType, screenshot};
use xsim_simctl::execute::{SimctlContext, execute_simctl};
use xsim_simctl::store::{DeviceSet, device_layout};
use xsim_simctl::{EXIT_INVALID_STATE, EXIT_OK, SimctlCommand, parse_simctl_args};

const SAMPLE_UDID: &str = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";

fn unique_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    PathBuf::from(format!("/tmp/xsim-simctl-test-{tag}-{nanos}"))
}

fn setup_fake_runtime(root: &Path) -> SimctlContext {
    let apple_store = root.join("apple");
    let runtimes_dir = root.join("runtimes");
    let state_dir = root.join("state");
    let prepared = runtimes_dir.join("ios-26.5");
    let rt_root = root.join("runtime-root");
    let coresim = root.join("coresim");
    let overlay = root.join("overlay");
    let sys_app = rt_root.join("Applications").join("Settings.app");
    for d in [
        &apple_store,
        &prepared,
        &state_dir,
        &sys_app,
        &coresim,
        &overlay,
    ] {
        assert!(fs::create_dir_all(d).is_ok());
    }
    write_test_plist(
        &sys_app.join("Info.plist"),
        "com.apple.Preferences",
        "Preferences",
    );

    let manifest = PreparedRuntimeManifest {
        schema: "xsim-prepared-runtime-v1".to_owned(),
        engine: "podman".to_owned(),
        image: "localhost/xsim-runtime:v1-dev".to_owned(),
        runtime_root: rt_root,
        runtime_version: "26.5".to_owned(),
        runtime_build: "23F77".to_owned(),
        simulator_arch: xsim_runtime::guest_abi::AbiGuestArch::X86_64,
        launchd_sim_sha256: None,
        ro_hash_index_sha256: None,
        coresim: CoreSimMeta {
            coresim_root: coresim,
            coresimulator_version: Some("1051.55".to_owned()),
            device_type_name: "iPhone 17e".to_owned(),
            model_identifier: Some("iPhone18,5".to_owned()),
        },
        dyld_cache: None,
        catalog: CatalogMeta {
            catalog_sha256: "catsha".to_owned(),
            entitlements_sha256: "entsha".to_owned(),
        },
        overlay: OverlayMeta {
            overlay_dir: overlay,
        },
        bridges: None,
    };
    let mjson = serde_json::to_string_pretty(&manifest);
    assert!(mjson.is_ok());
    if let Ok(body) = mjson {
        assert!(fs::write(prepared.join("prepared-manifest.json"), body).is_ok());
    }

    SimctlContext {
        paths: XsimPaths {
            apple_store,
            runtimes_dir,
            state_dir,
        },
        engine: ContainerEngine::Podman,
        env_vars: BTreeMap::new(),
        stdin_bytes: None,
    }
}

fn write_test_plist(path: &Path, bundle_id: &str, executable: &str) {
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "CFBundleIdentifier".to_owned(),
        plist::Value::String(bundle_id.to_owned()),
    );
    dict.insert(
        "CFBundleExecutable".to_owned(),
        plist::Value::String(executable.to_owned()),
    );
    assert!(plist::Value::Dictionary(dict).to_file_binary(path).is_ok());
}

fn seed_fixed_udid_device(ctx: &SimctlContext) {
    let devices_dir = ctx.paths.state_dir.join("devices");
    assert!(fs::create_dir_all(devices_dir.join(SAMPLE_UDID).join("session/device/data")).is_ok());
    let mut set = DeviceSet::default();
    set.devices.push(xsim_simctl::store::StoredDevice {
        udid: SAMPLE_UDID.to_owned(),
        name: "iPhone 17e".to_owned(),
        device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
        runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
        created_at_epoch_s: 1,
        last_booted_at: None,
    });
    assert!(xsim_simctl::store::save_device_set(&ctx.paths, &set).is_ok());
}

fn assert_json_keys_match_fixture(actual_raw: &str, fixture_str: &str) {
    let actual_res = serde_json::from_str::<Value>(actual_raw);
    assert!(actual_res.is_ok(), "actual invalid json: {actual_raw}");
    let expected_res = serde_json::from_str::<Value>(fixture_str);
    assert!(expected_res.is_ok(), "fixture invalid json: {fixture_str}");
    if let (Ok(actual), Ok(expected)) = (actual_res, expected_res) {
        assert_shape(&actual, &expected);
    }
}

fn assert_shape(actual: &Value, expected: &Value) {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => {
            for (k, ev) in e {
                let av = a.get(k);
                assert!(av.is_some(), "missing key `{k}` in actual JSON: {actual}");
                if let Some(val) = av {
                    assert_shape(val, ev);
                }
            }
            assert_eq!(
                a.len(),
                e.len(),
                "key count mismatch: {actual} vs {expected}"
            );
        }
        (Value::Array(a), Value::Array(e)) => {
            assert_eq!(a.len(), e.len());
            for (av, ev) in a.iter().zip(e.iter()) {
                assert_shape(av, ev);
            }
        }
        _ => assert_eq!(
            std::mem::discriminant(actual),
            std::mem::discriminant(expected)
        ),
    }
}

#[test]
fn matches_apple_simctl_json_and_text_parity_fixtures() {
    let root = unique_root("fixtures");
    let ctx = setup_fake_runtime(&root);
    seed_fixed_udid_device(&ctx);

    let cases: [(&[&str], &str); 4] = [
        (
            &["list", "devices", "--json"],
            include_str!("../fixtures/list_devices.json"),
        ),
        (
            &["list", "runtimes", "--json"],
            include_str!("../fixtures/list_runtimes.json"),
        ),
        (
            &["list", "devicetypes", "--json"],
            include_str!("../fixtures/list_devicetypes.json"),
        ),
        (
            &["list", "--json"],
            include_str!("../fixtures/list_full.json"),
        ),
    ];
    for (argv, fixture) in cases {
        let args: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        let cmd = parse_simctl_args(&args);
        assert!(cmd.is_ok(), "parse failed for {argv:?}");
        if let Ok(parsed) = cmd {
            let out = execute_simctl(&parsed, &ctx);
            assert_eq!(out.exit_code, EXIT_OK);
            assert_json_keys_match_fixture(&out.stdout, fixture);
        }
    }

    let text_cmd = parse_simctl_args(&["list".to_owned()]);
    assert!(text_cmd.is_ok());
    if let Ok(parsed) = text_cmd {
        let text_out = execute_simctl(&parsed, &ctx);
        assert_eq!(text_out.exit_code, EXIT_OK);
        assert_eq!(
            text_out.stdout,
            include_str!("../fixtures/list_devices.txt")
        );
    }
    assert!(fs::remove_dir_all(root).is_ok());
}

fn make_sample_app(root: &Path) -> PathBuf {
    let app_src = root.join("SampleApp.app");
    assert!(fs::create_dir_all(&app_src).is_ok());
    write_test_plist(
        &app_src.join("Info.plist"),
        "dev.stackflip.Sample",
        "Sample",
    );
    assert!(fs::write(app_src.join("Sample"), b"bin").is_ok());
    app_src
}

#[test]
fn full_offline_device_and_app_lifecycle_enforces_apple_exit_codes() {
    let root = unique_root("lifecycle");
    let ctx = setup_fake_runtime(&root);

    let created = execute_simctl(
        &SimctlCommand::Create {
            name: "DevPhone".to_owned(),
            device_type: "iPhone 17e".to_owned(),
            runtime: None,
            no_template: false,
            locale: None,
        },
        &ctx,
    );
    assert_eq!(created.exit_code, EXIT_OK);
    let udid = created.stdout.trim().to_owned();
    assert_eq!(udid.len(), 36);

    let shut_err = execute_simctl(
        &SimctlCommand::Shutdown {
            devices: vec![udid.clone()],
            standby: false,
        },
        &ctx,
    );
    assert_eq!(shut_err.exit_code, EXIT_INVALID_STATE);

    let booted_err = execute_simctl(
        &SimctlCommand::Shutdown {
            devices: vec!["booted".to_owned()],
            standby: false,
        },
        &ctx,
    );
    // Nothing to stop is no failure for a Mac either.
    assert_eq!(booted_err.exit_code, 0);

    let erased = execute_simctl(
        &SimctlCommand::Erase {
            target: xsim_simctl::EraseTarget::Devices(vec![udid.clone()]),
        },
        &ctx,
    );
    assert_eq!(erased.exit_code, EXIT_OK);

    let deleted = execute_simctl(
        &SimctlCommand::Delete {
            target: xsim_simctl::DeleteTarget::Devices(vec![udid]),
        },
        &ctx,
    );
    assert_eq!(deleted.exit_code, EXIT_OK);
    assert!(fs::remove_dir_all(root).is_ok());
}

#[test]
fn captures_live_png_screenshot_from_xsim_serve() {
    let root = unique_root("shot");
    assert!(fs::create_dir_all(&root).is_ok());
    let disp = root.join("display.sock");
    let inp = root.join("input.sock");
    let serve = root.join("serve.sock");
    let cfg = ServeConfig {
        display_socket: disp.clone(),
        input_socket: inp,
        shm_path: None,
        serve_socket: Some(serve.clone()),
        prefetch_dyld_dir: None,
        http_listen: None,
        ffmpeg_bin: PathBuf::from("ffmpeg"),
        verbosity: LogVerbosity::Quiet,
        a11y_socket: None,
        audio_socket: None,
        webinspector_socket: None,
        mdns_socket: None,
        audio_backend: AudioBackendKind::Auto,
        control: None,
    };
    let handle_res = ServeHandle::start(&cfg);
    assert!(handle_res.is_ok(), "ServeHandle failed to start");
    if let Ok(handle) = handle_res {
        thread::sleep(Duration::from_millis(50));

        let stream_res = UnixStream::connect(&disp);
        assert!(stream_res.is_ok(), "connect display.sock failed");
        if let Ok(mut stream) = stream_res {
            let mut hdr = [0_u8; XSIM_FRAME_HEADER_SIZE];
            hdr[0..4].copy_from_slice(&XSIM_FRAME_MAGIC.to_le_bytes());
            hdr[4..8].copy_from_slice(&XSIM_FRAME_VERSION_INLINE.to_le_bytes());
            hdr[8..12].copy_from_slice(&48_u32.to_le_bytes());
            hdr[16..24].copy_from_slice(&1_u64.to_le_bytes());
            hdr[24..28].copy_from_slice(&2_u32.to_le_bytes());
            hdr[28..32].copy_from_slice(&2_u32.to_le_bytes());
            hdr[32..36].copy_from_slice(&8_u32.to_le_bytes());
            hdr[36..40].copy_from_slice(&XSIM_FRAME_BGRA.to_le_bytes());
            hdr[40..48].copy_from_slice(&16_u64.to_le_bytes());
            let pixels = [0x11_u8; 16];
            assert!(stream.write_all(&hdr).is_ok());
            assert!(stream.write_all(&pixels).is_ok());
            thread::sleep(Duration::from_millis(80));

            let out_png = root.join("out.png");
            let outcome = screenshot(
                &serve,
                &out_png,
                (None, xsim_simctl::screen_mask::Mask::Ignored, Some("ID")),
            );
            assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
            assert_screenshot_notes(&outcome, &out_png);
            assert!(out_png.is_file());
            let pipe = root.join("pipe");
            let made = std::process::Command::new("mkfifo").arg(&pipe).status();
            assert!(made.is_ok_and(|status| status.success()));
            let from = pipe.clone();
            let reader = thread::spawn(move || fs::read(from));
            let mask = xsim_simctl::screen_mask::Mask::Ignored;
            let sent = screenshot(&serve, &pipe, (Some(ImageType::Png), mask, None));
            assert_eq!(sent.exit_code, 0, "{}", sent.stderr);
            assert_eq!(reader.join().unwrap().unwrap(), fs::read(&out_png).unwrap());
        }
        drop(handle);
    }
    assert!(fs::remove_dir_all(root).is_ok());
}

/// Apple tells about the type, the display and the file on standard error.
fn assert_screenshot_notes(outcome: &xsim_simctl::execute::SimctlOutcome, path: &Path) {
    let path = path.display();
    assert_eq!(outcome.stdout, "");
    assert_eq!(
        outcome.stderr,
        format!(
            "Detected file type from extension: PNG\nNote: No display specified. Defaulting to display: ID (screenID: 1, name: LCD)\nWrote screenshot to: {path}\n"
        )
    );
}

fn read_mock_request(conn: &mut UnixStream, path: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read};
    conn.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(conn);
    let mut header = String::new();
    while !header.ends_with("\r\n\r\n") {
        if reader.read_line(&mut header)? == 0 {
            return Ok(());
        }
    }
    if header.starts_with("POST ") {
        let len = header
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: ")?.parse::<usize>().ok())
            .unwrap_or_default();
        let mut body = vec![0; len];
        reader.read_exact(&mut body)?;
        fs::write(path, [header.as_bytes(), &body].concat())?;
    }
    Ok(())
}

fn spawn_mock_serve_listener(
    serve_sock: &Path,
) -> Option<(
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread::JoinHandle<()>,
)> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = std::os::unix::net::UnixListener::bind(serve_sock).ok()?;
    listener.set_nonblocking(true).ok()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let request = serve_sock.with_file_name("orientation.request");
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    assert!(read_mock_request(&mut conn, &request).is_ok());
                    let body = r#"{"ok":true,"frames_received":3,"input_connected":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    drop(conn.write_all(resp.as_bytes()));
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Some((stop, handle))
}

fn seed_fastpath_session(ctx: &SimctlContext, sock_dir: &Path, freeze_file: &Path) {
    let rec = xsim_simctl::store::SessionRecord {
        udid: SAMPLE_UDID.to_owned(),
        engine: "podman".to_owned(),
        container_name: "xsim-mock-fastpath".to_owned(),
        gpud_pid: None,
        serve_pid: None,
        serve_starttime: None,
        power_pid: None,
        container_pid: Some(std::process::id()),
        container_starttime: xsim_simctl::session::read_proc_starttime(std::process::id()),
        cgroup_freeze_path: Some(freeze_file.to_path_buf()),
        standby: false,
        socket_dir: sock_dir.to_path_buf(),
        session_dir: ctx
            .paths
            .state_dir
            .join("devices")
            .join(SAMPLE_UDID)
            .join("session"),
    };
    assert!(xsim_simctl::store::save_session_record(&ctx.paths, &rec).is_ok());
}

#[test]
fn standby_and_fast_resume_work_without_runtimes_dir() {
    use std::sync::atomic::Ordering;

    let root = unique_root("standby-fastpath");
    let sock_dir = root.join("sock");
    assert!(fs::create_dir_all(&sock_dir).is_ok());
    let Some((stop, srv_thread)) = spawn_mock_serve_listener(&sock_dir.join("serve.sock")) else {
        panic!("bind serve.sock failed");
    };

    // Point XSIM_RUNTIMES_DIR at a file (unreadable as a dir) to prove fast-path skips runtime discovery.
    let broken_rt_marker = root.join("not-a-runtimes-dir");
    assert!(fs::write(&broken_rt_marker, b"blocked").is_ok());
    let ctx = SimctlContext {
        paths: XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: broken_rt_marker,
            state_dir: root.join("state"),
        },
        engine: ContainerEngine::Podman,
        env_vars: BTreeMap::new(),
        stdin_bytes: None,
    };
    seed_fixed_udid_device(&ctx);
    let freeze_file = root.join("cgroup.freeze");
    assert!(fs::write(&freeze_file, "0\n").is_ok());
    seed_fastpath_session(&ctx, &sock_dir, &freeze_file);

    let sb_out = execute_simctl(
        &SimctlCommand::Standby {
            device: SAMPLE_UDID.to_owned(),
        },
        &ctx,
    );
    assert_eq!(sb_out.exit_code, EXIT_OK, "{}", sb_out.stderr);
    assert_eq!(
        fs::read_to_string(&freeze_file).ok().as_deref(),
        Some("1\n")
    );

    let boot_out = execute_simctl(
        &SimctlCommand::Boot {
            device: SAMPLE_UDID.to_owned(),
            options: xsim_simctl::BootOptions::default(),
        },
        &ctx,
    );
    assert_eq!(boot_out.exit_code, EXIT_OK, "{}", boot_out.stderr);
    assert_eq!(
        fs::read_to_string(&freeze_file).ok().as_deref(),
        Some("0\n")
    );
    let resumed_rec = xsim_simctl::store::load_session_record(&ctx.paths, SAMPLE_UDID)
        .ok()
        .flatten();
    assert_eq!(resumed_rec.map(|r| r.standby), Some(false));

    stop.store(true, Ordering::Relaxed);
    assert!(srv_thread.join().is_ok());
    assert!(fs::remove_dir_all(root).is_ok());
}

/// Recorded with a stopped simulator on macOS 26.6.
#[test]
fn a_stopped_simulator_refuses_work_on_its_apps_and_certificates() {
    let root = unique_root("stopped");
    let ctx = setup_fake_runtime(&root);
    let udid = run(&ctx, &["create", "Phone", "iPhone 17e"]).stdout;
    let (udid, app) = (udid.trim(), make_sample_app(&root));
    let app = app.to_str().unwrap();
    let id = "dev.stackflip.Sample";
    for args in [
        &["install", udid, app][..],
        &["uninstall", udid, id],
        &["get_app_container", udid, id],
        &["get_app_container", udid, id, "data"],
        &["keychain", udid, "reset"],
        &["keychain", udid, "add-cert", "/none.pem"],
        &["keychain", udid, "add-root-cert", "/none.pem"],
    ] {
        let refused = run(&ctx, args);
        assert_eq!(refused.exit_code, EXIT_INVALID_STATE, "{args:?}");
        assert_eq!(refused.stdout, "", "{args:?}");
        assert_eq!(
            refused.stderr,
            "An error was encountered processing the command (domain=com.apple.CoreSimulator.SimError, code=405):\nUnable to lookup in current state: Shutdown\n",
            "{args:?}"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

fn run(ctx: &SimctlContext, args: &[&str]) -> xsim_simctl::execute::SimctlOutcome {
    let tokens = args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    match parse_simctl_args(&tokens) {
        Ok(cmd) => execute_simctl(&cmd, ctx),
        Err(err) => xsim_simctl::execute::SimctlOutcome {
            exit_code: -1,
            stderr: err.to_string(),
            stdout: String::new(),
        },
    }
}

#[test]
fn create_and_shutdown_locale_preserve_other_preferences() {
    let root = unique_root("locale");
    let ctx = setup_fake_runtime(&root);
    let created = run(
        &ctx,
        &[
            "create",
            "--locale",
            "fr-CA",
            "--no-template",
            "Phone",
            "iPhone 17e",
        ],
    );
    assert_eq!(created.exit_code, 0, "{}", created.stderr);
    let id = created.stdout.trim();
    let path = device_layout(&ctx.paths, id)
        .data_dir
        .join("Library/Preferences/.GlobalPreferences.plist");
    let query = || run(&ctx, &["ui", id, "locale"]);
    assert_eq!(query().stdout, "fr_CA\n");
    let mut prefs: plist::Dictionary = plist::from_file(&path).unwrap();
    assert_eq!(
        prefs["AppleLanguages"].as_array().unwrap(),
        &[plist::Value::from("fr-CA"), plist::Value::from("en-US")]
    );
    prefs.remove("AppleLocale");
    prefs.insert("Keep".to_owned(), true.into());
    plist::to_file_xml(&path, &prefs).unwrap();
    assert_eq!(query().stdout, "fr_CA\n");
    assert_eq!(run(&ctx, &["ui", id, "locale", "en_US"]).exit_code, 0);
    let saved: plist::Dictionary = plist::from_file(&path).unwrap();
    assert_eq!(saved["Keep"].as_boolean(), Some(true));
    assert_eq!(
        saved["AppleLanguages"].as_array().unwrap(),
        &[plist::Value::from("en-US")]
    );
    assert_eq!(query().stdout, "en_US\n");
    fs::write(&path, b"broken").unwrap();
    assert_ne!(run(&ctx, &["ui", id, "locale", "fr_FR"]).exit_code, 0);
    assert_eq!(fs::read(&path).unwrap(), b"broken");
    fs::remove_file(path).unwrap();
    assert_eq!(query().stdout, "en_US\n");
    for args in [
        ["ui", id, "keyboard"],
        ["ui", id, "memory_warning"],
        ["biometric", id, "status"],
    ] {
        assert_eq!(run(&ctx, &args).exit_code, EXIT_INVALID_STATE);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn logs_accept_symlinked_ancestors_and_lossy_text_but_reject_linked_roots() {
    use std::os::unix::fs::symlink;
    let root = unique_root("log-links");
    let mut ctx = setup_fake_runtime(&root);
    symlink(&root, root.join("parent")).unwrap();
    ctx.paths.state_dir = root.join("parent/state");
    seed_fixed_udid_device(&ctx);
    let layout = device_layout(&ctx.paths, SAMPLE_UDID);
    fs::create_dir_all(&layout.logs_dir).unwrap();
    fs::write(
        layout.logs_dir.join("mixed.log"),
        b"\xff\nready\nready \xfe\n",
    )
    .unwrap();
    fs::create_dir(root.join("outside")).unwrap();
    fs::write(root.join("outside/other.log"), "ready outside").unwrap();
    symlink(root.join("outside"), &layout.host_logs_dir).unwrap();
    let out = run(&ctx, &["log", SAMPLE_UDID, "show", "--predicate", "ready"]);
    assert_eq!(out.exit_code, EXIT_OK, "{}", out.stderr);
    assert_eq!(
        out.stdout,
        "[mixed.log] ready\n[mixed.log] ready \u{fffd}\n"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stream_restarts_after_truncation_and_tracks_appends_by_byte_offset() {
    let root = unique_root("truncate");
    let ctx = setup_fake_runtime(&root);
    seed_fixed_udid_device(&ctx);
    let logs = device_layout(&ctx.paths, SAMPLE_UDID).logs_dir;
    fs::create_dir_all(&logs).unwrap();
    let file = logs.join("current.log");
    fs::write(&file, "old history that is longer than the new log\n").unwrap();
    fs::write(logs.join("unchanged.log"), "do not replay\n").unwrap();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(250));
        fs::write(&file, b"after \xff\n").unwrap();
        thread::sleep(Duration::from_millis(250));
        let mut append = fs::OpenOptions::new().append(true).open(file).unwrap();
        append.write_all(b"next\n").unwrap();
    });
    let out = run(&ctx, &["log", SAMPLE_UDID, "stream", "--timeout", "1"]);
    writer.join().unwrap();
    assert_eq!(out.exit_code, EXIT_OK, "{}", out.stderr);
    assert_eq!(
        out.stdout,
        "[current.log] after \u{fffd}\n[current.log] next\n"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn log_stream_timeout_is_limited_to_one_day() {
    let parse = |seconds| {
        parse_simctl_args(&["log", SAMPLE_UDID, "stream", "--timeout", seconds].map(str::to_owned))
    };
    assert!(parse("86400s").is_ok());
    for value in ["0", "86401", "999999999"] {
        assert!(matches!(
            parse(value),
            Err(xsim_simctl::SimctlParseError::UnknownFlag {
                subcommand: "log",
                ..
            })
        ));
    }
}

#[test]
fn predicates_match_fields_in_nested_reports_and_skip_symlinks() {
    let root = unique_root("logs");
    let ctx = setup_fake_runtime(&root);
    seed_fixed_udid_device(&ctx);
    let layout = device_layout(&ctx.paths, SAMPLE_UDID);
    let reports = layout.data_dir.join("Library/Logs/DiagnosticReports");
    let deep = reports.join("a/b/c/d/e/f/g/h");
    fs::create_dir_all(deep.join("too-deep")).unwrap();
    fs::create_dir_all(&layout.logs_dir).unwrap();
    let line = r#"{"process":"Health","eventMessage":"Café ready","subsystem":"com.demo","category":"app"}"#;
    fs::write(deep.join("nested.ips"), line).unwrap();
    fs::write(deep.join("too-deep/skip.ips"), line).unwrap();
    fs::write(root.join("skip.log"), line).unwrap();
    std::os::unix::fs::symlink(root.join("skip.log"), reports.join("link")).unwrap();
    std::os::unix::fs::symlink(&root, reports.join("loop")).unwrap();
    fs::write(
        layout.logs_dir.join("session.log"),
        concat!(
            "{\"process\":\"Other\",\"eventMessage\":\"Health\",\"category\":\"excluded\"}\n",
            "{\"process\":\"Demo\",\"composedMessage\":\"started\"}\n",
            "2026-01-01 SpringBoard[12:34] [com.example:ui] changed\n"
        ),
    )
    .unwrap();
    let show = |pred| run(&ctx, &["log", SAMPLE_UDID, "show", "--predicate", pred]);
    let expected = format!("[nested.ips] {line}\n");
    for pred in [
        r#"process == "Health""#,
        r#"process CONTAINS[cd] "eAL" AND eventMessage CONTAINS[cd] "CAFE""#,
        r#"(subsystem == "com.demo" OR category == "excluded") AND NOT (process == "Other")"#,
        r#"category == "app" OR process == "Other" AND category == "app""#,
        "ReAdY",
    ] {
        assert_eq!(show(pred).stdout, expected, "{pred}");
    }
    assert_eq!(
        show(r#"process == "SpringBoard" AND category == "ui""#)
            .stdout
            .lines()
            .count(),
        1
    );
    assert_eq!(
        show(r#"composedMessage CONTAINS[cd] "START""#)
            .stdout
            .lines()
            .count(),
        1
    );
    assert_eq!(
        show(r#"process == "Health" AND ("#).exit_code,
        xsim_simctl::EXIT_USAGE
    );
    let streamed = run(
        &ctx,
        &[
            "log",
            SAMPLE_UDID,
            "stream",
            "--timeout",
            "1",
            "--predicate",
            r#"eventMessage CONTAINS[cd] "ready""#,
        ],
    );
    assert_eq!(streamed.stdout, expected);
    fs::remove_dir_all(root).unwrap();
}

const MOCK_ENGINE: &str = r"#!/usr/bin/python3
import pathlib, sys
out, err, binary = map(pathlib.Path,sys.argv[15:18])
args = sys.argv[18:sys.argv.index('--')]
assert binary.name == 'xsim-appctl'
cmd = ' '.join(args)
calls = out.parent / 'calls'
with calls.open('a') as log:
    print(cmd,file=log)
if cmd == 'openurl App-prefs:':
    if calls.read_text().count(cmd) < 3:
        err.write_text('FBSOpenApplicationServiceErrorDomain Code=3 ProcessExited')
        sys.exit(1)
elif cmd == 'openurl bad:test':
    err.write_text('FBSOpenApplicationServiceErrorDomain Code=30')
    sys.exit(7)
elif cmd.startswith('keychain-add-root '):
    assert args[1].startswith('/Volumes/SystemRoot/') and '/staging/' in args[1]
    assert (out.parent.parent / 'staging' / pathlib.Path(args[1]).name).read_bytes().startswith(b'0')
out.write_text({
    'ui-keyboard get':'shown', 'ui-keyboard toggle':'hidden',
    'ui-locale get':'it_IT', 'biometric status':'unenrolled',
    'biometric enroll':'enrolled'
}.get(cmd,'ignored') + '\n')
";

fn prepare_mock_session(ctx: &SimctlContext, root: &Path) -> std::io::Result<PathBuf> {
    seed_fixed_udid_device(ctx);
    let bridge = ctx.paths.runtimes_dir.join("ios-26.5/bridges");
    fs::create_dir_all(&bridge)?;
    fs::write(bridge.join("xsim-appctl"), b"mock")?;
    let freeze = root.join("freeze");
    fs::write(&freeze, "0\n")?;
    seed_fastpath_session(ctx, root, &freeze);
    let layout = device_layout(&ctx.paths, SAMPLE_UDID);
    fs::create_dir_all(&layout.logs_dir)?;
    let spawn = serde_json::json!({
        "sim_label":"test","overlay_darwin":"/overlay","helpers_darwin":"/helpers",
        "liblaunch_sim":"/liblaunch","data_darwin":"/data","logs_darwin":layout.logs_dir,"env":{}
    });
    fs::write(layout.session_dir.join("spawn-env.json"), spawn.to_string())?;
    Ok(layout.logs_dir.join("calls"))
}

// Isolate the mock engine PATH from parallel tests and the user's container engine.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "Read the private child test marker at the process boundary"
)]
fn booted_guest_commands_and_url_retry() {
    if let Some(root) = std::env::var_os("XSIM_PHASE_F_MOCK_CHILD") {
        check_guest_calls(Path::new(&root)).unwrap();
        return;
    }
    let root = unique_root("mock");
    fs::create_dir_all(&root).unwrap();
    let engine = root.join("podman");
    fs::write(&engine, MOCK_ENGINE).unwrap();
    test_support::make_executable(&engine).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "booted_guest_commands_and_url_retry",
            "--nocapture",
        ])
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .env("XSIM_PHASE_F_MOCK_CHILD", &root)
        .output()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
}

fn check_guest_calls(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let ctx = setup_fake_runtime(root);
    let calls = prepare_mock_session(&ctx, root)?;
    let (stop, server) =
        spawn_mock_serve_listener(&root.join("serve.sock")).ok_or("mock listener")?;
    let check = |args: &[&str], stdout: &str| {
        let outcome = run(&ctx, args);
        assert_eq!(outcome.exit_code, 0, "{args:?} {}", outcome.stderr);
        assert_eq!(outcome.stdout, stdout, "{args:?}");
    };
    check_ui_and_sensors(&ctx, root, check)?;
    for url in [
        "App-prefs:",
        "prefs:",
        "app-settings:",
        "http://example.org",
        "https://example.org",
    ] {
        check(&["openurl", "booted", url], "");
    }
    assert_eq!(run(&ctx, &["openurl", "booted", "bad:test"]).exit_code, 7);
    check_live_certs(&ctx, root)?;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(server.join().is_ok());
    let log = fs::read_to_string(calls)?;
    assert_eq!(log.matches("keychain-add-root ").count(), 3);
    assert_eq!(log.matches("openurl App-prefs:").count(), 3);
    assert_eq!(log.matches("openurl bad:test").count(), 1);
    for expected in [
        "ui-memory-warning",
        "ui-keyboard show",
        "ui-keyboard hide",
        "ui-locale it-IT",
        "ui-locale get",
        "rotate landscape-left",
        "keychain-reset",
        "biometric status",
        "biometric enroll",
        "biometric unenroll",
        "biometric match touch",
        "biometric nonmatch auto",
        "location-start --interval 0.25 --speed 1.5 --distance 10 -1 2 3 4",
        "location-start --interval 2 1 2 3 4",
    ] {
        assert!(
            log.lines().any(|cmd| cmd == expected),
            "{expected} absent from {log}"
        );
    }
    Ok(())
}

fn check_ui_and_sensors(
    ctx: &SimctlContext,
    root: &Path,
    check: impl Fn(&[&str], &str),
) -> Result<(), Box<dyn std::error::Error>> {
    check(&["ui", "booted", "keyboard"], "shown\n");
    check(&["ui", "booted", "keyboard", "toggle"], "hidden\n");
    check(&["ui", "booted", "keyboard", "show"], "");
    check(&["ui", "booted", "keyboard", "hide"], "");
    check(&["ui", "booted", "memory_warning"], "");
    check(&["ui", "booted", "orientation", "landscape-left"], "");
    let request = fs::read_to_string(root.join("orientation.request"))?;
    assert!(request.starts_with("POST /control/orientation?state_only=1 HTTP/1.1"));
    assert!(request.ends_with("\r\n\r\nlandscape-left"));
    check(&["ui", "booted", "locale", "it-IT"], "");
    let path = device_layout(&ctx.paths, SAMPLE_UDID)
        .data_dir
        .join("Library/Preferences/.GlobalPreferences.plist");
    let prefs: plist::Dictionary = plist::from_file(path)?;
    assert_eq!(
        prefs.get("AppleLocale").and_then(plist::Value::as_string),
        Some("it_IT")
    );
    check(&["ui", "booted", "locale"], "it_IT\n");
    check(&["biometric", "booted", "status"], "unenrolled\n");
    check(
        &["biometric", "booted", "status", "-j", "--type", "face"],
        "{\"enrolled\":false}\n",
    );
    check(&["biometric", "booted", "enroll"], "");
    check(&["biometric", "booted", "unenroll"], "");
    check(
        &["biometric", "booted", "match", "--type", "touch", "--json"],
        "{\"ok\":true}\n",
    );
    check(&["biometric", "booted", "nonmatch"], "");
    check(
        &[
            "location",
            "booted",
            "start",
            "--rate",
            "4",
            "--distance",
            "10",
            "--speed",
            "1.5",
            "-1,2",
            "3,4",
        ],
        "",
    );
    check(
        &[
            "location",
            "booted",
            "start",
            "--interval",
            "2",
            "1,2",
            "3,4",
        ],
        "",
    );
    Ok(())
}

fn check_live_certs(ctx: &SimctlContext, root: &Path) -> std::io::Result<()> {
    const PEM: &str = "-----BEGIN CERTIFICATE-----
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
    let mut live = ctx.clone();
    live.stdin_bytes = Some(PEM.repeat(2).into_bytes());
    let out = run(&live, &["keychain", "booted", "add-root-cert", "-"]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let stage = device_layout(&ctx.paths, SAMPLE_UDID)
        .session_dir
        .join("staging");
    assert!(fs::read_dir(stage).is_ok_and(|mut entries| entries.next().is_none()));

    let mut add = |pem: &str| {
        live.stdin_bytes = Some(pem.as_bytes().to_vec());
        run(&live, &["keychain", "booted", "add-cert", "-"]).exit_code
    };
    assert_eq!(add(PEM), 0);
    assert_ne!(add("-----BEGIN CERTIFICATE-----\nMAgCAQEEAWFiYw=="), 0);
    assert_ne!(add("not a certificate"), 0);
    let keychains = device_layout(&ctx.paths, SAMPLE_UDID)
        .data_dir
        .join("Library/Keychains");
    let store = keychains.join("xsim-certs");
    for name in ["extra-roots.pem", "extra-certs.pem", "index.json"] {
        assert!(store.join(name).is_file(), "{name}");
    }
    assert_trust_store(&keychains.join("TrustStore.sqlite3"), &root_der(root, PEM)?)?;
    assert_eq!(run(ctx, &["keychain", "booted", "reset"]).exit_code, 0);
    assert!(!store.exists());
    Ok(())
}

fn root_der(root: &Path, pem: &str) -> std::io::Result<PathBuf> {
    let script = "import ssl,sys; sys.stdout.buffer.write(ssl.PEM_cert_to_DER_cert(sys.argv[1]))";
    let der = std::process::Command::new("python3")
        .args(["-I", "-c", script, pem])
        .output()?;
    assert!(der.status.success());
    let path = root.join("root.der");
    fs::write(&path, der.stdout)?;
    Ok(path)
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
fn installed_iphone_profiles_match_runtime_and_create_by_name_or_id()
-> Result<(), Box<dyn std::error::Error>> {
    let root = unique_root("profiles");
    let ctx = setup_fake_runtime(&root);
    let mut entries: Vec<xsim_simctl::DeviceTypeEntry> =
        serde_json::from_str(include_str!("../fixtures/iphone_profiles.json"))?;
    assert_ne!(
        run(&ctx, &["create", "Missing", "iPhone 11"]).exit_code,
        EXIT_OK
    );
    for entry in &mut entries {
        let bundle = root.join("coresim").join(&entry.bundle_path);
        entry.bundle_path = bundle.display().to_string();
        let resources = bundle.join("Contents/Resources");
        fs::create_dir_all(&resources)?;
        write_test_plist(
            &bundle.join("Contents/Info.plist"),
            &entry.identifier,
            "profile",
        );
        let mut profile = plist::Dictionary::new();
        for (key, n) in [
            ("mainScreenWidth", 828),
            ("mainScreenHeight", 1792),
            ("mainScreenScale", 2),
        ] {
            profile.insert(key.into(), plist::Value::Integer(n.into()));
        }
        profile.insert(
            "modelIdentifier".into(),
            plist::Value::String(entry.model_identifier.clone()),
        );
        plist::Value::Dictionary(profile).to_file_binary(resources.join("profile.plist"))?;
    }
    let list: xsim_simctl::FullListJson =
        serde_json::from_str(&run(&ctx, &["list", "--json"]).stdout)?;
    assert_eq!(list.devicetypes, entries);
    assert_eq!(
        list.runtimes
            .first()
            .ok_or("missing runtime")?
            .supported_device_types
            .iter()
            .map(|entry| (&entry.name, &entry.identifier, &entry.bundle_path))
            .collect::<Vec<_>>(),
        entries
            .iter()
            .map(|entry| (&entry.name, &entry.identifier, &entry.bundle_path))
            .collect::<Vec<_>>()
    );
    for entry in &entries {
        for selector in [&entry.name, &entry.identifier] {
            let out = run(&ctx, &["create", "Demo", selector]);
            assert_eq!(out.exit_code, EXIT_OK, "{}", out.stderr);
            let devices = xsim_simctl::store::load_device_set(&ctx.paths)?;
            assert!(devices.devices.iter().any(
                |d| d.udid == out.stdout.trim() && d.device_type_identifier == entry.identifier
            ));
        }
    }
    fs::remove_dir_all(root)?;
    Ok(())
}
