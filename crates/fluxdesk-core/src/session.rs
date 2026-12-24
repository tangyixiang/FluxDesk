use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use fluxdesk_proto::{
    ControlMessage, DeviceIdentity, DisplayInfo, InputEvent, NodeCapabilities, OsKind,
    StreamProfile, StreamRequestSpec, VideoCodec,
};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::config::{AppConfig, StreamPreset, TransportMode};
use crate::control::TransferRecord;
use crate::control::clipboard::spawn_clipboard_watcher_controlled;
use crate::discovery::DeviceSnapshot;
use crate::mux::{
    ClientMediaChannel, ControlSession, connect_control_session, send_file_over_tcp,
};
use crate::negotiation::supports_mutual_yuv444;
use crate::pipeline::{
    ClientPipelineParams, CursorShapeSink, DecodedFrameSink, LiveStreamHudStats, StreamPhase,
    StreamUiState, spawn_client_media_pipeline,
};
use crate::transport::{ForwardSessionGuard, PortForwardBackend, RouteKind, StreamEndpoint};

const LAN_PROBE_RACE_WINDOW: Duration = Duration::from_millis(80);

#[derive(Debug, Clone)]
pub struct PendingPairRequest {
    pub request_id: String,
    pub controller_name: String,
    pub pin: String,
}

/// Holds live resources for an active v4 (mTLS-TCP control + AEAD UDP media) remote desktop session.
pub struct ActiveStreamSession {
    pub device_id: String,
    pub device_name: String,
    pub session_id: String,
    pub endpoint: StreamEndpoint,
    pub negotiated: StreamProfile,
    pub remote_os: OsKind,
    pub remote_displays: Vec<DisplayInfo>,
    pub remote_virtual_display_supported: bool,
    pub remote_privacy_supported: bool,
    pub remote_display_match_supported: bool,
    pub supports_yuv444: bool,
    pub input_tx: mpsc::UnboundedSender<InputEvent>,
    pub ctrl_cmd_tx: mpsc::UnboundedSender<ControlMessage>,
    pub hud_stats: Arc<Mutex<LiveStreamHudStats>>,
    pub ui_state: watch::Receiver<StreamUiState>,
    pub audio_muted: Arc<AtomicBool>,
    pub clipboard_enabled: Arc<AtomicBool>,
    _stream_guard: ForwardSessionGuard,
    clipboard_task: Option<tokio::task::JoinHandle<()>>,
    media_task: Option<tokio::task::JoinHandle<()>>,
    active_sessions: Arc<Mutex<usize>>,
    ended: Arc<AtomicBool>,
    preempted: Arc<AtomicBool>,
    session_released: bool,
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

    pub fn set_clipboard_enabled(&self, enabled: bool) {
        self.clipboard_enabled.store(enabled, Ordering::Relaxed);
        let _ = self
            .ctrl_cmd_tx
            .send(ControlMessage::ClipboardSyncToggle { enabled });
    }

    pub fn is_clipboard_enabled(&self) -> bool {
        self.clipboard_enabled.load(Ordering::Relaxed)
    }

    /// Gracefully signal `EndStream` over mTLS-TCP and wait briefly for flush before teardown.
    pub async fn close(&mut self) {
        self.ended.store(true, Ordering::Relaxed);
        let _ = self.ctrl_cmd_tx.send(ControlMessage::EndStream {
            session_id: self.session_id.clone(),
        });
        if let Some(mut task) = self.media_task.take() {
            match tokio::time::timeout(Duration::from_millis(80), &mut task).await {
                Ok(_) => {}
                Err(_) => task.abort(),
            }
        }
        if let Some(task) = self.clipboard_task.take() {
            task.abort();
        }
        if !self.session_released {
            self.session_released = true;
            if let Ok(mut count) = self.active_sessions.lock() {
                *count = count.saturating_sub(1);
            }
        }
    }

    /// Update displayed route transparently when EasyTier upgrades Relay -> P2P,
    /// without clobbering an already-active native direct UDP P2P hot-upgrade.
    pub fn update_observed_route(&mut self, route: RouteKind) {
        if self.endpoint.is_wan_tunnel
            && matches!(route, RouteKind::EasyTierP2p | RouteKind::EasyTierRelay)
        {
            self.endpoint.route = route;
            if let Ok(mut hud) = self.hud_stats.lock() {
                if hud.route != Some(RouteKind::DirectUdpP2p) {
                    hud.route = Some(route);
                }
            }
        }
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

    pub fn snapshot_ui_state(&self) -> StreamUiState {
        self.ui_state.borrow().clone()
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
        if !self.session_released {
            self.session_released = true;
            if let Ok(mut count) = self.active_sessions.lock() {
                *count = count.saturating_sub(1);
            }
        }
    }
}

/// Pair with a remote peer over mTLS-TCP control channel.
pub async fn pair_with_peer(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    cfg: &AppConfig,
    local_caps: NodeCapabilities,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
) -> Result<()> {
    let (_guard, mut sess, _endpoint) = connect_transport_parallel(
        identity,
        device,
        cfg,
        local_caps.clone(),
        forward_backend,
        false,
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

/// Open a v4 remote desktop streaming session (mTLS-TCP control + AEAD native UDP media)
/// with parallel LAN (<=80ms) vs EasyTier probing.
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
    let (stream_guard, mut control_session, mut endpoint) = connect_transport_parallel(
        identity,
        device,
        cfg,
        local_caps.clone(),
        forward_backend.clone(),
        true,
    )
    .await?;

    let local_primary_display = local_caps
        .displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| local_caps.displays.first());
    let client_vp_w = local_primary_display.map(|d| d.width);
    let client_vp_h = local_primary_display.map(|d| d.height);

    let session_id = uuid::Uuid::new_v4().to_string();
    let preferred_codec = parse_codec_preference(&preset.video_codec);
    control_session
        .send_control(&ControlMessage::PrepareStream {
            session_id: session_id.clone(),
            spec: StreamRequestSpec {
                display_id: preset.display_id.clone(),
                width: preset.width,
                height: preset.height,
                fps: Some(preset.fps),
                bitrate_kbps: preset.bitrate_kbps,
                preferred_codec,
                hdr: preset.hdr,
                yuv444: preset.yuv444,
                game_mode: !preset.swap_cmd_ctrl,
                use_virtual_display: cfg.host.auto_virtual_display,
                enable_clipboard_sync: preset.clipboard_sync,
                enable_audio: preset.enable_audio,
                match_client_resolution: preset.match_client_resolution && preset.width.is_none(),
                client_viewport_width: client_vp_w,
                client_viewport_height: client_vp_h,
            },
            client_decoders: local_caps.media.decoders.clone(),
            prefer_compat_mode: cfg.host.compat_mode,
        })
        .await?;

    let (session_epoch, negotiated, available_tiers, media_port, media_token, media_key) =
        match control_session.recv_control().await? {
            ControlMessage::StreamReady {
                session_epoch,
                active_profile,
                available_tiers,
                media_port,
                media_token,
                media_key,
                ..
            } => (
                session_epoch,
                active_profile,
                available_tiers,
                media_port,
                media_token,
                media_key,
            ),
            ControlMessage::StreamFailed { reason, .. } => {
                bail!("remote host failed to prepare stream: {reason}");
            }
            other => bail!("unexpected response to PrepareStream: {other:?}"),
        };

    // Resolve UDP media destination (same port on LAN IP, or EasyTier local UDP forward).
    let media_addr: SocketAddr = if !endpoint.is_wan_tunnel {
        let mut ctrl_sa: SocketAddr = endpoint.control_addr.parse()?;
        if media_port != 0 {
            ctrl_sa.set_port(media_port);
        }
        endpoint.media_addr = ctrl_sa.to_string();
        ctrl_sa
    } else {
        endpoint
            .media_addr
            .parse()
            .with_context(|| format!("invalid EasyTier local UDP media addr {}", endpoint.media_addr))?
    };

    let media_channel = ClientMediaChannel::connect(media_addr, media_token, media_key).await?;
    let init_rtt = media_channel
        .handshake(Duration::from_secs(4))
        .await
        .with_context(|| format!("UDP media handshake failed ({media_addr})"))?;
    info!(
        "UDP media plane connected to {} (rtt={:.1}ms)",
        media_addr,
        init_rtt.as_secs_f32() * 1000.0
    );

    if let Ok(mut count) = active_sessions.lock() {
        *count += 1;
    }

    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let audio_muted = Arc::new(AtomicBool::new(false));
    let clipboard_enabled = Arc::new(AtomicBool::new(preset.clipboard_sync));
    let clipboard_shared_hash = Arc::new(Mutex::new(None));
    let (clip_tx, clip_rx) = mpsc::unbounded_channel();
    let clipboard_task = Some(spawn_clipboard_watcher_controlled(
        local_caps.device_id.clone(),
        clip_tx,
        Arc::clone(&clipboard_shared_hash),
        Arc::clone(&clipboard_enabled),
    ));

    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (ctrl_cmd_tx, ctrl_cmd_rx) = mpsc::unbounded_channel();
    let hud_stats = Arc::new(Mutex::new(LiveStreamHudStats {
        route: Some(endpoint.route),
        ..Default::default()
    }));
    let mut initial_ui = StreamUiState::initial(
        StreamPhase::Negotiating,
        session_epoch,
        available_tiers,
        &negotiated,
    );
    initial_ui.compat_mode = cfg.host.compat_mode;
    let (ui_state_tx, ui_state_rx) = watch::channel(initial_ui);
    let remote_os = control_session.peer_capabilities.os;
    let remote_displays = control_session.peer_capabilities.displays.clone();
    let remote_virtual_display_supported =
        control_session.peer_capabilities.virtual_display_supported;
    let remote_privacy_supported = remote_os == OsKind::Windows;
    let remote_display_match_supported = remote_os == OsKind::Windows;
    let supports_yuv444 =
        supports_mutual_yuv444(&control_session.peer_capabilities, &local_caps.media.decoders);
    let mut client_params = ClientPipelineParams::new(
        negotiated.clone(),
        session_epoch,
        available_tiers,
        endpoint.route,
        session_id.clone(),
        frame_sink,
        cursor_sink,
        Arc::clone(&hud_stats),
        Arc::clone(&audio_muted),
        Arc::clone(&ended),
        Arc::clone(&preempted),
        ui_state_tx,
    );
    client_params.clipboard_enabled = Arc::clone(&clipboard_enabled);
    client_params.clipboard_shared_hash = clipboard_shared_hash;
    client_params.initial_compat_mode = cfg.host.compat_mode;
    client_params.stun_servers = cfg.host.stun_servers.clone();
    let media_task = spawn_client_media_pipeline(
        control_session,
        media_channel,
        client_params,
        input_rx,
        ctrl_cmd_rx,
        clip_rx,
    );

    info!(
        "v4 TCP+UDP stream active with {} via {:?} ({:?} {}x{}@{} yuv444={})",
        device.hostname,
        endpoint.route,
        negotiated.codec,
        negotiated.encode_width,
        negotiated.encode_height,
        negotiated.fps,
        negotiated.yuv444
    );

    Ok(ActiveStreamSession {
        device_id: device.device_id.clone(),
        device_name: device.hostname.clone(),
        session_id,
        endpoint,
        negotiated,
        remote_os,
        remote_displays,
        remote_virtual_display_supported,
        remote_privacy_supported,
        remote_display_match_supported,
        supports_yuv444,
        input_tx,
        ctrl_cmd_tx,
        hud_stats,
        ui_state: ui_state_rx,
        audio_muted,
        clipboard_enabled,
        _stream_guard: stream_guard,
        clipboard_task,
        media_task: Some(media_task),
        active_sessions,
        ended,
        preempted,
        session_released: false,
    })
}

/// Make-Before-Break promotion from EasyTier WAN tunnel to newly discovered local LAN direct path.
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
    let lan_addr: SocketAddr = format!("{lan_ipv4}:{}", device.quic_port)
        .parse()
        .with_context(|| format!("invalid LAN promote address {lan_ipv4}:{}", device.quic_port))?;
    let expected_peer = if device.device_id.starts_with("et-") {
        None
    } else {
        Some(device.device_id.clone())
    };
    let mut control_session = tokio::time::timeout(
        Duration::from_millis(800),
        connect_control_session(
            identity,
            expected_peer,
            lan_addr,
            false,
            local_caps.clone(),
            &cfg.easytier.network_name,
            &cfg.easytier.network_secret,
        ),
    )
    .await
    .context("LAN direct Make-Before-Break probe timed out")??;

    let preferred_codec = parse_codec_preference(&preset.video_codec);
    control_session
        .send_control(&ControlMessage::PrepareStream {
            session_id: session_id.to_string(),
            spec: StreamRequestSpec {
                display_id: preset.display_id.clone(),
                width: preset.width,
                height: preset.height,
                fps: Some(preset.fps),
                bitrate_kbps: preset.bitrate_kbps,
                preferred_codec,
                hdr: preset.hdr,
                yuv444: preset.yuv444,
                game_mode: !preset.swap_cmd_ctrl,
                use_virtual_display: cfg.host.auto_virtual_display,
                enable_clipboard_sync: preset.clipboard_sync,
                enable_audio: preset.enable_audio,
                match_client_resolution: preset.match_client_resolution && preset.width.is_none(),
                client_viewport_width: None,
                client_viewport_height: None,
            },
            client_decoders: local_caps.media.decoders.clone(),
            prefer_compat_mode: cfg.host.compat_mode,
        })
        .await?;

    let (session_epoch, negotiated, available_tiers, media_port, media_token, media_key) =
        match control_session.recv_control().await? {
            ControlMessage::StreamReady {
                session_epoch,
                active_profile,
                available_tiers,
                media_port,
                media_token,
                media_key,
                ..
            } => (
                session_epoch,
                active_profile,
                available_tiers,
                media_port,
                media_token,
                media_key,
            ),
            ControlMessage::StreamFailed { reason, .. } => {
                bail!("LAN promotion rejected by host: {reason}");
            }
            other => bail!("unexpected response during LAN promotion: {other:?}"),
        };

    let mut media_sa = lan_addr;
    if media_port != 0 {
        media_sa.set_port(media_port);
    }
    let media_channel = ClientMediaChannel::connect(media_sa, media_token, media_key).await?;
    media_channel
        .handshake(Duration::from_secs(2))
        .await
        .context("LAN promotion UDP handshake failed")?;

    if let Ok(mut count) = active_sessions.lock() {
        *count += 1;
    }

    let endpoint = StreamEndpoint {
        control_addr: lan_addr.to_string(),
        media_addr: media_sa.to_string(),
        route: RouteKind::LanDirect,
        is_wan_tunnel: false,
    };
    let ended = Arc::new(AtomicBool::new(false));
    let preempted = Arc::new(AtomicBool::new(false));
    let audio_muted = Arc::new(AtomicBool::new(false));
    let clipboard_enabled = Arc::new(AtomicBool::new(preset.clipboard_sync));
    let clipboard_shared_hash = Arc::new(Mutex::new(None));
    let (clip_tx, clip_rx) = mpsc::unbounded_channel();
    let clipboard_task = Some(spawn_clipboard_watcher_controlled(
        local_caps.device_id.clone(),
        clip_tx,
        Arc::clone(&clipboard_shared_hash),
        Arc::clone(&clipboard_enabled),
    ));

    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (ctrl_cmd_tx, ctrl_cmd_rx) = mpsc::unbounded_channel();
    let hud_stats = Arc::new(Mutex::new(LiveStreamHudStats {
        route: Some(RouteKind::LanDirect),
        ..Default::default()
    }));
    let mut initial_ui = StreamUiState::initial(
        StreamPhase::Negotiating,
        session_epoch,
        available_tiers,
        &negotiated,
    );
    initial_ui.compat_mode = cfg.host.compat_mode;
    let (ui_state_tx, ui_state_rx) = watch::channel(initial_ui);
    let remote_os = control_session.peer_capabilities.os;
    let remote_displays = control_session.peer_capabilities.displays.clone();
    let remote_virtual_display_supported =
        control_session.peer_capabilities.virtual_display_supported;
    let remote_privacy_supported = remote_os == OsKind::Windows;
    let remote_display_match_supported = remote_os == OsKind::Windows;
    let supports_yuv444 =
        supports_mutual_yuv444(&control_session.peer_capabilities, &local_caps.media.decoders);
    let mut client_params = ClientPipelineParams::new(
        negotiated.clone(),
        session_epoch,
        available_tiers,
        RouteKind::LanDirect,
        session_id.to_string(),
        frame_sink,
        cursor_sink,
        Arc::clone(&hud_stats),
        Arc::clone(&audio_muted),
        Arc::clone(&ended),
        Arc::clone(&preempted),
        ui_state_tx,
    );
    client_params.clipboard_enabled = Arc::clone(&clipboard_enabled);
    client_params.clipboard_shared_hash = clipboard_shared_hash;
    client_params.initial_compat_mode = cfg.host.compat_mode;
    client_params.stun_servers = cfg.host.stun_servers.clone();
    let media_task = spawn_client_media_pipeline(
        control_session,
        media_channel,
        client_params,
        input_rx,
        ctrl_cmd_rx,
        clip_rx,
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
        remote_os,
        remote_displays,
        remote_virtual_display_supported,
        remote_privacy_supported,
        remote_display_match_supported,
        supports_yuv444,
        input_tx,
        ctrl_cmd_tx,
        hud_stats,
        ui_state: ui_state_rx,
        audio_muted,
        clipboard_enabled,
        _stream_guard: ForwardSessionGuard::empty(),
        clipboard_task,
        media_task: Some(media_task),
        active_sessions,
        ended,
        preempted,
        session_released: false,
    })
}

/// Send a file over a dedicated background mTLS-TCP connection (paced <= 20% bandwidth quota).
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
    let (_guard, mut sess, _endpoint) = connect_transport_parallel(
        identity,
        device,
        cfg,
        local_caps,
        forward_backend,
        false,
    )
    .await?;
    send_file_over_tcp(
        &mut sess,
        file_path,
        &device.hostname,
        cfg.stream_defaults.bitrate_kbps,
        on_progress,
    )
    .await
}

/// Probe LAN direct (80 ms preference window) vs EasyTier dual TCP+UDP forward in parallel.
async fn connect_transport_parallel(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    cfg: &AppConfig,
    local_caps: NodeCapabilities,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
    open_media_udp: bool,
) -> Result<(ForwardSessionGuard, ControlSession, StreamEndpoint)> {
    let remote_port = device.quic_port;
    let expected_peer = if device.device_id.starts_with("et-") {
        None
    } else {
        Some(device.device_id.clone())
    };
    let lan_addr: Option<SocketAddr> = if cfg.host.transport_mode != TransportMode::EasyTierUdp {
        device
            .lan_ipv4
            .as_ref()
            .and_then(|ip| format!("{ip}:{remote_port}").parse().ok())
    } else {
        None
    };

    let has_easytier = cfg.host.transport_mode != TransportMode::LanDirect
        && device.virtual_ipv4.is_some()
        && forward_backend.is_some();

    if let Some(addr) = lan_addr {
        let lan_fut = connect_control_session(
            identity,
            expected_peer.clone(),
            addr,
            false,
            local_caps.clone(),
            &cfg.easytier.network_name,
            &cfg.easytier.network_secret,
        );

        if !has_easytier {
            let sess = lan_fut.await?;
            return Ok((
                ForwardSessionGuard::empty(),
                sess,
                StreamEndpoint {
                    control_addr: addr.to_string(),
                    media_addr: addr.to_string(),
                    route: RouteKind::LanDirect,
                    is_wan_tunnel: false,
                },
            ));
        }

        tokio::pin!(lan_fut);
        match tokio::time::timeout(LAN_PROBE_RACE_WINDOW, &mut lan_fut).await {
            Ok(Ok(sess)) => {
                return Ok((
                    ForwardSessionGuard::empty(),
                    sess,
                    StreamEndpoint {
                        control_addr: addr.to_string(),
                        media_addr: addr.to_string(),
                        route: RouteKind::LanDirect,
                        is_wan_tunnel: false,
                    },
                ));
            }
            Ok(Err(lan_err)) => {
                warn!("LAN direct TCP probe failed ({lan_err:#}); falling back to EasyTier");
            }
            Err(_) => {
                if let (Some(vip), Some(backend)) = (&device.virtual_ipv4, forward_backend.clone())
                {
                    let et_open = if open_media_udp {
                        ForwardSessionGuard::open_dual_control_media(
                            backend,
                            vip,
                            remote_port,
                            remote_port,
                        )
                    } else {
                        ForwardSessionGuard::open_single_tcp(backend, vip, remote_port)
                            .map(|(g, tcp)| (g, tcp.clone(), tcp))
                    };
                    if let Ok((et_guard, local_tcp, local_udp)) = et_open {
                        if let Ok(et_tcp_addr) = local_tcp.parse::<SocketAddr>() {
                            let et_fut = connect_control_session(
                                identity,
                                expected_peer.clone(),
                                et_tcp_addr,
                                true,
                                local_caps.clone(),
                                &cfg.easytier.network_name,
                                &cfg.easytier.network_secret,
                            );
                            tokio::pin!(et_fut);
                            tokio::select! {
                                Ok(sess) = &mut lan_fut => {
                                    drop(et_guard);
                                    return Ok((
                                        ForwardSessionGuard::empty(),
                                        sess,
                                        StreamEndpoint {
                                            control_addr: addr.to_string(),
                                            media_addr: addr.to_string(),
                                            route: RouteKind::LanDirect,
                                            is_wan_tunnel: false,
                                        },
                                    ));
                                }
                                res = &mut et_fut => {
                                    let sess = res?;
                                    let route = match device.route {
                                        RouteKind::EasyTierP2p => RouteKind::EasyTierP2p,
                                        _ => RouteKind::EasyTierRelay,
                                    };
                                    return Ok((
                                        et_guard,
                                        sess,
                                        StreamEndpoint {
                                            control_addr: local_tcp,
                                            media_addr: local_udp,
                                            route,
                                            is_wan_tunnel: true,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                }
                let sess = lan_fut.await?;
                return Ok((
                    ForwardSessionGuard::empty(),
                    sess,
                    StreamEndpoint {
                        control_addr: addr.to_string(),
                        media_addr: addr.to_string(),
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
    let (guard, local_tcp, local_udp) = if open_media_udp {
        ForwardSessionGuard::open_dual_control_media(backend, vip, remote_port, remote_port)?
    } else {
        let (g, tcp) = ForwardSessionGuard::open_single_tcp(backend, vip, remote_port)?;
        (g, tcp.clone(), tcp)
    };
    let et_tcp_addr: SocketAddr = local_tcp
        .parse()
        .with_context(|| format!("invalid EasyTier local TCP address {local_tcp}"))?;
    let sess = connect_control_session(
        identity,
        expected_peer,
        et_tcp_addr,
        true,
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
        sess,
        StreamEndpoint {
            control_addr: local_tcp,
            media_addr: local_udp,
            route,
            is_wan_tunnel: true,
        },
    ))
}

fn parse_codec_preference(raw: &str) -> Option<VideoCodec> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "h264" | "h.264" | "avc" => Some(VideoCodec::H264),
        "hevc" | "h265" | "h.265" => Some(VideoCodec::Hevc),
        "vp9" => Some(VideoCodec::Vp9),
        _ => None,
    }
}
