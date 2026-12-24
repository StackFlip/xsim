//! The simulators of this host, as the gateway offers and drives them.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use xsim_simctl::execute::{SimctlContext, execute_simctl};
use xsim_simctl::launch::LaunchOptions;
use xsim_simctl::session::unix_http_request;
use xsim_simctl::store::load_session_record;
use xsim_simctl::{ListFilter, SimctlCommand};

const IOS_RUNTIME: &str = "SimRuntime.iOS-";
/// The first accessibility snapshot after a boot loads the accessibility bundles of every app.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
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
}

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
    /// `GET` from the simulator's display server, or `POST` when there is a body.
    fn request(&self, udid: &str, path: &str, body: Option<&[u8]>) -> Result<Vec<u8>, String>;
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
}

impl HostSimulators {
    fn simctl(&self, command: &SimctlCommand) -> Result<String, String> {
        let outcome = execute_simctl(command, &self.0);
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

    fn socket(&self, udid: &str) -> Result<PathBuf, String> {
        load_session_record(&self.0.paths, udid)?
            .map(|record| record.socket_dir.join("serve.sock"))
            .ok_or_else(|| "the simulator is not running".to_owned())
    }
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
        })
        .collect())
}

impl Simulators for HostSimulators {
    fn list(&self) -> Result<Vec<Simulator>, String> {
        parse_devices(&self.simctl(&SimctlCommand::List {
            filter: ListFilter::Devices,
            available_only: true,
            json: true,
        })?)
    }

    fn boot(&self, udid: &str) -> Result<(), String> {
        self.simctl(&SimctlCommand::BootStatus {
            device: udid.to_owned(),
            boot_if_needed: true,
        })
        .map(drop)
    }

    fn apps(&self, udid: &str) -> Result<Vec<App>, String> {
        parse_apps(&self.simctl(&SimctlCommand::ListApps {
            device: udid.to_owned(),
            json: true,
        })?)
    }

    fn launch(&self, udid: &str, bundle_id: &str, relaunch: bool) -> Result<(), String> {
        self.simctl(&SimctlCommand::Launch {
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
        self.simctl(&SimctlCommand::Terminate {
            device: udid.to_owned(),
            bundle_id: bundle_id.to_owned(),
        })
        .map(drop)
    }

    fn open_url(&self, udid: &str, url: &str) -> Result<(), String> {
        self.simctl(&SimctlCommand::OpenUrl {
            device: udid.to_owned(),
            url: url.to_owned(),
        })
        .map(drop)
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
