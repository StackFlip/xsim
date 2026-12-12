// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]

#[path = "../src/net_proxy.rs"]
mod net_proxy;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::thread;

use net_proxy::NetProxyHub;
use serde_json::{Value, json};

struct Fixture(NetProxyHub);

impl Fixture {
    fn new(label: &str) -> std::io::Result<Self> {
        let root = PathBuf::from(format!("/tmp/xsim-net-{}-{label}", std::process::id()));
        fs::create_dir(&root)?;
        fs::create_dir_all(root.join("Library/Preferences"))?;
        Ok(Self(NetProxyHub::new(
            root.clone(),
            root.join("run/net-active"),
        )))
    }

    fn rules(&self, rules: &Value) -> std::io::Result<()> {
        let set = json!({"schema":"xsim.net.rules.v1","rules":rules});
        fs::write(
            self.0
                .data_dir
                .join("Library/Preferences/xsim-net-rules.json"),
            set.to_string(),
        )
    }

    fn capture(&self) -> PathBuf {
        self.0
            .data_dir
            .join("Library/Preferences/xsim-net-capture-enabled")
    }

    fn evaluate(&self, method: &str, url: &str, seq: u64) -> Result<Value, String> {
        let request = json!({"method":method,"url":url,"req_bytes":0,"seq":seq});
        self.0.evaluate_json(request.to_string().as_bytes())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0.data_dir));
    }
}

#[test]
fn flag_tracks_union_of_rules_and_capture() {
    let f = Fixture::new("flag").unwrap();
    assert!(!f.0.sync_active_flag().unwrap());
    assert_eq!(
        f.evaluate("GET", "https://test.invalid", 0).unwrap()["action"],
        "pass"
    );
    f.rules(&json!([{"id":"all","url_pattern":"*","action":"offline"}]))
        .unwrap();
    assert!(f.0.sync_active_flag().unwrap());
    assert_eq!(
        fs::metadata(&f.0.active_flag).unwrap().permissions().mode() & 0o777,
        0o644
    );
    fs::write(f.capture(), []).unwrap();
    f.rules(&json!([])).unwrap();
    assert!(f.0.sync_active_flag().unwrap());
    fs::remove_file(f.capture()).unwrap();
    assert!(!f.0.sync_active_flag().unwrap());
    assert!(!f.0.active_flag.exists());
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
        assert!(f.0.evaluate_json(raw.as_bytes()).is_err());
    }
    for rule in [
        json!({"action":"unknown"}),
        json!({"id":"bad","action":"reset","url_pattern":"*","fault_rate_pct":101}),
    ] {
        f.rules(&json!([rule])).unwrap();
        assert!(f.0.sync_active_flag().is_err());
        assert!(
            f.0.evaluate_json(br#"{"method":"GET","url":"http://x"}"#)
                .is_err()
        );
    }
    let mut entry = json!({"method":"GET","url":"http://x","status":700,"req_bytes":0,"resp_bytes":0,"latency_ms":10});
    assert!(f.0.record_json(entry.to_string().as_bytes()).is_err());
    entry["status"] = json!(200);
    entry["fault"] = json!("reset");
    assert!(f.0.record_json(entry.to_string().as_bytes()).is_err());
    assert!(f.0.record_json(b"{}").is_err());
}

#[test]
fn concurrent_completions_are_individual_json_lines() {
    let f = Fixture::new("record").unwrap();
    let entry = json!({"method":"GET","url":"https://test.invalid","status":0,"latency_ms":52,
        "req_bytes":12,"resp_bytes":0,"matched_rule_id":"sample","fault":"reset","timestamp_ms":123});
    let raw = entry.to_string();
    let ledger = f.0.data_dir.join("Library/Caches/xsim-net-capture.jsonl");
    assert_eq!(f.0.record_json(raw.as_bytes()).unwrap()["recorded"], false);
    assert!(!ledger.exists());
    fs::write(f.capture(), []).unwrap();
    thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| assert_eq!(f.0.record_json(raw.as_bytes()).unwrap()["recorded"], true));
        }
    });
    let lines = fs::read_to_string(ledger).unwrap();
    assert_eq!(lines.lines().count(), 16);
    assert!(lines.ends_with('\n'));
    for line in lines.lines() {
        assert_eq!(serde_json::from_str::<Value>(line).unwrap(), entry);
    }
}
