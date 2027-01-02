use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OsKind {
    Windows,
    MacOs,
    Linux,
    Android,
    Ios,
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
        #[cfg(target_os = "android")]
        {
            Self::Android
        }
        #[cfg(target_os = "ios")]
        {
            Self::Ios
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "android",
            target_os = "ios"
        )))]
        {
            Self::Linux
        }
    }

    pub fn device_kind(self) -> crate::discovery_meta::DeviceKind {
        match self {
            Self::Windows | Self::MacOs | Self::Linux => crate::discovery_meta::DeviceKind::Desktop,
            Self::Android | Self::Ios => crate::discovery_meta::DeviceKind::Mobile,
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

    pub(crate) fn code(self) -> char {
        match self {
            Self::Windows => 'w',
            Self::MacOs => 'm',
            Self::Linux => 'l',
            Self::Android => 'a',
            Self::Ios => 'i',
        }
    }

    pub(crate) fn from_code(c: char) -> Option<Self> {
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

/// Adaptive quality strategy balancing sharpness and smoothness in Stage C.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamQualityMode {
    /// Dynamically balance resolution, bitrate, and FPS from network and client decode feedback.
    #[default]
    Auto,
    /// Prioritize high FPS and low latency; downscale earlier under load.
    Smooth,
    /// Lock native resolution and prioritize sharpness; only back off bitrate under severe congestion.
    Sharp,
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
    pub yuv444: bool,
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
    pub service_port: u16,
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
    pub match_client_resolution: bool,
    pub client_viewport_width: Option<u32>,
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
    pub system_cursor: Option<SystemCursorKind>,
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
    pub fec_overhead_pct: f32,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerActionKind {
    Reboot,
    Shutdown,
    LockScreen,
}

impl PowerActionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Reboot => "重启",
            Self::Shutdown => "关机",
            Self::LockScreen => "锁屏",
        }
    }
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
    SetQualityMode {
        mode: StreamQualityMode,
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
        decode_p50_us: u32,
        render_p50_us: u32,
    },
    SessionPreempted {
        session_id: String,
        by_device_name: String,
    },
    RequestKeyFrame {
        session_epoch: u32,
        last_good_frame_id: Option<u32>,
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
    /// Request a remote host power action (reboot, shutdown, or lock screen) over the authenticated
    /// mTLS-TCP control channel.
    PowerAction {
        action: PowerActionKind,
    },
    PowerActionResult {
        ok: bool,
        reason: Option<String>,
    },
    /// Attach a dedicated secondary mTLS-TCP connection for bulk clipboard sync (files/images/text)
    /// so large clipboard transfers never head-of-line block interactive input on the primary
    /// control channel.
    AttachClipboardChannel {
        session_id: String,
    },
    /// Begin streaming a clipboard file/directory tree batch (supports folders, empty dirs,
    /// executable flags, and large batches without holding full bytes in memory).
    ClipboardBatchBegin {
        session_id: String,
        batch_id: u64,
        origin_device_id: String,
        top_level_names: Vec<String>,
        dirs: Vec<String>,
    },
    /// Begin streaming one regular file inside an active clipboard tree batch.
    ClipboardBatchFileStart {
        batch_id: u64,
        rel_path: String,
        size: u64,
        executable: bool,
    },
    /// Stream one chunk of the active file in a clipboard tree batch.
    ClipboardBatchFileChunk {
        batch_id: u64,
        data: Vec<u8>,
    },
    /// Finish the active file in a clipboard tree batch with its streaming SHA-256 hex digest.
    ClipboardBatchFileEnd {
        batch_id: u64,
        sha256: String,
    },
    /// Commit a completed clipboard tree batch and publish its top-level entries to the OS clipboard.
    ClipboardBatchEnd {
        batch_id: u64,
        batch_hash: String,
    },
    /// Abort an in-progress clipboard tree batch so the receiver discards its temporary staging dir.
    ClipboardBatchAbort {
        batch_id: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::{decode_frame, encode_frame};

    #[test]
    fn power_action_control_messages_roundtrip() {
        for action in [
            PowerActionKind::LockScreen,
            PowerActionKind::Reboot,
            PowerActionKind::Shutdown,
        ] {
            let msg = ControlMessage::PowerAction { action };
            let bytes = encode_frame(&msg).unwrap();
            let decoded: ControlMessage = decode_frame(&bytes[4..]).unwrap();
            assert_eq!(decoded, msg);
        }

        let res = ControlMessage::PowerActionResult {
            ok: false,
            reason: Some("permission denied".to_string()),
        };
        let bytes = encode_frame(&res).unwrap();
        let decoded: ControlMessage = decode_frame(&bytes[4..]).unwrap();
        assert_eq!(decoded, res);

        let attach = ControlMessage::AttachClipboardChannel {
            session_id: "sess-clip-01".to_string(),
        };
        let bytes = encode_frame(&attach).unwrap();
        let decoded: ControlMessage = decode_frame(&bytes[4..]).unwrap();
        assert_eq!(decoded, attach);

        let batch_msgs = [
            ControlMessage::ClipboardBatchBegin {
                session_id: "sess-clip-01".to_string(),
                batch_id: 7,
                origin_device_id: "mac".to_string(),
                top_level_names: vec!["FluxDesk.app".to_string()],
                dirs: vec![
                    "FluxDesk.app".to_string(),
                    "FluxDesk.app/Contents".to_string(),
                ],
            },
            ControlMessage::ClipboardBatchFileStart {
                batch_id: 7,
                rel_path: "FluxDesk.app/Contents/Info.plist".to_string(),
                size: 128,
                executable: false,
            },
            ControlMessage::ClipboardBatchFileChunk {
                batch_id: 7,
                data: b"plist".to_vec(),
            },
            ControlMessage::ClipboardBatchFileEnd {
                batch_id: 7,
                sha256: "abc123".to_string(),
            },
            ControlMessage::ClipboardBatchEnd {
                batch_id: 7,
                batch_hash: "def456".to_string(),
            },
            ControlMessage::ClipboardBatchAbort { batch_id: 7 },
        ];
        for msg in batch_msgs {
            let bytes = encode_frame(&msg).unwrap();
            let decoded: ControlMessage = decode_frame(&bytes[4..]).unwrap();
            assert_eq!(decoded, msg);
        }
    }
}
