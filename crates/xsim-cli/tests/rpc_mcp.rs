//! Integration tests for unified command table, `xsim rpc`, and `xsim mcp`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use xsim_cli::{run_cli, run_cli_with_stdin};
use xsim_simctl::store::{DeviceSet, StoredDevice, save_device_set};

fn fresh_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/xcli-{label}-{}-{nanos}", std::process::id()));
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

fn env_for(root: &Path) -> BTreeMap<String, String> {
    let apple = root.join("apple");
    let runtimes = root.join("runtimes");
    let state = root.join("state");
    assert!(fs::create_dir_all(&apple).is_ok());
    assert!(fs::create_dir_all(&runtimes).is_ok());
    assert!(fs::create_dir_all(&state).is_ok());
    BTreeMap::from([
        ("XSIM_APPLE_STORE".to_owned(), apple.display().to_string()),
        (
            "XSIM_RUNTIMES_DIR".to_owned(),
            runtimes.display().to_string(),
        ),
        ("XSIM_STATE_DIR".to_owned(), state.display().to_string()),
    ])
}

fn seed_device(root: &Path, udid: &str, name: &str) {
    let paths = xsim_core::env::XsimPaths {
        apple_store: root.join("apple"),
        runtimes_dir: root.join("runtimes"),
        state_dir: root.join("state"),
    };
    let set = DeviceSet {
        devices: vec![StoredDevice {
            udid: udid.to_owned(),
            name: name.to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-16".to_owned(),
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            created_at_epoch_s: 1,
            last_booted_at: None,
        }],
        ..DeviceSet::default()
    };
    assert!(save_device_set(&paths, &set).is_ok());
}

fn assert_discovered(schema: &Value, key: &str, name: &str) {
    let entries = schema
        .get(key)
        .and_then(Value::as_array)
        .map_or_default(Vec::as_slice);
    assert_eq!(
        entries.len(),
        xsim_simctl::command_table::COMMAND_TABLE.len()
    );
    assert!(
        entries
            .iter()
            .any(|item| item.get("name").and_then(Value::as_str) == Some(name))
    );
}

fn parse_lines(raw: &str) -> Vec<Value> {
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

#[test]
fn rpc_schema_list_and_xtoolbox_v1_plus_jsonrpc2_stdio_roundtrip() {
    let root = fresh_temp_dir("rpc-stdio");
    let env = env_for(&root);
    let udid = "11111111-1111-4111-8111-111111111111";
    seed_device(&root, udid, "RpcPhone");

    let list_out = run_cli(&["rpc".to_owned(), "--list".to_owned()], &env);
    assert_eq!(list_out.exit_code, 0);
    assert_eq!(list_out.stderr, "");
    let disc: Value = serde_json::from_str(&list_out.stdout).unwrap_or(Value::Null);
    assert_eq!(disc.get("protocol").and_then(Value::as_i64), Some(1));
    assert_discovered(&disc, "methods", "sim.biometric");

    let reqs = build_sample_rpc_requests(udid);
    let mut stdin_text = String::new();
    for r in &reqs {
        stdin_text.push_str(&serde_json::to_string(r).unwrap_or_default());
        stdin_text.push('\n');
    }

    let out = run_cli_with_stdin(&["rpc".to_owned()], &env, Some(stdin_text.as_bytes()));
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(out.stderr, "");
    verify_sample_rpc_responses(&parse_lines(&out.stdout));
    assert!(fs::remove_dir_all(&root).is_ok());
}

fn build_sample_rpc_requests(udid: &str) -> Vec<Value> {
    let pem = "-----BEGIN CERTIFICATE-----
MIIBgzCCASqgAwIBAgIBATAKBggqhkjOPQQDAjAhMQswCQYDVQQGEwJ1czESMBAG
A1UEAwwJWHNpbSBUZXN0MB4XDTI2MTIxMjE4MDYwNloXDTM2MTIwOTE4MDYwNlow
ITELMAkGA1UEBhMCdXMxEjAQBgNVBAMMCVhzaW0gVGVzdDBZMBMGByqGSM49AgEG
CCqGSM49AwEHA0IABNmwTGX4680vQxSWLo+wqzaVyR6G+rDDfcwSz+LaOLObpiKc
Wn3g22PwqC3H0g+l2gqFbXg7JoV4wYR0nrTT2B2jUzBRMB0GA1UdDgQWBBTvk9OU
wxc6y3z0l5hXHfz/EhSdVTAfBgNVHSMEGDAWgBTvk9OUwxc6y3z0l5hXHfz/EhSd
VTAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cAMEQCIBv6atpfOyidd0n5
UbUYkf3iK3uMUSVk9m6BRBCqRqZFAiBzVDbVnT372IzNAN54/cnEt+KHSXopG52g
q0V6085OQA==
-----END CERTIFICATE-----
";
    vec![
        json!({"protocol": 1, "id": 1, "method": "rpc.ping"}),
        json!({"protocol": 1, "id": 2, "method": "sim.devices", "params": {}}),
        json!({"protocol": 1, "id": 3, "method": "sim.runtimes", "params": {}}),
        json!({"protocol": 1, "id": 4, "method": "sim.clone", "params": {"device": udid, "new_name": "ClonedRpc"}}),
        json!({"protocol": 1, "id": 5, "method": "sim.keychain", "params": {"device": udid, "action": "add-root-cert", "pem": pem}}),
        json!({"protocol": 1, "id": 6, "method": "sim.pbpaste", "params": {"device": udid}}),
        json!({"jsonrpc": "2.0", "id": "v2-ok", "method": "sim.list", "params": {"filter": "devices"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/ignored"}),
        json!({"jsonrpc": "2.0", "id": "v2-missing", "method": "sim.no_such_verb"}),
        json!({"protocol": 99, "id": 9, "method": "rpc.ping"}),
    ]
}

fn verify_sample_rpc_responses(resps: &[Value]) {
    assert_eq!(resps.len(), 9);
    assert_eq!(
        resps
            .first()
            .and_then(|v| v.get("ok"))
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(
        resps
            .get(3)
            .and_then(|v| v.get("result"))
            .and_then(|r| r.get("udid"))
            .is_some_and(Value::is_string)
    );
    assert_eq!(
        resps
            .get(4)
            .and_then(|v| v.get("ok"))
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        resps
            .get(5)
            .and_then(|v| v.get("error"))
            .and_then(|e| e.get("code"))
            .and_then(Value::as_i64),
        Some(-32149)
    );
    assert_eq!(
        resps
            .get(6)
            .and_then(|v| v.get("jsonrpc"))
            .and_then(Value::as_str),
        Some("2.0")
    );
    assert_eq!(
        resps
            .get(7)
            .and_then(|v| v.get("error"))
            .and_then(|e| e.get("code"))
            .and_then(Value::as_i64),
        Some(-32601)
    );
    assert_eq!(
        resps
            .get(8)
            .and_then(|v| v.get("ok"))
            .and_then(Value::as_bool),
        Some(false)
    );
}

#[test]
fn rpc_unix_socket_sets_0600_mode_and_serves_xtoolbox_requests() {
    let root = fresh_temp_dir("rpc-sock");
    let env = env_for(&root);
    seed_device(&root, "22222222-2222-4222-8222-222222222222", "SockPhone");
    let sock_path = root.join("rpc.sock");
    let sock_arg = sock_path.display().to_string();
    let env_bg = env;

    let server = thread::spawn(move || {
        run_cli(
            &[
                "rpc".to_owned(),
                "--socket".to_owned(),
                sock_arg,
                "--once".to_owned(),
            ],
            &env_bg,
        )
    });

    let mut connected = None;
    for _ in 0..40 {
        if let Ok(stream) = UnixStream::connect(&sock_path) {
            connected = Some(stream);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let Some(mut stream) = connected else {
        assert!(sock_path.exists());
        return;
    };
    let mode = fs::metadata(&sock_path).map_or(0, |m| m.permissions().mode() & 0o777);
    assert_eq!(mode, 0o600);

    let msg = b"{\"protocol\":1,\"id\":42,\"method\":\"sim.devices\",\"params\":{}}\n";
    assert!(stream.write_all(msg).is_ok());
    assert!(stream.flush().is_ok());
    drop(stream.shutdown(std::net::Shutdown::Write));
    let mut line = String::new();
    let mut reader = BufReader::new(&stream);
    assert!(reader.read_line(&mut line).is_ok());
    let resp: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    assert_eq!(resp.get("protocol").and_then(Value::as_i64), Some(1));
    assert_eq!(resp.get("id").and_then(Value::as_i64), Some(42));
    assert_eq!(resp.get("ok").and_then(Value::as_bool), Some(true));
    assert!(resp.get("result").and_then(|r| r.get("devices")).is_some());

    if let Ok(srv_outcome) = server.join() {
        assert_eq!(srv_outcome.exit_code, 0);
    }
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn mcp_stdio_protocol_tools_list_and_call_roundtrip() {
    let root = fresh_temp_dir("mcp");
    let env = env_for(&root);
    let udid = "33333333-3333-4333-8333-333333333333";
    seed_device(&root, udid, "McpPhone");

    let tools_out = run_cli(&["mcp".to_owned(), "--tools".to_owned()], &env);
    assert_eq!(tools_out.exit_code, 0);
    let mut tools_json: Value = serde_json::from_str(&tools_out.stdout).unwrap_or(Value::Null);
    let last = tools_json
        .pointer_mut("/tools")
        .and_then(Value::as_array_mut);
    let control = last.and_then(Vec::pop).unwrap_or(Value::Null);
    assert_eq!(control.get("name"), Some(&json!("sim_control")));
    assert_discovered(&tools_json, "tools", "sim_biometric");

    let msgs = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "sim_devices", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "sim_clone", "arguments": {"device": udid, "new_name": "McpClone"}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "sim_boot", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "nonexistent_tool", "arguments": {}}}),
    ];
    let mut input = String::new();
    for m in &msgs {
        input.push_str(&serde_json::to_string(m).unwrap_or_default());
        input.push('\n');
    }
    let out = run_cli_with_stdin(&["mcp".to_owned()], &env, Some(input.as_bytes()));
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.stderr, "");
    let resps = parse_lines(&out.stdout);
    assert_eq!(resps.len(), 7);
    assert_eq!(
        resps
            .first()
            .and_then(|v| v.get("result"))
            .and_then(|r| r.get("protocolVersion"))
            .and_then(Value::as_str),
        Some("2024-11-05")
    );
    assert_eq!(
        resps
            .get(4)
            .and_then(|v| v.get("result"))
            .and_then(|r| r.get("isError"))
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        resps
            .get(5)
            .and_then(|v| v.get("result"))
            .and_then(|r| r.get("isError"))
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        resps
            .get(6)
            .and_then(|v| v.get("error"))
            .and_then(|e| e.get("code"))
            .and_then(Value::as_i64),
        Some(-32602)
    );
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn interactive_mcp_subprocess_streams_response_before_stdin_eof() {
    let root = fresh_temp_dir("mcp-live-pipe");
    let env = env_for(&root);
    let bin = env!("CARGO_BIN_EXE_xsim");
    let mut child = match Command::new(bin)
        .arg("mcp")
        .envs(&env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            assert_eq!(err.to_string(), "");
            return;
        }
    };

    let Some(mut child_stdin) = child.stdin.take() else {
        drop(child.kill());
        return;
    };
    let Some(child_stdout) = child.stdout.take() else {
        drop(child.kill());
        return;
    };
    let mut reader = BufReader::new(child_stdout);

    // Send one request while keeping stdin OPEN - proves no read_to_end EOF deadlock.
    let init_line = b"{\"jsonrpc\":\"2.0\",\"id\":101,\"method\":\"initialize\",\"params\":{}}\n";
    assert!(child_stdin.write_all(init_line).is_ok());
    assert!(child_stdin.flush().is_ok());

    let mut first_resp = String::new();
    assert!(reader.read_line(&mut first_resp).is_ok());
    let parsed: Value = serde_json::from_str(&first_resp).unwrap_or(Value::Null);
    assert_eq!(parsed.get("id").and_then(Value::as_i64), Some(101));
    assert!(
        parsed
            .get("result")
            .and_then(|r| r.get("serverInfo"))
            .is_some()
    );

    drop(child_stdin);
    if let Ok(status) = child.wait() {
        assert!(status.success());
    }
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn rpc_and_mcp_reject_bad_flags_with_exit_64_in_cli_and_binary() {
    let root = fresh_temp_dir("badflags");
    let env = env_for(&root);
    let rpc_cli = run_cli(&["rpc".to_owned(), "--badflag".to_owned()], &env);
    assert_eq!(rpc_cli.exit_code, 64);
    let mcp_cli = run_cli(&["mcp".to_owned(), "--badflag".to_owned()], &env);
    assert_eq!(mcp_cli.exit_code, 64);

    let bin = env!("CARGO_BIN_EXE_xsim");
    for sub in ["rpc", "mcp"] {
        if let Ok(out) = Command::new(bin)
            .args([sub, "--badflag"])
            .envs(&env)
            .output()
        {
            assert_eq!(out.status.code(), Some(64), "subcommand {sub} badflag exit");
        }
    }
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn mac_ref_parity_runner_passes_against_built_xsim_binary() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let Some(repo_root) = manifest_dir.parent().and_then(Path::parent) else {
        panic!("CARGO_MANIFEST_DIR lacks workspace root parent");
    };
    let script = repo_root.join("runtime/mac_ref_parity.py");
    let bin = env!("CARGO_BIN_EXE_xsim");
    let Ok(output) = Command::new("python3")
        .arg(&script)
        .arg("--offline")
        .arg("--xsim-bin")
        .arg(bin)
        .current_dir(repo_root)
        .output()
    else {
        panic!("failed to spawn python3 for mac_ref_parity.py");
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "mac_ref_parity failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code()
    );
    let parsed: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    assert_eq!(
        parsed.get("schema").and_then(Value::as_str),
        Some("xsim-mac-ref-parity-v1")
    );
    assert_eq!(parsed.get("failed").and_then(Value::as_u64), Some(0));
    assert!(
        parsed
            .get("passed")
            .and_then(Value::as_u64)
            .is_some_and(|n| n >= 9)
    );
    let checks = parsed
        .get("checks")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    assert!(
        checks.iter().any(|c| {
            c.get("name").and_then(Value::as_str) == Some("sdk_framework_matrix_288")
                && c.get("detail")
                    .and_then(Value::as_str)
                    .is_some_and(|d| d.contains("sdk-disk=skipped"))
        }),
        "offline parity run must skip host ~/.swiftpm scan: {stdout}"
    );
}

/// A coding agent with its own `xsim mcp`.
struct McpAgent {
    server: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl McpAgent {
    fn start(name: &str, env: &BTreeMap<String, String>) -> std::io::Result<Self> {
        let mut server = Command::new(env!("CARGO_BIN_EXE_xsim"))
            .arg("mcp")
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let missing = || std::io::Error::other("no pipe");
        let input = server.stdin.take().ok_or_else(missing)?;
        let output = BufReader::new(server.stdout.take().ok_or_else(missing)?);
        let mut agent = Self {
            server,
            input,
            output,
        };
        agent.request(
            "initialize",
            &json!({"clientInfo": {"name": name, "version": "1"}}),
        )?;
        Ok(agent)
    }

    fn request(&mut self, method: &str, params: &Value) -> std::io::Result<Value> {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        writeln!(self.input, "{request}")?;
        let mut line = String::new();
        self.output.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }

    /// The text of the answer, and whether it is an error.
    fn call(&mut self, tool: &str, args: &Value) -> std::io::Result<(bool, String)> {
        let answer = self.request("tools/call", &json!({"name": tool, "arguments": args}))?;
        let field = |path| answer.pointer(path).unwrap_or(&Value::Null);
        let text = field("/result/content/0/text").as_str().unwrap_or_default();
        Ok((*field("/result/isError") != false, text.to_owned()))
    }
}

#[test]
fn a_second_agent_waits_until_the_first_is_done() -> std::io::Result<()> {
    let root = fresh_temp_dir("mcp-control");
    let env = env_for(&root);
    let udid = "44444444-4444-4444-8444-444444444444";
    seed_device(&root, udid, "Shared");
    let rename = json!({"device": udid, "name": "Shared"});
    let mut codex = McpAgent::start("Codex", &env)?;
    let mut claude = McpAgent::start("Claude", &env)?;

    // Looking at simulators takes nothing from anybody.
    assert!(!codex.call("sim_devices", &json!({}))?.0);
    assert!(!claude.call("sim_rename", &rename)?.0);
    let (refused, text) = codex.call("sim_rename", &rename)?;
    assert!(refused && text.contains("Claude"), "{text}");
    let (refused, text) = codex.call("sim_erase", &json!({"target": "all"}))?;
    assert!(refused && text.contains("Claude"), "{text}");
    assert!(!codex.call("sim_devices", &json!({}))?.0);

    // An explicit transfer, and back by a release.
    let take = json!({"action": "take", "device": "Shared"});
    let (failed, text) = codex.call("sim_control", &take)?;
    assert!(!failed && text.contains("\"is_you\": true"), "{text}");
    assert!(claude.call("sim_rename", &rename)?.0);
    let release = json!({"action": "release", "device": udid});
    assert!(!codex.call("sim_control", &release)?.0);
    assert!(!claude.call("sim_rename", &rename)?.0);

    // An agent that ends, however it ends, leaves its simulators to the others.
    claude.server.kill()?;
    claude.server.wait()?;
    assert!(!codex.call("sim_rename", &rename)?.0);
    drop(codex.input);
    codex.server.wait()?;
    assert!(
        !root
            .join("state/control")
            .join(format!("{udid}.json"))
            .exists()
    );

    // A person is never refused.
    let mut codex = McpAgent::start("Codex", &env)?;
    assert!(!codex.call("sim_rename", &rename)?.0);
    let args = ["simctl", "rename", udid, "Mine"].map(str::to_owned);
    assert_eq!(run_cli(&args, &env).exit_code, 0);
    drop(codex.input);
    codex.server.wait()?;
    fs::remove_dir_all(&root)
}
