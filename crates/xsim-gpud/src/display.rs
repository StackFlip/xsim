//! GPU-direct `IOSurface` presentation, `dma-buf` export, and async `frames.shm` publisher.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use metal2vulkan_runtime::{
    BlitCommandEncoder, Block, Buffer, BufferLayout, CommandBuffer, CommandQueue, Device,
    ExportHandle, MemoryClass, PixelFormat, PlaneSpec, StorageMode, Surface, SurfaceForm,
    SurfaceSpec, Texture, TextureDescriptor, TexturePlace, TextureType, TextureUsage,
};

use crate::backend::wait_verify_cb;
use crate::server::InFlightOps;
use crate::wire::{u32_le, usize_to_u32};

pub const XSIM_FRAME_MAGIC: u32 = 0x4653_5358;
pub const XSIM_FRAME_VERSION_SHM: u32 = 2;
pub const XSIM_FRAME_HEADER_SIZE: usize = 48;
pub const XSIM_FRAME_FLAG_DIAGNOSTIC: u32 = 1;
pub const XSIM_FRAME_FLAG_SHM_RING: u32 = 2;
pub const XSIM_FRAME_BGRA: u32 = 0x4247_5241;
pub const XSIM_FRAME_RGBA: u32 = 0x5247_4241;
pub const XSIM_FRAME_SHM_MAGIC: u32 = 0x5246_5358;
pub const XSIM_FRAME_SHM_VERSION: u32 = 1;
pub const XSIM_FRAME_SHM_HEADER_SIZE: usize = 64;
pub const XSIM_FRAME_SHM_SLOTS: usize = 3;
pub const XSIM_FRAME_SHM_SLOT_ALIGN: usize = 4096;
pub const XSIM_FRAME_MAX_DIMENSION: u32 = 16_384;
pub const XSIM_FRAME_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// The original 56-byte descriptor followed by a little-endian canvas identity.
pub const DMABUF_DESC_LEN: usize = 64;

const READBACK_SLOT_COUNT: usize = 3;
/// Bound backpressure if the GPU or SHM publisher stops making progress.
const READBACK_SLOT_WAIT: Duration = Duration::from_millis(500);
const PRESENT_REQ_PAYLOAD_LEN: usize = 48;
const PRESENT_REQ_EXTENDED_PAYLOAD_LEN: usize = 52;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = u64::MAX;

fn next_canvas_id() -> Result<u64, String> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| "display canvas IDs exhausted".to_owned())
}

/// Decoded `OP_PRESENT_IOSURFACE` geometry and dirty-rect parameters.
#[derive(Debug, Clone, Copy)]
pub struct PresentIosurfaceReq {
    pub seq: u64,
    pub flags: u32,
    pub pixel_format: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub rect0: [u32; 4],
    pub display_id: u32,
}

/// Statistics returned from [`DisplayPresenter::present_iosurface`].
#[derive(Debug, Clone, Copy)]
pub struct PresentStats {
    pub is_full: bool,
    pub has_dmabuf: bool,
    pub shm_queued: bool,
    pub rect_bytes: usize,
}

#[derive(Default, Debug)]
pub struct LatestDmaBufState {
    latest: Option<PresentedDmaBuf>,
    shutdown: bool,
}

/// Shared signal and latest `dma-buf` slot waited on outside `Mutex<DisplayPresenter>`.
pub type DmaBufSignal = Arc<(Mutex<LatestDmaBufState>, Condvar)>;

struct PresentedDmaBuf {
    canvas_id: u64,
    seq: u64,
    width: u32,
    height: u32,
    stride: u32,
    pixel_format: u32,
    offset: u64,
    size: u64,
    drm_modifier: u64,
    memory_type: u32,
    export_fd: Option<Arc<OwnedFd>>,
}

impl PresentedDmaBuf {
    fn publish_on_completion(
        self,
        cb: &CommandBuffer,
        signal: &DmaBufSignal,
    ) -> Result<(), String> {
        // Capture this allocation before commit. The presenter can flip or resize
        // either slot before completion, even when no SHM readback was claimed.
        let frame = self;
        let signal = Arc::clone(signal);
        cb.add_completed_handler(move |completed| {
            if completed.status() == metal2vulkan_runtime::CommandBufferStatus::Completed {
                publish_latest_dmabuf(&signal, frame);
            } else {
                drop(writeln!(
                    std::io::stderr(),
                    "display blit {} failed: {:?}",
                    frame.seq,
                    completed.error()
                ));
            }
        })
        .map_err(|e| format!("display completion handler failed: {e}"))
    }

    fn snapshot(canvas: &GpuCanvas, req: &PresentIosurfaceReq) -> Self {
        Self {
            canvas_id: canvas.canvas_id,
            seq: req.seq,
            width: canvas.width,
            height: canvas.height,
            stride: u32::try_from(canvas.export_row_pitch).unwrap_or(req.stride),
            pixel_format: canvas.wire_pixel_format,
            offset: canvas.export_offset,
            size: canvas.export_size,
            drm_modifier: canvas.drm_modifier,
            memory_type: canvas.export_memory_type,
            export_fd: canvas.export_fd.as_ref().map(Arc::clone),
        }
    }
}

fn publish_latest_dmabuf(signal: &DmaBufSignal, frame: PresentedDmaBuf) {
    let (lock, cvar) = &**signal;
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if state.shutdown
        || state
            .latest
            .as_ref()
            .is_some_and(|latest| latest.seq >= frame.seq)
    {
        return;
    }
    state.latest = Some(frame);
    cvar.notify_all();
}

impl std::fmt::Debug for PresentedDmaBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresentedDmaBuf")
            .field("seq", &self.seq)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("has_fd", &self.export_fd.is_some())
            .finish_non_exhaustive()
    }
}

struct GpuCanvas {
    canvas_id: u64,
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    wire_pixel_format: u32,
    surface: Option<Surface>,
    texture: Texture,
    export_fd: Option<Arc<OwnedFd>>,
    export_offset: u64,
    export_row_pitch: u64,
    export_size: u64,
    export_memory_type: u32,
    drm_modifier: u64,
    released_to_external: bool,
    seeded: bool,
}

/// Drop order is load-bearing: `buffer` drops before `_block`.
struct ReadbackSlot {
    buffer: Buffer,
    _block: Block,
    capacity: usize,
    busy: AtomicBool,
}

struct PublishJob {
    cb: CommandBuffer,
    slot: SlotBusyGuard,
    seq: u64,
    width: u32,
    height: u32,
    stride: u32,
    pixel_format: u32,
    flags: u32,
    display_id: u32,
    rect0: [u32; 4],
    is_full: bool,
    rect_bpr: u32,
    rect_bytes: usize,
}

struct PublisherQueue {
    #[cfg(test)]
    paused: bool,
    waiting_for_slot: bool,
    watchdog: Option<(Arc<InFlightOps>, u64)>,
    jobs: VecDeque<PublishJob>,
    shutdown: bool,
}

struct ShmRingMap {
    last_published_seq: u64,
    ptr: *mut u8,
    map_len: usize,
    slot_capacity: usize,
    ino: u64,
}

// SAFETY: `ShmRingMap` exclusively owns its `MAP_SHARED` mapping and unmaps it in `Drop`.
unsafe impl Send for ShmRingMap {}

impl Drop for ShmRingMap {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.map_len > 0 {
            // SAFETY: `self.ptr` and `self.map_len` came directly from `libc::mmap`.
            unsafe {
                libc::munmap(self.ptr.cast::<libc::c_void>(), self.map_len);
            }
        }
    }
}

struct PublisherState {
    shm_path: PathBuf,
    display_socket: Option<PathBuf>,
    ring: Option<ShmRingMap>,
    display_stream: Option<UnixStream>,
    last_slot: Option<usize>,
    last_dims: (u32, u32, u32),
    slot_needs_full: [bool; XSIM_FRAME_SHM_SLOTS],
    slot_dirty: [Option<[u32; 4]>; XSIM_FRAME_SHM_SLOTS],
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PresentFault {
    Export,
    Grow,
    Encode,
    Commit,
}

struct SlotBusyGuard(Arc<ReadbackSlot>);

impl Drop for SlotBusyGuard {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

/// GPU presentation state, `dma-buf` exporter, and async `frames.shm` publisher.
pub struct DisplayPresenter {
    device: Device,
    queue: CommandQueue,
    shm_path: Option<PathBuf>,
    canvases: [Option<GpuCanvas>; 2],
    active_canvas: usize,
    last_submitted: Option<u64>,
    readback_slots: Vec<Arc<ReadbackSlot>>,
    shm_dirty_full: Arc<AtomicBool>,
    #[cfg(test)]
    fault: Option<PresentFault>,
    latest_dmabuf: DmaBufSignal,
    publisher_sync: Option<Arc<(Mutex<PublisherQueue>, Condvar)>>,
    publisher_thread: Option<JoinHandle<()>>,
    dmabuf_log_once: bool,
}

impl std::fmt::Debug for DisplayPresenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplayPresenter")
            .field("has_shm_path", &self.shm_path.is_some())
            .field("has_canvas", &self.active_canvas_ref().is_some())
            .field("active_canvas", &self.active_canvas)
            .field("readback_slots", &self.readback_slots.len())
            .finish_non_exhaustive()
    }
}

impl DisplayPresenter {
    /// Construct a presenter sharing `device` for GPU copies and async SHM/doorbell publication.
    ///
    /// # Errors
    /// Returns an error if command queue or background publisher creation fails.
    pub fn new(
        device: Device,
        shm_path: Option<PathBuf>,
        display_socket: Option<PathBuf>,
    ) -> Result<Self, String> {
        let latest_dmabuf = Arc::new((
            Mutex::new(LatestDmaBufState {
                latest: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let shm_dirty_full = Arc::new(AtomicBool::new(true));
        let queue = device
            .new_command_queue(16)
            .map_err(|e| format!("display queue creation failed: {e}"))?;
        let (publisher_sync, publisher_thread) = match shm_path.clone() {
            Some(shm) => {
                let sync = Arc::new((
                    Mutex::new(PublisherQueue {
                        #[cfg(test)]
                        paused: false,
                        waiting_for_slot: false,
                        watchdog: None,
                        jobs: VecDeque::new(),
                        shutdown: false,
                    }),
                    Condvar::new(),
                ));
                let sync_worker = Arc::clone(&sync);
                let dirty = Arc::clone(&shm_dirty_full);
                let handle = thread::Builder::new()
                    .name("xsim-gpud-display".to_owned())
                    .spawn(move || run_publisher_loop(&shm, display_socket, &sync_worker, &dirty))
                    .map_err(|e| format!("spawn display publisher failed: {e}"))?;
                (Some(sync), Some(handle))
            }
            None => (None, None),
        };
        Ok(Self {
            device,
            queue,
            shm_path,
            canvases: [None, None],
            active_canvas: 0,
            last_submitted: None,
            readback_slots: Vec::new(),
            shm_dirty_full,
            #[cfg(test)]
            fault: None,
            latest_dmabuf,
            publisher_sync,
            publisher_thread,
            dmabuf_log_once: false,
        })
    }

    fn attach_watchdog(&self, ops: &Arc<InFlightOps>, client_scope: u64) {
        if let Some(sync) = &self.publisher_sync {
            let mut queue = sync.0.lock().unwrap_or_else(PoisonError::into_inner);
            queue.watchdog = Some((Arc::clone(ops), client_scope));
        }
    }

    /// Decode raw `OP_PRESENT_IOSURFACE` arguments and 48-byte (or 52-byte with `display_id`) payload.
    ///
    /// # Errors
    /// Returns an error if payload length or identity-rect bounds fail validation.
    pub fn decode_present_req(
        arg1: u64,
        arg2: u64,
        payload: &[u8],
    ) -> Result<PresentIosurfaceReq, String> {
        if payload.len() != PRESENT_REQ_PAYLOAD_LEN
            && payload.len() != PRESENT_REQ_EXTENDED_PAYLOAD_LEN
        {
            return Err(format!(
                "present_iosurface expected {PRESENT_REQ_PAYLOAD_LEN} or {PRESENT_REQ_EXTENDED_PAYLOAD_LEN} payload bytes, got {}",
                payload.len()
            ));
        }
        let flags = u32::try_from(arg2 & 0xffff_ffff).unwrap_or(0);
        let pixel_format = u32::try_from((arg2 >> 32) & 0xffff_ffff).unwrap_or(0);
        if pixel_format != XSIM_FRAME_BGRA && pixel_format != XSIM_FRAME_RGBA {
            return Err(format!("unsupported pixel format 0x{pixel_format:08x}"));
        }
        let width = u32_le(payload, 0)?;
        let height = u32_le(payload, 4)?;
        let stride = u32_le(payload, 8)?;
        let pres_flags = u32_le(payload, 12)?;
        let rect0 = [
            u32_le(payload, 16)?,
            u32_le(payload, 20)?,
            u32_le(payload, 24)?,
            u32_le(payload, 28)?,
        ];
        let rect1 = [
            u32_le(payload, 32)?,
            u32_le(payload, 36)?,
            u32_le(payload, 40)?,
            u32_le(payload, 44)?,
        ];
        let display_id = if payload.len() == PRESENT_REQ_EXTENDED_PAYLOAD_LEN {
            u32_le(payload, 48)?
        } else {
            0
        };
        validate_identity_rect(width, height, stride, pres_flags, rect0, rect1)?;
        Ok(PresentIosurfaceReq {
            seq: arg1,
            flags,
            pixel_format,
            width,
            height,
            stride,
            rect0,
            display_id,
        })
    }

    /// Copy `src_tex`'s dirty region to the persistent GPU canvas and queue async SHM publish.
    ///
    /// # Errors
    /// Returns an error if texture formats mismatch, identity-rect invariants fail, readback times out, or encoding fails.
    pub fn present_iosurface(
        &mut self,
        src_tex: &Texture,
        req: &PresentIosurfaceReq,
    ) -> Result<PresentStats, String> {
        if self.last_submitted.is_some_and(|seq| req.seq <= seq) {
            return Err(format!("non-increasing display sequence {}", req.seq));
        }
        let src_desc = src_tex.descriptor();
        validate_source_extent(src_desc, req)?;
        let is_full = req.rect0 == [0, 0, req.width, req.height];
        let target = if is_full && self.active_canvas_ref().is_some_and(|c| c.seeded) {
            usize::from(self.active_canvas == 0)
        } else {
            self.active_canvas
        };
        // Consume only the damage known before encoding. A concurrent publisher
        // failure must remain visible to the next submission.
        let shm_copy_full = self.shm_dirty_full.swap(false, Ordering::AcqRel) || is_full;
        let result = self.submit_frame(src_tex, req, target, is_full, shm_copy_full);
        if self.shm_path.is_some() && !result.as_ref().is_ok_and(|stats| stats.shm_queued) {
            self.shm_dirty_full.store(true, Ordering::Release);
        }
        result
    }

    fn submit_frame(
        &mut self,
        src_tex: &Texture,
        req: &PresentIosurfaceReq,
        target: usize,
        is_full: bool,
        shm_copy_full: bool,
    ) -> Result<PresentStats, String> {
        self.ensure_canvas(target, req, src_tex.descriptor().pixel_format, is_full)?;
        let (copy_bpr, copy_bytes) = shm_copy_layout(req, shm_copy_full)?;
        let claimed_slot = self.claim_shm_slot(copy_bytes, req.seq)?;
        let cb = self.encode_and_commit_blit(
            target,
            src_tex,
            req,
            shm_copy_full,
            (copy_bpr, copy_bytes),
            claimed_slot.as_ref().map(|guard| guard.0.as_ref()),
        )?;
        self.active_canvas = target;
        self.last_submitted = Some(req.seq);
        let copy_rect = if shm_copy_full {
            [0, 0, req.width, req.height]
        } else {
            req.rect0
        };
        let shm_queued = self.enqueue_publish_job(
            cb,
            claimed_slot,
            req,
            copy_rect,
            shm_copy_full,
            (copy_bpr, copy_bytes),
        );
        Ok(PresentStats {
            is_full,
            has_dmabuf: self
                .active_canvas_ref()
                .is_some_and(|c| c.export_fd.is_some()),
            shm_queued,
            rect_bytes: copy_bytes,
        })
    }

    /// Cloneable condvar signal for awaiting new `dma-buf` frames without locking `DisplayPresenter`.
    #[must_use]
    pub fn dmabuf_signal(&self) -> DmaBufSignal {
        Arc::clone(&self.latest_dmabuf)
    }

    /// Snapshot latest presented `dma-buf` metadata and duplicate its FD for `xsim-viewer`.
    ///
    /// # Errors
    /// Returns an error if `fcntl(F_DUPFD_CLOEXEC)` fails.
    #[cfg(test)]
    pub fn export_presented_dmabuf(
        &self,
    ) -> Result<(Option<OwnedFd>, [u8; DMABUF_DESC_LEN]), String> {
        export_presented_dmabuf_since(&self.latest_dmabuf, 0, 0)
    }

    /// Stop background publisher thread cleanly before Vulkan device quiescence.
    pub fn shutdown(&mut self) {
        {
            let (lock, cvar) = &*self.latest_dmabuf;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.shutdown = true;
            cvar.notify_all();
        }
        if let Some(sync) = &self.publisher_sync {
            let (lock, cond) = &**sync;
            let mut q = lock.lock().unwrap_or_else(PoisonError::into_inner);
            q.shutdown = true;
            cond.notify_all();
        }
        if let Some(handle) = self.publisher_thread.take()
            && handle.join().is_err()
        {
            // Best-effort join on daemon shutdown.
        }
        self.canvases = [None, None];
        self.active_canvas = 0;
        self.readback_slots.clear();
    }

    fn active_canvas_ref(&self) -> Option<&GpuCanvas> {
        self.canvases
            .get(self.active_canvas)
            .and_then(Option::as_ref)
    }

    fn encode_and_commit_blit(
        &mut self,
        target: usize,
        src_tex: &Texture,
        req: &PresentIosurfaceReq,
        shm_copy_full: bool,
        copy_layout: (u32, usize),
        claimed_slot: Option<&ReadbackSlot>,
    ) -> Result<CommandBuffer, String> {
        let Some(canvas) = self.canvases.get_mut(target).and_then(Option::as_mut) else {
            return Err("display canvas unexpectedly missing".to_owned());
        };
        #[cfg(test)]
        if self.fault == Some(PresentFault::Encode) {
            return Err("injected blit encoding failure".to_owned());
        }
        if canvas.released_to_external
            && let Some(surface) = &canvas.surface
        {
            surface
                .external_writes_done()
                .map_err(|e| format!("external_writes_done failed: {e}"))?;
            canvas.released_to_external = false;
        }
        let cb = self
            .queue
            .command_buffer()
            .map_err(|e| format!("display command_buffer failed: {e}"))?;
        let mut blit = cb
            .blit_command_encoder()
            .map_err(|e| format!("display blit_command_encoder failed: {e}"))?;
        encode_dirty_rect(&mut blit, src_tex, &canvas.texture, req)?;
        if let Some(slot) = claimed_slot {
            copy_canvas_to_shm(
                &mut blit,
                &canvas.texture,
                req,
                shm_copy_full,
                copy_layout,
                slot,
            )?;
        }
        if let Some(surface) = &canvas.surface {
            blit.release_surface_to_external(surface)
                .map_err(|e| format!("display release_surface_to_external failed: {e}"))?;
        }
        blit.end_encoding();
        PresentedDmaBuf::snapshot(canvas, req).publish_on_completion(&cb, &self.latest_dmabuf)?;
        #[cfg(test)]
        if self.fault == Some(PresentFault::Commit) {
            return Err("injected blit commit failure".to_owned());
        }
        cb.commit()
            .map_err(|e| format!("display cb.commit failed: {e}"))?;
        canvas.released_to_external = canvas.surface.is_some();
        canvas.seeded = true;
        Ok(cb)
    }

    fn ensure_canvas(
        &mut self,
        target: usize,
        req: &PresentIosurfaceReq,
        pixel_format: PixelFormat,
        is_full: bool,
    ) -> Result<(), String> {
        let same = self
            .canvases
            .get(target)
            .and_then(Option::as_ref)
            .is_some_and(|c| {
                (is_full || c.seeded)
                    && c.width == req.width
                    && c.height == req.height
                    && c.pixel_format == pixel_format
                    && c.wire_pixel_format == req.pixel_format
            });
        if same {
            return Ok(());
        }
        if !is_full {
            return Err("partial SFB presentation before initial full-frame seed".to_owned());
        }
        let mut desc =
            TextureDescriptor::new(TextureType::Type2D, pixel_format, req.width, req.height);
        desc.storage_mode = StorageMode::Private;
        desc.usage = TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET;
        let canvas = self.allocate_gpu_canvas(req, &desc)?;
        if self.shm_path.is_some() {
            self.prewarm_readback_slots(shm_copy_layout(req, true)?.1)?;
        }
        let slot = self
            .canvases
            .get_mut(target)
            .ok_or_else(|| "display canvas index out of bounds".to_owned())?;
        *slot = Some(canvas);
        Ok(())
    }

    fn prewarm_readback_slots(&mut self, needed_bytes: usize) -> Result<(), String> {
        let len_u64 = u64::try_from(needed_bytes)
            .map_err(|_| "readback slot size overflow".to_owned())?
            .max(4096);
        // Existing allocations grow lazily at claim time under a busy guard.
        while self.readback_slots.len() < READBACK_SLOT_COUNT {
            let slot = alloc_readback_slot(&self.device, len_u64, needed_bytes)?;
            slot.busy.store(false, Ordering::Release);
            self.readback_slots.push(slot);
        }
        Ok(())
    }

    fn allocate_gpu_canvas(
        &mut self,
        req: &PresentIosurfaceReq,
        desc: &TextureDescriptor,
    ) -> Result<GpuCanvas, String> {
        let spec = SurfaceSpec {
            handle: ExportHandle::DmaBuf,
            pitch_multiple: 256,
            start_multiple: 256,
            planes: &[PlaneSpec {
                descriptor: *desc,
                index: None,
                rows_below: 0,
            }],
        };
        let exported = self.device.new_exported_surface(&spec).ok();
        #[cfg(test)]
        let exported = exported.filter(|_| self.fault != Some(PresentFault::Export));
        if let Some((surface, export)) = exported {
            return build_exported_canvas(surface, export, desc.pixel_format, req.pixel_format);
        }
        if !self.dmabuf_log_once {
            self.dmabuf_log_once = true;
            #[expect(
                clippy::let_underscore_must_use,
                reason = "best-effort diagnostic notice when dma-buf export falls back"
            )]
            let _ = writeln!(
                std::io::stderr(),
                "xsim-gpud display dma-buf export unavailable; using private GPU canvas"
            );
        }
        // Frames are only copied in and out of this canvas. Shader or render use would need an index.
        let mut copied = *desc;
        copied.usage = TextureUsage::PIXEL_FORMAT_VIEW;
        let tex = self
            .device
            .new_texture(&copied, None)
            .map_err(|e| format!("display canvas new_texture failed: {e}"))?;
        Ok(GpuCanvas {
            canvas_id: next_canvas_id()?,
            width: req.width,
            height: req.height,
            pixel_format: desc.pixel_format,
            wire_pixel_format: req.pixel_format,
            surface: None,
            texture: tex,
            export_fd: None,
            export_offset: 0,
            export_row_pitch: u64::from(req.stride),
            export_size: 0,
            export_memory_type: 0,
            drm_modifier: DRM_FORMAT_MOD_INVALID,
            released_to_external: false,
            seeded: false,
        })
    }

    fn claim_shm_slot(
        &mut self,
        needed_bytes: usize,
        seq: u64,
    ) -> Result<Option<SlotBusyGuard>, String> {
        if self.shm_path.is_none() {
            return Ok(None);
        }
        if self.publisher_thread.is_none() {
            return Err("display publisher shut down".to_owned());
        }
        if let Some(slot) = self.try_claim_shm_slot(needed_bytes)? {
            return Ok(Some(slot));
        }
        // Only the presenter claims slots. Wait before committing the blit so a
        // final frame cannot succeed without its matching readback.
        self.wait_for_shm_slot(seq)?;
        self.try_claim_shm_slot(needed_bytes)?
            .ok_or_else(|| format!("display readback slot unavailable seq={seq}"))
            .map(Some)
    }

    fn wait_for_shm_slot(&self, seq: u64) -> Result<(), String> {
        let Some(sync) = &self.publisher_sync else {
            return Err("missing display publisher".to_owned());
        };
        let (lock, cond) = &**sync;
        let mut q = lock.lock().unwrap_or_else(PoisonError::into_inner);
        q.waiting_for_slot = true;
        #[cfg(test)]
        if q.paused {
            q.paused = false;
            cond.notify_one();
        }
        // Recheck under the queue lock in case the publisher released a slot
        // between the failed claim and registration of this waiter.
        let (mut q, timeout) = cond
            .wait_timeout_while(q, READBACK_SLOT_WAIT, |queue| {
                !queue.shutdown
                    && self
                        .readback_slots
                        .iter()
                        .all(|s| s.busy.load(Ordering::Acquire))
            })
            .unwrap_or_else(PoisonError::into_inner);
        q.waiting_for_slot = false;
        if q.shutdown {
            return Err("display publisher shut down".to_owned());
        }
        if timeout.timed_out() {
            return Err(format!("display readback slot timeout seq={seq}"));
        }
        Ok(())
    }

    fn try_claim_shm_slot(&mut self, needed_bytes: usize) -> Result<Option<SlotBusyGuard>, String> {
        for slot in &mut self.readback_slots {
            if slot
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let guard = SlotBusyGuard(Arc::clone(slot));
            if slot.capacity >= needed_bytes {
                return Ok(Some(guard));
            }
            #[cfg(test)]
            if self.fault == Some(PresentFault::Grow) {
                return Err("injected readback growth failure".to_owned());
            }
            let len = u64::try_from(needed_bytes)
                .map_err(|_| "readback slot size overflow".to_owned())?
                .max(4096);
            // Replace only after successful allocation. Dropping guard frees the old slot.
            let grown = SlotBusyGuard(alloc_readback_slot(&self.device, len, needed_bytes)?);
            *slot = Arc::clone(&grown.0);
            return Ok(Some(grown));
        }
        Ok(None)
    }

    fn enqueue_publish_job(
        &self,
        cb: CommandBuffer,
        claimed_slot: Option<SlotBusyGuard>,
        req: &PresentIosurfaceReq,
        copy_rect: [u32; 4],
        shm_copy_full: bool,
        copy_layout: (u32, usize),
    ) -> bool {
        let (Some(slot), Some(sync)) = (claimed_slot, &self.publisher_sync) else {
            return false;
        };
        let (lock, cond) = &**sync;
        let mut q = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if q.shutdown {
            return false;
        }
        q.jobs.push_back(PublishJob {
            cb,
            slot,
            seq: req.seq,
            width: req.width,
            height: req.height,
            stride: req.stride,
            pixel_format: req.pixel_format,
            flags: req.flags,
            display_id: req.display_id,
            rect0: copy_rect,
            is_full: shm_copy_full,
            rect_bpr: copy_layout.0,
            rect_bytes: copy_layout.1,
        });
        cond.notify_one();
        true
    }
}

impl Drop for DisplayPresenter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Namespace key `(client_scope, display_id)` isolating displays across devices and screens.
pub type DisplayRouteKey = (u64, u32);

#[derive(Default)]
struct DisplayRouteSlot {
    // The reservation identity also identifies this generation of the route.
    init: Arc<Mutex<()>>,
    signal: DmaBufSignal,
    presenter: Option<Arc<Mutex<DisplayPresenter>>>,
}

/// Multi-display and multi-client router multiplexing [`DisplayPresenter`]s on one Vulkan device.
type ScopeTargetMap = BTreeMap<u64, (Option<PathBuf>, Option<PathBuf>)>;

fn retire_route_slot(
    slot: &mut DisplayRouteSlot,
    presenters: &mut Vec<Arc<Mutex<DisplayPresenter>>>,
) {
    {
        let (lock, cvar) = &*slot.signal;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        st.shutdown = true;
        cvar.notify_all();
    }
    if let Some(p) = slot.presenter.take() {
        presenters.push(p);
    }
}

pub struct DisplayRouter {
    watchdog: Arc<InFlightOps>,
    device: Device,
    base_shm_path: Option<PathBuf>,
    base_display_socket: Option<PathBuf>,
    scope_targets: Mutex<ScopeTargetMap>,
    routes: Mutex<BTreeMap<DisplayRouteKey, DisplayRouteSlot>>,
}

impl std::fmt::Debug for DisplayRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplayRouter")
            .field("has_shm_path", &self.base_shm_path.is_some())
            .finish_non_exhaustive()
    }
}

impl DisplayRouter {
    /// Construct a router seeded with primary route `(0, 0)` backed by `primary_presenter`.
    #[must_use]
    pub fn new(
        device: Device,
        base_shm_path: Option<PathBuf>,
        base_display_socket: Option<PathBuf>,
        primary_presenter: Arc<Mutex<DisplayPresenter>>,
    ) -> Self {
        let watchdog = Arc::default();
        let primary_sig = {
            let primary = primary_presenter
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            primary.attach_watchdog(&watchdog, 0);
            primary.dmabuf_signal()
        };
        let mut routes = BTreeMap::new();
        routes.insert(
            (0, 0),
            DisplayRouteSlot {
                init: Arc::default(),
                signal: primary_sig,
                presenter: Some(primary_presenter),
            },
        );
        Self {
            watchdog,
            device,
            base_shm_path,
            base_display_socket,
            scope_targets: Mutex::new(BTreeMap::new()),
            routes: Mutex::new(routes),
        }
    }

    pub(crate) fn watchdog(&self) -> Arc<InFlightOps> {
        Arc::clone(&self.watchdog)
    }

    /// Register custom `(shm_path, display_socket)` base targets for one `client_scope`.
    pub fn register_scope_target(
        &self,
        client_scope: u64,
        shm_path: Option<PathBuf>,
        display_socket: Option<PathBuf>,
    ) {
        self.scope_targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(client_scope, (shm_path, display_socket));
    }

    /// Remove `client_scope` target overrides and shut down all presenters for that scope.
    pub fn unregister_scope_target(&self, client_scope: u64) {
        self.scope_targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&client_scope);
        let presenters = {
            let mut guard = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
            let keys: Vec<DisplayRouteKey> = guard
                .keys()
                .copied()
                .filter(|&(scope, _)| scope == client_scope)
                .collect();
            let mut list = Vec::new();
            for key in keys {
                if let Some(mut slot) = guard.remove(&key) {
                    retire_route_slot(&mut slot, &mut list);
                }
            }
            list
        };
        for p in presenters {
            p.lock().unwrap_or_else(PoisonError::into_inner).shutdown();
        }
    }

    /// Return the [`DmaBufSignal`] for `(client_scope, display_id)`, pre-allocating a slot if absent.
    #[must_use]
    pub fn signal_for(&self, client_scope: u64, display_id: u32) -> DmaBufSignal {
        let mut guard = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = guard.entry((client_scope, display_id)).or_default();
        Arc::clone(&slot.signal)
    }

    /// Return or initialize the [`DisplayPresenter`] bound to `(client_scope, display_id)`.
    ///
    /// # Errors
    /// Returns an error if creating the underlying presenter fails.
    pub fn presenter_for(
        &self,
        client_scope: u64,
        display_id: u32,
    ) -> Result<Arc<Mutex<DisplayPresenter>>, String> {
        let key = (client_scope, display_id);
        let init = {
            let mut routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
            let slot = routes.entry(key).or_default();
            if let Some(existing) = &slot.presenter {
                return Ok(Arc::clone(existing));
            }
            Arc::clone(&slot.init)
        };
        let _reservation = init.lock().unwrap_or_else(PoisonError::into_inner);
        {
            let routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
            let slot = routes
                .get(&key)
                .filter(|slot| Arc::ptr_eq(&slot.init, &init))
                .ok_or_else(|| "display route retired before initialization".to_owned())?;
            if let Some(existing) = &slot.presenter {
                return Ok(Arc::clone(existing));
            }
        }
        // Build against a private signal. Only the installed presenter can
        // shut down the signal that belongs to this generation's waiters.
        let mut presenter = self.create_presenter(client_scope, display_id)?;
        let mut routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = routes
            .get_mut(&key)
            .filter(|slot| Arc::ptr_eq(&slot.init, &init))
            .ok_or_else(|| "display route retired during initialization".to_owned())?;
        presenter.latest_dmabuf = Arc::clone(&slot.signal);
        let installed = Arc::new(Mutex::new(presenter));
        slot.presenter = Some(Arc::clone(&installed));
        Ok(installed)
    }

    fn create_presenter(
        &self,
        client_scope: u64,
        display_id: u32,
    ) -> Result<DisplayPresenter, String> {
        let custom_target = self
            .scope_targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&client_scope)
            .cloned();
        let (shm, sock) = match custom_target {
            Some((custom_shm, custom_sock)) => {
                derive_display_paths(custom_shm.as_deref(), custom_sock.as_deref(), 0, display_id)
            }
            None => derive_display_paths(
                self.base_shm_path.as_deref(),
                self.base_display_socket.as_deref(),
                client_scope,
                display_id,
            ),
        };
        let presenter = DisplayPresenter::new(self.device.clone(), shm, sock)?;
        presenter.attach_watchdog(&self.watchdog, client_scope);
        Ok(presenter)
    }

    /// Shut down all routed display presenters cleanly.
    pub fn shutdown_all(&self) {
        let presenters: Vec<Arc<Mutex<DisplayPresenter>>> = {
            let mut guard = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
            let mut list = Vec::new();
            for slot in guard.values_mut() {
                retire_route_slot(slot, &mut list);
            }
            guard.clear();
            list
        };
        for p in presenters {
            p.lock().unwrap_or_else(PoisonError::into_inner).shutdown();
        }
    }
}

fn derive_display_paths(
    base_shm: Option<&Path>,
    base_sock: Option<&Path>,
    client_scope: u64,
    display_id: u32,
) -> (Option<PathBuf>, Option<PathBuf>) {
    if client_scope == 0 && display_id == 0 {
        return (
            base_shm.map(Path::to_path_buf),
            base_sock.map(Path::to_path_buf),
        );
    }
    let suffix = if client_scope == 0 {
        format!("{display_id}")
    } else {
        format!("scope-{client_scope}.{display_id}")
    };
    let shm = base_shm
        .and_then(Path::parent)
        .map(|dir| dir.join(format!("frames.{suffix}.shm")));
    let sock = base_sock
        .and_then(Path::parent)
        .map(|dir| dir.join(format!("display.{suffix}.sock")));
    (shm, sock)
}

/// Wait up to `wait_ms` (capped at `200 ms`) for a presented `dma-buf` with `seq > min_after_seq`
/// and duplicate its FD only when newer than `min_after_seq` (or when `min_after_seq == 0`).
///
/// # Errors
/// Returns an error if `fcntl(F_DUPFD_CLOEXEC)` fails.
pub fn export_presented_dmabuf_since(
    signal: &DmaBufSignal,
    min_after_seq: u64,
    wait_ms: u64,
) -> Result<(Option<OwnedFd>, [u8; DMABUF_DESC_LEN]), String> {
    let (lock, cvar) = &**signal;
    let wait = Duration::from_millis(wait_ms.min(200));
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if !wait.is_zero() && !guard.shutdown {
        let deadline = Instant::now() + wait;
        while !guard.shutdown
            && guard
                .latest
                .as_ref()
                .is_none_or(|info| info.seq <= min_after_seq)
        {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (next_guard, _wait) = cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
        }
    }
    if guard.shutdown {
        return Err("display route retired".to_owned());
    }
    let Some(info) = guard.latest.as_ref() else {
        return Ok((None, [0u8; DMABUF_DESC_LEN]));
    };
    let should_export = min_after_seq == 0 || info.seq > min_after_seq;
    let dup_fd = if should_export {
        info.export_fd.as_deref().map(dup_fd_cloexec).transpose()?
    } else {
        None
    };
    let desc = encode_dmabuf_desc(info, dup_fd.is_some());
    Ok((dup_fd, desc))
}

fn encode_dmabuf_desc(info: &PresentedDmaBuf, has_fd: bool) -> [u8; DMABUF_DESC_LEN] {
    let mut out = [0u8; DMABUF_DESC_LEN];
    out[0..8].copy_from_slice(&info.seq.to_le_bytes());
    out[8..12].copy_from_slice(&info.width.to_le_bytes());
    out[12..16].copy_from_slice(&info.height.to_le_bytes());
    out[16..20].copy_from_slice(&info.stride.to_le_bytes());
    out[20..24].copy_from_slice(&info.pixel_format.to_le_bytes());
    out[24..32].copy_from_slice(&info.offset.to_le_bytes());
    out[32..40].copy_from_slice(&info.size.to_le_bytes());
    out[40..48].copy_from_slice(&info.drm_modifier.to_le_bytes());
    out[48..52].copy_from_slice(&info.memory_type.to_le_bytes());
    out[52..56].copy_from_slice(&u32::from(has_fd).to_le_bytes());
    out[56..64].copy_from_slice(&info.canvas_id.to_le_bytes());
    out
}

fn build_exported_canvas(
    surface: Surface,
    export: metal2vulkan_runtime::SurfaceExport,
    pixel_format: PixelFormat,
    wire_pixel_format: u32,
) -> Result<GpuCanvas, String> {
    let plane = export
        .planes
        .first()
        .copied()
        .ok_or_else(|| "exported surface returned no planes".to_owned())?;
    let tex = surface
        .planes()
        .first()
        .cloned()
        .ok_or_else(|| "exported surface returned no plane textures".to_owned())?;
    let drm_modifier = match export.form {
        SurfaceForm::InPlace => DRM_FORMAT_MOD_LINEAR,
        SurfaceForm::Copy(_) => DRM_FORMAT_MOD_INVALID,
    };
    let width = tex.descriptor().width;
    let height = tex.descriptor().height;
    Ok(GpuCanvas {
        canvas_id: next_canvas_id()?,
        width,
        height,
        pixel_format,
        wire_pixel_format,
        surface: Some(surface),
        texture: tex,
        export_fd: Some(Arc::new(export.export.handle)),
        export_offset: plane.offset,
        export_row_pitch: plane.row_pitch,
        export_size: export.export.size,
        export_memory_type: export.export.memory_type,
        drm_modifier,
        released_to_external: false,
        seeded: false,
    })
}

fn validate_source_extent(
    src_desc: &TextureDescriptor,
    req: &PresentIosurfaceReq,
) -> Result<(), String> {
    let needed_w = req.rect0[0].saturating_add(req.rect0[2]);
    let needed_h = req.rect0[1].saturating_add(req.rect0[3]);
    if src_desc.width < needed_w || src_desc.height < needed_h {
        return Err(format!(
            "source texture {}x{} smaller than rect {}x{}@{},{}",
            src_desc.width, src_desc.height, req.rect0[2], req.rect0[3], req.rect0[0], req.rect0[1]
        ));
    }
    Ok(())
}

fn validate_identity_rect(
    width: u32,
    height: u32,
    stride: u32,
    pres_flags: u32,
    rect0: [u32; 4],
    rect1: [u32; 4],
) -> Result<(), String> {
    if pres_flags != 24
        || width == 0
        || height == 0
        || width > XSIM_FRAME_MAX_DIMENSION
        || height > XSIM_FRAME_MAX_DIMENSION
    {
        return Err("invalid presentation geometry or flags".to_owned());
    }
    let min_stride = u64::from(width).saturating_mul(4);
    let payload_bytes = u64::from(stride).saturating_mul(u64::from(height));
    if u64::from(stride) < min_stride || payload_bytes > XSIM_FRAME_MAX_BYTES {
        return Err("invalid presentation stride or frame byte size".to_owned());
    }
    if rect0 != rect1 || rect0[2] == 0 || rect0[3] == 0 {
        return Err("mismatched or empty SFB rect tuple".to_owned());
    }
    if rect0[0] > width
        || rect0[1] > height
        || rect0[2] > width - rect0[0]
        || rect0[3] > height - rect0[1]
    {
        return Err("SFB rect exceeds framebuffer dimensions".to_owned());
    }
    Ok(())
}

fn encode_dirty_rect(
    blit: &mut BlitCommandEncoder,
    src_tex: &Texture,
    dst: &Texture,
    req: &PresentIosurfaceReq,
) -> Result<(), String> {
    let dirty_place = TexturePlace {
        slice: 0,
        level: 0,
        origin: [req.rect0[0], req.rect0[1], 0],
    };
    let dirty_size = [req.rect0[2], req.rect0[3], 1];
    blit.copy_from_texture(src_tex, dirty_place, dirty_size, dst, dirty_place)
        .map_err(|e| format!("display copy_from_texture failed: {e}"))
}

fn copy_canvas_to_shm(
    blit: &mut BlitCommandEncoder,
    canvas_tex: &Texture,
    req: &PresentIosurfaceReq,
    shm_copy_full: bool,
    copy_layout: (u32, usize),
    slot: &ReadbackSlot,
) -> Result<(), String> {
    let (shm_place, shm_size) = if shm_copy_full {
        (
            TexturePlace {
                slice: 0,
                level: 0,
                origin: [0, 0, 0],
            },
            [req.width, req.height, 1],
        )
    } else {
        (
            TexturePlace {
                slice: 0,
                level: 0,
                origin: [req.rect0[0], req.rect0[1], 0],
            },
            [req.rect0[2], req.rect0[3], 1],
        )
    };
    let layout = BufferLayout {
        offset: 0,
        bytes_per_row: u64::from(copy_layout.0),
        bytes_per_image: u64::try_from(copy_layout.1).unwrap_or(0),
    };
    blit.copy_from_texture_to_buffer(canvas_tex, shm_place, shm_size, &slot.buffer, layout)
        .map_err(|e| format!("display copy_from_texture_to_buffer failed: {e}"))
}

fn shm_copy_layout(req: &PresentIosurfaceReq, shm_copy_full: bool) -> Result<(u32, usize), String> {
    let (rect_bpr, rows) = if shm_copy_full {
        (req.stride, req.height)
    } else {
        let bpr = req.rect0[2]
            .checked_mul(4)
            .ok_or_else(|| "dirty rect bytes_per_row overflow".to_owned())?;
        (bpr, req.rect0[3])
    };
    let rect_bytes_u64 = u64::from(rect_bpr).saturating_mul(u64::from(rows));
    let rect_bytes = usize::try_from(rect_bytes_u64)
        .map_err(|_| "dirty rect byte count overflows usize".to_owned())?;
    Ok((rect_bpr, rect_bytes))
}

fn alloc_readback_slot(
    device: &Device,
    block_len: u64,
    capacity: usize,
) -> Result<Arc<ReadbackSlot>, String> {
    let block = device
        .take_block(MemoryClass::Shared, block_len)
        .map_err(|e| format!("display take_block(Shared) failed: {e}"))?;
    let buffer = device
        .new_buffer(block.id, 0, block_len, None)
        .map_err(|e| format!("display new_buffer(Shared) failed: {e}"))?;
    Ok(Arc::new(ReadbackSlot {
        buffer,
        _block: block,
        capacity,
        busy: AtomicBool::new(true),
    }))
}

fn dup_fd_cloexec(fd: &OwnedFd) -> Result<OwnedFd, String> {
    // SAFETY: `fd` is an open owned file descriptor.
    let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        return Err(format!(
            "fcntl(F_DUPFD_CLOEXEC) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `raw` is a newly created file descriptor returned by `F_DUPFD_CLOEXEC`.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn run_publisher_loop(
    shm_path: &Path,
    display_socket: Option<PathBuf>,
    sync: &Arc<(Mutex<PublisherQueue>, Condvar)>,
    dirty: &AtomicBool,
) {
    let mut diagnostics = 0_u64;
    let mut state = PublisherState {
        shm_path: shm_path.to_path_buf(),
        display_socket,
        ring: None,
        display_stream: None,
        last_slot: None,
        last_dims: (0, 0, 0),
        slot_needs_full: [true; XSIM_FRAME_SHM_SLOTS],
        slot_dirty: [None; XSIM_FRAME_SHM_SLOTS],
    };
    loop {
        let (job, watchdog) = {
            let (lock, cond) = &**sync;
            let mut q = lock.lock().unwrap_or_else(PoisonError::into_inner);
            // The previous job dropped its slot before we reacquired the lock.
            if q.waiting_for_slot {
                cond.notify_one();
            }
            while q.jobs.is_empty() && !q.shutdown {
                q = cond.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
            #[cfg(test)]
            while q.paused && !q.shutdown {
                q = cond.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
            let Some(next) = q.jobs.pop_front() else {
                if q.shutdown {
                    break;
                }
                continue;
            };
            (next, q.watchdog.clone())
        };
        let _guard = watchdog
            .as_ref()
            .map(|(ops, scope)| ops.track_publish(*scope, job.seq));
        if let Err(err) = process_publish_job(&mut state, &job, &mut diagnostics) {
            // Already queued partials must never build on a frame with missing damage.
            state.last_slot = None;
            dirty.store(true, Ordering::Release);
            log_publisher_error(&mut std::io::stderr(), &mut diagnostics, job.seq, &err);
        }
    }
}

/// # Safety
/// Both `src` (`len` bytes) and `dst` (`len` bytes) must be valid, non-overlapping slices.
unsafe fn copy_ptr_bytes(src: *const u8, dst: *mut u8, len: usize) {
    // SAFETY: Caller guarantees non-overlapping readable/writable spans of `len` bytes.
    unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
}

fn ring_offset_ptr(ring_ptr: *mut u8, byte_off: usize) -> *mut u8 {
    // SAFETY: Caller ensures `byte_off` stays inside the mapped ring allocation.
    unsafe { ring_ptr.add(byte_off) }
}

fn rect_union(existing: Option<[u32; 4]>, added: [u32; 4]) -> [u32; 4] {
    let Some(cur) = existing else {
        return added;
    };
    let x0 = cur[0].min(added[0]);
    let y0 = cur[1].min(added[1]);
    let x1 = cur[0]
        .saturating_add(cur[2])
        .max(added[0].saturating_add(added[2]));
    let y1 = cur[1]
        .saturating_add(cur[3])
        .max(added[1].saturating_add(added[3]));
    [x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)]
}

fn copy_slot_rect_from_prev(
    ring_ptr: *mut u8,
    prev_off: usize,
    slot_off: usize,
    job: &PublishJob,
    frame_size: usize,
    rect: [u32; 4],
) -> usize {
    let width = usize::try_from(job.width).unwrap_or(0);
    let height = usize::try_from(job.height).unwrap_or(0);
    let dst_stride = usize::try_from(job.stride).unwrap_or(0);
    let x0 = usize::try_from(rect[0]).unwrap_or(0).min(width);
    let y0 = usize::try_from(rect[1]).unwrap_or(0).min(height);
    let x1 = usize::try_from(rect[0].saturating_add(rect[2]))
        .unwrap_or(width)
        .min(width);
    let y1 = usize::try_from(rect[1].saturating_add(rect[3]))
        .unwrap_or(height)
        .min(height);
    let x_bytes = x0.saturating_mul(4);
    let row_bytes = x1.saturating_sub(x0).saturating_mul(4);
    if row_bytes == 0 || y0 >= y1 || x_bytes.saturating_add(row_bytes) > dst_stride {
        return 0;
    }
    let mut copied = 0usize;
    for y in y0..y1 {
        let off_in_slot = y * dst_stride + x_bytes;
        if off_in_slot.saturating_add(row_bytes) > frame_size {
            break;
        }
        let src = ring_offset_ptr(ring_ptr, prev_off + off_in_slot);
        let dst = ring_offset_ptr(ring_ptr, slot_off + off_in_slot);
        // SAFETY: Distinct ring slots are disjoint spans of `row_bytes` bytes.
        unsafe { copy_ptr_bytes(src, dst, row_bytes) };
        copied = copied.saturating_add(row_bytes);
    }
    copied
}

fn sync_partial_slot_from_prev(
    state: &mut PublisherState,
    ring_ptr: *mut u8,
    slot_capacity: usize,
    prev_slot: usize,
    slot_idx: usize,
    job: &PublishJob,
    frame_size: usize,
) -> usize {
    let mut copied = 0usize;
    if prev_slot != slot_idx {
        let prev_off = XSIM_FRAME_SHM_HEADER_SIZE + prev_slot * slot_capacity;
        let slot_off = XSIM_FRAME_SHM_HEADER_SIZE + slot_idx * slot_capacity;
        let needs_full = state.slot_needs_full.get(slot_idx).copied().unwrap_or(true);
        if needs_full {
            let src = ring_offset_ptr(ring_ptr, prev_off);
            let dst = ring_offset_ptr(ring_ptr, slot_off);
            // SAFETY: Distinct ring slots are disjoint spans of `frame_size` bytes.
            unsafe { copy_ptr_bytes(src, dst, frame_size) };
            copied = frame_size;
            if let Some(flag) = state.slot_needs_full.get_mut(slot_idx) {
                *flag = false;
            }
        } else if let Some(dirty) = state.slot_dirty.get(slot_idx).copied().flatten() {
            copied = copy_slot_rect_from_prev(ring_ptr, prev_off, slot_off, job, frame_size, dirty);
        }
    }
    if let Some(dirty_entry) = state.slot_dirty.get_mut(slot_idx) {
        *dirty_entry = None;
    }
    for other in 0..XSIM_FRAME_SHM_SLOTS {
        if other == slot_idx {
            continue;
        }
        let still_needs_full = state.slot_needs_full.get(other).copied().unwrap_or(true);
        if !still_needs_full && let Some(entry) = state.slot_dirty.get_mut(other) {
            *entry = Some(rect_union(*entry, job.rect0));
        }
    }
    copied
}

fn publish_job_bytes(
    state: &mut PublisherState,
    job: &PublishJob,
    src_ptr: *const u8,
    frame_size: usize,
) -> Option<(usize, usize)> {
    let ring = state.ring.as_ref()?;
    let cur_dims = (job.width, job.height, job.stride);
    let prev_slot = if job.is_full {
        None
    } else {
        Some(state.last_slot.filter(|_| state.last_dims == cur_dims)?)
    };
    // A sequence gap can reuse the previous reader's slot sooner than
    // its three-slot safety window predicts. Invalidate before any pixel write.
    if ring.last_published_seq.checked_add(1) != Some(job.seq) {
        ring.sequence().store(0, Ordering::Release);
        fence(Ordering::Release);
    }
    let ring_ptr = ring.ptr;
    let slot_capacity = ring.slot_capacity;
    let slot_idx = usize::try_from(job.seq).unwrap_or(0) % XSIM_FRAME_SHM_SLOTS;
    let slot_off = XSIM_FRAME_SHM_HEADER_SIZE + slot_idx * slot_capacity;
    let copied = if let Some(prev_slot) = prev_slot {
        let sync_copied = sync_partial_slot_from_prev(
            state,
            ring_ptr,
            slot_capacity,
            prev_slot,
            slot_idx,
            job,
            frame_size,
        );
        copy_dirty_rows_to_slot(src_ptr, ring_ptr, slot_off, job);
        sync_copied.saturating_add(job.rect_bytes)
    } else {
        let len = frame_size.min(job.rect_bytes);
        let dst = ring_offset_ptr(ring_ptr, slot_off);
        // SAFETY: `src_ptr` and `dst` are disjoint spans of `len` bytes.
        unsafe { copy_ptr_bytes(src_ptr, dst, len) };
        state.slot_needs_full = [true; XSIM_FRAME_SHM_SLOTS];
        if let Some(flag) = state.slot_needs_full.get_mut(slot_idx) {
            *flag = false;
        }
        state.slot_dirty = [None; XSIM_FRAME_SHM_SLOTS];
        len
    };
    if let Some(ring_ref) = state.ring.as_mut() {
        publish_ring_header(
            ring_ref,
            slot_idx,
            job,
            u64::try_from(frame_size).unwrap_or(0),
        );
    }
    state.last_slot = Some(slot_idx);
    state.last_dims = cur_dims;
    Some((slot_idx, copied))
}

fn log_publisher_error(out: &mut impl Write, count: &mut u64, seq: u64, err: &str) {
    const MAX_DIAGNOSTICS: u64 = 8;
    *count = count.saturating_add(1);
    if *count <= MAX_DIAGNOSTICS {
        drop(writeln!(out, "display publication {seq}: {err:.512}"));
    } else if *count == MAX_DIAGNOSTICS + 1 || *count == 4_u64.pow(count.ilog(4)) {
        drop(writeln!(
            out,
            "display publication {seq}: further errors suppressed (count={count}); last={err:.512}"
        ));
    }
}

fn process_publish_job(
    state: &mut PublisherState,
    job: &PublishJob,
    diagnostics: &mut u64,
) -> Result<(), String> {
    wait_verify_cb(&job.cb)?;
    let src_ptr = job
        .slot
        .0
        .buffer
        .contents()
        .ok_or_else(|| "missing readback buffer mapping".to_owned())?;
    let frame_size_u64 = u64::from(job.stride) * u64::from(job.height);
    let frame_size =
        usize::try_from(frame_size_u64).map_err(|_| "frame size overflow".to_owned())?;
    ensure_publisher_ring(state, frame_size)?;
    let (slot_idx, _) = publish_job_bytes(state, job, src_ptr.as_ptr(), frame_size)
        .ok_or_else(|| "missing SHM seed for partial frame".to_owned())?;
    // Doorbell failure does not invalidate an already published ring header.
    if let Err(err) = send_xssf_v2_doorbell(state, job, slot_idx, frame_size_u64) {
        log_publisher_error(
            &mut std::io::stderr(),
            diagnostics,
            job.seq,
            &format!("doorbell failed: {err}"),
        );
    }
    Ok(())
}

fn copy_dirty_rows_to_slot(
    src_ptr: *const u8,
    ring_ptr: *mut u8,
    slot_off: usize,
    job: &PublishJob,
) {
    let copy_len = usize::try_from(job.rect_bpr).unwrap_or(0);
    let dst_stride = usize::try_from(job.stride).unwrap_or(0);
    let x_bytes = usize::try_from(job.rect0[0]).unwrap_or(0).saturating_mul(4);
    let y0 = usize::try_from(job.rect0[1]).unwrap_or(0);
    let rows = usize::try_from(job.rect0[3]).unwrap_or(0);
    for row in 0..rows {
        let src_off = row * copy_len;
        let dst_off = slot_off + (y0 + row) * dst_stride + x_bytes;
        if src_off + copy_len > job.rect_bytes {
            break;
        }
        // SAFETY: `src_off` stays inside `job.rect_bytes` of the staging buffer.
        let src = unsafe { src_ptr.add(src_off) };
        let dst = ring_offset_ptr(ring_ptr, dst_off);
        // SAFETY: Staging buffer and SHM ring slot are disjoint spans of `copy_len` bytes.
        unsafe { copy_ptr_bytes(src, dst, copy_len) };
    }
}

fn ensure_publisher_ring(state: &mut PublisherState, payload_bytes: usize) -> Result<(), String> {
    let align = XSIM_FRAME_SHM_SLOT_ALIGN;
    let needed_cap = payload_bytes.max(1).div_ceil(align) * align;
    let current_ino = std::fs::metadata(&state.shm_path).map(|m| m.ino()).ok();
    if let Some(ring) = &state.ring
        && ring.slot_capacity >= needed_cap
        && current_ino == Some(ring.ino)
    {
        return Ok(());
    }
    state.ring = None;
    state.last_slot = None;
    state.slot_needs_full = [true; XSIM_FRAME_SHM_SLOTS];
    state.slot_dirty = [None; XSIM_FRAME_SHM_SLOTS];

    if let Some(parent) = state.shm_path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        return Err(format!("create_dir_all {} failed: {err}", parent.display()));
    }
    let total_len = XSIM_FRAME_SHM_HEADER_SIZE + XSIM_FRAME_SHM_SLOTS * needed_cap;
    let file = open_shm_ring_file(&state.shm_path, total_len)?;
    let ino = file.metadata().map_err(|e| e.to_string())?.ino();
    // SAFETY: `file` is resized to `total_len` bytes and opened read-write.
    let raw_ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            total_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if raw_ptr == libc::MAP_FAILED || raw_ptr.is_null() {
        return Err(format!(
            "mmap frames.shm failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let ptr = raw_ptr.cast::<u8>();
    init_xsfr_header(ptr, needed_cap);
    state.ring = Some(ShmRingMap {
        last_published_seq: 0,
        ptr,
        map_len: total_len,
        slot_capacity: needed_cap,
        ino,
    });
    Ok(())
}

fn open_shm_ring_file(path: &Path, total_len: usize) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| format!("open {} failed: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))
        .map_err(|e| format!("chmod {} failed: {e}", path.display()))?;
    file.set_len(u64::try_from(total_len).unwrap_or(0))
        .map_err(|e| format!("set_len {} failed: {e}", path.display()))?;
    Ok(file)
}

fn init_xsfr_header(ptr: *mut u8, slot_capacity: usize) {
    let mut hdr = [0u8; XSIM_FRAME_SHM_HEADER_SIZE];
    hdr[0..4].copy_from_slice(&XSIM_FRAME_SHM_MAGIC.to_le_bytes());
    hdr[4..8].copy_from_slice(&XSIM_FRAME_SHM_VERSION.to_le_bytes());
    let hdr_sz = usize_to_u32(XSIM_FRAME_SHM_HEADER_SIZE, "hdr_size").unwrap_or(64);
    let slots = usize_to_u32(XSIM_FRAME_SHM_SLOTS, "slots").unwrap_or(3);
    hdr[8..12].copy_from_slice(&hdr_sz.to_le_bytes());
    hdr[12..16].copy_from_slice(&slots.to_le_bytes());
    hdr[16..24].copy_from_slice(&(u64::try_from(slot_capacity).unwrap_or(0)).to_le_bytes());
    // SAFETY: `ptr` maps at least `XSIM_FRAME_SHM_HEADER_SIZE` bytes of the freshly opened ring.
    unsafe {
        std::ptr::copy_nonoverlapping(hdr.as_ptr(), ptr, XSIM_FRAME_SHM_HEADER_SIZE);
    }
    fence(Ordering::Release);
}

fn publish_ring_header(ring: &mut ShmRingMap, slot_idx: usize, job: &PublishJob, frame_size: u64) {
    let mut meta = [0u8; 32];
    meta[0..4].copy_from_slice(&(usize_to_u32(slot_idx, "slot").unwrap_or(0)).to_le_bytes());
    meta[4..8].copy_from_slice(&job.width.to_le_bytes());
    meta[8..12].copy_from_slice(&job.height.to_le_bytes());
    meta[12..16].copy_from_slice(&job.stride.to_le_bytes());
    meta[16..20].copy_from_slice(&job.pixel_format.to_le_bytes());
    meta[20..28].copy_from_slice(&frame_size.to_le_bytes());
    // Reserve bytes [60..64] of XSFR header carry `display_id: u32` (0 = primary).
    meta[28..32].copy_from_slice(&job.display_id.to_le_bytes());
    let meta_dst = ring_offset_ptr(ring.ptr, 32);
    // SAFETY: `meta_dst` points to `32..64` inside the mapped 64-byte header.
    unsafe { copy_ptr_bytes(meta.as_ptr(), meta_dst, 32) };
    ring.sequence().store(job.seq, Ordering::Release);
    ring.last_published_seq = job.seq;
}

impl ShmRingMap {
    fn sequence(&self) -> &AtomicU64 {
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "mmap base is page-aligned so byte offset 24 is 8-byte aligned"
        )]
        let seq_ptr = ring_offset_ptr(self.ptr, 24).cast::<u64>();
        // SAFETY: The aligned word at 24..32 is live for self's lifetime and
        // the publisher uses only atomic accesses after header initialization.
        unsafe { AtomicU64::from_ptr(seq_ptr) }
    }
}

// A blocking connect can also stall indefinitely when the listener backlog fills.
fn connect_doorbell(path: &Path) -> std::io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let mut addr = libc::sockaddr_un {
        sun_family: libc::sa_family_t::try_from(libc::AF_UNIX)
            .map_err(|_| std::io::ErrorKind::InvalidInput)?,
        sun_path: [0; 108],
    };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    for (dst, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = libc::c_char::from_le_bytes([*byte]);
    }
    let flags = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: AF_UNIX stream socket with valid Linux flags and default protocol.
    let raw = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: socket just returned a uniquely owned nonnegative descriptor.
    let stream = unsafe { UnixStream::from_raw_fd(raw) };
    let len = libc::socklen_t::try_from(size_of_val(&addr))
        .map_err(|_| std::io::ErrorKind::InvalidInput)?;
    // SAFETY: addr is an initialized sockaddr_un with a terminated path and valid length.
    if unsafe { libc::connect(raw, (&raw const addr).cast(), len) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(stream)
}

fn send_xssf_v2_doorbell(
    state: &mut PublisherState,
    job: &PublishJob,
    slot_idx: usize,
    frame_size: u64,
) -> std::io::Result<()> {
    let Some(sock_path) = &state.display_socket else {
        return Ok(());
    };
    let slot_u32 = u32::try_from(slot_idx).unwrap_or(0) & 0xff;
    let disp_u16 = job.display_id & 0xffff;
    let v2_flags = (job.flags & XSIM_FRAME_FLAG_DIAGNOSTIC)
        | XSIM_FRAME_FLAG_SHM_RING
        | (slot_u32 << 8)
        | (disp_u16 << 16);
    let mut hdr = [0u8; XSIM_FRAME_HEADER_SIZE];
    hdr[0..4].copy_from_slice(&XSIM_FRAME_MAGIC.to_le_bytes());
    hdr[4..8].copy_from_slice(&XSIM_FRAME_VERSION_SHM.to_le_bytes());
    hdr[8..12].copy_from_slice(
        &(usize_to_u32(XSIM_FRAME_HEADER_SIZE, "xssf_hdr").unwrap_or(48)).to_le_bytes(),
    );
    hdr[12..16].copy_from_slice(&v2_flags.to_le_bytes());
    hdr[16..24].copy_from_slice(&job.seq.to_le_bytes());
    hdr[24..28].copy_from_slice(&job.width.to_le_bytes());
    hdr[28..32].copy_from_slice(&job.height.to_le_bytes());
    hdr[32..36].copy_from_slice(&job.stride.to_le_bytes());
    hdr[36..40].copy_from_slice(&job.pixel_format.to_le_bytes());
    hdr[40..48].copy_from_slice(&frame_size.to_le_bytes());

    write_doorbell(&mut state.display_stream, sock_path, &hdr)
}

fn write_doorbell(
    connected: &mut Option<UnixStream>,
    path: &Path,
    hdr: &[u8; XSIM_FRAME_HEADER_SIZE],
) -> std::io::Result<()> {
    if let Some(stream) = connected.as_mut()
        && stream.write_all(hdr).is_ok()
    {
        return Ok(());
    }
    // Never resume a partial header on a new connection.
    *connected = None;
    let mut stream = connect_doorbell(path)?;
    stream.write_all(hdr)?;
    *connected = Some(stream);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publisher_logs_first_eight_then_suppression_and_powers_of_four() {
        let mut count = 0;
        let mut output = Vec::new();
        for n in 1..=1025 {
            output.clear();
            log_publisher_error(&mut output, &mut count, n + 10, &format!("error {n}"));
            let seq = n + 10;
            let expected = match n {
                1..=8 => format!("display publication {seq}: error {n}\n"),
                9 | 16 | 64 | 256 | 1024 => format!(
                    "display publication {seq}: further errors suppressed (count={n}); last=error {n}\n"
                ),
                _ => String::new(),
            };
            assert_eq!(output, expected.as_bytes());
        }
        assert_eq!(count, 1025);
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/xsim-display-{}-{id}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    #[test]
    fn full_doorbell_socket_reconnects_with_a_complete_header() {
        use std::io::Read;
        let dir = TestDir::new();
        let path = dir.0.join("doorbell.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let mut blocked = connect_doorbell(&path).unwrap();
        let (_stalled, _) = listener.accept().unwrap();
        let data = [0; XSIM_FRAME_HEADER_SIZE];
        let mut full = false;
        for _ in 0..65536 {
            if let Err(err) = blocked.write_all(&data) {
                assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
                full = true;
                break;
            }
        }
        assert!(full);
        let mut connected = Some(blocked);
        let hdr = [7; XSIM_FRAME_HEADER_SIZE];
        write_doorbell(&mut connected, &path, &hdr).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (mut receiver, _) = listener.accept().unwrap();
        let mut buf = [0; XSIM_FRAME_HEADER_SIZE];
        receiver.read_exact(&mut buf).unwrap();
        assert_eq!(buf, hdr);
    }

    #[test]
    fn dmabuf_signal_skips_duplicate_seq_and_wakes_on_publish() {
        let signal: DmaBufSignal = Arc::new((
            Mutex::new(LatestDmaBufState {
                latest: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (fd0, desc0) = export_presented_dmabuf_since(&signal, 0, 0).expect("empty");
        assert!(fd0.is_none());
        assert_eq!(desc0.get(..8), Some(0u64.to_le_bytes().as_slice()));

        let (r_fd, _w_fd) = UnixStream::pair().expect("pair");
        let export_fd = Arc::new(OwnedFd::from(r_fd));
        let make_frame = |seq: u64, fd: &Arc<OwnedFd>| PresentedDmaBuf {
            canvas_id: 1,
            seq,
            width: 4,
            height: 4,
            stride: 16,
            pixel_format: XSIM_FRAME_BGRA,
            offset: 0,
            size: 64,
            drm_modifier: 0,
            memory_type: 1,
            export_fd: Some(Arc::clone(fd)),
        };
        signal
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .latest = Some(make_frame(5, &export_fd));

        let (dup_skip, desc_skip) = export_presented_dmabuf_since(&signal, 5, 0).expect("skip");
        assert!(dup_skip.is_none());
        assert_eq!(desc_skip.get(52..56), Some(0u32.to_le_bytes().as_slice()));

        let (dup_hit, desc_hit) = export_presented_dmabuf_since(&signal, 4, 0).expect("hit");
        assert!(dup_hit.is_some());
        assert_eq!(desc_hit.get(52..56), Some(1u32.to_le_bytes().as_slice()));

        let wake_sig = Arc::clone(&signal);
        let prod_fd = Arc::clone(&export_fd);
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            let mut state = wake_sig.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.latest = Some(make_frame(6, &prod_fd));
            wake_sig.1.notify_all();
        });
        // One call waits 200 ms at most. A busy machine may start the producer later than that.
        let (dup_wake, desc_wake) = (0..50)
            .map(|_| export_presented_dmabuf_since(&signal, 5, 200).expect("wake"))
            .find(|(fd, _)| fd.is_some())
            .expect("published frame");
        producer.join().expect("join");
        assert!(dup_wake.is_some());
        assert_eq!(desc_wake.get(..8), Some(6u64.to_le_bytes().as_slice()));
    }

    fn create_test_tex(host: &mut crate::backend::VulkanHost) -> Texture {
        let mut desc = TextureDescriptor::new(TextureType::Type2D, PixelFormat::BGRA8Unorm, 4, 4);
        desc.storage_mode = StorageMode::Shared;
        desc.usage = TextureUsage::RENDER_TARGET;
        let tex = host.test_new_texture(&desc).expect("src_tex");
        let pixels = [0xAAu8; 64];
        tex.replace_region(
            metal2vulkan_runtime::Region {
                origin: [0, 0, 0],
                size: [4, 4, 1],
            },
            0,
            0,
            metal2vulkan_runtime::HostBytes::from(pixels.as_slice()),
            16,
            64,
        )
        .expect("replace_region");
        tex
    }

    fn create_overlay_tex(host: &mut crate::backend::VulkanHost) -> Texture {
        let overlay = create_test_tex(host);
        overlay
            .replace_region(
                metal2vulkan_runtime::Region {
                    origin: [0, 0, 0],
                    size: [4, 4, 1],
                },
                0,
                0,
                metal2vulkan_runtime::HostBytes::from([0xbb; 64].as_slice()),
                16,
                64,
            )
            .unwrap();
        overlay
    }

    fn frame(seq: u64) -> PresentIosurfaceReq {
        PresentIosurfaceReq {
            seq,
            flags: 0,
            pixel_format: XSIM_FRAME_BGRA,
            width: 4,
            height: 4,
            stride: 16,
            rect0: [0, 0, 4, 4],
            display_id: 0,
        }
    }

    // The wire timeout bounds a single poll, not the GPU's completion latency.
    fn wait_for_publication(signal: &DmaBufSignal, seq: u64) -> [u8; DMABUF_DESC_LEN] {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (_, desc) = export_presented_dmabuf_since(signal, seq - 1, 200).unwrap();
            let observed = u64::from_le_bytes(desc[..8].try_into().unwrap());
            if observed >= seq {
                return desc;
            }
            assert!(
                Instant::now() < deadline,
                "frame {seq} missing after {observed}"
            );
        }
    }

    fn wait_for_slots(p: &DisplayPresenter) {
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(p.readback_slots.len(), READBACK_SLOT_COUNT);
        while p
            .readback_slots
            .iter()
            .any(|s| s.busy.load(Ordering::Acquire))
        {
            assert!(Instant::now() < deadline, "readback slot was not released");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn verify_pixels(path: &Path, seq: u64, first: u8) {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[24..32], &seq.to_le_bytes());
        let idx = usize::try_from(seq).unwrap() % XSIM_FRAME_SHM_SLOTS;
        let offset = XSIM_FRAME_SHM_HEADER_SIZE + idx * XSIM_FRAME_SHM_SLOT_ALIGN;
        assert_eq!(&bytes[offset..offset + 4], &[first; 4]);
        assert_eq!(&bytes[offset + 4..offset + 64], &[0xaa; 60]);
    }

    fn check_submit_failure(
        p: &mut DisplayPresenter,
        src: &Texture,
        overlay: &Texture,
        fault: PresentFault,
        seq: u64,
    ) {
        let path = p.shm_path.clone().unwrap();
        let active = p.active_canvas;
        let id = p.active_canvas_ref().unwrap().canvas_id;
        let original = Arc::clone(&p.readback_slots[0]);
        p.fault = Some(fault);
        let mut req = frame(seq);
        if fault == PresentFault::Grow {
            req.stride *= 2;
        }
        for _ in 0..3 {
            let err = p.present_iosurface(src, &req).unwrap_err();
            assert!(err.contains("injected"), "{err}");
            assert!(p.shm_dirty_full.load(Ordering::Acquire));
            assert_eq!(active, p.active_canvas);
            assert_eq!(id, p.active_canvas_ref().unwrap().canvas_id);
            assert!(Arc::ptr_eq(&original, &p.readback_slots[0]));
            wait_for_slots(p);
        }
        p.fault = None;
        assert!(p.present_iosurface(src, &frame(seq)).unwrap().shm_queued);
        assert_ne!(active, p.active_canvas);
        wait_for_slots(p);
        verify_pixels(&path, seq, 0xaa);
        let partial = PresentIosurfaceReq {
            rect0: [0, 0, 1, 1],
            ..frame(seq + 1)
        };
        let stats = p.present_iosurface(overlay, &partial).unwrap();
        assert!(stats.shm_queued);
        assert_eq!(stats.rect_bytes, 4);
        wait_for_slots(p);
        verify_pixels(&path, seq + 1, 0xbb);
    }

    // GitHub's runners and other computers without `/dev/udmabuf` draw this way.
    #[test]
    fn draws_full_and_partial_frames_without_dma_buf_export() {
        let _guard = crate::backend::LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut host = crate::backend::VulkanHost::open(
            None,
            crate::config::BackendPreference::Lavapipe,
            4,
            None,
            None,
        )
        .unwrap();
        let src = create_test_tex(&mut host);
        let overlay = create_overlay_tex(&mut host);
        let dir = TestDir::new();
        let path = dir.0.join("frames.shm");
        let mut p =
            DisplayPresenter::new(host.test_device().clone(), Some(path.clone()), None).unwrap();
        p.fault = Some(PresentFault::Export);
        assert!(p.present_iosurface(&src, &frame(1)).unwrap().shm_queued);
        assert!(p.active_canvas_ref().unwrap().export_fd.is_none());
        wait_for_slots(&p);
        verify_pixels(&path, 1, 0xaa);
        let partial = PresentIosurfaceReq {
            rect0: [0, 0, 1, 1],
            ..frame(2)
        };
        assert!(p.present_iosurface(&overlay, &partial).unwrap().shm_queued);
        wait_for_slots(&p);
        verify_pixels(&path, 2, 0xbb);
        p.shutdown();
        drop((p, src, overlay));
        assert!(host.shutdown());
    }

    #[test]
    fn saturated_publisher_drains_final_partial_on_shutdown() {
        let _guard = crate::backend::LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut host = crate::backend::VulkanHost::open(
            None,
            crate::config::BackendPreference::Lavapipe,
            4,
            None,
            None,
        )
        .unwrap();
        let src = create_test_tex(&mut host);
        let overlay = create_overlay_tex(&mut host);
        let dir = TestDir::new();
        let path = dir.0.join("frames.shm");
        let device = host.test_device().clone();
        let primary = DisplayPresenter::new(device.clone(), Some(path.clone()), None).unwrap();
        let primary = Arc::new(Mutex::new(primary));
        let routes = DisplayRouter::new(device, Some(path.clone()), None, Arc::clone(&primary));
        let secondary = routes.presenter_for(5, 1).unwrap();
        let mut p = secondary.lock().unwrap();
        // Block dequeue until the producer has exhausted every readback slot.
        p.publisher_sync.as_ref().unwrap().0.lock().unwrap().paused = true;
        let last = u64::try_from(READBACK_SLOT_COUNT).unwrap() + 1;
        for seq in 1..last {
            let mut req = frame(seq);
            req.display_id = 1;
            if seq == 1 {
                req.width = 2;
                req.height = 2;
                req.stride = 8;
                req.rect0 = [0, 0, 2, 2];
            }
            assert!(p.present_iosurface(&src, &req).unwrap().shm_queued);
        }
        primary
            .lock()
            .unwrap()
            .present_iosurface(&src, &frame(1))
            .unwrap();
        wait_for_slots(&primary.lock().unwrap());
        verify_pixels(&path, 1, 0xaa);
        let partial = PresentIosurfaceReq {
            rect0: [0, 0, 1, 1],
            display_id: 1,
            ..frame(last)
        };
        let stats = p.present_iosurface(&overlay, &partial).unwrap();
        drop(p);
        routes.unregister_scope_target(5);
        verify_pixels(&dir.0.join("frames.scope-5.1.shm"), last, 0xbb);
        assert!(stats.shm_queued);
        routes.shutdown_all();
        drop((primary, secondary, routes, src, overlay));
        assert!(host.shutdown());
    }

    #[test]
    fn repeated_failures_preserve_slots_and_restore_full_then_partial_pixels() {
        let _guard = crate::backend::LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut host = crate::backend::VulkanHost::open(
            None,
            crate::config::BackendPreference::Lavapipe,
            4,
            None,
            None,
        )
        .unwrap();
        let src = create_test_tex(&mut host);
        let overlay = create_overlay_tex(&mut host);
        let dir = TestDir::new();
        let path = dir.0.join("frames.shm");
        let mut p =
            DisplayPresenter::new(host.test_device().clone(), Some(path.clone()), None).unwrap();
        assert!(p.present_iosurface(&src, &frame(1)).unwrap().shm_queued);
        wait_for_slots(&p);
        let held: Vec<_> = (0..READBACK_SLOT_COUNT)
            .map(|_| p.try_claim_shm_slot(64).unwrap().unwrap())
            .collect();
        let err = p.present_iosurface(&src, &frame(2)).unwrap_err();
        assert!(err.contains("readback slot timeout"), "{err}");
        assert_eq!(p.last_submitted, Some(1));
        verify_pixels(&path, 1, 0xaa);
        drop(held);
        check_submit_failure(&mut p, &src, &overlay, PresentFault::Grow, 2);
        check_submit_failure(&mut p, &src, &overlay, PresentFault::Encode, 4);
        check_submit_failure(&mut p, &src, &overlay, PresentFault::Commit, 6);

        // Force the real publisher's open to fail three times, then recover
        // with a partial request that must read the full persistent canvas.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        for seq in 8..=10 {
            assert!(p.present_iosurface(&src, &frame(seq)).unwrap().shm_queued);
            wait_for_slots(&p);
            assert!(p.shm_dirty_full.load(Ordering::Acquire));
        }
        std::fs::remove_dir(&path).unwrap();
        let partial = |seq| PresentIosurfaceReq {
            rect0: [0, 0, 1, 1],
            ..frame(seq)
        };
        let stats = p.present_iosurface(&overlay, &partial(11)).unwrap();
        assert_eq!(stats.rect_bytes, 64);
        wait_for_slots(&p);
        verify_pixels(&path, 11, 0xbb);
        let stats = p.present_iosurface(&src, &partial(12)).unwrap();
        assert_eq!(stats.rect_bytes, 4);
        wait_for_slots(&p);
        verify_pixels(&path, 12, 0xaa);
        p.shutdown();
        drop((p, src, overlay));
        assert!(host.shutdown());
    }

    #[test]
    fn simultaneous_route_initializers_share_a_live_signal() {
        let _guard = crate::backend::LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut host = crate::backend::VulkanHost::open(
            None,
            crate::config::BackendPreference::Lavapipe,
            4,
            None,
            None,
        )
        .unwrap();
        let device = host.test_device().clone();
        let primary = DisplayPresenter::new(device.clone(), None, None).unwrap();
        let routes = DisplayRouter::new(device, None, None, Arc::new(Mutex::new(primary)));
        let signal = routes.signal_for(5, 1);
        let start = std::sync::Barrier::new(2);
        let init = || {
            start.wait();
            routes.presenter_for(5, 1).unwrap()
        };
        let (a, b) = thread::scope(|scope| {
            let first = scope.spawn(init);
            let second = init();
            (first.join().unwrap(), second)
        });
        assert!(Arc::ptr_eq(&a, &b));
        let src = create_test_tex(&mut host);
        a.lock()
            .unwrap()
            .present_iosurface(&src, &frame(1))
            .unwrap();
        let desc = wait_for_publication(&signal, 1);
        assert_eq!(&desc[..8], &1_u64.to_le_bytes());
        routes.unregister_scope_target(5);
        assert!(export_presented_dmabuf_since(&signal, 0, 0).is_err());
        let next = routes.signal_for(5, 1);
        assert!(!Arc::ptr_eq(&signal, &next));
        assert!(!next.0.lock().unwrap().shutdown);
        routes.shutdown_all();
        drop((a, b, routes, signal, next, src));
        assert!(host.shutdown());
    }

    #[test]
    fn double_buffered_canvas_flips_on_full_and_keeps_slot_on_partial() {
        let _guard = crate::backend::LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut host = crate::backend::VulkanHost::open(
            None,
            crate::config::BackendPreference::Lavapipe,
            4,
            None,
            None,
        )
        .expect("VulkanHost::open");
        let src_tex = create_test_tex(&mut host);
        let mut presenter =
            DisplayPresenter::new(host.test_device().clone(), None, None).expect("presenter");
        let mk_req = |seq: u64, rect0: [u32; 4]| PresentIosurfaceReq {
            seq,
            flags: 0,
            pixel_format: XSIM_FRAME_BGRA,
            width: 4,
            height: 4,
            stride: 16,
            rect0,
            display_id: 0,
        };
        assert!(
            presenter
                .present_iosurface(&src_tex, &mk_req(1, [0, 0, 2, 2]))
                .is_err()
        );
        let assert_step = |p: &mut DisplayPresenter, seq, rect0, want_full, want_slot| {
            let stats = p
                .present_iosurface(&src_tex, &mk_req(seq, rect0))
                .expect("present");
            assert_eq!(stats.is_full, want_full);
            assert_eq!(p.active_canvas, want_slot);
            let dmabuf = wait_for_publication(&p.dmabuf_signal(), seq);
            let id = p.active_canvas_ref().unwrap().canvas_id;
            assert_ne!(id, 0);
            assert_eq!(dmabuf.get(56..64), Some(id.to_le_bytes().as_slice()));
            assert_eq!(dmabuf.get(..8), Some(seq.to_le_bytes().as_slice()));
        };
        assert_step(&mut presenter, 1, [0, 0, 4, 4], true, 0);
        assert!(presenter.canvases[1].is_none());
        assert_step(&mut presenter, 2, [0, 0, 4, 4], true, 1);
        assert!(presenter.canvases[0].as_ref().is_some_and(|c| c.seeded));
        assert!(presenter.canvases[1].as_ref().is_some_and(|c| c.seeded));
        assert_step(&mut presenter, 3, [0, 0, 2, 2], false, 1);
        assert_step(&mut presenter, 4, [0, 0, 4, 4], true, 0);

        presenter.shutdown();
        drop((presenter, src_tex));
        assert!(host.shutdown());
    }

    #[test]
    fn dmabuf_publication_follows_gpu_completion_with_and_without_shm() {
        let _guard = crate::backend::LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut host = crate::backend::VulkanHost::open(
            None,
            crate::config::BackendPreference::Lavapipe,
            4,
            None,
            None,
        )
        .unwrap();
        let src = create_test_tex(&mut host);
        let dir = TestDir::new();
        let path = dir.0.join("frames.shm");
        for shm in [None, Some(path.clone())] {
            let mut presenter =
                DisplayPresenter::new(host.test_device().clone(), shm, None).unwrap();
            let req = PresentIosurfaceReq {
                seq: 7,
                flags: 0,
                pixel_format: XSIM_FRAME_BGRA,
                width: 4,
                height: 4,
                stride: 16,
                rect0: [0, 0, 4, 4],
                display_id: 0,
            };
            // An enqueued, uncommitted predecessor holds both copies off the GPU.
            let gate = presenter.queue.command_buffer().unwrap();
            gate.enqueue().unwrap();
            let first = presenter.present_iosurface(&src, &req).unwrap();
            assert_eq!(first.shm_queued, presenter.shm_path.is_some());
            let first_id = presenter.active_canvas_ref().unwrap().canvas_id;
            let next = PresentIosurfaceReq { seq: 8, ..req };
            presenter.present_iosurface(&src, &next).unwrap();
            let next_id = presenter.active_canvas_ref().unwrap().canvas_id;
            let (_, before) = presenter.export_presented_dmabuf().unwrap();
            gate.commit().unwrap();
            assert_eq!(before, [0; DMABUF_DESC_LEN]);
            assert!(next_id > first_id && first_id > 0);
            let after = wait_for_publication(&presenter.dmabuf_signal(), 8);
            assert_eq!(&after[..8], &8_u64.to_le_bytes());
            assert_eq!(&after[56..], &next_id.to_le_bytes());
            assert!(presenter.present_iosurface(&src, &req).is_err());
            assert!(presenter.present_iosurface(&src, &next).is_err());
            let stale = PresentedDmaBuf::snapshot(presenter.active_canvas_ref().unwrap(), &req);
            publish_latest_dmabuf(&presenter.dmabuf_signal(), stale);
            assert_eq!(presenter.export_presented_dmabuf().unwrap().1, after);
            presenter.shutdown();
        }
        assert!(path.exists());
        drop(src);
        assert!(host.shutdown());
    }

    fn shm_job(
        slot: &Arc<ReadbackSlot>,
        queue: &CommandQueue,
        seq: u64,
        is_full: bool,
        rect0: [u32; 4],
    ) -> PublishJob {
        let rect_bpr = rect0[2] * 4;
        PublishJob {
            cb: queue.command_buffer().expect("cb"),
            slot: SlotBusyGuard(Arc::clone(slot)),
            seq,
            width: 16,
            height: 16,
            stride: 64,
            pixel_format: XSIM_FRAME_BGRA,
            flags: 0,
            display_id: 0,
            rect0,
            is_full,
            rect_bpr,
            rect_bytes: (rect_bpr * rect0[3]) as usize,
        }
    }

    fn verify_shm_step(
        state: &mut PublisherState,
        slot: &Arc<ReadbackSlot>,
        queue: &CommandQueue,
        ref_fb: &mut [u8],
        frame_size: usize,
        step: (u64, bool, [u32; 4], u8),
    ) -> usize {
        let (seq, is_full, rect0, fill) = step;
        let job = shm_job(slot, queue, seq, is_full, rect0);
        let staging = vec![fill; job.rect_bytes];
        for r in 0..rect0[3] as usize {
            let dst_start =
                ((rect0[1] as usize + r) * job.stride as usize) + (rect0[0] as usize * 4);
            ref_fb[dst_start..dst_start + job.rect_bpr as usize].fill(fill);
        }
        let (slot_idx, copied) =
            publish_job_bytes(state, &job, staging.as_ptr(), frame_size).expect("publish");
        let ring = state.ring.as_ref().expect("ring");
        assert_eq!(ring.sequence().load(Ordering::Acquire), seq);
        assert_eq!(ring.last_published_seq, seq);
        let slot_off = XSIM_FRAME_SHM_HEADER_SIZE + slot_idx * ring.slot_capacity;
        // SAFETY: `ring.ptr.add(slot_off)` maps a readable `frame_size`-byte slot in SHM.
        let got =
            unsafe { std::slice::from_raw_parts(ring_offset_ptr(ring.ptr, slot_off), frame_size) };
        assert_eq!(got, ref_fb, "mismatch at seq={seq}");
        copied
    }

    const TEST_FRAME_SIZE: usize = 16 * 4 * 16;

    fn with_shm_publisher(
        test: impl FnOnce(&mut PublisherState, &Arc<ReadbackSlot>, &CommandQueue),
    ) {
        let dir = TestDir::new();
        let mut state = PublisherState {
            shm_path: dir.0.join("frames.shm"),
            display_socket: None,
            ring: None,
            display_stream: None,
            last_slot: None,
            last_dims: (0, 0, 0),
            slot_needs_full: [true; XSIM_FRAME_SHM_SLOTS],
            slot_dirty: [None; XSIM_FRAME_SHM_SLOTS],
        };
        ensure_publisher_ring(&mut state, TEST_FRAME_SIZE).expect("ring");

        let host_guard = crate::backend::LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = crate::backend::VulkanHost::open(
            None,
            crate::config::BackendPreference::Lavapipe,
            4,
            None,
            None,
        )
        .expect("VulkanHost::open");
        let slot = alloc_readback_slot(host.test_device(), 4096, 4096).expect("slot");
        let queue = host.test_device().new_command_queue(4).expect("queue");
        test(&mut state, &slot, &queue);
        drop((queue, slot, state));
        assert!(host.shutdown());
        drop(host_guard);
    }

    #[test]
    fn unseeded_partial_after_sequence_gap_preserves_published_header() {
        with_shm_publisher(|state, slot, queue| {
            let pixels = [0x11; TEST_FRAME_SIZE];
            let full = shm_job(slot, queue, 1, true, [0, 0, 16, 16]);
            assert!(publish_job_bytes(state, &full, pixels.as_ptr(), pixels.len()).is_some());
            drop(full);

            // A failed publication invalidates the seed while a partial is queued.
            state.last_slot = None;
            let partial = shm_job(slot, queue, 3, false, [1, 1, 2, 2]);
            assert_eq!(
                publish_job_bytes(state, &partial, pixels.as_ptr(), pixels.len()),
                None
            );
            let ring = state.ring.as_ref().expect("ring");
            assert_eq!(ring.sequence().load(Ordering::Acquire), 1);
            assert_eq!(ring.last_published_seq, 1);
        });
    }

    #[test]
    fn partial_slot_damage_union_matches_full_framebuffer() {
        with_shm_publisher(|state, slot, queue| {
            let frame_size = TEST_FRAME_SIZE;
            let mut ref_fb = vec![0u8; frame_size];
            let steps: &[(u64, bool, [u32; 4], u8)] = &[
                (1, true, [0, 0, 16, 16], 0x11),
                (2, false, [1, 1, 3, 2], 0x22),
                (3, false, [10, 10, 4, 3], 0x33),
                (4, false, [2, 2, 3, 2], 0x44),
                (5, true, [0, 0, 16, 16], 0x55),
                (6, false, [0, 12, 5, 4], 0x66),
                (8, true, [0, 0, 16, 16], 0x88),
            ];
            let bytes_copied: Vec<usize> = steps
                .iter()
                .map(|&s| verify_shm_step(state, slot, queue, &mut ref_fb, frame_size, s))
                .collect();
            // Step 4 (`seq=4`, partial) reuses slot 1 which already had Frame 1 full seeded and only
            // copies the union of dirty rectangles from frames 2 & 3, well below `frame_size`.
            assert!(bytes_copied[3] < frame_size);
        });
    }
}
