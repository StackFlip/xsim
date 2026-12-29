//! Live video and touches of a leased simulator, in the framing that T3 Code's viewer speaks.
//!
//! Both follow the raw framebuffer. The viewer turns the picture and its touches itself, from the
//! orientation that it is told.

use std::collections::BTreeSet;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use xsim_serve::http::{BidirStream, HttpRequest};
use xsim_serve::websocket::{WsFrame, WsOpcode, compute_ws_accept, read_ws_frame, write_ws_frame};
use xsim_serve::{FRAME_HEADER_LEN, FrameHeader, HardwareButton, InputEvent, VideoCodec};

use super::controls::{Finger, menu};
use super::lease::Lease;
use super::simulators::Simulators;

/// How soon an ended lease or a rotated screen is noticed.
const TICK: Duration = Duration::from_millis(500);
const KEEP_ALIVE: Duration = Duration::from_secs(5);
const READ_CHUNK: usize = 64 * 1024;
const MAX_HEAD_BYTES: usize = 8192;
const MAX_INPUT_BYTES: usize = 64 * 1024;

const TAG_KEEP_ALIVE: u8 = 0;
const TAG_DESCRIPTION: u8 = 1;
const TAG_KEY_FRAME: u8 = 2;
const TAG_DELTA: u8 = 3;

const TAG_TOUCH: u8 = 0x03;
const TAG_BUTTON: u8 = 0x04;
const TAG_KEY: u8 = 0x06;
const TAG_ORIENTATION: u8 = 0x07;
const TAG_TEXT: u8 = 0x08;
const TAG_SCREEN: u8 = 0x82;
const TAG_INPUT_READY: u8 = 0x83;

const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.to_owned())
}

/// Turns access units into packets that a decoder can start with at any key frame.
#[derive(Debug, Default)]
pub(super) struct Packager {
    sps: Vec<u8>,
    pps: Vec<u8>,
    /// The description that the viewer's decoder was set up with.
    sent: Vec<u8>,
}

impl Packager {
    /// Packets for one access unit of length-prefixed NAL units. Empty until the first key frame.
    pub(super) fn packets(&mut self, mut unit: &[u8]) -> io::Result<Vec<u8>> {
        let mut picture = Vec::with_capacity(unit.len());
        let mut key_frame = false;
        while !unit.is_empty() {
            let (nal, rest) = split_nal(unit).ok_or_else(|| invalid("broken H.264 unit"))?;
            match nal.first().map(|header| header & 0x1f) {
                Some(NAL_SPS) => self.sps = nal.to_vec(),
                Some(NAL_PPS) => self.pps = nal.to_vec(),
                kind => {
                    key_frame |= kind == Some(NAL_IDR);
                    let taken = unit.len() - rest.len();
                    picture.extend_from_slice(unit.get(..taken).unwrap_or_default());
                }
            }
            unit = rest;
        }
        let description = self.description()?;
        let mut out = Vec::new();
        let undecodable = description.is_empty() || (self.sent != description && !key_frame);
        if picture.is_empty() || undecodable {
            return Ok(out);
        }
        if self.sent != description {
            push_packet(&mut out, TAG_DESCRIPTION, &description)?;
            self.sent = description;
        }
        let tag = if key_frame { TAG_KEY_FRAME } else { TAG_DELTA };
        push_packet(&mut out, tag, &picture)?;
        Ok(out)
    }

    /// `AVCDecoderConfigurationRecord` of ISO/IEC 14496-15, or nothing before the parameter sets.
    fn description(&self) -> io::Result<Vec<u8>> {
        let (Some(profile), false) = (self.sps.get(1..4), self.pps.is_empty()) else {
            return Ok(Vec::new());
        };
        let length = |set: &[u8]| {
            u16::try_from(set.len())
                .map(u16::to_be_bytes)
                .map_err(|_| invalid("oversized H.264 parameter set"))
        };
        let mut record = vec![1];
        record.extend_from_slice(profile);
        record.extend_from_slice(&[0xff, 0xe1]);
        record.extend_from_slice(&length(&self.sps)?);
        record.extend_from_slice(&self.sps);
        record.push(1);
        record.extend_from_slice(&length(&self.pps)?);
        record.extend_from_slice(&self.pps);
        Ok(record)
    }
}

/// Split off the first NAL unit, without its length prefix.
fn split_nal(unit: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = unit.split_first_chunk::<4>()?;
    let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
    (length > 0).then(|| rest.split_at_checked(length))?
}

fn push_packet(out: &mut Vec<u8>, tag: u8, payload: &[u8]) -> io::Result<()> {
    let length = u32::try_from(payload.len() + 1).map_err(|_| invalid("oversized video packet"))?;
    out.extend_from_slice(&length.to_be_bytes());
    out.push(tag);
    out.extend_from_slice(payload);
    Ok(())
}

/// Take one whole frame off the front of `buffer`, if it has arrived.
fn take_frame(buffer: &mut Vec<u8>) -> io::Result<Option<Vec<u8>>> {
    let Some((head, rest)) = buffer.split_at_checked(FRAME_HEADER_LEN) else {
        return Ok(None);
    };
    let header = FrameHeader::decode(head).map_err(|e| invalid(&e.to_string()))?;
    if header.codec != VideoCodec::AvccH264 {
        return Err(invalid("the display server sent another codec"));
    }
    let length = usize::try_from(header.payload_len).map_err(|_| invalid("oversized frame"))?;
    let Some(payload) = rest.get(..length).map(<[u8]>::to_vec) else {
        return Ok(None);
    };
    buffer.drain(..FRAME_HEADER_LEN + length);
    Ok(Some(payload))
}

/// Skip the response head of the display server.
fn expect_video(reader: &mut impl BufRead) -> io::Result<()> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let left = MAX_HEAD_BYTES.saturating_sub(head.len());
        let read = reader
            .by_ref()
            .take(u64::try_from(left).unwrap_or_default())
            .read_until(b'\n', &mut head)?;
        if read == 0 {
            return Err(invalid("no video response from the display server"));
        }
    }
    if head.starts_with(b"HTTP/1.1 200 ") {
        Ok(())
    } else {
        Err(invalid("the display server refused the video stream"))
    }
}

/// Relay video until the viewer leaves, the simulator stops or the lease ends.
pub(super) fn relay_video(
    host: &dyn Simulators,
    lease: &Lease,
    viewer: &mut dyn Write,
) -> io::Result<()> {
    if let Some(root) = std::env::var_os("XSIM_CONTROLS_TRIAL")
        && let Some(path) = host.frames(&lease.simulator.udid)
    {
        let screen = screen_packet(host, &lease.simulator.udid).map_err(io::Error::other)?;
        menu(lease).update(&screen);
        if super::native::stream(&path, std::path::Path::new(&root), lease, viewer)? {
            return Ok(());
        }
    }
    let source = host
        .video(&lease.simulator.udid)
        .map_err(io::Error::other)?;
    source.set_read_timeout(Some(KEEP_ALIVE))?;
    let mut source = BufReader::new(source);
    expect_video(&mut source)?;
    if let Some(root) = std::env::var_os("XSIM_CONTROLS_TRIAL") {
        let screen = screen_packet(host, &lease.simulator.udid).map_err(io::Error::other)?;
        menu(lease).update(&screen);
        source
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(32)))?;
        return filtered(lease, viewer, source, std::path::Path::new(&root));
    }
    source.get_ref().set_read_timeout(Some(TICK))?;
    feed(lease, viewer, source, false)
}

fn filtered(
    lease: &Lease,
    viewer: &mut dyn Write,
    source: BufReader<std::os::unix::net::UnixStream>,
    root: &std::path::Path,
) -> io::Result<()> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(root.join(".venv/bin/python"))
        .arg(root.join("fallback.py"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| invalid("no filter input"))?;
    let mut output = child
        .stdout
        .take()
        .ok_or_else(|| invalid("no filter output"))?;
    std::thread::scope(|scope| {
        let pump = scope.spawn(move || feed(lease, &mut input, source, true));
        let result = io::copy(&mut output, viewer);
        drop(child.kill());
        drop(child.wait());
        result?;
        pump.join().map_err(|_| invalid("video reader stopped"))?
    })
}

fn feed(
    lease: &Lease,
    viewer: &mut dyn Write,
    mut source: BufReader<std::os::unix::net::UnixStream>,
    trial: bool,
) -> io::Result<()> {
    let mut last = None;
    viewer.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
    )?;
    let (mut packager, mut buffer) = (Packager::default(), Vec::new());
    let mut chunk = vec![0_u8; READ_CHUNK];
    let mut last_sent = Instant::now();
    while lease.active(Instant::now()) {
        if trial {
            let state = menu(lease).version();
            if last != Some(state) {
                let mut packet = Vec::new();
                push_packet(&mut packet, 4, &serde_json::to_vec(&menu(lease).draw())?)?;
                viewer.write_all(&packet)?;
                last = Some(state);
            }
        }
        match source.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(count) => buffer.extend_from_slice(chunk.get(..count).unwrap_or_default()),
            Err(e) if is_idle(&e) => {}
            Err(e) => return Err(e),
        }
        while let Some(unit) = take_frame(&mut buffer)? {
            let packets = packager.packets(&unit)?;
            if !packets.is_empty() {
                viewer.write_all(&packets)?;
                last_sent = Instant::now();
            }
        }
        if last_sent.elapsed() >= KEEP_ALIVE {
            let mut packet = Vec::new();
            push_packet(&mut packet, TAG_KEEP_ALIVE, &[])?;
            viewer.write_all(&packet)?;
            last_sent = Instant::now();
        }
        viewer.flush()?;
    }
    Ok(())
}

fn is_idle(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

#[derive(Deserialize)]
pub(super) struct Touch {
    #[serde(rename = "type")]
    pub(super) phase: Phase,
    pub(super) x: f64,
    pub(super) y: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Phase {
    Begin,
    Move,
    End,
}

#[derive(Deserialize)]
struct Key {
    #[serde(rename = "type")]
    phase: KeyPhase,
    usage: u16,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum KeyPhase {
    Down,
    Up,
}

/// What one packet of the viewer asks for.
#[derive(Debug, PartialEq)]
enum Action {
    Event(InputEvent),
    Post(&'static str, Vec<u8>),
}

/// Translate a packet. Unknown and malformed packets do nothing.
fn action(packet: &[u8]) -> Option<Action> {
    let (tag, body) = packet.split_first()?;
    match *tag {
        TAG_TOUCH => {
            let touch: Touch = serde_json::from_slice(body).ok()?;
            let (x_norm_bp, y_norm_bp) = (basis_points(touch.x)?, basis_points(touch.y)?);
            Some(Action::Event(match touch.phase {
                Phase::Begin => InputEvent::TouchDown {
                    x_norm_bp,
                    y_norm_bp,
                },
                Phase::Move => InputEvent::TouchMove {
                    x_norm_bp,
                    y_norm_bp,
                },
                Phase::End => InputEvent::TouchUp {
                    x_norm_bp,
                    y_norm_bp,
                },
            }))
        }
        TAG_KEY => {
            let key: Key = serde_json::from_slice(body).ok()?;
            Some(Action::Event(InputEvent::KeyPress {
                hid_usage: key.usage,
                pressed: key.phase == KeyPhase::Down,
            }))
        }
        TAG_BUTTON => button_action(&text_field(body, "button")?),
        TAG_ORIENTATION => {
            let name = text_field(body, "orientation")?.replace('_', "-");
            Some(Action::Post("/control/orientation", name.into_bytes()))
        }
        TAG_TEXT => {
            let text = text_field(body, "text").filter(|text| !text.is_empty())?;
            let body = json!({"type": "text", "text": text}).to_string();
            Some(Action::Post("/input", body.into_bytes()))
        }
        _ => None,
    }
}

fn button_action(name: &str) -> Option<Action> {
    let button = match name {
        "home" => return Some(Action::Event(InputEvent::HomeButton)),
        "app_switcher" => {
            let body = json!({"type": "gesture", "gesture": "app-switcher"}).to_string();
            return Some(Action::Post("/input", body.into_bytes()));
        }
        "toggle_keyboard" => return Some(Action::Post("/control/keyboard", b"toggle".to_vec())),
        "lock" => HardwareButton::Lock,
        "volume_up" => HardwareButton::VolumeUp,
        "volume_down" => HardwareButton::VolumeDown,
        _ => return None,
    };
    Some(Action::Event(InputEvent::HardwareButtonTap { button }))
}

fn text_field(body: &[u8], name: &str) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value.get(name)?.as_str().map(str::to_owned)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the ratio is checked to be 0..=1, so the result is 0..=10000"
)]
fn basis_points(ratio: f64) -> Option<u16> {
    (0.0..=1.0)
        .contains(&ratio)
        .then(|| (ratio * 10_000.0).round() as u16)
}

/// Fingers and keys that a viewer holds down. They are let go when it leaves.
#[derive(Debug, Default)]
struct Held {
    touch: Option<(u16, u16)>,
    keys: BTreeSet<u16>,
}

impl Held {
    fn note(&mut self, event: InputEvent) {
        match event {
            InputEvent::TouchDown {
                x_norm_bp,
                y_norm_bp,
            } => self.touch = Some((x_norm_bp, y_norm_bp)),
            InputEvent::TouchMove {
                x_norm_bp,
                y_norm_bp,
            } if self.touch.is_some() => self.touch = Some((x_norm_bp, y_norm_bp)),
            InputEvent::TouchUp { .. } => self.touch = None,
            InputEvent::KeyPress {
                hid_usage,
                pressed: true,
            } => {
                self.keys.insert(hid_usage);
            }
            InputEvent::KeyPress { hid_usage, .. } => {
                self.keys.remove(&hid_usage);
            }
            _ => {}
        }
    }

    fn release(self) -> Vec<InputEvent> {
        let touch = self
            .touch
            .map(|(x_norm_bp, y_norm_bp)| InputEvent::TouchUp {
                x_norm_bp,
                y_norm_bp,
            });
        let keys = self.keys.into_iter().map(|hid_usage| InputEvent::KeyPress {
            hid_usage,
            pressed: false,
        });
        touch.into_iter().chain(keys).collect()
    }
}

fn send(host: &dyn Simulators, udid: &str, action: &Action) -> Result<(), String> {
    match action {
        Action::Event(event) => {
            let packet = event.encode().map_err(|e| e.to_string())?;
            host.request(udid, "/input", Some(&packet)).map(drop)
        }
        Action::Post(path, body) => host.request(udid, path, Some(body)).map(drop),
    }
}

/// Size and orientation of the display, as the viewer expects them.
fn screen_packet(host: &dyn Simulators, udid: &str) -> Result<Vec<u8>, String> {
    let health = host.request(udid, "/health", None)?;
    let health: Value = serde_json::from_slice(&health).map_err(|e| e.to_string())?;
    let orientation = health.get("orientation").and_then(Value::as_str);
    let config = json!({
        "width": health.get("width"), "height": health.get("height"),
        "orientation": orientation.unwrap_or("portrait").replace('-', "_"),
    });
    let mut packet = vec![TAG_SCREEN];
    packet.extend_from_slice(config.to_string().as_bytes());
    Ok(packet)
}

/// Whether the request asks for a WebSocket, and with which key.
pub(super) fn websocket_key(request: &HttpRequest) -> Option<&str> {
    let upgrade = request.headers.get("upgrade")?;
    let key = request.headers.get("sec-websocket-key")?;
    upgrade
        .eq_ignore_ascii_case("websocket")
        .then_some(key.as_str())
}

/// Forward the viewer's input until it leaves or the lease ends.
pub(super) fn relay_input(
    host: &dyn Simulators,
    lease: &Lease,
    key: &str,
    reader: &mut dyn Read,
    writer: &mut dyn BidirStream,
) -> io::Result<()> {
    let udid = &lease.simulator.udid;
    let mut screen = screen_packet(host, udid).map_err(io::Error::other)?;
    let accept = compute_ws_accept(key);
    write!(
        writer,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )?;
    writer.set_read_timeout_opt(Some(TICK))?;
    write_ws_frame(writer, WsOpcode::Binary, &[TAG_INPUT_READY])?;
    write_ws_frame(writer, WsOpcode::Binary, &screen)?;
    let mut held = Held::default();
    let result = forward_input(host, lease, reader, writer, &mut screen, &mut held);
    for event in held.release() {
        drop(send(host, udid, &Action::Event(event)));
    }
    result
}

fn forward_input(
    host: &dyn Simulators,
    lease: &Lease,
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    screen: &mut Vec<u8>,
    held: &mut Held,
) -> io::Result<()> {
    let udid = &lease.simulator.udid;
    let mut checked = Instant::now();
    let mut finger = Finger::default();
    let trial = std::env::var_os("XSIM_CONTROLS_TRIAL").is_some();
    menu(lease).update(screen);
    let result = (|| {
        while lease.active(Instant::now()) {
            match read_ws_frame(reader, MAX_INPUT_BYTES) {
                Ok(WsFrame {
                    opcode: WsOpcode::Binary,
                    payload,
                    ..
                }) if lease.active(Instant::now()) => {
                    let packet = if trial {
                        let (packet, job) = {
                            let mut m = menu(lease);
                            let packet = finger.route(&mut m, &payload);
                            (packet, m.tools.pending.take())
                        };
                        if let Some((name, arg)) = job {
                            let _guard = lease.agent();
                            if lease.active(Instant::now()) {
                                let result = super::toolbox::perform(host, udid, name, &arg);
                                menu(lease).finish(name, result.is_ok());
                            }
                        }
                        packet
                    } else {
                        Some(payload)
                    };
                    if let Some(packet) = packet
                        && let Some(action) = action(&packet)
                    {
                        if let Action::Event(event) = action {
                            held.note(event);
                        }
                        // One refused event must not end the session: the simulator may be rebooting.
                        drop(send(host, udid, &action));
                    }
                }
                Ok(frame) if frame.opcode == WsOpcode::Close => break,
                Ok(frame) if frame.opcode == WsOpcode::Ping => {
                    write_ws_frame(writer, WsOpcode::Pong, &frame.payload)?;
                }
                Ok(_) => {}
                Err(e) if is_idle(&e) => {}
                Err(e) => return Err(e),
            }
            if checked.elapsed() >= TICK {
                checked = Instant::now();
                if let Ok(now) = screen_packet(host, udid)
                    && now != *screen
                {
                    write_ws_frame(writer, WsOpcode::Binary, &now)?;
                    *screen = now;
                    menu(lease).update(screen);
                }
            }
        }
        write_ws_frame(writer, WsOpcode::Close, &[])
    })();
    finger.cancel(&mut menu(lease));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|nal| {
                let length = u32::try_from(nal.len()).unwrap().to_be_bytes();
                [&length[..], nal].concat()
            })
            .collect()
    }

    const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xaa];
    const PPS: &[u8] = &[0x68, 0xce];
    const IDR: &[u8] = &[0x65, 1, 2];
    const DELTA: &[u8] = &[0x41, 3];

    #[test]
    fn a_viewer_starts_with_a_description_and_a_key_frame() {
        let mut packager = Packager::default();
        assert_eq!(packager.packets(&unit(&[DELTA])).unwrap(), Vec::<u8>::new());
        let first = packager.packets(&unit(&[SPS, PPS, IDR])).unwrap();
        let description = [
            1, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0, 5, 0x67, 0x42, 0xc0, 0x1f, 0xaa, 1, 0, 2, 0x68,
            0xce,
        ];
        let mut expected = vec![0, 0, 0, 19, TAG_DESCRIPTION];
        expected.extend_from_slice(&description);
        expected.extend_from_slice(&[0, 0, 0, 8, TAG_KEY_FRAME, 0, 0, 0, 3, 0x65, 1, 2]);
        assert_eq!(first, expected);
        let delta = packager.packets(&unit(&[DELTA])).unwrap();
        assert_eq!(delta, [0, 0, 0, 7, TAG_DELTA, 0, 0, 0, 2, 0x41, 3]);
        // Repeated parameter sets need no new description.
        let again = packager.packets(&unit(&[SPS, PPS, IDR])).unwrap();
        assert_eq!(again.get(4), Some(&TAG_KEY_FRAME));
    }

    #[test]
    fn new_parameters_wait_for_the_next_key_frame() {
        let mut packager = Packager::default();
        packager.packets(&unit(&[SPS, PPS, IDR])).unwrap();
        let rotated: &[u8] = &[0x67, 0x64, 0, 0x28, 1];
        let early = packager.packets(&unit(&[rotated, DELTA])).unwrap();
        assert_eq!(early, Vec::<u8>::new());
        let key = packager.packets(&unit(&[IDR])).unwrap();
        assert_eq!(key.get(4), Some(&TAG_DESCRIPTION));
    }

    #[test]
    fn broken_video_is_refused() {
        let mut packager = Packager::default();
        for bad in [&[0, 0, 0, 9, 1][..], &[0, 0, 0, 0], &[0, 0]] {
            assert!(packager.packets(bad).is_err(), "{bad:?}");
        }
        assert!(take_frame(&mut vec![0; FRAME_HEADER_LEN]).is_err());
        assert_eq!(take_frame(&mut vec![0; 3]).unwrap(), None);
        for head in [
            &b"HTTP/1.1 503 Busy\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\n",
            b"",
        ] {
            assert!(expect_video(&mut io::Cursor::new(head)).is_err());
        }
        let endless = vec![b'x'; MAX_HEAD_BYTES * 2];
        assert!(expect_video(&mut io::Cursor::new(endless)).is_err());
    }

    #[test]
    fn frames_are_cut_out_of_the_byte_stream_however_it_arrives() {
        let header = FrameHeader {
            codec: VideoCodec::AvccH264,
            width: 2,
            height: 2,
            seq: 1,
            payload_len: 3,
        };
        let mut bytes = header.encode().unwrap().to_vec();
        bytes.extend_from_slice(&[7, 8, 9]);
        let whole = [bytes.clone(), bytes.clone()].concat();
        let (mut buffer, mut found) = (Vec::new(), Vec::new());
        for byte in whole {
            buffer.push(byte);
            found.extend(take_frame(&mut buffer).unwrap());
        }
        assert_eq!(found, [[7, 8, 9], [7, 8, 9]]);
        assert_eq!(buffer, Vec::<u8>::new());
    }

    #[test]
    fn viewer_packets_become_input() {
        let packet = |tag: u8, body: &str| [&[tag], body.as_bytes()].concat();
        let touch = action(&packet(3, r#"{"type":"begin","x":0.5,"y":1}"#));
        let down = InputEvent::TouchDown {
            x_norm_bp: 5000,
            y_norm_bp: 10_000,
        };
        assert_eq!(touch, Some(Action::Event(down)));
        let home = action(&packet(4, r#"{"button":"home"}"#));
        assert_eq!(home, Some(Action::Event(InputEvent::HomeButton)));
        let turn = action(&packet(7, r#"{"orientation":"landscape_left"}"#));
        let expected = Action::Post("/control/orientation", b"landscape-left".to_vec());
        assert_eq!(turn, Some(expected));
        for (tag, body) in [
            (3, r#"{"type":"begin","x":1.5,"y":0}"#),
            (3, r#"{"type":"hover","x":0,"y":0}"#),
            (3, "nonsense"),
            (4, r#"{"button":"power"}"#),
            (6, r#"{"type":"down","usage":70000}"#),
            (8, r#"{"text":""}"#),
            (9, "{}"),
        ] {
            assert_eq!(action(&packet(tag, body)), None, "{tag} {body}");
        }
        assert_eq!(action(&[]), None);
    }

    #[test]
    fn a_leaving_viewer_lets_go_of_everything() {
        let mut held = Held::default();
        let at = |x_norm_bp| (x_norm_bp, 7);
        let (x_norm_bp, y_norm_bp) = at(1);
        held.note(InputEvent::TouchDown {
            x_norm_bp,
            y_norm_bp,
        });
        let (x_norm_bp, y_norm_bp) = at(2);
        held.note(InputEvent::TouchMove {
            x_norm_bp,
            y_norm_bp,
        });
        for (hid_usage, pressed) in [(4, true), (5, true), (4, false)] {
            held.note(InputEvent::KeyPress { hid_usage, pressed });
        }
        let expected = vec![
            InputEvent::TouchUp {
                x_norm_bp,
                y_norm_bp,
            },
            InputEvent::KeyPress {
                hid_usage: 5,
                pressed: false,
            },
        ];
        assert_eq!(held.release(), expected);
        assert_eq!(Held::default().release(), Vec::<InputEvent>::new());
    }
}
