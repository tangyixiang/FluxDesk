use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use fluxdesk_capture::{CaptureConfig, create_default_capturer_with_clock};
use fluxdesk_codec::{EncoderConfig, MediaError, VideoEncoder, backend_cli_name};
use fluxdesk_media::{
    EASYTIER_SAFE_PAYLOAD_BYTES, LAN_SAFE_PAYLOAD_BYTES, MediaPacer, MediaPacketizer,
    compute_fec_overhead_ratio, min_bitrate_for_route,
};
use fluxdesk_platform::{
    DisplayManager, DisplaySessionGuard, LOG_DISPLAY, PrivacyScreenGuard,
    attach_thread_to_active_input_desktop,
};
use fluxdesk_proto::{
    CodecCapability, ControlMessage, CursorShapeUpdate, FallbackReason, InputEvent, MediaBackend,
    NodeCapabilities, OsKind, StreamProfile, StreamQualityMode, StreamRequestSpec, TelemetryStats,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::mux::HostMediaSender;
use crate::negotiation::{build_profile_ladder, fit_within_bounds};
use crate::transport::RouteKind;

use super::abr::{HostAbrAction, HostAbrState};
use super::host::PacerSignal;
use super::types::{EncoderFactory, HostEncoderCmd, HostInputCmd};
use super::{
    CONSECUTIVE_ERROR_FALLBACK_THRESHOLD, DIRECT_P2P_SAFE_PAYLOAD_BYTES, NACK_RING_CAPACITY,
    NACK_RING_MAX_BYTES, WAN_TUNNEL_BOOTSTRAP_BITRATE_KBPS,
};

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

fn resolve_nonzero_bound(enc_max: u32, dec_max: u32, default_cap: u32) -> u32 {
    match (enc_max, dec_max) {
        (0, 0) => default_cap,
        (e, 0) => e,
        (0, d) => d,
        (e, d) => e.min(d),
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
        resolve_nonzero_bound(enc_max.0, dec_max.0, 7680).max(640),
        resolve_nonzero_bound(enc_max.1, dec_max.1, 4320).max(360),
    )
}

struct CaptureMailbox {
    latest_frame: Option<fluxdesk_capture::CapturedFrame>,
    latest_cap_us: u32,
    cap_count: u32,
    fresh: bool,
    enc_output_ready: bool,
    reconfig_req: Option<CaptureConfig>,
    reconfig_done_gen: u64,
    recover_req: bool,
    recover_done_gen: u64,
    recover_last_ok: bool,
    closed: bool,
}

fn quality_mode_to_u8(mode: StreamQualityMode) -> u8 {
    match mode {
        StreamQualityMode::Auto => 0,
        StreamQualityMode::Smooth => 1,
        StreamQualityMode::Sharp => 2,
    }
}

fn quality_mode_from_u8(code: u8) -> StreamQualityMode {
    match code {
        1 => StreamQualityMode::Smooth,
        2 => StreamQualityMode::Sharp,
        _ => StreamQualityMode::Auto,
    }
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
pub(super) fn run_host_capture_encode_loop(
    media_tx: HostMediaSender,
    pacer: Arc<Mutex<MediaPacer>>,
    pacer_notify: Arc<PacerSignal>,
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

    // Decoupled capture mailbox + thread: capture initializes in parallel with the hardware
    // encoder, never blocks on encoding, emits cursor updates immediately, and uses
    // triple-buffered GPU staging textures to avoid frame races.
    let capture_mailbox = Arc::new((
        Mutex::new(CaptureMailbox {
            latest_frame: None,
            latest_cap_us: 0,
            cap_count: 0,
            fresh: false,
            enc_output_ready: false,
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
    let active_quality_mode = Arc::new(AtomicU8::new(quality_mode_to_u8(StreamQualityMode::Auto)));
    // Single wrapping point guarantees every created or recreated encoder instance receives both
    // the async output wakeup callback (macOS VideoToolbox) and the active quality RC profile.
    let encoder_factory: EncoderFactory = {
        let inner = encoder_factory;
        let mb = Arc::clone(&capture_mailbox);
        let qm = Arc::clone(&active_quality_mode);
        Arc::new(move |cfg| {
            let mut enc = (inner)(cfg)?;
            let mb_cb = Arc::clone(&mb);
            enc.set_output_notifier(Some(Arc::new(move || {
                let (lock, cvar) = &*mb_cb;
                if let Ok(mut g) = lock.lock() {
                    g.enc_output_ready = true;
                    cvar.notify_one();
                }
            })));
            let mode = quality_mode_from_u8(qm.load(Ordering::Relaxed));
            if let Err(err) = enc.set_quality_mode(mode) {
                warn!("host encoder initial set_quality_mode({mode:?}) failed: {err}");
            }
            Ok(enc)
        })
    };
    let (cap_init_tx, cap_init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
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
                let (lock, cvar) = &*mb;
                let initial_capturer = match create_default_capturer_with_clock(
                    active_cap_cfg.clone(),
                    session_clock,
                ) {
                    Ok(cap) => {
                        let _ = cap_init_tx.send(Ok(()));
                        cap
                    }
                    Err(err) => {
                        let _ = cap_init_tx.send(Err(err));
                        if let Ok(mut g) = lock.lock() {
                            g.closed = true;
                            cvar.notify_all();
                        }
                        return;
                    }
                };
                let mut capturer = Some(initial_capturer);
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
    let mut last_epoch_resync_at: Option<Instant> = None;
    let mut same_tier_first_frame_retries: u8 = 0;
    let mut has_encoded_idr_in_epoch = false;
    let mut recovery_idr_rate_active = false;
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
    match cap_init_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            drop(encoder);
            if let Some(handle) = capture_thread {
                let _ = handle.join();
            }
            return Err(err);
        }
        Err(_) => {
            drop(encoder);
            if let Some(handle) = capture_thread {
                let _ = handle.join();
            }
            anyhow::bail!("host capture thread exited during initialization");
        }
    }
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
    const IDLE_REFINE_INTERVAL: Duration = Duration::from_millis(25);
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
    let mut diag_pacer_skip: u32 = 0;
    let mut pacer_skip_marked_pts: Option<u64> = None;
    let mut diag_max_shards: usize = 0;
    let mut diag_max_idr_bytes: usize = 0;
    let mut cap_samples = Vec::with_capacity(64);
    let mut csc_samples = Vec::with_capacity(64);
    let mut enc_samples = Vec::with_capacity(64);
    let mut pack_samples = Vec::with_capacity(64);
    let mut window_bytes_sent: u64 = 0;
    let mut window_frames_sent: u16 = 0;
    let mut last_measured_kbps: u32 = 0;
    let mut tx_rate_window_start = Instant::now();
    let mut tx_rate_window_bytes: u64 = 0;
    let mut recent_tx_kbps: u32 = 0;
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
                                pending_abr_res: &mut Option<(u32, u32, u16, u32)>,
                                idr_rate_active: bool,
                                effective_wan_now: bool| {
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
                        let prev_wire_kbps = negotiated.bitrate_kbps;
                        let wire_dropped = bitrate_kbps < prev_wire_kbps;
                        if wire_dropped {
                            abr_state.note_live_wire_backoff(prev_wire_kbps, now);
                        }
                        negotiated.bitrate_kbps = bitrate_kbps;
                        if let Ok(mut p) = pacer.lock() {
                            p.set_target_bitrate_kbps(bitrate_kbps);
                        }
                        // On a congestion-driven wire backoff, push the lowered encoder target
                        // immediately instead of letting the hardware encoder overshoot for 1-2s.
                        if wire_dropped && !idr_rate_active {
                            let next_enc_kbps = abr_state.encoder_bitrate_for_wire_budget(
                                bitrate_kbps,
                                effective_wan_now,
                                cur_rtt_ms,
                            );
                            if next_enc_kbps < abr_state.applied_enc_bitrate_kbps() {
                                if let Some(enc) = encoder.as_mut() {
                                    if enc.update_rate(next_enc_kbps, negotiated.fps).is_ok() {
                                        abr_state.mark_encoder_rate_applied(next_enc_kbps, now);
                                    }
                                }
                            }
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
                HostEncoderCmd::ForceIdr { requested_epoch } => {
                    let cur_epoch = active_epoch.load(Ordering::Relaxed);
                    if requested_epoch > cur_epoch {
                        continue;
                    }
                    if requested_epoch < cur_epoch {
                        if last_epoch_resync_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
                        {
                            last_epoch_resync_at = Some(Instant::now());
                            info!(
                                target: LOG_DISPLAY,
                                "host resyncing stale client epoch {} -> {} by resending HostSelectProfile",
                                requested_epoch, cur_epoch
                            );
                            let mut profile_to_send = negotiated.clone();
                            profile_to_send.fps = encoder_configured_fps;
                            let _ = ctrl_out_tx.send(ControlMessage::HostSelectProfile {
                                session_epoch: cur_epoch,
                                profile: profile_to_send,
                            });
                        }
                        continue;
                    }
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
                    decode_p50_us,
                    render_p50_us,
                } => {
                    let act = abr_state.on_feedback_with_telemetry(
                        loss_rate_pct,
                        delay_gradient_us,
                        delivered_kbps,
                        cur_rtt_ms,
                        decode_p50_us,
                        render_p50_us,
                        manual_quality_override.load(Ordering::Relaxed),
                        Instant::now(),
                    );
                    let effective_wan_now =
                        is_wan && !(direct_udp_promoted && media_tx.is_direct_lan_active());
                    apply_abr_action(
                        act,
                        &mut abr_state,
                        &mut encoder,
                        &mut negotiated,
                        encoder_configured_fps,
                        &mut pending_abr_res,
                        recovery_idr_rate_active,
                        effective_wan_now,
                    );
                }
                HostEncoderCmd::SetQualityMode { mode } => {
                    active_quality_mode.store(quality_mode_to_u8(mode), Ordering::Relaxed);
                    let act = abr_state.set_quality_mode(mode, Instant::now());
                    if let Some(enc) = encoder.as_mut() {
                        if let Err(err) = enc.set_quality_mode(mode) {
                            warn!("host live set_quality_mode({mode:?}) failed: {err}");
                        }
                    }
                    info!(target: LOG_DISPLAY, "host quality mode updated: {mode:?}");
                    let effective_wan_now =
                        is_wan && !(direct_udp_promoted && media_tx.is_direct_lan_active());
                    apply_abr_action(
                        act,
                        &mut abr_state,
                        &mut encoder,
                        &mut negotiated,
                        encoder_configured_fps,
                        &mut pending_abr_res,
                        recovery_idr_rate_active,
                        effective_wan_now,
                    );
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
                            let effective_wan_now =
                                is_wan && !(direct_udp_promoted && media_tx.is_direct_lan_active());
                            let enc_rate = abr_state.encoder_bitrate_for_wire_budget(
                                effective_bitrate,
                                effective_wan_now,
                                cur_rtt_ms,
                            );
                            if enc.update_rate(enc_rate, effective_fps).is_ok() {
                                negotiated.bitrate_kbps = effective_bitrate;
                                if let Ok(mut p) = pacer.lock() {
                                    p.set_target_bitrate_kbps(effective_bitrate);
                                }
                                need_idr = true;
                                last_idr_sent_at = None;
                                recovery_idr_rate_active = false;
                                let now_upd = Instant::now();
                                if reset_abr {
                                    desired_fps = effective_fps;
                                    desired_bitrate_kbps = effective_bitrate;
                                    pending_abr_res = None;
                                    pli_storm_window.clear();
                                    last_pli_backoff_at = None;
                                    abr_state.reset(&negotiated, now_upd);
                                }
                                abr_state.mark_encoder_rate_applied(enc_rate, now_upd);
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
                            has_encoded_idr_in_epoch = false;
                            recovery_idr_rate_active = false;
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
                                same_tier_first_frame_retries = 0;
                                has_encoded_idr_in_epoch = false;
                                recovery_idr_rate_active = false;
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
                                    has_encoded_idr_in_epoch = false;
                                    recovery_idr_rate_active = false;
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
                    let network_bound_timeout = matches!(reason, FallbackReason::FirstFrameTimeout)
                        && has_encoded_idr_in_epoch
                        && same_tier_first_frame_retries == 0
                        && ((is_wan && !direct_udp_promoted)
                            || live_loss_bps.load(Ordering::Relaxed) >= 500
                            || !media_tx.peer_ready());
                    let (next_tier, retry_cap_kbps) = if network_bound_timeout {
                        same_tier_first_frame_retries = 1;
                        let safe_wire = (negotiated.bitrate_kbps / 2).clamp(2_500, 4_500);
                        warn!(
                            target: LOG_DISPLAY,
                            "FirstFrameTimeout on epoch {} tier {} appears network-bound (direct_udp={} loss={:.1}% peer_ready={}); retrying same tier at {}kbps",
                            cur_epoch,
                            current_tier_idx,
                            direct_udp_promoted,
                            (live_loss_bps.load(Ordering::Relaxed) as f32) / 100.0,
                            media_tx.peer_ready(),
                            safe_wire
                        );
                        (current_tier_idx, Some(safe_wire))
                    } else {
                        (current_tier_idx + 1, None)
                    };
                    reconfig_rollback = None;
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
                        retry_cap_kbps,
                        true,
                        &ctrl_out_tx,
                        &session_id,
                        &format!("{reason:?}"),
                    );
                    if !tiers_exhausted {
                        if let Some(cap) = retry_cap_kbps {
                            negotiated.bitrate_kbps = negotiated.bitrate_kbps.min(cap);
                        } else {
                            same_tier_first_frame_retries = 0;
                        }
                        if let Ok(mut p) = pacer.lock() {
                            p.set_target_bitrate_kbps(negotiated.bitrate_kbps);
                            p.clear_video();
                        }
                        has_encoded_idr_in_epoch = false;
                        recovery_idr_rate_active = false;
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
                            same_tier_first_frame_retries = 0;
                            has_encoded_idr_in_epoch = false;
                            recovery_idr_rate_active = false;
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
                            same_tier_first_frame_retries = 0;
                            has_encoded_idr_in_epoch = false;
                            recovery_idr_rate_active = false;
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
                                    has_encoded_idr_in_epoch = false;
                                    recovery_idr_rate_active = false;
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
                            has_encoded_idr_in_epoch = false;
                            recovery_idr_rate_active = false;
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
                    let effective_wan_after = is_wan && !direct_lan;
                    let restored_enc_kbps = abr_state.encoder_bitrate_for_wire_budget(
                        restored_kbps,
                        effective_wan_after,
                        cur_rtt_ms,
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
                    if restored_enc_kbps != abr_state.applied_enc_bitrate_kbps() {
                        if let Some(enc) = encoder.as_mut().filter(|e| e.supports_dynamic_rate()) {
                            if let Err(err) = enc.update_rate(restored_enc_kbps, negotiated.fps) {
                                warn!("host encoder direct-UDP restore update_rate failed: {err}");
                            } else {
                                abr_state.mark_encoder_rate_applied(restored_enc_kbps, now_promote);
                                recovery_idr_rate_active = false;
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
                        "host media path hot-upgraded to direct UDP {} (payload={}B, wire {} -> {}kbps enc={}kbps)",
                        if direct_lan { "LAN" } else { "P2P" },
                        payload,
                        prev_kbps,
                        restored_kbps,
                        restored_enc_kbps
                    );
                } else {
                    packetizer.set_max_payload_bytes(EASYTIER_SAFE_PAYLOAD_BYTES);
                    if let Ok(mut p) = pacer.lock() {
                        p.set_wan_mode(true);
                    }
                    abr_state.on_direct_udp_reverted();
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
            apply_abr_action(
                act,
                &mut abr_state,
                &mut encoder,
                &mut negotiated,
                encoder_configured_fps,
                &mut pending_abr_res,
                recovery_idr_rate_active,
                effective_wan,
            );
        }

        if let Some((width, height, fps, bitrate_kbps)) = pending_abr_res {
            let (max_enc_w, max_enc_h) =
                active_encoder_bounds(&host_caps, &client_decoders, &negotiated);
            let (aligned_w, aligned_h) = fit_within_bounds(width, height, max_enc_w, max_enc_h);
            let bitrate_only = aligned_w == negotiated.encode_width
                && aligned_h == negotiated.encode_height
                && fps == encoder_configured_fps;
            let enc_bitrate_kbps = abr_state.encoder_bitrate_for_wire_budget(
                bitrate_kbps,
                effective_wan,
                cur_rtt_ms,
            );
            encoder = None;
            match (encoder_factory)(EncoderConfig {
                codec: negotiated.codec,
                backend: negotiated.host_backend,
                width: aligned_w,
                height: aligned_h,
                fps: u32::from(fps.max(15)),
                bitrate_kbps: enc_bitrate_kbps,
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
                    has_encoded_idr_in_epoch = false;
                    recovery_idr_rate_active = false;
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
                    abr_state.note_encoder_recreated(enc_bitrate_kbps, Instant::now());
                    info!(
                        target: LOG_DISPLAY,
                        "host ABR encoder recreated: epoch={} bitrate_only={} {}x{}@{}fps wire={}kbps enc={}kbps",
                        target_epoch,
                        bitrate_only,
                        aligned_w,
                        aligned_h,
                        encoder_configured_fps,
                        bitrate_kbps,
                        enc_bitrate_kbps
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
                        same_tier_first_frame_retries = 0;
                        has_encoded_idr_in_epoch = false;
                        recovery_idr_rate_active = false;
                        last_idr_sent_at = None;
                        abr_state.reset(&negotiated, Instant::now());
                    }
                }
            }
        }

        // Level-triggered encoder bitrate reconciliation: partition wire budget into video
        // bitrate + FEC parity so encoded video + FEC never exceeds the pacer drain budget.
        let target_enc_kbps = abr_state.encoder_bitrate_for_wire_budget(
            negotiated.bitrate_kbps,
            effective_wan,
            cur_rtt_ms,
        );
        if !recovery_idr_rate_active {
            if let Some(enc) = encoder.as_mut().filter(|e| e.supports_dynamic_rate()) {
                let now = Instant::now();
                if abr_state.should_update_encoder_rate(target_enc_kbps, now) {
                    if let Err(err) = enc.update_rate(target_enc_kbps, negotiated.fps) {
                        warn!("host encoder deferred update_rate failed: {err}");
                    } else {
                        abr_state.mark_encoder_rate_applied(target_enc_kbps, now);
                    }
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

        let (pulled_frame, pulled_cap_us, pulled_cap_count, pulled_enc_ready) = {
            let (lock, cvar) = &*capture_mailbox;
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            if !guard.enc_output_ready {
                if !guard.fresh && !has_unencoded_fresh && (!need_idr || last_frame.is_none()) {
                    let wait_dur = wait_until_slot.max(Duration::from_millis(8));
                    if let Ok((g, _)) = cvar.wait_timeout(guard, wait_dur) {
                        guard = g;
                    } else {
                        break;
                    }
                } else if !wait_until_slot.is_zero() {
                    let wait_dur = wait_until_slot.min(Duration::from_millis(4));
                    if let Ok((g, _)) = cvar.wait_timeout(guard, wait_dur) {
                        guard = g;
                    } else {
                        break;
                    }
                }
            }
            let enc_ready = std::mem::take(&mut guard.enc_output_ready);
            let cnt = guard.cap_count;
            guard.cap_count = 0;
            let cap_us = guard.latest_cap_us;
            let frame = if guard.fresh {
                guard.fresh = false;
                guard.latest_frame.take()
            } else {
                None
            };
            (frame, cap_us, cnt, enc_ready)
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
            pacer_skip_marked_pts = None;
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
                if has_unencoded_fresh && pacing_ready && pacer_skip_marked_pts != Some(last_fresh_pts_us) {
                    pacer_skip_marked_pts = Some(last_fresh_pts_us);
                    diag_pacer_skip = diag_pacer_skip.saturating_add(1);
                }
                if !pulled_enc_ready {
                    let (lock, cvar) = &*capture_mailbox;
                    if let Ok(guard) = lock.lock() {
                        if !guard.enc_output_ready {
                            let _ = cvar.wait_timeout(guard, Duration::from_millis(2));
                        }
                    }
                }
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
                // On WAN mid-stream recovery IDRs (never the initial startup IDR and never LAN),
                // temporarily cap the single-frame keyframe rate so PLI recovery stays compact
                // and reassemblable instead of flooding WAN with a 280-340 KB burst.
                if enc.supports_dynamic_rate() && effective_wan && has_encoded_idr_in_epoch {
                    let compact_idr_kbps = wan_recovery_idr_bitrate_kbps(
                        target_enc_kbps,
                        live_loss_bps.load(Ordering::Relaxed),
                        pli_storm_window.len(),
                    );
                    if compact_idr_kbps < abr_state.applied_enc_bitrate_kbps()
                        && enc.update_rate(compact_idr_kbps, negotiated.fps).is_ok()
                    {
                        recovery_idr_rate_active = true;
                    }
                }
            } else if recovery_idr_rate_active && enc.supports_dynamic_rate() {
                if enc.update_rate(target_enc_kbps, negotiated.fps).is_ok() {
                    abr_state.mark_encoder_rate_applied(target_enc_kbps, Instant::now());
                }
                recovery_idr_rate_active = false;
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
                        same_tier_first_frame_retries = 0;
                        has_encoded_idr_in_epoch = false;
                        recovery_idr_rate_active = false;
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
                has_encoded_idr_in_epoch = true;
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
                    let supports_live = encoder
                        .as_ref()
                        .is_none_or(|e| e.supports_dynamic_rate());
                    if abr_state.should_suppress_pli_storm_backoff(
                        supports_live,
                        negotiated.bitrate_kbps,
                        now_idr,
                    ) {
                        info!(
                            target: LOG_DISPLAY,
                            "host PLI storm ({} requests/2s with {}KB IDR) suppressed: ABR already backed off wire within 2s (current={} kbps)",
                            pli_storm_window.len(),
                            pkt.data.len() / 1024,
                            negotiated.bitrate_kbps
                        );
                        last_pli_backoff_at = Some(now_idr);
                        pli_storm_window.clear();
                    } else {
                        let floor = min_bitrate_for_route(
                            negotiated.encode_width,
                            negotiated.encode_height,
                            !is_wan,
                        );
                        let next_kbps = ((negotiated.bitrate_kbps as f32) * 0.75)
                            .round() as u32;
                        let clamped_kbps = next_kbps.max(floor);
                        if clamped_kbps < negotiated.bitrate_kbps {
                            let next_enc_kbps = abr_state.encoder_bitrate_for_wire_budget(
                                clamped_kbps,
                                effective_wan,
                                cur_rtt_ms,
                            );
                            warn!(
                                "host PLI storm ({} requests/2s with {}KB IDR); backing off wire {} -> {} kbps (enc={} kbps)",
                                pli_storm_window.len(),
                                pkt.data.len() / 1024,
                                negotiated.bitrate_kbps,
                                clamped_kbps,
                                next_enc_kbps
                            );
                            abr_state.on_pli_storm_backoff(clamped_kbps, now_idr);
                            if supports_live {
                                negotiated.bitrate_kbps = clamped_kbps;
                                if let Ok(mut p) = pacer.lock() {
                                    p.set_target_bitrate_kbps(clamped_kbps);
                                }
                                if let Some(enc) = encoder.as_mut() {
                                    if enc.update_rate(next_enc_kbps, negotiated.fps).is_ok() {
                                        abr_state.mark_encoder_rate_applied(next_enc_kbps, now_idr);
                                        recovery_idr_rate_active = false;
                                    }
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
            tx_rate_window_bytes += frame_bytes;
            let tx_win_elapsed = tx_rate_window_start.elapsed();
            if tx_win_elapsed >= Duration::from_millis(250) {
                let sample_kbps = (((tx_rate_window_bytes as f64) * 8.0)
                    / (tx_win_elapsed.as_secs_f64() * 1000.0)) as u32;
                // Fast peak capture on scroll bursts, smooth decay across pauses so TWCC loss
                // feedback arriving 20-200ms later sees the exact transmit rate that hit the link.
                recent_tx_kbps = if sample_kbps >= recent_tx_kbps {
                    sample_kbps
                } else {
                    (recent_tx_kbps.saturating_mul(2) + sample_kbps) / 3
                };
                abr_state.note_tx_bitrate_kbps(recent_tx_kbps);
                tx_rate_window_bytes = 0;
                tx_rate_window_start = Instant::now();
            }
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
            abr_state.note_sustained_tx_bitrate_kbps(measured_kbps);
            if tx_rate_window_start.elapsed() >= Duration::from_millis(500) {
                let decayed = if measured_kbps >= recent_tx_kbps {
                    measured_kbps
                } else {
                    (recent_tx_kbps + measured_kbps) / 2
                };
                recent_tx_kbps = decayed;
                abr_state.note_tx_bitrate_kbps(recent_tx_kbps);
                tx_rate_window_bytes = 0;
                tx_rate_window_start = Instant::now();
            }
            let measured_fps = ((f64::from(window_frames_sent)) / secs).round() as u16;
            let live_rtt_ms = (host_rtt_us.load(Ordering::Relaxed) as f32) / 1000.0;
            let live_loss_pct = (live_loss_bps.load(Ordering::Relaxed) as f32) / 100.0;
            let live_fec_pct = compute_fec_overhead_ratio(
                false,
                live_loss_pct / 100.0,
                effective_wan,
                live_rtt_ms,
            ) * 100.0;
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
                rtt_ms: live_rtt_ms,
                loss_rate_pct: live_loss_pct,
                fec_recovery_pct: 0.0,
                fec_overhead_pct: live_fec_pct,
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
                    "host pipeline stats (2s): tier={}/{} epoch={} cap={} enc={} idr={} max_idr_kb={} max_shards={} send_ok={} pacer_drop={} pacer_skip={} in_ev={} | cap={:.1}ms csc={:.1}ms enc={:.1}ms rtt={:.1}ms loss={:.1}% fec={:.0}% {}kbps(wire={}kbps enc={}kbps) {}fps",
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
                    diag_pacer_skip,
                    in_ev,
                    stats.capture_p50_us as f32 / 1000.0,
                    stats.convert_p50_us as f32 / 1000.0,
                    stats.encode_p50_us as f32 / 1000.0,
                    stats.rtt_ms,
                    stats.loss_rate_pct,
                    stats.fec_overhead_pct,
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
                diag_pacer_skip = 0;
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

const PLI_STORM_WINDOW: Duration = Duration::from_secs(2);
const PLI_DEDUP_WINDOW: Duration = Duration::from_millis(150);

/// Record an incoming PLI into the 2 s storm window while deduplicating paired TCP
/// (`RequestKeyFrame`) and UDP (`FastPli`) deliveries of the same client request.
pub(super) fn record_pli_request(window: &mut VecDeque<Instant>, now: Instant) -> bool {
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

/// Compute a compact single-frame bitrate cap for mid-stream WAN PLI recovery IDRs.
/// Normal mid-stream WAN PLIs cap at 2/3 of target encoder rate within [4, 8] Mbps so recovery
/// keyframes stay reassemblable without triggering a WAN burst; severe loss (>= 8%) or repeated
/// PLIs tighten further to 1/2 within [2.5, 6] Mbps. Never exceeds `target_enc_kbps`.
pub(super) fn wan_recovery_idr_bitrate_kbps(
    target_enc_kbps: u32,
    live_loss_bps: u32,
    pli_window_len: usize,
) -> u32 {
    let severe_recovery = live_loss_bps >= 800 || pli_window_len >= 2;
    if severe_recovery {
        (target_enc_kbps / 2).clamp(2_500, 6_000)
    } else {
        ((target_enc_kbps * 2) / 3).clamp(4_000, 8_000)
    }
    .min(target_enc_kbps)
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
pub(super) fn match_encode_submit_time(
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
mod bounds_tests {
    use super::*;

    #[test]
    fn resolve_nonzero_bound_treats_zero_decoder_cap_as_unlimited() {
        assert_eq!(resolve_nonzero_bound(3840, 0, 7680), 3840);
        assert_eq!(resolve_nonzero_bound(0, 2560, 7680), 2560);
        assert_eq!(resolve_nonzero_bound(0, 0, 7680), 7680);
        assert_eq!(resolve_nonzero_bound(3840, 2560, 7680), 2560);
    }
}
