use serde::{Deserialize, Serialize};

use crate::messages::OsKind;

pub const EASYTIER_HOSTNAME_MAX_CHARS: usize = 32;

/// High-level device form factor used for discovery filtering and remote-control capability gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    #[default]
    Desktop,
    Mobile,
}

impl DeviceKind {
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Mobile => "mobile",
        }
    }

    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "desktop" => Some(Self::Desktop),
            "mobile" => Some(Self::Mobile),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Desktop => "桌面端",
            Self::Mobile => "移动端",
        }
    }
}

/// Full operating system classification for discovery metadata (distinct from wire-level `OsKind`
/// to preserve Protocol v4 postcard compatibility with existing desktop binaries).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceOs {
    Windows,
    MacOs,
    Linux,
    Android,
    Ios,
}

impl DeviceOs {
    pub fn from_os_kind(os: OsKind) -> Self {
        match os {
            OsKind::Windows => Self::Windows,
            OsKind::MacOs => Self::MacOs,
            OsKind::Linux => Self::Linux,
        }
    }

    pub fn to_protocol_os(self) -> OsKind {
        match self {
            Self::Windows => OsKind::Windows,
            Self::MacOs | Self::Ios => OsKind::MacOs,
            Self::Linux | Self::Android => OsKind::Linux,
        }
    }

    pub fn device_kind(self) -> DeviceKind {
        match self {
            Self::Windows | Self::MacOs | Self::Linux => DeviceKind::Desktop,
            Self::Android | Self::Ios => DeviceKind::Mobile,
        }
    }

    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Android => "android",
            Self::Ios => "ios",
        }
    }

    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "windows" => Some(Self::Windows),
            "macos" => Some(Self::MacOs),
            "linux" => Some(Self::Linux),
            "android" => Some(Self::Android),
            "ios" => Some(Self::Ios),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::MacOs => "macOS",
            Self::Linux => "Linux",
            Self::Android => "Android",
            Self::Ios => "iOS",
        }
    }

    fn code(self) -> char {
        match self {
            Self::Windows => 'w',
            Self::MacOs => 'm',
            Self::Linux => 'l',
            Self::Android => 'a',
            Self::Ios => 'i',
        }
    }

    fn from_code(c: char) -> Option<Self> {
        match c {
            'w' => Some(Self::Windows),
            'm' => Some(Self::MacOs),
            'l' => Some(Self::Linux),
            'a' => Some(Self::Android),
            'i' => Some(Self::Ios),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEasyTierHostname {
    pub display_name: String,
    pub device_kind: DeviceKind,
    pub device_os: Option<DeviceOs>,
    pub host_enabled: bool,
    pub device_id_prefix: Option<String>,
}

/// Encode device metadata into an EasyTier hostname string within EasyTier's 32-char limit:
/// `fd:<os><host><id6>|<clean_name>` (12-char fixed prefix + up to 20 chars of display name).
pub fn encode_easytier_hostname(
    display_name: &str,
    os: DeviceOs,
    host_enabled: bool,
    device_id: &str,
) -> String {
    let effective_host = host_enabled && os.device_kind() == DeviceKind::Desktop;
    let id6: String = device_id
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(6)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let id6_padded = format!("{id6:0<6}");

    let clean_name = strip_local_suffix(display_name)
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '|' { '-' } else { c })
        .collect::<String>();
    let clean_name = clean_name.trim();
    let fallback_name = if clean_name.is_empty() {
        os.label()
    } else {
        clean_name
    };

    let prefix = format!(
        "fd:{}{}{}|",
        os.code(),
        if effective_host { '1' } else { '0' },
        id6_padded
    );
    let max_name_chars = EASYTIER_HOSTNAME_MAX_CHARS.saturating_sub(prefix.chars().count());
    let truncated: String = fallback_name.chars().take(max_name_chars).collect();
    format!("{prefix}{truncated}")
}

/// Decode metadata embedded in an EasyTier peer hostname. Legacy untagged hostnames remain
/// backward-compatible and default to a connectable desktop peer (`host_enabled = true`).
pub fn parse_easytier_hostname(raw: &str) -> ParsedEasyTierHostname {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 12 && &bytes[0..3] == b"fd:" && bytes[11] == b'|' {
        let os_char = bytes[3] as char;
        let host_char = bytes[4] as char;
        let id6_bytes = &bytes[5..11];
        if let Some(os) = DeviceOs::from_code(os_char)
            && (host_char == '0' || host_char == '1')
            && id6_bytes.iter().all(|b| b.is_ascii_hexdigit())
        {
            let id6 = std::str::from_utf8(id6_bytes)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let name = trimmed[12..].trim();
            let display_name = if name.is_empty() {
                os.label().to_string()
            } else {
                name.to_string()
            };
            let device_kind = os.device_kind();
            let host_enabled = host_char == '1' && device_kind == DeviceKind::Desktop;
            return ParsedEasyTierHostname {
                display_name,
                device_kind,
                device_os: Some(os),
                host_enabled,
                device_id_prefix: Some(id6),
            };
        }
    }

    ParsedEasyTierHostname {
        display_name: trimmed.to_string(),
        device_kind: DeviceKind::Desktop,
        device_os: None,
        host_enabled: true,
        device_id_prefix: None,
    }
}

pub fn strip_local_suffix(raw: &str) -> &str {
    let trimmed = raw.trim().trim_end_matches('.');
    trimmed
        .strip_suffix(".local")
        .or_else(|| trimmed.strip_suffix(".LOCAL"))
        .unwrap_or(trimmed)
}

pub fn same_normalized_hostname(a: &str, b: &str) -> bool {
    let na = strip_local_suffix(a);
    let nb = strip_local_suffix(b);
    !na.is_empty() && na.eq_ignore_ascii_case(nb)
}

pub fn device_id_matches_prefix(device_id: &str, prefix: &str) -> bool {
    let id = device_id.trim();
    let pfx = prefix.trim();
    if id.is_empty() || pfx.is_empty() {
        return false;
    }
    id.to_ascii_lowercase()
        .starts_with(&pfx.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_desktop_and_mobile_hostnames() {
        let mac = encode_easytier_hostname(
            "iMac11deiMac.local",
            DeviceOs::MacOs,
            true,
            "86391ebec6200a49",
        );
        assert!(mac.chars().count() <= EASYTIER_HOSTNAME_MAX_CHARS);
        let parsed_mac = parse_easytier_hostname(&mac);
        assert_eq!(parsed_mac.display_name, "iMac11deiMac");
        assert_eq!(parsed_mac.device_kind, DeviceKind::Desktop);
        assert_eq!(parsed_mac.device_os, Some(DeviceOs::MacOs));
        assert!(parsed_mac.host_enabled);
        assert_eq!(parsed_mac.device_id_prefix.as_deref(), Some("86391e"));

        // Mobile always encodes host_enabled=false even if true is passed.
        let android = encode_easytier_hostname(
            "Xiaomi 14 Pro",
            DeviceOs::Android,
            true,
            "ee212d59e0f7a38b",
        );
        assert!(android.chars().count() <= EASYTIER_HOSTNAME_MAX_CHARS);
        let parsed_android = parse_easytier_hostname(&android);
        assert_eq!(parsed_android.display_name, "Xiaomi 14 Pro");
        assert_eq!(parsed_android.device_kind, DeviceKind::Mobile);
        assert_eq!(parsed_android.device_os, Some(DeviceOs::Android));
        assert!(!parsed_android.host_enabled);
        assert_eq!(parsed_android.device_id_prefix.as_deref(), Some("ee212d"));
    }

    #[test]
    fn truncates_long_utf8_names_safely_within_32_chars() {
        let encoded = encode_easytier_hostname(
            "这是一个非常非常非常长的测试设备名称1234567890",
            DeviceOs::Windows,
            false,
            "30290648f2ec9e5c",
        );
        assert_eq!(encoded.chars().count(), EASYTIER_HOSTNAME_MAX_CHARS);
        let parsed = parse_easytier_hostname(&encoded);
        assert_eq!(parsed.device_os, Some(DeviceOs::Windows));
        assert!(!parsed.host_enabled);
        assert_eq!(parsed.device_id_prefix.as_deref(), Some("302906"));
    }

    #[test]
    fn parses_legacy_untagged_hostname_as_connectable_desktop() {
        let parsed = parse_easytier_hostname("PCGR1052");
        assert_eq!(parsed.display_name, "PCGR1052");
        assert_eq!(parsed.device_kind, DeviceKind::Desktop);
        assert_eq!(parsed.device_os, None);
        assert!(parsed.host_enabled);
        assert_eq!(parsed.device_id_prefix, None);
    }
}
