//! Userspace `jetsam` memory-pressure monitor, cgroup v2 telemetry, and deterministic reclamation.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Classified host/fleet memory-pressure severity driving `jetsam` actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryPressureTier {
    /// Ample free/reclaimable memory; no reclamation required.
    Normal,
    /// Soft threshold breached; trigger proactive cgroup `memory.reclaim` on standby pools.
    Warn,
    /// High pressure; freeze non-essential containers and aggressively reclaim pagecache.
    Critical,
    /// Severe pressure; evict unleased standby and lowest-priority non-pinned booted devices.
    Emergency,
}

/// Victim priority band determining eviction order (`IdleStandbyPool` evicted first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JetsamPriorityBand {
    IdleStandbyPool = 0,
    UnleasedStandby = 1,
    BootedNonPinned = 2,
    PinnedOrActiveTest = 3,
}

/// Parsed snapshot of host `/proc/meminfo` counters in bytes.
#[expect(
    clippy::struct_field_names,
    reason = "explicit `_bytes` unit suffix prevents KiB/MiB unit confusion"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemInfoSnapshot {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
}

impl MemInfoSnapshot {
    /// Parse Linux `/proc/meminfo` contents into bytes.
    ///
    /// # Errors
    /// Returns an error when `MemTotal` or `MemAvailable` is missing or malformed.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut total = None;
        let mut available = None;
        let mut swap_total = 0u64;
        let mut swap_free = 0u64;
        for line in text.lines() {
            let Some((key, rest)) = line.split_once(':') else {
                continue;
            };
            match key.trim() {
                "MemTotal" => total = Some(parse_meminfo_kb(rest)?.saturating_mul(1024)),
                "MemAvailable" => available = Some(parse_meminfo_kb(rest)?.saturating_mul(1024)),
                "SwapTotal" => swap_total = parse_meminfo_kb(rest)?.saturating_mul(1024),
                "SwapFree" => swap_free = parse_meminfo_kb(rest)?.saturating_mul(1024),
                _ => {}
            }
        }
        let total_bytes = total.ok_or_else(|| "missing MemTotal in meminfo".to_owned())?;
        let available_bytes =
            available.ok_or_else(|| "missing MemAvailable in meminfo".to_owned())?;
        Ok(Self {
            total_bytes,
            available_bytes,
            swap_total_bytes: swap_total,
            swap_free_bytes: swap_free,
        })
    }

    /// Percentage of total RAM still available (`0..=100`).
    #[must_use]
    pub fn available_percent(self) -> u8 {
        if self.total_bytes == 0 {
            return 0;
        }
        let pct = self.available_bytes.saturating_mul(100) / self.total_bytes;
        u8::try_from(pct.min(100)).unwrap_or(100)
    }
}

/// Parsed Linux PSI `/proc/pressure/memory` or cgroup `memory.pressure` percentages scaled ×100.
#[expect(
    clippy::struct_field_names,
    reason = "explicit `_bps` unit suffix clarifies basis-point scaling"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MemoryPsiSnapshot {
    pub some_avg10_bps: u32,
    pub some_avg60_bps: u32,
    pub full_avg10_bps: u32,
    pub full_avg60_bps: u32,
}

impl MemoryPsiSnapshot {
    /// Parse `some` and `full` lines from Linux memory PSI output.
    ///
    /// # Errors
    /// Returns an error string when numeric fields cannot be parsed.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut out = Self::default();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let Some(kind) = parts.next() else {
                continue;
            };
            let (avg10, avg60) = parse_psi_fields(parts)?;
            match kind {
                "some" => {
                    out.some_avg10_bps = avg10;
                    out.some_avg60_bps = avg60;
                }
                "full" => {
                    out.full_avg10_bps = avg10;
                    out.full_avg60_bps = avg60;
                }
                _ => {}
            }
        }
        Ok(out)
    }
}

/// Telemetry sampled from a container's cgroup v2 directory.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CgroupMemoryStats {
    pub current_bytes: u64,
    pub high_bytes: Option<u64>,
    pub max_bytes: Option<u64>,
    pub anon_bytes: u64,
    pub file_bytes: u64,
    pub shmem_bytes: u64,
    pub psi: MemoryPsiSnapshot,
}

impl CgroupMemoryStats {
    /// Read cgroup v2 memory telemetry files under `cgroup_dir`.
    ///
    /// # Errors
    /// Returns an error string when `memory.current` cannot be read or parsed.
    pub fn read_from_dir(cgroup_dir: &Path) -> Result<Self, String> {
        let current_raw = fs::read_to_string(cgroup_dir.join("memory.current")).map_err(|e| {
            format!(
                "read memory.current in {} failed: {e}",
                cgroup_dir.display()
            )
        })?;
        let current_bytes = current_raw
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("invalid memory.current `{current_raw}`: {e}"))?;
        let high_bytes = read_optional_limit(&cgroup_dir.join("memory.high"));
        let max_bytes = read_optional_limit(&cgroup_dir.join("memory.max"));
        let (anon_bytes, file_bytes, shmem_bytes) =
            read_memory_stat(&cgroup_dir.join("memory.stat"));
        let psi = fs::read_to_string(cgroup_dir.join("memory.pressure"))
            .ok()
            .and_then(|s| MemoryPsiSnapshot::parse(&s).ok())
            .unwrap_or_default();
        Ok(Self {
            current_bytes,
            high_bytes,
            max_bytes,
            anon_bytes,
            file_bytes,
            shmem_bytes,
            psi,
        })
    }
}

/// Configurable thresholds controlling `jetsam` pressure tiers and victim selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JetsamPolicy {
    pub warn_avail_percent: u8,
    pub critical_avail_percent: u8,
    pub emergency_avail_percent: u8,
    pub min_headroom_bytes: u64,
    pub psi_warn_some_avg10_bps: u32,
    pub psi_critical_full_avg10_bps: u32,
    pub soft_reclaim_chunk_bytes: u64,
}

impl Default for JetsamPolicy {
    fn default() -> Self {
        Self {
            warn_avail_percent: 20,
            critical_avail_percent: 12,
            emergency_avail_percent: 6,
            min_headroom_bytes: 2 * 1024 * 1024 * 1024,
            psi_warn_some_avg10_bps: 1500,
            psi_critical_full_avg10_bps: 2000,
            soft_reclaim_chunk_bytes: 256 * 1024 * 1024,
        }
    }
}

/// Candidate simulator instance evaluated by userspace `jetsam`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JetsamCandidate {
    pub udid: String,
    pub band: JetsamPriorityBand,
    pub rss_bytes: u64,
    pub last_active_unix_ms: u64,
    pub frozen: bool,
    pub cgroup_dir: Option<PathBuf>,
    pub container_pid: Option<u32>,
    pub container_start_ticks: Option<u64>,
}

/// Ordered action generated by `plan_jetsam_reclamation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JetsamActionKind {
    CgroupMemoryReclaim {
        cgroup_dir: PathBuf,
        reclaim_bytes: u64,
    },
    FreezeStandby {
        cgroup_dir: PathBuf,
    },
    EvictDevice {
        pid: Option<u32>,
        start_ticks: Option<u64>,
    },
}

/// Single planned or executed `jetsam` intervention for one simulator device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JetsamAction {
    pub udid: String,
    pub band: JetsamPriorityBand,
    pub estimated_reclaim_bytes: u64,
    pub action: JetsamActionKind,
}

/// Complete telemetry + deterministic plan produced by one `jetsam` evaluation pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JetsamPlan {
    pub tier: MemoryPressureTier,
    pub deficit_bytes: u64,
    pub estimated_recovered_bytes: u64,
    pub actions: Vec<JetsamAction>,
}

/// Read host `/proc/meminfo` and optional `/proc/pressure/memory`.
///
/// # Errors
/// Returns an error when `/proc/meminfo` cannot be read or parsed.
pub fn sample_host_memory() -> Result<(MemInfoSnapshot, Option<MemoryPsiSnapshot>), String> {
    let meminfo_text = fs::read_to_string("/proc/meminfo")
        .map_err(|e| format!("read /proc/meminfo failed: {e}"))?;
    let mem = MemInfoSnapshot::parse(&meminfo_text)?;
    let psi = fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|s| MemoryPsiSnapshot::parse(&s).ok());
    Ok((mem, psi))
}

/// Classify current memory pressure tier from `mem`, optional PSI, and `policy`.
#[must_use]
pub fn classify_pressure_tier(
    mem: MemInfoSnapshot,
    psi: Option<MemoryPsiSnapshot>,
    policy: JetsamPolicy,
) -> MemoryPressureTier {
    let avail_pct = mem.available_percent();
    let psi_full = psi.map_or(0, |p| p.full_avg10_bps);
    let psi_some = psi.map_or(0, |p| p.some_avg10_bps);

    if avail_pct <= policy.emergency_avail_percent
        || mem.available_bytes < (policy.min_headroom_bytes / 2)
    {
        return MemoryPressureTier::Emergency;
    }
    if avail_pct <= policy.critical_avail_percent
        || psi_full >= policy.psi_critical_full_avg10_bps
        || mem.available_bytes < policy.min_headroom_bytes
    {
        return MemoryPressureTier::Critical;
    }
    if avail_pct <= policy.warn_avail_percent || psi_some >= policy.psi_warn_some_avg10_bps {
        return MemoryPressureTier::Warn;
    }
    MemoryPressureTier::Normal
}

/// Build a deterministic victim reclamation plan ordered by priority band, oldest activity, and RSS.
#[must_use]
pub fn plan_jetsam_reclamation(
    mem: MemInfoSnapshot,
    psi: Option<MemoryPsiSnapshot>,
    policy: JetsamPolicy,
    candidates: &[JetsamCandidate],
) -> JetsamPlan {
    let tier = classify_pressure_tier(mem, psi, policy);
    let deficit_bytes = compute_deficit_bytes(mem, tier, policy);
    if tier == MemoryPressureTier::Normal || deficit_bytes == 0 {
        return JetsamPlan {
            tier,
            deficit_bytes: 0,
            estimated_recovered_bytes: 0,
            actions: Vec::new(),
        };
    }

    let mut ordered: Vec<&JetsamCandidate> = candidates.iter().collect();
    ordered.sort_by(|a, b| {
        a.band
            .cmp(&b.band)
            .then_with(|| a.last_active_unix_ms.cmp(&b.last_active_unix_ms))
            .then_with(|| b.rss_bytes.cmp(&a.rss_bytes))
            .then_with(|| a.udid.cmp(&b.udid))
    });

    let mut actions = Vec::new();
    let mut recovered = 0u64;
    for cand in ordered {
        if recovered >= deficit_bytes {
            break;
        }
        if cand.band == JetsamPriorityBand::PinnedOrActiveTest
            && tier != MemoryPressureTier::Emergency
        {
            continue;
        }
        push_candidate_actions(tier, policy, cand, &mut recovered, &mut actions);
    }

    JetsamPlan {
        tier,
        deficit_bytes,
        estimated_recovered_bytes: recovered,
        actions,
    }
}

/// Execute one planned `jetsam` intervention against cgroups or verified PIDs.
///
/// # Errors
/// Returns an error string when cgroup writes fail or signal delivery fails.
pub fn execute_jetsam_action(action: &JetsamAction) -> Result<(), String> {
    match &action.action {
        JetsamActionKind::CgroupMemoryReclaim {
            cgroup_dir,
            reclaim_bytes,
        } => {
            let path = cgroup_dir.join("memory.reclaim");
            let mut f = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|e| format!("open {} failed: {e}", path.display()))?;
            write!(f, "{reclaim_bytes}")
                .map_err(|e| format!("write memory.reclaim {} failed: {e}", path.display()))
        }
        JetsamActionKind::FreezeStandby { cgroup_dir } => {
            let path = cgroup_dir.join("cgroup.freeze");
            fs::write(&path, "1")
                .map_err(|e| format!("write cgroup.freeze {} failed: {e}", path.display()))
        }
        JetsamActionKind::EvictDevice { pid, start_ticks } => {
            let Some(raw_pid) = *pid else {
                return Err(format!(
                    "cannot signal device {}: container_pid unknown",
                    action.udid
                ));
            };
            signal_verified_pid(raw_pid, *start_ticks)
        }
    }
}

fn signal_verified_pid(raw_pid: u32, expected_ticks: Option<u64>) -> Result<(), String> {
    if let Some(expected) = expected_ticks {
        let actual = read_proc_start_ticks(raw_pid)
            .ok_or_else(|| format!("pid {raw_pid} no longer alive or unreadable"))?;
        if actual != expected {
            return Err(format!(
                "pid {raw_pid} start_ticks mismatch ({actual} != {expected}); refusing reuse kill"
            ));
        }
    }
    let Some(pid) = rustix::process::Pid::from_raw(
        i32::try_from(raw_pid).map_err(|_| format!("pid {raw_pid} out of signed range"))?,
    ) else {
        return Err(format!("invalid pid {raw_pid}"));
    };
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)
        .map_err(|e| format!("kill SIGTERM pid {raw_pid} failed: {e}"))
}

/// Read field 22 (`starttime` clock ticks) from `/proc/<pid>/stat` to guard against PID reuse.
#[must_use]
pub fn read_proc_start_ticks(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_start_ticks(&text)
}

fn parse_proc_stat_start_ticks(stat_line: &str) -> Option<u64> {
    let rparen = stat_line.rfind(')')?;
    let tail = stat_line.get(rparen + 1..)?;
    let mut fields = tail.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    // State was field 3. Skip fields 4 through 21.
    fields
        .nth(18)?
        .parse::<u64>()
        .ok()
        .filter(|&ticks| ticks > 0)
}

fn compute_deficit_bytes(
    mem: MemInfoSnapshot,
    tier: MemoryPressureTier,
    policy: JetsamPolicy,
) -> u64 {
    let target_avail = match tier {
        MemoryPressureTier::Normal => return 0,
        MemoryPressureTier::Warn => policy.soft_reclaim_chunk_bytes,
        MemoryPressureTier::Critical => policy.min_headroom_bytes,
        MemoryPressureTier::Emergency => policy.min_headroom_bytes.saturating_mul(2),
    };
    let headroom_gap = target_avail.saturating_sub(mem.available_bytes);
    if headroom_gap > 0 {
        headroom_gap
    } else {
        policy.soft_reclaim_chunk_bytes
    }
}

fn push_candidate_actions(
    tier: MemoryPressureTier,
    policy: JetsamPolicy,
    cand: &JetsamCandidate,
    recovered: &mut u64,
    actions: &mut Vec<JetsamAction>,
) {
    if !cand.frozen
        && tier >= MemoryPressureTier::Critical
        && cand.band != JetsamPriorityBand::PinnedOrActiveTest
        && let Some(dir) = &cand.cgroup_dir
    {
        actions.push(JetsamAction {
            udid: cand.udid.clone(),
            band: cand.band,
            estimated_reclaim_bytes: 0,
            action: JetsamActionKind::FreezeStandby {
                cgroup_dir: dir.clone(),
            },
        });
    }

    if tier != MemoryPressureTier::Emergency {
        if let Some(dir) = &cand.cgroup_dir {
            let est = policy
                .soft_reclaim_chunk_bytes
                .min(cand.rss_bytes / 2)
                .max(1);
            *recovered = recovered.saturating_add(est);
            actions.push(JetsamAction {
                udid: cand.udid.clone(),
                band: cand.band,
                estimated_reclaim_bytes: est,
                action: JetsamActionKind::CgroupMemoryReclaim {
                    cgroup_dir: dir.clone(),
                    reclaim_bytes: policy.soft_reclaim_chunk_bytes,
                },
            });
        }
        return;
    }

    let est = cand.rss_bytes.max(policy.soft_reclaim_chunk_bytes);
    *recovered = recovered.saturating_add(est);
    actions.push(JetsamAction {
        udid: cand.udid.clone(),
        band: cand.band,
        estimated_reclaim_bytes: est,
        action: JetsamActionKind::EvictDevice {
            pid: cand.container_pid,
            start_ticks: cand.container_start_ticks,
        },
    });
}

fn parse_meminfo_kb(rest: &str) -> Result<u64, String> {
    let num = rest
        .split_whitespace()
        .next()
        .ok_or_else(|| format!("missing meminfo value in `{rest}`"))?;
    num.parse::<u64>()
        .map_err(|e| format!("invalid meminfo number `{num}`: {e}"))
}

fn parse_psi_fields<'a>(parts: impl Iterator<Item = &'a str>) -> Result<(u32, u32), String> {
    let mut avg10 = 0u32;
    let mut avg60 = 0u32;
    for token in parts {
        if let Some(val) = token.strip_prefix("avg10=") {
            avg10 = parse_fixed_bps(val)?;
        } else if let Some(val) = token.strip_prefix("avg60=") {
            avg60 = parse_fixed_bps(val)?;
        }
    }
    Ok((avg10, avg60))
}

fn parse_fixed_bps(raw: &str) -> Result<u32, String> {
    let (whole_s, frac_s) = raw.split_once('.').unwrap_or((raw, "0"));
    let whole = whole_s
        .parse::<u32>()
        .map_err(|e| format!("invalid PSI integer `{raw}`: {e}"))?;
    if frac_s.is_empty() || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid PSI fraction `{raw}`"));
    }
    let mut frac_digits = frac_s.bytes();
    let d0 = u32::from(frac_digits.next().unwrap_or(b'0') - b'0');
    let d1 = u32::from(frac_digits.next().unwrap_or(b'0') - b'0');
    Ok(whole.saturating_mul(100).saturating_add(d0 * 10 + d1))
}

fn read_optional_limit(path: &Path) -> Option<u64> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed == "max" {
        None
    } else {
        trimmed.parse::<u64>().ok()
    }
}

fn read_memory_stat(path: &Path) -> (u64, u64, u64) {
    let Ok(text) = fs::read_to_string(path) else {
        return (0, 0, 0);
    };
    let mut anon = 0u64;
    let mut file = 0u64;
    let mut shmem = 0u64;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(k) = parts.next() else {
            continue;
        };
        let Some(v) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        match k {
            "anon" => anon = v,
            "file" => file = v,
            "shmem" => shmem = v,
            _ => {}
        }
    }
    (anon, file, shmem)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        PathBuf::from(format!("/tmp/xsim-jetsam-{tag}-{nanos}"))
    }

    #[test]
    fn ignores_unrelated_meminfo_fields_but_checks_each_memory_counter() {
        let text = "MemTotal: 100 kB\nRatio: 0.25 %\nUnknown:\nMemAvailable: 80 kB\nSwapFree: 3 kB";
        let mem = MemInfoSnapshot::parse(text).unwrap();
        assert_eq!(mem.available_percent(), 80);
        assert_eq!(mem.swap_total_bytes, 0);
        assert_eq!(mem.swap_free_bytes, 3072);
        for key in ["MemTotal", "MemAvailable", "SwapTotal", "SwapFree"] {
            assert!(MemInfoSnapshot::parse(&format!("{text}\n{key}: bad")).is_err());
        }
        let policy = JetsamPolicy::default();
        assert_eq!(
            compute_deficit_bytes(mem, MemoryPressureTier::Normal, policy),
            0
        );
        let ample = MemInfoSnapshot {
            available_bytes: u64::MAX,
            ..mem
        };
        assert_eq!(
            compute_deficit_bytes(ample, MemoryPressureTier::Warn, policy),
            policy.soft_reclaim_chunk_bytes
        );
    }

    #[test]
    fn parses_meminfo_and_psi_and_orders_victims_by_band() {
        let meminfo = "MemTotal:       16384000 kB\nMemAvailable:    1048576 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n";
        let mem = MemInfoSnapshot::parse(meminfo).unwrap();
        assert_eq!(mem.available_percent(), 6);
        let psi = MemoryPsiSnapshot::parse(
            "some avg10=24.50 avg60=12.00 avg300=4.00 total=100\nfull avg10=18.25 avg60=8.00 avg300=2.00 total=50\n",
        )
        .unwrap();
        assert_eq!(psi.some_avg10_bps, 2450);
        assert_eq!(psi.full_avg10_bps, 1825);

        let policy = JetsamPolicy::default();
        let cands = vec![
            JetsamCandidate {
                udid: "PINNED".to_owned(),
                band: JetsamPriorityBand::PinnedOrActiveTest,
                rss_bytes: 3_000_000_000,
                last_active_unix_ms: 10,
                frozen: false,
                cgroup_dir: None,
                container_pid: Some(999_999),
                container_start_ticks: None,
            },
            JetsamCandidate {
                udid: "IDLE-POOL".to_owned(),
                band: JetsamPriorityBand::IdleStandbyPool,
                rss_bytes: 2_500_000_000,
                last_active_unix_ms: 20,
                frozen: true,
                cgroup_dir: Some(PathBuf::from("/sys/fs/cgroup/idle")),
                container_pid: Some(100),
                container_start_ticks: Some(50),
            },
            JetsamCandidate {
                udid: "BOOTED".to_owned(),
                band: JetsamPriorityBand::BootedNonPinned,
                rss_bytes: 2_000_000_000,
                last_active_unix_ms: 5,
                frozen: false,
                cgroup_dir: Some(PathBuf::from("/sys/fs/cgroup/booted")),
                container_pid: Some(200),
                container_start_ticks: Some(60),
            },
        ];
        let plan = plan_jetsam_reclamation(mem, Some(psi), policy, &cands);
        assert_eq!(plan.tier, MemoryPressureTier::Emergency);
        assert_eq!(plan.actions[0].udid, "IDLE-POOL");
        assert_eq!(plan.actions[1].udid, "BOOTED");
        assert!(!plan.actions.iter().any(|a| a.udid == "PINNED"));
    }

    #[test]
    fn reads_cgroup_stats_and_executes_reclaim_on_synthetic_dir() {
        let dir = temp_dir("cg");
        assert!(fs::create_dir_all(&dir).is_ok());
        assert!(fs::write(dir.join("memory.current"), "1073741824\n").is_ok());
        assert!(fs::write(dir.join("memory.high"), "4294967296\n").is_ok());
        assert!(fs::write(dir.join("memory.max"), "max\n").is_ok());
        assert!(fs::write(dir.join("memory.stat"), "anon 500\nfile 400\nshmem 100\n").is_ok());
        assert!(fs::write(dir.join("memory.reclaim"), "").is_ok());
        assert!(fs::write(dir.join("cgroup.freeze"), "0").is_ok());

        let stats = CgroupMemoryStats::read_from_dir(&dir).unwrap();
        assert_eq!(stats.current_bytes, 1_073_741_824);
        assert_eq!(stats.high_bytes, Some(4_294_967_296));
        assert_eq!(stats.max_bytes, None);
        assert_eq!(stats.anon_bytes, 500);

        let action = JetsamAction {
            udid: "U1".to_owned(),
            band: JetsamPriorityBand::UnleasedStandby,
            estimated_reclaim_bytes: 65536,
            action: JetsamActionKind::CgroupMemoryReclaim {
                cgroup_dir: dir.clone(),
                reclaim_bytes: 65536,
            },
        };
        assert!(execute_jetsam_action(&action).is_ok());
        assert_eq!(
            fs::read_to_string(dir.join("memory.reclaim")).unwrap(),
            "65536"
        );
        assert!(fs::remove_dir_all(&dir).is_ok());
    }

    #[test]
    fn refuses_signal_on_pid_reuse_and_parses_proc_stat_with_parens() {
        let stat = "1234 (weird ) comm) S 1 1234 1234 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 50";
        assert_eq!(parse_proc_stat_start_ticks(stat), Some(987_654));
        for state in ["Z", "X"] {
            let dead = stat.replace(") S ", &format!(") {state} "));
            assert_eq!(parse_proc_stat_start_ticks(&dead), None);
        }
        let self_pid = std::process::id();
        let actual_ticks = read_proc_start_ticks(self_pid).unwrap();
        let mismatch = JetsamAction {
            udid: "REUSE".to_owned(),
            band: JetsamPriorityBand::BootedNonPinned,
            estimated_reclaim_bytes: 1,
            action: JetsamActionKind::EvictDevice {
                pid: Some(self_pid),
                start_ticks: Some(actual_ticks.wrapping_add(1)),
            },
        };
        let err = execute_jetsam_action(&mismatch).unwrap_err();
        assert!(err.contains("mismatch"));
    }

    #[test]
    fn jetsam_negative_space_and_no_evict_before_emergency_without_cgroup() {
        assert!(MemInfoSnapshot::parse("MemAvailable: 10 kB\n").is_err());
        assert!(MemInfoSnapshot::parse("MemTotal: 10 kB\n").is_err());
        assert!(MemInfoSnapshot::parse("MemTotal: nope kB\nMemAvailable: 1 kB\n").is_err());
        assert!(MemoryPsiSnapshot::parse("some avg10=1.ab avg60=0.00\n").is_err());
        assert!(MemoryPsiSnapshot::parse("some avg10=bad avg60=0.00\n").is_err());
        assert!(CgroupMemoryStats::read_from_dir(Path::new("/tmp/no-such-cg-dir-xsim")).is_err());
        let missing_pid = JetsamAction {
            udid: "NO-PID".to_owned(),
            band: JetsamPriorityBand::BootedNonPinned,
            estimated_reclaim_bytes: 1,
            action: JetsamActionKind::EvictDevice {
                pid: None,
                start_ticks: None,
            },
        };
        assert!(execute_jetsam_action(&missing_pid).is_err());

        let crit_mem = MemInfoSnapshot {
            total_bytes: 16 * 1024 * 1024 * 1024,
            available_bytes: 1_500_000_000,
            swap_total_bytes: 0,
            swap_free_bytes: 0,
        };
        let cands = [JetsamCandidate {
            udid: "NOCG".to_owned(),
            band: JetsamPriorityBand::BootedNonPinned,
            rss_bytes: 2_000_000_000,
            last_active_unix_ms: 1,
            frozen: false,
            cgroup_dir: None,
            container_pid: Some(1234),
            container_start_ticks: Some(1),
        }];
        let plan = plan_jetsam_reclamation(crit_mem, None, JetsamPolicy::default(), &cands);
        assert_eq!(plan.tier, MemoryPressureTier::Critical);
        assert_eq!(plan.actions.len(), 0);
    }
}
