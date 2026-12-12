use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use fluxdesk_platform::{ManagedChild, configure_background_command};

use crate::config::StreamPreset;
use crate::runtime::fs_util::find_binary_recursive;

#[derive(Debug, Clone)]
pub struct MoonlightAdapter {
    binary: PathBuf,
}

impl MoonlightAdapter {
    pub fn new(binary: PathBuf) -> Self {
        Self { binary }
    }

    pub fn binary_path(&self) -> &Path {
        &self.binary
    }

    pub fn version(&self) -> Option<String> {
        let mut cmd = Command::new(&self.binary);
        configure_background_command(&mut cmd);
        let out = cmd.arg("--version").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .find(|l| l.contains("Moonlight"))
            .map(|l| l.trim().to_string())
    }

    pub fn spawn_pair(&self, host_port: &str, pin: &str) -> Result<ManagedChild> {
        let mut cmd = Command::new(&self.binary);
        cmd.args(["pair", "--pin", pin, host_port]);
        ManagedChild::spawn("moonlight-pair", cmd)
    }

    pub fn list_apps(&self, host_port: &str) -> Result<Vec<String>> {
        let mut cmd = Command::new(&self.binary);
        configure_background_command(&mut cmd);
        let out = cmd
            .args(["list", host_port])
            .output()
            .with_context(|| format!("failed to run moonlight list {host_port}"))?;
        if !out.status.success() {
            bail!(
                "moonlight list failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let apps = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("Redirecting log output"))
            .map(str::to_string)
            .collect();
        Ok(apps)
    }

    pub fn spawn_stream(
        &self,
        host_port: &str,
        app: &str,
        preset: &StreamPreset,
        is_wan_tunnel: bool,
    ) -> Result<ManagedChild> {
        let mut cmd = Command::new(&self.binary);
        cmd.arg("stream");

        if let (Some(w), Some(h)) = (preset.width, preset.height) {
            cmd.args(["--resolution", &format!("{w}x{h}")]);
        }
        cmd.args(["--fps", &preset.fps.to_string()]);
        cmd.args(["--bitrate", &preset.bitrate_kbps.to_string()]);
        cmd.args(["--video-codec", &preset.video_codec]);
        cmd.args(["--display-mode", &preset.display_mode]);

        if is_wan_tunnel && preset.packet_size_wan > 0 {
            cmd.args(["--packet-size", &preset.packet_size_wan.to_string()]);
        }
        cmd.arg(if preset.hdr { "--hdr" } else { "--no-hdr" });
        cmd.arg(if preset.yuv444 {
            "--yuv444"
        } else {
            "--no-yuv444"
        });
        cmd.arg(if preset.absolute_mouse {
            "--absolute-mouse"
        } else {
            "--no-absolute-mouse"
        });
        cmd.arg(if preset.quit_after {
            "--quit-after"
        } else {
            "--no-quit-after"
        });

        cmd.arg(host_port).arg(app);
        ManagedChild::spawn_gui("moonlight-stream", cmd)
    }
}

pub fn locate_moonlight_binary(
    active_dir: Option<&Path>,
    managed_root: &Path,
    override_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|p| p.exists()) {
        return Some(p.to_path_buf());
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(found) = active_dir.and_then(|d| find_binary_recursive(d, "Moonlight")) {
            return Some(found);
        }
        if let Some(found) = find_binary_recursive(managed_root, "Moonlight") {
            return Some(found);
        }
        for candidate in [
            PathBuf::from("/Applications/Moonlight.app/Contents/MacOS/Moonlight"),
            PathBuf::from("/opt/homebrew/bin/moonlight"),
            PathBuf::from("/usr/local/bin/moonlight"),
        ] {
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(found) = active_dir.and_then(|d| find_binary_recursive(d, "Moonlight.exe")) {
            return Some(found);
        }
        if let Some(found) = find_binary_recursive(managed_root, "Moonlight.exe") {
            return Some(found);
        }
        for candidate in [
            PathBuf::from(r"C:\Program Files\Moonlight Game Streaming\Moonlight.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Moonlight Game Streaming\Moonlight.exe"),
        ] {
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        active_dir
            .and_then(|d| find_binary_recursive(d, "moonlight"))
            .or_else(|| find_binary_recursive(managed_root, "moonlight"))
    }
}
