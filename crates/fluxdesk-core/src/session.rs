use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use fluxdesk_proto::{
    ControlMessage, DeviceIdentity, InputEvent, MediaCapabilityAnswer, NodeCapabilities,
    StreamRequestSpec, VideoCodec,
};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::config::{AppConfig, StreamPreset, TransportMode};
use crate::control::{TransferRecord, spawn_clipboard_watcher};
use crate::discovery::DeviceSnapshot;
use crate::mux::{
    QuicPathProfile, UnifiedQuicSession, connect_quic_session, send_file_on_quic_conn,
    send_file_over_quic,
};
use crate::pipeline::{
    CursorShapeSink, DecodedFrameSink, LiveStreamHudStats, spawn_client_media_pipeline,
};
use crate::transport::{ForwardSessionGuard, PortForwardBackend, RouteKind, StreamEndpoint};

const LAN_PROBE_RACE_WINDOW: Duration = Duration::from_millis(80);

#[derive(Debug, Clone)]
pub struct PendingPairRequest {
    pub request_id: String,
    pub controller_name: String,
    pub pin: String,
}

/// Holds live resources for an active single-port QUIC remote desktop session and enforces RAII teardown.
pub struct ActiveStreamSession {
    pub device_id: String,
    pub device_name: String,
    pub session_id: String,
    pub endpoint: StreamEndpoint,
    pub negotiated: MediaCapabilityAnswer,
    pub input_tx: mpsc::UnboundedSender<InputEvent>,
    pub ctrl_cmd_tx: mpsc::UnboundedSender<ControlMessage>,
    pub hud_stats: Arc<Mutex<LiveStreamHudStats>>,
    pub audio_muted: Arc<AtomicBool>,
    quic_connection: quinn::Connection,
    _stream_guard: ForwardSessionGuard,
    quic_endpoint: Option<quinn::Endpoint>,
    clipboard_task: Option<tokio::task::JoinHandle<()>>,
    media_task: Option<tokio::task::JoinHandle<()>>,
    active_sessions: Arc<Mutex<usize>>,
    ended: Arc<AtomicBool>,
    preempted: Arc<AtomicBool>,
}

impl ActiveStreamSession {
    pub fn has_exited(&mut self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    pub fn was_preempted(&self) -> bool {
        self.preempted.load(Ordering::Relaxed)
    }

    pub fn set_audio_muted(&self, muted: bool) {
        self.audio_muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_audio_muted(&self) -> bool {
        self.audio_muted.load(Ordering::Relaxed)
    }

    /// Update displayed route transparently when EasyTier upgrades Relay -> P2P without
    /// interrupting the existing QUIC connection.
    pub fn update_observed_route(&mut self, route: RouteKind) {
        if self.endpoint.is_wan_tunnel && matches!(route, RouteKind::EasyTierP2p | RouteKind::EasyTierRelay) {
            self.endpoint.route = route;
            if let Ok(mut hud) = self.hud_stats.lock() {
                hud.route = Some(route);
            }
        }
    }

    /// Clone the underlying QUIC connection handle so in-stream drag-and-drop file transfers
    /// multiplex onto Stream 2+ without opening a redundant connection.
    pub fn quic_connection_clone(&self) -> quinn::Connection {
        self.quic_connection.clone()
    }

    pub fn send_input(&self, event: InputEvent) {
        let _ = self.input_tx.send(event);
    }

    pub fn send_control_cmd(&self, cmd: ControlMessage) {
        let _ = self.ctrl_cmd_tx.send(cmd);
    }

    pub fn snapshot_hud(&self) -> LiveStreamHudStats {
        self.hud_stats
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Send a file over Stream 2+ of this live QUIC connection paced to <= 20% video budget.
    pub async fn send_file_on_session<F>(
        &self,
        file_path: &Path,
        on_progress: F,
    ) -> Result<TransferRecord>
    where
        F: FnMut(TransferRecord),
    {
        send_file_on_quic_conn(
            &self.quic_connection,
            file_path,
            &self.device_name,
            self.negotiated.bitrate_kbps,
            on_progress,
        )
        .await
    }
}

impl Drop for ActiveStreamSession {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::Relaxed);
        let _ = self.ctrl_cmd_tx.send(ControlMessage::EndStream {
            session_id: self.session_id.clone(),
        });
        if let Some(task) = self.media_task.take() {
            task.abort();
        }
        if let Some(task) = self.clipboard_task.take() {
            task.abort();
        }
        if let Some(ep) = self.quic_endpoint.take() {
            ep.close(0u32.into(), b"session closed");
        }
        if let Ok(mut count) = self.active_sessions.lock() {
            *count = count.saturating_sub(1);
        }
    }
}

/// Pair with a remote peer over unified single-port QUIC (mTLS + Stream 0).
pub async fn pair_with_peer(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    cfg: &AppConfig,
    local_caps: NodeCapabilities,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
) -> Result<()> {
    let (_guard, _ep, mut sess, _endpoint) = connect_quic_parallel(
        identity,
        device,
        cfg,
        local_caps.clone(),
        forward_backend,
    )
    .await?;

    let verification_code = format!("{:04}", rand::random::<u16>() % 10000);
    let req_id = uuid::Uuid::new_v4().to_string();
    sess.send_control(&ControlMessage::PairRequest {
        request_id: req_id,
        controller_device_id: local_caps.device_id,
        controller_name: local_caps.hostname,
        verification_code,
    })
    .await?;

    match sess.recv_control().await? {
        ControlMessage::PairDecision {
            approved: true, ..
        } => Ok(()),
        ControlMessage::PairDecision {
            approved: false,
            reason,
            ..
        } => bail!(
            "pair request rejected: {}",
            reason.unwrap_or_else(|| "denied by host".to_string())
        ),
        other => bail!("unexpected response to PairRequest: {other:?}"),
    }
}

/// Open a single-port unified QUIC streaming session with parallel LAN (<=80ms) vs EasyTier probing.
#[allow(clippy::too_many_arguments)]
pub async fn start_stream_session(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    cfg: &AppConfig,
    preset: &StreamPreset,
    local_caps: NodeCapabilities,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
    active_sessions: Arc<Mutex<usize>>,
    frame_sink: DecodedFrameSink,
    cursor_sink: CursorShapeSink,
) -> Result<ActiveStreamSession> {
    let local_caps = client_stream_capabilities(local_caps);
    let (stream_guard, quic_endpoint, mut quic_session, endpoint) = connect_quic_parallel(
        identity,
        device,
        cfg,
        local_caps.clone(),
        forward_backend,
    )
    .await?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let preferred_codec = parse_codec_preference(&preset.video_codec);
    quic_session
        .send_control(&ControlMessage::PrepareStream {
            session_id: session_id.clone(),
            spec: StreamRequestSpec {
                display_id: None,
                width: preset.width,
                height: preset.height,
                fps: Some(preset.fps),
                bitrate_kbps: preset.bitrate_kbps,
                preferred_codec,
                hdr: preset.hdr,
                yuv444: preset.yuv444,
                game_mode: preset.game_mode,
                use_virtual_display: cfg.host.auto_virtual_display,
                enable_clipboard_sync: preset.clipboard_sync,
                enable_audio: preset.enable_audio,
            },
        })
        .await?;

    let negotiated = match quic_session.recv_control().await? {
        ControlMessage::StreamReady { negotiated, .. } => negotiated,
        ControlMessage::StreamFailed { reason, .. } => {
            bail!("remote host failed to prepare stream: {reason}");
        }
        other => bail!("unexpected response to PrepareStream: {other:?}"),
    };

    if let Ok(mut count) = active_sessions.lock() {
        *count += 1;
    }

    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let audio_muted = Arc::new(AtomicBool::new(false));
    let (clip_tx, clip_rx) = mpsc::unbounded_channel();
    let clipboard_task = if preset.clipboard_sync {
        Some(spawn_clipboard_watcher(local_caps.device_id, clip_tx))
    } else {
        None
    };

    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (ctrl_cmd_tx, ctrl_cmd_rx) = mpsc::unbounded_channel();
    let hud_stats = Arc::new(Mutex::new(LiveStreamHudStats {
        route: Some(endpoint.route),
        ..Default::default()
    }));
    let quic_connection = quic_session.connection.clone();
    let media_task = spawn_client_media_pipeline(
        quic_session,
        negotiated.clone(),
        endpoint.route,
        input_rx,
        ctrl_cmd_rx,
        clip_rx,
        session_id.clone(),
        frame_sink,
        cursor_sink,
        Arc::clone(&hud_stats),
        Arc::clone(&audio_muted),
        Arc::clone(&ended),
        Arc::clone(&preempted),
    );

    info!(
        "unified QUIC stream active with {} via {:?} ({:?} {}x{}@{})",
        device.hostname,
        endpoint.route,
        negotiated.selected_codec.codec,
        negotiated.width,
        negotiated.height,
        negotiated.fps
    );

    Ok(ActiveStreamSession {
        device_id: device.device_id.clone(),
        device_name: device.hostname.clone(),
        session_id,
        endpoint,
        negotiated,
        input_tx,
        ctrl_cmd_tx,
        hud_stats,
        audio_muted,
        quic_connection,
        _stream_guard: stream_guard,
        quic_endpoint: Some(quic_endpoint),
        clipboard_task,
        media_task: Some(media_task),
        active_sessions,
        ended,
        preempted,
    })
}

/// Make-Before-Break promotion from an active EasyTier WAN tunnel to a newly discovered
/// local LAN direct QUIC path. Probes the LAN address in the background, verifies mTLS,
/// and resumes the stream session seamlessly so the caller can drop the old EasyTier session.
#[allow(clippy::too_many_arguments)]
pub async fn promote_stream_to_lan(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    lan_ipv4: &str,
    session_id: &str,
    cfg: &AppConfig,
    preset: &StreamPreset,
    local_caps: NodeCapabilities,
    active_sessions: Arc<Mutex<usize>>,
    frame_sink: DecodedFrameSink,
    cursor_sink: CursorShapeSink,
) -> Result<ActiveStreamSession> {
    let local_caps = client_stream_capabilities(local_caps);
    let lan_addr: SocketAddr = format!("{lan_ipv4}:{}", device.quic_port)
        .parse()
        .with_context(|| format!("invalid LAN promote address {lan_ipv4}:{}", device.quic_port))?;
    let expected_peer = if device.device_id.starts_with("et-") {
        None
    } else {
        Some(device.device_id.clone())
    };
    let (quic_endpoint, mut quic_session) = tokio::time::timeout(
        Duration::from_millis(800),
        connect_quic_session(
            identity,
            expected_peer,
            lan_addr,
            QuicPathProfile::LanDirect,
            local_caps.clone(),
            &cfg.easytier.network_name,
            &cfg.easytier.network_secret,
        ),
    )
    .await
    .context("LAN direct Make-Before-Break probe timed out")??;

    let preferred_codec = parse_codec_preference(&preset.video_codec);
    quic_session
        .send_control(&ControlMessage::PrepareStream {
            session_id: session_id.to_string(),
            spec: StreamRequestSpec {
                display_id: None,
                width: preset.width,
                height: preset.height,
                fps: Some(preset.fps),
                bitrate_kbps: preset.bitrate_kbps,
                preferred_codec,
                hdr: preset.hdr,
                yuv444: preset.yuv444,
                game_mode: preset.game_mode,
                use_virtual_display: cfg.host.auto_virtual_display,
                enable_clipboard_sync: preset.clipboard_sync,
                enable_audio: preset.enable_audio,
            },
        })
        .await?;

    let negotiated = match quic_session.recv_control().await? {
        ControlMessage::StreamReady { negotiated, .. } => negotiated,
        ControlMessage::StreamFailed { reason, .. } => {
            bail!("LAN promotion rejected by host: {reason}");
        }
        other => bail!("unexpected response during LAN promotion: {other:?}"),
    };

    if let Ok(mut count) = active_sessions.lock() {
        *count += 1;
    }

    let endpoint = StreamEndpoint {
        quic_addr: lan_addr.to_string(),
        route: RouteKind::LanDirect,
        is_wan_tunnel: false,
    };
    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let audio_muted = Arc::new(AtomicBool::new(false));
    let (clip_tx, clip_rx) = mpsc::unbounded_channel();
    let clipboard_task = if preset.clipboard_sync {
        Some(spawn_clipboard_watcher(local_caps.device_id, clip_tx))
    } else {
        None
    };

    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (ctrl_cmd_tx, ctrl_cmd_rx) = mpsc::unbounded_channel();
    let hud_stats = Arc::new(Mutex::new(LiveStreamHudStats {
        route: Some(RouteKind::LanDirect),
        ..Default::default()
    }));
    let quic_connection = quic_session.connection.clone();
    let media_task = spawn_client_media_pipeline(
        quic_session,
        negotiated.clone(),
        RouteKind::LanDirect,
        input_rx,
        ctrl_cmd_rx,
        clip_rx,
        session_id.to_string(),
        frame_sink,
        cursor_sink,
        Arc::clone(&hud_stats),
        Arc::clone(&audio_muted),
        Arc::clone(&ended),
        Arc::clone(&preempted),
    );

    info!(
        "Make-Before-Break promoted {} from EasyTier to LAN Direct ({})",
        device.hostname, lan_addr
    );

    Ok(ActiveStreamSession {
        device_id: device.device_id.clone(),
        device_name: device.hostname.clone(),
        session_id: session_id.to_string(),
        endpoint,
        negotiated,
        input_tx,
        ctrl_cmd_tx,
        hud_stats,
        audio_muted,
        quic_connection,
        _stream_guard: ForwardSessionGuard::empty(),
        quic_endpoint: Some(quic_endpoint),
        clipboard_task,
        media_task: Some(media_task),
        active_sessions,
        ended,
        preempted,
    })
}

/// Send a file standalone over unified single-port QUIC Stream 2+ (paced <= 20% bandwidth quota).
pub async fn send_file_to_peer<F>(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    file_path: &Path,
    cfg: &AppConfig,
    local_caps: NodeCapabilities,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
    on_progress: F,
) -> Result<TransferRecord>
where
    F: FnMut(TransferRecord),
{
    let (_guard, _ep, sess, _endpoint) =
        connect_quic_parallel(identity, device, cfg, local_caps, forward_backend).await?;
    send_file_over_quic(
        &sess,
        file_path,
        &device.hostname,
        cfg.stream_defaults.bitrate_kbps,
        on_progress,
    )
    .await
}

/// Override `supported_codecs` with the client's available decoders before opening a
/// remote stream so host negotiation never picks a codec this machine cannot decode.
fn client_stream_capabilities(mut local_caps: NodeCapabilities) -> NodeCapabilities {
    let dec_caps = fluxdesk_codec::probe_hardware_decoders();
    if !dec_caps.is_empty() {
        local_caps.media.supported_codecs = dec_caps;
    }
    local_caps
}

/// Probe LAN direct (80 ms preference window) vs EasyTier single-UDP forward in parallel.
/// If LAN completes within 80 ms, locks `RouteKind::LanDirect` without opening an EasyTier forward.
async fn connect_quic_parallel(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    cfg: &AppConfig,
    local_caps: NodeCapabilities,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
) -> Result<(
    ForwardSessionGuard,
    quinn::Endpoint,
    UnifiedQuicSession,
    StreamEndpoint,
)> {
    let remote_quic_port = device.quic_port;
    let expected_peer = if device.device_id.starts_with("et-") {
        None
    } else {
        Some(device.device_id.clone())
    };
    let lan_addr: Option<SocketAddr> = if cfg.host.transport_mode != TransportMode::EasyTierUdp {
        device
            .lan_ipv4
            .as_ref()
            .and_then(|ip| format!("{ip}:{remote_quic_port}").parse().ok())
    } else {
        None
    };

    let has_easytier = cfg.host.transport_mode != TransportMode::LanDirect
        && device.virtual_ipv4.is_some()
        && forward_backend.is_some();

    if let Some(addr) = lan_addr {
        let lan_fut = connect_quic_session(
            identity,
            expected_peer.clone(),
            addr,
            QuicPathProfile::LanDirect,
            local_caps.clone(),
            &cfg.easytier.network_name,
            &cfg.easytier.network_secret,
        );

        if !has_easytier {
            let (ep, sess) = lan_fut.await?;
            return Ok((
                ForwardSessionGuard::empty(),
                ep,
                sess,
                StreamEndpoint {
                    quic_addr: addr.to_string(),
                    route: RouteKind::LanDirect,
                    is_wan_tunnel: false,
                },
            ));
        }

        // Parallel probing: give LAN an 80 ms head-start; if not ready, race EasyTier UDP concurrently.
        tokio::pin!(lan_fut);
        match tokio::time::timeout(LAN_PROBE_RACE_WINDOW, &mut lan_fut).await {
            Ok(Ok((ep, sess))) => {
                return Ok((
                    ForwardSessionGuard::empty(),
                    ep,
                    sess,
                    StreamEndpoint {
                        quic_addr: addr.to_string(),
                        route: RouteKind::LanDirect,
                        is_wan_tunnel: false,
                    },
                ));
            }
            Ok(Err(lan_err)) => {
                warn!("LAN direct probe failed ({lan_err:#}); falling back to EasyTier single-UDP");
            }
            Err(_) => {
                // LAN did not finish within 80 ms; open EasyTier single UDP forward and race both.
                if let (Some(vip), Some(backend)) = (&device.virtual_ipv4, forward_backend.clone())
                {
                    if let Ok((et_guard, local_udp)) =
                        ForwardSessionGuard::open_single_udp(backend, vip, remote_quic_port)
                    {
                        if let Ok(et_addr) = local_udp.parse::<SocketAddr>() {
                            let et_fut = connect_quic_session(
                                identity,
                                expected_peer.clone(),
                                et_addr,
                                QuicPathProfile::EasyTierTunnel,
                                local_caps.clone(),
                                &cfg.easytier.network_name,
                                &cfg.easytier.network_secret,
                            );
                            tokio::pin!(et_fut);
                            tokio::select! {
                                Ok((ep, sess)) = &mut lan_fut => {
                                    drop(et_guard);
                                    return Ok((
                                        ForwardSessionGuard::empty(),
                                        ep,
                                        sess,
                                        StreamEndpoint {
                                            quic_addr: addr.to_string(),
                                            route: RouteKind::LanDirect,
                                            is_wan_tunnel: false,
                                        },
                                    ));
                                }
                                res = &mut et_fut => {
                                    let (ep, sess) = res?;
                                    let route = match device.route {
                                        RouteKind::EasyTierP2p => RouteKind::EasyTierP2p,
                                        _ => RouteKind::EasyTierRelay,
                                    };
                                    return Ok((
                                        et_guard,
                                        ep,
                                        sess,
                                        StreamEndpoint {
                                            quic_addr: local_udp,
                                            route,
                                            is_wan_tunnel: true,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                }
                // If EasyTier setup failed, await remaining LAN attempt.
                let (ep, sess) = lan_fut.await?;
                return Ok((
                    ForwardSessionGuard::empty(),
                    ep,
                    sess,
                    StreamEndpoint {
                        quic_addr: addr.to_string(),
                        route: RouteKind::LanDirect,
                        is_wan_tunnel: false,
                    },
                ));
            }
        }
    }

    if cfg.host.transport_mode == TransportMode::LanDirect {
        bail!(
            "device {} has no reachable LAN IP for LanDirect mode",
            device.hostname
        );
    }

    let Some(vip) = &device.virtual_ipv4 else {
        bail!("device {} has no reachable LAN or virtual IP", device.hostname);
    };
    let backend = forward_backend.context("EasyTier is not running")?;
    let (guard, local_udp) = ForwardSessionGuard::open_single_udp(backend, vip, remote_quic_port)?;
    let et_addr: SocketAddr = local_udp
        .parse()
        .with_context(|| format!("invalid EasyTier local UDP address {local_udp}"))?;
    let (ep, sess) = connect_quic_session(
        identity,
        expected_peer,
        et_addr,
        QuicPathProfile::EasyTierTunnel,
        local_caps,
        &cfg.easytier.network_name,
        &cfg.easytier.network_secret,
    )
    .await?;
    let route = match device.route {
        RouteKind::EasyTierP2p => RouteKind::EasyTierP2p,
        _ => RouteKind::EasyTierRelay,
    };
    Ok((
        guard,
        ep,
        sess,
        StreamEndpoint {
            quic_addr: local_udp,
            route,
            is_wan_tunnel: true,
        },
    ))
}

fn parse_codec_preference(raw: &str) -> Option<VideoCodec> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "h264" | "h.264" | "avc" => Some(VideoCodec::H264),
        "hevc" | "h265" | "h.265" => Some(VideoCodec::Hevc),
        "av1" => Some(VideoCodec::Av1),
        "vp9" => Some(VideoCodec::Vp9),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxdesk_proto::{
        ChromaSubsampling, MediaCapabilityOffer, OsKind, RuntimeVersions, VideoCodecCap,
    };

    #[test]
    fn client_stream_capabilities_uses_probed_decoders() {
        let caps = NodeCapabilities {
            device_id: "c1".to_string(),
            hostname: "client".to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            control_port: 0,
            quic_port: 0,
            host_enabled: true,
            virtual_display_supported: false,
            displays: Vec::new(),
            media: MediaCapabilityOffer {
                supported_codecs: vec![VideoCodecCap {
                    codec: VideoCodec::Vp9,
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Yuv420,
                    hardware: true,
                }],
                ..Default::default()
            },
            lan_addrs: Vec::new(),
            versions: RuntimeVersions::default(),
        };
        let out = client_stream_capabilities(caps);
        assert_eq!(out.media.supported_codecs, fluxdesk_codec::probe_hardware_decoders());
    }
}
