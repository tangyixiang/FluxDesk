use std::path::Path;

use anyhow::Result;

/// Windows Named Pipe endpoint shared between Session 0 `FluxDeskService` and user-session hosts.
pub const SERVICE_IPC_PIPE_NAME: &str = r"\\.\pipe\FluxDeskServiceIpc";

/// Windows Named Pipe endpoint exposed by the active `FluxDeskHostWorker` daemon (whether hosted
/// by `FluxDeskService` or spawned in user mode by the portable GUI).
pub const HOST_WORKER_IPC_PIPE_NAME: &str = r"\\.\pipe\FluxDeskHostWorkerIpc";

/// Windows Named Pipe endpoint bridging `LocalSystem` `FluxDeskHostWorker` with the interactive
/// user-token `FluxDeskClipboardAgent` so clipboard OLE/CF_HDROP runs natively under the user's
/// logon session and security token.
pub const CLIPBOARD_AGENT_IPC_PIPE_NAME: &str = r"\\.\pipe\FluxDeskClipboardIpc";

/// Strict Named Pipe DACL shared across local FluxDesk IPC servers:
/// LocalSystem (SY) full access, Builtin Administrators (BA) full access,
/// Authenticated interactive users (AU) read/write only (blocks Network & Anonymous SIDs).
pub const IPC_PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)";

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
        windows_impl::verify_authenticode(path)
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

/// Verify that the connected client on a Windows Named Pipe handle is a trusted FluxDesk binary
/// from the same installation directory (and valid Authenticode signature when applicable).
#[cfg(target_os = "windows")]
pub fn verify_named_pipe_peer(pipe_handle: *mut std::ffi::c_void, service_exe: &Path) -> Result<()> {
    windows_impl::verify_pipe_peer(pipe_handle, service_exe)
}

/// Execute `f` with an optional hardened `SECURITY_ATTRIBUTES` pointer built from `IPC_PIPE_SDDL`,
/// freeing the Windows security descriptor cleanly before returning.
#[cfg(target_os = "windows")]
pub fn with_ipc_pipe_security_attributes<T>(
    use_system_dacl: bool,
    f: impl FnOnce(*mut std::ffi::c_void) -> Result<T>,
) -> Result<T> {
    windows_impl::with_pipe_security_attributes(use_system_dacl, f)
}

/// Returns `true` when the current process is executing under the Windows `LocalSystem`
/// (`NT AUTHORITY\SYSTEM`) security context (or root on Unix/macOS).
pub fn is_running_as_system() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_impl::is_local_system()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Bind the calling thread to the currently active interactive input desktop
/// (`Default` or `Winlogon` secure desktop during UAC / Lock Screen / Login Screen).
/// Returns the active desktop name when successfully queried.
pub fn attach_thread_to_active_input_desktop() -> Result<Option<String>> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::attach_input_desktop()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(None)
    }
}

/// Bind the calling thread explicitly to the interactive user `Default` desktop (`WinSta0\Default`).
/// Used by clipboard sync threads so they never linger on `Winlogon` or a stale desktop handle
/// after lock/unlock transitions under `LocalSystem`.
pub fn attach_thread_to_default_desktop() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::attach_default_desktop()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

/// Execute `f` while temporarily impersonating the active interactive console user's token when
/// running as Windows `LocalSystem`. On non-Windows or standard user sessions this invokes `f`
/// directly. Always reverts to self before returning, even on panic.
pub fn with_active_console_user_impersonation<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "windows")]
    {
        windows_impl::with_console_user_impersonation(f)
    }
    #[cfg(not(target_os = "windows"))]
    {
        f()
    }
}

/// Query whether the OS is currently displaying a secure desktop (`Winlogon` / UAC / Lock Screen).
pub fn is_secure_desktop_active() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_impl::is_winlogon_desktop_active()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Query whether Windows UIPI will silently block `SendInput` from this process
/// because the active foreground window belongs to a higher-integrity (elevated) process.
pub fn is_foreground_window_uipi_blocked() -> bool {
    #[cfg(target_os = "windows")]
    {
        if is_running_as_system() {
            return false;
        }
        if windows_impl::is_winlogon_desktop_active() {
            return true;
        }
        windows_impl::is_foreground_window_elevated_above_self()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Trigger the Windows Secure Attention Sequence (`Ctrl+Alt+Del`) via `sas.dll!SendSAS(FALSE)`.
/// Succeeds when executed in a LocalSystem service or signed UIAccess process with SAS policy enabled.
pub fn send_sas_native() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::invoke_send_sas()
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("SendSAS is only supported on Windows")
    }
}

/// Send a JSON request over a local Windows Named Pipe and return the raw JSON response bytes.
pub fn send_pipe_json_request_to(pipe_name: &str, payload: &[u8]) -> Result<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::send_pipe_request(pipe_name, payload)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (pipe_name, payload);
        anyhow::bail!("Windows Named Pipe IPC is only supported on Windows")
    }
}

/// Send a JSON request over the hardened `FluxDeskService` local Named Pipe and return the raw
/// JSON response bytes. Shared by both `fluxdesk-service` and user-session `fluxdesk-core` hosts.
pub fn send_pipe_json_request(payload: &[u8]) -> Result<Vec<u8>> {
    send_pipe_json_request_to(SERVICE_IPC_PIPE_NAME, payload)
}

/// Trigger `Ctrl+Alt+Del` (`SendSAS`) directly when executing under LocalSystem, or automatically
/// delegate to `FluxDeskService` via Named Pipe IPC when running in an interactive user session.
pub fn dispatch_sas_native_or_ipc() -> Result<()> {
    if is_running_as_system() {
        return send_sas_native();
    }
    #[cfg(target_os = "windows")]
    {
        let raw = send_pipe_json_request(br#"{"op":"send_sas"}"#)?;
        #[derive(serde::Deserialize)]
        struct Resp {
            ok: bool,
            message: String,
        }
        let parsed: Resp = serde_json::from_slice(&raw)?;
        if parsed.ok {
            Ok(())
        } else {
            anyhow::bail!("service SendSAS rejected: {}", parsed.message)
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("SendSAS is only supported on Windows")
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use anyhow::{Result, bail};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, FreeLibrary, GENERIC_READ, GENERIC_WRITE, GetLastError,
        HANDLE, HMODULE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, GetSidSubAuthority, GetSidSubAuthorityCount,
        GetTokenInformation, ImpersonateLoggedOnUser, RevertToSelf, SECURITY_ATTRIBUTES,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel, WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows_sys::Win32::System::RemoteDesktop::{
        WTSGetActiveConsoleSessionId, WTSQueryUserToken,
    };
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenDesktopW, OpenInputDesktop,
        SetThreadDesktop, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::{AuthenticodeStatus, IPC_PIPE_SDDL, verify_peer_binary_strict};

    const DESKTOP_SWITCH_RIGHTS: u32 = 0x01FF; // DESKTOP_ALL_ACCESS subset safe for OpenInputDesktop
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
        let status = unsafe { win_verify_trust(INVALID_HANDLE_VALUE, &mut action, &mut wt_data) };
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

    pub fn verify_pipe_peer(pipe: HANDLE, service_exe: &Path) -> Result<()> {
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
        verify_peer_binary_strict(service_exe, &peer_path)
    }

    pub fn with_pipe_security_attributes<T>(
        use_system_dacl: bool,
        f: impl FnOnce(*mut c_void) -> Result<T>,
    ) -> Result<T> {
        if !use_system_dacl {
            return f(std::ptr::null_mut());
        }
        let wide_sddl: Vec<u16> = IPC_PIPE_SDDL
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut sd: *mut c_void = std::ptr::null_mut();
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
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let result = f(&mut sa as *mut SECURITY_ATTRIBUTES as *mut c_void);
        unsafe {
            let _ = LocalFree(sd);
        }
        result
    }

    pub fn is_local_system() -> bool {
        unsafe {
            let mut sid_buf = [0u8; 68];
            let mut sid_len = sid_buf.len() as u32;
            if CreateWellKnownSid(
                WinLocalSystemSid,
                std::ptr::null_mut(),
                sid_buf.as_mut_ptr() as *mut c_void,
                &mut sid_len,
            ) == 0
            {
                return false;
            }
            let mut is_member: i32 = 0;
            if CheckTokenMembership(
                std::ptr::null_mut(),
                sid_buf.as_mut_ptr() as *mut c_void,
                &mut is_member,
            ) == 0
            {
                return false;
            }
            is_member != 0
        }
    }

    pub fn query_desktop_name(hdesk: *mut c_void) -> Option<String> {
        let mut buf = [0u16; 128];
        let mut needed: u32 = 0;
        let ok = unsafe {
            GetUserObjectInformationW(
                hdesk,
                UOI_NAME,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * 2) as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    pub fn is_winlogon_desktop_active() -> bool {
        unsafe {
            let hdesk = OpenInputDesktop(0, 0, 0x0001 /* DESKTOP_READOBJECTS */);
            if hdesk.is_null() {
                // On unprivileged user processes, OpenInputDesktop returns ACCESS_DENIED precisely
                // when Windows has switched to the protected Winlogon/UAC secure desktop.
                return true;
            }
            let name = query_desktop_name(hdesk);
            let _ = CloseDesktop(hdesk);
            name.as_deref()
                .map(|n| n.eq_ignore_ascii_case("Winlogon"))
                .unwrap_or(false)
        }
    }

    unsafe fn token_integrity_rid(token: HANDLE) -> Option<u32> {
        let mut needed: u32 = 0;
        let _ = unsafe {
            GetTokenInformation(token, TokenIntegrityLevel, std::ptr::null_mut(), 0, &mut needed)
        };
        if needed == 0 || needed > 4096 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                buf.as_mut_ptr() as *mut c_void,
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return None;
        }
        let label = unsafe { &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
        if label.Label.Sid.is_null() {
            return None;
        }
        let sub_count_ptr = unsafe { GetSidSubAuthorityCount(label.Label.Sid) };
        if sub_count_ptr.is_null() {
            return None;
        }
        let sub_count = unsafe { *sub_count_ptr } as u32;
        if sub_count == 0 {
            return None;
        }
        let rid_ptr = unsafe { GetSidSubAuthority(label.Label.Sid, sub_count - 1) };
        if rid_ptr.is_null() {
            return None;
        }
        Some(unsafe { *rid_ptr })
    }

    pub fn is_foreground_window_elevated_above_self() -> bool {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                return false;
            }
            let mut fg_pid: u32 = 0;
            let _ = GetWindowThreadProcessId(hwnd, &mut fg_pid);
            if fg_pid == 0 || fg_pid == std::process::id() {
                return false;
            }

            let mut self_token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token) == 0 {
                return false;
            }
            let self_rid = token_integrity_rid(self_token);
            let _ = CloseHandle(self_token);
            let Some(self_rid) = self_rid else {
                return false;
            };

            let fg_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, fg_pid);
            if fg_proc.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut fg_token: HANDLE = std::ptr::null_mut();
            let tok_ok = OpenProcessToken(fg_proc, TOKEN_QUERY, &mut fg_token);
            let tok_err = GetLastError();
            let _ = CloseHandle(fg_proc);
            if tok_ok == 0 {
                return tok_err == ERROR_ACCESS_DENIED;
            }
            let fg_rid = token_integrity_rid(fg_token);
            let _ = CloseHandle(fg_token);
            fg_rid.is_some_and(|rid| rid > self_rid)
        }
    }

    pub fn attach_input_desktop() -> Result<Option<String>> {
        unsafe {
            let hdesk = OpenInputDesktop(0, 0, DESKTOP_SWITCH_RIGHTS);
            if hdesk.is_null() {
                bail!(
                    "OpenInputDesktop failed (GetLastError={}, requires SYSTEM/UIAccess to penetrate secure desktop)",
                    GetLastError()
                );
            }
            let name = query_desktop_name(hdesk);
            let ok = SetThreadDesktop(hdesk);
            let err = GetLastError();
            let _ = CloseDesktop(hdesk);
            if ok == 0 {
                bail!("SetThreadDesktop failed for active input desktop (GetLastError={err})");
            }
            Ok(name)
        }
    }

    pub fn attach_default_desktop() -> Result<()> {
        unsafe {
            let cur = GetThreadDesktop(GetCurrentThreadId());
            if !cur.is_null()
                && query_desktop_name(cur)
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case("Default"))
            {
                return Ok(());
            }
            let wide: Vec<u16> = "Default\0".encode_utf16().collect();
            let hdesk = OpenDesktopW(wide.as_ptr(), 0, 0, DESKTOP_SWITCH_RIGHTS);
            if hdesk.is_null() {
                bail!(
                    "OpenDesktopW(Default) failed (GetLastError={})",
                    GetLastError()
                );
            }
            let ok = SetThreadDesktop(hdesk);
            let err = GetLastError();
            let _ = CloseDesktop(hdesk);
            if ok == 0 {
                bail!("SetThreadDesktop(Default) failed (GetLastError={err})");
            }
            Ok(())
        }
    }

    struct ConsoleUserImpersonationGuard {
        token: HANDLE,
        impersonating: bool,
    }

    impl Drop for ConsoleUserImpersonationGuard {
        fn drop(&mut self) {
            unsafe {
                if self.impersonating {
                    let _ = RevertToSelf();
                }
                if !self.token.is_null() {
                    let _ = CloseHandle(self.token);
                }
            }
        }
    }

    pub fn with_console_user_impersonation<T>(f: impl FnOnce() -> T) -> T {
        if !is_local_system() {
            return f();
        }
        let guard = unsafe {
            let sid = WTSGetActiveConsoleSessionId();
            if sid == 0xFFFF_FFFF {
                None
            } else {
                let mut token: HANDLE = std::ptr::null_mut();
                if WTSQueryUserToken(sid, &mut token) != 0 && !token.is_null() {
                    if ImpersonateLoggedOnUser(token) != 0 {
                        Some(ConsoleUserImpersonationGuard {
                            token,
                            impersonating: true,
                        })
                    } else {
                        let _ = CloseHandle(token);
                        None
                    }
                } else {
                    None
                }
            }
        };
        let result = f();
        drop(guard);
        result
    }

    pub fn invoke_send_sas() -> Result<()> {
        let dll_name: Vec<u16> = "sas.dll\0".encode_utf16().collect();
        let hmod: HMODULE = unsafe { LoadLibraryW(dll_name.as_ptr()) };
        if hmod.is_null() {
            bail!("failed to load sas.dll");
        }
        let proc = unsafe { GetProcAddress(hmod, b"SendSAS\0".as_ptr()) };
        let Some(func_ptr) = proc else {
            unsafe {
                FreeLibrary(hmod);
            }
            bail!("SendSAS export missing in sas.dll");
        };
        let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(func_ptr) };
        unsafe {
            // AsUser = FALSE (0) executes SAS from LocalSystem service context cleanly.
            send_sas(0);
            FreeLibrary(hmod);
        }
        Ok(())
    }

    pub fn send_pipe_request(pipe_name: &str, payload: &[u8]) -> Result<Vec<u8>> {
        let wide_name: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            bail!("FluxDeskService IPC pipe unavailable (is FluxDeskService running?)");
        }

        let mut written = 0u32;
        let write_ok = unsafe {
            WriteFile(
                handle,
                payload.as_ptr(),
                payload.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if write_ok == 0 {
            unsafe {
                let _ = CloseHandle(handle);
            }
            bail!("failed to write request to FluxDeskService IPC pipe");
        }

        let mut buf = vec![0u8; 65_536];
        let mut read = 0u32;
        let read_ok = unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        unsafe {
            let _ = CloseHandle(handle);
        }
        if read_ok == 0 || read == 0 {
            bail!("failed to read response from local IPC pipe {pipe_name}");
        }
        buf.truncate(read as usize);
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_privilege_queries_execute_safely() {
        let _ = is_running_as_system();
        let _ = is_secure_desktop_active();
    }
}
