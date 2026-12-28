use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 4;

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
    Hevc,
    H264,
    Vp9,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaBackend {
    // Host encode backends
    FfmpegNvenc,
    FfmpegAmf,
    FfmpegQsv,
    FfmpegMf,
    FfmpegOpenH264,
    FfmpegVpx,
    // Client decode backends
    FfmpegD3d11va,
    FfmpegSw,
    // macOS VideoToolbox
    MacosVt,
    // Mobile hardware decode backends
    AndroidMediacodec,
    IosVt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecCapability {
    pub codec: VideoCodec,
    pub backend: MediaBackend,
    pub is_hardware: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u16,
    pub priority: u8,
    #[serde(default)]
    pub supports_yuv444: bool,
}

/// Node media capabilities with strictly separated encoder and decoder tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaCapabilities {
    pub encoders: Vec<CodecCapability>,
    pub decoders: Vec<CodecCapability>,
    pub hdr_supported: bool,
    pub audio_opus_frame_ms: u8,
    pub take_over_if_busy: bool,
}

impl Default for MediaCapabilities {
    fn default() -> Self {
        Self {
            encoders: Vec::new(),
            decoders: Vec::new(),
            hdr_supported: false,
            audio_opus_frame_ms: 5,
            take_over_if_busy: true,
        }
    }
}

fn default_dpi_scale_pct() -> u16 {
    100
}

/// Negotiated single-tier streaming profile decoupling capture size from encode size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamProfile {
    pub tier_index: usize,
    pub codec: VideoCodec,
    pub host_backend: MediaBackend,
    pub client_backend: MediaBackend,
    pub capture_width: u32,
    pub capture_height: u32,
    pub encode_width: u32,
    pub encode_height: u32,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub hdr: bool,
    #[serde(default)]
    pub yuv444: bool,
    #[serde(default = "default_dpi_scale_pct")]
    pub host_dpi_scale_pct: u16,
    pub audio_opus_frame_ms: u8,
    pub mtu: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FallbackReason {
    DecoderInitFailed(String),
    FirstFrameTimeout,
    ConsecutiveDecodeErrors { count: u32, last_error: String },
    ConsecutiveRenderErrors { count: u32, last_error: String },
    EncoderRuntimeFailed(String),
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
    pub quic_port: u16,
    pub host_enabled: bool,
    pub virtual_display_supported: bool,
    pub displays: Vec<DisplayInfo>,
    pub media: MediaCapabilities,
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
    #[serde(default)]
    pub match_client_resolution: bool,
    #[serde(default)]
    pub client_viewport_width: Option<u32>,
    #[serde(default)]
    pub client_viewport_height: Option<u32>,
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
    MouseButtonAbs {
        display_id: u32,
        x: u16,
        y: u16,
        button: u8,
        pressed: bool,
    },
}

/// Standard OS cursor semantic identifier so standard pointers render natively at local DPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemCursorKind {
    Arrow,
    IBeam,
    Wait,
    Cross,
    UpArrow,
    SizeNwSe,
    SizeNeSw,
    SizeWe,
    SizeNs,
    SizeAll,
    No,
    Hand,
    AppStarting,
    Help,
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
    #[serde(default)]
    pub system_cursor: Option<SystemCursorKind>,
    #[serde(default = "default_dpi_scale_pct")]
    pub host_dpi_scale_pct: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetryStats {
    pub session_epoch: u32,
    pub capture_p50_us: u32,
    pub capture_p95_us: u32,
    pub convert_p50_us: u32,
    pub encode_p50_us: u32,
    pub encode_p95_us: u32,
    pub encode_p99_us: u32,
    pub pack_p50_us: u32,
    pub decode_p50_us: u32,
    pub render_p50_us: u32,
    pub rtt_ms: f32,
    pub loss_rate_pct: f32,
    pub fec_recovery_pct: f32,
    pub bitrate_kbps: u32,
    pub fps: u16,
    pub encoder_backend: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFileEntry {
    pub file_name: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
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
    Files {
        files: Vec<ClipboardFileEntry>,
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
        client_decoders: Vec<CodecCapability>,
        prefer_compat_mode: bool,
    },
    StreamReady {
        session_id: String,
        session_epoch: u32,
        active_profile: StreamProfile,
        available_tiers: usize,
        virtual_display_id: Option<String>,
        media_port: u16,
        media_token: u64,
        media_key: [u8; 32],
    },
    StreamFailed {
        session_id: String,
        reason: String,
    },
    HostSelectProfile {
        session_epoch: u32,
        profile: StreamProfile,
    },
    FallbackRequest {
        session_epoch: u32,
        failed_tier: usize,
        reason: FallbackReason,
    },
    SwitchCompatMode {
        enable: bool,
    },
    RequestStreamReconfig {
        width: u32,
        height: u32,
        fps: u16,
        bitrate_kbps: u32,
    },
    SwitchDisplay {
        display_id: String,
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
        delivered_kbps: u32,
    },
    SessionPreempted {
        session_id: String,
        by_device_name: String,
    },
    Rpsi {
        session_epoch: u32,
        reference_frame_id: u32,
    },
    RequestKeyFrame {
        session_epoch: u32,
        last_good_frame_id: Option<u32>,
    },
    NackFrame {
        session_epoch: u32,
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
    NackFrameRange {
        session_epoch: u32,
        frame_id: u32,
        base_shard_idx: u16,
        missing_bitmap: u64,
    },
    InputBlockedByUipi {
        active: bool,
    },
    RequestDisplayMatch {
        width: u32,
        height: u32,
    },
    SwitchYuv444 {
        enable: bool,
    },
    ClipboardSyncToggle {
        enabled: bool,
    },
    PrivacyScreenState {
        active: bool,
        reason: Option<String>,
    },
    SasResult {
        ok: bool,
        reason: Option<String>,
    },
    /// Exchange candidate public/local UDP endpoints (`ip:port`) for direct NAT hole punching
    /// so media traffic can bypass EasyTier port-forwarding tunnels once punched.
    UdpPunchOffer {
        session_id: String,
        candidates: Vec<String>,
    },
}
