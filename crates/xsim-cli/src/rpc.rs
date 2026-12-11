//! Unified `xsim rpc` server supporting both `xtoolbox serve` line-delimited
//! JSON RPC v1 (`protocol: 1`) and standard JSON-RPC 2.0 (`jsonrpc: "2.0"`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_simctl::command_table::{
    command_input_schema, execute_typed_command, find_by_rpc, rpc_discover_json,
};
use xsim_simctl::execute::SimctlContext;

use crate::CliOutcome;

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum RpcMode {
    Stdio,
    Socket { path: PathBuf, once: bool },
    List,
    Schema(Option<String>),
}

/// Handle non-streaming `xsim rpc` subcommands (`--list`, `--schema`, buffered `--stdin`, `--socket`).
#[must_use]
pub fn handle_rpc(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
    stdin_bytes: Option<&[u8]>,
) -> CliOutcome {
    let mode = match parse_rpc_args(args) {
        Ok(m) => m,
        Err(err) => return err_outcome(64, &err),
    };
    let paths = match XsimPaths::from_env_map(env_vars) {
        Ok(p) => p,
        Err(err) => return err_outcome(1, &err.to_string()),
    };
    match mode {
        RpcMode::List | RpcMode::Schema(None) => ok_json(&rpc_discover_json()),
        RpcMode::Schema(Some(method)) => schema_for_method(&method),
        RpcMode::Stdio => run_buffered_stdio(paths, env_vars, engine, stdin_bytes),
        RpcMode::Socket { path, once } => run_socket_mode(paths, env_vars, engine, &path, once),
    }
}

fn schema_for_method(method: &str) -> CliOutcome {
    match find_by_rpc(method) {
        Some(spec) => ok_json(&json!({
            "method": spec.rpc_method,
            "mcp_name": spec.mcp_name,
            "cli_verb": spec.cli_verb,
            "summary": spec.summary,
            "usage": spec.usage,
            "params_schema": command_input_schema(spec),
        })),
        None => err_outcome(64, &format!("unknown rpc method: {method}")),
    }
}

fn run_buffered_stdio(
    paths: XsimPaths,
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
    stdin_bytes: Option<&[u8]>,
) -> CliOutcome {
    let ctx = SimctlContext {
        paths,
        engine,
        env_vars: env_vars.clone(),
        stdin_bytes: None,
    };
    let input = stdin_bytes.unwrap_or(&[]);
    let mut out = Vec::new();
    if let Err(err) = serve_rpc_stream(io::Cursor::new(input), &mut out, &ctx) {
        return err_outcome(1, &err);
    }
    CliOutcome {
        exit_code: 0,
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::new(),
    }
}

fn run_socket_mode(
    paths: XsimPaths,
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
    path: &Path,
    once: bool,
) -> CliOutcome {
    let ctx = SimctlContext {
        paths,
        engine,
        env_vars: env_vars.clone(),
        stdin_bytes: None,
    };
    match serve_rpc_socket(path, once, &ctx) {
        Ok(()) => CliOutcome {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        },
        Err(err) => err_outcome(1, &err),
    }
}

fn err_outcome(exit_code: i32, message: &str) -> CliOutcome {
    CliOutcome {
        exit_code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    }
}

/// Run interactive streaming `xsim rpc` directly on stdio without waiting for EOF.
///
/// # Errors
/// Returns an error string on CLI parse, path resolution, or stream I/O failure.
pub fn run_rpc_stdio_interactive(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
) -> Result<i32, String> {
    let mode = match parse_rpc_args(args) {
        Ok(m) => m,
        Err(err) => {
            io::stderr()
                .write_all(format!("{err}\n").as_bytes())
                .map_err(|e| e.to_string())?;
            return Ok(64);
        }
    };
    if mode == RpcMode::Stdio {
        let paths = XsimPaths::from_env_map(env_vars).map_err(|e| e.to_string())?;
        let ctx = SimctlContext {
            paths,
            engine,
            env_vars: env_vars.clone(),
            stdin_bytes: None,
        };
        let stdin = io::stdin();
        let stdout = io::stdout();
        serve_rpc_stream(stdin.lock(), stdout.lock(), &ctx)?;
        Ok(0)
    } else {
        let outcome = handle_rpc(args, env_vars, engine, None);
        if !outcome.stdout.is_empty() {
            io::stdout()
                .write_all(outcome.stdout.as_bytes())
                .map_err(|e| e.to_string())?;
        }
        if !outcome.stderr.is_empty() {
            io::stderr()
                .write_all(outcome.stderr.as_bytes())
                .map_err(|e| e.to_string())?;
        }
        Ok(outcome.exit_code)
    }
}

/// Serve line-delimited JSON RPC (`protocol: 1` and `jsonrpc: "2.0"`) over `reader`/`writer`.
///
/// # Errors
/// Returns an error string if reading from `reader` or writing to `writer` fails.
pub fn serve_rpc_stream<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    ctx: &SimctlContext,
) -> Result<(), String> {
    let mut raw_buf = Vec::new();
    loop {
        raw_buf.clear();
        let n = reader
            .read_until(b'\n', &mut raw_buf)
            .map_err(|e| format!("rpc read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let trimmed = trim_ascii_bytes(&raw_buf);
        if trimmed.is_empty() {
            continue;
        }
        let resp_opt = if trimmed.len() > MAX_REQUEST_BYTES {
            Some(v1_error(
                &Value::Null,
                -32600,
                "request line exceeds 64 KiB limit",
            ))
        } else {
            process_rpc_line(trimmed, ctx)
        };
        if let Some(resp) = resp_opt {
            write_capped_line(&mut writer, &resp)?;
        }
    }
    Ok(())
}

/// Bind a `0600` Unix domain socket and serve line-delimited RPC requests.
///
/// # Errors
/// Returns an error string if binding, chmod, or accepting fails.
pub fn serve_rpc_socket(path: &Path, once: bool, ctx: &SimctlContext) -> Result<(), String> {
    prepare_socket_path(path)?;
    let listener =
        UnixListener::bind(path).map_err(|e| format!("bind rpc socket {}: {e}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod rpc socket {}: {e}", path.display()))?;
    for stream_res in listener.incoming() {
        let stream = stream_res.map_err(|e| format!("accept rpc socket: {e}"))?;
        let reader_stream = stream
            .try_clone()
            .map_err(|e| format!("clone rpc socket: {e}"))?;
        drop(serve_rpc_stream(
            BufReader::new(reader_stream),
            &stream,
            ctx,
        ));
        drop(stream.shutdown(Shutdown::Both));
        if once {
            break;
        }
    }
    drop(fs::remove_file(path));
    Ok(())
}

fn prepare_socket_path(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create socket parent {}: {e}", parent.display()))?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(format!("rpc socket already active: {}", path.display()));
        }
        fs::remove_file(path)
            .map_err(|e| format!("remove stale socket {}: {e}", path.display()))?;
    }
    Ok(())
}

fn process_rpc_line(line: &[u8], ctx: &SimctlContext) -> Option<Value> {
    let val: Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(err) => {
            return Some(v1_error(
                &Value::Null,
                -32700,
                &format!("invalid JSON: {err}"),
            ));
        }
    };
    let Some(obj) = val.as_object() else {
        return Some(v1_error(
            &Value::Null,
            -32600,
            "request must be a JSON object",
        ));
    };
    let is_jsonrpc2 = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
    let has_id = obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    if !is_jsonrpc2
        && let Some(proto) = obj.get("protocol").and_then(Value::as_i64)
        && proto != 1
    {
        return Some(v1_error(
            &id,
            -32600,
            &format!("unsupported rpc protocol: {proto}"),
        ));
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(proto_error(
            is_jsonrpc2,
            &id,
            -32600,
            "missing string 'method'",
        ));
    };
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    if is_jsonrpc2 && !has_id {
        drop(dispatch_method(method, &params, ctx));
        return None;
    }
    match dispatch_method(method, &params, ctx) {
        Ok(result) => Some(proto_ok(is_jsonrpc2, &id, &result)),
        Err((code, msg)) => Some(proto_error(is_jsonrpc2, &id, code, &msg)),
    }
}

fn dispatch_method(
    method: &str,
    params: &Value,
    ctx: &SimctlContext,
) -> Result<Value, (i32, String)> {
    match method {
        "rpc.discover" => Ok(rpc_discover_json()),
        "rpc.ping" => Ok(json!({ "pong": true, "protocol": 1 })),
        _ => {
            let Some(spec) = find_by_rpc(method) else {
                return Err((-32601, format!("unknown rpc method: {method}")));
            };
            execute_typed_command(ctx, spec, params).map_err(|err| (err.code, err.message))
        }
    }
}

fn proto_ok(is_jsonrpc2: bool, id: &Value, result: &Value) -> Value {
    if is_jsonrpc2 {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    } else {
        json!({ "protocol": 1, "id": id, "ok": true, "result": result })
    }
}

fn proto_error(is_jsonrpc2: bool, id: &Value, code: i32, message: &str) -> Value {
    if is_jsonrpc2 {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        })
    } else {
        v1_error(id, code, message)
    }
}

fn v1_error(id: &Value, code: i32, message: &str) -> Value {
    json!({
        "protocol": 1,
        "id": id,
        "ok": false,
        "error": { "code": code, "message": message },
    })
}

fn write_capped_line<W: Write>(writer: &mut W, resp: &Value) -> Result<(), String> {
    let mut encoded = serde_json::to_vec(resp).map_err(|e| format!("encode rpc resp: {e}"))?;
    if encoded.len() + 1 > MAX_RESPONSE_BYTES {
        let id = resp.get("id").cloned().unwrap_or(Value::Null);
        let is_v2 = resp.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
        let fallback = proto_error(is_v2, &id, -32603, "rpc response exceeds 1 MiB limit");
        encoded =
            serde_json::to_vec(&fallback).map_err(|e| format!("encode fallback resp: {e}"))?;
    }
    encoded.push(b'\n');
    writer
        .write_all(&encoded)
        .map_err(|e| format!("write rpc resp: {e}"))?;
    writer.flush().map_err(|e| format!("flush rpc resp: {e}"))
}

fn parse_rpc_args(args: &[String]) -> Result<RpcMode, String> {
    let usage = "usage: xsim rpc [--stdio | --socket <path> [--once] | --list | --schema [method]]";
    let mut idx = 0usize;
    let mut socket_path: Option<PathBuf> = None;
    let mut once = false;
    while idx < args.len() {
        let arg = args.get(idx).map_or_default(String::as_str);
        match arg {
            "--stdio" => {
                idx += 1;
            }
            "--once" => {
                once = true;
                idx += 1;
            }
            "--list" if args.len() == 1 => return Ok(RpcMode::List),
            "--schema" => {
                if idx + 1 == args.len() {
                    return Ok(RpcMode::Schema(None));
                }
                if idx + 2 == args.len()
                    && let Some(method) = args.get(idx + 1)
                {
                    return Ok(RpcMode::Schema(Some(method.clone())));
                }
                return Err(usage.to_owned());
            }
            "--socket" => {
                let Some(path) = args.get(idx + 1) else {
                    return Err(usage.to_owned());
                };
                socket_path = Some(PathBuf::from(path));
                idx += 2;
            }
            _ => return Err(usage.to_owned()),
        }
    }
    match socket_path {
        Some(path) => Ok(RpcMode::Socket { path, once }),
        None if !once => Ok(RpcMode::Stdio),
        None => Err(usage.to_owned()),
    }
}

fn ok_json(val: &Value) -> CliOutcome {
    let mut out = serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".to_owned());
    out.push('\n');
    CliOutcome {
        exit_code: 0,
        stdout: out,
        stderr: String::new(),
    }
}

fn trim_ascii_bytes(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let rest = bytes.get(start..).unwrap_or_default();
    let end = rest
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |i| i + 1);
    rest.get(..end).unwrap_or_default()
}
