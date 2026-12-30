//! `xsim gateway`: lends this host's simulators to clients of the Simlock gateway protocol.
//!
//! T3 Code speaks that protocol to a pool of devices. The gateway answers for all simulators of
//! this host, because a client asks for a model and not for a particular simulator. A client
//! needs the token of this host, and controls a simulator only while it holds its lease.

mod agent;
mod alert;
mod controls;
mod device;
mod gesture;
mod lease;
mod logs;
mod native;
mod query;
mod rpc;
mod screen;
mod simulators;
mod stream;
#[cfg(test)]
mod tests;
mod toolbox;
mod touch;
mod upload;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufReader, ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_serve::auth::ct_eq;
use xsim_serve::http::{
    BidirStream, HttpRequest, RequestReader, parse_http_head, read_http_body, write_http_bytes_mode,
};
use xsim_simctl::control::Controls;
use xsim_simctl::execute::SimctlContext;

use crate::{CliOutcome, EXIT_USAGE};
use lease::LeasePool;
use simulators::{HostSimulators, Simulator, Simulators};
use upload::Upload;

const DEFAULT_LISTEN: &str = "127.0.0.1:4710";
const USAGE: &str =
    "usage: xsim gateway [--listen <address:port>] [--allow-host <name>]... [--controls] [--show-token]

Lends the simulators of this computer to T3 Code and other clients of the Simlock
gateway protocol. Runs until it is stopped. Simulators keep running and keep their
data when a client is done with them.

  --listen <address:port>  Where to listen (default 127.0.0.1:4710)
  --allow-host <name>      Another host name that clients use, such as one of an
                           HTTPS proxy in front of the gateway
  --controls               Show floating controls on shared-memory video streams
  --show-token             Print the token that clients need, and exit
";
const TOKEN_FILE: &str = "gateway-token";
const TOKEN_BYTES: usize = 32;
const MAX_CONNECTIONS: usize = 64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the next part of an upload may take.
const UPLOAD_PART_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
struct Options {
    listen: SocketAddr,
    allowed_hosts: BTreeSet<String>,
    show_token: bool,
    controls: bool,
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut listen = DEFAULT_LISTEN.to_owned();
    let mut options = Options {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        allowed_hosts: BTreeSet::new(),
        show_token: false,
        controls: false,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--listen" => listen = value()?,
            "--allow-host" => {
                options.allowed_hosts.insert(value()?.to_ascii_lowercase());
            }
            "--controls" => options.controls = true,
            "--show-token" => options.show_token = true,
            other => return Err(format!("unknown option {other}")),
        }
    }
    options.listen = listen
        .parse()
        .map_err(|_| format!("{listen} is not an address with a port, such as {DEFAULT_LISTEN}"))?;
    Ok(options)
}

/// Run `xsim gateway`. Returns only when it could not start, or for the short options.
pub(crate) fn handle_gateway(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
) -> CliOutcome {
    let outcome = |exit_code, stdout, stderr| CliOutcome {
        exit_code,
        stdout,
        stderr,
    };
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return outcome(0, USAGE.to_owned(), String::new());
    }
    let options = match parse_options(args) {
        Ok(options) => options,
        Err(e) => return outcome(EXIT_USAGE, String::new(), format!("{e}\n{USAGE}")),
    };
    let start = || {
        let paths = XsimPaths::from_env_map(env_vars).map_err(|e| e.to_string())?;
        let token_path = paths.state_dir.join(TOKEN_FILE);
        let token = load_or_create_token(&token_path)?;
        if options.show_token {
            return Ok(format!("{token}\n"));
        }
        let host = HostSimulators(SimctlContext {
            paths,
            engine,
            env_vars: env_vars.clone(),
            stdin_bytes: None,
        });
        let listener = TcpListener::bind(options.listen)
            .map_err(|e| format!("cannot listen on {}: {e}", options.listen))?;
        let address = listener.local_addr().map_err(|e| e.to_string())?;
        announce(address, &token_path);
        let leases = LeasePool::new(Some(Controls::new(&host.0.paths)));
        let mut gateway = Gateway::new(Box::new(host), token, address, options.allowed_hosts);
        gateway.leases = leases;
        if options.controls {
            native::font()?;
            gateway.controls = true;
        }
        Err(serve(&listener, &Arc::new(gateway)))
    };
    match start() {
        Ok(stdout) => outcome(0, stdout, String::new()),
        Err(e) => outcome(1, String::new(), format!("xsim gateway: {e}\n")),
    }
}

fn announce(address: SocketAddr, token_path: &Path) {
    let mut text = format!(
        "xsim gateway: listening on http://{address}\n\
         xsim gateway: clients need the token in {} (xsim gateway --show-token prints it)\n",
        token_path.display()
    );
    if !address.ip().is_loopback() {
        text.push_str(
            "xsim gateway: other computers can reach this address, and plain HTTP does not hide \
             the token. Prefer an HTTPS proxy in front of a loopback address.\n",
        );
    }
    drop(io::stderr().write_all(text.as_bytes()));
}

/// The token stays the same across restarts, so that clients can keep it.
fn load_or_create_token(path: &Path) -> Result<String, String> {
    let shown = path.display();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let created = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    match created {
        Ok(mut file) => {
            let token = random_token().map_err(|e| format!("read /dev/urandom: {e}"))?;
            file.write_all(token.as_bytes())
                .map_err(|e| format!("write {shown}: {e}"))?;
            return Ok(token);
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create {shown}: {e}")),
    }
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("read {shown}: {e}"))?;
    if !metadata.is_file() || metadata.mode() & 0o077 != 0 {
        return Err(format!(
            "{shown} has to be a file that only you can read. Delete it to get a new token."
        ));
    }
    let token = fs::read_to_string(path).map_err(|e| format!("read {shown}: {e}"))?;
    let token = token.trim();
    if token.len() == TOKEN_BYTES * 2 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(token.to_owned())
    } else {
        Err(format!(
            "{shown} holds no usable token. Delete it to get a new one."
        ))
    }
}

fn random_token() -> io::Result<String> {
    let mut bytes = [0_u8; TOKEN_BYTES];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let digits = bytes.iter().flat_map(|byte| [byte >> 4, byte & 0xf]);
    Ok(digits
        .filter_map(|digit| char::from_digit(digit.into(), 16))
        .collect())
}

/// Everything that connections share.
struct Gateway {
    host: Box<dyn Simulators>,
    leases: LeasePool,
    token: String,
    address: SocketAddr,
    allowed_hosts: BTreeSet<String>,
    controls: bool,
    connections: AtomicUsize,
}

/// A complete answer. Streams write their own.
struct Reply {
    status: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Reply {
    fn json(status: &'static str, body: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.to_string().into_bytes(),
        }
    }

    fn ok(body: &Value) -> Self {
        Self::json("200 OK", body)
    }

    fn error(status: &'static str, message: &str) -> Self {
        Self::json(status, &json!({"error": message}))
    }

    fn not_found() -> Self {
        Self::error("404 Not Found", "not found")
    }
}

impl Gateway {
    fn new(
        host: Box<dyn Simulators>,
        token: String,
        address: SocketAddr,
        allowed_hosts: BTreeSet<String>,
    ) -> Self {
        Self {
            host,
            leases: LeasePool::default(),
            token,
            address,
            allowed_hosts,
            controls: false,
            connections: AtomicUsize::new(0),
        }
    }

    /// Whether `authority` names this gateway. A web page that points its own name at this
    /// address does not pass.
    fn is_own_name(&self, authority: &str) -> bool {
        let authority = authority.to_ascii_lowercase();
        let name = authority
            .rsplit_once(':')
            .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
            .map_or(authority.as_str(), |(name, _)| name);
        let port = self.address.port();
        authority == self.address.to_string()
            || self.allowed_hosts.contains(name)
            || ["127.0.0.1", "localhost", "[::1]"]
                .iter()
                .any(|own| authority == format!("{own}:{port}"))
    }

    fn authorize(&self, request: &HttpRequest) -> Result<(), Reply> {
        let header = |name: &str| request.headers.get(name).map(String::as_str);
        let origin = header("origin").map(|origin| {
            origin
                .split_once("://")
                .map_or(origin, |(_, authority)| authority)
        });
        if !header("host").is_some_and(|host| self.is_own_name(host))
            || origin.is_some_and(|origin| !self.is_own_name(origin))
        {
            return Err(Reply::error(
                "403 Forbidden",
                "unknown host name; start the gateway with --allow-host <name> to accept it",
            ));
        }
        let token = header("authorization").and_then(|value| value.strip_prefix("Bearer "));
        if token.is_some_and(|token| ct_eq(token.as_bytes(), self.token.as_bytes())) {
            Ok(())
        } else {
            Err(Reply::error("401 Unauthorized", "missing or wrong token"))
        }
    }

    /// Answer every request that is not a stream.
    fn answer(&self, request: &HttpRequest) -> Reply {
        let route: Vec<&str> = request.path.trim_start_matches('/').split('/').collect();
        match (request.method.as_str(), route.as_slice()) {
            ("GET", ["v1", "identity"]) => Reply::ok(&json!({"name": "xsim", "role": "agent"})),
            ("GET", ["v1", "catalog"]) => match self.host.list() {
                Ok(mut simulators) => {
                    if self.controls {
                        self.leases.retain_free(&mut simulators);
                    }
                    Reply::ok(&catalog(&simulators))
                }
                Err(e) => Reply::error("500 Internal Server Error", &e),
            },
            // Enrolled phones would be here. Simulators are in the catalog.
            ("GET", ["v1", "status"]) => Reply::ok(&json!({"devices": []})),
            ("GET", ["v1", "agent-device", "health"]) => Reply::ok(&json!({"ok": true})),
            ("POST", ["v1", "agent-device", "rpc"]) => {
                rpc::answer(self.host.as_ref(), &self.leases, &request.body)
                    .map_or_else(|e| Reply::error("400 Bad Request", &e), |v| Reply::ok(&v))
            }
            ("GET", ["v1", "agent-device", "artifacts", id]) => self.artifact(id),
            ("POST", ["v1", "leases", id, "renew"]) => {
                let now = Instant::now();
                let lease = self.leases.by_id(id, now).filter(|lease| lease.renew(now));
                lease.map_or_else(Reply::not_found, |_| Reply::ok(&json!({})))
            }
            ("DELETE", ["v1", "leases", id]) => {
                let Some(lease) = self.leases.by_id(id, Instant::now()) else {
                    return Reply::not_found();
                };
                self.leases.release(&lease);
                Reply::ok(&json!({}))
            }
            _ => Reply::not_found(),
        }
    }

    fn artifact(&self, id: &str) -> Reply {
        let png = self
            .leases
            .all(Instant::now())
            .iter()
            .find_map(|lease| lease.take_screenshot(id));
        png.map_or_else(Reply::not_found, |body| Reply {
            status: "200 OK",
            content_type: "image/png",
            body,
        })
    }

    /// Receive an app for a later `install`. `None` when the request is not an upload.
    ///
    /// The time limit and the lease are renewed with every part, so a large app can take longer
    /// than either.
    fn upload(
        &self,
        request: &HttpRequest,
        reader: &mut BufReader<RequestReader>,
    ) -> Option<Reply> {
        if request.method != "POST" || request.path != "/v1/agent-device/upload" {
            return None;
        }
        let id = request.headers.get("x-agent-device-lease-id")?;
        let lease = self.leases.by_id(id, Instant::now())?;
        reader.get_mut().deadline = Some(Instant::now() + UPLOAD_PART_TIMEOUT);
        let received = Upload::receive(request, reader, &self.host.folder(), |reader| {
            let now = Instant::now();
            reader.get_mut().deadline = Some(now + UPLOAD_PART_TIMEOUT);
            lease.renew(now)
        });
        Some(match received {
            Ok(upload) => {
                let reply = Reply::ok(&json!({"ok": true, "uploadId": upload.id}));
                lease.store_upload(upload);
                reply
            }
            Err(e) if e.kind() == ErrorKind::FileTooLarge => {
                Reply::error("413 Payload Too Large", "the app is too large")
            }
            Err(e) => Reply::error("400 Bad Request", &format!("the upload failed: {e}")),
        })
    }

    /// Relay video or input. `None` when the request is not for a stream.
    fn stream(
        &self,
        request: &HttpRequest,
        reader: &mut BufReader<RequestReader>,
        writer: &mut dyn BidirStream,
    ) -> Option<Result<(), String>> {
        let route: Vec<&str> = request.path.trim_start_matches('/').split('/').collect();
        let ["v1", "leases", id, kind @ ("stream" | "input")] = route.as_slice() else {
            return None;
        };
        if request.method != "GET" {
            return None;
        }
        let lease = self.leases.by_id(id, Instant::now())?;
        let host = self.host.as_ref();
        let result = if *kind == "stream" {
            stream::relay_video(host, &lease, writer, self.controls)
        } else {
            let key = stream::websocket_key(request)?;
            reader.get_mut().deadline = None;
            stream::relay_input(host, &lease, key, reader, writer)
        };
        Some(result.map_err(|e| e.to_string()))
    }
}

/// Models with the versions they are available in. Clients offer the last version.
fn catalog(simulators: &[Simulator]) -> Value {
    let mut versions: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut classes = BTreeMap::new();
    for simulator in simulators {
        let known = versions.entry(&simulator.model).or_default();
        if !known.contains(&&*simulator.version) {
            known.push(&simulator.version);
        }
        let class = if simulator.tablet { "tablet" } else { "phone" };
        classes.insert(&simulator.model, class);
    }
    for known in versions.values_mut() {
        known.sort_by_key(|version| version_order(version));
    }
    json!({"platforms": [
        {"platform": "ios", "modelRuntimes": versions, "modelClasses": classes},
    ]})
}

/// Sorts `26.10` after `26.5`.
fn version_order(version: &str) -> Vec<u32> {
    version
        .split('.')
        .map(|part| part.parse().unwrap_or_default())
        .collect()
}

struct ConnectionPermit<'a>(&'a AtomicUsize);

impl Drop for ConnectionPermit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Accept clients until listening fails, and return why.
fn serve(listener: &TcpListener, gateway: &Arc<Gateway>) -> String {
    loop {
        let client = match listener.accept() {
            Ok((client, _)) => client,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionAborted | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return format!("accept: {e}"),
        };
        if gateway.connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            gateway.connections.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let shared = Arc::clone(gateway);
        let spawned = thread::Builder::new()
            .name("xsim-gateway".to_owned())
            .spawn(move || {
                let _permit = ConnectionPermit(&shared.connections);
                drop(serve_client(client, &shared));
            });
        if spawned.is_err() {
            gateway.connections.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn serve_client(client: TcpStream, gateway: &Gateway) -> io::Result<()> {
    client.set_nodelay(true)?;
    client.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut writer = client.try_clone_box()?;
    let mut reader = BufReader::new(RequestReader {
        stream: Box::new(client),
        deadline: None,
    });
    loop {
        reader.get_mut().deadline = Some(Instant::now() + IDLE_TIMEOUT.max(REQUEST_TIMEOUT));
        let mut request = match parse_http_head(&mut reader) {
            Ok(Some(request)) => request,
            Ok(None) => return Ok(()),
            Err(e) => return refuse(&mut *writer, e),
        };
        if let Err(refusal) = gateway.authorize(&request) {
            write_reply(&mut *writer, &refusal, false);
            return Ok(());
        }
        if let Some(reply) = gateway.upload(&request, &mut reader) {
            // After a failed upload, the rest of the file would look like the next request.
            write_reply(&mut *writer, &reply, false);
            return Ok(());
        }
        if let Err(e) = read_http_body(&mut reader, &mut request) {
            return refuse(&mut *writer, e);
        }
        if let Some(result) = gateway.stream(&request, &mut reader, &mut *writer) {
            // The viewer sees the end of the connection. There is no room left for a message.
            return result.map_err(io::Error::other);
        }
        let close = request
            .headers
            .get("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close"));
        if !write_reply(&mut *writer, &gateway.answer(&request), !close) || close {
            return Ok(());
        }
    }
}

/// Answer a request that cannot be read, unless the connection itself broke.
fn refuse(writer: &mut dyn BidirStream, error: io::Error) -> io::Result<()> {
    let status = match error.kind() {
        ErrorKind::FileTooLarge => "413 Payload Too Large",
        ErrorKind::InvalidData => "400 Bad Request",
        _ => return Err(error),
    };
    write_reply(writer, &Reply::error(status, "unreadable request"), false);
    Ok(())
}

fn write_reply(writer: &mut dyn BidirStream, reply: &Reply, keep_alive: bool) -> bool {
    write_http_bytes_mode(
        writer,
        reply.status,
        reply.content_type,
        &reply.body,
        keep_alive,
    )
}
