use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use fluxdesk_audio::{AudioCodecConfig, AudioPlayer, EncodedAudioPacket, create_default_audio_player};
use fluxdesk_media::{
    AudioJitterBuffer, AudioPop, FrameReassembler, RecoveryAction, RecoveryScheduler,
};
use fluxdesk_platform::{LOG_DISPLAY, LOG_SESSION, TimerResolutionGuard};
use fluxdesk_proto::{
    ClipboardPayload, ControlMessage, CursorShapeUpdate, FallbackReason, FastNackDatagram,
    FastPliDatagram, InputEvent, MediaDatagramHeader, MediaDatagramType, StreamProfile,
    TwccFeedbackDatagram, decode_audio_datagram, encode_fast_nack_datagram,
    encode_fast_pli_datagram, encode_frame, encode_media_hello, encode_media_ping,
    encode_mouse_abs_datagram, encode_mouse_rel_datagram, encode_mouse_wheel_datagram,
    encode_twcc_feedback_datagram, read_frame,
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::control::clipboard::ClipboardSink;
use crate::control::clipboard_tree::{ClipboardOutbound, ClipboardTreeReceiver};
use crate::mux::{ClientMediaChannel, ControlSession};
use crate::transport::RouteKind;

use super::client_decode::spawn_client_decode_worker;
use super::clipboard_bridge::spawn_dedicated_clipboard_channel_bridge;
use super::types::{
    ClientDecodeCmd, ClientDecodeEvent, ClientPipelineParams, StreamExitReason, StreamPhase,
    StreamUiState,
};
use super::{CLIENT_NETWORK_UNSTABLE_THRESHOLD, smooth_rtt_ms};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HeartbeatAction {
    Healthy,
    ProbeControl,
    TimedOut,
}

/// Evaluate client session liveness across UDP media and mTLS-TCP control channels.
/// When UDP media / MediaPong is actively flowing during `Streaming`, transient EasyTier TCP
/// stalls trigger proactive control Ping probes at `heartbeat_timeout / 2` and allow 2x grace
/// before declaring the session lost.
pub(super) fn evaluate_client_heartbeat(
    phase: StreamPhase,
    any_silence: Duration,
    ctrl_silence: Duration,
    udp_alive: bool,
    heartbeat_timeout: Duration,
) -> HeartbeatAction {
    if any_silence >= heartbeat_timeout {
        return HeartbeatAction::TimedOut;
    }
    if phase == StreamPhase::Streaming {
        let ctrl_fatal = if udp_alive {
            heartbeat_timeout.saturating_mul(2)
        } else {
            heartbeat_timeout
        };
        if ctrl_silence >= ctrl_fatal {
            return HeartbeatAction::TimedOut;
        }
        if udp_alive && ctrl_silence >= heartbeat_timeout / 2 {
            return HeartbeatAction::ProbeControl;
        }
    }
    HeartbeatAction::Healthy
}

const WHEEL_REDUNDANT_RESEND_DELAY: Duration = Duration::from_millis(12);
const WHEEL_REDUNDANT_QUEUE_CAP: usize = 16;

#[allow(clippy::too_many_arguments)]
fn flush_pending_wheel(
    pending_wheel: &mut Option<(i32, i32)>,
    wheel_flush_deadline: &mut Option<tokio::time::Instant>,
    last_wheel_sent: &mut Instant,
    wheel_resends: &mut VecDeque<(tokio::time::Instant, [u8; 36])>,
    active_epoch: u32,
    wheel_seq: &mut u32,
    started_at: Instant,
    media: &ClientMediaChannel,
) {
    let Some((acc_dx, acc_dy)) = pending_wheel.take() else {
        return;
    };
    *wheel_flush_deadline = None;
    *last_wheel_sent = Instant::now();
    let dx = acc_dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let dy = acc_dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    if dx == 0 && dy == 0 {
        return;
    }
    let seq = *wheel_seq;
    *wheel_seq = wheel_seq.wrapping_add(1).max(1);
    let ts = (started_at.elapsed().as_micros() & 0xffff_ffff) as u32;
    let dg = encode_mouse_wheel_datagram(active_epoch, seq, dx, dy, ts);
    let _ = media.try_send_datagram(&dg);
    // Schedule one spaced redundant copy (deduplicated by host `MouseWheelDedupFilter` via `seq`)
    // so scroll ticks survive transient UDP burst drops during full-screen scrolling.
    if wheel_resends.len() >= WHEEL_REDUNDANT_QUEUE_CAP {
        wheel_resends.pop_front();
    }
    wheel_resends.push_back((tokio::time::Instant::now() + WHEEL_REDUNDANT_RESEND_DELAY, dg));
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
        let shared_decode_us = Arc::new(AtomicU32::new(0));

        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<ClientDecodeCmd>(64);
        let (decode_ev_tx, mut decode_ev_rx) = mpsc::unbounded_channel::<ClientDecodeEvent>();
        let decode_thread = spawn_client_decode_worker(
            params.route,
            Arc::clone(&shared_rtt_us),
            Arc::clone(&shared_decode_us),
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
        let mut wheel_resends: VecDeque<(tokio::time::Instant, [u8; 36])> =
            VecDeque::with_capacity(WHEEL_REDUNDANT_QUEUE_CAP);
        let mut wheel_seq: u32 = 1;
        let mut last_epoch_resync_pli_at: Option<Instant> = None;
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
        let mut nack_tick = tokio::time::interval(Duration::from_millis(4));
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
            let wheel_resend_sleep = async {
                if let Some((deadline, _)) = wheel_resends.front() {
                    tokio::time::sleep_until(*deadline).await;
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
                    flush_pending_wheel(
                        &mut pending_wheel,
                        &mut wheel_flush_deadline,
                        &mut last_wheel_sent,
                        &mut wheel_resends,
                        active_epoch,
                        &mut wheel_seq,
                        started_at,
                        &media,
                    );
                }
                _ = wheel_resend_sleep, if !wheel_resends.is_empty() => {
                    let now_tick = tokio::time::Instant::now();
                    while wheel_resends.front().is_some_and(|(dl, _)| *dl <= now_tick) {
                        if let Some((_, dg)) = wheel_resends.pop_front() {
                            let _ = media.try_send_datagram(&dg);
                        }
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
                            if hdr.session_epoch > active_epoch
                                && phase != StreamPhase::Error
                                && last_epoch_resync_pli_at
                                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
                            {
                                last_epoch_resync_pli_at = Some(Instant::now());
                                info!(
                                    target: LOG_DISPLAY,
                                    "client detected host epoch {} > active {} via MediaPong; requesting profile resync",
                                    hdr.session_epoch,
                                    active_epoch
                                );
                                let _ = media.try_send_datagram(&encode_fast_pli_datagram(
                                    FastPliDatagram {
                                        session_epoch: active_epoch,
                                        last_good_frame_id: None,
                                    },
                                ));
                            }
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
                                flush_pending_wheel(
                                    &mut pending_wheel,
                                    &mut wheel_flush_deadline,
                                    &mut last_wheel_sent,
                                    &mut wheel_resends,
                                    active_epoch,
                                    &mut wheel_seq,
                                    started_at,
                                    &media,
                                );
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
                            flush_pending_wheel(
                                &mut pending_wheel,
                                &mut wheel_flush_deadline,
                                &mut last_wheel_sent,
                                &mut wheel_resends,
                                active_epoch,
                                &mut wheel_seq,
                                started_at,
                                &media,
                            );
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
                            flush_pending_wheel(
                                &mut pending_wheel,
                                &mut wheel_flush_deadline,
                                &mut last_wheel_sent,
                                &mut wheel_resends,
                                active_epoch,
                                &mut wheel_seq,
                                started_at,
                                &media,
                            );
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
                        let min_age = (rtt / 2).clamp(Duration::from_millis(5), Duration::from_millis(18));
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
                        let udp_alive = last_pong_at.is_some_and(|t| {
                            now.saturating_duration_since(t) < Duration::from_secs(3)
                        }) || (has_rendered_in_epoch
                            && now.saturating_duration_since(last_video_rx_at)
                                < Duration::from_secs(2));
                        match evaluate_client_heartbeat(
                            phase,
                            any_silence,
                            ctrl_silence,
                            udp_alive,
                            params.heartbeat_timeout,
                        ) {
                            HeartbeatAction::TimedOut => {
                                warn!(
                                    target: LOG_SESSION,
                                    "client heartbeat timed out (any_silence={:.1}s ctrl_silence={:.1}s udp_alive={}); marking connection lost",
                                    any_silence.as_secs_f32(),
                                    ctrl_silence.as_secs_f32(),
                                    udp_alive
                                );
                                network_lost_msg = Some("网络心跳超时");
                                break;
                            }
                            HeartbeatAction::ProbeControl => {
                                if now.duration_since(last_ctrl_ping_at) >= Duration::from_secs(2) {
                                    last_ctrl_ping_at = now;
                                    let nonce = ctrl_ping_nonce;
                                    ctrl_ping_nonce = ctrl_ping_nonce.wrapping_add(1).max(1);
                                    let sent_at_ms = started_at.elapsed().as_millis() as i64;
                                    if ctrl_out_tx
                                        .send(ControlMessage::Ping { nonce, sent_at_ms })
                                        .is_err()
                                    {
                                        warn!(target: LOG_SESSION, "client control probe Ping send failed");
                                        break;
                                    }
                                }
                            }
                            HeartbeatAction::Healthy => {}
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
                        let decode_p50_us = shared_decode_us.load(Ordering::Relaxed);
                        let mut render_p50_us = 0u32;
                        if let Ok(mut hud) = params.hud_stats.lock() {
                            hud.stats.loss_rate_pct = st.loss_rate_pct;
                            hud.stats.fec_recovery_pct = st.fec_recovery_pct;
                            render_p50_us = hud.local_render_us;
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
                            decode_p50_us,
                            render_p50_us,
                        });
                        let _ = media.try_send_datagram(&twcc);
                        if ctrl_out_tx
                            .send(ControlMessage::ReceiverFeedback {
                                loss_rate_pct: st.loss_rate_pct,
                                fec_recovery_pct: st.fec_recovery_pct,
                                delay_gradient_us: st.delay_gradient_us.round() as i32,
                                delivered_kbps: st.delivered_kbps,
                                decode_p50_us,
                                render_p50_us,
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

fn can_send_pli(last_sent: Option<Instant>, rtt: Duration, now: Instant) -> bool {
    let cooldown = Duration::from_millis(450)
        .max(rtt.saturating_mul(2))
        .min(Duration::from_millis(900));
    last_sent.is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown)
}
