use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use fluxdesk_platform::ManagedChild;
use fluxdesk_proto::{ControlMessage, NodeCapabilities, StreamRequestSpec, SunshinePortSet};
use tokio::sync::{mpsc, oneshot};

use crate::config::{AppConfig, StreamPreset, TransportMode};
use crate::control::{
    ControlClient, TransferRecord, send_file_over_control, spawn_clipboard_watcher,
};
use crate::discovery::DeviceSnapshot;
use crate::mux::MuxClientGuard;
use crate::runtime::MoonlightAdapter;
use crate::transport::{ForwardSessionGuard, PortForwardBackend};

#[derive(Debug, Clone)]
pub struct PendingPairRequest {
    pub request_id: String,
    pub controller_name: String,
    pub pin: String,
}

/// Holds live resources for an active remote desktop session and enforces RAII teardown.
pub struct ActiveStreamSession {
    pub device_name: String,
    pub session_id: String,
    child: ManagedChild,
    _ctrl_guard: ForwardSessionGuard,
    _stream_guard: ForwardSessionGuard,
    _mux_guard: MuxClientGuard,
    clipboard_task: Option<tokio::task::JoinHandle<()>>,
    control_task: Option<tokio::task::JoinHandle<()>>,
    end_tx: Option<oneshot::Sender<()>>,
    active_sessions: Arc<Mutex<usize>>,
}

impl ActiveStreamSession {
    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

impl Drop for ActiveStreamSession {
    fn drop(&mut self) {
        if let Some(tx) = self.end_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.clipboard_task.take() {
            task.abort();
        }
        if let Some(task) = self.control_task.take() {
            task.abort();
        }
        self.child.stop();
        if let Ok(mut count) = self.active_sessions.lock() {
            *count = count.saturating_sub(1);
        }
    }
}

pub async fn pair_with_peer(
    device: &DeviceSnapshot,
    cfg: &AppConfig,
    local_caps: NodeCapabilities,
    moonlight: &MoonlightAdapter,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
) -> Result<()> {
    let (_ctrl_guard, ctrl_addr) = open_control_channel(device, forward_backend.clone())?;
    let mut client = ControlClient::connect(
        &ctrl_addr,
        local_caps.clone(),
        &cfg.easytier.network_name,
        &cfg.easytier.network_secret,
    )
    .await?;
    let real_base_port = client.peer_capabilities.sunshine_base_port;
    let peer_mux_port = client.peer_capabilities.mux_port;

    let (_stream_guard, _mux_guard, moonlight_target, _) = open_stream_channel(
        device,
        real_base_port,
        peer_mux_port,
        cfg.host.transport_mode,
        forward_backend,
    )
    .await?;

    let pin = format!("{:04}", rand::random::<u16>() % 10000);
    let mut pair_child = moonlight.spawn_pair(&moonlight_target, &pin)?;
    tokio::time::sleep(Duration::from_millis(600)).await;

    let req_id = uuid::Uuid::new_v4().to_string();
    client
        .request_pair(req_id, local_caps.device_id, local_caps.hostname, pin)
        .await?;

    let wait_res = tokio::task::spawn_blocking(move || {
        pair_child.wait_with_timeout(Duration::from_secs(12))
    })
    .await??;

    match wait_res {
        Some(status) if status.success() => Ok(()),
        Some(status) => bail!("moonlight pair exited with status {status}"),
        None => bail!("timed out waiting for moonlight pair to finalize certificate"),
    }
}

pub async fn start_stream_session(
    device: &DeviceSnapshot,
    target_app: &str,
    cfg: &AppConfig,
    preset: &StreamPreset,
    local_caps: NodeCapabilities,
    moonlight: &MoonlightAdapter,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
    active_sessions: Arc<Mutex<usize>>,
) -> Result<ActiveStreamSession> {
    let (ctrl_guard, ctrl_addr) = open_control_channel(device, forward_backend.clone())?;
    let mut client = ControlClient::connect(
        &ctrl_addr,
        local_caps.clone(),
        &cfg.easytier.network_name,
        &cfg.easytier.network_secret,
    )
    .await?;

    let session_id = uuid::Uuid::new_v4().to_string();
    client
        .send_message(&ControlMessage::PrepareStream {
            session_id: session_id.clone(),
            spec: StreamRequestSpec {
                target_app: target_app.to_string(),
                width: preset.width,
                height: preset.height,
                fps: Some(preset.fps),
                use_virtual_display: cfg.host.auto_virtual_display,
                enable_clipboard_sync: preset.clipboard_sync,
            },
        })
        .await?;

    let (real_base_port, resolved_app) = match client.recv_message().await? {
        ControlMessage::StreamReady {
            sunshine_base_port,
            target_app,
            ..
        } => (sunshine_base_port, target_app),
        ControlMessage::StreamFailed { reason, .. } => {
            bail!("remote host failed to prepare stream: {reason}");
        }
        _ => (
            client.peer_capabilities.sunshine_base_port,
            target_app.to_string(),
        ),
    };

    let peer_mux_port = client.peer_capabilities.mux_port;
    let (stream_guard, mux_guard, host_port, is_wan) = open_stream_channel(
        device,
        real_base_port,
        peer_mux_port,
        cfg.host.transport_mode,
        forward_backend,
    )
    .await?;
    let child = moonlight.spawn_stream(&host_port, &resolved_app, preset, is_wan)?;

    if let Ok(mut count) = active_sessions.lock() {
        *count += 1;
    }

    let (end_tx, mut end_rx) = oneshot::channel::<()>();
    let (clip_tx, mut clip_rx) = mpsc::unbounded_channel();
    let clipboard_task = if preset.clipboard_sync {
        Some(spawn_clipboard_watcher(local_caps.device_id, clip_tx))
    } else {
        None
    };

    let sid_bg = session_id.clone();
    let control_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut end_rx => {
                    let _ = client.send_message(&ControlMessage::EndStream { session_id: sid_bg }).await;
                    break;
                }
                Some(payload) = clip_rx.recv() => {
                    if client.send_message(&ControlMessage::ClipboardUpdate {
                        session_id: sid_bg.clone(),
                        payload,
                    }).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    Ok(ActiveStreamSession {
        device_name: device.hostname.clone(),
        session_id,
        child,
        _ctrl_guard: ctrl_guard,
        _stream_guard: stream_guard,
        _mux_guard: mux_guard,
        clipboard_task,
        control_task: Some(control_task),
        end_tx: Some(end_tx),
        active_sessions,
    })
}

pub async fn send_file_to_peer<F>(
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
    let (_ctrl_guard, ctrl_addr) = open_control_channel(device, forward_backend)?;
    let mut client = ControlClient::connect(
        &ctrl_addr,
        local_caps,
        &cfg.easytier.network_name,
        &cfg.easytier.network_secret,
    )
    .await?;
    send_file_over_control(&mut client, file_path, &device.hostname, on_progress).await
}

fn open_control_channel(
    device: &DeviceSnapshot,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
) -> Result<(ForwardSessionGuard, String)> {
    if let Some(lan_ip) = &device.lan_ipv4 {
        return Ok((
            ForwardSessionGuard::empty(),
            format!("{lan_ip}:{}", device.control_port),
        ));
    }
    let Some(vip) = &device.virtual_ipv4 else {
        bail!("device {} has no reachable address", device.hostname);
    };
    let backend = forward_backend.context("EasyTier is not running")?;
    ForwardSessionGuard::open_single_tcp(backend, vip, device.control_port)
}

async fn open_stream_channel(
    device: &DeviceSnapshot,
    remote_base_port: u16,
    remote_mux_port: u16,
    mode: TransportMode,
    forward_backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
) -> Result<(ForwardSessionGuard, MuxClientGuard, String, bool)> {
    let local_ports = SunshinePortSet::from_base(remote_base_port)
        .ok_or_else(|| anyhow::anyhow!("invalid remote Sunshine base port {remote_base_port}"))?;

    // 1. Direct LAN path (either direct 7-port or v1.5 single-port Direct QUIC)
    if let Some(lan_ip) = &device.lan_ipv4 {
        if mode == TransportMode::DirectQuicMux && remote_mux_port > 0 {
            let ip: IpAddr = lan_ip
                .parse()
                .with_context(|| format!("invalid peer LAN IP {lan_ip}"))?;
            let quic_addr = SocketAddr::new(ip, remote_mux_port.saturating_add(1));
            let mux = MuxClientGuard::start_quic(local_ports, quic_addr).await?;
            return Ok((
                ForwardSessionGuard::empty(),
                mux,
                format!("127.0.0.1:{remote_base_port}"),
                false,
            ));
        }
        return Ok((
            ForwardSessionGuard::empty(),
            MuxClientGuard::None,
            format!("{lan_ip}:{remote_base_port}"),
            false,
        ));
    }

    // 2. EasyTier WAN tunnel path
    let Some(vip) = &device.virtual_ipv4 else {
        bail!("device {} has no reachable LAN or virtual IP", device.hostname);
    };
    let backend = forward_backend.context("EasyTier is not running")?;

    let use_single_port_mux = matches!(
        mode,
        TransportMode::EasyTierSinglePortMux | TransportMode::Auto
    ) && remote_mux_port > 0;

    if use_single_port_mux {
        match ForwardSessionGuard::open_single_mux_pair(Arc::clone(&backend), vip, remote_mux_port)
        {
            Ok((guard, local_tcp, local_udp)) => {
                match MuxClientGuard::start_lightweight(local_ports, local_tcp, local_udp).await {
                    Ok(mux) => {
                        return Ok((
                            guard,
                            mux,
                            format!("127.0.0.1:{remote_base_port}"),
                            true,
                        ));
                    }
                    Err(err) => {
                        if mode == TransportMode::EasyTierSinglePortMux {
                            return Err(err);
                        }
                        tracing::warn!(
                            "single-port mux bind failed ({err}); falling back to EasyTier 7-port forward"
                        );
                    }
                }
            }
            Err(err) => {
                if mode == TransportMode::EasyTierSinglePortMux {
                    return Err(err);
                }
                tracing::warn!(
                    "single-port EasyTier forward failed ({err}); falling back to 7-port forward"
                );
            }
        }
    }

    let (guard, endpoint) =
        ForwardSessionGuard::open_sunshine_block(backend, vip, remote_base_port)?;
    Ok((
        guard,
        MuxClientGuard::None,
        endpoint.moonlight_host_port,
        endpoint.is_wan_tunnel,
    ))
}
