#![forbid(unsafe_code)]
mod stream {
use std::io::{self, BufReader, Read,Write,BufRead,ErrorKind};
use std::time::{Duration,Instant};
use serde::Deserialize;
use xsim_serve::{FRAME_HEADER_LEN, FrameHeader,VideoCodec};
use super::controls::menu;
use super::lease::Lease;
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
    if rest.len() >= length { super::direct(header.seq); }
    let Some(payload) = rest.get(..length).map(<[u8]>::to_vec) else {
        return Ok(None);
    };
    buffer.drain(..FRAME_HEADER_LEN + length);
    Ok(Some(payload))
}

/// Skip the response head of the display server.
pub(crate) fn expect_video(reader: &mut impl BufRead) -> io::Result<()> {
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

pub(crate) fn feed(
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
                super::sent();viewer.write_all(&packets)?;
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

}
mod toolbox {
use serde_json::{Value, json};
use std::{fs, io::Write as _, os::unix::fs::OpenOptionsExt as _, time::SystemTime};

#[derive(Debug, Default)]
pub(super) struct Tools {
    pub page: &'static str,
    pub value: String,
    pub shift: bool,
    pub symbols: bool,
    pub notice: String,
    pub pending: Option<(&'static str, String)>,
    permission: &'static str,
}

impl Tools {
    pub fn editing(&self) -> bool {
        matches!(
            self.page,
            "url" | "launch" | "location" | "push" | "clipboard"
        )
    }
    pub fn buttons(&self) -> [&'static str; 9] {
        match self.page {
            "tools" => [
                "url", "launch", "capture", "light", "dark", "size", "shake", "location", "more",
            ],
            "size" => [
                "extra-small",
                "small",
                "medium",
                "large",
                "extra-large",
                "extra-extra-large",
                "accessibility-medium",
                "accessibility-large",
                "accessibility-extra-large",
            ],
            "more" => [
                "push",
                "permission",
                "biometric",
                "clipboard",
                "contrast",
                "relaunch",
                "reset-location",
                "terminate",
                "tools",
            ],
            "permission" => [
                "camera",
                "photos",
                "microphone",
                "location-access",
                "contacts",
                "calendar",
                "motion",
                "reminders",
                "siri",
            ],
            "decision" => [
                "grant", "revoke", "reset", "gap", "gap", "gap", "gap", "gap", "gap",
            ],
            "biometric" => [
                "face-match",
                "face-fail",
                "face-enroll",
                "face-remove",
                "touch-match",
                "touch-fail",
                "touch-enroll",
                "touch-remove",
                "more",
            ],
            "contrast" => [
                "enabled", "disabled", "more", "gap", "gap", "gap", "gap", "gap", "gap",
            ],
            "confirm" => [
                "terminate-now",
                "back",
                "gap",
                "gap",
                "gap",
                "gap",
                "gap",
                "gap",
                "gap",
            ],
            _ => [
                "landscape_left",
                "portrait",
                "landscape_right",
                "app_switcher",
                "home",
                "lock",
                "volume_down",
                "toggle_keyboard",
                "volume_up",
            ],
        }
    }
    pub fn rows(&self) -> [&'static str; 4] {
        if self.symbols {
            ["1234567890", "-/:;()$&@?", ".,#!'[]{}%", "_+~=*|<>^~"]
        } else if self.shift {
            ["1234567890", "QWERTYUIOP", "ASDFGHJKL:", "ZXCVBNM./-"]
        } else {
            ["1234567890", "qwertyuiop", "asdfghjkl:", "zxcvbnm./-"]
        }
    }
    pub fn drawing(&self) -> Value {
        json!({"page":self.page,"text":self.value,"notice":self.notice,"buttons":self.buttons(),
            "rows":self.rows(),"editing":self.editing(),"permission":self.permission,"symbols":self.symbols})
    }
    pub fn change(&mut self, page: &'static str) {
        self.page = page;
        self.value.clear();
        self.notice.clear();
        self.shift = false;
        self.symbols = false;
    }
    pub fn edit(&mut self, name: &str) {
        self.notice.clear();
        match name {
            "shift" => {
                self.shift = !self.shift;
                self.symbols = false;
            }
            "symbols" => self.symbols = !self.symbols,
            "delete" => {
                self.value.pop();
            }
            "clear" => self.value.clear(),
            "submit" if !self.value.trim().is_empty() => self.queue(self.page, self.value.clone()),
            "submit" => self.notice = "Enter a value first".into(),
            _ if self.value.len() < 1024 => {
                if let Some(ch) = name
                    .strip_prefix("key")
                    .and_then(|v| v.parse::<usize>().ok())
                    .and_then(|i| self.rows().get(i / 10)?.chars().nth(i % 10))
                {
                    self.value.push(ch);
                    self.shift = false;
                } else if name == "space" {
                    self.value.push(' ');
                }
            }
            _ => self.notice = "Input is full".into(),
        }
    }
    pub fn keyboard(&mut self, packet: &[u8]) {
        let Some((&tag, body)) = packet.split_first() else {
            return;
        };
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return;
        };
        if tag == 8 {
            if let Some(text) = v.get("text").and_then(Value::as_str) {
                for ch in text.chars().filter(|c| !c.is_control()) {
                    if self.value.len() + ch.len_utf8() <= 1024 {
                        self.value.push(ch);
                    }
                }
            }
            return;
        }
        let Some(key) = v.get("usage").and_then(Value::as_u64) else {
            return;
        };
        let down = v.get("type").and_then(Value::as_str) == Some("down");
        if matches!(key, 225 | 229) {
            self.shift = down;
            return;
        }
        if !down {
            return;
        }
        match key {
            40 => self.edit("submit"),
            41 => self.change("tools"),
            42 => self.edit("delete"),
            4..=56 if self.value.len() < 1024 => {
                let keys = if self.shift {
                    "ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()     _+{}| :\"~<>?"
                } else {
                    "abcdefghijklmnopqrstuvwxyz1234567890     -=[]\\ ;'`,./"
                };
                if let Some(c) = usize::try_from(key - 4)
                    .ok()
                    .and_then(|i| keys.chars().nth(i))
                {
                    self.value.push(c);
                }
            }
            _ => {}
        }
    }
    pub fn act(&mut self, name: &'static str) {
        match name {
            "back" => self.change(match self.page {
                "tools" => "",
                "decision" => "permission",
                "biometric" | "contrast" | "confirm" | "permission" | "clipboard" | "push" => {
                    "more"
                }
                _ => "tools",
            }),
            "tools" | "more" | "size" | "permission" | "biometric" | "contrast" | "launch"
            | "location" | "url" | "clipboard" | "push" => self.change(name),
            "terminate" => self.change("confirm"),
            _ if self.page == "permission" => {
                self.permission = if name == "location-access" {
                    "location"
                } else {
                    name
                };
                self.change("decision");
            }
            _ if self.page == "decision" => self.queue(name, self.permission.to_owned()),
            _ if self.editing() => self.edit(name),
            _ => self.queue(name, String::new()),
        }
    }
    fn queue(&mut self, name: &'static str, arg: String) {
        self.pending = Some((name, arg));
        self.notice = "Working…".into();
    }
}

}
mod native {
#[cfg(test)]
mod tests {
    #[test]
    fn only_empty_editor_chrome_can_be_cached() {
        let m = metadata_for_test();
        let mut form = json!({"turn":1,"opened":true,"tools":{"editing":true,"page":"url","text":"private","notice":"","rows":["abcdef"]}});
        assert!(key(&m, &form).is_none());
        let field = split_editor(&mut form).expect("expected input strip");
        assert_eq!(field["input"], "private");
        assert!(!form.to_string().contains("private"));
        let a = key(&m, &form).expect("empty keyboard");
        form["tools"]["rows"] = json!(["ABCDEF"]);
        assert!(Some(a) != key(&m, &form));
        form["tools"]["notice"] = json!("failure");
        assert!(key(&m, &form).is_none());
    }
    #[test]
    fn cache_is_bounded_and_never_reuses_private_input() {
        let mut cache = Cache::default();
        let m = metadata_for_test();
        let public = json!({"opened":true,"turn":0,"tools":{"page":"tools","text":"","notice":"","editing":false}});
        let private = json!({"opened":true,"turn":0,"tools":{"page":"url","text":"private","notice":"","editing":true}});
        assert!(key(&m, &private).is_none());
        let patch = Arc::new(Patch::new(0, 0, 1, vec![0, 0, 0, 255], false));
        cache.store(key(&m, &public), Arc::clone(&patch));
        assert!(cache.get(key(&m, &public)).is_some());
        for turn in 0..4 {
            for page in ["size", "more", "tools", "contrast"] {
                let mut other = public.clone();
                other["turn"] = json!(turn);
                other["tools"]["page"] = json!(page);
                cache.store(key(&m, &other), Arc::clone(&patch));
            }
        }
        assert!(cache.layers.len() <= 8);
        assert!(cache.get(None).is_none());
    }
    fn metadata_for_test() -> ShmSlotMeta {
        ShmSlotMeta {
            width: 1170,
            height: 2532,
            bytes_per_row: 4864,
            pixel_format: XSIM_FRAME_BGRA,
            shm_path: "test".into(),
            shm_gen: 1,
            seq: 1,
            offset: 64,
            payload_len: 12315648,
            received_at: Instant::now(),
        }
    }
    #[test]
    fn spans_keep_round_corners_and_mixed_alpha() {
        let mut pixels = vec![80; 4 * 4 * 4];
        let p = Patch::new(
            1,
            1,
            2,
            vec![
                0, 0, 0, 0, 100, 200, 150, 255, 120, 40, 80, 127, 0, 60, 200, 255,
            ],
            false,
        );
        p.paint(&mut pixels, 16);
        assert_eq!(&pixels[20..28], &[80, 80, 80, 80, 100, 200, 150, 255]);
        assert_eq!(&pixels[36..44], &[100, 60, 80, 80, 0, 60, 200, 255]);
    }
    use super::*;
    #[test]
    fn private_blend_keeps_padding_and_alpha() {
        let mut data = vec![20, 40, 50, 255, 7, 7, 7, 7, 10, 10, 10, 255, 6, 6, 6, 6];
        let patch = Patch::new(0, 0, 1, vec![100, 20, 200, 255, 255, 0, 0, 0], true);
        patch.paint(&mut data, 8);
        assert_eq!(
            data,
            [200, 20, 100, 255, 7, 7, 7, 7, 10, 10, 10, 255, 6, 6, 6, 6]
        );
    }
    #[test]
    fn broken_header_rejected() {
        assert!(metadata(Path::new("fake"), &[0; 64]).is_none());
    }
}

use super::{controls::menu, lease::Lease, stream::Packager};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use xsim_serve::{
    codec_ffi::CodecPreference,
    encode::H264StreamEncoder,
    frame_store::{ShmFrameReader, ShmSlotMeta},
    ingest::{
        XSIM_FRAME_BGRA, XSIM_FRAME_MAX_BYTES, XSIM_FRAME_MAX_DIMENSION, XSIM_FRAME_RGBA,
        XSIM_FRAME_SHM_MAGIC, XSIM_FRAME_SHM_VERSION,
    },
};

fn metadata(path: &Path, h: &[u8; 64]) -> Option<ShmSlotMeta> {
    let u = |i: usize| Some(u32::from_le_bytes(*h.get(i..)?.first_chunk()?));
    let l = |i: usize| Some(u64::from_le_bytes(*h.get(i..)?.first_chunk()?));
    let (seq, slot, width, height, row, format, bytes) =
        (l(24)?, u(32)?, u(36)?, u(40)?, u(44)?, u(48)?, l(52)?);
    if u(0)? != XSIM_FRAME_SHM_MAGIC
        || u(4)? != XSIM_FRAME_SHM_VERSION
        || u(8)? != 64
        || u(60)? != 0
        || seq == 0
        || slot >= u(12)?
        || u(12)? < 2
        || bytes > l(16)?
        || bytes > XSIM_FRAME_MAX_BYTES
        || !matches!(format, XSIM_FRAME_BGRA | XSIM_FRAME_RGBA)
        || width.min(height) == 0
        || width.max(height) > XSIM_FRAME_MAX_DIMENSION
        || row < width.checked_mul(4)?
        || bytes != u64::from(row) * u64::from(height)
    {
        return None;
    }
    Some(ShmSlotMeta {
        shm_path: path.to_owned(),
        shm_gen: 1,
        seq,
        width,
        height,
        bytes_per_row: row,
        pixel_format: format,
        payload_len: usize::try_from(bytes).ok()?,
        offset: 64u64.checked_add(l(16)?.checked_mul(u64::from(slot))?)?,
        received_at: Instant::now(),
    })
}
fn latest(file: &File, path: &Path) -> Option<ShmSlotMeta> {
    let mut h = [0; 64];
    file.read_exact_at(&mut h, 0).ok()?;
    let m = metadata(path, &h)?;
    (m.offset.checked_add(u64::try_from(m.payload_len).ok()?)? <= file.metadata().ok()?.len())
        .then_some(m)
}

use std::collections::VecDeque;
use std::sync::{Arc, mpsc};

struct Patch {
    x: usize,
    y: usize,
    width: usize,
    rgba: Vec<u8>,
    solid: Vec<std::ops::Range<usize>>,
}
impl Patch {
    fn new(x: usize, y: usize, width: usize, mut rgba: Vec<u8>, bgra: bool) -> Self {
        if bgra {
            for p in rgba.chunks_exact_mut(4) {
                p.swap(0, 2);
            }
        }
        let solid = rgba
            .chunks_exact(width * 4)
            .map(|row| {
                let is_opaque = |p: &[u8]| p.last() == Some(&255);
                let start = row.chunks_exact(4).take_while(|p| !is_opaque(p)).count();
                let end = start
                    + row
                        .chunks_exact(4)
                        .skip(start)
                        .take_while(|p| is_opaque(p))
                        .count();
                start * 4..end * 4
            })
            .collect();
        Self {
            x,
            y,
            width,
            rgba,
            solid,
        }
    }
    fn edge(dst: &mut [u8], src: &[u8]) {
        for (p, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            if let ([r, g, b, _], [sr, sg, sb, a]) = (p, s) {
                if *a == 0 {
                    continue;
                }
                let mix = |dst: u8, src: u8| {
                    let n = u16::from(src) * u16::from(*a) + u16::from(dst) * u16::from(255 - *a);
                    u8::try_from((n + 127) / 255).unwrap_or_default()
                };
                *r = mix(*r, *sr);
                *g = mix(*g, *sg);
                *b = mix(*b, *sb);
            }
        }
    }
    fn paint(&self, dst: &mut [u8], stride: usize) {
        let begin = self.x * 4;
        let bytes = self.width * 4;
        for ((row, src), solid) in dst
            .chunks_exact_mut(stride)
            .skip(self.y)
            .zip(self.rgba.chunks_exact(bytes))
            .zip(&self.solid)
        {
            let Some(region) = row.get_mut(begin..begin + bytes) else {
                continue;
            };
            let (left, rest) = region.split_at_mut(solid.start);
            let (mid, right) = rest.split_at_mut(solid.len());
            let (sl, sr) = src.split_at(solid.start);
            let (sm, se) = sr.split_at(solid.len());
            Self::edge(left, sl);
            mid.copy_from_slice(sm);
            Self::edge(right, se);
        }
    }
}

// Only static pages can be reused. An editor's text and permission target never enter this cache.
#[derive(PartialEq, Eq, Clone)]
struct Key {
    w: u32,
    h: u32,
    format: u32,
    turn: u64,
    page: String,
}
fn split_editor(draw: &mut Value) -> Option<Value> {
    let turn = draw.get("turn")?.as_u64()?;
    let tools = draw.get_mut("tools")?;
    if !tools.get("editing")?.as_bool()? || !tools.get("notice")?.as_str()?.is_empty() {
        return None;
    }
    let text = tools.get_mut("text")?;
    if text.as_str()?.is_empty() {
        return None;
    }
    let input = std::mem::replace(text, json!(""));
    Some(json!({"turn":turn,"input":input}))
}
fn key(m: &ShmSlotMeta, draw: &Value) -> Option<Key> {
    let tools = draw.get("tools")?;
    let page = tools.get("page")?.as_str()?;
    if !draw.get("opened")?.as_bool()?
        || !tools.get("text")?.as_str()?.is_empty()
        || !tools.get("notice")?.as_str()?.is_empty()
    {
        return None;
    }
    let id = if tools.get("editing")?.as_bool()? {
        if !matches!(page, "url" | "launch" | "location" | "clipboard" | "push") {
            return None;
        }
        format!(
            "{page}-{}-{}",
            tools.get("rows")?,
            tools
                .get("symbols")
                .and_then(Value::as_bool)
                .unwrap_or_default()
        )
    } else if matches!(
        page,
        "" | "tools" | "more" | "size" | "biometric" | "contrast" | "permission" | "confirm"
    ) {
        page.to_owned()
    } else {
        return None;
    };
    Some(Key {
        w: m.width,
        h: m.height,
        format: m.pixel_format,
        turn: draw.get("turn")?.as_u64()?,
        page: id,
    })
}
#[derive(Default)]
struct Cache {
    layers: VecDeque<(Key, Arc<Patch>)>,
}
impl Cache {
    fn store(&mut self, k: Option<Key>, p: Arc<Patch>) {
        if let Some(k) = k {
            self.layers.retain(|(old, _)| *old != k);
            self.layers.push_front((k, p));
            let mut bytes = 0;
            self.layers.truncate(8);
            self.layers.retain(|(_, v)| {
                bytes += v.rgba.len();
                bytes <= 40 * 1024 * 1024
            });
        }
    }
    fn get(&self, k: Option<Key>) -> Option<Arc<Patch>> {
        let k = k?;
        self.layers
            .iter()
            .find(|(other, _)| *other == k)
            .map(|(_, p)| Arc::clone(p))
    }
    fn layer(
        &mut self,
        painter: &mut Painter,
        m: &ShmSlotMeta,
        draw: Value,
    ) -> io::Result<Arc<Patch>> {
        let k = key(m, &draw);
        if let Some(p) = self.get(k.clone()) {
            return Ok(p);
        }
        let p = Arc::new(painter.patch(m, draw)?);
        self.store(k, Arc::clone(&p));
        Ok(p)
    }
}

// Prepare common artwork independently of the video thread. The worker sees no user input.
fn warm(root: &Path, m: ShmSlotMeta, turn: u64) -> mpsc::Receiver<(Key, Arc<Patch>)> {
    let (tx, rx) = mpsc::channel();
    let root = root.to_owned();
    let _worker = std::thread::spawn(move || {
        let Ok(mut painter) = Painter::new(&root) else {
            return;
        };
        for name in ["", "tools", "more", "url"] {
            let mut t = super::toolbox::Tools::default();
            t.change(name);
            let draw = json!({"opened":true,"turn":turn,"tools":t.drawing()});
            let Some(k) = key(&m, &draw) else { break };
            let Ok(layer) = painter.patch(&m, draw) else {
                break;
            };
            if tx.send((k, Arc::new(layer))).is_err() {
                break;
            }
        }
    });
    rx
}
struct Painter(Child);
impl Drop for Painter {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}
impl Painter {
    fn new(root: &Path) -> io::Result<Self> {
        Command::new(root.join(".venv/bin/python"))
            .arg(root.join("fast_paint.py"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map(Self)
    }
    fn patch(&mut self, m: &ShmSlotMeta, draw: Value) -> io::Result<Patch> {
        let err = || io::Error::other("invalid control layer");
        let w = m.width;
        let h = m.height;
        writeln!(
            self.0.stdin.as_mut().ok_or_else(err)?,
            "{}",
            json!([w, h, draw])
        )?;
        let out = self.0.stdout.as_mut().ok_or_else(err)?;
        let mut word = || -> io::Result<u32> {
            let mut bytes = [0; 4];
            out.read_exact(&mut bytes)?;
            Ok(u32::from_be_bytes(bytes))
        };
        let (x, y, size, rows) = (word()?, word()?, word()?, word()?);
        if size == 0
            || rows == 0
            || rows > 4096
            || size > 4096
            || x.checked_add(size).is_none_or(|n| n > w)
            || y.checked_add(rows).is_none_or(|n| n > h)
        {
            return Err(err());
        }
        let to_usize = |n| usize::try_from(n).map_err(io::Error::other);
        let mut rgba = vec![0; to_usize(size * rows * 4)?];
        out.read_exact(&mut rgba)?;
        Ok(Patch::new(
            to_usize(x)?,
            to_usize(y)?,
            to_usize(size)?,
            rgba,
            m.pixel_format == XSIM_FRAME_BGRA,
        ))
    }
}

pub(super) fn stream(
    path: &Path,
    root: &Path,
    lease: &Lease,
    viewer: &mut dyn Write,
) -> io::Result<bool> {
    let Ok(file) = File::open(path) else {
        return Ok(false);
    };
    let Some(first) = latest(&file, path) else {
        return Ok(false);
    };
    let mut cache = Cache::default();
    let turn = menu(lease)
        .draw()
        .get("turn")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let warm_layers = warm(root, first, turn);
    let generation = file.metadata()?.ino();
    let mut painter = Painter::new(root)?;
    let mut reader = ShmFrameReader::new();
    let mut encoder = H264StreamEncoder::with_preference_and_fps(CodecPreference::Auto, 60);
    let mut packager = Packager::default();
    let hide=std::env::var_os("TEST_HIDE").is_some();let mut patch = None;
    let mut field = None;
    let mut sent = None;
    let mut last = Instant::now();
    let mut checked = last;
    let mut deadline = last;
    let mut tries = 0;
    while lease.active(Instant::now()) {
        if checked.elapsed() >= Duration::from_millis(500) {
            if path.metadata()?.ino() != generation {
                return Ok(sent.is_some());
            }
            checked = Instant::now();
        }
        if last.elapsed() >= Duration::from_secs(5) {
            if sent.is_none() {
                return Ok(false);
            }
            viewer.write_all(&[0, 0, 0, 1, 0])?;
            viewer.flush()?;
            last = Instant::now();
        }
        if let Some((_, version)) = sent {
            super::controls::wait_for_redraw(
                lease,
                version,
                deadline.saturating_duration_since(Instant::now()),
            );
        }
        for (key, layer) in warm_layers.try_iter() {
            cache.store(Some(key), layer);
        }
        let now = Instant::now();
        deadline = now
            + if last.elapsed() < Duration::from_millis(250) {
                Duration::from_millis(2)
            } else {
                Duration::from_millis(6)
            };
        let Some(m) = latest(&file, path) else {
            continue;
        };
        let version = menu(lease).version();
        if sent == Some((m.seq, version)) {
            continue;
        }
        if sent.is_none_or(|(_, v)| v != version) || patch.is_none() {
            let mut draw = menu(lease).draw();
            let text = split_editor(&mut draw);
            patch = Some(cache.layer(&mut painter, &m, draw)?);
            field = text.map(|t| painter.patch(&m, t)).transpose()?;
        }
        if menu(lease).version() != version {
            continue;
        }
        let Some(m) = latest(&file, path) else {
            continue;
        };
        let stride = usize::try_from(m.bytes_per_row).map_err(io::Error::other)?;
        let Some(view) = reader.painted_slot(&m, |dst| {
            if let Some(layer) = &patch {
                if !hide {layer.paint(dst, stride);}
            }
            if let Some(strip) = &field {
                strip.paint(dst, stride);
            }
        }) else {
            continue;
        };
        let Ok(unit) = encoder.encode_frame_with_idr_view(view, tries > 0) else {
            return Ok(sent.is_some());
        };
        let packet = packager.packets(&unit)?;
        if packet.is_empty() {
            tries += 1;
            if tries > 5 {
                return Ok(sent.is_some());
            }
            continue;
        }
        tries = 0;
        if !lease.active(Instant::now()) {
            break;
        }
        if sent.is_none() {
            viewer.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        }
        if sent.is_none() {eprintln!("backend {:?}", encoder.active_backend());}
        super::mark("native",m.seq); viewer.write_all(&packet)?;
        viewer.flush()?;
        sent = Some((m.seq, version));
        last = Instant::now();
        deadline = now + Duration::from_micros(16_667);
    }
    Ok(true)
}
}
#[path="src/crates/xsim-cli/src/gateway/controls.rs"] mod controls;
// Release-mode probe using the gateway's actual input, video and packet code on a synthetic display.
use std::{io::{self,Write},sync::{Mutex,atomic::{AtomicBool,Ordering},mpsc},time::{Instant,Duration},path::Path,thread};
mod lease{
    use super::*;
    #[derive(Default)]
    pub struct Lease{pub menu:Mutex<controls::Menu>,pub stop:AtomicBool}
    impl Lease {pub fn active(&self,_:Instant)->bool{!self.stop.load(Ordering::Relaxed)}}
}
use std::io::BufRead;
use std::{os::unix::{net::UnixStream,fs::FileExt},io::BufReader,fs::File,sync::atomic::AtomicU64};
static START:std::sync::OnceLock<Instant>=std::sync::OnceLock::new();
static SEQ:AtomicU64=AtomicU64::new(0);
static DIRECT:AtomicU64=AtomicU64::new(0);
fn us()->u64 { START.get_or_init(Instant::now).elapsed().as_micros() as u64 }
fn mark(k:&str,seq:u64){eprintln!("{k} {seq} {}",us());}
fn direct(seq:u64){ SEQ.store(seq,Ordering::Relaxed);DIRECT.store(us(),Ordering::Relaxed); }
fn sent(){let t=us(); let seq=SEQ.load(Ordering::Relaxed);eprintln!("direct {seq} {}\nrelay {seq} {t}",DIRECT.load(Ordering::Relaxed));}
fn relay(socket:&Path,lease:&lease::Lease,out:&mut dyn Write)->io::Result<()>{
    let mut s=UnixStream::connect(socket)?;
    s.write_all(b"GET /stream.xsf0?codec=h264&fps=60 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    s.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut r=BufReader::new(s);
    stream::expect_video(&mut r)?;
    if std::env::args().nth(1).as_deref()==Some("direct"){
        use std::io::Read;
        out.write_all(b"HTTP/1.1 200 OK\r\n\r\n")?;
        let mut buf=vec![0u8;64*1024];
        while lease.active(Instant::now()) {
            match r.read(&mut buf){
                Ok(0)=>break,
                Ok(n)=>{out.write_all(&buf[..n])?;out.flush()?;},
                Err(e) if matches!(e.kind(),io::ErrorKind::TimedOut|io::ErrorKind::WouldBlock)=>{},
                Err(e)=>return Err(e),
            }
        }
        return Ok(());
    }
    stream::feed(lease,out,r,false)
}
fn observe(path:&Path,socket:&Path,lease:&lease::Lease,secs:u64)->io::Result<()>{
    let file=File::open(path)?;
    thread::scope(|s|->io::Result<()>{
        let a=s.spawn(||relay(socket,lease,&mut io::sink()));
        let b=s.spawn(||native::stream(path,Path::new("."),lease,&mut io::sink()));
        let start=Instant::now();
        let mut prev=0;
        let run=(||->io::Result<()>{
            while start.elapsed()<Duration::from_secs(secs) && !a.is_finished() && !b.is_finished(){
                let mut raw=[0u8;8];
                file.read_exact_at(&mut raw,24)?;
                let seq=u64::from_le_bytes(raw);
                if seq!=prev {mark("publish",seq);prev=seq;}
                thread::sleep(Duration::from_micros(400));
            }
            Ok(())
        })();
        lease.stop.store(true,Ordering::Relaxed);
        a.join().map_err(|_|io::Error::other("relay"))??;
        if !b.join().map_err(|_|io::Error::other("native"))??{return Err(io::Error::other("native encoder inactive"));}
        run
    })
}
fn main()->io::Result<()> {
    let lease=lease::Lease::default();
    let mut finger=controls::Finger::default();
    let mut screen=vec![130];
    screen.extend(br#"{"width":1170,"height":2532,"orientation":"portrait"}"#);
    controls::menu(&lease).update(&screen);
    let mut args=std::env::args().skip(1);
    let mode=args.next().ok_or(io::ErrorKind::InvalidInput)?;
    let dir=std::path::PathBuf::from(args.next().ok_or(io::ErrorKind::InvalidInput)?);
    let path=dir.join("frames.shm");let socket=dir.join("serve.sock");
    if mode=="observe"{return observe(&path,&socket,&lease,45)}
    let scratch=std::env::temp_dir();
    if !dir.starts_with(scratch)|| !dir.join("is-fixture").is_file(){return Err(io::Error::other("fixture only"));}
    let file=std::fs::OpenOptions::new().write(true).open(&path)?;
    let mut display=UnixStream::connect(dir.join("display.sock"))?;
    let mut seq=0u64;
    let mut publish=||->io::Result<()>{
        seq+=1;
        let slot=((seq-1)%2) as u32;
        let mut update=Vec::from(seq.to_le_bytes());
        update.extend(slot.to_le_bytes());
        let mut msg=Vec::new();
        for n in [0x46535358u32,2,48,2|(slot<<8)]{msg.extend(n.to_le_bytes());}
        msg.extend(seq.to_le_bytes());
        for n in [1170u32,2532,4864,0x42475241]{msg.extend(n.to_le_bytes());}
        msg.extend((4864u64*2532).to_le_bytes());
        mark("publish",seq);
        file.write_all_at(&update,24)?;
        display.write_all(&msg)
    };
    publish()?;
    thread::scope(|s|->io::Result<()>{
        let task=s.spawn(||->io::Result<()>{
            let mut out=io::stdout().lock();
            if mode=="relay"||mode=="direct" {return relay(&socket,&lease,&mut out)}
            if !native::stream(&path,Path::new("."),&lease,&mut out)? {return Err(io::Error::other("encoder inactive"));}
            Ok(())
        });
        let r=(||->io::Result<()>{
            for msg in io::stdin().lock().split(b'\n'){
                let data=msg?;
                if mode=="icon" && finger.route(&mut controls::menu(&lease),&data).is_none(){return Err(io::Error::other("tap intercepted"))}
                let touch:stream::Touch=serde_json::from_slice(data.get(1..).ok_or(io::ErrorKind::InvalidInput)?)?;
                if touch.phase==stream::Phase::End{publish()?;}
            }
            Ok(())
        })();
        lease.stop.store(true,Ordering::Relaxed);
        task.join().map_err(|_|io::Error::other("probe"))??;
        r
    })
}
