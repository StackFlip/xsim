//! How much disk space simulators and runtimes take, for `simctl list --json` and `simctl runtime list`.
//!
//! Counting a runtime reads several hundred thousand files, and tools ask for the list of simulators all the
//! time. So the results are kept in `<state_dir>/disk-usage.json` and counted again only now and then.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "disk-usage.json";
/// A size of a simulator is counted again after this time.
const MAX_AGE_SECS: u64 = 600;
/// After this time, a list takes the old size of a simulator instead of counting again.
const BUDGET: Duration = Duration::from_millis(400);
const THREADS: usize = 8;
const BLOCK_BYTES: u64 = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Usage {
    bytes: u64,
    /// When it was counted, in seconds since 1970.
    counted_at: u64,
    /// What the folder held then. A runtime is counted again when this changes.
    version: String,
}

/// The known sizes, with what this command counted itself.
pub(crate) struct DiskUsage {
    file: PathBuf,
    known: BTreeMap<PathBuf, Usage>,
    changed: bool,
    now: u64,
    started: Instant,
}

impl DiskUsage {
    /// Read the known sizes. A missing or damaged file means that none is known.
    pub(crate) fn load(state_dir: &Path, now: u64) -> Self {
        let file = state_dir.join(FILE_NAME);
        let known = fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            file,
            known,
            changed: false,
            now,
            started: Instant::now(),
        }
    }

    /// The size of a folder that changes all the time, at most some minutes old. `None` if it does not exist.
    pub(crate) fn recent(&mut self, folder: &Path) -> Option<u64> {
        if let Some(usage) = self.known.get(folder) {
            let age = self.now.checked_sub(usage.counted_at);
            let fresh = age.is_some_and(|age| age < MAX_AGE_SECS);
            if folder.is_dir() && (fresh || self.started.elapsed() > BUDGET) {
                return Some(usage.bytes);
            }
        }
        self.count(folder, "")
    }

    /// The size of a folder that keeps its size as long as `version` is the same.
    pub(crate) fn fixed(&mut self, folder: &Path, version: &str) -> Option<u64> {
        match self.known.get(folder) {
            Some(usage) if usage.version == version => Some(usage.bytes),
            _ => self.count(folder, version),
        }
    }

    fn count(&mut self, folder: &Path, version: &str) -> Option<u64> {
        if !folder.is_dir() {
            self.changed |= self.known.remove(folder).is_some();
            return None;
        }
        let usage = Usage {
            bytes: size_of_tree(folder),
            counted_at: self.now,
            version: version.to_owned(),
        };
        let bytes = usage.bytes;
        self.known.insert(folder.to_owned(), usage);
        self.changed = true;
        Some(bytes)
    }

    /// Keep what this command counted. The next one counts again if this fails.
    pub(crate) fn save(mut self) {
        if !self.changed {
            return;
        }
        self.known.retain(|folder, _| folder.is_dir());
        let partial = self
            .file
            .with_extension(format!("json.tmp.{}", process::id()));
        let saved = serde_json::to_vec(&self.known)
            .map_err(std::io::Error::other)
            .and_then(|bytes| fs::write(&partial, bytes))
            .and_then(|()| fs::rename(&partial, &self.file));
        if saved.is_err() {
            drop(fs::remove_file(&partial));
        }
    }
}

/// The disk space of all files in `folder`. Links are not followed, and what cannot be read counts nothing.
fn size_of_tree(folder: &Path) -> u64 {
    let mut total = 0_u64;
    let mut level = vec![folder.to_owned()];
    // One level of folders after the other, each shared among the threads.
    while !level.is_empty() {
        let share = level.len().div_ceil(THREADS);
        let counted: Vec<_> = thread::scope(|scope| {
            let mut workers = Vec::with_capacity(THREADS);
            for folders in level.chunks(share) {
                workers.push(scope.spawn(|| read_folders(folders)));
            }
            workers
                .into_iter()
                .filter_map(|worker| worker.join().ok())
                .collect()
        });
        level.clear();
        for (bytes, folders) in counted {
            total = total.saturating_add(bytes);
            level.extend(folders);
        }
    }
    total
}

fn read_folders(folders: &[PathBuf]) -> (u64, Vec<PathBuf>) {
    let mut found = (0_u64, Vec::new());
    for folder in folders {
        let (bytes, inner) = read_folder(folder);
        found.0 = found.0.saturating_add(bytes);
        found.1.extend(inner);
    }
    found
}

/// The space of the files directly in `folder`, and its folders.
fn read_folder(folder: &Path) -> (u64, Vec<PathBuf>) {
    let mut total = 0_u64;
    let mut folders = Vec::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        total = total.saturating_add(meta.blocks().saturating_mul(BLOCK_BYTES));
        if meta.is_dir() {
            folders.push(entry.path());
        }
    }
    (total, folders)
}

/// A size as Apple's `runtime list` shows it: `7.9G`.
pub(crate) fn short_size(bytes: u64) -> String {
    let mut unit = 1_u64;
    let mut name = "B";
    for larger in ["K", "M", "G"] {
        if bytes / unit < 1024 {
            break;
        }
        unit *= 1024;
        name = larger;
    }
    if unit == 1 {
        return format!("{bytes}{name}");
    }
    // Rounded to tenths without floating point numbers.
    let tenths = (u128::from(bytes) * 10 + u128::from(unit) / 2) / u128::from(unit);
    format!("{}.{}{name}", tenths / 10, tenths % 10)
}

#[cfg(test)]
mod tests {
    use super::{DiskUsage, FILE_NAME, MAX_AGE_SECS, short_size};
    use std::fs;
    use std::path::PathBuf;

    fn fresh_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/xsim-usage-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(dir.join("data/a/b/c")).unwrap();
        dir
    }

    #[test]
    fn sizes_are_short() {
        assert_eq!(short_size(8_494_282_293), "7.9G");
        assert_eq!(short_size(0), "0B");
        assert_eq!(short_size(1023), "1023B");
        assert_eq!(short_size(1536), "1.5K");
        assert_eq!(short_size(5 << 20), "5.0M");
        assert_eq!(short_size(3 << 40), "3072.0G");
    }

    #[test]
    fn a_size_is_kept_and_counted_again_when_it_is_old() {
        let dir = fresh_dir("kept");
        let data = dir.join("data");
        fs::write(data.join("a/b/c/deep"), vec![1; 40_000]).unwrap();
        std::os::unix::fs::symlink("/usr", data.join("link")).unwrap();
        let mut usage = DiskUsage::load(&dir, 1000);
        let first = usage.recent(&data).unwrap();
        assert!((40_000..200_000).contains(&first), "{first}");
        usage.save();

        fs::write(data.join("more"), vec![1; 80_000]).unwrap();
        let mut soon = DiskUsage::load(&dir, 1000 + MAX_AGE_SECS - 1);
        assert_eq!(soon.recent(&data), Some(first));
        let mut later = DiskUsage::load(&dir, 1000 + MAX_AGE_SECS);
        assert!(later.recent(&data).unwrap() >= first + 80_000);
        // A clock that was set back does not keep a size forever.
        assert!(DiskUsage::load(&dir, 5).recent(&data).unwrap() > first);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_runtime_is_counted_again_when_it_changes() {
        let dir = fresh_dir("fixed");
        let data = dir.join("data");
        let mut usage = DiskUsage::load(&dir, 1);
        let first = usage.fixed(&data, "one").unwrap();
        fs::write(data.join("more"), vec![1; 80_000]).unwrap();
        assert_eq!(usage.fixed(&data, "one"), Some(first));
        assert!(usage.fixed(&data, "two").unwrap() > first);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_folders_and_damaged_files_do_no_harm() {
        let dir = fresh_dir("missing");
        fs::write(dir.join(FILE_NAME), "not json").unwrap();
        let mut usage = DiskUsage::load(&dir, 1);
        assert_eq!(usage.recent(&dir.join("nowhere")), None);
        assert!(usage.recent(&dir.join("data")).is_some());
        usage.save();
        fs::remove_dir_all(dir.join("data")).unwrap();
        let mut usage = DiskUsage::load(&dir, 2);
        assert_eq!(usage.recent(&dir.join("data")), None);
        usage.save();
        assert_eq!(fs::read_to_string(dir.join(FILE_NAME)).unwrap(), "{}");
        fs::remove_dir_all(dir).unwrap();
    }
}
