//! Prepare the data of a started device once, right after a runtime was added.
//!
//! The first start of an empty device takes about 50 seconds, because iOS registers all its own apps one after
//! another. A device that begins with the data of a started one is ready after about 14 seconds.

use xsim_runtime::DiscoveredRuntime;

use crate::DeleteTarget;
use crate::execute::{
    SimctlContext, SimctlOutcome, exec_create, exec_delete, exec_prewarm, exec_shutdown,
};
use crate::template::{flag_enabled, has_template_for_new_device};

/// The device exists only during the preparation. Its name tells what it is for in `simctl list`.
const DEVICE_NAME: &str = "xsim first start";

fn is_needed(ctx: &SimctlContext, runtime: &DiscoveredRuntime) -> bool {
    !flag_enabled(&ctx.env_vars, "XSIM_DISABLE_GOLDEN_TEMPLATE")
        && !flag_enabled(&ctx.env_vars, "XSIM_DISABLE_AUTO_TEMPLATE")
        && !has_template_for_new_device(&ctx.paths, runtime, ctx.engine)
}

/// Start one device of the runtime's default model and keep its data for new devices.
///
/// The runtime is usable without this, so a failure is reported as progress and not as an error.
pub(crate) fn prepare(
    ctx: &SimctlContext,
    runtime: &DiscoveredRuntime,
    on_progress: &mut dyn FnMut(&str),
) {
    if !is_needed(ctx, runtime) {
        return;
    }
    on_progress(&format!(
        "Starting one {} now, so that new simulators start faster (about a minute)",
        runtime.device_type_name
    ));
    if let Err(err) = start_once(ctx, runtime) {
        on_progress(&format!(
            "The runtime is ready, but this start failed. The first start of a new simulator takes longer: {err}"
        ));
    }
}

fn start_once(ctx: &SimctlContext, runtime: &DiscoveredRuntime) -> Result<(), String> {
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
    let stopped = started.and_then(|_| checked(exec_shutdown(ctx, &udid, false)));
    let deleted = checked(exec_delete(ctx, &DeleteTarget::Device(udid)));
    stopped?;
    deleted?;
    if has_template_for_new_device(&ctx.paths, runtime, ctx.engine) {
        Ok(())
    } else {
        Err("its data was not kept".to_owned())
    }
}

fn checked(outcome: SimctlOutcome) -> Result<String, String> {
    if outcome.exit_code == 0 {
        Ok(outcome.stdout)
    } else {
        Err(outcome.stderr.trim().to_owned())
    }
}
