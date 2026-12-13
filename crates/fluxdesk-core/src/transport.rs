use std::sync::{Arc, Mutex};

use anyhow::Result;
use fluxdesk_proto::PortProtocol;
use serde::{Deserialize, Serialize};
use tracing::warn;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    LanDirect,
    EasyTierP2p,
    EasyTierRelay,
    Offline,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEndpoint {
    pub quic_addr: String,
    pub route: RouteKind,
    pub is_wan_tunnel: bool,
}

/// Decoupled abstraction for dynamic TCP/UDP port forwarding backends (e.g. EasyTier RPC).
pub trait PortForwardBackend: Send + Sync {
    fn add_port_forward(
        &self,
        protocol: PortProtocol,
        bind_addr: &str,
        dst_addr: &str,
    ) -> Result<()>;

    fn remove_port_forward(
        &self,
        protocol: PortProtocol,
        bind_addr: &str,
        dst_addr: Option<&str>,
    ) -> Result<()>;
}

/// RAII guard that removes dynamic port-forward rules when a session ends.
pub struct ForwardSessionGuard {
    backend: Option<Arc<Mutex<dyn PortForwardBackend>>>,
    rules: Vec<(PortProtocol, String, String)>,
}

impl ForwardSessionGuard {
    pub fn empty() -> Self {
        Self {
            backend: None,
            rules: Vec::new(),
        }
    }

    pub fn open_single_tcp(
        backend: Arc<Mutex<dyn PortForwardBackend>>,
        remote_virtual_ip: &str,
        remote_port: u16,
    ) -> Result<(Self, String)> {
        Self::open_single(backend, PortProtocol::Tcp, remote_virtual_ip, remote_port)
    }

    /// Opens a single UDP forward rule (`udp://127.0.0.1:<local>/<peer_vip>:<quic_port>`)
    /// carrying the unified QUIC control + media connection over EasyTier `--no-tun`.
    pub fn open_single_udp(
        backend: Arc<Mutex<dyn PortForwardBackend>>,
        remote_virtual_ip: &str,
        remote_quic_port: u16,
    ) -> Result<(Self, String)> {
        Self::open_single(backend, PortProtocol::Udp, remote_virtual_ip, remote_quic_port)
    }

    fn open_single(
        backend: Arc<Mutex<dyn PortForwardBackend>>,
        protocol: PortProtocol,
        remote_virtual_ip: &str,
        remote_port: u16,
    ) -> Result<(Self, String)> {
        let local_port = portpicker::pick_unused_port()
            .ok_or_else(|| anyhow::anyhow!("no unused local port available"))?;
        let bind = format!("127.0.0.1:{local_port}");
        let dst = format!("{remote_virtual_ip}:{remote_port}");

        {
            let sup = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("port-forward backend lock poisoned"))?;
            sup.add_port_forward(protocol, &bind, &dst)?;
        }

        let guard = Self {
            backend: Some(backend),
            rules: vec![(protocol, bind.clone(), dst)],
        };
        Ok((guard, bind))
    }
}

impl Drop for ForwardSessionGuard {
    fn drop(&mut self) {
        let Some(backend) = self.backend.take() else {
            return;
        };
        if let Ok(sup) = backend.lock() {
            for (proto, bind, dst) in &self.rules {
                if let Err(err) = sup.remove_port_forward(*proto, bind, Some(dst)) {
                    warn!("failed to remove dynamic forward {bind} -> {dst}: {err}");
                }
            }
        }
    }
}
