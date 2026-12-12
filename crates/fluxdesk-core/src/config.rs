use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PUBLIC_EASYTIER_PEERS: &[&str] = &[
    "tcp://public.easytier.top:11010",
    "udp://public.easytier.top:11010",
];

pub const DEFAULT_MIRROR_PROXY_PREFIX: &str = "https://gh-proxy.com/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EasyTierNodeMode {
    Public,
    SelfHosted,
    Hybrid,
}

impl Default for EasyTierNodeMode {
    fn default() -> Self {
        Self::Public
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    Auto,
    EasyTierPortForward,
    EasyTierSinglePortMux,
    DirectQuicMux,
}

impl Default for TransportMode {
    fn default() -> Self {
        Self::Auto
    }
}

fn default_true() -> bool {
    true
}

fn default_mux_port() -> u16 {
    39801
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EasyTierConfig {
    pub network_name: String,
    pub network_secret: String,
    pub node_mode: EasyTierNodeMode,
    pub public_peers: Vec<String>,
    pub custom_peers: Vec<String>,
    pub rpc_portal_port: u16,
    pub listener_port: u16,
    pub dhcp: bool,
    pub static_ipv4: Option<String>,
}

impl Default for EasyTierConfig {
    fn default() -> Self {
        Self {
            network_name: String::new(),
            network_secret: String::new(),
            node_mode: EasyTierNodeMode::Public,
            public_peers: DEFAULT_PUBLIC_EASYTIER_PEERS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            custom_peers: Vec::new(),
            rpc_portal_port: 15888,
            listener_port: 11010,
            dhcp: true,
            static_ipv4: None,
        }
    }
}

impl EasyTierConfig {
    pub fn is_configured(&self) -> bool {
        !self.network_name.trim().is_empty() && !self.network_secret.trim().is_empty()
    }

    pub fn effective_peers(&self) -> Vec<String> {
        match self.node_mode {
            EasyTierNodeMode::Public => self.public_peers.clone(),
            EasyTierNodeMode::SelfHosted => self.custom_peers.clone(),
            EasyTierNodeMode::Hybrid => {
                let mut all = self.custom_peers.clone();
                for p in &self.public_peers {
                    if !all.contains(p) {
                        all.push(p.clone());
                    }
                }
                all
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfig {
    pub enabled: bool,
    pub origin_base_port: u16,
    pub port_stride: u16,
    pub max_slots: u16,
    pub preferred_slot: Option<u16>,
    pub control_port: u16,
    #[serde(default = "default_mux_port")]
    pub mux_port: u16,
    #[serde(default)]
    pub transport_mode: TransportMode,
    pub auto_virtual_display: bool,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            origin_base_port: 47989,
            port_stride: 100,
            max_slots: 100,
            preferred_slot: None,
            control_port: 39800,
            mux_port: default_mux_port(),
            transport_mode: TransportMode::Auto,
            auto_virtual_display: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamPreset {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub packet_size_wan: u32,
    pub video_codec: String,
    pub hdr: bool,
    pub yuv444: bool,
    pub absolute_mouse: bool,
    pub display_mode: String,
    pub quit_after: bool,
    pub clipboard_sync: bool,
}

impl Default for StreamPreset {
    fn default() -> Self {
        Self {
            width: None,
            height: None,
            fps: 60,
            bitrate_kbps: 25000,
            packet_size_wan: 1200,
            video_codec: "auto".to_string(),
            hdr: false,
            yuv444: false,
            absolute_mouse: true,
            display_mode: "windowed".to_string(),
            quit_after: true,
            clipboard_sync: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConfig {
    #[serde(default = "default_true")]
    pub auto_check_enabled: bool,
    pub check_interval_days: u32,
    pub github_api_base: String,
    pub mirror_proxy_prefix: Option<String>,
    pub last_check_at: Option<DateTime<Utc>>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check_enabled: true,
            check_interval_days: 7,
            github_api_base: "https://api.github.com".to_string(),
            mirror_proxy_prefix: Some(DEFAULT_MIRROR_PROXY_PREFIX.to_string()),
            last_check_at: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryOverrides {
    pub easytier_core: Option<PathBuf>,
    pub easytier_cli: Option<PathBuf>,
    pub sunshine: Option<PathBuf>,
    pub moonlight: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub device_name: Option<String>,
    pub easytier: EasyTierConfig,
    pub host: HostConfig,
    pub stream_defaults: StreamPreset,
    #[serde(default)]
    pub device_presets: HashMap<String, StreamPreset>,
    pub updates: UpdateConfig,
    pub overrides: BinaryOverrides,
}

impl AppConfig {
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let encoded = toml::to_string_pretty(self).context("failed to serialize config")?;
        std::fs::write(path, encoded)
            .with_context(|| format!("failed to write config {}", path.display()))?;
        Ok(())
    }
}
