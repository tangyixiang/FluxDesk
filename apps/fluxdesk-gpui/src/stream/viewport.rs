use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fluxdesk_core::{
    LiveStreamHudStats, RouteKind, StreamPhase, StreamUiState, VideoScaleMode, backend_cli_name,
    gpui_key_to_hid_usage,
};
use fluxdesk_proto::{ControlMessage, DisplayInfo, InputEvent, MediaBackend, VideoCodec};
use gpui::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tracing::warn;

use crate::backend::{BackendCommand, BackendHandle};
use crate::components::icon;
use crate::theme;

use super::bridge::{ActiveStreamMeta, StreamBridge};
#[cfg(target_os = "macos")]
use super::input_macos::MacOsInputAttachment;
use super::input_win32::StreamInputAttachment;
use super::video_renderer::NativeVideoRenderer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivePopover {
    Display,
    Input,
    More,
}

/// Transparent GPUI interactive overlay composited above the native video layer.
pub struct StreamViewport {
    backend: BackendHandle,
    bridge: Arc<StreamBridge>,
    window_closing: Arc<AtomicBool>,
    meta: ActiveStreamMeta,
    focus_handle: FocusHandle,
    attachment: Option<StreamInputAttachment>,
    #[cfg(target_os = "macos")]
    macos_attachment: Option<MacOsInputAttachment>,
    pill_expanded: bool,
    active_popover: Option<ActivePopover>,
    show_hud: bool,
    is_fullscreen: bool,
    fullscreen_bar_revealed: bool,
    bar_offset_x: f32,
    dragging_bar: Option<f32>,
    game_mode: bool,
    scale_mode: VideoScaleMode,
    sharpen: bool,
    match_client_resolution: bool,
    selected_native_res: bool,
    active_display_id: Option<String>,
    active_display_index: u32,
    audio_muted: bool,
    privacy_screen: bool,
    manual_pointer_lock: bool,
    intercept_shortcuts: bool,
    file_drag_over: bool,
    suppressed_hotkey_hid: Option<u16>,
    last_modifiers: Modifiers,
    remote_buttons_down: u8,
    last_hud_fingerprint: (u32, u32, u32, u32, u32, u32, u16, u32),
    hud: LiveStreamHudStats,
    last_ui_fingerprint: UiFingerprint,
    ui_state: StreamUiState,
    diag_overlay_visible: bool,
    diag_copied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UiFingerprint {
    phase: u8,
    session_epoch: u32,
    tier_index: usize,
    total_tiers: usize,
    codec: u8,
    capture_size: (u32, u32),
    encode_size: (u32, u32),
    fps: u16,
    host_backend: u8,
    client_backend: u8,
    overlay_visible: bool,
    input_uipi_blocked: bool,
    last_error: Option<String>,
    rx_fps: u16,
    render_fps: u16,
}

const FPS_OPTIONS: &[u16] = &[30, 60, 120];
const BITRATE_OPTIONS_KBPS: &[(u32, &str)] = &[
    (15_000, "15 Mbps"),
    (25_000, "25 Mbps"),
    (45_000, "45 Mbps"),
    (60_000, "60 Mbps"),
];
const STANDARD_RES_PRESETS: &[(u32, u32, &str)] = &[
    (3840, 2160, "4K"),
    (2560, 1440, "2K"),
    (1920, 1080, "1080p"),
    (1280, 720, "720p"),
];
const SCALE_OPTIONS: &[(&str, VideoScaleMode)] = &[
    ("适应窗口", VideoScaleMode::Contain),
    ("1:1 原始像素", VideoScaleMode::Original),
    ("铺满画面", VideoScaleMode::Cover),
    ("拉伸", VideoScaleMode::Stretch),
];

fn ui_fingerprint(st: &StreamUiState, overlay_visible: bool) -> UiFingerprint {
    let phase = match st.phase {
        StreamPhase::Connecting => 0,
        StreamPhase::Negotiating => 1,
        StreamPhase::ProbingFirstFrame => 2,
        StreamPhase::Streaming => 3,
        StreamPhase::Reconfiguring => 4,
        StreamPhase::Error => 5,
    };
    let codec = match st.codec {
        VideoCodec::Hevc => 0,
        VideoCodec::H264 => 1,
        VideoCodec::Vp9 => 2,
    };
    let backend_code = |b: MediaBackend| -> u8 {
        match b {
            MediaBackend::FfmpegNvenc => 0,
            MediaBackend::FfmpegAmf => 1,
            MediaBackend::FfmpegQsv => 2,
            MediaBackend::FfmpegOpenH264 => 3,
            MediaBackend::FfmpegVpx => 4,
            MediaBackend::FfmpegD3d11va => 5,
            MediaBackend::FfmpegSw => 6,
            MediaBackend::MacosVt => 7,
            MediaBackend::FfmpegMf => 8,
        }
    };
    let (rx_fps, render_fps) = if overlay_visible {
        (st.rx_fps, st.render_fps)
    } else {
        (0, 0)
    };
    UiFingerprint {
        phase,
        session_epoch: st.session_epoch,
        tier_index: st.tier_index,
        total_tiers: st.total_tiers,
        codec,
        capture_size: st.capture_size,
        encode_size: st.encode_size,
        fps: st.fps,
        host_backend: backend_code(st.host_backend),
        client_backend: backend_code(st.client_backend),
        overlay_visible,
        input_uipi_blocked: st.input_uipi_blocked,
        last_error: st.last_error.clone(),
        rx_fps,
        render_fps,
    }
}

fn should_show_diagnostic_overlay(st: &StreamUiState) -> bool {
    st.phase != StreamPhase::Streaming
}

fn format_diagnostic_report(meta: &ActiveStreamMeta, st: &StreamUiState) -> String {
    let err = st.last_error.as_deref().unwrap_or("-");
    format!(
        "session={} device={} route={}\nphase={:?} epoch={} tier={}/{}\ncodec={:?} capture={}x{} encode={}x{}\nhost_backend={} client_backend={}\nrx_fps={} render_fps={} frame_age_ms={}\nlast_error={}",
        meta.session_id,
        meta.device.hostname,
        meta.route_label,
        st.phase,
        st.session_epoch,
        st.tier_index + 1,
        st.total_tiers,
        st.codec,
        st.capture_size.0,
        st.capture_size.1,
        st.encode_size.0,
        st.encode_size.1,
        backend_cli_name(st.host_backend),
        backend_cli_name(st.client_backend),
        st.rx_fps,
        st.render_fps,
        st.last_frame_age_ms,
        err
    )
}

fn hud_fingerprint(hud: &LiveStreamHudStats) -> (u32, u32, u32, u32, u32, u32, u16, u32) {
    (
        hud.stats.capture_p50_us / 100,
        hud.stats.encode_p50_us / 100,
        hud.local_decode_us / 100,
        hud.local_render_us / 100,
        (hud.stats.rtt_ms * 10.0) as u32,
        hud.stats.bitrate_kbps / 100,
        hud.stats.fps,
        (hud.stats.loss_rate_pct * 10.0) as u32,
    )
}

impl StreamViewport {
    pub fn new(
        backend: BackendHandle,
        meta: ActiveStreamMeta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let bridge = Arc::clone(&backend.stream_bridge);
        let hwnd_isize = extract_raw_hwnd(window);
        let scale = window.scale_factor();
        let vp = window.viewport_size();
        let phys_w = ((f32::from(vp.width) * scale).round() as u32).max(1);
        let phys_h = ((f32::from(vp.height) * scale).round() as u32).max(1);

        if hwnd_isize != 0 {
            match NativeVideoRenderer::from_raw_hwnd(hwnd_isize, phys_w, phys_h) {
                Ok(renderer) => bridge.attach_renderer(renderer),
                Err(err) => {
                    warn!("failed to initialize native video renderer: {err:#}");
                    bridge.set_renderer_error(format!("{err:#}"));
                }
            }
        } else {
            bridge.set_renderer_error("native stream window handle unavailable".to_string());
        }

        let attachment = if hwnd_isize != 0 {
            match StreamInputAttachment::attach(hwnd_isize, Arc::clone(&bridge)) {
                Ok(att) => Some(att),
                Err(err) => {
                    warn!("failed to attach native stream input hook: {err:#}");
                    None
                }
            }
        } else {
            None
        };

        #[cfg(target_os = "macos")]
        let macos_attachment = if hwnd_isize != 0 {
            match MacOsInputAttachment::attach(hwnd_isize, Arc::clone(&bridge)) {
                Ok(att) => Some(att),
                Err(err) => {
                    warn!("failed to attach macOS stream input hook: {err:#}");
                    None
                }
            }
        } else {
            None
        };

        cx.observe_window_bounds(window, |this, window, cx| {
            let now_fs = window.is_fullscreen();
            if now_fs != this.is_fullscreen {
                this.is_fullscreen = now_fs;
                if !now_fs {
                    this.fullscreen_bar_revealed = false;
                }
                cx.notify();
            }
            this.sync_renderer_bounds(window);
        })
        .detach();

        cx.observe_window_activation(window, |this, window, _cx| {
            if !window.is_window_active() {
                this.remote_buttons_down = 0;
                this.bridge.send_input(InputEvent::ReleaseAllKeys);
            }
        })
        .detach();

        let window_closing = Arc::new(AtomicBool::new(false));
        let backend_close = backend.clone();
        let bridge_close = Arc::clone(&bridge);
        let closing_flag = Arc::clone(&window_closing);
        window.on_window_should_close(cx, move |_window, _cx| {
            closing_flag.store(true, Ordering::Relaxed);
            bridge_close.detach_renderer();
            backend_close.send(BackendCommand::DisconnectStream);
            true
        });

        let initial_ui_state = meta.ui_state.borrow().clone();
        let initial_diag_visible = should_show_diagnostic_overlay(&initial_ui_state);
        let initial_ui_fp = ui_fingerprint(&initial_ui_state, initial_diag_visible);

        let weak_win = Window::window_handle(window);
        let timer_closing = Arc::clone(&window_closing);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                if timer_closing.load(Ordering::Relaxed) {
                    break;
                }
                let mut closed = false;
                let keep_going = this.update(cx, |view, cx| {
                    if view.bridge.active_meta().is_none() {
                        closed = true;
                        if !timer_closing.swap(true, Ordering::Relaxed) {
                            let _ = weak_win.update(cx, |_, window, _| {
                                window.remove_window();
                            });
                        }
                        return;
                    }
                    let mut should_notify = false;
                    if let Some(st) = view.bridge.snapshot_ui_state() {
                        let visible = should_show_diagnostic_overlay(&st);
                        if view.diag_overlay_visible && !visible {
                            view.diag_copied = false;
                        }
                        view.diag_overlay_visible = visible;
                        view.bridge.sync_ui_state(&st);
                        view.meta.negotiated.codec = st.codec;
                        view.meta.negotiated.capture_width = st.capture_size.0;
                        view.meta.negotiated.capture_height = st.capture_size.1;
                        view.meta.negotiated.encode_width = st.encode_size.0;
                        view.meta.negotiated.encode_height = st.encode_size.1;
                        view.meta.negotiated.fps = st.fps;
                        view.meta.negotiated.host_backend = st.host_backend;
                        view.meta.negotiated.client_backend = st.client_backend;
                        view.meta.negotiated.yuv444 = st.yuv444;
                        let fp = ui_fingerprint(&st, visible);
                        if fp != view.last_ui_fingerprint {
                            view.last_ui_fingerprint = fp;
                            view.ui_state = st;
                            should_notify = true;
                        }
                    }
                    if let Some(hud) = view.bridge.snapshot_hud() {
                        let fp = hud_fingerprint(&hud);
                        if fp != view.last_hud_fingerprint {
                            view.last_hud_fingerprint = fp;
                            view.hud = hud;
                            should_notify = true;
                        }
                    }
                    if should_notify {
                        cx.notify();
                    }
                });
                if closed || keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();

        let game_mode = meta.game_mode;
        let scale_mode = meta.scale_mode;
        let sharpen = meta.sharpen;
        let audio_muted = meta.audio_muted.load(Ordering::Relaxed);
        let manual_pointer_lock = bridge.pointer_lock_manual.load(Ordering::Relaxed);
        let intercept_shortcuts = bridge.intercept_shortcuts.load(Ordering::Relaxed);
        let match_client_resolution = backend
            .snapshot
            .lock()
            .map(|s| s.config.stream_defaults.match_client_resolution)
            .unwrap_or(true);
        let (selected_native_res, preset_display_id) = backend
            .snapshot
            .lock()
            .ok()
            .and_then(|s| {
                s.config
                    .device_presets
                    .get(&meta.device.device_id)
                    .map(|p| (p.width.is_none() || p.height.is_none(), p.display_id.clone()))
            })
            .unwrap_or((true, None));

        let displays = meta.remote_displays.clone();
        let active_display_id = preset_display_id.or_else(|| {
            displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .map(|d| d.id.clone())
        });
        let active_display_index = active_display_id
            .as_deref()
            .and_then(|id| displays.iter().position(|d| d.id.eq_ignore_ascii_case(id)))
            .unwrap_or(0) as u32;

        Self {
            backend,
            bridge,
            window_closing,
            meta,
            focus_handle: cx.focus_handle(),
            attachment,
            #[cfg(target_os = "macos")]
            macos_attachment,
            pill_expanded: true,
            active_popover: None,
            show_hud: false,
            is_fullscreen: window.is_fullscreen(),
            fullscreen_bar_revealed: false,
            bar_offset_x: 0.0,
            dragging_bar: None,
            game_mode,
            scale_mode,
            sharpen,
            match_client_resolution,
            selected_native_res,
            active_display_id,
            active_display_index,
            audio_muted,
            privacy_screen: false,
            manual_pointer_lock,
            intercept_shortcuts,
            file_drag_over: false,
            suppressed_hotkey_hid: None,
            last_modifiers: Modifiers::default(),
            remote_buttons_down: 0,
            last_hud_fingerprint: (0, 0, 0, 0, 0, 0, 0, 0),
            hud: LiveStreamHudStats::default(),
            last_ui_fingerprint: initial_ui_fp,
            ui_state: initial_ui_state,
            diag_overlay_visible: initial_diag_visible,
            diag_copied: false,
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    fn remote_displays(&self) -> Vec<DisplayInfo> {
        self.meta.remote_displays.clone()
    }

    fn supports_remote_virtual_display(&self) -> bool {
        self.meta.remote_virtual_display_supported
    }

    fn sync_renderer_bounds(&mut self, window: &Window) {
        let scale = window.scale_factor();
        let vp = window.viewport_size();
        let phys_w = ((f32::from(vp.width) * scale).round() as u32).max(1);
        let phys_h = ((f32::from(vp.height) * scale).round() as u32).max(1);
        self.bridge.resize_renderer(phys_w, phys_h);
        if let Some(att) = &self.attachment {
            att.refresh_pointer_lock();
        }
        #[cfg(target_os = "macos")]
        if let Some(att) = &mut self.macos_attachment {
            att.refresh_pointer_lock();
        }
    }

    fn sync_overlay_rects(&self, window: &Window, bar_visible: bool) {
        let vp = window.viewport_size();
        let vw = f32::from(vp.width);
        let vh = f32::from(vp.height);
        let mut rects = Vec::with_capacity(4);
        if bar_visible {
            if !self.pill_expanded {
                let w = 260.0;
                rects.push([(vw - w) * 0.5 + self.bar_offset_x, 8.0, w, 28.0]);
            } else {
                let w = 560.0;
                rects.push([(vw - w) * 0.5 + self.bar_offset_x, 12.0, w, 38.0]);
                if let Some(pop) = self.active_popover {
                    let (pw, ph) = match pop {
                        ActivePopover::Display => (340.0, 480.0),
                        ActivePopover::Input => (280.0, 260.0),
                        ActivePopover::More => (250.0, 180.0),
                    };
                    rects.push([(vw - pw) * 0.5 + self.bar_offset_x, 56.0, pw, ph]);
                }
            }
        }
        if self.show_hud {
            rects.push([(vw - 242.0).max(0.0), 58.0, 228.0, 160.0]);
        }
        if self.ui_state.input_uipi_blocked {
            let w = 520.0;
            rects.push([(vw - w) * 0.5, 56.0, w, 36.0]);
        }
        if should_show_diagnostic_overlay(&self.ui_state) {
            rects.push([(vw - 360.0) * 0.5, (vh - 260.0) * 0.5, 360.0, 260.0]);
        }
        self.bridge.set_overlay_rects(rects);
    }

    fn toggle_pointer_lock(&mut self) {
        self.manual_pointer_lock = !self.manual_pointer_lock;
        self.bridge
            .pointer_lock_manual
            .store(self.manual_pointer_lock, Ordering::Relaxed);
        self.bridge.send_input(InputEvent::PointerModeChanged {
            relative: self.bridge.is_pointer_locked(),
        });
        if let Some(att) = &self.attachment {
            att.refresh_pointer_lock();
        }
        #[cfg(target_os = "macos")]
        if let Some(att) = &mut self.macos_attachment {
            att.refresh_pointer_lock();
        }
    }

    fn toggle_fullscreen(&mut self, window: &mut Window) {
        window.toggle_fullscreen();
        self.is_fullscreen = window.is_fullscreen();
        if self.is_fullscreen {
            self.active_popover = None;
            self.fullscreen_bar_revealed = false;
        }
        self.persist_device_preset();
    }

    fn toggle_audio_muted(&mut self) {
        self.audio_muted = self.bridge.toggle_audio_muted();
    }

    fn toggle_privacy_screen(&mut self) {
        self.privacy_screen = !self.privacy_screen;
        self.bridge
            .send_control_cmd(ControlMessage::PrivacyScreenToggle {
                enabled: self.privacy_screen,
            });
    }

    fn toggle_shortcuts(&mut self) {
        self.intercept_shortcuts = !self.intercept_shortcuts;
        self.bridge
            .intercept_shortcuts
            .store(self.intercept_shortcuts, Ordering::Relaxed);
    }

    fn toggle_cmd_ctrl_map(&mut self) {
        // `game_mode == true` preserves 1:1 physical HID pass-through; `false` enables Mac Cmd <-> Win Ctrl swap.
        self.game_mode = !self.game_mode;
        self.bridge.game_mode.store(self.game_mode, Ordering::Relaxed);
        self.bridge.send_input(InputEvent::KeyMappingModeChanged {
            game_mode: self.game_mode,
        });
        if let Some(att) = &self.attachment {
            att.refresh_pointer_lock();
        }
        #[cfg(target_os = "macos")]
        if let Some(att) = &mut self.macos_attachment {
            att.refresh_pointer_lock();
        }
        self.persist_device_preset();
    }

    fn toggle_sharpen(&mut self) {
        self.sharpen = !self.sharpen;
        self.bridge.set_sharpen(self.sharpen);
        self.persist_device_preset();
    }

    fn send_ctrl_alt_del(&self) {
        self.bridge.flush_mouse_before_action();
        self.bridge.send_control_cmd(ControlMessage::SendSas);
    }

    fn switch_display(&mut self, idx: usize, display_id: String) {
        self.active_display_index = idx as u32;
        self.active_display_id = Some(display_id.clone());
        self.bridge
            .send_control_cmd(ControlMessage::SwitchDisplay { display_id });
        self.persist_device_preset();
    }

    fn persist_device_preset(&self) {
        let Ok(mut cfg) = self.backend.snapshot.lock().map(|s| s.config.clone()) else {
            return;
        };
        let device_id = self.meta.device.device_id.clone();
        let mut preset = cfg
            .device_presets
            .get(&device_id)
            .cloned()
            .unwrap_or_else(|| cfg.stream_defaults.clone());
        if self.selected_native_res {
            preset.width = None;
            preset.height = None;
        } else {
            preset.width = Some(self.meta.negotiated.encode_width);
            preset.height = Some(self.meta.negotiated.encode_height);
        }
        preset.display_id = self.active_display_id.clone();
        preset.fps = u32::from(self.meta.negotiated.fps);
        preset.bitrate_kbps = self.meta.negotiated.bitrate_kbps;
        preset.game_mode = self.game_mode;
        preset.scale_mode = self.scale_mode;
        preset.sharpen = self.sharpen;
        preset.fullscreen = self.is_fullscreen;
        cfg.device_presets.insert(device_id, preset);
        self.backend.send(BackendCommand::SaveConfig(cfg));
    }

    fn apply_resolution(&mut self, dims: Option<(u32, u32)>) {
        self.selected_native_res = dims.is_none();
        let (width, height) = dims.unwrap_or((0, 0));
        let fps = self.meta.negotiated.fps.max(30);
        let bitrate_kbps = self.meta.negotiated.bitrate_kbps.max(3000);
        if width > 0 && height > 0 {
            self.meta.negotiated.encode_width = width;
            self.meta.negotiated.encode_height = height;
        }
        self.bridge
            .send_control_cmd(ControlMessage::RequestStreamReconfig {
                width,
                height,
                fps,
                bitrate_kbps,
            });
        self.persist_device_preset();
    }

    fn apply_fps(&mut self, fps: u16) {
        let width = if self.selected_native_res {
            0
        } else {
            self.meta.negotiated.encode_width
        };
        let height = if self.selected_native_res {
            0
        } else {
            self.meta.negotiated.encode_height
        };
        let bitrate_kbps = self.meta.negotiated.bitrate_kbps.max(3000);
        self.meta.negotiated.fps = fps;
        self.bridge
            .send_control_cmd(ControlMessage::RequestStreamReconfig {
                width,
                height,
                fps,
                bitrate_kbps,
            });
        self.persist_device_preset();
    }

    fn apply_bitrate(&mut self, bitrate_kbps: u32) {
        let width = if self.selected_native_res {
            0
        } else {
            self.meta.negotiated.encode_width
        };
        let height = if self.selected_native_res {
            0
        } else {
            self.meta.negotiated.encode_height
        };
        let fps = self.meta.negotiated.fps.max(30);
        self.meta.negotiated.bitrate_kbps = bitrate_kbps;
        self.bridge
            .send_control_cmd(ControlMessage::RequestStreamReconfig {
                width,
                height,
                fps,
                bitrate_kbps,
            });
        self.persist_device_preset();
    }

    fn apply_scale_mode(&mut self, mode: VideoScaleMode) {
        self.scale_mode = mode;
        self.bridge.set_scale_mode(mode);
        self.persist_device_preset();
    }

    fn disconnect_and_close(&self, window: &mut Window) {
        self.window_closing.store(true, Ordering::Relaxed);
        self.bridge.detach_renderer();
        self.backend.send(BackendCommand::DisconnectStream);
        window.remove_window();
    }

    fn map_abs_coords(&self, pos: Point<Pixels>, window: &Window) -> (u16, u16) {
        let scale = window.scale_factor();
        let vp = window.viewport_size();
        let client_w = ((f32::from(vp.width) * scale).round() as u32).max(1);
        let client_h = ((f32::from(vp.height) * scale).round() as u32).max(1);
        let (vx, vy, vw, vh) = self.bridge.video_rect(client_w, client_h);

        let px = f32::from(pos.x) * scale;
        let py = f32::from(pos.y) * scale;
        let norm_x = ((px - vx) / vw.max(1.0)).clamp(0.0, 1.0);
        let norm_y = ((py - vy) / vh.max(1.0)).clamp(0.0, 1.0);
        (
            (norm_x * 65535.0).round() as u16,
            (norm_y * 65535.0).round() as u16,
        )
    }

    fn handle_mouse_move(&self, event: &MouseMoveEvent, window: &Window) {
        if self.bridge.is_pointer_locked() {
            return;
        }
        let (x, y) = self.map_abs_coords(event.position, window);
        self.bridge.send_input(InputEvent::MouseMoveAbs {
            display_id: self.active_display_index,
            x,
            y,
        });
    }

    fn handle_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        pos: Point<Pixels>,
        window: &Window,
    ) {
        let code = match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::Navigate(NavigationDirection::Back) => 3,
            MouseButton::Navigate(NavigationDirection::Forward) => 4,
        };
        let mask = 1u8 << code;
        if pressed {
            self.remote_buttons_down |= mask;
        } else {
            self.remote_buttons_down &= !mask;
        }
        self.bridge.flush_mouse_before_action();
        if !self.bridge.is_pointer_locked() {
            let (x, y) = self.map_abs_coords(pos, window);
            self.bridge.send_input(InputEvent::MouseButtonAbs {
                display_id: self.active_display_index,
                x,
                y,
                button: code,
                pressed,
            });
        } else {
            self.bridge
                .send_input(InputEvent::MouseButton { button: code, pressed });
        }
    }

    fn handle_wheel(&self, event: &ScrollWheelEvent) {
        self.bridge.flush_mouse_before_action();
        let (dx, dy) = match event.delta {
            ScrollDelta::Lines(pt) => (
                (pt.x * 120.0)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                (pt.y * 120.0)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16,
            ),
            ScrollDelta::Pixels(pt) => (
                (f32::from(pt.x) * 4.0)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                (f32::from(pt.y) * 4.0)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16,
            ),
        };
        if dx != 0 || dy != 0 {
            self.bridge.send_input(InputEvent::MouseWheel { dx, dy });
        }
    }

    fn handle_key_event(
        &mut self,
        keystroke: &Keystroke,
        pressed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let hid_opt = gpui_key_to_hid_usage(keystroke.key.as_str());
        if !pressed && self.suppressed_hotkey_hid.is_some() && hid_opt == self.suppressed_hotkey_hid
        {
            self.suppressed_hotkey_hid = None;
            return;
        }
        if pressed && keystroke.modifiers.control && keystroke.modifiers.shift {
            if keystroke.key.eq_ignore_ascii_case("l") {
                self.suppressed_hotkey_hid = hid_opt;
                self.toggle_pointer_lock();
                cx.notify();
                return;
            }
            if keystroke.key.eq_ignore_ascii_case("h") {
                self.suppressed_hotkey_hid = hid_opt;
                self.show_hud = !self.show_hud;
                cx.notify();
                return;
            }
            if keystroke.key.eq_ignore_ascii_case("f") {
                self.suppressed_hotkey_hid = hid_opt;
                self.toggle_fullscreen(window);
                cx.notify();
                return;
            }
        }

        if let Some(hid_usage) = hid_opt {
            self.bridge.flush_mouse_before_action();
            self.bridge.send_input(InputEvent::Key {
                hid_usage,
                pressed,
                modifiers: modifiers_to_mask(keystroke.modifiers),
            });
        }
    }

    fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let next = event.modifiers;
        let prev = self.last_modifiers;
        self.last_modifiers = next;

        let mask = modifiers_to_mask(next);
        let pairs = [
            (prev.control, next.control, 0xE0),
            (prev.shift, next.shift, 0xE1),
            (prev.alt, next.alt, 0xE2),
            (prev.platform, next.platform, 0xE3),
        ];
        for (was, is, hid) in pairs {
            if was != is {
                self.bridge.flush_mouse_before_action();
                self.bridge.send_input(InputEvent::Key {
                    hid_usage: hid,
                    pressed: is,
                    modifiers: mask,
                });
            }
        }
    }

    fn resolution_options(&self) -> Vec<(String, Option<(u32, u32)>)> {
        let cap_w = self.meta.negotiated.capture_width.max(640);
        let cap_h = self.meta.negotiated.capture_height.max(360);
        let enc_w = self.meta.negotiated.encode_width.max(640);
        let enc_h = self.meta.negotiated.encode_height.max(360);
        let native_label = if self.selected_native_res && (enc_w < cap_w || enc_h < cap_h) {
            format!("原生 ({cap_w}x{cap_h}→{enc_w}x{enc_h})")
        } else {
            format!("原生 ({cap_w}x{cap_h})")
        };
        let mut opts = vec![(native_label, None)];
        for &(w, h, label) in STANDARD_RES_PRESETS {
            // Keep standard 4K/2K/1080p/720p options, skipping presets identical to native
            // or larger than the host's native display unless virtual display is active.
            if (w == cap_w && h == cap_h) || (w > cap_w && h > cap_h && cap_w < 3840) {
                continue;
            }
            opts.push((format!("{label} ({w}x{h})"), Some((w, h))));
        }
        opts
    }
}

impl Drop for StreamViewport {
    fn drop(&mut self) {
        self.attachment.take();
        #[cfg(target_os = "macos")]
        self.macos_attachment.take();
        self.bridge.detach_renderer();
    }
}

impl Render for StreamViewport {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Ok(s) = self.backend.snapshot.lock() {
            theme::sync_theme(s.config.theme_mode, window.appearance());
        }
        if self.file_drag_over && !cx.has_active_drag() {
            self.file_drag_over = false;
        }

        let title = self.meta.device.hostname.clone();
        let cap_ms = self.hud.stats.capture_p50_us as f32 / 1000.0;
        let enc_ms = self.hud.stats.encode_p50_us as f32 / 1000.0;
        let rtt_ms = self.hud.stats.rtt_ms;
        let one_way_ms = rtt_ms * 0.5;
        let dec_us = if self.hud.local_decode_us > 0 {
            self.hud.local_decode_us
        } else {
            self.hud.stats.decode_p50_us
        };
        let dec_ms = dec_us as f32 / 1000.0;
        let ren_us = if self.hud.local_render_us > 0 {
            self.hud.local_render_us
        } else {
            self.hud.stats.render_p50_us
        };
        let ren_ms = ren_us as f32 / 1000.0;
        let total_ms = cap_ms + enc_ms + one_way_ms + dec_ms + ren_ms;

        let has_telemetry = total_ms > 0.0 || self.hud.stats.fps > 0 || rtt_ms > 0.0;
        let fps_display = if self.hud.stats.fps > 0 {
            self.hud.stats.fps
        } else {
            self.meta.negotiated.fps
        };
        let route_label = match self.hud.route {
            Some(RouteKind::LanDirect) => "局域网".to_string(),
            Some(RouteKind::EasyTierP2p) => "直连".to_string(),
            Some(RouteKind::EasyTierRelay) => "中继".to_string(),
            _ => "直连".to_string(),
        };
        let bar_meta = if has_telemetry {
            format!("{:.0} ms · {} fps", rtt_ms, fps_display)
        } else {
            format!("-- ms · {} fps", fps_display)
        };
        let bar_visible =
            !self.is_fullscreen || self.fullscreen_bar_revealed || self.active_popover.is_some();
        self.sync_overlay_rects(window, bar_visible);

        let mut root = div()
            .id("stream-viewport-root")
            .relative()
            .size_full()
            .bg(rgba(0x00000000))
            .track_focus(&self.focus_handle)
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if let Some(start_x) = this.dragging_bar {
                    let cur_x = f32::from(ev.position.x);
                    let delta = cur_x - start_x;
                    this.dragging_bar = Some(cur_x);
                    this.bar_offset_x = (this.bar_offset_x + delta).clamp(-380.0, 380.0);
                    cx.notify();
                    return;
                }
                this.handle_mouse_move(ev, window);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle);
                    if this.active_popover.is_some() {
                        this.active_popover = None;
                        cx.notify();
                    }
                    this.handle_mouse_button(ev.button, true, ev.position, window);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    if this.dragging_bar.take().is_some() {
                        cx.notify();
                        return;
                    }
                    this.handle_mouse_button(ev.button, false, ev.position, window);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, window, _cx| {
                    window.focus(&this.focus_handle);
                    this.handle_mouse_button(ev.button, true, ev.position, window);
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseUpEvent, window, _cx| {
                    this.handle_mouse_button(ev.button, false, ev.position, window);
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, ev: &MouseDownEvent, window, _cx| {
                    this.handle_mouse_button(ev.button, true, ev.position, window);
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, ev: &MouseUpEvent, window, _cx| {
                    this.handle_mouse_button(ev.button, false, ev.position, window);
                }),
            )
            .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _window, _cx| {
                this.handle_wheel(ev);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_key_event(&ev.keystroke, true, window, cx);
            }))
            .on_key_up(cx.listener(|this, ev: &KeyUpEvent, window, cx| {
                this.handle_key_event(&ev.keystroke, false, window, cx);
            }))
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _window, cx| {
                this.handle_modifiers_changed(ev, cx);
            }))
            .on_drag_move::<ExternalPaths>(cx.listener(|this, _ev, _window, cx| {
                if !this.file_drag_over {
                    this.file_drag_over = true;
                    cx.notify();
                }
            }))
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.file_drag_over = false;
                for path in paths.paths() {
                    this.backend.send(BackendCommand::SendFile {
                        device: this.meta.device.clone(),
                        path: path.clone(),
                    });
                }
                cx.notify();
            }));

        if self.file_drag_over {
            root = root.child(
                div()
                    .absolute()
                    .inset(px(16.0))
                    .rounded(px(12.0))
                    .bg(theme::modal_backdrop())
                    .border_2()
                    .border_dashed()
                    .border_color(theme::accent())
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text_on_accent())
                            .child(format!("松开立即发送文件至 {}", title)),
                    ),
            );
        }

        // Fullscreen top-edge reveal strip
        if self.is_fullscreen {
            root = root.child(
                div()
                    .id("fullscreen-top-trigger")
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(14.0))
                    .on_hover(cx.listener(|this, hovered: &bool, _w, cx| {
                        if *hovered && !this.fullscreen_bar_revealed {
                            this.fullscreen_bar_revealed = true;
                            cx.notify();
                        }
                    })),
            );
        }

        if bar_visible {
            let overlay = if !self.pill_expanded {
                div()
                    .absolute()
                    .top(px(8.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("stream-pill-collapsed")
                            .ml(px(self.bar_offset_x))
                            .cursor_pointer()
                            .h(px(28.0))
                            .px(px(12.0))
                            .rounded(px(99.0))
                            .bg(theme::bg_overlay_pill())
                            .border_1()
                            .border_color(theme::overlay_border())
                            .hover(|s| s.bg(theme::bg_overlay()))
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .on_hover(cx.listener(|this, hovered: &bool, _w, cx| {
                                if this.is_fullscreen && !hovered && this.active_popover.is_none()
                                {
                                    this.fullscreen_bar_revealed = false;
                                    cx.notify();
                                }
                            }))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pill_expanded = true;
                                cx.notify();
                            }))
                            .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(theme::green()))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::text_primary())
                                    .child(bar_meta.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_muted())
                                    .child("展开"),
                            ),
                    )
            } else {
                let mut container = div()
                    .absolute()
                    .top(px(12.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("stream-pill-expanded")
                            .ml(px(self.bar_offset_x))
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(99.0))
                            .bg(theme::bg_overlay_pill())
                            .border_1()
                            .border_color(theme::overlay_border())
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .on_hover(cx.listener(|this, hovered: &bool, _w, cx| {
                                if this.is_fullscreen && !hovered && this.active_popover.is_none()
                                {
                                    this.fullscreen_bar_revealed = false;
                                    cx.notify();
                                }
                            }))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                            // Grip for horizontal dragging
                            .child(
                                div()
                                    .id("bar-drag-grip")
                                    .cursor_pointer()
                                    .px(px(6.0))
                                    .py(px(4.0))
                                    .text_size(px(12.0))
                                    .text_color(theme::text_muted())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, ev: &MouseDownEvent, _w, cx| {
                                            cx.stop_propagation();
                                            this.dragging_bar = Some(f32::from(ev.position.x));
                                        }),
                                    )
                                    .child("::"),
                            )
                            // Group 1: Device Status
                            .child(
                                div()
                                    .px(px(6.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .w(px(7.0))
                                            .h(px(7.0))
                                            .rounded_full()
                                            .bg(theme::green()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme::text_primary())
                                            .child(title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(theme::text_muted())
                                            .child(bar_meta.clone()),
                                    ),
                            )
                            .child(bar_divider())
                            // Group 2: Display & Quality
                            .child(bar_ctl_btn(
                                "btn-pop-display",
                                Some("icons/devices.svg"),
                                "显示与画质",
                                self.active_popover == Some(ActivePopover::Display),
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.active_popover =
                                        if this.active_popover == Some(ActivePopover::Display) {
                                            None
                                        } else {
                                            Some(ActivePopover::Display)
                                        };
                                    cx.notify();
                                }),
                            ))
                            // Group 3: Keyboard & Mouse
                            .child(bar_ctl_btn(
                                "btn-pop-input",
                                Some("icons/keyboard.svg"),
                                "键鼠",
                                self.active_popover == Some(ActivePopover::Input),
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.active_popover =
                                        if this.active_popover == Some(ActivePopover::Input) {
                                            None
                                        } else {
                                            Some(ActivePopover::Input)
                                        };
                                    cx.notify();
                                }),
                            ))
                            // Group 4: Audio
                            .child(bar_ctl_btn(
                                "btn-audio",
                                Some("icons/volume.svg"),
                                if self.audio_muted { "已静音" } else { "声音" },
                                !self.audio_muted && self.meta.negotiated.audio_opus_frame_ms > 0,
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.toggle_audio_muted();
                                    cx.notify();
                                }),
                            ))
                            // Group 5: More
                            .child(bar_ctl_btn(
                                "btn-pop-more",
                                None,
                                "更多",
                                self.active_popover == Some(ActivePopover::More),
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.active_popover =
                                        if this.active_popover == Some(ActivePopover::More) {
                                            None
                                        } else {
                                            Some(ActivePopover::More)
                                        };
                                    cx.notify();
                                }),
                            ))
                            .child(bar_divider())
                            // Group 6: Fullscreen · Collapse · Disconnect
                            .child(bar_ctl_btn(
                                "btn-fullscreen",
                                Some("icons/fullscreen.svg"),
                                if self.is_fullscreen { "退出全屏" } else { "全屏" },
                                self.is_fullscreen,
                                false,
                                cx.listener(|this, _, window, cx| {
                                    this.toggle_fullscreen(window);
                                    cx.notify();
                                }),
                            ))
                            .child(bar_ctl_btn(
                                "btn-collapse",
                                None,
                                "收起",
                                false,
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.pill_expanded = false;
                                    this.active_popover = None;
                                    cx.notify();
                                }),
                            ))
                            .child(bar_ctl_btn(
                                "btn-disconnect",
                                None,
                                "断开",
                                false,
                                true,
                                cx.listener(|this, _, window, _cx| {
                                    this.disconnect_and_close(window);
                                }),
                            )),
                    );

                if let Some(pop) = self.active_popover {
                    container = container.child(match pop {
                        ActivePopover::Display => self.render_display_popover(cx).into_any_element(),
                        ActivePopover::Input => self.render_input_popover(cx).into_any_element(),
                        ActivePopover::More => self.render_more_popover(cx).into_any_element(),
                    });
                }
                container
            };

            root = root.child(overlay);
        }

        if should_show_diagnostic_overlay(&self.ui_state) {
            root = root.child(self.render_diagnostic_overlay(cx));
        }

        if self.ui_state.input_uipi_blocked {
            root = root.child(
                div()
                    .id("uipi-warning-pill")
                    .absolute()
                    .top(px(56.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("uipi-warning-card")
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(theme::bg_overlay())
                            .border_1()
                            .border_color(theme::amber())
                            .text_size(px(12.0))
                            .text_color(theme::text_primary())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                            .child("被控端当前前景为管理员窗口，请以管理员身份运行或安装 FluxDesk 服务以恢复输入控制"),
                    ),
            );
        }

        if self.show_hud {
            let cap_w = self.meta.negotiated.capture_width;
            let cap_h = self.meta.negotiated.capture_height;
            let bitrate_str = if self.hud.stats.bitrate_kbps > 0 {
                format!("{:.1} Mbps", self.hud.stats.bitrate_kbps as f32 / 1000.0)
            } else {
                format!(
                    "{:.0} Mbps",
                    self.meta.negotiated.bitrate_kbps as f32 / 1000.0
                )
            };
            let dec_mode = if self.ui_state.client_backend == MediaBackend::FfmpegSw {
                "软件解码"
            } else {
                "硬件加速"
            };
            let rtt_str = if has_telemetry {
                format!("{:.0} ms", rtt_ms)
            } else {
                "-- ms".to_string()
            };

            root = root.child(
                div()
                    .id("stream-hud-card")
                    .absolute()
                    .top(px(58.0))
                    .right(px(14.0))
                    .w(px(228.0))
                    .p(px(12.0))
                    .rounded(px(11.0))
                    .bg(theme::bg_overlay())
                    .border_1()
                    .border_color(theme::overlay_border())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                    .child(hud_kv("链路", route_label))
                    .child(hud_kv("延迟", rtt_str))
                    .child(hud_kv(
                        "画面",
                        format!("{cap_w}x{cap_h} @ {fps_display}"),
                    ))
                    .child(hud_kv("码率", bitrate_str))
                    .child(hud_kv("解码", dec_mode.to_string())),
            );
        }

        root
    }
}

impl StreamViewport {
    fn render_display_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let displays = self.remote_displays();
        let has_vdisp = self.supports_remote_virtual_display();
        let res_opts = self.resolution_options();
        let is_compat = self.ui_state.host_backend == MediaBackend::FfmpegOpenH264
            || self.ui_state.client_backend == MediaBackend::FfmpegSw;

        let mut disp_chips = div().flex().flex_wrap().gap(px(6.0));
        if displays.is_empty() {
            disp_chips = disp_chips.child(chip_btn(
                ("pop-disp-default", 0usize),
                format!(
                    "主屏 ({}x{})",
                    self.meta.negotiated.capture_width, self.meta.negotiated.capture_height
                ),
                true,
                cx.listener(|_, _, _, _| {}),
            ));
        } else {
            for (idx, d) in displays.iter().enumerate() {
                let label = if d.is_virtual {
                    format!("虚拟屏 ({}x{})", d.width, d.height)
                } else if d.is_primary {
                    format!("主屏 ({}x{})", d.width, d.height)
                } else {
                    format!("屏幕 {} ({}x{})", idx + 1, d.width, d.height)
                };
                let active = self
                    .active_display_id
                    .as_deref()
                    .map(|id| id.eq_ignore_ascii_case(&d.id))
                    .unwrap_or(idx == 0);
                let did = d.id.clone();
                disp_chips = disp_chips.child(chip_btn(
                    ("pop-disp", idx),
                    label,
                    active,
                    cx.listener(move |this, _, _, cx| {
                        this.switch_display(idx, did.clone());
                        cx.notify();
                    }),
                ));
            }
        }
        if has_vdisp {
            let v_active = self.active_display_id.as_deref() == Some("__virtual__");
            disp_chips = disp_chips.child(chip_btn(
                "pop-disp-virtual",
                "虚拟屏",
                v_active,
                cx.listener(|this, _, _, cx| {
                    this.switch_display(0, "__virtual__".to_string());
                    cx.notify();
                }),
            ));
        }

        let mut res_chips = div().flex().flex_wrap().gap(px(6.0));
        for (idx, (label, dims)) in res_opts.into_iter().enumerate() {
            let active = match dims {
                None => self.selected_native_res,
                Some((w, h)) => {
                    !self.selected_native_res
                        && self.meta.negotiated.encode_width == w
                        && self.meta.negotiated.encode_height == h
                }
            };
            res_chips = res_chips.child(chip_btn(
                ("pop-res", idx),
                label,
                active,
                cx.listener(move |this, _, _, cx| {
                    this.apply_resolution(dims);
                    cx.notify();
                }),
            ));
        }

        let mut fps_chips = div().flex().flex_wrap().gap(px(6.0));
        for (idx, &fps_val) in FPS_OPTIONS.iter().enumerate() {
            let active = self.meta.negotiated.fps == fps_val;
            fps_chips = fps_chips.child(chip_btn(
                ("pop-fps", idx),
                format!("{fps_val} fps"),
                active,
                cx.listener(move |this, _, _, cx| {
                    this.apply_fps(fps_val);
                    cx.notify();
                }),
            ));
        }

        let mut bitrate_chips = div().flex().flex_wrap().gap(px(6.0));
        for (idx, &(kbps, label)) in BITRATE_OPTIONS_KBPS.iter().enumerate() {
            let active = (i64::from(self.meta.negotiated.bitrate_kbps) - i64::from(kbps)).abs()
                <= 2500;
            bitrate_chips = bitrate_chips.child(chip_btn(
                ("pop-br", idx),
                label,
                active,
                cx.listener(move |this, _, _, cx| {
                    this.apply_bitrate(kbps);
                    cx.notify();
                }),
            ));
        }

        let mut scale_chips = div().flex().flex_wrap().gap(px(6.0));
        for (idx, (label, mode_val)) in SCALE_OPTIONS.iter().enumerate() {
            let m = *mode_val;
            scale_chips = scale_chips.child(chip_btn(
                ("pop-scale", idx),
                *label,
                self.scale_mode == m,
                cx.listener(move |this, _, _, cx| {
                    this.apply_scale_mode(m);
                    cx.notify();
                }),
            ));
        }

        let yuv444_active = self.meta.negotiated.yuv444;
        let match_res = self.match_client_resolution;

        div()
            .id("pop-display-panel")
            .w(px(336.0))
            .p(px(14.0))
            .rounded(px(12.0))
            .bg(theme::bg_overlay())
            .border_1()
            .border_color(theme::overlay_border())
            .flex()
            .flex_col()
            .gap(px(11.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(pop_section("显示器", disp_chips))
            .child(pop_section("分辨率", res_chips))
            .child(pop_section("帧率", fps_chips))
            .child(pop_section("码率", bitrate_chips))
            .child(pop_section("缩放比例", scale_chips))
            .child(pop_toggle_row(
                "自适应分辨率",
                "pop-match-res",
                match_res,
                cx.listener(move |this, _, window, cx| {
                    let next = !match_res;
                    this.match_client_resolution = next;
                    if next {
                        let scale = window.scale_factor();
                        let vp = window.viewport_size();
                        let w = ((f32::from(vp.width) * scale).round() as u32).max(640);
                        let h = ((f32::from(vp.height) * scale).round() as u32).max(480);
                        this.bridge.send_control_cmd(ControlMessage::RequestDisplayMatch {
                            width: w,
                            height: h,
                        });
                    } else {
                        this.bridge.send_control_cmd(ControlMessage::RequestDisplayMatch {
                            width: 0,
                            height: 0,
                        });
                    }
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "真彩 4:4:4",
                "pop-yuv444",
                yuv444_active,
                cx.listener(move |this, _, _, cx| {
                    this.bridge
                        .send_control_cmd(ControlMessage::SwitchYuv444 {
                            enable: !yuv444_active,
                        });
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "文字锐利增强",
                "pop-sharpen",
                self.sharpen,
                cx.listener(|this, _, _, cx| {
                    this.toggle_sharpen();
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "兼容模式",
                "pop-compat",
                is_compat,
                cx.listener(move |this, _, _, cx| {
                    this.bridge
                        .send_control_cmd(ControlMessage::SwitchCompatMode { enable: !is_compat });
                    cx.notify();
                }),
            ))
    }

    fn render_input_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let clip_sync = self
            .backend
            .snapshot
            .lock()
            .map(|s| s.config.stream_defaults.clipboard_sync)
            .unwrap_or(true);
        let cmd_ctrl_swap = !self.game_mode;

        div()
            .id("pop-input-panel")
            .w(px(276.0))
            .p(px(14.0))
            .rounded(px(12.0))
            .bg(theme::bg_overlay())
            .border_1()
            .border_color(theme::overlay_border())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(pop_toggle_row(
                "拦截本地系统快捷键",
                "pop-in-shortcuts",
                self.intercept_shortcuts,
                cx.listener(|this, _, _, cx| {
                    this.toggle_shortcuts();
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "同步剪切板",
                "pop-in-clip",
                clip_sync,
                cx.listener(move |this, _, _, cx| {
                    let mut cfg = this.backend.read_snapshot().config;
                    cfg.stream_defaults.clipboard_sync = !clip_sync;
                    this.backend.send(BackendCommand::SaveConfig(cfg));
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "指针锁定（相对鼠标）",
                "pop-in-lock",
                self.bridge.is_pointer_locked(),
                cx.listener(|this, _, _, cx| {
                    this.toggle_pointer_lock();
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "Mac Cmd 映射为 Win Ctrl",
                "pop-in-cmdctrl",
                cmd_ctrl_swap,
                cx.listener(|this, _, _, cx| {
                    this.toggle_cmd_ctrl_map();
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .id("pop-in-cad")
                    .cursor_pointer()
                    .h(px(30.0))
                    .rounded(px(8.0))
                    .bg(theme::overlay_btn_bg())
                    .border_1()
                    .border_color(theme::overlay_border())
                    .hover(|s| s.bg(theme::overlay_btn_hover()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(theme::text_primary())
                    .on_click(cx.listener(|this, _, _, _cx| {
                        this.send_ctrl_alt_del();
                    }))
                    .child("发送 Ctrl + Alt + Del"),
            )
    }

    fn render_more_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("pop-more-panel")
            .w(px(244.0))
            .p(px(14.0))
            .rounded(px(12.0))
            .bg(theme::bg_overlay())
            .border_1()
            .border_color(theme::overlay_border())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("pop-more-sendfile")
                    .cursor_pointer()
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme::overlay_btn_bg())
                    .border_1()
                    .border_color(theme::overlay_border())
                    .hover(|s| s.bg(theme::overlay_btn_hover()))
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .text_size(px(12.0))
                    .text_color(theme::text_primary())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_popover = None;
                        let dev = this.meta.device.clone();
                        let rx = cx.prompt_for_paths(PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: true,
                            prompt: Some("选择要发送的文件".into()),
                        });
                        cx.spawn(async move |this, cx| {
                            if let Ok(Ok(Some(paths))) = rx.await {
                                let _ = this.update(cx, |view, cx| {
                                    for path in paths {
                                        view.backend.send(BackendCommand::SendFile {
                                            device: dev.clone(),
                                            path,
                                        });
                                    }
                                    cx.notify();
                                });
                            }
                        })
                        .detach();
                        cx.notify();
                    }))
                    .child(icon("icons/send.svg", 13.0, theme::text_secondary()))
                    .child("发送文件到远端"),
            )
            .child(pop_toggle_row(
                "被控端隐私屏",
                "pop-more-privacy",
                self.privacy_screen,
                cx.listener(|this, _, _, cx| {
                    this.toggle_privacy_screen();
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "显示连接信息",
                "pop-more-hud",
                self.show_hud,
                cx.listener(|this, _, _, cx| {
                    this.show_hud = !this.show_hud;
                    cx.notify();
                }),
            ))
    }

    fn render_diagnostic_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let st = &self.ui_state;
        let (phase_label, dot_color) = match st.phase {
            StreamPhase::Connecting => ("正在连接", theme::amber()),
            StreamPhase::Negotiating => ("正在协商画质", theme::amber()),
            StreamPhase::ProbingFirstFrame => ("等待首帧画面", theme::amber()),
            StreamPhase::Reconfiguring => ("正在调整画面", theme::amber()),
            StreamPhase::Streaming => ("画面暂未更新", theme::amber()),
            StreamPhase::Error => ("连接异常", theme::red_text()),
        };

        let mut card = div()
            .id("stream-diagnostic-card")
            .w(px(360.0))
            .p(px(16.0))
            .rounded(px(12.0))
            .bg(theme::bg_overlay())
            .border_1()
            .border_color(theme::overlay_border())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(dot_color))
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::text_primary())
                                    .child(phase_label),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::text_secondary())
                            .child(self.meta.device.hostname.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(hud_kv(
                        "画面",
                        format!("{}x{} @ {} fps", st.encode_size.0, st.encode_size.1, st.fps),
                    ))
                    .child(hud_kv(
                        "状态",
                        format!("接收 {} fps · 渲染 {} fps", st.rx_fps, st.render_fps),
                    )),
            );

        if let Some(err) = &st.last_error {
            card = card.child(
                div()
                    .px(px(9.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .bg(theme::red_soft())
                    .text_size(px(12.0))
                    .text_color(theme::red_text())
                    .child(err.clone()),
            );
        }

        card = card.child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .pt(px(4.0))
                .child(chip_btn(
                    "btn-diag-copy",
                    if self.diag_copied {
                        "已复制"
                    } else {
                        "复制详情"
                    },
                    false,
                    cx.listener(|this, _, _, cx| {
                        let report = format_diagnostic_report(&this.meta, &this.ui_state);
                        cx.write_to_clipboard(ClipboardItem::new_string(report));
                        this.diag_copied = true;
                        cx.notify();
                    }),
                ))
                .child(chip_btn(
                    "btn-diag-compat",
                    "切换兼容模式",
                    true,
                    cx.listener(|this, _, _, cx| {
                        this.bridge
                            .send_control_cmd(ControlMessage::SwitchCompatMode { enable: true });
                        cx.notify();
                    }),
                )),
        );

        div()
            .id("stream-diagnostic-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .child(card)
    }
}

fn bar_divider() -> Div {
    div()
        .w(px(1.0))
        .h(px(16.0))
        .mx(px(2.0))
        .bg(theme::overlay_border())
}

fn bar_ctl_btn(
    id: impl Into<ElementId>,
    svg_path: Option<&'static str>,
    label: impl Into<SharedString>,
    active: bool,
    danger: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let label_str: SharedString = label.into();
    let (bg, text): (Hsla, Hsla) = if danger {
        (gpui::transparent_black(), theme::red_text())
    } else if active {
        (theme::accent_soft(), theme::accent())
    } else {
        (gpui::transparent_black(), theme::text_primary())
    };
    let mut btn = div()
        .id(id.into())
        .cursor_pointer()
        .h(px(28.0))
        .px(px(9.0))
        .rounded(px(99.0))
        .bg(bg)
        .hover(move |s| {
            if danger {
                s.bg(theme::red_soft())
            } else {
                s.bg(theme::overlay_btn_hover())
            }
        })
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(text)
        .on_click(on_click);
    if let Some(p) = svg_path {
        btn = btn.child(icon(p, 13.0, text));
    }
    btn.child(label_str)
}

fn chip_btn(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let label_str: SharedString = label.into();
    div()
        .id(id.into())
        .cursor_pointer()
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(7.0))
        .bg(if active {
            theme::accent_soft()
        } else {
            theme::bg_surface()
        })
        .border_1()
        .border_color(if active {
            theme::accent()
        } else {
            theme::border()
        })
        .hover(|s| s.border_color(theme::border_strong()))
        .text_size(px(12.0))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            theme::accent()
        } else {
            theme::text_secondary()
        })
        .on_click(on_click)
        .child(label_str)
}

fn pop_section(title: &'static str, body: Div) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .child(title),
        )
        .child(body)
}

fn pop_toggle_row(
    label: &'static str,
    id: &'static str,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme::text_primary())
                .child(label),
        )
        .child(
            div()
                .id(id)
                .cursor_pointer()
                .px(px(10.0))
                .py(px(3.0))
                .rounded(px(99.0))
                .bg(if enabled {
                    theme::accent()
                } else {
                    theme::border_strong()
                })
                .text_size(px(11.0))
                .text_color(if enabled {
                    theme::text_on_accent()
                } else {
                    theme::text_primary()
                })
                .on_click(on_click)
                .child(if enabled { "开启" } else { "关闭" }),
        )
}

fn hud_kv(key: &str, val: String) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .text_size(px(12.0))
        .child(div().text_color(theme::text_secondary()).child(key.to_string()))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text_primary())
                .child(val),
        )
}

fn modifiers_to_mask(mods: Modifiers) -> u8 {
    let mut mask = 0u8;
    if mods.control {
        mask |= 0x01;
    }
    if mods.shift {
        mask |= 0x02;
    }
    if mods.alt {
        mask |= 0x04;
    }
    if mods.platform {
        mask |= 0x08;
    }
    mask
}

fn extract_raw_hwnd(window: &Window) -> isize {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return 0;
    };
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => win32.hwnd.get(),
        RawWindowHandle::AppKit(appkit) => appkit.ns_view.as_ptr() as isize,
        _ => 0,
    }
}
