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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEasyTierHostname {
    pub display_name: String,
    pub device_kind: DeviceKind,
    pub os: OsKind,
    pub host_enabled: bool,
    pub device_id_prefix: String,
}

/// Encode device metadata into an EasyTier hostname string within EasyTier's 32-char limit:
/// `fd:<os><host><id6>|<clean_name>` (12-char fixed prefix + up to 20 chars of display name).
pub fn encode_easytier_hostname(
    display_name: &str,
    os: OsKind,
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

/// Decode FluxDesk metadata embedded in an EasyTier peer hostname (`fd:<os><host><id6>|<name>`).
/// Returns `None` for non-FluxDesk or untagged EasyTier peers.
pub fn parse_easytier_hostname(raw: &str) -> Option<ParsedEasyTierHostname> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 12 || &bytes[0..3] != b"fd:" || bytes[11] != b'|' {
        return None;
    }
    let os = OsKind::from_code(bytes[3] as char)?;
    let host_char = bytes[4] as char;
    if host_char != '0' && host_char != '1' {
        return None;
    }
    let id6_bytes = &bytes[5..11];
    if !id6_bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let device_id_prefix = std::str::from_utf8(id6_bytes).ok()?.to_ascii_lowercase();
    let name = trimmed[12..].trim();
    let display_name = if name.is_empty() {
        os.label().to_string()
    } else {
        name.to_string()
    };
    let device_kind = os.device_kind();
    let host_enabled = host_char == '1' && device_kind == DeviceKind::Desktop;
    Some(ParsedEasyTierHostname {
        display_name,
        device_kind,
        os,
        host_enabled,
        device_id_prefix,
    })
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
            OsKind::MacOs,
            true,
            "86391ebec6200a49",
        );
        assert!(mac.chars().count() <= EASYTIER_HOSTNAME_MAX_CHARS);
        let parsed_mac = parse_easytier_hostname(&mac).expect("valid mac tag");
        assert_eq!(parsed_mac.display_name, "iMac11deiMac");
        assert_eq!(parsed_mac.device_kind, DeviceKind::Desktop);
        assert_eq!(parsed_mac.os, OsKind::MacOs);
        assert!(parsed_mac.host_enabled);
        assert_eq!(parsed_mac.device_id_prefix, "86391e");

        // Mobile always encodes host_enabled=false even if true is passed.
        let android = encode_easytier_hostname(
            "Xiaomi 14 Pro",
            OsKind::Android,
            true,
            "ee212d59e0f7a38b",
        );
        assert!(android.chars().count() <= EASYTIER_HOSTNAME_MAX_CHARS);
        let parsed_android = parse_easytier_hostname(&android).expect("valid android tag");
        assert_eq!(parsed_android.display_name, "Xiaomi 14 Pro");
        assert_eq!(parsed_android.device_kind, DeviceKind::Mobile);
        assert_eq!(parsed_android.os, OsKind::Android);
        assert!(!parsed_android.host_enabled);
        assert_eq!(parsed_android.device_id_prefix, "ee212d");
    }

    #[test]
    fn truncates_long_utf8_names_safely_within_32_chars() {
        let encoded = encode_easytier_hostname(
            "这是一个非常非常非常长的测试设备名称1234567890",
            OsKind::Windows,
            false,
            "30290648f2ec9e5c",
        );
        assert_eq!(encoded.chars().count(), EASYTIER_HOSTNAME_MAX_CHARS);
        let parsed = parse_easytier_hostname(&encoded).expect("valid windows tag");
        assert_eq!(parsed.os, OsKind::Windows);
        assert!(!parsed.host_enabled);
        assert_eq!(parsed.device_id_prefix, "302906");
    }

    #[test]
    fn rejects_untagged_non_fluxdesk_easytier_hostnames() {
        assert_eq!(parse_easytier_hostname("PCGR1052"), None);
        assert_eq!(parse_easytier_hostname("fd:z1abc123|bad-os"), None);
    }
}
