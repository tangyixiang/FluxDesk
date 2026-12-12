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
    let host_port = snap.capabilities.sunshine_base_port;
    let sunshine_ok = snap.capabilities.sunshine_running;

    div()
        .w(px(216.0))
        .h_full()
        .bg(theme::bg_sidebar())
        .border_r_1()
        .border_color(theme::border())
        .flex()
        .flex_col()
        .flex_shrink_0()
        // Brand Header
        .child(
            div()
                .h(px(44.0))
                .px(px(16.0))
                .border_b_1()
                .border_color(theme::border())
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(img("icons/fluxdesk.png").size(px(20.0)).rounded(px(5.0)))
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text_primary())
                                .child("FluxDesk"),
                        ),
                )
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(theme::bg_app())
                        .border_1()
                        .border_color(theme::border())
                        .text_size(px(10.5))
                        .text_color(theme::text_muted())
                        .child(format!("v{}", snap.capabilities.versions.fluxdesk)),
                ),
        )
        // Navigation items
        .child(
            div()
                .flex_1()
                .p(px(8.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(nav_item(
                    "nav-devices",
                    "icons/devices.svg",
                    "设备",
                    Some(device_count.to_string()),
                    app.active_view == ActiveView::Devices,
                    ActiveView::Devices,
                    cx,
                ))
                .child(nav_item(
                    "nav-transfers",
                    "icons/transfers.svg",
                    "剪贴板与传输",
                    None,
                    app.active_view == ActiveView::Transfers,
                    ActiveView::Transfers,
                    cx,
                ))
                .child(nav_item(
                    "nav-network",
                    "icons/network.svg",
                    "EasyTier 网络",
                    None,
                    app.active_view == ActiveView::Network,
                    ActiveView::Network,
                    cx,
                ))
                .child(nav_item(
                    "nav-runtime",
                    "icons/runtime.svg",
                    "运行时与权限",
                    None,
                    app.active_view == ActiveView::Runtime,
                    ActiveView::Runtime,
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
        )
        // Bottom Host Status Footer
        .child(
            div()
                .p(px(12.0))
                .border_t_1()
                .border_color(theme::border())
                .bg(theme::bg_app())
                .flex()
                .flex_col()
                .gap(px(6.0))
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
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_primary())
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(snap.capabilities.hostname.clone()),
                        )
                        .child(
                            div()
                                .id("host-mode-toggle")
                                .cursor_pointer()
                                .flex_shrink_0()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(99.0))
                                .bg(if host_enabled {
                                    theme::accent()
                                } else {
                                    theme::border_strong()
                                })
                                .text_size(px(10.5))
                                .text_color(theme::text_primary())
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
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .w(px(7.0))
                                        .h(px(7.0))
                                        .rounded(px(99.0))
                                        .bg(if sunshine_ok {
                                            theme::green()
                                        } else if host_enabled {
                                            theme::amber()
                                        } else {
                                            theme::text_muted()
                                        }),
                                )
                                .child(format!("被控 :{host_port}")),
                        )
                        .child("no-tun"),
                ),
        )
}

fn nav_item(
    id: &'static str,
    icon_path: &'static str,
    label: &'static str,
    badge: Option<String>,
    active: bool,
    target: ActiveView,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let fg = if active {
        theme::text_primary()
    } else {
        theme::text_secondary()
    };

    let mut row = div()
        .id(id)
        .cursor_pointer()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(if active {
            theme::border()
        } else {
            gpui::transparent_black()
        })
        .bg(if active {
            theme::bg_surface()
        } else {
            gpui::transparent_black()
        })
        .hover(|s| s.bg(theme::bg_surface()).text_color(theme::text_primary()))
        .text_size(px(13.0))
        .text_color(fg)
        .flex()
        .items_center()
        .justify_between()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.active_view = target;
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(9.0))
                .child(icon(icon_path, 15.0, fg))
                .child(label),
        );

    if let Some(b) = badge {
        row = row.child(
            div()
                .text_size(px(11.0))
                .text_color(theme::text_muted())
                .child(b),
        );
    }
    row
}
