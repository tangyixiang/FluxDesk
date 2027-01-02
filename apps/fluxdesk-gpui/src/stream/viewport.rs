use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fluxdesk_core::{
    HudMode, LiveStreamHudStats, RouteKind, StreamPhase, StreamUiState, VideoScaleMode,
    backend_cli_name, gpui_key_to_hid_usage,
};
use fluxdesk_proto::{
    ControlMessage, DisplayInfo, InputEvent, MediaBackend, OsKind, StreamQualityMode, VideoCodec,
};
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
enum ControlTab {
    Quality,
    Control,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrbDockEdge {
    Right,
    Left,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy)]
struct OrbDragState {
    start_x: f32,
    start_y: f32,
    cur_x: f32,
    cur_y: f32,
    moved: bool,
}

const ORB_SIZE: f32 = 36.0;
const ORB_TUCK_OFFSET: f32 = 10.0;
const ORB_IDLE_TUCK_MS: u64 = 2500;
const PANEL_WIDTH: f32 = 300.0;
const BITRATE_OPTIONS_MBPS: &[u32] = &[10, 20, 40, 60];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HudFingerprint {
    rtt_ms: u32,
    frm_tenths: u32,
    fps: u16,
    bitrate_100kbps: u32,
    loss_tenths: u32,
    fec_pct: u32,
    route_code: u8,
}

/// Transparent GPUI interactive overlay composited above the native video layer.
pub struct StreamViewport {
    backend: BackendHandle,
    bridge: Arc<StreamBridge>,
    window_closing: Arc<AtomicBool>,
    meta: ActiveStreamMeta,
    desired_fps: u16,
    desired_bitrate_kbps: u32,
    quality_mode: StreamQualityMode,
    manual_bitrate_override: bool,
    adv_open: bool,
    focus_handle: FocusHandle,
    attachment: Option<StreamInputAttachment>,
    #[cfg(target_os = "macos")]
    macos_attachment: Option<MacOsInputAttachment>,
    panel_open: bool,
    active_tab: ControlTab,
    orb_edge: OrbDockEdge,
    orb_ratio: f32,
    orb_hovered: bool,
    orb_tucked: bool,
    orb_last_active: Instant,
    orb_drag: Option<OrbDragState>,
    hud_mode: HudMode,
    is_fullscreen: bool,
    game_mode: bool,
    scale_mode: VideoScaleMode,
    // 临时关闭文字锐利增强选项
    // sharpen: bool,
    srgb_color_space: bool,
    match_client_resolution: bool,
    selected_native_res: bool,
    active_display_id: Option<String>,
    active_display_index: u32,
    audio_muted: bool,
    clipboard_sync: bool,
    privacy_screen: bool,
    manual_pointer_lock: bool,
    intercept_shortcuts: bool,
    local_notice: Option<(String, Instant)>,
    file_drag_over: bool,
    suppressed_hotkey_hid: Option<u16>,
    last_modifiers: Modifiers,
    remote_buttons_down: u8,
    last_hud_fingerprint: HudFingerprint,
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
    bitrate_kbps: u32,
    host_backend: u8,
    client_backend: u8,
    yuv444: bool,
    compat_mode: bool,
    privacy_screen_active: bool,
    overlay_visible: bool,
    input_uipi_blocked: bool,
    status_notice: Option<String>,
    last_error: Option<String>,
    rx_fps: u16,
    render_fps: u16,
    reconnect_attempt: u8,
    reconnect_max: u8,
}

const FPS_OPTIONS: &[u16] = &[30, 60, 120];
const STANDARD_RES_PRESETS: &[(u32, u32, &str)] = &[
    (3840, 2160, "4K"),
    (2560, 1440, "2K"),
    (1920, 1080, "1080p"),
    (1280, 720, "720p"),
];
const SCALE_OPTIONS: &[(&str, VideoScaleMode)] = &[
    ("适应", VideoScaleMode::Contain),
    ("1:1", VideoScaleMode::Original),
    ("铺满", VideoScaleMode::Cover),
];

fn backend_short_name(b: MediaBackend) -> &'static str {
    match b {
        MediaBackend::FfmpegNvenc => "NVENC",
        MediaBackend::FfmpegAmf => "AMF",
        MediaBackend::FfmpegQsv => "QSV",
        MediaBackend::FfmpegMf => "MF",
        MediaBackend::FfmpegOpenH264 => "OpenH264",
        MediaBackend::FfmpegVpx => "VP9",
        MediaBackend::FfmpegD3d11va => "D3D11VA",
        MediaBackend::FfmpegSw => "SW",
        MediaBackend::MacosVt => "VT",
        MediaBackend::AndroidMediacodec => "MediaCodec",
        MediaBackend::IosVt => "VT",
    }
}

fn short_res_tag(w: u32, h: u32) -> String {
    match (w, h) {
        (3840, 2160) => "4K".to_string(),
        (2560, 1440) => "2K".to_string(),
        (1920, 1080) => "1080p".to_string(),
        (1280, 720) => "720p".to_string(),
        _ => format!("{w}x{h}"),
    }
}

fn ui_fingerprint(st: &StreamUiState, overlay_visible: bool) -> UiFingerprint {
    let phase = match st.phase {
        StreamPhase::Connecting => 0,
        StreamPhase::Negotiating => 1,
        StreamPhase::ProbingFirstFrame => 2,
        StreamPhase::Streaming => 3,
        StreamPhase::Reconfiguring => 4,
        StreamPhase::Error => 5,
        StreamPhase::Reconnecting => 6,
        StreamPhase::Disconnected => 7,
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
            MediaBackend::AndroidMediacodec => 9,
            MediaBackend::IosVt => 10,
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
        bitrate_kbps: st.bitrate_kbps,
        host_backend: backend_code(st.host_backend),
        client_backend: backend_code(st.client_backend),
        yuv444: st.yuv444,
        compat_mode: st.compat_mode,
        privacy_screen_active: st.privacy_screen_active,
        overlay_visible,
        input_uipi_blocked: st.input_uipi_blocked,
        status_notice: st.status_notice.clone(),
        last_error: st.last_error.clone(),
        rx_fps,
        render_fps,
        reconnect_attempt: st.reconnect_attempt,
        reconnect_max: st.reconnect_max,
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

fn hud_fingerprint(hud: &LiveStreamHudStats) -> HudFingerprint {
    let route_code = match hud.route {
        Some(RouteKind::LanDirect) => 1,
        Some(RouteKind::DirectUdpP2p) => 2,
        Some(RouteKind::EasyTierP2p) => 3,
        Some(RouteKind::EasyTierRelay) => 4,
        Some(RouteKind::Offline) | None => 0,
    };
    let dec_us = if hud.local_decode_us > 0 {
        hud.local_decode_us
    } else {
        hud.stats.decode_p50_us
    };
    let ren_us = if hud.local_render_us > 0 {
        hud.local_render_us
    } else {
        hud.stats.render_p50_us
    };
    let frm_ms = (hud.stats.capture_p50_us
        .saturating_add(hud.stats.encode_p50_us)
        .saturating_add(dec_us)
        .saturating_add(ren_us)) as f32
        / 1000.0;
    HudFingerprint {
        rtt_ms: hud.stats.rtt_ms.round().max(0.0) as u32,
        frm_tenths: (frm_ms * 10.0).round().max(0.0) as u32,
        fps: hud.stats.fps,
        bitrate_100kbps: hud.stats.bitrate_kbps / 100,
        loss_tenths: (hud.stats.loss_rate_pct * 10.0).round().max(0.0) as u32,
        fec_pct: hud.stats.fec_overhead_pct.round().max(0.0) as u32,
        route_code,
    }
}

impl StreamViewport {
    pub fn new(
        backend: BackendHandle,
        bridge: Arc<StreamBridge>,
        meta: ActiveStreamMeta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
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

        bridge
            .window_active
            .store(window.is_window_active(), Ordering::Relaxed);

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
                cx.notify();
            }
            this.sync_renderer_bounds(window);
        })
        .detach();

        cx.observe_window_activation(window, |this, window, cx| {
            #[cfg(not(target_os = "macos"))]
            let _ = cx;
            let active = window.is_window_active();
            this.bridge.window_active.store(active, Ordering::Relaxed);
            if !active {
                this.remote_buttons_down = 0;
                #[cfg(target_os = "macos")]
                if let Some(att) = &mut this.macos_attachment {
                    att.clear_pressed_keys();
                    att.refresh_pointer_lock();
                }
                this.bridge.send_input(InputEvent::ReleaseAllKeys);
            } else {
                #[cfg(target_os = "macos")]
                if let Some(att) = &mut this.macos_attachment {
                    let was_active = this.bridge.is_accessibility_tap_active();
                    if att.try_attach_event_tap() && !was_active {
                        cx.notify();
                    }
                    att.refresh_pointer_lock();
                    super::input_macos::notify_cursor_updated();
                }
            }
        })
        .detach();

        let window_closing = Arc::new(AtomicBool::new(false));
        let backend_close = backend.clone();
        let bridge_close = Arc::clone(&bridge);
        let closing_flag = Arc::clone(&window_closing);
        let session_id_close = meta.session_id.clone();
        window.on_window_should_close(cx, move |_window, _cx| {
            closing_flag.store(true, Ordering::Relaxed);
            bridge_close.detach_renderer();
            backend_close.send(BackendCommand::DisconnectStream {
                session_id: session_id_close.clone(),
            });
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
                    .timer(Duration::from_millis(40))
                    .await;
                if timer_closing.load(Ordering::Relaxed) {
                    break;
                }
                let mut closed = false;
                let mut pending_hotkey = None;
                let keep_going = this.update(cx, |view, cx| {
                    if view.bridge.active_meta().is_none() {
                        closed = true;
                        return;
                    }
                    pending_hotkey = view.bridge.take_local_hotkey();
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
                        if st.bitrate_kbps > 0 {
                            view.meta.negotiated.bitrate_kbps = st.bitrate_kbps;
                        }
                        view.meta.negotiated.host_backend = st.host_backend;
                        view.meta.negotiated.client_backend = st.client_backend;
                        view.meta.negotiated.yuv444 = st.yuv444;
                        view.privacy_screen = st.privacy_screen_active;
                        if st.status_notice != view.ui_state.status_notice {
                            match st.status_notice {
                                Some(ref msg) => {
                                    view.local_notice = Some((msg.clone(), Instant::now()));
                                    should_notify = true;
                                }
                                None => {
                                    if view.local_notice.as_ref().is_some_and(|(m, _)| {
                                        view.ui_state.status_notice.as_deref() == Some(m.as_str())
                                    }) {
                                        view.local_notice = None;
                                        should_notify = true;
                                    }
                                }
                            }
                        }
                        let fp = ui_fingerprint(&st, visible);
                        if fp != view.last_ui_fingerprint {
                            if let Some(live_meta) = view.bridge.active_meta() {
                                view.meta.route_label = live_meta.route_label;
                            }
                            view.last_ui_fingerprint = fp;
                            view.ui_state = st;
                            should_notify = true;
                        }
                    }
                    if let Some(shot_res) = view.bridge.take_screenshot_result() {
                        match shot_res {
                            Ok(path) => {
                                let name = path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("screenshot.png");
                                view.show_notice(format!("截图已保存: {name}"));
                            }
                            Err(err) => {
                                view.show_notice(format!("截图失败: {err}"));
                            }
                        }
                        should_notify = true;
                    }
                    if let Some((_, ts)) = &view.local_notice {
                        if ts.elapsed() >= Duration::from_secs(4) {
                            view.local_notice = None;
                            should_notify = true;
                        }
                    }
                    if view.hud_mode != HudMode::Off || view.panel_open {
                        if let Some(hud) = view.bridge.snapshot_hud() {
                            let fp = hud_fingerprint(&hud);
                            if fp != view.last_hud_fingerprint {
                                view.last_hud_fingerprint = fp;
                                view.hud = hud;
                                should_notify = true;
                            }
                        }
                    }
                    let should_tuck = !view.panel_open
                        && !view.orb_hovered
                        && view.orb_drag.is_none()
                        && view.orb_last_active.elapsed() >= Duration::from_millis(ORB_IDLE_TUCK_MS);
                    if should_tuck != view.orb_tucked {
                        view.orb_tucked = should_tuck;
                        should_notify = true;
                    }
                    if should_notify {
                        cx.notify();
                    }
                });
                if let Some(hid) = pending_hotkey {
                    let _ = weak_win.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |view, cx| {
                            view.trigger_local_hotkey(hid, window, cx);
                        });
                    });
                }
                if closed {
                    if !timer_closing.swap(true, Ordering::Relaxed) {
                        let _ = weak_win.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    break;
                }
                if keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();

        let game_mode = meta.game_mode;
        let scale_mode = meta.scale_mode;
        // 临时关闭文字锐利增强选项
        // let sharpen = meta.sharpen;
        let srgb_color_space = meta.srgb_color_space;
        let audio_muted = meta.audio_muted.load(Ordering::Relaxed);
        let clipboard_sync = meta.clipboard_enabled.load(Ordering::Relaxed);
        let manual_pointer_lock = bridge.pointer_lock_manual.load(Ordering::Relaxed);
        let intercept_shortcuts = bridge.intercept_shortcuts.load(Ordering::Relaxed);
        let (match_client_resolution, selected_native_res, preset_display_id, quality_mode, hud_mode) =
            backend
                .snapshot
                .lock()
                .ok()
                .map(|s| {
                    let p = s
                        .config
                        .device_presets
                        .get(&meta.device.device_id)
                        .unwrap_or(&s.config.stream_defaults);
                    (
                        meta.remote_display_match_supported && p.match_client_resolution,
                        p.width.is_none() || p.height.is_none(),
                        p.display_id.clone(),
                        p.quality_mode,
                        s.config.hud_mode,
                    )
                })
                .unwrap_or((false, true, None, StreamQualityMode::Auto, HudMode::Off));
        if quality_mode != StreamQualityMode::Auto {
            bridge.send_control_cmd(ControlMessage::SetQualityMode { mode: quality_mode });
        }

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

        let desired_fps = meta.negotiated.fps.max(15);
        let desired_bitrate_kbps = meta.negotiated.bitrate_kbps.clamp(2_000, 150_000);

        Self {
            backend,
            bridge,
            window_closing,
            meta,
            desired_fps,
            desired_bitrate_kbps,
            quality_mode,
            manual_bitrate_override: false,
            adv_open: false,
            focus_handle: cx.focus_handle(),
            attachment,
            #[cfg(target_os = "macos")]
            macos_attachment,
            panel_open: false,
            active_tab: ControlTab::Quality,
            orb_edge: OrbDockEdge::Right,
            orb_ratio: 0.22,
            orb_hovered: false,
            orb_tucked: false,
            orb_last_active: Instant::now(),
            orb_drag: None,
            hud_mode,
            is_fullscreen: window.is_fullscreen(),
            game_mode,
            scale_mode,
            // 临时关闭文字锐利增强选项
            // sharpen,
            srgb_color_space,
            match_client_resolution,
            selected_native_res,
            active_display_id,
            active_display_index,
            audio_muted,
            clipboard_sync,
            privacy_screen: initial_ui_state.privacy_screen_active,
            manual_pointer_lock,
            intercept_shortcuts,
            local_notice: None,
            file_drag_over: false,
            suppressed_hotkey_hid: None,
            last_modifiers: Modifiers::default(),
            remote_buttons_down: 0,
            last_hud_fingerprint: HudFingerprint::default(),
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

    /// Compute the orb's top-left `(x, y)` in logical window coordinates.
    fn compute_orb_pos(&self, vw: f32, vh: f32) -> (f32, f32) {
        if let Some(drag) = self.orb_drag {
            if drag.moved {
                let x = (drag.cur_x - ORB_SIZE * 0.5).clamp(0.0, (vw - ORB_SIZE).max(0.0));
                let y = (drag.cur_y - ORB_SIZE * 0.5).clamp(0.0, (vh - ORB_SIZE).max(0.0));
                return (x, y);
            }
        }
        let tuck = if self.orb_tucked && !self.panel_open && !self.orb_hovered {
            ORB_TUCK_OFFSET
        } else {
            -8.0
        };
        let min_x = 12.0;
        let max_x = (vw - ORB_SIZE - 12.0).max(min_x);
        let min_y = 12.0;
        let max_y = (vh - ORB_SIZE - 12.0).max(min_y);
        let r = self.orb_ratio.clamp(0.05, 0.95);
        match self.orb_edge {
            OrbDockEdge::Right => (vw - ORB_SIZE + tuck, min_y + (max_y - min_y) * r),
            OrbDockEdge::Left => (-tuck, min_y + (max_y - min_y) * r),
            OrbDockEdge::Top => (min_x + (max_x - min_x) * r, -tuck),
            OrbDockEdge::Bottom => (min_x + (max_x - min_x) * r, vh - ORB_SIZE + tuck),
        }
    }

    fn is_cross_mac_win(&self) -> bool {
        matches!(
            (OsKind::current(), self.meta.remote_os),
            (OsKind::MacOs, OsKind::Windows) | (OsKind::Windows, OsKind::MacOs)
        )
    }

    fn estimated_panel_height(&self) -> f32 {
        match self.active_tab {
            ControlTab::Quality => {
                let extra_disp = if self.remote_displays().len() > 1
                    || self.supports_remote_virtual_display()
                {
                    56.0
                } else {
                    0.0
                };
                let extra_adv = if self.adv_open {
                    let yuv_h = if self.meta.supports_yuv444 || self.meta.negotiated.yuv444 {
                        30.0
                    } else {
                        0.0
                    };
                    let srgb_h = if cfg!(target_os = "macos") { 30.0 } else { 0.0 };
                    124.0 + yuv_h + srgb_h
                } else {
                    0.0
                };
                404.0 + extra_disp + extra_adv
            }
            ControlTab::Control => {
                let win_keys = if self.meta.remote_os == OsKind::Windows {
                    90.0
                } else {
                    0.0
                };
                let privacy_h = if self.meta.remote_privacy_supported {
                    30.0
                } else {
                    0.0
                };
                let cmd_ctrl_h = if self.is_cross_mac_win() { 30.0 } else { 0.0 };
                let perm_h = if !self.bridge.is_accessibility_tap_active() {
                    24.0
                } else {
                    0.0
                };
                248.0 + win_keys + privacy_h + cmd_ctrl_h + perm_h
            }
        }
    }

    /// Compute inward-opening panel `(x, y, w, h)` anchored near the orb and clamped inside viewport.
    fn compute_panel_rect(&self, vw: f32, vh: f32, orb_x: f32, orb_y: f32) -> [f32; 4] {
        let pw = PANEL_WIDTH.min((vw - 24.0).max(240.0));
        let ph = self.estimated_panel_height().min((vh - 24.0).max(200.0));
        let gap = 8.0;
        let (x, y) = match self.orb_edge {
            OrbDockEdge::Right => (
                (orb_x - pw - gap).clamp(12.0, (vw - pw - 12.0).max(12.0)),
                orb_y.clamp(12.0, (vh - ph - 12.0).max(12.0)),
            ),
            OrbDockEdge::Left => (
                (orb_x + ORB_SIZE + gap).clamp(12.0, (vw - pw - 12.0).max(12.0)),
                orb_y.clamp(12.0, (vh - ph - 12.0).max(12.0)),
            ),
            OrbDockEdge::Top => (
                (orb_x + ORB_SIZE * 0.5 - pw * 0.5).clamp(12.0, (vw - pw - 12.0).max(12.0)),
                (orb_y + ORB_SIZE + gap).clamp(12.0, (vh - ph - 12.0).max(12.0)),
            ),
            OrbDockEdge::Bottom => (
                (orb_x + ORB_SIZE * 0.5 - pw * 0.5).clamp(12.0, (vw - pw - 12.0).max(12.0)),
                (orb_y - ph - gap).clamp(12.0, (vh - ph - 12.0).max(12.0)),
            ),
        };
        [x, y, pw, ph]
    }

    fn snap_orb_to_nearest_edge(&mut self, cx_pos: f32, cy_pos: f32, vw: f32, vh: f32) {
        let w = vw.max(1.0);
        let h = vh.max(1.0);
        let d_left = cx_pos.max(0.0);
        let d_right = (w - cx_pos).max(0.0);
        let d_top = cy_pos.max(0.0);
        let d_bottom = (h - cy_pos).max(0.0);
        let min_d = d_left.min(d_right).min(d_top).min(d_bottom);
        if (min_d - d_right).abs() < 0.5 {
            self.orb_edge = OrbDockEdge::Right;
            self.orb_ratio = ((cy_pos - ORB_SIZE * 0.5) / (h - ORB_SIZE).max(1.0)).clamp(0.05, 0.95);
        } else if (min_d - d_left).abs() < 0.5 {
            self.orb_edge = OrbDockEdge::Left;
            self.orb_ratio = ((cy_pos - ORB_SIZE * 0.5) / (h - ORB_SIZE).max(1.0)).clamp(0.05, 0.95);
        } else if (min_d - d_top).abs() < 0.5 {
            self.orb_edge = OrbDockEdge::Top;
            self.orb_ratio = ((cx_pos - ORB_SIZE * 0.5) / (w - ORB_SIZE).max(1.0)).clamp(0.05, 0.95);
        } else {
            self.orb_edge = OrbDockEdge::Bottom;
            self.orb_ratio = ((cx_pos - ORB_SIZE * 0.5) / (w - ORB_SIZE).max(1.0)).clamp(0.05, 0.95);
        }
        self.orb_last_active = Instant::now();
        self.orb_tucked = false;
    }

    fn sync_overlay_rects(&self, window: &Window) -> ((f32, f32), Option<[f32; 4]>) {
        let vp = window.viewport_size();
        let vw = f32::from(vp.width);
        let vh = f32::from(vp.height);
        let (orb_x, orb_y) = self.compute_orb_pos(vw, vh);
        let mut rects = Vec::with_capacity(4);
        rects.push([orb_x, orb_y, ORB_SIZE, ORB_SIZE]);
        let panel_rect = if self.panel_open {
            let pr = self.compute_panel_rect(vw, vh, orb_x, orb_y);
            rects.push(pr);
            Some(pr)
        } else {
            None
        };
        if self.ui_state.input_uipi_blocked {
            let w = 520.0;
            rects.push([(vw - w) * 0.5, 16.0, w, 36.0]);
        }
        if should_show_diagnostic_overlay(&self.ui_state) {
            rects.push([(vw - 360.0) * 0.5, (vh - 260.0) * 0.5, 360.0, 260.0]);
        }
        // Mini HUD is intentionally click-through and omitted from overlay_rects.
        self.bridge.panel_open.store(self.panel_open, Ordering::Relaxed);
        self.bridge.set_overlay_rects(rects);
        ((orb_x, orb_y), panel_rect)
    }

    fn show_notice(&mut self, msg: impl Into<String>) {
        self.local_notice = Some((msg.into(), Instant::now()));
    }

    fn ensure_accessibility_tap(&mut self, notice: &str) -> bool {
        if self.bridge.is_accessibility_tap_active() {
            return true;
        }
        #[cfg(target_os = "macos")]
        if let Some(att) = &mut self.macos_attachment {
            if att.try_attach_event_tap() {
                return true;
            }
        }
        self.show_notice(notice);
        self.backend
            .send(BackendCommand::OpenPermission("accessibility".to_string()));
        false
    }

    fn toggle_pointer_lock(&mut self) {
        if !self.manual_pointer_lock && !self.ensure_accessibility_tap("指针锁定需要授予辅助功能权限") {
            return;
        }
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
            self.panel_open = false;
        }
        self.persist_device_preset();
    }

    fn active_display_max_fps(&self) -> u16 {
        let displays = self.remote_displays();
        let active = self
            .active_display_id
            .as_deref()
            .and_then(|id| displays.iter().find(|d| d.id.eq_ignore_ascii_case(id)))
            .or_else(|| displays.iter().find(|d| d.is_primary))
            .or_else(|| displays.first());
        match active.map(|d| d.refresh_hz).unwrap_or(0) {
            hz if hz >= 30 => u16::try_from(hz).unwrap_or(120),
            _ => 120,
        }
    }

    fn apply_quality_mode(&mut self, mode: StreamQualityMode) {
        self.quality_mode = mode;
        self.manual_bitrate_override = false;
        self.bridge
            .send_control_cmd(ControlMessage::SetQualityMode { mode });
        let label = match mode {
            StreamQualityMode::Auto => "智能均衡",
            StreamQualityMode::Smooth => "流畅优先",
            StreamQualityMode::Sharp => "清晰优先",
        };
        self.show_notice(format!("自适应策略: {label}"));
        self.persist_device_preset();
    }

    fn cycle_hud_mode(&mut self) {
        self.hud_mode = self.hud_mode.next();
        if self.hud_mode != HudMode::Off {
            if let Some(hud) = self.bridge.snapshot_hud() {
                self.last_hud_fingerprint = hud_fingerprint(&hud);
                self.hud = hud;
            }
        }
        if let Ok(mut cfg) = self.backend.snapshot.lock().map(|s| s.config.clone()) {
            cfg.hud_mode = self.hud_mode;
            self.backend.send(BackendCommand::SaveConfig(cfg));
        }
    }

    fn apply_bitrate(&mut self, bitrate_kbps: u32) {
        let clamped = bitrate_kbps.clamp(2_000, 150_000);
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
        let fps = self.desired_fps.max(15);
        self.desired_bitrate_kbps = clamped;
        self.manual_bitrate_override = true;
        self.meta.negotiated.bitrate_kbps = clamped;
        self.bridge
            .send_control_cmd(ControlMessage::RequestStreamReconfig {
                width,
                height,
                fps,
                bitrate_kbps: clamped,
            });
        self.show_notice(format!("码率上限: {} Mbps", clamped / 1000));
        self.persist_device_preset();
    }

    fn capture_screenshot(&mut self) {
        let dir = fluxdesk_platform::FluxDeskPaths::discover()
            .map(|p| p.transfers_dir.join("screenshots"))
            .unwrap_or_else(|_| std::env::temp_dir().join("fluxdesk-screenshots"));
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let safe_host: String = self
            .meta
            .device
            .hostname
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let path = dir.join(format!("fluxdesk-{safe_host}-{ts}.png"));
        self.bridge.request_screenshot(path);
        self.show_notice("正在截取远端画面...");
    }

    fn send_hid_combo(&self, modifiers_hids: &[u16], key_hid: u16, mod_mask: u8) {
        self.bridge.flush_mouse_before_action();
        for &m in modifiers_hids {
            self.bridge.send_input(InputEvent::Key {
                hid_usage: m,
                pressed: true,
                modifiers: mod_mask,
            });
        }
        self.bridge.send_input(InputEvent::Key {
            hid_usage: key_hid,
            pressed: true,
            modifiers: mod_mask,
        });
        self.bridge.send_input(InputEvent::Key {
            hid_usage: key_hid,
            pressed: false,
            modifiers: mod_mask,
        });
        for &m in modifiers_hids.iter().rev() {
            self.bridge.send_input(InputEvent::Key {
                hid_usage: m,
                pressed: false,
                modifiers: 0,
            });
        }
    }

    fn reconnect_session(&self) {
        self.backend.send(BackendCommand::ReconnectStream {
            session_id: self.meta.session_id.clone(),
        });
    }

    fn close_stream_window(&self, window: &mut Window) {
        let sid = self.meta.session_id.clone();
        self.window_closing.store(true, Ordering::Relaxed);
        self.bridge.detach_renderer();
        self.backend
            .send(BackendCommand::DisconnectStream { session_id: sid });
        window.remove_window();
    }

    fn set_match_client_resolution(&mut self, enable: bool, window: &Window) {
        if !self.meta.remote_display_match_supported {
            self.match_client_resolution = false;
            return;
        }
        self.match_client_resolution = enable;
        if enable {
            let scale = window.scale_factor();
            let vp = window.viewport_size();
            let w = ((f32::from(vp.width) * scale).round() as u32).max(640);
            let h = ((f32::from(vp.height) * scale).round() as u32).max(480);
            self.selected_native_res = true;
            self.bridge
                .send_control_cmd(ControlMessage::RequestDisplayMatch { width: w, height: h });
        } else {
            self.bridge
                .send_control_cmd(ControlMessage::RequestDisplayMatch { width: 0, height: 0 });
        }
        self.persist_device_preset();
    }

    fn prompt_send_files(&mut self, cx: &mut Context<Self>) {
        self.panel_open = false;
        let dev = self.meta.device.clone();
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
    }

    fn toggle_audio_muted(&mut self) {
        self.audio_muted = self.bridge.toggle_audio_muted();
    }

    fn toggle_privacy_screen(&mut self) {
        if !self.meta.remote_privacy_supported {
            self.show_notice("当前被控端系统不支持隐私屏");
            return;
        }
        let target = !self.privacy_screen;
        self.privacy_screen = target;
        self.bridge
            .send_control_cmd(ControlMessage::PrivacyScreenToggle { enabled: target });
    }

    fn toggle_shortcuts(&mut self) {
        if !self.ensure_accessibility_tap("拦截系统快捷键需要授予辅助功能权限") {
            return;
        }
        self.intercept_shortcuts = !self.intercept_shortcuts;
        self.bridge
            .intercept_shortcuts
            .store(self.intercept_shortcuts, Ordering::Relaxed);
    }

    fn toggle_clipboard_sync(&mut self) {
        self.clipboard_sync = !self.clipboard_sync;
        self.bridge.set_clipboard_enabled(self.clipboard_sync);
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

    // 临时关闭文字锐利增强选项
    // fn toggle_sharpen(&mut self) {
    //     self.sharpen = !self.sharpen;
    //     self.bridge.set_sharpen(self.sharpen);
    //     self.persist_device_preset();
    // }

    #[cfg(target_os = "macos")]
    fn toggle_srgb_color_space(&mut self) {
        self.srgb_color_space = !self.srgb_color_space;
        self.bridge.set_srgb_color_space(self.srgb_color_space);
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
        preset.fps = u32::from(self.desired_fps);
        preset.bitrate_kbps = self.desired_bitrate_kbps;
        preset.swap_cmd_ctrl = !self.game_mode;
        preset.scale_mode = self.scale_mode;
        // 临时关闭文字锐利增强，强制保持默认关闭
        // preset.sharpen = self.sharpen;
        preset.sharpen = false;
        preset.srgb_color_space = self.srgb_color_space;
        preset.fullscreen = self.is_fullscreen;
        preset.match_client_resolution = self.match_client_resolution;
        preset.quality_mode = self.quality_mode;
        cfg.hud_mode = self.hud_mode;
        cfg.device_presets.insert(device_id, preset);
        self.backend.send(BackendCommand::SaveConfig(cfg));
    }

    fn apply_resolution(&mut self, dims: Option<(u32, u32)>) {
        self.selected_native_res = dims.is_none();
        let (width, height) = dims.unwrap_or((0, 0));
        let fps = self.desired_fps.max(15);
        let bitrate_kbps = self.desired_bitrate_kbps.max(3000);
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
        let bitrate_kbps = self.desired_bitrate_kbps.max(3000);
        self.desired_fps = fps;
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

    fn apply_scale_mode(&mut self, mode: VideoScaleMode) {
        self.scale_mode = mode;
        self.bridge.set_scale_mode(mode);
        self.persist_device_preset();
    }

    fn disconnect_and_close(&self, window: &mut Window) {
        self.window_closing.store(true, Ordering::Relaxed);
        self.bridge.detach_renderer();
        self.backend.send(BackendCommand::DisconnectStream {
            session_id: self.meta.session_id.clone(),
        });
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

    fn handle_mouse_move(&mut self, event: &MouseMoveEvent, window: &Window) {
        if self.bridge.is_pointer_locked() {
            return;
        }
        if event.pressed_button.is_none() && self.remote_buttons_down != 0 {
            self.release_stale_remote_buttons(event.position, window);
        }
        let (x, y) = self.map_abs_coords(event.position, window);
        self.bridge.send_input(InputEvent::MouseMoveAbs {
            display_id: self.active_display_index,
            x,
            y,
        });
        #[cfg(target_os = "macos")]
        super::input_macos::apply_remote_cursor_at(
            &self.bridge,
            f32::from(event.position.x),
            f32::from(event.position.y),
        );
    }

    fn send_mouse_button_code(
        &mut self,
        code: u8,
        pressed: bool,
        pos: Point<Pixels>,
        window: &Window,
    ) {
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

    fn handle_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        pos: Point<Pixels>,
        window: &Window,
    ) {
        self.send_mouse_button_code(mouse_button_code(button), pressed, pos, window);
    }

    /// Release a remote button if a canvas drag ended over a local overlay that stops propagation.
    fn release_remote_button_if_down(
        &mut self,
        button: MouseButton,
        pos: Point<Pixels>,
        window: &Window,
    ) {
        let code = mouse_button_code(button);
        if (self.remote_buttons_down & (1u8 << code)) != 0 {
            self.send_mouse_button_code(code, false, pos, window);
        }
    }

    /// Release any remote buttons still marked down after a drag ended outside the window.
    fn release_stale_remote_buttons(&mut self, pos: Point<Pixels>, window: &Window) {
        let stuck = self.remote_buttons_down;
        for code in 0..5u8 {
            if (stuck & (1u8 << code)) != 0 {
                self.send_mouse_button_code(code, false, pos, window);
            }
        }
    }

    fn handle_wheel(&self, event: &ScrollWheelEvent) {
        self.bridge.flush_mouse_before_action();
        let (dx, dy) = match event.delta {
            ScrollDelta::Lines(pt) => (pt.x * 120.0, pt.y * 120.0),
            // 120 WHEEL_DELTA ~= 3 lines ~= 48 logical pixels on macOS trackpad/mouse.
            ScrollDelta::Pixels(pt) => (
                (f32::from(pt.x) * 2.5).clamp(-600.0, 600.0),
                (f32::from(pt.y) * 2.5).clamp(-600.0, 600.0),
            ),
        };
        if dx != 0.0 || dy != 0.0 {
            self.bridge.push_wheel_delta(dx, dy);
        }
    }

    fn trigger_local_hotkey(
        &mut self,
        hid: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match hid {
            0x29 if self.panel_open => {
                self.panel_open = false;
                self.orb_last_active = Instant::now();
                cx.notify();
                true
            }
            0x10 => {
                self.panel_open = !self.panel_open;
                if self.panel_open {
                    if let Some(hud) = self.bridge.snapshot_hud() {
                        self.last_hud_fingerprint = hud_fingerprint(&hud);
                        self.hud = hud;
                    }
                }
                self.orb_tucked = false;
                self.orb_last_active = Instant::now();
                cx.notify();
                true
            }
            0x0F => {
                self.toggle_pointer_lock();
                cx.notify();
                true
            }
            0x0B => {
                self.cycle_hud_mode();
                cx.notify();
                true
            }
            0x09 => {
                self.toggle_fullscreen(window);
                cx.notify();
                true
            }
            _ => false,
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
        if pressed && self.panel_open && keystroke.key.eq_ignore_ascii_case("escape") {
            self.suppressed_hotkey_hid = hid_opt;
            self.trigger_local_hotkey(0x29, window, cx);
            return;
        }
        let hotkey_mods_match = if cfg!(target_os = "windows") {
            keystroke.modifiers.control
                && keystroke.modifiers.shift
                && keystroke.modifiers.platform
                && !keystroke.modifiers.alt
        } else {
            keystroke.modifiers.control
                && keystroke.modifiers.shift
                && !keystroke.modifiers.alt
                && !keystroke.modifiers.platform
        };
        if pressed && hotkey_mods_match {
            if let Some(hid) = hid_opt {
                if self.trigger_local_hotkey(hid, window, cx) {
                    self.suppressed_hotkey_hid = Some(hid);
                    return;
                }
            }
        }

        if self.bridge.is_native_keyboard_active() {
            return;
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
        if self.bridge.is_native_keyboard_active() {
            self.last_modifiers = event.modifiers;
            return;
        }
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
        let native_label = format!("原生 {}", short_res_tag(cap_w, cap_h));
        let mut opts = vec![(native_label, None)];
        for &(w, h, label) in STANDARD_RES_PRESETS {
            if (w == cap_w && h == cap_h) || (w > cap_w && h > cap_h && cap_w < 3840) {
                continue;
            }
            opts.push((label.to_string(), Some((w, h))));
        }
        opts
    }
}

impl Drop for StreamViewport {
    fn drop(&mut self) {
        self.window_closing.store(true, Ordering::Relaxed);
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
        let frm_ms = cap_ms + enc_ms + dec_ms + ren_ms;
        let loss_pct = self.hud.stats.loss_rate_pct;
        let fec_pct = self.hud.stats.fec_overhead_pct;

        let has_telemetry = frm_ms > 0.0 || self.hud.stats.fps > 0 || rtt_ms > 0.0;
        let fps_display = if self.hud.stats.fps > 0 {
            self.hud.stats.fps
        } else {
            self.meta.negotiated.fps
        };
        let route_label = match self.hud.route {
            Some(RouteKind::LanDirect) => "局域网".to_string(),
            Some(RouteKind::DirectUdpP2p) => "UDP 直连".to_string(),
            Some(RouteKind::EasyTierP2p) => "隧道 P2P".to_string(),
            Some(RouteKind::EasyTierRelay) => "中继".to_string(),
            _ => "直连".to_string(),
        };
        let bar_meta = if has_telemetry {
            format!("{:.0}ms · {}fps · loss {:.1}%", rtt_ms, fps_display, loss_pct)
        } else {
            format!("--ms · {}fps · loss --%", fps_display)
        };
        let ((orb_x, orb_y), panel_rect) = self.sync_overlay_rects(window);

        let mut root = div()
            .id("stream-viewport-root")
            .relative()
            .size_full()
            .bg(rgba(0x00000000))
            .track_focus(&self.focus_handle)
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if let Some(ref mut drag) = this.orb_drag {
                    let nx = f32::from(ev.position.x);
                    let ny = f32::from(ev.position.y);
                    drag.cur_x = nx;
                    drag.cur_y = ny;
                    let dx = nx - drag.start_x;
                    let dy = ny - drag.start_y;
                    if !drag.moved && (dx * dx + dy * dy) > 16.0 {
                        drag.moved = true;
                        this.panel_open = false;
                        this.orb_tucked = false;
                    }
                    cx.notify();
                    return;
                }
                this.handle_mouse_move(ev, window);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle);
                    if this.panel_open {
                        this.panel_open = false;
                        this.orb_last_active = Instant::now();
                        cx.notify();
                    }
                    this.handle_mouse_button(ev.button, true, ev.position, window);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    if let Some(drag) = this.orb_drag.take() {
                        if drag.moved {
                            let vp = window.viewport_size();
                            this.snap_orb_to_nearest_edge(
                                drag.cur_x,
                                drag.cur_y,
                                f32::from(vp.width),
                                f32::from(vp.height),
                            );
                        } else {
                            this.panel_open = !this.panel_open;
                            this.orb_tucked = false;
                            this.orb_last_active = Instant::now();
                        }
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
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, ev: &MouseDownEvent, window, _cx| {
                    this.handle_mouse_button(ev.button, true, ev.position, window);
                }),
            )
            .on_mouse_up(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, ev: &MouseUpEvent, window, _cx| {
                    this.handle_mouse_button(ev.button, false, ev.position, window);
                }),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, ev: &MouseDownEvent, window, _cx| {
                    this.handle_mouse_button(ev.button, true, ev.position, window);
                }),
            )
            .on_mouse_up(
                MouseButton::Navigate(NavigationDirection::Forward),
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

        // Magnetic 4-edge floating orb (stays clearly discoverable while tucked on edge).
        let orb_opacity = if self.panel_open || self.orb_hovered || self.orb_drag.is_some() {
            1.0
        } else if self.orb_tucked {
            0.68
        } else {
            0.90
        };
        let worst_bad =
            has_telemetry && (loss_pct >= 5.0 || rtt_ms > 80.0 || frm_ms > 35.0);
        let worst_warn = has_telemetry
            && !worst_bad
            && (loss_pct >= 1.0 || rtt_ms >= 35.0 || frm_ms >= 20.0);
        let status_dot = match self.ui_state.phase {
            StreamPhase::Streaming if worst_bad => theme::red_text(),
            StreamPhase::Streaming if worst_warn => theme::amber(),
            StreamPhase::Streaming => theme::green(),
            StreamPhase::Error | StreamPhase::Disconnected => theme::red_text(),
            _ => theme::amber(),
        };
        root = root.child(
            div()
                .id("stream-floating-orb")
                .absolute()
                .left(px(orb_x))
                .top(px(orb_y))
                .w(px(ORB_SIZE))
                .h(px(ORB_SIZE))
                .rounded_full()
                .opacity(orb_opacity)
                .cursor_pointer()
                .bg(if self.panel_open {
                    theme::accent()
                } else {
                    theme::bg_overlay_pill()
                })
                .border_1()
                .border_color(if self.panel_open {
                    theme::accent()
                } else {
                    theme::overlay_border()
                })
                .flex()
                .items_center()
                .justify_center()
                .relative()
                .on_hover(cx.listener(|this, hovered: &bool, _w, cx| {
                    this.orb_hovered = *hovered;
                    if *hovered {
                        this.orb_tucked = false;
                    } else {
                        this.orb_last_active = Instant::now();
                    }
                    cx.notify();
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _w, cx| {
                        cx.stop_propagation();
                        let sx = f32::from(ev.position.x);
                        let sy = f32::from(ev.position.y);
                        this.orb_drag = Some(OrbDragState {
                            start_x: sx,
                            start_y: sy,
                            cur_x: sx,
                            cur_y: sy,
                            moved: false,
                        });
                        this.orb_tucked = false;
                        this.orb_last_active = Instant::now();
                        cx.notify();
                    }),
                )
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                        this.release_remote_button_if_down(ev.button, ev.position, window);
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(
                    MouseButton::Middle,
                    cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                        this.release_remote_button_if_down(ev.button, ev.position, window);
                        cx.stop_propagation();
                    }),
                )
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .child(icon(
                    "icons/sliders.svg",
                    15.0,
                    if self.panel_open {
                        theme::text_on_accent()
                    } else {
                        theme::text_primary()
                    },
                ))
                .child(
                    div()
                        .absolute()
                        .top(px(4.0))
                        .right(px(4.0))
                        .w(px(6.0))
                        .h(px(6.0))
                        .rounded_full()
                        .bg(status_dot),
                ),
        );

        if let Some([px_x, px_y, px_w, px_h]) = panel_rect {
            root = root.child(self.render_control_panel(
                px_x,
                px_y,
                px_w,
                px_h,
                &title,
                &bar_meta,
                &route_label,
                status_dot,
                cx,
            ));
        }

        if should_show_diagnostic_overlay(&self.ui_state) {
            root = root.child(self.render_diagnostic_overlay(cx));
        }

        if self.ui_state.input_uipi_blocked {
            root = root.child(
                div()
                    .id("uipi-warning-pill")
                    .absolute()
                    .top(px(16.0))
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
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                                    this.release_remote_button_if_down(
                                        ev.button,
                                        ev.position,
                                        window,
                                    );
                                    cx.stop_propagation();
                                }),
                            )
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_mouse_up(
                                MouseButton::Right,
                                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                                    this.release_remote_button_if_down(
                                        ev.button,
                                        ev.position,
                                        window,
                                    );
                                    cx.stop_propagation();
                                }),
                            )
                            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                            .child("被控端当前前景为管理员窗口，请以管理员身份运行或安装 FluxDesk 服务以恢复输入控制"),
                    ),
            );
        }

        if let Some((ref notice, ts)) = self.local_notice {
            if ts.elapsed() < Duration::from_secs(4) {
                let top_offset = if self.ui_state.input_uipi_blocked {
                    54.0
                } else {
                    16.0
                };
                root = root.child(
                    div()
                        .id("stream-notice-pill")
                        .absolute()
                        .top(px(top_offset))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .bg(theme::bg_overlay())
                                .border_1()
                                .border_color(theme::overlay_border())
                                .text_size(px(12.0))
                                .text_color(theme::text_primary())
                                .child(notice.clone()),
                        ),
                );
            }
        }

        if self.hud_mode != HudMode::Off {
            root = root.child(self.render_performance_hud(
                &route_label,
                status_dot,
                has_telemetry,
                rtt_ms,
                frm_ms,
                enc_ms,
                dec_ms,
                ren_ms,
                fps_display,
                loss_pct,
                fec_pct,
            ));
        }

        root
    }
}

impl StreamViewport {
    #[allow(clippy::too_many_arguments)]
    fn render_performance_hud(
        &self,
        route_label: &str,
        status_dot: Hsla,
        has_telemetry: bool,
        rtt_ms: f32,
        frm_ms: f32,
        enc_ms: f32,
        dec_ms: f32,
        ren_ms: f32,
        fps_display: u16,
        loss_pct: f32,
        fec_pct: f32,
    ) -> impl IntoElement {
        let rtt_color = if !has_telemetry {
            theme::text_primary()
        } else if rtt_ms > 80.0 {
            theme::red_text()
        } else if rtt_ms >= 35.0 {
            theme::amber_text()
        } else {
            theme::green_text()
        };
        let frm_color = if !has_telemetry {
            theme::text_primary()
        } else if frm_ms > 35.0 {
            theme::red_text()
        } else if frm_ms >= 20.0 {
            theme::amber_text()
        } else {
            theme::green_text()
        };
        let loss_color = if !has_telemetry {
            theme::text_primary()
        } else if loss_pct >= 5.0 {
            theme::red_text()
        } else if loss_pct >= 1.0 {
            theme::amber_text()
        } else {
            theme::green_text()
        };
        let target_fps = f32::from(self.desired_fps.max(15));
        let fps_color = if !has_telemetry {
            theme::text_primary()
        } else if f32::from(fps_display) < target_fps * 0.65 {
            theme::red_text()
        } else if f32::from(fps_display) < target_fps * 0.88 {
            theme::amber_text()
        } else {
            theme::text_primary()
        };

        let rtt_val = if has_telemetry {
            format!("{:.0}", rtt_ms)
        } else {
            "--".to_string()
        };
        let frm_val = if has_telemetry {
            if self.hud_mode == HudMode::Detailed {
                format!("{:.1}", frm_ms)
            } else {
                format!("{:.0}", frm_ms)
            }
        } else {
            "--".to_string()
        };
        let mbps_val = if self.hud.stats.bitrate_kbps > 0 {
            format!("{:.1}", self.hud.stats.bitrate_kbps as f32 / 1000.0)
        } else {
            "--".to_string()
        };
        let target_mbps = (self.meta.negotiated.bitrate_kbps as f32 / 1000.0).max(1.0);
        let loss_val = if has_telemetry {
            format!("{:.1}%", loss_pct)
        } else {
            "--%".to_string()
        };

        let sep = || div().text_color(theme::text_muted()).opacity(0.6).child("·");

        let mut hud_wrap = div().id("stream-perf-hud").absolute().top(px(10.0));
        hud_wrap = if self.orb_edge == OrbDockEdge::Right && self.orb_ratio < 0.16 {
            hud_wrap.left(px(12.0))
        } else {
            hud_wrap.right(px(12.0))
        };

        if self.hud_mode == HudMode::Compact {
            return hud_wrap.child(
                div()
                    .px(px(11.0))
                    .py(px(5.0))
                    .rounded(px(99.0))
                    .bg(theme::bg_overlay_pill())
                    .border_1()
                    .border_color(theme::overlay_border())
                    .opacity(0.92)
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text_primary())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(status_dot))
                            .child(route_label.to_string()),
                    )
                    .child(div().text_color(theme::text_muted()).opacity(0.55).child("|"))
                    .child(hud_metric_span(rtt_val, "ms", rtt_color))
                    .child(sep())
                    .child(hud_metric_span(frm_val, "ms frm", frm_color))
                    .child(sep())
                    .child(hud_metric_span(fps_display.to_string(), "FPS", fps_color))
                    .child(sep())
                    .child(hud_metric_span(mbps_val, "Mbps", theme::text_primary()))
                    .child(sep())
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme::text_muted())
                                    .child("loss"),
                            )
                            .child(div().text_color(loss_color).child(loss_val)),
                    ),
            );
        }

        // Detailed 2-row telemetry card matching prototype.
        let cap_w = self.meta.negotiated.capture_width;
        let cap_h = self.meta.negotiated.capture_height;
        let enc_w = self.meta.negotiated.encode_width;
        let enc_h = self.meta.negotiated.encode_height;
        let auto_downscaled = self.selected_native_res && (enc_w < cap_w || enc_h < cap_h);
        let is_sw_decode = self.ui_state.client_backend == MediaBackend::FfmpegSw;
        let decode_overloaded = is_sw_decode && dec_ms > 16.0;
        let dec_color = if decode_overloaded {
            theme::red_text()
        } else if dec_ms > 12.0 {
            theme::amber_text()
        } else {
            theme::text_secondary()
        };

        let mode_prefix = match self.quality_mode {
            StreamQualityMode::Auto => "智能",
            StreamQualityMode::Smooth => "流畅",
            StreamQualityMode::Sharp => "清晰",
        };
        let (badge_text, badge_bg, badge_fg) = if decode_overloaded && !auto_downscaled {
            ("解码受限".to_string(), theme::red_soft(), theme::red_text())
        } else if auto_downscaled {
            (
                format!("{mode_prefix} · 自动 {}", short_res_tag(enc_w, enc_h)),
                theme::amber_soft(),
                theme::amber_text(),
            )
        } else if loss_pct >= 5.0 {
            (
                format!("{mode_prefix} · 抗丢包"),
                theme::amber_soft(),
                theme::amber_text(),
            )
        } else {
            (
                mode_prefix.to_string(),
                theme::accent_soft(),
                theme::accent(),
            )
        };

        let codec_tag = match self.ui_state.codec {
            VideoCodec::Hevc => "HEVC",
            VideoCodec::H264 => "H.264",
            VideoCodec::Vp9 => "VP9",
        };
        let chroma = if self.meta.negotiated.yuv444 {
            "4:4:4"
        } else {
            "4:2:0"
        };
        let res_detail = if auto_downscaled {
            format!("{enc_w}x{enc_h} (原生 {})", short_res_tag(cap_w, cap_h))
        } else {
            format!("{enc_w}x{enc_h}")
        };
        let host_short = backend_short_name(self.ui_state.host_backend);
        let client_short = backend_short_name(self.ui_state.client_backend);

        hud_wrap.child(
            div()
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(10.0))
                .bg(theme::bg_overlay())
                .border_1()
                .border_color(theme::overlay_border())
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(status_dot))
                                .child(route_label.to_string()),
                        )
                        .child(div().text_color(theme::text_muted()).opacity(0.55).child("|"))
                        .child(hud_metric_span(rtt_val, "ms", rtt_color))
                        .child(sep())
                        .child(hud_metric_span(frm_val, "ms frm", frm_color))
                        .child(sep())
                        .child(hud_metric_span(fps_display.to_string(), "FPS", fps_color))
                        .child(sep())
                        .child(hud_metric_span(
                            format!("{mbps_val}/{target_mbps:.0}"),
                            "Mbps",
                            theme::text_primary(),
                        ))
                        .child(sep())
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::text_muted())
                                        .child("loss"),
                                )
                                .child(div().text_color(loss_color).child(loss_val)),
                        )
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(badge_bg)
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(badge_fg)
                                .child(badge_text),
                        ),
                )
                .child(
                    div()
                        .pt(px(5.0))
                        .border_t_1()
                        .border_color(theme::border())
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .text_size(px(11.0))
                        .text_color(theme::text_secondary())
                        .child(format!("{codec_tag} {chroma}"))
                        .child(sep())
                        .child(res_detail)
                        .child(sep())
                        .child(format!("编码 {enc_ms:.1}ms {host_short}"))
                        .child(sep())
                        .child(
                            div()
                                .text_color(dec_color)
                                .child(format!("解码 {dec_ms:.1}ms {client_short}")),
                        )
                        .child(sep())
                        .child(format!("渲染 {ren_ms:.1}ms"))
                        .child(sep())
                        .child(format!("FEC {fec_pct:.0}%")),
                ),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_control_panel(
        &self,
        x: f32,
        y: f32,
        width: f32,
        max_height: f32,
        title: &str,
        bar_meta: &str,
        route_label: &str,
        status_dot: Hsla,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let body: AnyElement = match self.active_tab {
            ControlTab::Quality => self.render_quality_tab(cx).into_any_element(),
            ControlTab::Control => self.render_control_tab(cx).into_any_element(),
        };

        let tab_btn = |id: &'static str, label: &'static str, tab: ControlTab, active: bool| {
            div()
                .id(id)
                .flex_1()
                .cursor_pointer()
                .h(px(26.0))
                .rounded(px(7.0))
                .bg(if active {
                    theme::accent_soft()
                } else {
                    gpui::transparent_black()
                })
                .hover(move |s| {
                    if active {
                        s
                    } else {
                        s.bg(theme::overlay_btn_hover())
                    }
                })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active {
                    theme::accent()
                } else {
                    theme::text_secondary()
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.active_tab = tab;
                    cx.notify();
                }))
                .child(label)
        };

        let codec_tag = match self.ui_state.codec {
            VideoCodec::Hevc => "HEVC",
            VideoCodec::H264 => "H.264",
            VideoCodec::Vp9 => "VP9",
        };
        let hw_left = format!(
            "{route_label} · {codec_tag} ({} -> {})",
            backend_short_name(self.ui_state.host_backend),
            backend_short_name(self.ui_state.client_backend),
        );
        let enc_w = self.meta.negotiated.encode_width;
        let enc_h = self.meta.negotiated.encode_height;
        let cap_w = self.meta.negotiated.capture_width;
        let cap_h = self.meta.negotiated.capture_height;
        let hw_right = if self.selected_native_res && (enc_w < cap_w || enc_h < cap_h) {
            format!("{enc_w}x{enc_h} (原 {})", short_res_tag(cap_w, cap_h))
        } else {
            format!("{enc_w}x{enc_h}")
        };

        div()
            .id("stream-control-panel")
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(width))
            .max_h(px(max_height))
            .p(px(12.0))
            .rounded(px(12.0))
            .bg(theme::bg_overlay())
            .border_1()
            .border_color(theme::overlay_border())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.release_remote_button_if_down(ev.button, ev.position, window);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.release_remote_button_if_down(ev.button, ev.position, window);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.release_remote_button_if_down(ev.button, ev.position, window);
                    cx.stop_propagation();
                }),
            )
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            // Header: hostname + latency/loss + 6 quick icon actions
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.5))
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(status_dot))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme::text_primary())
                                            .child(title.to_string()),
                                    ),
                            )
                            .child(
                                div()
                                    .pl(px(12.0))
                                    .text_size(px(10.5))
                                    .text_color(theme::text_muted())
                                    .child(bar_meta.to_string()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .flex_shrink_0()
                            .child(panel_icon_btn(
                                "pnl-act-hud",
                                "icons/activity.svg",
                                self.hud_mode != HudMode::Off,
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.cycle_hud_mode();
                                    cx.notify();
                                }),
                            ))
                            .child(panel_icon_btn(
                                "pnl-act-audio",
                                "icons/volume.svg",
                                !self.audio_muted && self.meta.negotiated.audio_opus_frame_ms > 0,
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.toggle_audio_muted();
                                    cx.notify();
                                }),
                            ))
                            .child(panel_icon_btn(
                                "pnl-act-shot",
                                "icons/camera.svg",
                                false,
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.capture_screenshot();
                                    cx.notify();
                                }),
                            ))
                            .child(panel_icon_btn(
                                "pnl-act-send",
                                "icons/send.svg",
                                false,
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.prompt_send_files(cx);
                                    cx.notify();
                                }),
                            ))
                            .child(panel_icon_btn(
                                "pnl-act-fs",
                                "icons/fullscreen.svg",
                                self.is_fullscreen,
                                false,
                                cx.listener(|this, _, window, cx| {
                                    this.toggle_fullscreen(window);
                                    cx.notify();
                                }),
                            ))
                            .child(panel_icon_btn(
                                "pnl-act-disconnect",
                                "icons/close.svg",
                                false,
                                true,
                                cx.listener(|this, _, window, _cx| {
                                    this.disconnect_and_close(window);
                                }),
                            )),
                    ),
            )
            // 2-Tab Segmented Switch
            .child(
                div()
                    .p(px(3.0))
                    .rounded(px(9.0))
                    .bg(theme::bg_surface())
                    .border_1()
                    .border_color(theme::border())
                    .flex()
                    .items_center()
                    .gap(px(3.0))
                    .child(tab_btn(
                        "tab-quality",
                        "画质",
                        ControlTab::Quality,
                        self.active_tab == ControlTab::Quality,
                    ))
                    .child(tab_btn(
                        "tab-control",
                        "控制",
                        ControlTab::Control,
                        self.active_tab == ControlTab::Control,
                    )),
            )
            // Scroll-safe Active Tab Body
            .child(
                div()
                    .id("stream-panel-body-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            // Compact 1-line real hardware status footer
            .child(
                div()
                    .pt(px(6.0))
                    .border_t_1()
                    .border_color(theme::border())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .text_size(px(10.5))
                    .text_color(theme::text_muted())
                    .child(hw_left)
                    .child(hw_right),
            )
    }

    fn render_quality_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let displays = self.remote_displays();
        let has_vdisp = self.supports_remote_virtual_display();
        let show_displays = displays.len() > 1 || has_vdisp;
        let res_opts = self.resolution_options();
        let match_res = self.match_client_resolution;
        let yuv444_active = self.meta.negotiated.yuv444;
        let is_compat = self.ui_state.compat_mode;

        let mode_meta = if self.manual_bitrate_override {
            "手动码率"
        } else {
            match self.quality_mode {
                StreamQualityMode::Auto => "动态平衡",
                StreamQualityMode::Smooth => "帧率优先",
                StreamQualityMode::Sharp => "原生清晰",
            }
        };
        let mode_choices = [
            ("智能", StreamQualityMode::Auto),
            ("流畅", StreamQualityMode::Smooth),
            ("清晰", StreamQualityMode::Sharp),
        ];
        let mut mode_row = div().flex().items_center().gap(px(5.0));
        for (idx, &(label, mode_val)) in mode_choices.iter().enumerate() {
            let active = !self.manual_bitrate_override && self.quality_mode == mode_val;
            mode_row = mode_row.child(
                div()
                    .id(("q-mode", idx))
                    .flex_1()
                    .cursor_pointer()
                    .h(px(28.0))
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
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active {
                        theme::accent()
                    } else {
                        theme::text_secondary()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.apply_quality_mode(mode_val);
                        cx.notify();
                    }))
                    .child(label),
            );
        }

        let mut col = div().flex().flex_col().gap(px(9.0)).child(
            pop_section_with_meta("自适应策略", mode_meta, theme::accent(), mode_row),
        );

        if show_displays {
            let mut disp_chips = div().flex().flex_wrap().gap(px(5.0));
            for (idx, d) in displays.iter().enumerate() {
                let tag = short_res_tag(d.width, d.height);
                let label = if d.is_virtual {
                    format!("虚拟屏 {tag}")
                } else if d.is_primary {
                    format!("主屏 {tag}")
                } else {
                    format!("屏 {} {tag}", idx + 1)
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
            col = col.child(pop_section("显示器", disp_chips));
        }

        let mut res_chips = div().flex().flex_wrap().gap(px(5.0));
        if self.meta.remote_display_match_supported {
            res_chips = res_chips.child(chip_btn(
                "pop-res-auto",
                "自适应",
                match_res,
                cx.listener(|this, _, window, cx| {
                    this.set_match_client_resolution(true, window);
                    cx.notify();
                }),
            ));
        }
        for (idx, (label, dims)) in res_opts.into_iter().enumerate() {
            let active = !match_res
                && match dims {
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
                cx.listener(move |this, _, window, cx| {
                    if this.match_client_resolution {
                        this.set_match_client_resolution(false, window);
                    }
                    this.apply_resolution(dims);
                    cx.notify();
                }),
            ));
        }

        let max_disp_fps = self.active_display_max_fps();
        let valid_fps: Vec<u16> = FPS_OPTIONS
            .iter()
            .copied()
            .filter(|&f| f <= max_disp_fps)
            .collect();
        let mut fps_row = div().flex().items_center().gap(px(5.0));
        for (idx, fps_val) in valid_fps.into_iter().enumerate() {
            let active = self.desired_fps == fps_val;
            fps_row = fps_row.child(
                chip_btn(
                    ("pop-fps", idx),
                    format!("{fps_val} fps"),
                    active,
                    cx.listener(move |this, _, _, cx| {
                        this.apply_fps(fps_val);
                        cx.notify();
                    }),
                )
                .flex_1()
                .flex()
                .items_center()
                .justify_center(),
            );
        }

        let mut scale_row = div().flex().items_center().gap(px(5.0));
        for (idx, (label, mode_val)) in SCALE_OPTIONS.iter().enumerate() {
            let m = *mode_val;
            scale_row = scale_row.child(
                chip_btn(
                    ("pop-scale", idx),
                    *label,
                    self.scale_mode == m,
                    cx.listener(move |this, _, _, cx| {
                        this.apply_scale_mode(m);
                        cx.notify();
                    }),
                )
                .flex_1()
                .flex()
                .items_center()
                .justify_center(),
            );
        }

        col = col
            .child(pop_section("分辨率", res_chips))
            .child(pop_section_with_meta(
                "帧率上限",
                format!("宿主 {max_disp_fps}Hz"),
                theme::text_muted(),
                fps_row,
            ))
            .child(pop_section("画面缩放", scale_row));

        // Collapsible Advanced Quality Drawer
        let adv_trigger = div()
            .id("pop-adv-trigger")
            .cursor_pointer()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .bg(theme::overlay_btn_bg())
            .border_1()
            .border_color(theme::border())
            .hover(|s| s.bg(theme::overlay_btn_hover()))
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::text_secondary())
            .on_click(cx.listener(|this, _, _, cx| {
                this.adv_open = !this.adv_open;
                cx.notify();
            }))
            .child("高级画质")
            .child(icon(
                if self.adv_open {
                    "icons/chevron-up.svg"
                } else {
                    "icons/chevron-down.svg"
                },
                13.0,
                theme::text_muted(),
            ));

        let mut adv_section = div().flex().flex_col().gap(px(6.0)).child(adv_trigger);
        if self.adv_open {
            let cur_mbps = (self.desired_bitrate_kbps / 1000).clamp(2, 150);
            let mut br_chips = div().flex().flex_wrap().gap(px(5.0)).child(chip_btn(
                "pop-br-auto",
                "自动",
                !self.manual_bitrate_override,
                cx.listener(|this, _, _, cx| {
                    this.apply_quality_mode(this.quality_mode);
                    cx.notify();
                }),
            ));
            for (idx, &mbps) in BITRATE_OPTIONS_MBPS.iter().enumerate() {
                let active = self.manual_bitrate_override && cur_mbps == mbps;
                br_chips = br_chips.child(chip_btn(
                    ("pop-br", idx),
                    format!("{mbps}M"),
                    active,
                    cx.listener(move |this, _, _, cx| {
                        this.apply_bitrate(mbps * 1000);
                        cx.notify();
                    }),
                ));
            }
            let mut adv_box = div()
                .p(px(8.0))
                .rounded(px(8.0))
                .bg(theme::bg_surface())
                .border_1()
                .border_color(theme::border())
                .flex()
                .flex_col()
                .gap(px(9.0))
                .child(pop_section("码率上限", br_chips));

            if self.meta.supports_yuv444 || yuv444_active {
                let tag = if !self.meta.supports_hw_yuv444 {
                    Some("软解")
                } else {
                    None
                };
                adv_box = adv_box.child(pop_toggle_row_tagged(
                    "真彩 4:4:4",
                    tag,
                    "pop-yuv444",
                    yuv444_active,
                    cx.listener(move |this, _, _, cx| {
                        this.bridge
                            .send_control_cmd(ControlMessage::SwitchYuv444 {
                                enable: !yuv444_active,
                            });
                        cx.notify();
                    }),
                ));
            }
            adv_box = adv_box.child(pop_toggle_row(
                "兼容模式 (软编/软解)",
                "pop-compat",
                is_compat,
                cx.listener(move |this, _, _, cx| {
                    this.bridge
                        .send_control_cmd(ControlMessage::SwitchCompatMode { enable: !is_compat });
                    cx.notify();
                }),
            ));
            #[cfg(target_os = "macos")]
            {
                adv_box = adv_box.child(pop_toggle_row(
                    "标准 sRGB 色域",
                    "pop-srgb-color",
                    self.srgb_color_space,
                    cx.listener(|this, _, _, cx| {
                        this.toggle_srgb_color_space();
                        cx.notify();
                    }),
                ));
            }
            adv_section = adv_section.child(adv_box);
        }

        col.child(adv_section)
    }

    fn render_control_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let clip_sync = self.clipboard_sync;
        let cmd_ctrl_swap = !self.game_mode;
        let tap_active = self.bridge.is_accessibility_tap_active();
        let locked = tap_active && self.bridge.is_pointer_locked();
        let shortcuts_on = tap_active && self.intercept_shortcuts;

        let mut col = div().flex().flex_col().gap(px(10.0));

        if self.meta.remote_os == OsKind::Windows {
            let row1 = div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    chip_btn(
                        "pop-in-cad",
                        "Ctrl + Alt + Del",
                        false,
                        cx.listener(|this, _, _, _cx| {
                            this.send_ctrl_alt_del();
                        }),
                    )
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center(),
                )
                .child(
                    chip_btn(
                        "pop-hk-taskmgr",
                        "任务管理器",
                        false,
                        cx.listener(|this, _, _, _cx| {
                            this.send_hid_combo(&[0xE0, 0xE1], 0x29, 0x03);
                        }),
                    )
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center(),
                );
            let row2 = div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    chip_btn(
                        "pop-hk-lock",
                        "锁屏",
                        false,
                        cx.listener(|this, _, _, _cx| {
                            this.send_hid_combo(&[0xE3], 0x0F, 0x08);
                        }),
                    )
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center(),
                )
                .child(
                    chip_btn(
                        "pop-hk-desktop",
                        "显示桌面",
                        false,
                        cx.listener(|this, _, _, _cx| {
                            this.send_hid_combo(&[0xE3], 0x07, 0x08);
                        }),
                    )
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center(),
                );
            col = col.child(pop_section(
                "远端系统键",
                div().flex().flex_col().gap(px(5.0)).child(row1).child(row2),
            ));
        }

        let mut toggles = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(pop_toggle_row(
                "同步剪贴板",
                "pop-in-clip",
                clip_sync,
                cx.listener(|this, _, _, cx| {
                    this.toggle_clipboard_sync();
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "指针锁定",
                "pop-in-lock",
                locked,
                cx.listener(|this, _, _, cx| {
                    this.toggle_pointer_lock();
                    cx.notify();
                }),
            ))
            .child(pop_toggle_row(
                "拦截系统快捷键",
                "pop-in-shortcuts",
                shortcuts_on,
                cx.listener(|this, _, _, cx| {
                    this.toggle_shortcuts();
                    cx.notify();
                }),
            ));

        if self.meta.remote_privacy_supported {
            toggles = toggles.child(pop_toggle_row(
                "被控端隐私屏",
                "pop-more-privacy",
                self.privacy_screen,
                cx.listener(|this, _, _, cx| {
                    this.toggle_privacy_screen();
                    cx.notify();
                }),
            ));
        }
        if self.is_cross_mac_win() {
            toggles = toggles.child(pop_toggle_row(
                "Mac Cmd 映射为 Win Ctrl",
                "pop-in-cmdctrl",
                cmd_ctrl_swap,
                cx.listener(|this, _, _, cx| {
                    this.toggle_cmd_ctrl_map();
                    cx.notify();
                }),
            ));
        }

        col = col.child(pop_section("输入与隐私", toggles));
        if !tap_active {
            col = col.child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme::amber())
                    .child("未授予辅助功能权限，系统快捷键拦截与指针锁定不可用"),
            );
        }
        col
    }

    fn render_diagnostic_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let st = &self.ui_state;
        let (phase_label, dot_color): (String, Hsla) = match st.phase {
            StreamPhase::Connecting => ("正在连接".to_string(), theme::amber()),
            StreamPhase::Negotiating => ("正在协商画质".to_string(), theme::amber()),
            StreamPhase::ProbingFirstFrame => ("等待首帧画面".to_string(), theme::amber()),
            StreamPhase::Reconfiguring => ("正在调整画面".to_string(), theme::amber()),
            StreamPhase::Reconnecting => (
                format!(
                    "正在重连 ({}/{})",
                    st.reconnect_attempt.max(1),
                    st.reconnect_max.max(3)
                ),
                theme::amber(),
            ),
            StreamPhase::Disconnected => ("连接已断开".to_string(), theme::red_text()),
            StreamPhase::Streaming => ("画面暂未更新".to_string(), theme::amber()),
            StreamPhase::Error => ("连接异常".to_string(), theme::red_text()),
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
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.release_remote_button_if_down(ev.button, ev.position, window);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.release_remote_button_if_down(ev.button, ev.position, window);
                    cx.stop_propagation();
                }),
            )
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
            );

        if matches!(st.phase, StreamPhase::Reconnecting | StreamPhase::Disconnected) {
            card = card.child(hud_kv(
                "状态",
                if st.phase == StreamPhase::Reconnecting {
                    "网络中断，正在尝试恢复".to_string()
                } else {
                    "无法连接远端主机".to_string()
                },
            ));
        } else {
            card = card.child(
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
        }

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

        if matches!(st.phase, StreamPhase::Reconnecting | StreamPhase::Disconnected) {
            let primary_label = if st.phase == StreamPhase::Reconnecting {
                "立即重连"
            } else {
                "重新连接"
            };
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .pt(px(4.0))
                    .child(chip_btn(
                        "btn-diag-close",
                        "关闭窗口",
                        false,
                        cx.listener(|this, _, window, _cx| {
                            this.close_stream_window(window);
                        }),
                    ))
                    .child(chip_btn(
                        "btn-diag-reconnect",
                        primary_label,
                        true,
                        cx.listener(|this, _, _window, _cx| {
                            this.reconnect_session();
                        }),
                    )),
            );
        } else {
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
                        "btn-diag-reconnect",
                        "重新连接",
                        false,
                        cx.listener(|this, _, _window, _cx| {
                            this.reconnect_session();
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
        }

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

fn panel_icon_btn(
    id: impl Into<ElementId>,
    svg_path: &'static str,
    active: bool,
    danger: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let (bg, fg): (Hsla, Hsla) = if danger {
        (theme::red_soft(), theme::red_text())
    } else if active {
        (theme::accent_soft(), theme::accent())
    } else {
        (theme::bg_surface(), theme::text_primary())
    };
    div()
        .id(id.into())
        .cursor_pointer()
        .w(px(26.0))
        .h(px(26.0))
        .rounded(px(7.0))
        .bg(bg)
        .border_1()
        .border_color(if danger {
            theme::red_text()
        } else if active {
            theme::accent()
        } else {
            theme::border()
        })
        .hover(move |s| {
            if danger {
                s.bg(theme::red_soft())
            } else {
                s.bg(theme::overlay_btn_hover())
            }
        })
        .flex()
        .items_center()
        .justify_center()
        .on_click(on_click)
        .child(icon(svg_path, 13.0, fg))
}

fn hud_metric_span(val: String, unit: &'static str, color: Hsla) -> Div {
    div()
        .flex()
        .items_baseline()
        .gap(px(2.0))
        .child(div().text_color(color).child(val))
        .child(
            div()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::text_muted())
                .child(unit),
        )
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
        .text_size(px(11.5))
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
        .gap(px(5.0))
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .child(title),
        )
        .child(body)
}

fn pop_section_with_meta(
    title: &'static str,
    meta: impl Into<SharedString>,
    meta_color: Hsla,
    body: Div,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_muted())
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(meta_color)
                        .child(meta.into()),
                ),
        )
        .child(body)
}

fn pop_toggle_row(
    label: &'static str,
    id: &'static str,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    pop_toggle_row_tagged(label, None, id, enabled, on_click)
}

fn pop_toggle_row_tagged(
    label: &'static str,
    tag: Option<&'static str>,
    id: &'static str,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let mut left = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(div().text_size(px(12.0)).text_color(theme::text_primary()).child(label));
    if let Some(tag_text) = tag {
        left = left.child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(theme::amber_soft())
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::amber_text())
                .child(tag_text),
        );
    }
    let switch_base = div()
        .id(id)
        .cursor_pointer()
        .w(px(34.0))
        .h(px(19.0))
        .p(px(2.0))
        .rounded(px(99.0))
        .bg(if enabled {
            theme::accent()
        } else {
            theme::border_strong()
        })
        .flex()
        .items_center()
        .on_click(on_click)
        .child(
            div()
                .w(px(15.0))
                .h(px(15.0))
                .rounded_full()
                .bg(theme::text_on_accent()),
        );
    let switch = if enabled {
        switch_base.justify_end()
    } else {
        switch_base.justify_start()
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(left)
        .child(switch)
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

fn mouse_button_code(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Navigate(NavigationDirection::Back) => 3,
        MouseButton::Navigate(NavigationDirection::Forward) => 4,
    }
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
