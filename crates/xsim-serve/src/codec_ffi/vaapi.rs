//! Runtime `dlopen` `VA-API` (`libva.so.2` + `libva-drm.so.2`) H.264 encoder bindings.

use std::ffi::{c_int, c_uint, c_void};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::ptr;

use libloading::Library;

use super::{fill_nv12, load_sym};
use crate::frame_store::{FrameView, RawFrame};

const VA_PROFILE_H264_CONSTRAINED_BASELINE: c_int = 5;
const VA_PROFILE_H264_MAIN: c_int = 6;
const VA_ENTRYPOINT_ENC_SLICE: c_int = 6;
const VA_RT_FORMAT_YUV420: c_uint = 0x0000_0001;
const VA_FOURCC_NV12: u32 = 0x3231_564e;
const VA_CONFIG_ATTRIB_RT_FORMAT: c_int = 0;
const VA_CONFIG_ATTRIB_RATE_CONTROL: c_int = 1;
const VA_RC_CBR: u32 = 0x0000_0002;
const VA_ENC_CODED_BUFFER_TYPE: c_int = 21;
const VA_ENC_SEQUENCE_PARAM_BUF_TYPE: c_int = 22;
const VA_ENC_PICTURE_PARAM_BUF_TYPE: c_int = 23;
const VA_ENC_SLICE_PARAM_BUF_TYPE: c_int = 24;
const VA_INVALID_ID: u32 = 0xffff_ffff;

type VaGetDisplayDrmFn = unsafe extern "C" fn(c_int) -> *mut c_void;
type VaInitializeFn = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
type VaTerminateFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type VaQueryEntrypointsFn =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_int, *mut c_int) -> c_int;
type VaCreateConfigFn =
    unsafe extern "C" fn(*mut c_void, c_int, c_int, *mut VaConfigAttrib, c_int, *mut u32) -> c_int;
type VaDestroyConfigFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type VaCreateSurfacesFn = unsafe extern "C" fn(
    *mut c_void,
    c_uint,
    c_uint,
    c_uint,
    *mut u32,
    c_uint,
    *mut c_void,
    c_uint,
) -> c_int;
type VaDestroySurfacesFn = unsafe extern "C" fn(*mut c_void, *mut u32, c_int) -> c_int;
type VaCreateContextFn =
    unsafe extern "C" fn(*mut c_void, u32, c_int, c_int, c_int, *mut u32, c_int, *mut u32) -> c_int;
type VaDestroyContextFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type VaCreateBufferFn =
    unsafe extern "C" fn(*mut c_void, u32, c_int, c_uint, c_uint, *mut c_void, *mut u32) -> c_int;
type VaDestroyBufferFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type VaMapBufferFn = unsafe extern "C" fn(*mut c_void, u32, *mut *mut c_void) -> c_int;
type VaUnmapBufferFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type VaBeginPictureFn = unsafe extern "C" fn(*mut c_void, u32, u32) -> c_int;
type VaRenderPictureFn = unsafe extern "C" fn(*mut c_void, u32, *mut u32, c_int) -> c_int;
type VaEndPictureFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type VaSyncSurfaceFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type VaCreateImageFn =
    unsafe extern "C" fn(*mut c_void, *mut VaImageFormat, c_int, c_int, *mut VaImage) -> c_int;
type VaDestroyImageFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type VaPutImageFn = unsafe extern "C" fn(
    *mut c_void,
    u32,
    u32,
    c_int,
    c_int,
    c_uint,
    c_uint,
    c_int,
    c_int,
    c_uint,
    c_uint,
) -> c_int;

#[repr(C)]
#[derive(Clone, Copy)]
struct VaConfigAttrib {
    attrib_type: c_int,
    value: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VaImageFormat {
    fourcc: u32,
    byte_order: u32,
    bits_per_pixel: u32,
    depth: u32,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
    alpha_mask: u32,
    va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VaImage {
    image_id: u32,
    format: VaImageFormat,
    buf: u32,
    width: u16,
    height: u16,
    data_size: u32,
    num_planes: u32,
    pitches: [u32; 3],
    offsets: [u32; 3],
    num_palette_entries: c_int,
    entry_bytes: c_int,
    component_order: [i8; 4],
    va_reserved: [u32; 4],
}

#[repr(C)]
struct VaCodedBufferSegment {
    size: u32,
    bit_offset: u32,
    status: u32,
    reserved: u32,
    buf: *mut c_void,
    next: *mut VaCodedBufferSegment,
    va_reserved: [u32; 4],
}

struct ParamBuffer<'a> {
    display: *mut c_void,
    id: u32,
    destroy: &'a VaDestroyBufferFn,
}

impl Drop for ParamBuffer<'_> {
    fn drop(&mut self) {
        // SAFETY: Only successful allocations create guards. The borrowed
        // destroy function ties each unique ID to the live encoder session.
        let _rc = unsafe { (self.destroy)(self.display, self.id) };
    }
}

fn parameter_buffers<'a>(
    mut allocate: impl FnMut(c_int, &mut [u8]) -> Result<ParamBuffer<'a>, String>,
    sequence: &mut [u8],
    picture: &mut [u8],
    slice: &mut [u8],
) -> Result<[ParamBuffer<'a>; 3], String> {
    Ok([
        allocate(VA_ENC_SEQUENCE_PARAM_BUF_TYPE, sequence)?,
        allocate(VA_ENC_PICTURE_PARAM_BUF_TYPE, picture)?,
        allocate(VA_ENC_SLICE_PARAM_BUF_TYPE, slice)?,
    ])
}

struct VaSyms {
    terminate: VaTerminateFn,
    query_entrypoints: VaQueryEntrypointsFn,
    create_config: VaCreateConfigFn,
    destroy_config: VaDestroyConfigFn,
    create_surfaces: VaCreateSurfacesFn,
    destroy_surfaces: VaDestroySurfacesFn,
    create_context: VaCreateContextFn,
    destroy_context: VaDestroyContextFn,
    create_buffer: VaCreateBufferFn,
    destroy_buffer: VaDestroyBufferFn,
    map_buffer: VaMapBufferFn,
    unmap_buffer: VaUnmapBufferFn,
    begin_picture: VaBeginPictureFn,
    render_picture: VaRenderPictureFn,
    end_picture: VaEndPictureFn,
    sync_surface: VaSyncSurfaceFn,
    create_image: VaCreateImageFn,
    destroy_image: VaDestroyImageFn,
    put_image: VaPutImageFn,
}

/// Live `VA-API` H.264 encoder loaded dynamically from `libva.so.2` and `libva-drm.so.2`.
pub struct VaapiH264Encoder {
    _libva: Library,
    _libva_drm: Library,
    _drm_file: File,
    display: *mut c_void,
    syms: VaSyms,
    config_id: u32,
    context_id: u32,
    surface_ids: [u32; 2],
    coded_buf_id: u32,
    enc_w: u32,
    enc_h: u32,
    frame_num: u32,
    y_plane: Vec<u8>,
    uv_plane: Vec<u8>,
}

impl std::fmt::Debug for VaapiH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaapiH264Encoder")
            .field("enc_w", &self.enc_w)
            .field("enc_h", &self.enc_h)
            .field("frame_num", &self.frame_num)
            .finish_non_exhaustive()
    }
}

// SAFETY: `VaapiH264Encoder` exclusively owns its `VADisplay` and VA object IDs behind `&mut self`.
unsafe impl Send for VaapiH264Encoder {}

/// Probe DRM render nodes (`renderD128`..`renderD135`) and report `VA-API` H.264 availability.
///
/// # Errors
/// Returns a diagnostic error string when `libva` or H.264 hardware encoding is unavailable.
pub fn probe_vaapi_status() -> Result<String, String> {
    let libva = load_libva()?;
    let libva_drm = load_libva_drm()?;
    let syms = load_va_syms(&libva)?;
    let (_file, display, version_str) = open_first_va_display(&libva, &libva_drm)?;
    let res = find_h264_enc_profile(&syms, display)
        .map(|p| format!("vaapi {version_str} H264 encode profile={p}"));
    // SAFETY: Terminate temporary probe `VADisplay` cleanly.
    unsafe {
        let _rc = (syms.terminate)(display);
    }
    res
}

impl VaapiH264Encoder {
    /// Attempt to open a `VA-API` H.264 encoder on the first capable DRM render node.
    ///
    /// # Errors
    /// Returns an error if `libva`, DRM render nodes, or `VAEntrypointEncSlice` are unavailable.
    pub fn try_new(width: u32, height: u32) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("VA-API dimensions must be non-zero".to_owned());
        }
        let libva = load_libva()?;
        let libva_drm = load_libva_drm()?;
        let syms = load_va_syms(&libva)?;
        let (drm_file, display, _) = open_first_va_display(&libva, &libva_drm)?;
        let mut inst = Self {
            _libva: libva,
            _libva_drm: libva_drm,
            _drm_file: drm_file,
            display,
            syms,
            config_id: VA_INVALID_ID,
            context_id: VA_INVALID_ID,
            surface_ids: [VA_INVALID_ID; 2],
            coded_buf_id: VA_INVALID_ID,
            enc_w: align16(width),
            enc_h: align16(height),
            frame_num: 0,
            y_plane: Vec::new(),
            uv_plane: Vec::new(),
        };
        inst.init_pipeline()?;
        Ok(inst)
    }

    fn init_pipeline(&mut self) -> Result<(), String> {
        self.init_config_and_surfaces()?;
        self.init_context_and_coded_buf()
    }

    fn init_config_and_surfaces(&mut self) -> Result<(), String> {
        let profile = find_h264_enc_profile(&self.syms, self.display)?;
        let mut attribs = [
            VaConfigAttrib {
                attrib_type: VA_CONFIG_ATTRIB_RT_FORMAT,
                value: VA_RT_FORMAT_YUV420,
            },
            VaConfigAttrib {
                attrib_type: VA_CONFIG_ATTRIB_RATE_CONTROL,
                value: VA_RC_CBR,
            },
        ];
        // SAFETY: `attribs` contains 2 initialized `VAConfigAttrib` entries.
        let rc_cfg = unsafe {
            (self.syms.create_config)(
                self.display,
                profile,
                VA_ENTRYPOINT_ENC_SLICE,
                attribs.as_mut_ptr(),
                2,
                &raw mut self.config_id,
            )
        };
        if rc_cfg != 0 {
            return Err(format!("vaCreateConfig failed ({rc_cfg})"));
        }
        // SAFETY: Allocates 2 NV12-compatible YUV420 surfaces on `self.display`.
        let rc_surf = unsafe {
            (self.syms.create_surfaces)(
                self.display,
                VA_RT_FORMAT_YUV420,
                self.enc_w,
                self.enc_h,
                self.surface_ids.as_mut_ptr(),
                2,
                ptr::null_mut(),
                0,
            )
        };
        if rc_surf != 0 {
            return Err(format!("vaCreateSurfaces failed ({rc_surf})"));
        }
        Ok(())
    }

    fn init_context_and_coded_buf(&mut self) -> Result<(), String> {
        let (w_i, h_i) = (
            c_int::try_from(self.enc_w).unwrap_or(16),
            c_int::try_from(self.enc_h).unwrap_or(16),
        );
        // SAFETY: Create context referencing the 2 newly allocated render target surfaces.
        let rc_ctx = unsafe {
            (self.syms.create_context)(
                self.display,
                self.config_id,
                w_i,
                h_i,
                1,
                self.surface_ids.as_mut_ptr(),
                2,
                &raw mut self.context_id,
            )
        };
        if rc_ctx != 0 {
            return Err(format!("vaCreateContext failed ({rc_ctx})"));
        }
        let coded_bytes = self.enc_w.saturating_mul(self.enc_h).max(256 * 1024);
        // SAFETY: Allocate coded bitstream buffer on `self.context_id`.
        let rc_buf = unsafe {
            (self.syms.create_buffer)(
                self.display,
                self.context_id,
                VA_ENC_CODED_BUFFER_TYPE,
                coded_bytes,
                1,
                ptr::null_mut(),
                &raw mut self.coded_buf_id,
            )
        };
        if rc_buf != 0 {
            return Err(format!("vaCreateBuffer(coded) failed ({rc_buf})"));
        }
        Ok(())
    }

    /// Upload one `RawFrame` as `NV12` and submit `VA-API` H.264 encode commands.
    ///
    /// # Errors
    /// Returns an error when pixel conversion or `VA-API` render calls fail.
    pub fn encode_frame(&mut self, frame: &RawFrame, force_idr: bool) -> Result<Vec<u8>, String> {
        self.encode_frame_view(frame.as_view(), force_idr)
    }

    /// Borrowed-view variant of [`Self::encode_frame`].
    ///
    /// # Errors
    /// Returns an error when pixel conversion or `VA-API` render calls fail.
    pub fn encode_frame_view(
        &mut self,
        frame: FrameView<'_>,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        fill_nv12(
            frame,
            self.enc_w,
            self.enc_h,
            &mut self.y_plane,
            &mut self.uv_plane,
        )?;
        let idx = usize::try_from(self.frame_num % 2).unwrap_or(0);
        let cur_surf = *self.surface_ids.get(idx).unwrap_or(&VA_INVALID_ID);
        let ref_surf = *self.surface_ids.get(1 - idx).unwrap_or(&VA_INVALID_ID);
        self.upload_nv12_surface(cur_surf, &self.y_plane, &self.uv_plane)?;

        let is_idr = force_idr || self.frame_num == 0;
        let mut seq_buf = build_h264_seq_param(self.enc_w, self.enc_h);
        let mut pic_buf = build_h264_pic_param(
            cur_surf,
            ref_surf,
            self.coded_buf_id,
            is_idr,
            self.frame_num,
        );
        let mut slice_buf = build_h264_slice_param(self.enc_w, self.enc_h, ref_surf, is_idr);
        let params = parameter_buffers(
            |kind, bytes| self.make_param_buf(kind, bytes),
            &mut seq_buf,
            &mut pic_buf,
            &mut slice_buf,
        )?;
        let mut ids = params.each_ref().map(|buf| buf.id);
        self.submit_picture(cur_surf, &mut ids)?;
        drop(params);
        self.frame_num = self.frame_num.wrapping_add(1);
        self.read_coded_segments()
    }

    fn upload_nv12_surface(
        &self,
        surface: u32,
        y_plane: &[u8],
        uv_plane: &[u8],
    ) -> Result<(), String> {
        let mut fmt = VaImageFormat {
            fourcc: VA_FOURCC_NV12,
            byte_order: 1,
            bits_per_pixel: 12,
            depth: 0,
            red_mask: 0,
            green_mask: 0,
            blue_mask: 0,
            alpha_mask: 0,
            va_reserved: [0; 4],
        };
        let mut image = zeroed_va_image(fmt);
        let (w_i, h_i) = (
            c_int::try_from(self.enc_w).unwrap_or(16),
            c_int::try_from(self.enc_h).unwrap_or(16),
        );
        // SAFETY: Creates staging NV12 `VAImage` sized `enc_w x enc_h`.
        let rc_img = unsafe {
            (self.syms.create_image)(self.display, &raw mut fmt, w_i, h_i, &raw mut image)
        };
        if rc_img != 0 {
            return Err(format!("vaCreateImage(NV12) failed ({rc_img})"));
        }
        let copy_res = self.copy_nv12_into_image(&image, y_plane, uv_plane);
        let put_res = if copy_res.is_ok() {
            // SAFETY: Transfers uploaded NV12 image pixels onto GPU surface.
            let rc_put = unsafe {
                (self.syms.put_image)(
                    self.display,
                    surface,
                    image.image_id,
                    0,
                    0,
                    self.enc_w,
                    self.enc_h,
                    0,
                    0,
                    self.enc_w,
                    self.enc_h,
                )
            };
            if rc_put != 0 {
                Err(format!("vaPutImage failed ({rc_put})"))
            } else {
                Ok(())
            }
        } else {
            copy_res
        };
        // SAFETY: Destroy staging `VAImage` after `vaPutImage`.
        unsafe {
            let _rc = (self.syms.destroy_image)(self.display, image.image_id);
        }
        put_res
    }

    fn copy_nv12_into_image(
        &self,
        image: &VaImage,
        y_plane: &[u8],
        uv_plane: &[u8],
    ) -> Result<(), String> {
        let mut mapped: *mut c_void = ptr::null_mut();
        // SAFETY: Map `image.buf` into host virtual memory.
        let rc_map = unsafe { (self.syms.map_buffer)(self.display, image.buf, &raw mut mapped) };
        if rc_map != 0 || mapped.is_null() {
            return Err(format!("vaMapBuffer(NV12 image) failed ({rc_map})"));
        }
        let copy_res = write_nv12_planes_to_ptr(
            mapped.cast::<u8>(),
            image,
            y_plane,
            uv_plane,
            self.enc_w,
            self.enc_h,
        );
        // SAFETY: Always unmap buffer after copying planes.
        let rc_unmap = unsafe { (self.syms.unmap_buffer)(self.display, image.buf) };
        copy_res?;
        if rc_unmap != 0 {
            return Err(format!("vaUnmapBuffer(NV12 image) failed ({rc_unmap})"));
        }
        Ok(())
    }

    fn make_param_buf(&self, buf_type: c_int, data: &mut [u8]) -> Result<ParamBuffer<'_>, String> {
        let mut buf_id = VA_INVALID_ID;
        let len = u32::try_from(data.len()).map_err(|_| "va buffer size overflow".to_owned())?;
        // SAFETY: `data` supplies `len` bytes for parameter buffer `buf_type`.
        let rc = unsafe {
            (self.syms.create_buffer)(
                self.display,
                self.context_id,
                buf_type,
                len,
                1,
                data.as_mut_ptr().cast::<c_void>(),
                &raw mut buf_id,
            )
        };
        if rc != 0 || buf_id == VA_INVALID_ID {
            return Err(format!("vaCreateBuffer(type={buf_type}) failed ({rc})"));
        }
        Ok(ParamBuffer {
            display: self.display,
            id: buf_id,
            destroy: &self.syms.destroy_buffer,
        })
    }

    fn submit_picture(&self, surface: u32, param_ids: &mut [u32; 3]) -> Result<(), String> {
        // SAFETY: Begin VA picture on active context and target surface.
        let rc_b = unsafe { (self.syms.begin_picture)(self.display, self.context_id, surface) };
        if rc_b != 0 {
            return Err(format!("vaBeginPicture failed ({rc_b})"));
        }
        // SAFETY: Submit 3 initialized parameter buffer IDs.
        let rc_r = unsafe {
            (self.syms.render_picture)(self.display, self.context_id, param_ids.as_mut_ptr(), 3)
        };
        // SAFETY: End VA picture bracket even if `vaRenderPicture` errored.
        let rc_e = unsafe { (self.syms.end_picture)(self.display, self.context_id) };
        if rc_r != 0 {
            return Err(format!("vaRenderPicture failed ({rc_r})"));
        }
        if rc_e != 0 {
            return Err(format!("vaEndPicture failed ({rc_e})"));
        }
        // SAFETY: Wait for hardware encode completion into `self.coded_buf_id`.
        let rc_s = unsafe { (self.syms.sync_surface)(self.display, surface) };
        if rc_s != 0 {
            return Err(format!("vaSyncSurface failed ({rc_s})"));
        }
        Ok(())
    }

    fn read_coded_segments(&self) -> Result<Vec<u8>, String> {
        let mut seg_ptr: *mut c_void = ptr::null_mut();
        // SAFETY: Map completed coded output buffer after `vaSyncSurface`.
        let rc_m =
            unsafe { (self.syms.map_buffer)(self.display, self.coded_buf_id, &raw mut seg_ptr) };
        if rc_m != 0 || seg_ptr.is_null() {
            return Err(format!("vaMapBuffer(coded) failed ({rc_m})"));
        }
        let mut out = Vec::new();
        let mut cur = seg_ptr.cast::<VaCodedBufferSegment>();
        while !cur.is_null() {
            // SAFETY: Traverse linked list of valid `VACodedBufferSegment` nodes while buffer mapped.
            let seg = unsafe { &*cur };
            if seg.size > 0 && !seg.buf.is_null() {
                let len = usize::try_from(seg.size).unwrap_or(0);
                // SAFETY: `seg.buf` holds `len` bytes of encoded H.264 Annex B bitstream.
                let chunk = unsafe { std::slice::from_raw_parts(seg.buf.cast::<u8>(), len) };
                out.extend_from_slice(chunk);
            }
            cur = seg.next;
        }
        // SAFETY: Unmap coded output buffer before returning copy.
        let _rc_u = unsafe { (self.syms.unmap_buffer)(self.display, self.coded_buf_id) };
        if out.is_empty() {
            return Err("VA-API coded buffer was empty".to_owned());
        }
        Ok(out)
    }
}

impl Drop for VaapiH264Encoder {
    fn drop(&mut self) {
        if self.coded_buf_id != VA_INVALID_ID {
            // SAFETY: Destroy coded buffer prior to context teardown.
            unsafe {
                let _rc = (self.syms.destroy_buffer)(self.display, self.coded_buf_id);
            }
        }
        if self.context_id != VA_INVALID_ID {
            // SAFETY: Destroy VA context prior to surface and config teardown.
            unsafe {
                let _rc = (self.syms.destroy_context)(self.display, self.context_id);
            }
        }
        if self.surface_ids.first() != Some(&VA_INVALID_ID) {
            // SAFETY: Destroy allocated NV12 surfaces.
            unsafe {
                let _rc =
                    (self.syms.destroy_surfaces)(self.display, self.surface_ids.as_mut_ptr(), 2);
            }
        }
        if self.config_id != VA_INVALID_ID {
            // SAFETY: Destroy VA config prior to terminating display.
            unsafe {
                let _rc = (self.syms.destroy_config)(self.display, self.config_id);
            }
        }
        // SAFETY: Terminate opened `VADisplay` before closing `_drm_file` and unloading libs.
        unsafe {
            let _rc = (self.syms.terminate)(self.display);
        }
    }
}

fn open_first_va_display(
    libva: &Library,
    libva_drm: &Library,
) -> Result<(File, *mut c_void, String), String> {
    // SAFETY: vaGetDisplayDRM matches the declared ABI and its library outlives use.
    let get_dpy: VaGetDisplayDrmFn = unsafe { load_sym(libva_drm, b"vaGetDisplayDRM\0") }?;
    // SAFETY: vaInitialize matches the declared ABI and its library outlives use.
    let init_fn: VaInitializeFn = unsafe { load_sym(libva, b"vaInitialize\0") }?;
    // SAFETY: vaTerminate matches the declared ABI and its library outlives use.
    let term_fn: VaTerminateFn = unsafe { load_sym(libva, b"vaTerminate\0") }?;
    let mut last_err = String::from("no /dev/dri/renderD* node accessible");
    for minor in 128..136 {
        let node = format!("/dev/dri/renderD{minor}");
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&node) else {
            continue;
        };
        // SAFETY: `file.as_raw_fd()` is an open DRM render node FD for `vaGetDisplayDRM`.
        let dpy = unsafe { get_dpy(file.as_raw_fd()) };
        if dpy.is_null() {
            last_err = format!("vaGetDisplayDRM({node}) returned null");
            continue;
        }
        let (mut maj, mut min): (c_int, c_int) = (0, 0);
        // SAFETY: `dpy` is valid and `maj`/`min` receive libva API version.
        let rc = unsafe { init_fn(dpy, &raw mut maj, &raw mut min) };
        if rc == 0 {
            return Ok((file, dpy, format!("{maj}.{min} ({node})")));
        }
        // SAFETY: Clean up `VADisplay` whose driver initialization failed.
        unsafe {
            let _rc = term_fn(dpy);
        }
        last_err = format!("vaInitialize({node}) failed ({rc})");
    }
    Err(last_err)
}

fn find_h264_enc_profile(syms: &VaSyms, display: *mut c_void) -> Result<c_int, String> {
    let mut entrypoints: [c_int; 16] = [0; 16];
    let mut count: c_int = 0;
    for profile in [VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_MAIN] {
        // SAFETY: Query up to 16 entrypoints for H.264 profile.
        let rc = unsafe {
            (syms.query_entrypoints)(display, profile, entrypoints.as_mut_ptr(), &raw mut count)
        };
        if rc == 0
            && entrypoints
                .iter()
                .take(usize::try_from(count.max(0)).unwrap_or(0).min(16))
                .any(|&ep| ep == VA_ENTRYPOINT_ENC_SLICE)
        {
            return Ok(profile);
        }
    }
    Err("VA-API driver exposes no H.264 VAEntrypointEncSlice".to_owned())
}

fn write_nv12_planes_to_ptr(
    dst_base: *mut u8,
    image: &VaImage,
    y_plane: &[u8],
    uv_plane: &[u8],
    w: u32,
    h: u32,
) -> Result<(), String> {
    let total = usize::try_from(image.data_size).map_err(|_| "VAImage size overflow".to_owned())?;
    // SAFETY: `dst_base` points to mapped `VAImage` buffer of length `image.data_size`.
    let dst = unsafe { std::slice::from_raw_parts_mut(dst_base, total) };
    let w_usize = usize::try_from(w).unwrap_or(0);
    let h_usize = usize::try_from(h).unwrap_or(0);
    let y_off = usize::try_from(image.offsets[0]).unwrap_or(0);
    let y_pitch = usize::try_from(image.pitches[0]).unwrap_or(w_usize);
    let uv_off = usize::try_from(image.offsets[1]).unwrap_or(0);
    let uv_pitch = usize::try_from(image.pitches[1]).unwrap_or(w_usize);
    for row in 0..h_usize {
        let s = row.saturating_mul(w_usize);
        let d = y_off.saturating_add(row.saturating_mul(y_pitch));
        if let (Some(src_row), Some(dst_row)) = (
            y_plane.get(s..s.saturating_add(w_usize)),
            dst.get_mut(d..d.saturating_add(w_usize)),
        ) {
            dst_row.copy_from_slice(src_row);
        }
    }
    for row in 0..(h_usize / 2) {
        let s = row.saturating_mul(w_usize);
        let d = uv_off.saturating_add(row.saturating_mul(uv_pitch));
        if let (Some(src_row), Some(dst_row)) = (
            uv_plane.get(s..s.saturating_add(w_usize)),
            dst.get_mut(d..d.saturating_add(w_usize)),
        ) {
            dst_row.copy_from_slice(src_row);
        }
    }
    Ok(())
}

fn build_h264_seq_param(enc_w: u32, enc_h: u32) -> [u8; 256] {
    let mut buf = [0_u8; 256];
    let mb_w = u16::try_from(enc_w / 16).unwrap_or(1);
    let mb_h = u16::try_from(enc_h / 16).unwrap_or(1);
    put_u8(&mut buf, 1, 31); // level_idc = 3.1
    put_u32(&mut buf, 4, 30); // intra_period
    put_u32(&mut buf, 8, 30); // intra_idr_period
    put_u32(&mut buf, 12, 1); // ip_period
    put_u32(&mut buf, 16, 2_000_000); // bits_per_second
    put_u32(&mut buf, 20, 1); // max_num_ref_frames
    put_u16(&mut buf, 24, mb_w);
    put_u16(&mut buf, 26, mb_h);
    put_u32(&mut buf, 28, 1); // frame_mbs_only_flag = 1
    buf
}

fn build_h264_pic_param(
    cur_surf: u32,
    ref_surf: u32,
    coded_buf: u32,
    is_idr: bool,
    frame_num: u32,
) -> [u8; 512] {
    let mut buf = [0_u8; 512];
    put_u32(&mut buf, 0, cur_surf);
    put_u32(&mut buf, 4, 0); // picture_id
    put_u32(&mut buf, 8, (frame_num & 0xffff) * 2);
    put_u32(&mut buf, 16, ref_surf);
    put_u32(&mut buf, 20, 0x0000_0001); // top_field_order_cnt
    put_u32(&mut buf, 280, coded_buf);
    put_u32(
        &mut buf,
        288,
        u32::from(u16::try_from(frame_num & 0xffff).unwrap_or(0)),
    );
    put_u8(&mut buf, 294, 24); // pic_init_qp
    put_u32(&mut buf, 304, if is_idr { 0x03 } else { 0x02 }); // idr_pic_flag + reference_pic_flag
    buf
}

fn build_h264_slice_param(enc_w: u32, enc_h: u32, ref_surf: u32, is_idr: bool) -> [u8; 256] {
    let mut buf = [0_u8; 256];
    let total_mbs = (enc_w / 16).saturating_mul(enc_h / 16);
    put_u32(&mut buf, 0, 0); // macroblock_address
    put_u32(&mut buf, 4, total_mbs);
    put_u8(&mut buf, 12, if is_idr { 2 } else { 0 }); // slice_type: 2=I, 0=P
    put_u32(&mut buf, 24, ref_surf);
    buf
}

fn put_u8(buf: &mut [u8], off: usize, val: u8) {
    if let Some(slot) = buf.get_mut(off) {
        *slot = val;
    }
}

fn put_u16(buf: &mut [u8], off: usize, val: u16) {
    if let Some(slot) = buf.get_mut(off..off.saturating_add(2)) {
        slot.copy_from_slice(&val.to_le_bytes());
    }
}

fn put_u32(buf: &mut [u8], off: usize, val: u32) {
    if let Some(slot) = buf.get_mut(off..off.saturating_add(4)) {
        slot.copy_from_slice(&val.to_le_bytes());
    }
}

fn align16(v: u32) -> u32 {
    v.div_ceil(16).saturating_mul(16).max(16)
}

const fn zeroed_va_image(format: VaImageFormat) -> VaImage {
    VaImage {
        image_id: 0,
        format,
        buf: 0,
        width: 0,
        height: 0,
        data_size: 0,
        num_planes: 0,
        pitches: [0; 3],
        offsets: [0; 3],
        num_palette_entries: 0,
        entry_bytes: 0,
        component_order: [0; 4],
        va_reserved: [0; 4],
    }
}

fn load_libva() -> Result<Library, String> {
    for candidate in ["libva.so.2", "libva.so"] {
        // SAFETY: Standard system `libva` `dlopen` lookup by SONAME.
        if let Ok(lib) = unsafe { Library::new(candidate) } {
            return Ok(lib);
        }
    }
    Err("libva.so.2 not found".to_owned())
}

fn load_libva_drm() -> Result<Library, String> {
    for candidate in ["libva-drm.so.2", "libva-drm.so"] {
        // SAFETY: Standard system `libva-drm` `dlopen` lookup by SONAME.
        if let Ok(lib) = unsafe { Library::new(candidate) } {
            return Ok(lib);
        }
    }
    Err("libva-drm.so.2 not found".to_owned())
}

fn load_va_syms(lib: &Library) -> Result<VaSyms, String> {
    Ok(VaSyms {
        // SAFETY: vaTerminate matches the declared ABI and its library outlives use.
        terminate: unsafe { load_sym(lib, b"vaTerminate\0") }?,
        // SAFETY: vaQueryConfigEntrypoints matches the declared ABI and its library outlives use.
        query_entrypoints: unsafe { load_sym(lib, b"vaQueryConfigEntrypoints\0") }?,
        // SAFETY: vaCreateConfig matches the declared ABI and its library outlives use.
        create_config: unsafe { load_sym(lib, b"vaCreateConfig\0") }?,
        // SAFETY: vaDestroyConfig matches the declared ABI and its library outlives use.
        destroy_config: unsafe { load_sym(lib, b"vaDestroyConfig\0") }?,
        // SAFETY: vaCreateSurfaces matches the declared ABI and its library outlives use.
        create_surfaces: unsafe { load_sym(lib, b"vaCreateSurfaces\0") }?,
        // SAFETY: vaDestroySurfaces matches the declared ABI and its library outlives use.
        destroy_surfaces: unsafe { load_sym(lib, b"vaDestroySurfaces\0") }?,
        // SAFETY: vaCreateContext matches the declared ABI and its library outlives use.
        create_context: unsafe { load_sym(lib, b"vaCreateContext\0") }?,
        // SAFETY: vaDestroyContext matches the declared ABI and its library outlives use.
        destroy_context: unsafe { load_sym(lib, b"vaDestroyContext\0") }?,
        // SAFETY: vaCreateBuffer matches the declared ABI and its library outlives use.
        create_buffer: unsafe { load_sym(lib, b"vaCreateBuffer\0") }?,
        // SAFETY: vaDestroyBuffer matches the declared ABI and its library outlives use.
        destroy_buffer: unsafe { load_sym(lib, b"vaDestroyBuffer\0") }?,
        // SAFETY: vaMapBuffer matches the declared ABI and its library outlives use.
        map_buffer: unsafe { load_sym(lib, b"vaMapBuffer\0") }?,
        // SAFETY: vaUnmapBuffer matches the declared ABI and its library outlives use.
        unmap_buffer: unsafe { load_sym(lib, b"vaUnmapBuffer\0") }?,
        // SAFETY: vaBeginPicture matches the declared ABI and its library outlives use.
        begin_picture: unsafe { load_sym(lib, b"vaBeginPicture\0") }?,
        // SAFETY: vaRenderPicture matches the declared ABI and its library outlives use.
        render_picture: unsafe { load_sym(lib, b"vaRenderPicture\0") }?,
        // SAFETY: vaEndPicture matches the declared ABI and its library outlives use.
        end_picture: unsafe { load_sym(lib, b"vaEndPicture\0") }?,
        // SAFETY: vaSyncSurface matches the declared ABI and its library outlives use.
        sync_surface: unsafe { load_sym(lib, b"vaSyncSurface\0") }?,
        // SAFETY: vaCreateImage matches the declared ABI and its library outlives use.
        create_image: unsafe { load_sym(lib, b"vaCreateImage\0") }?,
        // SAFETY: vaDestroyImage matches the declared ABI and its library outlives use.
        destroy_image: unsafe { load_sym(lib, b"vaDestroyImage\0") }?,
        // SAFETY: vaPutImage matches the declared ABI and its library outlives use.
        put_image: unsafe { load_sym(lib, b"vaPutImage\0") }?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn failed_parameter_allocation_releases_each_prior_id_once() {
        static RELEASED: AtomicU32 = AtomicU32::new(0);
        extern "C" fn destroy(_: *mut c_void, id: u32) -> c_int {
            RELEASED.fetch_add(1 << (id * 4), Ordering::Relaxed);
            0
        }
        let destroy_fn: VaDestroyBufferFn = destroy;
        for (fail_at, expected) in [(1, 0), (2, 0x10), (3, 0x110), (4, 0x1110)] {
            let mut id = 0;
            let result = parameter_buffers(
                |_, _| {
                    id += 1;
                    if id == fail_at {
                        return Err("allocation failed".into());
                    }
                    Ok(ParamBuffer {
                        display: ptr::null_mut(),
                        id,
                        destroy: &destroy_fn,
                    })
                },
                &mut [],
                &mut [],
                &mut [],
            );
            assert_eq!(result.is_ok(), fail_at == 4);
            drop(result);
            assert_eq!(RELEASED.swap(0, Ordering::Relaxed), expected);
        }
    }
}
