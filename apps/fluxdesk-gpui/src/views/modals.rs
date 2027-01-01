use fluxdesk_core::{DeviceSnapshot, RouteKind, TransferDirection, TransferStatus};
use fluxdesk_proto::PowerActionKind;
use gpui::prelude::FluentBuilder;
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{AccessPasswordPrompt, BackendCommand, UiSnapshot};
use crate::components::{badge, editable_field, toggle_pill};
use crate::state::{EditField, StreamPresetModalState};
use crate::theme;

pub fn render_access_password_modal(
    app: &FluxDeskApp,
    prompt: &AccessPasswordPrompt,
    window: &Window,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let device = prompt.device.clone();
    let pending = prompt.pending.clone();
    let hostname = prompt.device.hostname.clone();
    let message = prompt.message.clone();

    let card = div()
        .w(px(380.0))
        .bg(theme::bg_surface())
        .border_1()
        .border_color(theme::border_strong())
        .rounded(px(14.0))
        .p(px(20.0))
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(15.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(format!("访问密码 · {hostname}")),
                )
                .child(
                    div()
                        .id("auth-modal-close")
                        .cursor_pointer()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .text_size(px(12.0))
                        .text_color(theme::text_secondary())
                        .hover(|s| s.bg(theme::bg_surface_hover()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drafts.connect_access_password.clear();
                            this.backend
                                .send(BackendCommand::DismissAccessPasswordPrompt);
                            cx.notify();
                        }))
                        .child("关闭"),
                ),
        )
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme::text_secondary())
                .child(message),
        )
        .child(editable_field(
            "field-connect-access-pw",
            "访问密码",
            "输入受控端访问密码",
            &app.drafts.connect_access_password,
            true,
            EditField::ConnectAccessPassword,
            app,
            window,
            cx,
        ))
        .child(
            div()
                .flex()
                .justify_end()
                .gap(px(8.0))
                .child(
                    div()
                        .id("auth-modal-cancel")
                        .cursor_pointer()
                        .px(px(12.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(theme::bg_subtle())
                        .text_size(px(12.5))
                        .text_color(theme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drafts.connect_access_password.clear();
                            this.backend
                                .send(BackendCommand::DismissAccessPasswordPrompt);
                            cx.notify();
                        }))
                        .child("取消"),
                )
                .child(
                    div()
                        .id("auth-modal-submit")
                        .cursor_pointer()
                        .px(px(14.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(theme::accent())
                        .hover(|s| s.bg(theme::accent_hover()))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text_on_accent())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let pw = this.drafts.connect_access_password.trim().to_string();
                            if pw.is_empty() {
                                return;
                            }
                            this.drafts.connect_access_password.clear();
                            this.backend.send(BackendCommand::SubmitAccessPassword {
                                device: device.clone(),
                                password: pw,
                                pending: pending.clone(),
                            });
                            cx.notify();
                        }))
                        .child("确认"),
                ),
        );

    div()
        .absolute()
        .inset_0()
        .bg(theme::modal_backdrop())
        .flex()
        .items_center()
        .justify_center()
        .child(card)
}

pub fn render_power_modal(
    app: &FluxDeskApp,
    device: &DeviceSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let confirm_action = app.drafts.power_confirm_action;
    let dev_for_exec = device.clone();
    let hostname = device.hostname.clone();

    let mut card = div()
        .w(px(380.0))
        .bg(theme::bg_surface())
        .border_1()
        .border_color(theme::border_strong())
        .rounded(px(14.0))
        .p(px(20.0))
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(15.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(format!("电源控制 · {hostname}")),
                )
                .child(
                    div()
                        .id("power-modal-close")
                        .cursor_pointer()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .text_size(px(12.0))
                        .text_color(theme::text_secondary())
                        .hover(|s| s.bg(theme::bg_surface_hover()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drafts.power_modal_device = None;
                            this.drafts.power_confirm_action = None;
                            cx.notify();
                        }))
                        .child("关闭"),
                ),
        );

    if let Some(action) = confirm_action {
        let is_danger = matches!(action, PowerActionKind::Reboot | PowerActionKind::Shutdown);
        card = card
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(theme::text_secondary())
                    .child(format!(
                        "确认要对「{hostname}」执行{}吗？未保存的工作可能丢失。",
                        action.label()
                    )),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("power-confirm-back")
                            .cursor_pointer()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(theme::bg_subtle())
                            .text_size(px(12.5))
                            .text_color(theme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.drafts.power_confirm_action = None;
                                cx.notify();
                            }))
                            .child("返回"),
                    )
                    .child(
                        div()
                            .id("power-confirm-exec")
                            .cursor_pointer()
                            .px(px(14.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(if is_danger {
                                theme::red_text()
                            } else {
                                theme::accent()
                            })
                            .hover(|s| s.opacity(0.9))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_on_accent())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.backend.send(BackendCommand::SendPowerAction {
                                    device: dev_for_exec.clone(),
                                    action,
                                });
                                this.drafts.power_modal_device = None;
                                this.drafts.power_confirm_action = None;
                                cx.notify();
                            }))
                            .child(format!("确认{}", action.label())),
                    ),
            );
    } else {
        card = card
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme::text_muted())
                    .child("选择要对该设备执行的电源操作："),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(power_option_btn(
                        "power-opt-lock",
                        "锁屏",
                        PowerActionKind::LockScreen,
                        false,
                        cx,
                    ))
                    .child(power_option_btn(
                        "power-opt-reboot",
                        "重启",
                        PowerActionKind::Reboot,
                        true,
                        cx,
                    ))
                    .child(power_option_btn(
                        "power-opt-shutdown",
                        "关机",
                        PowerActionKind::Shutdown,
                        true,
                        cx,
                    )),
            );
    }

    div()
        .absolute()
        .inset_0()
        .bg(theme::modal_backdrop())
        .flex()
        .items_center()
        .justify_center()
        .child(card)
}

fn power_option_btn(
    id: &'static str,
    label: &'static str,
    action: PowerActionKind,
    danger: bool,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_1()
        .h(px(36.0))
        .cursor_pointer()
        .rounded(px(8.0))
        .bg(if danger {
            theme::red_soft()
        } else {
            theme::bg_subtle()
        })
        .border_1()
        .border_color(if danger {
            theme::red_text()
        } else {
            theme::border()
        })
        .hover(|s| s.opacity(0.88))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(13.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if danger {
            theme::red_text()
        } else {
            theme::text_primary()
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            this.drafts.power_confirm_action = Some(action);
            cx.notify();
        }))
        .child(label)
}

pub fn render_transfer_modal(
    app: &FluxDeskApp,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let target_device = app.drafts.transfer_modal_device.clone().or_else(|| {
        snap.devices
            .iter()
            .find(|d| d.route != RouteKind::Offline)
            .cloned()
    });
    let title = match &app.drafts.transfer_modal_device {
        Some(dev) => format!("文件传输 · {}", dev.hostname),
        None => "传输记录".to_string(),
    };
    let clip_enabled = snap.config.stream_defaults.clipboard_sync;

    let mut list_box = div()
        .id("transfer-list-scroll")
        .flex()
        .flex_col()
        .gap(px(8.0))
        .max_h(px(240.0))
        .overflow_y_scroll();
    let visible_records: Vec<_> = snap
        .transfers
        .iter()
        .filter(|rec| match &app.drafts.transfer_modal_device {
            Some(dev) => rec.peer_name == dev.hostname,
            None => true,
        })
        .take(12)
        .collect();

    if visible_records.is_empty() {
        list_box = list_box.child(
            div()
                .py(px(20.0))
                .text_size(px(12.5))
                .text_color(theme::text_muted())
                .flex()
                .justify_center()
                .child("暂无传输记录"),
        );
    } else {
        for (idx, rec) in visible_records.into_iter().enumerate() {
            let pct = if rec.total_bytes > 0 {
                ((rec.transferred_bytes as f32 / rec.total_bytes as f32) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            let dir = match rec.direction {
                TransferDirection::Send => "发送",
                TransferDirection::Receive => "接收",
            };
            let (st_label, st_bg, st_fg) = match rec.status {
                TransferStatus::Verified => ("已完成", theme::green_soft(), theme::green_text()),
                TransferStatus::Failed(_) => ("失败", theme::red_soft(), theme::red_text()),
                TransferStatus::InProgress => ("传输中", theme::accent_soft(), theme::accent()),
            };
            let size_str = format_bytes(rec.total_bytes);

            let mut row = div()
                .p(px(10.0))
                .rounded(px(9.0))
                .bg(theme::bg_app())
                .border_1()
                .border_color(theme::border())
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
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_primary())
                                .child(format!("{dir} · {} ({size_str})", rec.file_name)),
                        )
                        .child(badge(st_label, st_bg, st_fg)),
                );

            if matches!(rec.status, TransferStatus::InProgress) {
                row = row.child(
                    div()
                        .h(px(5.0))
                        .w_full()
                        .rounded(px(99.0))
                        .bg(theme::bg_subtle())
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(pct / 100.0))
                                .bg(theme::accent()),
                        ),
                );
            }
            if let Some(path) = rec.local_path.clone() {
                let can_open_file = rec.direction == TransferDirection::Send
                    || matches!(rec.status, TransferStatus::Verified);
                let mut actions = div().flex().items_center().gap(px(6.0)).flex_shrink_0();
                if can_open_file {
                    let open_path = path.clone();
                    actions = actions.child(
                        div()
                            .id(("modal-transfer-open", idx))
                            .cursor_pointer()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .bg(theme::bg_surface())
                            .border_1()
                            .border_color(theme::border())
                            .hover(|s| s.bg(theme::bg_surface_hover()))
                            .text_size(px(11.0))
                            .text_color(theme::text_primary())
                            .on_click(cx.listener(move |this, _, _, _cx| {
                                this.backend
                                    .send(BackendCommand::OpenTransferFile(open_path.clone()));
                            }))
                            .child("打开文件"),
                    );
                }
                actions = actions.child(
                    div()
                        .id(("modal-transfer-reveal", idx))
                        .cursor_pointer()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .bg(theme::bg_surface())
                        .border_1()
                        .border_color(theme::border())
                        .hover(|s| s.bg(theme::bg_surface_hover()))
                        .text_size(px(11.0))
                        .text_color(theme::text_primary())
                        .on_click(cx.listener(move |this, _, _, _cx| {
                            this.backend
                                .send(BackendCommand::RevealTransferFile(path.clone()));
                        }))
                        .child("打开位置"),
                );
                row = row.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_size(px(11.0))
                                .text_color(theme::text_muted())
                                .child(rec.peer_name.clone()),
                        )
                        .child(actions),
                );
            }
            list_box = list_box.child(row);
        }
    }

    div()
        .id("transfer-modal-backdrop")
        .absolute()
        .inset_0()
        .bg(theme::modal_backdrop())
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.drafts.transfer_history_open = false;
                this.drafts.transfer_modal_device = None;
                cx.notify();
            }),
        )
        .child(
            div()
                .w(px(450.0))
                .bg(theme::bg_surface())
                .border_1()
                .border_color(theme::border_strong())
                .rounded(px(14.0))
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(14.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(15.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text_primary())
                                .child(title),
                        )
                        .child(
                            div()
                                .id("transfer-close-btn")
                                .cursor_pointer()
                                .px(px(9.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .text_size(px(12.0))
                                .text_color(theme::text_secondary())
                                .hover(|s| s.bg(theme::bg_subtle()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.drafts.transfer_history_open = false;
                                    this.drafts.transfer_modal_device = None;
                                    cx.notify();
                                }))
                                .child("关闭"),
                        ),
                )
                .when_some(target_device, |el, dev| {
                    let dev_name = dev.hostname.clone();
                    el.child(
                        div()
                            .id("transfer-pick-file")
                            .cursor_pointer()
                            .py(px(18.0))
                            .px(px(14.0))
                            .rounded(px(10.0))
                            .bg(theme::bg_subtle())
                            .border_1()
                            .border_color(theme::border_strong())
                            .hover(|s| s.border_color(theme::accent()))
                            .flex()
                            .justify_center()
                            .text_size(px(13.0))
                            .text_color(theme::text_secondary())
                            .on_click(cx.listener(move |_this, _, _, cx| {
                                let dev_send = dev.clone();
                                let rx = cx.prompt_for_paths(PathPromptOptions {
                                    files: true,
                                    directories: false,
                                    multiple: true,
                                    prompt: Some("选择要发送的文件".into()),
                                });
                                cx.spawn(async move |this, cx| {
                                    if let Ok(Ok(Some(paths))) = rx.await {
                                        let _ = this.update(cx, |app, cx| {
                                            for path in paths {
                                                app.backend.send(BackendCommand::SendFile {
                                                    device: dev_send.clone(),
                                                    path,
                                                });
                                            }
                                            cx.notify();
                                        });
                                    }
                                })
                                .detach();
                            }))
                            .child(format!("点击选择文件，立即发送至 {dev_name}")),
                    )
                })
                .child(modal_toggle_row(
                    "同步剪切板",
                    "transfer-clip-sync",
                    clip_enabled,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        let next = !clip_enabled;
                        cfg.stream_defaults.clipboard_sync = next;
                        for preset in cfg.device_presets.values_mut() {
                            preset.clipboard_sync = next;
                        }
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(list_box),
        )
}

pub fn render_preset_modal(
    app: &FluxDeskApp,
    modal: &StreamPresetModalState,
    window: &Window,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    // 临时关闭文字锐利增强选项
    // let sharpen = modal.sharpen;
    let clip_sync = modal.clipboard_sync;
    let enable_audio = modal.enable_audio;
    let use_virtual = modal.use_virtual_display;
    let fullscreen = modal.fullscreen;

    div()
        .id("preset-modal-backdrop")
        .absolute()
        .inset_0()
        .bg(theme::modal_backdrop())
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.drafts.preset_modal = None;
                this.blur_inputs(window);
                cx.notify();
            }),
        )
        .child(
            div()
                .w(px(460.0))
                .bg(theme::bg_surface())
                .border_1()
                .border_color(theme::border_strong())
                .rounded(px(14.0))
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(13.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.blur_inputs(window);
                        cx.stop_propagation();
                    }),
                )
                .child(
                    div()
                        .text_size(px(15.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(format!("连接预设 · {}", modal.device.hostname)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(res_quick_btn("res-native", "跟随屏幕", None, None, cx))
                        .child(res_quick_btn("res-4k", "4K", Some(3840), Some(2160), cx))
                        .child(res_quick_btn("res-2k", "2K", Some(2560), Some(1440), cx))
                        .child(res_quick_btn("res-1080p", "1080p", Some(1920), Some(1080), cx)),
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
                            window,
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
                            window,
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(10.0))
                        .child(editable_field(
                            "preset-fps",
                            "帧率 (fps)",
                            "60",
                            &modal.fps,
                            false,
                            EditField::PresetFps,
                            app,
                            window,
                            cx,
                        ))
                        .child(editable_field(
                            "preset-bitrate",
                            "码率 (Kbps)",
                            "25000",
                            &modal.bitrate,
                            false,
                            EditField::PresetBitrate,
                            app,
                            window,
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .pt(px(6.0))
                        .border_t_1()
                        .border_color(theme::border())
                        // 临时关闭文字锐利增强选项
                        // .child(modal_toggle_row(
                        //     "文字锐利增强",
                        //     "preset-sharpen",
                        //     sharpen,
                        //     |this, _, _, cx| {
                        //         if let Some(m) = &mut this.drafts.preset_modal {
                        //             m.sharpen = !m.sharpen;
                        //         }
                        //         cx.notify();
                        //     },
                        //     cx,
                        // ))
                        .child(modal_toggle_row(
                            "同步剪切板",
                            "preset-clip",
                            clip_sync,
                            |this, _, _, cx| {
                                if let Some(m) = &mut this.drafts.preset_modal {
                                    m.clipboard_sync = !m.clipboard_sync;
                                }
                                cx.notify();
                            },
                            cx,
                        ))
                        .child(modal_toggle_row(
                            "传输系统声音",
                            "preset-audio",
                            enable_audio,
                            |this, _, _, cx| {
                                if let Some(m) = &mut this.drafts.preset_modal {
                                    m.enable_audio = !m.enable_audio;
                                }
                                cx.notify();
                            },
                            cx,
                        ))
                        .child(modal_toggle_row(
                            "优先使用虚拟屏",
                            "preset-virtual-disp",
                            use_virtual,
                            |this, _, _, cx| {
                                if let Some(m) = &mut this.drafts.preset_modal {
                                    m.use_virtual_display = !m.use_virtual_display;
                                }
                                cx.notify();
                            },
                            cx,
                        ))
                        .child(modal_toggle_row(
                            "连接后直接全屏",
                            "preset-fullscreen",
                            fullscreen,
                            |this, _, _, cx| {
                                if let Some(m) = &mut this.drafts.preset_modal {
                                    m.fullscreen = !m.fullscreen;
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
                        .pt(px(4.0))
                        .child(
                            div()
                                .id("preset-cancel")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .bg(theme::bg_surface())
                                .border_1()
                                .border_color(theme::border())
                                .text_size(px(12.5))
                                .text_color(theme::text_secondary())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.drafts.preset_modal = None;
                                    this.blur_inputs(window);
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
                                .rounded(px(8.0))
                                .bg(theme::bg_surface())
                                .border_1()
                                .border_color(theme::border_strong())
                                .text_size(px(12.5))
                                .text_color(theme::text_primary())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(m) = this.drafts.preset_modal.take() {
                                        let mut cfg = this.backend.read_snapshot().config;
                                        let preset = m.to_preset(&cfg.stream_defaults);
                                        cfg.device_presets
                                            .insert(m.device.device_id.clone(), preset);
                                        this.backend.send(BackendCommand::SaveConfig(cfg));
                                        this.blur_inputs(window);
                                    }
                                    cx.notify();
                                }))
                                .child("保存"),
                        )
                        .child(
                            div()
                                .id("preset-save-connect")
                                .cursor_pointer()
                                .px(px(14.0))
                                .py(px(6.0))
                                .rounded(px(8.0))
                                .bg(theme::accent())
                                .hover(|s| s.bg(theme::accent_hover()))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_on_accent())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(m) = this.drafts.preset_modal.take() {
                                        let mut cfg = this.backend.read_snapshot().config;
                                        let preset = m.to_preset(&cfg.stream_defaults);
                                        cfg.device_presets
                                            .insert(m.device.device_id.clone(), preset.clone());
                                        this.backend.send(BackendCommand::SaveConfig(cfg));
                                        this.backend.send(BackendCommand::ConnectDevice {
                                            device: m.device,
                                            preset: Some(preset),
                                        });
                                        this.blur_inputs(window);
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
        .px(px(10.0))
        .py(px(4.0))
        .rounded(px(7.0))
        .bg(theme::bg_subtle())
        .border_1()
        .border_color(theme::border())
        .hover(|s| s.bg(theme::bg_surface_hover()))
        .text_size(px(12.0))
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
                .text_size(px(12.5))
                .text_color(theme::text_secondary())
                .child(label),
        )
        .child(toggle_pill(id, enabled, "开启", "关闭", on_toggle, cx))
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
