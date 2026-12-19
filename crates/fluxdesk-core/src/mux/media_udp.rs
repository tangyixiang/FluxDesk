use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use fluxdesk_proto::{
    MediaDatagramHeader, MediaDatagramType, encode_media_hello, encode_media_hello_ack,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

pub const UDP_EASYTIER_MAX_MTU: u16 = 1260;
pub const UDP_LAN_MAX_MTU: u16 = 1452;

/// AEAD wire overhead: 8-byte token + 8-byte nonce_seq + 16-byte AES-128-GCM tag.
pub const MEDIA_AEAD_HEADER_LEN: usize = 16;
pub const MEDIA_AEAD_TAG_LEN: usize = 16;
pub const MEDIA_AEAD_OVERHEAD: usize = MEDIA_AEAD_HEADER_LEN + MEDIA_AEAD_TAG_LEN;

const DIR_HOST_TO_CLIENT: u8 = 0;
const DIR_CLIENT_TO_HOST: u8 = 1;

/// Per-session AES-128-GCM cipher for native UDP media datagrams.
/// Wire layout: `[token: u64 LE][nonce_seq: u64 LE][ciphertext || 16B tag]`.
pub struct MediaCipher {
    token: u64,
    key: LessSafeKey,
    send_dir: u8,
    recv_dir: u8,
    tx_seq: AtomicU64,
}

impl MediaCipher {
    pub fn new_host(token: u64, raw_key: &[u8; 32]) -> Result<Self> {
        Self::new(token, raw_key, DIR_HOST_TO_CLIENT, DIR_CLIENT_TO_HOST)
    }

    pub fn new_client(token: u64, raw_key: &[u8; 32]) -> Result<Self> {
        Self::new(token, raw_key, DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT)
    }

    fn new(token: u64, raw_key: &[u8; 32], send_dir: u8, recv_dir: u8) -> Result<Self> {
        let unbound = UnboundKey::new(&AES_256_GCM, raw_key)
            .map_err(|_| anyhow::anyhow!("invalid AES-256-GCM key"))?;
        Ok(Self {
            token,
            key: LessSafeKey::new(unbound),
            send_dir,
            recv_dir,
            tx_seq: AtomicU64::new(1),
        })
    }

    pub fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        let mut out = Vec::with_capacity(MEDIA_AEAD_HEADER_LEN + plaintext.len() + MEDIA_AEAD_TAG_LEN);
        out.extend_from_slice(&self.token.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        let aad_bytes: [u8; MEDIA_AEAD_HEADER_LEN] = out[..MEDIA_AEAD_HEADER_LEN].try_into().unwrap();
        let nonce = make_nonce(self.send_dir, seq);
        out.extend_from_slice(plaintext);
        let tag = self
            .key
            .seal_in_place_separate_tag(
                nonce,
                Aad::from(&aad_bytes),
                &mut out[MEDIA_AEAD_HEADER_LEN..],
            )
            .map_err(|_| anyhow::anyhow!("AES-128-GCM seal failed"))?;
        out.extend_from_slice(tag.as_ref());
        Ok(out)
    }

    pub fn open(&self, packet: &[u8]) -> Result<Vec<u8>> {
        if packet.len() < MEDIA_AEAD_OVERHEAD {
            bail!("UDP media packet too short for AEAD");
        }
        let token = u64::from_le_bytes(packet[0..8].try_into().unwrap());
        if token != self.token {
            bail!("UDP media token mismatch");
        }
        let seq = u64::from_le_bytes(packet[8..16].try_into().unwrap());
        let nonce = make_nonce(self.recv_dir, seq);
        let mut buf = packet[MEDIA_AEAD_HEADER_LEN..].to_vec();
        let plain_len = self
            .key
            .open_in_place(nonce, Aad::from(&packet[..MEDIA_AEAD_HEADER_LEN]), &mut buf)
            .map_err(|_| anyhow::anyhow!("AES-128-GCM authentication failed"))?
            .len();
        buf.truncate(plain_len);
        Ok(buf)
    }
}

fn make_nonce(dir: u8, seq: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[0] = dir;
    n[4..12].copy_from_slice(&seq.to_le_bytes());
    Nonce::assume_unique_for_key(n)
}

fn bind_high_throughput_udp_socket(bind_addr: SocketAddr) -> Result<UdpSocket> {
    let domain = if bind_addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
        .context("failed to create UDP media socket")?;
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
        .with_context(|| format!("failed to bind UDP media socket on {bind_addr}"))?;
    let std_sock: std::net::UdpSocket = sock.into();
    std_sock.set_nonblocking(true)?;
    UdpSocket::from_std(std_sock).context("failed to adopt tokio UdpSocket")
}

struct RegisteredMediaSession {
    cipher: Arc<MediaCipher>,
    peer_addr: Arc<Mutex<Option<SocketAddr>>>,
    rx_tx: mpsc::Sender<Vec<u8>>,
}

/// Host-side single-port native UDP media server demultiplexing authenticated sessions by token.
pub struct MediaUdpServer {
    socket: Arc<UdpSocket>,
    listen_addr: SocketAddr,
    sessions: Arc<Mutex<HashMap<u64, RegisteredMediaSession>>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    demux_task: Option<tokio::task::JoinHandle<()>>,
}

impl MediaUdpServer {
    pub async fn start(port: u16) -> Result<Self> {
        let bind_addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;
        let socket = Arc::new(bind_high_throughput_udp_socket(bind_addr)?);
        let listen_addr = socket.local_addr()?;
        let sessions: Arc<Mutex<HashMap<u64, RegisteredMediaSession>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let sock_bg = Arc::clone(&socket);
        let sessions_bg = Arc::clone(&sessions);
        info!("FluxDesk v4 media plane (AEAD UDP) listening on udp://{listen_addr}");

        let demux_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    res = sock_bg.recv_from(&mut buf) => {
                        let Ok((n, src_addr)) = res else {
                            continue;
                        };
                        if n < MEDIA_AEAD_OVERHEAD {
                            continue;
                        }
                        let token = u64::from_le_bytes(buf[0..8].try_into().unwrap());
                        let entry = sessions_bg.lock().ok().and_then(|map| {
                            map.get(&token).map(|s| {
                                (Arc::clone(&s.cipher), Arc::clone(&s.peer_addr), s.rx_tx.clone())
                            })
                        });
                        let Some((cipher, peer_slot, rx_tx)) = entry else {
                            continue;
                        };
                        let Ok(plain) = cipher.open(&buf[..n]) else {
                            continue;
                        };
                        if let Ok(mut slot) = peer_slot.lock() {
                            if *slot != Some(src_addr) {
                                debug!("media UDP session 0x{token:016x} bound client addr {src_addr}");
                                *slot = Some(src_addr);
                            }
                        }
                        // Fast-path MediaHello -> immediate MediaHelloAck so UDP handshake finishes in 1 RTT.
                        if let Ok(hdr) = MediaDatagramHeader::decode(&plain) {
                            if hdr.packet_type() == Some(MediaDatagramType::MediaHello) {
                                let ack = encode_media_hello_ack(hdr.session_epoch, hdr.frame_id);
                                if let Ok(sealed) = cipher.seal(&ack) {
                                    let _ = sock_bg.try_send_to(&sealed, src_addr);
                                }
                            }
                        }
                        let _ = rx_tx.try_send(plain);
                    }
                }
            }
        });

        Ok(Self {
            socket,
            listen_addr,
            sessions,
            shutdown_tx: Some(shutdown_tx),
            demux_task: Some(demux_task),
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Register a new authenticated media session and return its RAII host channel.
    pub fn register_session(&self, token: u64, key: [u8; 32]) -> Result<HostMediaChannel> {
        let cipher = Arc::new(MediaCipher::new_host(token, &key)?);
        let peer_addr = Arc::new(Mutex::new(None));
        let (rx_tx, rx_rx) = mpsc::channel(512);
        if let Ok(mut map) = self.sessions.lock() {
            map.insert(
                token,
                RegisteredMediaSession {
                    cipher: Arc::clone(&cipher),
                    peer_addr: Arc::clone(&peer_addr),
                    rx_tx,
                },
            );
        }
        Ok(HostMediaChannel {
            token,
            socket: Arc::clone(&self.socket),
            cipher,
            peer_addr,
            rx: rx_rx,
            sessions: Arc::clone(&self.sessions),
        })
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.demux_task.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for MediaUdpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Host-side authenticated UDP media channel (unregisters automatically on drop).
pub struct HostMediaChannel {
    token: u64,
    socket: Arc<UdpSocket>,
    cipher: Arc<MediaCipher>,
    peer_addr: Arc<Mutex<Option<SocketAddr>>>,
    rx: mpsc::Receiver<Vec<u8>>,
    sessions: Arc<Mutex<HashMap<u64, RegisteredMediaSession>>>,
}

impl HostMediaChannel {
    pub fn sender(&self) -> HostMediaSender {
        HostMediaSender {
            socket: Arc::clone(&self.socket),
            cipher: Arc::clone(&self.cipher),
            peer_addr: Arc::clone(&self.peer_addr),
        }
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer_addr.lock().ok().and_then(|g| *g)
    }

    pub async fn recv_datagram(&mut self) -> Option<Vec<u8>> {
        self.rx.recv().await
    }
}

impl Drop for HostMediaChannel {
    fn drop(&mut self) {
        if let Ok(mut map) = self.sessions.lock() {
            map.remove(&self.token);
        }
    }
}

#[derive(Clone)]
pub struct HostMediaSender {
    socket: Arc<UdpSocket>,
    cipher: Arc<MediaCipher>,
    peer_addr: Arc<Mutex<Option<SocketAddr>>>,
}

impl HostMediaSender {
    pub fn peer_ready(&self) -> bool {
        self.peer_addr.lock().ok().and_then(|g| *g).is_some()
    }

    /// Encrypt and send a datagram to the authenticated client address.
    /// Returns `Ok(false)` if the client has not sent `MediaHello` yet.
    pub async fn send_datagram(&self, plaintext: &[u8]) -> Result<bool> {
        let Some(dst) = self.peer_addr.lock().ok().and_then(|g| *g) else {
            return Ok(false);
        };
        let sealed = self.cipher.seal(plaintext)?;
        if let Err(err) = self.socket.send_to(&sealed, dst).await {
            warn!("UDP media send_to({dst}) failed: {err}");
            return Err(err.into());
        }
        Ok(true)
    }

    pub fn try_send_datagram(&self, plaintext: &[u8]) -> Result<bool> {
        let Some(dst) = self.peer_addr.lock().ok().and_then(|g| *g) else {
            return Ok(false);
        };
        let sealed = self.cipher.seal(plaintext)?;
        match self.socket.try_send_to(&sealed, dst) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// Client-side authenticated UDP media channel connected to the host's UDP port (direct or EasyTier).
#[derive(Clone)]
pub struct ClientMediaChannel {
    socket: Arc<UdpSocket>,
    cipher: Arc<MediaCipher>,
    remote_addr: SocketAddr,
}

impl ClientMediaChannel {
    pub async fn connect(remote_addr: SocketAddr, token: u64, key: [u8; 32]) -> Result<Self> {
        let bind_addr: SocketAddr = if remote_addr.is_ipv6() {
            "[::]:0".parse()?
        } else {
            "0.0.0.0:0".parse()?
        };
        let socket = bind_high_throughput_udp_socket(bind_addr)?;
        socket
            .connect(remote_addr)
            .await
            .with_context(|| format!("UDP media connect({remote_addr}) failed"))?;
        let cipher = Arc::new(MediaCipher::new_client(token, &key)?);
        Ok(Self {
            socket: Arc::new(socket),
            cipher,
            remote_addr,
        })
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    pub async fn send_datagram(&self, plaintext: &[u8]) -> Result<()> {
        let sealed = self.cipher.seal(plaintext)?;
        self.socket.send(&sealed).await?;
        Ok(())
    }

    pub fn try_send_datagram(&self, plaintext: &[u8]) -> Result<()> {
        let sealed = self.cipher.seal(plaintext)?;
        match self.socket.try_send(&sealed) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn recv_datagram(&self, raw_buf: &mut [u8]) -> Result<Vec<u8>> {
        loop {
            let n = self.socket.recv(raw_buf).await?;
            if n < MEDIA_AEAD_OVERHEAD {
                continue;
            }
            if let Ok(plain) = self.cipher.open(&raw_buf[..n]) {
                return Ok(plain);
            }
        }
    }

    /// Perform UDP path handshake (`MediaHello` -> `MediaHelloAck`) to punch NAT/EasyTier
    /// and bind the client's source socket address on the host.
    pub async fn handshake(&self, timeout: Duration) -> Result<Duration> {
        let start = Instant::now();
        let mut raw = vec![0u8; 2048];
        let mut send_interval = tokio::time::interval(Duration::from_millis(50));
        loop {
            if start.elapsed() >= timeout {
                bail!(
                    "UDP media handshake to {} timed out after {}ms",
                    self.remote_addr,
                    timeout.as_millis()
                );
            }
            tokio::select! {
                _ = send_interval.tick() => {
                    let ts_us = (start.elapsed().as_micros() & 0xffff_ffff) as u32;
                    let hello = encode_media_hello(1, ts_us);
                    let _ = self.send_datagram(&hello).await;
                }
                res = self.recv_datagram(&mut raw) => {
                    if let Ok(plain) = res {
                        if let Ok(hdr) = MediaDatagramHeader::decode(&plain) {
                            if hdr.packet_type() == Some(MediaDatagramType::MediaHelloAck) {
                                let now_us = (start.elapsed().as_micros() & 0xffff_ffff) as u32;
                                let rtt_us = now_us.wrapping_sub(hdr.frame_id);
                                return Ok(Duration::from_micros(u64::from(rtt_us.max(500))));
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aead_media_cipher_roundtrip_and_tamper_rejection() {
        let key = [0x42u8; 32];
        let host = MediaCipher::new_host(0x1122_3344_5566_7788, &key).unwrap();
        let client = MediaCipher::new_client(0x1122_3344_5566_7788, &key).unwrap();

        let pt = b"hello native udp media plane";
        let mut ct = host.seal(pt).unwrap();
        assert_eq!(ct.len(), pt.len() + MEDIA_AEAD_OVERHEAD);
        assert_eq!(client.open(&ct).unwrap(), pt);

        // Tampering with ciphertext or token must fail AEAD verification.
        ct[MEDIA_AEAD_HEADER_LEN] ^= 0x01;
        assert!(client.open(&ct).is_err());
    }

    #[tokio::test]
    async fn media_udp_handshake_and_bidirectional_datagrams() {
        let srv = MediaUdpServer::start(0).await.unwrap();
        let token = 0xCAFE_BABE_1234_5678u64;
        let key = [0x7Au8; 32];
        let mut host_ch = srv.register_session(token, key).unwrap();
        let host_tx = host_ch.sender();

        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());
        let client = ClientMediaChannel::connect(addr, token, key).await.unwrap();
        let rtt = client.handshake(Duration::from_secs(2)).await.unwrap();
        assert!(rtt < Duration::from_secs(1));
        assert!(host_tx.peer_ready());

        assert!(host_tx.send_datagram(b"video-shard-1").await.unwrap());
        let mut buf = vec![0u8; 2048];
        let got = client.recv_datagram(&mut buf).await.unwrap();
        assert_eq!(got, b"video-shard-1");

        client.send_datagram(b"mouse-rel-1").await.unwrap();
        // Drain initial MediaHello then read mouse-rel-1
        loop {
            let msg = host_ch.recv_datagram().await.unwrap();
            if msg == b"mouse-rel-1" {
                break;
            }
        }
        drop(host_ch);
        srv.shutdown().await;
    }
}
