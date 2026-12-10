//! Golden pre-migrated device data template capture, cloning, listing, and cleanup (`COLD-2`).

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{self, Command};

use serde::{Deserialize, Serialize};
use xsim_core::env::XsimPaths;
use xsim_runtime::{ContainerEngine, DiscoveredRuntime};

use crate::store::{StoredDevice, device_layout, now_epoch_secs};

const TEMPLATE_SCHEMA_VERSION: u32 = 1;

/// On-disk metadata recorded in `<state_dir>/templates/<key>/template.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldenTemplateMeta {
    pub schema_version: u32,
    pub runtime_identifier: String,
    pub device_type_identifier: String,
    #[serde(default)]
    pub launchd_sim_sha256: Option<String>,
    pub source_udid: String,
    pub created_at_epoch_s: u64,
}

/// Summary of one captured golden template returned by [`list_templates`] and [`capture_template`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TemplateListEntry {
    pub key: String,
    pub runtime_identifier: String,
    pub device_type_identifier: String,
    pub launchd_sim_sha256: Option<String>,
    pub source_udid: String,
    pub created_at_epoch_s: u64,
    pub data_dir: PathBuf,
}

fn sanitize_component(raw: &str) -> String {
    let sanitized: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "unnamed".to_owned()
    } else {
        sanitized
    }
}

/// Compute canonical template directory key `<sanitized-rt>__<sanitized-devtype>`.
#[must_use]
pub fn template_key(runtime_identifier: &str, device_type_identifier: &str) -> String {
    format!(
        "{}__{}",
        sanitize_component(runtime_identifier),
        sanitize_component(device_type_identifier)
    )
}

/// Root directory storing golden pre-migrated device templates under `XSIM_STATE_DIR`.
#[must_use]
pub fn templates_root(paths: &XsimPaths) -> PathBuf {
    paths.state_dir.join("templates")
}

/// Concrete directory path for one runtime + device-type golden template.
#[must_use]
pub fn template_dir(
    paths: &XsimPaths,
    runtime_identifier: &str,
    device_type_identifier: &str,
) -> PathBuf {
    templates_root(paths).join(template_key(runtime_identifier, device_type_identifier))
}

fn load_template_meta(dir: &Path) -> Option<GoldenTemplateMeta> {
    let text = fs::read_to_string(dir.join("template.json")).ok()?;
    let meta: GoldenTemplateMeta = serde_json::from_str(&text).ok()?;
    if meta.schema_version != TEMPLATE_SCHEMA_VERSION {
        return None;
    }
    Some(meta)
}

fn dir_is_nonempty(dir: &Path) -> Result<bool, String> {
    let mut entries =
        fs::read_dir(dir).map_err(|e| format!("read_dir `{}` failed: {e}", dir.display()))?;
    Ok(entries.next().is_some())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", dst.display()))?;
    let entries =
        fs::read_dir(src).map_err(|e| format!("read_dir `{}` failed: {e}", src.display()))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("read_dir entry failed: {e}"))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|e| format!("lstat `{}` failed: {e}", src_path.display()))?;
        let ftype = meta.file_type();
        if ftype.is_symlink() {
            let target = fs::read_link(&src_path)
                .map_err(|e| format!("read_link `{}` failed: {e}", src_path.display()))?;
            symlink(&target, &dst_path)
                .map_err(|e| format!("symlink `{}` failed: {e}", dst_path.display()))?;
        } else if ftype.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
            drop(fs::set_permissions(&dst_path, meta.permissions()));
        } else if ftype.is_file() {
            fs::copy(&src_path, &dst_path)
                .map_err(|e| format!("copy `{}` failed: {e}", src_path.display()))?;
            drop(fs::set_permissions(&dst_path, meta.permissions()));
        }
    }
    Ok(())
}

/// Clone a device `data/` tree, preserving rootless Podman subuid ownership when available.
///
/// # Errors
/// Returns an error string when directory creation or copying fails.
pub fn clone_data_tree(src: &Path, dst: &Path, engine: ContainerEngine) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", dst.display()))?;
    if !dir_is_nonempty(src)? {
        return Ok(());
    }
    let src_dot = format!("{}/.", src.display());
    let dst_arg = dst.display().to_string();
    if engine == ContainerEngine::Podman
        && let Ok(out) = Command::new("podman")
            .args(["unshare", "cp", "-a", "--reflink=auto", &src_dot, &dst_arg])
            .output()
        && out.status.success()
    {
        return Ok(());
    }
    if let Ok(out) = Command::new("cp")
        .args(["-a", "--reflink=auto", &src_dot, &dst_arg])
        .output()
        && out.status.success()
    {
        return Ok(());
    }
    copy_dir_recursive(src, dst)
}

fn clean_tmp_dir(tmp_dir: &Path, engine: ContainerEngine) {
    if !tmp_dir.exists() {
        return;
    }
    if engine == ContainerEngine::Podman {
        let arg = tmp_dir.display().to_string();
        let ok = Command::new("podman")
            .args([
                "unshare",
                "sh",
                "-c",
                "rm -rf \"$1\" && mkdir -m 1777 -p \"$1\"",
                "_",
                &arg,
            ])
            .status()
            .is_ok_and(|st| st.success());
        if ok {
            return;
        }
    }
    drop(fs::remove_dir_all(tmp_dir));
    if fs::create_dir_all(tmp_dir).is_ok() {
        drop(fs::set_permissions(
            tmp_dir,
            fs::Permissions::from_mode(0o1777),
        ));
    }
}

/// Locate a compatible golden template `data/` directory for `runtime`, if captured.
#[must_use]
pub fn find_matching_template(paths: &XsimPaths, runtime: &DiscoveredRuntime) -> Option<PathBuf> {
    let dir = template_dir(
        paths,
        &runtime.runtime_identifier,
        &runtime.device_type_identifier,
    );
    let meta = load_template_meta(&dir)?;
    if meta.runtime_identifier != runtime.runtime_identifier
        || meta.device_type_identifier != runtime.device_type_identifier
    {
        return None;
    }
    if let (Some(tpl_sha), Some(rt_sha)) = (
        meta.launchd_sim_sha256.as_deref(),
        runtime.manifest.launchd_sim_sha256.as_deref(),
    ) && !tpl_sha.is_empty()
        && !rt_sha.is_empty()
        && tpl_sha != rt_sha
    {
        return None;
    }
    let data_dir = dir.join("data");
    data_dir.is_dir().then_some(data_dir)
}

/// Capture an atomically versioned golden template from a shut-down migrated device.
///
/// # Errors
/// Returns an error string when the device has not completed migration or template staging fails.
pub fn capture_template(
    paths: &XsimPaths,
    engine: ContainerEngine,
    dev: &StoredDevice,
    launchd_sim_sha256: Option<String>,
) -> Result<TemplateListEntry, String> {
    let layout = device_layout(paths, &dev.udid);
    let migration_plist = layout
        .data_dir
        .join("Library/Preferences/com.apple.migration.plist");
    if !migration_plist.is_file() {
        return Err(format!(
            "device `{}` has not completed migration (`{}` missing)",
            dev.udid,
            migration_plist.display()
        ));
    }
    let root = templates_root(paths);
    fs::create_dir_all(&root)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", root.display()))?;
    let key = template_key(&dev.runtime_identifier, &dev.device_type_identifier);
    let staging = root.join(format!(".staging-{key}-{}", process::id()));
    if staging.exists() {
        crate::session::remove_dir_tree(&staging, engine)?;
    }
    fs::create_dir_all(&staging)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", staging.display()))?;

    let staging_data = staging.join("data");
    if let Err(err) = clone_data_tree(&layout.data_dir, &staging_data, engine) {
        drop(crate::session::remove_dir_tree(&staging, engine));
        return Err(err);
    }
    clean_tmp_dir(&staging_data.join("tmp"), engine);

    let created_at_epoch_s = now_epoch_secs();
    let meta = GoldenTemplateMeta {
        schema_version: TEMPLATE_SCHEMA_VERSION,
        runtime_identifier: dev.runtime_identifier.clone(),
        device_type_identifier: dev.device_type_identifier.clone(),
        launchd_sim_sha256: launchd_sim_sha256.clone(),
        source_udid: dev.udid.clone(),
        created_at_epoch_s,
    };
    let meta_json = serde_json::to_string_pretty(&meta)
        .map_err(|e| format!("serialize template metadata failed: {e}"))?;
    if let Err(err) = fs::write(staging.join("template.json"), format!("{meta_json}\n")) {
        drop(crate::session::remove_dir_tree(&staging, engine));
        return Err(format!("write template.json failed: {err}"));
    }

    let final_dir = root.join(&key);
    if final_dir.exists() {
        crate::session::remove_dir_tree(&final_dir, engine)?;
    }
    fs::rename(&staging, &final_dir)
        .map_err(|e| format!("rename `{}` failed: {e}", final_dir.display()))?;

    Ok(TemplateListEntry {
        key,
        runtime_identifier: meta.runtime_identifier,
        device_type_identifier: meta.device_type_identifier,
        launchd_sim_sha256,
        source_udid: meta.source_udid,
        created_at_epoch_s,
        data_dir: final_dir.join("data"),
    })
}

/// List all valid captured golden templates under `<state_dir>/templates/`.
///
/// # Errors
/// Returns an error string when the templates directory cannot be read.
pub fn list_templates(paths: &XsimPaths) -> Result<Vec<TemplateListEntry>, String> {
    let root = templates_root(paths);
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries_out = Vec::new();
    let dir_iter =
        fs::read_dir(&root).map_err(|e| format!("read_dir `{}` failed: {e}", root.display()))?;
    for entry_res in dir_iter {
        let entry = entry_res.map_err(|e| format!("read_dir entry failed: {e}"))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Some(meta) = load_template_meta(&path) else {
            continue;
        };
        entries_out.push(TemplateListEntry {
            key: name.to_owned(),
            runtime_identifier: meta.runtime_identifier,
            device_type_identifier: meta.device_type_identifier,
            launchd_sim_sha256: meta.launchd_sim_sha256,
            source_udid: meta.source_udid,
            created_at_epoch_s: meta.created_at_epoch_s,
            data_dir: path.join("data"),
        });
    }
    entries_out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(entries_out)
}

/// Delete one template by key (or `"all"`) under `<state_dir>/templates/`.
///
/// # Errors
/// Returns an error string when the target does not match any template or removal fails.
pub fn delete_template(
    paths: &XsimPaths,
    engine: ContainerEngine,
    target: &str,
) -> Result<usize, String> {
    let needle = target.trim();
    if needle.is_empty() {
        return Err("template target cannot be empty".to_owned());
    }
    let existing = list_templates(paths)?;
    let root = templates_root(paths);
    let mut removed = 0_usize;
    for tpl in existing {
        if needle.eq_ignore_ascii_case("all") || tpl.key == needle {
            crate::session::remove_dir_tree(&root.join(&tpl.key), engine)?;
            removed += 1;
        }
    }
    if removed == 0 && !needle.eq_ignore_ascii_case("all") {
        return Err(format!("template `{needle}` not found"));
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_runtime(root: &Path, launchd_sha: Option<&str>) -> DiscoveredRuntime {
        DiscoveredRuntime {
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            runtime_name: "iOS 26.5".to_owned(),
            version: "26.5".to_owned(),
            build_version: "23F77".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
            device_type_name: "iPhone 17e".to_owned(),
            product_family: "iPhone".to_owned(),
            prepared_dir: root.join("prepared"),
            manifest: xsim_runtime::manifest::PreparedRuntimeManifest {
                schema: "xsim-prepared-runtime-v1".to_owned(),
                engine: "podman".to_owned(),
                image: "localhost/xsim-runtime:wave6.28".to_owned(),
                runtime_root: root.join("RuntimeRoot"),
                runtime_version: "26.5".to_owned(),
                runtime_build: "23F77".to_owned(),
                launchd_sim_sha256: launchd_sha.map(ToOwned::to_owned),
                coresim: xsim_runtime::manifest::CoreSimMeta {
                    coresim_root: root.join("coresim"),
                    coresimulator_version: None,
                    device_type_name: "iPhone 17e".to_owned(),
                    model_identifier: None,
                },
                dyld_cache: None,
                catalog: xsim_runtime::manifest::CatalogMeta {
                    catalog_sha256: "a".repeat(64),
                    entitlements_sha256: "b".repeat(64),
                },
                ro_hash_index_sha256: None,
                overlay: xsim_runtime::manifest::OverlayMeta {
                    overlay_dir: root.join("overlay"),
                },
                bridges: None,
            },
        }
    }

    #[test]
    fn captures_matches_lists_clones_and_deletes_golden_template() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = PathBuf::from(format!("/tmp/xsim-tpl-{nanos}"));
        let paths = XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        let dev = StoredDevice {
            udid: "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE".to_owned(),
            name: "Golden".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            created_at_epoch_s: 1,
            last_booted_at: None,
        };
        let layout = device_layout(&paths, &dev.udid);
        fs::create_dir_all(layout.data_dir.join("Library/Preferences")).unwrap();
        fs::create_dir_all(layout.data_dir.join("tmp/stale")).unwrap();
        fs::write(layout.data_dir.join("tmp/stale/junk"), b"tmp").unwrap();
        fs::write(
            layout
                .data_dir
                .join("Library/Preferences/com.apple.migration.plist"),
            b"migrated",
        )
        .unwrap();

        let entry = capture_template(
            &paths,
            ContainerEngine::Docker,
            &dev,
            Some("sha-one".to_owned()),
        )
        .unwrap();
        assert!(!entry.data_dir.join("tmp/stale").exists());
        assert!(entry.data_dir.join("tmp").is_dir());
        assert_eq!(list_templates(&paths).unwrap().len(), 1);

        let rt_match = test_runtime(&root, Some("sha-one"));
        assert_eq!(
            find_matching_template(&paths, &rt_match),
            Some(entry.data_dir.clone())
        );
        let rt_mismatch = test_runtime(&root, Some("sha-two"));
        assert_eq!(find_matching_template(&paths, &rt_mismatch), None);

        let dst_data = root.join("cloned-data");
        clone_data_tree(&entry.data_dir, &dst_data, ContainerEngine::Docker).unwrap();
        assert!(
            dst_data
                .join("Library/Preferences/com.apple.migration.plist")
                .is_file()
        );

        assert_eq!(
            delete_template(&paths, ContainerEngine::Docker, &entry.key).unwrap(),
            1
        );
        assert_eq!(list_templates(&paths).unwrap(), []);
        assert!(fs::remove_dir_all(&root).is_ok());
    }
}
