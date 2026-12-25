//! The gateway: the guest's router, DHCP and DNS server, and the other end of
//! all its TCP connections.
//!
//! A connection is opened on the outside first. Only when that succeeds is the
//! guest's SYN given to the TCP stack, so the guest's `connect` sees the real
//! outcome: established, or reset.

use crate::packet::{self, GATEWAY_IP, GATEWAY_MAC};
use crate::policy::Policy;
use crate::proto::{self, Frame};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr, IpListenEndpoint};
use std::collections::{BTreeMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddrV4};

const MTU: usize = 1500;
const SOCKET_BUFFER: usize = 64 * 1024;
/// Frames waiting for the guest to post receive buffers; more are dropped.
const MAX_TO_GUEST: usize = 512;
const MAX_FROM_GUEST: usize = 512;
const MAX_LOOKUPS: usize = 32;
const MAX_PINGS: usize = 32;
/// A host that never answers is forgotten after this long (guest time, microseconds).
const PING_TIMEOUT_US: u64 = 10_000_000;
const MAX_UDP_FLOWS: usize = 64;
/// A datagram flow with no traffic for this long (guest time, microseconds) is closed.
const UDP_TIMEOUT_US: u64 = 60_000_000;
/// The largest datagram that fits one frame: we do not fragment.
const MAX_DATAGRAM: usize = MTU - 28;
/// Probes with a short TTL (traceroute) want the routers on the way, which we cannot show:
/// answering them for the destination would claim it is that close.
const MIN_PING_TTL: u8 = 32;

#[derive(Debug, Clone)]
pub struct NetConfig {
    /// Where the guest may connect. The relay should enforce its own as well.
    pub policy: Policy,
    pub max_connections: usize,
    /// Payload bytes allowed over the machine's lifetime, both directions.
    pub max_bytes: u64,
    /// Seeds TCP sequence numbers.
    pub seed: u64,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self { policy: Policy::default(), max_connections: 128, max_bytes: u64::MAX, seed: 0 }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NetStats {
    /// Payload bytes from the guest to the outside, and back.
    pub sent_bytes: u64,
    pub received_bytes: u64,
    pub connections: u64,
    pub lookups: u64,
    pub pings: u64,
    pub udp_flows: u64,
    /// Connection attempts refused by policy or limits.
    pub refused: u64,
}

/// Feeds the TCP stack one frame at a time and collects what it sends.
#[derive(Default)]
struct Wire {
    rx: Option<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = vec![0; len];
        let r = f(&mut buf);
        if self.0.len() < MAX_TO_GUEST {
            self.0.push_back(buf);
        }
        r
    }
}

impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        let f = self.rx.take()?;
        Some((Rx(f), Tx(&mut self.tx)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = MTU + 14;
        c
    }
}

/// (guest port, destination)
type Key = (u16, SocketAddrV4);

struct Flow {
    stream: u32,
    /// The held SYN, until the outside connection succeeds or fails.
    syn: Option<Vec<u8>>,
    socket: Option<SocketHandle>,
    /// The host still knows this stream.
    live: bool,
    /// The outside finished sending.
    remote_closed: bool,
    /// We told the host the guest finished sending.
    half_closed: bool,
    /// Received from outside, not yet accepted by the socket.
    pending: VecDeque<u8>,
    /// DATA bytes the host will still take.
    window: usize,
    /// Bytes to grant back to the host.
    consumed: usize,
}

struct Lookup {
    query: packet::DnsQuery,
    src_mac: [u8; 6],
    src: Ipv4Addr,
    src_port: u16,
}

struct Ping {
    request: Vec<u8>,
    src_mac: [u8; 6],
    src: Ipv4Addr,
    dst: Ipv4Addr,
    expires_us: u64,
}

struct Datagrams {
    stream: u32,
    src_mac: [u8; 6],
    src: Ipv4Addr,
    /// The host refused or dropped it: swallow datagrams until it expires.
    dead: bool,
    expires_us: u64,
}

pub struct Gateway {
    cfg: NetConfig,
    iface: Interface,
    sockets: SocketSet<'static>,
    wire: Wire,
    from_guest: VecDeque<Vec<u8>>,
    /// Held SYNs whose connection failed, for the stack to reset.
    refused: Vec<Vec<u8>>,
    flows: BTreeMap<Key, Flow>,
    streams: BTreeMap<u32, Key>,
    lookups: BTreeMap<u32, Lookup>,
    pings: BTreeMap<u32, Ping>,
    datagrams: BTreeMap<Key, Datagrams>,
    commands: Vec<u8>,
    next_id: u32,
    /// Something arrived since the last `poll`.
    dirty: bool,
    /// Guest time of the last `poll`.
    now: Instant,
    /// When the TCP stack next wants to run (microseconds of guest time).
    deadline: Option<u64>,
    pub stats: NetStats,
}

impl Gateway {
    pub fn new(cfg: NetConfig) -> Self {
        let mut wire = Wire::default();
        let mut ic = Config::new(HardwareAddress::Ethernet(EthernetAddress(GATEWAY_MAC)));
        ic.random_seed = cfg.seed;
        let mut iface = Interface::new(ic, &mut wire, Instant::ZERO);
        iface.update_ip_addrs(|a| a.push(IpCidr::new(GATEWAY_IP.into(), 24)).unwrap());
        // Accept packets for any address: with `any_ip`, the stack wants a route for it via us.
        iface.set_any_ip(true);
        iface.routes_mut().add_default_ipv4_route(GATEWAY_IP).unwrap();
        Self {
            cfg,
            iface,
            sockets: SocketSet::new(Vec::new()),
            wire,
            from_guest: VecDeque::new(),
            refused: Vec::new(),
            flows: BTreeMap::new(),
            streams: BTreeMap::new(),
            lookups: BTreeMap::new(),
            pings: BTreeMap::new(),
            datagrams: BTreeMap::new(),
            commands: Vec::new(),
            next_id: 1,
            dirty: false,
            now: Instant::ZERO,
            deadline: None,
            stats: NetStats::default(),
        }
    }

    /// An Ethernet frame the guest transmitted. Handled by the next `poll`.
    pub fn guest_frame(&mut self, frame: Vec<u8>) {
        if self.from_guest.len() < MAX_FROM_GUEST {
            self.from_guest.push_back(frame);
            self.dirty = true;
        }
    }

    /// The next frame for the guest.
    pub fn pop_frame(&mut self) -> Option<Vec<u8>> {
        self.wire.tx.pop_front()
    }

    pub fn has_frame(&self) -> bool {
        !self.wire.tx.is_empty()
    }

    /// Whether there is anything for the host to carry out.
    pub fn has_commands(&self) -> bool {
        !self.commands.is_empty()
    }

    /// Frames for the host to carry out (relay wire format). Drains them.
    pub fn take_commands(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.commands)
    }

    /// Frames from the host: connection results, data, names, window grants.
    pub fn deliver(&mut self, frames: &[u8]) -> Result<(), &'static str> {
        for f in proto::decode_all(frames)? {
            self.host_frame(f);
        }
        self.dirty = true;
        Ok(())
    }

    /// A connection or lookup is open, so the host may have more for us at any time.
    pub fn waiting_on_host(&self) -> bool {
        !self.lookups.is_empty() || !self.pings.is_empty() || self.datagrams.values().any(|d| !d.dead) || self.flows.values().any(|f| f.live)
    }

    pub fn needs_poll(&self, now_us: u64) -> bool {
        self.dirty || self.deadline.is_some_and(|d| d <= now_us)
    }

    /// When `poll` next has work to do without new input.
    pub fn deadline(&self) -> Option<u64> {
        self.deadline
    }

    fn command(&mut self, kind: u8, stream: u32, payload: &[u8]) {
        Frame::new(kind, stream, payload).encode(&mut self.commands);
    }

    fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn run_stack(&mut self, now: Instant) {
        self.iface.poll(now, &mut self.wire, &mut self.sockets);
    }

    /// Give one guest frame to the TCP stack.
    fn inject(&mut self, now: Instant, frame: Vec<u8>) {
        self.wire.rx = Some(frame);
        self.run_stack(now);
    }

    pub fn poll(&mut self, now_us: u64) {
        let now = Instant::from_micros(now_us as i64);
        self.dirty = false;
        self.now = now;
        self.expire(now_us);
        for syn in std::mem::take(&mut self.refused) {
            self.inject(now, syn);
        }
        while let Some(f) = self.from_guest.pop_front() {
            self.ingress(now, f);
        }
        self.run_stack(now);
        self.pump(now);
        self.run_stack(now);
        let stack = self.iface.poll_at(now, &self.sockets).map(|t| t.total_micros().max(0) as u64);
        let expiry = self.pings.values().map(|p| p.expires_us).chain(self.datagrams.values().map(|d| d.expires_us)).min();
        self.deadline = stack.into_iter().chain(expiry).min().map(|t| t.max(now_us + 1000));
    }

    fn ingress(&mut self, now: Instant, frame: Vec<u8>) {
        if packet::ethertype(&frame) == Some(packet::ETH_ARP) {
            return self.inject(now, frame);
        }
        let Some(ip) = packet::ipv4(&frame) else { return };
        match ip.proto {
            packet::UDP => self.udp(ip),
            packet::ICMP if ip.dst == GATEWAY_IP => self.inject(now, frame),
            // Anyone else is only answered for when the host says they really did.
            packet::ICMP => self.ping(now, ip),
            packet::TCP => {
                let Some(t) = packet::tcp(ip.payload) else { return };
                let key = (t.src_port, SocketAddrV4::new(ip.dst, t.dst_port));
                if t.syn && !t.ack {
                    return self.connect(now, key, frame);
                }
                match self.flows.get(&key) {
                    // Given up on before the connection existed.
                    Some(f) if f.syn.is_some() && t.rst => self.drop_flow(&key),
                    Some(f) if f.syn.is_some() => {}
                    _ => self.inject(now, frame),
                }
            }
            _ => {}
        }
    }

    fn expire(&mut self, now_us: u64) {
        self.pings.retain(|_, p| p.expires_us > now_us);
        let old: Vec<(Key, u32, bool)> = self.datagrams.iter().filter(|(_, d)| d.expires_us <= now_us).map(|(k, d)| (*k, d.stream, d.dead)).collect();
        for (key, stream, dead) in old {
            self.datagrams.remove(&key);
            if !dead {
                self.command(proto::RESET, stream, &[]);
            }
        }
    }

    /// A datagram for somewhere outside.
    fn forward(&mut self, src_mac: [u8; 6], src: Ipv4Addr, key: Key, data: &[u8]) {
        let dst = key.1;
        let ip = *dst.ip();
        if ip == GATEWAY_IP || ip.is_broadcast() || ip.is_multicast() {
            return;
        }
        let total = self.stats.sent_bytes + self.stats.received_bytes;
        if dst.port() == 0 || !self.cfg.policy.port_ok(dst.port()) || !self.cfg.policy.ip_ok(ip.into()) || total >= self.cfg.max_bytes {
            self.stats.refused += 1;
            return;
        }
        if !self.datagrams.contains_key(&key) {
            if self.datagrams.len() >= MAX_UDP_FLOWS {
                self.stats.refused += 1;
                return;
            }
            let stream = self.new_id();
            self.stats.udp_flows += 1;
            self.command(proto::UDP, stream, dst.to_string().as_bytes());
            self.datagrams.insert(key, Datagrams { stream, src_mac, src, dead: false, expires_us: 0 });
        }
        let now_us = self.now.total_micros() as u64;
        let flow = self.datagrams.get_mut(&key).unwrap();
        flow.expires_us = now_us + UDP_TIMEOUT_US;
        let (stream, dead) = (flow.stream, flow.dead);
        if !dead {
            self.stats.sent_bytes += data.len() as u64;
            self.command(proto::DATA, stream, data);
        }
    }

    /// A host frame for a datagram flow. False if the stream is not one.
    fn datagram_frame(&mut self, f: &Frame) -> bool {
        let Some((&key, d)) = self.datagrams.iter_mut().find(|(_, d)| d.stream == f.stream) else { return false };
        match f.kind {
            proto::DATA if !d.dead && f.payload.len() <= MAX_DATAGRAM && self.wire.tx.len() < MAX_TO_GUEST => {
                d.expires_us = self.now.total_micros() as u64 + UDP_TIMEOUT_US;
                self.stats.received_bytes += f.payload.len() as u64;
                let (mac, to) = (d.src_mac, d.src);
                self.wire.tx.push_back(packet::udp_frame(mac, *key.1.ip(), to, key.1.port(), key.0, &f.payload));
            }
            proto::CLOSE => {
                self.datagrams.remove(&key);
            }
            proto::ERROR => d.dead = true,
            _ => {}
        }
        true
    }

    fn ping(&mut self, now: Instant, ip: packet::Ipv4<'_>) {
        if !packet::is_echo_request(ip.payload) || ip.ttl < MIN_PING_TTL || !self.cfg.policy.ip_ok(ip.dst.into()) || self.pings.len() >= MAX_PINGS {
            return;
        }
        let id = self.new_id();
        self.stats.pings += 1;
        self.command(proto::PING, id, ip.dst.to_string().as_bytes());
        let expires_us = now.total_micros() as u64 + PING_TIMEOUT_US;
        self.pings.insert(id, Ping { request: ip.payload.to_vec(), src_mac: ip.src_mac, src: ip.src, dst: ip.dst, expires_us });
    }

    fn udp(&mut self, ip: packet::Ipv4<'_>) {
        let Some((src_port, dst_port, data)) = packet::udp(ip.payload) else { return };
        if dst_port == 67 {
            if let Some(r) = packet::dhcp_reply(data) {
                self.send_udp([0xff; 6], Ipv4Addr::BROADCAST, 67, 68, &r);
            }
        } else if dst_port == 53 && ip.dst == GATEWAY_IP {
            let Some(query) = packet::dns_query(data) else { return };
            // IPv4 only: other record types (AAAA above all) exist but are empty.
            if query.qtype != packet::DNS_A {
                let r = packet::dns_reply(&query, 0, &[]);
                return self.send_udp(ip.src_mac, ip.src, 53, src_port, &r);
            }
            if self.lookups.values().any(|l| l.src_port == src_port && l.query.id == query.id) {
                return; // a retransmission
            }
            if self.lookups.len() >= MAX_LOOKUPS {
                let r = packet::dns_reply(&query, packet::DNS_REFUSED, &[]);
                return self.send_udp(ip.src_mac, ip.src, 53, src_port, &r);
            }
            let id = self.new_id();
            self.stats.lookups += 1;
            self.command(proto::RESOLVE, id, query.name.as_bytes());
            self.lookups.insert(id, Lookup { query, src_mac: ip.src_mac, src: ip.src, src_port });
        } else {
            self.forward(ip.src_mac, ip.src, (src_port, SocketAddrV4::new(ip.dst, dst_port)), data);
        }
    }

    fn send_udp(&mut self, mac: [u8; 6], ip: Ipv4Addr, src_port: u16, dst_port: u16, data: &[u8]) {
        if self.wire.tx.len() < MAX_TO_GUEST {
            self.wire.tx.push_back(packet::udp_frame(mac, GATEWAY_IP, ip, src_port, dst_port, data));
        }
    }

    fn connect(&mut self, now: Instant, key: Key, syn: Vec<u8>) {
        match self.flows.get(&key) {
            Some(f) if f.syn.is_some() => return, // a retransmission while we are still connecting
            Some(f) if f.socket.is_some_and(|h| self.sockets.get::<tcp::Socket>(h).state() == tcp::State::SynReceived) => return self.inject(now, syn),
            Some(_) => self.drop_flow(&key), // the guest reused the port
            None => {}
        }
        let dst = key.1;
        let policy = &self.cfg.policy;
        let allowed = dst.port() != 0
            && policy.port_ok(dst.port())
            && policy.ip_ok((*dst.ip()).into())
            && self.flows.len() < self.cfg.max_connections
            && self.stats.sent_bytes + self.stats.received_bytes < self.cfg.max_bytes;
        if !allowed {
            self.stats.refused += 1;
            return self.inject(now, syn); // nothing listens, so the stack answers with a reset
        }
        let stream = self.new_id();
        self.command(proto::OPEN, stream, dst.to_string().as_bytes());
        self.streams.insert(stream, key);
        self.flows.insert(
            key,
            Flow { stream, syn: Some(syn), socket: None, live: true, remote_closed: false, half_closed: false, pending: VecDeque::new(), window: proto::INITIAL_WINDOW, consumed: 0 },
        );
    }

    /// Forget a flow, aborting whatever is left of it on both sides.
    fn drop_flow(&mut self, key: &Key) {
        let Some(f) = self.flows.remove(key) else { return };
        self.streams.remove(&f.stream);
        if f.live {
            self.command(proto::RESET, f.stream, &[]);
        }
        if let Some(h) = f.socket {
            self.sockets.get_mut::<tcp::Socket>(h).abort();
            self.iface.poll_egress(self.now, &mut self.wire, &mut self.sockets);
            self.sockets.remove(h);
        }
    }

    fn host_frame(&mut self, f: Frame) {
        if let Some(l) = self.lookups.remove(&f.stream) {
            let addrs: Vec<Ipv4Addr> = match f.kind {
                proto::RESOLVE => std::str::from_utf8(&f.payload).unwrap_or("").lines().filter_map(|a| a.parse().ok()).collect(),
                _ => Vec::new(),
            };
            let rcode = if f.kind == proto::RESOLVE { 0 } else { packet::DNS_NXDOMAIN };
            let r = packet::dns_reply(&l.query, rcode, &addrs);
            return self.send_udp(l.src_mac, l.src, 53, l.src_port, &r);
        }
        if let Some(p) = self.pings.remove(&f.stream) {
            // A failure is silence, as it would be on a real network.
            if f.kind == proto::PING && self.wire.tx.len() < MAX_TO_GUEST {
                self.wire.tx.push_back(packet::echo_reply(p.src_mac, p.dst, p.src, &p.request));
            }
            return;
        }
        if self.datagram_frame(&f) {
            return;
        }
        let Some(&key) = self.streams.get(&f.stream) else { return };
        let flow = self.flows.get_mut(&key).unwrap();
        match f.kind {
            // `socket` doubles as "connected"; the held SYN is consumed in `pump`.
            proto::OPEN if flow.syn.is_some() && flow.socket.is_none() => {
                let buffer = || tcp::SocketBuffer::new(vec![0; SOCKET_BUFFER]);
                let mut s = tcp::Socket::new(buffer(), buffer());
                s.set_ack_delay(None);
                if s.listen(IpListenEndpoint { addr: Some((*key.1.ip()).into()), port: key.1.port() }).is_ok() {
                    flow.socket = Some(self.sockets.add(s));
                }
            }
            proto::DATA => {
                // A host that ignores the window does not get to fill our memory.
                if flow.pending.len() + f.payload.len() <= proto::INITIAL_WINDOW + proto::MAX_PAYLOAD {
                    self.stats.received_bytes += f.payload.len() as u64;
                    flow.pending.extend(f.payload);
                } else {
                    self.drop_flow(&key);
                }
            }
            proto::WINDOW => {
                if let Ok(n) = <[u8; 4]>::try_from(&f.payload[..]) {
                    flow.window = flow.window.saturating_add(u32::from_be_bytes(n) as usize).min(proto::INITIAL_WINDOW);
                }
            }
            proto::CLOSE => {
                flow.live = false;
                flow.remote_closed = true;
            }
            proto::ERROR => {
                flow.live = false;
                match flow.syn.take() {
                    // Never connected: let the stack reset the guest's SYN.
                    Some(syn) if flow.socket.is_none() => {
                        self.streams.remove(&f.stream);
                        self.flows.remove(&key);
                        self.refused.push(syn);
                    }
                    _ => self.drop_flow(&key),
                }
            }
            _ => {}
        }
    }

    /// Move bytes between sockets and the host, and finish closed connections.
    fn pump(&mut self, now: Instant) {
        // Newly connected flows: the listening socket takes its SYN before another can listen.
        let connected: Vec<Key> = self.flows.iter().filter(|(_, f)| f.syn.is_some() && f.socket.is_some()).map(|(k, _)| *k).collect();
        for key in connected {
            let syn = self.flows.get_mut(&key).unwrap().syn.take().unwrap();
            self.stats.connections += 1;
            self.inject(now, syn);
        }

        let mut done = Vec::new();
        let over = self.stats.sent_bytes + self.stats.received_bytes > self.cfg.max_bytes;
        for (&key, f) in self.flows.iter_mut() {
            let Some(h) = f.socket else { continue };
            let s = self.sockets.get_mut::<tcp::Socket>(h);
            // Guest to outside, as far as the host's window allows.
            while f.window > 0 && s.can_recv() {
                let mut chunk = Vec::new();
                let max = f.window.min(proto::MAX_PAYLOAD);
                while chunk.len() < max && s.can_recv() {
                    s.recv(|b| {
                        let n = b.len().min(max - chunk.len());
                        chunk.extend_from_slice(&b[..n]);
                        (n, ())
                    })
                    .ok();
                }
                if !f.live {
                    done.push(key); // the outside is gone; these bytes cannot be delivered
                    break;
                }
                f.window -= chunk.len();
                self.stats.sent_bytes += chunk.len() as u64;
                Frame::new(proto::DATA, f.stream, chunk).encode(&mut self.commands);
            }
            // Outside to guest.
            while !f.pending.is_empty() && s.can_send() {
                let Ok(n) = s.send_slice(f.pending.as_slices().0) else { break };
                f.pending.drain(..n);
                f.consumed += n;
                if n == 0 {
                    break;
                }
            }
            if f.live && f.consumed > 0 && (f.consumed >= 32 * 1024 || f.pending.is_empty()) {
                Frame::new(proto::WINDOW, f.stream, (f.consumed as u32).to_be_bytes()).encode(&mut self.commands);
                f.consumed = 0;
            }
            // The guest finished sending (we are past the handshake and no more can arrive).
            if f.live && !f.half_closed && !s.may_recv() && s.recv_queue() == 0 && s.state() == tcp::State::CloseWait {
                Frame::new(proto::CLOSE, f.stream, Vec::new()).encode(&mut self.commands);
                f.half_closed = true;
            }
            if f.remote_closed && f.pending.is_empty() && s.may_send() {
                s.close();
            }
            // A reset during the handshake puts the socket back to listening.
            if !s.is_open() || s.state() == tcp::State::Listen || over {
                done.push(key);
            }
        }
        for key in done {
            self.drop_flow(&key);
        }
    }
}
