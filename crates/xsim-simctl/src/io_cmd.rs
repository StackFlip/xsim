//! Descriptor-relative file handling for simulator imports and visual reports.
use std::ffi::{CStr, OsStr};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rustix::fs::{self, AtFlags, CWD, Mode, OFlags, RenameFlags, ResolveFlags};
use xsim_runtime::ContainerEngine;

use crate::execute::{
    SimctlContext, SimctlOutcome, app_mutation_guard, resolve_device_and_session,
};
use crate::session::{SessionState, bounded_output};
use crate::store::device_layout;

pub(crate) fn open_path(path: &Path, flags: OFlags) -> io::Result<File> {
    Ok(fs::openat2(
        CWD,
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

/// Pin the parent before creating a private sibling, then publish one complete file.
pub(crate) fn publish(
    dir: &File,
    name: &OsStr,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let flags = match fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if fs::FileType::from_raw_mode(stat.st_mode) == fs::FileType::RegularFile => {
            RenameFlags::empty()
        }
        Ok(_) => return Err(io::Error::other("output must be a regular file")),
        Err(rustix::io::Errno::NOENT) => RenameFlags::NOREPLACE,
        Err(err) => return Err(err.into()),
    };
    publish_with_flags(dir, name, flags, write)
}

fn publish_with_flags(
    dir: &File,
    name: &OsStr,
    flags: RenameFlags,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let id = crate::store::generate_uuid_v4_upper().map_err(io::Error::other)?;
    let tmp = format!(".xsim-{id}");
    let mut file = File::from(fs::openat(
        dir,
        &tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = write(&mut file).and_then(|()| {
        file.sync_all()?;
        Ok(fs::renameat_with(dir, &tmp, dir, name, flags)?)
    });
    if result.is_err() {
        fs::unlinkat(dir, &tmp, AtFlags::empty()).ok();
    }
    result
}

const LOCAL_STORAGE: &str = "group.com.apple.FileProvider.LocalStorage";
const METADATA: &str = ".com.apple.mobile_container_manager.metadata.plist";
const MAX_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_DOCUMENT_BYTES: u64 = 512 * 1024 * 1024;
const COPY_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn add_files(ctx: &SimctlContext, selector: &str, paths: &[PathBuf]) -> SimctlOutcome {
    let (dev, _, state, _) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    if state == SessionState::Standby {
        return SimctlOutcome::err(crate::EXIT_INVALID_STATE, "Cannot add documents in Standby");
    }
    if dev.udid.is_empty() || !dev.udid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return SimctlOutcome::err(crate::EXIT_INVALID_DEVICE, "Invalid device identifier");
    }
    let _guard = match app_mutation_guard(ctx, &dev, state) {
        Ok(lock) => lock,
        Err(err) => return err,
    };
    let data = device_layout(&ctx.paths, &dev.udid).data_dir;
    match copy_documents_with_limit(&data, paths, ctx.engine, MAX_DOCUMENT_BYTES) {
        Ok(()) => SimctlOutcome::ok_text(String::new()),
        Err(err) => SimctlOutcome::err(1, format!("simctl io addfile: {err}")),
    }
}

/// Discover the registered container. Never invent a group UUID on an unseeded device.
fn storage_group(data: &Path) -> io::Result<(PathBuf, File)> {
    if std::fs::symlink_metadata(data)?.file_type().is_symlink() {
        return Err(io::Error::other("device data path is a symlink"));
    }
    let canonical_data = data.canonicalize()?;
    let mut root = open_path(&canonical_data, OFlags::DIRECTORY | OFlags::RDONLY)?;
    for segment in ["Containers", "Shared", "AppGroup"] {
        root = File::from(fs::openat(
            &root,
            segment,
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
    }
    let groups = canonical_data.join("Containers/Shared/AppGroup");
    let mut found = None;
    for entry in fs::Dir::read_from(&root)? {
        let entry = entry?;
        if !matches!(
            entry.file_type(),
            fs::FileType::Directory | fs::FileType::Unknown
        ) || matches!(entry.file_name().to_bytes(), b"." | b"..")
        {
            continue;
        }
        let Some(dir) = open_local_storage_group(&root, entry.file_name())? else {
            continue;
        };
        if found.is_some() {
            return Err(io::Error::other("ambiguous Files container"));
        }
        let name = entry.file_name().to_str().map_err(io::Error::other)?;
        found = Some((groups.join(name), dir));
    }
    found.ok_or_else(|| {
        io::Error::other("Files local storage unavailable. Boot the device and open Files first.")
    })
}

fn open_local_storage_group(root: &File, name: &CStr) -> io::Result<Option<File>> {
    let dir = match fs::openat(
        root,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(
            rustix::io::Errno::NOTDIR
            | rustix::io::Errno::LOOP
            | rustix::io::Errno::ACCESS
            | rustix::io::Errno::NOENT,
        ) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let meta = match fs::openat(
        &dir,
        METADATA,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(
            rustix::io::Errno::NOENT
            | rustix::io::Errno::LOOP
            | rustix::io::Errno::ACCESS
            | rustix::io::Errno::NOTDIR,
        ) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let info = meta.metadata()?;
    if !info.is_file() || info.len() > MAX_METADATA_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    meta.take(MAX_METADATA_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        return Ok(None);
    }
    let Ok(plist::Value::Dictionary(dict)) = plist::Value::from_reader(io::Cursor::new(&bytes))
    else {
        return Ok(None);
    };
    Ok((dict
        .get("MCMMetadataIdentifier")
        .and_then(plist::Value::as_string)
        == Some(LOCAL_STORAGE))
    .then_some(dir))
}

fn reopen(path: &Path, flags: OFlags, dev: u64, ino: u64) -> io::Result<File> {
    let file = open_path(path, flags | OFlags::NONBLOCK)?;
    let meta = file.metadata()?;
    if (meta.dev(), meta.ino()) != (dev, ino) {
        return Err(io::Error::other(
            "document or container changed during import",
        ));
    }
    Ok(file)
}

/// Reopen both paths inside Podman's user namespace, matching the host's pinned descriptors.
///
/// # Errors
/// Rejects malformed arguments, changed identities and failed imports.
pub fn import_mapped_document(args: &[String]) -> io::Result<()> {
    let [group, dev, ino, path, file_dev, file_ino, limit] = args else {
        return Err(io::Error::other("invalid document arguments"));
    };
    let number = |s: &str| s.parse::<u64>().map_err(io::Error::other);
    let dir = reopen(
        Path::new(group),
        OFlags::RDONLY | OFlags::DIRECTORY,
        number(dev)?,
        number(ino)?,
    )?;
    let path = Path::new(path);
    let source = reopen(path, OFlags::RDONLY, number(file_dev)?, number(file_ino)?)?;
    copy_document(&dir, source, path, number(limit)?.min(MAX_DOCUMENT_BYTES))
}

fn match_owner(file: &File, owner: &std::fs::Metadata) -> io::Result<()> {
    let meta = file.metadata()?;
    if (meta.uid(), meta.gid()) != (owner.uid(), owner.gid()) {
        fs::fchown(
            file,
            Some(fs::Uid::from_raw(owner.uid())),
            Some(fs::Gid::from_raw(owner.gid())),
        )?;
    }
    Ok(())
}

fn copy_document(dir: &File, mut source: File, path: &Path, limit: u64) -> io::Result<()> {
    const STORAGE: &str = "File Provider Storage";
    let info = source.metadata()?;
    if !info.is_file() || info.len() > limit {
        return Err(io::Error::other(
            "expected a regular document within size limit",
        ));
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing document name"))?;
    let owner = dir.metadata()?;
    let created = match fs::mkdirat(dir, STORAGE, Mode::from_raw_mode(0o755)) {
        Ok(()) => true,
        Err(rustix::io::Errno::EXIST) => false,
        Err(err) => return Err(err.into()),
    };
    let dest = File::from(fs::openat(
        dir,
        STORAGE,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if created {
        match_owner(&dest, &owner)?;
    }
    publish_with_flags(&dest, name, RenameFlags::NOREPLACE, |out| {
        let n = io::copy(&mut source.by_ref().take(info.len()), out)?;
        if n != info.len() || source.read(&mut [0])? != 0 {
            return Err(io::Error::other("document changed during import"));
        }
        match_owner(out, &owner)
    })
}

fn copy_documents_with_limit(
    data: &Path,
    paths: &[PathBuf],
    engine: ContainerEngine,
    max_bytes: u64,
) -> io::Result<()> {
    let (group, dir) = storage_group(data)?;
    let owner = dir.metadata()?;
    let needs_unshare = engine == ContainerEngine::Podman
        && (owner.uid() != rustix::process::getuid().as_raw()
            || owner.gid() != rustix::process::getgid().as_raw());
    let limit_arg = max_bytes.to_string();
    for path in paths {
        let file = open_path(path, OFlags::RDONLY | OFlags::NONBLOCK)?;
        let info = file.metadata()?;
        if !info.is_file() {
            return Err(io::Error::other("expected a regular document"));
        }
        if info.len() > max_bytes {
            return Err(io::Error::other("document exceeds size limit"));
        }
        if !needs_unshare {
            copy_document(&dir, file, path, max_bytes)?;
            continue;
        }
        let mut cmd = Command::new("podman");
        cmd.arg("unshare")
            .arg(std::env::current_exe()?)
            .args(["internal", "import-document"])
            .arg(&group)
            .arg(owner.dev().to_string())
            .arg(owner.ino().to_string())
            .arg(path)
            .arg(info.dev().to_string())
            .arg(info.ino().to_string())
            .arg(&limit_arg);
        let output = bounded_output(&mut cmd, COPY_TIMEOUT).map_err(io::Error::other)?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "{}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .last()
                    .unwrap_or("copy failed")
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn write_local_storage_plist(group_dir: &Path) {
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "MCMMetadataIdentifier".into(),
            plist::Value::String(LOCAL_STORAGE.to_owned()),
        );
        plist::Value::Dictionary(dict)
            .to_file_binary(group_dir.join(METADATA))
            .unwrap();
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated test directory")]
    fn addfile_handles_symlinked_ancestors_skips_inaccessible_groups_and_bounds_size() {
        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }
        let base = std::env::temp_dir().join(format!(
            "xsim-io-cmd-{}",
            crate::store::generate_uuid_v4_upper().unwrap()
        ));
        std::fs::create_dir(&base).unwrap();
        let _guard = DirGuard(base.clone());
        let real_root = base.join("real");
        let linked_root = base.join("linked");
        let data = linked_root.join("device/data");
        std::fs::create_dir_all(real_root.join("device/data/Containers/Shared/AppGroup")).unwrap();
        symlink(&real_root, &linked_root).unwrap();

        let real_groups = real_root.join("device/data/Containers/Shared/AppGroup");
        let bad_link = real_groups.join("00-linked");
        let empty_dir = real_root.join("outside");
        std::fs::create_dir(&empty_dir).unwrap();
        symlink(&empty_dir, &bad_link).unwrap();

        let unreadable = real_groups.join("01-locked");
        std::fs::create_dir(&unreadable).unwrap();
        let local = real_groups.join("02-local");
        std::fs::create_dir(&local).unwrap();
        write_local_storage_plist(&local);

        let locked_by_permissions = rustix::process::getuid().as_raw() != 0;
        if locked_by_permissions {
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        }

        let small = base.join("small.txt");
        let big = base.join("big.txt");
        std::fs::write(&small, b"ok").unwrap();
        std::fs::write(&big, b"too-large").unwrap();

        let old = File::open(&small).unwrap();
        std::fs::remove_file(&small).unwrap();
        std::fs::write(&small, b"ok").unwrap();
        let info = old.metadata().unwrap();
        assert!(reopen(&small, OFlags::RDONLY, info.dev(), info.ino()).is_err());
        copy_documents_with_limit(&data, &[small], ContainerEngine::Podman, 4).unwrap();
        assert_eq!(
            std::fs::read(local.join("File Provider Storage/small.txt")).unwrap(),
            b"ok"
        );

        let err = copy_documents_with_limit(&data, &[big], ContainerEngine::Podman, 4).unwrap_err();
        assert!(err.to_string().contains("size limit"), "{err}");

        if locked_by_permissions {
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}
