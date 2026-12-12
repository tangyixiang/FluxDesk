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
}

impl PermissionCheck {
    pub fn all_ready_for_host(&self) -> bool {
        !matches!(self.screen_recording, PermissionState::Missing)
            && !matches!(self.accessibility, PermissionState::Missing)
    }
}

pub fn check_permissions() -> PermissionCheck {
    #[cfg(target_os = "macos")]
    {
        macos::check_macos_permissions()
    }
    #[cfg(not(target_os = "macos"))]
    {
        PermissionCheck {
            screen_recording: PermissionState::NotRequired,
            accessibility: PermissionState::NotRequired,
            system_audio: PermissionState::NotRequired,
        }
    }
}

pub fn open_permission_pane(kind: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::open_pane(kind)
    }
    #[cfg(not(target_os = "macos"))]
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
