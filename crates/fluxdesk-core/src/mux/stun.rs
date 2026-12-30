use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use rand::RngCore;
use tokio::net::lookup_host;

/// Standard RFC 5389 STUN Magic Cookie.
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Domestic mainland China STUN servers prioritized to keep latency < 50 ms and avoid proxy
/// TUN overseas egress routing when EasyTier or FluxDesk probes reflexive IPv4 addresses.
pub const DOMESTIC_STUN_SERVERS: &[&str] = &[
    "stun.miwifi.com:3478",
    "stun.chat.bilibili.com:3478",
    "stun.qq.com:3478",
];

/// Built-in low-latency public STUN servers used only for 20-byte NAT reflexive address discovery.
/// No media or control traffic ever passes through STUN servers.
pub const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.miwifi.com:3478",
    "stun.chat.bilibili.com:3478",
    "stun.qq.com:3478",
    "turn.cloudflare.com:3478",
    "stun.cloudflare.com:3478",
    "fwa.lifesizecloud.com:3478",
    "global.turn.twilio.com:3478",
    "stun.hot-chilli.net:3478",
];

pub fn random_tx_id() -> [u8; 12] {
    let mut tx = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut tx);
    tx
}

/// Build a 20-byte RFC 5389 STUN Binding Request.
pub fn build_binding_request(tx_id: [u8; 12]) -> [u8; 20] {
    let mut buf = [0u8; 20];
    buf[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    buf[2..4].copy_from_slice(&0u16.to_be_bytes());
    buf[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    buf[8..20].copy_from_slice(&tx_id);
    buf
}

/// Fast-path classifier for multiplexed UDP sockets (`MediaUdpServer` / `ClientMediaChannel`).
/// Returns the 12-byte STUN transaction ID if `packet` is a valid RFC 5389 Binding Success Response.
pub fn is_stun_binding_response(packet: &[u8]) -> Option<[u8; 12]> {
    if packet.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if msg_type != STUN_BINDING_RESPONSE || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&packet[8..20]);
    Some(tx_id)
}

/// Parse an RFC 5389 Binding Success Response and extract the reflexive `SocketAddr`,
/// preferring `XOR-MAPPED-ADDRESS` over legacy `MAPPED-ADDRESS`.
pub fn parse_binding_response(packet: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    let tx_id = is_stun_binding_response(packet)?;
    if &tx_id != expected_tx_id {
        return None;
    }
    let body_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let end = (20 + body_len).min(packet.len());
    let mut pos = 20usize;
    let mut mapped_fallback: Option<SocketAddr> = None;

    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([packet[pos], packet[pos + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([packet[pos + 2], packet[pos + 3]]));
        pos += 4;
        if pos + attr_len > end {
            break;
        }
        let val = &packet[pos..pos + attr_len];
        match attr_type {
            ATTR_XOR_MAPPED_ADDRESS => {
                if let Some(addr) = decode_xor_mapped_addr(val, &tx_id) {
                    if is_usable_reflexive_addr(addr) {
                        return Some(addr);
                    }
                }
            }
            ATTR_MAPPED_ADDRESS => {
                if mapped_fallback.is_none() {
                    if let Some(addr) = decode_mapped_addr(val) {
                        if is_usable_reflexive_addr(addr) {
                            mapped_fallback = Some(addr);
                        }
                    }
                }
            }
            _ => {}
        }
        let padded = (attr_len + 3) & !3;
        pos = pos.saturating_add(padded);
    }

    mapped_fallback
}

fn decode_xor_mapped_addr(val: &[u8], tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if val.len() < 4 {
        return None;
    }
    let family = val[1];
    let xport = u16::from_be_bytes([val[2], val[3]]);
    let port = xport ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    match family {
        0x01 if val.len() >= 8 => {
            let xip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]);
            let ip = Ipv4Addr::from(xip ^ STUN_MAGIC_COOKIE);
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        0x02 if val.len() >= 20 => {
            let mut mask = [0u8; 16];
            mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..16].copy_from_slice(tx_id);
            let mut raw = [0u8; 16];
            for i in 0..16 {
                raw[i] = val[4 + i] ^ mask[i];
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(raw)), port))
        }
        _ => None,
    }
}

fn decode_mapped_addr(val: &[u8]) -> Option<SocketAddr> {
    if val.len() < 4 {
        return None;
    }
    let family = val[1];
    let port = u16::from_be_bytes([val[2], val[3]]);
    match family {
        0x01 if val.len() >= 8 => {
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        0x02 if val.len() >= 20 => {
            let mut raw = [0u8; 16];
            raw.copy_from_slice(&val[4..20]);
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(raw)), port))
        }
        _ => None,
    }
}

fn is_usable_reflexive_addr(addr: SocketAddr) -> bool {
    addr.port() != 0 && !addr.ip().is_unspecified() && !addr.ip().is_loopback()
}

fn parse_host_port(entry: &str) -> Option<(String, u16)> {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return Some((sa.ip().to_string(), sa.port()));
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, after) = rest.split_once("]:")?;
        let port = after.parse::<u16>().ok()?;
        return Some((host.to_string(), port));
    }
    let (host, port_str) = trimmed.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port))
}

/// Synchronously resolve domestic STUN servers to real IPv4 `SocketAddr`s directly over the
/// physical interface so `easytier-core` under a proxy TUN never probes overseas STUN servers
/// through a proxy exit node (which causes false Symmetric NAT classification).
pub fn resolve_domestic_stun_servers_physical_v4_sync(
    per_host_timeout: std::time::Duration,
) -> Vec<SocketAddr> {
    let custom: Vec<String> = DOMESTIC_STUN_SERVERS.iter().map(|s| (*s).to_string()).collect();
    resolve_stun_servers_physical_v4_sync(&custom, per_host_timeout)
}

/// Synchronously resolve STUN server entries to real IPv4 `SocketAddr`s directly over the physical
/// interface (bypassing proxy TUN Fake-IP DNS `198.18.0.0/15`).
pub fn resolve_stun_servers_physical_v4_sync(
    custom_servers: &[String],
    per_host_timeout: std::time::Duration,
) -> Vec<SocketAddr> {
    let raw_list: Vec<&str> = if custom_servers.is_empty() {
        DEFAULT_STUN_SERVERS.to_vec()
    } else {
        custom_servers
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect()
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw_list {
        let Some((host, port)) = parse_host_port(entry) else {
            continue;
        };
        for ip in fluxdesk_platform::resolve_ipv4_direct_via_physical_if(&host, per_host_timeout) {
            let sa = SocketAddr::new(IpAddr::V4(ip), port);
            if seen.insert(sa) {
                out.push(sa);
                break;
            }
        }
    }
    out
}

/// Resolve configured STUN servers (or built-in defaults when empty) to real IPv4 socket addresses.
/// When a proxy TUN is active or system DNS returns Fake-IP (`198.18.0.0/15`), falls back to
/// direct physical-interface DNS so STUN probes never route through proxy tunnels.
pub async fn resolve_stun_servers(custom_servers: &[String]) -> Vec<SocketAddr> {
    if fluxdesk_platform::is_proxy_tun_active() {
        let owned: Vec<String> = custom_servers.to_vec();
        if let Ok(addrs) = tokio::task::spawn_blocking(move || {
            resolve_stun_servers_physical_v4_sync(&owned, std::time::Duration::from_millis(600))
        })
        .await
        {
            if !addrs.is_empty() {
                return addrs;
            }
        }
    }

    let raw_list: Vec<&str> = if custom_servers.is_empty() {
        DEFAULT_STUN_SERVERS.to_vec()
    } else {
        custom_servers
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect()
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut saw_fake_ip = false;
    for entry in &raw_list {
        if let Ok(Ok(addrs)) =
            tokio::time::timeout(std::time::Duration::from_millis(600), lookup_host(*entry)).await
        {
            for sa in addrs {
                if let IpAddr::V4(v4) = sa.ip() {
                    if fluxdesk_platform::is_proxy_tun_ipv4(v4) {
                        saw_fake_ip = true;
                        continue;
                    }
                    if seen.insert(sa) {
                        out.push(sa);
                        break;
                    }
                }
            }
        }
    }

    if out.is_empty() && saw_fake_ip {
        let owned: Vec<String> = custom_servers.to_vec();
        if let Ok(addrs) = tokio::task::spawn_blocking(move || {
            resolve_stun_servers_physical_v4_sync(&owned, std::time::Duration::from_millis(600))
        })
        .await
        {
            return addrs;
        }
    }
    out
}

/// Resolve configured STUN servers (or built-in defaults) to globally routable IPv6 socket addresses.
pub async fn resolve_stun_servers_v6(custom_servers: &[String]) -> Vec<SocketAddr> {
    if fluxdesk_platform::is_proxy_tun_active() {
        let owned: Vec<String> = custom_servers.to_vec();
        if let Ok(addrs) = tokio::task::spawn_blocking(move || {
            let raw_list: Vec<&str> = if owned.is_empty() {
                DEFAULT_STUN_SERVERS.to_vec()
            } else {
                owned
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for entry in raw_list {
                let Some((host, port)) = parse_host_port(entry) else {
                    continue;
                };
                for ip in fluxdesk_platform::resolve_ipv6_direct_via_physical_if(
                    &host,
                    std::time::Duration::from_millis(600),
                ) {
                    let sa = SocketAddr::new(IpAddr::V6(ip), port);
                    if seen.insert(sa) {
                        out.push(sa);
                        break;
                    }
                }
            }
            out
        })
        .await
        {
            if !addrs.is_empty() {
                return addrs;
            }
        }
    }

    let raw_list: Vec<&str> = if custom_servers.is_empty() {
        DEFAULT_STUN_SERVERS.to_vec()
    } else {
        custom_servers
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect()
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw_list {
        if let Ok(Ok(addrs)) =
            tokio::time::timeout(std::time::Duration::from_millis(600), lookup_host(entry)).await
        {
            for sa in addrs {
                if let IpAddr::V6(v6) = sa.ip() {
                    if fluxdesk_platform::is_usable_global_ipv6(v6) && seen.insert(sa) {
                        out.push(sa);
                        break;
                    }
                }
            }
        }
    }
    out
}

/// Discover all usable globally routable local IPv6 candidates for the given UDP port.
pub fn local_udp_v6_candidates(local_port: u16) -> Vec<SocketAddr> {
    if local_port == 0 {
        return Vec::new();
    }
    fluxdesk_platform::local_global_ipv6_addresses()
        .into_iter()
        .map(|v6| SocketAddr::new(IpAddr::V6(v6), local_port))
        .collect()
}

/// Discover all usable local LAN IPv4 candidates for the given UDP port, filtering out
/// loopback, link-local, and proxy TUN (198.18.0.0/15) addresses.
pub fn local_udp_candidates(local_port: u16) -> Vec<SocketAddr> {
    if local_port == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for ip_str in fluxdesk_platform::local_ipv4_addresses() {
        if let Ok(v4) = ip_str.parse::<Ipv4Addr>() {
            let sa = SocketAddr::new(IpAddr::V4(v4), local_port);
            if !out.contains(&sa) {
                out.push(sa);
            }
        }
    }
    if out.is_empty() {
        if let Some(primary) = local_udp_candidate(local_port) {
            out.push(primary);
        }
    }
    out
}

/// Best-effort discovery of the primary non-loopback local IPv4 candidate for the given UDP port.
pub fn local_udp_candidate(local_port: u16) -> Option<SocketAddr> {
    if local_port == 0 {
        return None;
    }
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("223.5.5.5:80").ok()?;
    let IpAddr::V4(v4) = probe.local_addr().ok()?.ip() else {
        return None;
    };
    if !fluxdesk_platform::is_usable_lan_ipv4(v4) {
        return None;
    }
    Some(SocketAddr::new(IpAddr::V4(v4), local_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_xor_mapped_ipv4_response(tx_id: [u8; 12], addr: SocketAddr) -> Vec<u8> {
        let IpAddr::V4(v4) = addr.ip() else {
            panic!("expected IPv4");
        };
        let xport = addr.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
        let xip = u32::from(v4) ^ STUN_MAGIC_COOKIE;
        let mut pkt = Vec::with_capacity(32);
        pkt.extend_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
        pkt.extend_from_slice(&12u16.to_be_bytes());
        pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        pkt.extend_from_slice(&tx_id);
        pkt.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        pkt.extend_from_slice(&8u16.to_be_bytes());
        pkt.push(0);
        pkt.push(0x01);
        pkt.extend_from_slice(&xport.to_be_bytes());
        pkt.extend_from_slice(&xip.to_be_bytes());
        pkt
    }

    #[test]
    fn stun_request_and_xor_mapped_response_roundtrip() {
        let tx = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC];
        let req = build_binding_request(tx);
        assert_eq!(req.len(), 20);
        assert_eq!(u16::from_be_bytes([req[0], req[1]]), STUN_BINDING_REQUEST);
        assert_eq!(
            u32::from_be_bytes([req[4], req[5], req[6], req[7]]),
            STUN_MAGIC_COOKIE
        );
        assert_eq!(&req[8..20], &tx);

        let expected: SocketAddr = "203.0.113.42:51820".parse().unwrap();
        let resp = build_xor_mapped_ipv4_response(tx, expected);
        assert_eq!(is_stun_binding_response(&resp), Some(tx));
        assert_eq!(parse_binding_response(&resp, &tx), Some(expected));

        let wrong_tx = [0xFFu8; 12];
        assert_eq!(parse_binding_response(&resp, &wrong_tx), None);
    }
}
