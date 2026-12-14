use std::collections::VecDeque;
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
    DecodedVideoFrame, DecoderConfig, EncoderConfig, VideoDecoder, create_default_decoder,
    create_encoder_with_preference,
};
use fluxdesk_input::{KeyMappingMode, create_default_injector};
use fluxdesk_media::{
    AbrController, AudioJitterBuffer, AudioPop, EASYTIER_SAFE_PAYLOAD_BYTES, FrameReassembler,
    LAN_SAFE_PAYLOAD_BYTES, MediaPacketizer, RecoveryAction, RecoveryScheduler,
};
use fluxdesk_platform::{
    HostPowerGuard, PrivacyScreenGuard, attach_thread_to_active_input_desktop,
    dispatch_sas_native_or_ipc, is_secure_desktop_active,
};
use fluxdesk_proto::{
    ClipboardPayload, ControlMessage, CursorShapeUpdate, InputEvent, MEDIA_DATAGRAM_HEADER_LEN,
    MediaCapabilityAnswer, OsKind, StreamReconfig, TelemetryStats, decode_audio_datagram,
    decode_mouse_rel_datagram, encode_audio_datagram, encode_mouse_rel_datagram, read_frame,
    write_frame,
};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::control::clipboard::{ClipboardSink, spawn_clipboard_watcher_with_hash};
use crate::control::transfer::TransferRecord;
use crate::mux::{ReliableChannelKind, UnifiedQuicSession, receive_file_over_quic};
use crate::transport::RouteKind;

/// Live segmented telemetry surfaced to the in-stream GPUI HUD.
#[derive(Debug, Clone, Default)]
pub struct LiveStreamHudStats {
    pub route: Option<RouteKind>,
    pub stats: TelemetryStats,
    pub local_decode_us: u32,
    pub local_render_us: u32,
}

/// Callback invoked whenever a new decoded video frame is ready for presentation.
pub type DecodedFrameSink = Arc<dyn Fn(DecodedVideoFrame) + Send + Sync>;

/// Callback invoked whenever the remote host sends a new hardware cursor bitmap.
pub type CursorShapeSink = Arc<dyn Fn(CursorShapeUpdate) + Send + Sync>;

/// Host-side streaming context passed into `spawn_host_media_pipeline`.
pub struct HostPipelineParams {
    pub session_id: String,
    pub negotiated: MediaCapabilityAnswer,
    pub initial_game_mode: bool,
    pub initial_privacy_screen: bool,
    pub prefer_direct_hw_encoders: bool,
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
        codec: fluxdesk_proto::VideoCodec,
        width: u32,
        height: u32,
        hdr: bool,
    },
}

enum HostEncoderCmd {
    ForceIdr,
    InvalidateAfterRef { reference_frame_id: u32 },
    ReconfigureRate { bitrate_kbps: u32, fps: u16 },
    ReconfigureResolution { width: u32, height: u32, fps: u16, bitrate_kbps: u32 },
}

/// Host-side streaming pipeline driving Capture -> CSC -> Encode -> QUIC Datagram (with NACK ring
/// buffer, dynamic FEC, ABR), prioritized Streams 0/1/2+, and UDP Datagram relative mouse injection.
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
    let live_loss_bps = Arc::new(AtomicU32::new(0)); // loss_rate * 10_000 (0..10000)
    let host_in_ev = Arc::new(AtomicU32::new(0));
    let manual_quality_override = Arc::new(AtomicBool::new(false));
    let active_epoch = Arc::new(AtomicU32::new(params.initial_epoch.max(1)));
    let nack_ring: Arc<Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(6)));

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let (aux_out_tx, mut aux_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let (enc_cmd_tx, enc_cmd_rx) = mpsc::unbounded_channel::<HostEncoderCmd>();

    let init_mode = if params.initial_game_mode {
        KeyMappingMode::GameRawPassthrough
    } else {
        KeyMappingMode::OfficeIntuitive
    };
    let injector = Arc::new(Mutex::new(create_default_injector(params.peer_os, init_mode).ok()));
    let state_dir = params.state_dir.clone();
    let privacy_guard: Arc<Mutex<Option<PrivacyScreenGuard>>> = Arc::new(Mutex::new(
        if params.initial_privacy_screen {
            PrivacyScreenGuard::activate(&state_dir, true).ok()
        } else {
            None
        },
    ));

    // Task A: Stream 0 writer (signaling, StreamReconfig, SessionPreempted, PointerModeChanged).
    let shutdown_s0w = Arc::clone(&shutdown);
    let session_id_preempt = params.session_id.clone();
    let mut preempt_rx = params.preempt_rx;
    let clean_ended_preempt = Arc::clone(&clean_ended);
    let s0_write_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                Ok(by_device_name) = &mut preempt_rx => {
                    clean_ended_preempt.store(true, Ordering::Relaxed);
                    let _ = write_frame(&mut ctrl_send, &ControlMessage::SessionPreempted {
                        session_id: session_id_preempt.clone(),
                        by_device_name,
                    }).await;
                    shutdown_s0w.store(true, Ordering::Relaxed);
                    break;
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

    // Task C: Stream 0 reader (Input, NackFrame, RequestKeyFrame, Rpsi, RequestStreamReconfig, SendSas, PrivacyScreenToggle, EndStream).
    let shutdown_s0r = Arc::clone(&shutdown);
    let clean_ended_s0r = Arc::clone(&clean_ended);
    let injector_s0 = Arc::clone(&injector);
    let privacy_s0 = Arc::clone(&privacy_guard);
    let state_dir_s0 = state_dir.clone();
    let nack_ring_s0 = Arc::clone(&nack_ring);
    let enc_cmd_s0 = enc_cmd_tx.clone();
    let host_in_s0 = Arc::clone(&host_in_ev);
    let manual_q_s0 = Arc::clone(&manual_quality_override);
    let s0_read_task = tokio::spawn(async move {
        let mut last_secure_state = false;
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
                    let sec_now = is_secure_desktop_active();
                    if sec_now != last_secure_state {
                        last_secure_state = sec_now;
                        let _ = attach_thread_to_active_input_desktop();
                    }
                    if let Ok(mut guard) = injector_s0.lock() {
                        if let Some(inj) = guard.as_mut() {
                            let _ = inj.inject(&ev);
                        }
                    }
                }
                Ok(ControlMessage::RequestKeyFrame {
                    stream_epoch,
                    last_good_frame_id,
                }) => {
                    if last_idr_log_at.elapsed() >= Duration::from_millis(500) {
                        last_idr_log_at = Instant::now();
                        info!(
                            "host received RequestKeyFrame: epoch={} last_good={:?}",
                            stream_epoch, last_good_frame_id
                        );
                    }
                    let _ = enc_cmd_s0.send(HostEncoderCmd::ForceIdr);
                }
                Ok(ControlMessage::Rpsi {
                    reference_frame_id, ..
                }) => {
                    let _ = enc_cmd_s0.send(HostEncoderCmd::InvalidateAfterRef {
                        reference_frame_id,
                    });
                }
                Ok(ControlMessage::NackFrame {
                    frame_id,
                    missing_bitmap,
                    ..
                }) => {
                    let resend: Vec<Vec<u8>> = nack_ring_s0
                        .lock()
                        .ok()
                        .and_then(|ring| {
                            ring.iter()
                                .find(|(fid, _)| *fid == frame_id)
                                .map(|(_, shards)| {
                                    shards
                                        .iter()
                                        .enumerate()
                                        .filter(|(idx, _)| {
                                            *idx < 64 && (missing_bitmap & (1u64 << idx)) != 0
                                        })
                                        .map(|(_, bytes)| bytes.clone())
                                        .collect()
                                })
                        })
                        .unwrap_or_default();
                    for pkt in resend {
                        let _ = conn_nack.send_datagram(bytes::Bytes::from(pkt));
                    }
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
                    });
                }
                Ok(ControlMessage::SendSas) => {
                    if let Ok(mut guard) = injector_s0.lock() {
                        if let Some(inj) = guard.as_mut() {
                            let _ = inj.release_all();
                        }
                    }
                    if let Err(err) = dispatch_sas_native_or_ipc() {
                        warn!("SendSAS dispatch requires LocalSystem or running FluxDeskService ({err:#})");
                    }
                }
                Ok(ControlMessage::PrivacyScreenToggle { enabled }) => {
                    if let Ok(mut guard) = privacy_s0.lock() {
                        if enabled {
                            if guard.is_none() {
                                match PrivacyScreenGuard::activate(&state_dir_s0, true) {
                                    Ok(pg) => *guard = Some(pg),
                                    Err(err) => warn!("failed to activate privacy screen: {err:#}"),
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
        if let Ok(mut guard) = injector_s0.lock() {
            if let Some(inj) = guard.as_mut() {
                let _ = inj.release_all();
            }
        }
    });

    // Task D: Stream 1 reader (ReceiverFeedback -> dynamic FEC + ABR; ClipboardUpdate).
    let shutdown_s1r = Arc::clone(&shutdown);
    let loss_s1r = Arc::clone(&live_loss_bps);
    let privacy_s1r = Arc::clone(&privacy_guard);
    let enc_cmd_s1 = enc_cmd_tx.clone();
    let negotiated_abr = params.negotiated.clone();
    let manual_q_s1 = Arc::clone(&manual_quality_override);
    let is_lan_direct = matches!(params.route, RouteKind::LanDirect);
    let host_clip_sink = ClipboardSink::default();
    let host_clip_hash = host_clip_sink.shared_hash();
    let (host_clip_tx, mut host_clip_rx) = mpsc::unbounded_channel::<ClipboardPayload>();
    let host_clip_watcher = spawn_clipboard_watcher_with_hash(
        "host".to_string(),
        host_clip_tx,
        host_clip_hash,
    );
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
        let mut abr = AbrController::new(
            negotiated_abr.bitrate_kbps,
            negotiated_abr.bitrate_kbps.max(40_000),
            negotiated_abr.fps,
        );
        let mut last_decision = abr.current();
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
                    // Respect explicit user quality presets and avoid LAN ABR resolution ping-pong
                    // triggered by normal variable-frame-size delay jitter at 0% packet loss.
                    if manual_q_s1.load(Ordering::Relaxed)
                        || (is_lan_direct && loss_ratio < 0.02)
                    {
                        continue;
                    }
                    // Feed measured delivery throughput when congested with sustained traffic,
                    // avoiding false downscales on idle desktops where sparse frames report low delivered_kbps.
                    let bw_cap = if delivered_kbps >= 3_000
                        && (loss_ratio >= 0.01 || delay_gradient_us > 8_000)
                    {
                        Some(delivered_kbps)
                    } else {
                        None
                    };
                    let next = abr.on_feedback_with_bandwidth(
                        loss_ratio,
                        f64::from(delay_gradient_us),
                        bw_cap,
                        Instant::now(),
                    );
                    if next.resolution_scale_pct != last_decision.resolution_scale_pct {
                        let w = ((negotiated_abr.width * u32::from(next.resolution_scale_pct)) / 100)
                            .max(640);
                        let h = ((negotiated_abr.height * u32::from(next.resolution_scale_pct))
                            / 100)
                            .max(360);
                        let _ = enc_cmd_s1.send(HostEncoderCmd::ReconfigureResolution {
                            width: w,
                            height: h,
                            fps: next.fps,
                            bitrate_kbps: next.bitrate_kbps,
                        });
                        last_decision = next;
                    } else if next.bitrate_kbps != last_decision.bitrate_kbps
                        || next.fps != last_decision.fps
                    {
                        let _ = enc_cmd_s1.send(HostEncoderCmd::ReconfigureRate {
                            bitrate_kbps: next.bitrate_kbps,
                            fps: next.fps,
                        });
                        last_decision = next;
                    }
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

    // Task E: QUIC Unreliable Datagram reader on Host for high-frequency relative mouse motion.
    let shutdown_dg = Arc::clone(&shutdown);
    let injector_dg = Arc::clone(&injector);
    let host_in_dg = Arc::clone(&host_in_ev);
    let dg_read_task = tokio::spawn(async move {
        while !shutdown_dg.load(Ordering::Relaxed) {
            match conn_dg_rx.read_datagram().await {
                Ok(bytes) => {
                    if let Some((dx, dy)) = decode_mouse_rel_datagram(&bytes) {
                        host_in_dg.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut guard) = injector_dg.lock() {
                            if let Some(inj) = guard.as_mut() {
                                let _ = inj.inject(&InputEvent::MouseMoveRel { dx, dy });
                            }
                        }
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
    let audio_frame_ms = params.negotiated.audio_opus_frame_ms;
    let audio_handle = if audio_frame_ms > 0 {
        let conn_audio = conn.clone();
        let epoch_audio = Arc::clone(&active_epoch);
        let loss_audio = Arc::clone(&live_loss_bps);
        let shutdown_audio = Arc::clone(&shutdown);
        Some(std::thread::Builder::new().name("fluxdesk-host-audio".to_string()).spawn(move || {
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
                        let epoch = (epoch_audio.load(Ordering::Relaxed) & 0xff) as u8;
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
        }))
    } else {
        None
    };

    // Capture -> CSC -> Encode -> Packetize blocking thread.
    let shutdown_cap = Arc::clone(&shutdown);
    let negotiated_cap = params.negotiated;
    let route = params.route;
    let prefer_direct_hw = params.prefer_direct_hw_encoders;
    let on_exit = params.on_exit;
    let clean_ended_exit = Arc::clone(&clean_ended);
    let privacy_exit = Arc::clone(&privacy_guard);
    tokio::task::spawn_blocking(move || {
        let _power_guard = HostPowerGuard::acquire("FluxDesk active remote desktop host session");
        if let Err(err) = run_host_capture_encode_loop(
            conn,
            negotiated_cap,
            route,
            prefer_direct_hw,
            active_epoch,
            live_loss_bps,
            host_in_ev,
            nack_ring,
            enc_cmd_rx,
            ctrl_out_tx,
            aux_out_tx,
            shutdown_cap,
        ) {
            warn!("host capture/encode loop stopped: {err:#}");
        }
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
        on_exit(clean_ended_exit.load(Ordering::Relaxed));
    });
}

#[allow(clippy::too_many_arguments)]
fn run_host_capture_encode_loop(
    conn: quinn::Connection,
    mut negotiated: MediaCapabilityAnswer,
    route: RouteKind,
    prefer_direct_hw: bool,
    active_epoch: Arc<AtomicU32>,
    live_loss_bps: Arc<AtomicU32>,
    host_in_ev: Arc<AtomicU32>,
    nack_ring: Arc<Mutex<VecDeque<(u32, Vec<Vec<u8>>)>>>,
    mut enc_cmd_rx: mpsc::UnboundedReceiver<HostEncoderCmd>,
    ctrl_out_tx: mpsc::UnboundedSender<ControlMessage>,
    aux_out_tx: mpsc::UnboundedSender<ControlMessage>,
    shutdown: Arc<AtomicBool>,
) -> Result<()> {
    let _ = attach_thread_to_active_input_desktop();
    let mut capturer = create_default_capturer(CaptureConfig {
        display_id: None,
        target_fps: u32::from(negotiated.fps),
        capture_cursor_separately: true,
        allow_wgc_fallback: true,
    })?;
    let mut encoder = create_encoder_with_preference(
        EncoderConfig {
            codec: negotiated.selected_codec.codec,
            width: negotiated.width,
            height: negotiated.height,
            fps: u32::from(negotiated.fps),
            bitrate_kbps: negotiated.bitrate_kbps,
            hdr: negotiated.hdr,
            chroma: negotiated.selected_codec.chroma,
            intra_refresh: true,
            slices: 4,
        },
        prefer_direct_hw,
    )?;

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
    packetizer.set_stream_epoch(active_epoch.load(Ordering::Relaxed));

    info!(
        "host pipeline running: capture={} encoder={} {}x{}@{}fps payload={}B",
        capturer.backend_name(),
        encoder.backend_name(),
        negotiated.width,
        negotiated.height,
        negotiated.fps,
        initial_payload
    );

    let mut need_idr = true;
    let mut last_frame: Option<fluxdesk_capture::CapturedFrame> = None;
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
    let mut cap_samples = Vec::with_capacity(64);
    let mut csc_samples = Vec::with_capacity(64);
    let mut enc_samples = Vec::with_capacity(64);
    let mut pack_samples = Vec::with_capacity(64);
    let mut window_bytes_sent: u64 = 0;
    let mut window_frames_sent: u16 = 0;

    while !shutdown.load(Ordering::Relaxed) {
        while let Ok(cmd) = enc_cmd_rx.try_recv() {
            match cmd {
                HostEncoderCmd::ForceIdr => {
                    need_idr = true;
                }
                HostEncoderCmd::InvalidateAfterRef { reference_frame_id } => {
                    let mut invalidated = false;
                    for &(fid, pts_us) in &sent_pts_ring {
                        if fid > reference_frame_id
                            && encoder.invalidate_reference_frame(pts_us).unwrap_or(false)
                        {
                            invalidated = true;
                        }
                    }
                    if !invalidated {
                        need_idr = true;
                    }
                }
                HostEncoderCmd::ReconfigureRate { bitrate_kbps, fps } => {
                    negotiated.bitrate_kbps = bitrate_kbps;
                    negotiated.fps = fps;
                    let _ = encoder.reconfigure(bitrate_kbps, u32::from(fps));
                }
                HostEncoderCmd::ReconfigureResolution {
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                } => {
                    let (req_w, req_h) = if width == 0 || height == 0 {
                        last_frame
                            .as_ref()
                            .map(|f| f.dimensions())
                            .unwrap_or((negotiated.width, negotiated.height))
                    } else {
                        (width, height)
                    };
                    let aligned_w = ((req_w.max(320)) + 1) & !1;
                    let aligned_h = ((req_h.max(180)) + 1) & !1;
                    if encoder
                        .reconfigure_resolution(aligned_w, aligned_h, u32::from(fps), bitrate_kbps)
                        .is_ok()
                    {
                        negotiated.width = aligned_w;
                        negotiated.height = aligned_h;
                        negotiated.fps = fps;
                        negotiated.bitrate_kbps = bitrate_kbps;
                        let next_epoch = active_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                        packetizer.set_stream_epoch(next_epoch);
                        if let Ok(mut ring) = nack_ring.lock() {
                            ring.clear();
                        }
                        need_idr = true;
                        let _ = ctrl_out_tx.send(ControlMessage::StreamReconfig(StreamReconfig {
                            stream_epoch: next_epoch,
                            codec: negotiated.selected_codec.clone(),
                            width: aligned_w,
                            height: aligned_h,
                            fps,
                            bitrate_kbps,
                            hdr: negotiated.hdr,
                        }));
                    }
                }
            }
        }

        let t_cap0 = Instant::now();
        let cap_timeout_ms = if encoder.has_in_flight() { 2 } else { 16 };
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

        let has_fresh = tick.frame.is_some();
        if let Some(fresh_frame) = tick.frame {
            last_fresh_pts_us = fresh_frame.pts_us();
            last_frame_update_at = Instant::now();
            last_idle_refine_at = last_frame_update_at;
            idle_refine_remaining = IDLE_REFINE_FRAMES;
            last_frame = Some(fresh_frame);
            diag_cap = diag_cap.saturating_add(1);
            cap_samples.push(cap_us);
        }
        let frame_to_encode = if has_fresh {
            last_frame.as_ref()
        } else {
            let should_refine = !need_idr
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
                last_frame.as_ref()
            } else {
                None
            }
        };
        let t_enc0 = Instant::now();
        let mut current = if let Some(frame) = frame_to_encode {
            let force_idr = need_idr;
            encoder.encode(frame, force_idr)?
        } else {
            encoder.drain_pending_encoded()
        };
        while let Some(pkt) = current {
            diag_enc = diag_enc.saturating_add(1);
            let total_enc_us = t_enc0.elapsed().as_micros() as u32;
            let pure_enc_us = total_enc_us.saturating_sub(pkt.convert_us);
            if pkt.convert_us > 0 {
                csc_samples.push(pkt.convert_us);
            }
            enc_samples.push(pure_enc_us);
            if pkt.is_keyframe {
                diag_idr = diag_idr.saturating_add(1);
                need_idr = false;
            }

            let t_pack0 = Instant::now();
            if let Some(max_dg) = conn.max_datagram_size() {
                let effective = max_dg
                    .saturating_sub(MEDIA_DATAGRAM_HEADER_LEN)
                    .min(max_route_payload);
                packetizer.set_max_payload_bytes(effective);
            }
            let loss_rate = (live_loss_bps.load(Ordering::Relaxed) as f32) / 10_000.0;
            let shards = packetizer.packetize_video_frame(
                &pkt.data,
                pkt.is_keyframe,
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
            let mut sent_all = true;
            for dg in &shards {
                window_bytes_sent += dg.len() as u64;
                if let Err(err) = conn.send_datagram(bytes::Bytes::copy_from_slice(dg)) {
                    // Drop remaining shards of this frame on immediate QUIC queue saturation
                    // to prevent EasyTier relay bufferbloat.
                    debug!("send_datagram backpressure drop: {err}");
                    sent_all = false;
                    break;
                }
            }
            if sent_all {
                diag_send_ok = diag_send_ok.saturating_add(1);
                window_frames_sent = window_frames_sent.saturating_add(1);
            } else {
                diag_send_drop = diag_send_drop.saturating_add(1);
            }

            if let Ok(mut ring) = nack_ring.lock() {
                if ring.len() >= 4 {
                    ring.pop_front();
                }
                ring.push_back((fid, shards));
            }
            current = encoder.drain_pending_encoded();
        }

        let elapsed = last_telemetry.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f64().max(0.1);
            let measured_kbps = (((window_bytes_sent as f64) * 8.0) / (secs * 1000.0)) as u32;
            let measured_fps = ((f64::from(window_frames_sent)) / secs).round() as u16;
            let stats = TelemetryStats {
                stream_epoch: active_epoch.load(Ordering::Relaxed),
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
                encoder_backend: encoder.backend_name().to_string(),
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
                    "host pipeline stats (2s): cap={} enc={} idr={} send_ok={} send_drop={} max_shards={} in_ev={} need_idr={} | cap={:.1}ms csc={:.1}ms enc={:.1}ms pack={:.1}ms rtt={:.1}ms {}kbps {}fps",
                    diag_cap,
                    diag_enc,
                    diag_idr,
                    diag_send_ok,
                    diag_send_drop,
                    diag_max_shards,
                    in_ev,
                    need_idr,
                    stats.capture_p50_us as f32 / 1000.0,
                    stats.convert_p50_us as f32 / 1000.0,
                    stats.encode_p50_us as f32 / 1000.0,
                    stats.pack_p50_us as f32 / 1000.0,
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
            }
            last_telemetry = Instant::now();
            let _ = aux_out_tx.send(ControlMessage::Telemetry(stats));
        }
    }

    Ok(())
}

/// Client-side streaming pipeline receiving video + audio media datagrams, driving 4-tier
/// recovery + 200ms receiver feedback, decoding via hardware decoder + Opus/cpal playback with
/// video-master A/V sync, and routing discrete vs datagram inputs.
#[allow(clippy::too_many_arguments)]
pub fn spawn_client_media_pipeline(
    session: UnifiedQuicSession,
    negotiated: MediaCapabilityAnswer,
    route: RouteKind,
    mut input_rx: mpsc::UnboundedReceiver<InputEvent>,
    mut ctrl_cmd_rx: mpsc::UnboundedReceiver<ControlMessage>,
    mut clipboard_rx: mpsc::UnboundedReceiver<ClipboardPayload>,
    session_id: String,
    frame_sink: DecodedFrameSink,
    cursor_sink: CursorShapeSink,
    hud_stats: Arc<Mutex<LiveStreamHudStats>>,
    audio_muted: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    preempted_flag: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let conn = session.connection.clone();
        let mut ctrl_send = session.control_send;
        let mut ctrl_recv = session.control_recv;
        let mut aux_send = session.aux_send;
        let mut aux_recv = session.aux_recv;

        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<ClientDecodeCmd>(6);
        let (idr_req_tx, mut idr_req_rx) = mpsc::unbounded_channel::<u32>();
        let decode_conn = conn.clone();
        let decode_hud = Arc::clone(&hud_stats);
        let decode_frame_sink = Arc::clone(&frame_sink);
        let init_codec = negotiated.selected_codec.codec;
        let init_width = negotiated.width;
        let init_height = negotiated.height;
        let init_hdr = negotiated.hdr;
        let _decode_thread = std::thread::Builder::new()
            .name("fluxdesk-video-decode".to_string())
            .spawn(move || {
                let mut decoder: Option<Box<dyn VideoDecoder>> = match create_default_decoder(
                    DecoderConfig {
                        codec: init_codec,
                        width: init_width,
                        height: init_height,
                        hdr: init_hdr,
                    },
                ) {
                    Ok(d) => {
                        info!("client decoder ready: {}", d.backend_name());
                        Some(d)
                    }
                    Err(err) => {
                        warn!("client hardware decoder unavailable: {err:#}");
                        None
                    }
                };
                let mut active_epoch = 1u32;
                let mut active_codec = init_codec;
                let mut active_hdr = init_hdr;
                let mut awaiting_keyframe = true;
                let mut last_decoded_frame_id: Option<u32> = None;
                let mut last_gap_idr_at = Instant::now() - Duration::from_secs(1);
                let mut last_gap_log_at = Instant::now() - Duration::from_secs(1);
                let mut last_dec_log_at = Instant::now();
                let mut dec_rx_cnt: u32 = 0;
                let mut dec_skip_wait: u32 = 0;
                let mut dec_gap_reset: u32 = 0;
                let mut dec_ok_cnt: u32 = 0;
                let mut dec_none_cnt: u32 = 0;

                loop {
                    match decode_rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(ClientDecodeCmd::Reconfig {
                            epoch,
                            codec,
                            width,
                            height,
                            hdr,
                        }) => {
                            active_epoch = epoch;
                            awaiting_keyframe = true;
                            last_decoded_frame_id = None;
                            if codec == active_codec && hdr == active_hdr {
                                if let Some(dec) = decoder.as_mut() {
                                    let _ = dec.reset();
                                }
                            } else if let Ok(next_dec) = create_default_decoder(DecoderConfig {
                                codec,
                                width,
                                height,
                                hdr,
                            }) {
                                active_codec = codec;
                                active_hdr = hdr;
                                decoder = Some(next_dec);
                            }
                        }
                        Ok(ClientDecodeCmd::Frame {
                            epoch,
                            frame_id,
                            is_keyframe,
                            capture_ts_us,
                            data,
                        }) => {
                            dec_rx_cnt = dec_rx_cnt.saturating_add(1);
                            if epoch != active_epoch {
                                continue;
                            }
                            let Some(dec) = decoder.as_mut() else {
                                continue;
                            };
                            if awaiting_keyframe {
                                if !is_keyframe {
                                    dec_skip_wait = dec_skip_wait.saturating_add(1);
                                    if last_gap_idr_at.elapsed() >= Duration::from_millis(250) {
                                        last_gap_idr_at = Instant::now();
                                        let _ = idr_req_tx.send(active_epoch);
                                    }
                                    continue;
                                }
                                awaiting_keyframe = false;
                            } else if !is_keyframe
                                && last_decoded_frame_id
                                    .is_some_and(|prev| frame_id != prev.wrapping_add(1))
                            {
                                dec_gap_reset = dec_gap_reset.saturating_add(1);
                                if last_gap_log_at.elapsed() >= Duration::from_millis(500) {
                                    last_gap_log_at = Instant::now();
                                    warn!(
                                        "client decode frame gap: prev={:?} got={} epoch={} -> reset & request IDR",
                                        last_decoded_frame_id, frame_id, active_epoch
                                    );
                                }
                                awaiting_keyframe = true;
                                last_decoded_frame_id = None;
                                let _ = dec.reset();
                                if last_gap_idr_at.elapsed() >= Duration::from_millis(150) {
                                    last_gap_idr_at = Instant::now();
                                    let _ = idr_req_tx.send(active_epoch);
                                }
                                continue;
                            }
                            let t0 = Instant::now();
                            match dec.decode(&data, u64::from(capture_ts_us)) {
                                Ok(Some(decoded)) => {
                                    dec_ok_cnt = dec_ok_cnt.saturating_add(1);
                                    last_decoded_frame_id = Some(frame_id);
                                    let dec_us = t0.elapsed().as_micros() as u32;
                                    if let Ok(mut hud) = decode_hud.lock() {
                                        if hud.route.is_none() {
                                            hud.route = Some(route);
                                        }
                                        hud.local_decode_us = dec_us;
                                        hud.stats.rtt_ms = decode_conn.rtt().as_secs_f32() * 1000.0;
                                    }
                                    decode_frame_sink(decoded);
                                }
                                Ok(None) => {
                                    dec_none_cnt = dec_none_cnt.saturating_add(1);
                                    last_decoded_frame_id = Some(frame_id);
                                }
                                Err(err) => {
                                    warn!("client video decode error (resetting & requesting IDR): {err:#}");
                                    awaiting_keyframe = true;
                                    last_decoded_frame_id = None;
                                    let _ = dec.reset();
                                    let _ = idr_req_tx.send(active_epoch);
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if awaiting_keyframe
                                && decoder.is_some()
                                && last_gap_idr_at.elapsed() >= Duration::from_millis(500)
                            {
                                last_gap_idr_at = Instant::now();
                                let _ = idr_req_tx.send(active_epoch);
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    if last_dec_log_at.elapsed() >= Duration::from_secs(2) {
                        last_dec_log_at = Instant::now();
                        let (dec_ms, ren_ms, rtt_ms) = decode_hud
                            .lock()
                            .map(|h| {
                                (
                                    h.local_decode_us as f32 / 1000.0,
                                    h.local_render_us as f32 / 1000.0,
                                    h.stats.rtt_ms,
                                )
                            })
                            .unwrap_or((0.0, 0.0, 0.0));
                        info!(
                            "client decode stats (2s): rx={} skip_wait_idr={} gap_reset={} dec_ok={} dec_none={} awaiting_idr={} last_fid={:?} | dec={:.1}ms ren={:.1}ms rtt={:.1}ms",
                            dec_rx_cnt,
                            dec_skip_wait,
                            dec_gap_reset,
                            dec_ok_cnt,
                            dec_none_cnt,
                            awaiting_keyframe,
                            last_decoded_frame_id,
                            dec_ms,
                            ren_ms,
                            rtt_ms
                        );
                        dec_rx_cnt = 0;
                        dec_skip_wait = 0;
                        dec_gap_reset = 0;
                        dec_ok_cnt = 0;
                        dec_none_cnt = 0;
                    }
                }
            });

        let is_wan = !matches!(route, RouteKind::LanDirect);
        let audio_frame_ms = negotiated.audio_opus_frame_ms;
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

        let mut active_epoch = 1u32;
        let clip_sink = ClipboardSink::default();
        let mut reassembler = FrameReassembler::new(active_epoch);
        let mut recovery = RecoveryScheduler::new();
        let mut last_frame_at = Instant::now();
        let mut last_feedback_at = Instant::now();
        let mut last_rx_diag_at = Instant::now();
        let mut diag_dg_rx: u32 = 0;
        let mut diag_assembled: u32 = 0;
        let mut diag_kf: u32 = 0;
        let mut diag_q_drop: u32 = 0;
        let mut diag_in_sent: u32 = 0;
        let mut last_loss_pct: f32 = 0.0;
        let mut recovery_tick = tokio::time::interval(Duration::from_millis(30));
        let mut audio_tick = tokio::time::interval(Duration::from_millis(
            u64::from(audio_frame_ms.clamp(5, 20)),
        ));
        audio_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let started_at = Instant::now();

        // Dedicated reader tasks make length-prefixed Stream 0/1 reads strictly cancel-safe
        // across `tokio::select!` wakeups (preventing mid-frame cancellation corrupting stream framing).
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

        info!(
            "client media pipeline started: session_id={} codec={:?} {}x{}@{}fps route={:?}",
            session_id,
            negotiated.selected_codec.codec,
            negotiated.width,
            negotiated.height,
            negotiated.fps,
            route
        );
        loop {
            tokio::select! {
                dg = conn.read_datagram() => {
                    let bytes = match dg {
                        Ok(b) => b,
                        Err(err) => {
                            warn!("client media pipeline datagram rx closed: {err}");
                            break;
                        }
                    };
                    if let Some(audio_dg) = decode_audio_datagram(&bytes) {
                        if audio_player.is_some() {
                            audio_jitter.push(audio_dg);
                        }
                        continue;
                    }
                    diag_dg_rx = diag_dg_rx.saturating_add(1);
                    match reassembler.push_datagram(&bytes) {
                        Ok(Some(assembled)) => {
                            last_frame_at = Instant::now();
                            diag_assembled = diag_assembled.saturating_add(1);
                            if assembled.is_keyframe {
                                diag_kf = diag_kf.saturating_add(1);
                            }
                            // Video is strictly master: update reference clock without delaying video.
                            audio_jitter.update_video_pts(assembled.capture_ts_us);
                            if decode_tx
                                .try_send(ClientDecodeCmd::Frame {
                                    epoch: active_epoch,
                                    frame_id: assembled.frame_id,
                                    is_keyframe: assembled.is_keyframe,
                                    capture_ts_us: assembled.capture_ts_us,
                                    data: assembled.data,
                                })
                                .is_err()
                            {
                                diag_q_drop = diag_q_drop.saturating_add(1);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => debug!("reassembler error: {err:#}"),
                    }
                }
                Some(req_epoch) = idr_req_rx.recv() => {
                    if req_epoch == active_epoch {
                        let _ = write_frame(&mut ctrl_send, &ControlMessage::RequestKeyFrame {
                            stream_epoch: active_epoch,
                            last_good_frame_id: reassembler.last_emitted_frame_id(),
                        }).await;
                    }
                }
                _ = audio_tick.tick(), if audio_player.is_some() => {
                    if let Some(player) = audio_player.as_mut() {
                        player.set_muted(audio_muted.load(Ordering::Relaxed));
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
                    diag_in_sent = diag_in_sent.saturating_add(1);
                    match ev {
                        InputEvent::MouseMoveRel { dx, dy } => {
                            let ts = started_at.elapsed().as_micros() as u32;
                            let dg = encode_mouse_rel_datagram((active_epoch & 0xff) as u8, dx, dy, ts);
                            let _ = conn.send_datagram(bytes::Bytes::copy_from_slice(&dg));
                        }
                        other => {
                            if let Err(err) = write_frame(&mut ctrl_send, &ControlMessage::Input(other)).await {
                                warn!("client s0 input write failed: {err:#}");
                                break;
                            }
                        }
                    }
                }
                Some(cmd) = ctrl_cmd_rx.recv() => {
                    let is_end = matches!(cmd, ControlMessage::EndStream { .. });
                    if let Err(err) = write_frame(&mut ctrl_send, &cmd).await {
                        warn!("client s0 ctrl command write failed: {err:#}");
                        break;
                    }
                    if is_end {
                        info!("client sent EndStream; closing pipeline");
                        break;
                    }
                }
                Some(payload) = clipboard_rx.recv() => {
                    let _ = write_frame(&mut aux_send, &ControlMessage::ClipboardUpdate {
                        session_id: session_id.clone(),
                        payload,
                    }).await;
                }
                Some(s0_msg) = s0_in_rx.recv() => {
                    match s0_msg {
                        Ok(ControlMessage::StreamReconfig(rc)) => {
                            active_epoch = rc.stream_epoch;
                            reassembler.set_active_epoch(active_epoch);
                            let _ = decode_tx.send(ClientDecodeCmd::Reconfig {
                                epoch: active_epoch,
                                codec: rc.codec.codec,
                                width: rc.width,
                                height: rc.height,
                                hdr: rc.hdr,
                            });
                            info!("client applied StreamReconfig epoch={} {}x{}@{}", rc.stream_epoch, rc.width, rc.height, rc.fps);
                        }
                        Ok(ControlMessage::SessionPreempted { by_device_name, .. }) => {
                            warn!("stream preempted by {by_device_name}");
                            preempted_flag.store(true, Ordering::Relaxed);
                            break;
                        }
                        Ok(ControlMessage::Input(InputEvent::PointerModeChanged { relative })) => {
                            if relative {
                                cursor_sink(CursorShapeUpdate {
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
                        Ok(ControlMessage::CursorShape(shape)) => cursor_sink(shape),
                        Ok(ControlMessage::ClipboardUpdate { payload, .. }) => {
                            clip_sink.apply(payload);
                        }
                        Ok(ControlMessage::Telemetry(mut t)) => {
                            t.rtt_ms = conn.rtt().as_secs_f32() * 1000.0;
                            if let Ok(mut hud) = hud_stats.lock() {
                                t.decode_p50_us = hud.local_decode_us;
                                t.render_p50_us = hud.local_render_us;
                                t.loss_rate_pct = hud.stats.loss_rate_pct;
                                t.fec_recovery_pct = hud.stats.fec_recovery_pct;
                                hud.route = Some(route);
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

                    // Tier 2/3/4 loss recovery: check incomplete pending frame for NACK bitmap first.
                    if let Some((fid, bitmap)) =
                        reassembler.oldest_incomplete_frame(Duration::from_millis(25), now)
                    {
                        if let Some(action) = recovery.on_incomplete_frame(
                            active_epoch,
                            fid,
                            bitmap,
                            reassembler.last_emitted_frame_id(),
                            rtt,
                            now,
                        ) {
                            match action {
                                RecoveryAction::SendNack {
                                    stream_epoch,
                                    frame_id,
                                    missing_bitmap,
                                } => {
                                    let _ = write_frame(&mut ctrl_send, &ControlMessage::NackFrame {
                                        stream_epoch,
                                        frame_id,
                                        missing_bitmap,
                                    }).await;
                                }
                                RecoveryAction::SendRpsi {
                                    stream_epoch,
                                    reference_frame_id,
                                } => {
                                    let _ = write_frame(&mut ctrl_send, &ControlMessage::Rpsi {
                                        stream_epoch,
                                        reference_frame_id,
                                    }).await;
                                }
                                RecoveryAction::RequestKeyFrame {
                                    stream_epoch,
                                    last_good_frame_id,
                                } => {
                                    let _ = write_frame(&mut ctrl_send, &ControlMessage::RequestKeyFrame {
                                        stream_epoch,
                                        last_good_frame_id,
                                    }).await;
                                }
                            }
                        }
                    } else if reassembler.last_emitted_frame_id().is_none()
                        && now.duration_since(last_frame_at) >= Duration::from_millis(300)
                    {
                        if let Some(RecoveryAction::RequestKeyFrame {
                            stream_epoch,
                            last_good_frame_id,
                        }) = recovery.on_incomplete_frame(
                            active_epoch,
                            1,
                            0,
                            None,
                            rtt,
                            now,
                        ) {
                            let _ = write_frame(&mut ctrl_send, &ControlMessage::RequestKeyFrame {
                                stream_epoch,
                                last_good_frame_id,
                            }).await;
                        }
                    }

                    // Every 200ms report loss / FEC / delay gradient back to Host for dynamic FEC & ABR.
                    if now.duration_since(last_feedback_at) >= Duration::from_millis(200) {
                        last_feedback_at = now;
                        let st = reassembler.take_window_stats();
                        last_loss_pct = st.loss_rate_pct;
                        if let Ok(mut hud) = hud_stats.lock() {
                            hud.stats.loss_rate_pct = st.loss_rate_pct;
                            hud.stats.fec_recovery_pct = st.fec_recovery_pct;
                            hud.stats.rtt_ms = rtt.as_secs_f32() * 1000.0;
                        }
                        let _ = write_frame(&mut aux_send, &ControlMessage::ReceiverFeedback {
                            loss_rate_pct: st.loss_rate_pct,
                            fec_recovery_pct: st.fec_recovery_pct,
                            delay_gradient_us: st.delay_gradient_us.round() as i32,
                            delivered_kbps: st.delivered_kbps,
                        }).await;
                    }
                    if last_rx_diag_at.elapsed() >= Duration::from_secs(2) {
                        last_rx_diag_at = Instant::now();
                        info!(
                            "client rx stats (2s): dg={} assembled={} kf={} queue_drop={} in_sent={} loss={:.1}%",
                            diag_dg_rx, diag_assembled, diag_kf, diag_q_drop, diag_in_sent, last_loss_pct
                        );
                        diag_dg_rx = 0;
                        diag_assembled = 0;
                        diag_kf = 0;
                        diag_q_drop = 0;
                        diag_in_sent = 0;
                    }
                }
            }
        }
        s0_recv_task.abort();
        s1_recv_task.abort();
        ended.store(true, Ordering::Relaxed);
        info!(
            "client media pipeline exited: session_id={} preempted={}",
            session_id,
            preempted_flag.load(Ordering::Relaxed)
        );
    })
}

fn percentile_u32(samples: &mut [u32], pct: usize) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() - 1) * pct.min(100)) / 100;
    samples[idx]
}
