#![forbid(unsafe_code)]
//! One Unix socket for persistent guest NDJSON streams and one-shot WIR clients.
//! Guests introduce themselves with {"op":"hello","pid":...}. Replies echo the
//! hub's `req_id` and carry either a JSON result or an error string.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const MAX_FRAME: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 256;
const TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_RESERVE: Duration = Duration::from_millis(250);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

fn send(mut stream: &UnixStream, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        let n = stream.write(bytes)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = bytes.get(n..).ok_or(io::ErrorKind::InvalidData)?;
    }
    Ok(())
}

fn receive(mut stream: &UnixStream, mut bytes: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let n = stream.read(bytes)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        bytes = bytes.get_mut(n..).ok_or(io::ErrorKind::InvalidData)?;
    }
    Ok(())
}

fn read_guest(reader: &mut BufReader<&UnixStream>, mut line: Vec<u8>) -> io::Result<Value> {
    reader
        .take(MAX_FRAME as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if line.len() > MAX_FRAME || line.last() != Some(&b'\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&line).map_err(Into::into)
}

#[derive(Debug)]
struct Guest {
    stream: UnixStream,
    writer: Mutex<()>,
    pending: Mutex<BTreeMap<u64, mpsc::Sender<Value>>>,
}

impl Guest {
    fn call(&self, seq: u64, mut req: Value, deadline: Instant) -> Result<Value, String> {
        req.as_object_mut()
            .ok_or("invalid request")?
            .insert("req_id".into(), json!(seq));
        let bytes = format!("{req}\n");
        if bytes.len() > MAX_FRAME {
            return Err("request too large".into());
        }
        let (tx, rx) = mpsc::channel();
        {
            let _guard = self.writer.try_lock().map_err(|_| "guest busy")?;
            lock(&self.pending).insert(seq, tx);
            if let Err(e) = send(&self.stream, bytes.as_bytes(), deadline) {
                lock(&self.pending).remove(&seq);
                drop(self.stream.shutdown(Shutdown::Both));
                return Err(format!("write to guest: {e}"));
            }
        }
        let reply = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        lock(&self.pending).remove(&seq);
        let mut reply = reply.map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => "guest response timed out",
            mpsc::RecvTimeoutError::Disconnected => "guest disconnected",
        })?;
        if let Some(err) = reply.get("error") {
            return Err(err.as_str().unwrap_or("invalid guest error").to_owned());
        }
        reply
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(|| "missing guest result".into())
    }
}

/// The guest returns the JavaScript result directly. Only a true result confirms
/// insertion. Keep the argument outside the function body as a JSON literal.
const INSERT_TEXT: &str = r"(text => {
    const field = document.activeElement;
    if (!field) return false;
    if (field instanceof HTMLTextAreaElement || field instanceof HTMLInputElement) {
        if (field.readOnly || field.matches(':disabled')) return false;
        if (field.selectionStart !== null) {
            field.setRangeText(text, field.selectionStart, field.selectionEnd, 'end');
        } else if (field.type === 'email') {
            field.value += text;
        } else {
            return false;
        }
    } else if (field.isContentEditable) {
        const selection = window.getSelection();
        if (!selection) return false;
        let range;
        if (selection.rangeCount) {
            range = selection.getRangeAt(0);
            if (!field.contains(range.commonAncestorContainer)) return false;
            range.deleteContents();
        } else {
            range = document.createRange();
            range.selectNodeContents(field);
            range.collapse(false);
        }
        const node = document.createTextNode(text);
        range.insertNode(node);
        range.setStartAfter(node);
        range.collapse(true);
        selection.removeAllRanges();
        selection.addRange(range);
    } else {
        return false;
    }
    field.dispatchEvent(new Event('input', {bubbles: true}));
    field.dispatchEvent(new Event('change', {bubbles: true}));
    return true;
})";

#[derive(Debug)]
pub(crate) enum WebTextError {
    NoTarget,
    NotEditable,
    EvaluationFailed,
}

/// Guest registry for a single booted simulator.
#[derive(Debug, Default)]
pub struct WebInspectorHub {
    guests: Mutex<BTreeMap<u32, Arc<Guest>>>,
    sequence: AtomicU64,
    connections: AtomicUsize,
}

impl WebInspectorHub {
    /// Use the same first target and deadline as an untargeted `Runtime.evaluate`.
    /// Do not retry another page after an ambiguous response to a mutating call.
    pub(crate) fn insert_text(&self, text: &str) -> Result<(), WebTextError> {
        let literal = serde_json::to_string(text).map_err(|_| WebTextError::EvaluationFailed)?;
        let params = json!({"expression": format!("{INSERT_TEXT}({literal})")});
        match self.route("eval", &params, Instant::now() + TIMEOUT) {
            Ok(Some(Value::Bool(true))) => Ok(()),
            Ok(Some(Value::Bool(false))) => Err(WebTextError::NotEditable),
            Ok(None) => Err(WebTextError::NoTarget),
            _ => Err(WebTextError::EvaluationFailed),
        }
    }

    /// Count registered app processes, including apps with no current web view.
    #[must_use]
    pub fn client_count(&self) -> usize {
        lock(&self.guests).len()
    }

    /// Run on a blocking listener. Wake accept with a local connection after
    /// setting shutdown. Closing the guest streams unblocks all reader threads.
    pub fn run_accept_loop(self: &Arc<Self>, listener: &UnixListener, shutdown: &AtomicBool) {
        while !shutdown.load(Ordering::Acquire) {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            if self.connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
                self.connections.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let hub = Arc::clone(self);
            if thread::Builder::new()
                .spawn(move || {
                    drop(hub.handle_connection(&stream));
                    hub.connections.fetch_sub(1, Ordering::Relaxed);
                })
                .is_err()
            {
                self.connections.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let guests = std::mem::take(&mut *lock(&self.guests));
        for guest in guests.into_values() {
            drop(guest.stream.shutdown(Shutdown::Both));
        }
    }

    /// Handle a guest until EOF or a single length-prefixed client exchange.
    ///
    /// # Errors
    /// Invalid framing, registration or socket I/O.
    pub fn handle_connection(&self, stream: &UnixStream) -> io::Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        let mut first = [0];
        receive(stream, &mut first, deadline)?;
        match first {
            [b'{'] => self.register(stream),
            [0] => self.client(stream, deadline),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn register(&self, stream: &UnixStream) -> io::Result<()> {
        let mut reader = BufReader::new(stream);
        let hello = read_guest(&mut reader, vec![b'{'])?;
        if hello.get("op").and_then(Value::as_str) != Some("hello") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let pid = hello
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0)
            .ok_or(io::ErrorKind::InvalidData)?;
        stream.set_read_timeout(None)?;
        let guest = Arc::new(Guest {
            stream: stream.try_clone()?,
            writer: Mutex::default(),
            pending: Mutex::default(),
        });
        let previous = lock(&self.guests).insert(pid, Arc::clone(&guest));
        if let Some(old) = previous {
            drop(old.stream.shutdown(Shutdown::Both));
        }
        while let Ok(reply) = read_guest(&mut reader, Vec::new()) {
            let Some(id) = reply.get("req_id").and_then(Value::as_u64) else {
                break;
            };
            let sender = lock(&guest.pending).remove(&id);
            if let Some(tx) = sender {
                drop(tx.send(reply));
            }
        }
        lock(&self.guests).retain(|_, item| !Arc::ptr_eq(item, &guest));
        lock(&guest.pending).clear();
        Ok(())
    }

    fn client(&self, stream: &UnixStream, deadline: Instant) -> io::Result<()> {
        let mut header = [0; 4];
        receive(
            stream,
            header.get_mut(1..).ok_or(io::ErrorKind::InvalidData)?,
            deadline,
        )?;
        let len = u32::from_be_bytes(header) as usize;
        if !(1..=MAX_FRAME).contains(&len) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut body = vec![0; len];
        receive(stream, &mut body, deadline)?;
        let response = match serde_json::from_slice::<Value>(&body) {
            Ok(req) => self.rpc(
                &req,
                deadline.checked_sub(REPLY_RESERVE).unwrap_or(deadline),
            ),
            Err(_) => failure(&Value::Null, -32700, "invalid JSON"),
        };
        let mut bytes = serde_json::to_vec(&response)?;
        if bytes.len() > MAX_FRAME {
            let id = response.get("id").unwrap_or(&Value::Null);
            bytes = serde_json::to_vec(&failure(id, -32000, "response too large"))?;
            if bytes.len() > MAX_FRAME {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        let size = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidData)?;
        send(stream, &size.to_be_bytes(), deadline)?;
        send(stream, &bytes, deadline)
    }

    fn rpc(&self, req: &Value, deadline: Instant) -> Value {
        let id = req.get("id").unwrap_or(&Value::Null);
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            return failure(id, -32600, "missing method");
        };
        if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return failure(id, -32600, "expected JSON-RPC 2.0");
        }
        let params = req.get("params").unwrap_or(&Value::Null);
        let op = match method {
            "Target.getTargets" => "targets",
            "Runtime.evaluate" => "eval",
            "DOM.getDocument" => "dom",
            "Page.navigate" => "navigate",
            "Console.getMessages" => "console",
            _ => return failure(id, -32601, "unknown inspector method"),
        };
        if (!params.is_null() && !params.is_object())
            || params
                .get("targetId")
                .is_some_and(|v| !v.is_null() && !v.is_string())
            || (op == "eval" && !params.get("expression").is_some_and(Value::is_string))
            || (op == "navigate" && !params.get("url").is_some_and(Value::is_string))
            || (op == "dom"
                && params
                    .get("depth")
                    .is_some_and(|v| v.as_u64().is_none_or(|n| n > 64)))
        {
            return failure(id, -32602, "invalid inspector parameters");
        }
        match self.route(op, params, deadline) {
            Ok(Some(result)) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Ok(None) => failure(id, -32000, "no matching WebKit target"),
            Err(err) => failure(id, -32000, &err),
        }
    }

    fn route(&self, op: &str, params: &Value, deadline: Instant) -> Result<Option<Value>, String> {
        let guests = lock(&self.guests).clone();
        let requested = params.get("targetId").and_then(Value::as_str);
        let mut targets = Vec::new();
        let mut total = 0;
        for (pid, guest) in guests {
            let prefix = format!("wv-{pid}-");
            if op != "targets" && requested.is_some_and(|id| !id.starts_with(&prefix)) {
                continue;
            }
            let list = guest.call(self.next_id(), json!({"op":"targets"}), deadline)?;
            for item in list.as_array().ok_or("invalid guest target list")? {
                let id = item
                    .get("target_id")
                    .and_then(Value::as_str)
                    .filter(|s| s.starts_with(&prefix))
                    .ok_or("invalid guest target id")?;
                total += item.to_string().len() + 1;
                if total > MAX_FRAME {
                    return Err("target list too large".into());
                }
                if op == "targets" {
                    targets.push(item.clone());
                } else if requested.is_none_or(|s| s == id) {
                    let request = json!({"op":op,"target_id":id,"expression":params.get("expression"),
                        "url":params.get("url"),"depth":params.get("depth").and_then(Value::as_u64).unwrap_or(4)});
                    return guest.call(self.next_id(), request, deadline).map(Some);
                }
            }
        }
        if op == "targets" {
            Ok(Some(Value::Array(targets)))
        } else {
            Ok(None)
        }
    }

    fn next_id(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed) + 1
    }
}

fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
