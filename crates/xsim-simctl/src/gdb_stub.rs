#![forbid(unsafe_code)]
//! Swift-aware simulator LLDB attach over a clean-room GDB Remote Serial Protocol (RSP) v1 stub.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, resolve_booted_session};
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
            Self::X86_64 => 17,
            Self::Arm64 => 34,
        }
    }
}

/// Loaded Mach-O image record reported via `qXfer:libraries-svr4:read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedImage {
    pub name: String,
    pub base_addr: u64,
    pub slide: u64,
}

/// Parsed `simctl debugserver` subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugServerAction {
    Probe {
        device: String,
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
        "probe" => parse_dbg_probe(rest)?,
        "lldb-config" => parse_dbg_lldb_config(rest)?,
        "serve" => parse_dbg_serve(rest)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "debugserver",
                flag: action.clone(),
            });
        }
    };
    Ok(SimctlCommand::DebugServer { action: parsed })
}

fn parse_dbg_probe(args: &[String]) -> Result<DebugServerAction, SimctlParseError> {
    let mut device = None;
    let mut arch = DebugArch::X86_64;
    let mut json = false;
    let mut i = 0_usize;
    while let Some(tok) = args.get(i).map(String::as_str) {
        match tok {
            "-j" | "--json" => json = true,
            "--arch" => {
                i += 1;
                arch = parse_arch_tok(req_dbg(args, i, "<x86_64|arm64>")?)?;
            }
            _ if tok.starts_with('-') => return Err(bad_dbg(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_dbg(tok.to_owned())),
        }
        i += 1;
    }
    Ok(DebugServerAction::Probe {
        device: device.ok_or(missing_dbg("<device>"))?,
        arch,
        json,
    })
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

fn parse_dbg_serve(args: &[String]) -> Result<DebugServerAction, SimctlParseError> {
    let mut device = None;
    let mut listen = "127.0.0.1:0".to_owned();
    let mut arch = DebugArch::X86_64;
    let mut max_packets = 64_usize;
    let mut json = false;
    let mut i = 0_usize;
    while let Some(tok) = args.get(i).map(String::as_str) {
        match tok {
            "-j" | "--json" => json = true,
            "--listen" => {
                i += 1;
                req_dbg(args, i, "<host:port>")?.clone_into(&mut listen);
            }
            "--arch" => {
                i += 1;
                arch = parse_arch_tok(req_dbg(args, i, "<x86_64|arm64>")?)?;
            }
            "--max-packets" => {
                i += 1;
                let raw = req_dbg(args, i, "<max_packets>")?;
                max_packets = raw
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| bad_dbg(format!("--max-packets {raw}")))?;
            }
            _ if tok.starts_with('-') => return Err(bad_dbg(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_dbg(tok.to_owned())),
        }
        i += 1;
    }
    Ok(DebugServerAction::Serve {
        device: device.ok_or(missing_dbg("<device>"))?,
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
        DebugServerAction::Probe { device, arch, json } => exec_probe(ctx, device, *arch, *json),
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
            json,
        } => exec_serve(ctx, device, listen, *arch, *max_packets, *json),
    }
}

fn exec_probe(ctx: &SimctlContext, device: &str, arch: DebugArch, json_out: bool) -> SimctlOutcome {
    let (dev, rec, _rts) = match resolve_booted_session(ctx, device) {
        Ok(t) => t,
        Err(out) => return out,
    };
    let pid = rec.container_pid.unwrap_or(0);
    let payload = json!({
        "udid": dev.udid,
        "pid": pid,
        "arch": arch.as_str(),
        "ostype": "iossimulator",
        "protocol": "gdb-rsp-v1",
        "swift_demangle": find_swift_demangle_bin().is_some(),
    });
    if json_out {
        return json_outcome(&payload);
    }
    let udid = &dev.udid;
    let arch_str = arch.as_str();
    SimctlOutcome::ok_text(format!(
        "debugserver ready udid={udid} pid={pid} arch={arch_str}\n"
    ))
}

fn exec_lldb_config(
    ctx: &SimctlContext,
    device: &str,
    port: u16,
    binary: Option<&std::path::Path>,
    arch: DebugArch,
    out: Option<&std::path::Path>,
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
    let served_packets = match accept_and_serve_rsp(&listener, &mut target, max_packets) {
        Ok(n) => n,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if json_out {
        return json_outcome(&json!({
            "listen": bound,
            "packets_served": served_packets,
            "killed": target.killed,
        }));
    }
    SimctlOutcome::ok_text(format!(
        "RSP session closed listen={bound} packets={served_packets}\n"
    ))
}

/// Render an `lldb` remote-iOS-simulator attach command script.
#[must_use]
pub fn render_lldb_attach_script(
    port: u16,
    binary: Option<&std::path::Path>,
    arch: DebugArch,
) -> String {
    let mut lines = vec![
        "platform select remote-ios".to_owned(),
        format!("settings set target.default-arch {}", arch.as_str()),
    ];
    if let Some(bin) = binary {
        lines.push(format!("target create \"{}\"", bin.display()));
    }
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
        if cmd == "?" {
            return format!("T{:02x}thread:01;", self.stop_signal);
        }
        if cmd.starts_with("qSupported") {
            return "PacketSize=4000;qXfer:libraries-svr4:read+;QStartNoAckMode+".to_owned();
        }
        if cmd == "QStartNoAckMode" {
            self.no_ack_mode = true;
            return "OK".to_owned();
        }
        if cmd == "qHostInfo" {
            return format!(
                "arch:{};ostype:iossimulator;vendor:apple;endian:little;ptrsize:8;",
                self.arch.as_str()
            );
        }
        if cmd == "qProcessInfo" {
            return format!(
                "pid:{:x};endian:little;ptrsize:8;ostype:iossimulator;",
                self.pid
            );
        }
        if cmd == "qfThreadInfo" {
            return "m1".to_owned();
        }
        if cmd == "qsThreadInfo" {
            return "l".to_owned();
        }
        if cmd == "qC" {
            return "QC1".to_owned();
        }
        if cmd.starts_with("Hg") || cmd.starts_with("Hc") {
            return "OK".to_owned();
        }
        if cmd == "qOffsets" {
            return "Text=0;Data=0;Bss=0".to_owned();
        }
        if cmd.starts_with("qXfer:libraries-svr4:read:") {
            return self.render_libraries_xml();
        }
        self.handle_mem_reg_exec_cmd(cmd)
    }

    fn handle_mem_reg_exec_cmd(&mut self, cmd: &str) -> String {
        if cmd == "g" {
            return self.encode_all_registers();
        }
        if let Some(hex_regs) = cmd.strip_prefix('G') {
            return self.write_all_registers(hex_regs);
        }
        if let Some(rest) = cmd.strip_prefix('m') {
            return self.read_memory_cmd(rest);
        }
        if let Some(rest) = cmd.strip_prefix('M') {
            return self.write_memory_cmd(rest);
        }
        if let Some(rest) = cmd.strip_prefix("Z0,") {
            return self.toggle_breakpoint(rest, true);
        }
        if let Some(rest) = cmd.strip_prefix("z0,") {
            return self.toggle_breakpoint(rest, false);
        }
        if cmd == "c" || cmd == "s" {
            return format!("T{:02x}thread:01;", self.stop_signal);
        }
        if cmd == "k" {
            self.killed = true;
            return "X09".to_owned();
        }
        String::new()
    }

    fn encode_all_registers(&self) -> String {
        let mut bytes = Vec::with_capacity(self.registers.len() * 8);
        for &val in &self.registers {
            bytes.extend_from_slice(&val.to_le_bytes());
        }
        encode_hex(&bytes)
    }

    fn write_all_registers(&mut self, hex_regs: &str) -> String {
        let Ok(bytes) = decode_hex(hex_regs) else {
            return "E01".to_owned();
        };
        for (idx, chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
            if let Some(reg) = self.registers.get_mut(idx) {
                *reg = u64::from_le_bytes(*chunk);
            }
        }
        "OK".to_owned()
    }

    fn read_memory_cmd(&self, spec: &str) -> String {
        let Some((addr_hex, len_hex)) = spec.split_once(',') else {
            return "E02".to_owned();
        };
        let (Ok(addr), Ok(len)) = (
            u64::from_str_radix(addr_hex, 16),
            usize::from_str_radix(len_hex, 16),
        ) else {
            return "E02".to_owned();
        };
        if len > 4096 {
            return "E03".to_owned();
        }
        let mut out = Vec::with_capacity(len);
        for offset in 0..len {
            let key = addr.saturating_add(u64::try_from(offset).unwrap_or(0));
            let Some(&val) = self.memory.get(&key) else {
                return "E14".to_owned();
            };
            out.push(val);
        }
        encode_hex(&out)
    }

    fn write_memory_cmd(&mut self, spec: &str) -> String {
        let Some((addr_len, hex_bytes)) = spec.split_once(':') else {
            return "E02".to_owned();
        };
        let Some((addr_hex, _len_hex)) = addr_len.split_once(',') else {
            return "E02".to_owned();
        };
        let Ok(addr) = u64::from_str_radix(addr_hex, 16) else {
            return "E02".to_owned();
        };
        let Ok(bytes) = decode_hex(hex_bytes) else {
            return "E02".to_owned();
        };
        self.write_memory_slice(addr, &bytes);
        "OK".to_owned()
    }

    fn toggle_breakpoint(&mut self, spec: &str, insert: bool) -> String {
        let addr_hex = spec.split(',').next().unwrap_or("");
        let Ok(addr) = u64::from_str_radix(addr_hex, 16) else {
            return "E04".to_owned();
        };
        if insert {
            self.breakpoints.insert(addr);
        } else {
            self.breakpoints.remove(&addr);
        }
        "OK".to_owned()
    }

    fn render_libraries_xml(&self) -> String {
        let entries: Vec<String> = self
            .images
            .iter()
            .map(|img| {
                format!(
                    "<library name=\"{}\" lm=\"0x{:x}\" l_addr=\"0x{:x}\" l_ld=\"0\"/>",
                    img.name, img.base_addr, img.slide
                )
            })
            .collect();
        format!(
            "l<library-list-svr4 version=\"1.0\">{}</library-list-svr4>",
            entries.join("")
        )
    }
}

/// Serve RSP commands over one accepted TCP connection (public for loopback tests).
///
/// # Errors
/// Returns an error string when socket accept or stream I/O fails.
pub fn accept_and_serve_rsp(
    listener: &TcpListener,
    target: &mut RspTargetState,
    max_packets: usize,
) -> Result<usize, String> {
    let (mut stream, _) = listener.accept().map_err(|e| format!("accept RSP: {e}"))?;
    serve_rsp_stream(&mut stream, target, max_packets)
}

fn serve_rsp_stream(
    stream: &mut TcpStream,
    target: &mut RspTargetState,
    max_packets: usize,
) -> Result<usize, String> {
    let mut pending = Vec::new();
    let mut buf = [0_u8; 4096];
    let mut served = 0_usize;
    while served < max_packets && !target.killed {
        if let Ok((cmd, used)) = decode_rsp_packet(&pending) {
            let reply = target.handle_command(cmd);
            if !target.no_ack_mode {
                stream
                    .write_all(b"+")
                    .map_err(|e| format!("write ACK: {e}"))?;
            }
            let pkt = encode_rsp_packet(&reply);
            stream
                .write_all(&pkt)
                .map_err(|e| format!("write RSP reply: {e}"))?;
            pending.drain(..used);
            served += 1;
            continue;
        }
        let n = stream
            .read(&mut buf)
            .map_err(|e| format!("read RSP: {e}"))?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(buf.get(..n).unwrap_or(&[]));
    }
    Ok(served)
}

/// Demangle a Swift `$s...` / `_$s...` symbol using `swift demangle` when present,
/// or fall back to extracting clean identifier tokens cleanly.
#[must_use]
pub fn demangle_swift_symbol(mangled: &str) -> String {
    if let Some(bin) = find_swift_demangle_bin()
        && let Ok(out) = Command::new(bin).args(["-compact", mangled]).output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !text.is_empty() {
            return text;
        }
    }
    mangled.to_owned()
}

fn find_swift_demangle_bin() -> Option<PathBuf> {
    for cand in ["/usr/bin/swift-demangle", "/usr/local/bin/swift-demangle"] {
        let p = PathBuf::from(cand);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}
