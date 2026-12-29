//! Binding list iterators shared by render and compute command deserializers.

use super::{ExecutionReport, require_len, validate_u32_list};
use crate::backend::ProcessState;
use crate::wire::{f32_le, u32_le, u64_le};
use metal2vulkan_runtime::{Error, Resource, ResourceUsage, SamplerState};

pub(super) fn lookup_opt_sampler(
    proc: &ProcessState,
    samp_ref: u32,
    cmd_id: u32,
) -> Result<Option<&SamplerState>, String> {
    if samp_ref == 0 {
        return Ok(None);
    }
    proc.samplers
        .get(&samp_ref)
        .map(|s| Some(&s.sampler))
        .ok_or_else(|| format!("cmd {cmd_id}: unknown sampler ref {samp_ref}"))
}

pub(super) fn for_each_buffer_binding(
    cmd_id: u32,
    pay: &[u8],
    mut f: impl FnMut(u32, u32, u64) -> Result<(), String>,
) -> Result<(), String> {
    require_len(pay, 8, cmd_id)?;
    let loc = u32_le(pay, 0)?;
    let len = u32_le(pay, 4)? as usize;
    let need = len
        .checked_mul(12)
        .and_then(|n| n.checked_add(8))
        .ok_or_else(|| format!("cmd {cmd_id}: buffer list len overflow"))?;
    require_len(pay, need, cmd_id)?;
    for i in 0..len {
        let entry = 8 + i * 12;
        let buf_ref = u32_le(pay, entry)?;
        let offset = u64_le(pay, entry + 4)?;
        let idx = u32::try_from(i).map_err(|_| format!("cmd {cmd_id}: buffer index overflow"))?;
        let slot = loc
            .checked_add(idx)
            .ok_or_else(|| format!("cmd {cmd_id}: buffer slot overflow"))?;
        f(slot, buf_ref, offset)?;
    }
    Ok(())
}

pub(super) fn for_each_sampler_binding(
    cmd_id: u32,
    pay: &[u8],
    mut f: impl FnMut(u32, u32) -> Result<(), String>,
) -> Result<(), String> {
    require_len(pay, 8, cmd_id)?;
    let loc = u32_le(pay, 0)?;
    let len = u32_le(pay, 4)? as usize;
    let need = len
        .checked_mul(4)
        .and_then(|n| n.checked_add(8))
        .ok_or_else(|| format!("cmd {cmd_id}: sampler list len overflow"))?;
    require_len(pay, need, cmd_id)?;
    for i in 0..len {
        let samp_ref = u32_le(pay, 8 + i * 4)?;
        let idx = u32::try_from(i).map_err(|_| format!("cmd {cmd_id}: sampler index overflow"))?;
        let slot = loc
            .checked_add(idx)
            .ok_or_else(|| format!("cmd {cmd_id}: sampler slot overflow"))?;
        f(slot, samp_ref)?;
    }
    Ok(())
}

pub(super) fn for_each_sampler_lod_binding(
    cmd_id: u32,
    pay: &[u8],
    mut f: impl FnMut(u32, u32, f32, f32) -> Result<(), String>,
) -> Result<(), String> {
    require_len(pay, 8, cmd_id)?;
    let loc = u32_le(pay, 0)?;
    let len = u32_le(pay, 4)? as usize;
    let need = len
        .checked_mul(12)
        .and_then(|n| n.checked_add(8))
        .ok_or_else(|| format!("cmd {cmd_id}: sampler LOD list len overflow"))?;
    require_len(pay, need, cmd_id)?;
    for i in 0..len {
        let entry = 8 + i * 12;
        let samp_ref = u32_le(pay, entry)?;
        let min_lod = f32_le(pay, entry + 4)?;
        let max_lod = f32_le(pay, entry + 8)?;
        let idx = u32::try_from(i).map_err(|_| format!("cmd {cmd_id}: sampler index overflow"))?;
        let slot = loc
            .checked_add(idx)
            .ok_or_else(|| format!("cmd {cmd_id}: sampler slot overflow"))?;
        f(slot, samp_ref, min_lod, max_lod)?;
    }
    Ok(())
}

pub(super) fn for_each_texture_binding(
    cmd_id: u32,
    pay: &[u8],
    mut f: impl FnMut(u32, u32) -> Result<(), String>,
) -> Result<(), String> {
    require_len(pay, 8, cmd_id)?;
    let loc = u32_le(pay, 0)?;
    let len = u32_le(pay, 4)? as usize;
    let need = len
        .checked_mul(4)
        .and_then(|n| n.checked_add(8))
        .ok_or_else(|| format!("cmd {cmd_id}: texture list len overflow"))?;
    require_len(pay, need, cmd_id)?;
    for i in 0..len {
        let tex_ref = u32_le(pay, 8 + i * 4)?;
        let idx = u32::try_from(i).map_err(|_| format!("cmd {cmd_id}: texture index overflow"))?;
        let slot = loc
            .checked_add(idx)
            .ok_or_else(|| format!("cmd {cmd_id}: texture slot overflow"))?;
        f(slot, tex_ref)?;
    }
    Ok(())
}

fn resource_usage(raw: u32) -> Option<ResourceUsage> {
    [
        (1, ResourceUsage::READ),
        (2, ResourceUsage::WRITE),
        (4, ResourceUsage::SAMPLE),
    ]
    .into_iter()
    .filter(|(bit, _)| raw & bit != 0)
    .map(|(_, usage)| usage)
    .reduce(|all, usage| all | usage)
}

/// `useResources:count:usage:` of either encoder: `declare` tells the encoder about each resource,
/// which its shaders may reach through a pointer or an ID rather than a slot.
pub(super) fn use_resources(
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
    mut declare: impl FnMut(Resource<'_>, ResourceUsage) -> Result<(), Error>,
) -> Result<(), String> {
    let count = validate_u32_list(cmd_id, pay, 8, "resource list")?;
    let raw_usage = u32_le(pay, 4)?;
    let usage = resource_usage(raw_usage);
    let writes = raw_usage & 2 != 0;
    for i in 0..count {
        let res_ref = u32_le(pay, 8 + i * 4)?;
        if res_ref == 0 {
            continue;
        }
        let (resource, touched, written) = if let Some(hosted) = proc.buffers.get(&res_ref) {
            (
                Resource::Buffer(&hosted.buffer),
                &mut report.gpu_touched_buffers,
                &mut report.gpu_written_buffers,
            )
        } else if let Some(hosted) = proc.textures.get(&res_ref) {
            (
                Resource::Texture(&hosted.texture),
                &mut report.gpu_touched_textures,
                &mut report.gpu_written_textures,
            )
        } else {
            return Err(format!("cmd {cmd_id}: unknown resource ref {res_ref}"));
        };
        if let Some(usage) = usage {
            declare(resource, usage)
                .map_err(|e| format!("cmd {cmd_id} use_resource({res_ref}): {e}"))?;
        }
        touched.push(res_ref);
        if writes {
            written.push(res_ref);
        }
    }
    Ok(())
}
