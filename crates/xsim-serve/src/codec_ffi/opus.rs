//! Runtime `dlopen` `libopus` (`libopus.so.0`) encoder bindings.

use std::ffi::{c_int, c_void};

use libloading::Library;

const OPUS_SAMPLE_RATE: i32 = 48_000;
const OPUS_CHANNELS: c_int = 2;
const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
/// 20ms frame size at 48 kHz (`960` stereo sample pairs).
pub const OPUS_FRAME_SAMPLES: usize = 960;
const OPUS_MAX_PACKET_BYTES: usize = 4000;

type OpusEncoderCreateFn = unsafe extern "C" fn(
    fs: i32,
    channels: c_int,
    application: c_int,
    error: *mut c_int,
) -> *mut c_void;
type OpusEncodeFloatFn = unsafe extern "C" fn(
    st: *mut c_void,
    pcm: *const f32,
    frame_size: c_int,
    data: *mut u8,
    max_data_bytes: i32,
) -> i32;
type OpusEncoderDestroyFn = unsafe extern "C" fn(st: *mut c_void);

/// Stateful `48 kHz` stereo `libopus` encoder loaded via `dlopen`.
pub struct OpusEncoder {
    _lib: Library,
    state: *mut c_void,
    encode_float: OpusEncodeFloatFn,
    destroy_fn: OpusEncoderDestroyFn,
}

impl std::fmt::Debug for OpusEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusEncoder").finish_non_exhaustive()
    }
}

// SAFETY: `OpusEncoder` exclusively owns `OpusEncoder*` state behind `&mut self`.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    /// Load `libopus.so.0` and create a `48 kHz` stereo low-delay encoder.
    ///
    /// # Errors
    /// Returns an error if `libopus.so.0` is absent or creation fails.
    pub fn try_new() -> Result<Self, String> {
        let lib = load_opus_lib()?;
        // SAFETY: The C constructor takes rate, channels, mode and error output, returning
        // an encoder pointer. The local library stays loaded through creation and moves into Self.
        let create_fn: OpusEncoderCreateFn =
            unsafe { super::load_sym(&lib, b"opus_encoder_create\0")? };
        // SAFETY: The float ABI takes interleaved f32 PCM and a byte output buffer.
        // Self owns the library for every encode call.
        let encode_float: OpusEncodeFloatFn =
            unsafe { super::load_sym(&lib, b"opus_encode_float\0")? };
        // SAFETY: The C destructor takes just the encoder pointer. Drop runs before _lib unloads.
        let destroy_fn: OpusEncoderDestroyFn =
            unsafe { super::load_sym(&lib, b"opus_encoder_destroy\0")? };

        let mut err: c_int = 0;
        // SAFETY: `opus_encoder_create` writes error status into `err` and returns owned pointer.
        let state = unsafe {
            create_fn(
                OPUS_SAMPLE_RATE,
                OPUS_CHANNELS,
                OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &raw mut err,
            )
        };
        if state.is_null() || err != 0 {
            if !state.is_null() {
                // SAFETY: Free partially initialized encoder state.
                unsafe { destroy_fn(state) };
            }
            return Err(format!("opus_encoder_create failed ({err})"));
        }
        Ok(Self {
            _lib: lib,
            state,
            encode_float,
            destroy_fn,
        })
    }

    /// Encode exactly `OPUS_FRAME_SAMPLES * 2` interleaved `f32` samples (`20 ms`) into one Opus packet.
    ///
    /// # Errors
    /// Returns an error if the sample slice length mismatches or `opus_encode_float` fails.
    pub fn encode_frame_f32(&mut self, samples: &[f32]) -> Result<Vec<u8>, String> {
        let expected = OPUS_FRAME_SAMPLES * 2;
        if samples.len() != expected {
            return Err(format!(
                "expected {expected} stereo float samples, got {}",
                samples.len()
            ));
        }
        let mut out = vec![0_u8; OPUS_MAX_PACKET_BYTES];
        let frame_i = c_int::try_from(OPUS_FRAME_SAMPLES).unwrap_or(960);
        let max_i = i32::try_from(out.len()).unwrap_or(4000);
        // SAFETY: `samples` has `960*2` valid `f32` values and `out` has capacity `4000` bytes.
        let encoded = unsafe {
            (self.encode_float)(
                self.state,
                samples.as_ptr(),
                frame_i,
                out.as_mut_ptr(),
                max_i,
            )
        };
        if encoded <= 0 {
            return Err(format!("opus_encode_float failed ({encoded})"));
        }
        let len = usize::try_from(encoded).map_err(|_| "negative opus length".to_owned())?;
        out.truncate(len);
        Ok(out)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        // SAFETY: `self.state` was returned by `opus_encoder_create` from `_lib`.
        unsafe { (self.destroy_fn)(self.state) };
    }
}

fn load_opus_lib() -> Result<Library, String> {
    for candidate in ["libopus.so.0", "libopus.so"] {
        // SAFETY: Standard system shared library `dlopen` lookup by SONAME.
        if let Ok(lib) = unsafe { Library::new(candidate) } {
            return Ok(lib);
        }
    }
    Err("libopus.so.0 not found".to_owned())
}
