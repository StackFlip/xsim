//! `flock`-coordinated fleet host admission, atomic device leases, reset policies, and KSM control.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

use crate::jetsam::{MemInfoSnapshot, read_proc_start_ticks, sample_host_memory};

/// Schema version for `admission.json` and `DeviceLease` records.
pub const FLEET_SCHEMA_VERSION: u32 = 1;
/// Linux `prctl(PR_SET_MEMORY_MERGE, ...)` option number (Linux >= 6.4).
pub const PR_SET_MEMORY_MERGE: i32 = 67;
/// Default lease TTL (`5 minutes`).
pub const DEFAULT_LEASE_TTL_MS: u64 = 5 * 60 * 1000;

// Give interrupted commands a chance to finish cleanup and flush diagnostics.
const TERMINATION_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

static NEXT_LEASE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Subsystem owning an exclusive simulator device lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseOwnerKind {
    Xctest,
    Simctl,
    Pool,
    Serve,
    Bench,
}

/// Reset action applied when returning or resetting a leased simulator device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResetPolicy {
    #[default]
    None,
    Warm,
    Cold,
    Erase,
    Snapshot,
}

/// Collect a child command's output while periodically checking device liveness.
/// A failed check terminates the isolated runner process group, including pipe writers.
///
/// # Errors
/// Returns spawn, wait, or watchdog failures with the interrupted runner's output.
pub fn monitored_output(
    command: &mut std::process::Command,
    interval: std::time::Duration,
    probe: impl Fn() -> Result<(), String> + Send,
) -> Result<std::process::Output, String> {
    monitored_output_with_interval(command, || interval, probe)
}

/// Like [`monitored_output`], recomputing the wait before every probe so a
/// command deadline can expire between regular device checks.
///
/// # Errors
/// Returns spawn, wait, or watchdog failures with the interrupted runner's output.
pub fn monitored_output_with_interval(
    command: &mut std::process::Command,
    interval: impl Fn() -> std::time::Duration + Send,
    probe: impl Fn() -> Result<(), String> + Send,
) -> Result<std::process::Output, String> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn runner: {e}"))?;
    monitor_child(child, interval, probe)
}

/// Monitor an isolated process group, preserving the caller's choice of output streams.
pub(crate) fn monitor_child(
    child: std::process::Child,
    interval: impl Fn() -> std::time::Duration + Send,
    probe: impl Fn() -> Result<(), String> + Send,
) -> Result<std::process::Output, String> {
    let pid = rustix::process::Pid::from_child(&child);
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let watchdog = scope.spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                rx.recv_timeout(poll_interval(interval()))
            {
                if let Err(err) = probe()
                    && matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty))
                {
                    terminate_group(pid, &rx).map_err(|e| format!("{err}: stop runner: {e}"))?;
                    return Err(err);
                }
            }
            Ok(())
        });
        let result = child.wait_with_output();
        drop(tx);
        let output = result.map_err(|e| format!("wait for runner: {e}"))?;
        if let Err(err) = watchdog.join().map_err(|_| "watchdog thread failed")? {
            return Err(format!(
                "{err}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(output)
    })
}

fn poll_interval(interval: std::time::Duration) -> std::time::Duration {
    interval.max(std::time::Duration::from_millis(1))
}

fn terminate_group(
    pid: rustix::process::Pid,
    done: &std::sync::mpsc::Receiver<()>,
) -> rustix::io::Result<()> {
    terminate_group_with(
        done,
        |signal| rustix::process::kill_process_group(pid, signal),
        || match rustix::process::test_kill_process_group(pid) {
            Err(rustix::io::Errno::SRCH) => Ok(false),
            result => result.map(|()| true),
        },
    )
}

fn terminate_group_with(
    done: &std::sync::mpsc::Receiver<()>,
    mut signal: impl FnMut(rustix::process::Signal) -> rustix::io::Result<()>,
    mut group_exists: impl FnMut() -> rustix::io::Result<bool>,
) -> rustix::io::Result<()> {
    use rustix::process::Signal;

    match signal(Signal::TERM) {
        Err(rustix::io::Errno::SRCH) => return Ok(()),
        result => result?,
    }
    // A descendant can close both pipes and outlive the leader. Give any
    // survivors the balance of the grace period before KILL.
    let start = std::time::Instant::now();
    if matches!(
        done.recv_timeout(TERMINATION_GRACE),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ) {
        if !group_exists()? {
            return Ok(());
        }
        std::thread::sleep(TERMINATION_GRACE.saturating_sub(start.elapsed()));
    }
    // The last descendant may have exited during the remaining grace period.
    if !group_exists()? {
        return Ok(());
    }
    match signal(Signal::KILL) {
        Err(rustix::io::Errno::SRCH) => Ok(()),
        result => result,
    }
}

/// Fleet-wide host resource admission policy enforced before booting or leasing devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAdmissionPolicy {
    pub max_booted_devices: u32,
    pub max_host_memory_bytes: u64,
    pub min_free_host_memory_bytes: u64,
    pub max_gpu_sessions: u32,
}

impl Default for HostAdmissionPolicy {
    fn default() -> Self {
        Self {
            max_booted_devices: 8,
            max_host_memory_bytes: 24 * 1024 * 1024 * 1024,
            min_free_host_memory_bytes: 2 * 1024 * 1024 * 1024,
            max_gpu_sessions: 8,
        }
    }
}

/// Persisted `<state_dir>/fleet/admission.json` ledger coordinated under `fleet.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionLedger {
    pub version: u32,
    pub max_booted_devices: u32,
    pub max_host_memory_bytes: u64,
    pub max_gpu_sessions: u32,
    pub active_leases: Vec<String>,
    pub updated_unix_ms: u64,
}

/// Persisted `<state_dir>/fleet/leases/<udid>.json` lease record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceLease {
    pub version: u32,
    pub lease_id: String,
    pub udid: String,
    pub holder_id: String,
    pub holder_pid: u32,
    pub holder_start_ticks: u64,
    pub owner_kind: LeaseOwnerKind,
    pub reset_policy: ResetPolicy,
    pub acquired_unix_ms: u64,
    pub expires_unix_ms: u64,
    #[serde(default)]
    pub pool_slot: Option<String>,
    #[serde(default)]
    pub cgroup_slice: Option<String>,
    #[serde(default)]
    pub vulkan_device_uuid: Option<String>,
    #[serde(default)]
    pub external_process_lease: bool,
    #[serde(default = "default_lease_memory")]
    pub requested_memory_bytes: u64,
    #[serde(default = "default_gpu_requirement")]
    pub requires_gpu: bool,
}

const fn default_lease_memory() -> u64 {
    2 * 1024 * 1024 * 1024
}

const fn default_gpu_requirement() -> bool {
    true
}

/// Request payload for [`FleetSupervisor::acquire_lease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRequest {
    pub udid: String,
    pub holder_id: String,
    pub owner_kind: LeaseOwnerKind,
    pub reset_policy: ResetPolicy,
    pub ttl_ms: u64,
    pub requested_memory_bytes: u64,
    pub requires_gpu: bool,
    pub pool_slot: Option<String>,
    pub cgroup_slice: Option<String>,
    pub vulkan_device_uuid: Option<String>,
}

impl LeaseRequest {
    /// Construct a default `ttl_ms = 5m` exclusive lease request for `udid`.
    #[must_use]
    pub fn new(udid: &str, holder_id: &str, owner_kind: LeaseOwnerKind) -> Self {
        Self {
            udid: udid.to_owned(),
            holder_id: holder_id.to_owned(),
            owner_kind,
            reset_policy: ResetPolicy::Warm,
            ttl_ms: DEFAULT_LEASE_TTL_MS,
            requested_memory_bytes: default_lease_memory(),
            requires_gpu: true,
            pool_slot: None,
            cgroup_slice: None,
            vulkan_device_uuid: None,
        }
    }
}

/// Summary of applying a [`ResetPolicy`] to a device directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetOutcome {
    pub udid: String,
    pub policy: ResetPolicy,
    pub template_restored: bool,
    pub cleared_paths: usize,
}

/// Kernel Samepage Merging (`KSM`) tunable policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KsmConfig {
    pub enabled: bool,
    pub pages_to_scan: u32,
    pub sleep_millisecs: u32,
    pub merge_across_nodes: bool,
}

impl Default for KsmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            pages_to_scan: 1000,
            sleep_millisecs: 20,
            merge_across_nodes: true,
        }
    }
}

/// Snapshot read from `/sys/kernel/mm/ksm/*` (or synthetic sysfs test root).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KsmStatus {
    pub run: u32,
    pub pages_shared: u64,
    pub pages_sharing: u64,
    pub pages_unshared: u64,
    pub pages_to_scan: u32,
    pub sleep_millisecs: u32,
    pub merge_across_nodes: bool,
}

impl KsmStatus {
    /// Read current KSM status from `/sys/kernel/mm/ksm`.
    ///
    /// # Errors
    /// Returns an error string if the sysfs directory is absent or unreadable.
    pub fn read_system() -> Result<Self, String> {
        Self::read_from_dir(Path::new("/sys/kernel/mm/ksm"))
    }

    /// Read current KSM status from `ksm_dir`.
    ///
    /// # Errors
    /// Returns an error string when `run` is absent or malformed.
    pub fn read_from_dir(ksm_dir: &Path) -> Result<Self, String> {
        let run_raw = fs::read_to_string(ksm_dir.join("run"))
            .map_err(|e| format!("read KSM {} failed: {e}", ksm_dir.display()))?;
        let run = run_raw
            .trim()
            .parse::<u32>()
            .map_err(|e| format!("invalid KSM run `{run_raw}`: {e}"))?;
        Ok(Self {
            run,
            pages_shared: read_sysfs_u64(&ksm_dir.join("pages_shared")).unwrap_or(0),
            pages_sharing: read_sysfs_u64(&ksm_dir.join("pages_sharing")).unwrap_or(0),
            pages_unshared: read_sysfs_u64(&ksm_dir.join("pages_unshared")).unwrap_or(0),
            pages_to_scan: u32::try_from(
                read_sysfs_u64(&ksm_dir.join("pages_to_scan")).unwrap_or(0),
            )
            .unwrap_or(u32::MAX),
            sleep_millisecs: u32::try_from(
                read_sysfs_u64(&ksm_dir.join("sleep_millisecs")).unwrap_or(0),
            )
            .unwrap_or(u32::MAX),
            merge_across_nodes: read_sysfs_u64(&ksm_dir.join("merge_across_nodes")).unwrap_or(0)
                != 0,
        })
    }

    /// Apply `config` onto `ksm_dir` and read back the updated status.
    ///
    /// # Errors
    /// Returns truthful permission or I/O errors when unprivileged writes are denied.
    pub fn apply_to_dir(ksm_dir: &Path, config: KsmConfig) -> Result<Self, String> {
        let run_val = if config.enabled { "1" } else { "0" };
        let merge_val = if config.merge_across_nodes { "1" } else { "0" };
        write_sysfs_str(
            &ksm_dir.join("pages_to_scan"),
            &config.pages_to_scan.to_string(),
        )?;
        write_sysfs_str(
            &ksm_dir.join("sleep_millisecs"),
            &config.sleep_millisecs.to_string(),
        )?;
        write_sysfs_str(&ksm_dir.join("merge_across_nodes"), merge_val)?;
        write_sysfs_str(&ksm_dir.join("run"), run_val)?;
        Self::read_from_dir(ksm_dir)
    }

    /// Estimated RAM bytes saved by page deduplication (`pages_sharing * page_size`).
    #[must_use]
    pub const fn estimated_saved_bytes(self, page_size: u64) -> u64 {
        self.pages_sharing.saturating_mul(page_size)
    }
}

/// Exclusive `flock`-backed guard for one leased device under `XSIM_STATE_DIR/fleet/leases/`.
#[derive(Debug)]
pub struct LeaseGuard {
    fleet_root: PathBuf,
    policy: HostAdmissionPolicy,
    lease: DeviceLease,
    lock_file: File,
    disarmed: bool,
}

impl LeaseGuard {
    /// Immutable view of the underlying [`DeviceLease`].
    #[must_use]
    pub const fn lease(&self) -> &DeviceLease {
        &self.lease
    }

    /// Consume this guard while returning both the lease record and a duplicated `flock` lockfile
    /// so the caller retains OS-level lock ownership across handoff.
    ///
    /// # Errors
    /// Returns an error string when duplicating the lock descriptor fails (without disarming Drop).
    pub fn into_parts(mut self) -> Result<(DeviceLease, File), String> {
        let cloned = self
            .lock_file
            .try_clone()
            .map_err(|e| format!("clone lease lock fd failed: {e}"))?;
        self.disarmed = true;
        Ok((self.lease.clone(), cloned))
    }

    #[cfg(test)]
    pub(crate) fn duplicate_lock(&self) -> io::Result<File> {
        self.lock_file.try_clone()
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let sup = FleetSupervisor {
            fleet_root: self.fleet_root.clone(),
            policy: self.policy,
            synthetic_meminfo: None,
        };
        drop(sup.with_fleet_lock(|| sup.release_lease_locked(self)));
        if !self.disarmed {
            unlock_best_effort(&self.lock_file);
        }
    }
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort advisory flock unlock during drop/handoff/error rollback"
)]
fn unlock_best_effort(file: &File) {
    let _ = flock(file, FlockOperation::Unlock);
}

/// Host fleet coordinator managing `flock` admission, device leases, and reset actions.
#[derive(Debug, Clone)]
pub struct FleetSupervisor {
    fleet_root: PathBuf,
    policy: HostAdmissionPolicy,
    synthetic_meminfo: Option<MemInfoSnapshot>,
}

impl FleetSupervisor {
    /// Create a supervisor rooted at `<state_dir>/fleet`.
    #[must_use]
    pub fn new(state_dir: &Path, policy: HostAdmissionPolicy) -> Self {
        Self {
            fleet_root: state_dir.join("fleet"),
            policy,
            synthetic_meminfo: None,
        }
    }

    /// Override `/proc/meminfo` sampling for deterministic admission tests.
    #[must_use]
    pub const fn with_meminfo_override(mut self, mem: MemInfoSnapshot) -> Self {
        self.synthetic_meminfo = Some(mem);
        self
    }

    /// Path to `<state_dir>/fleet`.
    #[must_use]
    pub fn fleet_root(&self) -> &Path {
        &self.fleet_root
    }

    /// Execute `op` while holding an exclusive advisory `flock` on `fleet/fleet.lock`.
    ///
    /// # Errors
    /// Returns an error string when lock directory/file creation, locking, or `op` fails.
    pub fn with_fleet_lock<T>(&self, op: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        self.ensure_layout()?;
        let lock_path = self.fleet_root.join("fleet.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("open {} failed: {e}", lock_path.display()))?;
        flock(&file, FlockOperation::LockExclusive)
            .map_err(|e| format!("flock {} failed: {e}", lock_path.display()))?;
        let res = op();
        if let Err(unlock_err) = flock(&file, FlockOperation::Unlock)
            && res.is_ok()
        {
            return Err(format!(
                "unlock {} failed: {unlock_err}",
                lock_path.display()
            ));
        }
        res
    }

    /// Atomically admit and acquire an exclusive `flock` + JSON lease for `req.udid`.
    ///
    /// # Errors
    /// Returns an error string if the device is already actively leased or host admission rejects it.
    pub fn acquire_lease(&self, req: &LeaseRequest) -> Result<LeaseGuard, String> {
        validate_safe_token("udid", &req.udid)?;
        validate_safe_token("holder_id", &req.holder_id)?;
        if req.ttl_ms == 0 {
            return Err("lease ttl_ms must be > 0".to_owned());
        }
        let now_ms = now_unix_ms();
        self.with_fleet_lock(|| self.acquire_locked(req, now_ms))
    }

    /// Extend an existing lease TTL atomically under `fleet.lock`.
    ///
    /// # Errors
    /// Returns an error string if the on-disk lease no longer matches or `ttl_ms == 0`.
    pub fn renew_lease(&self, guard: &mut LeaseGuard, ttl_ms: u64) -> Result<DeviceLease, String> {
        if ttl_ms == 0 {
            return Err("renew ttl_ms must be > 0".to_owned());
        }
        let now_ms = now_unix_ms();
        self.with_fleet_lock(|| {
            let path = self.lease_json_path(&guard.lease.udid);
            let mut cur = read_json_file::<DeviceLease>(&path)?;
            if cur.lease_id != guard.lease.lease_id {
                return Err(format!(
                    "lease {} superseded on disk by {}",
                    guard.lease.lease_id, cur.lease_id
                ));
            }
            cur.expires_unix_ms = now_ms.saturating_add(ttl_ms);
            write_json_atomic(&path, &cur)?;
            guard.lease = cur.clone();
            Ok(cur)
        })
    }

    /// Release `guard` explicitly, removing its lease file and updating `admission.json`.
    ///
    /// # Errors
    /// Returns an error string if releasing or updating `admission.json` fails.
    pub fn release_lease(&self, mut guard: LeaseGuard) -> Result<DeviceLease, String> {
        self.with_fleet_lock(|| self.release_lease_locked(&mut guard))?;
        Ok(guard.lease.clone())
    }

    /// Transfer an acquired device lease to a long-lived detached daemon PID (`xsim-serve`)
    /// so `simctl boot` can exit while `FleetSupervisor` continues tracking active admission.
    ///
    /// # Errors
    /// Returns an error string when `holder_pid` is not live or lease state diverges on disk.
    pub fn handoff_lease_to_process(
        &self,
        mut guard: LeaseGuard,
        holder_pid: u32,
        holder_start_ticks: u64,
        vulkan_device_uuid: Option<&str>,
    ) -> Result<DeviceLease, String> {
        if holder_pid == 0 {
            return Err("detached lease holder_pid must be > 0".to_owned());
        }
        let observed = read_proc_start_ticks(holder_pid)
            .ok_or_else(|| format!("detached lease holder pid {holder_pid} is not alive"))?;
        if observed != holder_start_ticks {
            return Err(format!(
                "detached lease holder pid {holder_pid} start_ticks mismatch ({observed} != {holder_start_ticks})"
            ));
        }
        let now_ms = now_unix_ms();
        let updated = self.with_fleet_lock(|| {
            let path = self.lease_json_path(&guard.lease.udid);
            let mut cur: DeviceLease = read_json_file(&path)?;
            if cur.lease_id != guard.lease.lease_id {
                return Err(format!(
                    "lease {} superseded on disk by {}",
                    guard.lease.lease_id, cur.lease_id
                ));
            }
            cur.holder_pid = holder_pid;
            cur.holder_start_ticks = holder_start_ticks;
            cur.external_process_lease = true;
            if let Some(uuid) = vulkan_device_uuid {
                cur.vulkan_device_uuid = Some(uuid.to_owned());
            }
            write_json_atomic(&path, &cur)?;
            let remaining = self.read_all_leases_locked()?;
            self.write_admission_ledger(&remaining, now_ms)?;
            Ok(cur)
        })?;
        guard.lease = updated.clone();
        guard.disarmed = true;
        unlock_best_effort(&guard.lock_file);
        Ok(updated)
    }

    /// Release a detached lease owned by `owner_kind` during `simctl shutdown`, returning `true`
    /// if a matching lease existed and was removed.
    ///
    /// # Errors
    /// Returns an error string if `udid` is invalid or `fleet.lock` / JSON cleanup fails.
    pub fn release_session_lease(
        &self,
        udid: &str,
        owner_kind: LeaseOwnerKind,
    ) -> Result<bool, String> {
        validate_safe_token("udid", udid)?;
        let now_ms = now_unix_ms();
        self.with_fleet_lock(|| {
            let path = self.lease_json_path(udid);
            if !path.is_file() {
                return Ok(false);
            }
            let current: DeviceLease = read_json_file(&path)?;
            if current.owner_kind != owner_kind {
                return Ok(false);
            }
            drop(fs::remove_file(&path));
            let remaining = self.read_all_leases_locked()?;
            self.write_admission_ledger(&remaining, now_ms)?;
            Ok(true)
        })
    }

    pub(crate) fn acquire_lease_unlocked(
        &self,
        req: &LeaseRequest,
        now_ms: u64,
    ) -> Result<LeaseGuard, String> {
        self.acquire_locked(req, now_ms)
    }

    // Release the device before publishing availability by unlocking fleet.lock.
    // Closing the guard alone can leave a forked child holding the flock until exec.
    pub(crate) fn release_lease_locked(&self, guard: &mut LeaseGuard) -> Result<(), String> {
        guard.disarmed = true;
        let lease = &guard.lease;
        let cleanup = self.release_lease_by_id_unlocked(&lease.udid, &lease.lease_id);
        let unlock = flock(&guard.lock_file, FlockOperation::Unlock)
            .map_err(|e| format!("unlock lease for {} failed: {e}", lease.udid));
        cleanup.and(unlock)
    }

    fn release_lease_by_id_unlocked(&self, udid: &str, lease_id: &str) -> Result<(), String> {
        let json_path = self.lease_json_path(udid);
        if json_path.exists() {
            let current: DeviceLease = read_json_file(&json_path)?;
            if current.lease_id == lease_id {
                fs::remove_file(&json_path).map_err(|e| format!("release lease {udid}: {e}"))?;
            }
        }
        let remaining = self.read_all_leases_locked()?;
        self.write_admission_ledger(&remaining, now_unix_ms())
    }

    /// Sweep expired or dead-PID leases (whose `.lock` `flock` is free) and return removed UDIDs.
    ///
    /// # Errors
    /// Returns an error string when directory enumeration or ledger update fails.
    pub fn sweep_stale_leases(&self) -> Result<Vec<String>, String> {
        let now_ms = now_unix_ms();
        self.with_fleet_lock(|| self.sweep_locked(now_ms))
    }

    /// List all currently valid, non-stale leases under `fleet/leases/`.
    ///
    /// # Errors
    /// Returns an error string when lock acquisition or JSON decoding fails.
    pub fn list_leases(&self) -> Result<Vec<DeviceLease>, String> {
        let now_ms = now_unix_ms();
        self.with_fleet_lock(|| {
            let _swept = self.sweep_locked(now_ms)?;
            self.read_all_leases_locked()
        })
    }

    /// Apply a device [`ResetPolicy`] onto mutable `device_data_dir` using optional `template_data_dir`.
    ///
    /// # Errors
    /// Returns an error string when filesystem clean/restore operations fail.
    pub fn apply_device_reset(
        udid: &str,
        policy: ResetPolicy,
        device_data_dir: &Path,
        template_data_dir: Option<&Path>,
    ) -> Result<ResetOutcome, String> {
        validate_safe_token("udid", udid)?;
        let mut outcome = ResetOutcome {
            udid: udid.to_owned(),
            policy,
            template_restored: false,
            cleared_paths: 0,
        };
        match policy {
            ResetPolicy::None | ResetPolicy::Warm => {}
            ResetPolicy::Cold => {
                outcome.cleared_paths = clear_transient_caches(device_data_dir)?;
            }
            ResetPolicy::Erase => {
                if device_data_dir.exists() {
                    fs::remove_dir_all(device_data_dir)
                        .map_err(|e| format!("erase {} failed: {e}", device_data_dir.display()))?;
                    outcome.cleared_paths = 1;
                }
                fs::create_dir_all(device_data_dir)
                    .map_err(|e| format!("recreate {} failed: {e}", device_data_dir.display()))?;
            }
            ResetPolicy::Snapshot => {
                let tpl = template_data_dir.ok_or_else(|| {
                    format!("snapshot reset for {udid} requires a template data dir")
                })?;
                if !tpl.is_dir() {
                    return Err(format!("template dir absent: {}", tpl.display()));
                }
                restore_dir_from_template(tpl, device_data_dir)?;
                outcome.template_restored = true;
            }
        }
        Ok(outcome)
    }

    fn ensure_layout(&self) -> Result<(), String> {
        for sub in ["", "leases", "pool"] {
            let dir = if sub.is_empty() {
                self.fleet_root.clone()
            } else {
                self.fleet_root.join(sub)
            };
            fs::create_dir_all(&dir)
                .map_err(|e| format!("create fleet dir {} failed: {e}", dir.display()))?;
        }
        Ok(())
    }

    fn acquire_locked(&self, req: &LeaseRequest, now_ms: u64) -> Result<LeaseGuard, String> {
        let _swept = self.sweep_locked(now_ms)?;
        let active = self.read_all_leases_locked()?;
        self.check_admission(&active, req)?;

        let lock_path = self.lease_lock_path(&req.udid);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("open lease lock {} failed: {e}", lock_path.display()))?;
        if let Err(err) = flock(&lock_file, FlockOperation::NonBlockingLockExclusive) {
            return Err(format!("device `{}` already locked: {err}", req.udid));
        }
        if self.lease_json_path(&req.udid).exists() {
            let existing: DeviceLease = match read_json_file(&self.lease_json_path(&req.udid)) {
                Ok(lease) => lease,
                Err(err) => {
                    unlock_best_effort(&lock_file);
                    return Err(err);
                }
            };
            if !is_lease_stale(&existing, now_ms, false) {
                unlock_best_effort(&lock_file);
                return Err(format!(
                    "device `{}` actively leased by `{}`",
                    req.udid, existing.holder_id
                ));
            }
        }

        let pid = std::process::id();
        let start_ticks = read_proc_start_ticks(pid).unwrap_or(0);
        let seq = NEXT_LEASE_SEQ.fetch_add(1, Ordering::Relaxed);
        let lease = DeviceLease {
            version: FLEET_SCHEMA_VERSION,
            lease_id: format!("lease-{pid}-{now_ms}-{seq}"),
            udid: req.udid.clone(),
            holder_id: req.holder_id.clone(),
            holder_pid: pid,
            holder_start_ticks: start_ticks,
            owner_kind: req.owner_kind,
            reset_policy: req.reset_policy,
            acquired_unix_ms: now_ms,
            expires_unix_ms: now_ms.saturating_add(req.ttl_ms),
            pool_slot: req.pool_slot.clone(),
            cgroup_slice: req.cgroup_slice.clone(),
            vulkan_device_uuid: req.vulkan_device_uuid.clone(),
            external_process_lease: false,
            requested_memory_bytes: req.requested_memory_bytes,
            requires_gpu: req.requires_gpu,
        };
        write_json_atomic(&self.lease_json_path(&req.udid), &lease)?;
        let updated = self.read_all_leases_locked()?;
        self.write_admission_ledger(&updated, now_ms)?;
        Ok(LeaseGuard {
            fleet_root: self.fleet_root.clone(),
            policy: self.policy,
            lease,
            lock_file,
            disarmed: false,
        })
    }

    fn check_admission(&self, active: &[DeviceLease], req: &LeaseRequest) -> Result<(), String> {
        let active_count = u32::try_from(active.len()).unwrap_or(u32::MAX);
        if active_count >= self.policy.max_booted_devices {
            return Err(format!(
                "host admission full: {active_count}/{} devices leased",
                self.policy.max_booted_devices
            ));
        }
        let gpu_count =
            u32::try_from(active.iter().filter(|l| l.requires_gpu).count()).unwrap_or(u32::MAX);
        if req.requires_gpu && gpu_count >= self.policy.max_gpu_sessions {
            return Err(format!(
                "gpu admission full: {gpu_count}/{} gpu sessions active",
                self.policy.max_gpu_sessions
            ));
        }
        let mem = match self.synthetic_meminfo {
            Some(m) => m,
            None => sample_host_memory()?.0,
        };
        let required_avail = self
            .policy
            .min_free_host_memory_bytes
            .saturating_add(req.requested_memory_bytes);
        if mem.available_bytes < required_avail {
            let avail = mem.available_bytes;
            return Err(format!(
                "insufficient host memory for admission: {avail} avail < {required_avail} required"
            ));
        }
        let projected_alloc = active
            .iter()
            .fold(req.requested_memory_bytes, |total, lease| {
                total.saturating_add(lease.requested_memory_bytes)
            });
        if projected_alloc > self.policy.max_host_memory_bytes {
            let max_mem = self.policy.max_host_memory_bytes;
            return Err(format!(
                "fleet memory cap exceeded: {projected_alloc} > {max_mem}"
            ));
        }
        Ok(())
    }

    fn sweep_locked(&self, now_ms: u64) -> Result<Vec<String>, String> {
        let leases_dir = self.fleet_root.join("leases");
        let entries = fs::read_dir(&leases_dir)
            .map_err(|e| format!("read {} failed: {e}", leases_dir.display()))?;
        let mut removed = Vec::new();
        for entry in entries {
            let Ok(ent) = entry else { continue };
            let path = ent.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            // A torn lease cannot supply its own UDID. Probe the sibling lock
            // under fleet.lock and keep the lock inode for future acquisitions.
            let Some(udid) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !self.try_probe_lock_free(udid) {
                continue;
            }
            if let Ok(lease) = read_json_file::<DeviceLease>(&path)
                && !is_lease_stale(&lease, now_ms, true)
            {
                continue;
            }
            fs::remove_file(&path)
                .map_err(|e| format!("remove lease {} failed: {e}", path.display()))?;
            removed.push(udid.to_owned());
        }
        if !removed.is_empty() {
            let remaining = self.read_all_leases_locked()?;
            self.write_admission_ledger(&remaining, now_ms)?;
        }
        Ok(removed)
    }

    fn try_probe_lock_free(&self, udid: &str) -> bool {
        let lock_path = self.lease_lock_path(udid);
        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => file,
            Err(err) => return err.kind() == io::ErrorKind::NotFound,
        };
        if flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok() {
            let unlocked = flock(&file, FlockOperation::Unlock);
            debug_assert!(unlocked.is_ok());
            true
        } else {
            false
        }
    }

    fn read_all_leases_locked(&self) -> Result<Vec<DeviceLease>, String> {
        let leases_dir = self.fleet_root.join("leases");
        let entries = fs::read_dir(&leases_dir)
            .map_err(|e| format!("read {} failed: {e}", leases_dir.display()))?;
        let mut out = Vec::new();
        for entry in entries {
            let Ok(ent) = entry else { continue };
            let path = ent.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(lease) = read_json_file::<DeviceLease>(&path) {
                out.push(lease);
            }
        }
        out.sort_by(|a, b| a.udid.cmp(&b.udid));
        Ok(out)
    }

    fn write_admission_ledger(&self, active: &[DeviceLease], now_ms: u64) -> Result<(), String> {
        let ledger = AdmissionLedger {
            version: FLEET_SCHEMA_VERSION,
            max_booted_devices: self.policy.max_booted_devices,
            max_host_memory_bytes: self.policy.max_host_memory_bytes,
            max_gpu_sessions: self.policy.max_gpu_sessions,
            active_leases: active.iter().map(|l| l.udid.clone()).collect(),
            updated_unix_ms: now_ms,
        };
        write_json_atomic(&self.fleet_root.join("admission.json"), &ledger)
    }

    fn lease_lock_path(&self, udid: &str) -> PathBuf {
        self.fleet_root.join("leases").join(format!("{udid}.lock"))
    }

    fn lease_json_path(&self, udid: &str) -> PathBuf {
        self.fleet_root.join("leases").join(format!("{udid}.json"))
    }
}

fn is_lease_stale(lease: &DeviceLease, now_ms: u64, lock_free: bool) -> bool {
    if !lease.external_process_lease && (lock_free || now_ms >= lease.expires_unix_ms) {
        return true;
    }
    let Some(ticks) = read_proc_start_ticks(lease.holder_pid) else {
        return true;
    };
    ticks != lease.holder_start_ticks
}

fn clear_transient_caches(device_data_dir: &Path) -> Result<usize, String> {
    let mut removed = 0usize;
    for rel in ["tmp", "Library/Caches"] {
        let target = device_data_dir.join(rel);
        if target.exists() {
            fs::remove_dir_all(&target)
                .map_err(|e| format!("remove {} failed: {e}", target.display()))?;
            fs::create_dir_all(&target)
                .map_err(|e| format!("recreate {} failed: {e}", target.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn restore_dir_from_template(src: &Path, dst: &Path) -> Result<(), String> {
    restore_directory_atomic_with(src, dst, try_copy_dir_reflink)
}

fn restore_directory_atomic_with(
    src: &Path,
    dst: &Path,
    reflink_fn: fn(&Path, &Path) -> bool,
) -> Result<(), String> {
    let raw_parent = dst
        .parent()
        .ok_or_else(|| format!("invalid target dir {}", dst.display()))?;
    let parent = if raw_parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        raw_parent
    };
    fs::create_dir_all(parent)
        .map_err(|e| format!("create parent {} failed: {e}", parent.display()))?;
    let pid = std::process::id();
    let seq = NEXT_LEASE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!(".restore-tmp-{pid}-{seq}"));
    let backup = parent.join(format!(".restore-old-{pid}-{seq}"));
    fs::create_dir(&staging).map_err(|e| format!("stage {} failed: {e}", staging.display()))?;
    copy_tree_reflink_or_fallback(src, &staging, reflink_fn)
        .and_then(|()| activate_restore(parent, &staging, dst, &backup))
        .inspect_err(|_| drop(fs::remove_dir_all(&staging)))
}

/// Attempt fast `CoW` copy (`cp -a --reflink=auto <src>/. <dst>`), clearing partial output on error.
pub(crate) fn try_copy_dir_reflink(src: &Path, dst: &Path) -> bool {
    if fs::create_dir_all(dst).is_err() {
        return false;
    }
    let ok = std::process::Command::new("cp")
        .arg("-a")
        .arg("--reflink=auto")
        .arg(src.join("."))
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !ok {
        drop(fs::remove_dir_all(dst));
    }
    ok
}

fn copy_tree_reflink_or_fallback(
    src: &Path,
    dst: &Path,
    reflink_fn: fn(&Path, &Path) -> bool,
) -> Result<(), String> {
    if reflink_fn(src, dst) {
        return Ok(());
    }
    drop(fs::remove_dir_all(dst));
    copy_dir_recursive(src, dst)
}

fn activate_restore(
    parent: &Path,
    staging: &Path,
    dst: &Path,
    backup: &Path,
) -> Result<(), String> {
    // Serialize the two renames and rollback, while allowing concurrent copies.
    let lock = File::open(parent).map_err(|e| format!("open {} failed: {e}", parent.display()))?;
    flock(&lock, FlockOperation::LockExclusive)
        .map_err(|e| format!("lock {} failed: {e}", parent.display()))?;
    let had_data = dst
        .try_exists()
        .map_err(|e| format!("stat {} failed: {e}", dst.display()))?;
    if had_data {
        if !dst.is_dir() {
            return Err(format!(
                "restore target is not a directory: {}",
                dst.display()
            ));
        }
        fs::rename(dst, backup).map_err(|e| format!("backup {} failed: {e}", dst.display()))?;
    }
    if let Err(err) = fs::rename(staging, dst) {
        let failure = format!("activate restored {} failed: {err}", dst.display());
        if had_data && let Err(rollback) = fs::rename(backup, dst) {
            return Err(format!(
                "{failure}, rollback from {} failed: {rollback}",
                backup.display()
            ));
        }
        return Err(failure);
    }
    drop(lock);
    if had_data {
        drop(fs::remove_dir_all(backup));
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {} failed: {e}", dst.display()))?;
    let entries =
        fs::read_dir(src).map_err(|e| format!("readdir {} failed: {e}", src.display()))?;
    for entry in entries {
        let ent = entry.map_err(|e| format!("dirent {} failed: {e}", src.display()))?;
        let s_path = ent.path();
        let d_path = dst.join(ent.file_name());
        let meta = fs::symlink_metadata(&s_path)
            .map_err(|e| format!("metadata {} failed: {e}", s_path.display()))?;
        let ftype = meta.file_type();
        if ftype.is_symlink() {
            let target = fs::read_link(&s_path)
                .map_err(|e| format!("read_link {} failed: {e}", s_path.display()))?;
            symlink(&target, &d_path)
                .map_err(|e| format!("symlink {} failed: {e}", d_path.display()))?;
        } else if ftype.is_dir() {
            copy_dir_recursive(&s_path, &d_path)?;
            drop(fs::set_permissions(&d_path, meta.permissions()));
        } else if ftype.is_file() {
            fs::copy(&s_path, &d_path).map_err(|e| {
                format!(
                    "copy {} -> {} failed: {e}",
                    s_path.display(),
                    d_path.display()
                )
            })?;
            drop(fs::set_permissions(&d_path, meta.permissions()));
        }
    }
    Ok(())
}

/// Validate that `token` is non-empty safe filename ASCII without path separators.
///
/// # Errors
/// Returns an error string when `token` is empty or contains disallowed characters.
pub fn validate_safe_token(field: &str, token: &str) -> Result<(), String> {
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        || token == "."
        || token == ".."
    {
        return Err(format!("invalid {field} token {token:?}"));
    }
    Ok(())
}

/// Atomically serialize `val` as JSON to `path` using a PID-unique temporary sibling.
///
/// # Errors
/// Returns an error string on serialization, write, or rename failure.
pub fn write_json_atomic<T: Serialize>(path: &Path, val: &T) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("missing parent for {}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("create parent {} failed: {e}", parent.display()))?;
    let body = serde_json::to_string_pretty(val)
        .map_err(|e| format!("serialize {} failed: {e}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let seq = NEXT_LEASE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let mut file =
        File::create_new(&tmp).map_err(|e| format!("create {} failed: {e}", tmp.display()))?;
    file.write_all(body.as_bytes())
        .map_err(|e| format!("write {} failed: {e}", tmp.display()))
        .and_then(|()| {
            fs::rename(&tmp, path).map_err(|e| format!("rename {} failed: {e}", path.display()))
        })
        .inspect_err(|_| drop(fs::remove_file(&tmp)))
}

/// Read and deserialize a JSON file at `path`.
///
/// # Errors
/// Returns an error string on I/O or JSON parse failure.
pub fn read_json_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let raw =
        fs::read_to_string(path).map_err(|e| format!("read {} failed: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse {} failed: {e}", path.display()))
}

/// Current UNIX wall-clock time in milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}

fn read_sysfs_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

fn write_sysfs_str(path: &Path, value: &str) -> Result<(), String> {
    fs::write(path, value).map_err(|e| {
        let kind = if e.kind() == io::ErrorKind::PermissionDenied {
            "permission denied"
        } else {
            "io error"
        };
        format!("write {} ({kind}): {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        PathBuf::from(format!("/tmp/xsim-sup-{tag}-{nanos}"))
    }

    fn plentiful_mem() -> MemInfoSnapshot {
        MemInfoSnapshot {
            total_bytes: 32 * 1024 * 1024 * 1024,
            available_bytes: 20 * 1024 * 1024 * 1024,
            swap_total_bytes: 0,
            swap_free_bytes: 0,
        }
    }

    #[test]
    fn enforces_exclusive_flock_leases_and_admission_bounds() {
        let state = temp_state_dir("lease");
        let policy = HostAdmissionPolicy {
            max_booted_devices: 2,
            ..HostAdmissionPolicy::default()
        };
        let sup = FleetSupervisor::new(&state, policy).with_meminfo_override(plentiful_mem());
        let g1 = sup
            .acquire_lease(&LeaseRequest::new(
                "DEV-1",
                "xctest-1",
                LeaseOwnerKind::Xctest,
            ))
            .unwrap();
        assert!(
            sup.acquire_lease(&LeaseRequest::new(
                "DEV-1",
                "xctest-2",
                LeaseOwnerKind::Xctest
            ))
            .is_err()
        );
        let g2 = sup
            .acquire_lease(&LeaseRequest::new(
                "DEV-2",
                "xctest-1",
                LeaseOwnerKind::Xctest,
            ))
            .unwrap();
        assert!(
            sup.acquire_lease(&LeaseRequest::new(
                "DEV-3",
                "xctest-1",
                LeaseOwnerKind::Xctest
            ))
            .is_err()
        );
        assert_eq!(sup.list_leases().unwrap().len(), 2);

        drop(g1);
        drop(g2);
        assert_eq!(sup.list_leases().unwrap().len(), 0);
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn sweep_respects_locked_corrupt_leases_and_allows_reacquisition() {
        let state = temp_state_dir("corrupt");
        let sup = FleetSupervisor::new(&state, HostAdmissionPolicy::default())
            .with_meminfo_override(plentiful_mem());
        let req = LeaseRequest::new("D.1", "worker", LeaseOwnerKind::Pool);
        let guard = sup.acquire_lease(&req).unwrap();
        let path = sup.lease_json_path(&req.udid);
        fs::write(&path, "{").unwrap();
        assert_eq!(sup.sweep_stale_leases().unwrap(), Vec::<String>::new());
        assert!(path.is_file());
        assert!(sup.acquire_lease(&req).is_err());
        assert!(sup.release_lease(guard).is_err());
        assert_eq!(sup.sweep_stale_leases().unwrap(), ["D.1"]);
        assert!(!path.exists());
        fs::remove_file(sup.lease_lock_path(&req.udid)).unwrap();
        fs::write(&path, [0xff]).unwrap();
        let guard = sup.acquire_lease(&req).unwrap();
        assert_eq!(sup.list_leases().unwrap(), [guard.lease().clone()]);
        sup.release_lease(guard).unwrap();
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn failed_json_rename_removes_the_temporary_sibling() {
        let root = temp_state_dir("rename");
        let path = root.join("occupied.json");
        fs::create_dir_all(&path).unwrap();
        assert!(
            write_json_atomic(&path, &42)
                .unwrap_err()
                .contains("rename")
        );
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_copy_and_activation_preserve_previous_data() {
        let root = temp_state_dir("restore-rollback");
        let dst = root.join("data");
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("marker"), "old").unwrap();
        let missing = root.join("missing");
        assert!(restore_dir_from_template(&missing, &dst).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        let file = dst.join("marker");
        let template = root.join("template");
        fs::create_dir(&template).unwrap();
        assert!(restore_dir_from_template(&template, &file).is_err());
        fs::remove_dir(template).unwrap();
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
        let err = activate_restore(&root, &missing, &dst, &root.join("backup")).unwrap_err();
        assert!(err.contains("activate restored"), "{err}");
        assert_eq!(fs::read_to_string(dst.join("marker")).unwrap(), "old");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_restores_publish_one_complete_template_without_leftovers() {
        let root = temp_state_dir("restore-concurrent");
        let dst = root.join("data");
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("old"), "obsolete").unwrap();
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for i in 0..4 {
                let src = root.join(format!("template-{i}"));
                fs::create_dir(&src).unwrap();
                fs::write(src.join("marker"), i.to_string()).unwrap();
                fs::write(src.join(i.to_string()), "complete").unwrap();
                let (barrier, dst) = (&barrier, &dst);
                scope.spawn(move || {
                    barrier.wait();
                    restore_dir_from_template(&src, dst).unwrap();
                });
            }
        });
        let marker = fs::read_to_string(dst.join("marker")).unwrap();
        assert!(dst.join(marker).is_file());
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 5);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn watchdog_floors_zero_and_submillisecond_intervals() {
        use std::time::Duration;
        let floor = Duration::from_millis(1);
        assert_eq!(poll_interval(Duration::ZERO), floor);
        assert_eq!(poll_interval(Duration::from_nanos(1)), floor);
        assert_eq!(poll_interval(TERMINATION_GRACE), TERMINATION_GRACE);
    }

    #[test]
    fn sweeps_stale_lease_and_restores_snapshot_template() {
        let state = temp_state_dir("stale");
        let sup = FleetSupervisor::new(&state, HostAdmissionPolicy::default())
            .with_meminfo_override(plentiful_mem());
        assert!(sup.with_fleet_lock(|| Ok(())).is_ok());

        let dead_lease = DeviceLease {
            version: FLEET_SCHEMA_VERSION,
            lease_id: "stale-1".to_owned(),
            udid: "DEV-STALE".to_owned(),
            holder_id: "dead-worker".to_owned(),
            holder_pid: u32::MAX - 1,
            holder_start_ticks: 1,
            owner_kind: LeaseOwnerKind::Simctl,
            reset_policy: ResetPolicy::Cold,
            acquired_unix_ms: 1,
            expires_unix_ms: 2,
            pool_slot: None,
            cgroup_slice: None,
            vulkan_device_uuid: None,
            external_process_lease: false,
            requested_memory_bytes: default_lease_memory(),
            requires_gpu: true,
        };
        assert!(write_json_atomic(&sup.lease_json_path("DEV-STALE"), &dead_lease).is_ok());
        assert_eq!(sup.sweep_stale_leases().unwrap(), vec!["DEV-STALE"]);

        let tpl = state.join("tpl_data");
        let dev_data = state.join("dev_data");
        assert!(fs::create_dir_all(tpl.join("Library")).is_ok());
        assert!(fs::write(tpl.join("Library/marker.txt"), "golden").is_ok());
        assert!(fs::create_dir_all(dev_data.join("Library")).is_ok());
        assert!(fs::write(dev_data.join("Library/dirty.txt"), "old").is_ok());

        let outcome = FleetSupervisor::apply_device_reset(
            "DEV-1",
            ResetPolicy::Snapshot,
            &dev_data,
            Some(&tpl),
        )
        .unwrap();
        assert!(outcome.template_restored);
        assert!(dev_data.join("Library/marker.txt").is_file());
        assert!(!dev_data.join("Library/dirty.txt").exists());
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn reads_and_updates_synthetic_ksm_sysfs() {
        let ksm = temp_state_dir("ksm");
        assert!(fs::create_dir_all(&ksm).is_ok());
        for (name, val) in [
            ("run", "0"),
            ("pages_shared", "128"),
            ("pages_sharing", "1024"),
            ("pages_unshared", "64"),
            ("pages_to_scan", "100"),
            ("sleep_millisecs", "200"),
            ("merge_across_nodes", "0"),
        ] {
            assert!(fs::write(ksm.join(name), val).is_ok());
        }
        let updated = KsmStatus::apply_to_dir(&ksm, KsmConfig::default()).unwrap();
        assert_eq!(updated.run, 1);
        assert_eq!(updated.pages_to_scan, 1000);
        assert_eq!(updated.estimated_saved_bytes(4096), 4_194_304);
        assert!(fs::remove_dir_all(&ksm).is_ok());
    }

    #[test]
    fn enforces_negative_space_validation_and_preserves_symlinks_permissions_and_policy() {
        for bad in ["", ".", "..", "a/b", "a b"] {
            assert!(validate_safe_token("udid", bad).is_err());
        }
        let state = temp_state_dir("neg");
        let policy = HostAdmissionPolicy {
            max_booted_devices: 5,
            max_host_memory_bytes: 4 * 1024 * 1024 * 1024,
            min_free_host_memory_bytes: 2 * 1024 * 1024 * 1024,
            max_gpu_sessions: 1,
        };
        let sup = FleetSupervisor::new(&state, policy).with_meminfo_override(plentiful_mem());
        let mut bad_ttl = LeaseRequest::new("D1", "h1", LeaseOwnerKind::Xctest);
        bad_ttl.ttl_ms = 0;
        assert!(sup.acquire_lease(&bad_ttl).is_err());

        let mut g1 = sup
            .acquire_lease(&LeaseRequest::new("D1", "h1", LeaseOwnerKind::Xctest))
            .unwrap();
        assert!(sup.renew_lease(&mut g1, 0).is_err());
        assert!(sup.renew_lease(&mut g1, 60_000).is_ok());
        assert!(
            sup.acquire_lease(&LeaseRequest::new("D2", "h2", LeaseOwnerKind::Simctl))
                .unwrap_err()
                .contains("gpu admission full")
        );

        let low_mem_sup =
            FleetSupervisor::new(&state, policy).with_meminfo_override(MemInfoSnapshot {
                total_bytes: 4 * 1024 * 1024 * 1024,
                available_bytes: 1024 * 1024 * 1024,
                swap_total_bytes: 0,
                swap_free_bytes: 0,
            });
        let mut no_gpu = LeaseRequest::new("D3", "h3", LeaseOwnerKind::Bench);
        no_gpu.requires_gpu = false;
        assert!(
            low_mem_sup
                .acquire_lease(&no_gpu)
                .unwrap_err()
                .contains("insufficient host memory")
        );
        no_gpu.requested_memory_bytes = 5 * 1024 * 1024 * 1024;
        assert!(
            sup.acquire_lease(&no_gpu)
                .unwrap_err()
                .contains("fleet memory cap exceeded")
        );
        drop(g1);
        let ledger: AdmissionLedger = read_json_file(&state.join("fleet/admission.json")).unwrap();
        assert_eq!(ledger.max_booted_devices, 5);
        assert_eq!(ledger.max_gpu_sessions, 1);

        assert!(KsmStatus::read_from_dir(&state.join("no-ksm")).is_err());
        assert!(KsmStatus::apply_to_dir(&state.join("no-ksm"), KsmConfig::default()).is_err());
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn watchdog_stops_blocked_runner_and_collects_partial_output() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo started; sleep 30"]);
        let error = monitored_output(&mut cmd, std::time::Duration::from_millis(100), || {
            Err("device unresponsive".to_owned())
        })
        .unwrap_err();
        assert!(error.contains("device unresponsive"));
        assert!(error.contains("started"));
    }

    #[test]
    fn watchdog_allows_term_cleanup_and_escalates_for_ignored_term() {
        use std::time::{Duration, Instant};

        for (handler, graceful) in [("echo cleaned; exit 0", true), ("", false)] {
            let ready = temp_state_dir("ready");
            let mut cmd = std::process::Command::new("sh");
            // Start the child before signalling readiness so TERM reaches the whole group.
            // The shell can run its trap while blocked in the interruptible wait builtin.
            cmd.args([
                "-c",
                r#"trap "$1" TERM; sleep 5 & echo $$ > "$2"; wait; echo survived"#,
                "runner",
                handler,
            ])
            .arg(&ready);
            let start = Instant::now();
            let err = monitored_output(&mut cmd, Duration::from_millis(10), || {
                if ready.is_file() || start.elapsed() >= Duration::from_secs(5) {
                    Err("deadline".to_owned())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
            assert!(err.contains("deadline"));
            assert_eq!(err.contains("cleaned"), graceful);
            assert!(!err.contains("survived"));
            if !graceful {
                assert!(start.elapsed() >= TERMINATION_GRACE);
            }
            let pid = fs::read_to_string(&ready).unwrap();
            assert!(!Path::new("/proc").join(pid.trim()).exists());
            fs::remove_file(ready).unwrap();
        }
    }

    #[test]
    fn watchdog_skips_kill_when_last_descendant_exits_during_grace() {
        use rustix::process::Signal;

        let (leader, done) = std::sync::mpsc::channel();
        drop(leader);
        let mut signals = Vec::new();
        let start = std::time::Instant::now();
        let mut probes = Vec::new();
        terminate_group_with(
            &done,
            |signal| {
                signals.push(signal);
                Ok(())
            },
            || {
                probes.push(start.elapsed());
                Ok(probes.len() == 1)
            },
        )
        .unwrap();
        assert_eq!(probes.len(), 2);
        assert!(probes[1] >= TERMINATION_GRACE);
        assert_eq!(signals, [Signal::TERM]);
    }

    #[test]
    fn watchdog_kills_silent_descendant_after_leader_exits() {
        use std::time::{Duration, Instant};

        let ready = temp_state_dir("silent");
        let mut cmd = std::process::Command::new("sh");
        cmd.args([
            "-c",
            r#"sh -c 'trap "" TERM; echo $$ > "$1"; exec sleep 10' child "$1" >/dev/null 2>&1 & wait"#,
            "runner",
        ])
        .arg(&ready);
        let start = Instant::now();
        let err = monitored_output(&mut cmd, Duration::from_millis(10), || {
            if ready.is_file() || start.elapsed() >= Duration::from_secs(5) {
                Err("deadline".to_owned())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(err.contains("deadline"));
        let pid = fs::read_to_string(&ready).unwrap();
        fs::remove_file(ready).unwrap();
        let proc_stat = Path::new("/proc").join(pid.trim()).join("stat");
        // The orphan may remain a zombie until the system reaper runs.
        let stopped = Instant::now();
        while let Ok(line) = fs::read_to_string(&proc_stat) {
            if line.contains(") Z ") {
                break;
            }
            assert!(stopped.elapsed() < Duration::from_secs(2), "{line}");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(start.elapsed() >= TERMINATION_GRACE);
    }

    #[test]
    fn four_devices_share_budget_without_repricing_existing_leases() {
        const GIB: u64 = 1 << 30;
        let state = temp_state_dir("density");
        let policy = HostAdmissionPolicy {
            max_host_memory_bytes: 10 * GIB,
            max_gpu_sessions: 3,
            ..HostAdmissionPolicy::default()
        };
        let sup = FleetSupervisor::new(&state, policy).with_meminfo_override(plentiful_mem());
        let mut guards = Vec::new();
        for i in 0..4 {
            let mut req = LeaseRequest::new(&format!("D{i}"), "ci", LeaseOwnerKind::Simctl);
            req.requires_gpu = i != 0;
            req.requested_memory_bytes = if i == 3 { 4 * GIB } else { 2 * GIB };
            guards.push(sup.acquire_lease(&req).unwrap());
        }
        let mut extra = LeaseRequest::new("D4", "ci", LeaseOwnerKind::Simctl);
        extra.requires_gpu = false;
        extra.requested_memory_bytes = GIB;
        assert!(
            sup.acquire_lease(&extra)
                .unwrap_err()
                .contains("fleet memory cap")
        );
        drop(guards);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn default_admission_policy_admits_adaptive_8_gib_containers_on_large_hosts() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let state = temp_state_dir("adaptive8g");
        let sup = FleetSupervisor::new(&state, HostAdmissionPolicy::default())
            .with_meminfo_override(MemInfoSnapshot {
                total_bytes: 16 * GIB,
                available_bytes: 13 * GIB,
                swap_total_bytes: 0,
                swap_free_bytes: 0,
            });
        let mut req = LeaseRequest::new("D1", "h1", LeaseOwnerKind::Simctl);
        req.requested_memory_bytes = 8 * GIB;
        req.requires_gpu = false;
        let guard = sup.acquire_lease(&req).unwrap();
        let mut second = LeaseRequest::new("D2", "h2", LeaseOwnerKind::Simctl);
        second.requested_memory_bytes = 8 * GIB;
        second.requires_gpu = false;
        assert!(sup.acquire_lease(&second).is_ok());
        drop(guard);
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn preserves_symlinks_and_permissions_and_rejects_missing_snapshot() {
        use std::os::unix::fs::PermissionsExt as _;
        let state = temp_state_dir("snap");
        let tpl = state.join("tpl");
        let dev = state.join("dev");
        assert!(fs::create_dir_all(&tpl).is_ok());
        let script = tpl.join("run.sh");
        assert!(fs::write(&script, "#!/bin/sh\n").is_ok());
        assert!(fs::set_permissions(&script, fs::Permissions::from_mode(0o750)).is_ok());
        assert!(symlink("run.sh", tpl.join("link.sh")).is_ok());

        let out =
            FleetSupervisor::apply_device_reset("D1", ResetPolicy::Snapshot, &dev, Some(&tpl))
                .unwrap();
        assert!(out.template_restored);
        assert_eq!(
            fs::read_link(dev.join("link.sh")).unwrap(),
            PathBuf::from("run.sh")
        );
        assert_eq!(
            fs::metadata(dev.join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        assert!(
            FleetSupervisor::apply_device_reset("D1", ResetPolicy::Snapshot, &dev, None).is_err()
        );
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn detached_session_lease_survives_guard_handoff_until_shutdown_or_pid_exit() {
        let state = temp_state_dir("handoff");
        let sup = FleetSupervisor::new(&state, HostAdmissionPolicy::default())
            .with_meminfo_override(plentiful_mem());
        let guard = sup
            .acquire_lease(&LeaseRequest::new(
                "SIM-HANDOFF",
                "simctl-handoff",
                LeaseOwnerKind::Simctl,
            ))
            .unwrap();
        let pid = std::process::id();
        let ticks = read_proc_start_ticks(pid).unwrap();
        let lease = sup
            .handoff_lease_to_process(guard, pid, ticks, Some("01230123012301230123012301230123"))
            .unwrap();
        assert!(lease.external_process_lease);
        let mut expired = lease.clone();
        expired.expires_unix_ms = 0;
        write_json_atomic(&sup.lease_json_path(&lease.udid), &expired).unwrap();
        assert!(!is_lease_stale(&expired, u64::MAX, true));
        expired.holder_start_ticks += 1;
        assert!(is_lease_stale(&expired, u64::MAX, true));
        expired.holder_start_ticks = ticks;
        expired.external_process_lease = false;
        assert!(is_lease_stale(&expired, u64::MAX, false));
        assert_eq!(
            lease.vulkan_device_uuid.as_deref(),
            Some("01230123012301230123012301230123")
        );
        assert_eq!(sup.list_leases().unwrap().len(), 1);
        assert!(
            sup.acquire_lease(&LeaseRequest::new(
                "SIM-HANDOFF",
                "other",
                LeaseOwnerKind::Simctl
            ))
            .is_err()
        );
        assert!(
            sup.release_session_lease("SIM-HANDOFF", LeaseOwnerKind::Simctl)
                .unwrap()
        );
        assert_eq!(sup.list_leases().unwrap().len(), 0);
        assert!(
            !sup.release_session_lease("SIM-HANDOFF", LeaseOwnerKind::Simctl)
                .unwrap()
        );
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn restore_directory_atomic_preserves_files_symlinks_and_falls_back_cleanly() {
        fn fail_with_partial(_src: &Path, partial_dst: &Path) -> bool {
            drop(fs::write(partial_dst.join("partial-garbage"), b"bad"));
            false
        }
        let state = temp_state_dir("restore-reflink");
        let src = state.join("src");
        let dst = state.join("dst");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join(".hidden"), b"secret").unwrap();
        fs::write(src.join("nested/file.txt"), b"hello").unwrap();
        symlink("nested/file.txt", src.join("link")).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("stale"), b"old").unwrap();

        restore_dir_from_template(&src, &dst).unwrap();
        assert!(!dst.join("stale").exists());
        assert_eq!(fs::read(dst.join(".hidden")).unwrap(), b"secret");
        assert_eq!(fs::read(dst.join("nested/file.txt")).unwrap(), b"hello");
        assert_eq!(
            fs::read_link(dst.join("link")).unwrap(),
            PathBuf::from("nested/file.txt")
        );

        let dst_fb = state.join("dst-fallback");
        restore_directory_atomic_with(&src, &dst_fb, fail_with_partial).unwrap();
        assert!(!dst_fb.join("partial-garbage").exists());
        assert_eq!(fs::read(dst_fb.join("nested/file.txt")).unwrap(), b"hello");
        assert!(fs::remove_dir_all(&state).is_ok());
    }
}
