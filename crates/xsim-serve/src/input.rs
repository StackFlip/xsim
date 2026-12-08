//! Indigo HID input forwarder translating [`InputEvent`] into validated `XSIM_INPUT` packets.

use std::io::{ErrorKind, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crate::InputEvent;

/// Magic word identifying `48`-byte little-endian Indigo input packets.
pub const XSIM_INPUT_MAGIC: u32 = 0x494d_5358;
/// Protocol version for `XSIM_INPUT` packets.
pub const XSIM_INPUT_VERSION: u32 = 1;
/// Encoded byte length of an Indigo wire packet (`input_protocol.h`).
pub const XSIM_INPUT_SIZE: usize = 48;

const XSIM_INPUT_TOUCH: u32 = 1;
const XSIM_INPUT_KEYBOARD: u32 = 2;
const XSIM_INPUT_BUTTON: u32 = 3;
const XSIM_BUTTON_HOME: u32 = 0;
const XSIM_INPUT_DOWN: u32 = 1;
const XSIM_INPUT_UP: u32 = 2;
const XSIM_INPUT_MOVE: u32 = 3;

#[derive(Debug)]
struct ForwarderState {
    client: Option<UnixStream>,
    next_seq: u64,
    touching: bool,
    home_down: bool,
    last_x: f64,
    last_y: f64,
    keys_down: [bool; 256],
}

impl Default for ForwarderState {
    fn default() -> Self {
        Self {
            client: None,
            next_seq: 1,
            touching: false,
            home_down: false,
            last_x: 0.0,
            last_y: 0.0,
            keys_down: [false; 256],
        }
    }
}

/// Thread-safe forwarder enforcing `indigo-input-bridge` monotonic state machine invariants.
#[derive(Debug)]
pub struct InputForwarder {
    state: Mutex<ForwarderState>,
}

impl Default for InputForwarder {
    fn default() -> Self {
        Self::new()
    }
}

impl InputForwarder {
    /// Create a new [`InputForwarder`] with no connected Indigo bridge client.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ForwarderState::default()),
        }
    }

    /// Accept connections on `input.sock` until `shutdown` is signaled.
    pub fn run_accept_loop(&self, listener: &UnixListener, shutdown: &AtomicBool) {
        while !shutdown.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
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
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    }

    /// Return `true` when an `indigo-input-bridge` client is currently connected.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.client.is_some()
    }

    /// Normalize and forward an [`InputEvent`] to the connected `indigo-input-bridge`.
    /// Returns the number of 48-byte packets transmitted (`0`, `1`, or `2`).
    ///
    /// # Errors
    /// Returns an error when no client is connected, normalized coords are invalid, or socket write fails.
    pub fn forward_event(&self, ev: InputEvent) -> Result<u64, String> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.client.is_none() {
            return Err("no connected indigo-input-bridge client".to_owned());
        }
        let packets = plan_normalized_packets(&mut guard, ev)?;
        let count = u64::try_from(packets.len()).unwrap_or(0);
        let inter_packet_delay = matches!(ev, InputEvent::HomeButton);
        for (idx, pkt) in packets.iter().enumerate() {
            if inter_packet_delay && idx > 0 {
                thread::sleep(Duration::from_millis(80));
            }
            write_packet(&mut guard, pkt)?;
        }
        Ok(count)
    }
}

fn plan_normalized_packets(
    state: &mut ForwarderState,
    ev: InputEvent,
) -> Result<Vec<[u8; XSIM_INPUT_SIZE]>, String> {
    let mut out = Vec::with_capacity(2);
    match ev {
        InputEvent::TouchDown {
            x_norm_bp,
            y_norm_bp,
        }
        | InputEvent::TouchMove {
            x_norm_bp,
            y_norm_bp,
        }
        | InputEvent::TouchUp {
            x_norm_bp,
            y_norm_bp,
        } => plan_touch_event(state, ev, x_norm_bp, y_norm_bp, &mut out)?,
        InputEvent::HomeButton => plan_home_event(state, &mut out),
        InputEvent::KeyPress { hid_usage, pressed } => {
            plan_key_event(state, hid_usage, pressed, &mut out);
        }
    }
    Ok(out)
}

fn plan_touch_event(
    state: &mut ForwarderState,
    ev: InputEvent,
    x_norm_bp: u16,
    y_norm_bp: u16,
    out: &mut Vec<[u8; XSIM_INPUT_SIZE]>,
) -> Result<(), String> {
    let (x, y) = norm_bp_pair(x_norm_bp, y_norm_bp)?;
    match ev {
        InputEvent::TouchDown { .. } => {
            if state.touching {
                let seq = next_seq(state);
                out.push(encode_indigo_packet(
                    XSIM_INPUT_TOUCH,
                    seq,
                    state.last_x,
                    state.last_y,
                    0,
                    XSIM_INPUT_UP,
                ));
                state.touching = false;
            }
            let seq = next_seq(state);
            out.push(encode_indigo_packet(
                XSIM_INPUT_TOUCH,
                seq,
                x,
                y,
                0,
                XSIM_INPUT_DOWN,
            ));
            state.touching = true;
            state.last_x = x;
            state.last_y = y;
        }
        InputEvent::TouchMove { .. } if state.touching => {
            let seq = next_seq(state);
            out.push(encode_indigo_packet(
                XSIM_INPUT_TOUCH,
                seq,
                x,
                y,
                0,
                XSIM_INPUT_MOVE,
            ));
            state.last_x = x;
            state.last_y = y;
        }
        InputEvent::TouchUp { .. } if state.touching => {
            let seq = next_seq(state);
            out.push(encode_indigo_packet(
                XSIM_INPUT_TOUCH,
                seq,
                x,
                y,
                0,
                XSIM_INPUT_UP,
            ));
            state.touching = false;
        }
        InputEvent::TouchMove { .. }
        | InputEvent::TouchUp { .. }
        | InputEvent::HomeButton
        | InputEvent::KeyPress { .. } => {}
    }
    Ok(())
}

fn plan_home_event(state: &mut ForwarderState, out: &mut Vec<[u8; XSIM_INPUT_SIZE]>) {
    if state.home_down {
        let seq = next_seq(state);
        out.push(encode_indigo_packet(
            XSIM_INPUT_BUTTON,
            seq,
            0.0,
            0.0,
            XSIM_BUTTON_HOME,
            XSIM_INPUT_UP,
        ));
        state.home_down = false;
    }
    let seq_down = next_seq(state);
    out.push(encode_indigo_packet(
        XSIM_INPUT_BUTTON,
        seq_down,
        0.0,
        0.0,
        XSIM_BUTTON_HOME,
        XSIM_INPUT_DOWN,
    ));
    let seq_up = next_seq(state);
    out.push(encode_indigo_packet(
        XSIM_INPUT_BUTTON,
        seq_up,
        0.0,
        0.0,
        XSIM_BUTTON_HOME,
        XSIM_INPUT_UP,
    ));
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

fn write_packet(state: &mut ForwarderState, pkt: &[u8; XSIM_INPUT_SIZE]) -> Result<(), String> {
    let Some(stream) = state.client.as_mut() else {
        return Err("indigo-input-bridge client disconnected".to_owned());
    };
    if let Err(err) = stream.write_all(pkt).and_then(|()| stream.flush()) {
        state.client = None;
        return Err(format!("indigo-input-bridge write failed: {err}"));
    }
    Ok(())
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
    use std::io::Read;
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::ingest::bind_unix_listener;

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
}
