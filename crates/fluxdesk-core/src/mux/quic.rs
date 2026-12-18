use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use fluxdesk_proto::{
    ControlMessage, DeviceIdentity, NodeCapabilities, compute_auth_proof,
    messages::PROTOCOL_VERSION, read_frame, verify_auth_proof, write_frame,
};
use quinn::congestion::BbrConfig;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, MtuDiscoveryConfig, ServerConfig,
    TransportConfig,
};
use socket2::{Domain, Protocol, Socket, Type};
use rustls::pki_types::CertificateDer;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::control::tls::{
    build_rustls_client_config_with_identity, build_rustls_server_config,
    extract_verified_peer_device_id,
};
use crate::control::transfer::{TransferDirection, TransferRecord, TransferStatus};

pub const QUIC_EASYTIER_INITIAL_MTU: u16 = 1200;
pub const QUIC_EASYTIER_MAX_MTU: u16 = 1260;
pub const QUIC_LAN_MAX_MTU: u16 = 1452;

/// Stream priority weights enforcing Control (0) > VideoKeyframe (uni) > Cursor/Clipboard (1) > FileTransfer (2+).
pub const PRIORITY_SIGNALING_AND_INPUT: i32 = 100;
pub const PRIORITY_VIDEO_KEYFRAME: i32 = 90;
pub const PRIORITY_VIDEO_DELTA: i32 = 85;
pub const PRIORITY_CURSOR_AND_CLIPBOARD: i32 = 50;
pub const PRIORITY_FILE_TRANSFER: i32 = 0;

/// Maximum accepted single-keyframe payload size on a unidirectional QUIC stream (16 MiB).
pub const MAX_VIDEO_KEYFRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum share of stream bandwidth budget permitted for background file transfers (20%).
pub const FILE_TRANSFER_BANDWIDTH_RATIO: f64 = 0.20;

/// Path-aware MTU & congestion profile for unified QUIC transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuicPathProfile {
    LanDirect,
    EasyTierTunnel,
}

impl QuicPathProfile {
    pub fn max_udp_payload(self) -> u16 {
        match self {
            Self::LanDirect => QUIC_LAN_MAX_MTU,
            Self::EasyTierTunnel => QUIC_EASYTIER_MAX_MTU,
        }
    }
}

pub fn build_quic_transport_config(profile: QuicPathProfile) -> Result<TransportConfig> {
    let mut transport = TransportConfig::default();
    transport.congestion_controller_factory(Arc::new(BbrConfig::default()));
    transport.initial_mtu(QUIC_EASYTIER_INITIAL_MTU);

    let mut mtu_disc = MtuDiscoveryConfig::default();
    mtu_disc.upper_bound(profile.max_udp_payload());
    transport.mtu_discovery_config(Some(mtu_disc));

    // Cap QUIC datagram queues to absorb a full high-resolution IDR burst (~250-600 KB)
    // without accumulating seconds of stale video frames (bufferbloat).
    let (dg_send_cap, dg_recv_cap) = match profile {
        QuicPathProfile::LanDirect => (1024 * 1024, 1024 * 1024),
        QuicPathProfile::EasyTierTunnel => (512 * 1024, 512 * 1024),
    };
    transport.datagram_receive_buffer_size(Some(dg_recv_cap));
    transport.datagram_send_buffer_size(dg_send_cap);
    transport.keep_alive_interval(Some(Duration::from_secs(2)));
    transport.max_idle_timeout(Some(
        Duration::from_secs(10)
            .try_into()
            .context("invalid QUIC idle timeout")?,
    ));
    Ok(transport)
}

/// Prioritized reliable stream channels on a single `quinn::Connection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ReliableChannelKind {
    /// Stream 0: session signaling, reconfiguration, preemption, discrete key/click events.
    SignalingAndInput = 0,
    /// Stream 1: cursor shape bitmaps, telemetry, and clipboard updates.
    CursorAndClipboard = 1,
    /// Stream 2+: low-priority background chunked file transfers (<= 20% bandwidth quota).
    FileTransfer = 2,
    /// Independent unidirectional stream for reliable, BBR-paced delivery of video keyframes.
    VideoKeyframe = 3,
    /// Independent unidirectional stream for BBR-paced delivery of large WAN delta (P) frames.
    VideoDeltaFrame = 4,
}

impl ReliableChannelKind {
    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(Self::SignalingAndInput),
            1 => Some(Self::CursorAndClipboard),
            2 => Some(Self::FileTransfer),
            3 => Some(Self::VideoKeyframe),
            4 => Some(Self::VideoDeltaFrame),
            _ => None,
        }
    }

    pub fn priority(self) -> i32 {
        match self {
            Self::SignalingAndInput => PRIORITY_SIGNALING_AND_INPUT,
            Self::VideoKeyframe => PRIORITY_VIDEO_KEYFRAME,
            Self::VideoDeltaFrame => PRIORITY_VIDEO_DELTA,
            Self::CursorAndClipboard => PRIORITY_CURSOR_AND_CLIPBOARD,
            Self::FileTransfer => PRIORITY_FILE_TRANSFER,
        }
    }
}

/// Authenticated unified QUIC connection carrying prioritized reliable streams +
/// unreliable media/mouse datagrams over a single UDP socket.
pub struct UnifiedQuicSession {
    pub connection: Connection,
    pub peer_capabilities: NodeCapabilities,
    pub verified_peer_device_id: String,
    pub profile: QuicPathProfile,
    /// Stream 0 (highest priority): signaling & reliable discrete input.
    pub control_send: quinn::SendStream,
    pub control_recv: quinn::RecvStream,
    /// Stream 1 (medium priority): cursor shape bitmaps, clipboard sync, and telemetry.
    pub aux_send: quinn::SendStream,
    pub aux_recv: quinn::RecvStream,
}

impl UnifiedQuicSession {
    pub async fn send_control(&mut self, msg: &ControlMessage) -> Result<()> {
        write_frame(&mut self.control_send, msg).await
    }

    pub async fn recv_control(&mut self) -> Result<ControlMessage> {
        read_frame(&mut self.control_recv).await
    }

    pub async fn send_aux(&mut self, msg: &ControlMessage) -> Result<()> {
        write_frame(&mut self.aux_send, msg).await
    }

    pub async fn recv_aux(&mut self) -> Result<ControlMessage> {
        read_frame(&mut self.aux_recv).await
    }

    /// Open a low-priority Stream 2+ channel for paced background file transfer.
    pub async fn open_file_transfer_stream(&self) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        let (mut send, recv) = self.connection.open_bi().await?;
        let _ = send.set_priority(ReliableChannelKind::FileTransfer.priority());
        send.write_all(&[ReliableChannelKind::FileTransfer as u8]).await?;
        Ok((send, recv))
    }

    pub fn send_media_datagram(&self, payload: Vec<u8>) -> Result<()> {
        self.connection
            .send_datagram(Bytes::from(payload))
            .map_err(|e| anyhow::anyhow!("QUIC send_datagram failed: {e}"))
    }

    pub async fn recv_media_datagram(&self) -> Result<Bytes> {
        self.connection
            .read_datagram()
            .await
            .map_err(|e| anyhow::anyhow!("QUIC read_datagram failed: {e}"))
    }

    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    pub fn max_datagram_size(&self) -> Option<usize> {
        self.connection.max_datagram_size()
    }
}

pub type QuicSessionAcceptHandler = Arc<dyn Fn(UnifiedQuicSession) + Send + Sync>;

/// Single-port UDP QUIC server accepting unified control + media connections with
/// per-path PMTU selection (`1452 B` LAN direct vs `1260 B` EasyTier loopback tunnel).
pub struct QuicServer {
    endpoint: Endpoint,
    listen_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

fn bind_high_throughput_udp_socket(bind_addr: SocketAddr) -> Result<std::net::UdpSocket> {
    let domain = if bind_addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
        .context("failed to create QUIC UDP socket")?;
    // Enlarge OS kernel UDP socket buffers from Windows' 64 KB default to absorb
    // high-resolution keyframe bursts (e.g. 3200x2000 / 4K IDR frames) without kernel drops.
    for size in [4 * 1024 * 1024usize, 2 * 1024 * 1024, 1024 * 1024] {
        if sock.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    for size in [4 * 1024 * 1024usize, 2 * 1024 * 1024, 1024 * 1024] {
        if sock.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    sock.bind(&bind_addr.into())
        .with_context(|| format!("failed to bind QUIC UDP socket on {bind_addr}"))?;
    let std_sock: std::net::UdpSocket = sock.into();
    std_sock.set_nonblocking(true)?;
    Ok(std_sock)
}

impl QuicServer {
    pub async fn start(
        identity: &DeviceIdentity,
        hostname: &str,
        port: u16,
        network_name: String,
        network_secret: String,
        local_caps: Arc<dyn Fn() -> NodeCapabilities + Send + Sync>,
        on_session: QuicSessionAcceptHandler,
    ) -> Result<Self> {
        let mut rustls_srv = build_rustls_server_config(identity, hostname)?;
        rustls_srv.alpn_protocols = vec![b"fluxdesk-v2".to_vec()];
        let quic_tls: Arc<dyn quinn::crypto::ServerConfig> = Arc::new(
            QuicServerConfig::try_from(rustls_srv)
                .map_err(|e| anyhow::anyhow!("failed to build Quinn server TLS config: {e}"))?,
        );

        let mut lan_server_cfg = ServerConfig::with_crypto(Arc::clone(&quic_tls));
        lan_server_cfg.transport_config(Arc::new(build_quic_transport_config(
            QuicPathProfile::LanDirect,
        )?));

        let mut easytier_server_cfg = ServerConfig::with_crypto(quic_tls);
        easytier_server_cfg.transport_config(Arc::new(build_quic_transport_config(
            QuicPathProfile::EasyTierTunnel,
        )?));
        let lan_cfg = Arc::new(lan_server_cfg.clone());
        let easytier_cfg = Arc::new(easytier_server_cfg);

        let bind_addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;
        let udp_sock = bind_high_throughput_udp_socket(bind_addr)?;
        let runtime = quinn::default_runtime()
            .context("failed to locate Tokio runtime for QUIC server endpoint")?;
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(lan_server_cfg),
            udp_sock,
            runtime,
        )
        .with_context(|| format!("failed to bind QUIC UDP port {port}"))?;
        let listen_addr = endpoint.local_addr()?;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let ep_bg = endpoint.clone();
        info!("FluxDesk unified QUIC v2 (mTLS) listening on udp://{listen_addr}");

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    incoming = ep_bg.accept() => {
                        let Some(inc) = incoming else { break; };
                        let is_easytier = inc.remote_address().ip().is_loopback();
                        let profile = if is_easytier {
                            QuicPathProfile::EasyTierTunnel
                        } else {
                            QuicPathProfile::LanDirect
                        };
                        let srv_cfg = if is_easytier {
                            Arc::clone(&easytier_cfg)
                        } else {
                            Arc::clone(&lan_cfg)
                        };
                        let net_name = network_name.clone();
                        let net_secret = network_secret.clone();
                        let caps_fn = Arc::clone(&local_caps);
                        let handler = Arc::clone(&on_session);
                        tokio::spawn(async move {
                            match accept_authenticated_session(
                                inc,
                                srv_cfg,
                                profile,
                                &net_name,
                                &net_secret,
                                caps_fn,
                            )
                            .await
                            {
                                Ok(sess) => handler(sess),
                                Err(err) => warn!("QUIC peer rejected or closed during handshake: {err}"),
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            endpoint,
            listen_addr,
            shutdown_tx: Some(shutdown_tx),
            accept_task: Some(accept_task),
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.endpoint.close(0u32.into(), b"server shutdown");
        if let Some(handle) = self.accept_task.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for QuicServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.endpoint.close(0u32.into(), b"server dropped");
    }
}

fn extract_peer_device_id_from_conn(conn: &Connection) -> Result<String> {
    let any_id = conn
        .peer_identity()
        .context("QUIC peer presented no mTLS identity")?;
    let certs = any_id
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| anyhow::anyhow!("unexpected QUIC peer_identity type"))?;
    extract_verified_peer_device_id(&certs)
}

async fn accept_authenticated_session(
    incoming: quinn::Incoming,
    server_cfg: Arc<ServerConfig>,
    profile: QuicPathProfile,
    network_name: &str,
    network_secret: &str,
    local_caps: Arc<dyn Fn() -> NodeCapabilities + Send + Sync>,
) -> Result<UnifiedQuicSession> {
    let connecting = incoming
        .accept_with(server_cfg)
        .context("failed to accept incoming QUIC with path-specific MTU config")?;
    let conn = connecting.await?;
    let cert_device_id = extract_peer_device_id_from_conn(&conn)?;

    let (mut send0, mut recv0) = conn.accept_bi().await?;
    let mut tag0 = [0u8; 1];
    recv0.read_exact(&mut tag0).await?;
    if ReliableChannelKind::from_u8(tag0[0]) != Some(ReliableChannelKind::SignalingAndInput) {
        bail!("expected QUIC Stream 0 SignalingAndInput channel tag");
    }
    let _ = send0.set_priority(ReliableChannelKind::SignalingAndInput.priority());

    let ControlMessage::Hello {
        protocol_version,
        auth_proof,
        capabilities,
    } = read_frame(&mut recv0).await?
    else {
        bail!("expected ControlMessage::Hello on QUIC Stream 0");
    };

    let cert_matches_claimed = capabilities.device_id == cert_device_id;
    let secret_ok = network_secret.is_empty()
        || verify_auth_proof(&auth_proof, &capabilities.device_id, network_name, network_secret);
    let authed = protocol_version == PROTOCOL_VERSION && cert_matches_claimed && secret_ok;

    write_frame(
        &mut send0,
        &ControlMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            accepted: authed,
            reason: if authed {
                None
            } else if !cert_matches_claimed {
                Some("mTLS Ed25519 certificate does not match claimed device_id".to_string())
            } else {
                Some("QUIC authentication failed or protocol mismatch".to_string())
            },
            capabilities: local_caps(),
        },
    )
    .await?;

    if !authed {
        bail!(
            "unauthenticated QUIC peer claimed={} cert={}",
            capabilities.device_id,
            cert_device_id
        );
    }

    // Accept Stream 1 (Cursor + Clipboard + Telemetry).
    let (aux_send, mut aux_recv) = conn.accept_bi().await?;
    let mut tag1 = [0u8; 1];
    aux_recv.read_exact(&mut tag1).await?;
    if ReliableChannelKind::from_u8(tag1[0]) != Some(ReliableChannelKind::CursorAndClipboard) {
        bail!("expected QUIC Stream 1 CursorAndClipboard channel tag");
    }
    let _ = aux_send.set_priority(ReliableChannelKind::CursorAndClipboard.priority());

    Ok(UnifiedQuicSession {
        connection: conn,
        peer_capabilities: capabilities,
        verified_peer_device_id: cert_device_id,
        profile,
        control_send: send0,
        control_recv: recv0,
        aux_send,
        aux_recv,
    })
}

/// Connect to a remote FluxDesk peer over unified mTLS QUIC (LAN Direct or EasyTier UDP forward).
pub async fn connect_quic_session(
    identity: &DeviceIdentity,
    expected_peer_device_id: Option<String>,
    remote_addr: SocketAddr,
    profile: QuicPathProfile,
    local_caps: NodeCapabilities,
    network_name: &str,
    network_secret: &str,
) -> Result<(Endpoint, UnifiedQuicSession)> {
    let mut rustls_cli = build_rustls_client_config_with_identity(
        identity,
        &local_caps.hostname,
        expected_peer_device_id,
    )?;
    rustls_cli.alpn_protocols = vec![b"fluxdesk-v2".to_vec()];
    let quic_tls = QuicClientConfig::try_from(rustls_cli)
        .map_err(|e| anyhow::anyhow!("failed to build Quinn client TLS config: {e}"))?;

    let mut client_cfg = ClientConfig::new(Arc::new(quic_tls));
    client_cfg.transport_config(Arc::new(build_quic_transport_config(profile)?));

    let udp_sock = bind_high_throughput_udp_socket("0.0.0.0:0".parse()?)?;
    let runtime = quinn::default_runtime()
        .context("failed to locate Tokio runtime for QUIC client endpoint")?;
    let mut endpoint = Endpoint::new(EndpointConfig::default(), None, udp_sock, runtime)?;
    endpoint.set_default_client_config(client_cfg);

    let conn = endpoint
        .connect(remote_addr, "fluxdesk.local")?
        .await
        .with_context(|| format!("QUIC connect to {remote_addr} failed"))?;
    let cert_device_id = extract_peer_device_id_from_conn(&conn)?;

    // Open Stream 0: SignalingAndInput (priority 100).
    let (mut send0, mut recv0) = conn.open_bi().await?;
    let _ = send0.set_priority(ReliableChannelKind::SignalingAndInput.priority());
    send0
        .write_all(&[ReliableChannelKind::SignalingAndInput as u8])
        .await?;

    let auth_proof = compute_auth_proof(&local_caps.device_id, network_name, network_secret);
    write_frame(
        &mut send0,
        &ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            auth_proof,
            capabilities: local_caps,
        },
    )
    .await?;

    let ControlMessage::HelloAck {
        accepted,
        reason,
        capabilities,
        ..
    } = read_frame(&mut recv0).await?
    else {
        bail!("expected HelloAck on QUIC Stream 0");
    };

    if !accepted {
        bail!(
            "QUIC handshake rejected: {}",
            reason.unwrap_or_else(|| "unknown reason".to_string())
        );
    }
    if capabilities.device_id != cert_device_id {
        bail!(
            "remote HelloAck device_id {} does not match mTLS certificate {}",
            capabilities.device_id,
            cert_device_id
        );
    }

    // Open Stream 1: CursorAndClipboard (priority 50).
    let (mut aux_send, aux_recv) = conn.open_bi().await?;
    let _ = aux_send.set_priority(ReliableChannelKind::CursorAndClipboard.priority());
    aux_send
        .write_all(&[ReliableChannelKind::CursorAndClipboard as u8])
        .await?;

    Ok((
        endpoint,
        UnifiedQuicSession {
            connection: conn,
            peer_capabilities: capabilities,
            verified_peer_device_id: cert_device_id,
            profile,
            control_send: send0,
            control_recv: recv0,
            aux_send,
            aux_recv,
        },
    ))
}

/// Send a file over low-priority QUIC Stream 2+ paced to at most 20% of `stream_budget_kbps`
/// so bulk file transfers never starve real-time video datagrams.
pub async fn send_file_over_quic<F>(
    session: &UnifiedQuicSession,
    file_path: &Path,
    peer_name: &str,
    stream_budget_kbps: u32,
    on_progress: F,
) -> Result<TransferRecord>
where
    F: FnMut(TransferRecord),
{
    send_file_on_quic_conn(
        &session.connection,
        file_path,
        peer_name,
        stream_budget_kbps,
        on_progress,
    )
    .await
}

/// Send a file over a `quinn::Connection` using low-priority Stream 2+ paced to <= 20% link budget.
pub async fn send_file_on_quic_conn<F>(
    conn: &Connection,
    file_path: &Path,
    peer_name: &str,
    stream_budget_kbps: u32,
    mut on_progress: F,
) -> Result<TransferRecord>
where
    F: FnMut(TransferRecord),
{
    let metadata = tokio::fs::metadata(file_path)
        .await
        .with_context(|| format!("failed to stat {}", file_path.display()))?;
    let total_bytes = metadata.len();
    let file_name = file_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unnamed.bin".to_string());

    let mut hasher = Sha256::new();
    {
        let mut f = tokio::fs::File::open(file_path).await?;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    }
    let sha256 = hex::encode(hasher.finalize());
    let transfer_id = uuid::Uuid::new_v4().to_string();

    let (mut send, mut recv) = conn.open_bi().await?;
    let _ = send.set_priority(ReliableChannelKind::FileTransfer.priority());
    send.write_all(&[ReliableChannelKind::FileTransfer as u8]).await?;
    write_frame(
        &mut send,
        &ControlMessage::FileOffer {
            transfer_id: transfer_id.clone(),
            file_name: file_name.clone(),
            total_bytes,
            sha256: sha256.clone(),
        },
    )
    .await?;

    let ControlMessage::FileAccept {
        accepted, reason, ..
    } = read_frame(&mut recv).await?
    else {
        bail!("expected FileAccept on QUIC Stream 2+");
    };
    if !accepted {
        bail!(
            "peer rejected file transfer: {}",
            reason.unwrap_or_else(|| "declined".to_string())
        );
    }

    // Enforce <= 20% of link budget (floor 512 KB/s so small LAN files stay snappy).
    let max_bytes_per_sec = ((f64::from(stream_budget_kbps.max(4_000)) * 1000.0 / 8.0)
        * FILE_TRANSFER_BANDWIDTH_RATIO)
        .max(512.0 * 1024.0);

    let mut f = tokio::fs::File::open(file_path).await?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut offset = 0u64;
    let started = Instant::now();

    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        write_frame(
            &mut send,
            &ControlMessage::FileChunk {
                transfer_id: transfer_id.clone(),
                offset,
                data: buf[..n].to_vec(),
            },
        )
        .await?;
        offset += n as u64;

        let expected_secs = (offset as f64) / max_bytes_per_sec;
        let elapsed_secs = started.elapsed().as_secs_f64();
        if expected_secs > elapsed_secs {
            tokio::time::sleep(Duration::from_secs_f64(expected_secs - elapsed_secs)).await;
        }

        on_progress(TransferRecord {
            transfer_id: transfer_id.clone(),
            direction: TransferDirection::Send,
            peer_name: peer_name.to_string(),
            file_name: file_name.clone(),
            total_bytes,
            transferred_bytes: offset,
            status: TransferStatus::InProgress,
        });
    }

    write_frame(
        &mut send,
        &ControlMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            verified: true,
            error: None,
        },
    )
    .await?;

    let ControlMessage::FileComplete {
        verified, error, ..
    } = read_frame(&mut recv).await?
    else {
        bail!("expected FileComplete ack on QUIC Stream 2+");
    };

    let record = TransferRecord {
        transfer_id,
        direction: TransferDirection::Send,
        peer_name: peer_name.to_string(),
        file_name,
        total_bytes,
        transferred_bytes: offset,
        status: if verified {
            TransferStatus::Verified
        } else {
            TransferStatus::Failed(error.clone().unwrap_or_else(|| "checksum mismatch".to_string()))
        },
    };
    on_progress(record.clone());
    if !verified {
        bail!(
            "remote SHA-256 verification failed: {}",
            error.unwrap_or_else(|| "mismatch".to_string())
        );
    }
    Ok(record)
}

/// Receive a single file transfer stream opened on QUIC Stream 2+ and verify SHA-256.
pub async fn receive_file_over_quic<F>(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    receive_dir: &Path,
    peer_name: &str,
    mut on_progress: F,
) -> Result<TransferRecord>
where
    F: FnMut(TransferRecord),
{
    let ControlMessage::FileOffer {
        transfer_id,
        file_name,
        total_bytes,
        sha256,
    } = read_frame(&mut recv).await?
    else {
        bail!("expected FileOffer on QUIC Stream 2+");
    };

    tokio::fs::create_dir_all(receive_dir).await?;
    let safe_name = Path::new(&file_name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "received.bin".to_string());
    let dest_path = receive_dir.join(&safe_name);

    write_frame(
        &mut send,
        &ControlMessage::FileAccept {
            transfer_id: transfer_id.clone(),
            accepted: true,
            reason: None,
        },
    )
    .await?;

    let mut file = tokio::fs::File::create(&dest_path).await?;
    let mut hasher = Sha256::new();
    let mut received = 0u64;

    loop {
        match read_frame(&mut recv).await? {
            ControlMessage::FileChunk { data, .. } => {
                file.write_all(&data).await?;
                hasher.update(&data);
                received += data.len() as u64;
                on_progress(TransferRecord {
                    transfer_id: transfer_id.clone(),
                    direction: TransferDirection::Receive,
                    peer_name: peer_name.to_string(),
                    file_name: safe_name.clone(),
                    total_bytes,
                    transferred_bytes: received,
                    status: TransferStatus::InProgress,
                });
            }
            ControlMessage::FileComplete { .. } => break,
            other => bail!("unexpected frame on QUIC file stream: {other:?}"),
        }
    }
    file.flush().await?;
    let actual_sha = hex::encode(hasher.finalize());
    let verified = actual_sha.eq_ignore_ascii_case(&sha256);

    write_frame(
        &mut send,
        &ControlMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            verified,
            error: if verified {
                None
            } else {
                Some("SHA-256 checksum mismatch".to_string())
            },
        },
    )
    .await?;

    let record = TransferRecord {
        transfer_id,
        direction: TransferDirection::Receive,
        peer_name: peer_name.to_string(),
        file_name: safe_name,
        total_bytes,
        transferred_bytes: received,
        status: if verified {
            TransferStatus::Verified
        } else {
            TransferStatus::Failed("SHA-256 checksum mismatch".to_string())
        },
    };
    on_progress(record.clone());
    Ok(record)
}

/// Decoded video frame (keyframe or large WAN delta frame) delivered over an independent
/// unidirectional QUIC stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniVideoKeyframe {
    pub session_epoch: u32,
    pub frame_id: u32,
    pub capture_ts_us: u32,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// Send an encoded video frame (IDR keyframe or large WAN P-frame) on its own unidirectional
/// QUIC stream so BBR pacing and selective ACK guarantee intact arrival without UDP burst drops.
pub async fn send_video_frame_uni(
    conn: &Connection,
    session_epoch: u32,
    frame_id: u32,
    capture_ts_us: u32,
    is_keyframe: bool,
    payload: &[u8],
) -> Result<()> {
    send_video_frame_uni_cancellable(
        conn,
        session_epoch,
        frame_id,
        capture_ts_us,
        is_keyframe,
        payload,
        None,
    )
    .await
}

/// Send an encoded video frame on an independent unidirectional QUIC stream with optional
/// cancellation. When cancelled (because a newer IDR supersedes an in-flight stream), immediately
/// resets the QUIC stream so obsolete bytes stop consuming tunnel bandwidth.
pub async fn send_video_frame_uni_cancellable(
    conn: &Connection,
    session_epoch: u32,
    frame_id: u32,
    capture_ts_us: u32,
    is_keyframe: bool,
    payload: &[u8],
    mut cancel_rx: Option<oneshot::Receiver<()>>,
) -> Result<()> {
    if payload.is_empty() || payload.len() > MAX_VIDEO_KEYFRAME_BYTES {
        bail!(
            "invalid video uni-stream payload length {} (max {})",
            payload.len(),
            MAX_VIDEO_KEYFRAME_BYTES
        );
    }
    let kind = if is_keyframe {
        ReliableChannelKind::VideoKeyframe
    } else {
        ReliableChannelKind::VideoDeltaFrame
    };
    let mut send = conn.open_uni().await?;
    let _ = send.set_priority(kind.priority());
    let mut hdr = [0u8; 17];
    hdr[0] = kind as u8;
    hdr[1..5].copy_from_slice(&session_epoch.to_le_bytes());
    hdr[5..9].copy_from_slice(&frame_id.to_le_bytes());
    hdr[9..13].copy_from_slice(&capture_ts_us.to_le_bytes());
    hdr[13..17].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    send.write_all(&hdr).await?;

    const CHUNK_SIZE: usize = 16 * 1024;
    for chunk in payload.chunks(CHUNK_SIZE) {
        if let Some(rx) = cancel_rx.as_mut() {
            tokio::select! {
                biased;
                _ = &mut *rx => {
                    let _ = send.reset(quinn::VarInt::from_u32(1));
                    return Ok(());
                }
                res = send.write_all(chunk) => {
                    res?;
                }
            }
        } else {
            send.write_all(chunk).await?;
        }
    }
    send.finish()?;
    Ok(())
}

/// Send an encoded video keyframe on its own unidirectional QUIC stream (priority 90).
pub async fn send_video_keyframe_uni(
    conn: &Connection,
    session_epoch: u32,
    frame_id: u32,
    capture_ts_us: u32,
    payload: &[u8],
) -> Result<()> {
    send_video_frame_uni(conn, session_epoch, frame_id, capture_ts_us, true, payload).await
}

/// Read a single video frame (keyframe or large delta frame) from an accepted unidirectional QUIC stream.
pub async fn recv_video_keyframe_uni(mut recv: quinn::RecvStream) -> Result<UniVideoKeyframe> {
    let mut hdr = [0u8; 17];
    recv.read_exact(&mut hdr).await?;
    let is_keyframe = match ReliableChannelKind::from_u8(hdr[0]) {
        Some(ReliableChannelKind::VideoKeyframe) => true,
        Some(ReliableChannelKind::VideoDeltaFrame) => false,
        _ => bail!("unexpected uni stream channel tag {}", hdr[0]),
    };
    let session_epoch = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    let frame_id = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]);
    let capture_ts_us = u32::from_le_bytes([hdr[9], hdr[10], hdr[11], hdr[12]]);
    let payload_len = u32::from_le_bytes([hdr[13], hdr[14], hdr[15], hdr[16]]) as usize;
    if payload_len == 0 || payload_len > MAX_VIDEO_KEYFRAME_BYTES {
        bail!(
            "invalid uni video payload length {payload_len} (max {MAX_VIDEO_KEYFRAME_BYTES})"
        );
    }
    let mut data = vec![0u8; payload_len];
    recv.read_exact(&mut data).await?;
    Ok(UniVideoKeyframe {
        session_epoch,
        frame_id,
        capture_ts_us,
        is_keyframe,
        data,
    })
}

#[cfg(test)]
mod tests {
    use fluxdesk_media::{EASYTIER_SAFE_PAYLOAD_BYTES, FrameReassembler, MediaPacketizer};
    use fluxdesk_proto::{DEFAULT_QUIC_PORT, MediaCapabilities, OsKind, RuntimeVersions};

    use super::*;

    fn test_caps(device_id: &str) -> NodeCapabilities {
        NodeCapabilities {
            device_id: device_id.to_string(),
            hostname: "quic-test".to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            quic_port: DEFAULT_QUIC_PORT,
            host_enabled: true,
            virtual_display_supported: false,
            displays: vec![],
            media: MediaCapabilities::default(),
            lan_addrs: vec![],
            versions: RuntimeVersions::default(),
        }
    }

    #[tokio::test]
    async fn unified_quic_carries_control_streams_and_fec_media_datagrams() {
        let host_id = DeviceIdentity::generate();
        let client_id = DeviceIdentity::generate();
        let host_caps = test_caps(host_id.device_id());
        let client_caps = test_caps(client_id.device_id());

        let (tx, rx) = oneshot::channel::<UnifiedQuicSession>();
        let tx = Arc::new(std::sync::Mutex::new(Some(tx)));

        let srv = QuicServer::start(
            &host_id,
            "host-quic",
            0,
            "flux-net".to_string(),
            "top-secret".to_string(),
            Arc::new(move || host_caps.clone()),
            Arc::new(move |sess| {
                if let Some(ch) = tx.lock().unwrap().take() {
                    let _ = ch.send(sess);
                }
            }),
        )
        .await
        .expect("start QuicServer");

        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());
        let (_ep, mut cli_sess) = connect_quic_session(
            &client_id,
            Some(host_id.device_id().to_string()),
            addr,
            QuicPathProfile::EasyTierTunnel,
            client_caps,
            "flux-net",
            "top-secret",
        )
        .await
        .expect("connect_quic_session");

        let mut host_sess = rx.await.expect("host accepted session");
        assert_eq!(host_sess.profile, QuicPathProfile::EasyTierTunnel);
        assert_eq!(host_sess.verified_peer_device_id, client_id.device_id());

        // Verify Stream 0 (signaling) and Stream 1 (aux/cursor) independently.
        cli_sess
            .send_control(&ControlMessage::Ping {
                nonce: 42,
                sent_at_ms: 100,
            })
            .await
            .unwrap();
        let msg = host_sess.recv_control().await.unwrap();
        assert!(matches!(msg, ControlMessage::Ping { nonce: 42, .. }));

        host_sess
            .send_aux(&ControlMessage::Telemetry(Default::default()))
            .await
            .unwrap();
        let aux_msg = cli_sess.recv_aux().await.unwrap();
        assert!(matches!(aux_msg, ControlMessage::Telemetry(_)));

        // Verify Stream 2+ paced file transfer over the SAME QUIC connection.
        let tmp_dir = std::env::temp_dir().join(format!("fluxdesk-qft-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let src_file = tmp_dir.join("hello.bin");
        std::fs::write(&src_file, b"fluxdesk-quic-file-transfer-payload").unwrap();
        let recv_dir = tmp_dir.join("recv");
        let host_conn = host_sess.connection.clone();
        let recv_dir_bg = recv_dir.clone();
        let recv_task = tokio::spawn(async move {
            let (s, mut r) = host_conn.accept_bi().await.unwrap();
            let mut tag = [0u8; 1];
            r.read_exact(&mut tag).await.unwrap();
            assert_eq!(tag[0], ReliableChannelKind::FileTransfer as u8);
            receive_file_over_quic(s, r, &recv_dir_bg, "client", |_| {})
                .await
                .unwrap()
        });
        let send_rec = send_file_over_quic(&cli_sess, &src_file, "host", 25_000, |_| {})
            .await
            .unwrap();
        let recv_rec = recv_task.await.unwrap();
        assert_eq!(send_rec.status, TransferStatus::Verified);
        assert_eq!(recv_rec.status, TransferStatus::Verified);
        assert_eq!(
            std::fs::read(recv_dir.join("hello.bin")).unwrap(),
            b"fluxdesk-quic-file-transfer-payload"
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);

        // Verify media datagrams with RS-FEC recovery over EasyTier-safe payload sizing.
        let mut pkt = MediaPacketizer::new(EASYTIER_SAFE_PAYLOAD_BYTES);
        pkt.set_session_epoch(1);
        let payload: Vec<u8> = (0..6_000).map(|i| (i % 251) as u8).collect();
        let shards = pkt.packetize_video_frame(&payload, true, 999, 0.0).unwrap();
        for (idx, shard) in shards.into_iter().enumerate() {
            if idx == 1 {
                continue; // Drop 1 shard to verify live FEC recovery over QUIC datagrams
            }
            host_sess.send_media_datagram(shard).unwrap();
        }

        let mut reassembler = FrameReassembler::new(1);
        let assembled = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let dg = cli_sess.recv_media_datagram().await.unwrap();
                if let Some(frame) = reassembler.push_datagram(&dg).unwrap() {
                    break frame;
                }
            }
        })
        .await
        .expect("timed out waiting for FEC frame over QUIC");

        assert!(assembled.recovered_via_fec);
        assert_eq!(assembled.data, payload);

        srv.shutdown().await;
    }
}
