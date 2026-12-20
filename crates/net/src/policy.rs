//! What a guest is allowed to reach. Default: public internet only.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Default)]
pub struct Policy {
    /// Permit loopback, RFC1918, link-local, ULA, etc. Dev/testing only.
    pub allow_private: bool,
    /// If set, only these destination ports are allowed.
    pub allowed_ports: Option<Vec<u16>>,
}

impl Policy {
    pub fn port_ok(&self, port: u16) -> bool {
        port != 0 && self.allowed_ports.as_ref().map_or(true, |p| p.contains(&port))
    }

    pub fn ip_ok(&self, ip: IpAddr) -> bool {
        self.allow_private || is_public(ip)
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 benchmarking
        || o[0] >= 240) // reserved
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x0064 && s[1] == 0xff9b)) // 64:ff9b::/96 NAT64 can reach v4 private
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => is_public_v4(v),
        IpAddr::V6(v) => is_public_v6(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> bool {
        is_public(s.parse().unwrap())
    }

    #[test]
    fn blocks_internal_ranges() {
        for s in [
            "127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "0.0.0.0",
            "100.64.0.1", "224.0.0.1", "255.255.255.255", "::1", "::", "fe80::1", "fd00::1",
            "::ffff:127.0.0.1", "::ffff:10.0.0.1", "64:ff9b::1",
        ] {
            assert!(!p(s), "{s} should be blocked");
        }
    }

    #[test]
    fn allows_public() {
        for s in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111", "::ffff:8.8.8.8"] {
            assert!(p(s), "{s} should be allowed");
        }
    }

    #[test]
    fn ports() {
        let pol = Policy { allow_private: false, allowed_ports: Some(vec![80, 443]) };
        assert!(pol.port_ok(443) && !pol.port_ok(22) && !pol.port_ok(0));
    }
}
