//! Pure `ash` Vulkan swapchain presenter and host-visible staging uploader.

use std::ffi::{CStr, c_char};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Instant;

use ash::khr::{external_memory_fd, surface, swapchain};
use ash::{Device, Entry, Instance, vk};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use serde::{Deserialize, Serialize};
use winit::window::Window;

use crate::ShmFrameMeta;
use crate::config::{SwapchainPresentMode, ViewerBackend, ViewportRect};
use crate::dmabuf::{DmaBufFrameDesc, DmaBufHandle};
use crate::rotate::Rotation;
use crate::shm::PixelFormat;
use crate::toolbar::ToolbarStrip;
use crate::vulkan_rotate::VulkanRotatePass;

const MAX_IN_FLIGHT: usize = 2;
const BENCH_FRAME_W: u32 = 1170;
const BENCH_FRAME_H: u32 = 2532;
const BENCH_FRAME_BPR: u32 = 4864;
const BENCH_PIXEL_BGRA: [u8; 4] = [0x44, 0x88, 0xCC, 0xFF];
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = u64::MAX;

/// Selected Vulkan physical adapter metadata recorded in run/benchmark telemetry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VulkanAdapterSummary {
    pub name: String,
    pub device_type: String,
    pub vendor_id: u32,
    pub device_id: u32,
}

/// Performance and pixel-readback verification metrics from `--headless-bench`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeadlessBenchReport {
    pub adapter: VulkanAdapterSummary,
    pub backend: ViewerBackend,
    pub frames: u32,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    pub total_ms: f64,
    pub fps: f64,
    pub avg_upload_blit_ms: f64,
    pub frame1_pixel_bgra: [u8; 4],
    pub readback_verified: bool,
}

#[derive(Debug)]
struct SelectedDevice {
    physical: vk::PhysicalDevice,
    queue_family: u32,
    summary: VulkanAdapterSummary,
}

#[derive(Debug)]
struct StagingBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    capacity: usize,
    mapped: NonNull<u8>,
}

struct StagingImage {
    image: vk::Image,
    memory: vk::DeviceMemory,
    width: u32,
    height: u32,
    format: vk::Format,
    layout: vk::ImageLayout,
}

struct OffscreenTarget {
    image: vk::Image,
    memory: vk::DeviceMemory,
}

struct SwapchainBundle {
    handle: vk::SwapchainKHR,
    format: vk::Format,
    extent: vk::Extent2D,
    present_mode: vk::PresentModeKHR,
    images: Vec<vk::Image>,
    render_finished: Vec<vk::Semaphore>,
}

struct SyncAndPool {
    pool: vk::CommandPool,
    cmds: [vk::CommandBuffer; MAX_IN_FLIGHT],
    sems: [vk::Semaphore; MAX_IN_FLIGHT],
    fences: [vk::Fence; MAX_IN_FLIGHT],
}

#[derive(Debug, Clone, Copy, Default)]
struct DeviceExtCaps {
    external_memory_fd: bool,
    external_memory_dma_buf: bool,
    image_drm_format_modifier: bool,
    foreign_transfer_family: Option<u32>,
}

impl DeviceExtCaps {
    const fn can_import_copy_buffer(self) -> bool {
        self.external_memory_fd && self.external_memory_dma_buf
    }

    const fn can_import_in_place_image(self) -> bool {
        self.can_import_copy_buffer() && self.image_drm_format_modifier
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DmaBufCacheKey {
    stream_id: u64,
    canvas_id: u64,
    dev: u64,
    ino: u64,
    width: u32,
    height: u32,
    stride: u32,
    pixel_format: u32,
    offset: u64,
    size: u64,
    drm_modifier: u64,
}

#[forbid(unsafe_code)]
impl DmaBufCacheKey {
    const fn compatible(self, other: Self) -> bool {
        self.stream_id == other.stream_id
            && self.width == other.width
            && self.height == other.height
            && self.stride == other.stride
            && self.pixel_format == other.pixel_format
            && self.drm_modifier == other.drm_modifier
    }

    const fn from_handle(handle: &DmaBufHandle) -> Self {
        Self {
            stream_id: handle.stream_id,
            canvas_id: handle.desc.canvas_id,
            dev: handle.dev,
            ino: handle.ino,
            width: handle.desc.width,
            height: handle.desc.height,
            stride: handle.desc.stride,
            pixel_format: handle.desc.pixel_format,
            offset: handle.desc.offset,
            size: handle.desc.size,
            drm_modifier: handle.desc.drm_modifier,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ImportedDmaBufResource {
    Image {
        image: vk::Image,
        memory: vk::DeviceMemory,
    },
    Buffer {
        buffer: vk::Buffer,
        memory: vk::DeviceMemory,
    },
}

struct ImportedDmaBuf {
    key: DmaBufCacheKey,
    resource: ImportedDmaBufResource,
    initialized: bool,
    graphics_family: Option<u32>,
}

#[forbid(unsafe_code)]
impl ImportedDmaBuf {
    fn families(&self, acquire: bool) -> (u32, u32) {
        match (self.graphics_family, acquire) {
            (Some(local), true) => (vk::QUEUE_FAMILY_FOREIGN_EXT, local),
            (Some(local), false) => (local, vk::QUEUE_FAMILY_FOREIGN_EXT),
            (None, _) => (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED),
        }
    }

    fn old_layout(&self, acquire: bool) -> vk::ImageLayout {
        if acquire && !self.initialized {
            vk::ImageLayout::UNDEFINED
        } else {
            vk::ImageLayout::GENERAL
        }
    }

    // Keep exported images in GENERAL for the transfer and hand them back
    // in the same layout expected by the producer on its next write.
    fn barrier(&self, device: &Device, cmd: vk::CommandBuffer, acquire: bool) {
        use vk::{AccessFlags as Access, PipelineStageFlags as Stage};
        let (src, dst) = self.families(acquire);
        let (from, to, src_access, dst_access) = if acquire {
            (
                Stage::TOP_OF_PIPE,
                Stage::TRANSFER,
                Access::empty(),
                Access::TRANSFER_READ,
            )
        } else {
            (
                Stage::TRANSFER,
                Stage::BOTTOM_OF_PIPE,
                Access::TRANSFER_READ,
                Access::empty(),
            )
        };
        match self.resource {
            ImportedDmaBufResource::Image { image, .. } => {
                let range = vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1);
                let barrier = vk::ImageMemoryBarrier::default()
                    .src_queue_family_index(src)
                    .dst_queue_family_index(dst)
                    .src_access_mask(src_access)
                    .dst_access_mask(dst_access)
                    .old_layout(self.old_layout(acquire))
                    .new_layout(vk::ImageLayout::GENERAL)
                    .image(image)
                    .subresource_range(range);
                record_barriers(device, cmd, from, to, &[], &[barrier]);
            }
            ImportedDmaBufResource::Buffer { buffer, .. } => {
                let barrier = vk::BufferMemoryBarrier::default()
                    .src_queue_family_index(src)
                    .dst_queue_family_index(dst)
                    .src_access_mask(src_access)
                    .dst_access_mask(dst_access)
                    .buffer(buffer)
                    .size(vk::WHOLE_SIZE);
                record_barriers(device, cmd, from, to, &[barrier], &[]);
            }
        }
    }
}

/// Always compact, most recently used first. Both slots share one stream and geometry.
#[derive(Default)]
struct DmaBufCache {
    recent: Option<ImportedDmaBuf>,
    older: Option<ImportedDmaBuf>,
}

#[forbid(unsafe_code)]
impl DmaBufCache {
    fn promote(&mut self, key: DmaBufCacheKey) -> bool {
        if self.older.as_ref().is_some_and(|entry| entry.key == key) {
            std::mem::swap(&mut self.recent, &mut self.older);
        }
        self.recent.as_ref().is_some_and(|entry| entry.key == key)
    }

    fn ensure(
        &mut self,
        device: &Device,
        key: DmaBufCacheKey,
        graphics_family: Option<u32>,
        import: impl FnOnce() -> Result<ImportedDmaBufResource, String>,
    ) -> Result<(), String> {
        if self.promote(key) {
            return Ok(());
        }
        // Either in-flight submission can reference either slot. Wait once before
        // destroying anything, leaving the cache intact if the wait fails.
        if self
            .recent
            .as_ref()
            .is_some_and(|entry| !entry.key.compatible(key))
        {
            self.clear(device)?;
        } else if self.older.is_some() {
            device_wait_idle(device)?;
            if let Some(old) = self.older.take() {
                destroy_imported_dmabuf(device, &old);
            }
        }
        let resource = import()?;
        self.older = self.recent.replace(ImportedDmaBuf {
            key,
            resource,
            initialized: false,
            graphics_family,
        });
        Ok(())
    }

    fn clear(&mut self, device: &Device) -> Result<(), String> {
        if self.recent.is_some() {
            device_wait_idle(device)?;
            self.destroy_idle(device);
        }
        Ok(())
    }

    fn destroy_idle(&mut self, device: &Device) {
        for entry in [self.recent.take(), self.older.take()]
            .into_iter()
            .flatten()
        {
            destroy_imported_dmabuf(device, &entry);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CopyFrameSpec {
    width: u32,
    height: u32,
    bytes_per_row: u32,
    buffer_offset: u64,
}

impl CopyFrameSpec {
    const fn from_shm(meta: ShmFrameMeta) -> Self {
        Self {
            width: meta.width,
            height: meta.height,
            bytes_per_row: meta.bytes_per_row,
            buffer_offset: 0,
        }
    }

    const fn from_dmabuf(desc: DmaBufFrameDesc) -> Self {
        Self {
            width: desc.width,
            height: desc.height,
            bytes_per_row: desc.stride,
            buffer_offset: desc.offset,
        }
    }
}

/// Live Vulkan surface/swapchain presenter bound to a `winit` desktop window.
pub struct VulkanWindowPresenter {
    adapter: VulkanAdapterSummary,
    effective_present_mode: SwapchainPresentMode,
    instance: Instance,
    surface_fn: surface::Instance,
    surface: vk::SurfaceKHR,
    physical: vk::PhysicalDevice,
    device: Device,
    swapchain_fn: swapchain::Device,
    ext_fd: Option<external_memory_fd::Device>,
    ext_caps: DeviceExtCaps,
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    cmd_buffers: [vk::CommandBuffer; MAX_IN_FLIGHT],
    image_available: [vk::Semaphore; MAX_IN_FLIGHT],
    in_flight: [vk::Fence; MAX_IN_FLIGHT],
    swapchain: Option<SwapchainBundle>,
    staging_bufs: [Option<StagingBuffer>; MAX_IN_FLIGHT],
    staging_img: Option<StagingImage>,
    toolbar_buf: Option<StagingBuffer>,
    toolbar_img: Option<StagingImage>,
    toolbar_uploaded_gen: Option<u64>,
    imports: DmaBufCache,
    rotate_pass: VulkanRotatePass,
    frame_slot: usize,
    _window: Arc<Window>,
    #[expect(
        dead_code,
        reason = "keeps libvulkan.so.1 loaded until Instance, Device, and Surface finish dropping"
    )]
    entry: Entry,
}

/// Optional orientation and toolbar overlay settings for swapchain presentation.
#[derive(Debug, Clone, Copy, Default)]
pub struct PresentOptions<'a> {
    pub rotation: Rotation,
    pub top_inset_px: u32,
    pub toolbar: Option<&'a ToolbarStrip>,
    pub toolbar_gen: u64,
}

impl std::fmt::Debug for VulkanWindowPresenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VulkanWindowPresenter")
            .field("adapter", &self.adapter)
            .field("effective_present_mode", &self.effective_present_mode)
            .finish_non_exhaustive()
    }
}

impl Drop for VulkanWindowPresenter {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl VulkanWindowPresenter {
    /// Initialize Vulkan instance, surface, logical device, and swapchain for `window`.
    ///
    /// # Errors
    /// Returns an error string when Vulkan loading, surface creation, or adapter selection fails.
    pub fn new(
        window: Arc<Window>,
        backend: ViewerBackend,
        present_mode: SwapchainPresentMode,
        initial_width: u32,
        initial_height: u32,
    ) -> Result<Self, String> {
        let display_handle = window
            .display_handle()
            .map_err(|e| format!("display_handle failed: {e}"))?
            .as_raw();
        let window_handle = window
            .window_handle()
            .map_err(|e| format!("window_handle failed: {e}"))?
            .as_raw();
        let required_exts = ash_window::enumerate_required_extensions(display_handle)
            .map_err(|e| format!("enumerate_required_extensions failed: {e}"))?;

        let entry = load_entry()?;
        let instance = create_instance(&entry, required_exts)?;
        let surface_fn = surface::Instance::new(&entry, &instance);
        let surface_khr = create_window_surface(
            &entry,
            &instance,
            &surface_fn,
            display_handle,
            window_handle,
        )?;
        Self::finish_init(
            window,
            entry,
            instance,
            surface_fn,
            surface_khr,
            backend,
            present_mode,
            initial_width,
            initial_height,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "linear Vulkan setup state handoff"
    )]
    fn finish_init(
        window: Arc<Window>,
        entry: Entry,
        instance: Instance,
        surface_fn: surface::Instance,
        surface_khr: vk::SurfaceKHR,
        backend: ViewerBackend,
        present_mode: SwapchainPresentMode,
        initial_width: u32,
        initial_height: u32,
    ) -> Result<Self, String> {
        let selected =
            match select_physical_device(&instance, Some((&surface_fn, surface_khr)), backend) {
                Ok(sel) => sel,
                Err(err) => {
                    destroy_surface_and_instance(&surface_fn, surface_khr, &instance);
                    return Err(err);
                }
            };
        let (device, queue, ext_fd, ext_caps) = match create_device_and_queue(
            &instance,
            selected.physical,
            selected.queue_family,
            true,
        ) {
            Ok(dq) => dq,
            Err(err) => {
                destroy_surface_and_instance(&surface_fn, surface_khr, &instance);
                return Err(err);
            }
        };
        let swapchain_fn = swapchain::Device::new(&instance, &device);
        let sync = match create_sync_and_pool(&device, selected.queue_family) {
            Ok(sync) => sync,
            Err(err) => {
                destroy_device(&device);
                destroy_surface_and_instance(&surface_fn, surface_khr, &instance);
                return Err(err);
            }
        };
        let rotate_pass = match VulkanRotatePass::new(&device, vk::Format::B8G8R8A8_UNORM) {
            Ok(rp) => rp,
            Err(err) => {
                cleanup_sync_and_device(&device, &sync, &surface_fn, surface_khr, &instance);
                return Err(err);
            }
        };
        let mut presenter = Self {
            adapter: selected.summary,
            effective_present_mode: present_mode,
            instance,
            surface_fn,
            surface: surface_khr,
            physical: selected.physical,
            device,
            swapchain_fn,
            ext_fd,
            ext_caps,
            queue,
            cmd_pool: sync.pool,
            cmd_buffers: sync.cmds,
            image_available: sync.sems,
            in_flight: sync.fences,
            swapchain: None,
            staging_bufs: [None, None],
            staging_img: None,
            toolbar_buf: None,
            toolbar_img: None,
            toolbar_uploaded_gen: None,
            imports: DmaBufCache::default(),
            rotate_pass,
            frame_slot: 0,
            _window: window,
            entry,
        };
        presenter.recreate_swapchain(initial_width, initial_height, present_mode)?;
        Ok(presenter)
    }

    /// Selected Vulkan device metadata.
    #[must_use]
    pub fn adapter(&self) -> &VulkanAdapterSummary {
        &self.adapter
    }

    /// Effective swapchain present mode (`Mailbox` or fallback `Fifo`).
    #[must_use]
    pub const fn effective_present_mode(&self) -> SwapchainPresentMode {
        self.effective_present_mode
    }

    /// Whether the active Vulkan device supports zero-copy `dma-buf` import.
    #[must_use]
    pub const fn supports_dmabuf_import(&self) -> bool {
        self.ext_fd.is_some() && self.ext_caps.external_memory_dma_buf
    }

    /// Rebuild swapchain images after surface resize or out-of-date acquisition.
    ///
    /// # Errors
    /// Returns an error string when surface capability query or swapchain creation fails.
    pub fn recreate_swapchain(
        &mut self,
        width: u32,
        height: u32,
        requested: SwapchainPresentMode,
    ) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        device_wait_idle(&self.device)?;
        self.rotate_pass.invalidate_targets(&self.device);
        if let Some(old) = self.swapchain.take() {
            destroy_swapchain(&self.device, &self.swapchain_fn, &old);
        }
        let bundle = create_swapchain_bundle(
            &self.surface_fn,
            &self.swapchain_fn,
            &self.device,
            self.physical,
            self.surface,
            width,
            height,
            requested,
        )?;
        self.effective_present_mode = if bundle.present_mode == vk::PresentModeKHR::MAILBOX {
            SwapchainPresentMode::Mailbox
        } else {
            SwapchainPresentMode::Fifo
        };
        self.swapchain = Some(bundle);
        Ok(())
    }

    /// Upload shared-memory pixels with row stride preserved and blit into the swapchain.
    ///
    /// Returns `Ok(Some(rect))` on presentation, or `Ok(None)` if resized/minimized cleanly.
    ///
    /// # Errors
    /// Returns an error string on Vulkan submission or staging allocation failures.
    pub fn present_frame(
        &mut self,
        meta: ShmFrameMeta,
        pixels: &[u8],
        win_w: u32,
        win_h: u32,
        requested: SwapchainPresentMode,
    ) -> Result<Option<ViewportRect>, String> {
        self.present_frame_with_options(
            meta,
            pixels,
            win_w,
            win_h,
            requested,
            PresentOptions::default(),
        )
    }

    /// Upload a CPU/SHM frame, composite an optional top toolbar, and blit with rotation options.
    ///
    /// # Errors
    /// Returns an error string on Vulkan submission or staging allocation failures.
    pub fn present_frame_with_options(
        &mut self,
        meta: ShmFrameMeta,
        pixels: &[u8],
        win_w: u32,
        win_h: u32,
        requested: SwapchainPresentMode,
        opts: PresentOptions<'_>,
    ) -> Result<Option<ViewportRect>, String> {
        self.imports.clear(&self.device)?;
        if self.swapchain.is_none() {
            return Ok(None);
        }
        let slot = self.frame_slot % MAX_IN_FLIGHT;
        let fence = slice_get(&self.in_flight, slot, "in_flight")?;
        wait_for_fence(&self.device, fence)?;
        self.ensure_staging_for_slot(slot, meta, pixels)?;
        let (has_toolbar, upload_toolbar) = self.ensure_toolbar(opts.toolbar, opts.toolbar_gen)?;
        let Some(target) = self.acquire_swapchain_target(slot, fence, win_w, win_h, requested)?
        else {
            return Ok(None);
        };
        let (disp_w, disp_h) = opts.rotation.display_dims(meta.width, meta.height);
        let rect = ViewportRect::fit_aspect_below_inset(
            target.target_w,
            target.target_h,
            opts.top_inset_px,
            disp_w,
            disp_h,
        );
        self.record_shm_present_cmd(
            slot,
            &target,
            meta,
            rect,
            opts.rotation,
            has_toolbar,
            upload_toolbar,
        )?;
        self.finish_swapchain_present(
            target.bundle_handle,
            target.cmd,
            target.img_avail,
            target.render_done,
            fence,
            target.img_index,
            win_w,
            win_h,
            requested,
            target.suboptimal,
        )?;
        Ok(Some(rect))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "selects zero-copy blit vs Vulkan rotation render pass for SHM frames"
    )]
    fn record_shm_present_cmd(
        &mut self,
        slot: usize,
        target: &AcquiredTarget,
        meta: ShmFrameMeta,
        rect: ViewportRect,
        rotation: Rotation,
        has_toolbar: bool,
        upload_toolbar: bool,
    ) -> Result<(), String> {
        let tb_refs = toolbar_refs(
            has_toolbar,
            upload_toolbar,
            self.toolbar_buf.as_ref(),
            self.toolbar_img.as_mut(),
            target.target_w,
            target.target_h,
        );
        if rotation == Rotation::Portrait0 {
            let staging_buf = self.staging_bufs.get(slot).and_then(Option::as_ref);
            return record_swapchain_blit(
                &self.device,
                target.cmd,
                staging_buf,
                self.staging_img.as_mut(),
                target.target_img,
                meta,
                rect,
                false,
                tb_refs,
            );
        }
        let sbuf = self
            .staging_bufs
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or_else(|| "missing staging buffer".to_owned())?;
        let simg = self
            .staging_img
            .as_mut()
            .ok_or_else(|| "missing staging image".to_owned())?;
        let bundle = self
            .swapchain
            .as_ref()
            .ok_or_else(|| "missing swapchain during rotated present".to_owned())?;
        let src_view =
            self.rotate_pass
                .ensure_source_view(&self.device, simg.image, simg.format)?;
        let idx = usize::try_from(target.img_index).unwrap_or(0);
        let fb = self.rotate_pass.ensure_framebuffer(
            &self.device,
            bundle.format,
            bundle.extent,
            &bundle.images,
            idx,
        )?;
        begin_one_time_cmd(&self.device, target.cmd)?;
        upload_for_sampling_cmds(
            &self.device,
            target.cmd,
            sbuf.buffer,
            simg,
            CopyFrameSpec::from_shm(meta),
        );
        self.rotate_pass.record_rotated_draw(
            &self.device,
            target.cmd,
            slot,
            src_view,
            fb,
            bundle.extent,
            rect,
            rotation,
        )?;
        finish_rotated_color_att(&self.device, target.cmd, target.target_img, tb_refs);
        end_cmd(&self.device, target.cmd)
    }

    /// Zero-copy import (or GPU buffer copy) of an exported `dma-buf` frame and swapchain blit.
    ///
    /// Returns `Ok(Some(rect))` on presentation, or `Ok(None)` if resized/minimized cleanly.
    ///
    /// # Errors
    /// Returns an error string on unsupported geometry, `dma-buf` import failure, or Vulkan errors.
    pub fn present_dmabuf(
        &mut self,
        handle: DmaBufHandle,
        win_w: u32,
        win_h: u32,
        requested: SwapchainPresentMode,
    ) -> Result<Option<ViewportRect>, String> {
        self.present_dmabuf_with_options(handle, win_w, win_h, requested, PresentOptions::default())
    }

    /// Zero-copy `dma-buf` swapchain blit or GPU rotation shader pass and optional top toolbar composite.
    ///
    /// # Errors
    /// Returns an error string on unsupported geometry, `dma-buf` import failure, or Vulkan errors.
    pub fn present_dmabuf_with_options(
        &mut self,
        handle: DmaBufHandle,
        win_w: u32,
        win_h: u32,
        requested: SwapchainPresentMode,
        opts: PresentOptions<'_>,
    ) -> Result<Option<ViewportRect>, String> {
        if self.swapchain.is_none() {
            return Ok(None);
        }
        let slot = self.frame_slot % MAX_IN_FLIGHT;
        let fence = slice_get(&self.in_flight, slot, "in_flight")?;
        wait_for_fence(&self.device, fence)?;
        let needs_rotate = opts.rotation != Rotation::Portrait0;
        let (desc, has_toolbar, upload_toolbar) =
            self.prepare_dmabuf_for_present(handle, needs_rotate, opts.toolbar, opts.toolbar_gen)?;
        let Some(target) = self.acquire_swapchain_target(slot, fence, win_w, win_h, requested)?
        else {
            return Ok(None);
        };
        let (disp_w, disp_h) = opts.rotation.display_dims(desc.width, desc.height);
        let rect = ViewportRect::fit_aspect_below_inset(
            target.target_w,
            target.target_h,
            opts.top_inset_px,
            disp_w,
            disp_h,
        );
        self.record_dmabuf_present_cmd(
            slot,
            &target,
            desc,
            rect,
            opts.rotation,
            has_toolbar,
            upload_toolbar,
        )?;
        self.finish_swapchain_present(
            target.bundle_handle,
            target.cmd,
            target.img_avail,
            target.render_done,
            fence,
            target.img_index,
            win_w,
            win_h,
            requested,
            target.suboptimal,
        )?;
        if let Some(entry) = self.imports.recent.as_mut() {
            entry.initialized = true;
        }
        Ok(Some(rect))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "selects direct dma-buf blit vs Vulkan rotation render pass"
    )]
    fn record_dmabuf_present_cmd(
        &mut self,
        slot: usize,
        target: &AcquiredTarget,
        desc: DmaBufFrameDesc,
        rect: ViewportRect,
        rotation: Rotation,
        has_toolbar: bool,
        upload_toolbar: bool,
    ) -> Result<(), String> {
        let imported = self
            .imports
            .recent
            .as_ref()
            .ok_or_else(|| "imported dma-buf missing after ensure".to_owned())?;
        let tb_refs = toolbar_refs(
            has_toolbar,
            upload_toolbar,
            self.toolbar_buf.as_ref(),
            self.toolbar_img.as_mut(),
            target.target_w,
            target.target_h,
        );
        let spec = CopyFrameSpec::from_dmabuf(desc);
        if rotation == Rotation::Portrait0 {
            return record_dmabuf_swapchain_blit(
                &self.device,
                target.cmd,
                imported,
                self.staging_img.as_mut(),
                target.target_img,
                spec,
                rect,
                tb_refs,
            );
        }
        let simg = self
            .staging_img
            .as_mut()
            .ok_or_else(|| "missing staging image for rotated dma-buf".to_owned())?;
        let bundle = self
            .swapchain
            .as_ref()
            .ok_or_else(|| "missing swapchain during rotated present".to_owned())?;
        let src_view =
            self.rotate_pass
                .ensure_source_view(&self.device, simg.image, simg.format)?;
        let idx = usize::try_from(target.img_index).unwrap_or(0);
        let fb = self.rotate_pass.ensure_framebuffer(
            &self.device,
            bundle.format,
            bundle.extent,
            &bundle.images,
            idx,
        )?;
        begin_one_time_cmd(&self.device, target.cmd)?;
        stage_dmabuf_for_sampling_cmds(&self.device, target.cmd, imported, simg, spec);
        self.rotate_pass.record_rotated_draw(
            &self.device,
            target.cmd,
            slot,
            src_view,
            fb,
            bundle.extent,
            rect,
            rotation,
        )?;
        finish_rotated_color_att(&self.device, target.cmd, target.target_img, tb_refs);
        end_cmd(&self.device, target.cmd)
    }

    fn acquire_swapchain_target(
        &mut self,
        slot: usize,
        fence: vk::Fence,
        win_w: u32,
        win_h: u32,
        requested: SwapchainPresentMode,
    ) -> Result<Option<AcquiredTarget>, String> {
        let Some(bundle) = &self.swapchain else {
            return Ok(None);
        };
        let img_avail = slice_get(&self.image_available, slot, "image_available")?;
        let (img_index, suboptimal) =
            match acquire_next_image(&self.swapchain_fn, bundle.handle, img_avail) {
                Ok(pair) => pair,
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                    self.recreate_swapchain(win_w, win_h, requested)?;
                    return Ok(None);
                }
                Err(err) => return Err(format!("acquire_next_image failed: {err}")),
            };
        reset_fence(&self.device, fence)?;
        let idx_us = usize::try_from(img_index).unwrap_or(0);
        let target_img = slice_get(&bundle.images, idx_us, "swapchain image")?;
        let render_done = slice_get(&bundle.render_finished, idx_us, "render_finished")?;
        let cmd = slice_get(&self.cmd_buffers, slot, "cmd_buffer")?;
        Ok(Some(AcquiredTarget {
            bundle_handle: bundle.handle,
            img_index,
            suboptimal,
            target_w: bundle.extent.width,
            target_h: bundle.extent.height,
            target_img,
            img_avail,
            render_done,
            cmd,
        }))
    }

    fn prepare_dmabuf_for_present(
        &mut self,
        handle: DmaBufHandle,
        needs_rotate: bool,
        toolbar: Option<&ToolbarStrip>,
        toolbar_gen: u64,
    ) -> Result<(DmaBufFrameDesc, bool, bool), String> {
        let desc = handle.desc;
        let src_fmt = pixel_format_to_vk(PixelFormat::from_fourcc(desc.pixel_format)?);
        self.ensure_imported_dmabuf(handle)?;
        if desc.drm_modifier == DRM_FORMAT_MOD_INVALID || needs_rotate {
            self.ensure_staging_image_only(desc.width, desc.height, src_fmt)?;
        }
        let (has_toolbar, upload_toolbar) = self.ensure_toolbar(toolbar, toolbar_gen)?;
        Ok((desc, has_toolbar, upload_toolbar))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared swapchain submit, frame slot increment, and suboptimal handling"
    )]
    fn finish_swapchain_present(
        &mut self,
        bundle_handle: vk::SwapchainKHR,
        cmd: vk::CommandBuffer,
        img_avail: vk::Semaphore,
        render_done: vk::Semaphore,
        fence: vk::Fence,
        img_index: u32,
        win_w: u32,
        win_h: u32,
        requested: SwapchainPresentMode,
        suboptimal: bool,
    ) -> Result<(), String> {
        submit_and_present(
            &self.device,
            &self.swapchain_fn,
            self.queue,
            bundle_handle,
            cmd,
            img_avail,
            render_done,
            fence,
            img_index,
        )?;
        self.frame_slot = self.frame_slot.saturating_add(1);
        if suboptimal {
            self.recreate_swapchain(win_w, win_h, requested)?;
        }
        Ok(())
    }

    /// Present an empty black frame with an optional toolbar strip before frame 1 arrives.
    ///
    /// # Errors
    /// Returns an error string on Vulkan submission failures.
    pub fn present_clear_with_options(
        &mut self,
        win_w: u32,
        win_h: u32,
        requested: SwapchainPresentMode,
        toolbar: Option<&ToolbarStrip>,
        toolbar_gen: u64,
    ) -> Result<(), String> {
        self.imports.clear(&self.device)?;
        if self.swapchain.is_none() {
            return Ok(());
        }
        let slot = self.frame_slot % MAX_IN_FLIGHT;
        let fence = slice_get(&self.in_flight, slot, "in_flight")?;
        wait_for_fence(&self.device, fence)?;
        let (has_toolbar, upload_toolbar) = self.ensure_toolbar(toolbar, toolbar_gen)?;
        let Some(target) = self.acquire_swapchain_target(slot, fence, win_w, win_h, requested)?
        else {
            return Ok(());
        };
        let tb_refs = toolbar_refs(
            has_toolbar,
            upload_toolbar,
            self.toolbar_buf.as_ref(),
            self.toolbar_img.as_mut(),
            target.target_w,
            target.target_h,
        );
        record_clear_only(&self.device, target.cmd, target.target_img, tb_refs)?;
        submit_and_present(
            &self.device,
            &self.swapchain_fn,
            self.queue,
            target.bundle_handle,
            target.cmd,
            target.img_avail,
            target.render_done,
            fence,
            target.img_index,
        )?;
        self.frame_slot = self.frame_slot.saturating_add(1);
        Ok(())
    }

    /// Present an empty black frame so newly mapped windows display before frame 1 arrives.
    ///
    /// # Errors
    /// Returns an error string on Vulkan submission failures.
    pub fn present_clear_black(
        &mut self,
        win_w: u32,
        win_h: u32,
        requested: SwapchainPresentMode,
    ) -> Result<(), String> {
        self.present_clear_with_options(win_w, win_h, requested, None, 0)
    }

    fn ensure_toolbar(
        &mut self,
        toolbar: Option<&ToolbarStrip>,
        toolbar_gen: u64,
    ) -> Result<(bool, bool), String> {
        let Some(strip) = toolbar else {
            return Ok((false, false));
        };
        if strip.width == 0 || strip.height == 0 {
            return Ok((false, false));
        }
        let img_ready = self.toolbar_img.as_ref().is_some_and(|img| {
            img.width == strip.width
                && img.height == strip.height
                && img.layout == vk::ImageLayout::TRANSFER_SRC_OPTIMAL
        });
        if self.toolbar_uploaded_gen == Some(toolbar_gen) && img_ready && self.toolbar_buf.is_some()
        {
            return Ok((true, false));
        }
        device_wait_idle(&self.device)?;
        let payload_bytes = strip.pixels.len();
        let need_buf = self
            .toolbar_buf
            .as_ref()
            .is_none_or(|buf| buf.capacity < payload_bytes);
        if need_buf {
            if let Some(old) = self.toolbar_buf.take() {
                destroy_staging_buffer(&self.device, &old);
            }
            self.toolbar_buf = Some(create_staging_buffer(
                &self.instance,
                &self.device,
                self.physical,
                payload_bytes,
                vk::BufferUsageFlags::TRANSFER_SRC,
            )?);
        }
        if let Some(buf) = &self.toolbar_buf {
            copy_slice_to_mapped(buf, &strip.pixels)?;
        }
        let need_img = self
            .toolbar_img
            .as_ref()
            .is_none_or(|img| img.width != strip.width || img.height != strip.height);
        if need_img {
            if let Some(old) = self.toolbar_img.take() {
                destroy_staging_image(&self.device, &old);
            }
            self.toolbar_img = Some(create_staging_image(
                &self.instance,
                &self.device,
                self.physical,
                strip.width,
                strip.height,
                vk::Format::B8G8R8A8_UNORM,
            )?);
        }
        self.toolbar_uploaded_gen = Some(toolbar_gen);
        Ok((true, true))
    }

    fn ensure_staging_for_slot(
        &mut self,
        slot: usize,
        meta: ShmFrameMeta,
        pixels: &[u8],
    ) -> Result<(), String> {
        let slot_buf = self
            .staging_bufs
            .get_mut(slot)
            .ok_or_else(|| format!("staging_bufs slot {slot} out of bounds"))?;
        let need_buf = slot_buf
            .as_ref()
            .is_none_or(|buf| buf.capacity < meta.payload_bytes);
        if need_buf {
            if let Some(old) = slot_buf.take() {
                destroy_staging_buffer(&self.device, &old);
            }
            *slot_buf = Some(create_staging_buffer(
                &self.instance,
                &self.device,
                self.physical,
                meta.payload_bytes,
                vk::BufferUsageFlags::TRANSFER_SRC,
            )?);
        }
        if let Some(buf) = slot_buf {
            copy_slice_to_mapped(buf, pixels)?;
        }

        let src_fmt = pixel_format_to_vk(meta.pixel_format);
        self.ensure_staging_image_only(meta.width, meta.height, src_fmt)?;
        Ok(())
    }

    fn ensure_staging_image_only(
        &mut self,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Result<(), String> {
        let need_img = self
            .staging_img
            .as_ref()
            .is_none_or(|img| img.width != width || img.height != height || img.format != format);
        if need_img {
            device_wait_idle(&self.device)?;
            if let Some(old) = self.staging_img.take() {
                destroy_staging_image(&self.device, &old);
            }
            self.staging_img = Some(create_staging_image(
                &self.instance,
                &self.device,
                self.physical,
                width,
                height,
                format,
            )?);
        }
        Ok(())
    }

    fn ensure_imported_dmabuf(&mut self, handle: DmaBufHandle) -> Result<(), String> {
        let key = DmaBufCacheKey::from_handle(&handle);
        let family = self.ext_caps.foreign_transfer_family;
        self.imports.ensure(&self.device, key, family, || {
            let ext_fd = self
                .ext_fd
                .as_ref()
                .ok_or_else(|| "VK_KHR_external_memory_fd not enabled".to_owned())?;
            import_dmabuf_resource(&self.device, ext_fd, self.ext_caps, handle)
        })
    }

    fn cleanup(&mut self) {
        wait_idle_best_effort(&self.device);
        self.rotate_pass.destroy(&self.device);
        self.imports.destroy_idle(&self.device);
        for slot_buf in &mut self.staging_bufs {
            if let Some(buf) = slot_buf.take() {
                destroy_staging_buffer(&self.device, &buf);
            }
        }
        if let Some(img) = self.staging_img.take() {
            destroy_staging_image(&self.device, &img);
        }
        if let Some(buf) = self.toolbar_buf.take() {
            destroy_staging_buffer(&self.device, &buf);
        }
        if let Some(img) = self.toolbar_img.take() {
            destroy_staging_image(&self.device, &img);
        }
        if let Some(bundle) = self.swapchain.take() {
            destroy_swapchain(&self.device, &self.swapchain_fn, &bundle);
        }
        for fence in self.in_flight {
            destroy_fence(&self.device, fence);
        }
        for sem in self.image_available {
            destroy_semaphore(&self.device, sem);
        }
        destroy_command_pool(&self.device, self.cmd_pool);
        destroy_device(&self.device);
        destroy_surface_and_instance(&self.surface_fn, self.surface, &self.instance);
    }
}

/// Run an offscreen Vulkan upload + stride-preserved blit benchmark and verify frame-1 pixels.
///
/// # Errors
/// Returns an error string when Vulkan initialization, offscreen allocation, or readback fails.
pub fn run_headless_benchmark(
    backend: ViewerBackend,
    frames: u32,
) -> Result<HeadlessBenchReport, String> {
    if frames == 0 {
        return Err("headless benchmark frame count must be > 0".to_owned());
    }
    let entry = load_entry()?;
    let instance = create_instance(&entry, &[])?;
    let selected = match select_physical_device(&instance, None, backend) {
        Ok(sel) => sel,
        Err(err) => {
            destroy_instance(&instance);
            return Err(err);
        }
    };
    let (device, queue, ..) =
        match create_device_and_queue(&instance, selected.physical, selected.queue_family, false) {
            Ok(dq) => dq,
            Err(err) => {
                destroy_instance(&instance);
                return Err(err);
            }
        };
    let result = execute_bench_loop(
        &instance,
        &device,
        selected.physical,
        queue,
        selected.queue_family,
        selected.summary,
        backend,
        frames,
    );
    wait_idle_best_effort(&device);
    destroy_device(&device);
    destroy_instance(&instance);
    result
}

fn bench_inputs() -> (ShmFrameMeta, Vec<u8>) {
    let payload_bytes = usize::try_from(BENCH_FRAME_BPR)
        .unwrap_or(0)
        .saturating_mul(usize::try_from(BENCH_FRAME_H).unwrap_or(0));
    let src_pixels = build_padded_test_frame(
        BENCH_FRAME_W,
        BENCH_FRAME_H,
        BENCH_FRAME_BPR,
        BENCH_PIXEL_BGRA,
    );
    let meta = ShmFrameMeta {
        sequence: 1,
        slot: 0,
        slot_count: 3,
        slot_capacity: u64::try_from(payload_bytes).unwrap_or(0),
        width: BENCH_FRAME_W,
        height: BENCH_FRAME_H,
        bytes_per_row: BENCH_FRAME_BPR,
        pixel_format: PixelFormat::Bgra8888,
        payload_bytes,
        display_id: 0,
    };
    (meta, src_pixels)
}

#[expect(
    clippy::too_many_arguments,
    reason = "offscreen benchmark execution state"
)]
fn execute_bench_loop(
    instance: &Instance,
    device: &Device,
    physical: vk::PhysicalDevice,
    queue: vk::Queue,
    queue_family: u32,
    adapter: VulkanAdapterSummary,
    backend: ViewerBackend,
    frames: u32,
) -> Result<HeadlessBenchReport, String> {
    let (meta, src_pixels) = bench_inputs();
    let staging_buf = create_staging_buffer(
        instance,
        device,
        physical,
        meta.payload_bytes,
        vk::BufferUsageFlags::TRANSFER_SRC,
    )?;
    let readback_buf = create_staging_buffer(
        instance,
        device,
        physical,
        64,
        vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let mut staging_img = create_staging_image(
        instance,
        device,
        physical,
        BENCH_FRAME_W,
        BENCH_FRAME_H,
        vk::Format::B8G8R8A8_UNORM,
    )?;
    let target = create_offscreen_target(
        instance,
        device,
        physical,
        BENCH_FRAME_W,
        BENCH_FRAME_H,
        vk::Format::B8G8R8A8_UNORM,
    )?;
    let sync = create_sync_and_pool(device, queue_family)?;
    let bench_res = drive_bench_frames(
        device,
        queue,
        sync.cmds[0],
        sync.fences[0],
        &staging_buf,
        &readback_buf,
        &mut staging_img,
        &target,
        meta,
        &src_pixels,
        frames,
    );
    destroy_bench_resources(
        device,
        &staging_buf,
        &readback_buf,
        &staging_img,
        &target,
        &sync,
    );

    let (total_ms, pixel) = bench_res?;
    let elapsed_sec = (total_ms / 1000.0).max(1e-6);
    Ok(HeadlessBenchReport {
        adapter,
        backend,
        frames,
        width: BENCH_FRAME_W,
        height: BENCH_FRAME_H,
        bytes_per_row: BENCH_FRAME_BPR,
        total_ms,
        fps: f64::from(frames) / elapsed_sec,
        avg_upload_blit_ms: total_ms / f64::from(frames),
        frame1_pixel_bgra: pixel,
        readback_verified: pixel == BENCH_PIXEL_BGRA,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "benchmark submission loop arguments"
)]
fn drive_bench_frames(
    device: &Device,
    queue: vk::Queue,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    staging_buf: &StagingBuffer,
    readback_buf: &StagingBuffer,
    staging_img: &mut StagingImage,
    target: &OffscreenTarget,
    meta: ShmFrameMeta,
    src_pixels: &[u8],
    frames: u32,
) -> Result<(f64, [u8; 4]), String> {
    let mut verified_pixel = [0_u8; 4];
    let t0 = Instant::now();
    for iter in 0..frames {
        wait_and_reset_fence(device, fence)?;
        copy_slice_to_mapped(staging_buf, src_pixels)?;
        let capture_readback = (iter == 0).then_some(readback_buf.buffer);
        record_offscreen_blit(
            device,
            cmd,
            staging_buf,
            staging_img,
            target,
            meta,
            capture_readback,
        )?;
        submit_fence_only(device, queue, cmd, fence)?;
        wait_for_fence(device, fence)?;
        if iter == 0 {
            verified_pixel = read_first_pixel(readback_buf)?;
        }
    }
    Ok((t0.elapsed().as_secs_f64() * 1000.0, verified_pixel))
}

fn destroy_bench_resources(
    device: &Device,
    staging_buf: &StagingBuffer,
    readback_buf: &StagingBuffer,
    staging_img: &StagingImage,
    target: &OffscreenTarget,
    sync: &SyncAndPool,
) {
    wait_idle_best_effort(device);
    destroy_staging_buffer(device, staging_buf);
    destroy_staging_buffer(device, readback_buf);
    destroy_staging_image(device, staging_img);
    destroy_offscreen_target(device, target);
    for &fence in &sync.fences {
        destroy_fence(device, fence);
    }
    for &sem in &sync.sems {
        destroy_semaphore(device, sem);
    }
    destroy_command_pool(device, sync.pool);
}

fn build_padded_test_frame(w: u32, h: u32, bpr: u32, pixel: [u8; 4]) -> Vec<u8> {
    let h_us = usize::try_from(h).unwrap_or(0);
    let w_us = usize::try_from(w).unwrap_or(0);
    let bpr_us = usize::try_from(bpr).unwrap_or(0);
    let mut out = vec![0xEE_u8; bpr_us.saturating_mul(h_us)];
    for row in 0..h_us {
        let row_off = row * bpr_us;
        for col in 0..w_us {
            let off = row_off + col * 4;
            if let Some(dst) = out.get_mut(off..off + 4) {
                dst.copy_from_slice(&pixel);
            }
        }
    }
    out
}

const fn pixel_format_to_vk(fmt: PixelFormat) -> vk::Format {
    match fmt {
        PixelFormat::Bgra8888 => vk::Format::B8G8R8A8_UNORM,
        PixelFormat::Rgba8888 => vk::Format::R8G8B8A8_UNORM,
    }
}

fn load_entry() -> Result<Entry, String> {
    // SAFETY: dynamically opens the standard system Vulkan loader library (`libvulkan.so.1`).
    unsafe { Entry::load() }.map_err(|e| format!("Vulkan Entry::load failed: {e}"))
}

fn create_instance(entry: &Entry, extra_exts: &[*const c_char]) -> Result<Instance, String> {
    let app_name = c"xsim-viewer";
    let engine_name = c"xsim";
    let app_info = vk::ApplicationInfo::default()
        .application_name(app_name)
        .application_version(vk::make_api_version(0, 0, 1, 0))
        .engine_name(engine_name)
        .engine_version(vk::make_api_version(0, 0, 1, 0))
        .api_version(vk::API_VERSION_1_2);
    let info = vk::InstanceCreateInfo::default()
        .application_info(&app_info)
        .enabled_extension_names(extra_exts);
    // SAFETY: `info` and referenced strings/extension pointers remain alive across the call.
    unsafe { entry.create_instance(&info, None) }
        .map_err(|e| format!("vkCreateInstance failed: {e}"))
}

fn create_window_surface(
    entry: &Entry,
    instance: &Instance,
    surface_fn: &surface::Instance,
    display: raw_window_handle::RawDisplayHandle,
    window: raw_window_handle::RawWindowHandle,
) -> Result<vk::SurfaceKHR, String> {
    // SAFETY: `display` and `window` come from a live `winit` `Window` owned for the presenter lifetime.
    let res = unsafe { ash_window::create_surface(entry, instance, display, window, None) };
    match res {
        Ok(s) => Ok(s),
        Err(err) => {
            let _ = surface_fn;
            destroy_instance(instance);
            Err(format!("create_surface failed: {err}"))
        }
    }
}

fn select_physical_device(
    instance: &Instance,
    surface_ctx: Option<(&surface::Instance, vk::SurfaceKHR)>,
    backend: ViewerBackend,
) -> Result<SelectedDevice, String> {
    // SAFETY: `instance` is valid and alive.
    let physicals = unsafe { instance.enumerate_physical_devices() }
        .map_err(|e| format!("enumerate_physical_devices failed: {e}"))?;
    let mut best: Option<(i32, SelectedDevice)> = None;
    let mut reasons = Vec::new();
    for physical in physicals {
        match score_candidate(instance, physical, surface_ctx, backend) {
            Ok((score, candidate)) => {
                if best.as_ref().is_none_or(|(b, _)| score > *b) {
                    best = Some((score, candidate));
                }
            }
            Err(reason) => reasons.push(reason),
        }
    }
    best.map(|(_, c)| c).ok_or_else(|| {
        format!(
            "no Vulkan adapter matched --backend {}: {}",
            backend.as_str(),
            reasons.join("; ")
        )
    })
}

fn score_candidate(
    instance: &Instance,
    physical: vk::PhysicalDevice,
    surface_ctx: Option<(&surface::Instance, vk::SurfaceKHR)>,
    backend: ViewerBackend,
) -> Result<(i32, SelectedDevice), String> {
    // SAFETY: `physical` was returned by `enumerate_physical_devices` on `instance`.
    let props = unsafe { instance.get_physical_device_properties(physical) };
    let name = cstr_bytes_to_string(&props.device_name);
    if let Some((_, _)) = surface_ctx
        && !has_swapchain_extension(instance, physical)?
    {
        return Err(format!("{name}: missing VK_KHR_swapchain"));
    }
    let Some(queue_family) = find_graphics_queue_family(instance, physical, surface_ctx)? else {
        return Err(format!("{name}: no graphics+present queue"));
    };
    let lower = name.to_ascii_lowercase();
    let is_cpu = props.device_type == vk::PhysicalDeviceType::CPU
        || lower.contains("llvmpipe")
        || lower.contains("lavapipe");
    let score = match backend {
        ViewerBackend::Hardware => {
            if is_cpu {
                return Err(format!("{name}: rejected software CPU adapter"));
            }
            device_type_score(props.device_type)
        }
        ViewerBackend::Lavapipe => {
            if !is_cpu {
                return Err(format!("{name}: rejected non-CPU adapter"));
            }
            500
        }
        ViewerBackend::Auto => device_type_score(props.device_type),
    };
    let summary = VulkanAdapterSummary {
        name,
        device_type: device_type_name(props.device_type).to_owned(),
        vendor_id: props.vendor_id,
        device_id: props.device_id,
    };
    Ok((
        score,
        SelectedDevice {
            physical,
            queue_family,
            summary,
        },
    ))
}

const fn device_type_score(kind: vk::PhysicalDeviceType) -> i32 {
    match kind {
        vk::PhysicalDeviceType::DISCRETE_GPU => 400,
        vk::PhysicalDeviceType::INTEGRATED_GPU => 300,
        vk::PhysicalDeviceType::VIRTUAL_GPU => 200,
        vk::PhysicalDeviceType::OTHER => 100,
        vk::PhysicalDeviceType::CPU => 50,
        _ => 10,
    }
}

const fn device_type_name(kind: vk::PhysicalDeviceType) -> &'static str {
    match kind {
        vk::PhysicalDeviceType::DISCRETE_GPU => "discrete_gpu",
        vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated_gpu",
        vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual_gpu",
        vk::PhysicalDeviceType::CPU => "cpu",
        _ => "other",
    }
}

fn cstr_bytes_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| {
            let [u] = b.to_le_bytes();
            u
        })
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn enumerate_device_exts(
    instance: &Instance,
    physical: vk::PhysicalDevice,
) -> Result<(Vec<String>, DeviceExtCaps), String> {
    // SAFETY: `physical` is a valid device handle from `instance`.
    let exts = unsafe { instance.enumerate_device_extension_properties(physical) }
        .map_err(|e| format!("enumerate_device_extension_properties failed: {e}"))?;
    let mut names = Vec::with_capacity(exts.len());
    let mut caps = DeviceExtCaps::default();
    for ext in &exts {
        let len = ext.extension_name.iter().position(|&c| c == 0).unwrap_or(0);
        if let Some(raw) = ext.extension_name.get(..=len) {
            let bytes: Vec<u8> = raw
                .iter()
                .map(|&c| {
                    let [u] = c.to_le_bytes();
                    u
                })
                .collect();
            if let Ok(cstr) = CStr::from_bytes_with_nul(&bytes) {
                if cstr == vk::KHR_EXTERNAL_MEMORY_FD_NAME {
                    caps.external_memory_fd = true;
                } else if cstr == vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME {
                    caps.external_memory_dma_buf = true;
                } else if cstr == vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME {
                    caps.image_drm_format_modifier = true;
                }
                names.push(cstr.to_string_lossy().into_owned());
            }
        }
    }
    Ok((names, caps))
}

fn has_swapchain_extension(
    instance: &Instance,
    physical: vk::PhysicalDevice,
) -> Result<bool, String> {
    let (names, _) = enumerate_device_exts(instance, physical)?;
    let target = swapchain::NAME.to_string_lossy();
    Ok(names.iter().any(|n| n == target.as_ref()))
}

fn find_graphics_queue_family(
    instance: &Instance,
    physical: vk::PhysicalDevice,
    surface_ctx: Option<(&surface::Instance, vk::SurfaceKHR)>,
) -> Result<Option<u32>, String> {
    // SAFETY: `physical` belongs to `instance`.
    let families = unsafe { instance.get_physical_device_queue_family_properties(physical) };
    for (idx, props) in families.iter().enumerate() {
        let Ok(idx_u32) = u32::try_from(idx) else {
            continue;
        };
        if !props.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
            continue;
        }
        if let Some((surf_fn, surf)) = surface_ctx {
            // SAFETY: `physical`, `idx_u32`, and `surf` are valid handles from the same `instance`.
            let ok =
                unsafe { surf_fn.get_physical_device_surface_support(physical, idx_u32, surf) }
                    .map_err(|e| format!("surface_support failed: {e}"))?;
            if !ok {
                continue;
            }
        }
        return Ok(Some(idx_u32));
    }
    Ok(None)
}

fn create_device_and_queue(
    instance: &Instance,
    physical: vk::PhysicalDevice,
    queue_family: u32,
    enable_swapchain: bool,
) -> Result<
    (
        Device,
        vk::Queue,
        Option<external_memory_fd::Device>,
        DeviceExtCaps,
    ),
    String,
> {
    let (names, mut caps) = enumerate_device_exts(instance, physical)?;
    let mut enabled_exts: Vec<*const c_char> = Vec::new();
    if enable_swapchain {
        enabled_exts.push(swapchain::NAME.as_ptr());
    }
    if caps.external_memory_fd {
        enabled_exts.push(vk::KHR_EXTERNAL_MEMORY_FD_NAME.as_ptr());
    }
    if caps.external_memory_dma_buf {
        enabled_exts.push(vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME.as_ptr());
    }
    if caps.image_drm_format_modifier {
        enabled_exts.push(vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME.as_ptr());
    }
    let foreign = vk::EXT_QUEUE_FAMILY_FOREIGN_NAME.to_string_lossy();
    if names.iter().any(|name| name == foreign.as_ref()) {
        caps.foreign_transfer_family = Some(queue_family);
        enabled_exts.push(vk::EXT_QUEUE_FAMILY_FOREIGN_NAME.as_ptr());
    }
    let priorities = [1.0_f32];
    let queue_info = vk::DeviceQueueCreateInfo::default()
        .queue_family_index(queue_family)
        .queue_priorities(&priorities);
    let queue_infos = [queue_info];
    let info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queue_infos)
        .enabled_extension_names(&enabled_exts);
    // SAFETY: `physical` is valid and `info` pointers outlive `create_device`.
    let device = unsafe { instance.create_device(physical, &info, None) }
        .map_err(|e| format!("vkCreateDevice failed: {e}"))?;
    // SAFETY: `queue_family` and index `0` were requested in `queue_infos`.
    let queue = unsafe { device.get_device_queue(queue_family, 0) };
    let ext_fd = caps
        .external_memory_fd
        .then(|| external_memory_fd::Device::new(instance, &device));
    Ok((device, queue, ext_fd, caps))
}

fn create_sync_and_pool(device: &Device, queue_family: u32) -> Result<SyncAndPool, String> {
    let pool_info = vk::CommandPoolCreateInfo::default()
        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
        .queue_family_index(queue_family);
    // SAFETY: `device` and `queue_family` are valid.
    let pool = unsafe { device.create_command_pool(&pool_info, None) }
        .map_err(|e| format!("create_command_pool failed: {e}"))?;
    let alloc = vk::CommandBufferAllocateInfo::default()
        .command_pool(pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(u32::try_from(MAX_IN_FLIGHT).unwrap_or(2));
    // SAFETY: `pool` was created from `device`.
    let cmds_vec = unsafe { device.allocate_command_buffers(&alloc) }
        .map_err(|e| format!("allocate_command_buffers failed: {e}"))?;
    let cmds: [vk::CommandBuffer; MAX_IN_FLIGHT] = cmds_vec
        .try_into()
        .map_err(|_| "unexpected command buffer count".to_owned())?;
    let sem_info = vk::SemaphoreCreateInfo::default();
    let fence_info = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);
    let sems = [
        create_semaphore(device, &sem_info)?,
        create_semaphore(device, &sem_info)?,
    ];
    let fences = [
        create_fence(device, &fence_info)?,
        create_fence(device, &fence_info)?,
    ];
    Ok(SyncAndPool {
        pool,
        cmds,
        sems,
        fences,
    })
}

fn create_semaphore(
    device: &Device,
    info: &vk::SemaphoreCreateInfo<'_>,
) -> Result<vk::Semaphore, String> {
    // SAFETY: `device` and `info` are valid.
    unsafe { device.create_semaphore(info, None) }
        .map_err(|e| format!("create_semaphore failed: {e}"))
}

fn create_fence(device: &Device, info: &vk::FenceCreateInfo<'_>) -> Result<vk::Fence, String> {
    // SAFETY: `device` and `info` are valid.
    unsafe { device.create_fence(info, None) }.map_err(|e| format!("create_fence failed: {e}"))
}

#[expect(clippy::too_many_arguments, reason = "swapchain creation parameters")]
fn create_swapchain_bundle(
    surface_fn: &surface::Instance,
    swapchain_fn: &swapchain::Device,
    device: &Device,
    physical: vk::PhysicalDevice,
    surface: vk::SurfaceKHR,
    width: u32,
    height: u32,
    requested: SwapchainPresentMode,
) -> Result<SwapchainBundle, String> {
    // SAFETY: `physical` and `surface` are valid compatible handles.
    let caps = unsafe { surface_fn.get_physical_device_surface_capabilities(physical, surface) }
        .map_err(|e| format!("surface_capabilities failed: {e}"))?;
    if !caps
        .supported_usage_flags
        .contains(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT)
    {
        return Err(
            "swapchain does not support TRANSFER_DST and COLOR_ATTACHMENT usage".to_owned(),
        );
    }
    // SAFETY: `physical` and `surface` are valid compatible handles.
    let formats = unsafe { surface_fn.get_physical_device_surface_formats(physical, surface) }
        .map_err(|e| format!("surface_formats failed: {e}"))?;
    let chosen_fmt = pick_surface_format(&formats)?;
    // SAFETY: `physical` and `surface` are valid compatible handles.
    let modes = unsafe { surface_fn.get_physical_device_surface_present_modes(physical, surface) }
        .map_err(|e| format!("surface_present_modes failed: {e}"))?;
    let present_mode = pick_present_mode(&modes, requested);
    let extent = choose_extent(&caps, width, height);
    let image_count = choose_image_count(&caps);
    let info = vk::SwapchainCreateInfoKHR::default()
        .surface(surface)
        .min_image_count(image_count)
        .image_format(chosen_fmt.format)
        .image_color_space(chosen_fmt.color_space)
        .image_extent(extent)
        .image_array_layers(1)
        .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST)
        .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
        .pre_transform(caps.current_transform)
        .composite_alpha(pick_composite_alpha(caps.supported_composite_alpha))
        .present_mode(present_mode)
        .clipped(true);
    // SAFETY: `surface` and `device` remain alive while the swapchain exists.
    let handle = unsafe { swapchain_fn.create_swapchain(&info, None) }
        .map_err(|e| format!("create_swapchain failed: {e}"))?;
    // SAFETY: `handle` was just created from `swapchain_fn`.
    let images = unsafe { swapchain_fn.get_swapchain_images(handle) }
        .map_err(|e| format!("get_swapchain_images failed: {e}"))?;
    let sem_info = vk::SemaphoreCreateInfo::default();
    let mut render_finished = Vec::with_capacity(images.len());
    for _ in 0..images.len() {
        render_finished.push(create_semaphore(device, &sem_info)?);
    }
    Ok(SwapchainBundle {
        handle,
        format: chosen_fmt.format,
        extent,
        present_mode,
        images,
        render_finished,
    })
}

fn pick_surface_format(formats: &[vk::SurfaceFormatKHR]) -> Result<vk::SurfaceFormatKHR, String> {
    let preferred = [
        vk::Format::B8G8R8A8_UNORM,
        vk::Format::R8G8B8A8_UNORM,
        vk::Format::B8G8R8A8_SRGB,
    ];
    for target in preferred {
        if let Some(found) = formats.iter().find(|f| f.format == target) {
            return Ok(*found);
        }
    }
    formats
        .first()
        .copied()
        .ok_or_else(|| "swapchain reported zero surface formats".to_owned())
}

fn pick_present_mode(
    modes: &[vk::PresentModeKHR],
    requested: SwapchainPresentMode,
) -> vk::PresentModeKHR {
    if requested == SwapchainPresentMode::Mailbox && modes.contains(&vk::PresentModeKHR::MAILBOX) {
        return vk::PresentModeKHR::MAILBOX;
    }
    vk::PresentModeKHR::FIFO
}

fn choose_extent(caps: &vk::SurfaceCapabilitiesKHR, width: u32, height: u32) -> vk::Extent2D {
    if caps.current_extent.width != u32::MAX && caps.current_extent.height != u32::MAX {
        return caps.current_extent;
    }
    vk::Extent2D {
        width: width.clamp(
            caps.min_image_extent.width,
            caps.max_image_extent.width.max(1),
        ),
        height: height.clamp(
            caps.min_image_extent.height,
            caps.max_image_extent.height.max(1),
        ),
    }
}

const fn choose_image_count(caps: &vk::SurfaceCapabilitiesKHR) -> u32 {
    let desired = caps.min_image_count.saturating_add(1);
    if caps.max_image_count > 0 && desired > caps.max_image_count {
        caps.max_image_count
    } else {
        desired
    }
}

const fn pick_composite_alpha(supported: vk::CompositeAlphaFlagsKHR) -> vk::CompositeAlphaFlagsKHR {
    if supported.contains(vk::CompositeAlphaFlagsKHR::OPAQUE) {
        vk::CompositeAlphaFlagsKHR::OPAQUE
    } else if supported.contains(vk::CompositeAlphaFlagsKHR::INHERIT) {
        vk::CompositeAlphaFlagsKHR::INHERIT
    } else {
        supported
    }
}

fn create_staging_buffer(
    instance: &Instance,
    device: &Device,
    physical: vk::PhysicalDevice,
    size: usize,
    usage: vk::BufferUsageFlags,
) -> Result<StagingBuffer, String> {
    let size_u64 = u64::try_from(size.max(64)).unwrap_or(64);
    let info = vk::BufferCreateInfo::default()
        .size(size_u64)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    // SAFETY: `device` is valid and `info` specifies a non-zero buffer.
    let buffer = unsafe { device.create_buffer(&info, None) }
        .map_err(|e| format!("create_buffer failed: {e}"))?;
    // SAFETY: `buffer` was just created on `device`.
    let req = unsafe { device.get_buffer_memory_requirements(buffer) };
    let mem_type = find_memory_type(
        instance,
        physical,
        req.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )?;
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type);
    // SAFETY: `mem_type` satisfies buffer requirements.
    let memory = unsafe { device.allocate_memory(&alloc, None) }
        .map_err(|e| format!("allocate_memory failed: {e}"))?;
    // SAFETY: `buffer` and `memory` share compatible requirements and offset 0.
    unsafe { device.bind_buffer_memory(buffer, memory, 0) }
        .map_err(|e| format!("bind_buffer_memory failed: {e}"))?;
    // SAFETY: `memory` was allocated with HOST_VISIBLE up to `req.size >= size_u64`.
    let ptr = unsafe { device.map_memory(memory, 0, size_u64, vk::MemoryMapFlags::empty()) }
        .map_err(|e| format!("map_memory failed: {e}"))?;
    let mapped = NonNull::new(ptr.cast::<u8>())
        .ok_or_else(|| "map_memory returned null pointer".to_owned())?;
    Ok(StagingBuffer {
        buffer,
        memory,
        capacity: size.max(64),
        mapped,
    })
}

fn create_staging_image(
    instance: &Instance,
    device: &Device,
    physical: vk::PhysicalDevice,
    width: u32,
    height: u32,
    format: vk::Format,
) -> Result<StagingImage, String> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(
            vk::ImageUsageFlags::TRANSFER_DST
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::SAMPLED,
        )
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    // SAFETY: `device` is valid and image extent is positive.
    let image = unsafe { device.create_image(&info, None) }
        .map_err(|e| format!("create_image (staging) failed: {e}"))?;
    let memory = alloc_and_bind_device_image(instance, device, physical, image)?;
    Ok(StagingImage {
        image,
        memory,
        width,
        height,
        format,
        layout: vk::ImageLayout::UNDEFINED,
    })
}

fn create_offscreen_target(
    instance: &Instance,
    device: &Device,
    physical: vk::PhysicalDevice,
    width: u32,
    height: u32,
    format: vk::Format,
) -> Result<OffscreenTarget, String> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(
            vk::ImageUsageFlags::TRANSFER_DST
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::SAMPLED,
        )
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    // SAFETY: `device` is valid and image extent is positive.
    let image = unsafe { device.create_image(&info, None) }
        .map_err(|e| format!("create_image (offscreen) failed: {e}"))?;
    let memory = alloc_and_bind_device_image(instance, device, physical, image)?;
    Ok(OffscreenTarget { image, memory })
}

fn alloc_and_bind_device_image(
    instance: &Instance,
    device: &Device,
    physical: vk::PhysicalDevice,
    image: vk::Image,
) -> Result<vk::DeviceMemory, String> {
    // SAFETY: `image` was created on `device`.
    let req = unsafe { device.get_image_memory_requirements(image) };
    let mem_type = find_memory_type(
        instance,
        physical,
        req.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )?;
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type);
    // SAFETY: `mem_type` satisfies image requirements.
    let memory = unsafe { device.allocate_memory(&alloc, None) }
        .map_err(|e| format!("allocate_memory (image) failed: {e}"))?;
    // SAFETY: `image` and `memory` share compatible requirements.
    unsafe { device.bind_image_memory(image, memory, 0) }
        .map_err(|e| format!("bind_image_memory failed: {e}"))?;
    Ok(memory)
}

fn find_memory_type(
    instance: &Instance,
    physical: vk::PhysicalDevice,
    type_bits: u32,
    flags: vk::MemoryPropertyFlags,
) -> Result<u32, String> {
    // SAFETY: `physical` belongs to `instance`.
    let props = unsafe { instance.get_physical_device_memory_properties(physical) };
    for idx in 0..props.memory_type_count {
        let idx_us = usize::try_from(idx).unwrap_or(0);
        let supported = (type_bits & (1_u32 << idx)) != 0;
        let has_flags = props
            .memory_types
            .get(idx_us)
            .is_some_and(|mt| mt.property_flags.contains(flags));
        if supported && has_flags {
            return Ok(idx);
        }
    }
    Err("no matching Vulkan memory type found".to_owned())
}

fn slice_get<T: Copy>(items: &[T], idx: usize, label: &str) -> Result<T, String> {
    items
        .get(idx)
        .copied()
        .ok_or_else(|| format!("{label} index {idx} out of bounds ({})", items.len()))
}

fn copy_slice_to_mapped(buf: &StagingBuffer, src: &[u8]) -> Result<(), String> {
    if src.len() > buf.capacity {
        return Err(format!(
            "staging buffer overflow: {} > {}",
            src.len(),
            buf.capacity
        ));
    }
    // SAFETY: `buf.mapped` points to persistently mapped host-coherent memory of at least `src.len()` bytes.
    let dst = unsafe { std::slice::from_raw_parts_mut(buf.mapped.as_ptr(), src.len()) };
    dst.copy_from_slice(src);
    Ok(())
}

fn read_first_pixel(buf: &StagingBuffer) -> Result<[u8; 4], String> {
    if buf.capacity < 4 {
        return Err("readback buffer too small".to_owned());
    }
    // SAFETY: `buf.mapped` points to host-coherent memory mapped for at least 4 bytes.
    let src = unsafe { std::slice::from_raw_parts(buf.mapped.as_ptr(), 4) };
    let out: [u8; 4] = src
        .try_into()
        .map_err(|_| "pixel readback size mismatch".to_owned())?;
    Ok(out)
}

struct AcquiredTarget {
    bundle_handle: vk::SwapchainKHR,
    img_index: u32,
    suboptimal: bool,
    target_w: u32,
    target_h: u32,
    target_img: vk::Image,
    img_avail: vk::Semaphore,
    render_done: vk::Semaphore,
    cmd: vk::CommandBuffer,
}

struct ToolbarDraw<'a> {
    buf: &'a StagingBuffer,
    img: &'a mut StagingImage,
    target_w: u32,
    target_h: u32,
    upload_needed: bool,
}

fn toolbar_refs<'a>(
    enabled: bool,
    upload_needed: bool,
    buf: Option<&'a StagingBuffer>,
    img: Option<&'a mut StagingImage>,
    target_w: u32,
    target_h: u32,
) -> Option<ToolbarDraw<'a>> {
    if !enabled {
        return None;
    }
    Some(ToolbarDraw {
        buf: buf?,
        img: img?,
        target_w,
        target_h,
        upload_needed,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "command-buffer swapchain recording passes staging, target, rect, flip, and toolbar"
)]
fn record_swapchain_blit(
    device: &Device,
    cmd: vk::CommandBuffer,
    staging_buf: Option<&StagingBuffer>,
    staging_img: Option<&mut StagingImage>,
    target_img: vk::Image,
    meta: ShmFrameMeta,
    rect: ViewportRect,
    flip_180: bool,
    toolbar: Option<ToolbarDraw<'_>>,
) -> Result<(), String> {
    let Some(sbuf) = staging_buf else {
        return Err("missing staging buffer".to_owned());
    };
    let Some(simg) = staging_img else {
        return Err("missing staging image".to_owned());
    };
    begin_one_time_cmd(device, cmd)?;
    upload_and_blit_cmds(
        device,
        cmd,
        sbuf.buffer,
        simg,
        target_img,
        CopyFrameSpec::from_shm(meta),
        rect,
        flip_180,
    );
    if let Some(mut tb) = toolbar {
        blit_toolbar_overlay(device, cmd, &mut tb, target_img);
    }
    cmd_barrier(
        device,
        cmd,
        target_img,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::ImageLayout::PRESENT_SRC_KHR,
        vk::AccessFlags::TRANSFER_WRITE,
        vk::AccessFlags::empty(),
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
    );
    end_cmd(device, cmd)
}

#[expect(
    clippy::too_many_arguments,
    reason = "command-buffer dma-buf recording passes external image, staging, target, flip, and toolbar"
)]
fn record_dmabuf_swapchain_blit(
    device: &Device,
    cmd: vk::CommandBuffer,
    imported: &ImportedDmaBuf,
    staging_img: Option<&mut StagingImage>,
    target_img: vk::Image,
    spec: CopyFrameSpec,
    rect: ViewportRect,
    toolbar: Option<ToolbarDraw<'_>>,
) -> Result<(), String> {
    begin_one_time_cmd(device, cmd)?;
    blit_imported_cmds(device, cmd, imported, staging_img, target_img, spec, rect)?;
    if let Some(mut tb) = toolbar {
        blit_toolbar_overlay(device, cmd, &mut tb, target_img);
    }
    cmd_barrier(
        device,
        cmd,
        target_img,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::ImageLayout::PRESENT_SRC_KHR,
        vk::AccessFlags::TRANSFER_WRITE,
        vk::AccessFlags::empty(),
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
    );
    end_cmd(device, cmd)
}

fn blit_imported_cmds(
    device: &Device,
    cmd: vk::CommandBuffer,
    imported: &ImportedDmaBuf,
    staging_img: Option<&mut StagingImage>,
    target_img: vk::Image,
    spec: CopyFrameSpec,
    rect: ViewportRect,
) -> Result<(), String> {
    imported.barrier(device, cmd, true);
    match imported.resource {
        ImportedDmaBufResource::Image { image, .. } => {
            blit_external_image_cmds(device, cmd, image, target_img, spec, rect, false);
        }
        ImportedDmaBufResource::Buffer { buffer, .. } => {
            let simg =
                staging_img.ok_or_else(|| "missing staging image for copy dma-buf".to_owned())?;
            upload_and_blit_cmds(device, cmd, buffer, simg, target_img, spec, rect, false);
        }
    }
    imported.barrier(device, cmd, false);
    Ok(())
}

fn blit_external_image_cmds(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_img: vk::Image,
    target_img: vk::Image,
    spec: CopyFrameSpec,
    rect: ViewportRect,
    flip_180: bool,
) {
    cmd_barrier(
        device,
        cmd,
        target_img,
        vk::ImageLayout::UNDEFINED,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::AccessFlags::empty(),
        vk::AccessFlags::TRANSFER_WRITE,
        vk::PipelineStageFlags::TOP_OF_PIPE,
        vk::PipelineStageFlags::TRANSFER,
    );
    cmd_clear_black(device, cmd, target_img);
    if rect.width > 0 && rect.height > 0 {
        cmd_blit_rect(
            device,
            cmd,
            (src_img, vk::ImageLayout::GENERAL),
            target_img,
            spec,
            rect,
            flip_180,
        );
    }
}

fn record_clear_only(
    device: &Device,
    cmd: vk::CommandBuffer,
    target_img: vk::Image,
    toolbar: Option<ToolbarDraw<'_>>,
) -> Result<(), String> {
    begin_one_time_cmd(device, cmd)?;
    cmd_barrier(
        device,
        cmd,
        target_img,
        vk::ImageLayout::UNDEFINED,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::AccessFlags::empty(),
        vk::AccessFlags::TRANSFER_WRITE,
        vk::PipelineStageFlags::TOP_OF_PIPE,
        vk::PipelineStageFlags::TRANSFER,
    );
    cmd_clear_black(device, cmd, target_img);
    if let Some(mut tb) = toolbar {
        blit_toolbar_overlay(device, cmd, &mut tb, target_img);
    }
    cmd_barrier(
        device,
        cmd,
        target_img,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::ImageLayout::PRESENT_SRC_KHR,
        vk::AccessFlags::TRANSFER_WRITE,
        vk::AccessFlags::empty(),
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
    );
    end_cmd(device, cmd)
}

fn blit_toolbar_overlay(
    device: &Device,
    cmd: vk::CommandBuffer,
    tb: &mut ToolbarDraw<'_>,
    target_img: vk::Image,
) {
    let spec = CopyFrameSpec {
        width: tb.img.width,
        height: tb.img.height,
        bytes_per_row: tb.img.width.saturating_mul(4),
        buffer_offset: 0,
    };
    if tb.upload_needed || tb.img.layout != vk::ImageLayout::TRANSFER_SRC_OPTIMAL {
        cmd_barrier(
            device,
            cmd,
            tb.img.image,
            tb.img.layout,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::TRANSFER_READ,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
        );
        cmd_copy_buffer_to_image(device, cmd, tb.buf.buffer, tb.img.image, spec);
        cmd_barrier(
            device,
            cmd,
            tb.img.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::TRANSFER_READ,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
        );
        tb.img.layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
    }
    let rect = ViewportRect {
        x: 0,
        y: 0,
        width: tb.img.width.min(tb.target_w),
        height: tb.img.height.min(tb.target_h),
    };
    if rect.width > 0 && rect.height > 0 {
        cmd_blit_rect(
            device,
            cmd,
            (tb.img.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL),
            target_img,
            spec,
            rect,
            false,
        );
    }
}

fn record_offscreen_blit(
    device: &Device,
    cmd: vk::CommandBuffer,
    staging_buf: &StagingBuffer,
    staging_img: &mut StagingImage,
    target: &OffscreenTarget,
    meta: ShmFrameMeta,
    readback: Option<vk::Buffer>,
) -> Result<(), String> {
    begin_one_time_cmd(device, cmd)?;
    let rect = ViewportRect {
        x: 0,
        y: 0,
        width: meta.width,
        height: meta.height,
    };
    upload_and_blit_cmds(
        device,
        cmd,
        staging_buf.buffer,
        staging_img,
        target.image,
        CopyFrameSpec::from_shm(meta),
        rect,
        false,
    );
    if let Some(rb_buf) = readback {
        cmd_barrier(
            device,
            cmd,
            target.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::TRANSFER_READ,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
        );
        cmd_copy_pixel_to_buffer(device, cmd, target.image, rb_buf);
    }
    end_cmd(device, cmd)
}

fn upload_for_sampling_cmds(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_buf: vk::Buffer,
    staging_img: &mut StagingImage,
    spec: CopyFrameSpec,
) {
    cmd_barrier(
        device,
        cmd,
        staging_img.image,
        staging_img.layout,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::AccessFlags::SHADER_READ | vk::AccessFlags::TRANSFER_READ,
        vk::AccessFlags::TRANSFER_WRITE,
        vk::PipelineStageFlags::FRAGMENT_SHADER | vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::TRANSFER,
    );
    cmd_copy_buffer_to_image(device, cmd, src_buf, staging_img.image, spec);
    cmd_barrier(
        device,
        cmd,
        staging_img.image,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        vk::AccessFlags::TRANSFER_WRITE,
        vk::AccessFlags::SHADER_READ,
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::FRAGMENT_SHADER,
    );
    staging_img.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
}

fn cmd_copy_image_2d(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_img: vk::Image,
    dst_img: vk::Image,
    width: u32,
    height: u32,
) {
    let sub = vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .mip_level(0)
        .base_array_layer(0)
        .layer_count(1);
    let region = vk::ImageCopy::default()
        .src_subresource(sub)
        .dst_subresource(sub)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        });
    // SAFETY: `src_img` (`GENERAL`) and `dst_img` (`TRANSFER_DST_OPTIMAL`) match extent.
    unsafe {
        device.cmd_copy_image(
            cmd,
            src_img,
            vk::ImageLayout::GENERAL,
            dst_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[region],
        );
    }
}

fn stage_dmabuf_for_sampling_cmds(
    device: &Device,
    cmd: vk::CommandBuffer,
    imported: &ImportedDmaBuf,
    staging_img: &mut StagingImage,
    spec: CopyFrameSpec,
) {
    imported.barrier(device, cmd, true);
    match imported.resource {
        ImportedDmaBufResource::Buffer { buffer, .. } => {
            upload_for_sampling_cmds(device, cmd, buffer, staging_img, spec);
        }
        ImportedDmaBufResource::Image { image, .. } => {
            cmd_barrier(
                device,
                cmd,
                staging_img.image,
                staging_img.layout,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::SHADER_READ | vk::AccessFlags::TRANSFER_READ,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::FRAGMENT_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
            );
            cmd_copy_image_2d(
                device,
                cmd,
                image,
                staging_img.image,
                spec.width,
                spec.height,
            );
            cmd_barrier(
                device,
                cmd,
                staging_img.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            );
            staging_img.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        }
    }
    imported.barrier(device, cmd, false);
}

fn finish_rotated_color_att(
    device: &Device,
    cmd: vk::CommandBuffer,
    target_img: vk::Image,
    toolbar: Option<ToolbarDraw<'_>>,
) {
    if let Some(mut tb) = toolbar {
        cmd_barrier(
            device,
            cmd,
            target_img,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::TRANSFER,
        );
        blit_toolbar_overlay(device, cmd, &mut tb, target_img);
        cmd_barrier(
            device,
            cmd,
            target_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::PRESENT_SRC_KHR,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::empty(),
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
        );
    } else {
        cmd_barrier(
            device,
            cmd,
            target_img,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::ImageLayout::PRESENT_SRC_KHR,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            vk::AccessFlags::empty(),
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "records staging upload barrier sequence and swapchain blit"
)]
fn upload_and_blit_cmds(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_buf: vk::Buffer,
    staging_img: &mut StagingImage,
    target_img: vk::Image,
    spec: CopyFrameSpec,
    rect: ViewportRect,
    flip_180: bool,
) {
    cmd_barrier(
        device,
        cmd,
        staging_img.image,
        staging_img.layout,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::AccessFlags::TRANSFER_READ,
        vk::AccessFlags::TRANSFER_WRITE,
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::TRANSFER,
    );
    cmd_copy_buffer_to_image(device, cmd, src_buf, staging_img.image, spec);
    cmd_barrier(
        device,
        cmd,
        staging_img.image,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        vk::AccessFlags::TRANSFER_WRITE,
        vk::AccessFlags::TRANSFER_READ,
        vk::PipelineStageFlags::TRANSFER,
        vk::PipelineStageFlags::TRANSFER,
    );
    staging_img.layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;

    cmd_barrier(
        device,
        cmd,
        target_img,
        vk::ImageLayout::UNDEFINED,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::AccessFlags::empty(),
        vk::AccessFlags::TRANSFER_WRITE,
        vk::PipelineStageFlags::TOP_OF_PIPE,
        vk::PipelineStageFlags::TRANSFER,
    );
    cmd_clear_black(device, cmd, target_img);
    if rect.width > 0 && rect.height > 0 {
        cmd_blit_rect(
            device,
            cmd,
            (staging_img.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL),
            target_img,
            spec,
            rect,
            flip_180,
        );
    }
}

fn begin_one_time_cmd(device: &Device, cmd: vk::CommandBuffer) -> Result<(), String> {
    // SAFETY: caller waited on associated fence before resetting `cmd`.
    unsafe { device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty()) }
        .map_err(|e| format!("reset_command_buffer failed: {e}"))?;
    let begin =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    // SAFETY: `cmd` was reset and `begin` outlives the call.
    unsafe { device.begin_command_buffer(cmd, &begin) }
        .map_err(|e| format!("begin_command_buffer failed: {e}"))
}

fn end_cmd(device: &Device, cmd: vk::CommandBuffer) -> Result<(), String> {
    // SAFETY: `cmd` is currently in recording state.
    unsafe { device.end_command_buffer(cmd) }.map_err(|e| format!("end_command_buffer failed: {e}"))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Vulkan pipeline barrier parameters"
)]
fn cmd_barrier(
    device: &Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
) {
    let range = vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1);
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(range);
    record_barriers(device, cmd, src_stage, dst_stage, &[], &[barrier]);
}

fn record_barriers(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
    buffers: &[vk::BufferMemoryBarrier<'_>],
    images: &[vk::ImageMemoryBarrier<'_>],
) {
    // SAFETY: `cmd` is recording and all referenced resources are live on `device`.
    unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            buffers,
            images,
        );
    }
}

fn cmd_copy_buffer_to_image(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_buf: vk::Buffer,
    dst_img: vk::Image,
    spec: CopyFrameSpec,
) {
    let row_texels = spec.bytes_per_row / 4;
    let region = vk::BufferImageCopy::default()
        .buffer_offset(spec.buffer_offset)
        .buffer_row_length(row_texels)
        .buffer_image_height(spec.height)
        .image_subresource(
            vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(0)
                .base_array_layer(0)
                .layer_count(1),
        )
        .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
        .image_extent(vk::Extent3D {
            width: spec.width,
            height: spec.height,
            depth: 1,
        });
    // SAFETY: `src_buf` holds `payload_bytes >= bytes_per_row * height` and `dst_img` matches extent.
    unsafe {
        device.cmd_copy_buffer_to_image(
            cmd,
            src_buf,
            dst_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[region],
        );
    }
}

fn cmd_copy_pixel_to_buffer(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_img: vk::Image,
    dst_buf: vk::Buffer,
) {
    let region = vk::BufferImageCopy::default()
        .buffer_offset(0)
        .buffer_row_length(0)
        .buffer_image_height(0)
        .image_subresource(
            vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(0)
                .base_array_layer(0)
                .layer_count(1),
        )
        .image_offset(vk::Offset3D { x: 8, y: 8, z: 0 })
        .image_extent(vk::Extent3D {
            width: 1,
            height: 1,
            depth: 1,
        });
    // SAFETY: `dst_buf` is >= 64 bytes and `src_img` is in `TRANSFER_SRC_OPTIMAL`.
    unsafe {
        device.cmd_copy_image_to_buffer(
            cmd,
            src_img,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            dst_buf,
            &[region],
        );
    }
}

fn cmd_clear_black(device: &Device, cmd: vk::CommandBuffer, img: vk::Image) {
    let clear = vk::ClearColorValue {
        float32: [0.0, 0.0, 0.0, 1.0],
    };
    let range = vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1);
    // SAFETY: `img` is in `TRANSFER_DST_OPTIMAL` on `device`.
    unsafe {
        device.cmd_clear_color_image(
            cmd,
            img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &clear,
            &[range],
        );
    }
}

fn cmd_blit_rect(
    device: &Device,
    cmd: vk::CommandBuffer,
    (src_img, src_layout): (vk::Image, vk::ImageLayout),
    dst_img: vk::Image,
    spec: CopyFrameSpec,
    rect: ViewportRect,
    flip_180: bool,
) {
    let src_w = i32::try_from(spec.width).unwrap_or(1);
    let src_h = i32::try_from(spec.height).unwrap_or(1);
    let dst_r = rect
        .x
        .saturating_add(i32::try_from(rect.width).unwrap_or(0));
    let dst_b = rect
        .y
        .saturating_add(i32::try_from(rect.height).unwrap_or(0));
    let dst_offsets = if flip_180 {
        [
            vk::Offset3D {
                x: dst_r,
                y: dst_b,
                z: 0,
            },
            vk::Offset3D {
                x: rect.x,
                y: rect.y,
                z: 1,
            },
        ]
    } else {
        [
            vk::Offset3D {
                x: rect.x,
                y: rect.y,
                z: 0,
            },
            vk::Offset3D {
                x: dst_r,
                y: dst_b,
                z: 1,
            },
        ]
    };
    let sub = vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .mip_level(0)
        .base_array_layer(0)
        .layer_count(1);
    let blit = vk::ImageBlit::default()
        .src_subresource(sub)
        .src_offsets([
            vk::Offset3D { x: 0, y: 0, z: 0 },
            vk::Offset3D {
                x: src_w,
                y: src_h,
                z: 1,
            },
        ])
        .dst_subresource(sub)
        .dst_offsets(dst_offsets);
    // SAFETY: `src_img` is readable in `src_layout` and `dst_img` is `TRANSFER_DST_OPTIMAL`.
    unsafe {
        device.cmd_blit_image(
            cmd,
            src_img,
            src_layout,
            dst_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[blit],
            vk::Filter::LINEAR,
        );
    }
}

fn acquire_next_image(
    swapchain_fn: &swapchain::Device,
    handle: vk::SwapchainKHR,
    semaphore: vk::Semaphore,
) -> Result<(u32, bool), vk::Result> {
    // SAFETY: `handle` is live and `semaphore` is unsignaled.
    unsafe { swapchain_fn.acquire_next_image(handle, u64::MAX, semaphore, vk::Fence::null()) }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Vulkan queue submit + present sync tuple"
)]
fn submit_and_present(
    device: &Device,
    swapchain_fn: &swapchain::Device,
    queue: vk::Queue,
    swapchain_handle: vk::SwapchainKHR,
    cmd: vk::CommandBuffer,
    wait_sem: vk::Semaphore,
    signal_sem: vk::Semaphore,
    fence: vk::Fence,
    image_index: u32,
) -> Result<(), String> {
    let wait_sems = [wait_sem];
    let wait_stages =
        [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::TRANSFER];
    let cmds = [cmd];
    let signal_sems = [signal_sem];
    let submit = vk::SubmitInfo::default()
        .wait_semaphores(&wait_sems)
        .wait_dst_stage_mask(&wait_stages)
        .command_buffers(&cmds)
        .signal_semaphores(&signal_sems);
    // SAFETY: sync primitives and command buffer are valid on `device`.
    unsafe { device.queue_submit(queue, &[submit], fence) }
        .map_err(|e| format!("queue_submit failed: {e}"))?;
    let swapchains = [swapchain_handle];
    let indices = [image_index];
    let present = vk::PresentInfoKHR::default()
        .wait_semaphores(&signal_sems)
        .swapchains(&swapchains)
        .image_indices(&indices);
    // SAFETY: `swapchain_handle` and `image_index` came from `acquire_next_image`.
    match unsafe { swapchain_fn.queue_present(queue, &present) } {
        Ok(_) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(()),
        Err(err) => Err(format!("queue_present failed: {err}")),
    }
}

fn submit_fence_only(
    device: &Device,
    queue: vk::Queue,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
) -> Result<(), String> {
    let cmds = [cmd];
    let submit = vk::SubmitInfo::default().command_buffers(&cmds);
    // SAFETY: `cmd` and `fence` are valid on `device`.
    unsafe { device.queue_submit(queue, &[submit], fence) }
        .map_err(|e| format!("queue_submit (offscreen) failed: {e}"))
}

fn wait_and_reset_fence(device: &Device, fence: vk::Fence) -> Result<(), String> {
    wait_for_fence(device, fence)?;
    reset_fence(device, fence)
}

fn reset_fence(device: &Device, fence: vk::Fence) -> Result<(), String> {
    // SAFETY: `fence` was just waited on and belongs to `device`.
    unsafe { device.reset_fences(&[fence]) }.map_err(|e| format!("reset_fences failed: {e}"))
}

fn wait_for_fence(device: &Device, fence: vk::Fence) -> Result<(), String> {
    // SAFETY: `fence` belongs to `device`.
    unsafe { device.wait_for_fences(&[fence], true, u64::MAX) }
        .map_err(|e| format!("wait_for_fences failed: {e}"))
}

fn device_wait_idle(device: &Device) -> Result<(), String> {
    // SAFETY: `device` has not yet been destroyed.
    unsafe { device.device_wait_idle() }.map_err(|e| format!("device_wait_idle failed: {e}"))
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "teardown must proceed to destroy Vulkan handles even if wait_idle returns device-lost"
)]
fn wait_idle_best_effort(device: &Device) {
    let _ = device_wait_idle(device);
}

fn cleanup_sync_and_device(
    device: &Device,
    sync: &SyncAndPool,
    surface_fn: &surface::Instance,
    surface_khr: vk::SurfaceKHR,
    instance: &Instance,
) {
    for &fence in &sync.fences {
        destroy_fence(device, fence);
    }
    for &sem in &sync.sems {
        destroy_semaphore(device, sem);
    }
    destroy_command_pool(device, sync.pool);
    destroy_device(device);
    destroy_surface_and_instance(surface_fn, surface_khr, instance);
}

fn destroy_staging_buffer(device: &Device, buf: &StagingBuffer) {
    // SAFETY: `buf.memory` is currently mapped.
    unsafe { device.unmap_memory(buf.memory) };
    // SAFETY: `buf.buffer` is no longer referenced by any active command buffer.
    unsafe { device.destroy_buffer(buf.buffer, None) };
    // SAFETY: `buf.memory` is unbound after `destroy_buffer`.
    unsafe { device.free_memory(buf.memory, None) };
}

fn destroy_staging_image(device: &Device, img: &StagingImage) {
    // SAFETY: `img.image` is idle.
    unsafe { device.destroy_image(img.image, None) };
    // SAFETY: `img.memory` is unbound after `destroy_image`.
    unsafe { device.free_memory(img.memory, None) };
}

fn destroy_offscreen_target(device: &Device, target: &OffscreenTarget) {
    // SAFETY: `target.image` is idle.
    unsafe { device.destroy_image(target.image, None) };
    // SAFETY: `target.memory` is unbound after `destroy_image`.
    unsafe { device.free_memory(target.memory, None) };
}

fn destroy_swapchain(device: &Device, swapchain_fn: &swapchain::Device, bundle: &SwapchainBundle) {
    for &sem in &bundle.render_finished {
        destroy_semaphore(device, sem);
    }
    // SAFETY: `bundle.handle` is idle and being destroyed before `surface` and `device`.
    unsafe { swapchain_fn.destroy_swapchain(bundle.handle, None) };
}

fn destroy_fence(device: &Device, fence: vk::Fence) {
    // SAFETY: `fence` is no longer waited/signaled.
    unsafe { device.destroy_fence(fence, None) };
}

fn destroy_semaphore(device: &Device, sem: vk::Semaphore) {
    // SAFETY: `sem` is idle.
    unsafe { device.destroy_semaphore(sem, None) };
}

fn destroy_command_pool(device: &Device, pool: vk::CommandPool) {
    // SAFETY: all command buffers in `pool` are idle.
    unsafe { device.destroy_command_pool(pool, None) };
}

fn destroy_device(device: &Device) {
    // SAFETY: all queues and child objects on `device` are destroyed.
    unsafe { device.destroy_device(None) };
}

fn destroy_instance(instance: &Instance) {
    // SAFETY: all physical/logical devices on `instance` are destroyed.
    unsafe { instance.destroy_instance(None) };
}

fn destroy_surface_and_instance(
    surface_fn: &surface::Instance,
    surf: vk::SurfaceKHR,
    instance: &Instance,
) {
    // SAFETY: `swapchain` on `surf` was already destroyed before calling cleanup.
    unsafe { surface_fn.destroy_surface(surf, None) };
    destroy_instance(instance);
}

fn destroy_imported_dmabuf(device: &Device, dmabuf: &ImportedDmaBuf) {
    match dmabuf.resource {
        ImportedDmaBufResource::Image { image, memory } => {
            // SAFETY: imported `image` is idle after `device_wait_idle`.
            unsafe { device.destroy_image(image, None) };
            // SAFETY: `memory` is unbound after `destroy_image`.
            unsafe { device.free_memory(memory, None) };
        }
        ImportedDmaBufResource::Buffer { buffer, memory } => {
            // SAFETY: imported `buffer` is idle after `device_wait_idle`.
            unsafe { device.destroy_buffer(buffer, None) };
            // SAFETY: `memory` is unbound after `destroy_buffer`.
            unsafe { device.free_memory(memory, None) };
        }
    }
}

fn import_dmabuf_resource(
    device: &Device,
    ext_fd: &external_memory_fd::Device,
    caps: DeviceExtCaps,
    handle: DmaBufHandle,
) -> Result<ImportedDmaBufResource, String> {
    let desc = handle.desc;
    if desc.width == 0 || desc.height == 0 || desc.stride < desc.width.saturating_mul(4) {
        return Err("invalid dma-buf frame geometry".to_owned());
    }
    let pf = PixelFormat::from_fourcc(desc.pixel_format)?;
    let vk_fmt = pixel_format_to_vk(pf);
    match desc.drm_modifier {
        DRM_FORMAT_MOD_LINEAR if caps.can_import_in_place_image() => {
            import_dmabuf_image(device, ext_fd, handle, vk_fmt)
        }
        DRM_FORMAT_MOD_INVALID if caps.can_import_copy_buffer() => {
            import_dmabuf_buffer(device, ext_fd, handle)
        }
        other => Err(format!("unsupported dma-buf modifier 0x{other:x}")),
    }
}

fn pick_import_memory_type(
    ext_fd: &external_memory_fd::Device,
    fd_raw: i32,
    req_bits: u32,
    preferred: u32,
) -> Result<u32, String> {
    let mut fd_props = vk::MemoryFdPropertiesKHR::default();
    // SAFETY: `fd_raw` is an open owned dma-buf FD and `ext_fd` is loaded on `device`.
    unsafe {
        ext_fd.get_memory_fd_properties(
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            fd_raw,
            &mut fd_props,
        )
    }
    .map_err(|e| format!("vkGetMemoryFdPropertiesKHR failed: {e}"))?;
    let bits = req_bits & fd_props.memory_type_bits;
    if bits == 0 {
        return Err(format!(
            "no compatible dma-buf memory type (req=0x{req_bits:x}, fd=0x{:x})",
            fd_props.memory_type_bits
        ));
    }
    if preferred < 32 && (bits & (1_u32 << preferred)) != 0 {
        Ok(preferred)
    } else {
        Ok(bits.trailing_zeros())
    }
}

fn close_failed_import_fd(raw_fd: i32) {
    // NVIDIA's Vulkan driver sometimes closes an imported dma-buf FD even when
    // `vkAllocateMemory` returns an error, triggering Rust's debug `OwnedFd`
    // double-close abort. Closing the raw FD best-effort avoids both leaking on
    // spec-compliant ICDs (Mesa) and aborting on NVIDIA.
    // SAFETY: `raw_fd` came from `OwnedFd::into_raw_fd()` immediately before `vkAllocateMemory`.
    if unsafe { libc::close(raw_fd) } != 0 {
        // Already closed by driver on failed import (`EBADF`) or closed best-effort.
    }
}

fn create_dmabuf_vk_image(
    device: &Device,
    desc: DmaBufFrameDesc,
    format: vk::Format,
) -> Result<vk::Image, String> {
    let layouts = [vk::SubresourceLayout {
        offset: desc.offset,
        size: 0,
        row_pitch: u64::from(desc.stride),
        array_pitch: 0,
        depth_pitch: 0,
    }];
    let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(DRM_FORMAT_MOD_LINEAR)
        .plane_layouts(&layouts);
    let mut external_info = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width: desc.width,
            height: desc.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut modifier_info)
        .push_next(&mut external_info);
    // SAFETY: `device` is alive and `VK_EXT_image_drm_format_modifier` is enabled.
    unsafe { device.create_image(&info, None) }
        .map_err(|e| format!("create_image (dma-buf) failed: {e}"))
}

fn import_dmabuf_image(
    device: &Device,
    ext_fd: &external_memory_fd::Device,
    handle: DmaBufHandle,
    format: vk::Format,
) -> Result<ImportedDmaBufResource, String> {
    let desc = handle.desc;
    let image = create_dmabuf_vk_image(device, desc, format)?;
    // SAFETY: `image` was just created on `device`.
    let req = unsafe { device.get_image_memory_requirements(image) };
    let mem_type = match pick_import_memory_type(
        ext_fd,
        handle.fd.as_raw_fd(),
        req.memory_type_bits,
        desc.memory_type,
    ) {
        Ok(mt) => mt,
        Err(err) => {
            // SAFETY: `image` failed setup before binding and has no GPU uses.
            unsafe { device.destroy_image(image, None) };
            return Err(err);
        }
    };
    let alloc_size = req.size.max(desc.size);
    let raw_fd = handle.fd.into_raw_fd();
    let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(raw_fd);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(alloc_size)
        .memory_type_index(mem_type)
        .push_next(&mut import_fd)
        .push_next(&mut dedicated);
    // SAFETY: `raw_fd` is an open dma-buf FD of compatible memory type `mem_type`.
    let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
        Ok(mem) => mem,
        Err(err) => {
            close_failed_import_fd(raw_fd);
            // SAFETY: `image` was never bound and has no GPU uses.
            unsafe { device.destroy_image(image, None) };
            return Err(format!("allocate_memory (dma-buf image) failed: {err}"));
        }
    };
    // SAFETY: `memory` was imported with compatible size/type for `image`.
    if let Err(err) = unsafe { device.bind_image_memory(image, memory, 0) } {
        // SAFETY: `image` failed binding and is idle.
        unsafe { device.destroy_image(image, None) };
        // SAFETY: `memory` is unbound.
        unsafe { device.free_memory(memory, None) };
        return Err(format!("bind_image_memory (dma-buf) failed: {err}"));
    }
    Ok(ImportedDmaBufResource::Image { image, memory })
}

fn import_dmabuf_buffer(
    device: &Device,
    ext_fd: &external_memory_fd::Device,
    handle: DmaBufHandle,
) -> Result<ImportedDmaBufResource, String> {
    let desc = handle.desc;
    let min_buf = u64::from(desc.stride)
        .saturating_mul(u64::from(desc.height))
        .saturating_add(desc.offset);
    let buf_size = desc.size.max(min_buf).max(64);
    let mut external_info = vk::ExternalMemoryBufferCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::BufferCreateInfo::default()
        .size(buf_size)
        .usage(vk::BufferUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .push_next(&mut external_info);
    // SAFETY: `device` is alive and `VK_EXT_external_memory_dma_buf` is enabled.
    let buffer = unsafe { device.create_buffer(&info, None) }
        .map_err(|e| format!("create_buffer (dma-buf) failed: {e}"))?;
    // SAFETY: `buffer` was created on `device`.
    let req = unsafe { device.get_buffer_memory_requirements(buffer) };
    let mem_type = match pick_import_memory_type(
        ext_fd,
        handle.fd.as_raw_fd(),
        req.memory_type_bits,
        desc.memory_type,
    ) {
        Ok(mt) => mt,
        Err(err) => {
            // SAFETY: `buffer` was not bound and has no GPU uses.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err(err);
        }
    };
    let alloc_size = req.size.max(buf_size);
    let raw_fd = handle.fd.into_raw_fd();
    let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(raw_fd);
    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(alloc_size)
        .memory_type_index(mem_type)
        .push_next(&mut import_fd);
    // SAFETY: `raw_fd` is an open dma-buf FD compatible with `buffer` requirements.
    let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
        Ok(mem) => mem,
        Err(err) => {
            close_failed_import_fd(raw_fd);
            // SAFETY: `buffer` was never bound and has no GPU uses.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err(format!("allocate_memory (dma-buf buffer) failed: {err}"));
        }
    };
    // SAFETY: `memory` was imported with size/type matching `buffer`.
    if let Err(err) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
        // SAFETY: `buffer` failed binding and is idle.
        unsafe { device.destroy_buffer(buffer, None) };
        // SAFETY: `memory` is unbound.
        unsafe { device.free_memory(memory, None) };
        return Err(format!("bind_buffer_memory (dma-buf) failed: {err}"));
    }
    Ok(ImportedDmaBufResource::Buffer { buffer, memory })
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use super::*;

    pub(crate) struct TestVulkanCtx {
        entry: Entry,
        instance: Instance,
        physical: vk::PhysicalDevice,
        pub(crate) device: Device,
        queue: vk::Queue,
        cmd_pool: vk::CommandPool,
        cmd: vk::CommandBuffer,
        fence: vk::Fence,
    }

    impl TestVulkanCtx {
        pub(crate) fn destroy(self) {
            wait_idle_best_effort(&self.device);
            destroy_fence(&self.device, self.fence);
            destroy_command_pool(&self.device, self.cmd_pool);
            destroy_device(&self.device);
            destroy_instance(&self.instance);
            drop(self.entry);
        }
    }

    pub(crate) struct TestImage {
        pub(crate) image: vk::Image,
        memory: vk::DeviceMemory,
    }

    pub(crate) struct TestBuffer {
        pub(crate) buffer: vk::Buffer,
        memory: vk::DeviceMemory,
        mapped: NonNull<u8>,
    }

    pub(crate) fn open_test_vulkan(backend: ViewerBackend) -> Result<TestVulkanCtx, String> {
        let entry = load_entry()?;
        let instance = create_instance(&entry, &[])?;
        let sel = match select_physical_device(&instance, None, backend) {
            Ok(s) => s,
            Err(e) => {
                destroy_instance(&instance);
                return Err(e);
            }
        };
        let (device, queue, _, _) =
            create_device_and_queue(&instance, sel.physical, sel.queue_family, false)?;
        let sync = create_sync_and_pool(&device, sel.queue_family)?;
        for &sem in &sync.sems {
            destroy_semaphore(&device, sem);
        }
        destroy_fence(&device, sync.fences[1]);
        Ok(TestVulkanCtx {
            entry,
            instance,
            physical: sel.physical,
            device,
            queue,
            cmd_pool: sync.pool,
            cmd: sync.cmds[0],
            fence: sync.fences[0],
        })
    }

    pub(crate) fn alloc_test_image(
        ctx: &TestVulkanCtx,
        width: u32,
        height: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> TestImage {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: `ctx.device` is live and `info` has valid positive dimensions.
        let image = unsafe { ctx.device.create_image(&info, None) }.expect("create_image");
        let memory = alloc_and_bind_device_image(&ctx.instance, &ctx.device, ctx.physical, image)
            .expect("alloc_and_bind_device_image");
        TestImage { image, memory }
    }

    pub(crate) fn destroy_test_image(ctx: &TestVulkanCtx, img: &TestImage) {
        // SAFETY: `img.image` is idle on `ctx.device`.
        unsafe { ctx.device.destroy_image(img.image, None) };
        // SAFETY: `img.memory` is unbound.
        unsafe { ctx.device.free_memory(img.memory, None) };
    }

    pub(crate) fn create_test_buffer(
        ctx: &TestVulkanCtx,
        size: usize,
        usage: vk::BufferUsageFlags,
        init: &[u8],
    ) -> TestBuffer {
        let sb = create_staging_buffer(&ctx.instance, &ctx.device, ctx.physical, size, usage)
            .expect("create_staging_buffer");
        if !init.is_empty() {
            copy_slice_to_mapped(&sb, init).expect("copy_slice_to_mapped");
        }
        TestBuffer {
            buffer: sb.buffer,
            memory: sb.memory,
            mapped: sb.mapped,
        }
    }

    pub(crate) fn destroy_test_buffer(ctx: &TestVulkanCtx, buf: &TestBuffer) {
        // SAFETY: `buf.memory` is currently mapped.
        unsafe { ctx.device.unmap_memory(buf.memory) };
        // SAFETY: `buf.buffer` is idle on `ctx.device`.
        unsafe { ctx.device.destroy_buffer(buf.buffer, None) };
        // SAFETY: `buf.memory` is unbound.
        unsafe { ctx.device.free_memory(buf.memory, None) };
    }

    pub(crate) fn submit_and_wait_test_cmd<F: FnOnce(vk::CommandBuffer)>(
        ctx: &TestVulkanCtx,
        f: F,
    ) {
        wait_and_reset_fence(&ctx.device, ctx.fence).expect("reset fence");
        begin_one_time_cmd(&ctx.device, ctx.cmd).expect("begin");
        f(ctx.cmd);
        end_cmd(&ctx.device, ctx.cmd).expect("end");
        submit_fence_only(&ctx.device, ctx.queue, ctx.cmd, ctx.fence).expect("submit");
        wait_for_fence(&ctx.device, ctx.fence).expect("wait fence");
    }

    pub(crate) fn upload_test_image(
        ctx: &TestVulkanCtx,
        src_buf: vk::Buffer,
        dst_img: vk::Image,
        w: u32,
        h: u32,
    ) {
        submit_and_wait_test_cmd(ctx, |cmd| {
            cmd_barrier(
                &ctx.device,
                cmd,
                dst_img,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
            );
            cmd_copy_buffer_to_image(
                &ctx.device,
                cmd,
                src_buf,
                dst_img,
                CopyFrameSpec {
                    width: w,
                    height: h,
                    bytes_per_row: w * 4,
                    buffer_offset: 0,
                },
            );
        });
    }

    pub(crate) fn cmd_test_barrier(
        ctx: &TestVulkanCtx,
        img: vk::Image,
        old_layout: vk::ImageLayout,
        new_layout: vk::ImageLayout,
    ) {
        submit_and_wait_test_cmd(ctx, |cmd| {
            cmd_barrier(
                &ctx.device,
                cmd,
                img,
                old_layout,
                new_layout,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            );
        });
    }

    pub(crate) fn readback_test_image(
        ctx: &TestVulkanCtx,
        src_img: vk::Image,
        w: u32,
        h: u32,
    ) -> Vec<u8> {
        let len = usize::try_from(w * h * 4).unwrap_or(0);
        let rb = create_test_buffer(ctx, len.max(64), vk::BufferUsageFlags::TRANSFER_DST, &[]);
        submit_and_wait_test_cmd(ctx, |cmd| {
            cmd_barrier(
                &ctx.device,
                cmd,
                src_img,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER,
            );
            let region = vk::BufferImageCopy::default()
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .layer_count(1),
                )
                .image_extent(vk::Extent3D {
                    width: w,
                    height: h,
                    depth: 1,
                });
            // SAFETY: `rb.buffer` has at least `len` bytes and `src_img` is `TRANSFER_SRC_OPTIMAL`.
            unsafe {
                ctx.device.cmd_copy_image_to_buffer(
                    cmd,
                    src_img,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    rb.buffer,
                    &[region],
                );
            }
        });
        // SAFETY: `rb.mapped` is host-coherent and readable for `len` bytes after `wait_for_fence`.
        let out = unsafe { std::slice::from_raw_parts(rb.mapped.as_ptr(), len) }.to_vec();
        destroy_test_buffer(ctx, &rb);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, OwnedFd};

    fn release_export(ctx: &TestDevice<'_>, cmd: vk::CommandBuffer, buffer: vk::Buffer) {
        let Some(family) = ctx.caps.foreign_transfer_family else {
            return;
        };
        let barrier = vk::BufferMemoryBarrier::default()
            .src_queue_family_index(family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .buffer(buffer)
            .size(vk::WHOLE_SIZE);
        record_barriers(
            ctx.device,
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            &[barrier],
            &[],
        );
    }

    fn fill_and_export_dmabuf_fd(
        ctx: &TestDevice<'_>,
        dst_buf: vk::Buffer,
        mem: vk::DeviceMemory,
        size: u64,
        mem_type: u32,
        pixel: [u8; 4],
    ) -> Result<DmaBufHandle, String> {
        let device = ctx.device;
        let pixels = build_padded_test_frame(16, 16, 64, pixel);
        let staging = create_staging_buffer(
            ctx.instance,
            device,
            ctx.selected.physical,
            pixels.len(),
            vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        copy_slice_to_mapped(&staging, &pixels)?;
        let sync = create_sync_and_pool(device, ctx.selected.queue_family)?;
        begin_one_time_cmd(device, sync.cmds[0])?;
        let copy = vk::BufferCopy::default().size(u64::try_from(pixels.len()).unwrap_or(4096));
        // SAFETY: `staging.buffer` and `dst_buf` are valid buffers >= `copy.size`.
        unsafe { device.cmd_copy_buffer(sync.cmds[0], staging.buffer, dst_buf, &[copy]) };
        release_export(ctx, sync.cmds[0], dst_buf);
        end_cmd(device, sync.cmds[0])?;
        wait_and_reset_fence(device, sync.fences[0])?;
        submit_fence_only(device, ctx.queue, sync.cmds[0], sync.fences[0])?;
        wait_for_fence(device, sync.fences[0])?;
        destroy_staging_buffer(device, &staging);
        for &f in &sync.fences {
            destroy_fence(device, f);
        }
        for &s in &sync.sems {
            destroy_semaphore(device, s);
        }
        destroy_command_pool(device, sync.pool);

        let get_info = vk::MemoryGetFdInfoKHR::default()
            .memory(mem)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        // SAFETY: `mem` was allocated with `ExportMemoryAllocateInfo(DMA_BUF_EXT)`.
        let raw_fd = unsafe { ctx.ext.get_memory_fd(&get_info) }
            .map_err(|e| format!("get_memory_fd: {e}"))?;
        // SAFETY: `raw_fd` was returned by `vkGetMemoryFdKHR`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let (dev, ino) = crate::dmabuf::stat_fd_dev_ino(&fd)?;
        let desc = DmaBufFrameDesc {
            seq: 1,
            canvas_id: 1,
            width: 16,
            height: 16,
            stride: 64,
            pixel_format: 0x4247_5241,
            offset: 0,
            size,
            drm_modifier: DRM_FORMAT_MOD_INVALID,
            memory_type: mem_type,
            has_fd: 1,
        };
        Ok(DmaBufHandle {
            stream_id: 1,
            desc,
            fd,
            dev,
            ino,
        })
    }

    fn export_test_dmabuf_buffer(
        ctx: &TestDevice<'_>,
        pixel: [u8; 4],
    ) -> Result<TestExport, String> {
        let device = ctx.device;
        let mut ext_buf = vk::ExternalMemoryBufferCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let size = 65_536_u64;
        let binfo = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut ext_buf);
        // SAFETY: `device` is alive and supports external dma-buf buffers.
        let buf = unsafe { device.create_buffer(&binfo, None) }
            .map_err(|e| format!("create export buffer: {e}"))?;
        // SAFETY: `buf` belongs to `device`.
        let req = unsafe { device.get_buffer_memory_requirements(buf) };
        let mem_type = find_memory_type(
            ctx.instance,
            ctx.selected.physical,
            req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        let mut export_alloc = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buf);
        let ainfo = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size.max(size))
            .memory_type_index(mem_type)
            .push_next(&mut export_alloc)
            .push_next(&mut dedicated);
        // SAFETY: `mem_type` is device-local and exportable.
        let mem = unsafe { device.allocate_memory(&ainfo, None) }
            .map_err(|e| format!("alloc export buffer: {e}"))?;
        // SAFETY: `buf` and `mem` are unbound and compatible.
        unsafe { device.bind_buffer_memory(buf, mem, 0) }
            .map_err(|e| format!("bind export buffer: {e}"))?;
        let handle = fill_and_export_dmabuf_fd(ctx, buf, mem, req.size.max(size), mem_type, pixel)?;
        Ok((buf, mem, handle))
    }

    struct TestDevice<'a> {
        instance: &'a Instance,
        selected: &'a SelectedDevice,
        device: &'a Device,
        queue: vk::Queue,
        ext: &'a external_memory_fd::Device,
        caps: DeviceExtCaps,
    }

    fn verify_imported_dmabuf_blit(
        ctx: &TestDevice<'_>,
        entry: &mut ImportedDmaBuf,
        desc: DmaBufFrameDesc,
        expected: [u8; 4],
    ) {
        let (instance, physical) = (ctx.instance, ctx.selected.physical);
        let (imp_dev, imp_q) = (ctx.device, ctx.queue);
        let queue_family = ctx.selected.queue_family;
        let mut simg = create_staging_image(
            instance,
            imp_dev,
            physical,
            desc.width,
            desc.height,
            vk::Format::B8G8R8A8_UNORM,
        )
        .unwrap();
        let target = create_offscreen_target(
            instance,
            imp_dev,
            physical,
            desc.width,
            desc.height,
            vk::Format::B8G8R8A8_UNORM,
        )
        .unwrap();
        let rb = create_staging_buffer(
            instance,
            imp_dev,
            physical,
            64,
            vk::BufferUsageFlags::TRANSFER_DST,
        )
        .unwrap();
        let sync = create_sync_and_pool(imp_dev, queue_family).unwrap();
        let spec = CopyFrameSpec::from_dmabuf(desc);
        let rect = ViewportRect {
            x: 0,
            y: 0,
            width: desc.width,
            height: desc.height,
        };
        begin_one_time_cmd(imp_dev, sync.cmds[0]).unwrap();
        blit_imported_cmds(
            imp_dev,
            sync.cmds[0],
            entry,
            Some(&mut simg),
            target.image,
            spec,
            rect,
        )
        .unwrap();
        submit_pixel_readback(imp_dev, imp_q, &sync, &target, &rb);
        entry.initialized = true;
        assert_eq!(read_first_pixel(&rb).unwrap(), expected);
        cleanup_test_dmabuf_resources(imp_dev, &rb, &target, &simg, &sync);
    }

    fn submit_pixel_readback(
        imp_dev: &Device,
        imp_q: vk::Queue,
        sync: &SyncAndPool,
        target: &OffscreenTarget,
        rb: &StagingBuffer,
    ) {
        cmd_barrier(
            imp_dev,
            sync.cmds[0],
            target.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::TRANSFER_READ,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
        );
        cmd_copy_pixel_to_buffer(imp_dev, sync.cmds[0], target.image, rb.buffer);
        end_cmd(imp_dev, sync.cmds[0]).unwrap();
        wait_and_reset_fence(imp_dev, sync.fences[0]).unwrap();
        submit_fence_only(imp_dev, imp_q, sync.cmds[0], sync.fences[0]).unwrap();
        wait_for_fence(imp_dev, sync.fences[0]).unwrap();
    }

    fn cleanup_test_dmabuf_resources(
        imp_dev: &Device,
        rb: &StagingBuffer,
        target: &OffscreenTarget,
        simg: &StagingImage,
        sync: &SyncAndPool,
    ) {
        destroy_staging_buffer(imp_dev, rb);
        destroy_offscreen_target(imp_dev, target);
        destroy_staging_image(imp_dev, simg);
        for &f in &sync.fences {
            destroy_fence(imp_dev, f);
        }
        for &s in &sync.sems {
            destroy_semaphore(imp_dev, s);
        }
        destroy_command_pool(imp_dev, sync.pool);
    }

    type TestExport = (vk::Buffer, vk::DeviceMemory, DmaBufHandle);

    const COLORS: [[u8; 4]; 3] = [BENCH_PIXEL_BGRA, [3, 128, 94, 255], [172, 68, 5, 255]];

    fn exercise_import_cache(ctx: &TestDevice<'_>, exports: &[TestExport; 3]) {
        let mut cache = DmaBufCache::default();
        let mut imports = 0;
        // Touch A last so C must evict B. Cropping to 12 columns invalidates both.
        let frames = [
            (0, 16, 1),
            (1, 16, 2),
            (0, 16, 2),
            (1, 16, 2),
            (0, 16, 2),
            (1, 16, 2),
            (0, 16, 2),
            (2, 16, 3),
            (0, 16, 3),
            (1, 16, 4),
            (1, 12, 5),
            (0, 12, 6),
            (1, 12, 6),
            (1, 12, 7),
            (0, 12, 8),
        ];
        for (index, (slot, width, expected)) in frames.into_iter().enumerate() {
            let source = &exports[slot].2;
            let desc = DmaBufFrameDesc {
                seq: u64::try_from(index + 1).unwrap(),
                canvas_id: u64::try_from(slot + 1).unwrap(),
                width,
                ..source.desc
            };
            let handle = DmaBufHandle {
                // Reconnect after both cropped canvases are cached.
                stream_id: if index < 13 { 1 } else { 2 },
                desc,
                fd: source.fd.try_clone().unwrap(),
                dev: source.dev,
                ino: source.ino,
            };
            let key = DmaBufCacheKey::from_handle(&handle);
            cache
                .ensure(ctx.device, key, ctx.caps.foreign_transfer_family, || {
                    imports += 1;
                    import_dmabuf_resource(ctx.device, ctx.ext, ctx.caps, handle)
                })
                .unwrap();
            assert_eq!(imports, expected);
            let entry = cache.recent.as_mut().unwrap();
            assert_eq!(entry.key, key);
            verify_imported_dmabuf_blit(ctx, entry, desc, COLORS[slot]);
            if matches!(index, 10 | 13) {
                assert!(cache.older.is_none());
            }
        }
        cache.clear(ctx.device).unwrap();
        assert!(cache.recent.is_none() && cache.older.is_none());
    }

    #[test]
    fn hardware_dmabuf_alternation_lru_and_resize_preserve_pixels() {
        let Ok(entry) = load_entry() else { return };
        let instance = create_instance(&entry, &[]).unwrap();
        let Ok(sel) = select_physical_device(&instance, None, ViewerBackend::Hardware) else {
            destroy_instance(&instance);
            return;
        };
        let (_, caps) = enumerate_device_exts(&instance, sel.physical).unwrap();
        if !caps.can_import_copy_buffer() {
            destroy_instance(&instance);
            return;
        }
        let create =
            || create_device_and_queue(&instance, sel.physical, sel.queue_family, false).unwrap();
        let (exp_dev, exp_q, exp_ext, exp_caps) = create();
        let producer = TestDevice {
            instance: &instance,
            selected: &sel,
            device: &exp_dev,
            queue: exp_q,
            ext: &exp_ext.unwrap(),
            caps: exp_caps,
        };
        let (imp_dev, imp_q, imp_ext, imp_caps) = create();
        let ctx = TestDevice {
            instance: &instance,
            selected: &sel,
            device: &imp_dev,
            queue: imp_q,
            ext: &imp_ext.unwrap(),
            caps: imp_caps,
        };
        eprintln!(
            "Testing dma-buf cache on {} with {imp_caps:?}",
            sel.summary.name
        );
        let exports = COLORS.map(|color| export_test_dmabuf_buffer(&producer, color).unwrap());
        exercise_import_cache(&ctx, &exports);
        for (exp_buf, exp_mem, _) in exports {
            // SAFETY: the export copy and all imports finished before cleanup.
            unsafe { exp_dev.destroy_buffer(exp_buf, None) };
            // SAFETY: the export buffer was destroyed above.
            unsafe { exp_dev.free_memory(exp_mem, None) };
        }
        destroy_device(&imp_dev);
        destroy_device(&exp_dev);
        destroy_instance(&instance);
    }

    #[test]
    fn cache_distinguishes_reused_inodes_and_tracks_layout_per_canvas() {
        let key = DmaBufCacheKey {
            stream_id: 1,
            canvas_id: 1,
            dev: 4,
            ino: 5,
            width: 16,
            height: 16,
            stride: 64,
            pixel_format: 0x4247_5241,
            offset: 0,
            size: 4096,
            drm_modifier: DRM_FORMAT_MOD_LINEAR,
        };
        let other = DmaBufCacheKey {
            canvas_id: 2,
            ..key
        };
        let entry = |key, initialized, graphics_family| ImportedDmaBuf {
            key,
            resource: ImportedDmaBufResource::Image {
                image: vk::Image::null(),
                memory: vk::DeviceMemory::null(),
            },
            initialized,
            graphics_family,
        };
        let mut cache = DmaBufCache {
            recent: Some(entry(other, true, None)),
            older: Some(entry(key, false, Some(3))),
        };
        assert!(cache.promote(key));
        let a = cache.recent.as_ref().unwrap();
        assert_eq!(a.families(true), (vk::QUEUE_FAMILY_FOREIGN_EXT, 3));
        assert_eq!(a.families(false), (3, vk::QUEUE_FAMILY_FOREIGN_EXT));
        assert!(a.old_layout(true) == vk::ImageLayout::UNDEFINED);
        assert!(a.old_layout(false) == vk::ImageLayout::GENERAL);
        assert!(cache.promote(other));
        let b = cache.recent.as_ref().unwrap();
        assert!(b.old_layout(true) == vk::ImageLayout::GENERAL);
        assert_eq!(
            b.families(true),
            (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)
        );
        for changed in [
            DmaBufCacheKey {
                stream_id: 2,
                ..key
            },
            DmaBufCacheKey {
                drm_modifier: DRM_FORMAT_MOD_INVALID,
                ..key
            },
            DmaBufCacheKey {
                pixel_format: 0x5247_4241,
                ..key
            },
            DmaBufCacheKey { stride: 128, ..key },
            DmaBufCacheKey { height: 12, ..key },
        ] {
            assert!(!key.compatible(changed));
            assert!(!cache.promote(changed));
        }
    }

    #[test]
    fn headless_vulkan_bench_blits_padded_bgra_frame_on_available_icd() {
        let Ok(report) = run_headless_benchmark(ViewerBackend::Auto, 4) else {
            return;
        };
        assert_eq!(report.frames, 4);
        assert_eq!(report.width, BENCH_FRAME_W);
        assert_eq!(report.height, BENCH_FRAME_H);
        assert_eq!(report.bytes_per_row, BENCH_FRAME_BPR);
        assert!(report.readback_verified);
        assert_eq!(report.frame1_pixel_bgra, BENCH_PIXEL_BGRA);
        assert!(report.fps > 0.0);
    }
}
