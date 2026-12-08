#![forbid(unsafe_code)]
//! Headless `serve-sim` AVCC `H.264` / `MJPEG` video, `PNG` capture, and binary `WebSocket` HID contract (ADR-0003).

pub mod config;
pub mod encode;
pub mod frame_store;
pub mod http;
pub mod ingest;
pub mod input;
pub mod server;
pub mod websocket;

use std::fmt;

use serde::{Deserialize, Serialize};

/// 4-byte wire magic identifying `serve-sim` frame headers.
pub const FRAME_MAGIC: [u8; 4] = *b"XSF0";
/// Fixed encoded byte size of [`FrameHeader`].
pub const FRAME_HEADER_LEN: usize = 25;
/// Upper bound per encoded video frame payload (`16 MiB`).
pub const MAX_FRAME_PAYLOAD_BYTES: u32 = 16 * 1024 * 1024;
/// Upper bound of normalized basis-point touch coordinates (`100.00%`).
pub const MAX_COORD_BASIS_POINTS: u16 = 10_000;
/// Fixed encoded byte size of [`InputEvent`] frames.
pub const INPUT_FRAME_LEN: usize = 6;

/// Supported video codecs exposed over headless `serve-sim`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum VideoCodec {
    AvccH264 = 1,
    Mjpeg = 2,
}

/// Fixed-size video frame header emitted before every stream payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameHeader {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub payload_len: u32,
}

/// Binary WebSocket input events accepted by `serve-sim`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    TouchDown { x_norm_bp: u16, y_norm_bp: u16 },
    TouchMove { x_norm_bp: u16, y_norm_bp: u16 },
    TouchUp { x_norm_bp: u16, y_norm_bp: u16 },
    HomeButton,
    KeyPress { hid_usage: u16, pressed: bool },
}

/// Wire framing errors for `serve-sim` headers and input packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    BadLength { expected: usize, actual: usize },
    InvalidMagic([u8; 4]),
    UnknownCodec(u8),
    PayloadTooLarge(u32),
    ZeroDimensions,
    UnknownInputTag(u8),
    CoordOutOfRange { x: u16, y: u16 },
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadLength { expected, actual } => {
                write!(f, "expected {expected} bytes, got {actual}")
            }
            Self::InvalidMagic(magic) => write!(f, "invalid frame magic {magic:?}"),
            Self::UnknownCodec(code) => write!(f, "unknown codec id {code}"),
            Self::PayloadTooLarge(len) => write!(f, "frame payload {len} exceeds cap"),
            Self::ZeroDimensions => write!(f, "frame width and height must be non-zero"),
            Self::UnknownInputTag(tag) => write!(f, "unknown input event tag {tag}"),
            Self::CoordOutOfRange { x, y } => {
                write!(
                    f,
                    "normalized coord ({x}, {y}) exceeds {MAX_COORD_BASIS_POINTS}"
                )
            }
        }
    }
}

impl std::error::Error for WireError {}

impl FrameHeader {
    /// Serialize header into a deterministic 25-byte big-endian frame prefix.
    ///
    /// # Errors
    /// Returns [`WireError::ZeroDimensions`] or [`WireError::PayloadTooLarge`] on invalid fields.
    ///
    /// # Panics
    /// Panics only if internal cursor accounting fails to match `FRAME_HEADER_LEN`.
    pub fn encode(self) -> Result<[u8; FRAME_HEADER_LEN], WireError> {
        if self.width == 0 || self.height == 0 {
            return Err(WireError::ZeroDimensions);
        }
        if self.payload_len > MAX_FRAME_PAYLOAD_BYTES {
            return Err(WireError::PayloadTooLarge(self.payload_len));
        }
        let mut out = [0_u8; FRAME_HEADER_LEN];
        let mut cursor = 0_usize;
        write_bytes(&mut out, &mut cursor, &FRAME_MAGIC);
        write_bytes(&mut out, &mut cursor, &[self.codec as u8]);
        write_bytes(&mut out, &mut cursor, &self.width.to_be_bytes());
        write_bytes(&mut out, &mut cursor, &self.height.to_be_bytes());
        write_bytes(&mut out, &mut cursor, &self.seq.to_be_bytes());
        write_bytes(&mut out, &mut cursor, &self.payload_len.to_be_bytes());
        assert_eq!(cursor, FRAME_HEADER_LEN);
        Ok(out)
    }

    /// Decode a 25-byte big-endian frame header with strict magic and cap checks.
    ///
    /// # Errors
    /// Returns [`WireError`] if length, magic, codec, dimensions, or payload length are invalid.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() != FRAME_HEADER_LEN {
            return Err(WireError::BadLength {
                expected: FRAME_HEADER_LEN,
                actual: bytes.len(),
            });
        }
        let magic = read_array4(bytes, 0)?;
        if magic != FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let codec_byte = *bytes.get(4).ok_or(WireError::BadLength {
            expected: FRAME_HEADER_LEN,
            actual: bytes.len(),
        })?;
        let codec = match codec_byte {
            1 => VideoCodec::AvccH264,
            2 => VideoCodec::Mjpeg,
            other => return Err(WireError::UnknownCodec(other)),
        };
        let width = u32::from_be_bytes(read_array4(bytes, 5)?);
        let height = u32::from_be_bytes(read_array4(bytes, 9)?);
        let seq = u64::from_be_bytes(read_array8(bytes, 13)?);
        let payload_len = u32::from_be_bytes(read_array4(bytes, 21)?);
        if width == 0 || height == 0 {
            return Err(WireError::ZeroDimensions);
        }
        if payload_len > MAX_FRAME_PAYLOAD_BYTES {
            return Err(WireError::PayloadTooLarge(payload_len));
        }
        Ok(Self {
            codec,
            width,
            height,
            seq,
            payload_len,
        })
    }
}

impl InputEvent {
    /// Encode input event into a 6-byte binary WebSocket payload.
    ///
    /// # Errors
    /// Returns [`WireError::CoordOutOfRange`] when touch coordinates exceed `10_000` basis points.
    ///
    /// # Panics
    /// Panics only if internal cursor accounting fails to match `INPUT_FRAME_LEN`.
    pub fn encode(self) -> Result<[u8; INPUT_FRAME_LEN], WireError> {
        let (tag, a, b) = match self {
            Self::TouchDown {
                x_norm_bp,
                y_norm_bp,
            } => {
                check_coords(x_norm_bp, y_norm_bp)?;
                (1_u8, x_norm_bp, y_norm_bp)
            }
            Self::TouchMove {
                x_norm_bp,
                y_norm_bp,
            } => {
                check_coords(x_norm_bp, y_norm_bp)?;
                (2_u8, x_norm_bp, y_norm_bp)
            }
            Self::TouchUp {
                x_norm_bp,
                y_norm_bp,
            } => {
                check_coords(x_norm_bp, y_norm_bp)?;
                (3_u8, x_norm_bp, y_norm_bp)
            }
            Self::HomeButton => (4_u8, 0, 0),
            Self::KeyPress { hid_usage, pressed } => (5_u8, hid_usage, u16::from(pressed)),
        };
        let mut out = [0_u8; INPUT_FRAME_LEN];
        let mut cursor = 0_usize;
        write_bytes(&mut out, &mut cursor, &[tag, 0]);
        write_bytes(&mut out, &mut cursor, &a.to_be_bytes());
        write_bytes(&mut out, &mut cursor, &b.to_be_bytes());
        assert_eq!(cursor, INPUT_FRAME_LEN);
        Ok(out)
    }

    /// Decode a 6-byte binary WebSocket input event payload.
    ///
    /// # Errors
    /// Returns [`WireError`] on invalid length, unknown tag, or out-of-range coordinates.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() != INPUT_FRAME_LEN {
            return Err(WireError::BadLength {
                expected: INPUT_FRAME_LEN,
                actual: bytes.len(),
            });
        }
        let tag = *bytes.first().ok_or(WireError::BadLength {
            expected: INPUT_FRAME_LEN,
            actual: bytes.len(),
        })?;
        let a = u16::from_be_bytes(read_array2(bytes, 2)?);
        let b = u16::from_be_bytes(read_array2(bytes, 4)?);
        match tag {
            1 => {
                check_coords(a, b)?;
                Ok(Self::TouchDown {
                    x_norm_bp: a,
                    y_norm_bp: b,
                })
            }
            2 => {
                check_coords(a, b)?;
                Ok(Self::TouchMove {
                    x_norm_bp: a,
                    y_norm_bp: b,
                })
            }
            3 => {
                check_coords(a, b)?;
                Ok(Self::TouchUp {
                    x_norm_bp: a,
                    y_norm_bp: b,
                })
            }
            4 => Ok(Self::HomeButton),
            5 => Ok(Self::KeyPress {
                hid_usage: a,
                pressed: b != 0,
            }),
            other => Err(WireError::UnknownInputTag(other)),
        }
    }
}

fn check_coords(x: u16, y: u16) -> Result<(), WireError> {
    if x > MAX_COORD_BASIS_POINTS || y > MAX_COORD_BASIS_POINTS {
        return Err(WireError::CoordOutOfRange { x, y });
    }
    Ok(())
}

fn write_bytes(dst: &mut [u8], cursor: &mut usize, src: &[u8]) {
    let end = cursor.saturating_add(src.len());
    if let Some(slot) = dst.get_mut(*cursor..end) {
        slot.copy_from_slice(src);
        *cursor = end;
    }
}

fn read_array2(bytes: &[u8], offset: usize) -> Result<[u8; 2], WireError> {
    let end = offset.saturating_add(2);
    let slice = bytes.get(offset..end).ok_or(WireError::BadLength {
        expected: end,
        actual: bytes.len(),
    })?;
    Ok([*slice.first().unwrap_or(&0), *slice.get(1).unwrap_or(&0)])
}

fn read_array4(bytes: &[u8], offset: usize) -> Result<[u8; 4], WireError> {
    let end = offset.saturating_add(4);
    let slice = bytes.get(offset..end).ok_or(WireError::BadLength {
        expected: end,
        actual: bytes.len(),
    })?;
    slice.try_into().map_err(|_| WireError::BadLength {
        expected: end,
        actual: bytes.len(),
    })
}

fn read_array8(bytes: &[u8], offset: usize) -> Result<[u8; 8], WireError> {
    let end = offset.saturating_add(8);
    let slice = bytes.get(offset..end).ok_or(WireError::BadLength {
        expected: end,
        actual: bytes.len(),
    })?;
    slice.try_into().map_err(|_| WireError::BadLength {
        expected: end,
        actual: bytes.len(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Duration;

    use super::config::{LogVerbosity, ServeConfig};
    use super::frame_store::HealthReport;
    use super::ingest::{
        XSIM_FRAME_BGRA, XSIM_FRAME_FLAG_SHM_RING, XSIM_FRAME_HEADER_SIZE, XSIM_FRAME_MAGIC,
        XSIM_FRAME_SHM_HEADER_SIZE, XSIM_FRAME_SHM_MAGIC, XSIM_FRAME_SHM_VERSION,
        XSIM_FRAME_VERSION_SHM,
    };
    use super::input::{XSIM_INPUT_MAGIC, XSIM_INPUT_SIZE};
    use super::server::ServeHandle;
    use super::websocket::{WsOpcode, read_ws_frame};
    use super::*;

    fn http_get(addr: std::net::SocketAddr, path: &str) -> (String, Vec<u8>) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        s.flush().unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8(raw[..split].to_vec()).unwrap();
        (head, raw[split + 4..].to_vec())
    }

    #[test]
    fn roundtrips_frame_header_and_input_events() {
        let header = FrameHeader {
            codec: VideoCodec::AvccH264,
            width: 1170,
            height: 2532,
            seq: 42,
            payload_len: 131_072,
        };
        let encoded = header.encode().unwrap();
        assert_eq!(FrameHeader::decode(&encoded).unwrap(), header);

        for ev in [
            InputEvent::TouchDown {
                x_norm_bp: 5000,
                y_norm_bp: 2500,
            },
            InputEvent::HomeButton,
            InputEvent::KeyPress {
                hid_usage: 45,
                pressed: true,
            },
        ] {
            let wire = ev.encode().unwrap();
            assert_eq!(InputEvent::decode(&wire).unwrap(), ev);
        }
    }

    #[test]
    fn rejects_invalid_headers_and_out_of_range_coords() {
        let bad_hdr = FrameHeader {
            codec: VideoCodec::Mjpeg,
            width: 1170,
            height: 2532,
            seq: 1,
            payload_len: MAX_FRAME_PAYLOAD_BYTES + 1,
        };
        assert!(matches!(
            bad_hdr.encode(),
            Err(WireError::PayloadTooLarge(_))
        ));

        let mut bad_magic = [0_u8; FRAME_HEADER_LEN];
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert_eq!(
            FrameHeader::decode(&bad_magic).unwrap_err(),
            WireError::InvalidMagic(*b"NOPE")
        );

        let bad_ev = InputEvent::TouchMove {
            x_norm_bp: 10_001,
            y_norm_bp: 100,
        };
        assert!(matches!(
            bad_ev.encode(),
            Err(WireError::CoordOutOfRange { .. })
        ));
    }

    fn write_test_shm_frame(
        shm_path: &std::path::Path,
        disp_sock: &std::path::Path,
    ) -> (UnixStream, Vec<u8>) {
        let mut mock_sfb = UnixStream::connect(disp_sock).unwrap();
        let (w, h) = (64_u32, 64_u32);
        let bpr = w * 4;
        let payload_len = usize::try_from(bpr * h).unwrap();
        let mut pixels = vec![0_u8; payload_len];
        for px in pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[240, 120, 20, 255]);
        }
        let mut ring = vec![0_u8; XSIM_FRAME_SHM_HEADER_SIZE + 3 * 16_384];
        ring[0..4].copy_from_slice(&XSIM_FRAME_SHM_MAGIC.to_le_bytes());
        ring[4..8].copy_from_slice(&XSIM_FRAME_SHM_VERSION.to_le_bytes());
        ring[8..12].copy_from_slice(&64_u32.to_le_bytes());
        ring[12..16].copy_from_slice(&3_u32.to_le_bytes());
        ring[16..24].copy_from_slice(&16_384_u64.to_le_bytes());
        ring[64 + 16_384..64 + 16_384 + payload_len].copy_from_slice(&pixels);
        fs::write(shm_path, &ring).unwrap();

        let mut db = [0_u8; XSIM_FRAME_HEADER_SIZE];
        db[0..4].copy_from_slice(&XSIM_FRAME_MAGIC.to_le_bytes());
        db[4..8].copy_from_slice(&XSIM_FRAME_VERSION_SHM.to_le_bytes());
        db[8..12].copy_from_slice(&48_u32.to_le_bytes());
        db[12..16].copy_from_slice(&(XSIM_FRAME_FLAG_SHM_RING | (1 << 8)).to_le_bytes());
        db[16..24].copy_from_slice(&1_u64.to_le_bytes());
        db[24..28].copy_from_slice(&w.to_le_bytes());
        db[28..32].copy_from_slice(&h.to_le_bytes());
        db[32..36].copy_from_slice(&bpr.to_le_bytes());
        db[36..40].copy_from_slice(&XSIM_FRAME_BGRA.to_le_bytes());
        db[40..48].copy_from_slice(&u64::try_from(payload_len).unwrap().to_le_bytes());
        mock_sfb.write_all(&db).unwrap();
        mock_sfb.flush().unwrap();
        (mock_sfb, pixels)
    }

    fn verify_stream_endpoints(addr: std::net::SocketAddr) {
        let (h_head, h_body) = http_get(addr, "/health");
        assert!(h_head.starts_with("HTTP/1.1 200 OK"));
        let report: HealthReport = serde_json::from_slice(&h_body).unwrap();
        assert_eq!(report.transport.as_deref(), Some("shm_ring"));
        assert_eq!(report.shm_frames, 1);
        assert!(report.input_connected);

        let (p_head, p_body) = http_get(addr, "/screenshot.png");
        assert!(p_head.starts_with("HTTP/1.1 200 OK"));
        assert!(p_body.starts_with(b"\x89PNG\r\n\x1a\n"));

        for (path, expected_codec) in [
            ("/stream.xsf0?codec=mjpeg", VideoCodec::Mjpeg),
            ("/stream.xsf0?codec=h264", VideoCodec::AvccH264),
        ] {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            s.flush().unwrap();
            let mut br = BufReader::new(s);
            let mut line = String::new();
            loop {
                line.clear();
                br.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            let mut fhdr = [0_u8; FRAME_HEADER_LEN];
            br.read_exact(&mut fhdr).unwrap();
            let decoded = FrameHeader::decode(&fhdr).unwrap();
            assert_eq!(decoded.codec, expected_codec);
            let mut pay = vec![0_u8; usize::try_from(decoded.payload_len).unwrap()];
            br.read_exact(&mut pay).unwrap();
            assert_ne!(pay, [] as [u8; 0]);
        }
    }

    fn verify_ws_and_indigo(addr: std::net::SocketAddr, mock_indigo: &mut UnixStream) {
        let mut ws_sock = TcpStream::connect(addr).unwrap();
        ws_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            ws_sock,
            "GET /ws?video=mjpeg HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .unwrap();
        ws_sock.flush().unwrap();
        let mut ws_br = BufReader::new(ws_sock.try_clone().unwrap());
        let mut ws_headers = String::new();
        loop {
            let mut line = String::new();
            ws_br.read_line(&mut line).unwrap();
            ws_headers.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        assert!(ws_headers.contains("101 Switching Protocols"));
        assert!(ws_headers.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));

        let vid_ws = read_ws_frame(&mut ws_br, 1024 * 1024).unwrap();
        assert_eq!(vid_ws.opcode, WsOpcode::Binary);
        let xsf = FrameHeader::decode(&vid_ws.payload[..FRAME_HEADER_LEN]).unwrap();
        assert_eq!(xsf.codec, VideoCodec::Mjpeg);

        for raw_ev in [
            InputEvent::TouchDown {
                x_norm_bp: 5000,
                y_norm_bp: 4000,
            }
            .encode()
            .unwrap(),
            InputEvent::TouchUp {
                x_norm_bp: 5000,
                y_norm_bp: 4000,
            }
            .encode()
            .unwrap(),
        ] {
            let mask = [0xaa_u8, 0xbb, 0xcc, 0xdd];
            let mut frame = vec![0x82, 0x80 | 6];
            frame.extend_from_slice(&mask);
            for (i, b) in raw_ev.iter().enumerate() {
                frame.push(b ^ mask[i % 4]);
            }
            ws_sock.write_all(&frame).unwrap();
        }
        ws_sock.flush().unwrap();

        let mut indigo_buf = [0_u8; 2 * XSIM_INPUT_SIZE];
        mock_indigo.read_exact(&mut indigo_buf).unwrap();
        assert_eq!(
            u32::from_le_bytes(indigo_buf[0..4].try_into().unwrap()),
            XSIM_INPUT_MAGIC
        );
        assert_eq!(
            u32::from_le_bytes(
                indigo_buf[XSIM_INPUT_SIZE..XSIM_INPUT_SIZE + 4]
                    .try_into()
                    .unwrap()
            ),
            XSIM_INPUT_MAGIC
        );
    }

    #[test]
    fn end_to_end_serve_shm_png_streams_and_ws_indigo() {
        let root = PathBuf::from(format!("/tmp/xsim-serve-e2e-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).unwrap();

        let disp_sock = root.join("display.sock");
        let in_sock = root.join("input.sock");
        let shm_path = root.join("frames.shm");
        let cfg = ServeConfig {
            display_socket: disp_sock.clone(),
            input_socket: in_sock.clone(),
            shm_path: Some(shm_path.clone()),
            serve_socket: Some(root.join("serve.sock")),
            http_listen: Some("127.0.0.1:0".parse().unwrap()),
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            verbosity: LogVerbosity::Quiet,
        };
        let handle = ServeHandle::start(&cfg).unwrap();
        let addr = handle.bound_http_addr().unwrap();

        let mut mock_indigo = UnixStream::connect(&in_sock).unwrap();
        mock_indigo
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (_mock_sfb, _pixels) = write_test_shm_frame(&shm_path, &disp_sock);

        for _ in 0..40 {
            if handle.store().latest().is_some() && handle.input().is_connected() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        verify_stream_endpoints(addr);
        verify_ws_and_indigo(addr, &mut mock_indigo);

        let mut s_shut = TcpStream::connect(addr).unwrap();
        write!(
            s_shut,
            "POST /shutdown HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
        s_shut.flush().unwrap();
        handle.shutdown();
        fs::remove_dir_all(&root).ok();
    }
}
