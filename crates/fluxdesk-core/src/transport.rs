use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use fluxdesk_proto::{PortProtocol, SunshinePortSet};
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
    pub moonlight_host_port: String,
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

    pub fn open_sunshine_block(
        backend: Arc<Mutex<dyn PortForwardBackend>>,
        remote_virtual_ip: &str,
        remote_base_port: u16,
    ) -> Result<(Self, StreamEndpoint)> {
        let port_set = SunshinePortSet::from_base(remote_base_port)
            .ok_or_else(|| anyhow::anyhow!("invalid remote Sunshine base port {remote_base_port}"))?;
        let mut added: Vec<(PortProtocol, String, String)> = Vec::new();

        {
            let sup = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("port-forward backend lock poisoned"))?;
            for rule in port_set.streaming_rules() {
                let bind = format!("127.0.0.1:{}", rule.port);
                let dst = format!("{remote_virtual_ip}:{}", rule.port);
                if let Err(err) = sup.add_port_forward(rule.protocol, &bind, &dst) {
                    for (proto, b, d) in &added {
                        let _ = sup.remove_port_forward(*proto, b.as_str(), Some(d.as_str()));
                    }
                    bail!("failed to add dynamic forward {bind} -> {dst}: {err}");
                }
                added.push((rule.protocol, bind, dst));
            }
        }

        let guard = Self {
            backend: Some(backend),
            rules: added,
        };
        let endpoint = StreamEndpoint {
            moonlight_host_port: format!("127.0.0.1:{remote_base_port}"),
            route: RouteKind::EasyTierP2p,
            is_wan_tunnel: true,
        };
        Ok((guard, endpoint))
    }

    pub fn open_single_tcp(
        backend: Arc<Mutex<dyn PortForwardBackend>>,
        remote_virtual_ip: &str,
        remote_port: u16,
    ) -> Result<(Self, String)> {
        let local_port = portpicker::pick_unused_port()
            .ok_or_else(|| anyhow::anyhow!("no unused local TCP port available"))?;
        let bind = format!("127.0.0.1:{local_port}");
        let dst = format!("{remote_virtual_ip}:{remote_port}");

        {
            let sup = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("port-forward backend lock poisoned"))?;
            sup.add_port_forward(PortProtocol::Tcp, &bind, &dst)?;
        }

        let guard = Self {
            backend: Some(backend),
            rules: vec![(PortProtocol::Tcp, bind.clone(), dst)],
        };
        Ok((guard, bind))
    }

    /// Opens only ONE TCP + ONE UDP dynamic forward to a remote peer's `mux_port`,
    /// carrying all 7 Sunshine ports via v1.5 lightweight single-port multiplexing.
    pub fn open_single_mux_pair(
        backend: Arc<Mutex<dyn PortForwardBackend>>,
        remote_virtual_ip: &str,
        remote_mux_port: u16,
    ) -> Result<(Self, String, String)> {
        let local_tcp_port = portpicker::pick_unused_port()
            .ok_or_else(|| anyhow::anyhow!("no unused local TCP port available for mux"))?;
        let local_udp_port = portpicker::pick_unused_port()
            .ok_or_else(|| anyhow::anyhow!("no unused local UDP port available for mux"))?;
        let bind_tcp = format!("127.0.0.1:{local_tcp_port}");
        let bind_udp = format!("127.0.0.1:{local_udp_port}");
        let dst = format!("{remote_virtual_ip}:{remote_mux_port}");

        {
            let sup = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("port-forward backend lock poisoned"))?;
            sup.add_port_forward(PortProtocol::Tcp, &bind_tcp, &dst)?;
            if let Err(err) = sup.add_port_forward(PortProtocol::Udp, &bind_udp, &dst) {
                let _ = sup.remove_port_forward(PortProtocol::Tcp, &bind_tcp, Some(&dst));
                bail!("failed to add UDP mux forward {bind_udp} -> {dst}: {err}");
            }
        }

        let guard = Self {
            backend: Some(backend),
            rules: vec![
                (PortProtocol::Tcp, bind_tcp.clone(), dst.clone()),
                (PortProtocol::Udp, bind_udp.clone(), dst),
            ],
        };
        Ok((guard, bind_tcp, bind_udp))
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
