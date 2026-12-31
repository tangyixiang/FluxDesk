use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use fluxdesk_proto::{
    ControlMessage, DeviceIdentity, NodeCapabilities, compute_auth_proof,
    messages::PROTOCOL_VERSION, read_frame, verify_auth_proof, write_frame,
};
use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use tracing::{info, warn};

use crate::control::tls::{
    build_rustls_client_config_with_identity, build_rustls_server_config,
    extract_verified_peer_device_id,
};
use crate::control::transfer::{TransferDirection, TransferRecord, TransferStatus};

/// Maximum share of stream bandwidth budget permitted for background file transfers (20%).
pub const FILE_TRANSFER_BANDWIDTH_RATIO: f64 = 0.20;

const CONTROL_TCP_KEEPALIVE_TIME: Duration = Duration::from_secs(10);
const CONTROL_TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3);

/// Enable TCP_NODELAY and OS TCP keepalive so silent peer power-off or link blackholes
/// are surfaced promptly instead of leaving half-open sockets wedged for hours.
fn configure_control_tcp_socket(tcp: &TcpStream) {
    let _ = tcp.set_nodelay(true);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(CONTROL_TCP_KEEPALIVE_TIME)
        .with_interval(CONTROL_TCP_KEEPALIVE_INTERVAL);
    let _ = socket2::SockRef::from(tcp).set_tcp_keepalive(&keepalive);
}

/// Authenticated mTLS-TCP v4 control session (`TCP_NODELAY = true`).
/// Carries signaling, reliable keyboard/mouse clicks, cursor shapes, clipboard sync, and telemetry.
pub struct ControlSession {
    pub peer_addr: SocketAddr,
    pub peer_capabilities: NodeCapabilities,
    pub verified_peer_device_id: String,
    pub is_wan_tunnel: bool,
    pub reader: ReadHalf<TlsStream<TcpStream>>,
    pub writer: WriteHalf<TlsStream<TcpStream>>,
}

impl ControlSession {
    pub async fn send_control(&mut self, msg: &ControlMessage) -> Result<()> {
        write_frame(&mut self.writer, msg).await
    }

    pub async fn recv_control(&mut self) -> Result<ControlMessage> {
        read_frame(&mut self.reader).await
    }

    pub fn into_split(
        self,
    ) -> (
        ReadHalf<TlsStream<TcpStream>>,
        WriteHalf<TlsStream<TcpStream>>,
        SocketAddr,
        NodeCapabilities,
        String,
        bool,
    ) {
        (
            self.reader,
            self.writer,
            self.peer_addr,
            self.peer_capabilities,
            self.verified_peer_device_id,
            self.is_wan_tunnel,
        )
    }
}

pub type ControlSessionAcceptHandler = Arc<dyn Fn(ControlSession) + Send + Sync>;

/// mTLS-TCP v4 control server bound on `0.0.0.0:<port>`.
pub struct ControlServer {
    listen_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl ControlServer {
    pub async fn start(
        identity: &DeviceIdentity,
        hostname: &str,
        port: u16,
        network_name: String,
        network_secret: String,
        local_caps: Arc<dyn Fn() -> NodeCapabilities + Send + Sync>,
        on_session: ControlSessionAcceptHandler,
    ) -> Result<Self> {
        let mut rustls_srv = build_rustls_server_config(identity, hostname)?;
        rustls_srv.alpn_protocols = vec![b"fluxdesk-v4".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(rustls_srv));

        let bind_addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;
        let listener = TcpListener::bind(bind_addr)
            .await
            .with_context(|| format!("failed to bind mTLS-TCP control server on {bind_addr}"))?;
        let listen_addr = listener.local_addr()?;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        info!("FluxDesk v4 control plane (mTLS-TCP) listening on tcp://{listen_addr}");

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => {
                        let Ok((tcp, peer_addr)) = res else {
                            continue;
                        };
                        configure_control_tcp_socket(&tcp);
                        let is_wan = peer_addr.ip().is_loopback();
                        let acceptor = acceptor.clone();
                        let net_name = network_name.clone();
                        let net_secret = network_secret.clone();
                        let caps_fn = Arc::clone(&local_caps);
                        let handler = Arc::clone(&on_session);
                        tokio::spawn(async move {
                            match accept_authenticated_tcp(
                                tcp,
                                peer_addr,
                                is_wan,
                                acceptor,
                                &net_name,
                                &net_secret,
                                caps_fn,
                            )
                            .await
                            {
                                Ok(sess) => handler(sess),
                                Err(err) => warn!(
                                    "mTLS-TCP peer {peer_addr} rejected or closed during handshake: {err:#}"
                                ),
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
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
        if let Some(handle) = self.accept_task.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

fn is_private_lan_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

async fn accept_authenticated_tcp(
    tcp: TcpStream,
    peer_addr: SocketAddr,
    is_wan_tunnel: bool,
    acceptor: TlsAcceptor,
    network_name: &str,
    network_secret: &str,
    local_caps: Arc<dyn Fn() -> NodeCapabilities + Send + Sync>,
) -> Result<ControlSession> {
    let tls_stream = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp))
        .await
        .context("mTLS-TCP server handshake timed out")??;
    let cert_device_id = {
        let (_, conn) = tls_stream.get_ref();
        let certs = conn
            .peer_certificates()
            .context("mTLS-TCP client presented no certificate")?;
        extract_verified_peer_device_id(certs)?
    };

    let (mut reader, mut writer) = tokio::io::split(TlsStream::Server(tls_stream));
    let ControlMessage::Hello {
        protocol_version,
        auth_proof,
        capabilities,
    } = read_frame(&mut reader).await?
    else {
        bail!("expected ControlMessage::Hello on mTLS-TCP control channel");
    };

    let cert_matches_claimed = capabilities.device_id == cert_device_id;
    // EasyTier mesh secret guards EasyTier/WAN tunnels; direct private LAN peers authenticate
    // via mTLS Ed25519 certificate (+ pairing gate when enabled) so one side having EasyTier
    // configured never blocks local LAN connections from a peer without EasyTier configured.
    let direct_lan = !is_wan_tunnel && is_private_lan_ip(peer_addr.ip());
    let secret_ok = direct_lan
        || network_secret.is_empty()
        || verify_auth_proof(&auth_proof, &capabilities.device_id, network_name, network_secret);
    let authed = protocol_version == PROTOCOL_VERSION && cert_matches_claimed && secret_ok;

    write_frame(
        &mut writer,
        &ControlMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            accepted: authed,
            reason: if authed {
                None
            } else if !cert_matches_claimed {
                Some("mTLS Ed25519 certificate does not match claimed device_id".to_string())
            } else if protocol_version != PROTOCOL_VERSION {
                Some(format!(
                    "protocol version mismatch: peer v{protocol_version}, host v{PROTOCOL_VERSION}"
                ))
            } else {
                Some("EasyTier 网络密钥不匹配，请检查两端网络名称与密钥".to_string())
            },
            capabilities: local_caps(),
        },
    )
    .await?;

    if !authed {
        bail!(
            "unauthenticated mTLS-TCP peer claimed={} cert={} proto={}",
            capabilities.device_id,
            cert_device_id,
            protocol_version
        );
    }

    Ok(ControlSession {
        peer_addr,
        peer_capabilities: capabilities,
        verified_peer_device_id: cert_device_id,
        is_wan_tunnel,
        reader,
        writer,
    })
}

/// Connect to a remote FluxDesk v4 host over mTLS-TCP (`TCP_NODELAY = true`).
pub async fn connect_control_session(
    identity: &DeviceIdentity,
    expected_peer_device_id: Option<String>,
    remote_addr: SocketAddr,
    is_wan_tunnel: bool,
    local_caps: NodeCapabilities,
    network_name: &str,
    network_secret: &str,
) -> Result<ControlSession> {
    let mut rustls_cli = build_rustls_client_config_with_identity(
        identity,
        &local_caps.hostname,
        expected_peer_device_id,
    )?;
    rustls_cli.alpn_protocols = vec![b"fluxdesk-v4".to_vec()];
    let connector = TlsConnector::from(Arc::new(rustls_cli));

    let tcp = TcpStream::connect(remote_addr)
        .await
        .with_context(|| format!("TCP connect to {remote_addr} failed"))?;
    configure_control_tcp_socket(&tcp);
    let server_name = ServerName::try_from("fluxdesk.local".to_string())
        .map_err(|e| anyhow::anyhow!("invalid SNI: {e}"))?;
    let tls_stream = tokio::time::timeout(
        Duration::from_secs(10),
        connector.connect(server_name, tcp),
    )
    .await
    .context("mTLS-TCP client handshake timed out")??;

    let cert_device_id = {
        let (_, conn) = tls_stream.get_ref();
        let certs = conn
            .peer_certificates()
            .context("mTLS-TCP server presented no certificate")?;
        extract_verified_peer_device_id(certs)?
    };

    let (mut reader, mut writer) = tokio::io::split(TlsStream::Client(tls_stream));
    let auth_proof = compute_auth_proof(&local_caps.device_id, network_name, network_secret);
    write_frame(
        &mut writer,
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
    } = read_frame(&mut reader).await?
    else {
        bail!("expected HelloAck on mTLS-TCP control channel");
    };

    if !accepted {
        bail!(
            "mTLS-TCP handshake rejected: {}",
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

    Ok(ControlSession {
        peer_addr: remote_addr,
        peer_capabilities: capabilities,
        verified_peer_device_id: cert_device_id,
        is_wan_tunnel,
        reader,
        writer,
    })
}

/// Send a file over a dedicated mTLS-TCP `ControlSession`, paced to <= 20% of stream budget.
pub async fn send_file_over_tcp<F>(
    session: &mut ControlSession,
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

    session
        .send_control(&ControlMessage::FileOffer {
            transfer_id: transfer_id.clone(),
            file_name: file_name.clone(),
            total_bytes,
            sha256: sha256.clone(),
        })
        .await?;

    let ControlMessage::FileAccept {
        accepted, reason, ..
    } = session.recv_control().await?
    else {
        bail!("expected FileAccept on mTLS-TCP file transfer");
    };
    if !accepted {
        bail!(
            "peer rejected file transfer: {}",
            reason.unwrap_or_else(|| "declined".to_string())
        );
    }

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
        session
            .send_control(&ControlMessage::FileChunk {
                transfer_id: transfer_id.clone(),
                offset,
                data: buf[..n].to_vec(),
            })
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
            local_path: Some(file_path.to_path_buf()),
            total_bytes,
            transferred_bytes: offset,
            status: TransferStatus::InProgress,
        });
    }

    session
        .send_control(&ControlMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            verified: true,
            error: None,
        })
        .await?;

    let ControlMessage::FileComplete {
        verified, error, ..
    } = session.recv_control().await?
    else {
        bail!("expected FileComplete ack on mTLS-TCP file transfer");
    };

    let record = TransferRecord {
        transfer_id,
        direction: TransferDirection::Send,
        peer_name: peer_name.to_string(),
        file_name,
        local_path: Some(file_path.to_path_buf()),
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

/// Receive a file on a `ControlSession` after `FileOffer` was already read as the first message.
pub async fn receive_file_over_tcp<F>(
    session: &mut ControlSession,
    transfer_id: String,
    file_name: String,
    total_bytes: u64,
    sha256: String,
    receive_dir: &Path,
    peer_name: &str,
    mut on_progress: F,
) -> Result<TransferRecord>
where
    F: FnMut(TransferRecord),
{
    tokio::fs::create_dir_all(receive_dir).await?;
    let safe_name = Path::new(&file_name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "received.bin".to_string());
    let dest_path = receive_dir.join(&safe_name);

    session
        .send_control(&ControlMessage::FileAccept {
            transfer_id: transfer_id.clone(),
            accepted: true,
            reason: None,
        })
        .await?;

    let mut file = tokio::fs::File::create(&dest_path).await?;
    let mut hasher = Sha256::new();
    let mut received = 0u64;

    loop {
        match session.recv_control().await? {
            ControlMessage::FileChunk { data, .. } => {
                file.write_all(&data).await?;
                hasher.update(&data);
                received += data.len() as u64;
                on_progress(TransferRecord {
                    transfer_id: transfer_id.clone(),
                    direction: TransferDirection::Receive,
                    peer_name: peer_name.to_string(),
                    file_name: safe_name.clone(),
                    local_path: Some(dest_path.clone()),
                    total_bytes,
                    transferred_bytes: received,
                    status: TransferStatus::InProgress,
                });
            }
            ControlMessage::FileComplete { .. } => break,
            other => bail!("unexpected frame on mTLS-TCP file stream: {other:?}"),
        }
    }
    file.flush().await?;
    let actual_sha = hex::encode(hasher.finalize());
    let verified = actual_sha.eq_ignore_ascii_case(&sha256);

    session
        .send_control(&ControlMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            verified,
            error: if verified {
                None
            } else {
                Some("SHA-256 checksum mismatch".to_string())
            },
        })
        .await?;

    let record = TransferRecord {
        transfer_id,
        direction: TransferDirection::Receive,
        peer_name: peer_name.to_string(),
        file_name: safe_name,
        local_path: Some(dest_path),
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
