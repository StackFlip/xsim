//! Integration tests for Milestone 4 (`simctl a11y`: semantic refs, diff,
//! WCAG 2.1 contrast/label/`44pt` target audit, pure-Rust PNG OCR, and `@ref` tap dispatch).

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_serve::InputEvent;
use xsim_serve::auth::ServeOptions;
use xsim_serve::config::{AudioBackendKind, LogVerbosity, ServeConfig};
use xsim_serve::server::ServeHandle;
use xsim_simctl::a11y::{
    A11yAuditReport, A11ySnapshot, audit_accessibility, build_snapshot_from_inputs,
    contrast_ratio_from_luminance, decode_png_rgba, diff_snapshots, extract_ocr_regions,
    glyph_bitmap_5x7, relative_luminance,
};
use xsim_simctl::execute::{SimctlContext, SimctlOutcome, execute_simctl};
use xsim_simctl::session::read_proc_starttime;
use xsim_simctl::store::{
    DeviceSet, SessionRecord, StoredDevice, device_layout, save_device_set, save_session_record,
};
use xsim_simctl::{EXIT_OK, EXIT_USAGE, parse_simctl_args};

fn fresh_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/xa11y-{label}-{}-{nanos}", std::process::id()));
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
    match parse_simctl_args(&owned) {
        Ok(parsed) => execute_simctl(&parsed, ctx),
        Err(err) => SimctlOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: err.to_string(),
            raw_stdout: None,
        },
    }
}

fn draw_text_png(
    width: u32,
    height: u32,
    bg: [u8; 4],
    fg: [u8; 4],
    lines: &[(u32, u32, u32, &str)],
) -> Vec<u8> {
    let px_count = usize::try_from(width * height).unwrap_or(0);
    let mut rgba = vec![0_u8; px_count * 4];
    for chunk in rgba.as_chunks_mut::<4>().0 {
        chunk.copy_from_slice(&bg);
    }
    for &(start_x, start_y, scale, text) in lines {
        let mut cursor_x = start_x;
        for ch in text.chars() {
            if let Some(rows) = glyph_bitmap_5x7(ch) {
                stamp_glyph(&mut rgba, width, height, cursor_x, start_y, scale, rows, fg);
            }
            cursor_x += 7 * scale;
        }
    }
    encode_rgba_png(width, height, &rgba)
}

#[expect(clippy::too_many_arguments, reason = "synthetic bitmap stamp helper")]
fn stamp_glyph(
    rgba: &mut [u8],
    img_w: u32,
    img_h: u32,
    x0: u32,
    y0: u32,
    scale: u32,
    rows: [u8; 7],
    fg: [u8; 4],
) {
    for (ry, &bits) in rows.iter().enumerate() {
        for rx in 0..5_u32 {
            if (bits & (1_u8 << (4 - rx))) == 0 {
                continue;
            }
            for sy in 0..scale {
                for sx in 0..scale {
                    put_pixel(
                        rgba,
                        img_w,
                        img_h,
                        x0 + rx * scale + sx,
                        y0 + u32::try_from(ry).unwrap_or(0) * scale + sy,
                        fg,
                    );
                }
            }
        }
    }
}

fn put_pixel(rgba: &mut [u8], img_w: u32, img_h: u32, px: u32, py: u32, fg: [u8; 4]) {
    if px >= img_w || py >= img_h {
        return;
    }
    let off = usize::try_from((py * img_w + px) * 4).unwrap_or(0);
    if let Some(dst) = rgba.get_mut(off..off + 4) {
        dst.copy_from_slice(&fg);
    }
}

fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let writer = enc.write_header();
        assert!(writer.is_ok());
        if let Ok(mut w) = writer {
            assert!(w.write_image_data(rgba).is_ok());
        }
    }
    out
}

#[test]
fn ocr_rejects_oversized_png_headers_before_decoding_pixels() {
    for (width, height, reason) in [
        (1_000_000, 1_000_000, "dimensions"),
        (8193, 1, "dimensions"),
        (1, 8193, "dimensions"),
        (8192, 4097, "RGBA byte limit"),
    ] {
        // Grayscale fits the raw frame cap in the last case but expands past it.
        let mut image = Vec::new();
        {
            let mut writer = png::Encoder::new(&mut image, width, height)
                .write_header()
                .unwrap();
            writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
        }
        let err = decode_png_rgba(&image).unwrap_err();
        assert!(err.contains(reason), "{err}");
    }
}

#[test]
fn pure_rust_ocr_extracts_light_and_dark_text_without_external_tools() {
    let root = fresh_temp_dir("ocr");
    let ctx = make_ctx(&root);

    let light_png = draw_text_png(
        420,
        140,
        [255, 255, 255, 255],
        [15, 15, 15, 255],
        &[(20, 20, 3, "Sign In"), (20, 80, 3, "OK 42%")],
    );
    let img = decode_png_rgba(&light_png);
    assert!(img.is_ok());
    let regions = img.as_ref().map_or_default(extract_ocr_regions);
    let joined: String = regions
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("Sign In"), "OCR regions={regions:?}");
    assert!(joined.contains("OK 42%"), "OCR regions={regions:?}");

    let dark_png = draw_text_png(
        360,
        90,
        [18, 20, 24, 255],
        [245, 248, 255, 255],
        &[(24, 24, 3, "Cancel")],
    );
    let png_path = root.join("dark.png");
    assert!(fs::write(&png_path, dark_png).is_ok());
    let res = run_cmd(
        &ctx,
        &["a11y", "ocr", &png_path.display().to_string(), "--json"],
    );
    assert_eq!(res.exit_code, EXIT_OK, "stderr: {}", res.stderr);
    let parsed: Vec<Value> = serde_json::from_str(&res.stdout).unwrap_or_default();
    assert!(
        parsed
            .iter()
            .any(|v| v.get("text").and_then(Value::as_str) == Some("Cancel")),
        "parsed={parsed:?}"
    );
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn snapshot_diff_wcag_contrast_missing_label_and_target_size_audit() {
    let root = fresh_temp_dir("audit");
    let ctx = make_ctx(&root);

    // Pure black on pure white is 21.0:1 WCAG contrast ratio.
    let black = relative_luminance(0, 0, 0);
    let white = relative_luminance(255, 255, 255);
    assert!((contrast_ratio_from_luminance(black, white) - 21.0).abs() < 0.05);

    // Paint a low-contrast button region at (300, 100, 160x60) in gray-on-gray.
    let png_bytes = draw_text_png(
        600,
        300,
        [235, 235, 235, 255],
        [185, 185, 185, 255],
        &[(315, 118, 3, "Pay")],
    );
    assert_ne!(png_bytes, Vec::<u8>::new());

    let tree_v1 = r#"[
      {"role": "XCUIElementTypeButton", "label": "Continue", "identifier": "btn.cont", "x": 30, "y": 40, "width": 200, "height": 150, "fg_rgba": {"r": 0, "g": 0, "b": 0, "a": 255}, "bg_rgba": {"r": 255, "g": 255, "b": 255, "a": 255}},
      {"role": "XCUIElementTypeButton", "label": "", "identifier": "btn.empty", "x": 300, "y": 100, "width": 90, "height": 90}
    ]"#;
    let tree_v2 = r#"[
      {"role": "XCUIElementTypeButton", "label": "Continue Now", "identifier": "btn.cont", "x": 30, "y": 40, "width": 200, "height": 150, "fg_rgba": {"r": 0, "g": 0, "b": 0, "a": 255}, "bg_rgba": {"r": 255, "g": 255, "b": 255, "a": 255}},
      {"role": "XCUIElementTypeButton", "label": "", "identifier": "btn.empty", "x": 300, "y": 100, "width": 90, "height": 90}
    ]"#;
    let tree_path = root.join("tree.json");
    let png_path = root.join("screen.png");
    let snap1_path = root.join("snap1.json");
    assert!(fs::write(&tree_path, tree_v1).is_ok());
    assert!(fs::write(&png_path, &png_bytes).is_ok());

    let snap_out = run_cmd(
        &ctx,
        &[
            "a11y",
            "snapshot",
            "SIM-1",
            "--tree",
            &tree_path.display().to_string(),
            "--screenshot",
            &png_path.display().to_string(),
            "-o",
            &snap1_path.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(snap_out.exit_code, EXIT_OK, "stderr: {}", snap_out.stderr);
    let snap1: A11ySnapshot =
        serde_json::from_str(&snap_out.stdout).unwrap_or_else(|_| panic_fallback_snapshot());
    assert_eq!(snap1.nodes.first().map(|n| n.ref_id.as_str()), Some("@e1"));

    let snap2 = build_snapshot_from_inputs("SIM-1", Some(tree_v2), Some(&png_bytes), 3.0, false);
    assert!(snap2.is_ok());
    if let Ok(s2) = snap2 {
        let diff = diff_snapshots(&snap1, &s2);
        assert!(diff.changed);
        assert_eq!(diff.modified.len(), 1);
    }

    let audit = run_cmd(
        &ctx,
        &[
            "a11y",
            "audit",
            &snap1_path.display().to_string(),
            "--screenshot",
            &png_path.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(audit.exit_code, 1);
    let report: A11yAuditReport =
        serde_json::from_str(&audit.stdout).unwrap_or_else(|_| audit_accessibility(&snap1, None));
    assert!(report.issues.iter().any(|i| i.rule == "missing-label"));
    assert!(report.issues.iter().any(|i| i.rule == "min-target-size"));
    assert!(report.issues.iter().any(|i| i.rule == "wcag-contrast"));
    assert!(fs::remove_dir_all(&root).is_ok());
}

fn panic_fallback_snapshot() -> A11ySnapshot {
    A11ySnapshot {
        schema: String::new(),
        rev: String::new(),
        source: String::new(),
        device_udid: String::new(),
        screen_width_px: 1,
        screen_height_px: 1,
        scale: 3.0,
        nodes: Vec::new(),
        ocr_regions: Vec::new(),
        metadata: BTreeMap::new(),
    }
}

fn spawn_mock_serve_sock(
    sock_path: &Path,
    png_bytes: Vec<u8>,
) -> (Arc<AtomicBool>, thread::JoinHandle<Vec<InputEvent>>) {
    spawn_mock_display(
        sock_path,
        Some(png_bytes),
        br#"{"ok":true,"frames_received":1,"input_connected":true}"#,
    )
}

fn spawn_mock_display(
    sock_path: &Path,
    png_bytes: Option<Vec<u8>>,
    health: &'static [u8],
) -> (Arc<AtomicBool>, thread::JoinHandle<Vec<InputEvent>>) {
    let stop = Arc::new(AtomicBool::new(false));
    let listener = UnixListener::bind(sock_path);
    assert!(listener.is_ok());
    let Ok(srv) = listener else {
        return (stop, thread::spawn(Vec::new));
    };
    assert!(srv.set_nonblocking(true).is_ok());
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let mut events = Vec::new();
        while !stop_flag.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = srv.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            handle_mock_serve_conn(&mut stream, png_bytes.as_deref(), health, &mut events);
        }
        events
    });
    (stop, handle)
}

fn handle_mock_serve_conn(
    stream: &mut UnixStream,
    png_bytes: Option<&[u8]>,
    health: &[u8],
    events: &mut Vec<InputEvent>,
) {
    let mut buf = [0_u8; 4096];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    let req = buf.get(..n).unwrap_or(&[]);
    let header_end = req.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(0) + 4;
    let head = String::from_utf8_lossy(req.get(..header_end).unwrap_or(&[]));
    if head.starts_with("GET /health ") {
        send_http_bytes(stream, "application/json", health);
    } else if head.starts_with("GET /screenshot.png ") {
        assert!(
            png_bytes.is_some(),
            "unexpected screenshot for a coordinate tap"
        );
        send_http_bytes(stream, "image/png", png_bytes.unwrap_or_default());
    } else if head.starts_with("POST /input ") {
        let body = req.get(header_end..).unwrap_or(&[]);
        if let Ok(ev) = InputEvent::decode(body) {
            events.push(ev);
        }
        send_http_bytes(stream, "application/json", br#"{"forwarded":1}"#);
    }
}

fn send_http_bytes(stream: &mut UnixStream, ctype: &str, body: &[u8]) {
    let hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    drop(stream.write_all(hdr.as_bytes()));
    drop(stream.write_all(body));
}

fn seed_booted_device(ctx: &SimctlContext, udid: &str, socket_dir: &Path) {
    let layout = device_layout(&ctx.paths, udid);
    assert!(fs::create_dir_all(&layout.session_dir).is_ok());
    assert!(fs::create_dir_all(&layout.data_dir).is_ok());
    assert!(fs::create_dir_all(socket_dir).is_ok());
    assert!(
        save_device_set(
            &ctx.paths,
            &DeviceSet {
                devices: vec![StoredDevice {
                    udid: udid.to_owned(),
                    name: "A11yPhone".to_owned(),
                    device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-16"
                        .to_owned(),
                    runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
                    created_at_epoch_s: 1,
                    last_booted_at: Some("2".to_owned()),
                }],
                ..DeviceSet::default()
            }
        )
        .is_ok()
    );
    let pid = std::process::id();
    let rec = SessionRecord {
        udid: udid.to_owned(),
        engine: "podman".to_owned(),
        container_name: "test".to_owned(),
        gpud_pid: None,
        serve_pid: Some(pid),
        serve_starttime: read_proc_starttime(pid),
        power_pid: None,
        container_pid: Some(pid),
        container_starttime: read_proc_starttime(pid),
        cgroup_freeze_path: None,
        standby: false,
        socket_dir: socket_dir.to_path_buf(),
        session_dir: layout.session_dir,
    };
    assert!(save_session_record(&ctx.paths, &rec).is_ok());
}

#[test]
fn coordinate_tap_uses_rotated_health_without_fetching_pixels()
-> Result<(), Box<dyn std::error::Error>> {
    let root = fresh_temp_dir("tap-health");
    let ctx = make_ctx(&root);
    let udid = "CCCCCCCC-3333-4333-8333-333333333333";
    seed_booted_device(&ctx, udid, &root);
    let health = br#"{"ok":true,"input_connected":true,"frames_received":1,
        "width":200,"height":400,"orientation":"landscape-right"}"#;
    let (stop, server) = spawn_mock_display(&root.join("serve.sock"), None, health);
    let tap = run_cmd(&ctx, &["a11y", "tap", udid, "300,100", "--json"]);
    stop.store(true, Ordering::Relaxed);
    let events = server.join().map_err(|_| "unexpected screenshot request")?;
    fs::remove_dir_all(root)?;
    assert_eq!(tap.exit_code, EXIT_OK, "{}", tap.stderr);
    assert!(matches!(
        events.first(),
        Some(InputEvent::TouchDown {
            x_norm_bp: 7500,
            y_norm_bp: 5000
        })
    ));
    Ok(())
}

#[test]
fn live_serve_screenshot_ocr_snapshot_tap_and_negative_space_rejections() {
    let root = fresh_temp_dir("tap");
    let ctx = make_ctx(&root);
    let udid = "CCCCCCCC-3333-4333-8333-333333333333";
    seed_booted_device(&ctx, udid, &root);
    let sock = root.join("serve.sock");

    let png = draw_text_png(
        400,
        200,
        [255, 255, 255, 255],
        [0, 0, 0, 255],
        &[(100, 60, 3, "Go")],
    );
    let (stop_srv, srv_handle) = spawn_mock_serve_sock(&sock, png);

    let snap = run_cmd(&ctx, &["a11y", "snapshot", udid, "--ocr", "--text"]);
    assert_eq!(snap.exit_code, EXIT_OK, "stderr: {}", snap.stderr);
    assert!(snap.stdout.contains("@e1"));
    assert!(snap.stdout.contains("Go"));

    let tap = run_cmd(&ctx, &["a11y", "tap", udid, "@e1", "--json"]);
    assert_eq!(tap.exit_code, EXIT_OK, "stderr: {}", tap.stderr);

    // Direct <x>,<y> tap uses true live 400x200 /screenshot.png bounds (not 1170x2532 fallback).
    let xy_tap = run_cmd(&ctx, &["a11y", "tap", udid, "200,100", "--json"]);
    assert_eq!(xy_tap.exit_code, EXIT_OK, "stderr: {}", xy_tap.stderr);
    let xy_json: Value = serde_json::from_str(&xy_tap.stdout).unwrap_or(Value::Null);
    assert_eq!(xy_json.get("x_norm_bp").and_then(Value::as_u64), Some(5000));
    assert_eq!(xy_json.get("y_norm_bp").and_then(Value::as_u64), Some(5000));

    // Snapshot with --tree on a booted device still fetches live /screenshot.png for WCAG/OCR.
    let tree_file = root.join("booted_tree.json");
    assert!(
        fs::write(
            &tree_file,
            r#"[{"role":"button","label":"Go","x":95,"y":55,"width":60,"height":30}]"#
        )
        .is_ok()
    );
    let tree_snap = run_cmd(
        &ctx,
        &[
            "a11y",
            "snapshot",
            udid,
            "--tree",
            &tree_file.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(tree_snap.exit_code, EXIT_OK, "stderr: {}", tree_snap.stderr);
    let ts_val: Value = serde_json::from_str(&tree_snap.stdout).unwrap_or(Value::Null);
    assert_eq!(
        ts_val.get("screen_width_px").and_then(Value::as_u64),
        Some(400)
    );

    // Negative space checks (including out-of-bounds direct pixel tap).
    assert_live_tap_negative_cases(&ctx, &root, udid);
    stop_srv.store(true, Ordering::Relaxed);
    let events = srv_handle.join().unwrap_or_default();
    assert_eq!(events.len(), 4);
    assert!(matches!(events.first(), Some(InputEvent::TouchDown { .. })));
    assert!(matches!(events.get(1), Some(InputEvent::TouchUp { .. })));
    assert!(matches!(
        events.get(2),
        Some(InputEvent::TouchDown {
            x_norm_bp: 5000,
            y_norm_bp: 5000
        })
    ));
    assert!(fs::remove_dir_all(&root).is_ok());
}

fn assert_live_tap_negative_cases(ctx: &SimctlContext, root: &Path, udid: &str) {
    assert!(decode_png_rgba(b"not a png").is_err());
    assert_eq!(
        run_cmd(ctx, &["a11y", "snapshot", udid, "--scale", "0"]).exit_code,
        EXIT_USAGE
    );
    assert_eq!(
        run_cmd(ctx, &["a11y", "tap", udid, "@e99", "--json"]).exit_code,
        EXIT_USAGE
    );
    assert_eq!(
        run_cmd(ctx, &["a11y", "tap", udid, "450,100", "--json"]).exit_code,
        EXIT_USAGE
    );
    let tree_file = root.join("booted_tree.json");
    assert!(tree_file.is_file());
}

const LIVE_UDID: &str = "AAABBBBB-3333-4333-8333-333333333333";

fn start_live_serve(root: &Path, ctx: &SimctlContext) -> Result<ServeHandle, String> {
    seed_booted_device(ctx, LIVE_UDID, root);
    let config = ServeConfig {
        display_socket: root.join("display.sock"),
        input_socket: root.join("input.sock"),
        shm_path: None,
        serve_socket: Some(root.join("serve.sock")),
        prefetch_dyld_dir: None,
        http_listen: None,
        ffmpeg_bin: PathBuf::from("ffmpeg"),
        verbosity: LogVerbosity::Quiet,
        a11y_socket: Some(root.join("a11y.sock")),
        audio_socket: None,
        webinspector_socket: None,
        mdns_socket: None,
        audio_backend: AudioBackendKind::Null,
        control: None,
    };
    ServeHandle::start_with_options(&config, ServeOptions::default())
}

fn live_app(root: &Path) -> std::io::Result<thread::JoinHandle<std::io::Result<usize>>> {
    let mut stream = UnixStream::connect(root.join("a11y.sock"))?;
    let reader = BufReader::new(stream.try_clone()?);
    let hello = serde_json::json!({"op":"hello","kind":"app","pid":123,"process":"Settings","bundle_id":"test.settings"});
    writeln!(stream, "{hello}")?;
    Ok(thread::spawn(move || {
        let mut count = 0;
        for line in reader.lines() {
            let req: Value = serde_json::from_str(&line?)?;
            count += 1;
            let reply = serde_json::json!({
                "op":"snapshot_reply","req_id":req.get("req_id"),"pid":123,
                "screen_w":200.0,"screen_h":400.0,"scale":2.0,
                "nodes":[
                    {"role":"button","label":"General Help","value":null,"identifier":null,
                     "enabled":true,"x":0,"y":0,"w":20,"h":20,"traits":1},
                    {"role":"button","label":"General","value":format!("Page {count}"),"identifier":"settings.main",
                     "hint":if count >= 5 { "Ready to use" } else { "Loading" },
                     "enabled":true,"x":20,"y":100,"w":160,"h":40,"traits":1},
                    {"role":"button","label":"Offscreen","enabled":true,"x":10,"y":500,"w":30,"h":40,"traits":1}
                ]
            });
            writeln!(stream, "{reply}")?;
        }
        Ok(count)
    }))
}

fn wait_until_connected(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    for _ in 0..100 {
        let (_, body) = xsim_simctl::session::unix_http_get(&root.join("serve.sock"), "/health")?;
        let health: Value = serde_json::from_slice(&body)?;
        if health.get("a11y_clients").and_then(Value::as_u64) == Some(1)
            && health.get("input_connected").and_then(Value::as_bool) == Some(true)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err("guest did not connect".into())
}

fn live_json(ctx: &SimctlContext, args: &[&str]) -> Result<Value, serde_json::Error> {
    let out = run_cmd(ctx, args);
    assert_eq!(out.exit_code, EXIT_OK, "{} {}", out.stdout, out.stderr);
    serde_json::from_str(&out.stdout)
}

#[test]
fn live_snapshot_label_tap_and_polling() -> Result<(), Box<dyn std::error::Error>> {
    let root = fresh_temp_dir("live");
    let ctx = make_ctx(&root);
    let serve = start_live_serve(&root, &ctx)?;
    let mut input = UnixStream::connect(root.join("input.sock"))?;
    input.set_read_timeout(Some(Duration::from_secs(2)))?;
    let guest = live_app(&root)?;
    wait_until_connected(&root)?;
    let path = root.join("capture.json");
    let dest = path.to_str().ok_or("non-UTF8 path")?;
    let snap = live_json(
        &ctx,
        &["a11y", "snapshot", LIVE_UDID, "--json", "--out", dest],
    )?;
    assert_eq!(snap, serde_json::from_slice::<Value>(&fs::read(&path)?)?);
    assert_eq!(snap["device_udid"], LIVE_UDID);
    assert_eq!(snap["source"], "live_a11y");
    assert_eq!(snap["bundle_id"], "test.settings");
    assert_eq!(snap["nodes"][1]["value"], "Page 1");
    assert_eq!(snap["nodes"][1]["bounds_px"]["width"], 320);
    let tap = live_json(
        &ctx,
        &["a11y", "tap", LIVE_UDID, "--label", "gEnErAl", "--snapshot"],
    )?;
    assert_eq!(tap["target"], "gEnErAl");
    assert_eq!(tap["x_px"], 200);
    assert_eq!(tap["y_px"], 240);
    assert_eq!(tap["x_norm_bp"], 5000);
    assert_eq!(tap["y_norm_bp"], 3000);
    assert_eq!(tap["snapshot"]["nodes"][1]["value"], "Page 3");
    input.read_exact(&mut [0; 96])?;
    let wait = live_json(
        &ctx,
        &[
            "a11y",
            "wait",
            LIVE_UDID,
            "--text",
            "READY to",
            "--interval-ms",
            "10",
            "--json",
        ],
    )?;
    assert_eq!(wait["found"], true);
    assert_eq!(wait["matched_node"]["value"], "Page 5");
    assert_eq!(wait["snapshot"]["source"], "live_a11y");
    let bad = run_cmd(&ctx, &["a11y", "tap", LIVE_UDID, "--label", "Missing"]);
    assert_ne!(bad.exit_code, EXIT_OK);
    assert!(bad.stderr.contains("Missing"));
    assert_timeout(&ctx, "Offscreen")?;
    verify_tap_sources(&ctx, dest)?;
    serve.shutdown();
    assert!(guest.join().map_err(|_| "app failed")?? >= 7);
    fs::remove_dir_all(root)?;
    Ok(())
}

fn verify_tap_sources(ctx: &SimctlContext, dest: &str) -> Result<(), serde_json::Error> {
    for args in [
        vec!["a11y", "tap", LIVE_UDID, "@e2", "--json"],
        vec!["a11y", "tap", LIVE_UDID, "--label", "TINGS.M", "--json"],
        vec![
            "a11y",
            "tap",
            LIVE_UDID,
            "@e2",
            "--snapshot",
            dest,
            "--json",
        ],
        vec![
            "a11y",
            "tap",
            "--snapshot",
            dest,
            LIVE_UDID,
            "@e2",
            "--json",
        ],
        vec![
            "a11y",
            "tap",
            LIVE_UDID,
            "--from-snapshot",
            dest,
            "--label",
            "PAGE 1",
            "--return-snapshot",
        ],
        vec!["a11y", "tap", "--snapshot", LIVE_UDID, "@e2"],
    ] {
        let tap = live_json(ctx, &args)?;
        assert_eq!(tap.get("x_px"), Some(&Value::from(200)));
        assert_eq!(tap.get("y_px"), Some(&Value::from(240)));
        let post = args.contains(&"--return-snapshot")
            || (args.contains(&"--snapshot") && !args.contains(&dest));
        assert_eq!(tap.get("snapshot").is_some(), post);
    }
    Ok(())
}

fn assert_timeout(ctx: &SimctlContext, text: &str) -> Result<(), serde_json::Error> {
    let wait = run_cmd(
        ctx,
        &[
            "a11y",
            "wait",
            LIVE_UDID,
            "--text",
            text,
            "--timeout",
            "0.1",
            "--interval-ms",
            "20",
            "--json",
        ],
    );
    assert_eq!(wait.exit_code, 1, "{}", wait.stderr);
    let body: Value = serde_json::from_str(&wait.stdout)?;
    assert_eq!(body.get("found"), Some(&Value::Bool(false)));
    assert_eq!(body.get("ok"), Some(&Value::Bool(false)));
    assert!(
        body.get("error")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("timeout waiting for accessibility text"))
    );
    Ok(())
}

#[test]
fn no_guests_require_an_explicit_source_and_wait_ignores_saved_trees()
-> Result<(), Box<dyn std::error::Error>> {
    let root = fresh_temp_dir("empty");
    let ctx = make_ctx(&root);
    let serve = start_live_serve(&root, &ctx)?;
    let args = ["a11y", "snapshot", LIVE_UDID, "--json"];
    let out = run_cmd(&ctx, &args);
    assert_ne!(out.exit_code, EXIT_OK);
    assert!(out.stderr.contains("live accessibility unavailable"));
    let dir = device_layout(&ctx.paths, LIVE_UDID).data_dir.join("tmp");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("a11y-tree.json"),
        r#"[{"role":"button","label":"Fixture","width":10,"height":10}]"#,
    )?;
    let saved = live_json(&ctx, &args)?;
    assert_eq!(saved["source"], "ax");
    assert_eq!(saved["nodes"][0]["label"], "Fixture");
    assert_timeout(&ctx, "Fixture")?;
    for (flag, value) in [
        ("--timeout", "0"),
        ("--timeout", "301"),
        ("--timeout", "NaN"),
        ("--interval-ms", "0"),
        ("--text", " "),
    ] {
        let invalid = run_cmd(
            &ctx,
            &["a11y", "wait", LIVE_UDID, "--text", "Fixture", flag, value],
        );
        assert_eq!(invalid.exit_code, EXIT_USAGE);
    }
    serve.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn wait_deadline_bounds_an_unresponsive_guest() -> Result<(), Box<dyn std::error::Error>> {
    let root = fresh_temp_dir("slow");
    let ctx = make_ctx(&root);
    let serve = start_live_serve(&root, &ctx)?;
    let _input = UnixStream::connect(root.join("input.sock"))?;
    let mut stream = UnixStream::connect(root.join("a11y.sock"))?;
    let hello = serde_json::json!({"op":"hello","kind":"app","pid":123,"process":"Slow","bundle_id":"test.slow"});
    writeln!(stream, "{hello}")?;
    wait_until_connected(&root)?;
    let start = std::time::Instant::now();
    assert_timeout(&ctx, "anything")?;
    assert!(start.elapsed() < Duration::from_secs(2));
    serve.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn wait_ocr_is_explicit_and_snapshot_never_silently_uses_a_screenshot()
-> Result<(), Box<dyn std::error::Error>> {
    let root = fresh_temp_dir("wait-ocr");
    let ctx = make_ctx(&root);
    seed_booted_device(&ctx, LIVE_UDID, &root);
    let png = draw_text_png(400, 200, [255; 4], [0, 0, 0, 255], &[(100, 60, 3, "Go")]);
    let (stop, worker) = spawn_mock_serve_sock(&root.join("serve.sock"), png);
    let out = run_cmd(&ctx, &["a11y", "snapshot", LIVE_UDID, "--json"]);
    assert_ne!(out.exit_code, EXIT_OK);
    assert!(out.stderr.contains("live accessibility unavailable"));
    let wait = run_cmd(
        &ctx,
        &[
            "a11y",
            "wait",
            LIVE_UDID,
            "--ocr",
            "--text",
            "GO",
            "--timeout",
            "2",
        ],
    );
    stop.store(true, Ordering::Relaxed);
    worker.join().map_err(|_| "mock server failed")?;
    assert_eq!(wait.exit_code, EXIT_OK, "{}", wait.stderr);
    assert!(wait.stdout.contains("@e1"));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn unchanged_ocr_misses_still_time_out() -> Result<(), Box<dyn std::error::Error>> {
    let root = fresh_temp_dir("wait-ocr-timeout");
    let ctx = make_ctx(&root);
    seed_booted_device(&ctx, LIVE_UDID, &root);
    let png = draw_text_png(400, 200, [255; 4], [0, 0, 0, 255], &[(100, 60, 3, "Go")]);
    let (stop, worker) = spawn_mock_serve_sock(&root.join("serve.sock"), png);
    let start = std::time::Instant::now();
    let wait = run_cmd(
        &ctx,
        &[
            "a11y",
            "wait",
            LIVE_UDID,
            "--ocr",
            "--text",
            "absent",
            "--timeout",
            "0.1",
            "--interval-ms",
            "10",
            "--json",
        ],
    );
    let elapsed = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    worker.join().map_err(|_| "mock server failed")?;
    assert!((Duration::from_millis(100)..Duration::from_secs(2)).contains(&elapsed));
    assert_eq!(wait.exit_code, 1);
    let body: Value = serde_json::from_str(&wait.stdout)?;
    assert_eq!(body["found"], false);
    assert_eq!(
        body["error"],
        r#"timeout waiting for accessibility text "absent""#
    );
    fs::remove_dir_all(root)?;
    Ok(())
}
