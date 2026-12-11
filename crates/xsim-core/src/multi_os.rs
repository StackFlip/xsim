#![forbid(unsafe_code)]
//! Multi-OS Apple simulator platform profiles and multi-display surface routing contracts.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Primary display identifier (`display.sock` / `frames.shm`).
pub const PRIMARY_DISPLAY_ID: u32 = 0;
/// Companion or secondary external display identifier (`display.1.sock` / `frames.1.shm`).
pub const SECONDARY_DISPLAY_ID: u32 = 1;
/// Maximum display dimension shared across `xsim-gpud`, `xsim-serve`, and `xsim-viewer`.
pub const MAX_DISPLAY_DIMENSION: u32 = 16_384;

/// Supported Apple simulator OS platforms in v1.0.
#[expect(
    clippy::enum_variant_names,
    reason = "canonical Apple OS family names iOS/iPadOS/tvOS/watchOS/visionOS"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SimPlatform {
    IOs,
    IPadOs,
    TvOs,
    WatchOs,
    VisionOs,
}

impl SimPlatform {
    /// Canonical human-facing OS name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IOs => "iOS",
            Self::IPadOs => "iPadOS",
            Self::TvOs => "tvOS",
            Self::WatchOs => "watchOS",
            Self::VisionOs => "visionOS",
        }
    }

    /// Lowercase CLI/profile slug.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::IOs => "ios",
            Self::IPadOs => "ipados",
            Self::TvOs => "tvos",
            Self::WatchOs => "watchos",
            Self::VisionOs => "visionos",
        }
    }

    /// Apple downloadable catalog platform identifier.
    #[must_use]
    pub const fn catalog_platform(self) -> &'static str {
        match self {
            Self::IOs | Self::IPadOs => "com.apple.platform.iphoneos",
            Self::TvOs => "com.apple.platform.appletvos",
            Self::WatchOs => "com.apple.platform.watchos",
            Self::VisionOs => "com.apple.platform.xros",
        }
    }

    /// `CoreSimulator` runtime identifier prefix (`com.apple.CoreSimulator.SimRuntime.<Token>-`).
    #[must_use]
    pub const fn sim_runtime_token(self) -> &'static str {
        match self {
            Self::IOs | Self::IPadOs => "iOS",
            Self::TvOs => "tvOS",
            Self::WatchOs => "watchOS",
            Self::VisionOs => "xrOS",
        }
    }

    /// `Mach-O` `LC_BUILD_VERSION` simulator platform code (from `mach-o/loader.h` & LLVM `MachO.def`).
    #[must_use]
    pub const fn macho_platform_code(self) -> u32 {
        match self {
            Self::IOs | Self::IPadOs => 7,
            Self::TvOs => 8,
            Self::WatchOs => 9,
            Self::VisionOs => 12,
        }
    }

    /// Default `CoreSimulator` product family string.
    #[must_use]
    pub const fn default_product_family(self) -> &'static str {
        match self {
            Self::IOs => "iPhone",
            Self::IPadOs => "iPad",
            Self::TvOs => "Apple TV",
            Self::WatchOs => "Apple Watch",
            Self::VisionOs => "Apple Vision",
        }
    }

    /// Parse OS name (`ios`, `ipados`, `tvos`, `watchos`, `visionos`, `xros`).
    ///
    /// # Errors
    /// Returns [`MultiOsError::UnknownPlatform`] if `raw` does not identify a known OS.
    pub fn parse(raw: &str) -> Result<Self, MultiOsError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ios" | "iphoneos" => Ok(Self::IOs),
            "ipados" | "ipad" => Ok(Self::IPadOs),
            "tvos" | "appletvos" => Ok(Self::TvOs),
            "watchos" => Ok(Self::WatchOs),
            "visionos" | "xros" => Ok(Self::VisionOs),
            _ => Err(MultiOsError::UnknownPlatform(raw.to_owned())),
        }
    }
}

impl fmt::Display for SimPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Logical display surface role routed over `display_id: u32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayKind {
    Primary,
    External,
    CarPlay,
    CompanionWatch,
    VisionLeftEye,
    VisionRightEye,
    VisionSharedSpace,
}

/// Per-display geometry and wire-routing contract coordinated across `xsim-gpud`, `xsim-serve`, and `xsim-viewer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplaySurfaceSpec {
    pub display_id: u32,
    pub kind: DisplayKind,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub scale: u32,
    pub refresh_centihz: u32,
}

impl DisplaySurfaceSpec {
    /// Canonical `sfb-listener` Unix socket filename (`display.sock` for `0`, `display.<id>.sock` otherwise).
    #[must_use]
    pub fn display_socket_filename(&self) -> String {
        display_socket_filename(self.display_id)
    }

    /// Canonical `XSFR` shared-memory ring filename (`frames.shm` for `0`, `frames.<id>.shm` otherwise).
    #[must_use]
    pub fn shm_filename(&self) -> String {
        display_shm_filename(self.display_id)
    }

    /// Validate display surface geometry, refresh rate, and `XSSF` 16-bit `display_id` range.
    ///
    /// # Errors
    /// Returns [`MultiOsError`] if dimensions, scale, refresh rate, or `display_id` exceed wire bounds.
    pub fn validate(&self) -> Result<(), MultiOsError> {
        if self.name.trim().is_empty() {
            return Err(MultiOsError::EmptyField("display.name"));
        }
        if self.display_id > u32::from(u16::MAX) {
            return Err(MultiOsError::DisplayIdOutOfRange(self.display_id));
        }
        if self.width == 0
            || self.height == 0
            || self.width > MAX_DISPLAY_DIMENSION
            || self.height > MAX_DISPLAY_DIMENSION
        {
            return Err(MultiOsError::InvalidDisplayGeometry {
                width: self.width,
                height: self.height,
            });
        }
        if !(1..=4).contains(&self.scale) {
            return Err(MultiOsError::InvalidScale(self.scale));
        }
        if !(3000..=12_000).contains(&self.refresh_centihz) {
            return Err(MultiOsError::InvalidRefresh(self.refresh_centihz));
        }
        Ok(())
    }
}

/// Format display socket filename (`display.sock` for `display_id == 0`, `display.<id>.sock` for `> 0`).
#[must_use]
pub fn display_socket_filename(display_id: u32) -> String {
    if display_id == PRIMARY_DISPLAY_ID {
        "display.sock".to_owned()
    } else {
        format!("display.{display_id}.sock")
    }
}

/// Format `frames.shm` filename (`frames.shm` for `display_id == 0`, `frames.<id>.shm` for `> 0`).
#[must_use]
pub fn display_shm_filename(display_id: u32) -> String {
    if display_id == PRIMARY_DISPLAY_ID {
        "frames.shm".to_owned()
    } else {
        format!("frames.{display_id}.shm")
    }
}

/// Canonical profile describing an OS family, default device, displays, and pairing capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiOsProfile {
    pub platform: SimPlatform,
    pub default_device_name: String,
    pub default_device_type_id: String,
    pub paired_companion_platform: Option<SimPlatform>,
    pub requires_arm64_for_v27_plus: bool,
    pub displays: Vec<DisplaySurfaceSpec>,
}

impl MultiOsProfile {
    /// Return the canonical profile for `platform`.
    #[must_use]
    pub fn canonical(platform: SimPlatform) -> Self {
        match platform {
            SimPlatform::IOs => ios_profile(),
            SimPlatform::IPadOs => ipados_profile(),
            SimPlatform::TvOs => tvos_profile(),
            SimPlatform::WatchOs => watchos_profile(),
            SimPlatform::VisionOs => visionos_profile(),
        }
    }

    /// Validate all surface descriptors and ensure primary display `0` is present without duplicate IDs.
    ///
    /// # Errors
    /// Returns [`MultiOsError`] if display invariants fail.
    pub fn validate(&self) -> Result<(), MultiOsError> {
        if self.default_device_name.trim().is_empty() {
            return Err(MultiOsError::EmptyField("default_device_name"));
        }
        if self.displays.is_empty() {
            return Err(MultiOsError::MissingPrimaryDisplay);
        }
        let mut seen_ids = Vec::with_capacity(self.displays.len());
        let mut has_primary = false;
        for surface in &self.displays {
            surface.validate()?;
            if surface.display_id == PRIMARY_DISPLAY_ID {
                has_primary = true;
            }
            if seen_ids.contains(&surface.display_id) {
                return Err(MultiOsError::DuplicateDisplayId(surface.display_id));
            }
            seen_ids.push(surface.display_id);
        }
        if !has_primary {
            return Err(MultiOsError::MissingPrimaryDisplay);
        }
        Ok(())
    }
}

fn ios_profile() -> MultiOsProfile {
    MultiOsProfile {
        platform: SimPlatform::IOs,
        default_device_name: "iPhone 17e".to_owned(),
        default_device_type_id: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
        paired_companion_platform: None,
        requires_arm64_for_v27_plus: true,
        displays: vec![DisplaySurfaceSpec {
            display_id: PRIMARY_DISPLAY_ID,
            kind: DisplayKind::Primary,
            name: "LCD".to_owned(),
            width: 1170,
            height: 2532,
            scale: 3,
            refresh_centihz: 6000,
        }],
    }
}

fn ipados_profile() -> MultiOsProfile {
    MultiOsProfile {
        platform: SimPlatform::IPadOs,
        default_device_name: "iPad Pro 13-inch (M4)".to_owned(),
        default_device_type_id: "com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch-M4-8GB"
            .to_owned(),
        paired_companion_platform: None,
        requires_arm64_for_v27_plus: true,
        displays: vec![
            DisplaySurfaceSpec {
                display_id: PRIMARY_DISPLAY_ID,
                kind: DisplayKind::Primary,
                name: "LCD".to_owned(),
                width: 2064,
                height: 2752,
                scale: 2,
                refresh_centihz: 12_000,
            },
            DisplaySurfaceSpec {
                display_id: SECONDARY_DISPLAY_ID,
                kind: DisplayKind::External,
                name: "External".to_owned(),
                width: 1920,
                height: 1080,
                scale: 1,
                refresh_centihz: 6000,
            },
        ],
    }
}

fn tvos_profile() -> MultiOsProfile {
    MultiOsProfile {
        platform: SimPlatform::TvOs,
        default_device_name: "Apple TV 4K (3rd generation)".to_owned(),
        default_device_type_id: "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation"
            .to_owned(),
        paired_companion_platform: None,
        requires_arm64_for_v27_plus: true,
        displays: vec![DisplaySurfaceSpec {
            display_id: PRIMARY_DISPLAY_ID,
            kind: DisplayKind::Primary,
            name: "LCD".to_owned(),
            width: 1920,
            height: 1080,
            scale: 1,
            refresh_centihz: 6000,
        }],
    }
}

fn watchos_profile() -> MultiOsProfile {
    MultiOsProfile {
        platform: SimPlatform::WatchOs,
        default_device_name: "Apple Watch Series 10 (46mm)".to_owned(),
        default_device_type_id: "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm"
            .to_owned(),
        paired_companion_platform: Some(SimPlatform::IOs),
        requires_arm64_for_v27_plus: true,
        displays: vec![DisplaySurfaceSpec {
            display_id: PRIMARY_DISPLAY_ID,
            kind: DisplayKind::Primary,
            name: "LCD".to_owned(),
            width: 416,
            height: 496,
            scale: 2,
            refresh_centihz: 6000,
        }],
    }
}

fn visionos_profile() -> MultiOsProfile {
    MultiOsProfile {
        platform: SimPlatform::VisionOs,
        default_device_name: "Apple Vision Pro".to_owned(),
        default_device_type_id: "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro".to_owned(),
        paired_companion_platform: None,
        requires_arm64_for_v27_plus: true,
        displays: vec![
            DisplaySurfaceSpec {
                display_id: PRIMARY_DISPLAY_ID,
                kind: DisplayKind::VisionSharedSpace,
                name: "LCD".to_owned(),
                width: 2560,
                height: 1440,
                scale: 2,
                refresh_centihz: 9000,
            },
            DisplaySurfaceSpec {
                display_id: SECONDARY_DISPLAY_ID,
                kind: DisplayKind::VisionRightEye,
                name: "VisionRightEye".to_owned(),
                width: 2560,
                height: 1440,
                scale: 2,
                refresh_centihz: 9000,
            },
        ],
    }
}

/// Errors validating multi-OS simulator profiles and multi-display surface routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiOsError {
    UnknownPlatform(String),
    EmptyField(&'static str),
    DisplayIdOutOfRange(u32),
    InvalidDisplayGeometry { width: u32, height: u32 },
    InvalidScale(u32),
    InvalidRefresh(u32),
    MissingPrimaryDisplay,
    DuplicateDisplayId(u32),
}

impl fmt::Display for MultiOsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownPlatform(raw) => write!(f, "unknown simulator OS platform {raw:?}"),
            Self::EmptyField(field) => write!(f, "multi-OS field {field:?} cannot be empty"),
            Self::DisplayIdOutOfRange(id) => {
                write!(f, "display_id {id} exceeds 16-bit XSSF wire limit")
            }
            Self::InvalidDisplayGeometry { width, height } => {
                write!(f, "invalid display dimensions {width}x{height}")
            }
            Self::InvalidScale(scale) => {
                write!(f, "invalid display scale {scale} (expected 1..=4)")
            }
            Self::InvalidRefresh(hz) => {
                write!(f, "invalid refresh_centihz {hz} (expected 3000..=12000)")
            }
            Self::MissingPrimaryDisplay => {
                write!(f, "multi-OS profile must define primary display_id=0")
            }
            Self::DuplicateDisplayId(id) => write!(f, "duplicate display_id {id}"),
        }
    }
}

impl std::error::Error for MultiOsError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_all_five_canonical_os_profiles_and_macho_codes() {
        let expected = [
            (SimPlatform::IOs, 7, None),
            (SimPlatform::IPadOs, 7, None),
            (SimPlatform::TvOs, 8, None),
            (SimPlatform::WatchOs, 9, Some(SimPlatform::IOs)),
            (SimPlatform::VisionOs, 12, None),
        ];
        for (platform, macho_code, companion) in expected {
            let profile = MultiOsProfile::canonical(platform);
            assert_eq!(profile.validate(), Ok(()));
            assert_eq!(platform.macho_platform_code(), macho_code);
            assert_eq!(profile.paired_companion_platform, companion);
            assert!(profile.requires_arm64_for_v27_plus);
        }

        assert_eq!(SimPlatform::parse("xrOS"), Ok(SimPlatform::VisionOs));
        assert!(SimPlatform::parse("android").is_err());
    }

    #[test]
    fn builds_display_filenames_and_rejects_invalid_surfaces() {
        assert_eq!(display_socket_filename(0), "display.sock");
        assert_eq!(display_socket_filename(1), "display.1.sock");
        assert_eq!(display_shm_filename(0), "frames.shm");
        assert_eq!(display_shm_filename(2), "frames.2.shm");

        let bad_id = DisplaySurfaceSpec {
            display_id: 70_000,
            kind: DisplayKind::External,
            name: "Ext".to_owned(),
            width: 800,
            height: 600,
            scale: 1,
            refresh_centihz: 6000,
        };
        assert_eq!(
            bad_id.validate(),
            Err(MultiOsError::DisplayIdOutOfRange(70_000))
        );

        let mut dup = MultiOsProfile::canonical(SimPlatform::IOs);
        dup.displays.push(dup.displays[0].clone());
        assert_eq!(dup.validate(), Err(MultiOsError::DuplicateDisplayId(0)));

        let mut no_primary = MultiOsProfile::canonical(SimPlatform::IOs);
        no_primary.displays[0].display_id = 1;
        assert_eq!(
            no_primary.validate(),
            Err(MultiOsError::MissingPrimaryDisplay)
        );

        let mut empty_name = MultiOsProfile::canonical(SimPlatform::IOs);
        empty_name.displays[0].name = " ".to_owned();
        assert_eq!(
            empty_name.validate(),
            Err(MultiOsError::EmptyField("display.name"))
        );

        let mut too_wide = MultiOsProfile::canonical(SimPlatform::IOs);
        too_wide.displays[0].width = MAX_DISPLAY_DIMENSION + 1;
        assert!(matches!(
            too_wide.validate(),
            Err(MultiOsError::InvalidDisplayGeometry { .. })
        ));

        let mut bad_scale = MultiOsProfile::canonical(SimPlatform::IOs);
        bad_scale.displays[0].scale = 0;
        assert_eq!(bad_scale.validate(), Err(MultiOsError::InvalidScale(0)));

        let mut bad_refresh = MultiOsProfile::canonical(SimPlatform::IOs);
        bad_refresh.displays[0].refresh_centihz = 2999;
        assert_eq!(
            bad_refresh.validate(),
            Err(MultiOsError::InvalidRefresh(2999))
        );
    }
}
