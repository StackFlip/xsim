//! Golden Apple `xcrun simctl` schema parity, offline lifecycle, and live screenshot integration tests.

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
use xsim_simctl::execute::{SimctlContext, execute_simctl};
use xsim_simctl::session::screenshot_device;
use xsim_simctl::store::DeviceSet;
use xsim_simctl::{
    EXIT_INVALID_DEVICE, EXIT_INVALID_STATE, EXIT_OK, SimctlCommand, parse_simctl_args,
};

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
        image: "localhost/xsim-runtime:wave6.29".to_owned(),
        runtime_root: rt_root,
        runtime_version: "26.5".to_owned(),
        runtime_build: "23F77".to_owned(),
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
        },
        &ctx,
    );
    assert_eq!(created.exit_code, EXIT_OK);
    let udid = created.stdout.trim().to_owned();
    assert_eq!(udid.len(), 36);

    let inst = execute_simctl(
        &SimctlCommand::Install {
            device: udid.clone(),
            app_path: make_sample_app(&root),
        },
        &ctx,
    );
    assert_eq!(inst.exit_code, EXIT_OK);

    let container = execute_simctl(
        &SimctlCommand::GetAppContainer {
            device: udid.clone(),
            bundle_id: "dev.stackflip.Sample".to_owned(),
            kind: xsim_simctl::AppContainerKind::App,
        },
        &ctx,
    );
    assert_eq!(container.exit_code, EXIT_OK);
    assert!(
        PathBuf::from(container.stdout.trim())
            .join("Info.plist")
            .is_file()
    );

    let shut_err = execute_simctl(
        &SimctlCommand::Shutdown {
            device: udid.clone(),
            standby: false,
        },
        &ctx,
    );
    assert_eq!(shut_err.exit_code, EXIT_INVALID_STATE);

    let booted_err = execute_simctl(
        &SimctlCommand::Shutdown {
            device: "booted".to_owned(),
            standby: false,
        },
        &ctx,
    );
    assert_eq!(booted_err.exit_code, EXIT_INVALID_DEVICE);

    let erased = execute_simctl(
        &SimctlCommand::Erase {
            target: xsim_simctl::EraseTarget::Device(udid.clone()),
        },
        &ctx,
    );
    assert_eq!(erased.exit_code, EXIT_OK);

    let deleted = execute_simctl(
        &SimctlCommand::Delete {
            target: xsim_simctl::DeleteTarget::Device(udid),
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
        http_listen: None,
        ffmpeg_bin: PathBuf::from("ffmpeg"),
        verbosity: LogVerbosity::Quiet,
        a11y_socket: None,
        audio_socket: None,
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
            assert_eq!(screenshot_device(&serve, &out_png), Ok(None));
            assert!(out_png.is_file());
            let raw_png = screenshot_device(&serve, Path::new("-"));
            assert!(raw_png.is_ok());
            if let Ok(maybe_bytes) = raw_png {
                assert!(maybe_bytes.is_some());
            }
        }
        drop(handle);
    }
    assert!(fs::remove_dir_all(root).is_ok());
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
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let mut buf = [0_u8; 256];
                    drop(std::io::Read::read(&mut conn, &mut buf));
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
            fresh: false,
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
