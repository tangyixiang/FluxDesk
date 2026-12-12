use std::sync::{Arc, Mutex};
use std::time::Duration;

use fluxdesk_core::runtime::{RuntimeKind, RuntimeManager};
use fluxdesk_core::{ActiveStreamSession, EngineEvent, FluxDeskEngine, TransferRecord};
use fluxdesk_platform::{FluxDeskPaths, open_permission_pane};
use tokio::sync::{RwLock, mpsc};
use tracing::{error, info, warn};

use crate::backend::types::{BackendCommand, UiSnapshot};

const SUNSHINE_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone)]
pub struct BackendHandle {
    pub snapshot: Arc<Mutex<UiSnapshot>>,
    pub tx: mpsc::UnboundedSender<BackendCommand>,
}

impl BackendHandle {
    pub fn spawn() -> anyhow::Result<Self> {
        let paths = FluxDeskPaths::discover()?;
        let engine = FluxDeskEngine::init(paths)?;
        let initial = UiSnapshot {
            revision: 1,
            capabilities: engine.build_local_capabilities(),
            permissions: engine.permissions(),
            config: engine.config.read().unwrap().clone(),
            devices: Vec::new(),
            easytier_peers: Vec::new(),
            easytier_running: false,
            transfers: Vec::new(),
            pending_pair: None,
            download_progress: None,
            status_message: None,
            last_error: None,
            active_stream_device: None,
        };

        let snapshot = Arc::new(Mutex::new(initial));
        let snapshot_bg = Arc::clone(&snapshot);
        let (tx, mut rx) = mpsc::unbounded_channel::<BackendCommand>();
        let tx_auto = tx.clone();

        std::thread::Builder::new()
            .name("fluxdesk-backend".to_string())
            .spawn(move || {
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
                            warn!("initial service startup warning: {err}");
                            set_error(&snapshot_bg, err.to_string());
                        }
                    }

                    refresh_snapshot(&engine, &snapshot_bg).await;
                    maybe_schedule_weekly_check(&engine, &tx_auto).await;

                    let active_stream: Arc<Mutex<Option<ActiveStreamSession>>> =
                        Arc::new(Mutex::new(None));
                    let mut poll_tick = tokio::time::interval(Duration::from_secs(2));

                    loop {
                        tokio::select! {
                            _ = poll_tick.tick() => {
                                poll_active_stream(&active_stream, &snapshot_bg);
                                refresh_snapshot(&engine, &snapshot_bg).await;
                            }
                            Some(cmd) = rx.recv() => {
                                dispatch_command(cmd, &engine, &snapshot_bg, &active_stream).await;
                            }
                        }
                    }
                });
            })?;

        Ok(Self { snapshot, tx })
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
) {
    match cmd {
        BackendCommand::Refresh => refresh_snapshot(engine, snapshot).await,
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
            match eng.save_config(new_cfg) {
                Ok(()) => match eng.start_services().await {
                    Ok(()) => set_status(snapshot, "配置已保存并生效"),
                    Err(e) => set_error(snapshot, format!("服务重载失败: {e}")),
                },
                Err(e) => set_error(snapshot, format!("保存配置失败: {e}")),
            }
            drop(eng);
            refresh_snapshot(engine, snapshot).await;
        }
        BackendCommand::DisconnectEasyTier => {
            let mut eng = engine.write().await;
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
        BackendCommand::InstallRuntime(kind) => {
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            tokio::spawn(async move {
                set_status(&snap, format!("正在拉取 {:?} 最新版本...", kind));
                let res = {
                    let eng = eng_arc.read().await;
                    eng.ensure_runtime(kind).await
                };
                match res {
                    Ok(ver) => {
                        if let Ok(mut s) = snap.lock() {
                            s.download_progress = None;
                            s.last_error = None;
                            s.status_message = Some(format!("{:?} {} 安装完成", kind, ver));
                            s.revision = s.revision.wrapping_add(1);
                        }
                        let mut eng = eng_arc.write().await;
                        if let Err(e) = eng.start_services().await {
                            set_error(&snap, format!("启动服务失败: {e}"));
                        } else if kind == RuntimeKind::Sunshine {
                            set_status(&snap, "正在执行 Sunshine 启动健康检查...");
                            if let Err(e) = eng
                                .verify_sunshine_or_rollback(SUNSHINE_HEALTH_CHECK_TIMEOUT)
                                .await
                            {
                                set_error(&snap, e.to_string());
                            } else {
                                set_status(&snap, format!("Sunshine {} 启动健康检查通过", ver));
                            }
                        }
                    }
                    Err(e) => {
                        if let Ok(mut s) = snap.lock() {
                            s.download_progress = None;
                            s.last_error = Some(format!("安装 {:?} 失败: {e}", kind));
                            s.revision = s.revision.wrapping_add(1);
                        }
                    }
                }
                refresh_snapshot(&eng_arc, &snap).await;
            });
        }
        BackendCommand::CheckAllUpdates => {
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            tokio::spawn(async move {
                let mut any_updated = false;
                let mut sunshine_updated = false;
                for kind in [
                    RuntimeKind::Sunshine,
                    RuntimeKind::Moonlight,
                    RuntimeKind::EasyTier,
                ] {
                    set_status(&snap, format!("正在检查 {:?} 更新...", kind));
                    let res = {
                        let eng = eng_arc.read().await;
                        eng.ensure_runtime_if_needed(kind).await
                    };
                    match res {
                        Ok((_, true)) => {
                            any_updated = true;
                            if kind == RuntimeKind::Sunshine {
                                sunshine_updated = true;
                            }
                        }
                        Ok((_, false)) => {}
                        Err(e) => warn!("update check failed for {:?}: {e}", kind),
                    }
                }
                if any_updated {
                    let mut eng = eng_arc.write().await;
                    if let Err(e) = eng.start_services().await {
                        set_error(&snap, format!("更新后重载服务失败: {e}"));
                    } else if sunshine_updated {
                        if let Err(e) = eng
                            .verify_sunshine_or_rollback(SUNSHINE_HEALTH_CHECK_TIMEOUT)
                            .await
                        {
                            set_error(&snap, e.to_string());
                        }
                    }
                }
                if let Ok(mut s) = snap.lock() {
                    s.download_progress = None;
                    s.status_message = Some(if any_updated {
                        "运行时已更新至最新版本".to_string()
                    } else {
                        "所有运行时已是最新".to_string()
                    });
                    s.revision = s.revision.wrapping_add(1);
                }
                refresh_snapshot(&eng_arc, &snap).await;
            });
        }
        BackendCommand::RollbackRuntime(kind) => {
            let mut eng = engine.write().await;
            match RuntimeManager::new(eng.paths.clone()).and_then(|m| m.rollback(kind)) {
                Ok(Some(path)) => {
                    set_status(snapshot, format!("{:?} 已回滚至 {}", kind, path.display()));
                    let _ = eng.start_services().await;
                }
                Ok(None) => set_status(snapshot, format!("{:?} 无可回滚的旧版本", kind)),
                Err(e) => set_error(snapshot, format!("回滚失败: {e}")),
            }
            drop(eng);
            refresh_snapshot(engine, snapshot).await;
        }
        BackendCommand::ConnectDevice {
            device,
            app,
            preset,
        } => {
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            let stream_slot = Arc::clone(active_stream);
            tokio::spawn(async move {
                let name = device.hostname.clone();
                set_status(&snap, format!("正在协商并连接 {name}..."));
                let res = {
                    let eng = eng_arc.read().await;
                    match preset {
                        Some(ref p) => eng.connect_device_with_preset(&device, &app, p).await,
                        None => eng.connect_device(&device, &app).await,
                    }
                };
                match res {
                    Ok(session) => {
                        if let Ok(mut g) = stream_slot.lock() {
                            *g = Some(session);
                        }
                        if let Ok(mut s) = snap.lock() {
                            s.active_stream_device = Some(name.clone());
                            s.last_error = None;
                            s.status_message = Some(format!("已拉起 Moonlight 连接 {name}"));
                            s.revision = s.revision.wrapping_add(1);
                        }
                    }
                    Err(e) => {
                        error!("connect failed: {e}");
                        set_error(&snap, format!("连接 {name} 失败: {e}"));
                    }
                }
            });
        }
        BackendCommand::PairDevice(device) => {
            let eng_arc = Arc::clone(engine);
            let snap = Arc::clone(snapshot);
            tokio::spawn(async move {
                let name = device.hostname.clone();
                set_status(&snap, format!("正在向 {name} 发起一键配对..."));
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
        BackendCommand::OpenPermission(kind) => {
            if let Err(e) = open_permission_pane(&kind) {
                set_error(snapshot, format!("打开系统设置失败: {e}"));
            }
        }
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
            EngineEvent::DownloadProgress(p) => s.download_progress = Some(p),
            EngineEvent::TransferUpdated(rec) => upsert_transfer(&mut s.transfers, rec),
            EngineEvent::StatusMessage(msg) => s.status_message = Some(msg),
        }
        s.revision = s.revision.wrapping_add(1);
    }
}

fn poll_active_stream(
    active_stream: &Arc<Mutex<Option<ActiveStreamSession>>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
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
        if let Ok(mut s) = snapshot.lock() {
            s.active_stream_device = None;
            s.status_message = Some("串流会话已结束".to_string());
            s.revision = s.revision.wrapping_add(1);
        }
    }
}

async fn maybe_schedule_weekly_check(
    engine: &Arc<RwLock<FluxDeskEngine>>,
    tx: &mpsc::UnboundedSender<BackendCommand>,
) {
    let eng = engine.read().await;
    let update_cfg = eng.config.read().unwrap().updates.clone();
    if let Ok(mgr) = RuntimeManager::new(eng.paths.clone()) {
        if mgr.should_check_updates(&update_cfg) {
            let _ = tx.send(BackendCommand::CheckAllUpdates);
        }
    }
}

async fn refresh_snapshot(
    engine: &Arc<RwLock<FluxDeskEngine>>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
) {
    let (mut caps, perms, mut cfg, mut et_peers, et_running, mut devices, needs_slot_fix) = {
        let eng = engine.read().await;
        let (et_peers, devices) = eng.snapshot_discovery();
        let needs_slot_fix = eng.find_conflicting_slot_replacement(&devices).is_some();
        (
            eng.build_local_capabilities(),
            eng.permissions(),
            eng.config.read().unwrap().clone(),
            et_peers,
            eng.easytier_running(),
            devices,
            needs_slot_fix,
        )
    };

    if needs_slot_fix {
        let mut eng = engine.write().await;
        if let Err(err) = eng.resolve_slot_conflict_if_needed(&devices).await {
            warn!("automatic port-slot conflict resolution failed: {err}");
        } else {
            caps = eng.build_local_capabilities();
            cfg = eng.config.read().unwrap().clone();
            let (refreshed_et, refreshed_devs) = eng.snapshot_discovery();
            et_peers = refreshed_et;
            devices = refreshed_devs;
        }
    }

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
