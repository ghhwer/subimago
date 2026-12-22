//! CSR file and privileged-architecture plumbing (traps, xRET, interrupts).

use crate::bus::Bus;
use crate::cpu::{Cpu, Prv};

// mstatus bits
pub const SIE: u64 = 1 << 1;
pub const MIE: u64 = 1 << 3;
pub const SPIE: u64 = 1 << 5;
pub const MPIE: u64 = 1 << 7;
pub const SPP: u64 = 1 << 8;
pub const MPP_SHIFT: u32 = 11;
pub const MPP: u64 = 3 << MPP_SHIFT;
pub const MPRV: u64 = 1 << 17;
pub const SUM: u64 = 1 << 18;
pub const MXR: u64 = 1 << 19;
pub const TVM: u64 = 1 << 20;
pub const TW: u64 = 1 << 21;
pub const TSR: u64 = 1 << 22;

const FS: u64 = 3 << 13;
const SD: u64 = 1 << 63;
const MSTATUS_WRITABLE: u64 = FS | SIE | MIE | SPIE | MPIE | SPP | MPP | MPRV | SUM | MXR | TVM | TW | TSR;
const SSTATUS_MASK: u64 = FS | SIE | SPIE | SPP | SUM | MXR;
const UXL_SXL: u64 = (2 << 32) | (2 << 34); // both fixed at RV64

// interrupt bits (same positions in mip/mie/mideleg)
pub const SSIP: u64 = 1 << 1;
pub const MSIP: u64 = 1 << 3;
pub const STIP: u64 = 1 << 5;
pub const MTIP: u64 = 1 << 7;
pub const SEIP: u64 = 1 << 9;
pub const MEIP: u64 = 1 << 11;
const S_INTS: u64 = SSIP | STIP | SEIP;
const ALL_INTS: u64 = S_INTS | MSIP | MTIP | MEIP;
const MEDELEG_MASK: u64 = 0xb3ff; // not ecall-from-M (11); no reserved causes

pub const MISA: u64 = (2 << 62) // MXL=64
    | 1 << 0   // A
    | 1 << 2   // C
    | 1 << 3   // D
    | 1 << 5   // F
    | 1 << 8   // I
    | 1 << 12  // M
    | 1 << 18  // S
    | 1 << 20; // U

#[derive(Default, Debug, Clone)]
pub struct Csr {
    pub mstatus: u64,
    pub medeleg: u64,
    pub mideleg: u64,
    pub mie: u64,
    /// Pending interrupts. Devices set MSIP/MTIP/MEIP (and SEIP) here.
    pub mip: u64,
    pub mtvec: u64,
    pub mscratch: u64,
    pub mepc: u64,
    pub mcause: u64,
    pub mtval: u64,
    pub mcounteren: u64,
    pub stvec: u64,
    pub sscratch: u64,
    pub sepc: u64,
    pub scause: u64,
    pub stval: u64,
    pub scounteren: u64,
    pub satp: u64,
    /// Retired instructions (also served as mcycle).
    pub instret: u64,
    /// Value of the `time` CSR; the host (CLINT) keeps it current.
    pub time: u64,
    /// PMP registers are stored but not enforced.
    /// fflags (bits 4:0) and frm (bits 7:5).
    pub fcsr: u64,
    pub pmpcfg: [u64; 2],
    pub pmpaddr: [u64; 16],
    /// What `mhartid` reads.
    pub hartid: u64,
}

impl<B: Bus> Cpu<B> {
    /// Returns `None` when the access must raise illegal-instruction.
    pub(crate) fn csr_read(&mut self, addr: u16, write: bool) -> Option<u64> {
        let min = (addr >> 8) & 3;
        if min == 2 || (self.prv as u16) < min || (write && (addr >> 10) & 3 == 3) {
            return None;
        }
        let c = &self.csr;
        Some(match addr {
            0x001..=0x003 if c.mstatus & FS == 0 => return None,
            0x001 => c.fcsr & 0x1f,
            0x002 => (c.fcsr >> 5) & 7,
            0x003 => c.fcsr & 0xff,
            0x100 => Self::with_sd((c.mstatus & SSTATUS_MASK) | (2 << 32)),
            0x104 => c.mie & c.mideleg,
            0x105 => c.stvec,
            0x106 => c.scounteren,
            0x140 => c.sscratch,
            0x141 => c.sepc,
            0x142 => c.scause,
            0x143 => c.stval,
            0x144 => c.mip & c.mideleg & S_INTS,
            0x180 => {
                if self.prv == Prv::S && c.mstatus & TVM != 0 {
                    return None;
                }
                c.satp
            }
            0x300 => Self::with_sd(c.mstatus | UXL_SXL),
            0x301 => MISA,
            0x302 => c.medeleg,
            0x303 => c.mideleg,
            0x304 => c.mie,
            0x305 => c.mtvec,
            0x306 => c.mcounteren,
            0x340 => c.mscratch,
            0x341 => c.mepc,
            0x342 => c.mcause,
            0x343 => c.mtval,
            0x344 => c.mip,
            0x3a0 => c.pmpcfg[0],
            0x3a2 => c.pmpcfg[1],
            0x3b0..=0x3bf => c.pmpaddr[(addr - 0x3b0) as usize],
            0xb00 | 0xb02 => c.instret,
            0xc00..=0xc02 => {
                let bit = 1u64 << (addr - 0xc00);
                if self.prv != Prv::M && c.mcounteren & bit == 0 {
                    return None;
                }
                if self.prv == Prv::U && c.scounteren & bit == 0 {
                    return None;
                }
                if addr == 0xc01 { c.time } else { c.instret }
            }
            0xf11..=0xf13 => 0, // vendor/arch/imp ids
            0xf14 => c.hartid,
            0x320 | 0xb03..=0xb1f | 0xc03..=0xc1f | 0x323..=0x33f => 0, // hpm counters: hardwired zero
            _ => return None,
        })
    }

    fn with_sd(st: u64) -> u64 {
        if st & FS == FS { st | SD } else { st }
    }

    pub(crate) fn csr_write(&mut self, addr: u16, v: u64) {
        let c = &mut self.csr;
        match addr {
            0x001 => { c.fcsr = (c.fcsr & !0x1f) | (v & 0x1f); c.mstatus |= FS; }
            0x002 => { c.fcsr = (c.fcsr & !0xe0) | ((v & 7) << 5); c.mstatus |= FS; }
            0x003 => { c.fcsr = v & 0xff; c.mstatus |= FS; }
            0x100 => c.mstatus = (c.mstatus & !SSTATUS_MASK) | (v & SSTATUS_MASK),
            0x104 => c.mie = (c.mie & !c.mideleg) | (v & c.mideleg & S_INTS),
            0x105 => c.stvec = v & !2,
            0x106 => c.scounteren = v & 7,
            0x140 => c.sscratch = v,
            0x141 => c.sepc = v & !1,
            0x142 => c.scause = v,
            0x143 => c.stval = v,
            0x144 => {
                let m = c.mideleg & SSIP;
                c.mip = (c.mip & !m) | (v & m);
            }
            0x180 => {
                if matches!(v >> 60, 0 | 8) {
                    c.satp = v;
                    self.tlb.flush();
                }
            }
            0x300 => {
                let mut n = (c.mstatus & !MSTATUS_WRITABLE) | (v & MSTATUS_WRITABLE);
                if (n & MPP) >> MPP_SHIFT == 2 {
                    n = (n & !MPP) | (c.mstatus & MPP); // reserved: keep old
                }
                c.mstatus = n;
            }
            0x301 => {}
            0x302 => c.medeleg = v & MEDELEG_MASK,
            0x303 => c.mideleg = v & S_INTS,
            0x304 => c.mie = v & ALL_INTS,
            0x305 => c.mtvec = v & !2,
            0x306 => c.mcounteren = v & 7,
            0x340 => c.mscratch = v,
            0x341 => c.mepc = v & !1,
            0x342 => c.mcause = v,
            0x343 => c.mtval = v,
            0x344 => c.mip = (c.mip & !S_INTS) | (v & S_INTS),
            0x3a0 => c.pmpcfg[0] = v,
            0x3a2 => c.pmpcfg[1] = v,
            0x3b0..=0x3bf => c.pmpaddr[(addr - 0x3b0) as usize] = v,
            0xb00 | 0xb02 => {
                c.instret = v;
                self.instret_written = true;
            }
            _ => {}
        }
    }

    fn tvec_target(tvec: u64, cause: u64, interrupt: bool) -> u64 {
        let base = tvec & !3;
        if tvec & 1 == 1 && interrupt { base + 4 * cause } else { base }
    }

    /// Deliver a synchronous exception or an interrupt. `pc` must still be the
    /// address of the faulting (or next, for interrupts) instruction.
    pub(crate) fn take_trap(&mut self, cause: u64, tval: u64, interrupt: bool) {
        if interrupt {
            self.stats.interrupts += 1;
        } else {
            self.stats.exceptions += 1;
        }
        let full = if interrupt { cause | 1 << 63 } else { cause };
        let deleg = if interrupt { self.csr.mideleg } else { self.csr.medeleg };
        self.reservation = None;
        let st = self.csr.mstatus;
        if self.prv != Prv::M && (deleg >> cause) & 1 == 1 {
            self.csr.sepc = self.pc;
            self.csr.scause = full;
            self.csr.stval = tval;
            let sie = (st & SIE) << 4; // SIE -> SPIE position
            let spp = if self.prv == Prv::S { SPP } else { 0 };
            self.csr.mstatus = (st & !(SIE | SPIE | SPP)) | sie | spp;
            self.prv = Prv::S;
            self.pc = Self::tvec_target(self.csr.stvec, cause, interrupt);
        } else {
            self.csr.mepc = self.pc;
            self.csr.mcause = full;
            self.csr.mtval = tval;
            let mpie = (st & MIE) << 4;
            let mpp = (self.prv as u64) << MPP_SHIFT;
            self.csr.mstatus = (st & !(MIE | MPIE | MPP)) | mpie | mpp;
            self.prv = Prv::M;
            self.pc = Self::tvec_target(self.csr.mtvec, cause, interrupt);
        }
    }

    pub(crate) fn do_mret(&mut self) {
        let st = self.csr.mstatus;
        let new = match (st & MPP) >> MPP_SHIFT {
            3 => Prv::M,
            1 => Prv::S,
            _ => Prv::U,
        };
        let mut n = (st & !(MIE | MPIE | MPP)) | ((st & MPIE) >> 4) | MPIE;
        if new != Prv::M {
            n &= !MPRV;
        }
        self.csr.mstatus = n;
        self.prv = new;
        self.pc = self.csr.mepc;
    }

    pub(crate) fn do_sret(&mut self) {
        let st = self.csr.mstatus;
        let new = if st & SPP != 0 { Prv::S } else { Prv::U };
        self.csr.mstatus = ((st & !(SIE | SPIE | SPP | MPRV)) | ((st & SPIE) >> 4) | SPIE) & !MPRV;
        self.prv = new;
        self.pc = self.csr.sepc;
    }

    /// Highest-priority interrupt that is pending, enabled and not masked at the
    /// current privilege level.
    pub(crate) fn pending_interrupt(&self) -> Option<u64> {
        let c = &self.csr;
        let pend = c.mip & c.mie;
        if pend == 0 {
            return None;
        }
        let m_on = self.prv < Prv::M || c.mstatus & MIE != 0;
        let s_on = self.prv < Prv::S || (self.prv == Prv::S && c.mstatus & SIE != 0);
        let take = (if m_on { pend & !c.mideleg } else { 0 }) | (if s_on { pend & c.mideleg } else { 0 });
        // Machine external, software, timer; then supervisor external, software, timer.
        [11u64, 3, 7, 9, 1, 5].into_iter().find(|b| (take >> b) & 1 == 1)
    }
}
