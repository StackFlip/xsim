//! Symlink-confined host filesystem operations inside guest-writable device directories.
//!
//! Because a running simulator container has read-write access to its own `session/device/data`
//! bind mount, host-side `simctl` commands must never follow symlinks planted inside that tree
//! when creating directories, staging files, or removing app bundles.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

fn relative_confined_components(root: &Path, target: &Path) -> Result<Vec<PathBuf>, String> {
    let rel = target.strip_prefix(root).map_err(|_| {
        format!(
            "refusing host operation outside confined root `{}`: `{}`",
            root.display(),
            target.display()
        )
    })?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => parts.push(PathBuf::from(seg)),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "refusing non-normalized path `{}` inside `{}`",
                    target.display(),
                    root.display()
                ));
            }
        }
    }
    Ok(parts)
}

fn check_not_symlink(path: &Path, root: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to traverse symlink `{}` inside `{}`",
                    path.display(),
                    root.display()
                ));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("lstat `{}` failed: {err}", path.display())),
    }
}

/// Fail closed if `target` is outside `root` or if `root` or any existing component from `root`
/// to `target` (inclusive) is a symbolic link.
///
/// # Errors
/// Returns an error string when `target` escapes `root`, traverses a symlink, or cannot be
/// inspected.
pub(crate) fn reject_symlink_ancestors(root: &Path, target: &Path) -> Result<(), String> {
    let parts = relative_confined_components(root, target)?;
    let _ = check_not_symlink(root, root)?;
    let mut cur = root.to_path_buf();
    for seg in parts {
        cur.push(seg);
        if check_not_symlink(&cur, root)?.is_none() {
            break;
        }
    }
    Ok(())
}

/// Return `Ok(true)` if `target` exists inside `root` as a real directory with zero symlink
/// ancestors, `Ok(false)` if any component is absent, or `Err` on symlink traversal or I/O failure.
///
/// # Errors
/// Returns an error string if `target` escapes `root`, traverses a symlink, or is not a directory.
pub(crate) fn ensure_confined_dir_exists(root: &Path, target: &Path) -> Result<bool, String> {
    let parts = relative_confined_components(root, target)?;
    let Some(root_meta) = check_not_symlink(root, root)? else {
        return Ok(false);
    };
    if !root_meta.is_dir() {
        return Err(format!(
            "confined root `{}` is not a directory",
            root.display()
        ));
    }
    let mut cur = root.to_path_buf();
    for seg in parts {
        cur.push(seg);
        let Some(meta) = check_not_symlink(&cur, root)? else {
            return Ok(false);
        };
        if !meta.is_dir() {
            return Err(format!(
                "expected directory at `{}` inside `{}`",
                cur.display(),
                root.display()
            ));
        }
    }
    Ok(true)
}

/// Create `target` and any missing parent directories under `root`, refusing to traverse any
/// symbolic link at `root` or any intermediate component.
///
/// # Errors
/// Returns an error string if `target` escapes `root`, hits a symlink or non-directory, or
/// directory creation fails.
pub(crate) fn create_dir_all_confined(root: &Path, target: &Path) -> Result<(), String> {
    let parts = relative_confined_components(root, target)?;
    if let Some(root_meta) = check_not_symlink(root, root)? {
        if !root_meta.is_dir() {
            return Err(format!(
                "confined root `{}` is not a directory",
                root.display()
            ));
        }
    } else {
        fs::create_dir_all(root)
            .map_err(|e| format!("create_dir_all `{}` failed: {e}", root.display()))?;
    }
    let mut cur = root.to_path_buf();
    for seg in parts {
        cur.push(seg);
        match check_not_symlink(&cur, root)? {
            Some(meta) if meta.is_dir() => {}
            Some(_) => {
                return Err(format!(
                    "refusing to overwrite non-directory `{}` inside `{}`",
                    cur.display(),
                    root.display()
                ));
            }
            None => match fs::create_dir(&cur) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let Some(meta) = check_not_symlink(&cur, root)? else {
                        return Err(format!("directory `{}` vanished", cur.display()));
                    };
                    if !meta.is_dir() {
                        return Err(format!(
                            "refusing non-directory `{}` inside `{}`",
                            cur.display(),
                            root.display()
                        ));
                    }
                }
                Err(err) => {
                    return Err(format!("create_dir `{}` failed: {err}", cur.display()));
                }
            },
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fresh_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(format!("/tmp/xsim-safe-path-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn refuses_symlink_directory_swap_during_create_and_check() {
        let root = fresh_dir("swap");
        let outside = fresh_dir("outside");
        let containers = root.join("Containers/Bundle");
        fs::create_dir_all(&containers).unwrap();
        symlink(&outside, containers.join("Application")).unwrap();

        let target = root.join("Containers/Bundle/Application/UUID-1");
        let err = create_dir_all_confined(&root, &target).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(!outside.join("UUID-1").exists());
        assert!(ensure_confined_dir_exists(&root, &containers.join("Application")).is_err());

        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn refuses_escape_via_parent_components_or_unrelated_path() {
        let root = fresh_dir("escape");
        assert!(reject_symlink_ancestors(&root, &root.join("../outside")).is_err());
        assert!(reject_symlink_ancestors(&root, Path::new("/tmp/other")).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn creates_nested_real_directories_when_clean() {
        let root = fresh_dir("clean");
        let target = root.join("Containers/Bundle/Application/UUID-1");
        create_dir_all_confined(&root, &target).unwrap();
        assert!(ensure_confined_dir_exists(&root, &target).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }
}
