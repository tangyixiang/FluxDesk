use std::path::Path;

pub const MACOS_LAUNCHD_LABEL: &str = "com.fluxdesk.host";

/// Render a standard macOS `launchd` LaunchDaemon/LaunchAgent plist for unattended FluxDesk host mode.
pub fn render_launchd_plist(binary_path: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>--service-worker</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        label = MACOS_LAUNCHD_LABEL,
        bin = binary_path.display()
    )
}

#[cfg(target_os = "macos")]
pub mod control {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::{Context, Result, bail};

    use super::{MACOS_LAUNCHD_LABEL, render_launchd_plist};

    fn plist_path() -> PathBuf {
        PathBuf::from(format!("/Library/LaunchDaemons/{MACOS_LAUNCHD_LABEL}.plist"))
    }

    pub fn install_launchd_daemon(binary_path: &Path) -> Result<()> {
        let path = plist_path();
        std::fs::write(&path, render_launchd_plist(binary_path))
            .with_context(|| format!("failed to write {}", path.display()))?;
        let status = Command::new("launchctl")
            .args(["bootstrap", "system", &path.to_string_lossy()])
            .status()
            .context("failed to run launchctl bootstrap")?;
        if !status.success() {
            bail!("launchctl bootstrap exited with {status}");
        }
        Ok(())
    }

    pub fn uninstall_launchd_daemon() -> Result<()> {
        let path = plist_path();
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("system/{MACOS_LAUNCHD_LABEL}")])
            .status();
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    pub fn query_launchd_status() -> String {
        if !plist_path().exists() {
            return "not_installed".to_string();
        }
        let ok = Command::new("launchctl")
            .args(["print", &format!("system/{MACOS_LAUNCHD_LABEL}")])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            "running".to_string()
        } else {
            "stopped".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_launchd_plist() {
        let xml = render_launchd_plist(Path::new("/Applications/FluxDesk.app/Contents/MacOS/fluxdesk-gpui"));
        assert!(xml.contains("com.fluxdesk.host"));
        assert!(xml.contains("/Applications/FluxDesk.app/Contents/MacOS/fluxdesk-gpui"));
        assert!(xml.contains("<string>--service-worker</string>"));
        assert!(xml.contains("<key>KeepAlive</key>"));
    }
}
