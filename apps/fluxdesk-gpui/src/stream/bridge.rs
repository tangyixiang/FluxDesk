use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use fluxdesk_core::{DecodedVideoFrame, DeviceSnapshot, LiveStreamHudStats, MouseCoalescer};
use fluxdesk_proto::{ControlMessage, CursorShapeUpdate, InputEvent, MediaCapabilityAnswer};
use tokio::sync::mpsc;

use super::video_renderer::NativeVideoRenderer;

/// Live session metadata exposed from the backend worker to the GPUI stream viewport.
#[derive(Debug, Clone)]
pub struct ActiveStreamMeta {
    pub session_id: String,
    pub device: DeviceSnapshot,
    pub negotiated: MediaCapabilityAnswer,
    pub game_mode: bool,
    pub route_label: String,
    pub input_tx: mpsc::UnboundedSender<InputEvent>,
    pub ctrl_cmd_tx: mpsc::UnboundedSender<ControlMessage>,
    pub hud_stats: Arc<Mutex<LiveStreamHudStats>>,
    pub audio_muted: Arc<AtomicBool>,
}

/// Shared lock-free / low-contention bridge connecting the media decode thread and the GPUI stream viewport.
pub struct StreamBridge {
    video_renderer: Mutex<Option<NativeVideoRenderer>>,
    cursor_shape: Mutex<Option<CursorShapeUpdate>>,
    coalescer: Mutex<MouseCoalescer>,
    meta: Mutex<Option<ActiveStreamMeta>>,
    pub cursor_seq: AtomicU64,
    pub remote_cursor_hidden: AtomicBool,
    pub pointer_lock_manual: AtomicBool,
    pub cursor_over_overlay: AtomicBool,
    pub intercept_shortcuts: AtomicBool,
    pub stream_hwnd: AtomicIsize,
    pub render_us_ema: AtomicU32,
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
            cursor_shape: Mutex::new(None),
            coalescer: Mutex::new(MouseCoalescer::new(std::time::Duration::from_millis(3))),
            meta: Mutex::new(None),
            cursor_seq: AtomicU64::new(0),
            remote_cursor_hidden: AtomicBool::new(false),
            pointer_lock_manual: AtomicBool::new(false),
            cursor_over_overlay: AtomicBool::new(false),
            intercept_shortcuts: AtomicBool::new(true),
            stream_hwnd: AtomicIsize::new(0),
            render_us_ema: AtomicU32::new(0),
        }
    }

    pub fn set_active_meta(&self, meta: Option<ActiveStreamMeta>) {
        if meta.is_none() {
            self.remote_cursor_hidden.store(false, Ordering::Relaxed);
            self.pointer_lock_manual.store(false, Ordering::Relaxed);
            if let Ok(mut g) = self.cursor_shape.lock() {
                *g = None;
            }
        }
        if let Ok(mut g) = self.meta.lock() {
            *g = meta;
        }
    }

    pub fn active_meta(&self) -> Option<ActiveStreamMeta> {
        self.meta.lock().ok().and_then(|g| g.clone())
    }

    pub fn attach_renderer(&self, renderer: NativeVideoRenderer) {
        if let Ok(mut g) = self.video_renderer.lock() {
            *g = Some(renderer);
        }
    }

    pub fn detach_renderer(&self) {
        if let Ok(mut g) = self.video_renderer.lock() {
            *g = None;
        }
        self.stream_hwnd.store(0, Ordering::Relaxed);
    }

    pub fn resize_renderer(&self, width: u32, height: u32) {
        if let Ok(mut g) = self.video_renderer.lock() {
            if let Some(r) = g.as_mut() {
                r.resize(width, height);
            }
        }
    }

    pub fn video_rect(&self, fallback_w: u32, fallback_h: u32) -> (f32, f32, f32, f32) {
        if let Ok(g) = self.video_renderer.lock() {
            if let Some(r) = g.as_ref() {
                return r.video_rect();
            }
        }
        (0.0, 0.0, fallback_w.max(1) as f32, fallback_h.max(1) as f32)
    }

    /// Directly render decoded video frames onto the DirectComposition bottom swapchain.
    pub fn emit_frame(&self, frame: &DecodedVideoFrame) {
        if let Ok(mut g) = self.video_renderer.lock() {
            if let Some(renderer) = g.as_mut() {
                renderer.render_frame(frame);
                self.render_us_ema
                    .store(renderer.render_p50_us(), Ordering::Relaxed);
            }
        }
    }

    /// Store latest remote hardware cursor shape and wake the attached stream HWND to refresh it.
    pub fn emit_cursor(&self, shape: CursorShapeUpdate) {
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
        }
    }

    pub fn latest_cursor(&self) -> Option<CursorShapeUpdate> {
        self.cursor_shape.lock().ok().and_then(|g| g.clone())
    }

    pub fn is_pointer_locked(&self) -> bool {
        self.pointer_lock_manual.load(Ordering::Relaxed)
            || self.remote_cursor_hidden.load(Ordering::Relaxed)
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

    pub fn is_audio_muted(&self) -> bool {
        self.meta
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|m| m.audio_muted.load(Ordering::Relaxed)))
            .unwrap_or(false)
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
