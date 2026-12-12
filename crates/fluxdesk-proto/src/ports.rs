use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortProtocol {
    Tcp,
    Udp,
}

impl PortProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PortRule {
    pub protocol: PortProtocol,
    pub port: u16,
    pub purpose: &'static str,
}

/// Complete port block derived from a Sunshine base HTTP port `P`.
/// Offsets follow official LizardByte Sunshine specification:
/// - TCP: P-5 (HTTPS), P (HTTP), P+1 (Web UI), P+21 (RTSP)
/// - UDP: P+9 (Video), P+10 (Control), P+11 (Audio), P+21 (RTSP/Ping)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SunshinePortSet {
    pub base_port: u16,
    pub https_tcp: u16,
    pub http_tcp: u16,
    pub web_ui_tcp: u16,
    pub rtsp_tcp: u16,
    pub video_udp: u16,
    pub control_udp: u16,
    pub audio_udp: u16,
    pub rtsp_udp: u16,
}

impl SunshinePortSet {
    pub fn from_base(base_port: u16) -> Option<Self> {
        let https_tcp = base_port.checked_sub(5)?;
        let web_ui_tcp = base_port.checked_add(1)?;
        let video_udp = base_port.checked_add(9)?;
        let control_udp = base_port.checked_add(10)?;
        let audio_udp = base_port.checked_add(11)?;
        let rtsp_tcp = base_port.checked_add(21)?;
        let rtsp_udp = base_port.checked_add(21)?;

        Some(Self {
            base_port,
            https_tcp,
            http_tcp: base_port,
            web_ui_tcp,
            rtsp_tcp,
            video_udp,
            control_udp,
            audio_udp,
            rtsp_udp,
        })
    }

    pub fn from_slot(origin_base: u16, stride: u16, slot: u16) -> Option<Self> {
        let offset = stride.checked_mul(slot)?;
        let base = origin_base.checked_add(offset)?;
        Self::from_base(base)
    }

    /// Streaming ports required for Moonlight pair/list/stream (excludes Web UI).
    pub fn streaming_rules(&self) -> Vec<PortRule> {
        vec![
            PortRule {
                protocol: PortProtocol::Tcp,
                port: self.https_tcp,
                purpose: "sunshine-https",
            },
            PortRule {
                protocol: PortProtocol::Tcp,
                port: self.http_tcp,
                purpose: "sunshine-http",
            },
            PortRule {
                protocol: PortProtocol::Tcp,
                port: self.rtsp_tcp,
                purpose: "sunshine-rtsp-tcp",
            },
            PortRule {
                protocol: PortProtocol::Udp,
                port: self.video_udp,
                purpose: "sunshine-video-udp",
            },
            PortRule {
                protocol: PortProtocol::Udp,
                port: self.control_udp,
                purpose: "sunshine-control-udp",
            },
            PortRule {
                protocol: PortProtocol::Udp,
                port: self.audio_udp,
                purpose: "sunshine-audio-udp",
            },
            PortRule {
                protocol: PortProtocol::Udp,
                port: self.rtsp_udp,
                purpose: "sunshine-rtsp-udp",
            },
        ]
    }
}

pub fn default_slot_for_device(device_id: &str, max_slots: u16) -> u16 {
    if max_slots == 0 {
        return 0;
    }
    let mut hasher = Sha256::new();
    hasher.update(device_id.as_bytes());
    let digest = hasher.finalize();
    let val = u16::from_be_bytes([digest[0], digest[1]]);
    val % max_slots
}

pub fn pick_non_conflicting_slot(
    preferred_slot: u16,
    occupied_slots: &[u16],
    max_slots: u16,
) -> Option<u16> {
    if max_slots == 0 {
        return None;
    }
    let start = preferred_slot % max_slots;
    for delta in 0..max_slots {
        let candidate = (start + delta) % max_slots;
        if !occupied_slots.contains(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_set_offsets_match_sunshine_spec() {
        let ports = SunshinePortSet::from_base(47989).unwrap();
        assert_eq!(ports.https_tcp, 47984);
        assert_eq!(ports.http_tcp, 47989);
        assert_eq!(ports.web_ui_tcp, 47990);
        assert_eq!(ports.video_udp, 47998);
        assert_eq!(ports.control_udp, 47999);
        assert_eq!(ports.audio_udp, 48000);
        assert_eq!(ports.rtsp_tcp, 48010);
        assert_eq!(ports.rtsp_udp, 48010);
        assert_eq!(ports.streaming_rules().len(), 7);
    }

    #[test]
    fn slot_conflict_resolution() {
        let s = pick_non_conflicting_slot(1, &[0, 1, 2], 10).unwrap();
        assert_eq!(s, 3);
    }
}
