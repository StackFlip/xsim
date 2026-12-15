#![forbid(unsafe_code)]
//! Zero-proxy network capture ledger, HAR 1.2 export, and declarative mock/fault-injection rules.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, load_reconciled_state};
use crate::session::{is_session_live, unix_http_post};
use crate::store::{
    SessionRecord, device_layout, generate_uuid_v4_upper, load_device_set, load_session_record,
    lock_file, resolve_device, write_atomic,
};
use crate::{SimctlCommand, SimctlParseError};

/// Rule action for declarative zero-proxy HTTP/TLS interception.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetRuleAction {
    Mock,
    Delay,
    Drop,
    Offline,
    Reset,
    Pass,
}

/// Declarative network interception rule stored per simulator device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetMockRule {
    pub id: String,
    pub url_pattern: String,
    #[serde(default)]
    pub method: Option<String>,
    pub action: NetRuleAction,
    #[serde(default = "default_status")]
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub delay_ms: u64,
    #[serde(default = "default_fault_rate")]
    pub fault_rate_pct: u8,
}

const fn default_status() -> u16 {
    200
}

const fn default_fault_rate() -> u8 {
    100
}

/// Persisted rule list (`<device_dir>/net/xsim-net-rules.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetRuleSet {
    pub schema: String,
    pub rules: Vec<NetMockRule>,
}

impl Default for NetRuleSet {
    fn default() -> Self {
        Self {
            schema: "xsim.net.rules.v1".to_owned(),
            rules: Vec::new(),
        }
    }
}

/// Captured network transaction record (`<device_dir>/net/xsim-net-capture.jsonl`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetCaptureEntry {
    pub timestamp_ms: u64,
    pub method: String,
    pub url: String,
    pub status: u16,
    pub latency_ms: u64,
    pub req_bytes: usize,
    pub resp_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_rule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
}

/// Result of evaluating a request against a [`NetRuleSet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetDecision {
    pub matched_rule_id: Option<String>,
    pub action: NetRuleAction,
    pub status: u16,
    pub delay_ms: u64,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub fault_triggered: bool,
}

/// Parsed `simctl net` subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetAction {
    RuleAdd {
        device: String,
        rule: NetMockRule,
        json: bool,
    },
    RuleList {
        device: String,
        json: bool,
    },
    RuleClear {
        device: String,
        rule_id: Option<String>,
        json: bool,
    },
    Capture {
        device: String,
        entry: Option<NetCaptureEntry>,
        enabled: Option<bool>,
        clear: bool,
        json: bool,
    },
    ExportHar {
        device: String,
        output: PathBuf,
        input: Option<PathBuf>,
        json: bool,
    },
    Simulate {
        device: String,
        method: String,
        url: String,
        seq: u64,
        json: bool,
    },
}

/// Parse `simctl net <rule-add|rule-list|rule-clear|capture|export-har|simulate> ...`.
///
/// # Errors
/// Returns [`SimctlParseError`] on missing args or unknown flags.
pub fn parse_net(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((action, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "net",
            arg: "<rule-add|rule-list|rule-clear|capture|export-har|simulate>",
        });
    };
    let parsed = match action.as_str() {
        "rule-add" => parse_rule_add(rest)?,
        "rule-list" => parse_rule_list(rest)?,
        "rule-clear" => parse_rule_clear(rest)?,
        "capture" => parse_capture(rest)?,
        "export-har" => parse_export_har(rest)?,
        "simulate" => parse_simulate(rest)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "net",
                flag: action.clone(),
            });
        }
    };
    Ok(SimctlCommand::Net { action: parsed })
}

#[derive(Default)]
struct RuleBuilder {
    device: Option<String>,
    id: Option<String>,
    url: Option<String>,
    method: Option<String>,
    action: Option<NetRuleAction>,
    status: u16,
    body: Option<String>,
    headers: BTreeMap<String, String>,
    delay_ms: u64,
    fault_rate: u8,
    json: bool,
}

fn parse_rule_add(args: &[String]) -> Result<NetAction, SimctlParseError> {
    let mut b = RuleBuilder {
        status: 200,
        fault_rate: 100,
        ..RuleBuilder::default()
    };
    let mut idx = 0_usize;
    while idx < args.len() {
        idx += step_rule_flag(args, idx, &mut b)?;
    }
    if !(100..=599).contains(&b.status) || b.id.as_deref() == Some("") {
        return Err(bad_net("invalid rule status or id".into()));
    }
    let rule = NetMockRule {
        id: b.id.unwrap_or_else(|| format!("rule-{}", now_unix_ms())),
        url_pattern: b.url.ok_or(missing_net("<--url pattern>"))?,
        method: b.method,
        action: b.action.unwrap_or(NetRuleAction::Mock),
        status: b.status,
        headers: b.headers,
        body: b.body,
        delay_ms: b.delay_ms,
        fault_rate_pct: b.fault_rate,
    };
    Ok(NetAction::RuleAdd {
        device: b.device.ok_or(missing_net("<device>"))?,
        rule,
        json: b.json,
    })
}

fn step_rule_flag(
    args: &[String],
    idx: usize,
    b: &mut RuleBuilder,
) -> Result<usize, SimctlParseError> {
    let tok = args.get(idx).map_or_default(String::as_str);
    match tok {
        "-j" | "--json" => {
            b.json = true;
            Ok(1)
        }
        "--id" => {
            b.id = Some(req_net(args, idx + 1, "<id>")?.to_owned());
            Ok(2)
        }
        "--url" => {
            b.url = Some(req_net(args, idx + 1, "<url_pattern>")?.to_owned());
            Ok(2)
        }
        "--method" => {
            b.method = Some(req_net(args, idx + 1, "<method>")?.to_ascii_uppercase());
            Ok(2)
        }
        "--action" => {
            let raw = req_net(args, idx + 1, "<mock|delay|drop|offline|reset|pass>")?;
            b.action = Some(parse_rule_action(raw)?);
            Ok(2)
        }
        "--status" => {
            b.status = parse_u16_net(req_net(args, idx + 1, "<status>")?)?;
            Ok(2)
        }
        "--header" => {
            let raw = req_net(args, idx + 1, "<Key:Value>")?;
            let (name, value) = parse_header(raw)?;
            b.headers.insert(name.to_owned(), value.to_owned());
            Ok(2)
        }
        "--body" => {
            b.body = Some(req_net(args, idx + 1, "<body>")?.to_owned());
            Ok(2)
        }
        "--delay-ms" => {
            b.delay_ms = parse_u64_net(req_net(args, idx + 1, "<delay_ms>")?, "--delay-ms")?;
            Ok(2)
        }
        "--fault-rate" => {
            let raw = req_net(args, idx + 1, "<fault_rate>")?;
            b.fault_rate = raw
                .parse::<u8>()
                .ok()
                .filter(|&pct| pct <= 100)
                .ok_or_else(|| bad_net(format!("--fault-rate {raw}")))?;
            Ok(2)
        }
        _ if !tok.starts_with('-') && b.device.is_none() => {
            b.device = Some(tok.to_owned());
            Ok(1)
        }
        _ => Err(bad_net(tok.to_owned())),
    }
}

fn parse_header(raw: &str) -> Result<(&str, &str), SimctlParseError> {
    if let Some((name, value)) = raw.split_once(':')
        && !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        && !value.chars().any(|c| c.is_control() && c != '\t')
    {
        return Ok((name, value.trim()));
    }
    Err(bad_net("--header <Key:Value>".to_owned()))
}

fn parse_rule_list(args: &[String]) -> Result<NetAction, SimctlParseError> {
    let mut device = None;
    let mut json = false;
    for tok in args {
        match tok.as_str() {
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => return Err(bad_net(tok.clone())),
            _ if device.is_none() => device = Some(tok.clone()),
            _ => return Err(bad_net(tok.clone())),
        }
    }
    Ok(NetAction::RuleList {
        device: device.ok_or(missing_net("<device>"))?,
        json,
    })
}

fn parse_rule_clear(args: &[String]) -> Result<NetAction, SimctlParseError> {
    let mut device = None;
    let mut rule_id = None;
    let mut json = false;
    let mut i = 0_usize;
    while let Some(tok) = args.get(i).map(String::as_str) {
        match tok {
            "-j" | "--json" => json = true,
            "--id" => {
                i += 1;
                rule_id = Some(req_net(args, i, "<id>")?.to_owned());
            }
            _ if tok.starts_with('-') => return Err(bad_net(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_net(tok.to_owned())),
        }
        i += 1;
    }
    Ok(NetAction::RuleClear {
        device: device.ok_or(missing_net("<device>"))?,
        rule_id,
        json,
    })
}

fn parse_capture(args: &[String]) -> Result<NetAction, SimctlParseError> {
    let mut device = None;
    let mut method = None;
    let mut url = None;
    let mut status = 200_u16;
    let mut latency_ms = 0_u64;
    let mut enabled = None;
    let mut clear = false;
    let mut json = false;
    let mut i = 0_usize;
    while let Some(tok) = args.get(i).map(String::as_str) {
        match tok {
            "-j" | "--json" => json = true,
            "--method" => {
                i += 1;
                method = Some(req_net(args, i, "<method>")?.to_ascii_uppercase());
            }
            "--url" => {
                i += 1;
                url = Some(req_net(args, i, "<url>")?.to_owned());
            }
            "--status" => {
                i += 1;
                status = parse_u16_net(req_net(args, i, "<status>")?)?;
            }
            "--start" | "--stop" if enabled.is_none() => enabled = Some(tok == "--start"),
            "--clear" => clear = true,
            "--latency-ms" => {
                i += 1;
                latency_ms = parse_u64_net(req_net(args, i, "<latency_ms>")?, "--latency-ms")?;
            }
            _ if tok.starts_with('-') => return Err(bad_net(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_net(tok.to_owned())),
        }
        i += 1;
    }
    if (enabled.is_some() || clear) && url.is_some() {
        return Err(bad_net("capture controls cannot append --url".into()));
    }
    let entry = url.map(|u| NetCaptureEntry {
        timestamp_ms: now_unix_ms(),
        method: method.unwrap_or_else(|| "GET".to_owned()),
        url: u,
        status,
        latency_ms,
        req_bytes: 0,
        resp_bytes: 0,
        matched_rule_id: None,
        fault: None,
    });
    Ok(NetAction::Capture {
        device: device.ok_or(missing_net("<device>"))?,
        entry,
        enabled,
        clear,
        json,
    })
}

fn parse_export_har(args: &[String]) -> Result<NetAction, SimctlParseError> {
    let mut device = None;
    let mut output = None;
    let mut input = None;
    let mut json = false;
    let mut i = 0_usize;
    while let Some(tok) = args.get(i).map(String::as_str) {
        match tok {
            "-j" | "--json" => json = true,
            "-o" | "--output" => {
                i += 1;
                output = Some(PathBuf::from(req_net(args, i, "<out.har>")?));
            }
            "-i" | "--input" => {
                i += 1;
                input = Some(PathBuf::from(req_net(args, i, "<capture.jsonl>")?));
            }
            _ if tok.starts_with('-') => return Err(bad_net(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_net(tok.to_owned())),
        }
        i += 1;
    }
    Ok(NetAction::ExportHar {
        device: device.ok_or(missing_net("<device>"))?,
        output: output.ok_or(missing_net("-o <out.har>"))?,
        input,
        json,
    })
}

fn parse_simulate(args: &[String]) -> Result<NetAction, SimctlParseError> {
    let mut device = None;
    let mut method = "GET".to_owned();
    let mut url = None;
    let mut seq = 0_u64;
    let mut json = false;
    let mut i = 0_usize;
    while let Some(tok) = args.get(i).map(String::as_str) {
        match tok {
            "-j" | "--json" => json = true,
            "--method" => {
                i += 1;
                method = req_net(args, i, "<method>")?.to_ascii_uppercase();
            }
            "--url" => {
                i += 1;
                url = Some(req_net(args, i, "<url>")?.to_owned());
            }
            "--seq" => {
                i += 1;
                seq = parse_u64_net(req_net(args, i, "<seq>")?, "--seq")?;
            }
            _ if tok.starts_with('-') => return Err(bad_net(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_net(tok.to_owned())),
        }
        i += 1;
    }
    Ok(NetAction::Simulate {
        device: device.ok_or(missing_net("<device>"))?,
        method,
        url: url.ok_or(missing_net("--url <url>"))?,
        seq,
        json,
    })
}

fn parse_rule_action(raw: &str) -> Result<NetRuleAction, SimctlParseError> {
    match raw {
        "mock" => Ok(NetRuleAction::Mock),
        "delay" => Ok(NetRuleAction::Delay),
        "drop" => Ok(NetRuleAction::Drop),
        "offline" => Ok(NetRuleAction::Offline),
        "reset" => Ok(NetRuleAction::Reset),
        "pass" => Ok(NetRuleAction::Pass),
        _ => Err(bad_net(format!("--action {raw}"))),
    }
}

fn parse_u16_net(raw: &str) -> Result<u16, SimctlParseError> {
    raw.parse::<u16>()
        .map_err(|_| bad_net(format!("--status {raw}")))
}

fn parse_u64_net(raw: &str, flag: &str) -> Result<u64, SimctlParseError> {
    raw.parse::<u64>()
        .map_err(|_| bad_net(format!("{flag} {raw}")))
}

fn req_net<'a>(
    args: &'a [String],
    idx: usize,
    arg: &'static str,
) -> Result<&'a str, SimctlParseError> {
    args.get(idx)
        .map(String::as_str)
        .ok_or_else(|| missing_net(arg))
}

fn bad_net(flag: String) -> SimctlParseError {
    SimctlParseError::UnknownFlag {
        subcommand: "net",
        flag,
    }
}

const fn missing_net(arg: &'static str) -> SimctlParseError {
    SimctlParseError::MissingArg {
        subcommand: "net",
        arg,
    }
}

/// Execute [`NetAction`].
#[must_use]
pub fn exec_net(ctx: &SimctlContext, action: &NetAction) -> SimctlOutcome {
    match action {
        NetAction::RuleAdd { device, rule, json } => exec_rule_add(ctx, device, rule, *json),
        NetAction::RuleList { device, json } => exec_rule_list(ctx, device, *json),
        NetAction::RuleClear {
            device,
            rule_id,
            json,
        } => exec_rule_clear(ctx, device, rule_id.as_deref(), *json),
        NetAction::Capture {
            device,
            entry,
            enabled,
            clear,
            json,
        } => exec_capture(ctx, device, entry.as_ref(), *enabled, *clear, *json),
        NetAction::ExportHar {
            device,
            output,
            input,
            json,
        } => exec_export_har(ctx, device, output, input.as_deref(), *json),
        NetAction::Simulate {
            device,
            method,
            url,
            seq,
            json,
        } => exec_simulate(ctx, device, method, url, *seq, *json),
    }
}

struct NetPaths {
    rules: PathBuf,
    ledger: PathBuf,
    enabled: PathBuf,
    booted: bool,
    session: Option<SessionRecord>,
}

fn resolve_device_net_paths(ctx: &SimctlContext, device: &str) -> Result<NetPaths, SimctlOutcome> {
    // Reconciliation deletes unreachable sessions. Keep the recorded socket
    // directory available for explicit devices even while serve-sim is down.
    let (set, flags) = if device == "booted" {
        let state = load_reconciled_state(ctx).map_err(|e| SimctlOutcome::err(1, e))?;
        (state.set, state.booted_flags)
    } else {
        (
            load_device_set(&ctx.paths).map_err(|e| SimctlOutcome::err(1, e))?,
            Vec::new(),
        )
    };
    let dev = resolve_device(&set.devices, &flags, device)
        .map_err(|(code, msg)| SimctlOutcome::err(code, msg))?;
    let net_dir = device_layout(&ctx.paths, &dev.udid).device_dir.join("net");
    Ok(NetPaths {
        rules: net_dir.join("xsim-net-rules.json"),
        ledger: net_dir.join("xsim-net-capture.jsonl"),
        enabled: net_dir.join("xsim-net-capture-enabled"),
        booted: device == "booted",
        session: load_session_record(&ctx.paths, &dev.udid)
            .map_err(|e| SimctlOutcome::err(1, e))?,
    })
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove {}: {e}", path.display())),
    }
}

fn publish(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("missing network state directory")?;
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let tmp = parent.join(format!(".net-{}", generate_uuid_v4_upper()?));
    let mut file =
        fs::File::create_new(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    if let Err(e) = file
        .write_all(bytes)
        .and_then(|()| file.set_permissions(fs::Permissions::from_mode(0o644)))
        .and_then(|()| fs::rename(&tmp, path))
    {
        drop(fs::remove_file(tmp));
        return Err(format!("publish {}: {e}", path.display()));
    }
    Ok(())
}

impl NetPaths {
    fn sync(&self) -> Result<(), String> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        let sock = session.socket_dir.join("serve.sock");
        if sock.exists() && (self.booted || is_session_live(session)) {
            // Older daemons may reject this route. Always publish directly too.
            drop(unix_http_post(&sock, "/net/sync", b"{}"));
        }
        let flag = session.socket_dir.join("net-active");
        if self.enabled.try_exists().map_err(|e| e.to_string())?
            || !load_rules(&self.rules)?.rules.is_empty()
        {
            publish(&flag, b"")
        } else {
            remove_if_present(&flag)
        }
    }

    fn control_capture(&self, enabled: Option<bool>, clear: bool) -> Result<(), String> {
        if let Some(start) = enabled {
            if start {
                publish(&self.enabled, b"")?;
            } else {
                remove_if_present(&self.enabled)?;
            }
        }
        if clear {
            remove_if_present(&self.ledger)?;
        }
        self.sync()
    }
}

fn load_rules(path: &Path) -> Result<NetRuleSet, String> {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(NetRuleSet::default()),
        Err(err) => Err(format!("read {}: {err}", path.display())),
    }
}

fn update_rules(
    paths: &NetPaths,
    mutate: impl FnOnce(&mut Vec<NetMockRule>),
) -> Result<NetRuleSet, String> {
    let dir = paths
        .rules
        .parent()
        .ok_or("missing network state directory")?;
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let _guard = lock_file(&paths.rules.with_extension("lock"))?;
    let mut set = load_rules(&paths.rules)?;
    mutate(&mut set.rules);
    let bytes = serde_json::to_vec_pretty(&set).map_err(|e| format!("encode rules: {e}"))?;
    publish(&paths.rules, &bytes)?;
    paths.sync()?;
    Ok(set)
}

fn exec_rule_add(
    ctx: &SimctlContext,
    device: &str,
    rule: &NetMockRule,
    json: bool,
) -> SimctlOutcome {
    let paths = match resolve_device_net_paths(ctx, device) {
        Ok(p) => p,
        Err(out) => return out,
    };
    let set = match update_rules(&paths, |rules| {
        rules.retain(|r| r.id != rule.id);
        rules.push(rule.clone());
    }) {
        Ok(set) => set,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if json {
        return json_outcome(&set);
    }
    SimctlOutcome::ok_text(format!(
        "Added net rule {} (total {})\n",
        rule.id,
        set.rules.len()
    ))
}

fn exec_rule_list(ctx: &SimctlContext, device: &str, json: bool) -> SimctlOutcome {
    let paths = match resolve_device_net_paths(ctx, device) {
        Ok(p) => p,
        Err(out) => return out,
    };
    let set = match load_rules(&paths.rules) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if json {
        return json_outcome(&set);
    }
    let lines: Vec<String> = set
        .rules
        .iter()
        .map(|r| format!("{} {:?} {} -> {}", r.id, r.action, r.url_pattern, r.status))
        .collect();
    let out = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    SimctlOutcome::ok_text(out)
}

fn exec_rule_clear(
    ctx: &SimctlContext,
    device: &str,
    rule_id: Option<&str>,
    json: bool,
) -> SimctlOutcome {
    let paths = match resolve_device_net_paths(ctx, device) {
        Ok(p) => p,
        Err(out) => return out,
    };
    let set = match update_rules(&paths, |rules| match rule_id {
        Some(id) => rules.retain(|r| r.id != id),
        None => rules.clear(),
    }) {
        Ok(set) => set,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if json {
        return json_outcome(&set);
    }
    SimctlOutcome::ok_text(format!("Remaining rules: {}\n", set.rules.len()))
}

fn append_capture_entry(path: &Path, entry: &NetCaptureEntry) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let mut fh = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut line = serde_json::to_vec(entry).map_err(|e| format!("encode capture: {e}"))?;
    line.push(b'\n');
    fh.lock()
        .and_then(|()| fh.write_all(&line))
        .map_err(|e| format!("write capture: {e}"))
}

/// Read all capture entries from a device JSONL ledger.
///
/// # Errors
/// Returns an error string when reading or parsing a line fails.
pub fn load_capture_entries(path: &Path) -> Result<Vec<NetCaptureEntry>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let parsed: NetCaptureEntry =
            serde_json::from_str(line).map_err(|e| format!("parse capture line: {e}"))?;
        out.push(parsed);
    }
    Ok(out)
}

fn exec_capture(
    ctx: &SimctlContext,
    device: &str,
    entry: Option<&NetCaptureEntry>,
    enabled: Option<bool>,
    clear: bool,
    json: bool,
) -> SimctlOutcome {
    let paths = match resolve_device_net_paths(ctx, device) {
        Ok(p) => p,
        Err(out) => return out,
    };
    if (enabled.is_some() || clear)
        && let Err(err) = paths.control_capture(enabled, clear)
    {
        return SimctlOutcome::err(1, err);
    }
    if let Some(ev) = entry
        && let Err(err) = append_capture_entry(&paths.ledger, ev)
    {
        return SimctlOutcome::err(1, err);
    }
    let list = match load_capture_entries(&paths.ledger) {
        Ok(v) => v,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if json {
        return json_outcome(&list);
    }
    SimctlOutcome::ok_text(format!("captured_requests={}\n", list.len()))
}

fn exec_export_har(
    ctx: &SimctlContext,
    device: &str,
    output: &Path,
    input: Option<&Path>,
    json: bool,
) -> SimctlOutcome {
    let paths = match resolve_device_net_paths(ctx, device) {
        Ok(p) => p,
        Err(out) => return out,
    };
    let cap_path = input.unwrap_or(&paths.ledger);
    let entries = match load_capture_entries(cap_path) {
        Ok(v) => v,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let har = build_har_json(&entries);
    let rendered = match serde_json::to_vec_pretty(&har) {
        Ok(bytes) => bytes,
        Err(err) => return SimctlOutcome::err(1, format!("serialize HAR: {err}")),
    };
    if let Err(err) = write_atomic(output, &rendered) {
        return SimctlOutcome::err(1, err);
    }
    if json {
        return json_outcome(
            &json!({"entries": entries.len(), "output": output.display().to_string()}),
        );
    }
    SimctlOutcome::ok_text(format!(
        "Exported {} HAR entries to {}\n",
        entries.len(),
        output.display()
    ))
}

fn exec_simulate(
    ctx: &SimctlContext,
    device: &str,
    method: &str,
    url: &str,
    seq: u64,
    json: bool,
) -> SimctlOutcome {
    let paths = match resolve_device_net_paths(ctx, device) {
        Ok(p) => p,
        Err(out) => return out,
    };
    let set = match load_rules(&paths.rules) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let decision = evaluate_request(&set.rules, method, url, seq);
    let entry = NetCaptureEntry {
        timestamp_ms: now_unix_ms(),
        method: method.to_owned(),
        url: url.to_owned(),
        status: decision.status,
        latency_ms: decision.delay_ms,
        req_bytes: 0,
        resp_bytes: decision.body.as_deref().map_or(0, str::len),
        matched_rule_id: decision.matched_rule_id.clone(),
        fault: decision
            .fault_triggered
            .then(|| format!("{:?}", decision.action).to_ascii_lowercase()),
    };
    if let Err(err) = append_capture_entry(&paths.ledger, &entry) {
        return SimctlOutcome::err(1, err);
    }
    if json {
        return json_outcome(&decision);
    }
    SimctlOutcome::ok_text(format!(
        "action={:?} status={} fault={}\n",
        decision.action, decision.status, decision.fault_triggered
    ))
}

/// Evaluate an HTTP request against declarative rules deterministically (`*` and `?` globs).
#[must_use]
pub fn evaluate_request(rules: &[NetMockRule], method: &str, url: &str, seq: u64) -> NetDecision {
    for rule in rules {
        if let Some(m) = rule.method.as_deref()
            && !m.eq_ignore_ascii_case(method)
        {
            continue;
        }
        if !matches_url_glob(&rule.url_pattern, url) {
            continue;
        }
        let triggered = match rule.action {
            NetRuleAction::Drop | NetRuleAction::Offline | NetRuleAction::Reset => {
                should_trigger_fault(rule, url, seq)
            }
            NetRuleAction::Mock | NetRuleAction::Delay | NetRuleAction::Pass => false,
        };
        let eff_status = if triggered { 0 } else { rule.status };
        return NetDecision {
            matched_rule_id: Some(rule.id.clone()),
            action: rule.action,
            status: eff_status,
            delay_ms: rule.delay_ms,
            headers: rule.headers.clone(),
            body: rule.body.clone(),
            fault_triggered: triggered,
        };
    }
    NetDecision {
        matched_rule_id: None,
        action: NetRuleAction::Pass,
        status: 200,
        delay_ms: 0,
        headers: BTreeMap::new(),
        body: None,
        fault_triggered: false,
    }
}

fn should_trigger_fault(rule: &NetMockRule, url: &str, seq: u64) -> bool {
    if rule.fault_rate_pct == 0 {
        return false;
    }
    if rule.fault_rate_pct >= 100 {
        return true;
    }
    let mut hash = seq.wrapping_mul(37);
    for b in url.bytes() {
        hash = hash.wrapping_mul(131).wrapping_add(u64::from(b));
    }
    (hash % 100) < u64::from(rule.fault_rate_pct)
}

/// Match `pattern` (`*` any chars, `?` single char) against `text` iteratively.
#[must_use]
pub fn matches_url_glob(pattern: &str, text: &str) -> bool {
    let pat = pattern.as_bytes();
    let haystack = text.as_bytes();
    let (mut p_idx, mut t_idx) = (0_usize, 0_usize);
    let (mut star_idx, mut match_idx) = (None, 0_usize);
    while t_idx < haystack.len() {
        let p_ch = pat.get(p_idx).copied();
        let t_ch = haystack.get(t_idx).copied();
        if p_ch == Some(b'?') || p_ch != Some(b'*') && p_ch == t_ch {
            p_idx += 1;
            t_idx += 1;
        } else if p_ch == Some(b'*') {
            star_idx = Some(p_idx);
            match_idx = t_idx;
            p_idx += 1;
        } else if let Some(s) = star_idx {
            p_idx = s + 1;
            match_idx += 1;
            t_idx = match_idx;
        } else {
            return false;
        }
    }
    while pat.get(p_idx).copied() == Some(b'*') {
        p_idx += 1;
    }
    p_idx == pat.len()
}

// Split Unix days into Gregorian 400-year eras starting in March, keeping
// leap days at the end of the year. 719468 days separate that epoch and 1970.
fn utc_timestamp(ms: u64) -> String {
    let days = ms / 86_400_000 + 719_468;
    let era = days / 146_097;
    let day = days % 146_097;
    let year = (day - day / 1460 + day / 36524 - day / 146_096) / 365;
    let ordinal = day - (365 * year + year / 4 - year / 100);
    let march_month = (5 * ordinal + 2) / 153;
    let date = ordinal - (153 * march_month + 2) / 5 + 1;
    let month = (march_month + 2) % 12 + 1;
    let year = era * 400 + year + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000 % 24,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Build a HAR 1.2 archive JSON object from captured transactions.
#[must_use]
pub fn build_har_json(entries: &[NetCaptureEntry]) -> serde_json::Value {
    let har_entries: Vec<serde_json::Value> = entries
        .iter()
        .map(|ev| {
            json!({
                "startedDateTime": utc_timestamp(ev.timestamp_ms),
                "time": ev.latency_ms,
                "cache": {},
                "timings": {"send": 0, "wait": ev.latency_ms, "receive": 0},
                "request": {
                    "method": ev.method,
                    "url": ev.url,
                    "httpVersion": "HTTP/1.1",
                    "headers": [], "cookies": [], "queryString": [], "headersSize": -1,
                    "bodySize": ev.req_bytes,
                },
                "response": {
                    "status": ev.status,
                    "statusText": if ev.fault.is_some() { "FaultInjected" } else { "OK" },
                    "httpVersion": "HTTP/1.1",
                    "headers": [], "cookies": [], "headersSize": -1, "redirectURL": "",
                    "content": {"size": ev.resp_bytes, "mimeType": ""},
                    "bodySize": ev.resp_bytes,
                },
                "_xsimRuleId": ev.matched_rule_id,
                "_xsimFault": ev.fault,
            })
        })
        .collect();
    json!({
        "log": {
            "version": "1.2",
            "creator": { "name": "xsim-simctl", "version": "1.0" },
            "entries": har_entries,
        }
    })
}

/// Serve one HTTP request over a local [`TcpListener`] applying [`evaluate_request`] rules.
///
/// # Errors
/// Returns an error string when accepting or reading from the socket fails.
pub fn serve_one_mock_http(
    listener: &TcpListener,
    rules: &[NetMockRule],
    seq: u64,
) -> Result<(), String> {
    let (mut stream, _) = listener
        .accept()
        .map_err(|e| format!("accept mock HTTP: {e}"))?;
    handle_loopback_http(&mut stream, rules, seq)
}

fn handle_loopback_http(
    stream: &mut TcpStream,
    rules: &[NetMockRule],
    seq: u64,
) -> Result<(), String> {
    let mut buf = [0_u8; 4096];
    let n = stream
        .read(&mut buf)
        .map_err(|e| format!("read HTTP: {e}"))?;
    let line = std::str::from_utf8(buf.get(..n).unwrap_or(&[]))
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("GET / HTTP/1.1");
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");
    let decision = evaluate_request(rules, method, path, seq);
    if decision.delay_ms > 0 {
        thread::sleep(Duration::from_millis(decision.delay_ms.min(2_000)));
    }
    if decision.fault_triggered {
        drop(stream.shutdown(std::net::Shutdown::Both));
        return Ok(());
    }
    let body = decision.body.unwrap_or_default();
    let resp = format!(
        "HTTP/1.1 {} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        decision.status,
        body.len()
    );
    stream
        .write_all(resp.as_bytes())
        .map_err(|e| format!("write HTTP resp: {e}"))
}

fn now_unix_ms() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}
