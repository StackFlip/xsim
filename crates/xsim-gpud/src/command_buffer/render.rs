//! Render pass & render encoder deserialization for serialized Metal segments.

use metal2vulkan_runtime::{
    ClearColor, CommandBuffer, DepthClipMode, IndexBuffer, IndexType, LoadAction,
    MAX_COLOR_ATTACHMENTS, MultisampleDepthResolveFilter, MultisampleStencilResolveFilter,
    PrimitiveType, RenderCommandEncoder, RenderPassDescriptor, ScissorRect, StoreAction,
    TriangleFillMode, Viewport, VisibilityResultMode,
};

use super::bindings::{
    for_each_buffer_binding, for_each_sampler_binding, for_each_sampler_lod_binding,
    for_each_texture_binding, lookup_opt_sampler,
};
use super::{
    ActiveEncoder, ActiveRenderEncoder, ExecutionReport, lookup_buffer, lookup_fence,
    lookup_texture, next_command, opt_buffer, opt_texture, require_len, validate_u32_list,
};
use crate::backend::ProcessState;
use crate::wire::{f32_le, f64_le, i16_le, i64_le, map_enum, u16_le, u32_le, u64_le, u64_to_u32};

#[derive(Clone, Copy)]
enum ShaderStage {
    Vertex,
    Fragment,
}

fn map_load_action(raw: u16) -> Result<LoadAction, String> {
    match raw {
        0 => Ok(LoadAction::DontCare),
        1 => Ok(LoadAction::Load),
        2 => Ok(LoadAction::Clear),
        other => Err(format!("invalid MTLLoadAction {other}")),
    }
}

fn map_store_action(raw: u64) -> Result<StoreAction, String> {
    match raw {
        0 => Ok(StoreAction::DontCare),
        1 => Ok(StoreAction::Store),
        2 => Ok(StoreAction::MultisampleResolve),
        3 => Ok(StoreAction::StoreAndMultisampleResolve),
        4 => Ok(StoreAction::Unknown),
        5 => Ok(StoreAction::CustomSampleDepthStore),
        other => Err(format!("invalid MTLStoreAction {other}")),
    }
}

fn map_depth_resolve_filter(raw: u16) -> Result<MultisampleDepthResolveFilter, String> {
    match raw {
        0 => Ok(MultisampleDepthResolveFilter::Sample0),
        1 => Ok(MultisampleDepthResolveFilter::Min),
        2 => Ok(MultisampleDepthResolveFilter::Max),
        other => Err(format!("invalid MTLMultisampleDepthResolveFilter {other}")),
    }
}

fn map_stencil_resolve_filter(raw: u16) -> Result<MultisampleStencilResolveFilter, String> {
    match raw {
        0 => Ok(MultisampleStencilResolveFilter::Sample0),
        1 => Ok(MultisampleStencilResolveFilter::DepthResolvedSample),
        other => Err(format!(
            "invalid MTLMultisampleStencilResolveFilter {other}"
        )),
    }
}

fn map_visibility_mode(raw: u64) -> Result<VisibilityResultMode, String> {
    match raw {
        0 => Ok(VisibilityResultMode::Disabled),
        1 => Ok(VisibilityResultMode::Boolean),
        2 => Ok(VisibilityResultMode::Counting),
        other => Err(format!("invalid MTLVisibilityResultMode {other}")),
    }
}

fn decode_depth_attachment(
    pay: &[u8],
    proc: &ProcessState,
    desc: &mut RenderPassDescriptor,
    gpu_touched_textures: &mut Vec<u32>,
) -> Result<bool, String> {
    let depth_tex_ref = u32_le(pay, 0x00)?;
    if depth_tex_ref == 0 {
        return Ok(false);
    }
    let tex = lookup_texture(
        proc,
        depth_tex_ref,
        "renderPass.depthAttachment.texture",
        gpu_touched_textures,
    )?;
    let resolve_tex = opt_texture(
        proc,
        u32_le(pay, 0x04)?,
        "renderPass.depthAttachment.resolveTexture",
        gpu_touched_textures,
    )?;
    desc.depth_attachment.texture = Some(tex.clone());
    desc.depth_attachment.resolve_texture = resolve_tex.cloned();
    desc.depth_attachment.level = u32::from(u16_le(pay, 0x08)?);
    desc.depth_attachment.slice = u32::from(u16_le(pay, 0x0a)?);
    desc.depth_attachment.resolve_level = u32::from(u16_le(pay, 0x0e)?);
    desc.depth_attachment.resolve_slice = u32::from(u16_le(pay, 0x10)?);
    desc.depth_attachment.resolve_depth_plane = u32::from(u16_le(pay, 0x12)?);
    desc.depth_attachment.load_action = map_load_action(u16_le(pay, 0x14)?)?;
    desc.depth_attachment.store_action = map_store_action(u64::from(u16_le(pay, 0x16)?))?;
    desc.depth_attachment.clear_depth = f64_le(pay, 0x1c)?;
    desc.depth_attachment.depth_resolve_filter = map_depth_resolve_filter(u16_le(pay, 0x24)?)?;
    Ok(true)
}

fn decode_stencil_attachment(
    pay: &[u8],
    proc: &ProcessState,
    desc: &mut RenderPassDescriptor,
    gpu_touched_textures: &mut Vec<u32>,
) -> Result<bool, String> {
    let stencil_tex_ref = u32_le(pay, 0x28)?;
    if stencil_tex_ref == 0 {
        return Ok(false);
    }
    let tex = lookup_texture(
        proc,
        stencil_tex_ref,
        "renderPass.stencilAttachment.texture",
        gpu_touched_textures,
    )?;
    let resolve_tex = opt_texture(
        proc,
        u32_le(pay, 0x2c)?,
        "renderPass.stencilAttachment.resolveTexture",
        gpu_touched_textures,
    )?;
    desc.stencil_attachment.texture = Some(tex.clone());
    desc.stencil_attachment.resolve_texture = resolve_tex.cloned();
    desc.stencil_attachment.level = u32::from(u16_le(pay, 0x30)?);
    desc.stencil_attachment.slice = u32::from(u16_le(pay, 0x32)?);
    desc.stencil_attachment.resolve_level = u32::from(u16_le(pay, 0x36)?);
    desc.stencil_attachment.resolve_slice = u32::from(u16_le(pay, 0x38)?);
    desc.stencil_attachment.resolve_depth_plane = u32::from(u16_le(pay, 0x3a)?);
    desc.stencil_attachment.load_action = map_load_action(u16_le(pay, 0x3c)?)?;
    desc.stencil_attachment.store_action = map_store_action(u64::from(u16_le(pay, 0x3e)?))?;
    desc.stencil_attachment.clear_stencil = u32_le(pay, 0x44)?;
    desc.stencil_attachment.stencil_resolve_filter =
        map_stencil_resolve_filter(u16_le(pay, 0x48)?)?;
    Ok(true)
}

fn decode_color_attachments(
    pay: &[u8],
    proc: &ProcessState,
    desc: &mut RenderPassDescriptor,
    gpu_touched_textures: &mut Vec<u32>,
    gpu_written_textures: &mut Vec<u32>,
) -> Result<bool, String> {
    let mut any = false;
    for i in 0..MAX_COLOR_ATTACHMENTS {
        let base = 0x4c + i * 60;
        let tex_ref = u32_le(pay, base)?;
        if tex_ref == 0 {
            continue;
        }
        any = true;
        let tex = lookup_texture(
            proc,
            tex_ref,
            "renderPass.colorAttachment.texture",
            gpu_touched_textures,
        )?;
        let resolve_tex_ref = u32_le(pay, base + 0x04)?;
        let resolve_tex = opt_texture(
            proc,
            resolve_tex_ref,
            "renderPass.colorAttachment.resolveTexture",
            gpu_touched_textures,
        )?;
        gpu_written_textures.push(tex_ref);
        if resolve_tex_ref != 0 {
            gpu_written_textures.push(resolve_tex_ref);
        }
        let Some(ca) = desc.color_attachments.get_mut(i) else {
            return Err(format!("color attachment index {i} out of bounds"));
        };
        ca.texture = Some(tex.clone());
        ca.resolve_texture = resolve_tex.cloned();
        ca.level = u32::from(u16_le(pay, base + 0x08)?);
        ca.slice = u32::from(u16_le(pay, base + 0x0a)?);
        ca.depth_plane = u32::from(u16_le(pay, base + 0x0c)?);
        ca.resolve_level = u32::from(u16_le(pay, base + 0x0e)?);
        ca.resolve_slice = u32::from(u16_le(pay, base + 0x10)?);
        ca.resolve_depth_plane = u32::from(u16_le(pay, base + 0x12)?);
        ca.load_action = map_load_action(u16_le(pay, base + 0x14)?)?;
        ca.store_action = map_store_action(u64::from(u16_le(pay, base + 0x16)?))?;
        ca.clear_color = ClearColor::new(
            f64_le(pay, base + 0x1c)?,
            f64_le(pay, base + 0x24)?,
            f64_le(pay, base + 0x2c)?,
            f64_le(pay, base + 0x34)?,
        );
    }
    Ok(any)
}

fn decode_render_pass_descriptor(
    pay: &[u8],
    proc: &ProcessState,
    report: &mut ExecutionReport,
) -> Result<(RenderPassDescriptor, Option<u32>), String> {
    if pay.len() != 584 {
        return Err(format!(
            "render pass cmd 26: expected 584 payload bytes, got {}",
            pay.len()
        ));
    }
    let mut desc = RenderPassDescriptor::default();
    let has_d = decode_depth_attachment(pay, proc, &mut desc, &mut report.gpu_touched_textures)?;
    let has_s = decode_stencil_attachment(pay, proc, &mut desc, &mut report.gpu_touched_textures)?;
    let has_c = decode_color_attachments(
        pay,
        proc,
        &mut desc,
        &mut report.gpu_touched_textures,
        &mut report.gpu_written_textures,
    )?;
    let raw_vis_ref = u32_le(pay, 0x22c)?;
    let vis_buf_ref = if raw_vis_ref != 0 {
        let buf = lookup_buffer(
            proc,
            raw_vis_ref,
            "renderPass.visibilityResultBuffer",
            &mut report.gpu_touched_buffers,
        )?;
        desc.visibility_result_buffer = Some(buf.clone());
        Some(raw_vis_ref)
    } else {
        None
    };
    desc.render_target_array_length = u64_to_u32(u64_le(pay, 0x230)?, "renderTargetArrayLength")?;
    desc.render_target_width = u64_to_u32(u64_le(pay, 0x238)?, "renderTargetWidth")?;
    desc.render_target_height = u64_to_u32(u64_le(pay, 0x240)?, "renderTargetHeight")?;
    if !(has_d || has_s || has_c) && desc.render_target_width > 0 && desc.render_target_height > 0 {
        desc.default_raster_sample_count = 1;
    }
    Ok((desc, vis_buf_ref))
}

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
            Some(ActiveEncoder::Render(state)) => state,
            Some(_) => {
                return Err(format!(
                    "render seg {seg_idx}: render continuation conflicts with active encoder"
                ));
            }
            None => {
                return Err(format!(
                    "render seg {seg_idx}: render continuation with no active render encoder"
                ));
            }
        }
    } else {
        if active.is_some() {
            return Err(format!(
                "render seg {seg_idx}: previous encoder still open before new render"
            ));
        }
        let Some((cmd_id, pay)) =
            next_command(block, &mut boff, || format!("render seg {seg_idx}"))?
        else {
            return Err(format!(
                "render seg {seg_idx}: non-continuation render block missing cmd 26 header"
            ));
        };
        if cmd_id != 26 {
            return Err(format!(
                "render seg {seg_idx}: must start with cmd 26, got {cmd_id}"
            ));
        }
        let (rp_desc, vis_buf_ref) = decode_render_pass_descriptor(pay, proc, report)?;
        report.passes += 1;
        let enc = cb
            .render_command_encoder(&rp_desc)
            .map_err(|e| format!("render seg {seg_idx}: render_command_encoder failed: {e}"))?;
        Box::new(ActiveRenderEncoder {
            enc,
            vis_buf_ref,
            vis_enabled: false,
            vis_written: false,
            pipeline_ref: None,
            bound_buffers: [[0; 31]; 2],
            bound_textures: [[0; 128]; 2],
        })
    };

    while let Some((cmd_id, pay)) =
        next_command(block, &mut boff, || format!("render seg {seg_idx}"))?
    {
        execute_command(&mut state, proc, cmd_id, pay, report)?;
    }

    if keep_open {
        *active = Some(ActiveEncoder::Render(state));
    } else {
        state.enc.end_encoding();
    }
    Ok(())
}

fn read_viewport(pay: &[u8], off: usize) -> Result<Viewport, String> {
    Ok(Viewport {
        origin_x: f64_le(pay, off)?,
        origin_y: f64_le(pay, off + 8)?,
        width: f64_le(pay, off + 16)?,
        height: f64_le(pay, off + 24)?,
        znear: f64_le(pay, off + 32)?,
        zfar: f64_le(pay, off + 40)?,
    })
}

fn read_scissor_rect(pay: &[u8], off: usize) -> Result<ScissorRect, String> {
    Ok(ScissorRect {
        x: u64_le(pay, off)?,
        y: u64_le(pay, off + 8)?,
        width: u64_le(pay, off + 16)?,
        height: u64_le(pay, off + 24)?,
    })
}

fn bind_buffers(
    active: &mut ActiveRenderEncoder,
    proc: &ProcessState,
    stage: ShaderStage,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    for_each_buffer_binding(cmd_id, pay, |slot, buf_ref, offset| {
        let buf = opt_buffer(proc, buf_ref, "setBuffers", &mut report.gpu_touched_buffers)?;
        match stage {
            ShaderStage::Vertex => active.enc.set_vertex_buffer(buf, offset, slot),
            ShaderStage::Fragment => active.enc.set_fragment_buffer(buf, offset, slot),
        }
        .map_err(|e| format!("cmd {cmd_id} slot {slot}: {e}"))?;
        remember_binding(&mut active.bound_buffers, stage, slot, buf_ref);
        Ok(())
    })
}

fn bind_samplers(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    stage: ShaderStage,
    cmd_id: u32,
    pay: &[u8],
) -> Result<(), String> {
    for_each_sampler_binding(cmd_id, pay, |slot, samp_ref| {
        let samp = lookup_opt_sampler(proc, samp_ref, cmd_id)?;
        match stage {
            ShaderStage::Vertex => enc.set_vertex_sampler_state(samp, slot),
            ShaderStage::Fragment => enc.set_fragment_sampler_state(samp, slot),
        }
        .map_err(|e| format!("cmd {cmd_id} slot {slot}: {e}"))
    })
}

fn bind_samplers_lod(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    stage: ShaderStage,
    cmd_id: u32,
    pay: &[u8],
) -> Result<(), String> {
    for_each_sampler_lod_binding(cmd_id, pay, |slot, samp_ref, min_lod, max_lod| {
        let samp = lookup_opt_sampler(proc, samp_ref, cmd_id)?;
        match stage {
            ShaderStage::Vertex => {
                enc.set_vertex_sampler_state_with_lod_clamps(samp, min_lod, max_lod, slot)
            }
            ShaderStage::Fragment => {
                enc.set_fragment_sampler_state_with_lod_clamps(samp, min_lod, max_lod, slot)
            }
        }
        .map_err(|e| format!("cmd {cmd_id} slot {slot}: {e}"))
    })
}

fn bind_single_sampler_lod(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    stage: ShaderStage,
    cmd_id: u32,
    pay: &[u8],
) -> Result<(), String> {
    require_len(pay, 20, cmd_id)?;
    let samp = lookup_opt_sampler(proc, u32_le(pay, 0)?, cmd_id)?;
    let min_lod = f32_le(pay, 4)?;
    let max_lod = f32_le(pay, 8)?;
    let index = u32_le(pay, 16)?;
    match stage {
        ShaderStage::Vertex => {
            enc.set_vertex_sampler_state_with_lod_clamps(samp, min_lod, max_lod, index)
        }
        ShaderStage::Fragment => {
            enc.set_fragment_sampler_state_with_lod_clamps(samp, min_lod, max_lod, index)
        }
    }
    .map_err(|e| format!("cmd {cmd_id} slot {index}: {e}"))
}

fn bind_textures(
    active: &mut ActiveRenderEncoder,
    proc: &ProcessState,
    stage: ShaderStage,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    for_each_texture_binding(cmd_id, pay, |slot, tex_ref| {
        let tex = opt_texture(
            proc,
            tex_ref,
            "setTextures",
            &mut report.gpu_touched_textures,
        )?;
        match stage {
            ShaderStage::Vertex => active.enc.set_vertex_texture(tex, slot),
            ShaderStage::Fragment => active.enc.set_fragment_texture(tex, slot),
        }
        .map_err(|e| format!("cmd {cmd_id} slot {slot}: {e}"))?;
        remember_binding(&mut active.bound_textures, stage, slot, tex_ref);
        Ok(())
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "indexed draw forwards decoded Metal parameters directly to encoder"
)]
fn exec_draw_indexed(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    raw_prim: u32,
    raw_itype: u32,
    ibuf_ref: u32,
    icnt: u32,
    ioff: u64,
    inst: u32,
    base_vtx: i32,
    base_inst: u32,
    report: &mut ExecutionReport,
) -> Result<(), String> {
    let prim: PrimitiveType = map_enum(raw_prim, "MTLPrimitiveType")?;
    let index_type: IndexType = map_enum(raw_itype, "MTLIndexType")?;
    let ibuf = lookup_buffer(
        proc,
        ibuf_ref,
        "drawIndexed.indexBuffer",
        &mut report.gpu_touched_buffers,
    )?;
    report.draws += 1;
    enc.draw_indexed_primitives(
        prim,
        icnt,
        IndexBuffer {
            buffer: ibuf,
            offset: ioff,
            index_type,
        },
        inst,
        base_vtx,
        base_inst,
    )
    .map_err(|e| format!("cmd {cmd_id} draw_indexed_primitives failed: {e}"))
}

fn remember_binding<const SLOTS: usize>(
    bound: &mut [[u32; SLOTS]; 2],
    stage: ShaderStage,
    slot: u32,
    resource_ref: u32,
) {
    let [vertex, fragment] = bound;
    let slots = match stage {
        ShaderStage::Vertex => vertex,
        ShaderStage::Fragment => fragment,
    };
    if let Some(entry) = slots.get_mut(slot as usize) {
        *entry = resource_ref;
    }
}

/// Adds the references bound to the `written` slots of each stage, each once, to `refs`.
fn push_written<const SLOTS: usize>(
    written: &[Vec<u32>; 2],
    bound: &[[u32; SLOTS]; 2],
    refs: &mut Vec<u32>,
) {
    for (slots, bound) in written.iter().zip(bound) {
        for slot in slots {
            if let Some(&resource_ref) = bound.get(*slot as usize)
                && resource_ref != 0
                && refs.last() != Some(&resource_ref)
            {
                refs.push(resource_ref);
            }
        }
    }
}

/// The app reads what a vertex or fragment function wrote, as it does with a kernel's results.
fn mark_shader_writes(
    state: &ActiveRenderEncoder,
    proc: &ProcessState,
    report: &mut ExecutionReport,
) {
    let Some(pipeline) = state
        .pipeline_ref
        .and_then(|pipe_ref| proc.render_pipelines.get(&pipe_ref))
    else {
        return;
    };
    let writes = pipeline.async_pipe.shader_writes();
    push_written(
        &writes.buffers,
        &state.bound_buffers,
        &mut report.gpu_written_buffers,
    );
    push_written(
        &writes.textures,
        &state.bound_textures,
        &mut report.gpu_written_textures,
    );
}

fn mark_visibility_written(state: &mut ActiveRenderEncoder, report: &mut ExecutionReport) {
    if state.vis_enabled && !state.vis_written {
        state.vis_written = true;
        if let Some(vis_ref) = state.vis_buf_ref {
            report.gpu_written_buffers.push(vis_ref);
        }
    }
}

fn execute_draw_cmd(
    state: &mut ActiveRenderEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        0..=2 => exec_draw_prim_basic(&mut state.enc, cmd_id, pay, report)?,
        3..=5 => exec_draw_prim_instanced(&mut state.enc, cmd_id, pay, report)?,
        6..=11 | 16 | 17 | 28 | 29 => {
            execute_indexed_or_indirect_draw(&mut state.enc, proc, cmd_id, pay, report)?;
        }
        other => return Err(format!("unexpected render draw cmd {other}")),
    }
    mark_visibility_written(state, report);
    mark_shader_writes(state, proc, report);
    Ok(())
}

fn exec_draw_prim_basic(
    enc: &mut RenderCommandEncoder,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        0 => {
            require_len(pay, 20, cmd_id)?;
            let prim: PrimitiveType = map_enum(u32_le(pay, 0)?, "MTLPrimitiveType")?;
            let vs = u64_to_u32(u64_le(pay, 4)?, "draw0.vertexStart")?;
            let vc = u64_to_u32(u64_le(pay, 12)?, "draw0.vertexCount")?;
            report.draws += 1;
            enc.draw_primitives(prim, vs, vc, 1, 0)
                .map_err(|e| format!("cmd 0 draw_primitives failed: {e}"))
        }
        1 => {
            require_len(pay, 8, cmd_id)?;
            let prim: PrimitiveType = map_enum(u32_le(pay, 0)?, "MTLPrimitiveType")?;
            report.draws += 1;
            enc.draw_primitives(
                prim,
                u32::from(u16_le(pay, 4)?),
                u32::from(u16_le(pay, 6)?),
                1,
                0,
            )
            .map_err(|e| format!("cmd 1 draw_primitives failed: {e}"))
        }
        2 => {
            require_len(pay, 28, cmd_id)?;
            let prim: PrimitiveType = map_enum(u32::from(u16_le(pay, 24)?), "MTLPrimitiveType")?;
            report.draws += 1;
            enc.draw_primitives(
                prim,
                u64_to_u32(u64_le(pay, 0)?, "draw2.vertexStart")?,
                u64_to_u32(u64_le(pay, 8)?, "draw2.vertexCount")?,
                u64_to_u32(u64_le(pay, 16)?, "draw2.instanceCount")?,
                0,
            )
            .map_err(|e| format!("cmd 2 draw_primitives failed: {e}"))
        }
        other => Err(format!("unexpected basic primitive draw cmd {other}")),
    }
}

fn exec_draw_prim_instanced(
    enc: &mut RenderCommandEncoder,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        3 => {
            require_len(pay, 8, cmd_id)?;
            let prim: PrimitiveType = map_enum(u32::from(u16_le(pay, 6)?), "MTLPrimitiveType")?;
            report.draws += 1;
            enc.draw_primitives(
                prim,
                u32::from(u16_le(pay, 0)?),
                u32::from(u16_le(pay, 2)?),
                u32::from(u16_le(pay, 4)?),
                0,
            )
            .map_err(|e| format!("cmd 3 draw_primitives failed: {e}"))
        }
        4 => {
            require_len(pay, 36, cmd_id)?;
            let prim: PrimitiveType = map_enum(u32::from(u16_le(pay, 32)?), "MTLPrimitiveType")?;
            report.draws += 1;
            enc.draw_primitives(
                prim,
                u64_to_u32(u64_le(pay, 0)?, "draw4.vertexStart")?,
                u64_to_u32(u64_le(pay, 8)?, "draw4.vertexCount")?,
                u64_to_u32(u64_le(pay, 16)?, "draw4.instanceCount")?,
                u64_to_u32(u64_le(pay, 24)?, "draw4.baseInstance")?,
            )
            .map_err(|e| format!("cmd 4 draw_primitives failed: {e}"))
        }
        5 => {
            require_len(pay, 12, cmd_id)?;
            let prim: PrimitiveType = map_enum(u32::from(u16_le(pay, 8)?), "MTLPrimitiveType")?;
            report.draws += 1;
            enc.draw_primitives(
                prim,
                u32::from(u16_le(pay, 0)?),
                u32::from(u16_le(pay, 2)?),
                u32::from(u16_le(pay, 4)?),
                u32::from(u16_le(pay, 6)?),
            )
            .map_err(|e| format!("cmd 5 draw_primitives failed: {e}"))
        }
        other => Err(format!("unexpected instanced primitive draw cmd {other}")),
    }
}

fn execute_indexed_or_indirect_draw(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        6 | 7 => exec_draw_indexed_basic(enc, proc, cmd_id, pay, report),
        8 | 9 => exec_draw_indexed_instanced(enc, proc, cmd_id, pay, report),
        10 | 11 | 28 | 29 => exec_draw_indexed_base_vertex(enc, proc, cmd_id, pay, report),
        16 | 17 => exec_draw_indirect(enc, proc, cmd_id, pay, report),
        other => Err(format!("unexpected indirect/indexed draw cmd {other}")),
    }
}

fn exec_draw_indexed_basic(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        6 => {
            require_len(pay, 24, cmd_id)?;
            exec_draw_indexed(
                enc,
                proc,
                cmd_id,
                u32::from(u16_le(pay, 0)?),
                u32::from(u16_le(pay, 2)?),
                u32_le(pay, 4)?,
                u64_to_u32(u64_le(pay, 8)?, "draw6.indexCount")?,
                u64_le(pay, 16)?,
                1,
                0,
                0,
                report,
            )
        }
        7 => {
            require_len(pay, 12, cmd_id)?;
            exec_draw_indexed(
                enc,
                proc,
                cmd_id,
                u32::from(u16_le(pay, 0)?),
                u32::from(u16_le(pay, 2)?),
                u32_le(pay, 4)?,
                u32::from(u16_le(pay, 8)?),
                u64::from(u16_le(pay, 10)?),
                1,
                0,
                0,
                report,
            )
        }
        other => Err(format!("unexpected indexed basic draw cmd {other}")),
    }
}

fn exec_draw_indexed_instanced(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        8 => {
            require_len(pay, 32, cmd_id)?;
            exec_draw_indexed(
                enc,
                proc,
                cmd_id,
                u32::from(u16_le(pay, 0)?),
                u32::from(u16_le(pay, 2)?),
                u32_le(pay, 4)?,
                u64_to_u32(u64_le(pay, 8)?, "draw8.indexCount")?,
                u64_le(pay, 16)?,
                u64_to_u32(u64_le(pay, 24)?, "draw8.instanceCount")?,
                0,
                0,
                report,
            )
        }
        9 => {
            require_len(pay, 16, cmd_id)?;
            exec_draw_indexed(
                enc,
                proc,
                cmd_id,
                u32::from(u16_le(pay, 0)?),
                u32::from(u16_le(pay, 2)?),
                u32_le(pay, 4)?,
                u32::from(u16_le(pay, 8)?),
                u64::from(u16_le(pay, 10)?),
                u32::from(u16_le(pay, 12)?),
                0,
                0,
                report,
            )
        }
        other => Err(format!("unexpected indexed instanced draw cmd {other}")),
    }
}

fn exec_draw_indexed_base_vertex(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        10 | 28 => {
            require_len(pay, 48, cmd_id)?;
            let base_vtx = i32::try_from(i64_le(pay, 32)?)
                .map_err(|_| format!("cmd {cmd_id}: baseVertex exceeds i32 range"))?;
            exec_draw_indexed(
                enc,
                proc,
                cmd_id,
                u32::from(u16_le(pay, 0)?),
                u32::from(u16_le(pay, 2)?),
                u32_le(pay, 4)?,
                u64_to_u32(u64_le(pay, 16)?, "draw10.indexCount")?,
                u64_le(pay, 8)?,
                u64_to_u32(u64_le(pay, 24)?, "draw10.instanceCount")?,
                base_vtx,
                u64_to_u32(u64_le(pay, 40)?, "draw10.baseInstance")?,
                report,
            )
        }
        11 | 29 => {
            require_len(pay, 20, cmd_id)?;
            exec_draw_indexed(
                enc,
                proc,
                cmd_id,
                u32::from(u16_le(pay, 0)?),
                u32::from(u16_le(pay, 2)?),
                u32_le(pay, 4)?,
                u32::from(u16_le(pay, 10)?),
                u64::from(u16_le(pay, 8)?),
                u32::from(u16_le(pay, 12)?),
                i32::from(i16_le(pay, 14)?),
                u32::from(u16_le(pay, 16)?),
                report,
            )
        }
        other => Err(format!("unexpected baseVertex indexed draw cmd {other}")),
    }
}

fn exec_draw_indirect(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        16 => {
            require_len(pay, 16, cmd_id)?;
            let ind_buf = lookup_buffer(
                proc,
                u32_le(pay, 8)?,
                "draw16.indirectBuffer",
                &mut report.gpu_touched_buffers,
            )?;
            let prim: PrimitiveType = map_enum(u32::from(u16_le(pay, 12)?), "MTLPrimitiveType")?;
            report.draws += 1;
            enc.draw_primitives_indirect(prim, ind_buf, u64_le(pay, 0)?)
                .map_err(|e| format!("cmd 16 draw_primitives_indirect failed: {e}"))
        }
        17 => {
            require_len(pay, 28, cmd_id)?;
            let prim: PrimitiveType = map_enum(u32::from(u16_le(pay, 0)?), "MTLPrimitiveType")?;
            let index_type: IndexType = map_enum(u32::from(u16_le(pay, 2)?), "MTLIndexType")?;
            let ibuf = lookup_buffer(
                proc,
                u32_le(pay, 4)?,
                "draw17.indexBuffer",
                &mut report.gpu_touched_buffers,
            )?;
            let ind_buf = lookup_buffer(
                proc,
                u32_le(pay, 8)?,
                "draw17.indirectBuffer",
                &mut report.gpu_touched_buffers,
            )?;
            report.draws += 1;
            enc.draw_indexed_primitives_indirect(
                prim,
                IndexBuffer {
                    buffer: ibuf,
                    offset: u64_le(pay, 12)?,
                    index_type,
                },
                ind_buf,
                u64_le(pay, 20)?,
            )
            .map_err(|e| format!("cmd 17 draw_indexed_primitives_indirect failed: {e}"))
        }
        other => Err(format!("unexpected indirect draw cmd {other}")),
    }
}

fn execute_command(
    state: &mut ActiveRenderEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        0..=11 | 16 | 17 | 28 | 29 => execute_draw_cmd(state, proc, cmd_id, pay, report),
        22 | 148 | 149 => Ok(()),
        23 => require_len(pay, 4, cmd_id),
        24 | 25 => exec_render_fence(&mut state.enc, proc, cmd_id, pay),
        // `useHeaps:count:stages:`: a count, two bytes of stages, then the heaps.
        27 => validate_u32_list(cmd_id, pay, 6, "heap list").map(|_| ()),
        101..=109 | 115..=124 | 130..=138 => exec_render_state(state, proc, cmd_id, pay, report),
        110..=114 | 125..=129 | 141 | 142 => exec_render_bindings(state, proc, cmd_id, pay, report),
        other => Err(format!("unsupported render command {other}")),
    }
}

fn exec_render_fence(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
) -> Result<(), String> {
    require_len(pay, 8, cmd_id)?;
    let fence = lookup_fence(proc, u32_le(pay, 0)?, "render.fence")?;
    if cmd_id == 24 {
        enc.update_fence(fence)
            .map_err(|e| format!("cmd 24 update_fence failed: {e}"))
    } else {
        enc.wait_for_fence(fence)
            .map_err(|e| format!("cmd 25 wait_for_fence failed: {e}"))
    }
}

fn exec_render_bindings(
    state: &mut ActiveRenderEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        110 => bind_buffers(state, proc, ShaderStage::Fragment, cmd_id, pay, report),
        111 => {
            require_len(pay, 12, cmd_id)?;
            state
                .enc
                .set_fragment_buffer_offset(u64_le(pay, 4)?, u32_le(pay, 0)?)
                .map_err(|e| format!("cmd 111 set_fragment_buffer_offset failed: {e}"))
        }
        112 => bind_samplers(&mut state.enc, proc, ShaderStage::Fragment, cmd_id, pay),
        113 => bind_samplers_lod(&mut state.enc, proc, ShaderStage::Fragment, cmd_id, pay),
        114 => bind_textures(state, proc, ShaderStage::Fragment, cmd_id, pay, report),
        125 => bind_buffers(state, proc, ShaderStage::Vertex, cmd_id, pay, report),
        126 => {
            require_len(pay, 12, cmd_id)?;
            state
                .enc
                .set_vertex_buffer_offset(u64_le(pay, 4)?, u32_le(pay, 0)?)
                .map_err(|e| format!("cmd 126 set_vertex_buffer_offset failed: {e}"))
        }
        127 => bind_samplers(&mut state.enc, proc, ShaderStage::Vertex, cmd_id, pay),
        128 => bind_samplers_lod(&mut state.enc, proc, ShaderStage::Vertex, cmd_id, pay),
        129 => bind_textures(state, proc, ShaderStage::Vertex, cmd_id, pay, report),
        141 => bind_single_sampler_lod(&mut state.enc, proc, ShaderStage::Vertex, cmd_id, pay),
        142 => bind_single_sampler_lod(&mut state.enc, proc, ShaderStage::Fragment, cmd_id, pay),
        other => Err(format!("unexpected render binding cmd {other}")),
    }
}

fn exec_render_state(
    state: &mut ActiveRenderEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        101..=106 => exec_render_state_low(&mut state.enc, proc, cmd_id, pay),
        107..=116 => exec_render_state_mid(state, proc, cmd_id, pay),
        117..=124 => exec_render_state_ext_geom(&mut state.enc, proc, cmd_id, pay, report),
        _ => exec_render_state_ext_view(state, proc, cmd_id, pay, report),
    }
}

fn exec_render_state_low(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
) -> Result<(), String> {
    match cmd_id {
        101 => {
            require_len(pay, 16, cmd_id)?;
            enc.set_blend_color(
                f32_le(pay, 0)?,
                f32_le(pay, 4)?,
                f32_le(pay, 8)?,
                f32_le(pay, 12)?,
            );
            Ok(())
        }
        102 => {
            require_len(pay, 8, cmd_id)?;
            let action = map_store_action(u64::from(u32_le(pay, 0)?))?;
            enc.set_color_store_action(action, u32_le(pay, 4)? as usize)
                .map_err(|e| format!("cmd 102 set_color_store_action failed: {e}"))
        }
        103 => require_len(pay, 12, cmd_id),
        104 => {
            require_len(pay, 4, cmd_id)?;
            let ds_ref = u32_le(pay, 0)?;
            let ds = if ds_ref == 0 {
                None
            } else {
                Some(
                    proc.depth_stencils
                        .get(&ds_ref)
                        .ok_or_else(|| format!("cmd 104: unknown depthStencil ref {ds_ref}"))?,
                )
            };
            enc.set_depth_stencil_state(ds)
                .map_err(|e| format!("cmd 104 set_depth_stencil_state failed: {e}"))
        }
        105 | 106 => {
            require_len(pay, 8, cmd_id)?;
            enc.set_depth_store_action(map_store_action(u64_le(pay, 0)?)?)
                .map_err(|e| format!("cmd {cmd_id} set_depth_store_action failed: {e}"))
        }
        other => Err(format!("unsupported render state command {other}")),
    }
}

fn exec_render_state_mid(
    state: &mut ActiveRenderEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
) -> Result<(), String> {
    let enc = &mut state.enc;
    match cmd_id {
        107 => {
            require_len(pay, 8, cmd_id)?;
            enc.set_cull_mode(map_enum(
                u64_to_u32(u64_le(pay, 0)?, "cullMode")?,
                "MTLCullMode",
            )?);
            Ok(())
        }
        108 => {
            require_len(pay, 12, cmd_id)?;
            enc.set_depth_bias(f32_le(pay, 0)?, f32_le(pay, 4)?, f32_le(pay, 8)?);
            Ok(())
        }
        109 => {
            require_len(pay, 8, cmd_id)?;
            let mode: DepthClipMode = map_enum(
                u64_to_u32(u64_le(pay, 0)?, "depthClipMode")?,
                "MTLDepthClipMode",
            )?;
            enc.set_depth_clip_mode(mode)
                .map_err(|e| format!("cmd 109 set_depth_clip_mode failed: {e}"))
        }
        115 => {
            require_len(pay, 8, cmd_id)?;
            enc.set_front_facing_winding(map_enum(
                u64_to_u32(u64_le(pay, 0)?, "frontFacingWinding")?,
                "MTLWinding",
            )?);
            Ok(())
        }
        116 => {
            require_len(pay, 4, cmd_id)?;
            let pipe_ref = u32_le(pay, 0)?;
            let rp = proc
                .render_pipelines
                .get(&pipe_ref)
                .ok_or_else(|| format!("cmd 116: unknown renderPipeline ref {pipe_ref}"))?;
            let pipeline = rp.async_pipe.wait_state()?;
            enc.set_render_pipeline_state(&pipeline)
                .map_err(|e| format!("cmd 116 set_render_pipeline_state failed: {e}"))?;
            state.pipeline_ref = Some(pipe_ref);
            Ok(())
        }
        other => Err(format!("unsupported render state command {other}")),
    }
}

fn exec_render_state_ext_geom(
    enc: &mut RenderCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        117 => {
            require_len(pay, 32, cmd_id)?;
            enc.set_scissor_rect(read_scissor_rect(pay, 0)?);
            Ok(())
        }
        118 => {
            require_len(pay, 8, cmd_id)?;
            let count = usize::try_from(u64_le(pay, 0)?).map_err(|_| "cmd 118: count overflow")?;
            let need = count
                .checked_mul(32)
                .and_then(|n| n.checked_add(8))
                .ok_or("cmd 118: overflow")?;
            require_len(pay, need, cmd_id)?;
            let mut rects = Vec::with_capacity(count);
            for i in 0..count {
                rects.push(read_scissor_rect(pay, 8 + i * 32)?);
            }
            enc.set_scissor_rects(&rects)
                .map_err(|e| format!("cmd 118 set_scissor_rects failed: {e}"))
        }
        119 => {
            require_len(pay, 8, cmd_id)?;
            enc.set_stencil_front_back_reference_value(u32_le(pay, 0)?, u32_le(pay, 4)?);
            Ok(())
        }
        120 => {
            require_len(pay, 8, cmd_id)?;
            enc.set_stencil_store_action(map_store_action(u64_le(pay, 0)?)?)
                .map_err(|e| format!("cmd 120 set_stencil_store_action failed: {e}"))
        }
        121 => require_len(pay, 8, cmd_id),
        122 => {
            require_len(pay, 20, cmd_id)?;
            let buf = opt_buffer(
                proc,
                u32_le(pay, 0)?,
                "cmd 122.tessellationFactorBuffer",
                &mut report.gpu_touched_buffers,
            )?;
            enc.set_tessellation_factor_buffer(buf, u64_le(pay, 4)?, u64_le(pay, 12)?)
                .map_err(|e| format!("cmd 122 set_tessellation_factor_buffer failed: {e}"))
        }
        // Only a pipeline with the scale enabled reads it, and the library makes none of those.
        123 => require_len(pay, 4, cmd_id),
        124 => {
            require_len(pay, 8, cmd_id)?;
            let mode: TriangleFillMode = map_enum(
                u64_to_u32(u64_le(pay, 0)?, "triangleFillMode")?,
                "MTLTriangleFillMode",
            )?;
            enc.set_triangle_fill_mode(mode)
                .map_err(|e| format!("cmd 124 set_triangle_fill_mode failed: {e}"))
        }
        other => Err(format!("unsupported render state command {other}")),
    }
}

fn mark_render_used_buffers(
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    let count = validate_u32_list(cmd_id, pay, 8, "resource list")?;
    for i in 0..count {
        let res_ref = u32_le(pay, 8 + i * 4)?;
        if res_ref == 0 {
            continue;
        }
        if proc.buffers.contains_key(&res_ref) {
            report.gpu_touched_buffers.push(res_ref);
        } else if proc.textures.contains_key(&res_ref) {
            report.gpu_touched_textures.push(res_ref);
        }
    }
    Ok(())
}

fn exec_render_state_ext_view(
    state: &mut ActiveRenderEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    match cmd_id {
        130 => {
            require_len(pay, 48, cmd_id)?;
            state
                .enc
                .set_viewport(read_viewport(pay, 0)?)
                .map_err(|e| format!("cmd 130 set_viewport failed: {e}"))
        }
        131 => {
            require_len(pay, 4, cmd_id)?;
            let count = u32_le(pay, 0)? as usize;
            let need = count
                .checked_mul(48)
                .and_then(|n| n.checked_add(4))
                .ok_or("cmd 131: overflow")?;
            require_len(pay, need, cmd_id)?;
            let mut viewports = Vec::with_capacity(count);
            for i in 0..count {
                viewports.push(read_viewport(pay, 4 + i * 48)?);
            }
            state
                .enc
                .set_viewports(&viewports)
                .map_err(|e| format!("cmd 131 set_viewports failed: {e}"))
        }
        132 => {
            require_len(pay, 16, cmd_id)?;
            let mode = map_visibility_mode(u64_le(pay, 8)?)?;
            let offset = u64_le(pay, 0)?;
            state
                .enc
                .set_visibility_result_mode(mode, offset)
                .map_err(|e| format!("cmd 132 set_visibility_result_mode failed: {e}"))?;
            state.vis_enabled = !matches!(mode, VisibilityResultMode::Disabled);
            Ok(())
        }
        133 => state
            .enc
            .memory_barrier()
            .map_err(|e| format!("cmd 133 memory_barrier failed: {e}")),
        134 => validate_u32_list(cmd_id, pay, 4, "heap list").map(|_| ()),
        135 | 137 => mark_render_used_buffers(proc, cmd_id, pay, report),
        136 => {
            require_len(pay, 4, cmd_id)?;
            state.enc.set_line_width(f32_le(pay, 0)?);
            Ok(())
        }
        138 => {
            require_len(pay, 4, cmd_id)?;
            state.enc.set_alpha_test_reference_value(f32_le(pay, 0)?);
            Ok(())
        }
        other => Err(format!("unsupported render state command {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_report_what_their_shaders_write() {
        let mut bound = [[0u32; 31]; 2];
        remember_binding(&mut bound, ShaderStage::Vertex, 30, 7);
        remember_binding(&mut bound, ShaderStage::Fragment, 30, 8);
        remember_binding(&mut bound, ShaderStage::Fragment, 1, 9);
        remember_binding(&mut bound, ShaderStage::Fragment, 31, 10); // no such slot

        let mut refs = Vec::new();
        push_written(&[Vec::new(), Vec::new()], &bound, &mut refs);
        assert!(
            refs.is_empty(),
            "a pipeline that writes nothing reports nothing"
        );
        // Slot 2 has nothing bound.
        push_written(&[vec![30], vec![1, 2]], &bound, &mut refs);
        assert_eq!(refs, vec![7, 9]);

        remember_binding(&mut bound, ShaderStage::Vertex, 30, 0);
        push_written(&[vec![30], vec![1]], &bound, &mut refs);
        assert_eq!(
            refs,
            vec![7, 9],
            "an unbound slot and a repeated draw add nothing"
        );
    }
}
