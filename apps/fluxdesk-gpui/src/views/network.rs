use fluxdesk_core::EasyTierNodeMode;
use fluxdesk_proto::{
    DeviceKind, device_id_matches_prefix, parse_easytier_hostname, same_normalized_hostname,
};
use gpui::prelude::FluentBuilder;
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{BackendCommand, UiSnapshot};
use crate::components::{badge, editable_field, panel, panel_title};
use crate::state::EditField;
use crate::theme;

pub fn render_network(
    app: &FluxDeskApp,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let mode = app.drafts.node_mode;

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            panel()
                .gap(px(12.0))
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
                                .child(panel_title("组网配置"))
                                .child(badge(
                                    if snap.easytier_running {
                                        "已组网"
                                    } else {
                                        "未连接"
                                    },
                                    if snap.easytier_running {
                                        theme::green_soft()
                                    } else {
                                        theme::bg_subtle()
                                    },
                                    if snap.easytier_running {
                                        theme::green_text()
                                    } else {
                                        theme::text_muted()
                                    },
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(4.0))
                                .p(px(2.0))
                                .rounded(px(7.0))
                                .bg(theme::bg_subtle())
                                .border_1()
                                .border_color(theme::border())
                                .child(mode_btn(
                                    "mode-pub",
                                    "公共节点",
                                    mode == EasyTierNodeMode::Public,
                                    EasyTierNodeMode::Public,
                                    cx,
                                ))
                                .child(mode_btn(
                                    "mode-self",
                                    "自建节点",
                                    mode == EasyTierNodeMode::SelfHosted,
                                    EasyTierNodeMode::SelfHosted,
                                    cx,
                                ))
                                .child(mode_btn(
                                    "mode-hyb",
                                    "混合",
                                    mode == EasyTierNodeMode::Hybrid,
                                    EasyTierNodeMode::Hybrid,
                                    cx,
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(12.0))
                        .child(editable_field(
                            "field-net-name",
                            "网络名称",
                            "输入共享网络名称",
                            &app.drafts.network_name,
                            false,
                            EditField::NetworkName,
                            app,
                            cx,
                        ))
                        .child(editable_field(
                            "field-net-secret",
                            "网络密码",
                            "输入网络密码",
                            &app.drafts.network_secret,
                            true,
                            EditField::NetworkSecret,
                            app,
                            cx,
                        )),
                )
                .child(editable_field(
                    "field-peers",
                    "节点地址（可选，多个以逗号分隔）",
                    "例如 tcp://public.easytier.top:11010",
                    &app.drafts.peers,
                    false,
                    EditField::Peers,
                    app,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("disconnect-network-btn")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(7.0))
                                .bg(theme::bg_surface())
                                .border_1()
                                .border_color(theme::border())
                                .hover(|s| s.bg(theme::bg_surface_hover()))
                                .text_size(px(12.5))
                                .text_color(theme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.backend.send(BackendCommand::DisconnectEasyTier);
                                    cx.notify();
                                }))
                                .child("断开网络"),
                        )
                        .child(
                            div()
                                .id("save-network-btn")
                                .cursor_pointer()
                                .px(px(14.0))
                                .py(px(6.0))
                                .rounded(px(7.0))
                                .bg(theme::accent())
                                .hover(|s| s.bg(theme::accent_hover()))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_on_accent())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let mut cfg = this.backend.read_snapshot().config;
                                    this.drafts.apply_network_to_config(&mut cfg);
                                    this.backend.send(BackendCommand::SaveConfig(cfg));
                                    cx.notify();
                                }))
                                .child("保存并连接"),
                        ),
                ),
        )
        .child(
            panel()
                .child(panel_title("在线节点"))
                .child(render_peer_table(snap)),
        )
}

fn render_peer_table(snap: &UiSnapshot) -> impl IntoElement {
    if snap.easytier_peers.is_empty() {
        return div()
            .py(px(16.0))
            .text_size(px(12.5))
            .text_color(theme::text_muted())
            .child("暂无在线节点，加入网络后将显示可连接设备。");
    }

    let mut table = div().flex().flex_col().gap(px(4.0)).child(
        div()
            .px(px(10.0))
            .py(px(6.0))
            .flex()
            .items_center()
            .text_size(px(11.5))
            .text_color(theme::text_muted())
            .child(div().flex_1().child("设备名"))
            .child(div().w(px(130.0)).child("虚拟 IP"))
            .child(div().w(px(95.0)).child("传输方式"))
            .child(div().w(px(85.0)).child("延迟"))
            .child(div().w(px(75.0)).child("丢包")),
    );

    let self_id = snap.capabilities.device_id.as_str();
    let self_host = snap.capabilities.hostname.as_str();
    let local_ips: Vec<&str> = snap
        .easytier_peers
        .iter()
        .filter(|p| p.cost.eq_ignore_ascii_case("local"))
        .map(|p| p.ipv4.split('/').next().unwrap_or("").trim())
        .filter(|ip| !ip.is_empty() && *ip != "-")
        .collect();

    for peer in &snap.easytier_peers {
        let is_local = peer.cost.eq_ignore_ascii_case("local");
        let parsed = parse_easytier_hostname(&peer.hostname);
        if !is_local {
            let ip_clean = peer.ipv4.split('/').next().unwrap_or("").trim();
            if !ip_clean.is_empty() && local_ips.contains(&ip_clean) {
                continue;
            }
            if let Some(ref pfx) = parsed.device_id_prefix {
                if device_id_matches_prefix(self_id, pfx) {
                    continue;
                }
            } else if same_normalized_hostname(&parsed.display_name, self_host) {
                continue;
            }
        }
        let (path_label, path_bg, path_fg) = if is_local {
            ("本机", theme::bg_subtle(), theme::text_secondary())
        } else if peer.cost.eq_ignore_ascii_case("p2p") {
            ("直连", theme::green_soft(), theme::green_text())
        } else {
            ("中继", theme::amber_soft(), theme::amber_text())
        };
        let lat = peer
            .lat_ms
            .map(|ms| format!("{ms:.0} ms"))
            .unwrap_or_else(|| "-".to_string());
        let is_mobile = parsed.device_kind == DeviceKind::Mobile;

        table = table.child(
            div()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(7.0))
                .bg(theme::bg_app())
                .border_1()
                .border_color(theme::border())
                .flex()
                .items_center()
                .text_size(px(12.5))
                .text_color(theme::text_secondary())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_primary())
                                .child(parsed.display_name),
                        )
                        .when(is_mobile, |el| {
                            el.child(badge("移动端", theme::bg_subtle(), theme::text_muted()))
                        }),
                )
                .child(div().w(px(130.0)).child(peer.ipv4.clone()))
                .child(
                    div()
                        .w(px(95.0))
                        .flex()
                        .child(badge(path_label, path_bg, path_fg)),
                )
                .child(div().w(px(85.0)).child(lat))
                .child(div().w(px(75.0)).child(peer.loss_rate.clone())),
        );
    }

    table
}

fn mode_btn(
    id: &'static str,
    label: &'static str,
    active: bool,
    target: EasyTierNodeMode,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .cursor_pointer()
        .px(px(10.0))
        .py(px(4.0))
        .rounded(px(5.0))
        .bg(if active {
            theme::bg_surface()
        } else {
            gpui::transparent_black()
        })
        .text_size(px(11.5))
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
            let cfg = this.backend.read_snapshot().config;
            this.drafts.select_node_mode(target, &cfg.easytier);
            cx.notify();
        }))
        .child(label)
}
