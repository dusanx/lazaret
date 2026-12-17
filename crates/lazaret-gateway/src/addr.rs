//! Which addresses the guest may reach: public internet only, never loopback, private
//! networks, link-local (cloud metadata), or other special ranges.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// IPv4 ranges never connected to, as (network, prefix length).
const REFUSED_V4: &[([u8; 4], u32)] = &[
    ([0, 0, 0, 0], 8),       // "this network"
    ([10, 0, 0, 0], 8),      // private
    ([100, 64, 0, 0], 10),   // carrier-grade NAT
    ([127, 0, 0, 0], 8),     // loopback
    ([169, 254, 0, 0], 16),  // link-local, cloud metadata
    ([172, 16, 0, 0], 12),   // private
    ([192, 0, 0, 0], 24),    // protocol assignments
    ([192, 0, 2, 0], 24),    // documentation
    ([192, 88, 99, 0], 24),  // 6to4 relay
    ([192, 168, 0, 0], 16),  // private
    ([198, 18, 0, 0], 15),   // benchmarking
    ([198, 51, 100, 0], 24), // documentation
    ([203, 0, 113, 0], 24),  // documentation
    ([224, 0, 0, 0], 4),     // multicast
    ([240, 0, 0, 0], 4),     // reserved, broadcast
];

/// IPv6 ranges never connected to.
const REFUSED_V6: &[(u128, u32)] = &[
    (0, 96),                      // unspecified, loopback, IPv4-compatible
    (0x0064_ff9b_0001 << 80, 48), // local-use NAT64
    (0x0100 << 112, 64),          // discard
    (0x2001_0db8 << 96, 32),      // documentation
    (0xfc00 << 112, 7),           // unique local
    (0xfe80 << 112, 10),          // link-local
    (0xfec0 << 112, 10),          // site-local (deprecated)
    (0xff00 << 112, 8),           // multicast
];

/// Hosts refused before the firewall asks: local or private addresses written as such,
/// and localhost. Names are never looked up before an answer, so DNS learns nothing.
pub fn never_reachable(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(ip) => !is_public(ip),
        Err(_) => host == "localhost" || host.ends_with(".localhost"),
    }
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let ip = u32::from(ip);
    !REFUSED_V4
        .iter()
        .any(|&(net, len)| ip & mask32(len) == u32::from_be_bytes(net))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let bits = u128::from(ip);
    // Forms that carry an IPv4 address are judged by that address.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return public_v4(v4);
    }
    if bits >> 32 == 0x0064_ff9b << 64 {
        return public_v4(Ipv4Addr::from(bits as u32)); // NAT64
    }
    if bits >> 112 == 0x2002 {
        return public_v4(Ipv4Addr::from((bits >> 80) as u32)); // 6to4
    }
    !REFUSED_V6
        .iter()
        .any(|&(net, len)| bits & mask128(len) == net)
}

fn mask32(len: u32) -> u32 {
    u32::MAX.checked_shl(32 - len).unwrap_or(0)
}

fn mask128(len: u32) -> u128 {
    u128::MAX.checked_shl(128 - len).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(s: &str) -> bool {
        is_public(s.parse().unwrap())
    }

    #[test]
    fn refused_before_asking() {
        for h in [
            "10.0.0.1",
            "::1",
            "::ffff:169.254.169.254",
            "localhost",
            "a.localhost",
        ] {
            assert!(never_reachable(h), "{h}");
        }
        for h in [
            "1.1.1.1",
            "localtest.me",
            "10.0.0.1.nip.io",
            "localhost.com",
            "github.com",
        ] {
            assert!(!never_reachable(h), "{h}");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for a in [
            "1.1.1.1",
            "8.8.8.8",
            "140.82.112.3",
            "151.101.2.132",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700:4700::1111",
            "2a00:1450:4001:80b::200e",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert!(public(a), "{a}");
        }
    }

    #[test]
    fn local_and_special_addresses_are_refused() {
        for a in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "192.0.2.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.0.1",
            "::127.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            "2002:c0a8:1::1",
            "2001:db8::1",
            "100::1",
            "fd00::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!public(a), "{a}");
        }
    }
}
