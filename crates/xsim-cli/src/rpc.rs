//! Unified `xsim rpc` server supporting both `xtoolbox serve` line-delimited
//! JSON RPC v1 (`protocol: 1`) and standard JSON-RPC 2.0 (`jsonrpc: "2.0"`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_simctl::command_table::{
    command_input_schema, execute_typed_command, find_by_rpc, rpc_discover_json,
};
use xsim_simctl::execute::SimctlContext;

use crate::CliOutcome;

/// Maximum request payload, excluding the newline delimiter.
pub(crate) const MAX_REQUEST_BYTES: usize = 64 * 1024;
pub(crate) const REQUEST_TOO_LARGE: &str = "request line exceeds 64 KiB limit";
/// Maximum time spent waiting for progress on a client socket.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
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

pub(crate) enum RequestLine<'a> {
    Eof,
    TooLong,
    Data(&'a [u8]),
}

/// Read at most one byte past the limit. On overflow the caller must end the
/// stream so an unterminated request cannot block draining or become two calls.
pub(crate) fn read_request_line<'a>(
    reader: &mut impl BufRead,
    buf: &'a mut Vec<u8>,
) -> io::Result<RequestLine<'a>> {
    buf.clear();
    let mut bounded = reader.take(MAX_REQUEST_BYTES as u64 + 1);
    if bounded.read_until(b'\n', buf)? == 0 {
        return Ok(RequestLine::Eof);
    }
    let line = buf.strip_suffix(b"\n").unwrap_or(buf);
    if line.len() > MAX_REQUEST_BYTES {
        return Ok(RequestLine::TooLong);
    }
    Ok(RequestLine::Data(line))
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
    let mut buf = Vec::with_capacity(MAX_REQUEST_BYTES + 1);
    loop {
        let line = match read_request_line(&mut reader, &mut buf)
            .map_err(|e| format!("rpc read failed: {e}"))?
        {
            RequestLine::Eof => return Ok(()),
            RequestLine::TooLong => {
                let error = v1_error(&Value::Null, -32600, REQUEST_TOO_LARGE);
                return write_capped_line(&mut writer, &error);
            }
            RequestLine::Data(line) => line.trim_ascii(),
        };
        if !line.is_empty()
            && let Some(resp) = process_rpc_line(line, ctx)
        {
            write_capped_line(&mut writer, &resp)?;
        }
    }
}

/// Bind a `0600` Unix domain socket and serve line-delimited RPC requests.
///
/// # Errors
/// Returns an error string if binding, chmod, or accepting fails.
pub fn serve_rpc_socket(path: &Path, once: bool, ctx: &SimctlContext) -> Result<(), String> {
    prepare_socket_path(path)?;
    let listener =
        UnixListener::bind(path).map_err(|e| format!("bind rpc socket {}: {e}", path.display()))?;
    let bound = socket_metadata(path).map_err(|e| format!("stat rpc socket: {e}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod rpc socket {}: {e}", path.display()))?;
    for stream_res in listener.incoming() {
        let stream = stream_res.map_err(|e| format!("accept rpc socket: {e}"))?;
        if let Err(err) = serve_client(&stream, ctx) {
            writeln!(io::stderr().lock(), "rpc socket {}: {err}", path.display())
                .map_err(|e| format!("write rpc diagnostic: {e}"))?;
        }
        if once {
            break;
        }
    }
    remove_socket(path, &bound)
}

fn serve_client(stream: &UnixStream, ctx: &SimctlContext) -> Result<(), String> {
    stream
        .set_read_timeout(Some(CLIENT_TIMEOUT))
        .map_err(|e| format!("set read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(CLIENT_TIMEOUT))
        .map_err(|e| format!("set write timeout: {e}"))?;
    serve_rpc_stream(BufReader::new(stream), stream, ctx)
}

fn socket_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() {
        return Err(io::Error::other(format!(
            "refusing to remove non-socket: {}",
            path.display()
        )));
    }
    Ok(meta)
}

fn remove_socket(path: &Path, expected: &fs::Metadata) -> Result<(), String> {
    let current = socket_metadata(path).map_err(|e| format!("stat rpc socket: {e}"))?;
    if (current.dev(), current.ino()) != (expected.dev(), expected.ino()) {
        return Err(format!(
            "refusing to remove replaced socket: {}",
            path.display()
        ));
    }
    fs::remove_file(path).map_err(|e| format!("remove rpc socket {}: {e}", path.display()))
}

fn prepare_socket_path(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create socket parent {}: {e}", parent.display()))?;
    }
    let meta = match socket_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("check rpc socket {}: {err}", path.display())),
    };
    match UnixStream::connect(path) {
        Ok(_) => Err(format!("rpc socket already active: {}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => remove_socket(path, &meta),
        Err(err) => Err(format!("connect rpc socket {}: {err}", path.display())),
    }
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
    let has_id = obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let is_jsonrpc2 = obj.contains_key("jsonrpc");
    if let Some(version) = obj.get("jsonrpc")
        && version != "2.0"
    {
        return Some(proto_error(true, &id, -32600, "jsonrpc must be '2.0'"));
    }
    if let Some(proto) = obj.get("protocol")
        && proto.as_i64() != Some(1)
    {
        return Some(proto_error(
            is_jsonrpc2,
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
    let valid_value = |value: &str| !value.is_empty() && !value.starts_with('-');
    let socket = |path: &str, once| {
        if !valid_value(path) {
            return Err(usage.to_owned());
        }
        Ok(RpcMode::Socket {
            path: path.into(),
            once,
        })
    };
    match args {
        [] => Ok(RpcMode::Stdio),
        [flag] if flag == "--stdio" => Ok(RpcMode::Stdio),
        [flag] if flag == "--list" => Ok(RpcMode::List),
        [flag] if flag == "--schema" => Ok(RpcMode::Schema(None)),
        [flag, method] if flag == "--schema" && valid_value(method) => {
            Ok(RpcMode::Schema(Some(method.clone())))
        }
        [flag, path] if flag == "--socket" => socket(path, false),
        [flag, path, once] if flag == "--socket" && once == "--once" => socket(path, true),
        [once, flag, path] if flag == "--socket" && once == "--once" => socket(path, true),
        _ => Err(usage.to_owned()),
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

#[cfg(test)]
mod tests {
    use super::{
        BufReader, CLIENT_TIMEOUT, MAX_REQUEST_BYTES, PathBuf, Read, RequestLine, RpcMode,
        UnixListener, UnixStream, Value, fs, io, json, parse_rpc_args, prepare_socket_path,
        process_rpc_line, read_request_line, serve_client, serve_rpc_stream,
    };
    use crate::tests::stream_context;
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    /// Wait until every holder has closed the listener at `path`.
    ///
    /// A child that a concurrent test forks holds a copy of the listener until it executes its
    /// program, so the socket can accept a connection briefly after this process closes it.
    fn wait_for_listener_close(path: &Path) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match UnixStream::connect(path) {
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => return Ok(()),
                Err(err) => return Err(err),
                Ok(_) if Instant::now() >= deadline => {
                    return Err(io::Error::other("listener still open"));
                }
                Ok(_) => thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    #[test]
    fn oversized_rpc_request_stops_at_first_excess_byte() -> Result<(), String> {
        let size = 100 * 1024 * 1024;
        let mut input = BufReader::new(io::repeat(b' ')).take(size);
        let mut output = Vec::new();
        serve_rpc_stream(&mut input, &mut output, &stream_context())?;
        assert_eq!(size - input.limit(), MAX_REQUEST_BYTES as u64 + 1);
        let error: Value = serde_json::from_slice(&output).map_err(|e| e.to_string())?;
        assert_eq!(error.pointer("/error/code"), Some(&json!(-32600)));
        Ok(())
    }

    #[test]
    fn exact_limit_allows_delimiter_or_eof() -> io::Result<()> {
        let mut bytes = vec![b'x'; MAX_REQUEST_BYTES];
        let mut buf = Vec::new();
        for _ in 0..2 {
            let mut input = bytes.as_slice();
            assert!(matches!(read_request_line(&mut input, &mut buf)?,
                RequestLine::Data(data) if data.len() == MAX_REQUEST_BYTES));
            assert!(matches!(
                read_request_line(&mut input, &mut buf)?,
                RequestLine::Eof
            ));
            bytes.push(b'\n');
        }
        Ok(())
    }

    #[test]
    fn rpc_modes_are_exclusive_and_socket_paths_are_required() {
        for args in [
            &["--stdio", "--socket", "rpc.sock"][..],
            &["--socket", "rpc.sock", "--stdio"],
            &["--stdio", "--schema"],
            &["--schema", "--stdio"],
            &["--once", "--schema"],
            &["--socket", "--once"],
            &["--socket", "-h"],
            &["--socket", ""],
            &["--socket"],
            &["--once"],
        ] {
            let args: Vec<_> = args.iter().copied().map(str::to_owned).collect();
            assert!(parse_rpc_args(&args).is_err(), "{args:?}");
        }
        for args in [
            ["--socket", "rpc.sock", "--once"],
            ["--once", "--socket", "rpc.sock"],
        ] {
            assert_eq!(
                parse_rpc_args(&args.map(str::to_owned)),
                Ok(RpcMode::Socket {
                    path: "rpc.sock".into(),
                    once: true,
                })
            );
        }
    }

    #[test]
    fn malformed_version_fields_do_not_fall_back_to_rpc_v1() {
        for line in [
            r#"{"jsonrpc":"1.0","id":7,"method":"rpc.ping"}"#,
            r#"{"jsonrpc":null,"id":7,"method":"rpc.ping"}"#,
            r#"{"protocol":"1","id":7,"method":"rpc.ping"}"#,
            r#"{"jsonrpc":"2.0","protocol":false,"id":7,"method":"rpc.ping"}"#,
        ] {
            let response =
                process_rpc_line(line.as_bytes(), &stream_context()).unwrap_or(Value::Null);
            assert_eq!(response.pointer("/error/code"), Some(&json!(-32600)));
            assert_eq!(response.get("id"), Some(&json!(7)));
        }
    }

    #[test]
    fn socket_preparation_preserves_non_sockets_and_active_listeners() -> io::Result<()> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let guard = TempDirGuard(PathBuf::from(format!("/tmp/xsim-rpc-{nanos}")));
        let root = &guard.0;
        fs::create_dir(root)?;
        let file = root.join("file");
        let link = root.join("link");
        fs::write(&file, "keep")?;
        symlink("missing", &link)?;
        for path in [root, &file, &link] {
            assert!(prepare_socket_path(path).is_err_and(|err| err.contains("non-socket")));
        }
        assert_eq!(fs::read_to_string(&file)?, "keep");
        assert_eq!(fs::read_link(&link)?, PathBuf::from("missing"));

        let socket = root.join("rpc.sock");
        let listener = UnixListener::bind(&socket)?;
        assert!(prepare_socket_path(&socket).is_err_and(|err| err.contains("active")));
        drop(listener);
        wait_for_listener_close(&socket)?;
        prepare_socket_path(&socket).map_err(io::Error::other)?;
        assert!(!socket.try_exists()?);
        Ok(())
    }

    #[test]
    fn socket_client_sets_both_timeouts() -> io::Result<()> {
        let (client, server) = UnixStream::pair()?;
        drop(client);
        serve_client(&server, &stream_context()).map_err(io::Error::other)?;
        assert_eq!(server.read_timeout()?, Some(CLIENT_TIMEOUT));
        assert_eq!(server.write_timeout()?, Some(CLIENT_TIMEOUT));
        Ok(())
    }
}
