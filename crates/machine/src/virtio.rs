//! virtio-mmio (modern, version 2) transport with a single device: virtio-9p.
//!
//! The guest kicks the queue by writing `QueueNotify`; the machine calls
//! [`Virtio9p::service`] from its poll loop (guest RAM is not reachable from the
//! register interface), which runs each request through the 9P server and posts
//! the reply on the used ring. Requests complete synchronously, so every kick is
//! answered by the next poll.

use std::ops::Range;
use subimago_vfs::P9Server;

const MAGIC: u32 = 0x7472_6976; // "virt"
const DEVICE_ID_9P: u32 = 9;
const VENDOR: u32 = 0x4d49_4753; // "SGIM"
const QUEUE_MAX: u32 = 128;
const F_MOUNT_TAG: u64 = 1 << 0; // VIRTIO_9P_MOUNT_TAG
const F_VERSION_1: u64 = 1 << 32;

const ST_FEATURES_OK: u32 = 8;
const ST_NEEDS_RESET: u32 = 0x40;
#[cfg(test)]
const ST_NEEDS_RESET_64: u64 = ST_NEEDS_RESET as u64;
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const DESC_INDIRECT: u16 = 4;

pub struct Virtio9p {
    tag: Vec<u8>,
    pub server: P9Server,
    dev_feat_sel: u32,
    drv_feat_sel: u32,
    drv_feat: u64,
    status: u32,
    queue_sel: u32,
    num: u32,
    ready: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last_avail: u16,
    used_idx: u16,
    int_status: u32,
    notify: bool,
    /// The head request is waiting for chunks from a lazy store. It stays on the avail
    /// ring untouched; `resume` lets the next `service` retry it.
    parked: bool,
    generation: u32,
}

fn lo(v: u64, x: u32) -> u64 {
    (v & !0xffff_ffff) | x as u64
}
fn hi(v: u64, x: u32) -> u64 {
    (v & 0xffff_ffff) | (x as u64) << 32
}

impl Virtio9p {
    pub fn new(tag: &str, server: P9Server) -> Self {
        Self {
            tag: tag.as_bytes().to_vec(),
            server,
            dev_feat_sel: 0,
            drv_feat_sel: 0,
            drv_feat: 0,
            status: 0,
            queue_sel: 0,
            num: 0,
            ready: false,
            desc: 0,
            avail: 0,
            used: 0,
            last_avail: 0,
            used_idx: 0,
            int_status: 0,
            notify: false,
            parked: false,
            generation: 0,
        }
    }

    fn reset(&mut self) {
        let (tag, server) = (std::mem::take(&mut self.tag), std::mem::replace(&mut self.server, P9Server::new(subimago_vfs::Vfs::empty(std::rc::Rc::new(subimago_vfs::MemStore::default())))));
        let mut fresh = Virtio9p::new("", server);
        fresh.tag = tag;
        fresh.generation = self.generation;
        *self = fresh;
    }

    /// True while a request waits for store data (the machine reports `Stop::Fetch`).
    pub fn parked(&self) -> bool {
        self.parked
    }

    /// The host supplied (or gave up on) the wanted chunks: retry the parked request.
    pub fn resume(&mut self) {
        if self.parked {
            self.parked = false;
            self.notify = true;
        }
    }

    pub fn irq(&self) -> bool {
        self.int_status != 0
    }

    fn config(&self, i: usize) -> u8 {
        // struct virtio_9p_config { le16 tag_len; u8 tag[]; }
        let l = self.tag.len() as u16;
        match i {
            0 => l as u8,
            1 => (l >> 8) as u8,
            _ => self.tag.get(i - 2).copied().unwrap_or(0),
        }
    }

    pub fn read(&mut self, off: u64, size: u8) -> u64 {
        if off >= 0x100 {
            return (0..size as usize).fold(0u64, |v, k| v | (self.config(off as usize - 0x100 + k) as u64) << (8 * k));
        }
        if size != 4 {
            return 0; // registers are 32-bit only
        }
        (match off {
            0x000 => MAGIC,
            0x004 => 2,
            0x008 => DEVICE_ID_9P,
            0x00c => VENDOR,
            0x010 => ((F_MOUNT_TAG | F_VERSION_1) >> (32 * (self.dev_feat_sel & 1))) as u32,
            0x034 => if self.queue_sel == 0 { QUEUE_MAX } else { 0 },
            0x044 => (self.queue_sel == 0 && self.ready) as u32,
            0x060 => self.int_status,
            0x070 => self.status,
            0x0fc => self.generation,
            _ => 0,
        }) as u64
    }

    pub fn write(&mut self, off: u64, size: u8, v: u64) {
        if off >= 0x100 || size != 4 {
            return;
        }
        let v = v as u32;
        let q0 = self.queue_sel == 0;
        match off {
            0x014 => self.dev_feat_sel = v,
            0x020 => {
                let shift = 32 * (self.drv_feat_sel & 1);
                self.drv_feat = (self.drv_feat & !(0xffff_ffffu64 << shift)) | (v as u64) << shift;
            }
            0x024 => self.drv_feat_sel = v,
            0x030 => self.queue_sel = v,
            0x038 if q0 => self.num = v.min(QUEUE_MAX),
            0x044 if q0 => self.ready = v & 1 != 0 && self.num > 0,
            0x050 => self.notify = true,
            0x064 => self.int_status &= !v,
            0x070 => {
                if v == 0 {
                    self.reset();
                } else {
                    self.status = v;
                    // Modern devices must be driven with VERSION_1; refuse otherwise.
                    if v & ST_FEATURES_OK != 0 && self.drv_feat & F_VERSION_1 == 0 {
                        self.status &= !ST_FEATURES_OK;
                    }
                }
            }
            0x080 if q0 => self.desc = lo(self.desc, v),
            0x084 if q0 => self.desc = hi(self.desc, v),
            0x090 if q0 => self.avail = lo(self.avail, v),
            0x094 if q0 => self.avail = hi(self.avail, v),
            0x0a0 if q0 => self.used = lo(self.used, v),
            0x0a4 if q0 => self.used = hi(self.used, v),
            _ => {}
        }
    }

    /// Process every request the guest has posted. `ram` is guest RAM starting at
    /// physical address `base`; `now` is guest time in seconds.
    pub fn service(&mut self, ram: &mut [u8], base: u64, now: u64) {
        if !self.notify || self.parked {
            return;
        }
        self.notify = false;
        if !self.ready || self.status & 4 == 0 {
            return;
        }
        if self.run_queue(ram, base, now).is_none() {
            // Malformed rings: the device is broken until the driver resets it.
            self.status |= ST_NEEDS_RESET;
            self.int_status |= 2; // config change, prompting the driver to look
        }
    }

    fn run_queue(&mut self, ram: &mut [u8], base: u64, now: u64) -> Option<()> {
        let n = self.num as u64;
        let ram_len = ram.len() as u64;
        let span = |addr: u64, len: u64| -> Option<Range<usize>> {
            let s = addr.checked_sub(base)?;
            let e = s.checked_add(len)?;
            (e <= ram_len).then_some(s as usize..e as usize)
        };
        let rd16 = |ram: &[u8], a: u64| -> Option<u16> { span(a, 2).map(|r| u16::from_le_bytes([ram[r.start], ram[r.start + 1]])) };
        loop {
            let avail_idx = rd16(ram, self.avail + 2)?;
            if avail_idx == self.last_avail {
                return Some(());
            }
            let head = rd16(ram, self.avail + 4 + 2 * (self.last_avail as u64 % n))? as u64;
            // Walk the descriptor chain, splitting into device-readable and writable parts.
            let (mut req, mut out): (Vec<u8>, Vec<Range<usize>>) = (Vec::new(), Vec::new());
            let mut i = head;
            for hops in 0.. {
                if i >= n || hops >= n {
                    return None;
                }
                let d = span(self.desc + 16 * i, 16)?;
                let d = &ram[d];
                let addr = u64::from_le_bytes(d[0..8].try_into().unwrap());
                let len = u32::from_le_bytes(d[8..12].try_into().unwrap()) as u64;
                let flags = u16::from_le_bytes(d[12..14].try_into().unwrap());
                let next = u16::from_le_bytes(d[14..16].try_into().unwrap()) as u64;
                if flags & DESC_INDIRECT != 0 {
                    return None; // not offered
                }
                let r = span(addr, len)?;
                if flags & DESC_WRITE != 0 {
                    out.push(r);
                } else {
                    if !out.is_empty() {
                        return None; // readable after writable is illegal
                    }
                    req.extend_from_slice(&ram[r]);
                }
                if flags & DESC_NEXT == 0 {
                    break;
                }
                i = next;
            }
            let Some(reply) = self.server.try_handle(&req, now) else {
                self.parked = true;
                return Some(());
            };
            let mut written = 0usize;
            for r in out {
                let k = r.len().min(reply.len() - written);
                ram[r.start..r.start + k].copy_from_slice(&reply[written..written + k]);
                written += k;
                if written == reply.len() {
                    break;
                }
            }
            let slot = span(self.used + 4 + 8 * (self.used_idx as u64 % n), 8)?;
            ram[slot.start..slot.start + 4].copy_from_slice(&(head as u32).to_le_bytes());
            ram[slot.start + 4..slot.end].copy_from_slice(&(written as u32).to_le_bytes());
            self.used_idx = self.used_idx.wrapping_add(1);
            let ui = span(self.used + 2, 2)?;
            ram[ui].copy_from_slice(&self.used_idx.to_le_bytes());
            self.last_avail = self.last_avail.wrapping_add(1);
            self.int_status |= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use subimago_vfs::{MemStore, Store, Vfs};

    const BASE: u64 = 0x8000_0000;
    const DESC: u64 = BASE + 0x1000;
    const AVAIL: u64 = BASE + 0x2000;
    const USED: u64 = BASE + 0x3000;
    const REQ: u64 = BASE + 0x4000;
    const RESP: u64 = BASE + 0x5000;

    fn dev() -> Virtio9p {
        Virtio9p::new("subimago", P9Server::new(Vfs::empty(Rc::new(MemStore::default()))))
    }

    fn setup(d: &mut Virtio9p) {
        assert_eq!(d.read(0, 4), MAGIC as u64);
        assert_eq!(d.read(4, 4), 2);
        assert_eq!(d.read(8, 4), 9);
        d.write(0x70, 4, 1);
        d.write(0x70, 4, 3);
        d.write(0x14, 4, 1);
        assert_eq!(d.read(0x10, 4), 1, "VERSION_1 offered in the high word");
        d.write(0x24, 4, 1);
        d.write(0x20, 4, 1);
        d.write(0x24, 4, 0);
        d.write(0x20, 4, 1);
        d.write(0x70, 4, 11);
        assert_eq!(d.read(0x70, 4) & 8, 8, "FEATURES_OK sticks");
        d.write(0x30, 4, 0);
        assert_eq!(d.read(0x34, 4), 128);
        d.write(0x38, 4, 8);
        for (r, a) in [(0x80, DESC), (0x90, AVAIL), (0xa0, USED)] {
            d.write(r, 4, a & 0xffff_ffff);
            d.write(r + 4, 4, a >> 32);
        }
        d.write(0x44, 4, 1);
        d.write(0x70, 4, 15);
    }

    fn put(ram: &mut [u8], a: u64, b: &[u8]) {
        ram[(a - BASE) as usize..][..b.len()].copy_from_slice(b);
    }

    fn desc(ram: &mut [u8], i: u64, addr: u64, len: u32, flags: u16, next: u16) {
        let mut d = addr.to_le_bytes().to_vec();
        d.extend(len.to_le_bytes());
        d.extend(flags.to_le_bytes());
        d.extend(next.to_le_bytes());
        put(ram, DESC + 16 * i, &d);
    }

    fn tversion() -> Vec<u8> {
        let mut m = vec![0; 4];
        m.extend([100, 1, 0]);
        m.extend(65536u32.to_le_bytes());
        m.extend(8u16.to_le_bytes());
        m.extend(b"9P2000.L");
        let l = m.len() as u32;
        m[..4].copy_from_slice(&l.to_le_bytes());
        m
    }

    #[test]
    fn config_space_has_the_mount_tag() {
        let mut d = dev();
        assert_eq!(d.read(0x100, 2), 8);
        assert_eq!(d.read(0x102, 1), b's' as u64);
        assert_eq!(d.read(0x102, 4), u32::from_le_bytes(*b"subi") as u64);
    }

    #[test]
    fn refuses_drivers_without_version_1() {
        let mut d = dev();
        d.write(0x70, 4, 3);
        d.write(0x70, 4, 11);
        assert_eq!(d.read(0x70, 4) & 8, 0);
    }

    #[test]
    fn serves_a_request_split_across_descriptors() {
        let mut d = dev();
        let mut ram = vec![0u8; 0x10000];
        setup(&mut d);
        let req = tversion();
        // request in two readable descriptors, reply into two writable ones (chained)
        put(&mut ram, REQ, &req);
        desc(&mut ram, 0, REQ, 5, DESC_NEXT, 1);
        desc(&mut ram, 1, REQ + 5, req.len() as u32 - 5, DESC_NEXT, 2);
        desc(&mut ram, 2, RESP, 10, DESC_NEXT | DESC_WRITE, 3);
        desc(&mut ram, 3, RESP + 0x100, 100, DESC_WRITE, 0);
        put(&mut ram, AVAIL + 4, &0u16.to_le_bytes());
        put(&mut ram, AVAIL + 2, &1u16.to_le_bytes());
        d.write(0x50, 4, 0);
        assert!(!d.irq(), "nothing happens until the machine services the device");
        d.service(&mut ram, BASE, 0);
        assert!(d.irq());
        assert_eq!(d.read(0x60, 4), 1);
        let used_idx = u16::from_le_bytes(ram[(USED - BASE) as usize + 2..][..2].try_into().unwrap());
        assert_eq!(used_idx, 1);
        let (id, len) = (u32::from_le_bytes(ram[(USED - BASE) as usize + 4..][..4].try_into().unwrap()), u32::from_le_bytes(ram[(USED - BASE) as usize + 8..][..4].try_into().unwrap()));
        assert_eq!((id, len), (0, 7 + 4 + 2 + 8));
        let r = &ram[(RESP - BASE) as usize..];
        assert_eq!(r[4], 101, "Rversion");
        assert_eq!(&r[..10][7..], &[0, 0, 1], "first part: header + start of msize");
        assert_eq!(&ram[(RESP + 0x100 - BASE) as usize..][..9], &[0, 8, 0, b'9', b'P', b'2', b'0', b'0', b'0'][..], "rest in the second descriptor");
        d.write(0x64, 4, 1);
        assert!(!d.irq(), "ack clears the interrupt");
    }

    #[test]
    fn malformed_rings_flag_needs_reset_instead_of_panicking() {
        let mut d = dev();
        let mut ram = vec![0u8; 0x10000];
        setup(&mut d);
        desc(&mut ram, 0, 0xdead_0000_0000, 16, 0, 0); // address outside RAM
        put(&mut ram, AVAIL + 2, &1u16.to_le_bytes());
        d.write(0x50, 4, 0);
        d.service(&mut ram, BASE, 0);
        assert_eq!(d.read(0x70, 4) & ST_NEEDS_RESET_64, ST_NEEDS_RESET_64);
        // descriptor loop
        let mut d = dev();
        setup(&mut d);
        desc(&mut ram, 0, REQ, 16, DESC_NEXT, 0);
        d.write(0x50, 4, 0);
        d.service(&mut ram, BASE, 0);
        assert_eq!(d.read(0x70, 4) & ST_NEEDS_RESET_64, ST_NEEDS_RESET_64);
    }

    fn p9(ty: u8, tag: u16, body: &[u8]) -> Vec<u8> {
        let mut m = ((7 + body.len()) as u32).to_le_bytes().to_vec();
        m.push(ty);
        m.extend(tag.to_le_bytes());
        m.extend(body);
        m
    }

    fn le32(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn lstr(s: &str) -> Vec<u8> {
        let mut v = (s.len() as u16).to_le_bytes().to_vec();
        v.extend(s.as_bytes());
        v
    }

    /// Post one request in ring slot `n` (descriptor pair 2n, 2n+1) and kick.
    fn post(d: &mut Virtio9p, ram: &mut [u8], n: u16, req: &[u8]) {
        let (rq, rs) = (REQ + 0x400 * n as u64, RESP + 0x400 * n as u64);
        put(ram, rq, req);
        desc(ram, 2 * n as u64, rq, req.len() as u32, DESC_NEXT, 2 * n + 1);
        desc(ram, 2 * n as u64 + 1, rs, 0x400, DESC_WRITE, 0);
        put(ram, AVAIL + 4 + 2 * (n as u64 % 8), &(2 * n).to_le_bytes());
        put(ram, AVAIL + 2, &(n + 1).to_le_bytes());
        d.write(0x50, 4, 0);
    }

    #[test]
    fn a_request_needing_missing_chunks_parks_and_retries_after_resume() {
        use subimago_vfs::tree::{file_entry, put_layer};
        let full = Rc::new(MemStore::default());
        let base = put_layer(&*full, vec![file_entry(&*full, "f", b"lazy contents", 0o644)], None);
        let lazy = Rc::new(MemStore::default());
        lazy.put(&full.get(&base).unwrap());
        lazy.set_lazy(true);
        let vfs = Vfs::mount(lazy.clone(), &base, &[], Default::default(), Default::default()).unwrap();
        let mut d = Virtio9p::new("t", P9Server::new(vfs));
        let mut ram = vec![0u8; 0x10000];
        setup(&mut d);

        let mut attach = le32(&[0, !0]);
        attach.extend(lstr("u"));
        attach.extend(lstr(""));
        attach.extend(le32(&[0]));
        let mut walk = le32(&[0, 1]);
        walk.extend(1u16.to_le_bytes());
        walk.extend(lstr("f"));
        let mut read = le32(&[1]);
        read.extend(0u64.to_le_bytes());
        read.extend(64u32.to_le_bytes());
        for (n, m) in [p9(104, 1, &attach), p9(110, 2, &walk), p9(12, 3, &le32(&[1, 0]))].iter().enumerate() {
            post(&mut d, &mut ram, n as u16, m);
            d.service(&mut ram, BASE, 0);
            assert!(!d.parked(), "metadata operations never park");
        }
        post(&mut d, &mut ram, 3, &p9(116, 4, &read));
        d.service(&mut ram, BASE, 0);
        assert!(d.parked());
        let used = |ram: &[u8]| u16::from_le_bytes(ram[(USED - BASE) as usize + 2..][..2].try_into().unwrap());
        assert_eq!(used(&ram), 3, "the read is still on the ring, not completed");
        // Kicks and polls while parked change nothing.
        d.write(0x50, 4, 0);
        d.service(&mut ram, BASE, 0);
        assert_eq!(used(&ram), 3);

        let wanted = d.server.take_wanted();
        assert_eq!(wanted.len(), 1);
        lazy.put(&full.get(&wanted[0]).unwrap());
        d.resume();
        assert!(!d.parked());
        d.service(&mut ram, BASE, 0);
        assert_eq!(used(&ram), 4);
        let r = &ram[(RESP + 0x400 * 3 - BASE) as usize..];
        assert_eq!(r[4], 117, "Rread");
        assert_eq!(&r[11..24], b"lazy contents");
    }
}
