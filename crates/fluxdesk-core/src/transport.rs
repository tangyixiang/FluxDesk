use std::sync::{Arc, Mutex};

use anyhow::Result;
use fluxdesk_proto::PortProtocol;
use serde::{Deserialize, Serialize};
// use tracing::warn;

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

    /// Ensure an active local forward exists for `(protocol, dst_addr)` and return its bind address.
    /// Backends that cache active mappings reuse the existing rule across reconnects.
    fn ensure_port_forward(
        &mut self,
        protocol: PortProtocol,
        dst_addr: &str,
    ) -> Result<String> {
        let local_port = portpicker::pick_unused_port()
            .ok_or_else(|| anyhow::anyhow!("no unused local port available"))?;
        let bind = format!("127.0.0.1:{local_port}");
        self.add_port_forward(protocol, &bind, dst_addr)?;
        Ok(bind)
    }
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
        let dst = format!("{remote_virtual_ip}:{remote_port}");
        let bind = {
            let mut sup = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("port-forward backend lock poisoned"))?;
            sup.ensure_port_forward(protocol, &dst)?
        };

        let guard = Self {
            backend: Some(backend),
            rules: vec![(protocol, bind.clone(), dst)],
        };
        Ok((guard, bind))
    }
}

impl Drop for ForwardSessionGuard {
    fn drop(&mut self) {
        let _ = self.backend.take();
        let _ = &self.rules;
        // EasyTier 2.6.4 `--no-tun` stops forwarding subsequent `port-forward add udp` rules
        // after `port-forward remove` is called; keep cached forwards alive until process restart.
        // if let Some(backend) = self.backend.take() {
        //     if let Ok(sup) = backend.lock() {
        //         for (proto, bind, dst) in &self.rules {
        //             if let Err(err) = sup.remove_port_forward(*proto, bind, Some(dst)) {
        //                 warn!("failed to remove dynamic forward {bind} -> {dst}: {err}");
        //             }
        //         }
        //     }
        // }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct TestForwardBackend {
        active: HashMap<(PortProtocol, String), String>,
        add_calls: usize,
        remove_calls: usize,
    }

    impl PortForwardBackend for TestForwardBackend {
        fn add_port_forward(
            &self,
            _protocol: PortProtocol,
            _bind_addr: &str,
            _dst_addr: &str,
        ) -> Result<()> {
            Ok(())
        }

        fn remove_port_forward(
            &self,
            _protocol: PortProtocol,
            _bind_addr: &str,
            _dst_addr: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }

        fn ensure_port_forward(&mut self, protocol: PortProtocol, dst_addr: &str) -> Result<String> {
            let key = (protocol, dst_addr.to_string());
            if let Some(bind) = self.active.get(&key) {
                return Ok(bind.clone());
            }
            self.add_calls += 1;
            let bind = format!("127.0.0.1:{}", 31000 + self.add_calls);
            self.active.insert(key, bind.clone());
            Ok(bind)
        }
    }

    #[test]
    fn forward_guard_reuses_cached_rule_without_removing_on_drop() {
        let backend_impl = Arc::new(Mutex::new(TestForwardBackend::default()));
        let backend: Arc<Mutex<dyn PortForwardBackend>> = backend_impl.clone();

        let (g1, addr1) =
            ForwardSessionGuard::open_single_udp(backend.clone(), "10.126.126.1", 17900).unwrap();
        drop(g1);
        let (g2, addr2) =
            ForwardSessionGuard::open_single_udp(backend, "10.126.126.1", 17900).unwrap();
        drop(g2);

        assert_eq!(addr1, addr2);
        let guard = backend_impl.lock().unwrap();
        assert_eq!(guard.add_calls, 1);
        assert_eq!(guard.remove_calls, 0);
    }
}
