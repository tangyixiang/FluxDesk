use std::collections::HashMap;

use fluxdesk_proto::{DEFAULT_QUIC_PORT, OsKind};
use serde::{Deserialize, Serialize};

use crate::discovery::lan::LanPeerRecord;
use crate::runtime::EasyTierPeer;
use crate::transport::RouteKind;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub device_id: String,
    pub hostname: String,
    pub os: Option<OsKind>,
    pub route: RouteKind,
    pub lan_ipv4: Option<String>,
    pub virtual_ipv4: Option<String>,
    pub lat_ms: Option<f64>,
    pub loss_rate: Option<String>,
    pub control_port: u16,
    pub quic_port: u16,
    pub host_enabled: bool,
}

/// Pure route-merging logic combining LAN mDNS records and EasyTier RPC peers
/// into deduplicated device cards preferring LAN Direct -> P2P -> Relay.
pub fn merge_discovered_devices(
    lan_peers: Vec<LanPeerRecord>,
    et_peers: Vec<EasyTierPeer>,
    default_ctrl_port: u16,
) -> Vec<DeviceSnapshot> {
    let mut merged: HashMap<String, DeviceSnapshot> = HashMap::new();

    for lp in lan_peers {
        merged.insert(
            lp.device_id.clone(),
            DeviceSnapshot {
                device_id: lp.device_id,
                hostname: lp.hostname,
                os: Some(lp.os),
                route: RouteKind::LanDirect,
                lan_ipv4: Some(lp.ipv4),
                virtual_ipv4: None,
                lat_ms: None,
                loss_rate: None,
                control_port: lp.control_port,
                quic_port: lp.quic_port,
                host_enabled: lp.host_enabled,
            },
        );
    }

    for ep in et_peers {
        if ep.cost.eq_ignore_ascii_case("local") {
            continue;
        }
        let Some(virtual_ip) = normalize_virtual_ipv4(&ep.ipv4) else {
            // Skip relay/public coordination servers that have no virtual mesh IPv4.
            continue;
        };
        let route = if ep.cost.eq_ignore_ascii_case("p2p") {
            RouteKind::EasyTierP2p
        } else {
            RouteKind::EasyTierRelay
        };

        if let Some(existing) = merged.values_mut().find(|d| d.hostname == ep.hostname) {
            existing.virtual_ipv4 = Some(virtual_ip);
            existing.lat_ms = ep.lat_ms;
            existing.loss_rate = Some(ep.loss_rate);
        } else {
            let id = format!("et-{}", ep.id);
            merged.insert(
                id.clone(),
                DeviceSnapshot {
                    device_id: id,
                    hostname: ep.hostname,
                    os: None,
                    route,
                    lan_ipv4: None,
                    virtual_ipv4: Some(virtual_ip),
                    lat_ms: ep.lat_ms,
                    loss_rate: Some(ep.loss_rate),
                    control_port: default_ctrl_port,
                    quic_port: DEFAULT_QUIC_PORT,
                    host_enabled: true,
                },
            );
        }
    }

    let mut list: Vec<DeviceSnapshot> = merged.into_values().collect();
    list.sort_by(|a, b| a.hostname.cmp(&b.hostname));
    list
}

fn normalize_virtual_ipv4(raw: &str) -> Option<String> {
    let ip = raw.split('/').next().unwrap_or("").trim();
    if ip.is_empty() || ip == "-" {
        None
    } else {
        Some(ip.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_easytier_peers_without_virtual_ipv4_and_strips_cidr() {
        let et = vec![
            EasyTierPeer {
                cidr: String::new(),
                ipv4: String::new(),
                hostname: "PublicServer_relay".to_string(),
                cost: "p2p".to_string(),
                lat_ms: Some(25.0),
                loss_rate: "0.0%".to_string(),
                rx_bytes: "0 B".to_string(),
                tx_bytes: "0 B".to_string(),
                tunnel_proto: "tcp".to_string(),
                nat_type: "Symmetric".to_string(),
                id: "1".to_string(),
                version: "2.6.4".to_string(),
            },
            EasyTierPeer {
                cidr: "10.126.126.2/24".to_string(),
                ipv4: "10.126.126.2/24".to_string(),
                hostname: "PeerB".to_string(),
                cost: "relay".to_string(),
                lat_ms: Some(40.0),
                loss_rate: "0.0%".to_string(),
                rx_bytes: "1 kB".to_string(),
                tx_bytes: "1 kB".to_string(),
                tunnel_proto: "tcp".to_string(),
                nat_type: "PortRestricted".to_string(),
                id: "2".to_string(),
                version: "2.6.4".to_string(),
            },
        ];

        let merged = merge_discovered_devices(Vec::new(), et, 39800);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].hostname, "PeerB");
        assert_eq!(merged[0].virtual_ipv4.as_deref(), Some("10.126.126.2"));
        assert_eq!(merged[0].route, RouteKind::EasyTierRelay);
    }

    #[test]
    fn merges_lan_and_easytier_preferring_lan_route() {
        let lan = vec![LanPeerRecord {
            device_id: "abc".to_string(),
            hostname: "Win11".to_string(),
            os: OsKind::Windows,
            ipv4: "192.168.1.42".to_string(),
            control_port: 39800,
            quic_port: 17900,
            host_enabled: true,
        }];
        let et = vec![EasyTierPeer {
            cidr: "10.144.144.2/24".to_string(),
            ipv4: "10.144.144.2".to_string(),
            hostname: "Win11".to_string(),
            cost: "p2p".to_string(),
            lat_ms: Some(12.5),
            loss_rate: "0.0%".to_string(),
            rx_bytes: "1 kB".to_string(),
            tx_bytes: "1 kB".to_string(),
            tunnel_proto: "udp".to_string(),
            nat_type: "FullCone".to_string(),
            id: "123".to_string(),
            version: "2.6.4".to_string(),
        }];

        let merged = merge_discovered_devices(lan, et, 39800);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].route, RouteKind::LanDirect);
        assert_eq!(merged[0].lan_ipv4.as_deref(), Some("192.168.1.42"));
        assert_eq!(merged[0].virtual_ipv4.as_deref(), Some("10.144.144.2"));
        assert_eq!(merged[0].quic_port, 17900);
    }

    #[test]
    fn skips_easytier_relay_peers_without_virtual_ipv4() {
        let et = vec![
            EasyTierPeer {
                cidr: String::new(),
                ipv4: String::new(),
                hostname: "VM-12-12-ubuntu".to_string(),
                cost: "p2p".to_string(),
                lat_ms: Some(5.0),
                loss_rate: "0.0%".to_string(),
                rx_bytes: "1 kB".to_string(),
                tx_bytes: "1 kB".to_string(),
                tunnel_proto: "udp,tcp".to_string(),
                nat_type: "PortRestricted".to_string(),
                id: "999".to_string(),
                version: "2.6.4".to_string(),
            },
            EasyTierPeer {
                cidr: "10.126.126.1/24".to_string(),
                ipv4: "10.126.126.1".to_string(),
                hostname: "DESKTOP-N9568O6".to_string(),
                cost: "p2p".to_string(),
                lat_ms: Some(15.0),
                loss_rate: "0.0%".to_string(),
                rx_bytes: "1 kB".to_string(),
                tx_bytes: "1 kB".to_string(),
                tunnel_proto: "udp".to_string(),
                nat_type: "PortRestricted".to_string(),
                id: "456".to_string(),
                version: "2.6.4".to_string(),
            },
        ];
        let merged = merge_discovered_devices(Vec::new(), et, 39800);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].hostname, "DESKTOP-N9568O6");
    }
}
