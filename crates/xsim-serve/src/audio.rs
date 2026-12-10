//! Host `CoreAudio` `XSA0` PCM receiver streaming into `pw-cat`, `paplay`, and `GET /audio.pcm`.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

use crate::config::AudioBackendKind;

const AUDIO_MAGIC: [u8; 4] = *b"XSA0";
const HEADER_LEN: usize = 16;
const MAX_FRAME_BYTES: usize = 256 * 1024;
const SUBSCRIBER_QUEUE: usize = 64;
const POLL_TICK: Duration = Duration::from_millis(1);

/// Thread-safe audio ingest and host playback hub for `xsim-serve`.
#[derive(Debug)]
pub struct AudioServer {
    backend: AudioBackendKind,
    connected: AtomicBool,
    frames_received: AtomicU64,
    bytes_received: AtomicU64,
    subscribers: Mutex<Vec<SyncSender<Vec<u8>>>>,
}

/// Snapshot of live audio stream status for `/health`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioHealth {
    pub connected: bool,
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
            connected: AtomicBool::new(false),
            frames_received: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            subscribers: Mutex::new(Vec::new()),
        }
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
            connected: self.connected.load(Ordering::Relaxed),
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

    /// Accept guest `XSA0` connections on `audio.sock` until `shutdown` is set.
    pub fn run_accept_loop(&self, listener: &UnixListener, shutdown: &AtomicBool) {
        while !shutdown.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    self.serve_client(stream, shutdown);
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => thread::sleep(POLL_TICK),
                Err(_) => break,
            }
        }
    }

    fn serve_client(&self, mut stream: UnixStream, shutdown: &AtomicBool) {
        if stream.set_nonblocking(false).is_err()
            || stream
                .set_read_timeout(Some(Duration::from_millis(250)))
                .is_err()
        {
            return;
        }
        let mut hdr = [0_u8; HEADER_LEN];
        if !read_exact_interruptible(&mut stream, &mut hdr, shutdown) {
            return;
        }
        if !valid_audio_header(&hdr) {
            return;
        }
        self.connected.store(true, Ordering::Relaxed);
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
        self.connected.store(false, Ordering::Relaxed);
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

fn valid_audio_header(hdr: &[u8; HEADER_LEN]) -> bool {
    let magic_ok = hdr.get(0..4) == Some(AUDIO_MAGIC.as_slice());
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
    magic_ok && ver == Some(1) && rate == Some(48_000) && ch == Some(2) && fmt == Some(1)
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
    use std::sync::Arc;

    use super::*;
    use crate::ingest::bind_unix_listener;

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
