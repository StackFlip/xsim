//! Per-process Vulkan/Metal resource ownership and async in-flight queue tracking.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Mutex, PoisonError};

use metal2vulkan::library::{Function, FunctionStage};
use metal2vulkan_runtime::{
    Block, Buffer, CommandBuffer, CommandBufferStatus, CommandQueue, ComputePipelineState,
    DepthStencilState, Fence, IndexGrant, NumberedSampler, RenderPipelineState, SamplerState,
    Texture, TextureDescriptor,
};

use crate::protocol::MmapShared;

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

/// Drop order is load-bearing: `buffer` drops before `_block` before `guest_shmem`.
pub(crate) struct HostedBuffer {
    pub(crate) buffer: Buffer,
    pub(crate) _block: Block,
    pub(crate) guest_shmem: Option<MmapShared>,
    pub(crate) _options: u64,
}

impl HostedBuffer {
    pub(crate) const fn has_guest_shmem(&self) -> bool {
        self.guest_shmem.is_some()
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
        Ok(len)
    }
}

pub(crate) struct HostedTexture {
    pub(crate) texture: Texture,
    pub(crate) index: Option<u32>,
    pub(crate) descriptor: TextureDescriptor,
    pub(crate) parent_ref: Option<u32>,
    pub(crate) iosurface_id: u32,
    pub(crate) shared_iosurface: bool,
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

pub(crate) struct HostedRenderPipeline {
    pub(crate) state: RenderPipelineState,
    pub(crate) constexpr_sampler_indices: Vec<u32>,
    pub(crate) _label: String,
}

pub(crate) struct HostedComputePipeline {
    pub(crate) state: ComputePipelineState,
    pub(crate) constexpr_sampler_indices: Vec<u32>,
    pub(crate) _label: String,
}

pub(crate) struct ProcessState {
    next_ref: u32,
    pub(crate) buffers: BTreeMap<u32, HostedBuffer>,
    pub(crate) textures: BTreeMap<u32, HostedTexture>,
    pub(crate) samplers: BTreeMap<u32, HostedSampler>,
    pub(crate) depth_stencils: BTreeMap<u32, DepthStencilState>,
    pub(crate) fences: BTreeMap<u32, Fence>,
    pub(crate) functions: BTreeMap<u32, HostedFunction>,
    pub(crate) render_pipelines: BTreeMap<u32, HostedRenderPipeline>,
    pub(crate) compute_pipelines: BTreeMap<u32, HostedComputePipeline>,
    pub(crate) queues: BTreeMap<u32, CommandQueue>,
    pub(crate) in_flight: VecDeque<CommandBuffer>,
}

impl ProcessState {
    pub(crate) fn new() -> Self {
        Self {
            next_ref: 1,
            buffers: BTreeMap::new(),
            textures: BTreeMap::new(),
            samplers: BTreeMap::new(),
            depth_stencils: BTreeMap::new(),
            fences: BTreeMap::new(),
            functions: BTreeMap::new(),
            render_pipelines: BTreeMap::new(),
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
            || self.functions.contains_key(&id)
            || self.render_pipelines.contains_key(&id)
            || self.compute_pipelines.contains_key(&id)
            || self.queues.contains_key(&id)
    }

    pub(crate) fn alloc_ref(&mut self) -> Result<u32, String> {
        for _ in 0..u32::MAX {
            let candidate = self.next_ref;
            self.next_ref = self.next_ref.wrapping_add(1);
            if self.next_ref == 0 {
                self.next_ref = 1;
            }
            if candidate != 0 && !self.contains_ref(candidate) {
                return Ok(candidate);
            }
        }
        Err("exhausted per-process object references".to_owned())
    }

    /// Reap already-finished front command buffers without blocking.
    pub(crate) fn reap_completed(&mut self) -> Result<(), String> {
        while let Some(front) = self.in_flight.front() {
            match front.status() {
                CommandBufferStatus::Completed => {
                    let _ = self.in_flight.pop_front();
                }
                CommandBufferStatus::Error => {
                    let err = front.error();
                    let _ = self.in_flight.pop_front();
                    return Err(format!("async command buffer failed: {err:?}"));
                }
                _ => break,
            }
        }
        Ok(())
    }

    /// Drain all queued command buffer handles out of `in_flight` without waiting yet.
    pub(crate) fn take_in_flight(&mut self) -> Vec<CommandBuffer> {
        self.in_flight.drain(..).collect()
    }

    /// Wait for every pending in-flight command buffer on this process before CPU read/mutation.
    pub(crate) fn drain_in_flight(&mut self) -> Result<(), String> {
        let pending = self.take_in_flight();
        wait_all_cbs(&pending)
    }
}

/// Shared GPU texture entry keyed by `iosurface_id` across processes.
pub(crate) struct SharedSurfaceEntry {
    pub(crate) texture: Texture,
    pub(crate) index: Option<u32>,
    pub(crate) desc: TextureDescriptor,
    pub(crate) holders: BTreeSet<(u64, u32)>,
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

/// Thread-safe registry mapping `IOSurfaceID` to shared GPU texture and presented-state set.
pub(crate) struct PresentedSurfaceRegistry {
    surfaces: BTreeMap<u32, SharedSurfaceEntry>,
    presented_ids: BTreeSet<u32>,
}

impl PresentedSurfaceRegistry {
    pub(crate) const fn new() -> Self {
        Self {
            surfaces: BTreeMap::new(),
            presented_ids: BTreeSet::new(),
        }
    }

    pub(crate) fn has_entry(&self, iosurface_id: u32) -> bool {
        iosurface_id != 0 && self.surfaces.contains_key(&iosurface_id)
    }

    pub(crate) fn lookup_shared(
        &self,
        iosurface_id: u32,
        desc: &TextureDescriptor,
    ) -> Option<(Texture, Option<u32>, TextureDescriptor, bool)> {
        if iosurface_id == 0 {
            return None;
        }
        let entry = self.surfaces.get(&iosurface_id)?;
        if !iosurface_desc_compatible(&entry.desc, desc) {
            return None;
        }
        let exact_format = entry.desc.pixel_format == desc.pixel_format;
        Some((entry.texture.clone(), entry.index, entry.desc, exact_format))
    }

    pub(crate) fn register_shared(
        &mut self,
        iosurface_id: u32,
        process_ref: u64,
        tex_ref: u32,
        texture: Texture,
        index: Option<u32>,
        desc: TextureDescriptor,
    ) {
        if iosurface_id == 0 {
            return;
        }
        let mut holders = BTreeSet::new();
        holders.insert((process_ref, tex_ref));
        self.surfaces.insert(
            iosurface_id,
            SharedSurfaceEntry {
                texture,
                index,
                desc,
                holders,
            },
        );
    }

    pub(crate) fn attach_holder(&mut self, iosurface_id: u32, process_ref: u64, tex_ref: u32) {
        if iosurface_id != 0
            && let Some(entry) = self.surfaces.get_mut(&iosurface_id)
        {
            entry.holders.insert((process_ref, tex_ref));
        }
    }

    pub(crate) fn remove_holder(
        &mut self,
        iosurface_id: u32,
        process_ref: u64,
        tex_ref: u32,
    ) -> Option<u32> {
        if iosurface_id == 0 {
            return None;
        }
        let is_empty = {
            let entry = self.surfaces.get_mut(&iosurface_id)?;
            entry.holders.remove(&(process_ref, tex_ref));
            entry.holders.is_empty()
        };
        if is_empty {
            self.surfaces.remove(&iosurface_id).and_then(|e| e.index)
        } else {
            None
        }
    }

    pub(crate) fn remove_process(&mut self, process_ref: u64) -> Vec<u32> {
        let mut empty_ids = Vec::new();
        for (&surface_id, entry) in &mut self.surfaces {
            entry
                .holders
                .retain(|&(owner_proc, _)| owner_proc != process_ref);
            if entry.holders.is_empty() {
                empty_ids.push(surface_id);
            }
        }
        let mut released_indices = Vec::new();
        for id in empty_ids {
            if let Some(entry) = self.surfaces.remove(&id)
                && let Some(idx) = entry.index
            {
                released_indices.push(idx);
            }
        }
        released_indices
    }

    pub(crate) fn resolve_present_source(&mut self, iosurface_id: u32) -> Option<Texture> {
        if iosurface_id == 0 {
            return None;
        }
        self.presented_ids.insert(iosurface_id);
        self.surfaces
            .get(&iosurface_id)
            .map(|entry| entry.texture.clone())
    }

    pub(crate) fn is_presented(&self, iosurface_id: u32) -> bool {
        iosurface_id != 0 && self.presented_ids.contains(&iosurface_id)
    }

    pub(crate) fn clear(&mut self) {
        self.surfaces.clear();
        self.presented_ids.clear();
    }
}

/// Wait for all command buffers in `pending` to finish without errors.
pub(crate) fn wait_all_cbs(pending: &[CommandBuffer]) -> Result<(), String> {
    for cb in pending {
        wait_verify_cb(cb)?;
    }
    Ok(())
}

pub(crate) fn wait_verify_cb(cb: &CommandBuffer) -> Result<(), String> {
    cb.wait_until_completed()
        .map_err(|e| format!("wait_until_completed failed: {e}"))?;
    match cb.status() {
        CommandBufferStatus::Completed => Ok(()),
        other => Err(format!(
            "command buffer finished with status {other:?}: {:?}",
            cb.error()
        )),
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
