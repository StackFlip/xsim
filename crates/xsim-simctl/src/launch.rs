//! `simctl launch`: options, output redirection and the blocking console.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Read as _, Write};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use signal_hook::consts::{
    SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGTSTP, SIGUSR1, SIGUSR2, SIGWINCH,
};
use xsim_runtime::guest_abi::AbiGuestArch;
use xsim_runtime::{ContainerEngine, DiscoveredRuntime, SpawnEnv};

use crate::execute::{
    SimctlContext, SimctlOutcome, appctl_darwin_path, appctl_failure_outcome,
    collect_simctl_child_env, find_device_runtime, parse_appctl_pid, push_fmt,
    resolve_booted_session,
};
use crate::parse_error::wrong_usage;
use crate::session::{now_nanos, spawn_in_device_with_env};
use crate::store::SessionRecord;
use crate::{EXIT_UNSUPPORTED, SimctlCommand, SimctlParseError};

const CONSOLE_POLL: Duration = Duration::from_millis(20);
const COPY_BYTES: usize = 64 * 1024;
/// Where programs in the simulator see the files of the container.
const GUEST_HOST_ROOT: &str = "/Volumes/SystemRoot";
/// How `simctl launch` passes on the output of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Console {
    /// `--console`: the output and the errors stay apart.
    Pipes,
    /// `--console-pty`: both arrive on standard output, as in a terminal.
    Terminal,
}

/// Options of `simctl launch` that come before the device.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaunchOptions {
    /// Print the output of the app and wait until it exits (`--console`, `--console-pty`).
    pub console: Option<Console>,
    /// Host file for the standard output of the app.
    pub stdout: Option<PathBuf>,
    /// Host file for the standard error of the app.
    pub stderr: Option<PathBuf>,
    /// End a running copy of the app first.
    pub terminate_running: bool,
    /// Start the app suspended.
    pub wait_for_debugger: bool,
}

pub(crate) fn parse_launch(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut options = LaunchOptions::default();
    let mut rest = args;
    while let Some((flag, tail)) = rest.split_first() {
        if !flag.starts_with('-') {
            break;
        }
        rest = tail;
        match flag.split_once('=') {
            Some(("--stdout", path)) if !path.is_empty() => options.stdout = Some(path.into()),
            Some(("--stderr", path)) if !path.is_empty() => options.stderr = Some(path.into()),
            // As on a Mac, the app starts in the simulator's own type whatever this says.
            Some(("--arch", arch)) if !arch.is_empty() => {}
            _ => match flag.as_str() {
                "--console" => options.console = Some(Console::Pipes),
                "--console-pty" => options.console = Some(Console::Terminal),
                "--terminate-running-process" => options.terminate_running = true,
                "--wait-for-debugger" => options.wait_for_debugger = true,
                // Apple's help names it, but its `simctl` takes the next word as a value of `-w` and
                // ignores both (Xcode 26.6).
                "-w" => rest = rest.split_first().map_or(rest, |(_, tail)| tail),
                _ if flag.starts_with("-w") => {
                    return Err(SimctlParseError::UnknownFlag {
                        subcommand: "launch",
                        flag: flag.clone(),
                    });
                }
                _ => {
                    return Err(SimctlParseError::NoSuchDevice {
                        subcommand: "launch",
                        name: flag.clone(),
                    });
                }
            },
        }
    }
    let missing = |arg| SimctlParseError::MissingArg {
        subcommand: "launch",
        arg,
    };
    let (device, rest) = rest.split_first().ok_or_else(|| missing("device"))?;
    let (bundle_id, args) = rest.split_first().ok_or_else(|| missing("bundle-id"))?;
    Ok(SimctlCommand::Launch {
        device: device.clone(),
        bundle_id: bundle_id.clone(),
        args: args.to_vec(),
        options,
    })
}

pub(crate) fn exec_launch(
    ctx: &SimctlContext,
    selector: &str,
    bundle_id: &str,
    args: &[String],
    options: &LaunchOptions,
    stream_stdio: bool,
) -> SimctlOutcome {
    if let Some(outcome) = refuse_options(options, bundle_id, stream_stdio) {
        return outcome;
    }
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err(out) => return out,
    };
    let runtime = find_device_runtime(&runtimes, &dev);
    let mut notes = String::new();
    let Some(appctl) = appctl_darwin_path(runtime) else {
        return SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            format!("simctl launch {bundle_id}: in-guest appctl bridge is unavailable"),
        );
    };
    let mut child_env = collect_simctl_child_env(&ctx.env_vars);
    let logs = match AppLogs::prepare(&record, options, &mut child_env, &mut notes) {
        Ok(logs) => logs,
        Err(err) => return SimctlOutcome::err(1, format!("simctl launch {bundle_id}: {err}")),
    };
    if options.terminate_running {
        // It fails when no copy runs, which is what the caller wants anyway.
        let args = ["terminate".to_owned(), bundle_id.to_owned()];
        drop(spawn_in_device_with_env(
            &record,
            &appctl,
            &args,
            &BTreeMap::new(),
        ));
    }
    // iOS starts the app stopped, before its first instruction, and SpringBoard gives it as much time as it needs.
    let verb = if options.wait_for_debugger {
        "open-waiting"
    } else {
        "open"
    };
    let pid = match open_app(&record, &appctl, verb, bundle_id, args, &child_env) {
        Ok(pid) => pid,
        Err(outcome) => return outcome,
    };
    let started = format!("{bundle_id}: {pid}\n");
    if options.console.is_none() {
        return SimctlOutcome::ok_text(started).with_warnings(&notes);
    }
    match logs.follow(&record, &pid.to_string(), &started) {
        Ok(()) => SimctlOutcome::ok_text(String::new()),
        Err(err) => SimctlOutcome::err(1, format!("simctl launch {bundle_id}: {err}")),
    }
}

/// `spawn` can start programs of one processor type, that of the runtime. Like a Mac's `simctl`,
/// this ignores a name it doesn't know.
pub(crate) fn refuse_arch(
    requested: Option<&str>,
    runtime: Option<&DiscoveredRuntime>,
) -> Option<String> {
    let own = runtime
        .map_or(AbiGuestArch::X86_64, |rt| rt.manifest.simulator_arch)
        .as_str();
    let requested = requested.filter(|arch| matches!(*arch, "arm64" | "x86_64"))?;
    (requested != own).then(|| format!("--arch: this simulator runs only {own} programs"))
}

fn refuse_options(
    options: &LaunchOptions,
    bundle_id: &str,
    stream_stdio: bool,
) -> Option<SimctlOutcome> {
    let refuse = |code, reason: &str| {
        Some(SimctlOutcome::err(
            code,
            format!("simctl launch {bundle_id}: {reason}"),
        ))
    };
    if options.console.is_some() && (options.stdout.is_some() || options.stderr.is_some()) {
        return Some(wrong_usage(
            "launch",
            "Cannot combine --console with --stdout or --stderr: Error 117",
        ));
    }
    if options.console.is_some() && !stream_stdio {
        return refuse(EXIT_UNSUPPORTED, "--console works only on the command line");
    }
    None
}

fn open_app(
    record: &SessionRecord,
    appctl: &str,
    verb: &str,
    bundle_id: &str,
    args: &[String],
    child_env: &BTreeMap<String, String>,
) -> Result<u32, SimctlOutcome> {
    let mut spawn_args = vec![verb.to_owned(), bundle_id.to_owned()];
    spawn_args.extend_from_slice(args);
    match spawn_in_device_with_env(record, appctl, &spawn_args, child_env) {
        Ok((0, stdout, stderr)) => parse_appctl_pid(&stdout).ok_or_else(|| {
            SimctlOutcome::err(
                1,
                format!(
                    "simctl launch {bundle_id}: missing guest PID (`{}`) {}",
                    stdout.trim(),
                    stderr.trim()
                ),
            )
        }),
        Ok((code, stdout, stderr)) => Err(appctl_failure_outcome(
            code,
            &format!("launch {bundle_id}"),
            &stdout,
            &stderr,
        )),
        Err(err) => Err(SimctlOutcome::err(1, err)),
    }
}

/// Files in the log folder of the session that the app writes its output to.
///
/// The guest cannot write to other places on the host.
#[derive(Default)]
pub(crate) struct AppLogs {
    pub(crate) stdout: Option<PathBuf>,
    pub(crate) stderr: Option<PathBuf>,
    /// The terminal that writes to `stdout`.
    pub(crate) terminal: Cell<Option<Terminal>>,
}

/// A terminal in the container. Its output goes to a file in the log folder until this is dropped or ended.
pub(crate) struct Terminal(Child);

impl Terminal {
    /// `maker` runs [`TERMINAL`] where the app runs. Also gives the path of the terminal there.
    fn start(maker: &mut Command) -> Result<(Self, String), String> {
        let failed = |err: io::Error| format!("cannot make a terminal for the app: {err}");
        let mut child = maker
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // Ctrl-C must not end it before the app.
            .process_group(0)
            .spawn()
            .map_err(failed)?;
        let mut path = String::new();
        if let Some(stdout) = child.stdout.take() {
            BufReader::new(stdout)
                .read_line(&mut path)
                .map_err(failed)?;
        }
        if !path.starts_with("/dev/") {
            drop(child.stdin.take());
            drop(child.wait());
            return Err("cannot make a terminal for the app".to_owned());
        }
        Ok((Self(child), path.trim_end().to_owned()))
    }

    /// Returns when everything that the app wrote is in the file.
    fn end(mut self) {
        drop(self.0.stdin.take());
        drop(self.0.wait());
    }
}

/// Makes a terminal, prints its path, and appends what arrives there to the file `$1` until standard input closes.
/// The terminal belongs to the owner of that file, as which the app runs.
const TERMINAL: &str = r"
import os, pty, select, sys
log = os.open(sys.argv[1], os.O_WRONLY | os.O_APPEND)
ours, theirs = pty.openpty()
owner = os.fstat(log)
os.chown(theirs, owner.st_uid, owner.st_gid)
os.chmod(theirs, 0o620)
print(os.ttyname(theirs), flush=True)
def copy():
    data = os.read(ours, 65536)
    os.write(log, data)
    return data
while True:
    ready = select.select([ours, 0], [], [])[0]
    if ours in ready:
        copy()
    elif not os.read(0, 64):
        break
os.close(theirs)
# The rest of the output. Without another user of the terminal, its end comes at once as an error.
try:
    while select.select([ours], [], [], 0.2)[0] and copy():
        pass
except OSError:
    pass
";

impl AppLogs {
    fn prepare(
        record: &SessionRecord,
        options: &LaunchOptions,
        child_env: &mut BTreeMap<String, String>,
        notes: &mut String,
    ) -> Result<Self, String> {
        if options.console.is_none() && options.stdout.is_none() && options.stderr.is_none() {
            return Ok(Self::default());
        }
        let spawn_env_path = record.session_dir.join("spawn-env.json");
        let spawn_env: SpawnEnv = fs::read(&spawn_env_path)
            .map_err(|e| e.to_string())
            .and_then(|raw| serde_json::from_slice(&raw).map_err(|e| e.to_string()))
            .map_err(|e| format!("cannot read `{}`: {e}", spawn_env_path.display()))?;
        let nonce = format!("{}-{}", std::process::id(), now_nanos());
        let mut create = |stream: &str, target: Option<&Path>| -> Result<PathBuf, String> {
            let name = format!("launch-{nonce}.{stream}.log");
            let file = record.session_dir.join("logs").join(&name);
            create_log(&file).map_err(|e| format!("cannot create `{}`: {e}", file.display()))?;
            match target.map(|target| (target, publish_log(&file, target))) {
                // As on a Mac, the app starts without a file for its output.
                Some((target, Err(e))) if e.kind() == io::ErrorKind::NotFound => {
                    push_fmt(
                        notes,
                        format_args!("cannot write to `{}`: {e}\n", target.display()),
                    );
                }
                Some((target, Err(e))) => {
                    drop(fs::remove_file(&file));
                    return Err(format!("cannot write to `{}`: {e}", target.display()));
                }
                _ => {}
            }
            child_env.insert(
                format!("SIMCTL_CHILD_XSIM_SPAWN_{}_PATH", stream.to_uppercase()),
                format!("{}/{name}", spawn_env.logs_darwin),
            );
            Ok(file)
        };
        let mut logs = Self::default();
        if options.console.is_some() || options.stdout.is_some() {
            logs.stdout = Some(create("stdout", options.stdout.as_deref())?);
        }
        let one_stream = if options.stderr.is_some() {
            options.stderr == options.stdout
        } else {
            options.console == Some(Console::Terminal)
        };
        if one_stream {
            // Both streams append to one file.
            let shared = child_env
                .get("SIMCTL_CHILD_XSIM_SPAWN_STDOUT_PATH")
                .cloned();
            child_env.extend(
                shared.map(|path| ("SIMCTL_CHILD_XSIM_SPAWN_STDERR_PATH".to_owned(), path)),
            );
        } else if options.console.is_some() || options.stderr.is_some() {
            logs.stderr = Some(create("stderr", options.stderr.as_deref())?);
        }
        if options.console == Some(Console::Terminal) {
            logs.use_terminal(record, &spawn_env.logs_darwin, child_env)?;
        }
        if options.console.is_some() {
            child_env.insert(
                "SIMCTL_CHILD_XSIM_SPAWN_LINE_BUFFERED".to_owned(),
                "1".to_owned(),
            );
        }
        Ok(logs)
    }

    /// Puts a terminal between the app and the file for its output.
    fn use_terminal(
        &self,
        record: &SessionRecord,
        logs_darwin: &str,
        child_env: &mut BTreeMap<String, String>,
    ) -> Result<(), String> {
        let Some(name) = self.stdout.as_deref().and_then(Path::file_name) else {
            return Ok(());
        };
        let folder = logs_darwin
            .strip_prefix(GUEST_HOST_ROOT)
            .unwrap_or(logs_darwin);
        let mut maker = Command::new(&record.engine);
        maker
            .args(["exec", "-i", &record.container_name])
            .args(["python3", "-I", "-B", "-c", TERMINAL])
            .arg(Path::new(folder).join(name));
        let (terminal, path) = Terminal::start(&mut maker)?;
        self.terminal.set(Some(terminal));
        for stream in ["STDOUT", "STDERR"] {
            child_env.insert(
                format!("SIMCTL_CHILD_XSIM_SPAWN_{stream}_PATH"),
                format!("{GUEST_HOST_ROOT}{path}"),
            );
        }
        Ok(())
    }

    /// Copies the output of the app to this process until the app exits.
    fn follow(&self, record: &SessionRecord, pid: &str, started: &str) -> Result<(), String> {
        let engine = ContainerEngine::parse_name(&record.engine).map_err(|e| e.to_string())?;
        let mut watcher = Command::new(engine.as_str());
        watcher
            .args(["exec", "-i", &record.container_name])
            .args(["bash", "-c", WATCH_APP, "watch", pid]);
        let result = self.follow_with(&mut watcher, started);
        for file in [&self.stdout, &self.stderr].into_iter().flatten() {
            drop(fs::remove_file(file));
        }
        result
    }

    /// `watcher` runs [`WATCH_APP`] where the app runs.
    fn follow_with(&self, watcher: &mut Command, started: &str) -> Result<(), String> {
        let signals = Signals::watch().map_err(|e| format!("cannot watch for signals: {e}"))?;
        let mut watcher = watcher
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // The signals of a terminal must reach the app through the pipe, not end the watcher first.
            .process_group(0)
            .spawn()
            .map_err(|e| format!("cannot watch the app: {e}"))?;
        let result = self.copy_until_exit(
            &mut watcher,
            Some(&signals),
            started,
            &mut io::stdout().lock(),
            &mut io::stderr().lock(),
        );
        if result.is_err() {
            // Without a reader of its output, the app ends as well.
            drop(send(&mut watcher, "TERM"));
        }
        drop(watcher.stdin.take());
        drop(watcher.wait());
        result.map_err(|e| format!("cannot copy the output of the app: {e}"))
    }

    pub(crate) fn copy_until_exit(
        &self,
        watcher: &mut Child,
        signals: Option<&Signals>,
        started: &str,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> io::Result<()> {
        out.write_all(started.as_bytes())?;
        out.flush()?;
        let open = |path: &Option<PathBuf>| path.as_ref().map(File::open).transpose();
        let (mut stdout, mut stderr) = (open(&self.stdout)?, open(&self.stderr)?);
        loop {
            // Look first: what the app wrote before its exit is still copied below.
            let exited = watcher.try_wait()?.is_some();
            if exited && let Some(terminal) = self.terminal.take() {
                terminal.end();
            }
            if let Some(signals) = signals.filter(|_| !exited) {
                signals.pass_to(watcher);
            }
            if let Some(file) = &mut stdout {
                copy_new(file, out)?;
            }
            if let Some(file) = &mut stderr {
                copy_new(file, err)?;
            }
            if exited {
                if signals.is_some_and(Signals::interrupted) {
                    // A Mac's `simctl` ends the line on which the terminal shows `^C`.
                    out.write_all(b"\n")?;
                }
                return Ok(());
            }
            thread::sleep(CONSOLE_POLL);
        }
    }
}

/// Signals that the app gets too, as recorded on a Mac. It decides what they mean, and `simctl` waits for its end.
const PASSED_ON: [(i32, &str); 8] = [
    (SIGHUP, "HUP"),
    (SIGQUIT, "QUIT"),
    (SIGTERM, "TERM"),
    (SIGUSR1, "USR1"),
    (SIGUSR2, "USR2"),
    (SIGWINCH, "WINCH"),
    (SIGTSTP, "TSTP"),
    (SIGCONT, "CONT"),
];

/// The signals that came while `simctl` shows the output of an app.
pub(crate) struct Signals {
    passed_on: Vec<(&'static str, Arc<AtomicBool>)>,
    interrupt: Arc<AtomicBool>,
    /// Stays set, so that a second Ctrl-C ends `simctl` at once.
    interrupted: Arc<AtomicBool>,
}

impl Signals {
    fn watch() -> io::Result<Self> {
        let interrupt = Arc::new(AtomicBool::new(false));
        let interrupted = Arc::new(AtomicBool::new(false));
        // The actions of a signal run in this order. This also works in the background job of a script, which starts
        // with the interrupt signal ignored.
        signal_hook::flag::register_conditional_shutdown(SIGINT, 0, Arc::clone(&interrupted))?;
        signal_hook::flag::register(SIGINT, Arc::clone(&interrupted))?;
        signal_hook::flag::register(SIGINT, Arc::clone(&interrupt))?;
        let mut passed_on = Vec::with_capacity(PASSED_ON.len());
        for (signal, name) in PASSED_ON {
            let came = Arc::new(AtomicBool::new(false));
            signal_hook::flag::register(signal, Arc::clone(&came))?;
            passed_on.push((name, came));
        }
        Ok(Self {
            passed_on,
            interrupt,
            interrupted,
        })
    }

    /// Ctrl-C ends the app at once, also one that handles the signal.
    fn pass_to(&self, watcher: &mut Child) {
        let interrupt = [("KILL", &self.interrupt)];
        let others = self.passed_on.iter().map(|(name, came)| (*name, came));
        for (name, came) in interrupt.into_iter().chain(others) {
            if came.swap(false, Ordering::Relaxed) {
                // It fails when the app and its watcher have just ended, which the caller sees next.
                drop(send(watcher, name));
            }
        }
    }

    fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Relaxed)
    }
}

fn send(watcher: &mut Child, signal: &str) -> io::Result<()> {
    let input = watcher.stdin.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
    writeln!(input, "{signal}")
}

/// Waits for the app with the guest PID `$1`, and sends it the signals named on standard input. When that closes,
/// `simctl` was killed: the app goes on, as on a Mac. The last value of `NSpid` is the PID that the guest sees.
const WATCH_APP: &str = r#"
for status in /proc/[0-9]*/status; do
  while read -r key pids; do
    if [[ $key == NSpid: ]]; then
      [[ $pids == *[[:space:]]$1 ]] && app=${status%/status}
      break
    fi
  done 2>/dev/null <"$status"
  [[ -n ${app:-} ]] && break
done
[[ -n ${app:-} ]] || exit 0
while [[ -d $app ]]; do
  if read -r -t 0.1 signal; then
    kill -s "$signal" "${app#/proc/}"
  # A timeout gives a value above 128, the end of the input gives 1.
  elif (($? <= 128)); then
    exit 0
  fi
done
"#;

fn copy_new(file: &mut File, sink: &mut dyn Write) -> io::Result<()> {
    let mut buf = vec![0; COPY_BYTES];
    loop {
        let len = file.read(&mut buf)?;
        if len == 0 {
            return sink.flush();
        }
        sink.write_all(buf.get(..len).unwrap_or_default())?;
    }
}

pub(crate) fn create_log(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(drop)
}

/// Makes the log appear at the path that the user gave.
fn publish_log(log: &Path, target: &Path) -> io::Result<()> {
    match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_file() || meta.is_symlink() => fs::remove_file(target)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "not a regular file",
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // A hard link outlives the simulator. Another file system needs a symbolic link.
    fs::hard_link(log, target).or_else(|_| symlink(log, target))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<SimctlCommand, SimctlParseError> {
        parse_launch(&args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/xsim-launch-{tag}-{}", now_nanos()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An app that answers two signals, as a process of nobody, and its PID.
    fn start_app() -> String {
        let app = r#"trap "echo got TERM" TERM; trap "echo got INT" INT; echo ready; while :; do sleep 0.05; done"#;
        let started = Command::new("bash")
            .args(["-c", r#"bash -c "$1" >>out 2>/dev/null & echo $!"#, "start"])
            .arg(app)
            .output()
            .unwrap();
        String::from_utf8(started.stdout).unwrap().trim().to_owned()
    }

    fn watch_host_process(pid: &str) -> Command {
        let mut watcher = Command::new("bash");
        // In the container the PID is never the only value.
        let script = WATCH_APP.replace("*[[:space:]]$1", "$1");
        watcher.args(["-c", &script, "watch", pid]);
        watcher
    }

    #[test]
    #[ignore = "runs as the child of the next test"]
    fn console_of_a_background_job() {
        let logs = AppLogs {
            stdout: Some("out".into()),
            stderr: None,
            ..AppLogs::default()
        };
        create_log(Path::new("out")).unwrap();
        let pid = start_app();
        logs.follow_with(&mut watch_host_process(&pid), &format!("app: {pid}\n"))
            .unwrap();
    }

    /// Starts the test above as a script does it, with the interrupt signal ignored.
    fn start_console(dir: &Path) -> (Child, impl Iterator<Item = String> + use<>) {
        let mut job = Command::new("sh")
            .args(["-c", r#"trap "" INT; exec "$0" "$@""#])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "launch::tests::console_of_a_background_job",
                "--ignored",
                "--nocapture",
            ])
            .current_dir(dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(job.stdout.take().unwrap()).lines();
        (job, lines.map_while(Result::ok))
    }

    fn kill(signal: &str, pid: &str) -> bool {
        let status = Command::new("kill")
            .args(["-s", signal, pid])
            .stderr(Stdio::null())
            .status();
        status.unwrap().success()
    }

    #[test]
    fn the_app_gets_the_signals_and_an_interrupt_ends_it() {
        let dir = temp_dir("signals");
        let (mut job, mut lines) = start_console(&dir);
        let pid = lines
            .find_map(|line| Some(line.split_once("app: ")?.1.to_owned()))
            .unwrap();
        assert!(lines.any(|line| line == "ready"));
        let console = job.id().to_string();
        for _ in 0..2 {
            assert!(kill("TERM", &console));
            assert_eq!(lines.next().as_deref(), Some("got TERM"));
        }
        assert!(kill("INT", &console));
        assert_eq!(lines.next().as_deref(), Some(""));
        assert_eq!(job.wait().unwrap().code(), Some(0));
        assert!(!kill("0", &pid));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_app_goes_on_when_the_console_is_killed() {
        let dir = temp_dir("killed");
        let (mut job, mut lines) = start_console(&dir);
        let pid = lines
            .find_map(|line| Some(line.split_once("app: ")?.1.to_owned()))
            .unwrap();
        assert!(lines.any(|line| line == "ready"));
        job.kill().unwrap();
        job.wait().unwrap();
        // Longer than the watcher needs to see the end of its input.
        thread::sleep(Duration::from_millis(400));
        assert!(kill("KILL", &pid));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn options_come_before_the_device_and_the_rest_belongs_to_the_app() {
        let SimctlCommand::Launch {
            device,
            bundle_id,
            args,
            options,
        } = parse(&[
            "--stdout=/tmp/out",
            "--stderr=err=1",
            "--terminate-running-process",
            "--arch=x86_64",
            "booted",
            "com.example.app",
            "--console",
            "-w",
        ])
        .unwrap()
        else {
            panic!("not a launch");
        };
        assert_eq!(
            (device.as_str(), bundle_id.as_str()),
            ("booted", "com.example.app")
        );
        assert_eq!(args, ["--console", "-w"]);
        assert_eq!(
            options,
            LaunchOptions {
                stdout: Some("/tmp/out".into()),
                stderr: Some("err=1".into()),
                terminate_running: true,
                ..LaunchOptions::default()
            }
        );
        for (flag, console) in [
            ("--console", Console::Pipes),
            ("--console-pty", Console::Terminal),
        ] {
            let parsed = parse(&[flag, "booted", "app"]).unwrap();
            assert!(
                matches!(parsed, SimctlCommand::Launch { options, .. }
                    if options.console == Some(console)),
                "{flag}"
            );
            let args = ["launch", flag, "booted", "app"].map(str::to_owned);
            assert!(crate::simctl_command_streams_stdio(&args), "{flag}");
        }
        let args = ["launch", "booted", "app", "--console"].map(str::to_owned);
        assert!(!crate::simctl_command_streams_stdio(&args));
    }

    #[test]
    fn the_short_wait_option_ignores_the_next_word_as_on_a_mac() {
        for ignored in [
            "booted",
            "--",
            "--terminate-running-process",
            "--wait-for-debugger",
        ] {
            let parsed = parse(&["-w", ignored, "booted", "app", "-w"]).unwrap();
            let SimctlCommand::Launch {
                device,
                bundle_id,
                args,
                options,
            } = parsed
            else {
                panic!("not a launch");
            };
            assert_eq!([device, bundle_id], ["booted", "app"], "{ignored}");
            assert_eq!(args, ["-w"]);
            assert_eq!(options, LaunchOptions::default(), "{ignored}");
        }
        let parsed = parse(&["-w", "booted", "app", "extra"]).unwrap();
        assert!(matches!(parsed, SimctlCommand::Launch { device, .. } if device == "app"));
    }

    #[test]
    fn rejects_unknown_and_incomplete_options() {
        for flag in ["--stdout", "--stdout=", "--console=1", "--bogus", "-x"] {
            assert_eq!(
                parse(&[flag, "booted", "app"]),
                Err(SimctlParseError::NoSuchDevice {
                    subcommand: "launch",
                    name: flag.to_owned()
                })
            );
        }
        assert_eq!(
            parse(&["-wait", "booted", "app"]),
            Err(SimctlParseError::UnknownFlag {
                subcommand: "launch",
                flag: "-wait".to_owned()
            })
        );
        let wait = "--wait-for-debugger";
        for (args, arg) in [
            (&[wait][..], "device"),
            (&[wait, "booted"], "bundle-id"),
            (&["-w"], "device"),
            (&["-w", "booted", "app"], "bundle-id"),
        ] {
            assert_eq!(
                parse(args),
                Err(SimctlParseError::MissingArg {
                    subcommand: "launch",
                    arg
                })
            );
        }
    }

    #[test]
    fn refuses_what_it_cannot_do_before_starting_the_app() {
        let base = LaunchOptions::default;
        assert_eq!(refuse_options(&base(), "app", false), None);
        let console = LaunchOptions {
            console: Some(Console::Pipes),
            ..base()
        };
        assert_eq!(refuse_options(&console, "app", true), None);
        for (options, stream, code, words) in [
            (console.clone(), false, EXIT_UNSUPPORTED, "command line"),
            (
                LaunchOptions {
                    stderr: Some("x".into()),
                    ..console
                },
                true,
                crate::EXIT_USAGE,
                "Cannot combine",
            ),
        ] {
            let outcome = refuse_options(&options, "app", stream).unwrap();
            assert_eq!(outcome.exit_code, code);
            assert!(outcome.stderr.contains(words), "{}", outcome.stderr);
        }
    }

    #[test]
    fn a_program_type_other_than_the_simulators_is_refused() {
        assert_eq!(refuse_arch(None, None), None);
        assert_eq!(refuse_arch(Some("x86_64"), None), None);
        assert_eq!(refuse_arch(Some("frobnicate"), None), None);
        let refused = refuse_arch(Some("arm64"), None).unwrap();
        assert!(refused.contains("only x86_64"), "{refused}");
    }

    #[test]
    fn a_published_log_replaces_files_but_nothing_else() {
        let dir = temp_dir("publish");
        let (log, target) = (dir.join("log"), dir.join("target"));
        create_log(&log).unwrap();
        fs::write(&target, "old").unwrap();
        publish_log(&log, &target).unwrap();
        fs::write(&log, "new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        fs::remove_file(&log).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");

        let folder = dir.join("folder");
        fs::create_dir(&folder).unwrap();
        create_log(&log).unwrap();
        assert!(publish_log(&log, &folder).is_err());
        assert!(folder.is_dir());
        assert!(publish_log(&log, &dir.join("missing/target")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn console_copies_both_streams_until_the_app_is_gone() {
        let dir = temp_dir("console");
        let logs = AppLogs {
            stdout: Some(dir.join("out")),
            stderr: Some(dir.join("err")),
            ..AppLogs::default()
        };
        for file in [&logs.stdout, &logs.stderr].into_iter().flatten() {
            create_log(file).unwrap();
        }
        let mut app = Command::new("bash")
            .args([
                "-c",
                "echo one >>out; echo bad >>err; sleep 0.2; printf last >>out",
            ])
            .current_dir(&dir)
            .spawn()
            .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        logs.copy_until_exit(&mut app, None, "app: 7\n", &mut out, &mut err)
            .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "app: 7\none\nlast");
        assert_eq!(String::from_utf8(err).unwrap(), "bad\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn console_pty_gives_the_app_a_terminal() {
        let dir = temp_dir("console-pty");
        let file = dir.join("out");
        create_log(&file).unwrap();
        let mut maker = Command::new("python3");
        maker.args(["-I", "-B", "-c", TERMINAL]).arg(&file);
        let (terminal, path) = Terminal::start(&mut maker).unwrap();
        let logs = AppLogs {
            stdout: Some(file),
            terminal: Cell::new(Some(terminal)),
            ..AppLogs::default()
        };
        let lines = r"[[ -t 1 && -t 2 ]] && echo terminal; seq 2000; echo bad >&2; printf last";
        let mut app = Command::new("bash")
            .args(["-c", r#"exec >>"$1" 2>&1; eval "$2""#, "app", &path, lines])
            .spawn()
            .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        logs.copy_until_exit(&mut app, None, "app: 7\n", &mut out, &mut err)
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("app: 7\nterminal\r\n1\r\n2\r\n"), "{out}");
        assert!(out.ends_with("\r\n2000\r\nbad\r\nlast"), "{out}");
        assert_eq!(out.lines().count(), 2004);
        assert_eq!(err, b"");
    }

    #[test]
    fn a_terminal_that_cannot_be_made_is_an_error() {
        let Err(err) = Terminal::start(&mut Command::new("true")) else {
            panic!("a terminal without a name");
        };
        assert!(err.contains("terminal"), "{err}");
    }

    #[test]
    fn the_watcher_returns_when_no_process_has_the_guest_pid() {
        let status = Command::new("bash")
            .args(["-c", WATCH_APP, "watch", "not-a-pid"])
            .stdin(Stdio::piped())
            .status()
            .unwrap();
        assert!(status.success());
    }
}
