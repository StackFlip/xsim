//! Auto-generated 3-Tier Compatibility Matrix Markdown & JSON report schema (ADR-0004 Part 5).

use std::fmt::{Arguments, Write as _};

use serde::{Deserialize, Serialize};

use crate::compat::{CompatTier, compat_catalog_entries};
use crate::compat_audit::AuditReport;

/// One subsystem category row emitted by `runtime/scan_ios_symbols.py`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticCategoryCoverage {
    pub surface: String,
    pub total_in_xnu_or_apple: usize,
    pub implemented_or_routed: usize,
    pub referenced_in_runtime: usize,
    pub uncovered_tier1: Vec<String>,
}

/// Output JSON contract from `runtime/scan_ios_symbols.py`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticScanReport {
    pub runtime_version: String,
    pub binaries_scanned: usize,
    pub bsd_syscalls_xnu_total: usize,
    pub bsd_syscalls_implemented: usize,
    pub bsd_syscalls_xsim_adapters: usize,
    pub bsd_syscalls_referenced_in_runtime: usize,
    pub bsd_syscalls_uncovered_tier1: Vec<String>,
    pub mach_traps_implemented: usize,
    pub mach_traps_referenced: usize,
    pub iosurface_methods_implemented: usize,
    pub metal_rpc_ops_implemented: usize,
    pub metal_cmdbuf_opcodes_implemented: usize,
    pub iokit_symbols_referenced: usize,
    pub categories: Vec<StaticCategoryCoverage>,
}

/// One executed per-op XNU contract case result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractCaseResult {
    pub name: String,
    pub tier: CompatTier,
    pub passed: bool,
    pub expected: String,
    pub actual: String,
}

/// Aggregated contract suite output per execution backend (`nvidia`, `lavapipe`, `container`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractSuiteReport {
    pub runtime_version: String,
    pub backend: String,
    pub total_tests: usize,
    pub passed_tests: usize,
    pub failed_tests: usize,
    pub tier1_passed: usize,
    pub tier1_total: usize,
    pub tier3_truthful_passed: usize,
    pub tier3_truthful_total: usize,
    pub cases: Vec<ContractCaseResult>,
}

/// One verified bundled or third-party app / `XCTest` corpus execution row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusEntry {
    pub name: String,
    pub bundle_id: String,
    pub category: String,
    pub backend: String,
    pub tier1_passed: bool,
    pub xctest_passed: bool,
    pub blocking_refusals: u64,
}

/// Corpus-wide execution summary covering bundled apps, third-party apps, and `XCTests`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusReport {
    pub runtime_version: String,
    pub backends: Vec<String>,
    pub bundled_apps_passed: usize,
    pub bundled_apps_total: usize,
    pub third_party_apps_passed: usize,
    pub third_party_apps_total: usize,
    pub xctest_suites_passed: usize,
    pub xctest_suites_total: usize,
    pub entries: Vec<CorpusEntry>,
}

/// One labeled refusal ledger audit summary feeding the published matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedAuditSummary {
    pub label: String,
    pub report: AuditReport,
}

/// Combined inputs fed into [`render_compatibility_matrix_md`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityMatrixInput {
    pub generated_at: String,
    pub milestone: String,
    pub scan: StaticScanReport,
    pub contracts: Vec<ContractSuiteReport>,
    pub corpus: Option<CorpusReport>,
    pub audits: Vec<NamedAuditSummary>,
}

/// Render a deterministic Markdown compatibility matrix covering all 5 ADR-0004 guarantees.
#[must_use]
pub fn render_compatibility_matrix_md(input: &CompatibilityMatrixInput) -> String {
    let mut out = String::new();
    push_fmt(
        &mut out,
        format_args!(
            "# xsim Compatibility Matrix (iOS {})\n\n",
            input.scan.runtime_version
        ),
    );
    push_fmt(
        &mut out,
        format_args!(
            "- **Generated:** `{}`\n- **Milestone:** `{}`\n- **Contract:** [ADR-0004](adr/0004-two-tier-boot-and-three-tier-compatibility-contract.md)\n\n",
            input.generated_at, input.milestone
        ),
    );
    render_guarantee_summary(&mut out, input);
    render_static_scan_section(&mut out, &input.scan);
    render_contracts_section(&mut out, &input.contracts);
    render_corpus_section(&mut out, input.corpus.as_ref());
    render_audits_section(&mut out, &input.audits);
    render_tier3_surface_section(&mut out);
    out
}

fn render_guarantee_summary(out: &mut String, input: &CompatibilityMatrixInput) {
    let audit_ok = !input.audits.is_empty() && input.audits.iter().all(|a| a.report.passed);
    let scan_ok =
        input.scan.binaries_scanned > 0 && input.scan.bsd_syscalls_uncovered_tier1.is_empty();
    let contract_ok =
        !input.contracts.is_empty() && input.contracts.iter().all(|c| c.failed_tests == 0);
    let corpus_ok = input.corpus.as_ref().is_some_and(|c| {
        c.bundled_apps_total > 0
            && c.bundled_apps_passed == c.bundled_apps_total
            && c.third_party_apps_passed == c.third_party_apps_total
            && c.xctest_suites_passed == c.xctest_suites_total
    });

    out.push_str("## 5-Part Guarantee Status\n\n");
    out.push_str("| Guarantee Part | Status | Evidence Summary |\n");
    out.push_str("| --- | --- | --- |\n");
    push_fmt(
        out,
        format_args!(
            "| 1. Unified Refusal Ledger | {} | {} audit run(s) ingested |\n",
            status_badge(audit_ok, !input.audits.is_empty()),
            input.audits.len()
        ),
    );
    push_fmt(
        out,
        format_args!(
            "| 2. Static iOS Binary Scan | {} | {} Mach-O binaries scanned, {} uncovered Tier 1 syscalls |\n",
            status_badge(scan_ok, input.scan.binaries_scanned > 0),
            input.scan.binaries_scanned,
            input.scan.bsd_syscalls_uncovered_tier1.len()
        ),
    );
    push_fmt(
        out,
        format_args!(
            "| 3. Per-Op XNU Contract Tests | {} | {} backend suite(s) reported |\n",
            status_badge(contract_ok, !input.contracts.is_empty()),
            input.contracts.len()
        ),
    );
    let corpus_detail = input.corpus.as_ref().map_or_else(
        || "pending Stage 4.3b/4.3c corpus run".to_owned(),
        |c| {
            format!(
                "{}/{} bundled, {}/{} third-party, {}/{} XCTest",
                c.bundled_apps_passed,
                c.bundled_apps_total,
                c.third_party_apps_passed,
                c.third_party_apps_total,
                c.xctest_suites_passed,
                c.xctest_suites_total
            )
        },
    );
    let badge = status_badge(corpus_ok, input.corpus.is_some());
    push_fmt(
        out,
        format_args!("| 4. App + XCTest Corpus (GPU + Lavapipe) | {badge} | {corpus_detail} |\n"),
    );
    out.push_str("| 5. Auto-Generated Matrix | **PASS** | Generated by `xsim compat matrix` |\n\n");
}

fn render_static_scan_section(out: &mut String, scan: &StaticScanReport) {
    out.push_str("## Static iOS Binary Coverage\n\n");
    out.push_str(
        "| Surface | XNU / Apple | Implemented | xsim Adapters | Referenced | Uncovered Tier 1 |\n",
    );
    out.push_str("| --- | ---: | ---: | ---: | ---: | ---: |\n");
    push_fmt(
        out,
        format_args!(
            "| BSD Syscalls | {} | {} | {} | {} | {} |\n",
            scan.bsd_syscalls_xnu_total,
            scan.bsd_syscalls_implemented,
            scan.bsd_syscalls_xsim_adapters,
            scan.bsd_syscalls_referenced_in_runtime,
            scan.bsd_syscalls_uncovered_tier1.len()
        ),
    );
    for cat in &scan.categories {
        push_fmt(
            out,
            format_args!(
                "| {} | {} | {} | - | {} | {} |\n",
                cat.surface,
                cat.total_in_xnu_or_apple,
                cat.implemented_or_routed,
                cat.referenced_in_runtime,
                cat.uncovered_tier1.len()
            ),
        );
    }
    push_fmt(
        out,
        format_args!(
            "\nMetrics: `{}` Mach-O binaries scanned, `{}` Mach traps (`{}` referenced), `{}` `IOSurface.Remote` methods, `{}` Metal RPC ops + `{}` command-buffer opcodes, `{}` IOKit symbols.\n\n",
            scan.binaries_scanned,
            scan.mach_traps_implemented,
            scan.mach_traps_referenced,
            scan.iosurface_methods_implemented,
            scan.metal_rpc_ops_implemented,
            scan.metal_cmdbuf_opcodes_implemented,
            scan.iokit_symbols_referenced
        ),
    );
    if !scan.bsd_syscalls_uncovered_tier1.is_empty() {
        out.push_str("Uncovered Tier 1 BSD syscalls:\n");
        for item in &scan.bsd_syscalls_uncovered_tier1 {
            push_fmt(out, format_args!("- `{item}`\n"));
        }
        out.push('\n');
    }
}

fn render_contracts_section(out: &mut String, contracts: &[ContractSuiteReport]) {
    out.push_str("## Per-Op XNU Contract Suites\n\n");
    if contracts.is_empty() {
        out.push_str("_Pending Stage 4.3b contract test execution._\n\n");
        return;
    }
    out.push_str("| Backend | Passed / Total | Tier 1 | Tier 3 Truthful | Failed |\n");
    out.push_str("| --- | ---: | ---: | ---: | ---: |\n");
    for suite in contracts {
        push_fmt(
            out,
            format_args!(
                "| `{}` | {}/{} | {}/{} | {}/{} | {} |\n",
                suite.backend,
                suite.passed_tests,
                suite.total_tests,
                suite.tier1_passed,
                suite.tier1_total,
                suite.tier3_truthful_passed,
                suite.tier3_truthful_total,
                suite.failed_tests
            ),
        );
    }
    out.push('\n');
}

fn render_corpus_section(out: &mut String, corpus: Option<&CorpusReport>) {
    out.push_str("## App & XCTest Corpus\n\n");
    let Some(report) = corpus else {
        out.push_str("_Pending Stage 4.3b/4.3c corpus verification._\n\n");
        return;
    };
    push_fmt(
        out,
        format_args!(
            "- **Backends:** `{}`\n- **Bundled Apps:** {}/{}\n- **Third-Party Open-Source Apps:** {}/{}\n- **XCTest Suites:** {}/{}\n\n",
            report.backends.join("`, `"),
            report.bundled_apps_passed,
            report.bundled_apps_total,
            report.third_party_apps_passed,
            report.third_party_apps_total,
            report.xctest_suites_passed,
            report.xctest_suites_total
        ),
    );
    if report.entries.is_empty() {
        return;
    }
    out.push_str(
        "| App / Suite | Bundle ID | Category | Backend | Tier 1 | XCTest | Blocking Refusals |\n",
    );
    out.push_str("| --- | --- | --- | --- | --- | --- | ---: |\n");
    for entry in &report.entries {
        push_fmt(
            out,
            format_args!(
                "| {} | `{}` | {} | `{}` | {} | {} | {} |\n",
                entry.name,
                entry.bundle_id,
                entry.category,
                entry.backend,
                if entry.tier1_passed { "PASS" } else { "FAIL" },
                if entry.xctest_passed { "PASS" } else { "FAIL" },
                entry.blocking_refusals
            ),
        );
    }
    out.push('\n');
}

fn render_audits_section(out: &mut String, audits: &[NamedAuditSummary]) {
    out.push_str("## Unified Refusal Ledger Audits\n\n");
    if audits.is_empty() {
        out.push_str("_No audit runs attached._\n\n");
        return;
    }
    out.push_str("| Session | Logs | Fatal Faults | Tier 1 Blocking | Tier 2 Blocking | Tier 3 Expected | Result |\n");
    out.push_str("| --- | ---: | ---: | ---: | ---: | ---: | --- |\n");
    for audit in audits {
        let r = &audit.report;
        push_fmt(
            out,
            format_args!(
                "| `{}` | {} | {} | {} | {} | {} | {} |\n",
                audit.label,
                r.logs_scanned,
                r.fatal_fault_count,
                r.tier1_blocking_count,
                r.tier2_blocking_count,
                r.tier3_expected_count,
                if r.passed { "**PASS**" } else { "**FAIL**" }
            ),
        );
    }
    out.push('\n');
}

fn render_tier3_surface_section(out: &mut String) {
    out.push_str("## Intentional Tier 3 Unsupported Surface (Rule 2)\n\n");
    out.push_str("| Kind | Code | Symbol | Truthful Return | Rationale |\n");
    out.push_str("| --- | ---: | --- | ---: | --- |\n");
    for entry in compat_catalog_entries() {
        if entry.tier != CompatTier::Tier3IntentionalUnsupported {
            continue;
        }
        let code = entry.code.map_or_else(|| "-".to_owned(), |c| c.to_string());
        push_fmt(
            out,
            format_args!(
                "| `{:?}` | `{code}` | `{}` | `{}` | {} |\n",
                entry.kind, entry.symbol, entry.expected_errno, entry.rationale
            ),
        );
    }
    out.push('\n');
}

const fn status_badge(passed: bool, has_data: bool) -> &'static str {
    if !has_data {
        return "PENDING";
    }
    if passed { "**PASS**" } else { "**FAIL**" }
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "in-memory String fmt::Write is infallible"
)]
fn push_fmt(out: &mut String, args: Arguments<'_>) {
    let _ = out.write_fmt(args);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_deterministic_markdown_with_all_five_parts() {
        let input = CompatibilityMatrixInput {
            generated_at: "2026-12-08T19:00:00Z".to_owned(),
            milestone: "Stage 4.3a".to_owned(),
            scan: StaticScanReport {
                runtime_version: "26.5".to_owned(),
                binaries_scanned: 120,
                bsd_syscalls_xnu_total: 468,
                bsd_syscalls_implemented: 287,
                bsd_syscalls_xsim_adapters: 24,
                bsd_syscalls_referenced_in_runtime: 140,
                bsd_syscalls_uncovered_tier1: vec![],
                mach_traps_implemented: 50,
                mach_traps_referenced: 28,
                iosurface_methods_implemented: 18,
                metal_rpc_ops_implemented: 21,
                metal_cmdbuf_opcodes_implemented: 42,
                iokit_symbols_referenced: 12,
                categories: vec![StaticCategoryCoverage {
                    surface: "Mach Traps".to_owned(),
                    total_in_xnu_or_apple: 96,
                    implemented_or_routed: 50,
                    referenced_in_runtime: 28,
                    uncovered_tier1: vec![],
                }],
            },
            contracts: vec![],
            corpus: None,
            audits: vec![NamedAuditSummary {
                label: "run10-nvidia".to_owned(),
                report: AuditReport {
                    logs_scanned: 30,
                    total_refusals: 80,
                    fatal_fault_count: 0,
                    tier1_blocking_count: 0,
                    tier2_blocking_count: 0,
                    tier3_expected_count: 80,
                    ledger_truncated: false,
                    passed: true,
                    buckets: vec![],
                    fatal_faults: vec![],
                },
            }],
        };

        let md = render_compatibility_matrix_md(&input);
        assert!(md.contains("# xsim Compatibility Matrix (iOS 26.5)"));
        assert!(md.contains("## 5-Part Guarantee Status"));
        assert!(md.contains("| 1. Unified Refusal Ledger | **PASS** |"));
        assert!(md.contains("| 2. Static iOS Binary Scan | **PASS** |"));
        assert!(md.contains("| 3. Per-Op XNU Contract Tests | PENDING |"));
        assert!(md.contains("| 4. App + XCTest Corpus (GPU + Lavapipe) | PENDING |"));
        assert!(md.contains("## Intentional Tier 3 Unsupported Surface (Rule 2)"));
        assert!(md.contains("memorystatus_control"));
    }
}
