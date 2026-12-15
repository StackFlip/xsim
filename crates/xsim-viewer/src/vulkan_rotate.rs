//! Pure `ash` Vulkan graphics pipeline and SPIR-V shaders for GPU-side 0 deg/90 deg/180 deg/270 deg rotation.

use ash::{Device, vk};

use crate::config::ViewportRect;
use crate::rotate::Rotation;

const SPV_MAGIC: u32 = 0x0723_0203;
const SPV_VERSION_1_0: u32 = 0x0001_0000;
const SPV_OP_CAPABILITY: u16 = 17;
const SPV_OP_MEMORY_MODEL: u16 = 14;
const SPV_OP_ENTRY_POINT: u16 = 15;
const SPV_OP_EXECUTION_MODE: u16 = 16;
const SPV_OP_TYPE_VOID: u16 = 19;
const SPV_OP_TYPE_INT: u16 = 21;
const SPV_OP_TYPE_FLOAT: u16 = 22;
const SPV_OP_TYPE_VECTOR: u16 = 23;
const SPV_OP_TYPE_IMAGE: u16 = 25;
const SPV_OP_TYPE_SAMPLED_IMAGE: u16 = 27;
const SPV_OP_TYPE_STRUCT: u16 = 30;
const SPV_OP_TYPE_POINTER: u16 = 32;
const SPV_OP_TYPE_FUNCTION: u16 = 33;
const SPV_OP_CONSTANT: u16 = 43;
const SPV_OP_FUNCTION: u16 = 54;
const SPV_OP_FUNCTION_END: u16 = 56;
const SPV_OP_VARIABLE: u16 = 59;
const SPV_OP_LOAD: u16 = 61;
const SPV_OP_STORE: u16 = 62;
const SPV_OP_ACCESS_CHAIN: u16 = 65;
const SPV_OP_DECORATE: u16 = 71;
const SPV_OP_MEMBER_DECORATE: u16 = 72;
const SPV_OP_COMPOSITE_CONSTRUCT: u16 = 80;
const SPV_OP_COMPOSITE_EXTRACT: u16 = 81;
const SPV_OP_IMAGE_SAMPLE_IMPLICIT_LOD: u16 = 87;
const SPV_OP_CONVERT_UTOF: u16 = 112;
const SPV_OP_FADD: u16 = 129;
const SPV_OP_FSUB: u16 = 131;
const SPV_OP_FMUL: u16 = 133;
const SPV_OP_SHIFT_RIGHT_LOGICAL: u16 = 194;
const SPV_OP_BITWISE_AND: u16 = 199;
const SPV_OP_LABEL: u16 = 248;
const SPV_OP_RETURN: u16 = 253;

const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_INPUT: u32 = 1;
const SC_OUTPUT: u32 = 3;
const SC_PUSH_CONSTANT: u32 = 9;

/// Map orientation to 2x2 UV rotation matrix `[m00, m01, m10, m11]` around `(0.5, 0.5)`.
#[must_use]
pub(crate) const fn rotation_uv_matrix(rotation: Rotation) -> [f32; 4] {
    match rotation {
        Rotation::Portrait0 => [1.0, 0.0, 0.0, 1.0],
        Rotation::LandscapeRight90 => [0.0, 1.0, -1.0, 0.0],
        Rotation::PortraitUpsideDown180 => [-1.0, 0.0, 0.0, -1.0],
        Rotation::LandscapeLeft270 => [0.0, -1.0, 1.0, 0.0],
    }
}

struct SpvEmitter {
    next_id: u32,
    annotations: Vec<u32>,
    types_globals: Vec<u32>,
    functions: Vec<u32>,
}

impl SpvEmitter {
    const fn new() -> Self {
        Self {
            next_id: 1,
            annotations: Vec::new(),
            types_globals: Vec::new(),
            functions: Vec::new(),
        }
    }

    const fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn emit_into(buf: &mut Vec<u32>, op: u16, operands: &[u32]) {
        let word_count = u32::try_from(operands.len() + 1).unwrap_or(1);
        buf.push((word_count << 16) | u32::from(op));
        buf.extend_from_slice(operands);
    }

    fn decorate(&mut self, target: u32, deco: u32, args: &[u32]) {
        let mut ops = Vec::with_capacity(2 + args.len());
        ops.push(target);
        ops.push(deco);
        ops.extend_from_slice(args);
        Self::emit_into(&mut self.annotations, SPV_OP_DECORATE, &ops);
    }

    fn member_decorate_offset(&mut self, struct_ty: u32, member: u32, offset: u32) {
        Self::emit_into(
            &mut self.annotations,
            SPV_OP_MEMBER_DECORATE,
            &[struct_ty, member, 35, offset],
        );
    }

    fn type_void(&mut self) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(&mut self.types_globals, SPV_OP_TYPE_VOID, &[id]);
        id
    }

    fn type_fn(&mut self, ret: u32) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(&mut self.types_globals, SPV_OP_TYPE_FUNCTION, &[id, ret]);
        id
    }

    fn type_u32(&mut self) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(&mut self.types_globals, SPV_OP_TYPE_INT, &[id, 32, 0]);
        id
    }

    fn type_f32(&mut self) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(&mut self.types_globals, SPV_OP_TYPE_FLOAT, &[id, 32]);
        id
    }

    fn type_vec(&mut self, comp: u32, len: u32) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(
            &mut self.types_globals,
            SPV_OP_TYPE_VECTOR,
            &[id, comp, len],
        );
        id
    }

    fn type_ptr(&mut self, sc: u32, pointee: u32) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(
            &mut self.types_globals,
            SPV_OP_TYPE_POINTER,
            &[id, sc, pointee],
        );
        id
    }

    fn const_u32(&mut self, ty: u32, val: u32) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(&mut self.types_globals, SPV_OP_CONSTANT, &[ty, id, val]);
        id
    }

    fn const_f32(&mut self, ty: u32, val: f32) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(
            &mut self.types_globals,
            SPV_OP_CONSTANT,
            &[ty, id, val.to_bits()],
        );
        id
    }

    fn global_var(&mut self, ptr_ty: u32, sc: u32) -> u32 {
        let id = self.alloc_id();
        Self::emit_into(&mut self.types_globals, SPV_OP_VARIABLE, &[ptr_ty, id, sc]);
        id
    }

    fn fn_op(&mut self, op: u16, res_ty: u32, args: &[u32]) -> u32 {
        let id = self.alloc_id();
        let mut ops = Vec::with_capacity(2 + args.len());
        ops.push(res_ty);
        ops.push(id);
        ops.extend_from_slice(args);
        Self::emit_into(&mut self.functions, op, &ops);
        id
    }

    fn finish(
        self,
        exec_model: u32,
        entry_id: u32,
        exec_mode: Option<u32>,
        iface: &[u32],
    ) -> Vec<u32> {
        let mut words = Vec::new();
        words.extend_from_slice(&[SPV_MAGIC, SPV_VERSION_1_0, 0, self.next_id, 0]);
        Self::emit_into(&mut words, SPV_OP_CAPABILITY, &[1]);
        Self::emit_into(&mut words, SPV_OP_MEMORY_MODEL, &[0, 1]);
        let mut ep = Vec::with_capacity(4 + iface.len());
        ep.push(exec_model);
        ep.push(entry_id);
        ep.push(0x6e69_616d);
        ep.push(0);
        ep.extend_from_slice(iface);
        Self::emit_into(&mut words, SPV_OP_ENTRY_POINT, &ep);
        if let Some(mode) = exec_mode {
            Self::emit_into(&mut words, SPV_OP_EXECUTION_MODE, &[entry_id, mode]);
        }
        words.extend_from_slice(&self.annotations);
        words.extend_from_slice(&self.types_globals);
        words.extend_from_slice(&self.functions);
        words
    }
}

struct VertTypes {
    void_ty: u32,
    fn_ty: u32,
    u32_ty: u32,
    f32_ty: u32,
    v2_ty: u32,
    v4_ty: u32,
    ptr_pc_v4: u32,
    vtx_idx_var: u32,
    pos_var: u32,
    uv_var: u32,
    pc_var: u32,
    idx_zero: u32,
    mask_one: u32,
    f_zero: u32,
    f_half: u32,
    f_one: u32,
    f_two: u32,
}

fn declare_vert_types(e: &mut SpvEmitter) -> VertTypes {
    let void_ty = e.type_void();
    let fn_ty = e.type_fn(void_ty);
    let u32_ty = e.type_u32();
    let f32_ty = e.type_f32();
    let v2_ty = e.type_vec(f32_ty, 2);
    let v4_ty = e.type_vec(f32_ty, 4);
    let pc_struct_ty = e.alloc_id();
    SpvEmitter::emit_into(
        &mut e.types_globals,
        SPV_OP_TYPE_STRUCT,
        &[pc_struct_ty, v4_ty],
    );
    e.decorate(pc_struct_ty, 2, &[]);
    e.member_decorate_offset(pc_struct_ty, 0, 0);
    let ptr_in_u32 = e.type_ptr(SC_INPUT, u32_ty);
    let ptr_out_v4 = e.type_ptr(SC_OUTPUT, v4_ty);
    let ptr_out_v2 = e.type_ptr(SC_OUTPUT, v2_ty);
    let ptr_pc_struct = e.type_ptr(SC_PUSH_CONSTANT, pc_struct_ty);
    let ptr_pc_v4 = e.type_ptr(SC_PUSH_CONSTANT, v4_ty);
    let idx_zero = e.const_u32(u32_ty, 0);
    let mask_one = e.const_u32(u32_ty, 1);
    let f_zero = e.const_f32(f32_ty, 0.0);
    let f_half = e.const_f32(f32_ty, 0.5);
    let f_one = e.const_f32(f32_ty, 1.0);
    let f_two = e.const_f32(f32_ty, 2.0);
    let vtx_idx_var = e.global_var(ptr_in_u32, SC_INPUT);
    let pos_var = e.global_var(ptr_out_v4, SC_OUTPUT);
    let uv_var = e.global_var(ptr_out_v2, SC_OUTPUT);
    let pc_var = e.global_var(ptr_pc_struct, SC_PUSH_CONSTANT);
    e.decorate(vtx_idx_var, 11, &[42]);
    e.decorate(pos_var, 11, &[0]);
    e.decorate(uv_var, 30, &[0]);
    VertTypes {
        void_ty,
        fn_ty,
        u32_ty,
        f32_ty,
        v2_ty,
        v4_ty,
        ptr_pc_v4,
        vtx_idx_var,
        pos_var,
        uv_var,
        pc_var,
        idx_zero,
        mask_one,
        f_zero,
        f_half,
        f_one,
        f_two,
    }
}

fn emit_uv_dot(e: &mut SpvEmitter, t: &VertTypes, a: u32, dx: u32, b: u32, dy: u32) -> u32 {
    let ta = e.fn_op(SPV_OP_FMUL, t.f32_ty, &[a, dx]);
    let tb = e.fn_op(SPV_OP_FMUL, t.f32_ty, &[b, dy]);
    let sum = e.fn_op(SPV_OP_FADD, t.f32_ty, &[ta, tb]);
    e.fn_op(SPV_OP_FADD, t.f32_ty, &[sum, t.f_half])
}

fn emit_vert_body(e: &mut SpvEmitter, t: &VertTypes, main_id: u32) {
    let lbl = e.alloc_id();
    SpvEmitter::emit_into(
        &mut e.functions,
        SPV_OP_FUNCTION,
        &[t.void_ty, main_id, 0, t.fn_ty],
    );
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_LABEL, &[lbl]);
    let vid = e.fn_op(SPV_OP_LOAD, t.u32_ty, &[t.vtx_idx_var]);
    let bit0 = e.fn_op(SPV_OP_BITWISE_AND, t.u32_ty, &[vid, t.mask_one]);
    let bit1 = e.fn_op(SPV_OP_SHIFT_RIGHT_LOGICAL, t.u32_ty, &[vid, t.mask_one]);
    let f0 = e.fn_op(SPV_OP_CONVERT_UTOF, t.f32_ty, &[bit0]);
    let f1 = e.fn_op(SPV_OP_CONVERT_UTOF, t.f32_ty, &[bit1]);
    let u = e.fn_op(SPV_OP_FMUL, t.f32_ty, &[f0, t.f_two]);
    let v = e.fn_op(SPV_OP_FMUL, t.f32_ty, &[f1, t.f_two]);
    let u2 = e.fn_op(SPV_OP_FMUL, t.f32_ty, &[u, t.f_two]);
    let v2 = e.fn_op(SPV_OP_FMUL, t.f32_ty, &[v, t.f_two]);
    let px = e.fn_op(SPV_OP_FSUB, t.f32_ty, &[u2, t.f_one]);
    let py = e.fn_op(SPV_OP_FSUB, t.f32_ty, &[v2, t.f_one]);
    let pos = e.fn_op(
        SPV_OP_COMPOSITE_CONSTRUCT,
        t.v4_ty,
        &[px, py, t.f_zero, t.f_one],
    );
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_STORE, &[t.pos_var, pos]);
    let dx = e.fn_op(SPV_OP_FSUB, t.f32_ty, &[u, t.f_half]);
    let dy = e.fn_op(SPV_OP_FSUB, t.f32_ty, &[v, t.f_half]);
    let pc_ptr = e.fn_op(SPV_OP_ACCESS_CHAIN, t.ptr_pc_v4, &[t.pc_var, t.idx_zero]);
    let mat = e.fn_op(SPV_OP_LOAD, t.v4_ty, &[pc_ptr]);
    let m00 = e.fn_op(SPV_OP_COMPOSITE_EXTRACT, t.f32_ty, &[mat, 0]);
    let m01 = e.fn_op(SPV_OP_COMPOSITE_EXTRACT, t.f32_ty, &[mat, 1]);
    let m10 = e.fn_op(SPV_OP_COMPOSITE_EXTRACT, t.f32_ty, &[mat, 2]);
    let m11 = e.fn_op(SPV_OP_COMPOSITE_EXTRACT, t.f32_ty, &[mat, 3]);
    let ux = emit_uv_dot(e, t, m00, dx, m01, dy);
    let vy = emit_uv_dot(e, t, m10, dx, m11, dy);
    let uv = e.fn_op(SPV_OP_COMPOSITE_CONSTRUCT, t.v2_ty, &[ux, vy]);
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_STORE, &[t.uv_var, uv]);
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_RETURN, &[]);
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_FUNCTION_END, &[]);
}

fn build_fullscreen_rotate_vert_spv() -> Vec<u32> {
    let mut e = SpvEmitter::new();
    let main_id = e.alloc_id();
    let t = declare_vert_types(&mut e);
    emit_vert_body(&mut e, &t, main_id);
    e.finish(0, main_id, None, &[t.vtx_idx_var, t.pos_var, t.uv_var])
}

fn build_textured_quad_frag_spv() -> Vec<u32> {
    let mut e = SpvEmitter::new();
    let main_id = e.alloc_id();
    let void_ty = e.type_void();
    let fn_ty = e.type_fn(void_ty);
    let f32_ty = e.type_f32();
    let v2_ty = e.type_vec(f32_ty, 2);
    let v4_ty = e.type_vec(f32_ty, 4);
    let img_ty = e.alloc_id();
    SpvEmitter::emit_into(
        &mut e.types_globals,
        SPV_OP_TYPE_IMAGE,
        &[img_ty, f32_ty, 1, 0, 0, 0, 1, 0],
    );
    let simg_ty = e.alloc_id();
    SpvEmitter::emit_into(
        &mut e.types_globals,
        SPV_OP_TYPE_SAMPLED_IMAGE,
        &[simg_ty, img_ty],
    );
    let ptr_in_v2 = e.type_ptr(SC_INPUT, v2_ty);
    let ptr_out_v4 = e.type_ptr(SC_OUTPUT, v4_ty);
    let ptr_uc_simg = e.type_ptr(SC_UNIFORM_CONSTANT, simg_ty);
    let uv_in = e.global_var(ptr_in_v2, SC_INPUT);
    let col_out = e.global_var(ptr_out_v4, SC_OUTPUT);
    let samp_var = e.global_var(ptr_uc_simg, SC_UNIFORM_CONSTANT);
    e.decorate(uv_in, 30, &[0]);
    e.decorate(col_out, 30, &[0]);
    e.decorate(samp_var, 34, &[0]);
    e.decorate(samp_var, 33, &[0]);

    let lbl = e.alloc_id();
    SpvEmitter::emit_into(
        &mut e.functions,
        SPV_OP_FUNCTION,
        &[void_ty, main_id, 0, fn_ty],
    );
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_LABEL, &[lbl]);
    let uv = e.fn_op(SPV_OP_LOAD, v2_ty, &[uv_in]);
    let simg = e.fn_op(SPV_OP_LOAD, simg_ty, &[samp_var]);
    let sampled = e.fn_op(SPV_OP_IMAGE_SAMPLE_IMPLICIT_LOD, v4_ty, &[simg, uv]);
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_STORE, &[col_out, sampled]);
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_RETURN, &[]);
    SpvEmitter::emit_into(&mut e.functions, SPV_OP_FUNCTION_END, &[]);
    e.finish(4, main_id, Some(7), &[uv_in, col_out])
}

struct TargetFbSet {
    format: vk::Format,
    extent: vk::Extent2D,
    views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
}

/// Persistent Vulkan graphics pipeline + descriptor pool rendering 0 deg/90 deg/180 deg/270 deg rotated quads.
#[derive(Default)]
pub(crate) struct VulkanRotatePass {
    sampler: vk::Sampler,
    desc_set_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    desc_sets: [vk::DescriptorSet; 2],
    pipeline_layout: vk::PipelineLayout,
    vert_shader: vk::ShaderModule,
    frag_shader: vk::ShaderModule,
    render_pass: vk::RenderPass,
    pipeline: vk::Pipeline,
    target_format: vk::Format,
    src_views: [Option<(vk::Image, vk::Format, vk::ImageView)>; 2],
    fb_set: Option<TargetFbSet>,
}

impl VulkanRotatePass {
    /// Allocate shaders, sampler, descriptors, render pass, and graphics pipeline for `target_format`.
    pub(crate) fn new(device: &Device, target_format: vk::Format) -> Result<Self, String> {
        // Vulkan destruction accepts null handles for resources not yet allocated.
        let mut pass = Self::default();
        pass.initialize(device, target_format)
            .inspect_err(|_| pass.destroy(device))?;
        Ok(pass)
    }

    fn initialize(&mut self, device: &Device, target_format: vk::Format) -> Result<(), String> {
        self.sampler = create_linear_sampler(device)?;
        self.desc_set_layout = create_desc_set_layout(device)?;
        self.desc_pool = create_desc_pool(device)?;
        self.desc_sets = alloc_desc_sets(device, self.desc_pool, self.desc_set_layout)?;
        self.pipeline_layout = create_pipeline_layout(device, self.desc_set_layout)?;
        self.vert_shader = create_shader_module(device, &build_fullscreen_rotate_vert_spv())?;
        self.frag_shader = create_shader_module(device, &build_textured_quad_frag_spv())?;
        self.render_pass = create_render_pass(device, target_format)?;
        self.pipeline = create_graphics_pipeline(
            device,
            self.render_pass,
            self.pipeline_layout,
            self.vert_shader,
            self.frag_shader,
        )?;
        self.target_format = target_format;
        Ok(())
    }

    /// Destroy cached framebuffers and source views (call only after `device_wait_idle`).
    pub(crate) fn invalidate_targets(&mut self, device: &Device) {
        for source in &mut self.src_views {
            if let Some((_, _, view)) = source.take() {
                destroy_image_view(device, view);
            }
        }
        if let Some(fbs) = self.fb_set.take() {
            destroy_fb_set(device, &fbs);
        }
    }

    /// Release just the source protected by the completed slot fence.
    pub(crate) fn invalidate_source(&mut self, device: &Device, slot: usize) {
        if let Some((_, _, view)) = self.src_views.get_mut(slot).and_then(Option::take) {
            destroy_image_view(device, view);
        }
    }

    fn ensure_format_pipeline(
        &mut self,
        device: &Device,
        target_format: vk::Format,
    ) -> Result<(), String> {
        if self.target_format == target_format {
            return Ok(());
        }
        self.invalidate_targets(device);
        let new_rp = create_render_pass(device, target_format)?;
        let new_pipe = create_graphics_pipeline(
            device,
            new_rp,
            self.pipeline_layout,
            self.vert_shader,
            self.frag_shader,
        )
        .inspect_err(|_| destroy_render_pass(device, new_rp))?;
        destroy_pipeline(device, self.pipeline);
        destroy_render_pass(device, self.render_pass);
        self.render_pass = new_rp;
        self.pipeline = new_pipe;
        self.target_format = target_format;
        Ok(())
    }

    /// Format changes invalidate both caches, so resolve the framebuffer first.
    pub(crate) fn prepare_views(
        &mut self,
        device: &Device,
        target_format: vk::Format,
        extent: vk::Extent2D,
        images: &[vk::Image],
        img_idx: usize,
        source: (usize, vk::Image, vk::Format),
    ) -> Result<(vk::Framebuffer, vk::ImageView), String> {
        let fb = self.ensure_framebuffer(device, target_format, extent, images, img_idx)?;
        let view = self.ensure_source_view(device, source.0, source.1, source.2)?;
        Ok((fb, view))
    }

    /// Ensure cached `ImageView` for source `staging_img` matches `(src_img, src_fmt)`.
    fn ensure_source_view(
        &mut self,
        device: &Device,
        slot: usize,
        src_img: vk::Image,
        src_fmt: vk::Format,
    ) -> Result<vk::ImageView, String> {
        // The caller waited only for this slot. The other view may still be sampled.
        let source = self
            .src_views
            .get_mut(slot)
            .ok_or_else(|| format!("invalid source slot {slot}"))?;
        if let Some((img, fmt, view)) = *source
            && img == src_img
            && fmt == src_fmt
        {
            return Ok(view);
        }
        if let Some((_, _, old_view)) = source.take() {
            destroy_image_view(device, old_view);
        }
        let view = create_2d_image_view(device, src_img, src_fmt)?;
        *source = Some((src_img, src_fmt, view));
        Ok(view)
    }

    /// Ensure cached `Framebuffer` for `(target_format, extent, images[img_idx])`.
    fn ensure_framebuffer(
        &mut self,
        device: &Device,
        target_format: vk::Format,
        extent: vk::Extent2D,
        images: &[vk::Image],
        img_idx: usize,
    ) -> Result<vk::Framebuffer, String> {
        self.ensure_format_pipeline(device, target_format)?;
        let need_rebuild = self.fb_set.as_ref().is_none_or(|fbs| {
            fbs.format != target_format
                || fbs.extent != extent
                || fbs.framebuffers.len() != images.len()
        });
        if need_rebuild {
            if let Some(old) = self.fb_set.take() {
                destroy_fb_set(device, &old);
            }
            let built = build_fb_set(device, self.render_pass, target_format, extent, images)?;
            self.fb_set = Some(built);
        }
        self.fb_set
            .as_ref()
            .and_then(|fbs| fbs.framebuffers.get(img_idx).copied())
            .ok_or_else(|| format!("framebuffer index {img_idx} out of bounds"))
    }

    /// Update per-slot descriptor set and record the rotated quad render pass into `cmd`.
    #[expect(
        clippy::too_many_arguments,
        reason = "command buffer recording requires slot, views, target fb, extent, viewport, and rotation"
    )]
    pub(crate) fn record_rotated_draw(
        &self,
        device: &Device,
        cmd: vk::CommandBuffer,
        slot: usize,
        src_view: vk::ImageView,
        fb: vk::Framebuffer,
        extent: vk::Extent2D,
        rect: ViewportRect,
        rotation: Rotation,
    ) -> Result<(), String> {
        let desc_set = self
            .desc_sets
            .get(slot % self.desc_sets.len())
            .copied()
            .ok_or_else(|| "missing rotation descriptor set".to_owned())?;
        update_descriptor_set(device, desc_set, self.sampler, src_view);
        let clear = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            },
        }];
        let rp_begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.render_pass)
            .framebuffer(fb)
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent,
            })
            .clear_values(&clear);
        cmd_begin_render_pass(device, cmd, &rp_begin);
        cmd_bind_pipeline(device, cmd, self.pipeline);
        cmd_bind_desc_set(device, cmd, self.pipeline_layout, desc_set);
        cmd_set_viewport_scissor(device, cmd, rect);
        let mat = rotation_uv_matrix(rotation);
        let pc_bytes = matrix_to_le_bytes(mat);
        cmd_push_constants(device, cmd, self.pipeline_layout, &pc_bytes);
        if rect.width > 0 && rect.height > 0 {
            cmd_draw_fullscreen_tri(device, cmd);
        }
        cmd_end_render_pass(device, cmd);
        Ok(())
    }

    /// Release all Vulkan handles owned by this pass.
    pub(crate) fn destroy(&mut self, device: &Device) {
        self.invalidate_targets(device);
        destroy_pipeline(device, self.pipeline);
        destroy_render_pass(device, self.render_pass);
        destroy_shader_module(device, self.frag_shader);
        destroy_shader_module(device, self.vert_shader);
        destroy_pipeline_layout(device, self.pipeline_layout);
        destroy_descriptor_pool(device, self.desc_pool);
        destroy_descriptor_set_layout(device, self.desc_set_layout);
        destroy_sampler(device, self.sampler);
    }
}

const fn matrix_to_le_bytes(m: [f32; 4]) -> [u8; 16] {
    let [a0, a1, a2, a3] = m[0].to_le_bytes();
    let [b0, b1, b2, b3] = m[1].to_le_bytes();
    let [c0, c1, c2, c3] = m[2].to_le_bytes();
    let [d0, d1, d2, d3] = m[3].to_le_bytes();
    [
        a0, a1, a2, a3, b0, b1, b2, b3, c0, c1, c2, c3, d0, d1, d2, d3,
    ]
}

fn create_linear_sampler(device: &Device) -> Result<vk::Sampler, String> {
    let info = vk::SamplerCreateInfo::default()
        .mag_filter(vk::Filter::LINEAR)
        .min_filter(vk::Filter::LINEAR)
        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .max_anisotropy(1.0);
    // SAFETY: `device` is alive and `info` has static sampler configuration.
    unsafe { device.create_sampler(&info, None) }.map_err(|e| format!("create_sampler failed: {e}"))
}

fn create_desc_set_layout(device: &Device) -> Result<vk::DescriptorSetLayout, String> {
    let bindings = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: `device` is alive and `bindings` outlive the call.
    unsafe { device.create_descriptor_set_layout(&info, None) }
        .map_err(|e| format!("create_descriptor_set_layout failed: {e}"))
}

fn create_desc_pool(device: &Device) -> Result<vk::DescriptorPool, String> {
    let sizes = [vk::DescriptorPoolSize {
        ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
        descriptor_count: 2,
    }];
    let info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(2)
        .pool_sizes(&sizes);
    // SAFETY: `device` is alive and `sizes` outlive the call.
    unsafe { device.create_descriptor_pool(&info, None) }
        .map_err(|e| format!("create_descriptor_pool failed: {e}"))
}

fn alloc_desc_sets(
    device: &Device,
    pool: vk::DescriptorPool,
    layout: vk::DescriptorSetLayout,
) -> Result<[vk::DescriptorSet; 2], String> {
    let layouts = [layout, layout];
    let info = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(pool)
        .set_layouts(&layouts);
    // SAFETY: `pool` was created with capacity 2 and matching descriptor type.
    let sets = unsafe { device.allocate_descriptor_sets(&info) }
        .map_err(|e| format!("allocate_descriptor_sets failed: {e}"))?;
    let s0 = *sets
        .first()
        .ok_or_else(|| "missing descriptor set 0".to_owned())?;
    let s1 = *sets
        .get(1)
        .ok_or_else(|| "missing descriptor set 1".to_owned())?;
    Ok([s0, s1])
}

fn create_pipeline_layout(
    device: &Device,
    desc_set_layout: vk::DescriptorSetLayout,
) -> Result<vk::PipelineLayout, String> {
    let set_layouts = [desc_set_layout];
    let push_ranges = [vk::PushConstantRange {
        stage_flags: vk::ShaderStageFlags::VERTEX,
        offset: 0,
        size: 16,
    }];
    let info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(&set_layouts)
        .push_constant_ranges(&push_ranges);
    // SAFETY: `device` and `desc_set_layout` are valid across the call.
    unsafe { device.create_pipeline_layout(&info, None) }
        .map_err(|e| format!("create_pipeline_layout failed: {e}"))
}

fn create_shader_module(device: &Device, code: &[u32]) -> Result<vk::ShaderModule, String> {
    let info = vk::ShaderModuleCreateInfo::default().code(code);
    // SAFETY: `code` contains valid aligned 32-bit SPIR-V words outliving `create_shader_module`.
    unsafe { device.create_shader_module(&info, None) }
        .map_err(|e| format!("create_shader_module failed: {e}"))
}

fn create_render_pass(device: &Device, format: vk::Format) -> Result<vk::RenderPass, String> {
    let attachments = [vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let color_ref = [vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let subpass = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_ref)];
    let dep = [vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::BOTTOM_OF_PIPE)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
    let info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpass)
        .dependencies(&dep);
    // SAFETY: `device` is alive and render-pass descriptors outlive the call.
    unsafe { device.create_render_pass(&info, None) }
        .map_err(|e| format!("create_render_pass failed: {e}"))
}

fn create_graphics_pipeline(
    device: &Device,
    render_pass: vk::RenderPass,
    layout: vk::PipelineLayout,
    vert: vk::ShaderModule,
    frag: vk::ShaderModule,
) -> Result<vk::Pipeline, String> {
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vert)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(frag)
            .name(c"main"),
    ];
    let vtx_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_asm = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let msaa = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_att = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let info = [vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vtx_input)
        .input_assembly_state(&input_asm)
        .viewport_state(&viewport_state)
        .rasterization_state(&raster)
        .multisample_state(&msaa)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .render_pass(render_pass)
        .subpass(0)];
    // SAFETY: `render_pass`, `layout`, and shader modules belong to `device`.
    let pipes = unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &info, None) }
        .map_err(|(partial, e)| {
            for pipeline in partial {
                destroy_pipeline(device, pipeline);
            }
            format!("create_graphics_pipelines failed: {e}")
        })?;
    pipes
        .into_iter()
        .next()
        .ok_or_else(|| "create_graphics_pipelines returned empty vec".to_owned())
}

fn create_2d_image_view(
    device: &Device,
    image: vk::Image,
    format: vk::Format,
) -> Result<vk::ImageView, String> {
    let info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(
            vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .base_mip_level(0)
                .level_count(1)
                .base_array_layer(0)
                .layer_count(1),
        );
    // SAFETY: `image` is live on `device` with matching `format`.
    unsafe { device.create_image_view(&info, None) }
        .map_err(|e| format!("create_image_view failed: {e}"))
}

fn build_fb_set(
    device: &Device,
    render_pass: vk::RenderPass,
    format: vk::Format,
    extent: vk::Extent2D,
    images: &[vk::Image],
) -> Result<TargetFbSet, String> {
    let mut views = Vec::with_capacity(images.len());
    let mut framebuffers = Vec::with_capacity(images.len());
    for &img in images {
        let view = match create_2d_image_view(device, img, format) {
            Ok(v) => v,
            Err(e) => {
                destroy_fb_vecs(device, &views, &framebuffers);
                return Err(e);
            }
        };
        views.push(view);
        let atts = [view];
        let fb_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&atts)
            .width(extent.width.max(1))
            .height(extent.height.max(1))
            .layers(1);
        // SAFETY: `render_pass` and `view` are compatible on `device`.
        let fb = match unsafe { device.create_framebuffer(&fb_info, None) } {
            Ok(f) => f,
            Err(e) => {
                destroy_fb_vecs(device, &views, &framebuffers);
                return Err(format!("create_framebuffer failed: {e}"));
            }
        };
        framebuffers.push(fb);
    }
    Ok(TargetFbSet {
        format,
        extent,
        views,
        framebuffers,
    })
}

fn destroy_fb_vecs(device: &Device, views: &[vk::ImageView], fbs: &[vk::Framebuffer]) {
    for &fb in fbs {
        // SAFETY: all command buffers referencing `fb` have finished.
        unsafe { device.destroy_framebuffer(fb, None) };
    }
    for &v in views {
        destroy_image_view(device, v);
    }
}

fn destroy_fb_set(device: &Device, set: &TargetFbSet) {
    destroy_fb_vecs(device, &set.views, &set.framebuffers);
}

fn update_descriptor_set(
    device: &Device,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    view: vk::ImageView,
) {
    let img_info = [vk::DescriptorImageInfo::default()
        .sampler(sampler)
        .image_view(view)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let writes = [vk::WriteDescriptorSet::default()
        .dst_set(set)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .image_info(&img_info)];
    // SAFETY: `set` belongs to an idle slot and `sampler`/`view` stay valid through execution.
    unsafe { device.update_descriptor_sets(&writes, &[]) };
}

fn cmd_begin_render_pass(
    device: &Device,
    cmd: vk::CommandBuffer,
    info: &vk::RenderPassBeginInfo<'_>,
) {
    // SAFETY: `cmd` is recording and target attachment is compatible with `info.render_pass`.
    unsafe { device.cmd_begin_render_pass(cmd, info, vk::SubpassContents::INLINE) };
}

fn cmd_bind_pipeline(device: &Device, cmd: vk::CommandBuffer, pipeline: vk::Pipeline) {
    // SAFETY: `cmd` is inside an active render pass on `device`.
    unsafe { device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline) };
}

fn cmd_bind_desc_set(
    device: &Device,
    cmd: vk::CommandBuffer,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
) {
    // SAFETY: `set` and `layout` belong to `device`.
    unsafe {
        device.cmd_bind_descriptor_sets(
            cmd,
            vk::PipelineBindPoint::GRAPHICS,
            layout,
            0,
            &[set],
            &[],
        );
    }
}

fn cmd_set_viewport_scissor(device: &Device, cmd: vk::CommandBuffer, rect: ViewportRect) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "window viewport pixel dimensions <= 65535 represent exact f32"
    )]
    let vp = [vk::Viewport {
        x: rect.x as f32,
        y: rect.y as f32,
        width: rect.width.max(1) as f32,
        height: rect.height.max(1) as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    // SAFETY: `cmd` is recording with dynamic viewport enabled.
    unsafe { device.cmd_set_viewport(cmd, 0, &vp) };
    let sc = [vk::Rect2D {
        offset: vk::Offset2D {
            x: rect.x,
            y: rect.y,
        },
        extent: vk::Extent2D {
            width: rect.width,
            height: rect.height,
        },
    }];
    // SAFETY: `cmd` is recording with dynamic scissor enabled.
    unsafe { device.cmd_set_scissor(cmd, 0, &sc) };
}

fn cmd_push_constants(
    device: &Device,
    cmd: vk::CommandBuffer,
    layout: vk::PipelineLayout,
    bytes: &[u8; 16],
) {
    // SAFETY: `layout` defines a 16-byte `VERTEX` push-constant range.
    unsafe {
        device.cmd_push_constants(cmd, layout, vk::ShaderStageFlags::VERTEX, 0, bytes);
    }
}

fn cmd_draw_fullscreen_tri(device: &Device, cmd: vk::CommandBuffer) {
    // SAFETY: fullscreen triangle emits 3 procedural vertices in `VERTEX` shader.
    unsafe { device.cmd_draw(cmd, 3, 1, 0, 0) };
}

fn cmd_end_render_pass(device: &Device, cmd: vk::CommandBuffer) {
    // SAFETY: render pass was started cleanly on `cmd`.
    unsafe { device.cmd_end_render_pass(cmd) };
}

fn destroy_image_view(device: &Device, view: vk::ImageView) {
    // SAFETY: `view` is idle on `device`.
    unsafe { device.destroy_image_view(view, None) };
}

fn destroy_pipeline(device: &Device, pipeline: vk::Pipeline) {
    // SAFETY: `pipeline` is idle on `device`.
    unsafe { device.destroy_pipeline(pipeline, None) };
}

fn destroy_render_pass(device: &Device, rp: vk::RenderPass) {
    // SAFETY: `rp` is idle on `device`.
    unsafe { device.destroy_render_pass(rp, None) };
}

fn destroy_shader_module(device: &Device, module: vk::ShaderModule) {
    // SAFETY: `module` is idle on `device`.
    unsafe { device.destroy_shader_module(module, None) };
}

fn destroy_pipeline_layout(device: &Device, layout: vk::PipelineLayout) {
    // SAFETY: `layout` is idle on `device`.
    unsafe { device.destroy_pipeline_layout(layout, None) };
}

fn destroy_descriptor_pool(device: &Device, pool: vk::DescriptorPool) {
    // SAFETY: `pool` and its sets are idle on `device`.
    unsafe { device.destroy_descriptor_pool(pool, None) };
}

fn destroy_descriptor_set_layout(device: &Device, layout: vk::DescriptorSetLayout) {
    // SAFETY: `layout` is idle on `device`.
    unsafe { device.destroy_descriptor_set_layout(layout, None) };
}

fn destroy_sampler(device: &Device, sampler: vk::Sampler) {
    // SAFETY: `sampler` is idle on `device`.
    unsafe { device.destroy_sampler(sampler, None) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ViewerBackend;
    use crate::vulkan::test_helpers::{
        alloc_test_image, cmd_test_barrier, create_test_buffer, destroy_test_buffer,
        destroy_test_image, open_test_vulkan, readback_test_image, submit_and_wait_test_cmd,
        upload_test_image,
    };

    fn apply_uv(mat: [f32; 4], u: f32, v: f32) -> (f32, f32) {
        let (dx, dy) = (u - 0.5, v - 0.5);
        (
            mat[0].mul_add(dx, mat[1] * dy) + 0.5,
            mat[2].mul_add(dx, mat[3] * dy) + 0.5,
        )
    }

    #[test]
    fn rotation_uv_matrix_maps_corners_accurately() {
        let eps = 1e-6;
        let assert_near = |got: (f32, f32), want: (f32, f32)| {
            assert!((got.0 - want.0).abs() < eps && (got.1 - want.1).abs() < eps);
        };
        let m90 = rotation_uv_matrix(Rotation::LandscapeRight90);
        assert_near(apply_uv(m90, 0.0, 0.0), (0.0, 1.0));
        assert_near(apply_uv(m90, 1.0, 0.0), (0.0, 0.0));
        assert_near(apply_uv(m90, 0.0, 1.0), (1.0, 1.0));

        let m270 = rotation_uv_matrix(Rotation::LandscapeLeft270);
        assert_near(apply_uv(m270, 0.0, 0.0), (1.0, 0.0));
        assert_near(apply_uv(m270, 0.0, 1.0), (0.0, 0.0));
        assert_near(apply_uv(m270, 1.0, 1.0), (0.0, 1.0));

        let m180 = rotation_uv_matrix(Rotation::PortraitUpsideDown180);
        assert_near(apply_uv(m180, 0.0, 0.0), (1.0, 1.0));
    }

    fn verify_one_orientation(rot: Rotation, want_pixels: &[[u8; 4]]) {
        let Ok(ctx) = open_test_vulkan(ViewerBackend::Lavapipe) else {
            return;
        };
        let src_pixels: Vec<u8> = [
            [0u8, 0, 255, 255],     // (0,0) Red
            [0u8, 255, 0, 255],     // (1,0) Green
            [255u8, 0, 0, 255],     // (0,1) Blue
            [255u8, 255, 255, 255], // (1,1) White
            [0u8, 255, 255, 255],   // (0,2) Yellow
            [255u8, 0, 255, 255],   // (1,2) Magenta
            [255u8, 255, 0, 255],   // (0,3) Cyan
            [128u8, 128, 128, 255], // (1,3) Gray
        ]
        .concat();
        let (dst_w, dst_h) = rot.display_dims(2, 4);
        let fmt = vk::Format::B8G8R8A8_UNORM;
        let src = alloc_test_image(
            &ctx,
            2,
            4,
            fmt,
            vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
        );
        let dst = alloc_test_image(
            &ctx,
            dst_w,
            dst_h,
            fmt,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        );
        let stage = create_test_buffer(&ctx, 256, vk::BufferUsageFlags::TRANSFER_SRC, &src_pixels);
        let mut pass = VulkanRotatePass::new(&ctx.device, fmt).expect("rotate pass");
        let extent = vk::Extent2D {
            width: dst_w,
            height: dst_h,
        };
        let source = (0, src.image, fmt);
        let (fb, src_view) = pass
            .prepare_views(&ctx.device, fmt, extent, &[dst.image], 0, source)
            .expect("fb");
        let rect = ViewportRect {
            x: 0,
            y: 0,
            width: dst_w,
            height: dst_h,
        };
        upload_test_image(&ctx, stage.buffer, src.image, 2, 4);
        cmd_test_barrier(
            &ctx,
            src.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        submit_and_wait_test_cmd(&ctx, |cmd| {
            pass.record_rotated_draw(&ctx.device, cmd, 0, src_view, fb, extent, rect, rot)
                .expect("draw");
        });
        let got = readback_test_image(&ctx, dst.image, dst_w, dst_h);
        let (got_pixels, rem) = got.as_chunks::<4>();
        assert_eq!(rem, [] as [u8; 0]);
        assert_eq!(got_pixels, want_pixels, "mismatch for {rot:?}");

        pass.destroy(&ctx.device);
        destroy_test_buffer(&ctx, &stage);
        destroy_test_image(&ctx, &src);
        destroy_test_image(&ctx, &dst);
        ctx.destroy();
    }

    #[test]
    fn alternating_sources_keep_independent_image_views() {
        let Ok(ctx) = open_test_vulkan(ViewerBackend::Lavapipe) else {
            return;
        };
        let format = vk::Format::B8G8R8A8_UNORM;
        let sources =
            [0, 1].map(|_| alloc_test_image(&ctx, 2, 4, format, vk::ImageUsageFlags::SAMPLED));
        let mut pass = VulkanRotatePass::new(&ctx.device, format).unwrap();
        let views = [0, 1].map(|slot| {
            pass.ensure_source_view(&ctx.device, slot, sources[slot].image, format)
                .unwrap()
        });
        assert_ne!(views[0], views[1]);
        pass.invalidate_source(&ctx.device, 1);
        assert!(pass.src_views[1].is_none());
        assert_eq!(pass.src_views[0].unwrap().2, views[0]);
        pass.destroy(&ctx.device);
        for source in sources {
            destroy_test_image(&ctx, &source);
        }
        ctx.destroy();
    }

    #[test]
    fn live_vulkan_rotate_pass_rotates_2x4_across_all_4_orientations() {
        let red = [0u8, 0, 255, 255];
        let green = [0u8, 255, 0, 255];
        let blue = [255u8, 0, 0, 255];
        let white = [255u8, 255, 255, 255];
        let yellow = [0u8, 255, 255, 255];
        let magenta = [255u8, 0, 255, 255];
        let cyan = [255u8, 255, 0, 255];
        let gray = [128u8, 128, 128, 255];
        verify_one_orientation(
            Rotation::Portrait0,
            &[red, green, blue, white, yellow, magenta, cyan, gray],
        );
        verify_one_orientation(
            Rotation::LandscapeRight90,
            &[cyan, yellow, blue, red, gray, magenta, white, green],
        );
        verify_one_orientation(
            Rotation::PortraitUpsideDown180,
            &[gray, cyan, magenta, yellow, white, blue, green, red],
        );
        verify_one_orientation(
            Rotation::LandscapeLeft270,
            &[green, white, magenta, gray, red, blue, yellow, cyan],
        );
    }
}
