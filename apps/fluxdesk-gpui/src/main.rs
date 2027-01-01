#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod app;
mod assets;
mod backend;
mod components;
mod state;
mod stream;
mod text_input;
mod theme;
mod tray;
mod views;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::*;
use tracing::{error, warn};

use crate::app::FluxDeskApp;
use crate::assets::FluxDeskAssets;
use crate::backend::{BackendCommand, BackendHandle};
use crate::tray::{TrayAction, TrayController};

fn open_or_focus_main_window(backend: BackendHandle, keep_alive_in_tray: bool, cx: &mut App) {
    if let Some(existing) = cx.windows().into_iter().next() {
        let _ = existing.update(cx, |_, window, _| {
            window.activate_window();
        });
        cx.activate(true);
        return;
    }

    let bounds = Bounds::centered(None, size(px(1040.0), px(660.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("FluxDesk".into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        ..Default::default()
    };

    if let Err(err) = cx.open_window(options, move |window, cx| {
        if keep_alive_in_tray {
            window.on_window_should_close(cx, |window, cx| {
                #[cfg(target_os = "macos")]
                {
                    let _ = window;
                    cx.hide();
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = cx;
                    window.minimize_window();
                }
                false
            });
        }
        let view = cx.new(|cx| FluxDeskApp::new(backend.clone(), window, cx));
        let focus = view.read(cx).focus_handle.clone();
        window.focus(&focus);
        view
    }) {
        warn!("failed to open FluxDesk window: {err}");
    }

    cx.activate(true);
}

fn maybe_run_cli_or_service_mode() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--service-run") {
        let _log_dir = fluxdesk_platform::init_daily_file_logging(true);
        return Some(match fluxdesk_service::run_system_service() {
            Ok(()) => 0,
            Err(err) => {
                error!("FluxDeskService dispatcher failed: {err:#}");
                eprintln!("FluxDeskService dispatcher failed: {err:#}");
                1
            }
        });
    }
    if args.iter().any(|a| a == "--service-worker") {
        let _log_dir = fluxdesk_platform::init_daily_file_logging(true);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to create tokio runtime for FluxDeskService worker");
        return Some(match rt.block_on(fluxdesk_service::run_host_worker()) {
            Ok(()) => 0,
            Err(err) => {
                error!("FluxDeskService worker failed: {err:#}");
                eprintln!("FluxDeskService worker failed: {err:#}");
                1
            }
        });
    }
    if args.iter().any(|a| a == "--clipboard-agent") {
        let _log_dir = fluxdesk_platform::init_daily_file_logging(true);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to create tokio runtime for FluxDeskClipboardAgent");
        return Some(
            match rt.block_on(fluxdesk_service::run_windows_clipboard_agent()) {
                Ok(()) => 0,
                Err(err) => {
                    error!("FluxDeskClipboardAgent failed: {err:#}");
                    eprintln!("FluxDeskClipboardAgent failed: {err:#}");
                    1
                }
            },
        );
    }
    if args.iter().any(|a| a == "--service-install") {
        let _log_dir = fluxdesk_platform::init_daily_file_logging(true);
        let res = std::env::current_exe()
            .map_err(anyhow::Error::from)
            .and_then(|exe| fluxdesk_service::install_system_service(&exe));
        return Some(match res {
            Ok(()) => 0,
            Err(err) => {
                error!("FluxDeskService install failed: {err:#}");
                eprintln!("FluxDeskService install failed: {err:#}");
                1
            }
        });
    }
    if args.iter().any(|a| a == "--service-uninstall") {
        let _log_dir = fluxdesk_platform::init_daily_file_logging(true);
        return Some(match fluxdesk_service::uninstall_system_service() {
            Ok(()) => 0,
            Err(err) => {
                error!("FluxDeskService uninstall failed: {err:#}");
                eprintln!("FluxDeskService uninstall failed: {err:#}");
                1
            }
        });
    }
    if args.iter().any(|a| a == "--check-macos-permissions") {
        let perms = fluxdesk_platform::check_permissions();
        let granted = matches!(
            perms.screen_recording,
            fluxdesk_platform::PermissionState::Granted
                | fluxdesk_platform::PermissionState::NotRequired
        );
        return Some(if granted { 0 } else { 1 });
    }
    if !args.iter().any(|a| a == "--probe-codecs") {
        return None;
    }
    let mut out_path: Option<std::path::PathBuf> = None;
    let mut backend_filter = None;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--out" if idx + 1 < args.len() => {
                out_path = Some(std::path::PathBuf::from(&args[idx + 1]));
                idx += 2;
            }
            "--backend" if idx + 1 < args.len() => {
                backend_filter = fluxdesk_core::parse_codec_backend_name(&args[idx + 1]);
                idx += 2;
            }
            _ => idx += 1,
        }
    }
    let Some(out) = out_path else {
        return Some(2);
    };
    match fluxdesk_core::run_codec_probe_cli(&out, backend_filter) {
        Ok(()) => Some(0),
        Err(err) => {
            eprintln!("codec probe failed: {err:#}");
            Some(1)
        }
    }
}

fn main() {
    if let Some(code) = maybe_run_cli_or_service_mode() {
        std::process::exit(code);
    }
    let start_minimized = std::env::args().any(|a| a == "--minimized");
    let _log_dir = fluxdesk_platform::init_daily_file_logging(true);

    let backend = match BackendHandle::spawn() {
        Ok(b) => b,
        Err(err) => {
            error!("failed to initialize FluxDesk backend engine: {err:#}");
            panic!("failed to initialize FluxDesk backend engine: {err:#}");
        }
    };

    let has_tray_flag = Arc::new(AtomicBool::new(false));
    let backend_reopen = backend.clone();
    let has_tray_reopen = Arc::clone(&has_tray_flag);

    let application = Application::new().with_assets(FluxDeskAssets);
    application.on_reopen(move |cx| {
        open_or_focus_main_window(
            backend_reopen.clone(),
            has_tray_reopen.load(Ordering::Relaxed),
            cx,
        );
    });

    application.run(move |cx: &mut App| {
        text_input::register_key_bindings(cx);
        let backend_quit = backend.clone();
        cx.on_app_quit(move |_cx| {
            let backend = backend_quit.clone();
            async move {
                backend.shutdown().await;
            }
        })
        .detach();

        let tray = match TrayController::init() {
            Ok(t) => Some(t),
            Err(e) => {
                warn!("system tray initialization skipped: {e}");
                None
            }
        };
        let has_tray = tray.is_some();
        has_tray_flag.store(has_tray, Ordering::Relaxed);

        if let Some(tray) = tray {
            let backend_tray = backend.clone();
            cx.spawn(async move |cx| {
                // Keep TrayController alive for the full lifetime of the app until quit.
                let tray_guard = Some(tray);
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    let action = tray_guard.as_ref().and_then(|t| t.poll_action());
                    if let Some(action) = action {
                        match action {
                            TrayAction::ShowWindow => {
                                let backend_for_action = backend_tray.clone();
                                let _ = cx.update(move |cx| {
                                    open_or_focus_main_window(backend_for_action, true, cx);
                                });
                            }
                            TrayAction::RefreshDevices => {
                                backend_tray.send(BackendCommand::Refresh);
                            }
                            TrayAction::Quit => {
                                drop(tray_guard);
                                // Complete backend & Windows service shutdown before cx.quit() so
                                // GPUI's 100ms on_app_quit timeout cannot truncate service teardown.
                                backend_tray.shutdown().await;
                                let _ = cx.update(|cx| cx.quit());
                                break;
                            }
                        }
                    }
                }
            })
            .detach();
        }

        if !start_minimized || !has_tray {
            open_or_focus_main_window(backend.clone(), has_tray, cx);
        }
    });
}
