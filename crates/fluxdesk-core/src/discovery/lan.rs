use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use fluxdesk_platform::network::is_usable_lan_ipv4;
use fluxdesk_proto::{DEFAULT_QUIC_PORT, DeviceKind, DeviceOs, OsKind};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

pub const MDNS_SERVICE_TYPE: &str = "_fluxdesk._udp.local.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanPeerRecord {
    pub device_id: String,
    pub hostname: String,
    pub os: Option<OsKind>,
    pub device_os: Option<DeviceOs>,
    pub device_kind: DeviceKind,
    pub ipv4: String,
    pub quic_port: u16,
    pub host_enabled: bool,
}

pub struct LanDiscovery {
    daemon: ServiceDaemon,
    peers: Arc<RwLock<HashMap<String, LanPeerRecord>>>,
    service_fullname: Option<String>,
}

impl LanDiscovery {
    pub fn start(self_device_id: String) -> Result<Self> {
        let daemon = ServiceDaemon::new().context("failed to initialize mDNS daemon")?;
        let receiver = daemon
            .browse(MDNS_SERVICE_TYPE)
            .context("failed to browse FluxDesk mDNS service")?;

        let peers: Arc<RwLock<HashMap<String, LanPeerRecord>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let peers_bg = Arc::clone(&peers);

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
                            let addrs: Vec<_> = info.get_addresses_v4().into_iter().collect();
                            let Some(ipv4) = addrs
                                .iter()
                                .copied()
                                .find(|ip| is_usable_lan_ipv4(*ip))
                                .or_else(|| addrs.into_iter().find(|ip| !ip.is_loopback()))
                            else {
                                continue;
                            };
                            let hostname = info
                                .get_property_val_str("hostname")
                                .unwrap_or_else(|| info.get_hostname())
                                .to_string();
                            let device_os = info
                                .get_property_val_str("os")
                                .and_then(DeviceOs::from_wire);
                            let os = device_os.map(DeviceOs::to_protocol_os);
                            let device_kind = info
                                .get_property_val_str("device_type")
                                .and_then(DeviceKind::from_wire)
                                .or_else(|| device_os.map(DeviceOs::device_kind))
                                .unwrap_or(DeviceKind::Desktop);
                            let quic_port = info
                                .get_property_val_str("quic_port")
                                .and_then(|v| v.parse::<u16>().ok())
                                .filter(|p| *p > 0)
                                .unwrap_or_else(|| {
                                    let p = info.get_port();
                                    if p > 0 { p } else { DEFAULT_QUIC_PORT }
                                });
                            let host_enabled = device_kind == DeviceKind::Desktop
                                && info
                                    .get_property_val_str("host_enabled")
                                    .map(|v| v == "1")
                                    .unwrap_or(false);

                            let record = LanPeerRecord {
                                device_id: device_id.to_string(),
                                hostname,
                                os,
                                device_os,
                                device_kind,
                                ipv4: ipv4.to_string(),
                                quic_port,
                                host_enabled,
                            };
                            debug!("mDNS resolved peer {:?}", record);
                            if let Ok(mut map) = peers_bg.write() {
                                map.insert(record.device_id.clone(), record);
                            }
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            let prefix = fullname.split('.').next().unwrap_or_default();
                            if let Ok(mut map) = peers_bg.write() {
                                map.retain(|id, _| !prefix.ends_with(id));
                            }
                        }
                        _ => {}
                    }
                }
            })
            .context("failed to spawn mDNS browse thread")?;

        Ok(Self {
            daemon,
            peers,
            service_fullname: None,
        })
    }

    pub fn advertise(
        &mut self,
        device_id: &str,
        hostname: &str,
        os: OsKind,
        quic_port: u16,
        host_enabled: bool,
    ) -> Result<()> {
        if let Some(prev) = self.service_fullname.take() {
            let _ = self.daemon.unregister(&prev);
        }

        let instance_name = format!("fluxdesk-{device_id}");
        let host_label = format!("{instance_name}.local.");
        let device_os = DeviceOs::from_os_kind(os);
        let props = [
            ("device_id", device_id.to_string()),
            ("hostname", hostname.to_string()),
            ("os", device_os.wire_name().to_string()),
            ("device_type", device_os.device_kind().wire_name().to_string()),
            ("quic_port", quic_port.to_string()),
            (
                "host_enabled",
                if host_enabled { "1" } else { "0" }.to_string(),
            ),
        ];

        let info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &host_label,
            "",
            quic_port,
            &props[..],
        )?
        .enable_addr_auto();

        let fullname = info.get_fullname().to_string();
        self.daemon
            .register(info)
            .context("failed to register FluxDesk mDNS service")?;
        self.service_fullname = Some(fullname);
        Ok(())
    }

    pub fn snapshot(&self) -> Vec<LanPeerRecord> {
        self.peers
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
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
