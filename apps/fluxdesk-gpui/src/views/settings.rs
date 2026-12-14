use fluxdesk_core::TransportMode;
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{BackendCommand, UiSnapshot};
use crate::components::{editable_field, info_row, panel, panel_title, toggle_pill};
use crate::state::EditField;
use crate::theme;

pub fn render_settings(
    app: &FluxDeskApp,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let auto_vdisp = snap.config.host.auto_virtual_display;
    let enable_privacy = snap.config.host.enable_privacy_screen;
    let use_sys_svc = snap.config.host.use_system_service;
    let prefer_direct_hw = snap.config.host.prefer_direct_hw_encoders;
    let active_codec = app.drafts.video_codec.as_str();
    let active_transport = app.drafts.transport_mode;

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            panel()
                .gap(px(12.0))
                .child(panel_title("本机被控与传输配置"))
                .child(
                    div()
                        .flex()
                        .gap(px(12.0))
                        .child(editable_field(
                            "field-device-name",
                            "设备名称 (留空使用系统主机名)",
                            &snap.capabilities.hostname,
                            &app.drafts.device_name,
                            false,
                            EditField::DeviceName,
                            app,
                            cx,
                        ))
                        .child(editable_field(
                            "field-control-port",
                            "控制信道端口 (TLS)",
                            "39800",
                            &app.drafts.control_port,
                            false,
                            EditField::ControlPort,
                            app,
                            cx,
                        ))
                        .child(editable_field(
                            "field-quic-port",
                            "统一 QUIC 媒体端口 (UDP)",
                            "17900",
                            &app.drafts.quic_port,
                            false,
                            EditField::QuicPort,
                            app,
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .py(px(4.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme::text_secondary())
                                .child("串流传输模式"),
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
                                .child(transport_btn(
                                    "tr-auto",
                                    "自动",
                                    active_transport == TransportMode::Auto,
                                    TransportMode::Auto,
                                    cx,
                                ))
                                .child(transport_btn(
                                    "tr-lan",
                                    "局域网直连",
                                    active_transport == TransportMode::LanDirect,
                                    TransportMode::LanDirect,
                                    cx,
                                ))
                                .child(transport_btn(
                                    "tr-et-udp",
                                    "EasyTier UDP",
                                    active_transport == TransportMode::EasyTierUdp,
                                    TransportMode::EasyTierUdp,
                                    cx,
                                )),
                        ),
                )
                .child(host_toggle_row(
                    "toggle-auto-vdisp",
                    "连接时自动创建虚拟屏 (macOS / IddCx)",
                    auto_vdisp,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        cfg.host.auto_virtual_display = !auto_vdisp;
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(host_toggle_row(
                    "toggle-privacy-default",
                    "被控接入时默认开启物理隐私屏",
                    enable_privacy,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        cfg.host.enable_privacy_screen = !enable_privacy;
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(host_toggle_row(
                    "toggle-direct-hw-enc",
                    "优先硬件直连编码 (NVENC / AMF / oneVPL)",
                    prefer_direct_hw,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        cfg.host.prefer_direct_hw_encoders = !prefer_direct_hw;
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(host_toggle_row(
                    "toggle-system-service",
                    "启用系统服务托管 (锁屏 / UAC / SendSAS)",
                    use_sys_svc,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        cfg.host.use_system_service = !use_sys_svc;
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(info_row("设备 ID", &snap.capabilities.device_id))
                .child(info_row(
                    "QUIC 传输端口",
                    &format!("UDP :{}", snap.capabilities.quic_port),
                ))
                .child(info_row(
                    "虚拟屏能力",
                    if snap.capabilities.virtual_display_supported {
                        "支持 (CGVirtualDisplay)"
                    } else {
                        "使用物理显示器"
                    },
                ))
                .child(
                    div().flex().justify_end().child(
                        div()
                            .id("save-host-cfg")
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
                                match this.drafts.apply_host_to_config(&mut cfg) {
                                    Ok(()) => this.backend.send(BackendCommand::SaveConfig(cfg)),
                                    Err(msg) => this.backend.send(BackendCommand::ReportError(msg)),
                                }
                                cx.notify();
                            }))
                            .child("保存本机设置"),
                    ),
                ),
        )
        .child(
            panel()
                .gap(px(12.0))
                .child(panel_title("默认串流参数 (FluxDesk 自研引擎)"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme::text_secondary())
                                .child("视频编码器"),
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
                                .child(codec_btn("codec-auto", "自动", "auto", active_codec, cx))
                                .child(codec_btn("codec-hevc", "HEVC", "HEVC", active_codec, cx))
                                .child(codec_btn("codec-av1", "AV1", "AV1", active_codec, cx))
                                .child(codec_btn("codec-h264", "H.264", "H.264", active_codec, cx)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(12.0))
                        .child(editable_field(
                            "field-fps",
                            "帧率 (FPS)",
                            "60",
                            &app.drafts.fps,
                            false,
                            EditField::Fps,
                            app,
                            cx,
                        ))
                        .child(editable_field(
                            "field-bitrate",
                            "码率 (Kbps)",
                            "25000",
                            &app.drafts.bitrate,
                            false,
                            EditField::Bitrate,
                            app,
                            cx,
                        ))
                        .child(editable_field(
                            "field-pkt",
                            "公网包大小 (防 MTU 分片)",
                            "1200",
                            &app.drafts.packet_size,
                            false,
                            EditField::PacketSize,
                            app,
                            cx,
                        )),
                )
                .child(
                    div().flex().justify_end().child(
                        div()
                            .id("save-stream-preset")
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
                                this.drafts.apply_stream_to_config(&mut cfg);
                                this.backend.send(BackendCommand::SaveConfig(cfg));
                                cx.notify();
                            }))
                            .child("保存串流参数"),
                    ),
                ),
        )
}

fn host_toggle_row(
    id: &'static str,
    label: &'static str,
    active: bool,
    on_toggle: impl Fn(&mut FluxDeskApp, &ClickEvent, &mut Window, &mut Context<FluxDeskApp>) + 'static,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    div()
        .py(px(6.0))
        .border_t_1()
        .border_color(theme::border())
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme::text_secondary())
                .child(label),
        )
        .child(toggle_pill(id, active, "已开启", "已关闭", on_toggle, cx))
}

fn codec_btn(
    id: &'static str,
    label: &'static str,
    value: &'static str,
    current: &str,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let active = current.eq_ignore_ascii_case(value);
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
            this.drafts.video_codec = value.to_string();
            cx.notify();
        }))
        .child(label)
}

fn transport_btn(
    id: &'static str,
    label: &'static str,
    active: bool,
    target: TransportMode,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .cursor_pointer()
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .bg(if active {
            theme::bg_surface_hover()
        } else {
            gpui::transparent_black()
        })
        .text_size(px(11.5))
        .text_color(if active {
            theme::text_primary()
        } else {
            theme::text_secondary()
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            this.drafts.transport_mode = target;
            cx.notify();
        }))
        .child(label)
}
