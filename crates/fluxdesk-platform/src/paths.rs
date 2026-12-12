use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;

#[derive(Debug, Clone)]
pub struct FluxDeskPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub sunshine_config_dir: PathBuf,
    pub transfers_dir: PathBuf,
}

impl FluxDeskPaths {
    pub fn discover() -> Result<Self> {
        let proj = ProjectDirs::from("io", "fluxdesk", "FluxDesk")
            .context("unable to resolve OS application directories")?;
        let config_dir = proj.config_dir().to_path_buf();
        let data_dir = proj.data_local_dir().to_path_buf();
        let runtime_dir = data_dir.join("runtime");
        let logs_dir = data_dir.join("logs");
        let sunshine_config_dir = runtime_dir.join("config").join("sunshine");
        let transfers_dir = data_dir.join("transfers");

        Ok(Self {
            config_dir,
            data_dir,
            runtime_dir,
            logs_dir,
            sunshine_config_dir,
            transfers_dir,
        })
    }

    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let runtime_dir = data_dir.join("runtime");
        let logs_dir = data_dir.join("logs");
        let sunshine_config_dir = runtime_dir.join("config").join("sunshine");
        let transfers_dir = data_dir.join("transfers");

        Self {
            config_dir,
            data_dir,
            runtime_dir,
            logs_dir,
            sunshine_config_dir,
            transfers_dir,
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.config_dir,
            &self.data_dir,
            &self.runtime_dir,
            &self.logs_dir,
            &self.sunshine_config_dir,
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

    pub fn runtime_manifest_file(&self) -> PathBuf {
        self.runtime_dir.join("manifest.json")
    }

    pub fn easytier_dir(&self) -> PathBuf {
        self.runtime_dir.join("easytier")
    }

    pub fn sunshine_dir(&self) -> PathBuf {
        self.runtime_dir.join("sunshine")
    }

    pub fn moonlight_dir(&self) -> PathBuf {
        self.runtime_dir.join("moonlight")
    }
}
