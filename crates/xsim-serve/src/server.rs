//! Top-level lifecycle manager for headless `xsim-serve`.

use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::a11y::A11yHub;
use crate::audio::AudioServer;
use crate::auth::ServeOptions;
use crate::config::{AudioBackendKind, LogVerbosity, ServeConfig};
use crate::frame_store::FrameStore;
use crate::http::{ServeCtx, Sessions, run_tcp_accept_loop, run_unix_accept_loop};
use crate::ingest::{bind_unix_listener_blocking, run_ingest_loop};
use crate::input::InputForwarder;
use crate::net_proxy::NetProxyHub;
use crate::prefetch::spawn_prefetch_thread;
use crate::web_inspector::WebInspectorHub;

/// Running `xsim-serve` daemon handle owning socket listeners and background worker threads.
#[derive(Debug)]
pub struct ServeHandle {
    config: ServeConfig,
    shm_path: PathBuf,
    store: Arc<FrameStore>,
    input: Arc<InputForwarder>,
    audio: Option<Arc<AudioServer>>,
    shutdown: Arc<AtomicBool>,
    http_addr: Option<SocketAddr>,
    sessions: Arc<Sessions>,
    host_port_sockets: Vec<PathBuf>,
    threads: Vec<JoinHandle<()>>,
}

impl ServeHandle {
    /// Start `xsim-serve` with default options, including disabled authentication.
    /// Use [`Self::start_with_options`] to supply authentication or other runtime settings.
    ///
    /// # Errors
    /// Returns an error string if configuration is invalid or any socket listener fails to bind.
    pub fn start(config: &ServeConfig) -> Result<Self, String> {
        Self::start_with_options(config, ServeOptions::default())
    }

    /// Start `xsim-serve` with explicit [`ServeOptions`] for auth, hub discovery, and codec preference.
    ///
    /// # Errors
    /// Returns an error string if configuration is invalid or any socket listener fails to bind.
    pub fn start_with_options(
        config: &ServeConfig,
        mut options: ServeOptions,
    ) -> Result<Self, String> {
        config.validate()?;
        options.auth.validate()?;
        if options.state_dir.is_none() {
            options.state_dir = config.control.as_ref().map(|c| c.state_dir.clone());
        }
        let shm_path = config.effective_shm_path();
        fs::remove_file(&shm_path).ok();

        let (display_listener, input_listener, audio_listener, tcp_listener, unix_http_listener) =
            bind_endpoints(config)?;
        let (a11y_listener, webinspector_listener, mdns_listener) =
            bind_optional_endpoints(config)?;
        let http_addr = tcp_listener.as_ref().and_then(|l| l.local_addr().ok());

        let store = Arc::new(FrameStore::new());
        let input = Arc::new(InputForwarder::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let audio = config.audio_socket.as_ref().map(|_| {
            let source = mic_source(options.mic_source.as_deref());
            Arc::new(AudioServer::new(config.audio_backend).with_live_source(source))
        });
        let trace = config.verbosity == LogVerbosity::FrameTrace;

        let mut threads = spawn_ingest_and_media_threads(
            display_listener,
            input_listener,
            audio_listener,
            &shm_path,
            &store,
            &input,
            audio.as_ref(),
            &shutdown,
            trace,
        );
        let host_port_sockets =
            start_host_port_bridges(config, &options.allow_host_ports, &shutdown, &mut threads)?;

        let prefetch = options.dyld_prefetch_enabled;
        let sessions = Arc::new(Sessions::default());
        let ctx = ServeCtx {
            sessions: Arc::clone(&sessions),
            store: Arc::clone(&store),
            input: Arc::clone(&input),
            a11y: a11y_listener.map(|listener| spawn_a11y(listener, &shutdown, &mut threads)),
            audio: audio.clone(),
            webinspector: webinspector_listener
                .map(|listener| spawn_webinspector(listener, &shutdown, &mut threads)),
            net_proxy: init_net_proxy(config),
            shutdown: Arc::clone(&shutdown),
            ffmpeg_bin: Arc::from(config.ffmpeg_bin.as_path()),
            control: config.control.clone(),
            options,
            http_addr,
        };
        spawn_http_threads(tcp_listener, unix_http_listener, ctx, &mut threads);
        threads.extend(
            mdns_listener.map(|l| crate::mdns_bridge::spawn_mdns_bridge(l, Arc::clone(&shutdown))),
        );
        threads.extend(spawn_prefetch_thread(config, prefetch, &shutdown));

        Ok(Self {
            config: config.clone(),
            shm_path,
            store,
            input,
            audio,
            shutdown,
            http_addr,
            sessions,
            host_port_sockets,
            threads,
        })
    }

    /// Return the actual bound TCP address (resolving port `:0`).
    #[must_use]
    pub const fn bound_http_addr(&self) -> Option<SocketAddr> {
        self.http_addr
    }

    /// Return the shared [`FrameStore`].
    #[must_use]
    pub fn store(&self) -> Arc<FrameStore> {
        Arc::clone(&self.store)
    }

    /// Return the shared [`InputForwarder`].
    #[must_use]
    pub fn input(&self) -> Arc<InputForwarder> {
        Arc::clone(&self.input)
    }

    /// Return the optional [`AudioServer`].
    #[must_use]
    pub fn audio(&self) -> Option<Arc<AudioServer>> {
        self.audio.clone()
    }

    /// Return `true` after `POST /shutdown` or [`Self::shutdown`] triggers termination.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    /// Format the canonical structured ready line emitted at daemon startup.
    #[must_use]
    pub fn ready_line(&self) -> String {
        let http_text = self
            .http_addr
            .map_or_else(|| "none".to_owned(), |addr| addr.to_string());
        let unix_text = self
            .config
            .serve_socket
            .as_ref()
            .map_or_else(|| "none".to_owned(), |p| p.display().to_string());
        format!(
            "xsim-serve ready display={} input={} shm={} http={http_text} unix={unix_text}",
            self.config.display_socket.display(),
            self.config.input_socket.display(),
            self.shm_path.display()
        )
    }

    /// Gracefully stop all listener threads and remove owned Unix socket and `frames.shm` files.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if self.threads.is_empty() {
            return;
        }
        self.shutdown.store(true, Ordering::SeqCst);
        self.sessions.cancel();
        self.store.mark_shutdown();
        wake_accept_loops(&self.config, self.http_addr, &self.host_port_sockets);
        while let Some(handle) = self.threads.pop() {
            handle.join().ok();
        }
        self.sessions.wait_drained();
        for sock in &self.host_port_sockets {
            fs::remove_file(sock).ok();
        }
        fs::remove_file(&self.config.display_socket).ok();
        fs::remove_file(&self.config.input_socket).ok();
        fs::remove_file(&self.shm_path).ok();
        if let Some(sock) = &self.config.a11y_socket {
            fs::remove_file(sock).ok();
        }
        if let Some(audio_sock) = &self.config.audio_socket {
            fs::remove_file(audio_sock).ok();
        }
        if let Some(sock) = &self.config.webinspector_socket {
            fs::remove_file(sock).ok();
        }
        if let Some(sock) = &self.config.mdns_socket {
            fs::remove_file(sock).ok();
        }
        if let Some(serve_sock) = &self.config.serve_socket {
            fs::remove_file(serve_sock).ok();
        }
    }
}

type OptionalEndpoints = (
    Option<UnixListener>,
    Option<UnixListener>,
    Option<UnixListener>,
);

fn bind_optional_endpoints(config: &ServeConfig) -> Result<OptionalEndpoints, String> {
    Ok((
        bind_optional_listener(config.a11y_socket.as_deref(), "a11y_socket")?,
        bind_optional_listener(config.webinspector_socket.as_deref(), "webinspector_socket")?,
        bind_optional_listener(config.mdns_socket.as_deref(), "mdns_socket")?,
    ))
}

fn bind_optional_listener(path: Option<&Path>, name: &str) -> Result<Option<UnixListener>, String> {
    path.map(bind_unix_listener_blocking)
        .transpose()
        .map_err(|e| format!("bind {name} failed: {e}"))
}

/// Only explicit backend names enable hardware microphone access.
fn mic_source(source: Option<&str>) -> AudioBackendKind {
    match source {
        Some("pipewire") => AudioBackendKind::PipeWire,
        Some("pulse") => AudioBackendKind::Pulse,
        _ => AudioBackendKind::Null,
    }
}

fn init_net_proxy(config: &ServeConfig) -> Option<Arc<NetProxyHub>> {
    let ctrl = config.control.as_ref()?;
    let sock_parent = config
        .serve_socket
        .as_deref()
        .or(Some(config.display_socket.as_path()))
        .and_then(Path::parent)?;
    let net_dir = ctrl.state_dir.join("devices").join(&ctrl.udid).join("net");
    let hub = NetProxyHub::new(net_dir, sock_parent.join("net-active"));
    drop(hub.sync_active_flag());
    Some(Arc::new(hub))
}

fn spawn_a11y(
    listener: UnixListener,
    shutdown: &Arc<AtomicBool>,
    threads: &mut Vec<JoinHandle<()>>,
) -> Arc<A11yHub> {
    let hub = Arc::new(A11yHub::default());
    let worker = Arc::clone(&hub);
    let stop = Arc::clone(shutdown);
    threads.push(thread::spawn(move || {
        worker.run_accept_loop(&listener, &stop);
    }));
    hub
}

fn spawn_webinspector(
    listener: UnixListener,
    shutdown: &Arc<AtomicBool>,
    threads: &mut Vec<JoinHandle<()>>,
) -> Arc<WebInspectorHub> {
    let hub = Arc::new(WebInspectorHub::default());
    let worker = Arc::clone(&hub);
    let stop = Arc::clone(shutdown);
    threads.push(thread::spawn(move || {
        worker.run_accept_loop(&listener, &stop);
    }));
    hub
}

fn spawn_http_threads(
    tcp_listener: Option<TcpListener>,
    unix_http_listener: Option<UnixListener>,
    ctx: ServeCtx,
    threads: &mut Vec<JoinHandle<()>>,
) {
    if let Some(listener) = tcp_listener {
        let ctx_c = ctx.clone();
        threads.push(thread::spawn(move || {
            run_tcp_accept_loop(&listener, &ctx_c);
        }));
    }
    if let Some(listener) = unix_http_listener {
        threads.push(thread::spawn(move || {
            run_unix_accept_loop(&listener, &ctx);
        }));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "keeps ServeHandle::start_with_options below 70-line TigerStyle limit"
)]
fn spawn_ingest_and_media_threads(
    display_listener: UnixListener,
    input_listener: UnixListener,
    audio_listener: Option<UnixListener>,
    shm_path: &Path,
    store: &Arc<FrameStore>,
    input: &Arc<InputForwarder>,
    audio: Option<&Arc<AudioServer>>,
    shutdown: &Arc<AtomicBool>,
    trace: bool,
) -> Vec<JoinHandle<()>> {
    let mut threads = Vec::with_capacity(5);
    {
        let store_c = Arc::clone(store);
        let shm_c = shm_path.to_path_buf();
        let shut_c = Arc::clone(shutdown);
        threads.push(thread::spawn(move || {
            run_ingest_loop(&display_listener, &shm_c, &store_c, &shut_c, trace);
        }));
    }
    {
        let input_c = Arc::clone(input);
        let shut_c = Arc::clone(shutdown);
        threads.push(thread::spawn(move || {
            input_c.run_accept_loop(&input_listener, &shut_c);
        }));
    }
    if let (Some(audio_srv), Some(listener)) = (audio, audio_listener) {
        let audio_c = Arc::clone(audio_srv);
        let shut_c = Arc::clone(shutdown);
        threads.push(thread::spawn(move || {
            audio_c.run_accept_loop(&listener, &shut_c);
        }));
    }
    threads
}

fn start_host_port_bridges(
    config: &ServeConfig,
    raw_ports: &[u16],
    shutdown: &Arc<AtomicBool>,
    threads: &mut Vec<JoinHandle<()>>,
) -> Result<Vec<PathBuf>, String> {
    let ports = crate::host_ports::validate_allow_host_ports(raw_ports)?;
    if ports.is_empty() {
        return Ok(Vec::new());
    }
    let sock_dir = config
        .serve_socket
        .as_deref()
        .or(Some(config.display_socket.as_path()))
        .and_then(Path::parent)
        .ok_or_else(|| "unable to determine socket directory for --allow-host-port".to_owned())?;
    let mut sockets = Vec::with_capacity(ports.len());
    for port in ports {
        let path = crate::host_ports::host_port_socket_path(sock_dir, port);
        let listener = bind_unix_listener_blocking(&path).map_err(|e| {
            format!(
                "bind host port bridge {} (port {port}) failed: {e}",
                path.display()
            )
        })?;
        threads.push(crate::host_ports::spawn_host_port_bridge(
            listener,
            port,
            Arc::clone(shutdown),
        ));
        sockets.push(path);
    }
    Ok(sockets)
}

fn wake_accept_loops(
    config: &ServeConfig,
    http_addr: Option<SocketAddr>,
    host_port_sockets: &[PathBuf],
) {
    drop(UnixStream::connect(&config.display_socket));
    drop(UnixStream::connect(&config.input_socket));
    if let Some(sock) = &config.a11y_socket {
        drop(UnixStream::connect(sock));
    }
    if let Some(audio_sock) = &config.audio_socket {
        drop(UnixStream::connect(audio_sock));
    }
    if let Some(sock) = &config.webinspector_socket {
        drop(UnixStream::connect(sock));
    }
    if let Some(sock) = &config.mdns_socket {
        drop(UnixStream::connect(sock));
    }
    for sock in host_port_sockets {
        drop(UnixStream::connect(sock));
    }
    if let Some(serve_sock) = &config.serve_socket {
        drop(UnixStream::connect(serve_sock));
    }
    if let Some(addr) = http_addr {
        drop(TcpStream::connect_timeout(&addr, Duration::from_millis(50)));
    }
}

type BoundEndpoints = (
    UnixListener,
    UnixListener,
    Option<UnixListener>,
    Option<TcpListener>,
    Option<UnixListener>,
);

fn bind_endpoints(config: &ServeConfig) -> Result<BoundEndpoints, String> {
    let display_listener = bind_unix_listener_blocking(&config.display_socket).map_err(|e| {
        format!(
            "bind display_socket {} failed: {e}",
            config.display_socket.display()
        )
    })?;
    let input_listener = bind_unix_listener_blocking(&config.input_socket).map_err(|e| {
        format!(
            "bind input_socket {} failed: {e}",
            config.input_socket.display()
        )
    })?;
    let audio_listener = match &config.audio_socket {
        Some(sock) => Some(
            bind_unix_listener_blocking(sock)
                .map_err(|e| format!("bind audio_socket {} failed: {e}", sock.display()))?,
        ),
        None => None,
    };
    let tcp_listener = match config.http_listen {
        Some(addr) => {
            let listener = TcpListener::bind(addr)
                .map_err(|e| format!("bind http_listen {addr} failed: {e}"))?;
            listener
                .set_nonblocking(false)
                .map_err(|e| format!("set_nonblocking on http_listen failed: {e}"))?;
            Some(listener)
        }
        None => None,
    };
    let unix_http_listener = match &config.serve_socket {
        Some(sock) => Some(
            bind_unix_listener_blocking(sock)
                .map_err(|e| format!("bind serve_socket {} failed: {e}", sock.display()))?,
        ),
        None => None,
    };
    Ok((
        display_listener,
        input_listener,
        audio_listener,
        tcp_listener,
        unix_http_listener,
    ))
}

impl Drop for ServeHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Start `xsim-serve` with explicit [`ServeOptions`], emit ready line, and wait for shutdown.
///
/// # Errors
/// Returns an error string if binding sockets fails.
pub fn run_foreground_with_options(
    config: &ServeConfig,
    options: ServeOptions,
    ready_out: &mut dyn Write,
) -> Result<(), String> {
    let handle = ServeHandle::start_with_options(config, options)?;
    if config.verbosity != LogVerbosity::Quiet {
        let line = handle.ready_line();
        if writeln!(ready_out, "{line}").is_err() || ready_out.flush().is_err() {}
    }
    while !handle.is_shutting_down() && !handle.store().wait_shutdown(Duration::from_millis(250)) {}
    handle.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_live_sources_enable_microphone_capture() {
        for source in [None, Some(""), Some("auto"), Some("unknown")] {
            assert_eq!(mic_source(source), AudioBackendKind::Null);
        }
        assert_eq!(mic_source(Some("pipewire")), AudioBackendKind::PipeWire);
        assert_eq!(mic_source(Some("pulse")), AudioBackendKind::Pulse);
    }
}
