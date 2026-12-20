//! The gateway against a second TCP/IP stack playing the guest, with the test playing the host.

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr};
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use subimago_net::proto::{self, Frame};
use subimago_net::{Gateway, NetConfig, GATEWAY_IP, GUEST_IP};

#[derive(Default)]
struct Nic {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);
impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0; len];
        let r = f(&mut b);
        self.0.push(b);
        r
    }
}
impl Device for Nic {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        let f = self.rx.pop_front()?;
        Some((Rx(f), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

struct Net {
    gw: Gateway,
    nic: Nic,
    iface: Interface,
    sockets: SocketSet<'static>,
    now_us: u64,
    commands: Vec<Frame>,
}

impl Net {
    fn new(cfg: NetConfig) -> Self {
        let mut nic = Nic::default();
        let mut iface = Interface::new(Config::new(HardwareAddress::Ethernet(EthernetAddress([2, 0, 0, 0, 0, 1]))), &mut nic, Instant::ZERO);
        iface.update_ip_addrs(|a| a.push(IpCidr::new(GUEST_IP.into(), 24)).unwrap());
        iface.routes_mut().add_default_ipv4_route(GATEWAY_IP).unwrap();
        Net { gw: Gateway::new(cfg), nic, iface, sockets: SocketSet::new(Vec::new()), now_us: 0, commands: Vec::new() }
    }

    /// Exchange frames until both sides have said what they have to say.
    fn settle(&mut self) {
        for _ in 0..200 {
            self.now_us += 1000;
            self.iface.poll(Instant::from_micros(self.now_us as i64), &mut self.nic, &mut self.sockets);
            for f in self.nic.tx.drain(..) {
                self.gw.guest_frame(f);
            }
            self.gw.poll(self.now_us);
            while let Some(f) = self.gw.pop_frame() {
                self.nic.rx.push_back(f);
            }
            self.commands.extend(proto::decode_all(&self.gw.take_commands()).unwrap());
        }
    }

    fn host(&mut self, kind: u8, stream: u32, payload: &[u8]) {
        let mut b = Vec::new();
        Frame::new(kind, stream, payload).encode(&mut b);
        self.gw.deliver(&b).unwrap();
        self.settle();
    }

    fn connect(&mut self, ip: [u8; 4], port: u16, from: u16) -> SocketHandle {
        let buf = || tcp::SocketBuffer::new(vec![0; 32 * 1024]);
        let mut s = tcp::Socket::new(buf(), buf());
        s.connect(self.iface.context(), (Ipv4Addr::from(ip), port), from).unwrap();
        let h = self.sockets.add(s);
        self.settle();
        h
    }

    fn socket(&mut self, h: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut(h)
    }

    fn take(&mut self) -> Vec<Frame> {
        std::mem::take(&mut self.commands)
    }
}

fn data(f: &[Frame]) -> Vec<u8> {
    f.iter().filter(|f| f.kind == proto::DATA).flat_map(|f| f.payload.clone()).collect()
}

#[test]
fn a_connection_carries_data_both_ways_and_closes() {
    let mut n = Net::new(NetConfig::default());
    let h = n.connect([93, 184, 216, 34], 80, 40000);
    let open = n.take();
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].kind, open[0].payload.as_slice()), (proto::OPEN, b"93.184.216.34:80".as_slice()));
    assert_eq!(n.socket(h).state(), tcp::State::SynSent, "not established before the outside is");
    let id = open[0].stream;
    n.host(proto::OPEN, id, b"");
    assert_eq!(n.socket(h).state(), tcp::State::Established);

    n.socket(h).send_slice(b"GET /").unwrap();
    n.settle();
    assert_eq!(data(&n.take()), b"GET /");

    n.host(proto::DATA, id, b"hello");
    let mut got = [0; 16];
    let len = n.socket(h).recv_slice(&mut got).unwrap();
    assert_eq!(&got[..len], b"hello");
    assert!(n.take().iter().any(|f| f.kind == proto::WINDOW && f.payload == 5u32.to_be_bytes()));

    n.socket(h).close();
    n.settle();
    assert!(n.take().iter().any(|f| f.kind == proto::CLOSE), "half-close is passed on");
    n.host(proto::DATA, id, b"tail");
    let len = n.socket(h).recv_slice(&mut got).unwrap();
    assert_eq!(&got[..len], b"tail", "the other direction stays open");
    n.host(proto::CLOSE, id, b"");
    assert!(!n.socket(h).may_recv());
    assert!(!n.gw.waiting_on_host());
}

#[test]
fn large_transfers_are_exact_and_respect_the_window() {
    let mut n = Net::new(NetConfig::default());
    let h = n.connect([1, 1, 1, 1], 443, 40001);
    let id = n.take()[0].stream;
    n.host(proto::OPEN, id, b"");

    // Upload more than the window without any grant: it stops at the window.
    let up: Vec<u8> = (0..900_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
    let (mut sent, mut got) = (0, Vec::new());
    for _ in 0..100 {
        sent += n.socket(h).send_slice(&up[sent..]).unwrap();
        n.settle();
        got.extend(data(&n.take()));
    }
    assert_eq!(got.len(), proto::INITIAL_WINDOW);
    n.host(proto::WINDOW, id, &(proto::INITIAL_WINDOW as u32).to_be_bytes());
    for _ in 0..100 {
        sent += n.socket(h).send_slice(&up[sent..]).unwrap();
        n.settle();
        got.extend(data(&n.take()));
    }
    assert_eq!(got, up);

    // Download, with the guest reading slowly.
    for chunk in up[..proto::INITIAL_WINDOW].chunks(proto::MAX_PAYLOAD) {
        n.host(proto::DATA, id, chunk);
    }
    let mut down = Vec::new();
    while down.len() < proto::INITIAL_WINDOW {
        let mut b = [0; 8192];
        let len = n.socket(h).recv_slice(&mut b).unwrap();
        down.extend_from_slice(&b[..len]);
        n.settle();
    }
    assert_eq!(down, up[..proto::INITIAL_WINDOW]);
    let granted: u32 = n.take().iter().filter(|f| f.kind == proto::WINDOW).map(|f| u32::from_be_bytes(f.payload[..].try_into().unwrap())).sum();
    assert_eq!(granted as usize, proto::INITIAL_WINDOW);
}

#[test]
fn failures_and_refusals_reset_the_guest() {
    let mut n = Net::new(NetConfig::default());
    let h = n.connect([8, 8, 8, 8], 81, 40002);
    let id = n.take()[0].stream;
    n.host(proto::ERROR, id, b"connection refused");
    assert_eq!(n.socket(h).state(), tcp::State::Closed);

    // Private, loopback and metadata addresses never reach the host.
    for (i, ip) in [[10, 0, 0, 1], [127, 0, 0, 1], [169, 254, 169, 254], [10, 0, 2, 2]].into_iter().enumerate() {
        let h = n.connect(ip, 80, 40010 + i as u16);
        assert_eq!(n.socket(h).state(), tcp::State::Closed, "{ip:?}");
    }
    assert!(n.take().is_empty());
    assert_eq!(n.gw.stats.refused, 4);
}

#[test]
fn a_reset_from_the_guest_is_passed_on() {
    let mut n = Net::new(NetConfig::default());
    let h = n.connect([9, 9, 9, 9], 80, 40003);
    let id = n.take()[0].stream;
    n.host(proto::OPEN, id, b"");
    n.socket(h).abort();
    n.settle();
    assert!(n.take().iter().any(|f| f.kind == proto::RESET && f.stream == id));
    assert!(!n.gw.waiting_on_host());
}

/// Ethernet + IPv4 + UDP from the guest (checksums left zero: the gateway does not check its own traffic).
fn udp(dst: Ipv4Addr, sport: u16, dport: u16, data: &[u8]) -> Vec<u8> {
    let mut f = vec![0xff; 6];
    f.extend([2, 0, 0, 0, 0, 1, 8, 0, 0x45, 0]);
    f.extend((28 + data.len() as u16).to_be_bytes());
    f.extend([0, 0, 0, 0, 64, 17, 0, 0]);
    f.extend(GUEST_IP.octets());
    f.extend(dst.octets());
    f.extend(sport.to_be_bytes());
    f.extend(dport.to_be_bytes());
    f.extend((8 + data.len() as u16).to_be_bytes());
    f.extend([0, 0]);
    f.extend(data);
    f
}

fn reply(gw: &mut Gateway) -> Vec<u8> {
    gw.poll(1);
    gw.pop_frame().expect("a reply")[42..].to_vec()
}

#[test]
fn dhcp_offers_and_acks_the_fixed_lease() {
    let mut gw = Gateway::new(NetConfig::default());
    for (kind, answer) in [(1u8, 2u8), (3, 5)] {
        let mut req = vec![0u8; 240];
        req[0] = 1;
        req[4..8].copy_from_slice(&[1, 2, 3, 4]);
        req[236..240].copy_from_slice(&[99, 130, 83, 99]);
        req.extend([53, 1, kind, 255]);
        gw.guest_frame(udp(Ipv4Addr::BROADCAST, 68, 67, &req));
        let r = reply(&mut gw);
        assert_eq!(&r[4..8], [1, 2, 3, 4]);
        assert_eq!(&r[16..20], GUEST_IP.octets());
        assert_eq!(&r[240..243], [53, 1, answer]);
    }
}

#[test]
fn dns_asks_the_host_for_a_records_only() {
    let mut gw = Gateway::new(NetConfig::default());
    let query = |qtype: u8| {
        let mut q = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        q.extend(b"\x07example\x03com\x00");
        q.extend([0, qtype, 0, 1]);
        q
    };
    gw.guest_frame(udp(GATEWAY_IP, 5000, 53, &query(28)));
    let r = reply(&mut gw);
    assert_eq!((&r[..2], r[7]), ([0xab, 0xcd].as_slice(), 0), "AAAA: no records, no lookup");
    assert!(gw.take_commands().is_empty());

    gw.guest_frame(udp(GATEWAY_IP, 5001, 53, &query(1)));
    gw.poll(2);
    let c = proto::decode_all(&gw.take_commands()).unwrap();
    assert_eq!((c[0].kind, c[0].payload.as_slice()), (proto::RESOLVE, b"example.com".as_slice()));
    assert!(gw.waiting_on_host());
    let mut b = Vec::new();
    Frame::new(proto::RESOLVE, c[0].stream, "93.184.216.34\n2606:2800::1").encode(&mut b);
    gw.deliver(&b).unwrap();
    let r = reply(&mut gw);
    assert_eq!((r[3] & 15, r[7]), (0, 1));
    assert_eq!(&r[r.len() - 4..], [93, 184, 216, 34]);
}

#[test]
fn hostile_frames_are_ignored() {
    let mut gw = Gateway::new(NetConfig::default());
    let good = udp(GATEWAY_IP, 1, 53, &[0; 12]);
    for len in 0..good.len() {
        gw.guest_frame(good[..len].to_vec());
    }
    let mut x = 1u32;
    for _ in 0..3000 {
        let mut f = good.clone();
        for _ in 0..6 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            let i = (x >> 8) as usize % f.len();
            f[i] = x as u8;
        }
        gw.guest_frame(f);
        gw.poll(x as u64 % 1000);
    }
}

#[test]
fn pings_are_answered_only_when_the_host_heard_back() {
    let mut gw = Gateway::new(NetConfig::default());
    let ping = |dst: [u8; 4], ttl: u8, seq: u8| {
        let mut f = udp(dst.into(), 0, 0, &[]);
        f.truncate(34);
        f[16..18].copy_from_slice(&32u16.to_be_bytes());
        f[22] = ttl;
        f[23] = 1; // ICMP
        f.extend([8, 0, 0, 0, 0, 7, 0, seq, b'p', b'i', b'n', b'g']);
        f
    };
    for f in [ping([10, 0, 0, 1], 64, 0), ping([1, 1, 1, 1], 3, 1)] {
        gw.guest_frame(f);
    }
    gw.poll(1);
    assert!(gw.take_commands().is_empty(), "private addresses and traceroute probes go nowhere");

    gw.guest_frame(ping([1, 1, 1, 1], 64, 2));
    gw.guest_frame(ping([9, 9, 9, 9], 64, 3));
    gw.poll(2);
    let c = proto::decode_all(&gw.take_commands()).unwrap();
    assert_eq!((c[0].kind, c[0].payload.as_slice()), (proto::PING, b"1.1.1.1".as_slice()));
    assert!(gw.pop_frame().is_none(), "nothing is answered up front");
    let mut b = Vec::new();
    Frame::new(proto::PING, c[0].stream, []).encode(&mut b);
    Frame::new(proto::ERROR, c[1].stream, "no reply").encode(&mut b);
    gw.deliver(&b).unwrap();
    gw.poll(3);
    let r = gw.pop_frame().expect("a reply");
    assert_eq!(&r[26..30], [1, 1, 1, 1], "from the pinged host");
    assert_eq!((r[34], &r[38..]), (0, [0, 7, 0, 2, b'p', b'i', b'n', b'g'].as_slice()));
    assert!(gw.pop_frame().is_none());
    assert!(!gw.waiting_on_host());
}

#[test]
fn datagrams_go_out_and_replies_come_from_the_right_address() {
    let mut gw = Gateway::new(NetConfig::default());
    for dst in [[10, 0, 0, 1], [255, 255, 255, 255], [224, 0, 0, 251]] {
        gw.guest_frame(udp(dst.into(), 4000, 123, b"no"));
    }
    gw.poll(1);
    assert!(gw.take_commands().is_empty(), "private, broadcast and multicast stay inside");

    let server = Ipv4Addr::new(162, 159, 200, 1);
    gw.guest_frame(udp(server, 4000, 123, b"one"));
    gw.guest_frame(udp(server, 4000, 123, b"two"));
    gw.poll(2);
    let c = proto::decode_all(&gw.take_commands()).unwrap();
    let kinds: Vec<_> = c.iter().map(|f| (f.kind, f.payload.clone())).collect();
    assert_eq!(kinds, [(proto::UDP, b"162.159.200.1:123".to_vec()), (proto::DATA, b"one".to_vec()), (proto::DATA, b"two".to_vec())]);
    assert!(gw.waiting_on_host());

    let mut b = Vec::new();
    Frame::new(proto::DATA, c[0].stream, "pong").encode(&mut b);
    gw.deliver(&b).unwrap();
    gw.poll(3);
    let r = gw.pop_frame().expect("a reply");
    assert_eq!(&r[26..30], server.octets());
    assert_eq!((&r[34..38], &r[42..]), ([0, 123, 0x0f, 0xa0].as_slice(), b"pong".as_slice()));

    gw.poll(120_000_000);
    let c2 = proto::decode_all(&gw.take_commands()).unwrap();
    assert_eq!((c2[0].kind, c2[0].stream), (proto::RESET, c[0].stream), "idle flows are closed");
    assert!(!gw.waiting_on_host());
}
