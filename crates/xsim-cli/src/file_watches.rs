//! Tell the user when Linux has few file watches (`inotify`) left for them.
//!
//! The limits are per user, so another program can use them up. Podman then cannot start containers
//! and simulators do not see that files change, with errors that do not name the cause.
use std::fs;
use std::path::Path;

use crate::DoctorCheck;

const WATCHES: &str = "max_user_watches";
const INSTANCES: &str = "max_user_instances";
/// One simulator uses about 180 instances.
const INSTANCES_PER_SIMULATOR: u64 = 200;
const SUGGESTED_WATCHES: u64 = 524_288;
const SUGGESTED_INSTANCES: u64 = 1024;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Usage {
    watches: u64,
    instances: u64,
    /// The program with the most watches, and their number.
    largest: Option<(String, u64)>,
}

/// Returns nothing on a host without these limits.
pub(crate) fn check() -> Option<DoctorCheck> {
    let limits = Path::new("/proc/sys/fs/inotify");
    let limit = |name| {
        let text = fs::read_to_string(limits.join(name)).ok()?;
        text.trim().parse::<u64>().ok()
    };
    let (watches, instances) = (limit(WATCHES)?, limit(INSTANCES)?);
    Some(judge(&usage(Path::new("/proc")), watches, instances))
}

fn judge(usage: &Usage, max_watches: u64, max_instances: u64) -> DoctorCheck {
    let few_watches = usage.watches >= max_watches - max_watches / 10;
    let few_instances = max_instances.saturating_sub(usage.instances) < INSTANCES_PER_SIMULATOR;
    let largest = usage.largest.as_ref().filter(|_| few_watches);
    let largest = largest.map(|(program, watches)| format!("; {program} holds {watches}"));
    let summary = format!(
        "{} of {max_watches} file watches and {} of {max_instances} watch instances in use{}",
        usage.watches,
        usage.instances,
        largest.unwrap_or_default()
    );
    let mut settings = Vec::new();
    if few_watches {
        settings.push((
            WATCHES,
            SUGGESTED_WATCHES.max(max_watches.saturating_mul(2)),
        ));
    }
    if few_instances {
        let doubled = max_instances.saturating_mul(2);
        settings.push((INSTANCES, SUGGESTED_INSTANCES.max(doubled)));
    }
    let settings: Vec<_> = settings
        .iter()
        .map(|(name, value)| format!("fs.inotify.{name}={value}"))
        .collect();
    DoctorCheck {
        id: "file_watches",
        ok: true,
        status: if settings.is_empty() { "ok" } else { "warn" },
        summary,
        remediation: (!settings.is_empty()).then(|| {
            format!(
                "Simulators may not start or may miss file changes. Raise the limit until the next restart with `sudo sysctl -w {}`. To keep it, write the same setting to a file in /etc/sysctl.d",
                settings.join(" ")
            )
        }),
    }
}

/// Counts what this user's programs hold. Those of other users are unreadable and have own limits.
fn usage(proc: &Path) -> Usage {
    let mut total = Usage::default();
    for process in fs::read_dir(proc).into_iter().flatten().flatten() {
        let numeric = |name: &str| name.bytes().all(|b| b.is_ascii_digit());
        if !process.file_name().to_str().is_some_and(numeric) {
            continue;
        }
        let dir = process.path();
        let (instances, watches) = held_by(&dir);
        total.instances += instances;
        total.watches += watches;
        if watches > total.largest.as_ref().map_or(0, |(_, most)| *most) {
            let name = fs::read_to_string(dir.join("comm")).unwrap_or_default();
            total.largest = Some((name.trim().to_owned(), watches));
        }
    }
    total
}

fn held_by(process: &Path) -> (u64, u64) {
    let (mut instances, mut watches) = (0, 0);
    let files = fs::read_dir(process.join("fd"));
    for file in files.into_iter().flatten().flatten() {
        let is_watch = fs::read_link(file.path())
            .is_ok_and(|target| target.as_os_str() == "anon_inode:inotify");
        if is_watch {
            let info = process.join("fdinfo").join(file.file_name());
            let info = fs::read_to_string(info).unwrap_or_default();
            instances += 1;
            watches += info.lines().filter(|l| l.starts_with("inotify ")).count() as u64;
        }
    }
    (instances, watches)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(watches: u64, instances: u64) -> Usage {
        Usage {
            watches,
            instances,
            largest: Some(("watchman".to_owned(), watches)),
        }
    }

    #[test]
    fn enough_watches_need_no_advice() {
        let check = judge(&held(500, 20), 65_536, 1024);
        assert_eq!((check.ok, check.status), (true, "ok"));
        assert!(check.remediation.is_none());
        assert!(!check.summary.contains("watchman"), "{}", check.summary);
    }

    #[test]
    fn used_up_watches_name_the_program_and_the_setting() {
        let check = judge(&held(65_004, 20), 65_536, 1024);
        assert_eq!((check.ok, check.status), (true, "warn"));
        assert!(check.summary.ends_with("watchman holds 65004"));
        let fix = check.remediation.unwrap_or_default();
        assert!(fix.contains("max_user_watches=524288"), "{fix}");
        assert!(!fix.contains(INSTANCES), "{fix}");
    }

    #[test]
    fn too_few_instances_for_one_simulator_are_reported() {
        let fix = |used, limit| judge(&held(0, used), 65_536, limit).remediation;
        assert!(fix(0, 128).is_some_and(|f| f.contains("max_user_instances=1024")));
        assert!(fix(900, 1024).is_some_and(|f| f.contains("max_user_instances=2048")));
        assert!(fix(800, 1024).is_none());
        // More in use than a limit lowered later allows.
        assert!(fix(300, 128).is_some_and(|f| !f.contains(WATCHES)));
    }

    #[test]
    fn usage_counts_only_watch_descriptors_of_processes() -> std::io::Result<()> {
        let root = std::path::PathBuf::from(format!("/tmp/xsim-watches-{}", std::process::id()));
        for (pid, name, files) in [
            ("10", "editor", vec![("3", "anon_inode:inotify", 2)]),
            (
                "11",
                "watchman",
                vec![("4", "anon_inode:inotify", 3), ("5", "/dev/null", 9)],
            ),
            ("self", "ignored", vec![("3", "anon_inode:inotify", 50)]),
        ] {
            let dir = root.join(pid);
            fs::create_dir_all(dir.join("fd"))?;
            fs::create_dir_all(dir.join("fdinfo"))?;
            fs::write(dir.join("comm"), format!("{name}\n"))?;
            for (fd, target, lines) in files {
                std::os::unix::fs::symlink(target, dir.join("fd").join(fd))?;
                let info = "inotify wd:1 ino:2\n".repeat(lines);
                fs::write(dir.join("fdinfo").join(fd), format!("pos:\t0\n{info}"))?;
            }
        }
        // A process that ended meanwhile.
        fs::create_dir_all(root.join("12"))?;
        let found = usage(&root);
        fs::remove_dir_all(&root)?;
        assert_eq!((found.watches, found.instances), (5, 2));
        assert_eq!(found.largest, Some(("watchman".to_owned(), 3)));
        Ok(())
    }
}
