// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]
//! Per-device network decisions and capture for the simulator URL protocol.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Paths supplied by the device session, never by a guest request.
#[derive(Clone, Debug)]
pub struct NetProxyHub {
    pub data_dir: PathBuf,
    pub active_flag: PathBuf,
}

#[derive(Deserialize)]
struct RuleSet {
    schema: String,
    rules: Vec<Rule>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Mock,
    Delay,
    Drop,
    Offline,
    Reset,
    Pass,
}

#[derive(Deserialize)]
struct Rule {
    id: String,
    url_pattern: String,
    method: Option<String>,
    action: Action,
    status: Option<u16>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    body: Option<String>,
    #[serde(default)]
    delay_ms: u64,
    fault_rate_pct: Option<u8>,
}

#[derive(Deserialize)]
struct Evaluation {
    method: String,
    url: String,
    #[serde(default)]
    seq: u64,
    #[serde(default, rename = "req_bytes")]
    _req_bytes: usize,
}

#[derive(Deserialize, Serialize)]
struct NetCaptureEntry {
    #[serde(default = "now_ms")]
    timestamp_ms: u64,
    method: String,
    url: String,
    status: u16,
    latency_ms: u64,
    req_bytes: usize,
    resp_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_rule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fault: Option<String>,
}

fn now_ms() -> u64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn validate_request(method: &str, url: &str) -> Result<(), String> {
    if method.is_empty()
        || !method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        return Err("invalid HTTP method".into());
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err("missing URL scheme".into());
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || rest.is_empty()
        || rest.starts_with(['/', '?', '#'])
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid HTTP URL".into());
    }
    Ok(())
}

// Same byte glob and sequence hash as simctl net simulate. A star can consume
// a literal '*' in the request, so handle it before testing byte equality.
fn matches_glob(pattern: &str, url: &str) -> bool {
    let (pattern, url) = (pattern.as_bytes(), url.as_bytes());
    let (mut p, mut u, mut retry) = (0, 0, None);
    while let Some(&byte) = url.get(u) {
        match pattern.get(p) {
            Some(b'*') => {
                p += 1;
                retry = Some((p, u));
            }
            Some(&token) if token == b'?' || token == byte => {
                p += 1;
                u += 1;
            }
            _ => {
                let Some((after_star, consumed)) = retry else {
                    return false;
                };
                p = after_star;
                u = consumed + 1;
                retry = Some((p, u));
            }
        }
    }
    pattern
        .get(p..)
        .is_some_and(|tail| tail.iter().all(|&b| b == b'*'))
}

impl Rule {
    fn matches(&self, request: &Evaluation) -> bool {
        self.method
            .as_ref()
            .is_none_or(|m| m.eq_ignore_ascii_case(&request.method))
            && matches_glob(&self.url_pattern, &request.url)
    }

    fn decision(&self, request: &Evaluation) -> Value {
        let hash = request
            .url
            .bytes()
            .fold(request.seq.wrapping_mul(37), |h, b| {
                h.wrapping_mul(131).wrapping_add(u64::from(b))
            });
        let triggered = matches!(self.action, Action::Drop | Action::Offline | Action::Reset)
            && hash % 100 < u64::from(self.fault_rate_pct.unwrap_or(100));
        json!({
            "matched_rule_id": self.id,
            "action": self.action,
            "status": if triggered { 0 } else { self.status.unwrap_or(200) },
            "headers": self.headers,
            "body": self.body,
            "delay_ms": self.delay_ms,
            "fault_triggered": triggered,
        })
    }
}

impl NetProxyHub {
    #[must_use]
    pub const fn new(data_dir: PathBuf, active_flag: PathBuf) -> Self {
        Self {
            data_dir,
            active_flag,
        }
    }

    fn capture_enabled(&self) -> Result<bool, String> {
        self.data_dir
            .join("Library/Preferences/xsim-net-capture-enabled")
            .try_exists()
            .map_err(|e| format!("check capture state: {e}"))
    }

    fn rules(&self) -> Result<Vec<Rule>, String> {
        let path = self
            .data_dir
            .join("Library/Preferences/xsim-net-rules.json");
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        let set: RuleSet = serde_json::from_slice(&raw).map_err(|e| format!("parse rules: {e}"))?;
        if set.schema != "xsim.net.rules.v1"
            || set.rules.iter().any(|r| {
                r.id.is_empty()
                    || r.fault_rate_pct.is_some_and(|pct| pct > 100)
                    || r.status.is_some_and(|s| !(100..=599).contains(&s))
                    || r.headers.iter().any(|(key, value)| {
                        key.is_empty()
                            || key.contains(['\r', '\n', ':'])
                            || value.contains(['\r', '\n'])
                    })
            })
        {
            return Err("invalid network rule set".into());
        }
        Ok(set.rules)
    }

    /// Evaluate a guest request against the first matching persisted rule.
    ///
    /// # Errors
    /// Rejects malformed requests and unreadable or invalid rule sets.
    pub fn evaluate_json(&self, body: &[u8]) -> Result<Value, String> {
        let request: Evaluation = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        validate_request(&request.method, &request.url)?;
        for rule in self.rules()? {
            if rule.matches(&request) {
                return Ok(rule.decision(&request));
            }
        }
        Ok(json!({
            "matched_rule_id": null, "action": "pass", "status": 200, "headers": {},
            "body": null, "delay_ms": 0, "fault_triggered": false,
        }))
    }

    /// Serialize a completed request as one JSONL append. Recheck capture at
    /// completion so a delayed request cannot restart a stopped capture.
    ///
    /// # Errors
    /// Rejects invalid transactions and reports storage errors.
    pub fn record_json(&self, body: &[u8]) -> Result<Value, String> {
        let entry: NetCaptureEntry = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        validate_request(&entry.method, &entry.url)?;
        if (entry.status != 0 && !(100..=599).contains(&entry.status))
            || !matches!(
                entry.fault.as_deref(),
                None | Some("offline" | "drop" | "reset")
            )
            || (entry.fault.is_some() && entry.status != 0)
        {
            return Err("invalid transaction status or fault".into());
        }
        if !self.capture_enabled()? {
            return Ok(json!({"recorded": false}));
        }
        let mut line = serde_json::to_vec(&entry).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let dir = self.data_dir.join("Library/Caches");
        fs::create_dir_all(&dir).map_err(|e| format!("create capture directory: {e}"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("xsim-net-capture.jsonl"))
            .map_err(|e| format!("open capture: {e}"))?;
        file.lock()
            .and_then(|()| file.write_all(&line))
            .map_err(|e| format!("append capture: {e}"))?;
        Ok(json!({"recorded": true}))
    }

    fn publish_flag(&self) -> Result<(), String> {
        // Prepare permissions before rename, including under a restrictive umask.
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let parent = self
            .active_flag
            .parent()
            .ok_or("missing socket directory")?;
        fs::create_dir_all(parent).map_err(|e| format!("create socket directory: {e}"))?;
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(
            ".net-active-{}-{}-{serial}",
            std::process::id(),
            now_ms()
        ));
        let file = File::create_new(&temp).map_err(|e| format!("create active flag: {e}"))?;
        if let Err(e) = file
            .set_permissions(fs::Permissions::from_mode(0o644))
            .and_then(|()| fs::rename(&temp, &self.active_flag))
        {
            drop(fs::remove_file(temp));
            return Err(format!("publish active flag: {e}"));
        }
        Ok(())
    }

    /// Publish the presence-only flag with atomic rename or unlink.
    ///
    /// # Errors
    /// Returns an error if state cannot be read or the marker cannot be updated.
    pub fn sync_active_flag(&self) -> Result<bool, String> {
        let active = !self.rules()?.is_empty() || self.capture_enabled()?;
        if active {
            self.publish_flag()?;
        } else if let Err(e) = fs::remove_file(&self.active_flag)
            && e.kind() != ErrorKind::NotFound
        {
            return Err(format!("remove active flag: {e}"));
        }
        Ok(active)
    }
}
