use fluxdesk_core::EasyTierNodeMode;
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
                                .child(panel_title("EasyTier 组网配置 (--no-tun)"))
                                .child(badge(
                                    if snap.easytier_running {
                                        "运行中"
                                    } else {
                                        "未连接"
                                    },
                                    if snap.easytier_running {
                                        theme::green_soft()
                                    } else {
                                        theme::bg_input()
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
                                .rounded(px(6.0))
                                .bg(theme::bg_input())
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
                            "网络密钥",
                            "输入共享网络密钥",
                            &app.drafts.network_secret,
                            true,
                            EditField::NetworkSecret,
                            app,
                            cx,
                        )),
                )
                .child(editable_field(
                    "field-peers",
                    "节点地址 (多个以逗号分隔)",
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
                                .rounded(px(6.0))
                                .bg(theme::bg_app())
                                .border_1()
                                .border_color(theme::border())
                                .hover(|s| s.bg(theme::bg_surface_hover()))
                                .text_size(px(12.5))
                                .text_color(theme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.backend.send(BackendCommand::DisconnectEasyTier);
                                    cx.notify();
                                }))
                                .child("断开"),
                        )
                        .child(
                            div()
                                .id("save-network-btn")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(theme::accent())
                                .hover(|s| s.bg(theme::accent_hover()))
                                .text_size(px(12.5))
                                .text_color(theme::text_primary())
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
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(panel_title("EasyTier 节点遥测 (RPC 实时数据)"))
                        .child(badge(
                            format!("RPC :{}", snap.config.easytier.rpc_portal_port),
                            theme::bg_input(),
                            theme::text_secondary(),
                        )),
                )
                .child(render_peer_table(snap)),
        )
}

fn render_peer_table(snap: &UiSnapshot) -> impl IntoElement {
    if snap.easytier_peers.is_empty() {
        return div()
            .py(px(16.0))
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            .child("暂无 EasyTier 节点遥测。保存配置连接网络后将实时显示路径、延迟、丢包与收发流量。");
    }

    let mut table = div().flex().flex_col().gap(px(4.0)).child(
        div()
            .px(px(10.0))
            .py(px(5.0))
            .flex()
            .items_center()
            .text_size(px(11.0))
            .text_color(theme::text_muted())
            .child(div().w(px(170.0)).child("主机名"))
            .child(div().w(px(120.0)).child("虚拟 IP"))
            .child(div().w(px(90.0)).child("路径"))
            .child(div().w(px(85.0)).child("延迟"))
            .child(div().w(px(75.0)).child("丢包"))
            .child(div().flex_1().child("收 / 发")),
    );

    for peer in &snap.easytier_peers {
        let (path_bg, path_fg) = if peer.cost.eq_ignore_ascii_case("local") {
            (theme::bg_surface_hover(), theme::text_secondary())
        } else if peer.cost.eq_ignore_ascii_case("p2p") {
            (theme::accent_soft(), theme::accent())
        } else {
            (theme::amber_soft(), theme::amber_text())
        };
        let lat = peer
            .lat_ms
            .map(|ms| format!("{ms:.1} ms"))
            .unwrap_or_else(|| "-".to_string());
        let traffic = format!("{} / {}", peer.rx_bytes, peer.tx_bytes);

        table = table.child(
            div()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(6.0))
                .bg(theme::bg_input())
                .flex()
                .items_center()
                .text_size(px(12.0))
                .text_color(theme::text_secondary())
                .child(
                    div()
                        .w(px(170.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(theme::text_primary())
                        .child(peer.hostname.clone()),
                )
                .child(div().w(px(120.0)).child(peer.ipv4.clone()))
                .child(
                    div()
                        .w(px(90.0))
                        .flex()
                        .child(badge(peer.cost.clone(), path_bg, path_fg)),
                )
                .child(div().w(px(85.0)).child(lat))
                .child(div().w(px(75.0)).child(peer.loss_rate.clone()))
                .child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(traffic),
                ),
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
        .rounded(px(4.0))
        .bg(if active {
            theme::bg_surface_hover()
        } else {
            gpui::transparent_black()
        })
        .text_size(px(12.0))
        .text_color(if active {
            theme::text_primary()
        } else {
            theme::text_secondary()
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            let saved_et = this.backend.read_snapshot().config.easytier;
            this.drafts.select_node_mode(target, &saved_et);
            cx.notify();
        }))
        .child(label)
}
