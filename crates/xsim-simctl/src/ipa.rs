//! Prepare unencrypted iOS bundles for simulator installation without changing the input.

use crate::install_archive::{download_archive, extract_archive};
use crate::store::FileLock;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use plist::{Dictionary, Value};
use sha2::{Digest, Sha256};
use xsim_runtime::DiscoveredRuntime;
pub use xsim_runtime::guest_abi::AbiGuestArch as TargetArch;
use xsim_runtime::guest_abi::AbiHostArch;
use xsim_runtime::host_check::current_host_arch;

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

pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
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

/// Architecture app code needs: that of the prepared runtime, or the host's when there is none.
#[must_use]
pub fn target_arch(runtime: Option<&DiscoveredRuntime>) -> TargetArch {
    runtime.map_or_else(
        || match current_host_arch() {
            AbiHostArch::Aarch64 => TargetArch::Arm64,
            AbiHostArch::X86_64 => TargetArch::X86_64,
        },
        |found| found.manifest.simulator_arch,
    )
}

const INSTALL_PREFIX: &str = "xsim-install-";

// Only scan simctl's private tmp directory. Library callers can supply a
// scratch parent that also contains their source bundles.
pub(crate) fn reap_install_staging(parent: &Path) -> String {
    let registry = match File::open(parent).and_then(|file| {
        file.lock()?;
        Ok(FileLock::from_locked(file))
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
    scratch: Option<(PathBuf, FileLock)>,
}

impl PreparedInstallApp {
    #[must_use]
    pub fn app_path(&self) -> &Path {
        &self.app
    }

    pub(crate) fn borrowed(path: &Path) -> Self {
        Self {
            app: path.to_owned(),
            scratch: None,
        }
    }

    // A caller's .app and .xcarchive must always stay in place. Only the last
    // consumer may take the private copy. Cross-device installs still use cp.
    pub(crate) fn try_move_to(&self, dest: &Path) -> bool {
        self.scratch
            .as_ref()
            .is_some_and(|(root, _)| self.app.starts_with(root))
            && fs::rename(&self.app, dest).is_ok()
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
        let _registry = FileLock::from_locked(registry);
        let root = scratch_parent.join(format!("{INSTALL_PREFIX}{id}"));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let guard = File::open(&root)?;
        guard.lock()?;
        let guard = FileLock::from_locked(guard);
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
    let mut prepared = PreparedInstallApp::borrowed(path);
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
    let mut slice = file.take(len);
    let (mut bytes, info) = read_commands(&mut slice, arch)?;
    if !universal && info.retag.is_none() {
        return Ok(None);
    }
    slice.read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Err(invalid("truncated Mach-O image"));
    }
    if let Some(offset) = info.retag {
        put(&mut bytes, offset, &PLATFORM_SIMULATOR.to_le_bytes())?;
    }
    let name = program_name(path, &bytes, &info);
    let extras = Extras {
        seal: bundle_seal(path)?,
        rights: rights(&bytes, &info),
    };
    sign(&mut bytes, &info, &name, &extras, arch)?;
    Ok(Some(bytes))
}

/// Return the hashes that tie the resources of a bundle to its main program: slot 3 (list of
/// resources), slot 2 (requirements, none here) and slot 1 (`Info.plist`), or None without a list.
/// iOS shows a launch storyboard only when the signature covers it.
fn bundle_seal(program: &Path) -> io::Result<Option<Vec<u8>>> {
    let Some(bundle) = program.parent() else {
        return Ok(None);
    };
    let (list, info) = (
        bundle.join("_CodeSignature/CodeResources"),
        bundle.join("Info.plist"),
    );
    if !list.is_file() || !info.is_file() {
        return Ok(None);
    }
    if main_program_info(program, &info)?.is_none() {
        return Ok(None);
    }
    let info = match prepare_plist(&info)? {
        Some(converted) => converted,
        None => fs::read(info)?,
    };
    let mut slots = Sha256::digest(fs::read(list)?).to_vec();
    slots.extend_from_slice(&[0; 32]);
    slots.extend_from_slice(&Sha256::digest(info));
    Ok(Some(slots))
}

/// Read `info`, the `Info.plist` beside `program`. None if the bundle has another main program.
fn main_program_info(program: &Path, info: &Path) -> io::Result<Option<Dictionary>> {
    let value = Value::from_file(info).map_err(io::Error::other)?;
    let name = program.file_name().and_then(|name| name.to_str());
    Ok(value.into_dictionary().filter(|dict| {
        let main = dict.get("CFBundleExecutable").and_then(Value::as_string);
        main.is_some() && main == name
    }))
}

/// The name for the new signature of a program: the one it has now, or else what Apple's `codesign`
/// takes, which is the identifier of its bundle or the name of the file. iOS knows a running program
/// by this name.
fn program_name(path: &Path, bytes: &[u8], image: &Image) -> String {
    let from_bundle = || {
        let info = path.parent()?.join("Info.plist");
        let dict = main_program_info(path, &info).ok()??;
        let name = dict.get("CFBundleIdentifier")?.as_string()?;
        (!name.is_empty() && !name.contains('\0')).then(|| name.to_owned())
    };
    let from_file = || path.file_name()?.to_str().map(str::to_owned);
    signed_name(bytes, image)
        .or_else(from_bundle)
        .or_else(from_file)
        .unwrap_or_else(|| "app".to_owned())
}

/// The name in the signature that `image` has now.
fn signed_name(bytes: &[u8], image: &Image) -> Option<String> {
    let directory = signed_blob(signature(bytes, image)?, 0, 0xfade_0c02)?;
    let name = directory.get(be32(directory, 20).ok()? as usize..)?;
    let name = name.split(|byte| *byte == 0).next()?.to_vec();
    // Without a zero byte behind it, the name leaves the blob.
    let ends = be32(directory, 20).ok()? as usize + name.len() < directory.len();
    String::from_utf8(name)
        .ok()
        .filter(|name| ends && !name.is_empty())
}

/// What a new signature keeps from before: the seal of the resources and the app's rights (entitlements).
struct Extras {
    /// The hashes of slots 3, 2 and 1.
    seal: Option<Vec<u8>>,
    /// Whole blobs with their slot, in ascending order.
    rights: Vec<(u32, Vec<u8>)>,
}

impl Extras {
    /// The hashes in front of those of the code, from the highest slot in use down to slot 1.
    fn special_hashes(&self) -> Vec<u8> {
        let highest = self.rights.iter().map(|(slot, _)| *slot).max();
        let highest = highest.unwrap_or_else(|| if self.seal.is_some() { 3 } else { 0 });
        let mut hashes = Vec::new();
        for slot in (4..=highest).rev() {
            let blob = self.rights.iter().find(|(own, _)| *own == slot);
            hashes.extend(blob.map_or([0; 32], |(_, blob)| Sha256::digest(blob).into()));
        }
        match &self.seal {
            Some(seal) => hashes.extend_from_slice(seal),
            None if highest > 0 => hashes.extend_from_slice(&[0; 96]),
            None => {}
        }
        hashes
    }
}

/// The rights in the signature that `image` has now, as text and in the binary form that newer systems read.
fn rights(bytes: &[u8], image: &Image) -> Vec<(u32, Vec<u8>)> {
    const KINDS: [(u32, u32); 2] = [(5, 0xfade_7171), (7, 0xfade_7172)];
    let signature = signature(bytes, image).unwrap_or_default();
    let found = KINDS.iter().filter_map(|&(slot, magic)| {
        signed_blob(signature, slot, magic).map(|blob| (slot, blob.to_vec()))
    });
    found.collect()
}

fn signature<'a>(bytes: &'a [u8], image: &Image) -> Option<&'a [u8]> {
    let at = plus(image.signature?, 8).ok()?;
    bytes.get(le32(bytes, at).ok()? as usize..)
}

/// The blob in `slot` of a signature, whole, if it is of the kind `magic`.
fn signed_blob(signature: &[u8], slot: u32, magic: u32) -> Option<&[u8]> {
    const MAX_BLOBS: u32 = 32;
    if be32(signature, 0).ok()? != 0xfade_0cc0 {
        return None;
    }
    let count = be32(signature, 8).ok()?.min(MAX_BLOBS) as usize;
    let mut entries = (0..count).map(|entry| 12 + entry * 8);
    let entry = entries.find(|at| be32(signature, *at).is_ok_and(|kind| kind == slot))?;
    let blob = signature.get(be32(signature, entry + 4).ok()? as usize..)?;
    let blob = blob.get(..be32(blob, 4).ok()? as usize)?;
    (blob.len() >= 8 && be32(blob, 0).ok()? == magic).then_some(blob)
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

// Thin simulator images need validation only. Keep the slice bound even
// when sizeofcmds is corrupt, and retain the full length for signing padding.
fn read_commands(
    slice: &mut io::Take<impl Read>,
    arch: TargetArch,
) -> io::Result<(Vec<u8>, Image)> {
    let len = usize::try_from(slice.limit()).map_err(|_| invalid("Mach-O size overflow"))?;
    let mut bytes = Vec::new();
    slice
        .by_ref()
        .take(HEADER_SIZE as u64)
        .read_to_end(&mut bytes)?;
    if le32(&bytes, 0)? != MH_MAGIC_64 {
        return Err(invalid("expected a little-endian 64-bit Mach-O slice"));
    }
    let size = le32(&bytes, 20)?;
    slice
        .by_ref()
        .take(u64::from(size))
        .read_to_end(&mut bytes)?;
    let image = inspect(&bytes, arch, len)?;
    Ok((bytes, image))
}

fn inspect(bytes: &[u8], arch: TargetArch, len: usize) -> io::Result<Image> {
    let end = plus(HEADER_SIZE, le32(bytes, 20)? as usize)?;
    let commands = bytes
        .get(..end)
        .ok_or_else(|| invalid("truncated Mach-O load commands"))?;
    let mut image = Image {
        commands_end: end,
        first_data: len,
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

fn sign(
    bytes: &mut Vec<u8>,
    image: &Image,
    name: &str,
    extras: &Extras,
    arch: TargetArch,
) -> io::Result<()> {
    const ALIGN: usize = 16;
    let link = image
        .linkedit
        .ok_or_else(|| invalid("Mach-O missing __LINKEDIT"))?;
    let pos = signature_command(bytes, image)?;
    let limit = bytes
        .len()
        .checked_next_multiple_of(ALIGN)
        .ok_or_else(|| invalid("code limit overflow"))?;
    let mut blob = signature_header(image, name, extras, limit, le32(bytes, 12)? == 2)?;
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
    for (_, kept) in &extras.rights {
        blob.extend_from_slice(kept);
    }
    bytes.extend_from_slice(&blob);
    bytes.resize(end, 0);
    Ok(())
}

fn signature_header(
    image: &Image,
    name: &str,
    extras: &Extras,
    limit: usize,
    main: bool,
) -> io::Result<Vec<u8>> {
    // Single CodeDirectory slot, matching the runtime signer's v0x20400 layout.
    const CD_HEADER: usize = 112;
    const CS_ADHOC: u32 = 2;
    const CS_LINKER_SIGNED: u32 = 0x0002_0000;
    let code_limit = size32(limit)?;
    let slots = limit.div_ceil(HASH_PAGE_SIZE);
    let special = extras.special_hashes();
    let flags = if special.is_empty() {
        CS_ADHOC | CS_LINKER_SIGNED
    } else {
        CS_ADHOC
    };
    let blobs = 1 + extras.rights.len();
    let super_header = 12 + 8 * blobs;
    let hashes = plus(plus(plus(CD_HEADER, name.len())?, 1)?, special.len())?;
    let length = plus(hashes, slots * 32)?;
    let mut index = vec![0, size32(super_header)?];
    let mut total = plus(super_header, length)?;
    for (slot, kept) in &extras.rights {
        index.extend([*slot, size32(total)?]);
        total = plus(total, kept.len())?;
    }
    let mut blob = Vec::with_capacity(total);
    for word in [0xfade_0cc0, size32(total)?, size32(blobs)?]
        .into_iter()
        .chain(index)
    {
        blob.extend_from_slice(&word.to_be_bytes());
    }
    let header = [
        0xfade_0c02,
        size32(length)?,
        0x0002_0400,
        flags,
        size32(hashes)?,
        size32(CD_HEADER)?,
        size32(special.len() / 32)?,
        size32(slots)?,
        code_limit,
    ];
    blob.extend_from_slice(header.map(u32::to_be_bytes).as_flattened());
    blob.extend_from_slice(&[32, 2, 0, 12]); // SHA-256, platform-independent, 4 KiB pages
    blob.resize(super_header + 56, 0);
    for field in [
        u64::from(code_limit),
        image.text_offset,
        image.text_size,
        u64::from(main),
    ] {
        blob.extend_from_slice(&field.to_be_bytes());
    }
    blob.resize(super_header + CD_HEADER, 0);
    blob.extend_from_slice(name.as_bytes());
    blob.push(0);
    blob.extend_from_slice(&special);
    Ok(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulator_validation_stops_after_load_commands() {
        let mut header = vec![0; HEADER_SIZE + 24];
        for (offset, value) in [
            (0, MH_MAGIC_64),
            (4, CPU_X86_64),
            (16, 1),
            (20, 24),
            (32, LC_BUILD_VERSION),
            (36, 24),
            (40, PLATFORM_SIMULATOR),
        ] {
            put(&mut header, offset, &value.to_le_bytes()).unwrap();
        }
        let mut reader = header
            .as_slice()
            .chain(io::repeat(0))
            .take(MAX_MACHO_SLICE_BYTES);
        let (bytes, image) = read_commands(&mut reader, TargetArch::X86_64).unwrap();
        assert_eq!(bytes, header);
        assert_eq!(reader.limit(), MAX_MACHO_SLICE_BYTES - header.len() as u64);
        assert!(image.retag.is_none());
    }

    #[test]
    fn only_private_staging_can_move() {
        let root = Path::new("/tmp").join(crate::store::generate_uuid_v4_upper().unwrap());
        let src = root.join("Source.app");
        let dest = root.join("Destination.app");
        fs::create_dir_all(&src).unwrap();
        let mut prepared = PreparedInstallApp::borrowed(&src);
        assert!(!prepared.try_move_to(&dest));
        let private = prepared.create_scratch(&root).unwrap().join("Copy.app");
        fs::create_dir(&private).unwrap();
        prepared.app = private.clone();
        assert!(!prepared.try_move_to(&root.join("absent/Copy.app")));
        assert!(prepared.try_move_to(&dest));
        assert!(!private.exists());
        drop(prepared);
        assert!(src.is_dir() && dest.is_dir());
        fs::remove_dir_all(root).unwrap();
    }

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
