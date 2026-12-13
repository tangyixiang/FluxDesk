use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 2;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
    Vp9,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChromaSubsampling {
    Yuv420,
    Yuv444,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoCodecCap {
    pub codec: VideoCodec,
    pub bit_depth: u8,
    pub chroma: ChromaSubsampling,
    pub hardware: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaCapabilityOffer {
    pub protocol_version: u16,
    pub supported_codecs: Vec<VideoCodecCap>,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u16,
    pub hdr_supported: bool,
    pub audio_opus_frame_ms: u8,
    pub initial_mtu_hint: u16,
    pub take_over_if_busy: bool,
}

impl Default for MediaCapabilityOffer {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            supported_codecs: vec![
                VideoCodecCap {
                    codec: VideoCodec::Hevc,
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Yuv420,
                    hardware: true,
                },
                VideoCodecCap {
                    codec: VideoCodec::H264,
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Yuv420,
                    hardware: true,
                },
            ],
            max_width: 3840,
            max_height: 2160,
            max_fps: 120,
            hdr_supported: false,
            audio_opus_frame_ms: 5,
            initial_mtu_hint: 1200,
            take_over_if_busy: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaCapabilityAnswer {
    pub selected_codec: VideoCodecCap,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub hdr: bool,
    pub audio_opus_frame_ms: u8,
    pub mtu: u16,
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeCapabilities {
    pub device_id: String,
    pub hostname: String,
    pub os: OsKind,
    pub arch: String,
    pub control_port: u16,
    pub quic_port: u16,
    pub host_enabled: bool,
    pub virtual_display_supported: bool,
    pub displays: Vec<DisplayInfo>,
    pub media: MediaCapabilityOffer,
    pub lan_addrs: Vec<String>,
    pub versions: RuntimeVersions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamRequestSpec {
    pub display_id: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub bitrate_kbps: u32,
    pub preferred_codec: Option<VideoCodec>,
    pub hdr: bool,
    pub yuv444: bool,
    pub game_mode: bool,
    pub use_virtual_display: bool,
    pub enable_clipboard_sync: bool,
    pub enable_audio: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamReconfig {
    pub stream_epoch: u32,
    pub codec: VideoCodecCap,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub hdr: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    Key {
        hid_usage: u16,
        pressed: bool,
        modifiers: u8,
    },
    MouseMoveAbs {
        display_id: u32,
        x: u16,
        y: u16,
    },
    MouseMoveRel {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        button: u8,
        pressed: bool,
    },
    MouseWheel {
        dx: i16,
        dy: i16,
    },
    PointerModeChanged {
        relative: bool,
    },
    KeyMappingModeChanged {
        game_mode: bool,
    },
    ReleaseAllKeys,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShapeUpdate {
    pub shape_hash: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: i16,
    pub hotspot_y: i16,
    pub visible: bool,
    pub rgba32: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetryStats {
    pub stream_epoch: u32,
    pub capture_p50_us: u32,
    #[serde(default)]
    pub capture_p95_us: u32,
    pub convert_p50_us: u32,
    pub encode_p50_us: u32,
    #[serde(default)]
    pub encode_p95_us: u32,
    #[serde(default)]
    pub encode_p99_us: u32,
    pub pack_p50_us: u32,
    pub decode_p50_us: u32,
    pub render_p50_us: u32,
    pub rtt_ms: f32,
    pub loss_rate_pct: f32,
    pub fec_recovery_pct: f32,
    pub bitrate_kbps: u32,
    pub fps: u16,
    #[serde(default)]
    pub encoder_backend: String,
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
    PairRequest {
        request_id: String,
        controller_device_id: String,
        controller_name: String,
        verification_code: String,
    },
    PairDecision {
        request_id: String,
        approved: bool,
        reason: Option<String>,
    },
    PrepareStream {
        session_id: String,
        spec: StreamRequestSpec,
    },
    StreamReady {
        session_id: String,
        quic_port: u16,
        negotiated: MediaCapabilityAnswer,
        virtual_display_id: Option<String>,
    },
    StreamFailed {
        session_id: String,
        reason: String,
    },
    StreamReconfig(StreamReconfig),
    RequestStreamReconfig {
        width: u32,
        height: u32,
        fps: u16,
        bitrate_kbps: u32,
    },
    ResumeSession {
        session_id: String,
        last_frame_id: u32,
    },
    SendSas,
    PrivacyScreenToggle {
        enabled: bool,
    },
    ReceiverFeedback {
        loss_rate_pct: f32,
        fec_recovery_pct: f32,
        delay_gradient_us: i32,
        #[serde(default)]
        delivered_kbps: u32,
    },
    SessionPreempted {
        session_id: String,
        by_device_name: String,
    },
    Rpsi {
        stream_epoch: u32,
        reference_frame_id: u32,
    },
    RequestKeyFrame {
        stream_epoch: u32,
        last_good_frame_id: Option<u32>,
    },
    NackFrame {
        stream_epoch: u32,
        frame_id: u32,
        missing_bitmap: u64,
    },
    EndStream {
        session_id: String,
    },
    Input(InputEvent),
    CursorShape(CursorShapeUpdate),
    Telemetry(TelemetryStats),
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
