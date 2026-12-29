//! Runtime `dlopen` `NVENC` (`libnvidia-encode.so.1` + `libcuda.so.1`) H.264 encoder bindings.
//!
//! # Crash-Isolation & ABI Safety
//!
//! Proprietary NVIDIA user-space drivers (`libcuda.so.1` / `libnvidia-encode.so.1`) can raise
//! uncatchable `SIGSEGV`/`SIGABRT` during initialization, device/context creation, or encoder
//! probing on hybrid Optimus GPUs, compute-only cards, containerized/headless setups, or
//! mismatched user/kernel driver versions. Additionally, `NV_ENCODE_API_FUNCTION_LIST` varies in
//! size across SDK headers (`>160` `u64` words) and hardcoded struct offsets are tied to NVENC
//! 13.0 ABI (`NV_ENC_PRESET_CONFIG` v5 / `NV_ENC_CONFIG` v9 / `NV_ENC_INITIALIZE_PARAMS` v7).
//!
//! To prevent crashing `xsim-serve`:
//! - Production callers gate the first `NVENC` initialization behind a bounded, isolated child
//!   probe (`xsim-serve --probe-nvenc` or `xsim internal probe-nvenc`); signal death or error
//!   is cached cleanly so `CodecPreference::Auto` falls back to `VA-API` / `OpenH264`.
//! - `create_nvenc_fn_table` sizes the function table to `512` `u64` words (`4096` bytes) and
//!   pins requested ABI structs to `13.0` while rejecting older `< 13.0` drivers cleanly.
//! - `NvencH264Encoder::open_and_configure` / `Drop` keeps `initialized` false until I/O buffers
//!   succeed, skips `EOS` flush when zero frames were encoded, and never calls NVENC teardown
//!   entries when `CudaCtxGuard::enter` fails to push a valid `CUcontext`.
//! - `hold_first_session` keeps the process's first session open, because the driver's worker
//!   thread goes on using its memory after it closes.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use libloading::Library;

use super::DEFAULT_H264_FPS;
use super::validate_raw_frame;
use crate::frame_store::{FrameView, RawFrame};
use crate::ingest::XSIM_FRAME_RGBA;

const NV_ENC_DEVICE_TYPE_CUDA: u32 = 1;
const NV_ENC_MEMORY_HEAP_SYSMEM_CACHED: u32 = 1;
/// `NV_ENC_BUFFER_FORMAT_ARGB` (8-bit `A8R8G8B8`, little-endian bytes `[B, G, R, A]`).
const NV_ENC_BUFFER_FORMAT_ARGB: u32 = 0x0100_0000;
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2 | 0x4;
const NV_ENC_PIC_FLAG_EOS: u32 = 0x8;
const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
const NV_ENC_PIC_TYPE_IDR: u32 = 3;
const NV_ENC_PIC_TYPE_P: u32 = 1;
const NV_ENC_TUNING_LOW_LATENCY: u32 = 2;

/// Highest frame rate retried when the GPU rejects a higher configured rate.
const NVENC_FALLBACK_FPS: u32 = 60;
const MAX_H264_FPS: u32 = 240;
const NVENC_MIN_WIDTH: u32 = 160;
const NVENC_MIN_HEIGHT: u32 = 64;
const NVENC_ABI_MAJOR: u32 = 13;
const NVENC_ABI_MINOR: u32 = 0;
const NVENC_FN_TABLE_WORDS: usize = 512;

/// `NVENCAPI_STRUCT_VERSION(ver)` without the API version, which the loaded driver supplies.
const fn struct_version(ver: u32) -> u32 {
    (ver << 16) | (0x7 << 28)
}
/// Bit that API 13.0 sets in the version word of the structures it extended in place.
/// The driver reads the older layout, or refuses the call, when the bit is missing.
const EXTENDED_STRUCT: u32 = 1 << 31;
const VER_OPEN_SESSION: u32 = struct_version(1);
const VER_PRESET_CONFIG: u32 = struct_version(5) | EXTENDED_STRUCT;
const VER_CONFIG: u32 = struct_version(9) | EXTENDED_STRUCT;
const VER_INITIALIZE_PARAMS: u32 = struct_version(7) | EXTENDED_STRUCT;
const VER_CREATE_INPUT_BUFFER: u32 = struct_version(2);
const VER_CREATE_BITSTREAM_BUFFER: u32 = struct_version(1);
const VER_LOCK_INPUT_BUFFER: u32 = struct_version(1);
const VER_PIC_PARAMS: u32 = struct_version(7) | EXTENDED_STRUCT;
const VER_LOCK_BITSTREAM: u32 = struct_version(2) | EXTENDED_STRUCT;
/// `NV_ENC_INITIALIZE_PARAMS.tuningInfo`, after `maxEncodeWidth/Height` and the motion hint counts.
const INIT_TUNING_INFO: usize = 136;
const MAX_BITSTREAM_BYTES: usize = 32 * 1024 * 1024;
const NVENC_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How many directories above this program may hold the probe program. Cargo runs unit tests from
/// `target/<profile>/build/<package>/<hash>/out`, where the wider search finds `target/<profile>`.
const PROBE_SEARCH_DEPTH: usize = if cfg!(test) { 6 } else { 2 };
const NVENC_PROBE_OK_PREFIX: &str = "XSIM_NVENC_PROBE_OK ";

const NV_ENC_PARAMS_RC_CBR: u32 = 2;

/// Byte offset of `NV_ENC_CONFIG` inside `NV_ENC_PRESET_CONFIG` (`version` word + 4 bytes padding).
const PRESET_CFG_BASE: usize = 8;
/// `NV_ENC_CONFIG.gopLength` (verified against `NvEncGetEncodePresetConfigEx`, API 13.0, driver 580).
const CFG_GOP_LENGTH: usize = PRESET_CFG_BASE + 20;
/// `NV_ENC_CONFIG.frameIntervalP` (`1` = IPPP).
const CFG_FRAME_INTERVAL_P: usize = PRESET_CFG_BASE + 24;
/// `NV_ENC_CONFIG.rcParams` (`NV_ENC_RC_PARAMS`, 128 bytes).
const CFG_RC_BASE: usize = PRESET_CFG_BASE + 40;
const RC_MODE: usize = CFG_RC_BASE + 4;
const RC_AVERAGE_BITRATE: usize = CFG_RC_BASE + 20;
const RC_MAX_BITRATE: usize = CFG_RC_BASE + 24;
const RC_VBV_BUFFER_SIZE: usize = CFG_RC_BASE + 28;
const RC_VBV_INITIAL_DELAY: usize = CFG_RC_BASE + 32;
/// `NV_ENC_CONFIG.encodeCodecConfig` (`NV_ENC_CONFIG_H264` union arm) follows the 128-byte `rcParams`.
const CFG_H264_BASE: usize = CFG_RC_BASE + 128;
/// `NV_ENC_CONFIG_H264` leading bitfield word (`repeatSPSPPS` is bit 12).
const H264_FLAGS: usize = CFG_H264_BASE;
const H264_IDR_PERIOD: usize = CFG_H264_BASE + 8;
const H264_FLAG_REPEAT_SPSPPS: u32 = 1 << 12;
/// VBV buffer depth in frames of average bitrate (bounds IDR burst latency).
const VBV_FRAMES: u64 = 2;
const MIN_BITRATE: u64 = 1_000_000;
const MAX_BITRATE: u64 = 40_000_000;

const FN_GET_ENCODE_GUIDS: usize = 5;
const FN_GET_PRESET_GUIDS: usize = 10;
const FN_INITIALIZE_ENCODER: usize = 12;
const FN_CREATE_INPUT_BUF: usize = 13;
const FN_DESTROY_INPUT_BUF: usize = 14;
const FN_CREATE_BS_BUF: usize = 15;
const FN_DESTROY_BS_BUF: usize = 16;
const FN_ENCODE_PICTURE: usize = 17;
const FN_LOCK_BITSTREAM: usize = 18;
const FN_UNLOCK_BITSTREAM: usize = 19;
const FN_LOCK_INPUT_BUF: usize = 20;
const FN_UNLOCK_INPUT_BUF: usize = 21;
const FN_DESTROY_ENCODER: usize = 28;
const FN_OPEN_SESSION_EX: usize = 30;
/// `nvEncGetLastErrorString`. Optional: only used to explain a refused call.
const FN_GET_LAST_ERROR: usize = 38;
const FN_GET_PRESET_CFG_EX: usize = 40;

type CuInitFn = unsafe extern "C" fn(c_uint) -> c_int;
type CuDeviceGetFn = unsafe extern "C" fn(*mut c_int, c_int) -> c_int;
type CuCtxCreateFn = unsafe extern "C" fn(*mut *mut c_void, c_uint, c_int) -> c_int;
type CuCtxPushCurrentFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type CuCtxPopCurrentFn = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type CuCtxDestroyFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type NvMaxVerFn = unsafe extern "C" fn(*mut u32) -> c_int;
type NvCreateInstFn = unsafe extern "C" fn(*mut u64) -> c_int;

type NvOpenSessionExFn = unsafe extern "C" fn(*mut u8, *mut *mut c_void) -> c_int;
type NvGetGuidsFn = unsafe extern "C" fn(*mut c_void, *mut u8, u32, *mut u32) -> c_int;
type NvGetPresetsFn = unsafe extern "C" fn(*mut c_void, Guid, *mut u8, u32, *mut u32) -> c_int;
type NvGetPresetCfgExFn = unsafe extern "C" fn(*mut c_void, Guid, Guid, u32, *mut u8) -> c_int;
type NvEncPtrParamFn = unsafe extern "C" fn(*mut c_void, *mut u8) -> c_int;
type NvEncHandleParamFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type NvLastErrorFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type NvEncDestroyFn = unsafe extern "C" fn(*mut c_void) -> c_int;

#[repr(C, align(8))]
struct AlignedBuf<const N: usize>([u8; N]);

impl<const N: usize> AlignedBuf<N> {
    const fn zeroed() -> Self {
        Self([0_u8; N])
    }
}

impl<const N: usize> std::ops::Deref for AlignedBuf<N> {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<const N: usize> std::ops::DerefMut for AlignedBuf<N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    bytes: [u8; 16],
}

const H264_CODEC_GUID: Guid = Guid {
    bytes: [
        0x62, 0x27, 0xc8, 0x6b, 0x63, 0x4e, 0xa4, 0x4c, 0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6,
        0xbf,
    ],
};

/// Process-wide cached CUDA + NVENC driver handles (loaded once, never `dlclose`d mid-process).
struct NvencRuntime {
    _cuda_lib: Library,
    _nvenc_lib: Library,
    cu_dev: c_int,
    cu_ctx_create: CuCtxCreateFn,
    cu_ctx_push: CuCtxPushCurrentFn,
    cu_ctx_pop: CuCtxPopCurrentFn,
    cu_ctx_destroy: CuCtxDestroyFn,
    api_maj: u32,
    api_min: u32,
    fn_table: Vec<u64>,
    session_lock: RwLock<()>,
}

static NVENC_RUNTIME: OnceLock<Result<NvencRuntime, String>> = OnceLock::new();
static NVENC_ISOLATED_PROBE: OnceLock<Result<(), String>> = OnceLock::new();

/// The process's first `NVENC` session, which stays open until the process exits.
///
/// The driver gives the memory of the first session to a worker thread that all sessions share.
/// When that session closes while another one is open, for example because a viewer replaces its
/// stream, the thread reads freed memory and the process ends with `SIGSEGV`.
static NVENC_FIRST_SESSION: Mutex<Option<NvencH264Encoder>> = Mutex::new(None);

/// Open the session every other one depends on. A failure, such as the driver's limit on
/// concurrent sessions, leaves `NVENC` unused for this stream and is tried again for the next.
fn hold_first_session(runtime: &'static NvencRuntime) -> Result<CudaContext, String> {
    let mut first = NVENC_FIRST_SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(session) = first.as_ref() {
        return Ok(CudaContext::Shared(session.cu_ctx.handle()));
    }
    let session = NvencH264Encoder::open_with_runtime(
        runtime,
        CudaContext::Owned(runtime.create_floating_ctx()?),
        NVENC_MIN_WIDTH,
        NVENC_MIN_HEIGHT,
        NVENC_FALLBACK_FPS,
    )
    .map_err(|err| format!("the session that protects NVENC streams failed: {err}"))?;
    // SAFETY: The handler has the signature `on_exit` expects and lives as long as the program.
    // It is registered after the driver's own handler, so it runs before it.
    let rc = unsafe { on_exit(leave_without_driver_teardown, ptr::null_mut()) };
    if rc != 0 {
        return Err("cannot register an exit handler for NVENC".to_owned());
    }
    // Once published, the first session and its context live until process exit.
    let ctx = session.cu_ctx.handle();
    *first = Some(session);
    Ok(CudaContext::Shared(ctx))
}

unsafe extern "C" {
    /// glibc's `atexit` whose handler receives the exit status.
    fn on_exit(handler: extern "C" fn(c_int, *mut c_void), arg: *mut c_void) -> c_int;
}

/// The driver's exit handler joins its worker thread, which waits forever for a lock the handler
/// holds as long as a session is open. The kernel releases the sessions of an ended process.
extern "C" fn leave_without_driver_teardown(status: c_int, _arg: *mut c_void) {
    // SAFETY: `_exit` ends the process and accepts every status.
    unsafe { libc::_exit(status) }
}

fn nvenc_runtime() -> Result<&'static NvencRuntime, String> {
    ensure_nvenc_probed_safely()?;
    nvenc_runtime_unisolated()
}

fn nvenc_runtime_unisolated() -> Result<&'static NvencRuntime, String> {
    NVENC_RUNTIME
        .get_or_init(NvencRuntime::init)
        .as_ref()
        .map_err(Clone::clone)
}

fn ensure_nvenc_probed_safely() -> Result<(), String> {
    NVENC_ISOLATED_PROBE
        .get_or_init(|| run_isolated_probe(find_nvenc_probe_target()))
        .as_ref()
        .map(drop)
        .map_err(Clone::clone)
}

fn run_isolated_probe(target: Option<(PathBuf, &[&str])>) -> Result<(), String> {
    let (bin, args) = target.ok_or("NVENC isolated preflight executable unavailable")?;
    let mut cmd = Command::new(&bin);
    cmd.args(args);
    run_nvenc_probe_command(&mut cmd, NVENC_PROBE_TIMEOUT)
}

fn find_nvenc_probe_target() -> Option<(PathBuf, &'static [&'static str])> {
    let exe = std::env::current_exe().ok()?;
    let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name == "xsim-serve" {
        return Some((exe, &["--probe-nvenc"]));
    }
    if name == "xsim" {
        return Some((exe, &["internal", "probe-nvenc"]));
    }
    for dir in exe.ancestors().skip(1).take(PROBE_SEARCH_DEPTH) {
        let cand = dir.join("xsim-serve");
        if cand.is_file() {
            return Some((cand, &["--probe-nvenc"]));
        }
        let cli_cand = dir.join("xsim");
        if cli_cand.is_file() {
            return Some((cli_cand, &["internal", "probe-nvenc"]));
        }
    }
    None
}

fn run_nvenc_probe_command(cmd: &mut Command, timeout: Duration) -> Result<(), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn NVENC preflight probe failed: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                drop(child.kill());
                drop(child.wait());
                return Err(format!("NVENC preflight probe timed out after {timeout:?}"));
            }
            Err(err) => {
                drop(child.kill());
                drop(child.wait());
                return Err(format!("wait NVENC preflight probe failed: {err}"));
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("collect NVENC preflight probe output failed: {e}"))?;
    classify_probe_output(&output)
}

fn classify_probe_output(output: &std::process::Output) -> Result<(), String> {
    if let Some(sig) = output.status.signal() {
        return Err(format!("NVENC preflight probe crashed with signal {sig}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let detail = stderr.trim();
        let detail = if detail.is_empty() {
            stdout.trim()
        } else {
            detail
        };
        return Err(format!(
            "NVENC preflight probe failed (exit {:?}): {detail}",
            output.status.code()
        ));
    }
    if !stdout.trim_start().starts_with(NVENC_PROBE_OK_PREFIX) {
        return Err("NVENC preflight probe returned unexpected output".to_owned());
    }
    Ok(())
}

/// Execute an unisolated in-process `NVENC` probe (`init` -> `open` -> `encode` -> `teardown`).
///
/// Intended exclusively for isolated child preflight commands (`xsim-serve --probe-nvenc` or
/// `xsim internal probe-nvenc`) so driver faults or `SIGSEGV`s cannot crash `xsim-serve`.
///
/// # Errors
/// Returns an error string when `libcuda`/`libnvidia-encode` or `NVENC` session setup fails.
pub fn probe_nvenc_in_process() -> Result<String, String> {
    let zero_core = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: Setting RLIMIT_CORE=0 in this disposable probe child avoids systemd-coredump stalls on GPU driver faults.
    unsafe {
        let _rc = libc::setrlimit(libc::RLIMIT_CORE, &raw const zero_core);
    }
    let runtime = nvenc_runtime_unisolated()?;
    let mut enc = NvencH264Encoder::open_with_runtime(
        runtime,
        CudaContext::Owned(runtime.create_floating_ctx()?),
        NVENC_MIN_WIDTH.max(320),
        NVENC_MIN_HEIGHT.max(256),
        NVENC_FALLBACK_FPS,
    )?;
    let frame = RawFrame {
        seq: 1,
        width: enc.width,
        height: enc.height,
        bytes_per_row: enc.width * 4,
        pixel_format: crate::ingest::XSIM_FRAME_BGRA,
        transport: crate::frame_store::FrameTransport::Inline,
        received_at: Instant::now(),
        pixels: std::sync::Arc::from(vec![0_u8; (enc.width as usize) * (enc.height as usize) * 4]),
    };
    let annexb = enc.encode_frame(&frame, true)?;
    let bytes = annexb.len();
    drop(enc);
    Ok(format!(
        "{NVENC_PROBE_OK_PREFIX}api={}.{} bytes={bytes}",
        runtime.api_maj, runtime.api_min
    ))
}

impl NvencRuntime {
    fn init() -> Result<Self, String> {
        let cuda_lib = load_lib(&["libcuda.so.1", "libcuda.so"], "libcuda.so.1")?;
        let nvenc_lib = load_lib(
            &["libnvidia-encode.so.1", "libnvidia-encode.so"],
            "libnvidia-encode.so.1",
        )?;
        let (cu_dev, cu_ctx_create, cu_ctx_push, cu_ctx_pop, cu_ctx_destroy) =
            init_cuda_device(&cuda_lib)?;
        let (api_maj, api_min, fn_table) = create_nvenc_fn_table(&nvenc_lib)?;
        Ok(Self {
            _cuda_lib: cuda_lib,
            _nvenc_lib: nvenc_lib,
            cu_dev,
            cu_ctx_create,
            cu_ctx_push,
            cu_ctx_pop,
            cu_ctx_destroy,
            api_maj,
            api_min,
            fn_table,
            session_lock: RwLock::new(()),
        })
    }

    fn create_floating_ctx(&self) -> Result<*mut c_void, String> {
        let mut ctx: *mut c_void = ptr::null_mut();
        // SAFETY: Create the first session or isolated probe context on `self.cu_dev`.
        let rc_ctx = unsafe { (self.cu_ctx_create)(&raw mut ctx, 0, self.cu_dev) };
        if rc_ctx != 0 || ctx.is_null() {
            return Err(format!("cuCtxCreate_v2 failed ({rc_ctx})"));
        }
        let mut popped: *mut c_void = ptr::null_mut();
        // SAFETY: Pop the newly created context so it does not linger bound to the caller thread.
        let rc_pop = unsafe { (self.cu_ctx_pop)(&raw mut popped) };
        if rc_pop != 0 || popped != ctx {
            // SAFETY: Creation succeeded and ownership has not left this function.
            let _rc = unsafe { (self.cu_ctx_destroy)(ctx) };
            return Err(format!(
                "cuCtxPopCurrent_v2 failed to detach new context ({rc_pop})"
            ));
        }
        Ok(ctx)
    }
}

/// RAII guard pushing a `CUcontext` onto the calling thread around NVENC calls.
struct CudaCtxGuard<'a> {
    runtime: &'a NvencRuntime,
}

impl<'a> CudaCtxGuard<'a> {
    fn enter(runtime: &'a NvencRuntime, ctx: *mut c_void) -> Result<Self, String> {
        if ctx.is_null() {
            return Err("missing CUDA context".to_owned());
        }
        // SAFETY: The first session or isolated probe keeps the context live for the duration of the guard.
        let rc = unsafe { (runtime.cu_ctx_push)(ctx) };
        if rc != 0 {
            return Err(format!("cuCtxPushCurrent_v2 failed ({rc})"));
        }
        Ok(Self { runtime })
    }
}

impl Drop for CudaCtxGuard<'_> {
    fn drop(&mut self) {
        let mut popped: *mut c_void = ptr::null_mut();
        // SAFETY: Only a successful push constructs this guard.
        let _rc = unsafe { (self.runtime.cu_ctx_pop)(&raw mut popped) };
    }
}

/// Only the isolated probe and the process's permanent first session own contexts.
enum CudaContext {
    Owned(*mut c_void),
    Shared(*mut c_void),
}

// SAFETY: CUDA allows a context to be current on multiple threads. The handle
// carries no thread binding. Each caller pushes and pops it on its own thread.
unsafe impl Send for CudaContext {}

impl CudaContext {
    fn handle(&self) -> *mut c_void {
        match *self {
            Self::Owned(ctx) | Self::Shared(ctx) => ctx,
        }
    }
}

/// Live hardware `NVENC` H.264 encoder loaded dynamically from `libnvidia-encode.so.1`.
pub struct NvencH264Encoder {
    runtime: &'static NvencRuntime,
    cu_ctx: CudaContext,
    encoder: *mut c_void,
    input_buf: *mut c_void,
    bs_buf: *mut c_void,
    width: u32,
    height: u32,
    buf_fmt: u32,
    frame_idx: u32,
    fps: u32,
    initialized: bool,
}

impl std::fmt::Debug for NvencH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvencH264Encoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("frame_idx", &self.frame_idx)
            .finish_non_exhaustive()
    }
}

// SAFETY: Each encoder exclusively owns its NVENC session and buffers behind `&mut self`.
// The permanent first session keeps the shared CUDA context alive across moves.
unsafe impl Send for NvencH264Encoder {}

impl NvencH264Encoder {
    /// Attempt to open an `NVENC` H.264 session on CUDA device 0 for `width x height`.
    ///
    /// # Errors
    /// Returns an error if NVIDIA libraries/hardware are absent or dimensions are unsupported.
    pub fn try_new(width: u32, height: u32) -> Result<Self, String> {
        Self::try_new_with_fps(width, height, DEFAULT_H264_FPS)
    }

    /// Like [`Self::try_new`] targeting `fps` (clamped `1..=240`).
    ///
    /// If `NvEncInitializeEncoder` rejects `fps > NVENC_FALLBACK_FPS` (H.264 level
    /// macroblock-rate limits on older GPUs such as Turing), the session is reopened at
    /// `NVENC_FALLBACK_FPS`; the effective rate is reported by [`Self::fps`].
    ///
    /// # Errors
    /// Returns an error if NVIDIA libraries/hardware are absent or dimensions are unsupported.
    pub fn try_new_with_fps(width: u32, height: u32, fps: u32) -> Result<Self, String> {
        let fps = fps.clamp(1, MAX_H264_FPS);
        match Self::open_at_fps(width, height, fps) {
            Err(err) if fps > NVENC_FALLBACK_FPS && err.contains("NvEncInitializeEncoder") => {
                Self::open_at_fps(width, height, NVENC_FALLBACK_FPS).map_err(|e2| {
                    format!("{err}; retry at {NVENC_FALLBACK_FPS} fps also failed: {e2}")
                })
            }
            other => other,
        }
    }

    /// Effective encoder frame rate (may be lower than requested after a fallback).
    #[must_use]
    pub const fn fps(&self) -> u32 {
        self.fps
    }

    fn open_at_fps(width: u32, height: u32, fps: u32) -> Result<Self, String> {
        let runtime = nvenc_runtime()?;
        let cu_ctx = hold_first_session(runtime)?;
        Self::open_with_runtime(runtime, cu_ctx, width, height, fps)
    }

    fn open_with_runtime(
        runtime: &'static NvencRuntime,
        cu_ctx: CudaContext,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, String> {
        let mut inst = Self {
            runtime,
            cu_ctx,
            encoder: ptr::null_mut(),
            input_buf: ptr::null_mut(),
            bs_buf: ptr::null_mut(),
            width,
            height,
            buf_fmt: NV_ENC_BUFFER_FORMAT_ARGB,
            frame_idx: 0,
            fps,
            initialized: false,
        };
        if width < NVENC_MIN_WIDTH || height < NVENC_MIN_HEIGHT {
            return Err(format!(
                "NVENC minimum resolution is {NVENC_MIN_WIDTH}x{NVENC_MIN_HEIGHT}, got {width}x{height}"
            ));
        }
        inst.open_and_configure()?;
        Ok(inst)
    }

    fn open_and_configure(&mut self) -> Result<(), String> {
        let _guard = self
            .runtime
            .session_lock
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ctx = CudaCtxGuard::enter(self.runtime, self.cu_ctx.handle())?;
        self.encoder = open_nvenc_session(
            &self.runtime.fn_table,
            self.cu_ctx.handle(),
            self.runtime.api_maj,
            self.runtime.api_min,
        )?;
        let (mut preset_cfg, preset_guid) = self.query_preset_config_locked()?;
        let plan = RateControlPlan::for_stream(self.width, self.height, self.fps);
        apply_low_latency_config(&mut preset_cfg, &plan)?;
        self.init_encoder(&preset_cfg, preset_guid)?;
        self.allocate_io_buffers()?;
        self.initialized = true;
        Ok(())
    }

    /// Fetch the driver's low-latency `NV_ENC_PRESET_CONFIG` for the selected H.264 preset.
    #[cfg(test)]
    fn query_preset_config(&self) -> Result<(AlignedBuf<16384>, Guid), String> {
        let _guard = self
            .runtime
            .session_lock
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ctx = CudaCtxGuard::enter(self.runtime, self.cu_ctx.handle())?;
        self.query_preset_config_locked()
    }

    fn query_preset_config_locked(&self) -> Result<(AlignedBuf<16384>, Guid), String> {
        let preset_guid = select_h264_preset(&self.runtime.fn_table, self.encoder)?;
        let mut preset_cfg = AlignedBuf::<16384>::zeroed();
        write_u32_le(&mut preset_cfg, 0, self.sv(VER_PRESET_CONFIG))?;
        write_u32_le(&mut preset_cfg, PRESET_CFG_BASE, self.sv(VER_CONFIG))?;
        let preset_fn: NvGetPresetCfgExFn = table_fn(&self.runtime.fn_table, FN_GET_PRESET_CFG_EX)?;
        // SAFETY: `preset_cfg` matches `NV_ENC_PRESET_CONFIG` v5 / `NV_ENC_CONFIG` v9 ABI.
        let rc = unsafe {
            preset_fn(
                self.encoder,
                H264_CODEC_GUID,
                preset_guid,
                NV_ENC_TUNING_LOW_LATENCY,
                preset_cfg.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(self.refused("NvEncGetEncodePresetConfigEx", rc));
        }
        Ok((preset_cfg, preset_guid))
    }

    fn init_encoder(&mut self, preset_cfg: &[u8], preset_guid: Guid) -> Result<(), String> {
        let mut init_buf = AlignedBuf::<4096>::zeroed();
        write_u32_le(&mut init_buf, 0, self.sv(VER_INITIALIZE_PARAMS))?;
        write_bytes(&mut init_buf, 4, &H264_CODEC_GUID.bytes)?;
        write_bytes(&mut init_buf, 20, &preset_guid.bytes)?;
        write_u32_le(&mut init_buf, 36, self.width)?;
        write_u32_le(&mut init_buf, 40, self.height)?;
        write_u32_le(&mut init_buf, 44, self.width)?;
        write_u32_le(&mut init_buf, 48, self.height)?;
        write_u32_le(&mut init_buf, 52, self.fps)?;
        write_u32_le(&mut init_buf, 56, 1)?;
        write_u32_le(&mut init_buf, 64, 1)?;
        let cfg_addr = preset_cfg.as_ptr().wrapping_add(PRESET_CFG_BASE).addr();
        write_u64_le(&mut init_buf, 88, u64::try_from(cfg_addr).unwrap_or(0))?;
        write_u32_le(&mut init_buf, 96, self.width)?;
        write_u32_le(&mut init_buf, 100, self.height)?;
        write_u32_le(&mut init_buf, INIT_TUNING_INFO, NV_ENC_TUNING_LOW_LATENCY)?;

        let init_fn: NvEncPtrParamFn = table_fn(&self.runtime.fn_table, FN_INITIALIZE_ENCODER)?;
        // SAFETY: `init_buf` stays pinned until `NvEncInitializeEncoder` completes; caller holds `session_lock`.
        let rc = unsafe { init_fn(self.encoder, init_buf.as_mut_ptr()) };
        if rc != 0 {
            return Err(self.refused(
                &format!("NvEncInitializeEncoder({}x{})", self.width, self.height),
                rc,
            ));
        }
        Ok(())
    }

    fn allocate_io_buffers(&mut self) -> Result<(), String> {
        let mut in_buf = AlignedBuf::<4096>::zeroed();
        write_u32_le(&mut in_buf, 0, self.sv(VER_CREATE_INPUT_BUFFER))?;
        write_u32_le(&mut in_buf, 4, self.width)?;
        write_u32_le(&mut in_buf, 8, self.height)?;
        write_u32_le(&mut in_buf, 12, NV_ENC_MEMORY_HEAP_SYSMEM_CACHED)?;
        write_u32_le(&mut in_buf, 16, self.buf_fmt)?;
        let create_in: NvEncPtrParamFn = table_fn(&self.runtime.fn_table, FN_CREATE_INPUT_BUF)?;
        // SAFETY: `in_buf` matches `NV_ENC_CREATE_INPUT_BUFFER` v2.
        let rc_in = unsafe { create_in(self.encoder, in_buf.as_mut_ptr()) };
        if rc_in != 0 {
            return Err(self.refused("NvEncCreateInputBuffer", rc_in));
        }
        let in_ptr_raw = read_u64_le(&in_buf, 24)?;
        self.input_buf = ptr::with_exposed_provenance_mut(usize::try_from(in_ptr_raw).unwrap_or(0));

        if self.input_buf.is_null() {
            return Err("NVENC returned null input buffer".to_owned());
        }
        let mut bs_buf = AlignedBuf::<4096>::zeroed();
        write_u32_le(&mut bs_buf, 0, self.sv(VER_CREATE_BITSTREAM_BUFFER))?;
        let create_bs: NvEncPtrParamFn = table_fn(&self.runtime.fn_table, FN_CREATE_BS_BUF)?;
        // SAFETY: `bs_buf` matches `NV_ENC_CREATE_BITSTREAM_BUFFER` v1.
        let rc_bs = unsafe { create_bs(self.encoder, bs_buf.as_mut_ptr()) };
        if rc_bs != 0 {
            return Err(self.refused("NvEncCreateBitstreamBuffer", rc_bs));
        }
        let bs_ptr_raw = read_u64_le(&bs_buf, 16)?;
        self.bs_buf = ptr::with_exposed_provenance_mut(usize::try_from(bs_ptr_raw).unwrap_or(0));
        if self.bs_buf.is_null() {
            return Err("NVENC returned null bitstream buffer".to_owned());
        }
        Ok(())
    }

    /// Encode one `RawFrame` into Annex B `H.264` bytes via `NVENC`.
    ///
    /// # Errors
    /// Returns an error if geometry changed, locking fails, or `NvEncEncodePicture` errors.
    pub fn encode_frame(&mut self, frame: &RawFrame, force_idr: bool) -> Result<Vec<u8>, String> {
        self.encode_frame_view(frame.as_view(), force_idr)
    }

    /// Borrowed-view variant of [`Self::encode_frame`].
    ///
    /// # Errors
    /// Returns an error if geometry changed, locking fails, or `NvEncEncodePicture` errors.
    pub fn encode_frame_view(
        &mut self,
        frame: FrameView<'_>,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        validate_raw_frame(frame)?;
        if frame.width != self.width || frame.height != self.height {
            return Err(format!(
                "NVENC geometry changed from {}x{} to {}x{}",
                self.width, self.height, frame.width, frame.height
            ));
        }
        // Shared read lock allows parallel streams to encode simultaneously without contending
        // with each other, while preventing races with session open/init/destroy write locks.
        let _guard = self
            .runtime
            .session_lock
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ctx = CudaCtxGuard::enter(self.runtime, self.cu_ctx.handle())?;
        let pitch = self.upload_frame_to_input(frame)?;
        let is_idr = force_idr || self.frame_idx == 0;
        let mut pic = AlignedBuf::<4096>::zeroed();
        write_u32_le(&mut pic, 0, self.sv(VER_PIC_PARAMS))?;
        write_u32_le(&mut pic, 4, self.width)?;
        write_u32_le(&mut pic, 8, self.height)?;
        write_u32_le(&mut pic, 12, pitch)?;
        write_u32_le(
            &mut pic,
            16,
            if is_idr { NV_ENC_PIC_FLAG_FORCEIDR } else { 0 },
        )?;
        write_u32_le(&mut pic, 20, self.frame_idx)?;
        write_u64_le(
            &mut pic,
            40,
            u64::try_from(self.input_buf.addr()).unwrap_or(0),
        )?;
        write_u64_le(&mut pic, 48, u64::try_from(self.bs_buf.addr()).unwrap_or(0))?;
        write_u32_le(&mut pic, 64, self.buf_fmt)?;
        write_u32_le(&mut pic, 68, NV_ENC_PIC_STRUCT_FRAME)?;
        write_u32_le(
            &mut pic,
            72,
            if is_idr {
                NV_ENC_PIC_TYPE_IDR
            } else {
                NV_ENC_PIC_TYPE_P
            },
        )?;

        let enc_fn: NvEncPtrParamFn = table_fn(&self.runtime.fn_table, FN_ENCODE_PICTURE)?;
        // SAFETY: Input and bitstream buffers remain allocated and unlocked for `NvEncEncodePicture`.
        let rc = unsafe { enc_fn(self.encoder, pic.as_mut_ptr()) };
        if rc != 0 {
            return Err(self.refused("NvEncEncodePicture", rc));
        }
        self.frame_idx = self.frame_idx.wrapping_add(1);
        self.read_locked_bitstream()
    }

    fn upload_frame_to_input(&mut self, frame: FrameView<'_>) -> Result<u32, String> {
        let mut req_buf = AlignedBuf::<4096>::zeroed();
        write_u32_le(&mut req_buf, 0, self.sv(VER_LOCK_INPUT_BUFFER))?;
        write_u64_le(
            &mut req_buf,
            8,
            u64::try_from(self.input_buf.addr()).unwrap_or(0),
        )?;
        let lock_fn: NvEncPtrParamFn = table_fn(&self.runtime.fn_table, FN_LOCK_INPUT_BUF)?;
        // SAFETY: `self.input_buf` is valid and currently unlocked.
        let rc = unsafe { lock_fn(self.encoder, req_buf.as_mut_ptr()) };
        if rc != 0 {
            return Err(self.refused("NvEncLockInputBuffer", rc));
        }
        let data_addr = usize::try_from(read_u64_le(&req_buf, 16)?).unwrap_or(0);
        let pitch = read_u32_le(&req_buf, 24)?;
        let copy_res = copy_pixels_into_nvenc(frame, data_addr, pitch);
        let unlock_fn: NvEncHandleParamFn = table_fn(&self.runtime.fn_table, FN_UNLOCK_INPUT_BUF)?;
        // SAFETY: Unlock input buffer even if row copy failed.
        let rc_ul = unsafe { unlock_fn(self.encoder, self.input_buf) };
        copy_res?;
        if rc_ul != 0 {
            return Err(format!("NvEncUnlockInputBuffer failed ({rc_ul})"));
        }
        Ok(pitch)
    }

    fn read_locked_bitstream(&mut self) -> Result<Vec<u8>, String> {
        let mut lb = AlignedBuf::<4096>::zeroed();
        write_u32_le(&mut lb, 0, self.sv(VER_LOCK_BITSTREAM))?;
        write_u64_le(&mut lb, 8, u64::try_from(self.bs_buf.addr()).unwrap_or(0))?;
        let lock_fn: NvEncPtrParamFn = table_fn(&self.runtime.fn_table, FN_LOCK_BITSTREAM)?;
        // SAFETY: `self.bs_buf` holds encoded output after synchronous `NvEncEncodePicture`.
        let rc = unsafe { lock_fn(self.encoder, lb.as_mut_ptr()) };
        if rc != 0 {
            return Err(self.refused("NvEncLockBitstream", rc));
        }
        let size = usize::try_from(read_u32_le(&lb, 36)?).unwrap_or(0);
        let ptr_addr = usize::try_from(read_u64_le(&lb, 56)?).unwrap_or(0);
        let bytes = if ptr_addr == 0 || size == 0 {
            Err("NVENC locked bitstream is empty".to_owned())
        } else if size > MAX_BITSTREAM_BYTES {
            Err(format!(
                "NVENC locked bitstream size {size} exceeds {MAX_BITSTREAM_BYTES}"
            ))
        } else {
            let p: *const u8 = ptr::with_exposed_provenance(ptr_addr);
            // SAFETY: `NvEncLockBitstream` keeps `bitstreamBufferPtr` valid until unlock.
            Ok(unsafe { std::slice::from_raw_parts(p, size) }.to_vec())
        };
        let unlock_fn: NvEncHandleParamFn = table_fn(&self.runtime.fn_table, FN_UNLOCK_BITSTREAM)?;
        // SAFETY: Always release bitstream lock before returning.
        let rc_ul = unsafe { unlock_fn(self.encoder, self.bs_buf) };
        let out = bytes?;
        if rc_ul != 0 {
            return Err(format!("NvEncUnlockBitstream failed ({rc_ul})"));
        }
        Ok(out)
    }

    /// The version word for a structure: one of the `VER_` constants plus the driver's API version.
    const fn sv(&self, version: u32) -> u32 {
        self.runtime.api_maj | (self.runtime.api_min << 24) | version
    }

    /// Describe a refused call with the driver's own explanation when it gives one.
    fn refused(&self, call: &str, rc: c_int) -> String {
        let text = table_fn::<NvLastErrorFn>(&self.runtime.fn_table, FN_GET_LAST_ERROR)
            .ok()
            .filter(|_| !self.encoder.is_null())
            .and_then(|last_error| {
                // SAFETY: `self.encoder` is an open session and the driver owns the string.
                let text = unsafe { last_error(self.encoder) };
                if text.is_null() {
                    return None;
                }
                // SAFETY: Non-null, NUL-terminated and valid until the next call on this session.
                let text = unsafe { CStr::from_ptr(text) };
                Some(text.to_string_lossy().into_owned())
            })
            .filter(|text| !text.trim().is_empty());
        match text {
            Some(text) => format!("{call} failed ({rc}): {}", text.trim()),
            None => format!("{call} failed ({rc})"),
        }
    }

    fn flush_eos(&self) {
        if !self.initialized || self.encoder.is_null() {
            return;
        }
        let Ok(enc_fn) = table_fn::<NvEncPtrParamFn>(&self.runtime.fn_table, FN_ENCODE_PICTURE)
        else {
            return;
        };
        let mut eos = AlignedBuf::<4096>::zeroed();
        if write_u32_le(&mut eos, 0, self.sv(VER_PIC_PARAMS)).is_err()
            || write_u32_le(&mut eos, 16, NV_ENC_PIC_FLAG_EOS).is_err()
        {
            return;
        }
        // SAFETY: `eos` matches `NV_ENC_PIC_PARAMS` v7 with `NV_ENC_PIC_FLAG_EOS` on live `self.encoder`.
        let _rc = unsafe { enc_fn(self.encoder, eos.as_mut_ptr()) };
    }
}

impl Drop for NvencH264Encoder {
    fn drop(&mut self) {
        let _guard = self
            .runtime
            .session_lock
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.encoder.is_null()
            && let Ok(_ctx) = CudaCtxGuard::enter(self.runtime, self.cu_ctx.handle())
        {
            self.destroy_nvenc_resources();
        }
        if let CudaContext::Owned(ctx) = self.cu_ctx {
            // SAFETY: Probe or failed first session. No other session can use this context.
            let _rc = unsafe { (self.runtime.cu_ctx_destroy)(ctx) };
        }
    }
}

impl NvencH264Encoder {
    fn destroy_nvenc_resources(&mut self) {
        if self.initialized && self.frame_idx > 0 {
            self.flush_eos();
        }
        if !self.input_buf.is_null()
            && !self.encoder.is_null()
            && let Ok(f) =
                table_fn::<NvEncHandleParamFn>(&self.runtime.fn_table, FN_DESTROY_INPUT_BUF)
        {
            // SAFETY: Destroy NVENC input buffer before encoder teardown.
            unsafe {
                let _rc = f(self.encoder, self.input_buf);
            }
            self.input_buf = ptr::null_mut();
        }
        if !self.bs_buf.is_null()
            && !self.encoder.is_null()
            && let Ok(f) = table_fn::<NvEncHandleParamFn>(&self.runtime.fn_table, FN_DESTROY_BS_BUF)
        {
            // SAFETY: Destroy NVENC bitstream buffer before encoder teardown.
            unsafe {
                let _rc = f(self.encoder, self.bs_buf);
            }
            self.bs_buf = ptr::null_mut();
        }
        if !self.encoder.is_null()
            && let Ok(f) = table_fn::<NvEncDestroyFn>(&self.runtime.fn_table, FN_DESTROY_ENCODER)
        {
            // SAFETY: The session is exclusively locked and its CUDA context is current.
            unsafe {
                let _rc = f(self.encoder);
            }
            self.encoder = ptr::null_mut();
        }
    }
}

/// Low-latency GOP / rate-control targets applied on top of the driver preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RateControlPlan {
    gop_length: u32,
    bitrate: u32,
    vbv_size: u32,
}

impl RateControlPlan {
    /// Two-second GOP, CBR at ~0.07 bits/pixel/frame (clamped), and a two-frame VBV.
    fn for_stream(width: u32, height: u32, fps: u32) -> Self {
        let fps = fps.max(1);
        let pixel_rate = u64::from(width)
            .saturating_mul(u64::from(height))
            .saturating_mul(u64::from(fps));
        let bitrate = (pixel_rate.saturating_mul(7) / 100).clamp(MIN_BITRATE, MAX_BITRATE);
        let vbv = (bitrate / u64::from(fps)).saturating_mul(VBV_FRAMES);
        Self {
            gop_length: fps.saturating_mul(2).max(1),
            bitrate: u32::try_from(bitrate).unwrap_or(u32::MAX),
            vbv_size: u32::try_from(vbv).unwrap_or(u32::MAX),
        }
    }
}

/// Overwrite GOP, IPPP, CBR/VBV, `idrPeriod`, and `repeatSPSPPS` inside a preset `NV_ENC_CONFIG`.
///
/// Refuses to write when the driver preset does not match the verified v9 layout.
fn apply_low_latency_config(preset_cfg: &mut [u8], plan: &RateControlPlan) -> Result<(), String> {
    let gop = read_u32_le(preset_cfg, CFG_GOP_LENGTH)?;
    let idr = read_u32_le(preset_cfg, H264_IDR_PERIOD)?;
    let interval_p = read_u32_le(preset_cfg, CFG_FRAME_INTERVAL_P)?;
    if gop != idr || !(1..=4).contains(&interval_p) {
        return Err(format!(
            "NV_ENC_CONFIG layout mismatch (gopLength={gop} idrPeriod={idr} frameIntervalP={interval_p})"
        ));
    }
    write_u32_le(preset_cfg, CFG_GOP_LENGTH, plan.gop_length)?;
    write_u32_le(preset_cfg, CFG_FRAME_INTERVAL_P, 1)?;
    write_u32_le(preset_cfg, RC_MODE, NV_ENC_PARAMS_RC_CBR)?;
    write_u32_le(preset_cfg, RC_AVERAGE_BITRATE, plan.bitrate)?;
    write_u32_le(preset_cfg, RC_MAX_BITRATE, plan.bitrate)?;
    write_u32_le(preset_cfg, RC_VBV_BUFFER_SIZE, plan.vbv_size)?;
    write_u32_le(preset_cfg, RC_VBV_INITIAL_DELAY, plan.vbv_size)?;
    write_u32_le(preset_cfg, H264_IDR_PERIOD, plan.gop_length)?;
    let flags = read_u32_le(preset_cfg, H264_FLAGS)?;
    write_u32_le(preset_cfg, H264_FLAGS, flags | H264_FLAG_REPEAT_SPSPPS)
}

fn copy_pixels_into_nvenc(
    frame: FrameView<'_>,
    data_addr: usize,
    pitch: u32,
) -> Result<(), String> {
    if data_addr == 0 {
        return Err("NvEncLockInputBuffer returned null bufferDataPtr".to_owned());
    }
    let w = usize::try_from(frame.width).map_err(|_| "width overflow".to_owned())?;
    let h = usize::try_from(frame.height).map_err(|_| "height overflow".to_owned())?;
    let src_stride = usize::try_from(frame.bytes_per_row).unwrap_or(0);
    let dst_pitch = usize::try_from(pitch).unwrap_or(0);
    let row_bytes = w.saturating_mul(4);
    if dst_pitch < row_bytes {
        return Err(format!("NVENC pitch {dst_pitch} < row {row_bytes}"));
    }
    let dst_len = dst_pitch
        .checked_mul(h)
        .ok_or_else(|| "NVENC surface byte size overflow".to_owned())?;
    let dst_base: *mut u8 = ptr::with_exposed_provenance_mut(data_addr);
    // SAFETY: `NvEncLockInputBuffer` grants write access to `dst_pitch * h` bytes.
    let dst = unsafe { std::slice::from_raw_parts_mut(dst_base, dst_len) };
    let swizzle_rgba = frame.pixel_format == XSIM_FRAME_RGBA;
    for y in 0..h {
        let s_off = y.saturating_mul(src_stride);
        let d_off = y.saturating_mul(dst_pitch);
        let src_row = frame
            .pixels
            .get(s_off..s_off.saturating_add(row_bytes))
            .ok_or_else(|| "source row out of bounds".to_owned())?;
        let dst_row = dst
            .get_mut(d_off..d_off.saturating_add(row_bytes))
            .ok_or_else(|| "NVENC dst row out of bounds".to_owned())?;
        if swizzle_rgba {
            for (&[r, g, b, a], out_px) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                out_px.copy_from_slice(&[b, g, r, a]);
            }
        } else {
            dst_row.copy_from_slice(src_row);
        }
    }
    Ok(())
}

fn init_cuda_device(
    cuda_lib: &Library,
) -> Result<
    (
        c_int,
        CuCtxCreateFn,
        CuCtxPushCurrentFn,
        CuCtxPopCurrentFn,
        CuCtxDestroyFn,
    ),
    String,
> {
    // SAFETY: CuInitFn matches cuInit(unsigned int). The driver is borrowed through this call.
    let cu_init: CuInitFn = unsafe { super::load_sym(cuda_lib, b"cuInit\0")? };
    // SAFETY: CuDeviceGetFn takes a device output and ordinal while cuda_lib is borrowed.
    let cu_dev_get: CuDeviceGetFn = unsafe { super::load_sym(cuda_lib, b"cuDeviceGet\0")? };
    // SAFETY: The v2 create ABI takes a context output, flags and device. NvencRuntime owns cuda_lib.
    let cu_ctx_create: CuCtxCreateFn = unsafe { super::load_sym(cuda_lib, b"cuCtxCreate_v2\0")? };
    // SAFETY: The v2 push ABI takes a context handle. NvencRuntime retains the driver for all calls.
    let cu_ctx_push: CuCtxPushCurrentFn =
        unsafe { super::load_sym(cuda_lib, b"cuCtxPushCurrent_v2\0")? };
    // SAFETY: The v2 pop ABI takes a context output. NvencRuntime retains the driver for all calls.
    let cu_ctx_pop: CuCtxPopCurrentFn =
        unsafe { super::load_sym(cuda_lib, b"cuCtxPopCurrent_v2\0")? };
    // SAFETY: The v2 destroy ABI takes a context handle. NvencRuntime outlives all contexts.
    let cu_ctx_destroy: CuCtxDestroyFn =
        unsafe { super::load_sym(cuda_lib, b"cuCtxDestroy_v2\0")? };

    // SAFETY: `cuInit(0)` initializes CUDA driver API idempotently.
    let rc_init = unsafe { cu_init(0) };
    if rc_init != 0 {
        return Err(format!("cuInit failed ({rc_init})"));
    }
    let mut dev: c_int = 0;
    // SAFETY: Retrieve CUDA ordinal 0 handle into stack `dev`.
    let rc_dev = unsafe { cu_dev_get(&raw mut dev, 0) };
    if rc_dev != 0 {
        return Err(format!("cuDeviceGet(0) failed ({rc_dev})"));
    }
    Ok((dev, cu_ctx_create, cu_ctx_push, cu_ctx_pop, cu_ctx_destroy))
}

fn create_nvenc_fn_table(nvenc_lib: &Library) -> Result<(u32, u32, Vec<u64>), String> {
    // SAFETY: The C API writes a u32 version and returns status while nvenc_lib is borrowed.
    let max_ver_fn: NvMaxVerFn =
        unsafe { super::load_sym(nvenc_lib, b"NvEncodeAPIGetMaxSupportedVersion\0")? };
    // SAFETY: The C API fills a function table and returns status. NvencRuntime owns both
    // the table and nvenc_lib so the driver remains loaded for every table call.
    let create_inst: NvCreateInstFn =
        unsafe { super::load_sym(nvenc_lib, b"NvEncodeAPICreateInstance\0")? };
    let mut max_v: u32 = 0;
    // SAFETY: Writes packed NVENC max `(major << 4) | minor` version into `max_v`.
    let rc_ver = unsafe { max_ver_fn(&raw mut max_v) };
    if rc_ver != 0 {
        return Err(format!(
            "NvEncodeAPIGetMaxSupportedVersion failed ({rc_ver})"
        ));
    }
    let max_maj = max_v >> 4;
    let max_min = max_v & 0xf;
    if max_maj < NVENC_ABI_MAJOR {
        return Err(format!(
            "NVENC driver API {max_maj}.{max_min} is older than required {NVENC_ABI_MAJOR}.{NVENC_ABI_MINOR}"
        ));
    }
    let api_maj = NVENC_ABI_MAJOR;
    let api_min = NVENC_ABI_MINOR;
    let list_ver = api_maj | (api_min << 24) | (2 << 16) | (0x7 << 28);
    let mut table = vec![0_u64; NVENC_FN_TABLE_WORDS];
    if let Some(head) = table.first_mut() {
        *head = u64::from(list_ver);
    }
    // SAFETY: `table` matches `NV_ENCODE_API_FUNCTION_LIST` v2 size and alignment.
    let rc_inst = unsafe { create_inst(table.as_mut_ptr()) };
    if rc_inst != 0 {
        return Err(format!("NvEncodeAPICreateInstance failed ({rc_inst})"));
    }
    validate_slots(&table)?;
    Ok((api_maj, api_min, table))
}

// Validate the complete lifecycle before acquiring even the first driver handle.
fn validate_slots(table: &[u64]) -> Result<(), String> {
    for slot in [
        FN_OPEN_SESSION_EX,
        FN_GET_ENCODE_GUIDS,
        FN_GET_PRESET_GUIDS,
        FN_GET_PRESET_CFG_EX,
        FN_INITIALIZE_ENCODER,
        FN_CREATE_INPUT_BUF,
        FN_DESTROY_INPUT_BUF,
        FN_CREATE_BS_BUF,
        FN_DESTROY_BS_BUF,
        FN_ENCODE_PICTURE,
        FN_LOCK_BITSTREAM,
        FN_UNLOCK_BITSTREAM,
        FN_LOCK_INPUT_BUF,
        FN_UNLOCK_INPUT_BUF,
        FN_DESTROY_ENCODER,
    ] {
        if table.get(slot).copied().unwrap_or(0) == 0 {
            return Err(format!("NVENC missing required function at slot {slot}"));
        }
    }
    Ok(())
}

fn open_nvenc_session(
    table: &[u64],
    cu_ctx: *mut c_void,
    api_maj: u32,
    api_min: u32,
) -> Result<*mut c_void, String> {
    let open_fn: NvOpenSessionExFn = table_fn(table, FN_OPEN_SESSION_EX)?;
    let mut params = AlignedBuf::<4096>::zeroed();
    let ver = api_maj | (api_min << 24) | VER_OPEN_SESSION;
    write_u32_le(&mut params, 0, ver)?;
    write_u32_le(&mut params, 4, NV_ENC_DEVICE_TYPE_CUDA)?;
    write_u64_le(&mut params, 8, u64::try_from(cu_ctx.addr()).unwrap_or(0))?;
    write_u32_le(&mut params, 24, api_maj | (api_min << 24))?;
    let mut enc: *mut c_void = ptr::null_mut();
    // SAFETY: `params` matches `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS` v1 with live `CUcontext`.
    let rc = unsafe { open_fn(params.as_mut_ptr(), &raw mut enc) };
    if rc != 0 || enc.is_null() {
        return Err(format!("NvEncOpenEncodeSessionEx failed ({rc})"));
    }
    Ok(enc)
}

fn select_h264_preset(table: &[u64], encoder: *mut c_void) -> Result<Guid, String> {
    let guid_query_fn: NvGetGuidsFn = table_fn(table, FN_GET_ENCODE_GUIDS)?;
    let mut guids = AlignedBuf::<64>::zeroed();
    let mut guid_count: u32 = 0;
    // SAFETY: Query up to 4 supported codec GUIDs into stack buffer.
    let rc_g = unsafe { guid_query_fn(encoder, guids.as_mut_ptr(), 4, &raw mut guid_count) };
    if rc_g != 0
        || !(0..usize::try_from(guid_count).unwrap_or(0).min(4))
            .any(|i| guids.get(i * 16..(i + 1) * 16) == Some(&H264_CODEC_GUID.bytes))
    {
        return Err("NVENC device does not report H.264 encode GUID".to_owned());
    }

    let preset_query_fn: NvGetPresetsFn = table_fn(table, FN_GET_PRESET_GUIDS)?;
    let mut presets = AlignedBuf::<512>::zeroed();
    let mut preset_count: u32 = 0;
    // SAFETY: Query up to 32 preset GUIDs for `H264_CODEC_GUID`.
    let rc_p = unsafe {
        preset_query_fn(
            encoder,
            H264_CODEC_GUID,
            presets.as_mut_ptr(),
            32,
            &raw mut preset_count,
        )
    };
    if rc_p != 0 || preset_count == 0 {
        return Err(format!("NvEncGetEncodePresetGUIDs failed ({rc_p})"));
    }
    let slice = presets
        .get(..16)
        .ok_or_else(|| "missing first preset GUID".to_owned())?;
    let mut out = [0_u8; 16];
    out.copy_from_slice(slice);
    Ok(Guid { bytes: out })
}

fn load_lib(candidates: &[&str], err_label: &str) -> Result<Library, String> {
    for candidate in candidates {
        // SAFETY: Standard system shared library `dlopen` lookup by SONAME.
        if let Ok(lib) = unsafe { Library::new(candidate) } {
            return Ok(lib);
        }
    }
    Err(format!("{err_label} not found"))
}

fn table_fn<F: Copy>(table: &[u64], slot: usize) -> Result<F, String> {
    const {
        assert!(size_of::<F>() == size_of::<u64>());
    }
    let raw = *table
        .get(slot)
        .ok_or_else(|| format!("NVENC slot {slot} out of bounds"))?;
    if raw == 0 {
        return Err(format!("NVENC slot {slot} is null"));
    }
    let ptr_val: *const c_void = ptr::with_exposed_provenance(usize::try_from(raw).unwrap_or(0));
    // SAFETY: `NV_ENCODE_API_FUNCTION_LIST` slot matches verified C ABI function type `F`.
    let typed = unsafe { ptr::read((&raw const ptr_val).cast::<F>()) };
    Ok(typed)
}

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) -> Result<(), String> {
    let slot = buf
        .get_mut(off..off.saturating_add(4))
        .ok_or_else(|| format!("u32 write out of bounds at {off}"))?;
    slot.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

fn write_u64_le(buf: &mut [u8], off: usize, val: u64) -> Result<(), String> {
    let slot = buf
        .get_mut(off..off.saturating_add(8))
        .ok_or_else(|| format!("u64 write out of bounds at {off}"))?;
    slot.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

fn write_bytes(buf: &mut [u8], off: usize, src: &[u8]) -> Result<(), String> {
    let slot = buf
        .get_mut(off..off.saturating_add(src.len()))
        .ok_or_else(|| format!("byte write out of bounds at {off}"))?;
    slot.copy_from_slice(src);
    Ok(())
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, String> {
    let slot = buf
        .get(off..off.saturating_add(4))
        .ok_or_else(|| format!("u32 read out of bounds at {off}"))?;
    let arr: [u8; 4] = slot
        .try_into()
        .map_err(|_| "u32 slice mismatch".to_owned())?;
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, String> {
    let slot = buf
        .get(off..off.saturating_add(8))
        .ok_or_else(|| format!("u64 read out of bounds at {off}"))?;
    let arr: [u8; 8] = slot
        .try_into()
        .map_err(|_| "u64 slice mismatch".to_owned())?;
    Ok(u64::from_le_bytes(arr))
}

#[cfg(test)]
pub(crate) fn test_nvenc_guard() -> std::sync::MutexGuard<'static, ()> {
    static TEST_NVENC_GATE: Mutex<()> = Mutex::new(());
    TEST_NVENC_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Open an encoder for a test, or `None` where NVIDIA's encoder is absent or busy.
///
/// A driver that opens a session and then refuses our parameters is a defect, so that panics:
/// skipping there once hid an encoder that had stopped working entirely.
#[cfg(test)]
pub(crate) fn test_encoder(width: u32, height: u32, fps: u32) -> Option<NvencH264Encoder> {
    match NvencH264Encoder::try_new_with_fps(width, height, fps) {
        Ok(encoder) => Some(encoder),
        Err(err) => {
            let refused = [
                "NvEncGetEncodePresetConfigEx",
                "NvEncInitializeEncoder",
                "NvEncCreateInputBuffer",
                "NvEncCreateBitstreamBuffer",
            ];
            assert!(
                !refused.iter().any(|call| err.contains(call)),
                "the NVIDIA driver refused our encoder parameters: {err}"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;

    use super::*;
    use crate::frame_store::FrameTransport;
    use crate::ingest::XSIM_FRAME_BGRA;

    const REPLACED_STREAM_RUN: Duration = Duration::from_secs(15);
    const REPLACED_STREAM_OK: &str = "replacement kept encoding";

    fn solid_frame(w: u32, h: u32, pixel_format: u32, rgb: [u8; 3]) -> RawFrame {
        let px = if pixel_format == XSIM_FRAME_RGBA {
            [rgb[0], rgb[1], rgb[2], 255]
        } else {
            [rgb[2], rgb[1], rgb[0], 255]
        };
        let pixels: Vec<u8> = px
            .iter()
            .copied()
            .cycle()
            .take((w * h * 4) as usize)
            .collect();
        RawFrame {
            seq: 1,
            width: w,
            height: h,
            bytes_per_row: w * 4,
            pixel_format,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: Arc::from(pixels),
        }
    }

    fn ffmpeg_center_rgb(annexb: &[u8], w: usize, h: usize) -> Option<[u8; 3]> {
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "h264", "-i", "-", "-f", "rawvideo"])
            .args(["-pix_fmt", "rgb24", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        child.stdin.take()?.write_all(annexb).ok()?;
        let out = child.wait_with_output().ok()?;
        let off = ((h / 2) * w + w / 2) * 3;
        let px = out.stdout.get(off..off + 3)?;
        Some([px[0], px[1], px[2]])
    }

    fn ffmpeg_available() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn argb_buffer_format_is_8bit_a8r8g8b8() {
        assert_eq!(NV_ENC_BUFFER_FORMAT_ARGB, 0x0100_0000);
        assert_eq!(NV_ENC_PIC_FLAG_FORCEIDR, 0x2 | 0x4);
        assert_eq!(align_of::<AlignedBuf<4096>>(), 8);
    }

    #[test]
    fn solid_colors_round_trip_for_bgra_and_rgba() {
        let _nvenc_test = test_nvenc_guard();
        let (w, h) = (320_u32, 256_u32);
        let Some(mut enc) = test_encoder(w, h, DEFAULT_H264_FPS) else {
            return;
        };
        if !ffmpeg_available() {
            return;
        }
        let colors: [[u8; 3]; 4] = [[0, 0, 0], [255, 0, 0], [0, 255, 0], [0, 0, 255]];
        let mut encoded = Vec::new();
        for fmt in [XSIM_FRAME_BGRA, XSIM_FRAME_RGBA] {
            for want in colors {
                let frame = solid_frame(w, h, fmt, want);
                encoded.push((fmt, want, enc.encode_frame(&frame, true).unwrap()));
            }
        }
        drop(enc);
        for (fmt, want, annexb) in encoded {
            let got = ffmpeg_center_rgb(&annexb, w as usize, h as usize)
                .unwrap_or_else(|| panic!("ffmpeg decode failed fmt={fmt:#x}"));
            for (g, e) in got.iter().zip(want) {
                assert!(
                    g.abs_diff(e) <= 25,
                    "fmt={fmt:#x} want={want:?} got={got:?}"
                );
            }
        }
    }

    #[test]
    fn iphone_geometry_at_120_and_60_hz_opens_and_encodes() {
        let _nvenc_test = test_nvenc_guard();
        for fps in [120_u32, 60] {
            let Some(mut enc) = test_encoder(1170, 2532, fps) else {
                return;
            };
            assert!(enc.fps() == fps || enc.fps() == NVENC_FALLBACK_FPS);
            let frame = solid_frame(1170, 2532, XSIM_FRAME_BGRA, [0, 255, 0]);
            let annexb = enc.encode_frame(&frame, true).unwrap();
            assert!(annexb.starts_with(&[0, 0, 0, 1]) || annexb.starts_with(&[0, 0, 1]));
        }
    }

    #[test]
    fn concurrent_nvenc_sessions_encode_safely_across_threads() {
        let _nvenc_test = test_nvenc_guard();
        if test_encoder(320, 256, DEFAULT_H264_FPS).is_none() {
            return;
        }
        let handles: Vec<_> = (0..2)
            .map(|idx| {
                std::thread::spawn(move || {
                    let mut enc = NvencH264Encoder::try_new(320, 256).expect("open nvenc");
                    let rgb = if idx == 0 { [255, 0, 0] } else { [0, 0, 255] };
                    let frame = solid_frame(320, 256, XSIM_FRAME_BGRA, rgb);
                    for i in 0..4 {
                        let annexb = enc.encode_frame(&frame, i == 0).expect("encode frame");
                        assert!(
                            annexb.starts_with(&[0, 0, 0, 1]) || annexb.starts_with(&[0, 0, 1])
                        );
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("concurrent nvenc thread panicked");
        }
    }

    fn nal_types(annexb: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 3 < annexb.len() {
            if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
                out.push(annexb[i + 3] & 0x1f);
                i += 3;
            } else {
                i += 1;
            }
        }
        out
    }

    fn varied_frame(w: u32, h: u32, idx: u32) -> RawFrame {
        let shade = u8::try_from(idx.wrapping_mul(37) % 251).unwrap_or(0);
        solid_frame(w, h, XSIM_FRAME_BGRA, [shade, 255 - shade, shade / 2])
    }

    #[test]
    fn rate_control_plan_uses_two_second_gop_and_bounded_cbr() {
        let plan = RateControlPlan::for_stream(1170, 2532, 60);
        assert_eq!(plan.gop_length, 120);
        assert_eq!(u64::from(plan.bitrate), 1170_u64 * 2532 * 60 * 7 / 100);
        assert_eq!(u64::from(plan.vbv_size), u64::from(plan.bitrate) / 60 * 2);
        let tiny = RateControlPlan::for_stream(160, 64, 1);
        assert_eq!(tiny.gop_length, 2);
        assert_eq!(u64::from(tiny.bitrate), MIN_BITRATE);
        let huge = RateControlPlan::for_stream(8192, 8192, 240);
        assert_eq!(u64::from(huge.bitrate), MAX_BITRATE);
        assert_eq!(RateControlPlan::for_stream(64, 64, 0).gop_length, 2);
    }

    #[test]
    fn apply_low_latency_config_writes_verified_offsets_and_rejects_foreign_layout() {
        let plan = RateControlPlan::for_stream(1920, 1080, 60);
        let mut cfg = vec![0_u8; 4096];
        write_u32_le(&mut cfg, CFG_GOP_LENGTH, 30).unwrap();
        write_u32_le(&mut cfg, H264_IDR_PERIOD, 30).unwrap();
        write_u32_le(&mut cfg, CFG_FRAME_INTERVAL_P, 3).unwrap();
        write_u32_le(&mut cfg, H264_FLAGS, 0x1).unwrap();
        apply_low_latency_config(&mut cfg, &plan).unwrap();
        assert_eq!(read_u32_le(&cfg, CFG_GOP_LENGTH).unwrap(), 120);
        assert_eq!(read_u32_le(&cfg, H264_IDR_PERIOD).unwrap(), 120);
        assert_eq!(read_u32_le(&cfg, CFG_FRAME_INTERVAL_P).unwrap(), 1);
        assert_eq!(read_u32_le(&cfg, RC_MODE).unwrap(), NV_ENC_PARAMS_RC_CBR);
        assert_eq!(read_u32_le(&cfg, RC_AVERAGE_BITRATE).unwrap(), plan.bitrate);
        assert_eq!(read_u32_le(&cfg, RC_MAX_BITRATE).unwrap(), plan.bitrate);
        assert_eq!(
            read_u32_le(&cfg, RC_VBV_BUFFER_SIZE).unwrap(),
            plan.vbv_size
        );
        assert_eq!(
            read_u32_le(&cfg, H264_FLAGS).unwrap(),
            0x1 | H264_FLAG_REPEAT_SPSPPS
        );
        assert_eq!(
            (
                CFG_GOP_LENGTH,
                CFG_FRAME_INTERVAL_P,
                RC_MODE,
                RC_AVERAGE_BITRATE
            ),
            (28, 32, 52, 68)
        );
        assert_eq!((H264_FLAGS, H264_IDR_PERIOD), (176, 184));

        let mut foreign = vec![0_u8; 4096];
        write_u32_le(&mut foreign, CFG_GOP_LENGTH, 30).unwrap();
        write_u32_le(&mut foreign, H264_IDR_PERIOD, 7).unwrap();
        assert!(apply_low_latency_config(&mut foreign, &plan).is_err());
    }

    /// Values printed from NVIDIA's public `nvEncodeAPI.h` for API 13.0.
    #[test]
    fn structure_versions_match_the_public_header() {
        let api = NVENC_ABI_MAJOR | (NVENC_ABI_MINOR << 24);
        for (ours, header) in [
            (VER_OPEN_SESSION, 0x7001_000d_u32),
            (VER_PRESET_CONFIG, 0xf005_000d),
            (VER_CONFIG, 0xf009_000d),
            (VER_INITIALIZE_PARAMS, 0xf007_000d),
            (VER_CREATE_INPUT_BUFFER, 0x7002_000d),
            (VER_CREATE_BITSTREAM_BUFFER, 0x7001_000d),
            (VER_LOCK_INPUT_BUFFER, 0x7001_000d),
            (VER_PIC_PARAMS, 0xf007_000d),
            (VER_LOCK_BITSTREAM, 0xf002_000d),
        ] {
            assert_eq!(ours | api, header, "{ours:#x}");
        }
    }

    #[test]
    fn live_preset_config_matches_verified_v9_layout() {
        let _nvenc_test = test_nvenc_guard();
        let Some(enc) = test_encoder(320, 256, DEFAULT_H264_FPS) else {
            return;
        };
        let (cfg, _guid) = enc.query_preset_config().unwrap();
        assert_eq!(
            read_u32_le(&cfg, PRESET_CFG_BASE).unwrap(),
            enc.sv(VER_CONFIG)
        );
        let gop = read_u32_le(&cfg, CFG_GOP_LENGTH).unwrap();
        assert!(gop >= 1);
        assert_eq!(read_u32_le(&cfg, H264_IDR_PERIOD).unwrap(), gop);
        assert!((1..=4).contains(&read_u32_le(&cfg, CFG_FRAME_INTERVAL_P).unwrap()));
        assert!(read_u32_le(&cfg, RC_MODE).unwrap() <= NV_ENC_PARAMS_RC_CBR);
        let mut patched = cfg;
        let plan = RateControlPlan::for_stream(320, 256, 60);
        apply_low_latency_config(&mut patched, &plan).unwrap();
        assert_eq!(read_u32_le(&patched, CFG_GOP_LENGTH).unwrap(), 120);
    }

    #[test]
    fn periodic_idr_repeats_sps_pps_and_forced_idr_is_honoured() {
        let _nvenc_test = test_nvenc_guard();
        let (w, h) = (320_u32, 256_u32);
        let Some(mut enc) = test_encoder(w, h, 4) else {
            return;
        };
        if enc.fps() != 4 {
            return;
        }
        let mut idr_frames = Vec::new();
        for i in 0..20_u32 {
            let annexb = enc.encode_frame(&varied_frame(w, h, i), i == 11).unwrap();
            let types = nal_types(&annexb);
            if types.contains(&5) {
                idr_frames.push(i);
                assert!(
                    types.contains(&7) && types.contains(&8),
                    "frame {i}: {types:?}"
                );
            } else {
                assert!(types.contains(&1), "frame {i}: {types:?}");
                assert!(!types.contains(&7), "frame {i}: {types:?}");
            }
        }
        // gopLength = 2 * fps = 8: first frame, forced frame 11, and periodic IDRs in between.
        assert_eq!(idr_frames.first(), Some(&0));
        assert!(
            idr_frames.contains(&8),
            "periodic IDR missing: {idr_frames:?}"
        );
        assert!(
            idr_frames.contains(&11),
            "forced IDR missing: {idr_frames:?}"
        );
        assert!(
            idr_frames.windows(2).all(|p| p[1] - p[0] <= 8),
            "{idr_frames:?}"
        );
    }

    /// Runs in the child of `closing_the_oldest_session_leaves_the_others_running`.
    #[test]
    #[ignore = "started by closing_the_oldest_session_leaves_the_others_running"]
    fn replaced_stream_child() {
        let (w, h) = (640_u32, 360_u32);
        let mut oldest = NvencH264Encoder::try_new(w, h).expect("open the first stream");
        let mut newest = NvencH264Encoder::try_new(w, h).expect("open its replacement");
        assert_eq!(oldest.cu_ctx.handle(), newest.cu_ctx.handle());
        oldest
            .encode_frame(&varied_frame(w, h, 0), true)
            .expect("encode on the first stream");
        drop(oldest);
        let end = Instant::now() + REPLACED_STREAM_RUN;
        let mut idx = 0_u32;
        while Instant::now() < end {
            let annexb = newest
                .encode_frame(&varied_frame(w, h, idx), idx == 0)
                .expect("encode on the replacement");
            assert!(nal_types(&annexb).iter().any(|t| matches!(t, 1 | 5)));
            idx = idx.wrapping_add(1);
            std::thread::sleep(Duration::from_millis(16));
        }
        println!("{REPLACED_STREAM_OK}");
    }

    /// A viewer opens its new stream before it closes the old one. The driver's worker thread
    /// used the memory of the process's first session after that session was gone, which ended
    /// the process, so the order is tried in a child. The allocator settings are those of a real
    /// simulator; they return the freed memory early enough to make the fault certain.
    #[test]
    fn closing_the_oldest_session_leaves_the_others_running() {
        let _nvenc_test = test_nvenc_guard();
        if test_encoder(320, 256, DEFAULT_H264_FPS).is_none() {
            return;
        }
        let output = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--ignored", "--exact", "--nocapture"])
            .arg("codec_ffi::nvenc::tests::replaced_stream_child")
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_MMAP_THRESHOLD_", "131072")
            .output()
            .expect("run the child");
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains(REPLACED_STREAM_OK),
            "the process ended after its first NVENC session closed: {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn two_parallel_sessions_encode_without_global_lock_contention() {
        let _nvenc_test = test_nvenc_guard();
        let (w, h) = (640_u32, 360_u32);
        if test_encoder(w, h, DEFAULT_H264_FPS).is_none() {
            return;
        }
        let encoders = [
            NvencH264Encoder::try_new_with_fps(w, h, 30).expect("open a"),
            NvencH264Encoder::try_new_with_fps(w, h, 30).expect("open b"),
        ];
        // Both sessions enter steady-state encoding simultaneously under shared read locks.
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = encoders
            .into_iter()
            .enumerate()
            .map(|(idx, mut enc)| {
                let start = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    start.wait();
                    for i in 0..45_u32 {
                        let frame = varied_frame(w, h, i + u32::try_from(idx).unwrap_or(0) * 100);
                        let annexb = enc.encode_frame(&frame, i % 15 == 0).expect("encode");
                        assert!(nal_types(&annexb).iter().any(|t| matches!(t, 1 | 5)));
                    }
                    enc
                })
            })
            .collect();
        let finished: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("parallel nvenc session panicked"))
            .collect();
        drop(finished);
    }

    #[test]
    fn missing_probe_or_incomplete_driver_table_fails_before_open() {
        assert!(run_isolated_probe(None).is_err());
        let mut table = vec![1_u64; NVENC_FN_TABLE_WORDS];
        assert!(validate_slots(&table).is_ok());
        for slot in [
            FN_DESTROY_ENCODER,
            FN_UNLOCK_INPUT_BUF,
            FN_UNLOCK_BITSTREAM,
            FN_DESTROY_BS_BUF,
            FN_DESTROY_INPUT_BUF,
        ] {
            table[slot] = 0;
            assert!(validate_slots(&table).is_err());
            table[slot] = 1;
        }
        assert!(validate_slots(&[]).is_err());
    }

    #[test]
    fn isolated_probe_rejects_segfault_nonzero_timeout_and_missing_marker() {
        let mut segv = Command::new("sh");
        segv.args(["-c", "ulimit -c 0; kill -SEGV $$"]);
        let segv_err = run_nvenc_probe_command(&mut segv, Duration::from_secs(2)).unwrap_err();
        assert!(segv_err.contains("signal"), "{segv_err}");

        let mut bad_out = Command::new("sh");
        bad_out.args(["-c", "echo unrelated"]);
        let out_err = run_nvenc_probe_command(&mut bad_out, Duration::from_secs(2)).unwrap_err();
        assert!(out_err.contains("unexpected output"), "{out_err}");

        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 2"]);
        let slow_err = run_nvenc_probe_command(&mut slow, Duration::from_millis(40)).unwrap_err();
        assert!(slow_err.contains("timed out"), "{slow_err}");

        let mut ok = Command::new("sh");
        ok.args(["-c", "echo 'XSIM_NVENC_PROBE_OK api=13.0 bytes=128'"]);
        assert!(run_nvenc_probe_command(&mut ok, Duration::from_secs(2)).is_ok());
    }
}
