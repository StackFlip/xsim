//! Thread-safe latest-frame store and health telemetry for `xsim-serve`.

use std::collections::VecDeque;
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

/// JSON-serializable server health report returned by `GET /health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

#[derive(Debug)]
struct StoreInner {
    latest: Option<Arc<RawFrame>>,
    frames_received: u64,
    inline_frames: u64,
    shm_frames: u64,
    last_ingest_us: u64,
    last_inter_frame_us: u64,
    recent_timestamps: VecDeque<Instant>,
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
                latest: None,
                frames_received: 0,
                inline_frames: 0,
                shm_frames: 0,
                last_ingest_us: 0,
                last_inter_frame_us: 0,
                recent_timestamps: VecDeque::with_capacity(FPS_WINDOW_SAMPLES),
                shutting_down: false,
            }),
            cond: Condvar::new(),
        }
    }

    /// Publish a freshly ingested frame and wake waiting stream subscribers.
    pub fn publish(&self, frame: RawFrame, ingest_us: u64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = frame.received_at;
        guard.last_inter_frame_us = guard.recent_timestamps.back().map_or(0, |prev| {
            u64::try_from(now.saturating_duration_since(*prev).as_micros()).unwrap_or(u64::MAX)
        });
        if guard.recent_timestamps.len() >= FPS_WINDOW_SAMPLES {
            let _popped = guard.recent_timestamps.pop_front();
        }
        guard.recent_timestamps.push_back(now);
        guard.frames_received = guard.frames_received.saturating_add(1);
        match frame.transport {
            FrameTransport::Inline => guard.inline_frames = guard.inline_frames.saturating_add(1),
            FrameTransport::ShmRing => guard.shm_frames = guard.shm_frames.saturating_add(1),
        }
        guard.last_ingest_us = ingest_us;
        guard.latest = Some(Arc::new(frame));
        self.cond.notify_all();
    }

    /// Return the most recently published frame, if any.
    #[must_use]
    pub fn latest(&self) -> Option<Arc<RawFrame>> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.latest.clone()
    }

    /// Wait up to `timeout` for a published frame with `seq > after_seq`, returning `None` on shutdown or timeout.
    #[must_use]
    pub fn wait_next(&self, after_seq: u64, timeout: Duration) -> Option<Arc<RawFrame>> {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !guard.shutting_down {
            if let Some(frame) = &guard.latest
                && frame.seq > after_seq
            {
                return Some(Arc::clone(frame));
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

    /// Snapshot current health metrics for `/health`.
    #[must_use]
    pub fn health(&self, input_connected: bool) -> HealthReport {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (seq, width, height, transport) = match &guard.latest {
            Some(frame) => (
                frame.seq,
                frame.width,
                frame.height,
                Some(frame.transport.as_str().to_owned()),
            ),
            None => (0, 0, 0, None),
        };
        let fps_x100 = compute_fps_x100(&guard.recent_timestamps);
        HealthReport {
            ok: !guard.shutting_down,
            seq,
            width,
            height,
            transport,
            frames_received: guard.frames_received,
            inline_frames: guard.inline_frames,
            shm_frames: guard.shm_frames,
            last_ingest_us: guard.last_ingest_us,
            last_inter_frame_us: guard.last_inter_frame_us,
            fps_x100,
            input_connected,
        }
    }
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
}
