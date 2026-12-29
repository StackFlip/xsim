//! Exclusive, expiring reservations of simulators.
//!
//! A lease only decides who may control a simulator. Ending one never stops the simulator and
//! never touches its data.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use xsim_simctl::control::{Agent, Controls, Refusal, User};

use super::agent::AgentState;
use super::simulators::Simulator;
use super::upload::Upload;

/// How long a lease lives without a renewal when its client does not say.
const DEFAULT_TTL: Duration = Duration::from_secs(300);
const MIN_TTL: Duration = Duration::from_secs(30);
const MAX_TTL: Duration = Duration::from_secs(600);
/// A lease ID is a capability that the client picks, so it has to be hard to guess.
const LEASE_ID_HEX_DIGITS: usize = 32;
const MAX_FIELD_BYTES: usize = 128;
const MAX_SCREENSHOTS: usize = 4;

/// The client session that a lease belongs to. Every field has to match on later calls.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Owner {
    pub session: String,
    pub tenant_id: String,
    pub run_id: String,
    pub client_id: String,
    pub lease_id: String,
}

impl Owner {
    /// Reject empty, oversized and guessable fields before they are stored or used in a path.
    pub(super) fn is_valid(&self) -> bool {
        let id = &self.lease_id;
        id.len() == LEASE_ID_HEX_DIGITS
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && [
                &self.session,
                &self.tenant_id,
                &self.run_id,
                &self.client_id,
            ]
            .iter()
            .all(|field| !field.is_empty() && field.len() <= MAX_FIELD_BYTES)
    }
}

/// Why a simulator could not be reserved.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LeaseError {
    /// Every simulator that fits the request belongs to somebody else. Names the user of the best one when that
    /// is an agent outside this gateway.
    Busy(Option<User>),
    /// The lease ID is in use by another session, or for another simulator.
    Conflict,
    Failed(String),
}

/// Our entry in the records of who controls what. `xsim mcp` reads them too.
#[derive(Debug)]
struct Control {
    controls: Controls,
    agent: Agent,
}

/// One reserved simulator.
#[derive(Debug)]
pub(super) struct Lease {
    pub(super) menu: Mutex<super::controls::Menu>,
    pub owner: Owner,
    pub simulator: Simulator,
    ttl: Duration,
    control: Option<Control>,
    /// `None` once the lease was released.
    expires: Mutex<Option<Instant>>,
    agent: Mutex<AgentState>,
    /// Screenshots that wait for their download, oldest first. They have a lock of their own,
    /// because a download must not wait for the running command.
    screenshots: Mutex<Vec<(String, Vec<u8>)>>,
    /// The file that waits for its `install`.
    upload: Mutex<Option<Upload>>,
}

impl Lease {
    /// Whether the lease still grants control at `now`.
    pub(super) fn active(&self, now: Instant) -> bool {
        self.expiry().is_some_and(|at| now < at)
    }

    /// Extend an active lease. An ended lease stays ended, and one whose simulator went to another agent ends.
    pub(super) fn renew(&self, now: Instant) -> bool {
        let mut expires = self.expiry();
        let active = expires.is_some_and(|at| now < at) && !self.is_taken_over();
        *expires = active.then(|| now + self.ttl);
        active
    }

    fn is_taken_over(&self) -> bool {
        self.control.as_ref().is_some_and(|ours| {
            let kept =
                ours.controls
                    .claim(&self.simulator.udid, &ours.agent, Some(self.ttl), false);
            matches!(kept, Err(Refusal::InUse(_)))
        })
    }

    fn end(&self) {
        *self.expiry() = None;
        if let Some(ours) = &self.control {
            ours.controls.release(&self.simulator.udid, &ours.agent);
        }
    }

    fn expiry(&self) -> MutexGuard<'_, Option<Instant>> {
        self.expires.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The agent's view of the screen. Holding it also keeps the commands of a lease in order.
    pub(super) fn agent(&self) -> MutexGuard<'_, AgentState> {
        self.agent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn store_screenshot(&self, id: String, png: Vec<u8>) {
        let mut stored = self
            .screenshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if stored.len() >= MAX_SCREENSHOTS {
            stored.remove(0);
        }
        stored.push((id, png));
    }

    /// Keep a received file, in place of an older one that nothing installed.
    pub(super) fn store_upload(&self, upload: Upload) {
        *self.upload.lock().unwrap_or_else(PoisonError::into_inner) = Some(upload);
    }

    /// Hand out a received file once.
    pub(super) fn take_upload(&self, id: &str) -> Option<Upload> {
        self.upload
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_if(|upload| upload.id == id)
    }

    /// Hand out a screenshot once.
    pub(super) fn take_screenshot(&self, id: &str) -> Option<Vec<u8>> {
        let mut stored = self
            .screenshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let position = stored.iter().position(|(name, _)| name == id)?;
        Some(stored.remove(position).1)
    }
}

/// Every active lease of this gateway.
#[derive(Debug, Default)]
pub(super) struct LeasePool {
    leases: Mutex<Vec<Arc<Lease>>>,
    /// Shared with the agents that use `xsim mcp`. `None` leaves them out.
    controls: Option<Controls>,
}

impl LeasePool {
    pub(super) fn new(controls: Option<Controls>) -> Self {
        Self {
            leases: Mutex::default(),
            controls,
        }
    }

    /// Take control of the first of `free` that no agent outside this gateway uses.
    fn take_control(
        &self,
        free: impl Iterator<Item = Simulator>,
        session: &str,
        ttl: Duration,
    ) -> Result<(Simulator, Option<Control>), LeaseError> {
        let mut user = None;
        for simulator in free {
            let Some(controls) = self.controls.clone() else {
                return Ok((simulator, None));
            };
            let agent =
                Agent::new(&format!("device pool, {session}")).map_err(LeaseError::Failed)?;
            match controls.claim(&simulator.udid, &agent, Some(ttl), false) {
                Ok(()) => return Ok((simulator, Some(Control { controls, agent }))),
                Err(Refusal::InUse(other)) => user = user.or(Some(other)),
                Err(Refusal::Failed(err)) => return Err(LeaseError::Failed(err)),
            }
        }
        Err(LeaseError::Busy(user))
    }

    /// Reserve the first free simulator of `candidates`, which are in order of preference.
    ///
    /// Asking again with the same owner returns the lease it already has, and `true`.
    pub(super) fn allocate(
        &self,
        owner: Owner,
        ttl_ms: Option<u64>,
        candidates: Vec<Simulator>,
        now: Instant,
    ) -> Result<(Arc<Lease>, bool), LeaseError> {
        let mut leases = self.active_leases(now);
        if let Some(held) = leases.iter().find(|l| l.owner.lease_id == owner.lease_id) {
            let same = held.owner == owner
                && candidates.iter().any(|c| c.udid == held.simulator.udid)
                && held.renew(now);
            return if same {
                Ok((Arc::clone(held), true))
            } else {
                Err(LeaseError::Conflict)
            };
        }
        let ttl = ttl_ms.map_or(DEFAULT_TTL, |ms| {
            Duration::from_millis(ms).clamp(MIN_TTL, MAX_TTL)
        });
        let free = candidates
            .into_iter()
            .filter(|c| leases.iter().all(|l| l.simulator.udid != c.udid));
        let (simulator, control) = self.take_control(free, &owner.session, ttl)?;
        let lease = Arc::new(Lease {
            menu: Mutex::default(),
            owner,
            simulator,
            ttl,
            control,
            expires: Mutex::new(Some(now + ttl)),
            agent: Mutex::default(),
            screenshots: Mutex::default(),
            upload: Mutex::default(),
        });
        leases.push(Arc::clone(&lease));
        Ok((lease, false))
    }

    /// Find an active lease by its ID alone, for the routes that carry nothing else.
    pub(super) fn by_id(&self, lease_id: &str, now: Instant) -> Option<Arc<Lease>> {
        self.active_leases(now)
            .iter()
            .find(|lease| lease.owner.lease_id == lease_id)
            .cloned()
    }

    pub(super) fn retain_free(&self, devices: &mut Vec<Simulator>) {
        let active = self.all(Instant::now());
        let others = self
            .controls
            .as_ref()
            .and_then(|controls| {
                Agent::new("catalog")
                    .ok()
                    .map(|reader| controls.all(&reader))
            })
            .unwrap_or_default();
        devices.retain(|d| {
            !active.iter().any(|l| l.simulator.udid == d.udid)
                && !others.iter().any(|(udid, _, _)| *udid == d.udid)
        });
    }
    pub(super) fn all(&self, now: Instant) -> Vec<Arc<Lease>> {
        self.active_leases(now).clone()
    }

    /// Find the active lease of exactly this owner.
    pub(super) fn of(&self, owner: &Owner, now: Instant) -> Option<Arc<Lease>> {
        self.by_id(&owner.lease_id, now)
            .filter(|lease| lease.owner == *owner)
    }

    /// End a lease. Its streams notice and close.
    pub(super) fn release(&self, lease: &Lease) {
        lease.end();
        drop(self.active_leases(Instant::now()));
    }

    /// Drop ended leases on every access, so no timer thread is needed.
    fn active_leases(&self, now: Instant) -> MutexGuard<'_, Vec<Arc<Lease>>> {
        let mut leases = self.leases.lock().unwrap_or_else(PoisonError::into_inner);
        leases.retain(|lease| lease.active(now));
        leases
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn owner(digit: char) -> Owner {
        Owner {
            session: format!("t3-{digit}"),
            tenant_id: "proxy".to_owned(),
            run_id: format!("proxy-{digit}"),
            client_id: format!("client-{digit}"),
            lease_id: digit.to_string().repeat(32),
        }
    }

    pub(crate) fn simulator(udid: &str) -> Simulator {
        Simulator {
            udid: udid.to_owned(),
            model: "iPhone 17".to_owned(),
            version: "26.5".to_owned(),
            tablet: false,
            booted: true,
        }
    }

    fn pair() -> Vec<Simulator> {
        vec![simulator("A"), simulator("B")]
    }

    #[test]
    fn controls_disappear_with_the_last_viewer_and_never_cross_leases() {
        use crate::gateway::controls::{Viewer, menu};
        let pool = LeasePool::default();
        let (first, _) = pool
            .allocate(owner('1'), None, pair(), Instant::now())
            .unwrap();
        let (second, _) = pool
            .allocate(owner('2'), None, pair(), Instant::now())
            .unwrap();
        assert!(!menu(&first).visible());
        let a = Viewer::start(&first);
        let b = Viewer::start(&first);
        assert!(!menu(&second).visible());
        menu(&first).tools.change("url");
        menu(&first).tools.value.push_str("private input");
        drop(a);
        assert!(menu(&first).visible());
        drop(b);
        assert!(!menu(&first).visible());
        assert_eq!(menu(&first).tools.value, "");
    }

    #[test]
    fn each_simulator_has_one_owner_at_a_time() {
        let (pool, now) = (LeasePool::default(), Instant::now());
        let (first, _) = pool.allocate(owner('1'), None, pair(), now).unwrap();
        let (second, _) = pool.allocate(owner('2'), None, pair(), now).unwrap();
        assert_eq!(
            (&*first.simulator.udid, &*second.simulator.udid),
            ("A", "B")
        );
        assert_eq!(
            pool.allocate(owner('3'), None, pair(), now).unwrap_err(),
            LeaseError::Busy(None)
        );
        pool.release(&first);
        let (third, reused) = pool.allocate(owner('3'), None, pair(), now).unwrap();
        assert_eq!((&*third.simulator.udid, reused), ("A", false));
        assert!(!first.active(now) && second.active(now));
    }

    #[test]
    fn repeating_an_allocation_keeps_the_lease_and_a_stolen_id_is_refused() {
        let (pool, now) = (LeasePool::default(), Instant::now());
        let (first, _) = pool.allocate(owner('1'), None, pair(), now).unwrap();
        let (again, reused) = pool.allocate(owner('1'), None, pair(), now).unwrap();
        assert!(reused && Arc::ptr_eq(&first, &again));

        let thief = Owner {
            session: "other".to_owned(),
            ..owner('1')
        };
        assert!(pool.of(&thief, now).is_none());
        assert_eq!(
            pool.allocate(thief, None, pair(), now).unwrap_err(),
            LeaseError::Conflict
        );
        let elsewhere = vec![simulator("C")];
        assert_eq!(
            pool.allocate(owner('1'), None, elsewhere, now).unwrap_err(),
            LeaseError::Conflict
        );
    }

    #[test]
    fn a_lease_expires_unless_renewed_and_cannot_be_revived() {
        let (pool, start) = (LeasePool::default(), Instant::now());
        let ttl = Some(60_000);
        let (lease, _) = pool.allocate(owner('1'), ttl, pair(), start).unwrap();
        let later = start + Duration::from_secs(50);
        assert!(lease.renew(later));
        assert!(
            pool.of(&owner('1'), later + Duration::from_secs(59))
                .is_some()
        );
        let end = later + Duration::from_mins(1);
        assert!(!lease.active(end) && !lease.renew(end));
        assert!(pool.by_id(&owner('1').lease_id, end).is_none());
        let (next, reused) = pool.allocate(owner('2'), ttl, pair(), end).unwrap();
        assert_eq!((&*next.simulator.udid, reused), ("A", false));
    }

    #[test]
    fn a_lease_and_an_agent_outside_respect_each_other() {
        let state_dir = std::path::PathBuf::from(format!("/tmp/xsim-lease-{}", std::process::id()));
        let paths = xsim_core::env::XsimPaths {
            apple_store: state_dir.clone(),
            runtimes_dir: state_dir.clone(),
            state_dir: state_dir.clone(),
        };
        let controls = Controls::new(&paths);
        let (pool, now) = (LeasePool::new(Some(controls.clone())), Instant::now());
        let (codex, limit) = (Agent::new("Codex").unwrap(), Some(MAX_TTL));
        controls.claim("A", &codex, limit, false).unwrap();

        // The pool lends the other one, and names the agent when there is no other.
        let (lease, _) = pool.allocate(owner('1'), None, pair(), now).unwrap();
        assert_eq!(lease.simulator.udid, "B");
        let refused = pool.allocate(owner('2'), None, pair(), now).unwrap_err();
        assert!(matches!(&refused, LeaseError::Busy(Some(user)) if user.label == "Codex"));
        let refused = controls.claim("B", &codex, limit, false);
        assert!(matches!(refused, Err(Refusal::InUse(_))));
        assert!(lease.renew(now));

        // An agent that takes over ends the lease, and a released lease is free for the agent.
        controls.claim("B", &codex, limit, true).unwrap();
        assert!(!lease.renew(now) && !lease.active(now));
        controls.release("A", &codex);
        let (lease, _) = pool.allocate(owner('3'), None, pair(), now).unwrap();
        assert_eq!(lease.simulator.udid, "A");
        pool.release(&lease);
        assert_eq!(controls.claim("A", &codex, limit, false), Ok(()));
        std::fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn requested_lifetimes_are_bounded() {
        let (pool, now) = (LeasePool::default(), Instant::now());
        let (short, _) = pool.allocate(owner('1'), Some(1), pair(), now).unwrap();
        let (long, _) = pool
            .allocate(owner('2'), Some(u64::MAX), pair(), now)
            .unwrap();
        assert!(short.active(now + Duration::from_secs(29)));
        assert!(!long.active(now + Duration::from_secs(601)));
    }

    #[test]
    fn weak_or_malformed_owners_are_invalid() {
        assert!(owner('a').is_valid());
        for lease_id in ["", "abc", &"g".repeat(32), &"A".repeat(32), &"a".repeat(33)] {
            let bad = Owner {
                lease_id: lease_id.to_owned(),
                ..owner('a')
            };
            assert!(!bad.is_valid(), "{lease_id}");
        }
        for session in [String::new(), "x".repeat(129)] {
            assert!(
                !Owner {
                    session,
                    ..owner('a')
                }
                .is_valid()
            );
        }
    }
}
