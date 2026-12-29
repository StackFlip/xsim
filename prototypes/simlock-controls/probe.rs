#![forbid(unsafe_code)]
mod stream { use serde::Deserialize; use std::io::{self,ErrorKind};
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
#[path="src/crates/xsim-cli/src/gateway/controls.rs"] mod controls;
#[path="src/crates/xsim-cli/src/gateway/native.rs"] mod native;
// Release-mode probe using the gateway's actual input, video and packet code on a synthetic display.
use std::{io::{self,Write},sync::{Mutex,atomic::{AtomicBool,Ordering},mpsc},time::{Instant,Duration},path::Path,thread};
mod lease{
    use super::*;
    #[derive(Default)]
    pub struct Lease{pub menu:Mutex<controls::Menu>,pub stop:AtomicBool}
    impl Lease {pub fn active(&self,_:Instant)->bool{!self.stop.load(Ordering::Relaxed)}}
}
struct Output(mpsc::Sender<Instant>);
impl Write for Output {
    fn write(&mut self,b:&[u8])->io::Result<usize>{
        if !b.starts_with(b"HTTP/") && b.len()>5 {self.0.send(Instant::now()).map_err(io::Error::other)?;}
        Ok(b.len())
    }
    fn flush(&mut self)->io::Result<()>{Ok(())}
}
fn main()->io::Result<()> {
    let lease=lease::Lease::default();
    let mut finger=controls::Finger::default();
    let mut screen=vec![130];
    screen.extend(br#"{"width":1170,"height":2532,"orientation":"portrait"}"#);
    controls::menu(&lease).update(&screen);
    let (tx,rx)=mpsc::channel();
    let mut out=Output(tx);
    let result=thread::scope(|s|->io::Result<()>{
        let task=s.spawn(||native::stream(Path::new("moving.ring"),Path::new("."),&lease,&mut out));
        let wait=||rx.recv_timeout(Duration::from_secs(6)).map_err(io::Error::other);
        let run=(||->io::Result<()>{
            wait()?;
            let mut samples=std::collections::BTreeMap::new();
            use std::os::unix::fs::FileExt;
            let file=std::fs::OpenOptions::new().write(true).open("moving.ring")?;
            let mut tap=|x:f64,y:f64|->io::Result<f64>{
                let started=Instant::now();
                for phase in ["begin","end"]{
                    let mut data=vec![3];
                    data.extend(serde_json::json!({"type":phase,"x":x/360.,"y":y/779.08}).to_string().bytes());
                    assert!(finger.route(&mut controls::menu(&lease),&data).is_none());
                }
                Ok(wait()?.duration_since(started).as_secs_f64()*1000.)
            };
            for i in 0..44u32 {
                thread::sleep(Duration::from_millis(31+u64::from(i*17%37)));
                let mut update=Vec::from(u64::from(i+2).to_le_bytes());
                update.extend(((i+1)%3).to_le_bytes());
                let started=Instant::now();
                file.write_all_at(&update,24)?;
                let elapsed=wait()?.duration_since(started).as_secs_f64()*1000.;
                if i>=4 {samples.entry("app frame").or_insert_with(Vec::new).push(elapsed);}
            }
            for i in 0..44 {
                for (name,x,y) in [("open",254.,23.),("tools",247.,256.),("back",247.,256.),("close",302.,256.)]{
                    thread::sleep(Duration::from_millis(34+(i*13)%29));
                    let elapsed=tap(x,y)?;
                    if i>=4 {samples.entry(name).or_insert_with(Vec::new).push(elapsed);}
                }
            }
            tap(254.,23.)?;tap(247.,256.)?;tap(84.,322.)?;
            for i in 0..44{
                thread::sleep(Duration::from_millis(47));
                let elapsed=tap(50.,407.)?;
                if i>=4 {samples.entry("keyboard").or_insert_with(Vec::new).push(elapsed);}
            }
            for (name,mut values) in samples{
                values.sort_by(f64::total_cmp);
                println!("{name}: n={} median={:.2}ms p95={:.2}ms",values.len(),values[20],values[37]);
            }
            Ok(())
        })();
        lease.stop.store(true,Ordering::Relaxed);
        if !task.join().map_err(|_|io::Error::other("stream thread"))??{return Err(io::Error::other("encoder inactive"))}
        run
    });
    result
}
