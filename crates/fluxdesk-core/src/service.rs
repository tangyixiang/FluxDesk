use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use fluxdesk_codec::probe_supported_codecs;
use fluxdesk_platform::{
    DisplayManager, FluxDeskPaths, PermissionCheck, SecretStore, check_permissions,
    local_ipv4_addresses, machine_hostname, recover_displays_if_sentinel_present,
};
use fluxdesk_proto::{
    ChromaSubsampling, ControlMessage, DeviceIdentity, MediaCapabilityAnswer, MediaCapabilityOffer,
    NodeCapabilities, OsKind, RuntimeVersions, StreamRequestSpec, VideoCodec, VideoCodecCap,
};
use tokio::sync::{broadcast, oneshot};
use tracing::{info, warn};

use crate::config::{AppConfig, StreamPreset};
use crate::control::{ControlServer, ControlServerHooks, TransferRecord};
use crate::discovery::{DeviceSnapshot, LanDiscovery, merge_discovered_devices};
use crate::identity_store::{load_existing_identity, load_or_create_identity};
use crate::mux::{
    CloseReason, DEFAULT_RECONNECT_GRACE, HostSessionCoordinator, QuicServer, ReliableChannelKind,
    UnifiedQuicSession, receive_file_over_quic, send_file_on_quic_conn,
};
use crate::pipeline::{
    CursorShapeSink, DecodedFrameSink, HostPipelineParams, spawn_host_media_pipeline,
};
use crate::runtime::easytier::{EasyTierPeer, EasyTierSupervisor, locate_easytier_binaries};
use crate::session::{
    ActiveStreamSession, PendingPairRequest, pair_with_peer, promote_stream_to_lan,
    send_file_to_peer, start_stream_session,
};
use crate::transport::{PortForwardBackend, RouteKind};

#[derive(Debug, Clone)]
pub enum EngineEvent {
    DevicesUpdated(Vec<DeviceSnapshot>),
    PairApprovalNeeded(PendingPairRequest),
    TransferUpdated(TransferRecord),
    StatusMessage(String),
}

/// Core orchestration facade coordinating config, discovery, EasyTier sidecar,
/// unified QUIC control/media endpoints, and active streaming sessions.
pub struct FluxDeskEngine {
    pub paths: FluxDeskPaths,
    pub identity: DeviceIdentity,
    pub config: Arc<RwLock<AppConfig>>,
    lan: Option<LanDiscovery>,
    easytier: Option<Arc<Mutex<EasyTierSupervisor>>>,
    control_server: Option<ControlServer>,
    quic_server: Option<QuicServer>,
    events_tx: broadcast::Sender<EngineEvent>,
    pending_pairs: Arc<Mutex<HashMap<String, oneshot::Sender<(bool, Option<String>)>>>>,
    active_sessions: Arc<Mutex<usize>>,
    prepared_streams: Arc<Mutex<HashMap<String, MediaCapabilityAnswer>>>,
    host_coordinator: Arc<Mutex<HostSessionCoordinator>>,
    active_host_shutdown: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    active_host_preempt: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    last_host_negotiated: Arc<Mutex<Option<(MediaCapabilityAnswer, bool)>>>,
}

impl FluxDeskEngine {
    pub fn init(paths: FluxDeskPaths) -> Result<Self> {
        paths.ensure_dirs()?;
        let config = AppConfig::load_or_default(&paths.config_file())?;
        let secrets = SecretStore::for_paths(&paths);
        let identity = load_or_create_identity(&secrets, &paths)?;
        let (events_tx, _) = broadcast::channel(128);

        Ok(Self {
            paths,
            identity,
            config: Arc::new(RwLock::new(config)),
            lan: None,
            easytier: None,
            control_server: None,
            quic_server: None,
            events_tx,
            pending_pairs: Arc::new(Mutex::new(HashMap::new())),
            active_sessions: Arc::new(Mutex::new(0)),
            prepared_streams: Arc::new(Mutex::new(HashMap::new())),
            host_coordinator: Arc::new(Mutex::new(HostSessionCoordinator::new())),
            active_host_shutdown: Arc::new(Mutex::new(None)),
            active_host_preempt: Arc::new(Mutex::new(None)),
            last_host_negotiated: Arc::new(Mutex::new(None)),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events_tx.subscribe()
    }

    pub fn local_hostname(&self) -> String {
        self.config
            .read()
            .ok()
            .and_then(|c| c.device_name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(machine_hostname)
    }

    pub fn permissions(&self) -> PermissionCheck {
        check_permissions()
    }

    pub fn has_active_session(&self) -> bool {
        self.active_sessions
            .lock()
            .map(|c| *c > 0)
            .unwrap_or(false)
    }

    pub fn save_config(&self, new_cfg: AppConfig) -> Result<()> {
        new_cfg.save(&self.paths.config_file())?;
        if let Ok(mut guard) = self.config.write() {
            *guard = new_cfg;
        }
        Ok(())
    }

    pub fn runtime_versions(&self) -> RuntimeVersions {
        let cfg = self.config.read().unwrap();
        let easytier = locate_easytier_binaries(
            &self.paths.easytier_dir(),
            cfg.overrides.easytier_core.as_deref(),
            cfg.overrides.easytier_cli.as_deref(),
        )
        .map(|_| "sidecar".to_string());

        RuntimeVersions {
            fluxdesk: env!("CARGO_PKG_VERSION").to_string(),
            easytier,
        }
    }

    pub fn build_local_capabilities(&self) -> NodeCapabilities {
        build_capabilities_live(
            self.identity.device_id(),
            &self.config,
            self.runtime_versions(),
        )
    }

    /// Read-only diagnostics snapshot for `fluxdesk-cli doctor` that never creates config
    /// directories or mutates identity keys on disk.
    pub fn inspect_readonly(paths: &FluxDeskPaths) -> Result<(NodeCapabilities, PermissionCheck)> {
        let cfg = AppConfig::load_or_default(&paths.config_file())?;
        let secrets = SecretStore::for_paths(paths);
        let device_id = load_existing_identity(&secrets, paths)
            .map(|id| id.device_id().to_string())
            .unwrap_or_else(|| "uninitialized".to_string());
        let easytier = locate_easytier_binaries(
            &paths.easytier_dir(),
            cfg.overrides.easytier_core.as_deref(),
            cfg.overrides.easytier_cli.as_deref(),
        )
        .map(|_| "sidecar".to_string());
        let versions = RuntimeVersions {
            fluxdesk: env!("CARGO_PKG_VERSION").to_string(),
            easytier,
        };
        let cfg_lock = Arc::new(RwLock::new(cfg));
        let caps = build_capabilities_live(&device_id, &cfg_lock, versions);
        Ok((caps, check_permissions()))
    }

    pub async fn start_services(&mut self) -> Result<()> {
        let _ = recover_displays_if_sentinel_present(&self.paths.config_dir);
        let cfg = self.config.read().unwrap().clone();
        let hostname = self.local_hostname();

        if let Some(old_server) = self.control_server.take() {
            old_server.shutdown().await;
        }
        if let Some(old_quic) = self.quic_server.take() {
            old_quic.shutdown().await;
        }
        self.lan = None;

        let mut lan = LanDiscovery::start(self.identity.device_id().to_string())?;
        lan.advertise(
            self.identity.device_id(),
            &hostname,
            OsKind::current(),
            cfg.host.control_port,
            cfg.host.quic_port,
            cfg.host.enabled,
        )?;
        self.lan = Some(lan);

        self.start_control_server(&cfg, &hostname).await?;
        if cfg.host.enabled {
            let device_id_for_quic = self.identity.device_id().to_string();
            let config_for_quic = Arc::clone(&self.config);
            let versions_for_quic = self.runtime_versions();
            let coord_for_quic = Arc::clone(&self.host_coordinator);
            let shutdown_slot_for_quic = Arc::clone(&self.active_host_shutdown);
            let preempt_slot_for_quic = Arc::clone(&self.active_host_preempt);
            let last_neg_for_quic = Arc::clone(&self.last_host_negotiated);
            let pending_pairs_for_quic = Arc::clone(&self.pending_pairs);
            let events_for_quic = self.events_tx.clone();
            let state_dir_for_quic = self.paths.config_dir.clone();
            let transfers_dir_for_quic = self.paths.transfers_dir.clone();
            let take_over = cfg.host.take_over_if_busy;
            let initial_privacy = cfg.host.enable_privacy_screen;
            let prefer_direct_hw = cfg.host.prefer_direct_hw_encoders;
            let quic_port_cfg = cfg.host.quic_port;
            let caps_builder = Arc::new({
                let dev_id = device_id_for_quic.clone();
                let cfg_arc = Arc::clone(&config_for_quic);
                let vers = versions_for_quic.clone();
                move || build_capabilities_live(&dev_id, &cfg_arc, vers.clone())
            });
            let caps_for_handler = Arc::clone(&caps_builder);

            let srv = QuicServer::start(
                &self.identity,
                &hostname,
                cfg.host.quic_port,
                cfg.easytier.network_name.clone(),
                cfg.easytier.network_secret.clone(),
                caps_builder,
                Arc::new(move |sess| {
                    let coord = Arc::clone(&coord_for_quic);
                    let shutdown_slot = Arc::clone(&shutdown_slot_for_quic);
                    let preempt_slot = Arc::clone(&preempt_slot_for_quic);
                    let last_neg = Arc::clone(&last_neg_for_quic);
                    let pending_pairs = Arc::clone(&pending_pairs_for_quic);
                    let events_tx = events_for_quic.clone();
                    let state_dir = state_dir_for_quic.clone();
                    let transfers_dir = transfers_dir_for_quic.clone();
                    let local_caps = caps_for_handler();
                    tokio::spawn(async move {
                        handle_incoming_quic_session(
                            sess,
                            local_caps,
                            quic_port_cfg,
                            take_over,
                            initial_privacy,
                            prefer_direct_hw,
                            coord,
                            shutdown_slot,
                            preempt_slot,
                            last_neg,
                            pending_pairs,
                            events_tx,
                            state_dir,
                            transfers_dir,
                        )
                        .await;
                    });
                }),
            )
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "QUIC media server failed to bind udp://0.0.0.0:{}: {err:#}",
                    cfg.host.quic_port
                )
            })?;
            self.quic_server = Some(srv);
        }
        self.reconcile_easytier(&cfg, &hostname)?;

        info!("FluxDesk v2 services started (quic_port={})", cfg.host.quic_port);
        Ok(())
    }

    pub fn respond_pair_request(&self, request_id: &str, approved: bool, reason: Option<String>) {
        if let Ok(mut map) = self.pending_pairs.lock() {
            if let Some(tx) = map.remove(request_id) {
                let _ = tx.send((approved, reason));
            }
        }
    }

    pub fn easytier_peers(&self) -> Vec<EasyTierPeer> {
        self.easytier
            .as_ref()
            .and_then(|et| et.lock().ok())
            .and_then(|sup| sup.query_peers().ok())
            .unwrap_or_default()
    }

    pub fn easytier_running(&self) -> bool {
        self.easytier
            .as_ref()
            .and_then(|et| et.lock().ok())
            .map(|mut sup| sup.is_running())
            .unwrap_or(false)
    }

    pub fn disconnect_easytier(&mut self) {
        if let Some(old_et) = self.easytier.take() {
            if let Ok(mut sup) = old_et.lock() {
                sup.stop();
            }
        }
    }

    pub fn snapshot_discovery(&self) -> (Vec<EasyTierPeer>, Vec<DeviceSnapshot>) {
        let lan_peers = self
            .lan
            .as_ref()
            .map(LanDiscovery::snapshot)
            .unwrap_or_default();
        let et_peers = self.easytier_peers();
        let default_ctrl_port = self
            .config
            .read()
            .map(|c| c.host.control_port)
            .unwrap_or(39800);
        let devices = merge_discovered_devices(lan_peers, et_peers.clone(), default_ctrl_port);
        (et_peers, devices)
    }

    pub fn discover_devices(&self) -> Vec<DeviceSnapshot> {
        self.snapshot_discovery().1
    }

    pub async fn pair_device(&self, device: &DeviceSnapshot) -> Result<()> {
        let cfg = self.config.read().unwrap().clone();
        let forward_backend = self
            .easytier
            .as_ref()
            .map(|et| Arc::clone(et) as Arc<Mutex<dyn PortForwardBackend>>);
        pair_with_peer(
            &self.identity,
            device,
            &cfg,
            self.build_local_capabilities(),
            forward_backend,
        )
        .await
    }

    pub async fn send_file(&self, device: &DeviceSnapshot, path: &Path) -> Result<TransferRecord> {
        let cfg = self.config.read().unwrap().clone();
        let forward_backend = self
            .easytier
            .as_ref()
            .map(|et| Arc::clone(et) as Arc<Mutex<dyn PortForwardBackend>>);
        let events_tx = self.events_tx.clone();
        send_file_to_peer(
            &self.identity,
            device,
            path,
            &cfg,
            self.build_local_capabilities(),
            forward_backend,
            move |rec| {
                let _ = events_tx.send(EngineEvent::TransferUpdated(rec));
            },
        )
        .await
    }

    /// Multiplex a file transfer onto an existing live QUIC stream connection (Stream 2+, <= 20% budget).
    pub async fn send_file_on_connection(
        &self,
        conn: &quinn::Connection,
        peer_name: &str,
        stream_budget_kbps: u32,
        path: &Path,
    ) -> Result<TransferRecord> {
        let events_tx = self.events_tx.clone();
        send_file_on_quic_conn(conn, path, peer_name, stream_budget_kbps, move |rec| {
            let _ = events_tx.send(EngineEvent::TransferUpdated(rec));
        })
        .await
    }

    /// Attempt Make-Before-Break promotion of an EasyTier session to newly discovered LAN direct path.
    pub async fn promote_device_to_lan(
        &self,
        device: &DeviceSnapshot,
        lan_ipv4: &str,
        session_id: &str,
        frame_sink: DecodedFrameSink,
        cursor_sink: CursorShapeSink,
    ) -> Result<ActiveStreamSession> {
        let cfg = self.config.read().unwrap().clone();
        let preset = cfg
            .device_presets
            .get(&device.device_id)
            .cloned()
            .unwrap_or_else(|| cfg.stream_defaults.clone());
        promote_stream_to_lan(
            &self.identity,
            device,
            lan_ipv4,
            session_id,
            &cfg,
            &preset,
            self.build_local_capabilities(),
            Arc::clone(&self.active_sessions),
            frame_sink,
            cursor_sink,
        )
        .await
    }

    pub async fn connect_device(
        &self,
        device: &DeviceSnapshot,
        frame_sink: DecodedFrameSink,
        cursor_sink: CursorShapeSink,
    ) -> Result<ActiveStreamSession> {
        let cfg = self.config.read().unwrap().clone();
        let preset = cfg
            .device_presets
            .get(&device.device_id)
            .cloned()
            .unwrap_or_else(|| cfg.stream_defaults.clone());
        self.connect_device_with_preset(device, &preset, frame_sink, cursor_sink)
            .await
    }

    pub async fn connect_device_with_preset(
        &self,
        device: &DeviceSnapshot,
        preset: &StreamPreset,
        frame_sink: DecodedFrameSink,
        cursor_sink: CursorShapeSink,
    ) -> Result<ActiveStreamSession> {
        let cfg = self.config.read().unwrap().clone();
        let forward_backend = self
            .easytier
            .as_ref()
            .map(|et| Arc::clone(et) as Arc<Mutex<dyn PortForwardBackend>>);
        start_stream_session(
            &self.identity,
            device,
            &cfg,
            preset,
            self.build_local_capabilities(),
            forward_backend,
            Arc::clone(&self.active_sessions),
            frame_sink,
            cursor_sink,
        )
        .await
    }

    async fn start_control_server(&mut self, cfg: &AppConfig, hostname: &str) -> Result<()> {
        let pending_pairs = Arc::clone(&self.pending_pairs);
        let events_tx = self.events_tx.clone();
        let transfer_events_tx = self.events_tx.clone();
        let config_for_caps = Arc::clone(&self.config);
        let device_id_for_caps = self.identity.device_id().to_string();
        let versions_snapshot = self.runtime_versions();

        let prepared_streams = Arc::clone(&self.prepared_streams);
        let hooks = Arc::new(ControlServerHooks {
            network_name: cfg.easytier.network_name.clone(),
            network_secret: cfg.easytier.network_secret.clone(),
            transfers_dir: self.paths.transfers_dir.clone(),
            auto_virtual_display: cfg.host.auto_virtual_display,
            capabilities: Arc::new(move || {
                build_capabilities_live(
                    &device_id_for_caps,
                    &config_for_caps,
                    versions_snapshot.clone(),
                )
            }),
            on_pair_approval: Arc::new(move |request_id, controller_name, pin| {
                let (tx, rx) = oneshot::channel();
                if let Ok(mut map) = pending_pairs.lock() {
                    map.insert(request_id.clone(), tx);
                }
                let _ = events_tx.send(EngineEvent::PairApprovalNeeded(PendingPairRequest {
                    request_id,
                    controller_name,
                    pin,
                }));
                rx
            }),
            on_transfer_event: Arc::new(move |rec| {
                let _ = transfer_events_tx.send(EngineEvent::TransferUpdated(rec));
            }),
            on_stream_prepared: Arc::new(move |peer_id, negotiated| {
                if let Ok(mut map) = prepared_streams.lock() {
                    map.insert(peer_id, negotiated);
                }
            }),
        });

        let server =
            ControlServer::start(&self.identity, hostname, cfg.host.control_port, hooks).await?;
        self.control_server = Some(server);
        Ok(())
    }

    pub fn reconnect_easytier(&mut self) -> Result<()> {
        let cfg = self.config.read().unwrap().clone();
        let hostname = self.local_hostname();
        self.reconcile_easytier(&cfg, &hostname)
    }

    fn reconcile_easytier(&mut self, cfg: &AppConfig, hostname: &str) -> Result<()> {
        if let Some(old_et) = self.easytier.take() {
            if let Ok(mut sup) = old_et.lock() {
                sup.stop();
            }
        }
        if !cfg.easytier.is_configured() {
            return Ok(());
        }
        let Some((core_bin, cli_bin)) = locate_easytier_binaries(
            &self.paths.easytier_dir(),
            cfg.overrides.easytier_core.as_deref(),
            cfg.overrides.easytier_cli.as_deref(),
        ) else {
            let bundled_hint = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("runtime").join("easytier")))
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "runtime/easytier".to_string());
            anyhow::bail!(
                "未找到 EasyTier 组件 (easytier-core/easytier-cli)，请检查随包目录 {} 或 {}",
                bundled_hint,
                self.paths.easytier_dir().display()
            );
        };
        let mut sup = EasyTierSupervisor::new(core_bin, cli_bin, cfg.easytier.rpc_portal_port);
        sup.start(&cfg.easytier, hostname)?;
        self.easytier = Some(Arc::new(Mutex::new(sup)));
        Ok(())
    }
}

fn build_capabilities_live(
    device_id: &str,
    config: &Arc<RwLock<AppConfig>>,
    versions: RuntimeVersions,
) -> NodeCapabilities {
    let cfg = config.read().unwrap().clone();
    let hostname = cfg
        .device_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(machine_hostname);

    let media = MediaCapabilityOffer {
        supported_codecs: probe_supported_codecs(),
        take_over_if_busy: cfg.host.take_over_if_busy,
        ..Default::default()
    };

    NodeCapabilities {
        device_id: device_id.to_string(),
        hostname,
        os: OsKind::current(),
        arch: std::env::consts::ARCH.to_string(),
        control_port: cfg.host.control_port,
        quic_port: cfg.host.quic_port,
        host_enabled: cfg.host.enabled,
        virtual_display_supported: DisplayManager::supports_virtual_display(),
        displays: DisplayManager::list_displays().unwrap_or_default(),
        media,
        lan_addrs: local_ipv4_addresses(),
        versions,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_quic_session(
    mut sess: UnifiedQuicSession,
    local_caps: NodeCapabilities,
    quic_port: u16,
    take_over: bool,
    initial_privacy_screen: bool,
    prefer_direct_hw_encoders: bool,
    coord: Arc<Mutex<HostSessionCoordinator>>,
    shutdown_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    preempt_slot: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    last_neg: Arc<Mutex<Option<(MediaCapabilityAnswer, bool)>>>,
    pending_pairs: Arc<Mutex<HashMap<String, oneshot::Sender<(bool, Option<String>)>>>>,
    events_tx: broadcast::Sender<EngineEvent>,
    state_dir: std::path::PathBuf,
    transfers_dir: std::path::PathBuf,
) {
    let peer_id = sess.verified_peer_device_id.clone();
    let peer_name = sess.peer_capabilities.hostname.clone();
    let peer_os = sess.peer_capabilities.os;
    let route = if sess.connection.remote_address().ip().is_loopback() {
        RouteKind::EasyTierP2p
    } else {
        RouteKind::LanDirect
    };
    let conn_standalone_file = sess.connection.clone();

    // Race first Stream 0 control command against a standalone Stream 2+ file transfer.
    tokio::select! {
        bi = conn_standalone_file.accept_bi() => {
            if let Ok((send, mut recv)) = bi {
                let mut tag = [0u8; 1];
                if recv.read_exact(&mut tag).await.is_ok()
                    && ReliableChannelKind::from_u8(tag[0]) == Some(ReliableChannelKind::FileTransfer)
                {
                    let ev_tx = events_tx.clone();
                    if let Err(err) = receive_file_over_quic(send, recv, &transfers_dir, &peer_name, move |rec| {
                        let _ = ev_tx.send(EngineEvent::TransferUpdated(rec));
                    }).await {
                        warn!("standalone QUIC file receive failed: {err:#}");
                    }
                }
            }
        }
        msg_res = sess.recv_control() => {
            let first_msg = match msg_res {
                Ok(m) => m,
                Err(err) => {
                    warn!("incoming QUIC control read failed for {peer_name} ({peer_id}): {err:#}");
                    return;
                }
            };
            match first_msg {
                ControlMessage::PairRequest {
                    request_id,
                    controller_name,
                    verification_code,
                    ..
                } => {
                    let (tx, rx) = oneshot::channel();
                    if let Ok(mut map) = pending_pairs.lock() {
                        map.insert(request_id.clone(), tx);
                    }
                    let _ = events_tx.send(EngineEvent::PairApprovalNeeded(PendingPairRequest {
                        request_id: request_id.clone(),
                        controller_name,
                        pin: verification_code,
                    }));
                    let (approved, reason) = match tokio::time::timeout(Duration::from_secs(60), rx).await {
                        Ok(Ok(dec)) => dec,
                        _ => (false, Some("pairing approval timed out".to_string())),
                    };
                    let _ = sess.send_control(&ControlMessage::PairDecision {
                        request_id,
                        approved,
                        reason,
                    }).await;
                }
                ControlMessage::PrepareStream { session_id, spec } => {
                    let negotiated = negotiate_media_intersection(&local_caps, &sess.peer_capabilities, &spec, route);
                    let admit_res = coord.lock().ok().map(|mut c| {
                        let _ = c.tick_grace_expiry(Instant::now());
                        c.admit_controller(&peer_id, &peer_name, route, take_over, Instant::now())
                    });
                    let Some(Ok((_sid, preempted_by))) = admit_res else {
                        warn!("rejecting PrepareStream from {peer_name} ({peer_id}): active session refuses preemption");
                        let _ = sess.send_control(&ControlMessage::StreamFailed {
                            session_id,
                            reason: "another controller is active and preemption is disabled".to_string(),
                        }).await;
                        return;
                    };

                    if let Some(by_name) = preempted_by {
                        if let Ok(mut slot) = preempt_slot.lock() {
                            if let Some(tx) = slot.take() {
                                let _ = tx.send(by_name);
                            }
                        }
                        // Allow up to 150ms for old pipeline to deliver SessionPreempted cleanly.
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                    if let Ok(mut prev) = shutdown_slot.lock() {
                        if let Some(old_flag) = prev.take() {
                            old_flag.store(true, Ordering::Relaxed);
                        }
                    }

                    if let Ok(mut ln) = last_neg.lock() {
                        *ln = Some((negotiated.clone(), spec.game_mode));
                    }

                    if let Err(err) = sess.send_control(&ControlMessage::StreamReady {
                        session_id: session_id.clone(),
                        quic_port,
                        negotiated: negotiated.clone(),
                        virtual_display_id: None,
                    }).await {
                        warn!("failed to send StreamReady to {peer_name} ({peer_id}): {err:#}");
                        if let Ok(mut c) = coord.lock() {
                            c.close(CloseReason::PeerClosed);
                        }
                        return;
                    }
                    info!(
                        "host launching streaming pipeline for {peer_name} ({peer_id}): session_id={} {:?} {}x{}@{}fps",
                        session_id,
                        negotiated.selected_codec.codec,
                        negotiated.width,
                        negotiated.height,
                        negotiated.fps
                    );

                    launch_host_pipeline(
                        sess,
                        session_id,
                        negotiated,
                        spec.game_mode,
                        initial_privacy_screen,
                        prefer_direct_hw_encoders,
                        1,
                        route,
                        peer_os,
                        peer_name,
                        coord,
                        shutdown_slot,
                        preempt_slot,
                        events_tx,
                        state_dir,
                        transfers_dir,
                    );
                }
                ControlMessage::ResumeSession { session_id, .. } => {
                    let resumed = coord.lock().ok().and_then(|mut c| {
                        c.resume_controller_if_within_grace(&peer_id, route, Instant::now())
                    });
                    let Some((_sid, next_epoch)) = resumed else {
                        let _ = sess.send_control(&ControlMessage::StreamFailed {
                            session_id,
                            reason: "8s reconnect grace window expired".to_string(),
                        }).await;
                        return;
                    };
                    let (negotiated, game_mode) = last_neg
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .unwrap_or_else(|| (default_fallback_answer(route), false));
                    if sess.send_control(&ControlMessage::StreamReady {
                        session_id: session_id.clone(),
                        quic_port,
                        negotiated: negotiated.clone(),
                        virtual_display_id: None,
                    }).await.is_err() {
                        return;
                    }
                    launch_host_pipeline(
                        sess,
                        session_id,
                        negotiated,
                        game_mode,
                        initial_privacy_screen,
                        prefer_direct_hw_encoders,
                        next_epoch,
                        route,
                        peer_os,
                        peer_name,
                        coord,
                        shutdown_slot,
                        preempt_slot,
                        events_tx,
                        state_dir,
                        transfers_dir,
                    );
                }
                _ => {}
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_host_pipeline(
    sess: UnifiedQuicSession,
    session_id: String,
    negotiated: MediaCapabilityAnswer,
    game_mode: bool,
    initial_privacy_screen: bool,
    prefer_direct_hw_encoders: bool,
    initial_epoch: u32,
    route: RouteKind,
    peer_os: OsKind,
    peer_name: String,
    coord: Arc<Mutex<HostSessionCoordinator>>,
    shutdown_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    preempt_slot: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    events_tx: broadcast::Sender<EngineEvent>,
    state_dir: std::path::PathBuf,
    transfers_dir: std::path::PathBuf,
) {
    let shutdown = Arc::new(AtomicBool::new(false));
    let (p_tx, p_rx) = oneshot::channel::<String>();
    if let Ok(mut slot) = shutdown_slot.lock() {
        *slot = Some(Arc::clone(&shutdown));
    }
    if let Ok(mut slot) = preempt_slot.lock() {
        *slot = Some(p_tx);
    }
    let coord_exit = Arc::clone(&coord);
    let on_transfer: Arc<dyn Fn(TransferRecord) + Send + Sync> = Arc::new(move |rec| {
        let _ = events_tx.send(EngineEvent::TransferUpdated(rec));
    });

    spawn_host_media_pipeline(
        sess,
        HostPipelineParams {
            session_id,
            negotiated,
            initial_game_mode: game_mode,
            initial_privacy_screen,
            prefer_direct_hw_encoders,
            initial_epoch,
            route,
            peer_os,
            peer_name,
            state_dir,
            transfers_dir,
            preempt_rx: p_rx,
            shutdown,
            on_transfer,
            on_exit: Box::new(move |clean_end| {
                if clean_end {
                    if let Ok(mut c) = coord_exit.lock() {
                        c.close(CloseReason::UserRequested);
                    }
                } else {
                    let entered = coord_exit
                        .lock()
                        .ok()
                        .map(|mut c| c.enter_reconnecting(0, Instant::now()))
                        .unwrap_or(false);
                    if entered {
                        let coord_timer = Arc::clone(&coord_exit);
                        std::thread::spawn(move || {
                            std::thread::sleep(DEFAULT_RECONNECT_GRACE + Duration::from_millis(200));
                            if let Ok(mut c) = coord_timer.lock() {
                                c.tick_grace_expiry(Instant::now());
                            }
                        });
                    }
                }
            }),
        },
    );
}

fn negotiate_media_intersection(
    host_caps: &NodeCapabilities,
    client_caps: &NodeCapabilities,
    spec: &StreamRequestSpec,
    route: RouteKind,
) -> MediaCapabilityAnswer {
    let want_chroma = if spec.yuv444 {
        ChromaSubsampling::Yuv444
    } else {
        ChromaSubsampling::Yuv420
    };
    let client_codecs = &client_caps.media.supported_codecs;
    let client_supports = |codec: VideoCodec| {
        client_codecs.is_empty() || client_codecs.iter().any(|c| c.codec == codec)
    };

    let selected_codec = host_caps
        .media
        .supported_codecs
        .iter()
        .find(|c| {
            spec.preferred_codec.is_none_or(|pref| c.codec == pref)
                && c.chroma == want_chroma
                && client_supports(c.codec)
        })
        .or_else(|| {
            host_caps
                .media
                .supported_codecs
                .iter()
                .find(|c| client_supports(c.codec))
        })
        .cloned()
        .unwrap_or(VideoCodecCap {
            codec: VideoCodec::H264,
            bit_depth: 8,
            chroma: ChromaSubsampling::Yuv420,
            hardware: true,
        });

    let primary = host_caps
        .displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| host_caps.displays.first());
    let width = spec
        .width
        .unwrap_or_else(|| primary.map(|d| d.width).unwrap_or(1920))
        .min(host_caps.media.max_width.max(1920));
    let height = spec
        .height
        .unwrap_or_else(|| primary.map(|d| d.height).unwrap_or(1080))
        .min(host_caps.media.max_height.max(1080));
    let fps = (spec.fps.unwrap_or(60) as u16).min(host_caps.media.max_fps.max(60));
    let mtu = match route {
        RouteKind::LanDirect => 1452,
        RouteKind::EasyTierP2p | RouteKind::EasyTierRelay | RouteKind::Offline => 1260,
    };

    let audio_opus_frame_ms = if !spec.enable_audio {
        0
    } else if matches!(route, RouteKind::LanDirect) {
        5
    } else {
        10
    };

    MediaCapabilityAnswer {
        selected_codec,
        width,
        height,
        fps,
        bitrate_kbps: spec.bitrate_kbps.clamp(1_000, 150_000),
        hdr: spec.hdr && host_caps.media.hdr_supported && client_caps.media.hdr_supported,
        audio_opus_frame_ms,
        mtu,
    }
}

fn default_fallback_answer(route: RouteKind) -> MediaCapabilityAnswer {
    MediaCapabilityAnswer {
        selected_codec: VideoCodecCap {
            codec: VideoCodec::H264,
            bit_depth: 8,
            chroma: ChromaSubsampling::Yuv420,
            hardware: true,
        },
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_kbps: 25_000,
        hdr: false,
        audio_opus_frame_ms: 5,
        mtu: match route {
            RouteKind::LanDirect => 1452,
            RouteKind::EasyTierP2p | RouteKind::EasyTierRelay | RouteKind::Offline => 1260,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::{QuicPathProfile, connect_quic_session};
    use std::net::SocketAddr;

    fn test_capabilities(device_id: &str, name: &str) -> NodeCapabilities {
        NodeCapabilities {
            device_id: device_id.to_string(),
            hostname: name.to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            control_port: 0,
            quic_port: 0,
            host_enabled: true,
            virtual_display_supported: false,
            displays: Vec::new(),
            media: MediaCapabilityOffer {
                supported_codecs: vec![VideoCodecCap {
                    codec: VideoCodec::H264,
                    bit_depth: 8,
                    chroma: ChromaSubsampling::Yuv420,
                    hardware: true,
                }],
                ..Default::default()
            },
            lan_addrs: vec!["127.0.0.1".to_string()],
            versions: RuntimeVersions::default(),
        }
    }

    #[tokio::test]
    async fn loopback_prepare_stream_handshake_and_pipeline_stay_alive_without_pairing() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("debug")
            .with_test_writer()
            .try_init();
        let host_id = DeviceIdentity::generate();
        let client_id = DeviceIdentity::generate();
        let host_caps = test_capabilities(host_id.device_id(), "host-loopback");
        let client_caps = test_capabilities(client_id.device_id(), "client-loopback");

        let (sess_tx, sess_rx) = oneshot::channel::<UnifiedQuicSession>();
        let sess_tx = Arc::new(Mutex::new(Some(sess_tx)));
        let host_caps_srv = host_caps.clone();

        let srv = QuicServer::start(
            &host_id,
            "host-loopback",
            0,
            "loopback-net".to_string(),
            "loopback-secret".to_string(),
            Arc::new(move || host_caps_srv.clone()),
            Arc::new(move |sess| {
                if let Some(ch) = sess_tx.lock().unwrap().take() {
                    let _ = ch.send(sess);
                }
            }),
        )
        .await
        .expect("start loopback QuicServer");
        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());

        let server_task = tokio::spawn(async move {
            let mut sess = sess_rx
                .await
                .expect("authenticate client mTLS + HMAC without prior pairing");
            let msg = sess.recv_control().await.expect("recv PrepareStream");
            let ControlMessage::PrepareStream { session_id, spec } = msg else {
                panic!("unexpected first message: {msg:?}");
            };
            let negotiated = negotiate_media_intersection(
                &host_caps,
                &sess.peer_capabilities,
                &spec,
                RouteKind::LanDirect,
            );
            sess.send_control(&ControlMessage::StreamReady {
                session_id,
                quic_port: addr.port(),
                negotiated,
                virtual_display_id: None,
            })
            .await
            .expect("send StreamReady");
            sess
        });

        let (_ep, mut client_sess) = connect_quic_session(
            &client_id,
            Some(host_id.device_id().to_string()),
            addr,
            QuicPathProfile::LanDirect,
            client_caps,
            "loopback-net",
            "loopback-secret",
        )
        .await
        .expect("connect_quic_session without pairing");

        let session_id = "loopback-test-1".to_string();
        client_sess
            .send_control(&ControlMessage::PrepareStream {
                session_id: session_id.clone(),
                spec: StreamRequestSpec {
                    display_id: None,
                    width: Some(1280),
                    height: Some(720),
                    fps: Some(60),
                    bitrate_kbps: 15_000,
                    preferred_codec: Some(VideoCodec::H264),
                    hdr: false,
                    yuv444: false,
                    game_mode: false,
                    use_virtual_display: false,
                    enable_clipboard_sync: false,
                    enable_audio: false,
                },
            })
            .await
            .expect("send PrepareStream");

        let ready = client_sess.recv_control().await.expect("recv StreamReady");
        let ControlMessage::StreamReady { negotiated, .. } = ready else {
            panic!("unexpected response to PrepareStream: {ready:?}");
        };

        let host_sess = server_task.await.expect("server handshake task");

        // Verify bidirectional Stream 0/1 keepalive without prior pairing unconditionally.
        let (events_tx, _) = broadcast::channel(8);
        let coord = Arc::new(Mutex::new(HostSessionCoordinator::new()));
        coord
            .lock()
            .unwrap()
            .admit_controller(
                client_id.device_id(),
                "client-loopback",
                RouteKind::LanDirect,
                true,
                Instant::now(),
            )
            .expect("admit controller");

        let capture_permitted = fluxdesk_capture::create_default_capturer(
            fluxdesk_capture::CaptureConfig {
                display_id: None,
                target_fps: 60,
                capture_cursor_separately: true,
                allow_wgc_fallback: true,
            },
        )
        .is_ok();
        if !capture_permitted {
            // In restricted/sandboxed sessions without desktop capture rights (0x80070005),
            // still verify the QUIC session stays live across Stream 0/1 message exchange until EndStream.
            let mut host_sess = host_sess;
            let mut client_sess = client_sess;
            client_sess
                .send_control(&ControlMessage::Ping {
                    nonce: 99,
                    sent_at_ms: 1,
                })
                .await
                .expect("send Ping after StreamReady without pairing");
            let ping = host_sess.recv_control().await.expect("host recv Ping");
            assert!(matches!(ping, ControlMessage::Ping { nonce: 99, .. }));
            client_sess
                .send_control(&ControlMessage::EndStream { session_id })
                .await
                .expect("send EndStream");
            let end = host_sess.recv_control().await.expect("host recv EndStream");
            assert!(matches!(end, ControlMessage::EndStream { .. }));
            drop(srv);
            return;
        }

        let shutdown_slot = Arc::new(Mutex::new(None));
        let preempt_slot = Arc::new(Mutex::new(None));
        let temp_dir = std::env::temp_dir().join(format!("fluxdesk-loopback-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);

        launch_host_pipeline(
            host_sess,
            session_id.clone(),
            negotiated.clone(),
            false,
            false,
            true,
            1,
            RouteKind::LanDirect,
            OsKind::current(),
            "client-loopback".to_string(),
            coord,
            Arc::clone(&shutdown_slot),
            preempt_slot,
            events_tx,
            temp_dir.clone(),
            temp_dir.clone(),
        );

        let (_input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ctrl_cmd_tx, ctrl_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = tokio::sync::mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let hud_stats = Arc::new(Mutex::new(crate::pipeline::LiveStreamHudStats::default()));
        let audio_muted = Arc::new(AtomicBool::new(false));

        let client_task = crate::pipeline::spawn_client_media_pipeline(
            client_sess,
            negotiated,
            RouteKind::LanDirect,
            input_rx,
            ctrl_cmd_rx,
            clip_rx,
            session_id.clone(),
            Arc::new(|_frame| {}),
            Arc::new(|_cursor| {}),
            hud_stats,
            audio_muted,
            Arc::clone(&ended),
            Arc::clone(&preempted),
        );

        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            !ended.load(Ordering::Relaxed),
            "loopback media pipeline exited prematurely within 600ms"
        );

        let _ = ctrl_cmd_tx.send(ControlMessage::EndStream { session_id });
        let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
        if let Some(flag) = shutdown_slot.lock().unwrap().take() {
            flag.store(true, Ordering::Relaxed);
        }
        drop(srv);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn client_pipeline_handles_large_cursor_updates_concurrent_with_datagrams() {
        let host_id = DeviceIdentity::generate();
        let client_id = DeviceIdentity::generate();
        let host_caps = test_capabilities(host_id.device_id(), "host-cursor-test");
        let client_caps = test_capabilities(client_id.device_id(), "client-cursor-test");

        let (sess_tx, sess_rx) = oneshot::channel::<UnifiedQuicSession>();
        let sess_tx = Arc::new(Mutex::new(Some(sess_tx)));
        let host_caps_srv = host_caps.clone();

        let srv = QuicServer::start(
            &host_id,
            "host-cursor-test",
            0,
            "cursor-net".to_string(),
            "cursor-secret".to_string(),
            Arc::new(move || host_caps_srv.clone()),
            Arc::new(move |sess| {
                if let Some(ch) = sess_tx.lock().unwrap().take() {
                    let _ = ch.send(sess);
                }
            }),
        )
        .await
        .expect("start QuicServer");
        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());

        let (_ep, client_sess) = connect_quic_session(
            &client_id,
            Some(host_id.device_id().to_string()),
            addr,
            QuicPathProfile::LanDirect,
            client_caps,
            "cursor-net",
            "cursor-secret",
        )
        .await
        .expect("connect client");
        let mut host_sess = sess_rx.await.expect("accept host");

        let (_input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ctrl_cmd_tx, ctrl_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = tokio::sync::mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let hud_stats = Arc::new(Mutex::new(crate::pipeline::LiveStreamHudStats::default()));
        let audio_muted = Arc::new(AtomicBool::new(false));
        let cursor_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let cursor_count_sink = Arc::clone(&cursor_count);

        let negotiated = default_fallback_answer(RouteKind::LanDirect);
        let client_task = crate::pipeline::spawn_client_media_pipeline(
            client_sess,
            negotiated,
            RouteKind::LanDirect,
            input_rx,
            ctrl_cmd_rx,
            clip_rx,
            "cursor-cancel-safety".to_string(),
            Arc::new(|_| {}),
            Arc::new(move |_| {
                cursor_count_sink.fetch_add(1, Ordering::Relaxed);
            }),
            hud_stats,
            audio_muted,
            Arc::clone(&ended),
            Arc::clone(&preempted),
        );

        // Hammer client select loop concurrently with datagrams + 64x64 zero-padded RGBA cursors.
        let large_rgba = vec![0u8; 64 * 64 * 4];
        let conn = host_sess.connection.clone();
        let dg_flood = tokio::spawn(async move {
            let pkt = bytes::Bytes::from_static(&[0xAA; 200]);
            for _ in 0..80 {
                let _ = conn.send_datagram(pkt.clone());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        for i in 0..20u64 {
            host_sess
                .send_aux(&ControlMessage::CursorShape(fluxdesk_proto::CursorShapeUpdate {
                    shape_hash: 1000 + i,
                    width: 64,
                    height: 64,
                    hotspot_x: 4,
                    hotspot_y: 4,
                    visible: true,
                    rgba32: large_rgba.clone(),
                }))
                .await
                .expect("send large CursorShape");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let _ = dg_flood.await;
        tokio::time::sleep(Duration::from_millis(120)).await;

        assert!(
            !ended.load(Ordering::Relaxed),
            "client pipeline must not suffer select! cancellation frame corruption"
        );
        assert_eq!(cursor_count.load(Ordering::Relaxed), 20);

        let _ = ctrl_cmd_tx.send(ControlMessage::EndStream {
            session_id: "cursor-cancel-safety".to_string(),
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
        drop(srv);
    }

    #[test]
    fn negotiate_media_intersection_avoids_undecodable_hevc() {
        let mut host_caps = test_capabilities("host-1", "host");
        host_caps.media.supported_codecs = vec![
            VideoCodecCap {
                codec: VideoCodec::Hevc,
                bit_depth: 8,
                chroma: ChromaSubsampling::Yuv420,
                hardware: true,
            },
            VideoCodecCap {
                codec: VideoCodec::H264,
                bit_depth: 8,
                chroma: ChromaSubsampling::Yuv420,
                hardware: true,
            },
        ];
        let client_caps = test_capabilities("client-1", "client");
        let spec = StreamRequestSpec {
            display_id: None,
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: 25_000,
            preferred_codec: None,
            hdr: false,
            yuv444: false,
            game_mode: false,
            use_virtual_display: true,
            enable_clipboard_sync: true,
            enable_audio: true,
        };
        let answer = negotiate_media_intersection(&host_caps, &client_caps, &spec, RouteKind::EasyTierP2p);
        assert_eq!(answer.selected_codec.codec, VideoCodec::H264);
    }
}
