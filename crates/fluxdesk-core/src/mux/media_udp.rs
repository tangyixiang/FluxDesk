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
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::mux::stun::{
    build_binding_request, is_stun_binding_response, local_udp_candidates,
    local_udp_v6_candidates, parse_binding_response, random_tx_id, resolve_stun_servers,
    resolve_stun_servers_v6,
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

fn bind_high_throughput_udp_socket(
    bind_addr: SocketAddr,
    bind_physical_if: bool,
) -> Result<UdpSocket> {
    let domain = if bind_addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
        .context("failed to create UDP media socket")?;
    if bind_addr.is_ipv6() {
        let _ = sock.set_only_v6(true);
    }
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
    if bind_physical_if {
        let Some(phys) =
            fluxdesk_platform::bind_std_udp_to_physical_if(&std_sock, bind_addr.is_ipv6())
        else {
            bail!(
                "physical interface binding unavailable for {} UDP socket",
                if bind_addr.is_ipv6() { "IPv6" } else { "IPv4" }
            );
        };
        info!(
            "UDP media socket {} bound directly to physical interface {} (idx={}) for TUN-immune direct P2P",
            std_sock
                .local_addr()
                .map(|a| a.to_string())
                .unwrap_or_else(|_| bind_addr.to_string()),
            phys.name,
            phys.index
        );
    }
    std_sock.set_nonblocking(true)?;
    UdpSocket::from_std(std_sock).context("failed to adopt tokio UdpSocket")
}

fn try_bind_direct_v4_bypass_socket() -> Option<Arc<UdpSocket>> {
    // Always bind a companion physical-interface IPv4 socket whenever the OS supports it (e.g.
    // macOS IP_BOUND_IF), even if proxy TUN is currently off, so toggling TUN on mid-session
    // never hijacks an active direct P2P UDP media flow.
    if fluxdesk_platform::primary_physical_interface_v4().is_none() {
        return None;
    }
    let bind_addr: SocketAddr = "0.0.0.0:0".parse().ok()?;
    match bind_high_throughput_udp_socket(bind_addr, true) {
        Ok(sock) => Some(Arc::new(sock)),
        Err(err) => {
            debug!("skipped physical IPv4 bypass UDP socket: {err}");
            None
        }
    }
}

fn try_bind_direct_v6_socket(preferred_port: u16) -> Option<Arc<UdpSocket>> {
    if fluxdesk_platform::local_global_ipv6_addresses().is_empty() {
        return None;
    }
    let bind_physical = fluxdesk_platform::primary_physical_interface_v6().is_some();
    let preferred: SocketAddr = format!("[::]:{preferred_port}").parse().ok()?;
    if let Ok(sock) = bind_high_throughput_udp_socket(preferred, bind_physical) {
        return Some(Arc::new(sock));
    }
    if preferred_port != 0 {
        let ephemeral: SocketAddr = "[::]:0".parse().ok()?;
        if let Ok(sock) = bind_high_throughput_udp_socket(ephemeral, bind_physical) {
            return Some(Arc::new(sock));
        }
    }
    if bind_physical {
        let ephemeral: SocketAddr = "[::]:0".parse().ok()?;
        if let Ok(sock) = bind_high_throughput_udp_socket(ephemeral, false) {
            return Some(Arc::new(sock));
        }
    }
    None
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostSocketSlot {
    Primary,
    DirectV4,
    DirectV6,
}

struct PeerAddrState {
    active: Option<(SocketAddr, HostSocketSlot)>,
    last_direct: Option<(SocketAddr, HostSocketSlot, Instant)>,
}

struct RegisteredMediaSession {
    cipher: Arc<MediaCipher>,
    peer_state: Arc<Mutex<PeerAddrState>>,
    rx_tx: mpsc::Sender<Vec<u8>>,
}

fn spawn_host_demux_task(
    sock_bg: Arc<UdpSocket>,
    slot: HostSocketSlot,
    sessions_bg: Arc<Mutex<HashMap<u64, RegisteredMediaSession>>>,
    stun_waiters_bg: StunWaiterMap,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65536];
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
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
                            if state.active != Some((src_addr, slot)) {
                                info!("media UDP session 0x{token:016x} upgraded to direct peer addr {src_addr}");
                            }
                            state.active = Some((src_addr, slot));
                            state.last_direct = Some((src_addr, slot, now));
                        } else {
                            let direct_still_fresh = state
                                .last_direct
                                .is_some_and(|(_, _, ts)| now.saturating_duration_since(ts) < DIRECT_PEER_STICKY_WINDOW);
                            if !direct_still_fresh {
                                if state.active != Some((src_addr, slot)) {
                                    debug!("media UDP session 0x{token:016x} bound tunnel client addr {src_addr}");
                                }
                                state.active = Some((src_addr, slot));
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
    })
}

/// Host-side single-port native UDP media server demultiplexing authenticated sessions by token.
/// Optionally hosts companion physical-interface IPv4 (TUN bypass) and IPv6 direct P2P sockets.
pub struct MediaUdpServer {
    socket: Arc<UdpSocket>,
    direct_v4_socket: Option<Arc<UdpSocket>>,
    direct_v6_socket: Option<Arc<UdpSocket>>,
    listen_addr: SocketAddr,
    sessions: Arc<Mutex<HashMap<u64, RegisteredMediaSession>>>,
    stun_waiters: StunWaiterMap,
    stun_cache: StunCacheSlot,
    shutdown_tx: watch::Sender<bool>,
    demux_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl MediaUdpServer {
    pub async fn start(port: u16) -> Result<Self> {
        let bind_addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;
        let socket = Arc::new(bind_high_throughput_udp_socket(bind_addr, false)?);
        let listen_addr = socket.local_addr()?;
        let direct_v4_socket = try_bind_direct_v4_bypass_socket();
        let direct_v6_socket = try_bind_direct_v6_socket(listen_addr.port());
        let sessions: Arc<Mutex<HashMap<u64, RegisteredMediaSession>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stun_waiters: StunWaiterMap = Arc::new(Mutex::new(HashMap::new()));
        let stun_cache: StunCacheSlot = Arc::new(Mutex::new(None));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        info!("FluxDesk v4 media plane (AEAD UDP) listening on udp://{listen_addr}");
        let mut demux_tasks = Vec::with_capacity(3);
        demux_tasks.push(spawn_host_demux_task(
            Arc::clone(&socket),
            HostSocketSlot::Primary,
            Arc::clone(&sessions),
            Arc::clone(&stun_waiters),
            shutdown_rx.clone(),
        ));
        if let Some(ref v4_sock) = direct_v4_socket {
            demux_tasks.push(spawn_host_demux_task(
                Arc::clone(v4_sock),
                HostSocketSlot::DirectV4,
                Arc::clone(&sessions),
                Arc::clone(&stun_waiters),
                shutdown_rx.clone(),
            ));
        }
        if let Some(ref v6_sock) = direct_v6_socket {
            if let Ok(v6_addr) = v6_sock.local_addr() {
                info!("FluxDesk v4 IPv6 direct P2P UDP listening on udp://{v6_addr}");
            }
            demux_tasks.push(spawn_host_demux_task(
                Arc::clone(v6_sock),
                HostSocketSlot::DirectV6,
                Arc::clone(&sessions),
                Arc::clone(&stun_waiters),
                shutdown_rx,
            ));
        }

        Ok(Self {
            socket,
            direct_v4_socket,
            direct_v6_socket,
            listen_addr,
            sessions,
            stun_waiters,
            stun_cache,
            shutdown_tx,
            demux_tasks,
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Discover public reflexive and local UDP candidates (IPv4 + global IPv6) on the host sockets.
    pub async fn discover_candidates(&self, stun_servers: &[String]) -> Vec<SocketAddr> {
        discover_dual_stack_candidates(
            self.direct_v4_socket.as_deref().unwrap_or(&self.socket),
            self.direct_v6_socket.as_deref(),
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
            direct_v4_socket: self.direct_v4_socket.clone(),
            direct_v6_socket: self.direct_v6_socket.clone(),
            cipher,
            peer_state,
            stun_waiters: Arc::clone(&self.stun_waiters),
            stun_cache: Arc::clone(&self.stun_cache),
            rx: rx_rx,
            sessions: Arc::clone(&self.sessions),
        })
    }

    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        for handle in self.demux_tasks.drain(..) {
            let _ = handle.await;
        }
    }
}

impl Drop for MediaUdpServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Host-side authenticated UDP media channel (unregisters automatically on drop).
pub struct HostMediaChannel {
    token: u64,
    socket: Arc<UdpSocket>,
    direct_v4_socket: Option<Arc<UdpSocket>>,
    direct_v6_socket: Option<Arc<UdpSocket>>,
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
            direct_v4_socket: self.direct_v4_socket.clone(),
            direct_v6_socket: self.direct_v6_socket.clone(),
            cipher: Arc::clone(&self.cipher),
            peer_state: Arc::clone(&self.peer_state),
            stun_waiters: Arc::clone(&self.stun_waiters),
            stun_cache: Arc::clone(&self.stun_cache),
        }
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer_state.lock().ok().and_then(|g| g.active.map(|(a, _)| a))
    }

    pub fn is_direct_udp_active(&self) -> bool {
        self.peer_state
            .lock()
            .ok()
            .and_then(|g| g.active.map(|(a, _)| a))
            .is_some_and(|addr| !addr.ip().is_loopback())
    }

    pub fn is_direct_lan_active(&self) -> bool {
        self.peer_state
            .lock()
            .ok()
            .and_then(|g| g.active.map(|(a, _)| a))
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
    direct_v4_socket: Option<Arc<UdpSocket>>,
    direct_v6_socket: Option<Arc<UdpSocket>>,
    cipher: Arc<MediaCipher>,
    peer_state: Arc<Mutex<PeerAddrState>>,
    stun_waiters: StunWaiterMap,
    stun_cache: StunCacheSlot,
}

impl HostMediaSender {
    fn socket_for_slot(&self, slot: HostSocketSlot) -> &UdpSocket {
        match slot {
            HostSocketSlot::Primary => &self.socket,
            HostSocketSlot::DirectV4 => self.direct_v4_socket.as_deref().unwrap_or(&self.socket),
            HostSocketSlot::DirectV6 => self.direct_v6_socket.as_deref().unwrap_or(&self.socket),
        }
    }

    fn socket_for_punch_target(&self, target: SocketAddr) -> Option<&UdpSocket> {
        if target.is_ipv6() {
            return self.direct_v6_socket.as_deref();
        }
        if !target.ip().is_loopback() {
            if let Some(ref phys) = self.direct_v4_socket {
                return Some(phys);
            }
        }
        Some(&self.socket)
    }

    pub fn peer_ready(&self) -> bool {
        self.peer_state.lock().ok().and_then(|g| g.active).is_some()
    }

    pub fn is_direct_udp_active(&self) -> bool {
        self.peer_state
            .lock()
            .ok()
            .and_then(|g| g.active.map(|(a, _)| a))
            .is_some_and(|addr| !addr.ip().is_loopback())
    }

    pub fn is_direct_lan_active(&self) -> bool {
        self.peer_state
            .lock()
            .ok()
            .and_then(|g| g.active.map(|(a, _)| a))
            .is_some_and(|addr| match addr.ip() {
                std::net::IpAddr::V4(v4) => {
                    v4.is_private() && fluxdesk_platform::is_usable_lan_ipv4(v4)
                }
                std::net::IpAddr::V6(_) => false,
            })
    }

    pub async fn discover_candidates(&self, stun_servers: &[String]) -> Vec<SocketAddr> {
        discover_dual_stack_candidates(
            self.direct_v4_socket.as_deref().unwrap_or(&self.socket),
            self.direct_v6_socket.as_deref(),
            &self.stun_waiters,
            Some(&self.stun_cache),
            stun_servers,
        )
        .await
    }

    /// Send an authenticated `MediaHello` punch packet directly to a remote candidate to open
    /// the host NAT/firewall pinhole for direct P2P UDP media.
    pub async fn send_punch_probe(&self, target: SocketAddr, epoch: u32) -> Result<()> {
        let Some(sock) = self.socket_for_punch_target(target) else {
            return Ok(());
        };
        let hello = encode_media_hello(epoch, 0);
        let sealed = self.cipher.seal(&hello)?;
        let _ = sock.send_to(&sealed, target).await;
        Ok(())
    }

    /// Encrypt and send a datagram to the authenticated client address.
    /// Returns `Ok(false)` if the client has not sent `MediaHello` yet.
    pub async fn send_datagram(&self, plaintext: &[u8]) -> Result<bool> {
        let Some((dst, slot)) = self.peer_state.lock().ok().and_then(|g| g.active) else {
            return Ok(false);
        };
        let sealed = self.cipher.seal(plaintext)?;
        if let Err(err) = self.socket_for_slot(slot).send_to(&sealed, dst).await {
            warn!("UDP media send_to({dst}) failed: {err}");
            return Err(err.into());
        }
        Ok(true)
    }

    pub fn try_send_datagram(&self, plaintext: &[u8]) -> Result<bool> {
        let Some((dst, slot)) = self.peer_state.lock().ok().and_then(|g| g.active) else {
            return Ok(false);
        };
        let sealed = self.cipher.seal(plaintext)?;
        match self.socket_for_slot(slot).try_send_to(&sealed, dst) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// Client-side authenticated UDP media channel supporting runtime hot-upgrade from an EasyTier
/// tunnel (`fallback_addr`) to direct NAT-punched P2P UDP (`active_addr`), including
/// physical-interface TUN bypass (`IP_BOUND_IF`) and native IPv6 direct P2P.
#[derive(Clone)]
pub struct ClientMediaChannel {
    socket: Arc<UdpSocket>,
    direct_v4_socket: Option<Arc<UdpSocket>>,
    direct_v6_socket: Option<Arc<UdpSocket>>,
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
        let socket = bind_high_throughput_udp_socket(bind_addr, false)?;
        let direct_v4_socket = if remote_addr.ip().is_loopback() {
            try_bind_direct_v4_bypass_socket()
        } else {
            None
        };
        let direct_v6_socket = if remote_addr.is_ipv6() {
            None
        } else {
            try_bind_direct_v6_socket(0)
        };
        let cipher = Arc::new(MediaCipher::new_client(token, &key)?);
        Ok(Self {
            socket: Arc::new(socket),
            direct_v4_socket,
            direct_v6_socket,
            cipher,
            fallback_addr: remote_addr,
            active_addr: Arc::new(Mutex::new(remote_addr)),
            stun_waiters: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn socket_for_target(&self, target: SocketAddr) -> Option<&UdpSocket> {
        if target.is_ipv6() {
            if self.fallback_addr.is_ipv6() && target == self.fallback_addr {
                return Some(&self.socket);
            }
            return self
                .direct_v6_socket
                .as_deref()
                .or_else(|| self.fallback_addr.is_ipv6().then_some(self.socket.as_ref()));
        }
        if target == self.fallback_addr || target.ip().is_loopback() {
            return Some(&self.socket);
        }
        Some(self.direct_v4_socket.as_deref().unwrap_or(&self.socket))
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

    /// Discover public reflexive and local UDP candidates (IPv4 + global IPv6) on the client's
    /// direct media sockets. Must be invoked while `recv_datagram` is running to demux STUN replies.
    pub async fn discover_candidates(&self, stun_servers: &[String]) -> Vec<SocketAddr> {
        discover_dual_stack_candidates(
            self.direct_v4_socket.as_deref().unwrap_or(&self.socket),
            self.direct_v6_socket.as_deref(),
            &self.stun_waiters,
            None,
            stun_servers,
        )
        .await
    }

    pub async fn send_datagram_to(&self, target: SocketAddr, plaintext: &[u8]) -> Result<()> {
        let Some(sock) = self.socket_for_target(target) else {
            return Ok(());
        };
        let sealed = self.cipher.seal(plaintext)?;
        sock.send_to(&sealed, target).await?;
        Ok(())
    }

    pub async fn send_datagram(&self, plaintext: &[u8]) -> Result<()> {
        let dst = self.remote_addr();
        let Some(sock) = self.socket_for_target(dst) else {
            return Ok(());
        };
        let sealed = self.cipher.seal(plaintext)?;
        sock.send_to(&sealed, dst).await?;
        Ok(())
    }

    pub fn try_send_datagram(&self, plaintext: &[u8]) -> Result<()> {
        let dst = self.remote_addr();
        let Some(sock) = self.socket_for_target(dst) else {
            return Ok(());
        };
        let sealed = self.cipher.seal(plaintext)?;
        match sock.try_send_to(&sealed, dst) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn recv_raw_from_any(&self, raw_buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
        if self.direct_v4_socket.is_none() && self.direct_v6_socket.is_none() {
            return self.socket.recv_from(raw_buf).await;
        }
        loop {
            let ready_sock: &UdpSocket = match (&self.direct_v4_socket, &self.direct_v6_socket) {
                (Some(v4), Some(v6)) => {
                    tokio::select! {
                        r = self.socket.readable() => { r?; &self.socket }
                        r = v4.readable() => { r?; v4.as_ref() }
                        r = v6.readable() => { r?; v6.as_ref() }
                    }
                }
                (Some(v4), None) => {
                    tokio::select! {
                        r = self.socket.readable() => { r?; &self.socket }
                        r = v4.readable() => { r?; v4.as_ref() }
                    }
                }
                (None, Some(v6)) => {
                    tokio::select! {
                        r = self.socket.readable() => { r?; &self.socket }
                        r = v6.readable() => { r?; v6.as_ref() }
                    }
                }
                (None, None) => &self.socket,
            };
            match ready_sock.try_recv_from(raw_buf) {
                Ok(pair) => return Ok(pair),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err),
            }
        }
    }

    pub async fn recv_datagram_with_src(&self, raw_buf: &mut [u8]) -> Result<(Vec<u8>, SocketAddr)> {
        loop {
            let (n, src_addr) = match self.recv_raw_from_any(raw_buf).await {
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

async fn run_stun_probes(
    socket: &UdpSocket,
    servers: Vec<SocketAddr>,
    waiters: &StunWaiterMap,
) -> Vec<SocketAddr> {
    let mut stun_addrs = Vec::new();
    if servers.is_empty() {
        return stun_addrs;
    }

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
        match tokio::time::timeout(remaining, futures_util::future::select_all(race_futs)).await {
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

    if let Ok(mut map) = waiters.lock() {
        for tx_id in tx_ids {
            map.remove(&tx_id);
        }
    }
    stun_addrs
}

async fn discover_dual_stack_candidates(
    v4_socket: &UdpSocket,
    v6_socket: Option<&UdpSocket>,
    waiters: &StunWaiterMap,
    cache: Option<&StunCacheSlot>,
    custom_stun_servers: &[String],
) -> Vec<SocketAddr> {
    // Lead with real local LAN IPv4 and globally routable local IPv6 candidates so same-LAN
    // or dual-stack IPv6 peers connect directly with zero NAT traversal overhead.
    let mut candidates: Vec<SocketAddr> = v4_socket
        .local_addr()
        .map(|local| local_udp_candidates(local.port()))
        .unwrap_or_default();

    if let Some(v6_sock) = v6_socket {
        if let Ok(local_v6) = v6_sock.local_addr() {
            for addr in local_udp_v6_candidates(local_v6.port()) {
                if !candidates.contains(&addr) {
                    candidates.push(addr);
                }
            }
        }
    }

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
        let v4_servers = resolve_stun_servers(custom_stun_servers).await;
        let v4_res = run_stun_probes(v4_socket, v4_servers, waiters).await;
        for addr in v4_res {
            if !stun_addrs.contains(&addr) {
                stun_addrs.push(addr);
            }
        }
        if let Some(v6_sock) = v6_socket {
            let v6_servers = resolve_stun_servers_v6(custom_stun_servers).await;
            let v6_res = run_stun_probes(v6_sock, v6_servers, waiters).await;
            for addr in v6_res {
                if !stun_addrs.contains(&addr) {
                    stun_addrs.push(addr);
                }
            }
        }

        if !stun_addrs.is_empty() {
            if let Some(slot) = cache {
                if let Ok(mut g) = slot.lock() {
                    *g = Some((stun_addrs.clone(), Instant::now()));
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

    #[tokio::test]
    async fn client_media_channel_supports_ipv6_direct_socket_handshake() {
        let token = 0x1122_3344_5566_7788u64;
        let key = [0x5Au8; 32];
        let v6_srv_sock = match bind_high_throughput_udp_socket("[::1]:0".parse().unwrap(), false)
        {
            Ok(s) => s,
            Err(_) => return, // Skip cleanly on IPv6-disabled hosts
        };
        let v6_addr = v6_srv_sock.local_addr().unwrap();
        let host_cipher = MediaCipher::new_host(token, &key).unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let (n, src) = v6_srv_sock.recv_from(&mut buf).await.unwrap();
            let plain = host_cipher.open(&buf[..n]).unwrap();
            let hdr = MediaDatagramHeader::decode(&plain).unwrap();
            assert_eq!(hdr.packet_type(), Some(MediaDatagramType::MediaHello));
            let ack = encode_media_hello_ack(hdr.session_epoch, hdr.frame_id);
            let sealed = host_cipher.seal(&ack).unwrap();
            v6_srv_sock.send_to(&sealed, src).await.unwrap();
        });

        let client = ClientMediaChannel::connect(v6_addr, token, key).await.unwrap();
        let rtt = client.handshake(Duration::from_secs(2)).await.unwrap();
        assert!(rtt < Duration::from_secs(1));
        server_task.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "live network verification: checks physical-interface STUN discovery under proxy TUN"]
    async fn live_discover_candidates_bypasses_proxy_tun() {
        let srv = MediaUdpServer::start(0).await.unwrap();
        let token = 0xABCD_1234_5678_9999u64;
        let key = [0x22u8; 32];
        let _host = srv.register_session(token, key).unwrap();
        let fallback = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());
        let client = ClientMediaChannel::connect(fallback, token, key).await.unwrap();

        let client_rx = client.clone();
        let rx_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let _ = client_rx.recv_datagram(&mut buf).await;
        });

        let cands = client.discover_candidates(&[]).await;
        rx_task.abort();
        srv.shutdown().await;

        println!(
            "proxy_tun_active={} phys_v4={:?} discovered_candidates={:?}",
            fluxdesk_platform::is_proxy_tun_active(),
            fluxdesk_platform::primary_physical_interface_v4(),
            cands
        );
        assert!(
            cands.iter().any(|a| match a.ip() {
                std::net::IpAddr::V4(v4) => !v4.is_private() && !fluxdesk_platform::is_proxy_tun_ipv4(v4),
                std::net::IpAddr::V6(v6) => fluxdesk_platform::is_usable_global_ipv6(v6),
            }),
            "expected at least one real public IPv4/IPv6 candidate, got {cands:?}"
        );
    }
}
