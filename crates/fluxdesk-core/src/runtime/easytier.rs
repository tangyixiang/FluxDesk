use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use fluxdesk_platform::{ManagedChild, configure_background_command};
use fluxdesk_proto::PortProtocol;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::config::EasyTierConfig;
use crate::runtime::fs_util::{find_binary_recursive, find_near_executable};
use crate::transport::PortForwardBackend;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EasyTierPeer {
    pub cidr: String,
    pub ipv4: String,
    pub hostname: String,
    pub cost: String,
    pub lat_ms: Option<f64>,
    pub loss_rate: String,
    pub rx_bytes: String,
    pub tx_bytes: String,
    pub tunnel_proto: String,
    pub nat_type: String,
    pub id: String,
    pub version: String,
}

#[derive(Debug, Deserialize)]
struct RawEasyTierPeer {
    cidr: String,
    ipv4: String,
    hostname: String,
    cost: String,
    lat_ms: String,
    loss_rate: String,
    rx_bytes: String,
    tx_bytes: String,
    tunnel_proto: String,
    nat_type: String,
    id: String,
    version: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EasyTierNodeInfo {
    pub peer_id: u64,
    pub ipv4_addr: Option<String>,
    pub hostname: String,
    pub version: String,
}

pub struct EasyTierSupervisor {
    core_bin: PathBuf,
    cli_bin: PathBuf,
    rpc_portal: String,
    child: Option<ManagedChild>,
    active_forwards: HashMap<(PortProtocol, String), String>,
}

impl EasyTierSupervisor {
    pub fn new(core_bin: PathBuf, cli_bin: PathBuf, rpc_portal_port: u16) -> Self {
        Self {
            core_bin,
            cli_bin,
            rpc_portal: format!("127.0.0.1:{rpc_portal_port}"),
            child: None,
            active_forwards: HashMap::new(),
        }
    }

    pub fn rpc_portal(&self) -> &str {
        &self.rpc_portal
    }

    pub fn is_running(&mut self) -> bool {
        match &mut self.child {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn start(&mut self, cfg: &EasyTierConfig, hostname: &str) -> Result<()> {
        if !cfg.is_configured() {
            bail!("EasyTier network_name and network_secret must be configured before starting");
        }
        self.stop();

        let mut cmd = Command::new(&self.core_bin);
        cmd.args([
            "--network-name",
            cfg.network_name.trim(),
            "--network-secret",
            cfg.network_secret.trim(),
            "--no-tun",
            "--latency-first",
            "--multi-thread",
            "--hostname",
            hostname,
            "-r",
            &self.rpc_portal,
            "-l",
            &format!("tcp://0.0.0.0:{}", cfg.listener_port),
            "-l",
            &format!("udp://0.0.0.0:{}", cfg.listener_port),
        ]);

        if let Some(ip) = cfg
            .static_ipv4
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cmd.args(["-i", ip]);
        } else if cfg.dhcp {
            cmd.arg("-d");
        }

        for peer in cfg.effective_peers() {
            if !peer.trim().is_empty() {
                cmd.args(["-p", peer.trim()]);
            }
        }

        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = ManagedChild::spawn("easytier-core", cmd)?;
        std::thread::sleep(std::time::Duration::from_millis(150));
        if let Ok(Some(status)) = child.try_wait() {
            bail!(
                "easytier-core exited immediately ({status}); check listener port {}, RPC {}, or peer addresses",
                cfg.listener_port,
                self.rpc_portal
            );
        }
        info!(
            "started easytier-core pid={} rpc={}",
            child.id(),
            self.rpc_portal
        );
        self.child = Some(child);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.active_forwards.clear();
        if let Some(mut child) = self.child.take() {
            child.stop();
        }
    }

    pub fn query_peers(&self) -> Result<Vec<EasyTierPeer>> {
        let mut cmd = Command::new(&self.cli_bin);
        configure_background_command(&mut cmd);
        let output = cmd
            .args(["-p", &self.rpc_portal, "-o", "json", "peer"])
            .output()
            .with_context(|| format!("failed to run {}", self.cli_bin.display()))?;
        if !output.status.success() {
            bail!(
                "easytier-cli peer failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let raw: Vec<RawEasyTierPeer> = serde_json::from_slice(&output.stdout)
            .context("failed to parse easytier-cli peer JSON")?;
        Ok(raw
            .into_iter()
            .map(|p| EasyTierPeer {
                lat_ms: p.lat_ms.trim().parse::<f64>().ok(),
                cidr: p.cidr,
                ipv4: p.ipv4,
                hostname: p.hostname,
                cost: p.cost,
                loss_rate: p.loss_rate,
                rx_bytes: p.rx_bytes,
                tx_bytes: p.tx_bytes,
                tunnel_proto: p.tunnel_proto,
                nat_type: p.nat_type,
                id: p.id,
                version: p.version,
            })
            .collect())
    }

    pub fn query_node(&self) -> Result<EasyTierNodeInfo> {
        let mut cmd = Command::new(&self.cli_bin);
        configure_background_command(&mut cmd);
        let output = cmd
            .args(["-p", &self.rpc_portal, "-o", "json", "node"])
            .output()
            .with_context(|| format!("failed to run {}", self.cli_bin.display()))?;
        if !output.status.success() {
            bail!(
                "easytier-cli node failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let info: EasyTierNodeInfo = serde_json::from_slice(&output.stdout)
            .context("failed to parse easytier-cli node JSON")?;
        Ok(info)
    }

    pub fn add_port_forward(
        &self,
        protocol: PortProtocol,
        bind_addr: &str,
        dst_addr: &str,
    ) -> Result<()> {
        let mut cmd = Command::new(&self.cli_bin);
        configure_background_command(&mut cmd);
        let output = cmd
            .args([
                "-p",
                &self.rpc_portal,
                "port-forward",
                "add",
                protocol.as_str(),
                bind_addr,
                dst_addr,
            ])
            .output()
            .context("failed to run easytier-cli port-forward add")?;
        if !output.status.success() {
            bail!(
                "easytier-cli port-forward add failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    pub fn remove_port_forward(
        &self,
        protocol: PortProtocol,
        bind_addr: &str,
        dst_addr: Option<&str>,
    ) -> Result<()> {
        let mut cmd = Command::new(&self.cli_bin);
        configure_background_command(&mut cmd);
        cmd.args([
            "-p",
            &self.rpc_portal,
            "port-forward",
            "remove",
            protocol.as_str(),
            bind_addr,
        ]);
        if let Some(dst) = dst_addr {
            cmd.arg(dst);
        }
        let output = cmd
            .output()
            .context("failed to run easytier-cli port-forward remove")?;
        if !output.status.success() {
            bail!(
                "easytier-cli port-forward remove failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }
}

impl PortForwardBackend for EasyTierSupervisor {
    fn add_port_forward(
        &self,
        protocol: PortProtocol,
        bind_addr: &str,
        dst_addr: &str,
    ) -> Result<()> {
        EasyTierSupervisor::add_port_forward(self, protocol, bind_addr, dst_addr)
    }

    fn remove_port_forward(
        &self,
        protocol: PortProtocol,
        bind_addr: &str,
        dst_addr: Option<&str>,
    ) -> Result<()> {
        EasyTierSupervisor::remove_port_forward(self, protocol, bind_addr, dst_addr)
    }

    fn ensure_port_forward(
        &mut self,
        protocol: PortProtocol,
        dst_addr: &str,
    ) -> Result<String> {
        if !self.is_running() {
            self.active_forwards.clear();
            anyhow::bail!("EasyTier is not running");
        }
        let key = (protocol, dst_addr.to_string());
        if let Some(existing_bind) = self.active_forwards.get(&key) {
            return Ok(existing_bind.clone());
        }
        let local_port = portpicker::pick_unused_port()
            .ok_or_else(|| anyhow::anyhow!("no unused local port available"))?;
        let bind = format!("127.0.0.1:{local_port}");
        EasyTierSupervisor::add_port_forward(self, protocol, &bind, dst_addr)?;
        self.active_forwards.insert(key, bind.clone());
        Ok(bind)
    }
}

pub fn locate_easytier_binaries(
    managed_root: &Path,
    override_core: Option<&Path>,
    override_cli: Option<&Path>,
) -> Option<(PathBuf, PathBuf)> {
    let core_name = if cfg!(target_os = "windows") {
        "easytier-core.exe"
    } else {
        "easytier-core"
    };
    let cli_name = if cfg!(target_os = "windows") {
        "easytier-cli.exe"
    } else {
        "easytier-cli"
    };

    let core = override_core
        .filter(|p| p.exists())
        .map(Path::to_path_buf)
        .or_else(|| find_near_executable("easytier", core_name))
        .or_else(|| find_binary_recursive(managed_root, core_name));

    let cli = override_cli
        .filter(|p| p.exists())
        .map(Path::to_path_buf)
        .or_else(|| find_near_executable("easytier", cli_name))
        .or_else(|| find_binary_recursive(managed_root, cli_name));

    match (core, cli) {
        (Some(c), Some(l)) => Some((c, l)),
        _ => None,
    }
}
