//! Unpacks `MTLSerializer` command-buffer segments into `metal2vulkan-runtime` encoders.

mod bindings;
mod blit;
mod compute;
mod render;

use metal2vulkan_runtime::{
    BlitCommandEncoder, CommandBuffer, ComputeCommandEncoder, RenderCommandEncoder,
};

use crate::backend::ProcessState;
use crate::backend::events::{SIGNAL_EVENT, WAIT_FOR_EVENT};
use crate::wire::{slice_checked, slice_checked_lazy, u32_le};

/// Segment type of the commands between encoders: event signals and waits.
const EVENT_COMMANDS: u8 = 3;

/// Counts and GPU-written/touched resources accumulated across one submitted command buffer.
#[derive(Debug, Default)]
pub(crate) struct ExecutionReport {
    pub passes: usize,
    pub draws: usize,
    pub blits: usize,
    pub dispatches: usize,
    pub gpu_touched_buffers: Vec<u32>,
    pub gpu_written_buffers: Vec<u32>,
    pub gpu_touched_textures: Vec<u32>,
    pub gpu_written_textures: Vec<u32>,
}

impl ExecutionReport {
    pub(crate) fn with_segment_hint(segment_count: usize) -> Self {
        Self {
            passes: 0,
            draws: 0,
            blits: 0,
            dispatches: 0,
            gpu_touched_buffers: Vec::with_capacity(segment_count.saturating_mul(2).clamp(8, 64)),
            gpu_written_buffers: Vec::with_capacity(4),
            gpu_touched_textures: Vec::with_capacity(segment_count.saturating_mul(2).clamp(8, 64)),
            gpu_written_textures: Vec::with_capacity(segment_count.clamp(4, 32)),
        }
    }
}

pub(crate) struct ActiveRenderEncoder {
    pub enc: RenderCommandEncoder,
    pub vis_buf_ref: Option<u32>,
    pub vis_enabled: bool,
    pub vis_written: bool,
    pub pipeline_ref: Option<u32>,
    /// The bound references by shader stage (vertex, fragment) and slot; 0 is none.
    pub bound_buffers: [[u32; 31]; 2],
    pub bound_textures: [[u32; 128]; 2],
}

pub(crate) struct ActiveComputeEncoder {
    pub enc: ComputeCommandEncoder,
    pub pipeline_ref: Option<u32>,
    pub bound_buffers: [Option<u32>; 31],
    pub bound_textures: [Option<u32>; 128],
}

pub(crate) enum ActiveEncoder {
    Render(Box<ActiveRenderEncoder>),
    Compute(Box<ActiveComputeEncoder>),
    Blit(Box<BlitCommandEncoder>),
}

fn push_unique_buf_ref(refs: &mut Vec<u32>, buf_ref: u32) {
    if buf_ref != 0 {
        refs.push(buf_ref);
    }
}

fn collect_u32_table_refs(
    pay: &[u8],
    count_off: usize,
    stride: usize,
    refs: &mut Vec<u32>,
) -> Result<(), ()> {
    if pay.len() < 8 {
        return Err(());
    }
    let cnt = u32_le(pay, count_off).map_err(|_| ())? as usize;
    if cnt > (pay.len() - 8) / stride {
        return Err(());
    }
    for j in 0..cnt {
        let r = u32_le(pay, 8 + j * stride).map_err(|_| ())?;
        push_unique_buf_ref(refs, r);
    }
    Ok(())
}

fn collect_render_cmd_refs(cmd_id: u32, pay: &[u8], refs: &mut Vec<u32>) -> Result<(), ()> {
    match cmd_id {
        26 if pay.len() == 584 => {
            push_unique_buf_ref(refs, u32_le(pay, 0x22c).map_err(|_| ())?);
        }
        6..=11 | 28..=29 if pay.len() >= 8 => {
            push_unique_buf_ref(refs, u32_le(pay, 4).map_err(|_| ())?);
        }
        16 if pay.len() >= 12 => {
            push_unique_buf_ref(refs, u32_le(pay, 8).map_err(|_| ())?);
        }
        17 if pay.len() >= 12 => {
            push_unique_buf_ref(refs, u32_le(pay, 4).map_err(|_| ())?);
            push_unique_buf_ref(refs, u32_le(pay, 8).map_err(|_| ())?);
        }
        110 | 125 => collect_u32_table_refs(pay, 4, 12, refs)?,
        122 if pay.len() >= 4 => {
            push_unique_buf_ref(refs, u32_le(pay, 0).map_err(|_| ())?);
        }
        135 | 137 => collect_u32_table_refs(pay, 0, 4, refs)?,
        0..=5
        | 22..=25
        | 27
        | 101..=109
        | 111..=121
        | 123..=124
        | 126..=134
        | 136
        | 138
        | 141..=142
        | 148..=149 => {}
        _ => return Err(()),
    }
    Ok(())
}

fn collect_compute_or_blit_cmd_refs(
    enc_type: u8,
    cmd_id: u32,
    pay: &[u8],
    refs: &mut Vec<u32>,
) -> Result<(), ()> {
    if enc_type == 1 {
        match cmd_id {
            135 => return collect_u32_table_refs(pay, 0, 4, refs),
            201 if pay.len() >= 36 => {
                push_unique_buf_ref(refs, u32_le(pay, 32).map_err(|_| ())?);
            }
            203 => return collect_u32_table_refs(pay, 4, 12, refs),
            210 if pay.len() >= 4 => {
                push_unique_buf_ref(refs, u32_le(pay, 0).map_err(|_| ())?);
            }
            134 | 200 | 202 | 204..=209 | 211..=215 => {}
            _ => return Err(()),
        }
        return Ok(());
    }
    match cmd_id {
        300 | 306 | 314 if pay.len() >= 4 => {
            push_unique_buf_ref(refs, u32_le(pay, 0).map_err(|_| ())?);
        }
        301 if pay.len() >= 8 => {
            push_unique_buf_ref(refs, u32_le(pay, 0).map_err(|_| ())?);
            push_unique_buf_ref(refs, u32_le(pay, 4).map_err(|_| ())?);
        }
        302 if pay.len() >= 8 => {
            push_unique_buf_ref(refs, u32_le(pay, 4).map_err(|_| ())?);
        }
        303..=304 | 307..=311 | 315..=318 => {}
        _ => return Err(()),
    }
    Ok(())
}

fn collect_segment_ref_ids(seg: &[u8], refs: &mut Vec<u32>) -> Result<(), ()> {
    let used_bytes = u32_le(seg, 0).map_err(|_| ())? as usize;
    let enc_type = *seg.get(4).ok_or(())?;
    if enc_type > EVENT_COMMANDS || used_bytes < 8 || used_bytes > seg.len() {
        return Err(());
    }
    let block = slice_checked(seg, 8, used_bytes, "refs").map_err(|_| ())?;
    let mut off = 0usize;
    while let Some((cmd_id, pay)) =
        next_command(block, &mut off, || "refs".to_owned()).map_err(|_| ())?
    {
        if enc_type == 0 {
            collect_render_cmd_refs(cmd_id, pay, refs)?;
        } else if enc_type == EVENT_COMMANDS {
            if !matches!(cmd_id, WAIT_FOR_EVENT | SIGNAL_EVENT) {
                return Err(());
            }
        } else {
            collect_compute_or_blit_cmd_refs(enc_type, cmd_id, pay, refs)?;
        }
    }
    Ok(())
}

/// Collect exact buffer refs referenced by serialized segments (`None` on unknown op/framing).
#[must_use]
pub(crate) fn collect_referenced_buffer_refs(
    segment_count: usize,
    payload: &[u8],
) -> Option<Vec<u32>> {
    let min_bytes = segment_count.checked_mul(4)?;
    if min_bytes > payload.len() {
        return None;
    }
    let mut refs = Vec::new();
    let mut pay_off = 0usize;
    for _ in 0..segment_count {
        let seg_len = u32_le(payload, pay_off).ok()? as usize;
        pay_off += 4;
        let seg_end = pay_off.checked_add(seg_len)?;
        let seg = slice_checked(payload, pay_off, seg_end, "refs seg").ok()?;
        pay_off = seg_end;
        collect_segment_ref_ids(seg, &mut refs).ok()?;
    }
    if pay_off != payload.len() {
        return None;
    }
    refs.sort_unstable();
    refs.dedup();
    Some(refs)
}

/// Collect unique render pipeline refs referenced by `cmd 116` in graphics segments.
#[must_use]
pub(crate) fn collect_render_pipeline_refs(segment_count: usize, payload: &[u8]) -> Vec<u32> {
    let mut refs = Vec::new();
    let Some(min_bytes) = segment_count.checked_mul(4) else {
        return refs;
    };
    if min_bytes > payload.len() {
        return refs;
    }
    let mut pay_off = 0usize;
    for _ in 0..segment_count {
        let Ok(seg_len) = u32_le(payload, pay_off).map(|n| n as usize) else {
            break;
        };
        pay_off += 4;
        let Some(seg_end) = pay_off.checked_add(seg_len) else {
            break;
        };
        let Ok(seg) = slice_checked(payload, pay_off, seg_end, "scan seg") else {
            break;
        };
        pay_off = seg_end;
        if seg.len() < 8 || seg.get(4).copied() != Some(0) {
            continue;
        }
        let Ok(used_bytes) = u32_le(seg, 0).map(|n| n as usize) else {
            continue;
        };
        if used_bytes < 8 || used_bytes > seg.len() {
            continue;
        }
        if let Ok(block) = slice_checked(seg, 8, used_bytes, "scan block") {
            collect_block_render_pipeline_refs(block, &mut refs);
        }
    }
    refs
}

fn collect_block_render_pipeline_refs(block: &[u8], refs: &mut Vec<u32>) {
    let mut off = 0usize;
    while let Ok(Some((cmd_id, pay))) = next_command(block, &mut off, || "scan".to_owned()) {
        if cmd_id == 116
            && pay.len() >= 4
            && let Ok(pipe_ref) = u32_le(pay, 0)
            && !refs.contains(&pipe_ref)
        {
            refs.push(pipe_ref);
        }
    }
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

    let mut report = ExecutionReport::with_segment_hint(segment_count);
    let mut active: Option<ActiveEncoder> = None;
    let mut pay_off = 0usize;

    for seg_idx in 0..segment_count {
        let seg_len = u32_le(payload, pay_off)? as usize;
        pay_off += 4;
        let seg_end = pay_off
            .checked_add(seg_len)
            .ok_or_else(|| format!("submit_command_buffer: segment {seg_idx} length overflow"))?;
        let seg = slice_checked_lazy(payload, pay_off, seg_end, || {
            format!("submit_command_buffer seg {seg_idx}")
        })?;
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
        Some(ActiveEncoder::Render(state)) => state.enc.end_encoding(),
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
    let block = slice_checked_lazy(seg, 8, used_bytes, || format!("segment {seg_idx} block"))?;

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
        EVENT_COMMANDS => {
            let mut off = 0usize;
            while let Some((cmd_id, pay)) =
                next_command(block, &mut off, || format!("segment {seg_idx} events"))?
            {
                proc.events.encode(cb, cmd_id, pay)?;
            }
            Ok(())
        }
        other => Err(format!("unsupported encoder_type {other}")),
    }
}

#[inline]
pub(crate) fn next_command<'a, F>(
    block: &'a [u8],
    off: &mut usize,
    ctx: F,
) -> Result<Option<(u32, &'a [u8])>, String>
where
    F: Fn() -> String,
{
    if *off == block.len() {
        return Ok(None);
    }
    if *off + 8 > block.len() {
        return Err(format!(
            "{}: truncated command header at {off} (block len {})",
            ctx(),
            block.len()
        ));
    }
    let cmd_id = u32_le(block, *off)?;
    let total_size = u32_le(block, *off + 4)? as usize;
    if total_size < 8 {
        return Err(format!(
            "{}: command {cmd_id} at {off} has invalid totalSize {total_size}",
            ctx()
        ));
    }
    let end = off
        .checked_add(total_size)
        .ok_or_else(|| format!("{}: command {cmd_id} totalSize overflow", ctx()))?;
    let pay = slice_checked_lazy(block, *off + 8, end, || format!("{}: cmd {cmd_id}", ctx()))?;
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
    touched_buffers: &mut Vec<u32>,
) -> Result<&'a metal2vulkan_runtime::Buffer, String> {
    let buffer = proc
        .buffers
        .get(&buf_ref)
        .map(|h| &h.buffer)
        .ok_or_else(|| format!("{field}: unknown buffer ref {buf_ref}"))?;
    if buf_ref != 0 {
        touched_buffers.push(buf_ref);
    }
    Ok(buffer)
}

pub(crate) fn lookup_texture<'a>(
    proc: &'a ProcessState,
    tex_ref: u32,
    field: &str,
    touched_textures: &mut Vec<u32>,
) -> Result<&'a metal2vulkan_runtime::Texture, String> {
    let texture = proc
        .textures
        .get(&tex_ref)
        .map(|h| &h.texture)
        .ok_or_else(|| format!("{field}: unknown texture ref {tex_ref}"))?;
    if tex_ref != 0 {
        touched_textures.push(tex_ref);
    }
    Ok(texture)
}

pub(crate) fn opt_buffer<'a>(
    proc: &'a ProcessState,
    buf_ref: u32,
    field: &str,
    touched_buffers: &mut Vec<u32>,
) -> Result<Option<&'a metal2vulkan_runtime::Buffer>, String> {
    if buf_ref == 0 {
        Ok(None)
    } else {
        Ok(Some(lookup_buffer(proc, buf_ref, field, touched_buffers)?))
    }
}

pub(crate) fn opt_texture<'a>(
    proc: &'a ProcessState,
    tex_ref: u32,
    field: &str,
    touched_textures: &mut Vec<u32>,
) -> Result<Option<&'a metal2vulkan_runtime::Texture>, String> {
    if tex_ref == 0 {
        Ok(None)
    } else {
        Ok(Some(lookup_texture(
            proc,
            tex_ref,
            field,
            touched_textures,
        )?))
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
