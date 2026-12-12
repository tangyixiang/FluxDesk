use fluxdesk_core::{DeviceSnapshot, RouteKind};
use fluxdesk_proto::OsKind;
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{BackendCommand, UiSnapshot};
use crate::components::icon;
use crate::state::{ActiveView, EditField, StreamPresetModalState, format_with_cursor};
use crate::theme;

pub fn render_devices(
    app: &FluxDeskApp,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let mut root = div().flex().flex_col().gap(px(14.0));

    // Search bar row
    let search_focused = app.drafts.focused == Some(EditField::DeviceSearch);
    let search_display = if app.drafts.device_search.is_empty() {
        if search_focused {
            "|".to_string()
        } else {
            "搜索设备名或 IP".to_string()
        }
    } else if search_focused {
        format_with_cursor(
            &app.drafts.device_search,
            app.drafts.cursor,
            app.drafts.select_all,
        )
    } else {
        app.drafts.device_search.clone()
    };

    root = root.child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .id("device-search-input")
                    .w(px(280.0))
                    .cursor_pointer()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(theme::bg_input())
                    .border_1()
                    .border_color(if search_focused {
                        theme::accent()
                    } else {
                        theme::border()
                    })
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.drafts.focus_field(EditField::DeviceSearch);
                        window.focus(&this.focus_handle);
                        cx.notify();
                    }))
                    .child(icon("icons/search.svg", 13.0, theme::text_muted()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(12.5))
                            .text_color(if app.drafts.device_search.is_empty() && !search_focused {
                                theme::text_muted()
                            } else {
                                theme::text_primary()
                            })
                            .child(search_display),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .child(format!("已发现 {} 台设备", snap.devices.len())),
            ),
    );

    if !snap.config.easytier.is_configured() {
        root = root.child(
            div()
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme::amber())
                .bg(theme::amber_soft())
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::amber_text())
                        .child("EasyTier 网络尚未配置，当前仅发现局域网设备。"),
                )
                .child(
                    div()
                        .id("go-network-cfg")
                        .cursor_pointer()
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .bg(theme::accent())
                        .text_size(px(12.0))
                        .text_color(theme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.active_view = ActiveView::Network;
                            cx.notify();
                        }))
                        .child("配置节点"),
                ),
        );
    }

    let query = app.drafts.device_search.trim().to_ascii_lowercase();
    let filtered: Vec<&DeviceSnapshot> = snap
        .devices
        .iter()
        .filter(|d| {
            if query.is_empty() {
                return true;
            }
            d.hostname.to_ascii_lowercase().contains(&query)
                || d.lan_ipv4
                    .as_deref()
                    .map(|ip| ip.contains(&query))
                    .unwrap_or(false)
                || d.virtual_ipv4
                    .as_deref()
                    .map(|ip| ip.contains(&query))
                    .unwrap_or(false)
        })
        .collect();

    if filtered.is_empty() {
        let empty_title = if snap.devices.is_empty() {
            "暂无在线设备"
        } else {
            "无匹配设备"
        };
        let empty_desc = if snap.devices.is_empty() {
            "配置 EasyTier 节点加入同一网络，或在局域网内启动另一台 FluxDesk。"
        } else {
            "调整上方搜索条件以显示设备。"
        };
        let mut empty_box = div()
            .p(px(40.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme::border_strong())
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text_primary())
                    .child(empty_title),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::text_muted())
                    .child(empty_desc),
            );

        if snap.devices.is_empty() {
            empty_box = empty_box.child(
                div()
                    .id("empty-go-net")
                    .mt(px(6.0))
                    .cursor_pointer()
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(theme::accent())
                    .text_size(px(12.5))
                    .text_color(theme::text_primary())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_view = ActiveView::Network;
                        cx.notify();
                    }))
                    .child("配置 EasyTier 网络"),
            );
        }
        return root.child(empty_box);
    }

    // 2-column grid of real discovered devices with globally unique element IDs
    let mut rows = div().flex().flex_col().gap(px(12.0));
    for (row_idx, chunk) in filtered.chunks(2).enumerate() {
        let mut row = div().flex().gap(px(12.0));
        for (col_idx, device) in chunk.iter().enumerate() {
            let global_idx = row_idx * 2 + col_idx;
            row = row.child(render_device_card(device, global_idx, snap, cx));
        }
        if chunk.len() == 1 {
            row = row.child(div().flex_1());
        }
        rows = rows.child(row);
    }
    root.child(rows)
}

fn render_device_card(
    device: &DeviceSnapshot,
    global_idx: usize,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let (route_label, route_bg, route_fg) = match device.route {
        RouteKind::LanDirect => ("LAN", theme::green_soft(), theme::green_text()),
        RouteKind::EasyTierP2p => ("P2P", theme::accent_soft(), theme::accent()),
        RouteKind::EasyTierRelay => ("Relay", theme::amber_soft(), theme::amber_text()),
        RouteKind::Offline => ("Offline", theme::red_soft(), theme::red_text()),
    };

    let ip_display = device
        .lan_ipv4
        .clone()
        .or_else(|| device.virtual_ipv4.clone())
        .unwrap_or_else(|| "-".to_string());
    let lat_display = device
        .lat_ms
        .map(|ms| format!("{ms:.1} ms"))
        .unwrap_or_else(|| "-".to_string());
    let os_label = device.os.map(|o| o.label()).unwrap_or("Remote");
    let os_icon = match device.os {
        Some(OsKind::Windows) => "icons/windows.svg",
        Some(OsKind::MacOs) => "icons/macos.svg",
        _ => "icons/devices.svg",
    };

    let has_custom_preset = snap.config.device_presets.contains_key(&device.device_id);
    let dev_connect = device.clone();
    let dev_pair = device.clone();
    let dev_preset = device.clone();

    div()
        .flex_1()
        .min_w_0()
        .bg(theme::bg_surface())
        .border_1()
        .border_color(theme::border())
        .rounded(px(10.0))
        .p(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        // Top row
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .min_w_0()
                        .child(
                            div()
                                .w(px(30.0))
                                .h(px(30.0))
                                .rounded(px(7.0))
                                .bg(theme::bg_input())
                                .border_1()
                                .border_color(theme::border())
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(icon(os_icon, 15.0, theme::text_secondary())),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text_primary())
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(device.hostname.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme::text_muted())
                                        .child(match device.sunshine_base_port {
                                            Some(p) => format!("{os_label} · :{p}"),
                                            None => format!("{os_label} · 动态端口"),
                                        }),
                                ),
                        ),
                )
                .child(
                    div()
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(route_bg)
                        .text_size(px(11.0))
                        .text_color(route_fg)
                        .flex_shrink_0()
                        .child(route_label),
                ),
        )
        // Metrics bar
        .child(
            div()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(6.0))
                .bg(theme::bg_input())
                .border_1()
                .border_color(theme::border())
                .flex()
                .items_center()
                .gap(px(10.0))
                .text_size(px(11.5))
                .text_color(theme::text_secondary())
                .child(ip_display)
                .child("|")
                .child(lat_display)
                .child("|")
                .child(device.loss_rate.clone().unwrap_or_else(|| "-".to_string())),
        )
        // Actions
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .id(("connect-btn", global_idx))
                        .flex_1()
                        .cursor_pointer()
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(theme::accent())
                        .hover(|s| s.bg(theme::accent_hover()))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text_primary())
                        .flex()
                        .justify_center()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.backend.send(BackendCommand::ConnectDevice {
                                device: dev_connect.clone(),
                                app: "Desktop".to_string(),
                                preset: None,
                            });
                            cx.notify();
                        }))
                        .child("连接桌面"),
                )
                .child(
                    div()
                        .id(("pair-btn", global_idx))
                        .cursor_pointer()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(theme::bg_app())
                        .border_1()
                        .border_color(theme::border())
                        .hover(|s| s.bg(theme::bg_surface_hover()))
                        .text_size(px(12.0))
                        .text_color(theme::text_secondary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.backend
                                .send(BackendCommand::PairDevice(dev_pair.clone()));
                            cx.notify();
                        }))
                        .child("一键配对"),
                )
                .child(
                    div()
                        .id(("preset-btn", global_idx))
                        .cursor_pointer()
                        .w(px(30.0))
                        .h(px(30.0))
                        .rounded(px(6.0))
                        .bg(theme::bg_app())
                        .border_1()
                        .border_color(if has_custom_preset {
                            theme::accent()
                        } else {
                            theme::border()
                        })
                        .hover(|s| s.bg(theme::bg_surface_hover()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let cfg = this.backend.read_snapshot().config;
                            let preset = cfg
                                .device_presets
                                .get(&dev_preset.device_id)
                                .unwrap_or(&cfg.stream_defaults);
                            this.drafts.preset_modal =
                                Some(StreamPresetModalState::from_device(dev_preset.clone(), preset));
                            cx.notify();
                        }))
                        .child(icon(
                            "icons/sliders.svg",
                            14.0,
                            if has_custom_preset {
                                theme::accent()
                            } else {
                                theme::text_secondary()
                            },
                        )),
                ),
        )
}
