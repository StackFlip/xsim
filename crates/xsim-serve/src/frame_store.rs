//! Thread-safe latest-frame store and health telemetry for `xsim-serve`.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::codec_ffi::shm_mmap::ShmMmap;
use crate::ingest::{XSIM_FRAME_SHM_HEADER_SIZE, XSIM_FRAME_SHM_MAGIC, XSIM_FRAME_SHM_VERSION};

const FPS_WINDOW_SAMPLES: usize = 8;

/// Clockwise rotation from the raw portrait framebuffer to the displayed image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum DisplayOrientation {
    #[default]
    Portrait = 0,
    LandscapeRight = 1,
    PortraitUpsideDown = 2,
    LandscapeLeft = 3,
}

impl DisplayOrientation {
    /// Parse the orientation accepted by `simctl ui`.
    #[must_use]
    pub fn from_cli_str(value: &str) -> Option<Self> {
        match value {
            "portrait" => Some(Self::Portrait),
            "landscape-right" => Some(Self::LandscapeRight),
            "portrait-upside-down" => Some(Self::PortraitUpsideDown),
            "landscape-left" => Some(Self::LandscapeLeft),
            _ => None,
        }
    }

    /// Return the canonical `simctl ui` orientation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::LandscapeRight => "landscape-right",
            Self::PortraitUpsideDown => "portrait-upside-down",
            Self::LandscapeLeft => "landscape-left",
        }
    }
}

/// Underlying display frame transport used by the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameTransport {
    Inline,
    ShmRing,
}

impl FrameTransport {
    /// Return canonical snake-case string name (`inline` or `shm_ring`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::ShmRing => "shm_ring",
        }
    }
}

/// Latest raw framebuffer payload retained by [`FrameStore`].
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    pub pixel_format: u32,
    pub transport: FrameTransport,
    pub received_at: Instant,
    pub pixels: Arc<[u8]>,
}

impl RawFrame {
    /// Borrow this frame as a zero-copy [`FrameView`].
    #[must_use]
    pub fn as_view(&self) -> FrameView<'_> {
        FrameView {
            seq: self.seq,
            width: self.width,
            height: self.height,
            bytes_per_row: self.bytes_per_row,
            pixel_format: self.pixel_format,
            transport: self.transport,
            received_at: self.received_at,
            pixels: &self.pixels,
        }
    }
}

/// Borrowed framebuffer view; pixels live in an inline frame or a [`ShmFrameReader`] scratch buffer.
#[derive(Debug, Clone, Copy)]
pub struct FrameView<'a> {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    pub pixel_format: u32,
    pub transport: FrameTransport,
    pub received_at: Instant,
    pub pixels: &'a [u8],
}

/// Frame returned by [`FrameStore::wait_next_for_display_into`].
#[derive(Debug)]
pub enum MaterializedFrame<'a> {
    Inline(Arc<RawFrame>),
    Borrowed(FrameView<'a>),
}

impl MaterializedFrame<'_> {
    /// Borrow the frame pixels and metadata regardless of backing storage.
    #[must_use]
    pub fn as_view(&self) -> FrameView<'_> {
        match self {
            Self::Inline(frame) => frame.as_view(),
            Self::Borrowed(view) => *view,
        }
    }
}

/// Reusable `frames.shm` reader caching one read-only `mmap` and a scratch pixel buffer.
///
/// The file is mapped once; steady-state frames are `memcpy`s with zero `stat`/`pread` syscalls.
/// The mapping is replaced when the slot's path or `shm_gen` changes (ingest rebinds `frames.shm`)
/// or when a slot lies beyond the mapped bounds (file grew).
#[derive(Debug, Default)]
pub struct ShmFrameReader {
    open: Option<OpenShm>,
    scratch: Vec<u8>,
    maps_opened: u64,
}

#[derive(Debug)]
struct OpenShm {
    path: PathBuf,
    gen_id: u64,
    map: ShmMmap,
}

impl OpenShm {
    fn open(path: &Path, gen_id: u64) -> Option<Self> {
        let map = ShmMmap::open(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            gen_id,
            map,
        })
    }

    fn matches(&self, meta: &ShmSlotMeta) -> bool {
        self.gen_id == meta.shm_gen && self.path == meta.shm_path
    }
}

impl ShmFrameReader {
    /// Create an empty reader with no cached mapping or scratch capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Scratch buffer capacity pointer (test/diagnostic helper for reuse checks).
    #[must_use]
    pub fn scratch_ptr(&self) -> *const u8 {
        self.scratch.as_ptr()
    }

    /// Inode of the currently mapped file, if any.
    #[must_use]
    pub fn cached_ino(&self) -> Option<u64> {
        self.open.as_ref().map(|o| o.map.ino())
    }

    /// `shm_gen` of the currently mapped file, if any.
    #[must_use]
    pub fn cached_gen(&self) -> Option<u64> {
        self.open.as_ref().map(|o| o.gen_id)
    }

    /// Number of `mmap` calls performed by this reader (diagnostic: stays flat in steady state).
    #[must_use]
    pub const fn maps_opened(&self) -> u64 {
        self.maps_opened
    }

    /// Read `meta`'s slot into the scratch buffer and return a borrowed view.
    pub fn read_slot(&mut self, meta: &ShmSlotMeta) -> Option<FrameView<'_>> {
        self.fill(meta)?;
        Some(meta.view(&self.scratch))
    }

    /// Paint only the private, validated slot copy before the one video encode.
    pub fn painted_slot(
        &mut self,
        meta: &ShmSlotMeta,
        paint: impl FnOnce(&mut [u8]),
    ) -> Option<FrameView<'_>> {
        self.fill(meta)?;
        paint(&mut self.scratch);
        Some(meta.view(&self.scratch))
    }
    fn remap(&mut self, meta: &ShmSlotMeta) {
        self.open = OpenShm::open(&meta.shm_path, meta.shm_gen);
        self.maps_opened = self.maps_opened.saturating_add(1);
    }

    fn fill(&mut self, meta: &ShmSlotMeta) -> Option<()> {
        let end = usize::try_from(meta.offset)
            .ok()?
            .checked_add(meta.payload_len)?;
        if !self
            .open
            .as_ref()
            .is_some_and(|o| o.matches(meta) && end <= o.map.len())
        {
            self.remap(meta);
        }
        let open = self.open.as_ref()?;
        meta.copy_checked(&mut self.scratch, |offset, dst| {
            open.map.read_into(offset, dst)
        })
    }
}

type RingHeader = [u8; XSIM_FRAME_SHM_HEADER_SIZE];

/// Metadata referencing an active slot inside `frames.shm` without eager pixel copy.
#[derive(Debug, Clone)]
pub struct ShmSlotMeta {
    pub shm_path: PathBuf,
    /// Generation bumped by ingest whenever `frames.shm` is (re)opened or rebound.
    pub shm_gen: u64,
    pub offset: u64,
    pub payload_len: usize,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    pub pixel_format: u32,
    pub received_at: Instant,
}

impl ShmSlotMeta {
    fn read_pixels(&self, pixels: &mut Vec<u8>) -> Option<()> {
        let file = File::open(&self.shm_path).ok()?;
        self.copy_checked(pixels, |offset, dst| file.read_exact_at(dst, offset).ok())
    }

    fn copy_checked(
        &self,
        pixels: &mut Vec<u8>,
        mut read: impl FnMut(u64, &mut [u8]) -> Option<()>,
    ) -> Option<()> {
        let mut before = [0; XSIM_FRAME_SHM_HEADER_SIZE];
        read(0, &mut before)?;
        let start = self.checked_sequence(&before)?;
        pixels.resize(self.payload_len, 0);
        // Keep the mapped pixel loads between the two header snapshots.
        std::sync::atomic::fence(Ordering::Acquire);
        read(self.offset, pixels)?;
        std::sync::atomic::fence(Ordering::Acquire);
        let mut after = [0; XSIM_FRAME_SHM_HEADER_SIZE];
        read(0, &mut after)?;
        let end = self.checked_sequence(&after)?;
        // Only a zero doorbell may use an unchanged geometry-only header.
        (before == after
            || (start != 0
                && end > start
                && before.get(..24) == after.get(..24)
                && before.get(60..) == after.get(60..)))
        .then_some(())
    }

    fn checked_sequence(&self, header: &RingHeader) -> Option<u64> {
        let word = |offset| {
            Some(u32::from_le_bytes(
                header.get(offset..)?.first_chunk().copied()?,
            ))
        };
        let long = |offset| {
            Some(u64::from_le_bytes(
                header.get(offset..)?.first_chunk().copied()?,
            ))
        };
        let size = u64::try_from(XSIM_FRAME_SHM_HEADER_SIZE).ok()?;
        let count = u64::from(word(12)?);
        let capacity = long(16)?;
        let relative = self.offset.checked_sub(size)?;
        if word(0)? != XSIM_FRAME_SHM_MAGIC
            || word(4)? != XSIM_FRAME_SHM_VERSION
            || u64::from(word(8)?) != size
            || count < 2
            || capacity == 0
            || u64::try_from(self.payload_len).ok()? > capacity
            || !relative.is_multiple_of(capacity)
            || relative / capacity >= count
        {
            return None;
        }
        let seq = long(24)?;
        if seq == 0 {
            return (self.seq == 0 && header.get(24..60)?.iter().all(|&b| b == 0)).then_some(0);
        }
        // Reserve the unpublished slot too: N+2 already permits writing N+3
        // over N in a three-slot ring. Measure from the doorbell, not the first read.
        let advanced = seq.checked_sub(self.seq)?;
        if advanced.checked_add(1)? >= count
            || u64::from(word(32)?) != (relative / capacity + advanced) % count
        {
            return None;
        }
        if advanced == 0
            && (word(36)? != self.width
                || word(40)? != self.height
                || word(44)? != self.bytes_per_row
                || word(48)? != self.pixel_format
                || long(52)? != u64::try_from(self.payload_len).ok()?)
        {
            return None;
        }
        Some(seq)
    }

    fn view<'a>(&self, pixels: &'a [u8]) -> FrameView<'a> {
        FrameView {
            seq: self.seq,
            width: self.width,
            height: self.height,
            bytes_per_row: self.bytes_per_row,
            pixel_format: self.pixel_format,
            transport: FrameTransport::ShmRing,
            received_at: self.received_at,
            pixels,
        }
    }
}

#[derive(Debug, Clone)]
enum StoredLatest {
    Inline(Arc<RawFrame>),
    Shm(ShmSlotMeta),
}

impl StoredLatest {
    fn seq(&self) -> u64 {
        match self {
            Self::Inline(frame) => frame.seq,
            Self::Shm(meta) => meta.seq,
        }
    }

    fn summary(&self) -> (u64, u32, u32, &'static str) {
        match self {
            Self::Inline(frame) => (
                frame.seq,
                frame.width,
                frame.height,
                frame.transport.as_str(),
            ),
            Self::Shm(meta) => (
                meta.seq,
                meta.width,
                meta.height,
                FrameTransport::ShmRing.as_str(),
            ),
        }
    }

    fn materialize(&self) -> Option<Arc<RawFrame>> {
        match self {
            Self::Inline(frame) => Some(Arc::clone(frame)),
            Self::Shm(meta) => materialize_shm_slot(meta).map(Arc::new),
        }
    }
}

fn materialize_shm_slot(meta: &ShmSlotMeta) -> Option<RawFrame> {
    let mut pixels = Vec::new();
    meta.read_pixels(&mut pixels)?;
    Some(RawFrame {
        seq: meta.seq,
        width: meta.width,
        height: meta.height,
        bytes_per_row: meta.bytes_per_row,
        pixel_format: meta.pixel_format,
        transport: FrameTransport::ShmRing,
        received_at: meta.received_at,
        pixels: Arc::from(pixels),
    })
}

/// JSON-serializable summary of one active `display_id` stream returned by `GET /displays`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayStreamSummary {
    pub display_id: u32,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub transport: String,
    pub frames_received: u64,
}

/// JSON-serializable server health report returned by `GET /health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "HealthReport preserves JSON wire telemetry flags for /health"
)]
pub struct HealthReport {
    pub ok: bool,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub transport: Option<String>,
    pub frames_received: u64,
    pub inline_frames: u64,
    pub shm_frames: u64,
    pub last_ingest_us: u64,
    pub last_inter_frame_us: u64,
    pub fps_x100: u64,
    pub input_connected: bool,
    #[serde(default)]
    pub audio_connected: bool,
    #[serde(default)]
    pub audio_frames_received: u64,
    #[serde(default)]
    pub audio_backend: Option<String>,
    #[serde(default)]
    pub display_ids: Vec<u32>,
    #[serde(default)]
    pub audio_opus_ready: bool,
}

#[derive(Debug, Default)]
struct DisplayBucket {
    latest: Option<StoredLatest>,
    frames_received: u64,
    inline_frames: u64,
    shm_frames: u64,
    last_ingest_us: u64,
    last_inter_frame_us: u64,
    recent_timestamps: VecDeque<Instant>,
}

#[derive(Debug)]
struct StoreInner {
    displays: BTreeMap<u32, DisplayBucket>,
    shutting_down: bool,
}

const SHM_RETRY: Duration = Duration::from_millis(20);
const SCREENSHOT_ATTEMPTS: u32 = 4;

#[derive(Debug)]
pub(crate) enum ScreenshotError {
    NoFrame,
    Retryable,
    Encode(String),
}

#[derive(Debug, PartialEq, Eq)]
struct PngKey {
    display_id: u32,
    generation: u64,
    seq: u64,
    orientation: DisplayOrientation,
    raw: bool,
}

#[derive(Debug)]
pub(crate) struct Screenshot {
    key: PngKey,
    pub(crate) bytes: Vec<u8>,
}

/// Concurrent latest-frame store waking blocked streamers without frame queueing backpressure.
#[derive(Debug)]
pub struct FrameStore {
    inner: Mutex<StoreInner>,
    cond: Condvar,
    keyframes: Condvar,
    png: Mutex<Option<Arc<Screenshot>>>,
    keyframe_gen: AtomicU64,
    orientation: AtomicU8,
}

impl Default for FrameStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameStore {
    /// Construct an empty [`FrameStore`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(StoreInner {
                displays: BTreeMap::new(),
                shutting_down: false,
            }),
            cond: Condvar::new(),
            keyframes: Condvar::new(),
            png: Mutex::default(),
            keyframe_gen: AtomicU64::new(0),
            orientation: AtomicU8::new(DisplayOrientation::Portrait as u8),
        }
    }

    /// Update display orientation independently of raw frame delivery.
    pub fn set_orientation(&self, orientation: DisplayOrientation) {
        self.orientation.store(orientation as u8, Ordering::Relaxed);
    }

    /// Return the device orientation used for screenshots and health telemetry.
    #[must_use]
    pub fn orientation(&self) -> DisplayOrientation {
        match self.orientation.load(Ordering::Relaxed) {
            1 => DisplayOrientation::LandscapeRight,
            2 => DisplayOrientation::PortraitUpsideDown,
            3 => DisplayOrientation::LandscapeLeft,
            _ => DisplayOrientation::Portrait,
        }
    }

    /// Request an `IDR` keyframe from every video stream; returns the new keyframe generation.
    pub fn request_keyframe(&self) -> u64 {
        // Bump under the store mutex so a waiter cannot check the generation and then miss the wake.
        let _guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = self
            .keyframe_gen
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        self.cond.notify_all();
        self.keyframes.notify_all();
        generation
    }

    /// Current keyframe-request generation (monotonic, starts at `0`).
    #[must_use]
    pub fn keyframe_gen(&self) -> u64 {
        self.keyframe_gen.load(Ordering::SeqCst)
    }

    /// Block up to `timeout` until `keyframe_gen() > last_kf_gen` or shutdown; returns whether a
    /// keyframe was requested.
    #[must_use]
    pub fn wait_keyframe_after(&self, last_kf_gen: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if self.keyframe_gen() > last_kf_gen {
                return true;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if guard.shutting_down || rem.is_zero() {
                return false;
            }
            let (next_guard, _res) = self
                .keyframes
                .wait_timeout(guard, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
    }

    /// Publish a freshly ingested inline frame on `display_id = 0` and wake subscribers.
    pub fn publish(&self, frame: RawFrame, ingest_us: u64) {
        self.publish_display(0, frame, ingest_us);
    }

    /// Publish a freshly ingested inline frame on `display_id` and wake subscribers.
    pub fn publish_display(&self, display_id: u32, frame: RawFrame, ingest_us: u64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bucket = guard.displays.entry(display_id).or_default();
        record_publish_metrics(bucket, frame.received_at, frame.transport, ingest_us);
        bucket.latest = Some(StoredLatest::Inline(Arc::new(frame)));
        self.cond.notify_all();
    }

    /// Publish an `XSSF` v2 `frames.shm` slot reference lazily on `display_id = 0`.
    pub fn publish_shm_slot(&self, meta: ShmSlotMeta, ingest_us: u64) {
        self.publish_shm_slot_display(0, meta, ingest_us);
    }

    /// Publish an `XSSF` v2 `frames.shm` slot reference lazily on `display_id`.
    pub fn publish_shm_slot_display(&self, display_id: u32, meta: ShmSlotMeta, ingest_us: u64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bucket = guard.displays.entry(display_id).or_default();
        record_publish_metrics(bucket, meta.received_at, FrameTransport::ShmRing, ingest_us);
        bucket.latest = Some(StoredLatest::Shm(meta));
        self.cond.notify_all();
    }

    /// Return the most recently published frame for primary display `0`, reading `frames.shm` lazily if needed.
    #[must_use]
    pub fn latest(&self) -> Option<Arc<RawFrame>> {
        self.latest_for_display(0)
    }

    /// Return the most recently published frame for `display_id`, reading `frames.shm` lazily if needed.
    #[must_use]
    pub fn latest_for_display(&self, display_id: u32) -> Option<Arc<RawFrame>> {
        let entry = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .displays
                .get(&display_id)
                .and_then(|bucket| bucket.latest.clone())
        };
        let entry = entry?;
        let frame = entry.materialize()?;
        self.check_generation(display_id, &entry)?;
        Some(frame)
    }

    // The ingest generation is local to the store, not part of the XSFR header.
    fn check_generation(&self, display_id: u32, entry: &StoredLatest) -> Option<()> {
        let StoredLatest::Shm(read) = entry else {
            return Some(());
        };
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let StoredLatest::Shm(current) = state.displays.get(&display_id)?.latest.as_ref()? else {
            return None;
        };
        (current.shm_gen == read.shm_gen && current.shm_path == read.shm_path).then_some(())
    }

    pub(crate) fn frame_black_stats(&self, display_id: u32) -> Option<FrameBlackStats> {
        let (_, entry) = self.screenshot_source(display_id, true)?;
        let mut scratch = Vec::new();
        let view = self.screenshot_view(display_id, &entry, &mut scratch)?;
        sample_black_stats(view)
    }

    pub(crate) fn screenshot_png(
        &self,
        display_id: u32,
        raw: bool,
    ) -> Result<Arc<Screenshot>, ScreenshotError> {
        let deadline = Instant::now() + SHM_RETRY * SCREENSHOT_ATTEMPTS;
        self.screenshot_with_retry(display_id, raw, |failed| {
            self.wait_retry(display_id, failed, deadline)
        })
    }

    fn screenshot_with_retry(
        &self,
        display_id: u32,
        raw: bool,
        mut retry: impl FnMut(&StoredLatest) -> Option<()>,
    ) -> Result<Arc<Screenshot>, ScreenshotError> {
        let mut scratch = Vec::new();
        for attempt in 1..=SCREENSHOT_ATTEMPTS {
            // Serialize cache misses, but never hold the cache while waiting for ingest.
            let mut cache = self
                .png
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (key, entry) = self
                .screenshot_source(display_id, raw)
                .ok_or(ScreenshotError::NoFrame)?;
            if let Some(cached) = &*cache
                && cached.key == key
            {
                return Ok(Arc::clone(cached));
            }
            let Some(view) = self.screenshot_view(display_id, &entry, &mut scratch) else {
                drop(cache);
                if attempt == SCREENSHOT_ATTEMPTS || retry(&entry).is_none() {
                    break;
                }
                continue;
            };
            let orientation = if raw {
                DisplayOrientation::Portrait
            } else {
                key.orientation
            };
            let bytes = crate::encode::encode_oriented_png(view, orientation)
                .map_err(ScreenshotError::Encode)?;
            let shot = Arc::new(Screenshot { key, bytes });
            *cache = Some(Arc::clone(&shot));
            return Ok(shot);
        }
        Err(ScreenshotError::Retryable)
    }

    fn screenshot_view<'a>(
        &self,
        display_id: u32,
        entry: &'a StoredLatest,
        scratch: &'a mut Vec<u8>,
    ) -> Option<FrameView<'a>> {
        match entry {
            StoredLatest::Inline(frame) => Some(frame.as_view()),
            StoredLatest::Shm(meta) => {
                meta.read_pixels(scratch)?;
                self.check_generation(display_id, entry)?;
                Some(meta.view(scratch))
            }
        }
    }

    // The publication count changes even when a rebind reuses the sequence.
    fn screenshot_source(&self, display_id: u32, raw: bool) -> Option<(PngKey, StoredLatest)> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bucket = state.displays.get(&display_id)?;
        let latest = bucket.latest.as_ref()?;
        let key = PngKey {
            display_id,
            generation: bucket.frames_received,
            seq: latest.seq(),
            orientation: self.orientation(),
            raw,
        };
        Some((key, latest.clone()))
    }

    /// Wait up to `timeout` for a published frame on primary display `0` with `seq > after_seq`.
    #[must_use]
    pub fn wait_next(&self, after_seq: u64, timeout: Duration) -> Option<Arc<RawFrame>> {
        self.wait_next_for_display(0, after_seq, timeout)
    }

    /// Wait up to `timeout` for a published frame on `display_id` with `seq > after_seq`.
    #[must_use]
    pub fn wait_next_for_display(
        &self,
        display_id: u32,
        after_seq: u64,
        timeout: Duration,
    ) -> Option<Arc<RawFrame>> {
        let deadline = Instant::now() + timeout;
        loop {
            let (entry, _) = self.wait_entry(display_id, after_seq, None, deadline)?;
            if let Some(frame) = entry.materialize()
                && self.check_generation(display_id, &entry).is_some()
            {
                return Some(frame);
            }
            self.wait_retry(display_id, &entry, deadline)?;
        }
    }

    /// Like [`Self::wait_next_for_display`] but reads `frames.shm` slots into `reader`'s reusable scratch.
    #[must_use]
    pub fn wait_next_for_display_into<'r>(
        &self,
        display_id: u32,
        after_seq: u64,
        timeout: Duration,
        reader: &'r mut ShmFrameReader,
    ) -> Option<MaterializedFrame<'r>> {
        self.wait_into(display_id, after_seq, None, timeout, reader)
            .map(|(frame, _)| frame)
    }

    // Ignore unrelated publications and already-pending IDR requests while
    // backing off. A missing file can become readable without a new publish.
    fn wait_retry(&self, display_id: u32, failed: &StoredLatest, deadline: Instant) -> Option<()> {
        let StoredLatest::Shm(old) = failed else {
            return None;
        };
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (state, _) = self.cond.wait_timeout_while(guard, remaining.min(SHM_RETRY), |state| {
            !state.shutting_down && matches!(
                state.displays.get(&display_id).and_then(|b| b.latest.as_ref()),
                Some(StoredLatest::Shm(meta)) if meta.seq == old.seq && meta.shm_gen == old.shm_gen
            )
        }).unwrap_or_else(std::sync::PoisonError::into_inner);
        (!state.shutting_down && Instant::now() < deadline).then_some(())
    }

    /// Wait for a frame newer than `after_seq`, or (when `last_kf_gen` is set) for a keyframe
    /// request newer than that generation, in which case the current latest frame is returned.
    fn wait_entry(
        &self,
        display_id: u32,
        after_seq: u64,
        last_kf_gen: Option<u64>,
        deadline: Instant,
    ) -> Option<(StoredLatest, bool)> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !guard.shutting_down {
            let forced = last_kf_gen.is_some_and(|last| self.keyframe_gen() > last);
            if let Some(latest) = guard
                .displays
                .get(&display_id)
                .and_then(|b| b.latest.as_ref())
                && (latest.seq() > after_seq || forced)
            {
                return Some((latest.clone(), forced));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let (next_guard, _wait_res) = self
                .cond
                .wait_timeout(guard, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
        None
    }

    /// Like [`Self::wait_next_for_display_into`] but also returns immediately (with the current
    /// latest frame) when `keyframe_gen() > last_kf_gen`.
    ///
    /// The returned flag is `true` when a keyframe request newer than `last_kf_gen` is pending,
    /// meaning the caller must emit an `IDR` (`force_idr`) and advance its `last_kf_gen`.
    #[must_use]
    pub fn wait_next_or_keyframe_into<'r>(
        &self,
        display_id: u32,
        last_seq: u64,
        last_kf_gen: u64,
        timeout: Duration,
        reader: &'r mut ShmFrameReader,
    ) -> Option<(MaterializedFrame<'r>, bool)> {
        self.wait_into(display_id, last_seq, Some(last_kf_gen), timeout, reader)
    }

    fn wait_into<'r>(
        &self,
        display_id: u32,
        last_seq: u64,
        last_kf_gen: Option<u64>,
        timeout: Duration,
        reader: &'r mut ShmFrameReader,
    ) -> Option<(MaterializedFrame<'r>, bool)> {
        let deadline = Instant::now() + timeout;
        loop {
            let (entry, forced) = self.wait_entry(display_id, last_seq, last_kf_gen, deadline)?;
            let ok = match &entry {
                StoredLatest::Inline(_) => true,
                StoredLatest::Shm(meta) => reader.fill(meta).is_some(),
            };
            if ok && self.check_generation(display_id, &entry).is_some() {
                let frame = match entry {
                    StoredLatest::Inline(frame) => MaterializedFrame::Inline(frame),
                    StoredLatest::Shm(meta) => {
                        MaterializedFrame::Borrowed(meta.view(&reader.scratch))
                    }
                };
                return Some((frame, forced));
            }
            self.wait_retry(display_id, &entry, deadline)?;
        }
    }

    /// List summaries of all currently active display streams sorted by `display_id`.
    #[must_use]
    pub fn displays(&self) -> Vec<DisplayStreamSummary> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .displays
            .iter()
            .filter_map(|(&display_id, bucket)| {
                let latest = bucket.latest.as_ref()?;
                let (seq, width, height, tr) = latest.summary();
                Some(DisplayStreamSummary {
                    display_id,
                    seq,
                    width,
                    height,
                    transport: tr.to_owned(),
                    frames_received: bucket.frames_received,
                })
            })
            .collect()
    }

    /// Wake all blocked streamers and mark the store as shutting down.
    pub fn mark_shutdown(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.shutting_down = true;
        self.keyframes.notify_all();
        self.cond.notify_all();
    }

    /// Check whether shutdown has been signaled on this store.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.shutting_down
    }

    /// Block up to `timeout` until shutdown is signaled on this store, returning the flag state.
    #[must_use]
    pub fn wait_shutdown(&self, timeout: Duration) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.shutting_down {
            return true;
        }
        let (next_guard, _res) = self
            .keyframes
            .wait_timeout_while(guard, timeout, |state| !state.shutting_down)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        next_guard.shutting_down
    }

    /// Snapshot current health metrics for `/health`.
    #[must_use]
    pub fn health(&self, input_connected: bool) -> HealthReport {
        self.health_with_audio(input_connected, false, 0, None)
    }

    /// Snapshot current health metrics including audio state for `/health` on primary display `0`.
    #[must_use]
    pub fn health_with_audio(
        &self,
        input_connected: bool,
        audio_connected: bool,
        audio_frames_received: u64,
        audio_backend: Option<String>,
    ) -> HealthReport {
        self.health_for_display(
            0,
            input_connected,
            audio_connected,
            audio_frames_received,
            audio_backend,
            false,
        )
    }

    /// Snapshot current health metrics for `display_id` including audio & Opus readiness.
    #[must_use]
    pub fn health_for_display(
        &self,
        display_id: u32,
        input_connected: bool,
        audio_connected: bool,
        audio_frames_received: u64,
        audio_backend: Option<String>,
        audio_opus_ready: bool,
    ) -> HealthReport {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let display_ids: Vec<u32> = guard.displays.keys().copied().collect();
        let bucket = guard.displays.get(&display_id);
        let (seq, width, height, transport) = match bucket.and_then(|b| b.latest.as_ref()) {
            Some(latest) => {
                let (s, w, h, tr) = latest.summary();
                (s, w, h, Some(tr.to_owned()))
            }
            None => (0, 0, 0, None),
        };
        let fps_x100 = bucket.map_or(0, |b| compute_fps_x100(&b.recent_timestamps));
        HealthReport {
            ok: !guard.shutting_down,
            seq,
            width,
            height,
            transport,
            frames_received: bucket.map_or(0, |b| b.frames_received),
            inline_frames: bucket.map_or(0, |b| b.inline_frames),
            shm_frames: bucket.map_or(0, |b| b.shm_frames),
            last_ingest_us: bucket.map_or(0, |b| b.last_ingest_us),
            last_inter_frame_us: bucket.map_or(0, |b| b.last_inter_frame_us),
            fps_x100,
            input_connected,
            audio_connected,
            audio_frames_received,
            audio_backend,
            display_ids,
            audio_opus_ready,
        }
    }
}

fn record_publish_metrics(
    guard: &mut DisplayBucket,
    now: Instant,
    transport: FrameTransport,
    ingest_us: u64,
) {
    guard.last_inter_frame_us = guard.recent_timestamps.back().map_or(0, |prev| {
        u64::try_from(now.saturating_duration_since(*prev).as_micros()).unwrap_or(u64::MAX)
    });
    if guard.recent_timestamps.len() >= FPS_WINDOW_SAMPLES {
        let _popped = guard.recent_timestamps.pop_front();
    }
    guard.recent_timestamps.push_back(now);
    guard.frames_received = guard.frames_received.saturating_add(1);
    match transport {
        FrameTransport::Inline => guard.inline_frames = guard.inline_frames.saturating_add(1),
        FrameTransport::ShmRing => guard.shm_frames = guard.shm_frames.saturating_add(1),
    }
    guard.last_ingest_us = ingest_us;
}

fn compute_fps_x100(samples: &VecDeque<Instant>) -> u64 {
    if samples.len() < 2 {
        return 0;
    }
    let (Some(first), Some(last)) = (samples.front(), samples.back()) else {
        return 0;
    };
    let span_us =
        u64::try_from(last.saturating_duration_since(*first).as_micros()).unwrap_or(u64::MAX);
    if span_us == 0 {
        return 0;
    }
    let intervals = u64::try_from(samples.len().saturating_sub(1)).unwrap_or(1);
    intervals.saturating_mul(100_000_000) / span_us
}

/// Pure-black pixel percentages (`0..=100`) across halves, outer corners, and edge strips of a `BGRA` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBlackStats {
    pub top: u8,
    pub bottom: u8,
    pub corners: u8,
    pub edge_max: u8,
}

/// Sample pure-black pixel percentages (`0..=100`) for top and bottom halves of a `BGRA` frame.
#[must_use]
pub fn sample_frame_black_halves(frame: &RawFrame) -> Option<(u8, u8)> {
    let stats = sample_frame_black_stats(frame)?;
    Some((stats.top, stats.bottom))
}

/// Sample pure-black pixel percentages (`0..=100`) for halves, rounded bezel corners, and edge strips.
#[must_use]
pub fn sample_frame_black_stats(frame: &RawFrame) -> Option<FrameBlackStats> {
    sample_black_stats(frame.as_view())
}

fn sample_black_stats(frame: FrameView<'_>) -> Option<FrameBlackStats> {
    let w = usize::try_from(frame.width).ok()?;
    let h = usize::try_from(frame.height).ok()?;
    let stride = usize::try_from(frame.bytes_per_row).ok()?;
    if w < 16 || h < 32 || stride < w.checked_mul(4)? {
        return None;
    }
    if frame.pixels.len() < stride.checked_mul(h)? {
        return None;
    }
    let half_h = h / 2;
    let top = sample_box_black_pct(frame.pixels, stride, (0, w), (0, half_h), 16)?;
    let bottom = sample_box_black_pct(frame.pixels, stride, (0, w), (half_h, h), 16)?;
    let corners = sample_corners_black_pct(frame.pixels, stride, w, h)?;
    let edge_max = sample_edge_max_black_pct(frame.pixels, stride, w, h)?;
    Some(FrameBlackStats {
        top,
        bottom,
        corners,
        edge_max,
    })
}

fn sample_corners_black_pct(pixels: &[u8], stride: usize, w: usize, h: usize) -> Option<u8> {
    let corner = (w.min(h) / 64).clamp(4, 24);
    let x_right = w.checked_sub(corner)?;
    let y_bot = h.checked_sub(corner)?;
    let mut scores = [
        sample_box_black_pct(pixels, stride, (0, corner), (0, corner), 8)?,
        sample_box_black_pct(pixels, stride, (x_right, w), (0, corner), 8)?,
        sample_box_black_pct(pixels, stride, (0, corner), (y_bot, h), 8)?,
        sample_box_black_pct(pixels, stride, (x_right, w), (y_bot, h), 8)?,
    ];
    scores.sort_unstable();
    // Require at least two black corners (rounded bezel artifact) so one corner badge reads 0%.
    scores.get(2).copied()
}

fn sample_edge_max_black_pct(pixels: &[u8], stride: usize, w: usize, h: usize) -> Option<u8> {
    let band_h = (h / 20).clamp(2, h / 4);
    let band_w = (w / 16).clamp(2, w / 4);
    let half_w = w / 2;
    let half_h = h / 2;
    let y_bot = h.checked_sub(band_h)?;
    let x_right = w.checked_sub(band_w)?;
    let strips = [
        ((0, half_w), (0, band_h)),
        ((half_w, w), (0, band_h)),
        ((0, half_w), (y_bot, h)),
        ((half_w, w), (y_bot, h)),
        ((0, band_w), (0, half_h)),
        ((0, band_w), (half_h, h)),
        ((x_right, w), (0, half_h)),
        ((x_right, w), (half_h, h)),
    ];
    let mut max_pct = 0_u8;
    for (x_range, y_range) in strips {
        max_pct = max_pct.max(sample_box_black_pct(pixels, stride, x_range, y_range, 12)?);
    }
    Some(max_pct)
}

fn sample_box_black_pct(
    pixels: &[u8],
    stride: usize,
    x_range: (usize, usize),
    y_range: (usize, usize),
    grid: usize,
) -> Option<u8> {
    let (x_start, x_end) = x_range;
    let (y_start, y_end) = y_range;
    let x_span = x_end.checked_sub(x_start)?;
    let y_span = y_end.checked_sub(y_start)?;
    if x_span == 0 || y_span == 0 || grid == 0 {
        return None;
    }
    let mut total = 0_u64;
    let mut black = 0_u64;
    for gy in 0..grid {
        let y = y_start.checked_add(y_span.checked_mul(gy)? / grid)?;
        let row = y.checked_mul(stride)?;
        for gx in 0..grid {
            let x = x_start.checked_add(x_span.checked_mul(gx)? / grid)?;
            let off = row.checked_add(x.checked_mul(4)?)?;
            let px = pixels.get(off..off.checked_add(4)?)?;
            total = total.saturating_add(1);
            if *px.first()? < 8 && *px.get(1)? < 8 && *px.get(2)? < 8 {
                black = black.saturating_add(1);
            }
        }
    }
    u8::try_from(black.saturating_mul(100) / total.max(1)).ok()
}

#[cfg(test)]
pub(crate) fn test_ring_header(capacity: u64, seq: u64, slot: u32, side: u32) -> RingHeader {
    let mut header = [0; XSIM_FRAME_SHM_HEADER_SIZE];
    header[0..4].copy_from_slice(&XSIM_FRAME_SHM_MAGIC.to_le_bytes());
    header[4..8].copy_from_slice(&XSIM_FRAME_SHM_VERSION.to_le_bytes());
    header[8..12].copy_from_slice(&64_u32.to_le_bytes());
    header[12..16].copy_from_slice(&3_u32.to_le_bytes());
    header[16..24].copy_from_slice(&capacity.to_le_bytes());
    if seq != 0 {
        header[24..32].copy_from_slice(&seq.to_le_bytes());
        header[32..36].copy_from_slice(&slot.to_le_bytes());
        header[36..40].copy_from_slice(&side.to_le_bytes());
        header[40..44].copy_from_slice(&side.to_le_bytes());
        header[44..48].copy_from_slice(&(side * 4).to_le_bytes());
        header[48..52].copy_from_slice(&crate::ingest::XSIM_FRAME_BGRA.to_le_bytes());
        header[52..60].copy_from_slice(&(u64::from(side).pow(2) * 4).to_le_bytes());
    }
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_and_tracks_shm_and_inline_counts() {
        let store = FrameStore::new();
        let t0 = Instant::now();
        store.publish(
            RawFrame {
                seq: 1,
                width: 16,
                height: 16,
                bytes_per_row: 64,
                pixel_format: 0x4247_5241,
                transport: FrameTransport::ShmRing,
                received_at: t0,
                pixels: Arc::from(vec![0; 1024]),
            },
            42,
        );
        store.publish(
            RawFrame {
                seq: 2,
                width: 16,
                height: 16,
                bytes_per_row: 64,
                pixel_format: 0x4247_5241,
                transport: FrameTransport::Inline,
                received_at: t0 + Duration::from_millis(50),
                pixels: Arc::from(vec![1; 1024]),
            },
            15,
        );
        let h = store.health(true);
        assert!(h.ok);
        assert_eq!(h.seq, 2);
        assert_eq!(h.transport.as_deref(), Some("inline"));
        assert_eq!(h.frames_received, 2);
        assert_eq!(h.shm_frames, 1);
        assert_eq!(h.inline_frames, 1);
        assert_eq!(h.last_ingest_us, 15);
        assert_eq!(h.last_inter_frame_us, 50_000);
        assert_eq!(h.fps_x100, 2000);
        assert!(h.input_connected);
    }

    #[test]
    fn lazy_shm_slot_publish_reads_pixels_only_on_consumer_access() {
        let pid = std::process::id();
        let shm_path = PathBuf::from(format!("/tmp/xsim-serve-lazy-{pid}.shm"));
        let expected = vec![0x5c_u8; 8 * 8 * 4];
        let mut backing = vec![0_u8; 64 + 4096];
        backing[..64].copy_from_slice(&test_ring_header(4096, 7, 0, 8));
        backing[64..64 + expected.len()].copy_from_slice(&expected);
        std::fs::write(&shm_path, &backing).expect("write shm backing");

        let store = FrameStore::new();
        store.publish_shm_slot(
            ShmSlotMeta {
                shm_path: shm_path.clone(),
                shm_gen: 1,
                offset: 64,
                payload_len: expected.len(),
                seq: 7,
                width: 8,
                height: 8,
                bytes_per_row: 32,
                pixel_format: 0x4247_5241,
                received_at: Instant::now(),
            },
            4,
        );
        let h = store.health(false);
        assert_eq!((h.seq, h.shm_frames, h.width, h.height), (7, 1, 8, 8));
        assert_eq!(h.transport.as_deref(), Some("shm_ring"));

        let materialized = store.latest().expect("lazy materialize");
        assert_eq!(materialized.seq, 7);
        assert_eq!(materialized.pixels.as_ref(), expected.as_slice());
        drop(std::fs::remove_file(&shm_path));
    }

    fn slot_meta(path: &Path, seq: u64) -> ShmSlotMeta {
        slot_meta_gen(path, seq, 1)
    }

    fn slot_meta_gen(path: &Path, seq: u64, shm_gen: u64) -> ShmSlotMeta {
        ShmSlotMeta {
            shm_path: path.to_path_buf(),
            shm_gen,
            offset: 64,
            payload_len: 8 * 8 * 4,
            seq,
            width: 8,
            height: 8,
            bytes_per_row: 32,
            pixel_format: 0x4247_5241,
            received_at: Instant::now(),
        }
    }

    fn write_backing(path: &Path, seq: u64, fill: u8) {
        let mut backing = test_ring_header(256, seq, 0, 8).to_vec();
        backing.extend(std::iter::repeat_n(fill, 8 * 8 * 4));
        std::fs::write(path, backing).expect("write shm backing");
    }

    fn publish_test_slot(file: &File, seq: u64, value: u8) {
        let slot = u32::try_from(seq % 3).unwrap();
        let header = test_ring_header(256, seq, slot, 8);
        file.write_all_at(&[value; 256], 64 + u64::from(slot) * 256)
            .unwrap();
        file.write_all_at(&header, 0).unwrap();
    }

    #[test]
    fn torn_slot_is_rejected_by_mapped_and_file_reads_until_a_fresh_publication() {
        let path = PathBuf::from(format!("/tmp/xsim-torn-{}.shm", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len(64 + 3 * 256).unwrap();
        let map = ShmMmap::open(&path).unwrap();
        let old = slot_meta(&path, 6);
        let mut pixels = Vec::new();
        for mapped in [false, true] {
            publish_test_slot(&file, 6, 6);
            let read = |offset, dst: &mut [u8]| {
                if mapped {
                    map.read_into(offset, dst)
                } else {
                    file.read_exact_at(dst, offset).ok()
                }
            };
            let result = old.copy_checked(&mut pixels, |offset, dst| {
                if offset == 0 {
                    return read(offset, dst);
                }
                read(offset, &mut dst[..128])?;
                publish_test_slot(&file, 8, 8);
                // The writer starts N+3 without publishing its header yet.
                file.write_all_at(&[9; 128], offset + 128).unwrap();
                read(offset + 128, &mut dst[128..])
            });
            assert!(result.is_none());
            assert_eq!(&pixels[..128], &[6; 128]);
            assert_eq!(&pixels[128..], &[9; 128]);
        }
        let store = FrameStore::new();
        let mut reader = ShmFrameReader::new();
        store.publish_shm_slot(old.clone(), 0);
        assert!(reader.read_slot(&old).is_none());
        assert!(store.latest().is_none());
        assert!(matches!(
            store.screenshot_png(0, false),
            Err(ScreenshotError::Retryable)
        ));
        let mut fresh = slot_meta(&path, 8);
        fresh.offset += 2 * 256;
        store.publish_shm_slot(fresh.clone(), 0);
        assert_eq!(reader.read_slot(&fresh).unwrap().pixels, &[8; 256]);
        assert_eq!(store.latest().unwrap().pixels.as_ref(), &[8; 256]);
        assert!(store.screenshot_png(0, false).is_ok());
        assert_eq!(reader.maps_opened(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn skipped_sequence_invalidates_the_old_slot_before_overwrite() {
        let path = PathBuf::from(format!("/tmp/xsim-shm-skip-{}.shm", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len(64 + 3 * 256).unwrap();
        let map = ShmMmap::open(&path).unwrap();
        let old = slot_meta(&path, 6);
        let mut pixels = Vec::new();
        for mapped in [false, true] {
            publish_test_slot(&file, 6, 6);
            let read = |offset, dst: &mut [u8]| {
                if mapped {
                    map.read_into(offset, dst)
                } else {
                    file.read_exact_at(dst, offset).ok()
                }
            };
            let result = old.copy_checked(&mut pixels, |offset, dst| {
                if offset == 0 {
                    return read(offset, dst);
                }
                read(offset, &mut dst[..128])?;
                publish_test_slot(&file, 7, 7);
                // Skip 8, invalidate 7, then start overwriting 6 with 9.
                file.write_all_at(&0_u64.to_le_bytes(), 24).unwrap();
                file.write_all_at(&[9; 128], offset + 128).unwrap();
                read(offset + 128, &mut dst[128..])
            });
            assert!(result.is_none());
            assert_eq!(&pixels[..128], &[6; 128]);
            assert_eq!(&pixels[128..], &[9; 128]);
            assert!(old.read_pixels(&mut pixels).is_none());
        }
        let geometry = test_ring_header(256, 0, 0, 8);
        assert_eq!(old.checked_sequence(&geometry), None);
        assert_eq!(slot_meta(&path, 0).checked_sequence(&geometry), Some(0));
        publish_test_slot(&file, 9, 9);
        slot_meta(&path, 9).read_pixels(&mut pixels).unwrap();
        assert_eq!(pixels, [9; 256]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn health_stats_use_only_valid_slots_on_the_requested_display() {
        let path = PathBuf::from(format!("/tmp/xsim-health-{}.shm", std::process::id()));
        let store = FrameStore::new();
        let mut backing = test_ring_header(4096, 6, 0, 32).to_vec();
        backing.resize(64 + 4096, 0);
        std::fs::write(&path, &backing).unwrap();
        let meta = ShmSlotMeta {
            payload_len: 4096,
            width: 32,
            height: 32,
            bytes_per_row: 128,
            ..slot_meta(&path, 6)
        };
        store.publish_shm_slot_display(2, meta, 0);
        assert_eq!(store.frame_black_stats(0), None);
        let stats = store.frame_black_stats(2).unwrap();
        assert_eq!((stats.top, stats.bottom), (100, 100));
        assert_eq!(
            Some(stats),
            sample_frame_black_stats(&store.latest_for_display(2).unwrap())
        );
        std::fs::write(&path, test_ring_header(4096, 9, 0, 32)).unwrap();
        assert_eq!(store.frame_black_stats(2), None);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn screenshot_retries_a_rejected_slot_with_the_new_publication_key() {
        let path = PathBuf::from(format!("/tmp/xsim-png-retry-{}.shm", std::process::id()));
        let store = FrameStore::new();
        assert!(matches!(
            store.screenshot_png(2, false),
            Err(ScreenshotError::NoFrame)
        ));
        write_backing(&path, 9, 9);
        store.publish_shm_slot_display(2, slot_meta(&path, 6), 0);
        let shot = store
            .screenshot_with_retry(2, false, |failed| {
                assert_eq!(failed.seq(), 6);
                assert!(store.png.try_lock().is_ok());
                store.publish_shm_slot_display(2, slot_meta(&path, 9), 0);
                store.wait_retry(2, failed, Instant::now() + SHM_RETRY)
            })
            .unwrap();
        assert_eq!((shot.key.seq, shot.key.generation), (9, 2));
        assert!(Arc::ptr_eq(&shot, &store.screenshot_png(2, false).unwrap()));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn post_copy_check_accepts_one_advance_but_rejects_a_rebind() {
        let path = PathBuf::from(format!("/tmp/xsim-advance-{}.shm", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let store = FrameStore::new();
        let old = slot_meta(&path, 6);
        store.publish_shm_slot(old.clone(), 0);
        publish_test_slot(&file, 6, 6);
        let mut pixels = Vec::new();
        old.copy_checked(&mut pixels, |offset, dst| {
            file.read_exact_at(dst, offset).unwrap();
            if offset != 0 {
                publish_test_slot(&file, 7, 7);
            }
            Some(())
        })
        .unwrap();
        assert_eq!(pixels, [6; 256]);
        let entry = StoredLatest::Shm(old);
        assert!(store.check_generation(0, &entry).is_some());
        store.publish_shm_slot(slot_meta_gen(&path, 6, 2), 0);
        assert!(store.check_generation(0, &entry).is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn shm_frame_reader_reuses_scratch_and_fd_across_frames() {
        let path =
            PathBuf::from("/tmp").join(format!("xsim-reader-reuse-{}.shm", std::process::id()));
        write_backing(&path, 1, 0x11);
        let mut reader = ShmFrameReader::new();
        let first = reader.read_slot(&slot_meta(&path, 1)).expect("first");
        assert!(first.pixels.iter().all(|&b| b == 0x11));
        let (ptr1, ino1) = (reader.scratch_ptr(), reader.cached_ino());
        let file = File::options().write(true).open(&path).unwrap();
        file.write_all_at(&test_ring_header(256, 2, 0, 8), 0)
            .unwrap();
        let second = reader.read_slot(&slot_meta(&path, 2)).expect("second");
        assert_eq!(second.seq, 2);
        assert_eq!(reader.scratch_ptr(), ptr1);
        assert_eq!(reader.cached_ino(), ino1);
        assert!(ino1.is_some());
        drop(std::fs::remove_file(&path));
    }

    #[test]
    fn shm_frame_reader_recovers_when_shm_replaced_by_new_inode() {
        let path =
            PathBuf::from("/tmp").join(format!("xsim-reader-swap-{}.shm", std::process::id()));
        let tmp = path.with_extension("new");
        write_backing(&path, 1, 0x22);
        let mut reader = ShmFrameReader::new();
        let ino_old = {
            let view = reader.read_slot(&slot_meta(&path, 1)).expect("old");
            assert!(view.pixels.iter().all(|&b| b == 0x22));
            reader.cached_ino()
        };
        write_backing(&tmp, 3, 0x33);
        std::fs::rename(&tmp, &path).expect("replace shm");
        // Same generation: the reader keeps its mapping and must NOT stat the path per frame.
        let stale = reader.read_slot(&slot_meta(&path, 1)).expect("stale map");
        assert!(stale.pixels.iter().all(|&b| b == 0x22));
        let view = reader.read_slot(&slot_meta_gen(&path, 3, 2)).expect("new");
        assert!(view.pixels.iter().all(|&b| b == 0x33));
        assert_ne!(reader.cached_ino(), ino_old);
        drop(std::fs::remove_file(&path));
    }

    #[test]
    fn wait_next_into_returns_borrowed_shm_and_inline_frames() {
        let path =
            PathBuf::from("/tmp").join(format!("xsim-reader-wait-{}.shm", std::process::id()));
        write_backing(&path, 1, 0x44);
        let store = FrameStore::new();
        store.publish_shm_slot(slot_meta(&path, 1), 1);
        let mut reader = ShmFrameReader::new();
        let got = store
            .wait_next_for_display_into(0, 0, Duration::from_millis(100), &mut reader)
            .expect("shm frame");
        assert!(matches!(got, MaterializedFrame::Borrowed(_)));
        assert!(got.as_view().pixels.iter().all(|&b| b == 0x44));
        drop(got);

        store.publish(
            RawFrame {
                seq: 2,
                width: 8,
                height: 8,
                bytes_per_row: 32,
                pixel_format: 0x4247_5241,
                transport: FrameTransport::Inline,
                received_at: Instant::now(),
                pixels: Arc::from(vec![0x55_u8; 8 * 8 * 4]),
            },
            2,
        );
        let inline = store
            .wait_next_for_display_into(0, 1, Duration::from_millis(100), &mut reader)
            .expect("inline frame");
        assert!(matches!(inline, MaterializedFrame::Inline(_)));
        assert_eq!(inline.as_view().seq, 2);
        assert!(inline.as_view().pixels.iter().all(|&b| b == 0x55));
        drop(std::fs::remove_file(&path));
    }

    #[test]
    fn drawing_on_a_viewer_copy_never_changes_the_shared_slot() {
        let path = PathBuf::from(format!(
            "/tmp/xsim-private-layer-{}.shm",
            std::process::id()
        ));
        write_backing(&path, 1, 0x61);
        let meta = slot_meta(&path, 1);
        let mut reader = ShmFrameReader::new();
        let frame = reader
            .painted_slot(&meta, |pixels| pixels.fill(0x42))
            .unwrap();
        assert!(frame.pixels.iter().all(|v| *v == 0x42));
        assert!(
            reader
                .read_slot(&meta)
                .unwrap()
                .pixels
                .iter()
                .all(|v| *v == 0x61)
        );
        let stale = slot_meta(&path, 2);
        assert!(
            reader
                .painted_slot(&stale, |_| panic!("invalid frame painted"))
                .is_none()
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn shm_frame_reader_maps_once_and_remaps_on_gen_path_or_growth() {
        let dir = PathBuf::from("/tmp");
        let path = dir.join(format!("xsim-reader-gen-{}.shm", std::process::id()));
        write_backing(&path, 1, 0x61);
        let mut reader = ShmFrameReader::new();
        let writer = File::options().write(true).open(&path).unwrap();
        for seq in 1..=50 {
            writer
                .write_all_at(&test_ring_header(256, seq, 0, 8), 0)
                .unwrap();
            let view = reader.read_slot(&slot_meta(&path, seq)).expect("frame");
            assert!(view.pixels.iter().all(|&b| b == 0x61));
        }
        assert_eq!(reader.maps_opened(), 1, "steady state must not remap");
        assert_eq!(reader.cached_gen(), Some(1));

        // Delete the path: a mapped reader keeps serving frames without touching the filesystem.
        std::fs::remove_file(&path).expect("unlink");
        assert!(reader.read_slot(&slot_meta(&path, 50)).is_some());
        assert_eq!(reader.maps_opened(), 1);

        // New generation + new content remaps exactly once.
        write_backing(&path, 52, 0x62);
        let view = reader
            .read_slot(&slot_meta_gen(&path, 52, 2))
            .expect("gen2");
        assert!(view.pixels.iter().all(|&b| b == 0x62));
        assert_eq!(reader.maps_opened(), 2);
        assert_eq!(reader.cached_gen(), Some(2));

        // Path change remaps.
        let other = dir.join(format!("xsim-reader-gen-b-{}.shm", std::process::id()));
        write_backing(&other, 53, 0x63);
        let view = reader
            .read_slot(&slot_meta_gen(&other, 53, 2))
            .expect("path");
        assert!(view.pixels.iter().all(|&b| b == 0x63));
        assert_eq!(reader.maps_opened(), 3);

        // File growth beyond the mapped bounds remaps automatically even with an unchanged gen.
        let mut grown = std::fs::read(&other).expect("read");
        grown[..64].copy_from_slice(&test_ring_header(256, 54, 1, 8));
        grown.extend(std::iter::repeat_n(0x64_u8, 8 * 8 * 4));
        let writer = File::options().write(true).open(&other).unwrap();
        writer.write_all_at(&grown, 0).expect("grow");
        let mut meta = slot_meta_gen(&other, 54, 2);
        meta.offset = 64 + 8 * 8 * 4;
        let view = reader.read_slot(&meta).expect("grown slot");
        assert!(view.pixels.iter().all(|&b| b == 0x64));
        assert_eq!(reader.maps_opened(), 4);
        drop(std::fs::remove_file(&path));
        drop(std::fs::remove_file(&other));
    }

    #[test]
    fn keyframe_request_wakes_waiter_and_reuses_latest_frame() {
        let store = Arc::new(FrameStore::new());
        store.publish(
            RawFrame {
                seq: 5,
                width: 8,
                height: 8,
                bytes_per_row: 32,
                pixel_format: 0x4247_5241,
                transport: FrameTransport::Inline,
                received_at: Instant::now(),
                pixels: Arc::from(vec![9_u8; 8 * 8 * 4]),
            },
            1,
        );
        let mut reader = ShmFrameReader::new();
        // No new frame and no keyframe request: times out.
        assert!(
            store
                .wait_next_or_keyframe_into(0, 5, 0, Duration::from_millis(20), &mut reader)
                .is_none()
        );
        let gen_after = store.request_keyframe();
        assert_eq!((gen_after, store.keyframe_gen()), (1, 1));
        let (frame, forced) = store
            .wait_next_or_keyframe_into(0, 5, 0, Duration::from_millis(500), &mut reader)
            .expect("keyframe returns latest");
        assert!(forced);
        assert_eq!(frame.as_view().seq, 5);
        drop(frame);
        // Caller acknowledged generation 1: now it blocks again.
        assert!(
            store
                .wait_next_or_keyframe_into(0, 5, 1, Duration::from_millis(20), &mut reader)
                .is_none()
        );

        // A blocked waiter is woken promptly by a keyframe request from another thread.
        let store_c = Arc::clone(&store);
        let waker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            store_c.request_keyframe();
        });
        let t0 = Instant::now();
        let (_frame, forced) = store
            .wait_next_or_keyframe_into(0, 5, 1, Duration::from_secs(5), &mut reader)
            .expect("woken");
        assert!(forced && t0.elapsed() < Duration::from_secs(2));
        waker.join().expect("waker");

        // New frames are returned unforced.
        let before = store.keyframe_gen();
        store.publish(
            RawFrame {
                seq: 6,
                width: 8,
                height: 8,
                bytes_per_row: 32,
                pixel_format: 0x4247_5241,
                transport: FrameTransport::Inline,
                received_at: Instant::now(),
                pixels: Arc::from(vec![7_u8; 8 * 8 * 4]),
            },
            1,
        );
        let (frame, forced) = store
            .wait_next_or_keyframe_into(0, 5, before, Duration::from_millis(100), &mut reader)
            .expect("new frame");
        assert!(!forced);
        assert_eq!(frame.as_view().seq, 6);
    }

    #[test]
    fn wait_keyframe_after_times_out_or_wakes() {
        let store = Arc::new(FrameStore::new());
        assert!(!store.wait_keyframe_after(0, Duration::from_millis(20)));
        let store_c = Arc::clone(&store);
        let waker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            store_c.request_keyframe();
        });
        assert!(store.wait_keyframe_after(0, Duration::from_secs(5)));
        waker.join().expect("waker");
        assert!(!store.wait_keyframe_after(1, Duration::from_millis(10)));
    }

    #[test]
    fn sample_frame_black_halves_distinguishes_full_half_and_black() {
        let (w, h) = (32_u32, 32_u32);
        let row_bytes = 128_usize;
        let half_bytes = 16 * row_bytes;
        let make = |top_rgb: [u8; 4], bot_rgb: [u8; 4]| {
            let mut pixels = vec![0_u8; 32 * row_bytes];
            for (idx, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let src = if idx * 4 < half_bytes {
                    top_rgb
                } else {
                    bot_rgb
                };
                px.copy_from_slice(&src);
            }
            RawFrame {
                seq: 1,
                width: w,
                height: h,
                bytes_per_row: 128,
                pixel_format: 0x4247_5241,
                transport: FrameTransport::Inline,
                received_at: Instant::now(),
                pixels: Arc::from(pixels),
            }
        };
        assert_eq!(
            sample_frame_black_halves(&make([255, 255, 255, 255], [255, 255, 255, 255])),
            Some((0, 0))
        );
        assert_eq!(
            sample_frame_black_halves(&make([200, 200, 200, 255], [0, 0, 0, 255])),
            Some((0, 100))
        );
        assert_eq!(
            sample_frame_black_halves(&make([3, 3, 3, 255], [0, 0, 0, 255])),
            Some((100, 100))
        );
    }

    #[test]
    fn sample_frame_black_stats_detects_rounded_corners_and_status_bar_rect() {
        let (w, h) = (128_usize, 128_usize);
        let stride = w * 4;
        let make = |paint: &dyn Fn(usize, usize) -> bool| {
            let mut pixels = vec![255_u8; h * stride];
            for (idx, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if paint(idx % w, idx / w) {
                    px.copy_from_slice(&[0, 0, 0, 255]);
                }
            }
            RawFrame {
                seq: 1,
                width: 128,
                height: 128,
                bytes_per_row: u32::try_from(stride).unwrap(),
                pixel_format: 0x4247_5241,
                transport: FrameTransport::Inline,
                received_at: Instant::now(),
                pixels: Arc::from(pixels),
            }
        };

        assert_eq!(
            sample_frame_black_stats(&make(&|_, _| false)),
            Some(FrameBlackStats {
                top: 0,
                bottom: 0,
                corners: 0,
                edge_max: 0,
            })
        );
        let one_corner = sample_frame_black_stats(&make(&|x, y| x < 8 && y < 8)).unwrap();
        assert_eq!(one_corner.corners, 0);

        let four_corners = sample_frame_black_stats(&make(&|x, y| {
            (x < 8 || x >= w - 8) && (y < 8 || y >= h - 8)
        }))
        .unwrap();
        assert_eq!(four_corners.corners, 100);

        let status_rect =
            sample_frame_black_stats(&make(&|x, y| (64..w).contains(&x) && y < 8)).unwrap();
        assert!(status_rect.edge_max >= 90);
        assert!(status_rect.top < 15);
    }

    #[test]
    fn unreadable_slots_back_off_even_with_a_pending_keyframe() {
        let path = PathBuf::from(format!("/tmp/xsim-absent-{}.shm", std::process::id()));
        let store = FrameStore::new();
        store.publish_shm_slot(slot_meta(&path, 7), 0);
        store.request_keyframe();
        let mut reader = ShmFrameReader::new();
        let timeout = SHM_RETRY * 3;
        let start = Instant::now();
        assert!(
            store
                .wait_next_or_keyframe_into(0, 7, 0, timeout, &mut reader)
                .is_none()
        );
        assert!(start.elapsed() >= timeout);
        assert!((1..=3).contains(&reader.maps_opened()));
        let mut ordinary = ShmFrameReader::new();
        assert!(
            store
                .wait_next_for_display_into(0, 0, timeout, &mut ordinary)
                .is_none()
        );
        assert!((1..=3).contains(&ordinary.maps_opened()));
        write_backing(&path, 7, 42);
        store.publish_shm_slot(slot_meta_gen(&path, 7, 2), 0);
        let (frame, forced) = store
            .wait_next_or_keyframe_into(0, 7, 0, timeout, &mut reader)
            .unwrap();
        assert!(forced);
        assert_eq!(frame.as_view().pixels.first(), Some(&42));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn ordinary_publication_does_not_notify_paced_waiters() {
        let store = FrameStore::new();
        std::thread::scope(|scope| {
            let guard = store.inner.lock().unwrap();
            scope.spawn(|| store.publish_shm_slot(slot_meta(Path::new("unused"), 1), 0));
            let (_guard, result) = store
                .keyframes
                .wait_timeout(guard, Duration::from_millis(50))
                .unwrap();
            assert!(result.timed_out());
        });
        assert_eq!(store.keyframe_gen(), 0);
        store.request_keyframe();
        assert!(store.wait_keyframe_after(0, Duration::ZERO));
        store.mark_shutdown();
        assert!(!store.wait_keyframe_after(1, Duration::from_secs(1)));
    }

    #[test]
    fn completed_png_is_shared_until_any_key_component_changes() {
        let store = FrameStore::new();
        let path = PathBuf::from(format!("/tmp/xsim-png-key-{}.shm", std::process::id()));
        let capture = |id, raw| store.screenshot_png(id, raw).unwrap();
        let publish = |id, seq, generation| {
            store.publish_shm_slot_display(id, slot_meta_gen(&path, seq, generation), 0);
        };
        publish(0, 1, 1);
        assert!(matches!(
            store.screenshot_png(0, false),
            Err(ScreenshotError::Retryable)
        ));
        write_backing(&path, 1, 12);
        let first = capture(0, false);
        std::fs::remove_file(&path).unwrap();
        assert!(Arc::ptr_eq(&first, &capture(0, false)));
        write_backing(&path, 1, 34);
        let raw = capture(0, true);
        assert_ne!(raw.bytes, first.bytes);
        store.set_orientation(DisplayOrientation::LandscapeRight);
        let rotated = capture(0, true);
        assert!(!Arc::ptr_eq(&raw, &rotated));
        publish(1, 1, 1);
        let other = capture(1, true);
        assert!(!Arc::ptr_eq(&rotated, &other));
        write_backing(&path, 2, 34);
        publish(1, 2, 1);
        let next = capture(1, true);
        assert!(!Arc::ptr_eq(&other, &next));
        write_backing(&path, 2, 56);
        publish(1, 2, 2);
        assert_ne!(capture(1, true).bytes, next.bytes);
        std::fs::remove_file(path).unwrap();
    }
}
