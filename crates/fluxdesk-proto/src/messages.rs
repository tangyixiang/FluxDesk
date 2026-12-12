use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OsKind {
    Windows,
    MacOs,
    Linux,
}

impl OsKind {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::MacOs => "macOS",
            Self::Linux => "Linux",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
    pub is_virtual: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeVersions {
    pub fluxdesk: String,
    pub easytier: Option<String>,
    pub sunshine: Option<String>,
    pub moonlight: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeCapabilities {
    pub device_id: String,
    pub hostname: String,
    pub os: OsKind,
    pub arch: String,
    pub control_port: u16,
    pub mux_port: u16,
    pub port_slot: u16,
    pub sunshine_base_port: u16,
    pub host_enabled: bool,
    pub sunshine_running: bool,
    pub virtual_display_supported: bool,
    pub displays: Vec<DisplayInfo>,
    pub apps: Vec<String>,
    pub lan_addrs: Vec<String>,
    pub versions: RuntimeVersions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamRequestSpec {
    pub target_app: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub use_virtual_display: bool,
    pub enable_clipboard_sync: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text {
        content: String,
        sha256: String,
        origin_device_id: String,
    },
    PngImage {
        bytes: Vec<u8>,
        sha256: String,
        origin_device_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello {
        protocol_version: u16,
        auth_proof: String,
        capabilities: NodeCapabilities,
    },
    HelloAck {
        protocol_version: u16,
        accepted: bool,
        reason: Option<String>,
        capabilities: NodeCapabilities,
    },
    Ping {
        nonce: u64,
        sent_at_ms: i64,
    },
    Pong {
        nonce: u64,
        sent_at_ms: i64,
    },
    SlotSync {
        port_slot: u16,
        sunshine_base_port: u16,
    },
    SlotConflict {
        suggested_slot: u16,
        suggested_base_port: u16,
    },
    PairRequest {
        request_id: String,
        controller_device_id: String,
        controller_name: String,
        pin: String,
    },
    PairDecision {
        request_id: String,
        approved: bool,
        reason: Option<String>,
    },
    PairResult {
        request_id: String,
        success: bool,
        message: Option<String>,
    },
    PrepareStream {
        session_id: String,
        spec: StreamRequestSpec,
    },
    StreamReady {
        session_id: String,
        sunshine_base_port: u16,
        target_app: String,
        virtual_display_id: Option<String>,
    },
    StreamFailed {
        session_id: String,
        reason: String,
    },
    EndStream {
        session_id: String,
    },
    ClipboardUpdate {
        session_id: String,
        payload: ClipboardPayload,
    },
    FileOffer {
        transfer_id: String,
        file_name: String,
        total_bytes: u64,
        sha256: String,
    },
    FileAccept {
        transfer_id: String,
        accepted: bool,
        reason: Option<String>,
    },
    FileChunk {
        transfer_id: String,
        offset: u64,
        data: Vec<u8>,
    },
    FileComplete {
        transfer_id: String,
        verified: bool,
        error: Option<String>,
    },
}

pub const PROTOCOL_VERSION: u16 = 1;
