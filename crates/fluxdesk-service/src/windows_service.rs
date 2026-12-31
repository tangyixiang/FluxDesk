#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use fluxdesk_platform::{
    FluxDeskPaths, recover_displays_if_sentinel_present, restore_physical_display_topology,
    send_sas_native,
};
use tracing::{error, info, warn};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SERVICE_ALREADY_RUNNING, GetLastError, HANDLE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, DuplicateTokenEx, GetTokenInformation, PSECURITY_DESCRIPTOR,
    SecurityIdentification, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_STATISTICS, TokenPrimary,
    TokenSessionId, TokenStatistics,
};
use windows_sys::Win32::Storage::FileSystem::WRITE_DAC;
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT,
    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SetServiceObjectSecurity, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcess,
    OpenProcessToken, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

use crate::ipc::{ServiceIpcRequest, ServiceIpcResponse, windows_ipc::spawn_ipc_server};

pub const WINDOWS_SERVICE_NAME: &str = "FluxDeskService";
pub const WINDOWS_SERVICE_DISPLAY: &str = "FluxDesk Remote Desktop Host Service";
pub const WINDOWS_SERVICE_DESC: &str =
    "Runs FluxDesk Session 0 host broker for unattended lock-screen, UAC penetration, and SendSAS.";

/// Service DACL granting SYSTEM/Administrators full control and local Interactive Users (`IU`)
/// permission to query, start, and stop `FluxDeskService` without UAC prompts when opening or
/// quitting the desktop application. Configuration modification and deletion remain restricted
/// to Administrators.
const SERVICE_DACL_SDDL: &str = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPWPLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";

const INVALID_SESSION_ID: u32 = 0xFFFF_FFFF;

struct ServiceRuntimeState {
    status_handle: usize,
    stop: Arc<AtomicBool>,
    session_changed: Arc<AtomicBool>,
    active_session_id: AtomicU32,
    worker_pid: AtomicU32,
}

static SERVICE_STATE: OnceLock<Arc<ServiceRuntimeState>> = OnceLock::new();

struct ProjectedWorker {
    process: HANDLE,
    job: HANDLE,
    pid: u32,
    session_id: u32,
    auth_luid: Option<(u32, i32)>,
}

impl ProjectedWorker {
    fn is_alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process, 0) != WAIT_OBJECT_0 }
    }

    fn wait_exit(&self, timeout: Duration) -> bool {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        unsafe { WaitForSingleObject(self.process, ms) == WAIT_OBJECT_0 }
    }

    fn terminate(&mut self) {
        if !self.is_alive() {
            return;
        }
        unsafe {
            let _ = TerminateProcess(self.process, 0);
            let _ = WaitForSingleObject(self.process, 1_500);
        }
    }
}

impl Drop for ProjectedWorker {
    fn drop(&mut self) {
        self.terminate();
        unsafe {
            if !self.process.is_null() {
                let _ = CloseHandle(self.process);
            }
            if !self.job.is_null() {
                let _ = CloseHandle(self.job);
            }
        }
    }
}

fn service_run_cmdline(binary_path: &Path) -> String {
    format!("\"{}\" --service-run", binary_path.display())
}

fn service_worker_cmdline(binary_path: &Path) -> String {
    format!("\"{}\" --service-worker", binary_path.display())
}

fn clipboard_agent_cmdline(binary_path: &Path) -> String {
    format!("\"{}\" --clipboard-agent", binary_path.display())
}

/// Register `FluxDeskService` in Windows SCM running as `LocalSystem` with `SERVICE_AUTO_START`.
pub fn install_windows_service(binary_path: &Path) -> Result<()> {
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS) };
    if scm.is_null() {
        bail!("OpenSCManagerW failed (Administrator privileges required)");
    }

    let svc_name = to_wide(WINDOWS_SERVICE_NAME);
    let display = to_wide(WINDOWS_SERVICE_DISPLAY);
    let cmdline = to_wide(&service_run_cmdline(binary_path));

    let mut svc = unsafe {
        CreateServiceW(
            scm,
            svc_name.as_ptr(),
            display.as_ptr(),
            0x000F_01FF, // SERVICE_ALL_ACCESS
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            cmdline.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(), // LocalSystem
            std::ptr::null(),
        )
    };
    let mut updated_existing = false;
    if svc.is_null() {
        svc = unsafe { OpenServiceW(scm, svc_name.as_ptr(), 0x000F_01FF) };
        if svc.is_null() {
            unsafe {
                let _ = CloseServiceHandle(scm);
            }
            bail!("CreateServiceW/OpenServiceW failed for {WINDOWS_SERVICE_NAME}");
        }
        let cfg_ok = unsafe {
            ChangeServiceConfigW(
                svc,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                cmdline.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                display.as_ptr(),
            )
        };
        if cfg_ok == 0 {
            let err = unsafe { GetLastError() };
            unsafe {
                let _ = CloseServiceHandle(svc);
                let _ = CloseServiceHandle(scm);
            }
            bail!("ChangeServiceConfigW failed for {WINDOWS_SERVICE_NAME} (win32 error {err})");
        }
        updated_existing = true;
    }

    let mut desc_w = to_wide(WINDOWS_SERVICE_DESC);
    let mut desc = SERVICE_DESCRIPTIONW {
        lpDescription: desc_w.as_mut_ptr(),
    };
    unsafe {
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_DESCRIPTION,
            &mut desc as *mut _ as *const c_void,
        );
        apply_service_dacl(svc);
        if StartServiceW(svc, 0, std::ptr::null()) == 0 {
            let err = GetLastError();
            if err != ERROR_SERVICE_ALREADY_RUNNING {
                warn!("StartServiceW returned win32 error {err} for {WINDOWS_SERVICE_NAME}");
            }
        }
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    if updated_existing {
        info!("updated and started existing Windows service {WINDOWS_SERVICE_NAME}");
    } else {
        info!("installed and started Windows service {WINDOWS_SERVICE_NAME}");
    }
    Ok(())
}

/// Stop and remove `FluxDeskService` from Windows SCM.
pub fn uninstall_windows_service() -> Result<()> {
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS) };
    if scm.is_null() {
        bail!("OpenSCManagerW failed (Administrator privileges required)");
    }
    let svc_name = to_wide(WINDOWS_SERVICE_NAME);
    let svc = unsafe { OpenServiceW(scm, svc_name.as_ptr(), 0x000F_01FF) };
    if svc.is_null() {
        unsafe {
            let _ = CloseServiceHandle(scm);
        }
        bail!("service {WINDOWS_SERVICE_NAME} not found");
    }

    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    unsafe {
        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
    }
    std::thread::sleep(Duration::from_millis(500));

    let del_ok = unsafe { DeleteService(svc) };
    unsafe {
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    if del_ok == 0 {
        bail!("DeleteService failed for {WINDOWS_SERVICE_NAME}");
    }
    info!("uninstalled Windows service {WINDOWS_SERVICE_NAME}");
    Ok(())
}

/// Start an already-installed `FluxDeskService` instance via Windows SCM.
/// Works for standard interactive users once the service DACL grants `IU` start permission.
pub fn start_windows_service() -> Result<()> {
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        bail!(
            "OpenSCManagerW failed when starting {WINDOWS_SERVICE_NAME} (win32 error {})",
            unsafe { GetLastError() }
        );
    }
    let svc_name = to_wide(WINDOWS_SERVICE_NAME);
    let svc = unsafe { OpenServiceW(scm, svc_name.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS) };
    if svc.is_null() {
        let err = unsafe { GetLastError() };
        unsafe {
            let _ = CloseServiceHandle(scm);
        }
        bail!("OpenServiceW(SERVICE_START) failed for {WINDOWS_SERVICE_NAME} (win32 error {err})");
    }
    let ok = unsafe { StartServiceW(svc, 0, std::ptr::null()) };
    let err = if ok == 0 { unsafe { GetLastError() } } else { 0 };
    unsafe {
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    if ok == 0 && err != ERROR_SERVICE_ALREADY_RUNNING {
        bail!("StartServiceW failed for {WINDOWS_SERVICE_NAME} (win32 error {err})");
    }
    info!("started Windows service {WINDOWS_SERVICE_NAME}");
    Ok(())
}

/// Request Windows SCM to stop `FluxDeskService`.
pub fn stop_windows_service() -> Result<()> {
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        bail!(
            "OpenSCManagerW failed when stopping {WINDOWS_SERVICE_NAME} (win32 error {})",
            unsafe { GetLastError() }
        );
    }
    let svc_name = to_wide(WINDOWS_SERVICE_NAME);
    let svc = unsafe { OpenServiceW(scm, svc_name.as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS) };
    if svc.is_null() {
        let err = unsafe { GetLastError() };
        unsafe {
            let _ = CloseServiceHandle(scm);
        }
        bail!("OpenServiceW(SERVICE_STOP) failed for {WINDOWS_SERVICE_NAME} (win32 error {err})");
    }
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    let query_ok = unsafe { QueryServiceStatus(svc, &mut status) };
    if query_ok != 0 && status.dwCurrentState == SERVICE_STOPPED {
        unsafe {
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
        }
        return Ok(());
    }
    let ctrl_ok = unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &mut status) };
    let err = if ctrl_ok == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };
    unsafe {
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    if ctrl_ok == 0 {
        bail!("ControlService(STOP) failed for {WINDOWS_SERVICE_NAME} (win32 error {err})");
    }
    info!("requested stop for Windows service {WINDOWS_SERVICE_NAME}");
    Ok(())
}

unsafe fn apply_service_dacl(svc: SC_HANDLE) {
    let sddl_w = to_wide(SERVICE_DACL_SDDL);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        warn!(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW failed for {WINDOWS_SERVICE_NAME} (win32 error {})",
            unsafe { GetLastError() }
        );
        return;
    }
    if unsafe { SetServiceObjectSecurity(svc, DACL_SECURITY_INFORMATION, sd) } == 0 {
        warn!(
            "SetServiceObjectSecurity failed for {WINDOWS_SERVICE_NAME} (win32 error {})",
            unsafe { GetLastError() }
        );
    }
    unsafe {
        let _ = LocalFree(sd);
    }
}

/// Upgrade existing installations' service DACL automatically on service startup under LocalSystem.
fn ensure_installed_service_dacl() {
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        return;
    }
    let svc_name = to_wide(WINDOWS_SERVICE_NAME);
    let svc = unsafe { OpenServiceW(scm, svc_name.as_ptr(), WRITE_DAC) };
    if !svc.is_null() {
        unsafe {
            apply_service_dacl(svc);
            let _ = CloseServiceHandle(svc);
        }
    }
    unsafe {
        let _ = CloseServiceHandle(scm);
    }
}

/// Query current Windows SCM installation & run state of `FluxDeskService`.
pub fn query_windows_service_status() -> String {
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        return "scm_unavailable".to_string();
    }
    let svc_name = to_wide(WINDOWS_SERVICE_NAME);
    let svc = unsafe { OpenServiceW(scm, svc_name.as_ptr(), SERVICE_QUERY_STATUS) };
    if svc.is_null() {
        unsafe {
            let _ = CloseServiceHandle(scm);
        }
        return "not_installed".to_string();
    }
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    let ok = unsafe { QueryServiceStatus(svc, &mut status) };
    unsafe {
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    if ok == 0 {
        return "unknown".to_string();
    }
    match status.dwCurrentState {
        SERVICE_RUNNING => "running".to_string(),
        SERVICE_STOPPED => "stopped".to_string(),
        SERVICE_START_PENDING => "starting".to_string(),
        SERVICE_STOP_PENDING => "stopping".to_string(),
        other => format!("state_{other}"),
    }
}

/// Entrypoint invoked by Windows SCM (`fluxdesk-cli service run`).
pub fn run_windows_scm_service() -> Result<()> {
    let mut svc_name = to_wide(WINDOWS_SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: svc_name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        bail!("StartServiceCtrlDispatcherW failed (must be started by Windows Service Control Manager)");
    }
    Ok(())
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    let Some(state) = SERVICE_STATE.get() else {
        return 0;
    };
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report_service_status(state.status_handle as SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, 0, 3_000);
            state.stop.store(true, Ordering::Relaxed);
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            state.session_changed.store(true, Ordering::Relaxed);
        }
        SERVICE_CONTROL_INTERROGATE => {}
        _ => {}
    }
    0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let svc_name = to_wide(WINDOWS_SERVICE_NAME);
    let handle = unsafe {
        RegisterServiceCtrlHandlerExW(svc_name.as_ptr(), Some(service_ctrl_handler), std::ptr::null_mut())
    };
    if handle.is_null() {
        return;
    }

    report_service_status(handle, SERVICE_START_PENDING, 0, 5_000);

    let state = Arc::new(ServiceRuntimeState {
        status_handle: handle as usize,
        stop: Arc::new(AtomicBool::new(false)),
        session_changed: Arc::new(AtomicBool::new(true)),
        active_session_id: AtomicU32::new(INVALID_SESSION_ID),
        worker_pid: AtomicU32::new(0),
    });
    let _ = SERVICE_STATE.set(Arc::clone(&state));

    // Startup self-check: ensure service DACL allows interactive start/stop without UAC, and
    // restore physical monitors if a previous run died during privacy screen.
    ensure_installed_service_dacl();
    if let Ok(paths) = FluxDeskPaths::discover() {
        let _ = recover_displays_if_sentinel_present(&paths.config_dir);
    }

    let state_ipc = Arc::clone(&state);
    let _ipc_thread = spawn_ipc_server(Arc::clone(&state.stop), move |req| match req {
        ServiceIpcRequest::Ping => ServiceIpcResponse {
            ok: true,
            message: "pong".to_string(),
            active_session_id: valid_session_opt(state_ipc.active_session_id.load(Ordering::Relaxed)),
            worker_pid: nonzero_opt(state_ipc.worker_pid.load(Ordering::Relaxed)),
        },
        ServiceIpcRequest::QueryStatus => ServiceIpcResponse {
            ok: true,
            message: "running".to_string(),
            active_session_id: valid_session_opt(state_ipc.active_session_id.load(Ordering::Relaxed)),
            worker_pid: nonzero_opt(state_ipc.worker_pid.load(Ordering::Relaxed)),
        },
        ServiceIpcRequest::SendSas => match send_sas_native() {
            Ok(()) => ServiceIpcResponse {
                ok: true,
                message: "SendSAS dispatched".to_string(),
                active_session_id: valid_session_opt(state_ipc.active_session_id.load(Ordering::Relaxed)),
                worker_pid: nonzero_opt(state_ipc.worker_pid.load(Ordering::Relaxed)),
            },
            Err(e) => ServiceIpcResponse {
                ok: false,
                message: e.to_string(),
                active_session_id: None,
                worker_pid: None,
            },
        },
        ServiceIpcRequest::RestorePhysicalDisplays => match restore_physical_display_topology() {
            Ok(()) => ServiceIpcResponse {
                ok: true,
                message: "physical display topology restored".to_string(),
                active_session_id: valid_session_opt(state_ipc.active_session_id.load(Ordering::Relaxed)),
                worker_pid: nonzero_opt(state_ipc.worker_pid.load(Ordering::Relaxed)),
            },
            Err(e) => ServiceIpcResponse {
                ok: false,
                message: e.to_string(),
                active_session_id: None,
                worker_pid: None,
            },
        },
        ServiceIpcRequest::StopService => {
            info!("received trusted IPC StopService request; stopping {WINDOWS_SERVICE_NAME}");
            report_service_status(
                state_ipc.status_handle as SERVICE_STATUS_HANDLE,
                SERVICE_STOP_PENDING,
                0,
                5_000,
            );
            state_ipc.stop.store(true, Ordering::Relaxed);
            ServiceIpcResponse {
                ok: true,
                message: format!("stopping {WINDOWS_SERVICE_NAME}"),
                active_session_id: valid_session_opt(state_ipc.active_session_id.load(Ordering::Relaxed)),
                worker_pid: nonzero_opt(state_ipc.worker_pid.load(Ordering::Relaxed)),
            }
        }
    });

    report_service_status(handle, SERVICE_RUNNING, 0, 0);
    supervise_interactive_worker(&state);
    report_service_status(handle, SERVICE_STOPPED, 0, 0);
}

/// Core Session 0 supervisor loop:
/// - Tracks `WTSGetActiveConsoleSessionId()` across boot, login, lock, and user switch;
/// - Projects LocalSystem primary token into Session `N` (`CreateProcessAsUserW` + `winsta0\\default`);
/// - Supervises a companion interactive user-token `FluxDeskClipboardAgent` (`--clipboard-agent`)
///   so OLE / `CF_HDROP` clipboard operations execute natively under the logged-in user's token;
/// - Auto-respawns killed workers within <= 1s (well inside the 3s SLA) and restores physical displays
///   if the worker died abnormally with an active privacy screen sentinel.
fn supervise_interactive_worker(state: &Arc<ServiceRuntimeState>) {
    let exe_path = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            error!("failed to resolve service executable path: {err}");
            return;
        }
    };
    let worker_slot: Mutex<Option<ProjectedWorker>> = Mutex::new(None);
    let clipboard_agent_slot: Mutex<Option<ProjectedWorker>> = Mutex::new(None);
    let mut last_agent_spawn_err = Instant::now() - Duration::from_secs(10);

    while !state.stop.load(Ordering::Relaxed) {
        let console_sid = unsafe { WTSGetActiveConsoleSessionId() };
        state.active_session_id.store(console_sid, Ordering::Relaxed);
        let _ = state.session_changed.swap(false, Ordering::Relaxed);

        if let Ok(mut guard) = worker_slot.lock() {
            let need_respawn = match guard.as_ref() {
                None => console_sid != INVALID_SESSION_ID,
                Some(w) => w.session_id != console_sid || !w.is_alive(),
            };

            if need_respawn {
                if let Some(old) = guard.take() {
                    if !old.is_alive() {
                        warn!("FluxDeskHostWorker pid={} exited unexpectedly; checking display safety & respawning", old.pid);
                        if let Ok(paths) = FluxDeskPaths::discover() {
                            let _ = recover_displays_if_sentinel_present(&paths.config_dir);
                        }
                    }
                }
                state.worker_pid.store(0, Ordering::Relaxed);

                if console_sid != INVALID_SESSION_ID {
                    match spawn_system_token_projected_worker(&exe_path, console_sid) {
                        Ok(worker) => {
                            info!(
                                "spawned SYSTEM-projected FluxDeskHostWorker pid={} in Session {}",
                                worker.pid, worker.session_id
                            );
                            state.worker_pid.store(worker.pid, Ordering::Relaxed);
                            *guard = Some(worker);
                        }
                        Err(err) => {
                            error!("failed to spawn projected worker in Session {console_sid}: {err:#}");
                        }
                    }
                }
            }
        }

        // Supervise the companion interactive user-token clipboard agent across login/logout/switch.
        if let Ok(mut agent_guard) = clipboard_agent_slot.lock() {
            if console_sid == INVALID_SESSION_ID {
                agent_guard.take();
            } else if let Some((user_token, auth_luid)) = query_console_user_token(console_sid) {
                let agent_ok = agent_guard.as_ref().is_some_and(|a| {
                    a.session_id == console_sid
                        && a.auth_luid == Some(auth_luid)
                        && a.is_alive()
                });
                if agent_ok {
                    unsafe {
                        let _ = CloseHandle(user_token);
                    }
                } else {
                    if let Some(old) = agent_guard.take() {
                        if !old.is_alive() {
                            warn!(
                                "FluxDeskClipboardAgent pid={} exited; respawning for Session {}",
                                old.pid, console_sid
                            );
                        }
                    }
                    match spawn_user_token_clipboard_agent(
                        &exe_path,
                        console_sid,
                        user_token,
                        auth_luid,
                    ) {
                        Ok(agent) => {
                            info!(
                                "spawned user-token FluxDeskClipboardAgent pid={} in Session {}",
                                agent.pid, agent.session_id
                            );
                            *agent_guard = Some(agent);
                        }
                        Err(err) => {
                            if last_agent_spawn_err.elapsed() >= Duration::from_secs(5) {
                                last_agent_spawn_err = Instant::now();
                                warn!(
                                    "failed to spawn user-token FluxDeskClipboardAgent in Session {console_sid}: {err:#}"
                                );
                            }
                        }
                    }
                }
            } else {
                // No user is currently logged into the active console session (e.g., login screen).
                agent_guard.take();
            }
        }

        // 400 ms poll interval guarantees worker respawn well within the 3-second acceptance SLA,
        // while slicing into 100 ms steps keeps STOP response latency crisp.
        for _ in 0..4 {
            if state.stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    if let Ok(mut guard) = clipboard_agent_slot.lock() {
        guard.take();
    }
    if crate::ipc::send_host_worker_ipc_request(&crate::ipc::HostWorkerIpcRequest::Shutdown)
        .is_err()
    {
        let _ = crate::ipc::send_host_worker_ipc_request(
            &crate::ipc::HostWorkerIpcRequest::DisconnectIncomingHost,
        );
    }
    if let Ok(mut guard) = worker_slot.lock() {
        if let Some(worker) = guard.as_ref() {
            let _ = worker.wait_exit(Duration::from_millis(1_500));
        }
        guard.take();
    }
    state.worker_pid.store(0, Ordering::Relaxed);
}

unsafe fn bind_kill_on_close_job(process: HANDLE) -> HANDLE {
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if !job.is_null() {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            let _ = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            let _ = AssignProcessToJobObject(job, process);
        }
    }
    job
}

/// Query the logged-on interactive console user's primary token and logon `AuthenticationId` LUID
/// so user logout/login/fast-switch on the same Session ID is detected cleanly.
fn query_console_user_token(session_id: u32) -> Option<(HANDLE, (u32, i32))> {
    unsafe {
        let mut user_token: HANDLE = std::ptr::null_mut();
        if WTSQueryUserToken(session_id, &mut user_token) == 0 || user_token.is_null() {
            return None;
        }
        let mut stats: TOKEN_STATISTICS = std::mem::zeroed();
        let mut needed: u32 = 0;
        let ok = GetTokenInformation(
            user_token,
            TokenStatistics,
            &mut stats as *mut TOKEN_STATISTICS as *mut c_void,
            std::mem::size_of::<TOKEN_STATISTICS>() as u32,
            &mut needed,
        );
        if ok == 0 {
            let _ = CloseHandle(user_token);
            return None;
        }
        Some((
            user_token,
            (stats.AuthenticationId.LowPart, stats.AuthenticationId.HighPart),
        ))
    }
}

/// Launch `--clipboard-agent` inside Session `N` under the interactive user's own primary token
/// and user environment block (`%LOCALAPPDATA%`, `%USERPROFILE%`), bound to `KILL_ON_JOB_CLOSE`.
/// Takes ownership of `user_token` and always closes it before returning.
fn spawn_user_token_clipboard_agent(
    exe_path: &Path,
    session_id: u32,
    user_token: HANDLE,
    auth_luid: (u32, i32),
) -> Result<ProjectedWorker> {
    unsafe {
        let mut env_block: *mut c_void = std::ptr::null_mut();
        let has_env = CreateEnvironmentBlock(&mut env_block, user_token, 0) != 0
            && !env_block.is_null();
        let creation_flags = if has_env {
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT
        } else {
            CREATE_NO_WINDOW
        };

        let mut desktop = to_wide("winsta0\\default");
        let mut cmdline = to_wide(&clipboard_agent_cmdline(exe_path));
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

        let created = CreateProcessAsUserW(
            user_token,
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            creation_flags,
            if has_env { env_block } else { std::ptr::null() },
            std::ptr::null(),
            &si,
            &mut pi,
        );
        let create_err = GetLastError();
        if has_env {
            let _ = DestroyEnvironmentBlock(env_block);
        }
        let _ = CloseHandle(user_token);
        if created == 0 {
            bail!(
                "CreateProcessAsUserW(--clipboard-agent) failed for Session {session_id} (win32 error {create_err})"
            );
        }
        let _ = CloseHandle(pi.hThread);
        let job = bind_kill_on_close_job(pi.hProcess);

        Ok(ProjectedWorker {
            process: pi.hProcess,
            job,
            pid: pi.dwProcessId,
            session_id,
            auth_luid: Some(auth_luid),
        })
    }
}

/// Project Session 0 `LocalSystem` primary token into active console Session `N` (NOT
/// `WTSQueryUserToken`, which would downgrade to standard user and fail UAC/UIPI!) and
/// launch `FluxDeskHostWorker` bound to a `KILL_ON_JOB_CLOSE` Win32 Job Object.
fn spawn_system_token_projected_worker(exe_path: &Path, session_id: u32) -> Result<ProjectedWorker> {
    unsafe {
        let mut self_token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut self_token) == 0 {
            bail!("OpenProcessToken(GetCurrentProcess) failed");
        }

        let mut dup_token: HANDLE = std::ptr::null_mut();
        let dup_ok = DuplicateTokenEx(
            self_token,
            TOKEN_ALL_ACCESS,
            std::ptr::null(),
            SecurityIdentification,
            TokenPrimary,
            &mut dup_token,
        );
        let _ = CloseHandle(self_token);
        if dup_ok == 0 || dup_token.is_null() {
            bail!("DuplicateTokenEx(TokenPrimary) failed");
        }

        let mut sid = session_id;
        let set_ok = SetTokenInformation(
            dup_token,
            TokenSessionId,
            &mut sid as *mut u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if set_ok == 0 {
            let _ = CloseHandle(dup_token);
            bail!("SetTokenInformation(TokenSessionId={session_id}) failed");
        }

        let mut desktop = to_wide("winsta0\\default");
        let mut cmdline = to_wide(&service_worker_cmdline(exe_path));
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

        let created = CreateProcessAsUserW(
            dup_token,
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        );
        let _ = CloseHandle(dup_token);
        if created == 0 {
            bail!("CreateProcessAsUserW failed for Session {session_id}");
        }
        let _ = CloseHandle(pi.hThread);
        let job = bind_kill_on_close_job(pi.hProcess);

        Ok(ProjectedWorker {
            process: pi.hProcess,
            job,
            pid: pi.dwProcessId,
            session_id,
            auth_luid: None,
        })
    }
}

fn report_service_status(
    handle: SERVICE_STATUS_HANDLE,
    current_state: u32,
    win32_exit_code: u32,
    wait_hint: u32,
) {
    let controls_accepted = if current_state == SERVICE_START_PENDING {
        0
    } else {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: current_state,
        dwControlsAccepted: controls_accepted,
        dwWin32ExitCode: win32_exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint,
    };
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn valid_session_opt(sid: u32) -> Option<u32> {
    if sid == INVALID_SESSION_ID {
        None
    } else {
        Some(sid)
    }
}

fn nonzero_opt(v: u32) -> Option<u32> {
    if v == 0 { None } else { Some(v) }
}
