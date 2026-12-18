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
    let profiles = root.join(PROFILES);
    let mut entries = Vec::new();
    if rt.product_family == "iPhone" && profiles.is_dir() {
        for &name in IPHONES {
            let bundle = profiles.join(format!("{name}.simdevicetype"));
            if !valid_profile(&bundle) {
                continue;
            }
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
