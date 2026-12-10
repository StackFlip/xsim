//! Compute encoder deserialization for serialized Metal command segments.

use metal2vulkan_runtime::{
    BindingAccess, CommandBuffer, DispatchType, Region, Resource, ResourceUsage,
};

use super::bindings::{
    for_each_buffer_binding, for_each_sampler_binding, for_each_sampler_lod_binding,
    for_each_texture_binding, lookup_opt_sampler,
};
use super::{
    ActiveComputeEncoder, ActiveEncoder, ExecutionReport, lookup_buffer, lookup_fence,
    next_command, opt_buffer, opt_texture, read_u64_triple_u32, require_len, validate_u32_list,
};
use crate::backend::ProcessState;
use crate::wire::{u32_le, u64_le, u64_to_u32};

#[expect(
    clippy::too_many_arguments,
    reason = "segment execution passes explicit command buffer, state, and mutable cursor refs"
)]
pub(super) fn execute_block(
    cb: &CommandBuffer,
    proc: &ProcessState,
    seg_idx: usize,
    block: &[u8],
    is_continuation: bool,
    keep_open: bool,
    active: &mut Option<ActiveEncoder>,
    report: &mut ExecutionReport,
) -> Result<(), String> {
    let mut boff = 0usize;

    let mut state = if is_continuation {
        match active.take() {
            Some(ActiveEncoder::Compute(state)) => state,
            Some(_) => {
                return Err(format!(
                    "compute seg {seg_idx}: compute continuation conflicts with active encoder"
                ));
            }
            None => {
                return Err(format!(
                    "compute seg {seg_idx}: compute continuation with no active compute encoder"
                ));
            }
        }
    } else {
        if active.is_some() {
            return Err(format!(
                "compute seg {seg_idx}: previous encoder still open before new compute"
            ));
        }
        report.passes += 1;
        let enc = cb
            .compute_command_encoder(DispatchType::Serial)
            .map_err(|e| format!("compute seg {seg_idx}: compute_command_encoder failed: {e}"))?;
        Box::new(ActiveComputeEncoder {
            enc,
            pipeline_ref: None,
            bound_buffers: [None; 31],
            bound_textures: [None; 128],
        })
    };

    while let Some((cmd_id, pay)) =
        next_command(block, &mut boff, || format!("compute seg {seg_idx}"))?
    {
        execute_command(&mut state, proc, cmd_id, pay, report)?;
    }

    if keep_open {
        *active = Some(ActiveEncoder::Compute(state));
    } else {
        state.enc.end_encoding();
    }
    Ok(())
}

fn record_compute_written_resources(
    state: &ActiveComputeEncoder,
    proc: &ProcessState,
    report: &mut ExecutionReport,
) {
    let Some(pipe_ref) = state.pipeline_ref else {
        return;
    };
    let Some(cp) = proc.compute_pipelines.get(&pipe_ref) else {
        return;
    };
    for (slot, access) in cp.state.buffer_accesses() {
        if matches!(access, BindingAccess::WriteOnly | BindingAccess::ReadWrite)
            && let Some(buf_ref) = state.bound_buffers.get(slot as usize).copied().flatten()
        {
            report.gpu_written_buffers.push(buf_ref);
        }
    }
    for (slot, access) in cp.state.texture_accesses() {
        if matches!(access, BindingAccess::WriteOnly | BindingAccess::ReadWrite)
            && let Some(tex_ref) = state.bound_textures.get(slot as usize).copied().flatten()
        {
            report.gpu_written_textures.push(tex_ref);
        }
    }
}

fn parse_compute_resource_usage(raw: u32) -> Option<ResourceUsage> {
    let mut usage: Option<ResourceUsage> = None;
    let mut push = |flag: ResourceUsage| {
        usage = Some(usage.map_or(flag, |u| u | flag));
    };
    if (raw & 1) != 0 {
        push(ResourceUsage::READ);
    }
    if (raw & 2) != 0 {
        push(ResourceUsage::WRITE);
    }
    if (raw & 4) != 0 {
        push(ResourceUsage::SAMPLE);
    }
    usage
}

fn exec_use_resources(
    state: &mut ActiveComputeEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    let count = validate_u32_list(cmd_id, pay, 8, "resource list")?;
    let raw_usage = u32_le(pay, 4)?;
    let usage = parse_compute_resource_usage(raw_usage);
    let writes = (raw_usage & 2) != 0;
    for i in 0..count {
        let res_ref = u32_le(pay, 8 + i * 4)?;
        if res_ref == 0 {
            continue;
        }
        if let Some(hosted) = proc.buffers.get(&res_ref) {
            if let Some(u) = usage {
                state
                    .enc
                    .use_resource(Resource::Buffer(&hosted.buffer), u)
                    .map_err(|e| format!("cmd 135 use_resource(buffer {res_ref}): {e}"))?;
            }
            report.gpu_touched_buffers.push(res_ref);
            if writes {
                report.gpu_written_buffers.push(res_ref);
            }
        } else if let Some(hosted) = proc.textures.get(&res_ref) {
            if let Some(u) = usage {
                state
                    .enc
                    .use_resource(Resource::Texture(&hosted.texture), u)
                    .map_err(|e| format!("cmd 135 use_resource(texture {res_ref}): {e}"))?;
            }
            report.gpu_touched_textures.push(res_ref);
            if writes {
                report.gpu_written_textures.push(res_ref);
            }
        } else {
            return Err(format!("cmd 135: unknown resource ref {res_ref}"));
        }
    }
    Ok(())
}

fn exec_compute_dispatch(
    state: &mut ActiveComputeEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        200 => {
            require_len(pay, 48, cmd_id)?;
            let tg = read_u64_triple_u32(pay, 0, "cmd 200.threadgroupsPerGrid")?;
            let tptg = read_u64_triple_u32(pay, 24, "cmd 200.threadsPerThreadgroup")?;
            state
                .enc
                .dispatch_threadgroups(tg, tptg)
                .map_err(|e| format!("cmd 200 dispatch_threadgroups failed: {e}"))?;
        }
        201 => {
            require_len(pay, 36, cmd_id)?;
            let tptg = read_u64_triple_u32(pay, 0, "cmd 201.threadsPerThreadgroup")?;
            let ind_off = u64_le(pay, 24)?;
            let ind_buf = lookup_buffer(
                proc,
                u32_le(pay, 32)?,
                "cmd 201.indirectBuffer",
                &mut report.gpu_touched_buffers,
            )?;
            state
                .enc
                .dispatch_threadgroups_with_indirect_buffer(ind_buf, ind_off, tptg)
                .map_err(|e| {
                    format!("cmd 201 dispatch_threadgroups_with_indirect_buffer failed: {e}")
                })?;
        }
        202 => {
            require_len(pay, 48, cmd_id)?;
            let grid = read_u64_triple_u32(pay, 0, "cmd 202.threadsPerGrid")?;
            let group = read_u64_triple_u32(pay, 24, "cmd 202.threadsPerThreadgroup")?;
            state
                .enc
                .dispatch_threads(grid, group)
                .map_err(|e| format!("cmd 202 dispatch_threads failed: {e}"))?;
        }
        other => return Err(format!("unexpected compute dispatch cmd {other}")),
    }
    record_compute_written_resources(state, proc, report);
    report.dispatches += 1;
    Ok(())
}

fn exec_compute_bindings(
    state: &mut ActiveComputeEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        203 => for_each_buffer_binding(cmd_id, pay, |slot, buf_ref, offset| {
            let buf = opt_buffer(
                proc,
                buf_ref,
                "compute.setBuffers",
                &mut report.gpu_touched_buffers,
            )?;
            state
                .enc
                .set_buffer(buf, offset, slot)
                .map_err(|e| format!("cmd 203 slot {slot}: {e}"))?;
            if let Some(entry) = state.bound_buffers.get_mut(slot as usize) {
                *entry = (buf_ref != 0).then_some(buf_ref);
            }
            Ok(())
        }),
        204 => for_each_sampler_binding(cmd_id, pay, |slot, samp_ref| {
            let samp = lookup_opt_sampler(proc, samp_ref, cmd_id)?;
            state
                .enc
                .set_sampler_state(samp, slot)
                .map_err(|e| format!("cmd 204 slot {slot}: {e}"))
        }),
        205 => for_each_sampler_lod_binding(cmd_id, pay, |slot, samp_ref, min_lod, max_lod| {
            let samp = lookup_opt_sampler(proc, samp_ref, cmd_id)?;
            state
                .enc
                .set_sampler_state_with_lod_clamps(samp, min_lod, max_lod, slot)
                .map_err(|e| format!("cmd 205 slot {slot}: {e}"))
        }),
        206 => for_each_texture_binding(cmd_id, pay, |slot, tex_ref| {
            let tex = opt_texture(
                proc,
                tex_ref,
                "compute.setTextures",
                &mut report.gpu_touched_textures,
            )?;
            state
                .enc
                .set_texture(tex, slot)
                .map_err(|e| format!("cmd 206 slot {slot}: {e}"))?;
            if let Some(entry) = state.bound_textures.get_mut(slot as usize) {
                *entry = (tex_ref != 0).then_some(tex_ref);
            }
            Ok(())
        }),
        other => Err(format!("unexpected compute binding cmd {other}")),
    }
}

fn execute_command(
    state: &mut ActiveComputeEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        134 => validate_u32_list(cmd_id, pay, 4, "heap list").map(|_| ()),
        135 => exec_use_resources(state, proc, cmd_id, pay, report),
        200..=202 => exec_compute_dispatch(state, proc, cmd_id, pay, report),
        203..=206 => exec_compute_bindings(state, proc, cmd_id, pay, report),
        207..=211 => exec_compute_state(state, proc, cmd_id, pay, report),
        212..=215 => exec_compute_sync(state, proc, cmd_id, pay),
        other => Err(format!("unsupported compute command {other}")),
    }
}

fn exec_compute_state(
    state: &mut ActiveComputeEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        207 => {
            require_len(pay, 12, cmd_id)?;
            state
                .enc
                .set_buffer_offset(u64_le(pay, 4)?, u32_le(pay, 0)?)
                .map_err(|e| format!("cmd 207 set_buffer_offset failed: {e}"))
        }
        208 => {
            require_len(pay, 4, cmd_id)?;
            let pipe_ref = u32_le(pay, 0)?;
            let cp = proc
                .compute_pipelines
                .get(&pipe_ref)
                .ok_or_else(|| format!("cmd 208: unknown computePipeline ref {pipe_ref}"))?;
            state
                .enc
                .set_compute_pipeline_state(&cp.state)
                .map_err(|e| format!("cmd 208 set_compute_pipeline_state failed: {e}"))?;
            state.pipeline_ref = Some(pipe_ref);
            Ok(())
        }
        209 => {
            require_len(pay, 48, cmd_id)?;
            state.enc.set_stage_in_region(Region {
                origin: read_u64_triple_u32(pay, 0, "cmd 209.origin")?,
                size: read_u64_triple_u32(pay, 24, "cmd 209.size")?,
            });
            Ok(())
        }
        210 => {
            require_len(pay, 12, cmd_id)?;
            let ind_buf = lookup_buffer(
                proc,
                u32_le(pay, 0)?,
                "cmd 210.indirectBuffer",
                &mut report.gpu_touched_buffers,
            )?;
            state
                .enc
                .set_stage_in_region_with_indirect_buffer(ind_buf, u64_le(pay, 4)?)
                .map_err(|e| {
                    format!("cmd 210 set_stage_in_region_with_indirect_buffer failed: {e}")
                })
        }
        211 => {
            require_len(pay, 12, cmd_id)?;
            let len = u64_to_u32(u64_le(pay, 0)?, "cmd 211.threadgroupMemoryLength")?;
            state
                .enc
                .set_threadgroup_memory_length(len, u32_le(pay, 8)?)
                .map_err(|e| format!("cmd 211 set_threadgroup_memory_length failed: {e}"))
        }
        other => Err(format!("unsupported compute state command {other}")),
    }
}

fn exec_compute_sync(
    state: &mut ActiveComputeEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
) -> Result<(), String> {
    match cmd_id {
        212 | 213 => {
            require_len(pay, 4, cmd_id)?;
            let fence = lookup_fence(proc, u32_le(pay, 0)?, "compute.fence")?;
            if cmd_id == 212 {
                state
                    .enc
                    .update_fence(fence)
                    .map_err(|e| format!("cmd 212 update_fence failed: {e}"))
            } else {
                state
                    .enc
                    .wait_for_fence(fence)
                    .map_err(|e| format!("cmd 213 wait_for_fence failed: {e}"))
            }
        }
        214 => {
            validate_u32_list(cmd_id, pay, 4, "barrier resource list")?;
            state.enc.memory_barrier();
            Ok(())
        }
        215 => {
            require_len(pay, 4, cmd_id)?;
            state.enc.memory_barrier();
            Ok(())
        }
        other => Err(format!("unsupported compute sync command {other}")),
    }
}
