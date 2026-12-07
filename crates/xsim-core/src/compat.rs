//! 3-Tier compatibility contract and unified refusal ledger (ADR-0004).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Upper bound of retained refusal records per ledger instance.
pub const MAX_LEDGER_RECORDS: usize = 4096;

/// Release compatibility tier governing an API or subsystem (ADR-0004).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompatTier {
    /// Release-blocking for v1.0 (0 unexpected refusals allowed).
    Tier1ReleaseBlocking,
    /// Targeted v1.x heavier frameworks (tracked explicitly).
    Tier2V1x,
    /// Physical device or macOS-host-only API returning truthful unsupported errors.
    Tier3IntentionalUnsupported,
}

/// Surface category emitting a refusal record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefusalKind {
    Syscall,
    MachTrap,
    XpcSelector,
    MetalOp,
    Ioctl,
}

/// One recorded unsupported operation or capability refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalRecord {
    pub process_name: String,
    pub kind: RefusalKind,
    pub symbol: String,
    pub errno_or_kern_ret: i32,
    pub tier: CompatTier,
}

/// Error returned when the refusal ledger cannot accept additional entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerError {
    CapacityExceeded { limit: usize },
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapacityExceeded { limit } => {
                write!(f, "refusal ledger reached capacity of {limit} records")
            }
        }
    }
}

impl std::error::Error for LedgerError {}

/// Bounded ledger capturing all runtime refusals with zero silent failures.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalLedger {
    records: Vec<RefusalRecord>,
}

impl RefusalLedger {
    /// Append one refusal record up to [`MAX_LEDGER_RECORDS`].
    ///
    /// # Errors
    /// Returns [`LedgerError::CapacityExceeded`] when the bounded limit is reached.
    pub fn record(&mut self, entry: RefusalRecord) -> Result<(), LedgerError> {
        if self.records.len() >= MAX_LEDGER_RECORDS {
            return Err(LedgerError::CapacityExceeded {
                limit: MAX_LEDGER_RECORDS,
            });
        }
        self.records.push(entry);
        Ok(())
    }

    /// Borrow recorded refusals in insertion order.
    #[must_use]
    pub fn entries(&self) -> &[RefusalRecord] {
        &self.records
    }

    /// Return true if any release-blocking Tier 1 or unexpected Tier 2 refusal occurred.
    #[must_use]
    pub fn has_blocking_refusals(&self) -> bool {
        self.records.iter().any(|rec| {
            matches!(
                rec.tier,
                CompatTier::Tier1ReleaseBlocking | CompatTier::Tier2V1x
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_tier3_truthful_refusals_without_blocking_release() {
        let mut ledger = RefusalLedger::default();
        ledger
            .record(RefusalRecord {
                process_name: "Camera".to_owned(),
                kind: RefusalKind::MachTrap,
                symbol: "IOConnectCallMethod(CameraSensor)".to_owned(),
                errno_or_kern_ret: 45,
                tier: CompatTier::Tier3IntentionalUnsupported,
            })
            .unwrap();
        assert!(!ledger.has_blocking_refusals());
        assert_eq!(ledger.entries().len(), 1);
    }

    #[test]
    fn flags_tier1_refusals_and_enforces_capacity_cap() {
        let mut ledger = RefusalLedger::default();
        for idx in 0..MAX_LEDGER_RECORDS {
            ledger
                .record(RefusalRecord {
                    process_name: "proc".to_owned(),
                    kind: RefusalKind::Syscall,
                    symbol: format!("sys_{idx}"),
                    errno_or_kern_ret: 78,
                    tier: CompatTier::Tier3IntentionalUnsupported,
                })
                .unwrap();
        }
        assert_eq!(
            ledger.record(RefusalRecord {
                process_name: "overflow".to_owned(),
                kind: RefusalKind::Syscall,
                symbol: "sys_extra".to_owned(),
                errno_or_kern_ret: 78,
                tier: CompatTier::Tier1ReleaseBlocking,
            }),
            Err(LedgerError::CapacityExceeded {
                limit: MAX_LEDGER_RECORDS
            })
        );

        let mut blocked = RefusalLedger::default();
        blocked
            .record(RefusalRecord {
                process_name: "SpringBoard".to_owned(),
                kind: RefusalKind::MetalOp,
                symbol: "op=99".to_owned(),
                errno_or_kern_ret: 45,
                tier: CompatTier::Tier1ReleaseBlocking,
            })
            .unwrap();
        assert!(blocked.has_blocking_refusals());
    }
}
