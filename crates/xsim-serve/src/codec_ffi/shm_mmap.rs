//! Read-only `mmap` of `frames.shm` so steady-state frame reads need no `stat`/`pread` syscalls.
//!
//! All `unsafe` for the shared-memory mapping lives in this module; callers use the safe
//! [`ShmMmap::open`] / [`ShmMmap::read_into`] API only.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::atomic::{Ordering, fence};

/// Read-only `MAP_SHARED` mapping of a whole `frames.shm` file.
#[derive(Debug)]
pub struct ShmMmap {
    base: NonNull<u8>,
    len: usize,
    ino: u64,
}

// SAFETY: The mapping is `PROT_READ` and never mutated through this handle; the pointer is only
// dereferenced for bounds-checked copies, so sharing or moving it across threads is sound.
unsafe impl Send for ShmMmap {}
// SAFETY: See `Send`; all access is through `&self` read-only copies.
unsafe impl Sync for ShmMmap {}

impl ShmMmap {
    /// Map the whole file at `path` read-only.
    ///
    /// # Errors
    /// Returns an `io::Error` if the file cannot be opened, is empty, or `mmap` fails.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let md = file.metadata()?;
        let len = usize::try_from(md.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frames.shm too large"))?;
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frames.shm is empty",
            ));
        }
        // SAFETY: `fd` is a live descriptor owned by `file` for the duration of the call, `len`
        // is its non-zero size, and a null hint lets the kernel choose the address. The mapping
        // outlives `file` by design (POSIX keeps it valid after the descriptor is closed).
        let raw = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let base = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned a null mapping"))?;
        Ok(Self {
            base,
            len,
            ino: std::os::unix::fs::MetadataExt::ino(&md),
        })
    }

    /// Mapped length in bytes (file size at map time).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Always `false`: empty files are rejected by [`Self::open`].
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Inode of the mapped file (diagnostic).
    #[must_use]
    pub const fn ino(&self) -> u64 {
        self.ino
    }

    /// Copy `dst.len()` bytes starting at `offset` into `dst`.
    ///
    /// Returns `None` when the range is not fully inside the mapping.
    #[must_use]
    pub fn read_into(&self, offset: u64, dst: &mut [u8]) -> Option<()> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(dst.len())?;
        if end > self.len {
            return None;
        }
        // The producer can update the mapping during a copy. Keep loads between
        // header checks without creating a shared Rust reference to mutable SHM.
        let src = self.base.as_ptr().wrapping_add(start);
        fence(Ordering::Acquire);
        // SAFETY: self keeps the mapping live, start..end is in bounds, and
        // caller-owned dst is writable and disjoint from this private address
        // range. The caller validates the sequence before using the bytes.
        unsafe { ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), dst.len()) };
        fence(Ordering::AcqRel);
        Some(())
    }
}

impl Drop for ShmMmap {
    fn drop(&mut self) {
        // SAFETY: `base`/`len` are exactly the region returned by `mmap` in `open`, and the
        // mapping is unmapped once because `Drop` runs once and no borrows outlive `self`.
        unsafe {
            let _rc = libc::munmap(self.base.as_ptr().cast::<libc::c_void>(), self.len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_file_and_bounds_checks_reads() {
        let path = std::path::PathBuf::from("/tmp")
            .join(format!("xsim-shm-mmap-{}.bin", std::process::id()));
        let data: Vec<u8> = (0..=255_u8).cycle().take(4096).collect();
        std::fs::write(&path, &data).unwrap();
        let map = ShmMmap::open(&path).unwrap();
        assert_eq!(map.len(), 4096);
        assert!(!map.is_empty());
        let mut buf = [0_u8; 16];
        map.read_into(100, &mut buf).unwrap();
        assert_eq!(&buf[..], &data[100..116]);
        assert!(map.read_into(4090, &mut buf).is_none());
        assert!(map.read_into(u64::MAX, &mut buf).is_none());
        let mut tail = [0_u8; 6];
        assert!(map.read_into(4090, &mut tail).is_some());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn rejects_empty_and_missing_files() {
        let path = std::path::PathBuf::from("/tmp")
            .join(format!("xsim-shm-empty-{}.bin", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        assert!(ShmMmap::open(&path).is_err());
        std::fs::remove_file(&path).ok();
        assert!(ShmMmap::open(&path).is_err());
    }
}
