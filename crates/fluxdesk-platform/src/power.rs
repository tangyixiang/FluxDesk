use anyhow::Result;
use fluxdesk_proto::PowerActionKind;

#[cfg(target_os = "windows")]
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

/// Lightweight RAII timer-resolution guard raising Windows system timer granularity to 1 ms
/// for low-jitter client audio scheduling without preventing display sleep.
pub struct TimerResolutionGuard {
    #[cfg(target_os = "windows")]
    timer_period_set: bool,
}

impl TimerResolutionGuard {
    pub fn acquire() -> Self {
        #[cfg(target_os = "windows")]
        {
            let timer_period_set = unsafe { timeBeginPeriod(1) } == 0;
            Self { timer_period_set }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self {}
        }
    }
}

impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if self.timer_period_set {
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// RAII power & timer-resolution guard that prevents the host OS from entering idle display or
/// system sleep and raises Windows timer resolution to 1ms while hosting an active stream.
/// - Windows: `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)` + `timeBeginPeriod(1)`
/// - macOS: `IOPMAssertionCreateWithName` (`PreventUserIdleDisplaySleep`)
pub struct HostPowerGuard {
    #[cfg(target_os = "windows")]
    active: bool,
    #[cfg(target_os = "windows")]
    timer_period_set: bool,
    #[cfg(target_os = "macos")]
    assertion_id: u32,
}

/// Actively wake a sleeping display (e.g. when a remote session arrives while the host display
/// has powered down after idle/lock). Returns `true` if the OS accepted the wake request.
pub fn wake_display(reason: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_iokit::declare_user_activity_wake(reason)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = reason;
        use windows_sys::Win32::System::Power::{
            ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        unsafe { SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) != 0 }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = reason;
        false
    }
}

/// Returns `true` when the primary display is currently powered down / asleep.
pub fn is_display_asleep() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_iokit::is_main_display_asleep()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Returns `true` when the OS interactive desktop is currently locked.
pub fn is_screen_locked() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_iokit::is_session_screen_locked()
    }
    #[cfg(target_os = "windows")]
    {
        crate::is_secure_desktop_active()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// Execute a host power action (reboot, shutdown, or lock screen) using native OS APIs.
pub fn execute_power_action(action: PowerActionKind) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_power::execute_power_action(action)
    }
    #[cfg(target_os = "macos")]
    {
        macos_power::execute_power_action(action)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = action;
        anyhow::bail!("power actions are not implemented on this OS")
    }
}

/// Query whether FluxDesk GUI login autostart is currently enabled for the current user.
pub fn is_autostart_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_power::is_autostart_enabled()
    }
    #[cfg(target_os = "macos")]
    {
        macos_power::is_autostart_enabled()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// Enable or disable FluxDesk GUI login autostart (`HKCU\...\Run` on Windows, LaunchAgent on macOS).
pub fn set_autostart_enabled(enabled: bool) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_power::set_autostart_enabled(enabled)
    }
    #[cfg(target_os = "macos")]
    {
        macos_power::set_autostart_enabled(enabled)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = enabled;
        anyhow::bail!("autostart management is not implemented on this OS")
    }
}

impl HostPowerGuard {
    pub fn acquire(reason: &str) -> Self {
        #[cfg(target_os = "windows")]
        {
            let _ = reason;
            use windows_sys::Win32::System::Power::{
                ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
            };
            let prev = unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)
            };
            let timer_period_set = unsafe { timeBeginPeriod(1) } == 0;
            Self {
                active: prev != 0,
                timer_period_set,
            }
        }
        #[cfg(target_os = "macos")]
        {
            // PreventUserIdleDisplaySleep alone does not wake an already-sleeping display;
            // declare user activity first so locked/sleeping Macs light up their compositor.
            let _ = macos_iokit::declare_user_activity_wake(reason);
            let assertion_id = macos_iokit::acquire_display_sleep_assertion(reason).unwrap_or(0);
            Self { assertion_id }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = reason;
            Self {}
        }
    }
}

impl Drop for HostPowerGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if self.timer_period_set {
                unsafe {
                    let _ = timeEndPeriod(1);
                }
            }
            if self.active {
                use windows_sys::Win32::System::Power::{ES_CONTINUOUS, SetThreadExecutionState};
                unsafe {
                    let _ = SetThreadExecutionState(ES_CONTINUOUS);
                }
            }
        }
        #[cfg(target_os = "macos")]
        if self.assertion_id != 0 {
            macos_iokit::release_assertion(self.assertion_id);
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_iokit {
    use std::ffi::{CString, c_void};
    use std::sync::atomic::{AtomicU32, Ordering};

    type CFStringRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFTypeRef = *const c_void;
    type CFTypeID = usize;
    type IOPMAssertionLevel = u32;
    type IOPMAssertionID = u32;
    type IOReturn = i32;

    const K_IOPM_ASSERTION_LEVEL_ON: IOPMAssertionLevel = 255;
    const K_IOPM_USER_ACTIVE_LOCAL: u32 = 0;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    static WAKE_ASSERTION_ID: AtomicU32 = AtomicU32::new(0);

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const i8,
            encoding: u32,
        ) -> CFStringRef;
        fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFBooleanGetTypeID() -> CFTypeID;
        fn CFBooleanGetValue(boolean: CFTypeRef) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayIsAsleep(display: u32) -> u32;
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            assertion_level: IOPMAssertionLevel,
            assertion_name: CFStringRef,
            assertion_id: *mut IOPMAssertionID,
        ) -> IOReturn;
        fn IOPMAssertionDeclareUserActivity(
            assertion_name: CFStringRef,
            user_type: u32,
            assertion_id: *mut IOPMAssertionID,
        ) -> IOReturn;
        fn IOPMAssertionRelease(assertion_id: IOPMAssertionID) -> IOReturn;
    }

    pub fn declare_user_activity_wake(reason: &str) -> bool {
        let Ok(reason_c) = CString::new(reason) else {
            return false;
        };
        unsafe {
            let cf_name = CFStringCreateWithCString(
                std::ptr::null(),
                reason_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if cf_name.is_null() {
                return false;
            }
            let mut id: IOPMAssertionID = WAKE_ASSERTION_ID.load(Ordering::Relaxed);
            let rc = IOPMAssertionDeclareUserActivity(cf_name, K_IOPM_USER_ACTIVE_LOCAL, &mut id);
            CFRelease(cf_name);
            if rc == 0 {
                WAKE_ASSERTION_ID.store(id, Ordering::Relaxed);
                true
            } else {
                false
            }
        }
    }

    pub fn is_main_display_asleep() -> bool {
        unsafe { CGDisplayIsAsleep(CGMainDisplayID()) != 0 }
    }

    pub fn is_session_screen_locked() -> bool {
        let Ok(key_c) = CString::new("CGSSessionScreenIsLocked") else {
            return false;
        };
        unsafe {
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                return false;
            }
            let cf_key = CFStringCreateWithCString(
                std::ptr::null(),
                key_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let locked = if !cf_key.is_null() {
                let val = CFDictionaryGetValue(dict, cf_key);
                CFRelease(cf_key);
                !val.is_null()
                    && CFGetTypeID(val) == CFBooleanGetTypeID()
                    && CFBooleanGetValue(val) != 0
            } else {
                false
            };
            CFRelease(dict);
            locked
        }
    }

    pub fn acquire_display_sleep_assertion(reason: &str) -> Option<u32> {
        let ty_c = CString::new("PreventUserIdleDisplaySleep").ok()?;
        let reason_c = CString::new(reason).ok()?;
        unsafe {
            let cf_ty = CFStringCreateWithCString(
                std::ptr::null(),
                ty_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let cf_name = CFStringCreateWithCString(
                std::ptr::null(),
                reason_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if cf_ty.is_null() || cf_name.is_null() {
                if !cf_ty.is_null() {
                    CFRelease(cf_ty);
                }
                if !cf_name.is_null() {
                    CFRelease(cf_name);
                }
                return None;
            }
            let mut id: IOPMAssertionID = 0;
            let rc = IOPMAssertionCreateWithName(
                cf_ty,
                K_IOPM_ASSERTION_LEVEL_ON,
                cf_name,
                &mut id,
            );
            CFRelease(cf_ty);
            CFRelease(cf_name);
            if rc == 0 && id != 0 { Some(id) } else { None }
        }
    }

    pub fn release_assertion(id: u32) {
        unsafe {
            let _ = IOPMAssertionRelease(id);
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_power {
    use std::path::PathBuf;
    use std::process::Command;

    use anyhow::{Context, Result, bail};
    use fluxdesk_proto::PowerActionKind;

    const LAUNCH_AGENT_LABEL: &str = "io.fluxdesk.desktop";

    fn launch_agent_plist_path() -> Result<PathBuf> {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .context("unable to resolve HOME directory")?;
        Ok(home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist")))
    }

    pub fn is_autostart_enabled() -> bool {
        launch_agent_plist_path()
            .map(|p| p.exists())
            .unwrap_or(false)
    }

    pub fn set_autostart_enabled(enabled: bool) -> Result<()> {
        let plist_path = launch_agent_plist_path()?;
        if !enabled {
            if plist_path.exists() {
                std::fs::remove_file(&plist_path)
                    .with_context(|| format!("failed to remove {}", plist_path.display()))?;
            }
            return Ok(());
        }

        let exe = std::env::current_exe().context("failed to resolve current executable path")?;
        if let Some(parent) = plist_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let escaped_exe = exe
            .display()
            .to_string()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{escaped_exe}</string>
        <string>--minimized</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
        );
        std::fs::write(&plist_path, xml)
            .with_context(|| format!("failed to write {}", plist_path.display()))?;
        Ok(())
    }

    pub fn execute_power_action(action: PowerActionKind) -> Result<()> {
        let script = match action {
            PowerActionKind::LockScreen => {
                r#"tell application "System Events" to keystroke "q" using {control down, command down}"#
            }
            PowerActionKind::Reboot => r#"tell application "System Events" to restart"#,
            PowerActionKind::Shutdown => r#"tell application "System Events" to shut down"#,
        };
        // Dispatch after a brief delay so the ControlMessage::PowerActionResult response flushes
        // cleanly over TCP before macOS begins terminating user apps.
        let delayed = format!("sleep 0.35 && /usr/bin/osascript -e '{script}'");
        let status_check = Command::new("/bin/sh")
            .args(["-c", &format!("({delayed}) >/dev/null 2>&1 &")])
            .status()
            .context("failed to launch macOS power action")?;
        if !status_check.success() {
            bail!("无法执行 macOS {} 指令", action.label());
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod windows_power {
    use std::process::Command;

    use anyhow::{Context, Result, bail};
    use fluxdesk_proto::PowerActionKind;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
        RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows_sys::Win32::System::Shutdown::{
        InitiateSystemShutdownExW, LockWorkStation, SHTDN_REASON_FLAG_PLANNED,
        SHTDN_REASON_MAJOR_APPLICATION,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE_NAME: &str = "FluxDesk";

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn is_autostart_enabled() -> bool {
        let subkey = to_wide(RUN_SUBKEY);
        let val_name = to_wide(RUN_VALUE_NAME);
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = unsafe {
            RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey)
        };
        if rc != 0 || hkey.is_null() {
            return false;
        }
        let mut cb_data: u32 = 0;
        let query_rc = unsafe {
            RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut cb_data,
            )
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        query_rc == 0 && cb_data > 2
    }

    pub fn set_autostart_enabled(enabled: bool) -> Result<()> {
        let subkey = to_wide(RUN_SUBKEY);
        let val_name = to_wide(RUN_VALUE_NAME);
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if rc != 0 || hkey.is_null() {
            bail!("无法打开 Windows 启动项注册表 (code {rc})");
        }
        let op_rc = if enabled {
            let exe = std::env::current_exe().context("failed to resolve current executable")?;
            let cmd = format!("\"{}\" --minimized", exe.display());
            let data = to_wide(&cmd);
            unsafe {
                RegSetValueExW(
                    hkey,
                    val_name.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr() as *const u8,
                    (data.len() * std::mem::size_of::<u16>()) as u32,
                )
            }
        } else {
            let rc = unsafe { RegDeleteValueW(hkey, val_name.as_ptr()) };
            // ERROR_FILE_NOT_FOUND (2) is fine when disabling an already-absent key.
            if rc == 2 { 0 } else { rc }
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if op_rc != 0 {
            bail!("更新 Windows 开机自启动失败 (code {op_rc})");
        }
        Ok(())
    }

    fn enable_shutdown_privilege() {
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            ) == 0
            {
                return;
            }
            let priv_name = to_wide("SeShutdownPrivilege");
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            if LookupPrivilegeValueW(std::ptr::null(), priv_name.as_ptr(), &mut luid) != 0 {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                let _ = AdjustTokenPrivileges(
                    token,
                    0,
                    &tp,
                    std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
            let _ = CloseHandle(token);
        }
    }

    pub fn execute_power_action(action: PowerActionKind) -> Result<()> {
        match action {
            PowerActionKind::LockScreen => {
                let ok = unsafe { LockWorkStation() };
                if ok == 0 {
                    bail!("Windows 锁屏调用失败");
                }
                Ok(())
            }
            PowerActionKind::Reboot | PowerActionKind::Shutdown => {
                enable_shutdown_privilege();
                let reboot_flag = if matches!(action, PowerActionKind::Reboot) {
                    1
                } else {
                    0
                };
                let reason = SHTDN_REASON_MAJOR_APPLICATION | SHTDN_REASON_FLAG_PLANNED;
                let ok = unsafe {
                    InitiateSystemShutdownExW(
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                        1,
                        reboot_flag,
                        reason,
                    )
                };
                if ok != 0 {
                    return Ok(());
                }
                // Fallback to shutdown.exe for non-elevated interactive sessions.
                let flag = if matches!(action, PowerActionKind::Reboot) {
                    "/r"
                } else {
                    "/s"
                };
                let mut cmd = Command::new("shutdown.exe");
                crate::configure_background_command(&mut cmd);
                let status = cmd
                    .args([flag, "/t", "1", "/f"])
                    .status()
                    .context("failed to execute shutdown.exe")?;
                if !status.success() {
                    bail!("Windows {} 执行失败 (exit {})", action.label(), status);
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_power_guard_acquires_and_releases_cleanly() {
        let guard = HostPowerGuard::acquire("FluxDesk unit test");
        let _ = is_display_asleep();
        let _ = is_screen_locked();
        drop(guard);
    }
}
