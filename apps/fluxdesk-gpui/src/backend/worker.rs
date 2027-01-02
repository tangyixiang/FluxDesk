use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fluxdesk_core::{
    ActiveStreamSession, DeviceSnapshot, EasyTierSlot, EngineEvent, FluxDeskEngine, RouteKind,
    StreamExitReason, StreamPhase, StreamUiState, TransferRecord, TransportMode,
    stop_easytier_slot,
};
use fluxdesk_platform::{
    FluxDeskPaths, LOG_NETWORK, LOG_SESSION, LOG_SYSTEM, LOG_TRANSFER, current_log_dir,
    is_autostart_enabled, open_file, open_permission_pane, refresh_permissions_cache,
    reveal_in_file_manager, set_autostart_enabled,
};
#[cfg(target_os = "windows")]
use fluxdesk_platform::ManagedChild;
#[cfg(target_os = "windows")]
use fluxdesk_service::{
    HostWorkerIpcRequest, HostWorkerState, query_system_service_status,
    send_host_worker_ipc_request, start_system_service, stop_system_service,
};
use tokio::sync::{Notify, RwLock, mpsc, watch};
use tracing::{debug, error, info, warn};

use crate::backend::types::{
    AccessPasswordPrompt, ActiveStreamSummary, BackendCommand, PendingAuthAction, UiSnapshot,
};
use crate::stream::{ActiveStreamMeta, StreamBridge};

const MAX_AUTO_RECONNECT_ATTEMPTS: u8 = 3;
const RECONNECT_BACKOFF_SECS: [u64; 3] = [1, 2, 3];
const STREAM_POLL_INTERVAL: Duration = Duration::from_millis(200);
const DISCOVERY_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const LAN_VERIFY_EVERY_N_TICKS: u32 = 4;

struct ReconnectState {
    device: DeviceSnapshot,
    audio_muted: bool,
    clipboard_enabled: bool,
    game_mode: bool,
    cancel: Arc<AtomicBool>,
    retry_now: Arc<Notify>,
    in_progress: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct BackendHandle {
    pub snapshot: Arc<Mutex<UiSnapshot>>,
    pub tx: mpsc::UnboundedSender<BackendCommand>,
    pub stream_bridges: Arc<Mutex<HashMap<String, Arc<StreamBridge>>>>,
    easytier_slot: EasyTierSlot,
    shutdown_state: Arc<(AtomicBool, watch::Sender<bool>)>,
}

impl BackendHandle {
    pub fn spawn() -> anyhow::Result<Self> {
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<()>>(1);
        let (tx, mut rx) = mpsc::unbounded_channel::<BackendCommand>();
        let stream_bridges: Arc<Mutex<HashMap<String, Arc<StreamBridge>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stream_bridges_bg = Arc::clone(&stream_bridges);
        let snapshot_holder: Arc<Mutex<Option<Arc<Mutex<UiSnapshot>>>>> =
            Arc::new(Mutex::new(None));
        let snapshot_holder_bg = Arc::clone(&snapshot_holder);
        let easytier_holder: Arc<Mutex<Option<EasyTierSlot>>> = Arc::new(Mutex::new(None));
        let easytier_holder_bg = Arc::clone(&easytier_holder);

        std::thread::Builder::new()
            .name("fluxdesk-backend".to_string())
            .spawn(move || {
                // Initialize FluxDeskEngine and hardware capability probes off the GPUI UI thread
                // so Windows OleInitialize (STA) on the UI thread is never poisoned by COM MTA calls.
                #[cfg(target_os = "windows")]
                let mut _portable_worker = ensure_windows_host_worker_daemon();

                let init_res = (|| -> anyhow::Result<(FluxDeskEngine, Arc<Mutex<UiSnapshot>>)> {
                    let paths = FluxDeskPaths::discover()?;
                    let engine = FluxDeskEngine::init(paths)?;
                    if let Ok(mut slot) = easytier_holder_bg.lock() {
                        *slot = Some(engine.easytier_slot());
                    }
                    let initial_service_status = {
                        #[cfg(target_os = "windows")]
                        {
                            if query_system_service_status() == "running" {
                                "running".to_string()
                            } else {
                                "user_mode".to_string()
                            }
                        }
                        #[cfg(not(target_os = "windows"))]
                        {
                            String::new()
                        }
                    };
                    let initial = UiSnapshot {
                        revision: 1,
                        capabilities: engine.build_local_capabilities_fast(),
                        permissions: engine.permissions_cached(),
                        config: engine.config.read().unwrap().clone(),
                        devices: Vec::new(),
                        easytier_peers: Vec::new(),
                        easytier_running: false,
                        transfers: Vec::new(),
                        status_message: None,
                        last_error: None,
                        active_streams: Vec::new(),
                        connecting_device_ids: Vec::new(),
                        incoming_host_session: None,
                        access_password_prompt: None,
                        autostart_enabled: is_autostart_enabled(),
                        system_service_status: initial_service_status,
                    };
                    let snap = Arc::new(Mutex::new(initial));
                    if let Ok(mut g) = snapshot_holder_bg.lock() {
                        *g = Some(Arc::clone(&snap));
                    }
                    let _ = init_tx.send(Ok(()));
                    Ok((engine, snap))
                })();

                let (engine, snapshot_bg) = match init_res {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };

                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("failed to create tokio runtime");

                rt.block_on(async move {
                    let mut events = engine.subscribe();
                    let engine = Arc::new(RwLock::new(engine));

                    let snap_events = Arc::clone(&snapshot_bg);
                    tokio::spawn(async move {
                        loop {
                            match events.recv().await {
                                Ok(evt) => apply_engine_event(&snap_events, evt),
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    });

                    {
                        let mut eng = engine.write().await;
                        #[cfg(target_os = "windows")]
                        let start_res = eng.start_client_only().await;
                        #[cfg(not(target_os = "windows"))]
                        let start_res = eng.start_services().await;
                        if let Err(err) = start_res {
                            warn!(target: LOG_SYSTEM, "initial service startup warning: {err:#}");
                            set_error(&snapshot_bg, format!("{err:#}"));
                        }
                    }

                    refresh_snapshot(&engine, &snapshot_bg).await;
                    spawn_permission_refresh(Arc::clone(&snapshot_bg), Duration::ZERO);

                    {
                        let eng_warm = Arc::clone(&engine);
                        let snap_warm = Arc::clone(&snapshot_bg);
                        tokio::spawn(async move {
                            let _ = tokio::task::spawn_blocking(|| {
                                fluxdesk_core::load_or_probe_capabilities(None);
                            })
                            .await;
                            refresh_snapshot(&eng_warm, &snap_warm).await;
                        });
                    }

                    let active_streams: Arc<Mutex<HashMap<String, ActiveStreamSession>>> =
                        Arc::new(Mutex::new(HashMap::new()));
                    let reconnecting_sessions: Arc<Mutex<HashMap<String, ReconnectState>>> =
                        Arc::new(Mutex::new(HashMap::new()));
                    let promoting_sessions: Arc<Mutex<HashSet<String>>> =
                        Arc::new(Mutex::new(HashSet::new()));
                    let refreshing = Arc::new(AtomicBool::new(false));
                    let connecting_devices: Arc<Mutex<HashSet<String>>> =
                        Arc::new(Mutex::new(HashSet::new()));
                    let mut stream_tick = tokio::time::interval(STREAM_POLL_INTERVAL);
                    stream_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    let mut discovery_tick = tokio::time::interval(DISCOVERY_POLL_INTERVAL);
                    discovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    let mut discovery_tick_count: u32 = 0;

                    loop {
                        tokio::select! {
                            _ = stream_tick.tick() => {
                                poll_active_streams(
                                    &engine,
                                    &active_streams,
                                    &snapshot_bg,
                                    &stream_bridges_bg,
                                    &reconnecting_sessions,
                                );
                            }
                            _ = discovery_tick.tick() => {
                                discovery_tick_count = discovery_tick_count.wrapping_add(1);
                                let verify_lan = discovery_tick_count % LAN_VERIFY_EVERY_N_TICKS == 0;
                                if !refreshing.swap(true, Ordering::AcqRel) {
                                    let eng_poll = Arc::clone(&engine);
                                    let snap_poll = Arc::clone(&snapshot_bg);
                                    let active_poll = Arc::clone(&active_streams);
                                    let bridges_poll = Arc::clone(&stream_bridges_bg);
                                    let promo_poll = Arc::clone(&promoting_sessions);
                                    let flag_poll = Arc::clone(&refreshing);
                                    tokio::spawn(async move {
                                        if verify_lan {
                                            eng_poll.read().await.verify_lan_peers();
                                        }
                                        #[cfg(target_os = "macos")]
                                        {
                                            let needs_perm_probe = snap_poll
                                                .lock()
                                                .map(|s| {
                                                    s.config.host.enabled
                                                        && s.permissions.any_missing()
                                                })
                                                .unwrap_or(false);
                                            if needs_perm_probe {
                                                let _ = tokio::task::spawn_blocking(
                                                    refresh_permissions_cache,
                                                )
                                                .await;
                                            }
                                        }
                                        refresh_snapshot(&eng_poll, &snap_poll).await;
                                        reconcile_active_stream_routes(
                                            &eng_poll,
                                            &active_poll,
                                            &snap_poll,
                                            &bridges_poll,
                                            &promo_poll,
                                        );
                                        flag_poll.store(false, Ordering::Release);
                                    });
                                }
                            }
                            Some(cmd) = rx.recv() => {
                                if let BackendCommand::Shutdown(done_tx) = cmd {
                                    if let Ok(mut rec_map) = reconnecting_sessions.lock() {
                                        for (_, state) in rec_map.drain() {
                                            state.cancel.store(true, Ordering::Release);
                                            state.retry_now.notify_waiters();
                                        }
                                    }
                                    if let Ok(mut map) = stream_bridges_bg.lock() {
                                        for (_, bridge) in map.drain() {
                                            bridge.set_active_meta(None);
                                        }
                                    }
                                    let sessions: Vec<ActiveStreamSession> = active_streams
                                        .lock()
                                        .ok()
                                        .map(|mut g| g.drain().map(|(_, s)| s).collect())
                                        .unwrap_or_default();
                                    for mut session in sessions {
                                        session.close().await;
                                    }
                                    if let Ok(mut eng) = engine.try_write() {
                                        eng.shutdown().await;
                                    } else {
                                        let slot = engine.read().await.easytier_slot();
                                        stop_easytier_slot(&slot);
                                    }
                                    #[cfg(target_os = "windows")]
                                    {
                                        if let Some(mut worker) = _portable_worker.take() {
                                            let _ = tokio::task::spawn_blocking(move || {
                                                if send_host_worker_ipc_request(
                                                    &HostWorkerIpcRequest::Shutdown,
                                                )
                                                .is_err()
                                                {
                                                    let _ = send_host_worker_ipc_request(
                                                        &HostWorkerIpcRequest::DisconnectIncomingHost,
                                                    );
                                                }
                                                let _ = worker.wait_with_timeout(
                                                    Duration::from_millis(1_200),
                                                );
                                                worker.stop();
                                            })
                                            .await;
                                        } else {
                                            let _ = tokio::task::spawn_blocking(|| {
                                                let svc = query_system_service_status();
                                                if svc == "running"
                                                    || svc == "starting"
                                                    || svc == "stopping"
                                                {
                                                    if let Err(err) = stop_system_service() {
                                                        warn!(
                                                            target: LOG_SYSTEM,
                                                            "failed to stop FluxDeskService on quit: {err:#}"
                                                        );
                                                        let _ = send_host_worker_ipc_request(
                                                            &HostWorkerIpcRequest::Shutdown,
                                                        );
                                                    }
                                                } else if send_host_worker_ipc_request(
                                                    &HostWorkerIpcRequest::Ping,
                                                )
                                                .map(|r| r.ok)
                                                .unwrap_or(false)
                                                {
                                                    let _ = send_host_worker_ipc_request(
                                                        &HostWorkerIpcRequest::Shutdown,
                                                    );
                                                }
                                            })
                                            .await;
                                        }
                                    }
                                    let _ = done_tx.send(());
                                    break;
                                }
                                dispatch_command(
                                    cmd,
                                    &engine,
                                    &snapshot_bg,
                                    &active_streams,
                                    &stream_bridges_bg,
                                    &reconnecting_sessions,
                                    &connecting_devices,
                                ).await;
                            }
                        }
                    }
                });
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => anyhow::bail!("fluxdesk-backend initialization thread exited unexpectedly"),
        }
        let snapshot = snapshot_holder
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing backend initial snapshot"))?;
        let easytier_slot = easytier_holder
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing backend easytier slot"))?;

        let (shutdown_done_tx, _) = watch::channel(false);

        Ok(Self {
            snapshot,
            tx,
            stream_bridges,
            easytier_slot,
            shutdown_state: Arc::new((AtomicBool::new(false), shutdown_done_tx)),
        })
    }

    pub fn list_active_stream_metas(&self) -> Vec<(String, ActiveStreamMeta, Arc<StreamBridge>)> {
        let Ok(guard) = self.stream_bridges.lock() else {
            return Vec::new();
        };
        guard
            .iter()
            .filter_map(|(sid, bridge)| {
                bridge
                    .active_meta()
                    .map(|meta| (sid.clone(), meta, Arc::clone(bridge)))
            })
            .collect()
    }

    pub async fn shutdown(&self) {
        if self.shutdown_state.0.swap(true, Ordering::AcqRel) {
            let mut rx = self.shutdown_state.1.subscribe();
            if !*rx.borrow() {
                let _ = rx.changed().await;
            }
            return;
        }

        let (cmd_tx, cmd_rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(BackendCommand::Shutdown(cmd_tx));

        let slot = Arc::clone(&self.easytier_slot);
        let (et_tx, et_rx) = tokio::sync::oneshot::channel();
        if std::thread::Builder::new()
            .name("fluxdesk-shutdown".to_string())
            .spawn(move || {
                stop_easytier_slot(&slot);
                let _ = et_tx.send(());
            })
            .is_ok()
        {
            let _ = et_rx.await;
        }
        let _ = cmd_rx.await;
        let _ = self.shutdown_state.1.send(true);
    }

    pub fn send(&self, cmd: BackendCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn current_revision(&self) -> u64 {
        self.snapshot.lock().map(|s| s.revision).unwrap_or(0)
    }

    pub fn read_snapshot(&self) -> UiSnapshot {
        self.snapshot.lock().unwrap().clone()
    }
}

async fn dispatch_command(
    cmd: BackendCommand,
    engine: &Arc<RwLock<FluxDeskEngine>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    active_streams: &Arc<Mutex<HashMap<String, ActiveStreamSession>>>,
    stream_bridges: &Arc<Mutex<HashMap<String, Arc<StreamBridge>>>>,
    reconnecting_sessions: &Arc<Mutex<HashMap<String, ReconnectState>>>,
    connecting_devices: &Arc<Mutex<HashSet<String>>>,
) {
    match cmd {
        BackendCommand::Refresh => {
            engine.read().await.refresh_lan_discovery();
            spawn_permission_refresh(Arc::clone(snapshot), Duration::ZERO);
            refresh_snapshot(engine, snapshot).await;
            let eng_follow = Arc::clone(engine);
            let snap_follow = Arc::clone(snapshot);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1300)).await;
                refresh_snapshot(&eng_follow, &snap_follow).await;
            });
        }
        BackendCommand::DismissError => {
            if let Ok(mut s) = snapshot.lock() {
                if s.last_error.take().is_some() {
                    s.revision = s.revision.wrapping_add(1);
                }
            }
        }
        BackendCommand::ReportError(msg) => {
            set_error(snapshot, msg);
        }
        BackendCommand::SaveConfig(new_cfg) => {
            #[cfg(target_os = "windows")]
            {
                let res = tokio::task::spawn_blocking(move || {
                    send_host_worker_ipc_request(&HostWorkerIpcRequest::SaveConfig {
                        config: new_cfg,
                    })
                })
                .await;
                match res {
                    Ok(Ok(resp)) => {
                        if let Some(state) = resp.state {
                            apply_windows_worker_state(engine, snapshot, state).await;
                        }
                        if resp.ok {
                            set_status(snapshot, resp.message);
                        } else {
                            set_error(snapshot, resp.message);
                        }
                    }
                    Ok(Err(e)) => set_error(snapshot, format!("保存配置失败: {e}")),
                    Err(e) => set_error(snapshot, format!("保存配置失败: {e}")),
                }
                refresh_snapshot(engine, snapshot).await;
            }
            #[cfg(not(target_os = "windows"))]
            {
                let mut eng = engine.write().await;
                let needs_service_reload = {
                    let prev = eng.config.read().unwrap();
                    prev.device_name != new_cfg.device_name
                        || prev.easytier != new_cfg.easytier
                        || prev.host != new_cfg.host
                        || prev.overrides != new_cfg.overrides
                };
                let needs_easytier_start = !needs_service_reload
                    && new_cfg.easytier.should_auto_connect()
                    && !eng.easytier_running();
                match eng.save_config(new_cfg) {
                    Ok(()) if needs_service_reload => match eng.start_services().await {
                        Ok(()) => set_status(snapshot, "配置已保存并生效"),
                        Err(e) => set_error(snapshot, format!("服务重载失败: {e}")),
                    },
                    Ok(()) if needs_easytier_start => match eng.reconnect_easytier() {
                        Ok(()) => set_status(snapshot, "EasyTier 已启动"),
                        Err(e) => set_error(snapshot, format!("EasyTier 启动失败: {e}")),
                    },
                    Ok(()) => set_status(snapshot, "配置已保存"),
                    Err(e) => set_error(snapshot, format!("保存配置失败: {e}")),
                }
                drop(eng);
                refresh_snapshot(engine, snapshot).await;
            }
        }
        BackendCommand::DisconnectEasyTier => {
            #[cfg(target_os = "windows")]
            {
                let res = tokio::task::spawn_blocking(|| {
                    send_host_worker_ipc_request(&HostWorkerIpcRequest::DisconnectEasyTier)
                })
                .await;
                if let Ok(Ok(resp)) = res {
                    if let Some(state) = resp.state {
                        apply_windows_worker_state(engine, snapshot, state).await;
                    }
                    set_status(snapshot, resp.message);
                }
                refresh_snapshot(engine, snapshot).await;
            }
            #[cfg(not(target_os = "windows"))]
            {
                let mut eng = engine.write().await;
                match eng.disable_easytier() {
                    Ok(()) => set_status(snapshot, "已断开 EasyTier 隧道"),
                    Err(e) => set_error(snapshot, format!("断开 EasyTier 失败: {e}")),
                }
                drop(eng);
                refresh_snapshot(engine, snapshot).await;
            }
        }
        BackendCommand::ToggleHost(enabled) => {
            #[cfg(target_os = "windows")]
            {
                let res = tokio::task::spawn_blocking(move || {
                    send_host_worker_ipc_request(&HostWorkerIpcRequest::ToggleHost { enabled })
                })
                .await;
                match res {
                    Ok(Ok(resp)) => {
                        if let Some(state) = resp.state {
                            apply_windows_worker_state(engine, snapshot, state).await;
                        }
                        if resp.ok {
                            set_status(snapshot, resp.message);
                        } else {
                            set_error(snapshot, resp.message);
                        }
                    }
                    Ok(Err(e)) => set_error(snapshot, format!("切换被控服务失败: {e}")),
                    Err(e) => set_error(snapshot, format!("切换被控服务失败: {e}")),
                }
                refresh_snapshot(engine, snapshot).await;
            }
            #[cfg(not(target_os = "windows"))]
            {
                let mut eng = engine.write().await;
                let mut cfg = eng.config.read().unwrap().clone();
                cfg.host.enabled = enabled;
                match eng.save_config(cfg) {
                    Ok(()) => match eng.start_services().await {
                        Ok(()) => set_status(
                            snapshot,
                            if enabled {
                                "已开启本机被控服务"
                            } else {
                                "已关闭本机被控服务"
                            },
                        ),
                        Err(e) => set_error(snapshot, format!("切换被控服务失败: {e}")),
                    },
                    Err(e) => set_error(snapshot, e.to_string()),
                }
                drop(eng);
                refresh_snapshot(engine, snapshot).await;
            }
        }
        BackendCommand::ConnectDevice { device, preset } => {
            if !device.is_remoteable() {
                set_error(
                    snapshot,
                    format!("{} 当前不支持被远程控制", device.hostname),
                );
                return;
            }
            // Skip duplicate connection attempts for the same device; allow connecting to other devices concurrently.
            let already_active = active_streams
                .lock()
                .ok()
                .map(|g| g.values().any(|s| s.device_id == device.device_id))
                .unwrap_or(false);
            if already_active {
                debug!(
                    target: LOG_SESSION,
                    "device {} already has an active remote session",
                    device.hostname
                );
                return;
            }
            let existing_reconnect_sid = reconnecting_sessions.lock().ok().and_then(|map| {
                map.iter()
                    .find(|(_, st)| st.device.device_id == device.device_id)
                    .map(|(sid, _)| sid.clone())
            });
            if let Some(sid) = existing_reconnect_sid {
                trigger_manual_reconnect(
                    sid,
                    engine,
                    snapshot,
                    active_streams,
                    stream_bridges,
                    reconnecting_sessions,
                );
                return;
            }
            let inserted = connecting_devices
                .lock()
                .ok()
                .map(|mut set| set.insert(device.device_id.clone()))
                .unwrap_or(false);
            if !inserted {
                debug!(
                    target: LOG_SESSION,
                    "ignoring duplicate ConnectDevice for {} while connection is in flight",
                    device.hostname
                );
                return;
            }
            if let Ok(mut s) = snapshot.lock() {
                if !s.connecting_device_ids.contains(&device.device_id) {
                    s.connecting_device_ids.push(device.device_id.clone());
                }
                s.last_error = None;
                s.status_message = Some(format!("正在协商并连接 {}...", device.hostname));
                s.revision = s.revision.wrapping_add(1);
            }
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            let streams_map = Arc::clone(active_streams);
            let bridges_map = Arc::clone(stream_bridges);
            let in_flight_set = Arc::clone(connecting_devices);
            tokio::spawn(async move {
                struct ConnectingReset {
                    device_id: String,
                    set: Arc<Mutex<HashSet<String>>>,
                    snap: Arc<Mutex<UiSnapshot>>,
                }
                impl Drop for ConnectingReset {
                    fn drop(&mut self) {
                        if let Ok(mut g) = self.set.lock() {
                            g.remove(&self.device_id);
                        }
                        if let Ok(mut s) = self.snap.lock() {
                            let before = s.connecting_device_ids.len();
                            s.connecting_device_ids.retain(|id| id != &self.device_id);
                            if s.connecting_device_ids.len() != before {
                                s.revision = s.revision.wrapping_add(1);
                            }
                        }
                    }
                }
                let _reset_guard = ConnectingReset {
                    device_id: device.device_id.clone(),
                    set: in_flight_set,
                    snap: Arc::clone(&snap),
                };

                let bridge = Arc::new(StreamBridge::new());
                let name = device.hostname.clone();
                let bridge_frame = Arc::clone(&bridge);
                let frame_sink: fluxdesk_core::DecodedFrameSink =
                    Arc::new(move |frame| bridge_frame.emit_frame(&frame));
                let bridge_cursor = Arc::clone(&bridge);
                let cursor_sink: fluxdesk_core::CursorShapeSink = Arc::new(move |shape| {
                    bridge_cursor.emit_cursor(shape);
                });
                let res = {
                    let eng = eng_arc.read().await;
                    let effective_preset = preset.clone().unwrap_or_else(|| {
                        let cfg = eng.config.read().unwrap();
                        cfg.device_presets
                            .get(&device.device_id)
                            .cloned()
                            .unwrap_or_else(|| cfg.stream_defaults.clone())
                    });
                    let game_mode = !effective_preset.swap_cmd_ctrl;
                    let scale_mode = effective_preset.scale_mode;
                    // 临时关闭文字锐利增强，强制默认关闭，避免旧配置残留开启
                    // let sharpen = effective_preset.sharpen;
                    let srgb_color_space = effective_preset.srgb_color_space;
                    let r = match preset {
                        Some(ref p) => {
                            eng.connect_device_with_preset(&device, p, frame_sink, cursor_sink)
                                .await
                        }
                        None => eng.connect_device(&device, frame_sink, cursor_sink).await,
                    };
                    // r.map(|s| (s, game_mode, scale_mode, sharpen, srgb_color_space))
                    r.map(|s| (s, game_mode, scale_mode, srgb_color_space))
                };
                match res {
                    // Ok((session, game_mode, scale_mode, sharpen, srgb_color_space)) => {
                    Ok((session, game_mode, scale_mode, srgb_color_space)) => {
                        let codec = session.negotiated.codec;
                        let w = session.negotiated.encode_width;
                        let h = session.negotiated.encode_height;
                        let fps = session.negotiated.fps;
                        let session_id = session.session_id.clone();
                        let route_label = route_kind_label(session.endpoint.route);
                        bridge.set_active_meta(Some(ActiveStreamMeta {
                            session_id: session_id.clone(),
                            device: device.clone(),
                            negotiated: session.negotiated.clone(),
                            remote_os: session.remote_os,
                            remote_displays: session.remote_displays.clone(),
                            remote_virtual_display_supported: session
                                .remote_virtual_display_supported,
                            remote_privacy_supported: session.remote_privacy_supported,
                            remote_display_match_supported: session.remote_display_match_supported,
                            supports_yuv444: session.supports_yuv444,
                            supports_hw_yuv444: session.supports_hw_yuv444,
                            game_mode,
                            scale_mode,
                            // 临时关闭文字锐利增强选项
                            // sharpen,
                            srgb_color_space,
                            route_label: route_label.clone(),
                            input_tx: session.input_tx.clone(),
                            ctrl_cmd_tx: session.ctrl_cmd_tx.clone(),
                            hud_stats: Arc::clone(&session.hud_stats),
                            ui_state: session.ui_state.clone(),
                            audio_muted: Arc::clone(&session.audio_muted),
                            clipboard_enabled: Arc::clone(&session.clipboard_enabled),
                        }));
                        if let Ok(mut map) = bridges_map.lock() {
                            map.insert(session_id.clone(), bridge);
                        }
                        if let Ok(mut g) = streams_map.lock() {
                            g.insert(session_id.clone(), session);
                        }
                        info!(
                            target: LOG_SESSION,
                            "remote session established: host={} session_id={} {:?} {}x{}@{} route={}",
                            name, session_id, codec, w, h, fps, route_label
                        );
                        if let Ok(mut s) = snap.lock() {
                            s.active_streams.retain(|a| a.session_id != session_id);
                            s.active_streams.push(ActiveStreamSummary {
                                session_id,
                                device_id: device.device_id.clone(),
                                hostname: name.clone(),
                                route_label,
                            });
                            s.last_error = None;
                            s.status_message = Some(format!(
                                "已建立会话 {name} ({codec:?} {w}x{h}@{fps})"
                            ));
                            s.revision = s.revision.wrapping_add(1);
                        }
                    }
                    Err(e) => {
                        if let Some(prompt_msg) = extract_auth_password_prompt(&e) {
                            let eng = eng_arc.read().await;
                            eng.clear_peer_access_password(&device.device_id);
                            open_access_password_prompt(
                                &snap,
                                device,
                                prompt_msg,
                                PendingAuthAction::Connect { preset },
                            );
                        } else {
                            error!(target: LOG_SESSION, "connect failed for {name}: {e:#}");
                            set_error(&snap, format!("连接 {name} 失败: {e:#}"));
                        }
                    }
                }
            });
        }
        BackendCommand::DisconnectStream { session_id } => {
            if let Ok(mut rec_map) = reconnecting_sessions.lock() {
                if let Some(st) = rec_map.remove(&session_id) {
                    st.cancel.store(true, Ordering::Release);
                    st.retry_now.notify_waiters();
                }
            }
            let prev = active_streams
                .lock()
                .ok()
                .and_then(|mut g| g.remove(&session_id));
            if let Ok(mut map) = stream_bridges.lock() {
                if let Some(bridge) = map.remove(&session_id) {
                    bridge.set_active_meta(None);
                }
            }
            let host_name = prev.as_ref().map(|s| s.device_name.clone());
            if let Ok(mut s) = snapshot.lock() {
                s.active_streams.retain(|a| a.session_id != session_id);
                s.status_message = Some(match host_name {
                    Some(n) => format!("已断开与 {n} 的远程会话"),
                    None => "已断开远程串流会话".to_string(),
                });
                s.revision = s.revision.wrapping_add(1);
            }
            if let Some(mut session) = prev {
                info!(
                    target: LOG_SESSION,
                    "disconnecting remote session: host={} session_id={}",
                    session.device_name, session_id
                );
                tokio::spawn(async move {
                    session.close().await;
                });
            }
        }
        BackendCommand::ReconnectStream { session_id } => {
            trigger_manual_reconnect(
                session_id,
                engine,
                snapshot,
                active_streams,
                stream_bridges,
                reconnecting_sessions,
            );
        }
        BackendCommand::DisconnectIncomingHost => {
            #[cfg(target_os = "windows")]
            {
                let res = tokio::task::spawn_blocking(|| {
                    send_host_worker_ipc_request(&HostWorkerIpcRequest::DisconnectIncomingHost)
                })
                .await;
                if let Ok(Ok(resp)) = res {
                    if let Some(state) = resp.state {
                        apply_windows_worker_state(engine, snapshot, state).await;
                    }
                    set_status(snapshot, resp.message);
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let eng = engine.read().await;
                if eng.disconnect_active_host_session() {
                    set_status(snapshot, "已断开当前远端控制");
                }
            }
        }
        BackendCommand::SendFile { device, path } => {
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            tokio::spawn(async move {
                let name = device.hostname.clone();
                set_status(&snap, format!("正在向 {name} 发送文件..."));
                let res = {
                    let eng = eng_arc.read().await;
                    eng.send_file(&device, &path).await
                };
                match res {
                    Ok(rec) => {
                        info!(
                            target: LOG_TRANSFER,
                            "file sent to {name}: {} ({} bytes)",
                            rec.file_name, rec.total_bytes
                        );
                        set_status(
                            &snap,
                            format!("{} 已发送至 {name} (SHA256 已校验)", rec.file_name),
                        );
                    }
                    Err(e) => {
                        if let Some(prompt_msg) = extract_auth_password_prompt(&e) {
                            let eng = eng_arc.read().await;
                            eng.clear_peer_access_password(&device.device_id);
                            open_access_password_prompt(
                                &snap,
                                device,
                                prompt_msg,
                                PendingAuthAction::SendFile { path },
                            );
                        } else {
                            set_error(&snap, format!("发送文件失败: {e}"));
                        }
                    }
                }
            });
        }
        BackendCommand::OpenTransferFile(path) => {
            let snap_err = Arc::clone(snapshot);
            let res = tokio::task::spawn_blocking(move || open_file(&path)).await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => set_error(&snap_err, format!("打开文件失败: {e}")),
                Err(e) => set_error(&snap_err, format!("打开文件失败: {e}")),
            }
        }
        BackendCommand::RevealTransferFile(path) => {
            let snap_err = Arc::clone(snapshot);
            let res = tokio::task::spawn_blocking(move || reveal_in_file_manager(&path)).await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => set_error(&snap_err, format!("打开文件位置失败: {e}")),
                Err(e) => set_error(&snap_err, format!("打开文件位置失败: {e}")),
            }
        }
        BackendCommand::OpenPermission(kind) => {
            let snap_err = Arc::clone(snapshot);
            let kind_bg = kind.clone();
            let res = tokio::task::spawn_blocking(move || open_permission_pane(&kind_bg)).await;
            match res {
                Ok(Ok(())) => {
                    set_status(snapshot, "已发起系统设置检查");
                    let delay = if kind == "firewall" {
                        Duration::from_millis(2500)
                    } else {
                        Duration::from_millis(1000)
                    };
                    spawn_permission_refresh(Arc::clone(snapshot), delay);
                }
                Ok(Err(e)) => set_error(&snap_err, format!("打开系统设置失败: {e}")),
                Err(e) => set_error(&snap_err, format!("打开系统设置失败: {e}")),
            }
        }
        BackendCommand::OpenLogsDir => {
            let snap_err = Arc::clone(snapshot);
            let log_dir = current_log_dir();
            let res = tokio::task::spawn_blocking(move || {
                let _ = std::fs::create_dir_all(&log_dir);
                open_file(&log_dir)
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => set_error(&snap_err, format!("打开日志目录失败: {e}")),
                Err(e) => set_error(&snap_err, format!("打开日志目录失败: {e}")),
            }
        }
        BackendCommand::OpenLicenseDoc(file_name) => {
            let snap_err = Arc::clone(snapshot);
            let res = tokio::task::spawn_blocking(move || {
                let path = resolve_bundled_doc(file_name).ok_or_else(|| {
                    anyhow::anyhow!("未找到许可文件 {file_name}")
                })?;
                open_file(&path)
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => set_error(&snap_err, format!("打开许可文件失败: {e}")),
                Err(e) => set_error(&snap_err, format!("打开许可文件失败: {e}")),
            }
        }
        BackendCommand::SubmitAccessPassword {
            device,
            password,
            pending,
        } => {
            if let Ok(mut s) = snapshot.lock() {
                s.access_password_prompt = None;
                s.last_error = None;
                s.revision = s.revision.wrapping_add(1);
            }
            {
                let eng = engine.read().await;
                eng.set_peer_access_password(&device.device_id, &password);
            }
            let retry_cmd = match pending {
                PendingAuthAction::Connect { preset } => BackendCommand::ConnectDevice {
                    device,
                    preset,
                },
                PendingAuthAction::SendFile { path } => BackendCommand::SendFile { device, path },
                PendingAuthAction::SendPower { action } => {
                    BackendCommand::SendPowerAction { device, action }
                }
            };
            Box::pin(dispatch_command(
                retry_cmd,
                engine,
                snapshot,
                active_streams,
                stream_bridges,
                reconnecting_sessions,
                connecting_devices,
            ))
            .await;
        }
        BackendCommand::DismissAccessPasswordPrompt => {
            if let Ok(mut s) = snapshot.lock() {
                s.access_password_prompt = None;
                s.status_message = None;
                s.revision = s.revision.wrapping_add(1);
            }
        }
        BackendCommand::SendPowerAction { device, action } => {
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            tokio::spawn(async move {
                let name = device.hostname.clone();
                let label = action.label();
                set_status(&snap, format!("正在向 {name} 发送{label}指令..."));
                let res = {
                    let eng = eng_arc.read().await;
                    eng.send_power_action(&device, action).await
                };
                match res {
                    Ok(()) => {
                        info!(
                            target: LOG_SESSION,
                            "remote power action {:?} sent to {}",
                            action, name
                        );
                        set_status(&snap, format!("已向 {name} 发送{label}指令"));
                    }
                    Err(e) => {
                        if let Some(prompt_msg) = extract_auth_password_prompt(&e) {
                            let eng = eng_arc.read().await;
                            eng.clear_peer_access_password(&device.device_id);
                            open_access_password_prompt(
                                &snap,
                                device,
                                prompt_msg,
                                PendingAuthAction::SendPower { action },
                            );
                        } else {
                            set_error(&snap, format!("向 {name} 发送{label}失败: {e:#}"));
                        }
                    }
                }
            });
        }
        BackendCommand::ToggleAutostart(enabled) => {
            let res = tokio::task::spawn_blocking(move || set_autostart_enabled(enabled)).await;
            match res {
                Ok(Ok(())) => {
                    if let Ok(mut s) = snapshot.lock() {
                        s.autostart_enabled = enabled;
                        s.last_error = None;
                        s.status_message = Some(if enabled {
                            "已开启开机自启动".to_string()
                        } else {
                            "已关闭开机自启动".to_string()
                        });
                        s.revision = s.revision.wrapping_add(1);
                    }
                }
                Ok(Err(e)) => set_error(snapshot, format!("设置开机自启动失败: {e:#}")),
                Err(e) => set_error(snapshot, format!("设置开机自启动失败: {e}")),
            }
        }
        BackendCommand::Shutdown(_) => {}
    }
}

fn upsert_transfer(list: &mut Vec<TransferRecord>, record: TransferRecord) {
    if let Some(existing) = list.iter_mut().find(|r| r.transfer_id == record.transfer_id) {
        *existing = record;
    } else {
        list.insert(0, record);
        if list.len() > 30 {
            list.truncate(30);
        }
    }
}

fn apply_engine_event(snapshot: &Arc<Mutex<UiSnapshot>>, evt: EngineEvent) {
    if let Ok(mut s) = snapshot.lock() {
        match evt {
            EngineEvent::DevicesUpdated(list) => s.devices = list,
            EngineEvent::TransferUpdated(rec) => upsert_transfer(&mut s.transfers, rec),
            EngineEvent::StatusMessage(msg) => s.status_message = Some(msg),
            EngineEvent::HostSessionChanged(info) => s.incoming_host_session = info,
        }
        s.revision = s.revision.wrapping_add(1);
    }
}

fn route_kind_label(route: RouteKind) -> String {
    match route {
        RouteKind::LanDirect => "LAN 直连".to_string(),
        RouteKind::DirectUdpP2p => "UDP P2P 直连".to_string(),
        RouteKind::EasyTierP2p => "EasyTier P2P".to_string(),
        RouteKind::EasyTierRelay => "EasyTier Relay".to_string(),
        RouteKind::Offline => "离线".to_string(),
    }
}

/// Monitor live EasyTier route state for all active sessions:
/// 1) Transparently refresh Relay -> P2P route label when EasyTier NAT punching succeeds;
/// 2) Trigger Make-Before-Break promotion from EasyTier to LAN Direct when mDNS discovers a LAN IP.
fn reconcile_active_stream_routes(
    engine: &Arc<RwLock<FluxDeskEngine>>,
    active_streams: &Arc<Mutex<HashMap<String, ActiveStreamSession>>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    stream_bridges: &Arc<Mutex<HashMap<String, Arc<StreamBridge>>>>,
    promoting_sessions: &Arc<Mutex<HashSet<String>>>,
) {
    let (devices, allow_lan) = {
        let Ok(s) = snapshot.lock() else { return; };
        (s.devices.clone(), s.config.host.transport_mode != TransportMode::EasyTierUdp)
    };

    let mut promote_candidates = Vec::new();
    let mut updated_route_labels: Vec<(String, String)> = Vec::new();

    if let Ok(mut map) = active_streams.lock() {
        for (sid, sess) in map.iter_mut() {
            if !sess.endpoint.is_wan_tunnel {
                continue;
            }
            let Some(dev) = devices
                .iter()
                .find(|d| d.device_id == sess.device_id || d.hostname == sess.device_name)
            else {
                continue;
            };

            let live_media_route = sess
                .hud_stats
                .lock()
                .ok()
                .and_then(|h| h.route);
            let effective_route = match live_media_route {
                Some(RouteKind::DirectUdpP2p) => RouteKind::DirectUdpP2p,
                _ => dev.route,
            };
            if matches!(
                effective_route,
                RouteKind::DirectUdpP2p | RouteKind::EasyTierP2p | RouteKind::EasyTierRelay
            ) && effective_route != sess.endpoint.route
            {
                sess.update_observed_route(effective_route);
                updated_route_labels.push((sid.clone(), route_kind_label(effective_route)));
            }

            if allow_lan {
                if let Some(lan_ip) = dev.lan_ipv4.clone() {
                    promote_candidates.push((
                        sid.clone(),
                        dev.clone(),
                        lan_ip,
                        sess.session_id.clone(),
                        sess.is_audio_muted(),
                        sess.is_clipboard_enabled(),
                    ));
                }
            }
        }
    }

    if !updated_route_labels.is_empty() {
        if let Ok(mut s) = snapshot.lock() {
            for (sid, label) in updated_route_labels {
                if let Some(entry) = s.active_streams.iter_mut().find(|a| a.session_id == sid) {
                    entry.route_label = label;
                }
            }
            s.revision = s.revision.wrapping_add(1);
        }
    }

    for (sid, dev, lan_ip, session_id, prev_muted, prev_clip_enabled) in promote_candidates {
        let already = promoting_sessions
            .lock()
            .ok()
            .map(|mut set| !set.insert(sid.clone()))
            .unwrap_or(true);
        if already {
            continue;
        }
        let Some(bridge) = stream_bridges
            .lock()
            .ok()
            .and_then(|map| map.get(&sid).cloned())
        else {
            if let Ok(mut set) = promoting_sessions.lock() {
                set.remove(&sid);
            }
            continue;
        };

        let eng_arc = Arc::clone(engine);
        let streams_map = Arc::clone(active_streams);
        let snap = Arc::clone(snapshot);
        let promo_set = Arc::clone(promoting_sessions);
        tokio::spawn(async move {
            let bridge_frame = Arc::clone(&bridge);
            let frame_sink: fluxdesk_core::DecodedFrameSink =
                Arc::new(move |frame| bridge_frame.emit_frame(&frame));
            let bridge_cursor = Arc::clone(&bridge);
            let cursor_sink: fluxdesk_core::CursorShapeSink = Arc::new(move |shape| {
                bridge_cursor.emit_cursor(shape);
            });
            let promoted = {
                let eng = eng_arc.read().await;
                eng.promote_device_to_lan(&dev, &lan_ip, &session_id, frame_sink, cursor_sink)
                    .await
            };
            if let Ok(new_session) = promoted {
                new_session.set_audio_muted(prev_muted);
                new_session.set_clipboard_enabled(prev_clip_enabled);
                let prev_game_mode = bridge
                    .active_meta()
                    .map(|m| m.game_mode)
                    .unwrap_or(false);
                let new_route_label = route_kind_label(new_session.endpoint.route);
                bridge.set_active_meta(Some(ActiveStreamMeta {
                    session_id: sid.clone(),
                    device: dev.clone(),
                    negotiated: new_session.negotiated.clone(),
                    remote_os: new_session.remote_os,
                    remote_displays: new_session.remote_displays.clone(),
                    remote_virtual_display_supported: new_session.remote_virtual_display_supported,
                    remote_privacy_supported: new_session.remote_privacy_supported,
                    remote_display_match_supported: new_session.remote_display_match_supported,
                    supports_yuv444: new_session.supports_yuv444,
                    supports_hw_yuv444: new_session.supports_hw_yuv444,
                    game_mode: prev_game_mode,
                    scale_mode: bridge.scale_mode(),
                    // 临时关闭文字锐利增强选项
                    // sharpen: bridge.sharpen(),
                    srgb_color_space: bridge.srgb_color_space(),
                    route_label: new_route_label.clone(),
                    input_tx: new_session.input_tx.clone(),
                    ctrl_cmd_tx: new_session.ctrl_cmd_tx.clone(),
                    hud_stats: Arc::clone(&new_session.hud_stats),
                    ui_state: new_session.ui_state.clone(),
                    audio_muted: Arc::clone(&new_session.audio_muted),
                    clipboard_enabled: Arc::clone(&new_session.clipboard_enabled),
                }));
                if let Ok(mut map) = streams_map.lock() {
                    map.insert(sid.clone(), new_session);
                }
                info!(
                    target: LOG_NETWORK,
                    "promoted session {} ({}) to LAN Direct ({})",
                    sid, dev.hostname, lan_ip
                );
                if let Ok(mut s) = snap.lock() {
                    if let Some(entry) = s.active_streams.iter_mut().find(|a| a.session_id == sid) {
                        entry.route_label = new_route_label;
                    }
                    s.last_error = None;
                    s.status_message = Some(format!("{} 已无感切换至 LAN 直连", dev.hostname));
                    s.revision = s.revision.wrapping_add(1);
                }
            }
            if let Ok(mut set) = promo_set.lock() {
                set.remove(&sid);
            }
        });
    }
}

fn trigger_manual_reconnect(
    session_id: String,
    engine: &Arc<RwLock<FluxDeskEngine>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    active_streams: &Arc<Mutex<HashMap<String, ActiveStreamSession>>>,
    stream_bridges: &Arc<Mutex<HashMap<String, Arc<StreamBridge>>>>,
    reconnecting_sessions: &Arc<Mutex<HashMap<String, ReconnectState>>>,
) {
    let existing = reconnecting_sessions.lock().ok().and_then(|map| {
        map.get(&session_id).map(|st| {
            (
                st.in_progress.load(Ordering::Acquire),
                Arc::clone(&st.retry_now),
                st.device.clone(),
                st.audio_muted,
                st.clipboard_enabled,
                st.game_mode,
            )
        })
    });
    if let Some((in_progress, retry_now, device, audio_muted, clipboard_enabled, game_mode)) =
        existing
    {
        if in_progress {
            retry_now.notify_one();
            return;
        }
        let Some(bridge) = stream_bridges
            .lock()
            .ok()
            .and_then(|m| m.get(&session_id).cloned())
        else {
            return;
        };
        start_in_place_reconnect(
            session_id,
            device,
            audio_muted,
            clipboard_enabled,
            game_mode,
            true,
            bridge,
            engine,
            snapshot,
            active_streams,
            reconnecting_sessions,
        );
        return;
    }

    let prev = active_streams
        .lock()
        .ok()
        .and_then(|mut g| g.remove(&session_id));
    let Some(bridge) = stream_bridges
        .lock()
        .ok()
        .and_then(|m| m.get(&session_id).cloned())
    else {
        return;
    };
    let Some(meta) = bridge.active_meta() else {
        return;
    };
    let (audio_muted, clipboard_enabled) = match &prev {
        Some(sess) => (sess.is_audio_muted(), sess.is_clipboard_enabled()),
        None => (
            meta.audio_muted.load(Ordering::Relaxed),
            meta.clipboard_enabled.load(Ordering::Relaxed),
        ),
    };
    let game_mode = bridge.game_mode.load(Ordering::Relaxed);
    if let Some(mut old_sess) = prev {
        tokio::spawn(async move {
            old_sess.close().await;
        });
    }
    start_in_place_reconnect(
        session_id,
        meta.device,
        audio_muted,
        clipboard_enabled,
        game_mode,
        true,
        bridge,
        engine,
        snapshot,
        active_streams,
        reconnecting_sessions,
    );
}

#[allow(clippy::too_many_arguments)]
fn start_in_place_reconnect(
    sid: String,
    device: DeviceSnapshot,
    audio_muted: bool,
    clipboard_enabled: bool,
    game_mode: bool,
    immediate_first_attempt: bool,
    bridge: Arc<StreamBridge>,
    engine: &Arc<RwLock<FluxDeskEngine>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    active_streams: &Arc<Mutex<HashMap<String, ActiveStreamSession>>>,
    reconnecting_sessions: &Arc<Mutex<HashMap<String, ReconnectState>>>,
) {
    let cancel = Arc::new(AtomicBool::new(false));
    let retry_now = Arc::new(Notify::new());
    let in_progress = Arc::new(AtomicBool::new(true));

    if let Ok(mut map) = reconnecting_sessions.lock() {
        if let Some(prev) = map.insert(
            sid.clone(),
            ReconnectState {
                device: device.clone(),
                audio_muted,
                clipboard_enabled,
                game_mode,
                cancel: Arc::clone(&cancel),
                retry_now: Arc::clone(&retry_now),
                in_progress: Arc::clone(&in_progress),
            },
        ) {
            prev.cancel.store(true, Ordering::Release);
            prev.retry_now.notify_waiters();
        }
    }

    let mut initial_ui = bridge.snapshot_ui_state().unwrap_or_else(|| {
        let fallback_profile = bridge
            .active_meta()
            .map(|m| m.negotiated)
            .unwrap_or_else(|| fluxdesk_proto::StreamProfile {
                codec: fluxdesk_proto::VideoCodec::H264,
                host_backend: fluxdesk_proto::MediaBackend::FfmpegOpenH264,
                client_backend: fluxdesk_proto::MediaBackend::FfmpegSw,
                capture_width: 1920,
                capture_height: 1080,
                encode_width: 1920,
                encode_height: 1080,
                fps: 60,
                bitrate_kbps: 15_000,
                tier_index: 0,
                host_dpi_scale_pct: 100,
                hdr: false,
                yuv444: false,
                audio_opus_frame_ms: 5,
                mtu: 1320,
            });
        StreamUiState::initial(StreamPhase::Reconnecting, 1, 1, &fallback_profile)
    });
    initial_ui.phase = StreamPhase::Reconnecting;
    initial_ui.reconnect_attempt = 1;
    initial_ui.reconnect_max = MAX_AUTO_RECONNECT_ATTEMPTS;
    initial_ui.status_notice = None;
    if initial_ui.last_error.is_none() {
        initial_ui.last_error = Some("网络连接中断".to_string());
    }
    let (ui_tx, ui_rx) = watch::channel(initial_ui);
    bridge.replace_ui_state_rx(ui_rx);

    if let Ok(mut s) = snapshot.lock() {
        if let Some(entry) = s.active_streams.iter_mut().find(|a| a.session_id == sid) {
            entry.route_label = "正在重连...".to_string();
        }
        s.status_message = Some(format!("{} 网络断开，正在尝试重连...", device.hostname));
        s.revision = s.revision.wrapping_add(1);
    }

    let eng_arc = Arc::clone(engine);
    let snap = Arc::clone(snapshot);
    let streams_map = Arc::clone(active_streams);
    let rec_map = Arc::clone(reconnecting_sessions);
    tokio::spawn(async move {
        let mut last_err: Option<String> = None;
        for attempt in 1..=MAX_AUTO_RECONNECT_ATTEMPTS {
            if cancel.load(Ordering::Acquire) {
                in_progress.store(false, Ordering::Release);
                return;
            }
            ui_tx.send_modify(|st| {
                st.phase = StreamPhase::Reconnecting;
                st.reconnect_attempt = attempt;
                st.reconnect_max = MAX_AUTO_RECONNECT_ATTEMPTS;
                st.status_notice = None;
                if let Some(ref e) = last_err {
                    st.last_error = Some(e.clone());
                }
            });

            let wait_secs = if attempt == 1 && immediate_first_attempt {
                0
            } else {
                RECONNECT_BACKOFF_SECS
                    .get(usize::from(attempt - 1))
                    .copied()
                    .unwrap_or(3)
            };
            if wait_secs > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(wait_secs)) => {}
                    _ = retry_now.notified() => {}
                }
            }
            if cancel.load(Ordering::Acquire) {
                in_progress.store(false, Ordering::Release);
                return;
            }

            let target_device = snap
                .lock()
                .ok()
                .and_then(|s| {
                    s.devices
                        .iter()
                        .find(|d| d.device_id == device.device_id)
                        .cloned()
                })
                .unwrap_or_else(|| device.clone());

            let bridge_frame = Arc::clone(&bridge);
            let frame_sink: fluxdesk_core::DecodedFrameSink =
                Arc::new(move |frame| bridge_frame.emit_frame(&frame));
            let bridge_cursor = Arc::clone(&bridge);
            let cursor_sink: fluxdesk_core::CursorShapeSink = Arc::new(move |shape| {
                bridge_cursor.emit_cursor(shape);
            });
            let connect_res = {
                let eng = eng_arc.read().await;
                eng.connect_device(&target_device, frame_sink, cursor_sink)
                    .await
            };
            if cancel.load(Ordering::Acquire) {
                if let Ok(mut session) = connect_res {
                    session.close().await;
                }
                in_progress.store(false, Ordering::Release);
                return;
            }
            match connect_res {
                Ok(new_session) => {
                    new_session.set_audio_muted(audio_muted);
                    new_session.set_clipboard_enabled(clipboard_enabled);
                    let new_route_label = route_kind_label(new_session.endpoint.route);
                    bridge.set_active_meta(Some(ActiveStreamMeta {
                        session_id: sid.clone(),
                        device: target_device.clone(),
                        negotiated: new_session.negotiated.clone(),
                        remote_os: new_session.remote_os,
                        remote_displays: new_session.remote_displays.clone(),
                        remote_virtual_display_supported: new_session
                            .remote_virtual_display_supported,
                        remote_privacy_supported: new_session.remote_privacy_supported,
                        remote_display_match_supported: new_session.remote_display_match_supported,
                        supports_yuv444: new_session.supports_yuv444,
                        supports_hw_yuv444: new_session.supports_hw_yuv444,
                        game_mode,
                        scale_mode: bridge.scale_mode(),
                        // 临时关闭文字锐利增强选项
                        // sharpen: bridge.sharpen(),
                        srgb_color_space: bridge.srgb_color_space(),
                        route_label: new_route_label.clone(),
                        input_tx: new_session.input_tx.clone(),
                        ctrl_cmd_tx: new_session.ctrl_cmd_tx.clone(),
                        hud_stats: Arc::clone(&new_session.hud_stats),
                        ui_state: new_session.ui_state.clone(),
                        audio_muted: Arc::clone(&new_session.audio_muted),
                        clipboard_enabled: Arc::clone(&new_session.clipboard_enabled),
                    }));
                    if let Ok(mut map) = streams_map.lock() {
                        map.insert(sid.clone(), new_session);
                    }
                    if let Ok(mut map) = rec_map.lock() {
                        map.remove(&sid);
                    }
                    info!(
                        target: LOG_SESSION,
                        "in-place reconnect succeeded on attempt {}/{}: host={} session_id={} route={}",
                        attempt,
                        MAX_AUTO_RECONNECT_ATTEMPTS,
                        target_device.hostname,
                        sid,
                        new_route_label
                    );
                    if let Ok(mut s) = snap.lock() {
                        if let Some(entry) =
                            s.active_streams.iter_mut().find(|a| a.session_id == sid)
                        {
                            entry.route_label = new_route_label;
                        } else {
                            s.active_streams.push(ActiveStreamSummary {
                                session_id: sid.clone(),
                                device_id: target_device.device_id.clone(),
                                hostname: target_device.hostname.clone(),
                                route_label: new_route_label,
                            });
                        }
                        s.last_error = None;
                        s.status_message = Some(format!("{} 已重新连接", target_device.hostname));
                        s.revision = s.revision.wrapping_add(1);
                    }
                    in_progress.store(false, Ordering::Release);
                    return;
                }
                Err(err) => {
                    let err_text = format!("{err:#}");
                    warn!(
                        target: LOG_SESSION,
                        "reconnect attempt {}/{} failed for {} (session_id={}): {}",
                        attempt,
                        MAX_AUTO_RECONNECT_ATTEMPTS,
                        target_device.hostname,
                        sid,
                        err_text
                    );
                    last_err = Some(err_text);
                }
            }
        }

        if !cancel.load(Ordering::Acquire) {
            let summary = match last_err {
                Some(e) => format!("已重连 {} 次仍失败: {e}", MAX_AUTO_RECONNECT_ATTEMPTS),
                None => format!("已重连 {} 次仍失败", MAX_AUTO_RECONNECT_ATTEMPTS),
            };
            ui_tx.send_modify(|st| {
                st.phase = StreamPhase::Disconnected;
                st.reconnect_attempt = MAX_AUTO_RECONNECT_ATTEMPTS;
                st.reconnect_max = MAX_AUTO_RECONNECT_ATTEMPTS;
                st.status_notice = None;
                st.last_error = Some(summary);
            });
            if let Ok(mut s) = snap.lock() {
                if let Some(entry) = s.active_streams.iter_mut().find(|a| a.session_id == sid) {
                    entry.route_label = "连接已断开".to_string();
                }
                s.status_message = Some(format!("{} 连接已断开", device.hostname));
                s.revision = s.revision.wrapping_add(1);
            }
        }
        in_progress.store(false, Ordering::Release);
    });
}

fn poll_active_streams(
    engine: &Arc<RwLock<FluxDeskEngine>>,
    active_streams: &Arc<Mutex<HashMap<String, ActiveStreamSession>>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    stream_bridges: &Arc<Mutex<HashMap<String, Arc<StreamBridge>>>>,
    reconnecting_sessions: &Arc<Mutex<HashMap<String, ReconnectState>>>,
) {
    let mut exited_sessions: Vec<(String, ActiveStreamSession)> = Vec::new();
    if let Ok(mut guard) = active_streams.lock() {
        let dead_ids: Vec<String> = guard
            .iter_mut()
            .filter_map(|(sid, sess)| sess.has_exited().then(|| sid.clone()))
            .collect();
        for sid in dead_ids {
            if let Some(sess) = guard.remove(&sid) {
                exited_sessions.push((sid, sess));
            }
        }
    }

    if exited_sessions.is_empty() {
        return;
    }

    let mut closed_notices: Vec<(String, String)> = Vec::new();
    for (sid, sess) in exited_sessions {
        let reason = sess.exit_reason();
        info!(
            target: LOG_SESSION,
            "active stream session exited: host={} session_id={} reason={:?}",
            sess.device_name, sid, reason
        );
        if reason == StreamExitReason::NetworkLost {
            let bridge_opt = stream_bridges
                .lock()
                .ok()
                .and_then(|map| map.get(&sid).cloned());
            if let Some(bridge) = bridge_opt {
                let device = bridge
                    .active_meta()
                    .map(|m| m.device)
                    .or_else(|| {
                        snapshot.lock().ok().and_then(|s| {
                            s.devices
                                .iter()
                                .find(|d| d.device_id == sess.device_id)
                                .cloned()
                        })
                    });
                if let Some(device) = device {
                    let game_mode = bridge.game_mode.load(Ordering::Relaxed);
                    start_in_place_reconnect(
                        sid,
                        device,
                        sess.is_audio_muted(),
                        sess.is_clipboard_enabled(),
                        game_mode,
                        false,
                        bridge,
                        engine,
                        snapshot,
                        active_streams,
                        reconnecting_sessions,
                    );
                    continue;
                }
            }
        }

        if let Ok(mut rec_map) = reconnecting_sessions.lock() {
            if let Some(st) = rec_map.remove(&sid) {
                st.cancel.store(true, Ordering::Release);
                st.retry_now.notify_waiters();
            }
        }
        if let Ok(mut map) = stream_bridges.lock() {
            if let Some(bridge) = map.remove(&sid) {
                bridge.set_active_meta(None);
            }
        }
        let notice = match reason {
            StreamExitReason::PeerEnded => format!("{} 已关闭连接", sess.device_name),
            StreamExitReason::Preempted => format!("{} 已被其他设备接管", sess.device_name),
            StreamExitReason::LocalClosed => format!("已断开与 {} 的远程会话", sess.device_name),
            _ => format!("{} 串流会话已结束", sess.device_name),
        };
        closed_notices.push((sid, notice));
    }

    if !closed_notices.is_empty() {
        if let Ok(mut s) = snapshot.lock() {
            for (sid, _) in &closed_notices {
                s.active_streams.retain(|a| &a.session_id != sid);
            }
            if let Some((_, last_notice)) = closed_notices.last() {
                s.status_message = Some(last_notice.clone());
            }
            s.revision = s.revision.wrapping_add(1);
        }
    }
}

fn spawn_permission_refresh(snapshot: Arc<Mutex<UiSnapshot>>, delay: Duration) {
    tokio::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let Ok(perms) = tokio::task::spawn_blocking(refresh_permissions_cache).await else {
            return;
        };
        if let Ok(mut s) = snapshot.lock() {
            if s.permissions != perms {
                s.permissions = perms;
                s.revision = s.revision.wrapping_add(1);
            }
        }
    });
}

#[cfg(target_os = "windows")]
fn ensure_windows_host_worker_daemon() -> Option<ManagedChild> {
    if send_host_worker_ipc_request(&HostWorkerIpcRequest::Ping)
        .map(|r| r.ok)
        .unwrap_or(false)
    {
        info!(target: LOG_SYSTEM, "connected to active FluxDeskHostWorker daemon");
        return None;
    }

    let mut svc = query_system_service_status();
    if svc == "stopping" {
        for _ in 0..15 {
            std::thread::sleep(Duration::from_millis(200));
            svc = query_system_service_status();
            if svc != "stopping" {
                break;
            }
        }
    }
    if svc == "stopped" {
        match start_system_service() {
            Ok(()) => {
                info!(
                    target: LOG_SYSTEM,
                    "started FluxDeskService on GUI launch"
                );
                svc = "starting".to_string();
            }
            Err(err) => {
                warn!(
                    target: LOG_SYSTEM,
                    "failed to start stopped FluxDeskService ({err:#}); falling back to user-mode worker"
                );
            }
        }
    }
    if svc == "running" || svc == "starting" {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(200));
            if send_host_worker_ipc_request(&HostWorkerIpcRequest::Ping)
                .map(|r| r.ok)
                .unwrap_or(false)
            {
                info!(
                    target: LOG_SYSTEM,
                    "connected to FluxDeskService projected host worker"
                );
                return None;
            }
        }
        warn!(
            target: LOG_SYSTEM,
            "FluxDeskService is {svc} but host worker pipe did not respond in time"
        );
        return None;
    }

    let Ok(exe) = std::env::current_exe() else {
        return None;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--service-worker");
    match ManagedChild::spawn("fluxdesk-host-worker", cmd) {
        Ok(child) => {
            info!(
                target: LOG_SYSTEM,
                "spawned portable user-mode FluxDeskHostWorker pid={}",
                child.id()
            );
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(150));
                if send_host_worker_ipc_request(&HostWorkerIpcRequest::Ping)
                    .map(|r| r.ok)
                    .unwrap_or(false)
                {
                    break;
                }
            }
            Some(child)
        }
        Err(err) => {
            error!(
                target: LOG_SYSTEM,
                "failed to spawn portable FluxDeskHostWorker: {err:#}"
            );
            None
        }
    }
}

#[cfg(target_os = "windows")]
async fn apply_windows_worker_state(
    engine: &Arc<RwLock<FluxDeskEngine>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    state: HostWorkerState,
) {
    let config_changed = {
        let eng = engine.read().await;
        *eng.config.read().unwrap() != state.config
    };
    if config_changed {
        let mut eng = engine.write().await;
        eng.sync_config_cache(state.config.clone());
    }
    let (caps, perms, devices) = {
        let eng = engine.read().await;
        (
            eng.build_local_capabilities_fast(),
            eng.permissions_cached(),
            eng.merge_with_easytier_peers(state.easytier_peers.clone()),
        )
    };
    let svc_status = if state.elevated_service {
        "running".to_string()
    } else {
        "user_mode".to_string()
    };
    let autostart = tokio::task::spawn_blocking(is_autostart_enabled)
        .await
        .unwrap_or(false);

    if let Ok(mut s) = snapshot.lock() {
        let mut transfers = s.transfers.clone();
        for rec in state.transfers {
            upsert_transfer(&mut transfers, rec);
        }
        let changed = s.capabilities != caps
            || s.permissions != perms
            || s.config != state.config
            || s.devices != devices
            || s.easytier_peers != state.easytier_peers
            || s.easytier_running != state.easytier_running
            || s.incoming_host_session != state.incoming_host_session
            || s.transfers != transfers
            || s.autostart_enabled != autostart
            || s.system_service_status != svc_status;
        if changed {
            s.capabilities = caps;
            s.permissions = perms;
            s.config = state.config;
            s.devices = devices;
            s.easytier_peers = state.easytier_peers;
            s.easytier_running = state.easytier_running;
            s.incoming_host_session = state.incoming_host_session;
            s.transfers = transfers;
            s.autostart_enabled = autostart;
            s.system_service_status = svc_status;
            s.revision = s.revision.wrapping_add(1);
        }
    }
}

async fn refresh_snapshot(
    engine: &Arc<RwLock<FluxDeskEngine>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
) {
    #[cfg(target_os = "windows")]
    {
        if let Ok(Ok(resp)) = tokio::task::spawn_blocking(|| {
            send_host_worker_ipc_request(&HostWorkerIpcRequest::GetState)
        })
        .await
        {
            if let Some(state) = resp.state {
                apply_windows_worker_state(engine, snapshot, state).await;
                return;
            }
        }
    }

    let (caps, perms, cfg, poller) = {
        let eng = engine.read().await;
        (
            eng.build_local_capabilities_fast(),
            eng.permissions_cached(),
            eng.config.read().unwrap().clone(),
            eng.build_discovery_poller(),
        )
    };
    let (et_peers, et_running, devices, autostart) = tokio::task::spawn_blocking(move || {
        let (peers, running, devs) = poller();
        (peers, running, devs, is_autostart_enabled())
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), false, Vec::new(), false));

    if let Ok(mut s) = snapshot.lock() {
        let changed = s.capabilities != caps
            || s.permissions != perms
            || s.config != cfg
            || s.devices != devices
            || s.easytier_peers != et_peers
            || s.easytier_running != et_running
            || s.autostart_enabled != autostart;
        if changed {
            s.capabilities = caps;
            s.permissions = perms;
            s.config = cfg;
            s.devices = devices;
            s.easytier_peers = et_peers;
            s.easytier_running = et_running;
            s.autostart_enabled = autostart;
            s.revision = s.revision.wrapping_add(1);
        }
    }
}

fn extract_auth_password_prompt(err: &anyhow::Error) -> Option<String> {
    let text = format!("{err:#}");
    let idx = text.find(fluxdesk_proto::AUTH_PASSWORD_REQUIRED_PREFIX)?;
    let msg = text[idx + fluxdesk_proto::AUTH_PASSWORD_REQUIRED_PREFIX.len()..].trim();
    Some(if msg.is_empty() {
        "受控端已启用访问密码，请输入访问密码".to_string()
    } else {
        msg.to_string()
    })
}

fn open_access_password_prompt(
    snapshot: &Arc<Mutex<UiSnapshot>>,
    device: DeviceSnapshot,
    message: String,
    pending: PendingAuthAction,
) {
    if let Ok(mut s) = snapshot.lock() {
        s.last_error = None;
        s.status_message = None;
        s.access_password_prompt = Some(AccessPasswordPrompt {
            device,
            message,
            pending,
        });
        s.revision = s.revision.wrapping_add(1);
    }
}

fn resolve_bundled_doc(file_name: &str) -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join(file_name),
                dir.join("../Resources").join(file_name),
                dir.join("../..").join(file_name),
            ];
            for path in candidates {
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    let cwd_candidate = std::path::PathBuf::from(file_name);
    if cwd_candidate.is_file() {
        return Some(cwd_candidate);
    }
    None
}

fn set_status(snapshot: &Arc<Mutex<UiSnapshot>>, msg: impl Into<String>) {
    if let Ok(mut s) = snapshot.lock() {
        s.last_error = None;
        s.status_message = Some(msg.into());
        s.revision = s.revision.wrapping_add(1);
    }
}

fn set_error(snapshot: &Arc<Mutex<UiSnapshot>>, msg: impl Into<String>) {
    if let Ok(mut s) = snapshot.lock() {
        s.last_error = Some(msg.into());
        s.revision = s.revision.wrapping_add(1);
    }
}
