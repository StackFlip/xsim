//! The log of the opened app, copied to a file that the agent can search.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use super::agent::{Agent, AgentError, AgentResult, Command, set};

/// A log file. The copying ends when `running` is dropped, or with the lease.
#[derive(Debug)]
pub(super) struct AppLog {
    path: PathBuf,
    app: String,
    running: Option<Arc<()>>,
}

impl AppLog {
    /// Only the copying itself holds a weak reference.
    fn copying(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| Arc::weak_count(running) > 0)
    }
}

impl Agent<'_> {
    pub(super) fn logs(&mut self, command: &Command) -> AgentResult {
        match command.arg(0).unwrap_or("path") {
            "path" => Ok(self.log_state()),
            "start" => {
                self.start_log()?;
                Ok(self.log_state_with("started"))
            }
            "stop" => {
                if let Some(log) = &mut self.state.log {
                    log.running = None;
                }
                Ok(self.log_state_with("stopped"))
            }
            "clear" => {
                if let Some(log) = &self.state.log {
                    create(&log.path)?;
                }
                if command.flag("restart") {
                    self.start_log()?;
                    let mut reply = self.log_state_with("cleared");
                    set(&mut reply, "restarted", json!(true));
                    return Ok(reply);
                }
                Ok(self.log_state_with("cleared"))
            }
            "mark" => {
                let text = command.positionals.get(1..).unwrap_or_default().join(" ");
                let text = if text.is_empty() { "marker" } else { &text };
                let log = self.state.log.as_ref().ok_or_else(|| {
                    AgentError::invalid("There is no log yet. Run logs start first.")
                })?;
                append(&log.path)
                    .and_then(|mut file| writeln!(file, "[mark] {}", text.replace('\n', " ")))
                    .map_err(|e| format!("write {}: {e}", log.path.display()))?;
                Ok(self.log_state_with("marked"))
            }
            "doctor" => {
                let mut reply = self.log_state();
                let note = match (&self.state.app, &self.state.log) {
                    (None, _) => "No app is open. Run open <app> before logs start.",
                    (_, Some(log)) if log.copying() => {
                        "The log is being copied. An app without output leaves the file empty."
                    }
                    _ => "The log is not being copied. Run logs start.",
                };
                set(&mut reply, "notes", json!([note]));
                Ok(reply)
            }
            _ => Err(AgentError::invalid(
                "logs takes path, start, stop, clear, mark or doctor",
            )),
        }
    }

    fn start_log(&mut self) -> Result<(), AgentError> {
        let app = self
            .state
            .app
            .clone()
            .ok_or_else(|| AgentError::invalid("Open the app first, then run logs start"))?;
        if let Some(log) = &self.state.log
            && log.app == app
            && log.copying()
        {
            return Ok(());
        }
        let apps = self.host.apps(self.udid())?;
        let process = apps
            .into_iter()
            .find(|found| found.bundle_id == app)
            .map(|found| found.executable)
            .ok_or_else(|| format!("{app} is not installed any more"))?;
        let path = self.host.folder().join(format!("{}.log", self.udid()));
        create(&path)?;
        let file = append(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let running = Arc::new(());
        // Two copies must not write to one file.
        self.state.log = None;
        let (copy, lease) = (Arc::downgrade(&running), Arc::downgrade(self.lease));
        let wanted = move || {
            let leased = lease
                .upgrade()
                .is_some_and(|lease| lease.active(Instant::now()));
            leased && copy.strong_count() > 0
        };
        self.host
            .copy_log(self.udid(), &process, file, Box::new(wanted))?;
        self.state.log = Some(AppLog {
            path,
            app,
            running: Some(running),
        });
        Ok(())
    }

    fn log_state_with(&self, done: &str) -> Value {
        let mut reply = self.log_state();
        set(&mut reply, done, json!(true));
        reply
    }

    fn log_state(&self) -> Value {
        let Some(log) = &self.state.log else {
            return json!({"path": Value::Null, "active": false, "state": "inactive",
                "hint": "Run logs start, use the app, and then search the file."});
        };
        let active = log.copying();
        let size = fs::metadata(&log.path).map_or(0, |meta| meta.len());
        json!({"path": log.path, "active": active, "sizeBytes": size, "backend": "ios-simulator",
            "state": if active { "active" } else { "inactive" },
            "notes": ["The file is on the computer that runs xsim gateway."]})
    }
}

/// Start with an empty file. A copy that is running goes on at its new end.
fn create(path: &Path) -> Result<(), AgentError> {
    let make = || {
        path.parent().map_or(Ok(()), fs::create_dir_all)?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
    };
    make()
        .map(drop)
        .map_err(|e| format!("create {}: {e}", path.display()).into())
}

fn append(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().append(true).open(path)
}
