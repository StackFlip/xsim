//! Prepare the data of a started device once, right after a runtime was added.
//!
//! The first start of an empty device takes about 50 seconds, because iOS registers all its own apps one after
//! another. A device that begins with the data of a started one is ready after about 14 seconds.
//!
//! ARM64 programs on an `x86_64` computer also record during this start which system code they use. That code is
//! then translated once for all programs.

use std::thread::sleep;
use std::time::Duration;

use xsim_runtime::{CacheTranslations, DiscoveredRuntime, TranslateInput};

use crate::DeleteTarget;
use crate::execute::{
    SimctlContext, SimctlOutcome, exec_bootstatus, exec_create, exec_delete, exec_prewarm,
    exec_shutdown,
};
use crate::launch::{LaunchOptions, exec_launch};
use crate::template::{flag_enabled, has_template_for_new_device};

/// The device exists only during the preparation. Its name tells what it is for in `simctl list`.
const DEVICE_NAME: &str = "xsim first start";

/// Apps that together use most of the system code that other apps need. Each runs for a moment while it is recorded.
const RECORDED_APPS: &[&str] = &["com.apple.Preferences", "com.apple.mobilesafari"];
const RECORDED_APP_TIME: Duration = Duration::from_secs(15);

/// Start one device of the runtime's default model and keep its data for new devices.
///
/// The runtime is usable without this, so a failure is reported as progress and not as an error.
pub(crate) fn prepare(
    ctx: &SimctlContext,
    runtime: &DiscoveredRuntime,
    on_progress: &mut dyn FnMut(&str),
) {
    let translations = CacheTranslations::of(runtime);
    let is_off = |name| flag_enabled(&ctx.env_vars, name);
    if !is_off("XSIM_DISABLE_GOLDEN_TEMPLATE") && !is_off("XSIM_DISABLE_AUTO_TEMPLATE") {
        let record = translations.as_ref().filter(|t| t.need_recording());
        start(ctx, runtime, record, on_progress);
    }
    if let Some(translations) = translations {
        translate(ctx, runtime, &translations, on_progress);
    }
}

fn start(
    ctx: &SimctlContext,
    runtime: &DiscoveredRuntime,
    record: Option<&CacheTranslations>,
    on_progress: &mut dyn FnMut(&str),
) {
    let has_data = || has_template_for_new_device(&ctx.paths, runtime, ctx.engine);
    if has_data() && record.is_none() {
        return;
    }
    on_progress(&format!(
        "Starting one {} now, so that new simulators start faster (about a minute)",
        runtime.device_type_name
    ));
    if let Some(Err(err)) = record.map(CacheTranslations::start_recording) {
        on_progress(&err);
    }
    let started = start_once(ctx, runtime, record.is_some());
    let kept = started.and_then(|()| {
        has_data()
            .then_some(())
            .ok_or_else(|| "its data was not kept".to_owned())
    });
    if let Err(err) = kept {
        on_progress(&format!(
            "The runtime is ready, but this start failed. The first start of a new simulator takes longer: {err}"
        ));
    }
}

fn start_once(
    ctx: &SimctlContext,
    runtime: &DiscoveredRuntime,
    record: bool,
) -> Result<(), String> {
    let created = exec_create(
        ctx,
        DEVICE_NAME,
        &runtime.device_type_identifier,
        Some(&runtime.runtime_identifier),
        true,
        None,
    );
    let udid = checked(created)?.trim().to_owned();
    let started = checked(exec_prewarm(ctx, &udid));
    // A failed start already ended the device, and shutting it down again reports that it is not running.
    let stopped = started.and_then(|_| {
        if record {
            use_apps(ctx, &udid);
        }
        checked(exec_shutdown(ctx, &udid, false))
    });
    let deleted = checked(exec_delete(ctx, &DeleteTarget::Devices(vec![udid])));
    stopped?;
    deleted?;
    Ok(())
}

/// The recording is useful without an app that does not start.
fn use_apps(ctx: &SimctlContext, udid: &str) {
    if checked(exec_bootstatus(ctx, udid, true, false)).is_err() {
        return;
    }
    for app in RECORDED_APPS {
        let launched = exec_launch(ctx, udid, app, &[], &LaunchOptions::default(), false);
        if checked(launched).is_ok() {
            sleep(RECORDED_APP_TIME);
        }
    }
}

fn translate(
    ctx: &SimctlContext,
    runtime: &DiscoveredRuntime,
    translations: &CacheTranslations,
    on_progress: &mut dyn FnMut(&str),
) {
    let input = TranslateInput {
        engine: ctx.engine,
        image: &runtime.manifest.image,
        env_vars: &ctx.env_vars,
    };
    if let Err(err) = translations.translate(&input, on_progress) {
        on_progress(&format!(
            "The runtime is ready, but its libraries were not translated in advance. Programs start slower: {err}"
        ));
    }
}

fn checked(outcome: SimctlOutcome) -> Result<String, String> {
    if outcome.exit_code == 0 {
        Ok(outcome.stdout)
    } else {
        Err(outcome.stderr.trim().to_owned())
    }
}
