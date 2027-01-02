use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use fluxdesk_platform::LOG_TRANSFER;
use fluxdesk_proto::{
    AUTH_PASSWORD_REQUIRED_PREFIX, ControlMessage, DeviceIdentity, DisplayInfo, InputEvent,
    NodeCapabilities, OsKind, PowerActionKind, StreamProfile, StreamRequestSpec, VideoCodec,
};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::config::{AppConfig, StreamPreset, TransportMode};
use crate::control::TransferRecord;
use crate::control::clipboard::spawn_clipboard_watcher_controlled;
use crate::discovery::DeviceSnapshot;
use crate::mux::{
    ClientMediaChannel, ControlSession, connect_control_session_with_password, send_file_over_tcp,
};
use crate::negotiation::supports_mutual_hw_yuv444;
use crate::negotiation::supports_mutual_yuv444;
use crate::pipeline::{
    ClientPipelineParams, CursorShapeSink, DecodedFrameSink, LiveStreamHudStats, StreamExitReason,
    StreamPhase, StreamUiState, spawn_client_media_pipeline,
};
use crate::transport::{ForwardSessionGuard, PortForwardBackend, RouteKind, StreamEndpoint};

const LAN_PROBE_RACE_WINDOW: Duration = Duration::from_millis(600);

/// Holds live resources for an active v5 (mTLS-TCP control + AEAD UDP media) remote desktop session.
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
    pub supports_hw_yuv444: bool,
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
    exit_reason: Arc<AtomicU8>,
    session_released: bool,
}

impl ActiveStreamSession {
    pub fn has_exited(&mut self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    pub fn was_preempted(&self) -> bool {
        self.preempted.load(Ordering::Relaxed)
    }

    pub fn exit_reason(&self) -> StreamExitReason {
        StreamExitReason::from_u8(self.exit_reason.load(Ordering::Acquire))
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
        let _ = self.exit_reason.compare_exchange(
            StreamExitReason::Running.as_u8(),
            StreamExitReason::LocalClosed.as_u8(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.ended.store(true, Ordering::Relaxed);
        let _ = self.ctrl_cmd_tx.send(ControlMessage::EndStream {
            session_id: self.session_id.clone(),
        });
        if let Some(mut task) = self.media_task.take() {
            match tokio::time::timeout(Duration::from_millis(120), &mut task).await {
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
        let _ = self.exit_reason.compare_exchange(
            StreamExitReason::Running.as_u8(),
            StreamExitReason::LocalClosed.as_u8(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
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

/// Request a remote power action (reboot, shutdown, lock screen) over the authenticated mTLS-TCP
/// control channel without requiring an active video streaming session.
pub async fn send_power_action_to_peer(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    action: PowerActionKind,
    cfg: &AppConfig,
    local_caps: NodeCapabilities,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
    access_password: Option<&str>,
) -> Result<()> {
    let (_guard, mut sess, _endpoint) = connect_transport_parallel(
        identity,
        device,
        cfg,
        local_caps,
        forward_backend,
        false,
        access_password,
    )
    .await?;

    sess.send_control(&ControlMessage::PowerAction { action })
        .await?;

    match tokio::time::timeout(Duration::from_secs(8), sess.recv_control()).await {
        Ok(Ok(ControlMessage::PowerActionResult { ok: true, .. })) => Ok(()),
        Ok(Ok(ControlMessage::PowerActionResult {
            ok: false,
            reason,
        })) => bail!(
            "{}",
            reason.unwrap_or_else(|| format!("远端拒绝执行{}", action.label()))
        ),
        Ok(Ok(other)) => bail!("unexpected response to PowerAction: {other:?}"),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!("等待远端响应{}超时", action.label()),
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
    access_password: Option<&str>,
) -> Result<ActiveStreamSession> {
    let (stream_guard, mut control_session, mut endpoint) = connect_transport_parallel(
        identity,
        device,
        cfg,
        local_caps.clone(),
        forward_backend.clone(),
        true,
        access_password,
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
    let ctrl_sa: SocketAddr = endpoint
        .control_addr
        .parse()
        .with_context(|| format!("invalid control addr {}", endpoint.control_addr))?;
    let expected_peer = Some(control_session.verified_peer_device_id.clone());
    let clipboard_channel_rx = spawn_client_clipboard_channel_connector(
        identity.clone(),
        expected_peer,
        ctrl_sa,
        endpoint.is_wan_tunnel,
        local_caps.clone(),
        cfg.easytier.network_name.clone(),
        cfg.easytier.network_secret.clone(),
        access_password.map(str::to_string),
        session_id.clone(),
    );

    let media_addr: SocketAddr = if !endpoint.is_wan_tunnel {
        let mut media_sa = ctrl_sa;
        if media_port != 0 {
            media_sa.set_port(media_port);
        }
        endpoint.media_addr = media_sa.to_string();
        media_sa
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
    let exit_reason = Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8()));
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
    let supports_hw_yuv444 =
        supports_mutual_hw_yuv444(&control_session.peer_capabilities, &local_caps.media.decoders);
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
    client_params.exit_reason = Arc::clone(&exit_reason);
    client_params.clipboard_enabled = Arc::clone(&clipboard_enabled);
    client_params.clipboard_shared_hash = clipboard_shared_hash;
    client_params.clipboard_channel_rx = Some(clipboard_channel_rx);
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
        supports_hw_yuv444,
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
        exit_reason,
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
    access_password: Option<&str>,
) -> Result<ActiveStreamSession> {
    let lan_addr: SocketAddr = format!("{lan_ipv4}:{}", device.service_port)
        .parse()
        .with_context(|| format!("invalid LAN promote address {lan_ipv4}:{}", device.service_port))?;
    let expected_peer = if device.device_id.starts_with("et-") {
        None
    } else {
        Some(device.device_id.clone())
    };
    let mut control_session = tokio::time::timeout(
        Duration::from_millis(800),
        connect_control_session_with_password(
            identity,
            expected_peer,
            lan_addr,
            false,
            local_caps.clone(),
            &cfg.easytier.network_name,
            &cfg.easytier.network_secret,
            access_password,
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

    let clipboard_channel_rx = spawn_client_clipboard_channel_connector(
        identity.clone(),
        Some(control_session.verified_peer_device_id.clone()),
        lan_addr,
        false,
        local_caps.clone(),
        cfg.easytier.network_name.clone(),
        cfg.easytier.network_secret.clone(),
        access_password.map(str::to_string),
        session_id.to_string(),
    );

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
    let exit_reason = Arc::new(AtomicU8::new(StreamExitReason::Running.as_u8()));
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
    let supports_hw_yuv444 =
        supports_mutual_hw_yuv444(&control_session.peer_capabilities, &local_caps.media.decoders);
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
    client_params.exit_reason = Arc::clone(&exit_reason);
    client_params.clipboard_enabled = Arc::clone(&clipboard_enabled);
    client_params.clipboard_shared_hash = clipboard_shared_hash;
    client_params.clipboard_channel_rx = Some(clipboard_channel_rx);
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
        supports_hw_yuv444,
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
        exit_reason,
        session_released: false,
    })
}

/// Open a dedicated secondary mTLS-TCP connection for bulk clipboard payloads so large file/image
/// copies never head-of-line block real-time clicks or keystrokes on the primary control stream.
#[allow(clippy::too_many_arguments)]
fn spawn_client_clipboard_channel_connector(
    identity: DeviceIdentity,
    expected_peer: Option<String>,
    control_addr: SocketAddr,
    is_wan_tunnel: bool,
    local_caps: NodeCapabilities,
    network_name: String,
    network_secret: String,
    access_password: Option<String>,
    session_id: String,
) -> mpsc::UnboundedReceiver<ControlSession> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        const RETRY_DELAYS_SECS: [u64; 4] = [0, 2, 4, 8];
        for (idx, delay_secs) in RETRY_DELAYS_SECS.iter().enumerate() {
            if tx.is_closed() {
                return;
            }
            if *delay_secs > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(*delay_secs)) => {}
                    _ = tx.closed() => return,
                }
            }
            let attempt = idx + 1;
            let connect_res = tokio::time::timeout(
                Duration::from_secs(5),
                connect_control_session_with_password(
                    &identity,
                    expected_peer.clone(),
                    control_addr,
                    is_wan_tunnel,
                    local_caps.clone(),
                    &network_name,
                    &network_secret,
                    access_password.as_deref(),
                ),
            )
            .await;
            let mut sess = match connect_res {
                Ok(Ok(s)) => s,
                Ok(Err(err)) => {
                    warn!(
                        target: LOG_TRANSFER,
                        "dedicated clipboard channel connect attempt {}/{} failed ({err:#})",
                        attempt,
                        RETRY_DELAYS_SECS.len()
                    );
                    continue;
                }
                Err(_) => {
                    warn!(
                        target: LOG_TRANSFER,
                        "dedicated clipboard channel connect attempt {}/{} timed out",
                        attempt,
                        RETRY_DELAYS_SECS.len()
                    );
                    continue;
                }
            };
            if let Err(err) = sess
                .send_control(&ControlMessage::AttachClipboardChannel {
                    session_id: session_id.clone(),
                })
                .await
            {
                warn!(
                    target: LOG_TRANSFER,
                    "failed to send AttachClipboardChannel on attempt {}/{} ({err:#})",
                    attempt,
                    RETRY_DELAYS_SECS.len()
                );
                continue;
            }
            let _ = tx.send(sess);
            return;
        }
        warn!(
            target: LOG_TRANSFER,
            "dedicated clipboard channel unavailable after {} attempts; clipboard sync unavailable for this session",
            RETRY_DELAYS_SECS.len()
        );
    });
    rx
}

/// Send a file over a dedicated background mTLS-TCP connection (paced <= 20% bandwidth quota).
#[allow(clippy::too_many_arguments)]
pub async fn send_file_to_peer<F>(
    identity: &DeviceIdentity,
    device: &DeviceSnapshot,
    file_path: &Path,
    cfg: &AppConfig,
    local_caps: NodeCapabilities,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
    access_password: Option<&str>,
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
        access_password,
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
    access_password: Option<&str>,
) -> Result<(ForwardSessionGuard, ControlSession, StreamEndpoint)> {
    let remote_port = device.service_port;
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
        let lan_fut = connect_control_session_with_password(
            identity,
            expected_peer.clone(),
            addr,
            false,
            local_caps.clone(),
            &cfg.easytier.network_name,
            &cfg.easytier.network_secret,
            access_password,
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
                let err_text = format!("{lan_err:#}");
                if err_text.contains(AUTH_PASSWORD_REQUIRED_PREFIX) {
                    return Err(lan_err);
                }
                warn!("LAN direct TCP probe failed ({err_text}); falling back to EasyTier");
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
                            let et_fut = connect_control_session_with_password(
                                identity,
                                expected_peer.clone(),
                                et_tcp_addr,
                                true,
                                local_caps.clone(),
                                &cfg.easytier.network_name,
                                &cfg.easytier.network_secret,
                                access_password,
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
    let sess = connect_control_session_with_password(
        identity,
        expected_peer,
        et_tcp_addr,
        true,
        local_caps,
        &cfg.easytier.network_name,
        &cfg.easytier.network_secret,
        access_password,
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
