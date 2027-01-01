use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use fluxdesk_platform::{ManagedChild, configure_background_command};
use fluxdesk_proto::PortProtocol;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::{BinaryOverrides, EasyTierConfig};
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
    attached_external: bool,
    last_external_alive_at: Option<std::time::Instant>,
    active_forwards: HashMap<(PortProtocol, String), String>,
}

impl EasyTierSupervisor {
    pub fn new(core_bin: PathBuf, cli_bin: PathBuf, rpc_portal_port: u16) -> Self {
        Self {
            core_bin,
            cli_bin,
            rpc_portal: format!("127.0.0.1:{rpc_portal_port}"),
            child: None,
            attached_external: false,
            last_external_alive_at: None,
            active_forwards: HashMap::new(),
        }
    }

    /// Attach to an already-running `easytier-core` RPC portal owned by `FluxDeskService`
    /// without spawning or terminating the background daemon process.
    pub fn attach_existing(core_bin: PathBuf, cli_bin: PathBuf, rpc_portal_port: u16) -> Self {
        Self {
            core_bin,
            cli_bin,
            rpc_portal: format!("127.0.0.1:{rpc_portal_port}"),
            child: None,
            attached_external: true,
            last_external_alive_at: None,
            active_forwards: HashMap::new(),
        }
    }

    pub fn matches_external_attachment(&self, cli_bin: &Path, rpc_portal_port: u16) -> bool {
        self.attached_external
            && self.cli_bin == cli_bin
            && self.rpc_portal == format!("127.0.0.1:{rpc_portal_port}")
    }

    pub fn rpc_portal(&self) -> &str {
        &self.rpc_portal
    }

    pub fn is_running(&mut self) -> bool {
        if self.attached_external {
            if self
                .last_external_alive_at
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(500))
            {
                return true;
            }
            let alive = self.query_node().is_ok();
            self.last_external_alive_at = alive.then(std::time::Instant::now);
            return alive;
        }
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
        cleanup_stale_easytier_processes(&self.rpc_portal, cfg.listener_port);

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
            &format!("udp://0.0.0.0:{}", cfg.listener_port),
            "-l",
            &format!("tcp://0.0.0.0:{}", cfg.listener_port),
        ]);

        let proxy_tun_active = fluxdesk_platform::is_proxy_tun_active();
        if proxy_tun_active {
            cmd.args(["--bind-device", "true"]);
            if fluxdesk_platform::local_global_ipv6_addresses().is_empty() {
                // Ignore fake proxy TUN IPv6 interfaces (e.g. fd00:1234:ffff::10) when no real
                // global IPv6 connectivity exists.
                cmd.args(["--disable-ipv6", "true"]);
            }
            let domestic_stun = crate::mux::stun::resolve_domestic_stun_servers_physical_v4_sync(
                std::time::Duration::from_millis(500),
            );
            if !domestic_stun.is_empty() {
                cmd.arg("--stun-servers");
                for sa in &domestic_stun {
                    cmd.arg(sa.to_string());
                }
                info!(
                    "proxy TUN detected; launching easytier-core with --bind-device true and {} physical-DNS domestic STUN server(s)",
                    domestic_stun.len()
                );
            } else {
                info!("proxy TUN detected; launching easytier-core with --bind-device true");
            }
        }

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
            let trimmed = peer.trim();
            if trimmed.is_empty() {
                continue;
            }
            let effective_peer = if proxy_tun_active {
                resolve_peer_uri_via_physical_dns(trimmed)
            } else {
                trimmed.to_string()
            };
            cmd.args(["-p", &effective_peer]);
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
        if self.attached_external {
            self.attached_external = false;
            return;
        }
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

/// If a peer URI (e.g. `tcp://relay.example.com:11010`) uses a domain name while a proxy TUN
/// with Fake-IP DNS is active, resolve its real IPv4 directly over the physical interface so
/// `easytier-core --bind-device true` never attempts to connect to `198.18.0.0/15`.
fn resolve_peer_uri_via_physical_dns(uri: &str) -> String {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return uri.to_string();
    };
    if rest.starts_with('[') {
        return uri.to_string();
    }
    let Some((host, port_str)) = rest.rsplit_once(':') else {
        return uri.to_string();
    };
    if host.parse::<std::net::IpAddr>().is_ok() {
        return uri.to_string();
    }
    let resolved = fluxdesk_platform::resolve_ipv4_direct_via_physical_if(
        host,
        std::time::Duration::from_millis(600),
    );
    if let Some(ip) = resolved.first() {
        format!("{scheme}://{ip}:{port_str}")
    } else {
        uri.to_string()
    }
}

/// Check whether `candidate` resolves to an existing regular file strictly inside `base_dir`.
pub fn is_path_within_dir(base_dir: &Path, candidate: &Path) -> bool {
    let (Ok(base_canon), Ok(cand_canon)) = (
        std::fs::canonicalize(base_dir),
        std::fs::canonicalize(candidate),
    ) else {
        return false;
    };
    cand_canon.is_file() && cand_canon.starts_with(&base_canon)
}

/// Whether external `BinaryOverrides` paths outside the protected FluxDesk install directory
/// must be rejected (always enforced in release builds and under `LocalSystem` service context).
pub fn enforce_strict_binary_overrides() -> bool {
    cfg!(not(debug_assertions)) || fluxdesk_platform::is_running_as_system()
}

/// Validate a single configured binary override path under the active privilege/build policy.
pub fn is_allowed_binary_override(candidate: &Path) -> bool {
    if !enforce_strict_binary_overrides() {
        return candidate.is_file();
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(install_dir) = exe.parent() else {
        return false;
    };
    is_path_within_dir(install_dir, candidate)
}

/// Validate `BinaryOverrides` before persisting or applying them inside privileged service IPC.
pub fn validate_binary_overrides(overrides: &BinaryOverrides) -> Result<()> {
    for (label, opt) in [
        ("easytier_core", overrides.easytier_core.as_deref()),
        ("easytier_cli", overrides.easytier_cli.as_deref()),
    ] {
        if let Some(path) = opt {
            if !is_allowed_binary_override(path) {
                bail!(
                    "安全策略拒绝安装目录外的组件路径 ({label}: {})",
                    path.display()
                );
            }
        }
    }
    Ok(())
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

    let safe_override = |opt: Option<&Path>, label: &str| -> Option<PathBuf> {
        let p = opt?;
        if is_allowed_binary_override(p) {
            Some(p.to_path_buf())
        } else {
            warn!(
                "ignoring untrusted EasyTier binary override for {label}: {}",
                p.display()
            );
            None
        }
    };

    let core = safe_override(override_core, "easytier_core")
        .or_else(|| find_near_executable("easytier", core_name))
        .or_else(|| find_binary_recursive(managed_root, core_name));

    let cli = safe_override(override_cli, "easytier_cli")
        .or_else(|| find_near_executable("easytier", cli_name))
        .or_else(|| find_binary_recursive(managed_root, cli_name));

    match (core, cli) {
        (Some(c), Some(l)) => Some((c, l)),
        _ => None,
    }
}

#[cfg(unix)]
fn cleanup_stale_easytier_processes(rpc_portal: &str, listener_port: u16) {
    let Ok(output) = Command::new("ps")
        .args(["-ax", "-o", "pid=,ppid=,command="])
        .output()
    else {
        return;
    };
    if !output.status.success() {
        return;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let self_pid = std::process::id();
    for line in stdout.lines() {
        let Some(pid) = parse_stale_easytier_pid(line, self_pid, rpc_portal, listener_port)
        else {
            continue;
        };
        warn!(
            "terminating stale orphaned easytier-core pid={pid} (rpc={rpc_portal}, port={listener_port})"
        );
        terminate_unix_process(pid);
    }
}

#[cfg(not(unix))]
fn cleanup_stale_easytier_processes(_rpc_portal: &str, _listener_port: u16) {}

#[cfg(any(unix, test))]
fn split_first_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(idx) => Some((&s[..idx], s[idx..].trim_start())),
        None => Some((s, "")),
    }
}

#[cfg(any(unix, test))]
fn parse_stale_easytier_pid(
    line: &str,
    self_pid: u32,
    rpc_portal: &str,
    listener_port: u16,
) -> Option<u32> {
    let (pid_str, rest) = split_first_token(line)?;
    let pid: u32 = pid_str.parse().ok()?;
    if pid == 0 || pid == self_pid {
        return None;
    }

    let (ppid_str, cmd) = split_first_token(rest)?;
    let ppid: u32 = ppid_str.parse().ok()?;
    if ppid != 1 {
        return None;
    }

    let exe_part = cmd.split(" --").next()?.trim();
    let exe_name = Path::new(exe_part).file_name()?.to_str()?;
    if exe_name != "easytier-core" {
        return None;
    }

    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    let has_no_tun = tokens.iter().any(|&t| t == "--no-tun");
    let matches_rpc = tokens
        .windows(2)
        .any(|w| w[0] == "-r" && w[1] == rpc_portal);
    let listener_tcp = format!("tcp://0.0.0.0:{listener_port}");
    let listener_udp = format!("udp://0.0.0.0:{listener_port}");
    let matches_listener = tokens
        .iter()
        .any(|&t| t == listener_tcp || t == listener_udp);

    if has_no_tun && (matches_rpc || matches_listener) {
        Some(pid)
    } else {
        None
    }
}

#[cfg(unix)]
fn is_unix_process_alive(pid_str: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid_str])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(unix)]
fn terminate_unix_process(pid: u32) {
    let pid_str = pid.to_string();
    let _ = Command::new("kill")
        .args(["-TERM", &pid_str])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if !is_unix_process_alive(&pid_str) {
            return;
        }
    }

    let _ = Command::new("kill")
        .args(["-KILL", &pid_str])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    for _ in 0..4 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if !is_unix_process_alive(&pid_str) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_path_within_dir, parse_stale_easytier_pid};

    #[test]
    fn path_containment_rejects_external_and_traversal_binaries() {
        let base = std::env::temp_dir().join(format!(
            "fluxdesk-override-test-{}",
            std::process::id()
        ));
        let install = base.join("install");
        let runtime_dir = install.join("runtime").join("easytier");
        let outside = base.join("outside");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let good_bin = runtime_dir.join("easytier-core.exe");
        let evil_bin = outside.join("evil.exe");
        std::fs::write(&good_bin, b"ok").unwrap();
        std::fs::write(&evil_bin, b"evil").unwrap();

        assert!(is_path_within_dir(&install, &good_bin));
        assert!(!is_path_within_dir(&install, &evil_bin));
        assert!(!is_path_within_dir(
            &install,
            &install.join("..").join("outside").join("evil.exe")
        ));
        assert!(!is_path_within_dir(&install, &runtime_dir));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn matches_orphaned_fluxdesk_easytier_process() {
        let line = "19186     1 /Users/imac11/code/FluxDesk/dist/macos/FluxDesk.app/Contents/MacOS/runtime/easytier/easytier-core --network-name sky --network-secret sec --no-tun --latency-first -r 127.0.0.1:15888 -l tcp://0.0.0.0:11010 -l udp://0.0.0.0:11010";
        assert_eq!(
            parse_stale_easytier_pid(line, 99999, "127.0.0.1:15888", 11010),
            Some(19186)
        );
    }

    #[test]
    fn matches_path_with_spaces() {
        let line = "  421 1 /Applications/FluxDesk App/FluxDesk.app/Contents/MacOS/runtime/easytier/easytier-core --network-name sky --no-tun -r 127.0.0.1:15888";
        assert_eq!(
            parse_stale_easytier_pid(line, 99999, "127.0.0.1:15888", 11010),
            Some(421)
        );
    }

    #[test]
    fn ignores_non_orphan_or_unrelated_processes() {
        let non_orphan = "19186 19000 /Applications/FluxDesk.app/Contents/MacOS/runtime/easytier/easytier-core --no-tun -r 127.0.0.1:15888";
        assert_eq!(
            parse_stale_easytier_pid(non_orphan, 99999, "127.0.0.1:15888", 11010),
            None
        );

        let other_ports = "19186 1 /usr/local/bin/easytier-core --no-tun -r 127.0.0.1:16888 -l tcp://0.0.0.0:110100";
        assert_eq!(
            parse_stale_easytier_pid(other_ports, 99999, "127.0.0.1:15888", 11010),
            None
        );

        let grep_line = "20073 1 grep easytier-core --no-tun -r 127.0.0.1:15888";
        assert_eq!(
            parse_stale_easytier_pid(grep_line, 99999, "127.0.0.1:15888", 11010),
            None
        );
    }

    #[test]
    fn matches_external_attachment_preserves_cache_identity() {
        use std::path::{Path, PathBuf};
        let core = PathBuf::from("C:/FluxDesk/easytier-core.exe");
        let cli = PathBuf::from("C:/FluxDesk/easytier-cli.exe");
        let ext = super::EasyTierSupervisor::attach_existing(core.clone(), cli.clone(), 15888);
        assert!(ext.matches_external_attachment(&cli, 15888));
        assert!(!ext.matches_external_attachment(&cli, 15889));
        assert!(!ext.matches_external_attachment(Path::new("C:/Other/easytier-cli.exe"), 15888));

        let owned = super::EasyTierSupervisor::new(core, cli.clone(), 15888);
        assert!(!owned.matches_external_attachment(&cli, 15888));
    }
}
