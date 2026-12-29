use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use fluxdesk_proto::{
    MediaDatagramHeader, MediaDatagramType, encode_media_hello, encode_media_hello_ack,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::mux::stun::{
    build_binding_request, is_stun_binding_response, local_udp_candidates, parse_binding_response,
    random_tx_id, resolve_stun_servers,
};

pub const UDP_EASYTIER_MAX_MTU: u16 = 1260;
pub const UDP_DIRECT_P2P_MAX_MTU: u16 = 1400;
pub const UDP_LAN_MAX_MTU: u16 = 1452;

const DIRECT_PEER_STICKY_WINDOW: Duration = Duration::from_millis(1500);
const STUN_CACHE_TTL: Duration = Duration::from_secs(30);
const STUN_PROBE_TIMEOUT: Duration = Duration::from_millis(900);
const STUN_COLLECT_GRACE: Duration = Duration::from_millis(180);

type StunWaiterMap = Arc<Mutex<HashMap<[u8; 12], oneshot::Sender<SocketAddr>>>>;
type StunCacheSlot = Arc<Mutex<Option<(Vec<SocketAddr>, Instant)>>>;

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
    #[cfg(target_os = "windows")]
    disable_windows_udp_connreset(&std_sock);
    std_sock.set_nonblocking(true)?;
    UdpSocket::from_std(std_sock).context("failed to adopt tokio UdpSocket")
}

#[cfg(target_os = "windows")]
fn disable_windows_udp_connreset(sock: &std::net::UdpSocket) {
    use std::os::windows::io::AsRawSocket;

    // Prevent Windows from surfacing ICMP Port Unreachable (from STUN probes or
    // unopened NAT punch candidates on this unconnected UDP socket) as WSAECONNRESET (10054)
    // on subsequent recv_from calls.
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAIoctl(
            s: usize,
            dw_io_control_code: u32,
            lpv_in_buffer: *const std::ffi::c_void,
            cb_in_buffer: u32,
            lpv_out_buffer: *mut std::ffi::c_void,
            cb_out_buffer: u32,
            lpcb_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
            lp_completion_routine: *const std::ffi::c_void,
        ) -> i32;
    }

    let enable: u32 = 0;
    let mut bytes_returned: u32 = 0;
    let raw = sock.as_raw_socket() as usize;
    unsafe {
        let _ = WSAIoctl(
            raw,
            SIO_UDP_CONNRESET,
            (&enable as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
            std::ptr::null(),
        );
    }
}

fn is_transient_udp_recv_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkUnreachable
    ) || matches!(err.raw_os_error(), Some(10054 | 10040 | 10052))
}

struct PeerAddrState {
    active: Option<SocketAddr>,
    last_direct: Option<(SocketAddr, Instant)>,
}

struct RegisteredMediaSession {
    cipher: Arc<MediaCipher>,
    peer_state: Arc<Mutex<PeerAddrState>>,
    rx_tx: mpsc::Sender<Vec<u8>>,
}

/// Host-side single-port native UDP media server demultiplexing authenticated sessions by token.
pub struct MediaUdpServer {
    socket: Arc<UdpSocket>,
    listen_addr: SocketAddr,
    sessions: Arc<Mutex<HashMap<u64, RegisteredMediaSession>>>,
    stun_waiters: StunWaiterMap,
    stun_cache: StunCacheSlot,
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
        let stun_waiters: StunWaiterMap = Arc::new(Mutex::new(HashMap::new()));
        let stun_cache: StunCacheSlot = Arc::new(Mutex::new(None));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let sock_bg = Arc::clone(&socket);
        let sessions_bg = Arc::clone(&sessions);
        let stun_waiters_bg = Arc::clone(&stun_waiters);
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
                        if let Some(tx_id) = is_stun_binding_response(&buf[..n]) {
                            let waiter = stun_waiters_bg
                                .lock()
                                .ok()
                                .and_then(|mut map| map.remove(&tx_id));
                            if let Some(tx) = waiter {
                                if let Some(reflexive) = parse_binding_response(&buf[..n], &tx_id) {
                                    let _ = tx.send(reflexive);
                                }
                                continue;
                            }
                        }
                        if n < MEDIA_AEAD_OVERHEAD {
                            continue;
                        }
                        let token = u64::from_le_bytes(buf[0..8].try_into().unwrap());
                        let entry = sessions_bg.lock().ok().and_then(|map| {
                            map.get(&token).map(|s| {
                                (Arc::clone(&s.cipher), Arc::clone(&s.peer_state), s.rx_tx.clone())
                            })
                        });
                        let Some((cipher, peer_slot, rx_tx)) = entry else {
                            continue;
                        };
                        let Ok(plain) = cipher.open(&buf[..n]) else {
                            continue;
                        };
                        if let Ok(mut state) = peer_slot.lock() {
                            let now = Instant::now();
                            if !src_addr.ip().is_loopback() {
                                if state.active != Some(src_addr) {
                                    info!("media UDP session 0x{token:016x} upgraded to direct peer addr {src_addr}");
                                }
                                state.active = Some(src_addr);
                                state.last_direct = Some((src_addr, now));
                            } else {
                                let direct_still_fresh = state
                                    .last_direct
                                    .is_some_and(|(_, ts)| now.saturating_duration_since(ts) < DIRECT_PEER_STICKY_WINDOW);
                                if !direct_still_fresh {
                                    if state.active != Some(src_addr) {
                                        debug!("media UDP session 0x{token:016x} bound tunnel client addr {src_addr}");
                                    }
                                    state.active = Some(src_addr);
                                }
                            }
                        }
                        // Fast-path MediaHello -> immediate MediaHelloAck so UDP handshake/punch finishes in 1 RTT.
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
            stun_waiters,
            stun_cache,
            shutdown_tx: Some(shutdown_tx),
            demux_task: Some(demux_task),
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Discover public reflexive and local UDP candidates on the shared media server socket.
    pub async fn discover_candidates(&self, stun_servers: &[String]) -> Vec<SocketAddr> {
        discover_socket_candidates(
            &self.socket,
            &self.stun_waiters,
            Some(&self.stun_cache),
            stun_servers,
        )
        .await
    }

    /// Register a new authenticated media session and return its RAII host channel.
    pub fn register_session(&self, token: u64, key: [u8; 32]) -> Result<HostMediaChannel> {
        let cipher = Arc::new(MediaCipher::new_host(token, &key)?);
        let peer_state = Arc::new(Mutex::new(PeerAddrState {
            active: None,
            last_direct: None,
        }));
        let (rx_tx, rx_rx) = mpsc::channel(1024);
        if let Ok(mut map) = self.sessions.lock() {
            map.insert(
                token,
                RegisteredMediaSession {
                    cipher: Arc::clone(&cipher),
                    peer_state: Arc::clone(&peer_state),
                    rx_tx,
                },
            );
        }
        Ok(HostMediaChannel {
            token,
            socket: Arc::clone(&self.socket),
            cipher,
            peer_state,
            stun_waiters: Arc::clone(&self.stun_waiters),
            stun_cache: Arc::clone(&self.stun_cache),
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
    peer_state: Arc<Mutex<PeerAddrState>>,
    stun_waiters: StunWaiterMap,
    stun_cache: StunCacheSlot,
    rx: mpsc::Receiver<Vec<u8>>,
    sessions: Arc<Mutex<HashMap<u64, RegisteredMediaSession>>>,
}

impl HostMediaChannel {
    pub fn sender(&self) -> HostMediaSender {
        HostMediaSender {
            socket: Arc::clone(&self.socket),
            cipher: Arc::clone(&self.cipher),
            peer_state: Arc::clone(&self.peer_state),
            stun_waiters: Arc::clone(&self.stun_waiters),
            stun_cache: Arc::clone(&self.stun_cache),
        }
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer_state.lock().ok().and_then(|g| g.active)
    }

    pub fn is_direct_udp_active(&self) -> bool {
        self.peer_state
            .lock()
            .ok()
            .and_then(|g| g.active)
            .is_some_and(|addr| !addr.ip().is_loopback())
    }

    pub fn is_direct_lan_active(&self) -> bool {
        self.peer_state
            .lock()
            .ok()
            .and_then(|g| g.active)
            .is_some_and(|addr| match addr.ip() {
                std::net::IpAddr::V4(v4) => {
                    v4.is_private() && fluxdesk_platform::is_usable_lan_ipv4(v4)
                }
                std::net::IpAddr::V6(_) => false,
            })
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
    peer_state: Arc<Mutex<PeerAddrState>>,
    stun_waiters: StunWaiterMap,
    stun_cache: StunCacheSlot,
}

impl HostMediaSender {
    pub fn peer_ready(&self) -> bool {
        self.peer_state.lock().ok().and_then(|g| g.active).is_some()
    }

    pub fn is_direct_udp_active(&self) -> bool {
        self.peer_state
            .lock()
            .ok()
            .and_then(|g| g.active)
            .is_some_and(|addr| !addr.ip().is_loopback())
    }

    pub fn is_direct_lan_active(&self) -> bool {
        self.peer_state
            .lock()
            .ok()
            .and_then(|g| g.active)
            .is_some_and(|addr| match addr.ip() {
                std::net::IpAddr::V4(v4) => {
                    v4.is_private() && fluxdesk_platform::is_usable_lan_ipv4(v4)
                }
                std::net::IpAddr::V6(_) => false,
            })
    }

    pub async fn discover_candidates(&self, stun_servers: &[String]) -> Vec<SocketAddr> {
        discover_socket_candidates(
            &self.socket,
            &self.stun_waiters,
            Some(&self.stun_cache),
            stun_servers,
        )
        .await
    }

    /// Send an authenticated `MediaHello` punch packet directly to a remote candidate to open
    /// the host NAT/firewall pinhole for direct P2P UDP media.
    pub async fn send_punch_probe(&self, target: SocketAddr, epoch: u32) -> Result<()> {
        let hello = encode_media_hello(epoch, 0);
        let sealed = self.cipher.seal(&hello)?;
        let _ = self.socket.send_to(&sealed, target).await;
        Ok(())
    }

    /// Encrypt and send a datagram to the authenticated client address.
    /// Returns `Ok(false)` if the client has not sent `MediaHello` yet.
    pub async fn send_datagram(&self, plaintext: &[u8]) -> Result<bool> {
        let Some(dst) = self.peer_state.lock().ok().and_then(|g| g.active) else {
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
        let Some(dst) = self.peer_state.lock().ok().and_then(|g| g.active) else {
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

/// Client-side authenticated UDP media channel supporting runtime hot-upgrade from an EasyTier
/// tunnel (`fallback_addr`) to direct NAT-punched P2P UDP (`active_addr`) on the same socket.
#[derive(Clone)]
pub struct ClientMediaChannel {
    socket: Arc<UdpSocket>,
    cipher: Arc<MediaCipher>,
    fallback_addr: SocketAddr,
    active_addr: Arc<Mutex<SocketAddr>>,
    stun_waiters: StunWaiterMap,
}

impl ClientMediaChannel {
    pub async fn connect(remote_addr: SocketAddr, token: u64, key: [u8; 32]) -> Result<Self> {
        let bind_addr: SocketAddr = if remote_addr.is_ipv6() {
            "[::]:0".parse()?
        } else {
            "0.0.0.0:0".parse()?
        };
        let socket = bind_high_throughput_udp_socket(bind_addr)?;
        let cipher = Arc::new(MediaCipher::new_client(token, &key)?);
        Ok(Self {
            socket: Arc::new(socket),
            cipher,
            fallback_addr: remote_addr,
            active_addr: Arc::new(Mutex::new(remote_addr)),
            stun_waiters: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.active_addr
            .lock()
            .map(|g| *g)
            .unwrap_or(self.fallback_addr)
    }

    pub fn fallback_addr(&self) -> SocketAddr {
        self.fallback_addr
    }

    pub fn is_using_direct_upgrade(&self) -> bool {
        self.remote_addr() != self.fallback_addr
    }

    pub fn switch_active_remote(&self, direct_addr: SocketAddr) {
        if let Ok(mut active) = self.active_addr.lock() {
            *active = direct_addr;
        }
    }

    pub fn revert_to_fallback(&self) {
        if let Ok(mut active) = self.active_addr.lock() {
            *active = self.fallback_addr;
        }
    }

    /// Discover public reflexive and local UDP candidates on the client's shared media socket.
    /// Must be invoked while the client's `recv_datagram` loop is running to demux STUN replies.
    pub async fn discover_candidates(&self, stun_servers: &[String]) -> Vec<SocketAddr> {
        discover_socket_candidates(&self.socket, &self.stun_waiters, None, stun_servers).await
    }

    pub async fn send_datagram_to(&self, target: SocketAddr, plaintext: &[u8]) -> Result<()> {
        let sealed = self.cipher.seal(plaintext)?;
        self.socket.send_to(&sealed, target).await?;
        Ok(())
    }

    pub async fn send_datagram(&self, plaintext: &[u8]) -> Result<()> {
        let dst = self.remote_addr();
        let sealed = self.cipher.seal(plaintext)?;
        self.socket.send_to(&sealed, dst).await?;
        Ok(())
    }

    pub fn try_send_datagram(&self, plaintext: &[u8]) -> Result<()> {
        let dst = self.remote_addr();
        let sealed = self.cipher.seal(plaintext)?;
        match self.socket.try_send_to(&sealed, dst) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn recv_datagram_with_src(&self, raw_buf: &mut [u8]) -> Result<(Vec<u8>, SocketAddr)> {
        loop {
            let (n, src_addr) = match self.socket.recv_from(raw_buf).await {
                Ok(pair) => pair,
                Err(err) if is_transient_udp_recv_error(&err) => {
                    debug!("ignoring transient client UDP recv error: {err}");
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            if let Some(tx_id) = is_stun_binding_response(&raw_buf[..n]) {
                let waiter = self
                    .stun_waiters
                    .lock()
                    .ok()
                    .and_then(|mut map| map.remove(&tx_id));
                if let Some(tx) = waiter {
                    if let Some(reflexive) = parse_binding_response(&raw_buf[..n], &tx_id) {
                        let _ = tx.send(reflexive);
                    }
                    continue;
                }
            }
            if n < MEDIA_AEAD_OVERHEAD {
                continue;
            }
            if let Ok(plain) = self.cipher.open(&raw_buf[..n]) {
                return Ok((plain, src_addr));
            }
        }
    }

    pub async fn recv_datagram(&self, raw_buf: &mut [u8]) -> Result<Vec<u8>> {
        let (plain, _) = self.recv_datagram_with_src(raw_buf).await?;
        Ok(plain)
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
                    self.remote_addr(),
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

async fn discover_socket_candidates(
    socket: &UdpSocket,
    waiters: &StunWaiterMap,
    cache: Option<&StunCacheSlot>,
    custom_stun_servers: &[String],
) -> Vec<SocketAddr> {
    // Always lead with real local LAN IPv4 candidates so same-LAN peers upgrade directly
    // without wasting probes on proxy TUN interfaces or public NAT hairpins.
    let mut candidates: Vec<SocketAddr> = socket
        .local_addr()
        .map(|local| local_udp_candidates(local.port()))
        .unwrap_or_default();

    let mut stun_addrs: Vec<SocketAddr> = cache
        .and_then(|slot| {
            slot.lock().ok().and_then(|g| {
                g.as_ref()
                    .filter(|(_, ts)| ts.elapsed() < STUN_CACHE_TTL)
                    .map(|(addrs, _)| addrs.clone())
            })
        })
        .unwrap_or_default();

    if stun_addrs.is_empty() {
        let servers = resolve_stun_servers(custom_stun_servers).await;
        if !servers.is_empty() {
            let mut tx_ids = Vec::with_capacity(servers.len());
            let mut rxs = Vec::with_capacity(servers.len());
            for server in servers {
                let tx_id = random_tx_id();
                let (tx, rx) = oneshot::channel();
                if let Ok(mut map) = waiters.lock() {
                    map.insert(tx_id, tx);
                }
                tx_ids.push(tx_id);
                rxs.push(rx);
                let req = build_binding_request(tx_id);
                let _ = socket.send_to(&req, server).await;
            }

            let mut deadline = tokio::time::Instant::now() + STUN_PROBE_TIMEOUT;
            let mut got_first = false;
            let mut race_futs: Vec<_> = rxs.into_iter().map(Box::pin).collect();
            while !race_futs.is_empty() {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match tokio::time::timeout(remaining, futures_util::future::select_all(race_futs))
                    .await
                {
                    Ok((Ok(addr), _, remaining_futs)) => {
                        if !stun_addrs.contains(&addr) {
                            stun_addrs.push(addr);
                        }
                        if !got_first {
                            got_first = true;
                            let grace_deadline = tokio::time::Instant::now() + STUN_COLLECT_GRACE;
                            if grace_deadline < deadline {
                                deadline = grace_deadline;
                            }
                        }
                        race_futs = remaining_futs;
                    }
                    Ok((Err(_), _, remaining_futs)) => {
                        race_futs = remaining_futs;
                    }
                    Err(_) => break,
                }
            }

            if !stun_addrs.is_empty() {
                if let Some(slot) = cache {
                    if let Ok(mut g) = slot.lock() {
                        *g = Some((stun_addrs.clone(), Instant::now()));
                    }
                }
            }

            if let Ok(mut map) = waiters.lock() {
                for tx_id in tx_ids {
                    map.remove(&tx_id);
                }
            }
        }
    }

    for addr in stun_addrs {
        if !candidates.contains(&addr) {
            candidates.push(addr);
        }
    }
    candidates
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

    #[tokio::test]
    async fn client_media_channel_hot_upgrades_and_reverts_fallback() {
        let srv1 = MediaUdpServer::start(0).await.unwrap();
        let srv2 = MediaUdpServer::start(0).await.unwrap();
        let token = 0xDEAD_BEEF_1020_3040u64;
        let key = [0x33u8; 32];
        let _h1 = srv1.register_session(token, key).unwrap();
        let h2 = srv2.register_session(token, key).unwrap();

        let fallback_addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv1.listen_addr().port());
        let direct_addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv2.listen_addr().port());
        let client = ClientMediaChannel::connect(fallback_addr, token, key).await.unwrap();
        client.handshake(Duration::from_secs(2)).await.unwrap();
        assert!(!client.is_using_direct_upgrade());

        // Send punch hello to srv2 and verify MediaHelloAck comes back from srv2 on the same socket.
        let punch = encode_media_hello(1, 777);
        client.send_datagram_to(direct_addr, &punch).await.unwrap();
        let mut buf = vec![0u8; 2048];
        let (ack, src) = client.recv_datagram_with_src(&mut buf).await.unwrap();
        let hdr = MediaDatagramHeader::decode(&ack).unwrap();
        assert_eq!(hdr.packet_type(), Some(MediaDatagramType::MediaHelloAck));
        assert_eq!(src, direct_addr);

        client.switch_active_remote(direct_addr);
        assert!(client.is_using_direct_upgrade());
        assert_eq!(client.remote_addr(), direct_addr);
        assert!(h2.sender().send_datagram(b"from-direct").await.unwrap());
        let (got, got_src) = client.recv_datagram_with_src(&mut buf).await.unwrap();
        assert_eq!(got, b"from-direct");
        assert_eq!(got_src, direct_addr);

        client.revert_to_fallback();
        assert!(!client.is_using_direct_upgrade());
        assert_eq!(client.remote_addr(), fallback_addr);

        drop(h2);
        srv1.shutdown().await;
        srv2.shutdown().await;
    }

    #[test]
    fn transient_udp_recv_errors_include_windows_connreset() {
        assert!(is_transient_udp_recv_error(&std::io::Error::from(
            std::io::ErrorKind::ConnectionReset
        )));
        assert!(is_transient_udp_recv_error(&std::io::Error::from_raw_os_error(10054)));
        assert!(is_transient_udp_recv_error(&std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        )));
        assert!(!is_transient_udp_recv_error(&std::io::Error::from(
            std::io::ErrorKind::InvalidInput
        )));
    }
}
