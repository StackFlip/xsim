//! Host distro onboarding, OCI engine probing, and `/proc/self/mountinfo` filesystem detection.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::EngineProbe;

/// Supported Linux distribution families for OCI engine installation guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DistroFamily {
    DebianUbuntu,
    FedoraRhel,
    Arch,
    OpenSuse,
    Unknown,
}

impl DistroFamily {
    /// Canonical kebab-case identifier used in JSON diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DebianUbuntu => "debian-ubuntu",
            Self::FedoraRhel => "fedora-rhel",
            Self::Arch => "arch",
            Self::OpenSuse => "opensuse",
            Self::Unknown => "unknown",
        }
    }
}

/// Distro-aware OCI engine install and packaging recommendation (ADR-0002).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineInstallPlan {
    pub distro_family: DistroFamily,
    pub package_manager: String,
    pub debian_depends: String,
    pub rpm_requires: String,
    pub arch_optdepends: String,
    pub cli_sudo_argv: Vec<String>,
    pub gpui_pkexec_argv: Vec<String>,
    pub verify_argv: Vec<String>,
}

/// Parse `/etc/os-release` contents (`ID` and `ID_LIKE`) into a [`DistroFamily`].
#[must_use]
pub fn parse_os_release(content: &str) -> DistroFamily {
    let mut id_val = String::new();
    let mut id_like_val = String::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(raw) = trimmed.strip_prefix("ID=") {
            id_val = unquote_os_release(raw);
        } else if let Some(raw) = trimmed.strip_prefix("ID_LIKE=") {
            id_like_val = unquote_os_release(raw);
        }
    }
    if let Some(family) = classify_distro_token(&id_val) {
        return family;
    }
    for tok in id_like_val.split_whitespace() {
        if let Some(family) = classify_distro_token(tok) {
            return family;
        }
    }
    DistroFamily::Unknown
}

fn unquote_os_release(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(trimmed);
    unquoted.to_ascii_lowercase()
}

fn classify_distro_token(tok: &str) -> Option<DistroFamily> {
    match tok {
        "debian" | "ubuntu" | "pop" | "linuxmint" | "elementary" | "zorin" | "kali"
        | "raspbian" => Some(DistroFamily::DebianUbuntu),
        "fedora" | "rhel" | "centos" | "rocky" | "almalinux" | "nobara" => {
            Some(DistroFamily::FedoraRhel)
        }
        "arch" | "manjaro" | "endeavouros" | "cachyos" | "garuda" | "steamos" => {
            Some(DistroFamily::Arch)
        }
        "opensuse" | "opensuse-tumbleweed" | "opensuse-leap" | "suse" | "sles" => {
            Some(DistroFamily::OpenSuse)
        }
        _ => None,
    }
}

/// Build the CLI (`sudo`) and GPUI (`pkexec`) `podman` onboarding plan for `distro`.
#[must_use]
pub fn install_plan_for_distro(distro: DistroFamily) -> EngineInstallPlan {
    let (pkg_mgr, install_args): (&str, Vec<&str>) = match distro {
        DistroFamily::DebianUbuntu => ("apt-get", vec!["apt-get", "install", "-y", "podman"]),
        DistroFamily::FedoraRhel => ("dnf", vec!["dnf", "install", "-y", "podman"]),
        DistroFamily::Arch => ("pacman", vec!["pacman", "-S", "--noconfirm", "podman"]),
        DistroFamily::OpenSuse => (
            "zypper",
            vec!["zypper", "--non-interactive", "install", "podman"],
        ),
        DistroFamily::Unknown => ("manual", Vec::new()),
    };
    let cli_sudo_argv = if install_args.is_empty() {
        Vec::new()
    } else {
        std::iter::once("sudo")
            .chain(install_args.iter().copied())
            .map(str::to_owned)
            .collect()
    };
    let gpui_pkexec_argv = if install_args.is_empty() {
        Vec::new()
    } else {
        std::iter::once("pkexec")
            .chain(install_args.iter().copied())
            .map(str::to_owned)
            .collect()
    };
    EngineInstallPlan {
        distro_family: distro,
        package_manager: pkg_mgr.to_owned(),
        debian_depends: "podman | docker.io".to_owned(),
        rpm_requires: "(podman or docker-ce or moby-engine)".to_owned(),
        arch_optdepends:
            "podman: default rootless OCI container engine; docker: optional OCI container engine"
                .to_owned(),
        cli_sudo_argv,
        gpui_pkexec_argv,
        verify_argv: vec!["podman".to_owned(), "--version".to_owned()],
    }
}

/// Read `/etc/os-release` if present and classify the host distro family.
#[must_use]
pub fn detect_host_distro() -> DistroFamily {
    let Ok(content) = fs::read_to_string("/etc/os-release") else {
        return DistroFamily::Unknown;
    };
    parse_os_release(&content)
}

/// Probe locally available upstream OCI engines (`podman --version` and `docker info`).
#[must_use]
pub fn probe_host_engines() -> EngineProbe {
    let podman_available = Command::new("podman")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success());
    let docker_daemon_reachable = Command::new("docker")
        .arg("info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success());
    EngineProbe {
        podman_available,
        docker_daemon_reachable,
    }
}

/// Parse `/proc/self/mountinfo` contents to determine the backing filesystem type for `target`.
#[must_use]
pub fn parse_mountinfo_fs_type(mountinfo: &str, target: &Path) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let Some(&raw_mount) = fields.get(4) else {
            continue;
        };
        let Some(dash_idx) = fields.iter().position(|&tok| tok == "-") else {
            continue;
        };
        let Some(&fs_type) = fields.get(dash_idx.saturating_add(1)) else {
            continue;
        };
        let mount_point = unescape_mountinfo_path(raw_mount);
        let mount_path = Path::new(&mount_point);
        if target.starts_with(mount_path) {
            let depth = mount_point.len();
            let replace = best.as_ref().is_none_or(|(prev_len, _)| depth >= *prev_len);
            if replace {
                best = Some((depth, fs_type.to_owned()));
            }
        }
    }
    best.map(|(_, fs_type)| fs_type)
}

fn unescape_mountinfo_path(raw: &str) -> String {
    raw.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Probe the Linux kernel filesystem type backing `path` (or its nearest existing ancestor).
#[must_use]
pub fn probe_filesystem_type(path: &Path) -> Option<String> {
    let anchor = nearest_existing_ancestor(path);
    let resolved = fs::canonicalize(&anchor).unwrap_or(anchor);
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok()?;
    parse_mountinfo_fs_type(&mountinfo, &resolved)
}

fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_os_release_across_linux_families() {
        let pop = "ID=pop\nID_LIKE=\"ubuntu debian\"\n";
        assert_eq!(parse_os_release(pop), DistroFamily::DebianUbuntu);

        let ubuntu = "ID=ubuntu\nID_LIKE=debian\n";
        assert_eq!(parse_os_release(ubuntu), DistroFamily::DebianUbuntu);

        let debian = "ID=debian\n";
        assert_eq!(parse_os_release(debian), DistroFamily::DebianUbuntu);

        let fedora = "ID=\"fedora\"\n";
        assert_eq!(parse_os_release(fedora), DistroFamily::FedoraRhel);

        let arch = "ID=arch\n";
        assert_eq!(parse_os_release(arch), DistroFamily::Arch);

        let suse = "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n";
        assert_eq!(parse_os_release(suse), DistroFamily::OpenSuse);

        assert_eq!(parse_os_release("ID=gentoo\n"), DistroFamily::Unknown);
    }

    #[test]
    fn builds_sudo_pkexec_and_package_dependency_plans() {
        let deb = install_plan_for_distro(DistroFamily::DebianUbuntu);
        assert_eq!(deb.package_manager, "apt-get");
        assert_eq!(deb.debian_depends, "podman | docker.io");
        assert_eq!(
            deb.cli_sudo_argv,
            vec!["sudo", "apt-get", "install", "-y", "podman"]
        );
        assert_eq!(
            deb.gpui_pkexec_argv,
            vec!["pkexec", "apt-get", "install", "-y", "podman"]
        );

        let rpm = install_plan_for_distro(DistroFamily::FedoraRhel);
        assert_eq!(rpm.package_manager, "dnf");
        assert_eq!(rpm.rpm_requires, "(podman or docker-ce or moby-engine)");
        assert_eq!(rpm.cli_sudo_argv[0], "sudo");
        assert_eq!(rpm.gpui_pkexec_argv[0], "pkexec");

        let arch = install_plan_for_distro(DistroFamily::Arch);
        assert_eq!(arch.package_manager, "pacman");
        assert!(arch.arch_optdepends.contains("podman"));

        let unk = install_plan_for_distro(DistroFamily::Unknown);
        assert_eq!(unk.package_manager, "manual");
        assert_eq!(unk.cli_sudo_argv, [] as [String; 0]);
    }

    #[test]
    fn parses_mountinfo_longest_prefix_for_ext4_btrfs_and_xfs() {
        let sample = "\
28 1 259:6 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p6 rw,errors=remount-ro
47 28 0:34 / /var/store rw,relatime shared:21 - btrfs /dev/sdb1 rw,compress=zstd:3
91 28 7:4 / /run/media/dev/xsimxfs rw,nosuid,nodev - xfs /dev/loop4 rw,attr2,inode64
";
        assert_eq!(
            parse_mountinfo_fs_type(sample, Path::new("/tmp/xsim-state/devices")),
            Some("ext4".to_owned())
        );
        assert_eq!(
            parse_mountinfo_fs_type(sample, Path::new("/var/store/xsim/state")),
            Some("btrfs".to_owned())
        );
        assert_eq!(
            parse_mountinfo_fs_type(sample, Path::new("/run/media/dev/xsimxfs/state")),
            Some("xfs".to_owned())
        );
        assert_eq!(
            parse_mountinfo_fs_type(sample, Path::new("/var/store2/xsim")),
            Some("ext4".to_owned())
        );
    }
}
