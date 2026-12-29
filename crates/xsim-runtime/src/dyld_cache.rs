//! Build the shared library cache of a runtime while the runtime is prepared.
//!
//! Without the cache every simulator process loads its system libraries one by one. Apple's
//! cache builder comes with the runtime and runs in Darling with the access that a boot has.
//! The runtime also works without a cache, so a failed build does not fail the preparation.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cache_order;
use crate::manifest::{
    CONTAINER_DYLD_CACHE_MOUNT, ContainerIsolationProfile, ContainerNetworkMode, ContainerUidGid,
    PodmanUsernsMode, PreparedRuntimeManifest, SELINUX_ENFORCE, STALE_CACHE_HINT,
};
use crate::prepare::{
    DmgPreflightPlan, Preparation, RuntimeAddInput, apply_child_env, bind, remove_tree_forced,
    run_worker,
};
use crate::translations::TranslateInput;
use crate::{CONTAINER_RUNTIME_MOUNT, ContainerEngine};

/// Holds the finished cache inside a prepared runtime.
const CACHE_DIR: &str = "dyld-cache";
/// Holds Apple's cache builder inside a prepared runtime, for a later refresh.
pub(crate) const RESOURCES_DIR: &str = "sim-resources";
pub(crate) const RESOURCES_MOUNT: &str = "/var/lib/xsim/sim-resources";
pub(crate) const BUILDER_FILES: &[&str] = &[
    "update_dyld_sim_shared_cache",
    "dylib-order.txt",
    "dirty-data-segments-order.txt",
];

/// Return `dir` if it holds everything that the cache builder needs.
pub(crate) fn complete_resources(dir: &Path) -> Option<PathBuf> {
    BUILDER_FILES
        .iter()
        .all(|name| dir.join(name).is_file())
        .then(|| dir.to_path_buf())
}

/// Shown for a runtime that has neither a shared cache nor the builder for one.
pub(crate) const NO_CACHE_HINT: &str = "A runtime has no shared library cache, so its simulators start slower and need more memory. Its cache builder is only in the DMG. To get the cache, remove the runtime with `xsim simctl runtime delete <version>` and add it again with `xsim simctl runtime add <dmg>`.";

/// What the user can do about a shared cache that is missing or that `dyld` refuses.
///
/// A runtime that kept its cache builder gets no hint: a refresh for a new image tries again.
#[must_use]
pub fn shared_cache_hint(
    prepared_dir: &Path,
    manifest: &PreparedRuntimeManifest,
) -> Option<&'static str> {
    if manifest.has_stale_dyld_cache() {
        return Some(STALE_CACHE_HINT);
    }
    let builder = || complete_resources(&prepared_dir.join(RESOURCES_DIR));
    (manifest.dyld_cache.is_none() && builder().is_none()).then_some(NO_CACHE_HINT)
}

/// Build the cache for `runtime_files` below `staging`.
///
/// # Errors
/// Returns why there is no cache. The staging directory then has no part of it.
pub(crate) fn build_shared_cache(
    plan: &DmgPreflightPlan,
    input: &RuntimeAddInput<'_>,
    runtime_files: &Path,
    resources: &Path,
    staging: &Path,
    progress: &mut dyn FnMut(&str),
) -> Result<PathBuf, String> {
    let cache = staging.join(CACHE_DIR);
    let built = fs::create_dir(&cache)
        .map_err(|e| format!("create `{}`: {e}", cache.display()))
        .and_then(|()| cache_command(plan, input, runtime_files, resources, &cache))
        .and_then(|command| run_worker(command, progress));
    if let Err(error) = built {
        if let Err(error) = remove_tree_forced(&cache) {
            progress(&error);
        }
        return Err(error);
    }
    if let Err(error) = cache_order::order_new(&cache) {
        progress(&format!("The library cache keeps its order: {error}"));
    }
    Ok(cache)
}

/// Whether the image has other kernel, thread or platform libraries than the installed cache.
///
/// The cache still works, but `dyld` then patches every use of these libraries in every process. An image that
/// cannot answer is older and puts stand-ins in the cache.
pub(crate) fn has_other_host_libraries(
    plan: &DmgPreflightPlan,
    input: &RuntimeAddInput<'_>,
    installed: &PreparedRuntimeManifest,
) -> bool {
    let Some(cache) = &installed.dyld_cache else {
        return false;
    };
    let of_image = worker(plan, input, "host-libraries", &[])
        .and_then(|mut command| command.output().map_err(|e| e.to_string()))
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<BTreeMap<String, String>>(&output.stdout).ok())
        .unwrap_or_default();
    let same = |(path, uuid): (&String, &String)| {
        let cached = cache.host_libraries.get(path);
        cached.is_some_and(|library| library.uuid == *uuid)
    };
    !of_image.iter().all(same)
}

fn cache_command(
    plan: &DmgPreflightPlan,
    input: &RuntimeAddInput<'_>,
    runtime_files: &Path,
    resources: &Path,
    cache: &Path,
) -> Result<Command, String> {
    let mounts = [
        (runtime_files, CONTAINER_RUNTIME_MOUNT, "ro"),
        (resources, RESOURCES_MOUNT, "ro"),
        // Private to this preparation until it is published.
        (cache, CONTAINER_DYLD_CACHE_MOUNT, "rw,z"),
    ];
    worker(plan, input, "dyld-cache", &mounts)
}

/// One phase of the image's preparation script.
fn worker(
    plan: &DmgPreflightPlan,
    input: &RuntimeAddInput<'_>,
    phase: &str,
    mounts: &[(&Path, &str, &str)],
) -> Result<Command, String> {
    let Preparation::Image { image_id, .. } = &plan.backend else {
        return Err("missing image worker".into());
    };
    let image = TranslateInput {
        engine: input.engine,
        image: input.pinned_image,
        env_vars: input.env_vars,
    };
    worker_command(&plan.engine_bin, &image, phase, image_id, mounts)
}

/// Run one phase of the preparation script of `input.image` in a container without network.
pub(crate) fn worker_command(
    engine_bin: &Path,
    input: &TranslateInput<'_>,
    phase: &str,
    image_id: &str,
    mounts: &[(&Path, &str, &str)],
) -> Result<Command, String> {
    let mut cmd = Command::new(engine_bin);
    apply_child_env(&mut cmd, input.env_vars, None);
    cmd.args(["run", "--rm", "--pull=never", "--network=none"]);
    let mut flags = Vec::new();
    isolation(input.engine).push_flags(input.engine, &mut flags);
    cmd.args(flags);
    // Darling's prefix cannot be on the overlay filesystem of the container.
    cmd.args(["--tmpfs", "/tmp/xsim-dyld:rw,exec,mode=1777,size=256m"]);
    for (source, target, options) in mounts {
        bind(&mut cmd, source, target, options)?;
    }
    cmd.args([
        input.image,
        "python3",
        "-I",
        "-B",
        "/opt/xsim/runtime/prepare_worker.py",
        phase,
        input.engine.as_str(),
        input.image,
        image_id,
    ]);
    Ok(cmd)
}

fn isolation(engine: ContainerEngine) -> ContainerIsolationProfile {
    let mut profile = ContainerIsolationProfile::for_engine(engine);
    // Rootless Podman without keep-id maps container root 0:0 to the invoking user, who must own the cache.
    if engine == ContainerEngine::Podman {
        profile.identity = ContainerUidGid::rootless_keep_id_bootstrap();
    }
    profile.userns = PodmanUsernsMode::EngineDefault;
    profile.network = ContainerNetworkMode::EngineDefault;
    profile.configure_selinux(Path::new(SELINUX_ENFORCE));
    profile
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepare::RuntimeSource;
    use crate::prepare::tests::{fresh_dir, seed_exec};

    fn plan(engine_bin: &Path) -> DmgPreflightPlan {
        DmgPreflightPlan {
            source: RuntimeSource::Dmg("/dev/null".into()),
            coresim_root: Some("/usr".into()),
            catalog_dir: None,
            dyld_cache_dir: None,
            cache_builder: None,
            engine_bin: engine_bin.to_path_buf(),
            backend: Preparation::Image {
                image_id: "fixture".into(),
                power: "/bin/true".into(),
            },
        }
    }

    fn input<'a>(
        engine: ContainerEngine,
        dir: &'a Path,
        env_vars: &'a BTreeMap<String, String>,
    ) -> RuntimeAddInput<'a> {
        RuntimeAddInput {
            path: dir,
            coresim_root: None,
            catalog_dir: None,
            dyld_cache_dir: None,
            runtimes_dir: dir,
            engine,
            pinned_image: "image@sha256:fixture",
            env_vars,
        }
    }

    #[test]
    fn builder_runs_offline_and_can_write_only_the_cache() {
        let env = BTreeMap::new();
        for engine in [ContainerEngine::Docker, ContainerEngine::Podman] {
            let cmd = cache_command(
                &plan(Path::new(engine.as_str())),
                &input(engine, Path::new("/usr"), &env),
                Path::new("/usr"),
                Path::new("/etc"),
                Path::new("/tmp"),
            )
            .unwrap();
            let args = cmd
                .get_args()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(args.matches("--network").count(), 1, "{args}");
            assert!(args.contains("--network=none") && args.contains("--cap-drop ALL"));
            assert!(!args.contains("--privileged") && !args.contains("seccomp=unconfined"));
            assert!(args.contains("/usr:/ios-mount:ro"));
            assert!(args.contains(":/var/lib/xsim/sim-resources:ro"));
            assert_eq!(args.matches(":rw,z").count(), 1, "{args}");
            assert!(args.contains(":/var/lib/xsim/dyld-cache:rw,z"));
            // The cache files must belong to the invoking user under both engines.
            assert!(!args.contains("keep-id"));
            assert_eq!(
                args.contains("--user 0:0"),
                engine == ContainerEngine::Podman
            );
        }
    }

    #[test]
    fn failed_build_leaves_no_cache_and_says_why() {
        let root = fresh_dir("cache-build");
        let env = BTreeMap::new();
        let engine = root.join("bin/podman");
        for (body, works) in [
            ("#!/bin/sh\nexit 0\n", true),
            ("#!/bin/sh\necho 'no dylibs' >&2\nexit 1\n", false),
        ] {
            seed_exec(&root.join("bin"), "podman", body);
            let staging = root.join(if works { "good" } else { "bad" });
            fs::create_dir(&staging).unwrap();
            let mut shown = Vec::new();
            let cache = build_shared_cache(
                &plan(&engine),
                &input(ContainerEngine::Podman, &root, &env),
                &root,
                &root,
                &staging,
                &mut |line| shown.push(line.to_owned()),
            );
            assert_eq!(staging.join(CACHE_DIR).exists(), works);
            if works {
                assert_eq!(cache.unwrap(), staging.join(CACHE_DIR));
            } else {
                assert!(cache.unwrap_err().contains("no dylibs"));
                assert_eq!(shown, ["no dylibs"]);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incomplete_builder_files_are_not_used() {
        let root = fresh_dir("cache-resources");
        assert_eq!(complete_resources(&root), None);
        for name in BUILDER_FILES {
            assert_eq!(complete_resources(&root), None);
            fs::write(root.join(name), b"x").unwrap();
        }
        assert_eq!(complete_resources(&root), Some(root.clone()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_runtime_without_cache_and_builder_needs_the_dmg_again() {
        let dir = fresh_dir("cache-hint");
        let manifest = |cache: serde_json::Value| -> PreparedRuntimeManifest {
            let mut fields = serde_json::json!({
                "schema": "xsim-prepared-runtime-v1",
                "engine": "podman",
                "image": "image",
                "runtime_root": dir,
                "runtime_version": "26.5",
                "runtime_build": "23F77",
                "coresim": { "coresim_root": dir, "device_type_name": "iPhone 17e" },
                "catalog": { "catalog_sha256": "c", "entitlements_sha256": "e" },
                "overlay": { "overlay_dir": dir }
            });
            fields["dyld_cache"] = cache;
            serde_json::from_value(fields).unwrap()
        };
        let none = manifest(serde_json::Value::Null);
        assert_eq!(shared_cache_hint(&dir, &none), Some(NO_CACHE_HINT));
        let cached = manifest(serde_json::json!({ "path": dir }));
        assert_eq!(shared_cache_hint(&dir, &cached), None);
        let moved = manifest(serde_json::json!({
            "path": dir,
            "verified_against_runtime": { "checked": { "/": { "inode": 0, "mtime": 0 } } }
        }));
        assert_eq!(shared_cache_hint(&dir, &moved), Some(STALE_CACHE_HINT));

        fs::create_dir(dir.join(RESOURCES_DIR)).unwrap();
        for name in BUILDER_FILES {
            assert_eq!(shared_cache_hint(&dir, &none), Some(NO_CACHE_HINT));
            fs::write(dir.join(RESOURCES_DIR).join(name), "x").unwrap();
        }
        assert_eq!(shared_cache_hint(&dir, &none), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
