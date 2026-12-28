use std::collections::HashMap;

use fluxdesk_proto::{
    DEFAULT_QUIC_PORT, DeviceKind, DeviceOs, OsKind, device_id_matches_prefix,
    parse_easytier_hostname, same_normalized_hostname,
};
use serde::{Deserialize, Serialize};

use crate::discovery::lan::LanPeerRecord;
use crate::runtime::EasyTierPeer;
use crate::transport::RouteKind;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub device_id: String,
    pub hostname: String,
    pub os: Option<OsKind>,
    pub device_os: Option<DeviceOs>,
    pub device_kind: DeviceKind,
    pub route: RouteKind,
    pub lan_ipv4: Option<String>,
    pub virtual_ipv4: Option<String>,
    pub lat_ms: Option<f64>,
    pub loss_rate: Option<String>,
    pub quic_port: u16,
    pub host_enabled: bool,
}

impl DeviceSnapshot {
    pub fn is_remoteable(&self) -> bool {
        self.device_kind == DeviceKind::Desktop && self.host_enabled
    }
}

/// Pure route-merging logic combining LAN mDNS records and EasyTier RPC peers
/// into deduplicated device cards preferring LAN Direct -> P2P -> Relay,
/// while filtering out self entries (including stale pre-restart EasyTier peers).
pub fn merge_discovered_devices(
    lan_peers: Vec<LanPeerRecord>,
    et_peers: Vec<EasyTierPeer>,
    self_device_id: &str,
    self_hostname: &str,
) -> Vec<DeviceSnapshot> {
    let mut merged: HashMap<String, DeviceSnapshot> = HashMap::new();

    for lp in lan_peers {
        if !self_device_id.is_empty() && lp.device_id.eq_ignore_ascii_case(self_device_id) {
            continue;
        }
        let host_enabled = lp.host_enabled && lp.device_kind == DeviceKind::Desktop;
        merged.insert(
            lp.device_id.clone(),
            DeviceSnapshot {
                device_id: lp.device_id,
                hostname: lp.hostname,
                os: Some(lp.os),
                device_os: Some(lp.device_os),
                device_kind: lp.device_kind,
                route: RouteKind::LanDirect,
                lan_ipv4: Some(lp.ipv4),
                virtual_ipv4: None,
                lat_ms: None,
                loss_rate: None,
                quic_port: lp.quic_port,
                host_enabled,
            },
        );
    }

    let local_virtual_ips: Vec<String> = et_peers
        .iter()
        .filter(|ep| ep.cost.eq_ignore_ascii_case("local"))
        .filter_map(|ep| normalize_virtual_ipv4(&ep.ipv4))
        .collect();

    for ep in et_peers {
        if ep.cost.eq_ignore_ascii_case("local") {
            continue;
        }
        let Some(virtual_ip) = normalize_virtual_ipv4(&ep.ipv4) else {
            // Skip relay/public coordination servers that have no virtual mesh IPv4.
            continue;
        };
        if local_virtual_ips.iter().any(|lip| lip == &virtual_ip) {
            continue;
        }

        let parsed = parse_easytier_hostname(&ep.hostname);
        if let Some(ref pfx) = parsed.device_id_prefix {
            if device_id_matches_prefix(self_device_id, pfx) {
                continue;
            }
        } else if same_normalized_hostname(&parsed.display_name, self_hostname) {
            continue;
        }

        let route = if ep.cost.eq_ignore_ascii_case("p2p") {
            RouteKind::EasyTierP2p
        } else {
            RouteKind::EasyTierRelay
        };

        let existing_key = parsed
            .device_id_prefix
            .as_deref()
            .and_then(|pfx| {
                merged
                    .iter()
                    .find(|(_, d)| device_id_matches_prefix(&d.device_id, pfx))
                    .map(|(k, _)| k.clone())
            })
            .or_else(|| {
                merged
                    .iter()
                    .find(|(_, d)| same_normalized_hostname(&d.hostname, &parsed.display_name))
                    .map(|(k, _)| k.clone())
            });

        if let Some(existing) = existing_key.and_then(|k| merged.get_mut(&k)) {
            existing.virtual_ipv4 = Some(virtual_ip);
            existing.lat_ms = ep.lat_ms;
            existing.loss_rate = Some(ep.loss_rate);
            if existing.device_os.is_none() {
                existing.device_os = parsed.device_os;
                existing.os = parsed.device_os.map(DeviceOs::to_protocol_os);
            }
            if parsed.device_kind == DeviceKind::Mobile {
                existing.device_kind = DeviceKind::Mobile;
                existing.host_enabled = false;
            }
        } else {
            let id = format!("et-{}", ep.id);
            merged.insert(
                id.clone(),
                DeviceSnapshot {
                    device_id: id,
                    hostname: parsed.display_name,
                    os: parsed.device_os.map(DeviceOs::to_protocol_os),
                    device_os: parsed.device_os,
                    device_kind: parsed.device_kind,
                    route,
                    lan_ipv4: None,
                    virtual_ipv4: Some(virtual_ip),
                    lat_ms: ep.lat_ms,
                    loss_rate: Some(ep.loss_rate),
                    quic_port: if parsed.device_kind == DeviceKind::Mobile {
                        0
                    } else {
                        DEFAULT_QUIC_PORT
                    },
                    host_enabled: parsed.host_enabled,
                },
            );
        }
    }

    let mut list: Vec<DeviceSnapshot> = merged.into_values().collect();
    list.sort_by(|a, b| {
        b.is_remoteable()
            .cmp(&a.is_remoteable())
            .then_with(|| a.hostname.cmp(&b.hostname))
    });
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
    use fluxdesk_proto::encode_easytier_hostname;

    use super::*;

    fn mk_et_peer(id: &str, hostname: &str, ipv4: &str, cost: &str) -> EasyTierPeer {
        EasyTierPeer {
            cidr: if ipv4.is_empty() {
                String::new()
            } else {
                format!("{ipv4}/24")
            },
            ipv4: ipv4.to_string(),
            hostname: hostname.to_string(),
            cost: cost.to_string(),
            lat_ms: Some(15.0),
            loss_rate: "0.0%".to_string(),
            rx_bytes: "1 kB".to_string(),
            tx_bytes: "1 kB".to_string(),
            tunnel_proto: "tcp".to_string(),
            nat_type: "PortRestricted".to_string(),
            id: id.to_string(),
            version: "2.6.4".to_string(),
        }
    }

    #[test]
    fn skips_easytier_peers_without_virtual_ipv4_and_strips_cidr() {
        let et = vec![
            mk_et_peer("1", "PublicServer_relay", "", "p2p"),
            EasyTierPeer {
                ipv4: "10.126.126.2/24".to_string(),
                ..mk_et_peer("2", "PeerB", "10.126.126.2", "relay")
            },
        ];

        let merged = merge_discovered_devices(Vec::new(), et, "self000011112222", "MyMac.local");
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].hostname, "PeerB");
        assert_eq!(merged[0].virtual_ipv4.as_deref(), Some("10.126.126.2"));
        assert_eq!(merged[0].route, RouteKind::EasyTierRelay);
        assert!(merged[0].is_remoteable());
    }

    #[test]
    fn merges_lan_and_easytier_preferring_lan_route() {
        let lan = vec![LanPeerRecord {
            device_id: "30290648f2ec9e5c".to_string(),
            hostname: "Win11".to_string(),
            os: OsKind::Windows,
            device_os: DeviceOs::Windows,
            device_kind: DeviceKind::Desktop,
            ipv4: "192.168.1.42".to_string(),
            quic_port: 17900,
            host_enabled: true,
        }];
        let et = vec![mk_et_peer("123", "Win11", "10.144.144.2", "p2p")];

        let merged = merge_discovered_devices(lan, et, "86391ebec6200a49", "iMac.local");
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].route, RouteKind::LanDirect);
        assert_eq!(merged[0].lan_ipv4.as_deref(), Some("192.168.1.42"));
        assert_eq!(merged[0].virtual_ipv4.as_deref(), Some("10.144.144.2"));
        assert_eq!(merged[0].quic_port, 17900);
    }

    #[test]
    fn filters_stale_self_easytier_peers_on_startup() {
        let self_id = "86391ebec6200a49";
        let self_host = "iMac11deiMac.local";
        let encoded_self = encode_easytier_hostname(self_host, DeviceOs::MacOs, true, self_id);

        let et = vec![
            mk_et_peer("100", &encoded_self, "10.126.126.1", "Local"),
            // Stale tagged self peer from previous run with different IP
            mk_et_peer("99", &encoded_self, "10.126.126.9", "relay"),
            // Stale untagged self peer with same hostname
            mk_et_peer("98", "iMac11deiMac.local", "10.126.126.8", "p2p"),
            // Stale peer claiming our own virtual IP
            mk_et_peer("97", "old-instance", "10.126.126.1", "p2p"),
            // Real remote Windows peer
            mk_et_peer("200", "PCGR1052", "10.126.126.2", "p2p"),
        ];

        let merged = merge_discovered_devices(Vec::new(), et, self_id, self_host);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].hostname, "PCGR1052");
    }

    #[test]
    fn marks_mobile_easytier_peers_non_remoteable_and_sorts_desktops_first() {
        let mobile_host = encode_easytier_hostname(
            "Xiaomi 14",
            DeviceOs::Android,
            false,
            "ee212d59e0f7a38b",
        );
        let et = vec![
            mk_et_peer("10", &mobile_host, "10.126.126.3", "p2p"),
            mk_et_peer("20", "WinDesk", "10.126.126.2", "p2p"),
        ];

        let merged = merge_discovered_devices(Vec::new(), et, "86391ebec6200a49", "iMac.local");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].hostname, "WinDesk");
        assert!(merged[0].is_remoteable());

        assert_eq!(merged[1].hostname, "Xiaomi 14");
        assert_eq!(merged[1].device_kind, DeviceKind::Mobile);
        assert_eq!(merged[1].device_os, Some(DeviceOs::Android));
        assert!(!merged[1].host_enabled);
        assert!(!merged[1].is_remoteable());
    }
}
