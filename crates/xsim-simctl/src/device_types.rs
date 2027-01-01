//! Resolve installed iPhone and iPad bundles without changing the prepared runtime manifest.

use std::path::Path;
use xsim_runtime::{DiscoveredRuntime, device_type_identifier_for_name};

use crate::{DeviceTypeEntry, SupportedDeviceTypeEntry};

const PROFILES: &str = "Library/Developer/CoreSimulator/Profiles/DeviceTypes";
/// Each iPhone with the first iOS version that it came with, in the order of `simctl list` on a Mac.
const IPHONES: &[(&str, [u8; 3])] = &[
    ("iPhone 17 Pro", [26, 0, 0]),
    ("iPhone 17 Pro Max", [26, 0, 0]),
    ("iPhone 17e", [26, 3, 0]),
    ("iPhone Air", [26, 0, 0]),
    ("iPhone 17", [26, 0, 0]),
    ("iPhone 16 Pro", [18, 0, 0]),
    ("iPhone 16 Pro Max", [18, 0, 0]),
    ("iPhone 16e", [18, 3, 0]),
    ("iPhone 16", [18, 0, 0]),
    ("iPhone 16 Plus", [18, 0, 0]),
    ("iPhone 15 Pro", [17, 0, 0]),
    ("iPhone 15 Pro Max", [17, 0, 0]),
    ("iPhone 15", [17, 0, 0]),
    ("iPhone 15 Plus", [17, 0, 0]),
    ("iPhone 14 Pro", [16, 0, 0]),
    ("iPhone 14 Pro Max", [16, 0, 0]),
    ("iPhone 14", [16, 0, 0]),
    ("iPhone 14 Plus", [16, 0, 0]),
    ("iPhone SE (3rd generation)", [15, 4, 0]),
    ("iPhone 13 Pro", [15, 0, 0]),
    ("iPhone 13 Pro Max", [15, 0, 0]),
    ("iPhone 13", [15, 0, 0]),
    ("iPhone 13 mini", [15, 0, 0]),
    ("iPhone 12 Pro", [14, 1, 0]),
    ("iPhone 12 Pro Max", [14, 1, 0]),
    ("iPhone 12", [14, 1, 0]),
    ("iPhone 12 mini", [14, 1, 0]),
    ("iPhone SE (2nd generation)", [13, 4, 1]),
    ("iPhone 11 Pro", [13, 0, 0]),
    ("iPhone 11 Pro Max", [13, 0, 0]),
    ("iPhone 11", [13, 0, 0]),
];

/// The iPads, in the same form.
const IPADS: &[(&str, [u8; 3])] = &[
    ("iPad Pro 13-inch (M5) (16GB)", [26, 0, 0]),
    ("iPad Pro 13-inch (M5)", [26, 0, 0]),
    ("iPad Pro 11-inch (M5) (16GB)", [26, 0, 0]),
    ("iPad Pro 11-inch (M5)", [26, 0, 0]),
    ("iPad Pro 11-inch (M4) (16GB)", [17, 4, 0]),
    ("iPad Pro 11-inch (M4)", [17, 4, 0]),
    ("iPad Pro 13-inch (M4) (16GB)", [17, 4, 0]),
    ("iPad Pro 13-inch (M4)", [17, 4, 0]),
    ("iPad Air 13-inch (M4)", [26, 3, 0]),
    ("iPad Air 11-inch (M4)", [26, 3, 0]),
    ("iPad (A16)", [18, 3, 0]),
    ("iPad Air 13-inch (M3)", [18, 3, 0]),
    ("iPad Air 11-inch (M3)", [18, 3, 0]),
    ("iPad Air 11-inch (M2)", [17, 4, 0]),
    ("iPad Air 13-inch (M2)", [17, 4, 0]),
    ("iPad mini (A17 Pro)", [18, 1, 0]),
    ("iPad Pro (11-inch) (4th generation) (16GB)", [16, 1, 0]),
    ("iPad Pro (11-inch) (4th generation)", [16, 1, 0]),
    ("iPad Pro (12.9-inch) (6th generation) (16GB)", [16, 1, 0]),
    ("iPad Pro (12.9-inch) (6th generation)", [16, 1, 0]),
    ("iPad (10th generation)", [16, 1, 0]),
    ("iPad Air (5th generation)", [15, 4, 0]),
    ("iPad mini (6th generation)", [15, 0, 0]),
    ("iPad Pro (11-inch) (3rd generation)", [14, 5, 0]),
    ("iPad Pro (12.9-inch) (5th generation)", [14, 5, 0]),
    ("iPad (9th generation)", [15, 0, 0]),
    ("iPad Air (4th generation)", [12, 2, 0]),
    ("iPad (8th generation)", [13, 0, 0]),
    ("iPad Air (3rd generation)", [12, 2, 0]),
    ("iPad mini (5th generation)", [12, 2, 0]),
    ("iPad Pro (11-inch) (2nd generation)", [13, 4, 0]),
    ("iPad Pro (12.9-inch) (4th generation)", [13, 4, 0]),
    ("iPad Pro (11-inch) (1st generation)", [12, 0, 0]),
    ("iPad Pro (12.9-inch) (3rd generation)", [12, 0, 0]),
];

/// The model of a device type whose description is complete.
fn valid_model(bundle: &Path) -> Option<String> {
    let path = bundle.join("Contents/Resources/profile.plist");
    let Ok(plist::Value::Dictionary(profile)) = plist::Value::from_file(path) else {
        return None;
    };
    let positive = |key: &str| match profile.get(key) {
        Some(plist::Value::Integer(n)) => n.as_unsigned().is_some_and(|n| n > 0),
        Some(plist::Value::Real(n)) => n.is_finite() && *n > 0.0 && n.fract() == 0.0,
        _ => false,
    };
    let model = profile
        .get("modelIdentifier")
        .and_then(plist::Value::as_string)?;
    let complete = ["mainScreenWidth", "mainScreenHeight", "mainScreenScale"]
        .into_iter()
        .all(positive);
    (complete && !model.is_empty()).then(|| model.to_owned())
}

/// The built-in screen of a device type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Screen {
    /// In pixels, like the height.
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) scale: u64,
    pub(crate) dpi: u64,
}

/// The screen of the device type `identifier`, from its description.
pub(crate) fn screen(rt: &DiscoveredRuntime, identifier: &str) -> Option<Screen> {
    let types = installed(rt);
    let found = types.iter().find(|entry| entry.identifier == identifier)?;
    let path = Path::new(&found.bundle_path).join("Contents/Resources/profile.plist");
    let profile = plist::Value::from_file(path).ok()?.into_dictionary()?;
    let number = |key: &str| {
        let value = profile.get(key)?;
        // Every real number here is a whole one, such as a scale of 3.0.
        value
            .as_unsigned_integer()
            .or_else(|| format!("{:.0}", value.as_real()?).parse().ok())
    };
    Some(Screen {
        width: number("mainScreenWidth")?,
        height: number("mainScreenHeight")?,
        scale: number("mainScreenScale")?,
        dpi: number("mainScreenWidthDPI").unwrap_or_default(),
    })
}

/// One device type that every iOS from version `first` on supports.
fn entry(
    rt: &DiscoveredRuntime,
    bundle: &Path,
    (name, identifier, model): (&str, String, String),
    first: [u8; 3],
) -> DeviceTypeEntry {
    let [major, minor, patch] = first;
    DeviceTypeEntry {
        bundle_path: bundle.display().to_string(),
        identifier,
        max_runtime_version: u32::MAX,
        max_runtime_version_string: "65535.255.255".to_owned(),
        min_runtime_version: u32::from_be_bytes([0, major, minor, patch]),
        min_runtime_version_string: format!("{major}.{minor}.{patch}"),
        model_identifier: model,
        name: name.to_owned(),
        product_family: if name.starts_with("iPad") {
            "iPad".to_owned()
        } else {
            rt.product_family.clone()
        },
    }
}

/// The form of a device type in the list of runtimes.
pub(crate) fn summary(entry: DeviceTypeEntry) -> SupportedDeviceTypeEntry {
    SupportedDeviceTypeEntry {
        bundle_path: entry.bundle_path,
        identifier: entry.identifier,
        name: entry.name,
        product_family: entry.product_family,
    }
}

pub(crate) fn installed(rt: &DiscoveredRuntime) -> Vec<DeviceTypeEntry> {
    let root = &rt.manifest.coresim.coresim_root;
    // `runtime/device_types.py` writes xsim's own descriptions during preparation. A runtime prepared by an
    // older xsim has only the ones from Xcode. The boot script chooses in the same order.
    let sources = [rt.prepared_dir.join("devices"), root.clone()];
    let mut entries = Vec::new();
    if rt.product_family == "iPhone" {
        for &(name, first) in IPHONES.iter().chain(IPADS) {
            let Some((bundle, model)) = sources
                .iter()
                .map(|source| source.join(PROFILES).join(format!("{name}.simdevicetype")))
                .find_map(|bundle| valid_model(&bundle).map(|model| (bundle, model)))
            else {
                continue;
            };
            let identifier = plist::Value::from_file(bundle.join("Contents/Info.plist"))
                .ok()
                .and_then(|info| {
                    Some(
                        info.as_dictionary()?
                            .get("CFBundleIdentifier")?
                            .as_string()?
                            .to_owned(),
                    )
                })
                .filter(|id| id.starts_with("com.apple.CoreSimulator.SimDeviceType.iP"))
                .unwrap_or_else(|| device_type_identifier_for_name(name));
            entries.push(entry(rt, &bundle, (name, identifier, model), first));
        }
    }
    // Older and custom manifests can point at a profile outside DeviceTypes.
    if !entries
        .iter()
        .any(|entry| entry.name == rt.device_type_name)
    {
        let model = rt.manifest.coresim.model_identifier.clone();
        let names = (
            rt.device_type_name.as_str(),
            rt.device_type_identifier.clone(),
            model.unwrap_or_default(),
        );
        // Nobody says which versions it supports, but it works with this one.
        entries.push(entry(rt, root, names, version_parts(&rt.version)));
    }
    entries
}

/// The parts of a version such as `26.5`.
fn version_parts(version: &str) -> [u8; 3] {
    let mut parts = version.split('.').map(|part| part.parse().unwrap_or(0));
    std::array::from_fn(|_| parts.next().unwrap_or(0))
}

pub(crate) fn select(rt: &DiscoveredRuntime, selector: &str) -> Option<DiscoveredRuntime> {
    let selector = selector.trim();
    let entry = installed(rt).into_iter().find(|entry| {
        entry.name.eq_ignore_ascii_case(selector) || entry.identifier.eq_ignore_ascii_case(selector)
    })?;
    let mut selected = rt.clone();
    selected.device_type_identifier = entry.identifier;
    selected.device_type_name = entry.name;
    Some(selected)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{PROFILES, installed, select};

    fn write_phone(root: &Path, name: &str, model: &str) {
        let resources = root
            .join(PROFILES)
            .join(format!("{name}.simdevicetype/Contents/Resources"));
        fs::create_dir_all(&resources).unwrap();
        let profile = format!(
            r#"<?xml version="1.0"?><plist version="1.0"><dict>
            <key>modelIdentifier</key><string>{model}</string>
            <key>mainScreenWidth</key><integer>1170</integer>
            <key>mainScreenHeight</key><integer>2532</integer>
            <key>mainScreenScale</key><real>3</real></dict></plist>"#
        );
        fs::write(resources.join("profile.plist"), profile).unwrap();
    }

    #[test]
    fn own_descriptions_come_before_the_ones_from_xcode() {
        let root = PathBuf::from(format!("/tmp/xsim-device-types-{}", std::process::id()));
        let (prepared, xcode) = (root.join("runtimes/ios"), root.join("xcode"));
        fs::create_dir_all(&prepared).unwrap();
        let manifest = serde_json::json!({
            "schema": "xsim-prepared-runtime-v1", "engine": "podman", "image": "img",
            "runtime_root": root, "runtime_version": "26.5", "runtime_build": "23F77",
            "coresim": { "coresim_root": xcode, "device_type_name": "iPhone 17e" },
            "catalog": { "catalog_sha256": "a", "entitlements_sha256": "b" },
            "overlay": { "overlay_dir": root },
        });
        fs::write(
            prepared.join("prepared-manifest.json"),
            manifest.to_string(),
        )
        .unwrap();
        write_phone(&prepared.join("devices"), "iPhone 13", "iPhone14,5");
        write_phone(&prepared.join("devices"), "iPhone 14", "");
        for (name, model) in [
            ("iPhone 13", "iPhone14,5"),
            ("iPhone 14", "iPhone14,7"),
            ("iPhone 17e", "iPhone18,5"),
        ] {
            write_phone(&xcode, name, model);
        }

        let runtimes = xsim_runtime::discover_prepared_runtimes(&root.join("runtimes")).unwrap();
        let runtime = runtimes.first().unwrap();
        let from_own: Vec<(String, bool)> = installed(runtime)
            .into_iter()
            .map(|entry| {
                let own = entry.bundle_path.contains("/runtimes/ios/devices/");
                (entry.name, own)
            })
            .collect();
        // The damaged own description of the iPhone 14 is passed over.
        assert_eq!(
            from_own,
            [
                ("iPhone 17e".to_owned(), false),
                ("iPhone 14".to_owned(), false),
                ("iPhone 13".to_owned(), true),
            ]
        );
        assert!(select(runtime, "iPhone 15").is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
