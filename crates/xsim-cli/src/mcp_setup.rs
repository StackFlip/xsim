//! `xsim mcp setup`: registers `xsim mcp` with the coding agents of this computer.
//!
//! Each agent's own command reads and changes its configuration, so the formats of the files stay theirs.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::EXIT_USAGE;

const NAME: &str = "xsim";
/// Seconds that an agent's command may take. Claude Code also starts the server, to check it.
const LIMIT_SECS: &str = "60";
const USAGE: &str = "usage: xsim mcp setup [claude|codex|antigravity|t3code]... [--dry-run] [--yes]

Registers xsim as an MCP server, so that coding agents can use the simulators of
this computer. Without a name, it registers with every agent that is installed.
An existing entry with other settings is reported and never changed.

  --dry-run  Show what would change, and change nothing
  --yes      Do not ask before registering
";
const ACCESS: &str = "An agent with the xsim tools can, without further questions from xsim:
  - create, start, erase and delete the simulators of this computer
  - install and start apps in them, tap and type, and read their screen, files and logs
  - read the files on this computer that it installs or imports, and write screenshots,
    recordings and logs to any folder that you can write to
Your agent may still ask you before it uses a tool.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Agent {
    Claude,
    Codex,
    Antigravity,
    T3Code,
}

const AGENTS: [Agent; 4] = [
    Agent::Claude,
    Agent::Codex,
    Agent::Antigravity,
    Agent::T3Code,
];

/// What an agent knows about a server with our name.
#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Absent,
    /// Ours, and in use.
    Same,
    /// Ours, but switched off.
    Disabled,
    /// Another command, shown to the user.
    Other(String),
}

impl Agent {
    const fn title(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::T3Code => "T3 Code",
        }
    }

    /// The name on our command line.
    const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::T3Code => "t3code",
        }
    }

    /// The agent's own command. T3 Code has none that changes its servers.
    const fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
            Self::T3Code => "t3",
        }
    }

    /// Arguments that register `launcher`. Codex and Antigravity replace an entry with the same name.
    fn add_args(self, launcher: &[String]) -> Vec<String> {
        let head: &[&str] = match self {
            Self::Claude => &["mcp", "add", "--scope", "user", NAME, "--"],
            _ => &["mcp", "add", NAME, "--"],
        };
        let head = head.iter().map(|arg| (*arg).to_owned());
        head.chain(launcher.iter().cloned()).collect()
    }
}

/// The settings of this run.
struct Setup<'a> {
    env: &'a BTreeMap<String, String>,
    /// The command that starts our server.
    launcher: Vec<String>,
}

/// Run `xsim mcp setup`. `answers` is the terminal of the user, when there is one.
pub(crate) fn run(
    args: &[String],
    env: &BTreeMap<String, String>,
    answers: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
) -> i32 {
    let (mut chosen, mut dry_run, mut yes) = (Vec::new(), false, false);
    for arg in args {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--yes" | "-y" => yes = true,
            "--help" | "-h" => {
                say(out, USAGE);
                return 0;
            }
            name => {
                let Some(agent) = AGENTS.iter().find(|agent| agent.id() == name) else {
                    say(out, &format!("xsim mcp setup: unknown `{name}`\n{USAGE}"));
                    return EXIT_USAGE;
                };
                chosen.push(*agent);
            }
        }
    }
    let Some(launcher) = launcher(env) else {
        say(out, "xsim mcp setup: cannot find the xsim program\n");
        return 1;
    };
    let setup = Setup { env, launcher };
    let missing = chosen.iter().find(|agent| !setup.is_installed(**agent));
    if let Some(agent) = missing {
        say(out, &format!("{} is not installed.\n", agent.title()));
        return 1;
    }
    if chosen.is_empty() {
        chosen.extend(AGENTS.iter().filter(|agent| setup.is_installed(**agent)));
    }
    if chosen.is_empty() {
        say(
            out,
            "Found no Claude Code, Codex, Antigravity or T3 Code.\n",
        );
        return 1;
    }
    let (absent, mut ok) = setup.inspect(&chosen, out);
    if absent.is_empty() || dry_run {
        return i32::from(!ok);
    }
    say(out, &format!("\n{ACCESS}\n"));
    if !yes && !confirm(answers, out) {
        say(out, "Nothing was changed.\n");
        return 1;
    }
    for agent in absent {
        ok &= setup.register(agent, out);
    }
    i32::from(!ok)
}

fn say(out: &mut dyn Write, text: &str) {
    drop(out.write_all(text.as_bytes()).and_then(|()| out.flush()));
}

fn confirm(answers: Option<&mut dyn BufRead>, out: &mut dyn Write) -> bool {
    let Some(answers) = answers else {
        say(out, "Use --yes to register without a terminal.\n");
        return false;
    };
    say(out, "Register xsim? [y/N] ");
    let mut line = String::new();
    let read = answers.read_line(&mut line);
    read.is_ok() && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// `xsim mcp`, by the path on which the user finds `xsim`. That can be a link of xtoolbox, which leads to the
/// current version, while our own path names one version and stops working after an update.
fn launcher(env: &BTreeMap<String, String>) -> Option<Vec<String>> {
    let program = on_path(env, NAME).or_else(|| std::env::current_exe().ok())?;
    Some(vec![program.to_str()?.to_owned(), "mcp".to_owned()])
}

fn on_path(env: &BTreeMap<String, String>, program: &str) -> Option<PathBuf> {
    let path = env.get("PATH")?;
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|file| file.is_file())
}

impl Setup<'_> {
    fn is_installed(&self, agent: Agent) -> bool {
        let has_t3_data = || {
            let home = self.env.get("HOME");
            home.is_some_and(|home| PathBuf::from(home).join(".t3").is_dir())
        };
        on_path(self.env, agent.program()).is_some() || (agent == Agent::T3Code && has_t3_data())
    }

    /// Tell what each agent has, and return the agents that need an entry. The flag is false when one has an
    /// entry that we must not change, or gave no answer.
    fn inspect(&self, agents: &[Agent], out: &mut dyn Write) -> (Vec<Agent>, bool) {
        let command = self.launcher.join(" ");
        let (mut absent, mut ok) = (Vec::new(), true);
        for &agent in agents {
            let title = agent.title();
            if agent == Agent::T3Code {
                say(
                    out,
                    &format!(
                        "{title}: only its agents can change this. Ask one there: \"Add the MCP server \
                         {NAME} to T3 Code, with the command: {command}\"\n"
                    ),
                );
                continue;
            }
            let state = match self.entry(agent) {
                Ok(Entry::Absent) => {
                    absent.push(agent);
                    format!("will run: {} {}", agent.program(), self.shown_args(agent))
                }
                Ok(Entry::Same) => "already registered".to_owned(),
                Ok(Entry::Disabled) => {
                    ok = false;
                    format!("registered, but switched off. Switch {NAME} on in {title}")
                }
                Ok(Entry::Other(found)) => {
                    ok = false;
                    format!(
                        "has another server with the name {NAME}: {found}. Remove it first if you want \
                         this one: {} mcp remove {NAME}",
                        agent.program()
                    )
                }
                Err(err) => {
                    ok = false;
                    err
                }
            };
            say(out, &format!("{title}: {state}\n"));
        }
        (absent, ok)
    }

    fn shown_args(&self, agent: Agent) -> String {
        agent.add_args(&self.launcher).join(" ")
    }

    fn register(&self, agent: Agent, out: &mut dyn Write) -> bool {
        let title = agent.title();
        let args = agent.add_args(&self.launcher);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // Trust what the agent has afterwards, and not the exit code.
        let added = self.ask(agent, &args);
        let state = match self.entry(agent) {
            Ok(Entry::Same) => {
                say(
                    out,
                    &format!(
                        "{title}: registered. Sessions that run now see it after a restart.\n"
                    ),
                );
                return true;
            }
            Ok(_) => added.map_or_else(|err| err, |answer| answer.1),
            Err(err) => err,
        };
        say(out, &format!("{title}: not registered. {}\n", state.trim()));
        false
    }

    fn entry(&self, agent: Agent) -> Result<Entry, String> {
        match agent {
            Agent::Claude => {
                let (ok, text) = self.ask(agent, &["mcp", "get", NAME])?;
                if ok {
                    Ok(self.compare(&claude_command(&text), true))
                } else if text.contains("No MCP server") {
                    Ok(Entry::Absent)
                } else {
                    Err(format!("gave no answer. {}", text.trim()))
                }
            }
            Agent::Codex => {
                let (ok, text) = self.ask(agent, &["mcp", "list", "--json"])?;
                let list = serde_json::from_str::<Value>(&text).ok();
                let list = list.as_ref().and_then(Value::as_array).filter(|_| ok);
                let list = list.ok_or_else(|| format!("gave no answer. {}", text.trim()))?;
                let found = list.iter().find(|server| server["name"] == NAME);
                Ok(found.map_or(Entry::Absent, |server| {
                    let enabled = server["enabled"] != Value::Bool(false);
                    self.compare(&codex_command(&server["transport"]), enabled)
                }))
            }
            Agent::Antigravity => {
                let (ok, text) = self.ask(agent, &["mcp", "list"])?;
                if !ok {
                    return Err(format!("gave no answer. {}", text.trim()));
                }
                // NAME TYPE STATUS COMMAND/URL
                let found = text.lines().find_map(|line| {
                    let mut words = line.split_whitespace();
                    let is_ours = words.next() == Some(NAME);
                    let status = words.nth(1).filter(|_| is_ours)?;
                    Some((words.collect::<Vec<_>>().join(" "), status != "disabled"))
                });
                Ok(found.map_or(Entry::Absent, |(command, enabled)| {
                    self.compare(&command, enabled)
                }))
            }
            Agent::T3Code => Ok(Entry::Absent),
        }
    }

    fn compare(&self, command: &str, enabled: bool) -> Entry {
        if command != self.launcher.join(" ") {
            Entry::Other(command.to_owned())
        } else if enabled {
            Entry::Same
        } else {
            Entry::Disabled
        }
    }

    /// Run the agent's command. Returns whether it succeeded, with its output, or its errors when there is none.
    fn ask(&self, agent: Agent, args: &[&str]) -> Result<(bool, String), String> {
        let program = on_path(self.env, agent.program());
        let program = program.ok_or_else(|| format!("`{}` is missing", agent.program()))?;
        let mut command = Command::new("timeout");
        command
            .arg(LIMIT_SECS)
            .arg(program)
            .args(args)
            .env_clear()
            .envs(self.env)
            .stdin(Stdio::null());
        // An agent also reads settings of the project that it starts in, and those are not our business.
        if let Some(home) = self.env.get("HOME") {
            command.current_dir(home);
        }
        let output = command.output();
        let output = output.map_err(|err| format!("`{}`: {err}", agent.program()))?;
        if output.status.code() == Some(124) {
            return Err(format!(
                "`{}` did not finish. Start it once, then try again",
                agent.program()
            ));
        }
        let (stdout, stderr) = (&output.stdout, &output.stderr);
        let text = if stdout.trim_ascii().is_empty() {
            stderr
        } else {
            stdout
        };
        Ok((
            output.status.success(),
            String::from_utf8_lossy(text).into_owned(),
        ))
    }
}

/// The command in the answer of `claude mcp get`.
fn claude_command(text: &str) -> String {
    let field = |name: &str| {
        let mut lines = text.lines().map(str::trim);
        lines.find_map(|line| line.strip_prefix(name).map(str::trim))
    };
    let command = field("Command:").or_else(|| field("URL:"));
    let words = [command, field("Args:")].into_iter().flatten();
    words
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn codex_command(transport: &Value) -> String {
    let command = transport["command"]
        .as_str()
        .or_else(|| transport["url"].as_str());
    let args = transport["args"].as_array().into_iter().flatten();
    let words = command.into_iter().chain(args.filter_map(Value::as_str));
    words.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::make_executable;

    /// A home with agents that keep their one entry in the file `<agent>.entry`.
    struct Home {
        root: PathBuf,
        env: BTreeMap<String, String>,
    }

    impl Home {
        fn new(tag: &str, agents: &[Agent]) -> Self {
            let root = PathBuf::from(format!("/tmp/xsim-mcp-setup-{tag}-{}", std::process::id()));
            fs::create_dir_all(&root).unwrap();
            let home = root.display();
            let env = BTreeMap::from([
                ("HOME".to_owned(), home.to_string()),
                ("PATH".to_owned(), format!("{home}:/usr/bin:/bin")),
            ]);
            let this = Self { root, env };
            this.program("xsim", "exit 1");
            for &agent in agents {
                this.program(
                    agent.program(),
                    match agent {
                        Agent::Claude => {
                            r#"e="$HOME/claude.entry"
if [ "$2" = get ]; then
  [ -f "$e" ] || { echo 'No MCP server named "xsim".' >&2; exit 1; }
  set -- $(cat "$e"); c=$1; shift; printf 'xsim:\n  Command: %s\n  Args: %s\n' "$c" "$*"
else [ "$3 $4" = "--scope user" ] && shift 6 && echo "$*" >"$e"; fi"#
                        }
                        Agent::Codex => {
                            r#"e="$HOME/codex.entry"; echo WARNING >&2
if [ "$2" = list ]; then
  [ -f "$e" ] || { echo '[]'; exit; }
  set -- $(cat "$e")
  printf '[{"name":"xsim","enabled":true,"transport":{"command":"%s","args":["%s"]}}]' "$1" "$2"
else shift 4; echo "$*" >"$e"; fi"#
                        }
                        _ => {
                            r#"e="$HOME/agy.entry"
if [ "$2" = list ]; then
  [ -f "$e" ] || { echo 'No MCP servers configured.'; exit; }
  printf 'NAME  TYPE   STATUS   COMMAND/URL\nxsim  stdio  enabled  %s\n' "$(cat "$e")"
else shift 4; echo "$*" >"$e"; fi"#
                        }
                    },
                );
            }
            this
        }

        fn program(&self, name: &str, body: &str) {
            let path = self.root.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            make_executable(&path).unwrap();
        }

        fn entry(&self, agent: Agent) -> Option<String> {
            let file = self.root.join(format!("{}.entry", agent.program()));
            Some(fs::read_to_string(file).ok()?.trim().to_owned())
        }

        fn run(&self, args: &[&str], answer: Option<&str>) -> (i32, String) {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let mut out = Vec::new();
            let mut answer = answer.map(str::as_bytes);
            let answers = answer.as_mut().map(|text| text as &mut dyn BufRead);
            let code = run(&args, &self.env, answers, &mut out);
            (code, String::from_utf8(out).unwrap())
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.root));
        }
    }

    const WITH_COMMAND: [Agent; 3] = [Agent::Claude, Agent::Codex, Agent::Antigravity];

    #[test]
    fn every_installed_agent_is_registered_once() {
        let home = Home::new("all", &WITH_COMMAND);
        let ours = format!("{}/xsim mcp", home.root.display());
        let (code, text) = home.run(&[], Some("y\n"));
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("erase and delete"), "{text}");
        for agent in WITH_COMMAND {
            assert_eq!(home.entry(agent).as_ref(), Some(&ours), "{text}");
        }
        let (code, text) = home.run(&[], None);
        assert_eq!(
            (code, text.matches("already registered").count()),
            (0, 3),
            "{text}"
        );
    }

    #[test]
    fn nothing_changes_without_consent() {
        let home = Home::new("consent", &WITH_COMMAND);
        for (args, answer, code) in [
            (&["--dry-run"][..], None, 0),
            (&[], None, 1),
            (&[], Some("\n"), 1),
            (&["codex"], Some("no\n"), 1),
            (&["--force"], Some("y\n"), EXIT_USAGE),
            (&["t3code"], Some("y\n"), 1),
        ] {
            let (found, text) = home.run(args, answer);
            assert_eq!(found, code, "{args:?} {text}");
            for agent in WITH_COMMAND {
                assert_eq!(home.entry(agent), None, "{args:?}");
            }
        }
    }

    #[test]
    fn only_the_named_agent_changes() {
        let home = Home::new("one", &WITH_COMMAND);
        assert_eq!(home.run(&["codex", "--yes"], None).0, 0);
        assert!(home.entry(Agent::Codex).is_some());
        assert_eq!(home.entry(Agent::Claude), None);
        assert_eq!(home.entry(Agent::Antigravity), None);
    }

    #[test]
    fn an_entry_of_the_user_is_kept() {
        let home = Home::new("other", &WITH_COMMAND);
        for agent in WITH_COMMAND {
            let file = home.root.join(format!("{}.entry", agent.program()));
            fs::write(file, "/my/xsim special").unwrap();
        }
        let (code, text) = home.run(&["--yes"], None);
        assert_eq!(code, 1);
        assert_eq!(text.matches("/my/xsim special").count(), 3, "{text}");
        for agent in WITH_COMMAND {
            assert_eq!(home.entry(agent).as_deref(), Some("/my/xsim special"));
        }
    }

    #[test]
    fn a_failure_is_reported() {
        let home = Home::new("failure", &[Agent::Codex]);
        home.program("claude", "echo 'config is damaged' >&2; exit 1");
        home.program(
            "agy",
            "[ $2 = list ] && echo 'No MCP servers configured.' || echo 'disk is full'",
        );
        let (code, text) = home.run(&["--yes"], None);
        assert_eq!(code, 1);
        assert!(text.contains("config is damaged"), "{text}");
        assert!(text.contains("not registered. disk is full"), "{text}");
        assert!(text.contains("Codex: registered"), "{text}");
    }

    #[test]
    fn a_switched_off_entry_is_reported() {
        let home = Home::new("off", &[]);
        let row = "xsim stdio disabled \\$HOME/xsim mcp";
        home.program("agy", &format!("eval \"echo {row}\""));
        let (code, text) = home.run(&[], None);
        assert_eq!(code, 1);
        assert!(text.contains("switched off"), "{text}");
    }

    #[test]
    fn t3_code_gets_an_instruction() {
        let home = Home::new("t3", &[]);
        assert_eq!(home.run(&[], None).0, 1);
        fs::create_dir(home.root.join(".t3")).unwrap();
        let (code, text) = home.run(&[], None);
        assert_eq!(code, 0);
        assert!(text.contains("Ask one there"), "{text}");
    }
}
