#![forbid(unsafe_code)]
//! Headless `serve-sim` AVCC H.264 / MJPEG video and binary WebSocket HID wire contract (ADR-0003).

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
    use super::*;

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
}
