use std::path::Path;

use anyhow::Result;
use fluxdesk_core::{AppConfig, EasyTierPeer, IncomingHostSessionInfo, TransferRecord};
pub use fluxdesk_platform::{HOST_WORKER_IPC_PIPE_NAME, SERVICE_IPC_PIPE_NAME};
use serde::{Deserialize, Serialize};

/// Privileged commands accepted by Session 0 `FluxDeskService` over its hardened local Named Pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServiceIpcRequest {
    Ping,
    QueryStatus,
    SendSas,
    RestorePhysicalDisplays,
}

/// Response returned by Session 0 `FluxDeskService` over the local Named Pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceIpcResponse {
    pub ok: bool,
    pub message: String,
    pub active_session_id: Option<u32>,
    pub worker_pid: Option<u32>,
}

/// Live host daemon state synced from `FluxDeskHostWorker` to the Windows thin GUI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostWorkerState {
    pub config: AppConfig,
    pub easytier_running: bool,
    pub easytier_peers: Vec<EasyTierPeer>,
    pub incoming_host_session: Option<IncomingHostSessionInfo>,
    pub transfers: Vec<TransferRecord>,
    pub elevated_service: bool,
}

/// Control & state-sync commands accepted by `FluxDeskHostWorker` over `HOST_WORKER_IPC_PIPE_NAME`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostWorkerIpcRequest {
    Ping,
    GetState,
    SaveConfig { config: AppConfig },
    ToggleHost { enabled: bool },
    DisconnectIncomingHost,
    DisconnectEasyTier,
    ReconnectEasyTier,
}

/// Response returned by `FluxDeskHostWorker` over `HOST_WORKER_IPC_PIPE_NAME`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostWorkerIpcResponse {
    pub ok: bool,
    pub message: String,
    pub state: Option<HostWorkerState>,
}

/// Result of Windows Authenticode signature verification via `wintrust.dll!WinVerifyTrust`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthenticodeStatus {
    Trusted,
    Unsigned,
    Untrusted(i32),
}

/// Verify Authenticode digital signature status of an executable or DLL via `WinVerifyTrust`.
pub fn verify_pe_authenticode(path: &Path) -> AuthenticodeStatus {
    #[cfg(target_os = "windows")]
    {
        windows_ipc::verify_authenticode(path)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        AuthenticodeStatus::Unsigned
    }
}

/// Verify whether a connecting peer binary path belongs to the trusted FluxDesk installation
/// directory (preventing arbitrary untrusted processes from invoking SYSTEM IPC commands).
pub fn is_peer_binary_trusted(service_exe: &Path, peer_exe: &Path) -> bool {
    let (Ok(svc_canon), Ok(peer_canon)) = (
        std::fs::canonicalize(service_exe),
        std::fs::canonicalize(peer_exe),
    ) else {
        return false;
    };
    let Some(svc_dir) = svc_canon.parent() else {
        return false;
    };
    let Some(peer_dir) = peer_canon.parent() else {
        return false;
    };
    if svc_dir != peer_dir {
        return false;
    }
    peer_canon
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| {
            let lower = n.to_ascii_lowercase();
            lower.starts_with("fluxdesk") && lower.ends_with(".exe")
        })
        .unwrap_or(false)
}

/// Strict peer verification combining canonical install-dir path check + Authenticode trust:
/// tampered binaries are always rejected, and when the service binary itself is Authenticode-signed
/// every connecting peer must also carry a valid trusted signature.
pub fn verify_peer_binary_strict(service_exe: &Path, peer_exe: &Path) -> Result<()> {
    if !is_peer_binary_trusted(service_exe, peer_exe) {
        anyhow::bail!(
            "peer executable {} is outside trusted FluxDesk install directory",
            peer_exe.display()
        );
    }
    let peer_sig = verify_pe_authenticode(peer_exe);
    if let AuthenticodeStatus::Untrusted(code) = peer_sig {
        anyhow::bail!(
            "peer executable {} failed Authenticode verification (0x{:08x})",
            peer_exe.display(),
            code as u32
        );
    }
    if verify_pe_authenticode(service_exe) == AuthenticodeStatus::Trusted
        && peer_sig != AuthenticodeStatus::Trusted
    {
        anyhow::bail!(
            "unsigned peer executable {} rejected by signed FluxDeskService",
            peer_exe.display()
        );
    }
    Ok(())
}

/// Send a single privileged request to the running `FluxDeskService` Named Pipe.
pub fn send_ipc_request(req: &ServiceIpcRequest) -> Result<ServiceIpcResponse> {
    #[cfg(target_os = "windows")]
    {
        let payload = serde_json::to_vec(req)?;
        let raw = fluxdesk_platform::send_pipe_json_request(&payload)?;
        let resp: ServiceIpcResponse = serde_json::from_slice(&raw)?;
        Ok(resp)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = req;
        anyhow::bail!("Windows Named Pipe IPC is only supported on Windows")
    }
}

/// Send a control or state-query request to the active `FluxDeskHostWorker` Named Pipe.
pub fn send_host_worker_ipc_request(req: &HostWorkerIpcRequest) -> Result<HostWorkerIpcResponse> {
    #[cfg(target_os = "windows")]
    {
        let payload = serde_json::to_vec(req)?;
        let raw = fluxdesk_platform::send_pipe_json_request_to(HOST_WORKER_IPC_PIPE_NAME, &payload)?;
        let resp: HostWorkerIpcResponse = serde_json::from_slice(&raw)?;
        Ok(resp)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = req;
        anyhow::bail!("Windows Named Pipe IPC is only supported on Windows")
    }
}

#[cfg(target_os = "windows")]
pub mod windows_ipc {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use anyhow::{Result, bail};
    use tracing::{info, warn};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_PIPE_CONNECTED, FreeLibrary, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
        LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    use super::{
        AuthenticodeStatus, HOST_WORKER_IPC_PIPE_NAME, HostWorkerIpcRequest,
        HostWorkerIpcResponse, SERVICE_IPC_PIPE_NAME, ServiceIpcRequest, ServiceIpcResponse,
        verify_peer_binary_strict,
    };

    // Strict DACL: LocalSystem (SY) full access, Builtin Administrators (BA) full access,
    // Authenticated interactive users (AU) read/write only — blocks Network & Anonymous SIDs.
    const IPC_PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)";
    const SDDL_REVISION_1: u32 = 1;
    const WTD_UI_NONE: u32 = 2;
    const WTD_REVOKE_NONE: u32 = 0;
    const WTD_CHOICE_FILE: u32 = 1;
    const WTD_STATEACTION_VERIFY: u32 = 1;
    const WTD_STATEACTION_CLOSE: u32 = 2;
    const TRUST_E_NOSIGNATURE: i32 = 0x800B_0100u32 as i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // WINTRUST_ACTION_GENERIC_VERIFY_V2: {00AAC56B-CD44-11d0-8CC2-00C04FC295EE}
    const WINTRUST_ACTION_GENERIC_VERIFY_V2: Guid = Guid {
        data1: 0x00AA_C56B,
        data2: 0xCD44,
        data3: 0x11d0,
        data4: [0x8C, 0xC2, 0x00, 0xC0, 0x4F, 0xC2, 0x95, 0xEE],
    };

    #[repr(C)]
    struct WintrustFileInfo {
        cb_struct: u32,
        pcwsz_file_path: *const u16,
        h_file: HANDLE,
        pg_known_subject: *mut Guid,
    }

    #[repr(C)]
    struct WintrustData {
        cb_struct: u32,
        p_policy_callback_data: *mut c_void,
        p_sip_client_data: *mut c_void,
        dw_ui_choice: u32,
        fdw_revocation_checks: u32,
        dw_union_choice: u32,
        p_file: *mut WintrustFileInfo,
        dw_state_action: u32,
        h_wvt_state_data: HANDLE,
        pwsz_url_reference: *const u16,
        dw_prov_flags: u32,
        dw_ui_context: u32,
        p_signature_settings: *mut c_void,
    }

    type WinVerifyTrustFn = unsafe extern "system" fn(HANDLE, *mut Guid, *mut WintrustData) -> i32;

    pub fn verify_authenticode(path: &Path) -> AuthenticodeStatus {
        let _ = OPEN_EXISTING;
        let _ = FILE_ATTRIBUTE_NORMAL;
        let dll_w: Vec<u16> = "wintrust.dll\0".encode_utf16().collect();
        let hmod = unsafe { LoadLibraryW(dll_w.as_ptr()) };
        if hmod.is_null() {
            return AuthenticodeStatus::Unsigned;
        }
        let proc = unsafe { GetProcAddress(hmod, b"WinVerifyTrust\0".as_ptr()) };
        let Some(sym) = proc else {
            unsafe {
                let _ = FreeLibrary(hmod);
            }
            return AuthenticodeStatus::Unsigned;
        };
        let win_verify_trust: WinVerifyTrustFn = unsafe { std::mem::transmute(sym) };

        let wide_path: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut file_info = WintrustFileInfo {
            cb_struct: std::mem::size_of::<WintrustFileInfo>() as u32,
            pcwsz_file_path: wide_path.as_ptr(),
            h_file: std::ptr::null_mut(),
            pg_known_subject: std::ptr::null_mut(),
        };
        let mut wt_data = WintrustData {
            cb_struct: std::mem::size_of::<WintrustData>() as u32,
            p_policy_callback_data: std::ptr::null_mut(),
            p_sip_client_data: std::ptr::null_mut(),
            dw_ui_choice: WTD_UI_NONE,
            fdw_revocation_checks: WTD_REVOKE_NONE,
            dw_union_choice: WTD_CHOICE_FILE,
            p_file: &mut file_info,
            dw_state_action: WTD_STATEACTION_VERIFY,
            h_wvt_state_data: std::ptr::null_mut(),
            pwsz_url_reference: std::ptr::null(),
            dw_prov_flags: 0,
            dw_ui_context: 0,
            p_signature_settings: std::ptr::null_mut(),
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let status = unsafe {
            win_verify_trust(INVALID_HANDLE_VALUE, &mut action, &mut wt_data)
        };
        wt_data.dw_state_action = WTD_STATEACTION_CLOSE;
        unsafe {
            let _ = win_verify_trust(INVALID_HANDLE_VALUE, &mut action, &mut wt_data);
            let _ = FreeLibrary(hmod);
        }

        match status {
            0 => AuthenticodeStatus::Trusted,
            TRUST_E_NOSIGNATURE => AuthenticodeStatus::Unsigned,
            other => AuthenticodeStatus::Untrusted(other),
        }
    }

    /// Spawn the hardened Named Pipe IPC server loop inside Session 0 `FluxDeskService`.
    pub fn spawn_ipc_server<F>(
        stop: Arc<AtomicBool>,
        handler: F,
    ) -> std::io::Result<std::thread::JoinHandle<()>>
    where
        F: Fn(ServiceIpcRequest) -> ServiceIpcResponse + Send + Sync + 'static,
    {
        spawn_json_pipe_server(
            SERVICE_IPC_PIPE_NAME,
            "fluxdesk-service-ipc",
            true,
            stop,
            handler,
            |msg| ServiceIpcResponse {
                ok: false,
                message: msg,
                active_session_id: None,
                worker_pid: None,
            },
        )
    }

    /// Spawn the hardened Named Pipe IPC server loop inside `FluxDeskHostWorker` (both LocalSystem
    /// service-hosted workers and portable user-session workers).
    pub fn spawn_host_worker_ipc_server<F>(
        stop: Arc<AtomicBool>,
        handler: F,
    ) -> std::io::Result<std::thread::JoinHandle<()>>
    where
        F: Fn(HostWorkerIpcRequest) -> HostWorkerIpcResponse + Send + Sync + 'static,
    {
        spawn_json_pipe_server(
            HOST_WORKER_IPC_PIPE_NAME,
            "fluxdesk-host-worker-ipc",
            fluxdesk_platform::is_running_as_system(),
            stop,
            handler,
            |msg| HostWorkerIpcResponse {
                ok: false,
                message: msg,
                state: None,
            },
        )
    }

    fn spawn_json_pipe_server<Req, Resp, F, E>(
        pipe_name: &'static str,
        thread_name: &'static str,
        use_system_dacl: bool,
        stop: Arc<AtomicBool>,
        handler: F,
        error_resp: E,
    ) -> std::io::Result<std::thread::JoinHandle<()>>
    where
        Req: serde::de::DeserializeOwned,
        Resp: serde::Serialize,
        F: Fn(Req) -> Resp + Send + Sync + 'static,
        E: Fn(String) -> Resp + Send + Sync + 'static,
    {
        let service_exe = std::env::current_exe()?;
        std::thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                info!("hardened IPC listening on {pipe_name}");
                while !stop.load(Ordering::Relaxed) {
                    let Ok(pipe) = create_hardened_pipe(pipe_name, use_system_dacl) else {
                        std::thread::sleep(std::time::Duration::from_millis(250));
                        continue;
                    };
                    let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) };
                    let err = unsafe { GetLastError() };
                    if connected == 0 && err != ERROR_PIPE_CONNECTED {
                        unsafe {
                            let _ = CloseHandle(pipe);
                        }
                        continue;
                    }

                    let resp = match verify_pipe_peer(pipe, &service_exe) {
                        Ok(()) => handle_connected_client(pipe, &handler, &error_resp),
                        Err(reason) => {
                            warn!("rejected untrusted IPC peer on {pipe_name}: {reason}");
                            error_resp(format!("untrusted IPC client rejected: {reason}"))
                        }
                    };

                    if let Ok(bytes) = serde_json::to_vec(&resp) {
                        let mut written = 0u32;
                        unsafe {
                            let _ = WriteFile(
                                pipe,
                                bytes.as_ptr(),
                                bytes.len() as u32,
                                &mut written,
                                std::ptr::null_mut(),
                            );
                        }
                    }

                    unsafe {
                        let _ = DisconnectNamedPipe(pipe);
                        let _ = CloseHandle(pipe);
                    }
                }
            })
    }

    fn handle_connected_client<Req, Resp, F, E>(pipe: HANDLE, handler: &F, error_resp: &E) -> Resp
    where
        Req: serde::de::DeserializeOwned,
        F: Fn(Req) -> Resp,
        E: Fn(String) -> Resp,
    {
        let mut buf = vec![0u8; 65_536];
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                pipe,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            return error_resp("empty IPC request".to_string());
        }
        match serde_json::from_slice::<Req>(&buf[..read as usize]) {
            Ok(req) => handler(req),
            Err(e) => error_resp(format!("malformed IPC request: {e}")),
        }
    }

    fn verify_pipe_peer(pipe: HANDLE, service_exe: &PathBuf) -> Result<()> {
        let mut pid: u32 = 0;
        if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) } == 0 || pid == 0 {
            bail!("GetNamedPipeClientProcessId failed");
        }
        let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if proc_handle.is_null() {
            bail!("OpenProcess({pid}) denied");
        }
        let mut path_buf = vec![0u16; 1024];
        let mut len = path_buf.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(proc_handle, 0, path_buf.as_mut_ptr(), &mut len)
        };
        unsafe {
            let _ = CloseHandle(proc_handle);
        }
        if ok == 0 || len == 0 {
            bail!("QueryFullProcessImageNameW failed for pid {pid}");
        }
        let peer_path = PathBuf::from(String::from_utf16_lossy(&path_buf[..len as usize]));
        verify_peer_binary_strict(service_exe, &peer_path)?;
        Ok(())
    }

    fn create_hardened_pipe(pipe_name: &str, use_system_dacl: bool) -> Result<HANDLE> {
        let wide_name: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: *mut c_void = std::ptr::null_mut();
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 0,
        };
        let sa_ptr = if use_system_dacl {
            let wide_sddl: Vec<u16> = IPC_PIPE_SDDL
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut sd_size = 0u32;
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide_sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    &mut sd_size,
                )
            };
            if ok == 0 || sd.is_null() {
                bail!("ConvertStringSecurityDescriptorToSecurityDescriptorW failed");
            }
            sa.lpSecurityDescriptor = sd;
            &sa as *const SECURITY_ATTRIBUTES
        } else {
            std::ptr::null()
        };

        let pipe = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                65_536,
                65_536,
                0,
                sa_ptr,
            )
        };
        if !sd.is_null() {
            unsafe {
                let _ = LocalFree(sd);
            }
        }
        if pipe.is_null() || pipe == INVALID_HANDLE_VALUE {
            bail!("CreateNamedPipeW failed for {pipe_name}");
        }
        Ok(pipe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_message_serialization_roundtrip_and_peer_trust_check() {
        let req = ServiceIpcRequest::SendSas;
        let json = serde_json::to_string(&req).unwrap();
        let parsed: ServiceIpcRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, req);

        let worker_req = HostWorkerIpcRequest::ToggleHost { enabled: true };
        let worker_json = serde_json::to_string(&worker_req).unwrap();
        let worker_parsed: HostWorkerIpcRequest = serde_json::from_str(&worker_json).unwrap();
        assert_eq!(worker_parsed, worker_req);

        let worker_resp = HostWorkerIpcResponse {
            ok: true,
            message: "ok".to_string(),
            state: Some(HostWorkerState {
                config: AppConfig::default(),
                easytier_running: false,
                easytier_peers: Vec::new(),
                incoming_host_session: None,
                transfers: Vec::new(),
                elevated_service: true,
            }),
        };
        let resp_json = serde_json::to_string(&worker_resp).unwrap();
        let resp_parsed: HostWorkerIpcResponse = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(resp_parsed, worker_resp);

        // Non-existent paths must always be rejected
        assert!(!is_peer_binary_trusted(
            Path::new("C:/nonexistent/fluxdesk-cli.exe"),
            Path::new("C:/other/evil.exe"),
        ));

        #[cfg(target_os = "windows")]
        {
            assert_eq!(
                verify_pe_authenticode(Path::new(r"C:\Windows\System32\kernel32.dll")),
                AuthenticodeStatus::Trusted
            );
            assert_ne!(
                verify_pe_authenticode(Path::new(r"C:\nonexistent\missing.exe")),
                AuthenticodeStatus::Trusted
            );
        }
    }
}
