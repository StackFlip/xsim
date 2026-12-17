//! Runtime `dlopen` `libjpeg-turbo` (`libjpeg.so.8`) encoder bindings.

use super::{load_sym, validate_raw_frame};
use crate::frame_store::FrameView;
use crate::ingest::{XSIM_FRAME_BGRA, XSIM_FRAME_RGBA};
use std::ffi::{c_int, c_ulong, c_void};
use std::ptr;
use std::sync::OnceLock;

use libloading::Library;

const MAX_DIMENSION: u32 = 65_500;
const JPEG_LIB_VERSION_80: c_int = 80;
const JCS_EXT_RGBA: u32 = 12;
const JCS_EXT_BGRA: u32 = 13;
const CINFO_SIZE_80: usize = 584;
const JERR_SIZE_80: usize = 168;

type StdErrorFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type CreateCompressFn = unsafe extern "C" fn(*mut c_void, c_int, usize);
type MemDestFn = unsafe extern "C" fn(*mut c_void, *mut *mut u8, *mut c_ulong);
type SetDefaultsFn = unsafe extern "C" fn(*mut c_void);
type SetQualityFn = unsafe extern "C" fn(*mut c_void, c_int, c_int);
type StartCompressFn = unsafe extern "C" fn(*mut c_void, c_int);
type WriteScanlinesFn = unsafe extern "C" fn(*mut c_void, *const *const u8, u32) -> u32;
type FinishCompressFn = unsafe extern "C" fn(*mut c_void);
type DestroyCompressFn = unsafe extern "C" fn(*mut c_void);

struct JpegSyms {
    std_error: StdErrorFn,
    create_compress: CreateCompressFn,
    mem_dest: MemDestFn,
    set_defaults: SetDefaultsFn,
    set_quality: SetQualityFn,
    start_compress: StartCompressFn,
    write_scanlines: WriteScanlinesFn,
    finish_compress: FinishCompressFn,
    destroy_compress: DestroyCompressFn,
    _lib: Library,
}

/// Compress tight 4-bpp `BGRA`/`RGBA` pixels using `libjpeg.so.8` (`JCS_EXT_BGRA`/`RGBA`).
///
/// # Errors
/// Returns an error if `libjpeg.so.8` cannot be loaded or produces an empty JPEG.
pub fn encode_with_libjpeg8(
    tight_pixels: &[u8],
    width: u32,
    height: u32,
    is_rgba: bool,
    quality: i32,
) -> Result<Vec<u8>, String> {
    encode_strided(
        FrameView {
            seq: 0,
            width,
            height,
            bytes_per_row: width.checked_mul(4).ok_or("jpeg stride overflow")?,
            pixel_format: if is_rgba {
                XSIM_FRAME_RGBA
            } else {
                XSIM_FRAME_BGRA
            },
            transport: crate::frame_store::FrameTransport::Inline,
            received_at: std::time::Instant::now(),
            pixels: tight_pixels,
        },
        quality,
    )
}

pub(crate) fn encode_strided(frame: FrameView<'_>, quality: i32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    encode_strided_into(frame, quality, &mut out)?;
    Ok(out)
}

pub(crate) fn encode_strided_into(
    frame: FrameView<'_>,
    quality: i32,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    static JPEG: OnceLock<Result<JpegSyms, String>> = OnceLock::new();
    validate_raw_frame(frame)?;
    // Reject dimensions beyond JPEG_MAX_DIMENSION before libjpeg's fatal error handler.
    if frame.width > MAX_DIMENSION || frame.height > MAX_DIMENSION {
        return Err("jpeg dimensions too large".to_owned());
    }
    let syms = JPEG
        .get_or_init(load_jpeg_syms)
        .as_ref()
        .map_err(Clone::clone)?;
    // Fixed-size stack storage keeps each concurrent compressor independent.
    let mut cinfo_words = [0_u64; CINFO_SIZE_80.div_ceil(8)];
    let mut jerr_words = [0_u64; JERR_SIZE_80.div_ceil(8)];
    let cinfo_ptr = cinfo_words.as_mut_ptr().cast::<c_void>();
    let jerr_ptr = jerr_words.as_mut_ptr().cast::<c_void>();

    // SAFETY: `jerr_words` provides `168` aligned zeroed bytes matching `jpeg_error_mgr`.
    let err_ret = unsafe { (syms.std_error)(jerr_ptr) };
    // SAFETY: First pointer-sized field of `jpeg_compress_struct` is `err` (`*mut jpeg_error_mgr`).
    unsafe { ptr::write(cinfo_ptr.cast::<*mut c_void>(), err_ret) };
    // SAFETY: `cinfo_words` is `584` bytes (`CINFO_SIZE_80`), matching `JPEG_LIB_VERSION == 80`.
    unsafe { (syms.create_compress)(cinfo_ptr, JPEG_LIB_VERSION_80, CINFO_SIZE_80) };

    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_size: c_ulong = 0;
    // SAFETY: Output locations live through compression and destruction.
    unsafe { (syms.mem_dest)(cinfo_ptr, &raw mut out_ptr, &raw mut out_size) };
    // SAFETY: Compressor and destination are initialized for the validated frame.
    let result = unsafe { run_jpeg_compress(syms, cinfo_ptr, frame, quality) };
    // SAFETY: Compressor is initialized and both control buffers are still alive.
    unsafe { (syms.destroy_compress)(cinfo_ptr) };
    // Only finish_compress publishes the final allocation. On early failure
    // out_ptr may still point to storage freed when the destination grew.
    result?;
    if out_ptr.is_null() {
        return Err("libjpeg produced no buffer".to_owned());
    }
    // SAFETY: The finished compressor transferred the live buffer to us.
    let copy_res = unsafe { copy_jpeg_buf_into(out_ptr, out_size, out) };
    // SAFETY: Release the final malloc allocation once, even if copying failed.
    unsafe { libc::free(out_ptr.cast::<c_void>()) };
    copy_res
}

/// # Safety
/// The compressor must be live, initialized with these symbols and a memory
/// destination, and the input geometry and stride must have been validated.
unsafe fn run_jpeg_compress(
    syms: &JpegSyms,
    cinfo_ptr: *mut c_void,
    frame: FrameView<'_>,
    quality: i32,
) -> Result<(), String> {
    let space = if frame.pixel_format == XSIM_FRAME_RGBA {
        JCS_EXT_RGBA
    } else {
        JCS_EXT_BGRA
    };
    // SAFETY: libjpeg8's four contiguous u32 geometry fields start at byte 48
    // in the aligned 584-byte compressor. Use the original pointer throughout.
    let geometry = unsafe { cinfo_ptr.byte_add(48) }.cast::<[u32; 4]>();
    // SAFETY: The fields are aligned and entirely within the live compressor.
    unsafe { geometry.write([frame.width, frame.height, 4, space]) };
    // SAFETY: `cinfo` geometry fields (`48..64`) were populated above.
    unsafe { (syms.set_defaults)(cinfo_ptr) };
    // SAFETY: `quality` is clamped to `1..=100` with `force_baseline = TRUE`.
    unsafe { (syms.set_quality)(cinfo_ptr, quality.clamp(1, 100), 1) };
    // SAFETY: `write_all_tables = TRUE`.
    unsafe { (syms.start_compress)(cinfo_ptr, 1) };

    let stride = usize::try_from(frame.bytes_per_row).map_err(|_| "stride overflow")?;
    let height = usize::try_from(frame.height).map_err(|_| "height overflow")?;
    for (y, row) in frame.pixels.chunks_exact(stride).take(height).enumerate() {
        let row_ptr = row.as_ptr();
        // SAFETY: `row` holds `width * 4` bytes and pointer array of length 1 stays valid during call.
        let written = unsafe { (syms.write_scanlines)(cinfo_ptr, &raw const row_ptr, 1) };
        if written != 1 {
            return Err(format!(
                "jpeg_write_scanlines returned {written} at row {y}"
            ));
        }
    }
    // SAFETY: All validated scanlines have been submitted.
    unsafe { (syms.finish_compress)(cinfo_ptr) };
    Ok(())
}

/// # Safety
/// The pointer must be non-null and reference at least `out_size` initialized bytes.
unsafe fn copy_jpeg_buf_into(
    out_ptr: *mut u8,
    out_size: c_ulong,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if out_size == 0 {
        return Err("libjpeg produced empty output".to_owned());
    }
    let len = usize::try_from(out_size).map_err(|_| "jpeg output size overflow".to_owned())?;
    // SAFETY: `libjpeg` guarantees `out_ptr` points to `len` valid bytes allocated by `malloc`.
    let slice = unsafe { std::slice::from_raw_parts(out_ptr, len) };
    out.clear();
    out.extend_from_slice(slice);
    Ok(())
}

fn load_jpeg_syms() -> Result<JpegSyms, String> {
    // SAFETY: Standard system libjpeg-turbo lookup by SONAME.
    let lib = unsafe { Library::new("libjpeg.so.8") }
        .map_err(|e| format!("libjpeg.so.8 unavailable: {e}"))?;
    Ok(JpegSyms {
        // SAFETY: jpeg_std_error matches the declared libjpeg8 field type and _lib retains it.
        std_error: unsafe { load_sym(&lib, b"jpeg_std_error\0") }?,
        // SAFETY: jpeg_CreateCompress matches the declared libjpeg8 field type and _lib retains it.
        create_compress: unsafe { load_sym(&lib, b"jpeg_CreateCompress\0") }?,
        // SAFETY: jpeg_mem_dest matches the declared libjpeg8 field type and _lib retains it.
        mem_dest: unsafe { load_sym(&lib, b"jpeg_mem_dest\0") }?,
        // SAFETY: jpeg_set_defaults matches the declared libjpeg8 field type and _lib retains it.
        set_defaults: unsafe { load_sym(&lib, b"jpeg_set_defaults\0") }?,
        // SAFETY: jpeg_set_quality matches the declared libjpeg8 field type and _lib retains it.
        set_quality: unsafe { load_sym(&lib, b"jpeg_set_quality\0") }?,
        // SAFETY: jpeg_start_compress matches the declared libjpeg8 field type and _lib retains it.
        start_compress: unsafe { load_sym(&lib, b"jpeg_start_compress\0") }?,
        // SAFETY: jpeg_write_scanlines matches the declared libjpeg8 field type and _lib retains it.
        write_scanlines: unsafe { load_sym(&lib, b"jpeg_write_scanlines\0") }?,
        // SAFETY: jpeg_finish_compress matches the declared libjpeg8 field type and _lib retains it.
        finish_compress: unsafe { load_sym(&lib, b"jpeg_finish_compress\0") }?,
        // SAFETY: jpeg_destroy_compress matches the declared libjpeg8 field type and _lib retains it.
        destroy_compress: unsafe { load_sym(&lib, b"jpeg_destroy_compress\0") }?,
        _lib: lib,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libjpeg_returns_the_final_buffer_after_destination_growth() {
        // Exercise libjpeg directly when installed, without the fallback encoder.
        let pixels: Vec<_> = (0..4096_u32)
            .flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes())
            .collect();
        let result = encode_with_libjpeg8(&pixels, 64, 64, false, 100);
        if matches!(&result, Err(err) if err.starts_with("libjpeg.so.8 unavailable")) {
            return;
        }
        let jpeg = result.unwrap();
        assert!(jpeg.len() > 4096);
        assert!(jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]));
    }
}
