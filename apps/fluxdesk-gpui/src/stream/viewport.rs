use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fluxdesk_core::{LiveStreamHudStats, RouteKind, gpui_key_to_hid_usage};
use fluxdesk_proto::{ControlMessage, InputEvent};
use gpui::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tracing::{info, warn};

use crate::backend::{BackendCommand, BackendHandle};
use crate::theme;

use super::bridge::{ActiveStreamMeta, StreamBridge};
#[cfg(target_os = "macos")]
use super::input_macos::MacOsInputAttachment;
use super::input_win32::StreamInputAttachment;
use super::video_renderer::NativeVideoRenderer;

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
    show_hud: bool,
    game_mode: bool,
    audio_muted: bool,
    privacy_screen: bool,
    manual_pointer_lock: bool,
    intercept_shortcuts: bool,
    file_drag_over: bool,
    quality_preset_idx: usize,
    suppressed_hotkey_hid: Option<u16>,
    last_modifiers: Modifiers,
    last_hud_fingerprint: (u32, u32, u32, u32, u32, u32, u16, u32),
    hud: LiveStreamHudStats,
}

const QUALITY_PRESETS: &[(u32, u32, u16, u32)] = &[
    (1920, 1080, 60, 25_000),
    (1280, 720, 60, 10_000),
    (1920, 1080, 30, 12_000),
    (1920, 1080, 120, 40_000),
];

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
                Err(err) => warn!("failed to initialize native video renderer: {err:#}"),
            }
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

        cx.observe_window_bounds(window, |this, window, _cx| {
            this.sync_renderer_bounds(window);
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

        let weak_win = Window::window_handle(window);
        let timer_closing = Arc::clone(&window_closing);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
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
                    // Redraw GPUI overlay ONLY when live telemetry UI is visible AND values changed.
                    let telemetry_visible = view.show_hud || !view.pill_expanded;
                    if telemetry_visible {
                        if let Some(hud) = view.bridge.snapshot_hud() {
                            let fp = hud_fingerprint(&hud);
                            if fp != view.last_hud_fingerprint {
                                view.last_hud_fingerprint = fp;
                                view.hud = hud;
                                cx.notify();
                            }
                        }
                    }
                });
                if closed || keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();

        let game_mode = meta.game_mode;
        let audio_muted = meta.audio_muted.load(Ordering::Relaxed);
        let manual_pointer_lock = bridge.pointer_lock_manual.load(Ordering::Relaxed);
        let intercept_shortcuts = bridge.intercept_shortcuts.load(Ordering::Relaxed);

        Self {
            backend,
            bridge,
            window_closing,
            meta,
            focus_handle: cx.focus_handle(),
            attachment,
            #[cfg(target_os = "macos")]
            macos_attachment,
            pill_expanded: false,
            show_hud: false,
            game_mode,
            audio_muted,
            privacy_screen: false,
            manual_pointer_lock,
            intercept_shortcuts,
            file_drag_over: false,
            quality_preset_idx: 0,
            suppressed_hotkey_hid: None,
            last_modifiers: Modifiers::default(),
            last_hud_fingerprint: (0, 0, 0, 0, 0, 0, 0, 0),
            hud: LiveStreamHudStats::default(),
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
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

    fn set_overlay_hovered(&mut self, hovered: bool) {
        let prev = self
            .bridge
            .cursor_over_overlay
            .swap(hovered, Ordering::Relaxed);
        if prev != hovered {
            info!(
                "stream overlay hover changed: hovered={} pointer_locked={}",
                hovered,
                self.bridge.is_pointer_locked()
            );
        }
        if let Some(att) = &self.attachment {
            att.refresh_pointer_lock();
        }
        #[cfg(target_os = "macos")]
        if let Some(att) = &mut self.macos_attachment {
            att.refresh_pointer_lock();
        }
    }

    fn toggle_pointer_lock(&mut self) {
        self.manual_pointer_lock = !self.manual_pointer_lock;
        self.bridge
            .pointer_lock_manual
            .store(self.manual_pointer_lock, Ordering::Relaxed);
        self.bridge
            .send_input(InputEvent::PointerModeChanged {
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

    fn send_ctrl_alt_del(&self) {
        self.bridge.flush_mouse_before_action();
        self.bridge.send_control_cmd(ControlMessage::SendSas);
    }

    fn toggle_game_mode(&mut self) {
        self.game_mode = !self.game_mode;
        self.bridge
            .game_mode
            .store(self.game_mode, Ordering::Relaxed);
        if !self.game_mode {
            self.bridge
                .pointer_lock_manual
                .store(false, Ordering::Relaxed);
            self.bridge
                .remote_cursor_hidden
                .store(false, Ordering::Relaxed);
        }
        self.bridge.send_input(InputEvent::KeyMappingModeChanged {
            game_mode: self.game_mode,
        });
        if let Some(att) = &self.attachment {
            att.refresh_pointer_lock();
        }
    }

    fn cycle_quality_preset(&mut self) {
        self.quality_preset_idx = (self.quality_preset_idx + 1) % QUALITY_PRESETS.len();
        let (width, height, fps, bitrate_kbps) = QUALITY_PRESETS[self.quality_preset_idx];
        self.meta.negotiated.width = width;
        self.meta.negotiated.height = height;
        self.meta.negotiated.fps = fps;
        self.meta.negotiated.bitrate_kbps = bitrate_kbps;
        self.bridge
            .send_control_cmd(ControlMessage::RequestStreamReconfig {
                width,
                height,
                fps,
                bitrate_kbps,
            });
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
        if self.bridge.cursor_over_overlay.load(Ordering::Relaxed)
            || self.bridge.is_pointer_locked()
        {
            return;
        }
        let (x, y) = self.map_abs_coords(event.position, window);
        self.bridge.send_input(InputEvent::MouseMoveAbs {
            display_id: 0,
            x,
            y,
        });
    }

    fn handle_mouse_button(&self, button: MouseButton, pressed: bool, pos: Point<Pixels>, window: &Window) {
        if self.bridge.cursor_over_overlay.load(Ordering::Relaxed) {
            return;
        }
        self.bridge.flush_mouse_before_action();
        if !self.bridge.is_pointer_locked() {
            let (x, y) = self.map_abs_coords(pos, window);
            self.bridge.send_input(InputEvent::MouseMoveAbs {
                display_id: 0,
                x,
                y,
            });
        }
        let code = match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::Navigate(NavigationDirection::Back) => 3,
            MouseButton::Navigate(NavigationDirection::Forward) => 4,
        };
        self.bridge
            .send_input(InputEvent::MouseButton { button: code, pressed });
    }

    fn handle_wheel(&self, event: &ScrollWheelEvent) {
        if self.bridge.cursor_over_overlay.load(Ordering::Relaxed) {
            return;
        }
        self.bridge.flush_mouse_before_action();
        let (dx, dy) = match event.delta {
            ScrollDelta::Lines(pt) => (
                (pt.x * 120.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                (pt.y * 120.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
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

    fn handle_key_event(&mut self, keystroke: &Keystroke, pressed: bool, cx: &mut Context<Self>) {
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

    fn handle_modifiers_changed(&mut self, event: &ModifiersChangedEvent) {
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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

        let has_telemetry = total_ms > 0.0 || self.hud.stats.fps > 0;
        let fps_display = if self.hud.stats.fps > 0 {
            self.hud.stats.fps
        } else {
            self.meta.negotiated.fps
        };
        let route_label = match self.hud.route {
            Some(RouteKind::LanDirect) => "LAN 直连".to_string(),
            Some(RouteKind::EasyTierP2p) => "EasyTier P2P".to_string(),
            Some(RouteKind::EasyTierRelay) => "EasyTier Relay".to_string(),
            _ => self.meta.route_label.clone(),
        };
        let meta_line = if has_telemetry {
            format!("{} · {:.0} ms · {} fps", route_label, total_ms, fps_display)
        } else {
            format!("{} · -- ms · {} fps", route_label, fps_display)
        };
        let codec_badge = format!(
            "{}x{}@{}",
            self.meta.negotiated.width,
            self.meta.negotiated.height,
            self.meta.negotiated.fps
        );

        let sum_bar = total_ms.max(0.1);
        let pct = |v: f32| -> f32 { ((v / sum_bar) * 100.0).clamp(4.0, 96.0) };

        let mut root = div()
            .id("stream-viewport-root")
            .relative()
            .size_full()
            .bg(rgba(0x00000000))
            .track_focus(&self.focus_handle)
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, _cx| {
                this.handle_mouse_move(ev, window);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, _cx| {
                    window.focus(&this.focus_handle);
                    this.handle_mouse_button(ev.button, true, ev.position, window);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, _cx| {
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
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                this.handle_key_event(&ev.keystroke, true, cx);
            }))
            .on_key_up(cx.listener(|this, ev: &KeyUpEvent, _window, cx| {
                this.handle_key_event(&ev.keystroke, false, cx);
            }))
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _window, _cx| {
                this.handle_modifiers_changed(ev);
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
                    .inset(px(14.0))
                    .rounded(px(10.0))
                    .bg(rgba(0x111317b8))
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
                            .text_color(theme::text_primary())
                            .child(format!("松开即可发送文件至 {}", title)),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::text_secondary())
                            .child("通过低优先级 QUIC 控制流后台传输并校验 SHA-256"),
                    ),
            );
        }

        // Top centered floating pill.
        let pill = if !self.pill_expanded {
            div()
                .id("stream-pill-collapsed")
                .h(px(30.0))
                .px(px(10.0))
                .rounded(px(999.0))
                .bg(rgba(0x11141bd8))
                .border_1()
                .border_color(rgba(0xffffff22))
                .flex()
                .items_center()
                .gap(px(8.0))
                .on_hover(cx.listener(|this, hovered: &bool, _w, _cx| {
                    this.set_overlay_hovered(*hovered);
                }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(theme::green()))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(title.clone()),
                )
                .child(div().w(px(1.0)).h(px(12.0)).bg(rgba(0xffffff1f)))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme::text_secondary())
                        .child(meta_line.clone()),
                )
                .child(
                    div()
                        .id("pill-expand-btn")
                        .cursor_pointer()
                        .h(px(20.0))
                        .px(px(8.0))
                        .rounded(px(999.0))
                        .bg(rgba(0xffffff12))
                        .hover(|s| s.bg(rgba(0xffffff22)).text_color(theme::text_primary()))
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(theme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pill_expanded = true;
                            cx.notify();
                        }))
                        .child("控制台"),
                )
                .child(
                    div()
                        .id("pill-quick-disconnect")
                        .cursor_pointer()
                        .h(px(20.0))
                        .px(px(8.0))
                        .rounded(px(999.0))
                        .bg(rgba(0xef444424))
                        .hover(|s| s.bg(rgba(0xef44443d)))
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(theme::red_text())
                        .on_click(cx.listener(|this, _, window, _cx| {
                            this.disconnect_and_close(window);
                        }))
                        .child("断开"),
                )
        } else {
            div()
                .id("stream-pill-expanded")
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(12.0))
                .bg(rgba(0x11141beb))
                .border_1()
                .border_color(rgba(0xffffff26))
                .flex()
                .items_center()
                .gap(px(5.0))
                .on_hover(cx.listener(|this, hovered: &bool, _w, _cx| {
                    this.set_overlay_hovered(*hovered);
                }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(theme::green()))
                .child(
                    div()
                        .px(px(4.0))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(title.clone()),
                )
                .child(div().w(px(1.0)).h(px(16.0)).bg(rgba(0xffffff1f)))
                .child(pill_ctl_btn(
                    "btn-scene",
                    if self.game_mode { "游戏" } else { "办公" },
                    self.game_mode,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.toggle_game_mode();
                        cx.notify();
                    }),
                ))
                .child(pill_ctl_btn(
                    "btn-lock",
                    if self.manual_pointer_lock {
                        "锁定: 开"
                    } else {
                        "锁定: 自动"
                    },
                    self.bridge.is_pointer_locked(),
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.toggle_pointer_lock();
                        cx.notify();
                    }),
                ))
                .child(pill_ctl_btn(
                    "btn-shortcuts",
                    "热键拦截",
                    self.intercept_shortcuts,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.toggle_shortcuts();
                        cx.notify();
                    }),
                ))
                .child(
                    div()
                        .id("btn-quality")
                        .cursor_pointer()
                        .h(px(26.0))
                        .px(px(9.0))
                        .rounded(px(6.0))
                        .bg(rgba(0xffffff0d))
                        .border_1()
                        .border_color(rgba(0xffffff1c))
                        .hover(|s| {
                            s.bg(rgba(0xffffff1c))
                                .text_color(theme::text_primary())
                        })
                        .flex()
                        .items_center()
                        .text_size(px(11.5))
                        .text_color(theme::text_secondary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cycle_quality_preset();
                            cx.notify();
                        }))
                        .child(codec_badge),
                )
                .child(pill_ctl_btn(
                    "btn-audio",
                    if self.audio_muted { "静音" } else { "声音" },
                    !self.audio_muted && self.meta.negotiated.audio_opus_frame_ms > 0,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.toggle_audio_muted();
                        cx.notify();
                    }),
                ))
                .child(pill_ctl_btn(
                    "btn-privacy",
                    "隐私屏",
                    self.privacy_screen,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.toggle_privacy_screen();
                        cx.notify();
                    }),
                ))
                .child(pill_ctl_btn(
                    "btn-cad",
                    "CAD",
                    false,
                    false,
                    cx.listener(|this, _, _, _cx| {
                        this.send_ctrl_alt_del();
                    }),
                ))
                .child(pill_ctl_btn(
                    "btn-hud",
                    "遥测",
                    self.show_hud,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.show_hud = !this.show_hud;
                        cx.notify();
                    }),
                ))
                .child(div().w(px(1.0)).h(px(16.0)).bg(rgba(0xffffff1f)))
                .child(pill_ctl_btn(
                    "btn-collapse",
                    "收起",
                    false,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.pill_expanded = false;
                        this.set_overlay_hovered(false);
                        cx.notify();
                    }),
                ))
                .child(pill_ctl_btn(
                    "btn-disconnect",
                    "断开",
                    false,
                    true,
                    cx.listener(|this, _, window, _cx| {
                        this.disconnect_and_close(window);
                    }),
                ))
        };

        root = root.child(
            div()
                .absolute()
                .top(px(8.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(pill),
        );

        if self.show_hud {
            let total_str = if has_telemetry {
                format!("{:.1} ms", total_ms)
            } else {
                "-- ms".to_string()
            };
            let fmt_ms = |v: f32| {
                if has_telemetry {
                    format!("{:.1} ms", v)
                } else {
                    "-- ms".to_string()
                }
            };
            let bitrate_str = if self.hud.stats.bitrate_kbps > 0 {
                format!("{:.1} Mbps", self.hud.stats.bitrate_kbps as f32 / 1000.0)
            } else {
                "-- Mbps".to_string()
            };
            let loss_str = format!(
                "{:.1}% / {:.0}%",
                self.hud.stats.loss_rate_pct, self.hud.stats.fec_recovery_pct
            );

            let enc_p95_ms = self.hud.stats.encode_p95_us as f32 / 1000.0;
            let enc_label = if has_telemetry && self.hud.stats.encode_p95_us > 0 {
                format!("{:.1}/{:.1} ms", enc_ms, enc_p95_ms)
            } else {
                fmt_ms(enc_ms)
            };
            let backend_str = if !self.hud.stats.encoder_backend.is_empty() {
                self.hud.stats.encoder_backend.clone()
            } else {
                "--".to_string()
            };

            root = root.child(
                div()
                    .id("stream-hud-card")
                    .absolute()
                    .top(px(52.0))
                    .right(px(12.0))
                    .w(px(254.0))
                    .p(px(11.0))
                    .rounded(px(10.0))
                    .bg(rgba(0x11141be6))
                    .border_1()
                    .border_color(rgba(0xffffff24))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .on_hover(cx.listener(|this, hovered: &bool, _w, _cx| {
                        this.set_overlay_hovered(*hovered);
                    }))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::text_secondary())
                                    .child("全链路延迟遥测"),
                            )
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(rgba(0x22c55e2e))
                                    .text_size(px(10.5))
                                    .text_color(theme::green_text())
                                    .child(route_label.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_secondary())
                                    .child("玻璃到玻璃"),
                            )
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme::text_primary())
                                    .child(total_str),
                            ),
                    )
                    .child(
                        div()
                            .h(px(6.0))
                            .w_full()
                            .rounded(px(3.0))
                            .overflow_hidden()
                            .bg(rgba(0x232833ff))
                            .flex()
                            .gap(px(2.0))
                            .child(div().h_full().w(relative(pct(cap_ms) / 100.0)).bg(rgb(0x3b82f6)))
                            .child(div().h_full().w(relative(pct(enc_ms) / 100.0)).bg(rgb(0x8b5cf6)))
                            .child(div().h_full().w(relative(pct(one_way_ms) / 100.0)).bg(rgb(0x22c55e)))
                            .child(div().h_full().w(relative(pct(dec_ms) / 100.0)).bg(rgb(0xf59e0b)))
                            .child(div().h_full().w(relative(pct(ren_ms) / 100.0)).bg(rgb(0xec4899))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(hud_pair_row("采集", fmt_ms(cap_ms), "编码 P50/95", enc_label))
                            .child(hud_pair_row("RTT", fmt_ms(rtt_ms), "解码", fmt_ms(dec_ms)))
                            .child(hud_pair_row("码率", bitrate_str, "丢包/FEC", loss_str))
                            .child(hud_kv("编码器", backend_str)),
                    ),
            );
        }

        root
    }
}

fn pill_ctl_btn(
    id: &'static str,
    label: &'static str,
    active: bool,
    danger: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let (bg, border, text): (Hsla, Hsla, Hsla) = if danger {
        (rgba(0xef444424).into(), rgba(0xef444455).into(), theme::red_text())
    } else if active {
        (rgba(0x3b82f636).into(), rgba(0x60a5fa99).into(), theme::text_primary())
    } else {
        (rgba(0xffffff0d).into(), rgba(0xffffff1a).into(), theme::text_secondary())
    };
    div()
        .id(id)
        .cursor_pointer()
        .h(px(26.0))
        .px(px(9.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .hover(|s| s.bg(rgba(0xffffff1c)).text_color(theme::text_primary()))
        .flex()
        .items_center()
        .text_size(px(11.5))
        .text_color(text)
        .on_click(on_click)
        .child(label)
}

fn hud_pair_row(k1: &str, v1: String, k2: &str, v2: String) -> Div {
    div()
        .flex()
        .gap(px(10.0))
        .child(hud_kv(k1, v1))
        .child(hud_kv(k2, v2))
}

fn hud_kv(key: &str, val: String) -> Div {
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_between()
        .text_size(px(11.5))
        .child(div().text_color(theme::text_secondary()).child(key.to_string()))
        .child(div().text_color(theme::text_primary()).child(val))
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
