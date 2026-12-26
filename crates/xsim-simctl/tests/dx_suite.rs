//! Integration tests for Milestone 5 (`web_inspector`, `profile`, `net`, and `debugserver`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_simctl::command_table::{execute_typed_command, find_by_rpc, params_to_simctl_argv};
use xsim_simctl::execute::{SimctlContext, SimctlOutcome, execute_simctl};
use xsim_simctl::gdb_stub::{
    DebugArch, RspTargetState, accept_and_serve_rsp, decode_rsp_packet, encode_hex,
    encode_rsp_packet,
};
use xsim_simctl::net_mock::{NetMockRule, NetRuleAction, matches_url_glob, serve_one_mock_http};
use xsim_simctl::profiler::{
    generate_flamegraph_svg, parse_perf_data_header, parse_stacks_auto, summarize_stacks,
};
use xsim_simctl::session::read_proc_starttime;
use xsim_simctl::store::{
    DeviceSet, SessionRecord, StoredDevice, device_layout, load_session_record, save_device_set,
    save_session_record,
};
use xsim_simctl::web_inspector::{decode_wir_frame, encode_wir_frame, encode_wir_plist_rpc};
use xsim_simctl::{EXIT_INVALID_STATE, EXIT_OK, EXIT_USAGE, parse_simctl_args};

fn fresh_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/xdx-{label}-{}-{nanos}", std::process::id()));
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

fn make_ctx(root: &Path) -> SimctlContext {
    let paths = XsimPaths {
        apple_store: root.join("apple"),
        runtimes_dir: root.join("runtimes"),
        state_dir: root.join("state"),
    };
    assert!(fs::create_dir_all(&paths.apple_store).is_ok());
    assert!(fs::create_dir_all(&paths.runtimes_dir).is_ok());
    assert!(fs::create_dir_all(&paths.state_dir).is_ok());
    SimctlContext {
        paths,
        engine: ContainerEngine::Podman,
        env_vars: BTreeMap::new(),
        stdin_bytes: None,
    }
}

fn run_cmd(ctx: &SimctlContext, args: &[&str]) -> SimctlOutcome {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    match parse_simctl_args(&owned) {
        Ok(parsed) => execute_simctl(&parsed, ctx),
        Err(err) => SimctlOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: err.to_string(),
            raw_stdout: None,
        },
    }
}

fn seed_device(ctx: &SimctlContext, udid: &str) {
    let layout = device_layout(&ctx.paths, udid);
    assert!(fs::create_dir_all(&layout.session_dir).is_ok());
    assert!(fs::create_dir_all(&layout.data_dir).is_ok());
    assert!(
        save_device_set(
            &ctx.paths,
            &DeviceSet {
                devices: vec![StoredDevice {
                    udid: udid.to_owned(),
                    name: "DxPhone".to_owned(),
                    device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-16"
                        .to_owned(),
                    runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
                    created_at_epoch_s: 1,
                    last_booted_at: None,
                }],
                ..DeviceSet::default()
            }
        )
        .is_ok()
    );
}

fn spawn_mock_wir_server(sock_path: &Path) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(sock_path);
    assert!(listener.is_ok());
    thread::spawn(move || {
        let Ok(srv) = listener else { return };
        for _ in 0..3 {
            let Ok((mut stream, _)) = srv.accept() else {
                break;
            };
            let mut raw = vec![0_u8; 4096];
            let Ok(n) = stream.read(&mut raw) else { break };
            let Ok((payload, _)) = decode_wir_frame(raw.get(..n).unwrap_or(&[])) else {
                break;
            };
            let req: Value = serde_json::from_slice(payload).unwrap_or(Value::Null);
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            let res_val = match method {
                "Target.getTargets" => json!([{"target_id":"page-1","url":"https://x.local"}]),
                "Runtime.evaluate" => json!({"result":{"type":"number","value":42}}),
                _ => json!({"root":{"nodeName":"HTML"}}),
            };
            let resp_bytes = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":res_val}))
                .unwrap_or_default();
            if let Ok(frame) = encode_wir_frame(&resp_bytes) {
                drop(stream.write_all(&frame));
            }
        }
    })
}

fn assert_wir_plist_framing() {
    let plist_xml = encode_wir_plist_rpc(
        "_rpc_forwardGetListing:",
        &[("WIRApplicationIdentifierKey", "app")],
    );
    assert!(plist_xml.is_ok());
    let framed = plist_xml
        .as_deref()
        .map_or_else(|_| Err("err".to_owned()), encode_wir_frame);
    assert!(framed.is_ok());
    if let Ok(bytes) = framed {
        assert!(decode_wir_frame(&bytes).is_ok());
        assert!(decode_wir_frame(bytes.get(..2).unwrap_or(&[])).is_err());
    }
}

#[test]
fn web_inspector_wir_framing_and_loopback_rpc_roundtrip() {
    let root = fresh_temp_dir("wir");
    let ctx = make_ctx(&root);
    assert_wir_plist_framing();

    let sock_path = root.join("wir.sock");
    let srv_handle = spawn_mock_wir_server(&sock_path);
    let sock_str = sock_path.display().to_string();

    let targets = run_cmd(
        &ctx,
        &[
            "web_inspector",
            "SIM1",
            "targets",
            "--socket",
            &sock_str,
            "--json",
        ],
    );
    assert_eq!(targets.exit_code, EXIT_OK, "stderr: {}", targets.stderr);
    assert!(targets.stdout.contains("page-1"));

    let eval = run_cmd(
        &ctx,
        &[
            "web_inspector",
            "SIM1",
            "eval",
            "page-1",
            "21*2",
            "--socket",
            &sock_str,
            "--json",
        ],
    );
    assert_eq!(eval.exit_code, EXIT_OK);
    assert!(eval.stdout.contains("42"));

    let dom = run_cmd(
        &ctx,
        &[
            "web_inspector",
            "SIM1",
            "dom",
            "page-1",
            "--socket",
            &sock_str,
            "--json",
        ],
    );
    assert_eq!(dom.exit_code, EXIT_OK);
    assert!(dom.stdout.contains("HTML"));
    assert!(srv_handle.join().is_ok());

    let missing_sock = run_cmd(
        &ctx,
        &[
            "web_inspector",
            "SIM1",
            "targets",
            "--socket",
            &root.join("missing.sock").display().to_string(),
        ],
    );
    assert_eq!(missing_sock.exit_code, EXIT_INVALID_STATE);
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn cpu_profiler_parses_perf_data_folds_stacks_and_generates_svg_flamegraph() {
    let root = fresh_temp_dir("prof");
    let ctx = make_ctx(&root);

    let mut hdr = vec![0_u8; 104];
    hdr[..8].copy_from_slice(b"PERFILE2");
    hdr[8..16].copy_from_slice(&104_u64.to_le_bytes());
    hdr[40..48].copy_from_slice(&256_u64.to_le_bytes());
    hdr[48..56].copy_from_slice(&4096_u64.to_le_bytes());
    let perf_bin_path = root.join("sample.perf.data");
    assert!(fs::write(&perf_bin_path, &hdr).is_ok());
    assert_eq!(parse_perf_data_header(&hdr).map(|h| h.data_size), Ok(4096));
    assert!(parse_perf_data_header(b"BAD").is_err());

    let perf_script = concat!(
        "Runner 101 [000] 1.000: 1000 cycles:\n",
        "\t100050 _leafDraw+0x4 (/App)\n",
        "\t100010 [unknown] (/App)\n\n",
        "Runner 101 [000] 1.010: 1000 cycles:\n",
        "\t100050 _leafDraw+0x4 (/App)\n",
        "\t100010 [unknown] (/App)\n"
    );
    let sym_map = json!({"0x100010": "SwiftMainRunLoop"});
    let script_path = root.join("perf.script");
    let sym_path = root.join("syms.json");
    let svg_path = root.join("flame.svg");
    assert!(fs::write(&script_path, perf_script).is_ok());
    assert!(fs::write(&sym_path, sym_map.to_string()).is_ok());

    let svg_res = run_cmd(
        &ctx,
        &[
            "profile",
            "flamegraph",
            "-i",
            &script_path.display().to_string(),
            "-o",
            &svg_path.display().to_string(),
            "--symbols",
            &sym_path.display().to_string(),
            "--title",
            "iOS <CPU>",
            "--json",
        ],
    );
    assert_eq!(svg_res.exit_code, EXIT_OK, "stderr: {}", svg_res.stderr);
    let svg = fs::read_to_string(&svg_path).unwrap_or_default();
    assert!(svg.contains("<svg "));
    assert!(svg.contains("SwiftMainRunLoop"));
    assert!(svg.contains("iOS &lt;CPU&gt;"));

    let insp = run_cmd(
        &ctx,
        &[
            "profile",
            "inspect",
            &perf_bin_path.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(insp.exit_code, EXIT_OK);
    assert!(insp.stdout.contains("PERFILE2"));

    let empty_stacks = BTreeMap::new();
    assert!(generate_flamegraph_svg(&empty_stacks, "Empty").contains("empty profile"));
    assert_eq!(
        summarize_stacks(
            &parse_stacks_auto(perf_script, &BTreeMap::new()).unwrap_or_default(),
            3
        )
        .total_samples,
        2
    );
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn net_mock_rules_har_export_glob_and_loopback_http_faults() {
    let root = fresh_temp_dir("net");
    let ctx = make_ctx(&root);
    let udid = "DDDDDDDD-4444-4444-8444-444444444444";
    seed_device(&ctx, udid);

    assert!(matches_url_glob(
        "https://api.example.com/v?/users/*",
        "https://api.example.com/v1/users/42"
    ));
    assert!(!matches_url_glob(
        "https://api.example.com/v1/*",
        "https://other.example.com/v1/x"
    ));

    let add = run_cmd(
        &ctx,
        &[
            "net",
            "rule-add",
            udid,
            "--id",
            "r1",
            "--url",
            "*example.com/items*",
            "--method",
            "GET",
            "--action",
            "mock",
            "--status",
            "201",
            "--body",
            "{\"ok\":true}",
            "--json",
        ],
    );
    assert_eq!(add.exit_code, EXIT_OK, "stderr: {}", add.stderr);
    let add_fault = run_cmd(
        &ctx,
        &[
            "net",
            "rule-add",
            udid,
            "--id",
            "r2",
            "--url",
            "*drop.local/*",
            "--action",
            "drop",
            "--fault-rate",
            "100",
            "--json",
        ],
    );
    assert_eq!(add_fault.exit_code, EXIT_OK);

    let sim_mock = run_cmd(
        &ctx,
        &[
            "net",
            "simulate",
            udid,
            "--method",
            "GET",
            "--url",
            "https://api.example.com/items/1",
            "--json",
        ],
    );
    assert_eq!(sim_mock.exit_code, EXIT_OK);
    assert!(sim_mock.stdout.contains("201"));

    let sim_drop = run_cmd(
        &ctx,
        &[
            "net",
            "simulate",
            udid,
            "--method",
            "POST",
            "--url",
            "https://drop.local/ping",
            "--json",
        ],
    );
    assert_eq!(sim_drop.exit_code, EXIT_OK);
    assert!(sim_drop.stdout.contains("\"fault_triggered\": true"));

    let har_path = root.join("trace.har");
    let har_res = run_cmd(
        &ctx,
        &[
            "net",
            "export-har",
            udid,
            "-o",
            &har_path.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(har_res.exit_code, EXIT_OK);
    let har: Value = serde_json::from_str(&fs::read_to_string(&har_path).unwrap_or_default())
        .unwrap_or(Value::Null);
    assert_eq!(
        har.get("log")
            .and_then(|l| l.get("version"))
            .and_then(Value::as_str),
        Some("1.2")
    );
    assert_eq!(
        har.get("log")
            .and_then(|l| l.get("entries"))
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(2)
    );

    // Loopback HTTP server test hitting Mock 418 response.
    let listener = TcpListener::bind("127.0.0.1:0");
    assert!(listener.is_ok());
    if let Ok(srv) = listener {
        let addr = srv.local_addr();
        let rules = vec![NetMockRule {
            id: "teapot".to_owned(),
            url_pattern: "/brew*".to_owned(),
            method: Some("GET".to_owned()),
            action: NetRuleAction::Mock,
            status: 418,
            headers: BTreeMap::new(),
            body: Some("short-stout".to_owned()),
            delay_ms: 0,
            fault_rate_pct: 100,
        }];
        let h = thread::spawn(move || serve_one_mock_http(&srv, &rules, 0));
        if let Ok(a) = addr
            && let Ok(mut client) = TcpStream::connect(a)
        {
            drop(client.write_all(b"GET /brew/pot HTTP/1.1\r\nHost: localhost\r\n\r\n"));
            let mut resp = String::new();
            drop(client.read_to_string(&mut resp));
            assert!(resp.contains("418"));
            assert!(resp.contains("short-stout"));
        }
        assert!(h.join().is_ok());
    }

    assert_eq!(
        run_cmd(
            &ctx,
            &["net", "rule-add", udid, "--url", "*", "--fault-rate", "101"]
        )
        .exit_code,
        EXIT_USAGE
    );
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn gdb_stub_rsp_codec_breakpoints_memory_swift_libraries_and_tcp_session() {
    let mut target = RspTargetState::new(4242, DebugArch::Arm64);
    target.write_memory_slice(0x4000, &[0xde, 0xad, 0xbe, 0xef]);
    assert!(encode_rsp_packet("?").starts_with(b"$?"));
    assert!(decode_rsp_packet(b"$?#ff").is_err());

    let listener = TcpListener::bind("127.0.0.1:0");
    assert!(listener.is_ok());
    if let Ok(srv) = listener {
        let addr = srv.local_addr();
        let h = thread::spawn(move || accept_and_serve_rsp(&srv, &mut target, 8));
        if let Ok(a) = addr
            && let Ok(mut client) = TcpStream::connect(a)
        {
            for cmd in [
                "qSupported",
                "?",
                "qHostInfo",
                "m4000,4",
                "Z0,4000,4",
                "qXfer:libraries-svr4:read:0,fff",
                "g",
                "k",
            ] {
                drop(client.write_all(&encode_rsp_packet(cmd)));
            }
            let mut raw = Vec::new();
            drop(client.read_to_end(&mut raw));
            let text = String::from_utf8_lossy(&raw);
            assert!(text.contains("arch:arm64;ostype:iossimulator;"));
            assert!(text.contains("deadbeef"));
            assert!(text.contains("UIKit.framework"));
            assert!(text.contains(&encode_hex(&0x7ff7_bfe0_1000_u64.to_le_bytes())));
        }
        assert_eq!(h.join().ok().and_then(Result::ok), Some(8));
    }
    assert_lldb_config_when_booted();
}

fn assert_lldb_config_when_booted() {
    let root = fresh_temp_dir("dbg");
    let ctx = make_ctx(&root);
    let udid = "EEEEEEEE-5555-4555-8555-555555555555";
    seed_device(&ctx, udid);
    let sock_dir = root.join("sd");
    assert!(fs::create_dir_all(&sock_dir).is_ok());
    let l = UnixListener::bind(sock_dir.join("serve.sock"));
    assert!(l.is_ok());
    let _health = thread::spawn(move || {
        if let Ok(srv) = l
            && let Ok((mut s, _)) = srv.accept()
        {
            let mut b = [0_u8; 256];
            drop(s.read(&mut b));
            let body = r#"{"ok":true,"frames_received":0,"input_connected":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            drop(s.write_all(resp.as_bytes()));
        }
    });
    let pid = std::process::id();
    assert!(
        save_session_record(
            &ctx.paths,
            &SessionRecord {
                udid: udid.to_owned(),
                engine: "podman".to_owned(),
                container_name: "dbg".to_owned(),
                gpud_pid: None,
                serve_pid: Some(pid),
                serve_starttime: read_proc_starttime(pid),
                power_pid: None,
                container_pid: Some(pid),
                container_starttime: read_proc_starttime(pid),
                cgroup_freeze_path: None,
                standby: false,
                socket_dir: sock_dir,
                session_dir: device_layout(&ctx.paths, udid).session_dir,
            }
        )
        .is_ok()
    );
    let cfg = run_cmd(
        &ctx,
        &[
            "debugserver",
            "lldb-config",
            udid,
            "--port",
            "2158",
            "--arch",
            "arm64",
        ],
    );
    assert_eq!(cfg.exit_code, EXIT_OK, "stderr: {}", cfg.stderr);
    assert!(cfg.stdout.contains("platform select remote-ios"));
    assert!(cfg.stdout.contains("gdb-remote 127.0.0.1:2158"));
    assert!(fs::remove_dir_all(&root).is_ok());
}

#[test]
fn debugserver_target_selection_and_limits() {
    use xsim_simctl::SimctlCommand;
    use xsim_simctl::gdb_stub::{DebugServerAction, parse_debugserver};
    let parse = |words: &str| {
        parse_debugserver(
            &words
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    };
    for (args, limit) in [
        ("serve booted", 64),
        ("serve booted --pid 42", 0),
        ("serve booted --bundle-id app.test", 0),
        ("serve booted --max-packets 0", 0),
        ("serve booted --max-packets 3 --pid 42", 3),
    ] {
        assert!(
            matches!(parse(args), Ok(SimctlCommand::DebugServer{action:DebugServerAction::Serve{max_packets,..}}) if max_packets==limit)
        );
    }
    assert!(matches!(
        parse("probe booted --pid 42"),
        Ok(SimctlCommand::DebugServer {
            action: DebugServerAction::Probe { pid: Some(42), .. }
        })
    ));
    for args in [
        "probe booted --bundle-id",
        "serve booted --pid 0",
        "serve booted --pid 1 --bundle-id app.test",
        "probe booted --max-packets 1",
    ] {
        assert!(parse(args).is_err());
    }
}

#[test]
fn x86_register_schema_xml_threads_and_memory() {
    let mut target = RspTargetState::new(123, DebugArch::X86_64);
    assert!(
        target
            .handle_command("qHostInfo")
            .starts_with("triple:7838365f36342d6170706c652d696f73;")
    );
    assert!(
        target
            .handle_command("qRegisterInfo11")
            .contains("bitsize:32;offset:136;")
    );
    let xml = target.handle_command("qXfer:features:read:target.xml:0,fff");
    assert_eq!(xml.matches("<reg ").count(), 24);
    assert_eq!(
        target.handle_command("qXfer:features:read:target.xml:1,4"),
        "m?xml"
    );
    assert_eq!(
        target.handle_command("qXfer:libraries-svr4:read::0,1"),
        "m<"
    );
    assert_eq!(
        target.handle_command("P10=1234567812345678;thread:1;"),
        "OK"
    );
    assert_eq!(target.handle_command("p10"), "1234567812345678");
    let regs = target.handle_command("g");
    assert_eq!(regs.len(), 328);
    assert_eq!(target.handle_command(&format!("G{regs}")), "OK");
    for invalid in ["G00", "P11=dead", "Hgff", "M100,2:00", "p18"] {
        assert!(target.handle_command(invalid).starts_with('E'));
    }
    // LLDB asks for as much as we announce, and reads on when an answer is shorter.
    assert!(
        target
            .handle_command("qSupported")
            .starts_with("PacketSize=40000;")
    );
    target.write_memory_slice(0x10_0000, &vec![7; 0x4_0000]);
    let long = target.handle_command("m100000,3fff0");
    assert_eq!(long.len(), 0x3_fffe);
    assert_eq!(target.handle_command("vCont?"), "vCont;c;C;s;S");
    for command in ["vCont;s:1", "vCont;C1e:1;c", "vCont;S1e:1;c", "C1e", "S1e"] {
        assert!(target.handle_command(command).starts_with("T05"));
    }
    assert!(target.handle_command("vCont;Cxx:1").starts_with('E'));
    assert_eq!(target.handle_command("D"), "OK");
}

#[test]
fn unlimited_session_checksums_binary_escaping_and_detach() -> Result<(), Box<dyn std::error::Error>>
{
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let mut client = TcpStream::connect(listener.local_addr()?)?;
    let worker = thread::spawn(move || {
        let mut target = RspTargetState::new(42, DebugArch::X86_64);
        target.write_memory_slice(0x4000, b"#$}*\xff");
        accept_and_serve_rsp(&listener, &mut target, 0)
    });
    client.write_all(b"$?#ff")?;
    for cmd in ["QStartNoAckMode", "x4000,5", "D"] {
        client.write_all(&encode_rsp_packet(cmd))?;
    }
    let mut raw = Vec::new();
    client.read_to_end(&mut raw)?;
    assert!(raw.starts_with(b"-+$OK#9a$}\x03}\x04}]}\x0a\xff"));
    assert!(raw.ends_with(b"$OK#9a"));
    assert_eq!(worker.join().ok().and_then(Result::ok), Some(3));
    Ok(())
}

#[test]
fn process_info_uses_hex_cputype_and_dynamic_libraries_include_macho_metadata() {
    let mut target = RspTargetState::new(0x2a, DebugArch::X86_64);
    assert!(
        target
            .handle_command("qHostInfo")
            .contains("os_version:18.0.0;")
    );
    assert_eq!(
        target.handle_command("jGetLoadedDynamicLibrariesInfos:"),
        "OK"
    );
    let pinfo = target.handle_command("qProcessInfo");
    assert!(pinfo.contains("pid:2a;"));
    assert!(pinfo.contains("cputype:1000007;cpusubtype:3;"));
    assert!(!pinfo.contains("cputype:16777223"));

    target.images[0].uuid = Some("00112233-4455-6677-8899-AABBCCDDEEFF".to_owned());
    let all = target.handle_command("jGetLoadedDynamicLibrariesInfos:{\"fetch_all_solibs\":true}");
    let parsed: Value = serde_json::from_str(&all).unwrap();
    assert_eq!(parsed["images"][0]["load_address"], 0x1_8000_0000_u64);
    assert_eq!(
        parsed["images"][0]["uuid"],
        "00112233-4455-6677-8899-AABBCCDDEEFF"
    );
    // LLDB first asks for the addresses alone.
    let brief = target.handle_command(
        "jGetLoadedDynamicLibrariesInfos:{\"fetch_all_solibs\":true,\"report_load_commands\":false}",
    );
    let brief: Value = serde_json::from_str(&brief).unwrap();
    assert_eq!(
        brief["images"][0],
        serde_json::json!({"load_address": 0x1_8000_0000_u64})
    );
    let filtered =
        target.handle_command("jGetLoadedDynamicLibrariesInfos:{\"solib_addresses\":[1]}");
    let parsed_filtered: Value = serde_json::from_str(&filtered).unwrap();
    assert_eq!(parsed_filtered["images"].as_array().map(Vec::len), Some(0));
}

#[test]
fn rsp_tcp_unescapes_braces_and_allows_partial_memory_reads()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let mut client = TcpStream::connect(listener.local_addr()?)?;
    let worker = thread::spawn(move || {
        let mut target = RspTargetState::new(42, DebugArch::X86_64);
        target.write_memory_slice(0x5000, &[0xcf, 0xfa, 0xed, 0xfe]);
        accept_and_serve_rsp(&listener, &mut target, 0)
    });
    for cmd in [
        "QStartNoAckMode",
        "x5000,100",
        "jGetLoadedDynamicLibrariesInfos:{\"solib_addresses\":[1]}]",
        "D",
    ] {
        client.write_all(&encode_rsp_packet(cmd))?;
    }
    let mut raw = Vec::new();
    client.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    assert!(raw.windows(4).any(|w| w == [0xcf, 0xfa, 0xed, 0xfe]));
    assert!(text.contains(r#"{"images":[]}"#));
    assert_eq!(worker.join().ok().and_then(Result::ok), Some(4));
    Ok(())
}

fn net_session(root: &Path, udid: &str) -> Result<SimctlContext, String> {
    let ctx = make_ctx(root);
    seed_device(&ctx, udid);
    let pid = std::process::id();
    save_session_record(
        &ctx.paths,
        &SessionRecord {
            udid: udid.to_owned(),
            engine: "podman".into(),
            container_name: "net".into(),
            gpud_pid: None,
            serve_pid: Some(pid),
            serve_starttime: read_proc_starttime(pid),
            power_pid: None,
            container_pid: Some(pid),
            container_starttime: read_proc_starttime(pid),
            cgroup_freeze_path: None,
            standby: false,
            socket_dir: root.join("sock"),
            session_dir: device_layout(&ctx.paths, udid).session_dir,
        },
    )?;
    Ok(ctx)
}

#[test]
fn concurrent_session_saves_publish_complete_records_and_clean_failed_renames() {
    let root = fresh_temp_dir("session-save");
    let ctx = net_session(&root, "D").unwrap();
    let record = load_session_record(&ctx.paths, "D").unwrap().unwrap();
    let start = Barrier::new(8);
    thread::scope(|scope| {
        for i in 0..8 {
            let mut next = record.clone();
            next.container_name = format!("session-{i}");
            let paths = &ctx.paths;
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for _ in 0..8 {
                    save_session_record(paths, &next).unwrap();
                    let current = load_session_record(paths, "D").unwrap().unwrap();
                    assert!(current.container_name.starts_with("session-"));
                }
            });
        }
    });
    let layout = device_layout(&ctx.paths, "D");
    fs::remove_file(&layout.session_json).unwrap();
    fs::create_dir(&layout.session_json).unwrap();
    assert!(save_session_record(&ctx.paths, &record).is_err());
    assert!(layout.session_json.is_dir());
    assert!(fs::read_dir(&layout.device_dir).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".session.json.tmp.")
    }));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn concurrent_net_add_and_clear_preserve_independent_edits() {
    let root = fresh_temp_dir("net-race");
    let ctx = make_ctx(&root);
    seed_device(&ctx, "D");
    let add = |id: &str| run_cmd(&ctx, &["net", "rule-add", "D", "--url", "*", "--id", id]);
    let clear = |id: &str| run_cmd(&ctx, &["net", "rule-clear", "D", "--id", id]);
    let start = Barrier::new(8);
    for i in 0..8 {
        assert_eq!(add(&format!("old-{i}")).exit_code, EXIT_OK);
    }
    thread::scope(|scope| {
        for i in 0..8 {
            let start = &start;
            scope.spawn(move || {
                start.wait();
                assert_eq!(add(&format!("new-{i}")).exit_code, EXIT_OK);
                assert_eq!(clear(&format!("old-{i}")).exit_code, EXIT_OK);
            });
        }
    });
    let dir = device_layout(&ctx.paths, "D").device_dir.join("net");
    let path = dir.join("xsim-net-rules.json");
    let bytes = fs::read(&path).unwrap();
    let set: xsim_simctl::net_mock::NetRuleSet = serde_json::from_slice(&bytes).unwrap();
    let mut ids: Vec<_> = set.rules.into_iter().map(|r| r.id).collect();
    ids.sort();
    assert_eq!(ids, (0..8).map(|i| format!("new-{i}")).collect::<Vec<_>>());

    let lock = path.with_extension("lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert_eq!(add("blocked").exit_code, 1);
    assert_eq!(clear("new-0").exit_code, 1);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    fs::remove_dir(lock).unwrap();
    fs::write(&path, "{").unwrap();
    assert_eq!(add("bad").exit_code, 1);
    assert_eq!(clear("bad").exit_code, 1);
    assert_eq!(fs::read_to_string(path).unwrap(), "{");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn har_export_replaces_file_and_leaves_no_temp_on_failure() {
    let root = fresh_temp_dir("har-publish");
    let ctx = make_ctx(&root);
    seed_device(&ctx, "D");
    let out = root.join("trace.har");
    let old = root.join("previous");
    fs::write(&out, "original").unwrap();
    fs::hard_link(&out, &old).unwrap();
    let export = || {
        run_cmd(
            &ctx,
            &["net", "export-har", "D", "-o", out.to_str().unwrap()],
        )
    };
    assert_eq!(export().exit_code, EXIT_OK);
    assert_eq!(fs::read_to_string(old).unwrap(), "original");
    let har: Value = serde_json::from_slice(&fs::read(&out).unwrap()).unwrap();
    assert_eq!(har["log"]["entries"], json!([]));
    fs::remove_file(&out).unwrap();
    fs::create_dir(&out).unwrap();
    let failed = export();
    assert_eq!(failed.exit_code, 1);
    assert_eq!(failed.stdout, "");
    assert!(failed.stderr.contains("trace.har"));
    assert!(fs::read_dir(&root).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")
    }));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn typed_command_maps_cli_parse_failures_to_invalid_params() {
    let root = fresh_temp_dir("rpc-parse");
    let ctx = make_ctx(&root);
    let spec = find_by_rpc("sim.net").unwrap();
    let params = json!({"action": "rule-list"});
    let (argv, _) = params_to_simctl_argv(spec, &params).unwrap();
    let parse_error = parse_simctl_args(&argv).unwrap_err();
    let err = execute_typed_command(&ctx, spec, &params).unwrap_err();
    assert_eq!(err.code, -32602);
    assert_eq!(err.exit_code, EXIT_USAGE);
    assert_eq!(err.message, parse_error.to_string());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn audit_json_reports_findings_even_on_nonzero_exit() {
    let root = fresh_temp_dir("audit-json");
    let ctx = make_ctx(&root);
    let tree = root.join("tree.json");
    fs::write(
        &tree,
        r#"[{"role":"XCUIElementTypeButton","label":"","width":4,"height":4}]"#,
    )
    .unwrap();
    let audit = || {
        run_cmd(
            &ctx,
            &[
                "a11y",
                "audit",
                "D",
                "--tree",
                tree.to_str().unwrap(),
                "--json",
            ],
        )
    };
    let result = audit();
    assert_eq!(result.exit_code, 1, "{}", result.stderr);
    let report: Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(report["passed"], false);
    assert_eq!(result.stderr, "");
    fs::write(&tree, "{").unwrap();
    let invalid = audit();
    assert_eq!(invalid.exit_code, 1);
    assert_eq!(invalid.stdout, "");
    assert_ne!(invalid.stderr, "");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn net_capture_controls_keep_session_flag_in_sync_without_server() {
    let root = fresh_temp_dir("controls");
    let id = "EEEEEEEE-4444-4444-8444-444444444444";
    let ctx = net_session(&root, id).unwrap();
    let flag = root.join("sock/net-active");
    let net_dir = device_layout(&ctx.paths, id).device_dir.join("net");
    let marker = net_dir.join("xsim-net-capture-enabled");
    let capture = |arg| run_cmd(&ctx, &["net", "capture", id, arg, "--json"]);
    let add = run_cmd(
        &ctx,
        &[
            "net", "rule-add", id, "--action", "offline", "--url", "*", "--id", "offline",
        ],
    );
    assert_eq!(add.exit_code, EXIT_OK, "{}", add.stderr);
    assert!(flag.exists());
    let sim = run_cmd(
        &ctx,
        &[
            "net",
            "simulate",
            id,
            "--url",
            "https://example.invalid",
            "--json",
        ],
    );
    let decision: Value = serde_json::from_str(&sim.stdout).unwrap();
    assert_eq!(decision["fault_triggered"], true);
    assert_eq!(decision["status"], 0);
    assert_eq!(capture("--start").exit_code, EXIT_OK);
    assert!(marker.exists());
    assert_eq!(capture("--stop").exit_code, EXIT_OK);
    assert!(!marker.exists());
    assert!(flag.exists());
    assert_eq!(capture("--start").exit_code, EXIT_OK);
    assert_eq!(run_cmd(&ctx, &["net", "rule-clear", id]).exit_code, EXIT_OK);
    assert!(flag.exists());
    assert_eq!(capture("--clear").stdout.trim(), "[]");
    assert!(!net_dir.join("xsim-net-capture.jsonl").exists());
    assert!(flag.exists());
    assert_eq!(capture("--stop").exit_code, EXIT_OK);
    assert!(!flag.exists());
    assert_eq!(
        run_cmd(&ctx, &["net", "capture", id, "--start", "--stop"]).exit_code,
        EXIT_USAGE
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn net_repeated_headers_and_live_sync() {
    use std::io::{BufRead as _, BufReader};
    let root = fresh_temp_dir("sync");
    let id = "FFFFFFFF-4444-4444-8444-444444444444";
    let ctx = net_session(&root, id).unwrap();
    fs::create_dir(root.join("sock")).unwrap();
    let sock = UnixListener::bind(root.join("sock/serve.sock")).unwrap();
    let server = thread::spawn(move || {
        for path in ["GET /health", "POST /net/sync"] {
            let (mut stream, _) = sock.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with(path));
            while line != "\r\n" {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            }
            if path.starts_with("POST") {
                let mut body = [0; 2];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
            }
            let body = r#"{"ok":true,"frames_received":1,"input_connected":true}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let add = run_cmd(
        &ctx,
        &[
            "net",
            "rule-add",
            id,
            "--url",
            "*",
            "--header",
            "X-Test: a:b",
            "--header",
            "Content-Type:application/json",
            "--json",
        ],
    );
    assert_eq!(add.exit_code, EXIT_OK, "{}", add.stderr);
    server.join().unwrap();
    let rules: Value = serde_json::from_str(&add.stdout).unwrap();
    assert_eq!(
        rules["rules"][0]["headers"],
        json!({"X-Test":"a:b","Content-Type":"application/json"})
    );
    assert!(root.join("sock/net-active").exists());
    for bad in ["missing", ":empty", "bad name:x", "X-Test:a\r\nExtra:bad"] {
        assert_eq!(
            run_cmd(
                &ctx,
                &["net", "rule-add", id, "--url", "*", "--header", bad]
            )
            .exit_code,
            EXIT_USAGE
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn net_har_formats_utc_milliseconds_across_leap_days() {
    use xsim_simctl::net_mock::{NetCaptureEntry, build_har_json};
    for (timestamp_ms, expected) in [
        (0, "1970-01-01T00:00:00.000Z"),
        (951_827_696_789, "2000-02-29T12:34:56.789Z"),
        (4_107_542_400_001, "2100-03-01T00:00:00.001Z"),
    ] {
        let har = build_har_json(&[NetCaptureEntry {
            timestamp_ms,
            method: "GET".into(),
            url: "https://test.invalid".into(),
            status: 200,
            latency_ms: 1,
            req_bytes: 0,
            resp_bytes: 4,
            matched_rule_id: None,
            fault: None,
        }]);
        let entry = &har["log"]["entries"][0];
        assert_eq!(entry["startedDateTime"], expected);
        assert_eq!(entry["response"]["content"]["size"], 4);
        assert_eq!(entry["timings"]["wait"], 1);
    }
}
