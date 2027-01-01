//! Apple `simctl runtime <list|add|delete|verify|match list>` parser and execution handler.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde::Serialize;
use xsim_core::oci_pin::OciImagePin;
use xsim_runtime::guest_abi::AbiHostArch;
use xsim_runtime::host_check::{check_image_platform, current_host_arch};
use xsim_runtime::{
    DiscoveredRuntime, RuntimeAddInput, RuntimeRefreshInput, add_runtime,
    discover_prepared_runtimes, refresh_runtime, remove_prepared_runtime_tree,
};

use crate::apple_json::{self, Slashes};
use crate::disk_usage::{DiskUsage, short_size};
use crate::execute::{
    LoadedState, SimctlContext, SimctlOutcome, last_used, last_used_seconds, load_reconciled_state,
    push_fmt,
};
use crate::parse_dev::require_single_arg;
use crate::session::SessionState;
use crate::store::{StoredDevice, named_uuid, now_epoch_secs};
use crate::{
    EXIT_INVALID_STATE, EXIT_OK, RuntimeAction, RuntimeChoice, SimctlCommand, SimctlParseError,
    json_target,
};

const PINNED_OCI_TOML: &str = include_str!("../../../pins/oci.toml");

/// Parse `simctl runtime <list|add|delete> ...`.
///
/// # Errors
/// Returns [`SimctlParseError`] when the subcommand, required positional path/target, or flags are invalid.
pub(crate) fn parse_runtime(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((verb, tail)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "runtime",
            arg: "list|add|delete",
        });
    };
    let (target, tail) = json_target::take("runtime", tail)?;
    let action = match (verb.as_str(), tail.as_slice()) {
        ("list", options) => RuntimeAction::List {
            json: parse_list_options("runtime list", options)?,
        },
        ("match", [list, options @ ..]) if list == "list" => RuntimeAction::Matches {
            json: parse_list_options("runtime match", options)?,
        },
        // Only a list has JSON.
        _ if target.is_some() => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "runtime",
                flag: "--json".to_owned(),
            });
        }
        ("add", rest) => parse_runtime_add(rest)?,
        ("delete", rest) => parse_runtime_delete(rest)?,
        ("verify", rest) => RuntimeAction::Verify {
            target: require_single_arg("runtime verify", "identifier", rest)?,
        },
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "runtime",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::Runtime { action }.json_to(target))
}

/// `--json` or not, for the lists.
fn parse_list_options(subcommand: &'static str, args: &[String]) -> Result<bool, SimctlParseError> {
    let mut json = false;
    for tok in args {
        match tok.as_str() {
            "--json" | "-j" => json = true,
            // The list always has all it knows, and every prepared runtime works.
            "-v" | "available" => {}
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand,
                    flag: tok.clone(),
                });
            }
        }
    }
    Ok(json)
}

fn parse_runtime_add(args: &[String]) -> Result<RuntimeAction, SimctlParseError> {
    let mut path: Option<PathBuf> = None;
    let mut coresim_root: Option<PathBuf> = None;
    let mut catalog_dir: Option<PathBuf> = None;
    let mut dyld_cache_dir: Option<PathBuf> = None;
    let mut i = 0;
    while let Some(tok) = args.get(i) {
        if let Some(opt_path) = take_opt_path(
            tok,
            args.get(i + 1),
            "--coresim-root",
            &mut i,
            "runtime add",
            &mut coresim_root,
        )? {
            coresim_root = Some(opt_path);
        } else if let Some(opt_path) = take_opt_path(
            tok,
            args.get(i + 1),
            "--catalog-dir",
            &mut i,
            "runtime add",
            &mut catalog_dir,
        )? {
            catalog_dir = Some(opt_path);
        } else if let Some(opt_path) = take_opt_path(
            tok,
            args.get(i + 1),
            "--dyld-cache-dir",
            &mut i,
            "runtime add",
            &mut dyld_cache_dir,
        )? {
            dyld_cache_dir = Some(opt_path);
        } else if tok.starts_with('-') || path.is_some() {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "runtime add",
                flag: tok.clone(),
            });
        } else {
            path = Some(PathBuf::from(tok));
        }
        i += 1;
    }
    let Some(path) = path else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "runtime add",
            arg: "<path>",
        });
    };
    Ok(RuntimeAction::Add {
        path,
        coresim_root,
        catalog_dir,
        dyld_cache_dir,
    })
}

fn take_opt_path(
    tok: &str,
    next: Option<&String>,
    flag: &'static str,
    idx: &mut usize,
    subcommand: &'static str,
    slot: &mut Option<PathBuf>,
) -> Result<Option<PathBuf>, SimctlParseError> {
    let raw_val = if tok == flag {
        let Some(val) = next else {
            return Err(SimctlParseError::MissingArg {
                subcommand,
                arg: flag,
            });
        };
        *idx += 1;
        val.as_str()
    } else if let Some(val) = tok.strip_prefix(&format!("{flag}=")) {
        if val.is_empty() {
            return Err(SimctlParseError::MissingArg {
                subcommand,
                arg: flag,
            });
        }
        val
    } else {
        return Ok(None);
    };
    if slot.is_some() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand,
            flag: tok.to_owned(),
        });
    }
    Ok(Some(PathBuf::from(raw_val)))
}

fn parse_runtime_delete(args: &[String]) -> Result<RuntimeAction, SimctlParseError> {
    let unknown = |flag: &String| SimctlParseError::UnknownFlag {
        subcommand: "runtime delete",
        flag: flag.clone(),
    };
    let mut choice = None;
    let mut dry_run = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let chosen = match arg.as_str() {
            "-n" | "--dry-run" => {
                dry_run = true;
                continue;
            }
            // The image from Apple is never deleted with the runtime that was made from it.
            "-k" | "--keep-asset" => continue,
            "-d" | "--notUsedSinceDays" => {
                let days = iter.next().ok_or(SimctlParseError::MissingArg {
                    subcommand: "runtime delete",
                    arg: "days",
                })?;
                RuntimeChoice::UnusedForDays(days.clone())
            }
            "all" => RuntimeChoice::All,
            option if option.starts_with('-') => return Err(unknown(arg)),
            name => RuntimeChoice::Named(name.to_owned()),
        };
        if choice.replace(chosen).is_some() {
            return Err(unknown(arg));
        }
    }
    let choice = choice.ok_or(SimctlParseError::MissingArg {
        subcommand: "runtime delete",
        arg: "identifier",
    })?;
    Ok(RuntimeAction::Delete { choice, dry_run })
}

/// Execute a parsed [`RuntimeAction`].
pub(crate) fn exec_runtime(
    ctx: &SimctlContext,
    action: &RuntimeAction,
    stream_stdio: bool,
) -> SimctlOutcome {
    match action {
        RuntimeAction::List { json } => exec_runtime_list(ctx, *json),
        RuntimeAction::Add {
            path,
            coresim_root,
            catalog_dir,
            dyld_cache_dir,
        } => exec_runtime_add(
            ctx,
            path,
            coresim_root.as_deref(),
            catalog_dir.as_deref(),
            dyld_cache_dir.as_deref(),
            stream_stdio,
        ),
        RuntimeAction::Delete { choice, dry_run } => {
            delete_runtimes(ctx, choice, *dry_run).unwrap_or_else(|refused| refused)
        }
        RuntimeAction::Verify { target } => verify(ctx, target).unwrap_or_else(|refused| refused),
        RuntimeAction::Matches { json } => list_matches(ctx, *json),
    }
}

/// One entry of `simctl runtime list --json`, in Apple's form.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeImage {
    build: String,
    deletable: bool,
    identifier: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_used_at: Option<String>,
    mount_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_mount_path: Option<String>,
    path: String,
    platform_identifier: &'static str,
    runtime_bundle_path: String,
    runtime_identifier: String,
    signature_state: &'static str,
    size_bytes: u64,
    state: &'static str,
    supported_architectures: Vec<&'static str>,
    version: String,
}

/// The UUID that Apple's commands use for an installed runtime. It stays when a runtime is prepared again.
fn runtime_uuid(runtime: &DiscoveredRuntime) -> String {
    named_uuid(&[
        "runtime",
        &runtime.runtime_identifier,
        &runtime.build_version,
        runtime.manifest.simulator_arch.as_str(),
    ])
}

/// Describe a runtime. Its files are all in one folder, so every path names that one.
fn runtime_image(
    state: &LoadedState,
    runtime: &DiscoveredRuntime,
    usage: &mut DiskUsage,
) -> RuntimeImage {
    let folder = runtime.prepared_dir.display().to_string();
    // A preparation writes the manifest last.
    let manifest = fs::metadata(runtime.prepared_dir.join("prepared-manifest.json"));
    let version = manifest.map_or_else(
        |_| String::new(),
        |meta| format!("{}.{} {}", meta.mtime(), meta.mtime_nsec(), meta.len()),
    );
    RuntimeImage {
        build: runtime.build_version.clone(),
        deletable: true,
        identifier: runtime_uuid(runtime),
        kind: "Disk Image",
        last_used_at: last_used(state, runtime),
        mount_path: folder.clone(),
        parent_mount_path: runtime
            .prepared_dir
            .parent()
            .map(|parent| parent.display().to_string()),
        path: folder.clone(),
        platform_identifier: "com.apple.platform.iphonesimulator",
        runtime_bundle_path: folder,
        runtime_identifier: runtime.runtime_identifier.clone(),
        signature_state: "Unknown",
        size_bytes: usage
            .fixed(&runtime.prepared_dir, &version)
            .unwrap_or_default(),
        state: "Ready",
        supported_architectures: vec![runtime.manifest.simulator_arch.as_str()],
        version: runtime.version.clone(),
    }
}

fn exec_runtime_list(ctx: &SimctlContext, json: bool) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(state) => state,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let mut usage = DiskUsage::load(&ctx.paths.state_dir, now_epoch_secs());
    let images: Vec<_> = state
        .runtimes
        .iter()
        .map(|runtime| (runtime, runtime_image(&state, runtime, &mut usage)))
        .collect();
    usage.save();
    if json {
        let by_uuid: BTreeMap<_, _> = images
            .iter()
            .map(|(_, image)| (image.identifier.as_str(), image))
            .collect();
        return apple_json::outcome(&by_uuid, Slashes::Escaped);
    }
    let mut out = String::from("== Disk Images ==\n");
    if !images.is_empty() {
        out.push_str("-- iOS --\n");
    }
    for (runtime, image) in &images {
        push_fmt(
            &mut out,
            format_args!(
                "{} ({}) - {} ({})\n",
                runtime.runtime_name, image.build, image.identifier, image.state
            ),
        );
    }
    let total = images.iter().fold(0_u64, |sum, (_, image)| {
        sum.saturating_add(image.size_bytes)
    });
    push_fmt(
        &mut out,
        format_args!(
            "\nTotal Disk Images: {} ({})\n",
            images.len(),
            short_size(total)
        ),
    );
    SimctlOutcome::ok_text(out)
}

/// Refuse to use the pinned runtime image on a host of another architecture.
pub(crate) fn check_pinned_platform(pin: &OciImagePin, host: AbiHostArch) -> Result<(), String> {
    check_image_platform(host, &pin.platform).map_err(|problem| problem.advice())
}

/// Exit code of `runtime` for something that isn't there.
const ENOENT: i32 = 2;

fn exec_runtime_add(
    ctx: &SimctlContext,
    path: &Path,
    coresim_root: Option<&Path>,
    catalog_dir: Option<&Path>,
    dyld_cache_dir: Option<&Path>,
    stream_stdio: bool,
) -> SimctlOutcome {
    let pin = match OciImagePin::parse_toml(PINNED_OCI_TOML) {
        Ok(p) => p,
        Err(err) => return SimctlOutcome::err(1, format!("invalid embedded pins/oci.toml: {err}")),
    };
    let pinned_ref = pin.pinned_ref();
    let image = crate::session::active_image(&ctx.env_vars, &pinned_ref);
    // Preparing a DMG runs the pinned image unless XSIM_OCI_IMAGE overrides it.
    if path.is_file()
        && image == pinned_ref
        && let Err(err) = check_pinned_platform(&pin, current_host_arch())
    {
        return SimctlOutcome::err(1, err);
    }
    if !path.exists() {
        let path = path.display();
        return SimctlOutcome::err(
            ENOENT,
            format!("({ENOENT}) No such file or directory: {path}"),
        );
    }
    let mut buffered_stderr = String::new();
    let mut emit = |line: &str| {
        if stream_stdio {
            let mut err_lock = io::stderr().lock();
            drop(err_lock.write_all(line.as_bytes()));
            drop(err_lock.write_all(b"\n"));
            drop(err_lock.flush());
        } else {
            buffered_stderr.push_str(line);
            buffered_stderr.push('\n');
        }
    };
    let res = add_runtime(
        &RuntimeAddInput {
            path,
            coresim_root,
            catalog_dir,
            dyld_cache_dir,
            runtimes_dir: &ctx.paths.runtimes_dir,
            engine: ctx.engine,
            pinned_image: &image,
            env_vars: &ctx.env_vars,
        },
        &mut emit,
    );
    match res {
        Ok(staged) => {
            let added = discover_prepared_runtimes(&ctx.paths.runtimes_dir).unwrap_or_default();
            if let Some(runtime) = added.iter().find(|rt| rt.prepared_dir == staged.dest_dir) {
                crate::first_start::prepare(ctx, runtime, &mut emit);
            }
            SimctlOutcome {
                exit_code: EXIT_OK,
                stdout: format!("{}\n", staged.runtime_identifier),
                stderr: buffered_stderr,
                raw_stdout: None,
            }
        }
        Err(err) => SimctlOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{buffered_stderr}{err}\n"),
            raw_stdout: None,
        },
    }
}

fn no_such_runtime(target: &str) -> String {
    format!("No runtime disk images or bundles found matching '{target}'. Try 'runtime list'.")
}

fn delete_runtimes(
    ctx: &SimctlContext,
    choice: &RuntimeChoice,
    dry_run: bool,
) -> Result<SimctlOutcome, SimctlOutcome> {
    const NOTHING: &str = "No matching images found to delete";
    let failure = |err: String| SimctlOutcome::err(1, err);
    let state = load_reconciled_state(ctx).map_err(failure)?;
    let chosen: Vec<_> = match choice {
        RuntimeChoice::All => state.runtimes.iter().collect(),
        RuntimeChoice::Named(target) => {
            let found = find_runtime_match(&state.runtimes, target);
            vec![found.ok_or_else(|| {
                SimctlOutcome::err(ENOENT, format!("{}\n{NOTHING}", no_such_runtime(target)))
            })?]
        }
        RuntimeChoice::UnusedForDays(text) => {
            // As on a Mac. With 0, this would delete every runtime.
            let days: u64 = text.parse().unwrap_or_default();
            if days == 0 {
                return Err(SimctlOutcome::err(1, format!("Invalid days: {text}")));
            }
            let limit = now_epoch_secs().saturating_sub(days.saturating_mul(24 * 60 * 60));
            let old = |runtime: &&DiscoveredRuntime| used_or_added(&state, runtime) < limit;
            state.runtimes.iter().filter(old).collect()
        }
    };
    if chosen.is_empty() {
        return Err(SimctlOutcome::err(ENOENT, NOTHING));
    }
    // Look at all of them before the first one is gone.
    for runtime in &chosen {
        if let Some(dev) = active_device(&state, runtime) {
            return Err(SimctlOutcome::err(
                EXIT_INVALID_STATE,
                format!(
                    "Unable to delete runtime {} in use by active device {} ({})",
                    runtime.runtime_identifier, dev.name, dev.udid
                ),
            ));
        }
    }
    let mut out = String::new();
    for runtime in chosen {
        if dry_run {
            let (id, dir) = (&runtime.runtime_identifier, runtime.prepared_dir.display());
            push_fmt(&mut out, format_args!("Would delete {id} ({dir})\n"));
        } else {
            remove_prepared_runtime_tree(&runtime.prepared_dir, &ctx.paths.runtimes_dir)
                .map_err(failure)?;
        }
    }
    Ok(SimctlOutcome::ok_text(out))
}

/// When a simulator with this runtime last started, in seconds since 1970. Without one, when it was prepared.
fn used_or_added(state: &LoadedState, runtime: &DiscoveredRuntime) -> u64 {
    last_used_seconds(state, runtime).unwrap_or_else(|| {
        let manifest = fs::metadata(runtime.prepared_dir.join("prepared-manifest.json"));
        // Without a date it counts as new.
        manifest.map_or(u64::MAX, |meta| meta.mtime().try_into().unwrap_or(u64::MAX))
    })
}

/// Check that a prepared runtime still has its iOS. Apple's command checks a signature, which a folder doesn't have.
fn verify(ctx: &SimctlContext, target: &str) -> Result<SimctlOutcome, SimctlOutcome> {
    const SYSTEM_VERSION: &str = "System/Library/CoreServices/SystemVersion.plist";
    let state = load_reconciled_state(ctx).map_err(|err| SimctlOutcome::err(1, err))?;
    let runtime = find_runtime_match(&state.runtimes, target)
        .ok_or_else(|| SimctlOutcome::err(ENOENT, no_such_runtime(target)))?;
    let file = runtime.manifest.runtime_root.join(SYSTEM_VERSION);
    let build = plist::Value::from_file(&file).ok().and_then(|value| {
        let build = value.as_dictionary()?.get("ProductBuildVersion")?;
        Some(build.as_string()?.to_owned())
    });
    if build.as_ref() == Some(&runtime.build_version) {
        return Ok(SimctlOutcome::ok_text(String::new()));
    }
    let (name, wanted) = (&runtime.runtime_name, &runtime.build_version);
    let found = build.unwrap_or_else(|| "none".to_owned());
    Err(SimctlOutcome::err(
        1,
        format!(
            "{name} is damaged: {} should name build {wanted}, found {found}. Delete it and add it again.",
            file.display()
        ),
    ))
}

/// The iOS SDK that programs here are built with.
#[derive(Debug, PartialEq, Eq)]
struct IosSdk {
    build: String,
    version: String,
    directory: PathBuf,
}

/// The installed SDK for iOS `major.minor` of `version`: from `XSIM_IOS_SDK_ROOT` or the Swift SDK that `xtool` installs.
fn find_ios_sdk(env_vars: &BTreeMap<String, String>, version: &str) -> Option<IosSdk> {
    const SDKS: &str = "Platforms/iPhoneOS.platform/Developer/SDKs";
    let (major, rest) = version.split_once('.')?;
    let name = format!("iPhoneOS{major}.{}.sdk", rest.split('.').next()?);
    let set = |key: &str| env_vars.get(key).filter(|value| !value.is_empty());
    let chosen = set("XSIM_IOS_SDK_ROOT").map(PathBuf::from);
    let swift =
        set("HOME").map(|home| Path::new(home).join(".swiftpm/swift-sdks/darwin.artifactbundle"));
    chosen.into_iter().chain(swift).find_map(|root| {
        ["", "Developer", "Contents/Developer"]
            .iter()
            .find_map(|below| read_sdk(root.join(below).join(SDKS).join(&name)))
    })
}

fn read_sdk(directory: PathBuf) -> Option<IosSdk> {
    let file = directory.join("System/Library/CoreServices/SystemVersion.plist");
    let value = plist::Value::from_file(file).ok()?;
    let text = |key: &str| Some(value.as_dictionary()?.get(key)?.as_string()?.to_owned());
    Some(IosSdk {
        build: text("ProductBuildVersion")?,
        version: text("ProductVersion")?,
        directory,
    })
}

/// Which runtime an SDK of a version gets. The SDK itself is named when one is installed.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeMatch {
    chosen_runtime_build: String,
    default_build: String,
    platform: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    sdk_build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sdk_directory: Option<PathBuf>,
    sdk_version: String,
}

fn list_matches(ctx: &SimctlContext, json: bool) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(state) => state,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let matches: BTreeMap<_, _> = state
        .runtimes
        .iter()
        .map(|runtime| {
            let sdk = find_ios_sdk(&ctx.env_vars, &runtime.version);
            let (sdk_build, sdk_directory, sdk_version) = match sdk {
                Some(sdk) => (Some(sdk.build), Some(sdk.directory), sdk.version),
                None => (None, None, runtime.version.clone()),
            };
            let found = RuntimeMatch {
                chosen_runtime_build: runtime.build_version.clone(),
                default_build: runtime.build_version.clone(),
                platform: "com.apple.platform.iphoneos",
                sdk_build,
                sdk_directory,
                sdk_version,
            };
            (format!("iphoneos{}", runtime.version), found)
        })
        .collect();
    if json {
        return apple_json::outcome(&matches, Slashes::Escaped);
    }
    let mut out = "== Evaluation Results ==\n".to_owned();
    for (sdk, found) in &matches {
        push_fmt(
            &mut out,
            format_args!(
                concat!(
                    "{}:\n    SDK Version: {}\n    SDK Build: {}\n    Platform: {}\n    Chosen Runtime: {}\n",
                    "        User Override: (null)\n        Preferred: (null)\n        Default: {}\n\n",
                ),
                sdk,
                found.sdk_version,
                found.sdk_build.as_deref().unwrap_or("(null)"),
                found.platform,
                found.chosen_runtime_build,
                found.default_build,
            ),
        );
    }
    SimctlOutcome::ok_text(out)
}

fn active_device<'a>(
    state: &'a LoadedState,
    runtime: &DiscoveredRuntime,
) -> Option<&'a StoredDevice> {
    let devices = state.set.devices.iter().zip(state.session_states.iter());
    devices
        .filter(|(_, session)| **session != SessionState::Dead)
        .map(|(dev, _)| dev)
        .find(|dev| dev.runtime_identifier == runtime.runtime_identifier)
}

/// Whether `runtime` must be prepared again before `image` can boot it as intended: it was prepared for
/// another image, or its files were moved or copied.
#[must_use]
pub fn is_outdated_runtime(runtime: &DiscoveredRuntime, image: &str) -> bool {
    runtime.manifest.image != image || runtime.manifest.has_stale_dyld_cache()
}

/// Prepare every installed runtime again that [`is_outdated_runtime`] reports for `image`.
/// Returns the identifiers of the refreshed runtimes.
///
/// # Errors
/// Returns an error when a device still uses such a runtime or when a preparation fails.
pub fn refresh_outdated_runtimes(
    ctx: &SimctlContext,
    image: &str,
    on_progress: &mut dyn FnMut(&str),
) -> Result<Vec<String>, String> {
    let state = load_reconciled_state(ctx)?;
    let outdated: Vec<_> = state
        .runtimes
        .iter()
        .filter(|rt| is_outdated_runtime(rt, image))
        .collect();
    for runtime in &outdated {
        if let Some(dev) = active_device(&state, runtime) {
            return Err(format!(
                "Unable to refresh runtime {} in use by active device {} ({}). Shut the device down first.",
                runtime.runtime_identifier, dev.name, dev.udid
            ));
        }
    }
    let mut refreshed = Vec::new();
    for runtime in outdated {
        let input = RuntimeRefreshInput {
            prepared_dir: &runtime.prepared_dir,
            engine: ctx.engine,
            image,
            env_vars: &ctx.env_vars,
        };
        refresh_runtime(&input, on_progress)
            .map_err(|err| format!("refresh {}: {err}", runtime.runtime_identifier))?;
        refreshed.push(runtime.runtime_identifier.clone());
        let current = discover_prepared_runtimes(&ctx.paths.runtimes_dir)?;
        if let Some(current) = current
            .iter()
            .find(|rt| rt.prepared_dir == runtime.prepared_dir)
        {
            crate::first_start::prepare(ctx, current, on_progress);
        }
    }
    Ok(refreshed)
}

fn find_runtime_match<'a>(
    runtimes: &'a [DiscoveredRuntime],
    target: &str,
) -> Option<&'a DiscoveredRuntime> {
    let needle = target.trim();
    let needle_path = Path::new(needle);
    let needle_canon = needle_path.canonicalize().ok();
    runtimes.iter().find(|rt| {
        let short_id = format!("iOS-{}", rt.version.replace('.', "-"));
        rt.runtime_identifier.eq_ignore_ascii_case(needle)
            || rt.runtime_name.eq_ignore_ascii_case(needle)
            || rt.version.eq_ignore_ascii_case(needle)
            || short_id.eq_ignore_ascii_case(needle)
            || rt.build_version.eq_ignore_ascii_case(needle)
            || runtime_uuid(rt).eq_ignore_ascii_case(needle)
            || rt.prepared_dir == needle_path
            || needle_canon.as_ref().is_some_and(|c| c == &rt.prepared_dir)
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    use xsim_core::env::XsimPaths;
    use xsim_runtime::ContainerEngine;

    use super::*;
    use crate::execute::execute_simctl;
    use crate::parse_simctl_args;
    use crate::store::{
        DeviceSet, SessionRecord, device_layout, save_device_set, save_session_record,
    };

    #[test]
    fn runtime_add_prepares_with_the_image_that_devices_boot() {
        let dir = fresh_dir("add-image");
        let engine = dir.join("podman");
        fs::write(&engine, "#!/bin/sh\necho \"asked for $*\" >&2\nexit 1\n").unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        let dmg = dir.join("iOS_26.5.dmg");
        fs::write(&dmg, "koly").unwrap();
        let xip = dir.join("Xcode.xip");
        fs::write(&xip, "xar!").unwrap();
        let add = |image: Option<&str>| {
            let mut env_vars = BTreeMap::from([
                (
                    "PATH".to_owned(),
                    format!("{}:/usr/bin:/bin", dir.display()),
                ),
                ("HOME".to_owned(), dir.display().to_string()),
            ]);
            if let Some(image) = image {
                env_vars.insert("XSIM_OCI_IMAGE".to_owned(), image.to_owned());
            }
            let ctx = SimctlContext {
                paths: XsimPaths::from_env_map(&env_vars).unwrap(),
                engine: ContainerEngine::Podman,
                env_vars,
                stdin_bytes: None,
            };
            exec_runtime_add(&ctx, &dmg, Some(&xip), None, None, false).stderr
        };
        let own = add(Some(" localhost/own:tag "));
        assert!(own.contains("localhost/own:tag"), "{own}");
        for none in [None, Some(" ")] {
            let pinned = add(none);
            assert!(
                pinned.contains("ghcr.io/stackflip/xsim-runtime@sha256:"),
                "{pinned}"
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    fn fresh_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = PathBuf::from(format!(
            "/tmp/xrt-cmd-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn seed_prepared_src(src: &Path, cs: &Path) {
        for rel in [
            "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Frameworks/SimFramebuffer.framework/Versions/A/SimFramebuffer",
            "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Platforms/iphoneos/Library/PrivateFrameworks/SimFramebuffer.framework/SimFramebuffer",
            "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Platforms/iphoneos/Library/Frameworks/SimulatorHID.framework/SimulatorHID",
            "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/Info.plist",
            "Library/Developer/CoreSimulator/Profiles/DeviceTypes/iPhone 17e.simdevicetype/Contents/Resources/profile.plist",
        ] {
            let p = cs.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"cs").unwrap();
        }
        fs::create_dir_all(src.join("RuntimeRoot/sbin")).unwrap();
        fs::write(src.join("RuntimeRoot/sbin/launchd_sim"), b"sim").unwrap();
        fs::create_dir_all(src.join("overlay")).unwrap();
        fs::create_dir_all(src.join("catalog")).unwrap();
        fs::write(src.join("catalog/server.v2.tsv"), b"XSIM_CATALOG_V2\n").unwrap();
        fs::set_permissions(
            src.join("RuntimeRoot/sbin/launchd_sim"),
            fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        let manifest = serde_json::json!({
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
        fs::write(src.join("prepared-manifest.json"), manifest.to_string()).unwrap();
    }

    #[test]
    fn parses_runtime_list_add_delete_and_rejects_invalid_args() {
        assert_eq!(
            parse_simctl_args(&vecs(&["runtime", "list", "-v", "--json"])).unwrap(),
            SimctlCommand::Runtime {
                action: RuntimeAction::List { json: true }
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&[
                "runtime",
                "add",
                "--coresim-root",
                "/cs",
                "/tmp/ios.dmg",
                "--catalog-dir=/cat"
            ]))
            .unwrap(),
            SimctlCommand::Runtime {
                action: RuntimeAction::Add {
                    path: PathBuf::from("/tmp/ios.dmg"),
                    coresim_root: Some(PathBuf::from("/cs")),
                    catalog_dir: Some(PathBuf::from("/cat")),
                    dyld_cache_dir: None,
                }
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["runtime", "delete", "26.5", "-n"])).unwrap(),
            SimctlCommand::Runtime {
                action: RuntimeAction::Delete {
                    choice: RuntimeChoice::Named("26.5".to_owned()),
                    dry_run: true,
                }
            }
        );
        for bad in [
            vec!["runtime"],
            vec!["runtime", "bogus"],
            vec!["runtime", "add"],
            vec!["runtime", "add", "/a", "/b"],
            vec!["runtime", "delete"],
            vec!["runtime", "delete", "--dry-run"],
            vec!["runtime", "delete", "26.5", "26.4"],
            vec!["runtime", "list", "--bad"],
        ] {
            assert!(parse_simctl_args(&vecs(&bad)).is_err(), "{bad:?}");
        }
    }

    fn seed_live_device_for_runtime(ctx: &SimctlContext, root: &Path, udid: &str) {
        use std::io::{Read as _, Write as _};
        use std::os::unix::net::UnixListener;
        save_device_set(
            &ctx.paths,
            &DeviceSet {
                devices: vec![StoredDevice {
                    udid: udid.to_owned(),
                    name: "LivePhone".to_owned(),
                    device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e"
                        .to_owned(),
                    runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
                    created_at_epoch_s: 1,
                    last_booted_at: None,
                }],
                ..DeviceSet::default()
            },
        )
        .unwrap();
        let layout = device_layout(&ctx.paths, udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        let sock_dir = root.join("s");
        fs::create_dir_all(&sock_dir).unwrap();
        let freeze_file = root.join("cgroup.freeze");
        fs::write(&freeze_file, "0\n").unwrap();
        let listener = UnixListener::bind(sock_dir.join("serve.sock")).unwrap();
        std::thread::spawn(move || {
            for stream_res in listener.incoming().take(4) {
                let Ok(mut stream) = stream_res else {
                    break;
                };
                let mut req = [0_u8; 512];
                drop(stream.read(&mut req));
                let body = b"{\"ok\":true,\"frames_received\":1,\"input_connected\":false}";
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                drop(stream.write_all(hdr.as_bytes()));
                drop(stream.write_all(body));
                drop(stream.flush());
            }
        });
        let pid = std::process::id();
        save_session_record(
            &ctx.paths,
            &SessionRecord {
                udid: udid.to_owned(),
                engine: "podman".to_owned(),
                container_name: "fake-ct".to_owned(),
                gpud_pid: None,
                serve_pid: None,
                serve_starttime: None,
                power_pid: None,
                container_pid: Some(pid),
                container_starttime: xsim_runtime::jetsam::read_proc_start_ticks(pid),
                cgroup_freeze_path: Some(freeze_file),
                standby: false,
                socket_dir: sock_dir,
                session_dir: layout.session_dir,
            },
        )
        .unwrap();
    }

    fn test_ctx(root: &Path) -> SimctlContext {
        let state_dir = root.join("state");
        let apple_store = root.join("apple");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&apple_store).unwrap();
        SimctlContext {
            paths: XsimPaths {
                apple_store,
                runtimes_dir: root.join("runtimes"),
                state_dir,
            },
            engine: ContainerEngine::Podman,
            env_vars: BTreeMap::from([
                ("PATH".to_owned(), String::new()),
                ("XSIM_LLVM_BIN_DIR".to_owned(), String::new()),
                (
                    "XSIM_PREPARE_RUNTIME_PY".to_owned(),
                    root.join("missing.py").display().to_string(),
                ),
            ]),
            stdin_bytes: None,
        }
    }

    #[test]
    fn pinned_image_is_refused_on_another_architecture() {
        let mut pin = OciImagePin::parse_toml(PINNED_OCI_TOML).unwrap();
        "linux/amd64".clone_into(&mut pin.platform);
        assert_eq!(check_pinned_platform(&pin, AbiHostArch::X86_64), Ok(()));
        let err = check_pinned_platform(&pin, AbiHostArch::Aarch64).unwrap_err();
        assert!(err.contains("linux/amd64 only"), "{err}");
        assert!(err.contains("needs linux/arm64"), "{err}");
        assert!(err.contains("XSIM_OCI_IMAGE"), "{err}");
    }

    #[test]
    fn a_wrong_number_of_days_deletes_nothing_and_matches_read_as_on_a_mac() {
        let root = fresh_dir("days");
        let src = root.join("prepared-src");
        seed_prepared_src(&src, &root.join("coresim"));
        let ctx = test_ctx(&root);
        let run = |args: &[&str]| execute_simctl(&parse_simctl_args(&vecs(args)).unwrap(), &ctx);
        let added = run(&["runtime", "add", &src.display().to_string()]);
        assert_eq!(added.exit_code, EXIT_OK, "{}", added.stderr);
        for days in ["0", "abc", "-1"] {
            let refused = run(&["runtime", "delete", "--notUsedSinceDays", days]);
            let answer = (refused.exit_code, refused.stderr);
            assert_eq!(answer, (1, format!("Invalid days: {days}\n")));
        }
        assert!(ctx.paths.runtimes_dir.join("ios/26.5").exists());
        assert_eq!(
            run(&["runtime", "match", "list"]).stdout,
            concat!(
                "== Evaluation Results ==\niphoneos26.5:\n    SDK Version: 26.5\n    SDK Build: (null)\n",
                "    Platform: com.apple.platform.iphoneos\n    Chosen Runtime: 23F77\n",
                "        User Override: (null)\n        Preferred: (null)\n        Default: 23F77\n\n",
            )
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_dry_run_names_the_runtime_and_keeps_it() {
        let root = fresh_dir("dry-run");
        let src = root.join("prepared-src");
        seed_prepared_src(&src, &root.join("coresim"));
        let ctx = test_ctx(&root);
        let run = |args: &[&str]| execute_simctl(&parse_simctl_args(&vecs(args)).unwrap(), &ctx);
        let added = run(&["runtime", "add", &src.display().to_string()]);
        assert_eq!(added.exit_code, EXIT_OK, "{}", added.stderr);
        let planned = run(&["runtime", "delete", "--dry-run", "26.5"]);
        assert!(planned.stdout.contains("iOS-26-5"), "{}", planned.stderr);

        // Apple's commands know a runtime by its UUID.
        let images: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&run(&["runtime", "list", "-j"]).stdout).unwrap();
        let (uuid, image) = images.first_key_value().unwrap();
        assert_eq!(image["identifier"], uuid.as_str());
        assert_eq!(image["supportedArchitectures"][0], "x86_64");
        let size = image["sizeBytes"].as_u64().unwrap();
        assert!(size > 0);
        assert_eq!(
            run(&["runtime", "list"]).stdout,
            format!(
                "== Disk Images ==\n-- iOS --\niOS 26.5 (23F77) - {uuid} (Ready)\n\nTotal Disk Images: 1 ({})\n",
                short_size(size)
            )
        );
        let by_uuid = run(&["runtime", "delete", "--dry-run", uuid]);
        assert_eq!(by_uuid.stdout, planned.stdout);
        assert_eq!(
            run(&["runtime", "delete", "all", "-k", "-n"]).stdout,
            planned.stdout
        );

        // It was prepared a moment ago, so it is not old.
        let old = run(&["runtime", "delete", "-n", "--notUsedSinceDays", "1"]);
        assert_eq!(
            (old.exit_code, old.stderr.as_str()),
            (2, "No matching images found to delete\n")
        );
        let missing = "No runtime disk images or bundles found matching 'x'. Try 'runtime list'.\n";
        let unknown = run(&["runtime", "verify", "x"]);
        assert_eq!((unknown.exit_code, unknown.stderr.as_str()), (2, missing));
        let unknown = run(&["runtime", "delete", "x"]);
        assert_eq!(unknown.stderr, format!("{missing}{}", old.stderr));

        // The runtime of this test has no iOS in it.
        let damaged = run(&["runtime", "verify", uuid]);
        assert_eq!(damaged.exit_code, 1);
        assert!(damaged.stderr.contains("found none"), "{}", damaged.stderr);
        let services = ctx
            .paths
            .runtimes_dir
            .join("ios/26.5/RuntimeRoot/System/Library/CoreServices");
        fs::create_dir_all(&services).unwrap();
        let version = plist::Value::Dictionary(
            [(
                "ProductBuildVersion".to_owned(),
                plist::Value::String("23F77".to_owned()),
            )]
            .into_iter()
            .collect(),
        );
        version
            .to_file_xml(services.join("SystemVersion.plist"))
            .unwrap();
        let whole = run(&["runtime", "verify", uuid]);
        assert_eq!(whole, SimctlOutcome::ok_text(String::new()));

        // The JSON goes to a file, and nothing to standard output.
        let file = root.join("match.json");
        let option = format!("--json-output={}", file.display());
        let matches = run(&["runtime", "match", "list", &option]);
        assert_eq!(matches, SimctlOutcome::ok_text(String::new()));
        let matches: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(matches["iphoneos26.5"]["chosenRuntimeBuild"], "23F77");
        assert!(ctx.paths.runtimes_dir.join("ios/26.5").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_match_names_the_installed_sdk_of_the_same_version() {
        let root = fresh_dir("match-sdk");
        let sdks = "Developer/Platforms/iPhoneOS.platform/Developer/SDKs";
        let sdk = root.join(".swiftpm/swift-sdks/darwin.artifactbundle");
        let sdk = sdk.join(sdks).join("iPhoneOS26.5.sdk");
        let services = sdk.join("System/Library/CoreServices");
        fs::create_dir_all(&services).unwrap();
        let home = BTreeMap::from([("HOME".to_owned(), root.display().to_string())]);
        // An SDK that doesn't say what it is isn't named.
        assert_eq!(find_ios_sdk(&home, "26.5"), None);
        let keys = [
            ("ProductBuildVersion", "23F81a"),
            ("ProductVersion", "26.5.1"),
        ];
        let keys: BTreeMap<_, _> = keys.into_iter().collect();
        plist::to_file_xml(services.join("SystemVersion.plist"), &keys).unwrap();
        let found = find_ios_sdk(&home, "26.5").unwrap();
        assert_eq!(found, find_ios_sdk(&home, "26.5.2").unwrap());
        assert_eq!(
            (found.build.as_str(), found.version.as_str()),
            ("23F81a", "26.5.1")
        );
        assert_eq!(found.directory, sdk);
        for other in ["26.4", "27.0", "26", ""] {
            assert_eq!(find_ios_sdk(&home, other), None, "{other}");
        }
        assert_eq!(find_ios_sdk(&BTreeMap::new(), "26.5"), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_runtime_is_deleted_by_one_choice_only() {
        let refused = |args: &[&str]| {
            let args = [&["runtime"], args].concat();
            parse_simctl_args(&vecs(&args))
                .unwrap_err()
                .outcome()
                .exit_code
        };
        for args in [
            &["delete"][..],
            &["delete", "-n"],
            &["delete", "a", "b"],
            &["delete", "all", "-d", "3"],
            &["delete", "-d"],
            &["delete", "a", "--json-output=/tmp/x"],
            &["verify"],
            &["match"],
            &["match", "set"],
        ] {
            assert_eq!(refused(args), 117, "{args:?}");
        }
        assert_eq!(
            parse_simctl_args(&vecs(&["runtime", "delete", "-d", "30", "--keep-asset"])).unwrap(),
            SimctlCommand::Runtime {
                action: RuntimeAction::Delete {
                    choice: RuntimeChoice::UnusedForDays("30".to_owned()),
                    dry_run: false,
                }
            }
        );
    }

    #[test]
    fn adding_a_runtime_succeeds_when_the_first_start_fails_and_leaves_no_device() {
        for (case, setting) in [
            ("first-start", None),
            ("no-auto", Some("XSIM_DISABLE_AUTO_TEMPLATE")),
            ("no-golden", Some("XSIM_DISABLE_GOLDEN_TEMPLATE")),
        ] {
            let root = fresh_dir(case);
            let src = root.join("prepared-src");
            seed_prepared_src(&src, &root.join("coresim"));
            // The empty PATH of this context has no container engine, so the device cannot start.
            let mut ctx = test_ctx(&root);
            if let Some(name) = setting {
                ctx.env_vars.insert(name.to_owned(), "1".to_owned());
            }
            let command = vecs(&["runtime", "add", &src.display().to_string()]);
            let added = execute_simctl(&parse_simctl_args(&command).unwrap(), &ctx);
            assert_eq!(added.exit_code, EXIT_OK, "{}", added.stderr);
            let tried = setting.is_none();
            for text in [
                "Starting one iPhone",
                "The runtime is ready, but this start failed",
            ] {
                assert_eq!(
                    added.stderr.contains(text),
                    tried,
                    "{case}: {}",
                    added.stderr
                );
            }
            let set = crate::store::load_device_set(&ctx.paths).unwrap();
            assert_eq!(set.devices, Vec::new(), "{case}");
            fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn a_runtime_stays_in_use_after_its_simulator_is_deleted() {
        let root = fresh_dir("used");
        let src = root.join("prepared-src");
        seed_prepared_src(&src, &root.join("coresim"));
        let ctx = test_ctx(&root);
        let run = |args: &[&str]| execute_simctl(&parse_simctl_args(&vecs(args)).unwrap(), &ctx);
        let added = run(&["runtime", "add", &src.display().to_string()]);
        assert_eq!(added.exit_code, EXIT_OK, "{}", added.stderr);
        let used = || {
            let listed = run(&["list", "runtimes", "--json"]).stdout;
            let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
            listed["runtimes"][0]["lastUsage"].to_string()
        };
        assert_eq!(used(), "{}");
        let runtime = "com.apple.CoreSimulator.SimRuntime.iOS-26-5";
        crate::store::note_runtime_used(&ctx.paths, runtime, 86_400).unwrap();
        crate::store::note_runtime_used(&ctx.paths, "another", 1).unwrap();
        assert!(used().contains("1970-01-02T00:00:00Z"), "{}", used());

        // The files are new, but the last use counts.
        let old = run(&["runtime", "delete", "-d", "30", "--dry-run"]);
        assert!(old.stdout.contains("Would delete"), "{}", old.stdout);
        crate::store::note_runtime_used(&ctx.paths, runtime, now_epoch_secs()).unwrap();
        let recent = run(&["runtime", "delete", "-d", "30", "--dry-run"]);
        assert_eq!(recent.stdout, "");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn runtime_add_list_and_delete_roundtrip_with_active_device_guard() {
        let root = fresh_dir("roundtrip");
        let src = root.join("prepared-src");
        let cs = root.join("coresim");
        seed_prepared_src(&src, &cs);
        let ctx = test_ctx(&root);

        let dmg = root.join("iOS.dmg");
        fs::write(&dmg, b"dmg").unwrap();
        let dmg_cmd =
            parse_simctl_args(&vecs(&["runtime", "add", &dmg.display().to_string()])).unwrap();
        let dmg_out = execute_simctl(&dmg_cmd, &ctx);
        assert_ne!(dmg_out.exit_code, 0);
        assert!(
            dmg_out.stderr.contains("--catalog-dir"),
            "{}",
            dmg_out.stderr
        );
        assert!(!ctx.paths.runtimes_dir.exists());

        let add_cmd =
            parse_simctl_args(&vecs(&["runtime", "add", &src.display().to_string()])).unwrap();
        let add_out = execute_simctl(&add_cmd, &ctx);
        assert_eq!(add_out.exit_code, EXIT_OK, "{}", add_out.stderr);
        assert_eq!(
            add_out.stdout.trim(),
            "com.apple.CoreSimulator.SimRuntime.iOS-26-5"
        );
        assert!(add_out.stderr.contains("[3/3]"));
        assert!(
            ctx.paths
                .runtimes_dir
                .join("ios/26.5/prepared-manifest.json")
                .is_file()
        );

        let rt_list = execute_simctl(
            &parse_simctl_args(&vecs(&["runtime", "list", "--json"])).unwrap(),
            &ctx,
        );
        assert_eq!(rt_list.exit_code, EXIT_OK);
        assert!(
            rt_list.stdout.contains(
                "\"runtimeIdentifier\" : \"com.apple.CoreSimulator.SimRuntime.iOS-26-5\""
            )
        );

        let udid = "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA";
        seed_live_device_for_runtime(&ctx, &root, udid);
        let del_cmd = parse_simctl_args(&vecs(&["runtime", "delete", "26.5"])).unwrap();
        let blocked = execute_simctl(&del_cmd, &ctx);
        assert_eq!(blocked.exit_code, EXIT_INVALID_STATE, "{}", blocked.stderr);
        assert!(ctx.paths.runtimes_dir.join("ios/26.5").exists());
        let refresh = |image: &str| refresh_outdated_runtimes(&ctx, image, &mut |_| {});
        assert!(refresh("new").unwrap_err().contains("in use"));
        let same = "ghcr.io/stackflip/xsim-runtime@sha256:00";
        assert_eq!(refresh(same), Ok(Vec::new()));
        // Copied runtime files need a new shared cache, also with the same image.
        let receipt = ctx
            .paths
            .runtimes_dir
            .join("ios/26.5/prepared-manifest.json");
        let text = fs::read_to_string(&receipt).unwrap();
        let mut manifest: serde_json::Value = serde_json::from_str(&text).unwrap();
        manifest["dyld_cache"] = serde_json::json!({
            "path": "/tmp/dyld",
            "verified_against_runtime": { "checked": { "/": { "inode": 0, "mtime": 0 } } }
        });
        fs::write(&receipt, manifest.to_string()).unwrap();
        assert!(refresh(same).unwrap_err().contains("in use"));

        let layout = device_layout(&ctx.paths, udid);
        assert!(fs::remove_file(&layout.session_json).is_ok());
        let deleted = execute_simctl(&del_cmd, &ctx);
        assert_eq!(deleted.exit_code, EXIT_OK, "{}", deleted.stderr);
        assert!(!ctx.paths.runtimes_dir.join("ios/26.5").exists());
        assert!(fs::remove_dir_all(&root).is_ok());
    }
}
