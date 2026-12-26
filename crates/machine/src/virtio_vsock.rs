//! virtio-vsock: streams from the host to programs in the guest.
//!
//! The host opens every connection; one from the guest is refused. (The agent tries one when it is ready to listen:
//! until that knock, streams wait here. A guest without an agent never answers.) Towards the host a connection is a stream of
//! the relay's frames ([`crate::net::proto`]), so that the module needs no imports and has one format to speak:
//!
//! - host to guest: `OPEN` (no payload), `DATA`, `RESET`, and `WINDOW` to allow the guest that many more bytes
//! - guest to host: `OPEN` (connected), `DATA`, `CLOSE` (the guest is done, and the stream gone), `ERROR` (it was refused
//!   or broke), and `WINDOW` to allow the host more
//!
//! Each side may send [`WINDOW_BYTES`] on a new stream. What is buffered here is bounded by that, whatever the guest does.

use crate::net::proto::{decode_all, Frame, CLOSE, DATA, ERROR, MAX_PAYLOAD, OPEN, RESET, WINDOW};
use crate::virtio::Mmio;
use std::collections::{BTreeMap, VecDeque};

const DEVICE_ID_VSOCK: u32 = 19;
const RX: usize = 0;
const TX: usize = 1;
const HOST_CID: u64 = 2;
const GUEST_CID: u64 = 3;
/// Where the guest's agent listens, and the port it knocks on (crates/agent).
pub const AGENT_PORT: u32 = 5000;
/// Bytes either side may have on the way on one stream.
pub const WINDOW_BYTES: u32 = 256 * 1024;
pub const MAX_STREAMS: usize = 64;

/// struct virtio_vsock_hdr
const HDR: usize = 44;
const TYPE_STREAM: u16 = 1;
const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RST: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_RW: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;
/// OP_SHUTDOWN: the peer sends no more.
const SHUT_SEND: u32 = 2;
/// Answers to the guest that may wait for a buffer before its requests have to.
const MAX_REPLIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    len: u32,
    ty: u16,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
}

impl Header {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(HDR);
        b.extend(self.src_cid.to_le_bytes());
        b.extend(self.dst_cid.to_le_bytes());
        for v in [self.src_port, self.dst_port, self.len] {
            b.extend(v.to_le_bytes());
        }
        b.extend(self.ty.to_le_bytes());
        b.extend(self.op.to_le_bytes());
        for v in [self.flags, self.buf_alloc, self.fwd_cnt] {
            b.extend(v.to_le_bytes());
        }
        b
    }

    fn decode(b: &[u8]) -> Option<Self> {
        let b = b.get(..HDR)?;
        let u16_at = |o: usize| u16::from_le_bytes(b[o..o + 2].try_into().unwrap());
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        Some(Self {
            src_cid: u64_at(0),
            dst_cid: u64_at(8),
            src_port: u32_at(16),
            dst_port: u32_at(20),
            len: u32_at(24),
            ty: u16_at(28),
            op: u16_at(30),
            flags: u32_at(32),
            buf_alloc: u32_at(36),
            fwd_cnt: u32_at(40),
        })
    }
}

#[derive(Default)]
struct Conn {
    /// The request to connect is out.
    asked: bool,
    open: bool,
    /// For the guest, not sent yet.
    out: VecDeque<u8>,
    /// Bytes sent to the guest, and what it says of its buffer: how large, and how much it has taken out.
    sent: u32,
    peer_alloc: u32,
    peer_taken: u32,
    /// Bytes from the guest, and how many of them the host has taken.
    got: u32,
    taken: u32,
    /// Tell the guest about `taken`.
    credit: bool,
}

impl Conn {
    fn room(&self) -> usize {
        self.peer_alloc.saturating_sub(self.sent.wrapping_sub(self.peer_taken)) as usize
    }

    fn has_work(&self, up: bool) -> bool {
        (!self.asked && up) || self.credit || (self.open && !self.out.is_empty() && self.room() > 0)
    }
}

pub struct VirtioVsock {
    mmio: Mmio,
    /// The agent has knocked.
    up: bool,
    /// By stream number, which is also the host's port.
    conns: BTreeMap<u32, Conn>,
    /// Packets without data for the guest: (its port, ours, what).
    replies: VecDeque<(u32, u32, u16)>,
    /// Frames for the host.
    frames: Vec<u8>,
}

impl VirtioVsock {
    pub fn new() -> Self {
        Self { mmio: Mmio::new(DEVICE_ID_VSOCK, 0, 3), up: false, conns: BTreeMap::new(), replies: VecDeque::new(), frames: Vec::new() }
    }

    pub fn irq(&self) -> bool {
        self.mmio.irq()
    }

    pub fn read(&mut self, off: u64, size: u8) -> u64 {
        self.mmio.read(off, size, &GUEST_CID.to_le_bytes())
    }

    pub fn write(&mut self, off: u64, size: u8, v: u64) {
        if self.mmio.write(off, size, v) {
            // The guest starts over. What it has not heard of yet can still be asked for.
            self.up = false;
            self.replies.clear();
            let gone: Vec<u32> = self.conns.iter().filter(|(_, c)| c.asked).map(|(id, _)| *id).collect();
            for id in gone {
                self.fail(id, "the guest is shutting down");
            }
        }
    }

    pub fn has_frames(&self) -> bool {
        !self.frames.is_empty()
    }

    pub fn take_frames(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.frames)
    }

    /// Frames from the host. An error is a mistake of the host's; nothing after it is carried out.
    pub fn deliver(&mut self, frames: &[u8]) -> Result<(), &'static str> {
        for f in decode_all(frames)? {
            if f.kind == OPEN {
                if self.conns.contains_key(&f.stream) {
                    return Err("vsock: the stream is already open");
                }
                if self.conns.len() >= MAX_STREAMS {
                    self.push(ERROR, f.stream, "too many streams are open");
                } else {
                    self.conns.insert(f.stream, Conn::default());
                }
                continue;
            }
            // It may have ended while this was on its way.
            let Some(c) = self.conns.get_mut(&f.stream) else { continue };
            match f.kind {
                DATA => {
                    if c.out.len() + f.payload.len() > WINDOW_BYTES as usize {
                        return Err("vsock: more data than the window allows");
                    }
                    c.out.extend(f.payload);
                }
                WINDOW => {
                    let n = u32::from_be_bytes(f.payload.as_slice().try_into().map_err(|_| "vsock: bad WINDOW")?);
                    if n > c.got.wrapping_sub(c.taken) {
                        return Err("vsock: a window for more than was sent");
                    }
                    c.taken = c.taken.wrapping_add(n);
                    c.credit = true;
                }
                RESET => {
                    if c.asked {
                        self.replies.push_back((AGENT_PORT, f.stream, OP_RST));
                    }
                    self.conns.remove(&f.stream);
                }
                _ => return Err("vsock: unexpected frame"),
            }
        }
        Ok(())
    }

    /// Move packets between the rings and the streams.
    pub fn service(&mut self, ram: &mut [u8], base: u64) {
        let kicked = std::mem::take(&mut self.mmio.notify);
        if kicked && self.mmio.live(TX) && self.transmit(ram, base).is_none() {
            self.mmio.broken();
        }
        let work = !self.replies.is_empty() || self.conns.values().any(|c| c.has_work(self.up));
        if work && self.mmio.live(RX) && self.receive(ram, base).is_none() {
            self.mmio.broken();
        }
    }

    fn transmit(&mut self, ram: &mut [u8], base: u64) -> Option<()> {
        // A guest that posts no buffers for the answers has to wait with its requests.
        while self.replies.len() < MAX_REPLIES {
            let Some(chain) = self.mmio.peek(TX, ram, base)? else { return Some(()) };
            self.packet(&chain.req);
            self.mmio.complete(TX, ram, base, chain, &[])?;
        }
        self.mmio.notify = true; // go on when there is room
        Some(())
    }

    /// A packet from the guest.
    fn packet(&mut self, p: &[u8]) {
        let Some(h) = Header::decode(p) else { return };
        if h.src_cid != GUEST_CID || h.dst_cid != HOST_CID {
            return;
        }
        if h.op == OP_REQUEST {
            self.up |= h.dst_port == AGENT_PORT;
            self.replies.push_back((h.src_port, h.dst_port, OP_RST));
            return;
        }
        let known = h.ty == TYPE_STREAM && h.src_port == AGENT_PORT;
        let Some(c) = self.conns.get_mut(&h.dst_port).filter(|c| known && c.asked) else {
            if h.op != OP_RST {
                self.replies.push_back((h.src_port, h.dst_port, OP_RST));
            }
            return;
        };
        c.peer_alloc = h.buf_alloc;
        c.peer_taken = h.fwd_cnt;
        let id = h.dst_port;
        match h.op {
            OP_RESPONSE if !c.open => {
                c.open = true;
                self.push(OPEN, id, "");
            }
            OP_RW if c.open => {
                let data = &p[HDR..];
                if data.len() != h.len as usize || c.got.wrapping_sub(c.taken) as usize + data.len() > WINDOW_BYTES as usize {
                    self.replies.push_back((h.src_port, id, OP_RST));
                    return self.fail(id, "the guest broke the protocol");
                }
                c.got = c.got.wrapping_add(h.len);
                for part in data.chunks(MAX_PAYLOAD) {
                    self.push(DATA, id, part);
                }
            }
            OP_CREDIT_UPDATE if c.open => {}
            OP_CREDIT_REQUEST if c.open => c.credit = true,
            OP_SHUTDOWN if c.open => {
                if h.flags & SHUT_SEND != 0 {
                    self.conns.remove(&id);
                    self.replies.push_back((h.src_port, id, OP_RST)); // or the guest waits for it
                    self.push(CLOSE, id, "");
                }
            }
            OP_RST => {
                let why = if c.open { "the guest ended the connection" } else { "the guest refused the connection" };
                self.fail(id, why);
            }
            _ => {
                self.replies.push_back((h.src_port, id, OP_RST));
                self.fail(id, "the guest broke the protocol");
            }
        }
    }

    /// Fill posted buffers.
    fn receive(&mut self, ram: &mut [u8], base: u64) -> Option<()> {
        while let Some((port, host_port, op)) = self.replies.front().copied() {
            let Some(chain) = self.mmio.peek(RX, ram, base)? else { return Some(()) };
            let h = Header { src_cid: HOST_CID, dst_cid: GUEST_CID, src_port: host_port, dst_port: port, len: 0, ty: TYPE_STREAM, op, flags: 0, buf_alloc: 0, fwd_cnt: 0 };
            self.mmio.complete(RX, ram, base, chain, &h.encode())?;
            self.replies.pop_front();
        }
        // One packet for each stream in turn, so that a busy one does not keep the others waiting.
        loop {
            let mut any = false;
            let ids: Vec<u32> = self.conns.iter().filter(|(_, c)| c.has_work(self.up)).map(|(id, _)| *id).collect();
            for id in ids {
                let Some(chain) = self.mmio.peek(RX, ram, base)? else { return Some(()) };
                let space = chain.out.iter().map(|r| r.len()).sum::<usize>().checked_sub(HDR)?;
                let c = self.conns.get_mut(&id)?;
                let mut data = Vec::new();
                let op = if !c.asked {
                    c.asked = true;
                    OP_REQUEST
                } else {
                    if c.open {
                        let n = c.out.len().min(c.room()).min(space);
                        data = c.out.drain(..n).collect();
                    }
                    if data.is_empty() { OP_CREDIT_UPDATE } else { OP_RW }
                };
                c.credit = false; // every packet carries it
                c.sent = c.sent.wrapping_add(data.len() as u32);
                let h = Header {
                    src_cid: HOST_CID,
                    dst_cid: GUEST_CID,
                    src_port: id,
                    dst_port: AGENT_PORT,
                    len: data.len() as u32,
                    ty: TYPE_STREAM,
                    op,
                    flags: 0,
                    buf_alloc: WINDOW_BYTES,
                    fwd_cnt: c.taken,
                };
                let mut packet = h.encode();
                packet.extend(&data);
                self.mmio.complete(RX, ram, base, chain, &packet)?;
                if !data.is_empty() {
                    self.push(WINDOW, id, (data.len() as u32).to_be_bytes());
                }
                any = true;
            }
            if !any {
                return Some(());
            }
        }
    }

    fn push(&mut self, kind: u8, stream: u32, payload: impl AsRef<[u8]>) {
        Frame::new(kind, stream, payload.as_ref()).encode(&mut self.frames);
    }

    fn fail(&mut self, id: u32, why: &str) {
        self.conns.remove(&id);
        self.push(ERROR, id, why);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x4000_0000;
    const N: u64 = 8;

    /// The driver's side: rings of 8 one-descriptor buffers of 4 KiB for RX and TX.
    struct Guest {
        d: VirtioVsock,
        ram: Vec<u8>,
        avail: [u16; 2],
        used: [u16; 2],
    }

    impl Guest {
        fn new() -> Self {
            let mut g = Self { d: VirtioVsock::new(), ram: vec![0; 0x20_0000], avail: [0; 2], used: [0; 2] };
            for v in [0u64, 1, 3] {
                g.d.write(0x70, 4, v);
            }
            g.d.write(0x24, 4, 1);
            g.d.write(0x20, 4, 1);
            g.d.write(0x70, 4, 11);
            for q in 0..2u64 {
                g.d.write(0x30, 4, q);
                g.d.write(0x38, 4, N);
                for (r, a) in [(0x80, 0), (0x90, 0x1000), (0xa0, 0x2000)] {
                    let at = BASE + 0x10_000 * (q + 1) + a;
                    g.d.write(r, 4, at & 0xffff_ffff);
                    g.d.write(r + 4, 4, at >> 32);
                }
                g.d.write(0x44, 4, 1);
            }
            g.d.write(0x70, 4, 15);
            g
        }

        fn ring(q: usize) -> usize {
            0x10_000 * (q + 1)
        }

        fn buffer(q: usize, i: usize) -> usize {
            0x10_0000 + 0x10_000 * q + 0x1000 * i
        }

        fn post(&mut self, q: usize, len: usize) {
            let i = self.avail[q] as usize % N as usize;
            let (r, b) = (Self::ring(q), Self::buffer(q, i));
            self.ram[r + 16 * i..][..8].copy_from_slice(&(BASE + b as u64).to_le_bytes());
            self.ram[r + 16 * i + 8..][..4].copy_from_slice(&(len as u32).to_le_bytes());
            self.ram[r + 16 * i + 12..][..2].copy_from_slice(&if q == RX { 2u16 } else { 0 }.to_le_bytes());
            self.ram[r + 0x1004 + 2 * i..][..2].copy_from_slice(&(i as u16).to_le_bytes());
            self.avail[q] += 1;
            let n = self.avail[q].to_le_bytes();
            self.ram[r + 0x1002..][..2].copy_from_slice(&n);
        }

        fn send(&mut self, op: u16, host_port: u32, data: &[u8], more: impl FnOnce(&mut Header)) {
            let mut h = Header { src_cid: 3, dst_cid: 2, src_port: AGENT_PORT, dst_port: host_port, len: data.len() as u32, ty: 1, op, flags: 0, buf_alloc: 1 << 18, fwd_cnt: 0 };
            more(&mut h);
            let mut p = h.encode();
            p.extend(data);
            let b = Self::buffer(TX, self.avail[TX] as usize % N as usize);
            self.ram[b..b + p.len()].copy_from_slice(&p);
            self.post(TX, p.len());
            self.d.write(0x50, 4, TX as u64);
            self.d.service(&mut self.ram, BASE);
        }

        /// Everything the device has put in the receive buffers; they are posted again.
        fn heard(&mut self) -> Vec<(u16, u32, Vec<u8>, u32)> {
            self.d.service(&mut self.ram, BASE);
            let mut out = Vec::new();
            let r = Self::ring(RX);
            while u16::from_le_bytes(self.ram[r + 0x2002..][..2].try_into().unwrap()) != self.used[RX] {
                let i = self.used[RX] as usize % N as usize;
                let n = u32::from_le_bytes(self.ram[r + 0x2004 + 8 * i + 4..][..4].try_into().unwrap()) as usize;
                let b = Self::buffer(RX, i);
                let h = Header::decode(&self.ram[b..b + n]).unwrap();
                out.push((h.op, h.src_port, self.ram[b + HDR..b + n].to_vec(), h.fwd_cnt));
                self.used[RX] += 1;
            }
            out
        }

        fn host(&mut self, kind: u8, stream: u32, payload: &[u8]) -> Result<(), &'static str> {
            let mut b = Vec::new();
            Frame::new(kind, stream, payload).encode(&mut b);
            self.d.deliver(&b)
        }

        fn frames(&mut self) -> Vec<(u8, u32, Vec<u8>)> {
            decode_all(&self.d.take_frames()).unwrap().into_iter().map(|f| (f.kind, f.stream, f.payload)).collect()
        }

        fn connected() -> Self {
            let mut g = Self::new();
            (0..N).for_each(|_| g.post(RX, 4096));
            g.host(OPEN, 7, b"").unwrap();
            assert!(g.heard().is_empty(), "waits for the agent");
            g.send(OP_REQUEST, AGENT_PORT, b"", |h| h.src_port = 1023);
            assert_eq!(g.heard(), [(OP_RST, AGENT_PORT, vec![], 0), (OP_REQUEST, 7, vec![], 0)]);
            g.post(RX, 4096);
            g.send(OP_RESPONSE, 7, b"", |_| {});
            assert_eq!(g.frames(), [(OPEN, 7, vec![])]);
            g
        }
    }

    #[test]
    fn a_stream_carries_data_both_ways_and_ends() {
        let mut g = Guest::connected();
        assert_eq!((g.d.read(8, 4), g.d.read(0x100, 8)), (19, 3));
        g.host(DATA, 7, b"to the guest").unwrap();
        assert_eq!(g.heard(), [(OP_RW, 7, b"to the guest".to_vec(), 0)]);
        assert_eq!(g.frames(), [(WINDOW, 7, 12u32.to_be_bytes().to_vec())]);
        g.send(OP_RW, 7, b"back", |_| {});
        assert_eq!(g.frames(), [(DATA, 7, b"back".to_vec())]);
        g.host(WINDOW, 7, &4u32.to_be_bytes()).unwrap();
        assert_eq!(g.heard(), [(OP_CREDIT_UPDATE, 7, vec![], 4)]);
        g.send(OP_SHUTDOWN, 7, b"", |h| h.flags = 3);
        assert_eq!(g.frames(), [(CLOSE, 7, vec![])]);
        assert_eq!(g.heard(), [(OP_RST, 7, vec![], 0)]);
        assert!(g.host(DATA, 7, b"late").is_ok(), "it may have been on its way");
    }

    #[test]
    fn what_is_asked_before_the_guest_is_up_waits_for_it() {
        let mut d = VirtioVsock::new();
        let mut b = Vec::new();
        Frame::new(OPEN, 1, vec![]).encode(&mut b);
        d.deliver(&b).unwrap();
        d.write(0x70, 4, 0); // Linux resets a device first
        assert!(!d.has_frames() && d.conns[&1].has_work(true));
    }

    #[test]
    fn data_waits_for_the_guests_buffer_space_and_streams_take_turns() {
        let mut g = Guest::connected();
        g.host(OPEN, 9, b"").unwrap();
        g.heard();
        g.send(OP_RESPONSE, 9, b"", |_| {});
        g.send(OP_CREDIT_UPDATE, 7, b"", |h| h.buf_alloc = 100);
        g.host(DATA, 7, &[1; 150]).unwrap();
        g.host(DATA, 9, &[2; 9000]).unwrap();
        // 8 buffers were posted; two went to the requests to connect.
        let sizes: Vec<_> = g.heard().iter().map(|(_, id, d, _)| (*id, d.len())).collect();
        assert_eq!(sizes, [(7, 100), (9, 4052), (9, 4052), (9, 896)]);
        g.send(OP_CREDIT_UPDATE, 7, b"", |h| (h.buf_alloc, h.fwd_cnt) = (100, 100));
        assert_eq!(g.heard(), [(OP_RW, 7, vec![1; 50], 0)]);
    }

    #[test]
    fn a_guest_cannot_connect_send_too_much_or_flood_us_with_answers() {
        let mut g = Guest::connected();
        g.send(OP_REQUEST, 1234, b"", |h| h.src_port = 99);
        assert_eq!(g.heard().iter().map(|x| (x.0, x.1)).collect::<Vec<_>>(), [(OP_RST, 1234)]);
        assert!(g.frames().is_empty());
        let mut total = 0;
        let end = loop {
            g.send(OP_RW, 7, &[0; 4000], |_| {});
            match g.frames().pop() {
                Some((DATA, 7, d)) => total += d.len(),
                other => break other,
            }
        };
        assert!(total <= WINDOW_BYTES as usize && total > WINDOW_BYTES as usize - 4000);
        assert_eq!(end.unwrap().0, ERROR);
        // No more receive buffers are posted: requests are left in the queue once enough answers wait.
        for _ in 0..MAX_REPLIES + 5 {
            g.send(OP_REQUEST, 5, b"", |h| h.src_port = 99);
            if g.d.replies.len() == MAX_REPLIES {
                break;
            }
        }
        assert!(g.d.replies.len() <= MAX_REPLIES);
        // Header fields that lie, and packets too short for one.
        g.send(OP_RW, 7, b"", |h| h.len = 1 << 30);
        g.send(77, 7, b"", |_| {});
    }

    #[test]
    fn the_host_is_told_of_a_refusal_and_its_own_mistakes() {
        let mut g = Guest::new();
        (0..N).for_each(|_| g.post(RX, 4096));
        g.host(OPEN, 1, b"").unwrap();
        g.send(OP_REQUEST, AGENT_PORT, b"", |_| {});
        g.heard();
        g.send(OP_RST, 1, b"", |_| {});
        assert_eq!(g.frames(), [(ERROR, 1, b"the guest refused the connection".to_vec())]);
        g.host(OPEN, 2, b"").unwrap();
        assert!(g.host(OPEN, 2, b"").is_err());
        assert!(g.host(WINDOW, 2, &1u32.to_be_bytes()).is_err());
        for _ in 0..4 {
            g.host(DATA, 2, &[0; MAX_PAYLOAD]).unwrap();
        }
        assert!(g.host(DATA, 2, &[0; 1]).is_err());
        for id in 100..100 + MAX_STREAMS as u32 {
            g.host(OPEN, id, b"").unwrap();
        }
        assert_eq!(g.frames(), [(ERROR, 99 + MAX_STREAMS as u32, b"too many streams are open".to_vec())]);
    }
}
