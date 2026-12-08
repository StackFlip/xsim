//! Unpacks `MTLSerializer` command-buffer segments into `metal2vulkan-runtime` encoders.

mod bindings;
mod blit;
mod compute;
mod render;

use metal2vulkan_runtime::{
    BlitCommandEncoder, CommandBuffer, ComputeCommandEncoder, RenderCommandEncoder,
};

use crate::backend::ProcessState;
use crate::wire::{slice_checked, u32_le};

/// Counts and GPU-written resources accumulated across one submitted command buffer.
#[derive(Debug, Default)]
pub(crate) struct ExecutionReport {
    pub passes: usize,
    pub draws: usize,
    pub blits: usize,
    pub dispatches: usize,
    pub gpu_written_buffers: Vec<u32>,
    pub gpu_written_textures: Vec<u32>,
}

pub(crate) struct ActiveComputeEncoder {
    pub enc: ComputeCommandEncoder,
    pub pipeline_ref: Option<u32>,
    pub bound_buffers: [Option<u32>; 31],
    pub bound_textures: [Option<u32>; 128],
}

pub(crate) enum ActiveEncoder {
    Render(Box<RenderCommandEncoder>),
    Compute(Box<ActiveComputeEncoder>),
    Blit(Box<BlitCommandEncoder>),
}

/// Unpack and record `segment_count` serialized segments into `cb`.
///
/// # Errors
/// Returns an explanatory error on truncated segments, unknown resource refs, or encoder failures.
pub(crate) fn execute_segments(
    cb: &CommandBuffer,
    proc: &ProcessState,
    segment_count: usize,
    payload: &[u8],
) -> Result<ExecutionReport, String> {
    let min_bytes = segment_count
        .checked_mul(4)
        .ok_or_else(|| "submit_command_buffer: segment_count overflows".to_owned())?;
    if min_bytes > payload.len() {
        return Err(format!(
            "submit_command_buffer: payload len {} too small for {segment_count} segment headers",
            payload.len()
        ));
    }

    let mut report = ExecutionReport::default();
    let mut active: Option<ActiveEncoder> = None;
    let mut pay_off = 0usize;

    for seg_idx in 0..segment_count {
        let seg_len = u32_le(payload, pay_off)? as usize;
        pay_off += 4;
        let seg_end = pay_off
            .checked_add(seg_len)
            .ok_or_else(|| format!("submit_command_buffer: segment {seg_idx} length overflow"))?;
        let seg = slice_checked(
            payload,
            pay_off,
            seg_end,
            &format!("submit_command_buffer seg {seg_idx}"),
        )?;
        pay_off = seg_end;
        execute_segment_blocks(cb, proc, seg_idx, seg, &mut active, &mut report)?;
    }

    if pay_off != payload.len() {
        return Err(format!(
            "submit_command_buffer: {} trailing bytes after {segment_count} segments",
            payload.len() - pay_off
        ));
    }

    close_active_encoder(&mut active);
    Ok(report)
}

fn close_active_encoder(active: &mut Option<ActiveEncoder>) {
    match active.take() {
        Some(ActiveEncoder::Render(enc)) => enc.end_encoding(),
        Some(ActiveEncoder::Compute(state)) => state.enc.end_encoding(),
        Some(ActiveEncoder::Blit(enc)) => enc.end_encoding(),
        None => {}
    }
}

fn execute_segment_blocks(
    cb: &CommandBuffer,
    proc: &ProcessState,
    seg_idx: usize,
    seg: &[u8],
    active: &mut Option<ActiveEncoder>,
    report: &mut ExecutionReport,
) -> Result<(), String> {
    if seg.len() < 8 {
        return Err(format!(
            "segment {seg_idx}: len {} shorter than 8-byte segment header",
            seg.len()
        ));
    }
    // Truncate unconditionally at `header.h0` (`used_bytes`) to ignore reused-slab tail garbage.
    let used_bytes = u32_le(seg, 0)? as usize;
    let encoder_type = *seg
        .get(4)
        .ok_or_else(|| "missing encoder_type".to_owned())?;
    let is_continuation = *seg
        .get(5)
        .ok_or_else(|| "missing is_continuation".to_owned())?
        != 0;
    let keep_open = *seg.get(6).ok_or_else(|| "missing keep_open".to_owned())? != 0;
    if used_bytes < 8 || used_bytes > seg.len() {
        return Err(format!(
            "segment {seg_idx}: invalid used_bytes {used_bytes} for segment len {}",
            seg.len()
        ));
    }
    let block = slice_checked(seg, 8, used_bytes, &format!("segment {seg_idx} block"))?;

    match encoder_type {
        0 => render::execute_block(
            cb,
            proc,
            seg_idx,
            block,
            is_continuation,
            keep_open,
            active,
            report,
        ),
        1 => compute::execute_block(
            cb,
            proc,
            seg_idx,
            block,
            is_continuation,
            keep_open,
            active,
            report,
        ),
        2 => blit::execute_block(
            cb,
            proc,
            seg_idx,
            block,
            is_continuation,
            keep_open,
            active,
            report,
        ),
        other => Err(format!("unsupported encoder_type {other}")),
    }
}

pub(crate) fn next_command<'a>(
    block: &'a [u8],
    off: &mut usize,
    ctx: &str,
) -> Result<Option<(u32, &'a [u8])>, String> {
    if *off == block.len() {
        return Ok(None);
    }
    if *off + 8 > block.len() {
        return Err(format!(
            "{ctx}: truncated command header at {off} (block len {})",
            block.len()
        ));
    }
    let cmd_id = u32_le(block, *off)?;
    let total_size = u32_le(block, *off + 4)? as usize;
    if total_size < 8 {
        return Err(format!(
            "{ctx}: command {cmd_id} at {off} has invalid totalSize {total_size}"
        ));
    }
    let end = off
        .checked_add(total_size)
        .ok_or_else(|| format!("{ctx}: command {cmd_id} totalSize overflow"))?;
    let pay = slice_checked(block, *off + 8, end, &format!("{ctx}: cmd {cmd_id}"))?;
    *off = end;
    Ok(Some((cmd_id, pay)))
}

pub(crate) fn require_len(pay: &[u8], min_len: usize, cmd_id: u32) -> Result<(), String> {
    if pay.len() < min_len {
        return Err(format!(
            "cmd {cmd_id}: expected >= {min_len} payload bytes, got {}",
            pay.len()
        ));
    }
    Ok(())
}

pub(crate) fn lookup_buffer<'a>(
    proc: &'a ProcessState,
    buf_ref: u32,
    field: &str,
) -> Result<&'a metal2vulkan_runtime::Buffer, String> {
    proc.buffers
        .get(&buf_ref)
        .map(|h| &h.buffer)
        .ok_or_else(|| format!("{field}: unknown buffer ref {buf_ref}"))
}

pub(crate) fn lookup_texture<'a>(
    proc: &'a ProcessState,
    tex_ref: u32,
    field: &str,
) -> Result<&'a metal2vulkan_runtime::Texture, String> {
    proc.textures
        .get(&tex_ref)
        .map(|h| &h.texture)
        .ok_or_else(|| format!("{field}: unknown texture ref {tex_ref}"))
}

pub(crate) fn opt_buffer<'a>(
    proc: &'a ProcessState,
    buf_ref: u32,
    field: &str,
) -> Result<Option<&'a metal2vulkan_runtime::Buffer>, String> {
    if buf_ref == 0 {
        Ok(None)
    } else {
        Ok(Some(lookup_buffer(proc, buf_ref, field)?))
    }
}

pub(crate) fn opt_texture<'a>(
    proc: &'a ProcessState,
    tex_ref: u32,
    field: &str,
) -> Result<Option<&'a metal2vulkan_runtime::Texture>, String> {
    if tex_ref == 0 {
        Ok(None)
    } else {
        Ok(Some(lookup_texture(proc, tex_ref, field)?))
    }
}

pub(crate) fn lookup_fence<'a>(
    proc: &'a ProcessState,
    fence_ref: u32,
    field: &str,
) -> Result<&'a metal2vulkan_runtime::Fence, String> {
    proc.fences
        .get(&fence_ref)
        .ok_or_else(|| format!("{field}: unknown fence ref {fence_ref}"))
}

pub(crate) fn read_u64_triple_u32(pay: &[u8], off: usize, field: &str) -> Result<[u32; 3], String> {
    use crate::wire::{u64_le, u64_to_u32};
    Ok([
        u64_to_u32(u64_le(pay, off)?, field)?,
        u64_to_u32(u64_le(pay, off + 8)?, field)?,
        u64_to_u32(u64_le(pay, off + 16)?, field)?,
    ])
}

pub(crate) fn validate_u32_list(
    cmd_id: u32,
    pay: &[u8],
    header_bytes: usize,
    what: &str,
) -> Result<usize, String> {
    require_len(pay, header_bytes, cmd_id)?;
    let count = u32_le(pay, 0)? as usize;
    let need = count
        .checked_mul(4)
        .and_then(|n| n.checked_add(header_bytes))
        .ok_or_else(|| format!("cmd {cmd_id}: {what} len overflow"))?;
    require_len(pay, need, cmd_id)?;
    Ok(count)
}
