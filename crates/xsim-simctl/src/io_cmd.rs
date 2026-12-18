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

// Podman maps the mobile user to a subordinate UID. Reopen the pinned paths
// inside its user namespace without following links, checking each inode
// against the host's open descriptor before creating any document.
const COPY_DOCUMENT: &str = r"
import os, pathlib, secrets, signal, sys
DIR = os.O_DIRECTORY | os.O_NOFOLLOW
CHUNK_BYTES = 64 * 1024
STORAGE = 'File Provider Storage'

def reopen(path, dev, ino, flags):
    parts = pathlib.Path(path)
    fd = os.open(parts.anchor or '.', DIR)
    for part in parts.parent.parts:
        if part == parts.anchor:
            continue
        parent = fd
        fd = os.open(part, DIR, dir_fd=parent)
        os.close(parent)
    target = os.open(parts.name, flags | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
    os.close(fd)
    info = os.fstat(target)
    if (info.st_dev, info.st_ino) != (int(dev), int(ino)):
        sys.exit('document or container changed during import')
    return target

signal.signal(signal.SIGTERM, lambda *_: sys.exit('copy timed out'))
group, dev, ino, source, source_dev, source_ino, max_bytes = sys.argv[1:]
limit = int(max_bytes)
root = reopen(group, dev, ino, DIR)
src = reopen(source, source_dev, source_ino, os.O_RDONLY)
owner = os.fstat(root)
try:
    os.mkdir(STORAGE, 0o755, dir_fd=root)
    created = True
except FileExistsError:
    created = False
dest = os.open(STORAGE, DIR, dir_fd=root)
if created:
    os.fchown(dest, owner.st_uid, owner.st_gid)
tmp = '.xsim-' + secrets.token_hex(16)
fd = os.open(tmp, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=dest)
try:
    with os.fdopen(src,'rb') as reader, os.fdopen(fd,'wb') as writer:
        remaining = os.fstat(src).st_size
        if remaining > limit:
            sys.exit('document exceeds size limit')
        copied = 0
        while remaining:
            chunk = reader.read(min(CHUNK_BYTES, remaining))
            if not chunk:
                sys.exit('document truncated during import')
            copied += len(chunk)
            if copied > limit:
                sys.exit('document exceeds size limit')
            writer.write(chunk)
            remaining -= len(chunk)
        if reader.read(1):
            sys.exit('document grew during import')
        writer.flush()
        os.fchown(fd,owner.st_uid,owner.st_gid)
        os.fsync(fd)
    os.link(tmp, os.path.basename(source), src_dir_fd=dest, dst_dir_fd=dest, follow_symlinks=False)
finally:
    try:
        os.unlink(tmp,dir_fd=dest)
    except FileNotFoundError:
        pass
";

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
        let mut cmd = if needs_unshare {
            let mut cmd = Command::new("podman");
            cmd.args(["unshare", "python3"]);
            cmd
        } else {
            Command::new("python3")
        };
        cmd.args(["-I", "-c", COPY_DOCUMENT])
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
