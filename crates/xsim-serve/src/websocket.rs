//! Pure-Rust `RFC 6455` WebSocket handshake and frame codec for `/ws`.

use std::io::{self, ErrorKind, Read, Write};
use std::time::{Duration, Instant};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// WebSocket opcodes defined by `RFC 6455`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WsOpcode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl WsOpcode {
    fn from_u8(val: u8) -> io::Result<Self> {
        match val {
            0x0 => Ok(Self::Continuation),
            0x1 => Ok(Self::Text),
            0x2 => Ok(Self::Binary),
            0x8 => Ok(Self::Close),
            0x9 => Ok(Self::Ping),
            0xA => Ok(Self::Pong),
            other => Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("unsupported websocket opcode 0x{other:x}"),
            )),
        }
    }
}

/// Decoded single WebSocket frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsFrame {
    pub fin: bool,
    pub opcode: WsOpcode,
    pub payload: Vec<u8>,
}

/// Compute `Sec-WebSocket-Accept` per `RFC 6455` section 4.2.2.
#[must_use]
pub fn compute_ws_accept(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.trim().len().saturating_add(WS_GUID.len()));
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = sha1_digest(&input);
    base64_encode(&digest)
}

const PARTIAL_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Idle timeouts are recoverable between frames. Once a byte is consumed,
/// retry transient timeouts inside `read_exact` so its offset stays intact.
/// A stalled partial frame is fatal to the connection.
struct FrameReader<'a> {
    source: &'a mut dyn Read,
    deadline: Option<Instant>,
}

impl Read for FrameReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Err(io::Error::new(
                ErrorKind::ConnectionAborted,
                "partial WebSocket frame timeout",
            ));
        }
        match self.source.read(buf) {
            Ok(n) => {
                if n > 0 && self.deadline.is_none() {
                    self.deadline = Some(Instant::now() + PARTIAL_FRAME_TIMEOUT);
                }
                Ok(n)
            }
            Err(e)
                if self.deadline.is_some()
                    && matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                Err(ErrorKind::Interrupted.into())
            }
            Err(e) => Err(e),
        }
    }
}

/// Read one `RFC 6455` WebSocket frame, validating mask and payload cap.
///
/// # Errors
/// Returns `io::Error` on truncated read, malformed mask, or oversized payload.
pub fn read_ws_frame(reader: &mut dyn Read, max_payload: usize) -> io::Result<WsFrame> {
    let reader = &mut FrameReader {
        source: reader,
        deadline: None,
    };
    let mut head = [0_u8; 2];
    reader.read_exact(&mut head)?;
    let [b0, b1] = head;
    let fin = (b0 & 0x80) != 0;
    let opcode = WsOpcode::from_u8(b0 & 0x0f)?;
    let masked = (b1 & 0x80) != 0;
    let len_code = b1 & 0x7f;

    let payload_len = read_payload_len(reader, len_code)?;
    if payload_len > max_payload {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("ws payload {payload_len} exceeds max {max_payload}"),
        ));
    }

    let mut mask_key = [0_u8; 4];
    if masked {
        reader.read_exact(&mut mask_key)?;
    }

    let mut payload = vec![0_u8; payload_len];
    reader.read_exact(&mut payload)?;
    if masked {
        apply_mask(&mut payload, mask_key);
    }
    Ok(WsFrame {
        fin,
        opcode,
        payload,
    })
}

fn read_payload_len(reader: &mut dyn Read, len_code: u8) -> io::Result<usize> {
    match len_code {
        0..=125 => Ok(usize::from(len_code)),
        126 => {
            let mut ext = [0_u8; 2];
            reader.read_exact(&mut ext)?;
            Ok(usize::from(u16::from_be_bytes(ext)))
        }
        _ => {
            let mut ext = [0_u8; 8];
            reader.read_exact(&mut ext)?;
            let len64 = u64::from_be_bytes(ext);
            usize::try_from(len64)
                .map_err(|_| io::Error::new(ErrorKind::InvalidData, "ws frame length overflow"))
        }
    }
}

fn apply_mask(payload: &mut [u8], mask_key: [u8; 4]) {
    for (idx, byte) in payload.iter_mut().enumerate() {
        let mask_byte = mask_key.get(idx % 4).copied().unwrap_or(0);
        *byte ^= mask_byte;
    }
}

/// Write one unmasked server-to-client `RFC 6455` WebSocket frame.
///
/// # Errors
/// Returns `io::Error` if socket writing fails.
pub fn write_ws_frame(writer: &mut dyn Write, opcode: WsOpcode, payload: &[u8]) -> io::Result<()> {
    write_ws_header(writer, opcode, payload.len())?;
    writer.write_all(payload)?;
    writer.flush()
}

pub(crate) fn write_ws_header(
    writer: &mut dyn Write,
    opcode: WsOpcode,
    len: usize,
) -> io::Result<()> {
    let first = 0x80 | (opcode as u8);
    if len <= 125 {
        return writer.write_all(&[first, u8::try_from(len).unwrap_or(125)]);
    }
    if let Ok(medium) = u16::try_from(len) {
        let [a, b] = medium.to_be_bytes();
        return writer.write_all(&[first, 126, a, b]);
    }
    let large = u64::try_from(len).map_err(|_| ErrorKind::InvalidInput)?;
    writer.write_all(&[first, 127])?;
    writer.write_all(&large.to_be_bytes())
}

/// Compute `RFC 3174` `SHA-1` digest of `data` (used strictly for `RFC 6455` handshake).
#[must_use]
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let bit_len = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(8);
    let mut padded = Vec::with_capacity(data.len().saturating_add(72));
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut state = [
        0x6745_2301_u32,
        0xefcd_ab89_u32,
        0x98ba_dcfe_u32,
        0x1032_5476_u32,
        0xc3d2_e1f0_u32,
    ];
    for block in padded.as_chunks::<64>().0 {
        sha1_compress(&mut state, block);
    }

    let [h0, h1, h2, h3, h4] = state;
    let mut out = [0_u8; 20];
    put_u32_be(&mut out, 0, h0);
    put_u32_be(&mut out, 4, h1);
    put_u32_be(&mut out, 8, h2);
    put_u32_be(&mut out, 12, h3);
    put_u32_be(&mut out, 16, h4);
    out
}

fn sha1_compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut schedule = [0_u32; 80];
    for (idx, word_bytes) in block.as_chunks::<4>().0.iter().enumerate().take(16) {
        if let Some(slot) = schedule.get_mut(idx) {
            *slot = u32::from_be_bytes(*word_bytes);
        }
    }
    for idx in 16_usize..80 {
        let w3 = schedule.get(idx.saturating_sub(3)).copied().unwrap_or(0);
        let w8 = schedule.get(idx.saturating_sub(8)).copied().unwrap_or(0);
        let w14 = schedule.get(idx.saturating_sub(14)).copied().unwrap_or(0);
        let w16 = schedule.get(idx.saturating_sub(16)).copied().unwrap_or(0);
        if let Some(slot) = schedule.get_mut(idx) {
            *slot = (w3 ^ w8 ^ w14 ^ w16).rotate_left(1);
        }
    }

    let [mut st_a, mut st_b, mut st_c, mut st_d, mut st_e] = *state;
    for idx in 0..80 {
        let (func_val, k_const) = match idx {
            0..=19 => ((st_b & st_c) | ((!st_b) & st_d), 0x5a82_7999_u32),
            20..=39 => (st_b ^ st_c ^ st_d, 0x6ed9_eba1_u32),
            40..=59 => (
                (st_b & st_c) | (st_b & st_d) | (st_c & st_d),
                0x8f1b_bcdc_u32,
            ),
            _ => (st_b ^ st_c ^ st_d, 0xca62_c1d6_u32),
        };
        let word = schedule.get(idx).copied().unwrap_or(0);
        let temp = st_a
            .rotate_left(5)
            .wrapping_add(func_val)
            .wrapping_add(st_e)
            .wrapping_add(k_const)
            .wrapping_add(word);
        st_e = st_d;
        st_d = st_c;
        st_c = st_b.rotate_left(30);
        st_b = st_a;
        st_a = temp;
    }

    let [s0, s1, s2, s3, s4] = *state;
    *state = [
        s0.wrapping_add(st_a),
        s1.wrapping_add(st_b),
        s2.wrapping_add(st_c),
        s3.wrapping_add(st_d),
        s4.wrapping_add(st_e),
    ];
}

fn put_u32_be(dst: &mut [u8; 20], offset: usize, value: u32) {
    let end = offset.saturating_add(4);
    if let Some(slot) = dst.get_mut(offset..end) {
        slot.copy_from_slice(&value.to_be_bytes());
    }
}

/// Encode bytes as standard unpadded/padded `RFC 4648` Base64.
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3).saturating_mul(4));
    for chunk in bytes.chunks(3) {
        let b0 = usize::from(chunk.first().copied().unwrap_or(0));
        let b1 = usize::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = usize::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(b64_char((triple >> 18) & 0x3f));
        out.push(b64_char((triple >> 12) & 0x3f));
        if chunk.len() > 1 {
            out.push(b64_char((triple >> 6) & 0x3f));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(b64_char(triple & 0x3f));
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_char(index: usize) -> char {
    char::from(BASE64_TABLE.get(index).copied().unwrap_or(b'A'))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn matches_rfc6455_accept_vector_and_roundtrips_frames() {
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );

        let mut wire = Vec::new();
        write_ws_frame(&mut wire, WsOpcode::Binary, b"hello-ws").unwrap();
        let parsed = read_ws_frame(&mut Cursor::new(&wire), 1024).unwrap();
        assert_eq!(parsed.opcode, WsOpcode::Binary);
        assert_eq!(parsed.payload, b"hello-ws");

        // Masked client -> server frame
        let mask = [0x11_u8, 0x22, 0x33, 0x44];
        let plain = b"abcdef";
        let mut masked = vec![0x82, 0x80 | 6];
        masked.extend_from_slice(&mask);
        for (i, &b) in plain.iter().enumerate() {
            masked.push(b ^ mask[i % 4]);
        }
        let decoded = read_ws_frame(&mut Cursor::new(&masked), 1024).unwrap();
        assert_eq!(decoded.payload, plain);
    }

    struct InterruptedFrame {
        bytes: Cursor<Vec<u8>>,
        pause: bool,
    }

    impl Read for InterruptedFrame {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.pause = !self.pause;
            if self.pause {
                let err = if self.bytes.position().is_multiple_of(2) {
                    ErrorKind::TimedOut
                } else {
                    ErrorKind::WouldBlock
                };
                return Err(err.into());
            }
            self.bytes.read(&mut buf[..1])
        }
    }

    #[test]
    fn resumes_header_length_mask_and_payload_after_timeouts() {
        let mut wire = vec![0x82, 0xfe, 0, 126, 1, 2, 3, 4];
        wire.extend((0..126).map(|i| 0x2a ^ (1 + i % 4)));
        wire.extend_from_slice(&[0x89, 1, 9]);
        let mut reader = InterruptedFrame {
            bytes: Cursor::new(wire),
            pause: false,
        };
        assert_eq!(
            read_ws_frame(&mut reader, 126).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        let frame = read_ws_frame(&mut reader, 126).unwrap();
        assert_eq!(frame.payload, vec![42; 126]);
        assert!(read_ws_frame(&mut reader, 126).is_err());
        let ping = read_ws_frame(&mut reader, 126).unwrap();
        assert_eq!(ping.opcode, WsOpcode::Ping);
        assert_eq!(ping.payload, [9]);
    }
}
