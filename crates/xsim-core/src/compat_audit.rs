//! Runtime log auditor feeding the ADR-0004 unified refusal ledger.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::compat::{
    CompatTier, DARWIN_ENOTSUP, RefusalKind, RefusalLedger, RefusalRecord, classify_bsd_syscall,
    classify_iosurface_method, classify_mach_trap, classify_metal_op,
};

const MAX_FATAL_FAULTS: usize = 64;
/// Fail the audit on oversized records instead of dropping possible refusals.
const MAX_LOG_LINE_BYTES: u64 = 1024 * 1024;
const UNSUPPORTED_METAL_MARKERS: &[&str] = &[
    "unsupported blit command",
    "unsupported compute command",
    "unsupported compute state command",
    "unsupported compute sync command",
    "unsupported render command",
    "unsupported render state command",
    "unsupported encoder_type",
    "unsupported op",
    "unsupported pixelformat",
    "unsupported storagemode",
    "unsupported_error_set=1",
];

/// Aggregated count for one `(process_name, kind, symbol, errno, tier)` refusal bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditBucket {
    pub process_name: String,
    pub kind: RefusalKind,
    pub symbol: String,
    pub errno_or_kern_ret: i32,
    pub tier: CompatTier,
    pub count: u64,
}

/// Complete refusal ledger audit report over a simulator session log directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    pub logs_scanned: usize,
    pub total_refusals: u64,
    pub fatal_fault_count: u64,
    pub tier1_blocking_count: u64,
    pub tier2_blocking_count: u64,
    pub tier3_expected_count: u64,
    pub ledger_truncated: bool,
    pub passed: bool,
    pub buckets: Vec<AuditBucket>,
    pub fatal_faults: Vec<String>,
}

/// Mutable accumulator collecting parsed refusal records across log streams.
#[derive(Debug, Default)]
pub struct AuditAccumulator {
    ledger: RefusalLedger,
    ledger_truncated: bool,
    logs_scanned: usize,
    total_refusals: u64,
    fatal_fault_count: u64,
    tier1_blocking_count: u64,
    tier2_blocking_count: u64,
    tier3_expected_count: u64,
    buckets: BTreeMap<(String, RefusalKind, String, i32, CompatTier), u64>,
    fatal_faults: Vec<String>,
}

impl AuditAccumulator {
    /// Create an empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one classified refusal event into both the bounded ledger and aggregated counts.
    pub fn push_refusal(
        &mut self,
        process_name: &str,
        kind: RefusalKind,
        symbol: String,
        errno_or_kern_ret: i32,
        tier: CompatTier,
    ) {
        self.total_refusals = self.total_refusals.saturating_add(1);
        match tier {
            CompatTier::Tier1ReleaseBlocking => {
                self.tier1_blocking_count = self.tier1_blocking_count.saturating_add(1);
            }
            CompatTier::Tier2V1x => {
                self.tier2_blocking_count = self.tier2_blocking_count.saturating_add(1);
            }
            CompatTier::Tier3IntentionalUnsupported => {
                self.tier3_expected_count = self.tier3_expected_count.saturating_add(1);
            }
        }
        let key = (
            process_name.to_owned(),
            kind,
            symbol.clone(),
            errno_or_kern_ret,
            tier,
        );
        let entry = self.buckets.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);

        let rec = RefusalRecord {
            process_name: process_name.to_owned(),
            kind,
            symbol,
            errno_or_kern_ret,
            tier,
        };
        if self.ledger.record(rec).is_err() {
            self.ledger_truncated = true;
        }
    }

    /// Record one fatal signal or region-backing fault detected in logs.
    pub fn push_fatal_fault(&mut self, process_name: &str, line: &str) {
        self.fatal_fault_count = self.fatal_fault_count.saturating_add(1);
        if self.fatal_faults.len() < MAX_FATAL_FAULTS {
            self.fatal_faults
                .push(format!("{process_name}: {}", line.trim()));
        }
    }

    /// Finalize accumulated events into a deterministic [`AuditReport`].
    #[must_use]
    pub fn finish(self) -> AuditReport {
        let mut buckets = Vec::with_capacity(self.buckets.len());
        for ((process_name, kind, symbol, errno_or_kern_ret, tier), count) in self.buckets {
            buckets.push(AuditBucket {
                process_name,
                kind,
                symbol,
                errno_or_kern_ret,
                tier,
                count,
            });
        }
        let passed = self.tier1_blocking_count == 0
            && self.tier2_blocking_count == 0
            && self.fatal_fault_count == 0;
        AuditReport {
            logs_scanned: self.logs_scanned,
            total_refusals: self.total_refusals,
            fatal_fault_count: self.fatal_fault_count,
            tier1_blocking_count: self.tier1_blocking_count,
            tier2_blocking_count: self.tier2_blocking_count,
            tier3_expected_count: self.tier3_expected_count,
            ledger_truncated: self.ledger_truncated,
            passed,
            buckets,
            fatal_faults: self.fatal_faults,
        }
    }
}

/// Parse one log stream line by line into `acc` under `process_name`.
pub fn ingest_log_text(process_name: &str, text: &str, acc: &mut AuditAccumulator) {
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        ingest_log_line(process_name, line, acc);
    }
}

/// Audit all `*.log` files under `dir` (and `dir/logs` if present) in deterministic filename order.
///
/// # Errors
/// Returns an error string when `dir` is not an existing directory or reading directory entries fails.
pub fn audit_log_dir(dir: &Path) -> Result<AuditReport, String> {
    if !dir.is_dir() {
        return Err(format!(
            "audit directory does not exist: `{}`",
            dir.display()
        ));
    }
    let mut files = collect_log_files(dir)?;
    let nested_logs = dir.join("logs");
    if nested_logs.is_dir() {
        files.extend(collect_log_files(&nested_logs)?);
    }
    if dir.file_name().and_then(|n| n.to_str()) == Some("logs")
        && let Some(parent) = dir.parent()
    {
        let sibling = parent.join("dserver.log");
        if sibling.is_file() {
            files.push(sibling);
        }
    }
    files.sort();
    files.dedup();

    let mut acc = AuditAccumulator::new();
    for path in files {
        acc.logs_scanned = acc.logs_scanned.saturating_add(1);
        let file = fs::File::open(&path)
            .map_err(|err| format!("open {} failed: {err}", path.display()))?;
        ingest_log_stream(&infer_process_name(&path), BufReader::new(file), &mut acc)
            .map_err(|err| format!("read {} failed: {err}", path.display()))?;
    }
    Ok(acc.finish())
}

fn ingest_log_stream(
    process_name: &str,
    mut reader: impl BufRead,
    acc: &mut AuditAccumulator,
) -> std::io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut bounded = reader.by_ref().take(MAX_LOG_LINE_BYTES + 1);
        if bounded.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if bounded.limit() == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("log line exceeds {MAX_LOG_LINE_BYTES} bytes"),
            ));
        }
        ingest_log_text(process_name, &String::from_utf8_lossy(&line), acc);
    }
}

fn collect_log_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries =
        fs::read_dir(dir).map_err(|err| format!("read_dir `{}` failed: {err}", dir.display()))?;
    collect_log_entries(dir, entries)
}

fn collect_log_entries(
    dir: &Path,
    entries: impl IntoIterator<Item = std::io::Result<fs::DirEntry>>,
) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|err| format!("read entry in {} failed: {err}", dir.display()))?
            .path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("log") {
            files.push(path);
        }
    }
    Ok(files)
}

fn infer_process_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    let no_warm = stem.strip_prefix("warm-").unwrap_or(stem);
    let cleaned = no_warm
        .strip_suffix(".stdout")
        .or_else(|| no_warm.strip_suffix(".stderr"))
        .unwrap_or(no_warm);
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned.to_owned()
    }
}

fn ingest_log_line(process_name: &str, line: &str, acc: &mut AuditAccumulator) {
    let is_device_lost = line.contains("XSIM_GPUD_DEVICE_LOST")
        || (line.contains("metal-sim-server submit_error")
            && (line.contains("DeviceLost") || line.contains("ERROR_DEVICE_LOST")));
    if line.contains("XSIM_FATAL_SIGNAL")
        || line.contains("XSIM_SIGEXC_FAULT")
        || line.contains("abort_with_payload")
        || line.contains("XSIM_REGION_BACKING_FAIL")
        || is_springboard_crash(line)
        || line.contains("XSIM_MEMORY_KILL")
        || line.contains("XSIM_DSERVER_FATAL")
        || line.contains("XSIM_DSERVER_TERMINATE")
        || line.contains("BAD SEND STATUS: -111")
        || is_device_lost
    {
        acc.push_fatal_fault(process_name, line);
        acc.push_refusal(
            process_name,
            RefusalKind::Syscall,
            "fatal_runtime_fault".to_owned(),
            1,
            CompatTier::Tier1ReleaseBlocking,
        );
        return;
    }
    if let Some(nr) = extract_paren_u32(line, "Unimplemented syscall (") {
        let (sym, tier, errno) = classify_bsd_syscall(nr);
        acc.push_refusal(process_name, RefusalKind::Syscall, sym, errno, tier);
        return;
    }
    if let Some(nr) = extract_paren_u32(line, "Unimplemented mach trap (") {
        let (sym, tier, kern_ret) = classify_mach_trap(nr);
        acc.push_refusal(process_name, RefusalKind::MachTrap, sym, kern_ret, tier);
        return;
    }
    if let Some(method) = parse_iosurface_unsupported(line) {
        let (sym, tier, ret) = classify_iosurface_method(method);
        acc.push_refusal(process_name, RefusalKind::XpcSelector, sym, ret, tier);
        return;
    }
    if let Some((sym, rc, tier)) = parse_metal_line(line) {
        acc.push_refusal(process_name, RefusalKind::MetalOp, sym, rc, tier);
        return;
    }
    if line.to_ascii_lowercase().contains("unsupported ioctl") {
        acc.push_refusal(
            process_name,
            RefusalKind::Ioctl,
            truncate_detail(line, 96),
            DARWIN_ENOTSUP,
            CompatTier::Tier1ReleaseBlocking,
        );
    }
}

fn is_springboard_crash(line: &str) -> bool {
    if !line.contains("XSIM_SB_DYING") && !line.contains("SpringBoard") {
        return false;
    }
    let mut dying = false;
    let mut springboard = false;
    let mut segv = false;
    let mut exit_139 = false;
    // Match complete fields so PIDs, status counters and other jobs cannot trip the gate.
    for field in line.split(|c: char| c.is_ascii_whitespace() || "[]():,;".contains(c)) {
        match field {
            "exit_code=0" => return false,
            "exit_code=139" => exit_139 = true,
            "XSIM_SB_DYING" => dying = true,
            "SIGSEGV" | "signal=SIGSEGV" | "sig=SIGSEGV" => segv = true,
            _ => {
                let name = field.rsplit_once('=').map_or(field, |(_, value)| value);
                springboard |= matches!(name, "SpringBoard" | "com.apple.SpringBoard");
            }
        }
    }
    let handler_setup = line.contains("SIGSEGV handler") || line.contains("handler for SIGSEGV");
    dying || (springboard && (exit_139 || (segv && !handler_setup)))
}

fn extract_paren_u32(line: &str, prefix: &str) -> Option<u32> {
    let idx = line.find(prefix)?;
    let after = line.get(idx + prefix.len()..)?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok()
}

fn parse_iosurface_unsupported(line: &str) -> Option<u32> {
    if !line.contains("IOSurface.Remote") {
        return None;
    }
    let lower = line.to_ascii_lowercase();
    if !lower.contains("result=0xe00002c7") {
        return None;
    }
    let marker = "method=";
    let pos = line.find(marker)?;
    let after = line.get(pos + marker.len()..)?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u32>().ok()
}

fn parse_metal_line(line: &str) -> Option<(String, i32, CompatTier)> {
    if line.contains("metal-sim-server submit")
        && let Some(rc) = parse_signed_kv(line, "vulkan_rc=")
        && rc != 0
    {
        return Some((
            format!("vulkan_submit(vulkan_rc={rc})"),
            rc,
            CompatTier::Tier1ReleaseBlocking,
        ));
    }
    if line.contains("metal-sim-server submit_error")
        && let Some(status) = parse_signed_kv(line, "rpc_status=")
        && status != 0
    {
        return Some((
            format!("vulkan_submit(rpc_status={status})"),
            status,
            CompatTier::Tier1ReleaseBlocking,
        ));
    }
    let lower = line.to_ascii_lowercase();
    for marker in UNSUPPORTED_METAL_MARKERS {
        if lower.contains(marker) {
            return Some((
                truncate_detail(line, 96),
                DARWIN_ENOTSUP,
                classify_metal_op(line),
            ));
        }
    }
    None
}

fn parse_signed_kv(line: &str, key: &str) -> Option<i32> {
    let token = line
        .split_ascii_whitespace()
        .find_map(|part| part.strip_prefix(key))?;
    let digits = token.strip_prefix('-').unwrap_or(token);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

fn truncate_detail(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingests_known_tier3_syscalls_without_failing_gate() {
        let mut acc = AuditAccumulator::new();
        ingest_log_text(
            "com.apple.SpringBoard",
            "Unimplemented syscall (440)\nUnimplemented syscall (433)\nUnimplemented syscall (242)\n",
            &mut acc,
        );
        let report = acc.finish();
        assert!(report.passed);
        assert_eq!(report.tier1_blocking_count, 0);
        assert_eq!(report.tier2_blocking_count, 0);
        assert_eq!(report.tier3_expected_count, 3);
        assert_eq!(report.buckets.len(), 3);
    }

    #[test]
    fn flags_blocking_metal_fatal_and_unknown_syscall_refusals() {
        let mut acc = AuditAccumulator::new();
        ingest_log_text(
            "metal-sim-server",
            "metal-sim-server submit seq=1 vulkan_rc=1\nmetal-sim-server reply op=99 unsupported_error_set=1\n",
            &mut acc,
        );
        ingest_log_text(
            "com.apple.Maps",
            "Unimplemented syscall (999)\nXSIM_FATAL_SIGNAL signo=11\nIOSurface.Remote method=9 result=0xe00002c7\n",
            &mut acc,
        );
        ingest_log_text("dserver", "XSIM_DSERVER_FATAL sig=11 rip=0x0\n", &mut acc);
        let report = acc.finish();
        assert!(!report.passed);
        assert_eq!(report.fatal_fault_count, 2);
        assert_eq!(report.tier1_blocking_count, 6);
        assert_eq!(report.tier3_expected_count, 0);
        assert_eq!(report.fatal_faults.len(), 2);
    }

    #[test]
    fn audit_log_dir_scans_nested_and_flat_logs_deterministically() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = PathBuf::from(format!("/tmp/xsim-compat-audit-{stamp}"));
        let logs = root.join("logs");
        assert!(fs::create_dir_all(&logs).is_ok());
        assert!(
            fs::write(
                logs.join("warm-com.apple.backboardd.stdout.log"),
                "Unimplemented syscall (446)\n",
            )
            .is_ok()
        );
        assert!(
            fs::write(
                root.join("metal-sim-server.log"),
                "metal-sim-server submit seq=4 commandBufferRef=1 vulkan_rc=0\n",
            )
            .is_ok()
        );

        let report = audit_log_dir(&root).unwrap();
        assert!(report.passed);
        assert_eq!(report.logs_scanned, 2);
        assert_eq!(report.tier3_expected_count, 1);
        assert_eq!(report.buckets[0].process_name, "com.apple.backboardd");
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn audit_log_dir_includes_sibling_dserver_log_when_given_logs_dir() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = PathBuf::from(format!(
            "/tmp/xsim-compat-audit-sibling-{}-{stamp}",
            std::process::id()
        ));
        let logs = root.join("logs");
        assert!(fs::create_dir_all(&logs).is_ok());
        assert!(
            fs::write(
                logs.join("com.apple.SpringBoard.stdout.log"),
                "Unimplemented syscall (440)\n",
            )
            .is_ok()
        );
        assert!(
            fs::write(
                root.join("dserver.log"),
                "XSIM_DSERVER_FATAL sig=11 rip=0x0\n",
            )
            .is_ok()
        );

        let report = audit_log_dir(&logs).unwrap();
        assert!(!report.passed);
        assert_eq!(report.logs_scanned, 2);
        assert_eq!(report.fatal_fault_count, 1);
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn springboard_crashes_block_release_once_per_line() {
        for line in [
            "[230ms] XSIM_SB_DYING pid=821 exit_code=139",
            "[230ms] XSIM_SB_DYING",
            "SpringBoard[821]: crashed with SIGSEGV",
            "com.apple.SpringBoard terminated signal=SIGSEGV",
            "launchd_sim: SpringBoard pid=821 exit_code=139",
            "XSIM_SB_DYING SpringBoard SIGSEGV exit_code=139",
        ] {
            let mut acc = AuditAccumulator::new();
            ingest_log_text("dserver", line, &mut acc);
            let report = acc.finish();
            assert!(!report.passed, "{line}");
            assert_eq!(report.fatal_fault_count, 1, "{line}");
            assert_eq!(report.fatal_faults, [format!("dserver: {line}")]);
            assert_eq!(report.total_refusals, 1);
            assert_eq!(report.tier1_blocking_count, 1);
            assert_eq!(
                report.buckets.first().map(|b| b.symbol.as_str()),
                Some("fatal_runtime_fault")
            );
        }
    }

    #[test]
    fn programs_stopped_for_lack_of_memory_block_release() {
        let line = "XSIM_MEMORY_KILL programs=3 limit_mib=4096 cause=limit at=1766664000.000";
        let mut acc = AuditAccumulator::new();
        ingest_log_text("memory", line, &mut acc);
        let report = acc.finish();
        assert!(!report.passed);
        assert_eq!(report.fatal_faults, [format!("memory: {line}")]);
    }

    #[test]
    fn springboard_lifecycle_and_unrelated_diagnostics_are_not_faults() {
        for line in [
            "[139ms] launching SpringBoard pid=1390",
            "SpringBoard ready pid=139",
            "SpringBoard shutdown requested",
            "SpringBoard exited pid=1390 exit_code=0",
            "XSIM_SB_DYING SpringBoard exit_code=0",
            "SpringBoard exit_code=1390",
            "SpringBoard previous_exit_code=139",
            "SpringBoard SIGSEGV_handler installed",
            "SpringBoard installed SIGSEGV handler",
            "SpringBoardServices crashed with SIGSEGV",
            "OtherApp SIGSEGV exit_code=139",
            "XSIM_SB_DYING_COUNT=0",
        ] {
            let mut acc = AuditAccumulator::new();
            ingest_log_text("com.apple.SpringBoard", line, &mut acc);
            let report = acc.finish();
            assert!(report.passed, "{line}");
            assert_eq!(report.fatal_fault_count, 0);
            assert_eq!(report.total_refusals, 0);
        }
    }

    #[test]
    fn flags_dead_dserver_bad_send_status_111_as_fatal() {
        let mut acc = AuditAccumulator::new();
        ingest_log_text(
            "com.apple.SpringBoard",
            "*** 138:1151: xsim_dserver_rpc_mach_msg_overwrite_inline: BAD SEND STATUS: -111 ***\n",
            &mut acc,
        );
        let report = acc.finish();
        assert!(!report.passed);
        assert_eq!(report.fatal_fault_count, 1);
        assert_eq!(report.tier1_blocking_count, 1);
        assert_eq!(report.fatal_faults.len(), 1);
    }

    #[test]
    fn log_directory_entry_failure_prevents_a_partial_audit() {
        let entries = [Err(std::io::Error::other("unreadable entry"))];
        let error = collect_log_entries(Path::new("session/logs"), entries).unwrap_err();
        assert!(error.contains("session/logs") && error.contains("unreadable entry"));
    }

    #[test]
    fn streams_lossy_lines_and_rejects_oversized_records() {
        let mut acc = AuditAccumulator::new();
        let bytes = b"\xffUnimplemented syscall (440)\r\n\nXSIM_FATAL_SIGNAL \xfe";
        ingest_log_stream(
            "app",
            BufReader::with_capacity(3, bytes.as_slice()),
            &mut acc,
        )
        .unwrap();
        let report = acc.finish();
        assert_eq!(report.tier3_expected_count, 1);
        assert_eq!(report.fatal_fault_count, 1);
        let endless = BufReader::new(std::io::repeat(b'x'));
        let error = ingest_log_stream("app", endless, &mut AuditAccumulator::new()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn reports_nonzero_submit_rpc_status_once_without_device_loss() {
        let mut acc = AuditAccumulator::new();
        ingest_log_text(
            "gpud",
            concat!(
                "metal-sim-server submit_error vulkan_rc=0 rpc_status=7 msg=failed\n",
                "metal-sim-server submit_error vulkan_rc=0 rpc_status=0\n",
                "metal-sim-server submit_error rpc_status=7-2\n",
                "metal-sim-server submit rpc_status=7\n",
            ),
            &mut acc,
        );
        let report = acc.finish();
        assert!(!report.passed);
        assert_eq!(report.tier1_blocking_count, 1);
        assert_eq!(report.fatal_fault_count, 0);
        let bucket = report.buckets.first().unwrap();
        assert_eq!(bucket.kind, RefusalKind::MetalOp);
        assert_eq!(bucket.errno_or_kern_ret, 7);
        assert_eq!(bucket.symbol, "vulkan_submit(rpc_status=7)");
    }

    #[test]
    fn signed_values_require_one_integer_token() {
        assert_eq!(parse_signed_kv("seq=2 rc=-42 next", "rc="), Some(-42));
        for raw in ["", "-", "--1", "1-2", "-1-2", "+1", "1a", "2147483648"] {
            assert_eq!(parse_signed_kv(&format!("rc={raw}"), "rc="), None);
        }
    }

    #[test]
    fn flags_vulkan_device_lost_errors_as_fatal() {
        let mut acc = AuditAccumulator::new();
        ingest_log_text(
            "gpud",
            "xsim-gpud XSIM_GPUD_DEVICE_LOST op=12 process_ref=1 msg=\"wait_until_completed failed: ERROR_DEVICE_LOST\"\n",
            &mut acc,
        );
        ingest_log_text(
            "metal-sim-server",
            "metal-sim-server submit_error seq=7 commandBufferRef=2 pack_ok=1 rc=0 rpc_status=1 msg=command buffer finished with status Error: Some(DeviceLost)\n",
            &mut acc,
        );
        let report = acc.finish();
        assert!(!report.passed);
        assert_eq!(report.fatal_fault_count, 2);
        assert_eq!(report.tier1_blocking_count, 2);
        assert_eq!(report.fatal_faults.len(), 2);
    }

    #[test]
    fn flags_sigexc_fault_and_abort_with_payload_as_fatal() {
        let mut acc = AuditAccumulator::new();
        ingest_log_text(
            "com.apple.runningboardd",
            "XSIM_SIGEXC_FAULT pid=162 tid=229 sig=4 code=2 pc=0x7FF8028A8BDF\n",
            &mut acc,
        );
        ingest_log_text(
            "com.apple.SpringBoard",
            "abort_with_payload: reason='Connection to SimMetalHost was lost'\n",
            &mut acc,
        );
        let report = acc.finish();
        assert!(!report.passed);
        assert_eq!(report.fatal_fault_count, 2);
        assert_eq!(report.tier1_blocking_count, 2);
        assert_eq!(report.fatal_faults.len(), 2);
    }
}
