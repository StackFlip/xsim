//! Unit and live Vulkan integration tests for `xsim_gpud::backend`.
//!
//! Drop test-owned GPU handles before host shutdown. Otherwise device teardown
//! waits for references that the test itself keeps alive until it returns.

use super::*;
use crate::wire::{i16_le, u16_le};
use metal2vulkan::metal::{
    BlendFactor, BlendOperation, ColorWriteMask, PrimitiveTopologyClass,
    TessellationControlPointIndexType, TessellationFactorFormat, TessellationFactorStepFunction,
    TessellationPartitionMode, Winding,
};

fn push_metallib_tag(out: &mut Vec<u8>, fourcc: [u8; 4], bytes: &[u8]) {
    out.extend_from_slice(&fourcc);
    let tag_len = u16::try_from(bytes.len()).expect("tag len fits u16");
    out.extend_from_slice(&tag_len.to_le_bytes());
    out.extend_from_slice(bytes);
}

fn push_metallib_entry(entries: &mut Vec<u8>, name: &str, type_code: u8, idx: usize) {
    const EMPTY_SHA256: [u8; 32] = [
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ];
    let mut list = Vec::new();
    let name_bytes = [name.as_bytes(), &[0]].concat();
    push_metallib_tag(&mut list, *b"NAME", &name_bytes);
    push_metallib_tag(&mut list, *b"TYPE", &[type_code]);
    push_metallib_tag(&mut list, *b"HASH", &EMPTY_SHA256);
    push_metallib_tag(&mut list, *b"MDSZ", &0u64.to_le_bytes());
    let rec_off = u64::try_from(idx).expect("idx fits u64") * 8;
    let mut offt = [0u8; 24];
    offt[0..8].copy_from_slice(&rec_off.to_le_bytes());
    offt[8..16].copy_from_slice(&rec_off.to_le_bytes());
    push_metallib_tag(&mut list, *b"OFFT", &offt);
    push_metallib_tag(&mut list, *b"VERS", &[2, 0, 8, 0, 4, 0, 0, 0]);
    list.extend_from_slice(b"ENDT");
    let rec_len = u32::try_from(list.len() + 4).expect("rec len fits u32");
    entries.extend_from_slice(&rec_len.to_le_bytes());
    entries.extend(list);
}

pub(crate) fn build_test_metallib(functions: &[(&str, u8)]) -> Vec<u8> {
    let (mut entries, mut public, mut private) = (Vec::new(), Vec::new(), Vec::new());
    for (i, (name, type_code)) in functions.iter().enumerate() {
        push_metallib_entry(&mut entries, name, *type_code, i);
        for side in [&mut public, &mut private] {
            side.extend_from_slice(&4u32.to_le_bytes());
            side.extend_from_slice(b"ENDT");
        }
    }
    entries.extend_from_slice(b"ENDT");

    let (list_off, list_len) = (0x58usize, entries.len() - 4);
    let pub_off = list_off + 4 + entries.len();
    let priv_off = pub_off + public.len();
    let bc_off = priv_off + private.len();
    let mut out = Vec::with_capacity(bc_off);
    out.extend_from_slice(b"MTLB");
    for h in [0x8001u16, 2, 9, 0x8100, 26, 0] {
        out.extend_from_slice(&h.to_le_bytes());
    }
    for v in [
        bc_off,
        list_off,
        list_len,
        pub_off,
        public.len(),
        priv_off,
        private.len(),
        bc_off,
        0,
    ] {
        out.extend_from_slice(&u64::try_from(v).expect("offset fits u64").to_le_bytes());
    }
    out.extend_from_slice(
        &u32::try_from(functions.len())
            .expect("fn count")
            .to_le_bytes(),
    );
    out.extend(entries);
    out.extend(public);
    out.extend(private);
    out
}

pub(crate) fn build_texture_region_cmd(
    op: u32,
    tex_ref: u32,
    origin: [u32; 3],
    size: [u32; 3],
    mip_and_slice: (u32, u32),
    strides: (u64, u64),
    tail: &[u8],
) -> Vec<u8> {
    let (level, slice) = mip_and_slice;
    let (bytes_per_row, bytes_per_image) = strides;
    let total_size = u32::try_from(92 + tail.len()).expect("cmd size fits u32");
    let mut cmd = Vec::with_capacity(92 + tail.len());
    cmd.extend_from_slice(&op.to_le_bytes());
    cmd.extend_from_slice(&total_size.to_le_bytes());
    cmd.extend_from_slice(&tex_ref.to_le_bytes());
    for v in origin {
        cmd.extend_from_slice(&u64::from(v).to_le_bytes());
    }
    for v in size {
        cmd.extend_from_slice(&u64::from(v).to_le_bytes());
    }
    cmd.extend_from_slice(&u64::from(level).to_le_bytes());
    cmd.extend_from_slice(&u64::from(slice).to_le_bytes());
    cmd.extend_from_slice(&bytes_per_row.to_le_bytes());
    cmd.extend_from_slice(&bytes_per_image.to_le_bytes());
    cmd.extend_from_slice(tail);
    cmd
}

pub(crate) fn build_test_render_pass_clear_cmd(
    tex_ref: u32,
    width: u64,
    height: u64,
    clear_rgba: [f64; 4],
) -> Vec<u8> {
    let mut cmd = vec![0u8; 592];
    cmd[0..4].copy_from_slice(&26u32.to_le_bytes());
    cmd[4..8].copy_from_slice(&592u32.to_le_bytes());
    let c0 = 8 + 0x4c;
    cmd[c0..c0 + 4].copy_from_slice(&tex_ref.to_le_bytes());
    cmd[c0 + 0x14..c0 + 0x16].copy_from_slice(&2u16.to_le_bytes());
    cmd[c0 + 0x16..c0 + 0x18].copy_from_slice(&1u16.to_le_bytes());
    for (i, v) in clear_rgba.iter().enumerate() {
        let off = c0 + 0x1c + i * 8;
        cmd[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    cmd[8 + 0x238..8 + 0x240].copy_from_slice(&width.to_le_bytes());
    cmd[8 + 0x240..8 + 0x248].copy_from_slice(&height.to_le_bytes());
    cmd
}

pub(crate) fn build_test_blit_copy_tex_to_buf_cmd(
    src_tex_ref: u32,
    dst_buf_ref: u32,
    size: [u64; 3],
    dst_off: u64,
    dst_bytes_per_row: u64,
    dst_bytes_per_image: u64,
) -> Vec<u8> {
    let mut cmd = vec![0u8; 96];
    cmd[0..4].copy_from_slice(&302u32.to_le_bytes());
    cmd[4..8].copy_from_slice(&96u32.to_le_bytes());
    let p = 8;
    cmd[p..p + 4].copy_from_slice(&src_tex_ref.to_le_bytes());
    cmd[p + 4..p + 8].copy_from_slice(&dst_buf_ref.to_le_bytes());
    for (i, v) in size.iter().enumerate() {
        let off = p + 32 + i * 8;
        cmd[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    cmd[p + 56..p + 64].copy_from_slice(&dst_off.to_le_bytes());
    cmd[p + 64..p + 72].copy_from_slice(&dst_bytes_per_row.to_le_bytes());
    cmd[p + 72..p + 80].copy_from_slice(&dst_bytes_per_image.to_le_bytes());
    cmd
}

pub(crate) fn build_test_segment_block(
    encoder_type: u8,
    is_continuation: u8,
    keep_open: u8,
    cmds: &[u8],
) -> Vec<u8> {
    let used_bytes = u32::try_from(8 + cmds.len()).expect("seg len fits u32");
    let mut seg = Vec::with_capacity(8 + cmds.len());
    seg.extend_from_slice(&used_bytes.to_le_bytes());
    seg.push(encoder_type);
    seg.push(is_continuation);
    seg.push(keep_open);
    seg.push(0);
    seg.extend_from_slice(cmds);
    seg
}

pub(crate) fn pack_test_segments(segments: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for seg in segments {
        let seg_len = u32::try_from(seg.len()).expect("segment len fits u32");
        out.extend_from_slice(&seg_len.to_le_bytes());
        out.extend_from_slice(seg);
    }
    out
}

fn make_raw_texture_desc_ex(
    tex_type: u32,
    usage: u32,
    pixel_format: u32,
    dims: [u32; 3],
    mipmap_levels: u16,
    array_length: u16,
    storage_mode: u16,
) -> [u8; 32] {
    let [width, height, depth] = dims;
    let mut raw = [0u8; 32];
    let packed = (tex_type & 0xf) | ((usage & 0xff) << 8) | ((pixel_format & 0xffff) << 16);
    raw[0..4].copy_from_slice(&packed.to_le_bytes());
    raw[4..8].copy_from_slice(&width.to_le_bytes());
    raw[8..12].copy_from_slice(&height.to_le_bytes());
    raw[12..16].copy_from_slice(&depth.to_le_bytes());
    raw[16..18].copy_from_slice(&mipmap_levels.to_le_bytes());
    raw[18..20].copy_from_slice(&1u16.to_le_bytes());
    raw[20..22].copy_from_slice(&array_length.to_le_bytes());
    raw[22..24].copy_from_slice(&((storage_mode & 0xf) << 4).to_le_bytes());
    raw
}

fn make_raw_texture_desc(
    tex_type: u32,
    usage: u32,
    pixel_format: u32,
    width: u32,
    height: u32,
    depth: u32,
    storage_mode: u16,
) -> [u8; 32] {
    make_raw_texture_desc_ex(
        tex_type,
        usage,
        pixel_format,
        [width, height, depth],
        1,
        1,
        storage_mode,
    )
}

fn buffer_bytes(host: &VulkanHost, pref: u64, buf_ref: u32) -> Option<Vec<u8>> {
    let handle = host.process(pref).ok()?;
    let proc = handle.lock().ok()?;
    let hosted = proc.buffers.get(&buf_ref)?;
    let ptr = hosted.buffer.contents()?;
    let len = usize::try_from(hosted.buffer.length()).ok()?;
    // SAFETY: `ptr` points to `len` host-mapped bytes of the Shared buffer.
    let slice = unsafe { std::slice::from_raw_parts(ptr.as_ptr(), len) };
    Some(slice.to_vec())
}

pub(crate) fn make_cmd_packet(cmd_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&cmd_id.to_le_bytes());
    let total = u32::try_from(8 + payload.len()).expect("cmd packet len fits u32");
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

#[test]
fn score_physical_device_enforces_backend_preference() {
    assert_eq!(
        score_physical_device(
            BackendPreference::Auto,
            vk::PhysicalDeviceType::DISCRETE_GPU
        ),
        Some(4)
    );
    assert_eq!(
        score_physical_device(BackendPreference::Auto, vk::PhysicalDeviceType::CPU),
        Some(1)
    );
    assert_eq!(
        score_physical_device(BackendPreference::Hardware, vk::PhysicalDeviceType::CPU),
        None
    );
    assert_eq!(
        score_physical_device(
            BackendPreference::Hardware,
            vk::PhysicalDeviceType::DISCRETE_GPU
        ),
        Some(4)
    );
    assert_eq!(
        score_physical_device(
            BackendPreference::Lavapipe,
            vk::PhysicalDeviceType::DISCRETE_GPU
        ),
        None
    );
    assert_eq!(
        score_physical_device(BackendPreference::Lavapipe, vk::PhysicalDeviceType::CPU),
        Some(1)
    );
}

#[test]
fn live_lavapipe_full_lifecycle() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None)
        .expect("VulkanHost::open lavapipe");
    assert_eq!(host.device_summary().backend, VulkanBackend::LavapipeMemfd);

    let info = host.compute_info();
    let w = u64::from_le_bytes(info[0..8].try_into().unwrap());
    let h = u64::from_le_bytes(info[8..16].try_into().unwrap());
    let d = u64::from_le_bytes(info[16..24].try_into().unwrap());
    let tg = u64::from_le_bytes(info[24..32].try_into().unwrap());
    assert!(w > 0 && h > 0 && d > 0);
    assert!(tg > 0 && tg <= 32 * 1024);

    let pref = host.new_process();
    assert_ne!(pref, 0);

    let inline_pattern: Vec<u8> = (0..1032u32)
        .map(|i| u8::try_from((i * 19 + 5) & 0xff).expect("u8"))
        .collect();
    let (buf_inline, mode) = host
        .new_buffer(pref, 1032, 0, 0, None, &inline_pattern)
        .expect("Shared inline buffer");
    assert_eq!(mode, "inline");
    assert_eq!(
        buffer_bytes(&host, pref, buf_inline).as_deref(),
        Some(inline_pattern.as_slice())
    );

    let fd_pattern: Vec<u8> = (0..2048u32)
        .map(|i| u8::try_from((i * 43 + 9) & 0xff).expect("u8"))
        .collect();
    let memfd = crate::protocol::create_memfd_with_bytes("xsim-host-buf", &fd_pattern, 4096);
    let (buf_fd, mode) = host
        .new_buffer(pref, 2048, 0, 4096, Some(memfd), &[])
        .expect("Shared memfd buffer");
    assert_eq!(mode, "fd");
    assert_eq!(
        buffer_bytes(&host, pref, buf_fd).as_deref(),
        Some(fd_pattern.as_slice())
    );

    let queue_ref = host.new_command_queue(pref, 64).expect("new_command_queue");
    assert_eq!(
        host.delete_object(pref, 1000, u64::from(buf_inline)),
        Ok(true)
    );
    assert_eq!(
        host.delete_object(pref, 1008, u64::from(queue_ref)),
        Ok(true)
    );
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_pipelined_async_submit_bounds_and_get_bytes_drain() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 2, None, None)
        .expect("VulkanHost::open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, true, 0).expect("tex");

    // Submit 5 non-shmem clears while max_in_flight == 2; the final clear color must win after drain.
    for step in 1..=5u8 {
        let color = [f64::from(step * 10) / 255.0, 0.25, 0.5, 1.0];
        let seg = build_test_segment_block(
            0,
            0,
            0,
            &build_test_render_pass_clear_cmd(tex_ref, 4, 4, color),
        );
        let res = host
            .submit_command_buffer(
                pref,
                queue_ref,
                u32::from(step),
                1,
                &pack_test_segments(&[seg]),
            )
            .expect("pipelined submit");
        assert_eq!(res.status, 4);
        assert_eq!(res.sync_out_us, 0);
        assert!(host.process(pref).unwrap().lock().unwrap().in_flight.len() <= 2);
    }

    let get_cmd = build_texture_region_cmd(5, tex_ref, [0; 3], [4, 4, 1], (0, 0), (16, 0), &[]);
    let (_, pixels) = host
        .get_bytes(pref, &get_cmd, 64)
        .expect("get_bytes drains queue");
    assert_eq!(
        host.process(pref).unwrap().lock().unwrap().in_flight.len(),
        0
    );
    // BGRA8Unorm: byte[2] = red = 50 (step 5)
    assert_eq!(&pixels[0..4], &[128, 64, 50, 255]);
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn decode_descriptors_validation() {
    assert!(decode_texture_descriptor(&[0u8; 31]).is_err());
    assert!(decode_sampler_descriptor(&[0u8; 23]).is_err());
    assert!(decode_depth_stencil_descriptor(&[0u8; 27]).is_err());
    assert!(decode::decode_texture_region_cmd(&[0u8; 91], 2).is_err());
    assert!(decode_texture_descriptor(&make_raw_texture_desc(15, 0x01, 80, 4, 4, 1, 0)).is_err());
    assert!(decode_texture_descriptor(&make_raw_texture_desc(2, 0x01, 80, 4, 4, 1, 4)).is_err());
    let cmd = build_texture_region_cmd(5, 1, [0; 3], [4, 4, 1], (0, 0), (16, 0), &[]);
    assert!(decode::decode_texture_region_cmd(&cmd, 2).is_err());
    assert_eq!(i16_le(&(-123i16).to_le_bytes(), 0), Ok(-123));
}

#[test]
fn live_lavapipe_render_view_ex_and_fences() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");

    // Render + Blit tex->buf with shmem memfd writeback
    let tex_raw = make_raw_texture_desc(2, 0x17, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, false, 0).expect("tex");
    let memfd = crate::protocol::create_memfd_with_bytes("blit-dst-shmem", &[0u8; 64], 4096);
    let (dst_buf_ref, _) = host
        .new_buffer(pref, 64, 0, 4096, Some(memfd), &[])
        .expect("memfd");
    let seg0 = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(
            tex_ref,
            4,
            4,
            [
                f64::from(0x11) / 255.0,
                f64::from(0x22) / 255.0,
                f64::from(0x33) / 255.0,
                1.0,
            ],
        ),
    );
    let seg1 = build_test_segment_block(
        2,
        0,
        0,
        &build_test_blit_copy_tex_to_buf_cmd(tex_ref, dst_buf_ref, [4, 4, 1], 0, 16, 64),
    );
    let res = host
        .submit_command_buffer(pref, queue_ref, 1, 2, &pack_test_segments(&[seg0, seg1]))
        .expect("render+blit submit");
    assert_eq!(res.status, 4);
    assert!(res.gpu_written_buffers.contains(&dst_buf_ref));
    let synced = host
        .sync_buffer_out(pref, dst_buf_ref, 64)
        .expect("sync_out");
    assert_eq!(&synced[0..4], &[0x33, 0x22, 0x11, 0xff]);
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_view_ex_and_fences() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");

    // TextureViewEx subrange + Fence across encoders
    let mip64_raw = make_raw_texture_desc_ex(2, 0x17, 80, [64, 64, 1], 4, 1, 0);
    let (mip64_ref, _, _, _) = host.new_texture(pref, &mip64_raw, false, 0).expect("mip64");
    let (mip16_ref, _, mip16_desc) = host
        .new_texture_view_ex(
            pref,
            &TextureViewExReq {
                base_ref: mip64_ref,
                pixel_format: 80,
                texture_type: 2,
                reserved: 0,
                level_start: 2,
                level_len: 2,
                slice_start: 0,
                slice_len: 1,
            },
        )
        .expect("view_ex");
    assert_eq!((mip16_desc.width, mip16_desc.height), (16, 16));
    let pattern: Vec<u8> = (0..(16 * 16 * 4u32))
        .map(|i| u8::try_from((i * 13 + 7) & 0xff).expect("u8"))
        .collect();
    host.replace_region(
        pref,
        &build_texture_region_cmd(2, mip16_ref, [0; 3], [16, 16, 1], (0, 0), (64, 0), &pattern),
    )
    .expect("replace view");
    let (_, read_back) = host
        .get_bytes(
            pref,
            &build_texture_region_cmd(5, mip64_ref, [0; 3], [16, 16, 1], (2, 0), (64, 0), &[]),
            16 * 16 * 4,
        )
        .expect("get base mip=2");
    assert_eq!(read_back, pattern);

    let fence_ref = host.new_fence(pref).expect("fence");
    let seg_f = build_test_segment_block(2, 0, 0, &make_cmd_packet(316, &fence_ref.to_le_bytes()));
    assert_eq!(
        host.submit_command_buffer(pref, queue_ref, 2, 1, &pack_test_segments(&[seg_f]))
            .expect("fence")
            .status,
        4
    );
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

fn event_segment(cmd_id: u32, event_ref: u32, value: u64) -> Vec<u8> {
    let mut pay = event_ref.to_le_bytes().to_vec();
    pay.extend_from_slice(&value.to_le_bytes());
    build_test_segment_block(3, 0, 0, &make_cmd_packet(cmd_id, &pay))
}

fn fill_segment(buffer_ref: u32, len: u64, value: u32) -> Vec<u8> {
    let mut pay = buffer_ref.to_le_bytes().to_vec();
    pay.extend_from_slice(&0u64.to_le_bytes());
    pay.extend_from_slice(&len.to_le_bytes());
    pay.extend_from_slice(&value.to_le_bytes());
    build_test_segment_block(2, 0, 0, &make_cmd_packet(306, &pay))
}

/// A signal from the GPU reaches the listener after the work before it. A wait holds back the work
/// after it until the processor sets the value.
#[test]
fn live_lavapipe_events_order_work_and_notify() {
    use std::io::Read;
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue = host.new_command_queue(pref, 64).expect("queue");
    let (buffer, _) = host.new_buffer(pref, 64, 0, 0, None, &[]).expect("buffer");
    let event = host.new_event(pref).expect("event");
    let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().expect("pair");
    theirs
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    host.listen_events(pref, &ours).expect("listen");
    host.notify_event(pref, event, 5, 7).expect("notify");
    let submit = |segments: &[Vec<u8>]| {
        host.submit_command_buffer_with_options(
            pref,
            queue,
            1,
            segments.len(),
            &pack_test_segments(segments),
            true,
        )
        .expect("submit")
    };

    submit(&[fill_segment(buffer, 64, 9), event_segment(401, event, 7)]);
    let mut frame = [0u8; crate::protocol::RESP_SIZE];
    theirs.read_exact(&mut frame).expect("notification");
    let resp = crate::protocol::MvhResp::decode(&frame);
    assert_eq!((resp.value0, resp.value1), (5, 7));
    assert_eq!(
        host.sync_buffer_out(pref, buffer, 64).expect("read"),
        [9; 64]
    );

    submit(&[event_segment(400, event, 9), event_segment(401, event, 10)]);
    host.notify_event(pref, event, 6, 10).expect("notify");
    theirs
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("timeout");
    assert!(theirs.read_exact(&mut frame).is_err(), "nobody set 9 yet");
    theirs
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    host.set_event_value(pref, event, 9).expect("set");
    theirs.read_exact(&mut frame).expect("notification");
    let resp = crate::protocol::MvhResp::decode(&frame);
    assert_eq!((resp.value0, resp.value1), (6, 10));

    assert!(host.set_event_value(pref, event + 1000, 1).is_err());
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

/// An app can exit or forget an event while its GPU work waits for it.
#[test]
fn live_lavapipe_waits_end_with_their_event_or_process() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let other = host.new_process();
    for (delete, shared) in [(true, false), (true, true), (false, false), (false, true)] {
        let pref = host.new_process();
        let queue = host.new_command_queue(pref, 64).expect("queue");
        let event = host.new_event(pref).expect("event");
        host.submit_command_buffer_with_options(
            pref,
            queue,
            1,
            1,
            &pack_test_segments(&[event_segment(400, event, 3)]),
            true,
        )
        .expect("submit");
        if shared {
            let handle = host.new_event_handle(pref, event).expect("handle");
            host.new_event_with_handle(other, pref, handle)
                .expect("event of the handle");
        }
        if delete {
            assert_eq!(host.delete_object(pref, 1013, u64::from(event)), Ok(true));
            assert!(host.set_event_value(pref, event, 3).is_err());
        }
        assert!(host.release_process(pref), "release must not wait forever");
    }
    assert!(host.release_process(other));
    assert!(host.shutdown());
}

/// `signaledValue` is the value of the GPU, and a handle leads another process to the same event.
#[test]
fn live_lavapipe_shared_events_show_the_gpu_value_and_travel_as_handles() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let (first, second) = (host.new_process(), host.new_process());
    let queue = host.new_command_queue(first, 64).expect("queue");
    let event = host.new_event(first).expect("event");
    let submit = |segment: Vec<u8>| {
        host.submit_command_buffer_with_options(
            first,
            queue,
            1,
            1,
            &pack_test_segments(&[segment]),
            true,
        )
        .expect("submit")
    };
    assert_eq!(host.event_value(first, event), Ok((0, false)));
    host.set_event_value(first, event, 3).expect("set");
    assert_eq!(host.event_value(first, event), Ok((3, false)));

    submit(event_segment(401, event, 7));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = (3, false);
    while seen.0 != 7 && Instant::now() < deadline {
        seen = host.event_value(first, event).expect("value");
    }
    assert_eq!(seen, (7, true), "the value of the GPU is news once");
    assert_eq!(host.event_value(first, event), Ok((7, false)));

    let handle = host.new_event_handle(first, event).expect("handle");
    let theirs = host
        .new_event_with_handle(second, first, handle)
        .expect("event of the handle");
    assert_eq!(host.event_value(second, theirs), Ok((7, true)));
    host.set_event_value(second, theirs, 9).expect("set");
    assert_eq!(host.event_value(first, event), Ok((9, true)));

    // The handle keeps the event of a deleted object, and the other process keeps the event.
    assert_eq!(host.delete_object(first, 1013, u64::from(event)), Ok(true));
    let again = host
        .new_event_with_handle(first, first, handle)
        .expect("event of the handle");
    assert_eq!(host.event_value(first, again), Ok((9, true)));
    assert_eq!(host.delete_event_handle(first, handle), Ok(true));
    assert_eq!(host.delete_event_handle(first, handle), Ok(false));
    assert!(host.new_event_with_handle(second, first, handle).is_err());
    assert!(host.event_value(first, event).is_err());
    assert!(host.new_event_handle(first, event).is_err());

    assert!(host.release_process(first));
    assert_eq!(host.event_value(second, theirs), Ok((9, false)));
    assert!(host.release_process(second));
    assert!(host.shutdown());
}

const TEST_COMPUTE_WRITE_TAG_AIR: &[u8] = &[
    0xde, 0xc0, 0x17, 0x0b, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0xd8, 0x0a, 0x00, 0x00,
    0xff, 0xff, 0xff, 0xff, 0x42, 0x43, 0xc0, 0xde, 0x35, 0x14, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00,
    0x62, 0x0c, 0x30, 0x24, 0x4a, 0x59, 0xbe, 0x66, 0xdd, 0xfb, 0xb5, 0x5f, 0x0b, 0x51, 0x80, 0x4c,
    0x01, 0x00, 0x00, 0x00, 0x21, 0x0c, 0x00, 0x00, 0x79, 0x02, 0x00, 0x00, 0x0b, 0x02, 0x21, 0x00,
    0x02, 0x00, 0x00, 0x00, 0x19, 0x00, 0x00, 0x00, 0x07, 0x81, 0x23, 0x91, 0x41, 0xc8, 0x04, 0x49,
    0x06, 0x10, 0x32, 0x39, 0x92, 0x01, 0x84, 0x0c, 0x25, 0x05, 0x08, 0x19, 0x1e, 0x04, 0x8b, 0x62,
    0x80, 0x10, 0x45, 0x02, 0x42, 0x92, 0x0b, 0x42, 0x84, 0x10, 0x32, 0x14, 0x38, 0x08, 0x18, 0x4b,
    0x0a, 0x32, 0x42, 0x88, 0x48, 0x70, 0xc4, 0x21, 0x23, 0x44, 0x12, 0x87, 0x8c, 0x10, 0x41, 0x92,
    0x02, 0x64, 0xc8, 0x08, 0xb1, 0x14, 0x20, 0x43, 0x46, 0x88, 0x20, 0xc9, 0x01, 0x32, 0x42, 0x84,
    0x58, 0x0e, 0x90, 0x11, 0x22, 0x44, 0x90, 0xa1, 0x82, 0xa2, 0x02, 0x19, 0xc3, 0x07, 0xcb, 0x15,
    0x19, 0x42, 0x8c, 0x8c, 0x25, 0x10, 0x1d, 0x3a, 0x74, 0xc8, 0x00, 0x00, 0x89, 0x20, 0x00, 0x00,
    0x0d, 0x00, 0x00, 0x00, 0x22, 0x66, 0x04, 0x10, 0xb2, 0x42, 0x82, 0x09, 0x11, 0x52, 0x42, 0x82,
    0x09, 0x91, 0x71, 0xc2, 0x50, 0x48, 0x0a, 0x09, 0x26, 0x44, 0xc6, 0x05, 0x42, 0x42, 0x26, 0x08,
    0x10, 0x1a, 0x01, 0x98, 0x2c, 0x08, 0xe6, 0x08, 0xc0, 0xa0, 0x0c, 0x21, 0x33, 0x10, 0x90, 0x02,
    0x33, 0x47, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x51, 0x18, 0x00, 0x00, 0x26, 0x00, 0x00, 0x00,
    0x1b, 0x52, 0x21, 0xf8, 0xff, 0xff, 0xff, 0xff, 0x01, 0x30, 0x05, 0xc0, 0x0f, 0x80, 0x3f, 0x00,
    0x24, 0xa0, 0x0f, 0x02, 0x5b, 0x10, 0x08, 0x73, 0x90, 0x87, 0x70, 0x68, 0x87, 0x72, 0x68, 0x03,
    0x78, 0x78, 0x87, 0x74, 0x70, 0x07, 0x7a, 0x28, 0x07, 0x79, 0x00, 0xc2, 0x81, 0x1d, 0xd8, 0x01,
    0x20, 0xda, 0x21, 0x1d, 0xdc, 0xa1, 0x0d, 0xd8, 0xa1, 0x1c, 0xce, 0x21, 0x1c, 0xd8, 0xa1, 0x0d,
    0xec, 0xa1, 0x1c, 0xc6, 0x81, 0x1e, 0xde, 0x41, 0x1e, 0xda, 0xe0, 0x1e, 0xd2, 0x81, 0x1c, 0xe8,
    0x01, 0x1d, 0x00, 0x38, 0x00, 0x06, 0x77, 0x78, 0x87, 0x36, 0x10, 0x87, 0x7a, 0x48, 0x07, 0x76,
    0xa0, 0x87, 0x74, 0x70, 0x87, 0x79, 0x00, 0x36, 0x74, 0x42, 0x00, 0x2c, 0x00, 0x29, 0x00, 0x74,
    0x30, 0x84, 0x43, 0x3a, 0xc8, 0x43, 0x1b, 0x88, 0x43, 0x3d, 0x98, 0x83, 0x39, 0x94, 0x83, 0x3c,
    0xb4, 0x81, 0x3b, 0xbc, 0x43, 0x1b, 0x84, 0x03, 0x3b, 0xa4, 0x43, 0x38, 0xcc, 0x03, 0xb0, 0x81,
    0x18, 0x04, 0x80, 0x14, 0x00, 0x00, 0x00, 0x00, 0x49, 0x18, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
    0x13, 0x86, 0x40, 0x18, 0x00, 0x00, 0x00, 0x00, 0x13, 0xb8, 0x70, 0x48, 0x07, 0x79, 0xb0, 0x03,
    0x3a, 0xf8, 0x05, 0x7b, 0x90, 0x03, 0x3c, 0x68, 0x83, 0x70, 0x80, 0x07, 0x78, 0x60, 0x87, 0x72,
    0x68, 0x83, 0x76, 0x08, 0x87, 0x71, 0x78, 0x87, 0x79, 0xc0, 0x07, 0x39, 0xb0, 0x03, 0x37, 0x80,
    0x03, 0x37, 0x80, 0x83, 0x0d, 0xb7, 0x51, 0x0e, 0x6d, 0x00, 0x0f, 0x7a, 0x60, 0x07, 0x74, 0xa0,
    0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xe9, 0x10, 0x07, 0x7a, 0x80, 0x07,
    0x7a, 0x80, 0x07, 0x6d, 0x90, 0x0e, 0x78, 0xa0, 0x07, 0x78, 0xa0, 0x07, 0x78, 0xd0, 0x06, 0xe9,
    0x10, 0x07, 0x76, 0xa0, 0x07, 0x71, 0x60, 0x07, 0x7a, 0x10, 0x07, 0x76, 0xd0, 0x06, 0xe9, 0x30,
    0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xe9, 0x60, 0x07,
    0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xe6, 0x30, 0x07, 0x72,
    0xa0, 0x07, 0x73, 0x20, 0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xe6, 0x60, 0x07, 0x74, 0xa0,
    0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xf6, 0x10, 0x07, 0x76, 0xa0, 0x07,
    0x71, 0x60, 0x07, 0x7a, 0x10, 0x07, 0x76, 0xd0, 0x06, 0xf6, 0x20, 0x07, 0x74, 0xa0, 0x07, 0x73,
    0x20, 0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xf6, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x73, 0x20,
    0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xf6, 0x40, 0x07, 0x78, 0xa0, 0x07, 0x76, 0x40, 0x07,
    0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xf6, 0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a,
    0x60, 0x07, 0x74, 0xd0, 0x06, 0xf6, 0x90, 0x07, 0x76, 0xa0, 0x07, 0x71, 0x20, 0x07, 0x78, 0xa0,
    0x07, 0x71, 0x20, 0x07, 0x78, 0xd0, 0x06, 0xf6, 0x10, 0x07, 0x72, 0x80, 0x07, 0x7a, 0x10, 0x07,
    0x72, 0x80, 0x07, 0x7a, 0x10, 0x07, 0x72, 0x80, 0x07, 0x6d, 0x60, 0x0f, 0x71, 0x90, 0x07, 0x72,
    0xa0, 0x07, 0x72, 0x50, 0x07, 0x76, 0xa0, 0x07, 0x72, 0x50, 0x07, 0x76, 0xd0, 0x06, 0xf6, 0x20,
    0x07, 0x75, 0x60, 0x07, 0x7a, 0x20, 0x07, 0x75, 0x60, 0x07, 0x7a, 0x20, 0x07, 0x75, 0x60, 0x07,
    0x6d, 0x60, 0x0f, 0x75, 0x10, 0x07, 0x72, 0xa0, 0x07, 0x75, 0x10, 0x07, 0x72, 0xa0, 0x07, 0x75,
    0x10, 0x07, 0x72, 0xd0, 0x06, 0xf6, 0x10, 0x07, 0x70, 0x20, 0x07, 0x74, 0xa0, 0x07, 0x71, 0x00,
    0x07, 0x72, 0x40, 0x07, 0x7a, 0x10, 0x07, 0x70, 0x20, 0x07, 0x74, 0xd0, 0x06, 0xee, 0x80, 0x07,
    0x7a, 0x10, 0x07, 0x76, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x1a, 0x21, 0x4c, 0x0e, 0x0f, 0xde, 0x9c,
    0x4e, 0x4e, 0xbb, 0x7d, 0x43, 0x2a, 0x20, 0x21, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x04, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x12, 0x40, 0x62, 0x83, 0x40, 0xd1, 0x3e, 0x01, 0x00, 0x80, 0x2c, 0x10,
    0x0a, 0x00, 0x00, 0x00, 0x32, 0x1e, 0x98, 0x10, 0x19, 0x11, 0x4c, 0x90, 0x8c, 0x09, 0x26, 0x47,
    0xc6, 0x04, 0x43, 0x9a, 0x22, 0x20, 0x1b, 0x4b, 0xd0, 0x0a, 0x9a, 0x12, 0x28, 0x84, 0x72, 0x28,
    0x9f, 0x02, 0x14, 0x28, 0x88, 0x02, 0x19, 0x01, 0x00, 0x00, 0x00, 0x00, 0xb1, 0x18, 0x00, 0x00,
    0xc3, 0x00, 0x00, 0x00, 0x33, 0x08, 0x80, 0x1c, 0xc4, 0xe1, 0x1c, 0x66, 0x14, 0x01, 0x3d, 0x88,
    0x43, 0x38, 0x84, 0xc3, 0x8c, 0x42, 0x80, 0x07, 0x79, 0x78, 0x07, 0x73, 0x98, 0x71, 0x0c, 0xe6,
    0x00, 0x0f, 0xed, 0x10, 0x0e, 0xf4, 0x80, 0x0e, 0x33, 0x0c, 0x42, 0x1e, 0xc2, 0xc1, 0x1d, 0xce,
    0xa1, 0x1c, 0x66, 0x30, 0x05, 0x3d, 0x88, 0x43, 0x38, 0x84, 0x83, 0x1b, 0xcc, 0x03, 0x3d, 0xc8,
    0x43, 0x3d, 0x8c, 0x03, 0x3d, 0xcc, 0x78, 0x8c, 0x74, 0x70, 0x07, 0x7b, 0x08, 0x07, 0x79, 0x48,
    0x87, 0x70, 0x70, 0x07, 0x7a, 0x70, 0x03, 0x76, 0x78, 0x87, 0x70, 0x20, 0x87, 0x19, 0xcc, 0x11,
    0x0e, 0xec, 0x90, 0x0e, 0xe1, 0x30, 0x0f, 0x6e, 0x30, 0x0f, 0xe3, 0xf0, 0x0e, 0xf0, 0x50, 0x0e,
    0x33, 0x10, 0xc4, 0x1d, 0xde, 0x21, 0x1c, 0xd8, 0x21, 0x1d, 0xc2, 0x61, 0x1e, 0x66, 0x30, 0x89,
    0x3b, 0xbc, 0x83, 0x3b, 0xd0, 0x43, 0x39, 0xb4, 0x03, 0x3c, 0xbc, 0x83, 0x3c, 0x84, 0x03, 0x3b,
    0xcc, 0xf0, 0x14, 0x76, 0x60, 0x07, 0x7b, 0x68, 0x07, 0x37, 0x68, 0x87, 0x72, 0x68, 0x07, 0x37,
    0x80, 0x87, 0x70, 0x90, 0x87, 0x70, 0x60, 0x07, 0x76, 0x28, 0x07, 0x76, 0xf8, 0x05, 0x76, 0x78,
    0x87, 0x77, 0x80, 0x87, 0x5f, 0x08, 0x87, 0x71, 0x18, 0x87, 0x72, 0x98, 0x87, 0x79, 0x98, 0x81,
    0x2c, 0xee, 0xf0, 0x0e, 0xee, 0xe0, 0x0e, 0xf5, 0xc0, 0x0e, 0xec, 0x30, 0x03, 0x62, 0xc8, 0xa1,
    0x1c, 0xe4, 0xa1, 0x1c, 0xcc, 0xa1, 0x1c, 0xe4, 0xa1, 0x1c, 0xdc, 0x61, 0x1c, 0xca, 0x21, 0x1c,
    0xc4, 0x81, 0x1d, 0xca, 0x61, 0x06, 0xd6, 0x90, 0x43, 0x39, 0xc8, 0x43, 0x39, 0x98, 0x43, 0x39,
    0xc8, 0x43, 0x39, 0xb8, 0xc3, 0x38, 0x94, 0x43, 0x38, 0x88, 0x03, 0x3b, 0x94, 0xc3, 0x2f, 0xbc,
    0x83, 0x3c, 0xfc, 0x82, 0x3b, 0xd4, 0x03, 0x3b, 0xb0, 0xc3, 0x0c, 0xc7, 0x69, 0x87, 0x70, 0x58,
    0x87, 0x72, 0x70, 0x83, 0x74, 0x68, 0x07, 0x78, 0x60, 0x87, 0x74, 0x18, 0x87, 0x74, 0xa0, 0x87,
    0x19, 0xce, 0x53, 0x0f, 0xee, 0x00, 0x0f, 0xf2, 0x50, 0x0e, 0xe4, 0x90, 0x0e, 0xe3, 0x40, 0x0f,
    0xe1, 0x20, 0x0e, 0xec, 0x50, 0x0e, 0x33, 0x20, 0x28, 0x1d, 0xdc, 0xc1, 0x1e, 0xc2, 0x41, 0x1e,
    0xd2, 0x21, 0x1c, 0xdc, 0x81, 0x1e, 0xdc, 0xe0, 0x1c, 0xe4, 0xe1, 0x1d, 0xea, 0x01, 0x1e, 0x66,
    0x18, 0x51, 0x38, 0xb0, 0x43, 0x3a, 0x9c, 0x83, 0x3b, 0xcc, 0x50, 0x24, 0x76, 0x60, 0x07, 0x7b,
    0x68, 0x07, 0x37, 0x60, 0x87, 0x77, 0x78, 0x07, 0x78, 0x98, 0x51, 0x4c, 0xf4, 0x90, 0x0f, 0xf0,
    0x50, 0x0e, 0x33, 0x1e, 0x6a, 0x1e, 0xca, 0x61, 0x1c, 0xe8, 0x21, 0x1d, 0xde, 0xc1, 0x1d, 0x7e,
    0x01, 0x1e, 0xe4, 0xa1, 0x1c, 0xcc, 0x21, 0x1d, 0xf0, 0x61, 0x06, 0x54, 0x85, 0x83, 0x38, 0xcc,
    0xc3, 0x3b, 0xb0, 0x43, 0x3d, 0xd0, 0x43, 0x39, 0xfc, 0xc2, 0x3c, 0xe4, 0x43, 0x3b, 0x88, 0xc3,
    0x3b, 0xb0, 0xc3, 0x8c, 0xc5, 0x0a, 0x87, 0x79, 0x98, 0x87, 0x77, 0x18, 0x87, 0x74, 0x08, 0x07,
    0x7a, 0x28, 0x07, 0x72, 0x98, 0x81, 0x5c, 0xe3, 0x10, 0x0e, 0xec, 0xc0, 0x0e, 0xe5, 0x50, 0x0e,
    0xf3, 0x30, 0x23, 0xc1, 0xd2, 0x41, 0x1e, 0xe4, 0xe1, 0x17, 0xd8, 0xe1, 0x1d, 0xde, 0x01, 0x1e,
    0x66, 0x48, 0x19, 0x3b, 0xb0, 0x83, 0x3d, 0xb4, 0x83, 0x1b, 0x84, 0xc3, 0x38, 0x8c, 0x43, 0x39,
    0xcc, 0xc3, 0x3c, 0xb8, 0xc1, 0x39, 0xc8, 0xc3, 0x3b, 0xd4, 0x03, 0x3c, 0xcc, 0x48, 0xb4, 0x71,
    0x08, 0x07, 0x76, 0x60, 0x07, 0x71, 0x08, 0x87, 0x71, 0x58, 0x87, 0x19, 0xdb, 0xc6, 0x0e, 0xec,
    0x60, 0x0f, 0xed, 0xe0, 0x06, 0xf0, 0x20, 0x0f, 0xe5, 0x30, 0x0f, 0xe5, 0x20, 0x0f, 0xf6, 0x50,
    0x0e, 0x6e, 0x10, 0x0e, 0xe3, 0x30, 0x0e, 0xe5, 0x30, 0x0f, 0xf3, 0xe0, 0x06, 0xe9, 0xe0, 0x0e,
    0xe4, 0x50, 0x0e, 0xf8, 0x30, 0x23, 0xe2, 0xec, 0x61, 0x1c, 0xc2, 0x81, 0x1d, 0xd8, 0xe1, 0x17,
    0xec, 0x21, 0x1d, 0xe6, 0x21, 0x1d, 0xc4, 0x21, 0x1d, 0xd8, 0x21, 0x1d, 0xe8, 0x21, 0x1f, 0x66,
    0x20, 0x9d, 0x3b, 0xbc, 0x43, 0x3d, 0xb8, 0x03, 0x39, 0x94, 0x83, 0x39, 0xcc, 0x58, 0xbc, 0x70,
    0x70, 0x07, 0x77, 0x78, 0x07, 0x7a, 0x08, 0x07, 0x7a, 0x48, 0x87, 0x77, 0x70, 0x87, 0x19, 0xcb,
    0xe7, 0x0e, 0xef, 0x30, 0x0f, 0xe1, 0xe0, 0x0e, 0xe9, 0x40, 0x0f, 0xe9, 0xa0, 0x0f, 0xe5, 0x30,
    0xc3, 0x01, 0x03, 0x73, 0xa8, 0x07, 0x77, 0x18, 0x87, 0x5f, 0x98, 0x87, 0x70, 0x70, 0x87, 0x74,
    0xa0, 0x87, 0x74, 0xd0, 0x87, 0x72, 0x98, 0x81, 0x84, 0x41, 0x39, 0xe0, 0xc3, 0x38, 0xb0, 0x43,
    0x3d, 0x90, 0x43, 0x39, 0xcc, 0x40, 0xc4, 0xa0, 0x1d, 0xca, 0xa1, 0x1d, 0xe0, 0x41, 0x1e, 0xde,
    0xc1, 0x1c, 0x66, 0x24, 0x63, 0x30, 0x0e, 0xe1, 0xc0, 0x0e, 0xec, 0x30, 0x0f, 0xe9, 0x40, 0x0f,
    0xe5, 0x30, 0x43, 0x21, 0x83, 0x75, 0x18, 0x07, 0x73, 0x48, 0x87, 0x5f, 0xa0, 0x87, 0x7c, 0x80,
    0x87, 0x72, 0x98, 0xb1, 0x94, 0x01, 0x3c, 0x8c, 0xc3, 0x3c, 0x94, 0xc3, 0x38, 0xd0, 0x43, 0x3a,
    0xbc, 0x83, 0x3b, 0xcc, 0xc3, 0x8c, 0xc5, 0x0c, 0x48, 0x21, 0x15, 0x42, 0x61, 0x1e, 0xe6, 0x21,
    0x1d, 0xce, 0xc1, 0x1d, 0x52, 0x81, 0x14, 0x66, 0x4c, 0x67, 0x30, 0x0e, 0xef, 0x20, 0x0f, 0xef,
    0xe0, 0x06, 0xef, 0x50, 0x0f, 0xf4, 0x30, 0x0f, 0xe9, 0x40, 0x0e, 0xe5, 0xe0, 0x06, 0xe6, 0x20,
    0x0f, 0xe1, 0xd0, 0x0e, 0xe5, 0x30, 0xa3, 0x40, 0x83, 0x76, 0x68, 0x07, 0x79, 0x08, 0x07, 0x00,
    0x79, 0x20, 0x00, 0x00, 0xa3, 0x00, 0x00, 0x00, 0x72, 0x1e, 0x48, 0x20, 0x43, 0x88, 0x0c, 0x19,
    0x09, 0x72, 0x32, 0x48, 0x20, 0x23, 0x81, 0x8c, 0x91, 0x91, 0xd1, 0x44, 0xa0, 0x10, 0x28, 0x64,
    0x3c, 0x31, 0x32, 0x42, 0x8e, 0x90, 0x21, 0xa3, 0x68, 0x51, 0xe2, 0x02, 0x8b, 0xd2, 0x58, 0xd8,
    0x06, 0x6d, 0x90, 0x22, 0x39, 0x51, 0x74, 0x45, 0x04, 0x33, 0x6c, 0x41, 0x01, 0x00, 0x00, 0x00,
    0x53, 0x44, 0x4b, 0x20, 0x56, 0x65, 0x72, 0x73, 0x69, 0x6f, 0x6e, 0x77, 0x63, 0x68, 0x61, 0x72,
    0x5f, 0x73, 0x69, 0x7a, 0x65, 0x66, 0x72, 0x61, 0x6d, 0x65, 0x2d, 0x70, 0x6f, 0x69, 0x6e, 0x74,
    0x65, 0x72, 0x61, 0x69, 0x72, 0x2e, 0x6d, 0x61, 0x78, 0x5f, 0x64, 0x65, 0x76, 0x69, 0x63, 0x65,
    0x5f, 0x62, 0x75, 0x66, 0x66, 0x65, 0x72, 0x73, 0x61, 0x69, 0x72, 0x2e, 0x6d, 0x61, 0x78, 0x5f,
    0x63, 0x6f, 0x6e, 0x73, 0x74, 0x61, 0x6e, 0x74, 0x5f, 0x62, 0x75, 0x66, 0x66, 0x65, 0x72, 0x73,
    0x61, 0x69, 0x72, 0x2e, 0x6d, 0x61, 0x78, 0x5f, 0x74, 0x68, 0x72, 0x65, 0x61, 0x64, 0x67, 0x72,
    0x6f, 0x75, 0x70, 0x5f, 0x62, 0x75, 0x66, 0x66, 0x65, 0x72, 0x73, 0x61, 0x69, 0x72, 0x2e, 0x6d,
    0x61, 0x78, 0x5f, 0x74, 0x65, 0x78, 0x74, 0x75, 0x72, 0x65, 0x73, 0x61, 0x69, 0x72, 0x2e, 0x6d,
    0x61, 0x78, 0x5f, 0x72, 0x65, 0x61, 0x64, 0x5f, 0x77, 0x72, 0x69, 0x74, 0x65, 0x5f, 0x74, 0x65,
    0x78, 0x74, 0x75, 0x72, 0x65, 0x73, 0x61, 0x69, 0x72, 0x2e, 0x6d, 0x61, 0x78, 0x5f, 0x73, 0x61,
    0x6d, 0x70, 0x6c, 0x65, 0x72, 0x73, 0x61, 0x69, 0x72, 0x2e, 0x62, 0x75, 0x66, 0x66, 0x65, 0x72,
    0x61, 0x69, 0x72, 0x2e, 0x6c, 0x6f, 0x63, 0x61, 0x74, 0x69, 0x6f, 0x6e, 0x5f, 0x69, 0x6e, 0x64,
    0x65, 0x78, 0x61, 0x69, 0x72, 0x2e, 0x72, 0x65, 0x61, 0x64, 0x5f, 0x77, 0x72, 0x69, 0x74, 0x65,
    0x61, 0x69, 0x72, 0x2e, 0x61, 0x64, 0x64, 0x72, 0x65, 0x73, 0x73, 0x5f, 0x73, 0x70, 0x61, 0x63,
    0x65, 0x61, 0x69, 0x72, 0x2e, 0x61, 0x72, 0x67, 0x5f, 0x74, 0x79, 0x70, 0x65, 0x5f, 0x73, 0x69,
    0x7a, 0x65, 0x61, 0x69, 0x72, 0x2e, 0x61, 0x72, 0x67, 0x5f, 0x74, 0x79, 0x70, 0x65, 0x5f, 0x61,
    0x6c, 0x69, 0x67, 0x6e, 0x5f, 0x73, 0x69, 0x7a, 0x65, 0x61, 0x69, 0x72, 0x2e, 0x61, 0x72, 0x67,
    0x5f, 0x74, 0x79, 0x70, 0x65, 0x5f, 0x6e, 0x61, 0x6d, 0x65, 0x75, 0x69, 0x6e, 0x74, 0x61, 0x69,
    0x72, 0x2e, 0x61, 0x72, 0x67, 0x5f, 0x6e, 0x61, 0x6d, 0x65, 0x6f, 0x75, 0x74, 0x61, 0x69, 0x72,
    0x2e, 0x74, 0x68, 0x72, 0x65, 0x61, 0x64, 0x5f, 0x70, 0x6f, 0x73, 0x69, 0x74, 0x69, 0x6f, 0x6e,
    0x5f, 0x69, 0x6e, 0x5f, 0x67, 0x72, 0x69, 0x64, 0x69, 0x4d, 0x65, 0x74, 0x61, 0x6c, 0x00, 0x00,
    0xe6, 0x3d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x82, 0x30, 0x04, 0x23, 0x08, 0x86, 0x30,
    0x82, 0x30, 0x0c, 0x23, 0x08, 0x03, 0x31, 0x82, 0x30, 0x14, 0x23, 0x08, 0x83, 0x31, 0x82, 0x30,
    0x1c, 0x23, 0x08, 0x03, 0x32, 0x82, 0x30, 0x24, 0x23, 0x08, 0x00, 0x30, 0x82, 0x30, 0x28, 0x33,
    0x0c, 0x57, 0x80, 0xcd, 0x30, 0x64, 0x82, 0x36, 0xc3, 0xb0, 0x0d, 0xd7, 0x0c, 0xc3, 0x46, 0x70,
    0x33, 0x0c, 0x5b, 0xc1, 0xcd, 0x30, 0x6c, 0x06, 0x37, 0xc3, 0xb0, 0x1d, 0xdd, 0x0c, 0xc3, 0x86,
    0x78, 0x33, 0x0c, 0x5b, 0xf2, 0xcd, 0x00, 0xcc, 0x00, 0x85, 0x81, 0xb2, 0x84, 0x41, 0xc6, 0x34,
    0x99, 0xa3, 0x3d, 0x1a, 0x14, 0x49, 0xd3, 0x0c, 0x46, 0x46, 0x41, 0x91, 0x54, 0xcd, 0x20, 0xb0,
    0x41, 0x1b, 0xcc, 0x30, 0x80, 0xc1, 0x1a, 0xb8, 0xc1, 0x0c, 0xc3, 0xe5, 0x85, 0xc1, 0x0c, 0x84,
    0xa5, 0x85, 0x41, 0x18, 0xdc, 0x06, 0x70, 0x1c, 0xc7, 0x71, 0x1c, 0xc7, 0x71, 0x1c, 0x27, 0x06,
    0x62, 0x20, 0x06, 0x62, 0x20, 0x06, 0x62, 0x20, 0x06, 0x62, 0x20, 0x06, 0x10, 0x3f, 0xd0, 0x01,
    0x1a, 0xd0, 0x01, 0x1a, 0xc8, 0x48, 0x60, 0x82, 0x32, 0x62, 0x63, 0xb3, 0x6b, 0x73, 0x69, 0x7b,
    0x23, 0xab, 0x63, 0x2b, 0x73, 0x31, 0x63, 0x0b, 0x3b, 0x9b, 0x1b, 0x25, 0x09, 0x03, 0x31, 0x18,
    0x03, 0x32, 0x28, 0x03, 0x33, 0x38, 0x03, 0x34, 0x48, 0x83, 0x54, 0xc2, 0xd2, 0xe4, 0x5c, 0xd6,
    0xca, 0xe4, 0xdc, 0xca, 0xd8, 0x46, 0x09, 0xdc, 0x20, 0x97, 0xb0, 0x34, 0x39, 0x17, 0xbb, 0x32,
    0xb9, 0xb9, 0xb4, 0x37, 0xb7, 0x51, 0x82, 0x37, 0x48, 0x2a, 0x2c, 0x4d, 0xce, 0x85, 0x2d, 0xcc,
    0xed, 0xac, 0x2e, 0xec, 0xac, 0xec, 0xcb, 0xae, 0x4c, 0x6e, 0x2e, 0xed, 0xcd, 0x6d, 0x94, 0x00,
    0x0e, 0x00, 0x00, 0x00, 0xa9, 0x18, 0x00, 0x00, 0x2d, 0x00, 0x00, 0x00, 0x0b, 0x0a, 0x72, 0x28,
    0x87, 0x77, 0x80, 0x07, 0x7a, 0x58, 0x70, 0x98, 0x43, 0x3d, 0xb8, 0xc3, 0x38, 0xb0, 0x43, 0x39,
    0xd0, 0xc3, 0x82, 0xe6, 0x1c, 0xc6, 0xa1, 0x0d, 0xe8, 0x41, 0x1e, 0xc2, 0xc1, 0x1d, 0xe6, 0x21,
    0x1d, 0xe8, 0x21, 0x1d, 0xde, 0xc1, 0x1d, 0x16, 0x34, 0xe3, 0x60, 0x0e, 0xe7, 0x50, 0x0f, 0xe1,
    0x20, 0x0f, 0xe4, 0x40, 0x0f, 0xe1, 0x20, 0x0f, 0xe7, 0x50, 0x0e, 0xf4, 0xb0, 0x80, 0x81, 0x07,
    0x79, 0x28, 0x87, 0x70, 0x60, 0x07, 0x76, 0x78, 0x87, 0x71, 0x08, 0x07, 0x7a, 0x28, 0x07, 0x72,
    0x58, 0x70, 0x9c, 0xc3, 0x38, 0xb4, 0x01, 0x3b, 0xa4, 0x83, 0x3d, 0x94, 0xc3, 0x02, 0x6b, 0x1c,
    0xd8, 0x21, 0x1c, 0xdc, 0xe1, 0x1c, 0xdc, 0x20, 0x1c, 0xe4, 0x61, 0x1c, 0xdc, 0x20, 0x1c, 0xe8,
    0x81, 0x1e, 0xc2, 0x61, 0x1c, 0xd0, 0xa1, 0x1c, 0xc8, 0x61, 0x1c, 0xc2, 0x81, 0x1d, 0xd8, 0x61,
    0xc1, 0x01, 0x0f, 0xf4, 0x20, 0x0f, 0xe1, 0x50, 0x0f, 0xf4, 0x80, 0x0e, 0x0b, 0x88, 0x75, 0x18,
    0x07, 0x73, 0x48, 0x87, 0x05, 0xcf, 0x38, 0xbc, 0x83, 0x3b, 0xd8, 0x43, 0x39, 0xc8, 0xc3, 0x39,
    0x94, 0x83, 0x3b, 0x8c, 0x43, 0x39, 0x8c, 0x03, 0x3d, 0xc8, 0x03, 0x3b, 0x00, 0x00, 0x00, 0x00,
    0xd1, 0x10, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x07, 0xcc, 0x3c, 0xa4, 0x83, 0x3b, 0x9c, 0x03,
    0x3b, 0x94, 0x03, 0x3d, 0xa0, 0x83, 0x3c, 0x94, 0x43, 0x38, 0x90, 0xc3, 0x01, 0x00, 0x00, 0x00,
    0x61, 0x20, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x13, 0x04, 0x41, 0x2c, 0x10, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x34, 0x85, 0x8e, 0x04, 0x29, 0x5c, 0xf8, 0x46, 0x20, 0x82, 0x23, 0x06,
    0x18, 0x36, 0x20, 0x84, 0x60, 0x00, 0x16, 0x00, 0x71, 0x20, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00,
    0x32, 0x0e, 0x10, 0x22, 0x84, 0x00, 0xf3, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x65, 0x0c, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00, 0x12, 0x03, 0x94, 0xf0, 0x00, 0x00, 0x00, 0x00,
    0x03, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x4c, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x00,
    0x1c, 0x00, 0x00, 0x00, 0x2b, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x00, 0x24, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x5d, 0x0c, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x12, 0x03, 0x94, 0x72,
    0x00, 0x00, 0x00, 0x00, 0x77, 0x72, 0x69, 0x74, 0x65, 0x5f, 0x74, 0x61, 0x67, 0x31, 0x39, 0x2e,
    0x31, 0x2e, 0x31, 0x61, 0x69, 0x72, 0x36, 0x34, 0x5f, 0x76, 0x32, 0x38, 0x2d, 0x61, 0x70, 0x70,
    0x6c, 0x65, 0x2d, 0x6d, 0x61, 0x63, 0x6f, 0x73, 0x78, 0x32, 0x36, 0x2e, 0x30, 0x2e, 0x30, 0x3c,
    0x73, 0x74, 0x64, 0x69, 0x6e, 0x3e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

pub(crate) const TEST_SOLID_VERTEX_AIR: &[u8] = &[
    0xde, 0xc0, 0x17, 0x0b, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0xe0, 0x08, 0x00, 0x00,
    0xff, 0xff, 0xff, 0xff, 0x42, 0x43, 0xc0, 0xde, 0x35, 0x14, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00,
    0x62, 0x0c, 0x30, 0x24, 0x4a, 0x59, 0xbe, 0x66, 0xdd, 0xfb, 0xb5, 0x5f, 0x0b, 0x51, 0x80, 0x4c,
    0x01, 0x00, 0x00, 0x00, 0x21, 0x0c, 0x00, 0x00, 0xfa, 0x01, 0x00, 0x00, 0x0b, 0x02, 0x21, 0x00,
    0x02, 0x00, 0x00, 0x00, 0x19, 0x00, 0x00, 0x00, 0x07, 0x81, 0x23, 0x91, 0x41, 0xc8, 0x04, 0x49,
    0x06, 0x10, 0x32, 0x39, 0x92, 0x01, 0x84, 0x0c, 0x25, 0x05, 0x08, 0x19, 0x1e, 0x04, 0x8b, 0x62,
    0x80, 0x10, 0x45, 0x02, 0x42, 0x92, 0x0b, 0x42, 0x84, 0x10, 0x32, 0x14, 0x38, 0x08, 0x18, 0x4b,
    0x0a, 0x32, 0x42, 0x88, 0x48, 0x70, 0xc4, 0x21, 0x23, 0x44, 0x12, 0x87, 0x8c, 0x10, 0x41, 0x92,
    0x02, 0x64, 0xc8, 0x08, 0xb1, 0x14, 0x20, 0x43, 0x46, 0x88, 0x20, 0xc9, 0x01, 0x32, 0x42, 0x84,
    0x58, 0x0e, 0x90, 0x11, 0x22, 0x44, 0x90, 0xa1, 0x82, 0xa2, 0x02, 0x19, 0xc3, 0x07, 0xcb, 0x15,
    0x19, 0x42, 0x8c, 0x8c, 0x25, 0x10, 0x1d, 0x3a, 0x74, 0xc8, 0x00, 0x00, 0x89, 0x20, 0x00, 0x00,
    0x0c, 0x00, 0x00, 0x00, 0x22, 0x66, 0x04, 0x10, 0xb2, 0x42, 0x82, 0x09, 0x11, 0x52, 0x42, 0x82,
    0x09, 0x91, 0x71, 0xc2, 0x50, 0x48, 0x0a, 0x09, 0x26, 0x44, 0xc6, 0x05, 0x42, 0x42, 0x26, 0x08,
    0x10, 0x9a, 0x01, 0x18, 0x46, 0x20, 0x82, 0x39, 0x02, 0x30, 0x28, 0x82, 0xcc, 0x40, 0xc0, 0x1c,
    0x41, 0x30, 0x02, 0x00, 0x51, 0x18, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x1b, 0x88, 0x20, 0x00,
    0x48, 0x01, 0x00, 0x00, 0x49, 0x18, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x13, 0x82, 0x00, 0x00,
    0x13, 0xb8, 0x70, 0x48, 0x07, 0x79, 0xb0, 0x03, 0x3a, 0xf8, 0x05, 0x7b, 0x90, 0x03, 0x3c, 0x68,
    0x83, 0x70, 0x80, 0x07, 0x78, 0x60, 0x87, 0x72, 0x68, 0x83, 0x76, 0x08, 0x87, 0x71, 0x78, 0x87,
    0x79, 0xc0, 0x07, 0x39, 0xb0, 0x03, 0x37, 0x80, 0x03, 0x37, 0x80, 0x83, 0x0d, 0xb7, 0x51, 0x0e,
    0x6d, 0x00, 0x0f, 0x7a, 0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74,
    0xd0, 0x06, 0xe9, 0x10, 0x07, 0x7a, 0x80, 0x07, 0x7a, 0x80, 0x07, 0x6d, 0x90, 0x0e, 0x78, 0xa0,
    0x07, 0x78, 0xa0, 0x07, 0x78, 0xd0, 0x06, 0xe9, 0x10, 0x07, 0x76, 0xa0, 0x07, 0x71, 0x60, 0x07,
    0x7a, 0x10, 0x07, 0x76, 0xd0, 0x06, 0xe9, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x7a,
    0x30, 0x07, 0x72, 0xd0, 0x06, 0xe9, 0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a, 0x60,
    0x07, 0x74, 0xd0, 0x06, 0xe6, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x7a, 0x30, 0x07,
    0x72, 0xd0, 0x06, 0xe6, 0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74,
    0xd0, 0x06, 0xf6, 0x10, 0x07, 0x76, 0xa0, 0x07, 0x71, 0x60, 0x07, 0x7a, 0x10, 0x07, 0x76, 0xd0,
    0x06, 0xf6, 0x20, 0x07, 0x74, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06,
    0xf6, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xf6,
    0x40, 0x07, 0x78, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xf6, 0x60,
    0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xf6, 0x90, 0x07,
    0x76, 0xa0, 0x07, 0x71, 0x20, 0x07, 0x78, 0xa0, 0x07, 0x71, 0x20, 0x07, 0x78, 0xd0, 0x06, 0xf6,
    0x10, 0x07, 0x72, 0x80, 0x07, 0x7a, 0x10, 0x07, 0x72, 0x80, 0x07, 0x7a, 0x10, 0x07, 0x72, 0x80,
    0x07, 0x6d, 0x60, 0x0f, 0x71, 0x90, 0x07, 0x72, 0xa0, 0x07, 0x72, 0x50, 0x07, 0x76, 0xa0, 0x07,
    0x72, 0x50, 0x07, 0x76, 0xd0, 0x06, 0xf6, 0x20, 0x07, 0x75, 0x60, 0x07, 0x7a, 0x20, 0x07, 0x75,
    0x60, 0x07, 0x7a, 0x20, 0x07, 0x75, 0x60, 0x07, 0x6d, 0x60, 0x0f, 0x75, 0x10, 0x07, 0x72, 0xa0,
    0x07, 0x75, 0x10, 0x07, 0x72, 0xa0, 0x07, 0x75, 0x10, 0x07, 0x72, 0xd0, 0x06, 0xf6, 0x10, 0x07,
    0x70, 0x20, 0x07, 0x74, 0xa0, 0x07, 0x71, 0x00, 0x07, 0x72, 0x40, 0x07, 0x7a, 0x10, 0x07, 0x70,
    0x20, 0x07, 0x74, 0xd0, 0x06, 0xee, 0x80, 0x07, 0x7a, 0x10, 0x07, 0x76, 0xa0, 0x07, 0x73, 0x20,
    0x07, 0x1a, 0x21, 0x4c, 0x0e, 0x0f, 0xde, 0x9c, 0x4e, 0x4e, 0xbb, 0x7d, 0x43, 0x2a, 0x80, 0x21,
    0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x40, 0x62, 0x83,
    0x40, 0x51, 0xff, 0x00, 0x00, 0x80, 0x2c, 0x10, 0x06, 0x00, 0x00, 0x00, 0x32, 0x1e, 0x98, 0x0c,
    0x19, 0x11, 0x4c, 0x90, 0x8c, 0x09, 0x26, 0x47, 0xc6, 0x04, 0x43, 0x9a, 0x11, 0x80, 0x22, 0x28,
    0x88, 0x42, 0x00, 0x00, 0xb1, 0x18, 0x00, 0x00, 0xc3, 0x00, 0x00, 0x00, 0x33, 0x08, 0x80, 0x1c,
    0xc4, 0xe1, 0x1c, 0x66, 0x14, 0x01, 0x3d, 0x88, 0x43, 0x38, 0x84, 0xc3, 0x8c, 0x42, 0x80, 0x07,
    0x79, 0x78, 0x07, 0x73, 0x98, 0x71, 0x0c, 0xe6, 0x00, 0x0f, 0xed, 0x10, 0x0e, 0xf4, 0x80, 0x0e,
    0x33, 0x0c, 0x42, 0x1e, 0xc2, 0xc1, 0x1d, 0xce, 0xa1, 0x1c, 0x66, 0x30, 0x05, 0x3d, 0x88, 0x43,
    0x38, 0x84, 0x83, 0x1b, 0xcc, 0x03, 0x3d, 0xc8, 0x43, 0x3d, 0x8c, 0x03, 0x3d, 0xcc, 0x78, 0x8c,
    0x74, 0x70, 0x07, 0x7b, 0x08, 0x07, 0x79, 0x48, 0x87, 0x70, 0x70, 0x07, 0x7a, 0x70, 0x03, 0x76,
    0x78, 0x87, 0x70, 0x20, 0x87, 0x19, 0xcc, 0x11, 0x0e, 0xec, 0x90, 0x0e, 0xe1, 0x30, 0x0f, 0x6e,
    0x30, 0x0f, 0xe3, 0xf0, 0x0e, 0xf0, 0x50, 0x0e, 0x33, 0x10, 0xc4, 0x1d, 0xde, 0x21, 0x1c, 0xd8,
    0x21, 0x1d, 0xc2, 0x61, 0x1e, 0x66, 0x30, 0x89, 0x3b, 0xbc, 0x83, 0x3b, 0xd0, 0x43, 0x39, 0xb4,
    0x03, 0x3c, 0xbc, 0x83, 0x3c, 0x84, 0x03, 0x3b, 0xcc, 0xf0, 0x14, 0x76, 0x60, 0x07, 0x7b, 0x68,
    0x07, 0x37, 0x68, 0x87, 0x72, 0x68, 0x07, 0x37, 0x80, 0x87, 0x70, 0x90, 0x87, 0x70, 0x60, 0x07,
    0x76, 0x28, 0x07, 0x76, 0xf8, 0x05, 0x76, 0x78, 0x87, 0x77, 0x80, 0x87, 0x5f, 0x08, 0x87, 0x71,
    0x18, 0x87, 0x72, 0x98, 0x87, 0x79, 0x98, 0x81, 0x2c, 0xee, 0xf0, 0x0e, 0xee, 0xe0, 0x0e, 0xf5,
    0xc0, 0x0e, 0xec, 0x30, 0x03, 0x62, 0xc8, 0xa1, 0x1c, 0xe4, 0xa1, 0x1c, 0xcc, 0xa1, 0x1c, 0xe4,
    0xa1, 0x1c, 0xdc, 0x61, 0x1c, 0xca, 0x21, 0x1c, 0xc4, 0x81, 0x1d, 0xca, 0x61, 0x06, 0xd6, 0x90,
    0x43, 0x39, 0xc8, 0x43, 0x39, 0x98, 0x43, 0x39, 0xc8, 0x43, 0x39, 0xb8, 0xc3, 0x38, 0x94, 0x43,
    0x38, 0x88, 0x03, 0x3b, 0x94, 0xc3, 0x2f, 0xbc, 0x83, 0x3c, 0xfc, 0x82, 0x3b, 0xd4, 0x03, 0x3b,
    0xb0, 0xc3, 0x0c, 0xc7, 0x69, 0x87, 0x70, 0x58, 0x87, 0x72, 0x70, 0x83, 0x74, 0x68, 0x07, 0x78,
    0x60, 0x87, 0x74, 0x18, 0x87, 0x74, 0xa0, 0x87, 0x19, 0xce, 0x53, 0x0f, 0xee, 0x00, 0x0f, 0xf2,
    0x50, 0x0e, 0xe4, 0x90, 0x0e, 0xe3, 0x40, 0x0f, 0xe1, 0x20, 0x0e, 0xec, 0x50, 0x0e, 0x33, 0x20,
    0x28, 0x1d, 0xdc, 0xc1, 0x1e, 0xc2, 0x41, 0x1e, 0xd2, 0x21, 0x1c, 0xdc, 0x81, 0x1e, 0xdc, 0xe0,
    0x1c, 0xe4, 0xe1, 0x1d, 0xea, 0x01, 0x1e, 0x66, 0x18, 0x51, 0x38, 0xb0, 0x43, 0x3a, 0x9c, 0x83,
    0x3b, 0xcc, 0x50, 0x24, 0x76, 0x60, 0x07, 0x7b, 0x68, 0x07, 0x37, 0x60, 0x87, 0x77, 0x78, 0x07,
    0x78, 0x98, 0x51, 0x4c, 0xf4, 0x90, 0x0f, 0xf0, 0x50, 0x0e, 0x33, 0x1e, 0x6a, 0x1e, 0xca, 0x61,
    0x1c, 0xe8, 0x21, 0x1d, 0xde, 0xc1, 0x1d, 0x7e, 0x01, 0x1e, 0xe4, 0xa1, 0x1c, 0xcc, 0x21, 0x1d,
    0xf0, 0x61, 0x06, 0x54, 0x85, 0x83, 0x38, 0xcc, 0xc3, 0x3b, 0xb0, 0x43, 0x3d, 0xd0, 0x43, 0x39,
    0xfc, 0xc2, 0x3c, 0xe4, 0x43, 0x3b, 0x88, 0xc3, 0x3b, 0xb0, 0xc3, 0x8c, 0xc5, 0x0a, 0x87, 0x79,
    0x98, 0x87, 0x77, 0x18, 0x87, 0x74, 0x08, 0x07, 0x7a, 0x28, 0x07, 0x72, 0x98, 0x81, 0x5c, 0xe3,
    0x10, 0x0e, 0xec, 0xc0, 0x0e, 0xe5, 0x50, 0x0e, 0xf3, 0x30, 0x23, 0xc1, 0xd2, 0x41, 0x1e, 0xe4,
    0xe1, 0x17, 0xd8, 0xe1, 0x1d, 0xde, 0x01, 0x1e, 0x66, 0x48, 0x19, 0x3b, 0xb0, 0x83, 0x3d, 0xb4,
    0x83, 0x1b, 0x84, 0xc3, 0x38, 0x8c, 0x43, 0x39, 0xcc, 0xc3, 0x3c, 0xb8, 0xc1, 0x39, 0xc8, 0xc3,
    0x3b, 0xd4, 0x03, 0x3c, 0xcc, 0x48, 0xb4, 0x71, 0x08, 0x07, 0x76, 0x60, 0x07, 0x71, 0x08, 0x87,
    0x71, 0x58, 0x87, 0x19, 0xdb, 0xc6, 0x0e, 0xec, 0x60, 0x0f, 0xed, 0xe0, 0x06, 0xf0, 0x20, 0x0f,
    0xe5, 0x30, 0x0f, 0xe5, 0x20, 0x0f, 0xf6, 0x50, 0x0e, 0x6e, 0x10, 0x0e, 0xe3, 0x30, 0x0e, 0xe5,
    0x30, 0x0f, 0xf3, 0xe0, 0x06, 0xe9, 0xe0, 0x0e, 0xe4, 0x50, 0x0e, 0xf8, 0x30, 0x23, 0xe2, 0xec,
    0x61, 0x1c, 0xc2, 0x81, 0x1d, 0xd8, 0xe1, 0x17, 0xec, 0x21, 0x1d, 0xe6, 0x21, 0x1d, 0xc4, 0x21,
    0x1d, 0xd8, 0x21, 0x1d, 0xe8, 0x21, 0x1f, 0x66, 0x20, 0x9d, 0x3b, 0xbc, 0x43, 0x3d, 0xb8, 0x03,
    0x39, 0x94, 0x83, 0x39, 0xcc, 0x58, 0xbc, 0x70, 0x70, 0x07, 0x77, 0x78, 0x07, 0x7a, 0x08, 0x07,
    0x7a, 0x48, 0x87, 0x77, 0x70, 0x87, 0x19, 0xcb, 0xe7, 0x0e, 0xef, 0x30, 0x0f, 0xe1, 0xe0, 0x0e,
    0xe9, 0x40, 0x0f, 0xe9, 0xa0, 0x0f, 0xe5, 0x30, 0xc3, 0x01, 0x03, 0x73, 0xa8, 0x07, 0x77, 0x18,
    0x87, 0x5f, 0x98, 0x87, 0x70, 0x70, 0x87, 0x74, 0xa0, 0x87, 0x74, 0xd0, 0x87, 0x72, 0x98, 0x81,
    0x84, 0x41, 0x39, 0xe0, 0xc3, 0x38, 0xb0, 0x43, 0x3d, 0x90, 0x43, 0x39, 0xcc, 0x40, 0xc4, 0xa0,
    0x1d, 0xca, 0xa1, 0x1d, 0xe0, 0x41, 0x1e, 0xde, 0xc1, 0x1c, 0x66, 0x24, 0x63, 0x30, 0x0e, 0xe1,
    0xc0, 0x0e, 0xec, 0x30, 0x0f, 0xe9, 0x40, 0x0f, 0xe5, 0x30, 0x43, 0x21, 0x83, 0x75, 0x18, 0x07,
    0x73, 0x48, 0x87, 0x5f, 0xa0, 0x87, 0x7c, 0x80, 0x87, 0x72, 0x98, 0xb1, 0x94, 0x01, 0x3c, 0x8c,
    0xc3, 0x3c, 0x94, 0xc3, 0x38, 0xd0, 0x43, 0x3a, 0xbc, 0x83, 0x3b, 0xcc, 0xc3, 0x8c, 0xc5, 0x0c,
    0x48, 0x21, 0x15, 0x42, 0x61, 0x1e, 0xe6, 0x21, 0x1d, 0xce, 0xc1, 0x1d, 0x52, 0x81, 0x14, 0x66,
    0x4c, 0x67, 0x30, 0x0e, 0xef, 0x20, 0x0f, 0xef, 0xe0, 0x06, 0xef, 0x50, 0x0f, 0xf4, 0x30, 0x0f,
    0xe9, 0x40, 0x0e, 0xe5, 0xe0, 0x06, 0xe6, 0x20, 0x0f, 0xe1, 0xd0, 0x0e, 0xe5, 0x30, 0xa3, 0x40,
    0x83, 0x76, 0x68, 0x07, 0x79, 0x08, 0x07, 0x00, 0x79, 0x20, 0x00, 0x00, 0x3a, 0x00, 0x00, 0x00,
    0x72, 0x1e, 0x48, 0x20, 0x43, 0x88, 0x0c, 0x19, 0x09, 0x72, 0x32, 0x48, 0x20, 0x23, 0x81, 0x8c,
    0x91, 0x91, 0xd1, 0x44, 0xa0, 0x10, 0x28, 0x64, 0x3c, 0x31, 0x32, 0x42, 0x8e, 0x90, 0x21, 0xa3,
    0x98, 0x20, 0xb8, 0x00, 0x4c, 0x64, 0x30, 0x48, 0x43, 0x0c, 0x05, 0x00, 0x61, 0x69, 0x72, 0x2e,
    0x70, 0x6f, 0x73, 0x69, 0x74, 0x69, 0x6f, 0x6e, 0x61, 0x69, 0x72, 0x2e, 0x61, 0x72, 0x67, 0x5f,
    0x74, 0x79, 0x70, 0x65, 0x5f, 0x6e, 0x61, 0x6d, 0x65, 0x66, 0x6c, 0x6f, 0x61, 0x74, 0x34, 0x61,
    0x69, 0x72, 0x2e, 0x61, 0x72, 0x67, 0x5f, 0x6e, 0x61, 0x6d, 0x65, 0x70, 0x6f, 0x73, 0x69, 0x74,
    0x69, 0x6f, 0x6e, 0x61, 0x69, 0x72, 0x2e, 0x76, 0x65, 0x72, 0x74, 0x65, 0x78, 0x5f, 0x69, 0x64,
    0x75, 0x69, 0x6e, 0x74, 0x76, 0x69, 0x64, 0x4d, 0x65, 0x74, 0x61, 0x6c, 0x23, 0x08, 0x00, 0x30,
    0x82, 0x30, 0x04, 0x23, 0x08, 0x83, 0x30, 0x82, 0x30, 0x0c, 0x23, 0x08, 0x03, 0x31, 0x43, 0x11,
    0x08, 0x03, 0x51, 0xcc, 0x10, 0x3c, 0x33, 0x18, 0x8b, 0x21, 0x1c, 0x04, 0x32, 0x43, 0x10, 0xcd,
    0x30, 0x28, 0x90, 0x34, 0xc3, 0xc0, 0x34, 0xcb, 0x0c, 0x44, 0xe2, 0x2c, 0x8b, 0x8c, 0x04, 0x26,
    0x28, 0x95, 0xb0, 0x34, 0x39, 0x17, 0xbb, 0x32, 0x39, 0xba, 0x32, 0xbc, 0x51, 0x02, 0x29, 0x97,
    0xb0, 0x34, 0x39, 0x17, 0xbb, 0x32, 0xb9, 0xb9, 0xb4, 0x37, 0xb7, 0x51, 0x82, 0x29, 0xa9, 0xb0,
    0x34, 0x39, 0x17, 0xb6, 0x30, 0xb7, 0xb3, 0xba, 0xb0, 0xb3, 0xb2, 0x2f, 0xbb, 0x32, 0xb9, 0xb9,
    0xb4, 0x37, 0xb7, 0x51, 0x02, 0x0a, 0x00, 0x00, 0xa9, 0x18, 0x00, 0x00, 0x2d, 0x00, 0x00, 0x00,
    0x0b, 0x0a, 0x72, 0x28, 0x87, 0x77, 0x80, 0x07, 0x7a, 0x58, 0x70, 0x98, 0x43, 0x3d, 0xb8, 0xc3,
    0x38, 0xb0, 0x43, 0x39, 0xd0, 0xc3, 0x82, 0xe6, 0x1c, 0xc6, 0xa1, 0x0d, 0xe8, 0x41, 0x1e, 0xc2,
    0xc1, 0x1d, 0xe6, 0x21, 0x1d, 0xe8, 0x21, 0x1d, 0xde, 0xc1, 0x1d, 0x16, 0x34, 0xe3, 0x60, 0x0e,
    0xe7, 0x50, 0x0f, 0xe1, 0x20, 0x0f, 0xe4, 0x40, 0x0f, 0xe1, 0x20, 0x0f, 0xe7, 0x50, 0x0e, 0xf4,
    0xb0, 0x80, 0x81, 0x07, 0x79, 0x28, 0x87, 0x70, 0x60, 0x07, 0x76, 0x78, 0x87, 0x71, 0x08, 0x07,
    0x7a, 0x28, 0x07, 0x72, 0x58, 0x70, 0x9c, 0xc3, 0x38, 0xb4, 0x01, 0x3b, 0xa4, 0x83, 0x3d, 0x94,
    0xc3, 0x02, 0x6b, 0x1c, 0xd8, 0x21, 0x1c, 0xdc, 0xe1, 0x1c, 0xdc, 0x20, 0x1c, 0xe4, 0x61, 0x1c,
    0xdc, 0x20, 0x1c, 0xe8, 0x81, 0x1e, 0xc2, 0x61, 0x1c, 0xd0, 0xa1, 0x1c, 0xc8, 0x61, 0x1c, 0xc2,
    0x81, 0x1d, 0xd8, 0x61, 0xc1, 0x01, 0x0f, 0xf4, 0x20, 0x0f, 0xe1, 0x50, 0x0f, 0xf4, 0x80, 0x0e,
    0x0b, 0x88, 0x75, 0x18, 0x07, 0x73, 0x48, 0x87, 0x05, 0xcf, 0x38, 0xbc, 0x83, 0x3b, 0xd8, 0x43,
    0x39, 0xc8, 0xc3, 0x39, 0x94, 0x83, 0x3b, 0x8c, 0x43, 0x39, 0x8c, 0x03, 0x3d, 0xc8, 0x03, 0x3b,
    0x00, 0x00, 0x00, 0x00, 0xd1, 0x10, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x07, 0xcc, 0x3c, 0xa4,
    0x83, 0x3b, 0x9c, 0x03, 0x3b, 0x94, 0x03, 0x3d, 0xa0, 0x83, 0x3c, 0x94, 0x43, 0x38, 0x90, 0xc3,
    0x01, 0x00, 0x00, 0x00, 0x61, 0x20, 0x00, 0x00, 0x1c, 0x00, 0x00, 0x00, 0x13, 0x04, 0x41, 0x2c,
    0x10, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x34, 0x25, 0x40, 0x31, 0x46, 0x00, 0x82, 0x20,
    0x48, 0x82, 0xc1, 0x18, 0x01, 0x08, 0x82, 0x20, 0xfe, 0x0b, 0x24, 0x63, 0x11, 0x00, 0x00, 0x80,
    0x20, 0x08, 0xe2, 0x1f, 0x00, 0x00, 0x00, 0x00, 0xc3, 0x0d, 0x05, 0x01, 0x06, 0xd3, 0x0d, 0xc4,
    0x10, 0x0c, 0x37, 0x1c, 0x0a, 0x18, 0x4c, 0x37, 0x18, 0x45, 0x30, 0xc7, 0x50, 0x0c, 0xcd, 0x1c,
    0x43, 0x20, 0x24, 0x1c, 0x84, 0x03, 0x01, 0x00, 0x07, 0x00, 0x00, 0x00, 0xb6, 0x10, 0x5c, 0xe6,
    0x20, 0x54, 0xb4, 0x15, 0x0c, 0x15, 0x32, 0x98, 0x82, 0x70, 0xd1, 0xd6, 0x10, 0x60, 0xc6, 0x20,
    0x60, 0xb4, 0x3d, 0x08, 0x55, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x71, 0x20, 0x00, 0x00,
    0x03, 0x00, 0x00, 0x00, 0x32, 0x0e, 0x10, 0x22, 0x84, 0x00, 0xe0, 0x03, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x65, 0x0c, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00, 0x12, 0x03, 0x94, 0xf0,
    0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
    0x4c, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x58, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x12, 0x00, 0x00, 0x00, 0x1c, 0x00, 0x00, 0x00, 0x2e, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00,
    0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
    0x00, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5d, 0x0c, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00,
    0x12, 0x03, 0x94, 0x75, 0x00, 0x00, 0x00, 0x00, 0x73, 0x6f, 0x6c, 0x69, 0x64, 0x5f, 0x76, 0x65,
    0x72, 0x74, 0x65, 0x78, 0x31, 0x39, 0x2e, 0x31, 0x2e, 0x31, 0x61, 0x69, 0x72, 0x36, 0x34, 0x5f,
    0x76, 0x32, 0x38, 0x2d, 0x61, 0x70, 0x70, 0x6c, 0x65, 0x2d, 0x6d, 0x61, 0x63, 0x6f, 0x73, 0x78,
    0x32, 0x36, 0x2e, 0x30, 0x2e, 0x30, 0x3c, 0x73, 0x74, 0x64, 0x69, 0x6e, 0x3e, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

pub(crate) const TEST_SOLID_FRAGMENT_AIR: &[u8] = &[
    0xde, 0xc0, 0x17, 0x0b, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x4c, 0x08, 0x00, 0x00,
    0xff, 0xff, 0xff, 0xff, 0x42, 0x43, 0xc0, 0xde, 0x35, 0x14, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00,
    0x62, 0x0c, 0x30, 0x24, 0x4a, 0x59, 0xbe, 0x66, 0xdd, 0xfb, 0xb5, 0x5f, 0x0b, 0x51, 0x80, 0x4c,
    0x01, 0x00, 0x00, 0x00, 0x21, 0x0c, 0x00, 0x00, 0xd5, 0x01, 0x00, 0x00, 0x0b, 0x02, 0x21, 0x00,
    0x02, 0x00, 0x00, 0x00, 0x19, 0x00, 0x00, 0x00, 0x07, 0x81, 0x23, 0x91, 0x41, 0xc8, 0x04, 0x49,
    0x06, 0x10, 0x32, 0x39, 0x92, 0x01, 0x84, 0x0c, 0x25, 0x05, 0x08, 0x19, 0x1e, 0x04, 0x8b, 0x62,
    0x80, 0x0c, 0x45, 0x02, 0x42, 0x92, 0x0b, 0x42, 0x64, 0x10, 0x32, 0x14, 0x38, 0x08, 0x18, 0x4b,
    0x0a, 0x32, 0x32, 0x88, 0x48, 0x70, 0xc4, 0x21, 0x23, 0x44, 0x12, 0x87, 0x8c, 0x10, 0x41, 0x92,
    0x02, 0x64, 0xc8, 0x08, 0xb1, 0x14, 0x20, 0x43, 0x46, 0x88, 0x20, 0xc9, 0x01, 0x32, 0x32, 0x84,
    0x58, 0x0e, 0x90, 0x91, 0x21, 0x44, 0x90, 0xa1, 0x82, 0xa2, 0x02, 0x19, 0xc3, 0x07, 0xcb, 0x15,
    0x19, 0x32, 0x8c, 0x8c, 0x25, 0x10, 0x1d, 0x3a, 0x74, 0xc8, 0x00, 0x00, 0x89, 0x20, 0x00, 0x00,
    0x0c, 0x00, 0x00, 0x00, 0x22, 0x66, 0x04, 0x10, 0xb2, 0x42, 0x82, 0xc9, 0x10, 0x52, 0x42, 0x82,
    0xc9, 0x90, 0x71, 0xc2, 0x50, 0x48, 0x0a, 0x09, 0x26, 0x43, 0xc6, 0x05, 0x42, 0x32, 0x26, 0x08,
    0x0e, 0x9a, 0x01, 0x18, 0x46, 0x20, 0x82, 0x12, 0x68, 0x20, 0x60, 0x8e, 0x00, 0x0c, 0x46, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x13, 0xb8, 0x70, 0x48, 0x07, 0x79, 0xb0, 0x03, 0x3a, 0xf8, 0x05, 0x7b,
    0x90, 0x03, 0x3c, 0x68, 0x83, 0x70, 0x80, 0x07, 0x78, 0x60, 0x87, 0x72, 0x68, 0x83, 0x76, 0x08,
    0x87, 0x71, 0x78, 0x87, 0x79, 0xc0, 0x07, 0x39, 0xb0, 0x03, 0x37, 0x80, 0x03, 0x37, 0x80, 0x83,
    0x0d, 0xb7, 0x51, 0x0e, 0x6d, 0x00, 0x0f, 0x7a, 0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07,
    0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xe9, 0x10, 0x07, 0x7a, 0x80, 0x07, 0x7a, 0x80, 0x07, 0x6d,
    0x90, 0x0e, 0x78, 0xa0, 0x07, 0x78, 0xa0, 0x07, 0x78, 0xd0, 0x06, 0xe9, 0x10, 0x07, 0x76, 0xa0,
    0x07, 0x71, 0x60, 0x07, 0x7a, 0x10, 0x07, 0x76, 0xd0, 0x06, 0xe9, 0x30, 0x07, 0x72, 0xa0, 0x07,
    0x73, 0x20, 0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xe9, 0x60, 0x07, 0x74, 0xa0, 0x07, 0x76,
    0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xe6, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x73, 0x20,
    0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xe6, 0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07,
    0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xf6, 0x10, 0x07, 0x76, 0xa0, 0x07, 0x71, 0x60, 0x07, 0x7a,
    0x10, 0x07, 0x76, 0xd0, 0x06, 0xf6, 0x20, 0x07, 0x74, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x7a, 0x30,
    0x07, 0x72, 0xd0, 0x06, 0xf6, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x7a, 0x30, 0x07,
    0x72, 0xd0, 0x06, 0xf6, 0x40, 0x07, 0x78, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74,
    0xd0, 0x06, 0xf6, 0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0,
    0x06, 0xf6, 0x90, 0x07, 0x76, 0xa0, 0x07, 0x71, 0x20, 0x07, 0x78, 0xa0, 0x07, 0x71, 0x20, 0x07,
    0x78, 0xd0, 0x06, 0xf6, 0x10, 0x07, 0x72, 0x80, 0x07, 0x7a, 0x10, 0x07, 0x72, 0x80, 0x07, 0x7a,
    0x10, 0x07, 0x72, 0x80, 0x07, 0x6d, 0x60, 0x0f, 0x71, 0x90, 0x07, 0x72, 0xa0, 0x07, 0x72, 0x50,
    0x07, 0x76, 0xa0, 0x07, 0x72, 0x50, 0x07, 0x76, 0xd0, 0x06, 0xf6, 0x20, 0x07, 0x75, 0x60, 0x07,
    0x7a, 0x20, 0x07, 0x75, 0x60, 0x07, 0x7a, 0x20, 0x07, 0x75, 0x60, 0x07, 0x6d, 0x60, 0x0f, 0x75,
    0x10, 0x07, 0x72, 0xa0, 0x07, 0x75, 0x10, 0x07, 0x72, 0xa0, 0x07, 0x75, 0x10, 0x07, 0x72, 0xd0,
    0x06, 0xf6, 0x10, 0x07, 0x70, 0x20, 0x07, 0x74, 0xa0, 0x07, 0x71, 0x00, 0x07, 0x72, 0x40, 0x07,
    0x7a, 0x10, 0x07, 0x70, 0x20, 0x07, 0x74, 0xd0, 0x06, 0xee, 0x80, 0x07, 0x7a, 0x10, 0x07, 0x76,
    0xa0, 0x07, 0x73, 0x20, 0x07, 0x1a, 0x21, 0x4c, 0x0e, 0x0f, 0xde, 0x9c, 0x4e, 0x4e, 0xbb, 0x7d,
    0x43, 0x2a, 0xc0, 0x19, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x1c, 0x40, 0x62, 0x83, 0x40, 0xd1, 0xec, 0x00, 0x00, 0x80, 0x2c, 0x10, 0x06, 0x00, 0x00, 0x00,
    0x32, 0x1e, 0x98, 0x0c, 0x19, 0x11, 0x4c, 0x90, 0x8c, 0x09, 0x26, 0x47, 0xc6, 0x04, 0x43, 0xea,
    0x08, 0x40, 0x11, 0x14, 0x44, 0x21, 0x00, 0x00, 0xb1, 0x18, 0x00, 0x00, 0xc3, 0x00, 0x00, 0x00,
    0x33, 0x08, 0x80, 0x1c, 0xc4, 0xe1, 0x1c, 0x66, 0x14, 0x01, 0x3d, 0x88, 0x43, 0x38, 0x84, 0xc3,
    0x8c, 0x42, 0x80, 0x07, 0x79, 0x78, 0x07, 0x73, 0x98, 0x71, 0x0c, 0xe6, 0x00, 0x0f, 0xed, 0x10,
    0x0e, 0xf4, 0x80, 0x0e, 0x33, 0x0c, 0x42, 0x1e, 0xc2, 0xc1, 0x1d, 0xce, 0xa1, 0x1c, 0x66, 0x30,
    0x05, 0x3d, 0x88, 0x43, 0x38, 0x84, 0x83, 0x1b, 0xcc, 0x03, 0x3d, 0xc8, 0x43, 0x3d, 0x8c, 0x03,
    0x3d, 0xcc, 0x78, 0x8c, 0x74, 0x70, 0x07, 0x7b, 0x08, 0x07, 0x79, 0x48, 0x87, 0x70, 0x70, 0x07,
    0x7a, 0x70, 0x03, 0x76, 0x78, 0x87, 0x70, 0x20, 0x87, 0x19, 0xcc, 0x11, 0x0e, 0xec, 0x90, 0x0e,
    0xe1, 0x30, 0x0f, 0x6e, 0x30, 0x0f, 0xe3, 0xf0, 0x0e, 0xf0, 0x50, 0x0e, 0x33, 0x10, 0xc4, 0x1d,
    0xde, 0x21, 0x1c, 0xd8, 0x21, 0x1d, 0xc2, 0x61, 0x1e, 0x66, 0x30, 0x89, 0x3b, 0xbc, 0x83, 0x3b,
    0xd0, 0x43, 0x39, 0xb4, 0x03, 0x3c, 0xbc, 0x83, 0x3c, 0x84, 0x03, 0x3b, 0xcc, 0xf0, 0x14, 0x76,
    0x60, 0x07, 0x7b, 0x68, 0x07, 0x37, 0x68, 0x87, 0x72, 0x68, 0x07, 0x37, 0x80, 0x87, 0x70, 0x90,
    0x87, 0x70, 0x60, 0x07, 0x76, 0x28, 0x07, 0x76, 0xf8, 0x05, 0x76, 0x78, 0x87, 0x77, 0x80, 0x87,
    0x5f, 0x08, 0x87, 0x71, 0x18, 0x87, 0x72, 0x98, 0x87, 0x79, 0x98, 0x81, 0x2c, 0xee, 0xf0, 0x0e,
    0xee, 0xe0, 0x0e, 0xf5, 0xc0, 0x0e, 0xec, 0x30, 0x03, 0x62, 0xc8, 0xa1, 0x1c, 0xe4, 0xa1, 0x1c,
    0xcc, 0xa1, 0x1c, 0xe4, 0xa1, 0x1c, 0xdc, 0x61, 0x1c, 0xca, 0x21, 0x1c, 0xc4, 0x81, 0x1d, 0xca,
    0x61, 0x06, 0xd6, 0x90, 0x43, 0x39, 0xc8, 0x43, 0x39, 0x98, 0x43, 0x39, 0xc8, 0x43, 0x39, 0xb8,
    0xc3, 0x38, 0x94, 0x43, 0x38, 0x88, 0x03, 0x3b, 0x94, 0xc3, 0x2f, 0xbc, 0x83, 0x3c, 0xfc, 0x82,
    0x3b, 0xd4, 0x03, 0x3b, 0xb0, 0xc3, 0x0c, 0xc7, 0x69, 0x87, 0x70, 0x58, 0x87, 0x72, 0x70, 0x83,
    0x74, 0x68, 0x07, 0x78, 0x60, 0x87, 0x74, 0x18, 0x87, 0x74, 0xa0, 0x87, 0x19, 0xce, 0x53, 0x0f,
    0xee, 0x00, 0x0f, 0xf2, 0x50, 0x0e, 0xe4, 0x90, 0x0e, 0xe3, 0x40, 0x0f, 0xe1, 0x20, 0x0e, 0xec,
    0x50, 0x0e, 0x33, 0x20, 0x28, 0x1d, 0xdc, 0xc1, 0x1e, 0xc2, 0x41, 0x1e, 0xd2, 0x21, 0x1c, 0xdc,
    0x81, 0x1e, 0xdc, 0xe0, 0x1c, 0xe4, 0xe1, 0x1d, 0xea, 0x01, 0x1e, 0x66, 0x18, 0x51, 0x38, 0xb0,
    0x43, 0x3a, 0x9c, 0x83, 0x3b, 0xcc, 0x50, 0x24, 0x76, 0x60, 0x07, 0x7b, 0x68, 0x07, 0x37, 0x60,
    0x87, 0x77, 0x78, 0x07, 0x78, 0x98, 0x51, 0x4c, 0xf4, 0x90, 0x0f, 0xf0, 0x50, 0x0e, 0x33, 0x1e,
    0x6a, 0x1e, 0xca, 0x61, 0x1c, 0xe8, 0x21, 0x1d, 0xde, 0xc1, 0x1d, 0x7e, 0x01, 0x1e, 0xe4, 0xa1,
    0x1c, 0xcc, 0x21, 0x1d, 0xf0, 0x61, 0x06, 0x54, 0x85, 0x83, 0x38, 0xcc, 0xc3, 0x3b, 0xb0, 0x43,
    0x3d, 0xd0, 0x43, 0x39, 0xfc, 0xc2, 0x3c, 0xe4, 0x43, 0x3b, 0x88, 0xc3, 0x3b, 0xb0, 0xc3, 0x8c,
    0xc5, 0x0a, 0x87, 0x79, 0x98, 0x87, 0x77, 0x18, 0x87, 0x74, 0x08, 0x07, 0x7a, 0x28, 0x07, 0x72,
    0x98, 0x81, 0x5c, 0xe3, 0x10, 0x0e, 0xec, 0xc0, 0x0e, 0xe5, 0x50, 0x0e, 0xf3, 0x30, 0x23, 0xc1,
    0xd2, 0x41, 0x1e, 0xe4, 0xe1, 0x17, 0xd8, 0xe1, 0x1d, 0xde, 0x01, 0x1e, 0x66, 0x48, 0x19, 0x3b,
    0xb0, 0x83, 0x3d, 0xb4, 0x83, 0x1b, 0x84, 0xc3, 0x38, 0x8c, 0x43, 0x39, 0xcc, 0xc3, 0x3c, 0xb8,
    0xc1, 0x39, 0xc8, 0xc3, 0x3b, 0xd4, 0x03, 0x3c, 0xcc, 0x48, 0xb4, 0x71, 0x08, 0x07, 0x76, 0x60,
    0x07, 0x71, 0x08, 0x87, 0x71, 0x58, 0x87, 0x19, 0xdb, 0xc6, 0x0e, 0xec, 0x60, 0x0f, 0xed, 0xe0,
    0x06, 0xf0, 0x20, 0x0f, 0xe5, 0x30, 0x0f, 0xe5, 0x20, 0x0f, 0xf6, 0x50, 0x0e, 0x6e, 0x10, 0x0e,
    0xe3, 0x30, 0x0e, 0xe5, 0x30, 0x0f, 0xf3, 0xe0, 0x06, 0xe9, 0xe0, 0x0e, 0xe4, 0x50, 0x0e, 0xf8,
    0x30, 0x23, 0xe2, 0xec, 0x61, 0x1c, 0xc2, 0x81, 0x1d, 0xd8, 0xe1, 0x17, 0xec, 0x21, 0x1d, 0xe6,
    0x21, 0x1d, 0xc4, 0x21, 0x1d, 0xd8, 0x21, 0x1d, 0xe8, 0x21, 0x1f, 0x66, 0x20, 0x9d, 0x3b, 0xbc,
    0x43, 0x3d, 0xb8, 0x03, 0x39, 0x94, 0x83, 0x39, 0xcc, 0x58, 0xbc, 0x70, 0x70, 0x07, 0x77, 0x78,
    0x07, 0x7a, 0x08, 0x07, 0x7a, 0x48, 0x87, 0x77, 0x70, 0x87, 0x19, 0xcb, 0xe7, 0x0e, 0xef, 0x30,
    0x0f, 0xe1, 0xe0, 0x0e, 0xe9, 0x40, 0x0f, 0xe9, 0xa0, 0x0f, 0xe5, 0x30, 0xc3, 0x01, 0x03, 0x73,
    0xa8, 0x07, 0x77, 0x18, 0x87, 0x5f, 0x98, 0x87, 0x70, 0x70, 0x87, 0x74, 0xa0, 0x87, 0x74, 0xd0,
    0x87, 0x72, 0x98, 0x81, 0x84, 0x41, 0x39, 0xe0, 0xc3, 0x38, 0xb0, 0x43, 0x3d, 0x90, 0x43, 0x39,
    0xcc, 0x40, 0xc4, 0xa0, 0x1d, 0xca, 0xa1, 0x1d, 0xe0, 0x41, 0x1e, 0xde, 0xc1, 0x1c, 0x66, 0x24,
    0x63, 0x30, 0x0e, 0xe1, 0xc0, 0x0e, 0xec, 0x30, 0x0f, 0xe9, 0x40, 0x0f, 0xe5, 0x30, 0x43, 0x21,
    0x83, 0x75, 0x18, 0x07, 0x73, 0x48, 0x87, 0x5f, 0xa0, 0x87, 0x7c, 0x80, 0x87, 0x72, 0x98, 0xb1,
    0x94, 0x01, 0x3c, 0x8c, 0xc3, 0x3c, 0x94, 0xc3, 0x38, 0xd0, 0x43, 0x3a, 0xbc, 0x83, 0x3b, 0xcc,
    0xc3, 0x8c, 0xc5, 0x0c, 0x48, 0x21, 0x15, 0x42, 0x61, 0x1e, 0xe6, 0x21, 0x1d, 0xce, 0xc1, 0x1d,
    0x52, 0x81, 0x14, 0x66, 0x4c, 0x67, 0x30, 0x0e, 0xef, 0x20, 0x0f, 0xef, 0xe0, 0x06, 0xef, 0x50,
    0x0f, 0xf4, 0x30, 0x0f, 0xe9, 0x40, 0x0e, 0xe5, 0xe0, 0x06, 0xe6, 0x20, 0x0f, 0xe1, 0xd0, 0x0e,
    0xe5, 0x30, 0xa3, 0x40, 0x83, 0x76, 0x68, 0x07, 0x79, 0x08, 0x07, 0x00, 0x79, 0x20, 0x00, 0x00,
    0x30, 0x00, 0x00, 0x00, 0x72, 0x1e, 0x48, 0x20, 0x43, 0x88, 0x0c, 0x19, 0x09, 0x72, 0x32, 0x48,
    0x20, 0x23, 0x81, 0x8c, 0x91, 0x91, 0xd1, 0x44, 0xa0, 0x10, 0x28, 0x64, 0x3c, 0x31, 0x32, 0x42,
    0x8e, 0x90, 0x21, 0xa3, 0x48, 0x10, 0x71, 0x00, 0x51, 0x64, 0x14, 0x00, 0x61, 0x69, 0x72, 0x2e,
    0x72, 0x65, 0x6e, 0x64, 0x65, 0x72, 0x5f, 0x74, 0x61, 0x72, 0x67, 0x65, 0x74, 0x61, 0x69, 0x72,
    0x2e, 0x61, 0x72, 0x67, 0x5f, 0x74, 0x79, 0x70, 0x65, 0x5f, 0x6e, 0x61, 0x6d, 0x65, 0x66, 0x6c,
    0x6f, 0x61, 0x74, 0x34, 0x4d, 0x65, 0x74, 0x61, 0x6c, 0x00, 0x00, 0x00, 0x23, 0x08, 0x00, 0x30,
    0x82, 0x50, 0x04, 0x23, 0x08, 0x85, 0x30, 0x82, 0x50, 0x0c, 0x23, 0x08, 0x05, 0x31, 0x43, 0x11,
    0x18, 0x86, 0x30, 0xcc, 0x10, 0x28, 0x33, 0x00, 0x33, 0x0c, 0xc5, 0xc2, 0xcc, 0x30, 0x1c, 0x88,
    0x31, 0x03, 0x41, 0x24, 0x86, 0x21, 0x23, 0x81, 0x09, 0x4a, 0x26, 0x2c, 0x4d, 0xce, 0xc5, 0x4c,
    0x2e, 0xec, 0xac, 0xad, 0xcc, 0x8d, 0x6e, 0x94, 0x80, 0xc9, 0x25, 0x2c, 0x4d, 0xce, 0xc5, 0xae,
    0x4c, 0x6e, 0x2e, 0xed, 0xcd, 0x6d, 0x94, 0xa0, 0x49, 0x2a, 0x2c, 0x4d, 0xce, 0x85, 0x2d, 0xcc,
    0xed, 0xac, 0x2e, 0xec, 0xac, 0xec, 0xcb, 0xae, 0x4c, 0x6e, 0x2e, 0xed, 0xcd, 0x6d, 0x94, 0xc0,
    0x01, 0x00, 0x00, 0x00, 0xa9, 0x18, 0x00, 0x00, 0x2d, 0x00, 0x00, 0x00, 0x0b, 0x0a, 0x72, 0x28,
    0x87, 0x77, 0x80, 0x07, 0x7a, 0x58, 0x70, 0x98, 0x43, 0x3d, 0xb8, 0xc3, 0x38, 0xb0, 0x43, 0x39,
    0xd0, 0xc3, 0x82, 0xe6, 0x1c, 0xc6, 0xa1, 0x0d, 0xe8, 0x41, 0x1e, 0xc2, 0xc1, 0x1d, 0xe6, 0x21,
    0x1d, 0xe8, 0x21, 0x1d, 0xde, 0xc1, 0x1d, 0x16, 0x34, 0xe3, 0x60, 0x0e, 0xe7, 0x50, 0x0f, 0xe1,
    0x20, 0x0f, 0xe4, 0x40, 0x0f, 0xe1, 0x20, 0x0f, 0xe7, 0x50, 0x0e, 0xf4, 0xb0, 0x80, 0x81, 0x07,
    0x79, 0x28, 0x87, 0x70, 0x60, 0x07, 0x76, 0x78, 0x87, 0x71, 0x08, 0x07, 0x7a, 0x28, 0x07, 0x72,
    0x58, 0x70, 0x9c, 0xc3, 0x38, 0xb4, 0x01, 0x3b, 0xa4, 0x83, 0x3d, 0x94, 0xc3, 0x02, 0x6b, 0x1c,
    0xd8, 0x21, 0x1c, 0xdc, 0xe1, 0x1c, 0xdc, 0x20, 0x1c, 0xe4, 0x61, 0x1c, 0xdc, 0x20, 0x1c, 0xe8,
    0x81, 0x1e, 0xc2, 0x61, 0x1c, 0xd0, 0xa1, 0x1c, 0xc8, 0x61, 0x1c, 0xc2, 0x81, 0x1d, 0xd8, 0x61,
    0xc1, 0x01, 0x0f, 0xf4, 0x20, 0x0f, 0xe1, 0x50, 0x0f, 0xf4, 0x80, 0x0e, 0x0b, 0x88, 0x75, 0x18,
    0x07, 0x73, 0x48, 0x87, 0x05, 0xcf, 0x38, 0xbc, 0x83, 0x3b, 0xd8, 0x43, 0x39, 0xc8, 0xc3, 0x39,
    0x94, 0x83, 0x3b, 0x8c, 0x43, 0x39, 0x8c, 0x03, 0x3d, 0xc8, 0x03, 0x3b, 0x00, 0x00, 0x00, 0x00,
    0xd1, 0x10, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x07, 0xcc, 0x3c, 0xa4, 0x83, 0x3b, 0x9c, 0x03,
    0x3b, 0x94, 0x03, 0x3d, 0xa0, 0x83, 0x3c, 0x94, 0x43, 0x38, 0x90, 0xc3, 0x01, 0x00, 0x00, 0x00,
    0x61, 0x20, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x13, 0x04, 0x41, 0x2c, 0x10, 0x00, 0x00, 0x00,
    0x04, 0x00, 0x00, 0x00, 0xa4, 0xb1, 0x08, 0x00, 0x04, 0x41, 0x10, 0xff, 0x00, 0x10, 0x04, 0x41,
    0xfc, 0x03, 0x00, 0x00, 0x1c, 0x00, 0x00, 0x00, 0x71, 0x20, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00,
    0x32, 0x0e, 0x10, 0x22, 0x84, 0x00, 0xcf, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x65, 0x0c, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00, 0x12, 0x03, 0x94, 0xf0, 0x00, 0x00, 0x00, 0x00,
    0x03, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x4c, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00,
    0x1c, 0x00, 0x00, 0x00, 0x30, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x00, 0x24, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x5d, 0x0c, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x12, 0x03, 0x94, 0x77,
    0x00, 0x00, 0x00, 0x00, 0x73, 0x6f, 0x6c, 0x69, 0x64, 0x5f, 0x66, 0x72, 0x61, 0x67, 0x6d, 0x65,
    0x6e, 0x74, 0x31, 0x39, 0x2e, 0x31, 0x2e, 0x31, 0x61, 0x69, 0x72, 0x36, 0x34, 0x5f, 0x76, 0x32,
    0x38, 0x2d, 0x61, 0x70, 0x70, 0x6c, 0x65, 0x2d, 0x6d, 0x61, 0x63, 0x6f, 0x73, 0x78, 0x32, 0x36,
    0x2e, 0x30, 0x2e, 0x30, 0x3c, 0x73, 0x74, 0x64, 0x69, 0x6e, 0x3e, 0x00, 0x00, 0x00, 0x00, 0x00,
];

fn test_compute_pipeline_cpl(fn_ref: u32) -> Vec<u8> {
    let mut cpl = vec![2u8, 0, 4];
    cpl.extend_from_slice(&fn_ref.to_le_bytes());
    cpl.push(2);
    cpl.push(4);
    let label_off = u32::try_from(cpl.len() + 4).expect("label_off fits u32");
    cpl.extend_from_slice(&label_off.to_le_bytes());
    cpl.extend_from_slice(b"write_tag_pipe\0");
    cpl
}

fn build_compute_dispatch_seg(cp_ref: u32, out_buf_ref: u32) -> Vec<u8> {
    let mut set_buf_pay = Vec::new();
    set_buf_pay.extend_from_slice(&0u32.to_le_bytes());
    set_buf_pay.extend_from_slice(&1u32.to_le_bytes());
    set_buf_pay.extend_from_slice(&out_buf_ref.to_le_bytes());
    set_buf_pay.extend_from_slice(&0u64.to_le_bytes());
    let mut disp_pay = Vec::new();
    for v in [2u64, 1, 1, 4, 1, 1] {
        disp_pay.extend_from_slice(&v.to_le_bytes());
    }
    build_test_segment_block(
        1,
        0,
        0,
        &[
            make_cmd_packet(208, &cp_ref.to_le_bytes()),
            make_cmd_packet(203, &set_buf_pay),
            make_cmd_packet(200, &disp_pay),
        ]
        .concat(),
    )
}

#[test]
fn live_lavapipe_compute_air_shader_dispatch() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let (fn_ref, fn_name, fn_stage) = host
        .new_function(pref, TEST_COMPUTE_WRITE_TAG_AIR)
        .expect("new_function");
    assert_eq!(fn_name, "write_tag");
    assert_eq!(fn_stage, FunctionStage::Kernel);

    let (cp_ref, label, reply24) = host
        .new_compute_pipeline(pref, &test_compute_pipeline_cpl(fn_ref))
        .expect("compute pipeline");
    assert_eq!(label, "write_tag_pipe");
    assert_eq!(u32_le(&reply24, 0), Ok(cp_ref));
    assert!(u16_le(&reply24, 8).expect("max_threads") > 0);

    let out_fd = crate::protocol::create_memfd_with_bytes("compute-out", &[0u8; 64], 4096);
    let (out_buf_ref, _) = host
        .new_buffer(pref, 64, 0, 4096, Some(out_fd), &[])
        .expect("out buf");
    let seg_c = build_compute_dispatch_seg(cp_ref, out_buf_ref);
    let cres = host
        .submit_command_buffer(pref, queue_ref, 3, 1, &pack_test_segments(&[seg_c]))
        .expect("compute submit");
    assert_eq!(cres.status, 4);
    assert_eq!(cres.dispatches, 1);
    let out_bytes = host
        .sync_buffer_out(pref, out_buf_ref, 64)
        .expect("compute sync_out");
    for i in 0..8usize {
        let idx_u32 = u32::try_from(i).expect("idx fits u32");
        assert_eq!(u32_le(&out_bytes, i * 4), Ok(4660 + idx_u32));
    }

    assert!(Library::parse(&build_test_metallib(&[("v", 0)])).is_ok());
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn decode_metallib_enum_reexports_match() {
    assert_eq!(
        (
            BlendFactor::One,
            BlendOperation::Add,
            ColorWriteMask::ALL,
            PrimitiveTopologyClass::Triangle,
            TessellationControlPointIndexType::UInt16,
            TessellationFactorFormat::Half,
            TessellationFactorStepFunction::Constant,
            TessellationPartitionMode::Pow2,
            Winding::Clockwise,
        ),
        (
            BlendFactor::One,
            BlendOperation::Add,
            ColorWriteMask::ALL,
            PrimitiveTopologyClass::Triangle,
            TessellationControlPointIndexType::UInt16,
            TessellationFactorFormat::Half,
            TessellationFactorStepFunction::Constant,
            TessellationPartitionMode::Pow2,
            Winding::Clockwise,
        )
    );
}

fn build_present_payload(w: u32, h: u32, stride: u32, rect: [u32; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&stride.to_le_bytes());
    out.extend_from_slice(&24u32.to_le_bytes());
    for v in rect {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for v in rect {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn verify_shm_ring_doorbell_and_patch(
    listener: &std::os::unix::net::UnixListener,
    shm_path: &Path,
) {
    use std::io::Read;
    let (mut conn, _) = listener.accept().expect("accept doorbell");
    conn.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let mut hdr1 = [0u8; 48];
    let mut hdr2 = [0u8; 48];
    conn.read_exact(&mut hdr1).expect("read doorbell 1");
    conn.read_exact(&mut hdr2).expect("read doorbell 2");
    assert_eq!(u32_le(&hdr2, 0), Ok(crate::display::XSIM_FRAME_MAGIC));
    assert_eq!(u32_le(&hdr2, 4), Ok(crate::display::XSIM_FRAME_VERSION_SHM));
    assert_eq!(u64::from_le_bytes(hdr2[16..24].try_into().unwrap()), 2);

    let shm_bytes = std::fs::read(shm_path).expect("read frames.shm");
    assert_eq!(
        u32_le(&shm_bytes, 0),
        Ok(crate::display::XSIM_FRAME_SHM_MAGIC)
    );
    let slot_cap =
        usize::try_from(u64::from_le_bytes(shm_bytes[16..24].try_into().unwrap())).unwrap();
    let slot = usize::try_from(u32_le(&shm_bytes, 32).unwrap()).unwrap();
    let off = 64 + slot * slot_cap;
    assert_eq!(&shm_bytes[off..off + 4], &[0, 255, 0, 255]);
    assert_eq!(&shm_bytes[off + 8..off + 12], &[0, 0, 255, 255]);
}

#[test]
fn live_lavapipe_present_iosurface_suppresses_readback_and_publishes_shm_ring() {
    use std::os::unix::net::UnixListener;

    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp_dir = PathBuf::from(format!("/tmp/xsim-gpud-present-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp_dir));
    std::fs::create_dir_all(&tmp_dir).expect("mkdir");
    let shm_path = tmp_dir.join("frames.shm");
    let display_sock = tmp_dir.join("display.sock");
    let listener = UnixListener::bind(&display_sock).expect("bind display.sock");

    let host = VulkanHost::open(
        None,
        BackendPreference::Lavapipe,
        4,
        Some(shm_path.clone()),
        Some(display_sock),
    )
    .expect("VulkanHost::open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let tex_raw = make_raw_texture_desc(2, 0x17, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, true, 777).expect("tex");

    let clear1 = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 4, 4, [1.0, 0.0, 0.0, 1.0]),
    );
    let r1 = host
        .submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[clear1]))
        .expect("submit 1");
    assert!(
        r1.gpu_written_textures
            .contains(&(tex_ref | WRITTEN_LAZY_GPU_BIT))
    );

    let arg2 = (u64::from(crate::display::XSIM_FRAME_BGRA) << 32) | 1;
    let p1 = build_present_payload(4, 4, 16, [0, 0, 4, 4]);
    assert_eq!(
        host.present_iosurface(777, 1, arg2, &p1)
            .expect("present 1")
            .1,
        1
    );

    let clear2 = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 1.0, 0.0, 1.0]),
    );
    let r2 = host
        .submit_command_buffer(pref, queue_ref, 2, 1, &pack_test_segments(&[clear2]))
        .expect("submit 2");
    assert_eq!(r2.gpu_written_textures, [] as [u32; 0]);

    let p2 = build_present_payload(4, 4, 16, [0, 0, 2, 2]);
    assert_eq!(
        host.present_iosurface(777, 2, arg2, &p2)
            .expect("present 2")
            .1,
        1
    );
    verify_shm_ring_doorbell_and_patch(&listener, &shm_path);

    let (dmabuf_fd, desc) = host
        .export_presented_dmabuf()
        .expect("export_presented_dmabuf");
    assert_eq!(u64::from_le_bytes(desc[0..8].try_into().unwrap()), 2);
    assert_eq!((u32_le(&desc, 8), u32_le(&desc, 12)), (Ok(4), Ok(4)));
    assert_eq!(dmabuf_fd.is_some(), desc[52] == 1);
    assert!(host.release_process(pref));
    assert!(host.shutdown());
    drop(std::fs::remove_dir_all(&tmp_dir));
}

#[test]
fn live_hardware_dmabuf_export_returns_fd_when_available() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Ok(host) = VulkanHost::open(None, BackendPreference::Hardware, 4, None, None) else {
        return;
    };
    let pref = host.new_process();
    let tex_raw = make_raw_texture_desc(2, 0x17, 80, 16, 16, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, true, 888).expect("tex");
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let seg = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 16, 16, [0.2, 0.4, 0.8, 1.0]),
    );
    host.submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[seg]))
        .expect("submit");
    let payload = build_present_payload(16, 16, 64, [0, 0, 16, 16]);
    let arg2 = (u64::from(crate::display::XSIM_FRAME_BGRA) << 32) | 1;
    let (_, gpu_direct, stats) = host
        .present_iosurface(888, 1, arg2, &payload)
        .expect("present hardware");
    assert_eq!(gpu_direct, 1);
    assert!(
        stats.expect("stats").has_dmabuf,
        "hardware Vulkan must export dma-buf fd"
    );
    let signal = host.displays.signal_for(0, 0);
    let (fd, desc) =
        crate::display::export_presented_dmabuf_since(&signal, 0, 200).expect("export dmabuf");
    assert!(fd.is_some(), "hardware dma-buf fd should duplicate cleanly");
    assert_eq!(u32_le(&desc, 52), Ok(1));
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_lock_split_pipeline_and_present() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let display = host.display_handle();
    let surfaces = host.surfaces_handle();
    let pref = host.new_process();

    let parsed = VulkanHost::parse_function_ir(TEST_COMPUTE_WRITE_TAG_AIR).expect("parse IR");
    let (fn_ref, _, _) = host
        .insert_parsed_function(pref, parsed)
        .expect("insert fn");
    let prep_cp = host
        .prepare_compute_pipeline(pref, &test_compute_pipeline_cpl(fn_ref))
        .expect("prepare cp");
    let compiled_cp = VulkanHost::compile_compute_pipeline(prep_cp).expect("compile cp");
    let (cp_ref, _, _, cp_state) = host
        .commit_compute_pipeline(pref, compiled_cp)
        .expect("commit cp");
    host.finisher_handle().enqueue_compute(cp_state);
    assert!(cp_ref > 0);

    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, true, 999).expect("tex");
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let clear = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 0.5, 1.0, 1.0]),
    );
    host.submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[clear]))
        .expect("submit");

    let src_tex = surfaces
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .resolve_present_source(999)
        .expect("resolve surface");
    assert!(
        surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_presented(999)
    );
    let arg2 = (u64::from(crate::display::XSIM_FRAME_BGRA) << 32) | 1;
    let present_req = DisplayPresenter::decode_present_req(
        1,
        arg2,
        &build_present_payload(4, 4, 16, [0, 0, 4, 4]),
    )
    .expect("decode present");
    let stats = display
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .present_iosurface(&src_tex, &present_req)
        .expect("display present");
    assert!(stats.is_full);
    drop((src_tex, display, surfaces));
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_lock_free_surface_delete_and_detach() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let surfaces = host.surfaces_handle();
    let pref = host.new_process();
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, true, 999).expect("tex");
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let clear = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 0.5, 1.0, 1.0]),
    );
    host.submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[clear]))
        .expect("submit");
    assert!(
        surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resolve_present_source(0)
            .is_none()
    );
    assert!(
        surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resolve_present_source(999)
            .is_some()
    );
    let plan = host
        .prepare_delete_object(pref, 1001, u64::from(tex_ref))
        .expect("prepare delete tex");
    VulkanHost::drain_cbs(&plan.cbs_to_drain).expect("drain cbs");
    host.apply_deferred_releases_sync(plan.deferred);
    assert!(plan.removed);
    assert!(
        surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resolve_present_source(999)
            .is_none()
    );
    drop(surfaces);
    let surfaces_for_drop = host.surfaces_handle();
    let (detached, delta) = host.detach_process(pref).expect("detach process");
    let (tex_idx, samp_idx) =
        VulkanHost::drain_and_drop_process(detached, pref, &surfaces_for_drop);
    drop(surfaces_for_drop);
    host.finish_release_process(tex_idx, samp_idx, delta);
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_lock_split_transfers() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, true, 0).expect("tex");
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let buf_fd = crate::protocol::create_memfd_with_bytes("split-buf", &[0u8; 64], 4096);
    let (buf_ref, _) = host
        .new_buffer(pref, 64, 0, 4096, Some(buf_fd), &[])
        .expect("buf");

    let (cbs_in, sync_buf) = host
        .prepare_sync_buffer(
            &mut host.process(pref).unwrap().lock().unwrap(),
            buf_ref,
            true,
        )
        .expect("prep sync");
    assert_eq!(
        VulkanHost::finish_sync_buffer_in(&cbs_in, &sync_buf, buf_ref, 0, &[9, 8, 7, 6])
            .expect("sync_in"),
        4
    );
    let (cbs_out, sync_buf_out) = host
        .prepare_sync_buffer(
            &mut host.process(pref).unwrap().lock().unwrap(),
            buf_ref,
            false,
        )
        .expect("prep out");
    let out_bytes =
        VulkanHost::finish_sync_buffer_out(&cbs_out, &sync_buf_out, buf_ref, 64).expect("sync_out");
    assert_eq!(&out_bytes[0..4], &[9, 8, 7, 6]);

    let clear = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 0.5, 1.0, 1.0]),
    );
    host.submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[clear]))
        .expect("submit");
    let get_cmd = build_texture_region_cmd(5, tex_ref, [0; 3], [4, 4, 1], (0, 0), (16, 0), &[]);
    let prep_get = host
        .prepare_get_bytes(
            &mut host.process(pref).unwrap().lock().unwrap(),
            &get_cmd,
            64,
        )
        .expect("prep get_bytes");
    let (_, pixels) = VulkanHost::finish_get_bytes(&prep_get).expect("finish get_bytes");
    assert_eq!(&pixels[0..4], &[255, 128, 0, 255]);
    assert!(host.release_process(pref));
    drop((prep_get, cbs_in, sync_buf, cbs_out, sync_buf_out));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_shared_iosurface_cross_process_visibility_and_refcount() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let proc_a = host.new_process();
    let proc_b = host.new_process();
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 2, 2, 1, 0);

    let (tex_a, _, _, share_a) = host
        .new_texture(proc_a, &tex_raw, true, 4242)
        .expect("tex A");
    assert!(share_a.in_shared_pool);
    assert!(!share_a.reused_existing);

    let upload: [u8; 16] = [
        10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    let rep_cmd = build_texture_region_cmd(2, tex_a, [0; 3], [2, 2, 1], (0, 0), (8, 0), &upload);
    host.replace_region(proc_a, &rep_cmd)
        .expect("replace_region");

    let (tex_b, _, _, share_b) = host
        .new_texture(proc_b, &tex_raw, true, 4242)
        .expect("tex B");
    assert!(share_b.in_shared_pool);
    assert!(share_b.reused_existing);

    let get_b = build_texture_region_cmd(5, tex_b, [0; 3], [2, 2, 1], (0, 0), (8, 0), &[]);
    let (_, read_b) = host.get_bytes(proc_b, &get_b, 16).expect("get_bytes B");
    assert_eq!(read_b, upload);

    assert!(host.release_process(proc_a));
    let (_, got_after_a) = host
        .get_bytes(proc_b, &get_b, 16)
        .expect("get_bytes B after A exit");
    assert_eq!(got_after_a, upload);

    assert!(host.release_process(proc_b));
    let proc_c = host.new_process();
    let (_, _, _, share_c) = host
        .new_texture(proc_c, &tex_raw, true, 4242)
        .expect("tex C");
    assert!(share_c.in_shared_pool);
    assert!(!share_c.reused_existing);
    assert!(host.release_process(proc_c));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_async_pipeline_finisher_draws_without_error() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open_with_trace(None, BackendPreference::Lavapipe, 4, None, None, true)
        .expect("open");
    let finisher = host.finisher_handle();
    let proc_ref = host.new_process();
    let parsed = VulkanHost::parse_function_ir(TEST_COMPUTE_WRITE_TAG_AIR).expect("parse IR");
    let (fn_ref, _, _) = host
        .insert_parsed_function(proc_ref, parsed)
        .expect("insert fn");
    let prep = host
        .prepare_compute_pipeline(proc_ref, &test_compute_pipeline_cpl(fn_ref))
        .expect("prep cp");
    let compiled = VulkanHost::compile_compute_pipeline(prep).expect("compile cp");
    let (cp_ref, _, _, state) = host
        .commit_compute_pipeline(proc_ref, compiled)
        .expect("commit");
    finisher.enqueue_compute(state);
    finisher.drain_and_join();
    drop(finisher);
    assert!(cp_ref > 0);
    assert!(host.release_process(proc_ref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_shared_iosurface_lazy_readback() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let surfaces = host.surfaces_handle();
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");

    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, share) = host.new_texture(pref, &tex_raw, true, 5150).expect("tex");
    assert!(share.in_shared_pool);

    let clear = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 0.5, 1.0, 1.0]),
    );
    let res = host
        .submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[clear]))
        .expect("submit");
    assert_eq!(
        res.gpu_written_textures,
        vec![tex_ref | WRITTEN_LAZY_GPU_BIT]
    );
    assert!(
        surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_gpu_dirty(5150)
    );

    let mut prep_rb = host
        .prepare_readback_iosurface(5150, 64, 16)
        .expect("prepare readback")
        .expect("surface exists");
    let pixels = VulkanHost::finish_readback_iosurface(&mut prep_rb, &surfaces).expect("readback");
    assert_eq!(pixels.len(), 64);
    assert_eq!(&pixels[0..4], &[255, 128, 0, 255]);
    assert!(
        !surfaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_gpu_dirty(5150)
    );
    assert!(
        host.prepare_readback_iosurface(999_999, 64, 0)
            .expect("missing ok")
            .is_none()
    );

    drop((prep_rb, surfaces));
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_heap_sizes_are_usable() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    // RealityKit divides by the alignment.
    for (width, storage_mode) in [(64, 0), (65, 2), (1024, 2)] {
        let raw = make_raw_texture_desc(2, 5, 80, width, 33, 1, storage_mode);
        let desc = decode_texture_descriptor(&raw).expect("descriptor");
        let (size, align) = host
            .heap_texture_size_and_align(pref, &desc)
            .expect("texture");
        assert!(align.is_power_of_two());
        assert!(size >= u64::from(width) * 33 * 4);
    }
    assert_eq!(
        host.heap_buffer_size_and_align(pref, 1000).expect("buffer"),
        (1000, 256)
    );
    assert!(host.heap_buffer_size_and_align(pref + 1, 1000).is_err());
}

#[test]
fn live_lavapipe_heap_counts_its_resources() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let heap = host.new_heap(pref, 256 * 1024).expect("heap");
    assert!(host.new_heap(pref, 0).is_err());
    let raw = make_raw_texture_desc(2, 5, 80, 64, 64, 1, 2);
    let texture = host.new_heap_texture(pref, heap, &raw).expect("texture");
    let used = host.heap_usage(pref, heap).expect("usage").1;
    assert!(used >= 64 * 64 * 4);
    // Private storage, as the simulator asks for; 1000 bytes take four times 256.
    let buffer = host
        .new_heap_buffer(pref, heap, 1000, 0x20)
        .expect("buffer");
    assert_eq!(
        host.heap_usage(pref, heap).expect("usage"),
        (256 * 1024, used + 1024)
    );

    let error = host
        .new_heap_buffer(pref, heap, 256 * 1024, 0x20)
        .expect_err("the heap is too full");
    assert!(error.contains("no room"), "{error}");
    assert!(host.new_heap_texture(pref, heap, &raw[..31]).is_err());
    assert!(host.new_heap_buffer(pref, heap + 100, 16, 0x20).is_err());
    assert_eq!(
        host.heap_usage(pref, heap).expect("usage").1,
        used + 1024,
        "a refused resource takes nothing"
    );

    host.make_aliasable(pref, texture).expect("aliasable");
    assert_eq!(host.heap_usage(pref, heap).expect("usage").1, 1024);
    for (op, resource) in [(1001, texture), (1000, buffer)] {
        assert!(
            host.delete_object(pref, op, u64::from(resource))
                .expect("delete")
        );
    }
    assert_eq!(host.heap_usage(pref, heap).expect("usage").1, 0);
    assert!(
        host.delete_object(pref, 1012, u64::from(heap))
            .expect("delete")
    );
    assert!(host.heap_usage(pref, heap).is_err());
}

#[test]
fn live_lavapipe_accepts_heap_use_with_stages_and_slice_hints() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue = host.new_command_queue(pref, 0).expect("queue");
    let raw = make_raw_texture_desc(2, 5, 80, 4, 4, 1, 2);
    let (texture, ..) = host.new_texture(pref, &raw, false, 0).expect("texture");
    let command = |id: u32, payload: &[u8]| {
        let len = u32::try_from(8 + payload.len()).expect("length");
        [&id.to_le_bytes()[..], &len.to_le_bytes(), payload].concat()
    };
    let submit = |render: &[Vec<u8>], blit: &[Vec<u8>]| {
        let clear = build_test_render_pass_clear_cmd(texture, 4, 4, [1.0; 4]);
        let render = [clear, render.concat()].concat();
        let segments = pack_test_segments(&[
            build_test_segment_block(0, 0, 0, &render),
            build_test_segment_block(2, 0, 0, &blit.concat()),
        ]);
        host.submit_command_buffer(pref, queue, 1, 2, &segments)
            .map(|done| done.status)
    };
    // As the app's driver sends them: one heap for two stages, and a scale of 2.
    let heaps = [1, 0, 0, 0, 3, 0, 9, 0, 0, 0, 0, 0];
    let scale = command(123, &2f32.to_le_bytes());
    let hint = [texture.to_le_bytes(), [0; 4]].concat();
    let hints = [command(310, &hint), command(311, &hint)];
    assert_eq!(submit(&[command(27, &heaps), scale], &hints), Ok(4));

    let missing_heaps = [3, 0, 0, 0, 3, 0, 9, 0, 0, 0, 0, 0];
    let refused = submit(&[command(27, &missing_heaps)], &[]);
    assert!(refused.is_err() || refused == Ok(5), "{refused:?}");
    let unknown = [77, 0, 0, 0, 0, 0, 0, 0];
    let refused = submit(&[], &[command(310, &unknown)]);
    assert!(refused.is_err() || refused == Ok(5), "{refused:?}");
}

#[test]
fn live_lavapipe_copies_to_and_from_a_texture_buffer() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue = host.new_command_queue(pref, 0).expect("queue");
    let bytes: Vec<u8> = (0..64).collect();
    let buffer = |name: &str, bytes: &[u8]| {
        let memfd = crate::protocol::create_memfd_with_bytes(name, bytes, 4096);
        host.new_buffer(pref, 64, 0, 4096, Some(memfd), &[])
            .expect("buffer")
            .0
    };
    let source = buffer("row-source", &bytes);
    let target = buffer("row-target", &[0xee; 64]);
    for storage_mode in [0, 2] {
        // A row of 16 RGBA8Unorm texels.
        let raw = make_raw_texture_desc(9, 1, 70, 16, 1, 1, storage_mode);
        let (texture, ..) = host.new_texture(pref, &raw, false, 0).expect("texture");
        let into = |x: u64, width: u64, offset: u64| {
            let mut cmd = vec![0u8; 96];
            cmd[0..4].copy_from_slice(&300u32.to_le_bytes());
            cmd[4..8].copy_from_slice(&96u32.to_le_bytes());
            cmd[8..12].copy_from_slice(&source.to_le_bytes());
            cmd[12..16].copy_from_slice(&texture.to_le_bytes());
            let words = [offset, 64, 64, width, 1, 1, x, 0, 0];
            for (at, word) in (16..).step_by(8).zip(words) {
                cmd[at..at + 8].copy_from_slice(&word.to_le_bytes());
            }
            cmd
        };
        let out = build_test_blit_copy_tex_to_buf_cmd(texture, target, [16, 1, 1], 0, 64, 64);
        // All texels, then the first two again at texel 4.
        let cmds = [into(0, 16, 0), into(4, 2, 0), out].concat();
        let segments = pack_test_segments(&[build_test_segment_block(2, 0, 0, &cmds)]);
        let done = host
            .submit_command_buffer(pref, queue, 1, 1, &segments)
            .expect("copies");
        assert_eq!(done.status, 4);
        let mut expected = bytes.clone();
        expected.copy_within(0..8, 16);
        let copied = host.sync_buffer_out(pref, target, 64).expect("sync");
        assert_eq!(&copied[..64], &expected[..]);

        let past_the_end = pack_test_segments(&[build_test_segment_block(2, 0, 0, &into(9, 8, 0))]);
        let refused = host
            .submit_command_buffer(pref, queue, 2, 1, &past_the_end)
            .map(|done| done.status);
        assert!(refused.is_err() || refused == Ok(5), "{refused:?}");
    }
}

#[test]
fn live_lavapipe_makes_texture_buffers_without_a_buffer() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    // Texture type 9: a row of 300 texels, one to sixteen bytes each.
    for (format, bytes) in [(10, 1), (23, 2), (55, 4), (80, 4), (115, 8), (125, 16)] {
        for storage_mode in [0, 2] {
            let raw = make_raw_texture_desc(9, 1, format, 300, 1, 1, storage_mode);
            let desc = decode_texture_descriptor(&raw).expect("descriptor");
            assert_eq!(
                host.heap_texture_size_and_align(pref, &desc).expect("size"),
                (300 * bytes, 256)
            );
            host.new_texture(pref, &raw, false, 0)
                .unwrap_or_else(|e| panic!("format {format}: {e}"));
        }
    }
}

#[test]
fn live_lavapipe_shared_iosurface_lazy_readback_after_texture_delete() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let surfaces = host.surfaces_handle();
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");

    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, idx_opt, share) = host.new_texture(pref, &tex_raw, true, 5151).expect("tex");
    assert!(share.in_shared_pool);
    let idx = idx_opt.expect("shared texture index");

    let clear = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 0.5, 1.0, 1.0]),
    );
    let res = host
        .submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[clear]))
        .expect("submit");
    assert_eq!(
        res.gpu_written_textures,
        vec![tex_ref | WRITTEN_LAZY_GPU_BIT]
    );

    assert!(
        host.delete_object(pref, 1001, u64::from(tex_ref))
            .expect("delete tex")
    );
    {
        let reg = surfaces.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(reg.has_entry(5151));
        assert!(reg.is_gpu_dirty(5151));
    }
    assert!(!host.texture_indices.lock().unwrap().free.contains(&idx));

    let mut prep_rb = host
        .prepare_readback_iosurface(5151, 64, 16)
        .expect("prepare readback")
        .expect("orphan dirty surface retained");
    let pixels = VulkanHost::finish_readback_iosurface(&mut prep_rb, &surfaces).expect("readback");
    assert_eq!(pixels.len(), 64);
    assert_eq!(&pixels[0..4], &[255, 128, 0, 255]);
    assert!(prep_rb.deferred.texture_indices.contains(&idx));
    {
        let reg = surfaces.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(!reg.has_entry(5151));
        assert!(!reg.is_gpu_dirty(5151));
    }

    let pending = host.release_completed_resources(std::mem::take(&mut prep_rb.deferred));
    VulkanHost::drain_deferred_pipelines_unlocked(&host.sampler_indices_handle(), pending);
    assert!(host.texture_indices.lock().unwrap().free.contains(&idx));

    drop((prep_rb, surfaces));
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_shared_iosurface_lazy_readback_after_process_release() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let surfaces = host.surfaces_handle();
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");

    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, idx_opt, share) = host.new_texture(pref, &tex_raw, true, 5152).expect("tex");
    assert!(share.in_shared_pool);
    let idx = idx_opt.expect("shared texture index");

    let clear = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 0.5, 1.0, 1.0]),
    );
    let res = host
        .submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[clear]))
        .expect("submit");
    assert_eq!(
        res.gpu_written_textures,
        vec![tex_ref | WRITTEN_LAZY_GPU_BIT]
    );

    assert!(host.release_process(pref));
    {
        let reg = surfaces.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(reg.has_entry(5152));
        assert!(reg.is_gpu_dirty(5152));
    }
    assert!(!host.texture_indices.lock().unwrap().free.contains(&idx));

    let mut prep_rb = host
        .prepare_readback_iosurface(5152, 64, 16)
        .expect("prepare readback")
        .expect("orphan dirty surface retained");
    let pixels = VulkanHost::finish_readback_iosurface(&mut prep_rb, &surfaces).expect("readback");
    assert_eq!(pixels.len(), 64);
    assert_eq!(&pixels[0..4], &[255, 128, 0, 255]);
    assert!(prep_rb.deferred.texture_indices.contains(&idx));
    {
        let reg = surfaces.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(!reg.has_entry(5152));
        assert!(!reg.is_gpu_dirty(5152));
    }

    let pending = host.release_completed_resources(std::mem::take(&mut prep_rb.deferred));
    VulkanHost::drain_deferred_pipelines_unlocked(&host.sampler_indices_handle(), pending);
    assert!(host.texture_indices.lock().unwrap().free.contains(&idx));

    drop((prep_rb, surfaces));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_batch_buffer_sync() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();

    let (b1, _) = host.new_buffer(pref, 16, 0, 0, None, &[]).expect("b1");
    let (b2, _) = host.new_buffer(pref, 8, 0, 0, None, &[]).expect("b2");
    let mut batch_pay = Vec::new();
    batch_pay.extend_from_slice(&2u32.to_le_bytes());
    batch_pay.extend_from_slice(&b1.to_le_bytes());
    batch_pay.extend_from_slice(&4u32.to_le_bytes());
    batch_pay.extend_from_slice(&[1, 2, 3, 4]);
    batch_pay.extend_from_slice(&b2.to_le_bytes());
    batch_pay.extend_from_slice(&3u32.to_le_bytes());
    batch_pay.extend_from_slice(&[9, 8, 7]);
    let (cbs, entries) = host
        .prepare_sync_buffers_batch(&mut host.process(pref).unwrap().lock().unwrap(), &batch_pay)
        .expect("prepare batch");
    let (total_bytes, count) =
        VulkanHost::finish_sync_buffers_batch(&cbs, &entries).expect("finish batch");
    assert_eq!((total_bytes, count), (7, 2));
    assert_eq!(
        &buffer_bytes(&host, pref, b1).expect("b1 bytes")[..4],
        &[1, 2, 3, 4]
    );
    assert_eq!(
        &buffer_bytes(&host, pref, b2).expect("b2 bytes")[..3],
        &[9, 8, 7]
    );
    assert!(
        host.prepare_sync_buffers_batch(
            &mut host.process(pref).unwrap().lock().unwrap(),
            &[1, 0, 0, 0, 99, 0, 0, 0]
        )
        .is_err()
    );

    assert!(host.release_process(pref));
    drop((cbs, entries));
    assert!(host.shutdown());
}

fn verify_selective_buffer_drain(host: &VulkanHost, pref: u64, queue_ref: u32, bufs: [u32; 4]) {
    let [b_read, b_write, b_disjoint, b_unused] = bufs;
    let handle = host.process(pref).unwrap();
    let proc = &mut *handle.lock().unwrap();
    let queue = proc.queues.get(&queue_ref).expect("queue");
    for (touched, written) in [
        (vec![b_read], vec![]),
        (vec![b_read, b_write], vec![b_write]),
        (vec![b_disjoint], vec![b_disjoint]),
    ] {
        let cb = queue.command_buffer().expect("cb");
        proc.in_flight.push_back(InFlightSubmission {
            sync_token: None,
            cb,
            touched_buffers: touched,
            written_buffers: written,
            touched_textures: vec![],
            deferred_texture_indices: vec![],
            deferred_sampler_indices: vec![],
            deferred_pending_pipelines: vec![],
            deferred_buffers: vec![],
        });
    }
    assert!(
        proc.take_in_flight_for_buffers(&[b_unused], false)
            .0
            .is_empty()
    );
    assert_eq!(proc.in_flight.len(), 3);
    assert!(
        proc.take_in_flight_for_buffers(&[b_read], true)
            .0
            .is_empty()
    );
    assert_eq!(proc.in_flight.len(), 3);
    assert_eq!(proc.take_in_flight_for_buffers(&[b_read], false).0.len(), 2);
    assert_eq!(proc.in_flight.len(), 1);
    assert_eq!(
        proc.take_in_flight_for_buffers(&[b_disjoint], true).0.len(),
        1
    );
    assert!(proc.in_flight.is_empty());
}

#[test]
fn live_lavapipe_selective_in_flight_drains_only_conflicting_buffers() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let (b_read, _) = host.new_buffer(pref, 64, 0, 0, None, &[]).expect("b_read");
    let (b_write, _) = host.new_buffer(pref, 64, 0, 0, None, &[]).expect("b_write");
    let (b_disjoint, _) = host
        .new_buffer(pref, 64, 0, 0, None, &[])
        .expect("b_disjoint");
    let (b_unused, _) = host
        .new_buffer(pref, 64, 0, 0, None, &[])
        .expect("b_unused");
    verify_selective_buffer_drain(
        &host,
        pref,
        queue_ref,
        [b_read, b_write, b_disjoint, b_unused],
    );

    let (cbs_in, buf_in) = host
        .prepare_sync_buffer(
            &mut host.process(pref).unwrap().lock().unwrap(),
            b_read,
            true,
        )
        .expect("sync in");
    VulkanHost::finish_sync_buffer_in(&cbs_in, &buf_in, b_read, 0, &[1, 2, 3, 4])
        .expect("finish in");
    let batch = [
        &1u32.to_le_bytes()[..],
        &b_disjoint.to_le_bytes(),
        &4u32.to_le_bytes(),
        &[5, 6, 7, 8],
    ]
    .concat();
    let (cbs_batch, entries) = host
        .prepare_sync_buffers_batch(&mut host.process(pref).unwrap().lock().unwrap(), &batch)
        .expect("batch");
    let (total_bytes, count) =
        VulkanHost::finish_sync_buffers_batch(&cbs_batch, &entries).expect("finish batch");
    assert_eq!((total_bytes, count), (4, 1));

    assert!(host.release_process(pref));
    drop((cbs_in, buf_in, cbs_batch, entries));
    assert!(host.shutdown());
}

fn build_test_solid_render_pipeline_cpl(vert_ref: u32, frag_ref: u32) -> Vec<u8> {
    let mut cpl = vec![4u8];
    let header_len = 1 + 4 * 6;
    let label = b"solid_pipe\0";
    let label_off = u32::try_from(header_len).expect("label offset fits u32");
    let ca_list_off = u32::try_from(header_len + label.len()).expect("ca offset fits u32");
    for (tag, val) in [
        (0u8, label_off),
        (1u8, vert_ref),
        (2u8, frag_ref),
        (8u8, ca_list_off),
    ] {
        cpl.push(tag);
        cpl.push(4);
        cpl.extend_from_slice(&val.to_le_bytes());
    }
    cpl.extend_from_slice(label);
    cpl.extend_from_slice(&1u32.to_le_bytes());
    cpl.extend_from_slice(&8u32.to_le_bytes());
    cpl.extend_from_slice(&[2u8, 0, 4, 0, 0, 0, 0, 1, 4]);
    cpl.extend_from_slice(&80u32.to_le_bytes());
    cpl
}

fn setup_test_solid_render_pipeline(host: &VulkanHost, pref: u64) -> u32 {
    let vs = VulkanHost::parse_function_ir(TEST_SOLID_VERTEX_AIR).expect("parse vs");
    let fs = VulkanHost::parse_function_ir(TEST_SOLID_FRAGMENT_AIR).expect("parse fs");
    let (vref, _, _) = host.insert_parsed_function(pref, vs).expect("insert vs");
    let (fref, _, _) = host.insert_parsed_function(pref, fs).expect("insert fs");
    let cpl = build_test_solid_render_pipeline_cpl(vref, fref);
    let (ref_id, _, prepared, slot) = host
        .prepare_and_reserve_render_pipeline(pref, &cpl)
        .expect("reserve rp");
    slot.resolve(VulkanHost::compile_render_pipeline(&prepared).map(|c| (c.state, c.allocated)));
    ref_id
}

#[test]
fn live_lavapipe_visibility_buffer_written_only_when_enabled_with_draw() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let pipe_ref = setup_test_solid_render_pipeline(&host, pref);
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, false, 0).expect("tex");
    let (vis_ref, _) = host
        .new_buffer(pref, 256, 0, 0, None, &[])
        .expect("vis buf");

    let mut rp_cmd = build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 0.0, 0.0, 1.0]);
    rp_cmd[8 + 0x22c..8 + 0x230].copy_from_slice(&vis_ref.to_le_bytes());

    let mut draw_pay = [0u8; 20];
    draw_pay[0..4].copy_from_slice(&3u32.to_le_bytes());
    draw_pay[12..20].copy_from_slice(&3u64.to_le_bytes());

    let mut disabled_cmds = rp_cmd.clone();
    disabled_cmds.extend_from_slice(&make_cmd_packet(116, &pipe_ref.to_le_bytes()));
    disabled_cmds.extend_from_slice(&make_cmd_packet(0, &draw_pay));
    let seg_disabled = build_test_segment_block(0, 0, 0, &disabled_cmds);
    let res_disabled = host
        .submit_command_buffer(pref, queue_ref, 1, 1, &pack_test_segments(&[seg_disabled]))
        .expect("submit without vis mode");
    assert!(!res_disabled.gpu_written_buffers.contains(&vis_ref));

    let mut vis_pay = [0u8; 16];
    vis_pay[8..16].copy_from_slice(&2u64.to_le_bytes());
    let mut no_draw_cmds = rp_cmd.clone();
    no_draw_cmds.extend_from_slice(&make_cmd_packet(116, &pipe_ref.to_le_bytes()));
    no_draw_cmds.extend_from_slice(&make_cmd_packet(132, &vis_pay));
    let seg_no_draw = build_test_segment_block(0, 0, 0, &no_draw_cmds);
    let res_no_draw = host
        .submit_command_buffer(pref, queue_ref, 2, 1, &pack_test_segments(&[seg_no_draw]))
        .expect("submit with vis mode and no draw");
    assert!(!res_no_draw.gpu_written_buffers.contains(&vis_ref));

    let mut enabled_cmds = rp_cmd;
    enabled_cmds.extend_from_slice(&make_cmd_packet(116, &pipe_ref.to_le_bytes()));
    enabled_cmds.extend_from_slice(&make_cmd_packet(132, &vis_pay));
    enabled_cmds.extend_from_slice(&make_cmd_packet(0, &draw_pay));
    let seg_enabled = build_test_segment_block(0, 0, 0, &enabled_cmds);
    let res_enabled = host
        .submit_command_buffer(pref, queue_ref, 3, 1, &pack_test_segments(&[seg_enabled]))
        .expect("submit with vis mode and draw");
    assert_eq!(res_enabled.gpu_written_buffers, vec![vis_ref]);

    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_shmem_dirty_hash_skip_and_async_writeback() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let (fn_ref, _, _) = host
        .new_function(pref, TEST_COMPUTE_WRITE_TAG_AIR)
        .expect("fn");
    let cp_ref = host
        .new_compute_pipeline(pref, &test_compute_pipeline_cpl(fn_ref))
        .expect("cp")
        .0;

    let out_fd = crate::protocol::create_memfd_with_bytes("shm-out", &[0u8; 64], 4096);
    let (out_ref, kind) = host
        .new_buffer(pref, 64, 0, 4096, Some(out_fd), &[])
        .expect("out buf");
    assert_eq!(kind, "fd");
    let payload = pack_test_segments(&[build_compute_dispatch_seg(cp_ref, out_ref)]);

    assert_eq!(
        crate::command_buffer::collect_referenced_buffer_refs(1, &payload),
        Some(vec![out_ref])
    );
    let res = host
        .submit_command_buffer_with_options(pref, queue_ref, 1, 1, &payload, true)
        .expect("async submit");
    assert_eq!(res.sync_out_us, 0);
    assert_eq!(res.gpu_written_buffers, vec![out_ref]);

    let (pending, _) = host
        .prepare_sync_buffer(
            &mut host.process(pref).unwrap().lock().unwrap(),
            out_ref,
            false,
        )
        .expect("prep out");
    VulkanHost::drain_cbs(&pending).expect("drain");
    assert_eq!(
        VulkanHost::finish_sync_buffer_to_shmem(
            &mut host.process(pref).unwrap().lock().unwrap(),
            out_ref
        )
        .expect("sync to shmem"),
        64
    );

    let res2 = host
        .submit_command_buffer_with_options(pref, queue_ref, 2, 1, &payload, true)
        .expect("second submit");
    assert_eq!(res2.gpu_written_buffers, vec![out_ref]);
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_selective_in_flight_drains_only_matching_texture() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (t_a, _, _, _) = host.new_texture(pref, &tex_raw, false, 0).expect("t_a");
    let (t_b, _, _, _) = host.new_texture(pref, &tex_raw, false, 0).expect("t_b");
    {
        let handle = host.process(pref).unwrap();
        let proc = &mut *handle.lock().unwrap();
        let queue = proc.queues.get(&queue_ref).expect("queue");
        for touched_tex in [vec![t_a], vec![t_b]] {
            let cb = queue.command_buffer().expect("cb");
            proc.in_flight.push_back(InFlightSubmission {
                sync_token: None,
                cb,
                touched_buffers: vec![],
                written_buffers: vec![],
                touched_textures: touched_tex,
                deferred_texture_indices: vec![],
                deferred_sampler_indices: vec![],
                deferred_pending_pipelines: vec![],
                deferred_buffers: vec![],
            });
        }
        assert!(proc.take_in_flight_for_texture(&[999_999]).0.is_empty());
        assert_eq!(proc.in_flight.len(), 2);
        let (drained_a, _) = proc.take_in_flight_for_texture(&[t_a]);
        assert_eq!(drained_a.len(), 1);
        assert_eq!(proc.in_flight.len(), 1);
        let (drained_b, _) = proc.take_in_flight_for_texture(&[t_b]);
        assert_eq!(drained_b.len(), 1);
        assert!(proc.in_flight.is_empty());
    }
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn failed_wait_takes_priority_over_a_finished_command_error_in_either_order() {
    use super::state::{DrainFailure, batch_result};
    let finished = || Err(DrainFailure::Finished("command failed".to_owned()));
    let wait = || Err(DrainFailure::Wait("wait refused".to_owned()));
    let terminal = batch_result([finished(), Ok(())].into_iter());
    assert_eq!(terminal, finished());
    assert!(!terminal.unwrap_err().incomplete());
    for batch in [[finished(), wait(), Ok(())], [wait(), finished(), Ok(())]] {
        let mut waited = 0;
        let result = batch_result(batch.into_iter().inspect(|_| waited += 1));
        assert_eq!(waited, 3);
        assert_eq!(result, wait());
        assert!(result.unwrap_err().incomplete());
    }
}

#[test]
fn repeated_texture_conflicts_finish_with_a_locked_drain() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).unwrap();
    let pref = host.new_process();
    let handle = host.process(pref).unwrap();
    let queue = host.test_device().new_command_queue(1).unwrap();
    let snapshots = std::cell::Cell::new(0);
    let mut unlocked = 0;
    let held = handle
        .lock_after_drain(
            |_| {
                // A new submission appeared during every unlocked wait.
                snapshots.set(snapshots.get() + 1);
                let cb = queue.command_buffer().unwrap();
                cb.commit().unwrap();
                Ok(vec![cb])
            },
            |pending| {
                assert!(handle.try_lock().is_some());
                unlocked += 1;
                assert!(unlocked <= MAX_LOCKED_OP_RETRIES);
                wait_all_cbs(pending)
            },
        )
        .unwrap();
    assert_eq!(unlocked, MAX_LOCKED_OP_RETRIES);
    assert_eq!(snapshots.get(), MAX_LOCKED_OP_RETRIES + 1);
    drop((held, queue));
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn failed_sync_submission_does_not_fail_the_next_transfer() -> Result<(), String> {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // Quiescing a separate device ends an unsignaled event wait with NotRun
    // while keeping the process device available for subsequent transfers.
    let source = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None)?;
    let device = source.test_device();
    let queue = device.new_command_queue(1).map_err(|e| e.to_string())?;
    let cb = queue.command_buffer().map_err(|e| e.to_string())?;
    let event = device.new_event().map_err(|e| e.to_string())?;
    cb.encode_wait_for_event(&event, 1)
        .map_err(|e| e.to_string())?;
    cb.commit().map_err(|e| e.to_string())?;
    drop((queue, event));
    assert!(source.shutdown());
    assert_eq!(cb.status(), CommandBufferStatus::Error);

    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None)?;
    let pref = host.new_process();
    let handle = host.process(pref)?;
    let fd = crate::protocol::create_memfd_with_bytes("sync-error", &[0; 64], 4096);
    let (buf, _) = host.new_buffer(pref, 64, 0, 4096, Some(fd), &[])?;
    let desc = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex, _, _, _) = host.new_texture(pref, &desc, false, 0)?;
    let mut report = crate::command_buffer::ExecutionReport::with_segment_hint(1);
    report.gpu_written_buffers.push(buf);
    let outcome = host.commit_encoded_submit(
        &mut *handle.lock()?,
        (cb, report, 0, 0),
        false,
        0,
        0,
        &mut DeferredReleases::default(),
    );
    let SubmitStepOutcome::NeedSyncWriteback(wb) = outcome else {
        return Err("expected synchronous writeback".into());
    };
    // A later submission may have joined the queue during the unlocked wait.
    let queue_ref = host.new_command_queue(pref, 4)?;
    push_test_in_flight_buffers(&mut *handle.lock()?, queue_ref, vec![], vec![], true);
    let res = host.wait_sync_writeback(&handle, &wb)?;
    assert_eq!(handle.lock()?.in_flight.len(), 1);
    assert_eq!((res.status, res.error), (5, 1));
    assert_eq!(res.gpu_written_buffers, Vec::<u32>::new());
    assert!(host.delete_object(pref, 1000, u64::from(buf))?);
    let cmd = build_texture_region_cmd(2, tex, [0; 3], [4, 4, 1], (0, 0), (16, 0), &[0; 64]);
    host.replace_region(pref, &cmd)?;
    let (pending, ()) = host.prepare_writeback(&mut *handle.lock()?, &[])?;
    assert!(pending.is_empty());
    assert!(host.release_process(pref));
    assert!(host.shutdown());
    Ok(())
}

#[test]
fn refused_prior_wait_returns_command_error_without_writeback() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).unwrap();
    let queue = host.test_device().new_command_queue(2).unwrap();
    let prior = queue.command_buffer().unwrap();
    let cb = queue.command_buffer().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    // The completion thread can wait on the completed CB itself, but it
    // refuses a wait on the still-uncommitted prior CB.
    cb.add_completed_handler(move |completed| {
        let wb = PendingSyncWriteback {
            sync_token: Arc::new(()),
            cb: completed.clone(),
            prior_cbs: vec![prior],
            counts: [1, 2, 3, 4],
            gpu_written_buffers: vec![5],
            gpu_written_textures: vec![6],
            sync_in_us: 7,
            encode_us: 8,
            prior_wait_us: 9,
            prep_us: 10,
        };
        drop(tx.send(VulkanHost::wait_sync_result(&wb)));
    })
    .unwrap();
    cb.commit().unwrap();
    let res = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!((res.status, res.error), (5, 1));
    assert!(res.gpu_written_buffers.is_empty() && res.gpu_written_textures.is_empty());
    assert_eq!(
        [res.passes, res.draws, res.blits, res.dispatches],
        [1, 2, 3, 4]
    );
    assert!(res.wait_us >= 9);
    assert_eq!(
        (res.sync_in_us, res.encode_us, res.prep_us, res.sync_out_us),
        (7, 8, 10, 0)
    );
    cb.wait_until_completed().unwrap();
    drop((cb, queue));
    assert!(host.shutdown());
}

#[test]
fn refused_wait_holds_deferred_resources_until_a_successful_retry() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).unwrap();
    let texture = host.texture_indices.lock().unwrap().alloc().unwrap();
    let sampler = host.sampler_indices.lock().unwrap().alloc().unwrap();
    let device = host.test_device();
    let block = device.take_block(MemoryClass::Shared, 4096).unwrap();
    let buffer = device.new_buffer(block.id, 0, 4096, None).unwrap();
    let mut deferred = DeferredReleases {
        texture_indices: vec![texture],
        sampler_indices: vec![sampler],
        buffers: vec![RetiredBuffer { buffer, block }],
        ..DeferredReleases::default()
    };
    let queue = device.new_command_queue(4).unwrap();
    let cb = queue.command_buffer().unwrap();
    let host = Arc::new(host);
    // A successful intermediate wait leaves ownership with the next locked step.
    crate::server::check_drain(&host, &mut deferred, &[]).unwrap();
    assert_eq!(deferred.texture_indices, [texture]);
    assert_eq!(deferred.sampler_indices, [sampler]);
    assert_eq!(deferred.buffers.len(), 1);
    // The submit thread refuses waits from a scheduled handler. Hold it
    // there until the test observes that neither index has been recycled.
    let callback_host = Arc::clone(&host);
    let (tx, rx) = std::sync::mpsc::channel();
    let (resume, gate) = std::sync::mpsc::channel();
    let timeout = Duration::from_secs(5);
    cb.add_scheduled_handler(move |scheduled| {
        let result = crate::server::check_drain(
            &callback_host,
            &mut deferred,
            std::slice::from_ref(scheduled),
        );
        drop(tx.send((result, deferred.is_empty())));
        let _resume = gate.recv_timeout(timeout);
    })
    .unwrap();
    cb.commit().unwrap();
    let (result, transferred) = rx.recv_timeout(timeout).unwrap();
    assert!(result.unwrap_err().contains("wait_until_completed failed"));
    assert!(transferred);
    {
        let guard = &host;
        assert!(guard.texture_indices.lock().unwrap().free.is_empty());
        assert!(guard.sampler_indices.lock().unwrap().free.is_empty());
    }
    resume.send(()).unwrap();
    cb.wait_until_completed().unwrap();
    let deadline = Instant::now() + timeout;
    // The retry holds only a weak reference until its wait completes.
    let released = || {
        let guard = &host;
        guard.texture_indices.lock().unwrap().free == [texture]
            && guard.sampler_indices.lock().unwrap().free == [sampler]
    };
    while !released() || Arc::strong_count(&host) != 1 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let host = Arc::into_inner(host).unwrap();
    assert_eq!(host.texture_indices.lock().unwrap().free, [texture]);
    assert_eq!(host.sampler_indices.lock().unwrap().free, [sampler]);
    drop((cb, queue));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_deferred_delete_texture_reclaims_index_only_after_drain() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, false, 0).expect("tex");
    let idx = {
        let handle = host.process(pref).unwrap();
        let proc = &mut *handle.lock().unwrap();
        let idx = proc
            .textures
            .get(&tex_ref)
            .expect("hosted")
            .index
            .expect("idx");
        let cb = proc
            .queues
            .get(&queue_ref)
            .expect("q")
            .command_buffer()
            .expect("cb");
        proc.in_flight.push_back(InFlightSubmission {
            sync_token: None,
            cb,
            touched_buffers: vec![],
            written_buffers: vec![],
            touched_textures: vec![tex_ref],
            deferred_texture_indices: vec![],
            deferred_sampler_indices: vec![],
            deferred_pending_pipelines: vec![],
            deferred_buffers: vec![],
        });
        idx
    };
    let plan = host
        .prepare_delete_object(pref, 1001, u64::from(tex_ref))
        .expect("prepare delete");
    assert!(plan.removed);
    assert!(plan.cbs_to_drain.is_empty());
    assert!(plan.deferred.is_empty());
    assert!(!host.texture_indices.lock().unwrap().free.contains(&idx));
    let (cbs, def) = host.process(pref).unwrap().lock().unwrap().take_in_flight();
    assert_eq!(cbs.len(), 1);
    assert_eq!(def.texture_indices, vec![idx]);
    for cb in &cbs {
        cb.commit().expect("commit");
    }
    VulkanHost::drain_cbs(&cbs).expect("drain cbs");
    assert!(host.release_completed_resources(def).is_empty());
    assert!(host.texture_indices.lock().unwrap().free.contains(&idx));
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn air_cache_evicts_by_bytes_and_count_and_verifies_collisions() {
    let (function, name, stage) = VulkanHost::parse_function_ir(TEST_SOLID_VERTEX_AIR).unwrap();
    let entry = |len| {
        Arc::new(CachedAirFunction {
            ir: vec![1; len],
            function: function.clone(),
            name: name.clone(),
            stage,
        })
    };
    let mut cache = AirFunctionCache::default();
    cache.insert((0, 1), entry(3), 8);
    cache.insert((0, 2), entry(4), 8);
    cache.insert((0, 3), entry(6), 8);
    assert_eq!(cache.entries.len(), 1);
    assert_eq!(cache.ir_bytes, 6);
    cache.insert((0, 3), entry(2), 8);
    assert_eq!(cache.ir_bytes, 2);
    cache.insert((0, 4), entry(9), 8);
    assert_eq!(cache.ir_bytes, 2);
    for i in 0..=MAX_AIR_ENTRIES {
        cache.insert((1, i as u64), entry(1), MAX_AIR_IR_BYTES);
    }
    assert_eq!(cache.entries.len(), MAX_AIR_ENTRIES);
    assert_eq!(cache.ir_bytes, MAX_AIR_ENTRIES);
    assert!(!cache.entries.contains_key(&(1, 0)));
    let key = hash_shmem_128(TEST_SOLID_VERTEX_AIR);
    let mut conflicting = TEST_SOLID_VERTEX_AIR.to_vec();
    conflicting[0] ^= 1;
    assert!(lookup_cached_function(key, &conflicting).is_none());
}

#[test]
fn parse_function_ir_caches_and_reuses_entries() {
    let ir_hash = hash_shmem_128(TEST_SOLID_VERTEX_AIR);
    let (_, name_a, stage_a) = VulkanHost::parse_function_ir(TEST_SOLID_VERTEX_AIR).expect("first");
    let tick_a = air_function_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entries
        .get(&ir_hash)
        .expect("cached entry")
        .last_used;
    let (_, name_b, stage_b) =
        VulkanHost::parse_function_ir(TEST_SOLID_VERTEX_AIR).expect("second");
    let tick_b = air_function_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entries
        .get(&ir_hash)
        .expect("cached entry")
        .last_used;
    assert_eq!((name_a, stage_a), (name_b, stage_b));
    assert!(tick_b > tick_a);
}

pub(crate) fn push_test_in_flight_buffers(
    proc: &mut ProcessState,
    queue_ref: u32,
    touched_buffers: Vec<u32>,
    written_buffers: Vec<u32>,
    commit: bool,
) {
    let cb = proc
        .queues
        .get(&queue_ref)
        .expect("q")
        .command_buffer()
        .expect("cb");
    if commit {
        cb.commit().expect("commit");
    }
    proc.in_flight.push_back(InFlightSubmission {
        sync_token: None,
        cb,
        touched_buffers,
        written_buffers,
        touched_textures: vec![],
        deferred_texture_indices: vec![],
        deferred_sampler_indices: vec![],
        deferred_pending_pipelines: vec![],
        deferred_buffers: vec![],
    });
}

#[test]
fn live_lavapipe_renames_read_only_dirty_buffer_and_stalls_written_buffer() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let handle = host.process(pref).unwrap();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let source_fd = crate::protocol::create_memfd_with_bytes("shm-ro", &[1u8; 64], 4096);
    let target_fd = crate::protocol::create_memfd_with_bytes("shm-rw", &[2u8; 64], 4096);
    let (readonly_buf, _) = host
        .new_buffer(pref, 64, 0, 4096, Some(source_fd), &[])
        .expect("ro");
    let (written_buf, _) = host
        .new_buffer(pref, 64, 0, 4096, Some(target_fd), &[])
        .expect("rw");
    {
        let proc = &mut *handle.lock().unwrap();
        push_test_in_flight_buffers(
            proc,
            queue_ref,
            vec![readonly_buf, written_buf],
            vec![written_buf],
            false,
        );
        let shmem = proc
            .buffers
            .get_mut(&readonly_buf)
            .and_then(|h| h.guest_shmem.as_mut())
            .expect("ro shmem");
        shmem.as_mut_slice()[0] = 99;
    }
    let prep_ro = host
        .prepare_submit(&mut handle.lock().unwrap(), Some(&[readonly_buf]), 0, &[])
        .expect("prepare ro");
    assert!(prep_ro.pending_cbs.is_empty());
    assert_eq!(prep_ro.dirty_shmem.len(), 1);
    {
        let proc = &mut *handle.lock().unwrap();
        let front = proc.in_flight.front().expect("front");
        assert_eq!(front.deferred_buffers.len(), 1);
        assert!(!front.touched_buffers.contains(&readonly_buf));
        // Committed only now: the GPU could finish an empty buffer before the submission looks for it.
        front.cb.commit().expect("commit");
        VulkanHost::drain_cbs(std::slice::from_ref(&front.cb)).expect("wait");
        let mut reaped = DeferredReleases::default();
        proc.reap_completed_into(&mut reaped).expect("reap");
        assert_eq!(proc.spare_buffers.len(), 1);
        let shmem = proc
            .buffers
            .get_mut(&written_buf)
            .and_then(|h| h.guest_shmem.as_mut())
            .expect("rw shmem");
        shmem.as_mut_slice()[0] = 77;
        push_test_in_flight_buffers(proc, queue_ref, vec![written_buf], vec![written_buf], false);
    }
    let prep_wt = host
        .prepare_submit(&mut handle.lock().unwrap(), Some(&[written_buf]), 0, &[])
        .expect("prepare wt");
    assert_eq!(prep_wt.pending_cbs.len(), 1);
    // The wait snapshot must leave the submission visible to retirement.
    assert_eq!(handle.lock().unwrap().in_flight.len(), 1);
    prep_wt.pending_cbs.first().unwrap().commit().unwrap();
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn concurrent_memfds_share_import_capacity_and_refund_failed_allocations() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let quota = ClientQuotaConfig {
        vram_bytes_per_client: 32768,
        host_imports_per_client: 1,
        ..ClientQuotaConfig::default()
    };
    let host = open_quota_lavapipe_host(None, None, quota);
    let a = host.new_process();
    let b = host.new_process();
    let make_fd = || crate::protocol::create_memfd_with_bytes("shared", &[], 16384);
    let err = host
        .new_buffer(a, 16384, 0, 32768, Some(make_fd()), &[])
        .unwrap_err();
    assert!(err.contains("exceeds backing"));
    let usage = host.client_usage(0);
    assert_eq!(
        (usage.buffers, usage.vram_bytes, usage.host_imports),
        (0, 0, 0)
    );

    let gate = std::sync::Barrier::new(2);
    let allocate = |pref| {
        let fd = make_fd();
        gate.wait();
        host.new_buffer(pref, 16384, 0, 16384, Some(fd), &[])
            .unwrap()
            .1
    };
    let modes = std::thread::scope(|scope| {
        let worker = scope.spawn(|| allocate(a));
        let second = allocate(b);
        [worker.join().unwrap(), second]
    });
    let usage = host.client_usage(0);
    assert_eq!((usage.buffers, usage.vram_bytes), (2, 32768));
    assert!(usage.host_imports <= 1);
    assert!(modes.iter().any(|mode| mode.starts_with("fd")));
    assert!(
        host.new_buffer(b, 1, 0, 0, None, &[])
            .unwrap_err()
            .contains("vram quota")
    );
    if usage.host_imports == 1 {
        let err = host
            .new_buffer_with_fd(a, 1, 0, 1, (Some(make_fd()), true), &[])
            .unwrap_err();
        assert!(err.contains("host_import quota"));
    }
    assert!(host.release_process(a));
    assert!(host.release_process(b));
    assert_eq!(host.lock_host().client_quotas.active_client_count(), 0);
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_import_quota_preserves_shared_buffer_coherence() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let quota = ClientQuotaConfig {
        buffers_per_client: 2,
        host_imports_per_client: 1,
        ..ClientQuotaConfig::default()
    };
    let host = open_quota_lavapipe_host(None, None, quota);
    let pref = host.new_process();
    let other = host.new_process();
    let make_fd = || crate::protocol::create_memfd_with_bytes("shared", &[], 65536);
    let (first, mode) = host
        .new_buffer(pref, 65536, 0, 65536, Some(make_fd()), &[])
        .unwrap();
    let fd = make_fd();
    let mut guest = MmapShared::open(&fd, 65536, 65536).unwrap();
    let (out, kind) = host
        .new_buffer(other, 65536, 0, 65536, Some(fd), &[])
        .unwrap();
    assert!(kind.starts_with("fd"));
    let usage = host.client_usage(0);
    assert_eq!((usage.buffers, usage.vram_bytes), (2, 131_072));
    assert_eq!(usage.host_imports, usize::from(mode == "host_import"));
    assert!(
        host.new_buffer(pref, 1, 0, 0, None, &[])
            .unwrap_err()
            .contains("buffer quota")
    );

    let queue = host.new_command_queue(other, 64).unwrap();
    let (kernel, _, _) = host
        .new_function(other, TEST_COMPUTE_WRITE_TAG_AIR)
        .unwrap();
    let (pipeline, _, _) = host
        .new_compute_pipeline(other, &test_compute_pipeline_cpl(kernel))
        .unwrap();
    let payload = pack_test_segments(&[build_compute_dispatch_seg(pipeline, out)]);
    // The shader writes the first eight words. A CPU edit outside that range
    // must survive the full GPU writeback, including on a second submission.
    for seq in 1..=2 {
        guest.as_mut_slice()[0] = 0;
        guest.as_mut_slice()[65535] = seq;
        host.submit_command_buffer(other, queue, u32::from(seq), 1, &payload)
            .unwrap();
        assert_eq!(u32_le(guest.as_slice(), 0), Ok(4660));
        assert_eq!(guest.as_slice()[65535], seq);
    }
    assert!(host.delete_object(pref, 1000, u64::from(first)).unwrap());
    assert_eq!(host.client_usage(0).host_imports, 0);
    assert!(host.release_process(pref));
    assert!(host.release_process(other));
    assert_eq!(host.lock_host().client_quotas.active_client_count(), 0);
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_handles_large_and_small_memfd_shared_buffers() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let small_fd = crate::protocol::create_memfd_with_bytes("shm-small", &[0x5au8; 64], 4096);
    let mid_fd = crate::protocol::create_memfd_with_bytes("shm-12k", &[0x33u8; 12288], 12288);
    let large_payload = vec![0xa5u8; 20480];
    let large_fd = crate::protocol::create_memfd_with_bytes("shm-large", &large_payload, 20480);
    let (small_ref, small_mode) = host
        .new_buffer(pref, 64, 0, 4096, Some(small_fd), &[])
        .expect("small buf");
    let (mid_ref, mid_mode) = host
        .new_buffer(pref, 12288, 0, 12288, Some(mid_fd), &[])
        .expect("mid buf");
    let (large_ref, large_mode) = host
        .new_buffer(pref, 20480, 0, 20480, Some(large_fd), &[])
        .expect("large buf");
    assert_eq!(small_mode, "fd");
    assert_eq!(mid_mode, "fd");
    assert!(
        large_mode == "host_import" || large_mode.starts_with("fd"),
        "unexpected large mode {large_mode}"
    );
    assert!(host.is_guest_shmem_buffer(pref, small_ref));
    assert!(host.is_guest_shmem_buffer(pref, mid_ref));
    assert!(host.is_guest_shmem_buffer(pref, large_ref));
    {
        let handle = host.process(pref).unwrap();
        let proc = &mut *handle.lock().unwrap();
        let small = proc.buffers.get(&small_ref).expect("small");
        let mid = proc.buffers.get(&mid_ref).expect("mid");
        let large = proc.buffers.get(&large_ref).expect("large");
        assert!(!small.host_imported);
        assert!(!mid.host_imported);
        assert!(mid.guest_shmem.is_some());
        if large_mode == "host_import" {
            assert!(large.host_imported);
            assert!(large.guest_shmem.is_none());
            assert!(large.buffer.contents().is_some());
        } else {
            assert!(!large.host_imported);
            assert!(large.guest_shmem.is_some());
        }
    }
    let _ = host
        .prepare_submit(
            &mut host.process(pref).unwrap().lock().unwrap(),
            Some(&[small_ref, mid_ref, large_ref]),
            0,
            &[],
        )
        .expect("prepare");
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_hardware_host_import_memfd_when_available() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Ok(host) = VulkanHost::open(None, BackendPreference::Hardware, 4, None, None) else {
        return;
    };
    let pref = host.new_process();
    let large_payload = vec![0x3cu8; 32768];
    let large_fd = crate::protocol::create_memfd_with_bytes("hw-shm", &large_payload, 32768);
    let (buf_ref, mode) = host
        .new_buffer(pref, 32768, 0, 32768, Some(large_fd), &[])
        .expect("hw large buf");
    eprintln!("HW host import probe mode={mode}");
    assert!(
        mode == "host_import" || mode.starts_with("fd"),
        "unexpected mode {mode}"
    );
    let _ = host
        .prepare_submit(
            &mut host.process(pref).unwrap().lock().unwrap(),
            Some(&[buf_ref]),
            0,
            &[],
        )
        .expect("prepare");
    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

fn open_quota_lavapipe_host(
    shm: Option<PathBuf>,
    sock: Option<PathBuf>,
    quota: ClientQuotaConfig,
) -> VulkanHost {
    let probe = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("probe");
    let uuid =
        crate::config::parse_device_uuid(&probe.device_summary().device_uuid).expect("parse uuid");
    assert!(probe.shutdown());
    assert!(
        VulkanHost::open_for_uuid(
            None,
            BackendPreference::Lavapipe,
            Some([0xfe; 16]),
            2,
            quota,
            None,
            None,
            false,
        )
        .is_err()
    );
    VulkanHost::open_for_uuid(
        None,
        BackendPreference::Lavapipe,
        Some(uuid),
        2,
        quota,
        shm,
        sock,
        false,
    )
    .expect("open_for_uuid")
}

#[test]
fn live_lavapipe_detach_does_not_block_a_peer_or_lose_quota_and_indices() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host =
        Arc::new(VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).unwrap());
    let a = host.new_process_with_scope(77).unwrap();
    let b = host.new_process_with_scope(77).unwrap();
    let desc = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    host.new_buffer(a, 128, 0, 0, None, &[]).unwrap();
    let tex = host.new_texture(a, &desc, false, 0).unwrap().2.unwrap();
    let sampler = host.new_sampler(a, &[0; 24]).unwrap().1;
    let handle = host.process(a).unwrap();
    let (ready, locked) = std::sync::mpsc::channel();
    let (resume, gate) = std::sync::mpsc::channel();
    let timeout = Duration::from_secs(5);
    let holder = std::thread::spawn(move || {
        let _held = handle.lock().unwrap();
        ready.send(()).unwrap();
        gate.recv_timeout(timeout).unwrap();
    });
    locked.recv_timeout(timeout).unwrap();
    let stale = host.process(a).unwrap();
    let retiring = Arc::clone(&host);
    let worker = std::thread::spawn(move || retiring.release_process(a));
    let deadline = Instant::now() + timeout;
    while host.process(a).is_ok() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(!host.release_process(a));
    host.new_buffer(b, 256, 0, 0, None, &[]).unwrap();
    let peer_tex = host.new_texture(b, &desc, false, 0).unwrap().2.unwrap();
    assert_ne!(tex, peer_tex);
    let usage = host.client_usage(77);
    assert_eq!(
        (
            usage.active_processes,
            usage.buffers,
            usage.textures,
            usage.vram_bytes
        ),
        (2, 2, 2, 512)
    );
    assert!(host.texture_indices.lock().unwrap().free.is_empty());
    assert!(host.sampler_indices.lock().unwrap().free.is_empty());
    resume.send(()).unwrap();
    holder.join().unwrap();
    assert!(worker.join().unwrap());
    assert!(stale.lock().is_err());
    let usage = host.client_usage(77);
    assert_eq!(
        (
            usage.active_processes,
            usage.buffers,
            usage.textures,
            usage.vram_bytes
        ),
        (1, 1, 1, 320)
    );
    assert_eq!(host.texture_indices.lock().unwrap().free, [tex]);
    assert_eq!(host.sampler_indices.lock().unwrap().free, [sampler]);
    assert!(host.release_process(b));
    assert_eq!(host.lock_host().client_quotas.active_client_count(), 0);
    assert_eq!(host.texture_indices.lock().unwrap().free, [tex, peer_tex]);
    assert_eq!(host.sampler_indices.lock().unwrap().free, [sampler]);
    assert!(Arc::try_unwrap(host).unwrap().shutdown());
}

#[test]
fn concurrent_texture_commits_share_one_quota_and_return_rejected_indices() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let quota = ClientQuotaConfig {
        textures_per_client: 1,
        ..ClientQuotaConfig::default()
    };
    let host = VulkanHost::open_for_uuid(
        None,
        BackendPreference::Lavapipe,
        None,
        4,
        quota,
        None,
        None,
        false,
    )
    .unwrap();
    let desc = decode_texture_descriptor(&make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0)).unwrap();
    let prepare = |pref| {
        let PreparedNewTexture::Allocate(prep) =
            host.prepare_new_texture(pref, desc, false, 0).unwrap()
        else {
            panic!("expected a private allocation")
        };
        VulkanHost::alloc_device_texture_unlocked(&prep).unwrap()
    };
    let a = host.new_process_with_scope(9).unwrap();
    let b = host.new_process_with_scope(9).unwrap();
    let late = prepare(a);
    let late_index = late.assigned_idx.unwrap();
    let gate = std::sync::Barrier::new(2);
    let commit = |pref, texture| {
        gate.wait();
        host.commit_new_texture(pref, desc, false, 0, texture)
    };
    let first = prepare(a);
    let second = prepare(b);
    let results = std::thread::scope(|scope| {
        let worker = scope.spawn(|| commit(a, first));
        let other = commit(b, second);
        [worker.join().unwrap(), other]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .any(|r| matches!(r, Err(e) if e.contains("texture quota")))
    );
    let usage = host.client_usage(9);
    assert_eq!((usage.textures, usage.vram_bytes), (1, 64));
    assert_eq!(host.texture_indices.lock().unwrap().free.len(), 1);
    assert!(host.release_process(a));
    assert!(host.commit_new_texture(a, desc, false, 0, late).is_err());
    assert!(host.release_process(b));
    let indices = host.texture_indices.lock().unwrap().free.clone();
    assert_eq!(indices.len(), 3);
    assert!(indices.contains(&late_index));
    assert_eq!(
        indices
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    assert_eq!(host.lock_host().client_quotas.active_client_count(), 0);
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_uuid_filtering_and_client_scope_quotas() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let quota = ClientQuotaConfig {
        clients: 2,
        textures_per_client: 2,
        buffers_per_client: 1,
        vram_bytes_per_client: 8192,
        host_imports_per_client: 1,
        in_flight_per_client: 2,
    };
    let host = open_quota_lavapipe_host(None, None, quota);
    let pref1 = host.new_process_with_scope(0xAA01).expect("scope1");
    let pref2 = host.new_process_with_scope(0xAA02).expect("scope2");
    assert!(host.new_process_with_scope(0xAA03).is_err());

    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (t1, _, _, _) = host.new_texture(pref1, &tex_raw, true, 42).expect("t1");
    let (t2, _, _, _) = host.new_texture(pref2, &tex_raw, true, 42).expect("t2");
    assert_ne!((t1, pref1), (t2, pref2));
    assert!(
        host.surfaces_handle()
            .lock()
            .unwrap()
            .resolve_present_source_scoped(0xAA01, 42)
            .is_some()
    );
    assert!(
        host.surfaces_handle()
            .lock()
            .unwrap()
            .resolve_present_source_scoped(0xAA02, 42)
            .is_some()
    );

    let (b1, _) = host
        .new_buffer(pref1, 128, 0, 0, None, &[7u8; 4])
        .expect("b1");
    assert_eq!(host.client_usage(0xAA01).buffers, 1);
    assert!(host.new_buffer(pref1, 128, 0, 0, None, &[8u8; 4]).is_err());
    assert!(
        host.delete_object(pref1, 1000, u64::from(b1))
            .expect("del b1")
    );
    assert_eq!(host.client_usage(0xAA01).buffers, 0);
    assert!(host.new_buffer(pref1, 128, 0, 0, None, &[9u8; 4]).is_ok());

    assert!(host.release_process(pref1));
    assert!(host.release_process(pref2));
    assert_eq!(host.client_usage(0xAA01).active_processes, 0);
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_multi_display_present_and_dmabuf_routing() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp_dir = PathBuf::from(format!("/tmp/xsim-gpud-multidisp-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp_dir));
    std::fs::create_dir_all(&tmp_dir).expect("mkdir");
    let shm_path = tmp_dir.join("frames.shm");
    let host = open_quota_lavapipe_host(Some(shm_path), None, ClientQuotaConfig::default());
    let pref = host.new_process_with_scope(77).expect("scope 77");
    let q = host.new_command_queue(pref, 32).expect("queue");
    let tex_raw = make_raw_texture_desc(2, 0x17, 80, 4, 4, 1, 0);
    let (t0, _, _, _) = host.new_texture(pref, &tex_raw, true, 100).expect("t0");
    let (t2, _, _, _) = host.new_texture(pref, &tex_raw, true, 101).expect("t2");
    for (seq, tref) in [(1, t0), (2, t2)] {
        let seg = build_test_segment_block(
            0,
            0,
            0,
            &build_test_render_pass_clear_cmd(tref, 4, 4, [0.1, 0.2, 0.3, 1.0]),
        );
        host.submit_command_buffer(pref, q, seq, 1, &pack_test_segments(&[seg]))
            .expect("submit");
    }
    let arg2 = (u64::from(crate::display::XSIM_FRAME_BGRA) << 32) | 1;
    let p0 = build_present_payload(4, 4, 16, [0, 0, 4, 4]);
    let mut p2 = p0.clone();
    p2.extend_from_slice(&2u32.to_le_bytes());
    assert_eq!(
        host.present_iosurface_scoped(77, 100, 1, arg2, &p0)
            .expect("disp0")
            .1,
        1
    );
    assert_eq!(
        host.present_iosurface_scoped(77, 101, 2, arg2, &p2)
            .expect("disp2")
            .1,
        1
    );

    let wait_display = |id| {
        let signal = host.displays.signal_for(77, id);
        crate::display::export_presented_dmabuf_since(&signal, 0, 200).expect("export display")
    };
    let (_, d0) = wait_display(0);
    let (_, d2) = wait_display(2);
    assert_eq!(u64::from_le_bytes(d0[0..8].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(d2[0..8].try_into().unwrap()), 2);
    assert!(host.release_process(pref));
    assert!(host.shutdown());
    assert!(tmp_dir.join("frames.scope-77.2.shm").exists());
    drop(std::fs::remove_dir_all(&tmp_dir));
}

#[test]
fn live_lavapipe_retains_more_than_64_orphan_dirty_surfaces_and_releases_explicitly() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host =
        VulkanHost::open(None, BackendPreference::Lavapipe, 2, None, None).expect("open lavapipe");
    let pref = host.new_process_with_scope(88).expect("scope 88");
    let q = host.new_command_queue(pref, 32).expect("queue");
    let tex_raw = make_raw_texture_desc(2, 0x17, 80, 4, 4, 1, 0);

    // Create >64 GPU-dirty shared IOSurfaces and drop each MTLTexture holder without readback.
    for idx in 1u32..=80u32 {
        let iosurf_id = 5000 + idx;
        let (tref, _, _, _) = host
            .new_texture(pref, &tex_raw, true, iosurf_id)
            .expect("new_texture");
        let seg = build_test_segment_block(
            0,
            0,
            0,
            &build_test_render_pass_clear_cmd(tref, 4, 4, [0.25, 0.5, 0.75, 1.0]),
        );
        host.submit_command_buffer(pref, q, idx, 1, &pack_test_segments(&[seg]))
            .expect("submit clear");
        assert!(
            host.delete_object(pref, 1001, u64::from(tref))
                .expect("delete tex")
        );
    }

    // All 80 orphaned GPU-dirty surfaces remain available (no FIFO eviction at 64).
    for idx in 1u32..=80u32 {
        let iosurf_id = 5000 + idx;
        let readback = host
            .prepare_readback_iosurface_scoped(88, iosurf_id, 64, 16)
            .expect("prepare readback");
        assert!(
            readback.is_some(),
            "surface {iosurf_id} unexpectedly evicted"
        );
    }

    // Releasing an orphaned GPU-dirty surface removes it immediately without draining errors.
    let (orphan_ref, _, _, _) = host
        .new_texture(pref, &tex_raw, true, 6100)
        .expect("new orphan texture");
    let seg = build_test_segment_block(
        0,
        0,
        0,
        &build_test_render_pass_clear_cmd(orphan_ref, 4, 4, [1.0, 0.0, 0.0, 1.0]),
    );
    host.submit_command_buffer(pref, q, 81, 1, &pack_test_segments(&[seg]))
        .expect("submit orphan");
    assert!(
        host.delete_object(pref, 1001, u64::from(orphan_ref))
            .expect("delete orphan")
    );
    host.release_iosurface(88, 6100);
    assert!(
        host.prepare_readback_iosurface_scoped(88, 6100, 64, 16)
            .expect("post-release prepare")
            .is_none()
    );

    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_hardware_host_imported_submit_drains_synchronously_and_delete_drains_readers() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Ok(host) = VulkanHost::open(None, BackendPreference::Hardware, 4, None, None) else {
        return;
    };
    let pref = host.new_process();
    let handle = host.process(pref).unwrap();
    let queue_ref = host.new_command_queue(pref, 32).expect("queue");
    let fd = crate::protocol::create_memfd_with_bytes("hw-sync-ro", &vec![0x42u8; 32768], 32768);
    let (buf_ref, mode) = host
        .new_buffer(pref, 32768, 0, 32768, Some(fd), &[])
        .expect("buf");
    if mode != "host_import" {
        assert!(host.release_process(pref));
        assert!(host.shutdown());
        return;
    }

    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, false, 0).expect("tex");
    let mut blit_pay = [0u8; 88];
    blit_pay[0..4].copy_from_slice(&buf_ref.to_le_bytes());
    blit_pay[4..8].copy_from_slice(&tex_ref.to_le_bytes());
    blit_pay[16..24].copy_from_slice(&16_u64.to_le_bytes());
    blit_pay[24..32].copy_from_slice(&64_u64.to_le_bytes());
    blit_pay[32..40].copy_from_slice(&4_u64.to_le_bytes());
    blit_pay[40..48].copy_from_slice(&4_u64.to_le_bytes());
    blit_pay[48..56].copy_from_slice(&1_u64.to_le_bytes());
    let seg = build_test_segment_block(2, 0, 0, &make_cmd_packet(300, &blit_pay));
    let payload = pack_test_segments(&[seg]);
    let prepared = host
        .prepare_submit(&mut handle.lock().unwrap(), Some(&[buf_ref]), 1, &payload)
        .expect("prepare submit");
    let outcome = host
        .encode_and_commit_submit(
            &mut handle.lock().unwrap(),
            queue_ref,
            1,
            &payload,
            true,
            &prepared.dirty_shmem,
            0,
            0,
            &mut DeferredReleases::default(),
        )
        .expect("encode submit");
    let SubmitStepOutcome::NeedSyncWriteback(wb) = outcome else {
        panic!("expected synchronous drain for CB reading host_imported buffer");
    };
    let sync_res = host.wait_sync_writeback(&handle, &wb).expect("wait sync");
    VulkanHost::finish_sync_writeback_deferred(&mut handle.lock().unwrap(), sync_res)
        .expect("finish deferred");

    {
        let proc = &mut *handle.lock().unwrap();
        push_test_in_flight_buffers(proc, queue_ref, vec![buf_ref], vec![], false);
    }
    let del_plan = host
        .prepare_delete_object(pref, 1000, u64::from(buf_ref))
        .expect("prepare delete");
    assert_eq!(del_plan.cbs_to_drain.len(), 1);
    // Committed only now: the GPU could finish an empty buffer before the delete looks for it.
    del_plan.cbs_to_drain[0].commit().expect("commit");
    VulkanHost::drain_cbs(&del_plan.cbs_to_drain).expect("drain reader cbs");
    host.apply_deferred_releases_sync(del_plan.deferred);
    assert!(del_plan.removed);

    assert!(host.release_process(pref));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_replace_region_drains_cross_process_iosurface_holders() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let proc_a = host.new_process_with_scope(0x51).expect("proc_a");
    let proc_b = host.new_process_with_scope(0x51).expect("proc_b");
    let q_b = host.new_command_queue(proc_b, 32).expect("q_b");
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_a, _, _, _) = host
        .new_texture(proc_a, &tex_raw, true, 7701)
        .expect("tex_a");
    let (tex_b, _, _, share_b) = host
        .new_texture(proc_b, &tex_raw, true, 7701)
        .expect("tex_b");
    assert!(share_b.reused_existing);
    {
        let handle = host.process(proc_b).unwrap();
        let proc = &mut *handle.lock().unwrap();
        let cb = proc
            .queues
            .get(&q_b)
            .expect("q_b")
            .command_buffer()
            .expect("cb");
        cb.commit().expect("commit");
        proc.in_flight.push_back(InFlightSubmission {
            sync_token: None,
            cb,
            touched_buffers: vec![],
            written_buffers: vec![],
            touched_textures: vec![tex_b],
            deferred_texture_indices: vec![],
            deferred_sampler_indices: vec![],
            deferred_pending_pipelines: vec![],
            deferred_buffers: vec![],
        });
    }
    let pixels = vec![0x7f_u8; 64];
    let rep_cmd = build_texture_region_cmd(2, tex_a, [0; 3], [4, 4, 1], (0, 0), (16, 0), &pixels);
    let mut prep = host
        .prepare_replace_region(proc_a, &rep_cmd, None)
        .expect("prepare replace");
    let pending = prep.take_pending_cbs();
    assert_eq!(pending.len(), 1);
    assert!(
        host.process(proc_b)
            .unwrap()
            .lock()
            .unwrap()
            .in_flight
            .is_empty()
    );
    VulkanHost::drain_cbs(&pending).expect("drain holder cb");
    VulkanHost::upload_replace_region(&prep, &pixels).expect("upload");
    host.apply_deferred_releases_sync(prep.deferred);
    assert!(host.release_process(proc_a));
    assert!(host.release_process(proc_b));
    drop((prep.texture, pending));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_present_iosurface_drains_holder_in_flight_cbs() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process_with_scope(0x52).expect("pref");
    let queue_ref = host.new_command_queue(pref, 32).expect("q");
    let tex_raw = make_raw_texture_desc(2, 0x07, 80, 4, 4, 1, 0);
    let (tex_ref, _, _, _) = host.new_texture(pref, &tex_raw, true, 8801).expect("tex");
    {
        let handle = host.process(pref).unwrap();
        let proc = &mut *handle.lock().unwrap();
        let cb = proc
            .queues
            .get(&queue_ref)
            .expect("q")
            .command_buffer()
            .expect("cb");
        cb.commit().expect("commit");
        proc.in_flight.push_back(InFlightSubmission {
            sync_token: None,
            cb,
            touched_buffers: vec![],
            written_buffers: vec![],
            touched_textures: vec![tex_ref],
            deferred_texture_indices: vec![],
            deferred_sampler_indices: vec![],
            deferred_pending_pipelines: vec![],
            deferred_buffers: vec![],
        });
    }
    let prepared = host
        .prepare_present_iosurface(0x52, 8801)
        .expect("prepare present");
    assert_eq!(prepared.pending_cbs.len(), 1);
    assert!(
        host.process(pref)
            .unwrap()
            .lock()
            .unwrap()
            .in_flight
            .is_empty()
    );
    VulkanHost::drain_cbs(&prepared.pending_cbs).expect("drain holder cb");
    host.apply_deferred_releases_sync(prepared.deferred);
    assert!(host.release_process(pref));
    drop((prepared.src_tex, prepared.pending_cbs));
    assert!(host.shutdown());
}

#[test]
fn live_lavapipe_answers_addresses_and_resource_ids() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let new_buffer = || {
        host.new_buffer(pref, 64, 0, 4096, None, &[])
            .expect("buffer")
            .0
    };
    let (first, second) = (new_buffer(), new_buffer());
    let address = host.gpu_address(pref, first).expect("address");
    assert_ne!(address, 0);
    assert_eq!(host.gpu_address(pref, first), Ok(address));
    assert_ne!(host.gpu_address(pref, second), Ok(address));

    let raw = make_raw_texture_desc(2, 1, 80, 4, 4, 1, 2);
    let new_texture = || host.new_texture(pref, &raw, false, 0).expect("texture").0;
    let (texture, other) = (new_texture(), new_texture());
    let id = host.gpu_resource_id(pref, texture).expect("id");
    assert_ne!(id, 0);
    assert_ne!(host.gpu_resource_id(pref, other), Ok(id));

    assert!(host.gpu_address(pref, texture).is_err());
    assert!(host.gpu_resource_id(pref, first).is_err());
    assert!(host.gpu_address(pref + 1, first).is_err());
}

fn test_words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// Two buffers, a texture and a constant, as `newArgumentEncoderWithArguments:` describes them.
fn test_argument_description() -> Vec<u8> {
    let member = |offset: u32, id: u32, kind: u32, count: u32, ty: &[u32]| {
        let place = [test_words(&[offset, id, 57, 0, 0, 1]), vec![0]].concat();
        let binding = [
            test_words(&[kind, id, count]),
            test_words(ty),
            vec![0xff; 8],
        ]
        .concat();
        [vec![0], place, binding].concat()
    };
    [
        b"MTLPSBIN".to_vec(),
        test_words(&[2, 1, 3]),
        member(0, 0, 0x222, 2, &[3, 0, 0, 4, 4, 0]),
        member(16, 4, 0x204, 1, &[0, 2, 0]),
        member(24, 6, 0x208, 1, &[3, 0, 0, 4, 4, 0]),
    ]
    .concat()
}

/// A request of the app's driver that sets arguments.
fn test_argument_request(kind: u8, index: u64, count: u64, values: &[u32]) -> Vec<u8> {
    let place = [index.to_le_bytes(), count.to_le_bytes()].concat();
    [&[kind][..], &place, &[0; 3], &test_words(values)].concat()
}

#[test]
fn live_lavapipe_argument_encoder_writes_addresses_and_ids_for_the_app() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let layout = host
        .new_argument_layout(pref, &test_argument_description())
        .expect("layout");
    let (encoder, length, alignment) = host.new_argument_encoder(pref, layout).expect("encoder");
    assert_eq!((length, alignment), (32, 8));

    let fd = crate::protocol::create_memfd_with_bytes("shm-arguments", &[7u8; 128], 4096);
    let target = host
        .new_buffer(pref, 128, 0, 4096, Some(fd), &[])
        .expect("target")
        .0;
    let new_buffer = || {
        host.new_buffer(pref, 64, 0, 4096, None, &[])
            .expect("buffer")
            .0
    };
    let (first, second) = (new_buffer(), new_buffer());
    let raw = make_raw_texture_desc(2, 1, 80, 4, 4, 1, 2);
    let texture = host.new_texture(pref, &raw, false, 0).expect("texture").0;
    let set = |kind, index, count, values: &[u32]| {
        host.set_arguments(
            pref,
            encoder,
            &test_argument_request(kind, index, count, values),
        )
    };
    assert!(set(1, 0, 1, &[first, 0, 0]).is_err(), "no argument buffer");
    assert!(host.constant_data_offset(pref, encoder, target, 6).is_err());
    set(0, 0, 1, &[target, 64, 0]).expect("argument buffer");
    set(1, 0, 2, &[first, 0, 0, second, 16, 0]).expect("buffers");
    set(2, 4, 1, &[texture, 0, 0]).expect("texture");
    assert_eq!(host.constant_data_offset(pref, encoder, target, 6), Ok(88));
    assert!(host.constant_data_offset(pref, encoder, first, 6).is_err());

    let argument = |at: usize| {
        let handle = host.process(pref).unwrap();
        let proc = handle.lock().unwrap();
        let hosted = proc.buffers.get(&target).expect("target");
        let shmem = hosted.guest_shmem.as_ref().expect("shared with the app");
        let bytes = shmem.as_slice()[at..at + 8].try_into();
        u64::from_le_bytes(bytes.expect("eight bytes"))
    };
    assert_eq!(Ok(argument(64)), host.gpu_address(pref, first));
    assert_eq!(argument(72), host.gpu_address(pref, second).unwrap() + 16);
    assert_eq!(Ok(argument(80)), host.gpu_resource_id(pref, texture));
    assert_eq!(argument(56), 0x0707_0707_0707_0707);
    set(1, 1, 1, &[0, 0, 0]).expect("nil");
    assert_eq!(argument(72), 0);

    assert!(set(1, 7, 1, &[first, 0, 0]).is_err(), "no such argument");
    assert!(
        set(1, 0, 1, &[target + 100, 0, 0]).is_err(),
        "no such buffer"
    );
    assert!(set(1, 0, u64::MAX, &[first, 0, 0]).is_err(), "too few refs");
    assert!(set(1, u64::MAX, 2, &[first, 0, 0, first, 0, 0]).is_err());
    assert!(set(9, 0, 1, &[first, 0, 0]).is_err(), "no such kind");
    set(0, 0, 1, &[target, 120, 0]).expect("argument buffer");
    assert!(
        set(2, 4, 1, &[texture, 0, 0]).is_err(),
        "outside the buffer"
    );

    assert_eq!(host.delete_object(pref, 1010, layout.into()), Ok(true));
    set(0, 0, 1, &[target, 0, 0]).expect("the encoder keeps its layout");
    set(2, 4, 1, &[texture, 0, 0]).expect("texture");
    assert_eq!(host.delete_object(pref, 1011, encoder.into()), Ok(true));
    assert!(set(0, 0, 1, &[target, 0, 0]).is_err());
}

#[test]
fn live_lavapipe_keeps_the_memory_of_a_buffer_with_a_known_address() {
    let _guard = LIVE_VULKAN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let host = VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None).expect("open");
    let pref = host.new_process();
    let handle = host.process(pref).unwrap();
    let queue_ref = host.new_command_queue(pref, 64).expect("queue");
    let fd = crate::protocol::create_memfd_with_bytes("shm-address", &[1u8; 64], 4096);
    let (buffer, _) = host
        .new_buffer(pref, 64, 0, 4096, Some(fd), &[])
        .expect("buffer");
    let address = host.gpu_address(pref, buffer).expect("address");
    {
        let proc = &mut *handle.lock().unwrap();
        push_test_in_flight_buffers(proc, queue_ref, vec![buffer], vec![], false);
        let hosted = proc.buffers.get_mut(&buffer).expect("hosted");
        hosted.guest_shmem.as_mut().expect("shmem").as_mut_slice()[0] = 99;
    }
    let submit = host
        .prepare_submit(&mut handle.lock().unwrap(), Some(&[buffer]), 0, &[])
        .expect("prepare");
    // It waits for the earlier work instead of moving the buffer.
    assert_eq!(submit.pending_cbs.len(), 1);
    assert_eq!(host.gpu_address(pref, buffer), Ok(address));
    // Committed only now: the GPU could finish an empty buffer before the submission looks for it.
    submit.pending_cbs[0].commit().expect("commit");
    VulkanHost::drain_cbs(&submit.pending_cbs).expect("wait");
}
