// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use xsim_serve::config::{AudioBackendKind, LogVerbosity, ServeConfig};
use xsim_serve::server::ServeHandle;
use xsim_serve::web_inspector::WebInspectorHub;

#[cfg(test)]
fn guest(path: &Path, pid: u32) -> thread::JoinHandle<()> {
    let mut socket = UnixStream::connect(path).unwrap();
    writeln!(socket, "{}", json!({"op":"hello","pid":pid})).unwrap();
    thread::spawn(move || {
        let reader = BufReader::new(socket.try_clone().unwrap());
        let tid = format!("wv-{pid}-0");
        for line in reader.lines() {
            let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let id = &req["req_id"];
            if req["op"] != "targets" {
                assert_eq!(req["target_id"], tid);
            }
            let result = match req["op"].as_str().unwrap() {
                "targets" => {
                    json!([{"target_id":tid,"app_id":format!("test.{pid}"),"kind":"page"}])
                }
                "eval" if req["expression"] == "throw 1" => {
                    writeln!(socket, "{}", json!({"req_id":id,"error":"JS exception"})).unwrap();
                    continue;
                }
                "eval" => json!({"pid":pid,"value":42}),
                "dom" => json!({"root":{"nodeName":"HTML","depth":req["depth"]}}),
                "navigate" => json!({"url":req["url"]}),
                "console" => json!({"messages":["message"]}),
                op => panic!("unexpected operation {op}"),
            };
            writeln!(socket, "{}", json!({"req_id":id,"result":result})).unwrap();
        }
    })
}

#[cfg(test)]
fn exchange(mut socket: UnixStream, method: &str, params: &Value) -> Value {
    socket
        .set_read_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    let req = json!({"jsonrpc":"2.0","id":"client","method":method,"params":params}).to_string();
    socket
        .write_all(&u32::try_from(req.len()).unwrap().to_be_bytes())
        .unwrap();
    socket.write_all(req.as_bytes()).unwrap();
    let mut header = [0; 4];
    socket.read_exact(&mut header).unwrap();
    let mut body = vec![0; u32::from_be_bytes(header) as usize];
    socket.read_exact(&mut body).unwrap();
    let reply: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["id"], "client");
    reply
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test owns its unique temporary Unix socket"
)]
fn multiplex_apps_over_one_socket() {
    let path = std::env::temp_dir().join(format!("xsim-wir-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    let hub = Arc::new(WebInspectorHub::default());
    let shutdown = Arc::new(AtomicBool::new(false));
    let accept = {
        let service = Arc::clone(&hub);
        let stop = Arc::clone(&shutdown);
        thread::spawn(move || service.run_accept_loop(&listener, &stop))
    };
    let rpc = |method, params| exchange(UnixStream::connect(&path).unwrap(), method, &params);
    assert!(rpc("DOM.getDocument", json!({}))["error"].is_object());
    let guests = [guest(&path, 20), guest(&path, 10)];
    let start = Instant::now();
    while hub.client_count() != 2 {
        assert!(start.elapsed() < Duration::from_secs(3));
        thread::yield_now();
    }
    assert_eq!(
        rpc("Target.getTargets", json!({}))["result"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    for (id, pid) in [(Value::Null, 10), (json!("wv-20-0"), 20)] {
        let res = rpc(
            "Runtime.evaluate",
            json!({"targetId":id,"expression":"21*2"}),
        );
        assert_eq!(res["result"], json!({"pid":pid,"value":42}));
    }
    let err = rpc("Runtime.evaluate", json!({"expression":"throw 1"}));
    assert_eq!(err["error"]["message"], "JS exception");
    assert_eq!(
        rpc("DOM.getDocument", json!({"depth":3}))["result"]["root"]["depth"],
        3
    );
    assert_eq!(
        rpc("Page.navigate", json!({"url":"about:blank"}))["result"]["url"],
        "about:blank"
    );
    assert_eq!(
        rpc("Console.getMessages", json!({}))["result"]["messages"][0],
        "message"
    );
    assert!(rpc("DOM.getDocument", json!({"targetId":"wv-20-99"}))["error"].is_object());
    assert_eq!(rpc("Runtime.evaluate", json!({}))["error"]["code"], -32602);
    assert_eq!(rpc("other", json!({}))["error"]["code"], -32601);
    shutdown.store(true, Ordering::Release);
    drop(UnixStream::connect(&path));
    accept.join().unwrap();
    for handle in guests {
        handle.join().unwrap();
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn rejects_oversized_and_invalid_frames() {
    let hub = WebInspectorHub::default();
    for bytes in [
        b"junk".as_slice(),
        &0u32.to_be_bytes(),
        &0x00ff_ffffu32.to_be_bytes(),
        b"{}\n",
    ] {
        let (mut peer, socket) = UnixStream::pair().unwrap();
        peer.write_all(bytes).unwrap();
        assert!(hub.handle_connection(&socket).is_err());
        assert_eq!(hub.client_count(), 0);
    }
}

#[test]
fn unresponsive_guest_returns_a_bounded_rpc_error() {
    let hub = Arc::new(WebInspectorHub::default());
    let (mut app, guest) = UnixStream::pair().unwrap();
    let reader = {
        let service = Arc::clone(&hub);
        thread::spawn(move || service.handle_connection(&guest))
    };
    app.write_all(b"{\"op\":\"hello\",\"pid\":7}\n").unwrap();
    let start = Instant::now();
    while hub.client_count() == 0 {
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::yield_now();
    }
    let (client, server) = UnixStream::pair().unwrap();
    let worker = {
        let service = Arc::clone(&hub);
        thread::spawn(move || service.handle_connection(&server))
    };
    let result = exchange(client, "Console.getMessages", &json!({"targetId":"wv-7-0"}));
    assert_eq!(result["error"]["code"], -32000);
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
    let mut request = String::new();
    BufReader::new(app).read_line(&mut request).unwrap();
    assert!(request.contains("targets"));
    worker.join().unwrap().unwrap();
    reader.join().unwrap().unwrap();
    assert_eq!(hub.client_count(), 0);
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "test owns its unique temporary socket directory"
)]
fn start_inspector(tag: &str) -> (ServeHandle, SocketAddr, PathBuf) {
    let dir = std::env::temp_dir().join(format!("xsim-wir-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).unwrap();
    let wi_sock = dir.join("webinspector.sock");
    let cfg = ServeConfig {
        display_socket: dir.join("display.sock"),
        input_socket: dir.join("input.sock"),
        shm_path: None,
        serve_socket: Some(dir.join("serve.sock")),
        prefetch_dyld_dir: None,
        http_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        ffmpeg_bin: PathBuf::from("ffmpeg"),
        verbosity: LogVerbosity::Quiet,
        a11y_socket: None,
        audio_socket: None,
        webinspector_socket: Some(wi_sock),
        mdns_socket: None,
        audio_backend: AudioBackendKind::Null,
        control: None,
    };
    let handle = ServeHandle::start(&cfg).unwrap();
    let addr = handle.bound_http_addr().unwrap();
    (handle, addr, dir)
}

#[cfg(test)]
fn wait_for_app(addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ready = false;
    while Instant::now() < deadline {
        let mut http = TcpStream::connect(addr).unwrap();
        http.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut raw = String::new();
        http.read_to_string(&mut raw).unwrap();
        if let Some((_, body)) = raw.split_once("\r\n\r\n")
            && serde_json::from_str::<Value>(body).is_ok_and(|h| h["webinspector_clients"] == 1)
        {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        ready,
        "expected /health to report webinspector_clients == 1"
    );
}

#[test]
fn serve_handle_binds_routes_and_cleans_webinspector_socket() {
    let (handle, addr, dir) = start_inspector("serve");
    let wi_sock = dir.join("webinspector.sock");
    let app = guest(&wi_sock, 42);
    wait_for_app(addr);
    let reply = exchange(
        UnixStream::connect(&wi_sock).unwrap(),
        "Runtime.evaluate",
        &json!({"targetId": "wv-42-0", "expression": "1+1"}),
    );
    assert_eq!(reply["result"]["pid"], 42);
    assert_eq!(reply["result"]["value"], 42);

    handle.shutdown();
    app.join().unwrap();
    assert!(!wi_sock.exists());
    drop(std::fs::remove_dir_all(&dir));
}

const WEB_TEXT: &str = "\"'); throw 1; // \\ ` ${bad} \n\t\u{2028}\u{1f680}\u{627}";

#[cfg(test)]
fn post_web_text(addr: SocketAddr, text: &str, status: u16) -> Value {
    let body = json!({"type":"text","mode":"web","text":text}).to_string();
    let mut http = TcpStream::connect(addr).unwrap();
    http.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    write!(http, "POST /input HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut response = String::new();
    http.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
    serde_json::from_str(body).unwrap()
}

#[cfg(test)]
fn verify_web_expression(script: &str) {
    for fragment in [
        "document.activeElement",
        "HTMLInputElement",
        "HTMLTextAreaElement",
        "field.readOnly",
        "field.setRangeText(",
        "field.isContentEditable",
        "window.getSelection()",
        "range.deleteContents()",
        "document.createTextNode(text)",
        "new Event('input', {bubbles: true})",
        "new Event('change', {bubbles: true})",
    ] {
        assert!(script.contains(fragment), "{fragment}");
    }
    assert!(!script.contains("innerHTML"));
    let (_, argument) = script.rsplit_once("})(").unwrap();
    let literal = argument.strip_suffix(')').unwrap();
    assert_eq!(literal, serde_json::to_string(WEB_TEXT).unwrap());
    assert_eq!(serde_json::from_str::<String>(literal).unwrap(), WEB_TEXT);
}

#[cfg(test)]
fn web_text_guest(path: &Path) -> thread::JoinHandle<()> {
    let mut app = UnixStream::connect(path).unwrap();
    writeln!(app, "{}", json!({"op":"hello","pid":73})).unwrap();
    thread::spawn(move || {
        let mut requests = BufReader::new(app.try_clone().unwrap()).lines();
        for result in [None, Some(json!(true)), Some(json!(false)), Some(json!(42))] {
            let req: Value = serde_json::from_str(&requests.next().unwrap().unwrap()).unwrap();
            assert_eq!(req["op"], "targets");
            let pages = if result.is_none() {
                json!([])
            } else {
                json!([{"target_id":"wv-73-0"}])
            };
            writeln!(app, "{}", json!({"req_id":req["req_id"],"result":pages})).unwrap();
            let Some(result) = result else { continue };
            let eval: Value = serde_json::from_str(&requests.next().unwrap().unwrap()).unwrap();
            assert_eq!(eval["op"], "eval");
            assert_eq!(eval["target_id"], "wv-73-0");
            verify_web_expression(eval["expression"].as_str().unwrap());
            writeln!(app, "{}", json!({"req_id":eval["req_id"],"result":result})).unwrap();
        }
    })
}

#[test]
fn web_text_requires_an_editable_target_and_positive_confirmation() {
    let (handle, addr, dir) = start_inspector("text");
    let unavailable = json!({"error":"web_target_unavailable"});
    assert_eq!(post_web_text(addr, WEB_TEXT, 503), unavailable);
    let app = web_text_guest(&dir.join("webinspector.sock"));
    wait_for_app(addr);
    assert_eq!(post_web_text(addr, "", 400), json!({"error":"empty_text"}));
    assert_eq!(post_web_text(addr, WEB_TEXT, 503), unavailable);
    assert_eq!(
        post_web_text(addr, WEB_TEXT, 200),
        json!({"ok":true,"forwarded":0})
    );
    assert_eq!(
        post_web_text(addr, WEB_TEXT, 409),
        json!({"error":"web_field_not_editable"})
    );
    assert_eq!(
        post_web_text(addr, WEB_TEXT, 502),
        json!({"error":"web_evaluation_failed"})
    );
    handle.shutdown();
    app.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
