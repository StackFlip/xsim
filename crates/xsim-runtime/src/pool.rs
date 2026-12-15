//! Leased warm standby pools layered on Stage C `cgroup.freeze` and Stage E golden templates.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::supervisor::{
    FleetSupervisor, LeaseGuard, LeaseOwnerKind, LeaseRequest, ResetOutcome, ResetPolicy,
    now_unix_ms, read_json_file, validate_safe_token, write_json_atomic,
};

/// Lifecycle state of a warm standby pool slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StandbySlotState {
    Warming,
    Ready,
    Leased,
    Draining,
    Faulted,
}

/// Persisted metadata under `<state_dir>/fleet/pool/<pool_key>/<slot_id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbySlot {
    pub slot_id: String,
    pub udid: String,
    pub pool_key: String,
    pub runtime_identifier: String,
    pub device_type_identifier: String,
    #[serde(default)]
    pub template_key: Option<String>,
    pub state: StandbySlotState,
    pub frozen: bool,
    pub rss_bytes: u64,
    pub last_used_unix_ms: u64,
    pub reset_count: u64,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub lease_id: Option<String>,
    #[serde(default)]
    pub cgroup_dir: Option<PathBuf>,
    #[serde(default)]
    pub device_data_dir: Option<PathBuf>,
    #[serde(default)]
    pub template_data_dir: Option<PathBuf>,
}

/// Target sizing and TTL bounds for one standby pool key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolTargetConfig {
    pub min_ready: usize,
    pub max_total: usize,
    pub idle_ttl_ms: u64,
    pub max_consecutive_failures: u32,
}

impl Default for PoolTargetConfig {
    fn default() -> Self {
        Self {
            min_ready: 2,
            max_total: 4,
            idle_ttl_ms: 15 * 60 * 1000,
            max_consecutive_failures: 2,
        }
    }
}

/// Request payload for checking out a frozen standby slot into an active lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutRequest {
    pub runtime_identifier: String,
    pub device_type_identifier: String,
    pub holder_id: String,
    pub owner_kind: LeaseOwnerKind,
    pub reset_policy: ResetPolicy,
    pub ttl_ms: u64,
    pub requested_memory_bytes: u64,
    pub requires_gpu: bool,
}

impl CheckoutRequest {
    /// Build a checkout request for a `(runtime_identifier, device_type_identifier)` pair.
    #[must_use]
    pub fn new(
        runtime_identifier: &str,
        device_type_identifier: &str,
        holder_id: &str,
        owner_kind: LeaseOwnerKind,
    ) -> Self {
        let base = LeaseRequest::new("pending", holder_id, owner_kind);
        Self {
            runtime_identifier: runtime_identifier.to_owned(),
            device_type_identifier: device_type_identifier.to_owned(),
            holder_id: base.holder_id,
            owner_kind: base.owner_kind,
            reset_policy: ResetPolicy::Snapshot,
            ttl_ms: base.ttl_ms,
            requested_memory_bytes: base.requested_memory_bytes,
            requires_gpu: base.requires_gpu,
        }
    }
}

/// Checked-out standby slot bound to an active [`LeaseGuard`].
#[derive(Debug)]
pub struct PoolCheckout {
    pub slot: StandbySlot,
    pub guard: LeaseGuard,
}

/// Outcome of returning a leased standby slot back into the pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReturnSlotOutcome {
    pub slot: StandbySlot,
    pub reset: ResetOutcome,
}

/// Reconcile summary identifying prewarm demand and slots to drain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolReconcilePlan {
    pub pool_key: String,
    pub ready_count: usize,
    pub leased_count: usize,
    pub warming_count: usize,
    pub to_prewarm: usize,
    pub drain_slot_ids: Vec<String>,
}

/// Canonical pool directory key matching `xsim_simctl::template::template_key`.
#[must_use]
pub fn canonical_pool_key(runtime_identifier: &str, device_type_identifier: &str) -> String {
    format!(
        "{}__{}",
        sanitize_key_part(runtime_identifier),
        sanitize_key_part(device_type_identifier)
    )
}

fn sanitize_key_part(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "default".to_owned()
    } else {
        out
    }
}

/// Manager coordinating standby slot lifecycle, cgroup freeze/thaw, and leases.
#[derive(Debug, Clone)]
pub struct StandbyPool {
    supervisor: FleetSupervisor,
}

impl StandbyPool {
    /// Wrap `supervisor` to manage warm standby pools under `<state_dir>/fleet/pool/`.
    #[must_use]
    pub const fn new(supervisor: FleetSupervisor) -> Self {
        Self { supervisor }
    }

    /// Register or overwrite a standby slot record under `fleet.lock`.
    ///
    /// # Errors
    /// Returns an error string when tokens are invalid or JSON persistence fails.
    pub fn register_slot(&self, slot: &StandbySlot) -> Result<(), String> {
        validate_safe_token("pool_key", &slot.pool_key)?;
        validate_safe_token("slot_id", &slot.slot_id)?;
        validate_safe_token("udid", &slot.udid)?;
        self.supervisor.with_fleet_lock(|| {
            write_json_atomic(&self.slot_path(&slot.pool_key, &slot.slot_id), slot)
        })
    }

    /// Quarantine a failed device before its test worker drops the exclusive lease.
    /// Preserve extra metadata written by external pool managers.
    ///
    /// # Errors
    /// Returns an error if reading or updating a matching pool slot fails.
    pub fn mark_faulted(&self, udid: &str) -> Result<(), String> {
        validate_safe_token("udid", udid)?;
        self.supervisor.with_fleet_lock(|| {
            let root = self.supervisor.fleet_root().join("pool");
            for dir in fs::read_dir(root).map_err(|e| e.to_string())? {
                let dir = dir.map_err(|e| e.to_string())?;
                if !dir.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                Self::fault_matching_slots(&dir.path(), udid)?;
            }
            Ok(())
        })
    }

    fn fault_matching_slots(dir: &Path, udid: &str) -> Result<(), String> {
        for file in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let path = file.map_err(|e| e.to_string())?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let mut slot = read_json_file::<serde_json::Map<String, serde_json::Value>>(&path)?;
            if slot.get("udid").and_then(serde_json::Value::as_str) != Some(udid) {
                continue;
            }
            let failures = slot
                .get("consecutive_failures")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            slot.insert("state".into(), "faulted".into());
            slot.insert("lease_id".into(), serde_json::Value::Null);
            slot.insert(
                "consecutive_failures".into(),
                failures.saturating_add(1).into(),
            );
            write_json_atomic(&path, &slot)?;
        }
        Ok(())
    }

    /// Transition a slot into `Ready` standby state and freeze its cgroup if present.
    ///
    /// # Errors
    /// Returns an error string when the slot is absent, freezing fails, or JSON write fails.
    pub fn mark_ready(
        &self,
        pool_key: &str,
        slot_id: &str,
        rss_bytes: u64,
    ) -> Result<StandbySlot, String> {
        validate_safe_token("pool_key", pool_key)?;
        validate_safe_token("slot_id", slot_id)?;
        self.supervisor.with_fleet_lock(|| {
            let path = self.slot_path(pool_key, slot_id);
            let mut slot = read_json_file::<StandbySlot>(&path)?;
            if let Some(cg) = &slot.cgroup_dir {
                set_cgroup_freeze(cg, true)?;
                slot.frozen = true;
            }
            slot.state = StandbySlotState::Ready;
            slot.rss_bytes = rss_bytes;
            slot.last_used_unix_ms = now_unix_ms();
            slot.lease_id = None;
            write_json_atomic(&path, &slot)?;
            Ok(slot)
        })
    }

    /// Atomically select a `Ready` warm standby slot, unfreeze it, and bind a `DeviceLease`.
    ///
    /// # Errors
    /// Returns an error string when no ready slot exists, thawing fails, or admission rejects it.
    pub fn checkout(&self, req: &CheckoutRequest) -> Result<PoolCheckout, String> {
        let key = canonical_pool_key(&req.runtime_identifier, &req.device_type_identifier);
        validate_safe_token("holder_id", &req.holder_id)?;
        self.supervisor.with_fleet_lock(|| {
            let mut slots = self.read_pool_slots_locked(&key)?;
            slots.sort_by(|a, b| {
                b.frozen
                    .cmp(&a.frozen)
                    .then_with(|| a.reset_count.cmp(&b.reset_count))
                    .then_with(|| b.last_used_unix_ms.cmp(&a.last_used_unix_ms))
                    .then_with(|| a.slot_id.cmp(&b.slot_id))
            });
            let mut candidate = slots
                .into_iter()
                .find(|s| s.state == StandbySlotState::Ready)
                .ok_or_else(|| format!("no ready standby slot for pool `{key}`"))?;

            let mut lease_req = LeaseRequest::new(&candidate.udid, &req.holder_id, req.owner_kind);
            lease_req.reset_policy = req.reset_policy;
            lease_req.ttl_ms = req.ttl_ms;
            lease_req.requested_memory_bytes = req.requested_memory_bytes;
            lease_req.requires_gpu = req.requires_gpu;
            lease_req.pool_slot = Some(candidate.slot_id.clone());

            let mut guard = self
                .supervisor
                .acquire_lease_unlocked(&lease_req, now_unix_ms())?;
            if let Some(cg) = &candidate.cgroup_dir {
                if let Err(err) = set_cgroup_freeze(cg, false) {
                    drop(self.supervisor.release_lease_locked(&mut guard));
                    return Err(err);
                }
                candidate.frozen = false;
            }
            candidate.state = StandbySlotState::Leased;
            candidate.lease_id = Some(guard.lease().lease_id.clone());
            candidate.last_used_unix_ms = now_unix_ms();
            if let Err(err) =
                write_json_atomic(&self.slot_path(&key, &candidate.slot_id), &candidate)
            {
                if let Some(cg) = &candidate.cgroup_dir {
                    drop(set_cgroup_freeze(cg, true));
                }
                drop(self.supervisor.release_lease_locked(&mut guard));
                return Err(err);
            }
            Ok(PoolCheckout {
                slot: candidate,
                guard,
            })
        })
    }

    /// Return a checked-out standby slot, apply its reset policy, release its lease, and re-freeze.
    ///
    /// # Errors
    /// Returns an error string when lease release, device reset, or re-freeze fails.
    pub fn return_slot(
        &self,
        mut checkout: PoolCheckout,
        reset_override: Option<ResetPolicy>,
        healthy: bool,
    ) -> Result<ReturnSlotOutcome, String> {
        let policy = reset_override.unwrap_or_else(|| checkout.guard.lease().reset_policy);
        let data_dir = checkout.slot.device_data_dir.clone().unwrap_or_else(|| {
            self.supervisor
                .fleet_root()
                .join("scratch")
                .join(&checkout.slot.udid)
        });
        let reset = FleetSupervisor::apply_device_reset(
            &checkout.slot.udid,
            policy,
            &data_dir,
            checkout.slot.template_data_dir.as_deref(),
        );

        let mut slot = checkout.slot;
        let reset = self.supervisor.with_fleet_lock(|| {
            // Always release, even if the reset failed. Publish failures before returning.
            let release = self.supervisor.release_lease_locked(&mut checkout.guard);
            let result = combine_results(reset, release).and_then(|outcome| {
                finalize_returned_slot(&mut slot, policy, healthy)?;
                Ok(outcome)
            });
            if result.is_err() {
                fault_returned_slot(&mut slot);
            }
            let persisted =
                write_json_atomic(&self.slot_path(&slot.pool_key, &slot.slot_id), &slot);
            combine_results(result, persisted)
        })?;
        Ok(ReturnSlotOutcome { slot, reset })
    }

    /// Reconcile warm capacity, mark stale/faulted slots for drain, and compute prewarm demand.
    ///
    /// # Errors
    /// Returns an error string when pool state cannot be read or updated.
    pub fn reconcile_pool(
        &self,
        pool_key: &str,
        target: PoolTargetConfig,
        now_ms: u64,
    ) -> Result<PoolReconcilePlan, String> {
        validate_safe_token("pool_key", pool_key)?;
        self.supervisor.with_fleet_lock(|| {
            let mut slots = self.read_pool_slots_locked(pool_key)?;
            let mut ready_count = slots
                .iter()
                .filter(|s| s.state == StandbySlotState::Ready)
                .count();
            let mut drain_slot_ids = Vec::new();
            for slot in &mut slots {
                if drain_slot_if_needed(slot, &mut ready_count, target, now_ms) {
                    write_json_atomic(&self.slot_path(pool_key, &slot.slot_id), slot)?;
                    drain_slot_ids.push(slot.slot_id.clone());
                }
            }
            let leased_count = slots
                .iter()
                .filter(|s| s.state == StandbySlotState::Leased)
                .count();
            let warming_count = slots
                .iter()
                .filter(|s| s.state == StandbySlotState::Warming)
                .count();
            let active_total = ready_count + leased_count + warming_count;
            let needed = target.min_ready.saturating_sub(ready_count + warming_count);
            let headroom = target.max_total.saturating_sub(active_total);
            Ok(PoolReconcilePlan {
                pool_key: pool_key.to_owned(),
                ready_count,
                leased_count,
                warming_count,
                to_prewarm: needed.min(headroom),
                drain_slot_ids,
            })
        })
    }

    /// List all registered standby slots, optionally restricted to `pool_key`.
    ///
    /// # Errors
    /// Returns an error string when directory traversal fails.
    pub fn list_slots(&self, pool_key: Option<&str>) -> Result<Vec<StandbySlot>, String> {
        if let Some(key) = pool_key {
            validate_safe_token("pool_key", key)?;
            return self
                .supervisor
                .with_fleet_lock(|| self.read_pool_slots_locked(key));
        }
        self.supervisor.with_fleet_lock(|| {
            let pool_root = self.supervisor.fleet_root().join("pool");
            let entries = fs::read_dir(&pool_root)
                .map_err(|e| format!("read {} failed: {e}", pool_root.display()))?;
            let mut all = Vec::new();
            for entry in entries {
                let Ok(ent) = entry else { continue };
                if ent.file_type().is_ok_and(|ft| ft.is_dir())
                    && let Some(key) = ent.file_name().to_str()
                {
                    all.extend(self.read_pool_slots_locked(key)?);
                }
            }
            all.sort_by(|a, b| {
                a.pool_key
                    .cmp(&b.pool_key)
                    .then_with(|| a.slot_id.cmp(&b.slot_id))
            });
            Ok(all)
        })
    }

    fn read_pool_slots_locked(&self, pool_key: &str) -> Result<Vec<StandbySlot>, String> {
        let dir = self.supervisor.fleet_root().join("pool").join(pool_key);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("read pool dir {} failed: {e}", dir.display()))?;
        let mut slots = Vec::new();
        for entry in entries {
            let Ok(ent) = entry else { continue };
            let path = ent.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json")
                && let Ok(slot) = read_json_file::<StandbySlot>(&path)
            {
                slots.push(slot);
            }
        }
        slots.sort_by(|a, b| a.slot_id.cmp(&b.slot_id));
        Ok(slots)
    }

    fn slot_path(&self, pool_key: &str, slot_id: &str) -> PathBuf {
        self.supervisor
            .fleet_root()
            .join("pool")
            .join(pool_key)
            .join(format!("{slot_id}.json"))
    }
}

fn combine_results<T>(result: Result<T, String>, cleanup: Result<(), String>) -> Result<T, String> {
    match (result, cleanup) {
        (Err(first), Err(second)) => Err(format!("{first}, {second}")),
        (Ok(_), Err(err)) => Err(err),
        (result, Ok(())) => result,
    }
}

fn fault_returned_slot(slot: &mut StandbySlot) {
    slot.lease_id = None;
    slot.last_used_unix_ms = now_unix_ms();
    slot.consecutive_failures = slot.consecutive_failures.saturating_add(1);
    slot.state = StandbySlotState::Faulted;
}

fn finalize_returned_slot(
    slot: &mut StandbySlot,
    policy: ResetPolicy,
    healthy: bool,
) -> Result<(), String> {
    if !healthy {
        fault_returned_slot(slot);
        return Ok(());
    }
    if matches!(policy, ResetPolicy::Cold | ResetPolicy::Erase) {
        slot.state = StandbySlotState::Warming;
    } else {
        if let Some(cg) = &slot.cgroup_dir {
            set_cgroup_freeze(cg, true)?;
            slot.frozen = true;
        }
        slot.state = StandbySlotState::Ready;
    }
    slot.lease_id = None;
    slot.reset_count = slot.reset_count.saturating_add(1);
    slot.last_used_unix_ms = now_unix_ms();
    slot.consecutive_failures = 0;
    Ok(())
}

fn drain_slot_if_needed(
    slot: &mut StandbySlot,
    ready_count: &mut usize,
    target: PoolTargetConfig,
    now_ms: u64,
) -> bool {
    let over_fail = slot.consecutive_failures >= target.max_consecutive_failures
        || slot.state == StandbySlotState::Faulted;
    let idle_expired = slot.state == StandbySlotState::Ready
        && *ready_count > target.min_ready
        && now_ms.saturating_sub(slot.last_used_unix_ms) >= target.idle_ttl_ms;
    if !(over_fail || idle_expired) {
        return false;
    }
    if slot.state == StandbySlotState::Ready {
        *ready_count = ready_count.saturating_sub(1);
    }
    slot.state = StandbySlotState::Draining;
    true
}

fn set_cgroup_freeze(cgroup_dir: &Path, freeze: bool) -> Result<(), String> {
    let freeze_file = cgroup_dir.join("cgroup.freeze");
    let val = if freeze { "1" } else { "0" };
    fs::write(&freeze_file, val)
        .map_err(|e| format!("write {}={val} failed: {e}", freeze_file.display()))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::jetsam::MemInfoSnapshot;
    use crate::supervisor::HostAdmissionPolicy;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        PathBuf::from(format!("/tmp/xsim-pool-{tag}-{pid}-{seq}-{nanos}"))
    }

    fn pool_supervisor(state: &Path) -> FleetSupervisor {
        FleetSupervisor::new(state, HostAdmissionPolicy::default()).with_meminfo_override(
            MemInfoSnapshot {
                total_bytes: 32 * 1024 * 1024 * 1024,
                available_bytes: 20 * 1024 * 1024 * 1024,
                swap_total_bytes: 0,
                swap_free_bytes: 0,
            },
        )
    }

    #[test]
    fn checks_out_thaws_and_returns_frozen_slot_with_template_restore() {
        let state = temp_dir("flow");
        let pool = StandbyPool::new(pool_supervisor(&state));
        let cg = state.join("cg-slot1");
        let tpl = state.join("tpl-data");
        let dev = state.join("slot1-data");
        assert!(fs::create_dir_all(&cg).is_ok());
        assert!(fs::write(cg.join("cgroup.freeze"), "0").is_ok());
        assert!(fs::create_dir_all(&tpl).is_ok());
        assert!(fs::write(tpl.join("clean.txt"), "tpl").is_ok());

        let key = canonical_pool_key(
            "com.apple.CoreSimulator.SimRuntime.iOS-26-5",
            "com.apple.CoreSimulator.SimDeviceType.iPhone-17e",
        );
        let slot = StandbySlot {
            slot_id: "slot-1".to_owned(),
            udid: "POOL-UDID-1".to_owned(),
            pool_key: key.clone(),
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
            template_key: Some(key.clone()),
            state: StandbySlotState::Warming,
            frozen: false,
            rss_bytes: 1_200_000_000,
            last_used_unix_ms: 100,
            reset_count: 0,
            consecutive_failures: 0,
            lease_id: None,
            cgroup_dir: Some(cg.clone()),
            device_data_dir: Some(dev.clone()),
            template_data_dir: Some(tpl),
        };
        assert!(pool.register_slot(&slot).is_ok());
        let ready = pool.mark_ready(&key, "slot-1", 1_100_000_000).unwrap();
        assert!(ready.frozen);
        assert_eq!(fs::read_to_string(cg.join("cgroup.freeze")).unwrap(), "1");

        let checkout = pool
            .checkout(&CheckoutRequest::new(
                &slot.runtime_identifier,
                &slot.device_type_identifier,
                "xctest-shard-0",
                LeaseOwnerKind::Xctest,
            ))
            .unwrap();
        assert_eq!(checkout.slot.state, StandbySlotState::Leased);
        assert!(!checkout.slot.frozen);
        assert_eq!(fs::read_to_string(cg.join("cgroup.freeze")).unwrap(), "0");

        let ret = pool
            .return_slot(checkout, Some(ResetPolicy::Snapshot), true)
            .unwrap();
        assert_eq!(ret.slot.state, StandbySlotState::Ready);
        assert!(ret.slot.frozen);
        assert!(ret.reset.template_restored);
        assert_eq!(ret.slot.reset_count, 1);
        assert!(dev.join("clean.txt").is_file());
        assert_eq!(fs::read_to_string(cg.join("cgroup.freeze")).unwrap(), "1");
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn reconciles_pool_prewarm_and_drains_idle_or_faulted_slots() {
        let state = temp_dir("reconcile");
        let pool = StandbyPool::new(pool_supervisor(&state));
        let key = "ios__iphone";
        for (id, st, used, fails) in [
            ("s1", StandbySlotState::Ready, 1_000_000, 0),
            ("s2", StandbySlotState::Ready, 100, 0),
            ("s3", StandbySlotState::Ready, 1_000_000, 2),
        ] {
            let slot = StandbySlot {
                slot_id: id.to_owned(),
                udid: format!("UDID-{id}"),
                pool_key: key.to_owned(),
                runtime_identifier: "ios".to_owned(),
                device_type_identifier: "iphone".to_owned(),
                template_key: None,
                state: st,
                frozen: true,
                rss_bytes: 512,
                last_used_unix_ms: used,
                reset_count: 0,
                consecutive_failures: fails,
                lease_id: None,
                cgroup_dir: None,
                device_data_dir: None,
                template_data_dir: None,
            };
            assert!(pool.register_slot(&slot).is_ok());
        }
        let target = PoolTargetConfig {
            min_ready: 2,
            max_total: 4,
            idle_ttl_ms: 5000,
            max_consecutive_failures: 2,
        };
        let plan = pool.reconcile_pool(key, target, 1_000_500).unwrap();
        assert_eq!(plan.drain_slot_ids, vec!["s2", "s3"]);
        assert_eq!(plan.ready_count, 1);
        assert_eq!(plan.to_prewarm, 1);
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    fn make_test_slot(id: &str, udid: &str, key: &str, cg: Option<PathBuf>) -> StandbySlot {
        StandbySlot {
            slot_id: id.to_owned(),
            udid: udid.to_owned(),
            pool_key: key.to_owned(),
            runtime_identifier: "ios".to_owned(),
            device_type_identifier: "iphone".to_owned(),
            template_key: None,
            state: StandbySlotState::Ready,
            frozen: true,
            rss_bytes: 100,
            last_used_unix_ms: 1,
            reset_count: 0,
            consecutive_failures: 0,
            lease_id: None,
            cgroup_dir: cg,
            device_data_dir: None,
            template_data_dir: None,
        }
    }

    #[test]
    fn checkout_write_failure_refreezes_and_releases_the_lease() {
        let state = temp_dir("checkout-write");
        let pool = StandbyPool::new(pool_supervisor(&state));
        let key = canonical_pool_key("ios", "iphone");
        let cg = state.join("cg");
        fs::create_dir_all(&cg).unwrap();
        let slot = make_test_slot("s", "U", &key, Some(cg.clone()));
        pool.register_slot(&slot).unwrap();
        pool.mark_ready(&key, "s", 100).unwrap();
        // Keep a readable Ready record but force the final rename to fail.
        let path = pool.slot_path(&key, "s");
        fs::rename(&path, path.with_file_name("ready.json")).unwrap();
        fs::create_dir(&path).unwrap();
        let req = CheckoutRequest::new("ios", "iphone", "worker", LeaseOwnerKind::Xctest);
        assert!(pool.checkout(&req).unwrap_err().contains("rename"));
        assert_eq!(fs::read_to_string(cg.join("cgroup.freeze")).unwrap(), "1");
        assert_eq!(pool.supervisor.list_leases().unwrap().len(), 0);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn checkout_freeze_failure_releases_lease_without_deadlock() {
        let state = temp_dir("neg-freeze");
        let pool = StandbyPool::new(pool_supervisor(&state));
        assert!(
            pool.checkout(&CheckoutRequest::new(
                "ios",
                "iphone",
                "h1",
                LeaseOwnerKind::Xctest
            ))
            .is_err()
        );
        let key = canonical_pool_key("ios", "iphone");
        let slot = make_test_slot("s-bad-cg", "U-BAD-CG", &key, Some(state.join("missing-cg")));
        assert!(pool.register_slot(&slot).is_ok());
        assert!(
            pool.checkout(&CheckoutRequest::new(
                "ios",
                "iphone",
                "h1",
                LeaseOwnerKind::Xctest
            ))
            .is_err()
        );
        assert_eq!(pool.supervisor.list_leases().unwrap().len(), 0);
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn return_slot_transitions_faulted_and_cold_warming_states() {
        let state = temp_dir("neg-ret");
        let pool = StandbyPool::new(pool_supervisor(&state));
        let key = canonical_pool_key("ios", "iphone");
        assert!(
            pool.register_slot(&make_test_slot("s-ok", "U-OK", &key, None))
                .is_ok()
        );
        let mut req1 = CheckoutRequest::new("ios", "iphone", "h1", LeaseOwnerKind::Xctest);
        req1.reset_policy = ResetPolicy::Warm;
        let co1 = pool.checkout(&req1).unwrap();
        // Model the open file description inherited between fork and exec.
        let inherited = co1.guard.duplicate_lock().unwrap();
        let ret_fail = pool.return_slot(co1, None, false).unwrap();
        assert_eq!(ret_fail.slot.state, StandbySlotState::Faulted);
        assert_eq!(ret_fail.slot.consecutive_failures, 1);

        let _ = pool.mark_ready(&key, "s-ok", 100).unwrap();
        let co2 = pool
            .checkout(&CheckoutRequest::new(
                "ios",
                "iphone",
                "h1",
                LeaseOwnerKind::Xctest,
            ))
            .unwrap();
        drop(inherited);
        let ret_cold = pool
            .return_slot(co2, Some(ResetPolicy::Cold), true)
            .unwrap();
        assert_eq!(ret_cold.slot.state, StandbySlotState::Warming);
        assert!(fs::remove_dir_all(&state).is_ok());
    }

    #[test]
    fn return_errors_persist_faulted_slots_and_clear_checkout() {
        for failure in ["reset", "release", "freeze", "both"] {
            let state = temp_dir(failure);
            let pool = StandbyPool::new(pool_supervisor(&state));
            let key = canonical_pool_key("ios", "iphone");
            let cg = state.join("cg");
            fs::create_dir_all(&cg).unwrap();
            fs::write(cg.join("cgroup.freeze"), "1").unwrap();
            pool.register_slot(&make_test_slot("s", "U", &key, Some(cg.clone())))
                .unwrap();
            let req = CheckoutRequest::new("ios", "iphone", "worker", LeaseOwnerKind::Xctest);
            let checkout = pool.checkout(&req).unwrap();
            let lease = pool.supervisor.fleet_root().join("leases/U.json");
            let policy = match failure {
                "release" | "both" => {
                    fs::write(&lease, "{").unwrap();
                    if failure == "both" {
                        ResetPolicy::Snapshot
                    } else {
                        ResetPolicy::Warm
                    }
                }
                "freeze" => {
                    fs::remove_dir_all(&cg).unwrap();
                    ResetPolicy::Warm
                }
                _ => ResetPolicy::Snapshot,
            };
            let err = pool.return_slot(checkout, Some(policy), true).unwrap_err();
            if failure == "both" {
                assert!(err.contains("requires a template"), "{err}");
                assert!(err.contains("parse") && err.contains("U.json"), "{err}");
            }
            let slot: StandbySlot = read_json_file(&pool.slot_path(&key, "s")).unwrap();
            assert_eq!(slot.state, StandbySlotState::Faulted);
            assert_eq!(slot.consecutive_failures, 1);
            assert!(slot.lease_id.is_none());
            assert_eq!(slot.reset_count, 0);
            if !matches!(failure, "release" | "both") {
                assert!(!lease.exists());
            }
            fs::remove_dir_all(state).unwrap();
        }
    }
}
