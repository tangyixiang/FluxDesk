use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use fluxdesk_platform::network::is_usable_lan_ipv4;
use fluxdesk_proto::{DeviceKind, OsKind};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

pub const MDNS_SERVICE_TYPE: &str = "_fluxdesk._udp.local.";
const MDNS_RECORD_TTL_SECS: u32 = 30;
const MDNS_VERIFY_TIMEOUT: Duration = Duration::from_millis(1200);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanPeerRecord {
    pub device_id: String,
    pub hostname: String,
    pub os: OsKind,
    pub device_kind: DeviceKind,
    pub ipv4: String,
    pub service_port: u16,
    pub host_enabled: bool,
}

pub struct LanDiscovery {
    daemon: ServiceDaemon,
    self_device_id: String,
    peers: Arc<RwLock<HashMap<String, (String, LanPeerRecord)>>>,
    service_fullname: Option<String>,
}

impl LanDiscovery {
    pub fn start(self_device_id: String) -> Result<Self> {
        let daemon = ServiceDaemon::new().context("failed to initialize mDNS daemon")?;
        let peers: Arc<RwLock<HashMap<String, (String, LanPeerRecord)>>> =
            Arc::new(RwLock::new(HashMap::new()));
        spawn_browse_listener(&daemon, self_device_id.clone(), Arc::clone(&peers))?;

        Ok(Self {
            daemon,
            self_device_id,
            peers,
            service_fullname: None,
        })
    }

    pub fn advertise(
        &mut self,
        device_id: &str,
        hostname: &str,
        os: OsKind,
        service_port: u16,
        host_enabled: bool,
    ) -> Result<()> {
        if let Some(prev) = self.service_fullname.take() {
            let _ = self.daemon.unregister(&prev);
        }

        let instance_name = format!("fluxdesk-{device_id}");
        let host_label = format!("{instance_name}.local.");
        let props = [
            ("device_id", device_id.to_string()),
            ("hostname", hostname.to_string()),
            ("os", os.wire_name().to_string()),
            ("device_type", os.device_kind().wire_name().to_string()),
            ("service_port", service_port.to_string()),
            (
                "host_enabled",
                if host_enabled { "1" } else { "0" }.to_string(),
            ),
        ];

        let mut info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &host_label,
            "",
            service_port,
            &props[..],
        )?
        .enable_addr_auto();
        let _ = info.set_host_ttl(MDNS_RECORD_TTL_SECS);
        let _ = info.set_other_ttl(MDNS_RECORD_TTL_SECS);

        let fullname = info.get_fullname().to_string();
        self.daemon
            .register(info)
            .context("failed to register FluxDesk mDNS service")?;
        self.service_fullname = Some(fullname);
        Ok(())
    }

    /// Issue RFC 6762 mDNS SRV+Address verification probes for every cached peer so
    /// peers that dropped off Wi-Fi or crashed without a goodbye packet are evicted within ~1.2 s.
    pub fn verify_cached_peers(&self) {
        let fullnames: Vec<String> = self
            .peers
            .read()
            .map(|m| m.values().map(|(full, _)| full.clone()).collect())
            .unwrap_or_default();
        for fullname in fullnames {
            let _ = self.daemon.verify(fullname, MDNS_VERIFY_TIMEOUT);
        }
    }

    /// Actively re-broadcast a fresh mDNS browse query and verify all cached peers.
    pub fn refresh_now(&self) {
        if let Err(err) =
            spawn_browse_listener(&self.daemon, self.self_device_id.clone(), Arc::clone(&self.peers))
        {
            debug!("mDNS active re-browse failed: {err:#}");
        }
        self.verify_cached_peers();
    }

    pub fn snapshot(&self) -> Vec<LanPeerRecord> {
        self.peers
            .read()
            .map(|m| m.values().map(|(_, rec)| rec.clone()).collect())
            .unwrap_or_default()
    }
}

fn spawn_browse_listener(
    daemon: &ServiceDaemon,
    self_device_id: String,
    peers_bg: Arc<RwLock<HashMap<String, (String, LanPeerRecord)>>>,
) -> Result<()> {
    let receiver = daemon
        .browse(MDNS_SERVICE_TYPE)
        .context("failed to browse FluxDesk mDNS service")?;

    std::thread::Builder::new()
        .name("fluxdesk-mdns".to_string())
        .spawn(move || {
            while let Ok(event) = receiver.recv() {
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let Some(device_id) = info.get_property_val_str("device_id") else {
                            continue;
                        };
                        if device_id == self_device_id {
                            continue;
                        }
                        let Some(os) =
                            info.get_property_val_str("os").and_then(OsKind::from_wire)
                        else {
                            continue;
                        };
                        let addrs: Vec<_> = info.get_addresses_v4().into_iter().collect();
                        let Some(ipv4) = addrs
                            .iter()
                            .copied()
                            .find(|ip| is_usable_lan_ipv4(*ip))
                            .or_else(|| addrs.into_iter().find(|ip| !ip.is_loopback()))
                        else {
                            continue;
                        };
                        let Some(hostname) = info
                            .get_property_val_str("hostname")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let device_kind = info
                            .get_property_val_str("device_type")
                            .and_then(DeviceKind::from_wire)
                            .unwrap_or_else(|| os.device_kind());
                        let service_port = info
                            .get_property_val_str("service_port")
                            .and_then(|v| v.parse::<u16>().ok())
                            .filter(|p| *p > 0)
                            .unwrap_or_else(|| info.get_port());
                        if device_kind == DeviceKind::Desktop && service_port == 0 {
                            continue;
                        }
                        let host_enabled = device_kind == DeviceKind::Desktop
                            && info
                                .get_property_val_str("host_enabled")
                                .map(|v| v == "1")
                                .unwrap_or(false);

                        let fullname = info.get_fullname().to_string();
                        let record = LanPeerRecord {
                            device_id: device_id.to_string(),
                            hostname: hostname.to_string(),
                            os,
                            device_kind,
                            ipv4: ipv4.to_string(),
                            service_port,
                            host_enabled,
                        };
                        debug!("mDNS resolved peer {:?}", record);
                        if let Ok(mut map) = peers_bg.write() {
                            map.insert(record.device_id.clone(), (fullname, record));
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        let prefix = fullname.split('.').next().unwrap_or_default();
                        if let Ok(mut map) = peers_bg.write() {
                            map.retain(|id, (full, _)| {
                                full != &fullname && !prefix.ends_with(id)
                            });
                        }
                    }
                    _ => {}
                }
            }
        })
        .context("failed to spawn mDNS browse thread")?;

    Ok(())
}

impl Drop for LanDiscovery {
    fn drop(&mut self) {
        if let Some(fullname) = self.service_fullname.take() {
            if let Err(err) = self.daemon.unregister(&fullname) {
                warn!("failed to unregister mDNS service: {err}");
            }
        }
        let _ = self.daemon.shutdown();
    }
}
