#![forbid(unsafe_code)]
//! Cell 2 (`ARM64` host x `x86_64` guest) `FEX-Emu/FEX` (`MIT`) launcher & qualification spec.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::guest_abi::X64_COMMPAGE64_BASE;

/// `x86_64` commpage mapped span (`4096` bytes at `0x0000_7FFF_FFE0_0000` in `cpu_capabilities.h`).
pub const X64_COMMPAGE64_LEN: u64 = 4096;
/// `FEX` `FULL_STACK_SIZE` reservation (`128 MiB`, `ELFCodeLoader.h:466`).
pub const FEX_FULL_STACK_SIZE: u64 = 128 * 1024 * 1024;
/// `FEX` 64-bit guest VA ceiling (`47` bits via `min(GetHostVABits(), 47)`).
pub const FEX_MAX_GUEST_VA_BITS: u8 = 47;
/// Minimum host `ARM64` kernel VA width required for 47-bit `x86_64` guest layout (`48`-bit VA).
pub const FEX_MIN_HOST_VA_BITS: u8 = 48;

/// `FEX` execution mode chosen after qualifying host kernel VA bits and page size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FexExecutionMode {
    /// Direct `FEXInterpreter` / `binfmt_misc` execution on `48-bit` VA + `4 KiB` page `ARM64` kernels.
    DirectUsermode,
    /// `4 KiB`-guest microVM (`muvm`/`krun`) required when `ARM64` host kernel uses `16 KiB`/`64 KiB` pages.
    MicroVm4k,
}

impl FexExecutionMode {
    /// Return canonical mode identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectUsermode => "direct_usermode",
            Self::MicroVm4k => "microvm_4k",
        }
    }
}

/// Host `ARM64` Linux kernel & CPU qualification snapshot for `FEX`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "explicit FEX host kernel and CPU feature flags"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FexHostQualification {
    pub host_va_bits: u8,
    pub host_page_bytes: u64,
    pub has_fp: bool,
    pub has_crc32: bool,
    pub procmap_query_supported: bool,
    pub sigrtmin_delegated: bool,
}

/// Resolved `FEX` VA layout showing stack reservation and Darling `commpage` boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FexVaLayout {
    pub execution_mode: FexExecutionMode,
    pub effective_guest_va_bits: u8,
    pub stack_hint_base: u64,
    pub stack_hint_end: u64,
    pub commpage_base: u64,
    pub commpage_overlaps_default_stack: bool,
    pub requires_commpage_pre_reserve: bool,
}

/// `FEX` `Config.json` runtime configuration emitted inside the Cell 2 launcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FexConfigJson {
    #[serde(rename = "Config")]
    pub config: FexRuntimeOptions,
}

/// Typed `FEXCore` options aligning Darling TSO, signals, and `x86_64` rootfs isolation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FexRuntimeOptions {
    #[serde(rename = "RootFS")]
    pub rootfs: String,
    #[serde(rename = "TSOEnabled")]
    pub tso_enabled: String,
    #[serde(rename = "HalfBarrierTSOEnabled")]
    pub half_barrier_tso_enabled: String,
    #[serde(rename = "Multiblock")]
    pub multiblock: String,
    #[serde(rename = "SilentLog")]
    pub silent_log: String,
}

/// Container wrapper / launcher specification for Cell 2 (`FEX` inside or wrapping `x86_64` OCI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FexLauncherSpec {
    pub fex_interpreter_path: PathBuf,
    pub guest_rootfs_dir: PathBuf,
    pub oci_image: String,
    pub container_engine: String,
    pub half_barrier_tso: bool,
    pub pre_reserve_commpage: bool,
    pub host_qualification: FexHostQualification,
}

/// Errors qualifying or generating a Cell 2 `FEX` launcher configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FexError {
    InsufficientHostVaBits { got: u8, min: u8 },
    UnsupportedHostPageBytes(u64),
    MissingRequiredArm64Feature(&'static str),
    MissingProcmapQuerySupport,
    MissingSigrtminDelegation,
    RelativePath { field: &'static str, path: PathBuf },
    EmptyField(&'static str),
    UnsupportedContainerEngine(String),
    RequiresCommpagePreReserve,
    Json(String),
}

impl fmt::Display for FexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientHostVaBits { got, min } => {
                write!(
                    f,
                    "host VA width {got}-bit < {min}-bit required by FEX + x86_64 commpage"
                )
            }
            Self::UnsupportedHostPageBytes(p) => {
                write!(
                    f,
                    "unsupported ARM64 host page size {p}; expected 4096, 16384, or 65536"
                )
            }
            Self::MissingRequiredArm64Feature(feat) => {
                write!(f, "host CPU missing FEX prerequisite feature {feat}")
            }
            Self::MissingProcmapQuerySupport => {
                write!(f, "FEX launcher requires PROCMAP_QUERY ioctl pass-through")
            }
            Self::MissingSigrtminDelegation => {
                write!(
                    f,
                    "FEX SignalDelegator must forward Darling SIGRTMIN thread-suspension signals"
                )
            }
            Self::RelativePath { field, path } => {
                write!(
                    f,
                    "FEX path {field:?} must be absolute, got {}",
                    path.display()
                )
            }
            Self::EmptyField(field) => write!(f, "FEX field {field:?} cannot be empty"),
            Self::UnsupportedContainerEngine(engine) => {
                write!(
                    f,
                    "unsupported FEX container_engine {engine:?} (expected \"podman\" or \"docker\")"
                )
            }
            Self::RequiresCommpagePreReserve => write!(
                f,
                "FEX default stack [0x7ffff8000000..0x800000000000) overlaps Darling commpage 0x7fffffe00000; pre_reserve_commpage must be enabled"
            ),
            Self::Json(msg) => write!(f, "FEX Config.json serialization failed: {msg}"),
        }
    }
}

impl std::error::Error for FexError {}

impl FexHostQualification {
    /// Qualify host `VA` width, page size (`4K` vs `16K`/`64K` microVM), `FP`/`CRC32`, `PROCMAP_QUERY`, and signals.
    ///
    /// # Errors
    /// Returns [`FexError`] if the host kernel lacks 48-bit VA, `FP`/`CRC32`, or required signal/ioctl hooks.
    pub const fn qualify(self) -> Result<FexVaLayout, FexError> {
        if self.host_va_bits < FEX_MIN_HOST_VA_BITS {
            return Err(FexError::InsufficientHostVaBits {
                got: self.host_va_bits,
                min: FEX_MIN_HOST_VA_BITS,
            });
        }
        let execution_mode = match self.host_page_bytes {
            4096 => FexExecutionMode::DirectUsermode,
            16_384 | 65_536 => FexExecutionMode::MicroVm4k,
            other => return Err(FexError::UnsupportedHostPageBytes(other)),
        };
        if !self.has_fp {
            return Err(FexError::MissingRequiredArm64Feature("FEAT_FP"));
        }
        if !self.has_crc32 {
            return Err(FexError::MissingRequiredArm64Feature("FEAT_CRC32"));
        }
        if !self.procmap_query_supported {
            return Err(FexError::MissingProcmapQuerySupport);
        }
        if !self.sigrtmin_delegated {
            return Err(FexError::MissingSigrtminDelegation);
        }

        let effective_guest_va_bits = if self.host_va_bits > FEX_MAX_GUEST_VA_BITS {
            FEX_MAX_GUEST_VA_BITS
        } else {
            self.host_va_bits
        };
        let top = 1_u64 << effective_guest_va_bits;
        let stack_hint_base = top.saturating_sub(FEX_FULL_STACK_SIZE);
        let comm_end = X64_COMMPAGE64_BASE.saturating_add(X64_COMMPAGE64_LEN);
        let overlap = comm_end > stack_hint_base && X64_COMMPAGE64_BASE < top;

        Ok(FexVaLayout {
            execution_mode,
            effective_guest_va_bits,
            stack_hint_base,
            stack_hint_end: top,
            commpage_base: X64_COMMPAGE64_BASE,
            commpage_overlaps_default_stack: overlap,
            requires_commpage_pre_reserve: overlap,
        })
    }
}

impl FexLauncherSpec {
    /// Validate `FEX` host qualification, paths, and Darling commpage reservation rule.
    ///
    /// # Errors
    /// Returns [`FexError`] on qualification failures, relative paths, or unsafe commpage overlap.
    pub fn validate(&self) -> Result<FexVaLayout, FexError> {
        if self.oci_image.trim().is_empty() {
            return Err(FexError::EmptyField("oci_image"));
        }
        if self.container_engine.trim().is_empty() {
            return Err(FexError::EmptyField("container_engine"));
        }
        if self.container_engine != "podman" && self.container_engine != "docker" {
            return Err(FexError::UnsupportedContainerEngine(
                self.container_engine.clone(),
            ));
        }
        for (field, path) in [
            ("fex_interpreter_path", &self.fex_interpreter_path),
            ("guest_rootfs_dir", &self.guest_rootfs_dir),
        ] {
            if !path.is_absolute() {
                return Err(FexError::RelativePath {
                    field,
                    path: path.clone(),
                });
            }
        }
        let layout = self.host_qualification.qualify()?;
        if layout.requires_commpage_pre_reserve && !self.pre_reserve_commpage {
            return Err(FexError::RequiresCommpagePreReserve);
        }
        Ok(layout)
    }

    /// Render deterministic `FEX` `Config.json` contents matching `FEX-Emu` options.
    ///
    /// # Errors
    /// Returns [`FexError`] if launcher validation or JSON encoding fails.
    pub fn render_fex_config_json(&self) -> Result<String, FexError> {
        let _layout = self.validate()?;
        let cfg = FexConfigJson {
            config: FexRuntimeOptions {
                rootfs: self.guest_rootfs_dir.display().to_string(),
                tso_enabled: "1".to_owned(),
                half_barrier_tso_enabled: if self.half_barrier_tso { "1" } else { "0" }.to_owned(),
                multiblock: "1".to_owned(),
                silent_log: "1".to_owned(),
            },
        };
        serde_json::to_string_pretty(&cfg).map_err(|e| FexError::Json(e.to_string()))
    }

    /// Build container launch wrapper argv invoking `FEXInterpreter` around an `x86_64` OCI entrypoint.
    ///
    /// Keeps `darlingserver` co-emulated inside the `x86_64` container so `ucontext` / register structs
    /// match 1:1 while communicating over little-endian Unix sockets with the native `aarch64` host.
    ///
    /// # Errors
    /// Returns [`FexError`] if qualification or path validation fails.
    pub fn build_container_wrapper_argv(
        &self,
        guest_cmd: &[String],
    ) -> Result<Vec<String>, FexError> {
        let layout = self.validate()?;
        let mut argv = vec![
            self.container_engine.clone(),
            "run".to_owned(),
            "--rm".to_owned(),
            "--platform".to_owned(),
            "linux/amd64".to_owned(),
            "-e".to_owned(),
            format!("XSIM_FEX_MODE={}", layout.execution_mode.as_str()),
            "-e".to_owned(),
            "XSIM_COMMPAGE_PRE_RESERVE=1".to_owned(),
            self.oci_image.clone(),
            self.fex_interpreter_path.display().to_string(),
        ];
        argv.extend(guest_cmd.iter().cloned());
        Ok(argv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_qual(va_bits: u8, page_bytes: u64) -> FexHostQualification {
        FexHostQualification {
            host_va_bits: va_bits,
            host_page_bytes: page_bytes,
            has_fp: true,
            has_crc32: true,
            procmap_query_supported: true,
            sigrtmin_delegated: true,
        }
    }

    #[test]
    fn qualifies_48bit_va_and_detects_commpage_stack_overlap() {
        let layout_4k = sample_qual(48, 4096).qualify().unwrap();
        assert_eq!(layout_4k.execution_mode, FexExecutionMode::DirectUsermode);
        assert_eq!(layout_4k.effective_guest_va_bits, 47);
        assert_eq!(layout_4k.stack_hint_base, 0x7FFF_F800_0000);
        assert!(layout_4k.commpage_overlaps_default_stack);
        assert!(layout_4k.requires_commpage_pre_reserve);

        let layout_16k = sample_qual(48, 16_384).qualify().unwrap();
        assert_eq!(layout_16k.execution_mode, FexExecutionMode::MicroVm4k);

        assert_eq!(
            sample_qual(39, 4096).qualify(),
            Err(FexError::InsufficientHostVaBits { got: 39, min: 48 })
        );
    }

    #[test]
    fn builds_fex_config_and_enforces_commpage_pre_reserve() {
        let mut spec = FexLauncherSpec {
            fex_interpreter_path: PathBuf::from("/usr/bin/FEXInterpreter"),
            guest_rootfs_dir: PathBuf::from("/var/lib/xsim/fex-rootfs"),
            oci_image: "localhost/xsim-runtime:wave6.28".to_owned(),
            container_engine: "podman".to_owned(),
            half_barrier_tso: true,
            pre_reserve_commpage: false,
            host_qualification: sample_qual(48, 4096),
        };
        assert_eq!(spec.validate(), Err(FexError::RequiresCommpagePreReserve));

        spec.pre_reserve_commpage = true;
        let json = spec.render_fex_config_json().unwrap();
        assert!(json.contains("\"HalfBarrierTSOEnabled\": \"1\""));
        assert!(json.contains("\"TSOEnabled\": \"1\""));

        let argv = spec
            .build_container_wrapper_argv(&["python3".to_owned(), "/boot.py".to_owned()])
            .unwrap();
        assert!(argv.windows(2).any(|w| w == ["--platform", "linux/amd64"]));
        assert!(argv.contains(&"/usr/bin/FEXInterpreter".to_owned()));
    }

    #[test]
    fn rejects_all_invalid_fex_qualification_and_launcher_errors() {
        let mut q = sample_qual(48, 8192);
        assert_eq!(q.qualify(), Err(FexError::UnsupportedHostPageBytes(8192)));
        q = sample_qual(48, 4096);
        q.has_fp = false;
        assert_eq!(
            q.qualify(),
            Err(FexError::MissingRequiredArm64Feature("FEAT_FP"))
        );
        q.has_fp = true;
        q.has_crc32 = false;
        assert_eq!(
            q.qualify(),
            Err(FexError::MissingRequiredArm64Feature("FEAT_CRC32"))
        );
        q.has_crc32 = true;
        q.procmap_query_supported = false;
        assert_eq!(q.qualify(), Err(FexError::MissingProcmapQuerySupport));
        q.procmap_query_supported = true;
        q.sigrtmin_delegated = false;
        assert_eq!(q.qualify(), Err(FexError::MissingSigrtminDelegation));

        let base = FexLauncherSpec {
            fex_interpreter_path: PathBuf::from("/usr/bin/FEXInterpreter"),
            guest_rootfs_dir: PathBuf::from("/var/lib/xsim/fex-rootfs"),
            oci_image: "localhost/xsim-runtime:wave6.28".to_owned(),
            container_engine: "podman".to_owned(),
            half_barrier_tso: true,
            pre_reserve_commpage: true,
            host_qualification: sample_qual(48, 4096),
        };
        let mut s = base.clone();
        s.oci_image = " ".to_owned();
        assert_eq!(s.validate(), Err(FexError::EmptyField("oci_image")));
        s = base.clone();
        s.container_engine = String::new();
        assert_eq!(s.validate(), Err(FexError::EmptyField("container_engine")));
        s.container_engine = "bwrap".to_owned();
        assert_eq!(
            s.validate(),
            Err(FexError::UnsupportedContainerEngine("bwrap".to_owned()))
        );
        s = base;
        s.fex_interpreter_path = PathBuf::from("bin/FEXInterpreter");
        assert!(matches!(s.validate(), Err(FexError::RelativePath { .. })));
    }
}
