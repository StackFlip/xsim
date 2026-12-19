//! Warm the host page cache outside the guest memory cgroup, off the boot path.

use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use crate::config::ServeConfig;

/// Require 4 GiB of available host memory before reading a multi-GiB cache.
const MIN_MEM_AVAILABLE_KIB: u64 = 4 * 1024 * 1024;
/// Avoid fighting page reclaim on repeated boots of the same runtime.
const REFRESH_COOLDOWN: Duration = Duration::from_mins(5);
/// Reuse one 2 MiB allocation per worker and check for shutdown between reads.
const PREFETCH_CHUNK_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum PrefetchSummary {
    Completed { files: usize, bytes: u64 },
    SkippedLowMemory,
    SkippedAlreadyWarm,
    Aborted,
    IoError,
}

fn parse_mem_available_kib(meminfo: &str) -> Option<u64> {
    let value = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let mut fields = value.split_ascii_whitespace();
    let kib = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB") && fields.next().is_none()).then_some(kib)
}

/// Session sockets live one directory below the shared per-user socket root.
fn marker_root(socket: &Path) -> Option<&Path> {
    let dir = socket.parent()?;
    if dir
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"sim-"))
    {
        return dir.parent().or(Some(dir));
    }
    Some(dir)
}

fn marker_path_for(marker_root: &Path, cache_dir: &Path) -> PathBuf {
    // FNV-1a over native path bytes is stable across processes and Rust versions.
    let canonical = cache_dir.canonicalize().ok();
    let path = canonical.as_deref().unwrap_or(cache_dir);
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in path.as_os_str().as_encoded_bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    marker_root.join(format!(".dyld-prefetched-{hash:016x}"))
}

fn run_dyld_prefetch(
    cache_dir: &Path,
    marker_root: Option<&Path>,
    shutdown: &AtomicBool,
    min_mem_available_kib: u64,
    meminfo_override: Option<&str>,
) -> PrefetchSummary {
    if shutdown.load(Ordering::Relaxed) {
        return PrefetchSummary::Aborted;
    }
    let available = match meminfo_override {
        Some(text) => parse_mem_available_kib(text),
        None => fs::read_to_string("/proc/meminfo")
            .ok()
            .as_deref()
            .and_then(parse_mem_available_kib),
    };
    if available.is_none_or(|kib| kib < min_mem_available_kib) {
        return PrefetchSummary::SkippedLowMemory;
    }
    let marker = marker_root.map(|root| marker_path_for(root, cache_dir));
    with_marker(marker.as_deref(), |existing| {
        read_cache_if(cache_dir, shutdown, |path| !existing || cache_is_cold(path))
    })
}

/// Lock a stable sibling inode before checking or publishing completion.
/// The lock is released by the kernel even if a worker exits mid-prefetch.
fn with_marker(
    marker: Option<&Path>,
    warm: impl FnOnce(bool) -> io::Result<PrefetchSummary>,
) -> PrefetchSummary {
    let Some(path) = marker else {
        return warm(false).unwrap_or(PrefetchSummary::IoError);
    };
    let mut options = OpenOptions::new();
    options
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let Ok(file) = options.create(true).open(path.with_extension("lock")) else {
        return PrefetchSummary::IoError;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return PrefetchSummary::IoError;
    }
    if let Err(err) = file.try_lock() {
        return match err {
            fs::TryLockError::WouldBlock => PrefetchSummary::SkippedAlreadyWarm,
            fs::TryLockError::Error(_) => PrefetchSummary::IoError,
        };
    }
    let marker = match open_regular_file(path) {
        Ok(marker) => Some(marker),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        _ => return PrefetchSummary::IoError,
    };
    if let Some(marker) = &marker
        && let Ok(modified) = marker.metadata().and_then(|m| m.modified())
        && modified.elapsed().is_ok_and(|age| age < REFRESH_COOLDOWN)
    {
        return PrefetchSummary::SkippedAlreadyWarm;
    }
    let summary = warm(marker.is_some()).unwrap_or(PrefetchSummary::IoError);
    if matches!(summary, PrefetchSummary::Completed { files: 1.., .. }) {
        let publish = match marker {
            Some(marker) => marker.set_modified(SystemTime::now()),
            None => options.create_new(true).open(path).map(drop),
        };
        if publish.is_err() {
            return PrefetchSummary::IoError;
        }
    }
    summary
}

/// Sample up to 16 offsets. NOWAIT can also fail under contention, so
/// require a majority of misses before attempting a best-effort refresh.
#[cfg(any(target_os = "linux", test))]
fn needs_refresh(size: u64, mut probe: impl FnMut(u64) -> rustix::io::Result<usize>) -> bool {
    const SAMPLES: u64 = 16;
    let count = size.min(SAMPLES);
    let mut misses = 0;
    for i in 0..count {
        match probe(i * (size / count)) {
            Ok(1) => {}
            Err(rustix::io::Errno::AGAIN) => misses += 1,
            // On filesystems without NOWAIT preserve the existing marker policy.
            _ => return false,
        }
        if misses > count / 2 {
            return true;
        }
        if misses + (count - i - 1) <= count / 2 {
            break;
        }
    }
    false
}

fn open_regular_file(path: &Path) -> io::Result<fs::File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

#[cfg(not(target_os = "linux"))]
fn cache_is_cold(_path: &Path) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn cache_is_cold(path: &Path) -> bool {
    let Ok(file) = open_regular_file(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    needs_refresh(meta.len(), |offset| {
        let mut byte = [0];
        let mut bufs = [io::IoSliceMut::new(&mut byte)];
        rustix::io::preadv2(&file, &mut bufs, offset, rustix::io::ReadWriteFlags::NOWAIT)
    })
}

fn cache_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("dyld_sim_shared_cache_") else {
        return false;
    };
    let (arch, split) = rest
        .split_once('.')
        .map_or((rest, None), |(arch, n)| (arch, Some(n)));
    !arch.is_empty()
        && arch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && split.is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn cache_files(cache_dir: &Path, shutdown: &AtomicBool) -> io::Result<Vec<PathBuf>> {
    if !cache_dir.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(cache_dir)? {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(cache_name) && entry.path().symlink_metadata()?.is_file() {
            files.push(entry.path());
        }
    }
    files.sort_unstable_by(|a, b| {
        a.extension()
            .is_some()
            .cmp(&b.extension().is_some())
            .then_with(|| a.cmp(b))
    });
    Ok(files)
}

fn read_cache_if(
    cache_dir: &Path,
    shutdown: &AtomicBool,
    mut should_read: impl FnMut(&Path) -> bool,
) -> io::Result<PrefetchSummary> {
    let mut files = cache_files(cache_dir, shutdown)?;
    if !files.is_empty() {
        files.retain(|path| !shutdown.load(Ordering::Relaxed) && should_read(path));
        if files.is_empty() && !shutdown.load(Ordering::Relaxed) {
            return Ok(PrefetchSummary::SkippedAlreadyWarm);
        }
    }
    if shutdown.load(Ordering::Relaxed) {
        return Ok(PrefetchSummary::Aborted);
    }
    let (bases, splits) = files.split_at(files.partition_point(|p| p.extension().is_none()));
    let mut bytes = 0_u64;
    let workers = thread::available_parallelism()
        .map_or(2, usize::from)
        .clamp(2, 4)
        .min(splits.len());
    thread::scope(|scope| -> io::Result<()> {
        let mut jobs = Vec::with_capacity(workers);
        for index in 0..workers {
            let paths = splits.iter().skip(index).step_by(workers);
            jobs.push(
                thread::Builder::new().spawn_scoped(scope, move || read_files(paths, shutdown))?,
            );
        }
        // Keep the large base read on this worker while the splits stream.
        if !bases.is_empty() {
            bytes = read_files(bases.iter(), shutdown)?;
        }
        for job in jobs {
            bytes = bytes.saturating_add(
                job.join()
                    .map_err(|_| io::Error::other("prefetch worker failed"))??,
            );
        }
        Ok(())
    })?;
    if shutdown.load(Ordering::Relaxed) {
        return Ok(PrefetchSummary::Aborted);
    }
    Ok(PrefetchSummary::Completed {
        files: files.len(),
        bytes,
    })
}

fn read_files<'a>(
    paths: impl Iterator<Item = &'a PathBuf>,
    shutdown: &AtomicBool,
) -> io::Result<u64> {
    let mut buffer = vec![0_u8; PREFETCH_CHUNK_BYTES];
    let mut bytes = 0_u64;
    for path in paths {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(bytes);
        }
        // A path can change after enumeration. Never follow a replacement link or block on a FIFO.
        let mut file = open_regular_file(path)?;
        loop {
            if shutdown.load(Ordering::Relaxed) {
                return Ok(bytes);
            }
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            bytes = bytes.saturating_add(count as u64);
        }
    }
    Ok(bytes)
}

pub(crate) fn prefetch_enabled(value: Option<&str>) -> bool {
    !value.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

pub(crate) fn spawn_prefetch_thread(
    config: &ServeConfig,
    enabled: bool,
    shutdown: &Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    if !enabled {
        return None;
    }
    let dir = config.prefetch_dyld_dir.clone()?;
    let root = config
        .serve_socket
        .as_deref()
        .and_then(marker_root)
        .map(Path::to_owned);
    let shutdown = Arc::clone(shutdown);
    thread::Builder::new()
        .name("dyld-prefetch".to_owned())
        .spawn(move || {
            run_dyld_prefetch(
                &dir,
                root.as_deref(),
                &shutdown,
                MIN_MEM_AVAILABLE_KIB,
                None,
            );
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const ENOUGH: &str = "MemAvailable: 4194304 kB\n";
    const CACHE: &str = "dyld_sim_shared_cache_x86_64";

    fn fixture(name: &str) -> PathBuf {
        let root = PathBuf::from(format!("/tmp/xsim-prefetch-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        root
    }

    fn run(dir: &Path, root: &Path, shutdown: &AtomicBool) -> PrefetchSummary {
        run_dyld_prefetch(
            dir,
            Some(root),
            shutdown,
            MIN_MEM_AVAILABLE_KIB,
            Some(ENOUGH),
        )
    }

    #[test]
    fn mem_available_requires_a_kib_value() {
        assert_eq!(parse_mem_available_kib(ENOUGH), Some(MIN_MEM_AVAILABLE_KIB));
        assert_eq!(
            parse_mem_available_kib("MemFree: 99 kB\nMemAvailable:\t 1 kB"),
            Some(1)
        );
        for bad in [
            "MemFree: 3 kB",
            "MemAvailable: kB",
            "MemAvailable: -1 kB",
            "MemAvailable: 42 MB",
            "MemAvailable: foo kB",
            "MemAvailable: 42 kB extra",
        ] {
            assert_eq!(parse_mem_available_kib(bad), None);
        }
    }

    #[test]
    fn insufficient_or_unknown_memory_leaves_no_marker() {
        let root = fixture("memory");
        for meminfo in ["MemAvailable: 4194303 kB", "MemTotal: 99999999 kB"] {
            assert_eq!(
                run_dyld_prefetch(
                    &root,
                    Some(&root),
                    &AtomicBool::new(false),
                    MIN_MEM_AVAILABLE_KIB,
                    Some(meminfo)
                ),
                PrefetchSummary::SkippedLowMemory
            );
        }
        assert!(root.read_dir().unwrap().next().is_none());
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn markers_are_shared_across_session_sockets_and_keyed_by_canonical_path() {
        let root = Path::new("/run/xs");
        for sock in ["sim-a/serve.sock", "sim-b/serve.sock", "serve.sock"] {
            assert_eq!(marker_root(&root.join(sock)), Some(root));
        }
        let marker = root.join(".dyld-prefetched-af63a24c860189fe");
        assert_eq!(marker_path_for(root, Path::new("/")), marker);
        assert_eq!(marker_path_for(root, Path::new("/./")), marker);
    }

    #[test]
    fn reads_only_regular_cache_files_in_order_and_deduplicates() -> io::Result<()> {
        let root = fixture("filter");
        let dir = root.join("cache");
        fs::create_dir(&dir)?;
        let main = dir.join(CACHE);
        let split = dir.join(format!("{CACHE}.01"));
        fs::write(&split, b"split")?;
        fs::write(&main, vec![1; PREFETCH_CHUNK_BYTES + 1])?;
        let second = dir.join(format!("{CACHE}.02"));
        fs::write(&second, b"second")?;
        for suffix in [".map", ".a2s", ".symbols", ".01.map", ".", ".2a"] {
            fs::write(dir.join(format!("{CACHE}{suffix}")), b"skip")?;
        }
        fs::write(dir.join("dyld_sim_shared_cache_"), b"skip")?;
        fs::write(dir.join("other"), b"unrelated")?;
        fs::create_dir(dir.join(format!("{CACHE}.03")))?;
        symlink(&main, dir.join(format!("{CACHE}.04")))?;
        let stop = AtomicBool::new(false);
        assert_eq!(cache_files(&dir, &stop)?, [main, split, second]);
        assert_eq!(
            run(&dir, &root, &stop),
            PrefetchSummary::Completed {
                files: 3,
                bytes: PREFETCH_CHUNK_BYTES as u64 + 12
            }
        );
        fs::remove_dir_all(&dir)?;
        assert_eq!(run(&dir, &root, &stop), PrefetchSummary::SkippedAlreadyWarm);
        assert_eq!(
            run(&dir, &root, &AtomicBool::new(true)),
            PrefetchSummary::Aborted
        );
        assert!(marker_path_for(&root, &dir).exists());
        fs::remove_dir_all(root)
    }

    #[test]
    fn a_symlink_to_a_cache_directory_is_not_read() {
        let root = fixture("symlink");
        let dir = root.join("cache");
        let link = root.join("link");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(CACHE), b"data").unwrap();
        symlink(&dir, &link).unwrap();
        assert_eq!(marker_path_for(&root, &link), marker_path_for(&root, &dir));
        assert_eq!(
            run(&link, &root, &AtomicBool::new(false)),
            PrefetchSummary::IoError
        );
        assert!(!marker_path_for(&root, &dir).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn coordination_files_must_not_follow_symlinks() -> io::Result<()> {
        let root = fixture("coordination");
        let marker = marker_path_for(&root, &root);
        let target = root.join(CACHE);
        fs::write(&target, b"data")?;
        for link in [marker.with_extension("lock"), marker.clone()] {
            symlink(&target, &link)?;
            let result = with_marker(Some(&marker), |_| Ok(PrefetchSummary::Aborted));
            assert_eq!(result, PrefetchSummary::IoError);
            assert!(link.is_symlink());
            fs::remove_file(link)?;
        }
        fs::remove_dir_all(root)
    }

    #[test]
    fn residency_requires_a_majority_of_cold_samples_to_refresh() {
        let page = 4096;
        let size = 16 * page;
        assert!(!needs_refresh(size, |_| Ok(1)));
        assert!(!needs_refresh(size, |_| Err(rustix::io::Errno::NOSYS)));
        assert!(!needs_refresh(size, |_| Ok(0)));
        assert!(!needs_refresh(0, |_| Err(rustix::io::Errno::AGAIN)));
        for (missing, expected) in [(1, false), (8, false), (9, true), (16, true)] {
            let mut probes = 0;
            let cold = needs_refresh(size, |offset| {
                assert!(offset < size);
                assert_eq!(offset, probes * page);
                probes += 1;
                if offset < missing * page {
                    Err(rustix::io::Errno::AGAIN)
                } else {
                    Ok(1)
                }
            });
            assert_eq!(cold, expected);
            assert_eq!(probes, if expected { 9 } else { 8 + missing });
        }
    }

    #[test]
    fn old_marker_refreshes_only_evicted_files_and_excludes_concurrent_workers() -> io::Result<()> {
        let root = fixture("evicted");
        let marker = marker_path_for(&root, &root);
        let base = root.join(CACHE);
        let split = root.join(format!("{CACHE}.01"));
        fs::write(&base, b"main")?;
        fs::write(&split, b"split")?;
        fs::File::create(&marker)?.set_modified(std::time::UNIX_EPOCH)?;
        let stop = AtomicBool::new(false);
        let result = with_marker(Some(&marker), |existing| {
            assert!(existing);
            assert_eq!(
                with_marker(Some(&marker), |_| Ok(PrefetchSummary::IoError)),
                PrefetchSummary::SkippedAlreadyWarm
            );
            read_cache_if(&root, &stop, |path| path == split)
        });
        assert_eq!(result, PrefetchSummary::Completed { files: 1, bytes: 5 });
        assert!(marker.exists());
        // Fresh completion suppresses another scan even if the cache was
        // reclaimed immediately. Repeated boots must not fight reclaim.
        assert_eq!(
            with_marker(Some(&marker), |_| Ok(PrefetchSummary::IoError)),
            PrefetchSummary::SkippedAlreadyWarm
        );
        assert_eq!(
            read_cache_if(&root, &stop, |_| false)?,
            PrefetchSummary::SkippedAlreadyWarm
        );
        fs::remove_dir_all(root)
    }

    #[test]
    fn shutdown_after_claim_releases_marker_for_retry() {
        let root = fixture("shutdown");
        fs::write(root.join(CACHE), b"data").unwrap();
        let marker = marker_path_for(&root, &root);
        let stop = AtomicBool::new(false);
        let summary = with_marker(Some(&marker), |_| {
            assert!(!marker.exists());
            assert_eq!(
                with_marker(Some(&marker), |_| Ok(PrefetchSummary::IoError)),
                PrefetchSummary::SkippedAlreadyWarm
            );
            stop.store(true, Ordering::Relaxed);
            read_cache_if(&root, &stop, |_| true)
        });
        assert_eq!(summary, PrefetchSummary::Aborted);
        assert!(!marker.exists());
        stop.store(false, Ordering::Relaxed);
        assert_eq!(
            run(&root, &root, &stop),
            PrefetchSummary::Completed { files: 1, bytes: 4 }
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_refresh_keeps_completion_and_lock_identity() -> io::Result<()> {
        let root = fixture("retry");
        let marker = marker_path_for(&root, &root);
        fs::File::create(&marker)?.set_modified(std::time::UNIX_EPOCH)?;
        let lock = marker.with_extension("lock");
        let prior = fs::File::create(&lock)?;
        assert_eq!(
            with_marker(Some(&marker), |existing| {
                assert!(existing);
                Err(io::ErrorKind::Interrupted.into())
            }),
            PrefetchSummary::IoError
        );
        assert!(marker.exists());
        assert_eq!(marker.metadata()?.modified()?, std::time::UNIX_EPOCH);
        prior.try_lock().unwrap();
        assert_eq!(
            with_marker(Some(&marker), |_| Ok(PrefetchSummary::IoError)),
            PrefetchSummary::SkippedAlreadyWarm
        );
        fs::remove_dir_all(root)
    }

    #[test]
    fn missing_cache_does_not_poison_marker() {
        let root = fixture("missing");
        let dir = root.join("missing");
        assert_eq!(
            run(&dir, &root, &AtomicBool::new(false)),
            PrefetchSummary::IoError
        );
        assert!(!marker_path_for(&root, &dir).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worker_requires_both_a_cache_directory_and_enabled_prefetch() {
        let args = [
            "--display-socket",
            "/display",
            "--input-socket",
            "/input",
            "--serve-socket",
            "/serve",
        ];
        let mut config = crate::config::parse_serve_args(&args.map(str::to_owned)).unwrap();
        // Abort before any host memory or filesystem checks.
        let shutdown = Arc::new(AtomicBool::new(true));
        assert!(spawn_prefetch_thread(&config, true, &shutdown).is_none());
        config.prefetch_dyld_dir = Some(PathBuf::from("/cache"));
        assert!(spawn_prefetch_thread(&config, false, &shutdown).is_none());
        let worker = spawn_prefetch_thread(&config, true, &shutdown).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn prefetch_is_enabled_unless_explicitly_disabled() {
        for value in ["0", " FALSE ", "off", "No"] {
            assert!(!prefetch_enabled(Some(value)));
        }
        for value in [None, Some("1"), Some("true"), Some("unknown")] {
            assert!(prefetch_enabled(value));
        }
    }
}
