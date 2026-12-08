//! PNG, JPEG, and zero-latency AVCC `H.264` frame encoders for `xsim-serve`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::frame_store::RawFrame;
use crate::ingest::{XSIM_FRAME_BGRA, XSIM_FRAME_RGBA};

const H264_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(3);
const H264_COALESCE_QUIET: Duration = Duration::from_millis(12);
const H264_MAX_WAIT: Duration = Duration::from_millis(150);

/// Extract tight 4-bytes-per-pixel RGBA pixels from a raw `BGRA` or `RGBA` framebuffer.
///
/// # Errors
/// Returns an error when dimensions, pixel format, stride, or buffer size are invalid.
pub fn tight_rgba_rows(frame: &RawFrame) -> Result<Vec<u8>, String> {
    convert_pixel_rows(frame, true)
}

/// Extract tight 4-bytes-per-pixel BGRA pixels from a raw `BGRA` or `RGBA` framebuffer.
///
/// # Errors
/// Returns an error when dimensions, pixel format, stride, or buffer size are invalid.
pub fn tight_bgra_rows(frame: &RawFrame) -> Result<Vec<u8>, String> {
    convert_pixel_rows(frame, false)
}

fn convert_pixel_rows(frame: &RawFrame, target_rgba: bool) -> Result<Vec<u8>, String> {
    if frame.width == 0 || frame.height == 0 {
        return Err("frame dimensions must be non-zero".to_owned());
    }
    let row_bytes = usize::try_from(frame.width)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or_else(|| "row byte size overflow".to_owned())?;
    let stride =
        usize::try_from(frame.bytes_per_row).map_err(|_| "bytes_per_row overflow".to_owned())?;
    let height = usize::try_from(frame.height).map_err(|_| "height overflow".to_owned())?;
    if stride < row_bytes {
        return Err(format!("stride {stride} smaller than row {row_bytes}"));
    }
    let required = stride
        .checked_mul(height)
        .ok_or_else(|| "framebuffer byte size overflow".to_owned())?;
    if frame.pixels.len() < required {
        return Err(format!(
            "framebuffer truncated: got {} bytes, need {required}",
            frame.pixels.len()
        ));
    }
    let is_rgba_src = match frame.pixel_format {
        XSIM_FRAME_RGBA => true,
        XSIM_FRAME_BGRA => false,
        other => return Err(format!("unsupported pixel format 0x{other:08x}")),
    };
    let swizzle = is_rgba_src != target_rgba;
    let total = row_bytes
        .checked_mul(height)
        .ok_or_else(|| "tight framebuffer overflow".to_owned())?;
    let mut out = Vec::with_capacity(total);
    for y in 0..height {
        let src_start = y.saturating_mul(stride);
        let Some(row) = frame
            .pixels
            .get(src_start..src_start.saturating_add(row_bytes))
        else {
            return Err("row slice out of bounds".to_owned());
        };
        if swizzle {
            for &[c0, c1, c2, c3] in row.as_chunks::<4>().0 {
                out.extend_from_slice(&[c2, c1, c0, c3]);
            }
        } else {
            out.extend_from_slice(row);
        }
    }
    Ok(out)
}

/// Encode a raw framebuffer as a valid `PNG` image.
///
/// # Errors
/// Returns an error on invalid pixel geometry or `png` encoding failure.
pub fn encode_bgra_to_png(frame: &RawFrame) -> Result<Vec<u8>, String> {
    let rgba = tight_rgba_rows(frame)?;
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::Filter::NoFilter);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("png header write failed: {e}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| format!("png image data write failed: {e}"))?;
    }
    Ok(out)
}

/// Encode one raw framebuffer to a `JPEG` payload using `ffmpeg`.
///
/// # Errors
/// Returns an error if pixel conversion fails or `ffmpeg` fails to emit valid JPEG bytes.
pub fn encode_bgra_to_jpeg(frame: &RawFrame, ffmpeg_bin: &Path) -> Result<Vec<u8>, String> {
    let bgra = tight_bgra_rows(frame)?;
    let dims = format!("{}x{}", frame.width, frame.height);
    let child = Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-s",
            &dims,
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-q:v",
            "5",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn {} for jpeg: {e}", ffmpeg_bin.display()))?;
    run_ffmpeg_jpeg_pipes(child, &bgra)
}

fn run_ffmpeg_jpeg_pipes(mut child: Child, bgra: &[u8]) -> Result<Vec<u8>, String> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "ffmpeg jpeg stdin missing".to_owned())?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg jpeg stdout missing".to_owned())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "ffmpeg jpeg stderr missing".to_owned())?;

    let (write_res, jpeg, err_text) = thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let res = stdin.write_all(bgra);
            drop(stdin);
            res
        });
        let err_reader = scope.spawn(move || {
            let mut s = String::new();
            stderr.read_to_string(&mut s).ok();
            s
        });
        let mut jpeg = Vec::with_capacity(64 * 1024);
        let read_res = stdout.read_to_end(&mut jpeg);
        let write_out = writer
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("writer panicked")));
        let err_s = err_reader.join().unwrap_or_default();
        (write_out.and(read_res), jpeg, err_s)
    });

    let status = child
        .wait()
        .map_err(|e| format!("ffmpeg jpeg wait failed: {e}"))?;
    write_res.map_err(|e| format!("ffmpeg jpeg pipe failed: {e}"))?;
    if !status.success() || jpeg.is_empty() {
        return Err(format!(
            "ffmpeg jpeg failed ({status}): {}",
            err_text.trim()
        ));
    }
    Ok(jpeg)
}

#[derive(Debug, Default)]
struct PipeBufferState {
    bytes: Vec<u8>,
    last_append: Option<Instant>,
    eof: bool,
}

/// Persistent zero-latency `H.264` subprocess encoder converting Annex B NALs into `AVCC` packets.
#[derive(Debug)]
pub struct H264StreamEncoder {
    ffmpeg_bin: PathBuf,
    active: Option<ActiveH264Proc>,
}

#[derive(Debug)]
struct ActiveH264Proc {
    width: u32,
    height: u32,
    child: Child,
    stdin: Option<ChildStdin>,
    pipe_state: Arc<(Mutex<PipeBufferState>, Condvar)>,
    reader_thread: Option<JoinHandle<()>>,
}

impl H264StreamEncoder {
    /// Create a persistent `H.264` encoder backed by `ffmpeg_bin`.
    #[must_use]
    pub const fn new(ffmpeg_bin: PathBuf) -> Self {
        Self {
            ffmpeg_bin,
            active: None,
        }
    }

    /// Encode one frame and return an `AVCC` length-prefixed `H.264` payload.
    ///
    /// # Errors
    /// Returns an error if `ffmpeg` exits or emits no Annex B NAL units before timeout.
    pub fn encode_frame(&mut self, frame: &RawFrame) -> Result<Vec<u8>, String> {
        let needs_restart = self
            .active
            .as_ref()
            .is_none_or(|p| p.width != frame.width || p.height != frame.height);
        if needs_restart {
            self.stop_active();
            self.active = Some(spawn_h264_proc(
                &self.ffmpeg_bin,
                frame.width,
                frame.height,
            )?);
        }

        let bgra = tight_bgra_rows(frame)?;
        let Some(proc) = self.active.as_mut() else {
            return Err("missing active h264 encoder".to_owned());
        };
        let Some(stdin) = proc.stdin.as_mut() else {
            return Err("h264 stdin closed".to_owned());
        };
        stdin
            .write_all(&bgra)
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("h264 stdin write failed: {e}"))?;

        let annexb = collect_au_bytes(&proc.pipe_state)?;
        annexb_to_avcc(&annexb)
    }

    fn stop_active(&mut self) {
        if let Some(mut proc) = self.active.take() {
            drop(proc.stdin.take());
            proc.child.kill().ok();
            proc.child.wait().ok();
            if let Some(handle) = proc.reader_thread.take() {
                handle.join().ok();
            }
        }
    }
}

impl Drop for H264StreamEncoder {
    fn drop(&mut self) {
        self.stop_active();
    }
}

fn spawn_h264_proc(ffmpeg_bin: &Path, width: u32, height: u32) -> Result<ActiveH264Proc, String> {
    let dims = format!("{width}x{height}");
    let mut child = Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-s",
            &dims,
            "-r",
            "30",
            "-i",
            "pipe:0",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "30",
            "-flush_packets",
            "1",
            "-f",
            "h264",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn {} for h264: {e}", ffmpeg_bin.display()))?;

    let stdin = child.stdin.take();
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg h264 stdout missing".to_owned())?;
    let pipe_state = Arc::new((Mutex::new(PipeBufferState::default()), Condvar::new()));
    let state_c = Arc::clone(&pipe_state);

    let reader_thread = thread::spawn(move || {
        let mut chunk = vec![0_u8; 64 * 1024];
        loop_read_pipe(&mut stdout, &mut chunk, &state_c);
    });

    Ok(ActiveH264Proc {
        width,
        height,
        child,
        stdin,
        pipe_state,
        reader_thread: Some(reader_thread),
    })
}

fn loop_read_pipe(
    stdout: &mut impl Read,
    chunk: &mut [u8],
    pipe_state: &(Mutex<PipeBufferState>, Condvar),
) {
    let (lock, cond) = pipe_state;
    let mut keep_reading = true;
    while keep_reading {
        match stdout.read(chunk) {
            Ok(0) | Err(_) => {
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.eof = true;
                cond.notify_all();
                keep_reading = false;
            }
            Ok(n) => {
                if let Some(bytes) = chunk.get(..n) {
                    let mut guard = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.bytes.extend_from_slice(bytes);
                    guard.last_append = Some(Instant::now());
                    cond.notify_all();
                }
            }
        }
    }
}

fn collect_au_bytes(pipe_state: &(Mutex<PipeBufferState>, Condvar)) -> Result<Vec<u8>, String> {
    let (lock, cond) = pipe_state;
    let mut guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let first_deadline = Instant::now() + H264_FIRST_BYTE_TIMEOUT;
    while guard.bytes.is_empty() && !guard.eof {
        let rem = first_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("timed out waiting for h264 frame output".to_owned());
        }
        let (next, _wait) = cond
            .wait_timeout(guard, rem)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard = next;
    }
    if guard.bytes.is_empty() {
        return Err("h264 encoder exited before producing bytes".to_owned());
    }
    let max_deadline = Instant::now() + H264_MAX_WAIT;
    while !guard.eof {
        let last = guard.last_append.unwrap_or_else(Instant::now);
        let quiet_elapsed = last.elapsed();
        let total_rem = max_deadline.saturating_duration_since(Instant::now());
        if quiet_elapsed >= H264_COALESCE_QUIET || total_rem.is_zero() {
            break;
        }
        let step = H264_COALESCE_QUIET
            .saturating_sub(quiet_elapsed)
            .min(total_rem);
        let (next, _wait) = cond
            .wait_timeout(guard, step)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard = next;
    }
    Ok(std::mem::take(&mut guard.bytes))
}

/// Convert Annex B `H.264` byte stream (`00 00 01` / `00 00 00 01`) to 4-byte length-prefixed `AVCC` format.
///
/// # Errors
/// Returns an error if no NAL units are present or a NAL exceeds `u32::MAX` bytes.
pub fn annexb_to_avcc(annexb: &[u8]) -> Result<Vec<u8>, String> {
    let mut positions = Vec::new();
    let mut idx = 0_usize;
    while let Some((start, sc_len)) = find_start_code(annexb, idx) {
        positions.push((start, start.saturating_add(sc_len)));
        idx = start.saturating_add(sc_len);
    }
    if positions.is_empty() {
        return Err("h264 bitstream contained no Annex B start codes".to_owned());
    }
    let mut out = Vec::with_capacity(annexb.len().saturating_add(16));
    for (pos_idx, &(_sc_start, nal_start)) in positions.iter().enumerate() {
        let nal_end = positions
            .get(pos_idx.saturating_add(1))
            .map_or(annexb.len(), |&(next_start, _)| next_start);
        let Some(nal) = annexb.get(nal_start..nal_end) else {
            continue;
        };
        if nal.is_empty() {
            continue;
        }
        let nal_len =
            u32::try_from(nal.len()).map_err(|_| "NAL unit length exceeds u32".to_owned())?;
        out.extend_from_slice(&nal_len.to_be_bytes());
        out.extend_from_slice(nal);
    }
    if out.is_empty() {
        return Err("h264 bitstream contained only empty NAL units".to_owned());
    }
    Ok(out)
}

fn find_start_code(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut pos = from;
    while pos.saturating_add(3) <= bytes.len() {
        if bytes.get(pos..pos.saturating_add(4)) == Some(&[0, 0, 0, 1]) {
            return Some((pos, 4));
        }
        if bytes.get(pos..pos.saturating_add(3)) == Some(&[0, 0, 1]) {
            return Some((pos, 3));
        }
        pos = pos.saturating_add(1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frame(w: u32, h: u32) -> RawFrame {
        let bpr = w * 4 + 16;
        let mut pixels = vec![0_u8; usize::try_from(bpr * h).unwrap()];
        for y in 0..h {
            for x in 0..w {
                let off = usize::try_from(y * bpr + x * 4).unwrap();
                pixels[off] = 200; // B
                pixels[off + 1] = 80; // G
                pixels[off + 2] = 30; // R
                pixels[off + 3] = 255; // A
            }
        }
        RawFrame {
            seq: 1,
            width: w,
            height: h,
            bytes_per_row: bpr,
            pixel_format: XSIM_FRAME_BGRA,
            transport: crate::frame_store::FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: Arc::from(pixels),
        }
    }

    #[test]
    fn encodes_valid_png_jpeg_and_avcc_h264() {
        let frame = sample_frame(64, 64);
        let png_bytes = encode_bgra_to_png(&frame).unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(&png_bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0_u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (64, 64));
        assert_eq!(&buf[0..4], &[30, 80, 200, 255]);

        let jpeg = encode_bgra_to_jpeg(&frame, Path::new("ffmpeg")).unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert!(jpeg.ends_with(&[0xff, 0xd9]));

        let avcc_unit = annexb_to_avcc(&[0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x65, 0x88]).unwrap();
        assert_eq!(
            avcc_unit,
            vec![0, 0, 0, 2, 0x67, 0x42, 0, 0, 0, 2, 0x65, 0x88]
        );

        let mut h264 = H264StreamEncoder::new(PathBuf::from("ffmpeg"));
        let f0 = h264.encode_frame(&frame).unwrap();
        assert!(f0.len() > 8);
        let f0_first_len =
            usize::try_from(u32::from_be_bytes(f0[0..4].try_into().unwrap())).unwrap();
        assert!(f0_first_len > 0 && 4 + f0_first_len <= f0.len());
    }
}
