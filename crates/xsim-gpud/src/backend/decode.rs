//! Binary Metal descriptor and `CompactPropertyList` decoders.

use std::collections::BTreeMap;

use metal2vulkan::metal::{Mutability, TextureWriteRoundingMode, VertexFormat, VertexStepFunction};
use metal2vulkan::pipeline::{
    TessellationDescriptor, VertexAttributeDescriptor, VertexBufferLayoutDescriptor,
};
use metal2vulkan_runtime::{
    ColorAttachmentDescriptor, CompareFunction, ComputePipelineDescriptor, DepthStencilDescriptor,
    FunctionDescriptor, PixelFormat, Region, RenderPipelineDescriptor, SamplerAddressMode,
    SamplerBorderColor, SamplerDescriptor, SamplerMinMagFilter, SamplerMipFilter,
    SamplerReductionMode, StageSource, StencilDescriptor, StencilOperation, StorageMode,
    TextureDescriptor, TextureType, TextureUsage, VertexDescriptor,
};

use super::state::HostedFunction;
use crate::wire::{f32_le, map_enum, slice_checked, u16_le, u32_le, u64_le, u64_to_u32};

/// Request payload for `OP_NEW_TEXTURE_VIEW_EX`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureViewExReq {
    pub base_ref: u32,
    pub pixel_format: u32,
    pub texture_type: u32,
    pub reserved: u32,
    pub level_start: u32,
    pub level_len: u32,
    pub slice_start: u32,
    pub slice_len: u32,
}

/// Decoded 92-byte texture region command (`OP_REPLACE_REGION` / `OP_GET_BYTES`).
pub(crate) struct TextureRegionCmd {
    pub tex_ref: u32,
    pub region: Region,
    pub level: u32,
    pub slice: u32,
    pub bytes_per_row: u64,
    pub bytes_per_image: u64,
}

/// Decode a 32-byte Metal texture descriptor payload.
///
/// # Errors
/// Returns an error if `raw.len() != 32` or any enum/storage mode field is unsupported.
pub fn decode_texture_descriptor(raw: &[u8]) -> Result<TextureDescriptor, String> {
    if raw.len() != 32 {
        return Err(format!(
            "decode_texture_descriptor: expected 32 bytes, got {}",
            raw.len()
        ));
    }
    let packed = u32_le(raw, 0x00)?;
    let texture_type = TextureType::try_from(packed & 0xf)
        .map_err(|e| format!("decode_texture_descriptor: invalid textureType: {e}"))?;
    let usage = TextureUsage::try_from((packed >> 8) & 0xff)
        .map_err(|e| format!("decode_texture_descriptor: invalid usage: {e}"))?;
    let pixel_format = PixelFormat::try_from((packed >> 16) & 0xffff)
        .map_err(|e| format!("decode_texture_descriptor: invalid pixelFormat: {e}"))?;
    let width = u32_le(raw, 0x04)?;
    let height = u32_le(raw, 0x08)?;
    let depth = u32_le(raw, 0x0c)?;
    let mipmap_level_count = u32::from(u16_le(raw, 0x10)?);
    let sample_count = u32::from(u16_le(raw, 0x12)?);
    let array_length = u32::from(u16_le(raw, 0x14)?);
    let resource_options = u16_le(raw, 0x16)?;
    let storage_mode = match (resource_options >> 4) & 0xf {
        0 => StorageMode::Shared,
        1 => StorageMode::Managed,
        2 => StorageMode::Private,
        3 => StorageMode::Memoryless,
        other => {
            return Err(format!(
                "decode_texture_descriptor: unsupported storageMode {other}"
            ));
        }
    };

    let mut desc = TextureDescriptor::new(texture_type, pixel_format, width, height);
    desc.depth = depth;
    desc.mipmap_level_count = mipmap_level_count;
    desc.sample_count = sample_count;
    desc.array_length = array_length;
    desc.usage = usage;
    desc.storage_mode = storage_mode;
    Ok(desc)
}

/// Decode a 32-byte `OP_NEW_TEXTURE_VIEW_EX` payload.
///
/// # Errors
/// Returns an error if `raw.len() != 32`.
pub fn decode_texture_view_ex_req(raw: &[u8]) -> Result<TextureViewExReq, String> {
    if raw.len() != 32 {
        return Err(format!(
            "decode_texture_view_ex_req: expected 32 bytes, got {}",
            raw.len()
        ));
    }
    Ok(TextureViewExReq {
        base_ref: u32_le(raw, 0x00)?,
        pixel_format: u32_le(raw, 0x04)?,
        texture_type: u32_le(raw, 0x08)?,
        reserved: u32_le(raw, 0x0c)?,
        level_start: u32_le(raw, 0x10)?,
        level_len: u32_le(raw, 0x14)?,
        slice_start: u32_le(raw, 0x18)?,
        slice_len: u32_le(raw, 0x1c)?,
    })
}

/// Decode a 24-byte Metal sampler descriptor payload.
///
/// # Errors
/// Returns an error if `raw.len() != 24` or any filter/address/compare mode is invalid.
pub fn decode_sampler_descriptor(raw: &[u8]) -> Result<SamplerDescriptor, String> {
    if raw.len() != 24 {
        return Err(format!(
            "decode_sampler_descriptor: expected 24 bytes, got {}",
            raw.len()
        ));
    }
    let packed = u64_le(raw, 0x00)?;
    let mut desc = SamplerDescriptor::new();
    desc.min_filter = SamplerMinMagFilter::try_from((packed & 0x3) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid minFilter: {e}"))?;
    desc.mag_filter = SamplerMinMagFilter::try_from(((packed >> 2) & 0x3) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid magFilter: {e}"))?;
    desc.lod_average = ((packed >> 4) & 1) != 0;
    desc.compare_function = CompareFunction::try_from(((packed >> 5) & 0x7) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid compareFunction: {e}"))?;
    desc.s_address_mode = SamplerAddressMode::try_from(((packed >> 8) & 0xf) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid sAddressMode: {e}"))?;
    desc.t_address_mode = SamplerAddressMode::try_from(((packed >> 12) & 0xf) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid tAddressMode: {e}"))?;
    desc.r_address_mode = SamplerAddressMode::try_from(((packed >> 16) & 0xf) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid rAddressMode: {e}"))?;
    desc.border_color = SamplerBorderColor::try_from(((packed >> 20) & 0xf) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid borderColor: {e}"))?;
    desc.mip_filter = SamplerMipFilter::try_from(((packed >> 24) & 0x3) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid mipFilter: {e}"))?;
    let raw_aniso = ((packed >> 26) & 0x1f) as u32;
    desc.max_anisotropy = if raw_aniso == 0 { 1 } else { raw_aniso };
    desc.normalized_coordinates = ((packed >> 31) & 1) != 0;
    desc.reduction_mode = SamplerReductionMode::try_from(((packed >> 33) & 0x7) as u32)
        .map_err(|e| format!("decode_sampler_descriptor: invalid reductionMode: {e}"))?;
    desc.lod_min_clamp = f32_le(raw, 0x08)?;
    desc.lod_max_clamp = f32_le(raw, 0x0c)?;
    Ok(desc)
}

fn decode_stencil_descriptor(raw: &[u8]) -> Result<StencilDescriptor, String> {
    if raw.len() != 12 {
        return Err(format!(
            "decode_stencil_descriptor: expected 12 bytes, got {}",
            raw.len()
        ));
    }
    let s_packed = u32_le(raw, 0x00)?;
    let mut desc = StencilDescriptor::default();
    desc.stencil_compare_function = CompareFunction::try_from(s_packed & 0x7)
        .map_err(|e| format!("decode_stencil_descriptor: invalid stencilCompareFunction: {e}"))?;
    desc.stencil_failure_operation = StencilOperation::try_from((s_packed >> 3) & 0x7)
        .map_err(|e| format!("decode_stencil_descriptor: invalid stencilFailureOperation: {e}"))?;
    desc.depth_failure_operation = StencilOperation::try_from((s_packed >> 6) & 0x7)
        .map_err(|e| format!("decode_stencil_descriptor: invalid depthFailureOperation: {e}"))?;
    desc.depth_stencil_pass_operation =
        StencilOperation::try_from((s_packed >> 9) & 0x7).map_err(|e| {
            format!("decode_stencil_descriptor: invalid depthStencilPassOperation: {e}")
        })?;
    desc.read_mask = u32_le(raw, 0x04)?;
    desc.write_mask = u32_le(raw, 0x08)?;
    Ok(desc)
}

/// Decode a 28-byte Metal depth/stencil descriptor payload.
///
/// # Errors
/// Returns an error if `raw.len() != 28` or any compare/stencil operation enum is invalid.
pub fn decode_depth_stencil_descriptor(raw: &[u8]) -> Result<DepthStencilDescriptor, String> {
    if raw.len() != 28 {
        return Err(format!(
            "decode_depth_stencil_descriptor: expected 28 bytes, got {}",
            raw.len()
        ));
    }
    let flags = u32_le(raw, 0x00)?;
    let mut desc = DepthStencilDescriptor::default();
    desc.depth_compare_function = CompareFunction::try_from(flags & 0x7).map_err(|e| {
        format!("decode_depth_stencil_descriptor: invalid depthCompareFunction: {e}")
    })?;
    desc.depth_write_enabled = ((flags >> 3) & 1) != 0;
    if ((flags >> 4) & 1) != 0 {
        desc.front_face_stencil =
            decode_stencil_descriptor(slice_checked(raw, 4, 16, "front_face_stencil")?)?;
    }
    if ((flags >> 5) & 1) != 0 {
        desc.back_face_stencil =
            decode_stencil_descriptor(slice_checked(raw, 16, 28, "back_face_stencil")?)?;
    }
    Ok(desc)
}

pub(crate) fn decode_texture_region_cmd(
    cmd_bytes: &[u8],
    expected_op: u32,
) -> Result<TextureRegionCmd, String> {
    if cmd_bytes.len() < 92 {
        return Err(format!(
            "texture region cmd (op={expected_op}): expected >= 92 bytes, got {}",
            cmd_bytes.len()
        ));
    }
    let op = u32_le(cmd_bytes, 0x00)?;
    if op != expected_op {
        return Err(format!(
            "texture region cmd: expected op {expected_op}, got {op}"
        ));
    }
    let tex_ref = u32_le(cmd_bytes, 0x08)?;
    let region = Region {
        origin: [
            u64_to_u32(u64_le(cmd_bytes, 12)?, "origin.x")?,
            u64_to_u32(u64_le(cmd_bytes, 20)?, "origin.y")?,
            u64_to_u32(u64_le(cmd_bytes, 28)?, "origin.z")?,
        ],
        size: [
            u64_to_u32(u64_le(cmd_bytes, 36)?, "size.width")?,
            u64_to_u32(u64_le(cmd_bytes, 44)?, "size.height")?,
            u64_to_u32(u64_le(cmd_bytes, 52)?, "size.depth")?,
        ],
    };
    Ok(TextureRegionCmd {
        tex_ref,
        region,
        level: u64_to_u32(u64_le(cmd_bytes, 60)?, "mipmapLevel")?,
        slice: u64_to_u32(u64_le(cmd_bytes, 68)?, "slice")?,
        bytes_per_row: u64_le(cmd_bytes, 76)?,
        bytes_per_image: u64_le(cmd_bytes, 84)?,
    })
}

fn parse_compact_property_list<'a>(
    buf: &'a [u8],
    context: &str,
) -> Result<Vec<(u8, &'a [u8])>, String> {
    let Some(&count) = buf.first() else {
        return Err(format!("{context}: empty compact property list"));
    };
    let count = usize::from(count);
    let mut props = Vec::with_capacity(count);
    let mut pos = 1usize;
    for i in 0..count {
        let Some(&tag) = buf.get(pos) else {
            return Err(format!(
                "{context}: truncated compact property list entry {i}/{count} at {pos}"
            ));
        };
        let Some(&len) = buf.get(pos + 1) else {
            return Err(format!(
                "{context}: truncated compact property list length for tag {tag}"
            ));
        };
        pos += 2;
        let len = usize::from(len);
        let end = pos
            .checked_add(len)
            .ok_or_else(|| format!("{context}: property length overflow for tag {tag}"))?;
        let val = slice_checked(buf, pos, end, &format!("{context} tag {tag}"))?;
        props.push((tag, val));
        pos = end;
    }
    Ok(props)
}

fn read_cpl_u32(data: &[u8], field: &str) -> Result<u32, String> {
    if data.len() > 4 {
        return Err(format!("{field}: invalid u32 byte length {}", data.len()));
    }
    let mut buf = [0u8; 4];
    if let Some(dst) = buf.get_mut(..data.len()) {
        dst.copy_from_slice(data);
    }
    Ok(u32::from_le_bytes(buf))
}

fn read_cpl_u64(data: &[u8], field: &str) -> Result<u64, String> {
    if data.len() > 8 {
        return Err(format!("{field}: invalid u64 byte length {}", data.len()));
    }
    let mut buf = [0u8; 8];
    if let Some(dst) = buf.get_mut(..data.len()) {
        dst.copy_from_slice(data);
    }
    Ok(u64::from_le_bytes(buf))
}

fn read_cpl_f32(data: &[u8], field: &str) -> Result<f32, String> {
    if data.len() > 4 {
        return Err(format!("{field}: invalid f32 byte length {}", data.len()));
    }
    let mut buf = [0u8; 4];
    if let Some(dst) = buf.get_mut(..data.len()) {
        dst.copy_from_slice(data);
    }
    Ok(f32::from_le_bytes(buf))
}

fn read_cpl_bool(data: &[u8], field: &str) -> Result<bool, String> {
    Ok(read_cpl_u32(data, field)? != 0)
}

fn read_cpl_enum<T>(data: &[u8], field: &str) -> Result<T, String>
where
    T: TryFrom<u32>,
    T::Error: std::fmt::Display,
{
    map_enum(read_cpl_u32(data, field)?, field)
}

fn get_property_as_object<'a>(
    base: &'a [u8],
    data: &[u8],
    field: &str,
) -> Result<Option<&'a [u8]>, String> {
    let off = read_cpl_u32(data, field)? as usize;
    if off == 0 {
        return Ok(None);
    }
    base.get(off..).map(Some).ok_or_else(|| {
        format!(
            "{field}: object offset {off} out of bounds for slice len {}",
            base.len()
        )
    })
}

fn read_cpl_cstr(base: &[u8], data: &[u8], field: &str) -> Result<String, String> {
    let Some(slice) = get_property_as_object(base, data, field)? else {
        return Ok(String::new());
    };
    let end = slice
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| format!("{field}: C-string missing NUL terminator"))?;
    Ok(String::from_utf8_lossy(slice_checked(slice, 0, end, field)?).into_owned())
}

fn parse_object_list<'a>(buf: &'a [u8], field: &str) -> Result<Vec<Option<&'a [u8]>>, String> {
    if buf.len() < 4 {
        return Err(format!(
            "{field}: truncated object list header (len {})",
            buf.len()
        ));
    }
    let count = u32_le(buf, 0)? as usize;
    let header_bytes = count
        .checked_add(1)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| format!("{field}: object list count {count} overflows"))?;
    if header_bytes > buf.len() {
        return Err(format!(
            "{field}: truncated object list table for {count} entries (need {header_bytes}, len {})",
            buf.len()
        ));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = u32_le(buf, 4 + i * 4)? as usize;
        if off == 0 {
            entries.push(None);
        } else if off < header_bytes || off >= buf.len() {
            return Err(format!(
                "{field}: object list entry {i} offset {off} out of range {header_bytes}..{}",
                buf.len()
            ));
        } else {
            entries.push(Some(slice_checked(buf, off, buf.len(), field)?));
        }
    }
    Ok(entries)
}

fn decode_vertex_attribute(
    entry: &[u8],
) -> Result<(u32, Option<VertexAttributeDescriptor>), String> {
    let mut index: Option<u32> = None;
    let mut format = VertexFormat::Invalid;
    let mut offset = 0u32;
    let mut buffer_index = 0u32;
    for (tag, val) in parse_compact_property_list(entry, "vertexAttribute")? {
        match tag {
            0 => index = Some(read_cpl_u32(val, "vertexAttribute.index")?),
            1 => format = read_cpl_enum(val, "vertexAttribute.format")?,
            2 => offset = read_cpl_u32(val, "vertexAttribute.offset")?,
            3 => buffer_index = read_cpl_u32(val, "vertexAttribute.bufferIndex")?,
            _ => {}
        }
    }
    let idx = index.ok_or_else(|| "vertexAttribute missing index (tag 0)".to_owned())?;
    let attr = (format != VertexFormat::Invalid)
        .then(|| VertexAttributeDescriptor::new(format, offset, buffer_index));
    Ok((idx, attr))
}

fn decode_vertex_layout(entry: &[u8]) -> Result<(u32, VertexBufferLayoutDescriptor), String> {
    let mut index: Option<u32> = None;
    let mut step_function: Option<VertexStepFunction> = None;
    let mut step_rate: Option<u32> = None;
    let mut stride = Some(0u32);
    for (tag, val) in parse_compact_property_list(entry, "vertexBufferLayout")? {
        match tag {
            0 => index = Some(read_cpl_u32(val, "vertexBufferLayout.index")?),
            1 => step_function = Some(read_cpl_enum(val, "vertexBufferLayout.stepFunction")?),
            2 => step_rate = Some(read_cpl_u32(val, "vertexBufferLayout.stepRate")?),
            3 => {
                let raw = read_cpl_u64(val, "vertexBufferLayout.stride")?;
                stride = if raw == u64::from(u32::MAX) || raw == u64::MAX {
                    None
                } else {
                    Some(u64_to_u32(raw, "vertexBufferLayout.stride")?)
                };
            }
            _ => {}
        }
    }
    let idx = index.ok_or_else(|| "vertexBufferLayout missing index (tag 0)".to_owned())?;
    let mut layout = VertexBufferLayoutDescriptor::new(stride);
    if let Some(sf) = step_function {
        layout.step_function = sf;
    }
    if let Some(sr) = step_rate {
        layout.step_rate = sr;
    }
    Ok((idx, layout))
}

fn decode_vertex_attributes(
    vd_slice: &[u8],
    val: &[u8],
    vd: &mut VertexDescriptor,
) -> Result<(), String> {
    let Some(list_buf) = get_property_as_object(vd_slice, val, "vertexDescriptor.attributes")?
    else {
        return Ok(());
    };
    for entry in parse_object_list(list_buf, "vertexDescriptor.attributes")?
        .into_iter()
        .flatten()
    {
        let (idx, attr) = decode_vertex_attribute(entry)?;
        if let Some(attr) = attr {
            vd.attributes.insert(idx, attr);
        }
    }
    Ok(())
}

fn decode_vertex_layouts(
    vd_slice: &[u8],
    val: &[u8],
    vd: &mut VertexDescriptor,
) -> Result<(), String> {
    let Some(list_buf) = get_property_as_object(vd_slice, val, "vertexDescriptor.layouts")? else {
        return Ok(());
    };
    for entry in parse_object_list(list_buf, "vertexDescriptor.layouts")?
        .into_iter()
        .flatten()
    {
        let (idx, layout) = decode_vertex_layout(entry)?;
        vd.layouts.insert(idx, layout);
    }
    Ok(())
}

fn decode_vertex_descriptor(vd_slice: &[u8]) -> Result<VertexDescriptor, String> {
    let mut vd = VertexDescriptor::new();
    for (tag, val) in parse_compact_property_list(vd_slice, "vertexDescriptor")? {
        match tag {
            0 => decode_vertex_attributes(vd_slice, val, &mut vd)?,
            1 => decode_vertex_layouts(vd_slice, val, &mut vd)?,
            _ => {}
        }
    }
    Ok(vd)
}

fn decode_color_attachment(
    entry: &[u8],
) -> Result<(usize, Option<ColorAttachmentDescriptor>), String> {
    let mut index: Option<usize> = None;
    let mut ca = ColorAttachmentDescriptor::new(PixelFormat::Invalid);
    for (tag, val) in parse_compact_property_list(entry, "colorAttachment")? {
        match tag {
            0 => {
                let idx = read_cpl_u32(val, "colorAttachment.index")? as usize;
                if idx >= 8 {
                    return Err(format!("colorAttachment index {idx} out of range 0..8"));
                }
                index = Some(idx);
            }
            1 => ca.pixel_format = read_cpl_enum(val, "colorAttachment.pixelFormat")?,
            2 => ca.blending_enabled = read_cpl_bool(val, "colorAttachment.blendingEnabled")?,
            3 => {
                ca.source_rgb_blend_factor =
                    read_cpl_enum(val, "colorAttachment.sourceRGBBlendFactor")?;
            }
            4 => {
                ca.destination_rgb_blend_factor =
                    read_cpl_enum(val, "colorAttachment.destinationRGBBlendFactor")?;
            }
            5 => ca.rgb_blend_operation = read_cpl_enum(val, "colorAttachment.rgbBlendOperation")?,
            6 => {
                ca.source_alpha_blend_factor =
                    read_cpl_enum(val, "colorAttachment.sourceAlphaBlendFactor")?;
            }
            7 => {
                ca.destination_alpha_blend_factor =
                    read_cpl_enum(val, "colorAttachment.destinationAlphaBlendFactor")?;
            }
            8 => {
                ca.alpha_blend_operation =
                    read_cpl_enum(val, "colorAttachment.alphaBlendOperation")?;
            }
            9 => ca.write_mask = read_cpl_enum(val, "colorAttachment.writeMask")?,
            _ => {}
        }
    }
    let idx = index.ok_or_else(|| "colorAttachment missing index (tag 0)".to_owned())?;
    Ok((idx, (ca.pixel_format != PixelFormat::Invalid).then_some(ca)))
}

fn decode_pipeline_buffers(
    list_buf: &[u8],
    field: &str,
) -> Result<BTreeMap<u32, Mutability>, String> {
    let mut out = BTreeMap::new();
    for entry in parse_object_list(list_buf, field)?.into_iter().flatten() {
        let mut index: Option<u32> = None;
        let mut mutability = Mutability::Default;
        for (tag, val) in parse_compact_property_list(entry, field)? {
            match tag {
                0 => index = Some(read_cpl_u32(val, &format!("{field}.index"))?),
                1 => mutability = read_cpl_enum(val, &format!("{field}.mutability"))?,
                _ => {}
            }
        }
        let idx = index.ok_or_else(|| format!("{field} entry missing index (tag 0)"))?;
        out.insert(idx, mutability);
    }
    Ok(out)
}

fn lookup_stage_function<'a>(
    functions: &'a BTreeMap<u32, HostedFunction>,
    fn_ref: u32,
    expected_stage: metal2vulkan::library::FunctionStage,
    field: &str,
) -> Result<&'a HostedFunction, String> {
    let hosted = functions
        .get(&fn_ref)
        .ok_or_else(|| format!("unknown {field} ref {fn_ref}"))?;
    if hosted.stage != expected_stage {
        return Err(format!(
            "{field} ref {fn_ref} ({}) has stage {:?}, expected {expected_stage:?}",
            hosted.name, hosted.stage
        ));
    }
    Ok(hosted)
}

fn apply_render_tessellation_tag(
    desc: &mut RenderPipelineDescriptor,
    tag: u8,
    val: &[u8],
) -> Result<(), String> {
    let tess = desc
        .tessellation
        .get_or_insert_with(TessellationDescriptor::default);
    match tag {
        12 => tess.partition_mode = read_cpl_enum(val, "tessellation.partitionMode")?,
        13 => {
            tess.max_tessellation_factor = read_cpl_u32(val, "tessellation.maxTessellationFactor")?;
        }
        14 => tess.factor_scale_enabled = read_cpl_bool(val, "tessellation.factorScaleEnabled")?,
        15 => tess.factor_format = read_cpl_enum(val, "tessellation.factorFormat")?,
        16 => {
            tess.control_point_index_type =
                read_cpl_enum(val, "tessellation.controlPointIndexType")?;
        }
        17 => tess.factor_step_function = read_cpl_enum(val, "tessellation.factorStepFunction")?,
        18 => tess.output_winding_order = read_cpl_enum(val, "tessellation.outputWindingOrder")?,
        _ => {}
    }
    Ok(())
}

fn apply_render_private_tag(
    desc: &mut RenderPipelineDescriptor,
    tag: u8,
    val: &[u8],
) -> Result<(), String> {
    match tag {
        45 => {
            desc.private.alpha_test_enabled =
                read_cpl_bool(val, "renderPipeline.alphaTestEnabled")?;
        }
        46 => {
            desc.private.alpha_test_function =
                read_cpl_u64(val, "renderPipeline.alphaTestFunction")?;
        }
        47 => {
            desc.private.logic_operation_enabled =
                read_cpl_bool(val, "renderPipeline.logicOperationEnabled")?;
        }
        48 => {
            let mask = read_cpl_u32(val, "renderPipeline.clipDistanceEnableMask")?;
            desc.private.clip_distance_enable_mask = u8::try_from(mask).map_err(|_| {
                format!("renderPipeline.clipDistanceEnableMask {mask} exceeds u8::MAX")
            })?;
        }
        49 => {
            desc.private.point_smooth_enabled =
                read_cpl_bool(val, "renderPipeline.pointSmoothEnabled")?;
        }
        50 => {
            desc.private.point_coord_lower_left =
                read_cpl_bool(val, "renderPipeline.pointCoordLowerLeft")?;
        }
        51 => {
            desc.private.point_size_output_vs =
                read_cpl_bool(val, "renderPipeline.pointSizeOutputVS")?;
        }
        52 => desc.private.two_side_enabled = read_cpl_bool(val, "renderPipeline.twoSideEnabled")?,
        53 => {
            desc.private.vertex_depth_compare_clamp_mask =
                read_cpl_u32(val, "renderPipeline.vertexDepthCompareClampMask")?;
        }
        54 => {
            desc.private.fragment_depth_compare_clamp_mask =
                read_cpl_u32(val, "renderPipeline.fragmentDepthCompareClampMask")?;
        }
        55 => desc.private.logic_operation = read_cpl_u64(val, "renderPipeline.logicOperation")?,
        56 => {
            desc.private.depth_stencil_write_disabled =
                read_cpl_bool(val, "renderPipeline.depthStencilWriteDisabled")?;
        }
        57 => {
            desc.private.needs_custom_border_color_samplers =
                read_cpl_bool(val, "renderPipeline.needsCustomBorderColorSamplers")?;
        }
        58 => {
            desc.private.explicit_visibility_group_id =
                read_cpl_u32(val, "renderPipeline.explicitVisibilityGroupID")?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_render_pipeline_tag(
    raw_cpl: &[u8],
    functions: &BTreeMap<u32, HostedFunction>,
    desc: &mut RenderPipelineDescriptor,
    label: &mut String,
    tag: u8,
    val: &[u8],
) -> Result<(), String> {
    match tag {
        0 => *label = read_cpl_cstr(raw_cpl, val, "renderPipeline.label")?,
        2 => {
            let frag_ref = read_cpl_u32(val, "renderPipeline.fragmentFunction")?;
            desc.fragment = if frag_ref == 0 {
                None
            } else {
                let frag_fn = lookup_stage_function(
                    functions,
                    frag_ref,
                    metal2vulkan::library::FunctionStage::Fragment,
                    "renderPipeline.fragmentFunction",
                )?;
                Some(StageSource::Function(FunctionDescriptor::new(
                    frag_fn.function.clone(),
                )))
            };
        }
        3 => {
            desc.vertex_descriptor =
                get_property_as_object(raw_cpl, val, "renderPipeline.vertexDescriptor")?
                    .map(decode_vertex_descriptor)
                    .transpose()?;
        }
        4 => desc.raster_sample_count = read_cpl_u32(val, "renderPipeline.sampleCount")?,
        5 => desc.alpha_to_coverage = read_cpl_bool(val, "renderPipeline.alphaToCoverageEnabled")?,
        6 => desc.alpha_to_one = read_cpl_bool(val, "renderPipeline.alphaToOneEnabled")?,
        7 => {
            desc.rasterization_enabled = read_cpl_bool(val, "renderPipeline.rasterizationEnabled")?;
        }
        8 => {
            if let Some(list_buf) =
                get_property_as_object(raw_cpl, val, "renderPipeline.colorAttachments")?
            {
                for entry in parse_object_list(list_buf, "renderPipeline.colorAttachments")?
                    .into_iter()
                    .flatten()
                {
                    let (idx, ca) = decode_color_attachment(entry)?;
                    if let Some(slot) = desc.color_attachments.get_mut(idx) {
                        *slot = ca;
                    }
                }
            }
        }
        9 => {
            let pf: PixelFormat = read_cpl_enum(val, "renderPipeline.depthAttachmentPixelFormat")?;
            desc.depth_format = (pf != PixelFormat::Invalid).then_some(pf);
        }
        10 => {
            let pf: PixelFormat =
                read_cpl_enum(val, "renderPipeline.stencilAttachmentPixelFormat")?;
            desc.stencil_format = (pf != PixelFormat::Invalid).then_some(pf);
        }
        11 => {
            desc.input_primitive_topology =
                read_cpl_enum(val, "renderPipeline.inputPrimitiveTopology")?;
        }
        12..=18 => apply_render_tessellation_tag(desc, tag, val)?,
        21 | 22 | 24..=30 => apply_render_pipeline_extra_tag(raw_cpl, desc, tag, val)?,
        45..=58 => apply_render_private_tag(desc, tag, val)?,
        _ => {}
    }
    Ok(())
}

fn apply_render_pipeline_extra_tag(
    raw_cpl: &[u8],
    desc: &mut RenderPipelineDescriptor,
    tag: u8,
    val: &[u8],
) -> Result<(), String> {
    match tag {
        21 => {
            if let Some(lb) = get_property_as_object(raw_cpl, val, "renderPipeline.vertexBuffers")?
            {
                desc.vertex_buffers = decode_pipeline_buffers(lb, "renderPipeline.vertexBuffers")?;
            }
        }
        22 => {
            if let Some(lb) =
                get_property_as_object(raw_cpl, val, "renderPipeline.fragmentBuffers")?
            {
                desc.fragment_buffers =
                    decode_pipeline_buffers(lb, "renderPipeline.fragmentBuffers")?;
            }
        }
        24 => {
            desc.private.vertex_amplification_mode =
                read_cpl_u64(val, "renderPipeline.vertexAmplificationMode")?;
        }
        25 => {
            desc.support_indirect_command_buffers =
                read_cpl_bool(val, "renderPipeline.supportIndirectCommandBuffers")?;
        }
        26 => {
            desc.max_vertex_amplification_count =
                read_cpl_u32(val, "renderPipeline.maxVertexAmplificationCount")?;
        }
        27 => desc.private.sample_coverage = read_cpl_f32(val, "renderPipeline.sampleCoverage")?,
        28 => desc.private.sample_mask = read_cpl_u64(val, "renderPipeline.sampleMask")?,
        30 => {
            let raw = read_cpl_u64(val, "renderPipeline.textureWriteRoundingMode")?;
            desc.texture_write_rounding_mode = TextureWriteRoundingMode::from_raw(raw)
                .map_err(|e| format!("invalid renderPipeline.textureWriteRoundingMode: {e}"))?;
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn decode_render_pipeline_descriptor(
    raw_cpl: &[u8],
    functions: &BTreeMap<u32, HostedFunction>,
) -> Result<(RenderPipelineDescriptor, String), String> {
    let props = parse_compact_property_list(raw_cpl, "renderPipeline")?;
    let vert_val = props
        .iter()
        .rfind(|&&(tag, _)| tag == 1)
        .map(|&(_, val)| val)
        .ok_or_else(|| "renderPipeline missing vertexFunction (tag 1)".to_owned())?;
    let vert_ref = read_cpl_u32(vert_val, "renderPipeline.vertexFunction")?;
    if vert_ref == 0 {
        return Err("renderPipeline has null vertexFunction ref 0".to_owned());
    }
    let vert_fn = lookup_stage_function(
        functions,
        vert_ref,
        metal2vulkan::library::FunctionStage::Vertex,
        "renderPipeline.vertexFunction",
    )?;
    let mut desc = RenderPipelineDescriptor::new(StageSource::Function(FunctionDescriptor::new(
        vert_fn.function.clone(),
    )));
    let mut label = String::new();
    for (tag, val) in props {
        apply_render_pipeline_tag(raw_cpl, functions, &mut desc, &mut label, tag, val)?;
    }
    Ok((desc, label))
}

pub(crate) fn decode_compute_pipeline_descriptor(
    raw_cpl: &[u8],
    functions: &BTreeMap<u32, HostedFunction>,
) -> Result<(ComputePipelineDescriptor, String), String> {
    let props = parse_compact_property_list(raw_cpl, "computePipeline")?;
    let fn_val = props
        .iter()
        .rfind(|&&(tag, _)| tag == 0)
        .map(|&(_, val)| val)
        .ok_or_else(|| "computePipeline missing computeFunction (tag 0)".to_owned())?;
    let fn_ref = read_cpl_u32(fn_val, "computePipeline.computeFunction")?;
    if fn_ref == 0 {
        return Err("computePipeline has null computeFunction ref 0".to_owned());
    }
    let kernel_fn = lookup_stage_function(
        functions,
        fn_ref,
        metal2vulkan::library::FunctionStage::Kernel,
        "computePipeline.computeFunction",
    )?;
    let mut desc = ComputePipelineDescriptor::new(StageSource::Function(FunctionDescriptor::new(
        kernel_fn.function.clone(),
    )));
    let mut label = String::new();
    for (tag, val) in props {
        apply_compute_pipeline_tag(raw_cpl, &mut desc, &mut label, tag, val)?;
    }
    Ok((desc, label))
}

fn apply_compute_pipeline_tag(
    raw_cpl: &[u8],
    desc: &mut ComputePipelineDescriptor,
    label: &mut String,
    tag: u8,
    val: &[u8],
) -> Result<(), String> {
    match tag {
        1 => {
            desc.threadgroup_size_is_multiple_of_execution_width = read_cpl_bool(
                val,
                "computePipeline.threadGroupSizeIsMultipleOfThreadExecutionWidth",
            )?;
        }
        2 => *label = read_cpl_cstr(raw_cpl, val, "computePipeline.label")?,
        3 => {
            if get_property_as_object(raw_cpl, val, "computePipeline.stageInputDescriptor")?
                .is_some()
            {
                return Err("computePipeline.stageInputDescriptor is not yet supported".to_owned());
            }
        }
        6 => {
            if let Some(lb) = get_property_as_object(raw_cpl, val, "computePipeline.buffers")? {
                desc.buffers = decode_pipeline_buffers(lb, "computePipeline.buffers")?;
            }
        }
        7 => {
            desc.support_indirect_command_buffers =
                read_cpl_bool(val, "computePipeline.supportIndirectCommandBuffers")?;
        }
        8 => {
            let raw_max = read_cpl_u64(val, "computePipeline.maxTotalThreadsPerThreadgroup")?;
            desc.max_total_threads_per_threadgroup = (raw_max != 0)
                .then(|| u64_to_u32(raw_max, "computePipeline.maxTotalThreadsPerThreadgroup"))
                .transpose()?;
        }
        12 => {
            desc.needs_custom_border_color_samplers =
                read_cpl_bool(val, "computePipeline.needsCustomBorderColorSamplers")?;
        }
        _ => {}
    }
    Ok(())
}
