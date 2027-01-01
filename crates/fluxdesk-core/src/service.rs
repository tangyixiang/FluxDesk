use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use fluxdesk_codec::{create_encoder, load_cached_capabilities_only, load_or_probe_capabilities};
use fluxdesk_platform::{
    DisplayManager, FluxDeskPaths, LOG_SESSION, LOG_TRANSFER, PermissionCheck, SecretStore,
    check_permissions, check_permissions_cached, local_ipv4_addresses, machine_hostname,
    recover_displays_if_sentinel_present,
};
use fluxdesk_proto::{
    CodecCapability, ControlMessage, DeviceIdentity, MediaCapabilities, NodeCapabilities, OsKind,
    PowerActionKind, RuntimeVersions, StreamProfile, StreamRequestSpec, encode_easytier_hostname,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::{info, warn};

use crate::config::{AppConfig, StreamPreset};
use crate::control::TransferRecord;
use crate::discovery::{DeviceSnapshot, LanDiscovery, merge_discovered_devices};
use crate::identity_store::{load_existing_identity, load_or_create_identity};
use crate::mux::{
    CloseReason, ControlServer, ControlSession, DEFAULT_RECONNECT_GRACE, HostAccessPolicy,
    HostMediaChannel, HostSessionCoordinator, MediaUdpServer, PeerAuthMethod,
    receive_file_over_tcp,
};
use crate::negotiation::build_profile_ladder;
use crate::pipeline::{
    CursorShapeSink, DecodedFrameSink, HOST_CLIENT_IDLE_TIMEOUT, HostPipelineParams,
    spawn_host_media_pipeline,
};
use crate::runtime::easytier::{EasyTierPeer, EasyTierSupervisor, locate_easytier_binaries};
use crate::session::{
    ActiveStreamSession, promote_stream_to_lan, send_file_to_peer, send_power_action_to_peer,
    start_stream_session,
};
use crate::transport::{PortForwardBackend, RouteKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingHostSessionInfo {
    pub session_id: String,
    pub peer_name: String,
    pub route: RouteKind,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    DevicesUpdated(Vec<DeviceSnapshot>),
    TransferUpdated(TransferRecord),
    StatusMessage(String),
    HostSessionChanged(Option<IncomingHostSessionInfo>),
}

#[derive(Clone)]
struct LastHostNegotiation {
    tiers: Vec<StreamProfile>,
    client_caps: NodeCapabilities,
    client_decoders: Vec<CodecCapability>,
    spec: StreamRequestSpec,
}

pub type EasyTierSlot = Arc<Mutex<Option<Arc<Mutex<EasyTierSupervisor>>>>>;
type ClipboardChannelSlot =
    Arc<Mutex<Option<(String, String, mpsc::UnboundedSender<ControlSession>)>>>;

pub fn stop_easytier_slot(slot: &EasyTierSlot) {
    let existing = slot.lock().ok().and_then(|mut g| g.take());
    if let Some(old_et) = existing {
        if let Ok(mut sup) = old_et.lock() {
            sup.stop();
        }
    }
}

/// Core orchestration facade coordinating config, discovery, EasyTier sidecar,
/// unified QUIC control/media endpoints, and active streaming sessions.
pub struct FluxDeskEngine {
    pub paths: FluxDeskPaths,
    pub identity: DeviceIdentity,
    pub config: Arc<RwLock<AppConfig>>,
    lan: Option<LanDiscovery>,
    easytier: EasyTierSlot,
    control_server: Option<ControlServer>,
    media_server: Option<Arc<MediaUdpServer>>,
    events_tx: broadcast::Sender<EngineEvent>,
    active_sessions: Arc<Mutex<usize>>,
    host_coordinator: Arc<Mutex<HostSessionCoordinator>>,
    host_pipeline_lock: Arc<tokio::sync::Mutex<()>>,
    active_host_shutdown: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    active_host_done: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    active_host_preempt: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    active_host_graceful_end: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    active_host_clipboard_channel: ClipboardChannelSlot,
    last_host_negotiated: Arc<Mutex<Option<LastHostNegotiation>>>,
    peer_access_passwords: Arc<RwLock<HashMap<String, String>>>,
}

impl FluxDeskEngine {
    pub fn init(paths: FluxDeskPaths) -> Result<Self> {
        paths.ensure_dirs()?;
        let config = AppConfig::load_or_default(&paths.config_file())?;
        let secrets = SecretStore::for_paths(&paths);
        let identity = load_or_create_identity(&secrets)?;
        let (events_tx, _) = broadcast::channel(128);

        Ok(Self {
            paths,
            identity,
            config: Arc::new(RwLock::new(config)),
            lan: None,
            easytier: Arc::new(Mutex::new(None)),
            control_server: None,
            media_server: None,
            events_tx,
            active_sessions: Arc::new(Mutex::new(0)),
            host_coordinator: Arc::new(Mutex::new(HostSessionCoordinator::new())),
            host_pipeline_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_host_shutdown: Arc::new(Mutex::new(None)),
            active_host_done: Arc::new(Mutex::new(None)),
            active_host_preempt: Arc::new(Mutex::new(None)),
            active_host_graceful_end: Arc::new(Mutex::new(None)),
            active_host_clipboard_channel: Arc::new(Mutex::new(None)),
            last_host_negotiated: Arc::new(Mutex::new(None)),
            peer_access_passwords: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Cache a remote host's access password in process memory only (never persisted in config.toml).
    pub fn set_peer_access_password(&self, device_id: &str, password: &str) {
        if let Ok(mut map) = self.peer_access_passwords.write() {
            let trimmed = password.trim();
            if trimmed.is_empty() {
                map.remove(device_id);
            } else {
                map.insert(device_id.to_string(), trimmed.to_string());
            }
        }
    }

    pub fn clear_peer_access_password(&self, device_id: &str) {
        if let Ok(mut map) = self.peer_access_passwords.write() {
            map.remove(device_id);
        }
    }

    pub fn peer_access_password(&self, device_id: &str) -> Option<String> {
        self.peer_access_passwords
            .read()
            .ok()
            .and_then(|map| map.get(device_id).cloned())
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

    pub fn permissions_cached(&self) -> PermissionCheck {
        check_permissions_cached()
    }

    pub fn has_active_session(&self) -> bool {
        self.active_sessions
            .lock()
            .map(|c| *c > 0)
            .unwrap_or(false)
    }

    /// Terminate the currently active incoming host remote-control session, if any.
    pub fn disconnect_active_host_session(&self) -> bool {
        let sent_graceful = self
            .active_host_graceful_end
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .is_some_and(|tx| tx.send(()).is_ok());
        let flag = self
            .active_host_shutdown
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        if sent_graceful || flag.is_some() {
            if !sent_graceful {
                if let Some(f) = flag {
                    f.store(true, Ordering::Relaxed);
                }
            }
            info!(target: LOG_SESSION, "local user disconnected active incoming host session");
            let _ = self.events_tx.send(EngineEvent::HostSessionChanged(None));
            true
        } else {
            false
        }
    }

    /// Issue RFC 6762 mDNS verification probes for cached LAN peers.
    pub fn verify_lan_peers(&self) {
        if let Some(ref lan) = self.lan {
            lan.verify_cached_peers();
        }
    }

    /// Actively re-browse LAN mDNS peers and verify cached entries immediately.
    pub fn refresh_lan_discovery(&self) {
        if let Some(ref lan) = self.lan {
            lan.refresh_now();
        }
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

    /// Fast non-blocking capability snapshot for UI startup/polling (uses disk/memory cache only).
    pub fn build_local_capabilities_fast(&self) -> NodeCapabilities {
        build_capabilities_with_probe(
            self.identity.device_id(),
            &self.config,
            self.runtime_versions(),
            false,
        )
    }

    /// Read-only diagnostics snapshot for `fluxdesk-cli doctor` that never creates config
    /// directories or mutates identity keys on disk.
    pub fn inspect_readonly(paths: &FluxDeskPaths) -> Result<(NodeCapabilities, PermissionCheck)> {
        let cfg = AppConfig::load_or_default(&paths.config_file())?;
        let secrets = SecretStore::for_paths(paths);
        let device_id = load_existing_identity(&secrets)
            .map(|id| id.device_id().to_string())
            .unwrap_or_default();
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

    /// Start client-only discovery and attach to the active host daemon's EasyTier RPC portal
    /// without binding port 17900 or spawning a duplicate `easytier-core` process.
    pub async fn start_client_only(&mut self) -> Result<()> {
        if let Some(old_ctrl) = self.control_server.take() {
            old_ctrl.shutdown().await;
        }
        self.media_server = None;
        self.lan = None;

        let lan = LanDiscovery::start(self.identity.device_id().to_string())?;
        self.lan = Some(lan);

        let cfg = self.config.read().unwrap().clone();
        self.attach_easytier_rpc(&cfg);
        Ok(())
    }

    /// Update the in-memory config cache for a client-only engine and re-attach EasyTier RPC.
    pub fn sync_config_cache(&mut self, cfg: AppConfig) {
        if let Ok(mut guard) = self.config.write() {
            *guard = cfg.clone();
        }
        self.attach_easytier_rpc(&cfg);
    }

    fn attach_easytier_rpc(&self, cfg: &AppConfig) {
        if !cfg.easytier.should_auto_connect() {
            stop_easytier_slot(&self.easytier);
            return;
        }
        if let Some((core_bin, cli_bin)) = locate_easytier_binaries(
            &self.paths.easytier_dir(),
            cfg.overrides.easytier_core.as_deref(),
            cfg.overrides.easytier_cli.as_deref(),
        ) {
            if let Ok(guard) = self.easytier.lock() {
                if let Some(existing) = guard.as_ref() {
                    if existing.lock().ok().is_some_and(|sup| {
                        sup.matches_external_attachment(&cli_bin, cfg.easytier.rpc_portal_port)
                    }) {
                        return;
                    }
                }
            }
            stop_easytier_slot(&self.easytier);
            let sup = EasyTierSupervisor::attach_existing(
                core_bin,
                cli_bin,
                cfg.easytier.rpc_portal_port,
            );
            if let Ok(mut g) = self.easytier.lock() {
                *g = Some(Arc::new(Mutex::new(sup)));
            }
        } else {
            stop_easytier_slot(&self.easytier);
        }
    }

    pub async fn start_services(&mut self) -> Result<()> {
        let _ = recover_displays_if_sentinel_present(&self.paths.config_dir);
        let cfg = self.config.read().unwrap().clone();
        let hostname = self.local_hostname();

        if let Some(old_ctrl) = self.control_server.take() {
            old_ctrl.shutdown().await;
        }
        self.media_server = None;
        self.lan = None;

        let mut lan = LanDiscovery::start(self.identity.device_id().to_string())?;
        lan.advertise(
            self.identity.device_id(),
            &hostname,
            OsKind::current(),
            cfg.host.service_port,
            cfg.host.enabled,
        )?;
        self.lan = Some(lan);

        if cfg.host.enabled {
            let media_srv = Arc::new(
                MediaUdpServer::start(cfg.host.service_port)
                    .await
                    .map_err(|err| {
                        anyhow::anyhow!(
                            "UDP media server failed to bind udp://0.0.0.0:{}: {err:#}",
                            cfg.host.service_port
                        )
                    })?,
            );
            let media_srv_for_handler = Arc::clone(&media_srv);
            let device_id_for_ctrl = self.identity.device_id().to_string();
            let config_for_ctrl = Arc::clone(&self.config);
            let versions_for_ctrl = self.runtime_versions();
            let coord_for_ctrl = Arc::clone(&self.host_coordinator);
            let pipeline_lock_for_ctrl = Arc::clone(&self.host_pipeline_lock);
            let shutdown_slot_for_ctrl = Arc::clone(&self.active_host_shutdown);
            let done_slot_for_ctrl = Arc::clone(&self.active_host_done);
            let preempt_slot_for_ctrl = Arc::clone(&self.active_host_preempt);
            let graceful_end_slot_for_ctrl = Arc::clone(&self.active_host_graceful_end);
            let clip_chan_slot_for_ctrl = Arc::clone(&self.active_host_clipboard_channel);
            let last_neg_for_ctrl = Arc::clone(&self.last_host_negotiated);
            let events_for_ctrl = self.events_tx.clone();
            let state_dir_for_ctrl = self.paths.config_dir.clone();
            let transfers_dir_for_ctrl = self.paths.transfers_dir.clone();
            let take_over_cfg = Arc::clone(&self.config);
            let caps_builder = Arc::new({
                let dev_id = device_id_for_ctrl.clone();
                let cfg_arc = Arc::clone(&config_for_ctrl);
                let vers = versions_for_ctrl.clone();
                move || build_capabilities_live(&dev_id, &cfg_arc, vers.clone())
            });
            let caps_for_handler = Arc::clone(&caps_builder);

            let policy_builder = Arc::new({
                let cfg_arc = Arc::clone(&config_for_ctrl);
                move || {
                    cfg_arc
                        .read()
                        .map(|c| HostAccessPolicy::from(&c.host))
                        .unwrap_or_default()
                }
            });
            let policy_for_handler = Arc::clone(&policy_builder);

            let srv = ControlServer::start_with_policy(
                &self.identity,
                &hostname,
                cfg.host.service_port,
                cfg.easytier.network_name.clone(),
                cfg.easytier.network_secret.clone(),
                policy_builder,
                caps_builder,
                Arc::new(move |sess| {
                    let coord = Arc::clone(&coord_for_ctrl);
                    let pipeline_lock = Arc::clone(&pipeline_lock_for_ctrl);
                    let shutdown_slot = Arc::clone(&shutdown_slot_for_ctrl);
                    let done_slot = Arc::clone(&done_slot_for_ctrl);
                    let preempt_slot = Arc::clone(&preempt_slot_for_ctrl);
                    let graceful_end_slot = Arc::clone(&graceful_end_slot_for_ctrl);
                    let clip_chan_slot = Arc::clone(&clip_chan_slot_for_ctrl);
                    let last_neg = Arc::clone(&last_neg_for_ctrl);
                    let events_tx = events_for_ctrl.clone();
                    let state_dir = state_dir_for_ctrl.clone();
                    let transfers_dir = transfers_dir_for_ctrl.clone();
                    let media_srv = Arc::clone(&media_srv_for_handler);
                    let caps_builder = Arc::clone(&caps_for_handler);
                    let access_policy = policy_for_handler();
                    let (take_over, initial_privacy, host_compat_mode, stun_servers) = take_over_cfg
                        .read()
                        .map(|c| {
                            (
                                c.host.take_over_if_busy,
                                c.host.enable_privacy_screen,
                                c.host.compat_mode,
                                c.host.stun_servers.clone(),
                            )
                        })
                        .unwrap_or((true, false, false, Vec::new()));
                    tokio::spawn(async move {
                        handle_incoming_control_session(
                            sess,
                            media_srv,
                            caps_builder,
                            access_policy,
                            take_over,
                            initial_privacy,
                            host_compat_mode,
                            stun_servers,
                            coord,
                            pipeline_lock,
                            shutdown_slot,
                            done_slot,
                            preempt_slot,
                            graceful_end_slot,
                            clip_chan_slot,
                            last_neg,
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
                    "mTLS-TCP control server failed to bind tcp://0.0.0.0:{}: {err:#}",
                    cfg.host.service_port
                )
            })?;
            self.control_server = Some(srv);
            self.media_server = Some(media_srv);
        }
        self.reconcile_easytier(&cfg, &hostname)?;

        info!(
            "FluxDesk v5 services started (tcp+udp port={})",
            cfg.host.service_port
        );
        Ok(())
    }

    fn current_easytier(&self) -> Option<Arc<Mutex<EasyTierSupervisor>>> {
        self.easytier.lock().ok().and_then(|g| g.clone())
    }

    pub fn easytier_slot(&self) -> EasyTierSlot {
        Arc::clone(&self.easytier)
    }

    pub async fn shutdown(&mut self) {
        let sent_graceful = self
            .active_host_graceful_end
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .is_some_and(|tx| tx.send(()).is_ok());
        if sent_graceful {
            let done_rx = self
                .active_host_done
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            if let Some(rx) = done_rx {
                let _ = tokio::time::timeout(Duration::from_millis(150), rx).await;
            }
        }
        if let Ok(mut slot) = self.active_host_shutdown.lock() {
            if let Some(flag) = slot.take() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        self.disconnect_easytier();
        self.lan = None;
        if let Some(ctrl) = self.control_server.take() {
            ctrl.shutdown().await;
        }
        self.media_server = None;
    }

    pub fn easytier_peers(&self) -> Vec<EasyTierPeer> {
        self.current_easytier()
            .and_then(|et| et.lock().ok().and_then(|sup| sup.query_peers().ok()))
            .unwrap_or_default()
    }

    pub fn easytier_running(&self) -> bool {
        self.current_easytier()
            .and_then(|et| et.lock().ok().map(|mut sup| sup.is_running()))
            .unwrap_or(false)
    }

    pub fn disconnect_easytier(&self) {
        stop_easytier_slot(&self.easytier);
    }

    pub fn snapshot_discovery(&self) -> (Vec<EasyTierPeer>, Vec<DeviceSnapshot>) {
        let lan_peers = self
            .lan
            .as_ref()
            .map(LanDiscovery::snapshot)
            .unwrap_or_default();
        let et_peers = self.easytier_peers();
        let self_device_id = self.identity.device_id();
        let self_hostname = self.local_hostname();
        let devices =
            merge_discovered_devices(lan_peers, et_peers.clone(), self_device_id, &self_hostname);
        (et_peers, devices)
    }

    /// Merge externally provided EasyTier peers (e.g. synced from `FluxDeskHostWorker` over IPC)
    /// with this engine's browse-only LAN snapshot without querying `easytier-cli` again.
    pub fn merge_with_easytier_peers(&self, et_peers: Vec<EasyTierPeer>) -> Vec<DeviceSnapshot> {
        let lan_peers = self
            .lan
            .as_ref()
            .map(LanDiscovery::snapshot)
            .unwrap_or_default();
        merge_discovered_devices(
            lan_peers,
            et_peers,
            self.identity.device_id(),
            &self.local_hostname(),
        )
    }

    /// Returns a self-contained blocking closure that polls EasyTier peers/status and merges
    /// them with the current LAN snapshot without holding any lock on `FluxDeskEngine`.
    pub fn build_discovery_poller(
        &self,
    ) -> impl FnOnce() -> (Vec<EasyTierPeer>, bool, Vec<DeviceSnapshot>) + Send + 'static {
        let lan_peers = self
            .lan
            .as_ref()
            .map(LanDiscovery::snapshot)
            .unwrap_or_default();
        let et = self.current_easytier();
        let self_device_id = self.identity.device_id().to_string();
        let self_hostname = self.local_hostname();
        move || {
            let (et_peers, et_running) = match et {
                Some(ref arc) => match arc.lock() {
                    Ok(mut sup) => {
                        let running = sup.is_running();
                        let peers = if running {
                            sup.query_peers().unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        (peers, running)
                    }
                    Err(_) => (Vec::new(), false),
                },
                None => (Vec::new(), false),
            };
            let devices = merge_discovered_devices(
                lan_peers,
                et_peers.clone(),
                &self_device_id,
                &self_hostname,
            );
            (et_peers, et_running, devices)
        }
    }

    pub fn discover_devices(&self) -> Vec<DeviceSnapshot> {
        self.snapshot_discovery().1
    }

    pub async fn send_power_action(
        &self,
        device: &DeviceSnapshot,
        action: PowerActionKind,
    ) -> Result<()> {
        let cfg = self.config.read().unwrap().clone();
        let forward_backend = self
            .current_easytier()
            .map(|et| et as Arc<Mutex<dyn PortForwardBackend>>);
        let access_password = self.peer_access_password(&device.device_id);
        send_power_action_to_peer(
            &self.identity,
            device,
            action,
            &cfg,
            self.build_local_capabilities(),
            forward_backend,
            access_password.as_deref(),
        )
        .await
    }

    pub async fn send_file(&self, device: &DeviceSnapshot, path: &Path) -> Result<TransferRecord> {
        let cfg = self.config.read().unwrap().clone();
        let forward_backend = self
            .current_easytier()
            .map(|et| et as Arc<Mutex<dyn PortForwardBackend>>);
        let access_password = self.peer_access_password(&device.device_id);
        let events_tx = self.events_tx.clone();
        send_file_to_peer(
            &self.identity,
            device,
            path,
            &cfg,
            self.build_local_capabilities(),
            forward_backend,
            access_password.as_deref(),
            move |rec| {
                let _ = events_tx.send(EngineEvent::TransferUpdated(rec));
            },
        )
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
        let access_password = self.peer_access_password(&device.device_id);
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
            access_password.as_deref(),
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
            .current_easytier()
            .map(|et| et as Arc<Mutex<dyn PortForwardBackend>>);
        let access_password = self.peer_access_password(&device.device_id);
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
            access_password.as_deref(),
        )
        .await
    }

    pub fn disable_easytier(&mut self) -> Result<()> {
        self.disconnect_easytier();
        let mut cfg = self.config.read().unwrap().clone();
        if cfg.easytier.enabled {
            cfg.easytier.enabled = false;
            self.save_config(cfg)?;
        }
        Ok(())
    }

    pub fn reconnect_easytier(&mut self) -> Result<()> {
        let mut cfg = self.config.read().unwrap().clone();
        if cfg.easytier.is_configured() && !cfg.easytier.enabled {
            cfg.easytier.enabled = true;
            self.save_config(cfg.clone())?;
        }
        let hostname = self.local_hostname();
        self.reconcile_easytier(&cfg, &hostname)
    }

    fn reconcile_easytier(&mut self, cfg: &AppConfig, hostname: &str) -> Result<()> {
        stop_easytier_slot(&self.easytier);
        if !cfg.easytier.should_auto_connect() {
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
        let et_hostname = encode_easytier_hostname(
            hostname,
            OsKind::current(),
            cfg.host.enabled,
            self.identity.device_id(),
        );
        sup.start(&cfg.easytier, &et_hostname)?;
        if let Ok(mut g) = self.easytier.lock() {
            *g = Some(Arc::new(Mutex::new(sup)));
        }
        Ok(())
    }
}

impl Drop for FluxDeskEngine {
    fn drop(&mut self) {
        self.disconnect_easytier();
    }
}

fn build_capabilities_live(
    device_id: &str,
    config: &Arc<RwLock<AppConfig>>,
    versions: RuntimeVersions,
) -> NodeCapabilities {
    build_capabilities_with_probe(device_id, config, versions, true)
}

fn build_capabilities_with_probe(
    device_id: &str,
    config: &Arc<RwLock<AppConfig>>,
    versions: RuntimeVersions,
    allow_blocking_probe: bool,
) -> NodeCapabilities {
    let cfg = config.read().unwrap().clone();
    let hostname = cfg
        .device_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(machine_hostname);

    let (encoders, decoders) = if allow_blocking_probe {
        let codec_cache = load_or_probe_capabilities(None);
        (codec_cache.encoders, codec_cache.decoders)
    } else {
        load_cached_capabilities_only(None)
            .map(|c| (c.encoders, c.decoders))
            .unwrap_or_default()
    };
    let media = MediaCapabilities {
        encoders,
        decoders,
        hdr_supported: false,
        audio_opus_frame_ms: 5,
        take_over_if_busy: cfg.host.take_over_if_busy,
    };

    NodeCapabilities {
        device_id: device_id.to_string(),
        hostname,
        os: OsKind::current(),
        arch: std::env::consts::ARCH.to_string(),
        service_port: cfg.host.service_port,
        host_enabled: cfg.host.enabled,
        virtual_display_supported: DisplayManager::supports_virtual_display(),
        displays: DisplayManager::list_displays().unwrap_or_default(),
        media,
        lan_addrs: local_ipv4_addresses(),
        versions,
    }
}

fn is_session_authorized_under_policy(sess: &ControlSession, policy: &HostAccessPolicy) -> bool {
    if policy.is_device_trusted(&sess.verified_peer_device_id) {
        return true;
    }
    if policy.has_access_password() {
        return sess.auth_method == PeerAuthMethod::AccessPassword;
    }
    if sess.auth_method == PeerAuthMethod::OpenLan && policy.require_auth_on_lan {
        return false;
    }
    matches!(
        sess.auth_method,
        PeerAuthMethod::TrustedDevice
            | PeerAuthMethod::AccessPassword
            | PeerAuthMethod::MeshSecret
            | PeerAuthMethod::OpenLan
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_control_session(
    mut sess: ControlSession,
    media_srv: Arc<MediaUdpServer>,
    caps_builder: Arc<dyn Fn() -> NodeCapabilities + Send + Sync>,
    access_policy: HostAccessPolicy,
    take_over: bool,
    initial_privacy_screen: bool,
    host_compat_mode: bool,
    stun_servers: Vec<String>,
    coord: Arc<Mutex<HostSessionCoordinator>>,
    pipeline_lock: Arc<tokio::sync::Mutex<()>>,
    shutdown_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    done_slot: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    preempt_slot: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    graceful_end_slot: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    clip_chan_slot: ClipboardChannelSlot,
    last_neg: Arc<Mutex<Option<LastHostNegotiation>>>,
    events_tx: broadcast::Sender<EngineEvent>,
    state_dir: std::path::PathBuf,
    transfers_dir: std::path::PathBuf,
) {
    let peer_id = sess.verified_peer_device_id.clone();
    let peer_name = sess.peer_capabilities.hostname.clone();
    let peer_os = sess.peer_capabilities.os;
    let route = if sess.is_wan_tunnel || sess.peer_addr.ip().is_loopback() {
        RouteKind::EasyTierP2p
    } else {
        RouteKind::LanDirect
    };

    let first_msg = match sess.recv_control().await {
        Ok(m) => m,
        Err(err) => {
            warn!("incoming mTLS-TCP control read failed for {peer_name} ({peer_id}): {err:#}");
            return;
        }
    };

    if !is_session_authorized_under_policy(&sess, &access_policy) {
        warn!(
            target: LOG_SESSION,
            "rejected unauthorized incoming control action from {peer_name} ({peer_id})"
        );
        let denied = "未通过受控端访问鉴权".to_string();
        match first_msg {
            ControlMessage::PrepareStream { session_id, .. } => {
                let _ = sess
                    .send_control(&ControlMessage::StreamFailed {
                        session_id,
                        reason: denied,
                    })
                    .await;
            }
            ControlMessage::FileOffer { transfer_id, .. } => {
                let _ = sess
                    .send_control(&ControlMessage::FileAccept {
                        transfer_id,
                        accepted: false,
                        reason: Some(denied),
                    })
                    .await;
            }
            ControlMessage::PowerAction { .. } => {
                let _ = sess
                    .send_control(&ControlMessage::PowerActionResult {
                        ok: false,
                        reason: Some(denied),
                    })
                    .await;
            }
            _ => {}
        }
        return;
    }
    match first_msg {
        ControlMessage::FileOffer {
            transfer_id,
            file_name,
            total_bytes,
            sha256,
        } => {
            let is_mobile_log =
                file_name.starts_with("fluxdesk-mobile-") && file_name.ends_with(".log");
            let dest_dir = if is_mobile_log {
                let log_dir = fluxdesk_platform::current_log_dir();
                let _ = std::fs::create_dir_all(&log_dir);
                fluxdesk_platform::prune_expired_logs(
                    &log_dir,
                    fluxdesk_platform::LOG_RETENTION_DAYS,
                );
                log_dir
            } else {
                transfers_dir.clone()
            };
            let ev_tx = events_tx.clone();
            if let Err(err) = receive_file_over_tcp(
                &mut sess,
                transfer_id,
                file_name,
                total_bytes,
                sha256,
                &dest_dir,
                &peer_name,
                move |rec| {
                    let _ = ev_tx.send(EngineEvent::TransferUpdated(rec));
                },
            )
            .await
            {
                warn!("mTLS-TCP file receive failed from {peer_name}: {err:#}");
            }
        }
        ControlMessage::PrepareStream {
            session_id,
            spec,
            client_decoders,
            prefer_compat_mode,
        } => {
            let _pipeline_guard = pipeline_lock.lock().await;
            let effective_decoders = if client_decoders.is_empty() {
                sess.peer_capabilities.media.decoders.clone()
            } else {
                client_decoders
            };
            let mut effective_spec = spec.clone();
            let mut effective_host_caps = caps_builder();
            // Wake sleeping host display before enumerating monitors/negotiating resolution so
            // locked Macs with powered-down displays advertise their real native resolution.
            if effective_host_caps.displays.is_empty() || fluxdesk_platform::is_display_asleep() {
                if fluxdesk_platform::wake_display("FluxDesk incoming remote session") {
                    for _ in 0..20 {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        if let Ok(refreshed) = fluxdesk_platform::DisplayManager::list_displays() {
                            if !refreshed.is_empty() && !fluxdesk_platform::is_display_asleep() {
                                effective_host_caps.displays = refreshed;
                                break;
                            }
                            if !refreshed.is_empty() {
                                effective_host_caps.displays = refreshed;
                            }
                        }
                    }
                }
            }
            let wants_virtual = effective_spec.display_id.as_deref() == Some("__virtual__")
                || (effective_spec.use_virtual_display && effective_host_caps.displays.is_empty());
            let display_guard = if wants_virtual
                && fluxdesk_platform::DisplayManager::supports_virtual_display()
            {
                let req_w = effective_spec.width.unwrap_or(1920);
                let req_h = effective_spec.height.unwrap_or(1080);
                match fluxdesk_platform::DisplaySessionGuard::prepare(
                    Some(req_w),
                    Some(req_h),
                    effective_spec.fps,
                    true,
                ) {
                    Ok(guard) => {
                        if let Some(ref vid) = guard.virtual_display_id {
                            effective_spec.display_id = Some(vid.clone());
                            if let Ok(refreshed) =
                                fluxdesk_platform::DisplayManager::list_displays()
                            {
                                if !refreshed.is_empty() {
                                    effective_host_caps.displays = refreshed;
                                }
                            }
                        }
                        Some(guard)
                    }
                    Err(err) => {
                        warn!(
                            "virtual display setup failed (continuing on physical display): {err:#}"
                        );
                        if effective_spec.display_id.as_deref() == Some("__virtual__") {
                            effective_spec.display_id = None;
                        }
                        None
                    }
                }
            } else {
                if effective_spec.display_id.as_deref() == Some("__virtual__") {
                    effective_spec.display_id = None;
                }
                if effective_spec.match_client_resolution {
                    if let (Some(cw), Some(ch)) = (
                        effective_spec.client_viewport_width,
                        effective_spec.client_viewport_height,
                    ) {
                        match fluxdesk_platform::DisplaySessionGuard::prepare_for_display(
                            effective_spec.display_id.as_deref(),
                            Some(cw),
                            Some(ch),
                            effective_spec.fps,
                            false,
                            true,
                        ) {
                            Ok(guard) => {
                                if let Ok(refreshed) =
                                    fluxdesk_platform::DisplayManager::list_displays()
                                {
                                    if !refreshed.is_empty() {
                                        effective_host_caps.displays = refreshed;
                                    }
                                }
                                Some(guard)
                            }
                            Err(err) => {
                                warn!("host display best-match mode switch skipped: {err:#}");
                                None
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            let virtual_display_id = display_guard
                .as_ref()
                .and_then(|g| g.virtual_display_id.clone());

            let tiers = build_profile_ladder(
                &effective_host_caps,
                &sess.peer_capabilities,
                &effective_decoders,
                &effective_spec,
                route,
                prefer_compat_mode || host_compat_mode,
            );
            if tiers.is_empty() {
                warn!("rejecting PrepareStream from {peer_name} ({peer_id}): no compatible codec intersection");
                let _ = sess
                    .send_control(&ControlMessage::StreamFailed {
                        session_id,
                        reason: "no mutually supported video codec profile".to_string(),
                    })
                    .await;
                return;
            }
            let negotiated = tiers[0].clone();
            let available_tiers = tiers.len();
            let admit_res = coord.lock().ok().map(|mut c| {
                let _ = c.tick_grace_expiry(Instant::now());
                c.admit_controller(&peer_id, &peer_name, route, take_over, Instant::now())
            });
            let Some(Ok((coord_sid, preempted_by))) = admit_res else {
                warn!("rejecting PrepareStream from {peer_name} ({peer_id}): active session refuses preemption");
                let _ = sess
                    .send_control(&ControlMessage::StreamFailed {
                        session_id,
                        reason: "another controller is active and preemption is disabled"
                            .to_string(),
                    })
                    .await;
                return;
            };

            if let Some(by_name) = preempted_by {
                if let Ok(mut slot) = preempt_slot.lock() {
                    if let Some(tx) = slot.take() {
                        let _ = tx.send(by_name);
                    }
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            stop_and_wait_previous_host_pipeline(&shutdown_slot, &done_slot).await;

            let media_token: u64 = rand::random();
            let media_key: [u8; 32] = rand::random();
            let media_port = media_srv.listen_addr().port();
            let host_media = match media_srv.register_session(media_token, media_key) {
                Ok(ch) => ch,
                Err(err) => {
                    warn!("failed to register UDP media session: {err:#}");
                    let _ = sess
                        .send_control(&ControlMessage::StreamFailed {
                            session_id,
                            reason: format!("media UDP init failed: {err}"),
                        })
                        .await;
                    return;
                }
            };

            let client_caps_snapshot = sess.peer_capabilities.clone();
            if let Ok(mut ln) = last_neg.lock() {
                *ln = Some(LastHostNegotiation {
                    tiers: tiers.clone(),
                    client_caps: client_caps_snapshot.clone(),
                    client_decoders: effective_decoders.clone(),
                    spec: effective_spec.clone(),
                });
            }

            let (clip_chan_tx, clip_chan_rx) = mpsc::unbounded_channel::<ControlSession>();
            if let Ok(mut slot) = clip_chan_slot.lock() {
                *slot = Some((session_id.clone(), peer_id.clone(), clip_chan_tx));
            }

            if let Err(err) = sess
                .send_control(&ControlMessage::StreamReady {
                    session_id: session_id.clone(),
                    session_epoch: 1,
                    active_profile: negotiated.clone(),
                    available_tiers,
                    virtual_display_id: virtual_display_id.clone(),
                    media_port,
                    media_token,
                    media_key,
                })
                .await
            {
                warn!("failed to send StreamReady to {peer_name} ({peer_id}): {err:#}");
                clear_clipboard_channel_slot(&clip_chan_slot, &session_id);
                if let Ok(mut c) = coord.lock() {
                    c.close_for(coord_sid, CloseReason::PeerClosed);
                }
                return;
            }
            info!(
                "host launching v4 TCP+UDP streaming pipeline for {peer_name} ({peer_id}): session_id={} tiers={} {:?} {}x{}@{}fps yuv444={} clipboard={}",
                session_id,
                available_tiers,
                negotiated.codec,
                negotiated.encode_width,
                negotiated.encode_height,
                negotiated.fps,
                negotiated.yuv444,
                spec.enable_clipboard_sync
            );

            launch_host_pipeline(
                sess,
                host_media,
                session_id,
                coord_sid,
                tiers,
                effective_host_caps,
                client_caps_snapshot,
                effective_decoders,
                effective_spec,
                display_guard,
                initial_privacy_screen,
                1,
                route,
                peer_os,
                peer_name,
                coord,
                shutdown_slot,
                done_slot,
                preempt_slot,
                graceful_end_slot,
                clip_chan_slot,
                clip_chan_rx,
                events_tx,
                state_dir,
                transfers_dir,
                stun_servers,
            );
        }
        ControlMessage::ResumeSession { session_id, .. } => {
            let _pipeline_guard = pipeline_lock.lock().await;
            let resumed = coord.lock().ok().and_then(|mut c| {
                c.resume_controller_if_within_grace(&peer_id, route, Instant::now())
            });
            let Some((coord_sid, next_epoch)) = resumed else {
                let _ = sess
                    .send_control(&ControlMessage::StreamFailed {
                        session_id,
                        reason: "8s reconnect grace window expired".to_string(),
                    })
                    .await;
                return;
            };
            let Some(prev_neg) = last_neg.lock().ok().and_then(|g| g.clone()) else {
                let _ = sess
                    .send_control(&ControlMessage::StreamFailed {
                        session_id,
                        reason: "no prior negotiated session profile to resume".to_string(),
                    })
                    .await;
                return;
            };
            stop_and_wait_previous_host_pipeline(&shutdown_slot, &done_slot).await;
            let media_token: u64 = rand::random();
            let media_key: [u8; 32] = rand::random();
            let media_port = media_srv.listen_addr().port();
            let Ok(host_media) = media_srv.register_session(media_token, media_key) else {
                return;
            };
            let active_profile = prev_neg.tiers[0].clone();
            let available_tiers = prev_neg.tiers.len();
            let (clip_chan_tx, clip_chan_rx) = mpsc::unbounded_channel::<ControlSession>();
            if let Ok(mut slot) = clip_chan_slot.lock() {
                *slot = Some((session_id.clone(), peer_id.clone(), clip_chan_tx));
            }
            if sess
                .send_control(&ControlMessage::StreamReady {
                    session_id: session_id.clone(),
                    session_epoch: next_epoch,
                    active_profile,
                    available_tiers,
                    virtual_display_id: None,
                    media_port,
                    media_token,
                    media_key,
                })
                .await
                .is_err()
            {
                clear_clipboard_channel_slot(&clip_chan_slot, &session_id);
                if let Ok(mut c) = coord.lock() {
                    c.close_for(coord_sid, CloseReason::PeerClosed);
                }
                return;
            }
            launch_host_pipeline(
                sess,
                host_media,
                session_id,
                coord_sid,
                prev_neg.tiers,
                caps_builder(),
                prev_neg.client_caps,
                prev_neg.client_decoders,
                prev_neg.spec,
                None,
                initial_privacy_screen,
                next_epoch,
                route,
                peer_os,
                peer_name,
                coord,
                shutdown_slot,
                done_slot,
                preempt_slot,
                graceful_end_slot,
                clip_chan_slot,
                clip_chan_rx,
                events_tx,
                state_dir,
                transfers_dir,
                stun_servers,
            );
        }
        ControlMessage::AttachClipboardChannel { session_id } => {
            let target = clip_chan_slot.lock().ok().and_then(|g| {
                g.as_ref().and_then(|(active_sid, active_peer, tx)| {
                    if active_sid == &session_id && active_peer == &peer_id {
                        Some(tx.clone())
                    } else {
                        None
                    }
                })
            });
            match target {
                Some(tx) => {
                    if tx.send(sess).is_err() {
                        warn!(
                            target: LOG_TRANSFER,
                            "clipboard channel attach dropped for ended session_id={session_id}"
                        );
                    }
                }
                None => {
                    warn!(
                        target: LOG_TRANSFER,
                        "rejected AttachClipboardChannel from {peer_name} ({peer_id}) for unknown session_id={session_id}"
                    );
                }
            }
        }
        ControlMessage::PowerAction { action } => {
            info!(
                target: LOG_SESSION,
                "received remote PowerAction {:?} from {} ({})",
                action, peer_name, peer_id
            );
            let (ok, reason) = match fluxdesk_platform::execute_power_action(action) {
                Ok(()) => (true, None),
                Err(err) => {
                    warn!(
                        target: LOG_SESSION,
                        "remote PowerAction {:?} failed: {err:#}",
                        action
                    );
                    (false, Some(err.to_string()))
                }
            };
            let _ = sess
                .send_control(&ControlMessage::PowerActionResult { ok, reason })
                .await;
        }
        _ => {}
    }
}

struct PipelineDoneSignal(Option<oneshot::Sender<()>>);

impl Drop for PipelineDoneSignal {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

async fn stop_and_wait_previous_host_pipeline(
    shutdown_slot: &Arc<Mutex<Option<Arc<AtomicBool>>>>,
    done_slot: &Arc<Mutex<Option<oneshot::Receiver<()>>>>,
) {
    if let Ok(mut prev) = shutdown_slot.lock() {
        if let Some(old_flag) = prev.take() {
            old_flag.store(true, Ordering::Relaxed);
        }
    }
    let prev_done = done_slot.lock().ok().and_then(|mut g| g.take());
    if let Some(rx) = prev_done {
        if tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .is_err()
        {
            warn!("previous host media pipeline did not exit within 3s before restart");
        }
    }
}

fn clear_clipboard_channel_slot(slot: &ClipboardChannelSlot, session_id: &str) {
    if let Ok(mut guard) = slot.lock() {
        if guard
            .as_ref()
            .is_some_and(|(active_sid, _, _)| active_sid == session_id)
        {
            *guard = None;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_host_pipeline(
    sess: ControlSession,
    host_media: HostMediaChannel,
    session_id: String,
    coord_sid: u64,
    tiers: Vec<StreamProfile>,
    host_caps: NodeCapabilities,
    client_caps: NodeCapabilities,
    client_decoders: Vec<CodecCapability>,
    spec: StreamRequestSpec,
    display_guard: Option<fluxdesk_platform::DisplaySessionGuard>,
    initial_privacy_screen: bool,
    initial_epoch: u32,
    route: RouteKind,
    peer_os: OsKind,
    peer_name: String,
    coord: Arc<Mutex<HostSessionCoordinator>>,
    shutdown_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    done_slot: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    preempt_slot: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    graceful_end_slot: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    clip_chan_slot: ClipboardChannelSlot,
    clip_chan_rx: mpsc::UnboundedReceiver<ControlSession>,
    events_tx: broadcast::Sender<EngineEvent>,
    state_dir: std::path::PathBuf,
    transfers_dir: std::path::PathBuf,
    stun_servers: Vec<String>,
) {
    let shutdown = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let done_signal = PipelineDoneSignal(Some(done_tx));
    let (p_tx, p_rx) = oneshot::channel::<String>();
    let (end_tx, end_rx) = oneshot::channel::<()>();
    if let Ok(mut slot) = shutdown_slot.lock() {
        *slot = Some(Arc::clone(&shutdown));
    }
    if let Ok(mut slot) = done_slot.lock() {
        *slot = Some(done_rx);
    }
    if let Ok(mut slot) = preempt_slot.lock() {
        *slot = Some(p_tx);
    }
    if let Ok(mut slot) = graceful_end_slot.lock() {
        *slot = Some(end_tx);
    }
    let coord_exit = Arc::clone(&coord);
    let events_tx_transfer = events_tx.clone();
    let events_tx_exit = events_tx.clone();
    let session_id_evt = session_id.clone();
    let peer_name_evt = peer_name.clone();
    let _ = events_tx.send(EngineEvent::HostSessionChanged(Some(
        IncomingHostSessionInfo {
            session_id: session_id_evt,
            peer_name: peer_name_evt.clone(),
            route,
        },
    )));
    info!(
        target: LOG_SESSION,
        "incoming host session started: peer={} route={:?} session_id={}",
        peer_name_evt, route, session_id
    );
    let on_transfer: Arc<dyn Fn(TransferRecord) + Send + Sync> = Arc::new(move |rec| {
        let _ = events_tx_transfer.send(EngineEvent::TransferUpdated(rec));
    });
    let initial_game_mode = spec.game_mode;
    let session_id_cleanup = session_id.clone();

    spawn_host_media_pipeline(
        sess,
        host_media,
        HostPipelineParams {
            session_id,
            tiers,
            host_caps,
            client_caps,
            client_decoders,
            spec,
            display_guard,
            initial_game_mode,
            initial_privacy_screen,
            initial_epoch,
            route,
            peer_os,
            peer_name,
            state_dir,
            transfers_dir,
            stun_servers,
            preempt_rx: p_rx,
            graceful_end_rx: end_rx,
            shutdown,
            client_idle_timeout: HOST_CLIENT_IDLE_TIMEOUT,
            clipboard_channel_rx: Some(clip_chan_rx),
            on_transfer,
            encoder_factory: Arc::new(create_encoder),
            on_exit: Box::new(move |clean_end| {
                let _done = done_signal;
                clear_clipboard_channel_slot(&clip_chan_slot, &session_id_cleanup);
                let _ = events_tx_exit.send(EngineEvent::HostSessionChanged(None));
                info!(
                    target: LOG_SESSION,
                    "incoming host session ended: peer={} clean_end={}",
                    peer_name_evt, clean_end
                );
                if clean_end {
                    if let Ok(mut c) = coord_exit.lock() {
                        c.close_for(coord_sid, CloseReason::UserRequested);
                    }
                } else {
                    let entered = coord_exit
                        .lock()
                        .ok()
                        .map(|mut c| c.enter_reconnecting_for(coord_sid, 0, Instant::now()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::{
        ClientMediaChannel, ControlServer, ControlSession, MediaUdpServer, connect_control_session,
    };
    use crate::pipeline::{ClientPipelineParams, StreamPhase, StreamUiState};
    use fluxdesk_proto::{MediaBackend, VideoCodec};
    use std::net::SocketAddr;
    use tokio::sync::watch;

    fn test_capabilities(device_id: &str, name: &str) -> NodeCapabilities {
        NodeCapabilities {
            device_id: device_id.to_string(),
            hostname: name.to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            service_port: 0,
            host_enabled: true,
            virtual_display_supported: false,
            displays: Vec::new(),
            media: MediaCapabilities {
                encoders: vec![
                    CodecCapability {
                        codec: VideoCodec::H264,
                        backend: MediaBackend::FfmpegNvenc,
                        is_hardware: true,
                        max_width: 3840,
                        max_height: 2160,
                        max_fps: 60,
                        priority: 20,
                        supports_yuv444: false,
                    },
                    CodecCapability {
                        codec: VideoCodec::H264,
                        backend: MediaBackend::FfmpegAmf,
                        is_hardware: true,
                        max_width: 3840,
                        max_height: 2160,
                        max_fps: 60,
                        priority: 22,
                        supports_yuv444: false,
                    },
                    CodecCapability {
                        codec: VideoCodec::H264,
                        backend: MediaBackend::FfmpegQsv,
                        is_hardware: true,
                        max_width: 3840,
                        max_height: 2160,
                        max_fps: 60,
                        priority: 24,
                        supports_yuv444: false,
                    },
                    CodecCapability {
                        codec: VideoCodec::H264,
                        backend: MediaBackend::FfmpegMf,
                        is_hardware: true,
                        max_width: 1920,
                        max_height: 1200,
                        max_fps: 60,
                        priority: 35,
                        supports_yuv444: false,
                    },
                    CodecCapability {
                        codec: VideoCodec::Vp9,
                        backend: MediaBackend::FfmpegVpx,
                        is_hardware: false,
                        max_width: 1920,
                        max_height: 1200,
                        max_fps: 30,
                        priority: 95,
                        supports_yuv444: false,
                    },
                ],
                decoders: vec![
                    CodecCapability {
                        codec: VideoCodec::H264,
                        backend: MediaBackend::FfmpegD3d11va,
                        is_hardware: true,
                        max_width: 3840,
                        max_height: 2160,
                        max_fps: 60,
                        priority: 20,
                        supports_yuv444: false,
                    },
                    CodecCapability {
                        codec: VideoCodec::H264,
                        backend: MediaBackend::FfmpegSw,
                        is_hardware: false,
                        max_width: 3840,
                        max_height: 2160,
                        max_fps: 30,
                        priority: 85,
                        supports_yuv444: true,
                    },
                    CodecCapability {
                        codec: VideoCodec::Vp9,
                        backend: MediaBackend::FfmpegSw,
                        is_hardware: false,
                        max_width: 1920,
                        max_height: 1200,
                        max_fps: 30,
                        priority: 90,
                        supports_yuv444: false,
                    },
                ],
                ..Default::default()
            },
            lan_addrs: vec!["127.0.0.1".to_string()],
            versions: RuntimeVersions::default(),
        }
    }

    fn test_spec() -> StreamRequestSpec {
        StreamRequestSpec {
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
            match_client_resolution: false,
            client_viewport_width: None,
            client_viewport_height: None,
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

        let (sess_tx, sess_rx) = oneshot::channel::<ControlSession>();
        let sess_tx = Arc::new(Mutex::new(Some(sess_tx)));
        let host_caps_srv = host_caps.clone();

        let media_srv = Arc::new(MediaUdpServer::start(0).await.expect("start MediaUdpServer"));
        let srv = ControlServer::start(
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
        .expect("start loopback ControlServer");
        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());

        let host_caps_handle = host_caps.clone();
        let media_srv_handle = Arc::clone(&media_srv);
        let server_task = tokio::spawn(async move {
            let mut sess = sess_rx
                .await
                .expect("authenticate client mTLS + HMAC without prior pairing");
            let msg = sess.recv_control().await.expect("recv PrepareStream");
            let ControlMessage::PrepareStream {
                session_id,
                spec,
                client_decoders,
                prefer_compat_mode,
            } = msg
            else {
                panic!("unexpected first message: {msg:?}");
            };
            let tiers = build_profile_ladder(
                &host_caps_handle,
                &sess.peer_capabilities,
                &client_decoders,
                &spec,
                RouteKind::LanDirect,
                prefer_compat_mode,
            );
            let negotiated = tiers[0].clone();
            let token: u64 = 0x1234_5678_9ABC_DEF0;
            let key = [0x33u8; 32];
            let host_media = media_srv_handle
                .register_session(token, key)
                .expect("register media session");
            sess.send_control(&ControlMessage::StreamReady {
                session_id,
                session_epoch: 1,
                active_profile: negotiated,
                available_tiers: tiers.len(),
                virtual_display_id: None,
                media_port: media_srv_handle.listen_addr().port(),
                media_token: token,
                media_key: key,
            })
            .await
            .expect("send StreamReady");
            (sess, host_media, tiers, spec, client_decoders)
        });

        let client_decoders = client_caps.media.decoders.clone();
        let mut client_sess = connect_control_session(
            &client_id,
            Some(host_id.device_id().to_string()),
            addr,
            false,
            client_caps.clone(),
            "loopback-net",
            "loopback-secret",
        )
        .await
        .expect("connect_control_session without pairing");

        let session_id = "loopback-test-1".to_string();
        client_sess
            .send_control(&ControlMessage::PrepareStream {
                session_id: session_id.clone(),
                spec: test_spec(),
                client_decoders,
                prefer_compat_mode: false,
            })
            .await
            .expect("send PrepareStream");

        let ready = client_sess.recv_control().await.expect("recv StreamReady");
        let ControlMessage::StreamReady {
            session_epoch,
            active_profile: negotiated,
            available_tiers,
            media_port,
            media_token,
            media_key,
            ..
        } = ready
        else {
            panic!("unexpected response to PrepareStream: {ready:?}");
        };

        let media_addr = SocketAddr::new("127.0.0.1".parse().unwrap(), media_port);
        let client_media = ClientMediaChannel::connect(media_addr, media_token, media_key)
            .await
            .expect("connect client UDP media");
        client_media
            .handshake(Duration::from_secs(2))
            .await
            .expect("UDP media handshake");

        let (host_sess, host_media, tiers, spec, negotiated_decoders) =
            server_task.await.expect("server handshake task");

        let (events_tx, _) = broadcast::channel(8);
        let coord = Arc::new(Mutex::new(HostSessionCoordinator::new()));
        let (coord_sid, _) = coord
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
        let done_slot = Arc::new(Mutex::new(None));
        let preempt_slot = Arc::new(Mutex::new(None));
        let graceful_end_slot = Arc::new(Mutex::new(None));
        let clip_chan_slot = Arc::new(Mutex::new(None));
        let (_clip_chan_tx, clip_chan_rx) = mpsc::unbounded_channel();
        let temp_dir =
            std::env::temp_dir().join(format!("fluxdesk-loopback-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let host_client_caps = host_sess.peer_capabilities.clone();

        launch_host_pipeline(
            host_sess,
            host_media,
            session_id.clone(),
            coord_sid,
            tiers,
            host_caps,
            host_client_caps,
            negotiated_decoders,
            spec,
            None,
            false,
            session_epoch,
            RouteKind::LanDirect,
            OsKind::current(),
            "client-loopback".to_string(),
            coord,
            Arc::clone(&shutdown_slot),
            Arc::clone(&done_slot),
            Arc::clone(&preempt_slot),
            Arc::clone(&graceful_end_slot),
            Arc::clone(&clip_chan_slot),
            clip_chan_rx,
            events_tx,
            temp_dir.clone(),
            temp_dir.clone(),
            Vec::new(),
        );

        let (_input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ctrl_cmd_tx, ctrl_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = tokio::sync::mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let hud_stats = Arc::new(Mutex::new(crate::pipeline::LiveStreamHudStats::default()));
        let audio_muted = Arc::new(AtomicBool::new(false));
        let (ui_state_tx, ui_state_rx) = watch::channel(StreamUiState::initial(
            StreamPhase::Negotiating,
            session_epoch,
            available_tiers,
            &negotiated,
        ));
        let rendered_frames = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let rendered_frames_cb = Arc::clone(&rendered_frames);

        let client_task = crate::pipeline::spawn_client_media_pipeline(
            client_sess,
            client_media,
            ClientPipelineParams::new(
                negotiated,
                session_epoch,
                available_tiers,
                RouteKind::LanDirect,
                session_id.clone(),
                Arc::new(move |_frame| {
                    rendered_frames_cb.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }),
                Arc::new(|_cursor| {}),
                hud_stats,
                audio_muted,
                Arc::clone(&ended),
                Arc::clone(&preempted),
                ui_state_tx,
            ),
            input_rx,
            ctrl_cmd_rx,
            clip_rx,
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if rendered_frames.load(Ordering::Relaxed) > 0
                && ui_state_rx.borrow().phase == StreamPhase::Streaming
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            !ended.load(Ordering::Relaxed),
            "loopback media pipeline exited prematurely"
        );
        assert!(
            rendered_frames.load(Ordering::Relaxed) > 0,
            "loopback media pipeline rendered 0 frames (phase={:?})",
            ui_state_rx.borrow().phase
        );
        assert_eq!(ui_state_rx.borrow().phase, StreamPhase::Streaming);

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

        let (sess_tx, sess_rx) = oneshot::channel::<ControlSession>();
        let sess_tx = Arc::new(Mutex::new(Some(sess_tx)));
        let host_caps_srv = host_caps.clone();

        let media_srv = MediaUdpServer::start(0).await.expect("start MediaUdpServer");
        let srv = ControlServer::start(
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
        .expect("start ControlServer");
        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());

        let client_sess = connect_control_session(
            &client_id,
            Some(host_id.device_id().to_string()),
            addr,
            false,
            client_caps.clone(),
            "cursor-net",
            "cursor-secret",
        )
        .await
        .expect("connect client");
        let mut host_sess = sess_rx.await.expect("accept host");

        let token = 0xABCD_0001u64;
        let key = [0x55u8; 32];
        let host_media = media_srv.register_session(token, key).unwrap();
        let host_tx = host_media.sender();
        let client_media = ClientMediaChannel::connect(
            SocketAddr::new("127.0.0.1".parse().unwrap(), media_srv.listen_addr().port()),
            token,
            key,
        )
        .await
        .unwrap();
        client_media.handshake(Duration::from_secs(2)).await.unwrap();

        let (_input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ctrl_cmd_tx, ctrl_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = tokio::sync::mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let preempted = Arc::new(AtomicBool::new(false));
        let hud_stats = Arc::new(Mutex::new(crate::pipeline::LiveStreamHudStats::default()));
        let audio_muted = Arc::new(AtomicBool::new(false));
        let cursor_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let cursor_count_sink = Arc::clone(&cursor_count);

        let tiers = build_profile_ladder(
            &host_caps,
            &client_caps,
            &client_caps.media.decoders,
            &test_spec(),
            RouteKind::LanDirect,
            false,
        );
        let negotiated = tiers[0].clone();
        let (ui_state_tx, _ui_state_rx) = watch::channel(StreamUiState::initial(
            StreamPhase::Negotiating,
            1,
            tiers.len(),
            &negotiated,
        ));
        let client_task = crate::pipeline::spawn_client_media_pipeline(
            client_sess,
            client_media,
            ClientPipelineParams::new(
                negotiated,
                1,
                tiers.len(),
                RouteKind::LanDirect,
                "cursor-cancel-safety".to_string(),
                Arc::new(|_| Ok(())),
                Arc::new(move |_| {
                    cursor_count_sink.fetch_add(1, Ordering::Relaxed);
                }),
                hud_stats,
                audio_muted,
                Arc::clone(&ended),
                Arc::clone(&preempted),
                ui_state_tx,
            ),
            input_rx,
            ctrl_cmd_rx,
            clip_rx,
        );

        let large_rgba = vec![0u8; 64 * 64 * 4];
        let dg_flood = tokio::spawn(async move {
            let pkt = [0xAAu8; 200];
            for _ in 0..80 {
                let _ = host_tx.send_datagram(&pkt).await;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        for i in 0..20u64 {
            host_sess
                .send_control(&ControlMessage::CursorShape(
                    fluxdesk_proto::CursorShapeUpdate {
                        shape_hash: 1000 + i,
                        width: 64,
                        height: 64,
                        hotspot_x: 4,
                        hotspot_y: 4,
                        visible: true,
                        rgba32: large_rgba.clone(),
                        system_cursor: None,
                        host_dpi_scale_pct: 100,
                    },
                ))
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
        drop(host_media);
        media_srv.shutdown().await;
        srv.shutdown().await;
    }
}
