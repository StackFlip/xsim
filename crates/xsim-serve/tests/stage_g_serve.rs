//! End-to-end Stage G tests for `xsim-serve`: zero-subprocess codecs, Ogg/Opus, multi-display, OAuth2/JWT, Hub, and HTTP MCP.

#![forbid(unsafe_code)]

#[path = "../../xsim-runtime/src/test_support.rs"]
mod test_support;

use std::error::Error;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use xsim_serve::auth::{AuthConfig, ServeOptions};
use xsim_serve::config::{
    AudioBackendKind, LogVerbosity, ServeConfig, SimctlControlConfig, parse_serve_args_with_options,
};
use xsim_serve::frame_store::{FrameTransport, HealthReport, RawFrame};
use xsim_serve::ingest::{
    XSIM_FRAME_BGRA, XSIM_FRAME_FLAG_DISPLAY_ID, XSIM_FRAME_HEADER_SIZE, XSIM_FRAME_MAGIC,
    XSIM_FRAME_VERSION_INLINE,
};
use xsim_serve::opus_ogg::OPUS_FRAME_SAMPLES;
use xsim_serve::server::ServeHandle;
use xsim_serve::websocket::{WsOpcode, read_ws_frame};
use xsim_serve::{FRAME_HEADER_LEN, FrameHeader, VideoCodec};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = PathBuf::from(format!(
        "/tmp/xsim-stage-g-serve-{tag}-{}-{n}",
        std::process::id()
    ));
    drop(fs::remove_dir_all(&p));
    fs::create_dir_all(&p)?;
    Ok(p)
}

fn base_cfg(root: &Path, audio: bool) -> ServeConfig {
    ServeConfig {
        display_socket: root.join("display.sock"),
        input_socket: root.join("input.sock"),
        shm_path: None,
        serve_socket: Some(root.join("serve.sock")),
        prefetch_dyld_dir: None,
        http_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        ffmpeg_bin: PathBuf::from("/nonexistent-ffmpeg-never-used"),
        verbosity: LogVerbosity::Quiet,
        a11y_socket: None,
        audio_socket: audio.then(|| root.join("audio.sock")),
        webinspector_socket: None,
        mdns_socket: None,
        audio_backend: AudioBackendKind::Null,
        control: None,
    }
}

fn send_inline_frame(
    sock: &Path,
    display_id: u32,
    seq: u64,
    w: u32,
    h: u32,
    fill: [u8; 4],
) -> Result<(), Box<dyn Error>> {
    let mut stream = UnixStream::connect(sock)?;
    let bpr = w * 4;
    let payload_len = usize::try_from(bpr * h)?;
    let mut hdr = [0_u8; XSIM_FRAME_HEADER_SIZE];
    let flags = if display_id == 0 {
        0
    } else {
        XSIM_FRAME_FLAG_DISPLAY_ID | ((display_id & 0xff) << 16)
    };
    hdr[0..4].copy_from_slice(&XSIM_FRAME_MAGIC.to_le_bytes());
    hdr[4..8].copy_from_slice(&XSIM_FRAME_VERSION_INLINE.to_le_bytes());
    hdr[8..12].copy_from_slice(&48_u32.to_le_bytes());
    hdr[12..16].copy_from_slice(&flags.to_le_bytes());
    hdr[16..24].copy_from_slice(&seq.to_le_bytes());
    hdr[24..28].copy_from_slice(&w.to_le_bytes());
    hdr[28..32].copy_from_slice(&h.to_le_bytes());
    hdr[32..36].copy_from_slice(&bpr.to_le_bytes());
    hdr[36..40].copy_from_slice(&XSIM_FRAME_BGRA.to_le_bytes());
    hdr[40..48].copy_from_slice(&(payload_len as u64).to_le_bytes());
    stream.write_all(&hdr)?;
    let mut pixels = Vec::with_capacity(payload_len);
    for _ in 0..(w * h) {
        pixels.extend_from_slice(&fill);
    }
    stream.write_all(&pixels)?;
    stream.flush()?;
    thread::sleep(Duration::from_millis(40));
    Ok(())
}

fn http_req(
    addr: SocketAddr,
    method: &str,
    target: &str,
    hdrs: &[(&str, &str)],
    body: &[u8],
) -> Result<(u16, Vec<u8>), Box<dyn Error>> {
    let mut tcp = TcpStream::connect(addr)?;
    tcp.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        tcp,
        "{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
    )?;
    for (k, v) in hdrs {
        write!(tcp, "{k}: {v}\r\n")?;
    }
    if !body.is_empty() {
        write!(tcp, "Content-Length: {}\r\n", body.len())?;
    }
    write!(tcp, "\r\n")?;
    if !body.is_empty() {
        tcp.write_all(body)?;
    }
    tcp.flush()?;

    let mut raw = Vec::new();
    tcp.read_to_end(&mut raw)?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing HTTP header separator")?;
    let head = String::from_utf8_lossy(raw.get(..split).ok_or("header slice bounds")?);
    let status_tok = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .ok_or("missing HTTP status line")?;
    let status = status_tok.parse::<u16>()?;
    let body_bytes = raw.get(split + 4..).ok_or("body slice bounds")?.to_vec();
    Ok((status, body_bytes))
}

fn assert_health_orientation(addr: SocketAddr, expected: &str) -> Result<(), Box<dyn Error>> {
    let (status, body) = http_req(addr, "GET", "/health", &[], &[])?;
    assert_eq!(status, 200);
    let health: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        health
            .get("orientation")
            .and_then(serde_json::Value::as_str),
        Some(expected)
    );
    Ok(())
}

fn assert_screenshot(
    addr: SocketAddr,
    path: &str,
    dims: (u32, u32),
    order: [u8; 6],
) -> Result<(), Box<dyn Error>> {
    let (status, png) = http_req(addr, "GET", path, &[], &[])?;
    assert_eq!(status, 200);
    if path == "/screenshot.png" {
        let image = mcp_tool(addr, "xsim.screenshot", &serde_json::json!({}))?;
        assert_eq!(
            image
                .get("data")
                .and_then(serde_json::Value::as_str)
                .ok_or("missing image")?,
            xsim_serve::websocket::base64_encode(&png)
        );
    }
    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
    let mut pixels = [0; 24];
    let info = reader.next_frame(&mut pixels)?;
    assert_eq!((info.width, info.height), dims);
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(pixels, order.map(|id| [id, 20, 30, 255]).as_flattened());
    Ok(())
}

#[test]
fn screenshots_follow_orientation_and_raw_preserves_portrait() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("rotate")?;
    let handle = ServeHandle::start_with_options(&base_cfg(&root, false), ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing HTTP address")?;
    // Two BGRA pixels and one padding word per row.
    let pixels = [1, 2, 0, 3, 4, 0, 5, 6, 0].map(|id| [30, 20, id, 255]);
    handle.store().publish(
        RawFrame {
            seq: 1,
            width: 2,
            height: 3,
            bytes_per_row: 12,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: pixels.as_flattened().into(),
        },
        0,
    );

    assert_health_orientation(addr, "portrait")?;
    let path = "/control/orientation?state_only=1";
    assert_eq!(http_req(addr, "POST", path, &[], b"invalid")?.0, 400);
    for (orientation, dims, order) in [
        ("landscape-right", (3, 2), [5, 3, 1, 6, 4, 2]),
        ("portrait-upside-down", (2, 3), [6, 5, 4, 3, 2, 1]),
        ("landscape-left", (3, 2), [2, 4, 6, 1, 3, 5]),
        ("portrait", (2, 3), [1, 2, 3, 4, 5, 6]),
    ] {
        let (status, body) = http_req(addr, "POST", path, &[], orientation.as_bytes())?;
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body)?,
            serde_json::json!({"ok":true})
        );
        assert_health_orientation(addr, orientation)?;
        assert_screenshot(addr, "/screenshot.png", dims, order)?;
        assert_screenshot(addr, "/screenshot.png?raw=1", (2, 3), [1, 2, 3, 4, 5, 6])?;
    }
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn controls_validate_before_requiring_simctl() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("unconfigured")?;
    let handle = ServeHandle::start_with_options(&base_cfg(&root, false), ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing HTTP address")?;
    for (path, mode, expected, error) in [
        ("/control/keyboard", "bogus", 400, "invalid_keyboard_mode"),
        ("/control/keyboard", "show", 501, "control_unconfigured"),
        (
            "/control/orientation",
            "landscape-left",
            501,
            "control_unconfigured",
        ),
    ] {
        let (status, body) = http_req(addr, "POST", path, &[], mode.as_bytes())?;
        assert_eq!(status, expected);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body)?,
            serde_json::json!({"error": error})
        );
    }
    assert_health_orientation(addr, "portrait")?;
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn simctl_keyboard_modes_and_orientation_updates() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("controls")?;
    let mut cfg = base_cfg(&root, false);
    let simctl_bin = root.join("mock-xsim");
    fs::write(
        &simctl_bin,
        r#"#!/bin/sh
set -eu
[ "$1 $2 $3 $4 $5" = "--engine podman simctl ui test-device" ] || exit 1
case "$6 $7" in
    "orientation landscape-left") exit 0 ;;
    "keyboard toggle") echo shown > "$XSIM_STATE_DIR/keyboard" ;;
    "keyboard show"|"keyboard hide") exit 0 ;;
    "keyboard get") cat "$XSIM_STATE_DIR/keyboard" ;;
    *) exit 1 ;;
esac
"#,
    )?;
    test_support::make_executable(&simctl_bin)?;
    cfg.control = Some(SimctlControlConfig {
        simctl_bin,
        udid: "test-device".to_owned(),
        state_dir: root.clone(),
        runtimes_dir: root.clone(),
        engine: "podman".to_owned(),
    });
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing HTTP address")?;
    let path = "/control/keyboard";
    for (mode, state) in [
        ("toggle", "shown"),
        (" show\n", "shown"),
        ("hide", "hidden"),
        ("", "shown"),
        ("get", "hidden"),
    ] {
        fs::write(root.join("keyboard"), "hidden\n")?;
        let (status, body) = http_req(addr, "POST", path, &[], mode.as_bytes())?;
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body)?,
            serde_json::json!({"ok":true, "keyboard":state})
        );
    }
    fs::write(root.join("keyboard"), "unknown")?;
    assert_eq!(http_req(addr, "POST", path, &[], b"get")?.0, 502);

    let path = "/control/orientation";
    assert_eq!(http_req(addr, "POST", path, &[], b"landscape-left")?.0, 200);
    assert_health_orientation(addr, "landscape-left")?;
    assert_eq!(http_req(addr, "POST", path, &[], b"portrait")?.0, 502);
    assert_health_orientation(addr, "landscape-left")?;
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

fn verify_ws_h264_display1(addr: SocketAddr, jwt: &str) -> Result<(), Box<dyn Error>> {
    let mut ws = TcpStream::connect(addr)?;
    ws.set_read_timeout(Some(Duration::from_secs(3)))?;
    let req_ws = format!(
        "GET /ws?video=h264&display_id=1&token={jwt} HTTP/1.1\r\n\
         Host: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    ws.write_all(req_ws.as_bytes())?;
    let mut ws_reader = BufReader::new(ws);
    let mut hdr_line = String::new();
    ws_reader.read_line(&mut hdr_line)?;
    assert!(hdr_line.contains("101 Switching Protocols"));
    loop {
        let mut line = String::new();
        ws_reader.read_line(&mut line)?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
    }
    let frame_ws = read_ws_frame(&mut ws_reader, 1024 * 1024)?;
    assert_eq!(frame_ws.opcode, WsOpcode::Binary);
    let hdr_bytes = frame_ws
        .payload
        .get(..FRAME_HEADER_LEN)
        .ok_or("missing XSF0 header")?;
    let fh = FrameHeader::decode(hdr_bytes)?;
    assert_eq!(fh.codec, VideoCodec::AvccH264);
    assert_eq!((fh.width, fh.height), (64, 64));
    assert!(fh.payload_len > 8);
    let health = video_health(addr)?;
    assert_eq!(
        health
            .get("active_video_streams")
            .and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert!(matches!(
        health
            .get("last_h264_backend")
            .and_then(serde_json::Value::as_str),
        Some("nvenc" | "vaapi" | "openh264")
    ));
    Ok(())
}

fn video_health(addr: SocketAddr) -> Result<serde_json::Value, Box<dyn Error>> {
    let (status, body) = http_req(addr, "GET", "/health", &[], &[])?;
    assert_eq!(status, 200);
    Ok(serde_json::from_slice(&body)?)
}

#[test]
fn health_tracks_open_stream_and_remembers_successful_h264_backend() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("video-health")?;
    let cfg = base_cfg(&root, false);
    let opts = ServeOptions {
        codec_preference: xsim_serve::codec_ffi::CodecPreference::Openh264,
        ..ServeOptions::default()
    };
    let server = ServeHandle::start_with_options(&cfg, opts)?;
    let addr = server.bound_http_addr().ok_or("missing endpoint")?;
    let before = video_health(addr)?;
    assert_eq!(before["active_video_streams"], 0);
    assert!(before.get("last_h264_backend").is_none());

    let mut socket = TcpStream::connect(addr)?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.write_all(b"GET /stream.xsf0?codec=h264 HTTP/1.1\r\n\r\n")?;
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    assert!(line.starts_with("HTTP/1.1 200"));
    while line != "\r\n" {
        line.clear();
        assert_ne!(reader.read_line(&mut line)?, 0);
    }
    let waiting = video_health(addr)?;
    assert_eq!(waiting["active_video_streams"], 1);
    assert!(waiting.get("last_h264_backend").is_none());
    send_inline_frame(&cfg.display_socket, 0, 1, 64, 64, [10, 200, 10, 255])?;
    let mut header = [0; FRAME_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let frame = FrameHeader::decode(&header)?;
    assert_eq!(frame.codec, VideoCodec::AvccH264);
    assert!(frame.payload_len > 8);
    reader.read_exact(&mut vec![0; usize::try_from(frame.payload_len)?])?;
    assert_eq!(video_health(addr)?["last_h264_backend"], "openh264");
    drop(reader);

    let deadline = Instant::now() + Duration::from_secs(2);
    while video_health(addr)?["active_video_streams"] != 0 {
        assert!(Instant::now() < deadline, "video permit was not released");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(video_health(addr)?["last_h264_backend"], "openh264");
    server.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

fn verify_hub_oauth_and_mcp(addr: SocketAddr) -> Result<String, Box<dyn Error>> {
    let (st_hub, html) = http_req(addr, "GET", "/hub", &[], &[])?;
    assert_eq!(st_hub, 200);
    assert!(String::from_utf8_lossy(&html).contains("xsim Fleet Hub"));

    let (st_unauth, _) = http_req(addr, "GET", "/devices", &[], &[])?;
    assert_eq!(st_unauth, 401);

    let (st_tok, tok_body) = http_req(
        addr,
        "POST",
        "/oauth/token",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        b"grant_type=client_credentials&client_id=tester&client_secret=secret-pw&scope=read+input+mcp",
    )?;
    assert_eq!(st_tok, 200);
    let tok_json: serde_json::Value = serde_json::from_slice(&tok_body)?;
    let jwt = tok_json
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .ok_or("missing access_token")?
        .to_owned();
    let auth_hdr = format!("Bearer {jwt}");

    let (st_ctrl, _) = http_req(
        addr,
        "POST",
        "/control/shake",
        &[("Authorization", &auth_hdr)],
        b"{}",
    )?;
    assert_eq!(st_ctrl, 403);

    let (st_devs, devs_body) = http_req(
        addr,
        "GET",
        "/devices",
        &[("Authorization", &auth_hdr)],
        &[],
    )?;
    assert_eq!(st_devs, 200);
    assert!(String::from_utf8_lossy(&devs_body).contains("OTHER-UDID"));

    let (st_mcp, mcp_body) = http_req(
        addr,
        "POST",
        "/mcp",
        &[("Authorization", &auth_hdr), ("Content-Type", "application/json")],
        br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"xsim.screenshot","arguments":{"display_id":1}}}"#,
    )?;
    assert_eq!(st_mcp, 200);
    assert!(String::from_utf8_lossy(&mcp_body).contains("image/png"));

    let (st_bad_mcp, bad_mcp) = http_req(
        addr,
        "POST",
        "/mcp",
        &[("Authorization", &auth_hdr), ("Content-Type", "application/json")],
        br#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"xsim.tap","arguments":{"x_norm":1.5,"y_norm":0.5}}}"#,
    )?;
    assert_eq!(st_bad_mcp, 200);
    assert!(String::from_utf8_lossy(&bad_mcp).contains(r#""isError":true"#));
    Ok(jwt)
}

fn verify_multi_display_queries(addr: SocketAddr, jwt: &str) -> Result<(), Box<dyn Error>> {
    let auth_hdr = format!("Bearer {jwt}");
    let (st_disp, disp_body) = http_req(
        addr,
        "GET",
        "/displays",
        &[("Authorization", &auth_hdr)],
        &[],
    )?;
    assert_eq!(st_disp, 200);
    let disp_json: serde_json::Value = serde_json::from_slice(&disp_body)?;
    let disp_len = disp_json.as_array().ok_or("displays not array")?.len();
    assert_eq!(disp_len, 2);

    let (st_shot1, png1) = http_req(
        addr,
        "GET",
        "/screenshot.png?display_id=1",
        &[("Authorization", &auth_hdr)],
        &[],
    )?;
    assert_eq!(st_shot1, 200);
    let dec = png::Decoder::new(std::io::Cursor::new(&png1)).read_info()?;
    assert_eq!((dec.info().width, dec.info().height), (64, 64));

    let (st_missing, _) = http_req(
        addr,
        "GET",
        "/screenshot.png?display_id=9",
        &[("Authorization", &auth_hdr)],
        &[],
    )?;
    assert_eq!(st_missing, 404);
    let (st_bad, _) = http_req(
        addr,
        "GET",
        "/screenshot.png?display_id=bogus",
        &[("Authorization", &auth_hdr)],
        &[],
    )?;
    assert_eq!(st_bad, 400);

    let (st_h, h_body) = http_req(addr, "GET", "/health?display_id=1", &[], &[])?;
    assert_eq!(st_h, 200);
    let rep: HealthReport = serde_json::from_slice(&h_body)?;
    assert_eq!((rep.width, rep.height), (64, 64));
    assert_eq!(rep.display_ids, vec![0, 1]);
    assert!(rep.audio_opus_ready);
    Ok(())
}

#[test]
fn dyld_prefetch_options_allow_clean_shutdown_and_restart() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("prefetch")?;
    let cache = root.join("dyld");
    fs::create_dir(&cache)?;
    fs::write(cache.join("dyld_sim_shared_cache_arm64"), b"fixture")?;
    let mut cfg = base_cfg(&root, false);
    cfg.prefetch_dyld_dir = Some(cache);
    for dyld_prefetch_enabled in [false, true] {
        let options = ServeOptions {
            dyld_prefetch_enabled,
            ..ServeOptions::default()
        };
        let handle = ServeHandle::start_with_options(&cfg, options)?;
        let addr = handle.bound_http_addr().ok_or("missing HTTP address")?;
        assert_eq!(http_req(addr, "GET", "/health", &[], &[])?.0, 200);
        handle.shutdown();
        assert!(!cfg.display_socket.exists());
        assert!(!cfg.input_socket.exists());
        assert!(!root.join("serve.sock").exists());
        assert!(!cfg.effective_shm_path().exists());
        // Enabled workers may skip warming on low-memory hosts or stop at shutdown.
        if !dyld_prefetch_enabled {
            for entry in fs::read_dir(&root)? {
                assert!(
                    !entry?
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(b".dyld-prefetched-")
                );
            }
        }
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn multi_display_routing_hub_oauth_mcp_and_in_process_ws_h264_e2e() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("e2e")?;
    let leases = root.join("fleet").join("leases");
    fs::create_dir_all(&leases)?;
    fs::write(
        leases.join("OTHER-UDID.json"),
        r#"{"udid":"OTHER-UDID","device_name":"iPhone 17e Lab","mode":"Booted","lease_id":"lane-9"}"#,
    )?;

    let mut auth = AuthConfig {
        oauth_hs256_secret: Some(b"stage-g-test-secret".to_vec()),
        oauth_issuer: Some("xsim".to_owned()),
        oauth_audience: Some("hub".to_owned()),
        ..AuthConfig::default()
    };
    auth.add_oauth_client("tester", "secret-pw");
    let opts = ServeOptions {
        auth,
        state_dir: Some(root.clone()),
        mic_source: None,
        ..ServeOptions::default()
    };
    let cfg = base_cfg(&root, true);
    let handle = ServeHandle::start_with_options(&cfg, opts)?;
    let addr = handle.bound_http_addr().ok_or("missing http addr")?;
    thread::sleep(Duration::from_millis(50));

    send_inline_frame(&cfg.display_socket, 0, 1, 32, 32, [10, 200, 10, 255])?;
    send_inline_frame(&cfg.display_socket, 1, 2, 64, 64, [200, 50, 20, 255])?;

    let jwt = verify_hub_oauth_and_mcp(addr)?;
    verify_multi_display_queries(addr, &jwt)?;
    verify_ws_h264_display1(addr, &jwt)?;

    handle.shutdown();
    drop(fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn audio_opus_http_endpoint_streams_ogg_opus_and_cli_parses_options() -> Result<(), Box<dyn Error>>
{
    let root = temp_dir("opus")?;
    let cfg = base_cfg(&root, true);
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing http addr")?;
    thread::sleep(Duration::from_millis(50));

    let audio_sock = cfg.audio_socket.as_ref().ok_or("missing audio sock")?;
    let mut audio_client = UnixStream::connect(audio_sock)?;
    let mut xsa0 = [0_u8; 16];
    xsa0[0..4].copy_from_slice(b"XSA0");
    xsa0[4..8].copy_from_slice(&1_u32.to_le_bytes());
    xsa0[8..12].copy_from_slice(&48_000_u32.to_le_bytes());
    xsa0[12..14].copy_from_slice(&2_u16.to_le_bytes());
    xsa0[14..16].copy_from_slice(&1_u16.to_le_bytes());
    audio_client.write_all(&xsa0)?;

    let mut http_aud = TcpStream::connect(addr)?;
    http_aud.set_read_timeout(Some(Duration::from_secs(3)))?;
    http_aud
        .write_all(b"GET /audio.opus HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    http_aud.flush()?;
    thread::sleep(Duration::from_millis(50));

    let mut pcm = Vec::with_capacity(OPUS_FRAME_SAMPLES * 2 * 4);
    for i in 0..(OPUS_FRAME_SAMPLES * 2) {
        let v = if i % 2 == 0 { 0.2_f32 } else { -0.2_f32 };
        pcm.extend_from_slice(&v.to_le_bytes());
    }
    audio_client.write_all(&u32::try_from(pcm.len())?.to_le_bytes())?;
    audio_client.write_all(&pcm)?;
    audio_client.flush()?;

    let mut buf = [0_u8; 4096];
    let mut got = Vec::new();
    for _ in 0..10 {
        let n = http_aud.read(&mut buf).unwrap_or(0);
        if let Some(chunk) = buf.get(..n) {
            got.extend_from_slice(chunk);
        }
        if got.windows(4).filter(|w| *w == b"OggS").count() >= 3 {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(String::from_utf8_lossy(&got).contains("audio/ogg; codecs=opus"));
    assert!(got.windows(8).any(|w| w == b"OpusHead"));
    assert!(got.windows(8).any(|w| w == b"OpusTags"));
    assert!(got.windows(4).filter(|w| *w == b"OggS").count() >= 3);

    verify_cli_options_parsing()?;
    drop(audio_client);
    drop(http_aud);
    handle.shutdown();
    drop(fs::remove_dir_all(&root));
    Ok(())
}

fn verify_cli_options_parsing() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = [
        "--display-socket",
        "/tmp/d.sock",
        "--input-socket",
        "/tmp/i.sock",
        "--http-listen",
        "127.0.0.1:0",
        "--auth-token",
        "tok123",
        "--oauth-secret",
        "sec456",
        "--oauth-client",
        "c1:s1",
        "--codec",
        "openh264",
        "--disable-mcp",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let (_parsed_cfg, opts) = parse_serve_args_with_options(&args)?;
    assert!(opts.auth.is_enabled());
    assert!(!opts.mcp_enabled);
    assert!(
        parse_serve_args_with_options(&[
            "--display-socket".to_owned(),
            "/tmp/d.sock".to_owned(),
            "--input-socket".to_owned(),
            "/tmp/i.sock".to_owned(),
            "--http-listen".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--codec".to_owned(),
            "invalid-codec".to_owned(),
        ])
        .is_err()
    );
    Ok(())
}

fn wait_for_guests(addr: SocketAddr, count: u64) -> Result<(), Box<dyn Error>> {
    for _ in 0..100 {
        let (_, body) = http_req(addr, "GET", "/health", &[], &[])?;
        let health: serde_json::Value = serde_json::from_slice(&body)?;
        if health
            .get("a11y_clients")
            .and_then(serde_json::Value::as_u64)
            == Some(count)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(format!("expected {count} accessibility clients").into())
}

fn guest_connection(path: &Path, pid: u32, kind: &str) -> Result<UnixStream, Box<dyn Error>> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let hello = serde_json::json!({"op":"hello","pid":pid,"process":kind,"kind":kind,
        "bundle_id":format!("test.{kind}")});
    writeln!(stream, "{hello}")?;
    Ok(stream)
}

fn mock_guest(
    path: &Path,
    pid: u32,
    kind: &str,
) -> Result<thread::JoinHandle<std::io::Result<usize>>, Box<dyn Error>> {
    let mut stream = guest_connection(path, pid, kind)?;
    let reader = BufReader::new(stream.try_clone()?);
    Ok(thread::spawn(move || {
        let mut count = 0;
        for line in reader.lines() {
            let req: serde_json::Value = serde_json::from_str(&line?)?;
            assert_eq!(req.get("op"), Some(&serde_json::json!("snapshot")));
            count += 1;
            if pid == 1 {
                let mut candidates: Vec<u32> =
                    serde_json::from_value(req.get("candidate_pids").cloned().unwrap_or_default())?;
                candidates.sort_unstable();
                assert_eq!(candidates, [2, 4]);
            }
            let reply = serde_json::json!({
                "op":"snapshot_reply","req_id":req.get("req_id"),"pid":pid,
                "screen_w":390.0,"screen_h":844.0,"scale":0,
                "nodes":guest_nodes(pid),
                "front_pid":if count == 5 { 0 } else { 2 },
                "locked":pid == 1 && count == 2,
                "cover_sheet":pid == 1 && count == 3,
                "modal_pid":if (2..=4).contains(&count) { 4 } else { 0 },
                "webviews": if pid == 2 {
                    serde_json::json!([
                        {"web_pid":3,"x":10,"y":96,"w":300,"h":650},
                        {"web_pid":3,"x":40,"y":100,"w":50,"h":12},
                        {"web_pid":999,"x":0,"y":80,"w":10,"h":16}
                    ])
                } else { serde_json::json!([]) }
            });
            writeln!(stream, "{reply}")?;
        }
        Ok(count)
    }))
}

fn guest_nodes(pid: u32) -> serde_json::Value {
    match pid {
        1 => serde_json::json!([
            {"role":"statusbar","label":"Clock","enabled":true,"x":5,"y":5,"w":30,"h":15},
            {"role":"statusbar","label":"Overlap","enabled":true,"x":20,"y":210,"w":4,"h":4},
            {"role":"button","label":"Home","enabled":true,"x":5,"y":80,"w":30,"h":15}
        ]),
        3 => serde_json::json!([
            {"role":"element","label":"Search","enabled":true,"x":0,"y":80,"w":320,"h":42,"traits":262_144},
            {"role":"link","label":"Hidden","enabled":true,"x":0,"y":760,"w":20,"h":10},
            {"role":"link","label":"Empty","enabled":true,"x":20,"y":100,"w":0,"h":10}
        ]),
        _ => {
            serde_json::json!([{"role":"button","label":if pid == 2 { "General" } else { "Modal" },
            "enabled":true,"x":16,"y":200,"w":358,"h":44,"traits":1}])
        }
    }
}

#[test]
fn accessibility_cold_start_can_outlast_a_snapshot() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-cold-start")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    let mut board = UnixStream::connect(&path)?;
    // The adapter connects before loading Foundation and constructing its hello.
    thread::sleep(Duration::from_secs(3));
    wait_for_guests(addr, 0)?;
    let hello = serde_json::json!({
        "op":"hello","pid":63,"process":"SpringBoard","kind":"springboard"
    });
    writeln!(board, "{hello}")?;
    wait_for_guests(addr, 1)?;
    drop(board);
    wait_for_guests(addr, 0)?;
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn accessibility_rejects_invalid_hello_and_closes_pending_clients() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-invalid-hello")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    let mut pending = UnixStream::connect(&path)?;
    pending.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut invalid = guest_connection(&path, 0, "springboard")?;
    assert_eq!(invalid.read(&mut [0])?, 0);
    wait_for_guests(addr, 0)?;
    assert_eq!(http_req(addr, "GET", "/ax", &[], &[])?.0, 503);
    handle.shutdown();
    assert_eq!(pending.read(&mut [0])?, 0);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn accessibility_foreground_composition_and_alias() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    let (status, body) = http_req(addr, "GET", "/ax", &[], &[])?;
    assert_eq!(status, 503);
    let error: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(error["error"], "live accessibility unavailable");
    let board = mock_guest(&path, 1, "springboard")?;
    let app = mock_guest(&path, 2, "app")?;
    let web = mock_guest(&path, 3, "webcontent")?;
    let modal = mock_guest(&path, 4, "app")?;
    wait_for_guests(addr, 4)?;

    let (status, body) = http_req(addr, "GET", "/a11y/snapshot", &[], &[])?;
    assert_eq!(status, 200);
    let snap: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(snap["schema"], "xsim-a11y-snapshot-v1");
    assert_eq!(snap["source"], "live_a11y");
    assert_eq!(snap["screen_width_px"], 1170);
    assert_eq!(snap["screen_height_px"], 2532);
    assert_eq!(snap["pid"], 2);
    assert_eq!(snap["nodes"].as_array().ok_or("nodes")?.len(), 5);
    assert_eq!(snap["nodes"][0]["label"], "General");
    assert_eq!(snap["nodes"][1]["label"], "Clock");
    let field = &snap["nodes"][2];
    assert_eq!(field["role"], "textfield");
    assert_eq!(field["interactive"], true);
    assert_eq!(field["ref_id"], "@e3");
    assert_eq!(
        field["bounds_pt"],
        serde_json::json!({"x":10.0,"y":96.0,"width":300.0,"height":26.0})
    );
    assert_eq!(
        field["bounds_px"],
        serde_json::json!({"x":30,"y":288,"width":900,"height":78})
    );

    assert_web_clips(&snap);
    send_inline_frame(&cfg.display_socket, 0, 1, 128, 256, [0; 4])?;
    for (pid, locked, cover) in [
        (1, true, false),
        (1, false, true),
        (4, false, false),
        (1, false, false),
    ] {
        let (status, body) = http_req(addr, "GET", "/ax", &[], &[])?;
        assert_eq!(status, 200);
        let snap: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(snap["pid"], pid);
        assert_eq!(snap["locked"], locked);
        assert_eq!(snap["cover_sheet"], cover);
        assert_eq!(snap["screen_width_px"], 128);
        assert_eq!(snap["screen_height_px"], 256);
    }
    handle.shutdown();
    assert!(!path.exists());
    for (guest, count) in [(board, 5), (app, 1), (web, 1), (modal, 1)] {
        assert_eq!(guest.join().map_err(|_| "guest failed")??, count);
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn accessibility_disconnect_and_silent_guest_fail_closed() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-eof")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    let silent = guest_connection(&path, 5, "app")?;
    wait_for_guests(addr, 1)?;
    let (status, body) = http_req(addr, "GET", "/ax", &[], &[])?;
    assert_eq!(status, 503);
    assert!(String::from_utf8(body)?.contains("timed out"));
    drop(silent);
    wait_for_guests(addr, 0)?;
    let exiting = guest_connection(&path, 6, "app")?;
    wait_for_guests(addr, 1)?;
    let reader = thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(exiting).read_line(&mut line)
    });
    let (status, body) = http_req(addr, "GET", "/a11y/snapshot", &[], &[])?;
    assert_eq!(status, 503);
    assert!(String::from_utf8(body)?.contains("disconnected"));
    assert!(reader.join().map_err(|_| "reader failed")?? > 0);
    wait_for_guests(addr, 0)?;
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn simultaneous_captures_match_out_of_order_replies() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-concurrent")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    let mut stream = guest_connection(&path, 5, "app")?;
    let mut lines = BufReader::new(stream.try_clone()?).lines();
    wait_for_guests(addr, 1)?;
    let mut requests = Vec::new();
    for endpoint in ["/ax", "/a11y/snapshot"] {
        let worker = thread::spawn(move || {
            http_req(addr, "GET", endpoint, &[], &[]).map_err(|e| e.to_string())
        });
        let req: serde_json::Value =
            serde_json::from_str(&lines.next().ok_or("missing request")??)?;
        let id = req["req_id"].as_u64().ok_or("missing request id")?;
        requests.push((id, worker));
    }
    for (id, _) in requests.iter().rev() {
        let reply = serde_json::json!({
            "op":"snapshot_reply","req_id":id,"pid":5,
            "screen_w":390,"screen_h":844,"scale":3,
            "nodes":[{"role":"button","label":id.to_string(),"enabled":true,"x":0,"y":0,"w":30,"h":20}]
        });
        writeln!(stream, "{reply}")?;
    }
    for (id, worker) in requests {
        let (status, body) = worker.join().map_err(|_| "HTTP worker failed")??;
        assert_eq!(status, 200);
        let snapshot: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(snapshot["nodes"][0]["label"], id.to_string());
    }
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn springboard_does_not_fall_back_to_unrelated_app() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-unrelated")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    let mut board_stream = guest_connection(&path, 1, "springboard")?;
    let board_reader = BufReader::new(board_stream.try_clone()?);
    let board = thread::spawn(move || -> std::io::Result<usize> {
        let mut count = 0;
        for line in board_reader.lines() {
            let req: serde_json::Value = serde_json::from_str(&line?)?;
            assert_eq!(req["candidate_pids"], serde_json::json!([99]));
            count += 1;
            let reply = serde_json::json!({
                "op":"snapshot_reply","req_id":req.get("req_id"),"pid":1,
                "screen_w":390.0,"screen_h":844.0,"scale":3.0,
                "nodes":guest_nodes(1),"front_pid":2,"front_bundle":"test.missing"
            });
            writeln!(board_stream, "{reply}")?;
        }
        Ok(count)
    });
    let unrelated = mock_guest(&path, 99, "app")?;
    wait_for_guests(addr, 2)?;
    let (status, body) = http_req(addr, "GET", "/a11y/snapshot", &[], &[])?;
    assert_eq!(status, 200);
    let snap: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(snap["pid"], 1);
    assert_eq!(snap["process"], "springboard");
    handle.shutdown();
    assert_eq!(board.join().map_err(|_| "board failed")??, 1);
    assert_eq!(unrelated.join().map_err(|_| "unrelated failed")??, 0);
    fs::remove_dir_all(root)?;
    Ok(())
}

/// Nobody can touch what lies behind an alert, whether SpringBoard or the app shows it.
#[test]
fn an_alert_hides_everything_behind_it() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-alert")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    // The system alert is there for the first snapshot only.
    let guest = |pid: u32, kind: &'static str, alerts: usize| -> Result<_, Box<dyn Error>> {
        let mut stream = guest_connection(&path, pid, kind)?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(thread::spawn(move || -> std::io::Result<usize> {
            let mut count = 0;
            for line in reader.lines() {
                let req: serde_json::Value = serde_json::from_str(&line?)?;
                count += 1;
                let node = |label: &str, y: u32, alert: bool| {
                    serde_json::json!({"role":"button","label":format!("{kind} {label}"),
                        "enabled":true,"x":20,"y":y,"w":100,"h":40,"traits":1,"alert":alert})
                };
                let mut nodes = vec![node("behind", 300, false)];
                if count <= alerts {
                    nodes.extend([node("Allow", 400, true), node("keyboard", 700, false)]);
                }
                let reply = serde_json::json!({
                    "op":"snapshot_reply","req_id":req.get("req_id"),"pid":pid,
                    "screen_w":390.0,"screen_h":844.0,"scale":3.0,"nodes":nodes,
                    "front_pid":2,"front_bundle":"test.app",
                    "webviews":[{"web_pid":9,"x":0,"y":60,"w":390,"h":700}]
                });
                writeln!(stream, "{reply}")?;
            }
            Ok(count)
        }))
    };
    let board = guest(1, "springboard", 1)?;
    let app = guest(2, "app", 1)?;
    wait_for_guests(addr, 2)?;
    for expected in [
        &["springboard Allow", "springboard keyboard"][..],
        &["app Allow", "app keyboard"],
        &["app behind"],
    ] {
        let (status, body) = http_req(addr, "GET", "/a11y/snapshot", &[], &[])?;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let snap: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(snap["pid"], 2, "the app stays in front");
        let nodes = snap["nodes"].as_array().ok_or("missing nodes")?;
        let labels: Vec<_> = nodes.iter().filter_map(|n| n["label"].as_str()).collect();
        assert_eq!(labels, expected);
        assert_eq!(nodes[0]["alert"], expected.len() == 2);
    }
    handle.shutdown();
    assert_eq!(board.join().map_err(|_| "board failed")??, 3);
    assert_eq!(app.join().map_err(|_| "app failed")??, 2);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn error_reply_keeps_springboard_connected_for_subsequent_capture() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-err-keep")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    let mut board_stream = guest_connection(&path, 1, "springboard")?;
    let board_reader = BufReader::new(board_stream.try_clone()?);
    let board = thread::spawn(move || -> std::io::Result<usize> {
        let mut count = 0;
        for line in board_reader.lines() {
            let req: serde_json::Value = serde_json::from_str(&line?)?;
            count += 1;
            let reply = if count == 1 {
                serde_json::json!({
                    "op":"snapshot_reply","req_id":req.get("req_id"),"pid":1,
                    "error":"snapshot_encoding_failed"
                })
            } else {
                serde_json::json!({
                    "op":"snapshot_reply","req_id":req.get("req_id"),"pid":1,
                    "screen_w":390.0,"screen_h":844.0,"scale":3.0,"nodes":guest_nodes(1)
                })
            };
            writeln!(board_stream, "{reply}")?;
        }
        Ok(count)
    });
    wait_for_guests(addr, 1)?;
    let (s1, b1) = http_req(addr, "GET", "/a11y/snapshot", &[], &[])?;
    assert_eq!(s1, 503);
    assert!(String::from_utf8(b1)?.contains("snapshot_encoding_failed"));
    let (s2, b2) = http_req(addr, "GET", "/a11y/snapshot", &[], &[])?;
    assert_eq!(s2, 200);
    let snap: serde_json::Value = serde_json::from_slice(&b2)?;
    assert_eq!(snap["pid"], 1);
    assert_eq!(snap["nodes"][0]["label"], "Clock");
    handle.shutdown();
    assert_eq!(board.join().map_err(|_| "board failed")??, 2);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn busy_main_thread_is_retried_until_the_tree_is_ready() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-busy")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    let mut board_stream = guest_connection(&path, 1, "springboard")?;
    let board_reader = BufReader::new(board_stream.try_clone()?);
    // A guest whose accessibility was on from launch never reports starting.
    let board = thread::spawn(move || -> std::io::Result<usize> {
        let mut count = 0;
        for line in board_reader.lines() {
            let req: serde_json::Value = serde_json::from_str(&line?)?;
            count += 1;
            let reply = match count {
                1 => serde_json::json!({
                    "op":"snapshot_reply","req_id":req.get("req_id"),"pid":1,
                    "error":"main_thread_timeout"
                }),
                2 => serde_json::json!({
                    "op":"snapshot_reply","req_id":req.get("req_id"),"pid":1,
                    "error":"main_thread_busy"
                }),
                _ => serde_json::json!({
                    "op":"snapshot_reply","req_id":req.get("req_id"),"pid":1,
                    "screen_w":390.0,"screen_h":844.0,"scale":3.0,"nodes":guest_nodes(1)
                }),
            };
            writeln!(board_stream, "{reply}")?;
        }
        Ok(count)
    });
    wait_for_guests(addr, 1)?;
    let (status, body) = http_req(addr, "GET", "/a11y/snapshot", &[], &[])?;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let snap: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(snap["nodes"][0]["label"], "Clock");
    handle.shutdown();
    assert_eq!(board.join().map_err(|_| "board failed")??, 3);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn starting_accessibility_is_retried_until_the_tree_is_ready() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("ax-starting")?;
    let path = root.join("a11y.sock");
    let mut cfg = base_cfg(&root, false);
    cfg.a11y_socket = Some(path.clone());
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing TCP endpoint")?;
    // The first refusal makes the host ask every other guest once, so that all
    // of them load their bundles together. Each guest refuses twice here.
    let guest = |pid: u32, kind: &'static str, starting: usize| -> Result<_, Box<dyn Error>> {
        let mut stream = guest_connection(&path, pid, kind)?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(thread::spawn(move || -> std::io::Result<usize> {
            let mut count = 0;
            for line in reader.lines() {
                let req: serde_json::Value = serde_json::from_str(&line?)?;
                count += 1;
                let reply = if count <= starting {
                    serde_json::json!({
                        "op":"snapshot_reply","req_id":req.get("req_id"),"pid":pid,
                        "error":"accessibility_starting"
                    })
                } else {
                    serde_json::json!({
                        "op":"snapshot_reply","req_id":req.get("req_id"),"pid":pid,
                        "screen_w":390.0,"screen_h":844.0,"scale":3.0,"nodes":guest_nodes(pid),
                        "front_pid":2,"front_bundle":"test.app",
                        "webviews":if pid == 2 {
                            serde_json::json!([{"web_pid":3,"x":0,"y":60,"w":390,"h":700}])
                        } else {
                            serde_json::json!([])
                        }
                    })
                };
                writeln!(stream, "{reply}")?;
            }
            Ok(count)
        }))
    };
    let board = guest(1, "springboard", 2)?;
    let app = guest(2, "app", 2)?;
    let web = guest(3, "webcontent", 2)?;
    wait_for_guests(addr, 3)?;
    let (status, body) = http_req(addr, "GET", "/a11y/snapshot", &[], &[])?;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let snap: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(snap["pid"], 2);
    let labels: Vec<_> = snap["nodes"]
        .as_array()
        .ok_or("missing nodes")?
        .iter()
        .filter_map(|node| node["label"].as_str())
        .collect();
    assert!(labels.contains(&"General"), "{labels:?}");
    assert!(labels.contains(&"Search"), "{labels:?}");
    handle.shutdown();
    // SpringBoard refuses twice. The app and the web view each spend one refusal
    // on the early request and one on a real query, then return their trees.
    assert_eq!(board.join().map_err(|_| "board failed")??, 5);
    assert_eq!(app.join().map_err(|_| "app failed")??, 4);
    assert_eq!(web.join().map_err(|_| "web failed")??, 3);
    fs::remove_dir_all(root)?;
    Ok(())
}

fn audio_stream(path: &Path, magic: [u8; 4]) -> Result<UnixStream, Box<dyn Error>> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(&magic)?;
    stream.write_all(&1_u32.to_le_bytes())?;
    stream.write_all(&48_000_u32.to_le_bytes())?;
    stream.write_all(&2_u16.to_le_bytes())?;
    stream.write_all(&1_u16.to_le_bytes())?;
    Ok(stream)
}

fn mic_packet(stream: &mut UnixStream) -> Result<[u8; 4096], Box<dyn Error>> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    assert_eq!(u32::from_le_bytes(size), 4096);
    let mut pcm = [0; 4096];
    stream.read_exact(&mut pcm)?;
    Ok(pcm)
}

fn mic_post(
    addr: SocketAddr,
    target: &str,
    body: &[u8],
) -> Result<serde_json::Value, Box<dyn Error>> {
    let (status, response) = http_req(addr, "POST", target, &[], body)?;
    assert_eq!(status, 200);
    let json: serde_json::Value = serde_json::from_slice(&response)?;
    assert_eq!(
        json.get("ok").and_then(serde_json::Value::as_bool),
        Some(true)
    );
    Ok(json)
}

fn audio_health(addr: SocketAddr) -> Result<serde_json::Value, Box<dyn Error>> {
    let (status, response) = http_req(addr, "GET", "/health", &[], &[])?;
    assert_eq!(status, 200);
    let json: serde_json::Value = serde_json::from_slice(&response)?;
    json.get("audio")
        .cloned()
        .ok_or_else(|| "missing audio health".into())
}

fn verify_440_hz(mic: &mut UnixStream) -> Result<(), Box<dyn Error>> {
    let mut samples = Vec::new();
    for _ in 0..10 {
        for frame in mic_packet(mic)?.as_chunks::<8>().0 {
            let (left, right) = frame.split_first_chunk::<4>().ok_or("missing channel")?;
            assert_eq!(left, right);
            samples.push(f32::from_le_bytes(*left));
        }
    }
    let crossings = samples
        .array_windows::<2>()
        .take(4799)
        .filter(|[a, b]| *a <= 0.0 && *b > 0.0)
        .count();
    assert_eq!(crossings * 10, 440, "cycles in 100 ms");
    let peak = samples.into_iter().fold(0.0_f32, f32::max);
    assert!((peak - 0.5).abs() < 0.001);
    Ok(())
}

#[test]
fn mic_tone_and_speaker_stream_concurrently_until_clear() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("mic-tone")?;
    let cfg = base_cfg(&root, true);
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing http")?;
    let socket = cfg.audio_socket.as_deref().ok_or("missing audio")?;
    let audio = handle.audio().ok_or("no server")?;
    let output = audio.subscribe();
    let mut speaker = audio_stream(socket, *b"XSA0")?;
    let tone = br#"{"freq_hz":440.0,"amplitude":0.5,"duration_ms":2000,"loop":true}"#;
    let response = mic_post(addr, "/audio/mic/tone", tone)?;
    assert_eq!(response["frames_queued"], 96_000);
    assert_eq!(response["looping"], true);
    let before = audio_health(addr)?;
    assert_eq!(before["mic_queued_frames"], 96_000);
    assert_eq!(before["mic_connected"], false);
    assert_eq!(before["mic_frames_sent"], 0);

    let mut mic = audio_stream(socket, *b"XSI0")?;
    verify_440_hz(&mut mic)?;
    let pcm = 0.25_f32.to_le_bytes().repeat(1024);
    speaker.write_all(&4096_u32.to_le_bytes())?;
    speaker.write_all(&pcm)?;
    assert_eq!(output.recv_timeout(Duration::from_secs(2))?, pcm);
    let during = audio_health(addr)?;
    assert_eq!(during["connected"], true);
    assert_eq!(during["frames_received"], 1);
    assert_eq!(during["mic_connected"], true);
    assert!(during["mic_frames_sent"].as_u64().ok_or("missing sent")? >= 512 * 9);
    mic_post(addr, "/audio/mic/clear", &[])?;
    assert_eq!(audio_health(addr)?["mic_queued_frames"], 0);
    // Previously written packets may still be buffered in the socket.
    for _ in 0..64 {
        if mic_packet(&mut mic)? == [0; 4096] {
            break;
        }
    }
    assert_eq!(mic_packet(&mut mic)?, [0; 4096]);
    drop(speaker);
    handle.shutdown();
    assert!(!audio.health().mic_connected);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn mic_raw_loop_and_mono_pcm16_wav_on_an_open_stream() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("mic-pcm")?;
    let cfg = base_cfg(&root, true);
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing http")?;
    let raw = [0.5_f32.to_le_bytes(), (-0.5_f32).to_le_bytes()].concat();
    let queued = mic_post(addr, "/audio/mic/pcm?loop=1", &raw)?;
    assert_eq!(queued["frames_queued"], 1);
    assert_eq!(queued["looping"], true);
    let mut mic = audio_stream(&root.join("audio.sock"), *b"XSI0")?;
    let expected = raw.repeat(512);
    assert_eq!(mic_packet(&mut mic)?.as_slice(), expected);
    assert_eq!(mic_packet(&mut mic)?.as_slice(), expected);

    // Mono, 16 kHz PCM16 with two samples (0, 0.75). Linear resampling
    // produces six stereo frames, followed by silence in the same packet.
    let wav = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\x04\0\0\0\0\0\0\x60";
    let queued = mic_post(addr, "/audio/mic/pcm", wav)?;
    assert_eq!(queued["frames_queued"], 6);
    assert_eq!(queued["looping"], false);
    let mut packet = mic_packet(&mut mic)?;
    for _ in 0..64 {
        if packet.as_slice() != expected {
            break;
        }
        packet = mic_packet(&mut mic)?;
    }
    let mut decoded: Vec<_> = [0.0_f32, 0.25, 0.5, 0.75, 0.75, 0.75]
        .into_iter()
        .flat_map(|v| v.to_le_bytes().repeat(2))
        .collect();
    decoded.resize(4096, 0);
    assert_eq!(packet.as_slice(), decoded);
    assert_eq!(mic_packet(&mut mic)?, [0; 4096]);
    assert_eq!(audio_health(addr)?["mic_queued_frames"], 0);
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn mic_http_limits_and_tone_query_validation() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("mic-http")?;
    let cfg = base_cfg(&root, true);
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing http")?;
    let queued = mic_post(addr, "/audio/mic/pcm", &vec![0; 4 * 1024 * 1024])?;
    assert_eq!(queued["frames_queued"], 524_288);
    let (status, _) = http_req(
        addr,
        "POST",
        "/audio/mic/pcm",
        &[("Content-Length", "4194305")],
        &[],
    )?;
    assert_eq!(status, 413);
    for path in [
        "/audio/mic/tone?freq=NaN&amplitude=0.5&duration_ms=100",
        "/audio/mic/tone?freq=440&amplitude=1.1&duration_ms=100",
        "/audio/mic/tone?freq=440&amplitude=0.5&duration_ms=30001",
        "/audio/mic/tone?freq=440&amplitude=0.5&duration_ms=9",
        "/audio/mic/tone?freq=20001&amplitude=0.5&duration_ms=10",
        "/audio/mic/tone?freq=19&amplitude=0.5&duration_ms=10",
        "/audio/mic/pcm?loop=maybe",
        "/audio/mic/pcm",
    ] {
        assert_eq!(http_req(addr, "POST", path, &[], &[])?.0, 400);
    }
    for body in [b"RIFFbad!".as_slice(), &[0; 7], &[0xff; 8]] {
        assert_eq!(http_req(addr, "POST", "/audio/mic/pcm", &[], body)?.0, 400);
    }
    assert_eq!(audio_health(addr)?["mic_queued_frames"], 524_288);
    let queued = mic_post(
        addr,
        "/audio/mic/tone?freq=440&amplitude=0.5&duration_ms=2000&loop=1",
        &[],
    )?;
    assert_eq!(queued["frames_queued"], 96_000);
    assert_eq!(queued["looping"], true);
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn mic_mutations_require_control_scope() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("mic-auth")?;
    let cfg = base_cfg(&root, true);
    let secret = b"mic-test-key";
    let mut options = ServeOptions::default();
    options.auth.oauth_hs256_secret = Some(secret.to_vec());
    let handle = ServeHandle::start_with_options(&cfg, options)?;
    let addr = handle.bound_http_addr().ok_or("missing http")?;
    for (scope, expected) in [("read", 403), ("control", 200)] {
        let token =
            xsim_serve::auth::issue_jwt_hs256(secret, "test", scope, None, None, 1, u64::MAX)?;
        let auth = format!("Bearer {token}");
        let (status, _) = http_req(
            addr,
            "POST",
            "/audio/mic/clear",
            &[("Authorization", &auth)],
            &[],
        )?;
        assert_eq!(status, expected);
    }
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn mic_clients_receive_the_same_one_shot_after_idle_silence() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("mic-fanout")?;
    let cfg = base_cfg(&root, true);
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing http")?;
    let socket = root.join("audio.sock");
    let mut first = audio_stream(&socket, *b"XSI0")?;
    let mut second = audio_stream(&socket, *b"XSI0")?;
    assert_eq!(mic_packet(&mut first)?, [0; 4096]);
    assert_eq!(mic_packet(&mut second)?, [0; 4096]);
    let pcm = 0.125_f32.to_le_bytes().repeat(1024);
    mic_post(addr, "/audio/mic/pcm", &pcm)?;
    for client in [&mut first, &mut second] {
        let mut packet = mic_packet(client)?;
        for _ in 0..64 {
            if packet != [0; 4096] {
                break;
            }
            packet = mic_packet(client)?;
        }
        assert_eq!(packet.as_slice(), pcm);
        assert_eq!(mic_packet(client)?, [0; 4096]);
    }
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn app_control_endpoints_manage_apps() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("app-ctrl")?;
    let log = root.join("simctl.log");
    let script = root.join("mock-simctl.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nif [ \"$4\" = \"terminate\" ]; then echo 'not running' >&2; exit 1; fi\nexit 0\n",
            log.display()
        ),
    )?;
    test_support::make_executable(&script)?;
    let mut cfg = base_cfg(&root, false);
    cfg.control = Some(SimctlControlConfig {
        simctl_bin: script,
        udid: "11111111-1111-1111-1111-111111111111".to_owned(),
        state_dir: root.join("state"),
        runtimes_dir: root.join("runtimes"),
        engine: "podman".to_owned(),
    });
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing HTTP address")?;

    let (st_term, b_term) = http_req(
        addr,
        "POST",
        "/control/app/terminate",
        &[("Content-Type", "application/json")],
        br#"{"bundle_id":"dev.test.App"}"#,
    )?;
    assert_eq!(st_term, 200, "{}", String::from_utf8_lossy(&b_term));
    let (st_bad, _) = http_req(
        addr,
        "POST",
        "/control/app/launch",
        &[("Content-Type", "application/json")],
        br#"{"bundle_id":"--bad"}"#,
    )?;
    assert_eq!(st_bad, 400);
    let (st_launch, b_launch) = http_req(
        addr,
        "POST",
        "/control/app/launch",
        &[("Content-Type", "application/json")],
        br#"{"bundle_id":"dev.test.App","terminate_running":true}"#,
    )?;
    assert_eq!(st_launch, 200, "{}", String::from_utf8_lossy(&b_launch));
    let logged = fs::read_to_string(&log)?;
    assert!(logged.contains("terminate 11111111-1111-1111-1111-111111111111 dev.test.App"));
    assert!(logged.contains("launch 11111111-1111-1111-1111-111111111111 dev.test.App"));

    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

fn read_indigo_tuples(
    indigo: &mut UnixStream,
    count: usize,
) -> Result<Vec<[u32; 3]>, Box<dyn Error>> {
    let mut pkts = Vec::with_capacity(count);
    for _ in 0..count {
        let mut buf = [0_u8; 48];
        indigo.read_exact(&mut buf)?;
        pkts.push([
            u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
            u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]),
            u32::from_le_bytes([buf[44], buf[45], buf[46], buf[47]]),
        ]);
    }
    Ok(pkts)
}

#[test]
fn json_tap_and_text_input_deliver_indigo_events() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("json-input")?;
    let handle = ServeHandle::start_with_options(&base_cfg(&root, false), ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("missing HTTP address")?;
    handle.store().publish(
        RawFrame {
            seq: 1,
            width: 1170,
            height: 2532,
            bytes_per_row: 1170 * 4,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: vec![0; 1170 * 2532 * 4].into(),
        },
        0,
    );
    let mut indigo = UnixStream::connect(root.join("input.sock"))?;
    indigo.set_read_timeout(Some(Duration::from_secs(3)))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !handle.input().is_connected() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(handle.input().is_connected());

    let hdrs = &[("Content-Type", "application/json")];
    let tap = br#"{"type":"tap","x":195.0,"y":422.0,"scale":3.0}"#;
    let txt = br#"{"type":"text","text":"Ab"}"#;
    assert_eq!(http_req(addr, "POST", "/input", hdrs, tap)?.0, 200);
    assert_eq!(http_req(addr, "POST", "/input", hdrs, txt)?.0, 200);

    let pkts = read_indigo_tuples(&mut indigo, 8)?;
    assert_eq!((pkts[0][0], pkts[1][0]), (1, 1));
    assert_eq!(
        &pkts[2..8],
        &[
            [2, 0xE1, 1],
            [2, 0x04, 1],
            [2, 0x04, 2],
            [2, 0xE1, 2],
            [2, 0x05, 1],
            [2, 0x05, 2],
        ]
    );

    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

fn input_client(root: &Path, handle: &ServeHandle) -> Result<UnixStream, Box<dyn Error>> {
    let socket = UnixStream::connect(root.join("input.sock"))?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !handle.input().is_connected() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(handle.input().is_connected());
    Ok(socket)
}

fn input_request(addr: SocketAddr, body: &serde_json::Value) -> Result<u16, Box<dyn Error>> {
    Ok(http_req(
        addr,
        "POST",
        "/input",
        &[("Content-Type", "application/json")],
        &serde_json::to_vec(body)?,
    )?
    .0)
}

fn expect_touch(
    socket: &mut UnixStream,
    phase: u32,
    point: (f64, f64),
) -> Result<(), Box<dyn Error>> {
    let mut packet = [0_u8; 48];
    socket.read_exact(&mut packet)?;
    assert_eq!(u32::from_le_bytes(packet[12..16].try_into()?), 1);
    assert_eq!(u32::from_le_bytes(packet[44..48].try_into()?), phase);
    let x = f64::from_le_bytes(packet[24..32].try_into()?);
    let y = f64::from_le_bytes(packet[32..40].try_into()?);
    assert!(
        (x - point.0).abs() < 0.0001 && (y - point.1).abs() < 0.0001,
        "{x},{y}"
    );
    Ok(())
}

fn mcp_tool(
    addr: SocketAddr,
    name: &str,
    args: &serde_json::Value,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let body = serde_json::to_vec(&serde_json::json!({
        "jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":name,"arguments":args}
    }))?;
    let (status, raw) = http_req(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &body,
    )?;
    assert_eq!(status, 200);
    let mut response: serde_json::Value = serde_json::from_slice(&raw)?;
    assert_eq!(
        response.pointer("/result/isError"),
        Some(&serde_json::Value::Bool(false)),
        "{response}"
    );
    Ok(response
        .pointer_mut("/result/content/0")
        .ok_or("missing content")?
        .take())
}

fn check_oriented_input(
    addr: SocketAddr,
    socket: &mut UnixStream,
    (w, h): (f64, f64),
    from: (f64, f64),
    to: (f64, f64),
) -> Result<(), Box<dyn Error>> {
    use serde_json::json;
    // Raw width 400 implies 1x even when the displayed width is 800.
    for tap in [
        json!({"type":"tap","x":0.2*w,"y":0.3*h}),
        json!({"type":"tap","x":0.1*w,"y":0.15*h,"scale":2}),
        json!({"type":"tap","x":0.2,"y":0.3,"normalized":true}),
    ] {
        assert_eq!(input_request(addr, &tap)?, 200);
        expect_touch(socket, 1, from)?;
        expect_touch(socket, 2, from)?;
    }
    mcp_tool(addr, "xsim.tap", &json!({"x_norm":0.2,"y_norm":0.3}))?;
    expect_touch(socket, 1, from)?;
    expect_touch(socket, 2, from)?;

    for (normalized, width, height) in [(true, 1.0, 1.0), (false, w, h)] {
        let swipe = json!({"type":"swipe","normalized":normalized,"steps":2,"duration_ms":20,
            "from_x":0.2*width,"from_y":0.3*height,"to_x":0.8*width,"to_y":0.7*height});
        assert_eq!(input_request(addr, &swipe)?, 200);
        expect_touch(socket, 1, from)?;
        expect_touch(socket, 3, (0.5, 0.5))?;
        expect_touch(socket, 3, to)?;
        expect_touch(socket, 2, to)?;
    }
    mcp_tool(
        addr,
        "xsim.swipe",
        &json!({"steps":1,"duration_ms":20,
        "x1_norm":0.2,"y1_norm":0.3,"x2_norm":0.8,"y2_norm":0.7}),
    )?;
    expect_touch(socket, 1, from)?;
    expect_touch(socket, 3, to)?;
    expect_touch(socket, 2, to)?;

    // The viewer already sent the inverted coordinates over binary HTTP.
    for (tag, phase) in [(1, 1), (3, 2)] {
        let body = [tag, 0, 0x07, 0xd0, 0x0b, 0xb8];
        assert_eq!(http_req(addr, "POST", "/input", &[], &body)?.0, 200);
        expect_touch(socket, phase, (0.2, 0.3))?;
    }
    Ok(())
}

#[test]
fn oriented_json_and_mcp_match_screenshots_while_binary_stays_raw() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("oriented-input")?;
    let handle = ServeHandle::start(&base_cfg(&root, false))?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    handle.store().publish(
        RawFrame {
            seq: 1,
            width: 400,
            height: 800,
            bytes_per_row: 1600,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: vec![0; 400 * 800 * 4].into(),
        },
        0,
    );
    let path = "/control/orientation?state_only=1";
    for (name, dims, from, to) in [
        ("portrait", (400.0, 800.0), (0.2, 0.3), (0.8, 0.7)),
        ("landscape-left", (800.0, 400.0), (0.7, 0.2), (0.3, 0.8)),
        ("landscape-right", (800.0, 400.0), (0.3, 0.8), (0.7, 0.2)),
        (
            "portrait-upside-down",
            (400.0, 800.0),
            (0.8, 0.7),
            (0.2, 0.3),
        ),
    ] {
        assert_eq!(http_req(addr, "POST", path, &[], name.as_bytes())?.0, 200);
        check_oriented_input(addr, &mut socket, dims, from, to)?;
    }
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn inferred_tap_scale_and_interpolated_swipes() -> Result<(), Box<dyn Error>> {
    use serde_json::json;
    let root = temp_dir("scale")?;
    let handle = ServeHandle::start_with_options(&base_cfg(&root, false), ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    for scale in 1_u32..=3 {
        let width = 390 * scale;
        let height = 844 * scale;
        handle.store().publish(
            RawFrame {
                seq: u64::from(scale),
                width,
                height,
                bytes_per_row: width * 4,
                pixel_format: XSIM_FRAME_BGRA,
                transport: FrameTransport::Inline,
                received_at: Instant::now(),
                pixels: vec![0; usize::try_from(width * height * 4)?].into(),
            },
            0,
        );
        assert_eq!(
            input_request(addr, &json!({"type":"tap","x":195,"y":422}))?,
            200
        );
        expect_touch(&mut socket, 1, (0.5, 0.5))?;
        expect_touch(&mut socket, 2, (0.5, 0.5))?;
        let swipe = json!({"type":"swipe","from_x":0,"from_y":844,"to_x":390,"to_y":0,
            "steps":1,"duration_ms":1,"hold_ms":35});
        let start = Instant::now();
        assert_eq!(input_request(addr, &swipe)?, 200);
        assert!(start.elapsed() >= Duration::from_millis(55));
        expect_touch(&mut socket, 1, (0.0, 1.0))?;
        expect_touch(&mut socket, 3, (0.5, 0.5))?;
        expect_touch(&mut socket, 3, (1.0, 0.0))?;
        expect_touch(&mut socket, 2, (1.0, 0.0))?;
    }
    let bad = json!({"type":"swipe","normalized":true,"from_x":0,"from_y":0,"to_x":1.1,"to_y":1});
    assert_eq!(input_request(addr, &bad)?, 400);
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn hardware_button_taps_holds_and_face_id_gestures() -> Result<(), Box<dyn Error>> {
    use serde_json::json;
    let root = temp_dir("gestures")?;
    let handle = ServeHandle::start_with_options(&base_cfg(&root, false), ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    for (name, code) in [
        ("home", 0),
        ("lock", 1),
        ("volume-up", 405),
        ("volume-down", 406),
        ("ringer", 401),
    ] {
        let mut body = json!({"type":"button","button":name});
        if code != 0 {
            body["hold_ms"] = json!(1);
        }
        assert_eq!(input_request(addr, &body)?, 200);
        assert_eq!(
            read_indigo_tuples(&mut socket, 2)?,
            [[3, code, 1], [3, code, 2]]
        );
    }
    assert_eq!(
        input_request(addr, &json!({"type":"button","button":"invalid"}))?,
        400
    );
    assert_eq!(
        input_request(addr, &json!({"type":"gesture","gesture":"invalid"}))?,
        400
    );
    assert_eq!(
        input_request(addr, &json!({"type":"gesture","gesture":"home"}))?,
        200
    );
    assert_eq!(read_indigo_tuples(&mut socket, 2)?, [[3, 0, 1], [3, 0, 2]]);
    let switcher_start = Instant::now();
    assert_eq!(
        input_request(addr, &json!({"type":"gesture","gesture":"app-switcher"}))?,
        200
    );
    assert!(switcher_start.elapsed() >= Duration::from_millis(140));
    assert_eq!(
        read_indigo_tuples(&mut socket, 4)?,
        [[3, 0, 1], [3, 0, 2], [3, 0, 1], [3, 0, 2]]
    );
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn named_gestures_follow_all_display_edges_without_a_frame() -> Result<(), Box<dyn Error>> {
    use serde_json::json;
    let root = temp_dir("edges")?;
    let handle = ServeHandle::start(&base_cfg(&root, false))?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    let path = "/control/orientation?state_only=1";
    for (orientation, control, notification, back) in [
        (
            "portrait",
            ((0.88, 0.025), (0.88, 0.35)),
            ((0.35, 0.02), (0.35, 0.45)),
            ((0.008, 0.5), (0.72, 0.5)),
        ),
        (
            "landscape-left",
            ((0.975, 0.88), (0.65, 0.88)),
            ((0.98, 0.35), (0.55, 0.35)),
            ((0.5, 0.008), (0.5, 0.72)),
        ),
        (
            "landscape-right",
            ((0.025, 0.12), (0.35, 0.12)),
            ((0.02, 0.65), (0.45, 0.65)),
            ((0.5, 0.992), (0.5, 0.28)),
        ),
        (
            "portrait-upside-down",
            ((0.12, 0.975), (0.12, 0.65)),
            ((0.65, 0.98), (0.65, 0.55)),
            ((0.992, 0.5), (0.28, 0.5)),
        ),
    ] {
        assert_eq!(
            http_req(addr, "POST", path, &[], orientation.as_bytes())?.0,
            200
        );
        for (gesture, (from, to), steps) in [
            ("control-center", control, 12),
            ("notification-center", notification, 12),
            ("back", back, 14),
        ] {
            assert_eq!(
                input_request(addr, &json!({"type":"gesture","gesture":gesture}))?,
                200
            );
            expect_touch(&mut socket, 1, from)?;
            assert_eq!(
                read_indigo_tuples(&mut socket, steps - 1)?,
                vec![[1, 0, 3]; steps - 1]
            );
            expect_touch(&mut socket, 3, to)?;
            expect_touch(&mut socket, 2, to)?;
        }
    }
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn text_modes_choose_hid_or_exact_utf8_paste_and_propagate_failure() -> Result<(), Box<dyn Error>> {
    use serde_json::json;
    let root = temp_dir("paste")?;
    let mut cfg = base_cfg(&root, false);
    let simctl_bin = root.join("mock-xsim");
    fs::write(
        &simctl_bin,
        r#"#!/bin/sh
set -eu
case "$*" in
    "--engine docker simctl pbcopy device")
        cat > "$XSIM_STATE_DIR/clipboard"
        test ! -f "$XSIM_STATE_DIR/fail" ;;
    "--engine docker simctl pbpaste device") cat "$XSIM_STATE_DIR/clipboard" ;;
    *) exit 1 ;;
esac
"#,
    )?;
    test_support::make_executable(&simctl_bin)?;
    cfg.control = Some(SimctlControlConfig {
        simctl_bin,
        udid: "device".to_owned(),
        state_dir: root.clone(),
        runtimes_dir: root.clone(),
        engine: "docker".to_owned(),
    });
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    let clipboard = root.join("clipboard");
    for (mode, text) in [
        (
            "auto",
            "\u{e9} \u{627}\u{644}\u{639}\u{631}\u{628}\u{64a}\u{629}",
        ),
        ("auto", &"x".repeat(65)),
        ("auto", "a\tb"),
        ("paste", "short"),
        ("paste", &"x".repeat(128 * 1024)),
    ] {
        let body = json!({"type":"text","text":text,"mode":mode});
        assert_eq!(input_request(addr, &body)?, 200);
        assert_eq!(fs::read_to_string(&clipboard)?, text);
        assert_eq!(
            read_indigo_tuples(&mut socket, 4)?,
            [[2, 0xE3, 1], [2, 0x19, 1], [2, 0x19, 2], [2, 0xE3, 2]]
        );
    }
    fs::write(root.join("fail"), "")?;
    for (mode, status) in [("auto", 502), ("hid", 400), ("invalid", 400)] {
        assert_eq!(
            input_request(addr, &json!({"type":"text","mode":mode,"text":"a\u{e9}"}))?,
            status
        );
    }
    let start = Instant::now();
    assert_eq!(
        input_request(addr, &json!({"type":"text","mode":"hid","text":"A"}))?,
        200
    );
    assert!(start.elapsed() >= Duration::from_millis(56));
    assert_eq!(
        read_indigo_tuples(&mut socket, 4)?,
        [[2, 0xE1, 1], [2, 4, 1], [2, 4, 2], [2, 0xE1, 2]]
    );
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn hub_binary_fallback_delivers_button_taps_and_pointer_events() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("hub-input")?;
    let handle = ServeHandle::start_with_options(&base_cfg(&root, false), ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    let (status, html) = http_req(addr, "GET", "/hub", &[], &[])?;
    assert_eq!(status, 200);
    let html = String::from_utf8(html)?;
    let headers = &[("Content-Type", "application/octet-stream")];
    assert!(!html.contains("innerHTML"));
    assert!(html.contains("name.textContent = d.name;"));
    assert!(html.contains("state.textContent = d.state;"));
    assert!(html.contains(r#"onclick="appSwitcher()">App Switcher"#));
    assert!(html.contains("JSON.stringify({type:'gesture', gesture:'app-switcher'})"));
    for (label, code) in [
        ("Home", 0_u16),
        ("Lock", 1),
        ("Volume Up", 405),
        ("Volume Down", 406),
        ("Ringer", 401),
    ] {
        assert!(html.contains(&format!(r#"onclick="sendBtn({code})">{label}"#)));
        let [high, low] = code.to_be_bytes();
        let body = [10, 0, high, low, 0, 0];
        assert_eq!(http_req(addr, "POST", "/input", headers, &body)?.0, 200);
        let button = u32::from(code);
        assert_eq!(
            read_indigo_tuples(&mut socket, 2)?,
            [[3, button, 1], [3, button, 2]]
        );
    }
    for (tag, phase) in [(1, 1), (2, 3), (3, 2)] {
        let [xh, xl] = (u16::from(tag) * 2500).to_be_bytes();
        let [yh, yl] = 7500_u16.to_be_bytes();
        let body = [tag, 0_u8, xh, xl, yh, yl];
        assert_eq!(http_req(addr, "POST", "/input", headers, &body)?.0, 200);
        expect_touch(&mut socket, phase, (f64::from(tag) * 0.25, 0.75))?;
    }
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

fn hub_control_config(root: &Path) -> Result<ServeConfig, Box<dyn Error>> {
    let mut cfg = base_cfg(root, false);
    let simctl_bin = root.join("mock-xsim");
    fs::write(
        &simctl_bin,
        r#"#!/bin/sh
set -eu
case "$*" in
    "--engine podman simctl ui device orientation portrait"|"--engine podman simctl ui device orientation landscape-left") ;;
    "--engine podman simctl pbcopy device") cat > "$XSIM_STATE_DIR/clipboard" ;;
    "--engine podman simctl pbpaste device")
        cd "$XSIM_STATE_DIR"
        if test -f stale; then printf 'stale'; exit 0; fi
        if test -f delayed; then rm delayed; printf 'stale'; exit 0; fi
        cat clipboard ;;
    *) exit 1 ;;
esac
"#,
    )?;
    test_support::make_executable(&simctl_bin)?;
    cfg.control = Some(SimctlControlConfig {
        simctl_bin,
        udid: "device".to_owned(),
        state_dir: root.to_path_buf(),
        runtimes_dir: root.to_path_buf(),
        engine: "podman".to_owned(),
    });
    Ok(cfg)
}

#[test]
fn stale_pasteboard_and_missing_web_inspector_never_type_into_native_fields()
-> Result<(), Box<dyn Error>> {
    use serde_json::json;
    let root = temp_dir("confirm")?;
    let handle = ServeHandle::start(&hub_control_config(&root)?)?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    let web = json!({"type":"text","mode":"web","text":"secret"});
    let (status, body) = http_req(addr, "POST", "/input", &[], &serde_json::to_vec(&web)?)?;
    assert_eq!(status, 503);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body)?,
        json!({"error":"web_target_unavailable"})
    );
    assert!(!root.join("clipboard").exists());

    let paste = json!({"type":"text","mode":"paste","text":"  exact\n"});
    fs::write(root.join("stale"), "")?;
    let (status, body) = http_req(addr, "POST", "/input", &[], &serde_json::to_vec(&paste)?)?;
    assert_eq!(status, 504);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body)?,
        json!({"error":"clipboard_unconfirmed"})
    );
    // A subsequent explicit native key is the first input received.
    assert_eq!(
        input_request(addr, &json!({"type":"text","text":"a"}))?,
        200
    );
    assert_eq!(read_indigo_tuples(&mut socket, 2)?, [[2, 4, 1], [2, 4, 2]]);

    fs::rename(root.join("stale"), root.join("delayed"))?;
    assert_eq!(input_request(addr, &paste)?, 200);
    assert!(!root.join("delayed").exists());
    assert_eq!(
        read_indigo_tuples(&mut socket, 4)?,
        [[2, 0xE3, 1], [2, 0x19, 1], [2, 0x19, 2], [2, 0xE3, 2]]
    );
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn hub_orientation_clipboard_and_text_round_trip() -> Result<(), Box<dyn Error>> {
    use serde_json::json;
    let root = temp_dir("hub-text")?;
    let cfg = hub_control_config(&root)?;
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    let headers = &[("Content-Type", "text/plain; charset=utf-8")];
    for name in ["landscape-left", "portrait"] {
        let path = "/control/orientation";
        assert_eq!(
            http_req(addr, "POST", path, headers, name.as_bytes())?.0,
            200
        );
        assert_health_orientation(addr, name)?;
    }
    let clip = "  {raw} \u{2603}  ";
    assert_eq!(
        http_req(addr, "POST", "/clipboard", headers, clip.as_bytes())?.0,
        200
    );
    let (status, body) = http_req(addr, "GET", "/clipboard", &[], &[])?;
    assert_eq!(status, 200);
    assert_eq!(body, clip.as_bytes());

    let text = json!({"type":"text","text":"Az!"});
    assert_eq!(input_request(addr, &text)?, 200);
    assert_eq!(
        read_indigo_tuples(&mut socket, 10)?,
        [
            [2, 0xE1, 1],
            [2, 4, 1],
            [2, 4, 2],
            [2, 0xE1, 2],
            [2, 29, 1],
            [2, 29, 2],
            [2, 0xE1, 1],
            [2, 0x1E, 1],
            [2, 0x1E, 2],
            [2, 0xE1, 2],
        ]
    );
    let typed = "Unicode: \u{1f680}";
    assert_eq!(
        input_request(addr, &json!({"type":"text","text":typed}))?,
        200
    );
    assert_eq!(fs::read_to_string(root.join("clipboard"))?, typed);
    assert_eq!(
        read_indigo_tuples(&mut socket, 4)?,
        [[2, 0xE3, 1], [2, 0x19, 1], [2, 0x19, 2], [2, 0xE3, 2]]
    );
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn mcp_swipe_paces_each_move_and_holds_before_lifting() -> Result<(), Box<dyn Error>> {
    use serde_json::json;
    let root = temp_dir("mcp-swipe")?;
    let handle = ServeHandle::start_with_options(&base_cfg(&root, false), ServeOptions::default())?;
    let addr = handle.bound_http_addr().ok_or("address")?;
    let mut socket = input_client(&root, &handle)?;
    for (duration, expected_ms, hold) in [(None, 220, 0), (Some(1), 20, 0), (Some(120), 120, 80)] {
        let mut args = json!({"x1_norm":0, "y1_norm":1, "x2_norm":1, "y2_norm":0, "steps":2});
        if let Some(ms) = duration {
            args["duration_ms"] = json!(ms);
            args["hold_ms"] = json!(hold);
        }
        let body = serde_json::to_vec(&json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params":{"name":"xsim.swipe","arguments":args}
        }))?;
        let start = Instant::now();
        let request = thread::spawn(move || {
            http_req(
                addr,
                "POST",
                "/mcp",
                &[("Content-Type", "application/json")],
                &body,
            )
            .map_err(|e| e.to_string())
        });
        expect_touch(&mut socket, 1, (0.0, 1.0))?;
        expect_touch(&mut socket, 3, (0.5, 0.5))?;
        assert!(start.elapsed() >= Duration::from_millis(expected_ms / 2));
        expect_touch(&mut socket, 3, (1.0, 0.0))?;
        assert!(start.elapsed() >= Duration::from_millis(expected_ms));
        for tick in 1..=hold / 40 {
            expect_touch(&mut socket, 3, (1.0, 0.0))?;
            assert!(start.elapsed() >= Duration::from_millis(expected_ms + tick * 40));
        }
        expect_touch(&mut socket, 2, (1.0, 0.0))?;
        assert!(start.elapsed() >= Duration::from_millis(expected_ms + hold));
        let (status, response) = request.join().map_err(|_| "MCP client panicked")??;
        assert_eq!(status, 200);
        let reply: serde_json::Value = serde_json::from_slice(&response)?;
        assert_eq!(reply["result"]["isError"], false);
    }
    handle.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

fn assert_web_clips(snap: &serde_json::Value) {
    for (index, x, y, width, height) in [(3, 40.0, 100.0, 50.0, 12.0), (4, 0.0, 80.0, 10.0, 16.0)] {
        let node = snap["nodes"].get(index).unwrap_or(&serde_json::Value::Null);
        assert_eq!(node["label"], "Search");
        assert_eq!(node["ref_id"], format!("@e{}", index + 1));
        assert_eq!(
            node["bounds_pt"],
            serde_json::json!({"x":x,"y":y,"width":width,"height":height})
        );
    }
}

#[test]
fn websocket_split_ping_survives_the_input_poll_interval() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("split-ws")?;
    let cfg = base_cfg(&root, false);
    let server = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = server.bound_http_addr().ok_or("missing endpoint")?;
    let mut socket = TcpStream::connect(addr)?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.write_all(b"GET /ws HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")?;
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut response = String::new();
    while !response.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut response)?, 0);
    }
    assert!(response.starts_with("HTTP/1.1 101"));
    socket.write_all(&[0x89, 0x82, 0x11])?;
    thread::sleep(Duration::from_millis(350));
    socket.write_all(&[0x22, 0x33, 0x44, b'a' ^ 0x11, b'b' ^ 0x22, 0x89, 0x00])?;
    for expected in [b"ab".as_slice(), b""] {
        let pong = read_ws_frame(&mut reader, 1024)?;
        assert_eq!(pong.opcode, WsOpcode::Pong);
        assert_eq!(pong.payload, expected);
    }
    server.shutdown();
    assert_eq!(reader.read(&mut [0])?, 0);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn video_limit_reserves_control_capacity_and_shutdown_cancels_reads() -> Result<(), Box<dyn Error>>
{
    let root = temp_dir("limits")?;
    let cfg = base_cfg(&root, false);
    let server = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = server.bound_http_addr().ok_or("missing endpoint")?;
    let mut streams = Vec::new();
    for index in 0..8 {
        let mut socket = TcpStream::connect(addr)?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        let path = if index % 2 == 0 {
            "/stream.mjpeg"
        } else {
            "/stream.xsf0"
        };
        write!(socket, "GET {path} HTTP/1.1\r\n\r\n")?;
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        assert!(line.starts_with("HTTP/1.1 200"));
        streams.push(reader);
    }
    assert_eq!(http_req(addr, "GET", "/ws?video=mjpeg", &[], &[])?.0, 503);
    drop(streams.pop());
    // Missing upgrade key yields 400 once the idle stream has returned its permit.
    let deadline = Instant::now() + Duration::from_secs(2);
    while http_req(addr, "GET", "/ws?video=mjpeg", &[], &[])?.0 != 400 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(http_req(addr, "GET", "/health", &[], &[])?.0, 200);
    let mut unix = UnixStream::connect(cfg.serve_socket.as_ref().ok_or("missing Unix endpoint")?)?;
    unix.set_read_timeout(Some(Duration::from_secs(2)))?;
    unix.write_all(b"GET /health HTTP/1.1\r\nConnection: keep-alive\r\n\r\n")?;
    let mut live = BufReader::new(unix);
    let mut status = String::new();
    live.read_line(&mut status)?;
    assert!(status.starts_with("HTTP/1.1 200"));
    live.get_mut()
        .write_all(b"POST /input HTTP/1.1\r\nContent-Length: 100\r\n\r\nx")?;
    let start = Instant::now();
    server.shutdown();
    assert!(start.elapsed() < Duration::from_secs(2));
    // A Unix socket reports a reset, not end of file, if the server closes it with bytes unread.
    let mut rest = Vec::new();
    if let Err(err) = live.read_to_end(&mut rest) {
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn saturated_http_listener_returns_json_and_closes() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("saturated")?;
    let cfg = base_cfg(&root, false);
    let server = ServeHandle::start_with_options(&cfg, ServeOptions::default())?;
    let addr = server.bound_http_addr().ok_or("missing endpoint")?;
    let mut active = Vec::new();
    for _ in 0..64 {
        let mut socket = TcpStream::connect(addr)?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        socket.write_all(b"GET /health HTTP/1.1\r\nConnection: keep-alive\r\n\r\n")?;
        let mut reader = BufReader::new(socket);
        let mut status = String::new();
        reader.read_line(&mut status)?;
        assert!(status.starts_with("HTTP/1.1 200"));
        active.push(reader);
    }
    let mut client = TcpStream::connect(addr)?;
    client.set_read_timeout(Some(Duration::from_secs(3)))?;
    client.write_all(b"GET /health HTTP/1.1\r\n\r\n")?;
    let mut response = String::new();
    client.read_to_string(&mut response)?;
    let (headers, body) = response.split_once("\r\n\r\n").ok_or("missing headers")?;
    assert!(headers.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
    assert!(headers.contains("Content-Type: application/json"));
    assert!(headers.contains("Connection: close"));
    assert_eq!(body, r#"{"error":"too_many_sessions"}"#);
    drop(active.pop());
    let deadline = Instant::now() + Duration::from_secs(2);
    while http_req(addr, "GET", "/health", &[], &[])?.0 != 200 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    server.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

fn send_secondary_shm(
    cfg: &ServeConfig,
    server: &ServeHandle,
    seq: u64,
    invalidated: bool,
) -> Result<(), Box<dyn Error>> {
    use xsim_serve::ingest::{
        XSIM_FRAME_FLAG_SHM_RING, XSIM_FRAME_SHM_MAGIC, XSIM_FRAME_SHM_VERSION,
        XSIM_FRAME_VERSION_SHM,
    };
    // Both test publications use slot 0. The producer can invalidate the
    // header after sending a doorbell but before the lazy reader runs.
    let mut ring = [0_u8; 64 + 3 * 256];
    ring[0..4].copy_from_slice(&XSIM_FRAME_SHM_MAGIC.to_le_bytes());
    ring[4..8].copy_from_slice(&XSIM_FRAME_SHM_VERSION.to_le_bytes());
    ring[8..12].copy_from_slice(&64_u32.to_le_bytes());
    ring[12..16].copy_from_slice(&3_u32.to_le_bytes());
    ring[16..24].copy_from_slice(&256_u64.to_le_bytes());
    ring[60..64].copy_from_slice(&2_u32.to_le_bytes());
    let mut header = [0; XSIM_FRAME_HEADER_SIZE];
    header[0..4].copy_from_slice(&XSIM_FRAME_MAGIC.to_le_bytes());
    header[4..8].copy_from_slice(&XSIM_FRAME_VERSION_SHM.to_le_bytes());
    header[8..12].copy_from_slice(&48_u32.to_le_bytes());
    header[12..16].copy_from_slice(&XSIM_FRAME_FLAG_SHM_RING.to_le_bytes());
    header[16..24].copy_from_slice(&seq.to_le_bytes());
    header[24..28].copy_from_slice(&8_u32.to_le_bytes());
    header[28..32].copy_from_slice(&8_u32.to_le_bytes());
    header[32..36].copy_from_slice(&32_u32.to_le_bytes());
    header[36..40].copy_from_slice(&XSIM_FRAME_BGRA.to_le_bytes());
    header[40..48].copy_from_slice(&256_u64.to_le_bytes());
    if !invalidated {
        ring[24..32].copy_from_slice(&header[16..24]);
        ring[36..60].copy_from_slice(&header[24..48]);
        ring[64..320].fill(127);
    }
    fs::write(cfg.effective_shm_path(), ring)?;
    UnixStream::connect(&cfg.display_socket)?.write_all(&header)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !server
        .store()
        .displays()
        .iter()
        .any(|d| d.display_id == 2 && d.seq == seq)
    {
        assert!(Instant::now() < deadline, "missing SHM doorbell {seq}");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn stale_secondary_screenshot_is_retryable_over_http_and_mcp() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("stale-screenshot")?;
    let cfg = base_cfg(&root, false);
    let server = ServeHandle::start(&cfg)?;
    let addr = server.bound_http_addr().ok_or("missing endpoint")?;
    let path = "/screenshot.png?display_id=2";
    assert_eq!(http_req(addr, "GET", path, &[], &[])?.0, 404);
    send_secondary_shm(&cfg, &server, 6, true)?;
    let (status, body) = http_req(addr, "GET", path, &[], &[])?;
    assert_eq!(status, 503);
    let error: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(error["error"], "frame_unavailable");
    assert_eq!(error["retryable"], true);
    let request = serde_json::to_vec(&serde_json::json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"xsim.screenshot", "arguments":{"display_id":2}}
    }))?;
    let (status, body) = http_req(
        addr,
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        &request,
    )?;
    assert_eq!(status, 200);
    let response: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(response["result"]["isError"], true);
    let message = response["result"]["content"][0]["text"]
        .as_str()
        .ok_or("missing message")?;
    assert!(
        message.contains("retry") && message.contains("display_id 2"),
        "{message}"
    );
    send_secondary_shm(&cfg, &server, 9, false)?;
    let (status, png) = http_req(addr, "GET", path, &[], &[])?;
    assert_eq!(status, 200);
    assert!(png.starts_with(b"\x89PNG"));
    let image = mcp_tool(
        addr,
        "xsim.screenshot",
        &serde_json::json!({"display_id":2}),
    )?;
    assert_eq!(image["data"], xsim_serve::websocket::base64_encode(&png));
    server.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn watch_only_enforces_http_and_websocket_policy() -> Result<(), Box<dyn Error>> {
    let root = temp_dir("watch")?;
    let cfg = base_cfg(&root, false);
    let mut options = ServeOptions::default();
    options.auth.watch_only = true;
    assert!(ServeHandle::start_with_options(&cfg, options.clone()).is_err());
    options.auth.add_static_token("watch");
    let server = ServeHandle::start_with_options(&cfg, options)?;
    let addr = server.bound_http_addr().ok_or("missing endpoint")?;
    let headers = [("Authorization", "Bearer watch")];
    for path in [
        "/input",
        "/control/shake",
        "/control/keyframe",
        "/clipboard",
        "/shutdown",
        "/net/record",
        "/audio/mic/clear",
        "/mcp",
        "/control/future",
    ] {
        assert_eq!(
            http_req(addr, "POST", path, &headers, &[])?.0,
            403,
            "{path}"
        );
    }
    assert_eq!(http_req(addr, "GET", "/ws", &headers, &[])?.0, 403);
    assert_eq!(http_req(addr, "POST", "/input", &[], &[])?.0, 401);
    assert_eq!(http_req(addr, "POST", "/shutdown", &[], &[])?.0, 401);
    assert_eq!(
        http_req(
            addr,
            "POST",
            "/input",
            &[("Authorization", "Bearer wrong")],
            &[]
        )?
        .0,
        401
    );
    assert_eq!(http_req(addr, "GET", "/devices", &[], &[])?.0, 401);
    assert_eq!(
        http_req(addr, "GET", "/devices?token=watch", &[], &[])?.0,
        200
    );
    assert_eq!(http_req(addr, "GET", "/health", &[], &[])?.0, 200);
    let html = String::from_utf8(http_req(addr, "GET", "/hub", &[], &[])?.1)?;
    assert!(
        html.contains("Read-only")
            && !html.contains("/input")
            && !html.contains("/screenshot.png?")
    );
    let mut socket = TcpStream::connect(addr)?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.write_all(b"GET /ws?video=mjpeg&token=watch HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")?;
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut response = String::new();
    while !response.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut response)?, 0);
    }
    assert!(response.starts_with("HTTP/1.1 101"));
    socket.write_all(&[0x82, 0x86, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0])?;
    let close = read_ws_frame(&mut reader, 1024)?;
    assert_eq!(close.opcode, WsOpcode::Close);
    assert_eq!(close.payload, 1008_u16.to_be_bytes());
    server.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
}
