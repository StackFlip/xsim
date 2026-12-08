//! Pure `ash` Vulkan swapchain presenter and host-visible staging uploader.

use std::ffi::CStr;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Instant;

use ash::khr::{surface, swapchain};
use ash::{Device, Entry, Instance, vk};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use serde::{Deserialize, Serialize};
use winit::window::Window;

use crate::ShmFrameMeta;
use crate::config::{SwapchainPresentMode, ViewerBackend, ViewportRect};
use crate::shm::PixelFormat;

const MAX_IN_FLIGHT: usize = 2;
const BENCH_FRAME_W: u32 = 1170;
const BENCH_FRAME_H: u32 = 2532;
const BENCH_FRAME_BPR: u32 = 4864;
const BENCH_PIXEL_BGRA: [u8; 4] = [0x44, 0x88, 0xCC, 0xFF];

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
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    cmd_buffers: [vk::CommandBuffer; MAX_IN_FLIGHT],
    image_available: [vk::Semaphore; MAX_IN_FLIGHT],
    in_flight: [vk::Fence; MAX_IN_FLIGHT],
    swapchain: Option<SwapchainBundle>,
    staging_buf: Option<StagingBuffer>,
    staging_img: Option<StagingImage>,
    frame_slot: usize,
    _window: Arc<Window>,
    #[expect(
        dead_code,
        reason = "keeps libvulkan.so.1 loaded until Instance, Device, and Surface finish dropping"
    )]
    entry: Entry,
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
        let (device, queue) = match create_device_and_queue(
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
        let mut presenter = Self {
            adapter: selected.summary,
            effective_present_mode: present_mode,
            instance,
            surface_fn,
            surface: surface_khr,
            physical: selected.physical,
            device,
            swapchain_fn,
            queue,
            cmd_pool: sync.pool,
            cmd_buffers: sync.cmds,
            image_available: sync.sems,
            in_flight: sync.fences,
            swapchain: None,
            staging_buf: None,
            staging_img: None,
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
        self.ensure_staging(meta, pixels)?;
        let Some(bundle) = &self.swapchain else {
            return Ok(None);
        };
        let slot = self.frame_slot % MAX_IN_FLIGHT;
        let fence = slice_get(&self.in_flight, slot, "in_flight")?;
        wait_and_reset_fence(&self.device, fence)?;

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

        let target_w = bundle.extent.width;
        let target_h = bundle.extent.height;
        let idx_us = usize::try_from(img_index).unwrap_or(0);
        let target_img = slice_get(&bundle.images, idx_us, "swapchain image")?;
        let render_done = slice_get(&bundle.render_finished, idx_us, "render_finished")?;
        let bundle_handle = bundle.handle;
        let rect = ViewportRect::fit_aspect(target_w, target_h, meta.width, meta.height);
        let cmd = slice_get(&self.cmd_buffers, slot, "cmd_buffer")?;
        record_swapchain_blit(
            &self.device,
            cmd,
            self.staging_buf.as_ref(),
            self.staging_img.as_mut(),
            target_img,
            meta,
            rect,
        )?;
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
        Ok(Some(rect))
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
        let Some(bundle) = &self.swapchain else {
            return Ok(());
        };
        let slot = self.frame_slot % MAX_IN_FLIGHT;
        let fence = slice_get(&self.in_flight, slot, "in_flight")?;
        wait_and_reset_fence(&self.device, fence)?;

        let img_avail = slice_get(&self.image_available, slot, "image_available")?;
        let (img_index, _) = match acquire_next_image(&self.swapchain_fn, bundle.handle, img_avail)
        {
            Ok(pair) => pair,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.recreate_swapchain(win_w, win_h, requested)?;
                return Ok(());
            }
            Err(err) => return Err(format!("acquire_next_image failed: {err}")),
        };
        let idx_us = usize::try_from(img_index).unwrap_or(0);
        let target_img = slice_get(&bundle.images, idx_us, "swapchain image")?;
        let cmd = slice_get(&self.cmd_buffers, slot, "cmd_buffer")?;
        record_clear_only(&self.device, cmd, target_img)?;
        let render_done = slice_get(&bundle.render_finished, idx_us, "render_finished")?;
        submit_and_present(
            &self.device,
            &self.swapchain_fn,
            self.queue,
            bundle.handle,
            cmd,
            img_avail,
            render_done,
            fence,
            img_index,
        )?;
        self.frame_slot = self.frame_slot.saturating_add(1);
        Ok(())
    }

    fn ensure_staging(&mut self, meta: ShmFrameMeta, pixels: &[u8]) -> Result<(), String> {
        let need_buf = self
            .staging_buf
            .as_ref()
            .is_none_or(|buf| buf.capacity < meta.payload_bytes);
        if need_buf {
            if let Some(old) = self.staging_buf.take() {
                destroy_staging_buffer(&self.device, &old);
            }
            self.staging_buf = Some(create_staging_buffer(
                &self.instance,
                &self.device,
                self.physical,
                meta.payload_bytes,
                vk::BufferUsageFlags::TRANSFER_SRC,
            )?);
        }
        if let Some(buf) = &self.staging_buf {
            copy_slice_to_mapped(buf, pixels)?;
        }

        let src_fmt = pixel_format_to_vk(meta.pixel_format);
        let need_img = self.staging_img.as_ref().is_none_or(|img| {
            img.width != meta.width || img.height != meta.height || img.format != src_fmt
        });
        if need_img {
            if let Some(old) = self.staging_img.take() {
                destroy_staging_image(&self.device, &old);
            }
            self.staging_img = Some(create_staging_image(
                &self.instance,
                &self.device,
                self.physical,
                meta.width,
                meta.height,
                src_fmt,
            )?);
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        wait_idle_best_effort(&self.device);
        if let Some(buf) = self.staging_buf.take() {
            destroy_staging_buffer(&self.device, &buf);
        }
        if let Some(img) = self.staging_img.take() {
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
    let (device, queue) =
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

fn create_instance(entry: &Entry, extra_exts: &[*const i8]) -> Result<Instance, String> {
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

fn cstr_bytes_to_string(buf: &[i8]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b.cast_unsigned())
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn has_swapchain_extension(
    instance: &Instance,
    physical: vk::PhysicalDevice,
) -> Result<bool, String> {
    // SAFETY: `physical` is a valid device handle from `instance`.
    let exts = unsafe { instance.enumerate_device_extension_properties(physical) }
        .map_err(|e| format!("enumerate_device_extension_properties failed: {e}"))?;
    let target = swapchain::NAME;
    for ext in &exts {
        let len = ext.extension_name.iter().position(|&c| c == 0).unwrap_or(0);
        if let Some(raw) = ext.extension_name.get(..=len) {
            let bytes: Vec<u8> = raw.iter().map(|&c| c.cast_unsigned()).collect();
            if CStr::from_bytes_with_nul(&bytes).is_ok_and(|cstr| cstr == target) {
                return Ok(true);
            }
        }
    }
    Ok(false)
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
) -> Result<(Device, vk::Queue), String> {
    let priorities = [1.0_f32];
    let queue_info = vk::DeviceQueueCreateInfo::default()
        .queue_family_index(queue_family)
        .queue_priorities(&priorities);
    let queue_infos = [queue_info];
    let ext_ptrs = [swapchain::NAME.as_ptr()];
    let enabled_exts: &[*const i8] = if enable_swapchain { &ext_ptrs } else { &[] };
    let info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queue_infos)
        .enabled_extension_names(enabled_exts);
    // SAFETY: `physical` is valid and `info` pointers outlive `create_device`.
    let device = unsafe { instance.create_device(physical, &info, None) }
        .map_err(|e| format!("vkCreateDevice failed: {e}"))?;
    // SAFETY: `queue_family` and index `0` were requested in `queue_infos`.
    let queue = unsafe { device.get_device_queue(queue_family, 0) };
    Ok((device, queue))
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
        .contains(vk::ImageUsageFlags::TRANSFER_DST)
    {
        return Err("swapchain does not support TRANSFER_DST image usage".to_owned());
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
        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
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
        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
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

fn record_swapchain_blit(
    device: &Device,
    cmd: vk::CommandBuffer,
    staging_buf: Option<&StagingBuffer>,
    staging_img: Option<&mut StagingImage>,
    target_img: vk::Image,
    meta: ShmFrameMeta,
    rect: ViewportRect,
) -> Result<(), String> {
    let Some(sbuf) = staging_buf else {
        return Err("missing staging buffer".to_owned());
    };
    let Some(simg) = staging_img else {
        return Err("missing staging image".to_owned());
    };
    begin_one_time_cmd(device, cmd)?;
    upload_and_blit_cmds(device, cmd, sbuf.buffer, simg, target_img, meta, rect);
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

fn record_clear_only(
    device: &Device,
    cmd: vk::CommandBuffer,
    target_img: vk::Image,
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
        meta,
        rect,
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

fn upload_and_blit_cmds(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_buf: vk::Buffer,
    staging_img: &mut StagingImage,
    target_img: vk::Image,
    meta: ShmFrameMeta,
    rect: ViewportRect,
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
    cmd_copy_buffer_to_image(device, cmd, src_buf, staging_img.image, meta);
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
        cmd_blit_rect(device, cmd, staging_img.image, target_img, meta, rect);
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
    // SAFETY: `cmd` is recording and `image` is alive on `device`.
    unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        );
    }
}

fn cmd_copy_buffer_to_image(
    device: &Device,
    cmd: vk::CommandBuffer,
    src_buf: vk::Buffer,
    dst_img: vk::Image,
    meta: ShmFrameMeta,
) {
    let row_texels = meta.bytes_per_row / 4;
    let region = vk::BufferImageCopy::default()
        .buffer_offset(0)
        .buffer_row_length(row_texels)
        .buffer_image_height(meta.height)
        .image_subresource(
            vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(0)
                .base_array_layer(0)
                .layer_count(1),
        )
        .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
        .image_extent(vk::Extent3D {
            width: meta.width,
            height: meta.height,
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
    src_img: vk::Image,
    dst_img: vk::Image,
    meta: ShmFrameMeta,
    rect: ViewportRect,
) {
    let src_w = i32::try_from(meta.width).unwrap_or(1);
    let src_h = i32::try_from(meta.height).unwrap_or(1);
    let dst_r = rect
        .x
        .saturating_add(i32::try_from(rect.width).unwrap_or(0));
    let dst_b = rect
        .y
        .saturating_add(i32::try_from(rect.height).unwrap_or(0));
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
        .dst_offsets([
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
        ]);
    // SAFETY: `src_img` is `TRANSFER_SRC_OPTIMAL` and `dst_img` is `TRANSFER_DST_OPTIMAL`.
    unsafe {
        device.cmd_blit_image(
            cmd,
            src_img,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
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
    let wait_stages = [vk::PipelineStageFlags::TRANSFER];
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

#[cfg(test)]
mod tests {
    use super::*;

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
