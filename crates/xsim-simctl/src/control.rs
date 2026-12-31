//! Which agent controls a simulator, so that two agents do not work on the same one without knowing.
//!
//! An agent takes control with its first change, and loses it when its process ends, when it made no change for
//! a while, or when another agent takes over explicitly. The records are for agents only: they never refuse a
//! person's own `simctl` commands, clicks or typing.

use std::fs;
use std::path::PathBuf;
use std::process;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use xsim_core::env::XsimPaths;
use xsim_runtime::jetsam::read_proc_start_ticks;
use xsim_runtime::supervisor::{now_unix_ms, read_json_file, write_json_atomic};

use crate::a11y::A11yAction;
use crate::device_cmds::DeviceCommand;
use crate::execute::{SimctlContext, resolve_device_and_session};
use crate::gdb_stub::DebugServerAction;
use crate::net_mock::NetAction;
use crate::parse_dev::UiAction;
use crate::pbsync::HOST;
use crate::snapshot::SnapshotAction;
use crate::store::{FileLock, generate_uuid_v4_upper, lock_file};
use crate::web_inspector::WebInspectorAction;
use crate::xctest::XctestAction;
use crate::{
    DeleteTarget, EraseTarget, LocationAction, SimctlCommand, StatusBarAction, TemplateAction,
};

/// How long an agent keeps a simulator after its last change.
pub const IDLE_LIMIT: Duration = Duration::from_mins(5);
const MAX_LABEL_CHARS: usize = 40;

/// The simulators that a command changes.
#[derive(Debug, PartialEq, Eq)]
pub enum Changed<'a> {
    None,
    /// Selectors: a UDID, a name or `booted`.
    Devices(Vec<&'a str>),
    All,
}

/// The simulators that `command` changes. Looking at one, also with a screenshot or a recording, changes nothing.
#[must_use]
pub fn changed_by(command: &SimctlCommand) -> Changed<'_> {
    use SimctlCommand as C;
    match command {
        C::Delete {
            target: DeleteTarget::All,
        }
        | C::Erase {
            target: EraseTarget::All,
        }
        | C::Device(DeviceCommand::LogVerbose { device: None, .. }) => Changed::All,
        C::Shutdown { devices, .. }
        | C::Delete {
            target: DeleteTarget::Devices(devices),
        }
        | C::Erase {
            target: EraseTarget::Devices(devices),
        } => Changed::Devices(devices.iter().map(String::as_str).collect()),
        C::XcTest {
            action:
                XctestAction::Run {
                    device_or_pool,
                    dry_run: false,
                    ..
                },
        } => Changed::Devices(device_or_pool.split(',').map(str::trim).collect()),
        C::Pair {
            watch_device,
            phone_device,
        } => Changed::Devices(vec![watch_device, phone_device]),
        C::PbSync { destination, .. } => match destination.as_str() {
            HOST => Changed::None,
            device => Changed::Devices(vec![device]),
        },
        _ => changed_device(command)
            .or_else(|| changed_by_action(command))
            .map_or(Changed::None, |device| Changed::Devices(vec![device])),
    }
}

/// The simulator of a command that always changes one.
fn changed_device(command: &SimctlCommand) -> Option<&str> {
    use SimctlCommand as C;
    match command {
        C::Location {
            action: LocationAction::List,
            ..
        }
        | C::StatusBar {
            action: StatusBarAction::List,
            ..
        } => None,
        C::Boot { device, .. }
        | C::Prewarm { device }
        | C::Standby { device }
        | C::Preset { device, .. }
        | C::Spawn { device, .. }
        | C::Launch { device, .. }
        | C::Terminate { device, .. }
        | C::Install { device, .. }
        | C::Uninstall { device, .. }
        | C::AddFile { device, .. }
        | C::AddMedia { device, .. }
        | C::OpenUrl { device, .. }
        | C::PbCopy { device }
        | C::Biometric { device, .. }
        | C::StatusBar { device, .. }
        | C::Location { device, .. }
        | C::Push { device, .. }
        | C::Privacy { device, .. }
        | C::Rename { device, .. }
        | C::Keychain { device, .. }
        | C::Device(
            DeviceCommand::Upgrade { device, .. }
            | DeviceCommand::NotifyPost { device, .. }
            | DeviceCommand::ICloudSync { device }
            | DeviceCommand::InstallAppData { device, .. }
            | DeviceCommand::LogVerbose {
                device: Some(device),
                ..
            },
        ) => Some(device),
        _ => None,
    }
}

/// The simulator of a command that changes it only with some of its actions.
fn changed_by_action(command: &SimctlCommand) -> Option<&str> {
    use SimctlCommand as C;
    match command {
        C::BootStatus {
            device,
            boot_if_needed: true,
        }
        | C::Template {
            action: TemplateAction::Capture { device },
        }
        | C::Snapshot {
            action: SnapshotAction::Save { device, .. } | SnapshotAction::Restore { device, .. },
            ..
        }
        | C::WebInspector {
            action:
                WebInspectorAction::Eval { device, .. } | WebInspectorAction::Navigate { device, .. },
        }
        | C::Net {
            action:
                NetAction::RuleAdd { device, .. }
                | NetAction::RuleClear { device, .. }
                | NetAction::Capture { device, .. }
                | NetAction::Simulate { device, .. },
        }
        | C::DebugServer {
            action: DebugServerAction::Serve { device, .. },
        } => Some(device),
        C::A11y {
            action: A11yAction::Tap(tap),
        } => Some(tap.device()),
        C::Ui { device, action } => {
            let is_query = matches!(
                action,
                UiAction::Appearance(None)
                    | UiAction::ContentSize(None)
                    | UiAction::IncreaseContrast(None)
                    | UiAction::Locale(None)
            );
            (!is_query).then_some(device)
        }
        _ => None,
    }
}

/// The UDID of the simulator that `selector` means. `None` when there is none, which the command itself reports.
#[must_use]
pub fn find_udid(ctx: &SimctlContext, selector: &str) -> Option<String> {
    let found = resolve_device_and_session(ctx, selector).ok()?;
    Some(found.0.udid)
}

/// One agent: a program that is connected to us.
#[derive(Debug)]
pub struct Agent {
    id: String,
    label: String,
    pid: u32,
    start_ticks: u64,
}

impl Agent {
    /// An agent that ends with this process. Other agents see `label`.
    ///
    /// # Errors
    /// Returns an error when the system gives no random number or no start time of this process.
    pub fn new(label: &str) -> Result<Self, String> {
        let pid = process::id();
        let mut agent = Self {
            id: generate_uuid_v4_upper()?,
            label: String::new(),
            pid,
            start_ticks: read_proc_start_ticks(pid).ok_or("cannot read our own start time")?,
        };
        agent.set_label(label);
        Ok(agent)
    }

    /// Take the name that a client gives itself, which can be anything.
    pub fn set_label(&mut self, label: &str) {
        let clean = label.chars().filter(|c| !c.is_control());
        self.label = clean.take(MAX_LABEL_CHARS).collect();
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    agent: String,
    label: String,
    pid: u32,
    start_ticks: u64,
    used_ms: u64,
    /// `None` while a command runs.
    until_ms: Option<u64>,
}

impl Record {
    fn is_free(&self, now: u64) -> bool {
        self.until_ms.is_some_and(|until| now >= until)
            || read_proc_start_ticks(self.pid) != Some(self.start_ticks)
    }

    fn user(&self, now: u64) -> User {
        User {
            label: self.label.clone(),
            idle: Duration::from_millis(now.saturating_sub(self.used_ms)),
            free_in: self
                .until_ms
                .map(|until| Duration::from_millis(until.saturating_sub(now))),
        }
    }
}

/// The agent that controls a simulator, as others see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub label: String,
    /// Time since its last change.
    pub idle: Duration,
    /// When it loses control without another change. `None` while its command runs.
    pub free_in: Option<Duration>,
}

/// Why an agent did not get control.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    InUse(User),
    Failed(String),
}

/// The records of who controls what, in the state folder of this user.
#[derive(Debug, Clone)]
pub struct Controls(PathBuf);

impl Controls {
    #[must_use]
    pub fn new(paths: &XsimPaths) -> Self {
        Self(paths.state_dir.join("control"))
    }

    /// Give `agent` control of a simulator, or keep it there. It ends after `limit` without another call. Without
    /// a limit it lasts until the next call or the end of the process.
    ///
    /// # Errors
    /// Refuses while another agent has control, unless `take_over` is set. Also fails when the records cannot be
    /// read or written.
    pub fn claim(
        &self,
        udid: &str,
        agent: &Agent,
        limit: Option<Duration>,
        take_over: bool,
    ) -> Result<(), Refusal> {
        let _lock = self.lock().map_err(Refusal::Failed)?;
        let now = now_unix_ms();
        if !take_over
            && let Some(record) = self.record(udid, now)
            && record.agent != agent.id
        {
            return Err(Refusal::InUse(record.user(now)));
        }
        let limit = limit.map(|limit| u64::try_from(limit.as_millis()).unwrap_or(u64::MAX));
        let record = Record {
            agent: agent.id.clone(),
            label: agent.label.clone(),
            pid: agent.pid,
            start_ticks: agent.start_ticks,
            used_ms: now,
            until_ms: limit.map(|limit| now.saturating_add(limit)),
        };
        write_json_atomic(&self.file(udid), &record).map_err(Refusal::Failed)
    }

    /// Give control back. Does nothing when `agent` does not have it.
    pub fn release(&self, udid: &str, agent: &Agent) {
        if self.has(udid, agent)
            && let Ok(_lock) = self.lock()
            && self.has(udid, agent)
        {
            drop(fs::remove_file(self.file(udid)));
        }
    }

    /// Whether `agent` controls the simulator now.
    #[must_use]
    pub fn has(&self, udid: &str, agent: &Agent) -> bool {
        self.record(udid, now_unix_ms())
            .is_some_and(|record| record.agent == agent.id)
    }

    /// Every simulator that an agent controls, with whether that is `agent`. Forgets those that are free.
    #[must_use]
    pub fn all(&self, agent: &Agent) -> Vec<(String, User, bool)> {
        let Ok(files) = fs::read_dir(&self.0) else {
            return Vec::new(); // No agent ever had control.
        };
        let Ok(_lock) = self.lock() else {
            return Vec::new();
        };
        let now = now_unix_ms();
        let mut found = Vec::new();
        for path in files.flatten().map(|entry| entry.path()) {
            let is_record = path.extension().is_some_and(|ext| ext == "json");
            let Some(udid) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if !is_record {
                continue;
            }
            if let Some(record) = self.record(udid, now) {
                let ours = record.agent == agent.id;
                found.push((udid.to_owned(), record.user(now), ours));
            } else {
                drop(fs::remove_file(&path));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    fn file(&self, udid: &str) -> PathBuf {
        self.0.join(format!("{udid}.json"))
    }

    /// A damaged record counts as none.
    fn record(&self, udid: &str, now: u64) -> Option<Record> {
        let record: Record = read_json_file(&self.file(udid)).ok()?;
        (!record.is_free(now)).then_some(record)
    }

    fn lock(&self) -> Result<FileLock, String> {
        fs::create_dir_all(&self.0)
            .map_err(|err| format!("create `{}`: {err}", self.0.display()))?;
        lock_file(&self.0.join(".lock"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_simctl_args;

    struct Folder(Controls);

    impl Folder {
        fn new(tag: &str) -> Self {
            let path = format!("/tmp/xsim-control-{tag}-{}", process::id());
            Self(Controls(PathBuf::from(path)))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0.0));
        }
    }

    #[test]
    fn one_agent_at_a_time_controls_a_simulator() {
        let folder = Folder::new("one");
        let controls = &folder.0;
        let (first, second) = (Agent::new("Codex").unwrap(), Agent::new("Claude").unwrap());
        let limit = Some(IDLE_LIMIT);
        assert_eq!(controls.claim("A", &first, limit, false), Ok(()));
        assert_eq!(controls.claim("A", &first, None, false), Ok(()));
        let Err(Refusal::InUse(user)) = controls.claim("A", &second, limit, false) else {
            panic!("the second agent got a simulator that is in use");
        };
        assert_eq!((user.label.as_str(), user.free_in), ("Codex", None));
        assert_eq!(controls.claim("B", &second, limit, false), Ok(()));

        controls.release("A", &second);
        assert!(controls.has("A", &first));
        controls.release("A", &first);
        assert_eq!(controls.claim("A", &second, limit, false), Ok(()));

        assert_eq!(controls.claim("A", &first, limit, true), Ok(()));
        assert!(!controls.has("A", &second));
        let all = controls.all(&first);
        let all: Vec<_> = all
            .iter()
            .map(|(id, _, ours)| (id.as_str(), *ours))
            .collect();
        assert_eq!(all, [("A", true), ("B", false)]);
    }

    #[test]
    fn an_idle_or_ended_agent_loses_control() {
        let folder = Folder::new("idle");
        let controls = &folder.0;
        let next = Agent::new("next").unwrap();
        let idle = Agent::new("idle").unwrap();
        controls
            .claim("A", &idle, Some(Duration::ZERO), false)
            .unwrap();
        assert!(!controls.has("A", &idle));
        assert_eq!(controls.claim("A", &next, None, false), Ok(()));

        // The process number is in use again, by a program that started at another time.
        let mut ended = Agent::new("ended").unwrap();
        ended.start_ticks += 1;
        controls.claim("B", &ended, None, false).unwrap();
        assert_eq!(controls.all(&next).len(), 1);
        assert!(!controls.file("B").exists());
        assert_eq!(controls.claim("B", &next, None, false), Ok(()));

        fs::write(controls.file("C"), "damaged").unwrap();
        assert_eq!(controls.claim("C", &next, None, false), Ok(()));
    }

    #[test]
    fn a_label_is_short_and_printable() {
        let agent = Agent::new(&format!("a\n\u{1b}[31m{}", "b".repeat(90))).unwrap();
        assert_eq!(agent.label.chars().count(), MAX_LABEL_CHARS);
        assert!(!agent.label.chars().any(char::is_control));
    }

    #[test]
    fn only_changes_need_control() {
        let changed = |args: &str| {
            let args: Vec<_> = args.split(' ').map(str::to_owned).collect();
            let command = parse_simctl_args(&args).unwrap();
            match changed_by(&command) {
                Changed::None => String::new(),
                Changed::All => "ALL".to_owned(),
                Changed::Devices(devices) => devices.join(","),
            }
        };
        for (args, expected) in [
            ("boot A", "A"),
            ("bootstatus A", ""),
            ("bootstatus A -b", "A"),
            ("erase A B", "A,B"),
            ("erase all", "ALL"),
            ("delete all", "ALL"),
            ("delete A", "A"),
            ("delete unavailable", ""),
            ("launch A com.x", "A"),
            ("io A screenshot x.png", ""),
            ("io A recordVideo x.mov", ""),
            ("ui A appearance", ""),
            ("ui A appearance dark", "A"),
            ("location A run Apple", "A"),
            ("location A list", ""),
            ("status_bar A list", ""),
            ("status_bar A clear", "A"),
            ("upgrade A 26.5", "A"),
            ("notify_post A com.example.changed", "A"),
            ("logverbose A enable", "A"),
            ("list devices --json-output=/tmp/list.json", ""),
            ("monitor", ""),
            ("a11y tap A 10,20", "A"),
            ("a11y snapshot A", ""),
            ("pbpaste A", ""),
            ("pbcopy A", "A"),
            ("pbsync A B", "B"),
            ("pbsync A host", ""),
            ("list", ""),
            ("listapps A", ""),
            ("runtime list", ""),
            ("template capture A", "A"),
            ("location A clear", "A"),
        ] {
            assert_eq!(changed(args), expected, "{args}");
        }
    }
}
