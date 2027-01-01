//! Keep the on-disk `IconServices` generation across boots: drawn icons and compiled shaders.
//! The service checks the generation directory's owner before reusing it. With another owner it
//! deletes all of it and starts again. Only that directory needs UID 240 of the container. Its
//! contents stay host-owned.
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rustix::fs::{self as at, AtFlags, Mode, OFlags, RenameFlags};
use xsim_runtime::ContainerEngine;

const ICON_UID: u32 = 240;
/// The same user as `podman unshare` numbers it. The host user is 0 there, and `--userns=keep-id`
/// moves the container's users below 1000 up by one.
const PODMAN_ICON_UID: u32 = ICON_UID + 1;
const TIMEOUT: Duration = Duration::from_secs(5);
const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Called under the device lock, before launching the guest. A missing cache
/// or an unavailable local image is harmless. `IconServices` can rebuild it.
pub(crate) fn prepare(
    engine: ContainerEngine,
    data: &Path,
    image: &str,
    on_progress: &mut dyn FnMut(&str),
) {
    if let Err(error) = hand_over(engine, data, image) {
        on_progress(&format!("Icon cache preparation skipped ({error})"));
    }
}

fn hand_over(engine: ContainerEngine, data: &Path, image: &str) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    if uid == 0 || gid == 0 || uid == ICON_UID {
        return Ok(());
    }
    let Some(generation) = host_owned_generation(data, uid)? else {
        return Ok(());
    };
    // Bound this optimization to one helper invocation per boot.
    match engine {
        ContainerEngine::Podman => {
            // The last step that the host user may do. Its group keeps the access.
            fs::set_permissions(&generation, fs::Permissions::from_mode(0o770))?;
            run(&mut podman_helper(&generation))
        }
        ContainerEngine::Docker => repair(&generation, ICON_UID, gid, |scratch| {
            run(&mut docker_helper(scratch, image, gid)?)
        }),
    }
}

fn run(command: &mut Command) -> io::Result<()> {
    let out = crate::session::bounded_output(command, TIMEOUT).map_err(io::Error::other)?;
    if out.status.success() {
        return Ok(());
    }
    let program = command.get_program().to_string_lossy();
    Err(io::Error::other(format!(
        "{program} exited with {}",
        out.status
    )))
}

/// The generation that `IconServices` would throw away, because the host user owns it.
fn host_owned_generation(data: &Path, uid: u32) -> io::Result<Option<PathBuf>> {
    let path = data
        .join(crate::template::ICON_CACHES)
        .join("com.apple.IconsCache");
    let root = match crate::io_cmd::open_path(&path, DIRECTORY) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if root.metadata()?.uid() != uid {
        return Ok(None);
    }
    for entry in fs::read_dir(&path)?.take(32) {
        let entry = entry?;
        if is_uuid(entry.file_name().as_encoded_bytes())
            && entry.file_type()?.is_dir()
            && entry.metadata()?.uid() == uid
            && entry
                .path()
                .join("__cache_info__")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        {
            // Keep the foreign numeric UID below a private host-owned parent.
            root.set_permissions(fs::Permissions::from_mode(0o700))?;
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

fn is_uuid(name: &[u8]) -> bool {
    name.len() == 36
        && name.iter().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// Only the directory itself changes owner, and a link is never followed.
fn podman_helper(generation: &Path) -> Command {
    let mut command = Command::new("podman");
    command
        .args(["unshare", "chown", "-h", &PODMAN_ICON_UID.to_string(), "--"])
        .arg(generation);
    command
}

/// Expose only a fresh empty directory, never the device data or icon files.
fn docker_helper(scratch: &Path, image: &str, gid: u32) -> io::Result<Command> {
    let path = scratch
        .to_str()
        .ok_or_else(|| io::Error::other("non-UTF8 scratch path"))?;
    if !scratch.is_absolute()
        || path.contains([',', '"', '\n', '\r'])
        || image.is_empty()
        || image.starts_with('-')
    {
        return Err(io::Error::other("invalid cache mount or image"));
    }
    let mut command = Command::new("docker");
    command.args([
        "run",
        "--rm",
        "--pull=never",
        "--read-only",
        "--network",
        "none",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--user",
        &format!("{ICON_UID}:{gid}"),
        "--mount",
        &format!("type=bind,src={path},dst=/out"),
        "--entrypoint",
        "/bin/mkdir",
        image,
        "-m",
        "0770",
        "/out/owned",
    ]);
    Ok(command)
}

fn repair(
    src: &Path,
    uid: u32,
    gid: u32,
    create: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let source = crate::io_cmd::open_path(src, DIRECTORY)?;
    let name = src
        .file_name()
        .ok_or_else(|| io::Error::other("missing generation"))?;
    let parent = src
        .parent()
        .ok_or_else(|| io::Error::other("missing cache"))?;
    let cache = crate::io_cmd::open_path(parent, DIRECTORY)?;
    let id = crate::store::generate_uuid_v4_upper().map_err(io::Error::other)?;
    let scratch = parent.join(format!(".xsim-icons-{id}"));
    fs::create_dir(&scratch)?;
    let result = (|| {
        fs::set_permissions(&scratch, fs::Permissions::from_mode(0o770))?;
        create(&scratch)?;
        let stage = crate::io_cmd::open_path(&scratch, DIRECTORY)?;
        let target = File::from(at::openat(&stage, "owned", DIRECTORY, Mode::empty())?);
        let meta = target.metadata()?;
        if meta.uid() != uid || meta.gid() != gid || meta.mode() & 0o7777 != 0o770 {
            return Err(io::Error::other(
                "unexpected IconServices directory ownership or mode",
            ));
        }
        link_files(&source, &target, true)?;
        let current = at::statat(&cache, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if current.st_ino != source.metadata()?.ino() {
            return Err(io::Error::other("icon cache changed during staging"));
        }
        at::renameat_with(&stage, "owned", &cache, name, RenameFlags::EXCHANGE)?;
        Ok(())
    })();
    // Before exchange scratch holds the incomplete links. After exchange
    // it holds the old directory, whose files still have their new links.
    let cleanup = fs::remove_dir_all(&scratch);
    result.and(cleanup)
}

/// Pin both directories. The only nested directory in the generation is
/// the Metal cache. Leave unknown layouts, links and special files alone.
fn link_files(src: &File, dst: &File, allow_metal: bool) -> io::Result<()> {
    for (i, entry) in at::Dir::read_from(src)?.enumerate() {
        if i >= 8192 {
            return Err(io::Error::other("oversized icon cache"));
        }
        let entry = entry?;
        let name = entry.file_name();
        match name.to_bytes() {
            b"." | b".." => {}
            b"__METAL_CACHE__" if allow_metal => {
                let metal = File::from(at::openat(src, name, DIRECTORY, Mode::empty())?);
                at::mkdirat(dst, name, Mode::RWXU)?;
                let new = File::from(at::openat(dst, name, DIRECTORY, Mode::empty())?);
                link_files(&metal, &new, false)?;
            }
            _ if entry.file_type() == at::FileType::RegularFile => {
                at::linkat(src, name, dst, name, AtFlags::empty())?;
            }
            _ => return Err(io::Error::other("unexpected icon cache entry")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn helper_only_mounts_empty_scratch_as_unprivileged_user() {
        let cmd = docker_helper(Path::new("/private/out"), "runtime", 1001).unwrap();
        let args: Vec<_> = cmd.get_args().map(|v| v.to_str().unwrap()).collect();
        for pair in [
            ["--user", "240:1001"],
            ["--network", "none"],
            ["--cap-drop", "ALL"],
            ["--security-opt", "no-new-privileges"],
            ["--entrypoint", "/bin/mkdir"],
        ] {
            assert!(args.windows(2).any(|w| w == pair));
        }
        assert!(args.contains(&"--read-only") && args.contains(&"--pull=never"));
        assert!(docker_helper(Path::new("/private/a,b"), "runtime", 1001).is_err());
        assert!(docker_helper(Path::new("/private/out"), "--help", 1001).is_err());
    }

    #[test]
    fn podman_changes_one_directory_and_follows_no_link() {
        let command = podman_helper(Path::new("/-c"));
        let args: Vec<_> = command.get_args().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(args.join(" "), "unshare chown -h 241 -- /-c");
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated test directory")]
    fn only_a_complete_generation_of_the_host_user_changes_owner() {
        let root = std::env::temp_dir().join(crate::store::generate_uuid_v4_upper().unwrap());
        let cache = root
            .join(crate::template::ICON_CACHES)
            .join("com.apple.IconsCache");
        let generation = cache.join(crate::store::generate_uuid_v4_upper().unwrap());
        fs::create_dir_all(&generation).unwrap();
        let own = rustix::process::geteuid().as_raw();
        assert_eq!(host_owned_generation(&root, own).unwrap(), None);
        fs::write(generation.join("__cache_info__"), b"info").unwrap();
        // The second boot finds the service's own directory and leaves it alone.
        let other = own.wrapping_add(1);
        assert_eq!(host_owned_generation(&root, other).unwrap(), None);
        let found = host_owned_generation(&root, own).unwrap();
        assert_eq!(found.as_deref(), Some(generation.as_path()));
        let mode = cache.metadata().unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated test directory")]
    fn missing_and_incomplete_generations_need_no_helper() {
        let root = std::env::temp_dir().join(crate::store::generate_uuid_v4_upper().unwrap());
        // An empty image would fail helper construction if reached.
        let untouched = || {
            for engine in [ContainerEngine::Docker, ContainerEngine::Podman] {
                hand_over(engine, &root, "").unwrap();
            }
        };
        untouched();
        let cache = root
            .join(crate::template::ICON_CACHES)
            .join("com.apple.IconsCache");
        let src = cache.join(crate::store::generate_uuid_v4_upper().unwrap());
        fs::create_dir_all(&src).unwrap();
        let marker = cache.join("other/__cache_info__");
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, b"original").unwrap();
        symlink(&marker, src.join("__cache_info__")).unwrap();
        untouched();
        assert_eq!(cache.read_dir().unwrap().count(), 2);
        assert_eq!(fs::read(&marker).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated test directory")]
    fn exchange_preserves_icon_files_and_rejects_unsafe_inputs() {
        let root = std::env::temp_dir().join(crate::store::generate_uuid_v4_upper().unwrap());
        let cache = root.join("cache");
        let src = cache.join(crate::store::generate_uuid_v4_upper().unwrap());
        fs::create_dir_all(src.join("__METAL_CACHE__")).unwrap();
        let tag = src.join("__cache_info__");
        fs::write(&tag, b"original").unwrap();
        let obj = src.join("__METAL_CACHE__/functions.data");
        fs::write(&obj, b"metal").unwrap();
        let ino = |p: &Path| p.metadata().unwrap().ino();
        let initial = (ino(&src), ino(&tag), ino(&obj));
        let uid = src.metadata().unwrap().uid();
        let gid = src.metadata().unwrap().gid();
        let mkdir = |p: &Path| {
            fs::create_dir(p.join("owned"))?;
            fs::set_permissions(p.join("owned"), fs::Permissions::from_mode(0o770))
        };
        symlink(&src, root.join("link")).unwrap();
        assert!(repair(&root.join("link"), uid, gid, mkdir).is_err());
        assert!(repair(&src, uid, gid, |_| Err(io::Error::other("offline"))).is_err());
        assert!(repair(&src, uid.wrapping_add(1), gid, mkdir).is_err());
        symlink(&tag, src.join("link")).unwrap();
        assert!(repair(&src, uid, gid, mkdir).is_err());
        fs::remove_file(src.join("link")).unwrap();
        assert_eq!((ino(&src), ino(&tag), ino(&obj)), initial);
        repair(&src, uid, gid, mkdir).unwrap();
        assert_ne!(ino(&src), initial.0);
        assert_eq!((ino(&tag), ino(&obj)), (initial.1, initial.2));
        assert_eq!(tag.metadata().unwrap().nlink(), 1);
        assert_eq!(cache.read_dir().unwrap().count(), 1);
        assert_eq!(fs::read(&tag).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }
}
