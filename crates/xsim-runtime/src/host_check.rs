#![forbid(unsafe_code)]
//! What a simulator needs from the host's kernel and CPU, checked before anything is pulled or started.
//!
//! On an ARM64 host the runtime image is an ARM64 one. ARM64 simulator code runs directly. `x86_64` simulator code is
//! translated by the `FEXCore` library linked into the image's loader, which adds the two needs checked here: guest
//! memory is mapped at 4 KiB boundaries, and the Darwin commpage sits just below 2^47.

use std::fmt;
use std::fs;

use crate::guest_abi::{AbiGuestArch, AbiHostArch};

/// Page size an `x86_64` guest needs from the host: its segments and mappings are not aligned to more.
pub const X86_64_GUEST_PAGE_BYTES: u64 = 4096;
/// Address bits an `x86_64` guest needs on an ARM64 host. Its commpage alone is above what 47 bits leave free.
pub const X86_64_GUEST_ADDRESS_BITS: u32 = 48;

/// The host as far as running a simulator depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCpu {
    pub arch: AbiHostArch,
    pub page_bytes: u64,
    /// Bits of the address space a process gets.
    pub address_bits: u32,
}

/// Why this host cannot run something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostProblem {
    /// The runtime image is built for another architecture.
    ImagePlatform {
        image: String,
        host: AbiHostArch,
    },
    PageSize(u64),
    AddressBits(u32),
}

impl HostProblem {
    /// What the user can do about it.
    #[must_use]
    pub const fn remediation(&self) -> &'static str {
        match self {
            Self::ImagePlatform { .. } => {
                "Use a host of the image's architecture, or build a runtime image for this one and set XSIM_OCI_IMAGE to it when booting"
            }
            Self::PageSize(_) => {
                "Boot a kernel with 4 KiB pages (CONFIG_ARM64_4K_PAGES=y; `getconf PAGESIZE` prints 4096)"
            }
            Self::AddressBits(_) => {
                "Boot a kernel with 48-bit addresses (CONFIG_ARM64_VA_BITS_48=y)"
            }
        }
    }
}

impl HostProblem {
    /// The problem and its remediation as one error message.
    #[must_use]
    pub fn advice(&self) -> String {
        format!("{self}. {}", self.remediation())
    }
}

impl fmt::Display for HostProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ImagePlatform { image, host } => write!(
                f,
                "this xsim release has a runtime image for {image} only, and this host needs {}",
                oci_platform(*host)
            ),
            Self::PageSize(bytes) => write!(
                f,
                "x86_64 simulators need 4096-byte pages, and this kernel has {bytes}-byte pages"
            ),
            Self::AddressBits(bits) => write!(
                f,
                "x86_64 simulators need {X86_64_GUEST_ADDRESS_BITS}-bit addresses, and this kernel gives {bits}-bit ones"
            ),
        }
    }
}

impl std::error::Error for HostProblem {}

/// OCI platform of the runtime image a host needs.
#[must_use]
pub const fn oci_platform(host: AbiHostArch) -> &'static str {
    match host {
        AbiHostArch::X86_64 => "linux/amd64",
        AbiHostArch::Aarch64 => "linux/arm64",
    }
}

/// Architecture this binary was built for, which is the host's.
#[must_use]
pub const fn current_host_arch() -> AbiHostArch {
    if cfg!(target_arch = "aarch64") {
        AbiHostArch::Aarch64
    } else {
        AbiHostArch::X86_64
    }
}

/// Check that a runtime image for `image_platform` runs on `host`. Emulating the whole image is not an option: the
/// loader's fixed addresses are taken by the emulator.
///
/// # Errors
/// Returns [`HostProblem::ImagePlatform`] when the image is for another architecture.
pub fn check_image_platform(host: AbiHostArch, image_platform: &str) -> Result<(), HostProblem> {
    let wanted = oci_platform(host);
    // A variant such as `linux/arm64/v8` is the same architecture.
    let matches = image_platform
        .strip_prefix(wanted)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if matches {
        return Ok(());
    }
    Err(HostProblem::ImagePlatform {
        image: image_platform.to_owned(),
        host,
    })
}

/// Check that this machine can run simulators of architecture `guest`. Reads nothing on an `x86_64` host.
///
/// # Errors
/// Returns what is wrong and what to do about it.
pub fn check_current_host(guest: AbiGuestArch) -> Result<(), String> {
    if current_host_arch() == AbiHostArch::X86_64 {
        return Ok(());
    }
    HostCpu::detect()?
        .check_guest(guest)
        .map_err(|problem| problem.advice())
}

impl HostCpu {
    /// Read the host's properties.
    ///
    /// # Errors
    /// Returns a message when `/proc/self/maps` cannot be read or understood.
    pub fn detect() -> Result<Self, String> {
        let maps = fs::read_to_string("/proc/self/maps")
            .map_err(|e| format!("read /proc/self/maps failed: {e}"))?;
        let address_bits = address_bits_from_maps(&maps)
            .ok_or_else(|| "no mapping found in /proc/self/maps".to_owned())?;
        let page_bytes = u64::try_from(rustix::param::page_size())
            .map_err(|e| format!("page size out of range: {e}"))?;
        Ok(Self {
            arch: current_host_arch(),
            page_bytes,
            address_bits,
        })
    }

    /// Check that simulators of architecture `guest` can run here. Only `x86_64` ones on ARM64 need anything special.
    ///
    /// # Errors
    /// Returns the [`HostProblem`] that prevents it.
    pub const fn check_guest(self, guest: AbiGuestArch) -> Result<(), HostProblem> {
        match (self.arch, guest) {
            (AbiHostArch::Aarch64, AbiGuestArch::X86_64) => {}
            (AbiHostArch::X86_64, _) | (AbiHostArch::Aarch64, AbiGuestArch::Arm64) => return Ok(()),
        }
        if self.page_bytes != X86_64_GUEST_PAGE_BYTES {
            return Err(HostProblem::PageSize(self.page_bytes));
        }
        if self.address_bits < X86_64_GUEST_ADDRESS_BITS {
            return Err(HostProblem::AddressBits(self.address_bits));
        }
        Ok(())
    }
}

/// Bits of the highest address a process has mapped. The kernel puts the stack at the top of the address space, less a
/// random offset that is far smaller than half of it, so this is the address space's size.
fn address_bits_from_maps(maps: &str) -> Option<u32> {
    maps.lines()
        // The x86_64 vsyscall page is in the kernel's half.
        .filter(|line| !line.ends_with("[vsyscall]"))
        .filter_map(|line| {
            let (range, _) = line.split_once(' ')?;
            let (_, end) = range.split_once('-')?;
            u64::from_str_radix(end, 16).ok()
        })
        .max()
        .map(|end| end.saturating_sub(1).bit_width())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARM64: HostCpu = HostCpu {
        arch: AbiHostArch::Aarch64,
        page_bytes: 4096,
        address_bits: 48,
    };

    #[test]
    fn arm64_host_with_small_pages_and_48_bits_runs_both_guests() {
        assert_eq!(ARM64.check_guest(AbiGuestArch::X86_64), Ok(()));
        assert_eq!(ARM64.check_guest(AbiGuestArch::Arm64), Ok(()));
        let wider = HostCpu {
            address_bits: 52,
            ..ARM64
        };
        assert_eq!(wider.check_guest(AbiGuestArch::X86_64), Ok(()));
    }

    #[test]
    fn x86_64_guests_are_refused_on_large_pages_and_small_address_spaces() {
        for page_bytes in [8192, 16_384, 65_536] {
            let host = HostCpu {
                page_bytes,
                ..ARM64
            };
            let problem = host.check_guest(AbiGuestArch::X86_64).unwrap_err();
            assert_eq!(problem, HostProblem::PageSize(page_bytes));
            assert!(problem.to_string().contains(&page_bytes.to_string()));
            assert!(problem.remediation().contains("4 KiB"));
            assert_eq!(host.check_guest(AbiGuestArch::Arm64), Ok(()));
        }
        for address_bits in [39, 42, 47] {
            let host = HostCpu {
                address_bits,
                ..ARM64
            };
            let problem = host.check_guest(AbiGuestArch::X86_64).unwrap_err();
            assert_eq!(problem, HostProblem::AddressBits(address_bits));
            assert!(
                problem
                    .to_string()
                    .contains(&format!("gives {address_bits}-bit"))
            );
            assert!(problem.remediation().contains("VA_BITS_48"));
        }
    }

    #[test]
    fn x86_64_hosts_are_not_held_to_arm64_needs() {
        let host = HostCpu {
            arch: AbiHostArch::X86_64,
            page_bytes: 4096,
            address_bits: 47,
        };
        assert_eq!(host.check_guest(AbiGuestArch::X86_64), Ok(()));
        assert_eq!(host.check_guest(AbiGuestArch::Arm64), Ok(()));
    }

    #[test]
    fn image_platform_has_to_be_the_hosts() {
        for (host, own, other) in [
            (AbiHostArch::X86_64, "linux/amd64", "linux/arm64"),
            (AbiHostArch::Aarch64, "linux/arm64", "linux/amd64"),
        ] {
            assert_eq!(check_image_platform(host, own), Ok(()));
            assert_eq!(check_image_platform(host, &format!("{own}/v8")), Ok(()));
            for bad in [other, "", "linux", "linux/arm", "linux/amd64p32"] {
                let problem = check_image_platform(host, bad).unwrap_err();
                assert_eq!(
                    problem,
                    HostProblem::ImagePlatform {
                        image: bad.to_owned(),
                        host
                    }
                );
                assert!(problem.to_string().contains(own));
            }
        }
    }

    #[test]
    fn reads_address_bits_from_the_highest_user_mapping() {
        let arm64_48 = "\
aaaad5c40000-aaaad5c60000 r-xp 00000000 fd:01 1234 /usr/bin/xsim
ffff9a200000-ffff9a3a0000 r-xp 00000000 fd:01 99 /usr/lib/aarch64-linux-gnu/libc.so.6
ffffe3c60000-ffffe3c81000 rw-p 00000000 00:00 0 [stack]
";
        assert_eq!(address_bits_from_maps(arm64_48), Some(48));
        let arm64_39 = "7ff1a3c000-7ff1a5d000 rw-p 00000000 00:00 0 [stack]\n";
        assert_eq!(address_bits_from_maps(arm64_39), Some(39));
        let x86_64 = "\
7ffd11d2e000-7ffd11d4f000 rw-p 00000000 00:00 0 [stack]
ffffffffff600000-ffffffffff601000 --xp 00000000 00:00 0 [vsyscall]
";
        assert_eq!(address_bits_from_maps(x86_64), Some(47));
        let full = "fffffffdf000-1000000000000 rw-p 00000000 00:00 0 [stack]\n";
        assert_eq!(address_bits_from_maps(full), Some(48));
        for bad in ["", "garbage\n", "zz-yy rw-p\n", "1000 rw-p\n"] {
            assert_eq!(address_bits_from_maps(bad), None);
        }
    }

    #[test]
    fn detects_the_machine_the_tests_run_on() {
        let host = HostCpu::detect().unwrap();
        assert_eq!(host.arch, current_host_arch());
        assert!(host.page_bytes.is_power_of_two() && host.page_bytes >= 4096);
        assert!((36..=57).contains(&host.address_bits));
    }
}
