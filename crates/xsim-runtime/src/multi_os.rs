#![forbid(unsafe_code)]
//! Multi-OS runtime launch contracts, paired Watch+iPhone wiring, and `display_id` surface routing.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::guest_abi::GuestLaunchContract;

/// Primary simulator display ID (`display.sock` / `frames.shm`).
pub const PRIMARY_DISPLAY_ID: u32 = 0;

/// Maximum per-axis display resolution enforced by the host runtime router.
pub const MAX_RUNTIME_DISPLAY_DIMENSION: u32 = 16_384;

/// Supported Apple simulator OS targets.
#[expect(
    clippy::enum_variant_names,
    reason = "canonical Apple OS names iOS/iPadOS/tvOS/watchOS/visionOS"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeOsKind {
    IOs,
    IPadOs,
    TvOs,
    WatchOs,
    VisionOs,
}

impl RuntimeOsKind {
    /// Canonical lowercase identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IOs => "ios",
            Self::IPadOs => "ipados",
            Self::TvOs => "tvos",
            Self::WatchOs => "watchos",
            Self::VisionOs => "visionos",
        }
    }

    /// `CoreSimulator` `SIMULATOR_RUNTIME_PLATFORM` name.
    #[must_use]
    pub const fn coresim_platform_name(self) -> &'static str {
        match self {
            Self::IOs | Self::IPadOs => "iOS",
            Self::TvOs => "tvOS",
            Self::WatchOs => "watchOS",
            Self::VisionOs => "xrOS",
        }
    }

    /// `CoreSimulator` `SIMULATOR_PRODUCT_CLASS` hint.
    #[must_use]
    pub const fn default_product_class(self) -> &'static str {
        match self {
            Self::IOs => "N94AP",
            Self::IPadOs => "J720AP",
            Self::TvOs => "J305AP",
            Self::WatchOs => "N217bAP",
            Self::VisionOs => "N301AP",
        }
    }
}

/// Host/container routing specification for a single display (`display_id: u32`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayRoute {
    pub display_id: u32,
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub scale: u32,
    pub refresh_centihz: u32,
    pub host_display_socket: PathBuf,
    pub host_shm_path: PathBuf,
}

impl DisplayRoute {
    /// Canonical socket filename inside the session socket directory (`display.sock` for `0`, `display.<id>.sock` for `> 0`).
    #[must_use]
    pub fn socket_filename(display_id: u32) -> String {
        if display_id == PRIMARY_DISPLAY_ID {
            "display.sock".to_owned()
        } else {
            format!("display.{display_id}.sock")
        }
    }

    /// Canonical SHM ring filename inside the session socket directory (`frames.shm` for `0`, `frames.<id>.shm` for `> 0`).
    #[must_use]
    pub fn shm_filename(display_id: u32) -> String {
        if display_id == PRIMARY_DISPLAY_ID {
            "frames.shm".to_owned()
        } else {
            format!("frames.{display_id}.shm")
        }
    }

    /// Validate display bounds and absolute socket/SHM paths.
    ///
    /// # Errors
    /// Returns [`MultiOsRuntimeError`] if geometry, refresh rate, `display_id`, or paths fail checks.
    pub fn validate(&self) -> Result<(), MultiOsRuntimeError> {
        if self.label.trim().is_empty() {
            return Err(MultiOsRuntimeError::EmptyField("display.label"));
        }
        if self.display_id > u32::from(u16::MAX) {
            return Err(MultiOsRuntimeError::DisplayIdOutOfRange(self.display_id));
        }
        if self.width == 0
            || self.height == 0
            || self.width > MAX_RUNTIME_DISPLAY_DIMENSION
            || self.height > MAX_RUNTIME_DISPLAY_DIMENSION
        {
            return Err(MultiOsRuntimeError::InvalidGeometry {
                display_id: self.display_id,
                width: self.width,
                height: self.height,
            });
        }
        if !(1..=4).contains(&self.scale) {
            return Err(MultiOsRuntimeError::InvalidScale(self.scale));
        }
        if !(3000..=12_000).contains(&self.refresh_centihz) {
            return Err(MultiOsRuntimeError::InvalidRefresh(self.refresh_centihz));
        }
        if !self.host_display_socket.is_absolute() || !self.host_shm_path.is_absolute() {
            return Err(MultiOsRuntimeError::RelativeDisplayPath(self.display_id));
        }
        Ok(())
    }
}

/// Companion pairing state when booting `watchOS` alongside a paired `iOS` iPhone session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedCompanionPlan {
    pub pair_id: String,
    pub iphone_udid: String,
    pub watch_udid: String,
    pub nanoregistry_socket: PathBuf,
    pub active: bool,
}

/// Complete multi-OS launch specification uniting guest ABI, display routes, and optional Watch pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiOsLaunchPlan {
    pub os_kind: RuntimeOsKind,
    pub udid: String,
    pub runtime_version: String,
    pub guest_abi: GuestLaunchContract,
    pub display_routes: Vec<DisplayRoute>,
    pub paired_companion: Option<PairedCompanionPlan>,
}

/// Errors validating multi-OS runtime launch plans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiOsRuntimeError {
    EmptyField(&'static str),
    DisplayIdOutOfRange(u32),
    InvalidGeometry {
        display_id: u32,
        width: u32,
        height: u32,
    },
    InvalidScale(u32),
    InvalidRefresh(u32),
    RelativeDisplayPath(u32),
    MissingPrimaryDisplay,
    DuplicateDisplayId(u32),
    InvalidPairing(&'static str),
    GuestAbi(String),
    Serialization(String),
}

impl fmt::Display for MultiOsRuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyField(field) => write!(f, "multi-OS plan field {field:?} cannot be empty"),
            Self::DisplayIdOutOfRange(id) => {
                write!(f, "display_id {id} exceeds 16-bit XSSF wire limit")
            }
            Self::InvalidGeometry {
                display_id,
                width,
                height,
            } => write!(
                f,
                "display {display_id} has invalid geometry {width}x{height}"
            ),
            Self::InvalidScale(scale) => {
                write!(f, "invalid display scale {scale} (expected 1..=4)")
            }
            Self::InvalidRefresh(hz) => write!(f, "invalid refresh_centihz {hz}"),
            Self::RelativeDisplayPath(id) => {
                write!(f, "display {id} socket/shm paths must be absolute")
            }
            Self::MissingPrimaryDisplay => write!(f, "display_routes must include display_id=0"),
            Self::DuplicateDisplayId(id) => write!(f, "duplicate display_id {id}"),
            Self::InvalidPairing(msg) => write!(f, "invalid Watch+iPhone pairing: {msg}"),
            Self::GuestAbi(msg) => write!(f, "guest ABI validation failed: {msg}"),
            Self::Serialization(msg) => write!(f, "multi-OS serialization failed: {msg}"),
        }
    }
}

impl std::error::Error for MultiOsRuntimeError {}

impl MultiOsLaunchPlan {
    /// Validate guest ABI, multi-display surface routes, and Watch+iPhone pairing invariants.
    ///
    /// # Errors
    /// Returns [`MultiOsRuntimeError`] if any required invariant fails.
    pub fn validate(&self) -> Result<(), MultiOsRuntimeError> {
        if self.udid.trim().is_empty() {
            return Err(MultiOsRuntimeError::EmptyField("udid"));
        }
        if self.runtime_version.trim().is_empty() {
            return Err(MultiOsRuntimeError::EmptyField("runtime_version"));
        }
        self.guest_abi
            .validate()
            .map_err(|e| MultiOsRuntimeError::GuestAbi(e.to_string()))?;
        validate_display_routes(&self.display_routes)?;
        if let Some(pair) = &self.paired_companion {
            validate_pairing(self.os_kind, &self.udid, pair)?;
        }
        Ok(())
    }

    /// Generate environment variables configuring `launchd_sim`, multi-display routing, and pairing.
    ///
    /// # Errors
    /// Returns [`MultiOsRuntimeError`] if plan validation or JSON serialization fails.
    pub fn to_launch_env(&self) -> Result<BTreeMap<String, String>, MultiOsRuntimeError> {
        self.validate()?;
        let mut env = self
            .guest_abi
            .to_container_env()
            .map_err(|e| MultiOsRuntimeError::GuestAbi(e.to_string()))?;
        env.insert(
            "SIMULATOR_RUNTIME_PLATFORM".to_owned(),
            self.os_kind.coresim_platform_name().to_owned(),
        );
        env.insert(
            "SIMULATOR_PRODUCT_CLASS".to_owned(),
            self.os_kind.default_product_class().to_owned(),
        );
        let routes_json = serde_json::to_string(&self.display_routes)
            .map_err(|e| MultiOsRuntimeError::Serialization(e.to_string()))?;
        env.insert("XSIM_DISPLAY_ROUTES".to_owned(), routes_json);
        if let Some(pair) = &self.paired_companion {
            let companion_udid = match self.os_kind {
                RuntimeOsKind::WatchOs => pair.iphone_udid.clone(),
                RuntimeOsKind::IOs => pair.watch_udid.clone(),
                _ => {
                    return Err(MultiOsRuntimeError::InvalidPairing(
                        "only watchOS and iOS support Watch+iPhone pairing",
                    ));
                }
            };
            env.insert("XSIM_PAIR_ID".to_owned(), pair.pair_id.clone());
            env.insert("XSIM_PAIRED_COMPANION_UDID".to_owned(), companion_udid);
            env.insert(
                "XSIM_NANOREGISTRY_SOCKET".to_owned(),
                pair.nanoregistry_socket.display().to_string(),
            );
        }
        Ok(env)
    }
}

fn validate_display_routes(routes: &[DisplayRoute]) -> Result<(), MultiOsRuntimeError> {
    if routes.is_empty() {
        return Err(MultiOsRuntimeError::MissingPrimaryDisplay);
    }
    let mut seen = Vec::with_capacity(routes.len());
    let mut has_primary = false;
    for route in routes {
        route.validate()?;
        if route.display_id == PRIMARY_DISPLAY_ID {
            has_primary = true;
        }
        if seen.contains(&route.display_id) {
            return Err(MultiOsRuntimeError::DuplicateDisplayId(route.display_id));
        }
        seen.push(route.display_id);
    }
    if !has_primary {
        return Err(MultiOsRuntimeError::MissingPrimaryDisplay);
    }
    Ok(())
}

fn validate_pairing(
    os_kind: RuntimeOsKind,
    device_udid: &str,
    pair: &PairedCompanionPlan,
) -> Result<(), MultiOsRuntimeError> {
    match os_kind {
        RuntimeOsKind::WatchOs => {
            if device_udid != pair.watch_udid {
                return Err(MultiOsRuntimeError::InvalidPairing(
                    "watchOS session udid must match pair.watch_udid",
                ));
            }
        }
        RuntimeOsKind::IOs => {
            if device_udid != pair.iphone_udid {
                return Err(MultiOsRuntimeError::InvalidPairing(
                    "iOS session udid must match pair.iphone_udid",
                ));
            }
        }
        _ => {
            return Err(MultiOsRuntimeError::InvalidPairing(
                "only watchOS and iOS support Watch+iPhone pairing",
            ));
        }
    }
    validate_pairing_fields(pair)
}

fn validate_pairing_fields(pair: &PairedCompanionPlan) -> Result<(), MultiOsRuntimeError> {
    if pair.pair_id.trim().is_empty()
        || pair.iphone_udid.trim().is_empty()
        || pair.watch_udid.trim().is_empty()
    {
        return Err(MultiOsRuntimeError::InvalidPairing(
            "pair_id, iphone_udid, and watch_udid must be non-empty",
        ));
    }
    if pair.iphone_udid == pair.watch_udid {
        return Err(MultiOsRuntimeError::InvalidPairing(
            "iphone_udid and watch_udid must be distinct",
        ));
    }
    if !pair.nanoregistry_socket.is_absolute() {
        return Err(MultiOsRuntimeError::InvalidPairing(
            "nanoregistry_socket must be absolute",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest_abi::{AbiGuestArch, AbiHostArch, GuestBackendKind};

    fn base_route(display_id: u32, label: &str, w: u32, h: u32) -> DisplayRoute {
        DisplayRoute {
            display_id,
            label: label.to_owned(),
            width: w,
            height: h,
            scale: 2,
            refresh_centihz: 6000,
            host_display_socket: PathBuf::from(format!(
                "/run/xsim/{}",
                DisplayRoute::socket_filename(display_id)
            )),
            host_shm_path: PathBuf::from(format!(
                "/run/xsim/{}",
                DisplayRoute::shm_filename(display_id)
            )),
        }
    }

    #[test]
    fn validates_multi_display_visionos_and_paired_watchos_plans() {
        let abi = GuestLaunchContract::for_cell(
            AbiHostArch::X86_64,
            AbiGuestArch::Arm64,
            GuestBackendKind::MldrArm64Jit,
            4096,
            PathBuf::from("/run/xsim"),
        )
        .unwrap();

        let vision_plan = MultiOsLaunchPlan {
            os_kind: RuntimeOsKind::VisionOs,
            udid: "11111111-1111-4111-8111-111111111111".to_owned(),
            runtime_version: "27.2".to_owned(),
            guest_abi: abi.clone(),
            display_routes: vec![
                base_route(0, "LCD", 2560, 1440),
                base_route(1, "VisionRightEye", 2560, 1440),
            ],
            paired_companion: None,
        };
        let vision_env = vision_plan.to_launch_env().unwrap();
        assert_eq!(
            vision_env
                .get("SIMULATOR_RUNTIME_PLATFORM")
                .map(String::as_str),
            Some("xrOS")
        );
        assert!(
            vision_env
                .get("XSIM_DISPLAY_ROUTES")
                .is_some_and(|v| v.contains("frames.1.shm"))
        );

        let watch_plan = MultiOsLaunchPlan {
            os_kind: RuntimeOsKind::WatchOs,
            udid: "22222222-2222-4222-8222-222222222222".to_owned(),
            runtime_version: "27.2".to_owned(),
            guest_abi: abi,
            display_routes: vec![base_route(0, "LCD", 416, 496)],
            paired_companion: Some(PairedCompanionPlan {
                pair_id: "33333333-3333-4333-8333-333333333333".to_owned(),
                iphone_udid: "44444444-4444-4444-8444-444444444444".to_owned(),
                watch_udid: "22222222-2222-4222-8222-222222222222".to_owned(),
                nanoregistry_socket: PathBuf::from("/run/xsim/nanoregistry.sock"),
                active: true,
            }),
        };
        let watch_env = watch_plan.to_launch_env().unwrap();
        assert_eq!(
            watch_env
                .get("SIMULATOR_RUNTIME_PLATFORM")
                .map(String::as_str),
            Some("watchOS")
        );
        assert!(watch_env.contains_key("XSIM_NANOREGISTRY_SOCKET"));
    }

    #[test]
    fn rejects_invalid_pairing_and_duplicate_displays() {
        let abi = GuestLaunchContract::for_cell(
            AbiHostArch::X86_64,
            AbiGuestArch::Arm64,
            GuestBackendKind::QemuTcgOracle,
            4096,
            PathBuf::from("/run/xsim"),
        )
        .unwrap();
        let bad_tv_pair = MultiOsLaunchPlan {
            os_kind: RuntimeOsKind::TvOs,
            udid: "22222222-2222-4222-8222-222222222222".to_owned(),
            runtime_version: "27.2".to_owned(),
            guest_abi: abi.clone(),
            display_routes: vec![base_route(0, "LCD", 1920, 1080)],
            paired_companion: Some(PairedCompanionPlan {
                pair_id: "p1".to_owned(),
                iphone_udid: "1".to_owned(),
                watch_udid: "22222222-2222-4222-8222-222222222222".to_owned(),
                nanoregistry_socket: PathBuf::from("/run/xsim/nr.sock"),
                active: true,
            }),
        };
        assert!(matches!(
            bad_tv_pair.validate(),
            Err(MultiOsRuntimeError::InvalidPairing(_))
        ));

        let paired_iphone = MultiOsLaunchPlan {
            os_kind: RuntimeOsKind::IOs,
            udid: "44444444-4444-4444-8444-444444444444".to_owned(),
            runtime_version: "27.2".to_owned(),
            guest_abi: abi.clone(),
            display_routes: vec![base_route(0, "LCD", 1179, 2556)],
            paired_companion: Some(PairedCompanionPlan {
                pair_id: "p1".to_owned(),
                iphone_udid: "44444444-4444-4444-8444-444444444444".to_owned(),
                watch_udid: "22222222-2222-4222-8222-222222222222".to_owned(),
                nanoregistry_socket: PathBuf::from("/run/xsim/nr.sock"),
                active: true,
            }),
        };
        let iphone_env = paired_iphone.to_launch_env().unwrap();
        assert_eq!(
            iphone_env
                .get("XSIM_PAIRED_COMPANION_UDID")
                .map(String::as_str),
            Some("22222222-2222-4222-8222-222222222222")
        );

        let mut swapped_watch = paired_iphone;
        swapped_watch.os_kind = RuntimeOsKind::WatchOs;
        assert!(matches!(
            swapped_watch.validate(),
            Err(MultiOsRuntimeError::InvalidPairing(_))
        ));

        let dup_displays = MultiOsLaunchPlan {
            os_kind: RuntimeOsKind::IOs,
            udid: "u1".to_owned(),
            runtime_version: "27.2".to_owned(),
            guest_abi: abi,
            display_routes: vec![base_route(0, "A", 800, 600), base_route(0, "B", 800, 600)],
            paired_companion: None,
        };
        assert_eq!(
            dup_displays.validate(),
            Err(MultiOsRuntimeError::DuplicateDisplayId(0))
        );
    }

    #[test]
    fn rejects_invalid_display_routes_and_plan_fields() {
        let mut r = base_route(0, " ", 800, 600);
        assert_eq!(
            r.validate(),
            Err(MultiOsRuntimeError::EmptyField("display.label"))
        );
        r.label = "LCD".to_owned();
        r.display_id = 70_000;
        assert_eq!(
            r.validate(),
            Err(MultiOsRuntimeError::DisplayIdOutOfRange(70_000))
        );
        r.display_id = 0;
        r.width = MAX_RUNTIME_DISPLAY_DIMENSION + 1;
        assert!(matches!(
            r.validate(),
            Err(MultiOsRuntimeError::InvalidGeometry { .. })
        ));
        r.width = 0;
        assert!(matches!(
            r.validate(),
            Err(MultiOsRuntimeError::InvalidGeometry { .. })
        ));
        r.width = 800;
        r.scale = 5;
        assert_eq!(r.validate(), Err(MultiOsRuntimeError::InvalidScale(5)));
        r.scale = 2;
        r.refresh_centihz = 2000;
        assert_eq!(r.validate(), Err(MultiOsRuntimeError::InvalidRefresh(2000)));
        r.refresh_centihz = 6000;
        r.host_shm_path = PathBuf::from("rel.shm");
        assert_eq!(
            r.validate(),
            Err(MultiOsRuntimeError::RelativeDisplayPath(0))
        );

        let abi = GuestLaunchContract::for_cell(
            AbiHostArch::X86_64,
            AbiGuestArch::Arm64,
            GuestBackendKind::MldrArm64Jit,
            4096,
            PathBuf::from("/run/xsim"),
        )
        .unwrap();
        let mut plan = MultiOsLaunchPlan {
            os_kind: RuntimeOsKind::IOs,
            udid: " ".to_owned(),
            runtime_version: "27.2".to_owned(),
            guest_abi: abi,
            display_routes: vec![base_route(1, "Ext", 800, 600)],
            paired_companion: None,
        };
        assert_eq!(
            plan.validate(),
            Err(MultiOsRuntimeError::EmptyField("udid"))
        );
        plan.udid = "u1".to_owned();
        plan.runtime_version = String::new();
        assert_eq!(
            plan.validate(),
            Err(MultiOsRuntimeError::EmptyField("runtime_version"))
        );
        plan.runtime_version = "27.2".to_owned();
        assert_eq!(
            plan.validate(),
            Err(MultiOsRuntimeError::MissingPrimaryDisplay)
        );
        plan.guest_abi.patch_apple_text = true;
        assert!(matches!(
            plan.validate(),
            Err(MultiOsRuntimeError::GuestAbi(_))
        ));
    }
}
