#![forbid(unsafe_code)]
//! Standalone iOS Simulator runtime staging, `.dmg` preflight checks, and removal helpers.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::RenameFlags;
use serde_json::Value;

use crate::{ContainerEngine, PreparedRuntimeManifest, dyld_cache, runtime_identifier_for_version};

const REQUIRED_LLVM_TOOLS: &[&str] = &["clang", "ld64.lld", "llvm-objdump"];
const RUNTIME_ROOT: &str = "RuntimeRoot";
const DEFAULT_DEV_FUSE_PATH: &str = "/dev/fuse";

/// Inputs for `simctl runtime add <path>`.
#[derive(Debug, Clone)]
pub struct RuntimeAddInput<'a> {
    pub path: &'a Path,
    pub coresim_root: Option<&'a Path>,
    pub catalog_dir: Option<&'a Path>,
    pub dyld_cache_dir: Option<&'a Path>,
    pub runtimes_dir: &'a Path,
    pub engine: ContainerEngine,
    pub pinned_image: &'a str,
    pub env_vars: &'a BTreeMap<String, String>,
}

/// Outcome returned by [`add_runtime`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeStageResult {
    pub runtime_identifier: String,
    pub version: String,
    pub build_version: String,
    pub dest_dir: PathBuf,
    pub already_present: bool,
}

/// Resolved host prerequisites for `.dmg` runtime preparation (`prepare_runtime.py`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmgPreflightPlan {
    pub source: RuntimeSource,
    /// Apple's own simulator parts from Xcode. Without them xsim uses its own.
    pub coresim_root: Option<PathBuf>,
    pub catalog_dir: Option<PathBuf>,
    pub dyld_cache_dir: Option<PathBuf>,
    /// Apple's shared cache builder, if an earlier preparation kept it.
    pub cache_builder: Option<PathBuf>,
    pub engine_bin: PathBuf,
    pub backend: Preparation,
}

/// Where the Apple runtime files of a preparation come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeSource {
    /// An iOS Simulator `.dmg` to unpack first.
    Dmg(PathBuf),
    /// The already unpacked files of an installed runtime.
    Unpacked(PathBuf),
}

impl RuntimeSource {
    fn path(&self) -> &Path {
        match self {
            Self::Dmg(path) | Self::Unpacked(path) => path,
        }
    }
}

/// New images carry the compiler and worker. Older digests use the host helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preparation {
    Image {
        image_id: String,
        power: PathBuf,
    },
    Host {
        script: PathBuf,
        python: PathBuf,
        llvm: Option<PathBuf>,
    },
}

pub(crate) struct StagingGuard(Option<PathBuf>);

impl StagingGuard {
    pub(crate) fn arm(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            drop(remove_tree_forced(&dir));
        }
    }
}

/// Add a prepared runtime directory or Apple iOS Simulator `.dmg` into `XSIM_RUNTIMES_DIR/ios/<version>`.
///
/// # Errors
/// Returns an actionable error string when inputs, preflight prerequisites, or staging fail.
pub fn add_runtime(
    input: &RuntimeAddInput<'_>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<RuntimeStageResult, String> {
    let meta = fs::symlink_metadata(input.path).map_err(|e| {
        format!(
            "runtime source `{}` not accessible: {e}",
            input.path.display()
        )
    })?;
    if meta.file_type().is_symlink() && !input.path.exists() {
        return Err(format!("broken symlink `{}`", input.path.display()));
    }
    if input.path.is_dir() {
        if !input.path.join("prepared-manifest.json").is_file() {
            return Err(format!(
                "directory `{}` does not contain `prepared-manifest.json`; pass a prepared runtime directory or an Apple iOS Simulator `.dmg` file",
                input.path.display()
            ));
        }
        return stage_prepared_dir(input, on_progress);
    }
    prepare_dmg_runtime(input, on_progress)
}

/// Validate `CoreSimulator` assets (`SimFramebuffer`, `Info.plist`, `SimulatorHID`, and device profile).
///
/// # Errors
/// Returns a descriptive error naming the missing file or directory.
pub fn validate_coresim_root(dir: &Path) -> Result<(), String> {
    let host_sfb = dir.join(
        "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Frameworks/SimFramebuffer.framework/Versions/A/SimFramebuffer",
    );
    let sim_sfb = dir.join(
        "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Platforms/iphoneos/Library/PrivateFrameworks/SimFramebuffer.framework/SimFramebuffer",
    );
    let sim_hid = dir.join(
        "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Platforms/iphoneos/Library/Frameworks/SimulatorHID.framework/SimulatorHID",
    );
    let info = dir.join(
        "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Info.plist",
    );
    for req in [host_sfb, sim_sfb, sim_hid, info] {
        if !req.is_file() {
            return Err(format!("missing CoreSimulator asset: {}", req.display()));
        }
    }
    let devicetypes = dir.join("Library/Developer/CoreSimulator/Profiles/DeviceTypes");
    if !has_device_profile(&devicetypes)? {
        return Err(format!(
            "no `*.simdevicetype/Contents/Resources/profile.plist` found under {}",
            devicetypes.display()
        ));
    }
    Ok(())
}

/// Validate a verified `XSIM_CATALOG_V2` directory (`server.v2.tsv` + `entitlements.bin`).
///
/// # Errors
/// Returns an error if either asset is missing, unreadable, or lacks the `XSIM_CATALOG_V2` header.
pub fn validate_catalog_dir(dir: &Path) -> Result<(), String> {
    let tsv = dir.join("server.v2.tsv");
    let ent = dir.join("entitlements.bin");
    if !tsv.is_file() {
        return Err(format!("missing `{}`", tsv.display()));
    }
    if !ent.is_file() {
        return Err(format!("missing `{}`", ent.display()));
    }
    let mut header = [0_u8; 32];
    let mut file = File::open(&tsv).map_err(|e| format!("open `{}` failed: {e}", tsv.display()))?;
    let n = file
        .read(&mut header)
        .map_err(|e| format!("read `{}` failed: {e}", tsv.display()))?;
    let head = header.get(..n).unwrap_or_default();
    if !head.starts_with(b"XSIM_CATALOG_V2\t") {
        return Err(format!(
            "`{}` does not start with valid `XSIM_CATALOG_V2\\t` header",
            tsv.display()
        ));
    }
    Ok(())
}

/// Perform upfront prerequisite checks before unpacking an iOS Simulator `.dmg`.
///
/// # Errors
/// Returns an actionable multi-line diagnostic when any prerequisite is missing, without mutating `runtimes_dir`.
pub fn preflight_dmg_add(input: &RuntimeAddInput<'_>) -> Result<DmgPreflightPlan, String> {
    if !input.path.is_file() {
        return Err(format!(
            "runtime `.dmg` not found or not a regular file: `{}`",
            input.path.display()
        ));
    }
    let mut issues = Vec::new();
    let coresim = resolve_coresim_preflight(input, &mut issues);
    let catalog = resolve_catalog_preflight(input, &mut issues);
    if input.env_vars.contains_key("XSIM_PREPARE_RUNTIME_PY")
        && input.catalog_dir.is_none()
        && non_empty_env(input.env_vars, "XSIM_CATALOG_DIR").is_none()
    {
        issues.push(NEED_CATALOG.to_owned());
    }
    let dyld_cache = resolve_dyld_cache_preflight(input.dyld_cache_dir, &mut issues);
    let engine_bin = resolve_exe_preflight(input.env_vars, input.engine.as_str(), &mut issues);
    check_dev_fuse_preflight(input.env_vars, &mut issues);
    if let Some(engine_bin) = engine_bin
        && issues.is_empty()
    {
        let backend = select_backend(input, &engine_bin, catalog.is_none(), coresim.is_none())?;
        return Ok(DmgPreflightPlan {
            source: RuntimeSource::Dmg(input.path.to_path_buf()),
            coresim_root: coresim,
            catalog_dir: catalog,
            dyld_cache_dir: dyld_cache,
            cache_builder: None,
            engine_bin,
            backend,
        });
    }
    Err(format_dmg_preflight_failure(&issues))
}

/// Remove a prepared runtime tree (handling read-only permissions safely) and prune an empty `<platform>` parent.
///
/// # Errors
/// Returns an error if `target_dir` equals `runtimes_root` or removal fails.
pub fn remove_prepared_runtime_tree(target_dir: &Path, runtimes_root: &Path) -> Result<(), String> {
    let canon_target = target_dir
        .canonicalize()
        .unwrap_or_else(|_| target_dir.to_path_buf());
    let canon_root = runtimes_root
        .canonicalize()
        .unwrap_or_else(|_| runtimes_root.to_path_buf());
    if canon_target == canon_root {
        return Err(format!(
            "refusing to delete XSIM_RUNTIMES_DIR root directly (`{}`)",
            target_dir.display()
        ));
    }
    remove_tree_forced(target_dir)?;
    if let Some(parent) = target_dir.parent()
        && let Ok(canon_parent) = parent.canonicalize()
        && canon_parent != canon_root
        && canon_parent.parent() == Some(canon_root.as_path())
    {
        drop(fs::remove_dir(&canon_parent));
    }
    Ok(())
}

// Exclude both staging and published runtimes from desktop indexing.
// Create exclusively so an existing marker (including a symlink) is never written.
fn exclude_from_indexing(root: &Path) -> Result<(), String> {
    let marker = root.join(".trackerignore");
    match File::create_new(&marker) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(format!("create `{}` failed: {err}", marker.display())),
    }
}

fn stage_prepared_dir(
    input: &RuntimeAddInput<'_>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<RuntimeStageResult, String> {
    let src_dir = input.path;
    on_progress(&format!(
        "[1/3] Validating prepared runtime manifest: {}",
        src_dir.display()
    ));
    let manifest_path = src_dir.join("prepared-manifest.json");
    let manifest = PreparedRuntimeManifest::from_file(&manifest_path)?;
    validate_safe_runtime_version(&manifest.runtime_version)?;
    if !manifest.runtime_root.is_dir() && !src_dir.join("RuntimeRoot").is_dir() {
        return Err(format!(
            "prepared runtime `{}` references missing runtime_root `{}`",
            src_dir.display(),
            manifest.runtime_root.display()
        ));
    }
    if let Some(cs) = input.coresim_root {
        validate_coresim_root(cs)?;
    }
    let platform_dir = input.runtimes_dir.join("ios");
    let dest_dir = platform_dir.join(&manifest.runtime_version);
    if is_same_canonical_dir(src_dir, &dest_dir) {
        let rt_id = runtime_identifier_for_version(&manifest.runtime_version);
        on_progress(&format!(
            "[2/3] Runtime iOS {} ({}) is already staged at {}.",
            manifest.runtime_version,
            manifest.runtime_build,
            dest_dir.display()
        ));
        on_progress(&format!("[3/3] Verified {rt_id}."));
        return Ok(RuntimeStageResult {
            runtime_identifier: rt_id,
            version: manifest.runtime_version,
            build_version: manifest.runtime_build,
            dest_dir,
            already_present: true,
        });
    }
    let flags = publication_flags(&dest_dir, &manifest.runtime_version)?;
    fs::create_dir_all(&platform_dir)
        .map_err(|e| format!("create `{}` failed: {e}", platform_dir.display()))?;
    exclude_from_indexing(input.runtimes_dir)?;
    on_progress(&format!(
        "[2/3] Staging runtime iOS {} ({}) into {}...",
        manifest.runtime_version,
        manifest.runtime_build,
        dest_dir.display()
    ));
    commit_staged_dir(
        src_dir,
        &dest_dir,
        &platform_dir,
        flags,
        &manifest,
        input.coresim_root,
        on_progress,
    )
}

fn commit_staged_dir(
    src_dir: &Path,
    dest_dir: &Path,
    staging_parent: &Path,
    flags: RenameFlags,
    manifest: &PreparedRuntimeManifest,
    coresim_override: Option<&Path>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<RuntimeStageResult, String> {
    remove_abandoned_staging(staging_parent, "runtime", on_progress);
    let staging = make_staging_dir(staging_parent, "runtime")?;
    let mut guard = StagingGuard::arm(staging.clone());
    copy_tree_preserving_symlinks(src_dir, &staging)?;
    let src_canon = src_dir
        .canonicalize()
        .unwrap_or_else(|_| src_dir.to_path_buf());
    let dest_abs = absolutize_against(dest_dir, staging_parent)?;
    rewrite_staged_metadata(
        &staging,
        &[src_dir, src_canon.as_path()],
        &dest_abs,
        coresim_override,
    )?;
    let verified = PreparedRuntimeManifest::from_file(&staging.join("prepared-manifest.json"))?;
    publish_runtime(&staging, dest_dir, flags)?;
    guard.disarm();
    let rt_id = runtime_identifier_for_version(&verified.runtime_version);
    on_progress(&format!(
        "[3/3] Registered {rt_id} (iOS {} - {}).",
        manifest.runtime_version, manifest.runtime_build
    ));
    Ok(RuntimeStageResult {
        runtime_identifier: rt_id,
        version: verified.runtime_version,
        build_version: verified.runtime_build,
        dest_dir: dest_dir.to_path_buf(),
        already_present: false,
    })
}

fn validate_extracted_coresim(
    plan: &DmgPreflightPlan,
    staging: &Path,
    manifest: &PreparedRuntimeManifest,
) -> Result<(), String> {
    if plan.coresim_root.as_ref().is_some_and(|p| p.is_file()) {
        let dir = staging.join("CoreSimulator");
        let expected = match plan.backend {
            Preparation::Image { .. } => PathBuf::from("/output/CoreSimulator"),
            Preparation::Host { .. } => dir.canonicalize().map_err(|e| e.to_string())?,
        };
        if manifest.coresim.coresim_root != expected {
            return Err("unexpected extracted CoreSimulator path".to_owned());
        }
        validate_coresim_root(&dir)?;
    }
    Ok(())
}

fn prepare_dmg_runtime(
    input: &RuntimeAddInput<'_>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<RuntimeStageResult, String> {
    let plan = preflight_dmg_add(input)?;
    on_progress(&format!(
        "[1/4] Preflight checks passed (engine={}, coresim={}, catalog={}).",
        plan.engine_bin.display(),
        plan.coresim_root
            .as_deref()
            .map_or_else(|| "own parts".to_owned(), |p| p.display().to_string()),
        plan.catalog_dir.as_deref().map_or_else(
            || "generate offline".to_owned(),
            |p| p.display().to_string()
        )
    ));
    fs::create_dir_all(input.runtimes_dir).map_err(|e| {
        format!(
            "create XSIM_RUNTIMES_DIR `{}` failed: {e}",
            input.runtimes_dir.display()
        )
    })?;
    exclude_from_indexing(input.runtimes_dir)?;
    remove_abandoned_staging(input.runtimes_dir, "dmg", on_progress);
    let staging = make_staging_dir(input.runtimes_dir, "dmg")?;
    let mut guard = StagingGuard::arm(staging.clone());
    on_progress(&format!(
        "[2/4] Preparing runtime from DMG via OCI `apfs-fuse` ({})...",
        plan.source.path().display()
    ));
    run_prepare_script(&plan, input, &staging, on_progress)?;
    let manifest = PreparedRuntimeManifest::from_file(&staging.join("prepared-manifest.json"))?;
    validate_safe_runtime_version(&manifest.runtime_version)?;
    validate_extracted_coresim(&plan, &staging, &manifest)?;
    let platform_dir = input.runtimes_dir.join("ios");
    let dest_dir = platform_dir.join(&manifest.runtime_version);
    let flags = publication_flags(&dest_dir, &manifest.runtime_version)?;
    fs::create_dir_all(&platform_dir)
        .map_err(|e| format!("create `{}` failed: {e}", platform_dir.display()))?;
    on_progress(&format!(
        "[3/4] Staging runtime iOS {} ({}) into {}...",
        manifest.runtime_version,
        manifest.runtime_build,
        dest_dir.display()
    ));
    let staging_canon = staging.canonicalize().unwrap_or_else(|_| staging.clone());
    let dest_abs = absolutize_against(&dest_dir, &platform_dir)?;
    rewrite_staged_metadata(
        &staging,
        &[
            staging.as_path(),
            staging_canon.as_path(),
            Path::new("/output"),
        ],
        &dest_abs,
        None,
    )?;
    let verified = PreparedRuntimeManifest::from_file(&staging.join("prepared-manifest.json"))?;
    publish_runtime(&staging, &dest_dir, flags)?;
    guard.disarm();
    let rt_id = runtime_identifier_for_version(&verified.runtime_version);
    on_progress(&format!(
        "[4/4] Runtime {rt_id} (iOS {} - {}) ready.",
        verified.runtime_version, verified.runtime_build
    ));
    Ok(RuntimeStageResult {
        runtime_identifier: rt_id,
        version: verified.runtime_version,
        build_version: verified.runtime_build,
        dest_dir,
        already_present: false,
    })
}

pub(crate) fn publish_runtime(
    staging: &Path,
    dest: &Path,
    flags: RenameFlags,
) -> Result<(), String> {
    use rustix::fs::{CWD, renameat_with};
    renameat_with(CWD, staging, CWD, dest, flags).map_err(|e| {
        format!(
            "move prepared runtime into `{}` failed: {e}",
            dest.display()
        )
    })
}

const NEED_XCODE: &str = "This runtime image still needs Apple's simulator parts from Xcode. Pass a universal Xcode XIP, Xcode.app, XcodeSystemResources.pkg or extracted tree via `--coresim-root` or `XSIM_CORESIM_ROOT`, or install a newer image.";
const NEED_CATALOG: &str = "This preparation backend cannot generate a signature catalog. Supply a verified matching pair via --catalog-dir or XSIM_CATALOG_DIR, or install a catalog-capable image.";

/// Refuse an image that cannot work without the inputs that are missing.
fn check_abilities(image: &Value, generate: bool, without_xcode: bool) -> Result<(), String> {
    let says = |label: &str, value: &str| {
        image
            .pointer(&format!("/Config/Labels/io.stackflip.xsim.{label}"))
            .and_then(Value::as_str)
            == Some(value)
    };
    if generate && !says("catalog", "2") {
        return Err(NEED_CATALOG.to_owned());
    }
    if without_xcode && !says("xcode", "optional") {
        return Err(NEED_XCODE.to_owned());
    }
    Ok(())
}

pub(crate) fn select_backend(
    input: &RuntimeAddInput<'_>,
    engine: &Path,
    generate: bool,
    without_xcode: bool,
) -> Result<Preparation, String> {
    let env = input.env_vars;
    if !env.contains_key("XSIM_PREPARE_RUNTIME_PY") {
        let mut cmd = Command::new(engine);
        apply_child_env(&mut cmd, env, None);
        let result = cmd
            .args(["image", "inspect", input.pinned_image])
            .output()
            .map_err(|e| format!("inspect runtime image: {e}"))?;
        if !result.status.success() {
            return Err(format!(
                "Cannot inspect pinned runtime image {}: {}",
                input.pinned_image,
                String::from_utf8_lossy(&result.stderr).trim()
            ));
        }
        let images: Vec<Value> = serde_json::from_slice(&result.stdout)
            .map_err(|e| format!("invalid image inspection: {e}"))?;
        let image = images.first().ok_or("missing image metadata")?;
        if image
            .pointer("/Config/Labels/io.stackflip.xsim.prepare")
            .and_then(Value::as_str)
            == Some("1")
        {
            check_abilities(image, generate, without_xcode)?;
            let id = image
                .get("Id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("missing runtime image ID")?;
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let power = exe
                .parent()
                .ok_or("missing binary directory")?
                .join("../share/xsim/iokit-power-bridge");
            if !is_executable(&power) {
                return Err(format!(
                    "Missing packaged host power bridge: {}",
                    power.display()
                ));
            }
            return Ok(Preparation::Image {
                image_id: id.to_owned(),
                power,
            });
        }
    }
    if generate {
        return Err(NEED_CATALOG.to_owned());
    }
    let mut issues = Vec::new();
    let script = resolve_prepare_script_preflight(env, &mut issues);
    let python = resolve_exe_preflight(env, "python3", &mut issues);
    let llvm = resolve_llvm_preflight(env, &mut issues);
    if let (Some(script), Some(python)) = (script, python)
        && issues.is_empty()
    {
        return Ok(Preparation::Host {
            script,
            python,
            llvm,
        });
    }
    Err(format_dmg_preflight_failure(&issues))
}

pub(crate) fn bind(cmd: &mut Command, path: &Path, target: &str, mode: &str) -> Result<(), String> {
    let path = path
        .canonicalize()
        .map_err(|e| format!("resolve {}: {e}", path.display()))?;
    let source = path
        .to_str()
        .filter(|s| !s.contains(':'))
        .ok_or("invalid bind source path")?;
    cmd.arg("-v").arg(format!("{source}:{target}:{mode}"));
    Ok(())
}

fn bind_preparation_inputs(
    cmd: &mut Command,
    plan: &DmgPreflightPlan,
    output: &Path,
    power: &Path,
    env: &BTreeMap<String, String>,
    previous: Option<&Path>,
) -> Result<(), String> {
    // Preparation and later device containers have distinct SELinux categories.
    // Only the private staging tree is shared. Boot mounts the result read-only.
    bind(cmd, output, "/output", "rw,z")?;
    if let Some(coresim) = &plan.coresim_root {
        bind(cmd, coresim, "/input/coresim", "ro")?;
    }
    let unpacked = output.join("RuntimeRoot");
    let root = match &plan.source {
        RuntimeSource::Dmg(_) => &unpacked,
        RuntimeSource::Unpacked(root) => root,
    };
    if let Some(catalog) = &plan.catalog_dir {
        bind(cmd, catalog, "/input/catalog", "ro")?;
    }
    if plan.catalog_dir.is_none() || root != &unpacked {
        // chmod is insufficient. The validator requires an actual read-only mount.
        bind(cmd, root, "/output/RuntimeRoot", "ro")?;
    }
    if let Some(installed) = previous {
        bind(cmd, installed, "/input/previous", "ro")?;
        cmd.args(["--env", "XSIM_REFRESH=1"]);
    }
    bind(cmd, power, "/input/iokit-power-bridge", "ro")?;
    if let Some(cache) = &plan.dyld_cache_dir {
        bind(cmd, cache, "/input/dyld", "ro")?;
    }
    if let Some(sdk) = non_empty_env(env, "XSIM_IOS_SDK") {
        if !Path::new(sdk).join("SDKSettings.plist").is_file() {
            return Err("XSIM_IOS_SDK lacks SDKSettings.plist".into());
        }
        bind(cmd, Path::new(sdk), "/input/sdk", "ro")?;
        cmd.args(["-e", "XSIM_IOS_SDK=/input/sdk"]);
    }
    Ok(())
}

fn image_command(
    plan: &DmgPreflightPlan,
    engine: ContainerEngine,
    image: &str,
    output: &Path,
    env: &BTreeMap<String, String>,
    unpack: bool,
    previous: Option<&Path>,
) -> Result<Command, String> {
    let Preparation::Image { image_id, power } = &plan.backend else {
        return Err("missing image worker".into());
    };
    let mut cmd = Command::new(&plan.engine_bin);
    apply_child_env(&mut cmd, env, None);
    let (uid, gid) = match engine {
        ContainerEngine::Podman => (0, 0),
        ContainerEngine::Docker => (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        ),
    };
    cmd.args([
        "run",
        "--rm",
        "--pull=never",
        "--network=none",
        "--read-only",
        "--cap-drop=ALL",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev",
        "--user",
        &format!("{uid}:{gid}"),
    ]);
    // Docker gives the invoking user no capabilities, so the DMG can be mounted only by the
    // setuid fusermount3, which no-new-privileges would disable. Podman's root mounts directly.
    if !(unpack && engine == ContainerEngine::Docker) {
        cmd.arg("--security-opt=no-new-privileges");
    }
    if unpack {
        cmd.args([
            // Docker's default AppArmor profile denies mounting.
            "--security-opt",
            "apparmor=unconfined",
            "--device",
            "/dev/fuse",
            "--cap-add",
            "SYS_ADMIN",
        ]);
        bind(&mut cmd, plan.source.path(), "/ios.dmg", "ro")?;
        // The private staging directories are the only binds we may relabel.
        bind(
            &mut cmd,
            &output.join(RUNTIME_ROOT),
            "/var/lib/xsim/unpack",
            "rw,z",
        )?;
        if plan.dyld_cache_dir.is_none() {
            let resources = output.join(dyld_cache::RESOURCES_DIR);
            bind(&mut cmd, &resources, dyld_cache::RESOURCES_MOUNT, "rw,z")?;
        }
    } else {
        bind_preparation_inputs(&mut cmd, plan, output, power, env, previous)?;
    }
    cmd.args([
        image,
        "python3",
        "-I",
        "-B",
        "/opt/xsim/runtime/prepare_worker.py",
        if unpack { "unpack" } else { "prepare" },
        engine.as_str(),
        image,
        image_id,
    ]);
    if !unpack && plan.catalog_dir.is_none() {
        cmd.arg("--generate-catalog");
    }
    Ok(cmd)
}

pub(crate) fn run_image_worker(
    plan: &DmgPreflightPlan,
    input: &RuntimeAddInput<'_>,
    staging: &Path,
    previous: Option<&Path>,
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let root = staging.join(RUNTIME_ROOT);
    fs::create_dir(&root).map_err(|e| e.to_string())?;
    let command = |plan: &DmgPreflightPlan, unpack| {
        image_command(
            plan,
            input.engine,
            input.pinned_image,
            staging,
            input.env_vars,
            unpack,
            previous,
        )
    };
    // Refuse unusable inputs before the long extraction.
    command(plan, false)?;
    let files = match &plan.source {
        RuntimeSource::Dmg(_) => {
            if plan.dyld_cache_dir.is_none() {
                fs::create_dir(staging.join(dyld_cache::RESOURCES_DIR))
                    .map_err(|e| e.to_string())?;
            }
            run_worker(command(plan, true)?, progress)
                .map_err(|e| format!("DMG extraction: {e}"))?;
            root
        }
        RuntimeSource::Unpacked(files) => files.clone(),
    };
    let plan = &with_shared_cache(plan, input, staging, &files, progress);
    run_worker(command(plan, false)?, progress).map_err(|e| format!("Runtime preparation: {e}"))?;
    check_worker_output(input, staging, &files)?;
    let receipt = staging.join("prepared-manifest.json");
    if let Some(coresim) = plan.coresim_root.as_ref().filter(|p| p.is_dir()) {
        let cs = coresim.canonicalize().map_err(|e| e.to_string())?;
        rewrite_json_path_prefixes(&receipt, &[Path::new("/input/coresim")], &cs, Some(&cs))?;
    }
    if let Some(cache) = &plan.dyld_cache_dir {
        let cache = cache.canonicalize().map_err(|e| e.to_string())?;
        rewrite_json_path_prefixes(&receipt, &[Path::new("/input/dyld")], &cache, None)?;
    }
    Ok(())
}

/// Build the shared library cache unless the plan names one or its builder is not available.
fn with_shared_cache(
    plan: &DmgPreflightPlan,
    input: &RuntimeAddInput<'_>,
    staging: &Path,
    runtime_files: &Path,
    progress: &mut dyn FnMut(&str),
) -> DmgPreflightPlan {
    let mut plan = plan.clone();
    if plan.dyld_cache_dir.is_some() {
        return plan;
    }
    let kept = staging.join(dyld_cache::RESOURCES_DIR);
    let builder = plan.cache_builder.as_deref().unwrap_or(&kept);
    if let Some(builder) = dyld_cache::complete_resources(builder) {
        let built = dyld_cache::build_shared_cache(
            &plan,
            input,
            runtime_files,
            &builder,
            staging,
            progress,
        );
        match built {
            Ok(cache) => plan.dyld_cache_dir = Some(cache),
            Err(error) => progress(&format!(
                "Continuing without a shared library cache, so starting simulators and apps takes longer: {error}"
            )),
        }
    } else {
        progress(dyld_cache::NO_CACHE_HINT);
    }
    plan
}

fn check_worker_output(
    input: &RuntimeAddInput<'_>,
    staging: &Path,
    runtime_files: &Path,
) -> Result<(), String> {
    let manifest = PreparedRuntimeManifest::from_file(&staging.join("prepared-manifest.json"))?;
    if manifest.schema != "xsim-prepared-runtime-v1"
        || manifest.runtime_version != "26.5"
        || manifest.runtime_root != Path::new("/output/RuntimeRoot")
        || manifest.overlay.overlay_dir != Path::new("/output/overlay")
        || manifest.engine != input.engine.as_str()
        || manifest.image != input.pinned_image
    {
        return Err("unexpected runtime image worker manifest".into());
    }
    for name in [
        "prepared-manifest.json",
        "RuntimeRoot/sbin/launchd_sim",
        "RuntimeRoot/System/Library/CoreServices/SystemVersion.plist",
        "overlay/usr/lib/system/libsystem_sim_kernel.dylib",
        "bridges/iokit-power-bridge",
        "bridges/XsimBootstrapSpawn.dylib",
        "catalog/server.v2.tsv",
        "catalog/entitlements.bin",
        "catalog/ro-hash-index.bin",
        "ino-index.bin",
    ] {
        let path = match name.strip_prefix("RuntimeRoot/") {
            Some(rel) => runtime_files.join(rel),
            None => staging.join(name),
        };
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            return Err(format!("missing or invalid worker output: {name}"));
        }
    }
    Ok(())
}

fn run_prepare_script(
    plan: &DmgPreflightPlan,
    input: &RuntimeAddInput<'_>,
    staging: &Path,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let Preparation::Host {
        script,
        python,
        llvm,
    } = &plan.backend
    else {
        return run_image_worker(plan, input, staging, None, on_progress);
    };
    let mut cmd = Command::new(python);
    cmd.args(["-I", "-B"])
        .arg(script)
        .arg("--dmg")
        .arg(plan.source.path())
        .arg("--unpack-runtime-root")
        .arg("--catalog-dir")
        .arg(plan.catalog_dir.as_deref().ok_or(NEED_CATALOG)?)
        .arg("--out-dir")
        .arg(staging)
        .arg("--image")
        .arg(input.pinned_image)
        .arg("--engine")
        .arg(input.engine.as_str());
    if let Some(coresim) = &plan.coresim_root {
        cmd.arg("--coresim-root").arg(coresim);
    }
    if let Some(dyld) = &plan.dyld_cache_dir {
        cmd.arg("--dyld-cache-dir").arg(dyld);
    }
    apply_child_env(&mut cmd, input.env_vars, llvm.as_deref());
    run_worker(cmd, on_progress)
}

pub(crate) fn run_worker(
    mut cmd: Command,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn runtime preparation: {e}"))?;
    let mut stderr_tail = Vec::new();
    if let Some(err_pipe) = child.stderr.take() {
        for line_res in BufReader::new(err_pipe).lines() {
            let Ok(line) = line_res else {
                continue;
            };
            on_progress(&line);
            if stderr_tail.len() >= 20 {
                stderr_tail.remove(0);
            }
            stderr_tail.push(line);
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("wait for `prepare_runtime.py` failed: {e}"))?;
    if status.success() {
        return Ok(());
    }
    let summary = if stderr_tail.is_empty() {
        String::from("no stderr output")
    } else {
        stderr_tail.join(" | ")
    };
    Err(format!(
        "`prepare_runtime.py` exited with status {:?}: {summary}",
        status.code()
    ))
}

pub(crate) fn apply_child_env(
    cmd: &mut Command,
    env_vars: &BTreeMap<String, String>,
    llvm_dir: Option<&Path>,
) {
    cmd.env_clear();
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    if let Some(llvm) = llvm_dir {
        let cur = env_vars.get("PATH").map_or("", String::as_str);
        let merged = if cur.is_empty() {
            llvm.display().to_string()
        } else {
            format!("{}:{cur}", llvm.display())
        };
        cmd.env("PATH", merged);
    }
}

// A directory used for boot must already contain the assets. Only DMG preparation
// can materialize an archive in the private runtime staging directory.
fn resolve_coresim_source(source: &Path) -> Result<PathBuf, String> {
    let package = source.join("Contents/Resources/Packages/XcodeSystemResources.pkg");
    let archive = if source.is_file() {
        source
    } else if package.is_file() {
        &package
    } else {
        validate_coresim_root(source)?;
        return Ok(source.to_path_buf());
    };
    let mut magic = [0; 4];
    File::open(archive)
        .and_then(|mut f| f.read_exact(&mut magic))
        .map_err(|e| format!("read Xcode archive header: {e}"))?;
    if &magic != b"xar!" {
        return Err("expected a universal Xcode XIP or XcodeSystemResources.pkg".to_owned());
    }
    Ok(archive.to_path_buf())
}

fn resolve_coresim_preflight(
    input: &RuntimeAddInput<'_>,
    issues: &mut Vec<String>,
) -> Option<PathBuf> {
    if let Some(explicit) = input.coresim_root {
        return match resolve_coresim_source(explicit) {
            Ok(path) => Some(path),
            Err(err) => {
                issues.push(format!(
                    "invalid `--coresim-root` ({}): {err}",
                    explicit.display()
                ));
                None
            }
        };
    }
    if let Some(env_val) = non_empty_env(input.env_vars, "XSIM_CORESIM_ROOT") {
        let cand = PathBuf::from(env_val);
        return match resolve_coresim_source(&cand) {
            Ok(path) => Some(path),
            Err(err) => {
                issues.push(format!(
                    "invalid `XSIM_CORESIM_ROOT` ({}): {err}",
                    cand.display()
                ));
                None
            }
        };
    }
    None
}

fn resolve_catalog_preflight(
    input: &RuntimeAddInput<'_>,
    issues: &mut Vec<String>,
) -> Option<PathBuf> {
    let (label, cand) = if let Some(explicit) = input.catalog_dir {
        ("`--catalog-dir`", explicit.to_path_buf())
    } else {
        let env_val = non_empty_env(input.env_vars, "XSIM_CATALOG_DIR")?;
        ("`XSIM_CATALOG_DIR`", PathBuf::from(env_val))
    };
    match validate_catalog_dir(&cand) {
        Ok(()) => Some(cand),
        Err(err) => {
            issues.push(format!("invalid {label} ({}): {err}", cand.display()));
            None
        }
    }
}

/// Main file of a simulator dyld shared cache, per simulator architecture.
const SIM_CACHE_FILES: [&str; 2] = [
    "dyld_sim_shared_cache_x86_64",
    "dyld_sim_shared_cache_arm64",
];

fn resolve_dyld_cache_preflight(
    dyld_cache_dir: Option<&Path>,
    issues: &mut Vec<String>,
) -> Option<PathBuf> {
    let dir = dyld_cache_dir?;
    // The preparation tool, which knows the image, refuses a cache of the other architecture.
    if !SIM_CACHE_FILES.iter().any(|name| dir.join(name).is_file()) {
        issues.push(format!(
            "invalid `--dyld-cache-dir` ({}): missing `{}`",
            dir.display(),
            SIM_CACHE_FILES.join("` or `")
        ));
        return None;
    }
    Some(dir.to_path_buf())
}

fn resolve_prepare_script_preflight(
    env_vars: &BTreeMap<String, String>,
    issues: &mut Vec<String>,
) -> Option<PathBuf> {
    if let Some(raw) = env_vars.get("XSIM_PREPARE_RUNTIME_PY") {
        let p = PathBuf::from(raw.trim());
        if p.is_file() {
            return Some(p);
        }
        issues.push(format!(
            "`XSIM_PREPARE_RUNTIME_PY` points to missing file `{}`",
            p.display()
        ));
        return None;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for rel in [
            "../share/xsim/runtime/prepare_runtime.py",
            "../../runtime/prepare_runtime.py",
            "../../../runtime/prepare_runtime.py",
        ] {
            let cand = dir.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let cwd_rel = Path::new("runtime/prepare_runtime.py");
    if cwd_rel.is_file() {
        return Some(cwd_rel.to_path_buf());
    }
    issues.push(
        "missing `runtime/prepare_runtime.py` helper (set `XSIM_PREPARE_RUNTIME_PY` or run from an `xsim` checkout)".to_owned(),
    );
    None
}

fn resolve_llvm_preflight(
    env_vars: &BTreeMap<String, String>,
    issues: &mut Vec<String>,
) -> Option<PathBuf> {
    if let Some(explicit) = env_vars.get("XSIM_LLVM_BIN_DIR") {
        let trimmed = explicit.trim();
        let dir = Path::new(trimmed);
        let missing: Vec<&str> = REQUIRED_LLVM_TOOLS
            .iter()
            .copied()
            .filter(|tool| {
                trimmed.is_empty()
                    || !(is_executable(&dir.join(format!("{tool}-21")))
                        || is_executable(&dir.join(tool)))
            })
            .collect();
        if missing.is_empty() {
            return Some(dir.to_path_buf());
        }
        issues.push(format!(
            "missing LLVM bridge tools ({}) in `XSIM_LLVM_BIN_DIR` (`{trimmed}`)",
            missing.join(", ")
        ));
        return None;
    }
    let mut missing = Vec::new();
    let mut found_dir = None;
    for tool in REQUIRED_LLVM_TOOLS {
        if find_on_path(env_vars, &format!("{tool}-21")).is_some()
            || (*tool == "ld64.lld" && find_on_path(env_vars, tool).is_some())
        {
            continue;
        }
        let sys_cand = Path::new("/usr/lib/llvm-21/bin").join(tool);
        if is_executable(&sys_cand) {
            found_dir.get_or_insert_with(|| PathBuf::from("/usr/lib/llvm-21/bin"));
        } else {
            missing.push(*tool);
        }
    }
    if !missing.is_empty() {
        issues.push(format!(
            "missing LLVM 21 bridge toolchain binaries on PATH or `/usr/lib/llvm-21/bin`: {}",
            missing.join(", ")
        ));
        return None;
    }
    found_dir
}

pub(crate) fn resolve_exe_preflight(
    env_vars: &BTreeMap<String, String>,
    name: &str,
    issues: &mut Vec<String>,
) -> Option<PathBuf> {
    if let Some(found) = find_on_path(env_vars, name) {
        return Some(found);
    }
    issues.push(format!("missing required executable `{name}` on PATH"));
    None
}

fn check_dev_fuse_preflight(env_vars: &BTreeMap<String, String>, issues: &mut Vec<String>) {
    if env_vars.get("XSIM_SKIP_DEV_FUSE_CHECK").map(String::as_str) == Some("1") {
        return;
    }
    let fuse_path = env_vars
        .get("XSIM_DEV_FUSE_PATH")
        .map_or(DEFAULT_DEV_FUSE_PATH, String::as_str);
    if !Path::new(fuse_path).exists() {
        issues.push(format!(
            "missing `{fuse_path}` (required by OCI `apfs-fuse` DMG mount)"
        ));
    }
}

pub(crate) fn format_dmg_preflight_failure(issues: &[String]) -> String {
    let mut msg = String::from("cannot prepare raw iOS Simulator `.dmg` runtime cleanly:\n");
    for item in issues {
        msg.push_str("  - ");
        msg.push_str(item);
        msg.push('\n');
    }
    msg.push_str(
        "Images without catalog generation require --catalog-dir. Legacy host preparation needs Python 3 and LLVM 21.",
    );
    msg
}

fn has_device_profile(devicetypes_dir: &Path) -> Result<bool, String> {
    let entries = match fs::read_dir(devicetypes_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "read `{}` failed: {err}",
                devicetypes_dir.display()
            ));
        }
    };
    for entry_res in entries {
        let entry = entry_res
            .map_err(|e| format!("read `{}` entry failed: {e}", devicetypes_dir.display()))?;
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(".simdevicetype")
            && entry
                .path()
                .join("Contents/Resources/profile.plist")
                .is_file()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn find_on_path(env_vars: &BTreeMap<String, String>, binary: &str) -> Option<PathBuf> {
    let path_str = env_vars.get("PATH")?;
    for dir in path_str.split(':').filter(|s| !s.is_empty()) {
        let cand = Path::new(dir).join(binary);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn non_empty_env<'a>(env_vars: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env_vars
        .get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn validate_safe_runtime_version(version: &str) -> Result<(), String> {
    let valid = !version.is_empty()
        && version != "."
        && version != ".."
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if !valid {
        return Err(format!("unsafe runtime_version `{version}` in manifest"));
    }
    Ok(())
}

fn is_same_canonical_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// xtoolbox reserves an empty directory for its DMG reference. A directory rename
/// can replace that placeholder atomically and refuses a populated destination.
fn publication_flags(dest: &Path, version: &str) -> Result<RenameFlags, String> {
    match dest.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RenameFlags::NOREPLACE),
        Err(e) => Err(format!("inspect {}: {e}", dest.display())),
        Ok(meta)
            if meta.is_dir()
                && fs::read_dir(dest).is_ok_and(|mut entries| entries.next().is_none()) =>
        {
            Ok(RenameFlags::empty())
        }
        Ok(_) => Err(format!(
            "runtime iOS {version} is already installed at `{}` (run `simctl runtime delete {version}` first)",
            dest.display()
        )),
    }
}

pub(crate) fn make_staging_dir(parent: &Path, label: &str) -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let staging = parent.join(format!(".staging-{label}-{}-{nanos}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .map_err(|e| format!("create staging dir `{}` failed: {e}", staging.display()))?;
    Ok(staging)
}

/// Remove the staging directories of killed processes, which can hold more than 25 GB each.
/// Never use this for a refresh, whose staging directory can hold the only copy of the files.
fn remove_abandoned_staging(parent: &Path, label: &str, progress: &mut dyn FnMut(&str)) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let prefix = format!(".staging-{label}-");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix)?.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok());
        // An inaccessible process is not evidence of a dead one.
        if !Path::new("/proc/self").is_dir()
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !pid.is_some_and(|pid| {
                matches!(
                    Path::new("/proc").join(pid.to_string()).try_exists(),
                    Ok(false)
                )
            })
        {
            continue;
        }
        progress("Removing the files of an interrupted preparation...");
        if let Err(error) = remove_tree_forced(&entry.path()) {
            progress(&error);
        }
    }
}

fn absolutize_against(path: &Path, parent_existing: &Path) -> Result<PathBuf, String> {
    let Some(name) = path.file_name() else {
        return Ok(path.to_path_buf());
    };
    let parent_canon = parent_existing
        .canonicalize()
        .map_err(|e| format!("canonicalize `{}` failed: {e}", parent_existing.display()))?;
    Ok(parent_canon.join(name))
}

fn copy_tree_preserving_symlinks(src: &Path, dst: &Path) -> Result<(), String> {
    let src_meta =
        fs::symlink_metadata(src).map_err(|e| format!("stat `{}` failed: {e}", src.display()))?;
    if src_meta.is_dir() && crate::supervisor::try_copy_dir_reflink(src, dst) {
        return Ok(());
    }
    fs::create_dir_all(dst).map_err(|e| format!("mkdir `{}` failed: {e}", dst.display()))?;
    let mut stack = vec![(
        src.to_path_buf(),
        dst.to_path_buf(),
        src_meta.permissions().mode(),
    )];
    let mut restore_dirs = Vec::new();
    while let Some((cur_src, cur_dst, orig_mode)) = stack.pop() {
        let entries = fs::read_dir(&cur_src)
            .map_err(|e| format!("read_dir `{}` failed: {e}", cur_src.display()))?;
        for entry_res in entries {
            let entry = entry_res
                .map_err(|e| format!("read_dir `{}` entry failed: {e}", cur_src.display()))?;
            let child_src = entry.path();
            let child_dst = cur_dst.join(entry.file_name());
            copy_one_entry(&child_src, &child_dst, &mut stack)?;
        }
        restore_dirs.push((cur_dst, orig_mode));
    }
    for (dir_path, mode) in restore_dirs.into_iter().rev() {
        fs::set_permissions(&dir_path, fs::Permissions::from_mode(mode & 0o7777))
            .map_err(|e| format!("chmod `{}` failed: {e}", dir_path.display()))?;
    }
    Ok(())
}

fn copy_one_entry(
    child_src: &Path,
    child_dst: &Path,
    stack: &mut Vec<(PathBuf, PathBuf, u32)>,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(child_src)
        .map_err(|e| format!("stat `{}` failed: {e}", child_src.display()))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(child_src)
            .map_err(|e| format!("read_link `{}` failed: {e}", child_src.display()))?;
        return symlink(&target, child_dst)
            .map_err(|e| format!("symlink `{}` failed: {e}", child_dst.display()));
    }
    if meta.is_dir() {
        fs::create_dir_all(child_dst)
            .map_err(|e| format!("mkdir `{}` failed: {e}", child_dst.display()))?;
        stack.push((
            child_src.to_path_buf(),
            child_dst.to_path_buf(),
            meta.permissions().mode(),
        ));
        return Ok(());
    }
    fs::copy(child_src, child_dst).map_err(|e| {
        format!(
            "copy `{}` to `{}` failed: {e}",
            child_src.display(),
            child_dst.display()
        )
    })?;
    fs::set_permissions(
        child_dst,
        fs::Permissions::from_mode(meta.permissions().mode() & 0o7777),
    )
    .map_err(|e| format!("chmod `{}` failed: {e}", child_dst.display()))?;
    Ok(())
}

pub(crate) fn rewrite_staged_metadata(
    staging: &Path,
    old_prefixes: &[&Path],
    new_prefix: &Path,
    coresim_override: Option<&Path>,
) -> Result<(), String> {
    rewrite_json_path_prefixes(
        &staging.join("prepared-manifest.json"),
        old_prefixes,
        new_prefix,
        coresim_override,
    )?;
    let receipt = staging.join("toolchain-cache/toolchain-receipt.json");
    if receipt.is_file() {
        rewrite_json_path_prefixes(&receipt, old_prefixes, new_prefix, None)?;
    }
    Ok(())
}

pub(crate) fn rewrite_json_path_prefixes(
    json_path: &Path,
    old_prefixes: &[&Path],
    new_prefix: &Path,
    coresim_override: Option<&Path>,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(json_path)
        .map_err(|e| format!("stat `{}` failed: {e}", json_path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "expected regular metadata file: {}",
            json_path.display()
        ));
    }
    let orig_mode = meta.permissions().mode() & 0o7777;
    if (orig_mode & 0o200) == 0 {
        fs::set_permissions(json_path, fs::Permissions::from_mode(orig_mode | 0o600))
            .map_err(|e| format!("chmod `{}` failed: {e}", json_path.display()))?;
    }
    let raw = fs::read_to_string(json_path)
        .map_err(|e| format!("read `{}` failed: {e}", json_path.display()))?;
    let mut val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse `{}` failed: {e}", json_path.display()))?;
    rewrite_value_paths(&mut val, old_prefixes, new_prefix);
    if let Some(cs) = coresim_override
        && let Some(obj) = val.as_object_mut()
        && let Some(cs_obj) = obj.get_mut("coresim").and_then(Value::as_object_mut)
    {
        cs_obj.insert(
            "coresim_root".to_owned(),
            Value::String(cs.display().to_string()),
        );
    }
    let mut rendered = serde_json::to_string_pretty(&val)
        .map_err(|e| format!("serialize `{}` failed: {e}", json_path.display()))?;
    rendered.push('\n');
    fs::write(json_path, rendered)
        .map_err(|e| format!("write `{}` failed: {e}", json_path.display()))?;
    if orig_mode != (orig_mode | 0o600) {
        fs::set_permissions(json_path, fs::Permissions::from_mode(orig_mode))
            .map_err(|e| format!("restore `{}` failed: {e}", json_path.display()))?;
    }
    Ok(())
}

fn rewrite_value_paths(val: &mut Value, old_prefixes: &[&Path], new_prefix: &Path) {
    match val {
        Value::String(s) => {
            let cur = Path::new(s.as_str());
            for base in old_prefixes {
                if let Ok(rel) = cur.relative_to_or_strip(base) {
                    let updated = if rel.as_os_str().is_empty() {
                        new_prefix.to_path_buf()
                    } else {
                        new_prefix.join(rel)
                    };
                    *s = updated.display().to_string();
                    break;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_value_paths(item, old_prefixes, new_prefix);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                rewrite_value_paths(v, old_prefixes, new_prefix);
            }
        }
        _ => {}
    }
}

trait StripPathCompat {
    fn relative_to_or_strip(&self, base: &Path) -> Result<PathBuf, ()>;
}

impl StripPathCompat for Path {
    fn relative_to_or_strip(&self, base: &Path) -> Result<PathBuf, ()> {
        self.strip_prefix(base)
            .map(Path::to_path_buf)
            .map_err(|_| ())
    }
}

pub(crate) fn remove_tree_forced(root: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("inspect `{}` failed: {err}", root.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return fs::remove_file(root)
            .map_err(|e| format!("remove `{}` failed: {e}", root.display()));
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let dir_meta = fs::symlink_metadata(&dir)
            .map_err(|e| format!("stat `{}` failed: {e}", dir.display()))?;
        let mode = dir_meta.permissions().mode() & 0o7777;
        if (mode & 0o700) != 0o700 {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode | 0o700))
                .map_err(|e| format!("chmod `{}` failed: {e}", dir.display()))?;
        }
        let entries =
            fs::read_dir(&dir).map_err(|e| format!("read_dir `{}` failed: {e}", dir.display()))?;
        for entry_res in entries {
            let entry =
                entry_res.map_err(|e| format!("read_dir `{}` entry failed: {e}", dir.display()))?;
            let path = entry.path();
            let cmeta = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat `{}` failed: {e}", path.display()))?;
            if cmeta.file_type().is_symlink() {
                continue;
            }
            if cmeta.is_dir() {
                stack.push(path);
            } else {
                let fmode = cmeta.permissions().mode() & 0o7777;
                if (fmode & 0o200) == 0 {
                    fs::set_permissions(&path, fs::Permissions::from_mode(fmode | 0o600))
                        .map_err(|e| format!("chmod `{}` failed: {e}", path.display()))?;
                }
            }
        }
    }
    fs::remove_dir_all(root).map_err(|e| format!("remove `{}` failed: {e}", root.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::discover_prepared_runtimes;

    pub(crate) fn fresh_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = PathBuf::from(format!(
            "/tmp/xrt-prep-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dyld_cache_preflight_accepts_each_simulator_architecture() {
        let dir = fresh_dir("dyld");
        for name in [
            "dyld_sim_shared_cache_x86_64",
            "dyld_sim_shared_cache_arm64",
        ] {
            let mut issues = Vec::new();
            assert_eq!(resolve_dyld_cache_preflight(Some(&dir), &mut issues), None);
            assert_eq!(issues.len(), 1);
            assert!(issues[0].contains("dyld_sim_shared_cache_x86_64"));
            assert!(issues[0].contains("dyld_sim_shared_cache_arm64"));
            fs::write(dir.join(name), b"cache").unwrap();
            issues.clear();
            let found = resolve_dyld_cache_preflight(Some(&dir), &mut issues);
            assert_eq!(found.as_deref(), Some(dir.as_path()), "{name}");
            assert_eq!(issues, Vec::<String>::new());
            fs::remove_file(dir.join(name)).unwrap();
        }
        let mut issues = Vec::new();
        assert_eq!(resolve_dyld_cache_preflight(None, &mut issues), None);
        assert_eq!(issues, Vec::<String>::new());
        fs::remove_dir_all(&dir).unwrap();
    }

    pub(crate) fn seed_coresim(dir: &Path) {
        for rel in [
            "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Frameworks/SimFramebuffer.framework/Versions/A/SimFramebuffer",
            "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Platforms/iphoneos/Library/PrivateFrameworks/SimFramebuffer.framework/SimFramebuffer",
            "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Platforms/iphoneos/Library/Frameworks/SimulatorHID.framework/SimulatorHID",
            "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Info.plist",
            "Library/Developer/CoreSimulator/Profiles/DeviceTypes/iPhone 17e.simdevicetype/Contents/Resources/profile.plist",
        ] {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"stub").unwrap();
        }
    }

    fn seed_catalog(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let sha = "a".repeat(64);
        fs::write(
            dir.join("server.v2.tsv"),
            format!("XSIM_CATALOG_V2\t{sha}\t{sha}\n"),
        )
        .unwrap();
        fs::write(dir.join("entitlements.bin"), b"XSIM_ENTITLEMENTS_V1\n").unwrap();
    }

    pub(crate) fn seed_exec(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, body).unwrap();
        crate::test_support::make_executable(&p).unwrap();
    }

    #[test]
    fn worker_paths_are_relocated_without_rewriting_similar_prefixes() {
        let root = fresh_dir("worker-paths");
        let receipt = root.join("prepared-manifest.json");
        let paths = serde_json::json!({
            "runtime_root":"/output/RuntimeRoot",
            "coresim":{"coresim_root":"/input/coresim"},
            "dyld_cache":{"path":"/input/dyld"},
            "bridges":{"power":{"path":"/output/bridges/iokit-power-bridge"}},
            "unchanged":"/output-old/RuntimeRoot"
        });
        fs::write(&receipt, paths.to_string()).unwrap();
        let cs = root.join("coresim");
        let cache = root.join("cache");
        let dest = root.join("ios/26.5");
        rewrite_json_path_prefixes(&receipt, &[Path::new("/input/coresim")], &cs, Some(&cs))
            .unwrap();
        rewrite_json_path_prefixes(&receipt, &[Path::new("/input/dyld")], &cache, None).unwrap();
        rewrite_staged_metadata(&root, &[Path::new("/output")], &dest, None).unwrap();
        let result: Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(
            result["runtime_root"],
            serde_json::json!(dest.join("RuntimeRoot"))
        );
        assert_eq!(result["coresim"]["coresim_root"], serde_json::json!(cs));
        assert_eq!(result["dyld_cache"]["path"], serde_json::json!(cache));
        assert_eq!(
            result["bridges"]["power"]["path"],
            serde_json::json!(dest.join("bridges/iokit-power-bridge"))
        );
        assert_eq!(result["unchanged"], "/output-old/RuntimeRoot");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_preparation_is_never_discovered() {
        let root = fresh_dir("interrupted");
        let staging = make_staging_dir(&root, "dmg").unwrap();
        fs::write(staging.join("prepared-manifest.json"), b"{").unwrap();
        let platform = root.join("ios");
        fs::create_dir(&platform).unwrap();
        let copying = make_staging_dir(&platform, "runtime").unwrap();
        fs::write(copying.join("prepared-manifest.json"), b"{").unwrap();
        let existing = platform.join("26.5");
        fs::create_dir(&existing).unwrap();
        assert!(publish_runtime(&staging, &existing, RenameFlags::NOREPLACE).is_err());
        assert_eq!(discover_prepared_runtimes(&root).unwrap(), Vec::new());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_staging_directories_of_dead_processes_are_removed() {
        let root = fresh_dir("abandoned");
        let mut child = Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let killed = root.join(format!(".staging-dmg-{dead}-1"));
        fs::create_dir_all(killed.join("RuntimeRoot/sbin")).unwrap();
        fs::set_permissions(
            killed.join("RuntimeRoot"),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        let running = make_staging_dir(&root, "dmg").unwrap();
        let kept = [
            format!(".staging-refresh-{dead}-1"),
            format!(".staging-dmg-{dead}"),
            ".staging-dmg-x-1".to_owned(),
            "ios".to_owned(),
        ];
        for name in &kept {
            fs::create_dir(root.join(name)).unwrap();
        }
        let mut shown = 0;
        remove_abandoned_staging(&root, "dmg", &mut |_| shown += 1);
        assert!(!killed.exists() && running.is_dir());
        assert!(kept.iter().all(|name| root.join(name).is_dir()));
        assert_eq!(shown, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn coresim_source_accepts_only_xar_or_installed_assets() {
        let root = fresh_dir("coresim-source");
        let package = root.join("Xcode.app/Contents/Resources/Packages/XcodeSystemResources.pkg");
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        fs::write(&package, b"not a package").unwrap();
        assert!(resolve_coresim_source(&package).is_err());
        assert!(resolve_coresim_source(&root.join("Xcode.app")).is_err());
        fs::write(&package, b"xar!").unwrap();
        assert_eq!(
            resolve_coresim_source(&root.join("Xcode.app")).unwrap(),
            package
        );
        assert_eq!(resolve_coresim_source(&package).unwrap(), package);
        assert!(validate_coresim_root(&package).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn llvm_preflight_accepts_both_ubuntu_tool_layouts() {
        let dir = fresh_dir("llvm-bin");
        let env = BTreeMap::from([("XSIM_LLVM_BIN_DIR".to_owned(), dir.display().to_string())]);
        for tool in ["clang", "ld64.lld", "llvm-objdump"] {
            seed_exec(&dir, tool, "#!/bin/sh\nexit 0\n");
        }
        let mut issues = Vec::new();
        assert_eq!(resolve_llvm_preflight(&env, &mut issues), Some(dir.clone()));
        assert_eq!(issues, Vec::<String>::new());
        fs::remove_file(dir.join("ld64.lld")).unwrap();
        assert_eq!(resolve_llvm_preflight(&env, &mut issues), None);
        assert!(issues[0].contains("ld64.lld"));
        for tool in ["clang-21", "ld64.lld-21", "llvm-objdump-21"] {
            seed_exec(&dir, tool, "#!/bin/sh\nexit 0\n");
        }
        issues.clear();
        assert_eq!(resolve_llvm_preflight(&env, &mut issues), Some(dir.clone()));
        assert_eq!(issues, Vec::<String>::new());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dmg_preflight_fails_fast_without_leaving_partial_dirs_or_forged_catalogs() {
        let root = fresh_dir("preflight-fail");
        let runtimes = root.join("runtimes");
        let dmg = root.join("iOS_26.5.dmg");
        fs::write(&dmg, b"not-unpacked").unwrap();
        let env = BTreeMap::from([
            ("PATH".to_owned(), String::new()),
            ("XSIM_LLVM_BIN_DIR".to_owned(), String::new()),
            (
                "XSIM_PREPARE_RUNTIME_PY".to_owned(),
                root.join("missing/prepare_runtime.py")
                    .display()
                    .to_string(),
            ),
            (
                "XSIM_DEV_FUSE_PATH".to_owned(),
                root.join("missing-fuse").display().to_string(),
            ),
        ]);
        let mut progress = Vec::new();
        let err = add_runtime(
            &RuntimeAddInput {
                path: &dmg,
                coresim_root: None,
                catalog_dir: None,
                dyld_cache_dir: None,
                runtimes_dir: &runtimes,
                engine: ContainerEngine::Podman,
                pinned_image: "ghcr.io/stackflip/xsim-runtime@sha256:aaa",
                env_vars: &env,
            },
            &mut |line| progress.push(line.to_owned()),
        )
        .unwrap_err();
        assert!(!err.contains("--coresim-root"), "{err}");
        assert!(err.contains("--catalog-dir"), "{err}");
        assert!(err.contains("missing-fuse"), "{err}");
        assert!(!err.contains("python3"), "{err}");
        assert!(
            !runtimes.exists(),
            "preflight failure must not touch runtimes_dir"
        );
        assert_eq!(progress, Vec::<String>::new());
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    fn seed_mock_prepared_src(src: &Path, cs: &Path) {
        fs::create_dir_all(src.join("RuntimeRoot/sbin")).unwrap();
        fs::write(src.join("RuntimeRoot/sbin/launchd_sim"), b"bin").unwrap();
        fs::create_dir_all(src.join("overlay")).unwrap();
        fs::create_dir_all(src.join("catalog")).unwrap();
        fs::write(src.join("catalog/server.v2.tsv"), b"XSIM_CATALOG_V2\n").unwrap();
        fs::set_permissions(
            src.join("RuntimeRoot/sbin/launchd_sim"),
            fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        fs::set_permissions(
            src.join("RuntimeRoot/sbin"),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        let manifest_val = serde_json::json!({
            "schema": "xsim-prepared-runtime-v1",
            "engine": "podman",
            "image": "ghcr.io/stackflip/xsim-runtime@sha256:00",
            "runtime_root": src.join("RuntimeRoot"),
            "runtime_version": "26.5",
            "runtime_build": "23F77",
            "coresim": { "coresim_root": cs, "device_type_name": "iPhone 17e" },
            "catalog": { "catalog_sha256": "aa", "entitlements_sha256": "bb" },
            "overlay": { "overlay_dir": src.join("overlay") }
        });
        fs::write(
            src.join("prepared-manifest.json"),
            serde_json::to_string_pretty(&manifest_val).unwrap(),
        )
        .unwrap();
        fs::set_permissions(
            src.join("prepared-manifest.json"),
            fs::Permissions::from_mode(0o444),
        )
        .unwrap();
    }

    #[test]
    fn prepared_dir_stages_rewrites_paths_and_handles_readonly_cleanup() {
        let root = fresh_dir("stage-prep");
        let runtimes = root.join("runtimes");
        let src = root.join("ext-ios");
        let cs = root.join("coresim");
        seed_coresim(&cs);
        seed_mock_prepared_src(&src, &cs);
        // xtoolbox apple stage-runtime reserves the empty version directory.
        fs::create_dir_all(runtimes.join("ios/26.5")).unwrap();

        let env = BTreeMap::new();
        let mut progress = Vec::new();
        let res = add_runtime(
            &RuntimeAddInput {
                path: &src,
                coresim_root: None,
                catalog_dir: None,
                dyld_cache_dir: None,
                runtimes_dir: &runtimes,
                engine: ContainerEngine::Podman,
                pinned_image: "ghcr.io/stackflip/xsim-runtime@sha256:00",
                env_vars: &env,
            },
            &mut |line| progress.push(line.to_owned()),
        )
        .expect("stage prepared dir");

        assert_eq!(res.version, "26.5");
        assert_eq!(res.dest_dir, runtimes.join("ios/26.5"));
        assert_eq!(
            fs::metadata(runtimes.join(".trackerignore")).unwrap().len(),
            0
        );
        assert!(!res.dest_dir.join("RuntimeRoot/.trackerignore").exists());
        assert!(!res.already_present);
        assert_eq!(progress.len(), 3);
        let found = discover_prepared_runtimes(&runtimes).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].manifest.overlay.overlay_dir,
            res.dest_dir.canonicalize().unwrap().join("overlay")
        );

        // Removing a read-only runtime tree succeeds and prunes empty `ios/`.
        remove_prepared_runtime_tree(&res.dest_dir, &runtimes).unwrap();
        assert!(!res.dest_dir.exists());
        assert!(!runtimes.join("ios").exists());
        assert!(remove_tree_forced(&root).is_ok());
    }

    fn seed_mock_dmg_env(root: &Path) -> (PathBuf, PathBuf, PathBuf, BTreeMap<String, String>) {
        let bin_dir = root.join("bin");
        let llvm_dir = root.join("llvm");
        let cs = root.join("coresim");
        let cat = root.join("catalog");
        let dmg = root.join("iOS_26.5_23F77.dmg");
        let script = root.join("mock_prepare.py");
        seed_coresim(&cs);
        seed_catalog(&cat);
        fs::write(&dmg, b"fake-dmg").unwrap();
        seed_exec(
            &bin_dir,
            "python3",
            "#!/bin/sh\nexec /usr/bin/python3 \"$@\"\n",
        );
        seed_exec(&bin_dir, "podman", "#!/bin/sh\nexit 0\n");
        for tool in REQUIRED_LLVM_TOOLS {
            seed_exec(&llvm_dir, tool, "#!/bin/sh\nexit 0\n");
        }
        fs::write(
            &script,
            r#"import json, sys, pathlib
args = sys.argv[1:]
out_dir = pathlib.Path(args[args.index("--out-dir") + 1])
coresim = pathlib.Path(args[args.index("--coresim-root") + 1]) if "--coresim-root" in args else out_dir / "devices"
if coresim.is_file() and coresim.read_bytes() == b"xar!resources":
    import shutil
    coresim = shutil.copytree(coresim.parent / "coresim", out_dir / "CoreSimulator")
rr = out_dir / "RuntimeRoot"
(rr / "sbin").mkdir(parents=True, exist_ok=True)
(rr / "sbin/launchd_sim").write_bytes(b"sim")
(out_dir / "overlay").mkdir(parents=True, exist_ok=True)
sys.stderr.write("unpacking RuntimeRoot...\n")
sys.stderr.flush()
(out_dir / "prepared-manifest.json").write_text(json.dumps({
    "schema": "xsim-prepared-runtime-v1",
    "engine": "podman",
    "image": "ghcr.io/stackflip/xsim-runtime@sha256:00",
    "runtime_root": str(rr),
    "runtime_version": "26.5",
    "runtime_build": "23F77",
    "coresim": {"coresim_root": str(coresim), "device_type_name": "iPhone 17e"},
    "catalog": {"catalog_sha256": "aa", "entitlements_sha256": "bb"},
    "overlay": {"overlay_dir": str(out_dir / "overlay")}
}))
print("{}")
"#,
        )
        .unwrap();
        let env = BTreeMap::from([
            ("PATH".to_owned(), bin_dir.display().to_string()),
            (
                "XSIM_LLVM_BIN_DIR".to_owned(),
                llvm_dir.display().to_string(),
            ),
            (
                "XSIM_PREPARE_RUNTIME_PY".to_owned(),
                script.display().to_string(),
            ),
            ("XSIM_SKIP_DEV_FUSE_CHECK".to_owned(), "1".to_owned()),
        ]);
        (dmg, cs, cat, env)
    }

    #[test]
    fn generated_catalog_uses_readonly_runtime_only_during_preparation() {
        let root = fresh_dir("catalog-bind");
        for name in [RUNTIME_ROOT, dyld_cache::RESOURCES_DIR] {
            fs::create_dir(root.join(name)).unwrap();
        }
        for engine in [ContainerEngine::Docker, ContainerEngine::Podman] {
            let plan = DmgPreflightPlan {
                source: RuntimeSource::Dmg("/dev/null".into()),
                coresim_root: Some("/usr".into()),
                catalog_dir: None,
                dyld_cache_dir: None,
                cache_builder: None,
                engine_bin: engine.as_str().into(),
                backend: Preparation::Image {
                    image_id: "fixture".into(),
                    power: "/bin/true".into(),
                },
            };
            for unpack in [false, true] {
                let cmd = image_command(
                    &plan,
                    engine,
                    "pinned",
                    &root,
                    &BTreeMap::new(),
                    unpack,
                    None,
                )
                .unwrap();
                let args = cmd
                    .get_args()
                    .map(|arg| arg.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert_eq!(args.contains(":/output/RuntimeRoot:ro"), !unpack);
                assert_eq!(args.contains("--generate-catalog"), !unpack);
                assert!(!args.contains("/input/catalog"));
                assert!(!args.contains("/input/previous") && !args.contains("XSIM_REFRESH"));
                let own = DmgPreflightPlan {
                    coresim_root: None,
                    ..plan.clone()
                };
                let cmd = image_command(
                    &own,
                    engine,
                    "pinned",
                    &root,
                    &BTreeMap::new(),
                    unpack,
                    None,
                )
                .unwrap();
                assert!(
                    cmd.get_args()
                        .all(|arg| !arg.to_string_lossy().contains("/input/coresim"))
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_catalog_requires_a_capable_image_and_invalid_input_never_falls_back() {
        let root = fresh_dir("generation");
        let (dmg, cs, _, mut env) = seed_mock_dmg_env(&root);
        env.remove("XSIM_PREPARE_RUNTIME_PY");
        let runtimes = root.join("runtimes");
        let mut input = RuntimeAddInput {
            path: &dmg,
            coresim_root: Some(&cs),
            catalog_dir: None,
            dyld_cache_dir: None,
            runtimes_dir: &runtimes,
            engine: ContainerEngine::Podman,
            pinned_image: "pinned",
            env_vars: &env,
        };
        let bin = root.join("bin");
        seed_exec(
            &bin,
            "podman",
            r#"#!/bin/sh
if [ "$3" = pinned ]; then echo '[{}]'; exit 0; fi
echo '[{"Id":"id","Config":{"Labels":{"io.stackflip.xsim.prepare":"1","io.stackflip.xsim.catalog":"2"}}}]'
"#,
        );
        let err = preflight_dmg_add(&input).unwrap_err();
        assert!(err.contains("--catalog-dir"), "{err}");
        input.pinned_image = "capable";
        let err = preflight_dmg_add(&input).unwrap_err();
        assert!(err.contains("power bridge"), "{err}");
        input.catalog_dir = Some(&root);
        let err = preflight_dmg_add(&input).unwrap_err();
        assert!(err.contains("server.v2.tsv"), "{err}");
        assert!(!runtimes.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_preparation_without_xcode_needs_an_image_that_says_it_can() {
        let root = fresh_dir("no-xcode");
        let (dmg, cs, cat, mut env) = seed_mock_dmg_env(&root);
        env.remove("XSIM_PREPARE_RUNTIME_PY");
        let runtimes = root.join("runtimes");
        let mut input = RuntimeAddInput {
            path: &dmg,
            coresim_root: None,
            catalog_dir: Some(&cat),
            dyld_cache_dir: None,
            runtimes_dir: &runtimes,
            engine: ContainerEngine::Podman,
            pinned_image: "older",
            env_vars: &env,
        };
        seed_exec(
            &root.join("bin"),
            "podman",
            r#"#!/bin/sh
[ "$3" = older ] || xcode=',"io.stackflip.xsim.xcode":"optional"'
echo "[{\"Id\":\"id\",\"Config\":{\"Labels\":{\"io.stackflip.xsim.prepare\":\"1\"$xcode}}}]"
"#,
        );
        let err = preflight_dmg_add(&input).unwrap_err();
        assert!(err.contains("--coresim-root"), "{err}");
        // The test binary has no packaged power bridge beside it: the next check after this one.
        input.pinned_image = "newer";
        let err = preflight_dmg_add(&input).unwrap_err();
        assert!(err.contains("power bridge"), "{err}");
        input.pinned_image = "older";
        input.coresim_root = Some(&cs);
        let err = preflight_dmg_add(&input).unwrap_err();
        assert!(err.contains("power bridge"), "{err}");
        // A wrong path is an error, not a reason to continue without it.
        input.pinned_image = "newer";
        let missing = root.join("missing");
        input.coresim_root = Some(&missing);
        let err = preflight_dmg_add(&input).unwrap_err();
        assert!(err.contains("invalid `--coresim-root`"), "{err}");
        assert!(!runtimes.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn archive_staging_requires_a_complete_root_and_relocates_it() {
        let root = fresh_dir("archive-staging");
        let runtimes = root.join("runtimes");
        let (dmg, _cs, cat, env) = seed_mock_dmg_env(&root);
        let source = root.join("Xcode.xip");
        let input = RuntimeAddInput {
            path: &dmg,
            coresim_root: Some(&source),
            catalog_dir: Some(&cat),
            dyld_cache_dir: None,
            runtimes_dir: &runtimes,
            engine: ContainerEngine::Podman,
            pinned_image: "ghcr.io/stackflip/xsim-runtime@sha256:00",
            env_vars: &env,
        };
        fs::write(&source, b"xar!incomplete").unwrap();
        assert!(add_runtime(&input, &mut |_| {}).is_err());
        assert_eq!(fs::read_dir(&runtimes).unwrap().count(), 1);
        let marker = runtimes.join(".trackerignore");
        assert!(marker.is_file());
        fs::write(&marker, b"existing").unwrap();
        fs::write(&source, b"xar!resources").unwrap();
        let dest = add_runtime(&input, &mut |_| {}).unwrap().dest_dir;
        let manifest =
            PreparedRuntimeManifest::from_file(&dest.join("prepared-manifest.json")).unwrap();
        assert_eq!(manifest.coresim.coresim_root, dest.join("CoreSimulator"));
        validate_coresim_root(&manifest.coresim.coresim_root).unwrap();
        assert_eq!(fs::read(&source).unwrap(), b"xar!resources");
        assert_eq!(fs::read(marker).unwrap(), b"existing");
        remove_tree_forced(&root).unwrap();
    }

    #[test]
    fn dmg_prep_with_satisfied_preflight_stages_atomically_and_cleans_staging_on_error() {
        let root = fresh_dir("dmg-ok");
        let runtimes = root.join("runtimes");
        let (dmg, cs, cat, env) = seed_mock_dmg_env(&root);
        let mut progress = Vec::new();
        let res = add_runtime(
            &RuntimeAddInput {
                path: &dmg,
                coresim_root: Some(&cs),
                catalog_dir: Some(&cat),
                dyld_cache_dir: None,
                runtimes_dir: &runtimes,
                engine: ContainerEngine::Podman,
                pinned_image: "ghcr.io/stackflip/xsim-runtime@sha256:00",
                env_vars: &env,
            },
            &mut |line| progress.push(line.to_owned()),
        )
        .expect("dmg prep succeeds with mocked preflight");

        assert_eq!(res.dest_dir, runtimes.join("ios/26.5"));
        assert_eq!(
            fs::metadata(runtimes.join(".trackerignore")).unwrap().len(),
            0
        );
        assert!(!res.dest_dir.join("RuntimeRoot/.trackerignore").exists());
        assert!(progress.iter().any(|l| l.contains("unpacking RuntimeRoot")));
        assert!(
            !fs::read_dir(&runtimes)
                .unwrap()
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
        );

        // Duplicate DMG prep collides cleanly and removes staging dir without touching existing ios/26.5.
        let dup_err = add_runtime(
            &RuntimeAddInput {
                path: &dmg,
                coresim_root: None,
                catalog_dir: Some(&cat),
                dyld_cache_dir: None,
                runtimes_dir: &runtimes,
                engine: ContainerEngine::Podman,
                pinned_image: "ghcr.io/stackflip/xsim-runtime@sha256:00",
                env_vars: &env,
            },
            &mut |_| {},
        )
        .unwrap_err();
        assert!(dup_err.contains("already installed"), "{dup_err}");
        assert!(
            !fs::read_dir(&runtimes)
                .unwrap()
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
        );
        assert!(remove_tree_forced(&root).is_ok());
    }
}

#[cfg(test)]
mod worker_tests {
    use super::*;

    #[test]
    fn worker_is_offline_and_limits_access_by_phase() {
        let root = tests::fresh_dir("worker-access");
        for name in [RUNTIME_ROOT, dyld_cache::RESOURCES_DIR] {
            fs::create_dir(root.join(name)).unwrap();
        }
        for engine in [ContainerEngine::Docker, ContainerEngine::Podman] {
            let plan = DmgPreflightPlan {
                source: RuntimeSource::Dmg("/dev/null".into()),
                coresim_root: Some("/usr".into()),
                catalog_dir: Some("/etc".into()),
                dyld_cache_dir: None,
                cache_builder: None,
                engine_bin: engine.as_str().into(),
                backend: Preparation::Image {
                    image_id: "fixture".to_owned(),
                    power: "/bin/true".into(),
                },
            };
            for unpack in [false, true] {
                let cmd = image_command(
                    &plan,
                    engine,
                    "image@sha256:fixture",
                    &root,
                    &BTreeMap::new(),
                    unpack,
                    None,
                )
                .unwrap();
                let args = cmd
                    .get_args()
                    .map(|arg| arg.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(!args.contains("/input/previous") && !args.contains("XSIM_REFRESH"));
                assert!(args.contains("--network=none"));
                assert!(args.contains("--read-only"));
                assert!(args.contains("--cap-drop=ALL"));
                // Docker's unpack worker has no capabilities of its own as the invoking user
                // and can mount only through the setuid helper, which this option disables.
                let helper = unpack && engine == ContainerEngine::Docker;
                assert_eq!(args.contains("--security-opt=no-new-privileges"), !helper);
                assert_eq!(args.matches("--cap-add").count(), usize::from(unpack));
                assert_eq!(args.contains("--security-opt apparmor=unconfined"), unpack);
                assert!(args.contains("--pull=never"));
                assert!(!args.contains("docker.sock") && !args.contains("--privileged"));
                assert_eq!(args.contains("/dev/fuse"), unpack);
                if engine == ContainerEngine::Docker {
                    let uid = rustix::process::getuid().as_raw();
                    let gid = rustix::process::getgid().as_raw();
                    assert!(args.contains(&format!("--user {uid}:{gid}")));
                }
                // The worker mounts the DMG in a directory it creates below /tmp.
                assert!(!args.contains("/ios-mount"));
                assert_eq!(args.contains("SYS_ADMIN"), unpack);
                assert_eq!(args.contains(":/ios.dmg:ro"), unpack);
                assert_eq!(args.contains(":/input/coresim:ro"), !unpack);
                assert_eq!(args.contains(":/input/catalog:ro"), !unpack);
                assert!(!args.contains("--generate-catalog"));
                assert!(!args.contains("label=disable"));
                assert!(!args.contains(":ro,Z") && !args.contains(":ro,z"));
                assert_eq!(
                    args.split_whitespace()
                        .filter(|arg| arg.ends_with(":rw,z"))
                        .count(),
                    1 + usize::from(unpack)
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
    }
}
