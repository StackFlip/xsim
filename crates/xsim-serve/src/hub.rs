//! Zero-dependency multi-device browser hub and host fleet discovery (`#[forbid(unsafe_code)]`).

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Discovered simulator device surfaced by `GET /devices` and the web hub UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubDeviceSummary {
    pub udid: String,
    pub name: String,
    pub state: String,
    pub http_url: Option<String>,
    pub display_ids: Vec<u32>,
    pub is_self: bool,
    pub leased_by: Option<String>,
}

/// Self endpoint descriptor injected by the live `xsim-serve` process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfHubDescriptor {
    pub udid: String,
    pub name: String,
    pub http_addr: Option<SocketAddr>,
    pub display_ids: Vec<u32>,
}

/// Discover booted devices from `state_dir` (`fleet/leases/*.json`, `sessions/*/session.json`) plus self.
#[must_use]
pub fn discover_fleet_devices(
    state_dir: Option<&Path>,
    self_desc: &SelfHubDescriptor,
) -> Vec<HubDeviceSummary> {
    let mut by_udid: BTreeMap<String, HubDeviceSummary> = BTreeMap::new();
    if let Some(root) = state_dir {
        scan_leases_dir(&root.join("fleet").join("leases"), &mut by_udid);
        scan_sessions_dir(&root.join("sessions"), &mut by_udid);
    }
    let self_http = self_desc.http_addr.map(|addr| format!("http://{addr}"));
    by_udid
        .entry(self_desc.udid.clone())
        .and_modify(|existing| {
            existing.is_self = true;
            if existing.http_url.is_none() {
                existing.http_url.clone_from(&self_http);
            }
            if existing.display_ids.is_empty() {
                existing.display_ids.clone_from(&self_desc.display_ids);
            }
        })
        .or_insert_with(|| HubDeviceSummary {
            udid: self_desc.udid.clone(),
            name: self_desc.name.clone(),
            state: "Booted".to_owned(),
            http_url: self_http,
            display_ids: if self_desc.display_ids.is_empty() {
                vec![0]
            } else {
                self_desc.display_ids.clone()
            },
            is_self: true,
            leased_by: None,
        });

    let mut out: Vec<HubDeviceSummary> = by_udid.into_values().collect();
    out.sort_by(|a, b| b.is_self.cmp(&a.is_self).then_with(|| a.udid.cmp(&b.udid)));
    out
}

fn scan_leases_dir(dir: &Path, out: &mut BTreeMap<String, HubDeviceSummary>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(udid) = val.get("udid").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let owner = val
            .get("lease_id")
            .or_else(|| val.get("owner"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let name = val
            .get("device_name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(udid)
            .to_owned();
        let mode = val
            .get("mode")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Booted")
            .to_owned();
        let http_url = val
            .get("http_url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        out.insert(
            udid.to_owned(),
            HubDeviceSummary {
                udid: udid.to_owned(),
                name,
                state: mode,
                http_url,
                display_ids: vec![0],
                is_self: false,
                leased_by: owner,
            },
        );
    }
}

fn scan_sessions_dir(dir: &Path, out: &mut BTreeMap<String, HubDeviceSummary>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let sess_path = if p.is_dir() {
            p.join("session.json")
        } else {
            p
        };
        if sess_path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&sess_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(udid) = val.get("udid").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let http_addr = val
            .get("serve_http")
            .or_else(|| val.get("http_listen"))
            .and_then(serde_json::Value::as_str)
            .map(|s| {
                if s.starts_with("http://") || s.starts_with("https://") {
                    s.to_owned()
                } else {
                    format!("http://{s}")
                }
            });
        out.entry(udid.to_owned())
            .and_modify(|e| {
                if e.http_url.is_none() {
                    e.http_url.clone_from(&http_addr);
                }
            })
            .or_insert_with(|| HubDeviceSummary {
                udid: udid.to_owned(),
                name: val
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(udid)
                    .to_owned(),
                state: val
                    .get("state")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("Booted")
                    .to_owned(),
                http_url: http_addr,
                display_ids: vec![0],
                is_self: false,
                leased_by: None,
            });
    }
}

/// Embedded zero-dependency single-file HTML/CSS/JS control center served at `GET /` & `/hub`.
pub const HUB_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>xsim Fleet Hub</title>
<style>
:root{--bg:#0d1117;--panel:#161b22;--bd:#30363d;--fg:#e6edf3;--muted:#8b949e;--acc:#2f81f7;--ok:#3fb950}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--fg);font:14px/1.4 system-ui,-apple-system,sans-serif;display:grid;grid-template-columns:280px 1fr;min-height:100vh}
aside{border-right:1px solid var(--bd);background:var(--panel);padding:14px;display:flex;flex-direction:column;gap:12px}
main{padding:16px;display:flex;flex-direction:column;gap:12px}
h1{font-size:15px;margin:0;letter-spacing:.3px}
.row{display:flex;gap:8px;align-items:center;flex-wrap:wrap}
input,select,button{background:#0d1117;color:var(--fg);border:1px solid var(--bd);border-radius:6px;padding:6px 9px;font:inherit}
button{cursor:pointer}button.pri{background:var(--acc);border-color:var(--acc);color:#fff}
.dev{border:1px solid var(--bd);border-radius:8px;padding:9px;cursor:pointer;display:flex;justify-content:space-between;align-items:center}
.dev.act{border-color:var(--acc);background:#121d2f}.dot{width:8px;height:8px;border-radius:50%;background:var(--ok);display:inline-block}
.stage{flex:1;display:flex;justify-content:center;align-items:center;background:#010409;border:1px solid var(--bd);border-radius:10px;padding:12px;position:relative;overflow:hidden}
#mjpeg{max-width:100%;max-height:76vh;border-radius:8px;user-select:none;-webkit-user-drag:none;touch-action:none}
.pill{font-size:12px;color:var(--muted);border:1px solid var(--bd);border-radius:999px;padding:2px 8px}
@media(max-width:800px){body{grid-template-columns:1fr}aside{border-right:0;border-bottom:1px solid var(--bd)}}
</style></head><body>
<aside>
<div class="row" style="justify-content:space-between"><h1>xsim Fleet Hub</h1><span id="status" class="pill">connecting</span></div>
<div class="row"><input id="tok" type="password" placeholder="Bearer / OAuth token" style="flex:1"><button id="saveTok">Auth</button></div>
<div><div style="font-size:12px;color:var(--muted);margin-bottom:6px">Devices</div><div id="devs" style="display:flex;flex-direction:column;gap:6px"></div></div>
<div><div style="font-size:12px;color:var(--muted);margin-bottom:6px">Display</div><select id="disp" style="width:100%"><option value="0">Display 0 (Primary)</option></select></div>
<div class="row">
<button onclick="sendBtn(0)">Home</button><button onclick="sendBtn(1)">Lock</button>
<button onclick="sendBtn(405)">Volume Up</button>
<button onclick="sendBtn(406)">Volume Down</button>
<button onclick="sendBtn(401)">Ringer</button>
<button onclick="appSwitcher()">App Switcher</button>
</div>
<div class="row">
<button onclick="post('/control/orientation', 'portrait')">Portrait</button>
<button onclick="post('/control/orientation', 'landscape-left')">Landscape</button>
<button onclick="post('/control/shake', '')">Shake</button>
<button onclick="snap()">Screenshot</button>
</div>
<div class="row"><audio id="aud" controls style="width:100%"></audio></div>
<div class="row"><input id="clip" placeholder="Clipboard text" style="flex:1"><button onclick="pushClip()">Copy</button><button onclick="pullClip()">Paste</button></div>
</aside>
<main>
<div class="row" style="justify-content:space-between">
<span id="meta" class="pill">display=0</span>
<div class="row"><input id="txt" placeholder="Send key event..." size="18"><button class="pri" onclick="sendText()">Type</button></div>
</div>
<div class="stage"><img id="mjpeg" alt="Simulator display stream"></div>
</main>
<script>
let tok = new URLSearchParams(location.search).get('token') || sessionStorage.getItem('xsim_tok') || '';
let baseUrl = '';
let displayId = Number(new URLSearchParams(location.search).get('display_id') || 0);
let ws = null;
const tokEl = document.getElementById('tok');
tokEl.value = tok;
document.getElementById('saveTok').onclick = () => { tok = tokEl.value.trim(); sessionStorage.setItem('xsim_tok', tok); refreshAll(); };
function authHeaders() { return tok ? {'Authorization':'Bearer '+tok} : {}; }
function qUrl(p) {
  const sep = p.includes('?') ? '&' : '?';
  return baseUrl + p + (tok ? sep + 'token=' + encodeURIComponent(tok) : '');
}
function reconnectStream() {
  document.getElementById('mjpeg').src = qUrl('/stream.mjpeg?display_id=' + displayId);
  document.getElementById('aud').src = qUrl('/audio.opus');
  document.getElementById('meta').textContent = 'target=' + (baseUrl || 'local') + ' display=' + displayId;
  if (ws) { try { ws.close(); } catch(_){} ws = null; }
  const wsProto = location.protocol === 'https:' ? 'wss://' : 'ws://';
  const host = baseUrl ? new URL(baseUrl).host : location.host;
  const wsUrl = wsProto + host + '/ws?codec=mjpeg&display_id=' + displayId + (tok ? '&token=' + encodeURIComponent(tok) : '');
  try {
    ws = new WebSocket(wsUrl);
    ws.binaryType = 'arraybuffer';
    ws.onopen = () => document.getElementById('status').textContent = 'ws live';
    ws.onclose = () => document.getElementById('status').textContent = 'mjpeg fallback';
  } catch(_) {}
}
async function refreshAll() {
  try {
    const r = await fetch(qUrl('/devices'), {headers: authHeaders()});
    if (r.status === 401) { document.getElementById('status').textContent = 'auth required'; return; }
    const devs = await r.json();
    const box = document.getElementById('devs');
    box.replaceChildren();
    for (const d of devs) {
      const el = document.createElement('div');
      el.className = 'dev' + (((d.is_self && !baseUrl) || d.http_url === baseUrl) ? ' act' : '');
      const name = document.createElement('span');
      name.textContent = d.name;
      const dot = document.createElement('span');
      dot.className = 'dot';
      name.prepend(dot, ' ');
      const state = document.createElement('span');
      state.className = 'pill';
      state.textContent = d.state;
      el.append(name, state);
      el.onclick = () => { baseUrl = d.is_self ? '' : (d.http_url || ''); refreshDisplays(); reconnectStream(); refreshAll(); };
      box.appendChild(el);
    }
    await refreshDisplays();
    reconnectStream();
  } catch (e) { document.getElementById('status').textContent = 'offline'; }
}
async function refreshDisplays() {
  try {
    const r = await fetch(qUrl('/displays'), {headers: authHeaders()});
    if (!r.ok) return;
    const list = await r.json();
    const sel = document.getElementById('disp');
    sel.replaceChildren();
    for (const d of (list.length ? list : [{display_id:0,width:0,height:0}])) {
      const opt = document.createElement('option');
      opt.value = d.display_id;
      opt.textContent = `Display ${d.display_id}` + (d.width ? ` (${d.width}x${d.height})` : '');
      if (Number(d.display_id) === displayId) opt.selected = true;
      sel.appendChild(opt);
    }
    sel.onchange = () => { displayId = Number(sel.value || 0); reconnectStream(); };
  } catch(_) {}
}
function post(path, body, contentType = 'text/plain; charset=utf-8') {
  return fetch(qUrl(path), {method:'POST', headers:{'Content-Type':contentType, ...authHeaders()}, body});
}
function packInput(tag, meta, a, b) {
  const buf = new Uint8Array(6);
  buf[0] = tag; buf[1] = meta;
  buf[2] = (a >> 8) & 255; buf[3] = a & 255;
  buf[4] = (b >> 8) & 255; buf[5] = b & 255;
  if (ws && ws.readyState === 1) { ws.send(buf); return; }
  return post('/input', buf, 'application/octet-stream');
}
const img = document.getElementById('mjpeg');
let down = false;
function normCoords(e) {
  const r = img.getBoundingClientRect();
  const x = Math.max(0, Math.min(10000, Math.round(((e.clientX - r.left) / Math.max(1, r.width)) * 10000)));
  const y = Math.max(0, Math.min(10000, Math.round(((e.clientY - r.top) / Math.max(1, r.height)) * 10000)));
  return [x, y];
}
img.onpointerdown = e => { down = true; img.setPointerCapture(e.pointerId); const [x,y] = normCoords(e); packInput(1,0,x,y); };
img.onpointermove = e => { if (!down) return; const [x,y] = normCoords(e); packInput(2,0,x,y); };
img.onpointerup = e => { if (!down) return; down = false; const [x,y] = normCoords(e); packInput(3,0,x,y); };
function sendBtn(code) { return packInput(10, 0, code, 0); }
function appSwitcher() {
  return post('/input', JSON.stringify({type:'gesture', gesture:'app-switcher'}), 'application/json');
}
function snap() { window.open(qUrl('/screenshot.png?display_id=' + displayId), '_blank'); }
function pushClip() { return post('/clipboard', document.getElementById('clip').value); }
async function pullClip() {
  const r = await fetch(qUrl('/clipboard'), {headers:authHeaders()});
  if (r.ok) document.getElementById('clip').value = await r.text();
}
async function sendText() {
  const field = document.getElementById('txt');
  const s = field.value;
  if (!s) return;
  const r = await post('/input', JSON.stringify({type:'text', text:s}), 'application/json');
  if (r.ok && field.value === s) field.value = '';
}
refreshAll();
</script></body></html>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn hub_buttons_and_pointer_fallback_use_binary_input_frames() {
        for (label, button) in [
            ("Home", crate::HardwareButton::Home),
            ("Lock", crate::HardwareButton::Lock),
            ("Volume Up", crate::HardwareButton::VolumeUp),
            ("Volume Down", crate::HardwareButton::VolumeDown),
            ("Ringer", crate::HardwareButton::Ringer),
        ] {
            assert!(HUB_HTML.contains(&format!(r#"onclick="sendBtn({})">{label}"#, button.code())));
        }
        for fragment in [
            "packInput(10, 0, code, 0)",
            "new Uint8Array(6)",
            "ws.send(buf)",
            "post('/input', buf, 'application/octet-stream')",
        ] {
            assert!(HUB_HTML.contains(fragment), "{fragment}");
        }
    }

    #[test]
    fn hub_posts_plain_text_controls_and_delegates_typing_to_json_input() {
        for fragment in [
            r#"onclick="appSwitcher()">App Switcher"#,
            "post('/input', JSON.stringify({type:'gesture', gesture:'app-switcher'}), 'application/json')",
            "contentType = 'text/plain; charset=utf-8'",
            "post('/control/orientation', 'portrait')",
            "post('/control/orientation', 'landscape-left')",
            "post('/clipboard', document.getElementById('clip').value)",
            "document.getElementById('clip').value = await r.text()",
            "post('/input', JSON.stringify({type:'text', text:s}), 'application/json')",
        ] {
            assert!(HUB_HTML.contains(fragment), "{fragment}");
        }
        assert!(!HUB_HTML.contains("packInput(5,"));
    }

    #[test]
    fn hub_renders_device_metadata_as_text_only() {
        assert!(!HUB_HTML.contains("innerHTML"));
        assert!(HUB_HTML.contains("name.textContent = d.name;"));
        assert!(HUB_HTML.contains("state.textContent = d.state;"));
        assert!(HUB_HTML.contains("el.append(name, state);"));
    }

    #[test]
    fn discovers_fleet_devices_and_merges_self_entry() {
        let root = std::path::PathBuf::from(format!("/tmp/xsim-hub-test-{}", std::process::id()));
        drop(fs::remove_dir_all(&root));
        let leases = root.join("fleet").join("leases");
        fs::create_dir_all(&leases).unwrap();
        fs::write(
            leases.join("DEV-2.json"),
            r#"{"udid":"DEV-2","device_name":"iPad Air","mode":"Booted","lease_id":"lane-b","http_url":"http://127.0.0.1:9202"}"#,
        )
        .unwrap();

        let self_desc = SelfHubDescriptor {
            udid: "DEV-1".to_owned(),
            name: "iPhone 17e".to_owned(),
            http_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9201)),
            display_ids: vec![0, 1],
        };
        let list = discover_fleet_devices(Some(&root), &self_desc);
        assert_eq!(list.len(), 2);
        assert!(list[0].is_self);
        assert_eq!(list[0].udid, "DEV-1");
        assert_eq!(list[0].display_ids, vec![0, 1]);
        assert_eq!(list[1].udid, "DEV-2");
        assert_eq!(list[1].leased_by.as_deref(), Some("lane-b"));
        assert!(HUB_HTML.contains("xsim Fleet Hub"));
        assert!(HUB_HTML.len() <= 65_536);
        drop(fs::remove_dir_all(&root));
    }
}
