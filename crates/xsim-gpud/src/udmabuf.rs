//! Vendor-neutral `/dev/udmabuf` + `VK_EXT_external_memory_dma_buf` qualification and helpers.

use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// Linux `/dev/udmabuf` device path.
pub const UDMABUF_DEV_PATH: &str = "/dev/udmabuf";
/// `UDMABUF_FLAGS_CLOEXEC` from `<linux/udmabuf.h>`.
pub const UDMABUF_FLAGS_CLOEXEC: u32 = 0x01;
/// `_IOW('u', 0x42, struct udmabuf_create)` from `<linux/udmabuf.h>` (`24`-byte payload).
pub const IOCTL_UDMABUF_CREATE: u32 = 0x4018_7542;
/// `F_SEAL_SHRINK` flag expected by Linux kernel `/dev/udmabuf` validation.
const F_SEAL_SHRINK: libc::c_int = 0x0002;
const HOST_PAGE_SIZE_FALLBACK: u64 = 4096;

/// Binary ABI matching `<linux/udmabuf.h>` `struct udmabuf_create`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdmabufCreate {
    pub memfd: u32,
    pub flags: u32,
    pub offset: u64,
    pub size: u64,
}

/// GPU vendor classification governing `dma-buf` vs host-pointer import strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VendorGpuClass {
    Nvidia,
    AmdRadv,
    IntelAnv,
    Lavapipe,
    Unknown,
}

/// Host kernel `dma-buf` / `/dev/udmabuf` capability tier for one Vulkan vendor/driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalDmaBufSupport {
    /// Supports `VK_EXT_external_memory_dma_buf` AND coherent `/dev/udmabuf` promotion from `memfd`.
    CoherentAndUdmabuf,
    /// Supports direct external `dma-buf` FDs, while non-coherent `memfd` prefers host userptr/staging.
    ExternalDmaBufOnly,
    /// Software/unsupported Vulkan driver without external `dma-buf` memory import.
    Unsupported,
}

impl VendorGpuClass {
    /// Classify a physical device from Vulkan PCI `vendor_id` and `is_cpu`.
    #[must_use]
    pub const fn from_vendor_id(vendor_id: u32, is_cpu: bool) -> Self {
        if is_cpu || vendor_id == 0x10005 {
            return Self::Lavapipe;
        }
        match vendor_id {
            0x10de => Self::Nvidia,
            0x1002 => Self::AmdRadv,
            0x8086 => Self::IntelAnv,
            _ => Self::Unknown,
        }
    }

    /// Return vendor-specific `dma-buf` / `/dev/udmabuf` import qualification profile.
    #[must_use]
    pub const fn import_profile(self, coherent_shared_dma_buf: bool) -> VendorImportProfile {
        let dma_buf_support = match self {
            Self::Lavapipe => ExternalDmaBufSupport::Unsupported,
            Self::Unknown => {
                if coherent_shared_dma_buf {
                    ExternalDmaBufSupport::CoherentAndUdmabuf
                } else {
                    ExternalDmaBufSupport::Unsupported
                }
            }
            Self::Nvidia | Self::AmdRadv | Self::IntelAnv => {
                if coherent_shared_dma_buf {
                    ExternalDmaBufSupport::CoherentAndUdmabuf
                } else {
                    ExternalDmaBufSupport::ExternalDmaBufOnly
                }
            }
        };
        VendorImportProfile {
            vendor: self,
            dma_buf_support,
            allows_host_pointer_userptr_fallback: true,
            requires_strict_first_coherent_type: matches!(self, Self::Nvidia),
        }
    }
}

/// Vendor qualification parameters verified across NVIDIA, AMD RADV, Intel ANV, and Lavapipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorImportProfile {
    pub vendor: VendorGpuClass,
    pub dma_buf_support: ExternalDmaBufSupport,
    pub allows_host_pointer_userptr_fallback: bool,
    pub requires_strict_first_coherent_type: bool,
}

impl VendorImportProfile {
    /// Whether direct `VK_EXT_external_memory_dma_buf` FD import is supported.
    #[must_use]
    pub const fn supports_external_dma_buf(self) -> bool {
        !matches!(self.dma_buf_support, ExternalDmaBufSupport::Unsupported)
    }

    /// Whether sealed guest `memfd` allocations should attempt `/dev/udmabuf` promotion first.
    #[must_use]
    pub const fn prefers_udmabuf_for_memfd(self) -> bool {
        matches!(
            self.dma_buf_support,
            ExternalDmaBufSupport::CoherentAndUdmabuf
        )
    }
}

/// Ordered buffer import attempts selected for one host GPU vendor profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferImportStep {
    DirectDmaBuf,
    UdmabufFromMemfd,
    HostPointerUserptr,
    SharedCopyStaging,
}

/// Plan the deterministic fallback cascade for `vendor_profile` given `has_dmabuf_fd` and `has_shmem_fd`.
#[must_use]
pub fn plan_buffer_import_cascade(
    profile: VendorImportProfile,
    has_dmabuf_fd: bool,
    has_shmem_fd: bool,
) -> Vec<BufferImportStep> {
    let mut steps = Vec::with_capacity(3);
    if has_dmabuf_fd {
        if profile.supports_external_dma_buf() {
            steps.push(BufferImportStep::DirectDmaBuf);
        }
        return steps;
    }
    if has_shmem_fd {
        if profile.prefers_udmabuf_for_memfd() {
            steps.push(BufferImportStep::UdmabufFromMemfd);
        }
        if profile.allows_host_pointer_userptr_fallback {
            steps.push(BufferImportStep::HostPointerUserptr);
        }
        steps.push(BufferImportStep::SharedCopyStaging);
    }
    steps
}

/// Atomic telemetry counters tracking zero-copy `dma-buf`, `/dev/udmabuf`, and fallback imports.
#[derive(Debug, Default)]
pub struct ExternalImportMetrics {
    pub dmabuf_direct_imports: AtomicU64,
    pub udmabuf_promoted_imports: AtomicU64,
    pub host_pointer_imports: AtomicU64,
    pub coherence_fallbacks: AtomicU64,
    pub shared_copy_fallbacks: AtomicU64,
}

impl ExternalImportMetrics {
    /// Snapshot current import metrics as plain `u64` counters.
    #[must_use]
    pub fn snapshot(&self) -> ExternalImportSnapshot {
        ExternalImportSnapshot {
            dmabuf_direct_imports: self.dmabuf_direct_imports.load(Ordering::Relaxed),
            udmabuf_promoted_imports: self.udmabuf_promoted_imports.load(Ordering::Relaxed),
            host_pointer_imports: self.host_pointer_imports.load(Ordering::Relaxed),
            coherence_fallbacks: self.coherence_fallbacks.load(Ordering::Relaxed),
            shared_copy_fallbacks: self.shared_copy_fallbacks.load(Ordering::Relaxed),
        }
    }
}

/// Plain serializable snapshot of `ExternalImportMetrics`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExternalImportSnapshot {
    pub dmabuf_direct_imports: u64,
    pub udmabuf_promoted_imports: u64,
    pub host_pointer_imports: u64,
    pub coherence_fallbacks: u64,
    pub shared_copy_fallbacks: u64,
}

/// Query the runtime host page size (defaulting to `4096`).
#[must_use]
pub fn host_page_size() -> u64 {
    // SAFETY: `sysconf(_SC_PAGESIZE)` reads a static process constant.
    let pagesz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(pagesz)
        .unwrap_or(HOST_PAGE_SIZE_FALLBACK)
        .max(4096)
}

/// Open `/dev/udmabuf` (or custom `dev_path`) cleanly, returning truthful permission/absence errors.
///
/// # Errors
/// Returns an error string when the device node cannot be opened.
pub fn open_udmabuf_device(dev_path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(dev_path)
        .map_err(|e| format!("open {} failed: {e}", dev_path.display()))
}

/// Validate offset/size page alignment and `F_SEAL_SHRINK` on `memfd`, returning aligned size.
///
/// # Errors
/// Returns an error string if offset/size are misaligned, overflow, or lack `F_SEAL_SHRINK`.
pub fn validate_udmabuf_region(memfd: RawFd, offset: u64, size: u64) -> Result<u64, String> {
    if size == 0 {
        return Err("udmabuf region size must be non-zero".to_owned());
    }
    let page = host_page_size();
    if !offset.is_multiple_of(page) {
        return Err(format!(
            "udmabuf offset {offset} is not aligned to host page {page}"
        ));
    }
    if !size.is_multiple_of(page) {
        return Err(format!(
            "udmabuf size {size} is not aligned to host page {page}"
        ));
    }
    // SAFETY: `F_GET_SEALS` inspects file seals of valid open descriptor `memfd`.
    let seals = unsafe { libc::fcntl(memfd, libc::F_GET_SEALS) };
    if seals < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("memfd F_GET_SEALS failed: {err}"));
    }
    if (seals & F_SEAL_SHRINK) == 0 {
        return Err("udmabuf requires F_SEAL_SHRINK on source memfd".to_owned());
    }
    Ok(size)
}

/// Convert a sealed page-aligned `memfd` into a Linux `dma-buf` FD via `UDMABUF_CREATE`.
///
/// # Errors
/// Returns an error string when `/dev/udmabuf` cannot be opened, seals fail, or the ioctl fails.
pub fn create_udmabuf_from_memfd(
    dev_path: &Path,
    memfd: &OwnedFd,
    offset: u64,
    size: u64,
) -> Result<OwnedFd, String> {
    let raw_memfd = memfd.as_raw_fd();
    let _ = validate_udmabuf_region(raw_memfd, offset, size)?;
    let memfd_u32 = u32::try_from(raw_memfd).map_err(|_| format!("negative memfd {raw_memfd}"))?;
    let udmabuf_dev = open_udmabuf_device(dev_path)?;
    let mut req = UdmabufCreate {
        memfd: memfd_u32,
        flags: UDMABUF_FLAGS_CLOEXEC,
        offset,
        size,
    };
    let req_code = libc::Ioctl::from(IOCTL_UDMABUF_CREATE);
    // SAFETY: `udmabuf_dev` is an open `/dev/udmabuf` fd and `&raw mut req` points to `UdmabufCreate`.
    let dmabuf_raw = unsafe { libc::ioctl(udmabuf_dev.as_raw_fd(), req_code, &raw mut req) };
    if dmabuf_raw < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("UDMABUF_CREATE ioctl failed: {err}"));
    }
    // SAFETY: `dmabuf_raw >= 0` is a newly created owned `dma-buf` FD with `FD_CLOEXEC`.
    Ok(unsafe { OwnedFd::from_raw_fd(dmabuf_raw) })
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;

    use super::*;

    fn make_sealed_memfd(size: usize) -> OwnedFd {
        let name = c"xsim-udmabuf-test";
        // SAFETY: `name` is a static NUL-terminated string.
        let fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        assert!(fd >= 0);
        // SAFETY: `fd` is freshly created above.
        // SAFETY: `fd` was just returned by `memfd_create`.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let size_off = libc::off_t::try_from(size).unwrap();
        // SAFETY: `ftruncate` resizes valid open `owned` memfd.
        let rc = unsafe { libc::ftruncate(owned.as_raw_fd(), size_off) };
        assert_eq!(rc, 0);
        // SAFETY: `F_ADD_SEALS` seals valid `MFD_ALLOW_SEALING` memfd.
        let seal_rc = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_ADD_SEALS, F_SEAL_SHRINK) };
        assert_eq!(seal_rc, 0);
        owned
    }

    #[test]
    fn udmabuf_struct_matches_linux_uapi_layout() {
        assert_eq!(size_of::<UdmabufCreate>(), 24);
        assert_eq!(align_of::<UdmabufCreate>(), 8);
        assert_eq!(std::mem::offset_of!(UdmabufCreate, memfd), 0);
        assert_eq!(std::mem::offset_of!(UdmabufCreate, flags), 4);
        assert_eq!(std::mem::offset_of!(UdmabufCreate, offset), 8);
        assert_eq!(std::mem::offset_of!(UdmabufCreate, size), 16);
    }

    #[test]
    fn vendor_qualification_covers_nvidia_radv_anv_and_lavapipe() {
        let radv = VendorGpuClass::from_vendor_id(0x1002, false).import_profile(true);
        assert_eq!(radv.vendor, VendorGpuClass::AmdRadv);
        assert!(radv.prefers_udmabuf_for_memfd());
        assert_eq!(
            plan_buffer_import_cascade(radv, false, true),
            vec![
                BufferImportStep::UdmabufFromMemfd,
                BufferImportStep::HostPointerUserptr,
                BufferImportStep::SharedCopyStaging,
            ]
        );

        let anv_noncoherent = VendorGpuClass::from_vendor_id(0x8086, false).import_profile(false);
        assert_eq!(anv_noncoherent.vendor, VendorGpuClass::IntelAnv);
        assert!(!anv_noncoherent.prefers_udmabuf_for_memfd());
        assert_eq!(
            plan_buffer_import_cascade(anv_noncoherent, false, true),
            vec![
                BufferImportStep::HostPointerUserptr,
                BufferImportStep::SharedCopyStaging,
            ]
        );

        let nv = VendorGpuClass::from_vendor_id(0x10de, false).import_profile(true);
        assert!(nv.requires_strict_first_coherent_type);
        assert_eq!(
            plan_buffer_import_cascade(nv, true, false),
            vec![BufferImportStep::DirectDmaBuf]
        );

        let lp = VendorGpuClass::from_vendor_id(0x10005, true).import_profile(false);
        assert!(!lp.supports_external_dma_buf());
        assert_eq!(
            plan_buffer_import_cascade(lp, true, false),
            Vec::<BufferImportStep>::new()
        );
    }

    #[test]
    fn validates_udmabuf_alignment_and_seals_and_handles_missing_or_restricted_dev() {
        let page = usize::try_from(host_page_size()).unwrap();
        let unsealed_name: &CStr = c"xsim-unsealed";
        // SAFETY: static NUL-terminated name.
        let raw_unsealed = unsafe { libc::memfd_create(unsealed_name.as_ptr(), libc::MFD_CLOEXEC) };
        // SAFETY: `raw_unsealed` was freshly returned by `memfd_create` above.
        let unsealed = unsafe { OwnedFd::from_raw_fd(raw_unsealed) };
        assert!(validate_udmabuf_region(unsealed.as_raw_fd(), 0, page as u64).is_err());

        let sealed = make_sealed_memfd(page * 2);
        assert!(validate_udmabuf_region(sealed.as_raw_fd(), 0, 128).is_err());
        assert!(validate_udmabuf_region(sealed.as_raw_fd(), 1, page as u64).is_err());
        assert_eq!(
            validate_udmabuf_region(sealed.as_raw_fd(), 0, page as u64),
            Ok(page as u64)
        );

        let err = create_udmabuf_from_memfd(
            Path::new("/dev/nonexistent-udmabuf-test"),
            &sealed,
            0,
            page as u64,
        )
        .unwrap_err();
        assert!(err.contains("open"));
    }
}
