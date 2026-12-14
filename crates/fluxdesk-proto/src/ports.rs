use serde::{Deserialize, Serialize};

/// Default UDP port for unified QUIC control + media transport.
pub const DEFAULT_QUIC_PORT: u16 = 17900;

/// Default TCP port for legacy/control bootstrap handshake if needed alongside QUIC.
pub const DEFAULT_CONTROL_PORT: u16 = 39800;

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
    pub fn quic_unified(port: u16) -> Self {
        Self {
            protocol: PortProtocol::Udp,
            port,
            purpose: "fluxdesk-quic-unified",
        }
    }
}
