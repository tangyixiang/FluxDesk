use std::path::PathBuf;

use fluxdesk_core::{TransferDirection, TransferRecord, TransferStatus};
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{BackendCommand, UiSnapshot};
use crate::components::{badge, editable_field, panel, panel_title, toggle_pill};
use crate::state::EditField;
use crate::theme;

pub fn render_transfers(
    app: &FluxDeskApp,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let clip_enabled = snap.config.stream_defaults.clipboard_sync;
    let active_device = if snap.active_streams.is_empty() {
        "暂无活动会话".to_string()
    } else {
        snap.active_streams
            .iter()
            .map(|s| s.hostname.as_str())
            .collect::<Vec<_>>()
            .join("、")
    };

    let selected_device = app
        .drafts
        .selected_transfer_device_id
        .as_deref()
        .and_then(|id| snap.devices.iter().find(|d| d.device_id == id))
        .or_else(|| snap.devices.first())
        .cloned();

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            panel()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(panel_title("双向剪贴板同步"))
                        .child(toggle_pill(
                            "clip-sync-toggle",
                            clip_enabled,
                            "已开启",
                            "已关闭",
                            move |this, _, _, cx| {
                                let mut cfg = this.backend.read_snapshot().config;
                                cfg.stream_defaults.clipboard_sync = !clip_enabled;
                                this.backend.send(BackendCommand::SaveConfig(cfg));
                                cx.notify();
                            },
                            cx,
                        )),
                )
                .child(
                    div()
                        .py(px(6.0))
                        .border_t_1()
                        .border_color(theme::border())
                        .flex()
                        .justify_between()
                        .text_size(px(12.0))
                        .text_color(theme::text_secondary())
                        .child("当前活动会话")
                        .child(active_device.to_string()),
                ),
        )
        .child(
            panel()
                .gap(px(12.0))
                .child(panel_title("文件传输 (加密控制信道 + SHA256)"))
                .child(render_device_selector(app, snap, selected_device.as_ref(), cx))
                .child(
                    div()
                        .flex()
                        .items_end()
                        .gap(px(8.0))
                        .child(editable_field(
                            "field-transfer-path",
                            "本地文件路径",
                            "选择文件或粘贴绝对路径",
                            &app.drafts.transfer_path,
                            false,
                            EditField::TransferPath,
                            app,
                            cx,
                        ))
                        .child(
                            div()
                                .id("pick-file-btn")
                                .cursor_pointer()
                                .px(px(11.0))
                                .py(px(7.0))
                                .rounded(px(6.0))
                                .bg(theme::bg_app())
                                .border_1()
                                .border_color(theme::border())
                                .hover(|s| s.bg(theme::bg_surface_hover()))
                                .text_size(px(12.0))
                                .text_color(theme::text_primary())
                                .flex_shrink_0()
                                .on_click(cx.listener(|_this, _, _, cx| {
                                    let rx = cx.prompt_for_paths(PathPromptOptions {
                                        files: true,
                                        directories: false,
                                        multiple: false,
                                        prompt: Some("选择要发送的文件".into()),
                                    });
                                    cx.spawn(async move |this, cx| {
                                        if let Ok(Ok(Some(paths))) = rx.await {
                                            if let Some(first) = paths.into_iter().next() {
                                                let _ = this.update(cx, |app, cx| {
                                                    app.drafts.transfer_path =
                                                        first.to_string_lossy().into_owned();
                                                    cx.notify();
                                                });
                                            }
                                        }
                                    })
                                    .detach();
                                }))
                                .child("选择文件"),
                        )
                        .child({
                            let target = selected_device.clone();
                            let can_send =
                                target.is_some() && !app.drafts.transfer_path.trim().is_empty();
                            div()
                                .id("send-file-btn")
                                .cursor_pointer()
                                .px(px(12.0))
                                .py(px(7.0))
                                .rounded(px(6.0))
                                .bg(if can_send {
                                    theme::accent()
                                } else {
                                    theme::border_strong()
                                })
                                .text_size(px(12.0))
                                .text_color(theme::text_primary())
                                .flex_shrink_0()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let Some(dev) = target.clone() else {
                                        return;
                                    };
                                    let raw = this.drafts.transfer_path.trim();
                                    if raw.is_empty() {
                                        return;
                                    }
                                    this.backend.send(BackendCommand::SendFile {
                                        device: dev,
                                        path: PathBuf::from(raw),
                                    });
                                    cx.notify();
                                }))
                                .child("发送文件")
                        }),
                )
                .child(render_transfer_list(&snap.transfers, cx)),
        )
}

fn render_device_selector(
    _app: &FluxDeskApp,
    snap: &UiSnapshot,
    selected: Option<&fluxdesk_core::DeviceSnapshot>,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    if snap.devices.is_empty() {
        return div()
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            .child("暂无在线目标设备。接入同一局域网或 EasyTier 网络后可直接发送文件。");
    }

    let selected_id = selected.map(|d| d.device_id.as_str());
    let mut row = div().flex().items_center().flex_wrap().gap(px(6.0)).child(
        div()
            .text_size(px(12.0))
            .text_color(theme::text_secondary())
            .mr(px(4.0))
            .child("目标设备"),
    );

    for (idx, dev) in snap.devices.iter().enumerate() {
        let is_selected = selected_id == Some(dev.device_id.as_str());
        let dev_id = dev.device_id.clone();
        row = row.child(
            div()
                .id(("transfer-target", idx))
                .cursor_pointer()
                .px(px(9.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(if is_selected {
                    theme::accent_soft()
                } else {
                    theme::bg_input()
                })
                .border_1()
                .border_color(if is_selected {
                    theme::accent()
                } else {
                    theme::border()
                })
                .text_size(px(12.0))
                .text_color(if is_selected {
                    theme::text_primary()
                } else {
                    theme::text_secondary()
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.drafts.selected_transfer_device_id = Some(dev_id.clone());
                    cx.notify();
                }))
                .child(dev.hostname.clone()),
        );
    }
    row
}

fn render_transfer_list(
    records: &[TransferRecord],
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    if records.is_empty() {
        return div()
            .pt(px(6.0))
            .border_t_1()
            .border_color(theme::border())
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            .child("暂无传输记录。接收的文件保存在应用数据目录的 transfers 文件夹。");
    }

    let mut list = div()
        .pt(px(6.0))
        .border_t_1()
        .border_color(theme::border())
        .flex()
        .flex_col()
        .gap(px(8.0));

    for (idx, rec) in records.iter().enumerate() {
        let pct = if rec.total_bytes > 0 {
            ((rec.transferred_bytes * 100) / rec.total_bytes).min(100)
        } else {
            0
        };
        let dir_label = match rec.direction {
            TransferDirection::Send => "发送",
            TransferDirection::Receive => "接收",
        };
        let (status_label, status_bg, status_fg) = match &rec.status {
            TransferStatus::InProgress => (
                format!("{pct}%"),
                theme::accent_soft(),
                theme::accent(),
            ),
            TransferStatus::Verified => (
                "SHA256 已校验".to_string(),
                theme::green_soft(),
                theme::green_text(),
            ),
            TransferStatus::Failed(reason) => (
                format!("失败: {reason}"),
                theme::red_soft(),
                theme::red_text(),
            ),
        };

        let mut right_actions = div().flex().items_center().gap(px(6.0)).flex_shrink_0();
        if let Some(path) = rec.local_path.clone() {
            let can_open_file = rec.direction == TransferDirection::Send
                || matches!(rec.status, TransferStatus::Verified);
            if can_open_file {
                let open_path = path.clone();
                right_actions = right_actions.child(
                    div()
                        .id(("transfer-open-file", idx))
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
            right_actions = right_actions.child(
                div()
                    .id(("transfer-reveal-file", idx))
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
        }
        right_actions = right_actions.child(badge(status_label, status_bg, status_fg));

        list = list.child(
            div()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(6.0))
                .bg(theme::bg_input())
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
                                .text_size(px(12.0))
                                .text_color(theme::text_primary())
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(format!(
                                    "[{dir_label}] {} · {} ({} KB)",
                                    rec.file_name,
                                    rec.peer_name,
                                    rec.total_bytes.div_ceil(1024)
                                )),
                        )
                        .child(right_actions),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(4.0))
                        .rounded(px(99.0))
                        .bg(theme::bg_surface())
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative((pct as f32 / 100.0).max(0.02)))
                                .bg(match rec.status {
                                    TransferStatus::Verified => theme::green(),
                                    TransferStatus::Failed(_) => theme::red_text(),
                                    TransferStatus::InProgress => theme::accent(),
                                }),
                        ),
                ),
        );
    }
    list
}
