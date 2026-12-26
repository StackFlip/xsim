//! `winit` desktop window loop, aspect-preserving Vulkan presentation, and input forwarding.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{Window, WindowId};
use xsim_runtime::clipboard::ClipboardTool;
use xsim_serve::{HardwareButton, InputEvent};

use crate::TargetFpsTier;
use crate::config::{SwapchainPresentMode, ViewerBackend, ViewerCliConfig, ViewportRect};
use crate::dmabuf::{DmaBufClient, DmaBufFrameDesc, DmaBufHandle, WaitNext};
use crate::input_client::{
    ServeEndpoint, ServeInputClient, map_winit_key, request_control_keyboard,
    request_control_orientation, request_control_shake, request_get_clipboard,
    request_post_clipboard, request_screenshot_png,
};
use crate::rotate::Rotation;
use crate::shm::{ShmFrameMeta, ShmRingReader, resolve_display_shm_path};
use crate::toolbar::{TOOLBAR_HEIGHT_PX, ToolbarAction, ToolbarStrip, hit_test, render_toolbar};
use crate::vulkan::{
    PresentOptions, VulkanAdapterSummary, VulkanWindowPresenter, run_headless_benchmark,
};

/// End-of-run telemetry emitted by `xsim viewer` and `--report-json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewerRunReport {
    pub mode: String,
    pub adapter: VulkanAdapterSummary,
    pub backend: ViewerBackend,
    pub effective_present_mode: SwapchainPresentMode,
    pub present_transport: String,
    pub frames_presented: u64,
    pub last_sequence: u64,
    pub frame_width: u32,
    pub frame_height: u32,
    pub window_width: u32,
    pub window_height: u32,
    pub inputs_sent: u64,
    pub inputs_failed: u64,
    pub readback_verified: Option<bool>,
    pub bench_fps: Option<f64>,
    pub elapsed_ms: f64,
}

/// Run either headless Vulkan offscreen benchmarking or the live `winit` Vulkan viewer.
///
/// # Errors
/// Returns a diagnostic message on invalid config, Vulkan setup failure, or report write failure.
pub fn run_viewer(cfg: &ViewerCliConfig, out: &mut dyn Write) -> Result<ViewerRunReport, String> {
    if let Some(frames) = cfg.headless_bench_frames {
        let bench = run_headless_benchmark(cfg.backend, frames)?;
        let report = ViewerRunReport {
            mode: "headless-bench".to_owned(),
            adapter: bench.adapter,
            backend: cfg.backend,
            effective_present_mode: cfg.present_mode,
            present_transport: "headless".to_owned(),
            frames_presented: u64::from(bench.frames),
            last_sequence: u64::from(bench.frames),
            frame_width: bench.width,
            frame_height: bench.height,
            window_width: cfg.width,
            window_height: cfg.height,
            inputs_sent: 0,
            inputs_failed: 0,
            readback_verified: Some(bench.readback_verified),
            bench_fps: Some(bench.fps),
            elapsed_ms: bench.total_ms,
        };
        emit_report(cfg, &report, out)?;
        return Ok(report);
    }

    let _contract = cfg
        .to_viewer_contract()
        .map_err(|err| format!("invalid viewer config: {err}"))?;
    run_window_loop(cfg, out)
}

fn run_window_loop(cfg: &ViewerCliConfig, out: &mut dyn Write) -> Result<ViewerRunReport, String> {
    let shm_path = cfg
        .shm_path
        .clone()
        .ok_or_else(|| "--shm-path is required".to_owned())?;
    let gpud_path = (cfg.backend != ViewerBackend::Lavapipe).then(|| {
        cfg.gpud_socket.clone().unwrap_or_else(|| {
            shm_path
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf)
                .join("gpud.sock")
        })
    });
    let endpoint = cfg
        .serve_socket
        .clone()
        .map(ServeEndpoint::Unix)
        .or_else(|| cfg.serve_http.map(ServeEndpoint::Tcp));
    let input = endpoint.clone().map(ServeInputClient::spawn);

    let event_loop = EventLoop::<ViewerUserEvent>::with_user_event()
        .build()
        .map_err(|err| format!("winit EventLoop creation failed: {err}"))?;
    let proxy = event_loop.create_proxy();
    let mut app = ViewerApp::new(cfg.clone(), shm_path, gpud_path, proxy, endpoint, input);
    event_loop
        .run_app(&mut app)
        .map_err(|err| format!("winit run_app failed: {err}"))?;

    if let Some(err) = app.fatal_error.take() {
        return Err(err);
    }
    let report = app.build_report()?;
    emit_report(cfg, &report, out)?;
    Ok(report)
}

fn emit_report(
    cfg: &ViewerCliConfig,
    report: &ViewerRunReport,
    out: &mut dyn Write,
) -> Result<(), String> {
    let json = serde_json::to_string_pretty(report)
        .map_err(|err| format!("failed to serialize viewer report: {err}"))?;
    if let Some(path) = &cfg.report_json {
        write_atomic_report(path, &json)?;
    }
    if !cfg.quiet {
        writeln!(out, "{json}").map_err(|err| format!("failed writing stdout report: {err}"))?;
    }
    Ok(())
}

fn write_atomic_report(path: &Path, json: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all `{}` failed: {e}", parent.display()))?;
    }
    fs::write(path, format!("{json}\n"))
        .map_err(|e| format!("write `{}` failed: {e}", path.display()))
}

#[derive(Debug)]
struct ViewerUserEvent;

struct StreamUpdate {
    display_id: u32,
    stream_id: Option<u64>,
    handle: Option<DmaBufHandle>,
}

#[derive(Default)]
struct FrameMailbox(Mutex<Option<StreamUpdate>>);

impl FrameMailbox {
    // Only the empty-to-full transition needs a wake. Replacing closes the
    // superseded FD immediately, even if winit is blocked in a redraw.
    fn replace(&self, update: StreamUpdate) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(update)
            .is_none()
    }

    fn take(&self) -> Option<StreamUpdate> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerMode {
    Idle,
    SingleTouch,
    Pinch,
}

#[derive(Default)]
struct Visibility {
    occluded: bool,
    minimized: bool,
}

impl Visibility {
    fn hidden(&self, (width, height): (u32, u32)) -> bool {
        self.occluded || self.minimized || width == 0 || height == 0
    }
}

struct ViewerApp {
    visibility: Visibility,
    cfg: ViewerCliConfig,
    base_shm_path: PathBuf,
    active_display_id: Arc<AtomicU32>,
    shm: ShmRingReader,
    gpud_path: Option<PathBuf>,
    proxy: EventLoopProxy<ViewerUserEvent>,
    dmabuf_stop: Option<Arc<AtomicBool>>,
    dmabuf_watcher: Option<JoinHandle<()>>,
    mailbox: Arc<FrameMailbox>,
    stream_id: Option<u64>,
    latest_meta: Option<ShmFrameMeta>,
    cached_dmabuf: Option<DmaBufFrameDesc>,
    frame_pending: bool,
    pending_dmabuf: Option<DmaBufHandle>,
    present_transport: String,
    endpoint: Option<ServeEndpoint>,
    input: Option<ServeInputClient>,
    clipboard_tool: Option<ClipboardTool>,
    window: Option<Arc<Window>>,
    presenter: Option<VulkanWindowPresenter>,
    adapter: Option<VulkanAdapterSummary>,
    effective_present_mode: SwapchainPresentMode,
    window_size: (u32, u32),
    frame_size: (u32, u32),
    last_viewport: ViewportRect,
    rotation: Rotation,
    modifiers: ModifiersState,
    pressed_hid_keys: BTreeSet<u16>,
    cursor_pos: (f64, f64),
    pointer_mode: PointerMode,
    last_bp: (u16, u16),
    hovered_button: Option<ToolbarAction>,
    pressed_button: Option<ToolbarAction>,
    toolbar_strip: Option<ToolbarStrip>,
    toolbar_dirty: bool,
    toolbar_gen: u64,
    screenshot_counter: u64,
    cleared_initial: bool,
    frames_presented: u64,
    last_sequence: u64,
    started_at: Instant,
    fatal_error: Option<String>,
}

impl ViewerApp {
    fn new(
        cfg: ViewerCliConfig,
        shm_path: PathBuf,
        gpud_path: Option<PathBuf>,
        proxy: EventLoopProxy<ViewerUserEvent>,
        endpoint: Option<ServeEndpoint>,
        input: Option<ServeInputClient>,
    ) -> Self {
        let win_w = cfg.width;
        let win_h = cfg.height;
        let effective_present_mode = cfg.present_mode;
        let clipboard_tool = if cfg.sync_clipboard {
            ClipboardTool::detect()
        } else {
            None
        };
        let toolbar_dirty = cfg.show_toolbar;
        let active_display = cfg.display_id;
        let initial_shm = resolve_display_shm_path(&shm_path, active_display);
        Self {
            visibility: Visibility::default(),
            cfg,
            base_shm_path: shm_path,
            active_display_id: Arc::new(AtomicU32::new(active_display)),
            shm: ShmRingReader::new(initial_shm),
            gpud_path,
            proxy,
            dmabuf_stop: None,
            dmabuf_watcher: None,
            mailbox: Arc::default(),
            stream_id: None,
            latest_meta: None,
            cached_dmabuf: None,
            frame_pending: false,
            pending_dmabuf: None,
            present_transport: "shm_ring".to_owned(),
            endpoint,
            input,
            clipboard_tool,
            window: None,
            presenter: None,
            adapter: None,
            effective_present_mode,
            window_size: (win_w, win_h),
            frame_size: (0, 0),
            last_viewport: ViewportRect {
                x: 0,
                y: 0,
                width: win_w,
                height: win_h,
            },
            rotation: Rotation::Portrait0,
            modifiers: ModifiersState::empty(),
            pressed_hid_keys: BTreeSet::new(),
            cursor_pos: (0.0, 0.0),
            pointer_mode: PointerMode::Idle,
            last_bp: (5000, 5000),
            hovered_button: None,
            pressed_button: None,
            toolbar_strip: None,
            toolbar_dirty,
            toolbar_gen: 0,
            screenshot_counter: 0,
            cleared_initial: false,
            frames_presented: 0,
            last_sequence: 0,
            started_at: Instant::now(),
            fatal_error: None,
        }
    }

    fn start_dmabuf_watcher(&mut self) {
        if self.dmabuf_watcher.is_some() {
            return;
        }
        let Some(gpud_path) = self.gpud_path.clone() else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let proxy = self.proxy.clone();
        let mailbox = Arc::clone(&self.mailbox);
        let display_id = Arc::clone(&self.active_display_id);
        let builder = thread::Builder::new().name("xsim-dmabuf-watch".to_owned());
        if let Ok(handle) = builder.spawn(move || {
            dmabuf_watcher_loop(gpud_path, &mailbox, &display_id, &stop_c, &proxy);
        }) {
            self.dmabuf_stop = Some(stop);
            self.dmabuf_watcher = Some(handle);
        }
    }

    fn stop_dmabuf_watcher(&mut self) {
        if let Some(stop) = self.dmabuf_stop.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(handle) = self.dmabuf_watcher.take() {
            drop(handle.join());
        }
        drop(self.mailbox.take());
    }

    fn shutdown_with_error(&mut self, event_loop: &ActiveEventLoop, err: String) {
        self.stop_dmabuf_watcher();
        self.fatal_error = Some(err);
        self.presenter.take();
        self.window.take();
        event_loop.exit();
    }

    fn shutdown_clean(&mut self, event_loop: &ActiveEventLoop) {
        self.stop_dmabuf_watcher();
        self.presenter.take();
        self.window.take();
        event_loop.exit();
    }

    fn has_dmabuf(&self) -> bool {
        self.pending_dmabuf.is_some() || self.cached_dmabuf.is_some()
    }

    fn poll_next_frame(&mut self) -> Result<bool, String> {
        if self.has_dmabuf() {
            return Ok(false);
        }
        let Some(meta) = self.shm.peek_latest()? else {
            return Ok(false);
        };
        self.frame_size = (meta.width, meta.height);
        self.latest_meta = Some(meta);
        self.frame_pending = true;
        Ok(true)
    }

    fn refresh_toolbar_strip(&mut self, win_w: u32) {
        if !self.cfg.show_toolbar {
            self.toolbar_strip = None;
            self.toolbar_dirty = false;
            return;
        }
        let size_mismatch = self.toolbar_strip.as_ref().is_none_or(|t| t.width != win_w);
        if self.toolbar_dirty || size_mismatch {
            self.toolbar_strip = Some(render_toolbar(
                win_w.max(1),
                self.hovered_button,
                self.pressed_button,
            ));
            self.toolbar_gen = self.toolbar_gen.wrapping_add(1);
            self.toolbar_dirty = false;
        }
    }

    fn is_minimized(&self) -> bool {
        // X11 unmapping need not produce Occluded. Avoid a synchronous X11
        // property query on the focused path. Unknown state stays drawable.
        self.window
            .as_ref()
            .is_some_and(|win| !win.has_focus() && win.is_minimized() == Some(true))
    }

    fn handle_redraw(&mut self, event_loop: &ActiveEventLoop) {
        self.visibility.minimized = self.is_minimized();
        if self.visibility.hidden(self.window_size) {
            return;
        }
        if let Err(err) = self.poll_next_frame() {
            self.shutdown_with_error(event_loop, err);
            return;
        }
        if let Err(err) = self.present_pending() {
            self.shutdown_with_error(event_loop, err);
            return;
        }
        if self
            .cfg
            .exit_after_frames
            .is_some_and(|limit| self.frames_presented >= limit)
        {
            self.shutdown_clean(event_loop);
        }
    }

    fn present_pending(&mut self) -> Result<(), String> {
        let (win_w, win_h) = self.window_size;
        // Every RedrawRequested replays the current source. Dirty only controls rasterization.
        self.refresh_toolbar_strip(win_w);
        let top_inset_px = if self.cfg.show_toolbar {
            TOOLBAR_HEIGHT_PX
        } else {
            0
        };
        if self.has_dmabuf() && self.try_present_dmabuf(win_w, win_h, top_inset_px)? {
            return Ok(());
        }
        self.present_shm_or_clear(win_w, win_h, top_inset_px)
    }

    fn try_present_dmabuf(
        &mut self,
        win_w: u32,
        win_h: u32,
        top_inset_px: u32,
    ) -> Result<bool, String> {
        let Some(presenter) = self.presenter.as_mut() else {
            return Ok(true);
        };
        let opts = PresentOptions {
            rotation: self.rotation,
            top_inset_px,
            toolbar: self.toolbar_strip.as_ref(),
            toolbar_gen: self.toolbar_gen,
        };
        let mode = self.cfg.present_mode;
        let (desc, result) = if let Some(handle) = self.pending_dmabuf.take() {
            (
                handle.desc,
                presenter.present_dmabuf_with_options(handle, win_w, win_h, mode, opts),
            )
        } else if let Some(desc) = self.cached_dmabuf {
            (
                desc,
                presenter.present_cached_dmabuf(desc, win_w, win_h, mode, opts),
            )
        } else {
            return Ok(false);
        };
        match result {
            Ok(rect) => {
                // The importer owns the FD now, including across swapchain recreation.
                self.cached_dmabuf = Some(desc);
                if let Some(rect) = rect {
                    self.frame_presented(rect, desc.seq, "dmabuf");
                } else {
                    self.request_redraw();
                }
                Ok(true)
            }
            Err(err) if !presenter.can_fallback_to_shm() => Err(err),
            Err(_) => {
                self.stop_dmabuf_watcher();
                self.gpud_path = None;
                self.cached_dmabuf = None;
                self.shm.reset();
                self.poll_next_frame()?;
                Ok(false)
            }
        }
    }

    fn request_redraw(&self) {
        if !self.visibility.hidden(self.window_size)
            && let Some(win) = &self.window
        {
            win.request_redraw();
        }
    }

    fn frame_presented(&mut self, rect: ViewportRect, sequence: u64, transport: &str) {
        self.cleared_initial = true;
        self.last_viewport = rect;
        self.last_sequence = sequence;
        if self.frame_pending {
            self.frames_presented = self.frames_presented.saturating_add(1);
            self.frame_pending = false;
        }
        transport.clone_into(&mut self.present_transport);
    }

    fn present_shm_or_clear(
        &mut self,
        win_w: u32,
        win_h: u32,
        top_inset_px: u32,
    ) -> Result<(), String> {
        let Some(presenter) = self.presenter.as_mut() else {
            return Ok(());
        };
        let toolbar = self.toolbar_strip.as_ref();
        if let Some(meta) = self.latest_meta {
            let opts = PresentOptions {
                rotation: self.rotation,
                top_inset_px,
                toolbar,
                toolbar_gen: self.toolbar_gen,
            };
            if let Some(rect) = presenter.present_frame_with_options(
                meta,
                &self.shm,
                win_w,
                win_h,
                self.cfg.present_mode,
                opts,
            )? {
                self.shm.mark_presented(meta);
                self.frame_presented(rect, meta.sequence, "shm_ring");
            } else {
                // The slot may have changed during staging, or the swapchain was rebuilt.
                self.shm.reset();
            }
        } else if !self.cleared_initial || self.frame_size == (0, 0) {
            self.cleared_initial = presenter.try_present_clear(
                win_w,
                win_h,
                self.cfg.present_mode,
                toolbar,
                self.toolbar_gen,
            )?;
            if !self.cleared_initial {
                self.request_redraw();
            }
        }
        Ok(())
    }

    fn handle_pointer_move(&mut self, px: f64, py: f64) {
        self.cursor_pos = (px, py);
        if self.cfg.show_toolbar {
            let new_hover = hit_test(self.window_size.0, px, py);
            if new_hover != self.hovered_button {
                self.hovered_button = new_hover;
                self.toolbar_dirty = true;
                self.request_redraw();
            }
        }
        let Some(client) = &self.input else {
            return;
        };
        let Some((u_bp, v_bp)) = self.last_viewport.clamp_pointer_bp(px, py) else {
            return;
        };
        let (x_norm_bp, y_norm_bp) = self.rotation.transform_viewport_bp(u_bp, v_bp);
        match self.pointer_mode {
            PointerMode::Pinch => {
                self.last_bp = (x_norm_bp, y_norm_bp);
                client.send(InputEvent::FingerTouchMove {
                    finger: 0,
                    x_norm_bp,
                    y_norm_bp,
                });
                client.send(InputEvent::FingerTouchMove {
                    finger: 1,
                    x_norm_bp: 10_000_u16.saturating_sub(x_norm_bp),
                    y_norm_bp: 10_000_u16.saturating_sub(y_norm_bp),
                });
            }
            PointerMode::SingleTouch => {
                self.last_bp = (x_norm_bp, y_norm_bp);
                client.send(InputEvent::TouchMove {
                    x_norm_bp,
                    y_norm_bp,
                });
            }
            PointerMode::Idle => {}
        }
    }

    fn handle_pointer_button(&mut self, state: ElementState, button: MouseButton) {
        if button != MouseButton::Left {
            return;
        }
        let (px, py) = self.cursor_pos;
        match state {
            ElementState::Pressed => {
                if self.cfg.show_toolbar && py < f64::from(TOOLBAR_HEIGHT_PX) {
                    self.pressed_button = hit_test(self.window_size.0, px, py);
                    self.toolbar_dirty = true;
                    self.request_redraw();
                    return;
                }
                let Some(client) = &self.input else {
                    return;
                };
                if let Some((u_bp, v_bp)) = self.last_viewport.map_pointer_bp(px, py) {
                    let (x_norm_bp, y_norm_bp) = self.rotation.transform_viewport_bp(u_bp, v_bp);
                    self.last_bp = (x_norm_bp, y_norm_bp);
                    if self.modifiers.alt_key() {
                        self.pointer_mode = PointerMode::Pinch;
                        client.send(InputEvent::FingerTouchDown {
                            finger: 0,
                            x_norm_bp,
                            y_norm_bp,
                        });
                        client.send(InputEvent::FingerTouchDown {
                            finger: 1,
                            x_norm_bp: 10_000_u16.saturating_sub(x_norm_bp),
                            y_norm_bp: 10_000_u16.saturating_sub(y_norm_bp),
                        });
                    } else {
                        self.pointer_mode = PointerMode::SingleTouch;
                        client.send(InputEvent::TouchDown {
                            x_norm_bp,
                            y_norm_bp,
                        });
                    }
                }
            }
            ElementState::Released => {
                if let Some(btn) = self.pressed_button.take() {
                    self.toolbar_dirty = true;
                    self.request_redraw();
                    if self.cfg.show_toolbar && hit_test(self.window_size.0, px, py) == Some(btn) {
                        self.trigger_action(btn);
                    }
                    return;
                }
                let (x_norm_bp, y_norm_bp) = self
                    .last_viewport
                    .clamp_pointer_bp(px, py)
                    .map_or(self.last_bp, |(u, v)| {
                        self.rotation.transform_viewport_bp(u, v)
                    });
                self.release_active_touches(x_norm_bp, y_norm_bp);
            }
        }
    }

    fn release_active_touches(&mut self, x_norm_bp: u16, y_norm_bp: u16) {
        let mode = self.pointer_mode;
        self.pointer_mode = PointerMode::Idle;
        let Some(client) = &self.input else {
            return;
        };
        match mode {
            PointerMode::Pinch => {
                self.last_bp = (x_norm_bp, y_norm_bp);
                client.send(InputEvent::FingerTouchUp {
                    finger: 1,
                    x_norm_bp: 10_000_u16.saturating_sub(x_norm_bp),
                    y_norm_bp: 10_000_u16.saturating_sub(y_norm_bp),
                });
                client.send(InputEvent::FingerTouchUp {
                    finger: 0,
                    x_norm_bp,
                    y_norm_bp,
                });
            }
            PointerMode::SingleTouch => {
                self.last_bp = (x_norm_bp, y_norm_bp);
                client.send(InputEvent::TouchUp {
                    x_norm_bp,
                    y_norm_bp,
                });
            }
            PointerMode::Idle => {}
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "scroll delta quarter-lines strictly clamped inside i8 bounds [-120, 120]"
    )]
    fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        let Some(client) = &self.input else {
            return;
        };
        let (px, py) = self.cursor_pos;
        let Some((u_bp, v_bp)) = self.last_viewport.map_pointer_bp(px, py) else {
            return;
        };
        let (x_norm_bp, y_norm_bp) = self.rotation.transform_viewport_bp(u_bp, v_bp);
        let q = match delta {
            MouseScrollDelta::LineDelta(_, y) => (f64::from(y) * 4.0).round().clamp(-120.0, 120.0),
            MouseScrollDelta::PixelDelta(pos) => (pos.y / 12.0).round().clamp(-120.0, 120.0),
        } as i8;
        if q != 0 {
            client.send(InputEvent::ScrollDelta {
                x_norm_bp,
                y_norm_bp,
                delta_quarter_lines: q,
            });
        }
    }

    fn handle_key_event(&mut self, physical_key: PhysicalKey, state: ElementState, repeat: bool) {
        let pressed = state == ElementState::Pressed;
        if pressed && repeat {
            return;
        }
        if pressed && is_keyboard_toggle(physical_key, self.modifiers) {
            let Some(endpoint) = self.endpoint.clone() else {
                return;
            };
            thread::spawn(move || {
                if let Err(err) = request_control_keyboard(&endpoint, "toggle") {
                    drop(writeln!(std::io::stderr(), "Keyboard toggle failed: {err}"));
                }
            });
            return;
        }
        if pressed
            && self.modifiers.control_key()
            && let PhysicalKey::Code(code) = physical_key
        {
            if self.modifiers.shift_key() && code == KeyCode::KeyD {
                self.toggle_active_display();
                return;
            }
            if let Some(action) = hotkey_action(code, self.modifiers.shift_key()) {
                self.trigger_action(action);
                return;
            }
        }
        let Some(mapped) = map_winit_key(physical_key, pressed) else {
            return;
        };
        if let InputEvent::KeyPress { hid_usage, pressed } = mapped {
            let changed = if pressed {
                self.pressed_hid_keys.insert(hid_usage)
            } else {
                self.pressed_hid_keys.remove(&hid_usage)
            };
            if changed && let Some(client) = &self.input {
                client.send(mapped);
            }
        }
    }

    fn handle_focus_change(&mut self, focused: bool) {
        if !focused {
            if self.pressed_button.is_some() || self.hovered_button.is_some() {
                self.pressed_button = None;
                self.hovered_button = None;
                self.toolbar_dirty = true;
                self.request_redraw();
            }
            self.modifiers = ModifiersState::empty();
            let (lx, ly) = self.last_bp;
            self.release_active_touches(lx, ly);
            if let Some(client) = &self.input {
                let held: Vec<u16> = self.pressed_hid_keys.iter().copied().collect();
                self.pressed_hid_keys.clear();
                for hid_usage in held {
                    client.send(InputEvent::KeyPress {
                        hid_usage,
                        pressed: false,
                    });
                }
            }
        }
        if let (Some(tool), Some(endpoint)) = (self.clipboard_tool, self.endpoint.clone()) {
            thread::spawn(move || sync_clipboard_on_focus(tool, &endpoint, focused));
        }
    }

    fn toggle_active_display(&mut self) {
        let cur = self.active_display_id.load(Ordering::Acquire);
        let next = if cur == 0 {
            self.cfg.display_id.max(1)
        } else {
            0
        };
        self.active_display_id.store(next, Ordering::Release);
        self.shm
            .switch_path(resolve_display_shm_path(&self.base_shm_path, next));
        self.latest_meta = None;
        self.pending_dmabuf = None;
        self.cached_dmabuf = None;
        self.frame_pending = false;
        self.cleared_initial = false;
        self.frame_size = (0, 0);
        self.stream_id = None;
        self.last_sequence = 0;
        self.request_redraw();
    }

    fn trigger_action(&mut self, action: ToolbarAction) {
        match action {
            ToolbarAction::Home => self.send_button_tap(HardwareButton::Home),
            ToolbarAction::Lock => self.send_button_tap(HardwareButton::Lock),
            ToolbarAction::VolumeUp => self.send_button_tap(HardwareButton::VolumeUp),
            ToolbarAction::VolumeDown => self.send_button_tap(HardwareButton::VolumeDown),
            ToolbarAction::RotateLeft => self.apply_rotation(self.rotation.rotate_ccw()),
            ToolbarAction::RotateRight => self.apply_rotation(self.rotation.rotate_cw()),
            ToolbarAction::Shake => {
                if let Some(endpoint) = self.endpoint.clone() {
                    thread::spawn(move || {
                        drop(request_control_shake(&endpoint));
                    });
                }
            }
            ToolbarAction::Screenshot => self.capture_screenshot(),
        }
    }

    fn send_button_tap(&self, button: HardwareButton) {
        if let Some(client) = &self.input {
            client.send(InputEvent::HardwareButtonTap { button });
        }
    }

    fn apply_rotation(&mut self, next: Rotation) {
        self.rotation = next;
        let top_inset = if self.cfg.show_toolbar {
            TOOLBAR_HEIGHT_PX
        } else {
            0
        };
        let (base_w, base_h) = (
            self.cfg.width,
            self.cfg.height.saturating_sub(top_inset).max(1),
        );
        let (new_w, new_h) = next.display_dims(base_w, base_h);
        if let Some(win) = &self.window {
            let requested = PhysicalSize::new(new_w.max(360), new_h.saturating_add(top_inset));
            if let Some(new_sz) = win.request_inner_size(requested) {
                self.window_size = (new_sz.width, new_sz.height);
            }
            win.request_redraw();
        }
        let orientation = next.as_orientation_str();
        if let Some(endpoint) = self.endpoint.clone() {
            thread::spawn(move || {
                drop(request_control_orientation(&endpoint, orientation));
            });
        }
    }

    fn capture_screenshot(&mut self) {
        let Some(endpoint) = self.endpoint.clone() else {
            return;
        };
        self.screenshot_counter = self.screenshot_counter.saturating_add(1);
        let seq = self.screenshot_counter;
        let dir = self
            .cfg
            .screenshot_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        thread::spawn(move || {
            if let Ok(png) = request_screenshot_png(&endpoint)
                && fs::create_dir_all(&dir).is_ok()
            {
                let path = dir.join(format!("xsim-screenshot-{seq}.png"));
                drop(fs::write(path, png));
            }
        });
    }

    fn build_report(&self) -> Result<ViewerRunReport, String> {
        let adapter = self
            .adapter
            .clone()
            .ok_or_else(|| "viewer exited before Vulkan initialization completed".to_owned())?;
        Ok(ViewerRunReport {
            mode: "window".to_owned(),
            adapter,
            backend: self.cfg.backend,
            effective_present_mode: self.effective_present_mode,
            present_transport: self.present_transport.clone(),
            frames_presented: self.frames_presented,
            last_sequence: self.last_sequence,
            frame_width: self.frame_size.0,
            frame_height: self.frame_size.1,
            window_width: self.window_size.0,
            window_height: self.window_size.1,
            inputs_sent: self.input.as_ref().map_or(0, ServeInputClient::sent_count),
            inputs_failed: self
                .input
                .as_ref()
                .map_or(0, ServeInputClient::failed_count),
            readback_verified: None,
            bench_fps: None,
            elapsed_ms: self.started_at.elapsed().as_secs_f64() * 1000.0,
        })
    }
}

impl Drop for ViewerApp {
    fn drop(&mut self) {
        self.stop_dmabuf_watcher();
    }
}

impl ApplicationHandler<ViewerUserEvent> for ViewerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("xsim viewer")
            .with_inner_size(PhysicalSize::new(self.cfg.width, self.cfg.height));
        let win = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                self.shutdown_with_error(event_loop, format!("create_window failed: {err}"));
                return;
            }
        };
        let size = win.inner_size();
        self.window_size = (size.width, size.height);
        let presenter = match VulkanWindowPresenter::new(
            Arc::clone(&win),
            self.cfg.backend,
            self.cfg.present_mode,
            size.width.max(1),
            size.height.max(1),
        ) {
            Ok(p) => p,
            Err(err) => {
                self.shutdown_with_error(event_loop, err);
                return;
            }
        };
        self.adapter = Some(presenter.adapter().clone());
        self.effective_present_mode = presenter.effective_present_mode();
        if presenter.supports_dmabuf_import() {
            self.start_dmabuf_watcher();
        } else {
            self.gpud_path = None;
            self.pending_dmabuf = None;
        }
        self.presenter = Some(presenter);
        win.request_redraw();
        self.window = Some(win);
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _: ViewerUserEvent) {
        let Some(update) = self.mailbox.take() else {
            return;
        };
        if update.display_id != self.active_display_id.load(Ordering::Acquire) {
            return;
        }
        if self.stream_id != update.stream_id {
            self.stream_id = update.stream_id;
            self.shm.reset();
            self.last_sequence = 0;
        }
        self.latest_meta = None;
        self.cached_dmabuf = None;
        self.pending_dmabuf = update.handle;
        self.frame_pending = self.pending_dmabuf.is_some();
        if let Some(handle) = &self.pending_dmabuf {
            self.frame_size = (handle.desc.width, handle.desc.height);
        } else {
            self.shm.reset();
        }
        self.request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => self.shutdown_clean(event_loop),
            WindowEvent::Occluded(occluded) => {
                self.visibility.occluded = occluded;
                self.request_redraw();
            }
            WindowEvent::Resized(new_size) => {
                self.window_size = (new_size.width, new_size.height);
                if let Some(presenter) = self.presenter.as_mut() {
                    if let Err(err) = presenter.recreate_swapchain(
                        new_size.width,
                        new_size.height,
                        self.cfg.present_mode,
                    ) {
                        self.shutdown_with_error(event_loop, err);
                        return;
                    }
                    self.effective_present_mode = presenter.effective_present_mode();
                }
                self.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.handle_pointer_move(position.x, position.y);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_pointer_button(state, button);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.handle_mouse_wheel(delta);
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::Focused(focused) => {
                self.handle_focus_change(focused);
            }
            WindowEvent::KeyboardInput {
                event: key_ev,
                is_synthetic: false,
                ..
            } => {
                self.handle_key_event(key_ev.physical_key, key_ev.state, key_ev.repeat);
            }
            WindowEvent::RedrawRequested => self.handle_redraw(event_loop),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(limit_ms) = self.cfg.exit_after_ms
            && self.started_at.elapsed() >= Duration::from_millis(limit_ms)
        {
            self.shutdown_clean(event_loop);
            return;
        }
        // Recheck even on a still screen. The WM can clear its hidden
        // property after the expose event, with no subsequent frame pending.
        if self.visibility.minimized && !self.is_minimized() {
            self.visibility.minimized = false;
            self.request_redraw();
        }
        let hidden = self.visibility.hidden(self.window_size);
        if !hidden {
            match self.poll_next_frame() {
                Ok(true) => self.request_redraw(),
                Ok(_) => {}
                Err(err) => {
                    self.shutdown_with_error(event_loop, err);
                    return;
                }
            }
        }
        let flow = if !self.visibility.minimized && (hidden || self.has_dmabuf()) {
            self.cfg
                .exit_after_ms
                .map_or(ControlFlow::Wait, |limit_ms| {
                    ControlFlow::WaitUntil(self.started_at + Duration::from_millis(limit_ms))
                })
        } else {
            ControlFlow::WaitUntil(Instant::now() + fps_tier_interval(self.cfg.fps_tier))
        };
        event_loop.set_control_flow(flow);
    }
}

fn dmabuf_watcher_loop(
    gpud_path: PathBuf,
    mailbox: &FrameMailbox,
    active_display: &AtomicU32,
    stop: &AtomicBool,
    proxy: &EventLoopProxy<ViewerUserEvent>,
) {
    const RETRY: Duration = Duration::from_millis(25);
    const WAIT_MS: u64 = 100;
    let mut client = DmaBufClient::new(gpud_path);
    let mut last_seq = 0;
    let mut display_id = active_display.load(Ordering::Acquire);
    let mut fallback = None;
    while !stop.load(Ordering::Acquire) {
        let next_display = active_display.load(Ordering::Acquire);
        if next_display != display_id {
            display_id = next_display;
            last_seq = 0;
            fallback = None;
        }
        let (stream_id, handle) = match client.wait_outcome(last_seq, WAIT_MS, display_id) {
            Ok(WaitNext::Frame(handle)) => {
                last_seq = handle.desc.seq;
                fallback = None;
                (Some(handle.stream_id), Some(handle))
            }
            Ok(WaitNext::Timeout) => continue,
            Ok(WaitNext::NoExport { seq, stream_id }) => {
                last_seq = seq;
                if fallback.replace(Some(stream_id)) == Some(Some(stream_id)) {
                    continue;
                }
                (Some(stream_id), None)
            }
            Ok(WaitNext::Disconnected) | Err(_) => {
                last_seq = 0;
                if fallback.replace(None) == Some(None) {
                    thread::sleep(RETRY);
                    continue;
                }
                (None, None)
            }
        };
        if mailbox.replace(StreamUpdate {
            display_id,
            stream_id,
            handle,
        }) && proxy.send_event(ViewerUserEvent).is_err()
        {
            break;
        }
    }
}

const fn fps_tier_interval(tier: TargetFpsTier) -> Duration {
    match tier {
        TargetFpsTier::Bare30 => Duration::from_micros(33_333),
        TargetFpsTier::Expected60 => Duration::from_micros(16_667),
        TargetFpsTier::Stretch120 => Duration::from_micros(8_333),
    }
}

fn sync_clipboard_on_focus(tool: ClipboardTool, endpoint: &ServeEndpoint, focused: bool) {
    if focused {
        if let Ok(text) = tool.read_text() {
            drop(request_post_clipboard(endpoint, &text));
        }
    } else if let Ok(text) = request_get_clipboard(endpoint) {
        drop(tool.write_text(&text));
    }
}

fn is_keyboard_toggle(key: PhysicalKey, modifiers: ModifiersState) -> bool {
    key == PhysicalKey::Code(KeyCode::KeyK)
        && (modifiers.super_key() || modifiers.control_key())
        && !modifiers.shift_key()
}

const fn hotkey_action(code: KeyCode, shift: bool) -> Option<ToolbarAction> {
    match (code, shift) {
        (KeyCode::KeyH, true) => Some(ToolbarAction::Home),
        (KeyCode::KeyL, false) => Some(ToolbarAction::Lock),
        (KeyCode::ArrowLeft, false) => Some(ToolbarAction::RotateLeft),
        (KeyCode::ArrowRight, false) => Some(ToolbarAction::RotateRight),
        (KeyCode::ArrowUp, false) => Some(ToolbarAction::VolumeUp),
        (KeyCode::ArrowDown, false) => Some(ToolbarAction::VolumeDown),
        (KeyCode::KeyZ, true) => Some(ToolbarAction::Shake),
        (KeyCode::KeyS, false) => Some(ToolbarAction::Screenshot),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_requires_all_hidden_signals_to_clear() {
        let mut visibility = Visibility::default();
        let size = (420, 910);
        assert!(!visibility.hidden(size));
        visibility.occluded = true;
        assert!(visibility.hidden(size));
        visibility.minimized = true;
        visibility.occluded = false;
        assert!(visibility.hidden(size));
        visibility.minimized = false;
        assert!(visibility.hidden((0, 910)));
        assert!(visibility.hidden((420, 0)));
        assert!(!visibility.hidden(size));
    }

    #[test]
    fn mailbox_coalesces_owned_frames_and_wakes_for_disconnect() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        let mailbox = FrameMailbox::default();
        let (fd, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let handle = DmaBufHandle {
            stream_id: 1,
            desc: DmaBufFrameDesc::decode(&[0; crate::dmabuf::DMABUF_DESC_LEN]).unwrap(),
            fd: fd.into(),
            dev: 0,
            ino: 0,
        };
        let update = |handle| StreamUpdate {
            display_id: 0,
            stream_id: Some(1),
            handle,
        };
        assert!(mailbox.replace(update(Some(handle))));
        assert!(!mailbox.replace(update(None)));
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert!(mailbox.take().unwrap().handle.is_none());
        assert!(mailbox.replace(StreamUpdate {
            display_id: 0,
            stream_id: None,
            handle: None
        }));
        assert!(mailbox.take().unwrap().stream_id.is_none());
    }

    #[test]
    fn keyboard_toggle_requires_unshifted_command_or_control_k() {
        let k = PhysicalKey::Code(KeyCode::KeyK);
        assert!(!is_keyboard_toggle(k, ModifiersState::empty()));
        for modifier in [ModifiersState::SUPER, ModifiersState::CONTROL] {
            assert!(is_keyboard_toggle(k, modifier));
            assert!(!is_keyboard_toggle(k, modifier | ModifiersState::SHIFT));
            assert!(!is_keyboard_toggle(
                PhysicalKey::Code(KeyCode::KeyS),
                modifier
            ));
        }
    }
}
