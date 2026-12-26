#![forbid(unsafe_code)]
//! Clean guest execution backend ABI behind the OCI/IPC seam (`x86_64` and `ARM64`).

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Current guest ABI schema identifier exchanged across the OCI/IPC boundary.
pub const GUEST_ABI_SCHEMA: &str = "xsim-guest-abi-v1";
/// `x86_64` Darwin 64-bit commpage base (`0x0000_7FFF_FFE0_0000`).
pub const X64_COMMPAGE64_BASE: u64 = 0x0000_7FFF_FFE0_0000;
/// `ARM64` Darwin 64-bit commpage base (`0x0000_000F_FFFF_C000`).
pub const ARM64_COMMPAGE64_BASE: u64 = 0x0000_000F_FFFF_C000;
/// Canonical `_PTHREAD_TSD_SLOT_MACH_THREAD_SELF` byte offset read by `dyld_sim`.
pub const DYLD_SIM_TPIDRRO_TSD_OFFSET: u32 = 0x18;

const A64_MRS_TPIDRRO_MASK: u32 = 0xFFFF_FFE0;
const A64_MRS_TPIDRRO_MATCH: u32 = 0xD53B_D060;
const A64_AND_TPIDRRO_MASK_48: u32 = 0x927D_B000;
const A64_AND_TPIDRRO_MASK_64: u32 = 0x927D_F000;
const A64_AND_IMM_REG_MASK: u32 = 0xFFFF_FC00;
const A64_LDR_UOFF_W_MASK: u32 = 0xFFC0_0000;
const A64_LDR_UOFF_W_MATCH: u32 = 0xB940_0000;
const A64_LDR_UOFF_X_MATCH: u32 = 0xF940_0000;

/// Host Linux CPU architecture executing native `xsim` host daemons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbiHostArch {
    X86_64,
    Aarch64,
}

impl AbiHostArch {
    /// Return canonical lowercase architecture name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

/// Guest Mach-O slice architecture executed inside the OCI boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbiGuestArch {
    X86_64,
    Arm64,
}

impl AbiGuestArch {
    /// Return canonical Apple `SIMULATOR_ARCHS` name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Arm64 => "arm64",
        }
    }

    /// Expected guest Mach-O segment alignment in bytes.
    #[must_use]
    pub const fn guest_page_bytes(self) -> u64 {
        match self {
            Self::X86_64 => 4096,
            Self::Arm64 => 16_384,
        }
    }

    /// Expected 64-bit Darwin commpage virtual address.
    #[must_use]
    pub const fn commpage_base(self) -> u64 {
        match self {
            Self::X86_64 => X64_COMMPAGE64_BASE,
            Self::Arm64 => ARM64_COMMPAGE64_BASE,
        }
    }
}

/// Guest execution backend selected behind the OCI/IPC boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestBackendKind {
    NativeDarling,
    /// The ARM64 image, whose loader has `FEXCore` linked in and translates only guest code.
    FexUsermode,
    /// The `x86_64` image, whose loader has Dynarmic linked in and translates only guest code.
    MldrArm64Jit,
    QemuTcgOracle,
}

impl GuestBackendKind {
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
}

/// Strategy supplying Darwin `TPIDRRO_EL0` (`0x18` TSD slot) to unmodified Apple `dyld_sim`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TpidrroEl0Strategy {
    /// `x86_64` guest uses GS/FS segment descriptors instead of `TPIDRRO_EL0`.
    NotApplicableX64,
    /// Cell 3 unprivileged stock `ARM64` Linux `SIGSEGV` fault decoder (`pc += 4`, zero patching).
    SigsegvFaultShim,
    /// Cell 3 kernel/prctl `TPIDRRO_EL0` programming when available.
    KernelOrPrctlSlot,
    /// Cell 4 JIT/QEMU direct per-thread `TPIDRRO_EL0` register slot injection.
    JitSlotInjected,
}

impl TpidrroEl0Strategy {
    /// Canonical lowercase identifier exported into `XSIM_TPIDRRO_STRATEGY`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotApplicableX64 => "not_applicable_x64",
            Self::SigsegvFaultShim => "sigsegv_fault_shim",
            Self::KernelOrPrctlSlot => "kernel_or_prctl_slot",
            Self::JitSlotInjected => "jit_slot_injected",
        }
    }
}

/// Truthful `ARM64` guest ISA capabilities advertised over the backend ABI.
#[expect(
    clippy::struct_excessive_bools,
    reason = "explicit 1:1 ARM64 ISA capability flags"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arm64IsaContract {
    pub lse: bool,
    pub rcpc: bool,
    pub fp16: bool,
    pub jscvt: bool,
    pub dotprod: bool,
    pub sha512_sha3: bool,
    pub pauth: bool,
    pub bti: bool,
    pub mte: bool,
}

impl Arm64IsaContract {
    /// Clean-room v8.1-v8.3 feature set required by iOS `arm64` slices (`Mte`/`PAuth`/`Bti` off unless proven).
    #[must_use]
    pub const fn clean_room_baseline() -> Self {
        Self {
            lse: true,
            rcpc: true,
            fp16: true,
            jscvt: true,
            dotprod: true,
            sha512_sha3: true,
            pauth: false,
            bti: false,
            mte: false,
        }
    }
}

/// Complete typed guest ABI contract passed into the OCI runtime container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestLaunchContract {
    pub schema: String,
    pub host_arch: AbiHostArch,
    pub guest_arch: AbiGuestArch,
    pub backend: GuestBackendKind,
    pub host_page_bytes: u64,
    pub guest_page_bytes: u64,
    pub commpage_base: u64,
    pub tpidrro_strategy: TpidrroEl0Strategy,
    pub signal_redzone_bytes: u32,
    pub patch_apple_text: bool,
    pub isa: Arm64IsaContract,
    pub ipc_socket_dir: PathBuf,
}

/// Errors validating a [`GuestLaunchContract`] or decoding a `TPIDRRO_EL0` fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestAbiError {
    UnsupportedSchema(String),
    AppleTextPatchingForbidden,
    InvalidHostPageBytes(u64),
    InvalidGuestPageBytes(u64),
    IncompatibleBackend {
        host: AbiHostArch,
        guest: AbiGuestArch,
        backend: GuestBackendKind,
    },
    InvalidTpidrroStrategy {
        guest: AbiGuestArch,
        strategy: TpidrroEl0Strategy,
    },
    InvalidCommpageBase {
        guest: AbiGuestArch,
        got: u64,
    },
    RelativeIpcSocketDir(PathBuf),
    NotTpidrroFault(&'static str),
}

impl fmt::Display for GuestAbiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema(s) => write!(f, "unsupported guest ABI schema {s:?}"),
            Self::AppleTextPatchingForbidden => {
                write!(f, "patch_apple_text must remain false (Rule 1 invariant)")
            }
            Self::InvalidHostPageBytes(p) => write!(f, "invalid host page size {p}"),
            Self::InvalidGuestPageBytes(p) => write!(f, "invalid guest page size {p}"),
            Self::IncompatibleBackend {
                host,
                guest,
                backend,
            } => write!(
                f,
                "backend {} invalid for {} host x {} guest",
                backend.as_str(),
                host.as_str(),
                guest.as_str()
            ),
            Self::InvalidTpidrroStrategy { guest, strategy } => write!(
                f,
                "TPIDRRO strategy {} invalid for {} guest",
                strategy.as_str(),
                guest.as_str()
            ),
            Self::InvalidCommpageBase { guest, got } => write!(
                f,
                "commpage base 0x{got:x} does not match {} expected 0x{:x}",
                guest.as_str(),
                guest.commpage_base()
            ),
            Self::RelativeIpcSocketDir(path) => {
                write!(f, "ipc_socket_dir must be absolute, got {}", path.display())
            }
            Self::NotTpidrroFault(reason) => write!(f, "not a dyld_sim TPIDRRO fault: {reason}"),
        }
    }
}

impl std::error::Error for GuestAbiError {}

impl GuestLaunchContract {
    /// Construct a validated default contract for `(host_arch, guest_arch, backend)`.
    ///
    /// # Errors
    /// Returns [`GuestAbiError`] if the host/guest/backend combination or paths are invalid.
    pub fn for_cell(
        host_arch: AbiHostArch,
        guest_arch: AbiGuestArch,
        backend: GuestBackendKind,
        host_page_bytes: u64,
        ipc_socket_dir: PathBuf,
    ) -> Result<Self, GuestAbiError> {
        let tpidrro_strategy = match (guest_arch, backend) {
            (AbiGuestArch::X86_64, _) => TpidrroEl0Strategy::NotApplicableX64,
            (AbiGuestArch::Arm64, GuestBackendKind::NativeDarling) => {
                TpidrroEl0Strategy::SigsegvFaultShim
            }
            (
                AbiGuestArch::Arm64,
                GuestBackendKind::MldrArm64Jit | GuestBackendKind::QemuTcgOracle,
            ) => TpidrroEl0Strategy::JitSlotInjected,
            (AbiGuestArch::Arm64, GuestBackendKind::FexUsermode) => {
                return Err(GuestAbiError::IncompatibleBackend {
                    host: host_arch,
                    guest: guest_arch,
                    backend,
                });
            }
        };
        let signal_redzone_bytes = match guest_arch {
            AbiGuestArch::X86_64 => 128,
            AbiGuestArch::Arm64 => 0,
        };
        let contract = Self {
            schema: GUEST_ABI_SCHEMA.to_owned(),
            host_arch,
            guest_arch,
            backend,
            host_page_bytes,
            guest_page_bytes: guest_arch.guest_page_bytes(),
            commpage_base: guest_arch.commpage_base(),
            tpidrro_strategy,
            signal_redzone_bytes,
            patch_apple_text: false,
            isa: Arm64IsaContract::clean_room_baseline(),
            ipc_socket_dir,
        };
        contract.validate()?;
        Ok(contract)
    }

    /// Validate all ABI, page-size, commpage, and clean-room invariants.
    ///
    /// # Errors
    /// Returns [`GuestAbiError`] on any invalid field or forbidden patching flag.
    pub fn validate(&self) -> Result<(), GuestAbiError> {
        if self.schema != GUEST_ABI_SCHEMA {
            return Err(GuestAbiError::UnsupportedSchema(self.schema.clone()));
        }
        if self.patch_apple_text {
            return Err(GuestAbiError::AppleTextPatchingForbidden);
        }
        if !matches!(self.host_page_bytes, 4096 | 16_384 | 65_536) {
            return Err(GuestAbiError::InvalidHostPageBytes(self.host_page_bytes));
        }
        if self.guest_page_bytes != self.guest_arch.guest_page_bytes() {
            return Err(GuestAbiError::InvalidGuestPageBytes(self.guest_page_bytes));
        }
        if self.commpage_base != self.guest_arch.commpage_base() {
            return Err(GuestAbiError::InvalidCommpageBase {
                guest: self.guest_arch,
                got: self.commpage_base,
            });
        }
        if !self.ipc_socket_dir.is_absolute() {
            return Err(GuestAbiError::RelativeIpcSocketDir(
                self.ipc_socket_dir.clone(),
            ));
        }
        validate_cell_pair(self.host_arch, self.guest_arch, self.backend)?;
        validate_tpidrro_strategy(self.guest_arch, self.tpidrro_strategy)
    }

    /// Export deterministic container environment variables across the OCI seam.
    ///
    /// # Errors
    /// Returns [`GuestAbiError`] if contract validation fails.
    pub fn to_container_env(&self) -> Result<BTreeMap<String, String>, GuestAbiError> {
        self.validate()?;
        let mut env = BTreeMap::new();
        env.insert("XSIM_GUEST_ABI_SCHEMA".to_owned(), self.schema.clone());
        env.insert(
            "XSIM_HOST_ARCH".to_owned(),
            self.host_arch.as_str().to_owned(),
        );
        env.insert(
            "XSIM_GUEST_ARCH".to_owned(),
            self.guest_arch.as_str().to_owned(),
        );
        env.insert(
            "XSIM_GUEST_BACKEND".to_owned(),
            self.backend.as_str().to_owned(),
        );
        env.insert(
            "XSIM_HOST_PAGE_BYTES".to_owned(),
            self.host_page_bytes.to_string(),
        );
        env.insert(
            "XSIM_GUEST_PAGE_BYTES".to_owned(),
            self.guest_page_bytes.to_string(),
        );
        env.insert(
            "XSIM_COMMPAGE_BASE".to_owned(),
            format!("0x{:x}", self.commpage_base),
        );
        env.insert(
            "XSIM_TPIDRRO_STRATEGY".to_owned(),
            self.tpidrro_strategy.as_str().to_owned(),
        );
        env.insert(
            "XSIM_SIGNAL_REDZONE_BYTES".to_owned(),
            self.signal_redzone_bytes.to_string(),
        );
        env.insert(
            "SIMULATOR_ARCHS".to_owned(),
            self.guest_arch.as_str().to_owned(),
        );
        Ok(env)
    }
}

const fn validate_cell_pair(
    host: AbiHostArch,
    guest: AbiGuestArch,
    backend: GuestBackendKind,
) -> Result<(), GuestAbiError> {
    let ok = matches!(
        (host, guest, backend),
        (
            AbiHostArch::X86_64,
            AbiGuestArch::X86_64,
            GuestBackendKind::NativeDarling
        ) | (
            AbiHostArch::Aarch64,
            AbiGuestArch::X86_64,
            GuestBackendKind::FexUsermode
        ) | (
            AbiHostArch::Aarch64,
            AbiGuestArch::Arm64,
            GuestBackendKind::NativeDarling
        ) | (
            AbiHostArch::X86_64,
            AbiGuestArch::Arm64,
            GuestBackendKind::MldrArm64Jit | GuestBackendKind::QemuTcgOracle,
        )
    );
    if ok {
        Ok(())
    } else {
        Err(GuestAbiError::IncompatibleBackend {
            host,
            guest,
            backend,
        })
    }
}

const fn validate_tpidrro_strategy(
    guest: AbiGuestArch,
    strategy: TpidrroEl0Strategy,
) -> Result<(), GuestAbiError> {
    let ok = matches!(
        (guest, strategy),
        (AbiGuestArch::X86_64, TpidrroEl0Strategy::NotApplicableX64)
            | (
                AbiGuestArch::Arm64,
                TpidrroEl0Strategy::SigsegvFaultShim
                    | TpidrroEl0Strategy::KernelOrPrctlSlot
                    | TpidrroEl0Strategy::JitSlotInjected,
            )
    );
    if ok {
        Ok(())
    } else {
        Err(GuestAbiError::InvalidTpidrroStrategy { guest, strategy })
    }
}

/// Decoded action for Cell 3 `SIGSEGV` fault handler on unmodified `dyld_sim` `TPIDRRO_EL0` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TpidrroFaultAction {
    pub base_reg: u8,
    pub dst_reg: u8,
    pub tsd_byte_offset: u32,
    pub load_width_bits: u8,
    pub advance_pc_bytes: u8,
}

/// Decode and validate a `SIGSEGV` caused by `dyld_sim` dereferencing `TPIDRRO_EL0 == 0`.
///
/// Recognizes the exact sequence observed in unmodified `dyld_sim`:
/// `mrs xN, TPIDRRO_EL0` (`0xD53BD060 | Rn`), optional `and xN, xN, #0xfffffffffff8`
/// (`0x927DB000` / `0x927DF000`), and `ldr wM/xM, [xN, #imm]` (`0xB9400000` / `0xF9400000`).
///
/// # Errors
/// Returns [`GuestAbiError::NotTpidrroFault`] if the fault address, register, or opcode does not match.
pub fn decode_arm64_tpidrro_fault_step(
    fault_addr: u64,
    prior_insns: &[u32],
    fault_insn: u32,
) -> Result<TpidrroFaultAction, GuestAbiError> {
    if fault_addr >= 4096 {
        return Err(GuestAbiError::NotTpidrroFault(
            "fault address outside null page",
        ));
    }
    let (width_bits, scale) = if (fault_insn & A64_LDR_UOFF_W_MASK) == A64_LDR_UOFF_W_MATCH {
        (32_u8, 4_u32)
    } else if (fault_insn & A64_LDR_UOFF_W_MASK) == A64_LDR_UOFF_X_MATCH {
        (64_u8, 8_u32)
    } else {
        return Err(GuestAbiError::NotTpidrroFault(
            "faulting instruction is not unsigned-offset LDR W/X",
        ));
    };

    let imm12 = (fault_insn >> 10) & 0x0FFF;
    let byte_offset = imm12.saturating_mul(scale);
    if u64::from(byte_offset) != fault_addr {
        return Err(GuestAbiError::NotTpidrroFault(
            "fault_addr does not match LDR immediate offset",
        ));
    }

    let base_reg = u8::try_from((fault_insn >> 5) & 0x1F).unwrap_or(31);
    let dst_reg = u8::try_from(fault_insn & 0x1F).unwrap_or(31);
    if base_reg == 31 || dst_reg == 31 {
        return Err(GuestAbiError::NotTpidrroFault(
            "SP/XZR invalid for TSD load",
        ));
    }

    if !trace_tpidrro_origin(prior_insns, base_reg) {
        return Err(GuestAbiError::NotTpidrroFault(
            "prior instructions do not originate from MRS TPIDRRO_EL0",
        ));
    }

    Ok(TpidrroFaultAction {
        base_reg,
        dst_reg,
        tsd_byte_offset: byte_offset,
        load_width_bits: width_bits,
        advance_pc_bytes: 4,
    })
}

fn trace_tpidrro_origin(prior_insns: &[u32], target_reg: u8) -> bool {
    let mut tracked_reg = target_reg;
    let mut allow_and = true;
    for &insn in prior_insns.iter().rev().take(2) {
        if (insn & A64_MRS_TPIDRRO_MASK) == A64_MRS_TPIDRRO_MATCH {
            let rt = u8::try_from(insn & 0x1F).unwrap_or(31);
            return rt == tracked_reg;
        }
        let masked_and = insn & A64_AND_IMM_REG_MASK;
        if allow_and
            && (masked_and == A64_AND_TPIDRRO_MASK_48 || masked_and == A64_AND_TPIDRRO_MASK_64)
        {
            let rd = u8::try_from(insn & 0x1F).unwrap_or(31);
            let rn = u8::try_from((insn >> 5) & 0x1F).unwrap_or(31);
            if rd != tracked_reg {
                return false;
            }
            tracked_reg = rn;
            allow_and = false;
            continue;
        }
        return false;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_guest_launch_contracts_for_all_four_cells() {
        let c1 = GuestLaunchContract::for_cell(
            AbiHostArch::X86_64,
            AbiGuestArch::X86_64,
            GuestBackendKind::NativeDarling,
            4096,
            PathBuf::from("/run/xsim"),
        )
        .unwrap();
        assert_eq!(c1.signal_redzone_bytes, 128);
        assert_eq!(c1.tpidrro_strategy, TpidrroEl0Strategy::NotApplicableX64);

        let c2 = GuestLaunchContract::for_cell(
            AbiHostArch::Aarch64,
            AbiGuestArch::X86_64,
            GuestBackendKind::FexUsermode,
            4096,
            PathBuf::from("/run/xsim"),
        )
        .unwrap();
        let c2_env = c2.to_container_env().unwrap();
        assert_eq!(
            c2_env.get("SIMULATOR_ARCHS").map(String::as_str),
            Some("x86_64")
        );

        let c3 = GuestLaunchContract::for_cell(
            AbiHostArch::Aarch64,
            AbiGuestArch::Arm64,
            GuestBackendKind::NativeDarling,
            16_384,
            PathBuf::from("/run/xsim"),
        )
        .unwrap();
        assert_eq!(c3.tpidrro_strategy, TpidrroEl0Strategy::SigsegvFaultShim);
        assert_eq!(c3.commpage_base, ARM64_COMMPAGE64_BASE);

        let mut c4 = GuestLaunchContract::for_cell(
            AbiHostArch::X86_64,
            AbiGuestArch::Arm64,
            GuestBackendKind::MldrArm64Jit,
            4096,
            PathBuf::from("/run/xsim"),
        )
        .unwrap();
        assert_eq!(c4.tpidrro_strategy, TpidrroEl0Strategy::JitSlotInjected);
        c4.patch_apple_text = true;
        assert_eq!(
            c4.validate(),
            Err(GuestAbiError::AppleTextPatchingForbidden)
        );
    }

    #[test]
    fn decodes_dyld_sim_tpidrro_fault_and_rejects_unrelated_faults() {
        // Exact clang/llvm-objdump encoding of:
        // mrs x8, TPIDRRO_EL0; and x8, x8, #0xfffffffffff8; ldr w8, [x8, #0x18]
        let mrs_x8 = 0xD53B_D068_u32;
        let and_x8 = 0x927D_B108_u32;
        let ldr_w8 = 0xB940_1908_u32;

        let action = decode_arm64_tpidrro_fault_step(0x18, &[mrs_x8, and_x8], ldr_w8).unwrap();
        assert_eq!(
            action,
            TpidrroFaultAction {
                base_reg: 8,
                dst_reg: 8,
                tsd_byte_offset: 0x18,
                load_width_bits: 32,
                advance_pc_bytes: 4,
            }
        );

        // Also accept direct mrs x0, TPIDRRO_EL0 -> ldr w0, [x0, #0x18]
        let mrs_x0 = 0xD53B_D060_u32;
        let ldr_w0 = 0xB940_1800_u32;
        let direct = decode_arm64_tpidrro_fault_step(0x18, &[mrs_x0], ldr_w0).unwrap();
        assert_eq!(direct.base_reg, 0);

        // Reject high fault address, mismatched offset, STR instruction, or unrelated prior op
        assert!(decode_arm64_tpidrro_fault_step(0x10000, &[mrs_x8, and_x8], ldr_w8).is_err());
        assert!(decode_arm64_tpidrro_fault_step(0x20, &[mrs_x8, and_x8], ldr_w8).is_err());
        let str_w8 = 0xB900_1908_u32;
        assert!(decode_arm64_tpidrro_fault_step(0x18, &[mrs_x8, and_x8], str_w8).is_err());
        let nop = 0xD503_201F_u32;
        assert!(decode_arm64_tpidrro_fault_step(0x18, &[nop, nop], ldr_w8).is_err());

        // Reject clobbering or intervening unrelated instruction between `mrs` and `ldr`.
        let movz_x8_0 = 0xD280_0008_u32;
        assert!(decode_arm64_tpidrro_fault_step(0x18, &[mrs_x8, movz_x8_0], ldr_w8).is_err());
        assert!(decode_arm64_tpidrro_fault_step(0x18, &[mrs_x8, nop], ldr_w8).is_err());
        assert!(decode_arm64_tpidrro_fault_step(0x18, &[and_x8, and_x8], ldr_w8).is_err());
    }

    #[test]
    fn rejects_invalid_guest_launch_contract_variants() {
        let valid = GuestLaunchContract::for_cell(
            AbiHostArch::X86_64,
            AbiGuestArch::Arm64,
            GuestBackendKind::MldrArm64Jit,
            4096,
            PathBuf::from("/run/xsim"),
        )
        .unwrap();

        let mut bad_schema = valid.clone();
        bad_schema.schema = "wrong".to_owned();
        assert!(matches!(
            bad_schema.validate(),
            Err(GuestAbiError::UnsupportedSchema(_))
        ));

        let mut bad_host_page = valid.clone();
        bad_host_page.host_page_bytes = 8192;
        assert_eq!(
            bad_host_page.validate(),
            Err(GuestAbiError::InvalidHostPageBytes(8192))
        );

        let mut bad_guest_page = valid.clone();
        bad_guest_page.guest_page_bytes = 4096;
        assert_eq!(
            bad_guest_page.validate(),
            Err(GuestAbiError::InvalidGuestPageBytes(4096))
        );

        let mut bad_commpage = valid.clone();
        bad_commpage.commpage_base = 0x1000;
        assert!(matches!(
            bad_commpage.validate(),
            Err(GuestAbiError::InvalidCommpageBase { .. })
        ));

        let mut bad_tpidr = valid.clone();
        bad_tpidr.tpidrro_strategy = TpidrroEl0Strategy::NotApplicableX64;
        assert!(matches!(
            bad_tpidr.validate(),
            Err(GuestAbiError::InvalidTpidrroStrategy { .. })
        ));

        let mut rel_dir = valid;
        rel_dir.ipc_socket_dir = PathBuf::from("rel/xsim");
        assert!(matches!(
            rel_dir.validate(),
            Err(GuestAbiError::RelativeIpcSocketDir(_))
        ));

        assert!(matches!(
            GuestLaunchContract::for_cell(
                AbiHostArch::Aarch64,
                AbiGuestArch::X86_64,
                GuestBackendKind::NativeDarling,
                4096,
                PathBuf::from("/run/xsim"),
            ),
            Err(GuestAbiError::IncompatibleBackend { .. })
        ));
    }
}
