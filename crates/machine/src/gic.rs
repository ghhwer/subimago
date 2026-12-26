//! GICv3, as far as Linux uses it: a distributor, a redistributor per core and the system-register
//! interface. One security state, all interrupts in group 1, no LPIs.

use crate::soc::MAX_CORES;
use subimago_core::Gic as Reg;

/// Interrupt lines, SGIs and PPIs included.
pub const LINES: usize = 128;
const WORDS: usize = LINES / 32;
const SPURIOUS: u64 = 1023;

#[derive(Clone, Copy, Default)]
struct Bank {
    group: u32,
    enabled: u32,
    /// Latched: edges and software-set. (A level interrupt is pending while its line is up.)
    pending: u32,
    level: u32,
    active: u32,
    edge: u32,
    prio: [u8; 32],
}

impl Bank {
    fn ready(&self) -> u32 {
        (self.pending | (self.level & !self.edge)) & self.enabled & self.group & !self.active
    }
}

#[derive(Clone, Copy)]
struct Core {
    /// SGIs and PPIs.
    bank: Bank,
    pmr: u8,
    bpr: u8,
    ctlr: u32,
    enabled: bool,
    asleep: bool,
    /// Priorities of the interrupts being handled, innermost last: the first `depth`. Each is more urgent than the one before.
    running: [u8; 256],
    depth: usize,
}

impl Core {
    fn current(&self) -> Option<u8> {
        self.depth.checked_sub(1).map(|i| self.running[i])
    }
}

/// Plain data without pointers, so that processes can share it.
pub struct Gic {
    ctlr: u32,
    cores: [Core; MAX_CORES],
    n: usize,
    /// Shared interrupts; word 0 is unused (banked per core).
    spi: [Bank; WORDS],
    route: [u64; LINES],
}

impl Gic {
    pub fn new(cores: usize) -> Self {
        let core = Core { bank: Bank { edge: 0xffff, ..Bank::default() }, pmr: 0, bpr: 0, ctlr: 0, enabled: false, asleep: true, running: [0; 256], depth: 0 };
        Self { ctlr: 0, cores: [core; MAX_CORES], n: cores, spi: [Bank::default(); WORDS], route: [0; LINES] }
    }

    fn bank(&mut self, core: usize, word: usize) -> &mut Bank {
        if word == 0 { &mut self.cores[core].bank } else { &mut self.spi[word] }
    }

    /// The level of a shared line.
    pub fn set_spi(&mut self, irq: usize, level: bool) {
        self.set_line(0, irq, level);
    }

    pub fn set_ppi(&mut self, core: usize, irq: usize, level: bool) {
        self.set_line(core, irq, level);
    }

    fn set_line(&mut self, core: usize, irq: usize, level: bool) {
        let (b, m) = (self.bank(core, irq / 32), 1 << (irq % 32));
        if level && b.level & m == 0 && b.edge & m != 0 {
            b.pending |= m;
        }
        b.level = if level { b.level | m } else { b.level & !m };
    }

    /// The highest-priority interrupt `core` could take now.
    fn best(&self, core: usize) -> Option<(usize, u8)> {
        let c = &self.cores[core];
        if self.ctlr & 3 == 0 || !c.enabled {
            return None;
        }
        let limit = c.current().map_or(c.pmr, |r| c.pmr.min(r));
        let mut best = None;
        for w in 0..WORDS {
            let b = if w == 0 { &c.bank } else { &self.spi[w] };
            let mut m = b.ready();
            while m != 0 {
                let i = m.trailing_zeros() as usize;
                m &= m - 1;
                let irq = w * 32 + i;
                if w > 0 && self.target(irq) != core {
                    continue;
                }
                if b.prio[i] < best.map_or(limit, |(_, p)| p) {
                    best = Some((irq, b.prio[i]));
                }
            }
        }
        best
    }

    /// The core a shared interrupt goes to ("any core" is the first).
    fn target(&self, irq: usize) -> usize {
        let r = self.route[irq];
        if r >> 31 & 1 != 0 { 0 } else { (r & 0xff) as usize }
    }

    pub fn signalled(&self, core: usize) -> bool {
        self.best(core).is_some()
    }

    fn deactivate(&mut self, core: usize, irq: usize) {
        if irq < LINES {
            self.bank(core, irq / 32).active &= !(1 << (irq % 32));
        }
    }

    pub fn reg_read(&mut self, core: usize, reg: Reg) -> u64 {
        match reg {
            Reg::Iar => {
                let Some((irq, prio)) = self.best(core) else { return SPURIOUS };
                let b = self.bank(core, irq / 32);
                b.active |= 1 << (irq % 32);
                b.pending &= !(1 << (irq % 32));
                let c = &mut self.cores[core];
                c.running[c.depth] = prio;
                c.depth += 1;
                irq as u64
            }
            Reg::Hppir => self.best(core).map_or(SPURIOUS, |b| b.0 as u64),
            Reg::Pmr => self.cores[core].pmr as u64,
            Reg::Bpr => self.cores[core].bpr as u64,
            Reg::Ctlr => (self.cores[core].ctlr & 3) as u64 | 7 << 8,
            Reg::Igrpen => self.cores[core].enabled as u64,
            Reg::Rpr => self.cores[core].current().map_or(0xff, |p| p as u64),
            _ => 0,
        }
    }

    pub fn reg_write(&mut self, core: usize, reg: Reg, v: u64) {
        let c = &mut self.cores[core];
        match reg {
            Reg::Eoir => {
                let irq = (v & 0xff_ffff) as usize;
                if irq < LINES {
                    c.depth = c.depth.saturating_sub(1);
                    if c.ctlr & 2 == 0 {
                        self.deactivate(core, irq);
                    }
                }
            }
            Reg::Dir => self.deactivate(core, (v & 0xff_ffff) as usize),
            Reg::Pmr => c.pmr = v as u8,
            Reg::Bpr => c.bpr = v as u8 & 7,
            Reg::Ctlr => c.ctlr = v as u32 & 3,
            Reg::Igrpen => c.enabled = v & 1 != 0,
            Reg::Sgi => {
                let irq = v >> 24 & 15;
                let all = v >> 40 & 1 != 0;
                for (t, c) in self.cores[..self.n].iter_mut().enumerate() {
                    if if all { t != core } else { t < 16 && v >> t & 1 != 0 } {
                        c.bank.pending |= 1 << irq;
                    }
                }
            }
            _ => {}
        }
    }

    /// The registers the distributor and the redistributors' SGI frames have in common.
    fn bits_read(&mut self, core: usize, off: u64) -> u32 {
        let w = (off as usize & 0x7f) / 4;
        match off {
            0x080..=0x3ff => {
                if w >= WORDS {
                    return 0;
                }
                let b = self.bank(core, w);
                match off >> 7 {
                    1 => b.group,
                    2 | 3 => b.enabled,
                    4 | 5 => b.pending | (b.level & !b.edge),
                    _ => b.active,
                }
            }
            0x400..=0x7ff => {
                let n = off as usize & 0x3fc;
                if n >= LINES { 0 } else { u32::from_le_bytes(self.bank(core, n / 32).prio[n % 32..][..4].try_into().unwrap()) }
            }
            0xc00..=0xcff => {
                let n = (off as usize & 0xfc) * 4;
                if n >= LINES {
                    return 0;
                }
                let e = self.bank(core, n / 32).edge >> (n % 32);
                (0..16).fold(0, |v, i| v | (e >> i & 1) << (2 * i + 1))
            }
            _ => 0,
        }
    }

    fn bits_write(&mut self, core: usize, off: u64, v: u32) {
        let w = (off as usize & 0x7f) / 4;
        match off {
            0x080..=0x3ff if w < WORDS => {
                let b = self.bank(core, w);
                match off >> 7 {
                    1 => b.group = v,
                    2 => b.enabled |= v,
                    3 => b.enabled &= !v,
                    4 => b.pending |= v,
                    5 => b.pending &= !v,
                    6 => b.active |= v,
                    _ => b.active &= !v,
                }
            }
            0xc00..=0xcff => {
                let n = (off as usize & 0xfc) * 4;
                if n < LINES && n > 0 {
                    let e = (0..16).fold(0, |e, i| e | (v >> (2 * i + 1) & 1) << i);
                    let b = self.bank(core, n / 32);
                    b.edge = b.edge & !(0xffff << (n % 32)) | e << (n % 32);
                }
            }
            _ => {}
        }
    }

    fn prio_write(&mut self, core: usize, off: u64, size: u8, v: u64) {
        for k in 0..size as usize {
            let n = (off as usize & 0x3ff) + k;
            if n < LINES {
                self.bank(core, n / 32).prio[n % 32] = (v >> (8 * k)) as u8;
            }
        }
    }

    /// The distributor's page. Interrupts 0 to 31 are not here but in the redistributors.
    pub fn dist_read(&mut self, off: u64, size: u8) -> u64 {
        match off {
            0 => (self.ctlr | 1 << 6 | 1 << 4) as u64, // one security state, affinity routing
            4 => (WORDS as u64 - 1) | 9 << 19 | 1 << 25,
            8 => 0x43b,
            0xffe8 => 0x3b, // PIDR2: GICv3
            0x6100..=0x7fff => {
                let n = (off as usize - 0x6000) / 8;
                let r = if n < LINES { self.route[n] } else { 0 };
                if size == 8 { r } else { r >> (8 * (off & 4)) & 0xffff_ffff }
            }
            _ if banked(off) => 0,
            _ => part(self.bits_read(0, off & !3), off, size),
        }
    }

    pub fn dist_write(&mut self, off: u64, size: u8, v: u64) {
        match off {
            0 => self.ctlr = v as u32 & 3,
            0x6100..=0x7fff => {
                let n = (off as usize - 0x6000) / 8;
                if n < LINES {
                    let r = &mut self.route[n];
                    *r = match (size, off & 4) {
                        (8, _) => v,
                        (_, 0) => *r & !0xffff_ffff | v & 0xffff_ffff,
                        _ => *r & 0xffff_ffff | v << 32,
                    };
                }
            }
            _ if banked(off) => {}
            0x400..=0x7ff => self.prio_write(0, off, size, v),
            _ => self.bits_write(0, off, v as u32),
        }
    }

    /// The redistributors: two 64 KiB frames per core.
    pub fn redist_read(&mut self, off: u64, size: u8) -> u64 {
        let core = (off >> 17) as usize;
        if core >= self.n {
            return 0;
        }
        let off = off & 0x1_ffff;
        if off >= 0x1_0000 {
            let o = off - 0x1_0000;
            return if o & 0x7c == 0 || matches!(o, 0x400..=0x41f | 0xc00..=0xc07) { part(self.bits_read(core, o & !3), o, size) } else { 0 };
        }
        let typer = (core as u64) << 32 | (core as u64) << 8 | ((core + 1 == self.n) as u64) << 4;
        match off {
            4 => 0x43b,
            8 => if size == 8 { typer } else { typer & 0xffff_ffff },
            0xc => typer >> 32,
            0x14 => self.cores[core].asleep as u64 * 6,
            0xffe8 => 0x3b,
            _ => 0,
        }
    }

    pub fn redist_write(&mut self, off: u64, size: u8, v: u64) {
        let core = (off >> 17) as usize;
        if core >= self.n {
            return;
        }
        let off = off & 0x1_ffff;
        if off >= 0x1_0000 {
            let o = off - 0x1_0000;
            match o {
                0x400..=0x41f => self.prio_write(core, o, size, v),
                _ if o & 0x7c == 0 || o == 0xc04 => self.bits_write(core, o, v as u32),
                _ => {}
            }
        } else if off == 0x14 {
            self.cores[core].asleep = v & 2 != 0;
        }
    }
}

/// Whether a distributor offset is about interrupts 0 to 31.
fn banked(off: u64) -> bool {
    match off {
        0x080..=0x3ff => off & 0x7c == 0,
        0x400..=0x7ff => off < 0x420,
        0xc00..=0xcff => off < 0xc08,
        _ => false,
    }
}

fn part(word: u32, off: u64, size: u8) -> u64 {
    let v = (word >> (8 * (off & 3))) as u64;
    if size >= 4 { v } else { v & ((1 << (8 * size)) - 1) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gic() -> Gic {
        let mut g = Gic::new(2);
        g.dist_write(0, 4, 3);
        for c in 0..2 {
            let sgi = (c << 17) + 0x1_0000;
            g.redist_write(sgi + 0x80, 4, 0xffff_ffff);
            g.redist_write(sgi + 0x100, 4, 0xffff_ffff);
            (0..32).for_each(|i| g.redist_write(sgi + 0x400 + i, 1, 0xa0));
            g.reg_write(c as usize, Reg::Pmr, 0xf0);
            g.reg_write(c as usize, Reg::Igrpen, 1);
        }
        g
    }

    #[test]
    fn a_level_interrupt_is_pending_while_its_line_is_up() {
        let mut g = gic();
        g.set_ppi(1, 27, true);
        assert!(!g.signalled(0) && g.signalled(1));
        assert_eq!(g.reg_read(1, Reg::Iar), 27);
        assert!(!g.signalled(1), "active");
        assert_eq!(g.reg_read(1, Reg::Iar), SPURIOUS);
        g.reg_write(1, Reg::Eoir, 27);
        assert!(g.signalled(1), "the line is still up");
        g.set_ppi(1, 27, false);
        assert!(!g.signalled(1));
    }

    #[test]
    fn software_interrupts_reach_the_cores_they_name() {
        let mut g = gic();
        g.reg_write(0, Reg::Sgi, 3 << 24 | 0b10);
        assert!(!g.signalled(0) && g.signalled(1));
        assert_eq!(g.reg_read(1, Reg::Iar), 3);
        g.reg_write(1, Reg::Eoir, 3);
        assert!(!g.signalled(1), "acknowledging took it");
        g.reg_write(1, Reg::Sgi, 1 << 40 | 5 << 24);
        assert!(g.signalled(0) && !g.signalled(1), "everybody else");
    }

    #[test]
    fn shared_interrupts_follow_their_route_and_priority() {
        let mut g = gic();
        for irq in [40u64, 41] {
            g.dist_write(0x84, 4, 0xffff_ffff);
            g.dist_write(0x104, 4, 1 << (irq - 32));
            g.dist_write(0x400 + irq, 1, if irq == 41 { 0x80 } else { 0xa0 });
            g.dist_write(0x6000 + 8 * irq, 8, 1);
            g.set_spi(irq as usize, true);
        }
        assert!(!g.signalled(0));
        assert_eq!(g.reg_read(1, Reg::Iar), 41, "lower number is more urgent");
        assert!(!g.signalled(1), "0xa0 does not preempt 0x80");
        g.reg_write(1, Reg::Eoir, 41);
        g.set_spi(41, false);
        assert_eq!(g.reg_read(1, Reg::Iar), 40);
    }
}
