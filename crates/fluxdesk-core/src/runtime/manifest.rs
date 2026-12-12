use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeKind {
    EasyTier,
    Sunshine,
    Moonlight,
}

impl RuntimeKind {
    pub fn repo(self) -> &'static str {
        match self {
            Self::EasyTier => "EasyTier/EasyTier",
            Self::Sunshine => "LizardByte/Sunshine",
            Self::Moonlight => "moonlight-stream/moonlight-qt",
        }
    }

    pub fn dir_name(self) -> &'static str {
        match self {
            Self::EasyTier => "easytier",
            Self::Sunshine => "sunshine",
            Self::Moonlight => "moonlight",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstalledRuntime {
    pub version: String,
    pub install_dir: PathBuf,
    pub previous_dir: Option<PathBuf>,
    pub sha256: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeManifest {
    pub runtimes: HashMap<String, InstalledRuntime>,
    pub last_checked_at: Option<DateTime<Utc>>,
}

impl RuntimeManifest {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_string_pretty(self)?;
        std::fs::write(path, encoded)?;
        Ok(())
    }

    pub fn active_dir(&self, kind: RuntimeKind) -> Option<PathBuf> {
        self.runtimes
            .get(kind.dir_name())
            .map(|r| r.install_dir.clone())
            .filter(|p| p.exists())
    }

    pub fn active_version(&self, kind: RuntimeKind) -> Option<&str> {
        self.runtimes
            .get(kind.dir_name())
            .map(|r| r.version.as_str())
    }
}
