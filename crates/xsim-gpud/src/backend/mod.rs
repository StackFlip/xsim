//! Host Vulkan device ownership, physical device scoring, and async queue execution.

mod arguments;
mod decode;
pub(crate) mod events;
mod finisher;
mod heaps;
mod state;
#[cfg(test)]
pub(crate) mod tests;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ash::vk;
use metal2vulkan::library::{Function, FunctionStage, Library};
use metal2vulkan_runtime::{
    Buffer, CommandBuffer, CommandBufferStatus, ComputePipelineDescriptor, ComputePipelineState,
    Device, DeviceOptions, Error as RuntimeError, HostBytes, IndexClass, Instance, Limit,
    MAX_BUFFER_LENGTH, MemoryClass, PhysicalDevice, PixelFormat, Region, RenderPipelineDescriptor,
    RenderPipelineState, StorageMode, Texture, TextureDescriptor, TextureLevelQuery, TextureType,
    TextureUsage,
};

pub(crate) use arguments::ProcessArguments;
pub(crate) use finisher::PipelineFinisher;
pub(crate) use heaps::{ProcessHeaps, texel_bytes};
#[cfg(test)]
use state::ClientScopeUsage;
use state::{
    AsyncRenderPipeline, ClientQuotaLedger, HostedBuffer, HostedComputePipeline, HostedFunction,
    HostedRenderPipeline, HostedSampler, HostedTexture, InFlightSubmission, IndexPool,
    MAX_RENAME_BUFFER_BYTES, RetiredBuffer, alloc_constexpr_samplers, estimate_texture_vram_bytes,
    hash_shmem_128, release_sampler_indices, wait_all_cbs,
};
pub(crate) use state::{DeferredReleases, PresentedSurfaceRegistry, ProcessState, wait_verify_cb};

pub use decode::{
    TextureViewExReq, decode_depth_stencil_descriptor, decode_sampler_descriptor,
    decode_texture_descriptor, decode_texture_view_ex_req,
};

use crate::config::{
    BackendPreference, ClientQuotaConfig, DeviceSummary, MAX_IN_FLIGHT_SUBMITS, VulkanBackend,
    format_device_uuid,
};
#[cfg(test)]
use crate::display::{DMABUF_DESC_LEN, PresentStats};
use crate::display::{DisplayPresenter, DisplayRouter};
use crate::protocol::MmapReadOnly;
use crate::protocol::{MAX_RESP_PAYLOAD, MmapShared, WRITTEN_LAZY_GPU_BIT};
use crate::server::{LockTarget, TrackedGuard, phase, track_acquired, tracked_lock};
use crate::udmabuf::{
    ExternalImportMetrics, ExternalImportSnapshot, UDMABUF_DEV_PATH, VendorGpuClass,
    VendorImportProfile, create_udmabuf_from_memfd, host_page_size,
};
use crate::wire::{slice_checked, u32_le};

#[cfg(test)]
pub(crate) use state::LIVE_VULKAN_LOCK_IMPL as LIVE_VULKAN_LOCK;

/// Result summary for one submitted command buffer (`OP_SUBMIT_COMMAND_BUFFER`).
#[derive(Debug)]
pub struct SubmitResult {
    pub status: u32,
    pub error: u32,
    pub passes: usize,
    pub draws: usize,
    pub blits: usize,
    pub dispatches: usize,
    pub gpu_written_buffers: Vec<u32>,
    pub gpu_written_textures: Vec<u32>,
    pub sync_in_us: u64,
    pub encode_us: u64,
    pub wait_us: u64,
    pub sync_out_us: u64,
    pub prep_us: u64,
}

// Give concurrent submissions a bounded number of unlocked waits before
// draining the last snapshot in place to guarantee forward progress.
pub(crate) const MAX_LOCKED_OP_RETRIES: usize = 8;

const MIN_HOST_IMPORT_BYTES: u64 = 16 * 1024;
const MAX_LIVE_HOST_IMPORTS: usize = 4096;

/// Score candidate Vulkan physical device against caller's `BackendPreference`.
#[must_use]
pub(crate) const fn score_physical_device(
    pref: BackendPreference,
    device_type: vk::PhysicalDeviceType,
) -> Option<u8> {
    let hw_rank = match device_type {
        vk::PhysicalDeviceType::DISCRETE_GPU => 4,
        vk::PhysicalDeviceType::INTEGRATED_GPU => 3,
        vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
        vk::PhysicalDeviceType::CPU => 1,
        _ => 0,
    };
    match pref {
        BackendPreference::Auto => Some(hw_rank),
        BackendPreference::Hardware => {
            if hw_rank >= 2 {
                Some(hw_rank)
            } else {
                None
            }
        }
        BackendPreference::Lavapipe => {
            if matches!(device_type, vk::PhysicalDeviceType::CPU) {
                Some(1)
            } else {
                None
            }
        }
    }
}

const fn device_type_label(device_type: vk::PhysicalDeviceType) -> &'static str {
    match device_type {
        vk::PhysicalDeviceType::DISCRETE_GPU => "discrete_gpu",
        vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated_gpu",
        vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual_gpu",
        vk::PhysicalDeviceType::CPU => "cpu",
        _ => "other",
    }
}

pub(crate) struct PreparedRenderPipeline {
    device: Device,
    sampler_indices: Arc<Mutex<IndexPool>>,
    desc: RenderPipelineDescriptor,
    label: String,
}

pub(crate) struct CompiledRenderPipeline {
    state: RenderPipelineState,
    allocated: Vec<u32>,
}

pub(crate) struct PreparedSubmit {
    pub(crate) pending_pipelines: Vec<Arc<AsyncRenderPipeline>>,
    pub(crate) pending_cbs: Vec<CommandBuffer>,
    pub(crate) dirty_shmem: Vec<DirtyShmemEntry>,
    pub(crate) prep_us: u64,
}

impl PreparedSubmit {
    pub(crate) fn needs_wait(&self) -> bool {
        !self.pending_pipelines.is_empty() || !self.pending_cbs.is_empty()
    }
}

pub(crate) struct PendingSyncWriteback {
    sync_token: Arc<()>,
    pub(crate) cb: CommandBuffer,
    pub(crate) prior_cbs: Vec<CommandBuffer>,
    pub(crate) counts: [usize; 4],
    pub(crate) gpu_written_buffers: Vec<u32>,
    pub(crate) gpu_written_textures: Vec<u32>,
    pub(crate) sync_in_us: u64,
    pub(crate) encode_us: u64,
    pub(crate) prior_wait_us: u64,
    pub(crate) prep_us: u64,
}

type EncodedSubmit = (
    CommandBuffer,
    crate::command_buffer::ExecutionReport,
    u64,
    u64,
);

pub(crate) enum SubmitStepOutcome {
    Done(SubmitResult, Vec<u32>, Vec<CommandBuffer>),
    NeedSyncWriteback(PendingSyncWriteback),
}

pub(crate) struct DeleteObjectPlan {
    pub(crate) removed: bool,
    pub(crate) cbs_to_drain: Vec<CommandBuffer>,
    pub(crate) deferred: DeferredReleases,
}

pub(crate) struct PreparedComputePipeline {
    device: Device,
    sampler_indices: Arc<Mutex<IndexPool>>,
    desc: ComputePipelineDescriptor,
    label: String,
}

pub(crate) struct CompiledComputePipeline {
    state: ComputePipelineState,
    allocated: Vec<u32>,
    label: String,
    sampler_indices: Arc<Mutex<IndexPool>>,
}

pub(crate) struct PreparedReplaceRegion {
    cmd: decode::TextureRegionCmd,
    texture: Texture,
    client_scope: u64,
    iosurface_id: u32,
    pending_cbs: Vec<CommandBuffer>,
    pub(crate) cached_shm: Option<Arc<MmapReadOnly>>,
    pub(crate) deferred: DeferredReleases,
}

impl PreparedReplaceRegion {
    pub(crate) fn take_pending_cbs(&mut self) -> Vec<CommandBuffer> {
        std::mem::take(&mut self.pending_cbs)
    }

    pub(crate) const fn tex_ref(&self) -> u32 {
        self.cmd.tex_ref
    }
}

pub(crate) struct PreparedPresentIosurface {
    pub(crate) src_tex: Texture,
    pub(crate) pending_cbs: Vec<CommandBuffer>,
    pub(crate) deferred: DeferredReleases,
}

pub(crate) struct PreparedGetBytes {
    cmd: decode::TextureRegionCmd,
    texture: Texture,
    read_len: usize,
    pending_cbs: Vec<CommandBuffer>,
}

pub(crate) struct PreparedReadbackIosurface {
    client_scope: u64,
    iosurface_id: u32,
    texture: Texture,
    width: u32,
    height: u32,
    bytes_per_row: u64,
    read_len: usize,
    pending_cbs: Vec<CommandBuffer>,
    pub(crate) deferred: DeferredReleases,
}

pub(crate) struct PreparedBatchBuffer<'a> {
    buf_ref: u32,
    buffer: Buffer,
    bytes: &'a [u8],
}

/// Result of registering or attaching a GPU texture, reporting cross-process `IOSurface` reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureShareFlags {
    pub in_shared_pool: bool,
    pub reused_existing: bool,
}

/// Tuple returned by [`VulkanHost::commit_new_texture`] and shared `IOSurface` helpers.
pub(crate) type CreatedTexture = (u32, TextureDescriptor, Option<u32>, TextureShareFlags);

struct PreparedBufferAlloc {
    import_reserved: bool,
    device: Device,
    host_import_enabled: Arc<AtomicBool>,
    host_dmabuf_enabled: Arc<AtomicBool>,
    live_host_imports: Arc<AtomicUsize>,
    vendor_profile: VendorImportProfile,
    import_metrics: Arc<ExternalImportMetrics>,
    storage_mode: u64,
    is_dmabuf_fd: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ClientQuotaDelta {
    pub(crate) client_scope: u64,
    pub(crate) buffers: usize,
    pub(crate) textures: usize,
    pub(crate) vram_bytes: u64,
    pub(crate) host_imports: usize,
    pub(crate) process_retired: bool,
}

pub(crate) struct PreparedTextureAlloc {
    pub(crate) device: Device,
    pub(crate) orig_desc: TextureDescriptor,
    pub(crate) widen_shared: bool,
    pub(crate) reserved_idx: u32,
}

pub(crate) enum PreparedNewTexture {
    Reused(CreatedTexture),
    Allocate(PreparedTextureAlloc),
}

pub(crate) struct AllocatedDeviceTexture {
    pub(crate) texture: Texture,
    pub(crate) row: Option<Buffer>,
    pub(crate) assigned_idx: Option<u32>,
    pub(crate) actual_desc: TextureDescriptor,
    pub(crate) unused_idx: Option<u32>,
}

// Lock hierarchy:
// 1. host protects only the process directory, handle counter and quota ledger.
//    Clone a handle and unlock host before locking any process, calling Vulkan,
//    copying memory, encoding commands or waiting.
// 2. One process at a time. Shared surface operations snapshot holders first,
//    then visit them individually. Never acquire host while holding a process.
// 3. Surface registry, index pools and watchdog state are leaf locks. Release
//    them before locking a process or waiting for GPU work or a pipeline.
//
// metal2vulkan-runtime d8735b7 serializes all CommandQueue commits and staged
// texture/buffer transfers on its submit thread. submit.rs holds the device's
// queues.runtime mutex around queue_submit2. No app-side queue lock is needed.
struct HostState {
    processes: BTreeMap<u64, ProcessHandle>,
    next_process_ref: u64,
    client_quotas: ClientQuotaLedger,
}

#[derive(Clone)]
pub(crate) struct ProcessHandle {
    pref: u64,
    scope: u64,
    state: Arc<Mutex<ProcessState>>,
}

impl ProcessHandle {
    pub(crate) fn lock(&self) -> Result<TrackedGuard<'_, ProcessState>, String> {
        let state = tracked_lock(&self.state, LockTarget::Process(self.pref));
        if state.retired {
            return Err(format!("unknown process_ref {}", self.pref));
        }
        Ok(state)
    }

    pub(crate) fn try_lock(&self) -> Option<TrackedGuard<'_, ProcessState>> {
        let state = track_acquired(self.state.try_lock().ok()?, LockTarget::Process(self.pref));
        (!state.retired).then_some(state)
    }

    pub(crate) fn lock_after_drain(
        &self,
        snapshot: impl Fn(&mut ProcessState) -> Result<Vec<CommandBuffer>, String>,
        mut drain: impl FnMut(&[CommandBuffer]) -> Result<(), String>,
    ) -> Result<TrackedGuard<'_, ProcessState>, String> {
        let mut proc = self.lock()?;
        for _ in 0..MAX_LOCKED_OP_RETRIES {
            let pending = snapshot(&mut proc)?;
            if pending.is_empty() {
                return Ok(proc);
            }
            drop(proc);
            drain(&pending)?;
            proc = self.lock()?;
        }
        // Keep deferred releases with their owner until the caller unlocks.
        wait_all_cbs(&snapshot(&mut proc)?)?;
        Ok(proc)
    }

    // A queued lookup may still own a clone. Leave a tombstone so it cannot
    // install resources into a process after its quota has been returned.
    fn take(self) -> ProcessState {
        let mut retired = ProcessState::new_with_scope(self.pref, self.scope);
        retired.retired = true;
        let mut state = tracked_lock(&self.state, LockTarget::Process(self.pref));
        std::mem::replace(&mut *state, retired)
    }
}

/// Host `metal2vulkan-runtime` state backed by Vulkan.
pub struct VulkanHost {
    host: Mutex<HostState>,
    surfaces: Arc<Mutex<PresentedSurfaceRegistry>>,
    displays: Arc<DisplayRouter>,
    finisher: Arc<PipelineFinisher>,
    device: Device,
    instance: Instance,
    _texture_grant: metal2vulkan_runtime::IndexGrant,
    _sampler_grant: metal2vulkan_runtime::IndexGrant,
    texture_indices: Arc<Mutex<IndexPool>>,
    sampler_indices: Arc<Mutex<IndexPool>>,
    max_compute_workgroup_size: [u32; 3],
    summary: DeviceSummary,
    vendor_profile: VendorImportProfile,
    max_in_flight: usize,
    submit_limit: usize,
    host_import_enabled: Arc<AtomicBool>,
    host_dmabuf_enabled: Arc<AtomicBool>,
    live_host_imports: Arc<AtomicUsize>,
    import_metrics: Arc<ExternalImportMetrics>,
}

impl std::fmt::Debug for VulkanHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let host = self.lock_host();
        f.debug_struct("VulkanHost")
            .field("summary", &self.summary)
            .field("max_in_flight", &self.max_in_flight)
            .field("process_count", &host.processes.len())
            .field("active_clients", &host.client_quotas.active_client_count())
            .finish_non_exhaustive()
    }
}

fn query_physical_device_uuid(
    vk_instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    props: &vk::PhysicalDeviceProperties,
) -> [u8; 16] {
    if props.api_version >= vk::API_VERSION_1_1 {
        let mut id_props = vk::PhysicalDeviceIDProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
        // SAFETY: `physical` belongs to `vk_instance`, which supports Vulkan 1.1+.
        unsafe { vk_instance.get_physical_device_properties2(physical, &mut props2) };
        if id_props.device_uuid != [0u8; 16] {
            return id_props.device_uuid;
        }
    }
    let mut fallback = [0u8; 16];
    fallback[0..4].copy_from_slice(&props.vendor_id.to_le_bytes());
    fallback[4..8].copy_from_slice(&props.device_id.to_le_bytes());
    fallback
}

fn evaluate_physical_candidate(
    vk_instance: &ash::Instance,
    physical: &PhysicalDevice,
    pref: BackendPreference,
    target_uuid: Option<[u8; 16]>,
    rejects: &mut Vec<String>,
) -> Option<(u8, vk::PhysicalDeviceProperties, [u8; 16])> {
    // SAFETY: `physical` was enumerated from `vk_instance`.
    let props = unsafe { vk_instance.get_physical_device_properties(physical.raw()) };
    let dev_uuid = query_physical_device_uuid(vk_instance, physical.raw(), &props);
    let name = props.device_name_as_c_str().map_or_else(
        |_| "unknown".to_owned(),
        |s| s.to_string_lossy().into_owned(),
    );
    if let Err(below) = physical.check() {
        rejects.push(format!("{name}: below floor ({below})"));
        return None;
    }
    if let Some(expected) = target_uuid
        && dev_uuid != expected
    {
        rejects.push(format!(
            "{name} (uuid={}) skipped by --device-uuid",
            format_device_uuid(&dev_uuid)
        ));
        return None;
    }
    let Some(score) = score_physical_device(pref, props.device_type) else {
        rejects.push(format!(
            "{name} ({}) excluded by --backend {}",
            device_type_label(props.device_type),
            pref.as_str()
        ));
        return None;
    };
    Some((score, props, dev_uuid))
}

fn select_physical_device(
    instance: &Instance,
    physicals: Vec<PhysicalDevice>,
    pref: BackendPreference,
    target_uuid: Option<[u8; 16]>,
) -> Result<(PhysicalDevice, vk::PhysicalDeviceProperties, [u8; 16]), String> {
    let (_, vk_instance) = instance.raw();
    let mut best: Option<(u8, PhysicalDevice, vk::PhysicalDeviceProperties, [u8; 16])> = None;
    let mut rejects = Vec::new();
    for physical in physicals {
        if let Some((score, props, uuid)) =
            evaluate_physical_candidate(vk_instance, &physical, pref, target_uuid, &mut rejects)
            && best
                .as_ref()
                .is_none_or(|(best_score, _, _, _)| score > *best_score)
        {
            best = Some((score, physical, props, uuid));
        }
    }
    best.map(|(_, phys, props, uuid)| (phys, props, uuid))
        .ok_or_else(|| {
            format!(
                "no Vulkan physical device matched --backend {}: {}",
                pref.as_str(),
                rejects.join("; ")
            )
        })
}

fn build_device_summary(props: &vk::PhysicalDeviceProperties, uuid: &[u8; 16]) -> DeviceSummary {
    let raw_reg = (u64::from(props.vendor_id) << 32) | u64::from(props.device_id);
    let registry_id = if raw_reg != 0 { raw_reg } else { 0x1_0000_0001 };
    let backend = if props.device_type == vk::PhysicalDeviceType::CPU {
        VulkanBackend::LavapipeMemfd
    } else {
        VulkanBackend::HardwareDmaBuf
    };
    DeviceSummary {
        name: props.device_name_as_c_str().map_or_else(
            |_| "unknown".to_owned(),
            |s| s.to_string_lossy().into_owned(),
        ),
        device_type: device_type_label(props.device_type).to_owned(),
        vendor_id: props.vendor_id,
        device_id: props.device_id,
        device_uuid: format_device_uuid(uuid),
        registry_id,
        backend,
    }
}

impl VulkanHost {
    /// Open a Vulkan device matching `backend_pref` with pipelined queue depth `max_in_flight`.
    ///
    /// # Errors
    /// Returns an error if `max_in_flight` is invalid, no compatible Vulkan device exists, or device initialization fails.
    #[cfg(test)]
    pub fn open(
        cache_dir: Option<PathBuf>,
        backend_pref: BackendPreference,
        max_in_flight: u8,
        shm_path: Option<PathBuf>,
        display_socket: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::open_with_trace(
            cache_dir,
            backend_pref,
            max_in_flight,
            shm_path,
            display_socket,
            false,
        )
    }

    /// Open a Vulkan device matching `backend_pref` with pipelined queue depth and optional tracing.
    ///
    /// # Errors
    /// Returns an error if `max_in_flight` is invalid, no compatible Vulkan device exists, or device initialization fails.
    #[cfg(test)]
    pub fn open_with_trace(
        cache_dir: Option<PathBuf>,
        backend_pref: BackendPreference,
        max_in_flight: u8,
        shm_path: Option<PathBuf>,
        display_socket: Option<PathBuf>,
        trace_enabled: bool,
    ) -> Result<Self, String> {
        Self::open_for_uuid(
            cache_dir,
            backend_pref,
            None,
            max_in_flight,
            ClientQuotaConfig {
                in_flight_per_client: usize::from(max_in_flight),
                ..ClientQuotaConfig::default()
            },
            shm_path,
            display_socket,
            trace_enabled,
        )
    }

    /// Open a Vulkan device optionally filtered by `target_uuid` with per-client `quota` bounds.
    ///
    /// # Errors
    /// Returns an error if `max_in_flight` is invalid, no compatible Vulkan device exists, or device initialization fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "daemon startup passes cache, backend, deviceUUID, queue depth, quota, display paths, and trace"
    )]
    pub fn open_for_uuid(
        cache_dir: Option<PathBuf>,
        backend_pref: BackendPreference,
        target_uuid: Option<[u8; 16]>,
        max_in_flight: u8,
        quota: ClientQuotaConfig,
        shm_path: Option<PathBuf>,
        display_socket: Option<PathBuf>,
        trace_enabled: bool,
    ) -> Result<Self, String> {
        if max_in_flight == 0 || max_in_flight > MAX_IN_FLIGHT_SUBMITS {
            return Err(format!(
                "max_in_flight {max_in_flight} must be between 1 and {MAX_IN_FLIGHT_SUBMITS}"
            ));
        }
        let instance = Instance::new(&[]).map_err(|e| format!("Instance::new failed: {e}"))?;
        let physicals = instance
            .physical_devices()
            .map_err(|e| format!("physical_devices failed: {e}"))?;
        if physicals.is_empty() {
            return Err("no Vulkan physical devices available".to_owned());
        }
        let (physical, props, dev_uuid) =
            select_physical_device(&instance, physicals, backend_pref, target_uuid)?;
        let summary = build_device_summary(&props, &dev_uuid);
        let is_cpu = props.device_type == vk::PhysicalDeviceType::CPU;
        let mut options = DeviceOptions::default();
        options.pipeline_cache_dir = cache_dir;
        let device =
            Device::new(&physical, options).map_err(|e| format!("Device::new failed: {e}"))?;
        let texture_grant = device
            .grant_indices(IndexClass::Texture, 1, 65535)
            .map_err(|e| format!("grant_indices(Texture) failed: {e}"))?;
        let sampler_grant = device
            .grant_indices(IndexClass::Sampler, 1, 3999)
            .map_err(|e| format!("grant_indices(Sampler) failed: {e}"))?;
        let primary_display = Arc::new(Mutex::new(DisplayPresenter::new(
            device.clone(),
            shm_path.clone(),
            display_socket.clone(),
        )?));
        let displays = Arc::new(DisplayRouter::new(
            device.clone(),
            shm_path,
            display_socket,
            primary_display,
        ));
        let vendor_profile =
            VendorGpuClass::from_vendor_id(props.vendor_id, is_cpu).import_profile(!is_cpu);

        Ok(Self {
            host: Mutex::new(HostState {
                processes: BTreeMap::new(),
                next_process_ref: 1,
                client_quotas: ClientQuotaLedger::new(quota),
            }),
            surfaces: Arc::new(Mutex::new(PresentedSurfaceRegistry::new())),
            displays,
            finisher: Arc::new(PipelineFinisher::new(trace_enabled)?),
            device,
            instance,
            _texture_grant: texture_grant,
            _sampler_grant: sampler_grant,
            texture_indices: Arc::new(Mutex::new(IndexPool::new(texture_grant))),
            sampler_indices: Arc::new(Mutex::new(IndexPool::new(sampler_grant))),
            max_compute_workgroup_size: props.limits.max_compute_work_group_size,
            summary,
            vendor_profile,
            max_in_flight: usize::from(max_in_flight),
            submit_limit: usize::from(max_in_flight)
                .min(quota.in_flight_per_client)
                .max(1),
            host_import_enabled: Arc::new(AtomicBool::new(true)),
            host_dmabuf_enabled: Arc::new(AtomicBool::new(
                vendor_profile.prefers_udmabuf_for_memfd(),
            )),
            live_host_imports: Arc::new(AtomicUsize::new(0)),
            import_metrics: Arc::new(ExternalImportMetrics::default()),
        })
    }

    /// Snapshot vendor `dma-buf` / `/dev/udmabuf` / host-pointer import telemetry counters.
    #[must_use]
    pub fn import_metrics(&self) -> ExternalImportSnapshot {
        self.import_metrics.snapshot()
    }

    /// Snapshot vendor `dma-buf` qualification profile detected on the active Vulkan GPU.
    #[must_use]
    pub const fn vendor_import_profile(&self) -> VendorImportProfile {
        self.vendor_profile
    }

    /// Query per-client-scope resource usage counters.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn client_usage(&self, client_scope: u64) -> ClientScopeUsage {
        self.lock_host().client_quotas.snapshot(client_scope)
    }

    fn lock_host(&self) -> TrackedGuard<'_, HostState> {
        tracked_lock(&self.host, LockTarget::Host)
    }

    pub(crate) fn process(&self, pref: u64) -> Result<ProcessHandle, String> {
        self.lock_host()
            .processes
            .get(&pref)
            .cloned()
            .ok_or_else(|| format!("unknown process_ref {pref}"))
    }

    pub(crate) fn process_scope(&self, process_ref: u64) -> Result<u64, String> {
        Ok(self.process(process_ref)?.scope)
    }

    pub(crate) fn processes_in_scope(&self, client_scope: u64) -> Vec<u64> {
        self.lock_host()
            .processes
            .values()
            .filter_map(|proc| (proc.scope == client_scope).then_some(proc.pref))
            .collect()
    }

    pub(crate) fn surfaces_handle(&self) -> Arc<Mutex<PresentedSurfaceRegistry>> {
        Arc::clone(&self.surfaces)
    }

    pub(crate) fn displays_handle(&self) -> Arc<DisplayRouter> {
        Arc::clone(&self.displays)
    }

    #[cfg(test)]
    pub(crate) fn display_handle(&self) -> Arc<Mutex<DisplayPresenter>> {
        self.displays.presenter_for(0, 0).unwrap()
    }

    #[must_use]
    pub const fn device_summary(&self) -> &DeviceSummary {
        &self.summary
    }

    #[must_use]
    pub const fn registry_id(&self) -> u64 {
        self.summary.registry_id
    }

    #[must_use]
    pub fn max_threadgroup_memory_length(&self) -> u32 {
        self.device.max_threadgroup_memory_length()
    }

    #[must_use]
    pub const fn max_compute_workgroup_size(&self) -> [u32; 3] {
        self.max_compute_workgroup_size
    }

    #[cfg(test)]
    pub(crate) fn finisher_handle(&self) -> Arc<PipelineFinisher> {
        Arc::clone(&self.finisher)
    }

    pub(crate) fn finisher_handle_live(&self) -> Arc<PipelineFinisher> {
        Arc::clone(&self.finisher)
    }

    #[cfg(test)]
    pub(crate) fn sampler_indices_handle(&self) -> Arc<Mutex<IndexPool>> {
        Arc::clone(&self.sampler_indices)
    }

    #[must_use]
    pub fn device_metrics(&self) -> metal2vulkan_runtime::Metrics {
        self.device.counters().metrics()
    }

    #[cfg(test)]
    pub fn new_process(&self) -> u64 {
        self.new_process_with_scope(0).unwrap_or(0)
    }

    /// Allocate a new Metal guest process handle bound to device/client namespace `client_scope`.
    ///
    /// # Errors
    /// Returns an error if adding `client_scope` exceeds `max_clients`.
    pub(crate) fn new_process_with_scope(&self, client_scope: u64) -> Result<u64, String> {
        let mut host = self.lock_host();
        host.client_quotas.reserve_process(client_scope)?;
        loop {
            let pref = host.next_process_ref;
            host.next_process_ref = pref.wrapping_add(1).max(1);
            if let std::collections::btree_map::Entry::Vacant(entry) = host.processes.entry(pref) {
                let state = Arc::new(Mutex::new(ProcessState::new_with_scope(pref, client_scope)));
                entry.insert(ProcessHandle {
                    pref,
                    scope: client_scope,
                    state,
                });
                return Ok(pref);
            }
        }
    }

    /// Unlink first, then wait for any current operation without the directory lock.
    pub(crate) fn detach_process(&self, pref: u64) -> Option<(ProcessState, ClientQuotaDelta)> {
        let handle = self.lock_host().processes.remove(&pref)?;
        let proc = handle.take();
        let buf_bytes: u64 = proc.buffers.values().map(|b| b.buffer.length()).sum();
        let buf_imports = proc.buffers.values().filter(|b| b.host_imported).count();
        let tex_bytes: u64 = proc.textures.values().map(|t| t.vram_bytes).sum();
        let delta = ClientQuotaDelta {
            client_scope: proc.client_scope,
            buffers: proc.buffers.len(),
            textures: proc.textures.len(),
            vram_bytes: buf_bytes.saturating_add(tex_bytes),
            host_imports: buf_imports,
            process_retired: true,
        };
        Some((proc, delta))
    }

    /// Drain in-flight GPU work, release shared `IOSurface` holders after draining, and collect freed indices.
    pub(crate) fn drain_and_drop_process(
        mut proc: ProcessState,
        pref: u64,
        surfaces: &Arc<Mutex<PresentedSurfaceRegistry>>,
    ) -> (Vec<u32>, Vec<u32>) {
        let _wait = phase("wait");
        // Work that waits for an event of this process would never finish otherwise.
        proc.events.retire();
        let deferred = drain_best_effort(&mut proc);
        let mut tex_indices: Vec<u32> = proc
            .textures
            .values()
            .filter(|t| !t.shared_iosurface)
            .filter_map(|t| t.index)
            .chain(deferred.texture_indices)
            .collect();
        let sampler_indices: Vec<u32> = proc
            .samplers
            .values()
            .map(|s| s.index)
            .chain(
                proc.render_pipelines
                    .values()
                    .flat_map(|p| p.async_pipe.wait_and_take_sampler_indices()),
            )
            .chain(
                proc.compute_pipelines
                    .values()
                    .flat_map(|p| p.constexpr_sampler_indices.iter().copied()),
            )
            .chain(deferred.sampler_indices)
            .chain(
                deferred
                    .pending_pipelines
                    .into_iter()
                    .flat_map(|p| p.wait_and_take_sampler_indices()),
            )
            .collect();
        // Visit just this process's holders. Keep the textures alive until
        // after the registry lock drops, including the last shared owner.
        for (&id, tex) in &proc.textures {
            if tex.shared_iosurface {
                let released = surfaces
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove_holder_scoped(proc.client_scope, tex.iosurface_id, pref, id);
                tex_indices.extend(released);
            }
        }
        drop(proc);
        (tex_indices, sampler_indices)
    }

    /// Return collected texture, sampler, and client-quota usage after lock-free process teardown.
    pub(crate) fn finish_release_process(
        &self,
        tex_indices: Vec<u32>,
        sampler_indices: Vec<u32>,
        delta: ClientQuotaDelta,
    ) {
        for idx in tex_indices {
            self.release_unused_texture_index(idx);
        }
        release_sampler_indices(&self.sampler_indices, sampler_indices);
        self.lock_host().client_quotas.release_delta(
            delta.client_scope,
            delta.buffers,
            delta.textures,
            delta.vram_bytes,
            delta.host_imports,
            delta.process_retired,
        );
    }

    pub(crate) fn release_completed_resources(
        &self,
        mut released: DeferredReleases,
    ) -> Vec<Arc<AsyncRenderPipeline>> {
        for idx in released.texture_indices.drain(..) {
            self.release_unused_texture_index(idx);
        }
        release_sampler_indices(
            &self.sampler_indices,
            std::mem::take(&mut released.sampler_indices),
        );
        released.buffers.clear();
        released.pending_pipelines
    }

    pub(crate) fn drain_deferred_pipelines_unlocked(
        sampler_pool: &Arc<Mutex<IndexPool>>,
        pending: Vec<Arc<AsyncRenderPipeline>>,
    ) {
        for slot in pending {
            let _wait = phase("wait");
            let indices = slot.wait_and_take_sampler_indices();
            release_sampler_indices(sampler_pool, indices);
        }
    }

    // Return reaped resources even if later validation of the request fails.
    fn reap_completed(&self, proc: &mut ProcessState) -> Result<(), String> {
        let mut releases = DeferredReleases::default();
        let result = proc.reap_completed_into(&mut releases);
        self.retire_completed(releases);
        result
    }

    fn retire_completed(&self, released: DeferredReleases) {
        for pipeline in self.release_completed_resources(released) {
            pipeline.retire_without_wait(&self.sampler_indices);
        }
    }

    pub(crate) fn apply_deferred_releases_sync(&self, released: DeferredReleases) {
        let pending = self.release_completed_resources(released);
        Self::drain_deferred_pipelines_unlocked(&self.sampler_indices, pending);
    }

    // Index exhaustion is exceptional. Skip busy processes instead of making
    // allocation depend on an unrelated encode. Never nest process locks.
    fn alloc_index(&self, pool: &Mutex<IndexPool>) -> Result<u32, String> {
        let alloc = || pool.lock().unwrap_or_else(PoisonError::into_inner).alloc();
        if let Ok(idx) = alloc() {
            return Ok(idx);
        }
        let handles: Vec<_> = self.lock_host().processes.values().cloned().collect();
        for handle in &handles {
            let Some(mut proc) = handle.try_lock() else {
                continue;
            };
            let mut released = DeferredReleases::default();
            drop(proc.reap_completed_into(&mut released));
            drop(proc);
            self.retire_completed(released);
            if let Ok(idx) = alloc() {
                return Ok(idx);
            }
        }
        for handle in &handles {
            while let Some(mut proc) = handle.try_lock() {
                let Some((cbs, released)) = proc.take_until_deferred_indices() else {
                    break;
                };
                drop(proc);
                drop(wait_all_cbs(&cbs));
                self.retire_completed(released);
                if let Ok(idx) = alloc() {
                    return Ok(idx);
                }
            }
        }
        alloc()
    }

    fn alloc_texture_index(&self) -> Result<u32, String> {
        self.alloc_index(&self.texture_indices)
    }

    #[cfg(test)]
    pub fn release_process(&self, pref: u64) -> bool {
        let Some((proc, delta)) = self.detach_process(pref) else {
            return false;
        };
        let (tex_indices, sampler_indices) =
            Self::drain_and_drop_process(proc, pref, &self.surfaces);
        self.finish_release_process(tex_indices, sampler_indices, delta);
        true
    }

    /// Create a Metal buffer backed by Vulkan memory and optional guest `MmapShared` FD or inline bytes.
    ///
    /// # Errors
    /// Returns an error for zero/oversized length, invalid storage mode, or allocation failure.
    #[cfg(test)]
    pub fn new_buffer(
        &self,
        process_ref: u64,
        length: u64,
        options: u64,
        mapped_len: u64,
        shmem_fd: Option<OwnedFd>,
        inline_bytes: &[u8],
    ) -> Result<(u32, Cow<'static, str>), String> {
        self.new_buffer_with_fd(
            process_ref,
            length,
            options,
            mapped_len,
            (shmem_fd, false),
            inline_bytes,
        )
    }

    pub(crate) fn new_buffer_with_fd(
        &self,
        process_ref: u64,
        length: u64,
        options: u64,
        mapped_len: u64,
        (fd, is_dmabuf_fd): (Option<OwnedFd>, bool),
        inline_bytes: &[u8],
    ) -> Result<(u32, Cow<'static, str>), String> {
        if length == 0 || length > MAX_BUFFER_LENGTH {
            return Err(format!(
                "new_buffer: length {length} outside 1..={MAX_BUFFER_LENGTH}"
            ));
        }
        if is_dmabuf_fd && fd.is_none() {
            return Err("dma-buf import requires a file descriptor".to_owned());
        }
        // Reserve before dropping the host lock for Vulkan work. Two processes
        // in one scope must not both import against its last free slot.
        let (handle, import_reserved) = {
            let mut host = self.lock_host();
            let handle = host
                .processes
                .get(&process_ref)
                .cloned()
                .ok_or_else(|| format!("unknown process_ref {process_ref}"))?;
            let scope = handle.scope;
            let ledger = &mut host.client_quotas;
            let import = is_dmabuf_fd || (fd.is_some() && ledger.can_import(scope));
            ledger.reserve_buffer(scope, length, import)?;
            (handle, import)
        };
        let scope = handle.scope;
        let prep = PreparedBufferAlloc {
            import_reserved,
            device: self.device.clone(),
            host_import_enabled: Arc::clone(&self.host_import_enabled),
            host_dmabuf_enabled: Arc::clone(&self.host_dmabuf_enabled),
            live_host_imports: Arc::clone(&self.live_host_imports),
            vendor_profile: self.vendor_profile,
            import_metrics: Arc::clone(&self.import_metrics),
            storage_mode: (options >> 4) & 0xf,
            is_dmabuf_fd,
        };
        let (hosted, mode) =
            Self::alloc_buffer_unlocked(&prep, length, options, mapped_len, fd, inline_bytes)
                .inspect_err(|_| {
                    self.lock_host()
                        .client_quotas
                        .release_buffer(scope, length, import_reserved);
                })?;
        // An ordinary memfd can use the shared copy path. Return its unused
        // import slot before publishing the buffer to deletion or retirement.
        if import_reserved && !hosted.host_imported {
            self.lock_host()
                .client_quotas
                .release_delta(scope, 0, 0, 0, 1, false);
        }
        let quota = ResourceQuota::Buffer {
            bytes: length,
            host_imported: hosted.host_imported,
        };
        self.insert_reserved_resource(&handle, quota, |proc, id| {
            proc.buffers.insert(id, hosted);
            Ok((id, mode))
        })
    }

    fn alloc_buffer_unlocked(
        prep: &PreparedBufferAlloc,
        length: u64,
        options: u64,
        mapped_len: u64,
        shmem_fd: Option<OwnedFd>,
        inline_bytes: &[u8],
    ) -> Result<(HostedBuffer, Cow<'static, str>), String> {
        match prep.storage_mode {
            0 => Self::alloc_shared_buffer_unlocked(
                prep,
                length,
                options,
                mapped_len,
                shmem_fd,
                inline_bytes,
            ),
            2 | 3 => {
                if shmem_fd.is_some() || !inline_bytes.is_empty() {
                    return Err(format!(
                        "storageMode {} does not accept shmem_fd or inline_bytes",
                        prep.storage_mode
                    ));
                }
                let block = prep
                    .device
                    .take_block(MemoryClass::Private, length.max(4096))
                    .map_err(|e| format!("take_block(Private) failed: {e}"))?;
                let buffer = prep
                    .device
                    .new_buffer(block.id, 0, length, None)
                    .map_err(|e| format!("new_buffer(Private, {length}) failed: {e}"))?;
                Ok((
                    HostedBuffer {
                        buffer,
                        block,
                        guest_shmem: None,
                        host_imported: false,
                        last_shmem_hash: None,
                        options,
                    },
                    Cow::Borrowed("private"),
                ))
            }
            other => Err(format!("Unsupported storageMode {other}")),
        }
    }

    // Reservations count toward the scope limit even while waiting for the
    // process. The ledger keeps that scope until its last reservation leaves.
    fn insert_resource<T>(
        &self,
        pref: u64,
        quota: ResourceQuota,
        insert: impl FnOnce(&mut ProcessState, u32) -> Result<T, String>,
    ) -> Result<T, String> {
        let handle = {
            let mut host = self.lock_host();
            let handle = host
                .processes
                .get(&pref)
                .cloned()
                .ok_or_else(|| format!("unknown process_ref {pref}"))?;
            match quota {
                ResourceQuota::Buffer {
                    bytes,
                    host_imported,
                } => host
                    .client_quotas
                    .reserve_buffer(handle.scope, bytes, host_imported)?,
                ResourceQuota::Texture { vram_bytes } => host
                    .client_quotas
                    .reserve_texture(handle.scope, vram_bytes)?,
                ResourceQuota::None => {}
            }
            handle
        };
        self.insert_reserved_resource(&handle, quota, insert)
    }

    fn insert_reserved_resource<T>(
        &self,
        handle: &ProcessHandle,
        quota: ResourceQuota,
        insert: impl FnOnce(&mut ProcessState, u32) -> Result<T, String>,
    ) -> Result<T, String> {
        let result = handle.lock().and_then(|mut proc| {
            let id = proc.alloc_ref()?;
            insert(&mut proc, id)
        });
        if result.is_err() {
            self.release_quota(handle.scope, quota);
        }
        result
    }

    fn release_quota(&self, scope: u64, quota: ResourceQuota) {
        match quota {
            ResourceQuota::Buffer {
                bytes,
                host_imported,
            } => self
                .lock_host()
                .client_quotas
                .release_buffer(scope, bytes, host_imported),
            ResourceQuota::Texture { vram_bytes } => self
                .lock_host()
                .client_quotas
                .release_texture(scope, vram_bytes),
            ResourceQuota::None => {}
        }
    }

    fn reserve_host_import_slot(
        host_import_enabled: &AtomicBool,
        live_host_imports: &AtomicUsize,
    ) -> bool {
        if !host_import_enabled.load(Ordering::Relaxed) {
            return false;
        }
        live_host_imports
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                (cur < MAX_LIVE_HOST_IMPORTS).then_some(cur + 1)
            })
            .is_ok()
    }

    fn try_host_import_shmem_unlocked(
        prep: &PreparedBufferAlloc,
        fd: &OwnedFd,
        length: u64,
        options: u64,
        mapped_len: u64,
    ) -> Result<Result<HostedBuffer, (MmapShared, String)>, String> {
        let mmap = MmapShared::open(fd, mapped_len, length)?;
        let import_len = u64::try_from(mmap.len())
            .map_err(|_| format!("new_buffer: shmem len {} overflows u64", mmap.len()))?;
        let Some(base_ptr) = mmap.as_non_null() else {
            return Ok(Err((mmap, "null_mmap_ptr".to_owned())));
        };
        if !prep.import_reserved
            || import_len < MIN_HOST_IMPORT_BYTES
            || !Self::reserve_host_import_slot(&prep.host_import_enabled, &prep.live_host_imports)
        {
            return Ok(Err((mmap, String::new())));
        }
        let shared = Arc::new(mmap);
        let release_ref = Arc::clone(&shared);
        let counter = Arc::clone(&prep.live_host_imports);
        let release: Box<dyn FnOnce() + Send> = Box::new(move || {
            counter.fetch_sub(1, Ordering::Relaxed);
            drop(release_ref);
        });
        // SAFETY: `base_ptr` covers `import_len` writable/readable shared mmap bytes inside `shared`,
        // kept live inside `release` until `vkFreeMemory` runs on the block-maker thread.
        let imported = unsafe {
            prep.device
                .import_host_memory(base_ptr, import_len, Some(release))
        };
        match imported {
            Ok((block, _mem_type)) => {
                drop(shared);
                prep.import_metrics
                    .host_pointer_imports
                    .fetch_add(1, Ordering::Relaxed);
                let buffer = prep
                    .device
                    .new_buffer(block.id, 0, length, None)
                    .map_err(|e| format!("new_buffer(HostImport, {length}) failed: {e}"))?;
                Ok(Ok(HostedBuffer {
                    buffer,
                    block,
                    guest_shmem: None,
                    host_imported: true,
                    last_shmem_hash: None,
                    options,
                }))
            }
            Err(err) => {
                prep.live_host_imports.fetch_sub(1, Ordering::Relaxed);
                if matches!(err, RuntimeError::Limit(Limit::ImportCoherence { .. })) {
                    prep.import_metrics
                        .coherence_fallbacks
                        .fetch_add(1, Ordering::Relaxed);
                }
                if matches!(
                    err,
                    RuntimeError::Limit(Limit::NoImport { .. } | Limit::ImportCoherence { .. })
                ) {
                    prep.host_import_enabled.store(false, Ordering::Relaxed);
                }
                let recovered = Arc::into_inner(shared).ok_or_else(|| {
                    "host import error left dangling shared mapping reference".to_owned()
                })?;
                Ok(Err((recovered, err.to_string())))
            }
        }
    }

    fn try_direct_dmabuf_import_unlocked(
        prep: &PreparedBufferAlloc,
        fd: OwnedFd,
        length: u64,
        options: u64,
        mapped_len: u64,
    ) -> Result<(HostedBuffer, Cow<'static, str>), String> {
        if !prep.vendor_profile.supports_external_dma_buf() {
            return Err(format!(
                "external dma-buf import unsupported on vendor {:?}",
                prep.vendor_profile.vendor
            ));
        }
        let import_len = mapped_len.max(length);
        match prep
            .device
            .import_dma_buf((fd, import_len), import_len, None)
        {
            Ok((block, _mem_type)) => {
                prep.import_metrics
                    .dmabuf_direct_imports
                    .fetch_add(1, Ordering::Relaxed);
                let buffer = prep
                    .device
                    .new_buffer(block.id, 0, length, None)
                    .map_err(|e| format!("new_buffer(DmaBuf, {length}) failed: {e}"))?;
                Ok((
                    HostedBuffer {
                        buffer,
                        block,
                        guest_shmem: None,
                        host_imported: true,
                        last_shmem_hash: None,
                        options,
                    },
                    Cow::Borrowed("dmabuf_import"),
                ))
            }
            Err(err) => {
                if matches!(err, RuntimeError::Limit(Limit::ImportCoherence { .. })) {
                    prep.import_metrics
                        .coherence_fallbacks
                        .fetch_add(1, Ordering::Relaxed);
                }
                Err(format!("import_dma_buf(len={import_len}) failed: {err}"))
            }
        }
    }

    fn try_udmabuf_promote_unlocked(
        prep: &PreparedBufferAlloc,
        fd: &OwnedFd,
        length: u64,
        options: u64,
        import_len: u64,
    ) -> Result<Option<HostedBuffer>, String> {
        if !prep.import_reserved
            || !prep.host_dmabuf_enabled.load(Ordering::Relaxed)
            || !prep.vendor_profile.prefers_udmabuf_for_memfd()
        {
            return Ok(None);
        }
        let page = host_page_size();
        if !import_len.is_multiple_of(page) {
            return Ok(None);
        }
        let Ok(dmabuf_fd) =
            create_udmabuf_from_memfd(Path::new(UDMABUF_DEV_PATH), fd, 0, import_len)
        else {
            return Ok(None);
        };
        match prep
            .device
            .import_dma_buf((dmabuf_fd, import_len), import_len, None)
        {
            Ok((block, _mem_type)) => {
                prep.import_metrics
                    .udmabuf_promoted_imports
                    .fetch_add(1, Ordering::Relaxed);
                let buffer = prep
                    .device
                    .new_buffer(block.id, 0, length, None)
                    .map_err(|e| format!("new_buffer(Udmabuf, {length}) failed: {e}"))?;
                Ok(Some(HostedBuffer {
                    buffer,
                    block,
                    guest_shmem: None,
                    host_imported: true,
                    last_shmem_hash: None,
                    options,
                }))
            }
            Err(err) => {
                if matches!(err, RuntimeError::Limit(Limit::ImportCoherence { .. })) {
                    prep.import_metrics
                        .coherence_fallbacks
                        .fetch_add(1, Ordering::Relaxed);
                }
                if matches!(
                    err,
                    RuntimeError::Limit(Limit::NoImport { .. } | Limit::ImportCoherence { .. })
                ) {
                    prep.host_dmabuf_enabled.store(false, Ordering::Relaxed);
                }
                Ok(None)
            }
        }
    }

    fn alloc_fd_shared_buffer_unlocked(
        prep: &PreparedBufferAlloc,
        fd: OwnedFd,
        length: u64,
        options: u64,
        mapped_len: u64,
    ) -> Result<(HostedBuffer, Cow<'static, str>), String> {
        if prep.is_dmabuf_fd {
            return Self::try_direct_dmabuf_import_unlocked(prep, fd, length, options, mapped_len);
        }
        let udmabuf_len = mapped_len.max(length);
        if let Some(hosted) =
            Self::try_udmabuf_promote_unlocked(prep, &fd, length, options, udmabuf_len)?
        {
            return Ok((hosted, Cow::Borrowed("udmabuf_import")));
        }
        let len_usize = usize::try_from(length)
            .map_err(|_| format!("new_buffer: length {length} overflows usize"))?;
        let mut mode_label: Cow<'static, str> = Cow::Borrowed("fd");
        let mmap =
            match Self::try_host_import_shmem_unlocked(prep, &fd, length, options, mapped_len)? {
                Ok(hosted) => return Ok((hosted, Cow::Borrowed("host_import"))),
                Err((m, reason)) => {
                    if !reason.is_empty() {
                        mode_label = Cow::Owned(format!("fd({reason})"));
                    }
                    m
                }
            };
        prep.import_metrics
            .shared_copy_fallbacks
            .fetch_add(1, Ordering::Relaxed);
        let block = prep
            .device
            .take_block(MemoryClass::Shared, length.max(4096))
            .map_err(|e| format!("take_block(Shared) failed: {e}"))?;
        let buffer = prep
            .device
            .new_buffer(block.id, 0, length, Some(0))
            .map_err(|e| format!("new_buffer(Shared, {length}) failed: {e}"))?;
        let contents = buffer
            .contents()
            .ok_or_else(|| "Shared buffer unexpectedly has no host mapping".to_owned())?;
        let prefix = mmap.as_slice().get(..len_usize).ok_or_else(|| {
            format!(
                "shmem len {} is smaller than buffer length {len_usize}",
                mmap.len()
            )
        })?;
        let init_hash = hash_shmem_128(prefix);
        // SAFETY: `contents` points to `length` bytes of the Shared Vulkan buffer, disjoint from `mmap`.
        unsafe {
            std::ptr::copy_nonoverlapping(prefix.as_ptr(), contents.as_ptr(), len_usize);
        }
        Ok((
            HostedBuffer {
                buffer,
                block,
                guest_shmem: Some(mmap),
                host_imported: false,
                last_shmem_hash: Some(init_hash),
                options,
            },
            mode_label,
        ))
    }

    fn alloc_shared_buffer_unlocked(
        prep: &PreparedBufferAlloc,
        length: u64,
        options: u64,
        mapped_len: u64,
        shmem_fd: Option<OwnedFd>,
        inline_bytes: &[u8],
    ) -> Result<(HostedBuffer, Cow<'static, str>), String> {
        if shmem_fd.is_some() && !inline_bytes.is_empty() {
            return Err("new_buffer: cannot specify both shmem_fd and inline_bytes".to_owned());
        }
        if let Some(fd) = shmem_fd {
            return Self::alloc_fd_shared_buffer_unlocked(prep, fd, length, options, mapped_len);
        }
        let len_usize = usize::try_from(length)
            .map_err(|_| format!("new_buffer: length {length} overflows usize"))?;
        let block = prep
            .device
            .take_block(MemoryClass::Shared, length.max(4096))
            .map_err(|e| format!("take_block(Shared) failed: {e}"))?;
        let buffer = prep
            .device
            .new_buffer(block.id, 0, length, Some(0))
            .map_err(|e| format!("new_buffer(Shared, {length}) failed: {e}"))?;
        if !inline_bytes.is_empty() {
            let copy_len = inline_bytes.len().min(len_usize);
            let contents = buffer
                .contents()
                .ok_or_else(|| "Shared buffer unexpectedly has no host mapping".to_owned())?;
            // SAFETY: `contents` points to `length` bytes and `copy_len <= len_usize`.
            unsafe {
                std::ptr::copy_nonoverlapping(inline_bytes.as_ptr(), contents.as_ptr(), copy_len);
            }
            return Ok((
                HostedBuffer {
                    buffer,
                    block,
                    guest_shmem: None,
                    host_imported: false,
                    last_shmem_hash: None,
                    options,
                },
                Cow::Borrowed("inline"),
            ));
        }
        Ok((
            HostedBuffer {
                buffer,
                block,
                guest_shmem: None,
                host_imported: false,
                last_shmem_hash: None,
                options,
            },
            Cow::Borrowed("zero"),
        ))
    }

    /// Create a Metal command queue on the host device.
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown or queue creation fails.
    pub fn new_command_queue(
        &self,
        process_ref: u64,
        max_command_buffer_count: u64,
    ) -> Result<u32, String> {
        let handle = self.process(process_ref)?;
        let mut proc = handle.lock()?;
        let count = if max_command_buffer_count == 0 {
            64
        } else {
            u32::try_from(max_command_buffer_count.min(1024)).unwrap_or(1024)
        };
        let min_count = u32::try_from(self.max_in_flight)
            .unwrap_or(8)
            .saturating_mul(2);
        let count = count.max(min_count).min(1024);
        let queue = self
            .device
            .new_command_queue(count)
            .map_err(|e| format!("new_command_queue({count}) failed: {e}"))?;
        let ref_id = proc.alloc_ref()?;
        proc.queues.insert(ref_id, queue);
        Ok(ref_id)
    }

    fn insert_hosted_texture(
        &self,
        process_ref: u64,
        hosted: HostedTexture,
    ) -> Result<u32, String> {
        let quota = ResourceQuota::Texture {
            vram_bytes: hosted.vram_bytes,
        };
        self.insert_resource(process_ref, quota, |proc, id| {
            proc.textures.insert(id, hosted);
            Ok(id)
        })
    }

    /// The buffer under a texture buffer that an app makes without one, and the bytes of its row.
    /// The texture keeps the memory.
    fn alloc_texture_buffer_memory(
        device: &Device,
        desc: &TextureDescriptor,
    ) -> Result<(Buffer, u64), String> {
        let row = u64::from(desc.width) * texel_bytes(desc.pixel_format);
        let class = match desc.storage_mode {
            StorageMode::Shared | StorageMode::Managed => MemoryClass::Shared,
            StorageMode::Private | StorageMode::Memoryless => MemoryClass::Private,
        };
        let block = device
            .take_block(class, row.max(4096))
            .map_err(|e| format!("take_block(texture buffer) failed: {e}"))?;
        let buffer = device
            .new_buffer(block.id, 0, row, None)
            .map_err(|e| format!("new_buffer(texture buffer, {row}) failed: {e}"))?;
        Ok((buffer, row))
    }

    fn alloc_raw_device_texture_unlocked(
        device: &Device,
        desc: TextureDescriptor,
        reserved_idx: u32,
    ) -> Result<AllocatedDeviceTexture, String> {
        let row = (desc.texture_type == TextureType::TextureBuffer)
            .then(|| Self::alloc_texture_buffer_memory(device, &desc))
            .transpose()?;
        let make = |index| match &row {
            Some((buffer, bytes)) => buffer.new_texture(&desc, index, 0, *bytes),
            None => device.new_texture(&desc, index),
        };
        let (texture, assigned_idx, unused_idx) = match make(Some(reserved_idx)) {
            Ok(texture) => (texture, Some(reserved_idx), None),
            Err(metal2vulkan_runtime::Error::Refused(
                metal2vulkan_runtime::Refusal::TextureIndex { .. },
            )) => {
                let texture =
                    make(None).map_err(|e| format!("new_texture(no index) failed: {e}"))?;
                (texture, None, Some(reserved_idx))
            }
            Err(e) => return Err(format!("new_texture failed: {e}")),
        };
        Ok(AllocatedDeviceTexture {
            texture,
            row: row.map(|(buffer, _)| buffer),
            assigned_idx,
            actual_desc: desc,
            unused_idx,
        })
    }

    pub(crate) fn alloc_device_texture_unlocked(
        prep: &PreparedTextureAlloc,
    ) -> Result<AllocatedDeviceTexture, String> {
        let mut actual_desc = prep.orig_desc;
        if prep.widen_shared
            && !metal2vulkan::metal::format::is_depth_stencil(prep.orig_desc.pixel_format)
        {
            actual_desc.usage = prep.orig_desc.usage
                | TextureUsage::SHADER_READ
                | TextureUsage::RENDER_TARGET
                | TextureUsage::PIXEL_FORMAT_VIEW;
        }
        match Self::alloc_raw_device_texture_unlocked(&prep.device, actual_desc, prep.reserved_idx)
        {
            Err(_) if prep.widen_shared && actual_desc.usage != prep.orig_desc.usage => {
                Self::alloc_raw_device_texture_unlocked(
                    &prep.device,
                    prep.orig_desc,
                    prep.reserved_idx,
                )
            }
            made => made,
        }
    }

    pub(crate) fn prepare_new_texture(
        &self,
        process_ref: u64,
        mut desc: TextureDescriptor,
        is_iosurface: bool,
        iosurface_id: u32,
    ) -> Result<PreparedNewTexture, String> {
        let scope = self.process_scope(process_ref)?;
        if is_iosurface && desc.storage_mode != StorageMode::Shared {
            desc.storage_mode = StorageMode::Shared;
        }
        self.lock_host().client_quotas.check_texture(scope, 0)?;
        let track_iosurface = is_iosurface && iosurface_id != 0;
        if track_iosurface
            && let Some(reused) =
                self.try_reuse_shared_iosurface(process_ref, iosurface_id, desc)?
        {
            return Ok(PreparedNewTexture::Reused(reused));
        }
        self.lock_host()
            .client_quotas
            .check_texture(scope, estimate_texture_vram_bytes(&desc))?;
        let widen_shared = track_iosurface
            && !self
                .surfaces
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .has_entry_scoped(scope, iosurface_id);
        let reserved_idx = self.alloc_texture_index()?;
        Ok(PreparedNewTexture::Allocate(PreparedTextureAlloc {
            device: self.device.clone(),
            orig_desc: desc,
            widen_shared,
            reserved_idx,
        }))
    }

    pub(crate) fn release_unused_texture_index(&self, idx: u32) {
        self.texture_indices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release(idx);
    }

    pub(crate) fn commit_new_texture(
        &self,
        process_ref: u64,
        orig_desc: TextureDescriptor,
        is_iosurface: bool,
        iosurface_id: u32,
        alloc: AllocatedDeviceTexture,
    ) -> Result<CreatedTexture, String> {
        if let Some(unused) = alloc.unused_idx {
            self.release_unused_texture_index(unused);
        }
        let vram_bytes = estimate_texture_vram_bytes(&alloc.actual_desc);
        let surface = if is_iosurface { iosurface_id } else { 0 };
        let result = self.insert_resource(
            process_ref,
            ResourceQuota::Texture { vram_bytes },
            |proc, id| {
                let scope = proc.client_scope;
                let mut hosted = HostedTexture {
                    texture: alloc.texture,
                    row: alloc.row,
                    index: alloc.assigned_idx,
                    descriptor: alloc.actual_desc,
                    parent_ref: None,
                    iosurface_id: surface,
                    shared_iosurface: false,
                    vram_bytes,
                    shm_cache: None,
                };
                // Another process may have installed the surface during allocation.
                // Lookup and holder registration must be one registry transaction.
                let mut reused = false;
                if surface != 0 {
                    let mut registry = self.surfaces.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some((tex, idx, desc, true)) =
                        registry.lookup_shared_scoped(scope, surface, &orig_desc)
                    {
                        registry.attach_holder_scoped(scope, surface, process_ref, id);
                        drop(registry);
                        hosted.texture = tex;
                        hosted.descriptor = desc;
                        hosted.index = idx;
                        hosted.vram_bytes = 0;
                        hosted.shared_iosurface = true;
                        reused = true;
                    } else if !registry.has_entry_scoped(scope, surface) {
                        registry.register_shared_scoped(
                            (scope, surface),
                            process_ref,
                            id,
                            hosted.texture.clone(),
                            alloc.assigned_idx,
                            hosted.descriptor,
                        );
                        hosted.shared_iosurface = true;
                    }
                }
                let flags = TextureShareFlags {
                    in_shared_pool: hosted.shared_iosurface,
                    reused_existing: reused,
                };
                let created = (id, hosted.descriptor, hosted.index, flags);
                proc.textures.insert(id, hosted);
                Ok((scope, created))
            },
        );
        if !result
            .as_ref()
            .is_ok_and(|(_, created)| !created.3.reused_existing)
            && let Some(idx) = alloc.assigned_idx
        {
            self.release_unused_texture_index(idx);
        }
        let (scope, created) = result?;
        if created.3.reused_existing {
            self.lock_host()
                .client_quotas
                .release_delta(scope, 0, 0, vram_bytes, 0, false);
        }
        Ok(created)
    }

    fn try_create_shared_view(
        &self,
        process_ref: u64,
        iosurface_id: u32,
        base_tex: &Texture,
        base_desc: TextureDescriptor,
        desc: TextureDescriptor,
    ) -> Result<Option<CreatedTexture>, String> {
        if !base_desc.usage.contains(TextureUsage::PIXEL_FORMAT_VIEW) {
            return Ok(None);
        }
        let Ok((tt, lvl_s, lvl_n, sl_s, sl_n)) =
            resolve_view_subrange("new_texture(shared)", base_desc, None)
        else {
            return Ok(None);
        };
        let view_idx = if texture_needs_index(desc.pixel_format, desc.usage) {
            Some(self.alloc_texture_index()?)
        } else {
            None
        };
        let Ok(view) = base_tex.new_texture_view(
            desc.pixel_format,
            tt,
            lvl_s..(lvl_s + lvl_n),
            sl_s..(sl_s + sl_n),
            view_idx,
        ) else {
            if let Some(i) = view_idx {
                self.release_unused_texture_index(i);
            }
            return Ok(None);
        };
        let view_desc =
            derived_view_descriptor(base_desc, desc.pixel_format, tt, lvl_s, lvl_n, sl_n);
        let hosted = HostedTexture {
            texture: view,
            row: None,
            index: view_idx,
            descriptor: view_desc,
            parent_ref: None,
            iosurface_id,
            shared_iosurface: false,
            vram_bytes: 0,
            shm_cache: None,
        };
        match self.insert_hosted_texture(process_ref, hosted) {
            Ok(ref_id) => Ok(Some((
                ref_id,
                view_desc,
                view_idx,
                TextureShareFlags {
                    in_shared_pool: true,
                    reused_existing: true,
                },
            ))),
            Err(e) => {
                if let Some(i) = view_idx {
                    self.release_unused_texture_index(i);
                }
                Err(e)
            }
        }
    }

    fn try_reuse_shared_iosurface(
        &self,
        process_ref: u64,
        iosurface_id: u32,
        desc: TextureDescriptor,
    ) -> Result<Option<CreatedTexture>, String> {
        let scope = self.process_scope(process_ref)?;
        let hit = self
            .surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lookup_shared_scoped(scope, iosurface_id, &desc);
        let Some((base_tex, _, base_desc, exact_format)) = hit else {
            return Ok(None);
        };
        if !exact_format {
            return self.try_create_shared_view(
                process_ref,
                iosurface_id,
                &base_tex,
                base_desc,
                desc,
            );
        }
        let quota = ResourceQuota::Texture { vram_bytes: 0 };
        let created = self.insert_resource(process_ref, quota, |proc, id| {
            let mut registry = self.surfaces.lock().unwrap_or_else(PoisonError::into_inner);
            let Some((texture, index, descriptor, true)) =
                registry.lookup_shared_scoped(scope, iosurface_id, &desc)
            else {
                return Ok(None);
            };
            registry.attach_holder_scoped(scope, iosurface_id, process_ref, id);
            drop(registry);
            proc.textures.insert(
                id,
                HostedTexture {
                    texture,
                    row: None,
                    index,
                    descriptor,
                    parent_ref: None,
                    iosurface_id,
                    shared_iosurface: true,
                    vram_bytes: 0,
                    shm_cache: None,
                },
            );
            Ok(Some((
                id,
                descriptor,
                index,
                TextureShareFlags {
                    in_shared_pool: true,
                    reused_existing: true,
                },
            )))
        })?;
        if created.is_none() {
            self.release_quota(scope, quota);
        }
        Ok(created)
    }

    /// Create or attach to a Metal texture (sharing `IOSurface` GPU backing across processes).
    ///
    /// # Errors
    /// Returns an error for invalid descriptors or device allocation failures.
    pub fn new_texture(
        &self,
        process_ref: u64,
        raw_desc: &[u8],
        is_iosurface: bool,
        iosurface_id: u32,
    ) -> Result<(u32, TextureDescriptor, Option<u32>, TextureShareFlags), String> {
        let desc = decode_texture_descriptor(raw_desc)?;
        match self.prepare_new_texture(process_ref, desc, is_iosurface, iosurface_id)? {
            PreparedNewTexture::Reused(reused) => Ok(reused),
            PreparedNewTexture::Allocate(prep) => {
                let orig_desc = prep.orig_desc;
                let reserved_idx = prep.reserved_idx;
                let alloc = match Self::alloc_device_texture_unlocked(&prep) {
                    Ok(a) => a,
                    Err(e) => {
                        self.release_unused_texture_index(reserved_idx);
                        return Err(e);
                    }
                };
                self.commit_new_texture(process_ref, orig_desc, is_iosurface, iosurface_id, alloc)
            }
        }
    }

    fn create_texture_view_inner(
        &self,
        process_ref: u64,
        base_tex_ref: u32,
        raw_pixel_format: u32,
        explicit: Option<(u32, u32, u32, u32, u32)>,
    ) -> Result<(u32, Option<u32>, TextureDescriptor), String> {
        let ctx = if explicit.is_some() {
            "new_texture_view_ex"
        } else {
            "new_texture_view"
        };
        let pixel_format = PixelFormat::try_from(raw_pixel_format)
            .map_err(|e| format!("{ctx}: invalid pixelFormat {raw_pixel_format}: {e}"))?;
        let (base_texture, base_desc) = {
            let handle = self.process(process_ref)?;
            let proc = &mut *handle.lock()?;
            let base = proc
                .textures
                .get(&base_tex_ref)
                .ok_or_else(|| format!("unknown base texture ref {base_tex_ref}"))?;
            (base.texture.clone(), base.descriptor)
        };
        let (tt, lvl_s, lvl_n, sl_s, sl_n) = resolve_view_subrange(ctx, base_desc, explicit)?;
        let idx = texture_needs_index(pixel_format, base_desc.usage)
            .then(|| self.alloc_texture_index())
            .transpose()?;
        let view = match base_texture.new_texture_view(
            pixel_format,
            tt,
            lvl_s..(lvl_s + lvl_n),
            sl_s..(sl_s + sl_n),
            idx,
        ) {
            Ok(view) => view,
            Err(e) => {
                if let Some(i) = idx {
                    self.release_unused_texture_index(i);
                }
                return Err(format!("{ctx} failed: {e}"));
            }
        };
        let desc = derived_view_descriptor(base_desc, pixel_format, tt, lvl_s, lvl_n, sl_n);
        let hosted = HostedTexture {
            texture: view,
            row: None,
            index: idx,
            descriptor: desc,
            parent_ref: Some(base_tex_ref),
            iosurface_id: 0,
            shared_iosurface: false,
            vram_bytes: 0,
            shm_cache: None,
        };
        let ref_id = match self.insert_hosted_texture(process_ref, hosted) {
            Ok(id) => id,
            Err(e) => {
                if let Some(i) = idx {
                    self.release_unused_texture_index(i);
                }
                return Err(e);
            }
        };
        Ok((ref_id, idx, desc))
    }

    /// Create a texture view inheriting base dimensions and slices.
    ///
    /// # Errors
    /// Returns an error if base texture or pixel format is invalid.
    pub fn new_texture_view(
        &self,
        process_ref: u64,
        base_tex_ref: u32,
        raw_pixel_format: u32,
    ) -> Result<(u32, Option<u32>, PixelFormat), String> {
        let (ref_id, idx, desc) =
            self.create_texture_view_inner(process_ref, base_tex_ref, raw_pixel_format, None)?;
        Ok((ref_id, idx, desc.pixel_format))
    }

    /// Create a texture view with explicit mip level and slice subranges.
    ///
    /// # Errors
    /// Returns an error if ranges exceed base texture bounds or enums are invalid.
    pub fn new_texture_view_ex(
        &self,
        process_ref: u64,
        req: &TextureViewExReq,
    ) -> Result<(u32, Option<u32>, TextureDescriptor), String> {
        self.create_texture_view_inner(
            process_ref,
            req.base_ref,
            req.pixel_format,
            Some((
                req.texture_type,
                req.level_start,
                req.level_len,
                req.slice_start,
                req.slice_len,
            )),
        )
    }

    /// Snapshot conflicting in-flight CBs and the buffer under the process lock.
    ///
    /// # Errors
    /// Returns an error if `process_ref` or `buffer_ref` is unknown, or an async CB failed.
    pub(crate) fn prepare_sync_buffer(
        &self,
        proc: &mut ProcessState,
        buffer_ref: u32,
        write_from_host: bool,
    ) -> Result<(Vec<CommandBuffer>, Buffer), String> {
        self.reap_completed(proc)?;
        let buffer = proc
            .buffers
            .get(&buffer_ref)
            .ok_or_else(|| format!("unknown buffer ref {buffer_ref}"))?
            .buffer
            .clone();
        let pending = pending_for_buffers(proc, &[buffer_ref], !write_from_host, 0);
        Ok((pending, buffer))
    }

    /// Wait for pending GPU work and copy `bytes` into `buffer` at `offset` (no `VulkanHost` lock).
    ///
    /// # Errors
    /// Returns an error on GPU failure, out-of-bounds write, or non-host-visible buffer.
    pub(crate) fn finish_sync_buffer_in(
        pending_cbs: &[CommandBuffer],
        buffer: &Buffer,
        buffer_ref: u32,
        offset: u64,
        bytes: &[u8],
    ) -> Result<usize, String> {
        wait_all_cbs(pending_cbs)?;
        let contents = buffer.contents().ok_or_else(|| {
            format!("sync_buffer_in: buffer ref {buffer_ref} is not host-visible")
        })?;
        let buf_len = buffer.length();
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| "sync_buffer_in: offset + len overflows u64".to_owned())?;
        if end > buf_len {
            return Err(format!(
                "sync_buffer_in: range {offset}..{end} exceeds buffer length {buf_len}"
            ));
        }
        if !bytes.is_empty() {
            let off_usize = usize::try_from(offset)
                .map_err(|_| format!("sync_buffer_in: offset {offset} exceeds usize"))?;
            // SAFETY: `off_usize <= buf_len` and `contents` covers `buf_len` bytes.
            let dst_ptr = unsafe { contents.as_ptr().add(off_usize) };
            // SAFETY: `dst_ptr` has `bytes.len()` writable bytes disjoint from `bytes`.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
            }
        }
        Ok(bytes.len())
    }

    /// Wait for pending GPU work and read Shared Vulkan `buffer` back to host (no `VulkanHost` lock).
    ///
    /// # Errors
    /// Returns an error on GPU failure, private buffer, or exceeded length limits.
    pub(crate) fn finish_sync_buffer_out(
        pending_cbs: &[CommandBuffer],
        buffer: &Buffer,
        buffer_ref: u32,
        max_bytes: u64,
    ) -> Result<Vec<u8>, String> {
        wait_all_cbs(pending_cbs)?;
        let contents = buffer.contents().ok_or_else(|| {
            format!("sync_buffer_out: buffer ref {buffer_ref} is not host-visible")
        })?;
        let buf_len = buffer.length();
        if buf_len > max_bytes || buf_len > MAX_RESP_PAYLOAD as u64 {
            return Err(format!(
                "sync_buffer_out: buffer length {buf_len} exceeds limit (max_bytes={max_bytes})"
            ));
        }
        let len = usize::try_from(buf_len)
            .map_err(|_| format!("sync_buffer_out: buffer length {buf_len} exceeds usize"))?;
        // SAFETY: `contents` points to `len` host-mapped bytes of the Shared Vulkan buffer.
        let slice = unsafe { std::slice::from_raw_parts(contents.as_ptr(), len) };
        Ok(slice.to_vec())
    }

    /// Read Shared Vulkan buffer bytes back to host (drains in-flight GPU work first).
    ///
    /// # Errors
    /// Returns an error if buffer is private or `buf_len` exceeds `max_bytes` / `MAX_RESP_PAYLOAD`.
    #[cfg(test)]
    pub fn sync_buffer_out(
        &self,
        process_ref: u64,
        buffer_ref: u32,
        max_bytes: u64,
    ) -> Result<Vec<u8>, String> {
        let (pending, buffer) =
            self.prepare_sync_buffer(&mut *self.process(process_ref)?.lock()?, buffer_ref, false)?;
        Self::finish_sync_buffer_out(&pending, &buffer, buffer_ref, max_bytes)
    }

    /// Report whether `(process_ref, buffer_ref)` requires GPU completion drain before guest shmem reads.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_guest_shmem_buffer(&self, process_ref: u64, buffer_ref: u32) -> bool {
        self.process(process_ref).is_ok_and(|handle| {
            handle.lock().is_ok_and(|proc| {
                proc.buffers
                    .get(&buffer_ref)
                    .is_some_and(HostedBuffer::needs_gpu_write_drain)
            })
        })
    }

    pub(crate) fn written_buffer_tag(proc: &ProcessState, buffer_ref: u32) -> u32 {
        proc.buffers
            .get(&buffer_ref)
            .map_or(0, HostedBuffer::async_writeback_tag)
    }

    /// Copy GPU buffer contents into its guest `MmapShared` mapping and refresh `last_shmem_hash`.
    ///
    /// Returns `Ok(0)` if the buffer has already been released.
    ///
    /// # Errors
    /// Returns an error if the shared buffer has no host mapping or mapping bounds fail.
    pub(crate) fn finish_sync_buffer_to_shmem(
        proc: &mut ProcessState,
        buffer_ref: u32,
    ) -> Result<usize, String> {
        let Some(hosted) = proc.buffers.get_mut(&buffer_ref) else {
            return Ok(0);
        };
        hosted.sync_to_guest_shmem()
    }

    /// Submit `segment_count` encoded segments to `queue_ref` (blocking shmem writeback when needed).
    ///
    /// # Errors
    /// Returns an error on malformed segments, unknown refs, or queue/device failure.
    #[cfg(test)]
    pub fn submit_command_buffer(
        &self,
        process_ref: u64,
        queue_ref: u32,
        cmd_buf_ref: u32,
        segment_count: usize,
        payload: &[u8],
    ) -> Result<SubmitResult, String> {
        self.submit_command_buffer_with_options(
            process_ref,
            queue_ref,
            cmd_buf_ref,
            segment_count,
            payload,
            false,
        )
    }

    /// Submit `segment_count` encoded segments to `queue_ref` with optional async shmem writeback.
    ///
    /// # Errors
    /// Returns an error on malformed segments, unknown refs, or queue/device failure.
    #[cfg(test)]
    pub(crate) fn submit_command_buffer_with_options(
        &self,
        process_ref: u64,
        queue_ref: u32,
        _cmd_buf_ref: u32,
        segment_count: usize,
        payload: &[u8],
        async_shmem_writeback: bool,
    ) -> Result<SubmitResult, String> {
        let ref_bufs =
            crate::command_buffer::collect_referenced_buffer_refs(segment_count, payload);
        let prep = self.prepare_submit(
            &mut *self.process(process_ref)?.lock()?,
            ref_bufs.as_deref(),
            segment_count,
            payload,
        )?;
        for slot in &prep.pending_pipelines {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "pipeline failure surfaces cleanly during submit encoding"
            )]
            let _ = slot.wait_ready();
        }
        let t_wait = Instant::now();
        wait_all_cbs(&prep.pending_cbs)?;
        let wait_us = if prep.pending_cbs.is_empty() {
            0
        } else {
            u64::try_from(t_wait.elapsed().as_micros()).unwrap_or(u64::MAX)
        };
        let mut completed = DeferredReleases::default();
        let outcome = self.encode_and_commit_submit(
            &mut *self.process(process_ref)?.lock()?,
            queue_ref,
            segment_count,
            payload,
            async_shmem_writeback,
            &prep.dirty_shmem,
            wait_us,
            prep.prep_us,
            &mut completed,
        );
        if let Ok(SubmitStepOutcome::Done(_, _, pending)) = &outcome {
            wait_all_cbs(pending)?;
        }
        self.apply_deferred_releases_sync(completed);
        match outcome? {
            SubmitStepOutcome::Done(res, _, _) => Ok(res),
            SubmitStepOutcome::NeedSyncWriteback(wb) => {
                let res = self.wait_sync_writeback(&self.process(process_ref)?, &wb)?;
                Self::finish_sync_writeback_deferred(&mut *self.process(process_ref)?.lock()?, res)
            }
        }
    }

    fn try_rename_dirty_buffers(
        device: &Device,
        proc: &mut ProcessState,
        dirty_shmem: &[DirtyShmemEntry],
    ) -> Vec<u32> {
        let mut stall_refs = Vec::new();
        for &(buf_ref, _) in dirty_shmem {
            let (any_touched, any_written) = proc.in_flight_read_status(buf_ref);
            if any_written {
                stall_refs.push(buf_ref);
                continue;
            }
            if !any_touched {
                continue;
            }
            let Some((len, is_shared_shmem)) = proc.buffers.get(&buf_ref).map(|h| {
                let mode = (h.options >> 4) & 0xf;
                (h.buffer.length(), h.has_guest_shmem() && mode == 0)
            }) else {
                continue;
            };
            if !is_shared_shmem
                || len == 0
                || len > MAX_RENAME_BUFFER_BYTES
                || proc.arguments.is_addressed(buf_ref)
            {
                stall_refs.push(buf_ref);
                continue;
            }
            let replacement = if let Some(spare) = proc.take_spare_buffer(len) {
                Some(spare)
            } else if let Ok(block) = device.take_block(MemoryClass::Shared, len.max(4096)) {
                device
                    .new_buffer(block.id, 0, len, None)
                    .ok()
                    .map(|buffer| RetiredBuffer { buffer, block })
            } else {
                None
            };
            let Some(rep) = replacement else {
                stall_refs.push(buf_ref);
                continue;
            };
            let Some(hosted) = proc.buffers.get_mut(&buf_ref) else {
                stall_refs.push(buf_ref);
                continue;
            };
            let old = RetiredBuffer {
                buffer: std::mem::replace(&mut hosted.buffer, rep.buffer),
                block: std::mem::replace(&mut hosted.block, rep.block),
            };
            if hosted.sync_from_guest_shmem().is_err()
                || proc.detach_in_flight_buffer_read(buf_ref, old).is_some()
            {
                stall_refs.push(buf_ref);
            }
        }
        stall_refs
    }

    pub(crate) fn prepare_submit(
        &self,
        proc: &mut ProcessState,
        ref_bufs: Option<&[u32]>,
        segment_count: usize,
        payload: &[u8],
    ) -> Result<PreparedSubmit, String> {
        let t_prep = Instant::now();
        let max_in_flight = self.submit_limit;
        let device = &self.device;
        let mut prep = {
            self.reap_completed(proc)?;
            let pending_pipelines = collect_proc_pending_pipelines(proc, segment_count, payload);
            let dirty_shmem = collect_dirty_shmem_bufs(proc, ref_bufs)?;
            let stall_refs = Self::try_rename_dirty_buffers(device, proc, &dirty_shmem);
            let excess = (proc.in_flight.len() + 1).saturating_sub(max_in_flight);
            let pending_cbs = pending_for_buffers(proc, &stall_refs, false, excess);
            PreparedSubmit {
                pending_pipelines,
                pending_cbs,
                dirty_shmem,
                prep_us: 0,
            }
        };
        prep.prep_us = u64::try_from(t_prep.elapsed().as_micros()).unwrap_or(u64::MAX);
        Ok(prep)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "GPU submission encoding merges prepared shmem syncs, pipeline waits, and writeback classification"
    )]
    pub(crate) fn encode_and_commit_submit(
        &self,
        proc: &mut ProcessState,
        queue_ref: u32,
        segment_count: usize,
        payload: &[u8],
        async_shmem_writeback: bool,
        dirty_shmem: &[DirtyShmemEntry],
        prior_wait_us: u64,
        prep_us: u64,
        completed: &mut DeferredReleases,
    ) -> Result<SubmitStepOutcome, String> {
        let sync_res = {
            proc.reap_completed_into(completed)?;
            apply_dirty_shmem_and_encode(proc, queue_ref, segment_count, payload, dirty_shmem)?
        };
        Ok(self.commit_encoded_submit(
            proc,
            sync_res,
            async_shmem_writeback,
            prior_wait_us,
            prep_us,
            completed,
        ))
    }

    fn commit_encoded_submit(
        &self,
        proc: &mut ProcessState,
        sync_res: EncodedSubmit,
        async_shmem_writeback: bool,
        prior_wait_us: u64,
        prep_us: u64,
        completed: &mut DeferredReleases,
    ) -> SubmitStepOutcome {
        let (cb, report, sync_in_us, encode_us) = sync_res;

        let dedup_bufs = dedup_refs(report.gpu_written_buffers);
        let dedup_touched = dedup_refs(report.gpu_touched_buffers);
        let (touched_tex, dedup_tex) = collect_submit_texture_sets(
            proc,
            &self.surfaces,
            proc.pref,
            &report.gpu_touched_textures,
            &report.gpu_written_textures,
        );
        let counts = [report.passes, report.draws, report.blits, report.dispatches];
        let sync_host_import = any_buffer_is_host_imported(proc, &dedup_touched);
        let sync = sync_host_import
            || (!async_shmem_writeback && any_buffer_needs_gpu_write_drain(proc, &dedup_bufs));
        let mut submission = InFlightSubmission {
            sync_token: None,
            cb,
            touched_buffers: dedup_touched,
            written_buffers: dedup_bufs,
            touched_textures: touched_tex,
            deferred_texture_indices: Vec::new(),
            deferred_sampler_indices: Vec::new(),
            deferred_pending_pipelines: Vec::new(),
            deferred_buffers: Vec::new(),
        };
        if sync {
            let sync_token = Arc::new(());
            submission.sync_token = Some(Arc::clone(&sync_token));
            let wb = PendingSyncWriteback {
                sync_token,
                cb: submission.cb.clone(),
                prior_cbs: pending_prefix(proc, proc.in_flight.len()),
                counts,
                gpu_written_buffers: submission.written_buffers.clone(),
                gpu_written_textures: dedup_tex,
                sync_in_us,
                encode_us,
                prior_wait_us,
                prep_us,
            };
            // Teardown and conflicting transfers must also see synchronous work.
            proc.in_flight.push_back(submission);
            return SubmitStepOutcome::NeedSyncWriteback(wb);
        }
        let tags =
            collect_written_buf_tags(proc, &submission.written_buffers, async_shmem_writeback);
        let (mut res, pending) = submit_pipelined(
            proc,
            self.submit_limit,
            submission,
            counts,
            dedup_tex,
            (sync_in_us, encode_us, prep_us),
            completed,
        );
        res.wait_us = res.wait_us.saturating_add(prior_wait_us);
        SubmitStepOutcome::Done(res, tags, pending)
    }

    pub(crate) fn wait_sync_writeback(
        &self,
        handle: &ProcessHandle,
        wb: &PendingSyncWriteback,
    ) -> Result<SubmitResult, String> {
        let result = Self::wait_sync_result(wb)?;
        // A refused wait or a failed predecessor can also produce status 5.
        // Only retire this submission if its own failure is terminal.
        if result.status == 5
            && wb.cb.status() == CommandBufferStatus::Error
            && let Ok(mut proc) = handle.lock()
            && let Some(index) = proc.in_flight.iter().position(|entry| {
                entry
                    .sync_token
                    .as_ref()
                    .is_some_and(|token| Arc::ptr_eq(token, &wb.sync_token))
            })
            && let Some(mut failed) = proc.in_flight.remove(index)
        {
            let mut released = DeferredReleases::default();
            released.append_from(&mut failed);
            self.retire_completed(released);
        }
        Ok(result)
    }

    fn wait_sync_result(wb: &PendingSyncWriteback) -> Result<SubmitResult, String> {
        let t_wait = Instant::now();
        let prior = wait_all_cbs(&wb.prior_cbs);
        let wait_res = wb.cb.wait_until_completed();
        let wait_us = u64::try_from(t_wait.elapsed().as_micros())
            .unwrap_or(u64::MAX)
            .saturating_add(wb.prior_wait_us);
        let (status, error) = match (prior, wait_res, wb.cb.status()) {
            (Ok(()), Ok(()), CommandBufferStatus::Completed) => (4u32, 0u32),
            _ => (5u32, 1u32),
        };
        let copy_written = |refs: &[u32]| -> Result<Vec<u32>, String> {
            let mut written = Vec::new();
            if status == 4 {
                written
                    .try_reserve_exact(refs.len())
                    .map_err(|err| format!("allocate sync writeback refs: {err}"))?;
                written.extend_from_slice(refs);
            }
            Ok(written)
        };
        let [passes, draws, blits, dispatches] = wb.counts;
        Ok(SubmitResult {
            status,
            error,
            passes,
            draws,
            blits,
            dispatches,
            gpu_written_buffers: copy_written(&wb.gpu_written_buffers)?,
            gpu_written_textures: copy_written(&wb.gpu_written_textures)?,
            sync_in_us: wb.sync_in_us,
            encode_us: wb.encode_us,
            wait_us,
            sync_out_us: 0,
            prep_us: wb.prep_us,
        })
    }

    pub(crate) fn prepare_writeback(
        &self,
        proc: &mut ProcessState,
        written: &[u32],
    ) -> Result<(Vec<CommandBuffer>, ()), String> {
        self.reap_completed(proc)?;
        Ok((pending_for_buffers(proc, written, true, 0), ()))
    }

    pub(crate) fn finish_sync_writeback_deferred(
        proc: &mut ProcessState,
        mut res: SubmitResult,
    ) -> Result<SubmitResult, String> {
        if res.status != 4 {
            return Ok(res);
        }

        let t_sync_out = Instant::now();
        for &buf_ref in &res.gpu_written_buffers {
            if let Some(hosted) = proc.buffers.get_mut(&buf_ref) {
                hosted
                    .sync_to_guest_shmem()
                    .map_err(|e| format!("sync_to_guest_shmem(buf_ref={buf_ref}) failed: {e}"))?;
            }
        }
        res.sync_out_us = u64::try_from(t_sync_out.elapsed().as_micros()).unwrap_or(u64::MAX);
        Ok(res)
    }

    /// Create a Metal sampler state.
    ///
    /// # Errors
    /// Returns an error for invalid descriptor or sampler heap exhaustion.
    pub fn new_sampler(&self, process_ref: u64, raw_desc: &[u8]) -> Result<(u32, u32), String> {
        let handle = self.process(process_ref)?;
        let desc = decode_sampler_descriptor(raw_desc)?;
        let idx = self.alloc_index(&self.sampler_indices)?;
        let result = handle.lock().and_then(|mut proc| {
            let ref_id = proc.alloc_ref()?;
            let sampler = self
                .device
                .new_sampler_state(&desc, idx)
                .map_err(|e| format!("new_sampler_state failed: {e}"))?;
            proc.samplers.insert(
                ref_id,
                HostedSampler {
                    sampler,
                    index: idx,
                },
            );
            Ok((ref_id, idx))
        });
        if result.is_err() {
            release_sampler_indices(&self.sampler_indices, vec![idx]);
        }
        result
    }

    /// Create a Metal depth/stencil state.
    ///
    /// # Errors
    /// Returns an error for unknown process or malformed descriptor.
    pub fn new_depth_stencil(&self, process_ref: u64, raw_desc: &[u8]) -> Result<u32, String> {
        let handle = self.process(process_ref)?;
        let desc = decode_depth_stencil_descriptor(raw_desc)?;
        let mut proc = handle.lock()?;
        let ds = self.device.new_depth_stencil_state(&desc);
        let ref_id = proc.alloc_ref()?;
        proc.depth_stencils.insert(ref_id, ds);
        Ok(ref_id)
    }

    /// Create a Metal fence.
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown.
    pub fn new_fence(&self, process_ref: u64) -> Result<u32, String> {
        let handle = self.process(process_ref)?;
        let mut proc = handle.lock()?;
        let fence = self.device.new_fence();
        let ref_id = proc.alloc_ref()?;
        proc.fences.insert(ref_id, fence);
        Ok(ref_id)
    }

    /// Parse a single-function AIR metallib without holding [`VulkanHost`], backed by a shared
    /// content-verified cache across processes.
    ///
    /// # Errors
    /// Returns an error if parsing fails or the metallib does not hold one function.
    pub(crate) fn parse_function_ir(
        ir_bytes: &[u8],
    ) -> Result<(Function, String, FunctionStage), String> {
        const MAX_CACHE_BYTES: usize = 2 * 1024 * 1024;
        let cacheable = ir_bytes.len() <= MAX_CACHE_BYTES;
        let ir_hash = if cacheable {
            let h = hash_shmem_128(ir_bytes);
            if let Some(hit) = lookup_cached_function(h, ir_bytes) {
                return Ok(hit);
            }
            Some(h)
        } else {
            None
        };
        let lib = Library::parse(ir_bytes).map_err(|e| format!("Library::parse failed: {e}"))?;
        let infos: Vec<_> = lib.functions().collect();
        let [info] = infos.as_slice() else {
            return Err(format!(
                "new_function: expected single-function metallib, found {} functions",
                infos.len()
            ));
        };
        let name = info.name.to_owned();
        let stage = info.stage;
        let function = lib
            .function(&name)
            .map_err(|e| format!("Library::function({name:?}) failed: {e}"))?;
        if let Some(h) = ir_hash {
            insert_cached_function(h, ir_bytes, &function, &name, stage);
        }
        Ok((function, name, stage))
    }

    /// Insert a previously parsed AIR `Function` into `process_ref`.
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown or ref allocation fails.
    pub(crate) fn insert_parsed_function(
        &self,
        process_ref: u64,
        parsed: (Function, String, FunctionStage),
    ) -> Result<(u32, String, FunctionStage), String> {
        let (function, name, stage) = parsed;
        let handle = self.process(process_ref)?;
        let proc = &mut *handle.lock()?;
        let ref_id = proc.alloc_ref()?;
        proc.functions.insert(
            ref_id,
            HostedFunction {
                function,
                name: name.clone(),
                stage,
            },
        );
        Ok((ref_id, name, stage))
    }

    /// Parse a single-function AIR metallib blob and retain its compiled `Function`.
    ///
    /// # Errors
    /// Returns an error if metallib parsing fails or does not hold exactly one function.
    #[cfg(test)]
    pub fn new_function(
        &self,
        process_ref: u64,
        ir_bytes: &[u8],
    ) -> Result<(u32, String, FunctionStage), String> {
        self.process_scope(process_ref)?;
        let parsed = Self::parse_function_ir(ir_bytes)?;
        self.insert_parsed_function(process_ref, parsed)
    }

    /// Decode a render pipeline descriptor under the process lock so Vulkan compile can run lock-free.
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown or descriptor decoding fails.
    pub(crate) fn prepare_render_pipeline(
        &self,
        proc: &mut ProcessState,
        raw_cpl: &[u8],
    ) -> Result<PreparedRenderPipeline, String> {
        let (desc, label) = decode::decode_render_pipeline_descriptor(raw_cpl, &proc.functions)?;
        Ok(PreparedRenderPipeline {
            device: self.device.clone(),
            sampler_indices: Arc::clone(&self.sampler_indices),
            desc,
            label,
        })
    }

    /// Lower and create a prepared render pipeline state without blocking on `finish_pipeline()`.
    ///
    /// # Errors
    /// Returns an error if Vulkan pipeline state creation fails.
    pub(crate) fn compile_render_pipeline(
        prep: &PreparedRenderPipeline,
    ) -> Result<CompiledRenderPipeline, String> {
        let mut allocated = Vec::new();
        let sampler_pool = &prep.sampler_indices;
        let state = match prep
            .device
            .new_render_pipeline_state(&prep.desc, |samplers| {
                alloc_constexpr_samplers(sampler_pool, &mut allocated, samplers)
            }) {
            Ok(state) => state,
            Err(e) => {
                release_sampler_indices(sampler_pool, allocated);
                return Err(format!("new_render_pipeline_state failed: {e}"));
            }
        };
        Ok(CompiledRenderPipeline { state, allocated })
    }

    /// Validate a render pipeline descriptor and reserve a pending slot for async worker compile.
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown, descriptor decoding fails, or ref allocation fails.
    pub(crate) fn prepare_and_reserve_render_pipeline(
        &self,
        process_ref: u64,
        raw_cpl: &[u8],
    ) -> Result<
        (
            u32,
            String,
            PreparedRenderPipeline,
            Arc<AsyncRenderPipeline>,
        ),
        String,
    > {
        let handle = self.process(process_ref)?;
        let proc = &mut *handle.lock()?;
        let ref_id = proc.alloc_ref()?;
        let prep = self.prepare_render_pipeline(proc, raw_cpl)?;
        let slot =
            AsyncRenderPipeline::new_pending(Some(Arc::clone(&proc.pending_render_pipelines)));
        let label = prep.label.clone();
        proc.render_pipelines.insert(
            ref_id,
            HostedRenderPipeline {
                async_pipe: Arc::clone(&slot),
                _label: label.clone(),
            },
        );
        Ok((ref_id, label, prep, slot))
    }

    /// Decode a compute pipeline descriptor under the process lock so Vulkan compile can run lock-free.
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown or descriptor decoding fails.
    pub(crate) fn prepare_compute_pipeline(
        &self,
        process_ref: u64,
        raw_cpl: &[u8],
    ) -> Result<PreparedComputePipeline, String> {
        let handle = self.process(process_ref)?;
        let proc = &mut *handle.lock()?;
        let (desc, label) = decode::decode_compute_pipeline_descriptor(raw_cpl, &proc.functions)?;
        Ok(PreparedComputePipeline {
            device: self.device.clone(),
            sampler_indices: Arc::clone(&self.sampler_indices),
            desc,
            label,
        })
    }

    /// Lower and create a prepared compute pipeline state without blocking on `finish_pipeline()`.
    ///
    /// # Errors
    /// Returns an error if Vulkan pipeline state creation fails.
    pub(crate) fn compile_compute_pipeline(
        prep: PreparedComputePipeline,
    ) -> Result<CompiledComputePipeline, String> {
        let mut allocated = Vec::new();
        let sampler_pool = &prep.sampler_indices;
        let state = match prep
            .device
            .new_compute_pipeline_state(&prep.desc, |samplers| {
                alloc_constexpr_samplers(sampler_pool, &mut allocated, samplers)
            }) {
            Ok(state) => state,
            Err(e) => {
                release_sampler_indices(sampler_pool, allocated);
                return Err(format!("new_compute_pipeline_state failed: {e}"));
            }
        };
        Ok(CompiledComputePipeline {
            state,
            allocated,
            label: prep.label,
            sampler_indices: prep.sampler_indices,
        })
    }

    /// Commit a compiled compute pipeline state into `process_ref`, returning metrics and state for async finishing.
    ///
    /// # Errors
    /// Returns an error if `process_ref` was released while compiling or ref allocation fails.
    pub(crate) fn commit_compute_pipeline(
        &self,
        process_ref: u64,
        compiled: CompiledComputePipeline,
    ) -> Result<(u32, String, [u8; 24], ComputePipelineState), String> {
        let CompiledComputePipeline {
            state,
            allocated,
            label,
            sampler_indices,
        } = compiled;
        let mut indices = allocated;
        let result = self.insert_resource(process_ref, ResourceQuota::None, |proc, ref_id| {
            let max_threads = u16::try_from(
                state
                    .max_total_threads_per_threadgroup()
                    .min(u32::from(u16::MAX)),
            )
            .unwrap_or(u16::MAX);
            let reply24 = pack_compute_reply24(
                ref_id,
                max_threads,
                state.thread_execution_width(),
                u64::from(state.static_threadgroup_memory_length()),
            );
            let finish_state = state.clone();
            proc.compute_pipelines.insert(
                ref_id,
                HostedComputePipeline {
                    state,
                    constexpr_sampler_indices: std::mem::take(&mut indices),
                    _label: label.clone(),
                },
            );
            Ok((ref_id, label, reply24, finish_state))
        });
        if result.is_err() {
            release_sampler_indices(&sampler_indices, indices);
        }
        result
    }

    /// Compile and register a compute pipeline state, returning a 24-byte metrics header.
    ///
    /// # Errors
    /// Returns an error if decoding or shader/pipeline compilation fails.
    #[cfg(test)]
    pub fn new_compute_pipeline(
        &self,
        process_ref: u64,
        raw_cpl: &[u8],
    ) -> Result<(u32, String, [u8; 24]), String> {
        let prep = self.prepare_compute_pipeline(process_ref, raw_cpl)?;
        let compiled = Self::compile_compute_pipeline(prep)?;
        let (ref_id, label, reply24, finish_state) =
            self.commit_compute_pipeline(process_ref, compiled)?;
        self.finisher.enqueue_compute(finish_state);
        Ok((ref_id, label, reply24))
    }

    /// Snapshot texture handle and pending work so upload/drain can run outside [`VulkanHost`].
    ///
    /// # Errors
    /// Returns an error if command payload or `process_ref`/texture lookup fails.
    pub(crate) fn prepare_replace_region(
        &self,
        process_ref: u64,
        cmd_bytes: &[u8],
        shm_lookup: Option<(u64, u64, usize)>,
    ) -> Result<PreparedReplaceRegion, String> {
        let cmd = decode::decode_texture_region_cmd(cmd_bytes, 2)?;
        let mut deferred = DeferredReleases::default();
        let (client_scope, texture, iosurface_id, cached_shm, mut pending_cbs) = {
            let handle = self.process(process_ref)?;
            let proc = &mut *handle.lock()?;
            let client_scope = proc.client_scope;
            self.reap_completed(proc)?;
            let target_refs = texture_family_refs(proc, cmd.tex_ref);
            let hosted = proc
                .textures
                .get(&cmd.tex_ref)
                .ok_or_else(|| format!("unknown texture ref {}", cmd.tex_ref))?;
            let (texture, iosurface_id) = (hosted.texture.clone(), hosted.iosurface_id);
            let cached_shm = shm_lookup.and_then(|(dev, ino, min_len)| {
                hosted.shm_cache.as_ref().and_then(|(c_dev, c_ino, map)| {
                    (*c_dev == dev && *c_ino == ino && map.len() >= min_len)
                        .then(|| Arc::clone(map))
                })
            });
            let (cbs, d) = proc.take_in_flight_for_texture(&target_refs);
            deferred.merge(d);
            (client_scope, texture, iosurface_id, cached_shm, cbs)
        };
        if iosurface_id != 0 {
            let (holders, released_idx) = {
                let mut surfaces = self.surfaces.lock().unwrap_or_else(PoisonError::into_inner);
                let holders = surfaces.holders_scoped(client_scope, iosurface_id);
                let released_idx = surfaces.clear_gpu_dirty_scoped(client_scope, iosurface_id);
                (holders, released_idx)
            };
            drain_iosurface_holders(
                self,
                &holders,
                Some(process_ref),
                &mut pending_cbs,
                &mut deferred,
            );
            if let Some(idx) = released_idx {
                deferred.texture_indices.push(idx);
            }
        }
        Ok(PreparedReplaceRegion {
            cmd,
            texture,
            client_scope,
            iosurface_id,
            pending_cbs,
            cached_shm,
            deferred,
        })
    }

    pub(crate) fn drain_replace_region_conflicts(
        &self,
        process_ref: u64,
        prep: &mut PreparedReplaceRegion,
    ) -> Vec<CommandBuffer> {
        let mut cbs = Vec::new();
        if prep.iosurface_id != 0 {
            let holders = self
                .surfaces
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .holders_scoped(prep.client_scope, prep.iosurface_id);
            drain_iosurface_holders(
                self,
                &holders,
                Some(process_ref),
                &mut cbs,
                &mut prep.deferred,
            );
        }
        cbs
    }

    pub(crate) fn upload_prepared_region(
        proc: &mut ProcessState,
        prep: &mut PreparedReplaceRegion,
        mapping: Option<(u64, u64, Arc<MmapReadOnly>)>,
        pixels: &[u8],
    ) -> Result<(u32, usize), String> {
        let hosted = proc
            .textures
            .get_mut(&prep.tex_ref())
            .ok_or_else(|| format!("unknown texture ref {}", prep.tex_ref()))?;
        if mapping.is_some() {
            hosted.shm_cache = mapping;
        }
        Self::upload_replace_region(prep, pixels)
    }

    /// Upload pixels into the prepared texture without draining CBs (caller already drained them).
    ///
    /// # Errors
    /// Returns an error on `Texture::replace_region` failure.
    pub(crate) fn upload_replace_region(
        prep: &PreparedReplaceRegion,
        pixels: &[u8],
    ) -> Result<(u32, usize), String> {
        prep.texture
            .replace_region(
                prep.cmd.region,
                prep.cmd.level,
                prep.cmd.slice,
                HostBytes::from(pixels),
                prep.cmd.bytes_per_row,
                prep.cmd.bytes_per_image,
            )
            .map_err(|e| format!("Texture::replace_region failed: {e}"))?;
        Ok((prep.cmd.tex_ref, pixels.len()))
    }

    /// Drain pending GPU work and upload pixels into the prepared texture (no [`VulkanHost`] lock).
    ///
    /// # Errors
    /// Returns an error on GPU failure or `Texture::replace_region` error.
    #[cfg(test)]
    pub(crate) fn finish_replace_region(
        prep: &PreparedReplaceRegion,
        pixels: &[u8],
    ) -> Result<(u32, usize), String> {
        wait_all_cbs(&prep.pending_cbs)?;
        Self::upload_replace_region(prep, pixels)
    }

    /// Upload CPU pixel bytes into a Shared texture region (drains in-flight GPU work first).
    ///
    /// # Errors
    /// Returns an error if texture is unknown or `replace_region` fails.
    #[cfg(test)]
    pub fn replace_region(
        &self,
        process_ref: u64,
        cmd_bytes: &[u8],
    ) -> Result<(u32, usize), String> {
        let pixels = slice_checked(cmd_bytes, 92, cmd_bytes.len(), "replace_region pixels")?;
        let prep = self.prepare_replace_region(process_ref, cmd_bytes, None)?;
        let result = Self::finish_replace_region(&prep, pixels);
        self.apply_deferred_releases_sync(prep.deferred);
        result
    }

    /// Snapshot the texture handle, read span and pending work under the process lock.
    ///
    /// # Errors
    /// Returns an error if read span exceeds limits or texture lookup fails.
    pub(crate) fn prepare_get_bytes(
        &self,
        proc: &mut ProcessState,
        cmd_bytes: &[u8],
        max_bytes: u64,
    ) -> Result<PreparedGetBytes, String> {
        let cmd = decode::decode_texture_region_cmd(cmd_bytes, 5)?;
        self.reap_completed(proc)?;
        let target_refs = texture_family_refs(proc, cmd.tex_ref);
        let hosted = proc
            .textures
            .get(&cmd.tex_ref)
            .ok_or_else(|| format!("unknown texture ref {}", cmd.tex_ref))?;
        let read_len = compute_get_bytes_len(&self.device, hosted, &cmd, max_bytes)?;
        let texture = hosted.texture.clone();
        let count = proc
            .in_flight
            .iter()
            .rposition(|entry| {
                target_refs
                    .iter()
                    .any(|id| entry.touched_textures.contains(id))
            })
            .map_or(0, |idx| idx + 1);
        let pending_cbs = pending_prefix(proc, count);
        Ok(PreparedGetBytes {
            cmd,
            texture,
            read_len,
            pending_cbs,
        })
    }

    /// Drain pending GPU work and read back CPU pixels (no [`VulkanHost`] lock).
    ///
    /// # Errors
    /// Returns an error on GPU failure or `Texture::get_bytes` error.
    pub(crate) fn finish_get_bytes(prep: &PreparedGetBytes) -> Result<(u32, Vec<u8>), String> {
        wait_all_cbs(&prep.pending_cbs)?;
        let mut buf = vec![0u8; prep.read_len];
        prep.texture
            .get_bytes(
                &mut buf,
                prep.cmd.bytes_per_row,
                prep.cmd.bytes_per_image,
                prep.cmd.region,
                prep.cmd.level,
                prep.cmd.slice,
            )
            .map_err(|e| format!("Texture::get_bytes failed: {e}"))?;
        Ok((prep.cmd.tex_ref, buf))
    }

    /// Read back CPU pixel bytes from a Shared texture region (drains in-flight GPU work first).
    ///
    /// # Errors
    /// Returns an error if texture is non-shared, read span exceeds limits, or `get_bytes` fails.
    #[cfg(test)]
    pub fn get_bytes(
        &self,
        process_ref: u64,
        cmd_bytes: &[u8],
        max_bytes: u64,
    ) -> Result<(u32, Vec<u8>), String> {
        let prep = self.prepare_get_bytes(
            &mut *self.process(process_ref)?.lock()?,
            cmd_bytes,
            max_bytes,
        )?;
        let result = Self::finish_get_bytes(&prep);
        self.reap_completed(&mut *self.process(process_ref)?.lock()?)?;
        result
    }

    /// Parse batched `OP_SYNC_BUFFERS_BATCH` entries and snapshot `in_flight` + `Buffer` handles.
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown, payload is malformed, or any buffer fails checks.
    pub(crate) fn prepare_sync_buffers_batch<'a>(
        &self,
        proc: &mut ProcessState,
        payload: &'a [u8],
    ) -> Result<(Vec<CommandBuffer>, Vec<PreparedBatchBuffer<'a>>), String> {
        let count = u32_le(payload, 0)? as usize;
        let (pending_cbs, entries) = {
            self.reap_completed(proc)?;
            let mut entries = Vec::with_capacity(count);
            let mut batch_refs = Vec::with_capacity(count);
            let mut off = 4usize;
            for idx in 0..count {
                let buf_ref = u32_le(payload, off)?;
                let byte_len = u32_le(payload, off + 4)? as usize;
                off += 8;
                let end = off
                    .checked_add(byte_len)
                    .ok_or_else(|| format!("sync_buffers_batch entry {idx} length overflow"))?;
                let bytes = slice_checked(payload, off, end, "sync_buffers_batch entry")?;
                off = end;
                let hosted = proc
                    .buffers
                    .get(&buf_ref)
                    .ok_or_else(|| format!("unknown buffer ref {buf_ref}"))?;
                if hosted.buffer.contents().is_none() {
                    return Err(format!(
                        "sync_buffers_batch: buffer ref {buf_ref} is not host-visible"
                    ));
                }
                let buf_len = hosted.buffer.length();
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > buf_len {
                    return Err(format!(
                        "sync_buffers_batch: {} bytes exceeds buffer {buf_ref} length {buf_len}",
                        bytes.len()
                    ));
                }
                batch_refs.push(buf_ref);
                entries.push(PreparedBatchBuffer {
                    buf_ref,
                    buffer: hosted.buffer.clone(),
                    bytes,
                });
            }
            if off != payload.len() {
                return Err(format!(
                    "sync_buffers_batch: {} trailing payload bytes",
                    payload.len() - off
                ));
            }
            (pending_for_buffers(proc, &batch_refs, false, 0), entries)
        };
        Ok((pending_cbs, entries))
    }

    /// Wait for pending GPU work once and copy every batch buffer entry into Shared Vulkan memory.
    ///
    /// # Errors
    /// Returns an error on GPU failure or out-of-bounds buffer write.
    pub(crate) fn finish_sync_buffers_batch(
        pending_cbs: &[CommandBuffer],
        entries: &[PreparedBatchBuffer<'_>],
    ) -> Result<(u64, u32), String> {
        wait_all_cbs(pending_cbs)?;
        let mut total_bytes = 0u64;
        for entry in entries {
            let written =
                Self::finish_sync_buffer_in(&[], &entry.buffer, entry.buf_ref, 0, entry.bytes)?;
            total_bytes = total_bytes.saturating_add(written as u64);
        }
        let synced_count = u32::try_from(entries.len())
            .map_err(|_| "sync_buffers_batch: count overflows u32".to_owned())?;
        Ok((total_bytes, synced_count))
    }

    /// Snapshot shared `IOSurface` texture handle and all holder in-flight work for lock-free readback.
    ///
    /// # Errors
    /// Returns an error if dimensions or stride exceed bounds.
    pub(crate) fn prepare_readback_iosurface_scoped(
        &self,
        client_scope: u64,
        iosurface_id: u32,
        max_bytes: u64,
        explicit_bpr: u64,
    ) -> Result<Option<PreparedReadbackIosurface>, String> {
        let Some((texture, desc, holder_procs)) = self
            .surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lookup_readback_source_scoped(client_scope, iosurface_id)
        else {
            return Ok(None);
        };
        let (bytes_per_row, read_len) =
            compute_iosurface_readback_layout(&self.device, &desc, max_bytes, explicit_bpr)?;
        let mut pending_cbs = Vec::new();
        let mut deferred = DeferredReleases::default();
        for pref in holder_procs {
            if let Ok(handle) = self.process(pref)
                && let Ok(mut proc) = handle.lock()
            {
                let (cbs, d) = proc.take_in_flight();
                pending_cbs.extend(cbs);
                deferred.merge(d);
            }
        }
        Ok(Some(PreparedReadbackIosurface {
            client_scope,
            iosurface_id,
            texture,
            width: desc.width,
            height: desc.height,
            bytes_per_row,
            read_len,
            pending_cbs,
            deferred,
        }))
    }

    #[cfg(test)]
    pub(crate) fn prepare_readback_iosurface(
        &self,
        iosurface_id: u32,
        max_bytes: u64,
        explicit_bpr: u64,
    ) -> Result<Option<PreparedReadbackIosurface>, String> {
        self.prepare_readback_iosurface_scoped(0, iosurface_id, max_bytes, explicit_bpr)
    }

    /// Wait for pending GPU work, download `IOSurface` pixels, and clear its GPU-dirty mark.
    ///
    /// # Errors
    /// Returns an error if GPU wait or `Texture::get_bytes` fails.
    pub(crate) fn finish_readback_iosurface(
        prep: &mut PreparedReadbackIosurface,
        surfaces: &Arc<Mutex<PresentedSurfaceRegistry>>,
    ) -> Result<Vec<u8>, String> {
        wait_all_cbs(&prep.pending_cbs)?;
        let mut buf = vec![0u8; prep.read_len];
        if prep.read_len > 0 {
            prep.texture
                .get_bytes(
                    &mut buf,
                    prep.bytes_per_row,
                    prep.read_len as u64,
                    Region {
                        origin: [0, 0, 0],
                        size: [prep.width, prep.height, 1],
                    },
                    0,
                    0,
                )
                .map_err(|e| format!("readback_iosurface get_bytes failed: {e}"))?;
        }
        let released_idx = surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_gpu_dirty_scoped(prep.client_scope, prep.iosurface_id);
        if let Some(released_idx) = released_idx {
            prep.deferred.texture_indices.push(released_idx);
        }
        Ok(buf)
    }

    /// Clear dirty tracking for a retired `IOSurface` and immediately reclaim any orphaned slot.
    pub(crate) fn release_iosurface(&self, client_scope: u64, iosurface_id: u32) {
        let released_idx = self
            .surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_gpu_dirty_scoped(client_scope, iosurface_id);
        if let Some(idx) = released_idx {
            self.release_unused_texture_index(idx);
        }
    }

    /// Wait for previously detached GPU command buffers outside [`VulkanHost`].
    ///
    /// # Errors
    /// Returns an error if any command buffer fails.
    pub(crate) fn drain_cbs(cbs: &[CommandBuffer]) -> Result<(), String> {
        wait_all_cbs(cbs)
    }

    /// Delete one Metal object without draining the GPU pipeline on the hot path, deferring
    /// bindless index reuse onto the tail in-flight command buffer (or returning them immediately).
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown or `delete_op` is invalid.
    pub(crate) fn prepare_delete_object(
        &self,
        process_ref: u64,
        delete_op: u64,
        object_ref: u64,
    ) -> Result<DeleteObjectPlan, String> {
        let mut cbs_to_drain = Vec::new();
        let mut deferred = DeferredReleases::default();
        let obj_id = u32::try_from(object_ref).ok();
        let handle = self.process(process_ref)?;
        let scope = handle.scope;
        let (removed, shared_released, quota_rel) = {
            // Only a shared holder must wait for its own uses before detaching.
            let mut proc = handle.lock_after_drain(
                |proc| {
                    self.reap_completed(proc)?;
                    if delete_op == 1001
                        && let Some(id) = obj_id
                        && proc.textures.get(&id).is_some_and(|t| t.shared_iosurface)
                    {
                        return Ok(pending_for_texture(proc, id));
                    }
                    Ok(Vec::new())
                },
                wait_all_cbs,
            )?;
            dispatch_delete_op(
                &mut proc,
                process_ref,
                delete_op,
                obj_id,
                &self.surfaces,
                &mut cbs_to_drain,
                &mut deferred,
            )?
        };
        self.release_quota(scope, quota_rel);
        if let Some(shared_idx) = shared_released {
            deferred.texture_indices.push(shared_idx);
        }
        if !cbs_to_drain.is_empty() || !deferred.pending_pipelines.is_empty() {
            return Ok(DeleteObjectPlan {
                removed,
                cbs_to_drain,
                deferred,
            });
        }
        let leftover = self.release_completed_resources(deferred);
        debug_assert!(leftover.is_empty());
        drop(leftover);
        Ok(DeleteObjectPlan {
            removed,
            cbs_to_drain: Vec::new(),
            deferred: DeferredReleases::default(),
        })
    }

    /// Destroy one Metal resource object (drains in-flight GPU work first).
    ///
    /// # Errors
    /// Returns an error if `process_ref` is unknown or `delete_op` is invalid.
    #[cfg(test)]
    pub fn delete_object(
        &self,
        process_ref: u64,
        delete_op: u64,
        object_ref: u64,
    ) -> Result<bool, String> {
        let plan = self.prepare_delete_object(process_ref, delete_op, object_ref)?;
        Self::drain_cbs(&plan.cbs_to_drain)?;
        self.apply_deferred_releases_sync(plan.deferred);
        Ok(plan.removed)
    }

    #[must_use]
    pub fn compute_info(&self) -> [u8; 32] {
        let [w, h, d] = self.max_compute_workgroup_size;
        let max_tg_mem = u64::from(self.device.max_threadgroup_memory_length());
        let [w0, w1, w2, w3, w4, w5, w6, w7] = u64::from(w).to_le_bytes();
        let [h0, h1, h2, h3, h4, h5, h6, h7] = u64::from(h).to_le_bytes();
        let [d0, d1, d2, d3, d4, d5, d6, d7] = u64::from(d).to_le_bytes();
        let [m0, m1, m2, m3, m4, m5, m6, m7] = max_tg_mem.to_le_bytes();
        [
            w0, w1, w2, w3, w4, w5, w6, w7, h0, h1, h2, h3, h4, h5, h6, h7, d0, d1, d2, d3, d4, d5,
            d6, d7, m0, m1, m2, m3, m4, m5, m6, m7,
        ]
    }

    /// Return linear texture or texture-buffer byte alignment for `raw_pixel_format`.
    ///
    /// # Errors
    /// Returns an error if process, alignment kind, or pixel format is invalid.
    pub fn texture_alignment(
        &self,
        process_ref: u64,
        kind: u32,
        raw_pixel_format: u32,
    ) -> Result<u64, String> {
        self.process_scope(process_ref)?;
        let pf = PixelFormat::try_from(raw_pixel_format).map_err(|_| {
            format!("texture_alignment: unsupported pixelFormat {raw_pixel_format}")
        })?;
        match kind {
            0 => self
                .device
                .minimum_linear_texture_alignment(pf)
                .map_err(|e| format!("minimum_linear_texture_alignment({pf:?}) failed: {e}")),
            1 => self
                .device
                .minimum_texture_buffer_alignment(pf)
                .map_err(|e| format!("minimum_texture_buffer_alignment({pf:?}) failed: {e}")),
            _ => Err(format!("invalid texture_alignment kind {kind}")),
        }
    }

    /// Present one `IOSurface` directly from its owning GPU texture to scoped `GpuCanvas` + async `frames.shm`.
    ///
    pub(crate) fn prepare_present_iosurface(
        &self,
        client_scope: u64,
        iosurface_id: u32,
    ) -> Option<PreparedPresentIosurface> {
        let (src_tex, holders) = self
            .surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resolve_present_source_with_holders_scoped(client_scope, iosurface_id)?;
        let mut pending_cbs = Vec::new();
        let mut deferred = DeferredReleases::default();
        drain_iosurface_holders(self, &holders, None, &mut pending_cbs, &mut deferred);
        Some(PreparedPresentIosurface {
            src_tex,
            pending_cbs,
            deferred,
        })
    }

    /// Snapshots and presents `iosurface_id` from a caller-owned `DisplayPresenter` in unit tests.
    ///
    /// # Errors
    /// Returns an error if request geometry is invalid or GPU encoding fails.
    #[cfg(test)]
    pub fn present_iosurface(
        &self,
        iosurface_id: u32,
        seq: u64,
        arg2: u64,
        payload: &[u8],
    ) -> Result<(u64, u32, Option<PresentStats>), String> {
        self.present_iosurface_scoped(0, iosurface_id, seq, arg2, payload)
    }

    #[cfg(test)]
    pub(crate) fn present_iosurface_scoped(
        &self,
        client_scope: u64,
        iosurface_id: u32,
        seq: u64,
        arg2: u64,
        payload: &[u8],
    ) -> Result<(u64, u32, Option<PresentStats>), String> {
        let req = DisplayPresenter::decode_present_req(seq, arg2, payload)?;
        let Some(src_tex) = self
            .surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resolve_present_source_scoped(client_scope, iosurface_id)
        else {
            return Ok((seq, 0, None));
        };
        let disp = self.displays.presenter_for(client_scope, req.display_id)?;
        let stats = disp
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .present_iosurface(&src_tex, &req)?;
        Ok((seq, 1, Some(stats)))
    }

    /// Snapshot latest presented `dma-buf` metadata and duplicate its FD for `xsim-viewer`.
    ///
    /// # Errors
    /// Returns an error if FD duplication fails.
    #[cfg(test)]
    pub fn export_presented_dmabuf(
        &self,
    ) -> Result<(Option<OwnedFd>, [u8; DMABUF_DESC_LEN]), String> {
        self.export_presented_dmabuf_for(0, 0)
    }

    #[cfg(test)]
    pub(crate) fn export_presented_dmabuf_for(
        &self,
        client_scope: u64,
        display_id: u32,
    ) -> Result<(Option<OwnedFd>, [u8; DMABUF_DESC_LEN]), String> {
        let sig = self.displays.signal_for(client_scope, display_id);
        crate::display::export_presented_dmabuf_since(&sig, 0, 0)
    }

    /// Expose the owned Vulkan device handle for unit tests in sibling modules.
    #[cfg(test)]
    pub(crate) const fn test_device(&self) -> &Device {
        &self.device
    }

    /// Allocate a test texture using the host's bindless texture index pool.
    #[cfg(test)]
    pub(crate) fn test_new_texture(&self, desc: &TextureDescriptor) -> Result<Texture, String> {
        let reserved_idx = self.alloc_texture_index()?;
        match Self::alloc_raw_device_texture_unlocked(&self.device, *desc, reserved_idx) {
            Ok(made) => {
                if let Some(i) = made.unused_idx {
                    self.release_unused_texture_index(i);
                }
                Ok(made.texture)
            }
            Err(e) => {
                self.release_unused_texture_index(reserved_idx);
                Err(e)
            }
        }
    }

    /// Drain pending GPU work, join pipeline finisher workers, quiesce Vulkan, and tear down cleanly.
    pub fn shutdown(self) -> bool {
        self.finisher.drain_and_join();
        let processes = std::mem::take(&mut self.lock_host().processes);
        for handle in processes.into_values() {
            drain_best_effort(&mut handle.take());
        }
        self.surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.displays.shutdown_all();
        let idle = self.device.quiesce(Duration::from_secs(5));
        if !idle {
            #[expect(
                clippy::mem_forget,
                reason = "intentionally leak unquiesced VulkanHost before libc::_exit so Drop cannot race in-flight GPU work"
            )]
            std::mem::forget(self);
            return false;
        }
        let Self {
            host,
            surfaces,
            displays,
            finisher,
            device,
            instance,
            ..
        } = self;
        drop(finisher);
        drop(host);
        drop(surfaces);
        drop(displays);
        drop(device);
        let _ = instance.wait_until_devices_torn_down(Duration::from_secs(5));
        drop(instance);
        true
    }
}

// Wait on cloned handles. Keep ownership and deferred releases in the queue
// so another request or process retirement can still find the same GPU work.
fn pending_prefix(proc: &ProcessState, count: usize) -> Vec<CommandBuffer> {
    proc.in_flight
        .iter()
        .take(count)
        .map(|entry| entry.cb.clone())
        .collect()
}

fn pending_for_buffers(
    proc: &ProcessState,
    refs: &[u32],
    writes_only: bool,
    minimum: usize,
) -> Vec<CommandBuffer> {
    if refs.is_empty() {
        return pending_prefix(proc, minimum);
    }
    let last = proc.in_flight.iter().rposition(|entry| {
        let ids = if writes_only {
            &entry.written_buffers
        } else {
            &entry.touched_buffers
        };
        refs.iter().any(|id| ids.contains(id))
    });
    pending_prefix(proc, minimum.max(last.map_or(0, |idx| idx + 1)))
}

fn any_buffer_needs_gpu_write_drain(proc: &ProcessState, buf_refs: &[u32]) -> bool {
    buf_refs.iter().any(|r| {
        proc.buffers
            .get(r)
            .is_some_and(HostedBuffer::needs_gpu_write_drain)
    })
}

fn any_buffer_is_host_imported(proc: &ProcessState, buf_refs: &[u32]) -> bool {
    buf_refs
        .iter()
        .any(|r| proc.buffers.get(r).is_some_and(|h| h.host_imported))
}

fn drain_iosurface_holders(
    host: &VulkanHost,
    holders: &[(u64, u32)],
    skip_proc: Option<u64>,
    pending_cbs: &mut Vec<CommandBuffer>,
    deferred: &mut DeferredReleases,
) {
    for &(holder_proc, holder_tex_ref) in holders {
        if Some(holder_proc) == skip_proc {
            continue;
        }
        let Ok(handle) = host.process(holder_proc) else {
            continue;
        };
        let Ok(mut guard) = handle.lock() else {
            continue;
        };
        let proc = &mut *guard;
        let (cbs, d) = if holder_tex_ref != 0 {
            let refs = texture_family_refs(proc, holder_tex_ref);
            proc.take_in_flight_for_texture(&refs)
        } else {
            proc.take_in_flight()
        };
        pending_cbs.extend(cbs);
        deferred.merge(d);
    }
}

fn collect_written_buf_tags(
    proc: &ProcessState,
    buf_refs: &[u32],
    async_shmem_writeback: bool,
) -> Vec<u32> {
    if !async_shmem_writeback {
        return vec![0; buf_refs.len()];
    }
    buf_refs
        .iter()
        .map(|&r| {
            proc.buffers
                .get(&r)
                .map_or(0, HostedBuffer::async_writeback_tag)
        })
        .collect()
}

fn collect_submit_texture_sets(
    proc: &ProcessState,
    surfaces: &Arc<Mutex<PresentedSurfaceRegistry>>,
    process_ref: u64,
    raw_touched: &[u32],
    raw_written: &[u32],
) -> (Vec<u32>, Vec<u32>) {
    let mut touched_tex = dedup_textures_with_parents(proc, raw_touched);
    let written_parents = dedup_textures_with_parents(proc, raw_written);
    for t in &written_parents {
        if !touched_tex.contains(t) {
            touched_tex.push(*t);
        }
    }
    let dedup_tex = classify_written_textures(proc, process_ref, surfaces, written_parents);
    (touched_tex, dedup_tex)
}

#[derive(Clone, Copy)]
enum ResourceQuota {
    None,
    Buffer { bytes: u64, host_imported: bool },
    Texture { vram_bytes: u64 },
}

fn dispatch_delete_op(
    proc: &mut ProcessState,
    process_ref: u64,
    delete_op: u64,
    obj_id: Option<u32>,
    surfaces: &Arc<Mutex<PresentedSurfaceRegistry>>,
    cbs_to_drain: &mut Vec<CommandBuffer>,
    deferred: &mut DeferredReleases,
) -> Result<(bool, Option<u32>, ResourceQuota), String> {
    if let (1000 | 1001, Some(resource)) = (delete_op, obj_id) {
        proc.heaps.free_part(resource);
    }
    if let (1000, Some(buffer)) = (delete_op, obj_id) {
        proc.arguments.forget_buffer(buffer);
    }
    match delete_op {
        1000 => {
            let (removed, quota) = delete_buffer_deferred(proc, obj_id, cbs_to_drain, deferred);
            Ok((removed, None, quota))
        }
        1001 => {
            let (removed, released, quota) =
                delete_texture_deferred(proc, process_ref, obj_id, surfaces, deferred);
            Ok((removed, released, quota))
        }
        1002 => Ok((
            obj_id.is_some_and(|id| proc.depth_stencils.remove(&id).is_some()),
            None,
            ResourceQuota::None,
        )),
        1003 => Ok((
            delete_sampler_deferred(proc, obj_id, deferred),
            None,
            ResourceQuota::None,
        )),
        1005 => Ok((
            obj_id.is_some_and(|id| proc.functions.remove(&id).is_some()),
            None,
            ResourceQuota::None,
        )),
        1006 => Ok((
            delete_compute_pipe_deferred(proc, obj_id, deferred),
            None,
            ResourceQuota::None,
        )),
        1007 => Ok((
            delete_render_pipe_deferred(proc, obj_id, deferred),
            None,
            ResourceQuota::None,
        )),
        1008 => Ok((
            obj_id.is_some_and(|id| proc.queues.remove(&id).is_some()),
            None,
            ResourceQuota::None,
        )),
        1009 => Ok((
            obj_id.is_some_and(|id| proc.fences.remove(&id).is_some()),
            None,
            ResourceQuota::None,
        )),
        1013 => Ok((
            obj_id.is_some_and(|id| proc.events.remove(id)),
            None,
            ResourceQuota::None,
        )),
        1012 => Ok((
            obj_id.is_some_and(|id| proc.heaps.remove(id)),
            None,
            ResourceQuota::None,
        )),
        1010 | 1011 => Ok((
            obj_id.is_some_and(|id| proc.arguments.remove(delete_op == 1010, id)),
            None,
            ResourceQuota::None,
        )),
        _ => Err(format!("invalid delete_op {delete_op}")),
    }
}

fn drain_best_effort(proc: &mut ProcessState) -> DeferredReleases {
    proc.drain_in_flight().unwrap_or_default()
}

const MAX_AIR_ENTRIES: usize = 512;
const MAX_AIR_IR_BYTES: usize = 64 * 1024 * 1024;

struct CachedAirFunction {
    ir: Vec<u8>,
    function: Function,
    name: String,
    stage: FunctionStage,
}

struct AirEntry {
    data: Arc<CachedAirFunction>,
    last_used: u64,
}

#[derive(Default)]
struct AirFunctionCache {
    clock: u64,
    entries: BTreeMap<(u64, u64), AirEntry>,
    ir_bytes: usize,
}

impl AirFunctionCache {
    fn remove(&mut self, key: (u64, u64)) {
        if let Some(entry) = self.entries.remove(&key) {
            self.ir_bytes -= entry.data.ir.len();
        }
    }

    fn insert(&mut self, key: (u64, u64), data: Arc<CachedAirFunction>, budget: usize) {
        let len = data.ir.len();
        if len > budget {
            return;
        }
        self.remove(key);
        while self.entries.len() >= MAX_AIR_ENTRIES || self.ir_bytes > budget - len {
            let Some((&oldest, _)) = self.entries.iter().min_by_key(|(_, e)| e.last_used) else {
                return;
            };
            self.remove(oldest);
        }
        self.ir_bytes += len;
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            key,
            AirEntry {
                data,
                last_used: self.clock,
            },
        );
    }
}

fn air_function_cache() -> &'static Mutex<AirFunctionCache> {
    static CACHE: OnceLock<Mutex<AirFunctionCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(AirFunctionCache::default()))
}

fn lookup_cached_function(
    ir_hash: (u64, u64),
    ir_bytes: &[u8],
) -> Option<(Function, String, FunctionStage)> {
    let mut cache = air_function_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cache.clock = cache.clock.wrapping_add(1);
    let tick = cache.clock;
    let entry = cache.entries.get_mut(&ir_hash)?;
    entry.last_used = tick;
    let data = Arc::clone(&entry.data);
    drop(cache);
    if data.ir.as_slice() != ir_bytes {
        return None;
    }
    Some((data.function.clone(), data.name.clone(), data.stage))
}

fn insert_cached_function(
    ir_hash: (u64, u64),
    ir_bytes: &[u8],
    function: &Function,
    name: &str,
    stage: FunctionStage,
) {
    let data = Arc::new(CachedAirFunction {
        ir: ir_bytes.to_vec(),
        function: function.clone(),
        name: name.to_owned(),
        stage,
    });
    air_function_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(ir_hash, data, MAX_AIR_IR_BYTES);
}

fn collect_proc_pending_pipelines(
    proc: &ProcessState,
    segment_count: usize,
    payload: &[u8],
) -> Vec<Arc<AsyncRenderPipeline>> {
    if proc.pending_render_pipelines.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    crate::command_buffer::collect_render_pipeline_refs(segment_count, payload)
        .into_iter()
        .filter_map(|ref_id| proc.render_pipelines.get(&ref_id))
        .filter(|rp| rp.async_pipe.is_pending())
        .map(|rp| Arc::clone(&rp.async_pipe))
        .collect()
}

// Clone only conflicting work. Leave deferred releases attached for normal
// reaping, even if a wait fails or the process retires while unlocked.
pub(crate) fn pending_for_texture(proc: &ProcessState, tex_ref: u32) -> Vec<CommandBuffer> {
    let refs = texture_family_refs(proc, tex_ref);
    proc.in_flight
        .iter()
        .filter(|sub| sub.touched_textures.iter().any(|id| refs.contains(id)))
        .filter(|sub| sub.cb.status() != CommandBufferStatus::Completed)
        .map(|sub| sub.cb.clone())
        .collect()
}

fn texture_family_refs(proc: &ProcessState, tex_ref: u32) -> Vec<u32> {
    let mut refs = dedup_textures_with_parents(proc, &[tex_ref]);
    for (&candidate, hosted) in &proc.textures {
        if hosted.parent_ref == Some(tex_ref) && !refs.contains(&candidate) {
            refs.push(candidate);
        }
    }
    refs
}

fn delete_buffer_deferred(
    proc: &mut ProcessState,
    obj_id: Option<u32>,
    cbs_to_drain: &mut Vec<CommandBuffer>,
    deferred: &mut DeferredReleases,
) -> (bool, ResourceQuota) {
    let Some(id) = obj_id else {
        return (false, ResourceQuota::None);
    };
    let Some(hosted) = proc.buffers.remove(&id) else {
        return (false, ResourceQuota::None);
    };
    let quota = ResourceQuota::Buffer {
        bytes: hosted.buffer.length(),
        host_imported: hosted.host_imported,
    };
    if hosted.needs_gpu_write_drain() {
        let writes_only = !hosted.host_imported;
        let (cbs, d) = proc.take_in_flight_for_buffers(&[id], writes_only);
        cbs_to_drain.extend(cbs);
        deferred.merge(d);
    }
    drop(hosted);
    (true, quota)
}

fn delete_texture_deferred(
    proc: &mut ProcessState,
    process_ref: u64,
    obj_id: Option<u32>,
    surfaces: &Arc<Mutex<PresentedSurfaceRegistry>>,
    deferred: &mut DeferredReleases,
) -> (bool, Option<u32>, ResourceQuota) {
    let Some(id) = obj_id else {
        return (false, None, ResourceQuota::None);
    };
    let Some(hosted) = proc.textures.remove(&id) else {
        return (false, None, ResourceQuota::None);
    };
    let (idx, surface_id, shared, vram_bytes) = (
        hosted.index,
        hosted.iosurface_id,
        hosted.shared_iosurface,
        hosted.vram_bytes,
    );
    drop(hosted);
    if shared {
        let released = surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove_holder_scoped(proc.client_scope, surface_id, process_ref, id);
        return (true, released, ResourceQuota::Texture { vram_bytes });
    }
    if let Some(i) = idx {
        defer_or_collect_tex_index(proc, i, deferred);
    }
    (true, None, ResourceQuota::Texture { vram_bytes })
}

fn defer_or_collect_tex_index(proc: &mut ProcessState, idx: u32, deferred: &mut DeferredReleases) {
    if let Some(tail) = proc.in_flight.back_mut() {
        tail.deferred_texture_indices.push(idx);
    } else {
        deferred.texture_indices.push(idx);
    }
}

fn delete_sampler_deferred(
    proc: &mut ProcessState,
    obj_id: Option<u32>,
    deferred: &mut DeferredReleases,
) -> bool {
    let Some(hosted) = obj_id.and_then(|id| proc.samplers.remove(&id)) else {
        return false;
    };
    let idx = hosted.index;
    drop(hosted);
    if let Some(tail) = proc.in_flight.back_mut() {
        tail.deferred_sampler_indices.push(idx);
    } else {
        deferred.sampler_indices.push(idx);
    }
    true
}

fn delete_compute_pipe_deferred(
    proc: &mut ProcessState,
    obj_id: Option<u32>,
    deferred: &mut DeferredReleases,
) -> bool {
    let Some(mut hosted) = obj_id.and_then(|id| proc.compute_pipelines.remove(&id)) else {
        return false;
    };
    let mut indices = std::mem::take(&mut hosted.constexpr_sampler_indices);
    drop(hosted);
    if let Some(tail) = proc.in_flight.back_mut() {
        tail.deferred_sampler_indices.append(&mut indices);
    } else {
        deferred.sampler_indices.append(&mut indices);
    }
    true
}

fn delete_render_pipe_deferred(
    proc: &mut ProcessState,
    obj_id: Option<u32>,
    deferred: &mut DeferredReleases,
) -> bool {
    let Some(hosted) = obj_id.and_then(|id| proc.render_pipelines.remove(&id)) else {
        return false;
    };
    if let Some(tail) = proc.in_flight.back_mut() {
        tail.deferred_pending_pipelines.push(hosted.async_pipe);
    } else {
        deferred.pending_pipelines.push(hosted.async_pipe);
    }
    true
}

fn pack_compute_reply24(
    ref_id: u32,
    max_threads: u16,
    exec_width: u32,
    static_tg_mem: u64,
) -> [u8; 24] {
    let [r0, r1, r2, r3] = ref_id.to_le_bytes();
    let [m0, m1] = max_threads.to_le_bytes();
    let [e0, e1, e2, e3] = exec_width.to_le_bytes();
    let [s0, s1, s2, s3, s4, s5, s6, s7] = static_tg_mem.to_le_bytes();
    [
        r0, r1, r2, r3, 0, 0, 0, 0, m0, m1, e0, e1, e2, e3, s0, s1, s2, s3, s4, s5, s6, s7, 0, 0,
    ]
}

fn texture_needs_index(pixel_format: PixelFormat, usage: TextureUsage) -> bool {
    let effective = if usage.is_empty() {
        TextureUsage::SHADER_READ
            | TextureUsage::SHADER_WRITE
            | TextureUsage::RENDER_TARGET
            | TextureUsage::PIXEL_FORMAT_VIEW
    } else {
        usage
    };
    effective.intersects(TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE)
        || (effective.contains(TextureUsage::RENDER_TARGET)
            && !metal2vulkan::metal::format::is_depth_stencil(pixel_format))
}

fn resolve_view_subrange(
    ctx: &str,
    base_desc: TextureDescriptor,
    explicit: Option<(u32, u32, u32, u32, u32)>,
) -> Result<(TextureType, u32, u32, u32, u32), String> {
    let base_slice_count = match base_desc.texture_type {
        TextureType::Cube | TextureType::CubeArray => base_desc
            .array_length
            .checked_mul(6)
            .ok_or_else(|| format!("{ctx}: base texture slice count overflows u32"))?,
        TextureType::Type3D => 1,
        _ => base_desc.array_length,
    };
    let Some((raw_tt, lvl_s, lvl_n, sl_s, sl_n)) = explicit else {
        return Ok((
            base_desc.texture_type,
            0,
            base_desc.mipmap_level_count.max(1),
            0,
            base_slice_count.max(1),
        ));
    };
    let tt = TextureType::try_from(raw_tt)
        .map_err(|e| format!("{ctx}: invalid textureType {raw_tt}: {e}"))?;
    if lvl_n == 0 || sl_n == 0 {
        return Err(format!("{ctx}: level_len and slice_len must be > 0"));
    }
    let lvl_end = lvl_s
        .checked_add(lvl_n)
        .ok_or_else(|| format!("{ctx}: level overflow"))?;
    if lvl_end > base_desc.mipmap_level_count {
        return Err(format!(
            "{ctx}: level range {lvl_s}..{lvl_end} exceeds {}",
            base_desc.mipmap_level_count
        ));
    }
    let sl_end = sl_s
        .checked_add(sl_n)
        .ok_or_else(|| format!("{ctx}: slice overflow"))?;
    if sl_end > base_slice_count {
        return Err(format!(
            "{ctx}: slice range {sl_s}..{sl_end} exceeds {base_slice_count}"
        ));
    }
    Ok((tt, lvl_s, lvl_n, sl_s, sl_n))
}

fn derived_view_descriptor(
    base_desc: TextureDescriptor,
    pixel_format: PixelFormat,
    texture_type: TextureType,
    level_start: u32,
    level_len: u32,
    slice_len: u32,
) -> TextureDescriptor {
    let mut desc = base_desc;
    desc.pixel_format = pixel_format;
    desc.texture_type = texture_type;
    desc.width = base_desc.width.checked_shr(level_start).unwrap_or(0).max(1);
    desc.height = match texture_type {
        TextureType::Type1D | TextureType::Type1DArray => 1,
        _ => base_desc
            .height
            .checked_shr(level_start)
            .unwrap_or(0)
            .max(1),
    };
    desc.depth = match texture_type {
        TextureType::Type3D => base_desc.depth.checked_shr(level_start).unwrap_or(0).max(1),
        _ => 1,
    };
    desc.mipmap_level_count = level_len;
    desc.array_length = match texture_type {
        TextureType::Cube | TextureType::CubeArray => slice_len / 6,
        TextureType::Type3D => 1,
        _ => slice_len,
    };
    desc
}

type DirtyShmemEntry = (u32, (u64, u64));

fn check_dirty_shmem_buf(
    buf_ref: u32,
    hosted: &HostedBuffer,
    dirty: &mut Vec<DirtyShmemEntry>,
) -> Result<(), String> {
    let Some(prefix) = hosted.shmem_prefix()? else {
        return Ok(());
    };
    let h = hash_shmem_128(prefix);
    if hosted.last_shmem_hash != Some(h) {
        dirty.push((buf_ref, h));
    }
    Ok(())
}

fn collect_dirty_shmem_bufs(
    proc: &ProcessState,
    referenced_refs: Option<&[u32]>,
) -> Result<Vec<DirtyShmemEntry>, String> {
    let mut dirty = Vec::new();
    if let Some(refs) = referenced_refs {
        for &buf_ref in refs {
            if let Some(hosted) = proc.buffers.get(&buf_ref) {
                check_dirty_shmem_buf(buf_ref, hosted, &mut dirty)?;
            }
        }
    } else {
        for (&buf_ref, hosted) in &proc.buffers {
            check_dirty_shmem_buf(buf_ref, hosted, &mut dirty)?;
        }
    }
    Ok(dirty)
}

fn apply_dirty_shmem_and_encode(
    proc: &mut ProcessState,
    queue_ref: u32,
    segment_count: usize,
    payload: &[u8],
    dirty_shmem: &[DirtyShmemEntry],
) -> Result<EncodedSubmit, String> {
    let t_sync_in = Instant::now();
    for &(buf_ref, new_hash) in dirty_shmem {
        if let Some(hosted) = proc.buffers.get_mut(&buf_ref) {
            hosted
                .sync_from_guest_shmem()
                .map_err(|e| format!("sync_from_guest_shmem(buf_ref={buf_ref}) failed: {e}"))?;
            hosted.last_shmem_hash = Some(new_hash);
        }
    }
    let sync_in_us = u64::try_from(t_sync_in.elapsed().as_micros()).unwrap_or(u64::MAX);
    let t_encode = Instant::now();
    let queue = proc
        .queues
        .get(&queue_ref)
        .ok_or_else(|| format!("unknown commandQueue ref {queue_ref}"))?;
    let cb = queue
        .command_buffer()
        .map_err(|e| format!("CommandQueue::command_buffer failed: {e}"))?;
    let report = crate::command_buffer::execute_segments(&cb, proc, segment_count, payload)?;
    cb.commit()
        .map_err(|e| format!("CommandBuffer::commit failed: {e}"))?;
    let encode_us = u64::try_from(t_encode.elapsed().as_micros()).unwrap_or(u64::MAX);
    Ok((cb, report, sync_in_us, encode_us))
}

fn submit_pipelined(
    proc: &mut ProcessState,
    max_in_flight: usize,
    submission: InFlightSubmission,
    counts: [usize; 4],
    gpu_written_textures: Vec<u32>,
    timings_us: (u64, u64, u64),
    completed: &mut DeferredReleases,
) -> (SubmitResult, Vec<CommandBuffer>) {
    let (sync_in_us, encode_us, prep_us) = timings_us;
    let gpu_written_buffers = submission.written_buffers.clone();
    proc.in_flight.push_back(submission);
    // A concurrent submit can consume the last slot during an unlocked wait.
    let excess = proc.in_flight.len().saturating_sub(max_in_flight);
    let pending = if excess == 0 {
        Vec::new()
    } else {
        let (pending, released) = proc.pop_oldest_in_flight(excess);
        completed.merge(released);
        pending
    };
    (
        SubmitResult {
            status: 4,
            error: 0,
            passes: counts[0],
            draws: counts[1],
            blits: counts[2],
            dispatches: counts[3],
            gpu_written_buffers,
            gpu_written_textures,
            sync_in_us,
            encode_us,
            wait_us: 0,
            sync_out_us: 0,
            prep_us,
        },
        pending,
    )
}

fn dedup_refs(mut refs: Vec<u32>) -> Vec<u32> {
    refs.sort_unstable();
    refs.dedup();
    refs
}

fn classify_written_textures(
    proc: &ProcessState,
    process_ref: u64,
    surfaces: &Mutex<PresentedSurfaceRegistry>,
    tex_refs: Vec<u32>,
) -> Vec<u32> {
    let scope = proc.client_scope;
    tex_refs
        .into_iter()
        .filter_map(|tex_ref| {
            let Some(hosted) = proc.textures.get(&tex_ref) else {
                return Some(tex_ref);
            };
            if hosted.iosurface_id == 0 {
                return Some(tex_ref);
            }
            let mut surfaces = surfaces.lock().unwrap_or_else(PoisonError::into_inner);
            if surfaces.is_presented_scoped(scope, hosted.iosurface_id) {
                return None;
            }
            if surfaces.has_entry_scoped(scope, hosted.iosurface_id) {
                surfaces.mark_gpu_dirty_scoped(scope, hosted.iosurface_id, process_ref);
                return Some(tex_ref | WRITTEN_LAZY_GPU_BIT);
            }
            Some(tex_ref)
        })
        .collect()
}

fn compute_iosurface_readback_layout(
    device: &Device,
    desc: &TextureDescriptor,
    max_bytes: u64,
    explicit_bpr: u64,
) -> Result<(u64, usize), String> {
    if desc.width == 0 || desc.height == 0 {
        return Ok((0, 0));
    }
    let info = device.texture_level_info(&TextureLevelQuery {
        pixel_format: u64::from(desc.pixel_format.as_raw()),
        width: u64::from(desc.width),
        height: u64::from(desc.height),
        depth: 1,
        array_length: 1,
        level: 0,
        planes: 0,
    });
    let bpr = if explicit_bpr > 0 {
        if explicit_bpr < info.bytes_per_row {
            return Err(format!(
                "readback_iosurface: stride {explicit_bpr} < tight row {}",
                info.bytes_per_row
            ));
        }
        explicit_bpr
    } else {
        info.bytes_per_row
    };
    let span = info
        .blocks_down
        .saturating_sub(1)
        .checked_mul(bpr)
        .and_then(|s| s.checked_add(info.bytes_per_row))
        .ok_or_else(|| "readback_iosurface: byte span overflows u64".to_owned())?;
    if span > max_bytes || span > MAX_RESP_PAYLOAD as u64 {
        return Err(format!(
            "readback_iosurface: required {span} bytes exceeds max_bytes ({max_bytes})"
        ));
    }
    let len = usize::try_from(span)
        .map_err(|_| format!("readback_iosurface: required {span} bytes exceeds usize"))?;
    Ok((bpr, len))
}

fn dedup_textures_with_parents(proc: &ProcessState, tex_refs: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(tex_refs.len());
    for &tex_ref in tex_refs {
        out.push(tex_ref);
        let mut cur = tex_ref;
        for _ in 0..8 {
            let Some(parent) = proc.textures.get(&cur).and_then(|t| t.parent_ref) else {
                break;
            };
            out.push(parent);
            cur = parent;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn compute_get_bytes_len(
    device: &Device,
    hosted: &HostedTexture,
    cmd: &decode::TextureRegionCmd,
    max_bytes: u64,
) -> Result<usize, String> {
    if cmd.region.size.contains(&0) {
        return Ok(0);
    }
    let info = device.texture_level_info(&TextureLevelQuery {
        pixel_format: u64::from(hosted.descriptor.pixel_format.as_raw()),
        width: u64::from(cmd.region.size[0]),
        height: u64::from(cmd.region.size[1]),
        depth: u64::from(cmd.region.size[2]),
        array_length: 1,
        level: 0,
        planes: 0,
    });
    let image_span = info
        .blocks_down
        .saturating_sub(1)
        .checked_mul(cmd.bytes_per_row)
        .and_then(|s| s.checked_add(info.bytes_per_row))
        .ok_or_else(|| "get_bytes: image byte span overflows u64".to_owned())?;
    let span = info
        .blocks_deep
        .saturating_sub(1)
        .checked_mul(cmd.bytes_per_image)
        .and_then(|s| s.checked_add(image_span))
        .ok_or_else(|| "get_bytes: total byte span overflows u64".to_owned())?;
    if span > max_bytes {
        return Err(format!(
            "get_bytes: required {span} bytes exceeds max_bytes ({max_bytes})"
        ));
    }
    if span > MAX_RESP_PAYLOAD as u64 {
        return Err(format!(
            "get_bytes: required {span} bytes exceeds MAX_RESP_PAYLOAD ({MAX_RESP_PAYLOAD})"
        ));
    }
    usize::try_from(span).map_err(|_| format!("get_bytes: required {span} bytes exceeds usize"))
}
