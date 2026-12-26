//! Address translation: the stage 1 walk for 4 KiB granules, the software TLB and data accesses.
//!
//! A TLB entry holds a tag for reading and one for writing, and the difference between host and
//! guest address, so a hit costs one comparison and an add. Tags are the page's virtual address with
//! a context *epoch* in the low 12 bits: switching address spaces or invalidating everything only
//! picks another epoch. Only RAM gets entries; anything else takes the slow path every time.

use crate::bus::Bus;
use crate::cpu::{Cpu, Exc, Core, R};

pub(crate) const TLB: usize = 4096;
pub(crate) const JC: usize = 16384;

#[derive(Clone, Copy)]
#[repr(C)] // compiled code indexes these
pub(crate) struct Entry {
    pub r: u64,
    pub w: u64,
    /// host address - virtual address
    pub add: u64,
    pub x: u64,
}

/// Jump cache of compiled code: pc (xor the context's jump mix) to table slot.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Jc {
    pub tag: u64,
    pub slot: u32,
    pub pad: u32,
}

/// The same for decoded blocks.
#[derive(Clone, Copy)]
pub(crate) struct Bc {
    pub tag: u64,
    pub pa: u64,
    pub blk: u32,
}

#[derive(Clone, Copy)]
struct Space {
    asid: u16,
    epoch: u16,
    jepoch: u16,
}

const SPACES: usize = 32;

pub(crate) struct Tlb {
    pub e: Box<[Entry; TLB]>,
    pub jc: Box<[Jc; JC]>,
    pub bc: Box<[Bc; JC]>,
    next_epoch: u16,
    next_jepoch: u16,
    kernel: Space,
    spaces: [Space; SPACES],
    victim: usize,
    cur: usize,
    /// EL1 cached translations of the lower (per-process) half.
    el1_low: bool,
    /// Which 2 MiB regions had entries made from block mappings (hashed), and whether any 1 GiB one did.
    large: [u64; 8],
    huge: bool,
    /// Which pages code was entered in (hashed).
    exec: [u64; 16],
}

fn hash(n: u64, bits: u32) -> (usize, u64) {
    let h = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - bits);
    ((h >> 6) as usize, 1 << (h & 63))
}

impl Tlb {
    pub fn new() -> Box<Self> {
        let none = Space { asid: 0, epoch: 0, jepoch: 0 };
        Box::new(Self {
            e: vec![Entry { r: 0, w: 0, add: 0, x: 0 }; TLB].into_boxed_slice().try_into().ok().unwrap(),
            jc: vec![Jc { tag: u64::MAX, slot: 0, pad: 0 }; JC].into_boxed_slice().try_into().ok().unwrap(),
            bc: vec![Bc { tag: u64::MAX, pa: 0, blk: 0 }; JC].into_boxed_slice().try_into().ok().unwrap(),
            next_epoch: 1,
            next_jepoch: 1,
            kernel: none,
            spaces: [none; SPACES],
            victim: 0,
            cur: 0,
            el1_low: false,
            large: [0; 8],
            huge: false,
            exec: [0; 16],
        })
    }

    /// Epochs start at 1, so zeroed entries never match.
    fn epoch(&mut self) -> u16 {
        if self.next_epoch == 0xfff {
            self.reset_epochs();
        }
        self.next_epoch += 1;
        self.next_epoch - 1
    }

    fn jepoch(&mut self) -> u16 {
        if self.next_jepoch == 0x7fff {
            self.reset_jepochs();
        }
        self.next_jepoch += 1;
        self.next_jepoch - 1
    }

    fn reset_epochs(&mut self) {
        self.e.fill(Entry { r: 0, w: 0, add: 0, x: 0 });
        self.next_epoch = 1;
        self.large = [0; 8];
        self.huge = false;
        self.kernel.epoch = 0;
        self.spaces.iter_mut().for_each(|s| s.epoch = 0);
    }

    fn reset_jepochs(&mut self) {
        self.jc.fill(Jc { tag: u64::MAX, slot: 0, pad: 0 });
        self.bc.fill(Bc { tag: u64::MAX, pa: 0, blk: 0 });
        self.next_jepoch = 1;
        self.exec = [0; 16];
        self.kernel.jepoch = 0;
        self.spaces.iter_mut().for_each(|s| s.jepoch = 0);
    }

    pub fn note_exec(&mut self, pc: u64) {
        let (w, b) = hash(pc >> 12, 10);
        self.exec[w] |= b;
    }
}

impl Core {
    /// Make the epochs of the current EL and ASID the ones in force (epoch 0 means: needs a new one).
    pub(crate) fn select_context(&mut self) {
        let t = &mut self.tlb;
        for _ in 0..2 {
            // Handing out an epoch can reset them all: the second pass fills in what that cleared.
            if t.kernel.epoch == 0 {
                t.kernel.epoch = t.epoch();
            }
            if t.spaces[t.cur].epoch == 0 {
                t.spaces[t.cur].epoch = t.epoch();
            }
            if t.kernel.jepoch == 0 {
                t.kernel.jepoch = t.jepoch();
            }
            if t.spaces[t.cur].jepoch == 0 {
                t.spaces[t.cur].jepoch = t.jepoch();
            }
        }
        let (k, u) = (t.kernel, t.spaces[t.cur]);
        self.umix = u.epoch as u64;
        (self.mix, self.jmix) = if self.el == 0 { (u.epoch as u64, (u.jepoch as u64) << 48) } else { (k.epoch as u64, (k.jepoch as u64) << 48) };
    }

    /// The address space in use.
    pub(crate) fn asid(&self) -> u16 {
        ((if self.s.tcr >> 22 & 1 != 0 { self.s.ttbr1 } else { self.s.ttbr0 }) >> 48) as u16
    }

    /// The ASID may have changed: find or make its translation context.
    pub(crate) fn new_context(&mut self) {
        let asid = self.asid();
        let t = &mut self.tlb;
        if t.spaces[t.cur].asid != asid || t.spaces[t.cur].epoch == 0 {
            t.cur = match t.spaces.iter().position(|s| s.asid == asid && s.epoch != 0) {
                Some(i) => i,
                None => {
                    t.victim = (t.victim + 1) % SPACES;
                    t.spaces[t.victim] = Space { asid, epoch: 0, jepoch: 0 };
                    t.victim
                }
            };
        }
        if t.el1_low {
            t.el1_low = false;
            t.kernel.epoch = 0;
            t.kernel.jepoch = 0;
        }
        self.select_context();
    }

    /// Forget every translation.
    pub(crate) fn tlb_flush_all(&mut self) {
        let t = &mut self.tlb;
        t.kernel = Space { asid: 0, epoch: 0, jepoch: 0 };
        t.spaces.iter_mut().for_each(|s| (s.epoch, s.jepoch) = (0, 0));
        t.large = [0; 8];
        t.huge = false;
        self.select_context();
    }

    pub(crate) fn tlb_flush_asid(&mut self, asid: u16) {
        for s in self.tlb.spaces.iter_mut().filter(|s| s.asid == asid) {
            (s.epoch, s.jepoch) = (0, 0);
        }
        if self.tlb.el1_low {
            self.tlb.kernel.epoch = 0;
            self.tlb.kernel.jepoch = 0;
        }
        self.select_context();
    }

    /// Forget translations of the page at `va`, in any address space.
    pub(crate) fn tlb_flush_va(&mut self, va: u64) {
        let t = &mut self.tlb;
        if t.huge {
            return self.tlb_flush_all();
        }
        let mut drop_page = |page: u64| {
            let e = &mut t.e[(page >> 12) as usize & (TLB - 1)];
            if (e.r | e.w | e.x) & !0xfff == page || e.r & !0xfff == page {
                *e = Entry { r: 0, w: 0, add: 0, x: 0 };
            }
        };
        let page = va & !0xfff;
        drop_page(page);
        let (w, b) = hash(va >> 21, 9);
        if t.large[w] & b != 0 {
            let base = va & !0x1f_ffff;
            (0..512).for_each(|i| drop_page(base + (i << 12)));
        }
        let (w, b) = hash(va >> 12, 10);
        if t.exec[w] & b != 0 || t.large != [0; 8] && t.exec != [0; 16] && {
            let (w, b) = hash(va >> 21, 9);
            t.large[w] & b != 0
        } {
            self.jc_flush();
        }
    }

    /// Forget where code is, not what pages map to.
    pub(crate) fn jc_flush(&mut self) {
        let t = &mut self.tlb;
        t.kernel.jepoch = 0;
        t.spaces.iter_mut().for_each(|s| s.jepoch = 0);
        t.exec = [0; 16];
        self.select_context();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Acc {
    R,
    W,
    X,
}

impl<B: Bus> Cpu<B> {
    fn fault(&self, va: u64, a: Acc, dfsc: u64) -> Exc {
        let (ec, wnr) = match a {
            Acc::X => (0x21, 0),
            Acc::R => (0x25, 0),
            Acc::W => (0x25, 1 << 6),
        };
        Exc { esr: ec << 26 | 1 << 25 | wnr | dfsc, far: Some(va) }
    }

    /// Translate and, for RAM, cache the translation. `el0`: with EL0's permissions.
    #[inline(never)]
    pub(crate) fn translate(&mut self, va: u64, a: Acc, el0: bool) -> R<u64> {
        self.stats.tlb_misses += 1;
        let s = &self.h.s;
        if s.sctlr & 1 == 0 {
            self.fill(va, va, true, true, true, el0, 0);
            return Ok(va);
        }
        let tcr = s.tcr;
        let hi = va >> 55 & 1 != 0;
        let (tsz, tbi, epd, ttbr) = if hi { (tcr >> 16 & 63, tcr >> 38 & 1, tcr >> 23 & 1, s.ttbr1) } else { (tcr & 63, tcr >> 37 & 1, tcr >> 7 & 1, s.ttbr0) };
        let bits = 64 - tsz.clamp(16, 39) as u32;
        let top = if tbi != 0 { va << 8 } else { va };
        let want = if hi { u64::MAX } else { 0 };
        let used = if tbi != 0 { bits + 8 } else { bits };
        if epd != 0 || (top as i64 >> used) as u64 != if used >= 64 { 0 } else { (want as i64 >> used) as u64 } {
            return Err(self.fault(va, a, 4));
        }
        let mut level = 3 - (bits - 13) / 9;
        let mut table = ttbr & 0xffff_ffff_fffe;
        let (mut ap_table, mut xn_table) = (0u64, 0u64);
        let mut first = true;
        loop {
            let shift = 12 + 9 * (3 - level);
            let mask = if first { (1u64 << (bits - shift)) - 1 } else { 511 };
            first = false;
            let at = table + (va >> shift & mask) * 8;
            let d = self.bus.load(at, 8).map_err(|_| self.fault(va, a, 0x14 + level as u64))?;
            if d & 1 == 0 || (level == 3 && d & 2 == 0) || (level == 0 && d & 2 == 0) {
                return Err(self.fault(va, a, 4 + level as u64));
            }
            if level < 3 && d & 2 != 0 {
                ap_table |= d >> 61 & 3;
                xn_table |= d >> 59 & 3;
                table = d & 0xffff_ffff_f000;
                level += 1;
                continue;
            }
            let mut new = d;
            if d & 1 << 10 == 0 {
                if tcr >> 39 & 1 == 0 {
                    return Err(self.fault(va, a, 8 + level as u64));
                }
                new |= 1 << 10;
            }
            let el0_ok = d & 1 << 6 != 0 && ap_table & 1 == 0;
            let mut ro = d & 1 << 7 != 0 || ap_table & 2 != 0;
            // Hardware dirty state: a writable page (DBM) that is still clean.
            let clean = d & 1 << 7 != 0 && d >> 51 & 1 != 0 && ap_table & 2 == 0 && tcr >> 39 & 3 == 3;
            if clean && a == Acc::W && (!el0 || el0_ok) {
                new &= !(1 << 7);
                ro = false;
            }
            let uxn = d >> 54 & 1 != 0 || xn_table & 2 != 0;
            let pxn = d >> 53 & 1 != 0 || xn_table & 1 != 0;
            let (r, w, x) = if el0 { (el0_ok, el0_ok && !ro, !uxn) } else { (true, !ro, !(pxn || (el0_ok && (!ro || clean)))) };
            if !match a {
                Acc::R => r,
                Acc::W => w,
                Acc::X => x,
            } {
                return Err(self.fault(va, a, 12 + level as u64));
            }
            if new != d && !self.update_pte(at, d, new) {
                return self.translate(va, a, el0); // another core changed it: look again
            }
            let mask = (1u64 << shift) - 1;
            let pa = (d & 0xffff_ffff_f000 & !mask) | (va & mask);
            self.fill(va, pa, r, w, x, el0, 3 - level);
            return Ok(pa);
        }
    }

    fn update_pte(&mut self, at: u64, old: u64, new: u64) -> bool {
        let o = at.wrapping_sub(self.ram_base);
        if o >= self.ram_len {
            return true;
        }
        let p = unsafe { self.ram_ptr.add(o as usize) } as *mut u64;
        if self.shared {
            use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
            unsafe { AtomicU64::from_ptr(p) }.compare_exchange(old, new, SeqCst, SeqCst).is_ok()
        } else {
            unsafe { p.write_unaligned(new) };
            true
        }
    }

    fn fill(&mut self, va: u64, pa: u64, r: bool, w: bool, x: bool, el0: bool, large: u32) {
        let page = pa.wrapping_sub(self.ram_base) & !0xfff;
        if page >= self.ram_len {
            return;
        }
        let mix = if el0 { self.h.umix } else { self.h.mix };
        let t = &mut self.h.tlb;
        if !el0 && va >> 55 & 1 == 0 {
            t.el1_low = true;
        }
        if large == 1 {
            let (w, b) = hash(va >> 21, 9);
            t.large[w] |= b;
        } else if large > 1 {
            t.huge |= self.h.s.sctlr & 1 != 0 && va >> 55 & 1 == 0;
            let (w, b) = hash(va >> 21, 9);
            t.large[w] |= b;
        }
        let vp = va & !0xfff;
        let tag = vp | mix;
        let host = (self.ram_ptr as usize as u64).wrapping_add(page);
        t.e[(va >> 12) as usize & (TLB - 1)] = Entry { r: if r { tag } else { 0 }, w: if w { tag } else { 0 }, add: host.wrapping_sub(vp), x: if x { tag } else { 0 } };
    }

    pub(crate) fn fetch_pa(&mut self, pc: u64) -> R<u64> {
        let e = &self.h.tlb.e[(pc >> 12) as usize & (TLB - 1)];
        if e.x == (pc & !0xfff) | self.h.mix {
            return Ok(e.add.wrapping_add(pc).wrapping_sub(self.ram_ptr as usize as u64).wrapping_add(self.ram_base));
        }
        self.translate(pc, Acc::X, self.h.el == 0)
    }

    /// Host pointer for an access that hits the TLB and stays within its page.
    #[inline(always)]
    fn hit(&self, va: u64, size: u64, write: bool, mix: u64) -> Option<*mut u8> {
        let e = unsafe { self.h.tlb.e.get_unchecked((va >> 12) as usize & (TLB - 1)) };
        let want = (va.wrapping_add(size - 1) & !0xfff) | mix;
        ((if write { e.w } else { e.r }) == want).then(|| e.add.wrapping_add(va) as usize as *mut u8)
    }

    #[inline(always)]
    pub(crate) fn rd<const N: usize>(&mut self, va: u64) -> R<u64> {
        if let Some(p) = self.hit(va, N as u64, false, self.h.mix) {
            return Ok(unsafe { load(p, N as u8) });
        }
        self.read_slow(va, N as u8, self.h.el == 0)
    }

    #[inline(always)]
    pub(crate) fn wr<const N: usize>(&mut self, va: u64, v: u64) -> R<()> {
        if let Some(p) = self.hit(va, N as u64, true, self.h.mix) {
            unsafe { store(p, N as u8, v) };
            return Ok(());
        }
        self.write_slow(va, N as u8, v, self.h.el == 0)
    }

    pub(crate) fn read(&mut self, va: u64, size: u8) -> R<u64> {
        match self.hit(va, size as u64, false, self.h.mix) {
            Some(p) => Ok(unsafe { load(p, size) }),
            None => self.read_slow(va, size, self.h.el == 0),
        }
    }

    pub(crate) fn write(&mut self, va: u64, size: u8, v: u64) -> R<()> {
        match self.hit(va, size as u64, true, self.h.mix) {
            Some(p) => {
                unsafe { store(p, size, v) };
                Ok(())
            }
            None => self.write_slow(va, size, v, self.h.el == 0),
        }
    }

    /// With EL0's permissions whatever the current level (LDTR, STTR).
    pub(crate) fn read_user(&mut self, va: u64, size: u8) -> R<u64> {
        match self.hit(va, size as u64, false, self.h.umix) {
            Some(p) => Ok(unsafe { load(p, size) }),
            None => self.read_slow(va, size, true),
        }
    }

    pub(crate) fn write_user(&mut self, va: u64, size: u8, v: u64) -> R<()> {
        match self.hit(va, size as u64, true, self.h.umix) {
            Some(p) => {
                unsafe { store(p, size, v) };
                Ok(())
            }
            None => self.write_slow(va, size, v, true),
        }
    }

    #[inline(never)]
    fn read_slow(&mut self, va: u64, size: u8, el0: bool) -> R<u64> {
        if (va & 0xfff) + size as u64 > 0x1000 {
            let mut v = 0;
            for i in 0..size as u64 {
                v |= self.read_slow(va.wrapping_add(i), 1, el0)? << (8 * i);
            }
            return Ok(v);
        }
        let pa = self.translate(va, Acc::R, el0)?;
        self.phys_read(pa, size).ok_or_else(|| self.fault(va, Acc::R, 0x10))
    }

    #[inline(never)]
    fn write_slow(&mut self, va: u64, size: u8, v: u64, el0: bool) -> R<()> {
        if (va & 0xfff) + size as u64 > 0x1000 {
            // Both pages must take the write before any of it happens.
            self.translate(va, Acc::W, el0)?;
            self.translate((va & !0xfff).wrapping_add(0x1000), Acc::W, el0)?;
            for i in 0..size as u64 {
                self.write_slow(va.wrapping_add(i), 1, v >> (8 * i) & 0xff, el0)?;
            }
            return Ok(());
        }
        let pa = self.translate(va, Acc::W, el0)?;
        let o = pa.wrapping_sub(self.ram_base);
        if o < self.ram_len {
            unsafe { store(self.ram_ptr.add(o as usize), size, v) };
            return Ok(());
        }
        // What this does to the interrupt line is seen in the next slice.
        self.bus.store(pa, size, v).map_err(|_| self.fault(va, Acc::W, 0x10))
    }

    pub(crate) fn phys_read(&mut self, pa: u64, size: u8) -> Option<u64> {
        let o = pa.wrapping_sub(self.ram_base);
        if o < self.ram_len {
            return Some(unsafe { load(self.ram_ptr.add(o as usize), size) });
        }
        self.bus.load(pa, size).ok()
    }

    /// Host pointer to `size` naturally aligned bytes of RAM for an atomic access, or the fault it takes.
    /// Exclusives and atomics on devices are external aborts.
    pub(crate) fn atomic_ptr(&mut self, va: u64, size: u8, write: bool) -> R<(*mut u8, u64)> {
        let a = if write { Acc::W } else { Acc::R };
        if va & (size as u64 - 1) != 0 {
            return Err(self.fault(va, a, 0x21));
        }
        let p = match self.hit(va, size as u64, write, self.h.mix) {
            Some(p) => p,
            None => {
                let pa = self.translate(va, a, self.h.el == 0)?;
                let o = pa.wrapping_sub(self.ram_base);
                if o >= self.ram_len {
                    return Err(self.fault(va, a, 0x35));
                }
                unsafe { self.ram_ptr.add(o as usize) }
            }
        };
        Ok((p, p as usize as u64 - self.ram_ptr as usize as u64))
    }

    /// Zero the 64 bytes around `va` (DC ZVA).
    pub(crate) fn zero_line(&mut self, va: u64) -> R<()> {
        let va = va & !63;
        if let Some(p) = self.hit(va, 64, true, self.h.mix) {
            unsafe { p.write_bytes(0, 64) };
            return Ok(());
        }
        (0..8).try_for_each(|i| self.wr::<8>(va + 8 * i, 0))
    }
}

/// # Safety
/// `p` must point at `size` readable bytes of guest RAM.
#[inline(always)]
pub(crate) unsafe fn load(p: *const u8, size: u8) -> u64 {
    match size {
        1 => p.read() as u64,
        2 => (p as *const u16).read_unaligned() as u64,
        4 => (p as *const u32).read_unaligned() as u64,
        _ => (p as *const u64).read_unaligned(),
    }
}

/// # Safety
/// `p` must point at `size` writable bytes of guest RAM.
#[inline(always)]
pub(crate) unsafe fn store(p: *mut u8, size: u8, v: u64) {
    match size {
        1 => p.write(v as u8),
        2 => (p as *mut u16).write_unaligned(v as u16),
        4 => (p as *mut u32).write_unaligned(v as u32),
        _ => (p as *mut u64).write_unaligned(v),
    }
}
