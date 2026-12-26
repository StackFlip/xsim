//! Put two lists of the shared library cache in the order in which `dyld_sim` searches them.
//!
//! `dyld_sim` compares the name of each library that a program needs with the names of all
//! libraries that are loaded, and an empty program loads about 500. It finds the name of a library
//! by walking its load commands, where the name comes after all segments. It also binds the cached
//! libraries to the kernel, thread and platform libraries of Darling, and searches the list of
//! clients of such a library from its start for every symbol. Apple's builder writes that list in
//! the order of the images. With the name first and the libraries of every program at the start of
//! the client lists, a program starts in about 70 percent of the time. The order has no other
//! meaning, and the content stays the same.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};

const MAGIC: &[u8] = b"dyld_v1";
const MACH_HEADER_64: u32 = 0xfeed_facf;
const MACH_HEADER_SIZE: u64 = 32;
const LC_ID_DYLIB: u32 = 0xd;
/// Load, load weak, reexport and load upward.
const LOADS: [u32; 4] = [0xc, 0x8000_0018, 0x8000_001f, 0x8000_0023];
/// The first one is in every program, the second one in every app.
const ROOTS: [&str; 2] = [
    "/usr/lib/libSystem.B.dylib",
    "/System/Library/Frameworks/UIKit.framework/UIKit",
];
const PATCH_INFO_ADDRESS: u64 = 152;
const IMAGES: u64 = 0x1c0;
const PATCH_VERSIONS: std::ops::RangeInclusive<u32> = 2..=4;
/// More than Apple's caches have. Stops a damaged file from asking for all memory.
const MAX_COUNT: u32 = 1 << 20;
const CLIENT_SIZE: usize = 12;

struct Mapping {
    address: u64,
    size: u64,
    offset: u64,
}

struct CacheFile {
    path: PathBuf,
    file: File,
    mappings: Vec<Mapping>,
}

/// New bytes for a place in one of the files.
#[derive(Debug, PartialEq, Eq)]
struct Edit {
    file: usize,
    offset: u64,
    bytes: Vec<u8>,
}

struct Cache {
    files: Vec<CacheFile>,
}

/// Order the cache in `dir`, which nothing uses yet.
///
/// # Errors
/// Returns an error when the files are not a library cache of a simulator.
pub(crate) fn order_new(dir: &Path) -> Result<(), String> {
    let cache = Cache::open(dir)?;
    let edits = cache.edits()?;
    for (index, file) in cache.files.iter().enumerate() {
        apply(&file.path, &edits, index)?;
    }
    Ok(())
}

/// Order the cache of an installed runtime. Each file is replaced at once by its new version, so
/// an interruption leaves a complete cache. Returns whether there was something to do.
///
/// # Errors
/// Returns an error when the files are not a library cache, or when there is no room for a copy.
pub(crate) fn order_installed(dir: &Path) -> Result<bool, String> {
    let cache = Cache::open(dir)?;
    let edits = cache.edits()?;
    if edits.is_empty() {
        return Ok(false);
    }
    let meta = fs::metadata(dir).map_err(|e| failed("read", dir, &e))?;
    let mode = meta.permissions().mode() & 0o7777;
    let set = |mode| {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))
            .map_err(|e| failed("change", dir, &e))
    };
    set(mode | 0o300)?;
    let done = cache.replace(&edits);
    set(mode).and(done).map(|()| true)
}

fn failed(verb: &str, path: &Path, error: &std::io::Error) -> String {
    format!("{verb} `{}`: {error}", path.display())
}

fn replace_file(path: &Path, copy: &Path, edits: &[Edit], index: usize) -> Result<(), String> {
    let write = |e: &std::io::Error| failed("write", copy, e);
    let mode = |mode| fs::set_permissions(copy, fs::Permissions::from_mode(mode));
    fs::copy(path, copy).map_err(|e| write(&e))?;
    let before = fs::metadata(copy).map_err(|e| write(&e))?.permissions();
    mode(before.mode() | 0o200).map_err(|e| write(&e))?;
    apply(copy, edits, index)?;
    mode(before.mode()).map_err(|e| write(&e))?;
    fs::rename(copy, path).map_err(|e| failed("replace", path, &e))
}

fn apply(path: &Path, edits: &[Edit], index: usize) -> Result<(), String> {
    let mut mine = edits.iter().filter(|edit| edit.file == index).peekable();
    if mine.peek().is_none() {
        return Ok(());
    }
    let out = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| failed("open", path, &e))?;
    for edit in mine {
        out.write_all_at(&edit.bytes, edit.offset)
            .map_err(|e| failed("write", path, &e))?;
    }
    out.sync_all().map_err(|e| failed("write", path, &e))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_le_bytes(bytes.get(at..end)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    let end = at.checked_add(8)?;
    Some(u64::from_le_bytes(bytes.get(at..end)?.try_into().ok()?))
}

/// The load commands of a library, each with its kind.
fn commands(bytes: &[u8]) -> Option<Vec<(u32, &[u8])>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let size = usize::try_from(u32_at(bytes, at.checked_add(4)?)?).ok()?;
        let end = at.checked_add(size).filter(|_| size >= 8)?;
        found.push((u32_at(bytes, at)?, bytes.get(at..end)?));
        at = end;
    }
    Some(found)
}

/// The library that a load command names.
fn library_name(command: &[u8]) -> Option<&str> {
    let start = usize::try_from(u32_at(command, 8)?).ok()?;
    let name = command.get(start..)?;
    let end = name.iter().position(|byte| *byte == 0)?;
    std::str::from_utf8(name.get(..end)?).ok()
}

struct Image {
    /// `None` when the name is first already.
    renamed: Option<(u64, Vec<u8>)>,
    name: String,
    needs: Vec<String>,
}

impl Cache {
    fn open(dir: &Path) -> Result<Self, String> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(dir).map_err(|e| failed("read", dir, &e))? {
            let path = entry.map_err(|e| failed("read", dir, &e))?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let known = name.starts_with("dyld_sim_shared_cache_");
            let suffix = name.rsplit_once('.').map(|(_, suffix)| suffix);
            if known && suffix.is_none_or(|s| s.bytes().all(|b| b.is_ascii_digit())) {
                paths.push(path);
            }
        }
        // The main file has the shortest name and comes first.
        paths.sort();
        let files = paths
            .into_iter()
            .map(CacheFile::open)
            .collect::<Result<Vec<_>, _>>()?;
        if files.is_empty() {
            return Err(format!("no shared library cache in `{}`", dir.display()));
        }
        Ok(Self { files })
    }

    /// Where an address of the cache is stored.
    fn place(&self, address: u64) -> Result<(usize, u64), String> {
        for (index, file) in self.files.iter().enumerate() {
            for mapping in &file.mappings {
                if let Some(inside) = address
                    .checked_sub(mapping.address)
                    .filter(|inside| *inside < mapping.size)
                {
                    return Ok((index, mapping.offset.saturating_add(inside)));
                }
            }
        }
        Err(format!("address {address:#x} is not in the library cache"))
    }

    fn read(&self, address: u64, len: usize) -> Result<Vec<u8>, String> {
        let (index, offset) = self.place(address)?;
        let file = self.files.get(index).ok_or("missing cache file")?;
        file.read(offset, len)
    }

    fn image(&self, address: u64) -> Result<Image, String> {
        let bad = || format!("the library at {address:#x} in the cache is damaged");
        let header = self.read(address, 32)?;
        let size = u32_at(&header, 20).filter(|size| *size <= MAX_COUNT);
        let size = size.filter(|_| u32_at(&header, 0) == Some(MACH_HEADER_64));
        let size = usize::try_from(size.ok_or_else(bad)?).map_err(|e| e.to_string())?;
        let bytes = self.read(address.saturating_add(MACH_HEADER_SIZE), size)?;
        let list = commands(&bytes).ok_or_else(bad)?;
        let id = list.iter().position(|(kind, _)| *kind == LC_ID_DYLIB);
        let (_, id_bytes) = id.and_then(|at| list.get(at)).ok_or_else(bad)?;
        let name = library_name(id_bytes).ok_or_else(bad)?.to_owned();
        let needs = list
            .iter()
            .filter(|(kind, _)| LOADS.contains(kind))
            .filter_map(|(_, command)| library_name(command))
            .map(str::to_owned)
            .collect();
        let renamed = (id != Some(0)).then(|| {
            let mut ordered = id_bytes.to_vec();
            for (at, (_, command)) in list.iter().enumerate() {
                if Some(at) != id {
                    ordered.extend_from_slice(command);
                }
            }
            (address.saturating_add(MACH_HEADER_SIZE), ordered)
        });
        Ok(Image {
            renamed,
            name,
            needs,
        })
    }

    fn edits(&self) -> Result<Vec<Edit>, String> {
        let main = self.files.first().ok_or("missing cache file")?;
        let (offset, count) = main.table(IMAGES)?;
        let len = usize::try_from(count).map_err(|e| e.to_string())? * 32;
        let table = main.read(offset, len)?;
        let mut images = Vec::new();
        for entry in table.as_chunks::<32>().0 {
            images.push(self.image(u64_at(entry, 0).ok_or("short image table")?)?);
        }
        let mut edits = Vec::new();
        for (address, bytes) in images.iter().filter_map(|image| image.renamed.as_ref()) {
            let (file, offset) = self.place(*address)?;
            edits.push(Edit {
                file,
                offset,
                bytes: bytes.clone(),
            });
        }
        let info = u64_at(&main.read(PATCH_INFO_ADDRESS, 8)?, 0).unwrap_or_default();
        if info != 0 {
            self.order_clients(info, &load_order(&images), &mut edits)?;
        }
        Ok(edits)
    }

    /// Each library has a range of the client list. Libraries that programs load come first.
    fn order_clients(
        &self,
        info: u64,
        order: &HashMap<u32, usize>,
        edits: &mut Vec<Edit>,
    ) -> Result<(), String> {
        let info = self.read(info, 56)?;
        let field = |at| u64_at(&info, at).ok_or("short patch table");
        if !u32_at(&info, 0).is_some_and(|version| PATCH_VERSIONS.contains(&version)) {
            return Ok(());
        }
        let count = |at| {
            usize::try_from(field(at)?)
                .ok()
                .filter(|count| *count <= MAX_COUNT as usize)
                .ok_or("a patch table that is too large")
        };
        let images = self.read(field(8)?, count(16)? * 16)?;
        let clients = self.read(field(40)?, count(48)? * CLIENT_SIZE)?;
        let (file, start) = self.place(field(40)?)?;
        for image in images.as_chunks::<16>().0 {
            let first = u32_at(image, 0).ok_or("short patch table")? as usize * CLIENT_SIZE;
            let len = u32_at(image, 4).ok_or("short patch table")? as usize * CLIENT_SIZE;
            let range = first..first.saturating_add(len);
            let before = clients.get(range).ok_or("a client that does not exist")?;
            let mut list = before.as_chunks::<CLIENT_SIZE>().0.to_vec();
            list.sort_by_key(|client| {
                u32_at(client, 0)
                    .and_then(|index| order.get(&index).copied())
                    .unwrap_or(usize::MAX)
            });
            let bytes = list.concat();
            if bytes != before {
                edits.push(Edit {
                    file,
                    offset: start.saturating_add(first as u64),
                    bytes,
                });
            }
        }
        Ok(())
    }

    fn replace(&self, edits: &[Edit]) -> Result<(), String> {
        for (index, file) in self.files.iter().enumerate() {
            if !edits.iter().any(|edit| edit.file == index) {
                continue;
            }
            let copy = file.path.with_extension("ordered");
            let done = replace_file(&file.path, &copy, edits, index);
            if done.is_err() {
                drop(fs::remove_file(&copy));
                return done;
            }
        }
        Ok(())
    }
}

impl CacheFile {
    fn open(path: PathBuf) -> Result<Self, String> {
        let file = File::open(&path).map_err(|e| failed("open", &path, &e))?;
        let mut opened = Self {
            path,
            file,
            mappings: Vec::new(),
        };
        if !opened.read(0, 16)?.starts_with(MAGIC) {
            return Err(format!(
                "`{}` is not a library cache",
                opened.path.display()
            ));
        }
        let (offset, count) = opened.table(16)?;
        let len = usize::try_from(count).map_err(|e| e.to_string())? * 32;
        for entry in opened.read(offset, len)?.as_chunks::<32>().0 {
            let field = |at| u64_at(entry, at).ok_or("short mapping table");
            opened.mappings.push(Mapping {
                address: field(0)?,
                size: field(8)?,
                offset: field(16)?,
            });
        }
        Ok(opened)
    }

    fn read(&self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; len];
        self.file
            .read_exact_at(&mut bytes, offset)
            .map_err(|e| failed("read", &self.path, &e))?;
        Ok(bytes)
    }

    /// The offset and length of a table, from the header.
    fn table(&self, at: u64) -> Result<(u64, u32), String> {
        let bytes = self.read(at, 8)?;
        let offset = u32_at(&bytes, 0).ok_or("short header")?;
        let count = u32_at(&bytes, 4)
            .filter(|count| *count <= MAX_COUNT)
            .ok_or("a table that is too large")?;
        Ok((u64::from(offset), count))
    }
}

/// The place of each library that every program or every app loads.
fn load_order(images: &[Image]) -> HashMap<u32, usize> {
    let by_name: HashMap<&str, (u32, &Image)> = (0..)
        .zip(images)
        .map(|(index, image)| (image.name.as_str(), (index, image)))
        .collect();
    let mut order = HashMap::new();
    for root in ROOTS {
        let mut next = VecDeque::from([root]);
        while let Some(name) = next.pop_front() {
            let Some((index, image)) = by_name.get(name) else {
                continue;
            };
            let place = order.len();
            if !order.contains_key(index) {
                order.insert(*index, place);
                next.extend(image.needs.iter().map(String::as_str));
            }
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepare::tests::fresh_dir;

    const TEXT: u64 = 0x7ff8_0000_0000;
    const MORE: u64 = 0x7ff9_0000_0000;
    const SYSTEM: &str = "/usr/lib/libSystem.B.dylib";
    const KERNEL: &str = "/usr/lib/system/libsystem_kernel.dylib";
    const UIKIT: &str = "/System/Library/Frameworks/UIKit.framework/UIKit";

    fn put(bytes: &mut [u8], at: usize, new: &[u8]) {
        bytes[at..at + new.len()].copy_from_slice(new);
    }

    fn named(kind: u32, name: &str) -> Vec<u8> {
        let mut command = [kind, 0, 24, 2, 0, 0].map(u32::to_le_bytes).concat();
        command.extend_from_slice(name.as_bytes());
        command.resize((command.len() / 8 + 1) * 8, 0);
        let size = u32::try_from(command.len()).unwrap();
        put(&mut command, 4, &size.to_le_bytes());
        command
    }

    fn library(name: &str, needs: &[&str]) -> Vec<u8> {
        let segment = [0x19_u32, 16, 7, 7].map(u32::to_le_bytes).concat();
        let mut list = vec![segment, named(LC_ID_DYLIB, name)];
        list.extend(needs.iter().map(|need| named(LOADS[0], need)));
        let body = list.concat();
        let size = u32::try_from(body.len()).unwrap();
        let count = u32::try_from(list.len()).unwrap();
        let mut header = [MACH_HEADER_64, 7, 3, 6, count, size, 0, 0]
            .map(u32::to_le_bytes)
            .concat();
        header.extend(body);
        header
    }

    /// Four libraries in two files. All of them are clients of the kernel library.
    fn seed(dir: &Path) {
        let libraries = [
            (
                TEXT + 0x1000,
                library("/usr/lib/libunused.dylib", &[SYSTEM]),
            ),
            (TEXT + 0x1400, library(UIKIT, &[SYSTEM, "/gone.dylib"])),
            (MORE + 0x1000, library(KERNEL, &[])),
            (MORE + 0x1400, library(SYSTEM, &[KERNEL])),
        ];
        let mut files = [(TEXT, vec![0; 0x4000]), (MORE, vec![0; 0x4000])];
        for (start, bytes) in &mut files {
            put(bytes, 0, b"dyld_v1  x86_64\0");
            put(bytes, 16, &0x300_u32.to_le_bytes());
            put(bytes, 20, &1_u32.to_le_bytes());
            put(bytes, 0x300, &start.to_le_bytes());
            put(bytes, 0x308, &0x4000_u64.to_le_bytes());
            for (address, library) in &libraries {
                if let Some(at) = address.checked_sub(*start).filter(|at| *at < 0x4000) {
                    put(bytes, usize::try_from(at).unwrap(), library);
                }
            }
        }
        let main = &mut files[0].1;
        put(main, 0x1c0, &0x400_u32.to_le_bytes());
        put(main, 0x1c4, &4_u32.to_le_bytes());
        for (index, (address, _)) in libraries.iter().enumerate() {
            put(main, 0x400 + index * 32, &address.to_le_bytes());
        }
        // The patch table is in the other file. Library 2 has the clients 1 to 3 of the list.
        put(main, 152, &(MORE + 0x2000).to_le_bytes());
        let more = &mut files[1].1;
        put(more, 0x2000, &4_u32.to_le_bytes());
        for (at, value) in [(8, MORE + 0x2100), (16, 4), (40, MORE + 0x2200), (48, 4)] {
            put(more, 0x2000 + at, &value.to_le_bytes());
        }
        put(more, 0x2120, &[1_u32, 3].map(u32::to_le_bytes).concat());
        for (index, client) in [9_u32, 0, 1, 3].iter().enumerate() {
            let entry = [*client, client * 10, 5].map(u32::to_le_bytes).concat();
            put(more, 0x2200 + index * CLIENT_SIZE, &entry);
        }
        for (name, (_, bytes)) in ["", ".01"].iter().zip(files) {
            fs::write(
                dir.join(format!("dyld_sim_shared_cache_x86_64{name}")),
                bytes,
            )
            .unwrap();
        }
        fs::write(dir.join("dyld_sim_shared_cache_x86_64.map"), "text").unwrap();
    }

    fn check(dir: &Path) {
        let cache = Cache::open(dir).unwrap();
        assert_eq!(cache.files.len(), 2);
        assert_eq!(cache.edits().unwrap(), []);
        let header = cache.read(MORE + 0x1400, 32).unwrap();
        let size = usize::try_from(u32_at(&header, 20).unwrap()).unwrap();
        let bytes = cache.read(MORE + 0x1420, size).unwrap();
        let kinds = commands(&bytes).unwrap();
        // The other commands keep their order, and nothing is lost.
        let kinds: Vec<u32> = kinds.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, [LC_ID_DYLIB, 0x19, LOADS[0]]);
        let clients = cache.read(MORE + 0x2200, 4 * CLIENT_SIZE).unwrap();
        let clients: Vec<(u32, u32)> = clients
            .as_chunks::<CLIENT_SIZE>()
            .0
            .iter()
            .map(|c| (u32_at(c, 0).unwrap(), u32_at(c, 4).unwrap()))
            .collect();
        // 9 belongs to another library. libSystem is in every program, UIKit in every app.
        assert_eq!(clients, [(9, 90), (3, 30), (1, 10), (0, 0)]);
    }

    #[test]
    fn a_new_cache_is_ordered_in_place() {
        let dir = fresh_dir("order-new");
        seed(&dir);
        order_new(&dir).unwrap();
        check(&dir);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_installed_cache_gets_new_files_once() {
        use std::os::unix::fs::MetadataExt;
        let dir = fresh_dir("order-installed");
        seed(&dir);
        let main = dir.join("dyld_sim_shared_cache_x86_64");
        let set = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        set(&main, 0o444);
        set(&dir, 0o555);
        // A program that still has the old file open keeps it.
        let old = File::open(&main).unwrap();
        let first = old.metadata().unwrap();
        let mut before = vec![0; 0x4000];
        old.read_exact_at(&mut before, 0).unwrap();

        assert!(order_installed(&dir).unwrap());
        check(&dir);
        let after = fs::metadata(&main).unwrap();
        assert_ne!(after.ino(), first.ino());
        assert_eq!(after.mode(), first.mode());
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o555);
        let mut kept = vec![0; 0x4000];
        old.read_exact_at(&mut kept, 0).unwrap();
        assert_eq!(kept, before);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);

        assert!(!order_installed(&dir).unwrap());
        assert_eq!(fs::metadata(&main).unwrap().ino(), after.ino());
        set(&dir, 0o755);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn damaged_files_are_refused_and_stay_as_they_are() {
        let dir = fresh_dir("order-damaged");
        assert!(order_new(&dir).is_err());
        let main = dir.join("dyld_sim_shared_cache_x86_64");
        for (at, bytes) in [
            (0, &b"not a cache"[..]),
            (0x1c4, &[0xff; 4]),
            (0x400, &[1; 8]),
            (0x1000, &[0; 4]),
            (0x1014, &[0xff; 4]),
            (0x1024, &[0; 4]),
            (0x1024, &[0xf0; 4]),
        ] {
            seed(&dir);
            let mut damaged = fs::read(&main).unwrap();
            put(&mut damaged, at, bytes);
            fs::write(&main, &damaged).unwrap();
            assert!(order_installed(&dir).is_err(), "{at:#x}");
            assert_eq!(fs::read(&main).unwrap(), damaged);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
