use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;

#[derive(Debug, Clone)]
pub struct FluxDeskPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub transfers_dir: PathBuf,
}

impl FluxDeskPaths {
    /// Shared machine-wide directory used on Windows for installed mode (`FluxDeskService` and
    /// installed GUI share the same identity, config, and logs under `%ProgramData%\FluxDesk`).
    #[cfg(target_os = "windows")]
    pub fn shared_service_root() -> PathBuf {
        let base = std::env::var_os("ProgramData")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("FluxDesk")
    }

    /// Return `true` on Windows when running as the installed application (system service,
    /// executable located beside `Uninstall.exe`, or under `ProgramFiles` / `ProgramFiles(x86)`).
    /// Portable / green builds extracted to an arbitrary folder return `false`.
    #[cfg(target_os = "windows")]
    pub fn is_installed_windows_app() -> bool {
        if crate::is_running_as_system() {
            return true;
        }
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Some(exe_dir) = exe.parent() else {
            return false;
        };
        if exe_dir.join("Uninstall.exe").is_file() {
            return true;
        }
        let dir_lower = exe_dir.to_string_lossy().to_ascii_lowercase();
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Some(root) = std::env::var_os(env_key).filter(|v| !v.is_empty()) {
                let root_lower = PathBuf::from(root).to_string_lossy().to_ascii_lowercase();
                let root_trimmed = root_lower.trim_end_matches(['\\', '/']);
                if dir_lower == root_trimmed
                    || dir_lower
                        .strip_prefix(root_trimmed)
                        .is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('/'))
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn discover() -> Result<Self> {
        #[cfg(target_os = "windows")]
        {
            if Self::is_installed_windows_app() {
                return Ok(Self::from_root(Self::shared_service_root()));
            }
        }

        let proj = ProjectDirs::from("io", "fluxdesk", "FluxDesk")
            .context("unable to resolve OS application directories")?;
        let config_dir = proj.config_dir().to_path_buf();
        let data_dir = proj.data_local_dir().to_path_buf();
        let runtime_dir = data_dir.join("runtime");
        let logs_dir = data_dir.join("logs");
        let transfers_dir = data_dir.join("transfers");

        Ok(Self {
            config_dir,
            data_dir,
            runtime_dir,
            logs_dir,
            transfers_dir,
        })
    }

    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let runtime_dir = data_dir.join("runtime");
        let logs_dir = data_dir.join("logs");
        let transfers_dir = data_dir.join("transfers");

        Self {
            config_dir,
            data_dir,
            runtime_dir,
            logs_dir,
            transfers_dir,
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.config_dir,
            &self.data_dir,
            &self.runtime_dir,
            &self.logs_dir,
            &self.transfers_dir,
        ] {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create directory {}", dir.display()))?;
        }
        Ok(())
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn easytier_dir(&self) -> PathBuf {
        self.runtime_dir.join("easytier")
    }
}

/// Open a local file with the OS default application.
pub fn open_file(path: &Path) -> Result<()> {
    if !path.exists() {
        anyhow::bail!("文件不存在: {}", path.display());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .with_context(|| format!("failed to open {}", path.display()))?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if rc <= 32 {
            anyhow::bail!("无法打开文件 (code {rc})");
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .with_context(|| format!("failed to open {}", path.display()))?;
        Ok(())
    }
}

/// Reveal a local file in Finder / Explorer (or open its parent directory if the file was removed).
pub fn reveal_in_file_manager(path: &Path) -> Result<()> {
    let exists = path.exists();
    let parent = path.parent().filter(|p| p.exists());
    if !exists && parent.is_none() {
        anyhow::bail!("目录不存在: {}", path.display());
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if exists {
            cmd.arg("-R").arg(path);
        } else if let Some(dir) = parent {
            cmd.arg(dir);
        }
        cmd.spawn()
            .with_context(|| format!("failed to reveal {}", path.display()))?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("explorer.exe");
        if exists {
            cmd.arg(format!("/select,{}", path.display()));
        } else if let Some(dir) = parent {
            cmd.arg(dir);
        }
        cmd.spawn()
            .with_context(|| format!("failed to reveal {}", path.display()))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let target = if path.is_dir() {
            path
        } else {
            parent.unwrap_or(path)
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .with_context(|| format!("failed to reveal {}", target.display()))?;
        Ok(())
    }
}
