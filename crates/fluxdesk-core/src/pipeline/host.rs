use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fluxdesk_audio::{AudioCodecConfig, create_default_audio_capturer_with_clock};
use fluxdesk_input::{KeyMappingMode, create_default_injector};
use fluxdesk_media::{MediaPacer, PacerPriority};
use fluxdesk_platform::{
    HostPowerGuard, LOG_DISPLAY, LOG_INPUT, LOG_NETWORK, LOG_SESSION, LOG_TRANSFER,
    PrivacyScreenGuard, TimerResolutionGuard, attach_thread_to_active_input_desktop,
    dispatch_sas_native_or_ipc, is_foreground_window_uipi_blocked, is_secure_desktop_active,
};
use fluxdesk_proto::{
    ControlMessage, InputEvent, MediaDatagramHeader, MediaDatagramType, decode_fast_nack_datagram,
    decode_fast_pli_datagram, decode_mouse_abs_datagram_stamped, decode_mouse_rel_datagram,
    decode_mouse_wheel_datagram, decode_twcc_feedback_datagram, encode_audio_datagram,
    encode_media_pong, encode_wire_send_ts, read_frame, stamp_transport_seq, stamp_wire_send_ts,
    write_frame,
};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::control::clipboard::{
    ClipboardSink, set_clipboard_sync_enabled, spawn_clipboard_watcher_controlled,
};
use crate::control::clipboard_tree::{ClipboardOutbound, ClipboardTreeReceiver};
use crate::mux::{ControlSession, HostMediaChannel};
use crate::transport::RouteKind;

use super::clipboard_bridge::spawn_dedicated_clipboard_channel_bridge;
use super::host_capture::run_host_capture_encode_loop;
use super::types::{HostEncoderCmd, HostInputCmd, HostPipelineParams};
use super::{NACK_RING_CAPACITY, WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS};

/// Cross-thread wake signal driving the dedicated high-precision OS pacer thread without
/// Tokio timer-wheel jitter.
pub(super) struct PacerSignal {
    notified: Mutex<bool>,
    cv: Condvar,
}

impl PacerSignal {
    pub(super) fn new() -> Self {
        Self {
            notified: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    pub(super) fn notify_one(&self) {
        if let Ok(mut pending) = self.notified.lock() {
            *pending = true;
            self.cv.notify_one();
        }
    }

    pub(super) fn wait_timeout(&self, dur: Duration) {
        let Ok(mut pending) = self.notified.lock() else {
            return;
        };
        if *pending {
            *pending = false;
            return;
        }
        if let Ok((mut guard, _)) = self.cv.wait_timeout(pending, dur) {
            *guard = false;
        }
    }
}

fn resend_nack_shards(
    nack_ring: &Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>,
    pacer: &Mutex<MediaPacer>,
    pacer_notify: &PacerSignal,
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
pub(super) struct MouseAbsReorderFilter {
    last: Option<(u32, u32, Instant)>,
}

impl MouseAbsReorderFilter {
    pub(super) fn accept(&mut self, epoch: u32, ts_us: u32, now: Instant) -> bool {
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

/// Deduplicates UDP `MouseWheel` datagrams by `(session_epoch, seq)` across a 64-packet sliding
/// window without dropping valid slightly reordered additive wheel ticks.
#[derive(Debug, Default)]
pub(super) struct MouseWheelDedupFilter {
    state: Option<(u32, u32, u64, Instant)>,
}

impl MouseWheelDedupFilter {
    pub(super) fn accept(&mut self, epoch: u32, seq: u32, now: Instant) -> bool {
        let Some((last_epoch, max_seq, mask, last_at)) = self.state else {
            self.state = Some((epoch, seq, 1u64, now));
            return true;
        };
        if epoch != last_epoch
            || now.saturating_duration_since(last_at) >= MOUSE_ABS_REORDER_IDLE_RESET
        {
            self.state = Some((epoch, seq, 1u64, now));
            return true;
        }
        let diff = seq.wrapping_sub(max_seq) as i32;
        if diff == 0 {
            return false;
        }
        if diff > 0 {
            let shift = diff as u32;
            let next_mask = if shift >= 64 {
                1u64
            } else {
                (mask << shift) | 1u64
            };
            self.state = Some((epoch, seq, next_mask, now));
            return true;
        }
        let back = (-diff) as u32;
        if back >= 64 {
            return false;
        }
        let bit = 1u64 << back;
        if (mask & bit) != 0 {
            return false;
        }
        self.state = Some((epoch, max_seq, mask | bit, now));
        true
    }
}

const CONGESTION_FEEDBACK_LOSS_BPS_THRESHOLD: u16 = 400;
const CONGESTION_FEEDBACK_DEDUP_WINDOW_MS: u64 = 1_500;
const CONGESTION_FEEDBACK_RING_CAP: usize = 12;

#[derive(Debug, Clone, Copy)]
struct CongestionFeedbackRecord {
    at_ms: u64,
    from_tcp: bool,
    loss_bps: u16,
    delay_gradient_us: i32,
    delivered_kbps: u32,
    matched: bool,
}

/// Pairs UDP `TwccFeedback` and TCP `ReceiverFeedback` congestion reports (`loss >= 4%`)
/// carrying identical window metrics so dropped UDP feedback during loss bursts still reaches
/// ABR reliably over TCP without double-counting when both channels arrive.
#[derive(Debug, Default)]
pub(super) struct CongestionFeedbackDeduper {
    last_udp_ms: u64,
    recent: VecDeque<CongestionFeedbackRecord>,
}

impl CongestionFeedbackDeduper {
    fn prune(&mut self, now_ms: u64) {
        while self
            .recent
            .front()
            .is_some_and(|r| now_ms.saturating_sub(r.at_ms) > CONGESTION_FEEDBACK_DEDUP_WINDOW_MS)
        {
            self.recent.pop_front();
        }
    }

    fn record_congested(
        &mut self,
        now_ms: u64,
        from_tcp: bool,
        loss_bps: u16,
        delay_gradient_us: i32,
        delivered_kbps: u32,
    ) -> bool {
        if let Some(existing) = self.recent.iter_mut().find(|r| {
            !r.matched
                && r.from_tcp != from_tcp
                && r.loss_bps == loss_bps
                && r.delay_gradient_us == delay_gradient_us
                && r.delivered_kbps == delivered_kbps
        }) {
            existing.matched = true;
            return false;
        }
        if self.recent.len() >= CONGESTION_FEEDBACK_RING_CAP {
            self.recent.pop_front();
        }
        self.recent.push_back(CongestionFeedbackRecord {
            at_ms: now_ms,
            from_tcp,
            loss_bps,
            delay_gradient_us,
            delivered_kbps,
            matched: false,
        });
        true
    }

    pub(super) fn accept_udp(
        &mut self,
        now_ms: u64,
        loss_bps: u16,
        delay_gradient_us: i32,
        delivered_kbps: u32,
    ) -> bool {
        self.last_udp_ms = now_ms;
        self.prune(now_ms);
        if loss_bps < CONGESTION_FEEDBACK_LOSS_BPS_THRESHOLD {
            return true;
        }
        self.record_congested(now_ms, false, loss_bps, delay_gradient_us, delivered_kbps)
    }

    pub(super) fn accept_tcp(
        &mut self,
        now_ms: u64,
        loss_bps: u16,
        delay_gradient_us: i32,
        delivered_kbps: u32,
    ) -> bool {
        self.prune(now_ms);
        if loss_bps >= CONGESTION_FEEDBACK_LOSS_BPS_THRESHOLD {
            return self.record_congested(
                now_ms,
                true,
                loss_bps,
                delay_gradient_us,
                delivered_kbps,
            );
        }
        self.last_udp_ms == 0 || now_ms.saturating_sub(self.last_udp_ms) >= 1_000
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
    let pacer_notify = Arc::new(PacerSignal::new());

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
    let feedback_dedup = Arc::new(Mutex::new(CongestionFeedbackDeduper::default()));
    let feedback_dedup_tr = Arc::clone(&feedback_dedup);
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
                    let _ = enc_cmd_tr.send(HostEncoderCmd::ForceIdr {
                        requested_epoch: session_epoch,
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
                Ok(ControlMessage::SetQualityMode { mode }) => {
                    info!(target: LOG_DISPLAY, "host received SetQualityMode: mode={mode:?}");
                    manual_q_tr.store(false, Ordering::Relaxed);
                    let _ = enc_cmd_tr.send(HostEncoderCmd::SetQualityMode { mode });
                }
                Ok(ControlMessage::ReceiverFeedback {
                    loss_rate_pct,
                    delay_gradient_us,
                    delivered_kbps,
                    decode_p50_us,
                    render_p50_us,
                    ..
                }) => {
                    if let Ok(g) = privacy_tr.lock() {
                        if let Some(ref pg) = *g {
                            pg.feed_heartbeat();
                        }
                    }
                    let loss_bps = (loss_rate_pct * 100.0).round().clamp(0.0, 10_000.0) as u16;
                    let now_ms = (feedback_epoch_origin.elapsed().as_millis() as u64).max(1);
                    let forward_to_abr = feedback_dedup_tr
                        .lock()
                        .map(|mut d| {
                            d.accept_tcp(now_ms, loss_bps, delay_gradient_us, delivered_kbps)
                        })
                        .unwrap_or(false);
                    if forward_to_abr {
                        loss_tr.store(u32::from(loss_bps), Ordering::Relaxed);
                        let _ = enc_cmd_tr.send(HostEncoderCmd::AbrFeedback {
                            loss_rate_pct,
                            delay_gradient_us,
                            delivered_kbps,
                            decode_p50_us,
                            render_p50_us,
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
    let feedback_dedup_udp = Arc::clone(&feedback_dedup);
    let last_client_activity_udp = Arc::clone(&last_client_activity_ms);
    let epoch_udp = Arc::clone(&active_epoch);
    let media_tx_pong = media_tx.clone();
    let udp_read_task = tokio::spawn(async move {
        let mut mouse_abs_filter = MouseAbsReorderFilter::default();
        let mut mouse_wheel_filter = MouseWheelDedupFilter::default();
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
            } else if let Some((dg_epoch, seq, dx, dy, _ts_us)) =
                decode_mouse_wheel_datagram(&bytes)
            {
                if mouse_wheel_filter.accept(dg_epoch, seq, Instant::now()) {
                    host_in_udp.fetch_add(1, Ordering::Relaxed);
                    let _ = input_tx_udp
                        .send(HostInputCmd::Event(InputEvent::MouseWheel { dx, dy }));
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
                let _ = enc_cmd_udp.send(HostEncoderCmd::ForceIdr {
                    requested_epoch: pli.session_epoch,
                });
            } else if let Some(twcc) = decode_twcc_feedback_datagram(&bytes) {
                let now_ms = (feedback_epoch_origin.elapsed().as_millis() as u64).max(1);
                let loss_rate_pct = (f32::from(twcc.loss_rate_bps)) / 100.0;
                loss_udp.store(u32::from(twcc.loss_rate_bps), Ordering::Relaxed);
                if twcc.rtt_us >= 500 && twcc.rtt_us <= 2_000_000 {
                    rtt_udp.store(twcc.rtt_us, Ordering::Relaxed);
                }
                let forward_to_abr = feedback_dedup_udp
                    .lock()
                    .map(|mut d| {
                        d.accept_udp(
                            now_ms,
                            twcc.loss_rate_bps,
                            twcc.delay_gradient_us,
                            twcc.delivered_kbps,
                        )
                    })
                    .unwrap_or(true);
                if forward_to_abr {
                    let _ = enc_cmd_udp.send(HostEncoderCmd::AbrFeedback {
                        loss_rate_pct,
                        delay_gradient_us: twcc.delay_gradient_us,
                        delivered_kbps: twcc.delivered_kbps,
                        decode_p50_us: twcc.decode_p50_us,
                        render_p50_us: twcc.render_p50_us,
                    });
                }
            } else if let Ok(hdr) = MediaDatagramHeader::decode(&bytes) {
                if hdr.packet_type() == Some(MediaDatagramType::MediaPing) {
                    let pong = encode_media_pong(
                        epoch_udp.load(Ordering::Relaxed),
                        hdr.frame_id,
                        hdr.capture_ts_us,
                    );
                    let _ = media_tx_pong.try_send_datagram(&pong);
                }
            }
        }
    });

    // Dedicated high-precision OS thread for microsecond UDP pacing (Urgent > Retransmit > Video).
    // Avoids Tokio's 1ms timer-wheel jitter so tokens are never lost to wake overshoot and
    // wire_send_ts delay-gradient readings stay clean.
    let shutdown_pacer = Arc::clone(&shutdown);
    let pacer_drain = Arc::clone(&pacer);
    let pacer_notify_drain = Arc::clone(&pacer_notify);
    let media_tx_pacer = media_tx.clone();
    let pacer_thread = std::thread::Builder::new()
        .name("fluxdesk-host-pacer".to_string())
        .spawn(move || {
            let _timer_guard = TimerResolutionGuard::acquire();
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
                                        Some(
                                            MediaDatagramType::VideoData
                                                | MediaDatagramType::VideoFec
                                        )
                                    )
                                {
                                    let pkt_epoch =
                                        u32::from_le_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
                                    if pkt_epoch != last_stamped_epoch {
                                        last_stamped_epoch = pkt_epoch;
                                        wire_transport_seq = 1;
                                    }
                                    stamp_transport_seq(&mut pkt, wire_transport_seq);
                                    wire_transport_seq = wire_transport_seq.wrapping_add(1).max(1);
                                    let wire_ts = encode_wire_send_ts(
                                        pacer_origin.elapsed().as_micros() as u64,
                                    );
                                    stamp_wire_send_ts(&mut pkt, wire_ts);
                                }
                            }
                            PacerPriority::Retransmit => {
                                // Retransmitted shards are excluded from first-transmission
                                // sequence loss tracking and GCC wire-departure delay gradient.
                                stamp_transport_seq(&mut pkt, 0);
                                stamp_wire_send_ts(&mut pkt, 0);
                            }
                            PacerPriority::Urgent => {}
                        }
                        if matches!(media_tx_pacer.try_send_datagram(&pkt), Ok(false))
                            && media_tx_pacer.peer_ready()
                        {
                            // Socket send buffer temporarily full (WouldBlock): brief yield + retry.
                            std::thread::yield_now();
                            let _ = media_tx_pacer.try_send_datagram(&pkt);
                        }
                    }
                    continue;
                }
                match next_wait.flatten() {
                    Some(delay) => {
                        let deadline = Instant::now() + delay;
                        if delay > Duration::from_micros(600) {
                            let sleep_dur = delay
                                .saturating_sub(Duration::from_micros(450))
                                .min(Duration::from_millis(2));
                            pacer_notify_drain.wait_timeout(sleep_dur);
                        }
                        // Finish sub-millisecond tail with bounded yield/spin so token refill
                        // hits exact target interval without overshooting into max_burst_bytes.
                        while !shutdown_pacer.load(Ordering::Relaxed) && Instant::now() < deadline {
                            let has_urgent = pacer_drain
                                .lock()
                                .map(|mut p| p.next_wakeup(Instant::now()) <= Some(Instant::now()))
                                .unwrap_or(true);
                            if has_urgent {
                                break;
                            }
                            std::thread::yield_now();
                        }
                    }
                    None => {
                        pacer_notify_drain.wait_timeout(Duration::from_millis(20));
                    }
                }
            }
        })
        .ok();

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
    let pacer_notify_shutdown = Arc::clone(&pacer_notify);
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
        pacer_notify_shutdown.notify_one();
        if let Some(handle) = pacer_thread {
            let _ = handle.join();
        }
        if let Some(Ok(handle)) = audio_handle {
            let _ = handle.join();
        }
        if let Some(handle) = input_thread {
            let _ = handle.join();
        }
        on_exit(clean_ended_exit.load(Ordering::Relaxed));
    });
}
