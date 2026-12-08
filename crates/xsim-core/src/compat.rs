//! 3-Tier compatibility contract and unified refusal ledger (ADR-0004).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Upper bound of retained refusal records per ledger instance.
pub const MAX_LEDGER_RECORDS: usize = 4096;

/// Truthful Darwin `ENOSYS` errno emitted for unimplemented BSD syscalls.
pub const DARWIN_ENOSYS: i32 = 78;
/// Truthful Darwin `ENOTSUP` errno emitted for unsupported operations.
pub const DARWIN_ENOTSUP: i32 = 45;
/// Truthful XNU `KERN_FAILURE` Mach return code.
pub const KERN_FAILURE: i32 = 5;
/// Truthful `IOKit` `kIOReturnUnsupported` (`0xE00002C7`) signed representation.
pub const IO_RETURN_UNSUPPORTED: i32 = -536_870_201;

/// Release compatibility tier governing an API or subsystem (ADR-0004).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CompatTier {
    /// Release-blocking for v1.0 (0 unexpected refusals allowed).
    Tier1ReleaseBlocking,
    /// Targeted v1.x heavier frameworks (tracked explicitly).
    Tier2V1x,
    /// Physical device or macOS-host-only API returning truthful unsupported errors.
    Tier3IntentionalUnsupported,
}

/// Implementation status assigned to a static catalog rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CompatStatus {
    /// Supported natively in Darling or xsim adapters/daemons.
    Implemented,
    /// Partial or deferred for post-v1.0 v1.x releases.
    PartialV1x,
    /// Intentionally unsupported on Linux Simulator (returns truthful Darwin/XNU error).
    IntentionalUnsupported,
    /// Not yet classified; treated conservatively as Tier 1 release-blocking.
    Unclassified,
}

/// Surface category emitting a refusal record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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

/// Static compile-time rule describing one compatibility catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogRule {
    pub kind: RefusalKind,
    pub code: Option<u32>,
    pub symbol: &'static str,
    pub tier: CompatTier,
    pub status: CompatStatus,
    pub expected_errno: i32,
    pub rationale: &'static str,
}

/// Serializable owned representation of one compatibility catalog entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub kind: RefusalKind,
    pub code: Option<u32>,
    pub symbol: String,
    pub tier: CompatTier,
    pub status: CompatStatus,
    pub expected_errno: i32,
    pub rationale: String,
}

impl From<&CatalogRule> for CatalogEntry {
    fn from(rule: &CatalogRule) -> Self {
        Self {
            kind: rule.kind,
            code: rule.code,
            symbol: rule.symbol.to_owned(),
            tier: rule.tier,
            status: rule.status,
            expected_errno: rule.expected_errno,
            rationale: rule.rationale.to_owned(),
        }
    }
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

const TIER3_BSD_RULES: &[CatalogRule] = &[
    rule_bsd(242, "fsctl", "HFS/APFS volume control (host Linux VFS)"),
    rule_bsd(245, "ffsctl", "HFS/APFS fd volume control (host Linux VFS)"),
    rule_bsd(479, "openbyid_np", "APFS inode-ID open (host Linux VFS)"),
    rule_bsd(518, "fs_snapshot", "APFS snapshot control (Rule 2 Tier 3)"),
    rule_bsd(549, "graftdmg", "macOS runtime DMG grafting"),
    rule_bsd(555, "ungraftdmg", "macOS runtime DMG ungrafting"),
    rule_bsd(
        296,
        "vm_pressure_monitor",
        "XNU jetsam pressure monitor (no Jetsam kernel daemon)",
    ),
    rule_bsd(323, "process_policy", "XNU Darwin process_policy"),
    rule_bsd(373, "ledger", "XNU Mach resource ledger"),
    rule_bsd(433, "pid_suspend", "RunningBoard XNU jetsam pid_suspend"),
    rule_bsd(434, "pid_resume", "RunningBoard XNU jetsam pid_resume"),
    rule_bsd(435, "pid_hibernate", "XNU app nap/hibernation syscall"),
    rule_bsd(436, "pid_shutdown_sockets", "XNU jetsam socket shutdown"),
    rule_bsd(
        440,
        "memorystatus_control",
        "XNU jetsam memorystatus policy (intentional ENOSYS)",
    ),
    rule_bsd(
        446,
        "proc_rlimit_control",
        "XNU jetsam memory/CPU footprint limit control",
    ),
    rule_bsd(453, "memorystatus_get_level", "XNU jetsam pressure query"),
    rule_bsd(
        454,
        "system_override",
        "XNU thermal/timer system override policy",
    ),
    rule_bsd(455, "vfs_purge", "XNU global buffer cache purge"),
    rule_bsd(456, "sfi_ctl", "XNU Selective Forced Idle policy"),
    rule_bsd(457, "sfi_pidctl", "XNU per-PID SFI throttling"),
    rule_bsd(
        534,
        "memorystatus_available_memory",
        "XNU jetsam available budget query",
    ),
    rule_bsd(51, "acct", "BSD process accounting"),
    rule_bsd(56, "revoke", "BSD TTY device revoke"),
    rule_bsd(67, "oslog_coproc_reg", "Apple Silicon coprocessor oslog"),
    rule_bsd(68, "oslog_coproc", "Apple Silicon coprocessor oslog"),
    rule_bsd(85, "swapon", "Privileged kernel swap activation"),
    rule_bsd(122, "settimeofday", "Privileged container clock mutation"),
    rule_bsd(140, "adjtime", "Privileged container NTP skew mutation"),
    rule_bsd(152, "setprivexec", "Legacy Darwin privexec toggle"),
    rule_bsd(155, "nfssvc", "Kernel NFS server daemon"),
    rule_bsd(161, "getfh", "Kernel NFS file handle"),
    rule_bsd(164, "funmount", "Kernel filesystem unmount"),
    rule_bsd(165, "quotactl", "Kernel filesystem quota control"),
    rule_bsd(167, "mount", "Privileged kernel VFS mount"),
    rule_bsd(177, "kdebug_typefilter", "XNU kdebug trace filter"),
    rule_bsd(178, "kdebug_trace_string", "XNU kdebug trace string"),
    rule_bsd(179, "kdebug_trace64", "XNU kdebug 64-bit tracepoint"),
    rule_bsd(180, "kdebug_trace", "XNU kdebug tracepoint"),
    rule_bsd(185, "sys_panic_with_data", "Kernel panic trigger"),
    rule_bsd(
        186,
        "thread_selfcounts",
        "XNU PMU thread cycle/instruction hardware counters",
    ),
    rule_bsd(293, "identitysvc", "macOS DirectoryService identity"),
    rule_bsd(350, "audit", "Darwin BSM kernel audit"),
    rule_bsd(351, "auditon", "Darwin BSM audit control"),
    rule_bsd(353, "getauid", "Darwin BSM audit UID query"),
    rule_bsd(354, "setauid", "Darwin BSM audit UID mutation"),
    rule_bsd(359, "auditctl", "Darwin BSM audit daemon config"),
    rule_bsd(380, "__mac_execve", "TrustedBSD MACF policy exec"),
    rule_bsd(382, "__mac_get_file", "TrustedBSD MACF file label"),
    rule_bsd(383, "__mac_set_file", "TrustedBSD MACF file label"),
    rule_bsd(384, "__mac_get_link", "TrustedBSD MACF symlink label"),
    rule_bsd(385, "__mac_set_link", "TrustedBSD MACF symlink label"),
    rule_bsd(386, "__mac_get_proc", "TrustedBSD MACF proc label"),
    rule_bsd(387, "__mac_set_proc", "TrustedBSD MACF proc label"),
    rule_bsd(388, "__mac_get_fd", "TrustedBSD MACF fd label"),
    rule_bsd(389, "__mac_set_fd", "TrustedBSD MACF fd label"),
    rule_bsd(390, "__mac_get_pid", "TrustedBSD MACF pid label"),
    rule_bsd(424, "__mac_mount", "TrustedBSD MACF mount"),
    rule_bsd(425, "__mac_get_mount", "TrustedBSD MACF mount label"),
    rule_bsd(426, "__mac_getfsstat", "TrustedBSD MACF fsstat"),
    rule_bsd(439, "kas_info", "Kernel ASLR slide info"),
    rule_bsd(451, "telemetry", "XNU hardware telemetry PMI"),
    rule_bsd(477, "proc_trace_log", "XNU trace logging"),
    rule_bsd(
        489,
        "mremap_encrypted",
        "FairPlay encrypted segment paging unavailable on Simulator",
    ),
    rule_bsd(
        491,
        "stack_snapshot_with_config",
        "XNU kernel microstackshot",
    ),
    rule_bsd(494, "persona", "Darwin multi-persona credential container"),
    rule_bsd(
        520,
        "terminate_with_payload",
        "XNU os_reason_t payload termination; runningboardd falls back to POSIX SIGKILL",
    ),
    rule_bsd(526, "fmount", "Privileged fd mount"),
    rule_bsd(527, "ntp_adjtime", "Privileged kernel NTP PLL adjustment"),
    rule_bsd(528, "ntp_gettime", "Privileged kernel NTP status"),
    rule_bsd(
        529,
        "os_fault_with_payload",
        "XNU os_reason_t kernel fault payload reporter",
    ),
    rule_bsd(
        531,
        "__mach_bridge_remote_time",
        "Apple BridgeOS remote time sync",
    ),
    rule_bsd(533, "log_data", "XNU kdebug log_data"),
    rule_bsd(537, "pivot_root", "Container pivot_root"),
    rule_bsd(
        538,
        "task_inspect_for_pid",
        "Cross-process task inspection port",
    ),
    rule_bsd(539, "task_read_for_pid", "Cross-process task read port"),
    rule_bsd(547, "debug_syscall_reject", "XNU syscall reject test trap"),
    rule_bsd(
        548,
        "sys_debug_syscall_reject_config",
        "XNU syscall reject mask config",
    ),
    rule_bsd(552, "sys_record_system_event", "XNU security event logger"),
];

const TIER2_BSD_RULES: &[CatalogRule] = &[
    rule_bsd_tier2(264, "shmdt", "Targeted v1.x SysV shared memory detach"),
    rule_bsd_tier2(314, "aio_return", "Targeted v1.x POSIX async I/O return"),
    rule_bsd_tier2(315, "aio_suspend", "Targeted v1.x POSIX async I/O wait"),
    rule_bsd_tier2(316, "aio_cancel", "Targeted v1.x POSIX async I/O cancel"),
    rule_bsd_tier2(317, "aio_error", "Targeted v1.x POSIX async I/O status"),
    rule_bsd_tier2(318, "aio_read", "Targeted v1.x POSIX async I/O read"),
    rule_bsd_tier2(319, "aio_write", "Targeted v1.x POSIX async I/O write"),
    rule_bsd_tier2(
        450,
        "socket_delegate",
        "Targeted v1.x NECP socket delegation",
    ),
    rule_bsd_tier2(
        460,
        "necp_match_policy",
        "Targeted v1.x NetworkExtension policy match",
    ),
    rule_bsd_tier2(480, "recvmsg_x", "Targeted v1.x batch UDP recvmsg_x"),
    rule_bsd_tier2(481, "sendmsg_x", "Targeted v1.x batch UDP sendmsg_x"),
    rule_bsd_tier2(
        490,
        "netagent_trigger",
        "Targeted v1.x NetworkExtension agent trigger",
    ),
    rule_bsd_tier2(496, "mach_eventlink_signal", "Targeted v1.x eventlink IPC"),
    rule_bsd_tier2(
        497,
        "mach_eventlink_wait_until",
        "Targeted v1.x eventlink wait",
    ),
    rule_bsd_tier2(
        498,
        "mach_eventlink_signal_wait_until",
        "Targeted v1.x eventlink signal+wait",
    ),
    rule_bsd_tier2(
        522,
        "necp_session_open",
        "Targeted v1.x NetworkExtension NECP session open",
    ),
    rule_bsd_tier2(
        523,
        "necp_session_action",
        "Targeted v1.x NetworkExtension NECP session action",
    ),
    rule_bsd_tier2(
        525,
        "net_qos_guideline",
        "Targeted v1.x network QoS guideline",
    ),
    rule_bsd_tier2(
        553,
        "mkfifoat",
        "Targeted v1.x libarchive FIFO *at creation",
    ),
    rule_bsd_tier2(
        554,
        "mknodat",
        "Targeted v1.x libarchive device node *at creation",
    ),
];

const TIER3_MACH_RULES: &[CatalogRule] = &[
    CatalogRule {
        kind: RefusalKind::MachTrap,
        code: Some(70),
        symbol: "host_create_mach_voucher_trap",
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: KERN_FAILURE,
        rationale: "XNU Mach vouchers unused on Linux container runtime",
    },
    CatalogRule {
        kind: RefusalKind::MachTrap,
        code: Some(72),
        symbol: "mach_voucher_extract_attr_recipe_trap",
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: KERN_FAILURE,
        rationale: "XNU Mach voucher attribute extraction unsupported on Linux",
    },
    CatalogRule {
        kind: RefusalKind::MachTrap,
        code: Some(73),
        symbol: "task_dyld_process_info_notify_get_trap",
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: KERN_FAILURE,
        rationale: "Cross-process dyld notifier port unavailable without kernel driver",
    },
];

const IMPLEMENTED_IOSURFACE_METHODS: &[u32] = &[
    0, 2, 3, 4, 5, 9, 10, 11, 12, 13, 14, 15, 16, 17, 20, 21, 22, 23,
];

const ADDITIONAL_CATALOG_RULES: &[CatalogRule] = &[
    CatalogRule {
        kind: RefusalKind::XpcSelector,
        code: None,
        symbol: "AVCaptureDevice/CameraSensor",
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: DARWIN_ENOTSUP,
        rationale: "Physical camera capture hardware absent in Simulator (ADR-0004 Tier 3)",
    },
    CatalogRule {
        kind: RefusalKind::XpcSelector,
        code: None,
        symbol: "BiometricKit/FaceIDSecureEnclave",
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: DARWIN_ENOTSUP,
        rationale: "Hardware Secure Enclave / FaceID sensor absent (ADR-0004 Tier 3)",
    },
    CatalogRule {
        kind: RefusalKind::XpcSelector,
        code: None,
        symbol: "CoreBluetooth/RadioController",
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: DARWIN_ENOTSUP,
        rationale: "Physical Bluetooth LE radio hardware absent (ADR-0004 Tier 3)",
    },
    CatalogRule {
        kind: RefusalKind::XpcSelector,
        code: None,
        symbol: "ARKit/VIOHardwareSensors",
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: DARWIN_ENOTSUP,
        rationale: "Hardware LiDAR / IMU / optical flow sensors absent (ADR-0004 Tier 3)",
    },
    CatalogRule {
        kind: RefusalKind::XpcSelector,
        code: None,
        symbol: "simctl:openurl|terminate|recordVideo",
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: 2,
        rationale: "Unwired optional simctl verbs exit 2 honestly (ADR-0001)",
    },
];

const fn rule_bsd(nr: u32, symbol: &'static str, rationale: &'static str) -> CatalogRule {
    CatalogRule {
        kind: RefusalKind::Syscall,
        code: Some(nr),
        symbol,
        tier: CompatTier::Tier3IntentionalUnsupported,
        status: CompatStatus::IntentionalUnsupported,
        expected_errno: DARWIN_ENOSYS,
        rationale,
    }
}

const fn rule_bsd_tier2(nr: u32, symbol: &'static str, rationale: &'static str) -> CatalogRule {
    CatalogRule {
        kind: RefusalKind::Syscall,
        code: Some(nr),
        symbol,
        tier: CompatTier::Tier2V1x,
        status: CompatStatus::PartialV1x,
        expected_errno: DARWIN_ENOSYS,
        rationale,
    }
}

/// Classify a BSD syscall number observed in an `Unimplemented syscall (<nr>)` refusal.
///
/// Unknown syscall numbers fail closed as [`CompatTier::Tier1ReleaseBlocking`] so
/// unexpected refusals never pass silently.
#[must_use]
pub fn classify_bsd_syscall(nr: u32) -> (String, CompatTier, i32) {
    if let Some(rule) = TIER3_BSD_RULES.iter().find(|r| r.code == Some(nr)) {
        return (
            format!("bsd[{nr}]:{}", rule.symbol),
            rule.tier,
            rule.expected_errno,
        );
    }
    if let Some(rule) = TIER2_BSD_RULES.iter().find(|r| r.code == Some(nr)) {
        return (
            format!("bsd[{nr}]:{}", rule.symbol),
            rule.tier,
            rule.expected_errno,
        );
    }
    (
        format!("bsd[{nr}]:unknown"),
        CompatTier::Tier1ReleaseBlocking,
        DARWIN_ENOSYS,
    )
}

/// Classify a Mach trap number observed in an `Unimplemented mach trap (<nr>)` refusal.
#[must_use]
pub fn classify_mach_trap(nr: u32) -> (String, CompatTier, i32) {
    if let Some(rule) = TIER3_MACH_RULES.iter().find(|r| r.code == Some(nr)) {
        return (
            format!("mach[{nr}]:{}", rule.symbol),
            rule.tier,
            rule.expected_errno,
        );
    }
    (
        format!("mach[{nr}]:unknown"),
        CompatTier::Tier1ReleaseBlocking,
        KERN_FAILURE,
    )
}

/// Classify an `IOSurface.Remote` XPC method refusal (`result=0xe00002c7`).
///
/// Any refusal on a method listed as Tier 1 implemented fails release gating;
/// unimplemented optional hardware/compressed surface selectors map to Tier 3.
#[must_use]
pub fn classify_iosurface_method(method: u32) -> (String, CompatTier, i32) {
    let tier = if IMPLEMENTED_IOSURFACE_METHODS.contains(&method) {
        CompatTier::Tier1ReleaseBlocking
    } else {
        CompatTier::Tier3IntentionalUnsupported
    };
    (
        format!("IOSurface.Remote method={method}"),
        tier,
        IO_RETURN_UNSUPPORTED,
    )
}

/// Classify an unsupported or failing Metal command/RPC detail string.
#[must_use]
pub fn classify_metal_op(detail: &str) -> CompatTier {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("raytracing")
        || lower.contains("acceleration_structure")
        || lower.contains("mesh_shader")
        || lower.contains("counter_sample")
        || lower.contains("indirect_command_buffer")
    {
        return CompatTier::Tier2V1x;
    }
    CompatTier::Tier1ReleaseBlocking
}

/// Return true if a static BSD syscall number is classified as Tier 2 or Tier 3.
#[must_use]
pub fn is_classified_bsd_tier2_or_tier3(nr: u32) -> bool {
    TIER3_BSD_RULES.iter().any(|r| r.code == Some(nr))
        || TIER2_BSD_RULES.iter().any(|r| r.code == Some(nr))
}

/// Build the full sorted static compatibility catalog for `xsim compat catalog`.
#[must_use]
pub fn compat_catalog_entries() -> Vec<CatalogEntry> {
    let mut entries = Vec::with_capacity(
        TIER3_BSD_RULES.len()
            + TIER2_BSD_RULES.len()
            + TIER3_MACH_RULES.len()
            + IMPLEMENTED_IOSURFACE_METHODS.len()
            + ADDITIONAL_CATALOG_RULES.len(),
    );
    for rule in TIER3_BSD_RULES
        .iter()
        .chain(TIER2_BSD_RULES.iter())
        .chain(TIER3_MACH_RULES.iter())
        .chain(ADDITIONAL_CATALOG_RULES.iter())
    {
        entries.push(CatalogEntry::from(rule));
    }
    for &method in IMPLEMENTED_IOSURFACE_METHODS {
        entries.push(CatalogEntry {
            kind: RefusalKind::XpcSelector,
            code: Some(method),
            symbol: format!("IOSurface.Remote method={method}"),
            tier: CompatTier::Tier1ReleaseBlocking,
            status: CompatStatus::Implemented,
            expected_errno: 0,
            rationale: "Tier 1 IOSurface XPC selector implemented in iosurface_remote_server.c"
                .to_owned(),
        });
    }
    entries.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.code.cmp(&b.code))
            .then_with(|| a.symbol.cmp(&b.symbol))
    });
    entries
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
                errno_or_kern_ret: DARWIN_ENOTSUP,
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
                    errno_or_kern_ret: DARWIN_ENOSYS,
                    tier: CompatTier::Tier3IntentionalUnsupported,
                })
                .unwrap();
        }
        assert_eq!(
            ledger.record(RefusalRecord {
                process_name: "overflow".to_owned(),
                kind: RefusalKind::Syscall,
                symbol: "sys_extra".to_owned(),
                errno_or_kern_ret: DARWIN_ENOSYS,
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
                errno_or_kern_ret: DARWIN_ENOTSUP,
                tier: CompatTier::Tier1ReleaseBlocking,
            })
            .unwrap();
        assert!(blocked.has_blocking_refusals());
    }

    #[test]
    fn classifies_observed_syscalls_and_fails_closed_on_unknowns() {
        for nr in [242, 433, 434, 440, 446, 494, 520, 529] {
            let (_sym, tier, errno) = classify_bsd_syscall(nr);
            assert_eq!(tier, CompatTier::Tier3IntentionalUnsupported);
            assert_eq!(errno, DARWIN_ENOSYS);
        }
        let (_sym480, tier480, _) = classify_bsd_syscall(480);
        assert_eq!(tier480, CompatTier::Tier2V1x);

        let (_sym_unk, tier_unk, _) = classify_bsd_syscall(999);
        assert_eq!(tier_unk, CompatTier::Tier1ReleaseBlocking);

        let (_m_sym, m_tier, m_err) = classify_iosurface_method(9);
        assert_eq!(m_tier, CompatTier::Tier1ReleaseBlocking);
        assert_eq!(m_err, IO_RETURN_UNSUPPORTED);

        let (_m_opt, opt_tier, _) = classify_iosurface_method(99);
        assert_eq!(opt_tier, CompatTier::Tier3IntentionalUnsupported);

        assert_eq!(
            classify_metal_op("unsupported blit command 999"),
            CompatTier::Tier1ReleaseBlocking
        );
        assert_eq!(
            classify_metal_op("mesh_shader pipeline"),
            CompatTier::Tier2V1x
        );

        let catalog = compat_catalog_entries();
        assert!(
            catalog
                .iter()
                .any(|e| e.code == Some(440) && e.tier == CompatTier::Tier3IntentionalUnsupported)
        );
    }
}
