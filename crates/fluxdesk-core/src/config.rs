use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fluxdesk_proto::{DEFAULT_SERVICE_PORT, StreamQualityMode, hash_access_password};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PUBLIC_EASYTIER_PEERS: &[&str] = &[];

/// Resolve default relay peers from runtime or compile-time `FLUXDESK_DEFAULT_PEERS`
/// (comma/semicolon/newline separated) without hardcoding third-party public nodes.
pub fn resolve_default_public_peers() -> Vec<String> {
    let raw = std::env::var("FLUXDESK_DEFAULT_PEERS")
        .ok()
        .or_else(|| option_env!("FLUXDESK_DEFAULT_PEERS").map(str::to_string));
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split([',', ';', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EasyTierNodeMode {
    #[default]
    Public,
    SelfHosted,
    Hybrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    #[default]
    Auto,
    LanDirect,
    EasyTierUdp,
}

fn default_service_port() -> u16 {
    DEFAULT_SERVICE_PORT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EasyTierConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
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
            enabled: true,
            network_name: String::new(),
            network_secret: String::new(),
            node_mode: EasyTierNodeMode::Public,
            public_peers: resolve_default_public_peers(),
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

    pub fn should_auto_connect(&self) -> bool {
        self.enabled && self.is_configured()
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
    #[serde(default = "default_service_port")]
    pub service_port: u16,
    #[serde(default)]
    pub transport_mode: TransportMode,
    pub auto_virtual_display: bool,
    #[serde(default = "default_true")]
    pub take_over_if_busy: bool,
    /// Default host privacy screen toggle for incoming sessions.
    #[serde(default)]
    pub enable_privacy_screen: bool,
    /// Default compatibility/software mode toggle (skips Tier 1/2 hardware links when enabled).
    #[serde(default)]
    pub compat_mode: bool,
    /// Optional custom STUN servers (`host:port`) for direct UDP P2P hole punching.
    /// When empty, built-in low-latency public STUN endpoints are used automatically.
    #[serde(default)]
    pub stun_servers: Vec<String>,
    /// Require authentication (trusted device whitelist, host access password, or EasyTier mesh
    /// secret) for direct private LAN connections. Enabled by default to prevent open-LAN takeover.
    #[serde(default = "default_true")]
    pub require_auth_on_lan: bool,
    /// Salted SHA-256 hash (`v1$<salt>$<digest>`) of the optional host access password.
    #[serde(default)]
    pub access_password_hash: Option<String>,
    /// Verified Ed25519 `device_id`s explicitly trusted to access this host.
    #[serde(default)]
    pub trusted_device_ids: Vec<String>,
}

fn default_true() -> bool {
    true
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            service_port: DEFAULT_SERVICE_PORT,
            transport_mode: TransportMode::Auto,
            auto_virtual_display: true,
            take_over_if_busy: true,
            enable_privacy_screen: false,
            compat_mode: false,
            stun_servers: Vec::new(),
            require_auth_on_lan: true,
            access_password_hash: None,
            trusted_device_ids: Vec::new(),
        }
    }
}

impl HostConfig {
    pub fn has_access_password(&self) -> bool {
        self.access_password_hash
            .as_deref()
            .is_some_and(|h| !h.trim().is_empty())
    }

    pub fn set_access_password(&mut self, plaintext: &str) {
        let trimmed = plaintext.trim();
        if trimmed.is_empty() {
            self.access_password_hash = None;
        } else {
            self.access_password_hash = Some(hash_access_password(trimmed));
        }
    }

    pub fn clear_access_password(&mut self) {
        self.access_password_hash = None;
    }

    pub fn is_device_trusted(&self, device_id: &str) -> bool {
        self.trusted_device_ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(device_id))
    }

    pub fn add_trusted_device(&mut self, device_id: &str) -> bool {
        let normalized = device_id.trim().to_ascii_lowercase();
        if normalized.is_empty() || self.is_device_trusted(&normalized) {
            return false;
        }
        self.trusted_device_ids.push(normalized);
        true
    }

    pub fn remove_trusted_device(&mut self, device_id: &str) -> bool {
        let before = self.trusted_device_ids.len();
        self.trusted_device_ids
            .retain(|id| !id.eq_ignore_ascii_case(device_id.trim()));
        self.trusted_device_ids.len() != before
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
    System,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudMode {
    #[default]
    Off,
    Compact,
    Detailed,
}

impl HudMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Compact,
            Self::Compact => Self::Detailed,
            Self::Detailed => Self::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoScaleMode {
    /// Preserve aspect ratio inside the window (letterbox/pillarbox if needed).
    #[default]
    Contain,
    /// Preserve aspect ratio and fill the entire window (cropping overflow).
    Cover,
    /// Stretch video to fill the window completely.
    Stretch,
    /// 1:1 original pixel size (falls back to contain only when larger than viewport).
    Original,
}

impl VideoScaleMode {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Contain => 0,
            Self::Cover => 1,
            Self::Stretch => 2,
            Self::Original => 3,
        }
    }

    pub fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::Cover,
            2 => Self::Stretch,
            3 => Self::Original,
            _ => Self::Contain,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamPreset {
    pub width: Option<u32>,
    pub height: Option<u32>,
    #[serde(default)]
    pub display_id: Option<String>,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub video_codec: String,
    pub hdr: bool,
    pub yuv444: bool,
    /// When true, swap macOS Command and Windows Control across platforms. Defaults to false (preserve each OS's native shortcuts).
    #[serde(default)]
    pub swap_cmd_ctrl: bool,
    #[serde(default = "default_true")]
    pub clipboard_sync: bool,
    #[serde(default = "default_true")]
    pub enable_audio: bool,
    #[serde(default)]
    pub scale_mode: VideoScaleMode,
    #[serde(default)]
    pub fullscreen: bool,
    #[serde(default)]
    pub sharpen: bool,
    /// When true on macOS, clamp the video Metal layer to kCGColorSpaceSRGB instead of passing
    /// through to the display's native color space (e.g. Display P3).
    #[serde(default)]
    pub srgb_color_space: bool,
    /// When true, request the host to match its display resolution to the client viewport for crisp 1:1 pixels.
    #[serde(default = "default_true")]
    pub match_client_resolution: bool,
    /// Stage C adaptive strategy (Auto / Smooth / Sharp).
    #[serde(default)]
    pub quality_mode: StreamQualityMode,
}

impl Default for StreamPreset {
    fn default() -> Self {
        Self {
            width: None,
            height: None,
            display_id: None,
            fps: 60,
            bitrate_kbps: 25000,
            video_codec: "auto".to_string(),
            hdr: false,
            yuv444: false,
            swap_cmd_ctrl: false,
            clipboard_sync: true,
            enable_audio: true,
            scale_mode: VideoScaleMode::Contain,
            fullscreen: false,
            sharpen: false,
            srgb_color_space: false,
            match_client_resolution: true,
            quality_mode: StreamQualityMode::Auto,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryOverrides {
    pub easytier_core: Option<PathBuf>,
    pub easytier_cli: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub device_name: Option<String>,
    #[serde(default)]
    pub theme_mode: ThemeMode,
    #[serde(default)]
    pub hud_mode: HudMode,
    pub easytier: EasyTierConfig,
    pub host: HostConfig,
    pub stream_defaults: StreamPreset,
    #[serde(default)]
    pub device_presets: HashMap<String, StreamPreset>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_public_peers_has_no_hardcoded_third_party_nodes() {
        assert!(DEFAULT_PUBLIC_EASYTIER_PEERS.is_empty());
        let cfg = EasyTierConfig::default();
        assert!(
            cfg.public_peers
                .iter()
                .all(|p| !p.contains("public.easytier.top")),
            "default public peers must not hardcode public.easytier.top"
        );
    }

    #[test]
    fn host_access_policy_defaults_and_mutations() {
        let mut host = HostConfig::default();
        assert!(host.require_auth_on_lan);
        assert!(!host.has_access_password());
        assert!(host.trusted_device_ids.is_empty());

        host.set_access_password("my-lan-pass");
        assert!(host.has_access_password());
        let hash = host.access_password_hash.as_deref().unwrap();
        assert!(fluxdesk_proto::verify_access_password("my-lan-pass", hash));
        assert!(!hash.contains("my-lan-pass"));

        assert!(host.add_trusted_device("  AbCd1234  "));
        assert!(!host.add_trusted_device("abcd1234"));
        assert!(host.is_device_trusted("ABCD1234"));
        assert!(host.remove_trusted_device("abcd1234"));
        assert!(!host.is_device_trusted("abcd1234"));

        host.clear_access_password();
        assert!(!host.has_access_password());
    }
}
