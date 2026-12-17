// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use xsim_serve::auth::ServeOptions;
use xsim_serve::config::{AudioBackendKind, LogVerbosity, ServeConfig, SimctlControlConfig};
use xsim_serve::net_proxy::NetProxyHub;
use xsim_serve::server::ServeHandle;

struct Fixture {
    root: PathBuf,
    hub: NetProxyHub,
}

impl Fixture {
    fn new(label: &str) -> std::io::Result<Self> {
        let root = PathBuf::from(format!("/tmp/xsim-net-{}-{label}", std::process::id()));
        fs::create_dir(&root)?;
        fs::create_dir_all(root.join("net"))?;
        let hub = NetProxyHub::new(root.join("net"), root.join("run/net-active"));
        Ok(Self { root, hub })
    }

    fn rules(&self, rules: &Value) -> std::io::Result<()> {
        let set = json!({"schema":"xsim.net.rules.v1","rules":rules});
        fs::write(
            self.hub.net_dir.join("xsim-net-rules.json"),
            set.to_string(),
        )
    }

    fn capture(&self) -> PathBuf {
        self.hub.net_dir.join("xsim-net-capture-enabled")
    }

    fn evaluate(&self, method: &str, url: &str, seq: u64) -> Result<Value, String> {
        let request = json!({"method":method,"url":url,"req_bytes":0,"seq":seq});
        self.hub.evaluate_json(request.to_string().as_bytes())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.root));
    }
}

#[test]
fn flag_tracks_union_of_rules_and_capture() {
    let f = Fixture::new("flag").unwrap();
    assert!(!f.hub.sync_active_flag().unwrap());
    assert_eq!(
        f.evaluate("GET", "https://test.invalid", 0).unwrap()["action"],
        "pass"
    );
    f.rules(&json!([{"id":"all","url_pattern":"*","action":"offline"}]))
        .unwrap();
    assert!(f.hub.sync_active_flag().unwrap());
    assert_eq!(
        fs::metadata(&f.hub.active_flag)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    fs::write(f.capture(), []).unwrap();
    f.rules(&json!([])).unwrap();
    assert!(f.hub.sync_active_flag().unwrap());
    fs::remove_file(f.capture()).unwrap();
    assert!(!f.hub.sync_active_flag().unwrap());
    assert!(!f.hub.active_flag.exists());
}

#[test]
fn first_matching_rule_supplies_response_and_delay() {
    let f = Fixture::new("match").unwrap();
    f.rules(&json!([
        {"id":"create","method":"POST","url_pattern":"https://*/v?/items/*","action":"mock",
         "status":201,"headers":{"X-Trace":"a:b"},"body":"ok","delay_ms":51},
        {"id":"slow","url_pattern":"*items*","action":"delay","delay_ms":44},
        {"id":"other","url_pattern":"*","action":"pass"}
    ]))
    .unwrap();
    let url = "https://test.invalid/v1/items/*abc";
    let d = f.evaluate("post", url, 0).unwrap();
    assert_eq!(
        d,
        json!({"matched_rule_id":"create","action":"mock","status":201,"headers":{"X-Trace":"a:b"},
        "body":"ok","delay_ms":51,"fault_triggered":false})
    );
    assert_eq!(f.evaluate("GET", url, 0).unwrap()["delay_ms"], 44);
    assert_eq!(
        f.evaluate("POST", "https://test.invalid/v11/items/2", 0)
            .unwrap()["action"],
        "delay"
    );
    assert_eq!(
        f.evaluate("GET", "http://test.invalid/", 0).unwrap()["matched_rule_id"],
        "other"
    );
}

#[test]
fn deterministic_fault_boundaries_and_sequence() {
    let f = Fixture::new("fault").unwrap();
    let url = "https://api.invalid";
    for action in ["drop", "offline", "reset"] {
        for pct in [0, 45, 100] {
            f.rules(&json!([{"id":"f","url_pattern":"*","action":action,"fault_rate_pct":pct}]))
                .unwrap();
            let mut hits = 0;
            for seq in 0..32 {
                let d = f.evaluate("GET", url, seq).unwrap();
                assert_eq!(d, f.evaluate("GET", url, seq).unwrap());
                let hit = d["fault_triggered"].as_bool().unwrap();
                assert_eq!(d["status"], if hit { 0 } else { 200 });
                hits += i32::from(hit);
            }
            match pct {
                0 => assert_eq!(hits, 0),
                100 => assert_eq!(hits, 32),
                _ => assert!((1..32).contains(&hits)),
            }
        }
    }
}

#[test]
fn invalid_requests_rules_and_records_are_rejected() {
    let f = Fixture::new("invalid").unwrap();
    for raw in [
        "{",
        r#"{"method":"","url":"http://x"}"#,
        r#"{"method":"GET","url":"file:///x"}"#,
        r#"{"method":"GET","url":"https://"}"#,
        r#"{"method":"G E","url":"https://x"}"#,
    ] {
        assert!(f.hub.evaluate_json(raw.as_bytes()).is_err());
    }
    for rule in [
        json!({"action":"unknown"}),
        json!({"id":"bad","action":"reset","url_pattern":"*","fault_rate_pct":101}),
    ] {
        f.rules(&json!([rule])).unwrap();
        assert!(f.hub.sync_active_flag().is_err());
        assert!(
            f.hub
                .evaluate_json(br#"{"method":"GET","url":"http://x"}"#)
                .is_err()
        );
    }
    let mut entry = json!({"method":"GET","url":"http://x","status":700,"req_bytes":0,"resp_bytes":0,"latency_ms":10});
    assert!(f.hub.record_json(entry.to_string().as_bytes()).is_err());
    entry["status"] = json!(200);
    entry["fault"] = json!("reset");
    assert!(f.hub.record_json(entry.to_string().as_bytes()).is_err());
    assert!(f.hub.record_json(b"{}").is_err());
}

#[test]
fn concurrent_completions_are_individual_json_lines() {
    let f = Fixture::new("record").unwrap();
    let entry = json!({"method":"GET","url":"https://test.invalid","status":0,"latency_ms":52,
        "req_bytes":12,"resp_bytes":0,"matched_rule_id":"sample","fault":"reset","timestamp_ms":123});
    let raw = entry.to_string();
    let ledger = f.hub.net_dir.join("xsim-net-capture.jsonl");
    assert_eq!(
        f.hub.record_json(raw.as_bytes()).unwrap()["recorded"],
        false
    );
    assert!(!ledger.exists());
    fs::write(f.capture(), []).unwrap();
    thread::scope(|scope| {
        for _ in 0..16 {
            scope
                .spawn(|| assert_eq!(f.hub.record_json(raw.as_bytes()).unwrap()["recorded"], true));
        }
    });
    let lines = fs::read_to_string(ledger).unwrap();
    assert_eq!(lines.lines().count(), 16);
    assert!(lines.ends_with('\n'));
    for line in lines.lines() {
        assert_eq!(serde_json::from_str::<Value>(line).unwrap(), entry);
    }
}

fn post_json(
    addr: SocketAddr,
    target: &str,
    body: &Value,
) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    let payload = body.to_string();
    let mut tcp = TcpStream::connect(addr)?;
    tcp.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        tcp,
        "POST {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    )?;
    tcp.flush()?;
    let mut raw = Vec::new();
    tcp.read_to_end(&mut raw)?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing HTTP header separator")?;
    let head = String::from_utf8_lossy(raw.get(..split).ok_or("header slice bounds")?);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .ok_or("missing HTTP status line")?
        .parse::<u16>()?;
    let json = serde_json::from_slice(raw.get(split + 4..).ok_or("body slice bounds")?)?;
    Ok((status, json))
}

#[test]
fn http_routes_evaluate_record_and_sync_flag() {
    let f = Fixture::new("http").unwrap();
    let sock_dir = f.root.join("run");
    let net_dir = f.root.join("devices/dev-1/net");
    fs::create_dir_all(&sock_dir).unwrap();
    fs::create_dir_all(&net_dir).unwrap();
    let cfg = ServeConfig {
        display_socket: sock_dir.join("display.sock"),
        input_socket: sock_dir.join("input.sock"),
        shm_path: None,
        serve_socket: Some(sock_dir.join("serve.sock")),
        prefetch_dyld_dir: None,
        http_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        ffmpeg_bin: PathBuf::from("/nonexistent-ffmpeg"),
        verbosity: LogVerbosity::Quiet,
        a11y_socket: None,
        audio_socket: None,
        webinspector_socket: None,
        mdns_socket: None,
        audio_backend: AudioBackendKind::Null,
        control: Some(SimctlControlConfig {
            simctl_bin: PathBuf::from("/bin/true"),
            udid: "dev-1".to_owned(),
            state_dir: f.root.clone(),
            runtimes_dir: f.root.clone(),
            engine: "podman".to_owned(),
        }),
    };
    let handle = ServeHandle::start_with_options(&cfg, ServeOptions::default()).unwrap();
    let addr = handle.bound_http_addr().unwrap();
    let flag = sock_dir.join("net-active");
    assert!(!flag.exists());

    fs::write(
        net_dir.join("xsim-net-rules.json"),
        json!({
            "schema": "xsim.net.rules.v1",
            "rules": [{"id":"teapot","url_pattern":"https://api.test/*","action":"mock","status":418,"body":"brew"}]
        })
        .to_string(),
    )
    .unwrap();
    let (s, sync_resp) = post_json(addr, "/net/sync", &json!({})).unwrap();
    assert_eq!(s, 200);
    assert_eq!(sync_resp["active"], true);
    assert!(flag.exists());

    let (s, eval_resp) = post_json(
        addr,
        "/net/evaluate",
        &json!({"method":"GET","url":"https://api.test/v1/ping","req_bytes":0,"seq":1}),
    )
    .unwrap();
    assert_eq!(s, 200);
    assert_eq!(eval_resp["action"], "mock");
    assert_eq!(eval_resp["status"], 418);

    fs::write(net_dir.join("xsim-net-capture-enabled"), []).unwrap();
    let (s, rec_resp) = post_json(
        addr,
        "/net/record",
        &json!({"method":"GET","url":"https://api.test/v1/ping","status":418,"req_bytes":0,"resp_bytes":4,"latency_ms":5,"matched_rule_id":"teapot","timestamp_ms":99}),
    )
    .unwrap();
    assert_eq!(s, 200);
    assert_eq!(rec_resp["recorded"], true);
    let ledger = fs::read_to_string(net_dir.join("xsim-net-capture.jsonl")).unwrap();
    assert_eq!(ledger.lines().count(), 1);
    handle.shutdown();
}
