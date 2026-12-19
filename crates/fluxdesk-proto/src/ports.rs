use serde::{Deserialize, Serialize};

/// Default port for FluxDesk v4 dual-plane transport (TCP mTLS control + UDP AEAD media).
pub const DEFAULT_SERVICE_PORT: u16 = 17900;

/// Legacy alias retained for config compatibility.
pub const DEFAULT_QUIC_PORT: u16 = DEFAULT_SERVICE_PORT;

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

impl PortRule {
    pub fn control_tcp(port: u16) -> Self {
        Self {
            protocol: PortProtocol::Tcp,
            port,
            purpose: "fluxdesk-control-mtls",
        }
    }

    pub fn media_udp(port: u16) -> Self {
        Self {
            protocol: PortProtocol::Udp,
            port,
            purpose: "fluxdesk-media-udp",
        }
    }
}
