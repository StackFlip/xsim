//! Display frame ingest from `sfb-listener` (`XSSF` v1 inline and `XSSF` v2 `frames.shm` ring).

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::frame_store::{FrameStore, FrameTransport, RawFrame, ShmSlotMeta};

/// Little-endian magic identifying `XSSF` socket headers.
pub const XSIM_FRAME_MAGIC: u32 = 0x4653_5358;
/// Protocol version for inline frame byte payloads.
pub const XSIM_FRAME_VERSION_INLINE: u32 = 1;
/// Protocol version for triple-buffered shared-memory `frames.shm` ring payloads.
pub const XSIM_FRAME_VERSION_SHM: u32 = 2;
/// Fixed size in bytes of an `XSSF` socket header.
pub const XSIM_FRAME_HEADER_SIZE: usize = 48;
/// `FourCC` identifier for `BGRA8888` pixels.
pub const XSIM_FRAME_BGRA: u32 = 0x4247_5241;
/// `FourCC` identifier for `RGBA8888` pixels.
pub const XSIM_FRAME_RGBA: u32 = 0x5247_4241;
/// Diagnostic presentation flag bit.
pub const XSIM_FRAME_FLAG_DIAGNOSTIC: u32 = 1;
/// Shared-memory ring flag bit in `XSSF` v2 headers.
pub const XSIM_FRAME_FLAG_SHM_RING: u32 = 2;
/// Display ID flag bit in `XSSF` v1/v2 headers (`(flags >> 16) & 0xff`).
pub const XSIM_FRAME_FLAG_DISPLAY_ID: u32 = 4;
/// Maximum supported framebuffer width or height.
pub const XSIM_FRAME_MAX_DIMENSION: u32 = 16_384;
/// Maximum single-frame payload bytes (`128 MiB`).
pub const XSIM_FRAME_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Magic identifying the 64-byte `XSFR` header inside `frames.shm`.
pub const XSIM_FRAME_SHM_MAGIC: u32 = 0x5246_5358;
/// Version of the `XSFR` shared-memory ring header.
pub const XSIM_FRAME_SHM_VERSION: u32 = 1;
/// Byte size of the `XSFR` header.
pub const XSIM_FRAME_SHM_HEADER_SIZE: usize = 64;
/// Byte offset of `display_id: u32` inside the 64-byte `XSFR` header.
pub const XSIM_FRAME_SHM_DISPLAY_ID_OFFSET: usize = 60;

/// Decoded 48-byte `XSSF` display socket header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XssfHeader {
    pub version: u32,
    pub flags: u32,
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    pub pixel_format: u32,
    pub payload_bytes: u64,
}

impl XssfHeader {
    /// Decode and validate a 48-byte `XSSF` header.
    ///
    /// # Errors
    /// Returns an error string when magic, version, flags, dimensions, format, or bounds fail validation.
    pub fn decode(raw: &[u8; XSIM_FRAME_HEADER_SIZE]) -> Result<Self, String> {
        let magic = le_u32(raw, 0)?;
        if magic != XSIM_FRAME_MAGIC {
            return Err(format!("invalid XSSF magic 0x{magic:08x}"));
        }
        let version = le_u32(raw, 4)?;
        let header_size = le_u32(raw, 8)?;
        if header_size != u32::try_from(XSIM_FRAME_HEADER_SIZE).unwrap_or(48) {
            return Err(format!("unexpected XSSF header size {header_size}"));
        }
        let flags = le_u32(raw, 12)?;
        validate_xssf_version_and_flags(version, flags)?;

        let sequence = le_u64(raw, 16)?;
        let width = le_u32(raw, 24)?;
        let height = le_u32(raw, 28)?;
        let bytes_per_row = le_u32(raw, 32)?;
        let pixel_format = le_u32(raw, 36)?;
        let payload_bytes = le_u64(raw, 40)?;
        validate_geometry(width, height, bytes_per_row, pixel_format, payload_bytes)?;

        Ok(Self {
            version,
            flags,
            sequence,
            width,
            height,
            bytes_per_row,
            pixel_format,
            payload_bytes,
        })
    }

    /// Return the `frames.shm` ring slot index if this is an `XSSF` v2 header.
    #[must_use]
    pub const fn shm_slot(&self) -> Option<u32> {
        if self.version == XSIM_FRAME_VERSION_SHM {
            Some((self.flags >> 8) & 0xff)
        } else {
            None
        }
    }

    /// Return the logical display ID if `XSIM_FRAME_FLAG_DISPLAY_ID` is set in `flags`.
    #[must_use]
    pub const fn display_id(&self) -> Option<u32> {
        if (self.flags & XSIM_FRAME_FLAG_DISPLAY_ID) != 0 {
            Some((self.flags >> 16) & 0xff)
        } else {
            None
        }
    }
}

fn validate_xssf_version_and_flags(version: u32, flags: u32) -> Result<(), String> {
    let display_mask = if (flags & XSIM_FRAME_FLAG_DISPLAY_ID) != 0 {
        XSIM_FRAME_FLAG_DISPLAY_ID | (0xff << 16)
    } else {
        0
    };
    match version {
        XSIM_FRAME_VERSION_INLINE => {
            let allowed = XSIM_FRAME_FLAG_DIAGNOSTIC | display_mask;
            if (flags & !allowed) != 0 {
                return Err(format!("invalid XSSF v1 flags 0x{flags:x}"));
            }
        }
        XSIM_FRAME_VERSION_SHM => {
            let allowed =
                XSIM_FRAME_FLAG_DIAGNOSTIC | XSIM_FRAME_FLAG_SHM_RING | (0xff << 8) | display_mask;
            if (flags & XSIM_FRAME_FLAG_SHM_RING) == 0 || (flags & !allowed) != 0 {
                return Err(format!("invalid XSSF v2 flags 0x{flags:x}"));
            }
        }
        other => return Err(format!("unsupported XSSF version {other}")),
    }
    Ok(())
}

fn validate_geometry(
    width: u32,
    height: u32,
    bytes_per_row: u32,
    pixel_format: u32,
    payload_bytes: u64,
) -> Result<(), String> {
    if width == 0
        || height == 0
        || width > XSIM_FRAME_MAX_DIMENSION
        || height > XSIM_FRAME_MAX_DIMENSION
    {
        return Err(format!("invalid XSSF dimensions {width}x{height}"));
    }
    if pixel_format != XSIM_FRAME_BGRA && pixel_format != XSIM_FRAME_RGBA {
        return Err(format!(
            "unsupported XSSF pixel format 0x{pixel_format:08x}"
        ));
    }
    let min_stride = u64::from(width).saturating_mul(4);
    let expected_bytes = u64::from(bytes_per_row).saturating_mul(u64::from(height));
    if u64::from(bytes_per_row) < min_stride || payload_bytes != expected_bytes {
        return Err(format!(
            "invalid XSSF stride/payload bpr={bytes_per_row} payload={payload_bytes} expected={expected_bytes}"
        ));
    }
    if payload_bytes > XSIM_FRAME_MAX_BYTES {
        return Err(format!("XSSF payload {payload_bytes} exceeds limit"));
    }
    Ok(())
}

/// Bind a non-blocking `UnixListener` with `0o666` permissions for standalone tests and callers.
///
/// # Errors
/// Returns an `io::Error` if parent directories or socket binding fail.
pub fn bind_unix_listener(path: &Path) -> io::Result<UnixListener> {
    bind_unix_listener_with_mode(path, true)
}

/// Bind a blocking `UnixListener` with `0o666` permissions for wake-on-shutdown accept loops.
///
/// # Errors
/// Returns an `io::Error` if parent directories or socket binding fail.
pub fn bind_unix_listener_blocking(path: &Path) -> io::Result<UnixListener> {
    bind_unix_listener_with_mode(path, false)
}

fn bind_unix_listener_with_mode(path: &Path, nonblocking: bool) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _removed = fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o666))?;
    listener.set_nonblocking(nonblocking)?;
    Ok(listener)
}

/// Accept `sfb-listener` connections and ingest `XSSF` v1/v2 frames until `shutdown`.
pub fn run_ingest_loop(
    listener: &UnixListener,
    shm_path: &Path,
    store: &Arc<FrameStore>,
    shutdown: &Arc<AtomicBool>,
    frame_trace: bool,
) {
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                let store_c = Arc::clone(store);
                let shm_c = shm_path.to_path_buf();
                let shut_c = Arc::clone(shutdown);
                thread::spawn(move || {
                    handle_display_client(stream, &shm_c, &store_c, &shut_c, frame_trace);
                });
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(_) => break,
        }
    }
}

/// Process-wide generation counter bumped whenever an ingest client (re)binds `frames.shm`.
static SHM_GEN: AtomicU64 = AtomicU64::new(0);

fn next_shm_gen() -> u64 {
    SHM_GEN.fetch_add(1, Ordering::AcqRel).saturating_add(1)
}

struct ShmRingHeaderCache {
    slot_count: u32,
    slot_capacity: u64,
    display_id: u32,
    shm_gen: u64,
}

/// Resolved `frames.shm` slot location for one published frame.
struct ResolvedSlot {
    offset: u64,
    display_id: u32,
    shm_gen: u64,
}

impl ShmRingHeaderCache {
    fn resolve_offset(
        cache: &mut Option<Self>,
        shm_path: &Path,
        slot: u32,
        payload_len: usize,
    ) -> Result<ResolvedSlot, String> {
        let payload_u64 =
            u64::try_from(payload_len).map_err(|_| "payload length overflow".to_owned())?;
        if let Some(entry) = cache
            && slot < entry.slot_count
            && payload_u64 <= entry.slot_capacity
        {
            return Ok(ResolvedSlot {
                offset: slot_byte_offset(slot, entry.slot_capacity),
                display_id: entry.display_id,
                shm_gen: entry.shm_gen,
            });
        }
        let (slot_count, slot_capacity, display_id) = read_xsfr_ring_geometry(shm_path)?;
        if slot >= slot_count || payload_u64 > slot_capacity {
            return Err(format!(
                "XSFR slot bounds failed slot={slot}/{slot_count} bytes={payload_u64}/{slot_capacity}"
            ));
        }
        let shm_gen = next_shm_gen();
        *cache = Some(Self {
            slot_count,
            slot_capacity,
            display_id,
            shm_gen,
        });
        Ok(ResolvedSlot {
            offset: slot_byte_offset(slot, slot_capacity),
            display_id,
            shm_gen,
        })
    }
}

fn slot_byte_offset(slot: u32, slot_capacity: u64) -> u64 {
    u64::try_from(XSIM_FRAME_SHM_HEADER_SIZE)
        .unwrap_or(64)
        .saturating_add(u64::from(slot).saturating_mul(slot_capacity))
}

fn read_xsfr_ring_geometry(shm_path: &Path) -> Result<(u32, u64, u32), String> {
    let file =
        File::open(shm_path).map_err(|e| format!("open {} failed: {e}", shm_path.display()))?;
    let mut ring_hdr = [0_u8; XSIM_FRAME_SHM_HEADER_SIZE];
    file.read_exact_at(&mut ring_hdr, 0)
        .map_err(|e| format!("read XSFR header failed: {e}"))?;
    let magic = le_u32(&ring_hdr, 0)?;
    let version = le_u32(&ring_hdr, 4)?;
    let hdr_size = le_u32(&ring_hdr, 8)?;
    let slot_count = le_u32(&ring_hdr, 12)?;
    let slot_capacity = le_u64(&ring_hdr, 16)?;
    let display_id = le_u32(&ring_hdr, XSIM_FRAME_SHM_DISPLAY_ID_OFFSET)?;
    if magic != XSIM_FRAME_SHM_MAGIC
        || version != XSIM_FRAME_SHM_VERSION
        || hdr_size != u32::try_from(XSIM_FRAME_SHM_HEADER_SIZE).unwrap_or(64)
    {
        return Err(format!(
            "invalid XSFR header magic=0x{magic:08x} v={version}"
        ));
    }
    Ok((slot_count, slot_capacity, display_id))
}

fn handle_display_client(
    mut stream: UnixStream,
    shm_path: &Path,
    store: &FrameStore,
    shutdown: &AtomicBool,
    frame_trace: bool,
) {
    if stream.set_nonblocking(false).is_err()
        || stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .is_err()
    {
        return;
    }
    let mut hdr_cache: Option<ShmRingHeaderCache> = None;
    while !shutdown.load(Ordering::Relaxed) {
        if !ingest_one_display_frame(
            &mut stream,
            shm_path,
            store,
            shutdown,
            frame_trace,
            &mut hdr_cache,
        ) {
            break;
        }
    }
}

fn ingest_one_display_frame(
    stream: &mut UnixStream,
    shm_path: &Path,
    store: &FrameStore,
    shutdown: &AtomicBool,
    frame_trace: bool,
    hdr_cache: &mut Option<ShmRingHeaderCache>,
) -> bool {
    let mut hdr_buf = [0_u8; XSIM_FRAME_HEADER_SIZE];
    match read_exact_or_shutdown(stream, &mut hdr_buf, shutdown) {
        Ok(true) => {}
        Ok(false) | Err(_) => return false,
    }
    let Ok(hdr) = XssfHeader::decode(&hdr_buf) else {
        return false;
    };
    let t0 = Instant::now();
    let Ok(payload_len) = usize::try_from(hdr.payload_bytes) else {
        return false;
    };
    let transport = if let Some(slot) = hdr.shm_slot() {
        publish_shm_frame(hdr_cache, shm_path, store, &hdr, slot, payload_len, t0)
    } else {
        publish_inline_frame(stream, store, shutdown, &hdr, payload_len, t0)
    };
    let Some(transport) = transport else {
        return false;
    };
    if frame_trace {
        let mut out = io::stderr().lock();
        writeln!(
            out,
            "xsim-serve ingest seq={} transport={} {}x{} bytes={payload_len} ingest_us={}",
            hdr.sequence,
            transport.0.as_str(),
            hdr.width,
            hdr.height,
            transport.1,
        )
        .ok();
    }
    true
}

fn publish_shm_frame(
    hdr_cache: &mut Option<ShmRingHeaderCache>,
    shm_path: &Path,
    store: &FrameStore,
    hdr: &XssfHeader,
    slot: u32,
    payload_len: usize,
    t0: Instant,
) -> Option<(FrameTransport, u64)> {
    let resolved =
        ShmRingHeaderCache::resolve_offset(hdr_cache, shm_path, slot, payload_len).ok()?;
    let display_id = hdr.display_id().unwrap_or(resolved.display_id);
    let ingest_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
    store.publish_shm_slot_display(
        display_id,
        ShmSlotMeta {
            shm_path: shm_path.to_path_buf(),
            shm_gen: resolved.shm_gen,
            offset: resolved.offset,
            payload_len,
            seq: hdr.sequence,
            width: hdr.width,
            height: hdr.height,
            bytes_per_row: hdr.bytes_per_row,
            pixel_format: hdr.pixel_format,
            received_at: Instant::now(),
        },
        ingest_us,
    );
    Some((FrameTransport::ShmRing, ingest_us))
}

fn publish_inline_frame(
    stream: &mut UnixStream,
    store: &FrameStore,
    shutdown: &AtomicBool,
    hdr: &XssfHeader,
    payload_len: usize,
    t0: Instant,
) -> Option<(FrameTransport, u64)> {
    let mut buf = vec![0_u8; payload_len];
    if !matches!(read_exact_or_shutdown(stream, &mut buf, shutdown), Ok(true)) {
        return None;
    }
    let display_id = hdr.display_id().unwrap_or(0);
    let ingest_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
    store.publish_display(
        display_id,
        RawFrame {
            seq: hdr.sequence,
            width: hdr.width,
            height: hdr.height,
            bytes_per_row: hdr.bytes_per_row,
            pixel_format: hdr.pixel_format,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: Arc::from(buf),
        },
        ingest_us,
    );
    Some((FrameTransport::Inline, ingest_us))
}

/// Read `payload_len` bytes from slot `slot` inside `frames.shm` (`XSFR` ring file).
///
/// # Errors
/// Returns an error string when the file header is invalid, slot exceeds bounds, or short reads occur.
pub fn read_shm_ring_payload(
    shm_path: &Path,
    slot: u32,
    payload_len: usize,
) -> Result<Vec<u8>, String> {
    let (slot_count, slot_capacity, _disp) = read_xsfr_ring_geometry(shm_path)?;
    let payload_u64 =
        u64::try_from(payload_len).map_err(|_| "payload length overflow".to_owned())?;
    if slot >= slot_count || payload_u64 > slot_capacity {
        return Err(format!(
            "XSFR slot bounds failed slot={slot}/{slot_count} bytes={payload_u64}/{slot_capacity}"
        ));
    }
    let file =
        File::open(shm_path).map_err(|e| format!("open {} failed: {e}", shm_path.display()))?;
    let offset = slot_byte_offset(slot, slot_capacity);
    let mut pixels = vec![0_u8; payload_len];
    file.read_exact_at(&mut pixels, offset)
        .map_err(|e| format!("read XSFR slot {slot} failed: {e}"))?;
    Ok(pixels)
}

fn read_exact_or_shutdown(
    stream: &mut UnixStream,
    buf: &mut [u8],
    shutdown: &AtomicBool,
) -> io::Result<bool> {
    let mut read_so_far = 0_usize;
    while read_so_far < buf.len() {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let Some(slice) = buf.get_mut(read_so_far..) else {
            return Ok(false);
        };
        match stream.read(slice) {
            Ok(0) => return Ok(false),
            Ok(n) => read_so_far = read_so_far.saturating_add(n),
            Err(err)
                if err.kind() == ErrorKind::WouldBlock
                    || err.kind() == ErrorKind::TimedOut
                    || err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

fn le_u32(bytes: &[u8], off: usize) -> Result<u32, String> {
    let end = off.saturating_add(4);
    let slice = bytes
        .get(off..end)
        .ok_or_else(|| "short slice reading u32".to_owned())?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| "short slice reading u32".to_owned())?;
    Ok(u32::from_le_bytes(arr))
}

fn le_u64(bytes: &[u8], off: usize) -> Result<u64, String> {
    let end = off.saturating_add(8);
    let slice = bytes
        .get(off..end)
        .ok_or_else(|| "short slice reading u64".to_owned())?;
    let arr: [u8; 8] = slice
        .try_into()
        .map_err(|_| "short slice reading u64".to_owned())?;
    Ok(u64::from_le_bytes(arr))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_header(version: u32, flags: u32, seq: u64, w: u32, h: u32) -> [u8; 48] {
        let bpr = w * 4;
        let payload = u64::from(bpr) * u64::from(h);
        let mut hdr = [0_u8; 48];
        hdr[0..4].copy_from_slice(&XSIM_FRAME_MAGIC.to_le_bytes());
        hdr[4..8].copy_from_slice(&version.to_le_bytes());
        hdr[8..12].copy_from_slice(&48_u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&flags.to_le_bytes());
        hdr[16..24].copy_from_slice(&seq.to_le_bytes());
        hdr[24..28].copy_from_slice(&w.to_le_bytes());
        hdr[28..32].copy_from_slice(&h.to_le_bytes());
        hdr[32..36].copy_from_slice(&bpr.to_le_bytes());
        hdr[36..40].copy_from_slice(&XSIM_FRAME_BGRA.to_le_bytes());
        hdr[40..48].copy_from_slice(&payload.to_le_bytes());
        hdr
    }

    #[test]
    fn decodes_v1_inline_and_v2_shm_headers_and_reads_slot() {
        let v1 = XssfHeader::decode(&make_header(1, 0, 5, 16, 16)).unwrap();
        assert_eq!(v1.shm_slot(), None);
        let v2 = XssfHeader::decode(&make_header(2, 2 | (1 << 8), 6, 16, 16)).unwrap();
        assert_eq!(v2.shm_slot(), Some(1));
        assert!(XssfHeader::decode(&make_header(2, 0, 6, 16, 16)).is_err());

        let pid = std::process::id();
        let shm_path = std::path::PathBuf::from(format!("/tmp/xsim-serve-ingest-test-{pid}.shm"));
        let cap = 4096_u64;
        let mut ring = vec![0_u8; 64 + 3 * 4096];
        ring[0..4].copy_from_slice(&XSIM_FRAME_SHM_MAGIC.to_le_bytes());
        ring[4..8].copy_from_slice(&XSIM_FRAME_SHM_VERSION.to_le_bytes());
        ring[8..12].copy_from_slice(&64_u32.to_le_bytes());
        ring[12..16].copy_from_slice(&3_u32.to_le_bytes());
        ring[16..24].copy_from_slice(&cap.to_le_bytes());
        let expected = vec![0xab_u8; 16 * 16 * 4];
        ring[64 + 4096..64 + 4096 + expected.len()].copy_from_slice(&expected);
        fs::write(&shm_path, &ring).unwrap();

        let got = read_shm_ring_payload(&shm_path, 1, expected.len()).unwrap();
        fs::remove_file(&shm_path).ok();
        assert_eq!(got, expected);
    }
}
