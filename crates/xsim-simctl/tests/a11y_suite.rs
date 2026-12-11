//! Integration tests for Milestone 4 (`simctl a11y`: semantic refs, diff,
//! WCAG 2.1 contrast/label/`44pt` target audit, pure-Rust PNG OCR, and `@ref` tap dispatch).

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_serve::InputEvent;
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
    }
}

fn spawn_mock_serve_sock(
    sock_path: &Path,
    png_bytes: Vec<u8>,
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
            handle_mock_serve_conn(&mut stream, &png_bytes, &mut events);
        }
        events
    });
    (stop, handle)
}

fn handle_mock_serve_conn(
    stream: &mut std::os::unix::net::UnixStream,
    png_bytes: &[u8],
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
        let body = br#"{"ok":true,"frames_received":1,"input_connected":true}"#;
        send_http_bytes(stream, "application/json", body);
    } else if head.starts_with("GET /screenshot.png ") {
        send_http_bytes(stream, "image/png", png_bytes);
    } else if head.starts_with("POST /input ") {
        let body = req.get(header_end..).unwrap_or(&[]);
        if let Ok(ev) = InputEvent::decode(body) {
            events.push(ev);
        }
        send_http_bytes(stream, "application/json", br#"{"forwarded":1}"#);
    }
}

fn send_http_bytes(stream: &mut std::os::unix::net::UnixStream, ctype: &str, body: &[u8]) {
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
