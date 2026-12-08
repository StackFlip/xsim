//! `winit` desktop window loop, aspect-preserving Vulkan presentation, and input forwarding.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};
use xsim_serve::InputEvent;

use crate::TargetFpsTier;
use crate::config::{SwapchainPresentMode, ViewerBackend, ViewerCliConfig, ViewportRect};
use crate::input_client::{ServeEndpoint, ServeInputClient, map_winit_key};
use crate::shm::{ShmFrameMeta, ShmRingReader};
use crate::vulkan::{VulkanAdapterSummary, VulkanWindowPresenter, run_headless_benchmark};

/// End-of-run telemetry emitted by `xsim viewer` and `--report-json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewerRunReport {
    pub mode: String,
    pub adapter: VulkanAdapterSummary,
    pub backend: ViewerBackend,
    pub effective_present_mode: SwapchainPresentMode,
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
    let endpoint = cfg
        .serve_socket
        .clone()
        .map(ServeEndpoint::Unix)
        .or_else(|| cfg.serve_http.map(ServeEndpoint::Tcp));
    let input = endpoint.map(ServeInputClient::spawn);

    let event_loop =
        EventLoop::new().map_err(|err| format!("winit EventLoop creation failed: {err}"))?;
    let mut app = ViewerApp::new(cfg.clone(), shm_path, input);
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

struct ViewerApp {
    cfg: ViewerCliConfig,
    shm: ShmRingReader,
    scratch: Vec<u8>,
    pending_meta: Option<ShmFrameMeta>,
    input: Option<ServeInputClient>,
    window: Option<Arc<Window>>,
    presenter: Option<VulkanWindowPresenter>,
    adapter: Option<VulkanAdapterSummary>,
    effective_present_mode: SwapchainPresentMode,
    window_size: (u32, u32),
    frame_size: (u32, u32),
    last_viewport: ViewportRect,
    cursor_pos: (f64, f64),
    touch_active: bool,
    last_bp: (u16, u16),
    cleared_initial: bool,
    frames_presented: u64,
    last_sequence: u64,
    started_at: Instant,
    fatal_error: Option<String>,
}

impl ViewerApp {
    fn new(
        cfg: ViewerCliConfig,
        shm_path: std::path::PathBuf,
        input: Option<ServeInputClient>,
    ) -> Self {
        let win_w = cfg.width;
        let win_h = cfg.height;
        let effective_present_mode = cfg.present_mode;
        Self {
            cfg,
            shm: ShmRingReader::new(shm_path),
            scratch: Vec::new(),
            pending_meta: None,
            input,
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
            cursor_pos: (0.0, 0.0),
            touch_active: false,
            last_bp: (5000, 5000),
            cleared_initial: false,
            frames_presented: 0,
            last_sequence: 0,
            started_at: Instant::now(),
            fatal_error: None,
        }
    }

    fn shutdown_with_error(&mut self, event_loop: &ActiveEventLoop, err: String) {
        self.fatal_error = Some(err);
        self.presenter.take();
        self.window.take();
        event_loop.exit();
    }

    fn shutdown_clean(&mut self, event_loop: &ActiveEventLoop) {
        self.presenter.take();
        self.window.take();
        event_loop.exit();
    }

    fn poll_shm_frame(&mut self) -> Result<bool, String> {
        let Some(meta) = self.shm.poll_latest(&mut self.scratch)? else {
            return Ok(false);
        };
        self.frame_size = (meta.width, meta.height);
        self.pending_meta = Some(meta);
        Ok(true)
    }

    fn handle_redraw(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(err) = self.poll_shm_frame() {
            self.shutdown_with_error(event_loop, err);
            return;
        }
        let Some(presenter) = self.presenter.as_mut() else {
            return;
        };
        let (win_w, win_h) = self.window_size;
        if let Some(meta) = self.pending_meta {
            match presenter.present_frame(meta, &self.scratch, win_w, win_h, self.cfg.present_mode)
            {
                Ok(Some(rect)) => {
                    self.last_viewport = rect;
                    self.last_sequence = meta.sequence;
                    self.frames_presented = self.frames_presented.saturating_add(1);
                    self.pending_meta = None;
                }
                Ok(None) => {}
                Err(err) => {
                    self.shutdown_with_error(event_loop, err);
                    return;
                }
            }
        } else if !self.cleared_initial {
            if let Err(err) = presenter.present_clear_black(win_w, win_h, self.cfg.present_mode) {
                self.shutdown_with_error(event_loop, err);
                return;
            }
            self.cleared_initial = true;
        }
        if self
            .cfg
            .exit_after_frames
            .is_some_and(|limit| self.frames_presented >= limit)
        {
            self.shutdown_clean(event_loop);
        }
    }

    fn handle_pointer_button(&mut self, state: ElementState, button: MouseButton) {
        if button != MouseButton::Left {
            return;
        }
        let Some(client) = &self.input else {
            return;
        };
        let (px, py) = self.cursor_pos;
        match state {
            ElementState::Pressed => {
                if let Some((x_norm_bp, y_norm_bp)) = self.last_viewport.map_pointer_bp(px, py) {
                    self.touch_active = true;
                    self.last_bp = (x_norm_bp, y_norm_bp);
                    client.send(InputEvent::TouchDown {
                        x_norm_bp,
                        y_norm_bp,
                    });
                }
            }
            ElementState::Released => {
                if self.touch_active {
                    self.touch_active = false;
                    let (x_norm_bp, y_norm_bp) = self
                        .last_viewport
                        .clamp_pointer_bp(px, py)
                        .unwrap_or(self.last_bp);
                    self.last_bp = (x_norm_bp, y_norm_bp);
                    client.send(InputEvent::TouchUp {
                        x_norm_bp,
                        y_norm_bp,
                    });
                }
            }
        }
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

impl ApplicationHandler for ViewerApp {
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
        self.presenter = Some(presenter);
        win.request_redraw();
        self.window = Some(win);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => self.shutdown_clean(event_loop),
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
                if let Some(win) = &self.window {
                    win.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x, position.y);
                if self.touch_active
                    && let (Some(client), Some((x_norm_bp, y_norm_bp))) = (
                        &self.input,
                        self.last_viewport.clamp_pointer_bp(position.x, position.y),
                    )
                {
                    self.last_bp = (x_norm_bp, y_norm_bp);
                    client.send(InputEvent::TouchMove {
                        x_norm_bp,
                        y_norm_bp,
                    });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_pointer_button(state, button);
            }
            WindowEvent::KeyboardInput {
                event: key_ev,
                is_synthetic: false,
                ..
            } => {
                if let Some(client) = &self.input {
                    let pressed = key_ev.state == ElementState::Pressed;
                    if let Some(mapped) = map_winit_key(key_ev.physical_key, pressed) {
                        client.send(mapped);
                    }
                }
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
        match self.poll_shm_frame() {
            Ok(true) => {
                if let Some(win) = &self.window {
                    win.request_redraw();
                }
            }
            Ok(false) => {}
            Err(err) => {
                self.shutdown_with_error(event_loop, err);
                return;
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + fps_tier_interval(self.cfg.fps_tier),
        ));
    }
}

const fn fps_tier_interval(tier: TargetFpsTier) -> Duration {
    match tier {
        TargetFpsTier::Bare30 => Duration::from_micros(33_333),
        TargetFpsTier::Expected60 => Duration::from_micros(16_667),
        TargetFpsTier::Stretch120 => Duration::from_micros(8_333),
    }
}
