use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use fluxdesk_proto::{DeviceIdentity, SunshinePortSet};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connection, Endpoint, ServerConfig, TransportConfig};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Mutex, oneshot};
use tracing::{info, warn};

use crate::control::tls::{build_rustls_client_config, build_rustls_server_config};
use crate::mux::protocol::{
    LogicalTcpPort, LogicalUdpPort, MAX_UDP_PAYLOAD, MUX_HEADER_LEN, decode_tcp_header,
    decode_udp_frame, encode_tcp_header, encode_udp_frame,
};
use crate::mux::udp_mux::bind_tuned_udp_socket;

const QUIC_ALPN: &[u8] = b"fluxdesk-mux-1";

fn build_quic_transport_config() -> Arc<TransportConfig> {
    let mut transport = TransportConfig::default();
    transport.datagram_receive_buffer_size(Some(4 * 1024 * 1024));
    transport.datagram_send_buffer_size(4 * 1024 * 1024);
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    Arc::new(transport)
}

/// Direct single-port QUIC multiplexer server:
/// - Carries Sunshine TCP ports over QUIC Bidirectional Streams
/// - Carries Sunshine UDP media/control ports over QUIC RFC 9221 Unreliable Datagrams
/// All 7 ports travel through a single encrypted UDP port with zero head-of-line blocking.
pub struct QuicMuxServer {
    listen_addr: SocketAddr,
    endpoint: Endpoint,
    shutdown_tx: Option<oneshot::Sender<()>>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl QuicMuxServer {
    pub async fn start(
        identity: &DeviceIdentity,
        hostname: &str,
        bind_port: u16,
        target_ports: SunshinePortSet,
    ) -> Result<Self> {
        let mut rustls_cfg = build_rustls_server_config(identity, hostname)?;
        rustls_cfg.alpn_protocols = vec![QUIC_ALPN.to_vec()];
        let quic_crypto = QuicServerConfig::try_from(rustls_cfg)
            .map_err(|e| anyhow::anyhow!("failed to build QUIC server crypto: {e}"))?;
        let mut server_cfg = ServerConfig::with_crypto(Arc::new(quic_crypto));
        server_cfg.transport_config(build_quic_transport_config());

        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), bind_port);
        let endpoint = Endpoint::server(server_cfg, bind_addr)
            .with_context(|| format!("failed to bind QUIC mux server on {bind_addr}"))?;
        let listen_addr = endpoint.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        info!(
            "FluxDesk Direct QUIC Mux listening on udp://{listen_addr} -> Sunshine :{}",
            target_ports.base_port
        );

        let ep_accept = endpoint.clone();
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    incoming = ep_accept.accept() => {
                        let Some(connecting) = incoming else {
                            break;
                        };
                        tokio::spawn(async move {
                            match connecting.await {
                                Ok(conn) => handle_quic_connection(conn, target_ports).await,
                                Err(err) => warn!("QUIC mux handshake failed: {err}"),
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            listen_addr,
            endpoint,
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
        self.endpoint.close(0u32.into(), b"shutdown");
        if let Some(handle) = self.accept_task.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for QuicMuxServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.endpoint.close(0u32.into(), b"drop");
    }
}

async fn handle_quic_connection(conn: Connection, target_ports: SunshinePortSet) {
    let conn_streams = conn.clone();
    let stream_task = tokio::spawn(async move {
        while let Ok((mut send, mut recv)) = conn_streams.accept_bi().await {
            tokio::spawn(async move {
                let mut hdr = [0u8; MUX_HEADER_LEN];
                if recv.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                let Some(channel) = decode_tcp_header(hdr) else {
                    return;
                };
                let dst_port = channel.port_in(target_ports);
                match TcpStream::connect(("127.0.0.1", dst_port)).await {
                    Ok(mut tcp) => {
                        let _ = tcp.set_nodelay(true);
                        let (mut tcp_r, mut tcp_w) = tcp.split();
                        let c2s = tokio::io::copy(&mut recv, &mut tcp_w);
                        let s2c = tokio::io::copy(&mut tcp_r, &mut send);
                        let _ = tokio::join!(c2s, s2c);
                        let _ = send.finish();
                    }
                    Err(err) => warn!("QUIC mux TCP connect 127.0.0.1:{dst_port} failed: {err}"),
                }
            });
        }
    });

    // Unreliable QUIC datagrams -> local Sunshine UDP sockets
    let mut local_udp: HashMap<LogicalUdpPort, Arc<UdpSocket>> = HashMap::new();
    let mut reply_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    while let Ok(datagram) = conn.read_datagram().await {
        let Some((channel, payload)) = decode_udp_frame(&datagram) else {
            continue;
        };
        let sock = if let Some(existing) = local_udp.get(&channel) {
            Arc::clone(existing)
        } else {
            let dst_port = channel.port_in(target_ports);
            match bind_tuned_udp_socket(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)) {
                Ok(s) => {
                    if s.connect(("127.0.0.1", dst_port)).await.is_err() {
                        continue;
                    }
                    let sock = Arc::new(s);
                    let rx_sock = Arc::clone(&sock);
                    let conn_tx = conn.clone();
                    reply_tasks.push(tokio::spawn(async move {
                        let mut buf = vec![0u8; MAX_UDP_PAYLOAD];
                        while let Ok(n) = rx_sock.recv(&mut buf).await {
                            let frame = encode_udp_frame(channel, &buf[..n]);
                            if conn_tx.send_datagram(frame.into()).is_err() {
                                break;
                            }
                        }
                    }));
                    local_udp.insert(channel, Arc::clone(&sock));
                    sock
                }
                Err(_) => continue,
            }
        };
        let _ = sock.send(payload).await;
    }

    stream_task.abort();
    for t in reply_tasks {
        t.abort();
    }
}

/// Client-side Direct QUIC multiplexer exposing local Moonlight TCP+UDP ports on `127.0.0.1`
/// and carrying all 7 channels over one single encrypted QUIC UDP connection.
pub struct QuicMuxClient {
    endpoint: Endpoint,
    connection: Connection,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl QuicMuxClient {
    pub async fn connect(
        local_ports: SunshinePortSet,
        remote_addr: SocketAddr,
    ) -> Result<Self> {
        let mut rustls_cfg = build_rustls_client_config();
        rustls_cfg.alpn_protocols = vec![QUIC_ALPN.to_vec()];
        let quic_crypto = QuicClientConfig::try_from(rustls_cfg)
            .map_err(|e| anyhow::anyhow!("failed to build QUIC client crypto: {e}"))?;
        let mut client_cfg = ClientConfig::new(Arc::new(quic_crypto));
        client_cfg.transport_config(build_quic_transport_config());

        let mut endpoint = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))?;
        endpoint.set_default_client_config(client_cfg);

        let connection = endpoint
            .connect(remote_addr, "fluxdesk.local")
            .with_context(|| format!("failed to initiate QUIC mux to {remote_addr}"))?
            .await
            .with_context(|| format!("QUIC mux handshake failed with {remote_addr}"))?;

        let mut tasks = Vec::new();

        // Bind local TCP ports -> QUIC bidirectional streams
        for channel in LogicalTcpPort::ALL {
            let port = channel.port_in(local_ports);
            let listener = TcpListener::bind(("127.0.0.1", port))
                .await
                .with_context(|| format!("failed to bind local QUIC TCP port 127.0.0.1:{port}"))?;
            let conn_tcp = connection.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((mut tcp, _)) = listener.accept().await else {
                        break;
                    };
                    let conn_stream = conn_tcp.clone();
                    tokio::spawn(async move {
                        let _ = tcp.set_nodelay(true);
                        let Ok((mut send, mut recv)) = conn_stream.open_bi().await else {
                            return;
                        };
                        let hdr = encode_tcp_header(channel);
                        if send.write_all(&hdr).await.is_err() {
                            return;
                        }
                        let (mut tcp_r, mut tcp_w) = tcp.split();
                        let c2s = tokio::io::copy(&mut tcp_r, &mut send);
                        let s2c = tokio::io::copy(&mut recv, &mut tcp_w);
                        let _ = tokio::join!(c2s, s2c);
                        let _ = send.finish();
                    });
                }
            }));
        }

        // Bind local UDP ports -> QUIC unreliable datagrams
        let mut udp_map: HashMap<LogicalUdpPort, (Arc<UdpSocket>, Arc<Mutex<Option<SocketAddr>>>)> =
            HashMap::new();
        for channel in LogicalUdpPort::ALL {
            let port = channel.port_in(local_ports);
            let sock = Arc::new(bind_tuned_udp_socket(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
            ))?);
            udp_map.insert(channel, (sock, Arc::new(Mutex::new(None))));
        }

        let conn_rx = connection.clone();
        let dispatch_map = udp_map.clone();
        tasks.push(tokio::spawn(async move {
            while let Ok(datagram) = conn_rx.read_datagram().await {
                let Some((channel, payload)) = decode_udp_frame(&datagram) else {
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

        for (channel, (local_sock, peer_slot)) in udp_map {
            let conn_tx = connection.clone();
            tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; MAX_UDP_PAYLOAD];
                while let Ok((n, src)) = local_sock.recv_from(&mut buf).await {
                    {
                        let mut guard = peer_slot.lock().await;
                        *guard = Some(src);
                    }
                    let frame = encode_udp_frame(channel, &buf[..n]);
                    if conn_tx.send_datagram(frame.into()).is_err() {
                        break;
                    }
                }
            }));
        }

        Ok(Self {
            endpoint,
            connection,
            tasks,
        })
    }
}

impl Drop for QuicMuxClient {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        self.connection.close(0u32.into(), b"session_end");
        self.endpoint.close(0u32.into(), b"session_end");
    }
}
