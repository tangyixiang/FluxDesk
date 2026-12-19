use fluxdesk_platform::PermissionState;
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{BackendCommand, UiSnapshot};
use crate::components::{badge, info_row, panel, panel_title};
use crate::theme;

pub fn render_runtime(
    _app: &FluxDeskApp,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let versions = &snap.capabilities.versions;
    let perms = &snap.permissions;
    let et_ready = versions.easytier.is_some();

    let codec_list = if snap.capabilities.media.encoders.is_empty() {
        "尚未探测".to_string()
    } else {
        snap.capabilities
            .media
            .encoders
            .iter()
            .map(|c| {
                let tag = if c.supports_yuv444 { " 4:4:4" } else { "" };
                format!("{:?}({:?}{tag})", c.codec, c.backend)
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let gpu_adapter = snap
        .capabilities
        .media
        .gpu_adapter
        .as_deref()
        .unwrap_or("未检测到独立 GPU");
    let diag_text = if snap.capabilities.media.probe_diagnostics.is_empty() {
        None
    } else {
        Some(snap.capabilities.media.probe_diagnostics.join(" | "))
    };

    let mut engine_panel = panel()
        .child(panel_title("引擎与随包组件状态"))
        .child(info_row(
            "FluxDesk 自研流媒体引擎",
            &format!("v{} (内置原生)", versions.fluxdesk),
        ))
        .child(info_row("图形适配器", gpu_adapter))
        .child(info_row("可用编码能力", &codec_list));
    if let Some(diag) = diag_text {
        engine_panel = engine_panel.child(info_row("硬件编码诊断", &diag));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            engine_panel
                .child(
                    div()
                        .py(px(8.0))
                        .border_t_1()
                        .border_color(theme::border())
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .text_color(theme::text_primary())
                                        .child("EasyTier (--no-tun Sidecar)"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme::text_muted())
                                        .child(
                                            versions
                                                .easytier
                                                .as_deref()
                                                .unwrap_or("未检测到随包二进制 (runtime/easytier)")
                                                .to_string(),
                                        ),
                                ),
                        )
                        .child(badge(
                            if et_ready { "已就绪" } else { "未检测到" },
                            if et_ready {
                                theme::green_soft()
                            } else {
                                theme::red_soft()
                            },
                            if et_ready {
                                theme::green_text()
                            } else {
                                theme::red_text()
                            },
                        )),
                ),
        )
        .child(
            panel()
                .child(panel_title("系统权限检测"))
                .child(perm_row(
                    "perm-screen",
                    "屏幕录制与系统音频",
                    perms.screen_recording,
                    "screen_recording",
                    cx,
                ))
                .child(perm_row(
                    "perm-ax",
                    "辅助功能 (键鼠控制)",
                    perms.accessibility,
                    "accessibility",
                    cx,
                )),
        )
}

fn perm_row(
    id: &'static str,
    label: &'static str,
    state: PermissionState,
    pane: &'static str,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let (badge_text, badge_bg, badge_fg) = match state {
        PermissionState::Granted => ("已授权", theme::green_soft(), theme::green_text()),
        PermissionState::Missing => ("未授权", theme::red_soft(), theme::red_text()),
        PermissionState::NotRequired => ("无需额外授权", theme::bg_input(), theme::text_muted()),
    };

    let mut right = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(badge(badge_text, badge_bg, badge_fg));

    if matches!(state, PermissionState::Missing) {
        right = right.child(
            div()
                .id(id)
                .cursor_pointer()
                .px(px(9.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(theme::bg_app())
                .border_1()
                .border_color(theme::border())
                .hover(|s| s.bg(theme::bg_surface_hover()))
                .text_size(px(11.5))
                .text_color(theme::text_primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.backend
                        .send(BackendCommand::OpenPermission(pane.to_string()));
                    cx.notify();
                }))
                .child("打开系统设置"),
        );
    }

    div()
        .py(px(7.0))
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
        .child(right)
}
