//! Prepare unencrypted iOS bundles for simulator installation without changing the input.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use plist::Value;
use sha2::{Digest, Sha256};
use xsim_runtime::DiscoveredRuntime;
pub use xsim_runtime::guest_abi::AbiGuestArch as TargetArch;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
const MAX_SLICES: u32 = 32;
const MAX_MACHO_SLICE_BYTES: u64 = 512 * 1024 * 1024;
const CPU_X86_64: u32 = 0x0100_0007;
const CPU_ARM64: u32 = 0x0100_000c;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const LC_ENCRYPTION_INFO: u32 = 0x21;
const LC_VERSION_MIN_IPHONEOS: u32 = 0x25;
const LC_ENCRYPTION_INFO_64: u32 = 0x2c;
const LC_BUILD_VERSION: u32 = 0x32;
const PLATFORM_IOS: u32 = 2;
const PLATFORM_SIMULATOR: u32 = 7;
const HEADER_SIZE: usize = 32;
const SIGNATURE_COMMAND_SIZE: usize = 16;
const HASH_PAGE_SIZE: usize = 4096;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn cpu_type(arch: TargetArch) -> u32 {
    match arch {
        TargetArch::X86_64 => CPU_X86_64,
        TargetArch::Arm64 => CPU_ARM64,
    }
}

fn cpu_name(cpu: u32) -> String {
    match cpu {
        CPU_X86_64 => "x86_64".into(),
        CPU_ARM64 => "arm64".into(),
        _ => format!("CPU {cpu:#x}"),
    }
}

/// The manifest records cache and runtime paths, without a dedicated CPU field.
#[must_use]
pub fn target_arch(runtime: Option<&DiscoveredRuntime>) -> TargetArch {
    if let Some(rt) = runtime {
        if let Some(cache) = &rt.manifest.dyld_cache {
            match (
                cache.path.join("dyld_sim_shared_cache_x86_64").is_file(),
                cache.path.join("dyld_sim_shared_cache_arm64").is_file(),
            ) {
                (true, false) => return TargetArch::X86_64,
                (false, true) => return TargetArch::Arm64,
                _ => {}
            }
        }
        let mut header = [0; 8];
        if File::open(rt.manifest.runtime_root.join("sbin/launchd_sim"))
            .and_then(|mut file| file.read_exact(&mut header))
            .is_ok()
            && le32(&header, 0).ok() == Some(MH_MAGIC_64)
        {
            match le32(&header, 4) {
                Ok(CPU_X86_64) => return TargetArch::X86_64,
                Ok(CPU_ARM64) => return TargetArch::Arm64,
                _ => {}
            }
        }
    }
    if cfg!(target_arch = "aarch64") {
        TargetArch::Arm64
    } else {
        TargetArch::X86_64
    }
}

const INSTALL_PREFIX: &str = "xsim-install-";

// Only scan simctl's private tmp directory. Library callers can supply a
// scratch parent that also contains their source bundles.
pub(crate) fn reap_install_staging(parent: &Path) -> String {
    let registry = match File::open(parent).and_then(|file| {
        file.lock()?;
        Ok(file)
    }) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return String::new(),
        Err(err) => {
            return format!(
                "warning: lock install staging {}: {err}\n",
                parent.display()
            );
        }
    };
    crate::session::reap_abandoned_dirs(parent, INSTALL_PREFIX, registry, |path| {
        fs::remove_dir_all(path).map_err(|err| err.to_string())
    })
}

/// Keeps private staging files alive for both the offline and booted installers.
#[derive(Debug)]
pub struct PreparedInstallApp {
    app: PathBuf,
    scratch: Option<(PathBuf, File)>,
}

impl PreparedInstallApp {
    #[must_use]
    pub fn app_path(&self) -> &Path {
        &self.app
    }

    fn create_scratch(&mut self, scratch_parent: &Path) -> io::Result<&Path> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(scratch_parent)?;
        let id = crate::store::generate_uuid_v4_upper().map_err(io::Error::other)?;
        // Serialize mkdir and lock acquisition with the reaper. The PID is
        // diagnostic only, since the kernel releases the lock even on SIGKILL.
        let registry = File::open(scratch_parent)?;
        registry.lock()?;
        let root = scratch_parent.join(format!("{INSTALL_PREFIX}{id}"));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let guard = File::open(&root)?;
        guard.lock()?;
        let (path, _) = self.scratch.insert((root, guard));
        fs::write(path.join(".owner-pid"), std::process::id().to_string())?;
        Ok(path)
    }
}

impl Drop for PreparedInstallApp {
    fn drop(&mut self) {
        if let Some((root, _guard)) = &self.scratch {
            drop(fs::remove_dir_all(root));
        }
    }
}

/// Inspect a raw bundle, Xcode archive or compressed archive, staging only necessary changes.
/// Create private staging under `scratch_parent` on demand and remove it on drop.
///
/// # Errors
/// Rejects unsafe archives, incompatible binaries and malformed signing inputs.
pub fn prepare_install_app(
    path: &Path,
    arch: TargetArch,
    scratch_parent: &Path,
) -> io::Result<PreparedInstallApp> {
    let mut prepared = PreparedInstallApp {
        app: path.to_owned(),
        scratch: None,
    };
    if let Some(url) = path
        .to_str()
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
    {
        let root = prepared.create_scratch(scratch_parent)?;
        let archive = download_archive(url, root)?;
        extract_archive(&archive, root)?;
        fs::remove_file(archive)?;
        prepared.app = find_app(root)?;
    } else if path.extension().is_some_and(|ext| ext == "xcarchive") {
        prepared.app = xcarchive_app(path)?;
    } else if path.is_file() {
        let root = prepared.create_scratch(scratch_parent)?;
        extract_archive(path, root)?;
        prepared.app = find_app(root)?;
    } else if !path.is_dir() || path.extension().is_none_or(|ext| ext != "app") {
        return Err(invalid(format!(
            "invalid .app or archive path: {}",
            path.display()
        )));
    }
    let source = prepared.app.clone();
    let entries = bundle_entries(&source)?;
    for relative in &entries {
        let file = source.join(relative);
        if !file.symlink_metadata()?.is_file() {
            continue;
        }
        let Some(bytes) = prepare_file(&file, arch)
            .map_err(|err| invalid(format!("{}: {err}", relative.display())))?
        else {
            continue;
        };
        if prepared.scratch.is_none() {
            let name = source
                .file_name()
                .ok_or_else(|| invalid("missing app name"))?;
            let dest = prepared.create_scratch(scratch_parent)?.join(name);
            copy_bundle(&source, &dest, &entries)?;
            prepared.app = dest;
        }
        let dest = prepared.app.join(relative);
        let mode = dest.metadata()?.permissions().mode() & 0o777;
        fs::set_permissions(&dest, fs::Permissions::from_mode(mode | 0o200))?;
        fs::write(&dest, bytes)?;
        fs::set_permissions(dest, fs::Permissions::from_mode(mode))?;
    }
    Ok(prepared)
}

fn archive_member(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let resolved = path.canonicalize().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("resolve .xcarchive path {}: {err}", path.display()),
        )
    })?;
    if !resolved.starts_with(root) {
        return Err(invalid(format!(
            "symlink escapes .xcarchive: {}",
            path.display()
        )));
    }
    Ok(resolved)
}

fn xcarchive_app(path: &Path) -> io::Result<PathBuf> {
    // Strip trailing separators so a symlink cannot define its own containment root.
    let path = path.components().as_path();
    if path.symlink_metadata()?.is_symlink() {
        return Err(invalid(".xcarchive root must not be a symlink"));
    }
    let root = path.canonicalize()?;
    let products = archive_member(&root, &root.join("Products"))?;
    let applications = archive_member(&root, &products.join("Applications"))?;
    let entries = fs::read_dir(applications).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("read .xcarchive Products/Applications: {err}"),
        )
    })?;
    let mut app = None;
    for entry in entries {
        let candidate = entry?.path();
        if candidate.extension().is_none_or(|ext| ext != "app") {
            continue;
        }
        let resolved = archive_member(&root, &candidate)?;
        if resolved.metadata()?.is_dir() && app.replace(resolved).is_some() {
            return Err(invalid(
                ".xcarchive Products/Applications contains multiple .app bundles",
            ));
        }
    }
    app.ok_or_else(|| invalid(".xcarchive Products/Applications contains no .app bundle"))
}

fn bundle_entries(root: &Path) -> io::Result<Vec<PathBuf>> {
    let canonical = root.canonicalize()?;
    let mut dirs = vec![PathBuf::new()];
    let mut entries = Vec::new();
    while let Some(dir) = dirs.pop() {
        for item in fs::read_dir(root.join(&dir))? {
            let item = item?;
            let relative = dir.join(item.file_name());
            let kind = item.file_type()?;
            if kind.is_dir() {
                dirs.push(relative.clone());
            } else if kind.is_symlink() {
                if fs::read_link(item.path())?.is_absolute()
                    || !item.path().canonicalize()?.starts_with(&canonical)
                {
                    return Err(invalid("symlink escapes app bundle"));
                }
            } else if !kind.is_file() {
                return Err(invalid("special file in app bundle"));
            }
            entries.push(relative);
        }
    }
    Ok(entries)
}

fn copy_bundle(root: &Path, dest: &Path, entries: &[PathBuf]) -> io::Result<()> {
    fs::create_dir(dest)?;
    for relative in entries {
        let from = root.join(relative);
        let to = dest.join(relative);
        let kind = from.symlink_metadata()?.file_type();
        if kind.is_dir() {
            fs::create_dir(to)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(from)?, to)?;
        } else {
            fs::copy(from, to)?;
        }
    }
    Ok(())
}

/// Wall-clock deadline includes DNS, TLS, redirects and slow streaming bodies.
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

// Use the same isolated Python standard library as extraction. Connect directly
// so proxy variables cannot route a loopback-only test request off the host.
const DOWNLOAD: &str = r"
import http.client, ipaddress, os, sys, urllib.parse
MAX_BYTES = 512 * 1024 * 1024
MAX_REDIRECTS = 3
CHUNK_BYTES = 64 * 1024
SOCKET_TIMEOUT = 15

def connect(parts, secure):
    host = parts.hostname
    if parts.scheme == 'http' and not secure:
        if host == 'localhost':
            host = '127.0.0.1'
        try:
            addr = ipaddress.ip_address(host)
        except ValueError:
            sys.exit('HTTP requires loopback')
        if not addr.is_loopback:
            sys.exit('HTTP requires loopback')
        return http.client.HTTPConnection(str(addr), parts.port, timeout=SOCKET_TIMEOUT)
    if parts.scheme != 'https' or not host:
        sys.exit('HTTPS required')
    return http.client.HTTPSConnection(host, parts.port, timeout=SOCKET_TIMEOUT)

def save(response):
    size = response.getheader('Content-Length')
    if size is not None:
        if not size.isdecimal() or int(size) > MAX_BYTES:
            sys.exit('invalid or excessive Content-Length')
        if response.getheader('Transfer-Encoding'):
            sys.exit('ambiguous body length')
    total = 0
    with open(sys.argv[1], 'xb') as output:
        while chunk := response.read(min(CHUNK_BYTES, MAX_BYTES - total + 1)):
            total += len(chunk)
            if total > MAX_BYTES:
                sys.exit('byte limit exceeded')
            output.write(chunk)
    if not total or (size is not None and total != int(size)):
        sys.exit('empty or incomplete body')

def download(url):
    secure = False
    for _ in range(MAX_REDIRECTS + 1):
        parts = urllib.parse.urlsplit(url)
        if parts.username is not None or not parts.hostname or chr(92) in parts.netloc:
            sys.exit('invalid host or credentials, HTTP requires loopback')
        conn = connect(parts, secure)
        secure = parts.scheme == 'https'
        try:
            target = urllib.parse.urlunsplit(('', '', parts.path or '/', parts.query, ''))
            conn.request('GET', target)
            response = conn.getresponse()
            if response.status == 200:
                return save(response)
            location = response.getheader('Location')
            if response.status not in (301,302,303,307,308) or not location:
                sys.exit('HTTP status ' + str(response.status))
            url = urllib.parse.urljoin(url, location)
        finally:
            conn.close()
    sys.exit('redirect limit exceeded')

try:
    download(os.environ.pop('XSIM_INSTALL_URL'))
except Exception:
    sys.exit('invalid URL or network transfer failed')
";

fn download_archive(url: &str, root: &Path) -> io::Result<PathBuf> {
    let dest = root.join("download.ipa");
    let output = crate::session::bounded_output(
        Command::new("python3")
            .args(["-I", "-c", DOWNLOAD])
            .arg(&dest)
            .env("XSIM_INSTALL_URL", url),
        DOWNLOAD_TIMEOUT,
    )
    .map_err(|err| io::Error::other(format!("download: {err}")))?;
    if !output.status.success() {
        return Err(invalid(format!(
            "download: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(dest)
}

// Validate the complete member list before writing. Use the same open archive and
// member objects for both passes, never restoring links, device nodes or ownership.
const EXTRACT: &str = r"
import os, pathlib, stat, sys, tarfile, zipfile
MAX_ENTRIES = 65_536
MAX_ENTRY_BYTES = 2 * 1024 * 1024 * 1024
MAX_TOTAL_BYTES = 4 * 1024 * 1024 * 1024
CHUNK_BYTES = 64 * 1024

def check_sizes(size, total):
    if size > MAX_ENTRY_BYTES:
        sys.exit('archive entry exceeds byte limit')
    if total > MAX_TOTAL_BYTES:
        sys.exit('archive exceeds total byte limit')

source, root = sys.argv[1:]
with open(source, 'rb') as f:
    header = f.read(262)
    f.seek(0)
    zipped = header.startswith(b'PK\x03\x04')
    if not zipped and not (header.startswith(b'\x1f\x8b') or header[257:262] == b'ustar'):
        sys.exit('expected an .app directory, .ipa, zip, tar or gzip archive')
    with (zipfile.ZipFile(f) if zipped else tarfile.open(fileobj=f, mode='r:*')) as archive:
        entries = []
        declared = 0
        members = archive.infolist() if zipped else archive
        for count, member in enumerate(members, 1):
            if count > MAX_ENTRIES:
                sys.exit('archive exceeds entry count limit')
            size = member.file_size if zipped else member.size
            declared += size
            check_sizes(size, declared)
            if zipped:
                name, mode, directory = member.orig_filename, member.external_attr >> 16, member.is_dir()
                regular = stat.S_IFMT(mode) in (0, stat.S_IFREG, stat.S_IFDIR)
            else:
                name, mode, directory = member.name, member.mode, member.isdir()
                regular = directory or member.isfile()
            path = pathlib.PurePosixPath(name)
            if not regular or path.is_absolute() or '..' in path.parts or '\0' in name or '\\' in name:
                sys.exit('unsafe archive entry: ' + repr(name))
            if '__MACOSX' not in path.parts:
                entries.append((member, pathlib.Path(root) / path, directory, mode))
        total = 0
        for member, target, directory, mode in entries:
            if directory:
                target.mkdir(parents=True, exist_ok=True)
                continue
            target.parent.mkdir(parents=True, exist_ok=True)
            with (archive.open(member) if zipped else archive.extractfile(member)) as src:
                with target.open('xb') as dst:
                    written = 0
                    while chunk := src.read(CHUNK_BYTES):
                        written += len(chunk)
                        total += len(chunk)
                        check_sizes(written, total)
                        dst.write(chunk)
            os.chmod(target, 0o755 if mode & 0o111 else 0o644)
";

fn extract_archive(path: &Path, root: &Path) -> io::Result<()> {
    let out = Command::new("python3")
        .args(["-I", "-c", EXTRACT])
        .arg(path)
        .arg(root)
        .output()
        .map_err(|err| io::Error::other(format!("start python3 for archive extraction: {err}")))?;
    if !out.status.success() {
        return Err(invalid(format!(
            "extract {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

fn find_app(root: &Path) -> io::Result<PathBuf> {
    let mut dirs = vec![root.to_owned()];
    let mut app = None;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "app")
                    && app.replace(path.clone()).is_some()
                {
                    return Err(invalid("archive contains multiple .app bundles"));
                }
                dirs.push(path);
            }
        }
    }
    app.ok_or_else(|| invalid("archive contains no .app bundle"))
}

fn prepare_plist(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut value = Value::from_file(path).map_err(io::Error::other)?;
    let Some(dict) = value.as_dictionary_mut() else {
        return Ok(None);
    };
    let mut changed = false;
    if let Some(Value::Array(platforms)) = dict.get_mut("CFBundleSupportedPlatforms") {
        for item in platforms {
            if item.as_string() == Some("iPhoneOS") {
                *item = Value::String("iPhoneSimulator".into());
                changed = true;
            }
        }
    }
    if let Some(name) = dict.get_mut("DTPlatformName")
        && name.as_string() == Some("iphoneos")
    {
        *name = Value::String("iphonesimulator".into());
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    value
        .to_writer_binary(&mut bytes)
        .map_err(io::Error::other)?;
    Ok(Some(bytes))
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> io::Result<[u8; N]> {
    bytes
        .get(offset..)
        .and_then(|tail| tail.first_chunk())
        .copied()
        .ok_or_else(|| invalid("truncated Mach-O field"))
}

fn le32(bytes: &[u8], offset: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(field(bytes, offset)?))
}

fn le64(bytes: &[u8], offset: usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(field(bytes, offset)?))
}

fn be32(bytes: &[u8], offset: usize) -> io::Result<u32> {
    Ok(u32::from_be_bytes(field(bytes, offset)?))
}

fn put(bytes: &mut [u8], offset: usize, value: &[u8]) -> io::Result<()> {
    bytes
        .get_mut(offset..)
        .and_then(|tail| tail.get_mut(..value.len()))
        .ok_or_else(|| invalid("truncated Mach-O destination"))?
        .copy_from_slice(value);
    Ok(())
}

fn plus(left: usize, right: usize) -> io::Result<usize> {
    left.checked_add(right)
        .ok_or_else(|| invalid("Mach-O offset overflow"))
}

fn size32(value: usize) -> io::Result<u32> {
    u32::try_from(value).map_err(|_| invalid("Mach-O size exceeds 32 bits"))
}

fn prepare_file(path: &Path, arch: TargetArch) -> io::Result<Option<Vec<u8>>> {
    if path.file_name().is_some_and(|name| name == "Info.plist") {
        return prepare_plist(path);
    }
    let mut file = File::open(path)?;
    let mut magic = [0; 4];
    if let Err(err) = file.read_exact(&mut magic) {
        return if err.kind() == io::ErrorKind::UnexpectedEof {
            Ok(None)
        } else {
            Err(err)
        };
    }
    let fat = u32::from_be_bytes(magic);
    let universal = matches!(fat, FAT_MAGIC | FAT_MAGIC_64);
    if !universal && u32::from_le_bytes(magic) != MH_MAGIC_64 {
        return Ok(None);
    }
    let (start, len) = if universal {
        let mut count = [0; 4];
        file.read_exact(&mut count)?;
        let count = u32::from_be_bytes(count);
        if !(1..=MAX_SLICES).contains(&count) {
            // Java class version numbers follow the same CAFEBABE prefix.
            if fat == FAT_MAGIC && count > MAX_SLICES {
                return Ok(None);
            }
            return Err(invalid("invalid universal Mach-O slice count"));
        }
        select_slice(&mut file, arch, count, fat == FAT_MAGIC_64)?
    } else {
        (0, file.metadata()?.len())
    };
    if len > MAX_MACHO_SLICE_BYTES {
        return Err(invalid("Mach-O slice exceeds size limit"));
    }
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(len).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Err(invalid("truncated Mach-O image"));
    }
    let info = inspect(&bytes, arch)?;
    if !universal && info.retag.is_none() {
        return Ok(None);
    }
    if let Some(offset) = info.retag {
        put(&mut bytes, offset, &PLATFORM_SIMULATOR.to_le_bytes())?;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("app");
    sign(&mut bytes, &info, name, arch)?;
    Ok(Some(bytes))
}

fn wrong_cpu(found: &str, arch: TargetArch) -> io::Error {
    invalid(format!(
        "incompatible Mach-O architecture: found {found}, expected {}",
        arch.as_str()
    ))
}

fn select_slice(
    file: &mut File,
    arch: TargetArch,
    count: u32,
    wide: bool,
) -> io::Result<(u64, u64)> {
    let stride = if wide { 32 } else { 20 };
    // count is bounded by MAX_SLICES before computing the table length.
    let mut table = vec![0; count as usize * stride];
    file.read_exact(&mut table)?;
    let end = 8 + table.len() as u64;
    let mut found = Vec::new();
    for entry in table.chunks_exact(stride) {
        let cpu = be32(entry, 0)?;
        if cpu != cpu_type(arch) {
            found.push(cpu_name(cpu));
            continue;
        }
        let (offset, size) = if wide {
            (
                u64::from_be_bytes(field(entry, 8)?),
                u64::from_be_bytes(field(entry, 16)?),
            )
        } else {
            (u64::from(be32(entry, 8)?), u64::from(be32(entry, 12)?))
        };
        let limit = offset
            .checked_add(size)
            .ok_or_else(|| invalid("slice size overflow"))?;
        if offset < end || limit > file.metadata()?.len() {
            return Err(invalid("invalid universal Mach-O slice bounds"));
        }
        return Ok((offset, size));
    }
    Err(wrong_cpu(&found.join(", "), arch))
}

#[derive(Default)]
struct Image {
    retag: Option<usize>,
    signature: Option<usize>,
    linkedit: Option<usize>,
    text_offset: u64,
    text_size: u64,
    commands_end: usize,
    first_data: usize,
}

fn inspect(bytes: &[u8], arch: TargetArch) -> io::Result<Image> {
    if le32(bytes, 0)? != MH_MAGIC_64 {
        return Err(invalid("expected a little-endian 64-bit Mach-O slice"));
    }
    let end = plus(HEADER_SIZE, le32(bytes, 20)? as usize)?;
    let commands = bytes
        .get(..end)
        .ok_or_else(|| invalid("truncated Mach-O load commands"))?;
    let mut image = Image {
        commands_end: end,
        first_data: bytes.len(),
        ..Image::default()
    };
    let mut pos = HEADER_SIZE;
    let mut legacy = false;
    let mut build = false;
    for _ in 0..le32(bytes, 16)? {
        let header = commands
            .get(pos..)
            .ok_or_else(|| invalid("missing load command"))?;
        let size = le32(header, 4)? as usize;
        let cmd = header
            .get(..size)
            .filter(|_| size >= 8)
            .ok_or_else(|| invalid("invalid Mach-O load command size"))?;
        match le32(cmd, 0)? {
            LC_ENCRYPTION_INFO | LC_ENCRYPTION_INFO_64 if le32(cmd, 16)? != 0 => {
                return Err(invalid(
                    "FairPlay-encrypted App Store builds are unsupported. Supply an unencrypted Ad Hoc, Development or Simulator build.",
                ));
            }
            LC_SEGMENT_64 => image.segment(pos, cmd)?,
            LC_CODE_SIGNATURE => {
                if size != SIGNATURE_COMMAND_SIZE || image.signature.replace(pos).is_some() {
                    return Err(invalid("invalid or duplicate LC_CODE_SIGNATURE"));
                }
            }
            LC_VERSION_MIN_IPHONEOS => legacy = true,
            LC_BUILD_VERSION => {
                if build || size < 24 || le32(cmd, 20)? as usize > (size - 24) / 8 {
                    return Err(invalid("invalid or duplicate LC_BUILD_VERSION"));
                }
                build = true;
                match le32(cmd, 8)? {
                    PLATFORM_IOS => image.retag = Some(plus(pos, 8)?),
                    PLATFORM_SIMULATOR => {}
                    other => return Err(invalid(format!("unsupported Mach-O platform {other}"))),
                }
            }
            _ => {}
        }
        pos = plus(pos, size)?;
    }
    if pos != end {
        return Err(invalid("Mach-O command count and size disagree"));
    }
    let cpu = le32(bytes, 4)?;
    if cpu != cpu_type(arch) {
        return Err(wrong_cpu(&cpu_name(cpu), arch));
    }
    if !build {
        return Err(invalid(if legacy {
            "iOS binary predates LC_BUILD_VERSION"
        } else {
            "missing LC_BUILD_VERSION"
        }));
    }
    Ok(image)
}

impl Image {
    fn segment(&mut self, pos: usize, cmd: &[u8]) -> io::Result<()> {
        const SEGMENT: usize = 72;
        const SECTION: usize = 80;
        let sections = cmd
            .get(SEGMENT..)
            .ok_or_else(|| invalid("truncated LC_SEGMENT_64"))?;
        if sections.len() % SECTION != 0 || sections.len() / SECTION != le32(cmd, 64)? as usize {
            return Err(invalid("invalid Mach-O section count"));
        }
        let offset = le64(cmd, 40)?;
        let size = le64(cmd, 48)?;
        if offset > 0 && size > 0 {
            self.first_data = self
                .first_data
                .min(usize::try_from(offset).map_err(|_| invalid("segment offset overflow"))?);
        }
        let name = field::<16>(cmd, 8)?;
        if name.starts_with(b"__LINKEDIT\0") {
            if self.linkedit.replace(pos).is_some() {
                return Err(invalid("duplicate __LINKEDIT"));
            }
        } else if name.starts_with(b"__TEXT\0") {
            self.text_offset = offset;
            self.text_size = size;
        }
        for section in sections.as_chunks::<SECTION>().0 {
            let file_offset = le32(section, 48)? as usize;
            if file_offset > 0 && le64(section, 40)? > 0 {
                self.first_data = self.first_data.min(file_offset);
            }
        }
        Ok(())
    }
}

fn signature_command(bytes: &mut Vec<u8>, image: &Image) -> io::Result<usize> {
    if let Some(pos) = image.signature {
        let offset = le32(bytes, plus(pos, 8)?)? as usize;
        let size = le32(bytes, plus(pos, 12)?)? as usize;
        if offset == 0 && size == 0 {
            return Ok(pos);
        }
        if offset < image.commands_end || plus(offset, size)? != bytes.len() {
            return Err(invalid("invalid or non-terminal Mach-O signature data"));
        }
        bytes.truncate(offset);
        return Ok(pos);
    }
    let end = plus(image.commands_end, SIGNATURE_COMMAND_SIZE)?;
    if end > image.first_data
        || bytes
            .get(image.commands_end..end)
            .is_none_or(|padding| padding.iter().any(|&byte| byte != 0))
    {
        return Err(invalid(
            "insufficient Mach-O header padding for LC_CODE_SIGNATURE",
        ));
    }
    let count = plus(le32(bytes, 16)? as usize, 1)?;
    put(bytes, 16, &size32(count)?.to_le_bytes())?;
    put(bytes, 20, &size32(end - HEADER_SIZE)?.to_le_bytes())?;
    Ok(image.commands_end)
}

fn sign(bytes: &mut Vec<u8>, image: &Image, name: &str, arch: TargetArch) -> io::Result<()> {
    const ALIGN: usize = 16;
    let link = image
        .linkedit
        .ok_or_else(|| invalid("Mach-O missing __LINKEDIT"))?;
    let pos = signature_command(bytes, image)?;
    let limit = bytes
        .len()
        .checked_next_multiple_of(ALIGN)
        .ok_or_else(|| invalid("code limit overflow"))?;
    let mut blob = signature_header(image, name, limit, le32(bytes, 12)? == 2)?;
    let size = (be32(&blob, 4)? as usize)
        .checked_next_multiple_of(ALIGN)
        .ok_or_else(|| invalid("signature size overflow"))?;
    let end = plus(limit, size)?;
    let file_offset = le64(bytes, plus(link, 40)?)?;
    if file_offset < image.commands_end as u64 || file_offset > limit as u64 {
        return Err(invalid("invalid __LINKEDIT file offset"));
    }
    let file_size = end as u64 - file_offset;
    let vm_size =
        le64(bytes, plus(link, 32)?)?.max(file_size.next_multiple_of(arch.guest_page_bytes()));
    put(bytes, plus(link, 32)?, &vm_size.to_le_bytes())?;
    put(bytes, plus(link, 48)?, &file_size.to_le_bytes())?;
    let command = [
        LC_CODE_SIGNATURE,
        size32(SIGNATURE_COMMAND_SIZE)?,
        size32(limit)?,
        size32(size)?,
    ];
    put(bytes, pos, command.map(u32::to_le_bytes).as_flattened())?;

    // Finalize all hashed bytes before computing slot zero, including __LINKEDIT.
    bytes.resize(limit, 0);
    for page in bytes.chunks(HASH_PAGE_SIZE) {
        blob.extend_from_slice(&Sha256::digest(page));
    }
    bytes.extend_from_slice(&blob);
    bytes.resize(end, 0);
    Ok(())
}

fn signature_header(image: &Image, name: &str, limit: usize, main: bool) -> io::Result<Vec<u8>> {
    // Single CodeDirectory slot, matching the runtime signer's v0x20400 layout.
    const SUPER_HEADER: usize = 20;
    const CD_HEADER: usize = 112;
    const CS_ADHOC: u32 = 2;
    const CS_LINKER_SIGNED: u32 = 0x0002_0000;
    let code_limit = size32(limit)?;
    let slots = limit.div_ceil(HASH_PAGE_SIZE);
    let hashes = plus(plus(CD_HEADER, name.len())?, 1)?;
    let length = plus(hashes, slots * 32)?;
    let total = plus(SUPER_HEADER, length)?;
    let header = [
        0xfade_0cc0,
        size32(total)?,
        1,
        0,
        size32(SUPER_HEADER)?,
        0xfade_0c02,
        size32(length)?,
        0x0002_0400,
        CS_ADHOC | CS_LINKER_SIGNED,
        size32(hashes)?,
        size32(CD_HEADER)?,
        0,
        size32(slots)?,
        code_limit,
    ];
    let mut blob = Vec::with_capacity(total);
    blob.extend_from_slice(header.map(u32::to_be_bytes).as_flattened());
    blob.extend_from_slice(&[32, 2, 0, 12]); // SHA-256, platform-independent, 4 KiB pages
    blob.resize(SUPER_HEADER + 56, 0);
    for field in [
        u64::from(code_limit),
        image.text_offset,
        image.text_size,
        u64::from(main),
    ] {
        blob.extend_from_slice(&field.to_be_bytes());
    }
    blob.resize(SUPER_HEADER + CD_HEADER, 0);
    blob.extend_from_slice(name.as_bytes());
    blob.push(0);
    Ok(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaping_install_staging_preserves_active_installs_and_unrelated_entries() {
        let parent = Path::new("/tmp").join(crate::store::generate_uuid_v4_upper().unwrap());
        let mut prepared = PreparedInstallApp {
            app: PathBuf::new(),
            scratch: None,
        };
        let live = prepared.create_scratch(&parent).unwrap().to_owned();
        let stale = parent.join("xsim-install-abandoned");
        fs::create_dir_all(stale.join("Payload/Example.app")).unwrap();
        let other = parent.join("unrelated");
        fs::create_dir(&other).unwrap();
        let link = parent.join("xsim-install-link");
        symlink(&other, &link).unwrap();
        assert_eq!(reap_install_staging(&parent), "");
        assert!(!stale.exists());
        assert!(live.join(".owner-pid").is_file());
        assert!(link.is_symlink());
        assert!(other.is_dir());
        drop(prepared);
        assert!(!live.exists());
        fs::remove_dir_all(parent).unwrap();
    }
}
