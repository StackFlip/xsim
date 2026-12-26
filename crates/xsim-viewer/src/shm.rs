//! Lock-free `XSFR` `frames.shm` triple-buffered shared-memory reader for `xsim-viewer`.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use xsim_serve::ingest::{
    XSIM_FRAME_BGRA, XSIM_FRAME_MAX_BYTES, XSIM_FRAME_MAX_DIMENSION, XSIM_FRAME_RGBA,
    XSIM_FRAME_SHM_HEADER_SIZE, XSIM_FRAME_SHM_MAGIC, XSIM_FRAME_SHM_VERSION,
};

/// Pixel format tags exposed in `frames.shm` (`XSFR` headers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8888,
    Rgba8888,
}

impl PixelFormat {
    /// Decode a `FourCC` pixel format (`BGRA` or `RGBA`).
    ///
    /// # Errors
    /// Returns an error string for unsupported pixel format tags.
    pub fn from_fourcc(fourcc: u32) -> Result<Self, String> {
        match fourcc {
            XSIM_FRAME_BGRA => Ok(Self::Bgra8888),
            XSIM_FRAME_RGBA => Ok(Self::Rgba8888),
            other => Err(format!("unsupported XSFR pixel_format=0x{other:08x}")),
        }
    }

    fn decode(fourcc: u32) -> Result<Self, String> {
        Self::from_fourcc(fourcc)
    }
}

/// Validated metadata for the latest frame present in `frames.shm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShmFrameMeta {
    pub sequence: u64,
    pub slot: u32,
    pub slot_count: u32,
    pub slot_capacity: u64,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    pub pixel_format: PixelFormat,
    pub payload_bytes: usize,
    pub display_id: u32,
}

impl ShmFrameMeta {
    /// Decode and validate a 64-byte little-endian `XSFR` header.
    ///
    /// # Errors
    /// Returns a diagnostic message when magic, version, slot bounds, dimensions, or stride fail.
    pub fn decode_header(buf: &[u8; XSIM_FRAME_SHM_HEADER_SIZE]) -> Result<Option<Self>, String> {
        let magic = le_u32(buf, 0)?;
        let version = le_u32(buf, 4)?;
        let hdr_size = le_u32(buf, 8)?;
        if magic != XSIM_FRAME_SHM_MAGIC || version != XSIM_FRAME_SHM_VERSION || hdr_size != 64 {
            return Err(format!(
                "invalid XSFR header magic=0x{magic:08x} v={version} hdr={hdr_size}"
            ));
        }
        let slot_count = le_u32(buf, 12)?;
        let slot_capacity = le_u64(buf, 16)?;
        let sequence = le_u64(buf, 24)?;
        let slot = le_u32(buf, 32)?;
        if sequence == 0 {
            return Ok(None);
        }
        if slot_count < 2 || slot >= slot_count {
            return Err(format!(
                "XSFR slot out of range: slot={slot} count={slot_count}"
            ));
        }
        let width = le_u32(buf, 36)?;
        let height = le_u32(buf, 40)?;
        let bytes_per_row = le_u32(buf, 44)?;
        let pixel_format = PixelFormat::decode(le_u32(buf, 48)?)?;
        let payload_u64 = le_u64(buf, 52)?;
        let display_id = le_u32(buf, 60)?;
        validate_geometry(width, height, bytes_per_row, payload_u64, slot_capacity)?;
        let payload_bytes =
            usize::try_from(payload_u64).map_err(|_| "XSFR payload length overflow".to_owned())?;
        Ok(Some(Self {
            sequence,
            slot,
            slot_count,
            slot_capacity,
            width,
            height,
            bytes_per_row,
            pixel_format,
            payload_bytes,
            display_id,
        }))
    }
}

fn validate_geometry(
    width: u32,
    height: u32,
    bytes_per_row: u32,
    payload_u64: u64,
    slot_capacity: u64,
) -> Result<(), String> {
    if width == 0
        || height == 0
        || width > XSIM_FRAME_MAX_DIMENSION
        || height > XSIM_FRAME_MAX_DIMENSION
    {
        return Err(format!("invalid XSFR dimensions {width}x{height}"));
    }
    let min_bpr = u64::from(width).saturating_mul(4);
    if !bytes_per_row.is_multiple_of(4) || u64::from(bytes_per_row) < min_bpr {
        return Err(format!(
            "invalid XSFR stride {bytes_per_row} for width {width}"
        ));
    }
    let min_payload = u64::from(bytes_per_row).saturating_mul(u64::from(height));
    if payload_u64 < min_payload
        || payload_u64 > slot_capacity
        || payload_u64 > XSIM_FRAME_MAX_BYTES
    {
        return Err(format!(
            "invalid XSFR payload={payload_u64} min={min_payload} cap={slot_capacity}"
        ));
    }
    Ok(())
}

/// Derive display-specific `frames.<display_id>.shm` path from primary `base_shm`.
#[must_use]
pub fn resolve_display_shm_path(base_shm: &Path, display_id: u32) -> PathBuf {
    if display_id == 0 {
        return base_shm.to_path_buf();
    }
    base_shm
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
        .join(format!("frames.{display_id}.shm"))
}

/// Reusable reader that polls `frames.shm` without busy-allocating per frame.
#[derive(Debug)]
pub struct ShmRingReader {
    path: PathBuf,
    file: Option<(File, (u64, u64))>,
    last_sequence: u64,
}

impl ShmRingReader {
    /// Create a lazy reader targeting `path`.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            last_sequence: 0,
        }
    }

    /// Return the configured `frames.shm` path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Retarget reader onto a different display `frames.<id>.shm` file cleanly.
    pub fn switch_path(&mut self, next_path: PathBuf) {
        if self.path != next_path {
            self.file = None;
            self.last_sequence = 0;
            self.path = next_path;
        }
    }

    /// Poll `frames.shm` and copy the newest unseen slot into `scratch` without tearing.
    ///
    /// Returns `Ok(Some(meta))` when a newer sequence was read into `scratch`.
    /// Returns `Ok(None)` when the file does not exist yet or no newer frame arrived.
    ///
    /// # Errors
    /// Returns an error string when an existing `frames.shm` has a corrupt header or unreadable slot.
    pub fn poll_latest(&mut self, scratch: &mut Vec<u8>) -> Result<Option<ShmFrameMeta>, String> {
        for _attempt in 0..2 {
            let Some(meta) = self.peek_latest()? else {
                return Ok(None);
            };
            scratch.resize(meta.payload_bytes, 0);
            if self.read_into(meta, scratch)? {
                self.mark_presented(meta);
                return Ok(Some(meta));
            }
        }
        Ok(None)
    }

    pub(crate) fn reset(&mut self) {
        self.file = None;
        self.last_sequence = 0;
    }

    pub(crate) fn mark_presented(&mut self, meta: ShmFrameMeta) {
        self.last_sequence = meta.sequence;
    }

    /// Peek without consuming a sequence before the staging fence is signaled.
    pub(crate) fn peek_latest(&mut self) -> Result<Option<ShmFrameMeta>, String> {
        if let Some((_, identity)) = &self.file {
            match fs::metadata(&self.path) {
                Ok(stat) if *identity == (stat.dev(), stat.ino()) => {}
                Ok(_) => self.reset(),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    self.reset();
                    return Ok(None);
                }
                Err(err) => return Err(format!("stat `{}` failed: {err}", self.path.display())),
            }
        }
        if self.file.is_none() {
            match File::open(&self.path) {
                Ok(opened) => {
                    let stat = opened
                        .metadata()
                        .map_err(|err| format!("SHM fstat failed: {err}"))?;
                    self.file = Some((opened, (stat.dev(), stat.ino())));
                }
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(format!("open `{}` failed: {err}", self.path.display())),
            }
        }
        let Some((file, _)) = &self.file else {
            return Ok(None);
        };
        Ok(read_meta(file, &self.path)?.filter(|meta| meta.sequence != self.last_sequence))
    }

    /// Reject stale geometry or a slot the writer could have reused during the read.
    pub(crate) fn read_into(&self, meta: ShmFrameMeta, dst: &mut [u8]) -> Result<bool, String> {
        self.read_with(meta, dst, read_slot_into)
    }

    fn read_with(
        &self,
        meta: ShmFrameMeta,
        dst: &mut [u8],
        copy: impl FnOnce(&File, ShmFrameMeta, &mut [u8]) -> Result<bool, String>,
    ) -> Result<bool, String> {
        let Some((file, _)) = &self.file else {
            return Ok(false);
        };
        if dst.len() != meta.payload_bytes {
            return Err("SHM staging size mismatch".to_owned());
        }
        if read_meta(file, &self.path)? != Some(meta) || !copy(file, meta, dst)? {
            return Ok(false);
        }
        let Some(after) = read_meta(file, &self.path)? else {
            return Ok(false);
        };
        let Some(advanced) = after.sequence.checked_sub(meta.sequence) else {
            return Ok(false);
        };
        // The writer may already be filling the slot after the published one.
        let count = u64::from(meta.slot_count);
        Ok(advanced.saturating_add(1) < count
            && after.slot_count == meta.slot_count
            && after.slot_capacity == meta.slot_capacity
            && after.display_id == meta.display_id
            && u64::from(after.slot) == (u64::from(meta.slot) + advanced) % count
            && (advanced != 0 || after == meta))
    }
}

fn read_meta(file: &File, path: &Path) -> Result<Option<ShmFrameMeta>, String> {
    let mut buf = [0_u8; XSIM_FRAME_SHM_HEADER_SIZE];
    match file.read_exact_at(&mut buf, 0) {
        Ok(()) => ShmFrameMeta::decode_header(&buf),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(format!(
            "read XSFR header `{}` failed: {err}",
            path.display()
        )),
    }
}

fn read_slot_into(file: &File, meta: ShmFrameMeta, scratch: &mut [u8]) -> Result<bool, String> {
    let offset = u64::try_from(XSIM_FRAME_SHM_HEADER_SIZE)
        .unwrap_or(64)
        .saturating_add(u64::from(meta.slot).saturating_mul(meta.slot_capacity));
    match file.read_exact_at(scratch, offset) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(format!("read XSFR slot {} failed: {err}", meta.slot)),
    }
}

fn le_u32(buf: &[u8], start: usize) -> Result<u32, String> {
    let slice = buf
        .get(start..start + 4)
        .ok_or_else(|| "XSFR u32 out of bounds".to_owned())?;
    let bytes: [u8; 4] = slice
        .try_into()
        .map_err(|_| "XSFR u32 conversion failed".to_owned())?;
    Ok(u32::from_le_bytes(bytes))
}

fn le_u64(buf: &[u8], start: usize) -> Result<u64, String> {
    let slice = buf
        .get(start..start + 8)
        .ok_or_else(|| "XSFR u64 out of bounds".to_owned())?;
    let bytes: [u8; 8] = slice
        .try_into()
        .map_err(|_| "XSFR u64 conversion failed".to_owned())?;
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_shm_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        PathBuf::from(format!("/tmp/xsim-viewer-{tag}-{nanos}.shm"))
    }

    fn write_test_ring(path: &Path, seq: u64, slot: u32, w: u32, h: u32, bpr: u32, pixel: [u8; 4]) {
        let payload = usize::try_from(u64::from(bpr) * u64::from(h)).unwrap_or(0);
        let cap = u64::try_from(payload.max(4096)).unwrap_or(4096);
        let total = 64 + usize::try_from(cap * 3).unwrap_or(0);
        let mut buf = vec![0_u8; total];
        buf[0..4].copy_from_slice(&XSIM_FRAME_SHM_MAGIC.to_le_bytes());
        buf[4..8].copy_from_slice(&XSIM_FRAME_SHM_VERSION.to_le_bytes());
        buf[8..12].copy_from_slice(&64_u32.to_le_bytes());
        buf[12..16].copy_from_slice(&3_u32.to_le_bytes());
        buf[16..24].copy_from_slice(&cap.to_le_bytes());
        buf[24..32].copy_from_slice(&seq.to_le_bytes());
        buf[32..36].copy_from_slice(&slot.to_le_bytes());
        buf[36..40].copy_from_slice(&w.to_le_bytes());
        buf[40..44].copy_from_slice(&h.to_le_bytes());
        buf[44..48].copy_from_slice(&bpr.to_le_bytes());
        buf[48..52].copy_from_slice(&XSIM_FRAME_BGRA.to_le_bytes());
        let payload_u64 = u64::try_from(payload).unwrap_or(0);
        buf[52..60].copy_from_slice(&payload_u64.to_le_bytes());
        buf[60..64].copy_from_slice(&2_u32.to_le_bytes());

        let base = 64 + usize::try_from(u64::from(slot) * cap).unwrap_or(0);
        for row in 0..usize::try_from(h).unwrap_or(0) {
            for col in 0..usize::try_from(w).unwrap_or(0) {
                let off = base + row * usize::try_from(bpr).unwrap_or(0) + col * 4;
                buf[off..off + 4].copy_from_slice(&pixel);
            }
        }
        assert!(fs::write(path, &buf).is_ok());
    }

    #[test]
    fn follows_replacement_and_accepts_restarted_sequences() {
        let path = temp_shm_path("replacement");
        let replacement = temp_shm_path("next");
        let mut reader = ShmRingReader::new(path.clone());
        let mut scratch = Vec::new();
        write_test_ring(&path, 9, 0, 1, 1, 4, [9; 4]);
        assert!(reader.poll_latest(&mut scratch).unwrap().is_some());
        write_test_ring(&replacement, 9, 0, 1, 1, 4, [8; 4]);
        fs::rename(replacement, &path).unwrap();
        assert!(reader.poll_latest(&mut scratch).unwrap().is_some());
        assert_eq!(scratch, [8; 4]);
        write_test_ring(&path, 1, 0, 1, 1, 4, [1; 4]);
        assert_eq!(
            reader.poll_latest(&mut scratch).unwrap().unwrap().sequence,
            1
        );
        assert_eq!(scratch, [1; 4]);
        assert_eq!(reader.poll_latest(&mut scratch), Ok(None));
        fs::remove_file(path).unwrap();
        assert_eq!(reader.peek_latest(), Ok(None));
    }

    #[test]
    fn rejects_single_slot_even_when_payload_fits() {
        let path = temp_shm_path("single");
        write_test_ring(&path, 1, 0, 1, 1, 4, [1; 4]);
        let mut hdr = [0; XSIM_FRAME_SHM_HEADER_SIZE];
        File::open(&path)
            .unwrap()
            .read_exact_at(&mut hdr, 0)
            .unwrap();
        fs::remove_file(path).unwrap();
        assert!(ShmFrameMeta::decode_header(&hdr).is_ok());
        hdr[12..16].copy_from_slice(&1_u32.to_le_bytes());
        assert!(ShmFrameMeta::decode_header(&hdr).is_err());
    }

    #[test]
    fn reads_padded_bgra_ring_and_skips_duplicate_sequence() {
        let path = temp_shm_path("ok");
        let mut reader = ShmRingReader::new(path.clone());
        let mut scratch = Vec::new();
        assert_eq!(reader.poll_latest(&mut scratch), Ok(None));

        write_test_ring(&path, 5, 1, 4, 3, 32, [0x11, 0x22, 0x33, 0xff]);
        let res = reader.poll_latest(&mut scratch);
        let Ok(Some(meta)) = res else {
            panic!("expected decoded frame metadata: {res:?}");
        };
        assert_eq!(meta.sequence, 5);
        assert_eq!(meta.display_id, 2);
        assert_eq!(meta.bytes_per_row, 32);
        assert_eq!(meta.payload_bytes, 96);
        assert_eq!(
            resolve_display_shm_path(Path::new("/tmp/dev/frames.shm"), 0),
            PathBuf::from("/tmp/dev/frames.shm")
        );
        assert_eq!(
            resolve_display_shm_path(Path::new("/tmp/dev/frames.shm"), 3),
            PathBuf::from("/tmp/dev/frames.3.shm")
        );
        reader.switch_path(PathBuf::from("/tmp/dev/frames.3.shm"));
        assert_eq!(reader.path(), Path::new("/tmp/dev/frames.3.shm"));
        assert_eq!(
            scratch.get(32..36),
            Some([0x11, 0x22, 0x33, 0xff].as_slice())
        );
        assert_eq!(reader.poll_latest(&mut scratch), Ok(None));
        assert!(fs::remove_file(path).is_ok());
    }

    #[test]
    fn direct_staging_rejects_stale_headers_and_short_destinations() {
        let path = temp_shm_path("direct");
        let mut reader = ShmRingReader::new(path.clone());
        write_test_ring(&path, 7, 1, 2, 2, 8, [7; 4]);
        let meta = reader.peek_latest().unwrap().unwrap();
        let mut dst = [0; 16];
        assert!(reader.read_into(meta, &mut dst[..8]).is_err());
        assert!(reader.read_into(meta, &mut dst).unwrap());
        assert_eq!(dst, [7; 16]);
        write_test_ring(&path, 10, 1, 2, 2, 8, [10; 4]);
        assert!(!reader.read_into(meta, &mut dst).unwrap());
        let next = reader.peek_latest().unwrap().unwrap();
        assert!(reader.read_into(next, &mut dst).unwrap());
        assert_eq!(dst, [10; 16]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn staging_retries_after_truncation_and_resize_during_copy() {
        let path = temp_shm_path("resize");
        let mut reader = ShmRingReader::new(path.clone());
        write_test_ring(&path, 3, 0, 2, 2, 8, [3; 4]);
        let meta = reader.peek_latest().unwrap().unwrap();
        let mut dst = [0; 16];
        let writer = File::options().write(true).open(&path).unwrap();
        writer.set_len(64 + 8).unwrap();
        assert!(!reader.read_into(meta, &mut dst).unwrap());
        assert_eq!(reader.peek_latest().unwrap(), Some(meta));

        write_test_ring(&path, 3, 0, 2, 2, 8, [3; 4]);
        let accepted = reader.read_with(meta, &mut dst, |file, meta, pixels| {
            let copied = read_slot_into(file, meta, pixels)?;
            write_test_ring(&path, 4, 1, 1, 2, 4096, [4; 4]);
            Ok(copied)
        });
        assert_eq!(accepted, Ok(false));
        let next = reader.peek_latest().unwrap().unwrap();
        let mut wide = vec![0; next.payload_bytes];
        assert!(reader.read_into(next, &mut wide).unwrap());
        assert_eq!(&wide[4096..4100], &[4; 4]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_a_partial_overwrite_before_the_next_sequence_is_published() {
        let path = temp_shm_path("overwrite");
        let mut reader = ShmRingReader::new(path.clone());
        write_test_ring(&path, 6, 0, 2, 2, 8, [6; 4]);
        let meta = reader.peek_latest().unwrap().unwrap();
        let mut dst = vec![0; 16];
        let accepted = reader.read_with(meta, &mut dst, |file, _, pixels| {
            file.read_exact_at(&mut pixels[..8], 64).unwrap();
            write_test_ring(&path, 8, 2, 2, 2, 8, [8; 4]);
            let writer = File::options().write(true).open(&path).unwrap();
            writer.write_all_at(&[9; 8], 72).unwrap();
            file.read_exact_at(&mut pixels[8..], 72).unwrap();
            Ok(true)
        });
        assert_eq!(accepted, Ok(false));
        assert_eq!(&dst[..8], &[6; 8]);
        assert_eq!(&dst[8..], &[9; 8]);
        assert_eq!(reader.poll_latest(&mut dst).unwrap().unwrap().sequence, 8);
        assert_eq!(dst, [8; 16]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn skipped_sequence_invalidates_an_in_progress_read_before_slot_reuse() {
        let path = temp_shm_path("skip");
        let mut reader = ShmRingReader::new(path.clone());
        write_test_ring(&path, 6, 0, 2, 2, 8, [6; 4]);
        let meta = reader.peek_latest().unwrap().unwrap();
        let writer = File::options().write(true).open(&path).unwrap();
        let mut dst = vec![0; 16];
        let accepted = reader.read_with(meta, &mut dst, |file, _, pixels| {
            file.read_exact_at(&mut pixels[..8], 64).unwrap();
            // Publish 7, skip 8, then invalidate before reusing slot 0 for 9.
            writer.write_all_at(&1_u32.to_le_bytes(), 32).unwrap();
            writer.write_all_at(&7_u64.to_le_bytes(), 24).unwrap();
            writer.write_all_at(&0_u64.to_le_bytes(), 24).unwrap();
            writer.write_all_at(&[9; 8], 72).unwrap();
            file.read_exact_at(&mut pixels[8..], 72).unwrap();
            Ok(true)
        });
        assert_eq!(accepted, Ok(false));
        assert_eq!(&dst[..8], &[6; 8]);
        assert_eq!(&dst[8..], &[9; 8]);
        assert_eq!(reader.poll_latest(&mut dst), Ok(None));
        write_test_ring(&path, 9, 0, 2, 2, 8, [9; 4]);
        assert_eq!(reader.poll_latest(&mut dst).unwrap().unwrap().sequence, 9);
        assert_eq!(dst, [9; 16]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_corrupt_header_and_out_of_bounds_slot() {
        let mut hdr = [0_u8; XSIM_FRAME_SHM_HEADER_SIZE];
        hdr[0..4].copy_from_slice(b"BAD!");
        assert!(ShmFrameMeta::decode_header(&hdr).is_err());

        hdr[0..4].copy_from_slice(&XSIM_FRAME_SHM_MAGIC.to_le_bytes());
        hdr[4..8].copy_from_slice(&XSIM_FRAME_SHM_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&64_u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&3_u32.to_le_bytes());
        hdr[16..24].copy_from_slice(&4096_u64.to_le_bytes());
        hdr[24..32].copy_from_slice(&1_u64.to_le_bytes());
        hdr[32..36].copy_from_slice(&3_u32.to_le_bytes());
        assert!(ShmFrameMeta::decode_header(&hdr).is_err());
    }
}
