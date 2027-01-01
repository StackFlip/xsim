#![forbid(unsafe_code)]
//! Persistent guest accessibility connections and foreground snapshot composition.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::frame_store::FrameStore;

/// One deadline covers SpringBoard, the foreground process and all web views.
const CAPTURE_TIMEOUT: Duration = Duration::from_millis(2500);
/// A guest answers with this error while it loads its accessibility bundles.
const ACCESSIBILITY_STARTING: &str = "accessibility_starting";
const SNAPSHOT_TIMED_OUT: &str = "guest snapshot timed out";
/// A guest whose main thread could not take the request in time.
const MAIN_THREAD_ERRORS: [&str; 2] = ["main_thread_timeout", "main_thread_busy"];
/// How long a snapshot waits for a busy guest. Longer than the grace period
/// after which a guest that is starting accessibility answers regardless.
const GUEST_BUSY_TIMEOUT: Duration = Duration::from_secs(100);
const ACCESSIBILITY_START_POLL: Duration = Duration::from_millis(100);
/// How long a client should wait for one snapshot, including the first after boot.
pub const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(120);
/// Cold guests connect before loading Foundation. Allow time for the initial
/// hello even when paging in the runtime takes longer than a snapshot.
const HELLO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MESSAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CLIENTS: usize = 256;
const TEXT_FIELD_TRAIT: u64 = 1 << 18;
/// An app icon on the Home Screen, which also carries the static text trait.
const LAUNCH_ICON_TRAIT: u64 = 1 << 22;
const STATUS_BAR_BOTTOM_PT: f64 = 60.0;

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    SpringBoard,
    App,
    WebContent,
}

#[derive(Debug, Deserialize)]
struct Hello {
    op: String,
    pid: u32,
    process: String,
    bundle_id: Option<String>,
    kind: Kind,
}

#[derive(Debug, Deserialize)]
struct Reply {
    op: String,
    req_id: u64,
    pid: u32,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    screen_w: f64,
    #[serde(default)]
    screen_h: f64,
    #[serde(default)]
    scale: f64,
    #[serde(default)]
    native_scale: f64,
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    cover_sheet: bool,
    #[serde(default)]
    front_pid: u32,
    #[serde(default)]
    front_bundle: Option<String>,
    #[serde(default)]
    modal_pid: u32,
    #[serde(default)]
    webviews: Vec<WebView>,
    #[serde(default)]
    nodes: Vec<Node>,
}

#[derive(Debug, Deserialize)]
struct WebView {
    web_pid: u32,
    #[serde(flatten)]
    rect: Rect,
}

#[derive(Debug, Deserialize)]
struct Node {
    #[serde(default)]
    role: String,
    label: Option<String>,
    value: Option<String>,
    identifier: Option<String>,
    hint: Option<String>,
    enabled: bool,
    #[serde(default)]
    traits: u64,
    /// Part of an alert or action sheet.
    #[serde(default)]
    alert: bool,
    #[serde(flatten)]
    rect: Rect,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let w = (self.x + self.w).min(other.x + other.w) - x;
        let h = (self.y + self.h).min(other.y + other.h) - y;
        (w > 0.0 && h > 0.0).then_some(Self { x, y, w, h })
    }
}

#[derive(Debug, Default)]
struct Inbox {
    closed: bool,
    pending: BTreeMap<u64, Option<Reply>>,
}

#[derive(Debug)]
struct Client {
    stream: UnixStream,
    hello: OnceLock<Hello>,
    inbox: Mutex<Inbox>,
    ready: Condvar,
}

fn read_line_bytes(reader: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let n = reader
        .take(MAX_MESSAGE_BYTES)
        .read_until(b'\n', &mut line)
        .ok()?;
    if n == 0 || line.last() != Some(&b'\n') {
        return None;
    }
    Some(line)
}

impl Client {
    fn pending(stream: UnixStream) -> std::io::Result<Self> {
        stream.set_read_timeout(Some(HELLO_TIMEOUT))?;
        Ok(Self {
            stream,
            hello: OnceLock::new(),
            inbox: Mutex::default(),
            ready: Condvar::new(),
        })
    }

    fn read_loop(&self) {
        let mut reader = BufReader::new(&self.stream);
        let Some(hello_bytes) = read_line_bytes(&mut reader) else {
            return;
        };
        let Ok(hello) = serde_json::from_slice::<Hello>(&hello_bytes) else {
            return;
        };
        if hello.op != "hello" || hello.pid == 0 {
            return;
        }
        let pid = hello.pid;
        if self.stream.set_read_timeout(None).is_err() || self.hello.set(hello).is_err() {
            return;
        }
        while let Some(line) = read_line_bytes(&mut reader) {
            let Ok(reply) = serde_json::from_slice::<Reply>(&line) else {
                continue;
            };
            if reply.op != "snapshot_reply" || reply.pid != pid {
                continue;
            }
            let mut inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(slot) = inbox.pending.get_mut(&reply.req_id) {
                *slot = Some(reply);
                self.ready.notify_all();
            }
        }
    }

    fn close(&self) {
        drop(self.stream.shutdown(Shutdown::Both));
        self.inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.ready.notify_all();
    }

    /// Ask for a snapshot without waiting. The reader drops the unclaimed reply.
    fn prime(&self, req_id: u64) {
        let msg = json!({"op":"snapshot","req_id":req_id,"candidate_pids":[]});
        let inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
        if inbox.closed {
            return;
        }
        let mut stream = &self.stream;
        let sent = stream
            .set_write_timeout(Some(ACCESSIBILITY_START_POLL))
            .and_then(|()| stream.write_all(format!("{msg}\n").as_bytes()));
        drop((sent, inbox));
    }

    fn request(&self, req_id: u64, candidates: &[u32], deadline: Instant) -> Result<Reply, String> {
        let msg = json!({"op":"snapshot","req_id":req_id,"candidate_pids":candidates});
        let mut inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if inbox.closed || remaining.is_zero() {
            return Err("guest disconnected or capture deadline elapsed".to_owned());
        }
        // Serialize complete NDJSON writes. The reader can deliver concurrent
        // responses in any order and late replies have no pending slot.
        let mut stream = &self.stream;
        stream
            .set_write_timeout(Some(remaining))
            .and_then(|()| stream.write_all(format!("{msg}\n").as_bytes()))
            .map_err(|e| format!("write snapshot request: {e}"))?;
        inbox.pending.insert(req_id, None);
        let (mut inbox, _) = self
            .ready
            .wait_timeout_while(
                inbox,
                deadline.saturating_duration_since(Instant::now()),
                |state| !state.closed && state.pending.get(&req_id).is_some_and(Option::is_none),
            )
            .unwrap_or_else(PoisonError::into_inner);
        let reply = inbox.pending.remove(&req_id).flatten().ok_or_else(|| {
            if inbox.closed {
                "guest disconnected during snapshot".to_owned()
            } else {
                SNAPSHOT_TIMED_OUT.to_owned()
            }
        })?;
        if let Some(err) = reply.error {
            return Err(err);
        }
        Ok(reply)
    }
}

/// Registry of guest clients in connection order.
#[derive(Debug, Default)]
pub struct A11yHub {
    clients: Mutex<Vec<Arc<Client>>>,
    sequence: AtomicU64,
}

impl A11yHub {
    pub(crate) fn run_accept_loop(
        self: &Arc<Self>,
        listener: &UnixListener,
        shutdown: &AtomicBool,
    ) {
        while !shutdown.load(Ordering::Acquire) {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let Ok(pending) = Client::pending(stream) else {
                continue;
            };
            let client = Arc::new(pending);
            {
                let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
                if clients.len() >= MAX_CLIENTS {
                    continue;
                }
                clients.push(Arc::clone(&client));
            }
            let hub = Arc::clone(self);
            let worker = Arc::clone(&client);
            if thread::Builder::new()
                .spawn(move || {
                    worker.read_loop();
                    hub.remove(&worker);
                })
                .is_err()
            {
                self.remove(&client);
            }
        }
        let clients =
            std::mem::take(&mut *self.clients.lock().unwrap_or_else(PoisonError::into_inner));
        for client in clients {
            client.close();
        }
    }

    fn remove(&self, client: &Arc<Client>) {
        client.close();
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|other| !Arc::ptr_eq(other, client));
    }

    /// Number of active guests with a validated hello.
    #[must_use]
    pub fn client_count(&self) -> usize {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|c| c.hello.get().is_some())
            .count()
    }

    /// Compose the visible guest tree without holding the registry during I/O.
    ///
    /// # Errors
    /// Returns an error when no foreground tree or usable display dimensions are available.
    pub fn capture_snapshot(
        &self,
        frame_store: &FrameStore,
        device_udid: &str,
    ) -> Result<Value, String> {
        let start = Instant::now();
        let clients = self
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let guests: Vec<Guest<'_>> = clients
            .iter()
            .rev()
            .filter_map(|c| Some((c.hello.get()?, c.as_ref())))
            .collect();
        // Accessibility starts in the guest with the first snapshot.
        let mut primed = false;
        retry_while_busy(GUEST_BUSY_TIMEOUT, || {
            let capture = Capture {
                guests: guests.clone(),
                deadline: Instant::now() + CAPTURE_TIMEOUT,
                sequence: &self.sequence,
            };
            let result = capture.compose(frame_store, device_udid, start);
            if !primed && result.as_ref().is_err_and(|e| e == ACCESSIBILITY_STARTING) {
                primed = true;
                capture.prime_other_guests();
            }
            result
        })
    }
}

/// Repeat `attempt` while the guest says it is too busy to answer: it is loading
/// its accessibility bundles, or its main thread is occupied, as it often is right
/// after Home appears on a slow host. A guest that has said so can also miss a
/// deadline; one that only stays silent is not retried.
fn retry_while_busy<T>(
    budget: Duration,
    attempt: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    retry_with_clock(budget, attempt, Instant::now, thread::sleep)
}

fn retry_with_clock<T>(
    budget: Duration,
    mut attempt: impl FnMut() -> Result<T, String>,
    now: impl Fn() -> Instant,
    sleep: impl Fn(Duration),
) -> Result<T, String> {
    let give_up = now() + budget;
    let mut busy = false;
    loop {
        match attempt() {
            Err(err)
                if now() < give_up
                    && (err == ACCESSIBILITY_STARTING
                        || MAIN_THREAD_ERRORS.contains(&err.as_str())
                        || (busy && err == SNAPSHOT_TIMED_OUT)) =>
            {
                busy = true;
                sleep(ACCESSIBILITY_START_POLL);
            }
            result => return result,
        }
    }
}

type Guest<'a> = (&'a Hello, &'a Client);
struct Capture<'a> {
    guests: Vec<Guest<'a>>,
    deadline: Instant,
    sequence: &'a AtomicU64,
}

impl<'a> Capture<'a> {
    fn compose(
        &self,
        frame_store: &FrameStore,
        device_udid: &str,
        start: Instant,
    ) -> Result<Value, String> {
        let (hello, reply) = self.foreground()?;
        let (width, height, scale) = dimensions(frame_store, &reply)?;
        let mut nodes = Vec::with_capacity(reply.nodes.len());
        let mut emit = |node: &Node, rect: Rect| {
            let rect = remap_letterbox(rect, &reply, width, height, scale);
            if rect.w > 0.0 && rect.h > 0.0 {
                nodes.push(node.to_json(nodes.len() + 1, scale, rect));
            }
        };
        for node in &reply.nodes {
            emit(node, node.rect);
        }
        if self.visit_web_nodes(&reply.webviews, emit) {
            return Err(ACCESSIBILITY_STARTING.to_owned());
        }
        let mut snapshot = json!({
            "schema":"xsim-a11y-snapshot-v1", "source":"live_a11y", "device_udid":device_udid,
            "screen_width_px":width, "screen_height_px":height, "scale":scale,
            "capture_ms":start.elapsed().as_millis(),
            "pid":hello.pid, "bundle_id":hello.bundle_id, "process":hello.process,
            "locked":reply.locked, "cover_sheet":reply.cover_sheet,
        });
        // Move the array into the object without serializing its strings twice.
        snapshot
            .as_object_mut()
            .ok_or("invalid snapshot object")?
            .insert("nodes".to_owned(), Value::Array(nodes));
        Ok(snapshot)
    }

    fn next_id(&self) -> u64 {
        self.sequence
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
    }

    fn query(&self, guest: Guest<'a>, candidates: &[u32]) -> Result<Reply, String> {
        guest.1.request(self.next_id(), candidates, self.deadline)
    }

    /// SpringBoard answers first. Asking the apps and web views now lets every
    /// process load its accessibility bundles at the same time.
    fn prime_other_guests(&self) {
        for (hello, client) in &self.guests {
            if hello.kind != Kind::SpringBoard {
                client.prime(self.next_id());
            }
        }
    }

    fn foreground(&self) -> Result<(&'a Hello, Reply), String> {
        let latest_app = self
            .guests
            .iter()
            .copied()
            .find(|(h, _)| h.kind == Kind::App);
        let Some(board) = self
            .guests
            .iter()
            .copied()
            .find(|(h, _)| h.kind == Kind::SpringBoard)
        else {
            let app = latest_app.ok_or("no connected SpringBoard or app accessibility client")?;
            return Ok((app.0, self.query(app, &[])?));
        };
        let candidates = self
            .guests
            .iter()
            .filter(|(h, _)| h.kind == Kind::App)
            .map(|(h, _)| h.pid)
            .collect::<Vec<_>>();
        let mut home = self.query(board, &candidates)?;
        if home.locked || home.cover_sheet {
            return Ok((board.0, home));
        }
        let by_pid = |pid| self.guests.iter().copied().find(|(h, _)| h.pid == pid);
        // SpringBoard draws permission requests and other system alerts above the app.
        if drop_behind_alert(&mut home.nodes) {
            let app = by_pid(home.front_pid).unwrap_or(board);
            return Ok((app.0, home));
        }
        if let Some(modal) = by_pid(home.modal_pid) {
            if modal.0.pid == board.0.pid {
                return Ok((board.0, home));
            }
            return Ok((modal.0, self.query(modal, &[])?));
        }
        if home.front_pid == 0 || home.front_pid == board.0.pid {
            return Ok((board.0, home));
        }
        let app = by_pid(home.front_pid).or_else(|| {
            let bundle = home.front_bundle.as_deref()?;
            self.guests
                .iter()
                .copied()
                .find(|(h, _)| h.kind == Kind::App && h.bundle_id.as_deref() == Some(bundle))
        });
        let Some(app) = app else {
            return Ok((board.0, home));
        };
        let mut reply = self.query(app, &[])?;
        if drop_behind_alert(&mut reply.nodes) {
            reply.webviews.clear();
        }
        home.nodes.retain(|n| {
            n.is_status_bar()
                && !reply
                    .nodes
                    .iter()
                    .any(|other| n.rect.intersection(other.rect).is_some())
        });
        reply.nodes.append(&mut home.nodes);
        Ok((app.0, reply))
    }

    /// Returns whether a web process is still starting accessibility.
    fn visit_web_nodes(&self, views: &[WebView], mut emit: impl FnMut(&Node, Rect)) -> bool {
        let mut starting = false;
        // Guests are newest first. Preserve that order for fallback views
        // and use only the newest connection for a given PID.
        let mut seen = std::collections::BTreeSet::new();
        let web = self
            .guests
            .iter()
            .copied()
            .filter(|(h, _)| h.kind == Kind::WebContent && seen.insert(h.pid))
            .collect::<Vec<_>>();
        let mut replies = BTreeMap::new();
        for view in views {
            let exact = seen.contains(&view.web_pid);
            for &guest in &web {
                let pid = guest.0.pid;
                if exact && pid != view.web_pid {
                    continue;
                }
                // Remember failures too, only for this snapshot's shared deadline.
                let nodes = replies.entry(pid).or_insert_with(|| {
                    let reply = self.query(guest, &[]);
                    starting |= reply.as_ref().is_err_and(|e| e == ACCESSIBILITY_STARTING);
                    reply.map_or_else(|_| Vec::new(), |reply| reply.nodes)
                });
                for (node, rect) in nodes
                    .iter()
                    .filter_map(|node| node.rect.intersection(view.rect).map(|rect| (node, rect)))
                {
                    emit(node, rect);
                }
            }
        }
        starting
    }
}

/// Leave out what an alert keeps out of reach, and tell whether there is an alert.
///
/// Guests list their windows and views from back to front.
fn drop_behind_alert(nodes: &mut Vec<Node>) -> bool {
    let Some(first) = nodes.iter().position(|node| node.alert) else {
        return false;
    };
    nodes.drain(..first);
    true
}

fn remap_letterbox(
    rect: Rect,
    reply: &Reply,
    width_px: u32,
    height_px: u32,
    phys_scale: f64,
) -> Rect {
    if reply.screen_w <= 0.0 || reply.screen_h <= 0.0 || phys_scale <= 0.0 {
        return rect;
    }
    let phys_w = f64::from(width_px) / phys_scale;
    let phys_h = f64::from(height_px) / phys_scale;
    if reply.screen_w >= phys_w - 2.0 && reply.screen_h >= phys_h - 2.0 {
        return rect;
    }
    let zoom = (phys_w / reply.screen_w).min(phys_h / reply.screen_h);
    let ox = (phys_w - reply.screen_w * zoom) * 0.5;
    let oy = (phys_h - reply.screen_h * zoom) * 0.5;
    Rect {
        x: ox + rect.x * zoom,
        y: oy + rect.y * zoom,
        w: rect.w * zoom,
        h: rect.h * zoom,
    }
}

/// How many pixels of a frame, which has `width` of them, one point takes.
///
/// A mini draws three pixels per point, and its panel shows 2.88. Its frames have the drawn ones.
fn frame_scale(reply: &Reply, width: u32) -> f64 {
    if reply.scale > 0.0
        && (reply.native_scale <= 0.0 || pixels(reply.screen_w, reply.scale) == width)
    {
        reply.scale
    } else if reply.native_scale > 0.0 {
        reply.native_scale
    } else {
        3.0
    }
}

fn dimensions(store: &FrameStore, reply: &Reply) -> Result<(u32, u32, f64), String> {
    let frame = store.health(false);
    let scale = frame_scale(reply, frame.width);
    if frame.width > 0 && frame.height > 0 {
        return Ok((frame.width, frame.height, scale));
    }
    let width = pixels(reply.screen_w, scale);
    let height = pixels(reply.screen_h, scale);
    if width == 0 || height == 0 {
        return Err("missing guest screen dimensions".to_owned());
    }
    Ok((width, height, scale))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "round points to the unsigned pixel grid, saturating at its edges"
)]
fn pixels(points: f64, scale: f64) -> u32 {
    (points * scale).round() as u32
}

impl Node {
    fn is_status_bar(&self) -> bool {
        self.role.eq_ignore_ascii_case("statusbar")
            || self.role == "status_bar"
            || (self.rect.y >= 0.0 && self.rect.y + self.rect.h <= STATUS_BAR_BOTTOM_PT)
    }

    fn to_json(&self, index: usize, scale: f64, rect: Rect) -> Value {
        let role = if self.traits & TEXT_FIELD_TRAIT != 0 {
            "textfield"
        } else if self.traits & LAUNCH_ICON_TRAIT != 0 {
            "icon"
        } else if matches!(self.role.as_str(), "" | "unknown" | "element") {
            match self.traits & 3 {
                1 | 3 => "button",
                2 => "link",
                _ => "element",
            }
        } else {
            &self.role
        };
        let interactive = self.traits & (TEXT_FIELD_TRAIT | 3) != 0
            || matches!(
                role,
                "button"
                    | "icon"
                    | "link"
                    | "textfield"
                    | "securetextfield"
                    | "searchfield"
                    | "search-field"
                    | "adjustable"
                    | "switch"
                    | "toggle"
                    | "slider"
                    | "stepper"
                    | "cell"
                    | "tab"
                    | "menuitem"
            );
        let Rect { x, y, w, h } = rect;
        json!({
            "alert":self.alert,
            "ref_id":format!("@e{index}"), "role":role, "label":self.label.as_deref().unwrap_or(""),
            "value":self.value, "identifier":self.identifier, "hint":self.hint,
            "enabled":self.enabled, "interactive":interactive, "trait_bits":self.traits,
            "bounds_pt":{"x":x,"y":y,"width":w,"height":h},
            "bounds_px":{"x":pixels(x,scale),"y":pixels(y,scale),
                "width":pixels(w,scale),"height":pixels(h,scale)}
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_reply(screen_w: f64, screen_h: f64, scale: f64, native_scale: f64) -> Reply {
        Reply {
            op: "snapshot_reply".to_owned(),
            req_id: 1,
            pid: 1,
            error: None,
            screen_w,
            screen_h,
            scale,
            native_scale,
            locked: false,
            cover_sheet: false,
            front_pid: 0,
            front_bundle: None,
            modal_pid: 0,
            webviews: Vec::new(),
            nodes: Vec::new(),
        }
    }

    #[test]
    fn a_mini_is_measured_in_the_pixels_it_draws() {
        let same = |scale: f64, expected: f64| (scale - expected).abs() < f64::EPSILON;
        let mini = sample_reply(375.0, 812.0, 3.0, 2.88);
        assert!(same(frame_scale(&mini, 1125), 3.0));
        assert!(same(frame_scale(&mini, 1080), 2.88));
        // An app made for a smaller screen: its points are fewer, the screen is the same.
        let small_app = sample_reply(320.0, 568.0, 2.0, 3.0);
        assert!(same(frame_scale(&small_app, 1170), 3.0));
        assert!(same(
            frame_scale(&sample_reply(390.0, 844.0, 3.0, 0.0), 1170),
            3.0
        ));
        assert!(same(
            frame_scale(&sample_reply(390.0, 844.0, 0.0, 0.0), 1170),
            3.0
        ));
    }

    #[test]
    fn start_budget_covers_a_slow_guest_and_fits_the_client_wait() -> std::io::Result<()> {
        // SpringBoard limited to two CPUs needed 31 s to load its accessibility bundles.
        let slow_guest = Duration::from_secs(31);
        // Translated arm64 programs needed 40 s and more than 50 s, on six CPUs without a GPU.
        let translated_guest = Duration::from_secs(50);
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../adapters/display/a11y_host_sim.c"
        ))?;
        let grace = source
            .split("AccessibilityGraceMs = ")
            .nth(1)
            .and_then(|rest| rest.split(',').next())
            .and_then(|ms| ms.trim().parse().ok())
            .map(Duration::from_millis);
        assert!(grace.is_some_and(|grace| grace > slow_guest && grace < GUEST_BUSY_TIMEOUT));
        assert!(GUEST_BUSY_TIMEOUT >= 2 * translated_guest);
        assert!(SNAPSHOT_TIMEOUT > GUEST_BUSY_TIMEOUT + CAPTURE_TIMEOUT);
        Ok(())
    }

    #[test]
    fn home_screen_icons_and_search_fields_are_controls() {
        let described = |role: &str, traits| {
            let rect = Rect {
                x: 26.0,
                y: 261.0,
                w: 68.0,
                h: 90.0,
            };
            let node = Node {
                role: role.to_owned(),
                label: Some("Maps".to_owned()),
                value: None,
                identifier: None,
                hint: None,
                enabled: true,
                traits,
                alert: false,
                rect,
            };
            let json = node.to_json(1, 3.0, rect);
            (json["role"].clone(), json["interactive"].clone())
        };
        let static_text = 1 << 9;
        let control = |role: &str| (json!(role), json!(true));
        assert_eq!(
            described("static-text", static_text | (1 << 22)),
            control("icon")
        );
        assert_eq!(described("search-field", 1 << 10), control("search-field"));
        assert_eq!(described("adjustable", 1 << 12), control("adjustable"));
        assert_eq!(
            described("static-text", static_text),
            (json!("static-text"), json!(false))
        );
    }

    #[test]
    fn cold_start_can_outlast_a_snapshot() -> std::io::Result<()> {
        let (mut guest, stream) = UnixStream::pair()?;
        let client = Client::pending(stream)?;
        let timeout = client.stream.read_timeout()?;
        assert_eq!(timeout, Some(HELLO_TIMEOUT));
        assert!(timeout.is_some_and(|limit| limit > CAPTURE_TIMEOUT));
        writeln!(
            guest,
            "{}",
            json!({
                "op":"hello", "pid":63, "process":"SpringBoard", "kind":"springboard"
            })
        )?;
        guest.shutdown(Shutdown::Write)?;
        client.read_loop();
        assert_eq!(client.hello.get().map(|hello| hello.pid), Some(63));
        assert_eq!(client.stream.read_timeout()?, None);
        Ok(())
    }

    fn retry_guest(
        budget: Duration,
        attempt: impl FnMut() -> Result<u8, String>,
    ) -> Result<u8, String> {
        let clock = std::cell::Cell::new(Instant::now());
        retry_with_clock(
            budget,
            attempt,
            || clock.get(),
            |delay| {
                assert_eq!(delay, Duration::from_millis(100));
                clock.set(clock.get() + delay);
            },
        )
    }

    #[test]
    fn a_busy_guest_is_retried_within_the_budget_only() {
        let starting = || Err::<u8, _>(ACCESSIBILITY_STARTING.to_owned());
        let mut calls = 0;
        let ready = retry_guest(Duration::from_secs(5), || {
            calls += 1;
            if calls < 3 { starting() } else { Ok(7) }
        });
        assert_eq!((ready, calls), (Ok(7), 3));

        // A main thread that is briefly busy answers a later attempt, also in a
        // guest whose accessibility was on from launch and never reports starting.
        for busy in ["main_thread_timeout", "main_thread_busy"] {
            calls = 0;
            let late = retry_guest(Duration::from_secs(5), || {
                calls += 1;
                match calls {
                    1 => Err(busy.to_owned()),
                    // A guest that has said it is busy can also miss a deadline.
                    2 => Err(SNAPSHOT_TIMED_OUT.to_owned()),
                    _ => Ok(9),
                }
            });
            assert_eq!((late, calls), (Ok(9), 3), "{busy}");
        }

        // A guest that never said it was busy is simply not answering.
        calls = 0;
        let silent = retry_guest(Duration::from_secs(5), || {
            calls += 1;
            Err::<u8, _>(SNAPSHOT_TIMED_OUT.to_owned())
        });
        assert_eq!((silent, calls), (Err(SNAPSHOT_TIMED_OUT.to_owned()), 1));

        // Other failures are reported at once.
        calls = 0;
        let failed = retry_guest(Duration::from_secs(5), || {
            calls += 1;
            Err::<u8, _>("snapshot_encoding_failed".to_owned())
        });
        assert_eq!(
            (failed, calls),
            (Err("snapshot_encoding_failed".to_owned()), 1)
        );

        // A guest that stays busy ends the wait with its own error.
        for busy in [ACCESSIBILITY_STARTING, "main_thread_timeout"] {
            calls = 0;
            let stuck = retry_guest(Duration::from_millis(250), || {
                calls += 1;
                Err::<u8, _>(busy.to_owned())
            });
            assert_eq!(stuck, Err(busy.to_owned()));
            assert_eq!(calls, 4);
        }

        calls = 0;
        let none = retry_guest(Duration::ZERO, || {
            calls += 1;
            starting()
        });
        assert_eq!((none, calls), (Err(ACCESSIBILITY_STARTING.to_owned()), 1));
    }

    #[test]
    fn remap_letterbox_preserves_native_and_scales_centered_compat_app() {
        let btn = Rect {
            x: 60.0,
            y: 120.0,
            w: 200.0,
            h: 44.0,
        };
        let native = sample_reply(390.0, 844.0, 3.0, 3.0);
        let unchanged = remap_letterbox(btn, &native, 1170, 2532, 3.0);
        assert!((unchanged.x - 60.0).abs() < 1e-6);
        assert!((unchanged.y - 120.0).abs() < 1e-6);

        let compat = sample_reply(320.0, 480.0, 2.0, 3.0);
        let mapped = remap_letterbox(btn, &compat, 1170, 2532, 3.0);
        let zoom = 390.0 / 320.0;
        let expected_y = (844.0 - 480.0 * zoom) * 0.5 + 120.0 * zoom;
        assert!((mapped.x - 60.0 * zoom).abs() < 1e-6);
        assert!((mapped.y - expected_y).abs() < 1e-6);
        assert!((mapped.w - 200.0 * zoom).abs() < 1e-6);
        assert!((mapped.h - 44.0 * zoom).abs() < 1e-6);
    }
}
