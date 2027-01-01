use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use fluxdesk_proto::{
    AUTH_PASSWORD_REQUIRED_PREFIX, ControlMessage, DeviceIdentity, NodeCapabilities,
    encode_hello_auth_proof, messages::PROTOCOL_VERSION, parse_hello_auth_proof, read_frame,
    verify_access_password, verify_auth_proof, write_frame,
};
use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use tracing::{info, warn};

use crate::config::HostConfig;
use crate::control::tls::{
    build_rustls_client_config_with_identity, build_rustls_server_config,
    extract_verified_peer_device_id,
};
use crate::control::transfer::{TransferDirection, TransferRecord, TransferStatus};

/// Maximum share of stream bandwidth budget permitted for background file transfers (20%).
pub const FILE_TRANSFER_BANDWIDTH_RATIO: f64 = 0.20;
/// Maximum permitted single-file transfer size (16 GiB) to prevent disk exhaustion from malformed offers.
pub const MAX_FILE_TRANSFER_BYTES: u64 = 16 * 1024 * 1024 * 1024;

const CONTROL_TCP_KEEPALIVE_TIME: Duration = Duration::from_secs(10);
const CONTROL_TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3);
const AUTH_RATE_LIMIT_THRESHOLD: u32 = 5;
const AUTH_RATE_LIMIT_BASE_SECS: u64 = 5;
const AUTH_RATE_LIMIT_MAX_SECS: u64 = 60;
const AUTH_RATE_LIMIT_STALE_SECS: u64 = 600;
const AUTH_RATE_LIMIT_MAX_ENTRIES: usize = 1024;

/// Live host access policy evaluated during mTLS-TCP control handshakes and request dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAccessPolicy {
    pub require_auth_on_lan: bool,
    pub access_password_hash: Option<String>,
    pub trusted_device_ids: Vec<String>,
}

impl Default for HostAccessPolicy {
    fn default() -> Self {
        Self {
            require_auth_on_lan: true,
            access_password_hash: None,
            trusted_device_ids: Vec::new(),
        }
    }
}

impl From<&HostConfig> for HostAccessPolicy {
    fn from(cfg: &HostConfig) -> Self {
        Self {
            require_auth_on_lan: cfg.require_auth_on_lan,
            access_password_hash: cfg.access_password_hash.clone(),
            trusted_device_ids: cfg.trusted_device_ids.clone(),
        }
    }
}

impl HostAccessPolicy {
    pub fn is_device_trusted(&self, device_id: &str) -> bool {
        self.trusted_device_ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(device_id))
    }

    pub fn has_access_password(&self) -> bool {
        self.access_password_hash
            .as_deref()
            .is_some_and(|h| !h.trim().is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerAuthMethod {
    TrustedDevice,
    AccessPassword,
    MeshSecret,
    OpenLan,
}

#[derive(Debug, Clone)]
struct AuthFailEntry {
    consecutive_failures: u32,
    blocked_until: Option<Instant>,
    last_seen: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct AuthRateLimiter {
    entries: HashMap<IpAddr, AuthFailEntry>,
}

impl AuthRateLimiter {
    pub(crate) fn check_blocked(&mut self, ip: IpAddr, now: Instant) -> Option<Duration> {
        let entry = self.entries.get(&ip)?;
        if let Some(until) = entry.blocked_until {
            if until > now {
                return Some(until.saturating_duration_since(now));
            }
        }
        None
    }

    pub(crate) fn record_failure(&mut self, ip: IpAddr, now: Instant) {
        if self.entries.len() >= AUTH_RATE_LIMIT_MAX_ENTRIES && !self.entries.contains_key(&ip) {
            self.entries.retain(|_, v| {
                now.saturating_duration_since(v.last_seen)
                    < Duration::from_secs(AUTH_RATE_LIMIT_STALE_SECS)
            });
            if self.entries.len() >= AUTH_RATE_LIMIT_MAX_ENTRIES {
                self.entries.clear();
            }
        }
        let entry = self.entries.entry(ip).or_insert(AuthFailEntry {
            consecutive_failures: 0,
            blocked_until: None,
            last_seen: now,
        });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.last_seen = now;
        if entry.consecutive_failures >= AUTH_RATE_LIMIT_THRESHOLD {
            let shift = (entry.consecutive_failures - AUTH_RATE_LIMIT_THRESHOLD).min(6);
            let secs = (AUTH_RATE_LIMIT_BASE_SECS.saturating_mul(1u64 << shift))
                .min(AUTH_RATE_LIMIT_MAX_SECS);
            entry.blocked_until = Some(now + Duration::from_secs(secs));
        }
    }

    pub(crate) fn record_success(&mut self, ip: IpAddr) {
        self.entries.remove(&ip);
    }
}

/// Evaluate whether an mTLS-verified peer is authorized under the host's access policy.
pub fn evaluate_peer_authorization(
    peer_device_id: &str,
    peer_ip: IpAddr,
    is_wan_tunnel: bool,
    network_name: &str,
    network_secret: &str,
    mesh_proof: &str,
    provided_password: Option<&str>,
    policy: &HostAccessPolicy,
) -> std::result::Result<PeerAuthMethod, String> {
    let is_trusted = policy.is_device_trusted(peer_device_id);
    let has_mesh_secret = !network_secret.is_empty();
    let mesh_ok = has_mesh_secret
        && verify_auth_proof(mesh_proof, peer_device_id, network_name, network_secret);
    let pw_hash = policy
        .access_password_hash
        .as_deref()
        .filter(|h| !h.trim().is_empty());
    let pw_ok = pw_hash
        .is_some_and(|h| provided_password.is_some_and(|pw| verify_access_password(pw, h)));

    if is_wan_tunnel {
        if has_mesh_secret && !mesh_ok {
            return Err("EasyTier 网络密钥不匹配，请检查两端网络名称与密钥".to_string());
        }
        if pw_hash.is_some() && !is_trusted && !pw_ok {
            let detail = if provided_password.is_some() {
                "访问密码错误，请重新输入"
            } else {
                "受控端已启用访问密码，请输入访问密码"
            };
            return Err(format!("{AUTH_PASSWORD_REQUIRED_PREFIX}{detail}"));
        }
        return Ok(if is_trusted {
            PeerAuthMethod::TrustedDevice
        } else if pw_ok {
            PeerAuthMethod::AccessPassword
        } else {
            PeerAuthMethod::MeshSecret
        });
    }

    // Direct LAN connection (non-tunnel)
    if is_trusted {
        return Ok(PeerAuthMethod::TrustedDevice);
    }
    if pw_hash.is_some() {
        if pw_ok {
            return Ok(PeerAuthMethod::AccessPassword);
        }
        let detail = if provided_password.is_some() {
            "访问密码错误，请重新输入"
        } else {
            "受控端已启用访问密码，请输入访问密码"
        };
        return Err(format!("{AUTH_PASSWORD_REQUIRED_PREFIX}{detail}"));
    }
    if mesh_ok {
        return Ok(PeerAuthMethod::MeshSecret);
    }
    if !policy.require_auth_on_lan && is_private_lan_ip(peer_ip) {
        return Ok(PeerAuthMethod::OpenLan);
    }

    Err(
        "受控端已开启局域网访问鉴权：请在受控端设置访问密码、将本机加入受信任设备，或配置相同的组网密码"
            .to_string(),
    )
}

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
    pub auth_method: PeerAuthMethod,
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
        Self::start_with_policy(
            identity,
            hostname,
            port,
            network_name,
            network_secret,
            Arc::new(HostAccessPolicy::default),
            local_caps,
            on_session,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_with_policy(
        identity: &DeviceIdentity,
        hostname: &str,
        port: u16,
        network_name: String,
        network_secret: String,
        access_policy: Arc<dyn Fn() -> HostAccessPolicy + Send + Sync>,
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
        let rate_limiter = Arc::new(Mutex::new(AuthRateLimiter::default()));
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
                        let policy_fn = Arc::clone(&access_policy);
                        let limiter = Arc::clone(&rate_limiter);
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
                                policy_fn,
                                limiter,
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

#[allow(clippy::too_many_arguments)]
async fn accept_authenticated_tcp(
    tcp: TcpStream,
    peer_addr: SocketAddr,
    is_wan_tunnel: bool,
    acceptor: TlsAcceptor,
    network_name: &str,
    network_secret: &str,
    access_policy: Arc<dyn Fn() -> HostAccessPolicy + Send + Sync>,
    rate_limiter: Arc<Mutex<AuthRateLimiter>>,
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

    let now = Instant::now();
    let blocked_remaining = rate_limiter
        .lock()
        .ok()
        .and_then(|mut lim| lim.check_blocked(peer_addr.ip(), now));
    if let Some(rem) = blocked_remaining {
        let secs = rem.as_secs().max(1);
        let reason = format!("鉴权失败次数过多，请在 {secs} 秒后重试");
        let _ = write_frame(
            &mut writer,
            &ControlMessage::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                accepted: false,
                reason: Some(reason.clone()),
                capabilities: local_caps(),
            },
        )
        .await;
        bail!("rate-limited mTLS-TCP peer {} ({secs}s remaining)", peer_addr.ip());
    }

    let cert_matches_claimed = capabilities.device_id == cert_device_id;
    let (mesh_proof, provided_password) = parse_hello_auth_proof(&auth_proof);
    let policy = access_policy();

    let auth_result = if !cert_matches_claimed {
        Err("mTLS Ed25519 certificate does not match claimed device_id".to_string())
    } else if protocol_version != PROTOCOL_VERSION {
        Err(format!(
            "protocol version mismatch: peer v{protocol_version}, host v{PROTOCOL_VERSION}"
        ))
    } else {
        evaluate_peer_authorization(
            &cert_device_id,
            peer_addr.ip(),
            is_wan_tunnel,
            network_name,
            network_secret,
            mesh_proof,
            provided_password.as_deref(),
            &policy,
        )
    };

    let (authed, auth_method, reason) = match auth_result {
        Ok(method) => {
            if let Ok(mut lim) = rate_limiter.lock() {
                lim.record_success(peer_addr.ip());
            }
            (true, Some(method), None)
        }
        Err(msg) => {
            if let Ok(mut lim) = rate_limiter.lock() {
                lim.record_failure(peer_addr.ip(), now);
            }
            (false, None, Some(msg))
        }
    };

    write_frame(
        &mut writer,
        &ControlMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            accepted: authed,
            reason,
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
        auth_method: auth_method.unwrap_or(PeerAuthMethod::MeshSecret),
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
    connect_control_session_with_password(
        identity,
        expected_peer_device_id,
        remote_addr,
        is_wan_tunnel,
        local_caps,
        network_name,
        network_secret,
        None,
    )
    .await
}

/// Connect to a remote FluxDesk v4 host over mTLS-TCP with an optional host access password.
#[allow(clippy::too_many_arguments)]
pub async fn connect_control_session_with_password(
    identity: &DeviceIdentity,
    expected_peer_device_id: Option<String>,
    remote_addr: SocketAddr,
    is_wan_tunnel: bool,
    local_caps: NodeCapabilities,
    network_name: &str,
    network_secret: &str,
    access_password: Option<&str>,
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
    let auth_proof = encode_hello_auth_proof(
        &local_caps.device_id,
        network_name,
        network_secret,
        access_password,
    );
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
        auth_method: if access_password.is_some_and(|p| !p.is_empty()) {
            PeerAuthMethod::AccessPassword
        } else {
            PeerAuthMethod::MeshSecret
        },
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

fn split_stem_and_ext(file_name: &str) -> (&str, Option<&str>) {
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(file_name);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty());
    (stem, ext)
}

async fn create_unique_receive_file(
    receive_dir: &Path,
    safe_name: &str,
) -> Result<(PathBuf, String, tokio::fs::File)> {
    let (stem, ext) = split_stem_and_ext(safe_name);
    for idx in 0..10_000u32 {
        let candidate_name = if idx == 0 {
            safe_name.to_string()
        } else if let Some(ext) = ext {
            format!("{stem} ({idx}).{ext}")
        } else {
            format!("{stem} ({idx})")
        };
        let candidate_path = receive_dir.join(&candidate_name);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate_path)
            .await
        {
            Ok(file) => return Ok((candidate_path, candidate_name, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to create receive file {}", candidate_path.display())
                });
            }
        }
    }
    bail!("unable to allocate unique filename for {safe_name} after 10000 attempts")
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
    if total_bytes > MAX_FILE_TRANSFER_BYTES {
        let reason = format!(
            "文件体积 ({total_bytes} B) 超出允许上限 ({MAX_FILE_TRANSFER_BYTES} B)"
        );
        let _ = session
            .send_control(&ControlMessage::FileAccept {
                transfer_id: transfer_id.clone(),
                accepted: false,
                reason: Some(reason.clone()),
            })
            .await;
        bail!("{reason}");
    }

    tokio::fs::create_dir_all(receive_dir).await?;
    let safe_name = Path::new(&file_name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty() && s != "." && s != "..")
        .unwrap_or_else(|| "received.bin".to_string());
    let (dest_path, final_name, mut file) =
        create_unique_receive_file(receive_dir, &safe_name).await?;

    session
        .send_control(&ControlMessage::FileAccept {
            transfer_id: transfer_id.clone(),
            accepted: true,
            reason: None,
        })
        .await?;

    let mut hasher = Sha256::new();
    let mut received = 0u64;
    let mut size_overflow_err: Option<String> = None;

    loop {
        match session.recv_control().await? {
            ControlMessage::FileChunk { data, .. } => {
                let next_received = received.saturating_add(data.len() as u64);
                if next_received > total_bytes {
                    size_overflow_err = Some(format!(
                        "received bytes ({next_received}) exceed declared total_bytes ({total_bytes})"
                    ));
                    break;
                }
                file.write_all(&data).await?;
                hasher.update(&data);
                received = next_received;
                on_progress(TransferRecord {
                    transfer_id: transfer_id.clone(),
                    direction: TransferDirection::Receive,
                    peer_name: peer_name.to_string(),
                    file_name: final_name.clone(),
                    local_path: Some(dest_path.clone()),
                    total_bytes,
                    transferred_bytes: received,
                    status: TransferStatus::InProgress,
                });
            }
            ControlMessage::FileComplete { .. } => break,
            other => {
                drop(file);
                let _ = tokio::fs::remove_file(&dest_path).await;
                bail!("unexpected frame on mTLS-TCP file stream: {other:?}");
            }
        }
    }
    file.flush().await?;
    drop(file);

    let actual_sha = hex::encode(hasher.finalize());
    let failure_reason = if let Some(overflow) = size_overflow_err {
        Some(overflow)
    } else if received != total_bytes {
        Some(format!(
            "file size mismatch: received {received} bytes, expected {total_bytes}"
        ))
    } else if !actual_sha.eq_ignore_ascii_case(&sha256) {
        Some("SHA-256 checksum mismatch".to_string())
    } else {
        None
    };
    let verified = failure_reason.is_none();
    if !verified {
        let _ = tokio::fs::remove_file(&dest_path).await;
    }

    session
        .send_control(&ControlMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            verified,
            error: failure_reason.clone(),
        })
        .await?;

    let record = TransferRecord {
        transfer_id,
        direction: TransferDirection::Receive,
        peer_name: peer_name.to_string(),
        file_name: final_name,
        local_path: if verified { Some(dest_path) } else { None },
        total_bytes,
        transferred_bytes: received,
        status: if verified {
            TransferStatus::Verified
        } else {
            TransferStatus::Failed(
                failure_reason.unwrap_or_else(|| "file verification failed".to_string()),
            )
        },
    };
    on_progress(record.clone());
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxdesk_proto::{compute_auth_proof, hash_access_password};

    #[test]
    fn lan_authorization_blocks_unauthenticated_stranger_and_allows_trusted_or_password_or_mesh() {
        let lan_ip: IpAddr = "192.168.1.50".parse().unwrap();
        let default_policy = HostAccessPolicy::default();

        // Default policy blocks unauthenticated LAN peer without mesh secret or trust
        let denied = evaluate_peer_authorization(
            "stranger-dev",
            lan_ip,
            false,
            "",
            "",
            "",
            None,
            &default_policy,
        );
        assert!(denied.is_err());

        // Same EasyTier mesh secret allows LAN peer
        let mesh_proof = compute_auth_proof("mesh-peer", "team-net", "team-sec");
        assert_eq!(
            evaluate_peer_authorization(
                "mesh-peer",
                lan_ip,
                false,
                "team-net",
                "team-sec",
                &mesh_proof,
                None,
                &default_policy,
            ),
            Ok(PeerAuthMethod::MeshSecret)
        );

        // Password-protected host rejects missing/wrong password with AUTH_PASSWORD_REQUIRED_PREFIX
        let pw_policy = HostAccessPolicy {
            require_auth_on_lan: true,
            access_password_hash: Some(hash_access_password("desk-9527")),
            trusted_device_ids: vec!["trusted-01".to_string()],
        };
        let err_missing = evaluate_peer_authorization(
            "stranger-dev",
            lan_ip,
            false,
            "",
            "",
            "",
            None,
            &pw_policy,
        )
        .unwrap_err();
        assert!(err_missing.starts_with(AUTH_PASSWORD_REQUIRED_PREFIX));

        let err_wrong = evaluate_peer_authorization(
            "stranger-dev",
            lan_ip,
            false,
            "",
            "",
            "",
            Some("wrong"),
            &pw_policy,
        )
        .unwrap_err();
        assert!(err_wrong.starts_with(AUTH_PASSWORD_REQUIRED_PREFIX));

        assert_eq!(
            evaluate_peer_authorization(
                "stranger-dev",
                lan_ip,
                false,
                "",
                "",
                "",
                Some("desk-9527"),
                &pw_policy,
            ),
            Ok(PeerAuthMethod::AccessPassword)
        );

        // Explicitly trusted Ed25519 device passes without password
        assert_eq!(
            evaluate_peer_authorization(
                "TRUSTED-01",
                lan_ip,
                false,
                "",
                "",
                "",
                None,
                &pw_policy,
            ),
            Ok(PeerAuthMethod::TrustedDevice)
        );
    }

    #[test]
    fn auth_rate_limiter_applies_exponential_backoff_and_resets_on_success() {
        let mut limiter = AuthRateLimiter::default();
        let ip: IpAddr = "10.0.0.88".parse().unwrap();
        let t0 = Instant::now();

        for _ in 0..(AUTH_RATE_LIMIT_THRESHOLD - 1) {
            limiter.record_failure(ip, t0);
            assert!(limiter.check_blocked(ip, t0).is_none());
        }
        limiter.record_failure(ip, t0);
        let first_wait = limiter.check_blocked(ip, t0).expect("blocked at threshold");
        assert_eq!(first_wait, Duration::from_secs(AUTH_RATE_LIMIT_BASE_SECS));

        limiter.record_failure(ip, t0);
        let second_wait = limiter.check_blocked(ip, t0).expect("backed off further");
        assert_eq!(
            second_wait,
            Duration::from_secs(AUTH_RATE_LIMIT_BASE_SECS * 2)
        );

        limiter.record_success(ip);
        assert!(limiter.check_blocked(ip, t0).is_none());
    }

    #[tokio::test]
    async fn unique_receive_file_prevents_silent_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "fluxdesk-unique-rx-{}",
            uuid::Uuid::new_v4()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let (p0, n0, f0) = create_unique_receive_file(&dir, "report.pdf").await.unwrap();
        drop(f0);
        let (p1, n1, f1) = create_unique_receive_file(&dir, "report.pdf").await.unwrap();
        drop(f1);
        let (p2, n2, f2) = create_unique_receive_file(&dir, "report.pdf").await.unwrap();
        drop(f2);

        assert_eq!(n0, "report.pdf");
        assert_eq!(n1, "report (1).pdf");
        assert_eq!(n2, "report (2).pdf");
        assert!(p0.exists() && p1.exists() && p2.exists());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
