use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use fluxdesk_codec::{
    DecodedVideoFrame, DecoderConfig, EncoderConfig, MediaError, VideoDecoder, VideoEncoder,
    create_decoder,
};
use fluxdesk_platform::DisplaySessionGuard;
use fluxdesk_proto::{
    CodecCapability, CursorShapeUpdate, FallbackReason, InputEvent, MediaBackend, NodeCapabilities,
    OsKind, StreamProfile, StreamQualityMode, StreamRequestSpec, TelemetryStats, VideoCodec,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::control::transfer::TransferRecord;
use crate::mux::ControlSession;
use crate::transport::RouteKind;

use super::{
    CLIENT_HEARTBEAT_TIMEOUT, CONTROL_HEARTBEAT_INTERVAL, DEFAULT_FIRST_FRAME_TIMEOUT,
    DEFAULT_RECONFIG_TIMEOUT,
};

/// Explicit finite-state machine phases for the client streaming pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPhase {
    Connecting,
    Negotiating,
    ProbingFirstFrame,
    Streaming,
    Reconfiguring,
    Reconnecting,
    Disconnected,
    Error,
}

/// Reason why the client streaming pipeline exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamExitReason {
    Running = 0,
    LocalClosed = 1,
    PeerEnded = 2,
    Preempted = 3,
    NetworkLost = 4,
}

impl StreamExitReason {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::LocalClosed,
            2 => Self::PeerEnded,
            3 => Self::Preempted,
            4 => Self::NetworkLost,
            _ => Self::Running,
        }
    }
}

/// Real-time UI state snapshot pushed from `pipeline.rs` to GPUI via `watch::Receiver`.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamUiState {
    pub phase: StreamPhase,
    pub session_epoch: u32,
    pub tier_index: usize,
    pub total_tiers: usize,
    pub codec: VideoCodec,
    pub capture_size: (u32, u32),
    pub encode_size: (u32, u32),
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub host_backend: MediaBackend,
    pub client_backend: MediaBackend,
    pub yuv444: bool,
    pub compat_mode: bool,
    pub privacy_screen_active: bool,
    pub host_dpi_scale_pct: u16,
    pub rx_fps: u16,
    pub render_fps: u16,
    pub last_frame_age_ms: u64,
    pub input_uipi_blocked: bool,
    pub status_notice: Option<String>,
    pub last_error: Option<String>,
    pub reconnect_attempt: u8,
    pub reconnect_max: u8,
}

impl StreamUiState {
    pub fn initial(
        phase: StreamPhase,
        session_epoch: u32,
        total_tiers: usize,
        profile: &StreamProfile,
    ) -> Self {
        Self {
            phase,
            session_epoch,
            tier_index: profile.tier_index,
            total_tiers: total_tiers.max(1),
            codec: profile.codec,
            capture_size: (profile.capture_width, profile.capture_height),
            encode_size: (profile.encode_width, profile.encode_height),
            fps: profile.fps,
            bitrate_kbps: profile.bitrate_kbps,
            host_backend: profile.host_backend,
            client_backend: profile.client_backend,
            yuv444: profile.yuv444,
            compat_mode: false,
            privacy_screen_active: false,
            host_dpi_scale_pct: profile.host_dpi_scale_pct,
            rx_fps: 0,
            render_fps: 0,
            last_frame_age_ms: 0,
            input_uipi_blocked: false,
            status_notice: None,
            last_error: None,
            reconnect_attempt: 0,
            reconnect_max: 0,
        }
    }
}

/// Live segmented telemetry surfaced to the in-stream GPUI HUD.
#[derive(Debug, Clone, Default)]
pub struct LiveStreamHudStats {
    pub route: Option<RouteKind>,
    pub stats: TelemetryStats,
    pub local_decode_us: u32,
    pub local_render_us: u32,
}

/// Callback invoked whenever a new decoded video frame is ready for presentation.
pub type DecodedFrameSink = Arc<dyn Fn(DecodedVideoFrame) -> Result<()> + Send + Sync>;

/// Callback invoked whenever the remote host sends a new hardware cursor bitmap.
pub type CursorShapeSink = Arc<dyn Fn(CursorShapeUpdate) + Send + Sync>;

pub type DecoderFactory =
    Arc<dyn Fn(DecoderConfig) -> std::result::Result<Box<dyn VideoDecoder>, MediaError> + Send + Sync>;
pub type EncoderFactory =
    Arc<dyn Fn(EncoderConfig) -> std::result::Result<Box<dyn VideoEncoder>, MediaError> + Send + Sync>;

/// Host-side streaming context passed into `spawn_host_media_pipeline`.
pub struct HostPipelineParams {
    pub session_id: String,
    pub tiers: Vec<StreamProfile>,
    pub host_caps: NodeCapabilities,
    pub client_caps: NodeCapabilities,
    pub client_decoders: Vec<CodecCapability>,
    pub spec: StreamRequestSpec,
    pub display_guard: Option<DisplaySessionGuard>,
    pub initial_game_mode: bool,
    pub initial_privacy_screen: bool,
    pub initial_epoch: u32,
    pub route: RouteKind,
    pub peer_os: OsKind,
    pub peer_name: String,
    pub state_dir: PathBuf,
    pub transfers_dir: PathBuf,
    pub stun_servers: Vec<String>,
    pub preempt_rx: oneshot::Receiver<String>,
    pub graceful_end_rx: oneshot::Receiver<()>,
    pub shutdown: Arc<AtomicBool>,
    pub client_idle_timeout: Duration,
    pub clipboard_channel_rx: Option<mpsc::UnboundedReceiver<ControlSession>>,
    pub on_transfer: Arc<dyn Fn(TransferRecord) + Send + Sync>,
    pub on_exit: Box<dyn FnOnce(bool) + Send + Sync>,
    pub encoder_factory: EncoderFactory,
}

/// Client-side streaming context passed into `spawn_client_media_pipeline`.
pub struct ClientPipelineParams {
    pub negotiated: StreamProfile,
    pub initial_epoch: u32,
    pub total_tiers: usize,
    pub route: RouteKind,
    pub session_id: String,
    pub frame_sink: DecodedFrameSink,
    pub cursor_sink: CursorShapeSink,
    pub hud_stats: Arc<Mutex<LiveStreamHudStats>>,
    pub audio_muted: Arc<AtomicBool>,
    pub clipboard_enabled: Arc<AtomicBool>,
    pub clipboard_shared_hash: Arc<Mutex<Option<String>>>,
    pub clipboard_channel_rx: Option<mpsc::UnboundedReceiver<ControlSession>>,
    pub initial_compat_mode: bool,
    pub stun_servers: Vec<String>,
    pub ended: Arc<AtomicBool>,
    pub preempted_flag: Arc<AtomicBool>,
    pub exit_reason: Arc<AtomicU8>,
    pub ui_state_tx: watch::Sender<StreamUiState>,
    pub decoder_factory: DecoderFactory,
    pub first_frame_timeout: Duration,
    pub reconfig_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
}

impl ClientPipelineParams {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        negotiated: StreamProfile,
        initial_epoch: u32,
        total_tiers: usize,
        route: RouteKind,
        session_id: String,
        frame_sink: DecodedFrameSink,
        cursor_sink: CursorShapeSink,
        hud_stats: Arc<Mutex<LiveStreamHudStats>>,
        audio_muted: Arc<AtomicBool>,
        ended: Arc<AtomicBool>,
        preempted_flag: Arc<AtomicBool>,
        ui_state_tx: watch::Sender<StreamUiState>,
    ) -> Self {
        Self {
            negotiated,
            initial_epoch,
            total_tiers: total_tiers.max(1),
            route,
            session_id,
            frame_sink,
            cursor_sink,
            hud_stats,
            audio_muted,
            clipboard_enabled: Arc::new(AtomicBool::new(true)),
            clipboard_shared_hash: Arc::new(Mutex::new(None)),
            clipboard_channel_rx: None,
            initial_compat_mode: false,
            stun_servers: Vec::new(),
            ended,
            preempted_flag,
            exit_reason: Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8())),
            ui_state_tx,
            decoder_factory: Arc::new(create_decoder),
            first_frame_timeout: DEFAULT_FIRST_FRAME_TIMEOUT,
            reconfig_timeout: DEFAULT_RECONFIG_TIMEOUT,
            heartbeat_interval: CONTROL_HEARTBEAT_INTERVAL,
            heartbeat_timeout: CLIENT_HEARTBEAT_TIMEOUT,
        }
    }
}

pub(super) enum ClientDecodeCmd {
    Frame {
        epoch: u32,
        frame_id: u32,
        is_keyframe: bool,
        capture_ts_us: u32,
        data: Vec<u8>,
    },
    Reconfig {
        epoch: u32,
        profile: StreamProfile,
    },
    Destroy,
}

pub(super) enum ClientDecodeEvent {
    DecoderInitialized {
        epoch: u32,
        tier_index: usize,
        result: std::result::Result<(), String>,
    },
    FrameRendered {
        epoch: u32,
    },
    RequestKeyFrame {
        epoch: u32,
    },
    FallbackTriggered {
        epoch: u32,
        failed_tier: usize,
        reason: FallbackReason,
    },
}

pub(super) enum HostEncoderCmd {
    ForceIdr {
        requested_epoch: u32,
    },
    ReconfigureResolution {
        width: u32,
        height: u32,
        fps: u16,
        bitrate_kbps: u32,
        reset_abr: bool,
    },
    AbrFeedback {
        loss_rate_pct: f32,
        delay_gradient_us: i32,
        delivered_kbps: u32,
        decode_p50_us: u32,
        render_p50_us: u32,
    },
    SetQualityMode {
        mode: StreamQualityMode,
    },
    AdvanceTier {
        session_epoch: u32,
        failed_tier: usize,
        reason: FallbackReason,
    },
    SwitchCompatMode {
        enable: bool,
    },
    SwitchDisplay {
        display_id: String,
    },
    RequestDisplayMatch {
        width: u32,
        height: u32,
        refresh_hz: u16,
    },
    SwitchYuv444 {
        enable: bool,
    },
}

pub(super) enum HostInputCmd {
    Event(InputEvent),
    SetActiveDisplay(Option<String>),
    ReleaseAll,
}
