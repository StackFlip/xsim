//! `simctl spawn --standalone`: runs a program on a device that is shut down.
//!
//! The container starts iOS's `launchd_sim` and its basic services, but no `SpringBoard`
//! and no helpers on this computer. The device stays "Shutdown", and the container ends with the
//! program.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use xsim_runtime::DiscoveredRuntime;
use xsim_runtime::host_check::current_host_arch;

use crate::execute::SimctlContext;
use crate::session::{self, short_udid_slug};
use crate::store::{DeviceLayout, FileLock, SessionRecord, StoredDevice, device_layout};

/// The guest waits on this file's lock to notice that `simctl` is gone, however it ended.
const LOCK_FILE: &str = "programs.lock";
const READY_FILE: &str = "programs-ready";
/// Programs for one device run one after the other, as in a test suite that starts many.
const BUSY_TIMEOUT: Duration = Duration::from_secs(300);
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(20);
const STOP_SECS: &str = "3";

/// A running container without a user interface. It ends when this value is dropped.
pub(crate) struct Standalone {
    pub(crate) record: SessionRecord,
    lock_path: PathBuf,
    _lock: File,
    _device: FileLock,
}

impl Drop for Standalone {
    fn drop(&mut self) {
        let SessionRecord {
            engine,
            container_name,
            session_dir,
            ..
        } = &self.record;
        session::rollback_container_best_effort(engine, container_name, STOP_SECS);
        for path in [&self.lock_path, &session_dir.join("spawn-env.json")] {
            drop(fs::remove_file(path));
        }
    }
}

impl Standalone {
    pub(crate) fn start(
        ctx: &SimctlContext,
        runtime: &DiscoveredRuntime,
        device: &StoredDevice,
    ) -> Result<Self, String> {
        let layout = device_layout(&ctx.paths, &device.udid);
        let guard = wait_for_device(&layout)?;
        let mut env = ctx.env_vars.clone();
        env.insert("XSIM_BOOT_PROFILE".to_owned(), "programs".to_owned());
        let image = session::resolve_detached_image(runtime, &env);
        session::check_boot_host(runtime, &image, current_host_arch())?;
        session::check_boot_catalog(&runtime.prepared_dir)?;
        // A Mac says nothing here. Only a download is worth a line.
        let mut quiet = |_: &str| {};
        crate::template::seed_first_boot(&ctx.paths, runtime, ctx.engine, &layout, &env)?;
        crate::ownership::take_over(&layout, ctx.engine, &mut quiet)?;
        let ready = layout.session_dir.join(READY_FILE);
        drop(fs::remove_file(&ready));
        let lock_path = layout.session_dir.join(LOCK_FILE);
        let lock = hold(&lock_path).map_err(|e| format!("lock `{}`: {e}", lock_path.display()))?;
        let record = launch(ctx, runtime, device, &layout, &env, &image)?;
        let started = Self {
            record,
            lock_path,
            _lock: lock,
            _device: guard,
        };
        started.wait_until_ready(&ready).map_err(|why| {
            let logs = layout.session_dir.join("logs");
            format!("{why}. Its logs are in {}", logs.display())
        })?;
        Ok(started)
    }

    fn wait_until_ready(&self, ready: &Path) -> Result<(), String> {
        let (start, mut checked) = (Instant::now(), Instant::now());
        while !ready.exists() {
            if start.elapsed() > READY_TIMEOUT {
                return Err(format!(
                    "iOS's launchd did not start within {READY_TIMEOUT:?}"
                ));
            }
            if checked.elapsed() > Duration::from_secs(1) {
                let SessionRecord {
                    engine,
                    container_name,
                    ..
                } = &self.record;
                if !session::container_is_running(engine, container_name) {
                    return Err("iOS's launchd ended while it started".to_owned());
                }
                checked = Instant::now();
            }
            thread::sleep(POLL);
        }
        Ok(())
    }
}

fn hold(path: &Path) -> io::Result<File> {
    let file = File::create(path)?;
    file.lock()?;
    Ok(file)
}

fn wait_for_device(layout: &DeviceLayout) -> Result<FileLock, String> {
    fs::create_dir_all(&layout.device_dir)
        .map_err(|e| format!("create `{}`: {e}", layout.device_dir.display()))?;
    let start = Instant::now();
    loop {
        if let Some(guard) = crate::template::try_device_lock(layout)? {
            return Ok(guard);
        }
        if start.elapsed() > BUSY_TIMEOUT {
            return Err(format!("the device was busy for {BUSY_TIMEOUT:?}"));
        }
        thread::sleep(POLL);
    }
}

fn launch(
    ctx: &SimctlContext,
    runtime: &DiscoveredRuntime,
    device: &StoredDevice,
    layout: &DeviceLayout,
    env: &BTreeMap<String, String>,
    image: &str,
) -> Result<SessionRecord, String> {
    let udid = &device.udid;
    let mut report = |message: &str| drop(writeln!(io::stderr(), "{message}"));
    let options = session::boot_options(runtime, ctx.engine, env, None, &mut report)?;
    let script = session::prepare_boot_script(layout, false, ctx.engine)?;
    let socket_dir = session::resolve_socket_dir(&ctx.paths, env, udid);
    session::prepare_socket_dir(&socket_dir)?;
    let session_id = format!("simctl-{}", short_udid_slug(udid));
    let (prog, mut argv) = session::build_detached_run_argv_with_options(
        layout,
        runtime,
        udid,
        &session_id,
        &socket_dir,
        &script,
        ctx.engine,
        env,
        options,
    )?;
    remove_after_end(&mut argv);
    let out = session::run_with_image_retry(ctx.engine, image, env, &mut report, || {
        session::launch_detached_container(prog, &argv, layout, env)
    })?;
    if !out.status.success() {
        let reason = String::from_utf8_lossy(&out.stderr);
        return Err(format!("`{prog} run` failed: {}", reason.trim()));
    }
    Ok(SessionRecord {
        udid: udid.clone(),
        engine: ctx.engine.as_str().to_owned(),
        container_name: format!("xsim-{session_id}"),
        gpud_pid: None,
        serve_pid: None,
        serve_starttime: None,
        power_pid: None,
        container_pid: None,
        container_starttime: None,
        cgroup_freeze_path: None,
        standby: false,
        socket_dir,
        session_dir: layout.session_dir.clone(),
    })
}

/// After Ctrl-C nobody is left to remove the container.
fn remove_after_end(argv: &mut Vec<String>) {
    if let Some(run) = argv.iter().position(|arg| arg == "run") {
        argv.insert(run + 1, "--rm".to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_container_removes_itself() {
        let mut argv = ["run", "-d", "image", "run"].map(str::to_owned).to_vec();
        remove_after_end(&mut argv);
        assert_eq!(argv, ["run", "--rm", "-d", "image", "run"]);
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated test directory")]
    fn the_lock_ends_with_its_holder() {
        let root = std::env::temp_dir().join(crate::store::generate_uuid_v4_upper().unwrap());
        fs::create_dir_all(&root).unwrap();
        let path = root.join(LOCK_FILE);
        let held = hold(&path).unwrap();
        let guest = File::open(&path).unwrap();
        assert!(matches!(
            guest.try_lock_shared(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(held);
        guest.try_lock_shared().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
