use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fluxdesk_proto::SunshinePortSet;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{Mutex, oneshot};
use tracing::{info, warn};

use crate::mux::protocol::{
    LogicalUdpPort, MAX_UDP_PAYLOAD, decode_udp_frame, encode_udp_frame,
};

const UDP_SOCKET_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const UDP_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

struct UdpSessionEntry {
    sock: Arc<UdpSocket>,
    reply_task: tokio::task::JoinHandle<()>,
    last_active: Instant,
}

pub(crate) fn bind_tuned_udp_socket(addr: SocketAddr) -> Result<UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(UDP_SOCKET_BUFFER_BYTES);
    let _ = sock.set_send_buffer_size(UDP_SOCKET_BUFFER_BYTES);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())
        .with_context(|| format!("failed to bind UDP socket on {addr}"))?;
    let std_sock: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_sock)?)
}

/// Single-port unencrypted UDP multiplexer server carrying all 4 Sunshine UDP streams
/// (Video, Control, Audio, RTSP) with a 2-byte `[version, channel_id]` prefix.
pub struct UdpMuxServer {
    listen_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl UdpMuxServer {
    pub async fn start(bind_port: u16, target_ports: SunshinePortSet) -> Result<Self> {
        let main_sock = Arc::new(bind_tuned_udp_socket(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            bind_port,
        ))?);
        let listen_addr = main_sock.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        info!(
            "FluxDesk UDP Mux listening on {listen_addr} -> Sunshine :{}",
            target_ports.base_port
        );

        let task = tokio::spawn(async move {
            let mut local_sockets: HashMap<(SocketAddr, LogicalUdpPort), UdpSessionEntry> =
                HashMap::new();
            let mut buf = vec![0u8; MAX_UDP_PAYLOAD];
            let mut cleanup_tick = tokio::time::interval(Duration::from_secs(30));

            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    _ = cleanup_tick.tick() => {
                        let now = Instant::now();
                        local_sockets.retain(|_, entry| {
                            if now.duration_since(entry.last_active) > UDP_SESSION_IDLE_TIMEOUT {
                                entry.reply_task.abort();
                                false
                            } else {
                                true
                            }
                        });
                    }
                    recv = main_sock.recv_from(&mut buf) => {
                        let Ok((n, peer_addr)) = recv else {
                            continue;
                        };
                        let Some((channel, payload)) = decode_udp_frame(&buf[..n]) else {
                            continue;
                        };
                        let key = (peer_addr, channel);
                        let now = Instant::now();
                        let local_sock = if let Some(entry) = local_sockets.get_mut(&key) {
                            entry.last_active = now;
                            Arc::clone(&entry.sock)
                        } else {
                            let dst_port = channel.port_in(target_ports);
                            match bind_tuned_udp_socket(SocketAddr::new(
                                IpAddr::V4(Ipv4Addr::LOCALHOST),
                                0,
                            )) {
                                Ok(sock) => {
                                    if let Err(err) = sock.connect(("127.0.0.1", dst_port)).await {
                                        warn!("UDP mux connect 127.0.0.1:{dst_port} failed: {err}");
                                        continue;
                                    }
                                    let sock = Arc::new(sock);
                                    let rx_sock = Arc::clone(&sock);
                                    let tx_main = Arc::clone(&main_sock);
                                    let reply_task = tokio::spawn(async move {
                                        let mut rbuf = vec![0u8; MAX_UDP_PAYLOAD];
                                        while let Ok(rn) = rx_sock.recv(&mut rbuf).await {
                                            let frame = encode_udp_frame(channel, &rbuf[..rn]);
                                            if tx_main.send_to(&frame, peer_addr).await.is_err() {
                                                break;
                                            }
                                        }
                                    });
                                    local_sockets.insert(
                                        key,
                                        UdpSessionEntry {
                                            sock: Arc::clone(&sock),
                                            reply_task,
                                            last_active: now,
                                        },
                                    );
                                    sock
                                }
                                Err(err) => {
                                    warn!("failed to allocate local UDP mux socket: {err}");
                                    continue;
                                }
                            }
                        };
                        let _ = local_sock.send(payload).await;
                    }
                }
            }

            for (_, entry) in local_sockets {
                entry.reply_task.abort();
            }
        });

        Ok(Self {
            listen_addr,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.task.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for UdpMuxServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Client-side UDP multiplexer binding all 4 Moonlight UDP ports on `127.0.0.1`
/// and funneling packets through one single remote UDP port.
pub struct UdpMuxClient {
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl UdpMuxClient {
    pub async fn start(local_ports: SunshinePortSet, remote_mux_addr: String) -> Result<Self> {
        let upstream = Arc::new(bind_tuned_udp_socket(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            0,
        ))?);
        upstream
            .connect(&remote_mux_addr)
            .await
            .with_context(|| format!("failed to connect UDP mux upstream {remote_mux_addr}"))?;

        let mut local_map: HashMap<LogicalUdpPort, (Arc<UdpSocket>, Arc<Mutex<Option<SocketAddr>>>)> =
            HashMap::new();
        for channel in LogicalUdpPort::ALL {
            let port = channel.port_in(local_ports);
            let sock = Arc::new(bind_tuned_udp_socket(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
            ))?);
            local_map.insert(channel, (sock, Arc::new(Mutex::new(None))));
        }

        let mut tasks = Vec::with_capacity(LogicalUdpPort::ALL.len() + 1);

        // Upstream -> local Moonlight sockets
        let upstream_rx = Arc::clone(&upstream);
        let dispatch_map = local_map.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_UDP_PAYLOAD];
            while let Ok(n) = upstream_rx.recv(&mut buf).await {
                let Some((channel, payload)) = decode_udp_frame(&buf[..n]) else {
                    continue;
                };
                if let Some((local_sock, peer_slot)) = dispatch_map.get(&channel) {
                    let target = *peer_slot.lock().await;
                    if let Some(dest) = target {
                        let _ = local_sock.send_to(payload, dest).await;
                    }
                }
            }
        }));

        // Local Moonlight sockets -> upstream single UDP port
        for (channel, (local_sock, peer_slot)) in local_map {
            let upstream_tx = Arc::clone(&upstream);
            tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; MAX_UDP_PAYLOAD];
                while let Ok((n, src)) = local_sock.recv_from(&mut buf).await {
                    {
                        let mut guard = peer_slot.lock().await;
                        *guard = Some(src);
                    }
                    let frame = encode_udp_frame(channel, &buf[..n]);
                    if upstream_tx.send(&frame).await.is_err() {
                        break;
                    }
                }
            }));
        }

        Ok(Self { tasks })
    }
}

impl Drop for UdpMuxClient {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
