//! Blit encoder deserialization for serialized Metal command segments.

use metal2vulkan_runtime::{
    BlitCommandEncoder, BlitOption, Buffer, BufferLayout, CommandBuffer, Resource, TexturePlace,
};

use super::{
    ActiveEncoder, ExecutionReport, lookup_buffer, lookup_fence, lookup_texture, next_command,
    read_u64_triple_u32, require_len,
};
use crate::backend::{ProcessState, texel_bytes};
use crate::wire::{u16_le, u32_le, u64_le};

fn map_blit_option(raw: u32) -> Result<BlitOption, String> {
    match raw {
        0 => Ok(BlitOption::None),
        1 => Ok(BlitOption::DepthFromDepthStencil),
        2 => Ok(BlitOption::StencilFromDepthStencil),
        other => Err(format!("unsupported MTLBlitOption 0x{other:x}")),
    }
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

    let mut enc = if is_continuation {
        match active.take() {
            Some(ActiveEncoder::Blit(enc)) => enc,
            Some(_) => {
                return Err(format!(
                    "blit seg {seg_idx}: blit continuation conflicts with active encoder"
                ));
            }
            None => {
                return Err(format!(
                    "blit seg {seg_idx}: blit continuation with no active blit encoder"
                ));
            }
        }
    } else {
        if active.is_some() {
            return Err(format!(
                "blit seg {seg_idx}: previous encoder still open before new blit"
            ));
        }
        report.passes += 1;
        Box::new(
            cb.blit_command_encoder()
                .map_err(|e| format!("blit seg {seg_idx}: blit_command_encoder failed: {e}"))?,
        )
    };

    while let Some((cmd_id, pay)) =
        next_command(block, &mut boff, || format!("blit seg {seg_idx}"))?
    {
        execute_command(&mut enc, proc, cmd_id, pay, report)?;
    }

    if keep_open {
        *active = Some(ActiveEncoder::Blit(enc));
    } else {
        enc.end_encoding();
    }
    Ok(())
}

/// The texels of a texture buffer, which are one row of bytes. The library copies no texture
/// buffer, so these copies are copies between buffers.
struct TextureRow<'a> {
    buffer: &'a Buffer,
    texel_bytes: u64,
    width: u32,
}

impl TextureRow<'_> {
    /// Offset and length in bytes of `size` texels at `place`.
    fn span(&self, place: TexturePlace, size: [u32; 3]) -> Result<(u64, u64), String> {
        let [x, y, z] = place.origin;
        let [width, height, depth] = size;
        let end = x.checked_add(width).filter(|end| *end <= self.width);
        if end.is_none() || height > 1 || depth > 1 || [y, z, place.slice, place.level] != [0; 4] {
            return Err(format!(
                "{size:?} texels at {place:?} are outside a texture buffer of {} texels",
                self.width
            ));
        }
        let texels = u64::from(width) * u64::from(height) * u64::from(depth);
        Ok((u64::from(x) * self.texel_bytes, texels * self.texel_bytes))
    }
}

fn texture_row(proc: &ProcessState, tex_ref: u32) -> Option<TextureRow<'_>> {
    let hosted = proc.textures.get(&tex_ref)?;
    Some(TextureRow {
        buffer: hosted.row.as_ref()?,
        texel_bytes: texel_bytes(hosted.descriptor.pixel_format),
        width: hosted.descriptor.width,
    })
}

fn blit_buf_to_tex(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    require_len(pay, 88, cmd_id)?;
    let src_buf = lookup_buffer(
        proc,
        u32_le(pay, 0)?,
        "blit300.sourceBuffer",
        &mut report.gpu_touched_buffers,
    )?;
    let dst_tex_ref = u32_le(pay, 4)?;
    let dst_tex = lookup_texture(
        proc,
        dst_tex_ref,
        "blit300.destinationTexture",
        &mut report.gpu_touched_textures,
    )?;
    let layout = BufferLayout {
        offset: u64_le(pay, 8)?,
        bytes_per_row: u64_le(pay, 16)?,
        bytes_per_image: u64_le(pay, 24)?,
    };
    let size = read_u64_triple_u32(pay, 32, "blit300.sourceSize")?;
    let to = TexturePlace {
        origin: read_u64_triple_u32(pay, 56, "blit300.destinationOrigin")?,
        slice: u32::from(u16_le(pay, 80)?),
        level: u32::from(u16_le(pay, 82)?),
    };
    let opt = map_blit_option(u32_le(pay, 84)?)?;
    if let Some(row) = texture_row(proc, dst_tex_ref) {
        let (offset, bytes) = row.span(to, size)?;
        enc.copy_from_buffer_to_buffer(src_buf, layout.offset, row.buffer, offset, bytes)
            .map_err(|e| format!("cmd 300 copy to a texture buffer failed: {e}"))?;
    } else {
        enc.copy_from_buffer_with_options(src_buf, layout, size, dst_tex, to, opt)
            .map_err(|e| format!("cmd 300 copy_from_buffer_with_options failed: {e}"))?;
    }
    report.gpu_written_textures.push(dst_tex_ref);
    Ok(())
}

fn blit_tex_to_buf(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    require_len(pay, 88, cmd_id)?;
    let src_tex_ref = u32_le(pay, 0)?;
    let src_tex = lookup_texture(
        proc,
        src_tex_ref,
        "blit302.sourceTexture",
        &mut report.gpu_touched_textures,
    )?;
    let dst_ref = u32_le(pay, 4)?;
    let dst_buf = lookup_buffer(
        proc,
        dst_ref,
        "blit302.destinationBuffer",
        &mut report.gpu_touched_buffers,
    )?;
    let from = TexturePlace {
        origin: read_u64_triple_u32(pay, 8, "blit302.sourceOrigin")?,
        slice: u32::from(u16_le(pay, 80)?),
        level: u32::from(u16_le(pay, 82)?),
    };
    let size = read_u64_triple_u32(pay, 32, "blit302.sourceSize")?;
    let layout = BufferLayout {
        offset: u64_le(pay, 56)?,
        bytes_per_row: u64_le(pay, 64)?,
        bytes_per_image: u64_le(pay, 72)?,
    };
    let opt = map_blit_option(u32::from(u16_le(pay, 84)?))?;
    if let Some(row) = texture_row(proc, src_tex_ref) {
        let (offset, bytes) = row.span(from, size)?;
        enc.copy_from_buffer_to_buffer(row.buffer, offset, dst_buf, layout.offset, bytes)
            .map_err(|e| format!("cmd 302 copy from a texture buffer failed: {e}"))?;
    } else {
        enc.copy_from_texture_to_buffer_with_options(src_tex, from, size, dst_buf, layout, opt)
            .map_err(|e| format!("cmd 302 copy_from_texture_to_buffer failed: {e}"))?;
    }
    report.gpu_written_buffers.push(dst_ref);
    Ok(())
}

fn blit_tex_to_tex(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    let min_len = if cmd_id == 304 { 92 } else { 88 };
    require_len(pay, min_len, cmd_id)?;
    if cmd_id == 304 {
        let opts = u32_le(pay, 88)?;
        if opts != 0 {
            return Err(format!(
                "cmd 304: unsupported texture copy options 0x{opts:x}"
            ));
        }
    }
    let src_tex = lookup_texture(
        proc,
        u32_le(pay, 0)?,
        "blit303.sourceTexture",
        &mut report.gpu_touched_textures,
    )?;
    let dst_tex_ref = u32_le(pay, 4)?;
    let dst_tex = lookup_texture(
        proc,
        dst_tex_ref,
        "blit303.destinationTexture",
        &mut report.gpu_touched_textures,
    )?;
    let from = TexturePlace {
        origin: read_u64_triple_u32(pay, 8, "blit303.sourceOrigin")?,
        slice: u32::from(u16_le(pay, 80)?),
        level: u32::from(u16_le(pay, 82)?),
    };
    let size = read_u64_triple_u32(pay, 32, "blit303.sourceSize")?;
    let to = TexturePlace {
        origin: read_u64_triple_u32(pay, 56, "blit303.destinationOrigin")?,
        slice: u32::from(u16_le(pay, 84)?),
        level: u32::from(u16_le(pay, 86)?),
    };
    enc.copy_from_texture(src_tex, from, size, dst_tex, to)
        .map_err(|e| format!("cmd {cmd_id} copy_from_texture failed: {e}"))?;
    report.gpu_written_textures.push(dst_tex_ref);
    Ok(())
}

fn blit_tex_slices(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    require_len(pay, 20, cmd_id)?;
    let src_tex = lookup_texture(
        proc,
        u32_le(pay, 0)?,
        "blit318.sourceTexture",
        &mut report.gpu_touched_textures,
    )?;
    let dst_tex_ref = u32_le(pay, 4)?;
    let dst_tex = lookup_texture(
        proc,
        dst_tex_ref,
        "blit318.destinationTexture",
        &mut report.gpu_touched_textures,
    )?;
    let (src_slice, src_level) = (u32::from(u16_le(pay, 8)?), u32::from(u16_le(pay, 10)?));
    let (dst_slice, dst_level) = (u32::from(u16_le(pay, 12)?), u32::from(u16_le(pay, 14)?));
    let (slice_count, level_count) = (u32::from(u16_le(pay, 16)?), u32::from(u16_le(pay, 18)?));
    let src_desc = src_tex.descriptor();
    for lvl in 0..level_count {
        let cur_src_lvl = src_level
            .checked_add(lvl)
            .ok_or("cmd 318: srcLevel overflow")?;
        let cur_dst_lvl = dst_level
            .checked_add(lvl)
            .ok_or("cmd 318: dstLevel overflow")?;
        let size = [
            src_desc.width.checked_shr(cur_src_lvl).unwrap_or(0).max(1),
            src_desc.height.checked_shr(cur_src_lvl).unwrap_or(0).max(1),
            src_desc.depth.checked_shr(cur_src_lvl).unwrap_or(0).max(1),
        ];
        for sl in 0..slice_count {
            let cur_src_sl = src_slice
                .checked_add(sl)
                .ok_or("cmd 318: srcSlice overflow")?;
            let cur_dst_sl = dst_slice
                .checked_add(sl)
                .ok_or("cmd 318: dstSlice overflow")?;
            enc.copy_from_texture(
                src_tex,
                TexturePlace {
                    slice: cur_src_sl,
                    level: cur_src_lvl,
                    origin: [0, 0, 0],
                },
                size,
                dst_tex,
                TexturePlace {
                    slice: cur_dst_sl,
                    level: cur_dst_lvl,
                    origin: [0, 0, 0],
                },
            )
            .map_err(|e| format!("cmd 318 copy_from_texture failed: {e}"))?;
        }
    }
    report.gpu_written_textures.push(dst_tex_ref);
    Ok(())
}

fn execute_command(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    report.blits += 1;
    match cmd_id {
        300 => blit_buf_to_tex(enc, proc, cmd_id, pay, report),
        301 => blit_buf_to_buf(enc, proc, cmd_id, pay, report),
        302 => blit_tex_to_buf(enc, proc, cmd_id, pay, report),
        303 | 304 => blit_tex_to_tex(enc, proc, cmd_id, pay, report),
        306 => blit_fill_buf(enc, proc, cmd_id, pay, report),
        307 => {
            require_len(pay, 4, cmd_id)?;
            let tex_ref = u32_le(pay, 0)?;
            let tex = lookup_texture(
                proc,
                tex_ref,
                "blit307.texture",
                &mut report.gpu_touched_textures,
            )?;
            enc.generate_mipmaps(tex)
                .map_err(|e| format!("cmd 307 generate_mipmaps failed: {e}"))?;
            report.gpu_written_textures.push(tex_ref);
            Ok(())
        }
        // Hints to optimize a texture, or one level of a slice, for the GPU or the CPU.
        308..=311 => {
            require_len(pay, 4, cmd_id)?;
            let _ = lookup_texture(
                proc,
                u32_le(pay, 0)?,
                "blitOptimize.texture",
                &mut report.gpu_touched_textures,
            )?;
            Ok(())
        }
        314 | 315 => blit_sync_resource(enc, proc, cmd_id, pay, report),
        316 | 317 => blit_fence(enc, proc, cmd_id, pay),
        318 => blit_tex_slices(enc, proc, cmd_id, pay, report),
        other => Err(format!("unsupported blit command {other}")),
    }
}

fn blit_buf_to_buf(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    require_len(pay, 32, cmd_id)?;
    let src_buf = lookup_buffer(
        proc,
        u32_le(pay, 0)?,
        "blit301.sourceBuffer",
        &mut report.gpu_touched_buffers,
    )?;
    let dst_ref = u32_le(pay, 4)?;
    let dst_buf = lookup_buffer(
        proc,
        dst_ref,
        "blit301.destinationBuffer",
        &mut report.gpu_touched_buffers,
    )?;
    enc.copy_from_buffer_to_buffer(
        src_buf,
        u64_le(pay, 8)?,
        dst_buf,
        u64_le(pay, 16)?,
        u64_le(pay, 24)?,
    )
    .map_err(|e| format!("cmd 301 copy_from_buffer_to_buffer failed: {e}"))?;
    report.gpu_written_buffers.push(dst_ref);
    Ok(())
}

fn blit_fill_buf(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    require_len(pay, 24, cmd_id)?;
    let buf_ref = u32_le(pay, 0)?;
    let buf = lookup_buffer(
        proc,
        buf_ref,
        "blit306.buffer",
        &mut report.gpu_touched_buffers,
    )?;
    let loc = u64_le(pay, 4)?;
    let len = u64_le(pay, 12)?;
    let value = *pay
        .get(20)
        .ok_or_else(|| "cmd 306: missing fill byte".to_owned())?;
    let end = loc
        .checked_add(len)
        .ok_or("cmd 306: fillBuffer range overflow")?;
    enc.fill_buffer(buf, loc..end, value)
        .map_err(|e| format!("cmd 306 fill_buffer failed: {e}"))?;
    report.gpu_written_buffers.push(buf_ref);
    Ok(())
}

fn blit_sync_resource(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
    report: &mut ExecutionReport,
) -> Result<(), String> {
    if cmd_id == 315 {
        require_len(pay, 8, cmd_id)?;
        let tex = lookup_texture(
            proc,
            u32_le(pay, 0)?,
            "blit315.texture",
            &mut report.gpu_touched_textures,
        )?;
        return enc
            .synchronize_resource(Resource::Texture(tex))
            .map_err(|e| format!("cmd 315 synchronize_resource failed: {e}"));
    }
    require_len(pay, 4, cmd_id)?;
    let res_ref = u32_le(pay, 0)?;
    if let Some(buf) = proc.buffers.get(&res_ref) {
        enc.synchronize_resource(Resource::Buffer(&buf.buffer))
            .map_err(|e| format!("cmd 314 synchronize_resource(buffer) failed: {e}"))?;
        report.gpu_touched_buffers.push(res_ref);
        report.gpu_written_buffers.push(res_ref);
        Ok(())
    } else if let Some(tex) = proc.textures.get(&res_ref) {
        report.gpu_touched_textures.push(res_ref);
        enc.synchronize_resource(Resource::Texture(&tex.texture))
            .map_err(|e| format!("cmd 314 synchronize_resource(texture) failed: {e}"))
    } else {
        Err(format!("cmd 314: unknown resource ref {res_ref}"))
    }
}

fn blit_fence(
    enc: &mut BlitCommandEncoder,
    proc: &ProcessState,
    cmd_id: u32,
    pay: &[u8],
) -> Result<(), String> {
    require_len(pay, 4, cmd_id)?;
    let fence = lookup_fence(proc, u32_le(pay, 0)?, "blit.fence")?;
    if cmd_id == 316 {
        enc.update_fence(fence)
            .map_err(|e| format!("cmd 316 update_fence failed: {e}"))
    } else {
        enc.wait_for_fence(fence)
            .map_err(|e| format!("cmd 317 wait_for_fence failed: {e}"))
    }
}
