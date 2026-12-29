use fluxdesk_core::{DeviceSnapshot, RouteKind};
use fluxdesk_platform::PermissionState;
use fluxdesk_proto::{DeviceKind, OsKind};
use gpui::prelude::FluentBuilder;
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

    // Contextual alert banner: firewall always matters on Windows; Screen Recording /
    // Accessibility only apply when this machine accepts incoming host connections.
    let host_perms_missing = snap.config.host.enabled
        && (matches!(
            snap.permissions.screen_recording,
            PermissionState::Missing | PermissionState::RestartRequired
        ) || matches!(
            snap.permissions.accessibility,
            PermissionState::Missing | PermissionState::RestartRequired
        ));
    let show_perm_banner = !app.drafts.alert_dismissed
        && (matches!(snap.permissions.firewall_ready, PermissionState::Missing)
            || host_perms_missing);

    if show_perm_banner {
        let (msg, btn_label, perm_kind, needs_restart) =
            if matches!(snap.permissions.firewall_ready, PermissionState::Missing) {
                (
                    "Windows 防火墙尚未放行连接端口，可能导致直连失败。",
                    "立即放行",
                    "firewall",
                    false,
                )
            } else if matches!(
                snap.permissions.screen_recording,
                PermissionState::RestartRequired
            ) {
                (
                    "「屏幕录制」权限已开启，重启 FluxDesk 后即可生效。",
                    "立即重启",
                    "screen_recording",
                    true,
                )
            } else if matches!(snap.permissions.screen_recording, PermissionState::Missing) {
                (
                    "需要开启「屏幕录制」权限，其他设备才能查看本机画面。",
                    "前往开启",
                    "screen_recording",
                    false,
                )
            } else {
                (
                    "需要开启「辅助功能」权限，才能允许远端控制鼠标与键盘。",
                    "前往开启",
                    "accessibility",
                    false,
                )
            };

        root = root.child(
            div()
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme::amber())
                .bg(theme::amber_soft())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::amber_text())
                        .child(msg),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .id("alert-fix-btn")
                                .cursor_pointer()
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .bg(theme::accent())
                                .hover(|s| s.bg(theme::accent_hover()))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_on_accent())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if needs_restart {
                                        this.relaunch(cx);
                                    } else {
                                        this.backend
                                            .send(BackendCommand::OpenPermission(perm_kind.to_string()));
                                        cx.notify();
                                    }
                                }))
                                .child(btn_label),
                        )
                        .child(
                            div()
                                .id("alert-dismiss-btn")
                                .cursor_pointer()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .text_size(px(12.0))
                                .text_color(theme::text_secondary())
                                .hover(|s| s.bg(theme::bg_surface_hover()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.drafts.alert_dismissed = true;
                                    cx.notify();
                                }))
                                .child("忽略"),
                        ),
                ),
        );
    }

    // Search + filter + transfer history toolbar
    let search_focused = app.drafts.focused == Some(EditField::DeviceSearch);
    let search_display = if app.drafts.device_search.is_empty() {
        if search_focused {
            "|".to_string()
        } else {
            "搜索设备名称或 IP...".to_string()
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

    let transfer_count = snap.transfers.len();
    let filter_online = app.drafts.device_filter_online;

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
                    .py(px(7.0))
                    .rounded(px(8.0))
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
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .gap(px(2.0))
                            .p(px(2.0))
                            .rounded(px(8.0))
                            .bg(theme::bg_subtle())
                            .border_1()
                            .border_color(theme::border())
                            .child(filter_tab_btn("filter-all", "全部", !filter_online, false, cx))
                            .child(filter_tab_btn(
                                "filter-online",
                                "在线",
                                filter_online,
                                true,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .id("open-transfers-btn")
                            .cursor_pointer()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(theme::bg_surface())
                            .border_1()
                            .border_color(theme::border())
                            .hover(|s| s.bg(theme::bg_surface_hover()))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.drafts.transfer_modal_device = None;
                                this.drafts.transfer_history_open = true;
                                cx.notify();
                            }))
                            .child("传输记录")
                            .when(transfer_count > 0, |el| {
                                el.child(
                                    div()
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(99.0))
                                        .bg(theme::accent_soft())
                                        .text_size(px(10.5))
                                        .text_color(theme::accent())
                                        .child(transfer_count.to_string()),
                                )
                            }),
                    ),
            ),
    );

    if !snap.config.easytier.is_configured() {
        root = root.child(
            div()
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme::border())
                .bg(theme::bg_surface())
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::text_secondary())
                        .child("未配置远程网络，当前仅显示局域网内设备。"),
                )
                .child(
                    div()
                        .id("go-network-cfg")
                        .cursor_pointer()
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .bg(theme::accent())
                        .hover(|s| s.bg(theme::accent_hover()))
                        .text_size(px(12.0))
                        .text_color(theme::text_on_accent())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.active_view = ActiveView::Network;
                            cx.notify();
                        }))
                        .child("前往网络"),
                ),
        );
    }

    let query = app.drafts.device_search.trim().to_ascii_lowercase();
    let filtered: Vec<&DeviceSnapshot> = snap
        .devices
        .iter()
        .filter(|d| {
            if filter_online && d.route == RouteKind::Offline {
                return false;
            }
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
            "在网络页加入同一网络，或在局域网内启动另一台设备。"
        } else {
            "请调整筛选或搜索关键词。"
        };
        let mut empty_box = div()
            .p(px(42.0))
            .rounded(px(12.0))
            .bg(theme::bg_surface())
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(14.5))
                    .font_weight(FontWeight::SEMIBOLD)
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
                    .rounded(px(7.0))
                    .bg(theme::accent())
                    .hover(|s| s.bg(theme::accent_hover()))
                    .text_size(px(12.5))
                    .text_color(theme::text_on_accent())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_view = ActiveView::Network;
                        cx.notify();
                    }))
                    .child("配置网络"),
            );
        }
        return root.child(empty_box);
    }

    let mut rows = div().flex().flex_col().gap(px(14.0));
    for (row_idx, chunk) in filtered.chunks(2).enumerate() {
        let mut row = div().flex().gap(px(14.0));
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

fn filter_tab_btn(
    id: &'static str,
    label: &'static str,
    active: bool,
    online_only: bool,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .cursor_pointer()
        .px(px(10.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(if active {
            theme::bg_surface()
        } else {
            gpui::transparent_black()
        })
        .text_size(px(12.0))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            theme::text_primary()
        } else {
            theme::text_secondary()
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            this.drafts.device_filter_online = online_only;
            cx.notify();
        }))
        .child(label)
}

fn render_device_card(
    device: &DeviceSnapshot,
    global_idx: usize,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let offline = device.route == RouteKind::Offline;
    let lat_suffix = device
        .lat_ms
        .map(|ms| format!(" {ms:.0} ms"))
        .unwrap_or_default();
    let (route_label, dot_color, route_bg, route_fg) = match device.route {
        RouteKind::LanDirect => (
            format!("局域网{lat_suffix}"),
            theme::green(),
            theme::green_soft(),
            theme::green_text(),
        ),
        RouteKind::DirectUdpP2p => (
            format!("P2P 直连{lat_suffix}"),
            theme::green(),
            theme::green_soft(),
            theme::green_text(),
        ),
        RouteKind::EasyTierP2p => (
            format!("直连{lat_suffix}"),
            theme::green(),
            theme::green_soft(),
            theme::green_text(),
        ),
        RouteKind::EasyTierRelay => (
            format!("中继{lat_suffix}"),
            theme::amber(),
            theme::amber_soft(),
            theme::amber_text(),
        ),
        RouteKind::Offline => (
            "离线".to_string(),
            theme::text_muted(),
            theme::bg_subtle(),
            theme::text_muted(),
        ),
    };

    let ip_display = device
        .lan_ipv4
        .clone()
        .or_else(|| device.virtual_ipv4.clone())
        .unwrap_or_else(|| "-".to_string());
    let is_mobile = device.device_kind == DeviceKind::Mobile;
    let is_remoteable = device.is_remoteable();
    let os_label = match device.device_kind {
        DeviceKind::Mobile => format!("{} · {}", device.os.label(), DeviceKind::Mobile.label()),
        DeviceKind::Desktop => device.os.label().to_string(),
    };
    let os_icon = match (device.os, device.device_kind) {
        (_, DeviceKind::Mobile) => "icons/mobile.svg",
        (OsKind::Windows, _) => "icons/windows.svg",
        (OsKind::MacOs, _) => "icons/macos.svg",
        _ => "icons/devices.svg",
    };

    let port_hint = (device.service_port > 0).then(|| format!(":{}", device.service_port));
    let loss_hint = device.loss_rate.clone();

    let has_custom_preset = snap.config.device_presets.contains_key(&device.device_id);
    let active_session = snap
        .active_streams
        .iter()
        .find(|s| s.device_id == device.device_id);
    let active_sid = active_session.map(|s| s.session_id.clone());
    let dev_connect = device.clone();
    let dev_transfer = device.clone();
    let dev_power = device.clone();
    let dev_preset = device.clone();

    div()
        .flex_1()
        .min_w_0()
        .bg(theme::bg_surface())
        .border_1()
        .border_color(if active_sid.is_some() {
            theme::green()
        } else {
            theme::border()
        })
        .rounded(px(12.0))
        .p(px(16.0))
        .flex()
        .flex_col()
        .gap(px(12.0))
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
                        .gap(px(11.0))
                        .min_w_0()
                        .child(
                            div()
                                .w(px(36.0))
                                .h(px(36.0))
                                .rounded(px(9.0))
                                .bg(theme::bg_subtle())
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(icon(os_icon, 17.0, theme::text_secondary())),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(14.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text_primary())
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(device.hostname.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme::text_muted())
                                        .child(ip_display),
                                ),
                        ),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(99.0))
                        .bg(route_bg)
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .flex_shrink_0()
                        .child(div().w(px(6.0)).h(px(6.0)).rounded(px(99.0)).bg(dot_color))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(route_fg)
                                .child(route_label),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.0))
                .text_size(px(12.0))
                .text_color(theme::text_secondary())
                .child(os_label)
                .when_some(port_hint, |el, p| el.child(p))
                .when_some(loss_hint, |el, loss| el.child(format!("丢包 {loss}")))
                .when(active_sid.is_some(), |el| {
                    el.child(
                        div()
                            .px(px(7.0))
                            .py(px(1.5))
                            .rounded(px(99.0))
                            .bg(theme::green_soft())
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::green_text())
                            .child("远控中"),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child({
                    let is_this_connecting = snap
                        .connecting_device_ids
                        .iter()
                        .any(|id| id == &device.device_id);
                    let mut btn = div()
                        .id(("connect-btn", global_idx))
                        .flex_1()
                        .h(px(34.0))
                        .rounded(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM);
                    if let Some(sid) = active_sid.clone() {
                        btn = btn
                            .cursor_pointer()
                            .bg(theme::green())
                            .hover(|s| s.opacity(0.9))
                            .text_color(theme::text_on_accent())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.focus_stream_window(&sid, cx);
                                cx.notify();
                            }))
                            .child("唤起窗口");
                    } else if offline {
                        btn = btn
                            .bg(theme::bg_subtle())
                            .text_color(theme::text_muted())
                            .child("设备离线");
                    } else if !is_remoteable {
                        btn = btn
                            .bg(theme::bg_subtle())
                            .text_color(theme::text_muted())
                            .child(if is_mobile { "仅控制端" } else { "未开启被控" });
                    } else if is_this_connecting {
                        btn = btn
                            .bg(theme::accent_soft())
                            .text_color(theme::accent())
                            .child("连接中...");
                    } else {
                        btn = btn
                            .cursor_pointer()
                            .bg(theme::accent())
                            .hover(|s| s.bg(theme::accent_hover()))
                            .text_color(theme::text_on_accent())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.backend.send(BackendCommand::ConnectDevice {
                                    device: dev_connect.clone(),
                                    preset: None,
                                });
                                cx.notify();
                            }))
                            .child("连接");
                    }
                    btn
                })
                .when_some(active_sid.clone(), |el, sid| {
                    el.child(
                        div()
                            .id(("disconnect-btn", global_idx))
                            .cursor_pointer()
                            .h(px(34.0))
                            .px(px(11.0))
                            .rounded(px(8.0))
                            .bg(theme::red_soft())
                            .hover(|s| s.opacity(0.88))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::red_text())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.backend.send(BackendCommand::DisconnectStream {
                                    session_id: sid.clone(),
                                });
                                cx.notify();
                            }))
                            .child("断开"),
                    )
                })
                .when(!offline && !is_mobile, |el| {
                    el.child(
                        div()
                            .id(("transfer-btn", global_idx))
                            .cursor_pointer()
                            .h(px(34.0))
                            .px(px(11.0))
                            .rounded(px(8.0))
                            .bg(theme::bg_surface())
                            .border_1()
                            .border_color(theme::border())
                            .hover(|s| s.bg(theme::bg_surface_hover()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(12.5))
                            .text_color(theme::text_primary())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.drafts.transfer_modal_device = Some(dev_transfer.clone());
                                this.drafts.transfer_history_open = true;
                                cx.notify();
                            }))
                            .child("传文件"),
                    )
                })
                .when(!offline && !is_mobile && is_remoteable, |el| {
                    el.child(
                        div()
                            .id(("power-btn", global_idx))
                            .cursor_pointer()
                            .h(px(34.0))
                            .px(px(11.0))
                            .rounded(px(8.0))
                            .bg(theme::bg_surface())
                            .border_1()
                            .border_color(theme::border())
                            .hover(|s| s.bg(theme::bg_surface_hover()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(12.5))
                            .text_color(theme::text_primary())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.drafts.power_modal_device = Some(dev_power.clone());
                                this.drafts.power_confirm_action = None;
                                cx.notify();
                            }))
                            .child("电源"),
                    )
                })
                .when(!is_mobile, |el| {
                    el.child(
                        div()
                            .id(("preset-btn", global_idx))
                            .cursor_pointer()
                            .h(px(34.0))
                            .px(px(11.0))
                            .rounded(px(8.0))
                            .bg(theme::bg_surface())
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
                            .text_size(px(12.5))
                            .text_color(if has_custom_preset {
                                theme::accent()
                            } else {
                                theme::text_primary()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let cfg = this.backend.read_snapshot().config;
                                let preset = cfg
                                    .device_presets
                                    .get(&dev_preset.device_id)
                                    .unwrap_or(&cfg.stream_defaults);
                                this.drafts.preset_modal = Some(StreamPresetModalState::from_device(
                                    dev_preset.clone(),
                                    preset,
                                ));
                                cx.notify();
                            }))
                            .child("预设"),
                    )
                }),
        )
}
