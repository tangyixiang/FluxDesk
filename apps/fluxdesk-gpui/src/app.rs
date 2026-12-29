use std::collections::{HashMap, HashSet};
use std::time::Duration;

use fluxdesk_platform::LOG_SESSION;
use gpui::prelude::FluentBuilder;
use gpui::*;

use crate::backend::{BackendCommand, BackendHandle};
use crate::components::icon;
use crate::state::{ActiveView, FormDrafts};
use crate::stream::viewport::StreamViewport;
use crate::theme;
use crate::views::{devices, modals, network, settings, sidebar};

pub struct FluxDeskApp {
    pub backend: BackendHandle,
    pub active_view: ActiveView,
    pub drafts: FormDrafts,
    pub focus_handle: FocusHandle,
    last_rendered_revision: u64,
    stream_windows: HashMap<String, AnyWindowHandle>,
}

impl FluxDeskApp {
    pub fn new(backend: BackendHandle, cx: &mut Context<Self>) -> Self {
        let snap = backend.read_snapshot();
        let initial_rev = snap.revision;
        let drafts = FormDrafts::from_config(&snap.config);

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let keep_going = this.update(cx, |app, cx| {
                    app.maybe_open_stream_window(cx);
                    let rev = app.backend.current_revision();
                    if rev != app.last_rendered_revision {
                        app.last_rendered_revision = rev;
                        cx.notify();
                    }
                });
                if keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            backend,
            active_view: ActiveView::Devices,
            drafts,
            focus_handle: cx.focus_handle(),
            last_rendered_revision: initial_rev,
            stream_windows: HashMap::new(),
        }
    }

    pub fn relaunch(&self, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        cx.spawn(async move |_, cx| {
            backend.shutdown().await;
            if let Err(err) = fluxdesk_platform::relaunch_current_app() {
                backend.send(BackendCommand::ReportError(format!(
                    "重启应用失败: {err}"
                )));
                return;
            }
            let _ = cx.update(|cx| cx.quit());
        })
        .detach();
    }

    /// Bring an already-open remote control window to the foreground and focus it.
    pub fn focus_stream_window(&mut self, session_id: &str, cx: &mut Context<Self>) -> bool {
        if let Some(handle) = self.stream_windows.get(session_id).copied() {
            let ok = handle
                .update(cx, |_, window, _| {
                    window.activate_window();
                })
                .is_ok();
            if ok {
                cx.activate(true);
                return true;
            }
            self.stream_windows.remove(session_id);
        }
        // Fallback: if window was closed externally while session is still alive, re-open it.
        self.maybe_open_stream_window(cx);
        if let Some(handle) = self.stream_windows.get(session_id).copied() {
            let ok = handle
                .update(cx, |_, window, _| {
                    window.activate_window();
                })
                .is_ok();
            if ok {
                cx.activate(true);
                return true;
            }
        }
        false
    }

    fn maybe_open_stream_window(&mut self, cx: &mut Context<Self>) {
        let active_list = self.backend.list_active_stream_metas();
        let active_ids: HashSet<String> = active_list.iter().map(|(sid, _, _)| sid.clone()).collect();
        self.stream_windows.retain(|sid, _| active_ids.contains(sid));

        if active_list.is_empty() {
            return;
        }

        let snap = self.backend.read_snapshot();
        for (session_id, meta, bridge) in active_list {
            if self.stream_windows.contains_key(&session_id) {
                continue;
            }

            let prefer_fullscreen = snap
                .config
                .device_presets
                .get(&meta.device.device_id)
                .map(|p| p.fullscreen)
                .unwrap_or(snap.config.stream_defaults.fullscreen);

            let backend = self.backend.clone();
            let cap_w = meta.negotiated.capture_width.max(640) as f32;
            let cap_h = meta.negotiated.capture_height.max(360) as f32;
            let aspect = cap_w / cap_h;
            let win_w = cap_w.min(1360.0).max(960.0);
            let win_h = (win_w / aspect).clamp(580.0, 920.0);
            let offset_px = (self.stream_windows.len() as f32) * 28.0;
            let mut bounds = Bounds::centered(None, size(px(win_w), px(win_h)), cx);
            bounds.origin.x += px(offset_px);
            bounds.origin.y += px(offset_px);
            let window_bounds = if prefer_fullscreen {
                WindowBounds::Fullscreen(bounds)
            } else {
                WindowBounds::Windowed(bounds)
            };

            let options = WindowOptions {
                window_bounds: Some(window_bounds),
                window_background: WindowBackgroundAppearance::Opaque,
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("FluxDesk - {}", meta.device.hostname).into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                ..Default::default()
            };

            match cx.open_window(options, move |window, cx| {
                let view = cx.new(|cx| StreamViewport::new(backend, bridge, meta, window, cx));
                let focus = view.read(cx).focus_handle();
                window.focus(&focus);
                view
            }) {
                Ok(handle) => {
                    self.stream_windows.insert(session_id, handle.into());
                }
                Err(err) => {
                    tracing::warn!(
                        target: LOG_SESSION,
                        "failed to open stream viewport window: {err}"
                    );
                }
            }
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drafts.focused.is_none() {
            if event.keystroke.key.as_str() == "escape" {
                if self.drafts.preset_modal.is_some() {
                    self.drafts.preset_modal = None;
                    cx.notify();
                } else if self.drafts.transfer_history_open {
                    self.drafts.transfer_history_open = false;
                    self.drafts.transfer_modal_device = None;
                    cx.notify();
                }
            }
            return;
        }

        let key = event.keystroke.key.as_str();
        let cmd_or_ctrl = event.keystroke.modifiers.platform || event.keystroke.modifiers.control;

        let changed = if cmd_or_ctrl && key.eq_ignore_ascii_case("a") {
            self.drafts.mark_select_all()
        } else if cmd_or_ctrl && key.eq_ignore_ascii_case("c") {
            if let Some(val) = self.drafts.focused_value() {
                cx.write_to_clipboard(ClipboardItem::new_string(val.to_string()));
            }
            false
        } else if cmd_or_ctrl && key.eq_ignore_ascii_case("v") {
            if let Some(item) = cx.read_from_clipboard() {
                if let Some(text) = item.text() {
                    let clean = text.trim_matches(&['\r', '\n'][..]);
                    self.drafts.insert_text(clean)
                } else {
                    false
                }
            } else {
                false
            }
        } else if (cmd_or_ctrl && key == "backspace")
            || (cmd_or_ctrl && key.eq_ignore_ascii_case("u"))
        {
            self.drafts.clear_focused()
        } else if key == "backspace" {
            self.drafts.backspace()
        } else if key == "delete" {
            self.drafts.delete_forward()
        } else if key == "left" {
            self.drafts.move_left()
        } else if key == "right" {
            self.drafts.move_right()
        } else if key == "home" {
            self.drafts.move_home()
        } else if key == "end" {
            self.drafts.move_end()
        } else if key == "escape" || key == "enter" {
            self.drafts.blur();
            true
        } else if let Some(ch) = &event.keystroke.key_char {
            if !cmd_or_ctrl && !ch.chars().all(|c| c.is_control()) {
                self.drafts.insert_text(ch)
            } else {
                false
            }
        } else {
            false
        };

        if changed {
            cx.notify();
        }
    }
}

impl Render for FluxDeskApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.backend.read_snapshot();
        self.last_rendered_revision = snap.revision;
        theme::sync_theme(snap.config.theme_mode, window.appearance());

        let body: AnyElement = match self.active_view {
            ActiveView::Devices => devices::render_devices(self, &snap, cx).into_any_element(),
            ActiveView::Network => network::render_network(self, &snap, cx).into_any_element(),
            ActiveView::Settings => settings::render_settings(self, &snap, cx).into_any_element(),
        };

        let mut root = div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.drafts.focused.is_some() {
                        this.drafts.blur();
                        cx.notify();
                    }
                }),
            )
            .size_full()
            .bg(theme::bg_app())
            .text_color(theme::text_primary())
            .flex()
            .relative()
            .child(sidebar::render_sidebar(self, &snap, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .min_h(px(48.0))
                            .px(px(24.0))
                            .py(px(8.0))
                            .border_b_1()
                            .border_color(theme::border())
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(17.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme::text_primary())
                                            .flex_shrink_0()
                                            .child(self.active_view.title()),
                                    )
                                    .when(!snap.active_streams.is_empty(), |el| {
                                        let mut pills = div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .overflow_hidden();
                                        for (idx, sess) in snap.active_streams.iter().enumerate() {
                                            let sid_focus = sess.session_id.clone();
                                            let sid_close = sess.session_id.clone();
                                            pills = pills.child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(99.0))
                                                    .bg(theme::green_soft())
                                                    .border_1()
                                                    .border_color(theme::green())
                                                    .child(
                                                        div()
                                                            .id(("topbar-sess-focus", idx))
                                                            .cursor_pointer()
                                                            .pl(px(9.0))
                                                            .pr(px(6.0))
                                                            .py(px(3.0))
                                                            .flex()
                                                            .items_center()
                                                            .gap(px(5.0))
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                this.focus_stream_window(&sid_focus, cx);
                                                                cx.notify();
                                                            }))
                                                            .child(
                                                                div()
                                                                    .w(px(6.0))
                                                                    .h(px(6.0))
                                                                    .rounded_full()
                                                                    .bg(theme::green()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.5))
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .text_color(theme::green_text())
                                                                    .child(format!("远控中 · {}", sess.hostname)),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .id(("topbar-sess-close", idx))
                                                            .cursor_pointer()
                                                            .pr(px(7.0))
                                                            .pl(px(2.0))
                                                            .py(px(3.0))
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                this.backend.send(
                                                                    BackendCommand::DisconnectStream {
                                                                        session_id: sid_close.clone(),
                                                                    },
                                                                );
                                                                cx.notify();
                                                            }))
                                                            .child(icon(
                                                                "icons/close.svg",
                                                                10.0,
                                                                theme::green_text(),
                                                            )),
                                                    ),
                                            );
                                        }
                                        el.child(pills)
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .min_w_0()
                                    .when_some(snap.last_error.clone(), |el, err| {
                                        el.child(
                                            div()
                                                .max_w(px(460.0))
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(6.0))
                                                .bg(theme::red_soft())
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_size(px(12.0))
                                                        .text_color(theme::red_text())
                                                        .child(err),
                                                )
                                                .child(
                                                    div()
                                                        .id("dismiss-error-btn")
                                                        .cursor_pointer()
                                                        .flex_shrink_0()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.backend
                                                                .send(BackendCommand::DismissError);
                                                            cx.notify();
                                                        }))
                                                        .child(icon(
                                                            "icons/close.svg",
                                                            12.0,
                                                            theme::red_text(),
                                                        )),
                                                ),
                                        )
                                    })
                                    .when_some(snap.status_message.clone(), |el, msg| {
                                        el.child(
                                            div()
                                                .max_w(px(260.0))
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_size(px(12.0))
                                                .text_color(theme::text_muted())
                                                .child(msg),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id("topbar-refresh")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .px(px(11.0))
                                            .py(px(5.0))
                                            .rounded(px(8.0))
                                            .bg(theme::bg_surface())
                                            .border_1()
                                            .border_color(theme::border())
                                            .hover(|s| s.bg(theme::bg_surface_hover()))
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme::text_primary())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.backend.send(BackendCommand::Refresh);
                                                cx.notify();
                                            }))
                                            .child("刷新"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("main-content-scroll")
                            .flex_1()
                            .p(px(24.0))
                            .overflow_y_scroll()
                            .child(body),
                    ),
            );

        if self.drafts.transfer_history_open {
            root = root.child(modals::render_transfer_modal(self, &snap, cx));
        }

        if let Some(modal) = &self.drafts.preset_modal {
            root = root.child(modals::render_preset_modal(self, modal, cx));
        }

        if let Some(device) = &self.drafts.power_modal_device {
            root = root.child(modals::render_power_modal(self, device, cx));
        }

        root
    }
}
