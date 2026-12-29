//! Headless `serve-sim` AVCC `H.264` / `MJPEG` video, `Opus` audio, `PNG` capture, web hub, HTTP `MCP`, and binary `WebSocket` HID contract (ADR-0003).
//!
//! JSON `POST /input` taps and swipes use the oriented screenshot, as do MCP
//! tools. Binary HTTP and WebSocket touches use the raw framebuffer.
//! For text, `mode: "web"` edits the active field of the default `WebInspector`
//! target. Missing targets and non-editable fields return errors without
//! issuing HID or paste events. Clients can explicitly retry with `"auto"`
//! for native fields. Auto chooses between HID and verified clipboard paste.

pub mod a11y;
#[forbid(unsafe_code)]
pub mod audio;
#[forbid(unsafe_code)]
pub mod auth;
#[expect(
    unsafe_code,
    reason = "runtime dlopen codec FFI for NVENC, VA-API, OpenH264, Opus, and libjpeg"
)]
pub mod codec_ffi;
#[forbid(unsafe_code)]
pub mod config;
#[forbid(unsafe_code)]
pub mod encode;
#[forbid(unsafe_code)]
pub mod frame_store;
#[forbid(unsafe_code)]
pub mod host_ports;
#[forbid(unsafe_code)]
pub mod http;
#[forbid(unsafe_code)]
pub mod hub;
#[forbid(unsafe_code)]
pub mod ingest;
#[forbid(unsafe_code)]
pub mod input;
#[forbid(unsafe_code)]
pub mod jpeg;
#[forbid(unsafe_code)]
pub mod mcp;
#[forbid(unsafe_code)]
mod mdns_bridge;
mod mdns_publish;
mod mdns_records;
mod mdns_scm;
#[forbid(unsafe_code)]
pub mod net_proxy;
#[forbid(unsafe_code)]
pub mod opus_ogg;
#[forbid(unsafe_code)]
mod prefetch;
#[forbid(unsafe_code)]
pub mod server;
#[cfg(test)]
#[path = "../../xsim-runtime/src/test_support.rs"]
mod test_support;
pub mod web_inspector;
#[forbid(unsafe_code)]
pub mod websocket;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use frame_store::DisplayOrientation;

/// 4-byte wire magic identifying `serve-sim` frame headers.
pub const FRAME_MAGIC: [u8; 4] = *b"XSF0";
/// Fixed encoded byte size of [`FrameHeader`].
pub const FRAME_HEADER_LEN: usize = 25;
/// Upper bound per encoded video frame payload (`16 MiB`).
pub const MAX_FRAME_PAYLOAD_BYTES: u32 = 16 * 1024 * 1024;
/// Upper bound of normalized basis-point touch coordinates (`100.00%`).
pub const MAX_COORD_BASIS_POINTS: u16 = 10_000;
/// Maximum logical finger index (`0` primary, `1` secondary) for multi-touch gestures.
pub const MAX_FINGER_INDEX: u8 = 1;
/// Fixed encoded byte size of [`InputEvent`] frames.
pub const INPUT_FRAME_LEN: usize = 6;

/// Hardware button source codes matching `adapters/display/input_protocol.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u16)]
pub enum HardwareButton {
    Home = 0,
    Lock = 1,
    Ringer = 401,
    VolumeUp = 405,
    VolumeDown = 406,
}

impl HardwareButton {
    /// Wire integer code sent to `indigo-input-bridge`.
    #[must_use]
    pub const fn code(self) -> u16 {
        self as u16
    }

    /// Decode a wire integer button code into [`HardwareButton`].
    #[must_use]
    pub const fn from_code(code: u16) -> Option<Self> {
        match code {
            0 => Some(Self::Home),
            1 => Some(Self::Lock),
            401 => Some(Self::Ringer),
            405 => Some(Self::VolumeUp),
            406 => Some(Self::VolumeDown),
            _ => None,
        }
    }

    /// Dense array slot index (`0..5`) for button down/up state tracking.
    #[must_use]
    pub const fn slot_index(self) -> usize {
        match self {
            Self::Home => 0,
            Self::Lock => 1,
            Self::Ringer => 2,
            Self::VolumeUp => 3,
            Self::VolumeDown => 4,
        }
    }
}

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
    TouchDown {
        x_norm_bp: u16,
        y_norm_bp: u16,
    },
    TouchMove {
        x_norm_bp: u16,
        y_norm_bp: u16,
    },
    TouchUp {
        x_norm_bp: u16,
        y_norm_bp: u16,
    },
    HomeButton,
    KeyPress {
        hid_usage: u16,
        pressed: bool,
    },
    FingerTouchDown {
        finger: u8,
        x_norm_bp: u16,
        y_norm_bp: u16,
    },
    FingerTouchMove {
        finger: u8,
        x_norm_bp: u16,
        y_norm_bp: u16,
    },
    FingerTouchUp {
        finger: u8,
        x_norm_bp: u16,
        y_norm_bp: u16,
    },
    HardwareButton {
        button: HardwareButton,
        pressed: bool,
    },
    HardwareButtonTap {
        button: HardwareButton,
    },
    ScrollDelta {
        x_norm_bp: u16,
        y_norm_bp: u16,
        delta_quarter_lines: i8,
    },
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
    InvalidFinger(u8),
    UnknownButton(u16),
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
            Self::InvalidFinger(finger) => {
                write!(f, "finger index {finger} exceeds {MAX_FINGER_INDEX}")
            }
            Self::UnknownButton(code) => write!(f, "unknown hardware button code {code}"),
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
    /// Returns [`WireError::CoordOutOfRange`] or [`WireError::InvalidFinger`] on out-of-range fields.
    ///
    /// # Panics
    /// Panics only if internal cursor accounting fails to match `INPUT_FRAME_LEN`.
    pub fn encode(self) -> Result<[u8; INPUT_FRAME_LEN], WireError> {
        let (tag, meta, a, b) = encode_event_fields(self)?;
        let mut out = [0_u8; INPUT_FRAME_LEN];
        let mut cursor = 0_usize;
        write_bytes(&mut out, &mut cursor, &[tag, meta]);
        write_bytes(&mut out, &mut cursor, &a.to_be_bytes());
        write_bytes(&mut out, &mut cursor, &b.to_be_bytes());
        assert_eq!(cursor, INPUT_FRAME_LEN);
        Ok(out)
    }

    /// Decode a 6-byte binary WebSocket input event payload.
    ///
    /// # Errors
    /// Returns [`WireError`] on invalid length, unknown tag/button/finger, or out-of-range coordinates.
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
        let meta = *bytes.get(1).ok_or(WireError::BadLength {
            expected: INPUT_FRAME_LEN,
            actual: bytes.len(),
        })?;
        let a = u16::from_be_bytes(read_array2(bytes, 2)?);
        let b = u16::from_be_bytes(read_array2(bytes, 4)?);
        decode_event_fields(tag, meta, a, b)
    }
}

fn encode_event_fields(ev: InputEvent) -> Result<(u8, u8, u16, u16), WireError> {
    match ev {
        InputEvent::TouchDown {
            x_norm_bp,
            y_norm_bp,
        } => {
            check_coords(x_norm_bp, y_norm_bp)?;
            Ok((1_u8, 0, x_norm_bp, y_norm_bp))
        }
        InputEvent::TouchMove {
            x_norm_bp,
            y_norm_bp,
        } => {
            check_coords(x_norm_bp, y_norm_bp)?;
            Ok((2_u8, 0, x_norm_bp, y_norm_bp))
        }
        InputEvent::TouchUp {
            x_norm_bp,
            y_norm_bp,
        } => {
            check_coords(x_norm_bp, y_norm_bp)?;
            Ok((3_u8, 0, x_norm_bp, y_norm_bp))
        }
        InputEvent::HomeButton => Ok((4_u8, 0, 0, 0)),
        InputEvent::KeyPress { hid_usage, pressed } => Ok((5_u8, 0, hid_usage, u16::from(pressed))),
        InputEvent::FingerTouchDown {
            finger,
            x_norm_bp,
            y_norm_bp,
        } => encode_finger_fields(6_u8, finger, x_norm_bp, y_norm_bp),
        InputEvent::FingerTouchMove {
            finger,
            x_norm_bp,
            y_norm_bp,
        } => encode_finger_fields(7_u8, finger, x_norm_bp, y_norm_bp),
        InputEvent::FingerTouchUp {
            finger,
            x_norm_bp,
            y_norm_bp,
        } => encode_finger_fields(8_u8, finger, x_norm_bp, y_norm_bp),
        InputEvent::HardwareButton { button, pressed } => {
            Ok((9_u8, u8::from(pressed), button.code(), 0))
        }
        InputEvent::HardwareButtonTap { button } => Ok((10_u8, 0, button.code(), 0)),
        InputEvent::ScrollDelta {
            x_norm_bp,
            y_norm_bp,
            delta_quarter_lines,
        } => {
            check_coords(x_norm_bp, y_norm_bp)?;
            Ok((
                11_u8,
                delta_quarter_lines.to_be_bytes()[0],
                x_norm_bp,
                y_norm_bp,
            ))
        }
    }
}

fn encode_finger_fields(
    tag: u8,
    finger: u8,
    x_norm_bp: u16,
    y_norm_bp: u16,
) -> Result<(u8, u8, u16, u16), WireError> {
    check_finger(finger)?;
    check_coords(x_norm_bp, y_norm_bp)?;
    Ok((tag, finger, x_norm_bp, y_norm_bp))
}

fn decode_event_fields(tag: u8, meta: u8, a: u16, b: u16) -> Result<InputEvent, WireError> {
    match tag {
        1..=3 => {
            check_coords(a, b)?;
            Ok(match tag {
                1 => InputEvent::TouchDown {
                    x_norm_bp: a,
                    y_norm_bp: b,
                },
                2 => InputEvent::TouchMove {
                    x_norm_bp: a,
                    y_norm_bp: b,
                },
                _ => InputEvent::TouchUp {
                    x_norm_bp: a,
                    y_norm_bp: b,
                },
            })
        }
        4 => Ok(InputEvent::HomeButton),
        5 => Ok(InputEvent::KeyPress {
            hid_usage: a,
            pressed: b != 0,
        }),
        6..=8 => {
            check_finger(meta)?;
            check_coords(a, b)?;
            Ok(match tag {
                6 => InputEvent::FingerTouchDown {
                    finger: meta,
                    x_norm_bp: a,
                    y_norm_bp: b,
                },
                7 => InputEvent::FingerTouchMove {
                    finger: meta,
                    x_norm_bp: a,
                    y_norm_bp: b,
                },
                _ => InputEvent::FingerTouchUp {
                    finger: meta,
                    x_norm_bp: a,
                    y_norm_bp: b,
                },
            })
        }
        9 => Ok(InputEvent::HardwareButton {
            button: HardwareButton::from_code(a).ok_or(WireError::UnknownButton(a))?,
            pressed: meta != 0,
        }),
        10 => Ok(InputEvent::HardwareButtonTap {
            button: HardwareButton::from_code(a).ok_or(WireError::UnknownButton(a))?,
        }),
        11 => {
            check_coords(a, b)?;
            Ok(InputEvent::ScrollDelta {
                x_norm_bp: a,
                y_norm_bp: b,
                delta_quarter_lines: i8::from_be_bytes([meta]),
            })
        }
        other => Err(WireError::UnknownInputTag(other)),
    }
}

fn check_finger(finger: u8) -> Result<(), WireError> {
    if finger > MAX_FINGER_INDEX {
        return Err(WireError::InvalidFinger(finger));
    }
    Ok(())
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

    use super::config::{AudioBackendKind, LogVerbosity, ServeConfig};
    use super::frame_store::HealthReport;
    use super::ingest::{
        XSIM_FRAME_BGRA, XSIM_FRAME_FLAG_SHM_RING, XSIM_FRAME_HEADER_SIZE, XSIM_FRAME_MAGIC,
        XSIM_FRAME_SHM_HEADER_SIZE, XSIM_FRAME_SHM_MAGIC, XSIM_FRAME_SHM_VERSION,
        XSIM_FRAME_VERSION_SHM,
    };
    use super::input::{XSIM_INPUT_MAGIC, XSIM_INPUT_SIZE};
    use super::server::ServeHandle;
    use super::test_support::make_executable;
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
            InputEvent::FingerTouchDown {
                finger: 1,
                x_norm_bp: 3000,
                y_norm_bp: 4000,
            },
            InputEvent::FingerTouchMove {
                finger: 1,
                x_norm_bp: 3200,
                y_norm_bp: 4200,
            },
            InputEvent::FingerTouchUp {
                finger: 1,
                x_norm_bp: 3200,
                y_norm_bp: 4200,
            },
            InputEvent::HardwareButton {
                button: HardwareButton::VolumeUp,
                pressed: true,
            },
            InputEvent::HardwareButtonTap {
                button: HardwareButton::Lock,
            },
            InputEvent::ScrollDelta {
                x_norm_bp: 5000,
                y_norm_bp: 5000,
                delta_quarter_lines: -8,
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
        assert!(matches!(
            InputEvent::FingerTouchDown {
                finger: 2,
                x_norm_bp: 100,
                y_norm_bp: 100
            }
            .encode(),
            Err(WireError::InvalidFinger(2))
        ));
        assert_eq!(
            InputEvent::decode(&[9, 1, 0x03, 0xe7, 0, 0]).unwrap_err(),
            WireError::UnknownButton(999)
        );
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
        // Publish the matching XSFR sequence, slot and geometry before the doorbell.
        ring[24..32].copy_from_slice(&db[16..24]);
        ring[32..36].copy_from_slice(&1_u32.to_le_bytes());
        ring[36..60].copy_from_slice(&db[24..48]);
        fs::write(shm_path, &ring).unwrap();
        mock_sfb.write_all(&db).unwrap();
        mock_sfb.flush().unwrap();
        (mock_sfb, pixels)
    }

    fn verify_stream_endpoints(addr: std::net::SocketAddr) {
        let (h_head, h_body) = http_get(addr, "/health");
        assert!(h_head.starts_with("HTTP/1.1 200 OK"));
        let h_text = String::from_utf8_lossy(&h_body);
        assert!(!h_text.contains("frame_black_"));
        let report: HealthReport = serde_json::from_slice(&h_body).unwrap();
        assert_eq!(report.transport.as_deref(), Some("shm_ring"));
        assert_eq!(report.shm_frames, 1);
        assert!(report.input_connected);

        let (stats_head, stats_body) = http_get(addr, "/health?frame_stats=1");
        assert!(stats_head.starts_with("HTTP/1.1 200 OK"));
        let stats_val: serde_json::Value = serde_json::from_slice(&stats_body).unwrap();
        assert_eq!(stats_val["frame_black_top_pct"], 0);
        assert_eq!(stats_val["frame_black_bottom_pct"], 0);
        assert_eq!(stats_val["frame_black_corners_pct"], 0);
        assert_eq!(stats_val["frame_black_edge_max_pct"], 0);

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
            prefetch_dyld_dir: None,
            http_listen: Some("127.0.0.1:0".parse().unwrap()),
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            verbosity: LogVerbosity::Quiet,
            a11y_socket: None,
            audio_socket: None,
            webinspector_socket: None,
            mdns_socket: None,
            audio_backend: AudioBackendKind::Auto,
            control: None,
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

    fn http_post_raw(addr: std::net::SocketAddr, path: &str, body: &[u8]) -> (String, Vec<u8>) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        s.write_all(body).unwrap();
        s.flush().unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8(raw[..split].to_vec()).unwrap();
        (head, raw[split + 4..].to_vec())
    }

    #[test]
    fn control_and_clipboard_endpoints_report_unconfigured_and_proxy_when_configured() {
        let root = PathBuf::from(format!("/tmp/xsim-serve-ctrl-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).unwrap();

        let mock_bin = root.join("mock-xsim.sh");
        let clip_file = root.join("clip.txt");
        let log_file = root.join("calls.log");
        let script = format!(
            "#!/bin/sh\nprintf 'XSIM_STATE_DIR=%s XSIM_RUNTIMES_DIR=%s %s\\n' \"$XSIM_STATE_DIR\" \"$XSIM_RUNTIMES_DIR\" \"$*\" >> {log}\ncase \"$*\" in\n  *pbpaste*) cat {clip} 2>/dev/null || true ;;\n  *pbcopy*) cat > {clip} ;;\n  *) exit 0 ;;\nesac\n",
            log = log_file.display(),
            clip = clip_file.display()
        );
        fs::write(&mock_bin, script).unwrap();
        make_executable(&mock_bin).unwrap();

        let cfg = ServeConfig {
            display_socket: root.join("display.sock"),
            input_socket: root.join("input.sock"),
            shm_path: Some(root.join("frames.shm")),
            serve_socket: None,
            prefetch_dyld_dir: None,
            http_listen: Some("127.0.0.1:0".parse().unwrap()),
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            verbosity: LogVerbosity::Quiet,
            a11y_socket: None,
            audio_socket: None,
            webinspector_socket: None,
            mdns_socket: None,
            audio_backend: AudioBackendKind::Auto,
            control: Some(config::SimctlControlConfig {
                simctl_bin: mock_bin,
                udid: "11111111-1111-1111-1111-111111111111".to_owned(),
                state_dir: root.join("state"),
                runtimes_dir: root.join("runtimes"),
                engine: "podman".to_owned(),
            }),
        };
        let handle = ServeHandle::start(&cfg).unwrap();
        let addr = handle.bound_http_addr().unwrap();

        let (shake_hdr, _) = http_post_raw(addr, "/control/shake", &[]);
        assert!(shake_hdr.contains("200 OK"), "shake={shake_hdr}");
        let (bad_rot_hdr, _) = http_post_raw(addr, "/control/orientation", b"upside-invalid");
        assert!(bad_rot_hdr.contains("400 Bad Request"));
        let (rot_hdr, _) = http_post_raw(addr, "/control/orientation", b"landscape-left");
        assert!(rot_hdr.contains("200 OK"));
        let (cp_post_hdr, _) = http_post_raw(addr, "/clipboard", "hello ios\n\u{2713}".as_bytes());
        assert!(cp_post_hdr.contains("200 OK"));
        let (cp_get_hdr, cp_body) = http_get(addr, "/clipboard");
        assert!(cp_get_hdr.contains("200 OK"));
        assert_eq!(String::from_utf8(cp_body).unwrap(), "hello ios\n\u{2713}");

        let logged = fs::read_to_string(&log_file).unwrap();
        let expected_env = format!(
            "XSIM_STATE_DIR={} XSIM_RUNTIMES_DIR={} --engine podman simctl ",
            root.join("state").display(),
            root.join("runtimes").display()
        );
        assert!(logged.lines().all(|line| line.starts_with(&expected_env)));
        assert!(
            logged.contains("--engine podman simctl ui 11111111-1111-1111-1111-111111111111 shake")
        );
        assert!(
            logged.contains("--engine podman simctl ui 11111111-1111-1111-1111-111111111111 orientation landscape-left")
        );

        handle.shutdown();
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn serves_health_and_live_audio_pcm_over_http() {
        let root = PathBuf::from(format!("/tmp/xsim-serve-audio-http-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).unwrap();
        let audio_sock = root.join("audio.sock");

        let cfg = ServeConfig {
            display_socket: root.join("display.sock"),
            input_socket: root.join("input.sock"),
            shm_path: Some(root.join("frames.shm")),
            serve_socket: None,
            prefetch_dyld_dir: None,
            http_listen: Some("127.0.0.1:0".parse().unwrap()),
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            verbosity: LogVerbosity::Quiet,
            a11y_socket: None,
            audio_socket: Some(audio_sock.clone()),
            webinspector_socket: None,
            mdns_socket: None,
            audio_backend: AudioBackendKind::Null,
            control: None,
        };
        let handle = ServeHandle::start(&cfg).unwrap();
        let addr = handle.bound_http_addr().unwrap();

        let mut audio_client = UnixStream::connect(&audio_sock).unwrap();
        let mut hdr = [0_u8; 16];
        hdr[0..4].copy_from_slice(b"XSA0");
        hdr[4..8].copy_from_slice(&1_u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&48_000_u32.to_le_bytes());
        hdr[12..14].copy_from_slice(&2_u16.to_le_bytes());
        hdr[14..16].copy_from_slice(&1_u16.to_le_bytes());
        audio_client.write_all(&hdr).unwrap();
        audio_client.flush().unwrap();

        // Start GET /audio.pcm subscriber before sending PCM chunk.
        let mut pcm_http = TcpStream::connect(addr).unwrap();
        pcm_http
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(
            pcm_http,
            "GET /audio.pcm HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        pcm_http.flush().unwrap();
        thread::sleep(Duration::from_millis(50));

        let payload = vec![0x2A_u8; 4096];
        audio_client.write_all(&4096_u32.to_le_bytes()).unwrap();
        audio_client.write_all(&payload).unwrap();
        audio_client.flush().unwrap();
        thread::sleep(Duration::from_millis(50));

        let (_, h_body) = http_get(addr, "/health");
        let report: HealthReport = serde_json::from_slice(&h_body).unwrap();
        assert!(report.audio_connected);
        assert_eq!(report.audio_frames_received, 1);
        assert_eq!(report.audio_backend.as_deref(), Some("null"));

        let mut pcm_reader = BufReader::new(pcm_http);
        let mut line = String::new();
        loop {
            line.clear();
            let n = pcm_reader.read_line(&mut line).unwrap();
            if n == 0 || line == "\r\n" {
                break;
            }
        }
        let mut got_pcm = vec![0_u8; 4096];
        pcm_reader.read_exact(&mut got_pcm).unwrap();
        assert_eq!(got_pcm, payload);

        drop(audio_client);
        handle.shutdown();
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn unix_socket_supports_http_keep_alive_and_instant_accept() {
        let root = PathBuf::from(format!("/tmp/xsim-serve-keepalive-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).unwrap();
        let (in_sock, serve_sock) = (root.join("input.sock"), root.join("serve.sock"));
        let cfg = ServeConfig {
            display_socket: root.join("display.sock"),
            input_socket: in_sock.clone(),
            shm_path: Some(root.join("frames.shm")),
            serve_socket: Some(serve_sock.clone()),
            prefetch_dyld_dir: None,
            http_listen: None,
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            verbosity: LogVerbosity::Quiet,
            a11y_socket: None,
            audio_socket: None,
            webinspector_socket: None,
            mdns_socket: None,
            audio_backend: AudioBackendKind::Auto,
            control: None,
        };
        let handle = ServeHandle::start(&cfg).unwrap();
        let mut indigo = UnixStream::connect(&in_sock).unwrap();
        indigo
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        while !handle.input().is_connected() {
            thread::sleep(Duration::from_millis(1));
        }

        let mut conn = UnixStream::connect(&serve_sock).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let t0 = std::time::Instant::now();
        for ev in [
            InputEvent::TouchDown {
                x_norm_bp: 5000,
                y_norm_bp: 5000,
            },
            InputEvent::TouchUp {
                x_norm_bp: 5000,
                y_norm_bp: 5000,
            },
        ] {
            let body = post_keep_alive_input(&mut conn, &mut reader, ev);
            assert!(body.contains("\"forwarded\":1"), "body={body}");
        }
        write!(
            conn,
            "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        conn.flush().unwrap();
        let health_body = read_keep_alive_http_body(&mut reader);
        assert!(
            health_body.contains("\"input_connected\":true"),
            "{health_body}"
        );
        assert!(t0.elapsed() < Duration::from_secs(1));

        let mut indigo_buf = [0_u8; 96];
        indigo.read_exact(&mut indigo_buf).unwrap();
        drop(reader);
        drop(conn);
        drop(indigo);
        handle.shutdown();
        fs::remove_dir_all(&root).ok();
    }

    fn post_keep_alive_input<R: Read>(
        conn: &mut UnixStream,
        reader: &mut BufReader<R>,
        ev: InputEvent,
    ) -> String {
        let payload = ev.encode().unwrap();
        write!(
            conn,
            "POST /input HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            payload.len()
        )
        .unwrap();
        conn.write_all(&payload).unwrap();
        conn.flush().unwrap();
        read_keep_alive_http_body(reader)
    }

    fn read_keep_alive_http_body<R: Read>(reader: &mut BufReader<R>) -> String {
        let mut line = String::new();
        let mut content_len = 0_usize;
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0);
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.trim().split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                content_len = v.trim().parse::<usize>().unwrap();
            }
        }
        let mut body = vec![0_u8; content_len];
        reader.read_exact(&mut body).unwrap();
        String::from_utf8(body).unwrap()
    }

    fn control_cfg(root: &std::path::Path, mock: Option<PathBuf>) -> ServeConfig {
        ServeConfig {
            display_socket: root.join("display.sock"),
            input_socket: root.join("input.sock"),
            shm_path: Some(root.join("frames.shm")),
            serve_socket: None,
            prefetch_dyld_dir: None,
            http_listen: Some("127.0.0.1:0".parse().unwrap()),
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            verbosity: LogVerbosity::Quiet,
            a11y_socket: None,
            audio_socket: None,
            webinspector_socket: None,
            mdns_socket: None,
            audio_backend: AudioBackendKind::Auto,
            control: mock.map(|simctl_bin| config::SimctlControlConfig {
                simctl_bin,
                udid: "33333333-3333-3333-3333-333333333333".to_owned(),
                state_dir: root.join("state"),
                runtimes_dir: root.join("runtimes"),
                engine: "podman".to_owned(),
            }),
        }
    }

    #[test]
    fn foreground_route_reports_app_home_errors_and_unconfigured() {
        let root = PathBuf::from(format!("/tmp/xsim-serve-fg-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).unwrap();

        let unconfigured = ServeHandle::start(&control_cfg(&root, None)).unwrap();
        let (hdr, body) = http_get(unconfigured.bound_http_addr().unwrap(), "/foreground");
        assert!(hdr.contains("501 Not Implemented"), "{hdr}");
        assert_eq!(body, br#"{"error":"control_unconfigured"}"#);
        unconfigured.shutdown();

        let mock = root.join("mock-xsim.sh");
        let log = root.join("calls.log");
        let script = format!(
            "#!/bin/sh\nprintf 'XSIM_STATE_DIR=%s XSIM_RUNTIMES_DIR=%s %s\\n' \"$XSIM_STATE_DIR\" \"$XSIM_RUNTIMES_DIR\" \"$*\" >> {log}\ncat {out} 2>/dev/null\nexit $(cat {rc} 2>/dev/null || echo 0)\n",
            log = log.display(),
            out = root.join("fg.out").display(),
            rc = root.join("fg.rc").display()
        );
        fs::write(&mock, script).unwrap();
        make_executable(&mock).unwrap();
        let handle = ServeHandle::start(&control_cfg(&root, Some(mock))).unwrap();
        let addr = handle.bound_http_addr().unwrap();

        fs::write(
            root.join("fg.out"),
            r#"{"bundleId":"com.apple.mobilesafari","pid":4242}"#,
        )
        .unwrap();
        let (hdr, body) = http_get(addr, "/foreground");
        assert!(
            hdr.contains("200 OK") && hdr.contains("application/json"),
            "{hdr}"
        );
        assert_eq!(body, br#"{"bundleId":"com.apple.mobilesafari","pid":4242}"#);

        fs::write(root.join("fg.out"), "null\n").unwrap();
        let (hdr, body) = http_get(addr, "/foreground");
        assert!(hdr.contains("200 OK"), "{hdr}");
        assert_eq!(body, br#"{"bundleId":null}"#);

        fs::write(root.join("fg.out"), "<<garbage>>").unwrap();
        let (hdr, body) = http_get(addr, "/foreground");
        assert!(hdr.contains("502 Bad Gateway"), "{hdr}");
        assert_eq!(body, br#"{"error":"invalid_foreground_response"}"#);

        fs::write(root.join("fg.out"), "").unwrap();
        fs::write(root.join("fg.rc"), "7").unwrap();
        let (hdr, body) = http_get(addr, "/foreground");
        assert!(hdr.contains("502 Bad Gateway"), "{hdr}");
        assert_eq!(body, br#"{"error":"simctl_failed"}"#);

        let logged = fs::read_to_string(&log).unwrap();
        let expected = format!(
            "XSIM_STATE_DIR={} XSIM_RUNTIMES_DIR={} --engine podman internal frontmost 33333333-3333-3333-3333-333333333333",
            root.join("state").display(),
            root.join("runtimes").display()
        );
        assert!(logged.lines().all(|line| line == expected), "{logged}");
        handle.shutdown();
        fs::remove_dir_all(&root).ok();
    }

    fn http_status_and_body(addr: std::net::SocketAddr, request: &str) -> (String, Vec<u8>) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (
            String::from_utf8(raw[..split].to_vec()).unwrap(),
            raw[split + 4..].to_vec(),
        )
    }

    #[test]
    fn keyframe_route_and_invalid_fps_are_rejected_before_streaming() {
        let root = PathBuf::from(format!("/tmp/xsim-serve-kf-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).unwrap();
        let handle = ServeHandle::start(&control_cfg(&root, None)).unwrap();
        let addr = handle.bound_http_addr().unwrap();

        let (hdr, body) = http_post_raw(addr, "/control/keyframe", &[]);
        assert!(hdr.contains("200 OK"), "{hdr}");
        assert_eq!(body, br#"{"ok":true}"#);
        assert_eq!(handle.store().keyframe_gen(), 1);

        for bad in ["0", "241", "abc", "-5", ""] {
            let (hdr, body) = http_get(addr, &format!("/stream.xsf0?codec=h264&fps={bad}"));
            assert!(hdr.contains("400 Bad Request"), "fps={bad}: {hdr}");
            assert_eq!(body, br#"{"error":"invalid_fps"}"#);
            let req = format!(
                "GET /ws?video=h264&fps={bad} HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            let (hdr, body) = http_status_and_body(addr, &req);
            assert!(hdr.contains("400 Bad Request"), "ws fps={bad}: {hdr}");
            assert_eq!(body, br#"{"error":"invalid_fps"}"#);
        }
        handle.shutdown();
        fs::remove_dir_all(&root).ok();
    }

    fn avcc_nal_types(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 4 < payload.len() {
            let len =
                usize::try_from(u32::from_be_bytes(payload[i..i + 4].try_into().unwrap())).unwrap();
            out.push(payload[i + 4] & 0x1f);
            i += 4 + len;
        }
        out
    }

    fn read_xsf0_packet(br: &mut BufReader<TcpStream>) -> Vec<u8> {
        let mut fhdr = [0_u8; FRAME_HEADER_LEN];
        br.read_exact(&mut fhdr).unwrap();
        let decoded = FrameHeader::decode(&fhdr).unwrap();
        let mut pay = vec![0_u8; usize::try_from(decoded.payload_len).unwrap()];
        br.read_exact(&mut pay).unwrap();
        pay
    }

    #[test]
    fn post_keyframe_forces_idr_on_static_screen_h264_stream() {
        let root = PathBuf::from(format!("/tmp/xsim-serve-kfidr-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).unwrap();
        let cfg = control_cfg(&root, None);
        let handle = ServeHandle::start(&cfg).unwrap();
        let addr = handle.bound_http_addr().unwrap();
        let (_sfb, _pixels) =
            write_test_shm_frame(&root.join("frames.shm"), &root.join("display.sock"));
        for _ in 0..100 {
            if handle.store().latest().is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET /stream.xsf0?codec=h264&fps=30 HTTP/1.1\r\nHost: x\r\n\r\n"
        )
        .unwrap();
        let mut br = BufReader::new(s);
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            br.read_line(&mut line).unwrap();
        }
        let first = read_xsf0_packet(&mut br);
        assert!(
            avcc_nal_types(&first).contains(&5),
            "first packet must be IDR"
        );

        // Static screen: no new frames are published, yet a keyframe request yields a fresh IDR.
        let (hdr, _) = http_post_raw(addr, "/control/keyframe", &[]);
        assert!(hdr.contains("200 OK"));
        let forced = read_xsf0_packet(&mut br);
        let types = avcc_nal_types(&forced);
        assert!(types.contains(&5), "forced packet NAL types {types:?}");
        handle.shutdown();
        fs::remove_dir_all(&root).ok();
    }

    fn make_solid_frame(seq: u64) -> frame_store::RawFrame {
        use frame_store::{FrameTransport, RawFrame};

        RawFrame {
            seq,
            width: 32,
            height: 32,
            bytes_per_row: 128,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: std::time::Instant::now(),
            pixels: std::sync::Arc::from(vec![u8::try_from(seq % 251).unwrap(); 128 * 32]),
        }
    }

    #[test]
    fn stream_fps_query_caps_emitted_frames_below_source_rate() {
        let root = PathBuf::from(format!("/tmp/xsim-serve-pace-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).unwrap();
        let handle = ServeHandle::start(&control_cfg(&root, None)).unwrap();
        let addr = handle.bound_http_addr().unwrap();
        let store = handle.store();
        store.publish(make_solid_frame(1), 1);
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        write!(
            s,
            "GET /stream.xsf0?codec=mjpeg&fps=20 HTTP/1.1\r\nHost: x\r\n\r\n"
        )
        .unwrap();
        // ~125 Hz source for 1.5 s.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_c = std::sync::Arc::clone(&stop);
        let store_c = handle.store();
        let producer = thread::spawn(move || {
            let mut seq = 2_u64;
            while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                store_c.publish(make_solid_frame(seq), 1);
                seq += 1;
                thread::sleep(Duration::from_millis(8));
            }
        });
        let started = std::time::Instant::now();
        let mut raw = Vec::new();
        let mut buf = vec![0_u8; 65_536];
        while started.elapsed() < Duration::from_millis(1500) {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(_) => {}
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        producer.join().unwrap();
        let body_start = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let mut off = body_start;
        let mut packets = 0_u32;
        while off + FRAME_HEADER_LEN <= raw.len() {
            let hdr = FrameHeader::decode(&raw[off..off + FRAME_HEADER_LEN]).unwrap();
            off += FRAME_HEADER_LEN + usize::try_from(hdr.payload_len).unwrap();
            if off <= raw.len() {
                packets += 1;
            }
        }
        // 20 fps over 1.5 s = 30 frames (+ first immediate frame); an unpaced stream would emit ~180.
        assert!((12..=34).contains(&packets), "emitted {packets} packets");
        handle.shutdown();
        fs::remove_dir_all(&root).ok();
    }
}
