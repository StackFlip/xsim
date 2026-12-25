//! Resolve installed iPhone bundles without changing the prepared runtime manifest.

use std::path::Path;
use xsim_runtime::{DiscoveredRuntime, device_type_identifier_for_name};

use crate::DeviceTypeEntry;

const PROFILES: &str = "Library/Developer/CoreSimulator/Profiles/DeviceTypes";
const IPHONES: &[&str] = &[
    "iPhone 11",
    "iPhone 13",
    "iPhone 14",
    "iPhone 15",
    "iPhone 16",
    "iPhone 16 Pro",
    "iPhone 16 Pro Max",
    "iPhone 17",
    "iPhone 17 Pro",
    "iPhone 17e",
    "iPhone SE (3rd generation)",
];

/// The iPhones whose screen Apple describes as `ProMotion`: up to 120 Hz instead of 60.
const PROMOTION: &[&str] = &[
    "iPhone 16 Pro",
    "iPhone 16 Pro Max",
    "iPhone 17",
    "iPhone 17 Pro",
];

/// Whether this is an iPhone whose real screen shows at most 60 pictures per second.
pub(crate) fn has_60hz_screen(name: &str) -> bool {
    IPHONES.contains(&name) && !PROMOTION.contains(&name)
}

fn valid_profile(bundle: &Path) -> bool {
    let path = bundle.join("Contents/Resources/profile.plist");
    let Ok(plist::Value::Dictionary(profile)) = plist::Value::from_file(path) else {
        return false;
    };
    let positive = |key: &str| match profile.get(key) {
        Some(plist::Value::Integer(n)) => n.as_unsigned().is_some_and(|n| n > 0),
        Some(plist::Value::Real(n)) => n.is_finite() && *n > 0.0 && n.fract() == 0.0,
        _ => false,
    };
    ["mainScreenWidth", "mainScreenHeight", "mainScreenScale"]
        .into_iter()
        .all(positive)
        && profile
            .get("modelIdentifier")
            .and_then(plist::Value::as_string)
            .is_some_and(|s| !s.is_empty())
}

pub(crate) fn installed(rt: &DiscoveredRuntime) -> Vec<DeviceTypeEntry> {
    let root = &rt.manifest.coresim.coresim_root;
    // `runtime/device_types.py` writes xsim's own descriptions during preparation. A runtime prepared by an
    // older xsim has only the ones from Xcode. The boot script chooses in the same order.
    let sources = [rt.prepared_dir.join("devices"), root.clone()];
    let mut entries = Vec::new();
    if rt.product_family == "iPhone" {
        for &name in IPHONES {
            let Some(bundle) = sources
                .iter()
                .map(|source| source.join(PROFILES).join(format!("{name}.simdevicetype")))
                .find(|bundle| valid_profile(bundle))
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
                .filter(|id| id.starts_with("com.apple.CoreSimulator.SimDeviceType.iPhone-"))
                .unwrap_or_else(|| device_type_identifier_for_name(name));
            entries.push(DeviceTypeEntry {
                bundle_path: bundle.display().to_string(),
                identifier,
                name: name.to_owned(),
                product_family: rt.product_family.clone(),
            });
        }
    }
    // Older and custom manifests can point at a profile outside DeviceTypes.
    if !entries
        .iter()
        .any(|entry| entry.name == rt.device_type_name)
    {
        entries.push(DeviceTypeEntry {
            bundle_path: root.display().to_string(),
            identifier: rt.device_type_identifier.clone(),
            name: rt.device_type_name.clone(),
            product_family: rt.product_family.clone(),
        });
    }
    entries.sort_by(|a, b| a.identifier.cmp(&b.identifier));
    entries
}

pub(crate) fn select(rt: &DiscoveredRuntime, selector: &str) -> Result<DiscoveredRuntime, String> {
    let selector = selector.trim();
    let entry = installed(rt)
        .into_iter()
        .find(|entry| {
            entry.name.eq_ignore_ascii_case(selector)
                || entry.identifier.eq_ignore_ascii_case(selector)
        })
        .ok_or_else(|| format!("invalid device type `{selector}` for {}", rt.runtime_name))?;
    let mut selected = rt.clone();
    selected.device_type_identifier = entry.identifier;
    selected.device_type_name = entry.name;
    Ok(selected)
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
                ("iPhone 13".to_owned(), true),
                ("iPhone 14".to_owned(), false),
                ("iPhone 17e".to_owned(), false),
            ]
        );
        assert!(select(runtime, "iPhone 15").is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
