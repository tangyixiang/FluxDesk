use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use fluxdesk_core::{
    DecodedVideoFrame, DeviceSnapshot, LiveStreamHudStats, MouseCoalescer, ScrollCoalescer,
    StreamUiState, VideoScaleMode, save_decoded_frame_png,
};
use fluxdesk_proto::{
    ControlMessage, CursorShapeUpdate, DisplayInfo, InputEvent, OsKind, StreamProfile,
    SystemCursorKind,
};
use tokio::sync::{mpsc, watch};

use super::video_renderer::NativeVideoRenderer;

/// Live session metadata exposed from the backend worker to the GPUI stream viewport.
#[derive(Debug, Clone)]
pub struct ActiveStreamMeta {
    pub session_id: String,
    pub device: DeviceSnapshot,
    pub negotiated: StreamProfile,
    pub remote_os: OsKind,
    pub remote_displays: Vec<DisplayInfo>,
    pub remote_virtual_display_supported: bool,
    pub remote_privacy_supported: bool,
    pub remote_display_match_supported: bool,
    pub supports_yuv444: bool,
    pub supports_hw_yuv444: bool,
    pub game_mode: bool,
    pub scale_mode: VideoScaleMode,
    // 临时关闭文字锐利增强选项
    // pub sharpen: bool,
    pub srgb_color_space: bool,
    pub route_label: String,
    pub input_tx: mpsc::UnboundedSender<InputEvent>,
    pub ctrl_cmd_tx: mpsc::UnboundedSender<ControlMessage>,
    pub hud_stats: Arc<Mutex<LiveStreamHudStats>>,
    pub ui_state: watch::Receiver<StreamUiState>,
    pub audio_muted: Arc<AtomicBool>,
    pub clipboard_enabled: Arc<AtomicBool>,
}

/// Shared lock-free / low-contention bridge connecting the media decode thread and the GPUI stream viewport.
pub struct StreamBridge {
    video_renderer: Mutex<Option<NativeVideoRenderer>>,
    renderer_init_error: Mutex<Option<String>>,
    cursor_shape: Mutex<Option<CursorShapeUpdate>>,
    coalescer: Mutex<MouseCoalescer>,
    scroll_coalescer: Mutex<ScrollCoalescer>,
    meta: Mutex<Option<ActiveStreamMeta>>,
    /// Stateless client-coordinate overlay bounding rects `[x, y, w, h]` for native hit-testing.
    overlay_rects: Mutex<Vec<[f32; 4]>>,
    pub cursor_seq: AtomicU64,
    pub window_active: AtomicBool,
    pub game_mode: AtomicBool,
    pub remote_cursor_hidden: AtomicBool,
    pub pointer_lock_manual: AtomicBool,
    pub intercept_shortcuts: AtomicBool,
    pub accessibility_tap_active: AtomicBool,
    pub native_keyboard_active: AtomicBool,
    pub panel_open: AtomicBool,
    pending_local_hotkey: AtomicU16,
    pub stream_hwnd: AtomicIsize,
    pub render_us_ema: AtomicU32,
    cached_video_w: AtomicU32,
    cached_video_h: AtomicU32,
    native_host_w: AtomicU32,
    native_host_h: AtomicU32,
    host_dpi_scale_pct: AtomicU32,
    cached_client_w: AtomicU32,
    cached_client_h: AtomicU32,
    scale_mode: AtomicU8,
    sharpen: AtomicBool,
    srgb_color_space: AtomicBool,
    gamma_22_to_srgb: AtomicBool,
    screenshot_pending: AtomicBool,
    screenshot_target: Mutex<Option<PathBuf>>,
    screenshot_result: Mutex<Option<Result<PathBuf, String>>>,
}

impl Default for StreamBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamBridge {
    pub fn new() -> Self {
        Self {
            video_renderer: Mutex::new(None),
            renderer_init_error: Mutex::new(None),
            cursor_shape: Mutex::new(None),
            coalescer: Mutex::new(MouseCoalescer::new(std::time::Duration::from_millis(3))),
            scroll_coalescer: Mutex::new(ScrollCoalescer::with_min_step(
                std::time::Duration::from_millis(150),
                15,
            )),
            meta: Mutex::new(None),
            overlay_rects: Mutex::new(Vec::new()),
            cursor_seq: AtomicU64::new(0),
            window_active: AtomicBool::new(true),
            game_mode: AtomicBool::new(false),
            remote_cursor_hidden: AtomicBool::new(false),
            pointer_lock_manual: AtomicBool::new(false),
            intercept_shortcuts: AtomicBool::new(true),
            accessibility_tap_active: AtomicBool::new(!cfg!(target_os = "macos")),
            native_keyboard_active: AtomicBool::new(false),
            panel_open: AtomicBool::new(false),
            pending_local_hotkey: AtomicU16::new(0),
            stream_hwnd: AtomicIsize::new(0),
            render_us_ema: AtomicU32::new(0),
            cached_video_w: AtomicU32::new(0),
            cached_video_h: AtomicU32::new(0),
            native_host_w: AtomicU32::new(0),
            native_host_h: AtomicU32::new(0),
            host_dpi_scale_pct: AtomicU32::new(100),
            cached_client_w: AtomicU32::new(0),
            cached_client_h: AtomicU32::new(0),
            scale_mode: AtomicU8::new(VideoScaleMode::Contain.to_u8()),
            sharpen: AtomicBool::new(false),
            srgb_color_space: AtomicBool::new(false),
            gamma_22_to_srgb: AtomicBool::new(false),
            screenshot_pending: AtomicBool::new(false),
            screenshot_target: Mutex::new(None),
            screenshot_result: Mutex::new(None),
        }
    }

    pub fn set_active_meta(&self, meta: Option<ActiveStreamMeta>) {
        if let Ok(mut g) = self.overlay_rects.lock() {
            g.clear();
        }
        if let Ok(mut sc) = self.scroll_coalescer.lock() {
            sc.reset();
        }
        if let Some(ref m) = meta {
            self.game_mode.store(m.game_mode, Ordering::Relaxed);
            self.scale_mode.store(m.scale_mode.to_u8(), Ordering::Relaxed);
            // 临时关闭文字锐利增强，强制保持关闭状态
            // self.sharpen.store(m.sharpen, Ordering::Relaxed);
            self.sharpen.store(false, Ordering::Relaxed);
            self.srgb_color_space
                .store(m.srgb_color_space, Ordering::Relaxed);
            let apply_gamma_22 = m.remote_os != OsKind::MacOs;
            self.gamma_22_to_srgb
                .store(apply_gamma_22, Ordering::Relaxed);
            if let Ok(mut g) = self.video_renderer.lock() {
                if let Some(r) = g.as_mut() {
                    r.set_srgb_color_space(m.srgb_color_space);
                    r.set_gamma_22_to_srgb(apply_gamma_22);
                }
            }
            self.remote_cursor_hidden.store(false, Ordering::Relaxed);
            self.pointer_lock_manual.store(false, Ordering::Relaxed);
            self.native_host_w.store(m.negotiated.capture_width, Ordering::Relaxed);
            self.native_host_h.store(m.negotiated.capture_height, Ordering::Relaxed);
            self.host_dpi_scale_pct
                .store(u32::from(m.negotiated.host_dpi_scale_pct.max(100)), Ordering::Relaxed);
        } else {
            self.game_mode.store(false, Ordering::Relaxed);
            self.remote_cursor_hidden.store(false, Ordering::Relaxed);
            self.pointer_lock_manual.store(false, Ordering::Relaxed);
            self.native_host_w.store(0, Ordering::Relaxed);
            self.native_host_h.store(0, Ordering::Relaxed);
            self.host_dpi_scale_pct.store(100, Ordering::Relaxed);
            if let Ok(mut g) = self.cursor_shape.lock() {
                *g = None;
            }
        }
        if let Ok(mut g) = self.renderer_init_error.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.meta.lock() {
            *g = meta;
        }
    }

    pub fn active_meta(&self) -> Option<ActiveStreamMeta> {
        self.meta.lock().ok().and_then(|g| g.clone())
    }

    /// Replace the `StreamUiState` watch receiver on an open stream window without disturbing
    /// the attached native renderer (used for in-place auto-reconnect).
    pub fn replace_ui_state_rx(&self, ui_state: watch::Receiver<StreamUiState>) {
        if let Ok(mut g) = self.meta.lock() {
            if let Some(meta) = g.as_mut() {
                meta.ui_state = ui_state;
            }
        }
    }

    pub fn snapshot_ui_state(&self) -> Option<StreamUiState> {
        self.meta
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|m| m.ui_state.borrow().clone()))
    }

    pub fn set_renderer_error(&self, err: String) {
        if let Ok(mut g) = self.renderer_init_error.lock() {
            *g = Some(err);
        }
    }

    pub fn attach_renderer(&self, mut renderer: NativeVideoRenderer) {
        renderer.set_scale_mode(self.scale_mode());
        renderer.set_sharpen(self.sharpen());
        renderer.set_srgb_color_space(self.srgb_color_space());
        renderer.set_gamma_22_to_srgb(self.gamma_22_to_srgb());
        if let Ok(mut g) = self.renderer_init_error.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.video_renderer.lock() {
            *g = Some(renderer);
        }
    }

    pub fn sharpen(&self) -> bool {
        self.sharpen.load(Ordering::Relaxed)
    }

    // 临时关闭文字锐利增强选项
    // pub fn set_sharpen(&self, enabled: bool) {
    //     self.sharpen.store(enabled, Ordering::Relaxed);
    //     if let Ok(mut g) = self.video_renderer.lock() {
    //         if let Some(r) = g.as_mut() {
    //             r.set_sharpen(enabled);
    //         }
    //     }
    // }

    pub fn srgb_color_space(&self) -> bool {
        self.srgb_color_space.load(Ordering::Relaxed)
    }

    #[cfg(target_os = "macos")]
    pub fn set_srgb_color_space(&self, enabled: bool) {
        self.srgb_color_space.store(enabled, Ordering::Relaxed);
        if let Ok(mut g) = self.video_renderer.lock() {
            if let Some(r) = g.as_mut() {
                r.set_srgb_color_space(enabled);
            }
        }
    }

    pub fn gamma_22_to_srgb(&self) -> bool {
        self.gamma_22_to_srgb.load(Ordering::Relaxed)
    }

    pub fn scale_mode(&self) -> VideoScaleMode {
        VideoScaleMode::from_u8(self.scale_mode.load(Ordering::Relaxed))
    }

    pub fn set_scale_mode(&self, mode: VideoScaleMode) {
        self.scale_mode.store(mode.to_u8(), Ordering::Relaxed);
        if let Ok(mut g) = self.video_renderer.lock() {
            if let Some(r) = g.as_mut() {
                r.set_scale_mode(mode);
            }
        }
    }

    pub fn detach_renderer(&self) {
        if let Ok(mut g) = self.video_renderer.lock() {
            *g = None;
        }
        self.stream_hwnd.store(0, Ordering::Relaxed);
    }

    pub fn resize_renderer(&self, width: u32, height: u32) {
        self.cached_client_w.store(width.max(1), Ordering::Relaxed);
        self.cached_client_h.store(height.max(1), Ordering::Relaxed);
        if let Ok(mut g) = self.video_renderer.lock() {
            if let Some(r) = g.as_mut() {
                r.resize(width, height);
            }
        }
    }

    pub fn video_rect(&self, fallback_w: u32, fallback_h: u32) -> (f32, f32, f32, f32) {
        let cw = self.cached_client_w.load(Ordering::Relaxed);
        let ch = self.cached_client_h.load(Ordering::Relaxed);
        let vw = self.cached_video_w.load(Ordering::Relaxed);
        let vh = self.cached_video_h.load(Ordering::Relaxed);
        let view_w = if cw > 0 { cw } else { fallback_w };
        let view_h = if ch > 0 { ch } else { fallback_h };
        super::video_renderer::compute_video_rect(view_w, view_h, vw, vh, self.scale_mode())
    }

    pub fn set_overlay_rects(&self, rects: Vec<[f32; 4]>) {
        if let Ok(mut g) = self.overlay_rects.lock() {
            *g = rects;
        }
    }

    /// Stateless hit-test against active floating overlay rects (in logical window pixels).
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn point_in_overlay(&self, x: f32, y: f32) -> bool {
        if let Ok(g) = self.overlay_rects.lock() {
            for r in g.iter() {
                if x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3] {
                    return true;
                }
            }
        }
        false
    }

    pub fn sync_ui_state(&self, st: &StreamUiState) {
        if st.capture_size.0 > 0 && st.capture_size.1 > 0 {
            self.native_host_w.store(st.capture_size.0, Ordering::Relaxed);
            self.native_host_h.store(st.capture_size.1, Ordering::Relaxed);
        }
        if st.host_dpi_scale_pct >= 100 {
            self.host_dpi_scale_pct
                .store(u32::from(st.host_dpi_scale_pct), Ordering::Relaxed);
        }
    }

    /// Cursor bitmap scale factor matching the remote desktop's rendered size and compensating
    /// for host-vs-client DPI ratio so custom cursors never bloat 2x-3x across mismatched DPIs.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn cursor_scale(&self, client_w: u32, client_h: u32, client_dpi_scale: f32) -> f32 {
        let nw = self.native_host_w.load(Ordering::Relaxed);
        let nh = self.native_host_h.load(Ordering::Relaxed);
        let vw = self.cached_video_w.load(Ordering::Relaxed);
        let vh = self.cached_video_h.load(Ordering::Relaxed);
        let (host_w, host_h) = if nw > 0 && nh > 0 {
            (nw, nh)
        } else if vw > 0 && vh > 0 {
            (vw, vh)
        } else if let Some(m) = self.active_meta() {
            (m.negotiated.capture_width, m.negotiated.capture_height)
        } else {
            return 1.0;
        };
        let (_, _, draw_w, draw_h) = self.video_rect(client_w, client_h);
        let sx = draw_w / (host_w.max(1) as f32);
        let sy = draw_h / (host_h.max(1) as f32);
        let draw_scale = sx.min(sy);
        let host_dpi = (self.host_dpi_scale_pct.load(Ordering::Relaxed).max(100) as f32) / 100.0;
        let client_dpi = client_dpi_scale.clamp(1.0, 3.0);
        (draw_scale * (client_dpi / host_dpi)).clamp(0.45, 1.35)
    }

    /// Request saving the next decoded frame as a PNG at `path`.
    pub fn request_screenshot(&self, path: PathBuf) {
        if let Ok(mut g) = self.screenshot_target.lock() {
            *g = Some(path);
        }
        self.screenshot_pending.store(true, Ordering::Release);
        let epoch = self
            .snapshot_ui_state()
            .map(|s| s.session_epoch)
            .unwrap_or(1);
        self.send_control_cmd(ControlMessage::RequestKeyFrame {
            session_epoch: epoch,
            last_good_frame_id: None,
        });
    }

    /// Take the latest completed screenshot result, if any.
    pub fn take_screenshot_result(&self) -> Option<Result<PathBuf, String>> {
        self.screenshot_result.lock().ok().and_then(|mut g| g.take())
    }

    fn sync_render_latency_to_hud(&self, render_us: u32) {
        self.render_us_ema.store(render_us, Ordering::Relaxed);
        if render_us == 0 {
            return;
        }
        if let Ok(meta_guard) = self.meta.try_lock() {
            if let Some(meta) = meta_guard.as_ref() {
                if let Ok(mut hud) = meta.hud_stats.try_lock() {
                    hud.local_render_us = render_us;
                }
            }
        }
    }

    /// Directly render decoded video frames onto the native video swapchain/layer.
    pub fn emit_frame(&self, frame: &DecodedVideoFrame) -> anyhow::Result<()> {
        if self.screenshot_pending.swap(false, Ordering::AcqRel) {
            if let Some(target_path) = self.screenshot_target.lock().ok().and_then(|mut g| g.take())
            {
                let res = save_decoded_frame_png(frame, &target_path)
                    .map(|()| target_path)
                    .map_err(|e| format!("{e:#}"));
                if let Ok(mut out) = self.screenshot_result.lock() {
                    *out = Some(res);
                }
            }
        }
        if let Ok(mut g) = self.video_renderer.lock() {
            if let Some(renderer) = g.as_mut() {
                renderer.render_frame(frame)?;
                let (vw, vh) = renderer.video_size();
                if vw > 0 && vh > 0 {
                    self.cached_video_w.store(vw, Ordering::Relaxed);
                    self.cached_video_h.store(vh, Ordering::Relaxed);
                }
                self.sync_render_latency_to_hud(renderer.render_p50_us());
                return Ok(());
            }
        }
        if let Ok(g) = self.renderer_init_error.lock() {
            if let Some(err) = g.as_ref() {
                anyhow::bail!("native video renderer failed: {err}");
            }
        }
        Ok(())
    }

    /// Store latest remote hardware cursor shape and wake the attached stream HWND to refresh it.
    pub fn emit_cursor(&self, mut shape: CursorShapeUpdate) {
        let manual_lock = self.pointer_lock_manual.load(Ordering::Relaxed);
        // Never hide the user's desktop cursor during normal office/desktop control
        // (e.g. Windows "hide pointer while typing" or transient DXGI cursor gaps).
        if !shape.visible && !manual_lock {
            return;
        }
        if shape.visible && shape.system_cursor.is_none() && shape.rgba32.is_empty() {
            shape.system_cursor = Some(SystemCursorKind::Arrow);
        }
        let hidden = !shape.visible;
        let prev_hidden = self.remote_cursor_hidden.swap(hidden, Ordering::Relaxed);
        if let Ok(mut g) = self.cursor_shape.lock() {
            *g = Some(shape);
        }
        self.cursor_seq.fetch_add(1, Ordering::Release);
        let hwnd = self.stream_hwnd.load(Ordering::Relaxed);
        if hwnd != 0 {
            if prev_hidden != hidden {
                self.send_input(InputEvent::PointerModeChanged { relative: hidden });
            }
            super::input_win32::notify_cursor_updated(hwnd);
            #[cfg(target_os = "macos")]
            super::input_macos::notify_cursor_updated();
        }
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn latest_cursor(&self) -> Option<CursorShapeUpdate> {
        self.cursor_shape.lock().ok().and_then(|g| g.clone())
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn cursor_seq(&self) -> u64 {
        self.cursor_seq.load(Ordering::Acquire)
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn with_latest_cursor<R>(&self, f: impl FnOnce(&CursorShapeUpdate) -> R) -> Option<R> {
        let g = self.cursor_shape.lock().ok()?;
        g.as_ref().map(f)
    }

    pub fn is_pointer_locked(&self) -> bool {
        self.pointer_lock_manual.load(Ordering::Relaxed)
    }

    /// Accumulate fractional scroll deltas and dispatch whole `WHEEL_DELTA` units.
    pub fn push_wheel_delta(&self, dx: f32, dy: f32) {
        let ev = self
            .scroll_coalescer
            .lock()
            .ok()
            .and_then(|mut s| s.push_delta(dx, dy, Instant::now()));
        if let Some(ev) = ev {
            self.send_input(ev);
        }
    }

    /// Coalesce a relative raw mouse delta and emit when its window elapses.
    pub fn push_relative_mouse(&self, dx: i32, dy: i32) {
        let ev = self
            .coalescer
            .lock()
            .ok()
            .and_then(|mut c| c.push_relative(dx, dy, Instant::now()));
        if let Some(ev) = ev {
            self.send_input(ev);
        }
    }

    /// Flush any pending relative mouse movement before dispatching clicks, wheel, or keys.
    pub fn flush_mouse_before_action(&self) {
        let ev = self
            .coalescer
            .lock()
            .ok()
            .and_then(|mut c| c.flush(Instant::now()));
        if let Some(ev) = ev {
            self.send_input(ev);
        }
    }

    pub fn send_input(&self, event: InputEvent) {
        if let Ok(g) = self.meta.lock() {
            if let Some(meta) = g.as_ref() {
                let _ = meta.input_tx.send(event);
            }
        }
    }

    pub fn send_control_cmd(&self, cmd: ControlMessage) {
        if let Ok(g) = self.meta.lock() {
            if let Some(meta) = g.as_ref() {
                let _ = meta.ctrl_cmd_tx.send(cmd);
            }
        }
    }

    pub fn toggle_audio_muted(&self) -> bool {
        if let Ok(g) = self.meta.lock() {
            if let Some(meta) = g.as_ref() {
                let next = !meta.audio_muted.load(Ordering::Relaxed);
                meta.audio_muted.store(next, Ordering::Relaxed);
                return next;
            }
        }
        false
    }

    pub fn set_clipboard_enabled(&self, enabled: bool) {
        if let Ok(g) = self.meta.lock() {
            if let Some(meta) = g.as_ref() {
                meta.clipboard_enabled.store(enabled, Ordering::Relaxed);
                let _ = meta
                    .ctrl_cmd_tx
                    .send(ControlMessage::ClipboardSyncToggle { enabled });
            }
        }
    }

    pub fn is_accessibility_tap_active(&self) -> bool {
        self.accessibility_tap_active.load(Ordering::Relaxed)
    }

    pub fn is_native_keyboard_active(&self) -> bool {
        self.native_keyboard_active.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn push_local_hotkey(&self, hid: u16) {
        self.pending_local_hotkey.store(hid, Ordering::Relaxed);
    }

    pub fn take_local_hotkey(&self) -> Option<u16> {
        let hid = self.pending_local_hotkey.swap(0, Ordering::Relaxed);
        (hid != 0).then_some(hid)
    }

    /// Snapshot live telemetry HUD with measured DirectComposition render time.
    pub fn snapshot_hud(&self) -> Option<LiveStreamHudStats> {
        let meta = self.meta.lock().ok()?.clone()?;
        let mut hud = meta.hud_stats.lock().ok()?.clone();
        let measured_render = self.render_us_ema.load(Ordering::Relaxed);
        if measured_render > 0 {
            hud.local_render_us = measured_render;
            hud.stats.render_p50_us = measured_render;
        }
        Some(hud)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emit_frame_propagates_renderer_init_error() {
        let bridge = StreamBridge::new();
        bridge.set_renderer_error("simulated swapchain init failure".to_string());
        let frame = DecodedVideoFrame::CpuNv12 {
            y_plane: vec![128; 16],
            uv_plane: vec![128; 8],
            y_stride: 4,
            uv_stride: 4,
            width: 4,
            height: 4,
            pts_us: 1,
            is_full_range: true,
        };
        let err = bridge.emit_frame(&frame).expect_err("expected render error");
        assert!(err.to_string().contains("simulated swapchain init failure"));
    }

    #[test]
    fn sync_render_latency_updates_live_hud_stats() {
        let bridge = StreamBridge::new();
        let hud_stats = Arc::new(Mutex::new(LiveStreamHudStats::default()));
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let (ctrl_cmd_tx, _ctrl_cmd_rx) = mpsc::unbounded_channel();
        let profile = StreamProfile {
            codec: fluxdesk_proto::VideoCodec::Hevc,
            host_backend: fluxdesk_proto::MediaBackend::FfmpegNvenc,
            client_backend: fluxdesk_proto::MediaBackend::MacosVt,
            capture_width: 1920,
            capture_height: 1080,
            encode_width: 1920,
            encode_height: 1080,
            fps: 60,
            bitrate_kbps: 15_000,
            tier_index: 0,
            host_dpi_scale_pct: 100,
            hdr: false,
            yuv444: false,
            audio_opus_frame_ms: 5,
            mtu: 1320,
        };
        let (_ui_tx, ui_state) = watch::channel(StreamUiState::initial(
            fluxdesk_core::StreamPhase::Streaming,
            1,
            1,
            &profile,
        ));
        let device = DeviceSnapshot {
            device_id: "peer-1".to_string(),
            hostname: "host".to_string(),
            os: OsKind::Windows,
            device_kind: fluxdesk_proto::DeviceKind::Desktop,
            route: fluxdesk_core::RouteKind::LanDirect,
            lan_ipv4: Some("192.168.1.2".to_string()),
            virtual_ipv4: None,
            lat_ms: Some(1.0),
            loss_rate: None,
            service_port: 17900,
            host_enabled: true,
        };
        bridge.set_active_meta(Some(ActiveStreamMeta {
            session_id: "sess-1".to_string(),
            device,
            negotiated: profile,
            remote_os: OsKind::Windows,
            remote_displays: Vec::new(),
            remote_virtual_display_supported: false,
            remote_privacy_supported: false,
            remote_display_match_supported: false,
            supports_yuv444: false,
            supports_hw_yuv444: false,
            game_mode: false,
            scale_mode: VideoScaleMode::Contain,
            // 临时关闭文字锐利增强选项
            // sharpen: false,
            srgb_color_space: false,
            route_label: "LAN".to_string(),
            input_tx,
            ctrl_cmd_tx,
            hud_stats: Arc::clone(&hud_stats),
            ui_state,
            audio_muted: Arc::new(AtomicBool::new(false)),
            clipboard_enabled: Arc::new(AtomicBool::new(true)),
        }));

        bridge.sync_render_latency_to_hud(2_450);
        assert_eq!(bridge.render_us_ema.load(Ordering::Relaxed), 2_450);
        assert_eq!(hud_stats.lock().unwrap().local_render_us, 2_450);
    }
}
