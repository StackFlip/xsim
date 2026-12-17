//! Host distro onboarding, OCI engine probing, and `/proc/self/mountinfo` filesystem detection.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::{ContainerEngine, EngineProbe};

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
    probe_host_engines_with_env(&BTreeMap::new())
}

/// Probe locally available upstream OCI engines using caller-supplied environment overrides.
#[must_use]
pub fn probe_host_engines_with_env(env_vars: &BTreeMap<String, String>) -> EngineProbe {
    let podman_available = probe_engine_command(ContainerEngine::Podman, "--version", env_vars);
    let docker_daemon_reachable = probe_engine_command(ContainerEngine::Docker, "info", env_vars);
    EngineProbe {
        podman_available,
        docker_daemon_reachable,
    }
}

fn probe_engine_command(
    engine: ContainerEngine,
    subcommand: &str,
    env_vars: &BTreeMap<String, String>,
) -> bool {
    let prog = resolve_engine_prog(engine, env_vars);
    let mut cmd = Command::new(prog);
    cmd.arg(subcommand)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    apply_env_map(&mut cmd, env_vars);
    cmd.status().is_ok_and(|st| st.success())
}

/// Check whether `image_ref` is already present in `engine`'s local store.
///
/// # Errors
/// Returns an error if executing the engine CLI fails (`NotFound` / permission error).
pub fn check_oci_image_present(
    engine: ContainerEngine,
    image_ref: &str,
    env_vars: &BTreeMap<String, String>,
) -> Result<bool, String> {
    let prog = resolve_engine_prog(engine, env_vars);
    let mut cmd = Command::new(&prog);
    match engine {
        ContainerEngine::Podman => {
            cmd.args(["image", "exists", image_ref]);
        }
        ContainerEngine::Docker => {
            cmd.args(["image", "inspect", image_ref]);
        }
    }
    apply_env_map(&mut cmd, env_vars);
    let status = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("spawn `{}` failed: {e}", prog.display()))?;
    Ok(status.success())
}

/// Ensure `image_ref` exists locally, pulling via `<engine> pull` with streamed `stderr` progress if missing.
///
/// Returns `Ok(true)` when the image had to be pulled, or `Ok(false)` when already cached locally.
///
/// # Errors
/// Returns an actionable error string when checking or pulling the OCI image fails.
pub fn ensure_oci_image_present(
    engine: ContainerEngine,
    image_ref: &str,
    env_vars: &BTreeMap<String, String>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<bool, String> {
    if check_oci_image_present(engine, image_ref, env_vars)? {
        return Ok(false);
    }
    on_progress(&format!(
        "Pulling xsim runtime image {image_ref} via {}...",
        engine.as_str()
    ));
    let prog = resolve_engine_prog(engine, env_vars);
    let mut cmd = Command::new(&prog);
    cmd.args(["pull", image_ref])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    apply_env_map(&mut cmd, env_vars);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn `{} pull` failed: {e}", prog.display()))?;
    let mut err_tail = Vec::new();
    if let Some(err_pipe) = child.stderr.take() {
        for line in BufReader::new(err_pipe).lines().map_while(Result::ok) {
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                on_progress(trimmed);
                if err_tail.len() >= 12 {
                    err_tail.remove(0);
                }
                err_tail.push(trimmed.to_owned());
            }
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("wait `{} pull` failed: {e}", prog.display()))?;
    if status.success() {
        return Ok(true);
    }
    let detail = if err_tail.is_empty() {
        format!("exit code {:?}", status.code())
    } else {
        err_tail.join(" | ")
    };
    Err(format!(
        "pull xsim runtime image `{image_ref}` via `{}` failed: {detail}",
        engine.as_str()
    ))
}

fn resolve_engine_prog(engine: ContainerEngine, env_vars: &BTreeMap<String, String>) -> PathBuf {
    if let Some(path_str) = env_vars.get("PATH") {
        for dir in std::env::split_paths(path_str) {
            let cand = dir.join(engine.as_str());
            if let Ok(meta) = fs::metadata(&cand)
                && meta.is_file()
                && (meta.permissions().mode() & 0o111) != 0
            {
                return cand;
            }
        }
    }
    PathBuf::from(engine.as_str())
}

fn apply_env_map(cmd: &mut Command, env_vars: &BTreeMap<String, String>) {
    if env_vars.is_empty() {
        return;
    }
    for (k, v) in env_vars {
        cmd.env(k, v);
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

    #[test]
    fn ensure_oci_image_present_checks_exists_and_streams_pull_progress() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = PathBuf::from(format!("/tmp/xrt-pull-{}-{nanos}", std::process::id()));
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let stamp = root.join("pulled.flag");
        let podman = bin.join("podman");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"image\" ] && [ \"$2\" = \"exists\" ]; then\n  [ -f \"{}\" ] && exit 0 || exit 1\nfi\nif [ \"$1\" = \"pull\" ]; then\n  echo \"Fetching blobs for $2\" >&2\n  : > \"{}\"\n  exit 0\nfi\nexit 1\n",
            stamp.display(),
            stamp.display()
        );
        fs::write(&podman, script).unwrap();
        fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();

        let env = BTreeMap::from([("PATH".to_owned(), bin.display().to_string())]);
        let mut lines = Vec::new();
        let pulled = ensure_oci_image_present(
            ContainerEngine::Podman,
            "ghcr.io/stackflip/xsim-runtime@sha256:00",
            &env,
            &mut |l| lines.push(l.to_owned()),
        )
        .unwrap();
        assert!(pulled);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Pulling xsim runtime image"))
        );
        assert!(lines.iter().any(|l| l.contains("Fetching blobs")));

        let mut cached_lines = Vec::new();
        let pulled_again = ensure_oci_image_present(
            ContainerEngine::Podman,
            "ghcr.io/stackflip/xsim-runtime@sha256:00",
            &env,
            &mut |l| cached_lines.push(l.to_owned()),
        )
        .unwrap();
        assert!(!pulled_again);
        assert_eq!(cached_lines, Vec::<String>::new());
        assert!(fs::remove_dir_all(&root).is_ok());
    }
}
