//! Prepare an installed runtime again for another runtime image, from its own unpacked files.
//!
//! A prepared runtime names the image it was prepared for and boots with that image. After an
//! `xsim` update the bridges, catalog and overlay must be built again for the new image. That
//! needs only the unpacked Apple files, which stay on disk, so the `.dmg` is not needed.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{CWD, RenameFlags, renameat_with};

use crate::prepare::{
    DmgPreflightPlan, Preparation, RuntimeAddInput, RuntimeSource, StagingGuard,
    format_dmg_preflight_failure, make_staging_dir, remove_tree_forced, resolve_exe_preflight,
    rewrite_json_path_prefixes, rewrite_staged_metadata, run_image_worker, select_backend,
    validate_coresim_root,
};
use crate::{ContainerEngine, PreparedRuntimeManifest, cache_order, dyld_cache};

const MANIFEST: &str = "prepared-manifest.json";
const RUNTIME_ROOT: &str = "RuntimeRoot";
const STAGING_PREFIX: &str = ".staging-refresh-";

/// Inputs for [`refresh_runtime`].
#[derive(Debug, Clone)]
pub struct RuntimeRefreshInput<'a> {
    /// Directory of the installed runtime, with its `prepared-manifest.json`.
    pub prepared_dir: &'a Path,
    pub engine: ContainerEngine,
    pub image: &'a str,
    pub env_vars: &'a BTreeMap<String, String>,
}

/// Build the generated parts of an installed runtime again for `input.image`.
///
/// The Apple files are mounted read-only while the new parts are built beside the installed
/// runtime, and move into the result only when it is complete. Nothing may use the runtime
/// during the call.
///
/// # Errors
/// Returns an error when the runtime or image cannot be used, or when preparation fails. The
/// installed runtime then stays as it was.
pub fn refresh_runtime(
    input: &RuntimeRefreshInput<'_>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<PreparedRuntimeManifest, String> {
    let dest = input
        .prepared_dir
        .canonicalize()
        .map_err(|e| format!("resolve `{}`: {e}", input.prepared_dir.display()))?;
    let parent = dest
        .parent()
        .ok_or("a runtime directory needs a parent directory")?;
    restore_interrupted(&dest, parent)?;
    let installed = PreparedRuntimeManifest::from_file(&dest.join(MANIFEST))?;
    let plan = plan_refresh(input, &dest, &installed)?;
    rebuild(input, &dest, parent, &installed, &plan, on_progress)
}

fn rebuild(
    input: &RuntimeRefreshInput<'_>,
    dest: &Path,
    parent: &Path,
    installed: &PreparedRuntimeManifest,
    plan: &DmgPreflightPlan,
    on_progress: &mut dyn FnMut(&str),
) -> Result<PreparedRuntimeManifest, String> {
    let RuntimeSource::Unpacked(files) = &plan.source else {
        return Err("a refresh needs unpacked runtime files".to_owned());
    };

    let staging = make_staging_dir(parent, "refresh")?;
    let mut guard = StagingGuard::arm(staging.clone());
    on_progress(&format!(
        "Refreshing runtime iOS {} ({}) for {}...",
        installed.runtime_version, installed.runtime_build, input.image
    ));
    let request = add_input(input, files, parent);
    let plan = &renew_cache(plan, &request, dest, installed, &staging, on_progress);
    run_image_worker(plan, &request, &staging, Some(dest), on_progress)?;
    if !files.starts_with(dest) {
        let receipt = staging.join(MANIFEST);
        let mounted = Path::new("/output").join(RUNTIME_ROOT);
        rewrite_json_path_prefixes(&receipt, &[&mounted], files, None)?;
    }
    rewrite_staged_metadata(&staging, &[&staging, Path::new("/output")], dest, None)?;
    let refreshed = PreparedRuntimeManifest::from_file(&staging.join(MANIFEST))?;
    if refreshed.runtime_build != installed.runtime_build
        || (installed.launchd_sim_sha256.is_some()
            && refreshed.launchd_sim_sha256 != installed.launchd_sim_sha256)
    {
        return Err("the runtime files do not match the installed manifest".to_owned());
    }

    let kept = kept_entries(dest, plan);
    // From here the staging directory can hold the only copy of the Apple files.
    guard.disarm();
    swap(dest, &staging, &kept)?;
    if let Err(err) = remove_tree_forced(&staging) {
        on_progress(&format!("Could not remove the previous parts: {err}"));
    }
    on_progress(&format!(
        "Runtime iOS {} ({}) is ready.",
        refreshed.runtime_version, refreshed.runtime_build
    ));
    Ok(refreshed)
}

/// Bring the cache of the runtime up to date. One outside the runtime belongs to somebody else.
///
/// Whatever fails here, the installed cache still works.
fn renew_cache(
    plan: &DmgPreflightPlan,
    input: &RuntimeAddInput<'_>,
    dest: &Path,
    installed: &PreparedRuntimeManifest,
    staging: &Path,
    on_progress: &mut dyn FnMut(&str),
) -> DmgPreflightPlan {
    let mut plan = plan.clone();
    let Some(cache) = plan.dyld_cache_dir.clone().filter(|c| c.starts_with(dest)) else {
        return plan;
    };
    if let Some(builder) = &plan.cache_builder
        && dyld_cache::has_other_host_libraries(&plan, input, installed)
    {
        let files = input.path;
        match dyld_cache::build_shared_cache(&plan, input, files, builder, staging, on_progress) {
            Ok(cache) => {
                plan.dyld_cache_dir = Some(cache);
                return plan;
            }
            Err(error) => on_progress(&format!(
                "The shared library cache stays as it is, so programs start slower than they could: {error}"
            )),
        }
    }
    // The cache of an older version.
    match cache_order::order_installed(&cache) {
        Ok(false) => {}
        Ok(true) => on_progress("Ordered the shared library cache, so programs start faster."),
        Err(error) => on_progress(&format!(
            "The shared library cache keeps its order: {error}"
        )),
    }
    plan
}

fn plan_refresh(
    input: &RuntimeRefreshInput<'_>,
    dest: &Path,
    installed: &PreparedRuntimeManifest,
) -> Result<DmgPreflightPlan, String> {
    let files = installed
        .runtime_root
        .canonicalize()
        .map_err(|e| format!("runtime files `{}`: {e}", installed.runtime_root.display()))?;
    // A runtime prepared without Xcode, or whose Xcode files are gone, gets xsim's own parts.
    let coresim_root = Some(installed.coresim.coresim_root.clone())
        .filter(|root| validate_coresim_root(root).is_ok());
    let mut issues = Vec::new();
    let engine_bin = resolve_exe_preflight(input.env_vars, input.engine.as_str(), &mut issues)
        .ok_or_else(|| format_dmg_preflight_failure(&issues))?;
    let backend = select_backend(
        &add_input(input, &files, &files),
        &engine_bin,
        true,
        coresim_root.is_none(),
    )?;
    if !matches!(backend, Preparation::Image { .. }) {
        return Err(format!("{} cannot prepare runtimes", input.image));
    }
    Ok(DmgPreflightPlan {
        source: RuntimeSource::Unpacked(files),
        coresim_root,
        catalog_dir: None,
        dyld_cache_dir: reusable_cache(installed),
        cache_builder: dyld_cache::complete_resources(&dest.join(dyld_cache::RESOURCES_DIR)),
        engine_bin,
        backend,
    })
}

/// The shared cache of the installed runtime, unless it must be built again.
fn reusable_cache(installed: &PreparedRuntimeManifest) -> Option<PathBuf> {
    let cache = installed.dyld_cache.as_ref()?;
    (!installed.has_stale_dyld_cache()).then(|| cache.path.clone())
}

const fn add_input<'a>(
    input: &RuntimeRefreshInput<'a>,
    files: &'a Path,
    runtimes_dir: &'a Path,
) -> RuntimeAddInput<'a> {
    RuntimeAddInput {
        path: files,
        coresim_root: None,
        catalog_dir: None,
        dyld_cache_dir: None,
        runtimes_dir,
        engine: input.engine,
        pinned_image: input.image,
        env_vars: input.env_vars,
    }
}

/// Entries of the installed directory that hold inputs and must move into the new one.
/// The Apple files come first: their absence marks an interrupted swap.
fn kept_entries(dest: &Path, plan: &DmgPreflightPlan) -> Vec<OsString> {
    let mut kept = Vec::new();
    if dest.join(RUNTIME_ROOT).symlink_metadata().is_ok() {
        kept.push(OsString::from(RUNTIME_ROOT));
    }
    let inputs = [
        plan.coresim_root.as_ref(),
        plan.dyld_cache_dir.as_ref(),
        plan.cache_builder.as_ref(),
    ];
    for path in inputs.into_iter().flatten() {
        let Ok(rel) = path.strip_prefix(dest) else {
            continue;
        };
        if let Some(Component::Normal(name)) = rel.components().next()
            && !kept.iter().any(|known| known == name)
        {
            kept.push(name.to_os_string());
        }
    }
    kept
}

fn swap(dest: &Path, staging: &Path, kept: &[OsString]) -> Result<(), String> {
    for (moved, name) in kept.iter().enumerate() {
        if let Err(err) = move_entry(dest, staging, name) {
            move_back(dest, staging, kept.get(..moved).unwrap_or_default())?;
            return Err(err);
        }
    }
    if let Err(err) = renameat_with(CWD, staging, CWD, dest, RenameFlags::EXCHANGE) {
        move_back(dest, staging, kept)?;
        return Err(format!("replace `{}`: {err}", dest.display()));
    }
    Ok(())
}

fn move_back(dest: &Path, staging: &Path, names: &[OsString]) -> Result<(), String> {
    // In reverse, so that the Apple files, which mark an interruption, return last.
    for name in names.iter().rev() {
        move_entry(staging, dest, name)?;
    }
    Ok(())
}

/// Move one directory or symlink between two directories of the same filesystem.
fn move_entry(from: &Path, to: &Path, name: &OsStr) -> Result<(), String> {
    let (source, target) = (from.join(name), to.join(name));
    let fail = |e: std::io::Error| format!("move `{}`: {e}", source.display());
    // The worker leaves an empty mount point here.
    match fs::remove_dir(&target) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(fail(e)),
        _ => {}
    }
    let meta = source.symlink_metadata().map_err(fail)?;
    if meta.file_type().is_symlink() {
        symlink(fs::read_link(&source).map_err(fail)?, &target).map_err(fail)?;
        return fs::remove_file(&source).map_err(fail);
    }
    // Moving a directory updates its parent link, which needs write permission on it.
    let mode = meta.permissions().mode() & 0o7777;
    fs::set_permissions(&source, fs::Permissions::from_mode(mode | 0o200)).map_err(fail)?;
    let renamed = fs::rename(&source, &target).map_err(fail);
    let current = if renamed.is_ok() { &target } else { &source };
    let restored = fs::set_permissions(current, fs::Permissions::from_mode(mode)).map_err(fail);
    renamed.and(restored)
}

/// Return the Apple files after a refresh was killed between moving them and replacing the runtime.
fn restore_interrupted(dest: &Path, parent: &Path) -> Result<(), String> {
    let Ok(manifest) = PreparedRuntimeManifest::from_file(&dest.join(MANIFEST)) else {
        return Ok(());
    };
    if manifest.runtime_root.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(parent).map_err(|e| e.to_string())? {
        let staging = entry.map_err(|e| e.to_string())?.path();
        let is_refresh = staging
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(STAGING_PREFIX));
        if !is_refresh
            || !staging
                .join(RUNTIME_ROOT)
                .join("sbin/launchd_sim")
                .is_file()
        {
            continue;
        }
        let Ok(left) = PreparedRuntimeManifest::from_file(&staging.join(MANIFEST)) else {
            continue;
        };
        if left.runtime_build != manifest.runtime_build {
            continue;
        }
        let mut names = vec![OsString::from(RUNTIME_ROOT)];
        let builder = dest.join(dyld_cache::RESOURCES_DIR);
        let inputs = [
            Some(&manifest.coresim.coresim_root),
            manifest.dyld_cache.as_ref().map(|cache| &cache.path),
            Some(&builder),
        ];
        for path in inputs.into_iter().flatten() {
            if let Ok(rel) = path.strip_prefix(dest)
                && let Some(Component::Normal(name)) = rel.components().next()
                && !dest.join(name).exists()
                && staging.join(name).exists()
            {
                names.push(name.to_os_string());
            }
        }
        move_back(dest, &staging, &names)?;
        return remove_tree_forced(&staging);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepare::tests::{fresh_dir, seed_coresim, seed_exec};
    use serde_json::json;
    use std::os::unix::fs::MetadataExt;

    // Stands in for `podman run`: writes the worker's outputs into the `/output` mount.
    const ENGINE: &str = r#"#!/usr/bin/python3
import json, pathlib, sys
mounts = {}
for flag, value in zip(sys.argv, sys.argv[1:]):
    if flag == "-v":
        source, target, mode = value.split(":")
        mounts[target] = (pathlib.Path(source), mode)
if "host-libraries" in sys.argv:
    answer = pathlib.Path(__file__).with_name("host-libraries")
    sys.exit(print(answer.read_text()) if answer.exists() else 2)
if "dyld-cache" in sys.argv:
    root, mode = mounts["/ios-mount"]
    assert mode == "ro" and mounts["/var/lib/xsim/sim-resources"][1] == "ro"
    if (root / "no-cache").exists():
        sys.exit("cache failed")
    (mounts["/var/lib/xsim/dyld-cache"][0] / "built").touch()
    sys.exit()
out = mounts["/output"][0]
root, mode = mounts["/output/RuntimeRoot"]
assert mode == "ro" and "unpack" not in sys.argv and "/dev/fuse" not in sys.argv
assert "--generate-catalog" in sys.argv
assert mounts["/input/previous"][1] == "ro" and "XSIM_REFRESH=1" in sys.argv
if (root / "fail").exists():
    sys.exit("worker failed")
for name in ["overlay/usr/lib/system/libsystem_sim_kernel.dylib", "bridges/iokit-power-bridge",
             "bridges/XsimBootstrapSpawn.dylib", "catalog/server.v2.tsv", "catalog/entitlements.bin",
             "catalog/ro-hash-index.bin", "ino-index.bin"]:
    path = out / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("new")
manifest = json.loads((root.parent / "expected.json").read_text())
if "/input/dyld" not in mounts:
    manifest["dyld_cache"] = None
(out / "prepared-manifest.json").write_text(json.dumps(manifest))
"#;

    struct Fixture {
        base: PathBuf,
        dest: PathBuf,
        plan: DmgPreflightPlan,
        env: BTreeMap<String, String>,
    }

    fn manifest(image: &str, root: &Path, coresim: &Path, cache: &Path, base: &Path) -> String {
        json!({
            "schema": "xsim-prepared-runtime-v1",
            "engine": "podman",
            "image": image,
            "runtime_root": root,
            "runtime_version": "26.5",
            "runtime_build": "23F77",
            "launchd_sim_sha256": "same",
            "coresim": { "coresim_root": coresim, "device_type_name": "iPhone 17e" },
            "dyld_cache": { "path": cache },
            "catalog": { "catalog_sha256": "aa", "entitlements_sha256": "bb" },
            "overlay": { "overlay_dir": base.join("overlay") }
        })
        .to_string()
    }

    fn fixture(label: &str) -> Fixture {
        let base = fresh_dir(label).canonicalize().unwrap();
        let dest = base.join("runtimes/ios/26.5");
        let files = dest.join(RUNTIME_ROOT);
        for dir in ["sbin", "System/Library/CoreServices"] {
            fs::create_dir_all(files.join(dir)).unwrap();
        }
        fs::write(files.join("sbin/launchd_sim"), b"sim").unwrap();
        let version = "System/Library/CoreServices/SystemVersion.plist";
        fs::write(files.join(version), b"plist").unwrap();
        let coresim = dest.join("CoreSimulator");
        seed_coresim(&coresim);
        let cache = dest.join("dyld-cache");
        fs::create_dir(&cache).unwrap();
        fs::create_dir(dest.join("overlay")).unwrap();
        fs::write(dest.join("overlay/stale"), b"old").unwrap();
        let old = manifest("old", &files, &coresim, &cache, &dest);
        fs::write(dest.join(MANIFEST), old).unwrap();
        let output = Path::new("/output");
        let new = manifest(
            "new",
            &output.join(RUNTIME_ROOT),
            Path::new("/input/coresim"),
            Path::new("/input/dyld"),
            output,
        );
        fs::write(dest.join("expected.json"), new).unwrap();
        fs::set_permissions(&files, fs::Permissions::from_mode(0o555)).unwrap();
        seed_exec(&base.join("bin"), "podman", ENGINE);
        let plan = DmgPreflightPlan {
            source: RuntimeSource::Unpacked(files),
            coresim_root: Some(coresim),
            catalog_dir: None,
            dyld_cache_dir: Some(cache),
            cache_builder: None,
            engine_bin: base.join("bin/podman"),
            backend: Preparation::Image {
                image_id: "id".to_owned(),
                power: "/bin/true".into(),
            },
        };
        let env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
        Fixture {
            base,
            dest,
            plan,
            env,
        }
    }

    impl Fixture {
        fn parent(&self) -> &Path {
            self.dest.parent().unwrap()
        }

        fn run(&self) -> Result<PreparedRuntimeManifest, String> {
            self.run_with(&mut |_| {})
        }

        fn run_with(
            &self,
            on_progress: &mut dyn FnMut(&str),
        ) -> Result<PreparedRuntimeManifest, String> {
            let installed = PreparedRuntimeManifest::from_file(&self.dest.join(MANIFEST))?;
            let input = RuntimeRefreshInput {
                prepared_dir: &self.dest,
                engine: ContainerEngine::Podman,
                image: "new",
                env_vars: &self.env,
            };
            rebuild(
                &input,
                &self.dest,
                self.parent(),
                &installed,
                &self.plan,
                on_progress,
            )
        }

        fn siblings(&self) -> usize {
            fs::read_dir(self.parent()).unwrap().count()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            drop(remove_tree_forced(&self.base));
        }
    }

    #[test]
    fn refresh_replaces_generated_parts_and_keeps_the_apple_files() {
        let f = fixture("refresh-ok");
        let files = f.dest.join(RUNTIME_ROOT);
        let before = fs::metadata(&files).unwrap();
        let refreshed = f.run().unwrap();
        assert_eq!(refreshed.image, "new");
        assert_eq!(refreshed.runtime_root, files);
        assert_eq!(refreshed.coresim.coresim_root, f.dest.join("CoreSimulator"));
        assert_eq!(
            refreshed.dyld_cache.unwrap().path,
            f.dest.join("dyld-cache")
        );
        // The inode index of the runtime refers to these exact files.
        let after = fs::metadata(&files).unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.permissions().mode(), before.permissions().mode());
        validate_coresim_root(&f.dest.join("CoreSimulator")).unwrap();
        assert!(!f.dest.join("overlay/stale").exists());
        assert!(f.dest.join("ino-index.bin").is_file());
        assert_eq!(f.siblings(), 1);
    }

    #[test]
    fn refresh_without_xcode_uses_the_descriptions_that_the_worker_wrote() {
        let mut f = fixture("refresh-own");
        f.plan.coresim_root = None;
        let expected = f.dest.join("expected.json");
        let own = fs::read_to_string(&expected)
            .unwrap()
            .replace("/input/coresim", "/output/devices");
        fs::write(&expected, own).unwrap();
        let refreshed = f.run().unwrap();
        assert_eq!(refreshed.coresim.coresim_root, f.dest.join("devices"));
        // Nothing uses Apple's parts any more, so they go with the previous version.
        assert!(!f.dest.join("CoreSimulator").exists());
        assert!(f.dest.join(RUNTIME_ROOT).join("sbin/launchd_sim").is_file());
        assert_eq!(f.siblings(), 1);
    }

    #[test]
    fn refresh_supports_runtime_files_outside_the_installed_directory() {
        let mut f = fixture("refresh-outside");
        let outside = f.base.join("outside");
        fs::create_dir(&outside).unwrap();
        move_entry(&f.dest, &outside, OsStr::new(RUNTIME_ROOT)).unwrap();
        fs::rename(f.dest.join("expected.json"), outside.join("expected.json")).unwrap();
        let files = outside.join(RUNTIME_ROOT);
        symlink(&files, f.dest.join(RUNTIME_ROOT)).unwrap();
        f.plan.source = RuntimeSource::Unpacked(files.clone());
        let refreshed = f.run().unwrap();
        assert_eq!(refreshed.runtime_root, files);
        assert_eq!(fs::read_link(f.dest.join(RUNTIME_ROOT)).unwrap(), files);
        assert!(files.join("sbin/launchd_sim").is_file());
    }

    #[test]
    fn refresh_builds_a_missing_shared_cache_from_the_kept_builder() {
        let mut f = fixture("refresh-cache");
        fs::remove_dir(f.dest.join("dyld-cache")).unwrap();
        let builder = f.dest.join(dyld_cache::RESOURCES_DIR);
        fs::create_dir(&builder).unwrap();
        for name in dyld_cache::BUILDER_FILES {
            fs::write(builder.join(name), b"x").unwrap();
        }
        f.plan.dyld_cache_dir = None;
        f.plan.cache_builder = Some(builder.clone());
        let expected = fs::read(f.dest.join("expected.json")).unwrap();
        // A failed build must not fail the refresh.
        let files = f.dest.join(RUNTIME_ROOT);
        fs::set_permissions(&files, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(files.join("no-cache"), b"").unwrap();
        assert_eq!(f.run().unwrap().dyld_cache, None);
        assert!(!f.dest.join("dyld-cache").exists());
        fs::remove_file(files.join("no-cache")).unwrap();
        fs::write(f.dest.join("expected.json"), expected).unwrap();
        let cache = f.run().unwrap().dyld_cache.unwrap().path;
        assert_eq!(cache, f.dest.join("dyld-cache"));
        assert!(cache.join("built").is_file());
        assert!(dyld_cache::complete_resources(&builder).is_some());
    }

    #[test]
    fn refresh_renews_the_shared_cache_for_other_libraries_of_the_image() {
        let mut f = fixture("refresh-renew");
        let cache = f.dest.join("dyld-cache");
        let builder = f.dest.join(dyld_cache::RESOURCES_DIR);
        fs::create_dir(&builder).unwrap();
        for name in dyld_cache::BUILDER_FILES {
            fs::write(builder.join(name), b"x").unwrap();
        }
        let expected = f.dest.join("expected.json");
        let mut new: serde_json::Value =
            serde_json::from_slice(&fs::read(&expected).unwrap()).unwrap();
        let kernel = "/usr/lib/system/libsystem_kernel.dylib";
        new["dyld_cache"]["host_libraries"] =
            json!({ kernel: { "inode": 7, "mtime": 8, "uuid": "ab" } });
        let new = new.to_string();
        let refresh = |f: &Fixture| {
            fs::write(&expected, &new).unwrap();
            let mut messages = Vec::new();
            let refreshed = f.run_with(&mut |line| messages.push(line.to_owned()));
            assert_eq!(refreshed.unwrap().dyld_cache.unwrap().path, cache);
            assert_eq!(f.siblings(), 1);
            (cache.join("built").exists(), messages.join("\n"))
        };
        // An older image cannot say what it has.
        f.plan.cache_builder = Some(builder);
        assert!(!refresh(&f).0);
        let answer = f.base.join("bin/host-libraries");
        fs::write(&answer, json!({ kernel: "ab" }).to_string()).unwrap();
        // The manifest of the last refresh names the same library.
        assert!(!refresh(&f).0);

        fs::write(&answer, json!({ kernel: "cd" }).to_string()).unwrap();
        // A failed build keeps the installed cache.
        let files = f.dest.join(RUNTIME_ROOT);
        fs::set_permissions(&files, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(files.join("no-cache"), b"").unwrap();
        fs::write(cache.join("old"), b"").unwrap();
        let (built, messages) = refresh(&f);
        assert!(!built && cache.join("old").exists());
        assert!(messages.contains("stays as it is") && messages.contains("cache failed"));
        fs::remove_file(files.join("no-cache")).unwrap();
        assert!(refresh(&f).0 && !cache.join("old").exists());
        fs::remove_file(cache.join("built")).unwrap();
        f.plan.cache_builder = None;
        assert!(!refresh(&f).0);
    }

    #[test]
    fn refresh_says_when_a_runtime_has_no_cache_and_no_builder() {
        let mut f = fixture("refresh-no-builder");
        fs::remove_dir(f.dest.join("dyld-cache")).unwrap();
        f.plan.dyld_cache_dir = None;
        let mut messages = Vec::new();
        let refreshed = f.run_with(&mut |line| messages.push(line.to_owned()));
        assert_eq!(refreshed.unwrap().dyld_cache, None);
        let hints = messages
            .iter()
            .filter(|line| *line == dyld_cache::NO_CACHE_HINT);
        assert_eq!(hints.count(), 1, "{messages:?}");
    }

    #[test]
    fn refresh_does_not_reuse_the_shared_cache_of_a_copied_runtime() {
        let f = fixture("refresh-stale-cache");
        let mut installed = PreparedRuntimeManifest::from_file(&f.dest.join(MANIFEST)).unwrap();
        assert_eq!(reusable_cache(&installed), Some(f.dest.join("dyld-cache")));
        let identity = crate::LibraryIdentity { inode: 0, mtime: 0 };
        let checked = BTreeMap::from([("/sbin/launchd_sim".to_owned(), identity)]);
        installed
            .dyld_cache
            .as_mut()
            .unwrap()
            .verified_against_runtime = Some(crate::CacheMatch { checked });
        assert_eq!(reusable_cache(&installed), None);
    }

    #[test]
    fn failed_refresh_leaves_the_installed_runtime_alone() {
        let f = fixture("refresh-fail");
        let files = f.dest.join(RUNTIME_ROOT);
        let manifest = fs::read(f.dest.join(MANIFEST)).unwrap();
        // Another runtime's files under this manifest are refused after the worker ran.
        let expected = f.dest.join("expected.json");
        let other = fs::read_to_string(&expected)
            .unwrap()
            .replace("same", "other");
        fs::write(&expected, other).unwrap();
        assert!(f.run().unwrap_err().contains("do not match"));
        fs::set_permissions(&files, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(files.join("fail"), b"").unwrap();
        assert!(f.run().unwrap_err().contains("worker failed"));
        assert_eq!(fs::read(f.dest.join(MANIFEST)).unwrap(), manifest);
        assert!(files.join("sbin/launchd_sim").is_file());
        assert!(f.dest.join("overlay/stale").is_file());
        assert_eq!(f.siblings(), 1);
    }

    #[test]
    fn interrupted_swap_is_undone_by_the_next_refresh() {
        let f = fixture("refresh-interrupted");
        let staging = make_staging_dir(f.parent(), "refresh").unwrap();
        fs::copy(f.dest.join(MANIFEST), staging.join(MANIFEST)).unwrap();
        for name in kept_entries(&f.dest, &f.plan) {
            move_entry(&f.dest, &staging, &name).unwrap();
        }
        assert!(!f.dest.join(RUNTIME_ROOT).exists());
        restore_interrupted(&f.dest, f.parent()).unwrap();
        assert!(f.dest.join("RuntimeRoot/sbin/launchd_sim").is_file());
        assert!(f.dest.join("dyld-cache").is_dir());
        validate_coresim_root(&f.dest.join("CoreSimulator")).unwrap();
        assert!(!staging.exists());
        // A complete runtime never takes files from a leftover directory.
        let leftover = make_staging_dir(f.parent(), "refresh").unwrap();
        restore_interrupted(&f.dest, f.parent()).unwrap();
        assert!(leftover.exists());
    }

    #[test]
    fn failed_swap_moves_the_apple_files_back() {
        let f = fixture("refresh-swap");
        let staging = make_staging_dir(f.parent(), "refresh").unwrap();
        let mut kept = kept_entries(&f.dest, &f.plan);
        assert_eq!(kept.len(), 3);
        kept.push(OsString::from("missing"));
        assert!(
            swap(&f.dest, &staging, &kept)
                .unwrap_err()
                .contains("missing")
        );
        assert!(f.dest.join("RuntimeRoot/sbin/launchd_sim").is_file());
        assert!(f.dest.join("dyld-cache").is_dir());
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    }
}
