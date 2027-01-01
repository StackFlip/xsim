//! `simctl spawn`: finds the program and passes its output on while it runs.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;

use signal_hook::SigId;
use signal_hook::consts::SIGINT;
use xsim_runtime::{
    CONTAINER_SESSION_MOUNT, ContainerEngine, DiscoveredRuntime, SpawnEnv,
    build_exec_spawn_argv_with_env,
};

use crate::dev_ops::nonce_tag;
use crate::execute::{
    SimctlContext, SimctlOutcome, find_device_runtime, resolve_booted_session,
    resolve_device_and_session,
};
use crate::launch::{AppLogs, create_log, refuse_arch};
use crate::ns_error::{NsError, no_such_file, wrong_state};
use crate::session::{
    BOOTSTRAP_LAUNCH_TIMEOUT_ENV, extract_simctl_child_env, merge_launcher_diag,
    record_spawn_fault_if_any, spawn_in_device_with_env,
};
use crate::spawn_input::{self, Feed};
use crate::standalone::Standalone;
use crate::store::{SessionRecord, StoredDevice};
use crate::{EXIT_INVALID_STATE, EXIT_UNSUPPORTED, SpawnOptions};

/// Folders of the runtime that a bare program name is looked up in.
const PROGRAM_DIRS: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
/// `ENOENT`, the code of the error below.
/// Exit code of a program that wrote to a closed pipe.
const EXIT_SIGPIPE: i32 = 141;
/// The head of the error output that the fault log keeps.
const FAULT_HEAD_BYTES: u64 = 4096;

/// Read by the launcher in the container.
const WAIT_FOR_DEBUGGER_ENV: &str = "XSIM_SPAWN_WAIT_FOR_DEBUGGER";

pub(crate) fn exec_spawn(
    ctx: &SimctlContext,
    selector: &str,
    program: (&str, &[String]),
    options: &SpawnOptions,
    stream_stdio: bool,
) -> SimctlOutcome {
    let (binary, args) = program;
    if options.wait_for_debugger && !stream_stdio {
        return SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            format!("simctl spawn {binary}: waiting for a debugger works at the command line only"),
        );
    }
    // Ends its container when this function returns.
    let mut alone = None;
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err(out) if out.exit_code == EXIT_INVALID_STATE && options.standalone => {
            match start_alone(ctx, selector, options) {
                Ok((dev, started, runtimes)) => {
                    let record = alone.insert(started).record.clone();
                    (dev, record, runtimes)
                }
                Err(refused) => return refused,
            }
        }
        Err(out) if out.exit_code == EXIT_INVALID_STATE => {
            return not_booted_for_spawn(ctx, selector);
        }
        Err(out) => return out,
    };
    let runtime = find_device_runtime(&runtimes, &dev);
    if let Some(reason) = refuse_arch(options.arch.as_deref(), runtime) {
        return not_a_program().with_warnings(&format!("{reason}\n"));
    }
    let root = runtime.map(|rt| {
        if rt.manifest.runtime_root.is_dir() {
            rt.manifest.runtime_root.clone()
        } else {
            rt.prepared_dir.join("RuntimeRoot")
        }
    });
    let program = match Program::locate(&record.session_dir, root.as_deref(), binary) {
        Ok(Some(program)) => program,
        Ok(None) if options.standalone => return no_such_standalone_program(),
        Ok(None) => return no_such_file(),
        Err(err) => return SimctlOutcome::err(1, format!("simctl spawn {binary}: {err}")),
    };
    let mut child_env = extract_simctl_child_env(&ctx.env_vars);
    if stream_stdio {
        let mut notice = None;
        if options.wait_for_debugger {
            child_env.insert(WAIT_FOR_DEBUGGER_ENV.to_owned(), "1".to_owned());
            notice = Some(dev.udid.clone());
        }
        return match stream(&record, &program, args, child_env, notice) {
            Ok((_, report)) if is_no_program(&report) => not_a_program(),
            Ok((exit_code, stderr)) => SimctlOutcome {
                exit_code,
                stdout: String::new(),
                stderr,
                raw_stdout: None,
            },
            Err(err) => SimctlOutcome::err(1, format!("simctl spawn {binary}: {err}")),
        };
    }
    match spawn_in_device_with_env(&record, &program.guest_path, args, &child_env) {
        Ok((_, _, report)) if is_no_program(&report) => not_a_program(),
        Ok((exit_code, stdout, stderr)) => SimctlOutcome {
            exit_code,
            stdout,
            stderr,
            raw_stdout: None,
        },
        Err(err) => SimctlOutcome::err(1, err),
    }
}

/// A stopped device with a container for one program.
fn start_alone(
    ctx: &SimctlContext,
    selector: &str,
    options: &SpawnOptions,
) -> Result<(StoredDevice, Standalone, Vec<DiscoveredRuntime>), SimctlOutcome> {
    let (dev, record, _, runtimes) =
        resolve_device_and_session(ctx, selector).map_err(|(c, m)| SimctlOutcome::err(c, m))?;
    if record.is_some() {
        return Err(wrong_state("spawn", "Standby"));
    }
    let Some(runtime) = find_device_runtime(&runtimes, &dev) else {
        return Err(SimctlOutcome::err(
            1,
            "simctl spawn: the iOS version of this device is not installed",
        ));
    };
    if let Some(reason) = refuse_arch(options.arch.as_deref(), Some(runtime)) {
        return Err(not_a_program().with_warnings(&format!("{reason}\n")));
    }
    let started = Standalone::start(ctx, runtime, &dev)
        .map_err(|e| SimctlOutcome::err(1, format!("simctl spawn --standalone: {e}")))?;
    Ok((dev, started, runtimes))
}

/// The answer for a stopped device without `--standalone`.
fn not_booted_for_spawn(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let what = "Process spawn via launchd failed because device is not booted.";
    match resolve_device_and_session(ctx, selector) {
        Ok((dev, ..)) => NsError::sim(405).outcome_from(
            &[what],
            NsError::new("com.apple.SimLaunchHostService.RequestError", 3),
            &[&format!(
                "Bad or unknown session: com.apple.CoreSimulator.SimDevice.{}",
                dev.udid
            )],
        ),
        Err(_) => NsError::sim(405).outcome(&[what]),
    }
}

/// A Mac runs a standalone program itself, not with the `launchd` of iOS, and says so.
fn no_such_standalone_program() -> SimctlOutcome {
    let what = "Process spawn via posix_spawn() failed.";
    NsError::posix(2).request(
        what,
        "The operation couldn’t be completed. No such file or directory",
        "No such file or directory",
    )
}

/// Whether iOS refused the file, as it does with a program of this computer.
fn is_no_program(report: &str) -> bool {
    report.contains("launch_sim_spawn result=45 actual_child_pid=-1")
}

/// The answer for a file that iOS can't run.
fn not_a_program() -> SimctlOutcome {
    NsError::new("com.apple.CoreSimulator.LaunchdSimError", 111).outcome_from(
        &["Process spawn via launchd failed."],
        NsError::new("SimXPCErrorDomain", 111),
        &["Invalid or missing Program/ProgramArguments"],
    )
}

/// A program that the guest can run.
#[derive(Debug)]
struct Program {
    guest_path: String,
    /// Folder with a copy of a program of the host, removed at the end.
    copy: Option<PathBuf>,
}

impl Program {
    /// Finds `binary` in the runtime first, then on the host, as on a Mac where both share a file system.
    ///
    /// Returns `None` when there is no such program.
    fn locate(
        session_dir: &Path,
        root: Option<&Path>,
        binary: &str,
    ) -> Result<Option<Self>, String> {
        let known = |guest_path: String| {
            Ok(Some(Self {
                guest_path,
                copy: None,
            }))
        };
        let in_runtime =
            |path: &str| root.is_some_and(|root| root.join(path.trim_start_matches('/')).is_file());
        if binary.starts_with("/Volumes/SystemRoot/") || in_runtime(binary) && binary.contains('/')
        {
            return known(binary.to_owned());
        }
        if !binary.contains('/') {
            let found = PROGRAM_DIRS
                .iter()
                .map(|dir| format!("{dir}/{binary}"))
                .find(|path| in_runtime(path));
            return found.map_or(Ok(None), known);
        }
        let Ok(host) = fs::canonicalize(binary) else {
            return Ok(None);
        };
        if !host.is_file() {
            return Err("not a program".to_owned());
        }
        let session = format!("/Volumes/SystemRoot{CONTAINER_SESSION_MOUNT}");
        if let Ok(real_session) = fs::canonicalize(session_dir)
            && let Ok(inside) = host.strip_prefix(real_session)
        {
            return known(format!("{session}/{}", inside.display()));
        }
        Self::copy_from_host(&host, session_dir, &session).map(Some)
    }

    /// The folder with the copy, or an empty string.
    fn copy_in_container(&self, session_dir: &Path) -> String {
        self.copy
            .as_ref()
            .and_then(|copy| copy.strip_prefix(session_dir).ok())
            .map_or_else(String::new, |folder| {
                format!("{CONTAINER_SESSION_MOUNT}/{}", folder.display())
            })
    }

    fn copy_from_host(host: &Path, session_dir: &Path, session: &str) -> Result<Self, String> {
        let name = host
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("the name is not valid UTF-8")?;
        let folder = format!("staging/spawn-{}", nonce_tag());
        let copy = session_dir.join(&folder);
        let program = Self {
            guest_path: format!("{session}/{folder}/{name}"),
            copy: Some(copy.clone()),
        };
        let write = || {
            fs::create_dir_all(&copy)?;
            fs::copy(host, copy.join(name))?;
            for dir in [&session_dir.join("staging"), &copy] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
            }
            fs::set_permissions(copy.join(name), fs::Permissions::from_mode(0o755))
        };
        write().map_err(|e: io::Error| format!("cannot copy it into the simulator: {e}"))?;
        Ok(program)
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if let Some(copy) = &self.copy {
            drop(fs::remove_dir_all(copy));
        }
    }
}

/// Runs the program without a time limit and copies its output as it comes.
///
/// Returns the exit code and what the launcher itself has to report.
fn stream(
    record: &SessionRecord,
    program: &Program,
    args: &[String],
    mut child_env: BTreeMap<String, String>,
    waits_in: Option<String>,
) -> Result<(i32, String), String> {
    let engine = ContainerEngine::parse_name(&record.engine).map_err(|e| e.to_string())?;
    let spawn_env_path = record.session_dir.join("spawn-env.json");
    let spawn_env: SpawnEnv = fs::read(&spawn_env_path)
        .map_err(|e| e.to_string())
        .and_then(|raw| serde_json::from_slice(&raw).map_err(|e| e.to_string()))
        .map_err(|e| format!("cannot read `{}`: {e}", spawn_env_path.display()))?;
    let logs = SpawnLogs::create(&record.session_dir.join("logs"))?;
    let [out_name, err_name] = &logs.names;
    let input = format!("{}/{}", spawn_env.logs_darwin, logs.input_name);
    for (key, value) in [
        ("XSIM_SPAWN_LINE_BUFFERED", "1"),
        ("XSIM_SPAWN_STDIN_PATH", input.as_str()),
        (BOOTSTRAP_LAUNCH_TIMEOUT_ENV, "0"),
    ] {
        child_env
            .entry(key.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    let (prog, tokens) = build_exec_spawn_argv_with_env(
        engine,
        &record.container_name,
        &spawn_env,
        &format!("{}/{out_name}", spawn_env.logs_darwin),
        &format!("{}/{err_name}", spawn_env.logs_darwin),
        &program.guest_path,
        args,
        &child_env,
    );
    let launcher = tokens
        .get(2..)
        .ok_or("the command of the engine is too short")?;
    let mut command = Command::new(prog);
    command
        .args(["exec", "-i", &record.container_name])
        .args(["bash", "-c", RUN_FOR_CALLER, "spawn"])
        .args(
            logs.names
                .iter()
                .map(|name| format!("{CONTAINER_SESSION_MOUNT}/logs/{name}")),
        )
        .arg(program.copy_in_container(&record.session_dir))
        .args(launcher);
    let run = follow_with_own_input(&mut command, &logs, waits_in)?;
    let head = logs.error_head();
    record_spawn_fault_if_any(
        &record.session_dir.join("logs"),
        &program.guest_path,
        run.exit_code,
        &run.launcher_stdout,
        &run.launcher_stderr,
        &head,
    );
    if run.exit_code == EXIT_SIGPIPE {
        return Ok((run.exit_code, String::new()));
    }
    if let Some(signal) = ending_signal(&run.launcher_stdout) {
        return Ok(signal_outcome(signal));
    }
    let report = merge_launcher_diag(run.exit_code, &run.launcher_stdout, &head);
    let report = report.strip_prefix(&head).unwrap_or_default().to_owned();
    Ok((run.exit_code, report))
}

/// The signal that ended the program, from the wait status that the launcher prints.
pub(crate) fn ending_signal(launcher_stdout: &str) -> Option<i32> {
    let (_, status) = launcher_stdout.rsplit_once(" wait_status=")?;
    let status: i32 = status.split_whitespace().next()?.parse().ok()?;
    (status > 0 && status & 0x7f != 0).then_some(status & 0x7f)
}

/// The exit code and the words of a Mac. The launcher itself ends with 78 then.
fn signal_outcome(signal: i32) -> (i32, String) {
    let name = match signal {
        2 => ": Interrupt",
        4 => ": Illegal instruction",
        5 => ": Trace/BPT trap",
        6 => ": Abort trap",
        8 => ": Floating point exception",
        9 => ": Killed",
        10 => ": Bus error",
        11 => ": Segmentation fault",
        13 => ": Broken pipe",
        15 => ": Terminated",
        _ => "",
    };
    let report = format!("Child process terminated with signal {signal}{name}\n");
    (128 + signal, report)
}

struct SpawnLogs {
    names: [String; 2],
    files: AppLogs,
    /// Named pipe that the program reads as its standard input.
    input: PathBuf,
    input_name: String,
}

impl SpawnLogs {
    fn create(folder: &Path) -> Result<Self, String> {
        let nonce = nonce_tag();
        let names = ["stdout", "stderr"].map(|stream| format!("spawn-{nonce}.{stream}.log"));
        let [out, err] = names.each_ref().map(|name| folder.join(name));
        let input_name = format!("spawn-{nonce}.stdin");
        let logs = Self {
            names,
            files: AppLogs {
                stdout: Some(out.clone()),
                stderr: Some(err.clone()),
            },
            input: folder.join(&input_name),
            input_name,
        };
        for (file, created) in [
            (&out, create_log(&out)),
            (&err, create_log(&err)),
            (&logs.input, spawn_input::create_pipe(&logs.input)),
        ] {
            created.map_err(|e| format!("cannot create `{}`: {e}", file.display()))?;
        }
        Ok(logs)
    }

    fn error_head(&self) -> String {
        let mut head = Vec::new();
        if let Some(Ok(file)) = self.files.stderr.as_ref().map(File::open) {
            drop(file.take(FAULT_HEAD_BYTES).read_to_end(&mut head));
        }
        String::from_utf8_lossy(&head).into_owned()
    }
}

impl Drop for SpawnLogs {
    fn drop(&mut self) {
        for file in [&self.files.stdout, &self.files.stderr]
            .into_iter()
            .flatten()
        {
            drop(fs::remove_file(file));
        }
        drop(fs::remove_file(&self.input));
    }
}

struct Run {
    exit_code: i32,
    launcher_stdout: String,
    launcher_stderr: String,
}

fn follow_with_own_input(
    command: &mut Command,
    logs: &SpawnLogs,
    waits_in: Option<String>,
) -> Result<Run, String> {
    let own_input = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| format!("cannot use the standard input: {e}"))?;
    let feed = Feed::start(own_input, logs.input.clone());
    let run = follow(
        command,
        &logs.files,
        &mut io::stdout().lock(),
        &mut io::stderr(),
        true,
        move |line| {
            if let Some(notice) = waits_in.as_deref().and_then(|udid| wait_notice(udid, line)) {
                drop(writeln!(io::stderr(), "{notice}"));
            }
        },
    );
    feed.finish();
    run
}

/// What to tell the user once the launcher names the PID of a program that waits.
fn wait_notice(udid: &str, launcher_line: &str) -> Option<String> {
    let (_, pid) = launcher_line.split_once("launch_sim_spawn result=0 actual_child_pid=")?;
    Some(format!(
        "Waiting for a debugger: PID {pid}. Attach with `simctl debugserver serve {udid} --pid {pid}`."
    ))
}

fn follow(
    command: &mut Command,
    logs: &AppLogs,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
    pass_interrupts: bool,
    on_launcher_line: impl FnMut(&str) + Send + 'static,
) -> Result<Run, String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Ctrl-C must reach the program through the closed pipe, not end the engine first.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run the engine: {e}"))?;
    let interrupts = pass_interrupts.then(|| Interrupts::pass_to(&child));
    let launcher_stdout = read_in_background(child.stdout.take(), on_launcher_line);
    let launcher_stderr = read_in_background(child.stderr.take(), |_| {});
    let copied = logs.copy_until_exit(&mut child, None, "", out, err);
    drop(interrupts);
    let status = end(&mut child)?;
    let exit_code = match copied {
        Ok(()) => status.unwrap_or(1),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => EXIT_SIGPIPE,
        Err(err) => return Err(format!("cannot copy the output: {err}")),
    };
    Ok(Run {
        exit_code,
        launcher_stdout: launcher_stdout.join().unwrap_or_default(),
        launcher_stderr: launcher_stderr.join().unwrap_or_default(),
    })
}

/// Sends Ctrl-C to the program, which decides what it means, as on a Mac. A second one ends `simctl`.
struct Interrupts(Option<SigId>);

impl Interrupts {
    fn pass_to(child: &Child) -> Self {
        let again = Arc::new(AtomicBool::new(false));
        let pass = || {
            let input = child.stdin.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
            let input = input.as_fd().try_clone_to_owned()?;
            // The actions of a signal run in this order.
            signal_hook::flag::register_conditional_shutdown(SIGINT, 0, Arc::clone(&again))?;
            signal_hook::flag::register(SIGINT, again)?;
            signal_hook::low_level::pipe::register(SIGINT, input)
        };
        // Without this, Ctrl-C ends `simctl`, and the program with it.
        Self(pass().ok())
    }
}

impl Drop for Interrupts {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            signal_hook::low_level::unregister(id);
        }
    }
}

/// Closes the input, which ends a program that still runs, and waits.
fn end(child: &mut Child) -> Result<Option<i32>, String> {
    drop(child.stdin.take());
    child
        .wait()
        .map(|status| status.code())
        .map_err(|e| format!("cannot wait for the engine: {e}"))
}

fn read_in_background(
    pipe: Option<impl Read + Send + 'static>,
    mut on_line: impl FnMut(&str) + Send + 'static,
) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut text = String::new();
        if let Some(pipe) = pipe {
            let mut pipe = BufReader::new(pipe);
            let mut line = Vec::new();
            while pipe.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
                let read = String::from_utf8_lossy(&line);
                on_line(read.trim_end());
                text.push_str(&read);
                line.clear();
            }
        }
        text
    })
}

/// Runs the launcher given after the two log files and the folder with the copied program. When
/// standard input closes, `simctl` is gone: remove those and end the program, whose guest PID the
/// launcher prints. Each byte before that is an interrupt for the program.
/// The last value of `NSpid` is the PID that the guest sees.
const RUN_FOR_CALLER: &str = r#"
exec 3<&0 4< <("${@:4}" </dev/null)
launcher=$!
find_program() {
  program=
  for status in /proc/[0-9]*/status; do
    while read -r key pids; do
      if [[ $key == NSpid: ]]; then
        [[ $pids == *[[:space:]]$1 ]] && program=${status%/status}
        break
      fi
    done 2>/dev/null <"$status"
    [[ -n $program ]] && break
  done
}
end_with_caller() {
  while read -r -N 1 -u 3 _; do
    find_program "$1"
    [[ -n $program ]] || continue
    kill -INT "${program#/proc/}"
    # Linux keeps the signal for later while the program is stopped. A Mac doesn't.
    [[ $(<"$program/stat") == *') T '* ]] && kill -CONT "${program#/proc/}"
  done
  rm -rf -- "$2" "$3" "${2%.stdout.log}.stdin" ${4:+"$4"}
  find_program "$1"
  if [[ -n $program ]]; then
    kill -TERM "${program#/proc/}"
    for _ in {1..20}; do
      [[ -d $program ]] || break
      sleep 0.1
    done
    [[ -d $program ]] && kill -KILL "${program#/proc/}"
  fi
}
while IFS= read -r -u 4 line; do
  printf '%s\n' "$line"
  if [[ -z ${guard:-} && $line =~ actual_child_pid=([0-9]+) ]]; then
    end_with_caller "${BASH_REMATCH[1]}" "$1" "$2" "$3" 4<&- >/dev/null 2>&1 &
    guard=$!
    disown
  fi
done
wait "$launcher"
code=$?
[[ -n ${guard:-} ]] && kill "$guard"
exit "$code"
"#;

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_missing_standalone_program_gets_apples_answer() {
        let outcome = no_such_standalone_program();
        assert_eq!(outcome.exit_code, 2);
        assert_eq!(
            outcome.stderr,
            "An error was encountered processing the command (domain=NSPOSIXErrorDomain, code=2):\n\
             Process spawn via posix_spawn() failed.\n\
             No such file or directory\n\
             Underlying error (domain=NSPOSIXErrorDomain, code=2):\n\
             \tThe operation couldn’t be completed. No such file or directory\n\
             \tNo such file or directory\n"
        );
    }

    #[test]
    fn says_how_to_attach_to_a_program_that_waits() {
        let line = "Original launch_sim_spawn result=0 actual_child_pid=5015";
        let notice = wait_notice("U", line).unwrap();
        assert!(notice.contains("PID 5015. "), "{notice}");
        assert!(notice.contains("debugserver serve U --pid 5015`"));
        for other in [
            "",
            "Original launch_sim_spawn result=22 actual_child_pid=-1",
        ] {
            assert_eq!(wait_notice("U", other), None);
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = PathBuf::from(format!("/tmp/xsim-spawn-{tag}-{}", nonce_tag()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, path: &str) -> PathBuf {
            let file = self.0.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, path).unwrap();
            file
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn locate(dir: &TempDir, binary: &str) -> Result<Option<Program>, String> {
        Program::locate(&dir.0.join("session"), Some(&dir.0.join("root")), binary)
    }

    #[test]
    fn programs_of_the_runtime_are_found_by_name_and_path() {
        let dir = TempDir::new("name");
        for path in ["root/bin/launchctl", "root/usr/bin/log", "root/bin/log"] {
            dir.file(path);
        }
        for (binary, expected) in [
            ("launchctl", "/bin/launchctl"),
            ("log", "/usr/bin/log"),
            ("/bin/log", "/bin/log"),
            ("/Volumes/SystemRoot/x", "/Volumes/SystemRoot/x"),
        ] {
            let program = locate(&dir, binary).unwrap().unwrap();
            assert_eq!(program.guest_path, expected);
            assert!(program.copy.is_none());
        }
        for binary in ["missing", "/usr/bin/missing", "./missing", ""] {
            assert!(locate(&dir, binary).unwrap().is_none(), "{binary}");
        }
    }

    #[test]
    fn a_signal_is_reported_and_an_exit_is_not() {
        let line = |status: i32| {
            format!(
                "result=0 actual_child_pid=5\nlaunch_sim_waitpid result=0 actual_child_pid=5 wait_status={status}\n"
            )
        };
        assert_eq!(ending_signal(&line(6)), Some(6));
        assert_eq!(ending_signal(&line(0x8b)), Some(11));
        for quiet in [&line(0), &line(3 << 8), &line(-1), "result=111", ""] {
            assert_eq!(ending_signal(quiet), None, "{quiet}");
        }
        assert_eq!(
            signal_outcome(2),
            (
                130,
                "Child process terminated with signal 2: Interrupt\n".to_owned()
            )
        );
    }

    #[test]
    fn programs_of_the_host_are_copied_until_the_end() {
        let dir = TempDir::new("host");
        fs::create_dir_all(dir.0.join("session")).unwrap();
        let host = dir.file("build/tool");
        let program = locate(&dir, host.to_str().unwrap()).unwrap().unwrap();
        let copy = program.copy.clone().unwrap();
        assert_eq!(fs::read(copy.join("tool")).unwrap(), b"build/tool");
        let mode = fs::metadata(copy.join("tool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        let relative = copy.strip_prefix(dir.0.join("session")).unwrap();
        assert_eq!(
            program.guest_path,
            format!(
                "/Volumes/SystemRoot/var/lib/xsim/session/{}/tool",
                relative.display()
            )
        );
        drop(program);
        assert!(!copy.exists());
        assert!(host.exists());
        assert!(locate(&dir, dir.0.to_str().unwrap()).is_err());
    }

    #[test]
    fn a_program_in_the_data_of_the_device_runs_in_place() {
        let dir = TempDir::new("data");
        let host = dir.file("session/device/data/tool");
        let program = locate(&dir, host.to_str().unwrap()).unwrap().unwrap();
        assert_eq!(
            program.guest_path,
            "/Volumes/SystemRoot/var/lib/xsim/session/device/data/tool"
        );
        drop(program);
        assert!(host.exists());
    }

    /// The launcher of the tests: runs a script and prints its PID as the real one does.
    fn fake_launcher(logs: &SpawnLogs, script: &str) -> Command {
        let [out, err] = [&logs.files.stdout, &logs.files.stderr].map(|p| p.clone().unwrap());
        // Processes of the tests are not in a PID namespace of their own.
        let nested = "*[[:space:]]$1";
        assert!(RUN_FOR_CALLER.contains(nested));
        let mut command = Command::new("bash");
        command
            .args(["-c", &RUN_FOR_CALLER.replace(nested, "$1"), "spawn"])
            .args([&out, &err])
            .arg(out.with_file_name("copy"))
            .args(["bash", "-c"])
            .arg(r#"bash -c "$1" >"$2" 2>"$3" & echo "result=0 actual_child_pid=$!"; wait $!"#)
            .args(["launcher", script])
            .args([&out, &err]);
        command
    }

    #[test]
    fn output_and_exit_code_come_through() {
        let dir = TempDir::new("run");
        let logs = SpawnLogs::create(&dir.0).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut command = fake_launcher(&logs, r"printf 'a\xff\n'; echo bad >&2; exit 7");
        let run = follow(&mut command, &logs.files, &mut out, &mut err, false, |_| {}).unwrap();
        assert_eq!(run.exit_code, 7, "{}", run.launcher_stderr);
        assert_eq!(
            (out.as_slice(), err.as_slice()),
            (&b"a\xff\n"[..], &b"bad\n"[..])
        );
        assert!(run.launcher_stdout.contains("actual_child_pid="));
        assert_eq!(logs.error_head(), "bad\n");
        drop(logs);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    /// Bash ignores interrupts in its background jobs, and the programs in the simulator don't.
    const WITH_INTERRUPTS: &str = r#"exec python3 -c 'import os, signal
signal.signal(signal.SIGINT, signal.SIG_DFL)
os.execvp("bash", ["bash", "-c", os.environ["PROGRAM"]])'"#;

    #[test]
    fn an_interrupt_reaches_the_program_also_while_it_is_stopped() {
        for (script, code) in [
            (
                "trap 'echo bye; exit 5' INT; echo ready; while :; do sleep 0.05; done",
                5,
            ),
            ("echo ready; kill -STOP $$; sleep 60", 130),
        ] {
            let dir = TempDir::new("interrupt");
            let logs = SpawnLogs::create(&dir.0).unwrap();
            let mut child = fake_launcher(&logs, WITH_INTERRUPTS)
                .env("PROGRAM", script)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let out = logs.files.stdout.clone().unwrap();
            let started = Instant::now();
            while !fs::read_to_string(&out).unwrap().contains("ready") {
                assert!(started.elapsed() < Duration::from_secs(20));
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(100));
            child.stdin.as_mut().unwrap().write_all(b"X").unwrap();
            let ended = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                assert!(started.elapsed() < Duration::from_secs(20), "{script}");
                thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(ended.code(), Some(code), "{script}");
        }
    }

    struct Closed;

    impl io::Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_program_ends_with_the_reader_of_its_output() {
        let dir = TempDir::new("pipe");
        let logs = SpawnLogs::create(&dir.0).unwrap();
        let started = Instant::now();
        let mut command = fake_launcher(&logs, "echo one; exec sleep 60");
        let run = follow(
            &mut command,
            &logs.files,
            &mut Closed,
            &mut Vec::new(),
            false,
            |_| {},
        )
        .unwrap();
        assert_eq!(run.exit_code, EXIT_SIGPIPE);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_program_and_its_logs_end_with_a_killed_caller() {
        let dir = TempDir::new("gone");
        let logs = SpawnLogs::create(&dir.0).unwrap();
        dir.file("copy/tool");
        // It ignores the polite signal.
        let mut child = fake_launcher(
            &logs,
            "trap '' TERM; echo ready; while :; do sleep 0.1; done",
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        let out = logs.files.stdout.clone().unwrap();
        let until = |done: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !done() {
                assert!(started.elapsed() < Duration::from_secs(20));
                thread::sleep(Duration::from_millis(20));
            }
        };
        until(&|| fs::read(&out).is_ok_and(|text| text == b"ready\n"));
        drop(child.stdin.take());
        until(&|| !out.exists() && !logs.input.exists() && !dir.0.join("copy").exists());
        assert!(!child.wait().unwrap().success());
    }
}
