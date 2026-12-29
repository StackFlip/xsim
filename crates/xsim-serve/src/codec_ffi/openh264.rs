//! Runtime `dlopen` `OpenH264` (`libopenh264.so.8` or `libopenh264.so.7`) encoder bindings.
//!
//! Version 8 (`OpenH264` 2.6) made two structures longer: each layer of an encoded frame and the
//! source picture. The encoder writes an array of layers, so the layout must be the library's own.

use std::ffi::{c_float, c_int, c_longlong, c_uint, c_void};
use std::ptr;

use libloading::Library;

use super::DEFAULT_H264_FPS;
use super::{I420Frame, fill_i420, load_sym};
use crate::frame_store::{FrameView, RawFrame};

const VIDEO_FRAME_TYPE_SKIP: c_int = 4;
const ENCODER_OPTION_RC_FRAME_SKIP: c_int = 9;
const VIDEO_FORMAT_I420: c_int = 23;
const RC_BITRATE_MODE: c_int = 1;
const MIN_OPENH264_DIM: u32 = 16;
const MAX_LAYER_NUM_OF_FRAME: usize = 128;

const VTABLE_INITIALIZE: usize = 0;
const VTABLE_UNINITIALIZE: usize = 3;
const VTABLE_ENCODE_FRAME: usize = 4;
const VTABLE_FORCE_INTRA: usize = 6;
// Verified on x86_64 libopenh264.so.2.4.1. The live vtable's slot 7
// resolves to SetOption, whose case 25 calls SetTraceLevel(int) before
// Initialize. Level 1 retained validation errors and suppressed warnings.
const VTABLE_SET_OPTION: usize = 7;
const ENCODER_OPTION_TRACE_LEVEL: c_int = 25;
const WELS_LOG_ERROR: c_int = 1;

type WelsCreateFn = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type WelsDestroyFn = unsafe extern "C" fn(*mut c_void);
/// Fills in major, minor, revision and a reserved number.
type WelsVersionFn = unsafe extern "C" fn(*mut [c_uint; 4]);
type InitBaseFn = unsafe extern "C" fn(*mut c_void, *const SEncParamBase) -> c_int;
type SetOptionFn = unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int;
type UninitFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type EncodeFrameFn = unsafe extern "C" fn(*mut c_void, *const SSourcePicture, *mut c_void) -> c_int;
type ForceIntraFn = unsafe extern "C" fn(*mut c_void, u8, c_int) -> c_int;

#[repr(C)]
struct SEncParamBase {
    usage_type: c_int,
    pic_width: c_int,
    pic_height: c_int,
    target_bitrate: c_int,
    rc_mode: c_int,
    max_frame_rate: c_float,
}

#[repr(C)]
struct SSourcePicture {
    color_format: c_int,
    stride: [c_int; 4],
    data: [*mut u8; 4],
    pic_width: c_int,
    pic_height: c_int,
    timestamp: c_longlong,
    /// Which planes to measure (`bPsnrY`, `bPsnrU`, `bPsnrV`). Version 7 ends before this field.
    psnr: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SLayerBSInfo {
    ui_temporal_id: u8,
    ui_spatial_id: u8,
    ui_quality_id: u8,
    pad0: u8,
    e_frame_type: c_int,
    ui_layer_type: u8,
    pad1: [u8; 3],
    sub_seq_id: c_int,
    i_nal_count: c_int,
    pad2: c_int,
    p_nal_length_in_byte: *mut c_int,
    p_bs_buf: *mut u8,
}

/// `SLayerBSInfo` of version 8.
#[repr(C)]
#[derive(Clone, Copy)]
struct SLayerBSInfoV8 {
    base: SLayerBSInfo,
    psnr: [c_float; 3],
}

#[repr(C)]
struct SFrameBSInfo<L> {
    i_layer_num: c_int,
    pad0: c_int,
    s_layer_info: [L; MAX_LAYER_NUM_OF_FRAME],
    e_frame_type: c_int,
    i_frame_size_in_bytes: c_int,
    ui_time_stamp: c_longlong,
}

/// The structure layouts of the supported library versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Abi {
    V7,
    V8,
}

impl Abi {
    /// The layout of a library whose file name does not tell its version.
    fn of_release(major: c_uint, minor: c_uint) -> Result<Self, String> {
        match (major, minor) {
            (2, 0..=5) => Ok(Self::V7),
            (2, 6) => Ok(Self::V8),
            _ => Err(format!("OpenH264 {major}.{minor} is not supported")),
        }
    }
}

/// What `EncodeFrame` fills in, in the layout of the loaded library.
enum FrameInfo {
    V7(Box<SFrameBSInfo<SLayerBSInfo>>),
    V8(Box<SFrameBSInfo<SLayerBSInfoV8>>),
}

impl FrameInfo {
    fn zeroed(abi: Abi) -> Self {
        let base = SLayerBSInfo {
            ui_temporal_id: 0,
            ui_spatial_id: 0,
            ui_quality_id: 0,
            pad0: 0,
            e_frame_type: 0,
            ui_layer_type: 0,
            pad1: [0; 3],
            sub_seq_id: 0,
            i_nal_count: 0,
            pad2: 0,
            p_nal_length_in_byte: ptr::null_mut(),
            p_bs_buf: ptr::null_mut(),
        };
        match abi {
            Abi::V7 => Self::V7(Box::new(SFrameBSInfo::of(base))),
            Abi::V8 => Self::V8(Box::new(SFrameBSInfo::of(SLayerBSInfoV8 {
                base,
                psnr: [0.0; 3],
            }))),
        }
    }

    fn as_mut_ptr(&mut self) -> *mut c_void {
        match self {
            Self::V7(info) => (&raw mut **info).cast(),
            Self::V8(info) => (&raw mut **info).cast(),
        }
    }

    fn annexb(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::V7(info) => extract_annexb_layers(info, |layer| layer),
            Self::V8(info) => extract_annexb_layers(info, |layer| &layer.base),
        }
    }
}

impl<L: Copy> SFrameBSInfo<L> {
    const fn of(layer: L) -> Self {
        Self {
            i_layer_num: 0,
            pad0: 0,
            s_layer_info: [layer; MAX_LAYER_NUM_OF_FRAME],
            e_frame_type: 0,
            i_frame_size_in_bytes: 0,
            ui_time_stamp: 0,
        }
    }
}

// SAFETY: Its pointers are read synchronously inside `&mut self` right after `EncodeFrame`.
unsafe impl Send for SFrameBSInfo<SLayerBSInfo> {}
// SAFETY: As above.
unsafe impl Send for SFrameBSInfo<SLayerBSInfoV8> {}

/// Live in-process `OpenH264` encoder instance.
pub struct OpenH264Encoder {
    _lib: Library,
    destroy_fn: WelsDestroyFn,
    encoder: *mut c_void,
    vtbl: *const *const c_void,
    enc_w: u32,
    enc_h: u32,
    timestamp_ms: i64,
    remainder: u32,
    fps: u32,
    planes: I420Frame,
    bs_info: FrameInfo,
}

impl std::fmt::Debug for OpenH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenH264Encoder")
            .field("enc_w", &self.enc_w)
            .field("enc_h", &self.enc_h)
            .field("timestamp_ms", &self.timestamp_ms)
            .finish_non_exhaustive()
    }
}

// SAFETY: `OpenH264Encoder` owns the `ISVCEncoder` pointer exclusively with `&mut self` synchronization.
unsafe impl Send for OpenH264Encoder {}

impl OpenH264Encoder {
    /// Load `OpenH264` and initialize an H.264 encoder sized for `width x height`.
    ///
    /// # Errors
    /// Returns an error if the library is missing or initialization fails.
    pub fn try_new(width: u32, height: u32) -> Result<Self, String> {
        Self::try_new_with_fps(width, height, DEFAULT_H264_FPS)
    }

    /// Like [`Self::try_new`] with an explicit target `fps` (`max_frame_rate`).
    ///
    /// # Errors
    /// Returns an error if the library is missing or initialization fails.
    pub fn try_new_with_fps(width: u32, height: u32, fps: u32) -> Result<Self, String> {
        let (lib, abi) = load_openh264_library()?;
        // SAFETY: Both Wels signatures match the C exports. The encoder retains lib.
        let create_fn: WelsCreateFn = unsafe { load_sym(&lib, b"WelsCreateSVCEncoder\0") }?;
        // SAFETY: WelsDestroyFn matches this export and runs before lib is dropped.
        let destroy_fn: WelsDestroyFn = unsafe { load_sym(&lib, b"WelsDestroySVCEncoder\0") }?;
        let mut encoder: *mut c_void = ptr::null_mut();
        // SAFETY: `create_fn` was resolved from the library and writes into `&mut encoder`.
        let rc = unsafe { create_fn(&raw mut encoder) };
        if rc != 0 || encoder.is_null() {
            return Err(format!("WelsCreateSVCEncoder failed ({rc})"));
        }
        // SAFETY: Non-null `ISVCEncoder` begins with its C++ vtable pointer per ABI.
        let vtbl = unsafe { *encoder.cast::<*const *const c_void>() };
        if vtbl.is_null() {
            // SAFETY: Destroy partially created encoder instance before returning error.
            unsafe { destroy_fn(encoder) };
            return Err("OpenH264 encoder returned null vtable".to_owned());
        }

        let enc_w = align_even(width.max(MIN_OPENH264_DIM));
        let enc_h = align_even(height.max(MIN_OPENH264_DIM));
        let mut inst = Self {
            _lib: lib,
            destroy_fn,
            encoder,
            vtbl,
            enc_w,
            enc_h,
            timestamp_ms: 0,
            remainder: 0,
            fps: fps.clamp(1, 240),
            planes: I420Frame::default(),
            bs_info: FrameInfo::zeroed(abi),
        };
        inst.set_error_logging()?;
        inst.initialize(enc_w, enc_h)?;
        inst.disable_frame_skip()?;
        Ok(inst)
    }

    // The pump already coalesces updates. Dropping the last one here can
    // leave the viewer showing stale pixels indefinitely on an idle display.
    fn disable_frame_skip(&mut self) -> Result<(), String> {
        // SAFETY: Slot 7 is ISVCEncoder::SetOption(ENCODER_OPTION, void*).
        let set: SetOptionFn = unsafe { self.vtable_fn(VTABLE_SET_OPTION) }?;
        let mut enabled = false;
        // SAFETY: RC_FRAME_SKIP reads one bool synchronously on the initialized encoder.
        let rc = unsafe {
            set(
                self.encoder,
                ENCODER_OPTION_RC_FRAME_SKIP,
                (&raw mut enabled).cast(),
            )
        };
        if rc != 0 {
            return Err(format!("OpenH264 disabling frame skip failed ({rc})"));
        }
        Ok(())
    }

    fn set_error_logging(&mut self) -> Result<(), String> {
        // SAFETY: Slot 7 is ISVCEncoder::SetOption(ENCODER_OPTION, void*).
        let set: SetOptionFn = unsafe { self.vtable_fn(VTABLE_SET_OPTION) }?;
        let mut level = WELS_LOG_ERROR;
        // Some builds reject trace configuration before Initialize. Keep their default.
        // SAFETY: The live encoder reads one c_int synchronously for this option.
        let _rc = unsafe {
            set(
                self.encoder,
                ENCODER_OPTION_TRACE_LEVEL,
                (&raw mut level).cast(),
            )
        };
        Ok(())
    }

    fn initialize(&mut self, enc_w: u32, enc_h: u32) -> Result<(), String> {
        let w_i = c_int::try_from(enc_w).map_err(|_| "width overflow".to_owned())?;
        let h_i = c_int::try_from(enc_h).map_err(|_| "height overflow".to_owned())?;
        let param = SEncParamBase {
            usage_type: 0,
            pic_width: w_i,
            pic_height: h_i,
            target_bitrate: c_int::try_from(target_bitrate(enc_w, enc_h)).unwrap_or(2_000_000),
            rc_mode: RC_BITRATE_MODE,
            max_frame_rate: f32::from(u16::try_from(self.fps).unwrap_or(30)),
        };
        // SAFETY: InitBaseFn matches the ISVCEncoder method at VTABLE_INITIALIZE.
        let init_fn: InitBaseFn = unsafe { self.vtable_fn(VTABLE_INITIALIZE) }?;
        // SAFETY: `self.encoder` and `param` match `ISVCEncoder::Initialize` ABI.
        let rc = unsafe { init_fn(self.encoder, &raw const param) };
        if rc != 0 {
            return Err(format!(
                "OpenH264 Initialize({enc_w}x{enc_h}) failed ({rc})"
            ));
        }
        Ok(())
    }

    /// Encode one `RawFrame` into Annex B `H.264` NAL units. A skipped frame returns an empty vector.
    ///
    /// # Errors
    /// Returns an error when frame conversion fails or `OpenH264` returns non-zero.
    pub fn encode_frame(&mut self, frame: &RawFrame, force_idr: bool) -> Result<Vec<u8>, String> {
        self.encode_frame_view(frame.as_view(), force_idr)
    }

    /// Borrowed-view variant of [`Self::encode_frame`].
    ///
    /// # Errors
    /// Returns an error when frame conversion fails or `OpenH264` returns non-zero.
    pub fn encode_frame_view(
        &mut self,
        frame: FrameView<'_>,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        if force_idr {
            // SAFETY: ForceIntraFn matches the ISVCEncoder method at VTABLE_FORCE_INTRA.
            let force_fn: ForceIntraFn = unsafe { self.vtable_fn(VTABLE_FORCE_INTRA) }?;
            // SAFETY: `self.encoder` is initialized and slot 6 is `ForceIntraFrame(bool, int)`.
            let rc = unsafe { force_fn(self.encoder, 1, -1) };
            if rc != 0 {
                return Err(format!("OpenH264 ForceIntraFrame failed ({rc})"));
            }
        }
        let i420 = &mut self.planes;
        fill_i420(frame, MIN_OPENH264_DIM, i420)?;
        if i420.width != self.enc_w || i420.height != self.enc_h {
            return Err(format!(
                "OpenH264 frame geometry changed from {}x{} to {}x{}",
                self.enc_w, self.enc_h, i420.width, i420.height
            ));
        }
        let w_i = c_int::try_from(i420.width).map_err(|_| "width overflow".to_owned())?;
        let h_i = c_int::try_from(i420.height).map_err(|_| "height overflow".to_owned())?;
        let cw_i = w_i / 2;
        let pic = SSourcePicture {
            color_format: VIDEO_FORMAT_I420,
            stride: [w_i, cw_i, cw_i, 0],
            data: [
                i420.y_plane.as_mut_ptr(),
                i420.u_plane.as_mut_ptr(),
                i420.v_plane.as_mut_ptr(),
                ptr::null_mut(),
            ],
            pic_width: w_i,
            pic_height: h_i,
            timestamp: self.timestamp_ms,
            psnr: [0; 3],
        };
        advance_timestamp(&mut self.timestamp_ms, &mut self.remainder, self.fps);
        // SAFETY: EncodeFrameFn matches the ISVCEncoder method at VTABLE_ENCODE_FRAME.
        let encode_fn: EncodeFrameFn = unsafe { self.vtable_fn(VTABLE_ENCODE_FRAME) }?;
        let bs_ptr = self.bs_info.as_mut_ptr();
        // SAFETY: `pic` plane pointers remain valid across synchronous `EncodeFrame` invocation, and
        // `bs_ptr` has the layout of the loaded library.
        let rc = unsafe { encode_fn(self.encoder, &raw const pic, bs_ptr) };
        if rc != 0 {
            return Err(format!("OpenH264 EncodeFrame failed ({rc})"));
        }
        self.bs_info.annexb()
    }

    /// # Safety
    /// The slot must be in bounds and F must match the method's ABI and signature.
    unsafe fn vtable_fn<F: Copy>(&self, slot: usize) -> Result<F, String> {
        const {
            assert!(size_of::<F>() == size_of::<*const c_void>());
        }
        if self.vtbl.is_null() {
            return Err("OpenH264 null vtable".to_owned());
        }
        // SAFETY: Slot index is within verified `ISVCEncoder` 9-entry vtable.
        let slot_ptr = unsafe { self.vtbl.add(slot) };
        // SAFETY: `slot_ptr` points inside the static `ISVCEncoder` vtable.
        let raw_ptr = unsafe { *slot_ptr };
        if raw_ptr.is_null() {
            return Err(format!("OpenH264 null vtable slot {slot}"));
        }
        // SAFETY: Caller specifies matching `extern "C"` fn type for verified slot index.
        let typed = unsafe { ptr::read((&raw const raw_ptr).cast::<F>()) };
        Ok(typed)
    }
}

impl Drop for OpenH264Encoder {
    fn drop(&mut self) {
        // SAFETY: ISVCEncoder slot 3 matches UninitFn.
        if let Ok(uninit_fn) = unsafe { self.vtable_fn::<UninitFn>(VTABLE_UNINITIALIZE) } {
            // SAFETY: `self.encoder` is valid until `WelsDestroySVCEncoder`.
            let _rc = unsafe { uninit_fn(self.encoder) };
        }
        // SAFETY: `self.encoder` was allocated by `WelsCreateSVCEncoder` from `_lib`.
        unsafe { (self.destroy_fn)(self.encoder) };
    }
}

pub(crate) fn target_bitrate(width: u32, height: u32) -> u64 {
    let width = align_even(width.max(MIN_OPENH264_DIM));
    let height = align_even(height.max(MIN_OPENH264_DIM));
    (u64::from(width) * u64::from(height))
        .saturating_mul(4)
        .clamp(500_000, 12_000_000)
}

fn load_openh264_library() -> Result<(Library, Abi), String> {
    for (name, abi) in [
        ("libopenh264.so.8", Some(Abi::V8)),
        ("libopenh264.so.7", Some(Abi::V7)),
        ("libopenh264.so", None),
    ] {
        // SAFETY: Standard system shared library `dlopen` lookup by SONAME.
        let Ok(lib) = (unsafe { Library::new(name) }) else {
            continue;
        };
        let abi = match abi {
            Some(abi) => abi,
            None => {
                library_release(&lib).and_then(|(major, minor)| Abi::of_release(major, minor))?
            }
        };
        return Ok((lib, abi));
    }
    Err("libopenh264.so.8 or libopenh264.so.7 not found".to_owned())
}

fn library_release(lib: &Library) -> Result<(c_uint, c_uint), String> {
    // SAFETY: WelsVersionFn matches this export.
    let version_fn: WelsVersionFn = unsafe { load_sym(lib, b"WelsGetCodecVersionEx\0") }?;
    let mut version = [0; 4];
    // SAFETY: The function writes four numbers.
    unsafe { version_fn(&raw mut version) };
    let [major, minor, ..] = version;
    Ok((major, minor))
}

fn extract_annexb_layers<L>(
    info: &SFrameBSInfo<L>,
    base: impl Fn(&L) -> &SLayerBSInfo,
) -> Result<Vec<u8>, String> {
    if info.e_frame_type == VIDEO_FRAME_TYPE_SKIP {
        return Ok(Vec::new());
    }
    let layer_num = usize::try_from(info.i_layer_num)
        .unwrap_or(0)
        .min(MAX_LAYER_NUM_OF_FRAME);
    let mut out =
        Vec::with_capacity(usize::try_from(info.i_frame_size_in_bytes.max(0)).unwrap_or(4096));
    for layer in info.s_layer_info.iter().take(layer_num).map(base) {
        let nal_cnt = usize::try_from(layer.i_nal_count.max(0)).unwrap_or(0);
        if nal_cnt == 0 || layer.p_nal_length_in_byte.is_null() || layer.p_bs_buf.is_null() {
            continue;
        }
        // SAFETY: `p_nal_length_in_byte` points to `nal_cnt` `c_int` lengths written by OpenH264.
        let lengths = unsafe { std::slice::from_raw_parts(layer.p_nal_length_in_byte, nal_cnt) };
        let total_bytes: usize = lengths
            .iter()
            .filter_map(|&n| usize::try_from(n).ok())
            .sum();
        if total_bytes == 0 {
            continue;
        }
        // SAFETY: `p_bs_buf` holds `total_bytes` contiguous Annex B NAL bytes for this layer.
        let layer_bytes = unsafe { std::slice::from_raw_parts(layer.p_bs_buf, total_bytes) };
        out.extend_from_slice(layer_bytes);
    }
    if out.is_empty() {
        return Err("OpenH264 emitted zero bitstream bytes".to_owned());
    }
    Ok(out)
}

const fn align_even(v: u32) -> u32 {
    if v.is_multiple_of(2) {
        v
    } else {
        v.saturating_add(1)
    }
}

// Carry thousandths of a second as an integer numerator over the configured FPS.
fn advance_timestamp(ms: &mut i64, remainder: &mut u32, fps: u32) {
    *remainder += 1000;
    *ms = ms.saturating_add(i64::from(*remainder / fps));
    *remainder %= fps;
}

#[cfg(test)]
mod tests {
    #[test]
    fn rejected_trace_level_is_non_fatal() {
        use std::ffi::{c_int, c_void};

        extern "C" fn reject(_: *mut c_void, _: c_int, _: *mut c_void) -> c_int {
            -1
        }

        if super::load_openh264_library().is_err() {
            return;
        }
        // Substitute only the SetOption call and restore the native table before Drop.
        let mut table = [std::ptr::null(); 9];
        table[super::VTABLE_SET_OPTION] = reject as *const c_void;
        let mut encoder = super::OpenH264Encoder::try_new(64, 64).unwrap();
        let original = std::mem::replace(&mut encoder.vtbl, table.as_ptr());
        let result = encoder.set_error_logging();
        let skip = encoder.disable_frame_skip();
        encoder.vtbl = original;
        assert!(skip.is_err());
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn encoder_starts_and_encodes_without_native_warnings() {
        // Capture native stderr in isolation from other parallel codec tests.
        const CHILD: &str = "XSIM_TEST_OPENH264_CHILD";
        #[expect(clippy::disallowed_methods, reason = "subprocess test boundary")]
        if std::env::var_os(CHILD).is_none() {
            if super::load_openh264_library().is_err() {
                return;
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "codec_ffi::openh264::tests::encoder_starts_and_encodes_without_native_warnings"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!stderr.contains("[OpenH264]"), "{stderr}");
            return;
        }
        let frame = super::RawFrame {
            seq: 1,
            width: 64,
            height: 64,
            bytes_per_row: 256,
            pixel_format: crate::ingest::XSIM_FRAME_BGRA,
            transport: crate::frame_store::FrameTransport::Inline,
            received_at: std::time::Instant::now(),
            pixels: vec![127; 64 * 64 * 4].into(),
        };
        let mut encoder = super::OpenH264Encoder::try_new(64, 64).unwrap();
        assert!(
            encoder
                .encode_frame(&frame, true)
                .unwrap()
                .starts_with(&[0, 0, 0, 1])
        );
    }

    #[test]
    fn only_explicit_skips_allow_empty_output() {
        for abi in [super::Abi::V7, super::Abi::V8] {
            let mut info = super::FrameInfo::zeroed(abi);
            assert!(info.annexb().is_err());
            match &mut info {
                super::FrameInfo::V7(info) => info.e_frame_type = super::VIDEO_FRAME_TYPE_SKIP,
                super::FrameInfo::V8(info) => info.e_frame_type = super::VIDEO_FRAME_TYPE_SKIP,
            }
            assert_eq!(info.annexb().unwrap(), [0_u8; 0]);
        }
    }

    // The sizes come from a C program built with the headers of 2.4.1 and 2.6.0.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn structures_have_the_layouts_of_their_library_versions() {
        use super::{SFrameBSInfo, SLayerBSInfo, SLayerBSInfoV8, SSourcePicture};
        assert_eq!(size_of::<SLayerBSInfo>(), 40);
        assert_eq!(size_of::<SLayerBSInfoV8>(), 56);
        assert_eq!(std::mem::offset_of!(SLayerBSInfoV8, psnr), 40);
        assert_eq!(size_of::<SFrameBSInfo<SLayerBSInfo>>(), 5144);
        assert_eq!(size_of::<SFrameBSInfo<SLayerBSInfoV8>>(), 7192);
        assert_eq!(std::mem::offset_of!(SSourcePicture, psnr), 72);
        assert_eq!(size_of::<SSourcePicture>(), 80);
    }

    #[test]
    fn both_layouts_return_the_bytes_of_every_layer() {
        let (mut first, mut second) = (*b"abc", *b"de");
        let (mut first_lengths, mut second_lengths) = ([1, 2], [2]);
        for abi in [super::Abi::V7, super::Abi::V8] {
            let mut info = super::FrameInfo::zeroed(abi);
            let mut fill = |index: usize, count, lengths: *mut i32, bytes: *mut u8| {
                let layer = match &mut info {
                    super::FrameInfo::V7(info) => {
                        info.i_layer_num = 2;
                        &mut info.s_layer_info[index]
                    }
                    super::FrameInfo::V8(info) => {
                        info.i_layer_num = 2;
                        &mut info.s_layer_info[index].base
                    }
                };
                (layer.i_nal_count, layer.p_nal_length_in_byte) = (count, lengths);
                layer.p_bs_buf = bytes;
            };
            fill(0, 2, first_lengths.as_mut_ptr(), first.as_mut_ptr());
            fill(1, 1, second_lengths.as_mut_ptr(), second.as_mut_ptr());
            assert_eq!(info.annexb().unwrap(), b"abcde", "{abi:?}");
        }
    }

    #[test]
    fn a_library_without_a_version_in_its_name_is_used_only_if_its_layout_is_known() {
        use super::Abi;
        assert_eq!(Abi::of_release(2, 4), Ok(Abi::V7));
        assert_eq!(Abi::of_release(2, 5), Ok(Abi::V7));
        assert_eq!(Abi::of_release(2, 6), Ok(Abi::V8));
        for (major, minor) in [(1, 6), (2, 7), (3, 0)] {
            assert!(Abi::of_release(major, minor).is_err(), "{major}.{minor}");
        }
        if let Ok((lib, abi)) = super::load_openh264_library() {
            let (major, minor) = super::library_release(&lib).unwrap();
            assert_eq!(Abi::of_release(major, minor), Ok(abi));
        }
    }

    #[test]
    fn high_detail_updates_include_the_last_frame() {
        if super::load_openh264_library().is_err() {
            return;
        }
        let mut encoder = super::OpenH264Encoder::try_new_with_fps(256, 256, 60).unwrap();
        let mut seed = 1_u32;
        let mut pixels = vec![0; 256 * 256 * 4];
        for seq in 1..=12 {
            for byte in &mut pixels {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *byte = seed.to_be_bytes()[0];
            }
            let view = super::FrameView {
                seq,
                width: 256,
                height: 256,
                bytes_per_row: 1024,
                pixel_format: crate::ingest::XSIM_FRAME_BGRA,
                transport: crate::frame_store::FrameTransport::Inline,
                received_at: std::time::Instant::now(),
                pixels: &pixels,
            };
            let packet = encoder.encode_frame_view(view, seq == 1).unwrap();
            assert!(!packet.is_empty(), "skipped update {seq}");
        }
    }

    #[test]
    fn fractional_frame_intervals_do_not_drift() {
        for fps in [24, 30, 59, 60, 120, 240] {
            let (mut ms, mut remainder) = (0, 0);
            for n in 1..=fps {
                super::advance_timestamp(&mut ms, &mut remainder, fps);
                assert_eq!(ms, i64::from(n * 1000 / fps));
            }
            assert_eq!((ms, remainder), (1000, 0));
        }
    }
}
