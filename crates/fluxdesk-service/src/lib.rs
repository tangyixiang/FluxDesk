pub mod ipc;
pub mod macos_daemon;
#[cfg(target_os = "windows")]
pub mod windows_service;

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use fluxdesk_core::{
    EngineEvent, FluxDeskEngine, IncomingHostSessionInfo, TransferRecord, WindowsClipboardBridge,
};
pub use fluxdesk_core::run_windows_clipboard_agent;
use fluxdesk_platform::{
    FluxDeskPaths, attach_thread_to_active_input_desktop, dispatch_sas_native_or_ipc,
    is_running_as_system, recover_displays_if_sentinel_present,
};
use tracing::info;

pub use ipc::{
    HOST_WORKER_IPC_PIPE_NAME, HostWorkerIpcRequest, HostWorkerIpcResponse, HostWorkerState,
    SERVICE_IPC_PIPE_NAME, ServiceIpcRequest, ServiceIpcResponse, send_host_worker_ipc_request,
    send_ipc_request,
};

/// L5 privilege-boundary execution mode for the FluxDesk host runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServicePrivilegeMode {
    UserSession,
    ElevatedSystemService,
}

/// Detect whether the current process is executing under LocalSystem / privileged service context.
pub fn current_privilege_mode() -> ServicePrivilegeMode {
    if is_running_as_system() {
        ServicePrivilegeMode::ElevatedSystemService
    } else {
        ServicePrivilegeMode::UserSession
    }
}

/// Dispatch `Ctrl+Alt+Del` (`SendSAS`) directly when already running as LocalSystem, or
/// securely via the hardened Session 0 `FluxDeskService` Named Pipe IPC otherwise.
pub fn dispatch_sas() -> Result<()> {
    dispatch_sas_native_or_ipc()
}

/// Install the platform background daemon (`FluxDeskService` on Windows SCM, `launchd` on macOS).
pub fn install_system_service(binary_path: &Path) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_service::install_windows_service(binary_path)
    }
    #[cfg(target_os = "macos")]
    {
        macos_daemon::control::install_launchd_daemon(binary_path)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = binary_path;
        anyhow::bail!("system service installation not implemented on this OS")
    }
}

/// Uninstall the platform background daemon.
pub fn uninstall_system_service() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_service::uninstall_windows_service()
    }
    #[cfg(target_os = "macos")]
    {
        macos_daemon::control::uninstall_launchd_daemon()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        anyhow::bail!("system service uninstallation not implemented on this OS")
    }
}

/// Query current daemon status (`running` / `stopped` / `not_installed`).
pub fn query_system_service_status() -> String {
    #[cfg(target_os = "windows")]
    {
        windows_service::query_windows_service_status()
    }
    #[cfg(target_os = "macos")]
    {
        macos_daemon::control::query_launchd_status()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "unsupported".to_string()
    }
}

/// Start an already-installed platform background daemon (`FluxDeskService` on Windows).
pub fn start_system_service() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_service::start_windows_service()
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("system service start is only implemented on Windows")
    }
}

/// Stop the running platform background daemon (`FluxDeskService` on Windows), preferring the
/// hardened Named Pipe IPC (`StopService`) and falling back to SCM `ControlService(STOP)`, then
/// waiting briefly until SCM reports `stopped`.
pub fn stop_system_service() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        let status = windows_service::query_windows_service_status();
        if status == "stopped" || status == "not_installed" {
            return Ok(());
        }
        let ipc_res = send_ipc_request(&ServiceIpcRequest::StopService);
        let ipc_ok = ipc_res.as_ref().map(|r| r.ok).unwrap_or(false);
        if !ipc_ok {
            if let Err(scm_err) = windows_service::stop_windows_service() {
                if let Err(ipc_err) = ipc_res {
                    anyhow::bail!(
                        "failed to stop FluxDeskService via IPC ({ipc_err:#}) and SCM ({scm_err:#})"
                    );
                }
                return Err(scm_err);
            }
        }
        for _ in 0..30 {
            if windows_service::query_windows_service_status() == "stopped" {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("system service stop is only implemented on Windows")
    }
}

/// Run the Windows Session 0 SCM Service dispatcher (blocks until SCM sends STOP).
pub fn run_system_service() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_service::run_windows_scm_service()
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("SCM service dispatcher is Windows-only; run `service worker` under launchd/systemd")
    }
}

#[derive(Default)]
struct WorkerLiveState {
    incoming_host_session: Option<IncomingHostSessionInfo>,
    transfers: Vec<TransferRecord>,
}

fn upsert_worker_transfer(list: &mut Vec<TransferRecord>, record: TransferRecord) {
    if let Some(existing) = list.iter_mut().find(|r| r.transfer_id == record.transfer_id) {
        *existing = record;
    } else {
        list.insert(0, record);
        if list.len() > 30 {
            list.truncate(30);
        }
    }
}

/// Run the headless interactive-session `FluxDeskHostWorker` (hosted either by Session 0
/// `FluxDeskService` with a projected LocalSystem token in Session `N`, or spawned directly by
/// the portable Windows GUI in user mode).
pub async fn run_host_worker() -> Result<()> {
    let paths = FluxDeskPaths::discover()?;
    let _ = recover_displays_if_sentinel_present(&paths.config_dir);
    let _ = attach_thread_to_active_input_desktop();

    let mut engine = FluxDeskEngine::init(paths)?;
    let mut events_rx = engine.subscribe();
    engine.start_services().await?;
    WindowsClipboardBridge::global().ensure_server_started();
    info!(
        "FluxDeskHostWorker active (privilege={:?}, device_id={}, service_port={})",
        current_privilege_mode(),
        engine.identity.device_id(),
        engine.config.read().unwrap().host.service_port
    );

    let live_state = Arc::new(Mutex::new(WorkerLiveState::default()));
    let live_for_events = Arc::clone(&live_state);
    tokio::spawn(async move {
        loop {
            match events_rx.recv().await {
                Ok(EngineEvent::HostSessionChanged(info)) => {
                    if let Ok(mut s) = live_for_events.lock() {
                        s.incoming_host_session = info;
                    }
                }
                Ok(EngineEvent::TransferUpdated(rec)) => {
                    if let Ok(mut s) = live_for_events.lock() {
                        upsert_worker_transfer(&mut s.transfers, rec);
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let engine = Arc::new(tokio::sync::RwLock::new(engine));
    let shutdown_notify = Arc::new(tokio::sync::Notify::new());

    #[cfg(target_os = "windows")]
    let (ipc_stop, _ipc_thread) = {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_handler = Arc::clone(&stop);
        let shutdown_notify_ipc = Arc::clone(&shutdown_notify);
        let engine_ipc = Arc::clone(&engine);
        let live_ipc = Arc::clone(&live_state);
        let rt_handle = tokio::runtime::Handle::current();
        let elevated = is_running_as_system();
        let thread = ipc::windows_ipc::spawn_host_worker_ipc_server(
            Arc::clone(&stop),
            move |req| {
                let build_state = |eng: &FluxDeskEngine| -> HostWorkerState {
                    let live = live_ipc.lock().ok();
                    let easytier_running = eng.easytier_running();
                    let easytier_peers = if easytier_running {
                        eng.easytier_peers()
                    } else {
                        Vec::new()
                    };
                    HostWorkerState {
                        config: eng.config.read().unwrap().clone(),
                        easytier_running,
                        easytier_peers,
                        incoming_host_session: live
                            .as_ref()
                            .and_then(|l| l.incoming_host_session.clone()),
                        transfers: live.as_ref().map(|l| l.transfers.clone()).unwrap_or_default(),
                        elevated_service: elevated,
                    }
                };
                match req {
                    HostWorkerIpcRequest::Ping => HostWorkerIpcResponse {
                        ok: true,
                        message: "pong".to_string(),
                        state: None,
                    },
                    HostWorkerIpcRequest::GetState => {
                        let state = rt_handle.block_on(async {
                            let eng = engine_ipc.read().await;
                            build_state(&eng)
                        });
                        HostWorkerIpcResponse {
                            ok: true,
                            message: "ok".to_string(),
                            state: Some(state),
                        }
                    }
                    HostWorkerIpcRequest::SaveConfig { config: new_cfg } => {
                        if let Err(err) =
                            fluxdesk_core::runtime::easytier::validate_binary_overrides(
                                &new_cfg.overrides,
                            )
                        {
                            return HostWorkerIpcResponse {
                                ok: false,
                                message: err.to_string(),
                                state: None,
                            };
                        }
                        rt_handle.block_on(async {
                            let mut eng = engine_ipc.write().await;
                            let needs_reload = {
                                let prev = eng.config.read().unwrap();
                                prev.device_name != new_cfg.device_name
                                    || prev.easytier != new_cfg.easytier
                                    || prev.host != new_cfg.host
                                    || prev.overrides != new_cfg.overrides
                            };
                            let needs_et_start = !needs_reload
                                && new_cfg.easytier.should_auto_connect()
                                && !eng.easytier_running();
                            match eng.save_config(new_cfg) {
                                Ok(()) if needs_reload => match eng.start_services().await {
                                    Ok(()) => HostWorkerIpcResponse {
                                        ok: true,
                                        message: "配置已保存并生效".to_string(),
                                        state: Some(build_state(&eng)),
                                    },
                                    Err(e) => HostWorkerIpcResponse {
                                        ok: false,
                                        message: format!("服务重载失败: {e}"),
                                        state: Some(build_state(&eng)),
                                    },
                                },
                                Ok(()) if needs_et_start => match eng.reconnect_easytier() {
                                    Ok(()) => HostWorkerIpcResponse {
                                        ok: true,
                                        message: "EasyTier 已启动".to_string(),
                                        state: Some(build_state(&eng)),
                                    },
                                    Err(e) => HostWorkerIpcResponse {
                                        ok: false,
                                        message: format!("EasyTier 启动失败: {e}"),
                                        state: Some(build_state(&eng)),
                                    },
                                },
                                Ok(()) => HostWorkerIpcResponse {
                                    ok: true,
                                    message: "配置已保存".to_string(),
                                    state: Some(build_state(&eng)),
                                },
                                Err(e) => HostWorkerIpcResponse {
                                    ok: false,
                                    message: format!("保存配置失败: {e}"),
                                    state: None,
                                },
                            }
                        })
                    }
                    HostWorkerIpcRequest::ToggleHost { enabled } => rt_handle.block_on(async {
                        let mut eng = engine_ipc.write().await;
                        let mut cfg = eng.config.read().unwrap().clone();
                        cfg.host.enabled = enabled;
                        match eng.save_config(cfg) {
                            Ok(()) => match eng.start_services().await {
                                Ok(()) => HostWorkerIpcResponse {
                                    ok: true,
                                    message: if enabled {
                                        "已开启本机被控服务".to_string()
                                    } else {
                                        "已关闭本机被控服务".to_string()
                                    },
                                    state: Some(build_state(&eng)),
                                },
                                Err(e) => HostWorkerIpcResponse {
                                    ok: false,
                                    message: format!("切换被控服务失败: {e}"),
                                    state: Some(build_state(&eng)),
                                },
                            },
                            Err(e) => HostWorkerIpcResponse {
                                ok: false,
                                message: e.to_string(),
                                state: None,
                            },
                        }
                    }),
                    HostWorkerIpcRequest::DisconnectIncomingHost => rt_handle.block_on(async {
                        let eng = engine_ipc.read().await;
                        let disconnected = eng.disconnect_active_host_session();
                        if disconnected {
                            if let Ok(mut live) = live_ipc.lock() {
                                live.incoming_host_session = None;
                            }
                        }
                        HostWorkerIpcResponse {
                            ok: true,
                            message: if disconnected {
                                "已断开当前远端控制".to_string()
                            } else {
                                "当前无活动远端控制".to_string()
                            },
                            state: Some(build_state(&eng)),
                        }
                    }),
                    HostWorkerIpcRequest::DisconnectEasyTier => rt_handle.block_on(async {
                        let mut eng = engine_ipc.write().await;
                        match eng.disable_easytier() {
                            Ok(()) => HostWorkerIpcResponse {
                                ok: true,
                                message: "已断开 EasyTier 隧道".to_string(),
                                state: Some(build_state(&eng)),
                            },
                            Err(e) => HostWorkerIpcResponse {
                                ok: false,
                                message: format!("断开 EasyTier 失败: {e}"),
                                state: Some(build_state(&eng)),
                            },
                        }
                    }),
                    HostWorkerIpcRequest::ReconnectEasyTier => rt_handle.block_on(async {
                        let mut eng = engine_ipc.write().await;
                        match eng.reconnect_easytier() {
                            Ok(()) => HostWorkerIpcResponse {
                                ok: true,
                                message: "EasyTier 已重连".to_string(),
                                state: Some(build_state(&eng)),
                            },
                            Err(e) => HostWorkerIpcResponse {
                                ok: false,
                                message: format!("EasyTier 重连失败: {e}"),
                                state: Some(build_state(&eng)),
                            },
                        }
                    }),
                    HostWorkerIpcRequest::Shutdown => {
                        info!("FluxDeskHostWorker received IPC Shutdown request");
                        stop_for_handler.store(true, std::sync::atomic::Ordering::Relaxed);
                        shutdown_notify_ipc.notify_one();
                        HostWorkerIpcResponse {
                            ok: true,
                            message: "正在关闭本机被控服务".to_string(),
                            state: None,
                        }
                    }
                }
            },
        );
        (stop, thread)
    };

    tokio::select! {
        _ = shutdown_notify.notified() => {}
        res = tokio::signal::ctrl_c() => {
            if res.is_err() {
                // Detached Windows GUI-subsystem workers spawned with CREATE_NO_WINDOW have no
                // console; wait for IPC Shutdown or termination by parent Service / Job Object.
                shutdown_notify.notified().await;
            }
        }
    }

    #[cfg(target_os = "windows")]
    ipc_stop.store(true, std::sync::atomic::Ordering::Relaxed);

    let mut eng = engine.write().await;
    eng.shutdown().await;
    Ok(())
}
