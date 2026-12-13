//! Indigo HID input forwarder translating [`InputEvent`] into validated `XSIM_INPUT` packets.

use std::io::{ErrorKind, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{HardwareButton, InputEvent, MAX_FINGER_INDEX};

/// Magic word identifying `48`-byte little-endian Indigo input packets.
pub const XSIM_INPUT_MAGIC: u32 = 0x494d_5358;
/// Protocol version for `XSIM_INPUT` packets.
pub const XSIM_INPUT_VERSION: u32 = 1;
/// Encoded byte length of an Indigo wire packet (`input_protocol.h`).
pub const XSIM_INPUT_SIZE: usize = 48;

const XSIM_INPUT_TOUCH: u32 = 1;
const XSIM_INPUT_KEYBOARD: u32 = 2;
const XSIM_INPUT_BUTTON: u32 = 3;
const XSIM_INPUT_DOWN: u32 = 1;
const XSIM_INPUT_UP: u32 = 2;
const XSIM_INPUT_MOVE: u32 = 3;
/// Delay between a hardware button tap's down and up packets.
const BUTTON_TAP_HOLD: Duration = Duration::from_millis(80);

#[derive(Debug)]
struct ForwarderState {
    client: Option<UnixStream>,
    next_seq: u64,
    touching: [bool; 2],
    last_x: [f64; 2],
    last_y: [f64; 2],
    buttons_down: [bool; 5],
    /// Bumped on every button state change so stale delayed releases can be discarded.
    button_gen: [u64; 5],
    keys_down: [bool; 256],
}

impl Default for ForwarderState {
    fn default() -> Self {
        Self {
            client: None,
            next_seq: 1,
            touching: [false; 2],
            last_x: [0.0; 2],
            last_y: [0.0; 2],
            buttons_down: [false; 5],
            button_gen: [0; 5],
            keys_down: [false; 256],
        }
    }
}

/// One scheduled hardware button release.
#[derive(Debug, Clone, Copy)]
struct PendingRelease {
    due: Instant,
    button: HardwareButton,
    generation: u64,
}

/// Delayed-release schedule shared with the worker thread.
#[derive(Debug, Default)]
struct ReleaseQueue {
    pending: Vec<PendingRelease>,
    stop: bool,
}

type SharedReleaseQueue = Arc<(Mutex<ReleaseQueue>, Condvar)>;

/// Thread-safe forwarder enforcing `indigo-input-bridge` monotonic state machine invariants.
#[derive(Debug)]
pub struct InputForwarder {
    state: Arc<Mutex<ForwarderState>>,
    connected: Arc<AtomicBool>,
    releases: SharedReleaseQueue,
    release_worker: Option<JoinHandle<()>>,
}

impl Default for InputForwarder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for InputForwarder {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.releases;
            let mut queue = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.stop = true;
            cv.notify_all();
        }
        if let Some(handle) = self.release_worker.take() {
            handle.join().ok();
        }
    }
}

impl InputForwarder {
    /// Create a new [`InputForwarder`] with no connected Indigo bridge client.
    ///
    /// Spawns the single delayed-button-release worker thread (stopped on drop).
    #[must_use]
    pub fn new() -> Self {
        let state = Arc::new(Mutex::new(ForwarderState::default()));
        let connected = Arc::new(AtomicBool::new(false));
        let releases: SharedReleaseQueue =
            Arc::new((Mutex::new(ReleaseQueue::default()), Condvar::new()));
        let release_worker = {
            let (state_c, connected_c, releases_c) = (
                Arc::clone(&state),
                Arc::clone(&connected),
                Arc::clone(&releases),
            );
            thread::Builder::new()
                .name("xsim-input-release".to_owned())
                .spawn(move || run_release_worker(&releases_c, &state_c, &connected_c))
                .ok()
        };
        Self {
            state,
            connected,
            releases,
            release_worker,
        }
    }

    /// Accept connections on `input.sock` until `shutdown` is signaled.
    pub fn run_accept_loop(&self, listener: &UnixListener, shutdown: &AtomicBool) {
        while !shutdown.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    if stream.set_nonblocking(false).is_err()
                        || stream
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .is_err()
                    {
                        continue;
                    }
                    let mut guard = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *guard = ForwarderState {
                        client: Some(stream),
                        ..ForwarderState::default()
                    };
                    self.connected.store(true, Ordering::Release);
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
    }

    /// Return `true` when an `indigo-input-bridge` client is currently connected.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Press and immediately release `hid_usage` in a single atomic socket write.
    ///
    /// Avoids host/container scheduling gaps between key-down and key-up that can trigger
    /// guest hardware-keyboard auto-repeat while typing text strings.
    ///
    /// # Errors
    /// Returns an error when no client is connected or socket write fails.
    pub fn forward_key_tap(&self, hid_usage: u16) -> Result<u64, String> {
        self.with_connected_state(|guard| {
            let mut pkts = Vec::with_capacity(2);
            plan_key_event(guard, hid_usage, true, &mut pkts);
            plan_key_event(guard, hid_usage, false, &mut pkts);
            write_packet_batch(guard, &pkts)?;
            Ok(u64::try_from(pkts.len()).unwrap_or(0))
        })
    }

    /// Normalize and forward an [`InputEvent`] to the connected `indigo-input-bridge`.
    /// Returns the number of 48-byte packets transmitted.
    ///
    /// Timed multi-step sequences (`ScrollDelta`, `HomeButton`, `HardwareButtonTap`) release the
    /// forwarder mutex between delayed packets while assigning sequence numbers at write time so
    /// concurrent touch/key events never block or reorder sequence numbers.
    ///
    /// # Errors
    /// Returns an error when no client is connected, normalized coords are invalid, or socket write fails.
    pub fn forward_event(&self, ev: InputEvent) -> Result<u64, String> {
        match ev {
            InputEvent::HomeButton => self.forward_button_tap(HardwareButton::Home),
            InputEvent::HardwareButtonTap { button } => self.forward_button_tap(button),
            InputEvent::ScrollDelta {
                x_norm_bp,
                y_norm_bp,
                delta_quarter_lines,
            } => self.forward_scroll_delta(x_norm_bp, y_norm_bp, delta_quarter_lines),
            other => self.with_connected_state(|guard| {
                let packets = plan_immediate_packets(guard, other)?;
                let count = u64::try_from(packets.len()).unwrap_or(0);
                write_packet_batch(guard, &packets)?;
                Ok(count)
            }),
        }
    }

    fn with_connected_state<T>(
        &self,
        op: impl FnOnce(&mut ForwarderState) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.client.is_none() {
            self.connected.store(false, Ordering::Release);
            return Err("no connected indigo-input-bridge client".to_owned());
        }
        let res = op(&mut guard);
        if guard.client.is_none() {
            self.connected.store(false, Ordering::Release);
        }
        res
    }

    /// Send button-down now and schedule the matching up [`BUTTON_TAP_HOLD`] later without blocking.
    ///
    /// Returns the immediately written packets plus one scheduled release. A newer event on the
    /// same button bumps its generation, which cancels the stale scheduled release.
    fn forward_button_tap(&self, button: HardwareButton) -> Result<u64, String> {
        let slot = button.slot_index();
        let (down_count, generation) = self.with_connected_state(|guard| {
            let mut pkts = Vec::with_capacity(2);
            if guard.buttons_down.get(slot).copied() == Some(true) {
                plan_button_state(guard, button, false, &mut pkts);
            }
            plan_button_state(guard, button, true, &mut pkts);
            write_packet_batch(guard, &pkts)?;
            let generation = guard.button_gen.get(slot).copied().unwrap_or(0);
            Ok((u64::try_from(pkts.len()).unwrap_or(0), generation))
        })?;
        if self.release_worker.is_none() {
            // Worker thread unavailable: fall back to a truthful inline release.
            thread::sleep(BUTTON_TAP_HOLD);
            release_if_current(&self.state, &self.connected, button, generation);
        } else {
            self.schedule_release(button, generation);
        }
        Ok(down_count.saturating_add(1))
    }

    fn schedule_release(&self, button: HardwareButton, generation: u64) {
        let (lock, cv) = &*self.releases;
        let mut queue = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.pending.push(PendingRelease {
            due: Instant::now() + BUTTON_TAP_HOLD,
            button,
            generation,
        });
        cv.notify_all();
    }

    fn forward_scroll_delta(
        &self,
        x_norm_bp: u16,
        y_norm_bp: u16,
        delta_quarter_lines: i8,
    ) -> Result<u64, String> {
        let (raw_x, raw_y) = norm_bp_pair(x_norm_bp, y_norm_bp)?;
        if delta_quarter_lines == 0 {
            return self.with_connected_state(|_| Ok(0));
        }
        let x = raw_x.clamp(0.05, 0.95);
        let start_y = raw_y.clamp(0.15, 0.85);
        let dy = (f64::from(delta_quarter_lines) * 0.025).clamp(-0.35, 0.35);
        let end_y = (start_y + dy).clamp(0.05, 0.95);
        let mut sent = self.scroll_press(x, start_y)?;
        for step in 1_u8..=4 {
            thread::sleep(Duration::from_millis(10));
            let frac = f64::from(step) / 5.0;
            let cur_y = start_y + (end_y - start_y) * frac;
            if !self.scroll_move_if_touching(x, cur_y)? {
                return Ok(sent);
            }
            sent = sent.saturating_add(1);
        }
        thread::sleep(Duration::from_millis(10));
        if self.scroll_release_if_touching(x, end_y)? {
            sent = sent.saturating_add(1);
        }
        Ok(sent)
    }

    fn scroll_press(&self, x: f64, y: f64) -> Result<u64, String> {
        self.with_connected_state(|guard| {
            let mut pkts = Vec::with_capacity(2);
            if guard.touching.first().copied() == Some(true) {
                let lx = guard.last_x.first().copied().unwrap_or(0.5);
                let ly = guard.last_y.first().copied().unwrap_or(0.5);
                let seq = next_seq(guard);
                pkts.push(encode_indigo_packet(
                    XSIM_INPUT_TOUCH,
                    seq,
                    lx,
                    ly,
                    0,
                    XSIM_INPUT_UP,
                ));
                set_touch_slot(guard, 0, false, lx, ly);
            }
            let seq = next_seq(guard);
            pkts.push(encode_indigo_packet(
                XSIM_INPUT_TOUCH,
                seq,
                x,
                y,
                0,
                XSIM_INPUT_DOWN,
            ));
            set_touch_slot(guard, 0, true, x, y);
            write_packet_batch(guard, &pkts)?;
            Ok(u64::try_from(pkts.len()).unwrap_or(0))
        })
    }

    fn scroll_move_if_touching(&self, x: f64, y: f64) -> Result<bool, String> {
        self.with_connected_state(|guard| {
            if guard.touching.first().copied() != Some(true) {
                return Ok(false);
            }
            let seq = next_seq(guard);
            let pkt = encode_indigo_packet(XSIM_INPUT_TOUCH, seq, x, y, 0, XSIM_INPUT_MOVE);
            set_touch_slot(guard, 0, true, x, y);
            write_packet(guard, &pkt)?;
            Ok(true)
        })
    }

    fn scroll_release_if_touching(&self, x: f64, y: f64) -> Result<bool, String> {
        self.with_connected_state(|guard| {
            if guard.touching.first().copied() != Some(true) {
                return Ok(false);
            }
            let seq = next_seq(guard);
            let pkt = encode_indigo_packet(XSIM_INPUT_TOUCH, seq, x, y, 0, XSIM_INPUT_UP);
            set_touch_slot(guard, 0, false, x, y);
            write_packet(guard, &pkt)?;
            Ok(true)
        })
    }
}

fn write_packet_batch(
    state: &mut ForwarderState,
    packets: &[[u8; XSIM_INPUT_SIZE]],
) -> Result<(), String> {
    if packets.is_empty() {
        return Ok(());
    }
    if let [pkt] = packets {
        return write_bytes(state, pkt);
    }
    let mut buf = Vec::with_capacity(packets.len().saturating_mul(XSIM_INPUT_SIZE));
    for pkt in packets {
        buf.extend_from_slice(pkt);
    }
    write_bytes(state, &buf)
}

#[derive(Clone, Copy)]
enum TouchPhase {
    Down,
    Move,
    Up,
}

fn plan_immediate_packets(
    state: &mut ForwarderState,
    ev: InputEvent,
) -> Result<Vec<[u8; XSIM_INPUT_SIZE]>, String> {
    let mut out = Vec::with_capacity(2);
    match ev {
        InputEvent::TouchDown {
            x_norm_bp,
            y_norm_bp,
        } => plan_touch_finger(state, TouchPhase::Down, 0, x_norm_bp, y_norm_bp, &mut out)?,
        InputEvent::TouchMove {
            x_norm_bp,
            y_norm_bp,
        } => plan_touch_finger(state, TouchPhase::Move, 0, x_norm_bp, y_norm_bp, &mut out)?,
        InputEvent::TouchUp {
            x_norm_bp,
            y_norm_bp,
        } => plan_touch_finger(state, TouchPhase::Up, 0, x_norm_bp, y_norm_bp, &mut out)?,
        InputEvent::FingerTouchDown {
            finger,
            x_norm_bp,
            y_norm_bp,
        } => plan_touch_finger(
            state,
            TouchPhase::Down,
            finger,
            x_norm_bp,
            y_norm_bp,
            &mut out,
        )?,
        InputEvent::FingerTouchMove {
            finger,
            x_norm_bp,
            y_norm_bp,
        } => plan_touch_finger(
            state,
            TouchPhase::Move,
            finger,
            x_norm_bp,
            y_norm_bp,
            &mut out,
        )?,
        InputEvent::FingerTouchUp {
            finger,
            x_norm_bp,
            y_norm_bp,
        } => plan_touch_finger(
            state,
            TouchPhase::Up,
            finger,
            x_norm_bp,
            y_norm_bp,
            &mut out,
        )?,
        InputEvent::HardwareButton { button, pressed } => {
            plan_button_state(state, button, pressed, &mut out);
        }
        InputEvent::KeyPress { hid_usage, pressed } => {
            plan_key_event(state, hid_usage, pressed, &mut out);
        }
        InputEvent::HomeButton
        | InputEvent::HardwareButtonTap { .. }
        | InputEvent::ScrollDelta { .. } => {}
    }
    Ok(out)
}

fn plan_touch_finger(
    state: &mut ForwarderState,
    phase: TouchPhase,
    finger: u8,
    x_norm_bp: u16,
    y_norm_bp: u16,
    out: &mut Vec<[u8; XSIM_INPUT_SIZE]>,
) -> Result<(), String> {
    if finger > MAX_FINGER_INDEX {
        return Err(format!("finger index {finger} exceeds {MAX_FINGER_INDEX}"));
    }
    let idx = usize::from(finger);
    let (x, y) = norm_bp_pair(x_norm_bp, y_norm_bp)?;
    let currently_touching = state.touching.get(idx).copied().unwrap_or(false);
    match phase {
        TouchPhase::Down => {
            if currently_touching {
                let lx = state.last_x.get(idx).copied().unwrap_or(0.0);
                let ly = state.last_y.get(idx).copied().unwrap_or(0.0);
                let seq = next_seq(state);
                out.push(encode_indigo_packet(
                    XSIM_INPUT_TOUCH,
                    seq,
                    lx,
                    ly,
                    u32::from(finger),
                    XSIM_INPUT_UP,
                ));
            }
            let seq = next_seq(state);
            out.push(encode_indigo_packet(
                XSIM_INPUT_TOUCH,
                seq,
                x,
                y,
                u32::from(finger),
                XSIM_INPUT_DOWN,
            ));
            set_touch_slot(state, idx, true, x, y);
        }
        TouchPhase::Move if currently_touching => {
            let seq = next_seq(state);
            out.push(encode_indigo_packet(
                XSIM_INPUT_TOUCH,
                seq,
                x,
                y,
                u32::from(finger),
                XSIM_INPUT_MOVE,
            ));
            set_touch_slot(state, idx, true, x, y);
        }
        TouchPhase::Up if currently_touching => {
            let seq = next_seq(state);
            out.push(encode_indigo_packet(
                XSIM_INPUT_TOUCH,
                seq,
                x,
                y,
                u32::from(finger),
                XSIM_INPUT_UP,
            ));
            set_touch_slot(state, idx, false, x, y);
        }
        TouchPhase::Move | TouchPhase::Up => {}
    }
    Ok(())
}

fn set_touch_slot(state: &mut ForwarderState, idx: usize, touching: bool, x: f64, y: f64) {
    if let Some(slot) = state.touching.get_mut(idx) {
        *slot = touching;
    }
    if let Some(slot) = state.last_x.get_mut(idx) {
        *slot = x;
    }
    if let Some(slot) = state.last_y.get_mut(idx) {
        *slot = y;
    }
}

/// Release `button` if no newer button event happened since `generation` was observed.
fn release_if_current(
    state: &Mutex<ForwarderState>,
    connected: &AtomicBool,
    button: HardwareButton,
    generation: u64,
) {
    let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.client.is_none() {
        connected.store(false, Ordering::Release);
        return;
    }
    if guard.button_gen.get(button.slot_index()).copied() != Some(generation) {
        return;
    }
    let mut pkts = Vec::with_capacity(1);
    plan_button_state(&mut guard, button, false, &mut pkts);
    if write_packet_batch(&mut guard, &pkts).is_err() && guard.client.is_none() {
        connected.store(false, Ordering::Release);
    }
}

/// Single worker serving every delayed button release until `stop` is set.
fn run_release_worker(
    releases: &SharedReleaseQueue,
    state: &Mutex<ForwarderState>,
    connected: &AtomicBool,
) {
    let (lock, cv) = &**releases;
    let mut queue = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !queue.stop {
        let now = Instant::now();
        if let Some(idx) = queue.pending.iter().position(|p| p.due <= now) {
            let due = queue.pending.swap_remove(idx);
            drop(queue);
            release_if_current(state, connected, due.button, due.generation);
            queue = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        }
        queue = match queue.pending.iter().map(|p| p.due).min() {
            Some(next_due) => {
                cv.wait_timeout(queue, next_due.saturating_duration_since(now))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0
            }
            None => cv
                .wait(queue)
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        };
    }
}

fn plan_button_state(
    state: &mut ForwarderState,
    button: HardwareButton,
    pressed: bool,
    out: &mut Vec<[u8; XSIM_INPUT_SIZE]>,
) {
    let slot = button.slot_index();
    if state.buttons_down.get(slot).copied() == Some(pressed) {
        return;
    }
    let seq = next_seq(state);
    let kind_state = if pressed {
        XSIM_INPUT_DOWN
    } else {
        XSIM_INPUT_UP
    };
    out.push(encode_indigo_packet(
        XSIM_INPUT_BUTTON,
        seq,
        0.0,
        0.0,
        u32::from(button.code()),
        kind_state,
    ));
    if let Some(s) = state.buttons_down.get_mut(slot) {
        *s = pressed;
    }
    if let Some(generation) = state.button_gen.get_mut(slot) {
        *generation = generation.saturating_add(1);
    }
}

fn plan_key_event(
    state: &mut ForwarderState,
    hid_usage: u16,
    pressed: bool,
    out: &mut Vec<[u8; XSIM_INPUT_SIZE]>,
) {
    let key_idx = usize::from(hid_usage);
    if (1..256).contains(&hid_usage) && state.keys_down.get(key_idx).copied() == Some(!pressed) {
        let seq = next_seq(state);
        let kind_state = if pressed {
            XSIM_INPUT_DOWN
        } else {
            XSIM_INPUT_UP
        };
        out.push(encode_indigo_packet(
            XSIM_INPUT_KEYBOARD,
            seq,
            0.0,
            0.0,
            u32::from(hid_usage),
            kind_state,
        ));
        if let Some(slot) = state.keys_down.get_mut(key_idx) {
            *slot = pressed;
        }
    }
}

fn write_bytes(state: &mut ForwarderState, bytes: &[u8]) -> Result<(), String> {
    let Some(stream) = state.client.as_mut() else {
        return Err("indigo-input-bridge client disconnected".to_owned());
    };
    if let Err(err) = stream.write_all(bytes).and_then(|()| stream.flush()) {
        state.client = None;
        return Err(format!("indigo-input-bridge write failed: {err}"));
    }
    Ok(())
}

fn write_packet(state: &mut ForwarderState, pkt: &[u8; XSIM_INPUT_SIZE]) -> Result<(), String> {
    write_bytes(state, pkt)
}

fn next_seq(state: &mut ForwarderState) -> u64 {
    let seq = state.next_seq;
    state.next_seq = state.next_seq.saturating_add(1);
    seq
}

fn norm_bp_pair(x_norm_bp: u16, y_norm_bp: u16) -> Result<(f64, f64), String> {
    if x_norm_bp > crate::MAX_COORD_BASIS_POINTS || y_norm_bp > crate::MAX_COORD_BASIS_POINTS {
        return Err(format!(
            "normalized coords ({x_norm_bp}, {y_norm_bp}) exceed {}",
            crate::MAX_COORD_BASIS_POINTS
        ));
    }
    Ok((
        f64::from(x_norm_bp) / 10_000.0,
        f64::from(y_norm_bp) / 10_000.0,
    ))
}

/// Serialize one 48-byte little-endian `XSIM_INPUT` packet matching `input_protocol.h`.
#[must_use]
pub fn encode_indigo_packet(
    event_type: u32,
    sequence: u64,
    x: f64,
    y: f64,
    code: u32,
    state: u32,
) -> [u8; XSIM_INPUT_SIZE] {
    let mut out = [0_u8; XSIM_INPUT_SIZE];
    put_slice(&mut out, 0, &XSIM_INPUT_MAGIC.to_le_bytes());
    put_slice(&mut out, 4, &XSIM_INPUT_VERSION.to_le_bytes());
    put_slice(&mut out, 8, &48_u32.to_le_bytes());
    put_slice(&mut out, 12, &event_type.to_le_bytes());
    put_slice(&mut out, 16, &sequence.to_le_bytes());
    put_slice(&mut out, 24, &x.to_le_bytes());
    put_slice(&mut out, 32, &y.to_le_bytes());
    put_slice(&mut out, 40, &code.to_le_bytes());
    put_slice(&mut out, 44, &state.to_le_bytes());
    out
}

fn put_slice(dst: &mut [u8; XSIM_INPUT_SIZE], offset: usize, src: &[u8]) {
    let end = offset.saturating_add(src.len());
    if let Some(slot) = dst.get_mut(offset..end) {
        slot.copy_from_slice(src);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::bind_unix_listener;
    use std::io::Read;
    use std::path::PathBuf;

    fn assert_sequences(client: &mut UnixStream, count: usize) {
        let mut buf = vec![0_u8; count * XSIM_INPUT_SIZE];
        client.read_exact(&mut buf).unwrap();
        for (i, chunk) in buf.as_chunks::<XSIM_INPUT_SIZE>().0.iter().enumerate() {
            assert_eq!(
                u32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                XSIM_INPUT_MAGIC
            );
            assert_eq!(
                u64::from_le_bytes(chunk[16..24].try_into().unwrap()),
                u64::try_from(i + 1).unwrap()
            );
        }
    }

    #[test]
    fn normalizes_touch_and_home_invariants_over_unix_socket() {
        let sock_path = PathBuf::from(format!(
            "/tmp/xsim-serve-input-test-{}.sock",
            std::process::id()
        ));
        let listener = bind_unix_listener(&sock_path).unwrap();
        let fwd = Arc::new(InputForwarder::new());
        let fwd_c = Arc::clone(&fwd);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || fwd_c.run_accept_loop(&listener, &stop_c));
        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        while !fwd.is_connected() {
            thread::sleep(Duration::from_millis(5));
        }

        let cases = [
            (
                InputEvent::TouchDown {
                    x_norm_bp: 5000,
                    y_norm_bp: 5000,
                },
                1,
            ),
            (
                InputEvent::TouchDown {
                    x_norm_bp: 2500,
                    y_norm_bp: 7500,
                },
                2,
            ),
            (
                InputEvent::TouchUp {
                    x_norm_bp: 2500,
                    y_norm_bp: 7500,
                },
                1,
            ),
            (
                InputEvent::TouchUp {
                    x_norm_bp: 2500,
                    y_norm_bp: 7500,
                },
                0,
            ),
            (InputEvent::HomeButton, 2),
            (
                InputEvent::KeyPress {
                    hid_usage: 40,
                    pressed: true,
                },
                1,
            ),
            (
                InputEvent::KeyPress {
                    hid_usage: 40,
                    pressed: true,
                },
                0,
            ),
        ];
        for (ev, expected) in cases {
            assert_eq!(fwd.forward_event(ev).unwrap(), expected);
        }
        assert_sequences(&mut client, 7);

        stop.store(true, Ordering::Relaxed);
        handle.join().ok();
        std::fs::remove_file(&sock_path).ok();
    }

    #[test]
    fn normalizes_multitouch_buttons_and_scroll_swipe() {
        let sock_path = PathBuf::from(format!(
            "/tmp/xsim-serve-input-ext-test-{}.sock",
            std::process::id()
        ));
        let listener = bind_unix_listener(&sock_path).unwrap();
        let fwd = Arc::new(InputForwarder::new());
        let fwd_c = Arc::clone(&fwd);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || fwd_c.run_accept_loop(&listener, &stop_c));
        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        while !fwd.is_connected() {
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            fwd.forward_event(InputEvent::FingerTouchDown {
                finger: 0,
                x_norm_bp: 4000,
                y_norm_bp: 5000
            })
            .unwrap(),
            1
        );
        assert_eq!(
            fwd.forward_event(InputEvent::FingerTouchDown {
                finger: 1,
                x_norm_bp: 6000,
                y_norm_bp: 5000
            })
            .unwrap(),
            1
        );
        assert_eq!(
            fwd.forward_event(InputEvent::FingerTouchUp {
                finger: 1,
                x_norm_bp: 6500,
                y_norm_bp: 5000
            })
            .unwrap(),
            1
        );
        assert_eq!(
            fwd.forward_event(InputEvent::ScrollDelta {
                x_norm_bp: 5000,
                y_norm_bp: 5000,
                delta_quarter_lines: -4
            })
            .unwrap(),
            7 // 1 implicit Finger 0 Up + 1 Down + 4 Moves + 1 Up
        );
        for btn in [
            HardwareButton::Lock,
            HardwareButton::Ringer,
            HardwareButton::VolumeUp,
            HardwareButton::VolumeDown,
        ] {
            assert_eq!(
                fwd.forward_event(InputEvent::HardwareButtonTap { button: btn })
                    .unwrap(),
                2
            );
        }
        assert_sequences(&mut client, 18);

        stop.store(true, Ordering::Relaxed);
        handle.join().ok();
        std::fs::remove_file(&sock_path).ok();
    }

    #[test]
    fn scroll_delta_releases_mutex_between_steps_without_reordering_seq() {
        let sock_path = PathBuf::from(format!(
            "/tmp/xsim-serve-input-concurrent-test-{}.sock",
            std::process::id()
        ));
        let listener = bind_unix_listener(&sock_path).unwrap();
        let fwd = Arc::new(InputForwarder::new());
        let fwd_c = Arc::clone(&fwd);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || fwd_c.run_accept_loop(&listener, &stop_c));
        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        while !fwd.is_connected() {
            thread::sleep(Duration::from_millis(1));
        }

        let fwd_scroll = Arc::clone(&fwd);
        let scroll_th = thread::spawn(move || {
            fwd_scroll
                .forward_event(InputEvent::ScrollDelta {
                    x_norm_bp: 5000,
                    y_norm_bp: 5000,
                    delta_quarter_lines: -4,
                })
                .unwrap()
        });
        thread::sleep(Duration::from_millis(8));
        let t0 = Instant::now();
        assert!(fwd.is_connected());
        let key_count = fwd
            .forward_event(InputEvent::KeyPress {
                hid_usage: 4,
                pressed: true,
            })
            .unwrap();
        assert_eq!(key_count, 1);
        assert!(
            t0.elapsed() < Duration::from_millis(25),
            "concurrent key event stalled on scroll sleep: {:?}",
            t0.elapsed()
        );
        let scroll_count = scroll_th.join().unwrap();
        assert_eq!(scroll_count, 6);
        assert_sequences(&mut client, 7);

        stop.store(true, Ordering::Relaxed);
        handle.join().ok();
        std::fs::remove_file(&sock_path).ok();
    }

    fn read_packet_state(client: &mut UnixStream) -> std::io::Result<(u64, u32)> {
        let mut buf = [0_u8; XSIM_INPUT_SIZE];
        client.read_exact(&mut buf)?;
        let seq = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let state = u32::from_le_bytes(buf[44..48].try_into().unwrap());
        assert_eq!(
            u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            XSIM_INPUT_BUTTON
        );
        Ok((seq, state))
    }

    fn connected_forwarder(
        tag: &str,
    ) -> (
        Arc<InputForwarder>,
        UnixStream,
        Arc<AtomicBool>,
        JoinHandle<()>,
        PathBuf,
    ) {
        let sock_path = PathBuf::from(format!(
            "/tmp/xsim-serve-input-{tag}-{}.sock",
            std::process::id()
        ));
        let listener = bind_unix_listener(&sock_path).unwrap();
        let fwd = Arc::new(InputForwarder::new());
        let fwd_c = Arc::clone(&fwd);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = thread::spawn(move || fwd_c.run_accept_loop(&listener, &stop_c));
        let client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        while !fwd.is_connected() {
            thread::sleep(Duration::from_millis(1));
        }
        (fwd, client, stop, handle, sock_path)
    }

    #[test]
    fn home_tap_returns_immediately_and_releases_after_80ms() {
        let (fwd, mut client, stop, handle, path) = connected_forwarder("tap-async");
        let t0 = Instant::now();
        let sent = fwd.forward_event(InputEvent::HomeButton).unwrap();
        let returned = t0.elapsed();
        assert_eq!(sent, 2, "one immediate down + one scheduled up");
        assert!(
            returned < Duration::from_millis(20),
            "tap blocked for {returned:?}"
        );

        assert_eq!(
            read_packet_state(&mut client).unwrap(),
            (1, XSIM_INPUT_DOWN)
        );
        assert!(
            t0.elapsed() < Duration::from_millis(60),
            "down must be immediate"
        );
        assert_eq!(read_packet_state(&mut client).unwrap(), (2, XSIM_INPUT_UP));
        let up_at = t0.elapsed();
        assert!(
            up_at >= Duration::from_millis(70) && up_at < Duration::from_millis(400),
            "up delivered at {up_at:?}"
        );

        stop.store(true, Ordering::Relaxed);
        handle.join().ok();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn rapid_double_tap_cancels_stale_release_and_keeps_button_held_for_second_tap() {
        let (fwd, mut client, stop, handle, path) = connected_forwarder("tap-double");
        let t0 = Instant::now();
        fwd.forward_event(InputEvent::HomeButton).unwrap();
        thread::sleep(Duration::from_millis(30));
        assert_eq!(fwd.forward_event(InputEvent::HomeButton).unwrap(), 3);
        assert!(t0.elapsed() < Duration::from_millis(70));

        // down(1) | up(2) down(3) from the second tap | the first tap's release at +80 ms is cancelled.
        let states: Vec<_> = (0..3)
            .map(|_| read_packet_state(&mut client).unwrap())
            .collect();
        assert_eq!(
            states,
            vec![
                (1, XSIM_INPUT_DOWN),
                (2, XSIM_INPUT_UP),
                (3, XSIM_INPUT_DOWN)
            ]
        );
        // The only remaining release is the second tap's, due ~80 ms after it (>= 110 ms overall).
        assert_eq!(read_packet_state(&mut client).unwrap(), (4, XSIM_INPUT_UP));
        assert!(
            t0.elapsed() >= Duration::from_millis(100),
            "{:?}",
            t0.elapsed()
        );
        client
            .set_read_timeout(Some(Duration::from_millis(150)))
            .unwrap();
        assert!(
            read_packet_state(&mut client).is_err(),
            "no stray release expected"
        );

        stop.store(true, Ordering::Relaxed);
        handle.join().ok();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn dropping_forwarder_stops_release_worker_promptly() {
        let fwd = InputForwarder::new();
        fwd.schedule_release(HardwareButton::Home, 0);
        let t0 = Instant::now();
        drop(fwd);
        assert!(t0.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn forward_key_tap_writes_atomic_down_up_and_releases_key() {
        let (fwd, mut client, stop, handle, path) = connected_forwarder("key-tap");
        assert_eq!(fwd.forward_key_tap(0x2D).unwrap(), 2);
        assert_eq!(fwd.forward_key_tap(0x2D).unwrap(), 2);

        let mut buf = vec![0_u8; 4 * XSIM_INPUT_SIZE];
        client.read_exact(&mut buf).unwrap();
        let decoded: Vec<_> = buf
            .as_chunks::<XSIM_INPUT_SIZE>()
            .0
            .iter()
            .map(|pkt| {
                (
                    u32::from_le_bytes(pkt[12..16].try_into().unwrap()),
                    u64::from_le_bytes(pkt[16..24].try_into().unwrap()),
                    u32::from_le_bytes(pkt[40..44].try_into().unwrap()),
                    u32::from_le_bytes(pkt[44..48].try_into().unwrap()),
                )
            })
            .collect();
        assert_eq!(
            decoded,
            vec![
                (XSIM_INPUT_KEYBOARD, 1, 0x2D, XSIM_INPUT_DOWN),
                (XSIM_INPUT_KEYBOARD, 2, 0x2D, XSIM_INPUT_UP),
                (XSIM_INPUT_KEYBOARD, 3, 0x2D, XSIM_INPUT_DOWN),
                (XSIM_INPUT_KEYBOARD, 4, 0x2D, XSIM_INPUT_UP),
            ]
        );

        stop.store(true, Ordering::Relaxed);
        handle.join().ok();
        std::fs::remove_file(&path).ok();
    }
}
