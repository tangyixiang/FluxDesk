use fluxdesk_core::PendingPairRequest;
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::BackendCommand;
use crate::components::{editable_field, toggle_pill};
use crate::state::{EditField, StreamPresetModalState};
use crate::theme;

pub fn render_pair_modal(
    req: &PendingPairRequest,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let req_id_approve = req.request_id.clone();
    let req_id_deny = req.request_id.clone();

    div()
        .absolute()
        .inset_0()
        .bg(rgba(0x07090db8))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(400.0))
                .bg(theme::bg_surface())
                .border_1()
                .border_color(theme::border_strong())
                .rounded(px(10.0))
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child("配对授权请求"),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::text_secondary())
                        .child(format!(
                            "设备 {} 请求与本机配对，允许后将自动向本机 Sunshine 提交 PIN。",
                            req.controller_name
                        )),
                )
                .child(
                    div()
                        .py(px(12.0))
                        .rounded(px(8.0))
                        .bg(theme::bg_input())
                        .border_1()
                        .border_color(theme::border())
                        .flex()
                        .justify_center()
                        .text_size(px(26.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(req.pin.clone()),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("deny-pair")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(theme::bg_app())
                                .border_1()
                                .border_color(theme::border())
                                .text_size(px(12.5))
                                .text_color(theme::text_secondary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.backend.send(BackendCommand::RespondPair {
                                        request_id: req_id_deny.clone(),
                                        approved: false,
                                    });
                                    cx.notify();
                                }))
                                .child("拒绝"),
                        )
                        .child(
                            div()
                                .id("approve-pair")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(theme::accent())
                                .text_size(px(12.5))
                                .text_color(theme::text_primary())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.backend.send(BackendCommand::RespondPair {
                                        request_id: req_id_approve.clone(),
                                        approved: true,
                                    });
                                    cx.notify();
                                }))
                                .child("允许配对"),
                        ),
                ),
        )
}

pub fn render_preset_modal(
    app: &FluxDeskApp,
    modal: &StreamPresetModalState,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let yuv444 = modal.yuv444;
    let hdr = modal.hdr;
    let abs_mouse = modal.absolute_mouse;
    let clip_sync = modal.clipboard_sync;

    div()
        .absolute()
        .inset_0()
        .bg(rgba(0x07090db8))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(470.0))
                .bg(theme::bg_surface())
                .border_1()
                .border_color(theme::border_strong())
                .rounded(px(10.0))
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(format!("串流预设 · {}", modal.device.hostname)),
                )
                // Quick resolution presets
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(res_quick_btn("res-native", "跟随远程", None, None, cx))
                        .child(res_quick_btn("res-1080p", "1080p", Some(1920), Some(1080), cx))
                        .child(res_quick_btn("res-1440p", "1440p", Some(2560), Some(1440), cx))
                        .child(res_quick_btn("res-4k", "4K", Some(3840), Some(2160), cx)),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(10.0))
                        .child(editable_field(
                            "preset-width",
                            "宽度 (px)",
                            "自动",
                            &modal.width,
                            false,
                            EditField::PresetWidth,
                            app,
                            cx,
                        ))
                        .child(editable_field(
                            "preset-height",
                            "高度 (px)",
                            "自动",
                            &modal.height,
                            false,
                            EditField::PresetHeight,
                            app,
                            cx,
                        ))
                        .child(editable_field(
                            "preset-fps",
                            "帧率 (FPS)",
                            "60",
                            &modal.fps,
                            false,
                            EditField::PresetFps,
                            app,
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(10.0))
                        .child(editable_field(
                            "preset-bitrate",
                            "码率 (Kbps)",
                            "25000",
                            &modal.bitrate,
                            false,
                            EditField::PresetBitrate,
                            app,
                            cx,
                        ))
                        .child(editable_field(
                            "preset-pkt",
                            "公网包大小",
                            "1200",
                            &modal.packet_size,
                            false,
                            EditField::PresetPacketSize,
                            app,
                            cx,
                        )),
                )
                // Toggles
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .border_t_1()
                        .border_color(theme::border())
                        .child(modal_toggle_row(
                            "YUV 4:4:4 文字锐利模式",
                            "preset-yuv444",
                            yuv444,
                            |this, _, _, cx| {
                                if let Some(m) = &mut this.drafts.preset_modal {
                                    m.yuv444 = !m.yuv444;
                                }
                                cx.notify();
                            },
                            cx,
                        ))
                        .child(modal_toggle_row(
                            "绝对坐标鼠标 (办公推荐)",
                            "preset-absmouse",
                            abs_mouse,
                            |this, _, _, cx| {
                                if let Some(m) = &mut this.drafts.preset_modal {
                                    m.absolute_mouse = !m.absolute_mouse;
                                }
                                cx.notify();
                            },
                            cx,
                        ))
                        .child(modal_toggle_row(
                            "HDR 输出",
                            "preset-hdr",
                            hdr,
                            |this, _, _, cx| {
                                if let Some(m) = &mut this.drafts.preset_modal {
                                    m.hdr = !m.hdr;
                                }
                                cx.notify();
                            },
                            cx,
                        ))
                        .child(modal_toggle_row(
                            "双向剪贴板同步",
                            "preset-clip",
                            clip_sync,
                            |this, _, _, cx| {
                                if let Some(m) = &mut this.drafts.preset_modal {
                                    m.clipboard_sync = !m.clipboard_sync;
                                }
                                cx.notify();
                            },
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(6.0))
                        .child(
                            div()
                                .id("preset-cancel")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(theme::bg_app())
                                .border_1()
                                .border_color(theme::border())
                                .text_size(px(12.5))
                                .text_color(theme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.drafts.preset_modal = None;
                                    this.drafts.blur();
                                    cx.notify();
                                }))
                                .child("取消"),
                        )
                        .child(
                            div()
                                .id("preset-save")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(theme::bg_app())
                                .border_1()
                                .border_color(theme::border_strong())
                                .text_size(px(12.5))
                                .text_color(theme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(m) = this.drafts.preset_modal.take() {
                                        let mut cfg = this.backend.read_snapshot().config;
                                        let preset = m.to_preset(&cfg.stream_defaults);
                                        cfg.device_presets
                                            .insert(m.device.device_id.clone(), preset);
                                        this.backend.send(BackendCommand::SaveConfig(cfg));
                                        this.drafts.blur();
                                    }
                                    cx.notify();
                                }))
                                .child("仅保存"),
                        )
                        .child(
                            div()
                                .id("preset-save-connect")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(theme::accent())
                                .hover(|s| s.bg(theme::accent_hover()))
                                .text_size(px(12.5))
                                .text_color(theme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(m) = this.drafts.preset_modal.take() {
                                        let mut cfg = this.backend.read_snapshot().config;
                                        let preset = m.to_preset(&cfg.stream_defaults);
                                        cfg.device_presets
                                            .insert(m.device.device_id.clone(), preset.clone());
                                        this.backend.send(BackendCommand::SaveConfig(cfg));
                                        this.backend.send(BackendCommand::ConnectDevice {
                                            device: m.device,
                                            app: "Desktop".to_string(),
                                            preset: Some(preset),
                                        });
                                        this.drafts.blur();
                                    }
                                    cx.notify();
                                }))
                                .child("保存并连接"),
                        ),
                ),
        )
}

fn res_quick_btn(
    id: &'static str,
    label: &'static str,
    width: Option<u32>,
    height: Option<u32>,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .cursor_pointer()
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(5.0))
        .bg(theme::bg_input())
        .border_1()
        .border_color(theme::border())
        .hover(|s| s.bg(theme::bg_surface_hover()))
        .text_size(px(11.5))
        .text_color(theme::text_secondary())
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(m) = &mut this.drafts.preset_modal {
                m.width = width.map(|v| v.to_string()).unwrap_or_default();
                m.height = height.map(|v| v.to_string()).unwrap_or_default();
            }
            cx.notify();
        }))
        .child(label)
}

fn modal_toggle_row(
    label: &'static str,
    id: &'static str,
    enabled: bool,
    on_toggle: impl Fn(&mut FluxDeskApp, &ClickEvent, &mut Window, &mut Context<FluxDeskApp>) + 'static,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme::text_secondary())
                .child(label),
        )
        .child(toggle_pill(id, enabled, "开启", "关闭", on_toggle, cx))
}
