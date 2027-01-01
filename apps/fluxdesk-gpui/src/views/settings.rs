use fluxdesk_core::{ThemeMode, TransportMode};
use fluxdesk_platform::PermissionState;
use gpui::prelude::FluentBuilder;
use gpui::*;

use crate::app::FluxDeskApp;
use crate::backend::{BackendCommand, UiSnapshot};
use crate::components::{badge, editable_field, panel, panel_title, toggle_pill};
use crate::state::EditField;
use crate::theme;

pub fn render_settings(
    app: &FluxDeskApp,
    snap: &UiSnapshot,
    window: &Window,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let theme_mode = snap.config.theme_mode;
    let host_enabled = snap.config.host.enabled;
    let autostart_enabled = snap.autostart_enabled;
    let auto_vdisp = snap.config.host.auto_virtual_display;
    let enable_privacy = snap.config.host.enable_privacy_screen;
    let require_auth_on_lan = snap.config.host.require_auth_on_lan;
    let has_access_password = snap.config.host.has_access_password();
    let trusted_device_ids = snap.config.host.trusted_device_ids.clone();
    let compat_mode = snap.config.host.compat_mode;
    // 临时关闭文字锐利增强选项
    // let sharpen = snap.config.stream_defaults.sharpen;
    let clip_sync = snap.config.stream_defaults.clipboard_sync;
    let enable_audio = snap.config.stream_defaults.enable_audio;
    let active_codec = app.drafts.video_codec.as_str();
    let active_transport = app.drafts.transport_mode;

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        // Appearance
        .child(
            panel()
                .gap(px(10.0))
                .child(panel_title("外观"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(theme::text_secondary())
                                .child("界面主题"),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(2.0))
                                .p(px(2.0))
                                .rounded(px(8.0))
                                .bg(theme::bg_subtle())
                                .border_1()
                                .border_color(theme::border())
                                .child(theme_btn(
                                    "theme-light",
                                    "浅色",
                                    theme_mode == ThemeMode::Light,
                                    ThemeMode::Light,
                                    cx,
                                ))
                                .child(theme_btn(
                                    "theme-dark",
                                    "深色",
                                    theme_mode == ThemeMode::Dark,
                                    ThemeMode::Dark,
                                    cx,
                                ))
                                .child(theme_btn(
                                    "theme-sys",
                                    "跟随系统",
                                    theme_mode == ThemeMode::System,
                                    ThemeMode::System,
                                    cx,
                                )),
                        ),
                ),
        )
        // Host & Desktop
        .child(
            panel()
                .gap(px(12.0))
                .child(panel_title("被控与桌面"))
                .child(
                    div()
                        .flex()
                        .gap(px(12.0))
                        .child(editable_field(
                            "field-device-name",
                            "本机名称",
                            &snap.capabilities.hostname,
                            &app.drafts.device_name,
                            false,
                            EditField::DeviceName,
                            app,
                            window,
                            cx,
                        ))
                        .child(editable_field(
                            "field-service-port",
                            "连接端口",
                            "17900",
                            &app.drafts.service_port,
                            false,
                            EditField::ServicePort,
                            app,
                            window,
                            cx,
                        )),
                )
                .child(host_toggle_row(
                    "toggle-host-allow",
                    "允许其他设备控制本机",
                    host_enabled,
                    move |this, _, _, cx| {
                        this.backend.send(BackendCommand::ToggleHost(!host_enabled));
                        cx.notify();
                    },
                    cx,
                ))
                .child(host_toggle_row(
                    "toggle-autostart",
                    "开机自启动",
                    autostart_enabled,
                    move |this, _, _, cx| {
                        this.backend
                            .send(BackendCommand::ToggleAutostart(!autostart_enabled));
                        cx.notify();
                    },
                    cx,
                ))
                .child(host_toggle_row(
                    "toggle-auto-vdisp",
                    "无显示器时自动启用虚拟屏",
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
                    "被控时默认开启隐私屏",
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
                    "toggle-lan-auth",
                    "局域网连接需要鉴权",
                    require_auth_on_lan,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        cfg.host.require_auth_on_lan = !require_auth_on_lan;
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(
                    div()
                        .pt(px(4.0))
                        .border_t_1()
                        .border_color(theme::border())
                        .flex()
                        .items_end()
                        .gap(px(8.0))
                        .child(editable_field(
                            "field-host-access-pw",
                            "访问密码",
                            if has_access_password {
                                "已设置（留空保持不变）"
                            } else {
                                "未设置（输入新密码后点击保存）"
                            },
                            &app.drafts.host_access_password,
                            true,
                            EditField::HostAccessPassword,
                            app,
                            window,
                            cx,
                        ))
                        .when(has_access_password, |el| {
                            el.child(
                                div()
                                    .id("clear-host-access-pw-btn")
                                    .cursor_pointer()
                                    .h(px(34.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .bg(theme::bg_surface())
                                    .border_1()
                                    .border_color(theme::border())
                                    .hover(|s| s.bg(theme::bg_surface_hover()))
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.0))
                                    .text_color(theme::text_secondary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let mut cfg = this.backend.read_snapshot().config;
                                        cfg.host.clear_access_password();
                                        this.drafts.host_access_password.clear();
                                        this.backend.send(BackendCommand::SaveConfig(cfg));
                                        cx.notify();
                                    }))
                                    .child("清除密码"),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .items_end()
                                .gap(px(8.0))
                                .child(editable_field(
                                    "field-trusted-dev-id",
                                    "受信任设备白名单",
                                    "输入对端设备 ID 后添加",
                                    &app.drafts.trusted_device_id,
                                    false,
                                    EditField::TrustedDeviceId,
                                    app,
                                    window,
                                    cx,
                                ))
                                .child(
                                    div()
                                        .id("add-trusted-dev-btn")
                                        .cursor_pointer()
                                        .h(px(34.0))
                                        .px(px(12.0))
                                        .rounded(px(7.0))
                                        .bg(theme::bg_surface())
                                        .border_1()
                                        .border_color(theme::border())
                                        .hover(|s| s.bg(theme::bg_surface_hover()))
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::text_primary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let dev_id =
                                                this.drafts.trusted_device_id.trim().to_string();
                                            if dev_id.is_empty() {
                                                return;
                                            }
                                            let mut cfg = this.backend.read_snapshot().config;
                                            if cfg.host.add_trusted_device(&dev_id) {
                                                this.drafts.trusted_device_id.clear();
                                                this.backend.send(BackendCommand::SaveConfig(cfg));
                                            }
                                            cx.notify();
                                        }))
                                        .child("添加"),
                                ),
                        )
                        .when(!trusted_device_ids.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(6.0))
                                    .children(trusted_device_ids.into_iter().enumerate().map(
                                        |(idx, dev_id)| {
                                            let remove_id = dev_id.clone();
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .px(px(8.0))
                                                .py(px(3.0))
                                                .rounded(px(6.0))
                                                .bg(theme::bg_subtle())
                                                .border_1()
                                                .border_color(theme::border())
                                                .text_size(px(11.5))
                                                .text_color(theme::text_secondary())
                                                .child(dev_id)
                                                .child(
                                                    div()
                                                        .id(("remove-trusted-dev", idx))
                                                        .cursor_pointer()
                                                        .text_color(theme::text_muted())
                                                        .hover(|s| s.text_color(theme::red_text()))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                let mut cfg = this
                                                                    .backend
                                                                    .read_snapshot()
                                                                    .config;
                                                                if cfg
                                                                    .host
                                                                    .remove_trusted_device(
                                                                        &remove_id,
                                                                    )
                                                                {
                                                                    this.backend.send(
                                                                        BackendCommand::SaveConfig(
                                                                            cfg,
                                                                        ),
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .child("移除"),
                                                )
                                        },
                                    )),
                            )
                        }),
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
                                .child("连接偏好"),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(2.0))
                                .p(px(2.0))
                                .rounded(px(8.0))
                                .bg(theme::bg_subtle())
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
                                    "仅局域网",
                                    active_transport == TransportMode::LanDirect,
                                    TransportMode::LanDirect,
                                    cx,
                                ))
                                .child(transport_btn(
                                    "tr-et-udp",
                                    "仅组网直连",
                                    active_transport == TransportMode::EasyTierUdp,
                                    TransportMode::EasyTierUdp,
                                    cx,
                                )),
                        ),
                )
                .child(
                    div().flex().justify_end().child(
                        div()
                            .id("save-host-cfg")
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
                                match this.drafts.apply_host_to_config(&mut cfg) {
                                    Ok(()) => {
                                        this.drafts.host_access_password.clear();
                                        this.backend.send(BackendCommand::SaveConfig(cfg));
                                    }
                                    Err(msg) => this.backend.send(BackendCommand::ReportError(msg)),
                                }
                                cx.notify();
                            }))
                            .child("保存本机设置"),
                    ),
                ),
        )
        // Default Quality & Experience
        .child(
            panel()
                .gap(px(12.0))
                .child(panel_title("默认画质与体验"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme::text_secondary())
                                .child("优先编码"),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(2.0))
                                .p(px(2.0))
                                .rounded(px(8.0))
                                .bg(theme::bg_subtle())
                                .border_1()
                                .border_color(theme::border())
                                .child(codec_btn("codec-auto", "自动", "auto", active_codec, cx))
                                .child(codec_btn("codec-hevc", "HEVC", "HEVC", active_codec, cx))
                                .child(codec_btn("codec-h264", "H.264", "H.264", active_codec, cx))
                                .child(codec_btn("codec-vp9", "VP9", "VP9", active_codec, cx)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(12.0))
                        .child(editable_field(
                            "field-fps",
                            "默认帧率 (fps)",
                            "60",
                            &app.drafts.fps,
                            false,
                            EditField::Fps,
                            app,
                            window,
                            cx,
                        ))
                        .child(editable_field(
                            "field-bitrate",
                            "默认码率 (Kbps)",
                            "25000",
                            &app.drafts.bitrate,
                            false,
                            EditField::Bitrate,
                            app,
                            window,
                            cx,
                        )),
                )
                // 临时关闭文字锐利增强选项
                // .child(host_toggle_row(
                //     "toggle-sharpen",
                //     "文字锐利增强",
                //     sharpen,
                //     move |this, _, _, cx| {
                //         let mut cfg = this.backend.read_snapshot().config;
                //         cfg.stream_defaults.sharpen = !sharpen;
                //         this.backend.send(BackendCommand::SaveConfig(cfg));
                //         cx.notify();
                //     },
                //     cx,
                // ))
                .child(host_toggle_row(
                    "toggle-compat-mode",
                    "默认使用兼容模式",
                    compat_mode,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        cfg.host.compat_mode = !compat_mode;
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(host_toggle_row(
                    "toggle-default-clip",
                    "默认同步剪切板",
                    clip_sync,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        let next = !clip_sync;
                        cfg.stream_defaults.clipboard_sync = next;
                        for preset in cfg.device_presets.values_mut() {
                            preset.clipboard_sync = next;
                        }
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(host_toggle_row(
                    "toggle-default-audio",
                    "默认传输系统声音",
                    enable_audio,
                    move |this, _, _, cx| {
                        let mut cfg = this.backend.read_snapshot().config;
                        cfg.stream_defaults.enable_audio = !enable_audio;
                        this.backend.send(BackendCommand::SaveConfig(cfg));
                        cx.notify();
                    },
                    cx,
                ))
                .child(
                    div().flex().justify_end().child(
                        div()
                            .id("save-stream-preset")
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
                                this.drafts.apply_stream_to_config(&mut cfg);
                                this.backend.send(BackendCommand::SaveConfig(cfg));
                                cx.notify();
                            }))
                            .child("保存画质设置"),
                    ),
                ),
        )
        // Compact 2-row system status check (replaces filler Runtime tab)
        .child(render_system_checks(snap, cx))
}

fn render_system_checks(snap: &UiSnapshot, cx: &mut Context<FluxDeskApp>) -> impl IntoElement {
    let fw_state = snap.permissions.firewall_ready;
    let screen_state = snap.permissions.screen_recording;
    let ax_state = snap.permissions.accessibility;

    let (fw_label, fw_bg, fw_fg, fw_missing) = match fw_state {
        PermissionState::Granted => ("已放行", theme::green_soft(), theme::green_text(), false),
        PermissionState::Missing => ("未放行", theme::amber_soft(), theme::amber_text(), true),
        PermissionState::RestartRequired => {
            ("需重启", theme::amber_soft(), theme::amber_text(), false)
        }
        PermissionState::NotRequired => ("正常", theme::green_soft(), theme::green_text(), false),
    };
    let os_perm_missing = matches!(screen_state, PermissionState::Missing)
        || matches!(ax_state, PermissionState::Missing);
    let os_perm_restart = matches!(screen_state, PermissionState::RestartRequired)
        || matches!(ax_state, PermissionState::RestartRequired);
    let (os_label, os_bg, os_fg, os_btn_label, os_needs_restart) = if os_perm_missing {
        (
            "待授权",
            theme::amber_soft(),
            theme::amber_text(),
            "前往开启",
            false,
        )
    } else if os_perm_restart {
        (
            "需重启",
            theme::amber_soft(),
            theme::amber_text(),
            "立即重启",
            true,
        )
    } else {
        ("已就绪", theme::green_soft(), theme::green_text(), "", false)
    };
    let missing_kind = if matches!(screen_state, PermissionState::Missing) {
        "screen_recording"
    } else {
        "accessibility"
    };
    let (svc_label, svc_bg, svc_fg) = match snap.system_service_status.as_str() {
        "running" => ("系统服务运行中", theme::green_soft(), theme::green_text()),
        "user_mode" => ("用户态运行", theme::bg_subtle(), theme::text_secondary()),
        _ => ("连接中", theme::amber_soft(), theme::amber_text()),
    };

    panel()
        .gap(px(8.0))
        .child(panel_title("系统连接检查"))
        .when(cfg!(target_os = "windows"), |el| {
            el.child(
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
                            .child("后台运行模式"),
                    )
                    .child(badge(svc_label, svc_bg, svc_fg)),
            )
        })
        .child(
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
                        .child("防火墙放行状态"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(badge(fw_label, fw_bg, fw_fg))
                        .when(fw_missing, |el| {
                            el.child(
                                div()
                                    .id("settings-fix-fw")
                                    .cursor_pointer()
                                    .px(px(9.0))
                                    .py(px(3.0))
                                    .rounded(px(6.0))
                                    .bg(theme::accent())
                                    .text_size(px(11.5))
                                    .text_color(theme::text_on_accent())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.backend.send(BackendCommand::OpenPermission(
                                            "firewall".to_string(),
                                        ));
                                        cx.notify();
                                    }))
                                    .child("立即放行"),
                            )
                        }),
                ),
        )
        .child(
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
                        .child("系统权限状态"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(badge(os_label, os_bg, os_fg))
                        .when(os_perm_missing || os_perm_restart, |el| {
                            el.child(
                                div()
                                    .id("settings-fix-perm")
                                    .cursor_pointer()
                                    .px(px(9.0))
                                    .py(px(3.0))
                                    .rounded(px(6.0))
                                    .bg(theme::accent())
                                    .text_size(px(11.5))
                                    .text_color(theme::text_on_accent())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if os_needs_restart {
                                            this.relaunch(cx);
                                        } else {
                                            this.backend.send(BackendCommand::OpenPermission(
                                                missing_kind.to_string(),
                                            ));
                                            cx.notify();
                                        }
                                    }))
                                    .child(os_btn_label),
                            )
                        }),
                ),
        )
        // Logs & Diagnostics
        .child(
            panel()
                .gap(px(10.0))
                .child(panel_title("日志与诊断"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(theme::text_secondary())
                                        .child("日志按 [DISPLAY] / [NETWORK] / [INPUT] / [AUDIO] / [SESSION] 分类记录"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme::text_muted())
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(fluxdesk_platform::current_log_dir().display().to_string()),
                                ),
                        )
                        .child(
                            div()
                                .id("open-logs-dir-btn")
                                .cursor_pointer()
                                .flex_shrink_0()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(7.0))
                                .bg(theme::bg_surface())
                                .border_1()
                                .border_color(theme::border())
                                .hover(|s| s.bg(theme::bg_surface_hover()))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.backend.send(BackendCommand::OpenLogsDir);
                                    cx.notify();
                                }))
                                .child("打开日志目录"),
                        ),
                ),
        )
        // About & Licenses
        .child(
            panel()
                .gap(px(10.0))
                .child(panel_title("关于与许可"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::text_primary())
                                        .child(format!("FluxDesk v{}", env!("CARGO_PKG_VERSION"))),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme::text_muted())
                                        .child("Copyright (c) 2025-2027 FluxDesk. All rights reserved."),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .id("open-license-btn")
                                        .cursor_pointer()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(7.0))
                                        .bg(theme::bg_surface())
                                        .border_1()
                                        .border_color(theme::border())
                                        .hover(|s| s.bg(theme::bg_surface_hover()))
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::text_primary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.backend
                                                .send(BackendCommand::OpenLicenseDoc("LICENSE"));
                                            cx.notify();
                                        }))
                                        .child("软件许可"),
                                )
                                .child(
                                    div()
                                        .id("open-third-party-licenses-btn")
                                        .cursor_pointer()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(7.0))
                                        .bg(theme::bg_surface())
                                        .border_1()
                                        .border_color(theme::border())
                                        .hover(|s| s.bg(theme::bg_surface_hover()))
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::text_primary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.backend.send(BackendCommand::OpenLicenseDoc(
                                                "THIRD_PARTY_LICENSES.txt",
                                            ));
                                            cx.notify();
                                        }))
                                        .child("第三方开源许可"),
                                ),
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

fn theme_btn(
    id: &'static str,
    label: &'static str,
    active: bool,
    mode: ThemeMode,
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
            let mut cfg = this.backend.read_snapshot().config;
            cfg.theme_mode = mode;
            this.backend.send(BackendCommand::SaveConfig(cfg));
            cx.notify();
        }))
        .child(label)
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
            this.drafts.transport_mode = target;
            cx.notify();
        }))
        .child(label)
}
