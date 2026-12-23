#![forbid(unsafe_code)]
//! Cross-architecture 2x2 matrix contracts, guest execution backends, and `ARM64` ISA discovery.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Mach-O `CPU_TYPE_X86_64` (`0x0100_0007`).
pub const MACHO_CPU_TYPE_X86_64: u32 = 0x0100_0007;
/// Mach-O `CPU_TYPE_ARM64` (`0x0100_000C`).
pub const MACHO_CPU_TYPE_ARM64: u32 = 0x0100_000C;
/// Mach-O `CPU_SUBTYPE_X86_64_ALL` (`3`).
pub const MACHO_CPU_SUBTYPE_X86_64_ALL: u32 = 3;
/// Mach-O `CPU_SUBTYPE_ARM64_ALL` (`0`).
pub const MACHO_CPU_SUBTYPE_ARM64_ALL: u32 = 0;
/// Mach-O `CPU_SUBTYPE_ARM64E` (`2`).
pub const MACHO_CPU_SUBTYPE_ARM64E: u32 = 2;

/// `x86_64` Darwin commpage 64-bit base (`0x0000_7FFF_FFE0_0000`).
pub const COMMPAGE64_BASE_X86_64: u64 = 0x0000_7FFF_FFE0_0000;
/// `arm64` Darwin commpage 64-bit base (`0x0000_000F_FFFF_C000`, fits 39-bit and 48-bit Linux VA).
pub const COMMPAGE64_BASE_ARM64: u64 = 0x0000_000F_FFFF_C000;

/// Host Linux CPU architecture where `xsim`, `xsim-gpud`, `xsim-serve`, and `xsim-viewer` run natively.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostArch {
    X86_64,
    Aarch64,
}

impl HostArch {
    /// Detect compile-time host CPU architecture.
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            Self::Aarch64
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            Self::X86_64
        }
    }

    /// Canonical lowercase architecture name (`"x86_64"` or `"aarch64"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    /// OCI platform triple (`"linux/amd64"` or `"linux/arm64"`).
    #[must_use]
    pub const fn oci_platform(self) -> &'static str {
        match self {
            Self::X86_64 => "linux/amd64",
            Self::Aarch64 => "linux/arm64",
        }
    }

    /// Rust target triple for native Linux host compilation.
    #[must_use]
    pub const fn rust_target(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64-unknown-linux-gnu",
            Self::Aarch64 => "aarch64-unknown-linux-gnu",
        }
    }

    /// Parse `"x86_64"`, `"amd64"`, `"aarch64"`, or `"arm64"`.
    ///
    /// # Errors
    /// Returns [`ArchError::UnknownHostArch`] for unrecognized strings.
    pub fn parse(raw: &str) -> Result<Self, ArchError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "x86_64" | "amd64" => Ok(Self::X86_64),
            "aarch64" | "arm64" => Ok(Self::Aarch64),
            _ => Err(ArchError::UnknownHostArch(raw.to_owned())),
        }
    }
}

impl fmt::Display for HostArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Target iOS Simulator Mach-O slice architecture running inside the OCI container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestArch {
    X86_64,
    Arm64,
}

impl GuestArch {
    /// Canonical Apple `SIMULATOR_ARCHS` slice name (`"x86_64"` or `"arm64"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Arm64 => "arm64",
        }
    }

    /// Mach-O `cputype` constant for thin/fat slice selection.
    #[must_use]
    pub const fn macho_cpu_type(self) -> u32 {
        match self {
            Self::X86_64 => MACHO_CPU_TYPE_X86_64,
            Self::Arm64 => MACHO_CPU_TYPE_ARM64,
        }
    }

    /// Expected `Mach-O` segment alignment in bytes (`4096` for `x86_64`, `16384` for `arm64`).
    #[must_use]
    pub const fn macho_slice_align_bytes(self) -> u64 {
        match self {
            Self::X86_64 => 4096,
            Self::Arm64 => 16_384,
        }
    }

    /// Darwin 64-bit commpage base address for this guest slice.
    #[must_use]
    pub const fn commpage64_base(self) -> u64 {
        match self {
            Self::X86_64 => COMMPAGE64_BASE_X86_64,
            Self::Arm64 => COMMPAGE64_BASE_ARM64,
        }
    }

    /// Parse `"x86_64"`, `"amd64"`, `"arm64"`, or `"aarch64"`.
    ///
    /// # Errors
    /// Returns [`ArchError::UnknownGuestArch`] for unrecognized strings.
    pub fn parse(raw: &str) -> Result<Self, ArchError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "x86_64" | "amd64" => Ok(Self::X86_64),
            "arm64" | "aarch64" => Ok(Self::Arm64),
            _ => Err(ArchError::UnknownGuestArch(raw.to_owned())),
        }
    }
}

impl fmt::Display for GuestArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Guest execution backend selected behind the OCI/IPC boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestExecutionBackend {
    /// Direct StackFlip Darling + `darlingserver` execution when host matches guest.
    NativeDarling,
    /// The `aarch64` runtime image with `FEXCore` (`FEX-Emu/FEX`, `MIT`) linked into the loader for `x86_64` guest code.
    FexUsermode,
    /// The `x86_64` runtime image with Dynarmic (`0BSD`) linked into the loader for `arm64` guest code.
    MldrArm64Jit,
    /// `QEMU` `v11.1.0` TCG (`qemu-aarch64`) instruction oracle and initial Cell 4 bringup lane.
    QemuTcgOracle,
}

impl GuestExecutionBackend {
    /// Canonical lowercase backend identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NativeDarling => "native_darling",
            Self::FexUsermode => "fex_usermode",
            Self::MldrArm64Jit => "mldr_arm64_jit",
            Self::QemuTcgOracle => "qemu_tcg_oracle",
        }
    }

    /// License identifier enforced for clean-room provenance boundaries.
    #[must_use]
    pub const fn license_id(self) -> &'static str {
        match self {
            Self::NativeDarling => "GPL-3.0",
            Self::FexUsermode => "MIT",
            Self::MldrArm64Jit => "0BSD OR Apache-2.0",
            Self::QemuTcgOracle => "GPL-2.0",
        }
    }

    /// Whether this backend executes guest instructions natively on the host CPU.
    #[must_use]
    pub const fn is_native(self) -> bool {
        matches!(self, Self::NativeDarling)
    }

    /// Parse backend identifier string.
    ///
    /// # Errors
    /// Returns [`ArchError::UnknownBackend`] if `raw` does not match a known backend.
    pub fn parse(raw: &str) -> Result<Self, ArchError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "native_darling" | "native" => Ok(Self::NativeDarling),
            "fex_usermode" | "fex" => Ok(Self::FexUsermode),
            "mldr_arm64_jit" | "dynarmic" | "digitalis" => Ok(Self::MldrArm64Jit),
            "qemu_tcg_oracle" | "qemu" => Ok(Self::QemuTcgOracle),
            _ => Err(ArchError::UnknownBackend(raw.to_owned())),
        }
    }
}

impl fmt::Display for GuestExecutionBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The 2x2 Host Linux Arch x Guest Simulator Slice Arch matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossArchCell {
    Cell1X64OnX64,
    Cell2X64OnArm64,
    Cell3Arm64OnArm64,
    Cell4Arm64OnX64,
}

impl CrossArchCell {
    /// Classify `(host, guest)` into one of the four matrix cells.
    #[must_use]
    pub const fn from_pair(host: HostArch, guest: GuestArch) -> Self {
        match (host, guest) {
            (HostArch::X86_64, GuestArch::X86_64) => Self::Cell1X64OnX64,
            (HostArch::Aarch64, GuestArch::X86_64) => Self::Cell2X64OnArm64,
            (HostArch::Aarch64, GuestArch::Arm64) => Self::Cell3Arm64OnArm64,
            (HostArch::X86_64, GuestArch::Arm64) => Self::Cell4Arm64OnX64,
        }
    }

    /// Host Linux CPU architecture for this cell.
    #[must_use]
    pub const fn host_arch(self) -> HostArch {
        match self {
            Self::Cell1X64OnX64 | Self::Cell4Arm64OnX64 => HostArch::X86_64,
            Self::Cell2X64OnArm64 | Self::Cell3Arm64OnArm64 => HostArch::Aarch64,
        }
    }

    /// Guest Simulator `Mach-O` slice architecture for this cell.
    #[must_use]
    pub const fn guest_arch(self) -> GuestArch {
        match self {
            Self::Cell1X64OnX64 | Self::Cell2X64OnArm64 => GuestArch::X86_64,
            Self::Cell3Arm64OnArm64 | Self::Cell4Arm64OnX64 => GuestArch::Arm64,
        }
    }

    /// Numeric matrix index (`1..=4`).
    #[must_use]
    pub const fn cell_number(self) -> u8 {
        match self {
            Self::Cell1X64OnX64 => 1,
            Self::Cell2X64OnArm64 => 2,
            Self::Cell3Arm64OnArm64 => 3,
            Self::Cell4Arm64OnX64 => 4,
        }
    }

    /// Default primary guest execution backend for this cell.
    #[must_use]
    pub const fn default_backend(self) -> GuestExecutionBackend {
        match self {
            Self::Cell1X64OnX64 | Self::Cell3Arm64OnArm64 => GuestExecutionBackend::NativeDarling,
            Self::Cell2X64OnArm64 => GuestExecutionBackend::FexUsermode,
            Self::Cell4Arm64OnX64 => GuestExecutionBackend::MldrArm64Jit,
        }
    }

    /// Whether `backend` is valid for this cell.
    #[must_use]
    pub const fn supports_backend(self, backend: GuestExecutionBackend) -> bool {
        matches!(
            (self, backend),
            (
                Self::Cell1X64OnX64 | Self::Cell3Arm64OnArm64,
                GuestExecutionBackend::NativeDarling,
            ) | (Self::Cell2X64OnArm64, GuestExecutionBackend::FexUsermode)
                | (
                    Self::Cell4Arm64OnX64,
                    GuestExecutionBackend::MldrArm64Jit | GuestExecutionBackend::QemuTcgOracle,
                )
        )
    }

    /// Validate `(self, backend)` pair cleanly.
    ///
    /// # Errors
    /// Returns [`ArchError::IncompatibleBackend`] when `backend` cannot execute on `self`.
    pub const fn validate_backend(self, backend: GuestExecutionBackend) -> Result<(), ArchError> {
        if self.supports_backend(backend) {
            Ok(())
        } else {
            Err(ArchError::IncompatibleBackend {
                cell: self,
                backend,
            })
        }
    }
}

/// Supported Linux host kernel page sizes relevant to `ARM64` and `FEX` qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPageSize {
    Page4K,
    Page16K,
    Page64K,
}

impl HostPageSize {
    /// Construct from runtime `sysconf(_SC_PAGESIZE)` byte count.
    ///
    /// # Errors
    /// Returns [`ArchError::UnsupportedPageSize`] for page sizes outside `4096`/`16384`/`65536`.
    pub const fn from_bytes(bytes: u64) -> Result<Self, ArchError> {
        match bytes {
            4096 => Ok(Self::Page4K),
            16_384 => Ok(Self::Page16K),
            65_536 => Ok(Self::Page64K),
            other => Err(ArchError::UnsupportedPageSize(other)),
        }
    }

    /// Page size in bytes.
    #[must_use]
    pub const fn bytes(self) -> u64 {
        match self {
            Self::Page4K => 4096,
            Self::Page16K => 16_384,
            Self::Page64K => 65_536,
        }
    }

    /// Log2 page shift stored in Darwin `_COMM_PAGE_USER_PAGE_SHIFT`.
    #[must_use]
    pub const fn page_shift(self) -> u8 {
        match self {
            Self::Page4K => 12,
            Self::Page16K => 14,
            Self::Page64K => 16,
        }
    }

    /// Whether `FEX` `x86_64` usermode requires a `4K` microVM (`muvm`/`krun`) on this host page size.
    #[must_use]
    pub const fn requires_fex_microvm_for_x64_guest(self) -> bool {
        !matches!(self, Self::Page4K)
    }
}

/// `ARM64` ISA features audited across iOS 26.5 and iOS 27+ simulator binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm64IsaFeature {
    BaseArmv80,
    Lse,
    Rcpc,
    Fp16,
    Jscvt,
    DotProd,
    Sha512Sha3,
    Fcma,
    Frintts,
    PAuth,
    Bti,
    Mte,
}

/// Truthful guest `ARM64` CPU feature advertisement (Rule 2: never advertise unimplemented features).
#[expect(
    clippy::struct_excessive_bools,
    reason = "explicit 1:1 ARM64 ISA capability flags"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruthfulArm64IsaProfile {
    pub lse: bool,
    pub rcpc: bool,
    pub fp16: bool,
    pub jscvt: bool,
    pub dotprod: bool,
    pub sha512_sha3: bool,
    pub fcma: bool,
    pub frintts: bool,
    pub pauth: bool,
    pub bti: bool,
    pub mte: bool,
}

impl TruthfulArm64IsaProfile {
    /// Clean-room baseline profile required by unmodified iOS 26.5 `arm64` slices (`MTE`/`PAuth`/`BTI` off unless real).
    #[must_use]
    pub const fn clean_room_v8_3_baseline() -> Self {
        Self {
            lse: true,
            rcpc: true,
            fp16: true,
            jscvt: true,
            dotprod: true,
            sha512_sha3: true,
            fcma: false,
            frintts: false,
            pauth: false,
            bti: false,
            mte: false,
        }
    }

    /// Query whether a specific [`Arm64IsaFeature`] is truthfully supported.
    #[must_use]
    pub const fn supports(self, feature: Arm64IsaFeature) -> bool {
        match feature {
            Arm64IsaFeature::BaseArmv80 => true,
            Arm64IsaFeature::Lse => self.lse,
            Arm64IsaFeature::Rcpc => self.rcpc,
            Arm64IsaFeature::Fp16 => self.fp16,
            Arm64IsaFeature::Jscvt => self.jscvt,
            Arm64IsaFeature::DotProd => self.dotprod,
            Arm64IsaFeature::Sha512Sha3 => self.sha512_sha3,
            Arm64IsaFeature::Fcma => self.fcma,
            Arm64IsaFeature::Frintts => self.frintts,
            Arm64IsaFeature::PAuth => self.pauth,
            Arm64IsaFeature::Bti => self.bti,
            Arm64IsaFeature::Mte => self.mte,
        }
    }
}

/// Validation errors for cross-architecture configuration and backend compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchError {
    UnknownHostArch(String),
    UnknownGuestArch(String),
    UnknownBackend(String),
    UnsupportedPageSize(u64),
    IncompatibleBackend {
        cell: CrossArchCell,
        backend: GuestExecutionBackend,
    },
}

impl fmt::Display for ArchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownHostArch(raw) => write!(f, "unknown host architecture {raw:?}"),
            Self::UnknownGuestArch(raw) => write!(f, "unknown guest architecture {raw:?}"),
            Self::UnknownBackend(raw) => write!(f, "unknown guest execution backend {raw:?}"),
            Self::UnsupportedPageSize(bytes) => {
                write!(
                    f,
                    "unsupported host page size {bytes}; expected 4096, 16384, or 65536"
                )
            }
            Self::IncompatibleBackend { cell, backend } => {
                write!(
                    f,
                    "backend {backend} is incompatible with cell {} ({} x {})",
                    cell.cell_number(),
                    cell.host_arch(),
                    cell.guest_arch()
                )
            }
        }
    }
}

impl std::error::Error for ArchError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_four_matrix_cells_and_rejects_incompatible_backends() {
        let c1 = CrossArchCell::from_pair(HostArch::X86_64, GuestArch::X86_64);
        let c2 = CrossArchCell::from_pair(HostArch::Aarch64, GuestArch::X86_64);
        let c3 = CrossArchCell::from_pair(HostArch::Aarch64, GuestArch::Arm64);
        let c4 = CrossArchCell::from_pair(HostArch::X86_64, GuestArch::Arm64);

        assert_eq!(c1.cell_number(), 1);
        assert_eq!(c1.default_backend(), GuestExecutionBackend::NativeDarling);
        assert_eq!(c2.cell_number(), 2);
        assert_eq!(c2.default_backend(), GuestExecutionBackend::FexUsermode);
        assert_eq!(c3.cell_number(), 3);
        assert_eq!(c3.default_backend(), GuestExecutionBackend::NativeDarling);
        assert_eq!(c4.cell_number(), 4);
        assert_eq!(c4.default_backend(), GuestExecutionBackend::MldrArm64Jit);
        assert!(
            c4.validate_backend(GuestExecutionBackend::QemuTcgOracle)
                .is_ok()
        );

        assert!(matches!(
            c2.validate_backend(GuestExecutionBackend::NativeDarling),
            Err(ArchError::IncompatibleBackend { .. })
        ));
        assert!(matches!(
            c4.validate_backend(GuestExecutionBackend::FexUsermode),
            Err(ArchError::IncompatibleBackend { .. })
        ));
        assert!(matches!(
            c1.validate_backend(GuestExecutionBackend::MldrArm64Jit),
            Err(ArchError::IncompatibleBackend { .. })
        ));
    }

    #[test]
    fn parses_arches_page_sizes_and_truthful_isa_profile() {
        assert_eq!(HostArch::parse("amd64"), Ok(HostArch::X86_64));
        assert_eq!(HostArch::parse("arm64"), Ok(HostArch::Aarch64));
        assert!(HostArch::parse("riscv64").is_err());

        assert_eq!(GuestArch::Arm64.macho_slice_align_bytes(), 16_384);
        assert_eq!(GuestArch::Arm64.commpage64_base(), COMMPAGE64_BASE_ARM64);
        assert_eq!(GuestArch::X86_64.commpage64_base(), COMMPAGE64_BASE_X86_64);

        let p4 = HostPageSize::from_bytes(4096).unwrap();
        let p16 = HostPageSize::from_bytes(16_384).unwrap();
        assert_eq!(p4.page_shift(), 12);
        assert!(!p4.requires_fex_microvm_for_x64_guest());
        assert_eq!(p16.page_shift(), 14);
        assert!(p16.requires_fex_microvm_for_x64_guest());
        assert!(HostPageSize::from_bytes(8192).is_err());

        let isa = TruthfulArm64IsaProfile::clean_room_v8_3_baseline();
        assert!(isa.supports(Arm64IsaFeature::Lse));
        assert!(isa.supports(Arm64IsaFeature::Rcpc));
        assert!(isa.supports(Arm64IsaFeature::Jscvt));
        assert!(!isa.supports(Arm64IsaFeature::Mte));
        assert!(!isa.supports(Arm64IsaFeature::PAuth));
    }

    #[test]
    fn rejects_unknown_guest_arch_and_execution_backends() {
        assert_eq!(GuestArch::parse("amd64"), Ok(GuestArch::X86_64));
        assert_eq!(GuestArch::parse("aarch64"), Ok(GuestArch::Arm64));
        assert!(matches!(
            GuestArch::parse("ppc64"),
            Err(ArchError::UnknownGuestArch(_))
        ));
        assert_eq!(
            GuestExecutionBackend::parse("native_darling"),
            Ok(GuestExecutionBackend::NativeDarling)
        );
        assert_eq!(
            GuestExecutionBackend::parse("fex"),
            Ok(GuestExecutionBackend::FexUsermode)
        );
        assert_eq!(
            GuestExecutionBackend::parse("mldr_arm64_jit"),
            Ok(GuestExecutionBackend::MldrArm64Jit)
        );
        assert_eq!(
            GuestExecutionBackend::parse("qemu_tcg_oracle"),
            Ok(GuestExecutionBackend::QemuTcgOracle)
        );
        assert!(matches!(
            GuestExecutionBackend::parse("box64"),
            Err(ArchError::UnknownBackend(_))
        ));
    }
}
