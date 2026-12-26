//! Take over device files that Preview 3 left to the container's root user.
//!
//! Preview 3 ran Podman simulators as root of the container, now they run as the host user. That
//! user cannot open a device Preview 3 has used, so its files change owner before the next boot.
//! This also covers a device that went back to Preview 3 and returned.
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use xsim_runtime::ContainerEngine;

use crate::store::DeviceLayout;

/// Owners Preview 3 left behind, as `podman unshare` numbers them (the host user is 0 there): root
/// of its containers, and the owner it gave to apps installed into a folder of that root.
const OLD_OWNERS: [&str; 2] = ["1", "1000"];
const TIMEOUT: Duration = Duration::from_secs(300);

/// Called under the device lock, before anything in the session folder is replaced.
///
/// # Errors
/// Returns an error when the session cannot be read or its files cannot change owner.
pub(crate) fn take_over(
    layout: &DeviceLayout,
    engine: ContainerEngine,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let uid = rustix::process::geteuid().as_raw();
    if engine != ContainerEngine::Podman || uid == 0 || !has_foreign_files(layout, uid)? {
        return Ok(());
    }
    on_progress("  [host] Taking over the device files of an older xsim...");
    let out = crate::session::bounded_output(&mut command(&layout.session_dir), TIMEOUT)
        .map_err(|e| failure(&layout.session_dir, &e))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(failure(&layout.session_dir, stderr.trim()))
}

fn failure(session: &Path, reason: &str) -> String {
    format!(
        "cannot take over the files an older xsim left in `{}`: {reason}",
        session.display()
    )
}

/// Every boot writes to these two folders, so they show who ran the last one without a full walk.
fn has_foreign_files(layout: &DeviceLayout, uid: u32) -> Result<bool, String> {
    for dir in [&layout.session_dir, &layout.logs_dir] {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read `{}`: {e}", dir.display())),
        };
        for entry in entries {
            let owner = entry
                .and_then(|entry| fs::symlink_metadata(entry.path()))
                .map_err(|e| format!("read an entry of `{}`: {e}", dir.display()))?
                .uid();
            if owner != uid {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Other owners stay: `IconServices` reuses its cache only when its own user owns it.
fn command(session: &Path) -> Command {
    let mut command = Command::new("podman");
    command
        .args(["unshare", "find"])
        .arg(session)
        .args([
            "-xdev",
            "(",
            "-user",
            OLD_OWNERS[0],
            "-o",
            "-user",
            OLD_OWNERS[1],
            ")",
        ])
        .args(["-exec", "chown", "-h", "0:0", "{}", "+"]);
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn layout(name: &str) -> (PathBuf, DeviceLayout) {
        let root = PathBuf::from(format!(
            "/tmp/xsim-ownership-{name}-{}",
            crate::session::now_nanos()
        ));
        let paths = xsim_core::env::XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        let layout = crate::store::device_layout(&paths, "D");
        (root, layout)
    }

    #[test]
    fn only_files_of_another_user_need_a_takeover() -> Result<(), String> {
        let text = |e: std::io::Error| e.to_string();
        let (root, layout) = layout("owner");
        let own = rustix::process::geteuid().as_raw();
        let other = own.wrapping_add(1);
        assert!(!has_foreign_files(&layout, other)?, "a new device is empty");
        fs::create_dir_all(&layout.session_dir).map_err(text)?;
        assert!(!has_foreign_files(&layout, other)?);
        // A dangling link has an owner too, and is never followed.
        std::os::unix::fs::symlink("missing", layout.session_dir.join("link")).map_err(text)?;
        assert!(has_foreign_files(&layout, other)?);
        assert!(!has_foreign_files(&layout, own)?);
        fs::remove_dir_all(root).map_err(text)
    }

    #[test]
    fn foreign_service_logs_alone_need_a_takeover() -> Result<(), String> {
        let text = |e: std::io::Error| e.to_string();
        let (root, mut layout) = layout("logs");
        layout.session_dir = root.join("empty");
        fs::create_dir_all(&layout.session_dir).map_err(text)?;
        fs::create_dir_all(&layout.logs_dir).map_err(text)?;
        fs::write(layout.logs_dir.join("service.log"), "").map_err(text)?;
        let own = rustix::process::geteuid().as_raw();
        assert!(has_foreign_files(&layout, own.wrapping_add(1))?);
        assert!(!has_foreign_files(&layout, own)?);
        fs::remove_dir_all(root).map_err(text)
    }

    #[test]
    fn docker_devices_keep_their_owners() -> Result<(), String> {
        let (_, layout) = layout("docker");
        let mut messages = 0;
        take_over(&layout, ContainerEngine::Docker, &mut |_| messages += 1)?;
        assert_eq!(messages, 0);
        Ok(())
    }

    #[test]
    fn takeover_changes_old_owners_only_and_follows_no_links() {
        let command = command(Path::new("/s"));
        let args: Vec<_> = command.get_args().filter_map(|a| a.to_str()).collect();
        assert_eq!(
            args.join(" "),
            "unshare find /s -xdev ( -user 1 -o -user 1000 ) -exec chown -h 0:0 {} +"
        );
    }
}
