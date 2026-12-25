//! JSON-RPC 2.0 MCP server over stdio exposing the unified `COMMAND_TABLE`.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::time::Duration;

use serde_json::{Value, json};
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_simctl::command_table::{
    CommandSpec, execute_typed_command, find_by_mcp, find_by_rpc, mcp_tools_list_json,
    typed_command,
};
use xsim_simctl::control::{
    Agent, Changed, Controls, IDLE_LIMIT, Refusal, User, changed_by, find_udid,
};
use xsim_simctl::execute::SimctlContext;

use crate::CliOutcome;
use crate::rpc::{MAX_REQUEST_BYTES, REQUEST_TOO_LARGE, RequestLine, read_request_line};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
/// The tool that shows and changes which agent controls a simulator. It is not a `simctl` command.
const CONTROL_TOOL: &str = "sim_control";
const SUPPORTED_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];

/// Handle buffered or schema-inspect `xsim mcp` invocation.
#[must_use]
pub fn handle_mcp(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
    stdin_bytes: Option<&[u8]>,
) -> CliOutcome {
    if let Err(err) = validate_mcp_args(args) {
        return CliOutcome {
            exit_code: 64,
            stdout: String::new(),
            stderr: format!("{err}\n"),
        };
    }
    if args.first().map(String::as_str) == Some("--tools") {
        let mut stdout = serde_json::to_string_pretty(&tools_list())
            .unwrap_or_else(|_| "{\"tools\":[]}".to_owned());
        stdout.push('\n');
        return CliOutcome {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        };
    }
    let paths = match XsimPaths::from_env_map(env_vars) {
        Ok(p) => p,
        Err(err) => {
            return CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{err}\n"),
            };
        }
    };
    let ctx = SimctlContext {
        paths,
        engine,
        env_vars: env_vars.clone(),
        stdin_bytes: None,
    };
    let mut out = Vec::new();
    let input = stdin_bytes.unwrap_or(&[]);
    if let Err(err) = serve_mcp_stream(io::Cursor::new(input), &mut out, &ctx) {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{err}\n"),
        };
    }
    CliOutcome {
        exit_code: 0,
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::new(),
    }
}

/// Run interactive streaming MCP stdio server without waiting for EOF.
///
/// # Errors
/// Returns an error string on invalid arguments, path failure, or stream I/O error.
pub fn run_mcp_stdio_interactive(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
) -> Result<i32, String> {
    if let Err(err) = validate_mcp_args(args) {
        io::stderr()
            .write_all(format!("{err}\n").as_bytes())
            .map_err(|e| e.to_string())?;
        return Ok(64);
    }
    if args.first().map(String::as_str) == Some("--tools") {
        let outcome = handle_mcp(args, env_vars, engine, None);
        io::stdout()
            .write_all(outcome.stdout.as_bytes())
            .map_err(|e| e.to_string())?;
        return Ok(outcome.exit_code);
    }
    let paths = XsimPaths::from_env_map(env_vars).map_err(|e| e.to_string())?;
    let ctx = SimctlContext {
        paths,
        engine,
        env_vars: env_vars.clone(),
        stdin_bytes: None,
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_mcp_stream(stdin.lock(), stdout.lock(), &ctx)?;
    Ok(0)
}

/// Serve JSON-RPC 2.0 MCP requests line-by-line over `reader` and `writer`.
///
/// # Errors
/// Returns an error string when reading or writing fails.
pub fn serve_mcp_stream<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    ctx: &SimctlContext,
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(MAX_REQUEST_BYTES + 1);
    let mut session = Session::new(ctx)?;
    loop {
        let response = match read_request_line(&mut reader, &mut buf)
            .map_err(|e| format!("mcp read failed: {e}"))?
        {
            RequestLine::Eof => return Ok(()),
            RequestLine::TooLong => {
                let error = jsonrpc_err(&Value::Null, -32600, REQUEST_TOO_LARGE);
                return write_response(&mut writer, &error);
            }
            RequestLine::Data(bytes) => match std::str::from_utf8(bytes) {
                Ok(line) if line.trim().is_empty() => continue,
                Ok(line) => session.process_line(line.trim()),
                Err(_) => Some(jsonrpc_err(
                    &Value::Null,
                    -32700,
                    "Parse error: invalid UTF-8",
                )),
            },
        };
        if let Some(resp) = response {
            write_response(&mut writer, &resp)?;
        }
    }
}

fn write_response(writer: &mut impl Write, response: &Value) -> Result<(), String> {
    let mut bytes =
        serde_json::to_vec(response).map_err(|e| format!("encode mcp response: {e}"))?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .map_err(|e| format!("write mcp response: {e}"))?;
    writer
        .flush()
        .map_err(|e| format!("flush mcp response: {e}"))
}

/// One connected client.
struct Session<'a> {
    ctx: &'a SimctlContext,
    agent: Agent,
    controls: Controls,
}

impl<'a> Session<'a> {
    fn new(ctx: &'a SimctlContext) -> Result<Self, String> {
        Ok(Self {
            ctx,
            agent: Agent::new("unnamed")?,
            controls: Controls::new(&ctx.paths),
        })
    }

    fn process_line(&mut self, trimmed: &str) -> Option<Value> {
        let val: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                return Some(jsonrpc_err(
                    &Value::Null,
                    -32700,
                    &format!("Parse error: {err}"),
                ));
            }
        };
        let Some(obj) = val.as_object() else {
            return Some(jsonrpc_err(&Value::Null, -32600, "Invalid Request"));
        };
        let has_id = obj.contains_key("id");
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(jsonrpc_err(&id, -32600, "jsonrpc must be '2.0'"));
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(jsonrpc_err(&id, -32600, "Missing method"));
        };
        if !has_id || method.starts_with("notifications/") {
            return None;
        }
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        Some(self.dispatch(&id, method, &params))
    }

    fn dispatch(&mut self, id: &Value, method: &str, params: &Value) -> Value {
        match method {
            "initialize" => {
                let client = &params["clientInfo"];
                if let Some(name) = client["title"].as_str().or_else(|| client["name"].as_str()) {
                    self.agent.set_label(name);
                }
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_PROTOCOL_VERSION);
                let version = if SUPPORTED_VERSIONS.contains(&requested) {
                    requested
                } else {
                    DEFAULT_PROTOCOL_VERSION
                };
                jsonrpc_ok(
                    id,
                    &json!({
                        "protocolVersion": version,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": "xsim-mcp",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }),
                )
            }
            "ping" => jsonrpc_ok(id, &json!({})),
            "tools/list" => jsonrpc_ok(id, &tools_list()),
            "tools/call" => self.call(id, params),
            _ => jsonrpc_err(id, -32601, &format!("Method not found: {method}")),
        }
    }

    fn call(&mut self, id: &Value, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_err(id, -32602, "tools/call requires string 'name'");
        };
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let answer = if name == CONTROL_TOOL {
            self.control(&args)
        } else if let Some(spec) = find_by_mcp(name).or_else(|| find_by_rpc(name)) {
            self.run(spec, &args)
        } else {
            return jsonrpc_err(id, -32602, &format!("Unknown tool: {name}"));
        };
        match answer {
            Ok(val) => {
                let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_owned());
                jsonrpc_ok(
                    id,
                    &json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": val,
                        "isError": false
                    }),
                )
            }
            Err(message) => jsonrpc_ok(
                id,
                &json!({
                    "content": [{ "type": "text", "text": message }],
                    "isError": true
                }),
            ),
        }
    }

    /// Run a tool. A tool that changes simulators gets control of them first.
    fn run(&mut self, spec: &CommandSpec, args: &Value) -> Result<Value, String> {
        let (command, _) = typed_command(spec, args).map_err(|err| err.message)?;
        let udids = match changed_by(&command) {
            Changed::None => Vec::new(),
            Changed::Devices(selectors) => {
                let udids = selectors
                    .iter()
                    .filter_map(|name| find_udid(self.ctx, name));
                udids.collect()
            }
            Changed::All => {
                let all = self.controls.all(&self.agent);
                if let Some((udid, user, _)) = all.into_iter().find(|(_, _, ours)| !ours) {
                    return Err(in_use(&udid, &user));
                }
                Vec::new()
            }
        };
        // Get all of them before the command keeps any of them busy.
        for limit in [Some(IDLE_LIMIT), None] {
            for udid in &udids {
                self.claim(udid, limit, false)?;
            }
        }
        let result = execute_typed_command(self.ctx, spec, args);
        for udid in &udids {
            // The simulator may be gone now, and then its record goes too.
            if find_udid(self.ctx, udid).is_none() {
                self.controls.release(udid, &self.agent);
            } else {
                // Fails when another agent took over meanwhile. The answer to this command stays the same.
                drop(self.claim(udid, Some(IDLE_LIMIT), false));
            }
        }
        result.map_err(|err| err.message)
    }

    fn claim(&self, udid: &str, limit: Option<Duration>, take_over: bool) -> Result<(), String> {
        let claimed = self.controls.claim(udid, &self.agent, limit, take_over);
        claimed.map_err(|refusal| match refusal {
            Refusal::InUse(user) => in_use(udid, &user),
            Refusal::Failed(err) => err,
        })
    }

    /// The control tool.
    fn control(&self, args: &Value) -> Result<Value, String> {
        let action = args["action"].as_str().unwrap_or("status");
        let udid = args["device"]
            .as_str()
            .map(|name| find_udid(self.ctx, name).ok_or_else(|| format!("Invalid device: {name}")));
        match (action, udid.transpose()?) {
            ("status", _) => {}
            ("take", Some(udid)) => self.claim(&udid, Some(IDLE_LIMIT), true)?,
            ("release", Some(udid)) => self.controls.release(&udid, &self.agent),
            ("take" | "release", None) => return Err(format!("{action} needs a device")),
            _ => return Err(format!("Unknown action: {action}")),
        }
        let all = self.controls.all(&self.agent);
        let list = all.iter().map(|(udid, user, ours)| {
            json!({
                "device": udid,
                "agent": user.label,
                "is_you": ours,
                "idle_seconds": user.idle.as_secs(),
            })
        });
        Ok(json!({ "controlled": list.collect::<Vec<_>>() }))
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        for (udid, _, ours) in self.controls.all(&self.agent) {
            if ours {
                self.controls.release(&udid, &self.agent);
            }
        }
    }
}

fn in_use(udid: &str, user: &User) -> String {
    let (name, idle) = (&user.label, user.idle.as_secs());
    let wait = user.free_in.map_or_else(
        || "It is running a command now.".to_owned(),
        |left| {
            format!(
                "It becomes free in {} s without another change.",
                left.as_secs().max(1)
            )
        },
    );
    format!(
        "Another agent ({name}) is using simulator {udid}; its last change was {idle} s ago. {wait} Use or create \
         another simulator. Take this one over with {CONTROL_TOOL} only when the user wants that."
    )
}

/// The tools of the command table, and our own.
fn tools_list() -> Value {
    let mut list = mcp_tools_list_json();
    if let Some(tools) = list.get_mut("tools").and_then(Value::as_array_mut) {
        tools.push(json!({
            "name": CONTROL_TOOL,
            "description": "Show which agents are using simulators, take one over, or release one. A tool that changes a simulator takes control of it by itself, and keeps it until 5 minutes after the last change.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "take", "release"],
                        "description": "take: only when the user wants to stop the other agent from using it"
                    },
                    "device": {
                        "type": "string",
                        "description": "Device UDID, case-insensitive name, or 'booted'. Needed for take and release"
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true }
        }));
    }
    list
}

fn validate_mcp_args(args: &[String]) -> Result<(), String> {
    match args {
        [] => Ok(()),
        [flag] if matches!(flag.as_str(), "--stdio" | "--tools") => Ok(()),
        _ => Err("usage: xsim mcp [--stdio | --tools | setup]".to_owned()),
    }
}

fn jsonrpc_ok(id: &Value, result: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_err(id: &Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{MAX_REQUEST_BYTES, Value, io, json, serve_mcp_stream};
    use crate::tests::stream_context;
    use std::io::{BufReader, Read};

    #[test]
    fn oversized_mcp_request_stops_at_first_excess_byte() -> Result<(), String> {
        let size = 100 * 1024 * 1024;
        let mut input = BufReader::new(io::repeat(b'x')).take(size);
        let mut output = Vec::new();
        serve_mcp_stream(&mut input, &mut output, &stream_context())?;
        assert_eq!(size - input.limit(), MAX_REQUEST_BYTES as u64 + 1);
        let error: Value = serde_json::from_slice(&output).map_err(|e| e.to_string())?;
        assert_eq!(error.get("jsonrpc"), Some(&json!("2.0")));
        assert_eq!(error.pointer("/error/code"), Some(&json!(-32600)));
        Ok(())
    }

    #[test]
    fn invalid_utf8_is_a_parse_error_and_next_request_succeeds() -> Result<(), String> {
        let input = b"\xff\n{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\"}\n";
        let mut output = Vec::new();
        serve_mcp_stream(input.as_slice(), &mut output, &stream_context())?;
        let replies = serde_json::Deserializer::from_slice(&output)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let [error, ping] = replies.as_slice() else {
            return Err(format!("expected two replies, got {replies:?}"));
        };
        assert_eq!(error.get("jsonrpc"), Some(&json!("2.0")));
        assert_eq!(error.get("id"), Some(&Value::Null));
        assert_eq!(error.pointer("/error/code"), Some(&json!(-32700)));
        assert_eq!(*ping, json!({"jsonrpc":"2.0","id":42,"result":{}}));
        Ok(())
    }
}
