pub mod ipc;
pub mod macos_daemon;
#[cfg(target_os = "windows")]
pub mod windows_service;

use std::path::Path;

use anyhow::Result;
use fluxdesk_core::FluxDeskEngine;
use fluxdesk_platform::{
    FluxDeskPaths, attach_thread_to_active_input_desktop, dispatch_sas_native_or_ipc,
    is_running_as_system, recover_displays_if_sentinel_present,
};
use tracing::info;

pub use ipc::{SERVICE_IPC_PIPE_NAME, ServiceIpcRequest, ServiceIpcResponse, send_ipc_request};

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

/// Run the headless interactive-session `FluxDeskHostWorker` (typically launched by Session 0
/// `FluxDeskService` with a projected LocalSystem token in Session `N`, or by `launchd` on macOS).
pub async fn run_host_worker() -> Result<()> {
    let paths = FluxDeskPaths::discover()?;
    let _ = recover_displays_if_sentinel_present(&paths.config_dir);
    let _ = attach_thread_to_active_input_desktop();

    let mut engine = FluxDeskEngine::init(paths)?;
    engine.start_services().await?;
    info!(
        "FluxDeskHostWorker active (privilege={:?}, device_id={}, quic_port={})",
        current_privilege_mode(),
        engine.identity.device_id(),
        engine.config.read().unwrap().host.quic_port
    );
    tokio::signal::ctrl_c().await?;
    Ok(())
}
