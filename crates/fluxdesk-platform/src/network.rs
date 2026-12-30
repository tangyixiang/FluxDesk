use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use std::process::Command;

/// Public recursive DNS servers used strictly for bypassing proxy TUN Fake-IP (`198.18.0.0/15`)
/// over a physical-interface-bound socket when discovering real STUN/peer endpoints.
const DIRECT_PHYSICAL_DNS_SERVERS: &[&str] = &["223.5.5.5:53", "119.29.29.29:53", "1.1.1.1:53"];

/// Metadata for a host's active non-virtual physical network interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalInterfaceInfo {
    pub name: String,
    pub index: u32,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

/// Returns true if an interface name belongs to a known virtual / TUN / VPN / loopback adapter.
pub fn is_virtual_interface_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower == "lo"
        || lower.starts_with("lo0")
        || lower.starts_with("utun")
        || lower.starts_with("tun")
        || lower.starts_with("tap")
        || lower.starts_with("wg")
        || lower.starts_with("tailscale")
        || lower.starts_with("zt")
        || lower.starts_with("awdl")
        || lower.starts_with("llw")
        || lower.starts_with("bridge")
        || lower.starts_with("gif")
        || lower.starts_with("stf")
        || lower.starts_with("anpi")
        || lower.starts_with("ap")
        || lower.starts_with("ipsec")
        || lower.starts_with("ppp")
        || lower.starts_with("veth")
        || lower.starts_with("docker")
        || lower.starts_with("vmnet")
        || lower.starts_with("vboxnet")
        || lower.contains("wintun")
        || lower.contains("clash")
        || lower.contains("mihomo")
        || lower.contains("sing-box")
        || lower.contains("vethernet (wsl")
}

/// Returns true for RFC 2544 benchmark addresses (`198.18.0.0/15`) commonly used by proxy TUN / Fake-IP stacks.
pub fn is_proxy_tun_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)
}

pub fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() || ip.is_multicast() {
        return false;
    }
    if is_proxy_tun_ipv4(ip) {
        return false;
    }
    true
}

/// Returns true only for globally routable unicast IPv6 addresses (`2000::/3`, excluding documentation `2001:db8::/32`).
/// Filters out loopback, unspecified, multicast, link-local (`fe80::/10`), ULA (`fc00::/7`), and IPv4-mapped addresses.
pub fn is_usable_global_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let segs = ip.segments();
    // Global unicast space is 2000::/3 (first 3 bits == 001).
    if (segs[0] & 0xe000) != 0x2000 {
        return false;
    }
    // Exclude RFC 3849 documentation prefix 2001:db8::/32.
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return false;
    }
    true
}

/// Enumerate real local LAN IPv4 addresses, excluding loopback, link-local,
/// virtual/TUN adapters, and common proxy TUN ranges (`198.18.0.0/15`).
pub fn local_ipv4_addresses() -> Vec<String> {
    let mut result = Vec::new();
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return result;
    };

    for iface in ifaces {
        if iface.is_loopback() || is_virtual_interface_name(&iface.name) {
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

/// Enumerate globally routable unicast IPv6 addresses on physical interfaces.
pub fn local_global_ipv6_addresses() -> Vec<Ipv6Addr> {
    let mut result = Vec::new();
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return result;
    };

    for iface in ifaces {
        if iface.is_loopback() || is_virtual_interface_name(&iface.name) {
            continue;
        }
        let IpAddr::V6(v6) = iface.ip() else {
            continue;
        };
        if is_usable_global_ipv6(v6) && !result.contains(&v6) {
            result.push(v6);
        }
    }
    result
}

/// Detect whether a local proxy/VPN TUN adapter is currently hijacking system routes or Fake-IP DNS.
pub fn is_proxy_tun_active() -> bool {
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let IpAddr::V4(v4) = iface.ip() {
                if is_proxy_tun_ipv4(v4) {
                    return true;
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some((default_if, scoped_phys)) = macos_default_route_interfaces(false) {
            if is_virtual_interface_name(&default_if) && scoped_phys.is_some() {
                return true;
            }
        }
    }
    false
}

/// Discover the primary active physical IPv4 interface dynamically from OS routing and interface tables.
pub fn primary_physical_interface_v4() -> Option<PhysicalInterfaceInfo> {
    #[cfg(target_os = "macos")]
    {
        return macos_primary_physical_interface(false);
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Discover the primary active physical IPv6 interface dynamically from OS routing and interface tables.
pub fn primary_physical_interface_v6() -> Option<PhysicalInterfaceInfo> {
    #[cfg(target_os = "macos")]
    {
        return macos_primary_physical_interface(true);
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Bind a standard UDP socket directly to the primary physical network interface (e.g. via macOS
/// `IP_BOUND_IF` / `IPV6_BOUND_IF`), bypassing proxy `utun` default routes without root privileges.
pub fn bind_std_udp_to_physical_if(
    sock: &UdpSocket,
    is_ipv6: bool,
) -> Option<PhysicalInterfaceInfo> {
    #[cfg(target_os = "macos")]
    {
        let info = if is_ipv6 {
            primary_physical_interface_v6()
        } else {
            primary_physical_interface_v4()
        }?;
        if macos_bind_udp_to_ifindex(sock, info.index, is_ipv6).is_ok() {
            return Some(info);
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (sock, is_ipv6);
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_if_nametoindex(name: &str) -> Option<u32> {
    use std::ffi::CString;

    unsafe extern "C" {
        fn if_nametoindex(ifname: *const std::ffi::c_char) -> u32;
    }

    let c_name = CString::new(name).ok()?;
    let idx = unsafe { if_nametoindex(c_name.as_ptr()) };
    (idx != 0).then_some(idx)
}

#[cfg(target_os = "macos")]
fn macos_bind_udp_to_ifindex(
    sock: &UdpSocket,
    if_index: u32,
    is_ipv6: bool,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    const IPPROTO_IP: i32 = 0;
    const IPPROTO_IPV6: i32 = 41;
    const IP_BOUND_IF: i32 = 25;
    const IPV6_BOUND_IF: i32 = 125;

    unsafe extern "C" {
        fn setsockopt(
            socket: i32,
            level: i32,
            option_name: i32,
            option_value: *const std::ffi::c_void,
            option_len: u32,
        ) -> i32;
    }

    let (level, opt) = if is_ipv6 {
        (IPPROTO_IPV6, IPV6_BOUND_IF)
    } else {
        (IPPROTO_IP, IP_BOUND_IF)
    };
    let rc = unsafe {
        setsockopt(
            sock.as_raw_fd(),
            level,
            opt,
            (&if_index as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn macos_default_route_interfaces(is_ipv6: bool) -> Option<(String, Option<String>)> {
    let family = if is_ipv6 { "inet6" } else { "inet" };
    let output = Command::new("netstat")
        .args(["-rn", "-f", family])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_macos_netstat_default_ifaces(&text)
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_netstat_default_ifaces(netstat_stdout: &str) -> Option<(String, Option<String>)> {
    let mut primary_default: Option<String> = None;
    let mut scoped_physical: Option<String> = None;

    for line in netstat_stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 || cols[0] != "default" {
            continue;
        }
        let flags = cols[2];
        let netif = cols[3];
        if primary_default.is_none() && !flags.contains('I') {
            primary_default = Some(netif.to_string());
        }
        if scoped_physical.is_none() && !is_virtual_interface_name(netif) {
            scoped_physical = Some(netif.to_string());
        }
    }

    match (primary_default, scoped_physical) {
        (Some(primary), scoped) => Some((primary, scoped)),
        (None, Some(phys)) => Some((phys.clone(), Some(phys))),
        (None, None) => None,
    }
}

#[cfg(target_os = "macos")]
fn macos_primary_physical_interface(is_ipv6: bool) -> Option<PhysicalInterfaceInfo> {
    let ifaces = if_addrs::get_if_addrs().ok()?;
    let preferred_name = macos_default_route_interfaces(is_ipv6).and_then(|(primary, scoped)| {
        if !is_virtual_interface_name(&primary) {
            Some(primary)
        } else {
            scoped
        }
    });

    let build_info = |name: &str| -> Option<PhysicalInterfaceInfo> {
        let index = macos_if_nametoindex(name)?;
        let mut ipv4 = None;
        let mut ipv6 = None;
        for iface in &ifaces {
            if iface.name != name {
                continue;
            }
            match iface.ip() {
                IpAddr::V4(v4) if is_usable_lan_ipv4(v4) && ipv4.is_none() => ipv4 = Some(v4),
                IpAddr::V6(v6) if is_usable_global_ipv6(v6) && ipv6.is_none() => ipv6 = Some(v6),
                _ => {}
            }
        }
        if is_ipv6 && ipv6.is_none() {
            return None;
        }
        if !is_ipv6 && ipv4.is_none() {
            return None;
        }
        Some(PhysicalInterfaceInfo {
            name: name.to_string(),
            index,
            ipv4,
            ipv6,
        })
    };

    if let Some(name) = preferred_name {
        if let Some(info) = build_info(&name) {
            return Some(info);
        }
    }

    for iface in &ifaces {
        if iface.is_loopback() || is_virtual_interface_name(&iface.name) {
            continue;
        }
        let usable = match iface.ip() {
            IpAddr::V4(v4) => !is_ipv6 && is_usable_lan_ipv4(v4),
            IpAddr::V6(v6) => is_ipv6 && is_usable_global_ipv6(v6),
        };
        if usable {
            if let Some(info) = build_info(&iface.name) {
                return Some(info);
            }
        }
    }
    None
}

/// Resolve a hostname to real IPv4 addresses by issuing an RFC 1035 DNS A query directly
/// over a physical-interface-bound UDP socket, completely bypassing proxy TUN Fake-IP DNS.
pub fn resolve_ipv4_direct_via_physical_if(host: &str, timeout: Duration) -> Vec<Ipv4Addr> {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(v4) = trimmed.parse::<Ipv4Addr>() {
        return if is_proxy_tun_ipv4(v4) || v4.is_unspecified() {
            Vec::new()
        } else {
            vec![v4]
        };
    }

    let Some(query) = build_dns_query(trimmed, 1) else {
        return Vec::new();
    };
    let tx_id = [query[0], query[1]];
    let Some(resp) = send_physical_dns_query(&query, tx_id, timeout) else {
        return Vec::new();
    };
    parse_dns_a_records(&resp, tx_id)
        .into_iter()
        .filter(|ip| !is_proxy_tun_ipv4(*ip) && !ip.is_unspecified() && !ip.is_loopback())
        .collect()
}

/// Resolve a hostname to real globally routable IPv6 addresses via a physical-interface-bound DNS AAAA query.
pub fn resolve_ipv6_direct_via_physical_if(host: &str, timeout: Duration) -> Vec<Ipv6Addr> {
    let trimmed = host.trim().trim_matches(|c| c == '[' || c == ']').trim_end_matches('.');
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(v6) = trimmed.parse::<Ipv6Addr>() {
        return if is_usable_global_ipv6(v6) {
            vec![v6]
        } else {
            Vec::new()
        };
    }

    let Some(query) = build_dns_query(trimmed, 28) else {
        return Vec::new();
    };
    let tx_id = [query[0], query[1]];
    let Some(resp) = send_physical_dns_query(&query, tx_id, timeout) else {
        return Vec::new();
    };
    parse_dns_aaaa_records(&resp, tx_id)
        .into_iter()
        .filter(|ip| is_usable_global_ipv6(*ip))
        .collect()
}

fn send_physical_dns_query(query: &[u8], tx_id: [u8; 2], timeout: Duration) -> Option<Vec<u8>> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = bind_std_udp_to_physical_if(&sock, false);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));

    for dns in DIRECT_PHYSICAL_DNS_SERVERS {
        if let Ok(addr) = dns.parse::<SocketAddr>() {
            let _ = sock.send_to(query, addr);
        }
    }

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1024];
    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) if n >= 12 && buf[0] == tx_id[0] && buf[1] == tx_id[1] => {
                return Some(buf[..n].to_vec());
            }
            Ok(_) => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    None
}

fn build_dns_query(domain: &str, qtype: u16) -> Option<Vec<u8>> {
    let labels: Vec<&str> = domain.split('.').filter(|l| !l.is_empty()).collect();
    if labels.is_empty() {
        return None;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0x1234);
    let tx_id = ((nanos ^ (nanos >> 16)) as u16).max(1);

    let mut pkt = Vec::with_capacity(32 + domain.len());
    pkt.extend_from_slice(&tx_id.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // standard recursive query
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT = 0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT = 0
    for label in labels {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return None;
        }
        pkt.push(bytes.len() as u8);
        pkt.extend_from_slice(bytes);
    }
    pkt.push(0);
    pkt.extend_from_slice(&qtype.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN
    Some(pkt)
}

fn skip_dns_name(pkt: &[u8], mut pos: usize) -> Option<usize> {
    let mut jumps = 0usize;
    while pos < pkt.len() {
        let len = pkt[pos];
        if len == 0 {
            return Some(pos + 1);
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 2 > pkt.len() {
                return None;
            }
            return Some(pos + 2);
        }
        pos = pos.checked_add(1 + usize::from(len))?;
        jumps += 1;
        if jumps > 128 {
            return None;
        }
    }
    None
}

fn parse_dns_header_and_skip_questions(pkt: &[u8], expected_tx: [u8; 2]) -> Option<(usize, u16)> {
    if pkt.len() < 12 || pkt[0] != expected_tx[0] || pkt[1] != expected_tx[1] {
        return None;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    // Must be a response (QR=1) with RCODE=0 (no error).
    if (flags & 0x8000) == 0 || (flags & 0x000F) != 0 {
        return None;
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]);
    let mut pos = 12usize;
    for _ in 0..qdcount {
        pos = skip_dns_name(pkt, pos)?;
        pos = pos.checked_add(4)?;
        if pos > pkt.len() {
            return None;
        }
    }
    Some((pos, ancount))
}

fn parse_dns_a_records(pkt: &[u8], expected_tx: [u8; 2]) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let Some((mut pos, ancount)) = parse_dns_header_and_skip_questions(pkt, expected_tx) else {
        return out;
    };
    for _ in 0..ancount {
        let Some(next_pos) = skip_dns_name(pkt, pos) else {
            break;
        };
        pos = next_pos;
        if pos + 10 > pkt.len() {
            break;
        }
        let rtype = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let rdlen = usize::from(u16::from_be_bytes([pkt[pos + 8], pkt[pos + 9]]));
        pos += 10;
        if pos + rdlen > pkt.len() {
            break;
        }
        if rtype == 1 && rdlen == 4 {
            let ip = Ipv4Addr::new(pkt[pos], pkt[pos + 1], pkt[pos + 2], pkt[pos + 3]);
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
        pos += rdlen;
    }
    out
}

fn parse_dns_aaaa_records(pkt: &[u8], expected_tx: [u8; 2]) -> Vec<Ipv6Addr> {
    let mut out = Vec::new();
    let Some((mut pos, ancount)) = parse_dns_header_and_skip_questions(pkt, expected_tx) else {
        return out;
    };
    for _ in 0..ancount {
        let Some(next_pos) = skip_dns_name(pkt, pos) else {
            break;
        };
        pos = next_pos;
        if pos + 10 > pkt.len() {
            break;
        }
        let rtype = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let rdlen = usize::from(u16::from_be_bytes([pkt[pos + 8], pkt[pos + 9]]));
        pos += 10;
        if pos + rdlen > pkt.len() {
            break;
        }
        if rtype == 28 && rdlen == 16 {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&pkt[pos..pos + 16]);
            let ip = Ipv6Addr::from(octets);
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
        pos += rdlen;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_proxy_tun_and_loopback() {
        assert!(is_proxy_tun_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_proxy_tun_ipv4(Ipv4Addr::new(198, 19, 255, 254)));
        assert!(!is_proxy_tun_ipv4(Ipv4Addr::new(192, 168, 1, 42)));

        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(169, 254, 1, 10)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 1, 42)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(10, 0, 1, 8)));
    }

    #[test]
    fn filters_non_global_ipv6_addresses() {
        assert!(!is_usable_global_ipv6(Ipv6Addr::LOCALHOST));
        assert!(!is_usable_global_ipv6("fe80::1".parse().unwrap()));
        assert!(!is_usable_global_ipv6("fd00:1234:ffff::10".parse().unwrap()));
        assert!(!is_usable_global_ipv6("2001:db8::1".parse().unwrap()));
        assert!(!is_usable_global_ipv6("::ffff:198.18.0.24".parse().unwrap()));
        assert!(is_usable_global_ipv6("240e:3b4:1234:5678::1".parse().unwrap()));
        assert!(is_usable_global_ipv6("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn parses_macos_netstat_default_and_scoped_physical_interface() {
        let sample = "\
Routing tables

Internet:
Destination        Gateway            Flags               Netif Expire
default            link#20            UCSg                utun4
default            192.168.64.254     UGScIg                en0
127                127.0.0.1          UCS                   lo0
";
        let parsed = parse_macos_netstat_default_ifaces(sample);
        assert_eq!(parsed, Some(("utun4".to_string(), Some("en0".to_string()))));
    }

    #[test]
    fn parses_dns_a_and_aaaa_answers() {
        let tx = [0x12, 0x34];
        // Synthetic DNS response with 1 question ("a.co") and 1 A answer (162.159.207.0).
        let mut resp = Vec::new();
        resp.extend_from_slice(&tx);
        resp.extend_from_slice(&0x8180u16.to_be_bytes());
        resp.extend_from_slice(&1u16.to_be_bytes());
        resp.extend_from_slice(&1u16.to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&[1, b'a', 2, b'c', b'o', 0, 0, 1, 0, 1]);
        // Answer: pointer to offset 12 (0xC00C), type A (1), class IN (1), ttl 60, rdlen 4
        resp.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 162, 159, 207, 0]);
        assert_eq!(
            parse_dns_a_records(&resp, tx),
            vec![Ipv4Addr::new(162, 159, 207, 0)]
        );

        // Synthetic AAAA answer (2606:4700:4700::1111)
        let mut resp6 = Vec::new();
        resp6.extend_from_slice(&tx);
        resp6.extend_from_slice(&0x8180u16.to_be_bytes());
        resp6.extend_from_slice(&1u16.to_be_bytes());
        resp6.extend_from_slice(&1u16.to_be_bytes());
        resp6.extend_from_slice(&0u16.to_be_bytes());
        resp6.extend_from_slice(&0u16.to_be_bytes());
        resp6.extend_from_slice(&[1, b'a', 2, b'c', b'o', 0, 0, 28, 0, 1]);
        let v6: Ipv6Addr = "2606:4700:4700::1111".parse().unwrap();
        resp6.extend_from_slice(&[0xC0, 0x0C, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        resp6.extend_from_slice(&v6.octets());
        assert_eq!(parse_dns_aaaa_records(&resp6, tx), vec![v6]);
    }
}
