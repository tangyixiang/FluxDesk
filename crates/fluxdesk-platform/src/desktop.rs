use anyhow::Result;

/// Windows Named Pipe endpoint shared between Session 0 `FluxDeskService` and user-session hosts.
pub const SERVICE_IPC_PIPE_NAME: &str = r"\\.\pipe\FluxDeskServiceIpc";

/// Windows Named Pipe endpoint exposed by the active `FluxDeskHostWorker` daemon (whether hosted
/// by `FluxDeskService` or spawned in user mode by the portable GUI).
pub const HOST_WORKER_IPC_PIPE_NAME: &str = r"\\.\pipe\FluxDeskHostWorkerIpc";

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

    use anyhow::{Result, bail};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, FreeLibrary, GENERIC_READ, GENERIC_WRITE, GetLastError,
        HANDLE, HMODULE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, GetSidSubAuthority, GetSidSubAuthorityCount,
        GetTokenInformation, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
        WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    const DESKTOP_SWITCH_RIGHTS: u32 = 0x01FF; // DESKTOP_ALL_ACCESS subset safe for OpenInputDesktop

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
                bail!("OpenInputDesktop failed (requires SYSTEM/UIAccess to penetrate secure desktop)");
            }
            let name = query_desktop_name(hdesk);
            let ok = SetThreadDesktop(hdesk);
            let _ = CloseDesktop(hdesk);
            if ok == 0 {
                bail!("SetThreadDesktop failed for active input desktop");
            }
            Ok(name)
        }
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
