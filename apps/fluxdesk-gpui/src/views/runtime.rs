use fluxdesk_core::runtime::RuntimeKind;
use fluxdesk_platform::PermissionState;
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{BackendCommand, UiSnapshot};
use crate::components::{badge, editable_field, panel, panel_title, toggle_pill};
use crate::state::EditField;
use crate::theme;

pub fn render_runtime(
    app: &FluxDeskApp,
    snap: &UiSnapshot,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let versions = &snap.capabilities.versions;
    let perms = &snap.permissions;
    let auto_check = snap.config.updates.auto_check_enabled;

    let mut root = div().flex().flex_col().gap(px(14.0));

    if let Some(prog) = &snap.download_progress {
        let pct = prog
            .total_bytes
            .filter(|t| *t > 0)
            .map(|t| (prog.downloaded_bytes * 100 / t).min(100))
            .unwrap_or(0);
        let pct_f = pct as f32 / 100.0;
        let total_label = prog
            .total_bytes
            .map(|t| format!("{} / {} KB", prog.downloaded_bytes / 1024, t / 1024))
            .unwrap_or_else(|| format!("{} KB", prog.downloaded_bytes / 1024));

        root = root.child(
            div()
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(8.0))
                .bg(theme::accent_soft())
                .border_1()
                .border_color(theme::accent())
                .flex()
                .flex_col()
                .gap(px(7.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(12.0))
                        .text_color(theme::text_primary())
                        .child(format!("正在下载 {:?} ({} 源)", prog.kind, prog.source))
                        .child(format!("{pct}% · {total_label}")),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(6.0))
                        .rounded(px(99.0))
                        .bg(theme::bg_input())
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(pct_f.max(0.02)))
                                .bg(theme::accent()),
                        ),
                ),
        );
    }

    root = root.child(
        panel()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(panel_title("托管运行时"))
                    .child(
                        div()
                            .id("check-all-updates")
                            .cursor_pointer()
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(theme::bg_app())
                            .border_1()
                            .border_color(theme::border())
                            .hover(|s| s.bg(theme::bg_surface_hover()))
                            .text_size(px(12.0))
                            .text_color(theme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.backend.send(BackendCommand::CheckAllUpdates);
                                cx.notify();
                            }))
                            .child("立即检查更新"),
                    ),
            )
            .child(runtime_row(
                "rt-et",
                "EasyTier",
                versions.easytier.as_deref(),
                RuntimeKind::EasyTier,
                cx,
            ))
            .child(runtime_row(
                "rt-ss",
                "Sunshine",
                versions.sunshine.as_deref(),
                RuntimeKind::Sunshine,
                cx,
            ))
            .child(runtime_row(
                "rt-ml",
                "Moonlight",
                versions.moonlight.as_deref(),
                RuntimeKind::Moonlight,
                cx,
            )),
    );

    root = root.child(
        panel()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(panel_title("下载源与每周自动更新"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::text_muted())
                                    .child(format!(
                                        "每 {} 天检查",
                                        snap.config.updates.check_interval_days
                                    )),
                            )
                            .child(toggle_pill(
                                "weekly-update-toggle",
                                auto_check,
                                "自动检查",
                                "已关闭",
                                move |this, _, _, cx| {
                                    let mut cfg = this.backend.read_snapshot().config;
                                    cfg.updates.auto_check_enabled = !auto_check;
                                    this.backend.send(BackendCommand::SaveConfig(cfg));
                                    cx.notify();
                                },
                                cx,
                            )),
                    ),
            )
            .child(editable_field(
                "field-mirror",
                "第二镜像代理前缀 (默认 GitHub，失败自动切换)",
                "例如 https://gh-proxy.com/",
                &app.drafts.mirror_proxy,
                false,
                EditField::MirrorProxy,
                app,
                cx,
            ))
            .child(
                div().flex().justify_end().child(
                    div()
                        .id("save-mirror-btn")
                        .cursor_pointer()
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(theme::accent())
                        .hover(|s| s.bg(theme::accent_hover()))
                        .text_size(px(12.0))
                        .text_color(theme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            let mut cfg = this.backend.read_snapshot().config;
                            this.drafts.apply_mirror_to_config(&mut cfg);
                            this.backend.send(BackendCommand::SaveConfig(cfg));
                            cx.notify();
                        }))
                        .child("保存下载源"),
                ),
            ),
    );

    root.child(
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

fn runtime_row(
    id: &'static str,
    name: &'static str,
    version: Option<&str>,
    kind: RuntimeKind,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let installed = version.is_some();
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
                        .child(name),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::text_muted())
                        .child(version.unwrap_or("未安装").to_string()),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(badge(
                    if installed { "已就绪" } else { "未安装" },
                    if installed {
                        theme::green_soft()
                    } else {
                        theme::red_soft()
                    },
                    if installed {
                        theme::green_text()
                    } else {
                        theme::red_text()
                    },
                ))
                .child(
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
                            this.backend.send(BackendCommand::InstallRuntime(kind));
                            cx.notify();
                        }))
                        .child(if installed { "更新" } else { "下载安装" }),
                )
                .child(
                    div()
                        .id((id, 1usize))
                        .cursor_pointer()
                        .px(px(9.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .bg(theme::bg_app())
                        .border_1()
                        .border_color(theme::border())
                        .hover(|s| s.bg(theme::bg_surface_hover()))
                        .text_size(px(11.5))
                        .text_color(theme::text_secondary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.backend.send(BackendCommand::RollbackRuntime(kind));
                            cx.notify();
                        }))
                        .child("回滚"),
                ),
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
