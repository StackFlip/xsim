//! Pure-Rust `Ogg/Opus` container muxer (`RFC 3533` + `RFC 7845`) backed by `codec_ffi::opus`.

pub use crate::codec_ffi::opus::OPUS_FRAME_SAMPLES;
use crate::codec_ffi::opus::OpusEncoder;

/// Check whether `libopus.so.0` is loadable on the current host.
#[must_use]
pub fn opus_available() -> bool {
    OpusEncoder::try_new().is_ok()
}

const OGG_PAGE_HEADER_LEN: usize = 27;
const OPUS_PRE_SKIP: u16 = 312;

/// Stateful `48 kHz` stereo `f32le` PCM -> `Ogg/Opus` streaming encoder (`audio/ogg; codecs=opus`).
pub struct OggOpusStreamer {
    encoder: OpusEncoder,
    pcm_carry: Vec<f32>,
    serial: u32,
    page_seq: u32,
    granule_pos: u64,
    headers_sent: bool,
}

impl std::fmt::Debug for OggOpusStreamer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OggOpusStreamer")
            .field("serial", &self.serial)
            .field("page_seq", &self.page_seq)
            .field("granule_pos", &self.granule_pos)
            .field("headers_sent", &self.headers_sent)
            .finish_non_exhaustive()
    }
}

impl OggOpusStreamer {
    /// Create a new `Ogg/Opus` stream encoder backed by `libopus.so.0`.
    ///
    /// # Errors
    /// Returns an error if `libopus.so.0` cannot be loaded or initialized.
    pub fn try_new(serial: u32) -> Result<Self, String> {
        let encoder = OpusEncoder::try_new()?;
        Ok(Self {
            encoder,
            pcm_carry: Vec::with_capacity(OPUS_FRAME_SAMPLES * 2),
            serial,
            page_seq: 0,
            granule_pos: 0,
            headers_sent: false,
        })
    }

    /// Return the mandatory `OpusHead` + `OpusTags` initial Ogg pages once.
    #[must_use]
    pub fn take_stream_headers(&mut self) -> Vec<u8> {
        if self.headers_sent {
            return Vec::new();
        }
        self.headers_sent = true;
        let mut out = self.encode_ogg_page(0x02, 0, &build_opus_head());
        out.extend_from_slice(&self.encode_ogg_page(0x00, 0, &build_opus_tags()));
        out
    }

    /// Push little-endian `f32` stereo PCM bytes and return zero or more Ogg/Opus pages.
    ///
    /// # Errors
    /// Returns an error if `libopus` encoding fails.
    pub fn push_f32le_pcm(&mut self, pcm_bytes: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = self.take_stream_headers();
        for &chunk in pcm_bytes.as_chunks::<4>().0 {
            self.pcm_carry.push(f32::from_le_bytes(chunk));
        }
        let samples_per_pkt = OPUS_FRAME_SAMPLES * 2;
        while self.pcm_carry.len() >= samples_per_pkt {
            let drain_end = samples_per_pkt;
            let frame_samples: Vec<f32> = self.pcm_carry.drain(..drain_end).collect();
            let pkt = self.encoder.encode_frame_f32(&frame_samples)?;
            self.granule_pos = self
                .granule_pos
                .saturating_add(u64::try_from(OPUS_FRAME_SAMPLES).unwrap_or(960));
            let page = self.encode_ogg_page(0x00, self.granule_pos, &pkt);
            out.extend_from_slice(&page);
        }
        Ok(out)
    }

    fn encode_ogg_page(&mut self, header_type: u8, granule: u64, packet: &[u8]) -> Vec<u8> {
        let mut lace = Vec::with_capacity(packet.len() / 255 + 2);
        let mut rem = packet.len();
        while rem >= 255 {
            lace.push(255);
            rem -= 255;
        }
        lace.push(u8::try_from(rem).unwrap_or(0));

        let mut page = Vec::with_capacity(OGG_PAGE_HEADER_LEN + lace.len() + packet.len());
        page.extend_from_slice(b"OggS");
        page.push(0); // stream_structure_version
        page.push(header_type);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.page_seq.to_le_bytes());
        page.extend_from_slice(&0_u32.to_le_bytes()); // CRC placeholder at 22..26
        page.push(u8::try_from(lace.len()).unwrap_or(1));
        page.extend_from_slice(&lace);
        page.extend_from_slice(packet);

        let crc = ogg_crc32(&page);
        if let Some(crc_slot) = page.get_mut(22..26) {
            crc_slot.copy_from_slice(&crc.to_le_bytes());
        }
        self.page_seq = self.page_seq.wrapping_add(1);
        page
    }
}

fn build_opus_head() -> [u8; 19] {
    let mut head = [0_u8; 19];
    head[0..8].copy_from_slice(b"OpusHead");
    head[8] = 1; // version
    head[9] = 2; // channels
    head[10..12].copy_from_slice(&OPUS_PRE_SKIP.to_le_bytes());
    head[12..16].copy_from_slice(&48_000_u32.to_le_bytes());
    head
}

fn build_opus_tags() -> Vec<u8> {
    let vendor = b"xsim-serve";
    let mut tags = Vec::with_capacity(16 + vendor.len());
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&u32::try_from(vendor.len()).unwrap_or(0).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&0_u32.to_le_bytes());
    tags
}

fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0_u32;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04c1_1db7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_48khz_stereo_pcm_into_valid_ogg_opus_pages() {
        let mut streamer = OggOpusStreamer::try_new(0x1234_5678).expect("libopus available");
        let mut pcm = Vec::with_capacity(OPUS_FRAME_SAMPLES * 2 * 4);
        for i in 0..(OPUS_FRAME_SAMPLES * 2) {
            let sample = if i % 2 == 0 { 0.15_f32 } else { -0.15_f32 };
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let ogg = streamer.push_f32le_pcm(&pcm).expect("encode opus");
        assert!(ogg.starts_with(b"OggS"));
        assert!(ogg.windows(8).any(|w| w == b"OpusHead"));
        assert!(ogg.windows(8).any(|w| w == b"OpusTags"));
        // Two header pages + one audio page -> at least three OggS captures.
        let page_count = ogg.windows(4).filter(|w| *w == b"OggS").count();
        assert_eq!(page_count, 3);
    }
}
