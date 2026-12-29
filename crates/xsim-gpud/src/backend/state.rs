//! Per-process Vulkan/Metal resource ownership and async in-flight queue tracking.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};

use super::events::ProcessEvents;
use super::{ProcessArguments, ProcessHeaps};
use crate::config::ClientQuotaConfig;

use metal2vulkan::library::{Function, FunctionStage};
use metal2vulkan_runtime::{
    BindingAccess, Block, Buffer, CommandBuffer, CommandBufferStatus, CommandQueue,
    ComputePipelineState, DepthStencilState, Fence, IndexGrant, NumberedSampler,
    RenderPipelineState, SamplerState, Stage, Texture, TextureDescriptor,
};

use crate::protocol::{MmapReadOnly, MmapShared, WRITTEN_HOST_IMPORTED_BIT, WRITTEN_SHMEM_BUF_BIT};

#[cfg(test)]
pub(crate) static LIVE_VULKAN_LOCK_IMPL: Mutex<()> = Mutex::new(());

pub(crate) struct IndexPool {
    first: u32,
    next: u32,
    end: u32,
    pub(crate) free: VecDeque<u32>,
}

impl IndexPool {
    pub(crate) fn new(grant: IndexGrant) -> Self {
        let end = grant.first.saturating_add(grant.count);
        Self {
            first: grant.first,
            next: grant.first,
            end,
            free: VecDeque::new(),
        }
    }

    pub(crate) fn alloc(&mut self) -> Result<u32, String> {
        if let Some(idx) = self.free.pop_front() {
            return Ok(idx);
        }
        if self.next < self.end {
            let idx = self.next;
            self.next += 1;
            return Ok(idx);
        }
        Err(format!(
            "exhausted granted indices in range {}..{}",
            self.first, self.end
        ))
    }

    pub(crate) fn release(&mut self, idx: u32) {
        if (self.first..self.end).contains(&idx) {
            self.free.push_back(idx);
        }
    }
}

/// Hash `data` into a 128-bit digest using 4-way hardware CRC32C when available.
#[must_use]
pub(crate) fn hash_shmem_128(data: &[u8]) -> (u64, u64) {
    #[cfg(target_arch = "x86_64")]
    {
        static HAS_SSE42: OnceLock<bool> = OnceLock::new();
        if *HAS_SSE42.get_or_init(|| std::arch::is_x86_feature_detected!("sse4.2")) {
            // SAFETY: SSE4.2 availability was checked via `is_x86_feature_detected!("sse4.2")`.
            return unsafe { hash_shmem_128_sse42(data) };
        }
    }
    hash_shmem_128_fallback(data)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn hash_shmem_128_sse42(data: &[u8]) -> (u64, u64) {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let mut c0 = 0x243f_6a88_85a3_08d3u64;
    let mut c1 = 0x1319_8a2e_0370_7344u64;
    let mut c2 = 0xa409_3822_299f_31d0u64;
    let mut c3 = 0x082e_fa98_ec4e_6c89u64;
    let (blocks, rem32) = data.as_chunks::<32>();
    for blk in blocks {
        let (words, _) = blk.as_chunks::<8>();
        if let [w0, w1, w2, w3] = *words {
            c0 = _mm_crc32_u64(c0, u64::from_le_bytes(w0));
            c1 = _mm_crc32_u64(c1, u64::from_le_bytes(w1));
            c2 = _mm_crc32_u64(c2, u64::from_le_bytes(w2));
            c3 = _mm_crc32_u64(c3, u64::from_le_bytes(w3));
        }
    }
    let (tail_words, rem8) = rem32.as_chunks::<8>();
    for &w in tail_words {
        c0 = _mm_crc32_u64(c0, u64::from_le_bytes(w));
    }
    for &b in rem8 {
        let seed = u32::try_from(c1 & u64::from(u32::MAX)).unwrap_or(0);
        c1 = u64::from(_mm_crc32_u8(seed, b));
    }
    let lo = c0 ^ c2.rotate_left(17) ^ (data.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let hi = c1 ^ c3.rotate_left(29) ^ lo.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    (lo, hi)
}

fn hash_shmem_128_fallback(data: &[u8]) -> (u64, u64) {
    let mut lo = 0xcbf2_9ce4_8422_2325u64 ^ (data.len() as u64);
    let mut hi = 0x1000_0000_01b3u64.wrapping_add(data.len() as u64);
    let (words, rem) = data.as_chunks::<8>();
    for &w in words {
        let v = u64::from_le_bytes(w);
        lo = (lo ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        hi = (hi ^ v.rotate_left(23)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    for &b in rem {
        lo = (lo ^ u64::from(b)).wrapping_mul(0x1000_0000_01b3);
        hi = (hi ^ u64::from(b)).rotate_left(7);
    }
    (lo, hi)
}

/// Drop order is load-bearing: `buffer` drops before `block` before `guest_shmem`.
pub(crate) struct HostedBuffer {
    pub(crate) buffer: Buffer,
    pub(crate) block: Block,
    pub(crate) guest_shmem: Option<MmapShared>,
    pub(crate) host_imported: bool,
    pub(crate) last_shmem_hash: Option<(u64, u64)>,
    pub(crate) options: u64,
}

impl HostedBuffer {
    /// Both `guest_shmem` and `host_imported` GPU writes must increment `pending_writebacks`
    /// in `metal-sim-server` so subsequent submits/deletes/reads drain in-flight compute writes.
    pub(crate) const fn async_writeback_tag(&self) -> u32 {
        if self.guest_shmem.is_some() || self.host_imported {
            WRITTEN_SHMEM_BUF_BIT
        } else {
            0
        }
    }

    pub(crate) const fn has_guest_shmem(&self) -> bool {
        self.guest_shmem.is_some()
    }

    pub(crate) const fn needs_gpu_write_drain(&self) -> bool {
        self.host_imported || self.guest_shmem.is_some()
    }

    pub(crate) fn shmem_prefix(&self) -> Result<Option<&[u8]>, String> {
        let Some(shmem) = &self.guest_shmem else {
            return Ok(None);
        };
        let len = usize::try_from(self.buffer.length())
            .map_err(|_| format!("buffer length {} overflows usize", self.buffer.length()))?;
        let prefix = shmem.as_slice().get(..len).ok_or_else(|| {
            format!(
                "shmem len {} is smaller than buffer length {len}",
                shmem.len()
            )
        })?;
        Ok(Some(prefix))
    }

    fn shmem_copy_params(
        &self,
        shmem: &MmapShared,
    ) -> Result<(usize, std::ptr::NonNull<u8>), String> {
        let len = usize::try_from(self.buffer.length())
            .map_err(|_| format!("buffer length {} overflows usize", self.buffer.length()))?;
        if shmem.len() < len {
            return Err(format!(
                "shmem len {} is smaller than buffer length {len}",
                shmem.len()
            ));
        }
        let contents = self
            .buffer
            .contents()
            .ok_or_else(|| "Shared buffer unexpectedly has no host mapping".to_owned())?;
        Ok((len, contents))
    }

    /// Write into the buffer as the app would: into the memory it shares, or else the buffer's own.
    pub(crate) fn write_from_guest(&mut self, offset: u64, bytes: &[u8]) -> Result<(), String> {
        let length = self.buffer.length();
        let end = offset.checked_add(bytes.len() as u64);
        if end.is_none_or(|end| end > length) {
            return Err(format!(
                "{} bytes at {offset} do not fit in a buffer of {length} bytes",
                bytes.len()
            ));
        }
        let start = usize::try_from(offset).map_err(|e| format!("buffer offset {offset}: {e}"))?;
        if let Some(shmem) = self.guest_shmem.as_mut() {
            return shmem
                .as_mut_slice()
                .get_mut(start..start + bytes.len())
                .map(|place| place.copy_from_slice(bytes))
                .ok_or_else(|| format!("offset {offset} lies outside the shared memory"));
        }
        let contents = self
            .buffer
            .contents()
            .ok_or("the app cannot write into a private buffer")?;
        // SAFETY: `contents` points to `length` mapped bytes, and `start` is at most that.
        let place = unsafe { contents.as_ptr().add(start) };
        // SAFETY: `start + bytes.len()` is at most `length`, as checked above, and `bytes` is
        // the caller's own memory.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), place, bytes.len()) };
        Ok(())
    }

    pub(crate) fn sync_from_guest_shmem(&self) -> Result<usize, String> {
        let Some(shmem) = &self.guest_shmem else {
            return Ok(0);
        };
        let (len, contents) = self.shmem_copy_params(shmem)?;
        // SAFETY: `contents` points to `len` bytes of the Shared Vulkan buffer,
        // disjoint from `shmem`'s guest mmap range.
        unsafe {
            std::ptr::copy_nonoverlapping(shmem.as_slice().as_ptr(), contents.as_ptr(), len);
        }
        Ok(len)
    }

    pub(crate) fn sync_to_guest_shmem(&mut self) -> Result<usize, String> {
        if self.host_imported {
            return Ok(0);
        }
        let len = usize::try_from(self.buffer.length())
            .map_err(|_| format!("buffer length {} overflows usize", self.buffer.length()))?;
        let Some(shmem) = self.guest_shmem.as_mut() else {
            return Ok(0);
        };
        if shmem.len() < len {
            return Err(format!(
                "shmem len {} is smaller than buffer length {len}",
                shmem.len()
            ));
        }
        let contents = self
            .buffer
            .contents()
            .ok_or_else(|| "Shared buffer unexpectedly has no host mapping".to_owned())?;
        // SAFETY: `contents` points to `len` bytes of the Shared Vulkan buffer,
        // disjoint from `shmem`'s guest mmap range.
        unsafe {
            std::ptr::copy_nonoverlapping(
                contents.as_ptr(),
                shmem.as_mut_slice().as_mut_ptr(),
                len,
            );
        }
        if let Some(prefix) = shmem.as_slice().get(..len) {
            self.last_shmem_hash = Some(hash_shmem_128(prefix));
        }
        Ok(len)
    }
}

pub(crate) struct HostedTexture {
    pub(crate) texture: Texture,
    /// The bytes of a texture buffer that was made without a buffer.
    pub(crate) row: Option<Buffer>,
    pub(crate) index: Option<u32>,
    pub(crate) descriptor: TextureDescriptor,
    pub(crate) parent_ref: Option<u32>,
    pub(crate) iosurface_id: u32,
    pub(crate) shared_iosurface: bool,
    pub(crate) vram_bytes: u64,
    pub(crate) shm_cache: Option<(u64, u64, Arc<MmapReadOnly>)>,
}

pub(crate) struct HostedSampler {
    pub(crate) sampler: SamplerState,
    pub(crate) index: u32,
}

pub(crate) struct HostedFunction {
    pub(crate) function: Function,
    pub(crate) name: String,
    pub(crate) stage: FunctionStage,
}

enum RenderPipelineSlotState {
    Pending {
        retire_to: Option<Arc<Mutex<IndexPool>>>,
    },
    Ready {
        state: RenderPipelineState,
        constexpr_sampler_indices: Vec<u32>,
    },
    Failed(String),
}

/// Slots of its bound resources that a pipeline's functions write, by function: vertex, fragment.
#[derive(Default)]
pub(crate) struct ShaderWrites {
    pub(crate) buffers: [Vec<u32>; 2],
    pub(crate) textures: [Vec<u32>; 2],
}

impl ShaderWrites {
    const NONE: &Self = &Self {
        buffers: [Vec::new(), Vec::new()],
        textures: [Vec::new(), Vec::new()],
    };

    fn of(state: &RenderPipelineState) -> Self {
        let stages = [Stage::Vertex, Stage::Fragment];
        Self {
            buffers: stages.map(|stage| written_slots(state.buffer_accesses(stage))),
            textures: stages.map(|stage| written_slots(state.texture_accesses(stage))),
        }
    }
}

fn written_slots(accesses: Vec<(u32, BindingAccess)>) -> Vec<u32> {
    let writes = |access| matches!(access, BindingAccess::WriteOnly | BindingAccess::ReadWrite);
    accesses
        .into_iter()
        .filter_map(|(slot, access)| writes(access).then_some(slot))
        .collect()
}

pub(crate) struct AsyncRenderPipeline {
    inner: Mutex<RenderPipelineSlotState>,
    writes: OnceLock<ShaderWrites>,
    ready_state: OnceLock<RenderPipelineState>,
    ready: Condvar,
    pending_count: Option<Arc<AtomicUsize>>,
    cleared: AtomicBool,
}

impl AsyncRenderPipeline {
    pub(crate) fn new_pending(pending_count: Option<Arc<AtomicUsize>>) -> Arc<Self> {
        if let Some(counter) = &pending_count {
            counter.fetch_add(1, Ordering::Release);
        }
        Arc::new(Self {
            inner: Mutex::new(RenderPipelineSlotState::Pending { retire_to: None }),
            writes: OnceLock::new(),
            ready_state: OnceLock::new(),
            ready: Condvar::new(),
            pending_count,
            cleared: AtomicBool::new(false),
        })
    }

    fn clear_pending(&self) {
        if !self.cleared.swap(true, Ordering::AcqRel)
            && let Some(counter) = &self.pending_count
        {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub(crate) fn resolve(&self, result: Result<(RenderPipelineState, Vec<u32>), String>) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = match result {
            Ok((state, mut constexpr_sampler_indices)) => {
                if let RenderPipelineSlotState::Pending {
                    retire_to: Some(pool),
                } = &*guard
                {
                    release_sampler_indices(pool, std::mem::take(&mut constexpr_sampler_indices));
                }
                self.writes.get_or_init(|| ShaderWrites::of(&state));
                self.ready_state.get_or_init(|| state.clone());
                RenderPipelineSlotState::Ready {
                    state,
                    constexpr_sampler_indices,
                }
            }
            Err(msg) => RenderPipelineSlotState::Failed(msg),
        };
        drop(guard);
        self.clear_pending();
        self.ready.notify_all();
    }

    pub(crate) fn is_pending(&self) -> bool {
        if self.ready_state.get().is_some() {
            return false;
        }
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        matches!(*guard, RenderPipelineSlotState::Pending { .. })
    }

    pub(crate) fn wait_ready(&self) -> Result<(), String> {
        if self.ready_state.get().is_some() {
            return Ok(());
        }
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match &*guard {
                RenderPipelineSlotState::Pending { .. } => {
                    guard = self
                        .ready
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                RenderPipelineSlotState::Ready { .. } => return Ok(()),
                RenderPipelineSlotState::Failed(msg) => return Err(msg.clone()),
            }
        }
    }

    pub(crate) fn wait_state(&self) -> Result<RenderPipelineState, String> {
        if let Some(state) = self.ready_state.get() {
            return Ok(state.clone());
        }
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match &*guard {
                RenderPipelineSlotState::Pending { .. } => {
                    guard = self
                        .ready
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                RenderPipelineSlotState::Ready { state, .. } => return Ok(state.clone()),
                RenderPipelineSlotState::Failed(msg) => return Err(msg.clone()),
            }
        }
    }

    /// What the pipeline's functions write, known once `wait_state` has answered.
    pub(crate) fn shader_writes(&self) -> &ShaderWrites {
        self.writes.get().unwrap_or(ShaderWrites::NONE)
    }

    /// Hand unresolved indices to the compiler so reaping never waits for compilation.
    pub(crate) fn retire_without_wait(&self, pool: &Arc<Mutex<IndexPool>>) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *guard {
            RenderPipelineSlotState::Pending { retire_to } => *retire_to = Some(Arc::clone(pool)),
            RenderPipelineSlotState::Ready {
                constexpr_sampler_indices,
                ..
            } => {
                release_sampler_indices(pool, std::mem::take(constexpr_sampler_indices));
            }
            RenderPipelineSlotState::Failed(_) => {}
        }
    }

    pub(crate) fn wait_and_take_sampler_indices(&self) -> Vec<u32> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match &mut *guard {
                RenderPipelineSlotState::Pending { .. } => {
                    guard = self
                        .ready
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                RenderPipelineSlotState::Ready {
                    constexpr_sampler_indices,
                    ..
                } => return std::mem::take(constexpr_sampler_indices),
                RenderPipelineSlotState::Failed(_) => return Vec::new(),
            }
        }
    }
}

impl Drop for AsyncRenderPipeline {
    fn drop(&mut self) {
        self.clear_pending();
    }
}

/// Retired GPU buffer and backing block kept alive until referencing command buffers finish.
/// Drop order is load-bearing: `buffer` drops before `block`.
pub(crate) struct RetiredBuffer {
    pub(crate) buffer: Buffer,
    pub(crate) block: Block,
}

pub(crate) const MAX_RENAME_BUFFER_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SPARE_BUFFERS: usize = 16;
const MAX_SPARE_BUFFER_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct DeferredReleases {
    pub(crate) texture_indices: Vec<u32>,
    pub(crate) sampler_indices: Vec<u32>,
    pub(crate) pending_pipelines: Vec<Arc<AsyncRenderPipeline>>,
    pub(crate) buffers: Vec<RetiredBuffer>,
}

impl DeferredReleases {
    pub(crate) fn append_from(&mut self, sub: &mut InFlightSubmission) {
        self.texture_indices
            .append(&mut sub.deferred_texture_indices);
        self.sampler_indices
            .append(&mut sub.deferred_sampler_indices);
        self.pending_pipelines
            .append(&mut sub.deferred_pending_pipelines);
        self.buffers.append(&mut sub.deferred_buffers);
    }

    pub(crate) fn merge(&mut self, mut other: Self) {
        self.texture_indices.append(&mut other.texture_indices);
        self.sampler_indices.append(&mut other.sampler_indices);
        self.pending_pipelines.append(&mut other.pending_pipelines);
        self.buffers.append(&mut other.buffers);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.texture_indices.is_empty()
            && self.sampler_indices.is_empty()
            && self.pending_pipelines.is_empty()
            && self.buffers.is_empty()
    }
}

pub(crate) struct HostedRenderPipeline {
    pub(crate) async_pipe: Arc<AsyncRenderPipeline>,
    pub(crate) _label: String,
}

pub(crate) struct HostedComputePipeline {
    pub(crate) state: ComputePipelineState,
    pub(crate) constexpr_sampler_indices: Vec<u32>,
    pub(crate) _label: String,
}

pub(crate) struct InFlightSubmission {
    pub(crate) sync_token: Option<Arc<()>>,
    pub(crate) cb: CommandBuffer,
    pub(crate) touched_buffers: Vec<u32>,
    pub(crate) written_buffers: Vec<u32>,
    pub(crate) touched_textures: Vec<u32>,
    pub(crate) deferred_texture_indices: Vec<u32>,
    pub(crate) deferred_sampler_indices: Vec<u32>,
    pub(crate) deferred_pending_pipelines: Vec<Arc<AsyncRenderPipeline>>,
    pub(crate) deferred_buffers: Vec<RetiredBuffer>,
}

pub(crate) fn estimate_texture_vram_bytes(desc: &TextureDescriptor) -> u64 {
    let w = u64::from(desc.width.max(1));
    let h = u64::from(desc.height.max(1));
    let d = u64::from(desc.depth.max(1));
    let layers = u64::from(desc.array_length.max(1));
    w.saturating_mul(h)
        .saturating_mul(d)
        .saturating_mul(layers)
        .saturating_mul(4)
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ClientScopeUsage {
    pub(crate) active_processes: usize,
    pub(crate) textures: usize,
    pub(crate) buffers: usize,
    pub(crate) vram_bytes: u64,
    pub(crate) host_imports: usize,
}

#[derive(Debug)]
pub(crate) struct ClientQuotaLedger {
    pub(crate) config: ClientQuotaConfig,
    usage: BTreeMap<u64, ClientScopeUsage>,
}

impl ClientQuotaLedger {
    pub(crate) fn new(config: ClientQuotaConfig) -> Self {
        Self {
            config,
            usage: BTreeMap::new(),
        }
    }

    pub(crate) fn snapshot(&self, scope: u64) -> ClientScopeUsage {
        self.usage.get(&scope).copied().unwrap_or_default()
    }

    pub(crate) fn active_client_count(&self) -> usize {
        self.usage.len()
    }

    pub(crate) fn reserve_process(&mut self, scope: u64) -> Result<(), String> {
        if scope != 0 && !self.usage.contains_key(&scope) && self.usage.len() >= self.config.clients
        {
            return Err(format!(
                "client quota exceeded: active clients {} >= max {}",
                self.usage.len(),
                self.config.clients
            ));
        }
        let entry = self.usage.entry(scope).or_default();
        entry.active_processes = entry.active_processes.saturating_add(1);
        Ok(())
    }

    fn validate_buffer_quota(
        &self,
        scope: u64,
        bytes: u64,
        is_host_import: bool,
    ) -> Result<(), String> {
        let entry = self.snapshot(scope);
        if entry.buffers.saturating_add(1) > self.config.buffers_per_client {
            return Err(format!(
                "client scope {scope} exceeded buffer quota ({} >= {})",
                entry.buffers, self.config.buffers_per_client
            ));
        }
        if is_host_import
            && entry.host_imports.saturating_add(1) > self.config.host_imports_per_client
        {
            return Err(format!(
                "client scope {scope} exceeded host_import quota ({} >= {})",
                entry.host_imports, self.config.host_imports_per_client
            ));
        }
        let next_vram = entry.vram_bytes.saturating_add(bytes);
        if next_vram > self.config.vram_bytes_per_client {
            return Err(format!(
                "client scope {scope} exceeded vram quota ({next_vram} > {})",
                self.config.vram_bytes_per_client
            ));
        }
        Ok(())
    }

    pub(crate) fn can_import(&self, scope: u64) -> bool {
        self.snapshot(scope).host_imports < self.config.host_imports_per_client
    }

    pub(crate) fn reserve_buffer(
        &mut self,
        scope: u64,
        bytes: u64,
        is_host_import: bool,
    ) -> Result<(), String> {
        self.validate_buffer_quota(scope, bytes, is_host_import)?;
        let entry = self.usage.entry(scope).or_default();
        entry.buffers = entry.buffers.saturating_add(1);
        entry.vram_bytes = entry.vram_bytes.saturating_add(bytes);
        if is_host_import {
            entry.host_imports = entry.host_imports.saturating_add(1);
        }
        Ok(())
    }

    pub(crate) fn release_buffer(&mut self, scope: u64, bytes: u64, is_host_import: bool) {
        if let Some(entry) = self.usage.get_mut(&scope) {
            entry.buffers = entry.buffers.saturating_sub(1);
            entry.vram_bytes = entry.vram_bytes.saturating_sub(bytes);
            if is_host_import {
                entry.host_imports = entry.host_imports.saturating_sub(1);
            }
            if entry.active_processes == 0
                && entry.textures == 0
                && entry.buffers == 0
                && entry.vram_bytes == 0
            {
                self.usage.remove(&scope);
            }
        }
    }

    fn validate_texture_quota(&self, scope: u64, bytes: u64) -> Result<(), String> {
        let entry = self.snapshot(scope);
        if entry.textures.saturating_add(1) > self.config.textures_per_client {
            return Err(format!(
                "client scope {scope} exceeded texture quota ({} >= {})",
                entry.textures, self.config.textures_per_client
            ));
        }
        let next_vram = entry.vram_bytes.saturating_add(bytes);
        if next_vram > self.config.vram_bytes_per_client {
            return Err(format!(
                "client scope {scope} exceeded vram quota ({next_vram} > {})",
                self.config.vram_bytes_per_client
            ));
        }
        Ok(())
    }

    pub(crate) fn check_texture(&self, scope: u64, bytes: u64) -> Result<(), String> {
        self.validate_texture_quota(scope, bytes)
    }

    pub(crate) fn reserve_texture(&mut self, scope: u64, bytes: u64) -> Result<(), String> {
        self.validate_texture_quota(scope, bytes)?;
        let entry = self.usage.entry(scope).or_default();
        entry.textures = entry.textures.saturating_add(1);
        entry.vram_bytes = entry.vram_bytes.saturating_add(bytes);
        Ok(())
    }

    pub(crate) fn release_texture(&mut self, scope: u64, bytes: u64) {
        if let Some(entry) = self.usage.get_mut(&scope) {
            entry.textures = entry.textures.saturating_sub(1);
            entry.vram_bytes = entry.vram_bytes.saturating_sub(bytes);
            if entry.active_processes == 0
                && entry.textures == 0
                && entry.buffers == 0
                && entry.vram_bytes == 0
            {
                self.usage.remove(&scope);
            }
        }
    }

    pub(crate) fn release_delta(
        &mut self,
        scope: u64,
        buffers: usize,
        textures: usize,
        vram_bytes: u64,
        host_imports: usize,
        process_retired: bool,
    ) {
        if let Some(entry) = self.usage.get_mut(&scope) {
            entry.buffers = entry.buffers.saturating_sub(buffers);
            entry.textures = entry.textures.saturating_sub(textures);
            entry.vram_bytes = entry.vram_bytes.saturating_sub(vram_bytes);
            entry.host_imports = entry.host_imports.saturating_sub(host_imports);
            if process_retired {
                entry.active_processes = entry.active_processes.saturating_sub(1);
            }
            if entry.active_processes == 0
                && entry.textures == 0
                && entry.buffers == 0
                && entry.vram_bytes == 0
            {
                self.usage.remove(&scope);
            }
        }
    }
}

pub(crate) struct ProcessState {
    pub(super) retired: bool,
    pub(super) pref: u64,
    pub(crate) client_scope: u64,
    next_ref: u32,
    pub(crate) buffers: BTreeMap<u32, HostedBuffer>,
    pub(crate) spare_buffers: Vec<RetiredBuffer>,
    pub(crate) spare_buffer_bytes: u64,
    pub(crate) textures: BTreeMap<u32, HostedTexture>,
    pub(crate) samplers: BTreeMap<u32, HostedSampler>,
    pub(crate) depth_stencils: BTreeMap<u32, DepthStencilState>,
    pub(crate) fences: BTreeMap<u32, Fence>,
    pub(crate) events: ProcessEvents,
    pub(crate) heaps: ProcessHeaps,
    pub(crate) arguments: ProcessArguments,
    pub(crate) functions: BTreeMap<u32, HostedFunction>,
    pub(crate) render_pipelines: BTreeMap<u32, HostedRenderPipeline>,
    pub(crate) pending_render_pipelines: Arc<AtomicUsize>,
    pub(crate) compute_pipelines: BTreeMap<u32, HostedComputePipeline>,
    pub(crate) queues: BTreeMap<u32, CommandQueue>,
    pub(crate) in_flight: VecDeque<InFlightSubmission>,
}

impl ProcessState {
    pub(crate) fn new_with_scope(pref: u64, client_scope: u64) -> Self {
        Self {
            retired: false,
            pref,
            client_scope,
            next_ref: 1,
            buffers: BTreeMap::new(),
            spare_buffers: Vec::new(),
            spare_buffer_bytes: 0,
            textures: BTreeMap::new(),
            samplers: BTreeMap::new(),
            depth_stencils: BTreeMap::new(),
            fences: BTreeMap::new(),
            events: ProcessEvents::default(),
            heaps: ProcessHeaps::default(),
            arguments: ProcessArguments::default(),
            functions: BTreeMap::new(),
            render_pipelines: BTreeMap::new(),
            pending_render_pipelines: Arc::new(AtomicUsize::new(0)),
            compute_pipelines: BTreeMap::new(),
            queues: BTreeMap::new(),
            in_flight: VecDeque::new(),
        }
    }

    fn contains_ref(&self, id: u32) -> bool {
        self.buffers.contains_key(&id)
            || self.textures.contains_key(&id)
            || self.samplers.contains_key(&id)
            || self.depth_stencils.contains_key(&id)
            || self.fences.contains_key(&id)
            || self.events.contains(id)
            || self.functions.contains_key(&id)
            || self.render_pipelines.contains_key(&id)
            || self.compute_pipelines.contains_key(&id)
            || self.queues.contains_key(&id)
    }

    pub(crate) fn alloc_ref(&mut self) -> Result<u32, String> {
        for _ in 1..WRITTEN_HOST_IMPORTED_BIT {
            let candidate = self.next_ref;
            self.next_ref = self.next_ref.wrapping_add(1);
            if self.next_ref == 0 || self.next_ref >= WRITTEN_HOST_IMPORTED_BIT {
                self.next_ref = 1;
            }
            if candidate != 0
                && candidate < WRITTEN_HOST_IMPORTED_BIT
                && !self.contains_ref(candidate)
            {
                return Ok(candidate);
            }
        }
        Err("exhausted per-process object references".to_owned())
    }

    /// Reclaim a completed backing buffer of exact byte length `len` from the per-process spare pool.
    pub(crate) fn take_spare_buffer(&mut self, len: u64) -> Option<RetiredBuffer> {
        let pos = self
            .spare_buffers
            .iter()
            .position(|entry| entry.buffer.length() == len)?;
        let retired = self.spare_buffers.swap_remove(pos);
        self.spare_buffer_bytes = self
            .spare_buffer_bytes
            .saturating_sub(retired.buffer.length());
        Some(retired)
    }

    /// Retain completed backing buffers in the bounded spare pool for future read-only renames.
    pub(crate) fn recycle_buffers(&mut self, buffers: Vec<RetiredBuffer>) {
        for retired in buffers {
            let len = retired.buffer.length();
            if len > MAX_RENAME_BUFFER_BYTES
                || self.spare_buffers.len() >= MAX_SPARE_BUFFERS
                || self.spare_buffer_bytes.saturating_add(len) > MAX_SPARE_BUFFER_BYTES
            {
                continue;
            }
            self.spare_buffer_bytes = self.spare_buffer_bytes.saturating_add(len);
            self.spare_buffers.push(retired);
        }
    }

    /// Return whether `buf_ref` is currently read-only in flight and safe to rename without draining.
    pub(crate) fn in_flight_read_status(&self, buf_ref: u32) -> (bool, bool) {
        let mut any_touched = false;
        let mut any_written = false;
        for entry in &self.in_flight {
            if entry.written_buffers.contains(&buf_ref) {
                any_written = true;
            }
            if entry.touched_buffers.contains(&buf_ref) {
                any_touched = true;
            }
        }
        (any_touched, any_written)
    }

    /// Attach a retired backing buffer to the latest in-flight CB that referenced `buf_ref`
    /// and detach `buf_ref` from `0..=last_idx` so subsequent submits do not stall on prior reads.
    pub(crate) fn detach_in_flight_buffer_read(
        &mut self,
        buf_ref: u32,
        retired: RetiredBuffer,
    ) -> Option<RetiredBuffer> {
        let last_idx = self
            .in_flight
            .iter()
            .rposition(|entry| entry.touched_buffers.contains(&buf_ref));
        let Some(idx) = last_idx else {
            return Some(retired);
        };
        let Some(last) = self.in_flight.get_mut(idx) else {
            return Some(retired);
        };
        last.deferred_buffers.push(retired);
        for entry in self.in_flight.iter_mut().take(idx + 1) {
            entry.touched_buffers.retain(|&r| r != buf_ref);
        }
        None
    }

    /// Reap already-finished front command buffers without blocking, collecting any deferred releases.
    pub(crate) fn reap_completed_into(
        &mut self,
        released: &mut DeferredReleases,
    ) -> Result<(), String> {
        let mut completed_buffers = Vec::new();
        while let Some(front) = self.in_flight.front() {
            match front.cb.status() {
                CommandBufferStatus::Completed => {
                    if let Some(mut done) = self.in_flight.pop_front() {
                        completed_buffers.append(&mut done.deferred_buffers);
                        released.append_from(&mut done);
                    }
                }
                CommandBufferStatus::Error => {
                    let err = front.cb.error();
                    if let Some(mut failed) = self.in_flight.pop_front() {
                        released.append_from(&mut failed);
                    }
                    self.recycle_buffers(completed_buffers);
                    return Err(format!("async command buffer failed: {err:?}"));
                }
                _ => break,
            }
        }
        self.recycle_buffers(completed_buffers);
        Ok(())
    }

    fn drain_prefix(&mut self, count: usize) -> (Vec<CommandBuffer>, DeferredReleases) {
        let take_n = count.min(self.in_flight.len());
        let mut cbs = Vec::with_capacity(take_n);
        let mut released = DeferredReleases::default();
        for mut entry in self.in_flight.drain(..take_n) {
            released.append_from(&mut entry);
            cbs.push(entry.cb);
        }
        (cbs, released)
    }

    /// Drain all queued command buffer handles out of `in_flight` without waiting yet.
    pub(crate) fn take_in_flight(&mut self) -> (Vec<CommandBuffer>, DeferredReleases) {
        self.drain_prefix(self.in_flight.len())
    }

    /// Drain up to `count` oldest command buffers for backpressure without waiting yet.
    pub(crate) fn pop_oldest_in_flight(
        &mut self,
        count: usize,
    ) -> (Vec<CommandBuffer>, DeferredReleases) {
        self.drain_prefix(count)
    }

    /// Drain queued command buffers only up through the last one touching (or writing) any ref in `buf_refs`.
    pub(crate) fn take_in_flight_for_buffers(
        &mut self,
        buf_refs: &[u32],
        writes_only: bool,
    ) -> (Vec<CommandBuffer>, DeferredReleases) {
        if buf_refs.is_empty() {
            return (Vec::new(), DeferredReleases::default());
        }
        let last_idx = self.in_flight.iter().rposition(|entry| {
            let haystack = if writes_only {
                &entry.written_buffers
            } else {
                &entry.touched_buffers
            };
            buf_refs.iter().any(|r| haystack.contains(r))
        });
        let Some(idx) = last_idx else {
            return (Vec::new(), DeferredReleases::default());
        };
        self.drain_prefix(idx + 1)
    }

    /// Drain queued command buffers only up through the last one touching any ref in `tex_refs`.
    pub(crate) fn take_in_flight_for_texture(
        &mut self,
        tex_refs: &[u32],
    ) -> (Vec<CommandBuffer>, DeferredReleases) {
        if tex_refs.is_empty() {
            return (Vec::new(), DeferredReleases::default());
        }
        let last_idx = self
            .in_flight
            .iter()
            .rposition(|entry| tex_refs.iter().any(|r| entry.touched_textures.contains(r)));
        let Some(idx) = last_idx else {
            return (Vec::new(), DeferredReleases::default());
        };
        self.drain_prefix(idx + 1)
    }

    /// Drain up through the first submission carrying deferred bindless indices when pools fill.
    pub(crate) fn take_until_deferred_indices(
        &mut self,
    ) -> Option<(Vec<CommandBuffer>, DeferredReleases)> {
        let pos = self.in_flight.iter().position(|entry| {
            !entry.deferred_texture_indices.is_empty()
                || !entry.deferred_sampler_indices.is_empty()
                || !entry.deferred_pending_pipelines.is_empty()
        })?;
        Some(self.drain_prefix(pos + 1))
    }

    /// Wait for every pending in-flight command buffer on this process before CPU read/mutation.
    pub(crate) fn drain_in_flight(&mut self) -> Result<DeferredReleases, String> {
        let (pending, released) = self.take_in_flight();
        wait_all_cbs(&pending)?;
        Ok(released)
    }
}

const MAX_ORPHAN_DIRTY_SURFACES: usize = 1024;

/// Shared GPU texture entry keyed by `iosurface_id` across processes.
pub(crate) struct SharedSurfaceEntry {
    pub(crate) texture: Texture,
    pub(crate) index: Option<u32>,
    pub(crate) desc: TextureDescriptor,
    pub(crate) holders: BTreeSet<(u64, u32)>,
    pub(crate) gpu_dirty: bool,
    pub(crate) gpu_dirty_writer: Option<u64>,
}

fn iosurface_desc_compatible(existing: &TextureDescriptor, requested: &TextureDescriptor) -> bool {
    existing.texture_type == requested.texture_type
        && existing.width == requested.width
        && existing.height == requested.height
        && existing.depth == requested.depth
        && existing.mipmap_level_count == requested.mipmap_level_count
        && existing.array_length == requested.array_length
        && existing.sample_count == requested.sample_count
        && (existing.usage.as_raw() & requested.usage.as_raw()) == requested.usage.as_raw()
}

/// Composite namespace key `(client_scope, iosurface_id)` preventing collisions across concurrent devices.
pub(crate) type SurfaceNamespaceKey = (u64, u32);

/// Thread-safe registry mapping `(client_scope, IOSurfaceID)` to shared GPU texture and presented-state set.
pub(crate) struct PresentedSurfaceRegistry {
    surfaces: BTreeMap<SurfaceNamespaceKey, SharedSurfaceEntry>,
    presented_ids: BTreeSet<SurfaceNamespaceKey>,
    orphan_dirty_order: VecDeque<SurfaceNamespaceKey>,
}

impl PresentedSurfaceRegistry {
    pub(crate) const fn new() -> Self {
        Self {
            surfaces: BTreeMap::new(),
            presented_ids: BTreeSet::new(),
            orphan_dirty_order: VecDeque::new(),
        }
    }

    pub(crate) fn has_entry_scoped(&self, client_scope: u64, iosurface_id: u32) -> bool {
        iosurface_id != 0 && self.surfaces.contains_key(&(client_scope, iosurface_id))
    }

    #[cfg(test)]
    pub(crate) fn has_entry(&self, iosurface_id: u32) -> bool {
        self.has_entry_scoped(0, iosurface_id)
    }

    pub(crate) fn lookup_shared_scoped(
        &self,
        client_scope: u64,
        iosurface_id: u32,
        desc: &TextureDescriptor,
    ) -> Option<(Texture, Option<u32>, TextureDescriptor, bool)> {
        if iosurface_id == 0 {
            return None;
        }
        let entry = self.surfaces.get(&(client_scope, iosurface_id))?;
        if !iosurface_desc_compatible(&entry.desc, desc) {
            return None;
        }
        let exact_format = entry.desc.pixel_format == desc.pixel_format;
        Some((entry.texture.clone(), entry.index, entry.desc, exact_format))
    }

    pub(crate) fn register_shared_scoped(
        &mut self,
        key: SurfaceNamespaceKey,
        process_ref: u64,
        tex_ref: u32,
        texture: Texture,
        index: Option<u32>,
        desc: TextureDescriptor,
    ) -> Option<u32> {
        let (_client_scope, iosurface_id) = key;
        if iosurface_id == 0 {
            return None;
        }
        self.orphan_dirty_order.retain(|&id| id != key);
        let mut holders = BTreeSet::new();
        holders.insert((process_ref, tex_ref));
        self.surfaces
            .insert(
                key,
                SharedSurfaceEntry {
                    texture,
                    index,
                    desc,
                    holders,
                    gpu_dirty: false,
                    gpu_dirty_writer: None,
                },
            )
            .and_then(|old| old.index)
    }

    pub(crate) fn mark_gpu_dirty_scoped(
        &mut self,
        client_scope: u64,
        iosurface_id: u32,
        writer_process_ref: u64,
    ) {
        let key = (client_scope, iosurface_id);
        if iosurface_id != 0
            && !self.presented_ids.contains(&key)
            && let Some(entry) = self.surfaces.get_mut(&key)
        {
            entry.gpu_dirty = true;
            entry.gpu_dirty_writer = Some(writer_process_ref);
        }
    }

    pub(crate) fn clear_gpu_dirty_scoped(
        &mut self,
        client_scope: u64,
        iosurface_id: u32,
    ) -> Option<u32> {
        if iosurface_id == 0 {
            return None;
        }
        let key = (client_scope, iosurface_id);
        let is_empty = {
            let entry = self.surfaces.get_mut(&key)?;
            entry.gpu_dirty = false;
            entry.gpu_dirty_writer = None;
            entry.holders.is_empty()
        };
        if is_empty {
            self.orphan_dirty_order.retain(|&id| id != key);
            self.surfaces.remove(&key).and_then(|e| e.index)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn is_gpu_dirty(&self, iosurface_id: u32) -> bool {
        self.is_gpu_dirty_scoped(0, iosurface_id)
    }

    #[cfg(test)]
    pub(crate) fn is_gpu_dirty_scoped(&self, client_scope: u64, iosurface_id: u32) -> bool {
        iosurface_id != 0
            && self
                .surfaces
                .get(&(client_scope, iosurface_id))
                .is_some_and(|entry| entry.gpu_dirty)
    }

    pub(crate) fn lookup_readback_source_scoped(
        &self,
        client_scope: u64,
        iosurface_id: u32,
    ) -> Option<(Texture, TextureDescriptor, Vec<u64>)> {
        if iosurface_id == 0 {
            return None;
        }
        let entry = self.surfaces.get(&(client_scope, iosurface_id))?;
        let mut procs = Vec::with_capacity(entry.holders.len() + 1);
        if let Some(writer) = entry.gpu_dirty_writer {
            procs.push(writer);
        }
        for &(holder_proc, _) in &entry.holders {
            if !procs.contains(&holder_proc) {
                procs.push(holder_proc);
            }
        }
        Some((entry.texture.clone(), entry.desc, procs))
    }

    pub(crate) fn attach_holder_scoped(
        &mut self,
        client_scope: u64,
        iosurface_id: u32,
        process_ref: u64,
        tex_ref: u32,
    ) {
        let key = (client_scope, iosurface_id);
        if iosurface_id != 0
            && let Some(entry) = self.surfaces.get_mut(&key)
        {
            entry.holders.insert((process_ref, tex_ref));
            self.orphan_dirty_order.retain(|&id| id != key);
        }
    }

    fn track_orphan_dirty_into(&mut self, key: SurfaceNamespaceKey, released: &mut Vec<u32>) {
        self.orphan_dirty_order.retain(|&id| id != key);
        self.orphan_dirty_order.push_back(key);
        while self.orphan_dirty_order.len() > MAX_ORPHAN_DIRTY_SURFACES {
            let Some(evict_id) = self.orphan_dirty_order.pop_front() else {
                break;
            };
            if self
                .surfaces
                .get(&evict_id)
                .is_some_and(|e| e.holders.is_empty())
                && let Some(evicted) = self.surfaces.remove(&evict_id)
            {
                crate::server::log_line(&format!(
                    "xsim-gpud warn orphan_dirty_evict scope={} iosurface_id={}",
                    evict_id.0, evict_id.1
                ));
                if let Some(idx) = evicted.index {
                    released.push(idx);
                }
            }
        }
    }

    pub(crate) fn remove_holder_scoped(
        &mut self,
        client_scope: u64,
        iosurface_id: u32,
        process_ref: u64,
        tex_ref: u32,
    ) -> Option<u32> {
        if iosurface_id == 0 {
            return None;
        }
        let key = (client_scope, iosurface_id);
        let (is_empty, is_dirty) = {
            let entry = self.surfaces.get_mut(&key)?;
            entry.holders.remove(&(process_ref, tex_ref));
            // The caller has drained this holder. Other holders still appear
            // in the set and are checked independently before readback.
            if entry.gpu_dirty_writer == Some(process_ref) {
                entry.gpu_dirty_writer = None;
            }
            (entry.holders.is_empty(), entry.gpu_dirty)
        };
        if !is_empty {
            return None;
        }
        if !is_dirty || self.presented_ids.contains(&key) {
            self.orphan_dirty_order.retain(|&id| id != key);
            return self.surfaces.remove(&key).and_then(|e| e.index);
        }
        let mut evicted = Vec::new();
        self.track_orphan_dirty_into(key, &mut evicted);
        debug_assert!(evicted.len() <= 1);
        evicted.into_iter().next()
    }

    pub(crate) fn holders_scoped(&self, client_scope: u64, iosurface_id: u32) -> Vec<(u64, u32)> {
        if iosurface_id == 0 {
            return Vec::new();
        }
        let Some(entry) = self.surfaces.get(&(client_scope, iosurface_id)) else {
            return Vec::new();
        };
        collect_entry_holders(entry)
    }

    pub(crate) fn resolve_present_source_with_holders_scoped(
        &mut self,
        client_scope: u64,
        iosurface_id: u32,
    ) -> Option<(Texture, Vec<(u64, u32)>)> {
        if iosurface_id == 0 {
            return None;
        }
        let key = (client_scope, iosurface_id);
        self.presented_ids.insert(key);
        self.orphan_dirty_order.retain(|&id| id != key);
        let entry = self.surfaces.get_mut(&key)?;
        let holders = collect_entry_holders(entry);
        entry.gpu_dirty = false;
        entry.gpu_dirty_writer = None;
        Some((entry.texture.clone(), holders))
    }

    #[cfg(test)]
    pub(crate) fn resolve_present_source_scoped(
        &mut self,
        client_scope: u64,
        iosurface_id: u32,
    ) -> Option<Texture> {
        self.resolve_present_source_with_holders_scoped(client_scope, iosurface_id)
            .map(|(tex, _)| tex)
    }

    #[cfg(test)]
    pub(crate) fn resolve_present_source(&mut self, iosurface_id: u32) -> Option<Texture> {
        self.resolve_present_source_scoped(0, iosurface_id)
    }

    pub(crate) fn is_presented_scoped(&self, client_scope: u64, iosurface_id: u32) -> bool {
        iosurface_id != 0 && self.presented_ids.contains(&(client_scope, iosurface_id))
    }

    #[cfg(test)]
    pub(crate) fn is_presented(&self, iosurface_id: u32) -> bool {
        self.is_presented_scoped(0, iosurface_id)
    }

    pub(crate) fn clear(&mut self) {
        self.surfaces.clear();
        self.presented_ids.clear();
        self.orphan_dirty_order.clear();
    }

    pub(crate) fn purge_scope(&mut self, client_scope: u64) -> Vec<u32> {
        let keys: Vec<(u64, u32)> = self
            .surfaces
            .keys()
            .copied()
            .filter(|&(scope, _)| scope == client_scope)
            .collect();
        let mut indices = Vec::new();
        for key in keys {
            if let Some(entry) = self.surfaces.remove(&key)
                && let Some(idx) = entry.index
            {
                indices.push(idx);
            }
        }
        self.presented_ids
            .retain(|&(scope, _)| scope != client_scope);
        self.orphan_dirty_order
            .retain(|&(scope, _)| scope != client_scope);
        indices
    }
}

fn collect_entry_holders(entry: &SharedSurfaceEntry) -> Vec<(u64, u32)> {
    let mut holders: Vec<(u64, u32)> = entry.holders.iter().copied().collect();
    if let Some(writer) = entry.gpu_dirty_writer
        && !holders.iter().any(|&(proc_ref, _)| proc_ref == writer)
    {
        holders.push((writer, 0));
    }
    holders
}

/// Only a terminal GPU error proves that the command buffer is done.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DrainFailure {
    Wait(String),
    Finished(String),
}

impl DrainFailure {
    pub(crate) const fn incomplete(&self) -> bool {
        matches!(self, Self::Wait(_))
    }
}

impl From<DrainFailure> for String {
    fn from(error: DrainFailure) -> Self {
        match error {
            DrainFailure::Wait(message) | DrainFailure::Finished(message) => message,
        }
    }
}

pub(crate) fn wait_all_cbs(pending: &[CommandBuffer]) -> Result<(), String> {
    DeferredReleases::wait_for(pending).map_err(String::from)
}

impl DeferredReleases {
    pub(crate) fn wait_for(pending: &[CommandBuffer]) -> Result<(), DrainFailure> {
        batch_result(pending.iter().map(wait_verify_cb))
    }
}

// Always wait the entire batch. A later wait failure overrides an earlier
// terminal error because the releases cover all submitted work.
pub(super) fn batch_result(
    waits: impl Iterator<Item = Result<(), DrainFailure>>,
) -> Result<(), DrainFailure> {
    let mut result = Ok(());
    for error in waits.filter_map(Result::err) {
        if result.is_ok() || error.incomplete() && !matches!(result, Err(DrainFailure::Wait(_))) {
            result = Err(error);
        }
    }
    result
}

pub(crate) fn wait_verify_cb(cb: &CommandBuffer) -> Result<(), DrainFailure> {
    let _phase = crate::server::phase("wait");
    cb.wait_until_completed()
        .map_err(|e| DrainFailure::Wait(format!("wait_until_completed failed: {e}")))?;
    match cb.status() {
        CommandBufferStatus::Completed => Ok(()),
        CommandBufferStatus::Error => Err(DrainFailure::Finished(format!(
            "command buffer finished with status Error: {:?}",
            cb.error()
        ))),
        other => Err(DrainFailure::Wait(format!(
            "command buffer still in flight: {other:?}"
        ))),
    }
}

// Let the server drain with typed errors before the readback helpers run.
impl super::PreparedGetBytes {
    pub(crate) fn take_pending_cbs(&mut self) -> Vec<CommandBuffer> {
        std::mem::take(&mut self.pending_cbs)
    }
}

impl super::PreparedReadbackIosurface {
    pub(crate) fn take_pending_cbs(&mut self) -> Vec<CommandBuffer> {
        std::mem::take(&mut self.pending_cbs)
    }
}

pub(crate) fn alloc_constexpr_samplers(
    sampler_pool: &Mutex<IndexPool>,
    allocated: &mut Vec<u32>,
    samplers: &[NumberedSampler],
) -> Result<Vec<u32>, metal2vulkan_runtime::Error> {
    let mut pool = sampler_pool.lock().unwrap_or_else(PoisonError::into_inner);
    let max_samplers = pool.end.saturating_sub(pool.first);
    let mut ids = Vec::with_capacity(samplers.len());
    for _ in samplers {
        if let Ok(id) = pool.alloc() {
            allocated.push(id);
            ids.push(id);
        } else {
            for id in allocated.drain(..) {
                pool.release(id);
            }
            return Err(metal2vulkan_runtime::Error::Limit(
                metal2vulkan_runtime::Limit::DeviceSamplers { max: max_samplers },
            ));
        }
    }
    Ok(ids)
}

pub(crate) fn release_sampler_indices(sampler_pool: &Mutex<IndexPool>, indices: Vec<u32>) {
    if indices.is_empty() {
        return;
    }
    let mut pool = sampler_pool.lock().unwrap_or_else(PoisonError::into_inner);
    for idx in indices {
        pool.release(idx);
    }
}
