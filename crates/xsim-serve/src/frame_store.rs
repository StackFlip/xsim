//! Thread-safe latest-frame store and health telemetry for `xsim-serve`.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const FPS_WINDOW_SAMPLES: usize = 8;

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

/// Metadata referencing an active slot inside `frames.shm` without eager pixel copy.
#[derive(Debug, Clone)]
pub struct ShmSlotMeta {
    pub shm_path: PathBuf,
    pub offset: u64,
    pub payload_len: usize,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    pub pixel_format: u32,
    pub received_at: Instant,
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
    let file = File::open(&meta.shm_path).ok()?;
    let mut pixels = vec![0_u8; meta.payload_len];
    file.read_exact_at(&mut pixels, meta.offset).ok()?;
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

/// Concurrent latest-frame store waking blocked streamers without frame queueing backpressure.
#[derive(Debug)]
pub struct FrameStore {
    inner: Mutex<StoreInner>,
    cond: Condvar,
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
        entry.and_then(|stored| stored.materialize())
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
            let entry = self.wait_next_entry(display_id, after_seq, deadline)?;
            if let Some(frame) = entry.materialize() {
                return Some(frame);
            }
            if Instant::now() >= deadline {
                return None;
            }
        }
    }

    fn wait_next_entry(
        &self,
        display_id: u32,
        after_seq: u64,
        deadline: Instant,
    ) -> Option<StoredLatest> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !guard.shutting_down {
            if let Some(latest) = guard
                .displays
                .get(&display_id)
                .and_then(|b| b.latest.as_ref())
                && latest.seq() > after_seq
            {
                return Some(latest.clone());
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
            .cond
            .wait_timeout(guard, timeout)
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
        backing[64..64 + expected.len()].copy_from_slice(&expected);
        std::fs::write(&shm_path, &backing).expect("write shm backing");

        let store = FrameStore::new();
        store.publish_shm_slot(
            ShmSlotMeta {
                shm_path: shm_path.clone(),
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
}
