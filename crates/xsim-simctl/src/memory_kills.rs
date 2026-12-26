//! Tell the user when Linux stopped programs of a simulator for lack of memory.
//!
//! The boot script in the container appends one `XSIM_MEMORY_KILL` line to `memory.log` each time
//! the kernel's count rises. Without a warning, only a black or half drawn app shows it.

use std::fs;

use crate::store::DeviceLayout;

/// Marks a line of `memory.log`. The strict audit looks for the same word.
const MARKER: &str = "XSIM_MEMORY_KILL ";

/// Return a warning for the user the first time that the newest line of `memory.log` is seen.
pub(crate) fn take_warning(layout: &DeviceLayout) -> Option<String> {
    let log = fs::read_to_string(layout.logs_dir.join("memory.log")).ok()?;
    let line = log.lines().rev().find(|line| line.starts_with(MARKER))?;
    let shown = layout.session_dir.join("memory-warning-shown");
    if fs::read_to_string(&shown).is_ok_and(|last| last == line) {
        return None;
    }
    let warning = warning_text(line)?;
    // If this fails, the warning only appears again.
    drop(fs::write(&shown, line));
    Some(warning)
}

fn warning_text(line: &str) -> Option<String> {
    let field = |key: &str| {
        line.split_whitespace()
            .find_map(|word| word.strip_prefix(key)?.strip_prefix('='))
    };
    let count: u64 = field("programs")?.parse().ok()?;
    let programs = if count == 1 { "program" } else { "programs" };
    let reason = if field("cause") == Some("host") {
        "because this computer ran out of memory. Close other programs or shut down other simulators"
            .to_owned()
    } else {
        let limit: u64 = field("limit_mib")?.parse().ok()?;
        format!(
            "because it reached its memory limit of {limit} MiB. Set XSIM_CONTAINER_MEMORY_MB to a higher number"
        )
    };
    Some(format!(
        "xsim: warning: Linux stopped {count} {programs} of this simulator {reason}, then boot the simulator again\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::device_layout;
    use xsim_core::env::XsimPaths;

    #[test]
    fn warns_once_for_each_new_line() -> std::io::Result<()> {
        let root =
            std::path::PathBuf::from(format!("/tmp/xsim-memory-kills-{}", std::process::id()));
        let layout = device_layout(
            &XsimPaths {
                apple_store: root.join("apple"),
                runtimes_dir: root.join("runtimes"),
                state_dir: root.join("state"),
            },
            "D1",
        );
        fs::create_dir_all(&layout.logs_dir)?;
        assert_eq!(take_warning(&layout), None);

        let log = layout.logs_dir.join("memory.log");
        fs::write(&log, "unrelated\nXSIM_MEMORY_KILL programs=bad\n")?;
        assert_eq!(take_warning(&layout), None);

        let first = "XSIM_MEMORY_KILL programs=1 limit_mib=4096 cause=limit at=1.000\n";
        fs::write(&log, first)?;
        let warning = take_warning(&layout).unwrap_or_default();
        assert!(warning.contains("stopped 1 program of"), "{warning}");
        assert!(warning.contains("limit of 4096 MiB"), "{warning}");
        assert!(warning.contains("XSIM_CONTAINER_MEMORY_MB"), "{warning}");
        assert_eq!(take_warning(&layout), None);

        let more = "XSIM_MEMORY_KILL programs=3 limit_mib=4096 cause=limit at=2.000\n";
        fs::write(&log, format!("{first}{more}"))?;
        let warning = take_warning(&layout).unwrap_or_default();
        assert!(warning.contains("stopped 3 programs of"), "{warning}");
        assert_eq!(take_warning(&layout), None);

        // The next boot starts to count again, so an equal count is still news.
        fs::write(&log, first.replace("at=1.000", "at=9.000"))?;
        assert!(take_warning(&layout).is_some());
        fs::remove_dir_all(&root)
    }

    #[test]
    fn a_full_computer_is_not_blamed_on_the_limit() {
        let warning = warning_text("XSIM_MEMORY_KILL programs=2 limit_mib=0 cause=host at=1.000")
            .unwrap_or_default();
        assert!(
            warning.contains("this computer ran out of memory"),
            "{warning}"
        );
        assert!(!warning.contains("XSIM_CONTAINER_MEMORY_MB"), "{warning}");
        assert_eq!(
            warning_text("XSIM_MEMORY_KILL programs=2 cause=limit"),
            None
        );
    }
}
