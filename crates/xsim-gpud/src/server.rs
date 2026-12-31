//! Unix-domain socket daemon loop and `XMV1` RPC dispatcher for `xsim-gpud`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::backend::{
    ClientQuotaDelta, DeferredReleases, MAX_LOCKED_OP_RETRIES, PipelineFinisher,
    PreparedComputePipeline, PreparedReplaceRegion, PreparedSubmit, PresentedSurfaceRegistry,
    ProcessHandle, ProcessState, SubmitResult, SubmitStepOutcome, VulkanHost,
    decode_texture_descriptor, decode_texture_view_ex_req, pending_for_texture,
};
use crate::config::DaemonArgs;
use crate::display::{DisplayRouter, export_presented_dmabuf_since};
use crate::protocol::{
    FLAG_ASYNC_SHMEM_WRITEBACK, FLAG_HAS_DMABUF_FD, FLAG_HAS_SHMEM_FD, FLAG_INLINE_BYTES,
    FLAG_SYNC_TO_SHMEM, MAX_INLINE_BYTES, MAX_RESP_PAYLOAD, MmapReadOnly, MvhReq, MvhResp,
    OP_BIND_DEVICE_ENDPOINT, OP_COMPUTE_INFO, OP_CONSTANT_DATA_OFFSET, OP_DELETE_EVENT_HANDLE,
    OP_DELETE_OBJECT, OP_EVENT_VALUE, OP_GET_BYTES, OP_GET_PRESENTED_DMABUF, OP_GPU_ADDRESS,
    OP_GPU_RESOURCE_ID, OP_HEAP_SIZE_AND_ALIGN, OP_HEAP_USAGE, OP_LISTEN_EVENTS, OP_MAKE_ALIASABLE,
    OP_NEW_ARGUMENT_ENCODER, OP_NEW_ARGUMENT_LAYOUT, OP_NEW_BUFFER, OP_NEW_COMMAND_QUEUE,
    OP_NEW_COMPUTE_PIPELINE, OP_NEW_DEPTH_STENCIL, OP_NEW_EVENT, OP_NEW_EVENT_HANDLE,
    OP_NEW_EVENT_WITH_HANDLE, OP_NEW_FENCE, OP_NEW_FUNCTION, OP_NEW_HEAP, OP_NEW_IN_HEAP,
    OP_NEW_PROCESS, OP_NEW_RENDER_PIPELINE, OP_NEW_SAMPLER, OP_NEW_TEXTURE, OP_NEW_TEXTURE_VIEW,
    OP_NEW_TEXTURE_VIEW_EX, OP_NOTIFY_EVENT, OP_PING, OP_PRESENT_IOSURFACE, OP_READBACK_IOSURFACE,
    OP_RELEASE_IOSURFACE, OP_RELEASE_PROCESS, OP_REPLACE_REGION, OP_SET_ARGUMENTS,
    OP_SET_CLIENT_SCOPE, OP_SET_EVENT_VALUE, OP_SUBMIT_COMMAND_BUFFER, OP_SYNC_BUFFER,
    OP_SYNC_BUFFERS_BATCH, OP_TEXTURE_ALIGNMENT, OP_UNBIND_DEVICE_ENDPOINT, recv_req_into,
    send_resp, send_resp_with_fd,
};
use crate::wire::{slice_checked, u16_le, u32_le, u64_le, u64_to_u32, usize_to_u32};

// The signal handler can run on any thread. Keep its socket alive for the
// lifetime of the installed handlers so the descriptor can never be reused.
static CONTROL_WAKE: OnceLock<UnixStream> = OnceLock::new();
static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static QUIET_MODE: AtomicBool = AtomicBool::new(false);
static FRAME_TRACE: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
fn enable_memory_merge() -> io::Result<()> {
    const ENABLE: libc::c_ulong = 1;
    const UNUSED: libc::c_ulong = 0;
    // SAFETY: PR_SET_MEMORY_MERGE takes a scalar flag and three unused zero words.
    // All variadic arguments have the native unsigned long width and contain no pointers.
    let result = unsafe { libc::prctl(libc::PR_SET_MEMORY_MERGE, ENABLE, UNUSED, UNUSED, UNUSED) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn configure_ksm(requested: bool, enable: impl FnOnce() -> io::Result<()>) {
    if requested && let Err(err) = enable() {
        let reason = match err.raw_os_error() {
            Some(libc::EINVAL | libc::ENOSYS) => "unsupported",
            _ => "failed",
        };
        log_line(&format!("xsim-gpud PR_SET_MEMORY_MERGE {reason}: {err}"));
    }
}

extern "C" fn handle_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
    if let Some(wake) = CONTROL_WAKE.get() {
        // SAFETY: shutdown is async-signal-safe. The connected socket stays
        // open for process lifetime and EOF persists until the acceptor exits.
        unsafe { libc::shutdown(wake.as_raw_fd(), libc::SHUT_WR) };
    }
}

fn install_signal_handlers() -> Result<UnixStream, String> {
    let (notify, wake) = UnixStream::pair().map_err(|e| format!("control wake socket: {e}"))?;
    notify
        .set_nonblocking(true)
        .map_err(|e| format!("control wake nonblocking: {e}"))?;
    CONTROL_WAKE
        .set(notify)
        .map_err(|_| "gpud signal handlers already installed".to_owned())?;
    // SAFETY: `libc::sigaction` is a C POD struct; zero-initialization sets all fields validly.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = (handle_signal as *const ()).addr();
    // SAFETY: `&raw mut sa.sa_mask` points to initialized `sigset_t` storage.
    unsafe { libc::sigemptyset(&raw mut sa.sa_mask) };
    sa.sa_flags = 0;
    // SAFETY: `handle_signal` is async-signal-safe (atomic access and shutdown) and `sa` is initialized.
    if unsafe { libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut()) } != 0 {
        return Err(format!(
            "sigaction(SIGINT) failed: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: Same async-signal-safe handler and initialized `sigaction` struct.
    if unsafe { libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut()) } != 0 {
        return Err(format!(
            "sigaction(SIGTERM) failed: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: Setting `SIGPIPE` disposition to `SIG_IGN` is valid process-wide configuration.
    if unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) } == libc::SIG_ERR {
        return Err(format!(
            "signal(SIGPIPE) failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(wake)
}

pub(crate) fn log_line(msg: &str) {
    drop(io::stderr().write_all(format!("{msg}\n").as_bytes()));
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort socket cleanup on setup failure or shutdown"
)]
fn cleanup_socket(socket_path: &Path) {
    let _ = fs::remove_file(socket_path);
}

fn join_worker(handle: JoinHandle<()>) {
    if handle.join().is_err() {
        log_line("xsim-gpud client worker thread panicked");
    }
}

fn log_op(msg: &str) {
    if !QUIET_MODE.load(Ordering::Relaxed) {
        log_line(msg);
    }
}

fn now_wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn bind_socket(socket_path: &Path) -> Result<UnixListener, String> {
    if CString::new(socket_path.as_os_str().as_bytes()).is_err() {
        return Err("socket path contains interior NUL byte".to_owned());
    }
    match fs::symlink_metadata(socket_path) {
        Ok(meta) if meta.file_type().is_socket() => {
            fs::remove_file(socket_path).map_err(|e| {
                format!(
                    "failed to remove stale socket {}: {e}",
                    socket_path.display()
                )
            })?;
        }
        Ok(_) => {
            return Err(format!(
                "refusing to remove non-socket path at {}",
                socket_path.display()
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "failed to stat socket path {}: {e}",
                socket_path.display()
            ));
        }
    }

    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create socket parent {}: {e}", parent.display()))?;
    }
    let listener = UnixListener::bind(socket_path)
        .map_err(|e| format!("failed to bind Unix socket {}: {e}", socket_path.display()))?;
    // Allow both rootless Podman UID-mapped and Docker clients to connect cleanly.
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o777)).map_err(|e| {
        cleanup_socket(socket_path);
        format!("chmod({}, 0777) failed: {e}", socket_path.display())
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking failed: {e}"))?;
    Ok(listener)
}

fn err_resp(req: &MvhReq, msg: &str) -> (MvhResp, Vec<u8>) {
    log_line(&format!(
        "xsim-gpud err op={} process_ref={} msg=\"{msg}\"",
        req.op, req.process_ref
    ));
    MvhResp::err(1, msg)
}

fn ok_or_err(req: &MvhReq, res: Result<(MvhResp, Vec<u8>), String>) -> (MvhResp, Vec<u8>) {
    res.unwrap_or_else(|msg| err_resp(req, &msg))
}

struct BoundEndpoint {
    stop: UnixStream,
    socket_path: PathBuf,
    handle: Option<JoinHandle<()>>,
}

const WATCHDOG_TICK: Duration = Duration::from_secs(1);
const WATCHDOG_THRESHOLD: Duration = Duration::from_millis(2_000);
const WATCHDOG_MILESTONES_MS: &[u64] = &[2_000, 5_000, 10_000, 30_000, 60_000];
const WATCHDOG_REPEAT_MS: u64 = 60_000;

fn op_name(op: u32) -> &'static str {
    match op {
        OP_PING => "OP_PING",
        OP_NEW_PROCESS => "OP_NEW_PROCESS",
        OP_RELEASE_PROCESS => "OP_RELEASE_PROCESS",
        OP_NEW_BUFFER => "OP_NEW_BUFFER",
        OP_NEW_COMMAND_QUEUE => "OP_NEW_COMMAND_QUEUE",
        OP_DELETE_OBJECT => "OP_DELETE_OBJECT",
        OP_COMPUTE_INFO => "OP_COMPUTE_INFO",
        OP_NEW_TEXTURE => "OP_NEW_TEXTURE",
        OP_NEW_SAMPLER => "OP_NEW_SAMPLER",
        OP_NEW_DEPTH_STENCIL => "OP_NEW_DEPTH_STENCIL",
        OP_NEW_FUNCTION => "OP_NEW_FUNCTION",
        OP_REPLACE_REGION => "OP_REPLACE_REGION",
        OP_GET_BYTES => "OP_GET_BYTES",
        OP_NEW_RENDER_PIPELINE => "OP_NEW_RENDER_PIPELINE",
        OP_NEW_TEXTURE_VIEW => "OP_NEW_TEXTURE_VIEW",
        OP_SYNC_BUFFER => "OP_SYNC_BUFFER",
        OP_SUBMIT_COMMAND_BUFFER => "OP_SUBMIT_COMMAND_BUFFER",
        OP_TEXTURE_ALIGNMENT => "OP_TEXTURE_ALIGNMENT",
        OP_NEW_COMPUTE_PIPELINE => "OP_NEW_COMPUTE_PIPELINE",
        OP_NEW_TEXTURE_VIEW_EX => "OP_NEW_TEXTURE_VIEW_EX",
        OP_NEW_FENCE => "OP_NEW_FENCE",
        OP_PRESENT_IOSURFACE => "OP_PRESENT_IOSURFACE",
        OP_GET_PRESENTED_DMABUF => "OP_GET_PRESENTED_DMABUF",
        OP_READBACK_IOSURFACE => "OP_READBACK_IOSURFACE",
        OP_SYNC_BUFFERS_BATCH => "OP_SYNC_BUFFERS_BATCH",
        OP_SET_CLIENT_SCOPE => "OP_SET_CLIENT_SCOPE",
        OP_BIND_DEVICE_ENDPOINT => "OP_BIND_DEVICE_ENDPOINT",
        OP_UNBIND_DEVICE_ENDPOINT => "OP_UNBIND_DEVICE_ENDPOINT",
        OP_RELEASE_IOSURFACE => "OP_RELEASE_IOSURFACE",
        OP_NEW_EVENT => "OP_NEW_EVENT",
        OP_SET_EVENT_VALUE => "OP_SET_EVENT_VALUE",
        OP_NOTIFY_EVENT => "OP_NOTIFY_EVENT",
        OP_LISTEN_EVENTS => "OP_LISTEN_EVENTS",
        OP_EVENT_VALUE => "OP_EVENT_VALUE",
        OP_NEW_EVENT_HANDLE => "OP_NEW_EVENT_HANDLE",
        OP_NEW_EVENT_WITH_HANDLE => "OP_NEW_EVENT_WITH_HANDLE",
        OP_DELETE_EVENT_HANDLE => "OP_DELETE_EVENT_HANDLE",
        OP_HEAP_SIZE_AND_ALIGN => "OP_HEAP_SIZE_AND_ALIGN",
        OP_NEW_HEAP => "OP_NEW_HEAP",
        OP_HEAP_USAGE => "OP_HEAP_USAGE",
        OP_NEW_IN_HEAP => "OP_NEW_IN_HEAP",
        OP_MAKE_ALIASABLE => "OP_MAKE_ALIASABLE",
        OP_NEW_ARGUMENT_ENCODER => "OP_NEW_ARGUMENT_ENCODER",
        OP_NEW_ARGUMENT_LAYOUT => "OP_NEW_ARGUMENT_LAYOUT",
        OP_SET_ARGUMENTS => "OP_SET_ARGUMENTS",
        OP_CONSTANT_DATA_OFFSET => "OP_CONSTANT_DATA_OFFSET",
        OP_GPU_ADDRESS => "OP_GPU_ADDRESS",
        OP_GPU_RESOURCE_ID => "OP_GPU_RESOURCE_ID",
        _ => "UNKNOWN",
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum WatchKey {
    Socket(RawFd),
    Disconnect(u64),
    DisplayPublish(u64),
}

#[derive(Clone, Copy)]
enum WatchOp {
    Rpc(u32),
    DisconnectReclaim,
    DisplayPublish,
    InvalidFrame,
}

impl std::fmt::Display for WatchOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(op) => write!(f, "{}({op})", op_name(*op)),
            Self::DisconnectReclaim => f.write_str("DISCONNECT_RECLAIM"),
            Self::DisplayPublish => write!(f, "DISPLAY_PUBLISH({OP_PRESENT_IOSURFACE})"),
            Self::InvalidFrame => f.write_str("INVALID_FRAME(unknown)"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum LockTarget {
    Host,
    Process(u64),
}

#[derive(Clone, Copy)]
struct OpContext {
    phase: &'static str,
    waiting: Option<LockTarget>,
    holding: Option<LockTarget>,
}

// A socket worker executes one synchronous dispatch at a time. Only the
// watchdog reads this worker's context. Never hold its mutex across work.
thread_local! {
    static CURRENT_OP: RefCell<Option<Arc<Mutex<OpContext>>>> = const { RefCell::new(None) };
}

pub(crate) struct PhaseGuard(Option<OpContext>);

fn update_context(f: impl FnOnce(&mut OpContext)) -> PhaseGuard {
    PhaseGuard(CURRENT_OP.with_borrow(|current| {
        let mut context = current
            .as_ref()?
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = *context;
        f(&mut context);
        Some(previous)
    }))
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.0 {
            CURRENT_OP.with_borrow(|current| {
                if let Some(context) = current {
                    *context.lock().unwrap_or_else(PoisonError::into_inner) = previous;
                }
            });
        }
    }
}

pub(crate) fn phase(name: &'static str) -> PhaseGuard {
    update_context(|context| context.phase = name)
}

pub(crate) struct TrackedGuard<'a, T> {
    guard: MutexGuard<'a, T>,
    _holding: PhaseGuard,
}

impl<T> Deref for TrackedGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for TrackedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

pub(crate) fn tracked_lock<T>(mutex: &Mutex<T>, target: LockTarget) -> TrackedGuard<'_, T> {
    let waiting = update_context(|context| {
        context.phase = match target {
            LockTarget::Host => "host_lock",
            LockTarget::Process(_) => "proc_lock",
        };
        context.waiting = Some(target);
    });
    let guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
    drop(waiting);
    track_acquired(guard, target)
}

pub(crate) fn track_acquired<T>(
    guard: MutexGuard<'_, T>,
    target: LockTarget,
) -> TrackedGuard<'_, T> {
    let holding = update_context(|context| {
        context.phase = match target {
            LockTarget::Host => "host_metadata",
            LockTarget::Process(_) => "vulkan_op",
        };
        context.holding = Some(target);
    });
    TrackedGuard {
        guard,
        _holding: holding,
    }
}

struct InFlightOp {
    context: Arc<Mutex<OpContext>>,
    op: WatchOp,
    client_scope: u64,
    process_ref: u64,
    started_at: Instant,
    next_log_stage: usize,
}

#[derive(Default)]
struct WatchdogState {
    // Each socket has at most one dispatch and stays open until its guard drops.
    active: BTreeMap<WatchKey, InFlightOp>,
    shutdown: bool,
}

impl WatchdogState {
    fn scan(&mut self, threshold: Duration, milestones_ms: &[u64], now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        let Some(&last) = milestones_ms.last() else {
            return lines;
        };
        let mut holders = BTreeMap::new();
        let mut stalled = Vec::new();
        for call in self.active.values_mut() {
            let context = *call.context.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(target) = context.holding {
                holders.insert(target, (call.op, call.process_ref, context.phase));
            }
            let elapsed = now.saturating_duration_since(call.started_at);
            if elapsed < threshold {
                continue;
            }
            let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
            // A delayed scan coalesces missed milestones into one current warning.
            let repeats = ms.saturating_sub(last) / WATCHDOG_REPEAT_MS;
            let stage = milestones_ms
                .partition_point(|&at| at <= ms)
                .saturating_add(usize::try_from(repeats).unwrap_or(usize::MAX));
            if stage <= call.next_log_stage {
                continue;
            }
            call.next_log_stage = stage;
            stalled.push((call, context, ms));
        }
        for (call, context, ms) in stalled {
            let target = context.waiting.or(context.holding);
            let lock = match target {
                Some(LockTarget::Host) => "host".to_owned(),
                Some(LockTarget::Process(pref)) => format!("process({pref})"),
                None => "none".to_owned(),
            };
            let holder = target.and_then(|key| holders.get(&key)).map_or_else(
                || "none".to_owned(),
                |(op, pref, phase)| format!("{op} process_ref={pref} phase={phase}"),
            );
            lines.push(format!(
                "xsim-gpud watchdog slow op={} scope={} process_ref={} elapsed_ms={ms} phase={} lock={lock} holder={holder}",
                call.op, call.client_scope, call.process_ref, context.phase
            ));
        }
        lines
    }
}

/// The state mutex is a leaf lock. Release it before dispatch, GPU waits,
/// callbacks, I/O (including logging), or acquiring host or process locks.
#[derive(Default)]
pub(crate) struct InFlightOps {
    next_publish_id: AtomicU64,
    state: Mutex<WatchdogState>,
    wake: Condvar,
}

pub(crate) struct InFlightGuard<'a> {
    ops: &'a InFlightOps,
    key: WatchKey,
    context: Arc<Mutex<OpContext>>,
}

impl InFlightGuard<'_> {
    fn dispatch<T>(&self, f: impl FnOnce() -> T) -> T {
        let previous = CURRENT_OP.replace(Some(Arc::clone(&self.context)));
        let result = f();
        CURRENT_OP.set(previous);
        self.context
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .phase = "response";
        result
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .ops
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.active.remove(&self.key);
    }
}

impl InFlightOps {
    fn track(
        &self,
        key: WatchKey,
        op: WatchOp,
        client_scope: u64,
        process_ref: u64,
        started_at: Instant,
    ) -> InFlightGuard<'_> {
        let context = Arc::new(Mutex::new(OpContext {
            phase: if matches!(op, WatchOp::DisplayPublish) {
                "publish"
            } else {
                "dispatch"
            },
            waiting: None,
            holding: None,
        }));
        let call = InFlightOp {
            context: Arc::clone(&context),
            op,
            client_scope,
            process_ref,
            started_at,
            next_log_stage: 0,
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.active.insert(key, call);
        InFlightGuard {
            ops: self,
            key,
            context,
        }
    }

    pub(crate) fn track_publish(&self, client_scope: u64, seq: u64) -> InFlightGuard<'_> {
        // Sequences are local to each display and can repeat across route generations.
        let id = self.next_publish_id.fetch_add(1, Ordering::Relaxed);
        self.track(
            WatchKey::DisplayPublish(id),
            WatchOp::DisplayPublish,
            client_scope,
            seq,
            Instant::now(),
        )
    }

    fn spawn_watchdog(self: &Arc<Self>, tick: Duration) -> Result<JoinHandle<()>, String> {
        let ops = Arc::clone(self);
        thread::Builder::new()
            .name("xsim-gpud-watchdog".to_owned())
            .spawn(move || ops.watch(tick))
            .map_err(|e| format!("spawn xsim-gpud watchdog failed: {e}"))
    }

    fn watch(&self, tick: Duration) {
        loop {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let (mut state, _) = self
                .wake
                .wait_timeout_while(state, tick, |s| !s.shutdown)
                .unwrap_or_else(PoisonError::into_inner);
            if state.shutdown {
                break;
            }
            let lines = state.scan(WATCHDOG_THRESHOLD, WATCHDOG_MILESTONES_MS, Instant::now());
            drop(state);
            for line in lines {
                log_line(&line);
            }
        }
    }

    fn stop_watchdog(&self, worker: JoinHandle<()>) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown = true;
        self.wake.notify_one();
        worker
            .join()
            .map_err(|_| "xsim-gpud watchdog panicked".to_owned())
    }
}

#[derive(Clone)]
struct ServerHandles {
    in_flight: Arc<InFlightOps>,
    host: Arc<VulkanHost>,
    displays: Arc<DisplayRouter>,
    surfaces: Arc<Mutex<PresentedSurfaceRegistry>>,
    finisher: Arc<PipelineFinisher>,
    endpoints: Arc<Mutex<BTreeMap<u64, BoundEndpoint>>>,
    device_lost: Arc<AtomicBool>,
}

impl ServerHandles {
    fn from_host(host: Arc<VulkanHost>) -> Self {
        let displays = host.displays_handle();
        let surfaces = host.surfaces_handle();
        let finisher = host.finisher_handle_live();
        Self {
            in_flight: displays.watchdog(),
            host,
            displays,
            surfaces,
            finisher,
            endpoints: Arc::new(Mutex::new(BTreeMap::new())),
            device_lost: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct ConnectionSession {
    handles: ServerHandles,
    conn_scope: u64,
    owned_processes: Vec<u64>,
}

impl ConnectionSession {
    const fn new_with_scope(handles: ServerHandles, initial_scope: u64) -> Self {
        Self {
            handles,
            conn_scope: initial_scope,
            owned_processes: Vec::new(),
        }
    }

    fn track_process(&mut self, pref: u64) {
        if !self.owned_processes.contains(&pref) {
            self.owned_processes.push(pref);
        }
    }

    fn untrack_process(&mut self, pref: u64) {
        self.owned_processes.retain(|&p| p != pref);
    }
}

fn retire_detached_process(
    host: &Arc<VulkanHost>,
    surfaces: &Arc<Mutex<PresentedSurfaceRegistry>>,
    pref: u64,
    proc_state: ProcessState,
    delta: ClientQuotaDelta,
) {
    let (tex_indices, sampler_indices) =
        VulkanHost::drain_and_drop_process(proc_state, pref, surfaces);
    host.finish_release_process(tex_indices, sampler_indices, delta);
}

impl Drop for ConnectionSession {
    fn drop(&mut self) {
        let remaining = std::mem::take(&mut self.owned_processes);
        for pref in remaining {
            // The socket dispatch has ended. Give detach and retirement their
            // own context so other workers can still identify the lock holder.
            let start = Instant::now();
            let reclaim = self.handles.in_flight.track(
                WatchKey::Disconnect(pref),
                WatchOp::DisconnectReclaim,
                self.conn_scope,
                pref,
                start,
            );
            reclaim.dispatch(|| {
                if let Some((proc_state, delta)) = self.handles.host.detach_process(pref) {
                    retire_detached_process(
                        &self.handles.host,
                        &self.handles.surfaces,
                        pref,
                        proc_state,
                        delta,
                    );
                    log_op(&format!(
                        "xsim-gpud disconnect_reclaim process_ref={pref} scope={} elapsed_ms={}",
                        delta.client_scope,
                        start.elapsed().as_millis()
                    ));
                }
            });
        }
    }
}

enum DeferredTrace {
    VulkanHost {
        process_ref: u64,
        queue_ref: u32,
        cb_ref: u32,
        seg_count: usize,
        passes: usize,
        draws: usize,
        blits: usize,
        dispatches: usize,
        written_tex: usize,
        written_buf: usize,
        pipe_wait_us: u64,
        lock_wait_us: u64,
        prep_us: u64,
        sync_in_us: u64,
        encode_us: u64,
        wait_us: u64,
        sync_out_us: u64,
        total_us: u64,
        status: u32,
    },
    GpudPresent {
        iosurface_id: u32,
        seq: u64,
        gpu_direct: u32,
        is_full: bool,
        has_dmabuf: bool,
        shm_queued: bool,
        rect_bytes: usize,
        lock_wait_us: u64,
        present_us: u64,
        total_us: u64,
    },
}

impl DeferredTrace {
    fn emit(self) {
        let ts_wall_us = now_wall_us();
        match self {
            Self::VulkanHost {
                process_ref,
                queue_ref,
                cb_ref,
                seg_count,
                passes,
                draws,
                blits,
                dispatches,
                written_tex,
                written_buf,
                pipe_wait_us,
                lock_wait_us,
                prep_us,
                sync_in_us,
                encode_us,
                wait_us,
                sync_out_us,
                total_us,
                status,
            } => {
                log_line(&format!(
                    "FRAME_TRACE vulkan_host ts_wall_us={ts_wall_us} process_ref={process_ref} queue={queue_ref} cb_ref={cb_ref} segs={seg_count} passes={passes} draws={draws} blits={blits} dispatches={dispatches} written_tex={written_tex} written_buf={written_buf} pipe_wait_us={pipe_wait_us} lock_wait_us={lock_wait_us} prep_us={prep_us} sync_in_us={sync_in_us} encode_us={encode_us} wait_us={wait_us} sync_out_us={sync_out_us} total_us={total_us} status={status}"
                ));
            }
            Self::GpudPresent {
                iosurface_id,
                seq,
                gpu_direct,
                is_full,
                has_dmabuf,
                shm_queued,
                rect_bytes,
                lock_wait_us,
                present_us,
                total_us,
            } => {
                log_line(&format!(
                    "FRAME_TRACE gpud_present ts_wall_us={ts_wall_us} surface_id={iosurface_id} seq={seq} gpu_direct={gpu_direct} full={is_full} dmabuf={has_dmabuf} shm_queued={shm_queued} rect_bytes={rect_bytes} lock_wait_us={lock_wait_us} present_us={present_us} total_us={total_us}"
                ));
            }
        }
    }
}

fn is_device_lost_error(payload: &[u8]) -> bool {
    let text = String::from_utf8_lossy(payload);
    text.contains("DeviceLost") || text.contains("ERROR_DEVICE_LOST")
}

fn note_device_lost_if_needed(
    handles: &ServerHandles,
    req: &MvhReq,
    resp: &MvhResp,
    payload: &[u8],
) {
    if resp.status != 0 && is_device_lost_error(payload) {
        handles.device_lost.store(true, Ordering::Release);
        log_line(&format!(
            "xsim-gpud XSIM_GPUD_DEVICE_LOST op={} process_ref={} msg=\"{}\"",
            req.op,
            req.process_ref,
            String::from_utf8_lossy(payload),
        ));
    }
}

fn dispatch_request(
    handles: &ServerHandles,
    session: &mut ConnectionSession,
    req: &MvhReq,
    fd: Option<OwnedFd>,
    payload: &[u8],
) -> (MvhResp, Vec<u8>, Option<OwnedFd>, Option<DeferredTrace>) {
    let _phase = phase("vulkan_op");
    let t_req = FRAME_TRACE.load(Ordering::Relaxed).then(Instant::now);
    let mut out_fd: Option<OwnedFd> = None;
    let mut trace: Option<DeferredTrace> = None;
    let (resp, resp_payload) = match req.op {
        OP_GET_PRESENTED_DMABUF => {
            dispatch_get_presented_dmabuf(&handles.displays, session.conn_scope, req, &mut out_fd)
        }
        OP_PRESENT_IOSURFACE => match dispatch_present_iosurface(
            &handles.host,
            &handles.displays,
            session.conn_scope,
            req,
            payload,
            t_req,
        ) {
            Ok((r, p, tr)) => {
                trace = tr;
                (r, p)
            }
            Err(msg) => err_resp(req, &msg),
        },
        OP_BIND_DEVICE_ENDPOINT => {
            ok_or_err(req, dispatch_bind_device_endpoint(handles, req, payload))
        }
        OP_UNBIND_DEVICE_ENDPOINT => ok_or_err(req, dispatch_unbind_device_endpoint(handles, req)),
        OP_DELETE_OBJECT => ok_or_err(req, dispatch_delete_object(&handles.host, req)),
        OP_RELEASE_PROCESS => {
            dispatch_release_process(&handles.host, &handles.surfaces, session, req)
        }
        OP_NEW_FUNCTION | OP_NEW_RENDER_PIPELINE | OP_NEW_COMPUTE_PIPELINE => ok_or_err(
            req,
            dispatch_pipeline_op(&handles.host, &handles.finisher, req, payload, t_req),
        ),
        OP_REPLACE_REGION | OP_GET_BYTES | OP_SYNC_BUFFER | OP_SYNC_BUFFERS_BATCH => ok_or_err(
            req,
            dispatch_transfer_op(&handles.host, req, fd, payload, t_req),
        ),
        OP_READBACK_IOSURFACE => ok_or_err(
            req,
            dispatch_readback_iosurface(
                &handles.host,
                &handles.surfaces,
                session.conn_scope,
                req,
                t_req,
            ),
        ),
        OP_RELEASE_IOSURFACE => ok_or_err(
            req,
            dispatch_release_iosurface(&handles.host, session.conn_scope, req),
        ),
        OP_NEW_BUFFER => ok_or_err(req, dispatch_new_buffer(&handles.host, req, fd, payload)),
        OP_NEW_TEXTURE => ok_or_err(req, dispatch_new_texture(&handles.host, req, payload)),
        OP_SUBMIT_COMMAND_BUFFER => {
            match dispatch_submit_command_buffer(&handles.host, req, payload, t_req) {
                Ok((r, p, tr)) => {
                    trace = tr;
                    (r, p)
                }
                Err(msg) => err_resp(req, &msg),
            }
        }
        _ => dispatch_simple_request(&handles.host, session, req, payload),
    };
    note_device_lost_if_needed(handles, req, &resp, &resp_payload);
    (resp, resp_payload, out_fd, trace)
}

fn dispatch_release_process(
    host: &Arc<VulkanHost>,
    surfaces: &Arc<Mutex<PresentedSurfaceRegistry>>,
    session: &mut ConnectionSession,
    req: &MvhReq,
) -> (MvhResp, Vec<u8>) {
    let detached = host.detach_process(req.process_ref);
    let ok = if let Some((proc_state, delta)) = detached {
        session.untrack_process(req.process_ref);
        retire_detached_process(host, surfaces, req.process_ref, proc_state, delta);
        true
    } else {
        false
    };
    log_op(&format!(
        "xsim-gpud release_process process_ref={} ok={ok}",
        req.process_ref
    ));
    if ok {
        (MvhResp::ok(1, 0), Vec::new())
    } else {
        MvhResp::err(1, &format!("unknown process_ref {}", req.process_ref))
    }
}

fn finish_deferred_after_wait(host: &Arc<VulkanHost>, deferred: DeferredReleases) {
    if deferred.is_empty() {
        return;
    }
    host.apply_deferred_releases_sync(deferred);
}

// Success leaves the releases with the caller for its next locked step.
pub(crate) fn check_drain(
    host: &Arc<VulkanHost>,
    deferred: &mut DeferredReleases,
    pending: &[metal2vulkan_runtime::CommandBuffer],
) -> Result<(), String> {
    let _phase = phase("wait");
    if deferred.is_empty() {
        return VulkanHost::drain_cbs(pending);
    }
    DeferredReleases::wait_for(pending).map_err(|error| {
        let releases = std::mem::take(deferred);
        if error.incomplete() {
            if let Err(error) = retry_deferred_wait(host, releases, pending.to_vec()) {
                log_line(&format!(
                    "GPU resources retained after spawn failure: {error}"
                ));
            }
        } else {
            finish_deferred_after_wait(host, releases);
        }
        error.into()
    })
}

// The runtime can refuse a wait on its own callback threads. Retry once
// off-thread. If spawning or waiting fails again, keep GPU resources alive
// for the process lifetime instead of dropping potentially live buffers.
fn retry_deferred_wait(
    host: &Arc<VulkanHost>,
    releases: DeferredReleases,
    pending: Vec<metal2vulkan_runtime::CommandBuffer>,
) -> io::Result<JoinHandle<()>> {
    let weak_host = Arc::downgrade(host);
    let retained = std::mem::ManuallyDrop::new(releases);
    thread::Builder::new().spawn(move || {
        if let Err(error) = DeferredReleases::wait_for(&pending)
            && error.incomplete()
        {
            log_line(&format!("GPU resources retained after retry: {error:?}"));
            return;
        }
        let releases = std::mem::ManuallyDrop::into_inner(retained);
        if let Some(host) = weak_host.upgrade() {
            finish_deferred_after_wait(&host, releases);
        }
    })
}

fn dispatch_delete_object(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
) -> Result<(MvhResp, Vec<u8>), String> {
    let mut plan = host.prepare_delete_object(req.process_ref, req.arg0, req.arg1)?;
    if !plan.cbs_to_drain.is_empty() || !plan.deferred.is_empty() {
        check_drain(host, &mut plan.deferred, &plan.cbs_to_drain)?;
        host.apply_deferred_releases_sync(plan.deferred);
    }
    Ok((MvhResp::ok(u64::from(plan.removed), 0), Vec::new()))
}

fn dispatch_simple_request(
    host: &Arc<VulkanHost>,
    session: &mut ConnectionSession,
    req: &MvhReq,
    payload: &[u8],
) -> (MvhResp, Vec<u8>) {
    if req.op == OP_SET_CLIENT_SCOPE {
        session.conn_scope = req.arg0;
        log_op(&format!("xsim-gpud set_client_scope scope={}", req.arg0));
        return (MvhResp::ok(req.arg0, 0), Vec::new());
    }
    match req.op {
        OP_PING => {
            log_op(&format!("xsim-gpud ping arg0={}", req.arg0));
            (MvhResp::ok(req.arg0, 0), Vec::new())
        }
        OP_NEW_PROCESS => {
            let scope = if req.arg0 != 0 {
                req.arg0
            } else {
                session.conn_scope
            };
            match host.new_process_with_scope(scope) {
                Ok(pref) => {
                    session.track_process(pref);
                    let reg_id = host.registry_id();
                    log_op(&format!(
                        "xsim-gpud new_process process_ref={pref} scope={scope} registry_id=0x{reg_id:x}"
                    ));
                    (MvhResp::ok(pref, reg_id), Vec::new())
                }
                Err(msg) => err_resp(req, &msg),
            }
        }
        OP_COMPUTE_INFO => {
            let info = host.compute_info();
            ok_or_err(
                req,
                usize_to_u32(info.len(), "compute_info")
                    .map(|len| (MvhResp::ok_payload(0, 0, len), info.to_vec())),
            )
        }
        OP_NEW_COMMAND_QUEUE | OP_NEW_SAMPLER | OP_NEW_DEPTH_STENCIL | OP_NEW_FENCE => {
            ok_or_err(req, dispatch_resource_op(host, req, payload))
        }
        OP_HEAP_SIZE_AND_ALIGN
        | OP_NEW_HEAP
        | OP_HEAP_USAGE
        | OP_NEW_IN_HEAP
        | OP_MAKE_ALIASABLE => ok_or_err(req, dispatch_heap_op(host, req, payload)),
        OP_NEW_ARGUMENT_ENCODER
        | OP_NEW_ARGUMENT_LAYOUT
        | OP_SET_ARGUMENTS
        | OP_CONSTANT_DATA_OFFSET
        | OP_GPU_ADDRESS
        | OP_GPU_RESOURCE_ID => ok_or_err(req, dispatch_argument_op(host, req, payload)),
        OP_NEW_EVENT
        | OP_SET_EVENT_VALUE
        | OP_NOTIFY_EVENT
        | OP_EVENT_VALUE
        | OP_NEW_EVENT_HANDLE
        | OP_NEW_EVENT_WITH_HANDLE
        | OP_DELETE_EVENT_HANDLE => ok_or_err(req, dispatch_event_op(host, req)),
        OP_NEW_TEXTURE_VIEW | OP_NEW_TEXTURE_VIEW_EX | OP_TEXTURE_ALIGNMENT => {
            ok_or_err(req, dispatch_view_or_alignment_op(host, req, payload))
        }
        other => err_resp(req, &format!("unsupported op {other}")),
    }
}

fn dispatch_new_buffer(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    fd: Option<OwnedFd>,
    payload: &[u8],
) -> Result<(MvhResp, Vec<u8>), String> {
    let has_shmem_flag = (req.flags & FLAG_HAS_SHMEM_FD) != 0;
    let is_dmabuf_fd = (req.flags & FLAG_HAS_DMABUF_FD) != 0;
    let has_inline_flag = (req.flags & FLAG_INLINE_BYTES) != 0;
    if has_shmem_flag && is_dmabuf_fd {
        return Err("cannot specify both FLAG_HAS_SHMEM_FD and FLAG_HAS_DMABUF_FD".to_owned());
    }
    if (has_shmem_flag || is_dmabuf_fd) && has_inline_flag {
        return Err("cannot specify both FD flag and FLAG_INLINE_BYTES".to_owned());
    }
    if (has_shmem_flag || is_dmabuf_fd) && fd.is_none() {
        return Err("buffer FD flag set without attached file descriptor".to_owned());
    }
    if !has_inline_flag && !payload.is_empty() {
        return Err("inline payload sent without FLAG_INLINE_BYTES".to_owned());
    }
    if has_inline_flag && payload.is_empty() {
        return Err("FLAG_INLINE_BYTES set with empty payload".to_owned());
    }
    let (ref_id, mode) = host.new_buffer_with_fd(
        req.process_ref,
        req.arg0,
        req.arg1,
        req.arg2,
        (fd, is_dmabuf_fd),
        payload,
    )?;
    log_op(&format!(
        "xsim-gpud new_buffer process_ref={} ref={ref_id} len={} mode={mode}",
        req.process_ref, req.arg0
    ));
    Ok((MvhResp::ok(u64::from(ref_id), 0), Vec::new()))
}

fn dispatch_new_texture(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    payload: &[u8],
) -> Result<(MvhResp, Vec<u8>), String> {
    let iosurface_id = u32::try_from(req.arg2).unwrap_or(0);
    let is_iosurface = req.arg1 != 0;
    let (ref_id, desc, assigned_idx, share) =
        host.new_texture(req.process_ref, payload, is_iosurface, iosurface_id)?;
    log_op(&format!(
        "xsim-gpud new_texture process_ref={} ref={ref_id} idx={assigned_idx:?} pf={:?} {}x{} iosurface={iosurface_id} shared={} reused={}",
        req.process_ref,
        desc.pixel_format,
        desc.width,
        desc.height,
        share.in_shared_pool,
        share.reused_existing,
    ));
    let val1 = u64::from(assigned_idx.unwrap_or(0))
        | if share.in_shared_pool { 1u64 << 32 } else { 0 }
        | if share.reused_existing { 1u64 << 33 } else { 0 };
    Ok((MvhResp::ok(u64::from(ref_id), val1), Vec::new()))
}

fn dispatch_resource_op(
    host: &VulkanHost,
    req: &MvhReq,
    payload: &[u8],
) -> Result<(MvhResp, Vec<u8>), String> {
    match req.op {
        OP_NEW_COMMAND_QUEUE => {
            let ref_id = host.new_command_queue(req.process_ref, req.arg0)?;
            Ok((MvhResp::ok(u64::from(ref_id), 0), Vec::new()))
        }
        OP_NEW_SAMPLER => {
            let (ref_id, idx) = host.new_sampler(req.process_ref, payload)?;
            Ok((MvhResp::ok(u64::from(ref_id), u64::from(idx)), Vec::new()))
        }
        OP_NEW_DEPTH_STENCIL => {
            let ref_id = host.new_depth_stencil(req.process_ref, payload)?;
            Ok((MvhResp::ok(u64::from(ref_id), 0), Vec::new()))
        }
        OP_NEW_FENCE => {
            let ref_id = host.new_fence(req.process_ref)?;
            Ok((MvhResp::ok(u64::from(ref_id), 0), Vec::new()))
        }
        other => Err(format!("unexpected resource op {other}")),
    }
}

fn dispatch_heap_op(
    host: &VulkanHost,
    req: &MvhReq,
    payload: &[u8],
) -> Result<(MvhResp, Vec<u8>), String> {
    let pref = req.process_ref;
    let texture = !payload.is_empty();
    let (value0, value1) = match req.op {
        OP_HEAP_SIZE_AND_ALIGN if texture => {
            host.heap_texture_size_and_align(pref, &decode_texture_descriptor(payload)?)?
        }
        OP_HEAP_SIZE_AND_ALIGN => host.heap_buffer_size_and_align(pref, req.arg0)?,
        OP_NEW_HEAP => (host.new_heap(pref, req.arg0)?.into(), 0),
        OP_HEAP_USAGE => host.heap_usage(pref, u64_to_u32(req.arg0, "heap_ref")?)?,
        OP_NEW_IN_HEAP => {
            let heap_ref = u64_to_u32(req.arg0, "heap_ref")?;
            let made = if texture {
                host.new_heap_texture(pref, heap_ref, payload)?
            } else {
                host.new_heap_buffer(pref, heap_ref, req.arg1, req.arg2)?
            };
            (made.into(), 0)
        }
        OP_MAKE_ALIASABLE => {
            host.make_aliasable(pref, u64_to_u32(req.arg0, "resource_ref")?)?;
            (0, 0)
        }
        other => return Err(format!("unexpected heap op {other}")),
    };
    Ok((MvhResp::ok(value0, value1), Vec::new()))
}

fn dispatch_argument_op(
    host: &VulkanHost,
    req: &MvhReq,
    payload: &[u8],
) -> Result<(MvhResp, Vec<u8>), String> {
    let pref = req.process_ref;
    let object_ref = u64_to_u32(req.arg0, "object_ref")?;
    let (value0, value1) = match req.op {
        OP_NEW_ARGUMENT_LAYOUT => (host.new_argument_layout(pref, payload)?.into(), 0),
        OP_NEW_ARGUMENT_ENCODER => {
            let (made, length, alignment) = host.new_argument_encoder(pref, object_ref)?;
            let length = u64_to_u32(length, "encoded length")?;
            (made.into(), u64::from(length) | (alignment << 32))
        }
        OP_SET_ARGUMENTS => {
            host.set_arguments(pref, object_ref, payload)?;
            (0, 0)
        }
        OP_CONSTANT_DATA_OFFSET => {
            let buffer_ref = u64_to_u32(req.arg1, "buffer_ref")?;
            (
                host.constant_data_offset(pref, object_ref, buffer_ref, req.arg2)?,
                0,
            )
        }
        OP_GPU_ADDRESS => (host.gpu_address(pref, object_ref)?, 0),
        OP_GPU_RESOURCE_ID => (host.gpu_resource_id(pref, object_ref)?, 0),
        other => return Err(format!("unexpected argument op {other}")),
    };
    Ok((MvhResp::ok(value0, value1), Vec::new()))
}

fn dispatch_event_op(host: &VulkanHost, req: &MvhReq) -> Result<(MvhResp, Vec<u8>), String> {
    let pref = req.process_ref;
    let event_ref = || u64_to_u32(req.arg0, "event_ref");
    let (value0, value1) = match req.op {
        OP_NEW_EVENT => (u64::from(host.new_event(pref)?), 0),
        OP_SET_EVENT_VALUE => {
            host.set_event_value(pref, event_ref()?, req.arg1)?;
            (0, 0)
        }
        OP_NOTIFY_EVENT => {
            let notification = u64_to_u32(req.arg2, "notification")?;
            host.notify_event(pref, event_ref()?, notification, req.arg1)?;
            (0, 0)
        }
        OP_EVENT_VALUE => {
            let (value, news) = host.event_value(pref, event_ref()?)?;
            (value, u64::from(news))
        }
        OP_NEW_EVENT_HANDLE => (u64::from(host.new_event_handle(pref, event_ref()?)?), 0),
        OP_NEW_EVENT_WITH_HANDLE => {
            let handle = u64_to_u32(req.arg1, "event_handle")?;
            let event = host.new_event_with_handle(pref, req.arg0, handle)?;
            (u64::from(event), 0)
        }
        OP_DELETE_EVENT_HANDLE => {
            let handle = u64_to_u32(req.arg0, "event_handle")?;
            (u64::from(host.delete_event_handle(pref, handle)?), 0)
        }
        other => return Err(format!("unexpected event op {other}")),
    };
    Ok((MvhResp::ok(value0, value1), Vec::new()))
}

fn dispatch_view_or_alignment_op(
    host: &VulkanHost,
    req: &MvhReq,
    payload: &[u8],
) -> Result<(MvhResp, Vec<u8>), String> {
    match req.op {
        OP_NEW_TEXTURE_VIEW => {
            let base_ref = u64_to_u32(req.arg0, "base_tex_ref")?;
            let raw_pf = u64_to_u32(req.arg1, "pixel_format")?;
            let (new_ref, idx, _) = host.new_texture_view(req.process_ref, base_ref, raw_pf)?;
            Ok((
                MvhResp::ok(u64::from(new_ref), idx.map_or(u64::MAX, u64::from)),
                Vec::new(),
            ))
        }
        OP_NEW_TEXTURE_VIEW_EX => {
            let view_req = decode_texture_view_ex_req(payload)?;
            let (new_ref, _, _) = host.new_texture_view_ex(req.process_ref, &view_req)?;
            Ok((MvhResp::ok(u64::from(new_ref), 0), Vec::new()))
        }
        OP_TEXTURE_ALIGNMENT => {
            let align = host.texture_alignment(
                req.process_ref,
                u64_to_u32(req.arg0, "alignment kind")?,
                u64_to_u32(req.arg1, "pixel_format")?,
            )?;
            Ok((MvhResp::ok(align, 0), Vec::new()))
        }
        other => Err(format!("unexpected view/alignment op {other}")),
    }
}

fn dispatch_pipeline_op(
    host: &Arc<VulkanHost>,
    finisher: &Arc<PipelineFinisher>,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    match req.op {
        OP_NEW_FUNCTION => dispatch_new_function(host, req, payload, t_req),
        OP_NEW_RENDER_PIPELINE => dispatch_new_render_pipeline(host, finisher, req, payload, t_req),
        OP_NEW_COMPUTE_PIPELINE => {
            dispatch_new_compute_pipeline(host, finisher, req, payload, t_req)
        }
        other => Err(format!("unexpected pipeline op {other}")),
    }
}

fn log_pipeline_trace(
    op_name: &str,
    process_ref: u64,
    ref_id: u32,
    lock_wait_us: u64,
    compile_us: u64,
    t_req: Option<Instant>,
) {
    if let Some(t0) = t_req {
        log_line(&format!(
            "FRAME_TRACE gpud_pipeline ts_wall_us={} op={op_name} process_ref={process_ref} ref={ref_id} lock_wait_us={lock_wait_us} compile_us={compile_us} total_us={}",
            now_wall_us(),
            elapsed_us(t0),
        ));
    }
}

fn dispatch_new_function(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let parsed = VulkanHost::parse_function_ir(payload)?;
    let compile_us = t_req.map_or(0, elapsed_us);
    let t_lock = t_req.map(|_| Instant::now());
    let (ref_id, name, stage) = host.insert_parsed_function(req.process_ref, parsed)?;
    let lock_wait_us = t_lock.map_or(0, elapsed_us);
    log_op(&format!(
        "xsim-gpud new_function process_ref={} ref={ref_id} name=\"{name}\" stage={stage:?}",
        req.process_ref
    ));
    log_pipeline_trace(
        "new_function",
        req.process_ref,
        ref_id,
        lock_wait_us,
        compile_us,
        t_req,
    );
    Ok((MvhResp::ok(u64::from(ref_id), 0), Vec::new()))
}

fn dispatch_new_render_pipeline(
    host: &Arc<VulkanHost>,
    finisher: &Arc<PipelineFinisher>,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let t_lock = t_req.map(|_| Instant::now());
    let (ref_id, label, prep, slot) =
        host.prepare_and_reserve_render_pipeline(req.process_ref, payload)?;
    let lock_wait_us = t_lock.map_or(0, elapsed_us);
    finisher.enqueue_compile_render(prep, slot, req.process_ref, ref_id);
    log_op(&format!(
        "xsim-gpud new_render_pipeline process_ref={} ref={ref_id} label=\"{label}\"",
        req.process_ref
    ));
    log_pipeline_trace(
        "new_render_pipeline",
        req.process_ref,
        ref_id,
        lock_wait_us,
        0,
        t_req,
    );
    Ok((MvhResp::ok(u64::from(ref_id), 0), Vec::new()))
}

fn dispatch_new_compute_pipeline(
    host: &Arc<VulkanHost>,
    finisher: &Arc<PipelineFinisher>,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let t_lock1 = t_req.map(|_| Instant::now());
    let prep: PreparedComputePipeline = host.prepare_compute_pipeline(req.process_ref, payload)?;
    let lock_wait1 = t_lock1.map_or(0, elapsed_us);
    let t_compile = t_req.map(|_| Instant::now());
    let compiled = VulkanHost::compile_compute_pipeline(prep)?;
    let compile_us = t_compile.map_or(0, elapsed_us);
    let t_lock2 = t_req.map(|_| Instant::now());
    let (ref_id, label, reply24, finish_state) =
        host.commit_compute_pipeline(req.process_ref, compiled)?;
    let lock_wait_us = lock_wait1.saturating_add(t_lock2.map_or(0, elapsed_us));
    finisher.enqueue_compute(finish_state);
    let max_threads = u16_le(&reply24, 8)?;
    let exec_width = u32_le(&reply24, 10)?;
    let static_tg_mem = u64_le(&reply24, 14)?;
    log_op(&format!(
        "xsim-gpud new_compute_pipeline process_ref={} ref={ref_id} label=\"{label}\" max_threads={max_threads} exec_width={exec_width} static_tg_mem={static_tg_mem}",
        req.process_ref
    ));
    log_pipeline_trace(
        "new_compute_pipeline",
        req.process_ref,
        ref_id,
        lock_wait_us,
        compile_us,
        t_req,
    );
    let rlen = usize_to_u32(reply24.len(), "reply24")?;
    Ok((
        MvhResp::ok_payload(u64::from(ref_id), 0, rlen),
        reply24.to_vec(),
    ))
}

fn dispatch_transfer_op(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    fd: Option<OwnedFd>,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    match req.op {
        OP_REPLACE_REGION => dispatch_replace_region(host, req, fd, payload, t_req),
        OP_GET_BYTES => dispatch_get_bytes(host, req, payload, t_req),
        OP_SYNC_BUFFER => dispatch_sync_buffer(host, req, payload, t_req),
        OP_SYNC_BUFFERS_BATCH => dispatch_sync_buffers_batch(host, req, payload, t_req),
        other => Err(format!("unexpected transfer op {other}")),
    }
}

fn dispatch_readback_iosurface(
    host: &Arc<VulkanHost>,
    surfaces: &Arc<Mutex<PresentedSurfaceRegistry>>,
    default_scope: u64,
    req: &MvhReq,
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let iosurface_id = u64_to_u32(req.arg0, "iosurface_id")?;
    let mut prep = {
        let client_scope = if req.process_ref != 0 {
            host.process_scope(req.process_ref)?
        } else {
            default_scope
        };
        host.prepare_readback_iosurface_scoped(client_scope, iosurface_id, req.arg1, req.arg2)?
    };
    let lock_wait_us = t_req.map_or(0, elapsed_us);
    let Some(ref mut prep) = prep else {
        return Ok((MvhResp::ok(0, 0), Vec::new()));
    };
    let t_op = t_req.map(|_| Instant::now());
    let pending = prep.take_pending_cbs();
    check_drain(host, &mut prep.deferred, &pending)?;
    let result = VulkanHost::finish_readback_iosurface(prep, surfaces);
    finish_deferred_after_wait(host, std::mem::take(&mut prep.deferred));
    let buf = result?;
    let buf_len = usize_to_u32(buf.len(), "readback_iosurface")?;
    if let (Some(t0), Some(t1)) = (t_req, t_op) {
        log_line(&format!(
            "FRAME_TRACE vulkan_lazy_readback ts_wall_us={} iosurface_id={iosurface_id} lock_wait_us={lock_wait_us} readback_us={} total_us={} bytes={buf_len}",
            now_wall_us(),
            elapsed_us(t1),
            elapsed_us(t0),
        ));
    }
    Ok((MvhResp::ok_payload(u64::from(buf_len), 0, buf_len), buf))
}

fn dispatch_release_iosurface(
    host: &Arc<VulkanHost>,
    default_scope: u64,
    req: &MvhReq,
) -> Result<(MvhResp, Vec<u8>), String> {
    let iosurface_id = u64_to_u32(req.arg0, "iosurface_id")?;
    let client_scope = if req.process_ref != 0 {
        host.process_scope(req.process_ref)?
    } else {
        default_scope
    };
    host.release_iosurface(client_scope, iosurface_id);
    Ok((MvhResp::ok(0, 0), Vec::new()))
}

fn lock_process<'a>(
    handle: &'a ProcessHandle,
    t_req: Option<Instant>,
    lock_wait_us: &mut u64,
) -> Result<TrackedGuard<'a, ProcessState>, String> {
    let start = t_req.map(|_| Instant::now());
    let proc = handle.lock()?;
    *lock_wait_us = lock_wait_us.saturating_add(start.map_or(0, elapsed_us));
    Ok(proc)
}

// Rebuild the snapshot after every wait. The process can retire, a buffer
// can be renamed, or a new submit can introduce another conflict.
fn with_ready_transfer<T, R>(
    handle: &ProcessHandle,
    t_req: Option<Instant>,
    prepare: impl Fn(&mut ProcessState) -> Result<(Vec<metal2vulkan_runtime::CommandBuffer>, T), String>,
    finish: impl FnOnce(&mut ProcessState, T) -> Result<R, String>,
) -> Result<(R, u64, Option<Instant>), String> {
    let mut lock_wait_us = 0;
    let mut attempt = 0_usize;
    loop {
        let mut proc = lock_process(handle, t_req, &mut lock_wait_us)?;
        let (pending, snapshot) = prepare(&mut proc)?;
        if !pending.is_empty() && attempt < MAX_LOCKED_OP_RETRIES {
            drop(proc);
            let _phase = phase("wait");
            VulkanHost::drain_cbs(&pending)?;
            attempt = attempt.saturating_add(1);
            continue;
        }
        if !pending.is_empty() {
            let _phase = phase("wait");
            VulkanHost::drain_cbs(&pending)?;
        }
        let t_op = t_req.map(|_| Instant::now());
        return Ok((finish(&mut proc, snapshot)?, lock_wait_us, t_op));
    }
}

fn sync_buffers_batch_locked(
    host: &Arc<VulkanHost>,
    process_ref: u64,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(u64, u32, u64, Option<Instant>), String> {
    let handle = host.process(process_ref)?;
    let ((bytes, count), lock_wait_us, t_op) = with_ready_transfer(
        &handle,
        t_req,
        |proc| host.prepare_sync_buffers_batch(proc, payload),
        |_, entries| VulkanHost::finish_sync_buffers_batch(&[], &entries),
    )?;
    Ok((bytes, count, lock_wait_us, t_op))
}

fn dispatch_sync_buffers_batch(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let (total_bytes, count, lock_wait_us, t_op) =
        sync_buffers_batch_locked(host, req.process_ref, payload, t_req)?;
    if let (Some(t0), Some(t1)) = (t_req, t_op) {
        log_line(&format!(
            "FRAME_TRACE vulkan_sync_buffers_batch ts_wall_us={} process_ref={} count={count} lock_wait_us={lock_wait_us} sync_us={} total_us={} bytes={total_bytes}",
            now_wall_us(),
            req.process_ref,
            elapsed_us(t1),
            elapsed_us(t0),
        ));
    }
    Ok((MvhResp::ok(total_bytes, u64::from(count)), Vec::new()))
}

struct ReplaceRegionShmemMeta {
    fd: OwnedFd,
    dev: u64,
    ino: u64,
    offset: u64,
    byte_len: u64,
    off_usize: usize,
    end_usize: usize,
}

fn parse_replace_region_shmem_meta(
    req: &MvhReq,
    fd: Option<OwnedFd>,
    payload: &[u8],
) -> Result<ReplaceRegionShmemMeta, String> {
    if payload.len() != 92 {
        return Err(format!(
            "replace_region with FLAG_HAS_SHMEM_FD expected 92 payload bytes, got {}",
            payload.len()
        ));
    }
    let Some(owned_fd) = fd else {
        return Err("replace_region missing shmem fd".to_owned());
    };
    let offset = req.arg1;
    let byte_len = req.arg2;
    if byte_len == 0 || byte_len > u64::from(MAX_INLINE_BYTES) {
        return Err(format!(
            "replace_region shmem byte_len {byte_len} out of bounds"
        ));
    }
    let off_usize =
        usize::try_from(offset).map_err(|_| "replace_region shmem offset overflow".to_owned())?;
    let end_usize = offset
        .checked_add(byte_len)
        .and_then(|end| usize::try_from(end).ok())
        .ok_or_else(|| "replace_region shmem range overflow".to_owned())?;
    let (dev, ino) = MmapReadOnly::stat_identity(&owned_fd)?;
    Ok(ReplaceRegionShmemMeta {
        fd: owned_fd,
        dev,
        ino,
        offset,
        byte_len,
        off_usize,
        end_usize,
    })
}

fn upload_replace_region_locked(
    host: &Arc<VulkanHost>,
    process_ref: u64,
    prep: &mut PreparedReplaceRegion,
    shmem_meta: Option<&ReplaceRegionShmemMeta>,
    newly_mapped: Option<Arc<MmapReadOnly>>,
    pixels: &[u8],
    t_req: Option<Instant>,
) -> Result<(u32, usize, Option<Instant>), String> {
    let pending = host.drain_replace_region_conflicts(process_ref, prep);
    check_drain(host, &mut prep.deferred, &pending)?;
    let mapping = shmem_meta
        .zip(newly_mapped)
        .map(|(meta, map)| (meta.dev, meta.ino, map));
    let t_op = t_req.map(|_| Instant::now());
    let result = host.process(process_ref).and_then(|handle| {
        let tex_ref = prep.tex_ref();
        let mut proc = handle.lock_after_drain(
            |proc| Ok(pending_for_texture(proc, tex_ref)),
            |pending| check_drain(host, &mut prep.deferred, pending),
        )?;
        VulkanHost::upload_prepared_region(&mut proc, prep, mapping, pixels)
    });
    finish_deferred_after_wait(host, std::mem::take(&mut prep.deferred));
    let (tex_ref, written) = result?;
    Ok((tex_ref, written, t_op))
}

fn dispatch_replace_region(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    fd: Option<OwnedFd>,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let shmem_meta = if (req.flags & FLAG_HAS_SHMEM_FD) != 0 {
        Some(parse_replace_region_shmem_meta(req, fd, payload)?)
    } else {
        None
    };
    let shm_lookup = shmem_meta.as_ref().map(|m| (m.dev, m.ino, m.end_usize));
    let mut prep: PreparedReplaceRegion =
        host.prepare_replace_region(req.process_ref, payload, shm_lookup)?;
    let lock_wait_us = t_req.map_or(0, elapsed_us);
    // Retire the snapshot before any fallible mmap or range validation.
    let pending = prep.take_pending_cbs();
    check_drain(host, &mut prep.deferred, &pending)?;
    finish_deferred_after_wait(host, std::mem::take(&mut prep.deferred));
    let mut newly_mapped: Option<Arc<MmapReadOnly>> = None;
    let map_guard: Option<Arc<MmapReadOnly>> = match &shmem_meta {
        Some(meta) => {
            if let Some(hit) = prep.cached_shm.as_ref() {
                Some(Arc::clone(hit))
            } else {
                let opened = Arc::new(MmapReadOnly::open(&meta.fd, meta.offset, meta.byte_len)?);
                newly_mapped = Some(Arc::clone(&opened));
                Some(opened)
            }
        }
        None => None,
    };
    let pixels = match (&shmem_meta, &map_guard) {
        (Some(meta), Some(mapped)) => slice_checked(
            mapped.as_slice(),
            meta.off_usize,
            meta.end_usize,
            "replace_region shmem pixels",
        )?,
        _ => slice_checked(payload, 92, payload.len(), "replace_region pixels")?,
    };
    let (tex_ref, written, t_op) = upload_replace_region_locked(
        host,
        req.process_ref,
        &mut prep,
        shmem_meta.as_ref(),
        newly_mapped,
        pixels,
        t_req,
    )?;
    drop(map_guard);
    if let (Some(t0), Some(t1)) = (t_req, t_op) {
        log_line(&format!(
            "FRAME_TRACE vulkan_replace_region ts_wall_us={} process_ref={} tex_ref={tex_ref} lock_wait_us={lock_wait_us} replace_us={} total_us={} bytes={written}",
            now_wall_us(),
            req.process_ref,
            elapsed_us(t1),
            elapsed_us(t0),
        ));
    }
    Ok((MvhResp::ok(u64::from(tex_ref), written as u64), Vec::new()))
}

fn dispatch_get_bytes(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let handle = host.process(req.process_ref)?;
    let ((tex_ref, buf), lock_wait_us, t_op) = with_ready_transfer(
        &handle,
        t_req,
        |proc| {
            let mut prep = host.prepare_get_bytes(proc, payload, req.arg0)?;
            Ok((prep.take_pending_cbs(), prep))
        },
        |_, prep| VulkanHost::finish_get_bytes(&prep),
    )?;
    let buf_len = usize_to_u32(buf.len(), "get_bytes")?;
    if let (Some(t0), Some(t1)) = (t_req, t_op) {
        log_line(&format!(
            "FRAME_TRACE vulkan_get_bytes ts_wall_us={} process_ref={} tex_ref={tex_ref} lock_wait_us={lock_wait_us} get_bytes_us={} total_us={} bytes={buf_len}",
            now_wall_us(),
            req.process_ref,
            elapsed_us(t1),
            elapsed_us(t0),
        ));
    }
    Ok((MvhResp::ok_payload(u64::from(tex_ref), 0, buf_len), buf))
}

fn dispatch_sync_buffer_to_shmem(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    buf_ref: u32,
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let handle = host.process(req.process_ref)?;
    let (copied, lock_wait_us, t_op) = with_ready_transfer(
        &handle,
        t_req,
        |proc| host.prepare_sync_buffer(proc, buf_ref, false),
        |proc, _| VulkanHost::finish_sync_buffer_to_shmem(proc, buf_ref),
    )?;
    if let (Some(t0), Some(t1)) = (t_req, t_op) {
        log_line(&format!(
            "FRAME_TRACE vulkan_sync_buffer ts_wall_us={} process_ref={} buf_ref={buf_ref} dir=out_shmem lock_wait_us={lock_wait_us} sync_us={} total_us={} bytes={copied}",
            now_wall_us(),
            req.process_ref,
            elapsed_us(t1),
            elapsed_us(t0),
        ));
    }
    Ok((MvhResp::ok(copied as u64, 0), Vec::new()))
}

fn sync_buffer_in_locked(
    host: &Arc<VulkanHost>,
    process_ref: u64,
    buf_ref: u32,
    offset: u64,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(usize, u64, Option<Instant>), String> {
    let handle = host.process(process_ref)?;
    with_ready_transfer(
        &handle,
        t_req,
        |proc| host.prepare_sync_buffer(proc, buf_ref, true),
        |_, buffer| VulkanHost::finish_sync_buffer_in(&[], &buffer, buf_ref, offset, payload),
    )
}

fn dispatch_sync_buffer(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>), String> {
    let buf_ref = u64_to_u32(req.arg0, "buffer_ref")?;
    if !matches!(req.arg1, 0 | 1) {
        return Err(format!("invalid sync_buffer direction {}", req.arg1));
    }
    if req.arg1 == 1 && !payload.is_empty() {
        return Err("sync_buffer dir=out does not accept request payload".to_owned());
    }
    if req.arg1 == 1 && (req.flags & FLAG_SYNC_TO_SHMEM) != 0 {
        return dispatch_sync_buffer_to_shmem(host, req, buf_ref, t_req);
    }
    if req.arg1 == 0 {
        let (written, lock_wait_us, t_op) =
            sync_buffer_in_locked(host, req.process_ref, buf_ref, req.arg2, payload, t_req)?;
        if let (Some(t0), Some(t1)) = (t_req, t_op) {
            log_line(&format!(
                "FRAME_TRACE vulkan_sync_buffer ts_wall_us={} process_ref={} buf_ref={buf_ref} dir=in lock_wait_us={lock_wait_us} sync_us={} total_us={} bytes={written}",
                now_wall_us(),
                req.process_ref,
                elapsed_us(t1),
                elapsed_us(t0),
            ));
        }
        return Ok((MvhResp::ok(written as u64, 0), Vec::new()));
    }
    let handle = host.process(req.process_ref)?;
    let (bytes, lock_wait_us, t_op) = with_ready_transfer(
        &handle,
        t_req,
        |proc| host.prepare_sync_buffer(proc, buf_ref, false),
        |_, buffer| VulkanHost::finish_sync_buffer_out(&[], &buffer, buf_ref, req.arg2),
    )?;
    let bytes_len = usize_to_u32(bytes.len(), "sync_buffer_out")?;
    if let (Some(t0), Some(t1)) = (t_req, t_op) {
        log_line(&format!(
            "FRAME_TRACE vulkan_sync_buffer ts_wall_us={} process_ref={} buf_ref={buf_ref} dir=out lock_wait_us={lock_wait_us} sync_us={} total_us={} bytes={bytes_len}",
            now_wall_us(),
            req.process_ref,
            elapsed_us(t1),
            elapsed_us(t0),
        ));
    }
    Ok((
        MvhResp::ok_payload(u64::from(bytes_len), 0, bytes_len),
        bytes,
    ))
}

fn encode_submit_written_resources(
    written_buffers: &[u32],
    written_buf_tags: &[u32],
    written_textures: &[u32],
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((written_buffers.len() + written_textures.len()) * 4);
    for (&buf_ref, &tag) in written_buffers.iter().zip(written_buf_tags.iter()) {
        out.extend_from_slice(&(buf_ref | tag).to_le_bytes());
    }
    for tex_ref in written_textures {
        out.extend_from_slice(&tex_ref.to_le_bytes());
    }
    if out.len() > MAX_RESP_PAYLOAD {
        return Err(format!(
            "submit_command_buffer written resource list ({} bytes) exceeds MAX_RESP_PAYLOAD",
            out.len()
        ));
    }
    Ok(out)
}

struct SubmitWaitAccum {
    pipe: u64,
    prior: u64,
    lock: u64,
}

fn drain_submit_waits(
    prep: &PreparedSubmit,
    t_req: Option<Instant>,
    acc: &mut SubmitWaitAccum,
) -> Result<(), String> {
    let _phase = phase("wait");
    let t_pipe = t_req.map(|_| Instant::now());
    for slot in &prep.pending_pipelines {
        if let Err(_err) = slot.wait_ready() {}
    }
    acc.pipe = acc.pipe.saturating_add(t_pipe.map_or(0, elapsed_us));
    let t_wait = Instant::now();
    VulkanHost::drain_cbs(&prep.pending_cbs)?;
    acc.prior = acc.prior.saturating_add(elapsed_us(t_wait));
    Ok(())
}

fn finish_sync_writeback_step(
    host: &Arc<VulkanHost>,
    handle: &ProcessHandle,
    t_req: Option<Instant>,
    async_wb: bool,
    wb: &crate::backend::PendingSyncWriteback,
    acc: &SubmitWaitAccum,
) -> Result<(SubmitResult, Vec<u32>, u64, u64), String> {
    let sync = {
        let _phase = phase("wait");
        host.wait_sync_writeback(handle, wb)?
    };
    // Preserve the Metal error status and skip all writeback on failure.
    if sync.status != 4 {
        return Ok((sync, Vec::new(), acc.pipe, acc.lock));
    }
    let ((res, tags), lock_wait_us, _) = with_ready_transfer(
        handle,
        t_req,
        |proc| host.prepare_writeback(proc, &wb.gpu_written_buffers),
        |proc, ()| {
            let res = VulkanHost::finish_sync_writeback_deferred(proc, sync)?;
            let tags = if async_wb {
                res.gpu_written_buffers
                    .iter()
                    .map(|&r| VulkanHost::written_buffer_tag(proc, r))
                    .collect()
            } else {
                vec![0; res.gpu_written_buffers.len()]
            };
            Ok((res, tags))
        },
    )?;
    Ok((res, tags, acc.pipe, acc.lock.saturating_add(lock_wait_us)))
}

fn execute_submit_phases(
    host: &Arc<VulkanHost>,
    process_ref: u64,
    queue_ref: u32,
    seg_count: usize,
    payload: &[u8],
    async_wb: bool,
    t_req: Option<Instant>,
) -> Result<(SubmitResult, Vec<u32>, u64, u64), String> {
    let ref_bufs = crate::command_buffer::collect_referenced_buffer_refs(seg_count, payload);
    let mut acc = SubmitWaitAccum {
        pipe: 0,
        prior: 0,
        lock: 0,
    };
    let handle = host.process(process_ref)?;
    let mut attempt = 0_usize;
    loop {
        let mut proc = lock_process(&handle, t_req, &mut acc.lock)?;
        let prep = host.prepare_submit(&mut proc, ref_bufs.as_deref(), seg_count, payload)?;
        if prep.needs_wait() {
            if attempt < MAX_LOCKED_OP_RETRIES {
                drop(proc);
                drain_submit_waits(&prep, t_req, &mut acc)?;
                attempt = attempt.saturating_add(1);
                continue;
            }
            drain_submit_waits(&prep, t_req, &mut acc)?;
        }
        let mut completed = DeferredReleases::default();
        let outcome = host.encode_and_commit_submit(
            &mut proc,
            queue_ref,
            seg_count,
            payload,
            async_wb,
            &prep.dirty_shmem,
            acc.prior,
            prep.prep_us,
            &mut completed,
        );
        drop(proc);
        if let Ok(SubmitStepOutcome::Done(_, _, pending)) = &outcome
            && !pending.is_empty()
        {
            check_drain(host, &mut completed, pending)?;
        }
        finish_deferred_after_wait(host, completed);
        return match outcome? {
            SubmitStepOutcome::Done(res, mask, _) => Ok((res, mask, acc.pipe, acc.lock)),
            SubmitStepOutcome::NeedSyncWriteback(wb) => {
                finish_sync_writeback_step(host, &handle, t_req, async_wb, &wb, &acc)
            }
        };
    }
}

fn dispatch_submit_command_buffer(
    host: &Arc<VulkanHost>,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>, Option<DeferredTrace>), String> {
    let queue_ref = u64_to_u32(req.arg0, "queue_ref")?;
    let cb_ref = u64_to_u32(req.arg1, "cmd_buf_ref")?;
    let seg_count = usize::try_from(req.arg2)
        .map_err(|_| format!("segment_count {} exceeds usize", req.arg2))?;
    let async_wb = (req.flags & FLAG_ASYNC_SHMEM_WRITEBACK) != 0;
    let (res, shmem_written_mask, pipe_wait_us, lock_wait_us) = execute_submit_phases(
        host,
        req.process_ref,
        queue_ref,
        seg_count,
        payload,
        async_wb,
        t_req,
    )?;
    let written_buf = res.gpu_written_buffers.len();
    let written_tex = res.gpu_written_textures.len();
    let out = encode_submit_written_resources(
        &res.gpu_written_buffers,
        &shmem_written_mask,
        &res.gpu_written_textures,
    )?;
    let out_len = usize_to_u32(out.len(), "written_resources")?;
    let trace = t_req.map(|t0| DeferredTrace::VulkanHost {
        process_ref: req.process_ref,
        queue_ref,
        cb_ref,
        seg_count,
        passes: res.passes,
        draws: res.draws,
        blits: res.blits,
        dispatches: res.dispatches,
        written_tex,
        written_buf,
        pipe_wait_us,
        lock_wait_us,
        prep_us: res.prep_us,
        sync_in_us: res.sync_in_us,
        encode_us: res.encode_us,
        wait_us: res.wait_us,
        sync_out_us: res.sync_out_us,
        total_us: elapsed_us(t0),
        status: res.status,
    });
    Ok((
        MvhResp::ok_payload(u64::from(res.status), u64::from(res.error), out_len),
        out,
        trace,
    ))
}

fn dispatch_get_presented_dmabuf(
    displays: &Arc<DisplayRouter>,
    default_scope: u64,
    req: &MvhReq,
    out_fd: &mut Option<OwnedFd>,
) -> (MvhResp, Vec<u8>) {
    let client_scope = if req.process_ref != 0 {
        req.process_ref
    } else {
        default_scope
    };
    let res = u64_to_u32(req.arg2, "display_id").and_then(|display_id| {
        let signal = displays.signal_for(client_scope, display_id);
        export_presented_dmabuf_since(&signal, req.arg0, req.arg1)
    });
    ok_or_err(
        req,
        res.map(|(fd_opt, desc)| {
            *out_fd = fd_opt;
            let seq = u64_le(&desc, 0).unwrap_or(0);
            let has_fd = u64::from(out_fd.is_some());
            let len = usize_to_u32(desc.len(), "dmabuf_desc").unwrap_or(56);
            (MvhResp::ok_payload(seq, has_fd, len), desc.to_vec())
        }),
    )
}

fn dispatch_present_iosurface(
    host: &Arc<VulkanHost>,
    displays: &Arc<DisplayRouter>,
    default_scope: u64,
    req: &MvhReq,
    payload: &[u8],
    t_req: Option<Instant>,
) -> Result<(MvhResp, Vec<u8>, Option<DeferredTrace>), String> {
    let iosurface_id = u64_to_u32(req.arg0, "iosurface_id")?;
    let present_req =
        crate::display::DisplayPresenter::decode_present_req(req.arg1, req.arg2, payload)?;
    let (client_scope, prep_opt) = {
        let client_scope = if req.process_ref != 0 {
            host.process_scope(req.process_ref)?
        } else {
            default_scope
        };
        let prep = host.prepare_present_iosurface(client_scope, iosurface_id);
        (client_scope, prep)
    };
    let lock_wait_us = t_req.map_or(0, elapsed_us);
    let t_op = t_req.map(|_| Instant::now());
    let (gpu_direct, stats) = if let Some(mut prep) = prep_opt {
        check_drain(host, &mut prep.deferred, &prep.pending_cbs)?;
        finish_deferred_after_wait(host, prep.deferred);
        let disp = displays.presenter_for(client_scope, present_req.display_id)?;
        let s = disp
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .present_iosurface(&prep.src_tex, &present_req)?;
        (1u32, Some(s))
    } else {
        (0u32, None)
    };
    let trace = if let (Some(t0), Some(t1)) = (t_req, t_op) {
        let (is_full, has_dmabuf, shm_queued, rect_bytes) = stats
            .map_or((false, false, false, 0), |s| {
                (s.is_full, s.has_dmabuf, s.shm_queued, s.rect_bytes)
            });
        Some(DeferredTrace::GpudPresent {
            iosurface_id,
            seq: req.arg1,
            gpu_direct,
            is_full,
            has_dmabuf,
            shm_queued,
            rect_bytes,
            lock_wait_us,
            present_us: elapsed_us(t1),
            total_us: elapsed_us(t0),
        })
    } else {
        None
    };
    Ok((
        MvhResp::ok(req.arg1, u64::from(gpu_direct)),
        Vec::new(),
        trace,
    ))
}

fn parse_bind_endpoint_payload(
    payload: &[u8],
) -> Result<(PathBuf, Option<PathBuf>, Option<PathBuf>), String> {
    let text = std::str::from_utf8(payload)
        .map_err(|_| "bind_device_endpoint payload must be UTF-8".to_owned())?;
    let mut lines = text.lines();
    let gpud_raw = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "bind_device_endpoint missing gpud_socket path".to_owned())?;
    let shm = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let disp = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    Ok((PathBuf::from(gpud_raw), shm, disp))
}

fn retire_scope_resources(handles: &ServerHandles, client_scope: u64) {
    handles.displays.unregister_scope_target(client_scope);
    for pref in handles.host.processes_in_scope(client_scope) {
        let detached = handles.host.detach_process(pref);
        if let Some((proc_state, delta)) = detached {
            retire_detached_process(&handles.host, &handles.surfaces, pref, proc_state, delta);
        }
    }
    let extra_indices = handles
        .surfaces
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .purge_scope(client_scope);
    for index in extra_indices {
        handles.host.release_unused_texture_index(index);
    }
}

fn stop_bound_endpoint(mut ep: BoundEndpoint) {
    drop(ep.stop);
    cleanup_socket(&ep.socket_path);
    if let Some(handle) = ep.handle.take() {
        join_worker(handle);
    }
}

fn dispatch_bind_device_endpoint(
    handles: &ServerHandles,
    req: &MvhReq,
    payload: &[u8],
) -> Result<(MvhResp, Vec<u8>), String> {
    let client_scope = req.arg0;
    if client_scope == 0 {
        return Err("bind_device_endpoint requires non-zero client_scope in arg0".to_owned());
    }
    if handles.device_lost.load(Ordering::Acquire) {
        return Err("xsim-gpud vulkan device lost; restart required".to_owned());
    }
    let (gpud_sock, shm_path, disp_sock) = parse_bind_endpoint_payload(payload)?;
    let prev = {
        handles
            .endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&client_scope)
    };
    if let Some(old_ep) = prev {
        notify_scope_change();
        stop_bound_endpoint(old_ep);
        retire_scope_resources(handles, client_scope);
    }
    let (stop, wake) = UnixStream::pair().map_err(|e| format!("scope wake socket: {e}"))?;
    let listener = bind_socket(&gpud_sock)?;
    handles
        .displays
        .register_scope_target(client_scope, shm_path, disp_sock);
    let handles_c = handles.clone();
    let accept_handle = thread::Builder::new()
        .name(format!("gpud-scope-{client_scope}"))
        .spawn(move || {
            accept_loop_until(&listener, &handles_c, client_scope, &wake, None);
        })
        .map_err(|e| {
            cleanup_socket(&gpud_sock);
            handles.displays.unregister_scope_target(client_scope);
            format!("spawn scoped gpud acceptor failed: {e}")
        })?;
    let endpoint = BoundEndpoint {
        stop,
        socket_path: gpud_sock,
        handle: Some(accept_handle),
    };
    let mut endpoints = handles
        .endpoints
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if SHUTDOWN.load(Ordering::Acquire) {
        drop(endpoints);
        stop_bound_endpoint(endpoint);
        retire_scope_resources(handles, client_scope);
        return Err("xsim-gpud shutting down".to_owned());
    }
    endpoints.insert(client_scope, endpoint);
    drop(endpoints);
    notify_scope_change();
    let reg_id = handles.host.registry_id();
    Ok((MvhResp::ok(client_scope, reg_id), Vec::new()))
}

fn dispatch_unbind_device_endpoint(
    handles: &ServerHandles,
    req: &MvhReq,
) -> Result<(MvhResp, Vec<u8>), String> {
    let client_scope = req.arg0;
    if client_scope == 0 {
        return Err("unbind_device_endpoint requires non-zero client_scope in arg0".to_owned());
    }
    let removed = handles
        .endpoints
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&client_scope);
    let had_ep = removed.is_some();
    if let Some(ep) = removed {
        notify_scope_change();
        stop_bound_endpoint(ep);
    }
    retire_scope_resources(handles, client_scope);
    Ok((MvhResp::ok(u64::from(had_ep), 0), Vec::new()))
}

fn shutdown_all_bound_endpoints(handles: &ServerHandles) {
    let endpoints: Vec<(u64, BoundEndpoint)> = {
        let mut guard = handles
            .endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *guard).into_iter().collect()
    };
    for (scope, ep) in endpoints {
        stop_bound_endpoint(ep);
        retire_scope_resources(handles, scope);
    }
}

// Use the request's explicit scope where available. Resolving a process
// reference here would block on the very host lock we need to observe.
fn dispatch_scope(req: &MvhReq, conn_scope: u64) -> u64 {
    match req.op {
        OP_SET_CLIENT_SCOPE | OP_BIND_DEVICE_ENDPOINT | OP_UNBIND_DEVICE_ENDPOINT => req.arg0,
        OP_NEW_PROCESS if req.arg0 != 0 => req.arg0,
        OP_GET_PRESENTED_DMABUF if req.process_ref != 0 => req.process_ref,
        _ => conn_scope,
    }
}

fn handle_client_scoped(stream: &UnixStream, handles: &ServerHandles, initial_scope: u64) {
    let mut session = ConnectionSession::new_with_scope(handles.clone(), initial_scope);
    let mut req_payload = Vec::new();
    while !SHUTDOWN.load(Ordering::Acquire) {
        match recv_req_into(stream, &mut req_payload) {
            Ok(Some((req, fd))) => {
                let guard = handles.in_flight.track(
                    WatchKey::Socket(stream.as_raw_fd()),
                    WatchOp::Rpc(req.op),
                    dispatch_scope(&req, session.conn_scope),
                    req.process_ref,
                    Instant::now(),
                );
                let (resp, resp_payload, resp_fd, deferred_trace) = guard.dispatch(|| {
                    if req.op == OP_LISTEN_EVENTS {
                        let listening = handles.host.listen_events(req.process_ref, stream);
                        let reply = listening.map(|()| (MvhResp::ok(0, 0), Vec::new()));
                        let (resp, resp_payload) = ok_or_err(&req, reply);
                        return (resp, resp_payload, None, None);
                    }
                    dispatch_request(handles, &mut session, &req, fd, &req_payload)
                });
                if req_payload.capacity() > 4 * 1024 * 1024 && req_payload.len() < 64 * 1024 {
                    req_payload.clear();
                    req_payload.shrink_to(64 * 1024);
                }
                let sent = send_resp_with_fd(
                    stream,
                    &resp,
                    &resp_payload,
                    resp_fd.as_ref().map(AsRawFd::as_raw_fd),
                );
                drop(guard);
                if let Some(tr) = deferred_trace {
                    tr.emit();
                }
                if let Err(e) = sent {
                    log_line(&format!("xsim-gpud client send_resp failed: {e}"));
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                if e.kind() == ErrorKind::InvalidData {
                    let _guard = handles.in_flight.track(
                        WatchKey::Socket(stream.as_raw_fd()),
                        WatchOp::InvalidFrame,
                        session.conn_scope,
                        0,
                        Instant::now(),
                    );
                    let (resp, resp_payload) = MvhResp::err(1, &e.to_string());
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "best-effort error reply on malformed client frame"
                    )]
                    {
                        let _ = send_resp(stream, &resp, &resp_payload);
                    }
                }
                log_line(&format!("xsim-gpud client recv_req failed: {e}"));
                break;
            }
        }
    }
}

struct ClientWorker {
    // Never keep a disconnected socket alive while waiting for another accept.
    stream: Weak<UnixStream>,
    handle: JoinHandle<()>,
}

fn reap_finished(workers: &mut Vec<ClientWorker>) {
    let mut active = Vec::with_capacity(workers.len());
    for worker in workers.drain(..) {
        if worker.handle.is_finished() {
            join_worker(worker.handle);
        } else {
            active.push(worker);
        }
    }
    *workers = active;
}

fn stop_clients(workers: Vec<ClientWorker>) {
    // The acceptor owns the complete list, including a connect racing stop.
    // Shutdown also interrupts partial frames and replies to stalled readers.
    for worker in &workers {
        if let Some(stream) = worker.stream.upgrade()
            && let Err(err) = stream.shutdown(std::net::Shutdown::Both)
        {
            log_line(&format!("xsim-gpud client shutdown failed: {err}"));
        }
    }
    for worker in workers {
        join_worker(worker.handle);
    }
}

fn notify_scope_change() {
    if let Some(mut wake) = CONTROL_WAKE.get()
        && let Err(err) = wake.write_all(&[1])
        // A full socket already has a pending notification.
        && err.kind() != ErrorKind::WouldBlock
        && !SHUTDOWN.load(Ordering::Acquire)
    {
        log_line(&format!("xsim-gpud scope notification failed: {err}"));
    }
}

enum ListenerEvent {
    Accepted(UnixStream),
    Recheck,
    ScopesChanged,
    Stop,
}

fn wait_for_listener(
    listener: &UnixListener,
    wake: &UnixStream,
    timeout_ms: i32,
) -> io::Result<ListenerEvent> {
    let entry = |fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut fds = [entry(listener.as_raw_fd()), entry(wake.as_raw_fd())];
    // SAFETY: fds contains two initialized, writable pollfd entries.
    if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let [_, notification] = fds;
    if notification.revents != 0 {
        return read_wake(wake);
    }
    // Try accept even at the idle deadline so a queued connection can bind.
    match listener.accept() {
        Ok((stream, _)) => Ok(ListenerEvent::Accepted(stream)),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(ListenerEvent::Recheck),
        Err(e) => Err(e),
    }
}

fn read_wake(mut wake: &UnixStream) -> io::Result<ListenerEvent> {
    match wake.read(&mut [0; 256]) {
        Ok(0) => Ok(ListenerEvent::Stop),
        Ok(_) => Ok(ListenerEvent::ScopesChanged),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
            ) =>
        {
            Ok(ListenerEvent::Recheck)
        }
        Err(e) => Err(e),
    }
}

// A queued connection keeps the listener readable under EMFILE. Wait only on
// the wake socket, using a timed read so even a failing poll cannot spin.
fn wait_for_retry(wake: &UnixStream, timeout_ms: i32, first_failure: bool) -> ListenerEvent {
    const RETRY: Duration = Duration::from_millis(100);
    let delay = u64::try_from(timeout_ms).map_or(RETRY, |ms| Duration::from_millis(ms).min(RETRY));
    if delay.is_zero() {
        return ListenerEvent::Recheck;
    }
    match wake
        .set_read_timeout(Some(delay))
        .and_then(|()| read_wake(wake))
    {
        Ok(event) => event,
        Err(err) => {
            if first_failure {
                log_line(&format!("xsim-gpud listener wake failed: {err}"));
            }
            thread::sleep(delay);
            ListenerEvent::Recheck
        }
    }
}

struct IdleTimer {
    timeout: Duration,
    since: Option<Instant>,
}

impl IdleTimer {
    fn new(timeout: Duration, now: Instant) -> Self {
        Self {
            timeout,
            since: Some(now),
        }
    }

    fn poll_timeout(&self, now: Instant) -> i32 {
        self.since.map_or(-1, |since| {
            let left = self.timeout.saturating_sub(now.duration_since(since));
            i32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
        })
    }

    fn expired(&mut self, now: Instant, idle: bool) -> bool {
        if !idle {
            self.since = None;
            return false;
        }
        now.duration_since(*self.since.get_or_insert(now)) >= self.timeout
    }
}

fn accept_loop_until(
    listener: &UnixListener,
    handles: &ServerHandles,
    initial_scope: u64,
    wake: &UnixStream,
    mut timer: Option<IdleTimer>,
) {
    let mut workers = Vec::new();
    let mut failed = false;
    while !SHUTDOWN.load(Ordering::Acquire) {
        let timeout_ms = || {
            timer
                .as_ref()
                .map_or(-1, |t| t.poll_timeout(Instant::now()))
        };
        let event = match wait_for_listener(listener, wake, timeout_ms()) {
            Ok(event) => {
                failed = false;
                event
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                if !failed {
                    log_line(&format!("xsim-gpud listener failed, retrying: {e}"));
                }
                let event = wait_for_retry(wake, timeout_ms(), !failed);
                failed = true;
                event
            }
        };
        match event {
            ListenerEvent::Stop => break,
            ListenerEvent::Recheck => {}
            ListenerEvent::ScopesChanged => {
                // A bind and unbind may have coalesced into one wakeup.
                if let Some(timer) = &mut timer {
                    timer.since = None;
                }
            }
            ListenerEvent::Accepted(stream) => {
                if let Some(timer) = &mut timer {
                    timer.since = None;
                }
                reap_finished(&mut workers);
                let client_handles = handles.clone();
                let stream = Arc::new(stream);
                let weak = Arc::downgrade(&stream);
                let spawned = thread::Builder::new()
                    .name("xsim-gpud-client".to_owned())
                    .spawn(move || handle_client_scoped(&stream, &client_handles, initial_scope));
                match spawned {
                    Ok(handle) => workers.push(ClientWorker {
                        stream: weak,
                        handle,
                    }),
                    Err(e) => log_line(&format!("failed to spawn client thread: {e}")),
                }
            }
        }
        if let Some(timer) = &mut timer {
            let endpoints = handles
                .endpoints
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            if timer.expired(now, endpoints.is_empty()) {
                // Serialize expiry with endpoint publication so a late bind cannot succeed.
                SHUTDOWN.store(true, Ordering::Release);
                break;
            }
        }
    }
    stop_clients(workers);
}

fn log_cache_metrics(metrics: &metal2vulkan_runtime::Metrics) {
    let translations = metrics.translations;
    let translations_loaded = metrics.translations_loaded;
    let translation_ms = metrics.translation_nanos / 1_000_000;
    let render_records_read = metrics.render_records_read;
    let render_records_stale = metrics.render_records_stale;
    let creations_before_seed = metrics.creations_before_seed;
    let finished_pipelines = metrics.finished_pipelines;
    let finished_ms = metrics.finished_pipeline_nanos / 1_000_000;
    let failed_finishes = metrics.failed_finishes;
    let first_use_unfinished_waits = metrics.first_use_unfinished_waits;
    let first_use_wait_ms = metrics.first_use_unfinished_wait_nanos / 1_000_000;
    let cache_writes_dropped = metrics.cache_writes_dropped;
    let cache_bytes_written = metrics.cache_bytes_written;
    log_line(&format!(
        "FRAME_TRACE gpud_cache_metrics translations={translations} translations_loaded={translations_loaded} translation_ms={translation_ms} render_records_read={render_records_read} render_records_stale={render_records_stale} creations_before_seed={creations_before_seed} finished_pipelines={finished_pipelines} finished_ms={finished_ms} failed_finishes={failed_finishes} first_use_unfinished_waits={first_use_unfinished_waits} first_use_wait_ms={first_use_wait_ms} cache_writes_dropped={cache_writes_dropped} cache_bytes_written={cache_bytes_written}"
    ));
}

fn log_shutdown_metrics(host: &VulkanHost) {
    let import_snap = host.import_metrics();
    log_cache_metrics(&host.device_metrics());
    log_line(&format!(
        "FRAME_TRACE gpud_import_metrics dmabuf_direct={} udmabuf={} host_ptr={} coherence_fallback={} shared_copy={}",
        import_snap.dmabuf_direct_imports,
        import_snap.udmabuf_promoted_imports,
        import_snap.host_pointer_imports,
        import_snap.coherence_fallbacks,
        import_snap.shared_copy_fallbacks,
    ));
}

/// Run the host `xsim-gpud` Unix-domain daemon until idle expiry, `SIGINT` or `SIGTERM`.
///
/// # Errors
/// Returns an error if Vulkan setup, socket binding, signal handler registration, or worker join fails.
pub fn run_daemon(args: &DaemonArgs) -> Result<ExitCode, String> {
    QUIET_MODE.store(args.quiet, Ordering::Relaxed);
    FRAME_TRACE.store(args.frame_trace, Ordering::Relaxed);
    let wake = install_signal_handlers()?;
    #[cfg(target_os = "linux")]
    configure_ksm(args.enable_ksm, enable_memory_merge);

    let host = VulkanHost::open_for_uuid(
        args.cache_dir.clone(),
        args.backend,
        args.device_uuid,
        args.max_in_flight,
        args.quota,
        args.shm_path.clone(),
        args.display_socket.clone(),
        args.frame_trace,
    )?;
    let summary = host.device_summary().clone();
    let vendor_profile = host.vendor_import_profile();
    let max_tg_mem = host.max_threadgroup_memory_length();
    let wg = host.max_compute_workgroup_size();
    let listener = bind_socket(&args.socket_path)?;
    let host = Arc::new(host);
    let handles = ServerHandles::from_host(Arc::clone(&host));
    let watchdog = handles
        .in_flight
        .spawn_watchdog(WATCHDOG_TICK)
        .inspect_err(|_| cleanup_socket(&args.socket_path))?;

    log_line(&format!(
        "xsim-gpud ready socket={} device=\"{}\" type={} backend={} uuid={} registry_id=0x{:x} vendor={:?} dmabuf_support={:?} max_in_flight={} max_tg_mem={max_tg_mem} workgroup=[{},{},{}]",
        args.socket_path.display(),
        summary.name,
        summary.device_type,
        summary.backend.as_str(),
        summary.device_uuid,
        summary.registry_id,
        vendor_profile.vendor,
        vendor_profile.dma_buf_support,
        args.max_in_flight,
        wg[0],
        wg[1],
        wg[2],
    ));

    let timer = args
        .idle_timeout_secs
        .map(|secs| IdleTimer::new(Duration::from_secs(secs), Instant::now()));
    accept_loop_until(&listener, &handles, 0, &wake, timer);
    drop(listener);
    shutdown_all_bound_endpoints(&handles);
    // Keep the watchdog running while publishers finish their queued GPU waits.
    handles.displays.shutdown_all();
    let watchdog_result = handles.in_flight.stop_watchdog(watchdog);
    drop(handles);
    let host_val = Arc::try_unwrap(host)
        .map_err(|_| "internal error: client threads still hold VulkanHost".to_owned())?;
    if FRAME_TRACE.load(Ordering::Relaxed) {
        log_shutdown_metrics(&host_val);
    }
    let idle = host_val.shutdown();
    cleanup_socket(&args.socket_path);
    log_line(&format!("xsim-gpud shutdown idle={idle}"));

    if !idle {
        // SAFETY: `Device::quiesce` returned false; `_exit` avoids dropping an unquiesced Vulkan device.
        unsafe { libc::_exit(0) }
    }
    watchdog_result.map(|()| ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::LIVE_VULKAN_LOCK;
    use crate::backend::tests::{
        TEST_SOLID_FRAGMENT_AIR, TEST_SOLID_VERTEX_AIR, build_test_blit_copy_tex_to_buf_cmd,
        build_test_render_pass_clear_cmd, build_test_segment_block, make_cmd_packet,
        pack_test_segments,
    };
    use crate::config::BackendPreference;
    use crate::protocol::{MVH_MAGIC, RESP_SIZE, create_memfd_with_bytes, send_req_with_fds};

    #[test]
    fn listener_backoff_observes_scope_changes_stop_and_expired_deadlines() {
        let (mut notify, wake) = UnixStream::pair().unwrap();
        assert!(matches!(
            wait_for_retry(&wake, 0, true),
            ListenerEvent::Recheck
        ));
        notify.write_all(&[1]).unwrap();
        assert!(matches!(
            wait_for_retry(&wake, -1, true),
            ListenerEvent::ScopesChanged
        ));
        drop(notify);
        assert!(matches!(
            wait_for_retry(&wake, -1, true),
            ListenerEvent::Stop
        ));
    }

    #[test]
    fn idle_expiry_requires_a_full_interval_without_device_scopes() {
        let start = Instant::now();
        let ttl = Duration::from_secs(3);
        let mut timer = IdleTimer::new(ttl, start);
        assert_eq!(timer.poll_timeout(start + Duration::from_micros(999)), 3000);
        assert!(!timer.expired(start + ttl, false));
        assert_eq!(timer.poll_timeout(start + ttl), -1);
        assert!(!timer.expired(start + ttl * 2, true));
        assert!(!timer.expired(start + ttl * 3, false));
        assert!(!timer.expired(start + ttl * 4, true));
        assert_eq!(timer.poll_timeout(start + ttl * 4), 3000);
        assert!(timer.expired(start + ttl * 5, true));
        assert_eq!(timer.poll_timeout(start + ttl * 5), 0);
    }

    #[test]
    fn watchdog_ignores_fast_and_finished_dispatches() {
        let ops = InFlightOps::default();
        let start = Instant::now();
        let threshold = Duration::from_millis(3);
        let scan = |ms| {
            ops.state
                .lock()
                .unwrap()
                .scan(threshold, &[1, 5], start + Duration::from_millis(ms))
        };
        let guard = ops.track(WatchKey::Socket(3), WatchOp::Rpc(OP_PING), 1, 17, start);
        assert_eq!(scan(2), Vec::<String>::new());
        drop(guard);
        assert_eq!(scan(10), Vec::<String>::new());
        let fail = || -> Result<(), ()> {
            let _guard = ops.track(
                WatchKey::Socket(3),
                WatchOp::Rpc(OP_NEW_BUFFER),
                2,
                17,
                start,
            );
            Err(())
        };
        assert!(fail().is_err());
        assert_eq!(scan(20), Vec::<String>::new());
    }

    #[test]
    fn watchdog_reports_stalled_rpc_once_per_milestone() {
        let ops = InFlightOps::default();
        let start = Instant::now();
        let _guard = ops.track(
            WatchKey::Socket(3),
            WatchOp::Rpc(OP_PRESENT_IOSURFACE),
            42,
            17,
            start,
        );
        let scan = |ms| {
            ops.state.lock().unwrap().scan(
                WATCHDOG_THRESHOLD,
                WATCHDOG_MILESTONES_MS,
                start + Duration::from_millis(ms),
            )
        };
        for ms in [2_000, 5_000, 10_000, 30_000, 60_000, 120_000, 180_000] {
            assert_eq!(scan(ms - 1), Vec::<String>::new());
            assert_eq!(
                scan(ms),
                [format!(
                    "xsim-gpud watchdog slow op=OP_PRESENT_IOSURFACE(21) scope=42 process_ref=17 elapsed_ms={ms} phase=dispatch lock=none holder=none"
                )]
            );
            assert_eq!(scan(ms), Vec::<String>::new());
            assert_eq!(scan(ms + 1), Vec::<String>::new());
        }
        assert_eq!(scan(360_100).len(), 1);
        assert_eq!(scan(361_100), Vec::<String>::new());
    }

    #[test]
    fn watchdog_keeps_same_scope_dispatches_independent_across_connections() {
        let ops = InFlightOps::default();
        let start = Instant::now();
        let scan = |ms| {
            ops.state.lock().unwrap().scan(
                Duration::from_millis(2),
                &[2, 5],
                start + Duration::from_millis(ms),
            )
        };
        let first = ops.track(
            WatchKey::Socket(3),
            WatchOp::Rpc(OP_SUBMIT_COMMAND_BUFFER),
            7,
            17,
            start,
        );
        let second = ops.track(
            WatchKey::Socket(4),
            WatchOp::Rpc(OP_SUBMIT_COMMAND_BUFFER),
            7,
            17,
            start,
        );
        assert_eq!(scan(2).len(), 2);
        drop(first);
        let reused = ops.track(
            WatchKey::Socket(3),
            WatchOp::Rpc(OP_PING),
            9,
            17,
            start + Duration::from_millis(2),
        );
        assert_eq!(
            scan(4),
            [
                "xsim-gpud watchdog slow op=OP_PING(0) scope=9 process_ref=17 elapsed_ms=2 phase=dispatch lock=none holder=none"
            ]
        );
        drop(reused);
        assert_eq!(
            scan(5),
            [
                "xsim-gpud watchdog slow op=OP_SUBMIT_COMMAND_BUFFER(16) scope=7 process_ref=17 elapsed_ms=5 phase=dispatch lock=none holder=none"
            ]
        );
        drop(second);
        assert_eq!(scan(60_005), Vec::<String>::new());
    }

    #[test]
    fn watchdog_attributes_a_waiter_to_the_process_lock_holder() {
        let ops = InFlightOps::default();
        let start = Instant::now();
        let owner = ops.track(
            WatchKey::Socket(4),
            WatchOp::Rpc(OP_SUBMIT_COMMAND_BUFFER),
            7,
            17,
            start,
        );
        let waiter = ops.track(
            WatchKey::Socket(5),
            WatchOp::Rpc(OP_DELETE_OBJECT),
            7,
            17,
            start,
        );
        let lock = Mutex::new(());
        let target = LockTarget::Process(17);
        thread::scope(|scope| {
            owner.dispatch(|| {
                let _held = tracked_lock(&lock, target);
                let _phase = phase("wait");
                scope.spawn(|| waiter.dispatch(|| drop(tracked_lock(&lock, target))));
                let deadline = Instant::now() + Duration::from_secs(5);
                while waiter.context.lock().unwrap().waiting != Some(target) {
                    assert!(Instant::now() < deadline);
                    thread::yield_now();
                }
                let lines = ops.state.lock().unwrap().scan(
                    WATCHDOG_THRESHOLD,
                    WATCHDOG_MILESTONES_MS,
                    start + WATCHDOG_THRESHOLD,
                );
                let line = lines
                    .iter()
                    .find(|line| line.contains("op=OP_DELETE_OBJECT"))
                    .unwrap();
                assert!(
                    line.contains(
                        "process_ref=17 elapsed_ms=2000 phase=proc_lock lock=process(17)"
                    )
                );
                assert!(
                    line.contains("holder=OP_SUBMIT_COMMAND_BUFFER(16) process_ref=17 phase=wait")
                );
            });
        });
    }

    #[test]
    fn watchdog_attributes_process_try_lock_only_while_held() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = open_single_client_quota_host();
        let pref = host.new_process();
        let handle = host.process(pref).unwrap();
        let ops = InFlightOps::default();
        let start = Instant::now();
        let owner = ops.track(
            WatchKey::Socket(3),
            WatchOp::Rpc(OP_NEW_TEXTURE),
            0,
            pref,
            start,
        );
        let contender = ops.track(
            WatchKey::Socket(4),
            WatchOp::Rpc(OP_NEW_SAMPLER),
            0,
            pref,
            start,
        );
        owner.dispatch(|| {
            let held = handle.try_lock().unwrap();
            thread::scope(|scope| {
                scope.spawn(|| contender.dispatch(|| assert!(handle.try_lock().is_none())));
            });
            assert_eq!(contender.context.lock().unwrap().holding, None);
            let lines = ops.state.lock().unwrap().scan(
                WATCHDOG_THRESHOLD,
                WATCHDOG_MILESTONES_MS,
                start + WATCHDOG_THRESHOLD,
            );
            assert!(lines.iter().any(|line| line.contains(&format!(
                "phase=vulkan_op lock=process({pref}) holder=OP_NEW_TEXTURE("
            ))));
            drop(held);
            assert_eq!(owner.context.lock().unwrap().holding, None);
        });
        assert!(host.release_process(pref));
        assert!(handle.try_lock().is_none());
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn watchdog_tracks_disconnect_while_detaching_a_busy_process() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = open_single_client_quota_host();
        let pref = host.new_process();
        let handle = host.process(pref).unwrap();
        let mut session =
            ConnectionSession::new_with_scope(ServerHandles::from_host(Arc::clone(&host)), 0);
        session.track_process(pref);
        let ops = Arc::clone(&session.handles.in_flight);
        let held = handle.lock().unwrap();
        let lines = thread::scope(|scope| {
            scope.spawn(move || drop(session));
            let deadline = Instant::now() + Duration::from_secs(5);
            while host.process(pref).is_ok() {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            let lines = loop {
                let mut state = ops.state.lock().unwrap();
                if state.active.is_empty()
                    || state.active.values().any(|call| {
                        call.context.lock().unwrap().waiting == Some(LockTarget::Process(pref))
                    })
                {
                    break state.scan(
                        WATCHDOG_THRESHOLD,
                        WATCHDOG_MILESTONES_MS,
                        Instant::now() + WATCHDOG_THRESHOLD,
                    );
                }
                drop(state);
                assert!(Instant::now() < deadline);
                thread::yield_now();
            };
            drop(held);
            lines
        });
        assert!(
            lines
                .iter()
                .any(|line| line.contains("op=DISCONNECT_RECLAIM")
                    && line.contains(&format!("phase=proc_lock lock=process({pref})")))
        );
        assert!(ops.state.lock().unwrap().active.is_empty());
        assert_eq!(host.client_usage(0).active_processes, 0);
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn watchdog_tracks_concurrent_display_publishes_with_the_same_sequence() {
        let ops = InFlightOps::default();
        let first = ops.track_publish(8, 123);
        let second = ops.track_publish(8, 123);
        assert!(matches!(first.key, WatchKey::DisplayPublish(_)));
        assert_ne!(first.key, second.key);
        drop(second);
        {
            let mut state = ops.state.lock().unwrap();
            let now = state.active[&first.key].started_at + WATCHDOG_THRESHOLD;
            assert_eq!(
                state.scan(WATCHDOG_THRESHOLD, WATCHDOG_MILESTONES_MS, now),
                [
                    "xsim-gpud watchdog slow op=DISPLAY_PUBLISH(21) scope=8 process_ref=123 elapsed_ms=2000 phase=publish lock=none holder=none"
                ]
            );
        }
        drop(first);
        assert!(ops.state.lock().unwrap().active.is_empty());
    }

    #[test]
    fn watchdog_observes_socket_until_response_payload_is_written() {
        const BUFFER_SIZE: u32 = 8 * 1024 * 1024;
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut client, worker) = spawn_test_server();
        let ops = host.displays_handle().watchdog();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let pref = rpc_call(&mut client, OP_NEW_PROCESS, 0, [0; 3], 0, &[])
            .0
            .value0;
        let size = u64::from(BUFFER_SIZE);
        let buffer = rpc_call(&mut client, OP_NEW_BUFFER, pref, [size, 0, 0], 0, &[]).0;
        assert_eq!(buffer.status, 0);
        let req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_SYNC_BUFFER,
            process_ref: pref,
            arg0: buffer.value0,
            arg1: 1,
            arg2: size,
            flags: 0,
            payload_len: 0,
        };
        send_req_with_fds(&client, &req, &[], &[]).unwrap();
        // Reading only the header proves dispatch finished, while the payload
        // exceeds the Unix socket buffer and keeps the writer blocked.
        let mut header = [0; RESP_SIZE];
        client.read_exact(&mut header).unwrap();
        assert_eq!(MvhResp::decode(&header).payload_len, BUFFER_SIZE);
        {
            let mut state = ops.state.lock().unwrap();
            let (key, call) = state.active.first_key_value().unwrap();
            assert!(matches!(key, WatchKey::Socket(_)));
            let now = call.started_at + WATCHDOG_THRESHOLD;
            assert_eq!(
                state.scan(WATCHDOG_THRESHOLD, WATCHDOG_MILESTONES_MS, now),
                [format!(
                    "xsim-gpud watchdog slow op=OP_SYNC_BUFFER(15) scope=0 process_ref={pref} elapsed_ms=2000 phase=response lock=none holder=none"
                )]
            );
        }
        assert_eq!(
            io::copy(&mut client.take(size), &mut io::sink()).unwrap(),
            size
        );
        worker.join().unwrap();
        assert!(ops.state.lock().unwrap().active.is_empty());
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn watchdog_shutdown_wakes_and_joins_before_next_tick() {
        let ops = Arc::new(InFlightOps::default());
        let worker = ops.spawn_watchdog(Duration::from_secs(10)).unwrap();
        assert_eq!(worker.thread().name(), Some("xsim-gpud-watchdog"));
        thread::sleep(Duration::from_millis(20));
        let start = Instant::now();
        ops.stop_watchdog(worker).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(Arc::strong_count(&ops), 1);
    }

    #[test]
    fn pending_deferred_retry_does_not_keep_host_alive() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = open_single_client_quota_host();
        let queue = host.test_device().new_command_queue(4).unwrap();
        let cb = queue.command_buffer().unwrap();
        let (resume, gate) = std::sync::mpsc::channel();
        cb.add_scheduled_handler(move |_| {
            let _resume = gate.recv_timeout(Duration::from_secs(5));
        })
        .unwrap();
        cb.commit().unwrap();
        let pool = host.sampler_indices_handle();
        let sampler = pool.lock().unwrap().alloc().unwrap();
        let releases = DeferredReleases {
            sampler_indices: vec![sampler],
            ..DeferredReleases::default()
        };
        let worker = retry_deferred_wait(&host, releases, vec![cb]).unwrap();
        assert_eq!(Arc::strong_count(&host), 1);
        assert_eq!(Arc::weak_count(&host), 1);
        let host = Arc::try_unwrap(host).unwrap();
        resume.send(()).unwrap();
        worker.join().unwrap();
        assert!(pool.lock().unwrap().free.is_empty());
        drop((pool, queue));
        assert!(host.shutdown());
    }

    #[test]
    fn completed_deferred_retry_returns_sampler_to_live_host() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = open_single_client_quota_host();
        let pool = host.sampler_indices_handle();
        let sampler = pool.lock().unwrap().alloc().unwrap();
        let releases = DeferredReleases {
            sampler_indices: vec![sampler],
            ..DeferredReleases::default()
        };
        let worker = retry_deferred_wait(&host, releases, Vec::new()).unwrap();
        worker.join().unwrap();
        assert_eq!(pool.lock().unwrap().free, [sampler]);
        drop(pool);
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ksm_only_invokes_memory_merge_for_explicit_opt_in() {
        for requested in [false, true] {
            let mut called = false;
            configure_ksm(requested, || {
                called = true;
                Ok(())
            });
            assert_eq!(called, requested);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ksm_unavailable_or_denied_does_not_fail_startup() {
        for errno in [libc::EINVAL, libc::ENOSYS, libc::EPERM] {
            configure_ksm(true, || Err(io::Error::from_raw_os_error(errno)));
        }
    }

    fn read_resp(stream: &mut UnixStream) -> (MvhResp, Vec<u8>) {
        let mut hdr = [0u8; RESP_SIZE];
        stream.read_exact(&mut hdr).expect("read resp header");
        let resp = MvhResp::decode(&hdr);
        assert_eq!(resp.magic, MVH_MAGIC);
        let len = usize::try_from(resp.payload_len).expect("payload_len fits usize");
        let mut payload = vec![0u8; len];
        if !payload.is_empty() {
            stream.read_exact(&mut payload).expect("read resp payload");
        }
        (resp, payload)
    }

    fn spawn_test_server() -> (Arc<VulkanHost>, UnixStream, JoinHandle<()>) {
        let host = Arc::new(
            VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None)
                .expect("VulkanHost::open"),
        );
        let (client_stream, worker) = connect_client(&host);
        (host, client_stream, worker)
    }

    fn rpc_call(
        stream: &mut UnixStream,
        op: u32,
        pref: u64,
        args: [u64; 3],
        flags: u32,
        pay: &[u8],
    ) -> (MvhResp, Vec<u8>) {
        let r = MvhReq {
            magic: MVH_MAGIC,
            op,
            process_ref: pref,
            arg0: args[0],
            arg1: args[1],
            arg2: args[2],
            flags,
            payload_len: u32::try_from(pay.len()).expect("pay len fits u32"),
        };
        send_req_with_fds(stream, &r, &[], pay).expect("send");
        read_resp(stream)
    }

    #[test]
    fn ipc_client_dispatch_roundtrip_on_lavapipe() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut client_stream, worker) = spawn_test_server();

        let (resp, pay) = rpc_call(&mut client_stream, OP_PING, 0, [123, 0, 0], 0, &[]);
        assert_eq!((resp.status, resp.value0, pay.len()), (0, 123, 0));

        let (resp, _) = rpc_call(&mut client_stream, OP_NEW_PROCESS, 0, [0; 3], 0, &[]);
        assert_eq!(resp.status, 0);
        let pref = resp.value0;

        let memfd = create_memfd_with_bytes("ipc-buf", &[0x5au8; 512], 4096);
        let fd_req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_NEW_BUFFER,
            process_ref: pref,
            arg0: 512,
            arg1: 0,
            arg2: 4096,
            flags: FLAG_HAS_SHMEM_FD,
            payload_len: 0,
        };
        send_req_with_fds(&client_stream, &fd_req, &[memfd.as_raw_fd()], &[]).expect("buf");
        drop(memfd);
        assert_eq!(read_resp(&mut client_stream).0.status, 0);

        let (resp, err_pay) = rpc_call(&mut client_stream, 999, pref, [0; 3], 0, &[]);
        assert_ne!(resp.status, 0);
        assert!(
            std::str::from_utf8(&err_pay)
                .unwrap()
                .contains("unsupported op 999")
        );

        let (rel, _) = rpc_call(&mut client_stream, OP_RELEASE_PROCESS, pref, [0; 3], 0, &[]);
        assert_eq!(rel.status, 0);
        drop(client_stream);
        worker.join().expect("join");
        let Ok(host_val) = Arc::try_unwrap(host) else {
            panic!("arc still referenced");
        };
        assert!(host_val.shutdown());
    }

    fn make_bgra_tex_desc() -> [u8; 32] {
        let mut bgra = [0u8; 32];
        bgra[0..4].copy_from_slice(&((80u32 << 16) | (0x7u32 << 8) | 2u32).to_le_bytes());
        bgra[4..8].copy_from_slice(&4u32.to_le_bytes());
        bgra[8..12].copy_from_slice(&4u32.to_le_bytes());
        bgra[12..16].copy_from_slice(&1u32.to_le_bytes());
        bgra[16..18].copy_from_slice(&1u16.to_le_bytes());
        bgra[18..20].copy_from_slice(&1u16.to_le_bytes());
        bgra[20..22].copy_from_slice(&1u16.to_le_bytes());
        bgra
    }

    fn build_clear_and_blit_payload(tex_ref: u32, buf_ref: u32) -> Vec<u8> {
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
            &build_test_blit_copy_tex_to_buf_cmd(tex_ref, buf_ref, [4, 4, 1], 0, 16, 64),
        );
        pack_test_segments(&[seg0, seg1])
    }

    #[test]
    fn ipc_process_lock_does_not_block_another_clients_render_and_delete() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut stream, worker) = spawn_test_server();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let a = host.new_process_with_scope(11).unwrap();
        let handle = host.process(a).unwrap();
        let held = handle.lock().unwrap();
        // This client runs on the socket worker. A stays locked for every RPC,
        // including deletion of the last holder of a shared texture.
        let b = u64::from(rpc_u32(&mut stream, OP_NEW_PROCESS, 0, [12, 0, 0], 0, &[]));
        let queue = rpc_u32(&mut stream, OP_NEW_COMMAND_QUEUE, b, [64, 0, 0], 0, &[]);
        let buffer = rpc_u32(&mut stream, OP_NEW_BUFFER, b, [64, 0, 0], 0, &[]);
        let new_texture = |stream: &mut UnixStream, surface| {
            rpc_u32(
                stream,
                OP_NEW_TEXTURE,
                b,
                [0, 1, surface],
                FLAG_INLINE_BYTES,
                &make_bgra_tex_desc(),
            )
        };
        let texture = new_texture(&mut stream, 42);
        let payload = build_clear_and_blit_payload(texture, buffer);
        let result = rpc_u32(
            &mut stream,
            OP_SUBMIT_COMMAND_BUFFER,
            b,
            [u64::from(queue), 1, 2],
            FLAG_INLINE_BYTES,
            &payload,
        );
        assert_eq!(result, 4);
        let (response, pixels) = rpc_call(
            &mut stream,
            OP_SYNC_BUFFER,
            b,
            [u64::from(buffer), 1, 64],
            0,
            &[],
        );
        assert_eq!(response.status, 0);
        assert_eq!(&pixels[..4], &[0x33, 0x22, 0x11, 0xff]);
        let clean = new_texture(&mut stream, 43);
        for (kind, id) in [(1000, buffer), (1001, texture), (1001, clean)] {
            assert_eq!(
                rpc_u32(
                    &mut stream,
                    OP_DELETE_OBJECT,
                    b,
                    [kind, u64::from(id), 0],
                    0,
                    &[]
                ),
                1
            );
        }
        assert_eq!(
            rpc_u32(&mut stream, OP_RELEASE_PROCESS, b, [0; 3], 0, &[]),
            1
        );
        drop(held);
        assert!(host.release_process(a));
        drop(stream);
        worker.join().unwrap();
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn ipc_client_render_clear_blit_and_sync_roundtrip() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut client_stream, worker) = spawn_test_server();

        let pref = rpc_call(&mut client_stream, OP_NEW_PROCESS, 0, [0; 3], 0, &[])
            .0
            .value0;
        let q_ref = rpc_call(
            &mut client_stream,
            OP_NEW_COMMAND_QUEUE,
            pref,
            [64, 0, 0],
            0,
            &[],
        )
        .0
        .value0;

        let bgra = make_bgra_tex_desc();
        let tex_resp = rpc_call(
            &mut client_stream,
            OP_NEW_TEXTURE,
            pref,
            [0; 3],
            FLAG_INLINE_BYTES,
            &bgra,
        )
        .0;
        let tex_ref = u32::try_from(tex_resp.value0).expect("tex_ref fits u32");
        let buf_resp = rpc_call(&mut client_stream, OP_NEW_BUFFER, pref, [64, 0, 0], 0, &[]).0;
        let buf_ref = u32::try_from(buf_resp.value0).expect("buf_ref fits u32");

        let submit_payload = build_clear_and_blit_payload(tex_ref, buf_ref);
        let (sresp, _) = rpc_call(
            &mut client_stream,
            OP_SUBMIT_COMMAND_BUFFER,
            pref,
            [q_ref, 1, 2],
            FLAG_INLINE_BYTES,
            &submit_payload,
        );
        assert_eq!((sresp.status, sresp.value0, sresp.value1), (0, 4, 0));

        let (bresp, cleared) = rpc_call(
            &mut client_stream,
            OP_SYNC_BUFFER,
            pref,
            [u64::from(buf_ref), 1, 64],
            0,
            &[],
        );
        assert_eq!(bresp.status, 0);
        assert_eq!(&cleared[0..4], &[0x33, 0x22, 0x11, 0xff]);

        let (rel, _) = rpc_call(&mut client_stream, OP_RELEASE_PROCESS, pref, [0; 3], 0, &[]);
        assert_eq!(rel.status, 0);
        drop(client_stream);
        worker.join().expect("join");
        let Ok(host_val) = Arc::try_unwrap(host) else {
            panic!("arc still referenced");
        };
        assert!(host_val.shutdown());
    }

    #[test]
    fn ipc_client_lazy_readback_iosurface_roundtrip() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut stream, worker) = spawn_test_server();
        let pref = rpc_call(&mut stream, OP_NEW_PROCESS, 0, [0; 3], 0, &[])
            .0
            .value0;
        let q_ref = rpc_call(&mut stream, OP_NEW_COMMAND_QUEUE, pref, [64, 0, 0], 0, &[])
            .0
            .value0;

        let rb_miss = rpc_call(
            &mut stream,
            OP_READBACK_IOSURFACE,
            0,
            [987_654, 64, 16],
            0,
            &[],
        )
        .0;
        assert_eq!((rb_miss.status, rb_miss.value0), (0, 0));

        let tex_ref = rpc_u32(
            &mut stream,
            OP_NEW_TEXTURE,
            pref,
            [0, 1, 7777],
            FLAG_INLINE_BYTES,
            &make_bgra_tex_desc(),
        );
        let rgba = [68.0 / 255.0, 85.0 / 255.0, 102.0 / 255.0, 1.0];
        let clear = build_test_render_pass_clear_cmd(tex_ref, 4, 4, rgba);
        let seg = build_test_segment_block(0, 0, 0, &clear);
        let (sresp, s_pay) = rpc_call(
            &mut stream,
            OP_SUBMIT_COMMAND_BUFFER,
            pref,
            [q_ref, 2, 1],
            FLAG_INLINE_BYTES,
            &pack_test_segments(&[seg]),
        );
        assert_eq!((sresp.status, s_pay.len()), (0, 4));
        let tagged = u32::from_le_bytes(s_pay[0..4].try_into().expect("4 bytes"));
        assert_eq!(tagged, tex_ref | crate::protocol::WRITTEN_LAZY_GPU_BIT);

        let (rb_hit, rb_pay) = rpc_call(
            &mut stream,
            OP_READBACK_IOSURFACE,
            0,
            [7777, 64, 16],
            0,
            &[],
        );
        assert_eq!((rb_hit.status, rb_hit.value0), (0, 64));
        assert_eq!(&rb_pay[0..4], &[0x66, 0x55, 0x44, 0xff]);

        assert_eq!(
            rpc_call(&mut stream, OP_RELEASE_PROCESS, pref, [0; 3], 0, &[])
                .0
                .status,
            0
        );
        drop(stream);
        worker.join().expect("join");
        let Ok(host_val) = Arc::try_unwrap(host) else {
            panic!("arc still referenced");
        };
        assert!(host_val.shutdown());
    }

    fn build_test_render_pipeline_cpl(vert_ref: u32, frag_ref: u32) -> Vec<u8> {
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

    fn rpc_u32(
        stream: &mut UnixStream,
        op: u32,
        pref: u64,
        args: [u64; 3],
        flags: u32,
        payload: &[u8],
    ) -> u32 {
        let (resp, _) = rpc_call(stream, op, pref, args, flags, payload);
        assert_eq!(resp.status, 0);
        u32::try_from(resp.value0).expect("value0 fits u32")
    }

    fn create_test_async_render_pipeline(stream: &mut UnixStream, pref: u64) -> u32 {
        let vref = rpc_u32(
            stream,
            OP_NEW_FUNCTION,
            pref,
            [0; 3],
            FLAG_INLINE_BYTES,
            TEST_SOLID_VERTEX_AIR,
        );
        let fref = rpc_u32(
            stream,
            OP_NEW_FUNCTION,
            pref,
            [0; 3],
            FLAG_INLINE_BYTES,
            TEST_SOLID_FRAGMENT_AIR,
        );
        let rp_cpl = build_test_render_pipeline_cpl(vref, fref);
        rpc_u32(
            stream,
            OP_NEW_RENDER_PIPELINE,
            pref,
            [0; 3],
            FLAG_INLINE_BYTES,
            &rp_cpl,
        )
    }

    fn observe_wait(op: &InFlightGuard<'_>, timeout: Duration) -> OpContext {
        let deadline = Instant::now() + timeout;
        loop {
            let context = *op.context.lock().unwrap();
            if context.phase == "wait" || Instant::now() >= deadline {
                return context;
            }
            thread::yield_now();
        }
    }

    // Hold a real submission at scheduling until the worker reaches its GPU wait.
    fn assert_texture_wait_unlocked(
        host: &VulkanHost,
        pref: u64,
        tex: u32,
        op: u32,
        work: impl FnOnce() + Send,
    ) {
        let timeout = Duration::from_secs(5);
        let (resume, gate) = std::sync::mpsc::channel();
        let queue = host.new_command_queue(pref, 4).unwrap();
        let handle = host.process(pref).unwrap();
        let mut proc = handle.lock().unwrap();
        crate::backend::tests::push_test_in_flight_buffers(&mut proc, queue, vec![], vec![], false);
        let sub = proc.in_flight.back_mut().unwrap();
        sub.touched_textures.push(tex);
        sub.cb
            .add_scheduled_handler(move |_| {
                let _resume = gate.recv_timeout(timeout);
            })
            .unwrap();
        sub.cb.commit().unwrap();
        let ops = InFlightOps::default();
        let call = ops.track(
            WatchKey::Socket(4),
            WatchOp::Rpc(op),
            0,
            pref,
            Instant::now(),
        );
        thread::scope(|scope| {
            let worker = scope.spawn(|| call.dispatch(work));
            // Skip any earlier wait for other IOSurface holders.
            let deadline = Instant::now() + timeout;
            while call.context.lock().unwrap().waiting != Some(LockTarget::Process(pref)) {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            drop(proc);
            let context = observe_wait(&call, timeout);
            let still_queued = handle
                .try_lock()
                .is_some_and(|proc| proc.in_flight.len() == 1);
            resume.send(()).unwrap();
            worker.join().unwrap();
            assert_eq!(context.phase, "wait");
            assert_eq!(context.holding, None);
            assert!(still_queued);
        });
    }

    #[test]
    fn shared_texture_delete_waits_unlocked_then_releases_quota() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = open_single_client_quota_host();
        let pref = host.new_process();
        let (tex, _, _, flags) = host
            .new_texture(pref, &make_bgra_tex_desc(), true, 41)
            .unwrap();
        assert!(flags.in_shared_pool);
        assert_eq!(host.client_usage(0).textures, 1);
        assert_texture_wait_unlocked(&host, pref, tex, OP_DELETE_OBJECT, || {
            assert!(host.delete_object(pref, 1001, u64::from(tex)).unwrap());
        });
        assert_eq!(host.client_usage(0).textures, 0);
        assert!(host.release_process(pref));
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn upload_waits_unlocked_for_texture_use_after_preparation() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = open_single_client_quota_host();
        let process_ref = host.new_process();
        let (tex, _, _, _) = host
            .new_texture(process_ref, &make_bgra_tex_desc(), false, 0)
            .unwrap();
        let cmd = build_test_tex_region_cmd(2, tex, 64);
        let mut prep = host
            .prepare_replace_region(process_ref, &cmd, None)
            .unwrap();
        assert!(prep.take_pending_cbs().is_empty());
        let pixels = [17; 64];
        assert_texture_wait_unlocked(&host, process_ref, tex, OP_REPLACE_REGION, || {
            let uploaded = upload_replace_region_locked(
                &host,
                process_ref,
                &mut prep,
                None,
                None,
                &pixels,
                None,
            );
            assert_eq!(uploaded.unwrap(), (tex, 64, None));
        });
        drop(prep);
        let get = build_test_tex_region_cmd(5, tex, 0);
        assert_eq!(host.get_bytes(process_ref, &get, 64).unwrap().1, pixels);
        assert!(host.release_process(process_ref));
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn retiring_process_keeps_gpu_work_and_rejects_waiting_transfer() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = open_single_client_quota_host();
        let pref = host.new_process();
        let queue = host.new_command_queue(pref, 64).unwrap();
        let (buffer, _) = host.new_buffer(pref, 64, 0, 0, None, &[]).unwrap();
        let (resume, gate) = std::sync::mpsc::channel();
        let timeout = Duration::from_secs(5);
        {
            let handle = host.process(pref).unwrap();
            let mut proc = handle.lock().unwrap();
            crate::backend::tests::push_test_in_flight_buffers(
                &mut proc,
                queue,
                vec![buffer],
                vec![],
                false,
            );
            let cb = &proc.in_flight.back().unwrap().cb;
            cb.add_scheduled_handler(move |_| {
                let _resume = gate.recv_timeout(timeout);
            })
            .unwrap();
            cb.commit().unwrap();
        }
        let ops = InFlightOps::default();
        let transfer = ops.track(
            WatchKey::Socket(4),
            WatchOp::Rpc(OP_SYNC_BUFFER),
            0,
            pref,
            Instant::now(),
        );
        thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                transfer.dispatch(|| sync_buffer_in_locked(&host, pref, buffer, 0, &[1], None))
            });
            let context = observe_wait(&transfer, timeout);
            let (proc, delta) = host.detach_process(pref).unwrap();
            resume.send(()).unwrap();
            assert_eq!(context.phase, "wait");
            assert_eq!(context.holding, None);
            assert_eq!(proc.in_flight.len(), 1);
            let error = waiting.join().unwrap().unwrap_err();
            assert_eq!(error, format!("unknown process_ref {pref}"));
            retire_detached_process(&host, &host.surfaces_handle(), pref, proc, delta);
        });
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn ipc_same_process_can_delete_queue_during_submit_pipeline_wait() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut stream, worker) = spawn_test_server();
        let pref = host.new_process();
        let queue = host.new_command_queue(pref, 64).unwrap();
        let vert = host.new_function(pref, TEST_SOLID_VERTEX_AIR).unwrap().0;
        let frag = host.new_function(pref, TEST_SOLID_FRAGMENT_AIR).unwrap().0;
        let cpl = build_test_render_pipeline_cpl(vert, frag);
        let (pipe, _, prepared, slot) = host
            .prepare_and_reserve_render_pipeline(pref, &cpl)
            .unwrap();
        let cmd = make_cmd_packet(116, &pipe.to_le_bytes());
        let payload = pack_test_segments(&[build_test_segment_block(0, 0, 0, &cmd)]);
        let ops = InFlightOps::default();
        let submit = ops.track(
            WatchKey::Socket(4),
            WatchOp::Rpc(OP_SUBMIT_COMMAND_BUFFER),
            0,
            pref,
            Instant::now(),
        );
        let timeout = Duration::from_secs(5);
        thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                submit.dispatch(|| {
                    execute_submit_phases(&host, pref, queue, 1, &payload, false, None)
                })
            });
            let context = observe_wait(&submit, timeout);
            let (tx, rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let args = [1008, u64::from(queue), 0];
                let response = rpc_u32(&mut stream, OP_DELETE_OBJECT, pref, args, 0, &[]);
                tx.send(response).unwrap();
            });
            let deleted = rx.recv_timeout(timeout);
            // Always unblock the submit before asserting, even on a lock regression.
            slot.resolve(Err("test pipeline cancelled".to_owned()));
            assert_eq!(context.phase, "wait");
            assert_eq!(context.holding, None);
            assert_eq!(deleted, Ok(1));
            let error = waiting.join().unwrap().unwrap_err();
            assert_eq!(error, format!("unknown commandQueue ref {queue}"));
        });
        drop((prepared, slot));
        worker.join().unwrap();
        assert!(host.release_process(pref));
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn ipc_client_async_render_pipeline_compile_and_draw_roundtrip() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut stream, worker) = spawn_test_server();
        let pref = rpc_call(&mut stream, OP_NEW_PROCESS, 0, [0; 3], 0, &[])
            .0
            .value0;
        let q_ref = rpc_call(&mut stream, OP_NEW_COMMAND_QUEUE, pref, [64, 0, 0], 0, &[])
            .0
            .value0;
        let pipe_ref = create_test_async_render_pipeline(&mut stream, pref);
        let tex_ref = rpc_u32(
            &mut stream,
            OP_NEW_TEXTURE,
            pref,
            [0; 3],
            FLAG_INLINE_BYTES,
            &make_bgra_tex_desc(),
        );
        let buf_ref = rpc_u32(&mut stream, OP_NEW_BUFFER, pref, [64, 0, 0], 0, &[]);

        let mut draw_pay = Vec::with_capacity(20);
        draw_pay.extend_from_slice(&3u32.to_le_bytes());
        draw_pay.extend_from_slice(&0u64.to_le_bytes());
        draw_pay.extend_from_slice(&3u64.to_le_bytes());
        let mut cmds = build_test_render_pass_clear_cmd(tex_ref, 4, 4, [0.0, 0.0, 0.0, 1.0]);
        cmds.extend_from_slice(&make_cmd_packet(116, &pipe_ref.to_le_bytes()));
        cmds.extend_from_slice(&make_cmd_packet(0, &draw_pay));
        let seg0 = build_test_segment_block(0, 0, 0, &cmds);
        let blit = build_test_blit_copy_tex_to_buf_cmd(tex_ref, buf_ref, [4, 4, 1], 0, 16, 64);
        let seg1 = build_test_segment_block(2, 0, 0, &blit);
        let (sresp, _) = rpc_call(
            &mut stream,
            OP_SUBMIT_COMMAND_BUFFER,
            pref,
            [q_ref, 1, 2],
            FLAG_INLINE_BYTES,
            &pack_test_segments(&[seg0, seg1]),
        );
        assert_eq!((sresp.status, sresp.value0, sresp.value1), (0, 4, 0));

        let (bresp, pixels) = rpc_call(
            &mut stream,
            OP_SYNC_BUFFER,
            pref,
            [u64::from(buf_ref), 1, 64],
            0,
            &[],
        );
        assert_eq!(bresp.status, 0);
        assert_eq!(&pixels[0..4], &[0x00, 0xff, 0x00, 0xff]);
        let (del_resp, _) = rpc_call(
            &mut stream,
            OP_DELETE_OBJECT,
            pref,
            [1007, u64::from(pipe_ref), 0],
            0,
            &[],
        );
        assert_eq!((del_resp.status, del_resp.value0), (0, 1));
        assert_eq!(
            rpc_call(&mut stream, OP_RELEASE_PROCESS, pref, [0; 3], 0, &[])
                .0
                .status,
            0
        );
        drop(stream);
        worker.join().expect("join");
        let Ok(host_val) = Arc::try_unwrap(host) else {
            panic!("arc still referenced")
        };
        assert!(host_val.shutdown());
    }

    fn build_test_tex_region_cmd(op: u32, tex_ref: u32, bpi: u64) -> Vec<u8> {
        let mut cmd = vec![0u8; 92];
        cmd[0..4].copy_from_slice(&op.to_le_bytes());
        cmd[4..8].copy_from_slice(&92u32.to_le_bytes());
        cmd[8..12].copy_from_slice(&tex_ref.to_le_bytes());
        cmd[36..44].copy_from_slice(&4u64.to_le_bytes());
        cmd[44..52].copy_from_slice(&4u64.to_le_bytes());
        cmd[52..60].copy_from_slice(&1u64.to_le_bytes());
        cmd[76..84].copy_from_slice(&16u64.to_le_bytes());
        cmd[84..92].copy_from_slice(&bpi.to_le_bytes());
        cmd
    }

    fn assert_tex_bytes(stream: &mut UnixStream, pref: u64, tex_ref: u32, expected: &[u8]) {
        let get_cmd = build_test_tex_region_cmd(5, tex_ref, 0);
        let (get_resp, got) = rpc_call(
            stream,
            OP_GET_BYTES,
            pref,
            [expected.len() as u64, 0, 0],
            FLAG_INLINE_BYTES,
            &get_cmd,
        );
        assert_eq!(get_resp.status, 0);
        assert_eq!(got, expected);
    }

    #[test]
    fn ipc_client_replace_region_shm_fd_roundtrip() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut stream, worker) = spawn_test_server();
        let pref = rpc_call(&mut stream, OP_NEW_PROCESS, 0, [0; 3], 0, &[])
            .0
            .value0;
        let tex_ref = rpc_u32(
            &mut stream,
            OP_NEW_TEXTURE,
            pref,
            [0; 3],
            FLAG_INLINE_BYTES,
            &make_bgra_tex_desc(),
        );
        let pixels: Vec<u8> = (0..64u8)
            .map(|i| i.wrapping_mul(3).wrapping_add(7))
            .collect();
        let mut shmem = vec![0u8; 4096];
        shmem.extend_from_slice(&pixels);
        let memfd = create_memfd_with_bytes("tex-shm-fd", &shmem, 8192);
        let cmd92 = build_test_tex_region_cmd(2, tex_ref, 64);
        let rep_req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_REPLACE_REGION,
            process_ref: pref,
            arg0: u64::from(tex_ref),
            arg1: 4096,
            arg2: 64,
            flags: FLAG_HAS_SHMEM_FD,
            payload_len: 92,
        };
        send_req_with_fds(&stream, &rep_req, &[memfd.as_raw_fd()], &cmd92)
            .expect("send replace_region fd 1");
        let (rep_resp, _) = read_resp(&mut stream);
        assert_eq!(
            (rep_resp.status, rep_resp.value0, rep_resp.value1),
            (0, u64::from(tex_ref), 64)
        );
        assert_tex_bytes(&mut stream, pref, tex_ref, &pixels);

        let pixels_v2: Vec<u8> = (0..64u8)
            .map(|i| i.wrapping_mul(5).wrapping_add(19))
            .collect();
        let mut rw = crate::protocol::MmapShared::open(&memfd, 8192, 4160).expect("rw map");
        rw.as_mut_slice()[4096..4160].copy_from_slice(&pixels_v2);
        drop(rw);
        send_req_with_fds(&stream, &rep_req, &[memfd.as_raw_fd()], &cmd92)
            .expect("send replace_region fd 2");
        drop(memfd);
        assert_eq!(read_resp(&mut stream).0.status, 0);
        assert_tex_bytes(&mut stream, pref, tex_ref, &pixels_v2);

        assert_eq!(
            rpc_call(&mut stream, OP_RELEASE_PROCESS, pref, [0; 3], 0, &[])
                .0
                .status,
            0
        );
        drop(stream);
        worker.join().expect("join");
        let Ok(host_val) = Arc::try_unwrap(host) else {
            panic!("arc still referenced")
        };
        assert!(host_val.shutdown());
    }

    fn connect_client(host: &Arc<VulkanHost>) -> (UnixStream, JoinHandle<()>) {
        let handles = ServerHandles::from_host(Arc::clone(host));
        let (server_stream, client_stream) = UnixStream::pair().expect("pair");
        let worker = thread::spawn(move || handle_client_scoped(&server_stream, &handles, 0));
        (client_stream, worker)
    }

    fn open_single_client_quota_host() -> Arc<VulkanHost> {
        let quota = crate::config::ClientQuotaConfig {
            clients: 1,
            buffers_per_client: 1,
            ..crate::config::ClientQuotaConfig::default()
        };
        Arc::new(
            VulkanHost::open_for_uuid(
                None,
                BackendPreference::Lavapipe,
                None,
                4,
                quota,
                None,
                None,
                false,
            )
            .expect("open_for_uuid"),
        )
    }

    #[test]
    fn ipc_multi_client_disconnect_drains_and_retires_quota() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = open_single_client_quota_host();
        let (mut c1, w1) = connect_client(&host);
        assert_eq!(
            rpc_call(&mut c1, OP_SET_CLIENT_SCOPE, 0, [11, 0, 0], 0, &[])
                .0
                .status,
            0
        );
        let p1 = rpc_call(&mut c1, OP_NEW_PROCESS, 0, [0; 3], 0, &[])
            .0
            .value0;
        assert_eq!(
            rpc_call(
                &mut c1,
                OP_NEW_BUFFER,
                p1,
                [64, 0, 0],
                FLAG_INLINE_BYTES,
                &[1u8; 4]
            )
            .0
            .status,
            0
        );
        assert_eq!(
            rpc_call(
                &mut c1,
                OP_NEW_BUFFER,
                p1,
                [64, 0, 0],
                FLAG_INLINE_BYTES,
                &[2u8; 4]
            )
            .0
            .status,
            1
        );

        let (mut c2, w2) = connect_client(&host);
        assert_eq!(
            rpc_call(&mut c2, OP_NEW_PROCESS, 0, [22, 0, 0], 0, &[])
                .0
                .status,
            1
        );
        drop(c1);
        w1.join().expect("w1 disconnect drain");
        let p2 = rpc_call(&mut c2, OP_NEW_PROCESS, 0, [22, 0, 0], 0, &[]).0;
        assert_eq!(p2.status, 0);
        drop(c2);
        w2.join().expect("w2 disconnect drain");
        let Ok(hm) = Arc::try_unwrap(host) else {
            panic!("arc held")
        };
        assert!(hm.shutdown());
    }

    fn build_present_payload52(display_id: u32) -> Vec<u8> {
        let mut p52 = vec![0u8; 52];
        p52[0..4].copy_from_slice(&4u32.to_le_bytes());
        p52[4..8].copy_from_slice(&4u32.to_le_bytes());
        p52[8..12].copy_from_slice(&16u32.to_le_bytes());
        p52[12..16].copy_from_slice(&24u32.to_le_bytes());
        for off in [24usize, 28, 40, 44] {
            p52[off..off + 4].copy_from_slice(&4u32.to_le_bytes());
        }
        p52[48..52].copy_from_slice(&display_id.to_le_bytes());
        p52
    }

    const PUBLICATION_TIMEOUT: Duration = Duration::from_secs(5);

    fn wait_for_test_dmabuf(stream: &mut UnixStream, scope: u64, display: u64) -> MvhResp {
        // The 200 ms limit applies to one wire poll. GPU completion may take longer.
        let deadline = Instant::now() + PUBLICATION_TIMEOUT;
        loop {
            let (resp, _) = rpc_call(
                stream,
                OP_GET_PRESENTED_DMABUF,
                scope,
                [0, 200, display],
                0,
                &[],
            );
            if resp.status != 0 || resp.value0 != 0 {
                return resp;
            }
            assert!(Instant::now() < deadline, "missing display {display} frame");
        }
    }

    #[test]
    fn ipc_dmabuf_fd_refused_on_lavapipe_and_display_arg2_routing() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut stream, worker) = spawn_test_server();
        assert_eq!(
            rpc_call(&mut stream, OP_SET_CLIENT_SCOPE, 0, [55, 0, 0], 0, &[])
                .0
                .status,
            0
        );
        let pref = rpc_call(&mut stream, OP_NEW_PROCESS, 0, [0; 3], 0, &[])
            .0
            .value0;
        let memfd = create_memfd_with_bytes("dmabuf-test", &[0u8; 4096], 4096);
        let dmabuf_req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_NEW_BUFFER,
            process_ref: pref,
            arg0: 4096,
            arg1: 0,
            arg2: 4096,
            flags: FLAG_HAS_DMABUF_FD,
            payload_len: 0,
        };
        send_req_with_fds(&stream, &dmabuf_req, &[memfd.as_raw_fd()], &[]).expect("send");
        let (dresp, dpay) = read_resp(&mut stream);
        assert_eq!(dresp.status, 1);
        assert!(String::from_utf8_lossy(&dpay).contains("external dma-buf import unsupported"));

        let _tex_ref = rpc_u32(
            &mut stream,
            OP_NEW_TEXTURE,
            pref,
            [0, 1, 505],
            FLAG_INLINE_BYTES,
            &make_bgra_tex_desc(),
        );
        let p52 = build_present_payload52(3);
        let arg2 = (u64::from(crate::display::XSIM_FRAME_BGRA) << 32) | 1;
        let present_reply = rpc_call(
            &mut stream,
            OP_PRESENT_IOSURFACE,
            pref,
            [505, 1, arg2],
            FLAG_INLINE_BYTES,
            &p52,
        );
        assert_eq!(present_reply.0.value1, 1);
        let g3 = wait_for_test_dmabuf(&mut stream, 55, 3);
        let (g0, _) = rpc_call(&mut stream, OP_GET_PRESENTED_DMABUF, 55, [0, 0, 0], 0, &[]);
        assert_eq!((g3.status, g3.value0, g0.status, g0.value0), (0, 1, 0, 0));
        drop(stream);
        worker.join().expect("join");
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    fn bind_test_device_endpoint(ctrl: &mut UnixStream, scope: u64, dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let payload = format!(
            "{}\n{}\n{}\n",
            dir.join("gpud.sock").display(),
            dir.join("frames.shm").display(),
            dir.join("display.sock").display(),
        );
        let (resp, _) = rpc_call(
            ctrl,
            OP_BIND_DEVICE_ENDPOINT,
            0,
            [scope, 0, 0],
            FLAG_INLINE_BYTES,
            payload.as_bytes(),
        );
        assert_eq!(resp.status, 0);
    }

    fn setup_test_scoped_surface(sock_path: &Path, surface_id: u32) -> UnixStream {
        let mut client = UnixStream::connect(sock_path).expect("connect scoped endpoint");
        let pref = rpc_call(&mut client, OP_NEW_PROCESS, 0, [0; 3], 0, &[])
            .0
            .value0;
        let _tex = rpc_u32(
            &mut client,
            OP_NEW_TEXTURE,
            pref,
            [0, 1, u64::from(surface_id)],
            FLAG_INLINE_BYTES,
            &make_bgra_tex_desc(),
        );
        client
    }

    fn present_test_surface(client: &mut UnixStream, surface_id: u64, seq: u64) -> (u32, u64) {
        let p52 = build_present_payload52(0);
        let arg2 = (u64::from(crate::display::XSIM_FRAME_BGRA) << 32) | 1;
        let resp = rpc_call(
            client,
            OP_PRESENT_IOSURFACE,
            0,
            [surface_id, seq, arg2],
            FLAG_INLINE_BYTES,
            &p52,
        )
        .0;
        (resp.status, resp.value1)
    }

    fn wait_for_test_shm(dir: &Path, expected: u64) {
        use std::os::unix::fs::FileExt;

        let path = dir.join("frames.shm");
        let deadline = Instant::now() + PUBLICATION_TIMEOUT;
        let mut sequence = [0; 8];
        loop {
            if fs::File::open(&path)
                .and_then(|f| f.read_exact_at(&mut sequence, 24))
                .is_ok()
                && u64::from_le_bytes(sequence) != 0
            {
                assert_eq!(u64::from_le_bytes(sequence), expected);
                return;
            }
            assert!(
                Instant::now() < deadline,
                "missing frame at {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn ipc_bind_device_endpoint_routes_scoped_present_and_retires_scope_cleanly() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut ctrl_stream, ctrl_worker) = spawn_test_server();
        let ops = host.displays_handle().watchdog();
        let watchdog = ops.spawn_watchdog(WATCHDOG_TICK).unwrap();
        let root = PathBuf::from(format!("/tmp/xsim-gpud-ep-{}", now_wall_us()));
        let (dir1, dir2) = (root.join("dev1"), root.join("dev2"));
        bind_test_device_endpoint(&mut ctrl_stream, 1, &dir1);
        bind_test_device_endpoint(&mut ctrl_stream, 2, &dir2);

        let mut c1 = setup_test_scoped_surface(&dir1.join("gpud.sock"), 777);
        let mut c2 = setup_test_scoped_surface(&dir2.join("gpud.sock"), 777);
        assert_eq!(present_test_surface(&mut c1, 777, 1), (0, 1));
        assert_eq!(present_test_surface(&mut c2, 777, 2), (0, 1));
        wait_for_test_shm(&dir1, 1);
        wait_for_test_shm(&dir2, 2);

        // Keep one client idle and another stalled mid-header across unbind.
        let mut partial = UnixStream::connect(dir1.join("gpud.sock")).unwrap();
        assert_eq!(
            rpc_call(&mut partial, OP_PING, 0, [0; 3], 0, &[]).0.status,
            0
        );
        partial.write_all(&[0; 8]).unwrap();
        ctrl_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let u1 = rpc_call(
            &mut ctrl_stream,
            OP_UNBIND_DEVICE_ENDPOINT,
            0,
            [1, 0, 0],
            0,
            &[],
        )
        .0;
        assert_eq!((u1.status, u1.value0), (0, 1));
        assert!(!dir1.join("gpud.sock").exists());
        assert_eq!(c1.read(&mut [0]).unwrap(), 0);
        assert_eq!(partial.read(&mut [0]).unwrap(), 0);

        assert_eq!(present_test_surface(&mut c2, 777, 3), (0, 1));
        drop(c2);
        let u2 = rpc_call(
            &mut ctrl_stream,
            OP_UNBIND_DEVICE_ENDPOINT,
            0,
            [2, 0, 0],
            0,
            &[],
        )
        .0;
        assert_eq!((u2.status, u2.value0), (0, 1));

        drop(ctrl_stream);
        ctrl_worker.join().expect("join ctrl");
        ops.stop_watchdog(watchdog).unwrap();
        assert_eq!(ops.next_publish_id.load(Ordering::Relaxed), 3);
        assert!(ops.state.lock().unwrap().active.is_empty());
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
        drop(fs::remove_dir_all(&root));
    }

    fn assert_bind_err(ctrl: &mut UnixStream, scope: u64, payload: &[u8], expect_substr: &str) {
        let (resp, msg) = rpc_call(
            ctrl,
            OP_BIND_DEVICE_ENDPOINT,
            0,
            [scope, 0, 0],
            FLAG_INLINE_BYTES,
            payload,
        );
        assert_eq!(resp.status, 1);
        assert!(String::from_utf8_lossy(&msg).contains(expect_substr));
    }

    #[test]
    fn ipc_bind_unbind_device_endpoint_rejects_invalid_inputs_and_missing_scope() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (host, mut ctrl_stream, ctrl_worker) = spawn_test_server();
        let root = PathBuf::from(format!("/tmp/xsim-gpud-ep-neg-{}", now_wall_us()));
        fs::create_dir_all(&root).unwrap();

        assert_bind_err(
            &mut ctrl_stream,
            0,
            b"/tmp/unused.sock\n",
            "non-zero client_scope",
        );
        assert_bind_err(&mut ctrl_stream, 3, &[0xff, 0xfe], "UTF-8");
        assert_bind_err(
            &mut ctrl_stream,
            3,
            b"\n/tmp/a.shm\n",
            "missing gpud_socket",
        );

        let regular_file = root.join("not-a-socket");
        fs::write(&regular_file, b"keep").unwrap();
        let conflict_pay = format!("{}\n", regular_file.display());
        assert_bind_err(&mut ctrl_stream, 3, conflict_pay.as_bytes(), "non-socket");

        let (zero_unbind, _) = rpc_call(
            &mut ctrl_stream,
            OP_UNBIND_DEVICE_ENDPOINT,
            0,
            [0, 0, 0],
            0,
            &[],
        );
        assert_eq!(zero_unbind.status, 1);

        let (missing_unbind, _) = rpc_call(
            &mut ctrl_stream,
            OP_UNBIND_DEVICE_ENDPOINT,
            0,
            [999, 0, 0],
            0,
            &[],
        );
        assert_eq!((missing_unbind.status, missing_unbind.value0), (0, 0));

        drop(ctrl_stream);
        ctrl_worker.join().expect("join ctrl");
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
        drop(fs::remove_dir_all(&root));
    }

    #[test]
    fn ipc_bind_device_endpoint_rejects_after_device_lost() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = Arc::new(
            VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None)
                .expect("VulkanHost::open"),
        );
        let handles = ServerHandles::from_host(Arc::clone(&host));
        let req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_SUBMIT_COMMAND_BUFFER,
            process_ref: 1,
            arg0: 0,
            arg1: 0,
            arg2: 0,
            flags: 0,
            payload_len: 0,
        };
        let err_payload = b"command buffer finished with status Error: Some(DeviceLost)";
        note_device_lost_if_needed(&handles, &req, &MvhResp::err(1, "lost").0, err_payload);
        assert!(handles.device_lost.load(Ordering::Acquire));

        let bind_req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_BIND_DEVICE_ENDPOINT,
            process_ref: 0,
            arg0: 7,
            arg1: 0,
            arg2: 0,
            flags: FLAG_INLINE_BYTES,
            payload_len: 0,
        };
        let err = dispatch_bind_device_endpoint(&handles, &bind_req, b"/tmp/a.sock\n").unwrap_err();
        assert!(err.contains("vulkan device lost"), "unexpected err: {err}");
        drop(handles);
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }

    #[test]
    fn with_ready_transfer_drains_in_place_after_retry_limit() {
        let _guard = LIVE_VULKAN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = Arc::new(
            VulkanHost::open(None, BackendPreference::Lavapipe, 4, None, None)
                .expect("VulkanHost::open"),
        );
        let pref = host.new_process_with_scope(0).unwrap();
        let handle = host.process(pref).unwrap();
        let queue = host.test_device().new_command_queue(1).unwrap();
        let cb = queue.command_buffer().unwrap();
        cb.commit().unwrap();
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let finish_calls = std::sync::atomic::AtomicUsize::new(0);
        let res = with_ready_transfer(
            &handle,
            None,
            |_| {
                let count = attempts.fetch_add(1, Ordering::Relaxed) + 1;
                Ok((vec![cb.clone()], count))
            },
            |_, snapshot| {
                finish_calls.fetch_add(1, Ordering::Relaxed);
                Ok(snapshot)
            },
        );
        assert_eq!(res.unwrap().0, MAX_LOCKED_OP_RETRIES + 1);
        assert_eq!(attempts.load(Ordering::Relaxed), MAX_LOCKED_OP_RETRIES + 1);
        assert_eq!(finish_calls.load(Ordering::Relaxed), 1);
        assert!(host.release_process(pref));
        drop((cb, queue, handle));
        assert!(Arc::try_unwrap(host).unwrap().shutdown());
    }
}
