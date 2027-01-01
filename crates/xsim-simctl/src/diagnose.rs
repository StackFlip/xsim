//! `simctl diagnose`: collects logs and facts about simulators in one archive for a bug report.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;

use crate::apple_json::Slashes;
use crate::execute::{
    LoadedState, SimctlContext, SimctlOutcome, execute_simctl, load_reconciled_state,
};
use crate::store::{DeviceLayout, StoredDevice, device_layout, resolve_device};
use crate::{ListFilter, SimctlCommand, SimctlParseError, parse_simctl_args};

/// Of a longer file, only the end goes into the archive.
const MAX_FILE_BYTES: u64 = 64 << 20;
const PRIVACY: &str = "The logs can contain names of apps, web addresses and paths on this computer. Look at them before you share them.";
/// Settings that change how a simulator runs. Others can be secret, such as `XSIM_SERVE_AUTH_TOKEN`.
const SETTINGS: [&str; 12] = [
    "XSIM_ALLOW_HOST_PORTS",
    "XSIM_CI_PROFILE",
    "XSIM_CONTAINER_CPUS",
    "XSIM_CONTAINER_MEMORY",
    "XSIM_CONTAINER_MEMORY_BYTES",
    "XSIM_CONTAINER_MEMORY_MB",
    "XSIM_CONTAINER_NETWORK",
    "XSIM_DISPLAY_SCALE",
    "XSIM_ENGINE",
    "XSIM_GPU_BACKEND",
    "XSIM_OCI_IMAGE",
    "XSIM_REFRESH_CENTIHZ",
];
/// Files of one device outside its log folders.
const DEVICE_FILES: [&str; 3] = [
    "session/boot-phases.json",
    "session/dserver.log",
    "session.json",
];
/// Answers of `simctl` about all simulators, with the file names of a Mac's report.
const ANSWERS: [(&str, &[&str]); 3] = [
    ("simctl_list.log", &["list"]),
    ("simctl_runtime_list.log", &["runtime", "list"]),
    (
        "simctl_runtime_match_list.log",
        &["runtime", "match", "list"],
    ),
];
/// A simulator that hangs must not stop the report about it.
const ANSWER_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiagnoseOptions {
    /// A folder for the result, or the path of the result itself.
    pub output: Option<PathBuf>,
    pub no_archive: bool,
    /// Also devices that are not booted.
    pub all_logs: bool,
    /// The files of apps too.
    pub data_container: bool,
    /// Only these devices.
    pub devices: Vec<String>,
}

pub(crate) fn parse_diagnose(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut options = DiagnoseOptions::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (name, joined) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (arg.as_str(), None),
        };
        match (name, &joined) {
            // No file manager at the end, and no time limit: there never is one.
            ("-b" | "-X", None) => {}
            ("--no-archive", None) => options.no_archive = true,
            ("--all-logs", None) => options.all_logs = true,
            ("--timeout", Some(limit)) if limit.parse::<f64>().is_ok_and(|limit| limit >= 0.0) => {}
            ("--data-container" | "--data-containers", None) => options.data_container = true,
            ("--output" | "--udid", _) => {
                let value = joined
                    .or_else(|| iter.next().cloned())
                    .filter(|value| !value.is_empty())
                    .ok_or(SimctlParseError::MissingArg {
                        subcommand: "diagnose",
                        arg: "option-value",
                    })?;
                if name == "--udid" {
                    options.devices.push(value);
                } else {
                    options.output = Some(value.into());
                }
            }
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "diagnose",
                    flag: arg.clone(),
                });
            }
        }
    }
    Ok(SimctlCommand::Diagnose(options))
}

pub(crate) fn exec_diagnose(ctx: &SimctlContext, options: &DiagnoseOptions) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(state) => state,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let devices = match chosen_devices(&state, options) {
        Ok(devices) => devices,
        Err((code, err)) => return SimctlOutcome::err(code, err),
    };
    let result = collect(ctx, options, &devices);
    match result {
        Ok((path, skipped)) => {
            let mut outcome = SimctlOutcome::ok_text(format!("{}\n", path.display()));
            outcome.stderr = match skipped {
                0 => format!("{PRIVACY}\n"),
                _ => format!("{PRIVACY}\n{skipped} files could not be read; see skipped.txt\n"),
            };
            outcome
        }
        Err(err) => SimctlOutcome::err(1, format!("simctl diagnose: {err}")),
    }
}

/// The named devices, or the booted ones. When none is booted, the start may be what failed: all.
fn chosen_devices<'a>(
    state: &'a LoadedState,
    options: &DiagnoseOptions,
) -> Result<Vec<(&'a StoredDevice, bool)>, (i32, String)> {
    let all = || {
        let booted = state.booted_flags.iter().copied();
        state.set.devices.iter().zip(booted)
    };
    if !options.devices.is_empty() {
        let mut chosen = Vec::with_capacity(options.devices.len());
        for selector in &options.devices {
            let named = resolve_device(&state.set.devices, &state.booted_flags, selector)?;
            chosen.extend(all().filter(|(device, _)| device.udid == named.udid));
        }
        return Ok(chosen);
    }
    let only_booted = !options.all_logs && state.booted_flags.contains(&true);
    Ok(all()
        .filter(|(_, booted)| *booted || !only_booted)
        .collect())
}

fn collect(
    ctx: &SimctlContext,
    options: &DiagnoseOptions,
    devices: &[(&StoredDevice, bool)],
) -> io::Result<(PathBuf, usize)> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    let name = format!("simctl_diagnose_{seconds}");
    let mut report = Report::create(options, &name)?;
    let list = SimctlCommand::List {
        filter: ListFilter::All,
        search: None,
        available_only: false,
        json: Some(Slashes::Escaped),
        verbose: false,
    };
    report.add("list.json", execute_simctl(&list, ctx).stdout.as_bytes())?;
    report.add("host.txt", host_facts(ctx).as_bytes())?;
    for (name, args) in ANSWERS {
        report.add(name, answer(ctx, args).as_bytes())?;
    }
    for (device, booted) in devices {
        let (udid, layout) = (&device.udid, device_layout(&ctx.paths, &device.udid));
        if *booted {
            let state = answer(ctx, &["spawn", udid, "launchctl", "print", "system"]);
            report.add(&format!("{udid}/launchd_state.log"), state.as_bytes())?;
            let ports = answer(ctx, &["io", udid, "enumerate"]);
            report.add(&format!("{udid}/io_enumerate.log"), ports.as_bytes())?;
        }
        add_device(&mut report, &layout, udid, options.data_container)?;
    }
    report.finish()
}

/// What `simctl` prints, errors too. They are part of what happened.
fn answer(ctx: &SimctlContext, args: &[&str]) -> String {
    let words: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let command = match parse_simctl_args(&words) {
        Ok(command) => command,
        Err(err) => return format!("{err}\n"),
    };
    let (ctx, (sender, answer)) = (ctx.clone(), mpsc::channel());
    thread::spawn(move || {
        let outcome = execute_simctl(&command, &ctx);
        // Nobody listens when it took too long.
        drop(sender.send(outcome.stdout + &outcome.stderr));
    });
    answer.recv_timeout(ANSWER_LIMIT).unwrap_or_else(|_| {
        let limit = ANSWER_LIMIT.as_secs();
        format!("simctl {} gave no answer in {limit} s\n", args.join(" "))
    })
}

fn add_device(
    report: &mut Report,
    layout: &DeviceLayout,
    udid: &str,
    with_data: bool,
) -> io::Result<()> {
    for file in DEVICE_FILES {
        let path = layout.device_dir.join(file);
        if path.exists() {
            report.add_file(&path, &format!("{udid}/{file}"))?;
        }
    }
    report.add_tree(&layout.logs_dir, &format!("{udid}/logs"))?;
    report.add_tree(&layout.host_logs_dir, &format!("{udid}/host-logs"))?;
    if let Ok(audit) = xsim_core::compat_audit::audit_log_dir(&layout.logs_dir) {
        let text = serde_json::to_string_pretty(&audit).map_err(io::Error::other)?;
        report.add(&format!("{udid}/audit.json"), text.as_bytes())?;
    }
    if with_data {
        report.add_tree(&layout.data_dir, &format!("{udid}/data"))?;
    }
    Ok(())
}

/// What a bug report about the host needs. No names of the computer or its user.
fn host_facts(ctx: &SimctlContext) -> String {
    use std::fmt::Write as _;

    let line = |file: &str, key: &str| {
        let text = fs::read_to_string(file).unwrap_or_default();
        text.lines()
            .find(|line| line.starts_with(key))
            .unwrap_or("unknown")
            .to_owned()
    };
    let mut facts = format!(
        "xsim {}\nengine {}\n{}\n{}\n{}\n{}\n",
        env!("CARGO_PKG_VERSION"),
        ctx.engine.binary_name(),
        line("/etc/os-release", "PRETTY_NAME="),
        line("/proc/version", "Linux"),
        line("/proc/cpuinfo", "model name"),
        line("/proc/meminfo", "MemTotal"),
    );
    for key in SETTINGS {
        if let Some(value) = ctx.env_vars.get(key) {
            writeln!(facts, "{key}={value}").unwrap_or_default();
        }
    }
    facts
}

enum Target {
    Folder,
    Archive(Box<tar::Builder<GzEncoder<File>>>),
}

struct Report {
    path: PathBuf,
    name: String,
    target: Target,
    skipped: Vec<String>,
}

impl Report {
    /// Only the user can read the result, because the logs are private.
    fn create(options: &DiagnoseOptions, name: &str) -> io::Result<Self> {
        let file_name = if options.no_archive {
            name.to_owned()
        } else {
            format!("{name}.tar.gz")
        };
        let path = match &options.output {
            Some(path) if !path.is_dir() => path.clone(),
            Some(folder) => folder.join(file_name),
            None => Path::new("/tmp").join(file_name),
        };
        let target = if options.no_archive {
            fs::DirBuilder::new().mode(0o700).create(&path)?;
            Target::Folder
        } else {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|err| {
                    io::Error::new(
                        err.kind(),
                        format!("cannot create `{}`: {err}", path.display()),
                    )
                })?;
            let encoder = GzEncoder::new(file, Compression::default());
            Target::Archive(Box::new(tar::Builder::new(encoder)))
        };
        Ok(Self {
            path,
            name: name.to_owned(),
            target,
            skipped: Vec::new(),
        })
    }

    fn add(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        match &mut self.target {
            Target::Folder => {
                let path = self.path.join(name);
                if let Some(folder) = path.parent() {
                    fs::create_dir_all(folder)?;
                }
                fs::write(path, bytes)
            }
            Target::Archive(archive) => {
                let mut header = tar::Header::new_gnu();
                header.set_size(u64::try_from(bytes.len()).map_err(io::Error::other)?);
                header.set_mode(0o600);
                header.set_entry_type(tar::EntryType::Regular);
                archive.append_data(&mut header, format!("{}/{name}", self.name), bytes)
            }
        }
    }

    fn add_file(&mut self, path: &Path, name: &str) -> io::Result<()> {
        match read_end(path) {
            Ok(bytes) => self.add(name, &bytes),
            Err(err) => {
                self.skipped.push(format!("{name}: {err}"));
                Ok(())
            }
        }
    }

    /// Adds the regular files below `folder`. Follows no links, because an app can make them.
    fn add_tree(&mut self, folder: &Path, name: &str) -> io::Result<()> {
        let mut open = vec![(folder.to_path_buf(), name.to_owned())];
        while let Some((folder, name)) = open.pop() {
            let entries = match fs::read_dir(&folder) {
                Ok(entries) => entries,
                Err(err) => {
                    self.skipped.push(format!("{name}: {err}"));
                    continue;
                }
            };
            for entry in entries.flatten() {
                let name = format!("{name}/{}", entry.file_name().to_string_lossy());
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => open.push((entry.path(), name)),
                    Ok(kind) if kind.is_file() => self.add_file(&entry.path(), &name)?,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<(PathBuf, usize)> {
        let skipped = self.skipped.len();
        if skipped > 0 {
            let text = self.skipped.join("\n") + "\n";
            self.add("skipped.txt", text.as_bytes())?;
        }
        if let Target::Archive(archive) = self.target {
            archive.into_inner()?.finish()?;
        }
        Ok((self.path, skipped))
    }
}

fn read_end(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(MAX_FILE_BYTES)))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn parse(args: &[&str]) -> Result<SimctlCommand, SimctlParseError> {
        parse_diagnose(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn options_are_checked() {
        assert_eq!(
            parse(&[
                "-b",
                "--no-archive",
                "--output=/a=b",
                "--udid=X",
                "--udid",
                "Y"
            ]),
            Ok(SimctlCommand::Diagnose(DiagnoseOptions {
                output: Some("/a=b".into()),
                no_archive: true,
                devices: vec!["X".to_owned(), "Y".to_owned()],
                ..DiagnoseOptions::default()
            }))
        );
        for bad in [
            "--output=",
            "--output",
            "--all-logs=1",
            "-x",
            "booted",
            "--udid=",
        ] {
            assert!(parse(&[bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_report_has_the_answers_of_simctl() {
        let dir = PathBuf::from(format!(
            "/tmp/xsim-diagnose-answers-{}",
            crate::dev_ops::nonce_tag()
        ));
        fs::create_dir_all(&dir).unwrap();
        let ctx = SimctlContext {
            paths: xsim_core::env::XsimPaths {
                apple_store: dir.join("apple"),
                runtimes_dir: dir.join("runtimes"),
                state_dir: dir.join("state"),
            },
            engine: xsim_runtime::ContainerEngine::Podman,
            env_vars: BTreeMap::new(),
            stdin_bytes: None,
        };
        let options = DiagnoseOptions {
            output: Some(dir.join("report")),
            no_archive: true,
            ..DiagnoseOptions::default()
        };
        let (path, skipped) = collect(&ctx, &options, &[]).unwrap();
        assert_eq!(skipped, 0);
        let list = fs::read_to_string(path.join("simctl_list.log")).unwrap();
        assert!(list.starts_with("== Device Types =="), "{list}");
        let images = fs::read_to_string(path.join("simctl_runtime_list.log")).unwrap();
        assert!(images.starts_with("== Disk Images =="), "{images}");
        // Empty without a runtime.
        assert!(path.join("simctl_runtime_match_list.log").exists());
        assert!(answer(&ctx, &["frobnicate"]).contains("frobnicate"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn archive_and_folder_hold_the_same_files_and_no_links() {
        let dir = PathBuf::from(format!(
            "/tmp/xsim-diagnose-{}",
            crate::dev_ops::nonce_tag()
        ));
        let logs = dir.join("logs/sub");
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join("a.log"), "one").unwrap();
        fs::write(dir.join("secret"), "secret").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), logs.join("link")).unwrap();
        crate::spawn_input::create_pipe(&logs.join("pipe")).unwrap();
        for no_archive in [false, true] {
            let options = DiagnoseOptions {
                output: Some(dir.clone()),
                no_archive,
                ..DiagnoseOptions::default()
            };
            let mut report = Report::create(&options, "r").unwrap();
            report.add_tree(&dir.join("logs"), "D/logs").unwrap();
            report.add_tree(&dir.join("missing"), "D/missing").unwrap();
            let (path, skipped) = report.finish().unwrap();
            assert_eq!(skipped, 1);
            let mut found = BTreeMap::new();
            if no_archive {
                found.insert(
                    "r/D/logs/sub/a.log".to_owned(),
                    fs::read(path.join("D/logs/sub/a.log")).unwrap(),
                );
                assert!(path.join("skipped.txt").exists());
                assert_eq!(fs::read_dir(path.join("D/logs/sub")).unwrap().count(), 1);
            } else {
                let file = flate2::read::GzDecoder::new(File::open(&path).unwrap());
                for entry in tar::Archive::new(file).entries().unwrap() {
                    let mut entry = entry.unwrap();
                    let mut bytes = Vec::new();
                    entry.read_to_end(&mut bytes).unwrap();
                    found.insert(entry.path().unwrap().display().to_string(), bytes);
                }
                assert!(found.remove("r/skipped.txt").is_some());
                // A second report never replaces the first one.
                assert!(Report::create(&options, "r").is_err());
            }
            assert_eq!(
                found,
                BTreeMap::from([("r/D/logs/sub/a.log".to_owned(), b"one".to_vec())])
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
