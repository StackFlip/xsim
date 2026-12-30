//! The gateway over real sockets, with simulators that only record what they are told.

use std::fs::File;
use std::io::BufRead as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;

use xsim_serve::websocket::{WsOpcode, read_ws_frame};
use xsim_serve::{FrameHeader, VideoCodec};

use super::lease::tests::simulator;
use super::screen::tests::{node, screen_json};
use super::simulators::{App, Install, Wanted};
use super::*;

const TOKEN: &str = "secret";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x04\xb6\0\0\x0a\x3e";

#[derive(Default)]
struct Recorded {
    calls: Mutex<Vec<String>>,
    nodes: Mutex<Vec<Value>>,
    /// What the next tap changes the screen to.
    after_tap: Mutex<Option<Vec<Value>>>,
    orientation: Mutex<Option<String>>,
    video: Mutex<Option<UnixStream>>,
    log: Mutex<Option<Wanted>>,
    folder: PathBuf,
}

impl Recorded {
    fn note(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }

    fn show(&self, nodes: &[Value]) {
        *self.nodes.lock().unwrap() = nodes.to_vec();
    }
}

struct FakeHost(Arc<Recorded>);

impl Simulators for FakeHost {
    fn list(&self) -> Result<Vec<Simulator>, String> {
        let old = Simulator {
            version: "26.5".to_owned(),
            ..simulator("OLD")
        };
        let stopped = Simulator {
            version: "26.10".to_owned(),
            booted: false,
            ..simulator("STOPPED")
        };
        let running = Simulator {
            booted: true,
            ..stopped.clone()
        };
        let running = Simulator {
            udid: "RUNNING".to_owned(),
            ..running
        };
        let tablet = Simulator {
            model: "iPad mini".to_owned(),
            tablet: true,
            ..simulator("TABLET")
        };
        Ok(vec![stopped, running, old, tablet])
    }

    fn boot(&self, udid: &str) -> Result<(), String> {
        self.0.note(format!("boot {udid}"));
        Ok(())
    }

    fn apps(&self, _udid: &str) -> Result<Vec<App>, String> {
        let app = |bundle_id: &str, name: &str, user_installed| App {
            bundle_id: bundle_id.to_owned(),
            name: name.to_owned(),
            user_installed,
            executable: name.to_owned(),
        };
        Ok(vec![
            app("com.apple.Preferences", "Settings", false),
            app("com.x", "Demo", true),
            app("com.y", "Twin", true),
            app("com.z", "Twin", true),
        ])
    }

    fn launch(&self, _udid: &str, bundle_id: &str, relaunch: bool) -> Result<(), String> {
        self.0.note(format!("launch {bundle_id} {relaunch}"));
        Ok(())
    }

    fn terminate(&self, _udid: &str, bundle_id: &str) -> Result<(), String> {
        self.0.note(format!("terminate {bundle_id}"));
        Ok(())
    }

    fn open_url(&self, _udid: &str, url: &str) -> Result<(), String> {
        self.0.note(format!("url {url}"));
        Ok(())
    }

    fn install(&self, udid: &str, install: &Install<'_>) -> Result<App, String> {
        let source = match fs::read_to_string(install.source) {
            Ok(text) => text,
            Err(_) => install.source.to_owned(),
        };
        let (wanted, replace) = (install.wanted, install.replace);
        self.0
            .note(format!("install {udid} {source} {wanted:?} {replace}"));
        Ok(self.apps(udid)?.remove(1))
    }

    fn clear_app_data(&self, _udid: &str, bundle_id: &str) -> Result<(), String> {
        self.0.note(format!("clear {bundle_id}"));
        Ok(())
    }

    fn simctl(&self, args: &[&str], input: Option<&str>) -> Result<String, String> {
        let input = input.map_or_else(String::new, |input| format!(" < {input}"));
        self.0.note(format!("simctl {}{input}", args.join(" ")));
        Ok(match args {
            ["ui", _, "appearance"] => "dark\n".to_owned(),
            ["ui", _, "content_size"] => "large\n".to_owned(),
            _ => String::new(),
        })
    }

    fn copy_log(
        &self,
        _udid: &str,
        process: &str,
        mut file: File,
        wanted: Wanted,
    ) -> Result<(), String> {
        writeln!(file, "{process} started").map_err(|e| e.to_string())?;
        *self.0.log.lock().unwrap() = Some(wanted);
        Ok(())
    }

    fn folder(&self) -> PathBuf {
        self.0.folder.clone()
    }

    fn request(&self, _udid: &str, path: &str, body: Option<&[u8]>) -> Result<Vec<u8>, String> {
        if let Some(body) = body {
            let shown = std::str::from_utf8(body)
                .ok()
                .filter(|text| !text.contains(char::is_control))
                .map_or_else(|| format!("{body:?}"), str::to_owned);
            if path == "/control/orientation" {
                *self.0.orientation.lock().unwrap() = Some(shown.clone());
            }
            self.0.note(format!("{path} {shown}"));
            let after_tap = self.0.after_tap.lock().unwrap().take();
            if let Some(nodes) = after_tap {
                self.0.show(&nodes);
            }
        }
        Ok(match path {
            "/a11y/snapshot" => screen_json(&self.0.nodes.lock().unwrap()),
            "/screenshot.png" => PNG.to_vec(),
            "/clipboard" => b"copied".to_vec(),
            "/foreground" => br#"{"bundleId":"com.x"}"#.to_vec(),
            "/control/keyboard" => br#"{"ok":true,"keyboard":"shown"}"#.to_vec(),
            "/health" => {
                let orientation = self.0.orientation.lock().unwrap();
                json!({
                    "width": 1206, "height": 2622,
                    "orientation": orientation.as_deref().unwrap_or("landscape-left"),
                })
                .to_string()
                .into_bytes()
            }
            _ => b"{}".to_vec(),
        })
    }

    fn video(&self, _udid: &str) -> Result<UnixStream, String> {
        self.0
            .video
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| "no video".to_owned())
    }
}

struct Client {
    address: SocketAddr,
    host: Arc<Recorded>,
}

impl Client {
    fn start() -> Self {
        Self::configured(false)
    }
    fn configured(controls: bool) -> Self {
        let id = xsim_simctl::store::generate_uuid_v4_upper().unwrap();
        let host = Arc::new(Recorded {
            folder: PathBuf::from(format!("/tmp/xsim-gateway-{id}")),
            ..Recorded::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let names = BTreeSet::from(["pool.example".to_owned()]);
        let fake = Box::new(FakeHost(Arc::clone(&host)));
        let mut gateway = Gateway::new(fake, TOKEN.to_owned(), address, names);
        gateway.controls = controls;
        let gateway = Arc::new(gateway);
        thread::spawn(move || serve(&listener, &gateway));
        Self { address, host }
    }

    fn connect(&self, request: &str, headers: &str, body: &str) -> BufReader<TcpStream> {
        let mut stream = TcpStream::connect(self.address).unwrap();
        let wait = Some(Duration::from_secs(10));
        stream.set_read_timeout(wait).unwrap();
        let length = body.len();
        let head = format!("{request} HTTP/1.1\r\n{headers}Content-Length: {length}\r\n\r\n");
        stream.write_all((head + body).as_bytes()).unwrap();
        BufReader::new(stream)
    }

    fn headers(&self) -> String {
        format!(
            "Host: {}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n",
            self.address
        )
    }

    fn raw(&self, request: &str, headers: &str, body: &str) -> (u16, Vec<u8>) {
        let mut reply = Vec::new();
        self.connect(request, headers, body)
            .read_to_end(&mut reply)
            .unwrap();
        let split = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let status = std::str::from_utf8(&reply[9..12]).unwrap().parse().unwrap();
        (status, reply[split + 4..].to_vec())
    }

    fn call(&self, request: &str) -> (u16, Value) {
        let (status, body) = self.raw(request, &self.headers(), "");
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn rpc(&self, method: &str, params: &Value) -> Result<Value, Value> {
        let body = json!({"jsonrpc": "2.0", "id": "7", "method": method, "params": params});
        let request = "POST /v1/agent-device/rpc";
        let (status, body) = self.raw(request, &self.headers(), &body.to_string());
        assert_eq!(status, 200);
        let mut reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["id"], "7");
        if reply.get("error").is_some() {
            Err(reply["error"]["data"].take())
        } else {
            assert_eq!(reply["result"]["ok"], true);
            Ok(reply["result"]["data"].take())
        }
    }

    fn allocate(&self, digit: char, device: &str) -> Result<Value, Value> {
        let mut params = scope(digit);
        params["session"] = json!(format!("s{digit}"));
        params["platform"] = json!("ios");
        params["backend"] = json!("ios-instance");
        params["ttlMs"] = json!(300_000);
        params["device"] = json!(device);
        self.rpc("agent_device.lease.allocate", &params)
    }

    fn command(
        &self,
        digit: char,
        name: &str,
        args: &[&str],
        more: &Value,
    ) -> Result<Value, Value> {
        self.rpc(
            "agent_device.command",
            &json!({"session": format!("s{digit}"), "command": name, "positionals": args,
                "flags": more, "input": more, "meta": scope(digit)}),
        )
    }

    fn run(&self, name: &str, args: &[&str]) -> Result<Value, Value> {
        self.command('1', name, args, &json!({}))
    }
}

fn scope(digit: char) -> Value {
    json!({"tenantId": "proxy", "runId": format!("r{digit}"), "clientId": format!("c{digit}"),
        "leaseId": digit.to_string().repeat(32)})
}

fn leased() -> Client {
    let client = Client::start();
    client.allocate('1', "iPhone 17").unwrap();
    client.host.show(&[
        node("element", "Welcome", [20.0, 50.0, 200.0, 30.0]),
        node("button", "Go", [100.0, 200.0, 40.0, 20.0]),
        node("textfield", "Name", [20.0, 300.0, 300.0, 40.0]),
        node("button", "Far", [20.0, 3000.0, 300.0, 40.0]),
    ]);
    client
}

#[test]
fn only_the_token_and_a_known_name_open_the_door() {
    let client = Client::start();
    let own = client.address.to_string();
    let port = client.address.port();
    let bearer = format!("Authorization: Bearer {TOKEN}\r\nConnection: close\r\n");
    let status = |headers: &str| client.raw("GET /v1/identity", headers, "").0;
    for host in [
        &own,
        &format!("localhost:{port}"),
        "pool.example",
        "Pool.Example:443",
    ] {
        assert_eq!(status(&format!("Host: {host}\r\n{bearer}")), 200, "{host}");
    }
    for host in ["evil.example", "localhost:1", "", "pool.example.evil:443"] {
        assert_eq!(status(&format!("Host: {host}\r\n{bearer}")), 403, "{host}");
    }
    assert_eq!(status(&bearer), 403);
    let origin = |name: &str| format!("Host: {own}\r\nOrigin: {name}\r\n{bearer}");
    assert_eq!(status(&origin("https://evil.example")), 403);
    assert_eq!(status(&origin("null")), 403);
    assert_eq!(status(&origin(&format!("http://{own}"))), 200);
    for token in [
        "",
        "Authorization: Bearer secre\r\n",
        "Authorization: secret\r\n",
    ] {
        assert_eq!(status(&format!("Host: {own}\r\n{token}")), 401, "{token}");
    }
}

#[test]
fn the_catalog_groups_simulators_by_model_with_the_newest_version_last() {
    let client = Client::start();
    let (status, catalog) = client.call("GET /v1/catalog");
    let platform = &catalog["platforms"][0];
    assert_eq!((status, &platform["platform"]), (200, &json!("ios")));
    assert_eq!(
        platform["modelRuntimes"]["iPhone 17"],
        json!(["26.5", "26.10"])
    );
    assert_eq!(platform["modelClasses"]["iPad mini"], "tablet");
    assert_eq!(client.call("GET /v1/identity").1["role"], "agent");
    assert_eq!(client.call("GET /v1/status").1, json!({"devices": []}));
    assert_eq!(client.call("GET /v1/agent-device/health").1["ok"], true);
    for request in [
        "GET /",
        "POST /v1/catalog",
        "GET /v1/leases/x/stream",
        "DELETE /v1/leases/x",
    ] {
        assert_eq!(client.call(request).0, 404, "{request}");
    }
}

#[test]
fn leases_prefer_a_running_simulator_with_the_newest_version() {
    let client = Client::start();
    let device = |digit| {
        let reply = client.allocate(digit, "iphone 17").unwrap();
        reply["lease"]["deviceKey"].as_str().unwrap().to_owned()
    };
    assert_eq!(device('1'), "ios:mobile:RUNNING");
    assert_eq!(device('1'), "ios:mobile:RUNNING");
    assert_eq!(device('2'), "ios:mobile:STOPPED");
    assert_eq!(device('3'), "ios:mobile:OLD");
    assert_eq!(
        client.allocate('4', "iPhone 17").unwrap_err()["code"],
        "DEVICE_IN_USE"
    );
    assert_eq!(
        client.allocate('4', "Pixel").unwrap_err()["code"],
        "DEVICE_NOT_FOUND"
    );
    // A pool hands out a free simulator again, and never stops one.
    let lease = "2".repeat(32);
    assert_eq!(
        client.call(&format!("POST /v1/leases/{lease}/renew")).0,
        200
    );
    assert_eq!(client.call(&format!("DELETE /v1/leases/{lease}")).0, 200);
    assert_eq!(
        client.call(&format!("POST /v1/leases/{lease}/renew")).0,
        404
    );
    assert_eq!(device('4'), "ios:mobile:STOPPED");
    assert_eq!(client.host.take(), Vec::<String>::new());
}

#[test]
fn a_lease_belongs_to_the_session_that_made_it() {
    let client = leased();
    let mut params = scope('1');
    params["session"] = json!("s1");
    let beat = client.rpc("agent_device.lease.heartbeat", &params).unwrap();
    assert_eq!(beat["lease"]["leaseId"], "1".repeat(32));
    params["session"] = json!("intruder");
    let refused = client
        .rpc("agent_device.lease.heartbeat", &params)
        .unwrap_err();
    assert_eq!(refused["details"]["reason"], "LEASE_NOT_FOUND");
    let released = client.rpc("agent_device.lease.release", &params).unwrap();
    assert_eq!(released["released"], false);
    assert_eq!(
        client.command('2', "home", &[], &json!({})).unwrap_err()["code"],
        "UNAUTHORIZED"
    );
    assert_eq!(client.host.take(), Vec::<String>::new());

    client.run("close", &[]).unwrap();
    assert_eq!(client.run("home", &[]).unwrap_err()["code"], "UNAUTHORIZED");
}

#[test]
fn malformed_calls_are_refused() {
    let client = leased();
    let request = "POST /v1/agent-device/rpc";
    for body in [
        "",
        "{}",
        "[]",
        r#"{"jsonrpc":"1.0","id":1,"method":"x","params":{}}"#,
    ] {
        assert_eq!(
            client.raw(request, &client.headers(), body).0,
            400,
            "{body}"
        );
    }
    let unknown = client.rpc("agent_device.reboot", &json!({})).unwrap_err();
    assert_eq!(unknown["code"], "UNSUPPORTED_OPERATION");
    let demand = json!({"session": "s2", "tenantId": "t", "runId": "r", "clientId": "c",
        "leaseId": "2".repeat(32), "device": "iPhone 17", "physical": true});
    let refused = client
        .rpc("agent_device.lease.allocate", &demand)
        .unwrap_err();
    assert_eq!(refused["details"]["reason"], "device-spec-unsupported");
    let weak = json!({"session": "s2", "tenantId": "t", "runId": "r", "clientId": "c",
        "leaseId": "2"});
    assert_eq!(
        client
            .rpc("agent_device.lease.allocate", &weak)
            .unwrap_err()["code"],
        "INVALID_ARGS"
    );
}

#[test]
fn opening_boots_the_simulator_and_finds_apps_by_id_or_unique_name() {
    let client = leased();
    let opened = client.run("open", &[]).unwrap();
    assert_eq!(
        (&opened["id"], &opened["osVersion"]),
        (&json!("RUNNING"), &json!("26.10"))
    );
    client.run("open", &["settings"]).unwrap();
    client
        .command(
            '1',
            "open",
            &["com.x", "demo://a"],
            &json!({"relaunch": true}),
        )
        .unwrap();
    client.run("open", &["demo://b"]).unwrap();
    client.run("close", &["Demo"]).unwrap();
    let calls: Vec<String> = client.host.take();
    let calls: Vec<_> = calls.iter().filter(|c| !c.starts_with("boot")).collect();
    assert_eq!(
        calls,
        [
            "launch com.apple.Preferences false",
            "launch com.x true",
            "url demo://a",
            "url demo://b",
            "terminate com.x"
        ]
    );
    for app in ["Twin", "com.nope"] {
        assert_eq!(
            client.run("open", &[app]).unwrap_err()["code"],
            "APP_NOT_INSTALLED"
        );
    }
    let apps = |filter: &str| {
        client
            .command('1', "apps", &[], &json!({"appsFilter": filter}))
            .unwrap()["apps"]
            .clone()
    };
    assert_eq!(apps("user-installed")[0], "Demo (com.x)");
    assert_eq!(apps("all")[0], "Settings (com.apple.Preferences)");
}

#[test]
fn a_press_reaches_the_element_wherever_it_is_now() {
    let client = leased();
    let snapshot = client
        .command(
            '1',
            "snapshot",
            &[],
            &json!({"snapshotInteractiveOnly": true}),
        )
        .unwrap();
    assert_eq!(snapshot["nodes"][1]["ref"], "e3");
    client.run("press", &["@e3"]).unwrap();
    let reply = client.run("press", &["label=go"]).unwrap();
    assert_eq!(reply["message"], "Tapped \"Go\" at (120, 210)");
    let reply = client.run("press", &["10", "20.5"]).unwrap();
    assert_eq!(reply["message"], "Tapped at (10, 20)");
    client
        .host
        .show(&[node("button", "Go", [100.0, 400.0, 40.0, 20.0])]);
    client.run("press", &["@e3-s1"]).unwrap();
    let tap = |x: f64, y: f64| format!("/input {}", json!({"type": "tap", "x": x, "y": y}));
    assert_eq!(
        client.host.take(),
        [
            tap(120.0, 210.0),
            tap(120.0, 210.0),
            tap(10.0, 20.5),
            tap(120.0, 410.0)
        ]
    );
    for stale in ["@e4", "@e99", "@e3-s7"] {
        let error = client.run("press", &[stale]).unwrap_err();
        assert_eq!(error["details"]["reason"], "stale_ref", "{stale}");
    }
    for args in [
        &["500", "10"][..],
        &["-1", "10"],
        &[],
        &["label=Go", "x"],
        &["button=Go"],
    ] {
        let error = client.run("press", args).unwrap_err();
        assert_eq!(error["code"], "INVALID_ARGS", "{args:?}");
    }
    assert_eq!(client.host.take(), Vec::<String>::new());
}

fn alert(texts: &[&str], buttons: &[&str]) -> Vec<Value> {
    let texts = texts.iter().map(|text| ("static-text", *text));
    let all = texts.chain(buttons.iter().map(|label| ("button", *label)));
    all.zip([300.0, 330.0, 400.0, 450.0, 500.0])
        .map(|((role, label), y)| {
            let mut node = node(role, label, [50.0, y, 200.0, 40.0]);
            node["alert"] = json!(true);
            node["interactive"] = json!(role == "button");
            node
        })
        .collect()
}

#[test]
fn an_alert_is_read_and_answered_with_the_button_that_is_meant() {
    let client = leased();
    let none = client.run("alert", &[]).unwrap();
    assert_eq!(
        (&none["status"], &none["alert"]),
        (&json!("none"), &json!(null))
    );
    let texts = ["Send You Notifications?", "They may include sounds."];
    for (action, buttons, pressed) in [
        ("accept", &["Don\u{2019}t Allow", "Allow"][..], "Allow"),
        (
            "dismiss",
            &["Don\u{2019}t Allow", "Allow"],
            "Don\u{2019}t Allow",
        ),
        (
            "accept",
            &["Allow Once", "Allow While Using App", "Don\u{2019}t Allow"],
            "Allow While Using App",
        ),
        ("accept", &["Delete", "Cancel"], "Delete"),
        ("dismiss", &["Delete", "Cancel"], "Cancel"),
        ("dismiss", &["OK"], "OK"),
    ] {
        let shown = alert(&texts, buttons);
        client.host.show(&shown);
        *client.host.after_tap.lock().unwrap() = Some(Vec::new());
        client.host.take();
        let status = client.run("alert", &["get"]).unwrap();
        assert_eq!(
            status["alert"],
            json!({"title": texts[0], "message": texts[1], "buttons": buttons})
        );
        let reply = client.run("alert", &[action]).unwrap();
        assert_eq!(
            (&reply["handled"], &reply["button"]),
            (&json!(true), &json!(pressed))
        );
        let index = buttons.iter().position(|label| *label == pressed).unwrap();
        let y = shown[2 + index]["bounds_pt"]["y"].as_f64().unwrap() + 20.0;
        assert_eq!(
            client.host.take(),
            [format!(
                "/input {}",
                json!({"type": "tap", "x": 150.0, "y": y})
            )]
        );
    }
}

#[test]
fn an_unclear_or_missing_alert_is_never_answered() {
    let client = leased();
    let reason =
        |args: &[&str]| client.run("alert", args).unwrap_err()["details"]["reason"].clone();
    for (action, buttons) in [
        ("accept", &["Delete", "Archive", "Cancel"][..]),
        ("accept", &["Red", "Blue"]),
        ("dismiss", &["Red", "Blue"]),
    ] {
        client.host.show(&alert(&["Pick"], buttons));
        assert_eq!(reason(&[action]), "alert_button_undecided", "{buttons:?}");
    }
    // An ordinary button of the same name is no alert.
    client
        .host
        .show(&[node("button", "Allow", [50.0, 300.0, 200.0, 40.0])]);
    assert_eq!(reason(&["accept"]), "alert-not-found");
    let waited = client.command('1', "alert", &["wait", "1"], &json!({"timeoutMs": 1}));
    assert_eq!(
        waited.unwrap_err()["details"]["reason"],
        "alert-wait-timeout"
    );
    assert_eq!(
        client.run("alert", &["snooze"]).unwrap_err()["code"],
        "INVALID_ARGS"
    );
    assert_eq!(client.host.take(), Vec::<String>::new());

    client.host.show(&alert(&["Stuck"], &["OK"]));
    assert_eq!(
        client.run("alert", &["wait"]).unwrap()["alert"]["title"],
        "Stuck"
    );
    assert_eq!(reason(&["accept"]), "alert-window-expired");
}

#[test]
fn off_screen_elements_and_ignored_options_are_not_pressed() {
    let client = leased();
    assert_eq!(
        client.run("press", &["label=Far"]).unwrap_err()["code"],
        "COMMAND_FAILED"
    );
    let error = client
        .command('1', "press", &["label=Go"], &json!({"count": 1000}))
        .unwrap_err();
    assert_eq!(error["code"], "INVALID_ARGS");
    assert_eq!(
        client.run("fold", &[]).unwrap_err()["code"],
        "UNSUPPORTED_OPERATION"
    );
    assert_eq!(client.host.take(), Vec::<String>::new());
}

#[test]
fn filling_replaces_the_text_and_never_leaves_a_key_down() {
    let client = leased();
    client.run("fill", &["label=Name", "Ada L"]).unwrap();
    let key = |usage: u16, pressed| {
        let event = xsim_serve::InputEvent::KeyPress {
            hid_usage: usage,
            pressed,
        };
        format!("/input {:?}", event.encode().unwrap())
    };
    let tap = format!("/input {}", json!({"type": "tap", "x": 170.0, "y": 320.0}));
    let text = format!("/input {}", json!({"type": "text", "text": "Ada L"}));
    let select = [
        key(0xE3, true),
        key(4, true),
        key(4, false),
        key(0xE3, false),
    ];
    let expected = [&[tap.clone()][..], &select, &[text]].concat();
    assert_eq!(client.host.take(), expected);
    client.run("fill", &["label=Name", ""]).unwrap();
    let cleared = [&[tap][..], &select, &[key(0x2A, true), key(0x2A, false)]].concat();
    assert_eq!(client.host.take(), cleared);
    assert!(client.run("fill", &["label=Go", "x"]).is_err());
    assert!(client.run("fill", &["label=Name"]).is_err());
    assert_eq!(client.host.take(), Vec::<String>::new());
}

#[test]
fn reading_and_waiting_report_what_is_on_the_screen() {
    let client = leased();
    assert_eq!(
        client
            .run("get", &["text", "role=button label=Go"])
            .unwrap()["text"],
        "Go"
    );
    assert_eq!(
        client.run("is", &["visible", "label=Go"]).unwrap()["pass"],
        true
    );
    assert_eq!(
        client.run("is", &["hidden", "label=Far"]).unwrap()["pass"],
        true
    );
    let error = client.run("is", &["absent", "label=Go"]).unwrap_err();
    assert_eq!(error["details"]["reason"], "predicate_failed");
    client.run("wait", &["text", "wel"]).unwrap();
    let quick = json!({"timeoutMs": 1});
    client
        .command('1', "wait", &["absent", "label=Nope", "1"], &quick)
        .unwrap();
    let error = client
        .command('1', "wait", &["label=Nope", "1"], &quick)
        .unwrap_err();
    assert_eq!(error["details"]["reason"], "wait_target_absent");
    let error = client
        .command('1', "wait", &["absent", "label=Go"], &quick)
        .unwrap_err();
    assert_eq!(error["details"]["reason"], "wait_target_present");
    client
        .command(
            '1',
            "wait",
            &["stable", "50", "900"],
            &json!({"timeoutMs": 900}),
        )
        .unwrap();

    assert_eq!(
        client.run("find", &["Welc", "exists"]).unwrap()["ref"],
        "e2"
    );
    assert_eq!(
        client.run("find", &["label", "Go", "get", "text"]).unwrap()["text"],
        "Go"
    );
    let error = client.run("find", &["role", "button"]).unwrap_err();
    assert_eq!(error["code"], "AMBIGUOUS_MATCH");
    assert_eq!(client.host.take(), Vec::<String>::new());
    let first = json!({"findFirst": true});
    client
        .command('1', "find", &["role", "button"], &first)
        .unwrap();
    assert_eq!(client.host.take().len(), 1);
}

#[test]
fn settling_reports_what_changed() {
    let client = leased();
    let settle = json!({"settle": true, "settleQuietMs": 1, "timeoutMs": 2000});
    let reply = client
        .command('1', "press", &["label=Go"], &settle)
        .unwrap();
    assert_eq!(reply["settle"]["settled"], true);
    assert_eq!(
        reply["settle"]["diff"]["summary"],
        json!({"additions": 0, "removals": 0, "unchanged": 4})
    );
    assert_eq!(
        reply["settle"]["tail"][0],
        json!({"ref": "e3", "role": "button", "label": "Go"})
    );
}

#[test]
fn proof_of_an_action_says_whether_the_screen_changed() {
    let client = leased();
    let press = |more: &Value| {
        let mut reply = client.command('1', "press", &["label=Go"], more).unwrap();
        reply["evidence"].take()
    };
    let same = press(&json!({"verify": true}));
    assert_eq!(
        (&same["nodeCount"], &same["changedFromBefore"]),
        (&json!(4), &json!(false))
    );
    let after = vec![node("button", "Done", [1.0, 1.0, 20.0, 20.0])];
    *client.host.after_tap.lock().unwrap() = Some(after);
    let changed = press(&json!({"verify": true, "settle": true, "settleQuietMs": 1}));
    assert_eq!(
        (
            &changed["interactiveNodeCount"],
            &changed["changedFromBefore"]
        ),
        (&json!(1), &json!(true))
    );
    assert_ne!(changed["digest"], same["digest"]);
}

#[test]
fn a_comparison_starts_at_the_last_snapshot() {
    let client = leased();
    let diff = || client.run("diff", &["snapshot"]).unwrap();
    let first = diff();
    assert_eq!(first["baselineInitialized"], true);
    assert_eq!(
        first["summary"],
        json!({"additions": 0, "removals": 0, "unchanged": 4})
    );
    client.host.show(&[
        node("element", "Welcome", [20.0, 50.0, 200.0, 30.0]),
        node("button", "New", [100.0, 200.0, 40.0, 20.0]),
    ]);
    let second = diff();
    assert_eq!(second["baselineInitialized"], false);
    assert_eq!(
        second["summary"],
        json!({"additions": 1, "removals": 3, "unchanged": 1})
    );
    let added = second["lines"][0]["ref"].as_str().unwrap();
    client.host.take();
    // The refs of a comparison work like those of a snapshot.
    client.run("press", &[&format!("@{added}")]).unwrap();
    assert_ne!(client.host.take(), Vec::<String>::new());
    assert_eq!(
        client.run("diff", &["screenshot"]).unwrap_err()["code"],
        "INVALID_ARGS"
    );
}

impl Client {
    fn upload(&self, digit: char, body: &str) -> (u16, Value) {
        let lease = digit.to_string().repeat(32);
        let headers = format!("{}X-Agent-Device-Lease-Id: {lease}\r\n", self.headers());
        let (status, reply) = self.raw("POST /v1/agent-device/upload", &headers, body);
        (status, serde_json::from_slice(&reply).unwrap())
    }

    fn install(&self, name: &str, args: &[&str], upload: &Value) -> Result<Value, Value> {
        let mut meta = scope('1');
        meta["uploadedArtifactId"] = upload.clone();
        let params = json!({"session": "s1", "command": name, "positionals": args, "meta": meta});
        self.rpc("agent_device.command", &params)
    }
}

#[test]
fn an_uploaded_app_is_installed_once_and_only_by_its_lease() {
    let client = leased();
    let (status, reply) = client.upload('1', "the app");
    assert_eq!((status, &reply["ok"]), (200, &json!(true)));
    let id = &reply["uploadId"];
    assert_eq!(fs::read_dir(&client.host.folder).unwrap().count(), 0);

    client.allocate('2', "iPad mini").unwrap();
    let mut other = scope('2');
    other["uploadedArtifactId"] = id.clone();
    let stolen = json!({"session": "s2", "command": "install", "positionals": ["x.app"],
        "meta": other});
    let refused = client.rpc("agent_device.command", &stolen).unwrap_err();
    assert_eq!(refused["code"], "INVALID_ARGS");

    let installed = client.install("install", &["./Demo.app"], id).unwrap();
    assert_eq!(
        (&installed["bundleId"], &installed["appPath"]),
        (&json!("com.x"), &json!("./Demo.app"))
    );
    assert_eq!(client.host.take(), ["install RUNNING the app None false"]);
    assert!(client.install("install", &["./Demo.app"], id).is_err());

    let (_, reply) = client.upload('1', "new");
    let args = ["com.x", "Demo.ipa"];
    client
        .install("reinstall", &args, &reply["uploadId"])
        .unwrap();
    assert_eq!(
        client.host.take(),
        [r#"install RUNNING new Some("com.x") true"#]
    );
    fs::remove_dir(&client.host.folder).unwrap();
}

#[test]
fn uploads_without_a_lease_or_a_token_are_refused() {
    let client = leased();
    assert_eq!(client.upload('3', "x").0, 404);
    let headers = format!("Host: {}\r\nConnection: close\r\n", client.address);
    assert_eq!(
        client.raw("POST /v1/agent-device/upload", &headers, "x").0,
        401
    );
    assert!(!client.host.folder.exists());
}

#[test]
fn an_app_is_installed_from_the_web_without_secret_headers() {
    let client = leased();
    let install = |source: &Value| {
        let mut meta = scope('1');
        meta["installSource"] = source.clone();
        client.rpc(
            "agent_device.command",
            &json!({"session": "s1", "command": "install_source", "meta": meta}),
        )
    };
    let url = "https://example.com/Demo.ipa";
    let reply = install(&json!({"kind": "url", "url": url})).unwrap();
    assert_eq!(reply["launchTarget"], "com.x");
    assert_eq!(
        client.host.take(),
        [format!("install RUNNING {url} None false")]
    );
    for source in [
        json!({"kind": "url", "url": "file:///etc/passwd"}),
        json!({"kind": "url", "url": "/etc/passwd"}),
        json!({"kind": "url", "url": url, "headers": {"Authorization": "x"}}),
        Value::Null,
    ] {
        assert!(install(&source).is_err(), "{source}");
    }
    assert_eq!(client.host.take(), Vec::<String>::new());
}

#[test]
fn a_push_needs_an_installed_app_and_the_payload_itself() {
    let client = leased();
    let payload = r#"{"aps":{"alert":"Hi"}}"#;
    let reply = client.run("push", &["Demo", payload]).unwrap();
    assert_eq!(reply["bundleId"], "com.x");
    assert_eq!(
        client.host.take(),
        [format!("simctl push RUNNING com.x - < {payload}")]
    );
    for args in [
        &["Demo"][..],
        &["Demo", "./payload.json"],
        &["Demo", "[]"],
        &["Missing", payload],
    ] {
        assert!(client.run("push", args).is_err(), "{args:?}");
    }
    assert_eq!(client.host.take(), Vec::<String>::new());
}

#[test]
fn devices_are_listed_without_a_lease() {
    let client = Client::start();
    let reply = client
        .rpc("agent_device.command", &json!({"command": "devices"}))
        .unwrap();
    let devices = reply["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 4);
    assert_eq!(
        devices[1],
        json!({"platform": "ios", "id": "RUNNING", "name": "iPhone 17", "kind": "simulator",
            "target": "mobile", "booted": true, "osVersion": "26.10"})
    );
}

#[test]
fn settings_change_the_simulator_or_the_opened_app() {
    let client = leased();
    let needs_app = client
        .run("settings", &["permission", "grant", "camera"])
        .unwrap_err();
    assert_eq!(needs_app["code"], "INVALID_ARGS");
    client.run("open", &["com.x"]).unwrap();
    client.host.take();
    for (args, expected) in [
        (
            "appearance toggle",
            &["ui RUNNING appearance", "ui RUNNING appearance light"][..],
        ),
        ("appearance dark", &["ui RUNNING appearance dark"]),
        ("text-size", &["ui RUNNING content_size"]),
        ("text-size small", &["ui RUNNING content_size small"]),
        ("locale de-DE", &["ui RUNNING locale de_DE"]),
        ("location set 1.5 -2", &["location RUNNING set 1.5,-2"]),
        ("location off", &["privacy RUNNING revoke location com.x"]),
        ("faceid match", &["biometric RUNNING match --type face"]),
        (
            "permission deny camera",
            &["privacy RUNNING revoke camera com.x"],
        ),
        (
            "permission grant photos full",
            &["privacy RUNNING grant photos com.x"],
        ),
        ("reset-keychain clear", &["keychain RUNNING reset"]),
    ] {
        let words: Vec<&str> = args.split(' ').collect();
        let reply = client.run("settings", &words).unwrap();
        assert_eq!(reply["setting"], words[0]);
        let calls: Vec<String> = expected.iter().map(|c| format!("simctl {c}")).collect();
        assert_eq!(client.host.take(), calls, "{args}");
    }
    let named = json!({"app": "com.y"});
    client
        .command('1', "settings", &["clear-app-state"], &named)
        .unwrap();
    assert_eq!(client.host.take(), ["clear com.y"]);
    for args in [
        "wifi off",
        "airplane on",
        "timezone set Europe/Berlin",
        "locale reset",
        "permission grant photos limited",
        "permission grant notifications",
        "permission grant everything",
        "text-size huge",
        "nonsense",
    ] {
        let words: Vec<&str> = args.split(' ').collect();
        assert!(client.run("settings", &words).is_err(), "{args}");
    }
    assert_eq!(client.host.take(), Vec::<String>::new());
}

#[test]
fn the_log_of_the_opened_app_is_copied_until_it_is_stopped() {
    let client = leased();
    let logs = |args: &[&str]| client.run("logs", args);
    assert_eq!(logs(&["path"]).unwrap()["active"], false);
    assert_eq!(logs(&["start"]).unwrap_err()["code"], "INVALID_ARGS");
    client.run("open", &["com.x"]).unwrap();
    let started = logs(&["start"]).unwrap();
    assert_eq!(
        (&started["started"], &started["active"]),
        (&json!(true), &json!(true))
    );
    let path = started["path"].as_str().unwrap().to_owned();
    logs(&["mark", "before", "login"]).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "Demo started\n[mark] before login\n"
    );
    let copying = || {
        let log = client.host.log.lock().unwrap();
        log.as_ref().unwrap()()
    };
    assert!(copying());
    let cleared = logs(&["clear"]).unwrap();
    assert_eq!((&cleared["sizeBytes"], copying()), (&json!(0), true));
    logs(&["stop"]).unwrap();
    assert!(!copying());
    logs(&["start"]).unwrap();
    assert!(copying());
    // The simulator was shut down.
    *client.host.log.lock().unwrap() = None;
    assert_eq!(logs(&["path"]).unwrap()["active"], false);
    logs(&["start"]).unwrap();
    assert!(copying());
    client.run("close", &[]).unwrap();
    assert!(!copying());
    fs::remove_dir_all(&client.host.folder).unwrap();
}

#[test]
fn a_gesture_puts_both_fingers_down_and_lifts_them() {
    let client = leased();
    let pinch = json!({"kind": "pinch", "scale": 2, "element": "label=Welcome"});
    assert!(client.command('1', "gesture", &[], &pinch).is_err());
    assert_eq!(client.host.take(), Vec::<String>::new());
    let pinch = json!({"kind": "pinch", "scale": 2});
    let reply = client.command('1', "gesture", &[], &pinch).unwrap();
    assert_eq!(reply["kind"], "pinch");
    let calls = client.host.take();
    assert!(calls.len() > 20 && calls.iter().all(|call| call.starts_with("/input ")));
    let drag = json!({"kind": "drag", "source": "label=Go", "destination": "label=Name",
        "sourceHoldMs": 20, "moveMs": 40});
    let reply = client.command('1', "gesture", &[], &drag).unwrap();
    assert_eq!(reply["to"], json!({"x": 170.0, "y": 320.0}));
}

#[test]
fn a_scroll_moves_the_finger_the_other_way_and_stops_at_the_target() {
    let client = leased();
    client.run("scroll", &["down", "0.5"]).unwrap();
    let calls = client.host.take();
    let swipe: Value = serde_json::from_str(calls[0].strip_prefix("/input ").unwrap()).unwrap();
    assert!(swipe["from_y"].as_f64() > swipe["to_y"].as_f64());
    let reply = client
        .command('1', "scroll", &["down"], &json!({"until": "label=Go"}))
        .unwrap();
    assert_eq!(reply["passes"], 0);
    let error = client
        .command('1', "scroll", &["down"], &json!({"until": "label=Far"}))
        .unwrap_err();
    assert_eq!(error["code"], "ELEMENT_NOT_FOUND");
    for args in [
        &["sideways"][..],
        &["down", "-1"],
        &["down", "NaN"],
        &["down", "x"],
    ] {
        assert_eq!(
            client.run("scroll", args).unwrap_err()["code"],
            "INVALID_ARGS"
        );
    }
    let path = json!({"from": {"x": 10, "y": 20}, "to": {"x": 30, "y": 40}, "count": 2,
        "pattern": "ping-pong"});
    client.host.take();
    client.command('1', "swipe", &[], &path).unwrap();
    let calls = client.host.take();
    assert!(calls[0].contains("\"from_x\":10.0") && calls[1].contains("\"from_x\":30.0"));
}

#[test]
fn hardware_commands_report_the_resulting_state() {
    let client = leased();
    assert_eq!(
        client.run("lock-screen", &["status"]).unwrap()["state"],
        "unlocked"
    );
    // This simulator never locks, and the gateway must not claim that it did.
    assert!(client.run("lock-screen", &["lock"]).is_err());
    assert_eq!(
        client.run("clipboard", &["read"]).unwrap()["text"],
        "copied"
    );
    client.host.take();
    client.run("clipboard", &["write", "h\u{e9}"]).unwrap();
    client.run("orientation", &["landscape-left"]).unwrap();
    client.run("home", &[]).unwrap();
    client.run("shake", &[]).unwrap();
    assert_eq!(
        client.run("keyboard", &["dismiss"]).unwrap()["dismissed"],
        false
    );
    let calls = client.host.take();
    assert_eq!(calls[0], "/clipboard h\u{e9}");
    assert_eq!(calls[1], "/control/orientation landscape-left");
    assert_eq!(calls[3], "/control/shake ");
    for (name, arg) in [("orientation", "up"), ("keyboard", "x"), ("clipboard", "x")] {
        assert_eq!(
            client.run(name, &[arg]).unwrap_err()["code"],
            "INVALID_ARGS"
        );
    }
}

#[test]
fn a_screenshot_is_downloaded_once() {
    let client = leased();
    let shot = client.run("screenshot", &["/tmp/x.png"]).unwrap();
    assert_eq!(
        (&shot["width"], &shot["height"]),
        (&json!(1206), &json!(2622))
    );
    let id = shot["artifacts"][0]["artifactId"].as_str().unwrap();
    let request = format!("GET /v1/agent-device/artifacts/{id}");
    let download = || client.raw(&request, &client.headers(), "");
    assert_eq!(download(), (200, PNG.to_vec()));
    assert_eq!(download().0, 404);
}

#[test]
fn video_starts_at_a_key_frame_and_ends_with_the_lease() {
    let client = leased();
    let (mut source, relayed) = UnixStream::pair().unwrap();
    *client.host.video.lock().unwrap() = Some(relayed);
    let unit = [
        &[0, 0, 0, 4, 0x67, 1, 2, 3][..],
        &[0, 0, 0, 1, 0x68],
        &[0, 0, 0, 1, 0x65],
    ]
    .concat();
    let header = FrameHeader {
        codec: VideoCodec::AvccH264,
        width: 2,
        height: 2,
        seq: 1,
        payload_len: u32::try_from(unit.len()).unwrap(),
    };
    source.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
    source.write_all(&header.encode().unwrap()).unwrap();
    source.write_all(&unit).unwrap();
    let request = format!("GET /v1/leases/{}/stream", "1".repeat(32));
    let mut viewer = client.connect(&request, &client.headers(), "");
    skip_head(&mut viewer, "200");
    let mut packet = [0; 5];
    viewer.read_exact(&mut packet).unwrap();
    assert_eq!(packet[4], 1);
    client.run("close", &[]).unwrap();
    viewer.read_to_end(&mut Vec::new()).unwrap();
}

#[test]
fn rotation_reports_the_new_screen_before_the_next_input() {
    let client = leased();
    let request = format!("GET /v1/leases/{}/input", "1".repeat(32));
    let upgrade = "Upgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    let headers = format!("{}{upgrade}", client.headers());
    let mut viewer = client.connect(&request, &headers, "");
    skip_head(&mut viewer, "101");
    assert_eq!(read_ws_frame(&mut viewer, 1024).unwrap().payload, [0x83]);
    assert_eq!(read_ws_frame(&mut viewer, 1024).unwrap().payload[0], 0x82);

    // Queue a ping behind the rotation so a periodic poll cannot hide a missed update.
    let rotate = b"\x07{\"orientation\":\"portrait\"}";
    let mut frames = vec![0x82, 0x80 | u8::try_from(rotate.len()).unwrap(), 0, 0, 0, 0];
    frames.extend_from_slice(rotate);
    frames.extend_from_slice(&[0x89, 0x80, 0, 0, 0, 0]);
    viewer.get_mut().write_all(&frames).unwrap();
    let screen = read_ws_frame(&mut viewer, 1024).unwrap();
    assert_eq!(screen.opcode, WsOpcode::Binary);
    assert_eq!(screen.payload[0], 0x82);
    let config: Value = serde_json::from_slice(&screen.payload[1..]).unwrap();
    assert_eq!(config["orientation"], "portrait");
    assert_eq!(
        read_ws_frame(&mut viewer, 1024).unwrap().opcode,
        WsOpcode::Pong
    );
    assert_eq!(client.host.take(), ["/control/orientation portrait"]);
}

#[test]
fn input_is_forwarded_and_a_held_finger_is_lifted_when_the_viewer_leaves() {
    let client = leased();
    let request = format!("GET /v1/leases/{}/input", "1".repeat(32));
    let upgrade = "Upgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    let headers = format!("{}{upgrade}", client.headers());
    let mut viewer = client.connect(&request, &headers, "");
    skip_head(&mut viewer, "101");
    let ready = read_ws_frame(&mut viewer, 1024).unwrap();
    assert_eq!(
        (ready.opcode, ready.payload),
        (WsOpcode::Binary, vec![0x83])
    );
    let screen = read_ws_frame(&mut viewer, 1024).unwrap().payload;
    let config: Value = serde_json::from_slice(&screen[1..]).unwrap();
    assert_eq!(
        (screen[0], &config["orientation"]),
        (0x82, &json!("landscape_left"))
    );

    let touch = [&[3][..], br#"{"type":"begin","x":0,"y":0.5}"#].concat();
    let mut frame = vec![0x82, 0x80 | u8::try_from(touch.len()).unwrap(), 0, 0, 0, 0];
    frame.extend_from_slice(&touch);
    viewer.get_mut().write_all(&frame).unwrap();
    let down = "/input [1, 0, 0, 0, 19, 136]";
    let deadline = Instant::now() + Duration::from_secs(5);
    while *client.host.calls.lock().unwrap() != [down] {
        assert!(Instant::now() < deadline, "the touch never arrived");
        thread::sleep(Duration::from_millis(5));
    }
    client.run("close", &[]).unwrap();
    let last = loop {
        match read_ws_frame(&mut viewer, 1024) {
            Ok(frame) if frame.opcode == WsOpcode::Close => break frame,
            Ok(_) => {}
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(last.payload, Vec::<u8>::new());
    viewer.read_to_end(&mut Vec::new()).unwrap();
    assert_eq!(client.host.take(), [down, "/input [3, 0, 0, 0, 19, 136]"]);
}

fn skip_head(reader: &mut BufReader<TcpStream>, status: &str) {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains(status), "{line}");
    while line != "\r\n" {
        line.clear();
        reader.read_line(&mut line).unwrap();
    }
}

#[test]
fn options_are_checked_before_anything_starts() {
    let parse = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        parse_options(&args)
    };
    assert_eq!(parse(&[]).unwrap().listen.to_string(), DEFAULT_LISTEN);
    let options = parse(&["--listen", "[::1]:9", "--allow-host", "Mac.ts.net"]).unwrap();
    assert_eq!(options.listen.port(), 9);
    assert!(options.allowed_hosts.contains("mac.ts.net"));
    for bad in [
        &["--listen"][..],
        &["--listen", "4710"],
        &["--port", "1"],
        &["x"],
    ] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[test]
fn the_token_is_private_and_stays_the_same() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TempDirGuard(PathBuf::from(format!(
        "/tmp/xsim-gateway-token-{}",
        std::process::id()
    )));
    let path = dir.0.join("state").join(TOKEN_FILE);
    let token = load_or_create_token(&path).unwrap();
    assert_eq!(token.len(), 64);
    assert_eq!(load_or_create_token(&path).unwrap(), token);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_or_create_token(&path).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&path, "short").unwrap();
    assert!(load_or_create_token(&path).is_err());
}

#[test]
fn pool_catalog_only_loses_models_after_last_free_phone_and_restores_on_release() {
    let client = Client::configured(true);
    client.allocate('1', "iPhone 17").unwrap();
    let choices = || client.call("GET /v1/catalog").1["platforms"][0]["modelRuntimes"].clone();
    assert_eq!(choices()["iPhone 17"], json!(["26.5", "26.10"]));
    client.allocate('2', "iPhone 17").unwrap();
    assert_eq!(choices()["iPhone 17"], json!(["26.5"]));
    client.allocate('3', "iPhone 17").unwrap();
    assert!(choices().get("iPhone 17").is_none());
    assert!(choices().get("iPad mini").is_some());
    client.allocate('4', "iPad mini").unwrap();
    assert_eq!(choices(), json!({}));
    assert_eq!(
        client
            .call(&format!("DELETE /v1/leases/{}", "1".repeat(32)))
            .0,
        200
    );
    assert_eq!(choices()["iPhone 17"], json!(["26.10"]));
}

#[test]
fn tools_are_scoped_to_the_selected_simulator() {
    let host = FakeHost(Arc::new(Recorded::default()));
    for (name, input) in [
        ("dark", ""),
        ("url", "demo://home"),
        ("launch", "com.x"),
        ("small", ""),
    ] {
        assert!(toolbox::perform(&host, "TEST", name, input).is_ok());
    }
    assert!(toolbox::perform(&host, "TEST", "url", "missing scheme").is_err());
    assert!(toolbox::perform(&host, "TEST", "unknown", "").is_err());
    assert_eq!(
        host.0.take(),
        [
            "simctl ui TEST appearance dark",
            "url demo://home",
            "launch com.x false",
            "simctl ui TEST content_size small"
        ]
    );
}

#[test]
fn secondary_tools_select_only_known_targets() {
    let host = FakeHost(Arc::new(Recorded::default()));
    for (name, input) in [
        ("location", "-33.5, 120"),
        ("reset-location", ""),
        ("grant", "camera"),
        ("face-fail", ""),
        ("push", "Hello"),
        ("relaunch", ""),
        ("terminate-now", ""),
        ("disabled", ""),
        ("clipboard", "A"),
    ] {
        assert!(
            toolbox::perform(&host, "TEST", name, input).is_ok(),
            "{name}"
        );
    }
    for value in ["91,0", "NaN,1", "1,189", "1,2,3", ""] {
        assert!(toolbox::perform(&host, "TEST", "location", value).is_err());
    }
    assert_eq!(
        host.0.take(),
        [
            "simctl location TEST set -33.5,120",
            "simctl location TEST clear",
            "simctl privacy TEST grant camera com.x",
            "simctl biometric TEST nonmatch --type face",
            r#"simctl push TEST com.x - < {"aps":{"alert":"Hello"}}"#,
            "launch com.x true",
            "terminate com.x",
            "simctl ui TEST increase_contrast disabled",
            "/clipboard A"
        ]
    );
}

#[test]
fn controls_require_explicit_opt_in() {
    assert!(!parse_options(&[]).unwrap().controls);
    assert!(parse_options(&["--controls".into()]).unwrap().controls);
    assert!(parse_options(&["--controls=no".into()]).is_err());
    let client = leased();
    client.allocate('2', "iPhone 17").unwrap();
    assert_eq!(
        client.call("GET /v1/catalog").1["platforms"][0]["modelRuntimes"]["iPhone 17"],
        json!(["26.5", "26.10"])
    );
}

#[test]
fn docked_controls_return_touches_to_the_app_after_rotating_back() {
    let host = FakeHost(Arc::new(Recorded::default()));
    *host.0.orientation.lock().unwrap() = Some("portrait".to_owned());
    let pool = LeasePool::default();
    let (lease, _) = pool
        .allocate(
            lease::tests::owner('1'),
            None,
            vec![simulator("TEST")],
            Instant::now(),
        )
        .unwrap();
    let _viewer = controls::Viewer::start(&lease);
    let mut frames = Vec::new();
    let mut touch = |phase: &str, x: f64, y: f64| {
        let body = json!({"type":phase,"x":x,"y":y}).to_string();
        let len = u8::try_from(body.len() + 1).unwrap();
        frames.extend([0x82, 0x80 | len, 0, 0, 0, 0, 3]);
        frames.extend(body.bytes());
    };
    // Drag from the status bar to the left edge, then use the new dock.
    touch("begin", 0.705, 0.03);
    touch("move", 0.15, 0.5);
    touch("end", 0.06, 0.5);
    let dock = (0.06, 0.5);
    for (x, y) in [
        dock,
        (0.69, 0.33), // Tools
        (0.5, 0.52),  // Dark
        dock,
        (0.23, 0.41), // Landscape left
        dock,
        (0.31, 0.5), // Portrait in the rotated menu
        dock,
        (0.86, 0.33), // Close
        (0.5, 0.5),   // Only this tap should reach the app.
    ] {
        touch("begin", x, y);
        touch("end", x, y);
    }
    frames.extend([0x88, 0x80, 0, 0, 0, 0]);
    let (mut writer, _reader) = UnixStream::pair().unwrap();
    stream::relay_input(&host, &lease, "test", &mut frames.as_slice(), &mut writer).unwrap();
    assert_eq!(
        host.0.take(),
        [
            "simctl ui TEST appearance dark",
            "/control/orientation landscape-left",
            "/control/orientation portrait",
            "/input [1, 0, 19, 136, 19, 136]",
            "/input [3, 0, 19, 136, 19, 136]",
        ]
    );
}

#[test]
fn an_unavailable_overlay_never_steals_a_tap() {
    let client = Client::configured(true);
    client.allocate('1', "iPhone 17").unwrap();
    let request = format!("GET /v1/leases/{}/input", "1".repeat(32));
    let headers = format!(
        "{}Upgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
        client.headers()
    );
    let mut viewer = client.connect(&request, &headers, "");
    skip_head(&mut viewer, "101");
    for _ in 0..2 {
        drop(read_ws_frame(&mut viewer, 1024).unwrap());
    }
    // A tap where the launcher would be, with no usable shared display ring.
    for phase in ["begin", "end"] {
        let mut touch = vec![3];
        touch.extend(json!({"type":phase,"x":0.7,"y":0.03}).to_string().bytes());
        let mut frame = vec![0x82, 0x80 | u8::try_from(touch.len()).unwrap(), 0, 0, 0, 0];
        frame.extend(touch);
        viewer.get_mut().write_all(&frame).unwrap();
    }
    viewer
        .get_mut()
        .write_all(&[0x88, 0x80, 0, 0, 0, 0])
        .unwrap();
    viewer.read_to_end(&mut Vec::new()).unwrap();
    assert_eq!(
        client.host.take(),
        [
            "/input [1, 0, 27, 88, 1, 44]",
            "/input [3, 0, 27, 88, 1, 44]"
        ]
    );
}
