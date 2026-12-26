#![forbid(unsafe_code)]
//! Swift-aware simulator LLDB attach over a clean-room GDB Remote Serial Protocol (RSP) v1 stub.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, resolve_booted_session};
use crate::store::SessionRecord;
use crate::{EXIT_USAGE, SimctlCommand, SimctlParseError};

/// Target architecture emulated or inspected over GDB RSP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugArch {
    X86_64,
    Arm64,
}

impl DebugArch {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Arm64 => "arm64",
        }
    }

    #[must_use]
    pub const fn reg_count(self) -> usize {
        match self {
            Self::X86_64 => 24,
            Self::Arm64 => 34,
        }
    }
}

/// Mach-O header metadata carried with a loaded image for LLDB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachHeaderInfo {
    pub magic: u32,
    pub cputype: u32,
    pub cpusubtype: u32,
    pub filetype: u32,
}

/// Mach-O `LC_SEGMENT_64` descriptor reported to LLDB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachSegmentInfo {
    pub name: String,
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: u32,
    pub initprot: u32,
}

/// Loaded Mach-O image record reported via `qXfer:libraries-svr4:read` and `jGetLoadedDynamicLibrariesInfos`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedImage {
    pub name: String,
    pub base_addr: u64,
    pub slide: u64,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub mach_header: Option<MachHeaderInfo>,
    #[serde(default)]
    pub segments: Vec<MachSegmentInfo>,
}

/// Parsed `simctl debugserver` subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugServerAction {
    Probe {
        device: String,
        pid: Option<u32>,
        bundle_id: Option<String>,
        arch: DebugArch,
        json: bool,
    },
    LldbConfig {
        device: String,
        port: u16,
        binary: Option<PathBuf>,
        arch: DebugArch,
        out: Option<PathBuf>,
        json: bool,
    },
    Serve {
        device: String,
        pid: Option<u32>,
        bundle_id: Option<String>,
        listen: String,
        arch: DebugArch,
        max_packets: usize,
        json: bool,
    },
}

/// Parse `simctl debugserver <probe|lldb-config|serve> ...`.
///
/// # Errors
/// Returns [`SimctlParseError`] on missing args or invalid flags.
pub fn parse_debugserver(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((action, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "debugserver",
            arg: "<probe|lldb-config|serve>",
        });
    };
    let parsed = match action.as_str() {
        "probe" => parse_dbg_serve(rest, true)?,
        "lldb-config" => parse_dbg_lldb_config(rest)?,
        "serve" => parse_dbg_serve(rest, false)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "debugserver",
                flag: action.clone(),
            });
        }
    };
    Ok(SimctlCommand::DebugServer { action: parsed })
}

fn parse_dbg_lldb_config(args: &[String]) -> Result<DebugServerAction, SimctlParseError> {
    let mut device = None;
    let mut port = 2158_u16;
    let mut binary = None;
    let mut arch = DebugArch::X86_64;
    let mut out = None;
    let mut json = false;
    let mut i = 0_usize;
    while let Some(tok) = args.get(i).map(String::as_str) {
        match tok {
            "-j" | "--json" => json = true,
            "--port" => {
                i += 1;
                let raw = req_dbg(args, i, "<port>")?;
                port = raw
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| p >= 1)
                    .ok_or_else(|| bad_dbg(format!("--port {raw}")))?;
            }
            "--binary" => {
                i += 1;
                binary = Some(PathBuf::from(req_dbg(args, i, "<app_binary>")?));
            }
            "--arch" => {
                i += 1;
                arch = parse_arch_tok(req_dbg(args, i, "<x86_64|arm64>")?)?;
            }
            "-o" | "--out" => {
                i += 1;
                out = Some(PathBuf::from(req_dbg(args, i, "<lldb_script>")?));
            }
            _ if tok.starts_with('-') => return Err(bad_dbg(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_dbg(tok.to_owned())),
        }
        i += 1;
    }
    Ok(DebugServerAction::LldbConfig {
        device: device.ok_or(missing_dbg("<device>"))?,
        port,
        binary,
        arch,
        out,
        json,
    })
}

fn parse_pid(raw: &str) -> Result<u32, SimctlParseError> {
    raw.parse::<u32>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| bad_dbg(format!("--pid {raw}")))
}

fn parse_dbg_serve(args: &[String], probe: bool) -> Result<DebugServerAction, SimctlParseError> {
    let mut device = None;
    let mut listen = "127.0.0.1:0".to_owned();
    let mut arch = DebugArch::X86_64;
    let mut max_packets = None;
    let mut pid = None;
    let mut bundle_id = None;
    let mut json = false;
    let mut i = 0_usize;
    while let Some(tok) = args.get(i).map(String::as_str) {
        match tok {
            "-j" | "--json" => json = true,
            "--pid" if pid.is_none() && bundle_id.is_none() => {
                i += 1;
                let raw = req_dbg(args, i, "<pid>")?;
                pid = Some(parse_pid(raw)?);
            }
            "--bundle-id" if pid.is_none() && bundle_id.is_none() => {
                i += 1;
                let raw = req_dbg(args, i, "<bundle-id>")?;
                if raw.is_empty() || raw.starts_with('-') {
                    return Err(bad_dbg(raw.to_owned()));
                }
                bundle_id = Some(raw.to_owned());
            }
            "--listen" if !probe => {
                i += 1;
                req_dbg(args, i, "<host:port>")?.clone_into(&mut listen);
            }
            "--arch" => {
                i += 1;
                arch = parse_arch_tok(req_dbg(args, i, "<x86_64|arm64>")?)?;
            }
            "--max-packets" if !probe => {
                i += 1;
                let raw = req_dbg(args, i, "<max_packets>")?;
                max_packets = Some(
                    raw.parse::<usize>()
                        .ok()
                        .ok_or_else(|| bad_dbg(format!("--max-packets {raw}")))?,
                );
            }
            _ if tok.starts_with('-') => return Err(bad_dbg(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_dbg(tok.to_owned())),
        }
        i += 1;
    }
    let device = device.ok_or(missing_dbg("<device>"))?;
    if probe {
        return Ok(DebugServerAction::Probe {
            device,
            pid,
            bundle_id,
            arch,
            json,
        });
    }
    let live = pid.is_some() || bundle_id.is_some();
    let max_packets = max_packets.unwrap_or(if live { 0 } else { 64 });
    Ok(DebugServerAction::Serve {
        device,
        pid,
        bundle_id,
        listen,
        arch,
        max_packets,
        json,
    })
}

fn parse_arch_tok(raw: &str) -> Result<DebugArch, SimctlParseError> {
    match raw {
        "x86_64" => Ok(DebugArch::X86_64),
        "arm64" | "aarch64" => Ok(DebugArch::Arm64),
        _ => Err(bad_dbg(format!("--arch {raw}"))),
    }
}

fn req_dbg<'a>(
    args: &'a [String],
    idx: usize,
    arg: &'static str,
) -> Result<&'a str, SimctlParseError> {
    args.get(idx)
        .map(String::as_str)
        .ok_or_else(|| missing_dbg(arg))
}

fn bad_dbg(flag: String) -> SimctlParseError {
    SimctlParseError::UnknownFlag {
        subcommand: "debugserver",
        flag,
    }
}

const fn missing_dbg(arg: &'static str) -> SimctlParseError {
    SimctlParseError::MissingArg {
        subcommand: "debugserver",
        arg,
    }
}

/// Execute [`DebugServerAction`].
#[must_use]
pub fn exec_debugserver(ctx: &SimctlContext, action: &DebugServerAction) -> SimctlOutcome {
    match action {
        DebugServerAction::Probe {
            device,
            arch,
            json,
            pid,
            bundle_id,
        } => exec_probe(ctx, device, *arch, *json, (*pid, bundle_id.as_deref())),
        DebugServerAction::LldbConfig {
            device,
            port,
            binary,
            arch,
            out,
            json,
        } => exec_lldb_config(
            ctx,
            device,
            *port,
            binary.as_deref(),
            *arch,
            out.as_deref(),
            *json,
        ),
        DebugServerAction::Serve {
            device,
            listen,
            arch,
            max_packets,
            pid,
            bundle_id,
            json,
        } => exec_serve(
            ctx,
            device,
            listen,
            *arch,
            *max_packets,
            *json,
            (*pid, bundle_id.as_deref()),
        ),
    }
}

fn exec_probe(
    ctx: &SimctlContext,
    device: &str,
    arch: DebugArch,
    json_out: bool,
    selector: Selector<'_>,
) -> SimctlOutcome {
    let (dev, rec, _rts) = match resolve_booted_session(ctx, device) {
        Ok(t) => t,
        Err(out) => return out,
    };
    let pid = rec.container_pid.unwrap_or(0);
    let mut target = RspTargetState::new(pid, arch);
    let mut session = match RspSession::open(&mut target, &rec, selector) {
        Ok(s) => s,
        Err(e) => return SimctlOutcome::err(1, e),
    };
    let attached_pid = session.backend.as_ref().map(|_| session.state.pid);
    let threads = if attached_pid.is_some() {
        session.threads.clone()
    } else {
        Vec::new()
    };
    if let Err(e) = session.close(false) {
        return SimctlOutcome::err(1, e);
    }

    let payload = json!({
        "udid": dev.udid,
        "pid": pid,
        "attached_pid":attached_pid, "threads":threads,"attach_supported":attached_pid.is_some(),
        "arch": arch.as_str(),
        "ostype": "iossimulator",
        "protocol": "gdb-rsp-v1",
        "swift_demangle": ctx.env_vars.get("PATH").into_iter()
            .flat_map(std::env::split_paths)
            .chain(ctx.env_vars.get("HOME").map(|home| PathBuf::from(home).join(".local/share/mise/shims")))
            .any(|dir| dir.join("swift-demangle").metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)),
    });
    if json_out {
        return json_outcome(&payload);
    }
    let udid = &dev.udid;
    let arch_str = arch.as_str();
    SimctlOutcome::ok_text(format!(
        "debugserver ready udid={udid} pid={pid} arch={arch_str} attached_pid={attached_pid:?} threads={threads:?} attach_supported={}\n",
        attached_pid.is_some()
    ))
}

fn exec_lldb_config(
    ctx: &SimctlContext,
    device: &str,
    port: u16,
    binary: Option<&Path>,
    arch: DebugArch,
    out: Option<&Path>,
    json_out: bool,
) -> SimctlOutcome {
    let (dev, _rec, _rts) = match resolve_booted_session(ctx, device) {
        Ok(t) => t,
        Err(err_out) => return err_out,
    };
    let cmds = render_lldb_attach_script(port, binary, arch);
    if let Some(dest) = out
        && let Err(err) = fs::write(dest, &cmds)
    {
        return SimctlOutcome::err(1, format!("write {}: {err}", dest.display()));
    }
    if json_out {
        return json_outcome(&json!({
            "udid": dev.udid,
            "port": port,
            "arch": arch.as_str(),
            "commands": cmds.lines().collect::<Vec<_>>(),
        }));
    }
    SimctlOutcome::ok_text(cmds)
}

fn exec_serve(
    ctx: &SimctlContext,
    device: &str,
    listen: &str,
    arch: DebugArch,
    max_packets: usize,
    json_out: bool,
    selector: Selector<'_>,
) -> SimctlOutcome {
    let (_dev, rec, _rts) = match resolve_booted_session(ctx, device) {
        Ok(t) => t,
        Err(err_out) => return err_out,
    };
    let listener = match TcpListener::bind(listen) {
        Ok(l) => l,
        Err(err) => return SimctlOutcome::err(EXIT_USAGE, format!("bind RSP {listen}: {err}")),
    };
    let bound = listener
        .local_addr()
        .map_or_else(|_| listen.to_owned(), |a| a.to_string());
    let mut target = RspTargetState::new(rec.container_pid.unwrap_or(1), arch);
    let mut session = match RspSession::open(&mut target, &rec, selector) {
        Ok(s) => s,
        Err(e) => return SimctlOutcome::err(1, e),
    };
    if session.backend.is_some()
        && let Err(e) = writeln!(
            io::stderr().lock(),
            "debugserver listening on {bound} pid={}",
            session.state.pid
        )
    {
        return SimctlOutcome::err(1, format!("report debugserver address: {e}"));
    }
    let served_packets = match serve_session(&listener, &mut session, max_packets) {
        Ok(n) => n,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if json_out {
        return json_outcome(&json!({
            "listen": bound,
            "packets_served": served_packets,
            "killed": session.state.killed,
        }));
    }
    SimctlOutcome::ok_text(format!(
        "RSP session closed listen={bound} packets={served_packets}\n"
    ))
}

/// Render an `lldb` remote-iOS-simulator attach command script.
#[must_use]
pub fn render_lldb_attach_script(port: u16, binary: Option<&Path>, arch: DebugArch) -> String {
    let mut lines = vec![
        "platform select remote-ios".to_owned(),
        format!("settings set target.default-arch {}", arch.as_str()),
    ];
    if let Some(bin) = binary {
        lines.push(format!("target create \"{}\"", bin.display()));
    }
    // The names of Apple's libraries come from the memory of the program. With large reads LLDB gets them faster, and
    // with its index cache only once.
    lines.push("settings set target.process.memory-cache-line-size 65536".to_owned());
    lines.push("settings set symbols.enable-lldb-index-cache true".to_owned());
    lines.push(format!("gdb-remote 127.0.0.1:{port}"));
    format!("{}\n", lines.join("\n"))
}

/// Encode a clean GDB RSP frame (`$<payload>#<2-hex-checksum>`).
#[must_use]
pub fn encode_rsp_packet(payload: &str) -> Vec<u8> {
    let mut sum = 0_u8;
    for b in payload.as_bytes() {
        sum = sum.wrapping_add(*b);
    }
    format!("${payload}#{sum:02x}").into_bytes()
}

/// Decode one `$...#cc` RSP packet (skipping leading `+`/`-` ACKs), returning `(payload, total_consumed)`.
///
/// # Errors
/// Returns an error string when framing or the 8-bit checksum mismatches.
pub fn decode_rsp_packet(raw: &[u8]) -> Result<(&str, usize), String> {
    let Some(dollar_pos) = raw.iter().position(|&b| b == b'$') else {
        return Err("missing '$' RSP packet start marker".to_owned());
    };
    let rest = raw.get(dollar_pos + 1..).unwrap_or(&[]);
    let Some(hash_rel) = rest.iter().position(|&b| b == b'#') else {
        return Err("missing '#' RSP checksum delimiter".to_owned());
    };
    let payload_bytes = rest.get(..hash_rel).unwrap_or(&[]);
    let chk_bytes = rest
        .get(hash_rel + 1..hash_rel + 3)
        .ok_or_else(|| "truncated 2-byte RSP checksum".to_owned())?;
    let chk_str = std::str::from_utf8(chk_bytes).map_err(|_| "non-UTF8 checksum".to_owned())?;
    let expected = u8::from_str_radix(chk_str, 16)
        .map_err(|_| format!("invalid hex RSP checksum `{chk_str}`"))?;
    let actual = payload_bytes
        .iter()
        .fold(0_u8, |acc, &b| acc.wrapping_add(b));
    if actual != expected {
        return Err(format!(
            "RSP checksum mismatch: expected {expected:02x}, got {actual:02x}"
        ));
    }
    let payload =
        std::str::from_utf8(payload_bytes).map_err(|_| "non-UTF8 RSP payload".to_owned())?;
    Ok((payload, dollar_pos + 1 + hash_rel + 3))
}

/// Encode bytes as lowercase hex pairs for GDB RSP register/memory transfers.
#[must_use]
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let hi = HEX.get(usize::from(byte >> 4)).copied().unwrap_or(b'0');
        let lo = HEX.get(usize::from(byte & 0x0f)).copied().unwrap_or(b'0');
        out.push(char::from(hi));
        out.push(char::from(lo));
    }
    out
}

/// Decode lowercase/uppercase hex pairs into raw bytes.
///
/// # Errors
/// Returns an error string when input has odd length or invalid hex nibbles.
pub fn decode_hex(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd hex string length".to_owned());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let pair_str = std::str::from_utf8(pair).map_err(|_| "non-UTF8 hex pair".to_owned())?;
        let val = u8::from_str_radix(pair_str, 16)
            .map_err(|_| format!("invalid hex byte `{pair_str}`"))?;
        out.push(val);
    }
    Ok(out)
}

/// In-memory + `/proc/<pid>/mem` backed GDB RSP target model.
#[derive(Debug, Clone)]
pub struct RspTargetState {
    pub pid: u32,
    pub arch: DebugArch,
    pub no_ack_mode: bool,
    pub registers: Vec<u64>,
    pub memory: BTreeMap<u64, u8>,
    pub breakpoints: BTreeSet<u64>,
    pub images: Vec<LoadedImage>,
    pub stop_signal: u8,
    pub killed: bool,
}

impl RspTargetState {
    /// Construct a fresh simulated/attached target state.
    #[must_use]
    pub fn new(pid: u32, arch: DebugArch) -> Self {
        let mut regs = vec![0_u64; arch.reg_count()];
        if let Some(sp) = regs.get_mut(7) {
            *sp = 0x7ff7_bfe0_1000;
        }
        Self {
            pid,
            arch,
            no_ack_mode: false,
            registers: regs,
            memory: BTreeMap::new(),
            breakpoints: BTreeSet::new(),
            images: vec![LoadedImage {
                name: "/System/Library/Frameworks/UIKit.framework/UIKit".to_owned(),
                base_addr: 0x1_8000_0000,
                slide: 0x0010_0000,
                uuid: None,
                mach_header: None,
                segments: Vec::new(),
            }],
            stop_signal: 5,
            killed: false,
        }
    }

    /// Seed contiguous bytes at `base_addr`.
    pub fn write_memory_slice(&mut self, base_addr: u64, bytes: &[u8]) {
        for (offset, &val) in bytes.iter().enumerate() {
            let addr = base_addr.saturating_add(u64::try_from(offset).unwrap_or(0));
            self.memory.insert(addr, val);
        }
    }

    /// Process a single RSP packet payload and emit the response packet body.
    pub fn handle_command(&mut self, cmd: &str) -> String {
        let mut session = RspSession::offline(self);
        session
            .reply(cmd, None)
            .and_then(|b| String::from_utf8(b).map_err(|e| e.to_string()))
            .unwrap_or_else(|_| "E01".to_owned())
    }
}

const HELPER: &str = include_str!("../../../runtime/ptrace_target.py");
/// Room for a table of names: `UIKit` alone has 4 MB of them.
const PACKET_SIZE: usize = 0x4_0000;
const MAX_HELPER_REPLY: u64 = 16 * 1024 * 1024;
/// LLDB reads the names of functions in hundreds of thousands of small pieces. We fetch whole blocks for it.
const BLOCK_SIZE: usize = 0x1_0000;
const MAX_BLOCKS: usize = 1024;
type Selector<'a> = (Option<u32>, Option<&'a str>);

#[derive(Debug)]
struct PtraceBackend {
    child: Child,
    reader: BufReader<ChildStdout>,
}

impl PtraceBackend {
    fn spawn(rec: &SessionRecord) -> Result<Self, String> {
        if !matches!(rec.engine.as_str(), "podman" | "docker")
            || rec.container_name.starts_with('-')
        {
            return Err("invalid container engine or name".into());
        }
        // A non-interactive Python '-' reads to EOF. Execute one quoted statement
        // interactively so the helper can keep reading JSON on the same pipe.
        let mut child = Command::new(&rec.engine)
            .args([
                "exec",
                "-i",
                &rec.container_name,
                "python3",
                "-I",
                "-q",
                "-i",
                "-u",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("launch ptrace helper: {e}"))?;
        let reader = BufReader::new(child.stdout.take().ok_or("missing helper stdout")?);
        let mut backend = Self { child, reader };
        backend.send(&format!("exec({}); raise SystemExit", json!(HELPER)))?;
        Ok(backend)
    }

    fn send(&mut self, line: &str) -> Result<(), String> {
        let pipe = self.child.stdin.as_mut().ok_or("closed helper stdin")?;
        writeln!(pipe, "{line}").map_err(|e| format!("send ptrace request: {e}"))
    }

    fn call<T: serde::de::DeserializeOwned>(&mut self, request: &Value) -> Result<T, String> {
        let mut response = self.answer(request)?;
        let value = response
            .get_mut("result")
            .ok_or("missing ptrace result")?
            .take();
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    /// The bytes come after the answer, without any encoding.
    fn read(&mut self, addr: u64, len: usize) -> Result<Vec<u8>, String> {
        let response = self.answer(&json!({"op":"read","addr":addr,"length":len}))?;
        let count = response
            .get("bytes")
            .and_then(Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| *count <= len)
            .ok_or("missing ptrace memory")?;
        let mut data = vec![0; count];
        self.reader
            .read_exact(&mut data)
            .map_err(|e| format!("read ptrace memory: {e}"))?;
        Ok(data)
    }

    fn answer(&mut self, request: &Value) -> Result<Value, String> {
        self.send(&request.to_string())?;
        let mut line = String::new();
        self.reader
            .by_ref()
            .take(MAX_HELPER_REPLY)
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if line.is_empty() {
            let mut err = String::new();
            if let Some(pipe) = self.child.stderr.take() {
                drop(pipe.take(4096).read_to_string(&mut err));
            }
            return Err(format!("ptrace helper disconnected: {err}"));
        }
        let response: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        match response.get("error") {
            Some(err) => Err(format!("ptrace: {err}")),
            None => Ok(response),
        }
    }
}

impl Drop for PtraceBackend {
    fn drop(&mut self) {
        // EOF also runs the helper's finally block on disconnect / packet limit.
        drop(self.child.stdin.take());
        drop(self.child.wait());
    }
}

#[derive(Deserialize)]
struct Attached {
    pid: u32,
    threads: Vec<u32>,
}

struct RspSession<'a> {
    state: &'a mut RspTargetState,
    backend: Option<PtraceBackend>,
    threads: Vec<u32>,
    selected: u32,
    stopped: u32,
    resume_tid: Option<u32>,
    finished: bool,
    session_dir: PathBuf,
    blocks: BTreeMap<u64, Vec<u8>>,
}

const X86_REGS: [&str; 24] = [
    "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "rsp", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15", "rip", "eflags", "cs", "ss", "ds", "es", "fs", "gs",
];

fn reg_width(arch: DebugArch, index: usize) -> usize {
    if arch == DebugArch::X86_64 && index >= 17 {
        4
    } else {
        8
    }
}

fn register_info(index: usize) -> String {
    let Some(name) = X86_REGS.get(index) else {
        return "E45".into();
    };
    let bits = reg_width(DebugArch::X86_64, index) * 8;
    let offset = index.min(17) * 8 + index.saturating_sub(17) * 4;
    let generic = match *name {
        "rip" => "generic:pc;",
        "rsp" => "generic:sp;",
        "rbp" => "generic:fp;",
        "eflags" => "generic:flags;",
        _ => "",
    };
    format!(
        "name:{name};bitsize:{bits};offset:{offset};encoding:uint;format:hex;set:General Purpose Registers;{generic}"
    )
}

fn target_xml() -> String {
    let regs = X86_REGS
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let bits = reg_width(DebugArch::X86_64, i) * 8;
            let kind = match *name {
                "rip" => "code_ptr",
                "rsp" | "rbp" => "data_ptr",
                _ => "int",
            };
            format!(r#"<reg name="{name}" bitsize="{bits}" regnum="{i}" type="{kind}"/>"#)
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        r#"<?xml version="1.0"?><!DOCTYPE target SYSTEM "gdb-target.dtd"><target version="1.0"><architecture>i386:x86-64</architecture><feature name="org.gnu.gdb.i386.core">{regs}</feature></target>"#
    )
}

fn libraries_xml(images: &[LoadedImage]) -> String {
    let entries = images
        .iter()
        .map(|img| {
            let name = img
                .name
                .replace('&', "&amp;")
                .replace('"', "&quot;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            format!(
                r#"<library name="{name}" lm="0x{:x}" l_addr="0x{:x}" l_ld="0"/>"#,
                img.base_addr, img.slide
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(r#"<library-list-svr4 version="1.0">{entries}</library-list-svr4>"#)
}

/// What a debugger asks of `jGetLoadedDynamicLibrariesInfos`.
#[derive(Deserialize)]
struct LibrariesQuery {
    solib_addresses: Option<Vec<u64>>,
    #[serde(default = "yes")]
    report_load_commands: bool,
}

const fn yes() -> bool {
    true
}

impl LibrariesQuery {
    fn parse(cmd: &str) -> Self {
        cmd.strip_prefix("jGetLoadedDynamicLibrariesInfos:")
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(Self {
                solib_addresses: None,
                report_load_commands: true,
            })
    }

    /// The debugger first asks where everything is, then for the details in smaller parts.
    fn addresses_only(&self) -> bool {
        self.solib_addresses.is_none() && !self.report_load_commands
    }
}

fn library_addresses_json(addresses: &[u64]) -> String {
    let entries: Vec<Value> = addresses
        .iter()
        .map(|addr| json!({"load_address": addr}))
        .collect();
    json!({"images": entries}).to_string()
}

fn dynamic_libraries_json(images: &[LoadedImage], query: &LibrariesQuery) -> String {
    let entries: Vec<Value> = images
        .iter()
        .filter(|img| {
            query
                .solib_addresses
                .as_ref()
                .is_none_or(|addrs| addrs.contains(&img.base_addr))
        })
        .map(|img| {
            let mut obj = serde_json::Map::new();
            obj.insert("load_address".to_owned(), json!(img.base_addr));
            obj.insert("mod_date".to_owned(), json!(0));
            obj.insert("pathname".to_owned(), json!(img.name));
            if let Some(uuid) = &img.uuid {
                obj.insert("uuid".to_owned(), json!(uuid));
            }
            if let Some(hdr) = &img.mach_header {
                obj.insert("mach_header".to_owned(), json!(hdr));
            }
            if !img.segments.is_empty() {
                obj.insert("segments".to_owned(), json!(img.segments));
            }
            Value::Object(obj)
        })
        .collect();
    json!({"images": entries}).to_string()
}

/// The host's copy of a file that the simulator names, so that the debugger finds the symbols of an app's frameworks.
/// A link that leads out of the simulator's folder does not count.
fn host_file(session: &Path, name: &str) -> Option<String> {
    let inside = Path::new(name)
        .strip_prefix(xsim_runtime::CONTAINER_SESSION_MOUNT)
        .ok()?;
    let file = session.join(inside).canonicalize().ok()?;
    (file.starts_with(session.canonicalize().ok()?) && file.is_file())
        .then(|| file.to_string_lossy().into_owned())
}

fn range(spec: &str) -> Result<(u64, usize), String> {
    let (addr, len) = spec.split_once(',').ok_or("missing length")?;
    let addr = u64::from_str_radix(addr, 16).map_err(|e| e.to_string())?;
    let len = usize::from_str_radix(len, 16).map_err(|e| e.to_string())?;
    Ok((addr, len))
}

fn transfer(data: &str, spec: &str) -> Result<String, String> {
    let (offset, len) = range(spec.trim_start_matches(':'))?;
    let start = usize::try_from(offset).map_err(|e| e.to_string())?;
    let Some(rest) = data.get(start..) else {
        return Ok("l".into());
    };
    let end = rest.floor_char_boundary(len.min(PACKET_SIZE / 2 - 1).min(rest.len()));
    let flag = if end < rest.len() { 'm' } else { 'l' };
    Ok(format!(
        "{flag}{}",
        rest.get(..end).ok_or("invalid transfer")?
    ))
}

impl<'a> RspSession<'a> {
    fn offline(state: &'a mut RspTargetState) -> Self {
        Self {
            state,
            backend: None,
            threads: vec![1],
            selected: 1,
            stopped: 1,
            resume_tid: None,
            finished: false,
            session_dir: PathBuf::new(),
            blocks: BTreeMap::new(),
        }
    }

    fn open(
        state: &'a mut RspTargetState,
        rec: &SessionRecord,
        (pid, bundle): Selector<'_>,
    ) -> Result<Self, String> {
        if pid.is_none() && bundle.is_none() {
            return Ok(Self::offline(state));
        }
        if state.arch != DebugArch::X86_64 {
            return Err("live ptrace requires x86_64".into());
        }
        let mut session = Self::attach(state, PtraceBackend::spawn(rec)?, (pid, bundle))?;
        session.session_dir.clone_from(&rec.session_dir);
        Ok(session)
    }

    fn attach(
        state: &'a mut RspTargetState,
        mut backend: PtraceBackend,
        (pid, bundle): Selector<'_>,
    ) -> Result<Self, String> {
        let mut session = Self::offline(state);
        let target: Attached =
            backend.call(&json!({"op":"attach","pid":pid,"bundle_id":bundle}))?;
        session.state.pid = target.pid;
        session.state.images.clear();
        // The attach stop belongs to the debugger. LLDB would reinject SIGSTOP.
        session.state.stop_signal = 5;
        session.threads = target.threads;
        session.selected = target.pid;
        session.stopped = target.pid;
        session.backend = Some(backend);
        Ok(session)
    }

    fn close(&mut self, kill: bool) -> Result<(), String> {
        if let Some(backend) = &mut self.backend {
            let op = if kill { "kill" } else { "detach" };
            backend.call::<()>(&json!({"op":op}))?;
        }
        self.finished = true;
        self.state.killed = kill;
        Ok(())
    }

    fn tid(&self, id: &str) -> Result<u32, String> {
        if matches!(id, "0" | "-1") {
            return Ok(self.stopped);
        }
        let tid = u32::from_str_radix(id, 16).map_err(|e| e.to_string())?;
        if !self.threads.contains(&tid) {
            return Err("unknown thread".into());
        }
        Ok(tid)
    }

    fn stop_reply(&self) -> String {
        format!(
            "T{:02x}thread:{:02x};",
            self.state.stop_signal, self.stopped
        )
    }

    fn query(&mut self, cmd: &str) -> Result<String, String> {
        let arch = self.state.arch;
        let host = match arch {
            DebugArch::X86_64 => {
                "triple:7838365f36342d6170706c652d696f73;ostype:iossimulator;vendor:apple;endian:little;ptrsize:8;cputype:16777223;cpusubtype:3;os_version:18.0.0;"
            }
            DebugArch::Arm64 => {
                "arch:arm64;ostype:iossimulator;vendor:apple;endian:little;ptrsize:8;os_version:18.0.0;"
            }
        };
        let proc_info = match arch {
            DebugArch::X86_64 => {
                "parent-pid:1;real-uid:0;real-gid:0;effective-uid:0;effective-gid:0;cputype:1000007;cpusubtype:3;triple:7838365f36342d6170706c652d696f73;ostype:iossimulator;vendor:apple;endian:little;ptrsize:8;"
            }
            DebugArch::Arm64 => {
                "parent-pid:1;real-uid:0;real-gid:0;effective-uid:0;effective-gid:0;cputype:100000c;cpusubtype:0;arch:arm64;ostype:iossimulator;vendor:apple;endian:little;ptrsize:8;"
            }
        };
        match cmd {
            "qHostInfo" => return Ok(host.into()),
            "qProcessInfo" => return Ok(format!("pid:{:x};{proc_info}", self.state.pid)),
            "qC" => return Ok(format!("QC{:x}", self.selected)),
            "qfThreadInfo" => {
                return Ok(format!(
                    "m{}",
                    self.threads
                        .iter()
                        .map(|tid| format!("{tid:x}"))
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            "qsThreadInfo" => return Ok("l".into()),
            "qOffsets" if self.backend.is_none() => return Ok("Text=0;Data=0;Bss=0".into()),
            "jGetLoadedDynamicLibrariesInfos:" => return Ok("OK".into()),
            _ => {}
        }
        if cmd.starts_with("qSupported") {
            let features = if arch == DebugArch::X86_64 {
                "qXfer:features:read+;"
            } else {
                ""
            };
            return Ok(format!(
                "PacketSize={PACKET_SIZE:x};{features}qXfer:libraries-svr4:read+;vContSupported+;QStartNoAckMode+;QThreadSuffixSupported+"
            ));
        }
        if arch == DebugArch::X86_64 {
            if let Some(idx) = cmd.strip_prefix("qRegisterInfo") {
                return Ok(register_info(
                    usize::from_str_radix(idx, 16).map_err(|e| e.to_string())?,
                ));
            }
            if let Some(spec) = cmd.strip_prefix("qXfer:features:read:target.xml:") {
                return transfer(&target_xml(), spec);
            }
        }
        self.libraries(cmd)
    }

    /// What the simulator's program has loaded. An empty answer means "not supported".
    fn libraries(&mut self, cmd: &str) -> Result<String, String> {
        if let Some(spec) = cmd.strip_prefix("qXfer:libraries-svr4:read:") {
            self.refresh_images(None)?;
            return transfer(&libraries_xml(&self.state.images), spec);
        }
        if cmd.starts_with("jGetLoadedDynamicLibrariesInfos") {
            let query = LibrariesQuery::parse(cmd);
            if query.addresses_only() {
                return Ok(library_addresses_json(&self.image_addresses()?));
            }
            self.refresh_images(query.solib_addresses.as_deref())?;
            return Ok(dynamic_libraries_json(&self.state.images, &query));
        }
        // Here LLDB finds the function that dyld calls after it has loaded something.
        if cmd == "qShlibInfoAddr"
            && let Some(backend) = &mut self.backend
            && let Some(addr) = backend.call::<Option<u64>>(&json!({"op":"image_infos"}))?
        {
            return Ok(format!("{addr:x}"));
        }
        Ok(String::new())
    }

    fn image_addresses(&mut self) -> Result<Vec<u64>, String> {
        match &mut self.backend {
            Some(backend) => backend.call(&json!({"op":"image_addresses"})),
            None => Ok(self.state.images.iter().map(|img| img.base_addr).collect()),
        }
    }

    fn refresh_images(&mut self, addresses: Option<&[u64]>) -> Result<(), String> {
        if let Some(backend) = &mut self.backend {
            self.state.images = backend.call(&json!({"op":"images","addresses":addresses}))?;
            for image in &mut self.state.images {
                if let Some(file) = host_file(&self.session_dir, &image.name) {
                    image.name = file;
                }
            }
        }
        Ok(())
    }

    fn registers(&mut self, cmd: &str, tid: u32) -> Result<String, String> {
        if let Some(backend) = &mut self.backend {
            self.state.registers = backend.call(&json!({"op":"regs","tid":tid}))?;
        }
        let mut values = self.state.registers.clone();
        let (start, count, write) = if cmd == "g" {
            (0, values.len(), None)
        } else if let Some(data) = cmd.strip_prefix('G') {
            (0, values.len(), Some(data))
        } else {
            let spec = cmd.get(1..).ok_or("missing register")?;
            let (id, data) = if cmd.starts_with('P') {
                let (id, data) = spec.split_once('=').ok_or("missing register value")?;
                (id, Some(data))
            } else {
                (spec, None)
            };
            (
                usize::from_str_radix(id, 16).map_err(|e| e.to_string())?,
                1,
                data,
            )
        };
        let mut bytes = Vec::new();
        let data = write.map(decode_hex).transpose()?.unwrap_or_default();
        let mut remaining = data.as_slice();
        for i in start..start.checked_add(count).ok_or("invalid register")? {
            let val = values.get_mut(i).ok_or("unknown register")?;
            let width = reg_width(self.state.arch, i);
            if write.is_some() {
                let (raw, rest) = remaining
                    .split_at_checked(width)
                    .ok_or("short register write")?;
                remaining = rest;
                let mut le = [0; 8];
                le.get_mut(..width)
                    .ok_or("register width")?
                    .copy_from_slice(raw);
                *val = u64::from_le_bytes(le);
            } else {
                bytes.extend_from_slice(val.to_le_bytes().get(..width).ok_or("register width")?);
            }
        }
        if !remaining.is_empty() {
            return Err("excess register bytes".into());
        }
        if write.is_none() {
            return Ok(encode_hex(&bytes));
        }
        if let Some(backend) = &mut self.backend {
            backend.call::<()>(&json!({"op":"set_regs","tid":tid,"values":values}))?;
        }
        self.state.registers = values;
        Ok("OK".into())
    }

    fn read_memory(&mut self, spec: &str) -> Result<Vec<u8>, String> {
        let (addr, len) = range(spec)?;
        // An answer may be shorter than asked. The debugger then asks for the rest.
        let len = len.min(PACKET_SIZE / 2 - 1);
        if self.backend.is_some() {
            return match self.read_from_block(addr, len) {
                Some(data) => Ok(data),
                None => self.fetch_memory(addr, len),
            };
        }
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let key = addr.checked_add(i as u64).ok_or("address overflow")?;
            let Some(&byte) = self.state.memory.get(&key) else {
                break;
            };
            out.push(byte);
        }
        if len > 0 && out.is_empty() {
            return Err("unmapped".into());
        }
        Ok(out)
    }

    fn fetch_memory(&mut self, addr: u64, len: usize) -> Result<Vec<u8>, String> {
        self.backend.as_mut().ok_or("no program")?.read(addr, len)
    }

    /// `None` when the range is not within one readable block.
    fn read_from_block(&mut self, addr: u64, len: usize) -> Option<Vec<u8>> {
        let start = usize::try_from(addr % BLOCK_SIZE as u64).ok()?;
        let end = start.checked_add(len).filter(|end| *end <= BLOCK_SIZE)?;
        let base = addr - start as u64;
        if !self.blocks.contains_key(&base) {
            if self.blocks.len() >= MAX_BLOCKS {
                self.blocks.clear();
            }
            let block = self.fetch_memory(base, BLOCK_SIZE).unwrap_or_default();
            self.blocks.insert(base, block);
        }
        Some(self.blocks.get(&base)?.get(start..end)?.to_vec())
    }

    fn write_memory(&mut self, spec: &str) -> Result<String, String> {
        let (span, data) = spec.split_once(':').ok_or("missing bytes")?;
        let (addr, len) = range(span)?;
        let bytes = decode_hex(data)?;
        if bytes.len() != len || addr.checked_add(len as u64).is_none() {
            return Err("invalid memory write".into());
        }
        self.blocks.clear();
        if let Some(backend) = &mut self.backend {
            backend.call::<()>(&json!({"op":"write","addr":addr,"data":data}))?;
        } else {
            self.state.write_memory_slice(addr, &bytes);
        }
        Ok("OK".into())
    }

    fn breakpoint(&mut self, cmd: &str) -> Result<String, String> {
        let (addr, kind) = range(cmd.get(3..).ok_or("missing breakpoint")?)?;
        let insert = cmd.starts_with('Z');
        self.blocks.clear();
        if let Some(backend) = &mut self.backend {
            if kind != 1 {
                return Err("expected INT3".into());
            }
            let op = if insert { "insert_bp" } else { "remove_bp" };
            backend.call::<()>(&json!({"op":op,"addr":addr}))?;
        }
        if insert {
            self.state.breakpoints.insert(addr);
        } else {
            self.state.breakpoints.remove(&addr);
        }
        Ok("OK".into())
    }

    fn resume(&mut self, cmd: &str, stream: Option<&mut TcpStream>) -> Result<String, String> {
        let actions = cmd.strip_prefix("vCont;").unwrap_or(cmd);
        let mut selected = if cmd.starts_with("vCont;") {
            None
        } else {
            self.resume_tid
        };
        let mut single = false;
        let mut deliver = 0;
        for action in actions.split(';') {
            let (op, id) = action
                .split_once(':')
                .map_or((action, None), |(op, id)| (op, Some(id)));
            // `C1e` and `S1e` go on with a signal.
            let (step, signal) = match op.split_at_checked(1) {
                Some(("c" | "s", "")) => (op == "s", 0),
                Some((letter @ ("C" | "S"), hex)) => (
                    letter == "S",
                    linux_signal(u8::from_str_radix(hex, 16).map_err(|e| e.to_string())?),
                ),
                _ => return Ok(String::new()),
            };
            if single {
                continue;
            }
            single = step;
            if signal != 0 {
                deliver = signal;
            }
            if let Some(id) = id {
                selected = if id == "-1" {
                    None
                } else {
                    Some(self.tid(id)?)
                };
            }
        }
        let tid = selected.unwrap_or(self.stopped);
        self.blocks.clear();
        let Some(backend) = &mut self.backend else {
            return Ok(self.stop_reply());
        };
        let req = json!({
            "op":"resume","tid":tid,"only":selected.is_some(),"single":single,"deliver":deliver
        });
        let mut reply: Option<Stop> = backend.call(&req)?;
        if reply.is_none() {
            let stream = stream.ok_or("missing debugger socket")?;
            stream
                .set_read_timeout(Some(Duration::from_millis(15)))
                .map_err(|e| e.to_string())?;
            let stopped = wait_for_stop(backend, stream);
            stream.set_read_timeout(None).map_err(|e| e.to_string())?;
            reply = Some(stopped?);
        }
        let stop = reply.ok_or("missing stop")?;
        if let Some(status) = stop.exit {
            self.finished = true;
            return Ok(if stop.signal == 0 {
                format!("W{status:02x}")
            } else {
                format!("X{:02x}", gdb_signal(stop.signal))
            });
        }
        self.selected = stop.tid.ok_or("missing stop thread")?;
        self.stopped = self.selected;
        self.threads = stop.threads;
        self.state.stop_signal = gdb_signal(stop.signal);
        Ok(self.stop_reply())
    }

    fn reply(&mut self, cmd: &str, stream: Option<&mut TcpStream>) -> Result<Vec<u8>, String> {
        if cmd != "x0,0"
            && let Some(spec) = cmd.strip_prefix('x')
        {
            return self.read_memory(spec);
        }
        self.command(cmd, stream).map(String::into_bytes)
    }

    fn command(&mut self, cmd: &str, stream: Option<&mut TcpStream>) -> Result<String, String> {
        if cmd.starts_with('q') || cmd.starts_with('j') {
            return self.query(cmd);
        }
        let (cmd, tid) = if let Some((op, suffix)) = cmd.split_once(";thread:") {
            (op, self.tid(suffix.trim_end_matches(';'))?)
        } else {
            (cmd, self.selected)
        };
        match cmd {
            "?" => return Ok(self.stop_reply()),
            "x0,0" => return Ok("OK".into()),
            "QStartNoAckMode" => self.state.no_ack_mode = true,
            "QThreadSuffixSupported" => {}
            "vCont?" => return Ok("vCont;c;C;s;S".into()),
            "k" | "D" => self.close(cmd == "k")?,
            _ if cmd.starts_with("D;") => self.close(false)?,
            _ if cmd.starts_with("Hg") || cmd.starts_with("Hc") => {
                let id = cmd.get(2..).ok_or("missing thread")?;
                let thread = self.tid(id)?;
                if cmd.starts_with("Hg") {
                    self.selected = thread;
                } else {
                    self.resume_tid = (!matches!(id, "-1" | "0")).then_some(thread);
                }
            }
            _ if cmd.starts_with(['g', 'G', 'p', 'P']) => return self.registers(cmd, tid),
            _ if cmd.starts_with("Z0,") || cmd.starts_with("z0,") => return self.breakpoint(cmd),
            _ if cmd.starts_with('m') => {
                return self
                    .read_memory(cmd.get(1..).unwrap_or(""))
                    .map(|data| encode_hex(&data));
            }
            _ if cmd.starts_with('M') => return self.write_memory(cmd.get(1..).unwrap_or("")),
            _ if cmd.starts_with("vCont;")
                || matches!(cmd, "c" | "s")
                || cmd.starts_with(['C', 'S']) =>
            {
                return self.resume(cmd, stream);
            }
            _ => return Ok(String::new()),
        }
        Ok(if self.state.killed { "X09" } else { "OK" }.into())
    }
}

#[derive(Deserialize)]
struct Stop {
    signal: u8,
    tid: Option<u32>,
    exit: Option<u8>,
    #[serde(default)]
    threads: Vec<u32>,
}

fn gdb_signal(sig: u8) -> u8 {
    match sig {
        7 => 10,
        10 => 30,
        12 => 31,
        17 => 20,
        18 => 19,
        19 => 17,
        20 => 18,
        23 => 16,
        29 => 23,
        31 => 12,
        _ => sig,
    }
}

/// The Linux number of a signal that the debugger names, the reverse of [`gdb_signal`]. 0 if there is none.
fn linux_signal(gdb: u8) -> u8 {
    // Darwin has no SIGSTKFLT (16) and no SIGPWR (30), whose numbers mean something else to the debugger.
    (1..32)
        .filter(|sig| !matches!(sig, 16 | 30))
        .find(|sig| gdb_signal(*sig) == gdb)
        .unwrap_or(0)
}

fn wait_for_stop(backend: &mut PtraceBackend, stream: &mut TcpStream) -> Result<Stop, String> {
    let mut byte = [0];
    let mut stop = backend.call::<Option<Stop>>(&json!({"op":"poll"}))?;
    while stop.is_none() {
        match stream.peek(&mut byte) {
            Ok(0) => return Err("debugger disconnected".into()),
            Ok(_) if byte == [3] => {
                stream.read_exact(&mut byte).map_err(|e| e.to_string())?;
                return backend.call(&json!({"op":"interrupt"}));
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(15)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.to_string()),
        }
        stop = backend.call(&json!({"op":"poll"}))?;
    }
    stop.ok_or_else(|| "lost stop".into())
}

/// Serve one TCP session using the in-memory target.
///
/// # Errors
/// Returns an error if accepting or exchanging RSP frames fails.
pub fn accept_and_serve_rsp(
    listener: &TcpListener,
    target: &mut RspTargetState,
    max_packets: usize,
) -> Result<usize, String> {
    serve_session(listener, &mut RspSession::offline(target), max_packets)
}

fn serve_session(
    listener: &TcpListener,
    session: &mut RspSession<'_>,
    limit: usize,
) -> Result<usize, String> {
    let (mut stream, _) = listener.accept().map_err(|e| format!("accept RSP: {e}"))?;
    stream.set_nodelay(true).map_err(|e| e.to_string())?;
    let served =
        serve_rsp_stream(&mut stream, session, limit).map_err(|e| format!("RSP stream: {e}"))?;
    if !session.finished {
        session.close(false)?;
    }
    Ok(served)
}

fn unescape_rsp_payload(raw: &str) -> String {
    let mut out = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'}'
            && let Some(escaped) = bytes.next()
        {
            out.push(escaped ^ 0x20);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn binary_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![b'$'];
    for &b in payload {
        if matches!(b, b'#' | b'$' | b'}' | b'*') {
            frame.extend([b'}', b ^ 32]);
        } else {
            frame.push(b);
        }
    }
    let sum = frame
        .iter()
        .skip(1)
        .fold(0u8, |acc, b| acc.wrapping_add(*b));
    frame.extend(format!("#{sum:02x}").bytes());
    frame
}

fn serve_rsp_stream(
    stream: &mut TcpStream,
    session: &mut RspSession<'_>,
    limit: usize,
) -> io::Result<usize> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut last = Vec::new();
    let mut served = 0;
    while (limit == 0 || served < limit) && !session.finished {
        let mut byte = [0];
        if reader.read(&mut byte)? == 0 {
            break;
        }
        match byte {
            [b'-'] if !session.state.no_ack_mode => stream.write_all(&last)?,
            [3] => stream.write_all(&encode_rsp_packet(&session.stop_reply()))?,
            [b'$'] => {
                let mut packet = vec![b'$'];
                reader
                    .by_ref()
                    .take(PACKET_SIZE as u64 + 1)
                    .read_until(b'#', &mut packet)?;
                let mut check = [0; 2];
                reader.read_exact(&mut check)?;
                packet.extend(check);
                let Ok((cmd, _)) = decode_rsp_packet(&packet) else {
                    if !session.state.no_ack_mode {
                        stream.write_all(b"-")?;
                    }
                    continue;
                };
                if !session.state.no_ack_mode {
                    stream.write_all(b"+")?;
                }
                let unescaped = unescape_rsp_payload(cmd);
                let result = session.reply(&unescaped, Some(stream));
                last = binary_frame(&result.unwrap_or_else(|_| b"E14".to_vec()));
                stream.write_all(&last)?;
                served += 1;
            }
            _ => {}
        }
    }
    Ok(served)
}

#[cfg(test)]
#[test]
fn signals_translate_both_ways() {
    for sig in (1..32).filter(|sig| !matches!(sig, 16 | 30)) {
        assert_eq!(linux_signal(gdb_signal(sig)), sig);
    }
    assert_eq!(linux_signal(0), 0);
    assert_eq!(linux_signal(0x91), 0);
}

#[cfg(test)]
#[test]
#[expect(clippy::disallowed_methods, reason = "a test makes its own folder")]
fn only_files_of_the_simulator_get_a_host_path() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("xsim-host-file-{}", std::process::id()));
    let session = root.join("session");
    fs::create_dir_all(session.join("device/App.app"))?;
    fs::write(session.join("device/App.app/App"), "app")?;
    fs::write(root.join("secret"), "other")?;
    std::os::unix::fs::symlink(root.join("secret"), session.join("device/link"))?;
    let ask = |name: &str| host_file(&session, name);
    let app = session.canonicalize()?.join("device/App.app/App");
    assert_eq!(
        ask("/var/lib/xsim/session/device/App.app/App"),
        Some(app.to_string_lossy().into_owned())
    );
    for name in [
        "/var/lib/xsim/session/device/link",
        "/var/lib/xsim/session/../secret",
        "/var/lib/xsim/session/device",
        "/var/lib/xsim/session/none",
        "/usr/lib/dyld",
        "",
    ] {
        assert_eq!(ask(name), None, "{name}");
    }
    fs::remove_dir_all(&root)?;
    Ok(())
}

/// A program that sleeps, and the helper that can debug it. A single step ends with the sleep.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
fn sleeping_program(seconds: u32) -> Result<(u32, PtraceBackend), Box<dyn std::error::Error>> {
    let mut child = Command::new("python3")
        .args(["-I", "-q", "-i", "-u", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let reader = BufReader::new(child.stdout.take().ok_or("stdout")?);
    let mut backend = PtraceBackend { child, reader };
    let source = format!(
        "import subprocess\nchild=subprocess.Popen(['sleep','{seconds}'])\nprint(child.pid,flush=True)\ntry:\n exec({})\nfinally:\n child.kill()\n child.wait()",
        json!(HELPER)
    );
    backend.send(&format!("exec({}); raise SystemExit", json!(source)))?;
    let mut line = String::new();
    backend.reader.read_line(&mut line)?;
    let pid = line.trim().parse::<u32>()?;
    Ok((pid, backend))
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
fn memory_read_ahead_shows_what_the_debugger_changed() -> Result<(), Box<dyn std::error::Error>> {
    let (pid, backend) = sleeping_program(5)?;
    let mut state = RspTargetState::new(pid, DebugArch::X86_64);
    let mut session = RspSession::attach(&mut state, backend, (Some(pid), None))?;
    let stack = u64::from_str_radix(&session.command("p7", None)?, 16)?.swap_bytes();
    let before = session.command(&format!("m{stack:x},4"), None)?;
    assert_eq!(before.len(), 8);
    assert_eq!(session.blocks.len(), 1);
    assert_eq!(
        session.command(&format!("M{stack:x},4:01020304"), None)?,
        "OK"
    );
    let after = session.command(&format!("m{stack:x},4"), None)?;
    assert_eq!(after, "01020304");
    // A piece that lies in two blocks, and more than a whole block.
    let edge = (stack & !0xffff) - 2;
    let (first, second) = (format!("m{edge:x},2"), format!("m{:x},2", edge + 2));
    let two = session.command(&first, None)? + &session.command(&second, None)?;
    assert_eq!(session.command(&format!("m{edge:x},4"), None)?, two);
    session.command(&format!("vCont;s:{pid:x}"), None)?;
    assert!(session.blocks.is_empty());
    // Nothing is there.
    assert!(session.command("m10,4", None).is_err());
    session.close(false)?;
    Ok(())
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires a local LLDB executable and Linux ptrace"]
fn attach_local_lldb() -> Result<(), Box<dyn std::error::Error>> {
    let (pid, backend) = sleeping_program(30)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let server = std::thread::spawn(move || {
        let mut state = RspTargetState::new(pid, DebugArch::X86_64);
        let mut session = RspSession::attach(&mut state, backend, (Some(pid), None))?;
        serve_session(&listener, &mut session, 0)
    });
    let result = Command::new("lldb")
        .args([
            "--no-lldbinit",
            "--batch",
            "-o",
            "platform select remote-ios",
            "-o",
            "settings set target.default-arch x86_64",
            "-o",
            &format!("gdb-remote {addr}"),
            "-o",
            "register read rip rsp",
            "-o",
            "memory read --count 4 $rsp",
            "-o",
            "process detach",
        ])
        .status()?;
    assert!(result.success());
    assert!(server.join().unwrap().is_ok());
    Ok(())
}
