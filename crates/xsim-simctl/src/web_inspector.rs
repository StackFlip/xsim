#![forbid(unsafe_code)]
//! `WebKit` Remote Web Inspector (`webinspectord`) framing and CDP/Inspector RPC bridge.

use std::fs;
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, resolve_booted_session};
use crate::{EXIT_INVALID_STATE, SimctlCommand, SimctlParseError};

const WIR_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WIR_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Parsed `simctl web_inspector <device> <action> ...` subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebInspectorAction {
    Targets {
        device: String,
        socket_path: Option<PathBuf>,
        addr: Option<String>,
        json: bool,
    },
    Eval {
        device: String,
        target_id: String,
        expression: String,
        socket_path: Option<PathBuf>,
        addr: Option<String>,
        json: bool,
    },
    Dom {
        device: String,
        target_id: Option<String>,
        depth: u32,
        socket_path: Option<PathBuf>,
        addr: Option<String>,
        json: bool,
    },
    Navigate {
        device: String,
        target_id: Option<String>,
        url: String,
        socket_path: Option<PathBuf>,
        addr: Option<String>,
        json: bool,
    },
    Console {
        device: String,
        target_id: Option<String>,
        socket_path: Option<PathBuf>,
        addr: Option<String>,
        json: bool,
    },
}

/// Discovered inspectable `WKWebView` / Safari Web Inspector target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebInspectorTarget {
    pub target_id: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_page_kind")]
    pub kind: String,
}

fn default_page_kind() -> String {
    "page".to_owned()
}

/// Encode one `WebKit` Remote Inspector (WIR) length-prefixed packet (`u32 BE len + payload`).
///
/// # Errors
/// Returns an error string when `payload` exceeds `MAX_WIR_FRAME_BYTES`.
pub fn encode_wir_frame(payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.len() > MAX_WIR_FRAME_BYTES {
        return Err(format!("WIR payload {} exceeds limit", payload.len()));
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| "WIR length overflow".to_owned())?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decode one WIR length-prefixed frame from `raw`, returning `(payload, consumed_bytes)`.
///
/// # Errors
/// Returns an error string when `raw` is truncated, exceeds size caps, or is malformed.
pub fn decode_wir_frame(raw: &[u8]) -> Result<(&[u8], usize), String> {
    let hdr = raw
        .get(..4)
        .ok_or_else(|| "truncated WIR 4-byte frame header".to_owned())?;
    let hdr_arr: [u8; 4] = hdr
        .try_into()
        .map_err(|_| "invalid WIR header slice".to_owned())?;
    let len = usize::try_from(u32::from_be_bytes(hdr_arr))
        .map_err(|_| "WIR frame size conversion failed".to_owned())?;
    if len == 0 || len > MAX_WIR_FRAME_BYTES {
        return Err(format!("invalid WIR payload length {len}"));
    }
    let end = 4_usize
        .checked_add(len)
        .ok_or_else(|| "WIR frame end overflow".to_owned())?;
    let payload = raw.get(4..end).ok_or_else(|| {
        format!(
            "incomplete WIR frame: expected {end} bytes, got {}",
            raw.len()
        )
    })?;
    Ok((payload, end))
}

/// Encode a plist XML RPC message used by Apple `webinspectord`.
///
/// # Errors
/// Returns an error string if plist XML serialization fails.
pub fn encode_wir_plist_rpc(selector: &str, args: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "__selector".to_owned(),
        plist::Value::String(selector.to_owned()),
    );
    let mut arg_dict = plist::Dictionary::new();
    for &(k, v) in args {
        arg_dict.insert(k.to_owned(), plist::Value::String(v.to_owned()));
    }
    dict.insert("__argument".to_owned(), plist::Value::Dictionary(arg_dict));
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, &plist::Value::Dictionary(dict))
        .map_err(|err| format!("serialize WIR plist XML: {err}"))?;
    Ok(xml)
}

#[derive(Default)]
struct InspectorArgs {
    device: Option<String>,
    action: Option<String>,
    positionals: Vec<String>,
    socket_path: Option<PathBuf>,
    addr: Option<String>,
    depth: u32,
    json: bool,
}

/// Parse `simctl web_inspector <device> <targets|eval|dom|navigate|console> ...`.
///
/// # Errors
/// Returns [`SimctlParseError`] on missing args or unknown flags.
pub fn parse_web_inspector(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut st = InspectorArgs {
        depth: 4,
        ..InspectorArgs::default()
    };
    parse_inspector_tokens(args, &mut st)?;
    let device = st.device.take().ok_or(SimctlParseError::MissingArg {
        subcommand: "web_inspector",
        arg: "<device>",
    })?;
    let action = st.action.take().ok_or(SimctlParseError::MissingArg {
        subcommand: "web_inspector",
        arg: "<targets|eval|dom|navigate|console>",
    })?;
    let parsed = build_inspector_action(device, &action, st)?;
    Ok(SimctlCommand::WebInspector { action: parsed })
}

fn parse_inspector_tokens(args: &[String], st: &mut InspectorArgs) -> Result<(), SimctlParseError> {
    let mut idx = 0_usize;
    while let Some(tok) = args.get(idx).map(String::as_str) {
        match tok {
            "--socket" => {
                idx += 1;
                st.socket_path = Some(PathBuf::from(req_tok(args, idx, "--socket")?));
            }
            "--addr" => {
                idx += 1;
                st.addr = Some(req_tok(args, idx, "--addr")?.to_owned());
            }
            "--depth" => {
                idx += 1;
                let raw = req_tok(args, idx, "--depth")?;
                st.depth = raw
                    .parse::<u32>()
                    .ok()
                    .filter(|&d| d >= 1)
                    .ok_or_else(|| bad_flag(format!("--depth {raw}")))?;
            }
            "-j" | "--json" => st.json = true,
            _ if tok.starts_with('-') => return Err(bad_flag(tok.to_owned())),
            _ if st.device.is_none() => st.device = Some(tok.to_owned()),
            _ if st.action.is_none() => st.action = Some(tok.to_owned()),
            _ => st.positionals.push(tok.to_owned()),
        }
        idx += 1;
    }
    Ok(())
}

fn build_inspector_action(
    device: String,
    action: &str,
    st: InspectorArgs,
) -> Result<WebInspectorAction, SimctlParseError> {
    match action {
        "targets" => Ok(WebInspectorAction::Targets {
            device,
            socket_path: st.socket_path,
            addr: st.addr,
            json: st.json,
        }),
        "eval" => {
            let (target_id, expression) = match st.positionals.as_slice() {
                [expr] => (String::new(), expr.clone()),
                [id, expr] => (id.clone(), expr.clone()),
                [] => return Err(missing_arg("<js-expression>")),
                _ => return Err(bad_flag("unexpected eval arguments".into())),
            };
            Ok(WebInspectorAction::Eval {
                device,
                target_id,
                expression,
                socket_path: st.socket_path,
                addr: st.addr,
                json: st.json,
            })
        }
        "dom" => Ok(WebInspectorAction::Dom {
            device,
            target_id: st.positionals.first().cloned(),
            depth: st.depth,
            socket_path: st.socket_path,
            addr: st.addr,
            json: st.json,
        }),
        "navigate" => {
            let (target_id, url) = match st.positionals.as_slice() {
                [u] => (None, u.clone()),
                [tid, u, ..] => (Some(tid.clone()), u.clone()),
                [] => return Err(missing_arg("<url>")),
            };
            Ok(WebInspectorAction::Navigate {
                device,
                target_id,
                url,
                socket_path: st.socket_path,
                addr: st.addr,
                json: st.json,
            })
        }
        "console" => Ok(WebInspectorAction::Console {
            device,
            target_id: st.positionals.first().cloned(),
            socket_path: st.socket_path,
            addr: st.addr,
            json: st.json,
        }),
        _ => Err(bad_flag(action.to_owned())),
    }
}

fn req_tok<'a>(
    args: &'a [String],
    idx: usize,
    arg: &'static str,
) -> Result<&'a str, SimctlParseError> {
    args.get(idx)
        .map(String::as_str)
        .ok_or(SimctlParseError::MissingArg {
            subcommand: "web_inspector",
            arg,
        })
}

fn bad_flag(flag: String) -> SimctlParseError {
    SimctlParseError::UnknownFlag {
        subcommand: "web_inspector",
        flag,
    }
}

const fn missing_arg(arg: &'static str) -> SimctlParseError {
    SimctlParseError::MissingArg {
        subcommand: "web_inspector",
        arg,
    }
}

/// Execute [`WebInspectorAction`].
#[must_use]
pub fn exec_web_inspector(ctx: &SimctlContext, action: &WebInspectorAction) -> SimctlOutcome {
    let (device, socket_path, addr, json_out) = action_transport(action);
    let (method, params) = action_rpc_payload(action);
    run_inspector_rpc(ctx, device, socket_path, addr, method, &params, json_out)
}

fn action_transport(action: &WebInspectorAction) -> (&str, Option<&Path>, Option<&str>, bool) {
    match action {
        WebInspectorAction::Targets {
            device,
            socket_path,
            addr,
            json,
        }
        | WebInspectorAction::Eval {
            device,
            socket_path,
            addr,
            json,
            ..
        }
        | WebInspectorAction::Dom {
            device,
            socket_path,
            addr,
            json,
            ..
        }
        | WebInspectorAction::Navigate {
            device,
            socket_path,
            addr,
            json,
            ..
        }
        | WebInspectorAction::Console {
            device,
            socket_path,
            addr,
            json,
            ..
        } => (
            device.as_str(),
            socket_path.as_deref(),
            addr.as_deref(),
            *json,
        ),
    }
}

fn action_rpc_payload(action: &WebInspectorAction) -> (&'static str, Value) {
    match action {
        WebInspectorAction::Targets { .. } => ("Target.getTargets", json!({})),
        WebInspectorAction::Eval {
            target_id,
            expression,
            ..
        } => (
            "Runtime.evaluate",
            json!({ "targetId": (!target_id.is_empty()).then_some(target_id), "expression": expression, "returnByValue": true }),
        ),
        WebInspectorAction::Dom {
            target_id, depth, ..
        } => (
            "DOM.getDocument",
            json!({ "targetId": target_id, "depth": depth }),
        ),
        WebInspectorAction::Navigate { target_id, url, .. } => (
            "Page.navigate",
            json!({ "targetId": target_id, "url": url }),
        ),
        WebInspectorAction::Console { target_id, .. } => {
            ("Console.getMessages", json!({ "targetId": target_id }))
        }
    }
}

fn run_inspector_rpc(
    ctx: &SimctlContext,
    device: &str,
    socket_path: Option<&Path>,
    addr: Option<&str>,
    method: &str,
    params: &Value,
    json_out: bool,
) -> SimctlOutcome {
    let endpoint = match resolve_endpoint(ctx, device, socket_path, addr) {
        Ok(ep) => ep,
        Err(out) => return out,
    };
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let resp = match send_wir_json_rpc(&endpoint, &req) {
        Ok(v) => v,
        Err(err) => return SimctlOutcome::err(EXIT_INVALID_STATE, err),
    };
    if let Some(err_obj) = resp.get("error") {
        return SimctlOutcome::err(1, format!("web_inspector {method}: {err_obj}"));
    }
    let Some(result) = resp.get("result") else {
        return SimctlOutcome::err(
            EXIT_INVALID_STATE,
            "missing Web Inspector result".to_owned(),
        );
    };
    if json_out {
        return json_outcome(result);
    }
    let pretty = serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    SimctlOutcome::ok_text(format!("{pretty}\n"))
}

enum InspectorEndpoint {
    Unix(PathBuf),
    Tcp(String),
}

fn resolve_endpoint(
    ctx: &SimctlContext,
    device: &str,
    socket_path: Option<&Path>,
    addr: Option<&str>,
) -> Result<InspectorEndpoint, SimctlOutcome> {
    if let Some(a) = addr {
        return Ok(InspectorEndpoint::Tcp(a.to_owned()));
    }
    if let Some(p) = socket_path {
        if !p.exists() {
            return Err(SimctlOutcome::err(
                EXIT_INVALID_STATE,
                format!("webinspector socket not found: {}", p.display()),
            ));
        }
        return Ok(InspectorEndpoint::Unix(p.to_path_buf()));
    }
    let (_dev, rec, _rts) = resolve_booted_session(ctx, device)?;
    let candidates = [
        rec.socket_dir.join("webinspector.sock"),
        rec.session_dir.join("webinspector.sock"),
    ];
    for cand in candidates {
        if cand.exists() {
            return Ok(InspectorEndpoint::Unix(cand));
        }
    }
    let env_file = rec.session_dir.join("spawn-env.json");
    if let Ok(raw) = fs::read_to_string(env_file)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(port) = val
            .get("env")
            .and_then(|e| e.get("XSIM_WEBINSPECTOR_ADDR"))
            .and_then(Value::as_str)
    {
        return Ok(InspectorEndpoint::Tcp(port.to_owned()));
    }
    Err(SimctlOutcome::err(
        EXIT_INVALID_STATE,
        "webinspectord bridge socket unavailable for booted device",
    ))
}

fn send_wir_json_rpc(endpoint: &InspectorEndpoint, req: &Value) -> Result<Value, String> {
    let payload = serde_json::to_vec(req).map_err(|e| format!("encode WIR RPC: {e}"))?;
    let framed = encode_wir_frame(&payload)?;
    match endpoint {
        InspectorEndpoint::Unix(path) => {
            let mut stream = UnixStream::connect(path)
                .map_err(|e| format!("connect webinspectord `{}`: {e}", path.display()))?;
            drop(stream.set_read_timeout(Some(WIR_IO_TIMEOUT)));
            drop(stream.set_write_timeout(Some(WIR_IO_TIMEOUT)));
            exchange_wir_stream(&mut stream, &framed)
        }
        InspectorEndpoint::Tcp(addr) => {
            let mut stream = TcpStream::connect(addr)
                .map_err(|e| format!("connect webinspectord `{addr}`: {e}"))?;
            drop(stream.set_read_timeout(Some(WIR_IO_TIMEOUT)));
            drop(stream.set_write_timeout(Some(WIR_IO_TIMEOUT)));
            exchange_wir_stream(&mut stream, &framed)
        }
    }
}

fn exchange_wir_stream<S: std::io::Read + std::io::Write>(
    stream: &mut S,
    framed_req: &[u8],
) -> Result<Value, String> {
    stream
        .write_all(framed_req)
        .map_err(|e| format!("write WIR RPC failed: {e}"))?;
    let mut hdr = [0_u8; 4];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("read WIR response header: {e}"))?;
    let len = usize::try_from(u32::from_be_bytes(hdr)).unwrap_or(0);
    if len == 0 || len > MAX_WIR_FRAME_BYTES {
        return Err(format!("invalid WIR response length {len}"));
    }
    let mut body = vec![0_u8; len];
    stream
        .read_exact(&mut body)
        .map_err(|e| format!("read WIR response payload: {e}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("parse WIR RPC JSON: {e}"))
}
