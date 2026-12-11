//! Runtime `dlopen` `libjpeg-turbo` (`libjpeg.so.8`) encoder bindings.

use std::ffi::{c_int, c_ulong, c_void};
use std::ptr;

use libloading::Library;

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
    if width == 0 || height == 0 {
        return Err("jpeg dimensions must be non-zero".to_owned());
    }
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "jpeg size overflow".to_owned())?;
    if tight_pixels.len() < expected {
        return Err("tight jpeg pixel buffer truncated".to_owned());
    }

    // SAFETY: Standard system `libjpeg.so.8` `dlopen` lookup by SONAME.
    let lib = unsafe { Library::new("libjpeg.so.8") }
        .map_err(|e| format!("libjpeg.so.8 unavailable: {e}"))?;
    let syms = load_jpeg_syms(&lib)?;

    // Heap-allocate 8-byte aligned buffers for `jpeg_compress_struct` (584B) & `jpeg_error_mgr` (168B).
    let mut cinfo_words = vec![0_u64; CINFO_SIZE_80.div_ceil(8)];
    let mut jerr_words = vec![0_u64; JERR_SIZE_80.div_ceil(8)];
    let cinfo_ptr = cinfo_words.as_mut_ptr().cast::<c_void>();
    let jerr_ptr = jerr_words.as_mut_ptr().cast::<c_void>();

    // SAFETY: `jerr_words` provides `168` aligned zeroed bytes matching `jpeg_error_mgr`.
    let err_ret = unsafe { (syms.std_error)(jerr_ptr) };
    // SAFETY: First pointer-sized field of `jpeg_compress_struct` is `err` (`*mut jpeg_error_mgr`).
    unsafe { ptr::write(cinfo_ptr.cast::<*mut c_void>(), err_ret) };
    // SAFETY: `cinfo_words` is `584` bytes (`CINFO_SIZE_80`), matching `JPEG_LIB_VERSION == 80`.
    unsafe { (syms.create_compress)(cinfo_ptr, JPEG_LIB_VERSION_80, CINFO_SIZE_80) };

    let res = run_jpeg_compress(
        &syms,
        cinfo_ptr,
        &mut cinfo_words,
        tight_pixels,
        width,
        height,
        is_rgba,
        quality,
    );
    // SAFETY: Always destroy `cinfo` before dropping `cinfo_words`, `jerr_words`, and `lib`.
    unsafe { (syms.destroy_compress)(cinfo_ptr) };
    res
}

#[expect(
    clippy::too_many_arguments,
    reason = "keeps C FFI state local inside helper below 70-line limit"
)]
fn run_jpeg_compress(
    syms: &JpegSyms,
    cinfo_ptr: *mut c_void,
    cinfo_words: &mut [u64],
    tight_pixels: &[u8],
    width: u32,
    height: u32,
    is_rgba: bool,
    quality: i32,
) -> Result<Vec<u8>, String> {
    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_size: c_ulong = 0;
    // SAFETY: `jpeg_mem_dest` configures heap output managed by `libjpeg`, freed via `libc::free`.
    unsafe { (syms.mem_dest)(cinfo_ptr, &raw mut out_ptr, &raw mut out_size) };

    write_jpeg_geom(cinfo_words, width, height, is_rgba)?;
    // SAFETY: `cinfo` geometry fields (`48..64`) were populated above.
    unsafe { (syms.set_defaults)(cinfo_ptr) };
    // SAFETY: `quality` is clamped to `1..=100` with `force_baseline = TRUE`.
    unsafe { (syms.set_quality)(cinfo_ptr, quality.clamp(1, 100), 1) };
    // SAFETY: `write_all_tables = TRUE`.
    unsafe { (syms.start_compress)(cinfo_ptr, 1) };

    write_jpeg_rows(syms, cinfo_ptr, tight_pixels, width, height)?;

    // SAFETY: All `height` scanlines have been submitted.
    unsafe { (syms.finish_compress)(cinfo_ptr) };
    copy_and_free_jpeg_buf(out_ptr, out_size)
}

fn write_jpeg_geom(
    cinfo_words: &mut [u64],
    width: u32,
    height: u32,
    is_rgba: bool,
) -> Result<(), String> {
    let color_space = if is_rgba { JCS_EXT_RGBA } else { JCS_EXT_BGRA };
    // Verify verified `jpeg_compress_struct` offsets (`48: width, 52: height, 56: components, 60: color_space`).
    let w6 = cinfo_words
        .get_mut(6)
        .ok_or_else(|| "cinfo word 6 out of range".to_owned())?;
    *w6 = u64::from(width) | (u64::from(height) << 32);
    let w7 = cinfo_words
        .get_mut(7)
        .ok_or_else(|| "cinfo word 7 out of range".to_owned())?;
    *w7 = 4_u64 | (u64::from(color_space) << 32);
    Ok(())
}

fn write_jpeg_rows(
    syms: &JpegSyms,
    cinfo_ptr: *mut c_void,
    tight_pixels: &[u8],
    width: u32,
    height: u32,
) -> Result<(), String> {
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or_else(|| "row byte overflow".to_owned())?;
    let h_usize = usize::try_from(height).map_err(|_| "height overflow".to_owned())?;
    for y in 0..h_usize {
        let start = y.saturating_mul(row_bytes);
        let row = tight_pixels
            .get(start..start.saturating_add(row_bytes))
            .ok_or_else(|| "jpeg scanline out of bounds".to_owned())?;
        let row_ptr = row.as_ptr();
        // SAFETY: `row` holds `width * 4` bytes and pointer array of length 1 stays valid during call.
        let written = unsafe { (syms.write_scanlines)(cinfo_ptr, &raw const row_ptr, 1) };
        if written != 1 {
            return Err(format!(
                "jpeg_write_scanlines returned {written} at row {y}"
            ));
        }
    }
    Ok(())
}

fn copy_and_free_jpeg_buf(out_ptr: *mut u8, out_size: c_ulong) -> Result<Vec<u8>, String> {
    if out_ptr.is_null() || out_size == 0 {
        return Err("libjpeg produced empty output".to_owned());
    }
    let len = usize::try_from(out_size).map_err(|_| "jpeg output size overflow".to_owned())?;
    // SAFETY: `libjpeg` guarantees `out_ptr` points to `len` valid bytes allocated by `malloc`.
    let slice = unsafe { std::slice::from_raw_parts(out_ptr, len) };
    let vec = slice.to_vec();
    // SAFETY: `jpeg_mem_dest` buffer was allocated by libc `malloc` and is freed once after copy.
    unsafe { libc::free(out_ptr.cast::<c_void>()) };
    Ok(vec)
}

fn load_jpeg_syms(lib: &Library) -> Result<JpegSyms, String> {
    Ok(JpegSyms {
        std_error: load_sym(lib, b"jpeg_std_error\0")?,
        create_compress: load_sym(lib, b"jpeg_CreateCompress\0")?,
        mem_dest: load_sym(lib, b"jpeg_mem_dest\0")?,
        set_defaults: load_sym(lib, b"jpeg_set_defaults\0")?,
        set_quality: load_sym(lib, b"jpeg_set_quality\0")?,
        start_compress: load_sym(lib, b"jpeg_start_compress\0")?,
        write_scanlines: load_sym(lib, b"jpeg_write_scanlines\0")?,
        finish_compress: load_sym(lib, b"jpeg_finish_compress\0")?,
        destroy_compress: load_sym(lib, b"jpeg_destroy_compress\0")?,
    })
}

fn load_sym<T: Copy>(lib: &Library, name: &[u8]) -> Result<T, String> {
    // SAFETY: Caller supplies null-terminated `libjpeg` symbol name and matching ABI signature.
    let sym: libloading::Symbol<'_, T> = unsafe { lib.get(name) }.map_err(|e| {
        format!(
            "missing jpeg symbol {:?}: {e}",
            String::from_utf8_lossy(name)
        )
    })?;
    Ok(*sym)
}
