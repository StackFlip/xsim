//! Keep the on-disk `IconServices` generation across non-root Docker boots.
//! The service checks the generation directory's owner before reusing it.
//! Only that directory needs UID 240. Its contents stay host-owned.
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use rustix::fs::{self as at, AtFlags, Mode, OFlags, RenameFlags};

const ICON_UID: u32 = 240;
const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Called under the device lock, before launching the guest. A missing cache
/// or an unavailable local image is harmless. `IconServices` can rebuild it.
pub(crate) fn prepare_docker(
    engine: xsim_runtime::ContainerEngine,
    data: &Path,
    image: &str,
    on_progress: &mut dyn FnMut(&str),
) {
    if engine == xsim_runtime::ContainerEngine::Docker
        && let Err(error) = prepare(data, image)
    {
        on_progress(&format!("Icon cache preparation skipped ({error})"));
    }
}

fn prepare(data: &Path, image: &str) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    if uid == 0 || gid == 0 || uid == ICON_UID {
        return Ok(());
    }
    let path = data
        .join(crate::template::ICON_CACHES)
        .join("com.apple.IconsCache");
    let root = match crate::io_cmd::open_path(&path, DIRECTORY) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if root.metadata()?.uid() != uid {
        return Ok(());
    }
    for entry in fs::read_dir(&path)?.take(32) {
        let entry = entry?;
        let name = entry.file_name();
        let bytes = name.as_encoded_bytes();
        if bytes.len() != 36
            || !bytes.iter().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    *b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
            || !entry.file_type()?.is_dir()
            || entry.metadata()?.uid() != uid
            || !entry
                .path()
                .join("__cache_info__")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        {
            continue;
        }
        // Keep the foreign numeric UID below a private host-owned parent.
        root.set_permissions(fs::Permissions::from_mode(0o700))?;
        // Bound this optimization to one helper invocation per boot.
        return repair(&entry.path(), ICON_UID, gid, |scratch| {
            let status = crate::session::bounded_output(
                &mut helper(scratch, image, gid)?,
                Duration::from_secs(5),
            )
            .map_err(io::Error::other)?
            .status;
            if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!("mkdir exited with {status}")))
            }
        });
    }
    Ok(())
}

/// Expose only a fresh empty directory, never the device data or icon files.
fn helper(scratch: &Path, image: &str, gid: u32) -> io::Result<Command> {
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
        let cmd = helper(Path::new("/private/out"), "runtime", 1001).unwrap();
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
        assert!(helper(Path::new("/private/a,b"), "runtime", 1001).is_err());
        assert!(helper(Path::new("/private/out"), "--help", 1001).is_err());
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated test directory")]
    fn missing_and_incomplete_generations_skip_docker() {
        let root = std::env::temp_dir().join(crate::store::generate_uuid_v4_upper().unwrap());
        // An empty image would fail helper construction if reached.
        prepare(&root, "").unwrap();
        let cache = root
            .join(crate::template::ICON_CACHES)
            .join("com.apple.IconsCache");
        let src = cache.join(crate::store::generate_uuid_v4_upper().unwrap());
        fs::create_dir_all(&src).unwrap();
        let marker = cache.join("other/__cache_info__");
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, b"original").unwrap();
        symlink(&marker, src.join("__cache_info__")).unwrap();
        prepare(&root, "").unwrap();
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
