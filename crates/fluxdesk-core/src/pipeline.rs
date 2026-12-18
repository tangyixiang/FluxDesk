use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use fluxdesk_audio::{
    AudioCodecConfig, AudioPlayer, EncodedAudioPacket, create_default_audio_capturer,
    create_default_audio_player,
};
use fluxdesk_capture::{CaptureConfig, create_default_capturer};
use fluxdesk_codec::{
    DecodedVideoFrame, DecoderConfig, EncoderConfig, MediaError, VideoDecoder, VideoEncoder,
    backend_cli_name, create_decoder,
};
use fluxdesk_input::{KeyMappingMode, create_default_injector};
use fluxdesk_media::{
    AbrController, AbrDecision, AudioJitterBuffer, AudioPop, EASYTIER_SAFE_PAYLOAD_BYTES,
    FrameReassembler, LAN_SAFE_PAYLOAD_BYTES, MediaPacketizer, RecoveryAction, RecoveryScheduler,
};
use fluxdesk_platform::{
    DisplayManager, DisplaySessionGuard, HostPowerGuard, PrivacyScreenGuard,
    attach_thread_to_active_input_desktop, dispatch_sas_native_or_ipc,
    is_foreground_window_uipi_blocked, is_secure_desktop_active,
};
use fluxdesk_proto::{
    ClipboardPayload, CodecCapability, ControlMessage, CursorShapeUpdate, FallbackReason,
    InputEvent, MEDIA_DATAGRAM_HEADER_LEN, MediaBackend, NodeCapabilities, OsKind, StreamProfile,
    StreamRequestSpec, TelemetryStats, VideoCodec, decode_audio_datagram,
    decode_mouse_abs_datagram, decode_mouse_rel_datagram, encode_audio_datagram,
    encode_frame, encode_mouse_abs_datagram, encode_mouse_rel_datagram, read_frame, write_frame,
};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::control::clipboard::{ClipboardSink, spawn_clipboard_watcher_with_hash};
use crate::control::transfer::TransferRecord;
use crate::mux::{
    ReliableChannelKind, UniVideoKeyframe, UnifiedQuicSession, receive_file_over_quic,
    recv_video_keyframe_uni, send_video_frame_uni_cancellable,
};
#[cfg(test)]
use crate::mux::send_video_keyframe_uni;
use crate::negotiation::{build_profile_ladder, fit_within_bounds};
use crate::transport::RouteKind;

pub const DEFAULT_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_RECONFIG_TIMEOUT: Duration = Duration::from_secs(5);
pub const CONSECUTIVE_ERROR_FALLBACK_THRESHOLD: u32 = 5;
const ABR_EPOCH_WARMUP: Duration = Duration::from_secs(4);
const NACK_RING_CAPACITY: usize = 12;

/// Explicit finite-state machine phases for the client streaming pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPhase {
    Connecting,
    Negotiating,
    ProbingFirstFrame,
    Streaming,
    Reconfiguring,
    Error,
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
    pub host_backend: MediaBackend,
    pub client_backend: MediaBackend,
    pub rx_fps: u16,
    pub render_fps: u16,
    pub last_frame_age_ms: u64,
    pub input_uipi_blocked: bool,
    pub last_error: Option<String>,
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
            host_backend: profile.host_backend,
            client_backend: profile.client_backend,
            rx_fps: 0,
            render_fps: 0,
            last_frame_age_ms: 0,
            input_uipi_blocked: false,
            last_error: None,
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
    pub preempt_rx: oneshot::Receiver<String>,
    pub shutdown: Arc<AtomicBool>,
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
    pub ended: Arc<AtomicBool>,
    pub preempted_flag: Arc<AtomicBool>,
    pub ui_state_tx: watch::Sender<StreamUiState>,
    pub decoder_factory: DecoderFactory,
    pub first_frame_timeout: Duration,
    pub reconfig_timeout: Duration,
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
            ended,
            preempted_flag,
            ui_state_tx,
            decoder_factory: Arc::new(create_decoder),
            first_frame_timeout: DEFAULT_FIRST_FRAME_TIMEOUT,
            reconfig_timeout: DEFAULT_RECONFIG_TIMEOUT,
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
    InvalidateAfterRef { _reference_frame_id: u32 },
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
}

enum HostInputCmd {
    Event(InputEvent),
    SetActiveDisplay(Option<String>),
    ReleaseAll,
}

fn resend_nack_shards(
    nack_ring: &Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>,
    conn: &quinn::Connection,
    frame_id: u32,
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
                        .enumerate()
                        .skip(base)
                        .take(64)
                        .filter(|(idx, _)| {
                            let bit = idx - base;
                            (missing_bitmap & (1u64 << bit)) != 0
                        })
                        .map(|(_, bytes)| bytes.clone())
                        .collect()
                })
        })
        .unwrap_or_default();
    for pkt in resend {
        let _ = conn.send_datagram(bytes::Bytes::from(pkt));
    }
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

/// Host-side streaming pipeline driving Capture -> CSC -> Encode -> QUIC Datagram (with NACK ring
/// buffer, dynamic FEC, ABR), prioritized Streams 0/1/2+, UDP Datagram relative & absolute mouse
/// injection, and cross-endpoint fallback / compatibility tier switching.
pub fn spawn_host_media_pipeline(session: UnifiedQuicSession, params: HostPipelineParams) {
    let conn = session.connection.clone();
    let conn_dg_rx = conn.clone();
    let conn_nack = conn.clone();
    let conn_files = conn.clone();
    let mut ctrl_send = session.control_send;
    let mut ctrl_recv = session.control_recv;
    let mut aux_send = session.aux_send;
    let mut aux_recv = session.aux_recv;

    let shutdown = Arc::clone(&params.shutdown);
    let clean_ended = Arc::new(AtomicBool::new(false));
    let live_loss_bps = Arc::new(AtomicU32::new(0));
    let host_in_ev = Arc::new(AtomicU32::new(0));
    let manual_quality_override = Arc::new(AtomicBool::new(false));
    let active_epoch = Arc::new(AtomicU32::new(params.initial_epoch.max(1)));
    let nack_ring: Arc<Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(NACK_RING_CAPACITY)));

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let (aux_out_tx, mut aux_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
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
            let mut last_secure_state = false;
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
                                    warn!("host foreground window is elevated above FluxDesk user session; Windows UIPI will block simulated input");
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
    let privacy_guard: Arc<Mutex<Option<PrivacyScreenGuard>>> = Arc::new(Mutex::new(
        if params.initial_privacy_screen {
            PrivacyScreenGuard::activate(&state_dir, true).ok()
        } else {
            None
        },
    ));

    // Task A: Stream 0 writer (signaling, HostSelectProfile, StreamFailed, SessionPreempted, PointerModeChanged).
    let shutdown_s0w = Arc::clone(&shutdown);
    let session_id_preempt = params.session_id.clone();
    let mut preempt_rx = params.preempt_rx;
    let mut preempt_closed = false;
    let clean_ended_preempt = Arc::clone(&clean_ended);
    let s0_write_task = tokio::spawn(async move {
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
                            shutdown_s0w.store(true, Ordering::Relaxed);
                            break;
                        }
                        Err(_) => {
                            preempt_closed = true;
                        }
                    }
                }
                maybe_msg = ctrl_out_rx.recv() => {
                    let Some(msg) = maybe_msg else { break; };
                    if let Err(err) = write_frame(&mut ctrl_send, &msg).await {
                        warn!("host s0 ctrl write failed: {err:#}");
                        shutdown_s0w.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
    });

    // Task B: Stream 1 writer (CursorShape, Telemetry, ClipboardUpdate).
    let shutdown_s1w = Arc::clone(&shutdown);
    let s1_write_task = tokio::spawn(async move {
        while let Some(msg) = aux_out_rx.recv().await {
            if let Err(err) = write_frame(&mut aux_send, &msg).await {
                warn!("host s1 aux write failed: {err:#}");
                shutdown_s1w.store(true, Ordering::Relaxed);
                break;
            }
        }
    });

    // Task C: Stream 0 reader (Input, NackFrame, NackFrameRange, RequestKeyFrame, FallbackRequest, SwitchCompatMode, EndStream).
    let shutdown_s0r = Arc::clone(&shutdown);
    let clean_ended_s0r = Arc::clone(&clean_ended);
    let input_tx_s0 = input_tx.clone();
    let privacy_s0 = Arc::clone(&privacy_guard);
    let state_dir_s0 = state_dir.clone();
    let nack_ring_s0 = Arc::clone(&nack_ring);
    let enc_cmd_s0 = enc_cmd_tx.clone();
    let host_in_s0 = Arc::clone(&host_in_ev);
    let manual_q_s0 = Arc::clone(&manual_quality_override);
    let s0_read_task = tokio::spawn(async move {
        let mut last_idr_log_at = Instant::now() - Duration::from_secs(1);
        loop {
            match read_frame(&mut ctrl_recv).await {
                Ok(ControlMessage::Input(ev)) => {
                    host_in_s0.fetch_add(1, Ordering::Relaxed);
                    if let Ok(g) = privacy_s0.lock() {
                        if let Some(ref pg) = *g {
                            pg.feed_heartbeat();
                        }
                    }
                    let _ = input_tx_s0.send(HostInputCmd::Event(ev));
                }
                Ok(ControlMessage::RequestKeyFrame {
                    session_epoch,
                    last_good_frame_id,
                }) => {
                    if last_idr_log_at.elapsed() >= Duration::from_millis(500) {
                        last_idr_log_at = Instant::now();
                        info!(
                            "host received RequestKeyFrame: epoch={} last_good={:?}",
                            session_epoch, last_good_frame_id
                        );
                    }
                    let _ = enc_cmd_s0.send(HostEncoderCmd::ForceIdr);
                }
                Ok(ControlMessage::Rpsi {
                    reference_frame_id, ..
                }) => {
                    let _ = enc_cmd_s0.send(HostEncoderCmd::InvalidateAfterRef {
                        _reference_frame_id: reference_frame_id,
                    });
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
                    let _ = enc_cmd_s0.send(HostEncoderCmd::AdvanceTier {
                        session_epoch,
                        failed_tier,
                        reason,
                    });
                }
                Ok(ControlMessage::SwitchCompatMode { enable }) => {
                    info!("host received SwitchCompatMode: enable={enable}");
                    let _ = enc_cmd_s0.send(HostEncoderCmd::SwitchCompatMode { enable });
                }
                Ok(ControlMessage::SwitchDisplay { display_id }) => {
                    info!("host received SwitchDisplay: display_id={display_id}");
                    if display_id != "__virtual__" {
                        let _ = input_tx_s0.send(HostInputCmd::SetActiveDisplay(Some(display_id.clone())));
                    }
                    let _ = enc_cmd_s0.send(HostEncoderCmd::SwitchDisplay { display_id });
                }
                Ok(ControlMessage::NackFrame {
                    frame_id,
                    missing_bitmap,
                    ..
                }) => {
                    resend_nack_shards(&nack_ring_s0, &conn_nack, frame_id, 0, missing_bitmap);
                }
                Ok(ControlMessage::NackFrameRange {
                    frame_id,
                    base_shard_idx,
                    missing_bitmap,
                    ..
                }) => {
                    resend_nack_shards(
                        &nack_ring_s0,
                        &conn_nack,
                        frame_id,
                        base_shard_idx,
                        missing_bitmap,
                    );
                }
                Ok(ControlMessage::RequestStreamReconfig {
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                }) => {
                    manual_q_s0.store(true, Ordering::Relaxed);
                    let _ = enc_cmd_s0.send(HostEncoderCmd::ReconfigureResolution {
                        width,
                        height,
                        fps,
                        bitrate_kbps,
                        reset_abr: true,
                    });
                }
                Ok(ControlMessage::SendSas) => {
                    let _ = input_tx_s0.send(HostInputCmd::ReleaseAll);
                    if let Err(err) = dispatch_sas_native_or_ipc() {
                        warn!(
                            "SendSAS dispatch requires LocalSystem or running FluxDeskService ({err:#})"
                        );
                    }
                }
                Ok(ControlMessage::PrivacyScreenToggle { enabled }) => {
                    if let Ok(mut guard) = privacy_s0.lock() {
                        if enabled {
                            if guard.is_none() {
                                match PrivacyScreenGuard::activate(&state_dir_s0, true) {
                                    Ok(pg) => *guard = Some(pg),
                                    Err(err) => {
                                        warn!("failed to activate privacy screen: {err:#}")
                                    }
                                }
                            }
                        } else {
                            *guard = None;
                        }
                    }
                }
                Ok(ControlMessage::EndStream { .. }) => {
                    info!("host received EndStream from client");
                    clean_ended_s0r.store(true, Ordering::Relaxed);
                    shutdown_s0r.store(true, Ordering::Relaxed);
                    break;
                }
                Ok(_) => {}
                Err(err) => {
                    warn!("host s0 ctrl read ended: {err:#}");
                    shutdown_s0r.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        let _ = input_tx_s0.send(HostInputCmd::ReleaseAll);
    });

    // Task D: Stream 1 reader (ReceiverFeedback -> dynamic FEC + ABR; ClipboardUpdate).
    let initial_profile = params
        .tiers
        .first()
        .cloned()
        .expect("HostPipelineParams requires at least one negotiated tier");
    let shutdown_s1r = Arc::clone(&shutdown);
    let loss_s1r = Arc::clone(&live_loss_bps);
    let privacy_s1r = Arc::clone(&privacy_guard);
    let enc_cmd_s1 = enc_cmd_tx.clone();
    let host_clip_sink = ClipboardSink::default();
    let host_clip_hash = host_clip_sink.shared_hash();
    let (host_clip_tx, mut host_clip_rx) = mpsc::unbounded_channel::<ClipboardPayload>();
    let host_clip_watcher =
        spawn_clipboard_watcher_with_hash("host".to_string(), host_clip_tx, host_clip_hash);
    let aux_out_clip = aux_out_tx.clone();
    let session_id_clip = params.session_id.clone();
    let host_clip_fwd_task = tokio::spawn(async move {
        while let Some(payload) = host_clip_rx.recv().await {
            if aux_out_clip
                .send(ControlMessage::ClipboardUpdate {
                    session_id: session_id_clip.clone(),
                    payload,
                })
                .is_err()
            {
                break;
            }
        }
    });
    let s1_read_task = tokio::spawn(async move {
        let clip_sink = host_clip_sink;
        loop {
            match read_frame(&mut aux_recv).await {
                Ok(ControlMessage::ReceiverFeedback {
                    loss_rate_pct,
                    delay_gradient_us,
                    delivered_kbps,
                    ..
                }) => {
                    if let Ok(g) = privacy_s1r.lock() {
                        if let Some(ref pg) = *g {
                            pg.feed_heartbeat();
                        }
                    }
                    let loss_ratio = (loss_rate_pct / 100.0).clamp(0.0, 1.0);
                    loss_s1r.store((loss_ratio * 10_000.0).round() as u32, Ordering::Relaxed);
                    let _ = enc_cmd_s1.send(HostEncoderCmd::AbrFeedback {
                        loss_rate_pct,
                        delay_gradient_us,
                        delivered_kbps,
                    });
                }
                Ok(ControlMessage::ClipboardUpdate { payload, .. }) => {
                    clip_sink.apply(payload);
                }
                Ok(_) => {}
                Err(err) => {
                    warn!("host s1 aux read ended: {err:#}");
                    shutdown_s1r.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    });

    // Task E: QUIC Unreliable Datagram reader on Host for high-frequency relative & coalesced
    // absolute mouse motion.
    let shutdown_dg = Arc::clone(&shutdown);
    let input_tx_dg = input_tx.clone();
    let host_in_dg = Arc::clone(&host_in_ev);
    let dg_read_task = tokio::spawn(async move {
        while !shutdown_dg.load(Ordering::Relaxed) {
            match conn_dg_rx.read_datagram().await {
                Ok(bytes) => {
                    if let Some((dx, dy)) = decode_mouse_rel_datagram(&bytes) {
                        host_in_dg.fetch_add(1, Ordering::Relaxed);
                        let _ = input_tx_dg.send(HostInputCmd::Event(InputEvent::MouseMoveRel {
                            dx,
                            dy,
                        }));
                    } else if let Some((display_id, x, y)) = decode_mouse_abs_datagram(&bytes) {
                        host_in_dg.fetch_add(1, Ordering::Relaxed);
                        let _ = input_tx_dg.send(HostInputCmd::Event(InputEvent::MouseMoveAbs {
                            display_id,
                            x,
                            y,
                        }));
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Task F: Stream 2+ acceptor for paced background file transfers over the SAME QUIC connection.
    let shutdown_files = Arc::clone(&shutdown);
    let transfers_dir = params.transfers_dir;
    let peer_name_files = params.peer_name;
    let on_transfer = params.on_transfer;
    let file_accept_task = tokio::spawn(async move {
        while !shutdown_files.load(Ordering::Relaxed) {
            match conn_files.accept_bi().await {
                Ok((send, mut recv)) => {
                    let mut tag = [0u8; 1];
                    if recv.read_exact(&mut tag).await.is_err() {
                        continue;
                    }
                    if ReliableChannelKind::from_u8(tag[0])
                        == Some(ReliableChannelKind::FileTransfer)
                    {
                        let dir = transfers_dir.clone();
                        let pname = peer_name_files.clone();
                        let cb = Arc::clone(&on_transfer);
                        tokio::spawn(async move {
                            if let Err(err) =
                                receive_file_over_quic(send, recv, &dir, &pname, move |rec| cb(rec))
                                    .await
                            {
                                warn!("QUIC Stream 2+ file receive error: {err:#}");
                            }
                        });
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Host system audio loopback -> Opus -> QUIC Unreliable Datagram thread (when enabled).
    let audio_frame_ms = initial_profile.audio_opus_frame_ms;
    let audio_handle = if audio_frame_ms > 0 {
        let conn_audio = conn.clone();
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
                    let mut capturer = match create_default_audio_capturer(cfg) {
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
                                let _ = conn_audio.send_datagram(bytes::Bytes::from(dg));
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

    // Capture -> CSC -> Encode -> Packetize blocking thread.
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
    let rt_handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let _power_guard = HostPowerGuard::acquire("FluxDesk active remote desktop host session");
        if let Err(err) = run_host_capture_encode_loop(
            conn,
            rt_handle,
            session_id,
            tiers,
            host_caps,
            client_caps,
            client_decoders,
            spec,
            display_guard,
            input_tx_cap,
            route,
            active_epoch,
            live_loss_bps,
            host_in_ev,
            nack_ring,
            manual_quality_override,
            enc_cmd_rx,
            ctrl_out_tx,
            aux_out_tx,
            Arc::clone(&shutdown_cap),
            encoder_factory,
        ) {
            warn!("host capture/encode loop stopped: {err:#}");
        }
        shutdown_cap.store(true, Ordering::Relaxed);
        if let Ok(mut pg) = privacy_exit.lock() {
            *pg = None;
        }
        s0_write_task.abort();
        s1_write_task.abort();
        s0_read_task.abort();
        s1_read_task.abort();
        host_clip_watcher.abort();
        host_clip_fwd_task.abort();
        dg_read_task.abort();
        file_accept_task.abort();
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
        match (encoder_factory)(EncoderConfig {
            codec: candidate.codec,
            backend: candidate.host_backend,
            width: candidate.encode_width,
            height: candidate.encode_height,
            fps: u32::from(candidate.fps),
            bitrate_kbps: candidate.bitrate_kbps,
            hdr: candidate.hdr,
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
                info!(
                    "host activated tier {}/{} epoch={} {:?} ({} -> {}) {}x{}@{}fps",
                    idx + 1,
                    tiers.len(),
                    epoch,
                    candidate.codec,
                    backend_cli_name(candidate.host_backend),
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
    baseline_rtt_ms: Option<f32>,
    last_feedback_at: Instant,
}

impl HostAbrState {
    fn new(profile: &StreamProfile, route: RouteKind, now: Instant) -> Self {
        let max_kbps = profile.bitrate_kbps.max(3_000);
        let abr = AbrController::new(profile.bitrate_kbps, max_kbps, profile.fps);
        let last_decision = abr.current();
        Self {
            abr,
            last_decision,
            base_width: profile.encode_width,
            base_height: profile.encode_height,
            epoch_started_at: now,
            is_lan_direct: matches!(route, RouteKind::LanDirect),
            baseline_rtt_ms: None,
            last_feedback_at: now,
        }
    }

    fn reset(&mut self, profile: &StreamProfile, now: Instant) {
        let max_kbps = profile.bitrate_kbps.max(3_000);
        self.abr = AbrController::new(profile.bitrate_kbps, max_kbps, profile.fps);
        self.last_decision = self.abr.current();
        self.base_width = profile.encode_width;
        self.base_height = profile.encode_height;
        self.epoch_started_at = now;
        self.last_feedback_at = now;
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
        let inflated = rtt_ms > (base * 2.5).max(base + 30.0);
        let severe = rtt_ms > (base * 4.5).max(base + 75.0);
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

        // Keep epoch warmup guard intact before making rate/resolution adjustments.
        if now.duration_since(self.epoch_started_at) < ABR_EPOCH_WARMUP {
            return None;
        }

        // On clean LAN, ignore minor jitter unless packet loss or RTT spike indicates real stress.
        if self.is_lan_direct && loss_ratio < 0.02 && !rtt_inflated {
            return None;
        }

        // After manual bitrate/resolution override, allow smooth bitrate backoff on real packet loss
        // OR RTT bufferbloat, while protecting manually chosen resolution except in extreme collapse.
        let congestion_override = loss_ratio >= 0.02 || rtt_inflated;

        let effective_grad_us = if rtt_inflated {
            let excess_ms = (rtt_ms - base_rtt).max(10.0);
            let synth_grad = (excess_ms * 350.0).clamp(8_000.0, 60_000.0) as i32;
            delay_gradient_us.max(synth_grad)
        } else {
            delay_gradient_us
        };

        let bw_cap = if delivered_kbps >= 2_500 && (loss_ratio >= 0.015 || rtt_inflated) {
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
        if (congestion_override || !manual_override || next.bitrate_kbps > self.last_decision.bitrate_kbps)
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

#[allow(clippy::too_many_arguments)]
fn run_host_capture_encode_loop(
    conn: quinn::Connection,
    rt_handle: tokio::runtime::Handle,
    session_id: String,
    mut tiers: Vec<StreamProfile>,
    mut host_caps: NodeCapabilities,
    client_caps: NodeCapabilities,
    client_decoders: Vec<CodecCapability>,
    mut spec: StreamRequestSpec,
    #[allow(unused_variables, unused_assignments)] mut display_guard: Option<DisplaySessionGuard>,
    host_input_tx: std::sync::mpsc::Sender<HostInputCmd>,
    route: RouteKind,
    active_epoch: Arc<AtomicU32>,
    live_loss_bps: Arc<AtomicU32>,
    host_in_ev: Arc<AtomicU32>,
    nack_ring: Arc<Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>>,
    manual_quality_override: Arc<AtomicBool>,
    mut enc_cmd_rx: mpsc::UnboundedReceiver<HostEncoderCmd>,
    ctrl_out_tx: mpsc::UnboundedSender<ControlMessage>,
    aux_out_tx: mpsc::UnboundedSender<ControlMessage>,
    shutdown: Arc<AtomicBool>,
    encoder_factory: EncoderFactory,
) -> Result<()> {
    let _ = attach_thread_to_active_input_desktop();
    let mut current_tier_idx = 0usize;
    let mut negotiated = tiers[0].clone();
    let mut capturer = create_default_capturer(CaptureConfig {
        display_id: spec.display_id.clone(),
        target_fps: u32::from(negotiated.fps),
        capture_cursor_separately: true,
        allow_wgc_fallback: true,
    })?;

    let max_route_payload = match route {
        RouteKind::LanDirect => LAN_SAFE_PAYLOAD_BYTES,
        RouteKind::EasyTierP2p | RouteKind::EasyTierRelay | RouteKind::Offline => {
            EASYTIER_SAFE_PAYLOAD_BYTES
        }
    };
    let initial_payload = conn
        .max_datagram_size()
        .map(|m| m.saturating_sub(MEDIA_DATAGRAM_HEADER_LEN).min(max_route_payload))
        .unwrap_or(max_route_payload);
    let mut packetizer = MediaPacketizer::new(initial_payload);
    packetizer.set_session_epoch(active_epoch.load(Ordering::Relaxed));

    let mut encoder: Option<Box<dyn VideoEncoder>> = None;
    let mut need_idr = true;
    let mut last_idr_sent_at: Option<Instant> = None;
    let mut active_kf_cancel: Option<oneshot::Sender<()>> = None;
    let kf_in_flight = Arc::new(AtomicBool::new(false));
    let mut consecutive_encode_errors = 0u32;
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
        false,
        &ctrl_out_tx,
        &session_id,
        "initial encoder start",
    );
    let mut abr_state = HostAbrState::new(&negotiated, route, Instant::now());
    let mut last_rtt_poll_at = Instant::now();

    let mut last_frame: Option<fluxdesk_capture::CapturedFrame> = None;
    let mut has_unencoded_fresh = false;
    let mut last_encoded_at: Option<Instant> = None;
    let mut last_fresh_pts_us: u64 = 0;
    let mut last_frame_update_at = Instant::now();
    let mut last_idle_refine_at = Instant::now();
    let mut idle_refine_remaining: u8 = 0;
    const IDLE_REFINE_FRAMES: u8 = 3;
    const IDLE_REFINE_INTERVAL: Duration = Duration::from_millis(50);
    let mut sent_pts_ring: VecDeque<(u32, u64)> = VecDeque::with_capacity(64);
    let mut last_telemetry = Instant::now();
    let mut last_diag_log = Instant::now();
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

    while !shutdown.load(Ordering::Relaxed) {
        let mut pending_abr_res: Option<(u32, u32, u16, u32)> = None;
        let cur_rtt_ms = conn.rtt().as_secs_f32() * 1000.0;
        let (_, rtt_inflated_now, rtt_severe_now) = abr_state.update_rtt_baseline(cur_rtt_ms);
        let mut apply_abr_action = |action: Option<HostAbrAction>,
                                    encoder: &mut Option<Box<dyn VideoEncoder>>,
                                    negotiated: &mut StreamProfile| {
            match action {
                Some(HostAbrAction::Rate { bitrate_kbps, fps }) => {
                    negotiated.bitrate_kbps = bitrate_kbps;
                    negotiated.fps = fps;
                    if let Some(enc) = encoder.as_mut() {
                        if let Err(err) = enc.update_rate(bitrate_kbps, fps) {
                            warn!("host encoder update_rate failed: {err}");
                        }
                    }
                }
                Some(HostAbrAction::Resolution {
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                }) => {
                    pending_abr_res = Some((width, height, fps, bitrate_kbps));
                }
                None => {}
            }
        };

        while let Ok(cmd) = enc_cmd_rx.try_recv() {
            match cmd {
                HostEncoderCmd::ForceIdr | HostEncoderCmd::InvalidateAfterRef { .. } => {
                    // Wait at least 450ms between IDRs (or 650ms while a keyframe stream is actively
                    // transferring) so delayed PLIs never pile up back-to-back IDR streams.
                    let min_gap = if kf_in_flight.load(Ordering::Relaxed) {
                        Duration::from_millis(650)
                    } else {
                        Duration::from_millis(450)
                    };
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
                    apply_abr_action(act, &mut encoder, &mut negotiated);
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
                    let (aligned_w, aligned_h) = fit_within_bounds(
                        req_w,
                        req_h,
                        max_enc_w,
                        max_enc_h,
                    );
                    encoder = None;
                    match (encoder_factory)(EncoderConfig {
                        codec: negotiated.codec,
                        backend: negotiated.host_backend,
                        width: aligned_w,
                        height: aligned_h,
                        fps: u32::from(fps.max(15)),
                        bitrate_kbps,
                        hdr: negotiated.hdr,
                    }) {
                        Ok(next_enc) => {
                            encoder = Some(next_enc);
                            negotiated.encode_width = aligned_w;
                            negotiated.encode_height = aligned_h;
                            negotiated.fps = fps;
                            negotiated.bitrate_kbps = bitrate_kbps;
                            consecutive_encode_errors = 0;
                            let next_epoch = active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                            packetizer.set_session_epoch(next_epoch);
                            if let Ok(mut ring) = nack_ring.lock() {
                                ring.clear();
                            }
                            need_idr = true;
                            last_idr_sent_at = None;
                            if reset_abr {
                                abr_state.reset(&negotiated, Instant::now());
                            } else {
                                abr_state.epoch_started_at = Instant::now();
                            }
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
                                true,
                                &ctrl_out_tx,
                                &session_id,
                                &err.to_string(),
                            );
                            if !tiers_exhausted {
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
                        true,
                        &ctrl_out_tx,
                        &session_id,
                        &format!("{reason:?}"),
                    );
                    if !tiers_exhausted {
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
                            true,
                            &ctrl_out_tx,
                            &session_id,
                            "switch compat mode",
                        );
                        if !tiers_exhausted {
                            last_idr_sent_at = None;
                            abr_state.reset(&negotiated, Instant::now());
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
                        let _ = host_input_tx
                            .send(HostInputCmd::SetActiveDisplay(Some(resolved.clone())));
                        match create_default_capturer(CaptureConfig {
                            display_id: Some(resolved.clone()),
                            target_fps: u32::from(negotiated.fps),
                            capture_cursor_separately: true,
                            allow_wgc_fallback: true,
                        }) {
                            Ok(next_cap) => {
                                capturer = next_cap;
                                spec.display_id = Some(resolved.clone());
                                last_frame = None;
                                has_unencoded_fresh = false;
                                if let Some(disp) = host_caps
                                    .displays
                                    .iter()
                                    .find(|d| d.id.eq_ignore_ascii_case(resolved))
                                {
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
                                }
                                encoder = None;
                                if let Ok(next_enc) = (encoder_factory)(EncoderConfig {
                                    codec: negotiated.codec,
                                    backend: negotiated.host_backend,
                                    width: negotiated.encode_width,
                                    height: negotiated.encode_height,
                                    fps: u32::from(negotiated.fps.max(15)),
                                    bitrate_kbps: negotiated.bitrate_kbps,
                                    hdr: negotiated.hdr,
                                }) {
                                    encoder = Some(next_enc);
                                    let next_epoch = active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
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
                                }
                            }
                            Err(err) => {
                                warn!("host SwitchDisplay failed for {resolved}: {err:#}");
                            }
                        }
                    }
                }
            }
        }
        // Even if aux ReceiverFeedback is delayed on a saturated link, poll host QUIC RTT
        // every 250ms while inflated so Bufferbloat is throttled before queues grow into seconds.
        if (rtt_inflated_now || last_rtt_poll_at.elapsed() >= Duration::from_millis(500))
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
            apply_abr_action(act, &mut encoder, &mut negotiated);
        }

        if let Some((width, height, fps, bitrate_kbps)) = pending_abr_res {
            let (max_enc_w, max_enc_h) =
                active_encoder_bounds(&host_caps, &client_decoders, &negotiated);
            let (aligned_w, aligned_h) = fit_within_bounds(
                width,
                height,
                max_enc_w,
                max_enc_h,
            );
            encoder = None;
            match (encoder_factory)(EncoderConfig {
                codec: negotiated.codec,
                backend: negotiated.host_backend,
                width: aligned_w,
                height: aligned_h,
                fps: u32::from(fps.max(15)),
                bitrate_kbps,
                hdr: negotiated.hdr,
            }) {
                Ok(next_enc) => {
                    encoder = Some(next_enc);
                    negotiated.encode_width = aligned_w;
                    negotiated.encode_height = aligned_h;
                    negotiated.fps = fps;
                    negotiated.bitrate_kbps = bitrate_kbps;
                    consecutive_encode_errors = 0;
                    let next_epoch = active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                    packetizer.set_session_epoch(next_epoch);
                    if let Ok(mut ring) = nack_ring.lock() {
                        ring.clear();
                    }
                    need_idr = true;
                    last_idr_sent_at = None;
                    abr_state.epoch_started_at = Instant::now();
                    let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                        session_epoch: next_epoch,
                        profile: negotiated.clone(),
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
                        true,
                        &ctrl_out_tx,
                        &session_id,
                        &err.to_string(),
                    );
                    if !tiers_exhausted {
                        last_idr_sent_at = None;
                        abr_state.reset(&negotiated, Instant::now());
                    }
                }
            }
        }

        if tiers_exhausted {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        let t_cap0 = Instant::now();
        let cap_timeout_ms = 16;
        let tick = capturer.acquire_next(cap_timeout_ms)?;
        let cap_us = t_cap0.elapsed().as_micros() as u32;

        if let Some(shape) = tick.pointer_shape {
            let _ = aux_out_tx.send(ControlMessage::CursorShape(CursorShapeUpdate {
                shape_hash: shape.shape_hash,
                width: shape.width,
                height: shape.height,
                hotspot_x: shape.hotspot_x,
                hotspot_y: shape.hotspot_y,
                visible: shape.visible,
                rgba32: shape.rgba32,
            }));
        }
        if let Some(relative) = tick.pointer_locked_hint {
            let _ = ctrl_out_tx.send(ControlMessage::Input(InputEvent::PointerModeChanged {
                relative,
            }));
        }

        if let Some(fresh_frame) = tick.frame {
            last_fresh_pts_us = fresh_frame.pts_us();
            last_frame_update_at = Instant::now();
            last_idle_refine_at = last_frame_update_at;
            idle_refine_remaining = IDLE_REFINE_FRAMES;
            last_frame = Some(fresh_frame);
            has_unencoded_fresh = true;
            diag_cap = diag_cap.saturating_add(1);
            cap_samples.push(cap_us);
        }
        let base_interval = Duration::from_micros(900_000 / u64::from(negotiated.fps.max(15)));
        let target_frame_interval = if !matches!(route, RouteKind::LanDirect)
            && (rtt_severe_now || abr_state.is_rtt_severe(cur_rtt_ms))
        {
            // Temporarily slow frame submission (~22fps) when queue RTT spikes severely so
            // QUIC BBR drains tunnel buffers rapidly instead of adding fresh backlog.
            base_interval.max(Duration::from_millis(45))
        } else {
            base_interval
        };
        let pacing_ready =
            need_idr || last_encoded_at.is_none_or(|t| t.elapsed() >= target_frame_interval);
        let frame_to_encode = if has_unencoded_fresh && pacing_ready {
            has_unencoded_fresh = false;
            last_encoded_at = Some(Instant::now());
            last_frame.as_ref()
        } else if !has_unencoded_fresh {
            let should_refine = !need_idr
                && !rtt_inflated_now
                && !kf_in_flight.load(Ordering::Relaxed)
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
                last_encoded_at = Some(Instant::now());
                last_frame.as_ref()
            } else {
                None
            }
        } else {
            None
        };

        let t_enc0 = Instant::now();
        let Some(enc) = encoder.as_mut() else {
            continue;
        };
        // Clear need_idr immediately upon submitting force_idr=true so encoders with 1-frame
        // pipeline latency (AMF/QSV/NVENC) emit 1 IDR per RequestKeyFrame instead of 2.
        let submitted_idr = frame_to_encode.is_some() && need_idr;
        let encode_res = if let Some(frame) = frame_to_encode {
            if submitted_idr {
                need_idr = false;
                last_idr_sent_at = Some(Instant::now());
            }
            enc.encode(frame, submitted_idr)
        } else {
            enc.drain_pending()
        };

        let mut current = match encode_res {
            Ok(pkt) => pkt,
            Err(err) => {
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
                        true,
                        &ctrl_out_tx,
                        &session_id,
                        &err.to_string(),
                    );
                    if !tiers_exhausted {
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
            let total_enc_us = t_enc0.elapsed().as_micros() as u32;
            let pure_enc_us = total_enc_us.saturating_sub(pkt.convert_us);
            if pkt.convert_us > 0 {
                csc_samples.push(pkt.convert_us);
            }
            enc_samples.push(pure_enc_us);
            if pkt.is_keyframe {
                diag_idr = diag_idr.saturating_add(1);
                last_idr_sent_at = Some(Instant::now());
            }

            let t_pack0 = Instant::now();
            // Send ONLY keyframes over a single cancellable QUIC uni-stream; all P-frames travel
            // over paced datagrams with RS-FEC so stale delta frames never queue up in reliable
            // streams and cause multi-hundred-millisecond bufferbloat snowballs.
            if pkt.is_keyframe {
                let fid = packetizer.allocate_frame_id();
                let epoch_uni = active_epoch.load(Ordering::Relaxed);
                let ts_uni = (pkt.pts_us & 0xffff_ffff) as u32;
                let data_len = pkt.data.len();
                diag_max_idr_bytes = diag_max_idr_bytes.max(data_len);
                window_bytes_sent += data_len as u64;
                diag_send_ok = diag_send_ok.saturating_add(1);
                window_frames_sent = window_frames_sent.saturating_add(1);
                if sent_pts_ring.len() >= 64 {
                    sent_pts_ring.pop_front();
                }
                sent_pts_ring.push_back((fid, pkt.pts_us));
                if let Some(cancel_prev) = active_kf_cancel.take() {
                    let _ = cancel_prev.send(());
                }
                let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
                active_kf_cancel = Some(cancel_tx);
                kf_in_flight.store(true, Ordering::Relaxed);
                let kf_flag = Arc::clone(&kf_in_flight);
                let conn_uni = conn.clone();
                let data_uni = pkt.data;
                rt_handle.spawn(async move {
                    let res = send_video_frame_uni_cancellable(
                        &conn_uni,
                        epoch_uni,
                        fid,
                        ts_uni,
                        true,
                        &data_uni,
                        Some(cancel_rx),
                    )
                    .await;
                    kf_flag.store(false, Ordering::Relaxed);
                    if let Err(err) = res {
                        debug!(
                            "host uni keyframe send failed (epoch={epoch_uni} fid={fid}): {err:#}"
                        );
                    }
                });
                let pack_us = t_pack0.elapsed().as_micros() as u32;
                pack_samples.push(pack_us);
            } else {
                let mut effective_payload = max_route_payload;
                if let Some(max_dg) = conn.max_datagram_size() {
                    effective_payload = max_dg
                        .saturating_sub(MEDIA_DATAGRAM_HEADER_LEN)
                        .min(max_route_payload);
                    packetizer.set_max_payload_bytes(effective_payload);
                }
                let raw_loss = (live_loss_bps.load(Ordering::Relaxed) as f32) / 10_000.0;
                // Attach baseline RS-FEC on WAN frames (>= 4 shards) and on large LAN 4K frames
                // (>= 24 shards, < 256 shards) so single Wi-Fi / UDP socket drops recover in 0 ms
                // without triggering an IDR flush, while leaving small UI/cursor LAN frames at 0% overhead.
                let loss_rate = if !matches!(route, RouteKind::LanDirect) {
                    if pkt.data.len() >= effective_payload.saturating_mul(16) {
                        raw_loss.max(0.05)
                    } else if pkt.data.len() >= effective_payload.saturating_mul(4) {
                        raw_loss.max(0.03)
                    } else {
                        raw_loss
                    }
                } else if pkt.data.len() >= effective_payload.saturating_mul(24) {
                    raw_loss.max(0.025)
                } else {
                    raw_loss
                };
                let shards = packetizer.packetize_video_frame(
                    &pkt.data,
                    false,
                    (pkt.pts_us & 0xffff_ffff) as u32,
                    loss_rate,
                )?;
                diag_max_shards = diag_max_shards.max(shards.len());
                let pack_us = t_pack0.elapsed().as_micros() as u32;
                pack_samples.push(pack_us);

                let fid = packetizer.current_frame_id();
                if sent_pts_ring.len() >= 64 {
                    sent_pts_ring.pop_front();
                }
                sent_pts_ring.push_back((fid, pkt.pts_us));
                let (sent_all, sent_bytes) =
                    send_paced_frame_datagrams(&conn, &shards, matches!(route, RouteKind::LanDirect));
                window_bytes_sent += sent_bytes;
                if sent_all {
                    diag_send_ok = diag_send_ok.saturating_add(1);
                    window_frames_sent = window_frames_sent.saturating_add(1);
                } else {
                    diag_send_drop = diag_send_drop.saturating_add(1);
                }

                if let Ok(mut ring) = nack_ring.lock() {
                    if ring.len() >= NACK_RING_CAPACITY {
                        ring.pop_front();
                    }
                    ring.push_back((fid, shards));
                }
            }
            current = encoder
                .as_mut()
                .and_then(|enc| enc.drain_pending().ok().flatten());
        }

        let elapsed = last_telemetry.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f64().max(0.1);
            let measured_kbps = (((window_bytes_sent as f64) * 8.0) / (secs * 1000.0)) as u32;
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
                rtt_ms: conn.rtt().as_secs_f32() * 1000.0,
                loss_rate_pct: (live_loss_bps.load(Ordering::Relaxed) as f32) / 100.0,
                fec_recovery_pct: 0.0,
                bitrate_kbps: measured_kbps,
                fps: measured_fps,
                encoder_backend: backend_cli_name(negotiated.host_backend).to_string(),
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
                    "host pipeline stats (2s): tier={}/{} epoch={} cap={} enc={} idr={} max_idr_kb={} max_shards={} send_ok={} send_drop={} in_ev={} | cap={:.1}ms csc={:.1}ms enc={:.1}ms rtt={:.1}ms {}kbps {}fps",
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
            let _ = aux_out_tx.send(ControlMessage::Telemetry(stats));
        }
    }

    Ok(())
}

fn pace_wait_micros(us: u64) {
    if us == 0 {
        return;
    }
    let deadline = Instant::now() + Duration::from_micros(us);
    // Yield to Tokio QUIC I/O workers while avoiding Windows' 15.6 ms thread::sleep granularity.
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if deadline.duration_since(now) > Duration::from_micros(50) {
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
}

fn send_paced_frame_datagrams(
    conn: &quinn::Connection,
    shards: &[Vec<u8>],
    is_lan_direct: bool,
) -> (bool, u64) {
    let (batch_threshold, batch_size, step_us, max_batches): (usize, usize, u64, usize) =
        if is_lan_direct {
            (24, 12, 160, 18)
        } else {
            (8, 8, 450, 16)
        };
    let should_pace = shards.len() > batch_threshold;
    let mut sent_all = true;
    let mut bytes_sent = 0u64;
    let mut pace_batches = 0usize;

    for (idx, dg) in shards.iter().enumerate() {
        if should_pace && idx > 0 && idx % batch_size == 0 && pace_batches < max_batches {
            pace_batches += 1;
            pace_wait_micros(step_us);
        }
        bytes_sent += dg.len() as u64;
        if let Err(err) = conn.send_datagram(bytes::Bytes::copy_from_slice(dg)) {
            debug!("send_datagram backpressure drop: {err}");
            sent_all = false;
            break;
        }
    }
    (sent_all, bytes_sent)
}

fn spawn_client_decode_worker(
    route: RouteKind,
    decode_conn: quinn::Connection,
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
                            let sample = decode_conn.rtt().as_secs_f32() * 1000.0;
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
                let gap_timeout = decode_conn
                    .rtt()
                    .saturating_mul(2)
                    .clamp(Duration::from_millis(80), Duration::from_millis(220));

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
                                dec.flush();
                                if last_gap_idr_at.elapsed() >= Duration::from_millis(250) {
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
                                if let Some(dec) = decoder.as_mut() {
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
                                    dec.flush();
                                    if last_gap_idr_at.elapsed() >= Duration::from_millis(250) {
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
            host_backend: profile.host_backend,
            client_backend: profile.client_backend,
            rx_fps,
            render_fps,
            last_frame_age_ms,
            input_uipi_blocked,
            last_error,
        };
        if *state == next {
            false
        } else {
            *state = next;
            true
        }
    });
}

async fn run_batched_stream_writer(
    mut stream: quinn::SendStream,
    mut rx: mpsc::UnboundedReceiver<ControlMessage>,
    label: &'static str,
) {
    use tokio::io::AsyncWriteExt;
    while let Some(first) = rx.recv().await {
        let mut batch = Vec::new();
        if let Ok(bytes) = encode_frame(&first) {
            batch.extend_from_slice(&bytes);
        }
        while batch.len() < 32 * 1024 {
            match rx.try_recv() {
                Ok(msg) => {
                    if let Ok(bytes) = encode_frame(&msg) {
                        batch.extend_from_slice(&bytes);
                    }
                }
                Err(_) => break,
            }
        }
        if batch.is_empty() {
            continue;
        }
        if let Err(err) = stream.write_all(&batch).await {
            warn!("{label} write failed: {err:#}");
            break;
        }
        if let Err(err) = stream.flush().await {
            warn!("{label} flush failed: {err:#}");
            break;
        }
    }
}

/// Client-side streaming pipeline implementing an explicit FSM (`Negotiating` -> `ProbingFirstFrame`
/// -> `Streaming` <-> `Reconfiguring` -> `Error`), 3s first-frame watchdog, `session_epoch`
/// isolation, 5-error auto fallback, synchronous decoder teardown, and `StreamUiState` reporting.
pub fn spawn_client_media_pipeline(
    session: UnifiedQuicSession,
    params: ClientPipelineParams,
    mut input_rx: mpsc::UnboundedReceiver<InputEvent>,
    mut ctrl_cmd_rx: mpsc::UnboundedReceiver<ControlMessage>,
    mut clipboard_rx: mpsc::UnboundedReceiver<ClipboardPayload>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let conn = session.connection.clone();
        let ctrl_send = session.control_send;
        let mut ctrl_recv = session.control_recv;
        let aux_send = session.aux_send;
        let mut aux_recv = session.aux_recv;

        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<ClientDecodeCmd>(64);
        let (decode_ev_tx, mut decode_ev_rx) = mpsc::unbounded_channel::<ClientDecodeEvent>();
        let decode_thread = spawn_client_decode_worker(
            params.route,
            conn.clone(),
            Arc::clone(&params.hud_stats),
            Arc::clone(&params.frame_sink),
            Arc::clone(&params.decoder_factory),
            decode_rx,
            decode_ev_tx,
        );

        let is_wan = !matches!(params.route, RouteKind::LanDirect);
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
        let mut last_error: Option<String> = None;

        let clip_sink = ClipboardSink::default();
        let mut reassembler = FrameReassembler::new(active_epoch);
        let mut recovery = RecoveryScheduler::new();

        let started_at = Instant::now();
        let mut epoch_started_at = Instant::now();
        let mut last_frame_at = Instant::now();
        let mut has_rendered_in_epoch = false;
        let mut first_frame_deadline: Option<tokio::time::Instant> = None;
        let mut reconfig_deadline: Option<tokio::time::Instant> = None;

        let mut last_feedback_at = Instant::now();
        let mut last_pli_sent_at: Option<Instant> = None;
        let mut last_abs_mouse_sent = Instant::now() - Duration::from_millis(10);
        let mut pending_abs_mouse: Option<(u32, u16, u16)> = None;
        let mut abs_mouse_flush_deadline: Option<tokio::time::Instant> = None;
        const ABS_MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(3);
        let mut fps_window_start = Instant::now();
        let mut rx_window_frames: u16 = 0;
        let mut render_window_frames: u16 = 0;
        let mut current_rx_fps: u16 = 0;
        let mut current_render_fps: u16 = 0;
        let mut epoch_rx_dg: u64 = 0;
        let mut epoch_rx_frames: u64 = 0;
        let mut epoch_rx_idr_uni: u64 = 0;
        let mut epoch_rx_idr_dg: u64 = 0;

        let mut recovery_tick = tokio::time::interval(Duration::from_millis(30));
        let mut audio_tick =
            tokio::time::interval(Duration::from_millis(u64::from(audio_frame_ms.clamp(5, 20))));
        audio_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let (uni_kf_tx, mut uni_kf_rx) = mpsc::unbounded_channel::<UniVideoKeyframe>();
        let conn_uni_rx = conn.clone();
        let uni_recv_task = tokio::spawn(async move {
            loop {
                match conn_uni_rx.accept_uni().await {
                    Ok(recv) => {
                        let tx = uni_kf_tx.clone();
                        tokio::spawn(async move {
                            match recv_video_keyframe_uni(recv).await {
                                Ok(kf) => {
                                    let _ = tx.send(kf);
                                }
                                Err(err) => {
                                    debug!("client uni keyframe stream read ended: {err:#}");
                                }
                            }
                        });
                    }
                    Err(_) => break,
                }
            }
        });

        let (s0_in_tx, mut s0_in_rx) = mpsc::unbounded_channel::<anyhow::Result<ControlMessage>>();
        let s0_recv_task = tokio::spawn(async move {
            loop {
                let res = read_frame(&mut ctrl_recv).await;
                let is_err = res.is_err();
                if s0_in_tx.send(res).is_err() || is_err {
                    break;
                }
            }
        });
        let (s1_in_tx, mut s1_in_rx) = mpsc::unbounded_channel::<anyhow::Result<ControlMessage>>();
        let s1_recv_task = tokio::spawn(async move {
            loop {
                let res = read_frame(&mut aux_recv).await;
                let is_err = res.is_err();
                if s1_in_tx.send(res).is_err() || is_err {
                    break;
                }
            }
        });

        let (s0_out_tx, s0_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
        let s0_write_task = tokio::spawn(run_batched_stream_writer(
            ctrl_send,
            s0_out_rx,
            "client s0 ctrl",
        ));
        let (s1_out_tx, s1_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
        let s1_write_task = tokio::spawn(run_batched_stream_writer(
            aux_send,
            s1_out_rx,
            "client s1 aux",
        ));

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
            None,
        );
        let _ = decode_tx.send(ClientDecodeCmd::Reconfig {
            epoch: active_epoch,
            profile: current_profile.clone(),
        });

        info!(
            "client media pipeline started: session_id={} epoch={} codec={:?} {}x{}@{}fps route={:?}",
            params.session_id,
            active_epoch,
            current_profile.codec,
            current_profile.encode_width,
            current_profile.encode_height,
            current_profile.fps,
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

            tokio::select! {
                _ = abs_flush_sleep, if pending_abs_mouse.is_some() => {
                    abs_mouse_flush_deadline = None;
                    if let Some((display_id, x, y)) = pending_abs_mouse.take() {
                        last_abs_mouse_sent = Instant::now();
                        let ts = started_at.elapsed().as_micros() as u32;
                        let dg = encode_mouse_abs_datagram(active_epoch, display_id, x, y, ts);
                        let _ = conn.send_datagram(bytes::Bytes::copy_from_slice(&dg));
                    }
                }
                _ = ff_sleep, if phase == StreamPhase::ProbingFirstFrame && first_frame_deadline.is_some() => {
                    first_frame_deadline = None;
                    phase = StreamPhase::Reconfiguring;
                    reconfig_deadline = Some(tokio::time::Instant::now() + params.reconfig_timeout);
                    let (pending_cnt, pending_idr) = reassembler.pending_summary();
                    let msg = format!(
                        "first frame not rendered within {}ms on epoch {} (tier {}) [rx_dg={} rx_frames={} idr_uni={} idr_dg={} pending={} pending_idr={:?}]",
                        params.first_frame_timeout.as_millis(),
                        active_epoch,
                        current_profile.tier_index,
                        epoch_rx_dg,
                        epoch_rx_frames,
                        epoch_rx_idr_uni,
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
                        last_error.clone(),
                    );
                    if s0_out_tx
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
                                        last_error.clone(),
                                    );
                                    last_pli_sent_at = Some(Instant::now());
                                    let _ = s0_out_tx.send(ControlMessage::RequestKeyFrame {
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
                                        last_error.clone(),
                                    );
                                    if s0_out_tx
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
                            last_frame_at = Instant::now();
                            has_rendered_in_epoch = true;
                            render_window_frames = render_window_frames.saturating_add(1);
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
                                    None,
                                );
                            }
                        }
                        ClientDecodeEvent::RequestKeyFrame { epoch } => {
                            if epoch == active_epoch
                                && matches!(phase, StreamPhase::ProbingFirstFrame | StreamPhase::Streaming)
                                && can_send_pli(last_pli_sent_at, conn.rtt(), Instant::now())
                            {
                                last_pli_sent_at = Some(Instant::now());
                                let _ = s0_out_tx.send(ControlMessage::RequestKeyFrame {
                                    session_epoch: active_epoch,
                                    last_good_frame_id: reassembler.last_emitted_frame_id(),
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
                                last_error.clone(),
                            );
                            if s0_out_tx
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
                Some(kf) = uni_kf_rx.recv() => {
                    if kf.session_epoch != active_epoch {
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
                    epoch_rx_frames = epoch_rx_frames.saturating_add(1);
                    if kf.is_keyframe {
                        epoch_rx_idr_uni = epoch_rx_idr_uni.saturating_add(1);
                    }
                    rx_window_frames = rx_window_frames.saturating_add(1);
                    reassembler.note_external_frame(kf.frame_id, kf.is_keyframe, kf.data.len());
                    audio_jitter.update_video_pts(kf.capture_ts_us);
                    if let Err(err) = decode_tx.try_send(ClientDecodeCmd::Frame {
                        epoch: active_epoch,
                        frame_id: kf.frame_id,
                        is_keyframe: kf.is_keyframe,
                        capture_ts_us: kf.capture_ts_us,
                        data: kf.data,
                    }) {
                        warn!(
                            "client decode queue dropped uni video frame (epoch={active_epoch} fid={} kf={}): {err}",
                            kf.frame_id, kf.is_keyframe
                        );
                    }
                }
                dg = conn.read_datagram() => {
                    let bytes = match dg {
                        Ok(b) => b,
                        Err(err) => {
                            warn!("client media pipeline datagram rx closed: {err}");
                            if phase != StreamPhase::Error {
                                break;
                            }
                            continue;
                        }
                    };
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
                    if let Some(player) = audio_player.as_mut() {
                        player.set_muted(params.audio_muted.load(Ordering::Relaxed));
                        player.set_playback_rate(audio_jitter.playback_rate());
                        match audio_jitter.pop_next() {
                            AudioPop::Packet(pkt) => {
                                let _ = player.push_packet(&EncodedAudioPacket {
                                    pts_us: u64::from(pkt.pts_us),
                                    frame_ms: pkt.frame_ms,
                                    data: pkt.opus_payload,
                                });
                            }
                            AudioPop::Plc => {
                                let _ = player.push_plc();
                            }
                            AudioPop::Hold => {}
                        }
                    }
                }
                Some(ev) = input_rx.recv() => {
                    if phase != StreamPhase::Streaming && phase != StreamPhase::ProbingFirstFrame {
                        continue;
                    }
                    match ev {
                        InputEvent::MouseMoveRel { dx, dy } => {
                            let ts = started_at.elapsed().as_micros() as u32;
                            let dg = encode_mouse_rel_datagram(active_epoch, dx, dy, ts);
                            let _ = conn.send_datagram(bytes::Bytes::copy_from_slice(&dg));
                        }
                        InputEvent::MouseMoveAbs { display_id, x, y } => {
                            let now = Instant::now();
                            if now.duration_since(last_abs_mouse_sent) >= ABS_MOUSE_COALESCE_INTERVAL {
                                pending_abs_mouse = None;
                                abs_mouse_flush_deadline = None;
                                last_abs_mouse_sent = now;
                                let ts = started_at.elapsed().as_micros() as u32;
                                let dg = encode_mouse_abs_datagram(active_epoch, display_id, x, y, ts);
                                let _ = conn.send_datagram(bytes::Bytes::copy_from_slice(&dg));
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
                        ev @ InputEvent::MouseButtonAbs { .. } => {
                            // Atomic click carries exact fresher position on Stream 0; drop any
                            // older queued move datagram so it cannot arrive after the click.
                            pending_abs_mouse = None;
                            abs_mouse_flush_deadline = None;
                            if s0_out_tx.send(ControlMessage::Input(ev)).is_err() {
                                warn!("client s0 input queue closed");
                                break;
                            }
                        }
                        other => {
                            if let Some((display_id, x, y)) = pending_abs_mouse.take() {
                                abs_mouse_flush_deadline = None;
                                last_abs_mouse_sent = Instant::now();
                                let ts = started_at.elapsed().as_micros() as u32;
                                let dg = encode_mouse_abs_datagram(active_epoch, display_id, x, y, ts);
                                let _ = conn.send_datagram(bytes::Bytes::copy_from_slice(&dg));
                            }
                            if s0_out_tx.send(ControlMessage::Input(other)).is_err() {
                                warn!("client s0 input queue closed");
                                break;
                            }
                        }
                    }
                }
                Some(cmd) = ctrl_cmd_rx.recv() => {
                    let is_end = matches!(cmd, ControlMessage::EndStream { .. });
                    let is_compat = matches!(cmd, ControlMessage::SwitchCompatMode { .. });
                    if s0_out_tx.send(cmd).is_err() {
                        warn!("client s0 ctrl command queue closed");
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
                            None,
                        );
                    }
                }
                Some(payload) = clipboard_rx.recv() => {
                    let _ = s1_out_tx.send(ControlMessage::ClipboardUpdate {
                        session_id: params.session_id.clone(),
                        payload,
                    });
                }
                Some(s0_msg) = s0_in_rx.recv() => {
                    match s0_msg {
                        Ok(ControlMessage::HostSelectProfile {
                            session_epoch,
                            profile,
                        }) => {
                            if session_epoch < active_epoch {
                                debug!(
                                    "ignoring stale HostSelectProfile epoch={} (active={})",
                                    session_epoch, active_epoch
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
                            epoch_rx_idr_uni = 0;
                            epoch_rx_idr_dg = 0;
                            reassembler.set_active_epoch(active_epoch);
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
                                last_error.clone(),
                            );
                            let _ = decode_tx.send(ClientDecodeCmd::Reconfig {
                                epoch: active_epoch,
                                profile: profile.clone(),
                            });
                            info!(
                                "client applied HostSelectProfile epoch={} tier={} {:?} {}x{}@{}",
                                session_epoch,
                                profile.tier_index,
                                profile.codec,
                                profile.encode_width,
                                profile.encode_height,
                                profile.fps
                            );
                        }
                        Ok(ControlMessage::StreamFailed { reason, .. }) => {
                            warn!("host reported StreamFailed (tiers exhausted): {reason}");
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
                                last_error.clone(),
                            );
                        }
                        Ok(ControlMessage::SessionPreempted { by_device_name, .. }) => {
                            warn!("stream preempted by {by_device_name}");
                            params.preempted_flag.store(true, Ordering::Relaxed);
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
                                });
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!("client s0 ctrl read closed: {err:#}");
                            break;
                        }
                    }
                }
                Some(s1_msg) = s1_in_rx.recv() => {
                    match s1_msg {
                        Ok(ControlMessage::CursorShape(shape)) => (params.cursor_sink)(shape),
                        Ok(ControlMessage::ClipboardUpdate { payload, .. }) => {
                            clip_sink.apply(payload);
                        }
                        Ok(ControlMessage::Telemetry(mut t)) => {
                            let sample = conn.rtt().as_secs_f32() * 1000.0;
                            if let Ok(mut hud) = params.hud_stats.lock() {
                                t.rtt_ms = smooth_rtt_ms(hud.stats.rtt_ms, sample);
                                t.decode_p50_us = hud.local_decode_us;
                                t.render_p50_us = hud.local_render_us;
                                t.loss_rate_pct = hud.stats.loss_rate_pct;
                                t.fec_recovery_pct = hud.stats.fec_recovery_pct;
                                hud.route = Some(params.route);
                                hud.stats = t;
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!("client s1 aux read closed: {err:#}");
                            break;
                        }
                    }
                }
                _ = recovery_tick.tick() => {
                    let now = Instant::now();
                    let rtt = conn.rtt();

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
                        last_error.clone(),
                    );

                    if matches!(phase, StreamPhase::ProbingFirstFrame | StreamPhase::Streaming) {
                        if let Some((fid, base_shard_idx, bitmap)) =
                            reassembler.oldest_incomplete_frame_range(Duration::from_millis(25), now)
                        {
                            if let Some(action) = recovery.on_incomplete_frame_range(
                                active_epoch,
                                fid,
                                base_shard_idx,
                                bitmap,
                                reassembler.last_emitted_frame_id(),
                                rtt,
                                now,
                            ) {
                                match action {
                                    RecoveryAction::SendNack {
                                        session_epoch,
                                        frame_id,
                                        missing_bitmap,
                                    } => {
                                        let _ = s0_out_tx.send(ControlMessage::NackFrame {
                                            session_epoch,
                                            frame_id,
                                            missing_bitmap,
                                        });
                                    }
                                    RecoveryAction::SendNackRange {
                                        session_epoch,
                                        frame_id,
                                        base_shard_idx,
                                        missing_bitmap,
                                    } => {
                                        let _ = s0_out_tx.send(ControlMessage::NackFrameRange {
                                            session_epoch,
                                            frame_id,
                                            base_shard_idx,
                                            missing_bitmap,
                                        });
                                    }
                                    RecoveryAction::SendRpsi {
                                        session_epoch,
                                        reference_frame_id,
                                    } => {
                                        let _ = s0_out_tx.send(ControlMessage::Rpsi {
                                            session_epoch,
                                            reference_frame_id,
                                        });
                                    }
                                    RecoveryAction::RequestKeyFrame {
                                        session_epoch,
                                        last_good_frame_id,
                                    } => {
                                        if can_send_pli(last_pli_sent_at, rtt, now) {
                                            last_pli_sent_at = Some(now);
                                            let _ = s0_out_tx.send(ControlMessage::RequestKeyFrame {
                                                session_epoch,
                                                last_good_frame_id,
                                            });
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
                            }) = recovery.on_incomplete_frame(
                                active_epoch,
                                1,
                                0,
                                None,
                                rtt,
                                now,
                            ) {
                                if can_send_pli(last_pli_sent_at, rtt, now) {
                                    last_pli_sent_at = Some(now);
                                    let _ = s0_out_tx.send(ControlMessage::RequestKeyFrame {
                                        session_epoch,
                                        last_good_frame_id,
                                    });
                                }
                            }
                        }
                    }

                    if now.duration_since(last_feedback_at) >= Duration::from_millis(200) {
                        last_feedback_at = now;
                        let st = reassembler.take_window_stats();
                        if let Ok(mut hud) = params.hud_stats.lock() {
                            hud.stats.loss_rate_pct = st.loss_rate_pct;
                            hud.stats.fec_recovery_pct = st.fec_recovery_pct;
                            let sample = rtt.as_secs_f32() * 1000.0;
                            hud.stats.rtt_ms = smooth_rtt_ms(hud.stats.rtt_ms, sample);
                        }
                        let _ = s1_out_tx.send(ControlMessage::ReceiverFeedback {
                            loss_rate_pct: st.loss_rate_pct,
                            fec_recovery_pct: st.fec_recovery_pct,
                            delay_gradient_us: st.delay_gradient_us.round() as i32,
                            delivered_kbps: st.delivered_kbps,
                        });
                    }
                }
            }
        }
        drop(s0_out_tx);
        drop(s1_out_tx);
        let _ = tokio::time::timeout(Duration::from_millis(50), s0_write_task).await;
        s1_write_task.abort();
        let _ = decode_tx.send(ClientDecodeCmd::Destroy);
        drop(decode_tx);
        let _ = decode_thread.join();
        uni_recv_task.abort();
        s0_recv_task.abort();
        s1_recv_task.abort();
        params.ended.store(true, Ordering::Relaxed);
        info!(
            "client media pipeline exited: session_id={} preempted={}",
            params.session_id,
            params.preempted_flag.load(Ordering::Relaxed)
        );
    })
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

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use fluxdesk_proto::{DeviceIdentity, MediaCapabilities, RuntimeVersions};
    use tokio::sync::watch;

    use super::*;
    use crate::mux::{QuicPathProfile, QuicServer, connect_quic_session};

    struct TestQuicRig {
        _srv: QuicServer,
        _ep: quinn::Endpoint,
        host_sess: UnifiedQuicSession,
        client_sess: UnifiedQuicSession,
    }

    fn dummy_caps(id: &str) -> NodeCapabilities {
        NodeCapabilities {
            device_id: id.to_string(),
            hostname: "fsm-test".to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            quic_port: 0,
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
            audio_opus_frame_ms: 0,
            mtu: 1452,
        }
    }

    async fn setup_quic_rig() -> TestQuicRig {
        let host_id = DeviceIdentity::generate();
        let client_id = DeviceIdentity::generate();
        let host_caps = dummy_caps(host_id.device_id());
        let client_caps = dummy_caps(client_id.device_id());
        let (tx, rx) = oneshot::channel::<UnifiedQuicSession>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let srv = QuicServer::start(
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
        .expect("start QuicServer");
        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());
        let (ep, client_sess) = connect_quic_session(
            &client_id,
            Some(host_id.device_id().to_string()),
            addr,
            QuicPathProfile::LanDirect,
            client_caps,
            "fsm-net",
            "fsm-secret",
        )
        .await
        .expect("connect client session");
        let host_sess = rx.await.expect("accept host session");
        TestQuicRig {
            _srv: srv,
            _ep: ep,
            host_sess,
            client_sess,
        }
    }

    fn send_video_idr_datagrams(pkt: &mut MediaPacketizer, conn: &quinn::Connection, pts_us: u32) {
        let shards = pkt
            .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA], true, pts_us, 0.0)
            .expect("packetize test frame");
        for dg in shards {
            conn.send_datagram(bytes::Bytes::copy_from_slice(&dg))
                .expect("send video datagram");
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

        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);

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
        send_video_idr_datagrams(&mut pkt2, &rig.host_sess.connection, 100);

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

        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);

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
        send_video_idr_datagrams(&mut pkt2, &rig.host_sess.connection, 200);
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

        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);
        wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;

        let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt1.set_session_epoch(1);
        for i in 1..=5u32 {
            send_video_idr_datagrams(&mut pkt1, &rig.host_sess.connection, i * 10);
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
        send_video_idr_datagrams(&mut pkt2, &rig.host_sess.connection, 500);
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
                        DecodedVideoFrame::CpuNv12 { pts_us, .. } => pts_us,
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

        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);
        wait_for_phase(&mut ui_rx, StreamPhase::ProbingFirstFrame).await;

        let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt1.set_session_epoch(1);
        for i in 1..=5u32 {
            send_video_idr_datagrams(&mut pkt1, &rig.host_sess.connection, i * 10);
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
        send_video_idr_datagrams(&mut pkt1, &rig.host_sess.connection, 101);
        send_video_idr_datagrams(&mut pkt1, &rig.host_sess.connection, 102);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(rendered_pts.lock().unwrap().is_empty());

        // Now send genuine epoch=2 IDR frame.
        let mut pkt2 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt2.set_session_epoch(2);
        send_video_idr_datagrams(&mut pkt2, &rig.host_sess.connection, 200);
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

        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);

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
                    DecodedVideoFrame::CpuNv12 { pts_us, .. } => pts_us,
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

        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);

        // Drain initial epoch=1 keyframe request, render initial HW frame.
        let kf1 = rig.host_sess.recv_control().await.expect("recv initial RequestKeyFrame");
        assert!(matches!(kf1, ControlMessage::RequestKeyFrame { session_epoch: 1, .. }));
        let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt1.set_session_epoch(1);
        send_video_idr_datagrams(&mut pkt1, &rig.host_sess.connection, 100);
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
        send_video_idr_datagrams(&mut pkt2, &rig.host_sess.connection, 200);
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
                    DecodedVideoFrame::CpuNv12 { pts_us, .. } => pts_us,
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

        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);
        let _ = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");

        let mut pkt1 = MediaPacketizer::new(LAN_SAFE_PAYLOAD_BYTES);
        pkt1.set_session_epoch(1);
        send_video_idr_datagrams(&mut pkt1, &rig.host_sess.connection, 10);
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
        send_video_idr_datagrams(&mut pkt2, &rig.host_sess.connection, 20);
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

        // Once warmup elapses (>= 4s), bitrate ramps down first, then resolution steps 100% -> 75% (1440x810).
        let mut saw_rate_change = false;
        let mut saw_1440 = false;
        for step in 0..8 {
            let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 650);
            match abr.on_feedback(12.0, 10_000, 2_000, false, now) {
                Some(HostAbrAction::Rate { .. }) => saw_rate_change = true,
                Some(HostAbrAction::Resolution { width: 1440, height: 810, .. }) => {
                    saw_1440 = true;
                    break;
                }
                Some(other) => panic!("unexpected first resolution step: {other:?}"),
                None => {}
            }
        }
        assert!(saw_rate_change);
        assert!(saw_1440);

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

    #[tokio::test]
    async fn client_accepts_uni_stream_keyframe_and_drains_buffered_p_frames_without_gap() {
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
            "fsm-uni-kf".to_string(),
            Arc::new(move |frame| {
                let pts = match frame {
                    DecodedVideoFrame::CpuNv12 { pts_us, .. } => pts_us,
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
        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);

        let kf_req = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");
        assert!(matches!(kf_req, ControlMessage::RequestKeyFrame { session_epoch: 1, .. }));

        // Simulate P-frame #2 arriving via datagram BEFORE a large 300 KB uni-stream IDR #1 finishes.
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(1);
        let idr_fid = pkt.allocate_frame_id();
        assert_eq!(idr_fid, 1);

        let p2_dgs = pkt
            .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0xAA], false, 200, 0.0)
            .unwrap();
        for dg in p2_dgs {
            rig.host_sess
                .connection
                .send_datagram(bytes::Bytes::from(dg))
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;

        // Now deliver the 300 KB keyframe over an independent uni-stream.
        let large_idr = vec![0x42u8; 300 * 1024];
        send_video_keyframe_uni(&rig.host_sess.connection, 1, idr_fid, 100, &large_idr)
            .await
            .expect("send 300KB uni keyframe");

        // Follow with P-frame #3 via datagram.
        tokio::time::sleep(Duration::from_millis(25)).await;
        let p3_dgs = pkt
            .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0xBB], false, 300, 0.0)
            .unwrap();
        for dg in p3_dgs {
            rig.host_sess
                .connection
                .send_datagram(bytes::Bytes::from(dg))
                .unwrap();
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
            session_id: "fsm-uni-kf".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn client_midstream_uni_keyframe_after_datagram_p_frames_causes_zero_flush_or_idr() {
        let mut rig = setup_quic_rig().await;
        let tier = tier_profile(
            0,
            VideoCodec::Hevc,
            MediaBackend::FfmpegAmf,
            MediaBackend::FfmpegD3d11va,
        );
        let lifecycle = Arc::new(Mutex::new(Vec::<String>::new()));
        let lifecycle_cb = Arc::clone(&lifecycle);
        let factory: DecoderFactory = Arc::new(move |cfg| {
            Ok(Box::new(MockDecoder {
                id: 1,
                backend: cfg.backend,
                codec: cfg.codec,
                behavior: MockDecBehavior::OkFrame,
                lifecycle: Arc::clone(&lifecycle_cb),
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
            "fsm-midstream-uni-kf".to_string(),
            Arc::new(move |frame| {
                let pts = match frame {
                    DecodedVideoFrame::CpuNv12 { pts_us, .. } => pts_us,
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
        let handle = spawn_client_media_pipeline(rig.client_sess, params, in_rx, cmd_rx, clip_rx);

        // Consume initial RequestKeyFrame on epoch 1.
        let kf_req = rig.host_sess.recv_control().await.expect("initial RequestKeyFrame");
        assert!(matches!(kf_req, ControlMessage::RequestKeyFrame { session_epoch: 1, .. }));

        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(1);

        // Frame #1 (IDR) and #2 (P) establish active Streaming state.
        let f1 = pkt.allocate_frame_id();
        assert_eq!(f1, 1);
        send_video_keyframe_uni(&rig.host_sess.connection, 1, f1, 100, &[0x11; 8192])
            .await
            .unwrap();
        for dg in pkt
            .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0x02], false, 200, 0.0)
            .unwrap()
        {
            rig.host_sess.connection.send_datagram(bytes::Bytes::from(dg)).unwrap();
        }
        let st = wait_for_phase(&mut ui_rx, StreamPhase::Streaming).await;
        assert_eq!(st.session_epoch, 1);

        // Allocate mid-stream IDR #3, but send datagram P-frames #4 and #5 FIRST (35ms earlier).
        let f3 = pkt.allocate_frame_id();
        assert_eq!(f3, 3);
        for (ts, marker) in [(400u32, 0x04u8), (500u32, 0x05u8)] {
            for dg in pkt
                .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, marker], false, ts, 0.0)
                .unwrap()
            {
                rig.host_sess.connection.send_datagram(bytes::Bytes::from(dg)).unwrap();
            }
        }
        tokio::time::sleep(Duration::from_millis(35)).await;

        // Now uni-stream IDR #3 arrives, followed by P-frame #6.
        send_video_keyframe_uni(&rig.host_sess.connection, 1, f3, 300, &[0x33; 64 * 1024])
            .await
            .unwrap();
        for dg in pkt
            .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0x06], false, 600, 0.0)
            .unwrap()
        {
            rig.host_sess.connection.send_datagram(bytes::Bytes::from(dg)).unwrap();
        }

        // Also deliver a stale delayed uni-stream IDR #2 and confirm it is ignored before P-frame #7.
        send_video_keyframe_uni(&rig.host_sess.connection, 1, 2, 999, &[0x99; 4096])
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        for dg in pkt
            .packetize_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x02, 0x07], false, 700, 0.0)
            .unwrap()
        {
            rig.host_sess.connection.send_datagram(bytes::Bytes::from(dg)).unwrap();
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if rendered_pts.lock().unwrap().len() >= 7 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for 7 frames, got {:?}",
                *rendered_pts.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *rendered_pts.lock().unwrap(),
            vec![100, 200, 300, 400, 500, 600, 700]
        );

        // Confirm zero false RequestKeyFrame arrived on host control stream.
        let extra_ctrl = tokio::time::timeout(
            Duration::from_millis(120),
            rig.host_sess.recv_control(),
        )
        .await;
        assert!(
            extra_ctrl.is_err(),
            "expected zero false RequestKeyFrame during mid-stream uni IDR reorder, got {extra_ctrl:?}"
        );

        let _ = cmd_tx.send(ControlMessage::EndStream {
            session_id: "fsm-midstream-uni-kf".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }
}
