use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{BackendCommand, UiSnapshot};
use crate::components::icon;
use crate::state::ActiveView;
use crate::theme;

pub fn render_sidebar(
    app: &FluxDeskApp,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let device_count = snap.devices.len();
    let host_enabled = snap.config.host.enabled;
    let host_port = snap.capabilities.quic_port;
    let short_id: String = snap.capabilities.device_id.chars().take(8).collect();
    let full_id = snap.capabilities.device_id.clone();

    div()
        .w(px(212.0))
        .h_full()
        .bg(theme::bg_sidebar())
        .border_r_1()
        .border_color(theme::border())
        .flex()
        .flex_col()
        .justify_between()
        .p(px(12.0))
        .flex_shrink_0()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(4.0))
                        .flex()
                        .items_center()
                        .gap(px(9.0))
                        .child(img("icons/fluxdesk.png").size(px(24.0)).rounded(px(6.0)))
                        .child(
                            div()
                                .text_size(px(14.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme::text_primary())
                                .child("FluxDesk"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(nav_item(
                            "nav-devices",
                            "icons/devices.svg",
                            "设备",
                            (device_count > 0).then(|| device_count.to_string()),
                            app.active_view == ActiveView::Devices,
                            ActiveView::Devices,
                            cx,
                        ))
                        .child(nav_item(
                            "nav-network",
                            "icons/network.svg",
                            "网络",
                            None,
                            app.active_view == ActiveView::Network,
                            ActiveView::Network,
                            cx,
                        ))
                        .child(nav_item(
                            "nav-settings",
                            "icons/settings.svg",
                            "设置",
                            None,
                            app.active_view == ActiveView::Settings,
                            ActiveView::Settings,
                            cx,
                        )),
                ),
        )
        .child(
            div()
                .p(px(12.0))
                .rounded(px(10.0))
                .bg(theme::bg_surface())
                .border_1()
                .border_color(theme::border())
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(7.0))
                                .child(
                                    div()
                                        .w(px(7.0))
                                        .h(px(7.0))
                                        .rounded(px(99.0))
                                        .flex_shrink_0()
                                        .bg(if host_enabled {
                                            theme::green()
                                        } else {
                                            theme::text_muted()
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text_primary())
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(snap.capabilities.hostname.clone()),
                                ),
                        )
                        .child(
                            div()
                                .id("host-mode-toggle")
                                .cursor_pointer()
                                .flex_shrink_0()
                                .px(px(8.0))
                                .py(px(2.0))
                                .rounded(px(99.0))
                                .bg(if host_enabled {
                                    theme::accent()
                                } else {
                                    theme::border_strong()
                                })
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if host_enabled {
                                    theme::text_on_accent()
                                } else {
                                    theme::text_primary()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.backend
                                        .send(BackendCommand::ToggleHost(!host_enabled));
                                    cx.notify();
                                }))
                                .child(if host_enabled { "开启" } else { "关闭" }),
                        ),
                )
                .child(
                    div()
                        .id("copy-host-id")
                        .cursor_pointer()
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(theme::bg_subtle())
                        .hover(|s| s.bg(theme::border()))
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .text_color(theme::text_secondary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(full_id.clone()));
                            this.drafts.host_id_copied = true;
                            cx.notify();
                        }))
                        .child(format!("ID: {short_id}"))
                        .child(
                            div()
                                .text_color(if app.drafts.host_id_copied {
                                    theme::accent()
                                } else {
                                    theme::text_muted()
                                })
                                .child(if app.drafts.host_id_copied {
                                    "已复制"
                                } else {
                                    "复制"
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .child(if host_enabled {
                            "允许其他设备连接"
                        } else {
                            "仅控制端"
                        })
                        .child(format!(":{host_port}")),
                ),
        )
}

fn nav_item(
    id: &'static str,
    icon_path: &'static str,
    label: &'static str,
    badge_text: Option<String>,
    active: bool,
    target: ActiveView,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let mut row = div()
        .id(id)
        .cursor_pointer()
        .px(px(11.0))
        .py(px(8.0))
        .rounded(px(9.0))
        .bg(if active {
            theme::bg_surface()
        } else {
            gpui::transparent_black()
        })
        .border_1()
        .border_color(if active {
            theme::border()
        } else {
            gpui::transparent_black()
        })
        .hover(|s| s.bg(theme::bg_surface_hover()))
        .flex()
        .items_center()
        .justify_between()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.active_view = target;
            this.drafts.blur();
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(9.0))
                .child(icon(
                    icon_path,
                    16.0,
                    if active {
                        theme::accent()
                    } else {
                        theme::text_secondary()
                    },
                ))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if active {
                            theme::text_primary()
                        } else {
                            theme::text_secondary()
                        })
                        .child(label),
                ),
        );

    if let Some(count) = badge_text {
        row = row.child(
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(99.0))
                .bg(theme::bg_subtle())
                .text_size(px(10.5))
                .text_color(theme::text_secondary())
                .child(count),
        );
    }

    row
}
