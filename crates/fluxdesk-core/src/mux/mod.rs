pub mod protocol;
pub mod quic_mux;
pub mod tcp_mux;
pub mod udp_mux;

use std::net::SocketAddr;

use anyhow::Result;
use fluxdesk_proto::{DeviceIdentity, SunshinePortSet};

use crate::mux::quic_mux::{QuicMuxClient, QuicMuxServer};
use crate::mux::tcp_mux::{TcpMuxClient, TcpMuxServer};
use crate::mux::udp_mux::{UdpMuxClient, UdpMuxServer};

/// Host-side v1.5 single-port data multiplexer hosting:
/// 1) Lightweight unencrypted TCP+UDP mux on `mux_port` (zero double-encryption inside EasyTier)
/// 2) Direct encrypted QUIC Stream+Datagram mux on `mux_port + 1` (single UDP port for direct LAN/WAN)
pub struct MuxServer {
    tcp: TcpMuxServer,
    udp: UdpMuxServer,
    quic: QuicMuxServer,
}

impl MuxServer {
    pub async fn start(
        identity: &DeviceIdentity,
        hostname: &str,
        mux_port: u16,
        target_ports: SunshinePortSet,
    ) -> Result<Self> {
        let quic_port = if mux_port == 0 {
            0
        } else {
            mux_port.saturating_add(1)
        };
        let tcp = TcpMuxServer::start(mux_port, target_ports).await?;
        let udp = UdpMuxServer::start(mux_port, target_ports).await?;
        let quic = QuicMuxServer::start(identity, hostname, quic_port, target_ports).await?;
        Ok(Self { tcp, udp, quic })
    }

    pub fn lightweight_tcp_addr(&self) -> SocketAddr {
        self.tcp.listen_addr()
    }

    pub fn lightweight_udp_addr(&self) -> SocketAddr {
        self.udp.listen_addr()
    }

    pub fn quic_addr(&self) -> SocketAddr {
        self.quic.listen_addr()
    }

    pub async fn shutdown(self) {
        self.tcp.shutdown().await;
        self.udp.shutdown().await;
        self.quic.shutdown().await;
    }
}

/// Client-side RAII guard holding active single-port mux listeners for a streaming session.
pub enum MuxClientGuard {
    None,
    Lightweight {
        _tcp: TcpMuxClient,
        _udp: UdpMuxClient,
    },
    Quic {
        _quic: QuicMuxClient,
    },
}

impl MuxClientGuard {
    pub async fn start_lightweight(
        local_ports: SunshinePortSet,
        remote_tcp_addr: String,
        remote_udp_addr: String,
    ) -> Result<Self> {
        let tcp = TcpMuxClient::start(local_ports, remote_tcp_addr).await?;
        let udp = UdpMuxClient::start(local_ports, remote_udp_addr).await?;
        Ok(Self::Lightweight {
            _tcp: tcp,
            _udp: udp,
        })
    }

    pub async fn start_quic(
        local_ports: SunshinePortSet,
        remote_quic_addr: SocketAddr,
    ) -> Result<Self> {
        let quic = QuicMuxClient::connect(local_ports, remote_quic_addr).await?;
        Ok(Self::Quic { _quic: quic })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};

    use super::*;
    use crate::mux::protocol::{LogicalTcpPort, LogicalUdpPort};

    async fn spawn_echo_sunshine_block(ports: SunshinePortSet) -> Vec<tokio::task::JoinHandle<()>> {
        let mut handles = Vec::new();

        for ch in LogicalTcpPort::ALL {
            let p = ch.port_in(ports);
            let listener = TcpListener::bind(("127.0.0.1", p)).await.unwrap();
            handles.push(tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 256];
                        if let Ok(n) = s.read(&mut buf).await {
                            let _ = s.write_all(&buf[..n]).await;
                        }
                    });
                }
            }));
        }

        for ch in LogicalUdpPort::ALL {
            let p = ch.port_in(ports);
            let sock = UdpSocket::bind(("127.0.0.1", p)).await.unwrap();
            handles.push(tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                while let Ok((n, src)) = sock.recv_from(&mut buf).await {
                    let _ = sock.send_to(&buf[..n], src).await;
                }
            }));
        }

        handles
    }

    async fn verify_all_7_channels(client_ports: SunshinePortSet) {
        for ch in LogicalTcpPort::ALL {
            let port = ch.port_in(client_ports);
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let msg = format!("tcp-ch-{:?}", ch);
            s.write_all(msg.as_bytes()).await.unwrap();
            let mut resp = vec![0u8; msg.len()];
            s.read_exact(&mut resp).await.unwrap();
            assert_eq!(resp, msg.as_bytes());
        }

        for ch in LogicalUdpPort::ALL {
            let port = ch.port_in(client_ports);
            let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let msg = format!("udp-ch-{:?}", ch);
            sock.send_to(msg.as_bytes(), ("127.0.0.1", port))
                .await
                .unwrap();
            let mut resp = vec![0u8; 128];
            let (n, _) = tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut resp))
                .await
                .expect("UDP echo timed out")
                .unwrap();
            assert_eq!(&resp[..n], msg.as_bytes());
        }
    }

    fn pick_available_sunshine_block(start_base: u16) -> SunshinePortSet {
        let mut base = start_base;
        for _ in 0..200 {
            if let Some(ports) = SunshinePortSet::from_base(base) {
                let tcp_ok = LogicalTcpPort::ALL
                    .iter()
                    .map(|ch| std::net::TcpListener::bind(("127.0.0.1", ch.port_in(ports))))
                    .collect::<std::io::Result<Vec<_>>>();
                let udp_ok = LogicalUdpPort::ALL
                    .iter()
                    .map(|ch| std::net::UdpSocket::bind(("127.0.0.1", ch.port_in(ports))))
                    .collect::<std::io::Result<Vec<_>>>();
                if tcp_ok.is_ok() && udp_ok.is_ok() {
                    return ports;
                }
            }
            base = base.wrapping_add(100);
            if base < 20000 || base > 60000 {
                base = 20089;
            }
        }
        panic!("no available SunshinePortSet block found starting at {start_base}");
    }

    #[tokio::test]
    async fn lightweight_single_port_mux_forwards_all_7_sunshine_channels() {
        let host_ports = pick_available_sunshine_block(41189);
        let echoes = spawn_echo_sunshine_block(host_ports).await;
        let client_ports = pick_available_sunshine_block(41289);

        let tcp_srv = TcpMuxServer::start(0, host_ports).await.unwrap();
        let udp_srv = UdpMuxServer::start(0, host_ports).await.unwrap();

        let _client = MuxClientGuard::start_lightweight(
            client_ports,
            format!("127.0.0.1:{}", tcp_srv.listen_addr().port()),
            format!("127.0.0.1:{}", udp_srv.listen_addr().port()),
        )
        .await
        .unwrap();

        verify_all_7_channels(client_ports).await;

        drop(_client);
        tcp_srv.shutdown().await;
        udp_srv.shutdown().await;
        for h in echoes {
            h.abort();
        }
    }

    #[tokio::test]
    async fn direct_quic_single_port_mux_forwards_tcp_streams_and_udp_datagrams() {
        let host_ports = pick_available_sunshine_block(41389);
        let echoes = spawn_echo_sunshine_block(host_ports).await;
        let client_ports = pick_available_sunshine_block(41489);

        let identity = DeviceIdentity::generate();
        let quic_srv = QuicMuxServer::start(&identity, "quic-host", 0, host_ports)
            .await
            .unwrap();
        let remote_addr = SocketAddr::from(([127, 0, 0, 1], quic_srv.listen_addr().port()));

        let _client = MuxClientGuard::start_quic(client_ports, remote_addr)
            .await
            .unwrap();

        verify_all_7_channels(client_ports).await;

        drop(_client);
        quic_srv.shutdown().await;
        for h in echoes {
            h.abort();
        }
    }
}
