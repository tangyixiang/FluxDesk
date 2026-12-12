use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use fluxdesk_platform::{
    DisplayManager, FluxDeskPaths, PermissionCheck, SecretStore, check_permissions,
    local_ipv4_addresses, machine_hostname,
};
use fluxdesk_proto::{
    DeviceIdentity, NodeCapabilities, OsKind, RuntimeVersions, SunshinePortSet,
    default_slot_for_device, pick_non_conflicting_slot,
};
use tokio::sync::{broadcast, oneshot};
use tracing::{info, warn};

use crate::config::{AppConfig, StreamPreset};
use crate::control::{ControlServer, ControlServerHooks, TransferRecord};
use crate::discovery::{DeviceSnapshot, LanDiscovery, merge_discovered_devices};
use crate::identity_store::load_or_create_identity;
use crate::mux::MuxServer;
use crate::runtime::downloader::{DownloadProgress, RuntimeManager};
use crate::runtime::easytier::{EasyTierPeer, EasyTierSupervisor, locate_easytier_binaries};
use crate::runtime::manifest::{RuntimeKind, RuntimeManifest};
use crate::runtime::moonlight::{MoonlightAdapter, locate_moonlight_binary};
use crate::runtime::sunshine::{SunshineAdapter, locate_sunshine_binary, submit_pin_to_port};
use crate::session::{
    ActiveStreamSession, PendingPairRequest, pair_with_peer, send_file_to_peer,
    start_stream_session,
};
use crate::transport::PortForwardBackend;

#[derive(Debug, Clone)]
pub enum EngineEvent {
    DevicesUpdated(Vec<DeviceSnapshot>),
    PairApprovalNeeded(PendingPairRequest),
    DownloadProgress(DownloadProgress),
    TransferUpdated(TransferRecord),
    StatusMessage(String),
}

/// Thin orchestration facade coordinating config, discovery, control server,
/// managed runtimes, and active streaming sessions.
pub struct FluxDeskEngine {
    pub paths: FluxDeskPaths,
    pub identity: DeviceIdentity,
    pub config: Arc<RwLock<AppConfig>>,
    secrets: SecretStore,
    lan: Option<LanDiscovery>,
    easytier: Option<Arc<Mutex<EasyTierSupervisor>>>,
    sunshine: Arc<Mutex<Option<SunshineAdapter>>>,
    control_server: Option<ControlServer>,
    mux_server: Option<MuxServer>,
    events_tx: broadcast::Sender<EngineEvent>,
    pending_pairs: Arc<Mutex<HashMap<String, oneshot::Sender<(bool, Option<String>)>>>>,
    active_sessions: Arc<Mutex<usize>>,
    cached_moonlight_ver: Mutex<Option<(PathBuf, String)>>,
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
            secrets,
            lan: None,
            easytier: None,
            sunshine: Arc::new(Mutex::new(None)),
            control_server: None,
            mux_server: None,
            events_tx,
            pending_pairs: Arc::new(Mutex::new(HashMap::new())),
            active_sessions: Arc::new(Mutex::new(0)),
            cached_moonlight_ver: Mutex::new(None),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events_tx.subscribe()
    }

    pub fn local_slot(&self) -> u16 {
        let cfg = self.config.read().unwrap();
        cfg.host
            .preferred_slot
            .unwrap_or_else(|| default_slot_for_device(self.identity.device_id(), cfg.host.max_slots))
    }

    pub fn local_sunshine_ports(&self) -> Option<SunshinePortSet> {
        let cfg = self.config.read().unwrap();
        SunshinePortSet::from_slot(cfg.host.origin_base_port, cfg.host.port_stride, self.local_slot())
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
        let manifest =
            RuntimeManifest::load(&self.paths.runtime_manifest_file()).unwrap_or_default();

        let moonlight = locate_moonlight_binary(
            manifest.active_dir(RuntimeKind::Moonlight).as_deref(),
            &self.paths.moonlight_dir(),
            cfg.overrides.moonlight.as_deref(),
        )
        .and_then(|p| self.cached_or_probe_moonlight_version(&p))
        .or_else(|| {
            manifest
                .active_version(RuntimeKind::Moonlight)
                .map(str::to_string)
        });

        let sunshine = manifest
            .active_version(RuntimeKind::Sunshine)
            .map(str::to_string)
            .or_else(|| {
                locate_sunshine_binary(
                    manifest.active_dir(RuntimeKind::Sunshine).as_deref(),
                    &self.paths.sunshine_dir(),
                    cfg.overrides.sunshine.as_deref(),
                )
                .map(|_| "detected".to_string())
            });

        let easytier = manifest
            .active_version(RuntimeKind::EasyTier)
            .map(str::to_string)
            .or_else(|| {
                locate_easytier_binaries(
                    manifest.active_dir(RuntimeKind::EasyTier).as_deref(),
                    &self.paths.easytier_dir(),
                    cfg.overrides.easytier_core.as_deref(),
                    cfg.overrides.easytier_cli.as_deref(),
                )
                .map(|_| "detected".to_string())
            });

        RuntimeVersions {
            fluxdesk: env!("CARGO_PKG_VERSION").to_string(),
            easytier,
            sunshine,
            moonlight,
        }
    }

    pub fn build_local_capabilities(&self) -> NodeCapabilities {
        build_capabilities_live(
            self.identity.device_id(),
            &self.config,
            &self.sunshine,
            self.runtime_versions(),
        )
    }

    pub async fn start_services(&mut self) -> Result<()> {
        let cfg = self.config.read().unwrap().clone();
        let hostname = self.local_hostname();
        let base_port = self
            .local_sunshine_ports()
            .map(|p| p.base_port)
            .unwrap_or(cfg.host.origin_base_port);
        let manifest =
            RuntimeManifest::load(&self.paths.runtime_manifest_file()).unwrap_or_default();

        if let Some(old_server) = self.control_server.take() {
            old_server.shutdown().await;
        }
        if let Some(old_mux) = self.mux_server.take() {
            old_mux.shutdown().await;
        }
        self.lan = None;

        let mut lan = LanDiscovery::start(self.identity.device_id().to_string())?;
        lan.advertise(
            self.identity.device_id(),
            &hostname,
            OsKind::current(),
            cfg.host.control_port,
            base_port,
            cfg.host.enabled,
        )?;
        self.lan = Some(lan);

        self.reconcile_sunshine(&cfg, &manifest, base_port);
        if cfg.host.enabled {
            if let Some(ports) = SunshinePortSet::from_base(base_port) {
                match MuxServer::start(&self.identity, &hostname, cfg.host.mux_port, ports).await {
                    Ok(srv) => self.mux_server = Some(srv),
                    Err(err) => warn!("v1.5 single-port mux server skipped: {err}"),
                }
            }
        }
        self.start_control_server(&cfg, &hostname).await?;
        self.reconcile_easytier(&cfg, &manifest, &hostname)?;

        info!("FluxDesk services started");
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

    pub async fn ensure_runtime(&self, kind: RuntimeKind) -> Result<String> {
        let cfg = self.config.read().unwrap().updates.clone();
        let mgr = RuntimeManager::new(self.paths.clone())?;
        let release = mgr.fetch_latest_release(kind, &cfg).await?;
        let events_tx = self.events_tx.clone();
        let installed = mgr
            .install_release(&release, &cfg, self.has_active_session(), |prog| {
                let _ = events_tx.send(EngineEvent::DownloadProgress(prog));
            })
            .await?;
        Ok(installed.version)
    }

    pub async fn ensure_runtime_if_needed(&self, kind: RuntimeKind) -> Result<(String, bool)> {
        let cfg = self.config.read().unwrap().updates.clone();
        let mgr = RuntimeManager::new(self.paths.clone())?;
        let events_tx = self.events_tx.clone();
        mgr.ensure_latest_if_needed(kind, &cfg, self.has_active_session(), |prog| {
            let _ = events_tx.send(EngineEvent::DownloadProgress(prog));
        })
        .await
    }

    pub async fn pair_device(&self, device: &DeviceSnapshot) -> Result<()> {
        let cfg = self.config.read().unwrap().clone();
        let moonlight = self.resolve_moonlight(&cfg)?;
        let forward_backend = self
            .easytier
            .as_ref()
            .map(|et| Arc::clone(et) as Arc<Mutex<dyn PortForwardBackend>>);
        pair_with_peer(
            device,
            &cfg,
            self.build_local_capabilities(),
            &moonlight,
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

    /// Detects online port-slot collisions among discovered peers and deterministically
    /// computes a replacement slot if a peer with a smaller `device_id` owns our port.
    pub fn find_conflicting_slot_replacement(&self, devices: &[DeviceSnapshot]) -> Option<u16> {
        let cfg = self.config.read().unwrap();
        let my_slot = self.local_slot();
        let my_base = self.local_sunshine_ports()?.base_port;
        let my_id = self.identity.device_id();

        let mut must_relocate = false;
        let mut occupied_slots = Vec::new();
        for dev in devices {
            let Some(peer_base) = dev.sunshine_base_port else {
                continue;
            };
            if peer_base >= cfg.host.origin_base_port && cfg.host.port_stride > 0 {
                let diff = peer_base - cfg.host.origin_base_port;
                if diff % cfg.host.port_stride == 0 {
                    occupied_slots.push(diff / cfg.host.port_stride);
                }
            }
            if peer_base == my_base && dev.device_id.as_str() < my_id {
                must_relocate = true;
            }
        }

        if !must_relocate {
            return None;
        }
        occupied_slots.push(my_slot);
        pick_non_conflicting_slot(my_slot.wrapping_add(1), &occupied_slots, cfg.host.max_slots)
    }

    pub async fn resolve_slot_conflict_if_needed(
        &mut self,
        devices: &[DeviceSnapshot],
    ) -> Result<Option<u16>> {
        let Some(new_slot) = self.find_conflicting_slot_replacement(devices) else {
            return Ok(None);
        };
        let mut cfg = self.config.read().unwrap().clone();
        cfg.host.preferred_slot = Some(new_slot);
        self.save_config(cfg)?;
        self.start_services().await?;
        let _ = self.events_tx.send(EngineEvent::StatusMessage(format!(
            "检测到端口槽位冲突，已自动切换至 Slot {new_slot}"
        )));
        Ok(Some(new_slot))
    }

    /// Probes Sunshine readiness for up to `timeout` after an upgrade.
    /// Automatically rolls back to the previous runtime version if Sunshine fails to become ready.
    pub async fn verify_sunshine_or_rollback(&mut self, timeout: Duration) -> Result<()> {
        let host_enabled = self.config.read().unwrap().host.enabled;
        if !host_enabled {
            return Ok(());
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let mut ready = false;
        while tokio::time::Instant::now() < deadline {
            let ports = self.sunshine.lock().ok().and_then(|mut g| {
                let adapter = g.as_mut()?;
                if !adapter.is_running() {
                    return None;
                }
                adapter.active_ports()
            });
            let Some(ports) = ports else {
                break;
            };
            let connected = tokio::time::timeout(
                Duration::from_millis(500),
                tokio::net::TcpStream::connect(("127.0.0.1", ports.web_ui_tcp)),
            )
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false);
            if connected {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }

        if ready {
            return Ok(());
        }

        warn!(
            "Sunshine failed post-upgrade health probe within {timeout:?}; attempting automatic rollback"
        );
        let rolled_back =
            RuntimeManager::new(self.paths.clone())?.rollback(RuntimeKind::Sunshine)?;
        if let Some(prev_dir) = rolled_back {
            let _ = self.start_services().await;
            anyhow::bail!(
                "Sunshine 新版本健康检查未就绪，已自动回滚至 {}",
                prev_dir.display()
            );
        }
        anyhow::bail!("Sunshine 启动健康检查未就绪，且无可回滚的旧版本")
    }

    pub async fn connect_device(
        &self,
        device: &DeviceSnapshot,
        target_app: &str,
    ) -> Result<ActiveStreamSession> {
        let cfg = self.config.read().unwrap().clone();
        let preset = cfg
            .device_presets
            .get(&device.device_id)
            .cloned()
            .unwrap_or_else(|| cfg.stream_defaults.clone());
        self.connect_device_with_preset(device, target_app, &preset)
            .await
    }

    pub async fn connect_device_with_preset(
        &self,
        device: &DeviceSnapshot,
        target_app: &str,
        preset: &StreamPreset,
    ) -> Result<ActiveStreamSession> {
        let cfg = self.config.read().unwrap().clone();
        let moonlight = self.resolve_moonlight(&cfg)?;
        let forward_backend = self
            .easytier
            .as_ref()
            .map(|et| Arc::clone(et) as Arc<Mutex<dyn PortForwardBackend>>);
        start_stream_session(
            device,
            target_app,
            &cfg,
            preset,
            self.build_local_capabilities(),
            &moonlight,
            forward_backend,
            Arc::clone(&self.active_sessions),
        )
        .await
    }

    fn resolve_moonlight(&self, cfg: &AppConfig) -> Result<MoonlightAdapter> {
        let manifest =
            RuntimeManifest::load(&self.paths.runtime_manifest_file()).unwrap_or_default();
        let bin = locate_moonlight_binary(
            manifest.active_dir(RuntimeKind::Moonlight).as_deref(),
            &self.paths.moonlight_dir(),
            cfg.overrides.moonlight.as_deref(),
        )
        .context("Moonlight binary not found; install Moonlight runtime first")?;
        Ok(MoonlightAdapter::new(bin))
    }

    fn reconcile_sunshine(&self, cfg: &AppConfig, manifest: &RuntimeManifest, base_port: u16) {
        if let Ok(mut guard) = self.sunshine.lock() {
            if let Some(mut old) = guard.take() {
                old.stop();
            }
        }
        if !cfg.host.enabled {
            return;
        }
        let Some(sunshine_bin) = locate_sunshine_binary(
            manifest.active_dir(RuntimeKind::Sunshine).as_deref(),
            &self.paths.sunshine_dir(),
            cfg.overrides.sunshine.as_deref(),
        ) else {
            warn!("Sunshine binary not installed yet; host mode waiting for runtime download");
            return;
        };
        let mut adapter =
            SunshineAdapter::new(sunshine_bin, self.paths.clone(), self.secrets.clone());
        if let Err(err) = adapter.start(base_port) {
            warn!("failed to start Sunshine: {err}");
        } else if let Ok(mut guard) = self.sunshine.lock() {
            *guard = Some(adapter);
        }
    }

    async fn start_control_server(&mut self, cfg: &AppConfig, hostname: &str) -> Result<()> {
        let pending_pairs = Arc::clone(&self.pending_pairs);
        let events_tx = self.events_tx.clone();
        let transfer_events_tx = self.events_tx.clone();
        let sunshine_arc = Arc::clone(&self.sunshine);
        let secrets_for_pin = self.secrets.clone();
        let sunshine_for_caps = Arc::clone(&self.sunshine);
        let config_for_caps = Arc::clone(&self.config);
        let device_id_for_caps = self.identity.device_id().to_string();
        let versions_snapshot = self.runtime_versions();

        let hooks = Arc::new(ControlServerHooks {
            network_name: cfg.easytier.network_name.clone(),
            network_secret: cfg.easytier.network_secret.clone(),
            transfers_dir: self.paths.transfers_dir.clone(),
            origin_base_port: cfg.host.origin_base_port,
            port_stride: cfg.host.port_stride,
            max_slots: cfg.host.max_slots,
            auto_virtual_display: cfg.host.auto_virtual_display,
            capabilities: Arc::new(move || {
                build_capabilities_live(
                    &device_id_for_caps,
                    &config_for_caps,
                    &sunshine_for_caps,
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
            on_submit_pin: Arc::new(move |pin, client_name| {
                let (tx, rx) = oneshot::channel();
                let sunshine_arc = Arc::clone(&sunshine_arc);
                let secrets_for_pin = secrets_for_pin.clone();
                tokio::spawn(async move {
                    let res = async {
                        let ports = sunshine_arc
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().and_then(|s| s.active_ports()))
                            .ok_or_else(|| anyhow::anyhow!("local Sunshine host is not active"))?;
                        submit_pin_to_port(
                            &secrets_for_pin,
                            ports.web_ui_tcp,
                            &pin,
                            &client_name,
                        )
                        .await
                    }
                    .await;
                    let _ = tx.send(res);
                });
                rx
            }),
            on_transfer_event: Arc::new(move |rec| {
                let _ = transfer_events_tx.send(EngineEvent::TransferUpdated(rec));
            }),
        });

        let server =
            ControlServer::start(&self.identity, hostname, cfg.host.control_port, hooks).await?;
        self.control_server = Some(server);
        Ok(())
    }

    fn reconcile_easytier(
        &mut self,
        cfg: &AppConfig,
        manifest: &RuntimeManifest,
        hostname: &str,
    ) -> Result<()> {
        if let Some(old_et) = self.easytier.take() {
            if let Ok(mut sup) = old_et.lock() {
                sup.stop();
            }
        }
        if !cfg.easytier.is_configured() {
            return Ok(());
        }
        let Some((core_bin, cli_bin)) = locate_easytier_binaries(
            manifest.active_dir(RuntimeKind::EasyTier).as_deref(),
            &self.paths.easytier_dir(),
            cfg.overrides.easytier_core.as_deref(),
            cfg.overrides.easytier_cli.as_deref(),
        ) else {
            warn!("EasyTier binaries not installed yet");
            return Ok(());
        };
        let mut sup = EasyTierSupervisor::new(core_bin, cli_bin, cfg.easytier.rpc_portal_port);
        sup.start(&cfg.easytier, hostname)?;
        self.easytier = Some(Arc::new(Mutex::new(sup)));
        Ok(())
    }

    fn cached_or_probe_moonlight_version(&self, bin: &PathBuf) -> Option<String> {
        if let Ok(guard) = self.cached_moonlight_ver.lock() {
            if let Some((cached_path, ver)) = guard.as_ref() {
                if cached_path == bin {
                    return Some(ver.clone());
                }
            }
        }
        let ver = MoonlightAdapter::new(bin.clone()).version()?;
        if let Ok(mut guard) = self.cached_moonlight_ver.lock() {
            *guard = Some((bin.clone(), ver.clone()));
        }
        Some(ver)
    }
}

fn build_capabilities_live(
    device_id: &str,
    config: &Arc<RwLock<AppConfig>>,
    sunshine: &Arc<Mutex<Option<SunshineAdapter>>>,
    versions: RuntimeVersions,
) -> NodeCapabilities {
    let cfg = config.read().unwrap().clone();
    let slot = cfg
        .host
        .preferred_slot
        .unwrap_or_else(|| default_slot_for_device(device_id, cfg.host.max_slots));
    let base_port =
        SunshinePortSet::from_slot(cfg.host.origin_base_port, cfg.host.port_stride, slot)
            .map(|p| p.base_port)
            .unwrap_or(cfg.host.origin_base_port);
    let hostname = cfg
        .device_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(machine_hostname);
    let sunshine_running = sunshine
        .lock()
        .ok()
        .and_then(|mut g| g.as_mut().map(|s| s.is_running()))
        .unwrap_or(false);

    NodeCapabilities {
        device_id: device_id.to_string(),
        hostname,
        os: OsKind::current(),
        arch: std::env::consts::ARCH.to_string(),
        control_port: cfg.host.control_port,
        mux_port: cfg.host.mux_port,
        port_slot: slot,
        sunshine_base_port: base_port,
        host_enabled: cfg.host.enabled,
        sunshine_running,
        virtual_display_supported: DisplayManager::supports_virtual_display(),
        displays: DisplayManager::list_displays().unwrap_or_default(),
        apps: vec!["Desktop".to_string()],
        lan_addrs: local_ipv4_addresses(),
        versions,
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use fluxdesk_platform::FluxDeskPaths;

    use super::*;
    use crate::runtime::manifest::InstalledRuntime;
    use crate::transport::RouteKind;

    fn temp_paths(tag: &str) -> FluxDeskPaths {
        let root = std::env::temp_dir().join(format!("fluxdesk-svc-{tag}-{}", uuid::Uuid::new_v4()));
        FluxDeskPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            runtime_dir: root.join("data/runtime"),
            sunshine_config_dir: root.join("config/sunshine"),
            transfers_dir: root.join("data/transfers"),
            logs_dir: root.join("data/logs"),
        }
    }

    #[test]
    fn slot_conflict_detection_uses_deterministic_device_id_tiebreak() {
        let paths = temp_paths("slot");
        let engine = FluxDeskEngine::init(paths.clone()).unwrap();
        let my_base = engine.local_sunshine_ports().unwrap().base_port;
        let my_slot = engine.local_slot();

        // Peer with smaller device_id sharing our base port -> we must relocate.
        let smaller_peer = DeviceSnapshot {
            device_id: "0000000000000000".to_string(),
            hostname: "peer-a".to_string(),
            os: Some(OsKind::Windows),
            route: RouteKind::LanDirect,
            lan_ipv4: Some("192.168.1.10".to_string()),
            virtual_ipv4: None,
            lat_ms: None,
            loss_rate: None,
            control_port: 39800,
            sunshine_base_port: Some(my_base),
            host_enabled: true,
        };
        let next = engine
            .find_conflicting_slot_replacement(&[smaller_peer])
            .expect("should pick replacement slot");
        assert_ne!(next, my_slot);

        // Peer with larger device_id sharing our base port -> peer relocates, we stay.
        let larger_peer = DeviceSnapshot {
            device_id: "ffffffffffffffff".to_string(),
            hostname: "peer-b".to_string(),
            os: Some(OsKind::Windows),
            route: RouteKind::LanDirect,
            lan_ipv4: Some("192.168.1.11".to_string()),
            virtual_ipv4: None,
            lat_ms: None,
            loss_rate: None,
            control_port: 39800,
            sunshine_base_port: Some(my_base),
            host_enabled: true,
        };
        assert!(engine.find_conflicting_slot_replacement(&[larger_peer]).is_none());

        let _ = std::fs::remove_dir_all(paths.config_dir.parent().unwrap());
    }

    #[tokio::test]
    async fn sunshine_health_probe_failure_triggers_automatic_rollback() {
        let paths = temp_paths("rollback");
        let mut engine = FluxDeskEngine::init(paths.clone()).unwrap();
        let v1_dir = paths.sunshine_dir().join("v1");
        let v2_dir = paths.sunshine_dir().join("v2");
        std::fs::create_dir_all(&v1_dir).unwrap();
        std::fs::create_dir_all(&v2_dir).unwrap();

        let mut manifest = RuntimeManifest::default();
        manifest.runtimes.insert(
            RuntimeKind::Sunshine.dir_name().to_string(),
            InstalledRuntime {
                version: "v2".to_string(),
                install_dir: v2_dir.clone(),
                previous_dir: Some(v1_dir.clone()),
                sha256: None,
                updated_at: Utc::now(),
            },
        );
        manifest.save(&paths.runtime_manifest_file()).unwrap();

        // With no live Sunshine process, probe fails immediately and rolls back to v1_dir.
        let err = engine
            .verify_sunshine_or_rollback(Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("自动回滚"));

        let after = RuntimeManifest::load(&paths.runtime_manifest_file()).unwrap();
        assert_eq!(after.active_dir(RuntimeKind::Sunshine), Some(v1_dir));

        let _ = std::fs::remove_dir_all(paths.config_dir.parent().unwrap());
    }
}
