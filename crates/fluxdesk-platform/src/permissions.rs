use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionState {
    Granted,
    Missing,
    NotRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionCheck {
    pub screen_recording: PermissionState,
    pub accessibility: PermissionState,
    pub system_audio: PermissionState,
    pub firewall_ready: PermissionState,
}

impl PermissionCheck {
    pub fn all_ready_for_host(&self) -> bool {
        !matches!(self.screen_recording, PermissionState::Missing)
            && !matches!(self.accessibility, PermissionState::Missing)
    }

    pub fn any_missing(&self) -> bool {
        matches!(self.screen_recording, PermissionState::Missing)
            || matches!(self.accessibility, PermissionState::Missing)
            || matches!(self.firewall_ready, PermissionState::Missing)
    }
}

pub fn check_permissions() -> PermissionCheck {
    #[cfg(target_os = "macos")]
    {
        macos::check_macos_permissions()
    }
    #[cfg(target_os = "windows")]
    {
        windows_fw::check_windows_permissions()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        PermissionCheck {
            screen_recording: PermissionState::NotRequired,
            accessibility: PermissionState::NotRequired,
            system_audio: PermissionState::NotRequired,
            firewall_ready: PermissionState::NotRequired,
        }
    }
}

/// Non-blocking permission snapshot safe for UI startup and periodic polling.
/// On Windows, reads the cached firewall state without spawning `netsh.exe`.
pub fn check_permissions_cached() -> PermissionCheck {
    #[cfg(target_os = "macos")]
    {
        macos::check_macos_permissions()
    }
    #[cfg(target_os = "windows")]
    {
        windows_fw::check_windows_permissions_cached()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        check_permissions()
    }
}

/// Probes live OS permissions (blocking on Windows `netsh`) and updates the cache.
/// Call from a background/blocking thread, never from the UI or Tokio event loop.
pub fn refresh_permissions_cache() -> PermissionCheck {
    #[cfg(target_os = "windows")]
    {
        windows_fw::refresh_windows_permissions_cache()
    }
    #[cfg(not(target_os = "windows"))]
    {
        check_permissions()
    }
}

pub fn open_permission_pane(kind: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::open_pane(kind)
    }
    #[cfg(target_os = "windows")]
    {
        if kind == "firewall" {
            return windows_fw::request_windows_firewall_rules();
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = kind;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::process::Command;

    use super::{PermissionCheck, PermissionState};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    pub fn check_macos_permissions() -> PermissionCheck {
        let screen_ok = unsafe { CGPreflightScreenCaptureAccess() };
        let ax_ok = unsafe { AXIsProcessTrusted() };
        PermissionCheck {
            screen_recording: if screen_ok {
                PermissionState::Granted
            } else {
                PermissionState::Missing
            },
            accessibility: if ax_ok {
                PermissionState::Granted
            } else {
                PermissionState::Missing
            },
            // macOS 14.2+ system audio tap shares Screen & System Audio Recording TCC gate.
            system_audio: if screen_ok {
                PermissionState::Granted
            } else {
                PermissionState::Missing
            },
            firewall_ready: PermissionState::NotRequired,
        }
    }

    pub fn open_pane(kind: &str) -> anyhow::Result<()> {
        let url = match kind {
            "screen_recording" | "system_audio" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            "accessibility" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            _ => "x-apple.systempreferences:com.apple.preference.security",
        };
        Command::new("open").arg(url).spawn()?;
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod windows_fw {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::process::Command;
    use std::sync::atomic::{AtomicU8, Ordering};

    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    use super::{PermissionCheck, PermissionState};
    use crate::configure_background_command;

    // 0 = not yet probed, 1 = Granted, 2 = Missing
    static FIREWALL_CACHE: AtomicU8 = AtomicU8::new(0);

    fn has_firewall_rule(rule_name: &str) -> bool {
        let mut cmd = Command::new("netsh");
        configure_background_command(&mut cmd);
        let Ok(out) = cmd
            .args([
                "advfirewall",
                "firewall",
                "show",
                "rule",
                &format!("name={rule_name}"),
            ])
            .output()
        else {
            return true;
        };
        out.status.success()
    }

    pub fn check_windows_permissions_cached() -> PermissionCheck {
        let firewall_ready = match FIREWALL_CACHE.load(Ordering::Relaxed) {
            1 => PermissionState::Granted,
            2 => PermissionState::Missing,
            _ => PermissionState::NotRequired,
        };
        PermissionCheck {
            screen_recording: PermissionState::NotRequired,
            accessibility: PermissionState::NotRequired,
            system_audio: PermissionState::NotRequired,
            firewall_ready,
        }
    }

    pub fn refresh_windows_permissions_cache() -> PermissionCheck {
        let res = check_windows_permissions();
        let code = match res.firewall_ready {
            PermissionState::Granted => 1,
            PermissionState::Missing => 2,
            PermissionState::NotRequired => 0,
        };
        FIREWALL_CACHE.store(code, Ordering::Relaxed);
        res
    }

    pub fn check_windows_permissions() -> PermissionCheck {
        let fw_ok = has_firewall_rule("FluxDesk") || has_firewall_rule("FluxDesk EasyTier");
        let state = if fw_ok {
            PermissionState::Granted
        } else {
            PermissionState::Missing
        };
        FIREWALL_CACHE.store(
            if fw_ok { 1 } else { 2 },
            Ordering::Relaxed,
        );
        PermissionCheck {
            screen_recording: PermissionState::NotRequired,
            accessibility: PermissionState::NotRequired,
            system_audio: PermissionState::NotRequired,
            firewall_ready: state,
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn request_windows_firewall_rules() -> anyhow::Result<()> {
        let exe = std::env::current_exe()?;
        let exe_dir = exe
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let et_exe = exe_dir
            .join("runtime")
            .join("easytier")
            .join("easytier-core.exe");

        let mut script = format!(
            "netsh advfirewall firewall delete rule name=\"FluxDesk\" >nul 2>&1 & \
             netsh advfirewall firewall add rule name=\"FluxDesk\" dir=in action=allow program=\"{}\" enable=yes profile=any >nul",
            exe.display()
        );
        if et_exe.exists() {
            script.push_str(&format!(
                " & netsh advfirewall firewall delete rule name=\"FluxDesk EasyTier\" >nul 2>&1 & \
                 netsh advfirewall firewall add rule name=\"FluxDesk EasyTier\" dir=in action=allow program=\"{}\" enable=yes profile=any >nul",
                et_exe.display()
            ));
        }

        let verb = to_wide("runas");
        let file = to_wide("cmd.exe");
        let params = to_wide(&format!("/C {script}"));
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                params.as_ptr(),
                std::ptr::null(),
                SW_HIDE,
            )
        } as isize;
        if rc <= 32 {
            anyhow::bail!("failed to launch elevated firewall configuration (code {rc})");
        }
        Ok(())
    }
}
