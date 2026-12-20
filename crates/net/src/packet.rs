//! Just enough parsing and building of Ethernet/IPv4 for what the gateway
//! answers itself (DHCP, DNS) and for spotting new connections. All input is
//! from the guest and treated as untrusted.

use std::net::Ipv4Addr;

pub const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x35, 0x02];

pub const ETH_IPV4: u16 = 0x0800;
pub const ETH_ARP: u16 = 0x0806;
pub const ICMP: u8 = 1;
pub const TCP: u8 = 6;
pub const UDP: u8 = 17;

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

pub fn ethertype(f: &[u8]) -> Option<u16> {
    (f.len() >= 14).then(|| be16(f, 12))
}

pub struct Ipv4<'a> {
    pub src_mac: [u8; 6],
    pub proto: u8,
    pub ttl: u8,
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub payload: &'a [u8],
}

pub fn ipv4(f: &[u8]) -> Option<Ipv4<'_>> {
    if ethertype(f)? != ETH_IPV4 || f.len() < 34 {
        return None;
    }
    let ip = &f[14..];
    let (hl, total) = ((ip[0] & 15) as usize * 4, be16(ip, 2) as usize);
    // Fragments are not reassembled: the guest's TCP never sends them.
    if ip[0] >> 4 != 4 || hl < 20 || total < hl || total > ip.len() || be16(ip, 6) & 0x3fff != 0 {
        return None;
    }
    Some(Ipv4 {
        src_mac: f[6..12].try_into().unwrap(),
        proto: ip[9],
        ttl: ip[8],
        src: Ipv4Addr::from(<[u8; 4]>::try_from(&ip[12..16]).unwrap()),
        dst: Ipv4Addr::from(<[u8; 4]>::try_from(&ip[16..20]).unwrap()),
        payload: &ip[hl..total],
    })
}

pub struct Tcp {
    pub src_port: u16,
    pub dst_port: u16,
    pub syn: bool,
    pub ack: bool,
    pub rst: bool,
}

pub fn tcp(p: &[u8]) -> Option<Tcp> {
    (p.len() >= 20).then(|| Tcp { src_port: be16(p, 0), dst_port: be16(p, 2), syn: p[13] & 2 != 0, ack: p[13] & 16 != 0, rst: p[13] & 4 != 0 })
}

/// (source port, destination port, data)
pub fn udp(p: &[u8]) -> Option<(u16, u16, &[u8])> {
    if p.len() < 8 {
        return None;
    }
    let len = be16(p, 4) as usize;
    (len >= 8 && len <= p.len()).then(|| (be16(p, 0), be16(p, 2), &p[8..len]))
}

fn checksum(b: &[u8]) -> [u8; 2] {
    let mut sum: u32 = b.chunks(2).map(|c| u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]) as u32).sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    (!(sum as u16)).to_be_bytes()
}

/// A whole Ethernet frame carrying one IPv4 packet from `src` to the guest.
fn ip_frame(dst_mac: [u8; 6], src: Ipv4Addr, dst: Ipv4Addr, proto: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(34 + payload.len());
    f.extend(dst_mac);
    f.extend(GATEWAY_MAC);
    f.extend(ETH_IPV4.to_be_bytes());
    let ip_at = f.len();
    f.extend([0x45, 0]);
    f.extend((20 + payload.len() as u16).to_be_bytes());
    f.extend([0, 0, 0x40, 0, 64, proto, 0, 0]); // no fragmentation, TTL 64
    f.extend(src.octets());
    f.extend(dst.octets());
    let sum = checksum(&f[ip_at..]);
    f[ip_at + 10..ip_at + 12].copy_from_slice(&sum);
    f.extend(payload);
    f
}

/// A whole Ethernet frame carrying one UDP datagram from the gateway.
pub fn udp_frame(dst_mac: [u8; 6], src_ip: Ipv4Addr, dst_ip: Ipv4Addr, src_port: u16, dst_port: u16, data: &[u8]) -> Vec<u8> {
    let mut u = src_port.to_be_bytes().to_vec();
    u.extend(dst_port.to_be_bytes());
    u.extend((8 + data.len() as u16).to_be_bytes());
    u.extend([0, 0]); // UDP checksum is optional over IPv4
    u.extend(data);
    ip_frame(dst_mac, src_ip, dst_ip, UDP, &u)
}

/// Is this ICMP message an echo request (a ping)?
pub fn is_echo_request(p: &[u8]) -> bool {
    p.len() >= 8 && p[0] == 8 && p[1] == 0
}

/// The frame answering `request` on behalf of the host that was pinged.
pub fn echo_reply(dst_mac: [u8; 6], from: Ipv4Addr, to: Ipv4Addr, request: &[u8]) -> Vec<u8> {
    let mut r = request.to_vec();
    r[..4].copy_from_slice(&[0, 0, 0, 0]);
    let sum = checksum(&r);
    r[2..4].copy_from_slice(&sum);
    ip_frame(dst_mac, from, to, ICMP, &r)
}

const DHCP_MAGIC: [u8; 4] = [99, 130, 83, 99];

/// The reply to a DHCP DISCOVER or REQUEST: always the same lease.
pub fn dhcp_reply(req: &[u8]) -> Option<Vec<u8>> {
    if req.len() < 240 || req[0] != 1 || req[236..240] != DHCP_MAGIC {
        return None;
    }
    let mut kind = None;
    let mut i = 240;
    while i + 1 < req.len() && req[i] != 255 {
        if req[i] == 0 {
            i += 1;
            continue;
        }
        let len = req[i + 1] as usize;
        if req[i] == 53 && len == 1 {
            kind = req.get(i + 2).copied();
        }
        i += 2 + len;
    }
    let reply = match kind? {
        1 => 2, // DISCOVER -> OFFER
        3 => 5, // REQUEST -> ACK
        _ => return None,
    };
    let mut r = vec![0u8; 240];
    r[..4].copy_from_slice(&[2, 1, 6, 0]);
    r[4..8].copy_from_slice(&req[4..8]); // xid
    r[10..12].copy_from_slice(&req[10..12]); // flags
    r[16..20].copy_from_slice(&GUEST_IP.octets());
    r[20..24].copy_from_slice(&GATEWAY_IP.octets());
    r[28..44].copy_from_slice(&req[28..44]); // client hardware address
    r[236..240].copy_from_slice(&DHCP_MAGIC);
    let mut opt = |code: u8, data: &[u8]| {
        r.push(code);
        r.push(data.len() as u8);
        r.extend(data);
    };
    opt(53, &[reply]);
    opt(54, &GATEWAY_IP.octets());
    opt(51, &(365 * 86400u32).to_be_bytes());
    opt(1, &[255, 255, 255, 0]);
    opt(3, &GATEWAY_IP.octets());
    opt(6, &GATEWAY_IP.octets());
    r.push(255);
    Some(r)
}

pub struct DnsQuery {
    pub id: u16,
    pub name: String,
    pub qtype: u16,
    /// The question section, echoed in the reply.
    pub question: Vec<u8>,
}

/// A standard query with one question.
pub fn dns_query(p: &[u8]) -> Option<DnsQuery> {
    if p.len() < 12 || p[2] & 0xf8 != 0 || be16(p, 4) != 1 {
        return None;
    }
    let mut i = 12;
    let mut name = String::new();
    loop {
        let len = *p.get(i)? as usize;
        i += 1;
        if len == 0 {
            break;
        }
        let label = p.get(i..i + len).filter(|_| len < 64)?;
        // Only what a host name may hold: the string goes to the host's resolver.
        if !label.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_') {
            return None;
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.extend(label.iter().map(|&c| c as char));
        i += len;
        if name.len() > 253 {
            return None;
        }
    }
    let question = p.get(12..i + 4)?.to_vec();
    if be16(p, i + 2) != 1 {
        return None; // not class IN
    }
    Some(DnsQuery { id: be16(p, 0), name, qtype: be16(p, i), question })
}

pub const DNS_A: u16 = 1;
pub const DNS_NXDOMAIN: u8 = 3;
pub const DNS_REFUSED: u8 = 5;

pub fn dns_reply(q: &DnsQuery, rcode: u8, addrs: &[Ipv4Addr]) -> Vec<u8> {
    let addrs = &addrs[..addrs.len().min(8)]; // stays well under 512 bytes
    let mut r = q.id.to_be_bytes().to_vec();
    r.extend([0x81, 0x80 | rcode, 0, 1]);
    r.extend((addrs.len() as u16).to_be_bytes());
    r.extend([0, 0, 0, 0]);
    r.extend(&q.question);
    for a in addrs {
        r.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4]); // name, A, IN, TTL 30
        r.extend(a.octets());
    }
    r
}
