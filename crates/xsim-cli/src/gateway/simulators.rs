//! The simulators of this host, as the gateway offers and drives them.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use xsim_runtime::ContainerEngine;
use xsim_simctl::apple_json::Slashes;
use xsim_simctl::execute::{SimctlContext, execute_simctl, prepare_app};
use xsim_simctl::launch::LaunchOptions;
use xsim_simctl::session::{remove_dir_tree, unix_http_request};
use xsim_simctl::store::{load_session_record, read_bundle_plist};
use xsim_simctl::{ListFilter, SimctlCommand, parse_simctl_args};

const CONTAINER_METADATA: &str = ".com.apple.mobile_container_manager.metadata.plist";
const CONTAINER_FOLDERS: [&str; 5] = [
    "Documents",
    "Library/Caches",
    "Library/Preferences",
    "SystemData",
    "tmp",
];
const IOS_RUNTIME: &str = "SimRuntime.iOS-";
/// The first accessibility snapshot after a boot loads the accessibility bundles of every app.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
/// How soon the reading of a log ends once nobody wants it.
const LOG_CHECK_INTERVAL: Duration = Duration::from_millis(200);
/// Viewers receive a keep-alive this often, so a slower write means that they are gone.
const VIDEO_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// One simulator that a client can lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Simulator {
    pub udid: String,
    /// The simulator's name. Clients choose by it, and equal names form one pool.
    pub model: String,
    pub version: String,
    pub tablet: bool,
    pub booted: bool,
}

/// An installed app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct App {
    pub bundle_id: String,
    pub name: String,
    pub user_installed: bool,
    /// The name of its program, which marks its lines in the log.
    pub executable: String,
}

/// What to install.
#[derive(Debug, Clone, Copy)]
pub(super) struct Install<'a> {
    /// A file or a web address.
    pub source: &'a str,
    /// The name or bundle ID that the app has to have.
    pub wanted: Option<&'a str>,
    /// Remove the installed app and its data first.
    pub replace: bool,
}

/// Whether somebody still wants a log. It is asked again and again.
pub(super) type Wanted = Box<dyn Fn() -> bool + Send>;

/// What the gateway needs from the host. Tests replace it.
pub(super) trait Simulators: Send + Sync {
    /// Available iOS simulators, booted or not.
    fn list(&self) -> Result<Vec<Simulator>, String>;
    /// Boot a simulator unless it runs, and wait for its home screen.
    fn boot(&self, udid: &str) -> Result<(), String>;
    fn apps(&self, udid: &str) -> Result<Vec<App>, String>;
    fn launch(&self, udid: &str, bundle_id: &str, relaunch: bool) -> Result<(), String>;
    fn terminate(&self, udid: &str, bundle_id: &str) -> Result<(), String>;
    fn open_url(&self, udid: &str, url: &str) -> Result<(), String>;
    /// Install an app and return it.
    fn install(&self, udid: &str, install: &Install<'_>) -> Result<App, String>;
    /// End an app and delete what it stored.
    fn clear_app_data(&self, udid: &str, bundle_id: &str) -> Result<(), String>;
    /// Run `simctl` with these arguments and this standard input, and return what it prints.
    fn simctl(&self, args: &[&str], input: Option<&str>) -> Result<String, String>;
    /// Append the new log lines of a program to `file` until `wanted` says no, and drop `wanted`
    /// when that ends.
    fn copy_log(&self, udid: &str, process: &str, file: File, wanted: Wanted)
    -> Result<(), String>;
    /// Where the gateway keeps its own files.
    fn folder(&self) -> PathBuf;
    /// `GET` from the simulator's display server, or `POST` when there is a body.
    fn request(&self, udid: &str, path: &str, body: Option<&[u8]>) -> Result<Vec<u8>, String>;
    fn frames(&self, _udid: &str) -> Option<PathBuf> {
        None
    }
    /// Start an HTTP request for H.264 video and return the raw connection.
    fn video(&self, udid: &str) -> Result<UnixStream, String>;
}

/// The real simulators, driven through `simctl` and their display servers.
#[derive(Debug)]
pub(super) struct HostSimulators(pub SimctlContext);

#[derive(Deserialize)]
struct DeviceList {
    devices: BTreeMap<String, Vec<ListedDevice>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedDevice {
    udid: String,
    name: String,
    state: String,
    #[serde(default)]
    device_type_identifier: String,
}

#[derive(Deserialize)]
struct ListedApp {
    #[serde(rename = "ApplicationType")]
    kind: String,
    #[serde(rename = "CFBundleIdentifier")]
    bundle_id: String,
    #[serde(rename = "CFBundleDisplayName")]
    name: String,
    #[serde(rename = "CFBundleExecutable", default)]
    executable: String,
}

impl HostSimulators {
    fn execute(&self, command: &SimctlCommand) -> Result<String, String> {
        execute(&self.0, command)
    }

    fn socket(&self, udid: &str) -> Result<PathBuf, String> {
        load_session_record(&self.0.paths, udid)?
            .map(|record| record.socket_dir.join("serve.sock"))
            .ok_or_else(|| "the simulator is not running".to_owned())
    }
}

fn execute(ctx: &SimctlContext, command: &SimctlCommand) -> Result<String, String> {
    let outcome = execute_simctl(command, ctx);
    if outcome.exit_code == 0 {
        return Ok(outcome.stdout);
    }
    let detail = [outcome.stderr.trim(), outcome.stdout.trim()]
        .into_iter()
        .find(|text| !text.is_empty())
        .map_or_else(
            || format!("simctl exited with {}", outcome.exit_code),
            str::to_owned,
        );
    Err(detail)
}

/// Whether `wanted` is the bundle ID or the name of the app.
fn is_called(app: &App, wanted: &str) -> bool {
    app.bundle_id == wanted || app.name.eq_ignore_ascii_case(wanted)
}

/// Read the app in a folder that is ready to install.
fn read_app(folder: &Path) -> Result<App, String> {
    let (bundle_id, executable) = read_bundle_plist(folder)?;
    let name = folder.file_stem().unwrap_or_default().to_string_lossy();
    Ok(App {
        bundle_id,
        name: name.into_owned(),
        user_installed: true,
        executable,
    })
}

fn parse_devices(json: &str) -> Result<Vec<Simulator>, String> {
    let list: DeviceList =
        serde_json::from_str(json).map_err(|e| format!("unreadable device list: {e}"))?;
    let mut simulators = Vec::new();
    for (runtime, devices) in list.devices {
        let Some((_, version)) = runtime.split_once(IOS_RUNTIME) else {
            continue;
        };
        let version = version.replace('-', ".");
        simulators.extend(devices.into_iter().map(|device| Simulator {
            udid: device.udid,
            model: device.name,
            version: version.clone(),
            tablet: device.device_type_identifier.contains(".iPad-"),
            booted: device.state == "Booted",
        }));
    }
    Ok(simulators)
}

fn parse_apps(json: &str) -> Result<Vec<App>, String> {
    let apps: BTreeMap<String, ListedApp> =
        serde_json::from_str(json).map_err(|e| format!("unreadable app list: {e}"))?;
    Ok(apps
        .into_values()
        .map(|app| App {
            bundle_id: app.bundle_id,
            name: app.name,
            user_installed: app.kind == "User",
            executable: app.executable,
        })
        .collect())
}

impl Simulators for HostSimulators {
    fn list(&self) -> Result<Vec<Simulator>, String> {
        parse_devices(&self.execute(&SimctlCommand::List {
            filter: ListFilter::Devices,
            search: None,
            available_only: true,
            json: Some(Slashes::Plain),
            verbose: false,
        })?)
    }

    fn boot(&self, udid: &str) -> Result<(), String> {
        self.execute(&SimctlCommand::BootStatus {
            device: udid.to_owned(),
            boot_if_needed: true,
        })
        .map(drop)
    }

    fn apps(&self, udid: &str) -> Result<Vec<App>, String> {
        parse_apps(&self.execute(&SimctlCommand::ListApps {
            device: udid.to_owned(),
            json: true,
        })?)
    }

    fn launch(&self, udid: &str, bundle_id: &str, relaunch: bool) -> Result<(), String> {
        self.execute(&SimctlCommand::Launch {
            device: udid.to_owned(),
            bundle_id: bundle_id.to_owned(),
            args: Vec::new(),
            options: LaunchOptions {
                terminate_running: relaunch,
                ..LaunchOptions::default()
            },
        })
        .map(drop)
    }

    fn terminate(&self, udid: &str, bundle_id: &str) -> Result<(), String> {
        self.execute(&SimctlCommand::Terminate {
            device: udid.to_owned(),
            bundle_id: bundle_id.to_owned(),
        })
        .map(drop)
    }

    fn open_url(&self, udid: &str, url: &str) -> Result<(), String> {
        self.execute(&SimctlCommand::OpenUrl {
            device: udid.to_owned(),
            url: url.to_owned(),
        })
        .map(drop)
    }

    fn install(&self, udid: &str, install: &Install<'_>) -> Result<App, String> {
        let prepared = prepare_app(&self.0, udid, Path::new(install.source))?;
        let mut app = read_app(prepared.app_path())?;
        let known = |app: &App| {
            let mut installed = self.apps(udid)?.into_iter();
            Ok::<_, String>(installed.find(|old| old.bundle_id == app.bundle_id))
        };
        if let Some(wanted) = install.wanted
            && !is_called(&app, wanted)
            && !known(&app)?.is_some_and(|old| is_called(&old, wanted))
        {
            return Err(format!("the file holds {}, not {wanted}", app.bundle_id));
        }
        if install.replace && known(&app)?.is_some() {
            self.execute(&SimctlCommand::Uninstall {
                device: udid.to_owned(),
                bundle_id: app.bundle_id.clone(),
            })?;
        }
        self.execute(&SimctlCommand::Install {
            device: udid.to_owned(),
            app_path: prepared.app_path().to_owned(),
        })?;
        if let Some(installed) = known(&app)? {
            app = installed;
        }
        Ok(app)
    }

    fn clear_app_data(&self, udid: &str, bundle_id: &str) -> Result<(), String> {
        let folder = self.simctl(&["get_app_container", udid, bundle_id, "data"], None)?;
        // An app that does not run is fine.
        drop(self.terminate(udid, bundle_id));
        // iOS keeps preferences in memory, and would write them back. It is fine if there are none.
        drop(self.simctl(&["spawn", udid, "defaults", "delete", bundle_id], None));
        empty_container(Path::new(folder.trim()), self.0.engine)
    }

    fn simctl(&self, args: &[&str], input: Option<&str>) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        let command = parse_simctl_args(&args).map_err(|e| e.to_string())?;
        let ctx = SimctlContext {
            stdin_bytes: input.map(|text| text.as_bytes().to_vec()),
            ..self.0.clone()
        };
        execute(&ctx, &command)
    }

    fn copy_log(
        &self,
        udid: &str,
        process: &str,
        mut file: File,
        wanted: Wanted,
    ) -> Result<(), String> {
        if process.is_empty() || process.contains(['"', '\\']) {
            return Err(format!(
                "no log can be read for a program called {process:?}"
            ));
        }
        let filter = format!("process == \"{process}\"");
        let mut stream = Command::new("/proc/self/exe")
            .args(["simctl", "spawn", udid, "log", "stream"])
            .args([
                "--style",
                "compact",
                "--level",
                "info",
                "--predicate",
                &filter,
            ])
            .env_clear()
            .envs(&self.0.env_vars)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("start reading the log: {e}"))?;
        let lines = stream.stdout.take();
        // It ends together with the stream. A stream that outlives the gateway loses its reader.
        thread::spawn(move || lines.map(|mut lines| io::copy(&mut lines, &mut file)));
        thread::spawn(move || {
            while wanted() && matches!(stream.try_wait(), Ok(None)) {
                thread::sleep(LOG_CHECK_INTERVAL);
            }
            drop(stream.kill());
            drop(stream.wait());
        });
        Ok(())
    }

    fn folder(&self) -> PathBuf {
        self.0.paths.state_dir.join("gateway")
    }

    fn request(&self, udid: &str, path: &str, body: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let socket = self.socket(udid)?;
        let method = if body.is_some() { "POST" } else { "GET" };
        let body = body.unwrap_or_default();
        let (status, reply) = unix_http_request(&socket, method, path, body, REQUEST_TIMEOUT)?;
        if status == 200 {
            return Ok(reply);
        }
        let detail = serde_json::from_slice::<serde_json::Value>(&reply)
            .ok()
            .and_then(|json| json.get("error")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("HTTP {status}"));
        Err(detail)
    }

    fn frames(&self, udid: &str) -> Option<PathBuf> {
        Some(self.socket(udid).ok()?.with_file_name("frames.shm"))
    }
    fn video(&self, udid: &str) -> Result<UnixStream, String> {
        let connect = || {
            let mut stream = UnixStream::connect(self.socket(udid)?).map_err(|e| e.to_string())?;
            stream
                .set_write_timeout(Some(VIDEO_WRITE_TIMEOUT))
                .and_then(|()| {
                    stream.write_all(
                        b"GET /stream.xsf0?codec=h264&fps=60 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                })
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(stream)
        };
        connect().map_err(|e| format!("the simulator's display is unavailable: {e}"))
    }
}

/// Delete everything in the data folder of an app, and leave it as after an installation.
fn empty_container(folder: &Path, engine: ContainerEngine) -> Result<(), String> {
    let failed = |e: io::Error| format!("clear {}: {e}", folder.display());
    for entry in std::fs::read_dir(folder).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        if entry.file_name() == CONTAINER_METADATA {
            continue;
        }
        if entry.file_type().map_err(failed)?.is_dir() {
            remove_dir_tree(&entry.path(), engine)?;
        } else {
            std::fs::remove_file(entry.path()).map_err(failed)?;
        }
    }
    for name in CONTAINER_FOLDERS {
        std::fs::create_dir_all(folder.join(name)).map_err(failed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ios_simulators_are_offered_with_their_version_and_class() {
        let json = r#"{"devices":{
            "com.apple.CoreSimulator.SimRuntime.iOS-26-5":[
              {"udid":"A","name":"iPhone 17","state":"Booted","isAvailable":true,
               "deviceTypeIdentifier":"com.apple.CoreSimulator.SimDeviceType.iPhone-17"},
              {"udid":"B","name":"Test iPad","state":"Shutdown","isAvailable":true,
               "deviceTypeIdentifier":"com.apple.CoreSimulator.SimDeviceType.iPad-Pro-11-inch"}],
            "com.apple.CoreSimulator.SimRuntime.watchOS-26-5":[
              {"udid":"C","name":"Watch","state":"Booted","isAvailable":true}]}}"#;
        let found = parse_devices(json).unwrap();
        let summary: Vec<_> = found
            .iter()
            .map(|s| (&*s.udid, &*s.version, s.tablet, s.booted))
            .collect();
        assert_eq!(
            summary,
            [("A", "26.5", false, true), ("B", "26.5", true, false)]
        );
        assert!(parse_devices("[]").is_err());
    }

    #[test]
    fn apps_keep_their_origin() {
        let json = r#"{"com.x":{"ApplicationType":"User","CFBundleIdentifier":"com.x",
            "CFBundleDisplayName":"X","Bundle":"file:///x"},
            "com.apple.Maps":{"ApplicationType":"System","CFBundleIdentifier":"com.apple.Maps",
            "CFBundleDisplayName":"Maps"}}"#;
        let apps = parse_apps(json).unwrap();
        let summary: Vec<_> = apps
            .iter()
            .map(|a| (&*a.bundle_id, a.user_installed))
            .collect();
        assert_eq!(summary, [("com.apple.Maps", false), ("com.x", true)]);
    }
}
