//! Bidirectional `CoreAudio` bridge. Guests send `XSA0` speaker audio and receive `XSI0` microphone PCM.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::AudioBackendKind;

const AUDIO_MAGIC: [u8; 4] = *b"XSA0";
const MIC_MAGIC: [u8; 4] = *b"XSI0";
const MAX_CLIENTS: usize = 16;
const SOCKET_TIMEOUT: Duration = Duration::from_millis(250);
const HEADER_TIMEOUT: Duration = Duration::from_secs(2);
const SAMPLE_RATE: u32 = 48_000;
const FRAME_BYTES: usize = 8; // two f32 samples per frame
const MIC_FRAMES: u32 = 512;
const MIC_BYTES: usize = MIC_FRAMES as usize * FRAME_BYTES;
const MIC_QUEUE_PACKETS: usize = 2;
const MIC_PERIOD: Duration =
    Duration::from_nanos(MIC_FRAMES as u64 * 1_000_000_000 / SAMPLE_RATE as u64);
const MAX_MIC_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_UPLOAD_BYTES: usize = 4 * 1024 * 1024;

type MicPacket = [u8; MIC_BYTES];
type MicSubscriber = SyncSender<Arc<MicPacket>>;

const HEADER_LEN: usize = 16;
const MAX_FRAME_BYTES: usize = 256 * 1024;
const SUBSCRIBER_QUEUE: usize = 64;
const POLL_TICK: Duration = Duration::from_millis(1);

/// Thread-safe audio ingest and host playback hub for `xsim-serve`.
#[derive(Debug)]
pub struct AudioServer {
    backend: AudioBackendKind,
    speakers: AtomicUsize,
    microphones: AtomicUsize,
    mic_frames_sent: AtomicU64,
    pub(crate) mic: MicInputRing,
    live_source: AudioBackendKind,
    frames_received: AtomicU64,
    bytes_received: AtomicU64,
    subscribers: Mutex<Vec<SyncSender<Vec<u8>>>>,
}

/// Snapshot of live audio stream status for `/health`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct AudioHealth {
    pub connected: bool,
    pub mic_connected: bool,
    pub mic_frames_sent: u64,
    pub mic_queued_frames: u64,
    pub frames_received: u64,
    pub backend: &'static str,
}

impl AudioServer {
    /// Create a new [`AudioServer`] resolving `AudioBackendKind::Auto` lazily from host tools.
    #[must_use]
    pub fn new(requested: AudioBackendKind) -> Self {
        let backend = resolve_backend(requested);
        Self {
            backend,
            speakers: AtomicUsize::new(0),
            microphones: AtomicUsize::new(0),
            mic_frames_sent: AtomicU64::new(0),
            mic: MicInputRing::default(),
            live_source: AudioBackendKind::Null,
            frames_received: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            subscribers: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn with_live_source(mut self, source: AudioBackendKind) -> Self {
        self.live_source = source;
        self
    }

    /// Resolved playback backend (`pipewire`, `pulse`, or `null`).
    #[must_use]
    pub const fn backend(&self) -> AudioBackendKind {
        self.backend
    }

    /// Snapshot current audio counters and resolved backend label.
    #[must_use]
    pub fn health(&self) -> AudioHealth {
        AudioHealth {
            connected: self.speakers.load(Ordering::Relaxed) != 0,
            mic_connected: self.microphones.load(Ordering::Relaxed) != 0,
            mic_frames_sent: self.mic_frames_sent.load(Ordering::Relaxed),
            mic_queued_frames: self.mic.queued_frames(),
            frames_received: self.frames_received.load(Ordering::Relaxed),
            backend: self.backend.as_str(),
        }
    }

    /// Total PCM payload bytes received across all streams.
    #[must_use]
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received.load(Ordering::Relaxed)
    }

    /// Subscribe to raw `48 kHz 2ch f32le` PCM chunks for `GET /audio.pcm`.
    #[must_use]
    pub fn subscribe(&self) -> Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_QUEUE);
        let mut guard = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push(tx);
        rx
    }

    /// Bound simultaneous speaker, microphone and pending handshake workers.
    pub fn run_accept_loop(&self, listener: &UnixListener, shutdown: &AtomicBool) {
        thread::scope(|scope| {
            let (subscribe, clients) = mpsc::sync_channel(MAX_CLIENTS);
            scope.spawn(move || self.run_mic_clock(&clients, shutdown));
            let mut workers = Vec::with_capacity(MAX_CLIENTS);
            while !shutdown.load(Ordering::Relaxed) {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(POLL_TICK);
                        continue;
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                workers.retain(|worker: &thread::ScopedJoinHandle<'_, ()>| !worker.is_finished());
                if workers.len() == MAX_CLIENTS {
                    continue;
                }
                let tx = subscribe.clone();
                if let Ok(worker) = thread::Builder::new().spawn_scoped(scope, move || {
                    self.serve_client(stream, shutdown, &tx);
                }) {
                    workers.push(worker);
                }
            }
        });
    }

    fn serve_client(
        &self,
        mut stream: UnixStream,
        shutdown: &AtomicBool,
        subscribe: &SyncSender<MicSubscriber>,
    ) {
        let mut hdr = [0_u8; HEADER_LEN];
        if stream.set_nonblocking(false).is_err()
            || stream.set_read_timeout(Some(HEADER_TIMEOUT)).is_err()
            || stream.read_exact(&mut hdr).is_err()
            || !valid_audio_header(&hdr)
        {
            return;
        }
        if hdr.starts_with(&MIC_MAGIC) {
            if stream.set_write_timeout(Some(SOCKET_TIMEOUT)).is_ok() {
                self.serve_microphone(&mut stream, shutdown, subscribe);
            }
        } else if stream.set_read_timeout(Some(SOCKET_TIMEOUT)).is_ok() {
            self.serve_speaker(stream, shutdown);
        }
    }

    fn serve_microphone(
        &self,
        stream: &mut UnixStream,
        shutdown: &AtomicBool,
        subscribe: &SyncSender<MicSubscriber>,
    ) {
        let Ok(payload_len) = u32::try_from(MIC_BYTES) else {
            return;
        };
        let (tx, rx) = mpsc::sync_channel(MIC_QUEUE_PACKETS);
        self.microphones.fetch_add(1, Ordering::Relaxed);
        if subscribe.try_send(tx).is_ok() {
            while let Ok(packet) = rx.recv() {
                if shutdown.load(Ordering::Relaxed)
                    || stream.write_all(&payload_len.to_le_bytes()).is_err()
                    || stream.write_all(packet.as_slice()).is_err()
                {
                    break;
                }
                self.mic_frames_sent
                    .fetch_add(u64::from(MIC_FRAMES), Ordering::Relaxed);
            }
        }
        self.microphones.fetch_sub(1, Ordering::Relaxed);
    }

    // One clock consumes the clip once per period, regardless of how many HAL
    // callbacks subscribe. A slow reader drops packets without delaying peers.
    fn run_mic_clock(&self, clients: &Receiver<MicSubscriber>, shutdown: &AtomicBool) {
        while let Ok(first) = clients.recv() {
            if shutdown.load(Ordering::Relaxed) {
                break;
            }
            let mut sinks = vec![first];
            let mut live = LiveCapture::start(self.live_source);
            let mut deadline = Instant::now();
            while !sinks.is_empty() && !shutdown.load(Ordering::Relaxed) {
                sinks.extend(clients.try_iter());
                let mut pcm = [0; MIC_BYTES];
                if let Some(source) = &mut live
                    && !source.read_packet(&mut pcm)
                {
                    live = None;
                }
                self.mic.fill(&mut pcm);
                let packet = Arc::new(pcm);
                sinks.retain(|tx| {
                    !matches!(
                        tx.try_send(Arc::clone(&packet)),
                        Err(TrySendError::Disconnected(_))
                    )
                });
                deadline = (deadline + MIC_PERIOD).max(Instant::now());
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                if self.microphones.load(Ordering::Relaxed) == 0 {
                    break;
                }
            }
        }
    }

    fn serve_speaker(&self, mut stream: UnixStream, shutdown: &AtomicBool) {
        self.speakers.fetch_add(1, Ordering::Relaxed);
        let mut sink = HostAudioSink::spawn(self.backend);
        let mut len_buf = [0_u8; 4];
        while !shutdown.load(Ordering::Relaxed) {
            if !read_exact_interruptible(&mut stream, &mut len_buf, shutdown) {
                break;
            }
            let frame_len = usize::try_from(u32::from_le_bytes(len_buf)).unwrap_or(0);
            if frame_len == 0 || frame_len > MAX_FRAME_BYTES {
                break;
            }
            let mut pcm = vec![0_u8; frame_len];
            if !read_exact_interruptible(&mut stream, &mut pcm, shutdown) {
                break;
            }
            self.frames_received.fetch_add(1, Ordering::Relaxed);
            self.bytes_received
                .fetch_add(u64::try_from(frame_len).unwrap_or(0), Ordering::Relaxed);
            if let Some(active) = sink.as_mut()
                && active.write_pcm(&pcm).is_err()
            {
                sink = None;
            }
            self.broadcast_chunk(&pcm);
        }
        drop(sink);
        self.speakers.fetch_sub(1, Ordering::Relaxed);
    }

    fn broadcast_chunk(&self, pcm: &[u8]) {
        let mut guard = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|tx| match tx.try_send(pcm.to_vec()) {
            Ok(()) | Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        });
    }
}

/// A single bounded clip. Publish only after validation and conversion so a
/// rejected upload leaves the previous clip and playback position intact.
#[derive(Debug, Default)]
pub(crate) struct MicInputRing(Mutex<MicClip>);

#[derive(Debug, Default)]
struct MicClip {
    pcm: Vec<u8>,
    cursor: usize,
    looping: bool,
}

impl MicInputRing {
    fn lock(&self) -> std::sync::MutexGuard<'_, MicClip> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn queued_frames(&self) -> u64 {
        let clip = self.lock();
        let consumed = if clip.looping { 0 } else { clip.cursor };
        ((clip.pcm.len() - consumed) / FRAME_BYTES) as u64
    }

    pub(crate) fn clear(&self) {
        *self.lock() = MicClip::default();
    }

    fn replace(&self, pcm: Vec<u8>, looping: bool) -> usize {
        let frames = pcm.len() / FRAME_BYTES;
        *self.lock() = MicClip {
            pcm,
            cursor: 0,
            looping,
        };
        frames
    }

    pub(crate) fn upload(&self, body: &[u8], looping: bool) -> Result<usize, &'static str> {
        if body.is_empty() || body.len() > MAX_UPLOAD_BYTES {
            return Err("invalid_pcm_size");
        }
        let pcm = if body.starts_with(b"RIFF") {
            decode_wav(body)?
        } else {
            if !body.len().is_multiple_of(FRAME_BYTES) || !finite_samples(body) {
                return Err("invalid_stereo_f32le");
            }
            body.to_vec()
        };
        Ok(self.replace(pcm, looping))
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "bounded sine samples fit in f32"
    )]
    pub(crate) fn tone(
        &self,
        freq_hz: f64,
        amplitude: f64,
        duration_ms: u32,
        looping: bool,
    ) -> Result<usize, &'static str> {
        if !(20.0..=20_000.0).contains(&freq_hz)
            || !(0.0..=1.0).contains(&amplitude)
            || !(10..=30_000).contains(&duration_ms)
        {
            return Err("invalid_tone_parameters");
        }
        let frames = duration_ms * (SAMPLE_RATE / 1000);
        let step = std::f64::consts::TAU * freq_hz / f64::from(SAMPLE_RATE);
        let mut pcm = Vec::with_capacity(frames as usize * FRAME_BYTES);
        for frame in 0..frames {
            let sample = (amplitude * (step * f64::from(frame)).sin()) as f32;
            pcm.extend_from_slice(&sample.to_le_bytes());
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(self.replace(pcm, looping))
    }

    fn fill(&self, out: &mut MicPacket) {
        let mut clip = self.lock();
        if clip.pcm.is_empty() {
            return;
        }
        out.fill(0);
        for frame in out.as_chunks_mut::<FRAME_BYTES>().0 {
            let Some(sample) = clip.pcm.get(clip.cursor..clip.cursor + FRAME_BYTES) else {
                break;
            };
            frame.copy_from_slice(sample);
            clip.cursor += FRAME_BYTES;
            if clip.cursor == clip.pcm.len() {
                if !clip.looping {
                    *clip = MicClip::default();
                    break;
                }
                clip.cursor = 0;
            }
        }
    }
}

fn finite_samples(pcm: &[u8]) -> bool {
    pcm.as_chunks::<4>()
        .0
        .iter()
        .all(|bytes| f32::from_le_bytes(*bytes).is_finite())
}

const BAD_WAV: &str = "invalid_wav";

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], &'static str> {
    let (value, rest) = bytes.split_first_chunk::<N>().ok_or(BAD_WAV)?;
    *bytes = rest;
    Ok(*value)
}

fn decode_wav(mut bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if take::<4>(&mut bytes)? != *b"RIFF"
        || u32::from_le_bytes(take(&mut bytes)?) as usize != bytes.len()
        || take::<4>(&mut bytes)? != *b"WAVE"
    {
        return Err(BAD_WAV);
    }
    let mut format = None;
    let mut data = None;
    while !bytes.is_empty() {
        let tag = take::<4>(&mut bytes)?;
        let len = u32::from_le_bytes(take(&mut bytes)?) as usize;
        let (chunk, rest) = bytes.split_at_checked(len).ok_or(BAD_WAV)?;
        bytes = rest.get(len % 2..).ok_or(BAD_WAV)?;
        match &tag {
            b"fmt " if format.is_none() => format = Some(WavFormat::parse(chunk)?),
            b"data" if data.is_none() => data = Some(chunk),
            b"fmt " | b"data" => return Err(BAD_WAV),
            _ => {}
        }
    }
    format.ok_or(BAD_WAV)?.resample(data.ok_or(BAD_WAV)?)
}

struct WavFormat {
    rate: u32,
    stride: usize,
    sample_bytes: usize,
}

impl WavFormat {
    fn parse(mut fmt: &[u8]) -> Result<Self, &'static str> {
        let encoding = u16::from_le_bytes(take(&mut fmt)?);
        let channels = u16::from_le_bytes(take(&mut fmt)?);
        let rate = u32::from_le_bytes(take(&mut fmt)?);
        let byte_rate = u32::from_le_bytes(take(&mut fmt)?);
        let stride = u16::from_le_bytes(take(&mut fmt)?);
        let bits = u16::from_le_bytes(take(&mut fmt)?);
        if !matches!((encoding, bits), (1, 16) | (3, 32))
            || !matches!(channels, 1 | 2)
            || stride != channels * (bits / 8)
            || rate == 0
            || rate.checked_mul(u32::from(stride)) != Some(byte_rate)
        {
            return Err(BAD_WAV);
        }
        Ok(Self {
            rate,
            stride: usize::from(stride),
            sample_bytes: usize::from(bits / 8),
        })
    }

    fn sample(&self, bytes: &[u8], offset: usize) -> Result<f64, &'static str> {
        let mut src = bytes.get(offset..).ok_or(BAD_WAV)?;
        Ok(if self.sample_bytes == 2 {
            f64::from(i16::from_le_bytes(take(&mut src)?)) / 32768.0
        } else {
            f64::from(f32::from_le_bytes(take(&mut src)?))
        })
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "linear interpolation stays within finite f32 endpoints"
    )]
    fn resample(&self, data: &[u8]) -> Result<Vec<u8>, &'static str> {
        if data.is_empty()
            || !data.len().is_multiple_of(self.stride)
            || (self.sample_bytes == 4 && !finite_samples(data))
        {
            return Err(BAD_WAV);
        }
        let frames = data.len() / self.stride;
        let rate = u64::from(SAMPLE_RATE);
        let count = (frames as u64 * rate).div_ceil(u64::from(self.rate));
        let count = usize::try_from(count).map_err(|_| BAD_WAV)?;
        if count > MAX_MIC_BYTES / FRAME_BYTES {
            return Err("decoded_wav_too_large");
        }
        let mut pcm = Vec::with_capacity(count * FRAME_BYTES);
        for i in 0..count {
            let phase = i as u64 * u64::from(self.rate);
            let left = usize::try_from(phase / rate).map_err(|_| BAD_WAV)?;
            let right = (left + 1).min(frames - 1);
            let fraction = f64::from((phase % rate) as u32) / f64::from(SAMPLE_RATE);
            for channel in [0, self.stride - self.sample_bytes] {
                let a = self.sample(data, left * self.stride + channel)?;
                let b = self.sample(data, right * self.stride + channel)?;
                let value = (a + (b - a) * fraction) as f32;
                pcm.extend_from_slice(&value.to_le_bytes());
            }
        }
        Ok(pcm)
    }
}

fn valid_audio_header(hdr: &[u8; HEADER_LEN]) -> bool {
    let magic_ok = hdr.starts_with(&AUDIO_MAGIC) || hdr.starts_with(&MIC_MAGIC);
    let ver = hdr
        .get(4..8)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_le_bytes);
    let rate = hdr
        .get(8..12)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_le_bytes);
    let ch = hdr
        .get(12..14)
        .and_then(|s| s.try_into().ok())
        .map(u16::from_le_bytes);
    let fmt = hdr
        .get(14..16)
        .and_then(|s| s.try_into().ok())
        .map(u16::from_le_bytes);
    magic_ok && ver == Some(1) && rate == Some(SAMPLE_RATE) && ch == Some(2) && fmt == Some(1)
}

fn read_exact_interruptible(
    stream: &mut UnixStream,
    mut buf: &mut [u8],
    shutdown: &AtomicBool,
) -> bool {
    while !buf.is_empty() {
        if shutdown.load(Ordering::Relaxed) {
            return false;
        }
        match stream.read(buf) {
            Ok(0) => return false,
            Ok(n) => {
                let (_, rest) = buf.split_at_mut(n);
                buf = rest;
            }
            Err(err)
                if err.kind() == ErrorKind::WouldBlock
                    || err.kind() == ErrorKind::TimedOut
                    || err.kind() == ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    true
}

fn resolve_backend(requested: AudioBackendKind) -> AudioBackendKind {
    match requested {
        AudioBackendKind::Auto => {
            if tool_available("pw-cat", &["--version"]) {
                AudioBackendKind::PipeWire
            } else if tool_available("paplay", &["--version"]) {
                AudioBackendKind::Pulse
            } else {
                AudioBackendKind::Null
            }
        }
        other => other,
    }
}

fn tool_available(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Capture is opt-in and lives only while guests are listening. A nonblocking
/// socket keeps shutdown and silence pacing independent of recorder stalls.
struct LiveCapture {
    child: Child,
    reader: UnixStream,
    partial: MicPacket,
    filled: usize,
}

impl LiveCapture {
    fn start(source: AudioBackendKind) -> Option<Self> {
        let (bin, args): (&str, &[&str]) = match source {
            AudioBackendKind::PipeWire => (
                "pw-cat",
                &[
                    "--record",
                    "--raw",
                    "--rate=48000",
                    "--channels=2",
                    "--format=f32",
                    "-",
                ],
            ),
            AudioBackendKind::Pulse => (
                "parec",
                &[
                    "--raw",
                    "--rate=48000",
                    "--channels=2",
                    "--format=float32le",
                ],
            ),
            AudioBackendKind::Auto | AudioBackendKind::Null => return None,
        };
        let (reader, writer) = UnixStream::pair().ok()?;
        reader.set_nonblocking(true).ok()?;
        let child = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .spawn()
            .inspect_err(|err| {
                drop(writeln!(std::io::stderr(), "microphone: {bin}: {err}"));
            })
            .ok()?;
        Some(Self {
            child,
            reader,
            partial: [0; MIC_BYTES],
            filled: 0,
        })
    }

    // Keep partial reads across ticks and reap the recorder promptly on EOF.
    fn read_packet(&mut self, out: &mut MicPacket) -> bool {
        while let Some(buf) = self.partial.get_mut(self.filled..) {
            match self.reader.read(buf) {
                Err(err) if err.kind() == ErrorKind::WouldBlock => return true,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => return false,
                Ok(n) => self.filled += n,
            }
            if self.filled == MIC_BYTES {
                out.copy_from_slice(&self.partial);
                self.filled = 0;
                return true;
            }
        }
        false
    }
}

impl Drop for LiveCapture {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

struct HostAudioSink {
    child: Child,
    stdin: ChildStdin,
}

impl HostAudioSink {
    fn spawn(backend: AudioBackendKind) -> Option<Self> {
        let (bin, args): (&str, &[&str]) = match backend {
            AudioBackendKind::PipeWire => (
                "pw-cat",
                &[
                    "--playback",
                    "--raw",
                    "--rate",
                    "48000",
                    "--channels",
                    "2",
                    "--format",
                    "f32",
                    "-",
                ],
            ),
            AudioBackendKind::Pulse => (
                "paplay",
                &[
                    "--raw",
                    "--rate=48000",
                    "--channels=2",
                    "--format=float32le",
                ],
            ),
            AudioBackendKind::Auto | AudioBackendKind::Null => return None,
        };
        let mut child = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        Some(Self { child, stdin })
    }

    fn write_pcm(&mut self, pcm: &[u8]) -> Result<(), std::io::Error> {
        self.stdin.write_all(pcm)
    }
}

impl Drop for HostAudioSink {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::ingest::bind_unix_listener;

    fn float_wav(rate: u32, samples: &[f32]) -> Vec<u8> {
        let len = u32::try_from(samples.len() * 4).unwrap();
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(46 + len).to_le_bytes());
        wav.extend_from_slice(b"WAVEJUNK\x01\0\0\0X\0fmt \x10\0\0\0\x03\0\x02\0");
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 8).to_le_bytes());
        wav.extend_from_slice(b"\x08\0\x20\0data");
        wav.extend_from_slice(&len.to_le_bytes());
        wav.extend(samples.iter().flat_map(|v| v.to_le_bytes()));
        wav
    }

    #[test]
    fn resamples_stereo_float_and_preserves_channels_and_padding() {
        let ring = MicInputRing::default();
        let wav = float_wav(16_000, &[0.0, -0.75, 0.75, 0.0]);
        assert_eq!(ring.upload(&wav, false), Ok(6));
        let mut packet = [1; MIC_BYTES];
        ring.fill(&mut packet);
        let expected = [
            0.0_f32, -0.75, 0.25, -0.5, 0.5, -0.25, 0.75, 0.0, 0.75, 0.0, 0.75, 0.0,
        ];
        let bytes: Vec<_> = expected.into_iter().flat_map(f32::to_le_bytes).collect();
        assert_eq!(&packet[..bytes.len()], bytes);
        assert!(packet[bytes.len()..].iter().all(|v| *v == 0));
        assert_eq!(ring.queued_frames(), 0);
        for rate in [22_050, 44_100, 48_000, 96_000] {
            let wav = float_wav(rate, &vec![0.5; rate as usize / 5]);
            assert_eq!(ring.upload(&wav, false), Ok(4800));
        }
    }

    #[test]
    fn malformed_or_oversized_uploads_leave_loop_intact() {
        let ring = MicInputRing::default();
        let sample = 0.25_f32.to_le_bytes().repeat(2);
        assert_eq!(ring.upload(&sample, true), Ok(1));
        for invalid in [
            vec![],
            vec![0; 7],
            vec![0; MAX_UPLOAD_BYTES + 8],
            f32::INFINITY.to_le_bytes().repeat(2),
            float_wav(0, &[0.0, 0.0]),
            float_wav(1, &[0.0; 100]),
            float_wav(48_000, &[f32::NAN, 0.0]),
            float_wav(48_000, &[0.0]),
            b"RIFF\x08\0\0\0WAVEdata".to_vec(),
        ] {
            assert!(ring.upload(&invalid, false).is_err());
        }
        let wav = float_wav(44_100, &[0.0, 0.0]);
        for i in 4..wav.len() {
            assert!(ring.upload(&wav[..i], false).is_err());
        }
        let mut packet = [0; MIC_BYTES];
        ring.fill(&mut packet);
        assert_eq!(packet.as_slice(), sample.repeat(512));
        assert_eq!(ring.queued_frames(), 1);
        ring.clear();
        assert_eq!(ring.queued_frames(), 0);
    }

    #[test]
    fn mic_header_checks_every_field() {
        let header = *b"XSI0\x01\0\0\0\x80\xbb\0\0\x02\0\x01\0";
        assert!(valid_audio_header(&header));
        for i in 0..HEADER_LEN {
            let mut invalid = header;
            invalid[i] ^= 1;
            assert!(!valid_audio_header(&invalid));
        }
    }

    #[test]
    fn receives_xsa0_sine_pcm_and_fans_to_subscribers() {
        let sock = PathBuf::from(format!("/tmp/xsim-audio-test-{}.sock", std::process::id()));
        drop(std::fs::remove_file(&sock));
        let listener = bind_unix_listener(&sock).unwrap();
        let srv = Arc::new(AudioServer::new(AudioBackendKind::Null));
        let stop = Arc::new(AtomicBool::new(false));
        let srv_c = Arc::clone(&srv);
        let stop_c = Arc::clone(&stop);
        let rx = srv.subscribe();

        let th = thread::spawn(move || srv_c.run_accept_loop(&listener, &stop_c));
        let mut client = UnixStream::connect(&sock).unwrap();

        let mut hdr = [0_u8; HEADER_LEN];
        hdr[0..4].copy_from_slice(b"XSA0");
        hdr[4..8].copy_from_slice(&1_u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&48_000_u32.to_le_bytes());
        hdr[12..14].copy_from_slice(&2_u16.to_le_bytes());
        hdr[14..16].copy_from_slice(&1_u16.to_le_bytes());
        client.write_all(&hdr).unwrap();

        let payload = vec![0x3F_u8; 4096];
        client.write_all(&4096_u32.to_le_bytes()).unwrap();
        client.write_all(&payload).unwrap();
        client.flush().unwrap();

        let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(got, payload);
        assert_eq!(srv.health().frames_received, 1);
        assert_eq!(srv.bytes_received(), 4096);

        stop.store(true, Ordering::Relaxed);
        drop(client);
        drop(th.join());
        drop(std::fs::remove_file(&sock));
    }
}
