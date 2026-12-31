use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use fluxdesk_audio::{
    AudioCodecConfig, AudioPlayer, EncodedAudioPacket, create_default_audio_capturer_with_clock,
    create_default_audio_player,
};
use fluxdesk_capture::{CaptureConfig, create_default_capturer_with_clock};
use fluxdesk_codec::{
    DecodedVideoFrame, DecoderConfig, EncoderConfig, MediaError, VideoDecoder, VideoEncoder,
    backend_cli_name, create_decoder,
};
use fluxdesk_input::{KeyMappingMode, create_default_injector};
use fluxdesk_media::{
    AbrController, AbrDecision, AudioJitterBuffer, AudioPop, EASYTIER_SAFE_PAYLOAD_BYTES,
    FrameReassembler, LAN_SAFE_PAYLOAD_BYTES, MediaPacer, MediaPacketizer, PacerPriority,
    RecoveryAction, RecoveryScheduler, min_bitrate_for_route,
};
use fluxdesk_platform::{
    DisplayManager, DisplaySessionGuard, HostPowerGuard, LOG_DISPLAY, LOG_INPUT, LOG_NETWORK,
    LOG_SESSION, LOG_TRANSFER, PrivacyScreenGuard, TimerResolutionGuard,
    attach_thread_to_active_input_desktop, dispatch_sas_native_or_ipc,
    is_foreground_window_uipi_blocked, is_secure_desktop_active,
};
use fluxdesk_proto::{
    ClipboardPayload, CodecCapability, ControlMessage, CursorShapeUpdate, FallbackReason,
    FastNackDatagram, FastPliDatagram, InputEvent, MediaBackend, MediaDatagramHeader,
    MediaDatagramType, NodeCapabilities, OsKind, StreamProfile, StreamRequestSpec, TelemetryStats,
    TwccFeedbackDatagram, VideoCodec, decode_audio_datagram, decode_fast_nack_datagram,
    decode_fast_pli_datagram, decode_mouse_abs_datagram_stamped, decode_mouse_rel_datagram,
    decode_twcc_feedback_datagram, encode_audio_datagram, encode_fast_nack_datagram,
    encode_fast_pli_datagram, encode_frame, encode_media_hello, encode_media_ping, encode_media_pong,
    encode_mouse_abs_datagram, encode_mouse_rel_datagram, encode_twcc_feedback_datagram,
    encode_wire_send_ts, read_frame, stamp_transport_seq, stamp_wire_send_ts, write_frame,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::control::clipboard::{
    ClipboardSink, set_clipboard_sync_enabled, spawn_clipboard_watcher_controlled,
};
use crate::control::clipboard_tree::{
    ClipboardOutbound, ClipboardStreamDest, ClipboardTreeReceiver, stream_clipboard_tree,
};
use crate::control::transfer::TransferRecord;
use crate::mux::{
    ClientMediaChannel, ControlSession, HostMediaChannel, HostMediaSender,
};
use crate::negotiation::{build_profile_ladder, fit_within_bounds};
use crate::transport::RouteKind;

pub const DEFAULT_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_RECONFIG_TIMEOUT: Duration = Duration::from_secs(5);
pub const CONSECUTIVE_ERROR_FALLBACK_THRESHOLD: u32 = 5;
/// Application-level control-plane heartbeat interval.
pub const CONTROL_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// Client-side silence threshold before declaring the remote connection lost (10 s Ping + 6 s grace).
pub const CLIENT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(16);
/// Client-side silence threshold before surfacing a transient unstable-network notice.
pub const CLIENT_NETWORK_UNSTABLE_THRESHOLD: Duration = Duration::from_secs(4);
/// Host-side silence threshold before releasing capture/encoder for a vanished client.
pub const HOST_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(25);
const ABR_EPOCH_WARMUP: Duration = Duration::from_secs(4);
const NACK_RING_CAPACITY: usize = 48;
const NACK_RING_MAX_BYTES: usize = 16 * 1024 * 1024;
const DIRECT_P2P_SAFE_PAYLOAD_BYTES: usize = 1280;
/// Conservative initial bitrate cap while a WAN session is still on an unpromoted EasyTier
/// tunnel (which may start on a narrow public Relay). Prevents an initial 16 Mbps 4K IDR flood
/// from congesting the relay and starving mTLS-TCP `UdpPunchOffer` signaling before direct UDP
/// P2P upgrades; immediately restored to full negotiated bitrate once direct UDP activates.
const WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS: u32 = 4_500;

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

enum ClientDecodeCmd {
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

enum ClientDecodeEvent {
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

enum HostEncoderCmd {
    ForceIdr,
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

enum HostInputCmd {
    Event(InputEvent),
    SetActiveDisplay(Option<String>),
    ReleaseAll,
}

fn resend_nack_shards(
    nack_ring: &Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>,
    pacer: &Mutex<MediaPacer>,
    pacer_notify: &Notify,
    frame_id: u32,
    block_idx: u8,
    base_shard_idx: u16,
    missing_bitmap: u64,
) {
    let base = usize::from(base_shard_idx);
    let resend: Vec<Vec<u8>> = nack_ring
        .lock()
        .ok()
        .and_then(|ring| {
            ring.iter()
                .find(|(fid, _)| *fid == frame_id)
                .map(|(_, shards)| {
                    shards
                        .iter()
                        .filter(|pkt| {
                            MediaDatagramHeader::decode(pkt).ok().is_some_and(|h| {
                                h.block_idx == block_idx
                                    && usize::from(h.packet_idx) >= base
                                    && usize::from(h.packet_idx) < base + 64
                                    && (missing_bitmap
                                        & (1u64 << (usize::from(h.packet_idx) - base)))
                                        != 0
                            })
                        })
                        .cloned()
                        .collect()
                })
        })
        .unwrap_or_default();
    if !resend.is_empty() {
        if let Ok(mut p) = pacer.lock() {
            for pkt in resend {
                p.push_retransmit(pkt);
            }
        }
        pacer_notify.notify_one();
    }
}

fn flush_pending_wheel(
    pending_wheel: &mut Option<(i32, i32)>,
    wheel_flush_deadline: &mut Option<tokio::time::Instant>,
    last_wheel_sent: &mut Instant,
    ctrl_out_tx: &mpsc::UnboundedSender<ControlMessage>,
) -> bool {
    let Some((acc_dx, acc_dy)) = pending_wheel.take() else {
        return true;
    };
    *wheel_flush_deadline = None;
    *last_wheel_sent = Instant::now();
    let dx = acc_dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let dy = acc_dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    if dx == 0 && dy == 0 {
        return true;
    }
    ctrl_out_tx
        .send(ControlMessage::Input(InputEvent::MouseWheel { dx, dy }))
        .is_ok()
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Bridge local outgoing and remote incoming clipboard payloads (legacy text/image/small files
/// AND streamed folder/large-file trees) over a dedicated secondary mTLS-TCP `ControlSession`
/// whenever attached, seamlessly falling back to the primary control channel (`fallback_ctrl_tx`)
/// if the secondary channel is unavailable.
fn spawn_dedicated_clipboard_channel_bridge(
    session_id: String,
    mut clip_rx: mpsc::UnboundedReceiver<ClipboardOutbound>,
    fallback_ctrl_tx: mpsc::UnboundedSender<ControlMessage>,
    clip_sink: ClipboardSink,
    mut channel_rx: Option<mpsc::UnboundedReceiver<ControlSession>>,
    label: &'static str,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let initial_attach_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        let mut chan_closed = channel_rx.is_none();
        let mut clip_rx_closed = false;
        let mut dedicated_tx: Option<mpsc::Sender<ControlMessage>> = None;
        let mut dedicated_reader = AbortOnDrop(None);
        let mut dedicated_writer = AbortOnDrop(None);
        let mut active_stream = AbortOnDrop(None);
        let mut active_stream_abort_info: Option<(u64, ClipboardStreamDest)> = None;
        let mut next_batch_id: u64 = 1;

        let attach_session = |sess: ControlSession,
                              dedicated_tx: &mut Option<mpsc::Sender<ControlMessage>>,
                              dedicated_reader: &mut AbortOnDrop,
                              dedicated_writer: &mut AbortOnDrop| {
            let (mut rd, mut wr, _, _, _, _) = sess.into_split();
            // Bounded capacity (16 x 256 KB = 4 MB max in-flight) enforces true TCP backpressure
            // while streaming large folders over LAN or slow WAN links.
            let (w_tx, mut w_rx) = mpsc::channel::<ControlMessage>(16);
            let sink_rd = clip_sink.clone();
            let sid_log = session_id.clone();
            info!(
                target: LOG_TRANSFER,
                "{label} attached dedicated clipboard mTLS-TCP channel (session_id={sid_log})"
            );
            *dedicated_reader = AbortOnDrop(Some(tokio::spawn(async move {
                let mut tree_rx = ClipboardTreeReceiver::new(sink_rd.clone());
                loop {
                    match read_frame(&mut rd).await {
                        Ok(ControlMessage::ClipboardUpdate { payload, .. }) => {
                            sink_rd.apply_in_background(payload);
                        }
                        Ok(other) => {
                            let _ = tree_rx.handle_message(other).await;
                        }
                        Err(err) => {
                            debug!(
                                target: LOG_TRANSFER,
                                "{label} dedicated clipboard channel read ended: {err:#}"
                            );
                            break;
                        }
                    }
                }
            })));
            *dedicated_writer = AbortOnDrop(Some(tokio::spawn(async move {
                while let Some(msg) = w_rx.recv().await {
                    if let Err(err) = write_frame(&mut wr, &msg).await {
                        warn!(
                            target: LOG_TRANSFER,
                            "{label} dedicated clipboard channel write failed: {err:#}"
                        );
                        break;
                    }
                }
            })));
            *dedicated_tx = Some(w_tx);
        };

        loop {
            tokio::select! {
                maybe_sess = async {
                    match channel_rx.as_mut() {
                        Some(rx) if !chan_closed => rx.recv().await,
                        _ => std::future::pending().await,
                    }
                } => {
                    match maybe_sess {
                        Some(sess) => {
                            attach_session(
                                sess,
                                &mut dedicated_tx,
                                &mut dedicated_reader,
                                &mut dedicated_writer,
                            );
                        }
                        None => {
                            chan_closed = true;
                            if clip_rx_closed && dedicated_reader.0.is_none() {
                                break;
                            }
                        }
                    }
                }
                maybe_outbound = async {
                    if clip_rx_closed {
                        std::future::pending().await
                    } else {
                        clip_rx.recv().await
                    }
                } => {
                    let Some(outbound) = maybe_outbound else {
                        clip_rx_closed = true;
                        if chan_closed && dedicated_reader.0.is_none() {
                            break;
                        }
                        continue;
                    };

                    // Cancel any stale in-flight folder stream so the newest clipboard copy wins.
                    if let Some(handle) = active_stream.0.take() {
                        let unfinished = !handle.is_finished();
                        handle.abort();
                        if unfinished {
                            if let Some((old_id, old_dest)) = active_stream_abort_info.take() {
                                old_dest.try_send_abort(old_id);
                            }
                        } else {
                            active_stream_abort_info = None;
                        }
                    }

                    // If a clipboard item fires immediately upon session start, wait briefly for
                    // the secondary channel handshake so bulk payloads avoid the primary stream.
                    if dedicated_tx.is_none() && !chan_closed {
                        if let Some(rx) = channel_rx.as_mut() {
                            if tokio::time::Instant::now() < initial_attach_deadline {
                                if let Ok(res) =
                                    tokio::time::timeout_at(initial_attach_deadline, rx.recv())
                                        .await
                                {
                                    match res {
                                        Some(sess) => attach_session(
                                            sess,
                                            &mut dedicated_tx,
                                            &mut dedicated_reader,
                                            &mut dedicated_writer,
                                        ),
                                        None => chan_closed = true,
                                    }
                                }
                            }
                        }
                    }

                    match outbound {
                        ClipboardOutbound::Legacy(payload) => {
                            let msg = ControlMessage::ClipboardUpdate {
                                session_id: session_id.clone(),
                                payload,
                            };
                            if let Some(tx) = dedicated_tx.as_ref() {
                                match tx.send(msg).await {
                                    Ok(()) => continue,
                                    Err(send_err) => {
                                        dedicated_tx = None;
                                        let _ = fallback_ctrl_tx.send(send_err.0);
                                    }
                                }
                            } else {
                                let _ = fallback_ctrl_tx.send(msg);
                            }
                        }
                        ClipboardOutbound::Tree(tree) => {
                            let batch_id = next_batch_id;
                            next_batch_id = next_batch_id.wrapping_add(1).max(1);
                            let dest = match dedicated_tx.as_ref() {
                                Some(tx) if !tx.is_closed() => {
                                    ClipboardStreamDest::Dedicated(tx.clone())
                                }
                                _ => {
                                    dedicated_tx = None;
                                    ClipboardStreamDest::Fallback(fallback_ctrl_tx.clone())
                                }
                            };
                            let abort_dest = dest.clone();
                            let sid = session_id.clone();
                            let shared_hash = clip_sink.shared_hash();
                            active_stream_abort_info = Some((batch_id, abort_dest));
                            active_stream = AbortOnDrop(Some(tokio::spawn(async move {
                                match stream_clipboard_tree(sid, batch_id, tree, dest).await {
                                    Ok(batch_hash) => {
                                        if let Ok(mut g) = shared_hash.lock() {
                                            *g = Some(batch_hash);
                                        }
                                    }
                                    Err(err) => {
                                        warn!(
                                            target: LOG_TRANSFER,
                                            "{label} clipboard tree stream failed: {err:#}"
                                        );
                                    }
                                }
                            })));
                        }
                    }
                }
            }
        }
    })
}

fn is_discrete_input_event(ev: &InputEvent) -> bool {
    matches!(
        ev,
        InputEvent::Key { .. }
            | InputEvent::MouseButton { .. }
            | InputEvent::MouseButtonAbs { .. }
            | InputEvent::MouseWheel { .. }
    )
}

const MOUSE_ABS_REORDER_IDLE_RESET: Duration = Duration::from_secs(2);

/// Drops stale out-of-order UDP `MouseMoveAbs` datagrams using the sender's `capture_ts_us`
/// while preserving compatibility with legacy `ts_us == 0` senders and 71.5-minute u32 wrap.
#[derive(Debug, Default)]
struct MouseAbsReorderFilter {
    last: Option<(u32, u32, Instant)>,
}

impl MouseAbsReorderFilter {
    fn accept(&mut self, epoch: u32, ts_us: u32, now: Instant) -> bool {
        if ts_us == 0 {
            return true;
        }
        if let Some((last_epoch, last_ts, last_at)) = self.last {
            if epoch == last_epoch
                && now.saturating_duration_since(last_at) < MOUSE_ABS_REORDER_IDLE_RESET
                && (ts_us.wrapping_sub(last_ts) as i32) < 0
            {
                return false;
            }
        }
        self.last = Some((epoch, ts_us, now));
        true
    }
}

/// Host-side streaming pipeline driving Capture -> CSC -> Encode -> Smooth-Paced AEAD UDP
/// (with multi-block RS-FEC, NACK ring buffer, GCC ABR), mTLS-TCP control/input/cursor/clipboard,
/// UDP mouse/FastNack/FastPli/TWCC, and cross-endpoint fallback / compatibility tier switching.
pub fn spawn_host_media_pipeline(
    session: ControlSession,
    mut media_channel: HostMediaChannel,
    params: HostPipelineParams,
) {
    let (mut ctrl_recv, mut ctrl_send, _, _, _, _) = session.into_split();
    let media_tx = media_channel.sender();
    let initial_profile = params
        .tiers
        .first()
        .cloned()
        .expect("HostPipelineParams requires at least one negotiated tier");

    let shutdown = Arc::clone(&params.shutdown);
    let clean_ended = Arc::new(AtomicBool::new(false));
    let live_loss_bps = Arc::new(AtomicU32::new(0));
    let host_rtt_us = Arc::new(AtomicU32::new(if matches!(params.route, RouteKind::LanDirect) {
        2_000
    } else {
        25_000
    }));
    let host_in_ev = Arc::new(AtomicU32::new(0));
    let manual_quality_override = Arc::new(AtomicBool::new(false));
    let active_epoch = Arc::new(AtomicU32::new(params.initial_epoch.max(1)));
    let nack_ring: Arc<Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(NACK_RING_CAPACITY)));
    let is_wan_route = !matches!(params.route, RouteKind::LanDirect);
    let is_easytier_tunnel = matches!(
        params.route,
        RouteKind::EasyTierP2p | RouteKind::EasyTierRelay
    );
    let initial_pacer_kbps = if is_easytier_tunnel {
        initial_profile
            .bitrate_kbps
            .min(WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS)
    } else {
        initial_profile.bitrate_kbps
    };
    let mut initial_pacer = MediaPacer::new(initial_pacer_kbps, Instant::now());
    if is_wan_route {
        initial_pacer.set_wan_mode(true);
    } else {
        initial_pacer.set_lan_smoothing(true);
    }
    if is_easytier_tunnel {
        // Pre-warm STUN reflexive candidates in the background while capture/encoder initialize so
        // the host can answer `UdpPunchOffer` immediately from cache without a ~450ms probe stall.
        let media_prewarm = media_tx.clone();
        let stun_prewarm = params.stun_servers.clone();
        tokio::spawn(async move {
            let _ = media_prewarm.discover_candidates(&stun_prewarm).await;
        });
    }
    let pacer = Arc::new(Mutex::new(initial_pacer));
    let pacer_notify = Arc::new(Notify::new());

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let (enc_cmd_tx, enc_cmd_rx) = mpsc::unbounded_channel::<HostEncoderCmd>();
    let (input_tx, input_rx) = std::sync::mpsc::channel::<HostInputCmd>();

    let init_mode = if params.initial_game_mode {
        KeyMappingMode::GameRawPassthrough
    } else {
        KeyMappingMode::OfficeIntuitive
    };
    let peer_os = params.peer_os;
    let init_display = params.spec.display_id.clone();
    let shutdown_input = Arc::clone(&shutdown);
    let ctrl_out_uipi = ctrl_out_tx.clone();
    let input_thread = std::thread::Builder::new()
        .name("fluxdesk-host-input".to_string())
        .spawn(move || {
            let mut injector = create_default_injector(peer_os, init_mode).ok();
            if let Some(ref mut inj) = injector {
                inj.set_active_display(init_display.as_deref());
            }
            let _ = attach_thread_to_active_input_desktop();
            let mut last_secure_state = is_secure_desktop_active();
            let mut last_sec_check = Instant::now() - Duration::from_secs(1);
            let mut last_uipi_check = Instant::now() - Duration::from_secs(1);
            let mut last_uipi_blocked = false;

            while !shutdown_input.load(Ordering::Relaxed) {
                match input_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(HostInputCmd::Event(ev)) => {
                        if last_sec_check.elapsed() >= Duration::from_millis(250) {
                            last_sec_check = Instant::now();
                            let sec_now = is_secure_desktop_active();
                            if sec_now != last_secure_state {
                                last_secure_state = sec_now;
                                let _ = attach_thread_to_active_input_desktop();
                            }
                        }
                        if is_discrete_input_event(&ev)
                            && last_uipi_check.elapsed() >= Duration::from_millis(500)
                        {
                            last_uipi_check = Instant::now();
                            let blocked_now = is_foreground_window_uipi_blocked();
                            if blocked_now != last_uipi_blocked {
                                last_uipi_blocked = blocked_now;
                                if blocked_now {
                                    warn!(target: LOG_INPUT, "host foreground window is elevated above FluxDesk user session; Windows UIPI will block simulated input");
                                }
                                let _ = ctrl_out_uipi.send(ControlMessage::InputBlockedByUipi {
                                    active: blocked_now,
                                });
                            }
                        }
                        if let Some(ref mut inj) = injector {
                            let _ = inj.inject(&ev);
                        }
                    }
                    Ok(HostInputCmd::SetActiveDisplay(did)) => {
                        if let Some(ref mut inj) = injector {
                            inj.set_active_display(did.as_deref());
                        }
                    }
                    Ok(HostInputCmd::ReleaseAll) => {
                        if let Some(ref mut inj) = injector {
                            let _ = inj.release_all();
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if last_uipi_blocked && last_uipi_check.elapsed() >= Duration::from_secs(1) {
                            last_uipi_check = Instant::now();
                            if !is_foreground_window_uipi_blocked() {
                                last_uipi_blocked = false;
                                let _ = ctrl_out_uipi.send(ControlMessage::InputBlockedByUipi {
                                    active: false,
                                });
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            if let Some(ref mut inj) = injector {
                let _ = inj.release_all();
            }
        })
        .ok();

    let state_dir = params.state_dir.clone();
    let initial_privacy_active = params.initial_privacy_screen;
    let privacy_guard: Arc<Mutex<Option<PrivacyScreenGuard>>> = Arc::new(Mutex::new(
        if initial_privacy_active {
            match PrivacyScreenGuard::activate(&state_dir, true) {
                Ok(pg) => {
                    let _ = ctrl_out_tx.send(ControlMessage::PrivacyScreenState {
                        active: true,
                        reason: None,
                    });
                    Some(pg)
                }
                Err(err) => {
                    let _ = ctrl_out_tx.send(ControlMessage::PrivacyScreenState {
                        active: false,
                        reason: Some(format!("隐私屏激活失败: {err}")),
                    });
                    None
                }
            }
        } else {
            None
        },
    ));
    let session_clock = Instant::now();
    let capture_game_mode = Arc::new(AtomicBool::new(params.spec.game_mode));

    // Task A: Unified mTLS-TCP writer (signaling, cursor shapes, clipboard, telemetry).
    let shutdown_tw = Arc::clone(&shutdown);
    let session_id_preempt = params.session_id.clone();
    let mut preempt_rx = params.preempt_rx;
    let mut preempt_closed = false;
    let mut graceful_end_rx = params.graceful_end_rx;
    let mut graceful_end_closed = false;
    let clean_ended_preempt = Arc::clone(&clean_ended);
    let ctrl_write_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                res = &mut preempt_rx, if !preempt_closed => {
                    match res {
                        Ok(by_device_name) => {
                            clean_ended_preempt.store(true, Ordering::Relaxed);
                            let _ = write_frame(&mut ctrl_send, &ControlMessage::SessionPreempted {
                                session_id: session_id_preempt.clone(),
                                by_device_name,
                            }).await;
                            shutdown_tw.store(true, Ordering::Relaxed);
                            break;
                        }
                        Err(_) => {
                            preempt_closed = true;
                        }
                    }
                }
                res = &mut graceful_end_rx, if !graceful_end_closed => {
                    match res {
                        Ok(()) => {
                            clean_ended_preempt.store(true, Ordering::Relaxed);
                            let _ = write_frame(&mut ctrl_send, &ControlMessage::EndStream {
                                session_id: session_id_preempt.clone(),
                            }).await;
                            shutdown_tw.store(true, Ordering::Relaxed);
                            break;
                        }
                        Err(_) => {
                            graceful_end_closed = true;
                        }
                    }
                }
                maybe_msg = ctrl_out_rx.recv() => {
                    let Some(msg) = maybe_msg else { break; };
                    if let Err(err) = write_frame(&mut ctrl_send, &msg).await {
                        warn!(target: LOG_NETWORK, "host mTLS-TCP ctrl write failed: {err:#}");
                        shutdown_tw.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
    });

    // Task B: Host clipboard watcher -> dedicated mTLS-TCP clipboard channel (fallback: primary ctrl).
    let host_clip_enabled = Arc::new(AtomicBool::new(params.spec.enable_clipboard_sync));
    let host_clip_sink = ClipboardSink::with_enabled(Arc::clone(&host_clip_enabled));
    let host_clip_hash = host_clip_sink.shared_hash();
    let (host_clip_tx, host_clip_rx) = mpsc::unbounded_channel::<ClipboardOutbound>();
    let host_clip_watcher = spawn_clipboard_watcher_controlled(
        "host".to_string(),
        host_clip_tx,
        host_clip_hash,
        Arc::clone(&host_clip_enabled),
    );
    let host_clip_fwd_task = spawn_dedicated_clipboard_channel_bridge(
        params.session_id.clone(),
        host_clip_rx,
        ctrl_out_tx.clone(),
        host_clip_sink.clone(),
        params.clipboard_channel_rx,
        "host",
    );

    // Task C: Unified mTLS-TCP reader (Input, RequestKeyFrame, Fallback, SwitchCompat/Display/Yuv444, DisplayMatch, Feedback, Clipboard, EndStream).
    let shutdown_tr = Arc::clone(&shutdown);
    let clean_ended_tr = Arc::clone(&clean_ended);
    let input_tx_tr = input_tx.clone();
    let privacy_tr = Arc::clone(&privacy_guard);
    let state_dir_tr = state_dir.clone();
    let enc_cmd_tr = enc_cmd_tx.clone();
    let ctrl_out_tr = ctrl_out_tx.clone();
    let host_clip_enabled_tr = Arc::clone(&host_clip_enabled);
    let capture_game_mode_tr = Arc::clone(&capture_game_mode);
    let host_in_tr = Arc::clone(&host_in_ev);
    let manual_q_tr = Arc::clone(&manual_quality_override);
    let loss_tr = Arc::clone(&live_loss_bps);
    let feedback_epoch_origin = Instant::now();
    let last_udp_twcc_ms = Arc::new(AtomicU64::new(0));
    let last_udp_twcc_tr = Arc::clone(&last_udp_twcc_ms);
    let last_client_activity_ms = Arc::new(AtomicU64::new(0));
    let last_client_activity_tr = Arc::clone(&last_client_activity_ms);
    let client_idle_timeout = params.client_idle_timeout;
    let media_tx_punch_tr = media_tx.clone();
    let epoch_punch_tr = Arc::clone(&active_epoch);
    let stun_servers_tr = params.stun_servers.clone();
    let ctrl_read_task = tokio::spawn(async move {
        let clip_sink = host_clip_sink;
        let mut clip_tree_rx = ClipboardTreeReceiver::new(clip_sink.clone());
        let mut last_idr_log_at = Instant::now() - Duration::from_secs(1);
        let idle_check_period = client_idle_timeout
            .checked_div(4)
            .unwrap_or(Duration::from_millis(500))
            .clamp(Duration::from_millis(50), Duration::from_secs(2));
        let mut idle_tick = tokio::time::interval(idle_check_period);
        idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let frame_res = tokio::select! {
                _ = idle_tick.tick() => {
                    if shutdown_tr.load(Ordering::Relaxed) {
                        break;
                    }
                    let now_ms = feedback_epoch_origin.elapsed().as_millis() as u64;
                    let last_ms = last_client_activity_tr.load(Ordering::Relaxed);
                    let idle_ms = now_ms.saturating_sub(last_ms);
                    if idle_ms >= client_idle_timeout.as_millis() as u64 {
                        warn!(
                            target: LOG_SESSION,
                            "host session timed out waiting for client heartbeat ({idle_ms}ms idle); releasing pipeline"
                        );
                        shutdown_tr.store(true, Ordering::Relaxed);
                        break;
                    }
                    continue;
                }
                res = read_frame(&mut ctrl_recv) => res,
            };
            if frame_res.is_ok() {
                last_client_activity_tr.store(
                    feedback_epoch_origin.elapsed().as_millis() as u64,
                    Ordering::Relaxed,
                );
            }
            match frame_res {
                Ok(ControlMessage::Ping { nonce, sent_at_ms }) => {
                    if let Ok(g) = privacy_tr.lock() {
                        if let Some(ref pg) = *g {
                            pg.feed_heartbeat();
                        }
                    }
                    let _ = ctrl_out_tr.send(ControlMessage::Pong { nonce, sent_at_ms });
                }
                Ok(ControlMessage::Pong { .. }) => {
                    if let Ok(g) = privacy_tr.lock() {
                        if let Some(ref pg) = *g {
                            pg.feed_heartbeat();
                        }
                    }
                }
                Ok(ControlMessage::Input(ev)) => {
                    if let InputEvent::KeyMappingModeChanged { game_mode } = ev {
                        capture_game_mode_tr.store(game_mode, Ordering::Relaxed);
                    }
                    host_in_tr.fetch_add(1, Ordering::Relaxed);
                    if let Ok(g) = privacy_tr.lock() {
                        if let Some(ref pg) = *g {
                            pg.feed_heartbeat();
                        }
                    }
                    let _ = input_tx_tr.send(HostInputCmd::Event(ev));
                }
                Ok(ControlMessage::RequestKeyFrame {
                    session_epoch,
                    last_good_frame_id,
                }) => {
                    if last_idr_log_at.elapsed() >= Duration::from_millis(500) {
                        last_idr_log_at = Instant::now();
                        info!(
                            target: LOG_DISPLAY,
                            "host received RequestKeyFrame: epoch={} last_good={:?}",
                            session_epoch, last_good_frame_id
                        );
                    }
                    let _ = enc_cmd_tr.send(HostEncoderCmd::ForceIdr);
                }
                Ok(ControlMessage::FallbackRequest {
                    session_epoch,
                    failed_tier,
                    reason,
                }) => {
                    warn!(
                        "host received FallbackRequest: epoch={} failed_tier={} reason={:?}",
                        session_epoch, failed_tier, reason
                    );
                    let _ = enc_cmd_tr.send(HostEncoderCmd::AdvanceTier {
                        session_epoch,
                        failed_tier,
                        reason,
                    });
                }
                Ok(ControlMessage::SwitchCompatMode { enable }) => {
                    info!("host received SwitchCompatMode: enable={enable}");
                    let _ = enc_cmd_tr.send(HostEncoderCmd::SwitchCompatMode { enable });
                }
                Ok(ControlMessage::SwitchYuv444 { enable }) => {
                    info!("host received SwitchYuv444: enable={enable}");
                    let _ = enc_cmd_tr.send(HostEncoderCmd::SwitchYuv444 { enable });
                }
                Ok(ControlMessage::SwitchDisplay { display_id }) => {
                    info!("host received SwitchDisplay: display_id={display_id}");
                    if display_id != "__virtual__" {
                        let _ = input_tx_tr
                            .send(HostInputCmd::SetActiveDisplay(Some(display_id.clone())));
                    }
                    let _ = enc_cmd_tr.send(HostEncoderCmd::SwitchDisplay { display_id });
                }
                Ok(ControlMessage::RequestDisplayMatch { width, height }) => {
                    info!("host received RequestDisplayMatch: {width}x{height}");
                    let _ = enc_cmd_tr.send(HostEncoderCmd::RequestDisplayMatch {
                        width,
                        height,
                        refresh_hz: 60,
                    });
                }
                Ok(ControlMessage::RequestStreamReconfig {
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                }) => {
                    manual_q_tr.store(true, Ordering::Relaxed);
                    let _ = enc_cmd_tr.send(HostEncoderCmd::ReconfigureResolution {
                        width,
                        height,
                        fps,
                        bitrate_kbps,
                        reset_abr: true,
                    });
                }
                Ok(ControlMessage::ReceiverFeedback {
                    loss_rate_pct,
                    delay_gradient_us,
                    delivered_kbps,
                    ..
                }) => {
                    if let Ok(g) = privacy_tr.lock() {
                        if let Some(ref pg) = *g {
                            pg.feed_heartbeat();
                        }
                    }
                    let loss_ratio = (loss_rate_pct / 100.0).clamp(0.0, 1.0);
                    loss_tr.store((loss_ratio * 10_000.0).round() as u32, Ordering::Relaxed);
                    // UDP TwccFeedback already feeds ABR every 200ms with live RTT; only forward
                    // TCP ReceiverFeedback to ABR when UDP feedback has been silent >= 1000ms.
                    let now_ms = feedback_epoch_origin.elapsed().as_millis() as u64;
                    let last_udp = last_udp_twcc_tr.load(Ordering::Relaxed);
                    if last_udp == 0 || now_ms.saturating_sub(last_udp) >= 1_000 {
                        let _ = enc_cmd_tr.send(HostEncoderCmd::AbrFeedback {
                            loss_rate_pct,
                            delay_gradient_us,
                            delivered_kbps,
                        });
                    }
                }
                Ok(ControlMessage::ClipboardUpdate { payload, .. }) => {
                    clip_sink.apply_in_background(payload);
                }
                Ok(ControlMessage::ClipboardSyncToggle { enabled }) => {
                    info!(target: LOG_TRANSFER, "host received ClipboardSyncToggle: enabled={enabled}");
                    set_clipboard_sync_enabled(&host_clip_enabled_tr, enabled);
                }
                Ok(ControlMessage::SendSas) => {
                    let _ = input_tx_tr.send(HostInputCmd::ReleaseAll);
                    match dispatch_sas_native_or_ipc() {
                        Ok(()) => {
                            let _ = ctrl_out_tr.send(ControlMessage::SasResult {
                                ok: true,
                                reason: None,
                            });
                        }
                        Err(err) => {
                            warn!(
                                "SendSAS dispatch requires LocalSystem or running FluxDeskService ({err:#})"
                            );
                            let _ = ctrl_out_tr.send(ControlMessage::SasResult {
                                ok: false,
                                reason: Some("Ctrl+Alt+Del 需要被控端运行 FluxDeskService 服务".to_string()),
                            });
                        }
                    }
                }
                Ok(ControlMessage::PrivacyScreenToggle { enabled }) => {
                    if let Ok(mut guard) = privacy_tr.lock() {
                        if enabled {
                            if guard.is_none() {
                                match PrivacyScreenGuard::activate(&state_dir_tr, true) {
                                    Ok(pg) => {
                                        *guard = Some(pg);
                                        let _ = ctrl_out_tr.send(
                                            ControlMessage::PrivacyScreenState {
                                                active: true,
                                                reason: None,
                                            },
                                        );
                                    }
                                    Err(err) => {
                                        warn!("failed to activate privacy screen: {err:#}");
                                        let _ = ctrl_out_tr.send(
                                            ControlMessage::PrivacyScreenState {
                                                active: false,
                                                reason: Some(format!("隐私屏不可用: {err}")),
                                            },
                                        );
                                    }
                                }
                            } else {
                                let _ = ctrl_out_tr.send(ControlMessage::PrivacyScreenState {
                                    active: true,
                                    reason: None,
                                });
                            }
                        } else {
                            *guard = None;
                            let _ = ctrl_out_tr.send(ControlMessage::PrivacyScreenState {
                                active: false,
                                reason: None,
                            });
                        }
                    }
                }
                Ok(ControlMessage::UdpPunchOffer {
                    session_id,
                    candidates,
                }) => {
                    if media_tx_punch_tr.is_direct_udp_active() {
                        continue;
                    }
                    let remote_addrs: Vec<SocketAddr> = candidates
                        .into_iter()
                        .filter_map(|s| s.parse::<SocketAddr>().ok())
                        .filter(|a| !a.ip().is_loopback() && !a.ip().is_unspecified() && a.port() != 0)
                        .collect();
                    let media_punch = media_tx_punch_tr.clone();
                    let ctrl_punch = ctrl_out_tr.clone();
                    let shutdown_punch = Arc::clone(&shutdown_tr);
                    let epoch_punch = Arc::clone(&epoch_punch_tr);
                    let stun_servers = stun_servers_tr.clone();
                    tokio::spawn(async move {
                        let host_cands = media_punch.discover_candidates(&stun_servers).await;
                        if !host_cands.is_empty() {
                            let cand_strings: Vec<String> =
                                host_cands.iter().map(|a| a.to_string()).collect();
                            info!(
                                "host sending UdpPunchOffer ({} candidates: {:?}, remote={:?})",
                                cand_strings.len(),
                                cand_strings,
                                remote_addrs
                            );
                            let _ = ctrl_punch.send(ControlMessage::UdpPunchOffer {
                                session_id,
                                candidates: cand_strings,
                            });
                        }
                        if remote_addrs.is_empty() {
                            return;
                        }
                        let start = Instant::now();
                        while start.elapsed() < Duration::from_millis(5000)
                            && !shutdown_punch.load(Ordering::Relaxed)
                            && !media_punch.is_direct_udp_active()
                        {
                            let ep = epoch_punch.load(Ordering::Relaxed);
                            for &target in &remote_addrs {
                                let _ = media_punch.send_punch_probe(target, ep).await;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    });
                }
                Ok(ControlMessage::EndStream { .. }) => {
                    info!("host received EndStream from client");
                    clean_ended_tr.store(true, Ordering::Relaxed);
                    shutdown_tr.store(true, Ordering::Relaxed);
                    break;
                }
                Ok(other) => {
                    let _ = clip_tree_rx.handle_message(other).await;
                }
                Err(err) => {
                    warn!("host mTLS-TCP ctrl read ended: {err:#}");
                    shutdown_tr.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        let _ = input_tx_tr.send(HostInputCmd::ReleaseAll);
    });

    // Task D: Native AEAD UDP datagram reader (MouseRel/Abs, FastNack, FastPli, TwccFeedback, MediaPing).
    let shutdown_udp = Arc::clone(&shutdown);
    let input_tx_udp = input_tx.clone();
    let host_in_udp = Arc::clone(&host_in_ev);
    let nack_ring_udp = Arc::clone(&nack_ring);
    let pacer_udp = Arc::clone(&pacer);
    let pacer_notify_udp = Arc::clone(&pacer_notify);
    let enc_cmd_udp = enc_cmd_tx.clone();
    let loss_udp = Arc::clone(&live_loss_bps);
    let rtt_udp = Arc::clone(&host_rtt_us);
    let last_udp_twcc_udp = Arc::clone(&last_udp_twcc_ms);
    let last_client_activity_udp = Arc::clone(&last_client_activity_ms);
    let epoch_udp = Arc::clone(&active_epoch);
    let media_tx_pong = media_tx.clone();
    let udp_read_task = tokio::spawn(async move {
        let mut mouse_abs_filter = MouseAbsReorderFilter::default();
        while !shutdown_udp.load(Ordering::Relaxed) {
            let Some(bytes) = media_channel.recv_datagram().await else {
                break;
            };
            last_client_activity_udp.store(
                feedback_epoch_origin.elapsed().as_millis() as u64,
                Ordering::Relaxed,
            );
            if let Some((dx, dy)) = decode_mouse_rel_datagram(&bytes) {
                host_in_udp.fetch_add(1, Ordering::Relaxed);
                let _ = input_tx_udp.send(HostInputCmd::Event(InputEvent::MouseMoveRel { dx, dy }));
            } else if let Some((dg_epoch, display_id, x, y, ts_us)) =
                decode_mouse_abs_datagram_stamped(&bytes)
            {
                if mouse_abs_filter.accept(dg_epoch, ts_us, Instant::now()) {
                    host_in_udp.fetch_add(1, Ordering::Relaxed);
                    let _ = input_tx_udp.send(HostInputCmd::Event(InputEvent::MouseMoveAbs {
                        display_id,
                        x,
                        y,
                    }));
                }
            } else if let Some(nack) = decode_fast_nack_datagram(&bytes) {
                if nack.session_epoch == epoch_udp.load(Ordering::Relaxed) {
                    resend_nack_shards(
                        &nack_ring_udp,
                        &pacer_udp,
                        &pacer_notify_udp,
                        nack.frame_id,
                        nack.block_idx,
                        nack.base_shard_idx,
                        nack.missing_bitmap,
                    );
                }
            } else if let Some(pli) = decode_fast_pli_datagram(&bytes) {
                if pli.session_epoch == epoch_udp.load(Ordering::Relaxed) {
                    let _ = enc_cmd_udp.send(HostEncoderCmd::ForceIdr);
                }
            } else if let Some(twcc) = decode_twcc_feedback_datagram(&bytes) {
                let now_ms = (feedback_epoch_origin.elapsed().as_millis() as u64).max(1);
                last_udp_twcc_udp.store(now_ms, Ordering::Relaxed);
                let loss_rate_pct = (f32::from(twcc.loss_rate_bps)) / 100.0;
                loss_udp.store(u32::from(twcc.loss_rate_bps), Ordering::Relaxed);
                if twcc.rtt_us >= 500 && twcc.rtt_us <= 2_000_000 {
                    rtt_udp.store(twcc.rtt_us, Ordering::Relaxed);
                }
                let _ = enc_cmd_udp.send(HostEncoderCmd::AbrFeedback {
                    loss_rate_pct,
                    delay_gradient_us: twcc.delay_gradient_us,
                    delivered_kbps: twcc.delivered_kbps,
                });
            } else if let Ok(hdr) = MediaDatagramHeader::decode(&bytes) {
                if hdr.packet_type() == Some(MediaDatagramType::MediaPing) {
                    let pong = encode_media_pong(hdr.session_epoch, hdr.frame_id, hdr.capture_ts_us);
                    let _ = media_tx_pong.try_send_datagram(&pong);
                }
            }
        }
    });

    // Task E: Smooth microsecond UDP pacer drain task (Urgent > Retransmit > Video).
    let shutdown_pacer = Arc::clone(&shutdown);
    let pacer_drain = Arc::clone(&pacer);
    let pacer_notify_drain = Arc::clone(&pacer_notify);
    let media_tx_pacer = media_tx.clone();
    let pacer_task = tokio::spawn(async move {
        let pacer_origin = Instant::now();
        let mut batch: Vec<(PacerPriority, Vec<u8>)> = Vec::with_capacity(32);
        let mut wire_transport_seq: u32 = 1;
        let mut last_stamped_epoch: u32 = 0;
        while !shutdown_pacer.load(Ordering::Relaxed) {
            let next_wait = {
                let Ok(mut p) = pacer_drain.lock() else {
                    break;
                };
                let now = Instant::now();
                p.pop_due_batch_prioritized(now, 32, &mut batch);
                if batch.is_empty() {
                    Some(p.next_wakeup(now).map(|t| t.saturating_duration_since(now)))
                } else {
                    None
                }
            };
            if !batch.is_empty() {
                for (prio, mut pkt) in batch.drain(..) {
                    match prio {
                        PacerPriority::Video => {
                            if pkt.len() >= fluxdesk_proto::MEDIA_DATAGRAM_HEADER_LEN
                                && matches!(
                                    MediaDatagramType::from_u8(pkt[0]),
                                    Some(MediaDatagramType::VideoData | MediaDatagramType::VideoFec)
                                )
                            {
                                let pkt_epoch = u32::from_le_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
                                if pkt_epoch != last_stamped_epoch {
                                    last_stamped_epoch = pkt_epoch;
                                    wire_transport_seq = 1;
                                }
                                stamp_transport_seq(&mut pkt, wire_transport_seq);
                                wire_transport_seq = wire_transport_seq.wrapping_add(1).max(1);
                                let wire_ts =
                                    encode_wire_send_ts(pacer_origin.elapsed().as_micros() as u64);
                                stamp_wire_send_ts(&mut pkt, wire_ts);
                            }
                        }
                        PacerPriority::Retransmit => {
                            // Retransmitted shards are excluded from first-transmission sequence
                            // loss tracking and GCC wire-departure delay gradient.
                            stamp_transport_seq(&mut pkt, 0);
                            stamp_wire_send_ts(&mut pkt, 0);
                        }
                        PacerPriority::Urgent => {}
                    }
                    let _ = media_tx_pacer.send_datagram(&pkt).await;
                }
                continue;
            }
            match next_wait.flatten() {
                Some(delay) => {
                    tokio::select! {
                        _ = tokio::time::sleep(delay.max(Duration::from_micros(300)).min(Duration::from_millis(2))) => {}
                        _ = pacer_notify_drain.notified() => {}
                    }
                }
                None => {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                        _ = pacer_notify_drain.notified() => {}
                    }
                }
            }
        }
    });

    // Host system audio loopback -> Opus -> Urgent Pacer UDP thread (when enabled).
    let audio_frame_ms = initial_profile.audio_opus_frame_ms;
    let audio_handle = if audio_frame_ms > 0 {
        let pacer_audio = Arc::clone(&pacer);
        let pacer_notify_audio = Arc::clone(&pacer_notify);
        let epoch_audio = Arc::clone(&active_epoch);
        let loss_audio = Arc::clone(&live_loss_bps);
        let shutdown_audio = Arc::clone(&shutdown);
        Some(
            std::thread::Builder::new()
                .name("fluxdesk-host-audio".to_string())
                .spawn(move || {
                    let cfg = AudioCodecConfig {
                        sample_rate: 48_000,
                        channels: 2,
                        frame_ms: audio_frame_ms,
                        bitrate_kbps: if audio_frame_ms >= 10 { 96 } else { 128 },
                        enable_fec: true,
                        enable_dtx: true,
                    };
                    let mut capturer =
                        match create_default_audio_capturer_with_clock(cfg, session_clock) {
                        Ok(c) => {
                            info!(
                                "host audio pipeline active: {} ({} ms Opus)",
                                c.backend_name(),
                                audio_frame_ms
                            );
                            c
                        }
                        Err(err) => {
                            warn!("host audio capture unavailable: {err:#}");
                            return;
                        }
                    };
                    let mut seq: u32 = 1;
                    let mut last_loss_pct: u8 = 10;
                    while !shutdown_audio.load(Ordering::Relaxed) {
                        let cur_loss = ((loss_audio.load(Ordering::Relaxed) / 100).min(50)) as u8;
                        if cur_loss != last_loss_pct {
                            capturer.set_expected_loss_pct(cur_loss.max(5));
                            last_loss_pct = cur_loss;
                        }
                        match capturer.read_encoded() {
                            Ok(Some(pkt)) => {
                                let epoch = epoch_audio.load(Ordering::Relaxed);
                                let dg = encode_audio_datagram(
                                    epoch,
                                    seq,
                                    (pkt.pts_us & 0xffff_ffff) as u32,
                                    pkt.frame_ms,
                                    &pkt.data,
                                );
                                seq = seq.wrapping_add(1);
                                if let Ok(mut p) = pacer_audio.lock() {
                                    p.push_urgent(dg);
                                }
                                pacer_notify_audio.notify_one();
                            }
                            Ok(None) => {}
                            Err(err) => {
                                warn!("host audio capture read error: {err:#}");
                                std::thread::sleep(Duration::from_millis(50));
                            }
                        }
                    }
                }),
        )
    } else {
        None
    };

    // Capture -> CSC -> Encode -> Multi-Block RS-FEC -> Pacer blocking thread.
    let shutdown_cap = Arc::clone(&shutdown);
    let route = params.route;
    let on_exit = params.on_exit;
    let clean_ended_exit = Arc::clone(&clean_ended);
    let privacy_exit = Arc::clone(&privacy_guard);
    let session_id = params.session_id;
    let tiers = params.tiers;
    let host_caps = params.host_caps;
    let client_caps = params.client_caps;
    let client_decoders = params.client_decoders;
    let spec = params.spec;
    let display_guard = params.display_guard;
    let input_tx_cap = input_tx;
    let encoder_factory = params.encoder_factory;
    let _unused_transfers = (params.transfers_dir, params.peer_name, params.on_transfer);
    let privacy_loop = Arc::clone(&privacy_guard);
    let capture_game_mode_loop = Arc::clone(&capture_game_mode);
    tokio::task::spawn_blocking(move || {
        let _power_guard = HostPowerGuard::acquire("FluxDesk active remote desktop host session");
        let ctrl_err_tx = ctrl_out_tx.clone();
        let sid_err = session_id.clone();
        if let Err(err) = run_host_capture_encode_loop(
            media_tx,
            pacer,
            pacer_notify,
            session_id,
            tiers,
            host_caps,
            client_caps,
            client_decoders,
            spec,
            display_guard,
            input_tx_cap,
            route,
            session_clock,
            capture_game_mode_loop,
            privacy_loop,
            active_epoch,
            live_loss_bps,
            host_rtt_us,
            host_in_ev,
            nack_ring,
            manual_quality_override,
            enc_cmd_rx,
            ctrl_out_tx,
            Arc::clone(&shutdown_cap),
            encoder_factory,
        ) {
            warn!("host capture/encode loop stopped: {err:#}");
            let _ = ctrl_err_tx.send(ControlMessage::StreamFailed {
                session_id: sid_err,
                reason: err.to_string(),
            });
            std::thread::sleep(Duration::from_millis(80));
        }
        shutdown_cap.store(true, Ordering::Relaxed);
        if let Ok(mut pg) = privacy_exit.lock() {
            *pg = None;
        }
        ctrl_write_task.abort();
        ctrl_read_task.abort();
        host_clip_watcher.abort();
        host_clip_fwd_task.abort();
        udp_read_task.abort();
        pacer_task.abort();
        if let Some(Ok(handle)) = audio_handle {
            let _ = handle.join();
        }
        if let Some(handle) = input_thread {
            let _ = handle.join();
        }
        on_exit(clean_ended_exit.load(Ordering::Relaxed));
    });
}

#[allow(clippy::too_many_arguments)]
fn activate_host_tier(
    encoder: &mut Option<Box<dyn VideoEncoder>>,
    encoder_factory: &EncoderFactory,
    tiers: &[StreamProfile],
    current_tier_idx: &mut usize,
    start_idx: usize,
    negotiated: &mut StreamProfile,
    active_epoch: &AtomicU32,
    packetizer: &mut MediaPacketizer,
    nack_ring: &Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>,
    need_idr: &mut bool,
    consecutive_encode_errors: &mut u32,
    initial_bitrate_cap_kbps: Option<u32>,
    emit_select_profile: bool,
    ctrl_out_tx: &mpsc::UnboundedSender<ControlMessage>,
    session_id: &str,
    trigger_reason: &str,
) -> bool {
    // Synchronously drop old encoder before opening replacement to keep D3D11/driver state deterministic.
    *encoder = None;
    *consecutive_encode_errors = 0;

    let mut last_err = trigger_reason.to_string();
    for (idx, candidate) in tiers.iter().enumerate().skip(start_idx) {
        let start_bitrate_kbps = initial_bitrate_cap_kbps
            .map_or(candidate.bitrate_kbps, |cap| candidate.bitrate_kbps.min(cap))
            .max(1_500);
        match (encoder_factory)(EncoderConfig {
            codec: candidate.codec,
            backend: candidate.host_backend,
            width: candidate.encode_width,
            height: candidate.encode_height,
            fps: u32::from(candidate.fps),
            bitrate_kbps: start_bitrate_kbps,
            hdr: candidate.hdr,
            yuv444: candidate.yuv444,
        }) {
            Ok(next_enc) => {
                *encoder = Some(next_enc);
                *current_tier_idx = idx;
                *negotiated = candidate.clone();
                let epoch = if emit_select_profile || idx != 0 {
                    active_epoch.fetch_add(1, Ordering::Relaxed) + 1
                } else {
                    active_epoch.load(Ordering::Relaxed)
                };
                packetizer.set_session_epoch(epoch);
                if let Ok(mut ring) = nack_ring.lock() {
                    ring.clear();
                }
                *need_idr = true;
                if emit_select_profile || idx != 0 {
                    let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                        session_epoch: epoch,
                        profile: negotiated.clone(),
                    });
                }
                let enc_impl = encoder
                    .as_ref()
                    .map(|e| e.implementation_name())
                    .unwrap_or_else(|| backend_cli_name(candidate.host_backend));
                info!(
                    "host activated tier {}/{} epoch={} {:?} ({} -> {}) {}x{}@{}fps",
                    idx + 1,
                    tiers.len(),
                    epoch,
                    candidate.codec,
                    enc_impl,
                    backend_cli_name(candidate.client_backend),
                    candidate.encode_width,
                    candidate.encode_height,
                    candidate.fps
                );
                return true;
            }
            Err(err) => {
                last_err = err.to_string();
                warn!(
                    "host encoder init failed for tier {}/{} ({:?}/{}): {last_err}",
                    idx + 1,
                    tiers.len(),
                    candidate.codec,
                    backend_cli_name(candidate.host_backend)
                );
            }
        }
    }

    let _ = ctrl_out_tx.send(ControlMessage::StreamFailed {
        session_id: session_id.to_string(),
        reason: format!("all {} negotiated tiers exhausted: {last_err}", tiers.len()),
    });
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostAbrAction {
    Rate { bitrate_kbps: u32, fps: u16 },
    Resolution { width: u32, height: u32, fps: u16, bitrate_kbps: u32 },
}

struct HostAbrState {
    abr: AbrController,
    last_decision: AbrDecision,
    base_width: u32,
    base_height: u32,
    epoch_started_at: Instant,
    is_lan_direct: bool,
    is_mobile_peer: bool,
    baseline_rtt_ms: Option<f32>,
    rtt_inflated_since: Option<Instant>,
    consecutive_rtt_inflated: u8,
    last_feedback_at: Instant,
    applied_enc_bitrate_kbps: u32,
    last_enc_rate_update_at: Instant,
}

impl HostAbrState {
    #[cfg(test)]
    fn new(profile: &StreamProfile, route: RouteKind, now: Instant) -> Self {
        Self::new_with_initial_bitrate(profile, route, profile.bitrate_kbps, now)
    }

    fn new_with_initial_bitrate(
        profile: &StreamProfile,
        route: RouteKind,
        initial_bitrate_kbps: u32,
        now: Instant,
    ) -> Self {
        let is_lan_direct = matches!(route, RouteKind::LanDirect);
        let is_mobile_peer = matches!(
            profile.client_backend,
            MediaBackend::AndroidMediacodec | MediaBackend::IosVt
        );
        let normal_floor = min_bitrate_for_route(
            profile.encode_width,
            profile.encode_height,
            is_lan_direct,
        );
        let max_kbps = profile.bitrate_kbps.max(normal_floor);
        let start_kbps = initial_bitrate_kbps.clamp(1_500, max_kbps);
        let floor = normal_floor.min(start_kbps);
        let abr = AbrController::with_floor(start_kbps, max_kbps, profile.fps, floor, false);
        let last_decision = abr.current();
        Self {
            abr,
            last_decision,
            base_width: profile.encode_width,
            base_height: profile.encode_height,
            epoch_started_at: now,
            is_lan_direct,
            is_mobile_peer,
            baseline_rtt_ms: None,
            rtt_inflated_since: None,
            consecutive_rtt_inflated: 0,
            last_feedback_at: now,
            applied_enc_bitrate_kbps: last_decision.bitrate_kbps,
            last_enc_rate_update_at: now,
        }
    }

    fn set_mobile_peer(&mut self, is_mobile_peer: bool) {
        self.is_mobile_peer = is_mobile_peer;
    }

    fn on_direct_udp_promoted(
        &mut self,
        lan_direct: bool,
        restore_bitrate_kbps: u32,
        now: Instant,
    ) -> u32 {
        self.set_lan_direct(lan_direct);
        let direct_floor = min_bitrate_for_route(
            self.base_width,
            self.base_height,
            self.is_lan_direct,
        );
        let target = if self.is_lan_direct {
            restore_bitrate_kbps.max(self.abr.max_bitrate_kbps())
        } else {
            restore_bitrate_kbps
        };
        self.abr.on_path_upgraded(target, direct_floor);
        self.last_decision = self.abr.current();
        self.epoch_started_at = now;
        self.baseline_rtt_ms = None;
        self.rtt_inflated_since = None;
        self.consecutive_rtt_inflated = 0;
        self.last_feedback_at = now;
        self.last_decision.bitrate_kbps
    }

    fn set_lan_direct(&mut self, lan_direct: bool) {
        if self.is_lan_direct == lan_direct {
            return;
        }
        self.is_lan_direct = lan_direct;
        self.rtt_inflated_since = None;
        self.consecutive_rtt_inflated = 0;
        if lan_direct {
            let pixels = u64::from(self.base_width) * u64::from(self.base_height);
            let direct_ceiling = if pixels >= 3840 * 2160 {
                35_000
            } else if pixels >= 2560 * 1440 {
                20_000
            } else {
                12_000
            };
            if self.abr.max_bitrate_kbps() < direct_ceiling {
                self.abr.set_max_bitrate_kbps(direct_ceiling);
            }
        }
    }

    fn reset(&mut self, profile: &StreamProfile, now: Instant) {
        let floor = min_bitrate_for_route(
            profile.encode_width,
            profile.encode_height,
            self.is_lan_direct,
        );
        let max_kbps = profile.bitrate_kbps.max(floor);
        self.abr = AbrController::with_floor(
            profile.bitrate_kbps,
            max_kbps,
            profile.fps,
            floor,
            false,
        );
        self.last_decision = self.abr.current();
        self.base_width = profile.encode_width;
        self.base_height = profile.encode_height;
        self.epoch_started_at = now;
        self.rtt_inflated_since = None;
        self.consecutive_rtt_inflated = 0;
        self.last_feedback_at = now;
        self.applied_enc_bitrate_kbps = profile.bitrate_kbps;
        self.last_enc_rate_update_at = now;
    }

    fn note_encoder_recreated(&mut self, bitrate_kbps: u32, now: Instant) {
        self.epoch_started_at = now;
        self.applied_enc_bitrate_kbps = bitrate_kbps;
        self.last_enc_rate_update_at = now;
    }

    fn on_pli_storm_backoff(&mut self, clamped_kbps: u32, now: Instant) {
        self.abr.force_backoff_bitrate(clamped_kbps, now);
        self.last_decision.bitrate_kbps = self.abr.current().bitrate_kbps;
        self.epoch_started_at = now;
        self.applied_enc_bitrate_kbps = self.last_decision.bitrate_kbps;
        self.last_enc_rate_update_at = now;
    }

    fn should_update_encoder_rate(&self, target_kbps: u32, now: Instant) -> bool {
        should_apply_encoder_rate_update(
            self.applied_enc_bitrate_kbps,
            target_kbps,
            now.saturating_duration_since(self.last_enc_rate_update_at),
        )
    }

    fn should_recreate_encoder_for_rate(
        &self,
        target_kbps: u32,
        recent_measured_kbps: u32,
        now: Instant,
    ) -> bool {
        should_recreate_encoder_for_rate(
            self.applied_enc_bitrate_kbps,
            target_kbps,
            recent_measured_kbps,
            now.saturating_duration_since(self.last_enc_rate_update_at),
        )
    }

    fn mark_encoder_rate_applied(&mut self, bitrate_kbps: u32, now: Instant) {
        self.applied_enc_bitrate_kbps = bitrate_kbps;
        self.last_enc_rate_update_at = now;
    }

    fn applied_enc_bitrate_kbps(&self) -> u32 {
        self.applied_enc_bitrate_kbps
    }

    fn update_rtt_baseline(&mut self, rtt_ms: f32) -> (f32, bool, bool) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            let base = self.baseline_rtt_ms.unwrap_or(20.0);
            return (base, false, false);
        }
        let base = match self.baseline_rtt_ms {
            None => rtt_ms.clamp(6.0, 200.0),
            Some(prev) => {
                if rtt_ms < prev {
                    (prev * 0.7 + rtt_ms * 0.3).max(6.0)
                } else {
                    (prev * 0.995 + rtt_ms.min(prev * 1.5) * 0.005).max(6.0)
                }
            }
        };
        self.baseline_rtt_ms = Some(base);
        // Mobile Wi-Fi/5G peers routinely exhibit 40-70 ms radio airtime/DTIM spikes with 0% loss;
        // desktop links stay tight while mobile wireless peers require wider margin before declaring
        // bufferbloat.
        let (inflated, severe) = if self.is_mobile_peer {
            let inf = if self.is_lan_direct {
                rtt_ms > (base * 3.0).max(base + 45.0)
            } else {
                rtt_ms > (base * 3.5).max(base + 70.0)
            };
            let sev = rtt_ms > (base * 5.0).max(base + 110.0);
            (inf, sev)
        } else {
            let inf = if self.is_lan_direct {
                rtt_ms > (base * 2.5).max(base + 30.0)
            } else {
                rtt_ms > (base * 3.0).max(base + 55.0)
            };
            let sev = rtt_ms > (base * 4.5).max(base + 85.0);
            (inf, sev)
        };
        (base, inflated, severe)
    }

    fn is_rtt_severe(&self, rtt_ms: f32) -> bool {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return false;
        }
        let base = self.baseline_rtt_ms.unwrap_or(20.0);
        rtt_ms > (base * 4.0).max(base + 65.0)
    }

    #[cfg(test)]
    fn on_feedback(
        &mut self,
        loss_rate_pct: f32,
        delay_gradient_us: i32,
        delivered_kbps: u32,
        manual_override: bool,
        now: Instant,
    ) -> Option<HostAbrAction> {
        self.on_feedback_with_rtt(
            loss_rate_pct,
            delay_gradient_us,
            delivered_kbps,
            0.0,
            manual_override,
            now,
        )
    }

    fn on_feedback_with_rtt(
        &mut self,
        loss_rate_pct: f32,
        delay_gradient_us: i32,
        delivered_kbps: u32,
        rtt_ms: f32,
        manual_override: bool,
        now: Instant,
    ) -> Option<HostAbrAction> {
        self.last_feedback_at = now;
        let loss_ratio = (loss_rate_pct / 100.0).clamp(0.0, 1.0);
        let (base_rtt, rtt_inflated, rtt_severe) = self.update_rtt_baseline(rtt_ms);
        let sustained_rtt_inflated = if rtt_inflated {
            self.consecutive_rtt_inflated = self.consecutive_rtt_inflated.saturating_add(1);
            let started = *self.rtt_inflated_since.get_or_insert(now);
            let inflated_dur = now.saturating_duration_since(started);
            if self.is_lan_direct || self.is_mobile_peer {
                // Absorb Wi-Fi power-save / beacon / cellular scheduling RTT spikes unless
                // accompanied by packet loss or sustained >= 1.5s across multiple probes.
                loss_ratio >= 0.02
                    || (self.consecutive_rtt_inflated >= 6
                        && inflated_dur >= Duration::from_millis(1500))
            } else {
                // A single client ping probe (~500-1000ms) is echoed across multiple 200ms TWCC
                // ticks; require >= 4 ticks spanning >= 900ms (at least 2 distinct probes) unless
                // accompanied by real packet loss.
                loss_ratio >= 0.02
                    || (self.consecutive_rtt_inflated >= 4
                        && inflated_dur >= Duration::from_millis(900))
            }
        } else {
            self.consecutive_rtt_inflated = 0;
            self.rtt_inflated_since = None;
            false
        };

        // Keep epoch warmup guard intact before making rate/resolution adjustments.
        if now.duration_since(self.epoch_started_at) < ABR_EPOCH_WARMUP {
            return None;
        }

        // If a session started on a conservative relay ceiling (e.g. 8 Mbps) and later
        // hot-upgraded to low-RTT direct P2P (<= 12 ms), lift the ABR ceiling so rapid 2K
        // scrolling has sufficient bitrate headroom instead of stalling hardware encoders.
        if !self.is_lan_direct
            && !manual_override
            && rtt_ms > 0.0
            && base_rtt <= 12.0
            && !rtt_inflated
            && loss_ratio < 0.01
        {
            let pixels = u64::from(self.base_width) * u64::from(self.base_height);
            let direct_ceiling = if pixels >= 2560 * 1440 { 20_000 } else { 12_000 };
            if self.abr.max_bitrate_kbps() < direct_ceiling {
                self.abr.set_max_bitrate_kbps(direct_ceiling);
            }
        }

        // On clean LAN/Wi-Fi, ignore transient single-ping spikes unless loss or sustained
        // RTT inflation indicates real congestion — while still allowing ABR to ramp up when
        // current bitrate is below the direct LAN ceiling (e.g. after EasyTier -> LAN upgrade).
        if self.is_lan_direct
            && loss_ratio < 0.02
            && !sustained_rtt_inflated
            && self.last_decision.bitrate_kbps >= self.abr.max_bitrate_kbps()
        {
            return None;
        }

        // After manual bitrate/resolution override, allow smooth bitrate backoff on real packet loss
        // (>= 4%) OR sustained RTT bufferbloat, while letting mild isolated drops recover via FEC + NACK.
        let congestion_override = loss_ratio >= 0.04 || sustained_rtt_inflated;

        let effective_grad_us = if sustained_rtt_inflated {
            let excess_ms = (rtt_ms - base_rtt).max(10.0);
            let synth_grad = (excess_ms * 350.0).clamp(8_000.0, 60_000.0) as i32;
            delay_gradient_us.max(synth_grad)
        } else {
            delay_gradient_us
        };

        // On desktop streaming, delivered_kbps reflects scene activity rather than true link
        // capacity unless throughput is actively saturating the current target (>= 75% on 0% loss,
        // or >= 65% with real packet loss). Treating a 40%-60% scrolling scene dip as a hard link
        // ceiling triggers a self-amplifying 0%-loss bitrate collapse down to floor.
        let saturated_delivery =
            delivered_kbps >= (self.last_decision.bitrate_kbps.saturating_mul(75)) / 100;
        let loss_saturated_delivery =
            delivered_kbps >= (self.last_decision.bitrate_kbps.saturating_mul(65)) / 100;
        let min_bw_cap = if self.is_lan_direct { 4_000 } else { 1_500 };
        let bw_cap = if (sustained_rtt_inflated
            && delivered_kbps >= min_bw_cap
            && (saturated_delivery || (rtt_severe && delivered_kbps >= 6_000)))
            || (loss_ratio >= 0.02 && delivered_kbps >= min_bw_cap && loss_saturated_delivery)
        {
            Some(delivered_kbps)
        } else {
            None
        };

        let next = self.abr.on_feedback_with_bandwidth(
            loss_ratio,
            f64::from(effective_grad_us),
            bw_cap,
            now,
        );
        let severe_collapse = loss_ratio >= 0.08 && rtt_severe;
        if (!manual_override || severe_collapse)
            && next.resolution_scale_pct != self.last_decision.resolution_scale_pct
        {
            let width = ((self.base_width * u32::from(next.resolution_scale_pct)) / 100).max(640);
            let height = ((self.base_height * u32::from(next.resolution_scale_pct)) / 100).max(360);
            self.last_decision = next;
            return Some(HostAbrAction::Resolution {
                width,
                height,
                fps: next.fps,
                bitrate_kbps: next.bitrate_kbps,
            });
        }
        if (congestion_override
            || !manual_override
            || next.bitrate_kbps > self.last_decision.bitrate_kbps
            || next.fps > self.last_decision.fps)
            && (next.bitrate_kbps != self.last_decision.bitrate_kbps || next.fps != self.last_decision.fps)
        {
            self.last_decision.bitrate_kbps = next.bitrate_kbps;
            self.last_decision.fps = next.fps;
            return Some(HostAbrAction::Rate {
                bitrate_kbps: next.bitrate_kbps,
                fps: next.fps,
            });
        }
        None
    }
}

fn should_apply_encoder_rate_update(
    applied_kbps: u32,
    target_kbps: u32,
    elapsed: Duration,
) -> bool {
    if applied_kbps == 0 || applied_kbps == target_kbps {
        return false;
    }
    let diff = applied_kbps.abs_diff(target_kbps);
    let severe_drop = target_kbps < applied_kbps
        && u64::from(target_kbps) * 100 <= u64::from(applied_kbps) * 70
        && elapsed >= Duration::from_millis(800);
    let meaningful_delta =
        u64::from(diff) * 100 >= u64::from(applied_kbps) * 18 && elapsed >= Duration::from_secs(2);
    // Guarantee residual recovery/backoff drift (>= 5%) converges once the cooldown settles
    // instead of trapping the hardware encoder below ABR target indefinitely.
    let final_convergence =
        u64::from(diff) * 100 >= u64::from(applied_kbps) * 5 && elapsed >= Duration::from_secs(4);
    severe_drop || meaningful_delta || final_convergence
}

fn should_recreate_encoder_for_rate(
    applied_kbps: u32,
    target_kbps: u32,
    recent_measured_kbps: u32,
    elapsed: Duration,
) -> bool {
    if applied_kbps == 0 || applied_kbps == target_kbps {
        return false;
    }
    let severe_drop = target_kbps < applied_kbps
        && u64::from(target_kbps) * 100 <= u64::from(applied_kbps) * 68
        && elapsed >= Duration::from_secs(8);
    // Avoid destructive encoder teardown to raise target bitrate on idle/sparse desktops
    // that are not even saturating the currently configured bitrate ceiling.
    let demand_or_low_cap = u64::from(recent_measured_kbps) * 100 >= u64::from(applied_kbps) * 55
        || applied_kbps < 8_000;
    let meaningful_recover = target_kbps > applied_kbps
        && demand_or_low_cap
        && u64::from(target_kbps) * 100 >= u64::from(applied_kbps) * 140
        && elapsed >= Duration::from_secs(15);
    severe_drop || meaningful_recover
}

fn smooth_rtt_ms(prev_ms: f32, sample_ms: f32) -> f32 {
    if !sample_ms.is_finite() || sample_ms <= 0.0 {
        return prev_ms;
    }
    if prev_ms <= 0.0 || !prev_ms.is_finite() {
        sample_ms
    } else {
        prev_ms * 0.75 + sample_ms * 0.25
    }
}

fn active_encoder_bounds(
    host_caps: &NodeCapabilities,
    client_decoders: &[CodecCapability],
    profile: &StreamProfile,
) -> (u32, u32) {
    let enc_max = host_caps
        .media
        .encoders
        .iter()
        .find(|e| e.codec == profile.codec && e.backend == profile.host_backend)
        .map(|e| (e.max_width, e.max_height))
        .unwrap_or((7680, 4320));
    let dec_max = client_decoders
        .iter()
        .find(|d| d.codec == profile.codec && d.backend == profile.client_backend)
        .map(|d| (d.max_width, d.max_height))
        .unwrap_or((7680, 4320));
    (
        enc_max.0.min(dec_max.0).max(640),
        enc_max.1.min(dec_max.1).max(360),
    )
}

struct CaptureMailbox {
    latest_frame: Option<fluxdesk_capture::CapturedFrame>,
    latest_cap_us: u32,
    cap_count: u32,
    fresh: bool,
    reconfig_req: Option<CaptureConfig>,
    reconfig_done_gen: u64,
    recover_req: bool,
    recover_done_gen: u64,
    recover_last_ok: bool,
    closed: bool,
}

fn request_capture_stall_recovery(mailbox: &Arc<(Mutex<CaptureMailbox>, Condvar)>) -> bool {
    let (lock, cvar) = &**mailbox;
    let Ok(mut guard) = lock.lock() else {
        return false;
    };
    let target_gen = guard.recover_done_gen.wrapping_add(1);
    guard.recover_req = true;
    guard.recover_last_ok = false;
    cvar.notify_all();
    let deadline = Instant::now() + Duration::from_millis(3_000);
    while guard.recover_done_gen < target_gen && !guard.closed {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        let Ok((g, _)) = cvar.wait_timeout(guard, rem) else {
            return false;
        };
        guard = g;
    }
    guard.recover_done_gen >= target_gen && guard.recover_last_ok
}

fn request_capture_reconfig(
    mailbox: &Arc<(Mutex<CaptureMailbox>, Condvar)>,
    cfg: CaptureConfig,
) {
    let (lock, cvar) = &**mailbox;
    if let Ok(mut guard) = lock.lock() {
        let target_gen = guard.reconfig_done_gen.wrapping_add(1);
        guard.reconfig_req = Some(cfg);
        guard.latest_frame = None;
        guard.fresh = false;
        cvar.notify_all();
        let deadline = Instant::now() + Duration::from_millis(600);
        while guard.reconfig_done_gen < target_gen && !guard.closed {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let Ok((g, _)) = cvar.wait_timeout(guard, rem) else {
                break;
            };
            guard = g;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_host_capture_encode_loop(
    media_tx: HostMediaSender,
    pacer: Arc<Mutex<MediaPacer>>,
    pacer_notify: Arc<Notify>,
    session_id: String,
    mut tiers: Vec<StreamProfile>,
    mut host_caps: NodeCapabilities,
    client_caps: NodeCapabilities,
    client_decoders: Vec<CodecCapability>,
    mut spec: StreamRequestSpec,
    #[allow(unused_variables, unused_assignments)] mut display_guard: Option<DisplaySessionGuard>,
    host_input_tx: std::sync::mpsc::Sender<HostInputCmd>,
    route: RouteKind,
    session_clock: Instant,
    capture_game_mode: Arc<AtomicBool>,
    privacy_guard: Arc<Mutex<Option<PrivacyScreenGuard>>>,
    active_epoch: Arc<AtomicU32>,
    live_loss_bps: Arc<AtomicU32>,
    host_rtt_us: Arc<AtomicU32>,
    host_in_ev: Arc<AtomicU32>,
    nack_ring: Arc<Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>>,
    manual_quality_override: Arc<AtomicBool>,
    mut enc_cmd_rx: mpsc::UnboundedReceiver<HostEncoderCmd>,
    ctrl_out_tx: mpsc::UnboundedSender<ControlMessage>,
    shutdown: Arc<AtomicBool>,
    encoder_factory: EncoderFactory,
) -> Result<()> {
    let _ = attach_thread_to_active_input_desktop();
    let mut current_tier_idx = 0usize;
    let mut negotiated = tiers[0].clone();
    let is_wan = !matches!(route, RouteKind::LanDirect);
    let initial_cap_cfg = CaptureConfig {
        display_id: spec.display_id.clone(),
        target_fps: u32::from(negotiated.fps),
        capture_cursor_separately: true,
        allow_wgc_fallback: true,
    };
    let initial_capturer = create_default_capturer_with_clock(initial_cap_cfg.clone(), session_clock)?;

    // Decoupled capture mailbox + thread: capture never blocks on encoding, cursor updates
    // are emitted immediately, and triple-buffered GPU staging textures avoid frame races.
    let capture_mailbox = Arc::new((
        Mutex::new(CaptureMailbox {
            latest_frame: None,
            latest_cap_us: 0,
            cap_count: 0,
            fresh: false,
            reconfig_req: None,
            reconfig_done_gen: 0,
            recover_req: false,
            recover_done_gen: 0,
            recover_last_ok: false,
            closed: false,
        }),
        Condvar::new(),
    ));
    let capture_dpi_pct = Arc::new(AtomicU32::new(u32::from(
        negotiated.host_dpi_scale_pct.max(100),
    )));
    let capture_thread = {
        let mb = Arc::clone(&capture_mailbox);
        let ctrl_cap = ctrl_out_tx.clone();
        let shutdown_cap = Arc::clone(&shutdown);
        let dpi_cap = Arc::clone(&capture_dpi_pct);
        let game_mode_cap = Arc::clone(&capture_game_mode);
        let mut active_cap_cfg = initial_cap_cfg;
        std::thread::Builder::new()
            .name("fluxdesk-host-capture".to_string())
            .spawn(move || {
                let _ = attach_thread_to_active_input_desktop();
                let mut capturer = Some(initial_capturer);
                let (lock, cvar) = &*mb;
                while !shutdown_cap.load(Ordering::Relaxed) {
                    let (pending_reconfig, pending_recover) = {
                        let Ok(mut g) = lock.lock() else {
                            break;
                        };
                        if g.closed {
                            break;
                        }
                        if let Some(cfg) = g.reconfig_req.take() {
                            (Some(cfg), false)
                        } else {
                            (None, std::mem::replace(&mut g.recover_req, false))
                        }
                    };
                    if let Some(cfg) = pending_reconfig {
                        let same_display = active_cap_cfg.display_id == cfg.display_id;
                        let in_place_ok = if same_display {
                            capturer
                                .as_mut()
                                .is_some_and(|cap| cap.reconfigure(cfg.clone()).is_ok())
                        } else {
                            false
                        };
                        if !in_place_ok {
                            // Drop old capturer FIRST so DXGI releases the output duplication
                            // session before acquiring a new one (prevents NOT_CURRENTLY_AVAILABLE).
                            capturer = None;
                            match create_default_capturer_with_clock(cfg.clone(), session_clock) {
                                Ok(next_cap) => {
                                    capturer = Some(next_cap);
                                }
                                Err(err) => {
                                    warn!("capture thread recreate failed: {err:#}");
                                }
                            }
                        }
                        active_cap_cfg = cfg;
                        if let Ok(mut g) = lock.lock() {
                            g.latest_frame = None;
                            g.fresh = false;
                            g.reconfig_done_gen = g.reconfig_done_gen.wrapping_add(1);
                            cvar.notify_all();
                        }
                        continue;
                    }
                    if pending_recover {
                        let recovered = match capturer.as_mut() {
                            Some(cap) => match cap.recover_stalled() {
                                Ok(ok) => ok,
                                Err(err) => {
                                    warn!("capture stall recovery failed: {err:#}");
                                    false
                                }
                            },
                            None => match create_default_capturer_with_clock(
                                active_cap_cfg.clone(),
                                session_clock,
                            ) {
                                Ok(next_cap) => {
                                    capturer = Some(next_cap);
                                    true
                                }
                                Err(err) => {
                                    warn!("capture recreate during stall recovery failed: {err:#}");
                                    false
                                }
                            },
                        };
                        if let Ok(mut g) = lock.lock() {
                            g.recover_last_ok = recovered;
                            g.recover_done_gen = g.recover_done_gen.wrapping_add(1);
                            cvar.notify_all();
                        }
                        continue;
                    }

                    let Some(active_cap) = capturer.as_mut() else {
                        std::thread::sleep(Duration::from_millis(50));
                        if let Ok(next_cap) =
                            create_default_capturer_with_clock(active_cap_cfg.clone(), session_clock)
                        {
                            capturer = Some(next_cap);
                        }
                        continue;
                    };

                    let t0 = Instant::now();
                    let tick = match active_cap.acquire_next(8) {
                        Ok(t) => t,
                        Err(err) => {
                            warn!("capture thread acquire_next error: {err:#}");
                            std::thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                    };
                    let cap_us = t0.elapsed().as_micros() as u32;

                    if let Some(shape) = tick.pointer_shape {
                        let _ = ctrl_cap.send(ControlMessage::CursorShape(CursorShapeUpdate {
                            shape_hash: shape.shape_hash,
                            width: shape.width,
                            height: shape.height,
                            hotspot_x: shape.hotspot_x,
                            hotspot_y: shape.hotspot_y,
                            visible: shape.visible,
                            rgba32: shape.rgba32,
                            system_cursor: shape.system_cursor,
                            host_dpi_scale_pct: dpi_cap.load(Ordering::Relaxed) as u16,
                        }));
                    }
                    if game_mode_cap.load(Ordering::Relaxed) {
                        if let Some(relative) = tick.pointer_locked_hint {
                            let _ = ctrl_cap.send(ControlMessage::Input(
                                InputEvent::PointerModeChanged { relative },
                            ));
                        }
                    }
                    if let Some(frame) = tick.frame {
                        if let Ok(mut g) = lock.lock() {
                            g.latest_frame = Some(frame);
                            g.latest_cap_us = cap_us;
                            g.cap_count = g.cap_count.saturating_add(1);
                            g.fresh = true;
                            cvar.notify_one();
                        }
                    }
                }
                if let Ok(mut g) = lock.lock() {
                    g.closed = true;
                    cvar.notify_all();
                }
            })
            .ok()
    };

    let max_route_payload = if is_wan {
        EASYTIER_SAFE_PAYLOAD_BYTES
    } else {
        LAN_SAFE_PAYLOAD_BYTES
    };
    let mut packetizer = MediaPacketizer::new(max_route_payload);
    let mut direct_udp_promoted = false;
    packetizer.set_session_epoch(active_epoch.load(Ordering::Relaxed));

    let mut encoder: Option<Box<dyn VideoEncoder>> = None;
    let mut need_idr = true;
    let mut last_idr_sent_at: Option<Instant> = None;
    let mut consecutive_encode_errors = 0u32;
    // Tracks the previous working encoder profile after a manual/ABR ReconfigureResolution so a
    // FirstFrameTimeout caused by excessive bitrate/IDR burst rolls back bitrate on the same
    // hardware tier instead of prematurely demoting the codec tier to software encoding.
    let mut reconfig_rollback: Option<(u32, u32, u32, u16, u32)> = None;
    let tunnel_bootstrap_cap = if matches!(route, RouteKind::EasyTierP2p | RouteKind::EasyTierRelay)
    {
        Some(WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS)
    } else {
        None
    };
    let mut tiers_exhausted = !activate_host_tier(
        &mut encoder,
        &encoder_factory,
        &tiers,
        &mut current_tier_idx,
        0,
        &mut negotiated,
        &active_epoch,
        &mut packetizer,
        &nack_ring,
        &mut need_idr,
        &mut consecutive_encode_errors,
        tunnel_bootstrap_cap,
        false,
        &ctrl_out_tx,
        &session_id,
        "initial encoder start",
    );
    let mut desired_fps: u16 = negotiated.fps;
    let mut desired_bitrate_kbps: u32 = negotiated.bitrate_kbps;
    let initial_live_kbps = tunnel_bootstrap_cap
        .map_or(desired_bitrate_kbps, |cap| desired_bitrate_kbps.min(cap));
    let mut abr_state = HostAbrState::new_with_initial_bitrate(
        &negotiated,
        route,
        initial_live_kbps,
        Instant::now(),
    );
    abr_state.set_mobile_peer(
        matches!(client_caps.os, OsKind::Android | OsKind::Ios)
            || matches!(
                negotiated.client_backend,
                MediaBackend::AndroidMediacodec | MediaBackend::IosVt
            ),
    );
    negotiated.bitrate_kbps = abr_state.last_decision.bitrate_kbps;
    if let Ok(mut p) = pacer.lock() {
        p.set_target_bitrate_kbps(abr_state.last_decision.bitrate_kbps);
    }
    let mut last_rtt_poll_at = Instant::now();
    let mut pending_pli_recreate: Option<(u32, u32, u16, u32)> = None;

    let mut last_frame: Option<fluxdesk_capture::CapturedFrame> = None;
    let mut capture_stall_recovery_attempted = false;
    let mut has_unencoded_fresh = false;
    let mut next_encode_deadline: Option<Instant> = None;
    let mut last_fresh_pts_us: u64 = 0;
    let mut last_frame_update_at = Instant::now();
    let mut last_idle_refine_at = Instant::now();
    let mut idle_refine_remaining: u8 = 0;
    const IDLE_REFINE_FRAMES: u8 = 4;
    const IDLE_REFINE_INTERVAL: Duration = Duration::from_millis(35);
    let mut sent_pts_ring: VecDeque<(u32, u64)> = VecDeque::with_capacity(64);
    let mut enc_submit_times: VecDeque<(u64, Instant)> = VecDeque::with_capacity(16);
    let mut last_telemetry = Instant::now();
    let mut last_diag_log = Instant::now();
    let mut pli_storm_window: VecDeque<Instant> = VecDeque::with_capacity(8);
    let mut last_pli_backoff_at: Option<Instant> = None;
    let mut diag_cap: u32 = 0;
    let mut diag_enc: u32 = 0;
    let mut diag_idr: u32 = 0;
    let mut diag_send_ok: u32 = 0;
    let mut diag_send_drop: u32 = 0;
    let mut diag_max_shards: usize = 0;
    let mut diag_max_idr_bytes: usize = 0;
    let mut cap_samples = Vec::with_capacity(64);
    let mut csc_samples = Vec::with_capacity(64);
    let mut enc_samples = Vec::with_capacity(64);
    let mut pack_samples = Vec::with_capacity(64);
    let mut window_bytes_sent: u64 = 0;
    let mut window_frames_sent: u16 = 0;
    let mut last_measured_kbps: u32 = 0;
    let mut encoder_configured_fps: u16 = negotiated.fps;

    while !shutdown.load(Ordering::Relaxed) {
        let mut pending_abr_res: Option<(u32, u32, u16, u32)> = pending_pli_recreate.take();
        let cur_rtt_ms = (host_rtt_us.load(Ordering::Relaxed) as f32) / 1000.0;
        let (_, rtt_inflated_now, rtt_severe_now) = abr_state.update_rtt_baseline(cur_rtt_ms);
        let apply_abr_action = |action: Option<HostAbrAction>,
                                abr_state: &mut HostAbrState,
                                encoder: &mut Option<Box<dyn VideoEncoder>>,
                                negotiated: &mut StreamProfile,
                                enc_fps: u16,
                                pending_abr_res: &mut Option<(u32, u32, u16, u32)>| {
            match action {
                Some(HostAbrAction::Rate { bitrate_kbps, fps }) => {
                    // Always apply ABR FPS pacing changes directly via the host frame scheduler
                    // without tearing down the hardware encoder or client decoder.
                    negotiated.fps = fps;
                    let supports_live = encoder
                        .as_ref()
                        .is_none_or(|enc| enc.supports_dynamic_rate());
                    let now = Instant::now();
                    if supports_live {
                        negotiated.bitrate_kbps = bitrate_kbps;
                        if let Ok(mut p) = pacer.lock() {
                            p.set_target_bitrate_kbps(bitrate_kbps);
                        }
                    } else if abr_state.should_recreate_encoder_for_rate(
                        bitrate_kbps,
                        last_measured_kbps,
                        now,
                    ) {
                        // Backends without live bitrate update (e.g. AMF) keep pacer aligned
                        // with the active encoder bitrate until a coarse recreate step fires,
                        // preserving `enc_fps` so bitrate-only recreates never
                        // bump `session_epoch` or rebuild the client decoder.
                        *pending_abr_res = Some((
                            negotiated.encode_width,
                            negotiated.encode_height,
                            enc_fps,
                            bitrate_kbps,
                        ));
                    }
                }
                Some(HostAbrAction::Resolution {
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                }) => {
                    *pending_abr_res = Some((width, height, fps, bitrate_kbps));
                }
                None => {}
            }
        };

        while let Ok(cmd) = enc_cmd_rx.try_recv() {
            match cmd {
                HostEncoderCmd::ForceIdr => {
                    let now_pli = Instant::now();
                    record_pli_request(&mut pli_storm_window, now_pli);
                    let min_gap = Duration::from_millis(350);
                    if last_idr_sent_at.is_none_or(|t| t.elapsed() >= min_gap) {
                        need_idr = true;
                    }
                }
                HostEncoderCmd::AbrFeedback {
                    loss_rate_pct,
                    delay_gradient_us,
                    delivered_kbps,
                } => {
                    let act = abr_state.on_feedback_with_rtt(
                        loss_rate_pct,
                        delay_gradient_us,
                        delivered_kbps,
                        cur_rtt_ms,
                        manual_quality_override.load(Ordering::Relaxed),
                        Instant::now(),
                    );
                    apply_abr_action(act, &mut abr_state, &mut encoder, &mut negotiated, encoder_configured_fps, &mut pending_abr_res);
                }
                HostEncoderCmd::ReconfigureResolution {
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                    reset_abr,
                } => {
                    let (req_w, req_h) = if width == 0 || height == 0 {
                        last_frame
                            .as_ref()
                            .map(|f| f.dimensions())
                            .unwrap_or((negotiated.capture_width, negotiated.capture_height))
                    } else {
                        (width, height)
                    };
                    let (max_enc_w, max_enc_h) =
                        active_encoder_bounds(&host_caps, &client_decoders, &negotiated);
                    let (aligned_w, aligned_h) =
                        fit_within_bounds(req_w, req_h, max_enc_w, max_enc_h);
                    let active_refresh_hz = host_caps
                        .displays
                        .iter()
                        .find(|d| {
                            spec.display_id
                                .as_deref()
                                .map(|id| d.id.eq_ignore_ascii_case(id))
                                .unwrap_or(d.is_primary)
                        })
                        .or_else(|| host_caps.displays.first())
                        .map(|d| d.refresh_hz)
                        .unwrap_or(0);
                    let max_display_fps = if active_refresh_hz >= 30 {
                        u16::try_from(active_refresh_hz).unwrap_or(240)
                    } else {
                        240
                    };
                    let effective_fps = fps.min(max_display_fps).max(15);
                    let effective_bitrate = bitrate_kbps.clamp(1_000, 150_000);
                    let prev_w = negotiated.encode_width;
                    let prev_h = negotiated.encode_height;
                    let prev_fps = negotiated.fps;
                    let prev_bitrate_kbps = negotiated.bitrate_kbps;

                    let same_geometry_and_fps =
                        aligned_w == prev_w && aligned_h == prev_h && effective_fps == prev_fps;

                    // Hot-update bitrate without encoder teardown or epoch bump whenever geometry
                    // and fps are unchanged and the active encoder supports dynamic rate updates.
                    if same_geometry_and_fps {
                        if effective_bitrate == prev_bitrate_kbps {
                            if reset_abr {
                                desired_fps = effective_fps;
                                desired_bitrate_kbps = effective_bitrate;
                                pending_abr_res = None;
                                pli_storm_window.clear();
                                last_pli_backoff_at = None;
                                abr_state.reset(&negotiated, Instant::now());
                            }
                            continue;
                        }
                        if let Some(enc) = encoder.as_mut().filter(|e| e.supports_dynamic_rate()) {
                            if enc.update_rate(effective_bitrate, effective_fps).is_ok() {
                                negotiated.bitrate_kbps = effective_bitrate;
                                if let Ok(mut p) = pacer.lock() {
                                    p.set_target_bitrate_kbps(effective_bitrate);
                                }
                                need_idr = true;
                                last_idr_sent_at = None;
                                if reset_abr {
                                    desired_fps = effective_fps;
                                    desired_bitrate_kbps = effective_bitrate;
                                    pending_abr_res = None;
                                    pli_storm_window.clear();
                                    last_pli_backoff_at = None;
                                    abr_state.reset(&negotiated, Instant::now());
                                } else {
                                    abr_state.mark_encoder_rate_applied(
                                        effective_bitrate,
                                        Instant::now(),
                                    );
                                }
                                let cur_epoch = active_epoch.load(Ordering::Relaxed);
                                info!(
                                    target: LOG_DISPLAY,
                                    "host hot-updated bitrate: epoch={} {}x{}@{}fps target={}kbps (prev={}kbps)",
                                    cur_epoch,
                                    aligned_w,
                                    aligned_h,
                                    effective_fps,
                                    effective_bitrate,
                                    prev_bitrate_kbps
                                );
                                let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                                    session_epoch: cur_epoch,
                                    profile: negotiated.clone(),
                                });
                                continue;
                            }
                        }
                    }

                    encoder = None;
                    enc_submit_times.clear();
                    match (encoder_factory)(EncoderConfig {
                        codec: negotiated.codec,
                        backend: negotiated.host_backend,
                        width: aligned_w,
                        height: aligned_h,
                        fps: u32::from(effective_fps),
                        bitrate_kbps: effective_bitrate,
                        hdr: negotiated.hdr,
                        yuv444: negotiated.yuv444,
                    }) {
                        Ok(next_enc) => {
                            let fps_changed = negotiated.fps != effective_fps;
                            encoder = Some(next_enc);
                            negotiated.encode_width = aligned_w;
                            negotiated.encode_height = aligned_h;
                            negotiated.fps = effective_fps;
                            encoder_configured_fps = effective_fps;
                            negotiated.bitrate_kbps = effective_bitrate;
                            if fps_changed {
                                request_capture_reconfig(
                                    &capture_mailbox,
                                    CaptureConfig {
                                        display_id: spec.display_id.clone(),
                                        target_fps: u32::from(effective_fps),
                                        capture_cursor_separately: true,
                                        allow_wgc_fallback: true,
                                    },
                                );
                            }
                            if let Ok(mut p) = pacer.lock() {
                                p.set_target_bitrate_kbps(effective_bitrate);
                                p.clear_video();
                            }
                            consecutive_encode_errors = 0;
                            let next_epoch = active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                            reconfig_rollback =
                                Some((next_epoch, prev_w, prev_h, prev_fps, prev_bitrate_kbps));
                            packetizer.set_session_epoch(next_epoch);
                            if let Ok(mut ring) = nack_ring.lock() {
                                ring.clear();
                            }
                            need_idr = true;
                            last_idr_sent_at = None;
                            if reset_abr {
                                desired_fps = effective_fps;
                                desired_bitrate_kbps = effective_bitrate;
                                pending_abr_res = None;
                                pli_storm_window.clear();
                                last_pli_backoff_at = None;
                                abr_state.reset(&negotiated, Instant::now());
                            } else {
                                abr_state.note_encoder_recreated(effective_bitrate, Instant::now());
                            }
                            let enc_impl = encoder
                                .as_ref()
                                .map(|e| e.implementation_name())
                                .unwrap_or_else(|| backend_cli_name(negotiated.host_backend));
                            info!(
                                target: LOG_DISPLAY,
                                "host encoder reconfigured: epoch={} {:?}/{} {}x{}@{}fps (req={}fps, display_hz={}) target={}kbps",
                                next_epoch,
                                negotiated.codec,
                                enc_impl,
                                aligned_w,
                                aligned_h,
                                effective_fps,
                                fps,
                                active_refresh_hz,
                                effective_bitrate
                            );
                            let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                                session_epoch: next_epoch,
                                profile: negotiated.clone(),
                            });
                        }
                        Err(err) => {
                            warn!("host encoder recreate failed ({aligned_w}x{aligned_h}): {err}");
                            let next_tier = current_tier_idx + 1;
                            tiers_exhausted = !activate_host_tier(
                                &mut encoder,
                                &encoder_factory,
                                &tiers,
                                &mut current_tier_idx,
                                next_tier,
                                &mut negotiated,
                                &active_epoch,
                                &mut packetizer,
                                &nack_ring,
                                &mut need_idr,
                                &mut consecutive_encode_errors,
                                None,
                                true,
                                &ctrl_out_tx,
                                &session_id,
                                &err.to_string(),
                            );
                            if !tiers_exhausted {
                                if let Ok(mut p) = pacer.lock() {
                                    p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                                    p.clear_video();
                                }
                                last_idr_sent_at = None;
                                abr_state.reset(&negotiated, Instant::now());
                            }
                        }
                    }
                }
                HostEncoderCmd::AdvanceTier {
                    session_epoch,
                    failed_tier,
                    reason,
                } => {
                    let cur_epoch = active_epoch.load(Ordering::Relaxed);
                    if session_epoch != cur_epoch || failed_tier != current_tier_idx {
                        debug!(
                            "ignoring stale FallbackRequest epoch={} (cur={}) tier={} (cur={})",
                            session_epoch, cur_epoch, failed_tier, current_tier_idx
                        );
                        continue;
                    }
                    if matches!(reason, FallbackReason::FirstFrameTimeout) {
                        if last_frame.is_none() && !capture_stall_recovery_attempted {
                            capture_stall_recovery_attempted = true;
                            warn!(
                                "FirstFrameTimeout on epoch {} tier {} with zero captured frames; attempting capture recovery before demoting encoder",
                                cur_epoch, current_tier_idx
                            );
                            if request_capture_stall_recovery(&capture_mailbox) {
                                let next_epoch =
                                    active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                                packetizer.set_session_epoch(next_epoch);
                                if let Ok(mut ring) = nack_ring.lock() {
                                    ring.clear();
                                }
                                if let Ok(mut p) = pacer.lock() {
                                    p.clear_video();
                                }
                                need_idr = true;
                                last_idr_sent_at = None;
                                abr_state.reset(&negotiated, Instant::now());
                                let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                                    session_epoch: next_epoch,
                                    profile: negotiated.clone(),
                                });
                                continue;
                            }
                        }
                        if let Some((rb_epoch, rb_w, rb_h, rb_fps, rb_bitrate)) =
                            reconfig_rollback.take()
                        {
                            if rb_epoch == cur_epoch {
                                let safe_bitrate =
                                    rb_bitrate.min(negotiated.bitrate_kbps / 2).max(4_000);
                                warn!(
                                    target: LOG_DISPLAY,
                                    "FirstFrameTimeout after reconfigure on epoch {} ({:?} {}x{}@{} {}kbps); retrying same tier at {}x{}@{} {}kbps instead of demoting codec",
                                    cur_epoch,
                                    negotiated.codec,
                                    negotiated.encode_width,
                                    negotiated.encode_height,
                                    negotiated.fps,
                                    negotiated.bitrate_kbps,
                                    rb_w,
                                    rb_h,
                                    rb_fps,
                                    safe_bitrate
                                );
                                encoder = None;
                                enc_submit_times.clear();
                                if let Ok(next_enc) = (encoder_factory)(EncoderConfig {
                                    codec: negotiated.codec,
                                    backend: negotiated.host_backend,
                                    width: rb_w,
                                    height: rb_h,
                                    fps: u32::from(rb_fps.max(15)),
                                    bitrate_kbps: safe_bitrate,
                                    hdr: negotiated.hdr,
                                    yuv444: negotiated.yuv444,
                                }) {
                                    let fps_changed = negotiated.fps != rb_fps;
                                    encoder = Some(next_enc);
                                    negotiated.encode_width = rb_w;
                                    negotiated.encode_height = rb_h;
                                    negotiated.fps = rb_fps;
                                    negotiated.bitrate_kbps = safe_bitrate;
                                    manual_quality_override.store(false, Ordering::Relaxed);
                                    if fps_changed {
                                        request_capture_reconfig(
                                            &capture_mailbox,
                                            CaptureConfig {
                                                display_id: spec.display_id.clone(),
                                                target_fps: u32::from(rb_fps.max(15)),
                                                capture_cursor_separately: true,
                                                allow_wgc_fallback: true,
                                            },
                                        );
                                    }
                                    if let Ok(mut p) = pacer.lock() {
                                        p.set_target_bitrate_kbps(safe_bitrate);
                                        p.clear_video();
                                    }
                                    consecutive_encode_errors = 0;
                                    let next_epoch =
                                        active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                                    packetizer.set_session_epoch(next_epoch);
                                    if let Ok(mut ring) = nack_ring.lock() {
                                        ring.clear();
                                    }
                                    need_idr = true;
                                    last_idr_sent_at = None;
                                    abr_state.reset(&negotiated, Instant::now());
                                    let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                                        session_epoch: next_epoch,
                                        profile: negotiated.clone(),
                                    });
                                    continue;
                                }
                            }
                        }
                    }
                    reconfig_rollback = None;
                    let next_tier = current_tier_idx + 1;
                    tiers_exhausted = !activate_host_tier(
                        &mut encoder,
                        &encoder_factory,
                        &tiers,
                        &mut current_tier_idx,
                        next_tier,
                        &mut negotiated,
                        &active_epoch,
                        &mut packetizer,
                        &nack_ring,
                        &mut need_idr,
                        &mut consecutive_encode_errors,
                        None,
                        true,
                        &ctrl_out_tx,
                        &session_id,
                        &format!("{reason:?}"),
                    );
                    if !tiers_exhausted {
                        if let Ok(mut p) = pacer.lock() {
                            p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                            p.clear_video();
                        }
                        last_idr_sent_at = None;
                        abr_state.reset(&negotiated, Instant::now());
                    }
                }
                HostEncoderCmd::SwitchCompatMode { enable } => {
                    let rebuilt = build_profile_ladder(
                        &host_caps,
                        &client_caps,
                        &client_decoders,
                        &spec,
                        route,
                        enable,
                    );
                    if rebuilt.is_empty() {
                        tiers_exhausted = true;
                        let _ = ctrl_out_tx.send(ControlMessage::StreamFailed {
                            session_id: session_id.clone(),
                            reason: "no compatible codec tiers available".to_string(),
                        });
                    } else {
                        tiers = rebuilt;
                        tiers_exhausted = !activate_host_tier(
                            &mut encoder,
                            &encoder_factory,
                            &tiers,
                            &mut current_tier_idx,
                            0,
                            &mut negotiated,
                            &active_epoch,
                            &mut packetizer,
                            &nack_ring,
                            &mut need_idr,
                            &mut consecutive_encode_errors,
                            None,
                            true,
                            &ctrl_out_tx,
                            &session_id,
                            "switch compat mode",
                        );
                        if !tiers_exhausted {
                            if let Ok(mut p) = pacer.lock() {
                                p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                                p.clear_video();
                            }
                            last_idr_sent_at = None;
                            abr_state.reset(&negotiated, Instant::now());
                        }
                    }
                }
                HostEncoderCmd::SwitchYuv444 { enable } => {
                    spec.yuv444 = enable;
                    let rebuilt = build_profile_ladder(
                        &host_caps,
                        &client_caps,
                        &client_decoders,
                        &spec,
                        route,
                        false,
                    );
                    if !rebuilt.is_empty() {
                        tiers = rebuilt;
                        tiers_exhausted = !activate_host_tier(
                            &mut encoder,
                            &encoder_factory,
                            &tiers,
                            &mut current_tier_idx,
                            0,
                            &mut negotiated,
                            &active_epoch,
                            &mut packetizer,
                            &nack_ring,
                            &mut need_idr,
                            &mut consecutive_encode_errors,
                            None,
                            true,
                            &ctrl_out_tx,
                            &session_id,
                            "switch yuv444 mode",
                        );
                        if !tiers_exhausted {
                            if let Ok(mut p) = pacer.lock() {
                                p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                                p.clear_video();
                            }
                            last_idr_sent_at = None;
                            abr_state.reset(&negotiated, Instant::now());
                        }
                    }
                }
                HostEncoderCmd::RequestDisplayMatch {
                    width,
                    height,
                    refresh_hz,
                } => {
                    drop(display_guard.take());
                    let match_res = if width == 0 || height == 0 {
                        // 0x0 explicitly restores the host's native display mode without applying a new mode.
                        Ok(None)
                    } else {
                        DisplaySessionGuard::prepare_for_display(
                            spec.display_id.as_deref(),
                            Some(width),
                            Some(height),
                            Some(u32::from(refresh_hz.max(30))),
                            false,
                            true,
                        )
                        .map(Some)
                    };
                    match match_res {
                        Ok(maybe_guard) => {
                            display_guard = maybe_guard;
                            let _ = &display_guard;
                            if let Ok(displays) = DisplayManager::list_displays() {
                                if !displays.is_empty() {
                                    host_caps.displays = displays;
                                }
                            }
                            let target_disp = spec
                                .display_id
                                .as_deref()
                                .and_then(|id| {
                                    host_caps
                                        .displays
                                        .iter()
                                        .find(|d| d.id.eq_ignore_ascii_case(id))
                                })
                                .or_else(|| host_caps.displays.iter().find(|d| d.is_primary))
                                .or_else(|| host_caps.displays.first())
                                .cloned();
                            let restored_fps = target_disp
                                .as_ref()
                                .map(|d| {
                                    let max_hz = if d.refresh_hz >= 30 {
                                        u16::try_from(d.refresh_hz).unwrap_or(240)
                                    } else {
                                        240
                                    };
                                    desired_fps.min(max_hz).max(15)
                                })
                                .unwrap_or(desired_fps.max(15));
                            request_capture_reconfig(
                                &capture_mailbox,
                                CaptureConfig {
                                    display_id: spec.display_id.clone(),
                                    target_fps: u32::from(restored_fps),
                                    capture_cursor_separately: true,
                                    allow_wgc_fallback: true,
                                },
                            );
                            last_frame = None;
                            capture_stall_recovery_attempted = false;
                            has_unencoded_fresh = false;
                            next_encode_deadline = None;
                            if let Some(disp) = target_disp {
                                let cap_w = (disp.width.max(320) + 1) & !1;
                                let cap_h = (disp.height.max(180) + 1) & !1;
                                let (max_enc_w, max_enc_h) = active_encoder_bounds(
                                    &host_caps,
                                    &client_decoders,
                                    &negotiated,
                                );
                                let (enc_w, enc_h) =
                                    fit_within_bounds(cap_w, cap_h, max_enc_w, max_enc_h);
                                negotiated.capture_width = cap_w;
                                negotiated.capture_height = cap_h;
                                negotiated.encode_width = enc_w;
                                negotiated.encode_height = enc_h;
                                negotiated.fps = restored_fps;
                                negotiated.bitrate_kbps = desired_bitrate_kbps;
                                negotiated.host_dpi_scale_pct =
                                    (disp.scale_factor.clamp(0.5, 4.0) * 100.0).round() as u16;
                                capture_dpi_pct.store(
                                    u32::from(negotiated.host_dpi_scale_pct.max(100)),
                                    Ordering::Relaxed,
                                );
                                encoder = None;
                                enc_submit_times.clear();
                                if let Ok(next_enc) = (encoder_factory)(EncoderConfig {
                                    codec: negotiated.codec,
                                    backend: negotiated.host_backend,
                                    width: negotiated.encode_width,
                                    height: negotiated.encode_height,
                                    fps: u32::from(negotiated.fps.max(15)),
                                    bitrate_kbps: negotiated.bitrate_kbps,
                                    hdr: negotiated.hdr,
                                    yuv444: negotiated.yuv444,
                                }) {
                                    encoder = Some(next_enc);
                                    let next_epoch =
                                        active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                                    packetizer.set_session_epoch(next_epoch);
                                    if let Ok(mut ring) = nack_ring.lock() {
                                        ring.clear();
                                    }
                                    if let Ok(mut p) = pacer.lock() {
                                        p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                                        p.clear_video();
                                    }
                                    pending_abr_res = None;
                                    pli_storm_window.clear();
                                    last_pli_backoff_at = None;
                                    need_idr = true;
                                    last_idr_sent_at = None;
                                    abr_state.reset(&negotiated, Instant::now());
                                    let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                                        session_epoch: next_epoch,
                                        profile: negotiated.clone(),
                                    });
                                }
                            }
                        }
                        Err(err) => {
                            warn!("host RequestDisplayMatch({width}x{height}) failed: {err:#}");
                        }
                    }
                }
                HostEncoderCmd::SwitchDisplay { display_id } => {
                    let target_id = if display_id == "__virtual__" {
                        if DisplayManager::supports_virtual_display() {
                            drop(display_guard.take());
                            let req_w = spec.width.unwrap_or(negotiated.capture_width).max(1280);
                            let req_h = spec.height.unwrap_or(negotiated.capture_height).max(720);
                            match DisplaySessionGuard::prepare(
                                Some(req_w),
                                Some(req_h),
                                Some(u32::from(negotiated.fps)),
                                true,
                            ) {
                                Ok(guard) => {
                                    let created = guard.virtual_display_id.clone();
                                    display_guard = Some(guard);
                                    let _ = &display_guard;
                                    created
                                }
                                Err(err) => {
                                    warn!("host SwitchDisplay virtual display failed: {err:#}");
                                    None
                                }
                            }
                        } else {
                            warn!("virtual display requested on host without virtual display support");
                            None
                        }
                    } else {
                        Some(display_id)
                    };
                    if let Some(ref resolved) = target_id {
                        if let Ok(displays) = DisplayManager::list_displays() {
                            if !displays.is_empty() {
                                host_caps.displays = displays;
                            }
                        }
                        let target_disp = host_caps
                            .displays
                            .iter()
                            .find(|d| d.id.eq_ignore_ascii_case(resolved))
                            .cloned();
                        let restored_fps = target_disp
                            .as_ref()
                            .map(|d| {
                                let max_hz = if d.refresh_hz >= 30 {
                                    u16::try_from(d.refresh_hz).unwrap_or(240)
                                } else {
                                    240
                                };
                                desired_fps.min(max_hz).max(15)
                            })
                            .unwrap_or(desired_fps.max(15));
                        let _ = host_input_tx
                            .send(HostInputCmd::SetActiveDisplay(Some(resolved.clone())));
                        request_capture_reconfig(
                            &capture_mailbox,
                            CaptureConfig {
                                display_id: Some(resolved.clone()),
                                target_fps: u32::from(restored_fps),
                                capture_cursor_separately: true,
                                allow_wgc_fallback: true,
                            },
                        );
                        spec.display_id = Some(resolved.clone());
                        last_frame = None;
                        capture_stall_recovery_attempted = false;
                        has_unencoded_fresh = false;
                        next_encode_deadline = None;
                        if let Some(disp) = target_disp {
                            let cap_w = (disp.width.max(320) + 1) & !1;
                            let cap_h = (disp.height.max(180) + 1) & !1;
                            let (max_enc_w, max_enc_h) = active_encoder_bounds(
                                &host_caps,
                                &client_decoders,
                                &negotiated,
                            );
                            let (enc_w, enc_h) = fit_within_bounds(
                                cap_w,
                                cap_h,
                                max_enc_w,
                                max_enc_h,
                            );
                            negotiated.capture_width = cap_w;
                            negotiated.capture_height = cap_h;
                            negotiated.encode_width = enc_w;
                            negotiated.encode_height = enc_h;
                            negotiated.host_dpi_scale_pct =
                                (disp.scale_factor.clamp(0.5, 4.0) * 100.0).round() as u16;
                            capture_dpi_pct.store(
                                u32::from(negotiated.host_dpi_scale_pct.max(100)),
                                Ordering::Relaxed,
                            );
                        }
                        negotiated.fps = restored_fps;
                        negotiated.bitrate_kbps = desired_bitrate_kbps;
                        encoder = None;
                        if let Ok(next_enc) = (encoder_factory)(EncoderConfig {
                            codec: negotiated.codec,
                            backend: negotiated.host_backend,
                            width: negotiated.encode_width,
                            height: negotiated.encode_height,
                            fps: u32::from(negotiated.fps.max(15)),
                            bitrate_kbps: negotiated.bitrate_kbps,
                            hdr: negotiated.hdr,
                            yuv444: negotiated.yuv444,
                        }) {
                            encoder = Some(next_enc);
                            let next_epoch =
                                active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                            packetizer.set_session_epoch(next_epoch);
                            if let Ok(mut ring) = nack_ring.lock() {
                                ring.clear();
                            }
                            if let Ok(mut p) = pacer.lock() {
                                p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                                p.clear_video();
                            }
                            pending_abr_res = None;
                            pli_storm_window.clear();
                            last_pli_backoff_at = None;
                            need_idr = true;
                            last_idr_sent_at = None;
                            abr_state.reset(&negotiated, Instant::now());
                            let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                                session_epoch: next_epoch,
                                profile: negotiated.clone(),
                            });
                        }
                    }
                }
            }
        }
        if is_wan {
            let direct_now = media_tx.is_direct_udp_active();
            if direct_now != direct_udp_promoted {
                direct_udp_promoted = direct_now;
                if direct_now {
                    let direct_lan = media_tx.is_direct_lan_active();
                    let payload = if direct_lan {
                        LAN_SAFE_PAYLOAD_BYTES
                    } else {
                        DIRECT_P2P_SAFE_PAYLOAD_BYTES
                    };
                    packetizer.set_max_payload_bytes(payload);
                    let prev_kbps = negotiated.bitrate_kbps;
                    let now_promote = Instant::now();
                    let restored_kbps = abr_state.on_direct_udp_promoted(
                        direct_lan,
                        desired_bitrate_kbps,
                        now_promote,
                    );
                    negotiated.bitrate_kbps = restored_kbps;
                    if let Ok(mut p) = pacer.lock() {
                        if direct_lan {
                            p.set_lan_smoothing(true);
                        } else {
                            // Direct UDP P2P over public internet still traverses residential
                            // broadband uplinks; keep WAN pacing active to avoid IDR bursts.
                            p.set_wan_mode(true);
                        }
                        p.set_target_bitrate_kbps(restored_kbps);
                    }
                    if restored_kbps != abr_state.applied_enc_bitrate_kbps() {
                        if let Some(enc) = encoder.as_mut().filter(|e| e.supports_dynamic_rate()) {
                            if let Err(err) = enc.update_rate(restored_kbps, negotiated.fps) {
                                warn!("host encoder direct-UDP restore update_rate failed: {err}");
                            } else {
                                abr_state.mark_encoder_rate_applied(restored_kbps, now_promote);
                            }
                        } else if encoder.is_some() {
                            pending_abr_res = Some((
                                negotiated.encode_width,
                                negotiated.encode_height,
                                encoder_configured_fps,
                                restored_kbps,
                            ));
                        }
                    }
                    pli_storm_window.clear();
                    last_pli_backoff_at = None;
                    info!(
                        "host media path hot-upgraded to direct UDP {} (payload={}B, bitrate {} -> {}kbps)",
                        if direct_lan { "LAN" } else { "P2P" },
                        payload,
                        prev_kbps,
                        restored_kbps
                    );
                } else {
                    packetizer.set_max_payload_bytes(EASYTIER_SAFE_PAYLOAD_BYTES);
                    if let Ok(mut p) = pacer.lock() {
                        p.set_wan_mode(true);
                    }
                    abr_state.set_lan_direct(false);
                    warn!(
                        "host media path reverted to tunnel mode (payload={}B)",
                        EASYTIER_SAFE_PAYLOAD_BYTES
                    );
                }
            }
        }
        let effective_wan = is_wan && !(direct_udp_promoted && media_tx.is_direct_lan_active());
        if ((effective_wan && rtt_inflated_now)
            || last_rtt_poll_at.elapsed() >= Duration::from_millis(500))
            && abr_state.last_feedback_at.elapsed() >= Duration::from_millis(250)
            && last_rtt_poll_at.elapsed() >= Duration::from_millis(250)
        {
            last_rtt_poll_at = Instant::now();
            let live_loss_pct = (live_loss_bps.load(Ordering::Relaxed) as f32) / 100.0;
            let act = abr_state.on_feedback_with_rtt(
                live_loss_pct,
                0,
                0,
                cur_rtt_ms,
                manual_quality_override.load(Ordering::Relaxed),
                last_rtt_poll_at,
            );
            apply_abr_action(act, &mut abr_state, &mut encoder, &mut negotiated, encoder_configured_fps, &mut pending_abr_res);
        }

        if let Some((width, height, fps, bitrate_kbps)) = pending_abr_res {
            let (max_enc_w, max_enc_h) =
                active_encoder_bounds(&host_caps, &client_decoders, &negotiated);
            let (aligned_w, aligned_h) = fit_within_bounds(width, height, max_enc_w, max_enc_h);
            let bitrate_only = aligned_w == negotiated.encode_width
                && aligned_h == negotiated.encode_height
                && fps == encoder_configured_fps;
            encoder = None;
            match (encoder_factory)(EncoderConfig {
                codec: negotiated.codec,
                backend: negotiated.host_backend,
                width: aligned_w,
                height: aligned_h,
                fps: u32::from(fps.max(15)),
                bitrate_kbps,
                hdr: negotiated.hdr,
                yuv444: negotiated.yuv444,
            }) {
                Ok(next_enc) => {
                    encoder = Some(next_enc);
                    negotiated.encode_width = aligned_w;
                    negotiated.encode_height = aligned_h;
                    if !bitrate_only {
                        negotiated.fps = fps;
                        encoder_configured_fps = fps;
                    }
                    negotiated.bitrate_kbps = bitrate_kbps;
                    if let Ok(mut p) = pacer.lock() {
                        p.set_target_bitrate_kbps(bitrate_kbps);
                        p.clear_video();
                    }
                    consecutive_encode_errors = 0;
                    // Bitrate-only encoder recreation emits fresh VPS/SPS/PPS + IDR with identical
                    // geometry and fps, so keep session_epoch unchanged to avoid tearing down the
                    // client hardware decoder, flushing audio jitter, or triggering a PLI round-trip.
                    let target_epoch = if bitrate_only {
                        active_epoch.load(Ordering::Relaxed)
                    } else {
                        let next_epoch = active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                        packetizer.set_session_epoch(next_epoch);
                        next_epoch
                    };
                    if let Ok(mut ring) = nack_ring.lock() {
                        ring.clear();
                    }
                    need_idr = true;
                    last_idr_sent_at = None;
                    abr_state.note_encoder_recreated(bitrate_kbps, Instant::now());
                    info!(
                        target: LOG_DISPLAY,
                        "host ABR encoder recreated: epoch={} bitrate_only={} {}x{}@{}fps target={}kbps",
                        target_epoch, bitrate_only, aligned_w, aligned_h, encoder_configured_fps, bitrate_kbps
                    );
                    let mut profile_to_send = negotiated.clone();
                    if bitrate_only {
                        profile_to_send.fps = encoder_configured_fps;
                    }
                    let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                        session_epoch: target_epoch,
                        profile: profile_to_send,
                    });
                }
                Err(err) => {
                    warn!("host ABR encoder recreate failed ({aligned_w}x{aligned_h}): {err}");
                    let next_tier = current_tier_idx + 1;
                    tiers_exhausted = !activate_host_tier(
                        &mut encoder,
                        &encoder_factory,
                        &tiers,
                        &mut current_tier_idx,
                        next_tier,
                        &mut negotiated,
                        &active_epoch,
                        &mut packetizer,
                        &nack_ring,
                        &mut need_idr,
                        &mut consecutive_encode_errors,
                        None,
                        true,
                        &ctrl_out_tx,
                        &session_id,
                        &err.to_string(),
                    );
                    if !tiers_exhausted {
                        if let Ok(mut p) = pacer.lock() {
                            p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                            p.clear_video();
                        }
                        last_idr_sent_at = None;
                        abr_state.reset(&negotiated, Instant::now());
                    }
                }
            }
        }

        // Level-triggered encoder bitrate reconciliation: if a previous ABR recovery/backoff step
        // was deferred by cooldown or delta threshold and ABR target has since stabilized, push
        // the pending rate once cooldown clears so the hardware encoder never stays stuck below target.
        if let Some(enc) = encoder.as_mut().filter(|e| e.supports_dynamic_rate()) {
            let now = Instant::now();
            if abr_state.should_update_encoder_rate(negotiated.bitrate_kbps, now) {
                if let Err(err) = enc.update_rate(negotiated.bitrate_kbps, negotiated.fps) {
                    warn!("host encoder deferred update_rate failed: {err}");
                } else {
                    abr_state.mark_encoder_rate_applied(negotiated.bitrate_kbps, now);
                }
            }
        }

        if tiers_exhausted {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        // Drift-free phase-locked pacing against decoupled capture mailbox.
        let base_period = Duration::from_micros(1_000_000 / u64::from(negotiated.fps.max(15)));
        let frame_period =
            if effective_wan && (rtt_severe_now || abr_state.is_rtt_severe(cur_rtt_ms)) {
                base_period.max(Duration::from_millis(33))
            } else {
                base_period
            };

        // Allow a 2.5ms DWM VSync phase tolerance so newly captured desktop frames are encoded
        // immediately instead of sleeping past the next VSync edge and introducing judder.
        let pacing_slack = Duration::from_micros(2_500).min(frame_period / 4);
        let effective_period = frame_period.saturating_sub(pacing_slack);
        let now = Instant::now();
        let wait_until_slot = if need_idr {
            Duration::ZERO
        } else {
            next_encode_deadline
                .map(|dl| dl.saturating_duration_since(now))
                .unwrap_or(Duration::ZERO)
        };

        let (pulled_frame, pulled_cap_us, pulled_cap_count) = {
            let (lock, cvar) = &*capture_mailbox;
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            if !guard.fresh && !has_unencoded_fresh && !need_idr {
                let wait_dur = wait_until_slot.max(Duration::from_millis(8));
                if let Ok((g, _)) = cvar.wait_timeout(guard, wait_dur) {
                    guard = g;
                } else {
                    break;
                }
            } else if !wait_until_slot.is_zero() {
                drop(guard);
                std::thread::sleep(wait_until_slot.min(Duration::from_millis(4)));
                guard = match lock.lock() {
                    Ok(g) => g,
                    Err(_) => break,
                };
            }
            let cnt = guard.cap_count;
            guard.cap_count = 0;
            let cap_us = guard.latest_cap_us;
            let frame = if guard.fresh {
                guard.fresh = false;
                guard.latest_frame.take()
            } else {
                None
            };
            (frame, cap_us, cnt)
        };

        if pulled_cap_count > 0 {
            diag_cap = diag_cap.saturating_add(pulled_cap_count);
            cap_samples.push(pulled_cap_us);
        }
        if let Some(fresh_frame) = pulled_frame {
            capture_stall_recovery_attempted = false;
            last_fresh_pts_us = fresh_frame.pts_us();
            last_frame_update_at = Instant::now();
            last_idle_refine_at = last_frame_update_at;
            idle_refine_remaining = IDLE_REFINE_FRAMES;
            last_frame = Some(fresh_frame);
            has_unencoded_fresh = true;
        }

        let now_enc = Instant::now();
        let pacing_ready = need_idr || next_encode_deadline.is_none_or(|dl| now_enc >= dl);
        // Apply backpressure before encoding P-frames when the pacer is still draining a
        // large keyframe/backlog: capture mailbox keeps overwriting with the freshest desktop
        // image, so once the queue drains below 40ms we encode the latest frame with an intact GOP.
        let pacer_busy_for_p_frame = if need_idr {
            false
        } else {
            pacer
                .lock()
                .map(|p| p.estimated_video_drain_ms() >= 40)
                .unwrap_or(false)
        };
        let frame_to_encode = if has_unencoded_fresh && pacing_ready && !pacer_busy_for_p_frame {
            has_unencoded_fresh = false;
            next_encode_deadline = Some(now_enc + effective_period);
            last_frame.as_ref()
        } else if !has_unencoded_fresh && !pacer_busy_for_p_frame {
            let should_refine = !need_idr
                && !rtt_inflated_now
                && idle_refine_remaining > 0
                && last_idle_refine_at.elapsed() >= IDLE_REFINE_INTERVAL;
            if need_idr {
                idle_refine_remaining = 0;
            } else if should_refine {
                idle_refine_remaining = idle_refine_remaining.saturating_sub(1);
                last_idle_refine_at = Instant::now();
            }
            if need_idr || should_refine {
                if let Some(frame) = last_frame.as_mut() {
                    let delta_us = (last_frame_update_at.elapsed().as_micros() as u64).max(1);
                    frame.set_pts_us(last_fresh_pts_us.saturating_add(delta_us));
                }
                next_encode_deadline = Some(now_enc + frame_period);
                last_frame.as_ref()
            } else {
                None
            }
        } else {
            if pacer_busy_for_p_frame {
                std::thread::sleep(Duration::from_millis(4));
            }
            None
        };

        let t_enc0 = Instant::now();
        let Some(enc) = encoder.as_mut() else {
            continue;
        };
        let submitted_idr = frame_to_encode.is_some() && need_idr;
        let submitted_frame = frame_to_encode.is_some();
        let encode_res = if let Some(frame) = frame_to_encode {
            if submitted_idr {
                need_idr = false;
                last_idr_sent_at = Some(Instant::now());
            }
            if enc_submit_times.len() >= 16 {
                enc_submit_times.pop_front();
            }
            enc_submit_times.push_back((frame.pts_us(), t_enc0));
            enc.encode(frame, submitted_idr)
        } else {
            enc.drain_pending()
        };

        let mut current = match encode_res {
            Ok(pkt) => pkt,
            Err(err) => {
                if submitted_frame {
                    let _ = enc_submit_times.pop_back();
                }
                if submitted_idr {
                    need_idr = true;
                }
                let immediate_fallback = matches!(
                    err,
                    MediaError::DeviceLost | MediaError::UnsupportedResolution { .. }
                );
                consecutive_encode_errors = consecutive_encode_errors.saturating_add(1);
                warn!(
                    "host encoder error (count={consecutive_encode_errors}, immediate={immediate_fallback}): {err}"
                );
                if immediate_fallback
                    || consecutive_encode_errors >= CONSECUTIVE_ERROR_FALLBACK_THRESHOLD
                {
                    enc_submit_times.clear();
                    let next_tier = current_tier_idx + 1;
                    tiers_exhausted = !activate_host_tier(
                        &mut encoder,
                        &encoder_factory,
                        &tiers,
                        &mut current_tier_idx,
                        next_tier,
                        &mut negotiated,
                        &active_epoch,
                        &mut packetizer,
                        &nack_ring,
                        &mut need_idr,
                        &mut consecutive_encode_errors,
                        None,
                        true,
                        &ctrl_out_tx,
                        &session_id,
                        &err.to_string(),
                    );
                    if !tiers_exhausted {
                        if let Ok(mut p) = pacer.lock() {
                            p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                            p.clear_video();
                        }
                        last_idr_sent_at = None;
                        abr_state.reset(&negotiated, Instant::now());
                    }
                }
                continue;
            }
        };

        while let Some(pkt) = current {
            consecutive_encode_errors = 0;
            diag_enc = diag_enc.saturating_add(1);
            let submit_t0 = match_encode_submit_time(&mut enc_submit_times, pkt.pts_us, t_enc0);
            let total_enc_us = submit_t0.elapsed().as_micros() as u32;
            let pure_enc_us = total_enc_us.saturating_sub(pkt.convert_us);
            if pkt.convert_us > 0 {
                csc_samples.push(pkt.convert_us);
            }
            enc_samples.push(pure_enc_us);
            if pkt.is_keyframe {
                diag_idr = diag_idr.saturating_add(1);
                diag_max_idr_bytes = diag_max_idr_bytes.max(pkt.data.len());
                let now_idr = Instant::now();
                last_idr_sent_at = Some(now_idr);
                while pli_storm_window
                    .front()
                    .is_some_and(|t| now_idr.saturating_duration_since(*t) > Duration::from_secs(2))
                {
                    pli_storm_window.pop_front();
                }
                if is_wan
                    && pkt.data.len() >= 96 * 1024
                    && pli_storm_window.len() >= 3
                    && last_pli_backoff_at
                        .is_none_or(|prev| now_idr.saturating_duration_since(prev) >= Duration::from_secs(2))
                {
                    let floor = min_bitrate_for_route(
                        negotiated.encode_width,
                        negotiated.encode_height,
                        !is_wan,
                    );
                    let next_kbps = ((negotiated.bitrate_kbps as f32) * 0.75)
                        .round() as u32;
                    let clamped_kbps = next_kbps.max(floor);
                    if clamped_kbps < negotiated.bitrate_kbps {
                        warn!(
                            "host PLI storm ({} requests/2s with {}KB IDR); backing off bitrate {} -> {} kbps",
                            pli_storm_window.len(),
                            pkt.data.len() / 1024,
                            negotiated.bitrate_kbps,
                            clamped_kbps
                        );
                        abr_state.on_pli_storm_backoff(clamped_kbps, now_idr);
                        if encoder.as_ref().is_none_or(|e| e.supports_dynamic_rate()) {
                            negotiated.bitrate_kbps = clamped_kbps;
                            if let Ok(mut p) = pacer.lock() {
                                p.set_target_bitrate_kbps(clamped_kbps);
                            }
                            if let Some(enc) = encoder.as_mut() {
                                let _ = enc.update_rate(clamped_kbps, negotiated.fps);
                            }
                        } else {
                            // AMF ignores live bitrate updates; recreate encoder + pacer together
                            // on the next tick so IDR size and pacing rate stay aligned.
                            pending_pli_recreate = Some((
                                negotiated.encode_width,
                                negotiated.encode_height,
                                encoder_configured_fps,
                                clamped_kbps,
                            ));
                        }
                        last_pli_backoff_at = Some(now_idr);
                        pli_storm_window.clear();
                    }
                }
            }

            // Wait briefly if client UDP MediaHello has not arrived yet on frame 1.
            if !media_tx.peer_ready() {
                let wait_start = Instant::now();
                while !media_tx.peer_ready()
                    && !shutdown.load(Ordering::Relaxed)
                    && wait_start.elapsed() < Duration::from_millis(200)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }

            let t_pack0 = Instant::now();
            let raw_loss = (live_loss_bps.load(Ordering::Relaxed) as f32) / 10_000.0;
            let effective_wan = is_wan && !(direct_udp_promoted && media_tx.is_direct_lan_active());
            packetizer.set_rtt_ms(cur_rtt_ms);
            let (fid, shards) = packetizer.packetize_video_frame(
                &pkt.data,
                pkt.is_keyframe,
                (pkt.pts_us & 0xffff_ffff) as u32,
                raw_loss,
                effective_wan,
            )?;
            diag_max_shards = diag_max_shards.max(shards.len());
            let pack_us = t_pack0.elapsed().as_micros() as u32;
            pack_samples.push(pack_us);

            if sent_pts_ring.len() >= 64 {
                sent_pts_ring.pop_front();
            }
            sent_pts_ring.push_back((fid, pkt.pts_us));

            let frame_bytes: u64 = shards.iter().map(|s| s.len() as u64).sum();
            window_bytes_sent += frame_bytes;
            window_frames_sent = window_frames_sent.saturating_add(1);
            diag_send_ok = diag_send_ok.saturating_add(1);

            if let Ok(mut ring) = nack_ring.lock() {
                ring.push_back((fid, shards.clone()));
                let mut total_bytes: usize = ring
                    .iter()
                    .map(|(_, s)| s.iter().map(|pkt| pkt.len()).sum::<usize>())
                    .sum();
                while ring.len() > NACK_RING_CAPACITY
                    || (ring.len() > 4 && total_bytes > NACK_RING_MAX_BYTES)
                {
                    if let Some((_, evicted)) = ring.pop_front() {
                        let ev_bytes: usize = evicted.iter().map(|pkt| pkt.len()).sum();
                        total_bytes = total_bytes.saturating_sub(ev_bytes);
                    }
                }
            }
            let pacer_dropped = if let Ok(mut p) = pacer.lock() {
                p.push_video_frame(fid, pkt.is_keyframe, shards)
            } else {
                0
            };
            diag_send_drop = diag_send_drop.saturating_add(pacer_dropped as u32);
            pacer_notify.notify_one();

            current = encoder
                .as_mut()
                .and_then(|enc| enc.drain_pending().ok().flatten());
        }

        let elapsed = last_telemetry.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f64().max(0.1);
            let measured_kbps = (((window_bytes_sent as f64) * 8.0) / (secs * 1000.0)) as u32;
            last_measured_kbps = measured_kbps;
            let measured_fps = ((f64::from(window_frames_sent)) / secs).round() as u16;
            let stats = TelemetryStats {
                session_epoch: active_epoch.load(Ordering::Relaxed),
                capture_p50_us: percentile_u32(&mut cap_samples, 50),
                capture_p95_us: percentile_u32(&mut cap_samples, 95),
                convert_p50_us: percentile_u32(&mut csc_samples, 50),
                encode_p50_us: percentile_u32(&mut enc_samples, 50),
                encode_p95_us: percentile_u32(&mut enc_samples, 95),
                encode_p99_us: percentile_u32(&mut enc_samples, 99),
                pack_p50_us: percentile_u32(&mut pack_samples, 50),
                decode_p50_us: 0,
                render_p50_us: 0,
                rtt_ms: (host_rtt_us.load(Ordering::Relaxed) as f32) / 1000.0,
                loss_rate_pct: (live_loss_bps.load(Ordering::Relaxed) as f32) / 100.0,
                fec_recovery_pct: 0.0,
                bitrate_kbps: measured_kbps,
                fps: measured_fps,
                encoder_backend: encoder
                    .as_ref()
                    .map(|e| e.implementation_name())
                    .unwrap_or_else(|| backend_cli_name(negotiated.host_backend))
                    .to_string(),
            };
            cap_samples.clear();
            csc_samples.clear();
            enc_samples.clear();
            pack_samples.clear();
            window_bytes_sent = 0;
            window_frames_sent = 0;
            if last_diag_log.elapsed() >= Duration::from_secs(2) {
                last_diag_log = Instant::now();
                let in_ev = host_in_ev.swap(0, Ordering::Relaxed);
                info!(
                    target: LOG_DISPLAY,
                    "host pipeline stats (2s): tier={}/{} epoch={} cap={} enc={} idr={} max_idr_kb={} max_shards={} send_ok={} pacer_drop={} in_ev={} | cap={:.1}ms csc={:.1}ms enc={:.1}ms rtt={:.1}ms {}kbps(target={}kbps enc={}kbps) {}fps",
                    current_tier_idx + 1,
                    tiers.len(),
                    stats.session_epoch,
                    diag_cap,
                    diag_enc,
                    diag_idr,
                    diag_max_idr_bytes / 1024,
                    diag_max_shards,
                    diag_send_ok,
                    diag_send_drop,
                    in_ev,
                    stats.capture_p50_us as f32 / 1000.0,
                    stats.convert_p50_us as f32 / 1000.0,
                    stats.encode_p50_us as f32 / 1000.0,
                    stats.rtt_ms,
                    stats.bitrate_kbps,
                    negotiated.bitrate_kbps,
                    abr_state.applied_enc_bitrate_kbps(),
                    stats.fps
                );
                diag_cap = 0;
                diag_enc = 0;
                diag_idr = 0;
                diag_send_ok = 0;
                diag_send_drop = 0;
                diag_max_shards = 0;
                diag_max_idr_bytes = 0;
            }
            last_telemetry = Instant::now();
            if let Ok(mut pg_lock) = privacy_guard.lock() {
                if pg_lock.as_ref().is_some_and(|pg| !pg.is_active()) {
                    *pg_lock = None;
                    let _ = ctrl_out_tx.send(ControlMessage::PrivacyScreenState {
                        active: false,
                        reason: Some("被控端已退出隐私屏".to_string()),
                    });
                }
            }
            let _ = ctrl_out_tx.send(ControlMessage::Telemetry(stats));
        }
    }

    {
        let (lock, cvar) = &*capture_mailbox;
        if let Ok(mut g) = lock.lock() {
            g.closed = true;
            cvar.notify_all();
        }
    }
    if let Some(handle) = capture_thread {
        let _ = handle.join();
    }

    Ok(())
}

fn spawn_client_decode_worker(
    route: RouteKind,
    shared_rtt_us: Arc<AtomicU32>,
    decode_hud: Arc<Mutex<LiveStreamHudStats>>,
    decode_frame_sink: DecodedFrameSink,
    decoder_factory: DecoderFactory,
    decode_rx: std::sync::mpsc::Receiver<ClientDecodeCmd>,
    decode_ev_tx: mpsc::UnboundedSender<ClientDecodeEvent>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("fluxdesk-video-decode".to_string())
        .spawn(move || {
            let mut decoder: Option<Box<dyn VideoDecoder>> = None;
            let mut worker_epoch = 0u32;
            let mut worker_tier = 0usize;
            let mut awaiting_keyframe = true;
            let mut last_decoded_frame_id: Option<u32> = None;
            let mut highest_keyframe_id: Option<u32> = None;
            let mut consecutive_decode_errors = 0u32;
            let mut consecutive_render_errors = 0u32;
            let mut fallback_emitted_for_epoch = false;
            let mut last_gap_idr_at = Instant::now();
            let mut gap_started_at: Option<Instant> = None;
            // Reorder buffer for out-of-order P-frames arriving via datagram while a uni-stream
            // keyframe or NACK-recovered multi-shard frame is still in flight.
            const REORDER_MAX_FRAMES: usize = 32;
            let mut reorder_buf: BTreeMap<u32, (u32, Vec<u8>)> = BTreeMap::new();

            let decode_one = |dec: &mut dyn VideoDecoder,
                              frame_id: u32,
                              capture_ts_us: u32,
                              data: &[u8],
                              worker_epoch: u32,
                              worker_tier: usize,
                              awaiting_keyframe: &mut bool,
                              last_decoded_frame_id: &mut Option<u32>,
                              consecutive_decode_errors: &mut u32,
                              consecutive_render_errors: &mut u32,
                              fallback_emitted_for_epoch: &mut bool|
             -> bool {
                let t0 = Instant::now();
                match dec.decode(data, u64::from(capture_ts_us)) {
                    Ok(Some(decoded)) => {
                        *consecutive_decode_errors = 0;
                        *last_decoded_frame_id = Some(frame_id);
                        let dec_us = t0.elapsed().as_micros() as u32;
                        if let Ok(mut hud) = decode_hud.lock() {
                            if hud.route.is_none() {
                                hud.route = Some(route);
                            }
                            hud.local_decode_us = dec_us;
                            let sample = (shared_rtt_us.load(Ordering::Relaxed) as f32) / 1000.0;
                            hud.stats.rtt_ms = smooth_rtt_ms(hud.stats.rtt_ms, sample);
                        }
                        match (decode_frame_sink)(decoded) {
                            Ok(()) => {
                                *consecutive_render_errors = 0;
                                let _ = decode_ev_tx.send(ClientDecodeEvent::FrameRendered {
                                    epoch: worker_epoch,
                                });
                            }
                            Err(render_err) => {
                                *consecutive_render_errors =
                                    consecutive_render_errors.saturating_add(1);
                                warn!(
                                    "client video render error ({}/{}): {render_err:#}",
                                    *consecutive_render_errors,
                                    CONSECUTIVE_ERROR_FALLBACK_THRESHOLD
                                );
                                if *consecutive_render_errors
                                    >= CONSECUTIVE_ERROR_FALLBACK_THRESHOLD
                                {
                                    *fallback_emitted_for_epoch = true;
                                    let _ = decode_ev_tx.send(
                                        ClientDecodeEvent::FallbackTriggered {
                                            epoch: worker_epoch,
                                            failed_tier: worker_tier,
                                            reason: FallbackReason::ConsecutiveRenderErrors {
                                                count: *consecutive_render_errors,
                                                last_error: render_err.to_string(),
                                            },
                                        },
                                    );
                                    return false;
                                }
                            }
                        }
                        true
                    }
                    Ok(None) => {
                        *consecutive_decode_errors = 0;
                        *last_decoded_frame_id = Some(frame_id);
                        true
                    }
                    Err(err) => {
                        *consecutive_decode_errors = consecutive_decode_errors.saturating_add(1);
                        warn!(
                            "client video decode error ({}/{}): {err}",
                            *consecutive_decode_errors, CONSECUTIVE_ERROR_FALLBACK_THRESHOLD
                        );
                        *awaiting_keyframe = true;
                        *last_decoded_frame_id = None;
                        dec.flush();
                        if *consecutive_decode_errors >= CONSECUTIVE_ERROR_FALLBACK_THRESHOLD {
                            *fallback_emitted_for_epoch = true;
                            let _ = decode_ev_tx.send(ClientDecodeEvent::FallbackTriggered {
                                epoch: worker_epoch,
                                failed_tier: worker_tier,
                                reason: FallbackReason::ConsecutiveDecodeErrors {
                                    count: *consecutive_decode_errors,
                                    last_error: err.to_string(),
                                },
                            });
                        } else {
                            let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                epoch: worker_epoch,
                            });
                        }
                        false
                    }
                }
            };

            loop {
                let recv_wait = if gap_started_at.is_some() {
                    Duration::from_millis(20)
                } else {
                    Duration::from_millis(250)
                };
                let rtt_dur = Duration::from_micros(u64::from(shared_rtt_us.load(Ordering::Relaxed)));
                let is_wan_decode = !matches!(route, RouteKind::LanDirect);
                let gap_timeout = if is_wan_decode {
                    rtt_dur
                        .saturating_mul(6)
                        .clamp(Duration::from_millis(120), Duration::from_millis(240))
                } else {
                    rtt_dur
                        .saturating_mul(3)
                        .clamp(Duration::from_millis(60), Duration::from_millis(120))
                };
                let gap_idr_cooldown = if is_wan_decode {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(250)
                };

                match decode_rx.recv_timeout(recv_wait) {
                    Ok(ClientDecodeCmd::Destroy) => {
                        decoder = None;
                        awaiting_keyframe = true;
                        last_decoded_frame_id = None;
                        highest_keyframe_id = None;
                        gap_started_at = None;
                        reorder_buf.clear();
                    }
                    Ok(ClientDecodeCmd::Reconfig { epoch, profile }) => {
                        // Strict synchronous teardown before instantiating new decoder.
                        decoder = None;
                        worker_epoch = epoch;
                        worker_tier = profile.tier_index;
                        awaiting_keyframe = true;
                        last_decoded_frame_id = None;
                        highest_keyframe_id = None;
                        consecutive_decode_errors = 0;
                        consecutive_render_errors = 0;
                        fallback_emitted_for_epoch = false;
                        last_gap_idr_at = Instant::now();
                        gap_started_at = None;
                        reorder_buf.clear();

                        match (decoder_factory)(DecoderConfig {
                            codec: profile.codec,
                            backend: profile.client_backend,
                            width: profile.encode_width,
                            height: profile.encode_height,
                            hdr: profile.hdr,
                            yuv444: profile.yuv444,
                        }) {
                            Ok(next_dec) => {
                                info!(
                                    "client decoder ready: epoch={} tier={} backend={:?}",
                                    epoch,
                                    worker_tier,
                                    next_dec.backend()
                                );
                                decoder = Some(next_dec);
                                let _ = decode_ev_tx.send(ClientDecodeEvent::DecoderInitialized {
                                    epoch,
                                    tier_index: worker_tier,
                                    result: Ok(()),
                                });
                            }
                            Err(err) => {
                                warn!(
                                    "client decoder init failed (epoch={} tier={}): {err}",
                                    epoch, worker_tier
                                );
                                fallback_emitted_for_epoch = true;
                                let _ = decode_ev_tx.send(ClientDecodeEvent::DecoderInitialized {
                                    epoch,
                                    tier_index: worker_tier,
                                    result: Err(err.to_string()),
                                });
                            }
                        }
                    }
                    Ok(ClientDecodeCmd::Frame {
                        epoch,
                        frame_id,
                        is_keyframe,
                        capture_ts_us,
                        data,
                    }) => {
                        if epoch != worker_epoch || fallback_emitted_for_epoch {
                            continue;
                        }
                        let Some(dec) = decoder.as_mut() else {
                            continue;
                        };
                        if is_keyframe {
                            // Never step backwards to a stale delayed uni-stream IDR.
                            if highest_keyframe_id.is_some_and(|hi| frame_id <= hi)
                                || (!awaiting_keyframe
                                    && last_decoded_frame_id.is_some_and(|prev| frame_id <= prev))
                            {
                                debug!(
                                    "ignoring stale keyframe fid={} (highest_kf={:?} last_dec={:?} epoch={})",
                                    frame_id, highest_keyframe_id, last_decoded_frame_id, worker_epoch
                                );
                                continue;
                            }
                            awaiting_keyframe = false;
                            reorder_buf.retain(|&id, _| id > frame_id);
                        } else if awaiting_keyframe {
                            if reorder_buf.len() >= REORDER_MAX_FRAMES {
                                if let Some(&oldest) = reorder_buf.keys().next() {
                                    reorder_buf.remove(&oldest);
                                }
                            }
                            reorder_buf.insert(frame_id, (capture_ts_us, data));
                            if last_gap_idr_at.elapsed() >= Duration::from_millis(500) {
                                last_gap_idr_at = Instant::now();
                                let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                    epoch: worker_epoch,
                                });
                            }
                            continue;
                        } else if last_decoded_frame_id.is_some_and(|prev| frame_id <= prev) {
                            // Ignore late duplicate or already-decoded P-frame.
                            continue;
                        } else if last_decoded_frame_id
                            .is_some_and(|prev| frame_id != prev.wrapping_add(1))
                        {
                            // Buffer future P-frame briefly so an in-flight uni-stream IDR or
                            // NACK-recovered frame can arrive without triggering a false IDR storm.
                            if reorder_buf.len() >= REORDER_MAX_FRAMES {
                                if let Some(&oldest) = reorder_buf.keys().next() {
                                    reorder_buf.remove(&oldest);
                                }
                            }
                            reorder_buf.insert(frame_id, (capture_ts_us, data));
                            let started = *gap_started_at.get_or_insert_with(Instant::now);
                            if started.elapsed() >= gap_timeout
                                || reorder_buf.len() >= REORDER_MAX_FRAMES
                            {
                                warn!(
                                    "client decode frame gap: prev={:?} buffered_min={:?} len={} waited={}ms epoch={} -> flush & request IDR",
                                    last_decoded_frame_id,
                                    reorder_buf.keys().next().copied(),
                                    reorder_buf.len(),
                                    started.elapsed().as_millis(),
                                    worker_epoch
                                );
                                awaiting_keyframe = true;
                                gap_started_at = None;
                                reorder_buf.clear();
                                if last_gap_idr_at.elapsed() >= gap_idr_cooldown {
                                    last_gap_idr_at = Instant::now();
                                    let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                        epoch: worker_epoch,
                                    });
                                }
                            }
                            continue;
                        }

                        let ok = decode_one(
                            dec.as_mut(),
                            frame_id,
                            capture_ts_us,
                            &data,
                            worker_epoch,
                            worker_tier,
                            &mut awaiting_keyframe,
                            &mut last_decoded_frame_id,
                            &mut consecutive_decode_errors,
                            &mut consecutive_render_errors,
                            &mut fallback_emitted_for_epoch,
                        );
                        if fallback_emitted_for_epoch {
                            decoder = None;
                            gap_started_at = None;
                            reorder_buf.clear();
                            continue;
                        }
                        if ok {
                            if is_keyframe {
                                highest_keyframe_id = Some(
                                    highest_keyframe_id.map_or(frame_id, |hi| hi.max(frame_id)),
                                );
                            }
                            gap_started_at = None;
                            while let Some(next_expected) =
                                last_decoded_frame_id.map(|p| p.wrapping_add(1))
                            {
                                let Some((p_ts, p_data)) = reorder_buf.remove(&next_expected) else {
                                    break;
                                };
                                let p_ok = decode_one(
                                    dec.as_mut(),
                                    next_expected,
                                    p_ts,
                                    &p_data,
                                    worker_epoch,
                                    worker_tier,
                                    &mut awaiting_keyframe,
                                    &mut last_decoded_frame_id,
                                    &mut consecutive_decode_errors,
                                    &mut consecutive_render_errors,
                                    &mut fallback_emitted_for_epoch,
                                );
                                if !p_ok || fallback_emitted_for_epoch {
                                    if fallback_emitted_for_epoch {
                                        decoder = None;
                                        reorder_buf.clear();
                                    }
                                    break;
                                }
                            }
                            if let Some(prev) = last_decoded_frame_id {
                                reorder_buf.retain(|&id, _| id > prev);
                            }
                            if !awaiting_keyframe && !fallback_emitted_for_epoch && !reorder_buf.is_empty() {
                                gap_started_at = Some(Instant::now());
                            }
                        } else {
                            gap_started_at = None;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(started) = gap_started_at {
                            if !awaiting_keyframe
                                && !fallback_emitted_for_epoch
                                && started.elapsed() >= gap_timeout
                            {
                                if decoder.is_some() {
                                    warn!(
                                        "client decode frame gap timeout: prev={:?} buffered_min={:?} len={} waited={}ms epoch={} -> flush & request IDR",
                                        last_decoded_frame_id,
                                        reorder_buf.keys().next().copied(),
                                        reorder_buf.len(),
                                        started.elapsed().as_millis(),
                                        worker_epoch
                                    );
                                    awaiting_keyframe = true;
                                    gap_started_at = None;
                                    reorder_buf.clear();
                                    if last_gap_idr_at.elapsed() >= gap_idr_cooldown {
                                        last_gap_idr_at = Instant::now();
                                        let _ = decode_ev_tx.send(
                                            ClientDecodeEvent::RequestKeyFrame {
                                                epoch: worker_epoch,
                                            },
                                        );
                                    }
                                }
                            }
                        } else if awaiting_keyframe
                            && decoder.is_some()
                            && !fallback_emitted_for_epoch
                            && last_gap_idr_at.elapsed() >= Duration::from_millis(500)
                        {
                            last_gap_idr_at = Instant::now();
                            let _ = decode_ev_tx.send(ClientDecodeEvent::RequestKeyFrame {
                                epoch: worker_epoch,
                            });
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("spawn fluxdesk-video-decode thread")
}

#[allow(clippy::too_many_arguments)]
fn push_ui_state(
    tx: &watch::Sender<StreamUiState>,
    phase: StreamPhase,
    session_epoch: u32,
    total_tiers: usize,
    profile: &StreamProfile,
    rx_fps: u16,
    render_fps: u16,
    last_frame_age_ms: u64,
    input_uipi_blocked: bool,
    compat_mode: bool,
    privacy_screen_active: bool,
    status_notice: Option<String>,
    last_error: Option<String>,
) {
    tx.send_if_modified(|state| {
        let next = StreamUiState {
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
            compat_mode,
            privacy_screen_active,
            host_dpi_scale_pct: profile.host_dpi_scale_pct,
            rx_fps,
            render_fps,
            last_frame_age_ms,
            input_uipi_blocked,
            status_notice,
            last_error,
            reconnect_attempt: 0,
            reconnect_max: 0,
        };
        if *state == next {
            false
        } else {
            *state = next;
            true
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn mark_client_network_lost(
    exit_reason: &AtomicU8,
    ui_state_tx: &watch::Sender<StreamUiState>,
    session_epoch: u32,
    total_tiers: usize,
    profile: &StreamProfile,
    rx_fps: u16,
    render_fps: u16,
    last_frame_age_ms: u64,
    input_uipi_blocked: bool,
    compat_mode: bool,
    privacy_screen_active: bool,
    reason_text: &str,
) {
    if exit_reason
        .compare_exchange(
            StreamExitReason::Running.as_u8(),
            StreamExitReason::NetworkLost.as_u8(),
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        push_ui_state(
            ui_state_tx,
            StreamPhase::Reconnecting,
            session_epoch,
            total_tiers,
            profile,
            rx_fps,
            render_fps,
            last_frame_age_ms,
            input_uipi_blocked,
            compat_mode,
            privacy_screen_active,
            None,
            Some(reason_text.to_string()),
        );
    }
}

async fn run_batched_tcp_writer<W>(
    mut stream: W,
    mut rx: mpsc::UnboundedReceiver<ControlMessage>,
    label: &'static str,
) where
    W: tokio::io::AsyncWrite + Unpin,
{
    use std::collections::VecDeque;
    use tokio::io::AsyncWriteExt;

    let mut deferred_bulk: VecDeque<ControlMessage> = VecDeque::new();
    let mut rx_closed = false;

    loop {
        // Prioritize interactive input and small control messages ahead of bulk clipboard payloads.
        let mut batch = Vec::new();
        let mut got_priority = false;

        if !rx_closed {
            let first = if deferred_bulk.is_empty() {
                match rx.recv().await {
                    Some(msg) => Some(msg),
                    None => {
                        rx_closed = true;
                        None
                    }
                }
            } else {
                match rx.try_recv() {
                    Ok(msg) => Some(msg),
                    Err(mpsc::error::TryRecvError::Empty) => None,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        rx_closed = true;
                        None
                    }
                }
            };

            if let Some(msg) = first {
                if is_bulk_clipboard_ctrl_msg(&msg) {
                    deferred_bulk.push_back(msg);
                } else {
                    if let Ok(bytes) = encode_frame(&msg) {
                        batch.extend_from_slice(&bytes);
                    }
                    got_priority = true;
                }
            }

            while batch.len() < 32 * 1024 {
                match rx.try_recv() {
                    Ok(msg) => {
                        if is_bulk_clipboard_ctrl_msg(&msg) {
                            deferred_bulk.push_back(msg);
                        } else {
                            if let Ok(bytes) = encode_frame(&msg) {
                                batch.extend_from_slice(&bytes);
                            }
                            got_priority = true;
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        rx_closed = true;
                        break;
                    }
                }
            }
        }

        if got_priority && !batch.is_empty() {
            if let Err(err) = stream.write_all(&batch).await {
                warn!("{label} write failed: {err:#}");
                break;
            }
            if let Err(err) = stream.flush().await {
                warn!("{label} flush failed: {err:#}");
                break;
            }
            continue;
        }

        if let Some(bulk_msg) = deferred_bulk.pop_front() {
            if let Ok(bytes) = encode_frame(&bulk_msg) {
                if let Err(err) = stream.write_all(&bytes).await {
                    warn!("{label} write failed: {err:#}");
                    break;
                }
                if let Err(err) = stream.flush().await {
                    warn!("{label} flush failed: {err:#}");
                    break;
                }
            }
            continue;
        }

        if rx_closed {
            break;
        }
    }
}

fn is_bulk_clipboard_ctrl_msg(msg: &ControlMessage) -> bool {
    matches!(
        msg,
        ControlMessage::ClipboardUpdate {
            payload: ClipboardPayload::Files { .. } | ClipboardPayload::PngImage { .. },
            ..
        } | ControlMessage::ClipboardBatchBegin { .. }
            | ControlMessage::ClipboardBatchFileStart { .. }
            | ControlMessage::ClipboardBatchFileChunk { .. }
            | ControlMessage::ClipboardBatchFileEnd { .. }
            | ControlMessage::ClipboardBatchEnd { .. }
            | ControlMessage::ClipboardBatchAbort { .. }
    )
}

/// Client-side streaming pipeline implementing an explicit FSM (`Negotiating` -> `ProbingFirstFrame`
/// -> `Streaming` <-> `Reconfiguring` -> `Error`), mTLS-TCP reliable control/input, AEAD native UDP
/// media with multi-block RS-FEC, 150ms UDP FastNack, FastPli, TWCC feedback, and `StreamUiState`.
pub fn spawn_client_media_pipeline(
    session: ControlSession,
    media: ClientMediaChannel,
    params: ClientPipelineParams,
    mut input_rx: mpsc::UnboundedReceiver<InputEvent>,
    mut ctrl_cmd_rx: mpsc::UnboundedReceiver<ControlMessage>,
    clipboard_rx: mpsc::UnboundedReceiver<ClipboardOutbound>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Acquire 1 ms OS timer resolution on Windows client so 5 ms audio pacing ticks do not
        // coalesce to the default 15.625 ms timer tick and cause periodic underrun crackling.
        let _timer_guard = TimerResolutionGuard::acquire();
        let (mut ctrl_recv, ctrl_send, _, _, _, _) = session.into_split();
        let is_wan = !matches!(params.route, RouteKind::LanDirect);
        let shared_rtt_us = Arc::new(AtomicU32::new(if is_wan { 25_000 } else { 2_000 }));

        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<ClientDecodeCmd>(64);
        let (decode_ev_tx, mut decode_ev_rx) = mpsc::unbounded_channel::<ClientDecodeEvent>();
        let decode_thread = spawn_client_decode_worker(
            params.route,
            Arc::clone(&shared_rtt_us),
            Arc::clone(&params.hud_stats),
            Arc::clone(&params.frame_sink),
            Arc::clone(&params.decoder_factory),
            decode_rx,
            decode_ev_tx,
        );

        let audio_frame_ms = params.negotiated.audio_opus_frame_ms;
        let mut audio_jitter = AudioJitterBuffer::new(is_wan, audio_frame_ms.max(5));
        let mut audio_player: Option<Box<dyn AudioPlayer>> = if audio_frame_ms > 0 {
            match create_default_audio_player(AudioCodecConfig {
                sample_rate: 48_000,
                channels: 2,
                frame_ms: audio_frame_ms,
                bitrate_kbps: 128,
                enable_fec: true,
                enable_dtx: true,
            }) {
                Ok(p) => {
                    info!("client audio player ready: {}", p.backend_name());
                    Some(p)
                }
                Err(err) => {
                    warn!("client audio playback unavailable: {err:#}");
                    None
                }
            }
        } else {
            None
        };

        let mut phase = StreamPhase::Negotiating;
        let mut active_epoch = params.initial_epoch.max(1);
        let total_tiers = params.total_tiers.max(1);
        let mut current_profile = params.negotiated.clone();
        let mut input_uipi_blocked = false;
        let mut compat_mode = params.initial_compat_mode;
        let mut privacy_screen_active = false;
        let mut status_notice: Option<String> = None;
        let mut last_error: Option<String> = None;

        let clip_sink = ClipboardSink::with_hash_and_enabled(
            Arc::clone(&params.clipboard_shared_hash),
            Arc::clone(&params.clipboard_enabled),
        );
        let mut client_clip_tree_rx = ClipboardTreeReceiver::new(clip_sink.clone());
        let mut reassembler = FrameReassembler::new(active_epoch);
        let mut recovery = RecoveryScheduler::new();

        let started_at = Instant::now();
        let mut epoch_started_at = Instant::now();
        let mut last_frame_at = Instant::now();
        let mut last_video_rx_at = Instant::now();
        let mut has_rendered_in_epoch = false;
        let mut first_frame_deadline: Option<tokio::time::Instant> = None;
        let mut reconfig_deadline: Option<tokio::time::Instant> = None;

        let mut last_feedback_at = Instant::now();
        let mut last_ping_at = Instant::now() - Duration::from_millis(250);
        let mut last_peer_activity = Instant::now();
        let mut last_ctrl_rx_at = Instant::now();
        let mut last_ctrl_ping_at = Instant::now();
        let mut ctrl_ping_nonce: u64 = 1;
        let mut network_unstable_active = false;
        let mut network_lost_msg: Option<&'static str> = None;
        let mut last_pli_sent_at: Option<Instant> = None;
        let mut last_abs_mouse_sent = Instant::now() - Duration::from_millis(10);
        let mut pending_abs_mouse: Option<(u32, u16, u16)> = None;
        let mut abs_mouse_flush_deadline: Option<tokio::time::Instant> = None;
        const ABS_MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(3);
        let mut last_wheel_sent = Instant::now() - Duration::from_millis(10);
        let mut pending_wheel: Option<(i32, i32)> = None;
        let mut wheel_flush_deadline: Option<tokio::time::Instant> = None;
        const WHEEL_COALESCE_INTERVAL: Duration = Duration::from_millis(6);
        let mut fps_window_start = Instant::now();
        let mut rx_window_frames: u16 = 0;
        let mut render_window_frames: u16 = 0;
        let mut current_rx_fps: u16 = 0;
        let mut current_render_fps: u16 = 0;
        let mut last_client_diag_log = Instant::now();
        let mut diag_rx_frames: u32 = 0;
        let mut diag_ren_frames: u32 = 0;
        let mut diag_nack_sent: u32 = 0;
        let mut diag_pli_sent: u32 = 0;
        let mut diag_max_gap_ms: u64 = 0;
        let mut diag_peak_loss_pct: f32 = 0.0;
        let mut diag_peak_fec_pct: f32 = 0.0;
        let mut epoch_rx_dg: u64 = 0;
        let mut epoch_rx_frames: u64 = 0;
        let mut epoch_rx_idr_dg: u64 = 0;

        let mut active_route = params.route;
        let mut last_direct_rx_at = Instant::now();
        let mut direct_upgraded_at: Option<Instant> = None;
        let mut last_pong_at: Option<Instant> = None;
        let mut recovery_tick = tokio::time::interval(Duration::from_millis(25));
        let mut nack_tick = tokio::time::interval(Duration::from_millis(10));
        nack_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut audio_tick = tokio::time::interval(Duration::from_millis(5));
        audio_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::unbounded_channel::<anyhow::Result<ControlMessage>>();
        let ctrl_recv_task = tokio::spawn(async move {
            loop {
                let res = read_frame(&mut ctrl_recv).await;
                let is_err = res.is_err();
                if ctrl_in_tx.send(res).is_err() || is_err {
                    break;
                }
            }
        });

        let (ctrl_out_tx, ctrl_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
        let ctrl_write_task = tokio::spawn(run_batched_tcp_writer(
            ctrl_send,
            ctrl_out_rx,
            "client mTLS-TCP ctrl",
        ));
        let client_clip_bridge_task = spawn_dedicated_clipboard_channel_bridge(
            params.session_id.clone(),
            clipboard_rx,
            ctrl_out_tx.clone(),
            clip_sink.clone(),
            params.clipboard_channel_rx,
            "client",
        );

        let (udp_in_tx, mut udp_in_rx) = mpsc::channel::<(Vec<u8>, SocketAddr)>(4096);
        let media_rx = media.clone();
        let udp_recv_task = tokio::spawn(async move {
            let mut raw_buf = vec![0u8; 65536];
            loop {
                match media_rx.recv_datagram_with_src(&mut raw_buf).await {
                    Ok((plain, src)) => {
                        if udp_in_tx.send((plain, src)).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        warn!("client UDP media recv closed: {err:#}");
                        break;
                    }
                }
            }
        });

        let mut punch_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        if matches!(params.route, RouteKind::EasyTierP2p | RouteKind::EasyTierRelay) {
            let media_probe = media.clone();
            let ctrl_probe = ctrl_out_tx.clone();
            let sid_probe = params.session_id.clone();
            let stun_probe = params.stun_servers.clone();
            punch_tasks.push(tokio::spawn(async move {
                // Retry UdpPunchOffer periodically while still on the EasyTier tunnel so a
                // transient relay stall or missed punch window never traps the session on relay.
                const MAX_ATTEMPTS: u32 = 6;
                const RETRY_INTERVAL: Duration = Duration::from_secs(3);
                for attempt in 1..=MAX_ATTEMPTS {
                    if media_probe.is_using_direct_upgrade() {
                        break;
                    }
                    let cands = media_probe.discover_candidates(&stun_probe).await;
                    if !cands.is_empty() && !media_probe.is_using_direct_upgrade() {
                        let cand_strings: Vec<String> =
                            cands.iter().map(|a| a.to_string()).collect();
                        info!(
                            "client sending UdpPunchOffer (attempt {}/{}, {} candidates: {:?})",
                            attempt,
                            MAX_ATTEMPTS,
                            cand_strings.len(),
                            cand_strings
                        );
                        if ctrl_probe
                            .send(ControlMessage::UdpPunchOffer {
                                session_id: sid_probe.clone(),
                                candidates: cand_strings,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    tokio::time::sleep(RETRY_INTERVAL).await;
                }
            }));
        }

        // Trigger initial decoder creation immediately.
        push_ui_state(
            &params.ui_state_tx,
            phase,
            active_epoch,
            total_tiers,
            &current_profile,
            current_rx_fps,
            current_render_fps,
            0,
            input_uipi_blocked,
            compat_mode,
            privacy_screen_active,
            status_notice.clone(),
            None,
        );
        let _ = decode_tx.send(ClientDecodeCmd::Reconfig {
            epoch: active_epoch,
            profile: current_profile.clone(),
        });

        info!(
            "client v4 media pipeline started: session_id={} epoch={} codec={:?} {}x{}@{}fps yuv444={} route={:?}",
            params.session_id,
            active_epoch,
            current_profile.codec,
            current_profile.encode_width,
            current_profile.encode_height,
            current_profile.fps,
            current_profile.yuv444,
            params.route
        );

        loop {
            let ff_sleep = async {
                if let Some(deadline) = first_frame_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let rc_sleep = async {
                if let Some(deadline) = reconfig_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let abs_flush_sleep = async {
                if let Some(deadline) = abs_mouse_flush_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let wheel_flush_sleep = async {
                if let Some(deadline) = wheel_flush_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            tokio::select! {
                _ = abs_flush_sleep, if pending_abs_mouse.is_some() => {
                    abs_mouse_flush_deadline = None;
                    if let Some((display_id, x, y)) = pending_abs_mouse.take() {
                        last_abs_mouse_sent = Instant::now();
                        let ts = started_at.elapsed().as_micros() as u32;
                        let dg = encode_mouse_abs_datagram(active_epoch, display_id, x, y, ts);
                        let _ = media.try_send_datagram(&dg);
                    }
                }
                _ = wheel_flush_sleep, if pending_wheel.is_some() => {
                    if !flush_pending_wheel(
                        &mut pending_wheel,
                        &mut wheel_flush_deadline,
                        &mut last_wheel_sent,
                        &ctrl_out_tx,
                    ) {
                        warn!("client mTLS-TCP input queue closed");
                        break;
                    }
                }
                _ = ff_sleep, if phase == StreamPhase::ProbingFirstFrame && first_frame_deadline.is_some() => {
                    first_frame_deadline = None;
                    phase = StreamPhase::Reconfiguring;
                    reconfig_deadline = Some(tokio::time::Instant::now() + params.reconfig_timeout);
                    let (pending_cnt, pending_idr) = reassembler.pending_summary();
                    let msg = format!(
                        "first frame not rendered within {}ms on epoch {} (tier {}) [rx_dg={} rx_frames={} idr_dg={} pending={} pending_idr={:?}]",
                        params.first_frame_timeout.as_millis(),
                        active_epoch,
                        current_profile.tier_index,
                        epoch_rx_dg,
                        epoch_rx_frames,
                        epoch_rx_idr_dg,
                        pending_cnt,
                        pending_idr
                    );
                    warn!("{msg}");
                    last_error = Some(msg);
                    let _ = decode_tx.send(ClientDecodeCmd::Destroy);
                    push_ui_state(
                        &params.ui_state_tx,
                        phase,
                        active_epoch,
                        total_tiers,
                        &current_profile,
                        current_rx_fps,
                        current_render_fps,
                        epoch_started_at.elapsed().as_millis() as u64,
                        input_uipi_blocked,
                        compat_mode,
                        privacy_screen_active,
                        status_notice.clone(),
                        last_error.clone(),
                    );
                    if ctrl_out_tx
                        .send(ControlMessage::FallbackRequest {
                            session_epoch: active_epoch,
                            failed_tier: current_profile.tier_index,
                            reason: FallbackReason::FirstFrameTimeout,
                        })
                        .is_err()
                    {
                        warn!("client failed to queue FirstFrameTimeout FallbackRequest");
                        break;
                    }
                }
                _ = rc_sleep, if phase == StreamPhase::Reconfiguring && reconfig_deadline.is_some() => {
                    reconfig_deadline = None;
                    phase = StreamPhase::Error;
                    let msg = last_error.clone().unwrap_or_else(|| {
                        format!(
                            "reconfigure timed out after {}ms waiting for HostSelectProfile",
                            params.reconfig_timeout.as_millis()
                        )
                    });
                    warn!("client entering Error phase: {msg}");
                    last_error = Some(msg.clone());
                    let _ = decode_tx.send(ClientDecodeCmd::Destroy);
                    push_ui_state(
                        &params.ui_state_tx,
                        phase,
                        active_epoch,
                        total_tiers,
                        &current_profile,
                        current_rx_fps,
                        current_render_fps,
                        epoch_started_at.elapsed().as_millis() as u64,
                        input_uipi_blocked,
                        compat_mode,
                        privacy_screen_active,
                        status_notice.clone(),
                        last_error.clone(),
                    );
                }
                Some(ev) = decode_ev_rx.recv() => {
                    match ev {
                        ClientDecodeEvent::DecoderInitialized { epoch, tier_index, result } => {
                            if epoch != active_epoch {
                                continue;
                            }
                            match result {
                                Ok(()) => {
                                    phase = StreamPhase::ProbingFirstFrame;
                                    epoch_started_at = Instant::now();
                                    has_rendered_in_epoch = false;
                                    reconfig_deadline = None;
                                    first_frame_deadline = Some(
                                        tokio::time::Instant::now() + params.first_frame_timeout,
                                    );
                                    push_ui_state(
                                        &params.ui_state_tx,
                                        phase,
                                        active_epoch,
                                        total_tiers,
                                        &current_profile,
                                        current_rx_fps,
                                        current_render_fps,
                                        0,
                                        input_uipi_blocked,
                                        compat_mode,
                                        privacy_screen_active,
                                        status_notice.clone(),
                                        last_error.clone(),
                                    );
                                    last_pli_sent_at = Some(Instant::now());
                                    let _ = media.try_send_datagram(&encode_fast_pli_datagram(
                                        FastPliDatagram {
                                            session_epoch: active_epoch,
                                            last_good_frame_id: None,
                                        },
                                    ));
                                    let _ = ctrl_out_tx.send(ControlMessage::RequestKeyFrame {
                                        session_epoch: active_epoch,
                                        last_good_frame_id: None,
                                    });
                                }
                                Err(err_detail) => {
                                    phase = StreamPhase::Reconfiguring;
                                    first_frame_deadline = None;
                                    reconfig_deadline = Some(
                                        tokio::time::Instant::now() + params.reconfig_timeout,
                                    );
                                    last_error = Some(err_detail.clone());
                                    push_ui_state(
                                        &params.ui_state_tx,
                                        phase,
                                        active_epoch,
                                        total_tiers,
                                        &current_profile,
                                        current_rx_fps,
                                        current_render_fps,
                                        0,
                                        input_uipi_blocked,
                                        compat_mode,
                                        privacy_screen_active,
                                        status_notice.clone(),
                                        last_error.clone(),
                                    );
                                    if ctrl_out_tx
                                        .send(ControlMessage::FallbackRequest {
                                            session_epoch: epoch,
                                            failed_tier: tier_index,
                                            reason: FallbackReason::DecoderInitFailed(err_detail),
                                        })
                                        .is_err()
                                    {
                                        warn!("client failed to queue DecoderInitFailed FallbackRequest");
                                        break;
                                    }
                                }
                            }
                        }
                        ClientDecodeEvent::FrameRendered { epoch } => {
                            if epoch != active_epoch {
                                continue;
                            }
                            let now_ren = Instant::now();
                            if has_rendered_in_epoch {
                                let gap_ms = now_ren.saturating_duration_since(last_frame_at).as_millis() as u64;
                                if gap_ms <= 500 {
                                    diag_max_gap_ms = diag_max_gap_ms.max(gap_ms);
                                }
                            }
                            last_frame_at = now_ren;
                            has_rendered_in_epoch = true;
                            render_window_frames = render_window_frames.saturating_add(1);
                            diag_ren_frames = diag_ren_frames.saturating_add(1);
                            if phase == StreamPhase::ProbingFirstFrame {
                                phase = StreamPhase::Streaming;
                                first_frame_deadline = None;
                                reconfig_deadline = None;
                                last_error = None;
                                push_ui_state(
                                    &params.ui_state_tx,
                                    phase,
                                    active_epoch,
                                    total_tiers,
                                    &current_profile,
                                    current_rx_fps,
                                    current_render_fps,
                                    0,
                                    input_uipi_blocked,
                                    compat_mode,
                                    privacy_screen_active,
                                    status_notice.clone(),
                                    None,
                                );
                            }
                        }
                        ClientDecodeEvent::RequestKeyFrame { epoch } => {
                            let rtt = Duration::from_micros(u64::from(shared_rtt_us.load(Ordering::Relaxed)));
                            if epoch == active_epoch
                                && matches!(phase, StreamPhase::ProbingFirstFrame | StreamPhase::Streaming)
                                && can_send_pli(last_pli_sent_at, rtt, Instant::now())
                            {
                                last_pli_sent_at = Some(Instant::now());
                                diag_pli_sent = diag_pli_sent.saturating_add(1);
                                let last_good = reassembler.last_emitted_frame_id();
                                let _ = media.try_send_datagram(&encode_fast_pli_datagram(
                                    FastPliDatagram {
                                        session_epoch: active_epoch,
                                        last_good_frame_id: last_good,
                                    },
                                ));
                                let _ = ctrl_out_tx.send(ControlMessage::RequestKeyFrame {
                                    session_epoch: active_epoch,
                                    last_good_frame_id: last_good,
                                });
                            }
                        }
                        ClientDecodeEvent::FallbackTriggered { epoch, failed_tier, reason } => {
                            if epoch != active_epoch
                                || matches!(phase, StreamPhase::Reconfiguring | StreamPhase::Error)
                            {
                                continue;
                            }
                            phase = StreamPhase::Reconfiguring;
                            first_frame_deadline = None;
                            reconfig_deadline =
                                Some(tokio::time::Instant::now() + params.reconfig_timeout);
                            last_error = Some(format!("{reason:?}"));
                            push_ui_state(
                                &params.ui_state_tx,
                                phase,
                                active_epoch,
                                total_tiers,
                                &current_profile,
                                current_rx_fps,
                                current_render_fps,
                                epoch_started_at.elapsed().as_millis() as u64,
                                input_uipi_blocked,
                                compat_mode,
                                privacy_screen_active,
                                status_notice.clone(),
                                last_error.clone(),
                            );
                            if ctrl_out_tx
                                .send(ControlMessage::FallbackRequest {
                                    session_epoch: epoch,
                                    failed_tier,
                                    reason,
                                })
                                .is_err()
                            {
                                warn!("client failed to queue FallbackRequest");
                                break;
                            }
                        }
                    }
                }
                maybe_dg = udp_in_rx.recv() => {
                    let Some((bytes, src_addr)) = maybe_dg else {
                        warn!("client UDP media rx closed");
                        if phase != StreamPhase::Error {
                            network_lost_msg = Some("媒体通道已断开");
                            break;
                        }
                        continue;
                    };
                    last_peer_activity = Instant::now();
                    if network_unstable_active {
                        network_unstable_active = false;
                        if status_notice.as_deref() == Some("网络不稳定") {
                            status_notice = None;
                        }
                    }
                    if src_addr != media.fallback_addr() && !src_addr.ip().is_loopback() {
                        last_direct_rx_at = Instant::now();
                        if !media.is_using_direct_upgrade() {
                            media.switch_active_remote(src_addr);
                            direct_upgraded_at = Some(Instant::now());
                            active_route = RouteKind::DirectUdpP2p;
                            if let Ok(mut hud) = params.hud_stats.lock() {
                                hud.route = Some(RouteKind::DirectUdpP2p);
                            }
                            info!("client UDP media hot-upgraded to direct P2P: {src_addr}");
                        }
                    }
                    if let Ok(hdr) = MediaDatagramHeader::decode(&bytes) {
                        if hdr.packet_type() == Some(MediaDatagramType::MediaHelloAck)
                            || hdr.packet_type() == Some(MediaDatagramType::MediaHello)
                        {
                            continue;
                        }
                        if hdr.packet_type() == Some(MediaDatagramType::MediaPong) {
                            last_pong_at = Some(Instant::now());
                            let now_us = (started_at.elapsed().as_micros() & 0xffff_ffff) as u32;
                            let sample_us = now_us.wrapping_sub(hdr.capture_ts_us).clamp(500, 2_000_000);
                            let prev = shared_rtt_us.load(Ordering::Relaxed);
                            let smoothed = if prev == 0 {
                                sample_us
                            } else {
                                ((prev as u64 * 3 + sample_us as u64) / 4) as u32
                            };
                            shared_rtt_us.store(smoothed, Ordering::Relaxed);
                            continue;
                        }
                    }
                    if let Some(audio_dg) = decode_audio_datagram(&bytes) {
                        if audio_dg.session_epoch == active_epoch && audio_player.is_some() {
                            audio_jitter.push(audio_dg);
                        }
                        continue;
                    }
                    if !matches!(
                        phase,
                        StreamPhase::ProbingFirstFrame
                            | StreamPhase::Streaming
                            | StreamPhase::Reconfiguring
                    ) {
                        continue;
                    }
                    epoch_rx_dg = epoch_rx_dg.saturating_add(1);
                    match reassembler.push_datagram(&bytes) {
                        Ok(Some(assembled)) => {
                            epoch_rx_frames = epoch_rx_frames.saturating_add(1);
                            if assembled.is_keyframe {
                                epoch_rx_idr_dg = epoch_rx_idr_dg.saturating_add(1);
                            }
                            rx_window_frames = rx_window_frames.saturating_add(1);
                            diag_rx_frames = diag_rx_frames.saturating_add(1);
                            last_video_rx_at = Instant::now();
                            audio_jitter.update_video_pts(assembled.capture_ts_us);
                            let _ = decode_tx.try_send(ClientDecodeCmd::Frame {
                                epoch: active_epoch,
                                frame_id: assembled.frame_id,
                                is_keyframe: assembled.is_keyframe,
                                capture_ts_us: assembled.capture_ts_us,
                                data: assembled.data,
                            });
                        }
                        Ok(None) => {}
                        Err(err) => warn!("client reassembler error (epoch={active_epoch}): {err:#}"),
                    }
                }
                _ = audio_tick.tick(), if audio_player.is_some() => {
                    audio_jitter.set_video_stale(last_video_rx_at.elapsed() > Duration::from_millis(150));
                    if let Some(player) = audio_player.as_mut() {
                        player.set_muted(params.audio_muted.load(Ordering::Relaxed));
                        player.set_playback_rate(audio_jitter.playback_rate());
                        let target_buf_ms = if is_wan { 40u32 } else { 22u32 };
                        let mut popped = 0u8;
                        while popped < 4 && player.buffered_ms() < target_buf_ms {
                            match audio_jitter.pop_next() {
                                AudioPop::Packet(pkt) => {
                                    let _ = player.push_packet(&EncodedAudioPacket {
                                        pts_us: u64::from(pkt.pts_us),
                                        frame_ms: pkt.frame_ms,
                                        data: pkt.opus_payload,
                                    });
                                    popped += 1;
                                }
                                AudioPop::Plc => {
                                    let _ = player.push_plc();
                                    popped += 1;
                                }
                                AudioPop::Hold => break,
                            }
                        }
                    }
                }
                Some(ev) = input_rx.recv() => {
                    if phase == StreamPhase::Error {
                        continue;
                    }
                    // Never drop discrete TCP inputs (clicks/keys/wheel) during Reconfiguring or ProbingFirstFrame.
                    match ev {
                        InputEvent::MouseMoveRel { dx, dy } => {
                            let ts = started_at.elapsed().as_micros() as u32;
                            let dg = encode_mouse_rel_datagram(active_epoch, dx, dy, ts);
                            let _ = media.try_send_datagram(&dg);
                        }
                        InputEvent::MouseMoveAbs { display_id, x, y } => {
                            let now = Instant::now();
                            if now.duration_since(last_abs_mouse_sent) >= ABS_MOUSE_COALESCE_INTERVAL {
                                pending_abs_mouse = None;
                                abs_mouse_flush_deadline = None;
                                last_abs_mouse_sent = now;
                                let ts = started_at.elapsed().as_micros() as u32;
                                let dg = encode_mouse_abs_datagram(active_epoch, display_id, x, y, ts);
                                let _ = media.try_send_datagram(&dg);
                            } else {
                                pending_abs_mouse = Some((display_id, x, y));
                                if abs_mouse_flush_deadline.is_none() {
                                    let remain = ABS_MOUSE_COALESCE_INTERVAL
                                        .saturating_sub(now.duration_since(last_abs_mouse_sent));
                                    abs_mouse_flush_deadline =
                                        Some(tokio::time::Instant::now() + remain);
                                }
                            }
                        }
                        InputEvent::MouseWheel { dx, dy } => {
                            if let Some((display_id, x, y)) = pending_abs_mouse.take() {
                                abs_mouse_flush_deadline = None;
                                last_abs_mouse_sent = Instant::now();
                                let ts = started_at.elapsed().as_micros() as u32;
                                let dg = encode_mouse_abs_datagram(active_epoch, display_id, x, y, ts);
                                let _ = media.try_send_datagram(&dg);
                            }
                            let now = Instant::now();
                            let (acc_dx, acc_dy) = match pending_wheel {
                                Some((px, py)) => (
                                    px.saturating_add(i32::from(dx)),
                                    py.saturating_add(i32::from(dy)),
                                ),
                                None => (i32::from(dx), i32::from(dy)),
                            };
                            if now.duration_since(last_wheel_sent) >= WHEEL_COALESCE_INTERVAL
                                || acc_dx.abs() >= 120
                                || acc_dy.abs() >= 120
                            {
                                pending_wheel = Some((acc_dx, acc_dy));
                                if !flush_pending_wheel(
                                    &mut pending_wheel,
                                    &mut wheel_flush_deadline,
                                    &mut last_wheel_sent,
                                    &ctrl_out_tx,
                                ) {
                                    warn!("client mTLS-TCP input queue closed");
                                    break;
                                }
                            } else {
                                pending_wheel = Some((acc_dx, acc_dy));
                                if wheel_flush_deadline.is_none() {
                                    let remain = WHEEL_COALESCE_INTERVAL
                                        .saturating_sub(now.duration_since(last_wheel_sent));
                                    wheel_flush_deadline =
                                        Some(tokio::time::Instant::now() + remain);
                                }
                            }
                        }
                        ev @ InputEvent::MouseButtonAbs { .. } => {
                            pending_abs_mouse = None;
                            abs_mouse_flush_deadline = None;
                            if !flush_pending_wheel(
                                &mut pending_wheel,
                                &mut wheel_flush_deadline,
                                &mut last_wheel_sent,
                                &ctrl_out_tx,
                            ) {
                                warn!("client mTLS-TCP input queue closed");
                                break;
                            }
                            if ctrl_out_tx.send(ControlMessage::Input(ev)).is_err() {
                                warn!("client mTLS-TCP input queue closed");
                                break;
                            }
                        }
                        other => {
                            if let Some((display_id, x, y)) = pending_abs_mouse.take() {
                                abs_mouse_flush_deadline = None;
                                last_abs_mouse_sent = Instant::now();
                                let ts = started_at.elapsed().as_micros() as u32;
                                let dg = encode_mouse_abs_datagram(active_epoch, display_id, x, y, ts);
                                let _ = media.try_send_datagram(&dg);
                            }
                            if !flush_pending_wheel(
                                &mut pending_wheel,
                                &mut wheel_flush_deadline,
                                &mut last_wheel_sent,
                                &ctrl_out_tx,
                            ) {
                                warn!("client mTLS-TCP input queue closed");
                                break;
                            }
                            if ctrl_out_tx.send(ControlMessage::Input(other)).is_err() {
                                warn!("client mTLS-TCP input queue closed");
                                break;
                            }
                        }
                    }
                }
                Some(cmd) = ctrl_cmd_rx.recv() => {
                    let is_end = matches!(cmd, ControlMessage::EndStream { .. });
                    if is_end {
                        let _ = params.exit_reason.compare_exchange(
                            StreamExitReason::Running.as_u8(),
                            StreamExitReason::LocalClosed.as_u8(),
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                    }
                    if let ControlMessage::SwitchCompatMode { enable } = cmd {
                        compat_mode = enable;
                    }
                    let is_compat = matches!(
                        cmd,
                        ControlMessage::SwitchCompatMode { .. } | ControlMessage::SwitchYuv444 { .. }
                    );
                    if ctrl_out_tx.send(cmd).is_err() {
                        warn!("client mTLS-TCP ctrl command queue closed");
                        break;
                    }
                    if is_end {
                        info!("client sent EndStream; closing pipeline");
                        break;
                    }
                    if is_compat {
                        phase = StreamPhase::Reconfiguring;
                        first_frame_deadline = None;
                        reconfig_deadline =
                            Some(tokio::time::Instant::now() + params.reconfig_timeout);
                        last_error = None;
                        let _ = decode_tx.send(ClientDecodeCmd::Destroy);
                        push_ui_state(
                            &params.ui_state_tx,
                            phase,
                            active_epoch,
                            total_tiers,
                            &current_profile,
                            current_rx_fps,
                            current_render_fps,
                            0,
                            input_uipi_blocked,
                            compat_mode,
                            privacy_screen_active,
                            status_notice.clone(),
                            None,
                        );
                    }
                }
                maybe_ctrl = ctrl_in_rx.recv() => {
                    let Some(ctrl_msg) = maybe_ctrl else {
                        warn!(target: LOG_SESSION, "client mTLS-TCP ctrl channel closed");
                        break;
                    };
                    if ctrl_msg.is_ok() {
                        let now_rx = Instant::now();
                        last_peer_activity = now_rx;
                        last_ctrl_rx_at = now_rx;
                        if network_unstable_active {
                            network_unstable_active = false;
                            if status_notice.as_deref() == Some("网络不稳定") {
                                status_notice = None;
                            }
                        }
                    }
                    match ctrl_msg {
                        Ok(ControlMessage::Ping { nonce, sent_at_ms }) => {
                            let _ = ctrl_out_tx.send(ControlMessage::Pong { nonce, sent_at_ms });
                        }
                        Ok(ControlMessage::Pong { .. }) => {}
                        Ok(ControlMessage::EndStream { .. }) => {
                            info!(target: LOG_SESSION, "remote host ended stream cleanly");
                            let _ = params.exit_reason.compare_exchange(
                                StreamExitReason::Running.as_u8(),
                                StreamExitReason::PeerEnded.as_u8(),
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                            break;
                        }
                        Ok(ControlMessage::HostSelectProfile {
                            session_epoch,
                            profile,
                        }) => {
                            if session_epoch < active_epoch {
                                debug!(
                                    target: LOG_DISPLAY,
                                    "ignoring stale HostSelectProfile epoch={} (active={})",
                                    session_epoch, active_epoch
                                );
                                continue;
                            }
                            let is_bitrate_only_hot_update = session_epoch == active_epoch
                                && matches!(
                                    phase,
                                    StreamPhase::Streaming
                                        | StreamPhase::ProbingFirstFrame
                                        | StreamPhase::Reconfiguring
                                )
                                && profile.codec == current_profile.codec
                                && profile.encode_width == current_profile.encode_width
                                && profile.encode_height == current_profile.encode_height
                                && profile.fps == current_profile.fps
                                && profile.yuv444 == current_profile.yuv444
                                && profile.hdr == current_profile.hdr
                                && profile.client_backend == current_profile.client_backend;
                            if is_bitrate_only_hot_update {
                                current_profile = profile.clone();
                                push_ui_state(
                                    &params.ui_state_tx,
                                    phase,
                                    active_epoch,
                                    total_tiers,
                                    &current_profile,
                                    current_rx_fps,
                                    current_render_fps,
                                    epoch_started_at.elapsed().as_millis() as u64,
                                    input_uipi_blocked,
                                    compat_mode,
                                    privacy_screen_active,
                                    status_notice.clone(),
                                    last_error.clone(),
                                );
                                info!(
                                    target: LOG_DISPLAY,
                                    "client applied hot bitrate update epoch={} target={}kbps",
                                    session_epoch, profile.bitrate_kbps
                                );
                                continue;
                            }
                            active_epoch = session_epoch;
                            current_profile = profile.clone();
                            phase = StreamPhase::Reconfiguring;
                            first_frame_deadline = None;
                            reconfig_deadline =
                                Some(tokio::time::Instant::now() + params.reconfig_timeout);
                            epoch_started_at = Instant::now();
                            has_rendered_in_epoch = false;
                            last_pli_sent_at = None;
                            epoch_rx_dg = 0;
                            epoch_rx_frames = 0;
                            epoch_rx_idr_dg = 0;
                            reassembler.set_active_epoch(active_epoch);
                            audio_jitter.on_epoch_change();
                            recovery = RecoveryScheduler::new();

                            push_ui_state(
                                &params.ui_state_tx,
                                phase,
                                active_epoch,
                                total_tiers,
                                &current_profile,
                                current_rx_fps,
                                current_render_fps,
                                0,
                                input_uipi_blocked,
                                compat_mode,
                                privacy_screen_active,
                                status_notice.clone(),
                                last_error.clone(),
                            );
                            let _ = decode_tx.send(ClientDecodeCmd::Reconfig {
                                epoch: active_epoch,
                                profile: profile.clone(),
                            });
                            info!(
                                target: LOG_DISPLAY,
                                "client applied HostSelectProfile epoch={} tier={} {:?} {}x{}@{} target={}kbps yuv444={}",
                                session_epoch,
                                profile.tier_index,
                                profile.codec,
                                profile.encode_width,
                                profile.encode_height,
                                profile.fps,
                                profile.bitrate_kbps,
                                profile.yuv444
                            );
                        }
                        Ok(ControlMessage::StreamFailed { reason, .. }) => {
                            warn!(target: LOG_SESSION, "host reported StreamFailed (tiers exhausted): {reason}");
                            phase = StreamPhase::Error;
                            first_frame_deadline = None;
                            reconfig_deadline = None;
                            last_error = Some(reason);
                            let _ = decode_tx.send(ClientDecodeCmd::Destroy);
                            push_ui_state(
                                &params.ui_state_tx,
                                phase,
                                active_epoch,
                                total_tiers,
                                &current_profile,
                                current_rx_fps,
                                current_render_fps,
                                epoch_started_at.elapsed().as_millis() as u64,
                                input_uipi_blocked,
                                compat_mode,
                                privacy_screen_active,
                                status_notice.clone(),
                                last_error.clone(),
                            );
                        }
                        Ok(ControlMessage::SessionPreempted { by_device_name, .. }) => {
                            warn!("stream preempted by {by_device_name}");
                            params.preempted_flag.store(true, Ordering::Relaxed);
                            let _ = params.exit_reason.compare_exchange(
                                StreamExitReason::Running.as_u8(),
                                StreamExitReason::Preempted.as_u8(),
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                            break;
                        }
                        Ok(ControlMessage::InputBlockedByUipi { active }) => {
                            input_uipi_blocked = active;
                            push_ui_state(
                                &params.ui_state_tx,
                                phase,
                                active_epoch,
                                total_tiers,
                                &current_profile,
                                current_rx_fps,
                                current_render_fps,
                                0,
                                input_uipi_blocked,
                                compat_mode,
                                privacy_screen_active,
                                status_notice.clone(),
                                last_error.clone(),
                            );
                        }
                        Ok(ControlMessage::PrivacyScreenState { active, reason }) => {
                            privacy_screen_active = active;
                            status_notice = reason;
                            push_ui_state(
                                &params.ui_state_tx,
                                phase,
                                active_epoch,
                                total_tiers,
                                &current_profile,
                                current_rx_fps,
                                current_render_fps,
                                0,
                                input_uipi_blocked,
                                compat_mode,
                                privacy_screen_active,
                                status_notice.clone(),
                                last_error.clone(),
                            );
                        }
                        Ok(ControlMessage::SasResult { ok, reason }) => {
                            status_notice = if ok {
                                None
                            } else {
                                Some(reason.unwrap_or_else(|| {
                                    "发送 Ctrl+Alt+Del 失败：需要被控端运行系统服务".to_string()
                                }))
                            };
                            push_ui_state(
                                &params.ui_state_tx,
                                phase,
                                active_epoch,
                                total_tiers,
                                &current_profile,
                                current_rx_fps,
                                current_render_fps,
                                0,
                                input_uipi_blocked,
                                compat_mode,
                                privacy_screen_active,
                                status_notice.clone(),
                                last_error.clone(),
                            );
                        }
                        Ok(ControlMessage::Input(InputEvent::PointerModeChanged { relative })) => {
                            if relative {
                                (params.cursor_sink)(CursorShapeUpdate {
                                    shape_hash: 0,
                                    width: 0,
                                    height: 0,
                                    hotspot_x: 0,
                                    hotspot_y: 0,
                                    visible: false,
                                    rgba32: Vec::new(),
                                    system_cursor: None,
                                    host_dpi_scale_pct: current_profile.host_dpi_scale_pct,
                                });
                            }
                        }
                        Ok(ControlMessage::CursorShape(shape)) => (params.cursor_sink)(shape),
                        Ok(ControlMessage::ClipboardUpdate { payload, .. }) => {
                            clip_sink.apply_in_background(payload);
                        }
                        Ok(ControlMessage::UdpPunchOffer { candidates, .. }) => {
                            let targets: Vec<SocketAddr> = candidates
                                .into_iter()
                                .filter_map(|s| s.parse::<SocketAddr>().ok())
                                .filter(|a| {
                                    !a.ip().is_loopback()
                                        && !a.ip().is_unspecified()
                                        && a.port() != 0
                                        && *a != media.fallback_addr()
                                })
                                .collect();
                            if !targets.is_empty() && !media.is_using_direct_upgrade() {
                                let media_punch = media.clone();
                                let ep = active_epoch;
                                punch_tasks.push(tokio::spawn(async move {
                                    let start = Instant::now();
                                    while start.elapsed() < Duration::from_millis(5000)
                                        && !media_punch.is_using_direct_upgrade()
                                    {
                                        let ts = (start.elapsed().as_micros() & 0xffff_ffff) as u32;
                                        let hello = encode_media_hello(ep, ts);
                                        for &dst in &targets {
                                            let _ = media_punch.send_datagram_to(dst, &hello).await;
                                        }
                                        tokio::time::sleep(Duration::from_millis(50)).await;
                                    }
                                }));
                            }
                        }
                        Ok(ControlMessage::Telemetry(mut t)) => {
                            let sample = (shared_rtt_us.load(Ordering::Relaxed) as f32) / 1000.0;
                            if let Ok(mut hud) = params.hud_stats.lock() {
                                t.rtt_ms = smooth_rtt_ms(hud.stats.rtt_ms, sample);
                                t.decode_p50_us = hud.local_decode_us;
                                t.render_p50_us = hud.local_render_us;
                                t.loss_rate_pct = hud.stats.loss_rate_pct;
                                t.fec_recovery_pct = hud.stats.fec_recovery_pct;
                                hud.route = Some(active_route);
                                hud.stats = t;
                            }
                        }
                        Ok(other) => {
                            let _ = client_clip_tree_rx.handle_message(other).await;
                        }
                        Err(err) => {
                            warn!("client mTLS-TCP ctrl read closed: {err:#}");
                            break;
                        }
                    }
                }
                _ = nack_tick.tick() => {
                    if matches!(phase, StreamPhase::ProbingFirstFrame | StreamPhase::Streaming) {
                        let now = Instant::now();
                        let rtt_us = shared_rtt_us.load(Ordering::Relaxed);
                        let rtt = Duration::from_micros(u64::from(rtt_us));
                        let min_age = (rtt / 2).clamp(Duration::from_millis(6), Duration::from_millis(20));
                        let missing_ranges = reassembler.incomplete_block_ranges(min_age, now, 4);
                        if !missing_ranges.is_empty() {
                            for (fid, block_idx, base_shard_idx, bitmap) in missing_ranges {
                                if let Some(action) = recovery.on_incomplete_block_range(
                                    active_epoch,
                                    fid,
                                    block_idx,
                                    base_shard_idx,
                                    bitmap,
                                    reassembler.last_emitted_frame_id(),
                                    rtt,
                                    now,
                                ) {
                                    match action {
                                        RecoveryAction::SendNackBlock {
                                            session_epoch,
                                            frame_id,
                                            block_idx,
                                            base_shard_idx,
                                            missing_bitmap,
                                        } => {
                                            diag_nack_sent = diag_nack_sent.saturating_add(1);
                                            let fast = encode_fast_nack_datagram(FastNackDatagram {
                                                session_epoch,
                                                frame_id,
                                                block_idx,
                                                base_shard_idx,
                                                missing_bitmap,
                                            });
                                            let _ = media.try_send_datagram(&fast);
                                        }
                                        RecoveryAction::RequestKeyFrame {
                                            session_epoch,
                                            last_good_frame_id,
                                        } => {
                                            if can_send_pli(last_pli_sent_at, rtt, now) {
                                                last_pli_sent_at = Some(now);
                                                diag_pli_sent = diag_pli_sent.saturating_add(1);
                                                let _ = media.try_send_datagram(
                                                    &encode_fast_pli_datagram(FastPliDatagram {
                                                        session_epoch,
                                                        last_good_frame_id,
                                                    }),
                                                );
                                                let _ = ctrl_out_tx.send(ControlMessage::RequestKeyFrame {
                                                    session_epoch,
                                                    last_good_frame_id,
                                                });
                                            }
                                            break;
                                        }
                                    }
                                }
                            }
                        } else if reassembler.last_emitted_frame_id().is_none()
                            && now.duration_since(epoch_started_at) >= Duration::from_millis(300)
                        {
                            if let Some(RecoveryAction::RequestKeyFrame {
                                session_epoch,
                                last_good_frame_id,
                            }) = recovery.on_incomplete_block_range(
                                active_epoch,
                                1,
                                0,
                                0,
                                0,
                                None,
                                rtt,
                                now,
                            ) {
                                if can_send_pli(last_pli_sent_at, rtt, now) {
                                    last_pli_sent_at = Some(now);
                                    let _ = media.try_send_datagram(&encode_fast_pli_datagram(
                                        FastPliDatagram {
                                            session_epoch,
                                            last_good_frame_id,
                                        },
                                    ));
                                    let _ = ctrl_out_tx.send(ControlMessage::RequestKeyFrame {
                                        session_epoch,
                                        last_good_frame_id,
                                    });
                                }
                            }
                        }
                    }
                }
                _ = recovery_tick.tick() => {
                    let now = Instant::now();
                    let rtt_us = shared_rtt_us.load(Ordering::Relaxed);

                    if ctrl_out_tx.is_closed() {
                        warn!(target: LOG_SESSION, "client mTLS-TCP writer exited; marking link lost");
                        break;
                    }

                    if now.duration_since(last_ctrl_ping_at) >= params.heartbeat_interval {
                        last_ctrl_ping_at = now;
                        let nonce = ctrl_ping_nonce;
                        ctrl_ping_nonce = ctrl_ping_nonce.wrapping_add(1).max(1);
                        let sent_at_ms = started_at.elapsed().as_millis() as i64;
                        if ctrl_out_tx
                            .send(ControlMessage::Ping { nonce, sent_at_ms })
                            .is_err()
                        {
                            warn!(target: LOG_SESSION, "client heartbeat Ping send failed");
                            break;
                        }
                    }

                    if phase != StreamPhase::Error {
                        let any_silence = now.saturating_duration_since(last_peer_activity);
                        let ctrl_silence = now.saturating_duration_since(last_ctrl_rx_at);
                        let heartbeat_timed_out = any_silence >= params.heartbeat_timeout
                            || (phase == StreamPhase::Streaming
                                && ctrl_silence >= params.heartbeat_timeout);
                        if heartbeat_timed_out {
                            warn!(
                                target: LOG_SESSION,
                                "client heartbeat timed out (any_silence={:.1}s ctrl_silence={:.1}s); marking connection lost",
                                any_silence.as_secs_f32(),
                                ctrl_silence.as_secs_f32()
                            );
                            network_lost_msg = Some("网络心跳超时");
                            break;
                        }
                        let unstable_threshold =
                            CLIENT_NETWORK_UNSTABLE_THRESHOLD.min(params.heartbeat_timeout / 2);
                        if phase == StreamPhase::Streaming
                            && any_silence >= unstable_threshold
                            && !network_unstable_active
                        {
                            network_unstable_active = true;
                            status_notice = Some("网络不稳定".to_string());
                            if now.duration_since(last_ctrl_ping_at) >= Duration::from_secs(2) {
                                last_ctrl_ping_at = now;
                                let nonce = ctrl_ping_nonce;
                                ctrl_ping_nonce = ctrl_ping_nonce.wrapping_add(1).max(1);
                                let sent_at_ms = started_at.elapsed().as_millis() as i64;
                                let _ = ctrl_out_tx
                                    .send(ControlMessage::Ping { nonce, sent_at_ms });
                            }
                        }
                    }

                    if media.is_using_direct_upgrade() {
                        let rx_stalled =
                            now.saturating_duration_since(last_direct_rx_at) >= Duration::from_millis(1500);
                        let pong_stalled = direct_upgraded_at.is_some_and(|up| {
                            now.saturating_duration_since(up) >= Duration::from_millis(2500)
                        }) && last_pong_at.is_none_or(|pong| {
                            now.saturating_duration_since(pong) >= Duration::from_millis(2500)
                        });
                        if rx_stalled || pong_stalled {
                            warn!(
                                "direct UDP P2P path stalled ({}); reverting to EasyTier fallback",
                                if rx_stalled {
                                    "no inbound packets for 1500ms"
                                } else {
                                    "no MediaPong replies for 2500ms"
                                }
                            );
                            media.revert_to_fallback();
                            direct_upgraded_at = None;
                            last_pong_at = None;
                            // Clear stale RTT so the first Pong on fallback snaps immediately.
                            shared_rtt_us.store(0, Ordering::Relaxed);
                            active_route = params.route;
                            if let Ok(mut hud) = params.hud_stats.lock() {
                                hud.route = Some(active_route);
                            }
                            let ts = (started_at.elapsed().as_micros() & 0xffff_ffff) as u32;
                            let _ = media.try_send_datagram(&encode_media_hello(active_epoch, ts));
                        }
                    }

                    if now.duration_since(last_ping_at) >= Duration::from_millis(250) {
                        last_ping_at = now;
                        let ping_ts = (started_at.elapsed().as_micros() & 0xffff_ffff) as u32;
                        let ping = encode_media_ping(active_epoch, 0, ping_ts);
                        let _ = media.try_send_datagram(&ping);
                    }

                    if fps_window_start.elapsed() >= Duration::from_secs(1) {
                        let secs = fps_window_start.elapsed().as_secs_f64().max(0.1);
                        current_rx_fps = (f64::from(rx_window_frames) / secs).round() as u16;
                        current_render_fps = (f64::from(render_window_frames) / secs).round() as u16;
                        rx_window_frames = 0;
                        render_window_frames = 0;
                        fps_window_start = now;
                    }

                    let age_ms = if has_rendered_in_epoch {
                        now.saturating_duration_since(last_frame_at).as_millis() as u64
                    } else {
                        now.saturating_duration_since(epoch_started_at).as_millis() as u64
                    };
                    push_ui_state(
                        &params.ui_state_tx,
                        phase,
                        active_epoch,
                        total_tiers,
                        &current_profile,
                        current_rx_fps,
                        current_render_fps,
                        age_ms,
                        input_uipi_blocked,
                        compat_mode,
                        privacy_screen_active,
                        status_notice.clone(),
                        last_error.clone(),
                    );

                    if last_client_diag_log.elapsed() >= Duration::from_secs(2)
                        && matches!(phase, StreamPhase::Streaming | StreamPhase::ProbingFirstFrame)
                    {
                        last_client_diag_log = now;
                        let (dec_ms, ren_ms, rtt_ms, hud_loss_pct, hud_fec_pct) = params
                            .hud_stats
                            .lock()
                            .map(|h| {
                                (
                                    h.local_decode_us as f32 / 1000.0,
                                    h.local_render_us as f32 / 1000.0,
                                    h.stats.rtt_ms,
                                    h.stats.loss_rate_pct,
                                    h.stats.fec_recovery_pct,
                                )
                            })
                            .unwrap_or((0.0, 0.0, (rtt_us as f32) / 1000.0, 0.0, 0.0));
                        let reported_loss_pct = diag_peak_loss_pct.max(hud_loss_pct);
                        let reported_fec_pct = diag_peak_fec_pct.max(hud_fec_pct);
                        info!(
                            target: LOG_DISPLAY,
                            "client pipeline stats (2s): epoch={} rx={} ren={} nack={} pli={} max_gap={}ms | dec={:.1}ms ren={:.1}ms rtt={:.1}ms loss={:.2}% fec={:.1}% rx_fps={} ren_fps={}",
                            active_epoch,
                            diag_rx_frames,
                            diag_ren_frames,
                            diag_nack_sent,
                            diag_pli_sent,
                            diag_max_gap_ms,
                            dec_ms,
                            ren_ms,
                            rtt_ms,
                            reported_loss_pct,
                            reported_fec_pct,
                            current_rx_fps,
                            current_render_fps
                        );
                        diag_rx_frames = 0;
                        diag_ren_frames = 0;
                        diag_nack_sent = 0;
                        diag_pli_sent = 0;
                        diag_max_gap_ms = 0;
                        diag_peak_loss_pct = 0.0;
                        diag_peak_fec_pct = 0.0;
                    }

                    if now.duration_since(last_feedback_at) >= Duration::from_millis(200) {
                        last_feedback_at = now;
                        let st = reassembler.take_window_stats();
                        diag_peak_loss_pct = diag_peak_loss_pct.max(st.loss_rate_pct);
                        diag_peak_fec_pct = diag_peak_fec_pct.max(st.fec_recovery_pct);
                        let sample_ms = (rtt_us as f32) / 1000.0;
                        if let Ok(mut hud) = params.hud_stats.lock() {
                            hud.stats.loss_rate_pct = st.loss_rate_pct;
                            hud.stats.fec_recovery_pct = st.fec_recovery_pct;
                            if sample_ms > 0.0 {
                                hud.stats.rtt_ms = smooth_rtt_ms(hud.stats.rtt_ms, sample_ms);
                            }
                        }
                        let twcc = encode_twcc_feedback_datagram(TwccFeedbackDatagram {
                            session_epoch: active_epoch,
                            loss_rate_bps: (st.loss_rate_pct * 100.0).round().clamp(0.0, 10_000.0)
                                as u16,
                            fec_recovery_bps: (st.fec_recovery_pct * 100.0)
                                .round()
                                .clamp(0.0, 10_000.0)
                                as u16,
                            delay_gradient_us: st.delay_gradient_us.round() as i32,
                            delivered_kbps: st.delivered_kbps,
                            highest_transport_seq: st.highest_transport_seq,
                            rtt_us,
                        });
                        let _ = media.try_send_datagram(&twcc);
                        if ctrl_out_tx
                            .send(ControlMessage::ReceiverFeedback {
                                loss_rate_pct: st.loss_rate_pct,
                                fec_recovery_pct: st.fec_recovery_pct,
                                delay_gradient_us: st.delay_gradient_us.round() as i32,
                                delivered_kbps: st.delivered_kbps,
                            })
                            .is_err()
                        {
                            warn!(target: LOG_SESSION, "client failed to queue ReceiverFeedback");
                            break;
                        }
                    }
                }
            }
        }
        if StreamExitReason::from_u8(params.exit_reason.load(Ordering::Relaxed))
            == StreamExitReason::Running
        {
            mark_client_network_lost(
                &params.exit_reason,
                &params.ui_state_tx,
                active_epoch,
                total_tiers,
                &current_profile,
                current_rx_fps,
                current_render_fps,
                epoch_started_at.elapsed().as_millis() as u64,
                input_uipi_blocked,
                compat_mode,
                privacy_screen_active,
                network_lost_msg.unwrap_or("网络连接已断开"),
            );
        }
        drop(ctrl_out_tx);
        let _ = tokio::time::timeout(Duration::from_millis(50), ctrl_write_task).await;
        client_clip_bridge_task.abort();
        let _ = decode_tx.send(ClientDecodeCmd::Destroy);
        drop(decode_tx);
        let _ = decode_thread.join();
        udp_recv_task.abort();
        ctrl_recv_task.abort();
        for task in punch_tasks {
            task.abort();
        }
        params.ended.store(true, Ordering::Relaxed);
        info!(
            "client media pipeline exited: session_id={} reason={:?}",
            params.session_id,
            StreamExitReason::from_u8(params.exit_reason.load(Ordering::Relaxed))
        );
    })
}

const PLI_STORM_WINDOW: Duration = Duration::from_secs(2);
const PLI_DEDUP_WINDOW: Duration = Duration::from_millis(150);

/// Record an incoming PLI into the 2 s storm window while deduplicating paired TCP
/// (`RequestKeyFrame`) and UDP (`FastPli`) deliveries of the same client request.
fn record_pli_request(window: &mut VecDeque<Instant>, now: Instant) -> bool {
    while window
        .front()
        .is_some_and(|t| now.saturating_duration_since(*t) > PLI_STORM_WINDOW)
    {
        window.pop_front();
    }
    if window
        .back()
        .is_some_and(|prev| now.saturating_duration_since(*prev) < PLI_DEDUP_WINDOW)
    {
        return false;
    }
    window.push_back(now);
    true
}

fn can_send_pli(last_sent: Option<Instant>, rtt: Duration, now: Instant) -> bool {
    let cooldown = Duration::from_millis(450)
        .max(rtt.saturating_mul(2))
        .min(Duration::from_millis(900));
    last_sent.is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown)
}

fn percentile_u32(samples: &mut [u32], pct: usize) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() - 1) * pct.min(100)) / 100;
    samples[idx]
}

/// Match an encoded packet's `pts_us` back to its submission timestamp so frames silently dropped
/// inside async hardware encoders (VideoToolbox / AMF / QSV) do not shift FIFO latency readings.
fn match_encode_submit_time(
    queue: &mut VecDeque<(u64, Instant)>,
    pkt_pts_us: u64,
    fallback: Instant,
) -> Instant {
    if let Some(pos) = queue.iter().position(|(pts, _)| *pts == pkt_pts_us) {
        for _ in 0..pos {
            queue.pop_front();
        }
        return queue.pop_front().map(|(_, t)| t).unwrap_or(fallback);
    }
    let now = Instant::now();
    while queue
        .front()
        .is_some_and(|(pts, t)| {
            now.saturating_duration_since(*t) > Duration::from_millis(500) || *pts < pkt_pts_us
        })
    {
        queue.pop_front();
    }
    if queue.front().is_some_and(|(pts, _)| *pts == pkt_pts_us) {
        queue.pop_front().map(|(_, t)| t).unwrap_or(fallback)
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use fluxdesk_proto::{DeviceIdentity, MediaCapabilities, RuntimeVersions};
    use tokio::sync::watch;

    use super::*;
    use crate::mux::{
        ClientMediaChannel, ControlServer, ControlSession, HostMediaChannel, HostMediaSender,
        MediaUdpServer, connect_control_session,
    };

    struct TestTransportRig {
        _srv: ControlServer,
        _media_srv: MediaUdpServer,
        _host_media: HostMediaChannel,
        host_media_tx: HostMediaSender,
        host_sess: ControlSession,
        client_sess: ControlSession,
        client_media: ClientMediaChannel,
    }

    fn dummy_caps(id: &str) -> NodeCapabilities {
        NodeCapabilities {
            device_id: id.to_string(),
            hostname: "fsm-test".to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            service_port: 0,
            host_enabled: true,
            virtual_display_supported: false,
            displays: Vec::new(),
            media: MediaCapabilities::default(),
            lan_addrs: vec!["127.0.0.1".to_string()],
            versions: RuntimeVersions::default(),
        }
    }

    fn tier_profile(
        tier_index: usize,
        codec: VideoCodec,
        host_backend: MediaBackend,
        client_backend: MediaBackend,
    ) -> StreamProfile {
        StreamProfile {
            tier_index,
            codec,
            host_backend,
            client_backend,
            capture_width: 1920,
            capture_height: 1080,
            encode_width: 1920,
            encode_height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            hdr: false,
            yuv444: false,
            host_dpi_scale_pct: 100,
            audio_opus_frame_ms: 0,
            mtu: 1452,
        }
    }

    async fn setup_quic_rig() -> TestTransportRig {
        let host_id = DeviceIdentity::generate();
        let client_id = DeviceIdentity::generate();
        let host_caps = dummy_caps(host_id.device_id());
        let client_caps = dummy_caps(client_id.device_id());
        let (tx, rx) = oneshot::channel::<ControlSession>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let media_srv = MediaUdpServer::start(0).await.expect("start MediaUdpServer");
        let srv = ControlServer::start(
            &host_id,
            "fsm-host",
            0,
            "fsm-net".to_string(),
            "fsm-secret".to_string(),
            Arc::new(move || host_caps.clone()),
            Arc::new(move |sess| {
                if let Some(ch) = tx.lock().unwrap().take() {
                    let _ = ch.send(sess);
                }
            }),
        )
        .await
        .expect("start ControlServer");
        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());
        let client_sess = connect_control_session(
            &client_id,
            Some(host_id.device_id().to_string()),
            addr,
            false,
            client_caps,
            "fsm-net",
            "fsm-secret",
        )
        .await
        .expect("connect client session");
        let host_sess = rx.await.expect("accept host session");

        let token = 0x55AA_1234_5678_9000u64;
        let key = [0x66u8; 32];
        let host_media = media_srv.register_session(token, key).unwrap();
        let host_media_tx = host_media.sender();
        let client_media = ClientMediaChannel::connect(
            SocketAddr::new("127.0.0.1".parse().unwrap(), media_srv.listen_addr().port()),
            token,
            key,
        )
        .await
        .unwrap();
        client_media.handshake(Duration::from_secs(2)).await.unwrap();

        TestTransportRig {
            _srv: srv,
            _media_srv: media_srv,
            _host_media: host_media,
            host_media_tx,
            host_sess,
            client_sess,
            client_media,
        }
    }

    fn send_video_idr_datagrams(pkt: &mut MediaPacketizer, tx: &HostMediaSender, pts_us: u32) {
        let (_fid, shards) = pkt
            .packetize_video_frame(
                &[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA],
                true,
                pts_us,
                0.0,
                false,
            )
            .expect("packetize test frame");
        for dg in shards {
            tx.try_send_datagram(&dg).expect("send video datagram");
        }
    }

    enum MockDecBehavior {
        OkFrame,
        FailDecode(String),
    }

    struct MockDecoder {
        id: usize,
        backend: MediaBackend,
        codec: VideoCodec,
        behavior: MockDecBehavior,
        lifecycle: Arc<Mutex<Vec<String>>>,
    }

    impl VideoDecoder for MockDecoder {
        fn backend(&self) -> MediaBackend {
            self.backend
        }

        fn codec(&self) -> VideoCodec {
            self.codec
        }

        fn decode(
            &mut self,
            _data: &[u8],
            pts_us: u64,
        ) -> std::result::Result<Option<DecodedVideoFrame>, MediaError> {
            match &self.behavior {
                MockDecBehavior::OkFrame => Ok(Some(DecodedVideoFrame::CpuNv12 {
                    y_plane: vec![128; 16],
                    uv_plane: vec![128; 8],
                    y_stride: 4,
                    uv_stride: 4,
                    width: 4,
                    height: 4,
                    pts_us,
                    is_full_range: true,
                })),
                MockDecBehavior::FailDecode(msg) => Err(MediaError::RuntimeFailed {
                    backend: self.backend,
                    detail: msg.clone(),
                }),
            }
        }

        fn flush(&mut self) {}
    }

    impl Drop for MockDecoder {
        fn drop(&mut self) {
            self.lifecycle.lock().unwrap().push(format!("drop:{}", self.id));
        }
    }

    async fn wait_for_phase(
        rx: &mut watch::Receiver<StreamUiState>,
        target: StreamPhase,
    ) -> StreamUiState {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let st = rx.borrow().clone();
                if st.phase == target {
                    return st;
                }
                rx.changed().await.expect("ui_state watch closed");
            }
        })
        .await
        .expect("timed out waiting for target StreamPhase")
    }

    #[tokio::test]
    async fn fsm_decoder_init_failure_triggers_fallback_and_recovers() {
        let mut rig = setup_quic_rig().await;
        let tier0 = tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
        let tier1 = tier_profile(1, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
        let lifecycle = Arc::new(Mutex::new(Vec::new()));
        let lifecycle_dec = Arc::clone(&lifecycle);

        let factory: DecoderFactory = Arc::new(move |cfg| {
            if cfg.backend == MediaBackend::FfmpegD3d11va {
                Err(MediaError::InitFailed {
                    backend: cfg.backend,
                    detail: "simulated d3d11va init error".to_string(),
                })
            } else {
                lifecycle_dec.lock().unwrap().push("create:1".to_string());
                Ok(Box::new(MockDecoder {
                    id: 1,
                    backend: cfg.backend,
                    codec: cfg.codec,
                    behavior: MockDecBehavior::OkFrame,
                    lifecycle: Arc::clone(&lifecycle_dec),
                }))
            }
        });

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let (ui_tx, mut ui_rx) =
            watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 4, &tier0));

        let mut params = ClientPipelineParams::new(
            tier0,
            1,
            4,
            RouteKind::LanDirect,
            "fsm-init-fail".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&ended),
            Arc::clone(&preempted),
            ui_tx,
        );
        params.decoder_factory = factory;

        let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);

        let msg = rig.host_sess.recv_control().await.expect("recv FallbackRequest");
        assert!(matches!(
            msg,
            ControlMessage::FallbackRequest {
                session_epoch: 1,
                failed_tier: 0,
                reason: FallbackReason::DecoderInitFailed(_),
            }
        ));

        rig.host_sess
            .send_control(&ControlMessage::HostSelectProfile {
                session_epoch: 2,
                profile: tier1,
            })
            .await
            .unwrap();
        let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt2.set_session_epoch(2);
        wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;
        send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 100);

        let streaming = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(streaming.session_epoch, 2);
        assert_eq!(streaming.tier_index, 1);

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-init-fail".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn fsm_first_frame_timeout_triggers_fallback_and_sync_drop() {
        assert_eq!(DEFAULT_FIRST_FRAME_TIMEOUT, Duration::from_secs(3));
        let mut rig = setup_quic_rig().await;
        let tier0 = tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
        let tier1 = tier_profile(1, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
        let lifecycle = Arc::new(Mutex::new(Vec::new()));
        let lifecycle_dec = Arc::clone(&lifecycle);

        let factory: DecoderFactory = Arc::new(move |cfg| {
            let id = if cfg.backend == MediaBackend::FfmpegD3d11va { 0 } else { 1 };
            lifecycle_dec.lock().unwrap().push(format!("create:{id}"));
            Ok(Box::new(MockDecoder {
                id,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::clone(&lifecycle_dec),
            }))
        });

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) =
            watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 4, &tier0));

        let mut params = ClientPipelineParams::new(
            tier0,
            1,
            4,
            RouteKind::LanDirect,
            "fsm-ff-timeout".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            ui_tx,
        );
        params.decoder_factory = factory;
        params.first_frame_timeout = Duration::from_millis(120);

        let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);

        // Expect RequestKeyFrame first, then FirstFrameTimeout FallbackRequest without sending frames.
        let mut got_timeout = false;
        for _ in 0..4 {
            match rig.host_sess.recv_control().await.expect("recv host ctrl") {
                ControlMessage::FallbackRequest {
                    session_epoch: 1,
                    failed_tier: 0,
                    reason: FallbackReason::FirstFrameTimeout,
                } => {
                    got_timeout = true;
                    break;
                }
                ControlMessage::RequestKeyFrame { .. } => continue,
                other => panic!("unexpected ctrl msg: {other:?}"),
            }
        }
        assert!(got_timeout, "expected FirstFrameTimeout FallbackRequest");

        rig.host_sess
            .send_control(&ControlMessage::HostSelectProfile {
                session_epoch: 2,
                profile: tier1,
            })
            .await
            .unwrap();
        wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;
        assert_eq!(*lifecycle.lock().unwrap(), vec!["create:0", "drop:0", "create:1"]);

        let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt2.set_session_epoch(2);
        send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 200);
        let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st.session_epoch, 2);

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-ff-timeout".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn fsm_five_consecutive_decode_errors_trigger_fallback() {
        let mut rig = setup_quic_rig().await;
        let tier0 = tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
        let tier1 = tier_profile(1, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
        let lifecycle = Arc::new(Mutex::new(Vec::new()));
        let lifecycle_dec = Arc::clone(&lifecycle);

        let factory: DecoderFactory = Arc::new(move |cfg| {
            let (id, behavior) = if cfg.backend == MediaBackend::FfmpegD3d11va {
                (0, MockDecBehavior::FailDecode("corrupt slice".to_string()))
            } else {
                (1, MockDecBehavior::OkFrame)
            };
            Ok(Box::new(MockDecoder {
                id,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior,
                lifecycle: Arc::clone(&lifecycle_dec),
            }))
        });

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) =
            watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 4, &tier0));

        let mut params = ClientPipelineParams::new(
            tier0,
            1,
            4,
            RouteKind::LanDirect,
            "fsm-dec-err".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            ui_tx,
        );
        params.decoder_factory = factory;

        let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);
        wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;

        let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt1.set_session_epoch(1);
        for i in 1..=5u32 {
            send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, i * 10);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let mut got_fallback = false;
        for _ in 0..8 {
            match rig.host_sess.recv_control().await.expect("recv ctrl") {
                ControlMessage::FallbackRequest {
                    session_epoch: 1,
                    failed_tier: 0,
                    reason: FallbackReason::ConsecutiveDecodeErrors { count: 5, .. },
                } => {
                    got_fallback = true;
                    break;
                }
                ControlMessage::RequestKeyFrame { .. } => continue,
                other => panic!("unexpected ctrl msg: {other:?}"),
            }
        }
        assert!(got_fallback, "expected 5-error ConsecutiveDecodeErrors FallbackRequest");

        rig.host_sess
            .send_control(&ControlMessage::HostSelectProfile {
                session_epoch: 2,
                profile: tier1,
            })
            .await
            .unwrap();
        wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;
        let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt2.set_session_epoch(2);
        send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 500);
        let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st.session_epoch, 2);

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-dec-err".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn fsm_five_consecutive_render_errors_trigger_fallback_and_stale_epoch_dropped() {
        let mut rig = setup_quic_rig().await;
        let tier0 = tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
        let tier1 = tier_profile(1, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
        let lifecycle = Arc::new(Mutex::new(Vec::new()));
        let lifecycle_dec = Arc::clone(&lifecycle);

        let factory: DecoderFactory = Arc::new(move |cfg| {
            Ok(Box::new(MockDecoder {
                id: if cfg.backend == MediaBackend::FfmpegD3d11va { 0 } else { 1 },
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::clone(&lifecycle_dec),
            }))
        });

        let allow_render = Arc::new(AtomicBool::new(false));
        let allow_render_sink = Arc::clone(&allow_render);
        let rendered_pts = Arc::new(Mutex::new(Vec::new()));
        let rendered_pts_sink = Arc::clone(&rendered_pts);

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) =
            watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 4, &tier0));

        let mut params = ClientPipelineParams::new(
            tier0,
            1,
            4,
            RouteKind::LanDirect,
            "fsm-ren-err".to_string(),
            Arc::new(move |frame| {
                if allow_render_sink.load(Ordering::Relaxed) {
                    let pts = match frame {
                        DecodedVideoFrame::CpuNv12 { pts_us, .. }
                    | DecodedVideoFrame::CpuYuv444 { pts_us, .. } => pts_us,
                        #[cfg(target_os = "macos")]
                        DecodedVideoFrame::CvPixelBuffer { pts_us, .. } => pts_us,
                        #[cfg(target_os = "windows")]
                        DecodedVideoFrame::D3D11(f) => f.pts_us,
                    };
                    rendered_pts_sink.lock().unwrap().push(pts);
                    Ok(())
                } else {
                    anyhow::bail!("simulated render surface failure")
                }
            }),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            ui_tx,
        );
        params.decoder_factory = factory;

        let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);
        wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;

        let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt1.set_session_epoch(1);
        for i in 1..=5u32 {
            send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, i * 10);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_ne!(ui_rx.borrow().phase, StreamPhase::Streaming);

        let mut got_fallback = false;
        for _ in 0..8 {
            match rig.host_sess.recv_control().await.expect("recv ctrl") {
                ControlMessage::FallbackRequest {
                    session_epoch: 1,
                    failed_tier: 0,
                    reason: FallbackReason::ConsecutiveRenderErrors { count: 5, .. },
                } => {
                    got_fallback = true;
                    break;
                }
                ControlMessage::RequestKeyFrame { .. } => continue,
                other => panic!("unexpected ctrl msg: {other:?}"),
            }
        }
        assert!(got_fallback, "expected ConsecutiveRenderErrors FallbackRequest");

        allow_render.store(true, Ordering::Relaxed);
        rig.host_sess
            .send_control(&ControlMessage::HostSelectProfile {
                session_epoch: 2,
                profile: tier1,
            })
            .await
            .unwrap();
        wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;

        // Send stale epoch=1 datagrams after upgrading to epoch=2: must be dropped cleanly.
        send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, 101);
        send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, 102);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(rendered_pts.lock().unwrap().is_empty());

        // Now send genuine epoch=2 IDR frame.
        let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt2.set_session_epoch(2);
        send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 200);
        let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st.session_epoch, 2);
        assert_eq!(*rendered_pts.lock().unwrap(), vec![200]);

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-ren-err".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn fsm_tier_exhaustion_enters_error_state() {
        let mut rig = setup_quic_rig().await;
        let tier_last =
            tier_profile(3, VideoCodec::Vp9, MediaBackend::FfmpegVpx, MediaBackend::FfmpegSw);

        let factory: DecoderFactory = Arc::new(|cfg| {
            Err(MediaError::InitFailed {
                backend: cfg.backend,
                detail: "simulated tier4 decode init failure".to_string(),
            })
        });

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let (ui_tx, mut ui_rx) = watch::channel(StreamUiState::initial(
            StreamPhase::Negotiating,
            4,
            4,
            &tier_last,
        ));

        let mut params = ClientPipelineParams::new(
            tier_last,
            4,
            4,
            RouteKind::LanDirect,
            "fsm-exhaust".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&ended),
            Arc::new(AtomicBool::new(false)),
            ui_tx,
        );
        params.decoder_factory = factory;

        let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);

        let msg = rig.host_sess.recv_control().await.expect("recv FallbackRequest");
        assert!(matches!(
            msg,
            ControlMessage::FallbackRequest {
                session_epoch: 4,
                failed_tier: 3,
                reason: FallbackReason::DecoderInitFailed(_),
            }
        ));

        rig.host_sess
            .send_control(&ControlMessage::StreamFailed {
                session_id: "fsm-exhaust".to_string(),
                reason: "all 4 negotiated tiers exhausted".to_string(),
            })
            .await
            .unwrap();

        let err_state = wait_for_phase(&mut ui_rx, StreamPhase::Error).await;
        assert_eq!(
            err_state.last_error.as_deref(),
            Some("all 4 negotiated tiers exhausted")
        );
        assert!(
            !ended.load(Ordering::Relaxed),
            "pipeline should remain in Error state for diagnostic UI instead of exiting silently"
        );

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-exhaust".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn fsm_manual_switch_compat_mode_transitions_and_recovers() {
        let mut rig = setup_quic_rig().await;
        let hw_tier =
            tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
        let mut compat_tier =
            tier_profile(0, VideoCodec::H264, MediaBackend::FfmpegOpenH264, MediaBackend::FfmpegSw);
        compat_tier.encode_width = 1920;
        compat_tier.encode_height = 1080;
        compat_tier.fps = 60;

        let lifecycle = Arc::new(Mutex::new(Vec::new()));
        let lifecycle_dec = Arc::clone(&lifecycle);
        let next_id = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let next_id_dec = Arc::clone(&next_id);

        let factory: DecoderFactory = Arc::new(move |cfg| {
            let id = next_id_dec.fetch_add(1, Ordering::Relaxed);
            lifecycle_dec.lock().unwrap().push(format!("create:{id}:{:?}", cfg.backend));
            Ok(Box::new(MockDecoder {
                id,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::clone(&lifecycle_dec),
            }))
        });

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let rendered_pts = Arc::new(Mutex::new(Vec::new()));
        let rendered_pts_sink = Arc::clone(&rendered_pts);
        let (ui_tx, mut ui_rx) = watch::channel(StreamUiState::initial(
            StreamPhase::Negotiating,
            1,
            2,
            &hw_tier,
        ));

        let mut params = ClientPipelineParams::new(
            hw_tier.clone(),
            1,
            2,
            RouteKind::LanDirect,
            "fsm-compat".to_string(),
            Arc::new(move |frame| {
                let pts = match frame {
                    DecodedVideoFrame::CpuNv12 { pts_us, .. }
                    | DecodedVideoFrame::CpuYuv444 { pts_us, .. } => pts_us,
                    #[cfg(target_os = "macos")]
                    DecodedVideoFrame::CvPixelBuffer { pts_us, .. } => pts_us,
                    #[cfg(target_os = "windows")]
                    DecodedVideoFrame::D3D11(f) => f.pts_us,
                };
                rendered_pts_sink.lock().unwrap().push(pts);
                Ok(())
            }),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            ui_tx,
        );
        params.decoder_factory = factory;

        let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);

        // Drain initial epoch=1 keyframe request, render initial HW frame.
        let kf1 = rig.host_sess.recv_control().await.expect("recv initial RequestKeyFrame");
        assert!(matches!(kf1, ControlMessage::RequestKeyFrame { session_epoch: 1, .. }));
        let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt1.set_session_epoch(1);
        send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, 100);
        let st1 = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st1.client_backend, MediaBackend::FfmpegD3d11va);

        // Trigger manual SwitchCompatMode(enable=true): client enters Reconfiguring and destroys decoder 1.
        cmd_tx
            .send(ControlMessage::SwitchCompatMode { enable: true })
            .unwrap();
        let sw = rig.host_sess.recv_control().await.expect("recv SwitchCompatMode");
        assert!(matches!(sw, ControlMessage::SwitchCompatMode { enable: true }));
        let reconf = wait_for_phase(&mut ui_rx, StreamPhase::Reconfiguring).await;
        assert_eq!(reconf.session_epoch, 1);

        // Host replies with compat profile on epoch=2 and sends epoch=2 IDR.
        rig.host_sess
            .send_control(&ControlMessage::HostSelectProfile {
                session_epoch: 2,
                profile: compat_tier,
            })
            .await
            .unwrap();
        let kf2 = rig.host_sess.recv_control().await.expect("recv epoch=2 RequestKeyFrame");
        assert!(matches!(kf2, ControlMessage::RequestKeyFrame { session_epoch: 2, .. }));

        let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt2.set_session_epoch(2);
        send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 200);
        let st2 = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st2.session_epoch, 2);
        assert_eq!(st2.codec, VideoCodec::H264);
        assert_eq!(st2.host_backend, MediaBackend::FfmpegOpenH264);
        assert_eq!(st2.client_backend, MediaBackend::FfmpegSw);
        assert_eq!(st2.encode_size, (1920, 1080));
        assert_eq!(st2.fps, 60);

        let events = lifecycle.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                "create:1:FfmpegD3d11va",
                "drop:1",
                "create:2:FfmpegSw",
            ]
        );
        assert_eq!(*rendered_pts.lock().unwrap(), vec![100, 200]);

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-compat".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn fsm_resolution_reconfig_updates_epoch_and_dimensions() {
        let mut rig = setup_quic_rig().await;
        let tier_native =
            tier_profile(0, VideoCodec::Hevc, MediaBackend::FfmpegNvenc, MediaBackend::FfmpegD3d11va);
        let mut tier_720p = tier_native.clone();
        tier_720p.encode_width = 1280;
        tier_720p.encode_height = 720;
        tier_720p.fps = 120;

        let factory: DecoderFactory = Arc::new(|cfg| {
            Ok(Box::new(MockDecoder {
                id: 1,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::new(Mutex::new(Vec::new())),
            }))
        });

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let rendered_pts = Arc::new(Mutex::new(Vec::new()));
        let rendered_pts_sink = Arc::clone(&rendered_pts);
        let (ui_tx, mut ui_rx) = watch::channel(StreamUiState::initial(
            StreamPhase::Negotiating,
            1,
            2,
            &tier_native,
        ));

        let mut params = ClientPipelineParams::new(
            tier_native,
            1,
            2,
            RouteKind::LanDirect,
            "fsm-res".to_string(),
            Arc::new(move |frame| {
                let pts = match frame {
                    DecodedVideoFrame::CpuNv12 { pts_us, .. }
                    | DecodedVideoFrame::CpuYuv444 { pts_us, .. } => pts_us,
                    #[cfg(target_os = "macos")]
                    DecodedVideoFrame::CvPixelBuffer { pts_us, .. } => pts_us,
                    #[cfg(target_os = "windows")]
                    DecodedVideoFrame::D3D11(f) => f.pts_us,
                };
                rendered_pts_sink.lock().unwrap().push(pts);
                Ok(())
            }),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            ui_tx,
        );
        params.decoder_factory = factory;

        let handle = spawn_client_media_pipeline(rig.client_sess, rig.client_media, params, in_rx, cmd_rx, clip_rx);
        let _ = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");

        let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt1.set_session_epoch(1);
        send_video_idr_datagrams(&mut pkt1, &rig.host_media_tx, 10);
        let st1 = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st1.encode_size, (1920, 1080));
        assert_eq!(st1.fps, 60);

        cmd_tx
            .send(ControlMessage::RequestStreamReconfig {
                width: 1280,
                height: 720,
                fps: 120,
                bitrate_kbps: 8000,
            })
            .unwrap();
        let req = rig.host_sess.recv_control().await.expect("recv RequestStreamReconfig");
        assert!(matches!(
            req,
            ControlMessage::RequestStreamReconfig {
                width: 1280,
                height: 720,
                fps: 120,
                bitrate_kbps: 8000,
            }
        ));

        rig.host_sess
            .send_control(&ControlMessage::HostSelectProfile {
                session_epoch: 2,
                profile: tier_720p,
            })
            .await
            .unwrap();
        let kf2 = rig.host_sess.recv_control().await.expect("recv epoch=2 RequestKeyFrame");
        assert!(matches!(kf2, ControlMessage::RequestKeyFrame { session_epoch: 2, .. }));

        let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt2.set_session_epoch(2);
        send_video_idr_datagrams(&mut pkt2, &rig.host_media_tx, 20);
        let st2 = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st2.session_epoch, 2);
        assert_eq!(st2.encode_size, (1280, 720));
        assert_eq!(st2.fps, 120);
        assert_eq!(*rendered_pts.lock().unwrap(), vec![10, 20]);

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-res".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[test]
    fn host_abr_holds_resolution_during_epoch_warmup_and_resets_on_profile_switch() {
        let mut p1080 = tier_profile(
            0,
            VideoCodec::H264,
            MediaBackend::FfmpegOpenH264,
            MediaBackend::FfmpegSw,
        );
        p1080.encode_width = 1920;
        p1080.encode_height = 1080;
        p1080.fps = 30;
        p1080.bitrate_kbps = 10_000;

        let t0 = Instant::now();
        let mut abr = HostAbrState::new(&p1080, RouteKind::EasyTierP2p, t0);

        // Heavy packet loss during first 3.5s (< ABR_EPOCH_WARMUP) must not mutate ABR
        // or churn epochs while waiting for first frame.
        for step in 1..=5 {
            let now = t0 + Duration::from_millis(step * 650);
            assert_eq!(abr.on_feedback(12.0, 10_000, 2_000, false, now), None);
        }

        // Once warmup elapses (>= 4s), bitrate and fps back off while keeping native 1080p crisp
        // (resolution downscale is disabled by default so text stays sharp).
        let mut saw_rate_change = false;
        for step in 0..8 {
            let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 650);
            match abr.on_feedback(12.0, 10_000, 2_000, false, now) {
                Some(HostAbrAction::Rate { .. }) => saw_rate_change = true,
                Some(other) => panic!("unexpected resolution downscale by default: {other:?}"),
                None => {}
            }
        }
        assert!(saw_rate_change);

        // Switching mode / tier resets ABR back to 100% scale and a fresh warmup window.
        let reset_at = t0 + Duration::from_secs(10);
        abr.reset(&p1080, reset_at);
        assert_eq!(abr.last_decision.resolution_scale_pct, 100);
        assert_eq!(abr.last_decision.bitrate_kbps, p1080.bitrate_kbps);
        assert_eq!(
            abr.on_feedback(12.0, 10_000, 2_000, false, reset_at + Duration::from_millis(650)),
            None
        );
    }

    #[test]
    fn host_abr_backs_off_bitrate_on_rtt_inflation_even_with_manual_override_and_zero_loss() {
        let mut p1440 = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::FfmpegAmf,
            MediaBackend::FfmpegD3d11va,
        );
        p1440.encode_width = 2560;
        p1440.encode_height = 1440;
        p1440.fps = 60;
        p1440.bitrate_kbps = 45_000;

        let t0 = Instant::now();
        let mut abr = HostAbrState::new(&p1440, RouteKind::EasyTierP2p, t0);

        // Establish ~13 ms baseline RTT during early feedback ticks.
        let _ = abr.on_feedback_with_rtt(
            0.0,
            0,
            12_000,
            13.0,
            true,
            t0 + Duration::from_secs(4),
        );

        // Simulate bufferbloat (RTT inflates from 13 ms to 150 ms) with ZERO packet loss
        // and manual_override = true: ABR must cut bitrate without changing resolution.
        let mut backed_off_kbps = p1440.bitrate_kbps;
        for step in 1..=6 {
            let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 250);
            if let Some(action) =
                abr.on_feedback_with_rtt(0.0, 0, 10_000, 150.0, true, now)
            {
                match action {
                    HostAbrAction::Rate { bitrate_kbps, .. } => {
                        backed_off_kbps = backed_off_kbps.min(bitrate_kbps);
                    }
                    HostAbrAction::Resolution { .. } => {
                        panic!("manual override should protect resolution under pure RTT inflation");
                    }
                }
            }
        }
        assert!(
            backed_off_kbps <= 12_000,
            "expected RTT inflation to throttle bitrate below tunnel capacity, got {backed_off_kbps}"
        );
    }

    #[test]
    fn host_abr_does_not_collapse_to_floor_on_sparse_desktop_traffic_and_filters_small_enc_reconfigs() {
        let mut p1440 = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::FfmpegNvenc,
            MediaBackend::FfmpegD3d11va,
        );
        p1440.encode_width = 2560;
        p1440.encode_height = 1440;
        p1440.fps = 60;
        p1440.bitrate_kbps = 25_000;

        let t0 = Instant::now();
        let mut abr = HostAbrState::new(&p1440, RouteKind::EasyTierP2p, t0);
        // Normal ~15ms RTT, sparse desktop sending 2.8 Mbps with a brief 2.5% isolated loss:
        // FEC + fast NACK absorbs mild loss without cutting target bitrate or FPS.
        assert!(
            abr.on_feedback_with_rtt(2.5, 0, 2_800, 15.0, false, t0 + Duration::from_secs(4))
                .is_none(),
            "mild isolated 2.5% loss should not slash bitrate on sparse desktop traffic"
        );
        // Sustained/heavier 4.5% loss on sparse desktop traffic applies a gentle rate step without
        // collapsing target bitrate to the 2.8 Mbps sparse delivery figure.
        let act = abr.on_feedback_with_rtt(4.5, 0, 2_800, 15.0, false, t0 + Duration::from_secs(5));
        match act {
            Some(HostAbrAction::Rate { bitrate_kbps, .. }) => {
                assert!(
                    bitrate_kbps >= 20_000,
                    "sparse desktop traffic must not collapse target bitrate to floor, got {bitrate_kbps}"
                );
            }
            other => panic!("expected gentle rate step, got {other:?}"),
        }

        // Small ABR step (< 18%) or rapid update (< 2s) must not trigger encoder reconfiguration,
        // while sustained residual drift (>= 5% after 4s) must converge to exact ABR target.
        assert!(!should_apply_encoder_rate_update(25_000, 22_500, Duration::from_secs(3)));
        assert!(should_apply_encoder_rate_update(25_000, 22_500, Duration::from_secs(4)));
        assert!(should_apply_encoder_rate_update(16_501, 20_000, Duration::from_secs(2)));
        assert!(!should_apply_encoder_rate_update(25_000, 19_000, Duration::from_millis(900)));
        assert!(should_apply_encoder_rate_update(25_000, 19_000, Duration::from_secs(2)));
        // Severe drop (>= 30% cut) responds quickly after 800ms.
        assert!(should_apply_encoder_rate_update(25_000, 17_000, Duration::from_millis(850)));

        // Non-dynamic-rate backends (e.g. AMF) only recreate on coarse steps with long cooldowns
        // and never tear down the encoder to raise bitrate on idle desktops.
        assert!(!should_recreate_encoder_for_rate(25_000, 21_000, 18_000, Duration::from_secs(10)));
        assert!(!should_recreate_encoder_for_rate(25_000, 16_000, 18_000, Duration::from_secs(5)));
        assert!(should_recreate_encoder_for_rate(25_000, 16_000, 18_000, Duration::from_secs(8)));
        // Idle desktop (77 kbps actual) must not recreate AMF to raise 15 Mbps -> 25 Mbps.
        assert!(!should_recreate_encoder_for_rate(15_000, 25_000, 77, Duration::from_secs(20)));
        // Active stream saturating >=55% of applied bitrate can recover after 15s and >=40% delta.
        assert!(!should_recreate_encoder_for_rate(15_000, 22_000, 10_000, Duration::from_secs(10)));
        assert!(should_recreate_encoder_for_rate(15_000, 22_000, 10_000, Duration::from_secs(15)));
        // Emergency low cap (< 8 Mbps) can still recover after 15s even on sparse traffic.
        assert!(should_recreate_encoder_for_rate(4_000, 8_000, 500, Duration::from_secs(15)));

        // PLI storm backoff must sync AbrController and prevent immediate snap-back to 25 Mbps.
        let t_pli = t0 + Duration::from_secs(10);
        abr.on_pli_storm_backoff(15_000, t_pli);
        assert_eq!(abr.last_decision.bitrate_kbps, 15_000);
        assert!(
            abr.on_feedback_with_rtt(0.0, 0, 10_000, 12.0, false, t_pli + Duration::from_secs(5))
                .is_none(),
            "ABR must hold PLI backoff ceiling during settle window instead of sawtoothing"
        );
    }

    #[test]
    fn host_abr_absorbs_transient_wifi_rtt_spike_after_direct_lan_upgrade() {
        let mut p1440 = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::MacosVt,
            MediaBackend::AndroidMediacodec,
        );
        p1440.encode_width = 2560;
        p1440.encode_height = 1440;
        p1440.fps = 60;
        p1440.bitrate_kbps = 20_000;

        let t0 = Instant::now();
        let mut abr = HostAbrState::new(&p1440, RouteKind::EasyTierP2p, t0);
        abr.set_lan_direct(true);

        // Establish ~5 ms Wi-Fi LAN baseline RTT.
        assert!(
            abr.on_feedback_with_rtt(0.0, 0, 5_000, 5.0, false, t0 + Duration::from_secs(4))
                .is_none()
        );

        // A single 1s Wi-Fi scan RTT spike (95 ms across 4 x 250 ms TWCC ticks) with 0% loss
        // must not slash target bitrate from 20 Mbps down to 4 Mbps.
        for step in 1..=4 {
            let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 250);
            assert!(
                abr.on_feedback_with_rtt(0.0, 0, 4_500, 95.0, false, now).is_none(),
                "transient Wi-Fi RTT spike tick {step} should not trigger ABR backoff on direct LAN"
            );
        }

        // Next ping returns to normal 5 ms RTT, resetting the debounce window cleanly.
        assert!(
            abr.on_feedback_with_rtt(0.0, 0, 6_000, 5.0, false, t0 + Duration::from_millis(5250))
                .is_none()
        );
    }

    #[test]
    fn host_abr_ramps_up_bitrate_after_hot_upgrade_from_easytier_to_direct_lan() {
        let mut p1440 = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::MacosVt,
            MediaBackend::AndroidMediacodec,
        );
        p1440.encode_width = 2560;
        p1440.encode_height = 1440;
        p1440.fps = 60;
        p1440.bitrate_kbps = 8_000;

        let t0 = Instant::now();
        let mut abr = HostAbrState::new(&p1440, RouteKind::EasyTierP2p, t0);
        abr.set_lan_direct(true);

        let mut peak_kbps = p1440.bitrate_kbps;
        for step in 0..8 {
            let now = t0 + Duration::from_secs(4) + Duration::from_secs(step);
            if let Some(HostAbrAction::Rate { bitrate_kbps, .. }) =
                abr.on_feedback_with_rtt(0.0, 0, 8_000, 5.0, false, now)
            {
                peak_kbps = peak_kbps.max(bitrate_kbps);
            }
        }
        assert!(
            peak_kbps >= 15_000,
            "expected direct LAN hot-upgrade to ramp 2K bitrate up from 8 Mbps toward 20 Mbps, got {peak_kbps}"
        );
    }

    #[tokio::test]
    async fn client_accepts_multiblock_udp_keyframe_and_drains_buffered_p_frames_without_gap() {
        let mut rig = setup_quic_rig().await;
        let tier = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::FfmpegAmf,
            MediaBackend::FfmpegD3d11va,
        );
        let factory: DecoderFactory = Arc::new(|cfg| {
            Ok(Box::new(MockDecoder {
                id: 1,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::new(Mutex::new(Vec::new())),
            }))
        });

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let rendered_pts = Arc::new(Mutex::new(Vec::<u64>::new()));
        let rendered_cb = Arc::clone(&rendered_pts);
        let (ui_tx, mut ui_rx) = watch::channel(StreamUiState::initial(
            StreamPhase::Negotiating,
            1,
            1,
            &tier,
        ));
        let mut params = ClientPipelineParams::new(
            tier,
            1,
            1,
            RouteKind::EasyTierP2p,
            "fsm-udp-kf".to_string(),
            Arc::new(move |frame| {
                let pts = match frame {
                    DecodedVideoFrame::CpuNv12 { pts_us, .. }
                    | DecodedVideoFrame::CpuYuv444 { pts_us, .. } => pts_us,
                    #[cfg(target_os = "macos")]
                    DecodedVideoFrame::CvPixelBuffer { pts_us, .. } => pts_us,
                    #[cfg(target_os = "windows")]
                    DecodedVideoFrame::D3D11(f) => f.pts_us,
                };
                rendered_cb.lock().unwrap().push(pts);
                Ok(())
            }),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            ui_tx,
        );
        params.decoder_factory = factory;
        let handle = spawn_client_media_pipeline(
            rig.client_sess,
            rig.client_media,
            params,
            in_rx,
            cmd_rx,
            clip_rx,
        );

        let kf_req = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");
        assert!(matches!(
            kf_req,
            ControlMessage::RequestKeyFrame {
                session_epoch: 1,
                ..
            }
        ));

        // Packetize a 200 KB multi-block RS-FEC keyframe #1 and P-frames #2/#3, delivering #2 before #1.
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(1);
        let large_idr = vec![0x42u8; 200 * 1024];
        let (_f1, idr_dgs) = pkt
            .packetize_video_frame(&large_idr, true, 100, 0.05, true)
            .unwrap();
        let (_f2, p2_dgs) = pkt
            .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0xAA], false, 200, 0.0, true)
            .unwrap();
        let (_f3, p3_dgs) = pkt
            .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0xBB], false, 300, 0.0, true)
            .unwrap();

        for dg in p2_dgs {
            rig.host_media_tx.send_datagram(&dg).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Deliver IDR #1 across native UDP (dropping 1 shard to prove RS-FEC recovers it in 0 ms!).
        for (idx, dg) in idr_dgs.iter().enumerate() {
            if idx == 3 {
                continue;
            }
            rig.host_media_tx.send_datagram(dg).await.unwrap();
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
        for dg in p3_dgs {
            rig.host_media_tx.send_datagram(&dg).await.unwrap();
        }

        let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st.session_epoch, 1);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if rendered_pts.lock().unwrap().len() >= 3 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for [100, 200, 300], got {:?}",
                *rendered_pts.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*rendered_pts.lock().unwrap(), vec![100, 200, 300]);

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-udp-kf".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[test]
    fn pli_storm_window_deduplicates_paired_tcp_and_udp_requests() {
        let mut window: VecDeque<Instant> = VecDeque::new();
        let t0 = Instant::now();

        // Client PLI #1 arrives via UDP then TCP 15 ms later -> counts as 1 event.
        assert!(record_pli_request(&mut window, t0));
        assert!(!record_pli_request(&mut window, t0 + Duration::from_millis(15)));
        assert_eq!(window.len(), 1);

        // Client PLI #2 arrives 500 ms later via UDP + TCP 20 ms apart -> counts as 2 total (not 4).
        assert!(record_pli_request(&mut window, t0 + Duration::from_millis(500)));
        assert!(!record_pli_request(&mut window, t0 + Duration::from_millis(520)));
        assert_eq!(window.len(), 2);

        // Distinct PLI #3 at 1100 ms reaches storm threshold of 3.
        assert!(record_pli_request(&mut window, t0 + Duration::from_millis(1100)));
        assert_eq!(window.len(), 3);

        // PLI #4 at 2400 ms prunes PLI #1 (older than 2 s) while retaining #2 (500 ms) and #3 (1100 ms).
        assert!(record_pli_request(&mut window, t0 + Duration::from_millis(2400)));
        assert_eq!(window.len(), 3);
    }

    #[test]
    fn host_abr_wan_ignores_single_rtt_spike_and_sparse_bw_cap() {
        let mut p4k = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::FfmpegAmf,
            MediaBackend::MacosVt,
        );
        p4k.capture_width = 3840;
        p4k.capture_height = 2160;
        p4k.encode_width = 3840;
        p4k.encode_height = 2160;
        p4k.fps = 60;
        p4k.bitrate_kbps = 16_000;
        let t0 = Instant::now();
        let mut abr = HostAbrState::new(&p4k, RouteKind::EasyTierP2p, t0);

        // Establish ~13 ms WAN P2P baseline RTT.
        assert!(
            abr.on_feedback_with_rtt(0.0, 0, 3_000, 13.0, false, t0 + Duration::from_secs(4))
                .is_none()
        );

        // A single 600 ms WAN ping spike (3 x 200 ms TWCC ticks at 76 ms with 0% loss) must NOT
        // slash bitrate down to floor on sparse desktop traffic.
        for step in 1..=3 {
            let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 200);
            assert!(
                abr.on_feedback_with_rtt(0.0, 0, 2_000, 76.0, false, now).is_none(),
                "transient single-ping WAN spike tick {step} should not trigger ABR cliff"
            );
        }

        // Even if RTT stays inflated > 1s while desktop traffic is sparse (2 Mbps << 16 Mbps),
        // ABR must apply at most a gentle backoff instead of collapsing to 6 Mbps floor.
        let mut lowest_kbps = 16_000u32;
        for step in 4..=6 {
            let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 200);
            if let Some(HostAbrAction::Rate { bitrate_kbps, .. }) =
                abr.on_feedback_with_rtt(0.0, 0, 2_000, 76.0, false, now)
            {
                lowest_kbps = lowest_kbps.min(bitrate_kbps);
            }
        }
        assert!(
            lowest_kbps >= 12_000,
            "sparse WAN desktop traffic must not collapse target bitrate to 6 Mbps floor, got {lowest_kbps}"
        );
    }

    #[test]
    fn host_abr_zero_loss_mobile_wifi_scrolling_does_not_self_cannibalize_bitrate() {
        let mut p2k = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::FfmpegAmf,
            MediaBackend::AndroidMediacodec,
        );
        p2k.capture_width = 3840;
        p2k.capture_height = 2160;
        p2k.encode_width = 2560;
        p2k.encode_height = 1440;
        p2k.fps = 60;
        p2k.bitrate_kbps = 14_000;
        let t0 = Instant::now();
        let mut abr = HostAbrState::new(&p2k, RouteKind::EasyTierP2p, t0);

        // Establish ~20 ms mobile Wi-Fi + WAN baseline RTT.
        assert!(
            abr.on_feedback_with_rtt(0.0, 0, 1_500, 20.0, false, t0 + Duration::from_secs(4))
                .is_none()
        );

        // Simulate 6 seconds of active scrolling (~55% of target) over mobile Wi-Fi with
        // 0% loss and 60-85 ms RTT jitter. Must NOT trigger a self-amplifying cliff to 4 Mbps.
        let mut lowest_kbps = 14_000u32;
        for step in 1..=24 {
            let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 250);
            let rtt = if step % 3 == 0 { 82.0 } else { 62.0 };
            let delivered = (abr.last_decision.bitrate_kbps * 55) / 100;
            if let Some(HostAbrAction::Rate { bitrate_kbps, .. }) =
                abr.on_feedback_with_rtt(0.0, 0, delivered, rtt, false, now)
            {
                lowest_kbps = lowest_kbps.min(bitrate_kbps);
            }
        }
        assert!(
            lowest_kbps >= 10_000,
            "0%-loss mobile Wi-Fi scrolling must not collapse 2K bitrate below 10 Mbps, got {lowest_kbps}"
        );
    }

    #[test]
    fn host_abr_tunnel_bootstrap_restores_full_bitrate_and_clears_relay_ceiling_on_direct_p2p() {
        let mut p4k = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::FfmpegAmf,
            MediaBackend::MacosVt,
        );
        p4k.capture_width = 3840;
        p4k.capture_height = 2160;
        p4k.encode_width = 3840;
        p4k.encode_height = 2160;
        p4k.fps = 60;
        p4k.bitrate_kbps = 16_000;

        let t0 = Instant::now();
        let mut abr = HostAbrState::new_with_initial_bitrate(
            &p4k,
            RouteKind::EasyTierP2p,
            WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS,
            t0,
        );
        assert_eq!(abr.last_decision.bitrate_kbps, WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS);
        assert_eq!(abr.applied_enc_bitrate_kbps(), WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS);
        assert_eq!(abr.abr.max_bitrate_kbps(), 16_000);

        // Simulate a relay PLI storm anchoring a low soft ceiling before direct UDP upgrades.
        abr.on_pli_storm_backoff(4_500, t0 + Duration::from_secs(1));
        assert_eq!(abr.abr.soft_ceiling_kbps(), Some(4_500));

        // Hot-upgrading to direct UDP P2P clears the relay soft ceiling and restores 16 Mbps.
        let t_up = t0 + Duration::from_secs(2);
        let restored = abr.on_direct_udp_promoted(false, p4k.bitrate_kbps, t_up);
        assert_eq!(restored, 16_000);
        assert_eq!(abr.last_decision.bitrate_kbps, 16_000);
        assert_eq!(abr.abr.soft_ceiling_kbps(), None);

        // Separate tunnel-only fallback case: if direct UDP never connects on clean EasyTierP2p,
        // ABR still ramps naturally from 4.5 Mbps up to the 16 Mbps negotiated ceiling.
        let mut tunnel_only = HostAbrState::new_with_initial_bitrate(
            &p4k,
            RouteKind::EasyTierP2p,
            WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS,
            t0,
        );
        let mut t = t0 + Duration::from_secs(4);
        for _ in 0..20 {
            t += Duration::from_millis(700);
            let _ = tunnel_only.on_feedback_with_rtt(0.0, 0, 3_000, 18.0, false, t);
        }
        assert_eq!(
            tunnel_only.last_decision.bitrate_kbps, 16_000,
            "clean non-upgraded EasyTierP2p must still ramp back to 16 Mbps ceiling"
        );
    }

    #[tokio::test]
    async fn client_deduplicates_identical_host_select_profile_during_reconfiguring() {
        let mut rig = setup_quic_rig().await;
        let tier1 = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::FfmpegAmf,
            MediaBackend::MacosVt,
        );
        let mut tier2 = tier1.clone();
        tier2.encode_width = 2560;
        tier2.encode_height = 1440;
        tier2.bitrate_kbps = 16_000;

        let create_count = Arc::new(AtomicU32::new(0));
        let create_count_cb = Arc::clone(&create_count);
        let factory: DecoderFactory = Arc::new(move |cfg| {
            let id = create_count_cb.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Box::new(MockDecoder {
                id: id as usize,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::new(Mutex::new(Vec::new())),
            }))
        });

        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = watch::channel(StreamUiState::initial(
            StreamPhase::Negotiating,
            1,
            1,
            &tier1,
        ));
        let mut params = ClientPipelineParams::new(
            tier1,
            1,
            1,
            RouteKind::EasyTierP2p,
            "fsm-dedup-profile".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            ui_tx,
        );
        params.decoder_factory = factory;
        let handle = spawn_client_media_pipeline(
            rig.client_sess,
            rig.client_media,
            params,
            in_rx,
            cmd_rx,
            clip_rx,
        );

        let _ = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");
        assert_eq!(create_count.load(Ordering::SeqCst), 1);

        // Send two back-to-back HostSelectProfile epoch=2 messages (matching RequestDisplayMatch
        // followed by a bitrate hot-update while the client is still Reconfiguring).
        let mut tier2_hot = tier2.clone();
        tier2_hot.bitrate_kbps = 25_000;
        rig.host_sess
            .send_control(&ControlMessage::HostSelectProfile {
                session_epoch: 2,
                profile: tier2,
            })
            .await
            .unwrap();
        rig.host_sess
            .send_control(&ControlMessage::HostSelectProfile {
                session_epoch: 2,
                profile: tier2_hot,
            })
            .await
            .unwrap();

        let kf2 = rig.host_sess.recv_control().await.expect("epoch=2 RequestKeyFrame");
        assert!(matches!(kf2, ControlMessage::RequestKeyFrame { session_epoch: 2, .. }));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            create_count.load(Ordering::SeqCst),
            2,
            "duplicate/hot-bitrate HostSelectProfile for active epoch must not recreate decoder twice"
        );

        handle.abort();
        let _ = handle.await;
    }

    #[test]
    fn match_encode_submit_time_aligns_by_pts_after_encoder_drops() {
        let base = Instant::now();
        let t1 = base - Duration::from_millis(300);
        let t2 = base - Duration::from_millis(200);
        let t3 = base - Duration::from_millis(12);
        let t4 = base - Duration::from_millis(2);
        let mut q = VecDeque::from([(1000, t1), (2000, t2), (3000, t3), (4000, t4)]);

        // Encoder silently dropped pts=1000 and pts=2000, returning pts=3000 first.
        let matched = match_encode_submit_time(&mut q, 3000, base);
        assert_eq!(matched, t3);
        assert_eq!(q.len(), 1);
        assert_eq!(q.front().map(|(pts, _)| *pts), Some(4000));

        // Next packet matches pts=4000 cleanly.
        let matched_next = match_encode_submit_time(&mut q, 4000, base);
        assert_eq!(matched_next, t4);
        assert!(q.is_empty());
    }

    #[tokio::test]
    async fn dedicated_clipboard_channel_offloads_bulk_files_off_primary_control_stream() {
        let mut rig = setup_quic_rig().await;
        let (clip_tx, clip_rx) = mpsc::unbounded_channel();
        let (fallback_tx, mut fallback_rx) = mpsc::unbounded_channel();
        let (chan_tx, chan_rx) = mpsc::unbounded_channel();
        let sink = ClipboardSink::with_enabled(Arc::new(AtomicBool::new(false)));

        let bridge = spawn_dedicated_clipboard_channel_bridge(
            "sess-dedicated-clip".to_string(),
            clip_rx,
            fallback_tx,
            sink,
            Some(chan_rx),
            "test-client",
        );

        // Attach the dedicated mTLS-TCP channel before sending a large clipboard file batch.
        chan_tx.send(rig.client_sess).unwrap();
        let bulk_bytes = vec![0x5Au8; 512 * 1024];
        clip_tx
            .send(ClipboardOutbound::Legacy(ClipboardPayload::Files {
                files: vec![fluxdesk_proto::ClipboardFileEntry {
                    file_name: "bulk.bin".to_string(),
                    bytes: bulk_bytes.clone(),
                    sha256: "deadbeef".to_string(),
                }],
                sha256: "batch-sha".to_string(),
                origin_device_id: "mac".to_string(),
            }))
            .unwrap();

        let received = tokio::time::timeout(Duration::from_secs(3), rig.host_sess.recv_control())
            .await
            .expect("dedicated clipboard channel delivery")
            .expect("decode ClipboardUpdate");
        match received {
            ControlMessage::ClipboardUpdate {
                session_id,
                payload: ClipboardPayload::Files { files, .. },
            } => {
                assert_eq!(session_id, "sess-dedicated-clip");
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].file_name, "bulk.bin");
                assert_eq!(files[0].bytes.len(), bulk_bytes.len());
            }
            other => panic!("expected ClipboardUpdate::Files on dedicated channel, got {other:?}"),
        }
        assert!(
            fallback_rx.try_recv().is_err(),
            "primary control channel must receive zero ClipboardUpdate frames when dedicated channel is attached"
        );

        bridge.abort();
        let _ = bridge.await;
    }

    #[tokio::test]
    async fn dedicated_clipboard_channel_falls_back_to_primary_control_when_unattached() {
        let (clip_tx, clip_rx) = mpsc::unbounded_channel();
        let (fallback_tx, mut fallback_rx) = mpsc::unbounded_channel();
        let sink = ClipboardSink::with_enabled(Arc::new(AtomicBool::new(false)));

        let bridge = spawn_dedicated_clipboard_channel_bridge(
            "sess-fallback-clip".to_string(),
            clip_rx,
            fallback_tx,
            sink,
            None,
            "test-fallback",
        );

        clip_tx
            .send(ClipboardOutbound::Legacy(ClipboardPayload::Text {
                content: "hello fallback".to_string(),
                sha256: "sha1".to_string(),
                origin_device_id: "mac".to_string(),
            }))
            .unwrap();

        let msg = tokio::time::timeout(Duration::from_secs(2), fallback_rx.recv())
            .await
            .expect("fallback delivery")
            .expect("fallback msg");
        assert!(matches!(
            msg,
            ControlMessage::ClipboardUpdate {
                payload: ClipboardPayload::Text { ref content, .. },
                ..
            } if content == "hello fallback"
        ));

        bridge.abort();
        let _ = bridge.await;
    }

    #[test]
    fn mouse_abs_reorder_filter_drops_stale_and_handles_wrap_and_idle_reset() {
        let t0 = Instant::now();
        let mut f = MouseAbsReorderFilter::default();

        assert!(f.accept(1, 1_000, t0));
        assert!(f.accept(1, 4_000, t0 + Duration::from_millis(3)));
        // Out-of-order stale packet dropped.
        assert!(!f.accept(1, 2_500, t0 + Duration::from_millis(4)));
        // Same timestamp allowed.
        assert!(f.accept(1, 4_000, t0 + Duration::from_millis(5)));
        // Idle reset (> 2s) accepts any new timestamp.
        assert!(f.accept(1, 5, t0 + Duration::from_secs(3)));
        // Epoch change resets filter.
        assert!(f.accept(2, 1, t0 + Duration::from_secs(3) + Duration::from_millis(5)));
        // Legacy zero timestamp always passes without corrupting state.
        assert!(f.accept(2, 0, t0 + Duration::from_secs(3) + Duration::from_millis(6)));

        // u32 wraparound across 0 boundary.
        let mut f_wrap = MouseAbsReorderFilter::default();
        assert!(f_wrap.accept(1, u32::MAX - 10, t0));
        assert!(f_wrap.accept(1, 20, t0 + Duration::from_millis(3)));
        assert!(!f_wrap.accept(1, u32::MAX - 5, t0 + Duration::from_millis(4)));
    }

    fn ok_mock_decoder_factory() -> DecoderFactory {
        let lifecycle = Arc::new(Mutex::new(Vec::new()));
        Arc::new(move |cfg| {
            Ok(Box::new(MockDecoder {
                id: 1,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::clone(&lifecycle),
            }))
        })
    }

    #[tokio::test]
    async fn client_pipeline_exits_with_peer_ended_on_host_end_stream() {
        let mut rig = setup_quic_rig().await;
        let tier0 = tier_profile(
            0,
            VideoCodec::H264,
            MediaBackend::FfmpegOpenH264,
            MediaBackend::FfmpegSw,
        );
        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let exit_reason = Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8()));
        let (ui_tx, _ui_rx) =
            watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 1, &tier0));
        let mut params = ClientPipelineParams::new(
            tier0,
            1,
            1,
            RouteKind::LanDirect,
            "sess-peer-ended".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&ended),
            Arc::clone(&preempted),
            ui_tx,
        );
        params.exit_reason = Arc::clone(&exit_reason);
        params.decoder_factory = ok_mock_decoder_factory();

        let task = spawn_client_media_pipeline(
            rig.client_sess,
            rig.client_media,
            params,
            in_rx,
            cmd_rx,
            clip_rx,
        );

        rig.host_sess
            .send_control(&ControlMessage::EndStream {
                session_id: "sess-peer-ended".to_string(),
            })
            .await
            .expect("host send EndStream");

        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("client pipeline exits promptly on host EndStream")
            .expect("client task join");
        assert!(ended.load(Ordering::Relaxed));
        assert_eq!(
            StreamExitReason::from_u8(exit_reason.load(Ordering::Acquire)),
            StreamExitReason::PeerEnded
        );
    }

    #[tokio::test]
    async fn client_pipeline_sends_heartbeat_ping_and_detects_heartbeat_timeout() {
        let mut rig = setup_quic_rig().await;
        let tier0 = tier_profile(
            0,
            VideoCodec::H264,
            MediaBackend::FfmpegOpenH264,
            MediaBackend::FfmpegSw,
        );
        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let exit_reason = Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8()));
        let (ui_tx, ui_rx) =
            watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 1, &tier0));
        let mut params = ClientPipelineParams::new(
            tier0,
            1,
            1,
            RouteKind::LanDirect,
            "sess-hb-timeout".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&ended),
            Arc::clone(&preempted),
            ui_tx,
        );
        params.exit_reason = Arc::clone(&exit_reason);
        params.decoder_factory = ok_mock_decoder_factory();
        params.heartbeat_interval = Duration::from_millis(80);
        params.heartbeat_timeout = Duration::from_millis(260);
        params.first_frame_timeout = Duration::from_secs(5);

        let task = spawn_client_media_pipeline(
            rig.client_sess,
            rig.client_media,
            params,
            in_rx,
            cmd_rx,
            clip_rx,
        );

        let mut saw_ping = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(400), rig.host_sess.recv_control())
                .await
            {
                Ok(Ok(ControlMessage::Ping { nonce, .. })) if nonce >= 1 => {
                    saw_ping = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_ping, "client must emit ControlMessage::Ping at heartbeat_interval");

        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("client pipeline must exit on heartbeat timeout")
            .expect("client task join");
        assert!(ended.load(Ordering::Relaxed));
        assert_eq!(
            StreamExitReason::from_u8(exit_reason.load(Ordering::Acquire)),
            StreamExitReason::NetworkLost
        );
        assert_eq!(ui_rx.borrow().phase, StreamPhase::Reconnecting);
    }

    #[tokio::test]
    async fn client_pipeline_exits_with_network_lost_when_control_tcp_drops() {
        let rig = setup_quic_rig().await;
        let tier0 = tier_profile(
            0,
            VideoCodec::H264,
            MediaBackend::FfmpegOpenH264,
            MediaBackend::FfmpegSw,
        );
        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let exit_reason = Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8()));
        let (ui_tx, ui_rx) =
            watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 1, &tier0));
        let mut params = ClientPipelineParams::new(
            tier0,
            1,
            1,
            RouteKind::LanDirect,
            "sess-tcp-drop".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&ended),
            Arc::clone(&preempted),
            ui_tx,
        );
        params.exit_reason = Arc::clone(&exit_reason);
        params.decoder_factory = ok_mock_decoder_factory();

        let task = spawn_client_media_pipeline(
            rig.client_sess,
            rig.client_media,
            params,
            in_rx,
            cmd_rx,
            clip_rx,
        );

        drop(rig.host_sess);

        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("client pipeline must exit when control TCP drops")
            .expect("client task join");
        assert!(ended.load(Ordering::Relaxed));
        assert_eq!(
            StreamExitReason::from_u8(exit_reason.load(Ordering::Acquire)),
            StreamExitReason::NetworkLost
        );
        assert_eq!(ui_rx.borrow().phase, StreamPhase::Reconnecting);
    }

    #[tokio::test]
    async fn client_pipeline_replies_pong_to_host_ping() {
        let mut rig = setup_quic_rig().await;
        let tier0 = tier_profile(
            0,
            VideoCodec::H264,
            MediaBackend::FfmpegOpenH264,
            MediaBackend::FfmpegSw,
        );
        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let (ui_tx, _ui_rx) =
            watch::channel(StreamUiState::initial(StreamPhase::Negotiating, 1, 1, &tier0));
        let mut params = ClientPipelineParams::new(
            tier0,
            1,
            1,
            RouteKind::LanDirect,
            "sess-pong".to_string(),
            Arc::new(|_| Ok(())),
            Arc::new(|_| {}),
            Arc::new(Mutex::new(LiveStreamHudStats::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&ended),
            Arc::clone(&preempted),
            ui_tx,
        );
        params.decoder_factory = ok_mock_decoder_factory();

        let task = spawn_client_media_pipeline(
            rig.client_sess,
            rig.client_media,
            params,
            in_rx,
            cmd_rx,
            clip_rx,
        );

        rig.host_sess
            .send_control(&ControlMessage::Ping {
                nonce: 42,
                sent_at_ms: 1234,
            })
            .await
            .expect("host send Ping");

        let mut got_pong = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), rig.host_sess.recv_control())
                .await
            {
                Ok(Ok(ControlMessage::Pong {
                    nonce: 42,
                    sent_at_ms: 1234,
                })) => {
                    got_pong = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(got_pong, "client must reply Pong with matching nonce and sent_at_ms");

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "sess-pong".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
}
