use std::net::SocketAddr;

use anyhow::{Context, Result};
use fluxdesk_proto::SunshinePortSet;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::mux::protocol::{
    LogicalTcpPort, MUX_HEADER_LEN, decode_tcp_header, encode_tcp_header,
};

/// Single-port unencrypted TCP multiplexer server for EasyTier tunnel transport.
/// Reads a 2-byte `[version, logical_tcp_id]` header per stream and bridges directly
/// to the local Sunshine TCP port without double-encryption overhead.
pub struct TcpMuxServer {
    listen_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl TcpMuxServer {
    pub async fn start(bind_port: u16, target_ports: SunshinePortSet) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", bind_port))
            .await
            .with_context(|| format!("failed to bind TCP mux server on port {bind_port}"))?;
        let listen_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        info!(
            "FluxDesk TCP Mux listening on {listen_addr} -> Sunshine :{}",
            target_ports.base_port
        );

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut inbound, _)) = accepted else {
                            continue;
                        };
                        tokio::spawn(async move {
                            let _ = inbound.set_nodelay(true);
                            let mut hdr = [0u8; MUX_HEADER_LEN];
                            if inbound.read_exact(&mut hdr).await.is_err() {
                                return;
                            }
                            let Some(channel) = decode_tcp_header(hdr) else {
                                return;
                            };
                            let dst_port = channel.port_in(target_ports);
                            match TcpStream::connect(("127.0.0.1", dst_port)).await {
                                Ok(mut outbound) => {
                                    let _ = outbound.set_nodelay(true);
                                    let _ = copy_bidirectional(&mut inbound, &mut outbound).await;
                                }
                                Err(err) => {
                                    warn!("TCP mux connect 127.0.0.1:{dst_port} failed: {err}");
                                }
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

impl Drop for TcpMuxServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Client-side TCP multiplexer exposing local Moonlight TCP ports on `127.0.0.1`
/// and forwarding every connection to a single remote TCP mux endpoint.
pub struct TcpMuxClient {
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl TcpMuxClient {
    pub async fn start(local_ports: SunshinePortSet, remote_mux_addr: String) -> Result<Self> {
        let mut listeners = Vec::with_capacity(LogicalTcpPort::ALL.len());
        for channel in LogicalTcpPort::ALL {
            let port = channel.port_in(local_ports);
            let listener = TcpListener::bind(("127.0.0.1", port))
                .await
                .with_context(|| format!("failed to bind local Moonlight TCP port 127.0.0.1:{port}"))?;
            listeners.push((channel, listener));
        }

        let mut tasks = Vec::with_capacity(listeners.len());
        for (channel, listener) in listeners {
            let remote = remote_mux_addr.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((mut client_stream, _)) = listener.accept().await else {
                        break;
                    };
                    let remote = remote.clone();
                    tokio::spawn(async move {
                        let _ = client_stream.set_nodelay(true);
                        match TcpStream::connect(&remote).await {
                            Ok(mut upstream) => {
                                let _ = upstream.set_nodelay(true);
                                let hdr = encode_tcp_header(channel);
                                if upstream.write_all(&hdr).await.is_err() {
                                    return;
                                }
                                let _ = copy_bidirectional(&mut client_stream, &mut upstream).await;
                            }
                            Err(err) => {
                                warn!("TCP mux dial {remote} failed: {err}");
                            }
                        }
                    });
                }
            }));
        }

        Ok(Self { tasks })
    }
}

impl Drop for TcpMuxClient {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
