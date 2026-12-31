pub mod clipboard_win;
pub mod desktop;
pub mod display;
pub mod logging;
pub mod network;
pub mod paths;
pub mod permissions;
pub mod power;
pub mod privacy;
pub mod process;
pub mod secrets;

pub use logging::{
    CategorizedLogFormatter, DailyFileLogMakeWriter, LOG_AUDIO, LOG_DISPLAY, LOG_INPUT,
    LOG_NETWORK, LOG_RETENTION_DAYS, LOG_SESSION, LOG_SYSTEM, LOG_TRANSFER, current_log_dir,
    init_daily_file_logging, log_category_tag, prune_expired_logs,
};

#[cfg(target_os = "windows")]
pub use clipboard_win::WindowsClipboardStaRunner;
pub use clipboard_win::{
    normalize_windows_clipboard_path, read_windows_clipboard_files, set_windows_clipboard_files,
    windows_clipboard_format_summary, windows_clipboard_sequence_number,
};
#[cfg(target_os = "windows")]
pub use desktop::{verify_named_pipe_peer, with_ipc_pipe_security_attributes};
pub use desktop::{
    AuthenticodeStatus, CLIPBOARD_AGENT_IPC_PIPE_NAME, HOST_WORKER_IPC_PIPE_NAME, IPC_PIPE_SDDL,
    SERVICE_IPC_PIPE_NAME, attach_thread_to_active_input_desktop, attach_thread_to_default_desktop,
    dispatch_sas_native_or_ipc, is_foreground_window_uipi_blocked, is_peer_binary_trusted,
    is_running_as_system, is_secure_desktop_active, send_pipe_json_request,
    send_pipe_json_request_to, send_sas_native, verify_pe_authenticode, verify_peer_binary_strict,
    with_active_console_user_impersonation,
};
pub use display::{DisplayManager, DisplaySessionGuard, VirtualDisplayHandle};
pub use network::{
    PhysicalInterfaceInfo, bind_std_udp_to_physical_if, is_proxy_tun_active, is_proxy_tun_ipv4,
    is_usable_global_ipv6, is_usable_lan_ipv4, is_virtual_interface_name,
    local_global_ipv6_addresses, local_ipv4_addresses, primary_physical_interface_v4,
    primary_physical_interface_v6, resolve_ipv4_direct_via_physical_if,
    resolve_ipv6_direct_via_physical_if,
};
pub use paths::{FluxDeskPaths, open_file, reveal_in_file_manager};
pub use permissions::{
    PermissionCheck, PermissionState, check_permissions, check_permissions_cached,
    open_permission_pane, refresh_permissions_cache, relaunch_current_app,
};
pub use power::{
    HostPowerGuard, TimerResolutionGuard, execute_power_action, is_autostart_enabled,
    is_display_asleep, is_screen_locked, set_autostart_enabled, wake_display,
};
pub use privacy::{
    PRIVACY_HEARTBEAT_TIMEOUT, PrivacyScreenGuard, PrivacyScreenTier,
    mount_windows_virtual_display, probe_windows_iddcx_driver, recover_displays_if_sentinel_present,
    restore_physical_display_topology, supports_privacy_screen, unmount_windows_virtual_display,
};
pub use process::{ManagedChild, configure_background_command};
pub use secrets::SecretStore;

pub fn machine_hostname() -> String {
    hostname::get()
        .ok()
        .and_then(|s| s.into_string().ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "unknown-host".to_string())
}
