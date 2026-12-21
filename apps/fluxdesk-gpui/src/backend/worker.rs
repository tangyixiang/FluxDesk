use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fluxdesk_core::{
    ActiveStreamSession, EasyTierSlot, EngineEvent, FluxDeskEngine, RouteKind, TransferRecord,
    TransportMode, stop_easytier_slot,
};
use fluxdesk_platform::{
    FluxDeskPaths, open_file, open_permission_pane, refresh_permissions_cache,
    reveal_in_file_manager,
};
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, error, info, warn};

use crate::backend::types::{BackendCommand, UiSnapshot};
use crate::stream::{ActiveStreamMeta, StreamBridge};

#[derive(Clone)]
pub struct BackendHandle {
    pub snapshot: Arc<Mutex<UiSnapshot>>,
    pub tx: mpsc::UnboundedSender<BackendCommand>,
    pub stream_bridge: Arc<StreamBridge>,
    easytier_slot: EasyTierSlot,
}

impl BackendHandle {
    pub fn spawn() -> anyhow::Result<Self> {
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<()>>(1);
        let (tx, mut rx) = mpsc::unbounded_channel::<BackendCommand>();
        let stream_bridge = Arc::new(StreamBridge::new());
        let stream_bridge_bg = Arc::clone(&stream_bridge);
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
                let init_res = (|| -> anyhow::Result<(FluxDeskEngine, Arc<Mutex<UiSnapshot>>)> {
                    let paths = FluxDeskPaths::discover()?;
                    let engine = FluxDeskEngine::init(paths)?;
                    if let Ok(mut slot) = easytier_holder_bg.lock() {
                        *slot = Some(engine.easytier_slot());
                    }
                    let initial = UiSnapshot {
                        revision: 1,
                        capabilities: engine.build_local_capabilities_fast(),
                        permissions: engine.permissions_cached(),
                        config: engine.config.read().unwrap().clone(),
                        devices: Vec::new(),
                        easytier_peers: Vec::new(),
                        easytier_running: false,
                        transfers: Vec::new(),
                        pending_pair: None,
                        status_message: None,
                        last_error: None,
                        active_stream_device: None,
                        active_stream_session_id: None,
                        connecting_device_id: None,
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
                        if let Err(err) = eng.start_services().await {
                            warn!("initial service startup warning: {err:#}");
                            set_error(&snapshot_bg, format!("{err:#}"));
                        }
                    }

                    refresh_snapshot(&engine, &snapshot_bg).await;

                    // Probe live OS permissions (e.g. Windows firewall via netsh) once in a blocking
                    // worker thread so startup and the Tokio select loop never stall.
                    spawn_permission_refresh(Arc::clone(&snapshot_bg), Duration::ZERO);

                    // Warm codec capability cache off the UI & Tokio threads so cold-start
                    // window creation is immediate while hardware codecs are probed in background.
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

                    let active_stream: Arc<Mutex<Option<ActiveStreamSession>>> =
                        Arc::new(Mutex::new(None));
                    let promoting_lan = Arc::new(AtomicBool::new(false));
                    let refreshing = Arc::new(AtomicBool::new(false));
                    let connecting_flag = Arc::new(AtomicBool::new(false));
                    let connect_lock = Arc::new(tokio::sync::Mutex::new(()));
                    let mut poll_tick = tokio::time::interval(Duration::from_secs(2));
                    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                    loop {
                        tokio::select! {
                            _ = poll_tick.tick() => {
                                poll_active_stream(&active_stream, &snapshot_bg, &stream_bridge_bg);
                                if !refreshing.swap(true, Ordering::AcqRel) {
                                    let eng_poll = Arc::clone(&engine);
                                    let snap_poll = Arc::clone(&snapshot_bg);
                                    let active_poll = Arc::clone(&active_stream);
                                    let bridge_poll = Arc::clone(&stream_bridge_bg);
                                    let promo_poll = Arc::clone(&promoting_lan);
                                    let flag_poll = Arc::clone(&refreshing);
                                    tokio::spawn(async move {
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
                                        reconcile_active_stream_route(
                                            &eng_poll,
                                            &active_poll,
                                            &snap_poll,
                                            &bridge_poll,
                                            &promo_poll,
                                        );
                                        flag_poll.store(false, Ordering::Release);
                                    });
                                }
                            }
                            Some(cmd) = rx.recv() => {
                                if let BackendCommand::Shutdown(done_tx) = cmd {
                                    stream_bridge_bg.set_active_meta(None);
                                    if let Some(mut session) = active_stream.lock().ok().and_then(|mut g| g.take()) {
                                        session.close().await;
                                    }
                                    if let Ok(mut eng) = engine.try_write() {
                                        eng.shutdown().await;
                                    } else {
                                        let slot = engine.read().await.easytier_slot();
                                        stop_easytier_slot(&slot);
                                    }
                                    let _ = done_tx.send(());
                                    break;
                                }
                                dispatch_command(
                                    cmd,
                                    &engine,
                                    &snapshot_bg,
                                    &active_stream,
                                    &stream_bridge_bg,
                                    &connecting_flag,
                                    &connect_lock,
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

        Ok(Self {
            snapshot,
            tx,
            stream_bridge,
            easytier_slot,
        })
    }

    pub async fn shutdown(&self) {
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
    active_stream: &Arc<Mutex<Option<ActiveStreamSession>>>,
    stream_bridge: &Arc<StreamBridge>,
    connecting_flag: &Arc<AtomicBool>,
    connect_lock: &Arc<tokio::sync::Mutex<()>>,
) {
    match cmd {
        BackendCommand::Refresh => {
            spawn_permission_refresh(Arc::clone(snapshot), Duration::ZERO);
            refresh_snapshot(engine, snapshot).await;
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
            let mut eng = engine.write().await;
            let needs_service_reload = {
                let prev = eng.config.read().unwrap();
                prev.device_name != new_cfg.device_name
                    || prev.easytier != new_cfg.easytier
                    || prev.host != new_cfg.host
                    || prev.overrides != new_cfg.overrides
            };
            let needs_easytier_start =
                !needs_service_reload && new_cfg.easytier.is_configured() && !eng.easytier_running();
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
        BackendCommand::DisconnectEasyTier => {
            let eng = engine.read().await;
            eng.disconnect_easytier();
            drop(eng);
            set_status(snapshot, "已断开 EasyTier 隧道");
            refresh_snapshot(engine, snapshot).await;
        }
        BackendCommand::ToggleHost(enabled) => {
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
        BackendCommand::ConnectDevice { device, preset } => {
            if connecting_flag.swap(true, Ordering::AcqRel) {
                debug!(
                    "ignoring duplicate ConnectDevice for {} while another connection is in flight",
                    device.hostname
                );
                return;
            }
            if let Ok(mut s) = snapshot.lock() {
                s.connecting_device_id = Some(device.device_id.clone());
                s.last_error = None;
                s.status_message = Some(format!("正在协商并连接 {}...", device.hostname));
                s.revision = s.revision.wrapping_add(1);
            }
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            let stream_slot = Arc::clone(active_stream);
            let bridge = Arc::clone(stream_bridge);
            let in_flight = Arc::clone(connecting_flag);
            let lock_arc = Arc::clone(connect_lock);
            tokio::spawn(async move {
                struct ConnectingReset {
                    flag: Arc<AtomicBool>,
                    snap: Arc<Mutex<UiSnapshot>>,
                }
                impl Drop for ConnectingReset {
                    fn drop(&mut self) {
                        self.flag.store(false, Ordering::Release);
                        if let Ok(mut s) = self.snap.lock() {
                            if s.connecting_device_id.take().is_some() {
                                s.revision = s.revision.wrapping_add(1);
                            }
                        }
                    }
                }
                let _reset_guard = ConnectingReset {
                    flag: in_flight,
                    snap: Arc::clone(&snap),
                };
                let _conn_guard = lock_arc.lock().await;
                if let Some(mut prev) = stream_slot.lock().ok().and_then(|mut g| g.take()) {
                    bridge.set_active_meta(None);
                    prev.close().await;
                }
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
                    let sharpen = effective_preset.sharpen;
                    let r = match preset {
                        Some(ref p) => {
                            eng.connect_device_with_preset(&device, p, frame_sink, cursor_sink)
                                .await
                        }
                        None => eng.connect_device(&device, frame_sink, cursor_sink).await,
                    };
                    r.map(|s| (s, game_mode, scale_mode, sharpen))
                };
                match res {
                    Ok((session, game_mode, scale_mode, sharpen)) => {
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
                            game_mode,
                            scale_mode,
                            sharpen,
                            route_label,
                            input_tx: session.input_tx.clone(),
                            ctrl_cmd_tx: session.ctrl_cmd_tx.clone(),
                            hud_stats: Arc::clone(&session.hud_stats),
                            ui_state: session.ui_state.clone(),
                            audio_muted: Arc::clone(&session.audio_muted),
                            clipboard_enabled: Arc::clone(&session.clipboard_enabled),
                        }));
                        if let Ok(mut g) = stream_slot.lock() {
                            *g = Some(session);
                        }
                        if let Ok(mut s) = snap.lock() {
                            s.active_stream_device = Some(name.clone());
                            s.active_stream_session_id = Some(session_id);
                            s.last_error = None;
                            s.status_message = Some(format!(
                                "已建立会话 {name} ({codec:?} {w}x{h}@{fps})"
                            ));
                            s.revision = s.revision.wrapping_add(1);
                        }
                    }
                    Err(e) => {
                        error!("connect failed: {e:#}");
                        set_error(&snap, format!("连接 {name} 失败: {e:#}"));
                    }
                }
            });
        }
        BackendCommand::DisconnectStream => {
            let prev = active_stream.lock().ok().and_then(|mut g| g.take());
            stream_bridge.set_active_meta(None);
            if let Ok(mut s) = snapshot.lock() {
                s.active_stream_device = None;
                s.active_stream_session_id = None;
                s.status_message = Some("已断开远程串流会话".to_string());
                s.revision = s.revision.wrapping_add(1);
            }
            if let Some(mut session) = prev {
                tokio::spawn(async move {
                    session.close().await;
                });
            }
        }
        BackendCommand::PairDevice(device) => {
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            tokio::spawn(async move {
                let name = device.hostname.clone();
                set_status(&snap, format!("正在向 {name} 发起信任配对..."));
                let res = {
                    let eng = eng_arc.read().await;
                    eng.pair_device(&device).await
                };
                match res {
                    Ok(()) => set_status(&snap, format!("与 {name} 配对成功")),
                    Err(e) => set_error(&snap, format!("与 {name} 配对失败: {e}")),
                }
            });
        }
        BackendCommand::RespondPair {
            request_id,
            approved,
        } => {
            let eng = engine.read().await;
            eng.respond_pair_request(&request_id, approved, None);
            if let Ok(mut s) = snapshot.lock() {
                s.pending_pair = None;
                s.revision = s.revision.wrapping_add(1);
            }
            info!("responded to pair request {request_id}: approved={approved}");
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
                    Ok(rec) => set_status(
                        &snap,
                        format!("{} 已发送至 {name} (SHA256 已校验)", rec.file_name),
                    ),
                    Err(e) => set_error(&snap, format!("发送文件失败: {e}")),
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
            EngineEvent::PairApprovalNeeded(req) => s.pending_pair = Some(req),
            EngineEvent::TransferUpdated(rec) => upsert_transfer(&mut s.transfers, rec),
            EngineEvent::StatusMessage(msg) => s.status_message = Some(msg),
        }
        s.revision = s.revision.wrapping_add(1);
    }
}

fn route_kind_label(route: RouteKind) -> String {
    match route {
        RouteKind::LanDirect => "LAN 直连".to_string(),
        RouteKind::EasyTierP2p => "EasyTier P2P".to_string(),
        RouteKind::EasyTierRelay => "EasyTier Relay".to_string(),
        RouteKind::Offline => "离线".to_string(),
    }
}

/// Monitor live EasyTier route state for the active session:
/// 1) Transparently refresh Relay -> P2P route label when EasyTier NAT punching succeeds;
/// 2) Trigger Make-Before-Break promotion from EasyTier to LAN Direct when mDNS discovers a LAN IP.
fn reconcile_active_stream_route(
    engine: &Arc<RwLock<FluxDeskEngine>>,
    active_stream: &Arc<Mutex<Option<ActiveStreamSession>>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    stream_bridge: &Arc<StreamBridge>,
    promoting_lan: &Arc<std::sync::atomic::AtomicBool>,
) {
    let (devices, allow_lan) = {
        let Ok(s) = snapshot.lock() else { return; };
        (s.devices.clone(), s.config.host.transport_mode != TransportMode::EasyTierUdp)
    };

    let promote_candidate = {
        let Ok(mut g) = active_stream.lock() else { return; };
        let Some(sess) = g.as_mut() else { return; };
        if !sess.endpoint.is_wan_tunnel {
            return;
        }
        let matching = devices
            .iter()
            .find(|d| d.device_id == sess.device_id || d.hostname == sess.device_name);
        let Some(dev) = matching else { return; };

        if matches!(dev.route, RouteKind::EasyTierP2p | RouteKind::EasyTierRelay)
            && dev.route != sess.endpoint.route
        {
            sess.update_observed_route(dev.route);
        }

        if allow_lan {
            dev.lan_ipv4.clone().map(|lan_ip| {
                (
                    dev.clone(),
                    lan_ip,
                    sess.session_id.clone(),
                    sess.is_audio_muted(),
                    sess.is_clipboard_enabled(),
                )
            })
        } else {
            None
        }
    };

    let Some((dev, lan_ip, session_id, prev_muted, prev_clip_enabled)) = promote_candidate else {
        return;
    };
    if promoting_lan
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }

    let eng_arc = Arc::clone(engine);
    let stream_slot = Arc::clone(active_stream);
    let bridge = Arc::clone(stream_bridge);
    let snap = Arc::clone(snapshot);
    let flag = Arc::clone(promoting_lan);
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
            bridge.set_active_meta(Some(ActiveStreamMeta {
                session_id: new_session.session_id.clone(),
                device: dev.clone(),
                negotiated: new_session.negotiated.clone(),
                remote_os: new_session.remote_os,
                remote_displays: new_session.remote_displays.clone(),
                remote_virtual_display_supported: new_session.remote_virtual_display_supported,
                remote_privacy_supported: new_session.remote_privacy_supported,
                remote_display_match_supported: new_session.remote_display_match_supported,
                supports_yuv444: new_session.supports_yuv444,
                game_mode: prev_game_mode,
                scale_mode: bridge.scale_mode(),
                sharpen: bridge.sharpen(),
                route_label: route_kind_label(new_session.endpoint.route),
                input_tx: new_session.input_tx.clone(),
                ctrl_cmd_tx: new_session.ctrl_cmd_tx.clone(),
                hud_stats: Arc::clone(&new_session.hud_stats),
                ui_state: new_session.ui_state.clone(),
                audio_muted: Arc::clone(&new_session.audio_muted),
                clipboard_enabled: Arc::clone(&new_session.clipboard_enabled),
            }));
            // Atomic swap drops the old EasyTier session & tears down its UDP port-forward.
            if let Ok(mut g) = stream_slot.lock() {
                *g = Some(new_session);
            }
            set_status(&snap, format!("{} 已无感切换至 LAN 直连", dev.hostname));
        }
        flag.store(false, std::sync::atomic::Ordering::Release);
    });
}

fn poll_active_stream(
    active_stream: &Arc<Mutex<Option<ActiveStreamSession>>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    stream_bridge: &Arc<StreamBridge>,
) {
    let exited = active_stream
        .lock()
        .ok()
        .map(|mut guard| {
            if guard
                .as_mut()
                .map(ActiveStreamSession::has_exited)
                .unwrap_or(false)
            {
                *guard = None;
                true
            } else {
                false
            }
        })
        .unwrap_or(false);

    if exited {
        warn!("active stream session ended; closing viewport");
        stream_bridge.set_active_meta(None);
        if let Ok(mut s) = snapshot.lock() {
            s.active_stream_device = None;
            s.active_stream_session_id = None;
            s.status_message = Some("串流会话已结束".to_string());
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

async fn refresh_snapshot(
    engine: &Arc<RwLock<FluxDeskEngine>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
) {
    let (caps, perms, cfg, poller) = {
        let eng = engine.read().await;
        (
            eng.build_local_capabilities_fast(),
            eng.permissions_cached(),
            eng.config.read().unwrap().clone(),
            eng.build_discovery_poller(),
        )
    };
    let (et_peers, et_running, devices) = tokio::task::spawn_blocking(poller)
        .await
        .unwrap_or_default();

    if let Ok(mut s) = snapshot.lock() {
        let changed = s.capabilities != caps
            || s.permissions != perms
            || s.config != cfg
            || s.devices != devices
            || s.easytier_peers != et_peers
            || s.easytier_running != et_running;
        if changed {
            s.capabilities = caps;
            s.permissions = perms;
            s.config = cfg;
            s.devices = devices;
            s.easytier_peers = et_peers;
            s.easytier_running = et_running;
            s.revision = s.revision.wrapping_add(1);
        }
    }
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
