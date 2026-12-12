use std::net::{IpAddr, Ipv4Addr};

/// Enumerate real local LAN IPv4 addresses, excluding loopback, link-local,
/// and common proxy TUN ranges (198.18.0.0/15 used by Clash/Surge/etc.).
pub fn local_ipv4_addresses() -> Vec<String> {
    let mut result = Vec::new();
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return result;
    };

    for iface in ifaces {
        if iface.is_loopback() {
            continue;
        }
        let IpAddr::V4(v4) = iface.ip() else {
            continue;
        };
        if is_usable_lan_ipv4(v4) {
            let ip_str = v4.to_string();
            if !result.contains(&ip_str) {
                result.push(ip_str);
            }
        }
    }
    result
}

pub fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() || ip.is_multicast() {
        return false;
    }
    // Exclude RFC 2544 benchmark range (198.18.0.0/15) commonly claimed by proxy TUN adapters.
    if octets[0] == 198 && (octets[1] == 18 || octets[1] == 19) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_proxy_tun_and_loopback() {
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(169, 254, 1, 10)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 1, 42)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(10, 0, 1, 8)));
    }
}
