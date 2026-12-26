//! System registers and system instructions.

use crate::bus::{Bus, Gic};
use crate::cpu::{Cpu, Exc, Core, R};
use crate::mem::Acc;
use crate::op::{Op, K};

/// System registers with storage. `sp_el0`, `tpidr_el0` and `tpidr_el1` are read by compiled code.
#[derive(Clone, Default)]
#[repr(C)]
pub(crate) struct Sregs {
    pub sp_el0: u64,
    pub sp_el1: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub tpidr_el1: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    pub mpidr: u64,
    pub sctlr: u64,
    pub ttbr0: u64,
    pub ttbr1: u64,
    pub tcr: u64,
    pub mair: u64,
    pub amair: u64,
    pub vbar: u64,
    pub esr: u64,
    pub far: u64,
    pub elr: u64,
    pub spsr: u64,
    pub cpacr: u64,
    pub contextidr: u64,
    pub par: u64,
    pub afsr0: u64,
    pub afsr1: u64,
    pub cntkctl: u64,
    pub cntv_ctl: u64,
    pub cntv_cval: u64,
    pub cntvoff: u64,
    pub cntp_ctl: u64,
    pub cntp_cval: u64,
    pub mdscr: u64,
    pub csselr: u64,
}

impl Sregs {
    pub fn new(core: usize) -> Self {
        Self { mpidr: 1 << 31 | core as u64, sctlr: 0x30d0_0800, ..Default::default() }
    }
}

const fn r(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    op0 << 14 | op1 << 11 | crn << 7 | crm << 3 | op2
}

pub(crate) const NZCV: u32 = r(3, 3, 4, 2, 0);
pub(crate) const DAIF: u32 = r(3, 3, 4, 2, 1);
pub(crate) const FPCR: u32 = r(3, 3, 4, 4, 0);
pub(crate) const FPSR: u32 = r(3, 3, 4, 4, 1);
pub(crate) const TPIDR_EL0: u32 = r(3, 3, 13, 0, 2);
pub(crate) const TPIDRRO_EL0: u32 = r(3, 3, 13, 0, 3);
pub(crate) const TPIDR_EL1: u32 = r(3, 0, 13, 0, 4);
pub(crate) const SP_EL0: u32 = r(3, 0, 4, 1, 0);
pub(crate) const DC_ZVA: u32 = r(1, 3, 7, 4, 1);
const CTR_EL0: u32 = r(3, 3, 0, 0, 1);
const DCZID_EL0: u32 = r(3, 3, 0, 0, 7);
const CNTFRQ_EL0: u32 = r(3, 3, 14, 0, 0);
const CNTPCT_EL0: u32 = r(3, 3, 14, 0, 1);
const CNTVCT_EL0: u32 = r(3, 3, 14, 0, 2);
const CNTP_TVAL: u32 = r(3, 3, 14, 2, 0);
const CNTP_CTL: u32 = r(3, 3, 14, 2, 1);
const CNTP_CVAL: u32 = r(3, 3, 14, 2, 2);
const CNTV_TVAL: u32 = r(3, 3, 14, 3, 0);
const CNTV_CTL: u32 = r(3, 3, 14, 3, 1);
const CNTV_CVAL: u32 = r(3, 3, 14, 3, 2);
const IC_IVAU: u32 = r(1, 3, 7, 5, 1);
const IC_IALLU: u32 = r(1, 0, 7, 5, 0);
const IC_IALLUIS: u32 = r(1, 0, 7, 1, 0);

/// Ticks of the generic timer per second.
pub const TIMER_HZ: u64 = 10_000_000;

/// The register field of a system instruction.
pub(crate) fn key(inst: u32) -> u32 {
    inst >> 5 & 0xffff
}

/// Requests cores send each other; see [`Core::remote`].
mod req {
    pub const TLB_ALL: u64 = 0;
    pub const TLB_VA: u64 = 1;
    pub const TLB_ASID: u64 = 2;
    pub const CODE_PAGE: u64 = 3;
    pub const CODE_ALL: u64 = 4;
}

/// Requests to [`Cpu::remote`] that cover any other.
pub fn everything_changed() -> [[u64; 2]; 2] {
    [[req::TLB_ALL, 0], [req::CODE_ALL, 0]]
}

impl Core {
    /// Carry out another core's broadcast on this core's private state.
    pub fn remote(&mut self, op: [u64; 2]) {
        match op[0] {
            req::TLB_ALL => self.tlb_flush_all(),
            req::TLB_VA => self.tlb_flush_va(op[1]),
            req::TLB_ASID => self.tlb_flush_asid(op[1] as u16),
            _ => self.jc_flush(),
        }
    }
}

impl<B: Bus> Cpu<B> {
    /// Carry out a broadcast from a core that does not share this one's decoded blocks.
    pub fn remote(&mut self, op: [u64; 2]) {
        match op[0] {
            req::CODE_PAGE => self.code_changed(Some(op[1])),
            req::CODE_ALL => self.code_changed(None),
            _ => self.h.remote(op),
        }
    }

    /// Instructions in this page (or anywhere) may have changed: blocks from it are checked against memory
    /// before they are used again.
    fn code_changed(&mut self, pa: Option<u64>) {
        let bump = |g: &mut u32| if *g != 0 { *g = g.wrapping_add(1).max(1) };
        match pa {
            Some(pa) => match self.page_gen.get_mut((pa.wrapping_sub(self.ram_base) >> 12) as usize) {
                Some(g) if *g != 0 => bump(g),
                _ => return,
            },
            None => self.page_gen.iter_mut().for_each(bump),
        }
        self.stats.flushes += 1;
        self.h.jc_flush();
    }

    fn el1(&self) -> R<()> {
        if self.h.el == 0 { Err(Exc::undefined()) } else { Ok(()) }
    }

    /// Run a system instruction at `h.pc` (with `h.left` counting up to it), leaving the pc after it.
    #[inline(never)]
    pub(crate) fn exec_sys(&mut self, o: &Op) -> R<()> {
        let i = o.inst;
        if i == 0xd69f_03e0 {
            self.el1()?;
            self.eret();
            return Ok(());
        }
        if i >> 24 == 0xd4 {
            let imm = (i >> 5 & 0xffff) as u64;
            match i & 31 {
                1 => {
                    self.h.pc += 4;
                    // From EL0 or EL1 alike: EC 0x15.
                    self.take_sync(Exc::new(0x15, imm));
                }
                2 => {
                    self.el1()?;
                    self.host_call = true;
                    self.h.pc += 4;
                }
                _ => return Err(Exc::new(0x3c, imm)),
            }
            return Ok(());
        }
        let (l, op0, op1, crn, crm, op2) = (i >> 21 & 1, i >> 19 & 3, i >> 16 & 7, i >> 12 & 15, i >> 8 & 15, i >> 5 & 7);
        if op0 == 0 && l == 0 {
            match (op1, crn) {
                (3, 2) => {
                    if op2 == 3 {
                        self.update_timer();
                        if !self.h.irq {
                            self.h.wfi = true;
                        }
                    }
                }
                (3, 3) => {
                    if op2 == 4 {
                        self.sync();
                    }
                }
                (0, 4) if op2 == 5 => {
                    self.el1()?;
                    self.set_el(1, crm & 1 != 0);
                }
                (3, 4) if op2 == 6 || op2 == 7 => {
                    if self.h.el == 0 && self.h.s.sctlr & 1 << 9 == 0 {
                        return Err(Exc::undefined());
                    }
                    let m = (crm as u64) << 6;
                    self.h.daif = if op2 == 6 { self.h.daif | m } else { self.h.daif & !m };
                }
                _ => return Err(Exc::undefined()),
            }
            self.h.pc += 4;
            return Ok(());
        }
        let k = key(i);
        if l != 0 {
            self.h.x[o.rd as usize] = self.mrs(k)?;
        } else {
            let v = self.h.x[o.rn as usize];
            if op0 == 1 { self.sys_op(k, v)? } else { self.msr(k, v)? }
        }
        self.h.pc += 4;
        Ok(())
    }

    fn sync(&mut self) {
        while let Some(ops) = self.bus.sync(self.h.core) {
            ops.into_iter().for_each(|op| self.remote(op));
        }
    }

    pub(crate) fn mrs(&mut self, k: u32) -> R<u64> {
        let s = &self.h.s;
        // What EL0 can read.
        match k {
            NZCV => return Ok(self.h.nzcv()),
            FPCR => return Ok(s.fpcr),
            FPSR => return Ok(s.fpsr),
            TPIDR_EL0 => return Ok(s.tpidr_el0),
            TPIDRRO_EL0 => return Ok(s.tpidrro_el0),
            // 64-byte D lines, 4 KiB I lines (one IC IVAU covers a page); IDC: no D cleaning needed.
            CTR_EL0 => return Ok(1 << 31 | 1 << 28 | 4 << 24 | 4 << 20 | 4 << 16 | 3 << 14 | 10),
            DCZID_EL0 => return Ok(4),
            CNTFRQ_EL0 => return Ok(TIMER_HZ),
            CNTVCT_EL0 | CNTPCT_EL0 => return Ok(self.now()),
            _ => {}
        }
        self.el1()?;
        Ok(match k {
            DAIF => self.h.daif,
            SP_EL0 => if self.h.spsel { s.sp_el0 } else { self.h.x[31] },
            TPIDR_EL1 => s.tpidr_el1,
            CNTV_CTL => s.cntv_ctl | if s.cntv_ctl & 1 != 0 && self.now() >= s.cntv_cval { 4 } else { 0 },
            CNTV_CVAL => s.cntv_cval,
            CNTV_TVAL => s.cntv_cval.wrapping_sub(self.now()) as u32 as i32 as i64 as u64,
            CNTP_CTL => s.cntp_ctl | if s.cntp_ctl & 1 != 0 && self.now() >= s.cntp_cval { 4 } else { 0 },
            CNTP_CVAL => s.cntp_cval,
            CNTP_TVAL => s.cntp_cval.wrapping_sub(self.now()) as u32 as i32 as i64 as u64,
            _ => match (k >> 14, k >> 11 & 7, k >> 7 & 15, k >> 3 & 15, k & 7) {
                (2, ..) => if k == r(2, 0, 0, 2, 2) { s.mdscr } else { 0 }, // debug registers: none to speak of
                (3, 0, 0, 0, 0) => 0x000f_0510,                             // MIDR: no particular make
                (3, 0, 0, 0, 5) => s.mpidr,
                (3, 0, 0, 4, 0) => 0x1100_0000_0100_0011, // PFR0: AArch64 only, FP, SIMD, GICv3, CSV2, CSV3
                (3, 0, 0, 5, 0) => 6,                     // DFR0
                (3, 0, 0, 6, 0) => 0x0021_1120,           // ISAR0: LSE, CRC32, SHA-256, SHA-1, AES with PMULL
                (3, 0, 0, 6, 1) => 1 << 20 | 1 << 12,     // ISAR1: LDAPR, FJCVTZS
                (3, 0, 0, 7, 0) => 0x0f00_0022,           // MMFR0: 40-bit physical, 16-bit ASIDs, 4 KiB pages only
                (3, 0, 0, 7, 1) => 2,                     // MMFR1: hardware access flag and dirty state
                (3, 0, 0, _, _) => 0,
                (3, 1, 0, 0, _) => 0, // cache geometry
                (3, 2, 0, 0, 0) => s.csselr,
                (3, 0, 1, 0, 0) => s.sctlr,
                (3, 0, 1, 0, 1) => 0,
                (3, 0, 1, 0, 2) => s.cpacr,
                (3, 0, 2, 0, 0) => s.ttbr0,
                (3, 0, 2, 0, 1) => s.ttbr1,
                (3, 0, 2, 0, 2) => s.tcr,
                (3, 0, 4, 0, 0) => s.spsr,
                (3, 0, 4, 0, 1) => s.elr,
                (3, 0, 4, 2, 0) => self.h.spsel as u64,
                (3, 0, 4, 2, 2) => (self.h.el as u64) << 2,
                (3, 0, 5, 1, 0) => s.afsr0,
                (3, 0, 5, 1, 1) => s.afsr1,
                (3, 0, 5, 2, 0) => s.esr,
                (3, 0, 6, 0, 0) => s.far,
                (3, 0, 7, 4, 0) => s.par,
                (3, 0, 9, _, _) | (3, 3, 9, _, _) | (3, 3, 14, 8..=15, _) => 0, // no PMU
                (3, 0, 10, 2, 0) => s.mair,
                (3, 0, 10, 3, 0) => s.amair,
                (3, 0, 12, 0, 0) => s.vbar,
                (3, 0, 12, 1, 0) => (self.h.irq as u64) << 7, // ISR
                (3, 0, 13, 0, 1) => s.contextidr,
                (3, 0, 14, 1, 0) => s.cntkctl,
                (3, 0, 4, 6, 0) => self.bus.gic_read(self.h.core, Gic::Pmr),
                (3, 0, 12, 12, 0) => self.gic_ack(Gic::Iar),
                (3, 0, 12, 12, 2) => self.gic_ack(Gic::Hppir),
                (3, 0, 12, 12, 3) => self.bus.gic_read(self.h.core, Gic::Bpr),
                (3, 0, 12, 12, 4) => self.bus.gic_read(self.h.core, Gic::Ctlr),
                (3, 0, 12, 12, 5) => 7, // SRE
                (3, 0, 12, 12, 7) => self.bus.gic_read(self.h.core, Gic::Igrpen),
                (3, 0, 12, 11, 3) => self.bus.gic_read(self.h.core, Gic::Rpr),
                (3, 0, 12, 8 | 9, _) => 0,
                _ => return Err(Exc::undefined()),
            },
        })
    }

    fn enter_context(&mut self) {
        self.h.new_context();
        if self.shared {
            let asid = self.h.asid();
            for op in self.bus.enter(self.h.core, asid) {
                self.remote(op);
            }
        }
    }

    fn gic_ack(&mut self, reg: Gic) -> u64 {
        let v = self.bus.gic_read(self.h.core, reg);
        self.refresh_irq();
        v
    }

    pub(crate) fn msr(&mut self, k: u32, v: u64) -> R<()> {
        match k {
            NZCV => {
                self.h.set_nzcv(v);
                return Ok(());
            }
            FPCR => {
                self.h.s.fpcr = v & 0x07f7_0000;
                return Ok(());
            }
            FPSR => {
                self.h.s.fpsr = v & 0xf800_009f;
                return Ok(());
            }
            TPIDR_EL0 => {
                self.h.s.tpidr_el0 = v;
                return Ok(());
            }
            _ => {}
        }
        self.el1()?;
        let s = &mut self.h.s;
        match k {
            DAIF => self.h.daif = v & 0x3c0,
            SP_EL0 => if self.h.spsel { s.sp_el0 = v } else { self.h.x[31] = v },
            TPIDR_EL1 => s.tpidr_el1 = v,
            TPIDRRO_EL0 => s.tpidrro_el0 = v,
            CNTV_CTL | CNTV_CVAL | CNTV_TVAL => {
                let now = self.now();
                let s = &mut self.h.s;
                match k {
                    CNTV_CTL => s.cntv_ctl = v & 3,
                    CNTV_CVAL => s.cntv_cval = v,
                    _ => s.cntv_cval = now.wrapping_add(v as u32 as i32 as i64 as u64),
                }
                self.update_timer();
            }
            CNTP_CTL => s.cntp_ctl = v & 3,
            CNTP_CVAL => s.cntp_cval = v,
            CNTP_TVAL => {
                let now = self.now();
                self.h.s.cntp_cval = now.wrapping_add(v as u32 as i32 as i64 as u64);
            }
            _ => match (k >> 14, k >> 11 & 7, k >> 7 & 15, k >> 3 & 15, k & 7) {
                (2, ..) => if k == r(2, 0, 0, 2, 2) { s.mdscr = v },
                (3, 0, 1, 0, 0) => {
                    let mmu = (s.sctlr ^ v) & 1 != 0;
                    s.sctlr = v;
                    if mmu {
                        self.h.tlb_flush_all();
                    }
                }
                (3, 0, 1, 0, 1) => {}
                (3, 0, 1, 0, 2) => s.cpacr = v,
                (3, 0, 2, 0, 0) => {
                    s.ttbr0 = v;
                    self.enter_context();
                }
                (3, 0, 2, 0, 1) => {
                    s.ttbr1 = v;
                    self.enter_context();
                }
                (3, 0, 2, 0, 2) => {
                    let changed = s.tcr != v;
                    s.tcr = v;
                    if changed {
                        self.enter_context();
                        self.h.tlb_flush_all();
                    }
                }
                (3, 0, 4, 0, 0) => s.spsr = v,
                (3, 0, 4, 0, 1) => s.elr = v,
                (3, 0, 4, 2, 0) => self.set_el(1, v & 1 != 0),
                (3, 0, 5, 1, 0) => s.afsr0 = v,
                (3, 0, 5, 1, 1) => s.afsr1 = v,
                (3, 0, 5, 2, 0) => s.esr = v,
                (3, 0, 6, 0, 0) => s.far = v,
                (3, 0, 7, 4, 0) => s.par = v,
                (3, 0, 9, _, _) | (3, 3, 9, _, _) | (3, 3, 14, 8..=15, _) => {}
                (3, 0, 10, 2, 0) => s.mair = v,
                (3, 0, 10, 3, 0) => s.amair = v,
                (3, 0, 12, 0, 0) => s.vbar = v & !0x7ff,
                (3, 0, 13, 0, 1) => s.contextidr = v,
                (3, 0, 14, 1, 0) => s.cntkctl = v,
                (3, 2, 0, 0, 0) => s.csselr = v,
                (3, 0, 4, 6, 0) => self.gic_set(Gic::Pmr, v),
                (3, 0, 12, 12, 1) => self.gic_set(Gic::Eoir, v),
                (3, 0, 12, 12, 3) => self.gic_set(Gic::Bpr, v),
                (3, 0, 12, 12, 4) => self.gic_set(Gic::Ctlr, v),
                (3, 0, 12, 12, 5) => {}
                (3, 0, 12, 12, 7) => self.gic_set(Gic::Igrpen, v),
                (3, 0, 12, 11, 1) => self.gic_set(Gic::Dir, v),
                (3, 0, 12, 11, 5) => self.gic_set(Gic::Sgi, v),
                (3, 0, 12, 8 | 9, _) => {}
                _ => return Err(Exc::undefined()),
            },
        }
        Ok(())
    }

    fn gic_set(&mut self, reg: Gic, v: u64) {
        self.bus.gic_write(self.h.core, reg, v);
        self.refresh_irq();
    }

    /// DC, IC, AT and TLBI.
    fn sys_op(&mut self, k: u32, v: u64) -> R<()> {
        if k == DC_ZVA {
            return self.zero_line(v);
        }
        if k == IC_IVAU {
            let pa = self.translate(v, Acc::R, self.h.el == 0)?;
            self.bus.broadcast(self.h.core, [req::CODE_PAGE, pa & !0xfff], None);
            self.code_changed(Some(pa));
            return Ok(());
        }
        let (op1, crn, crm, op2) = (k >> 11 & 7, k >> 7 & 15, k >> 3 & 15, k & 7);
        if (op1, crn) == (3, 7) && matches!(crm, 10 | 11 | 12 | 13 | 14) {
            return Ok(()); // cleaning to the point of coherency or unification: memory is coherent
        }
        self.el1()?;
        match (op1, crn, crm, op2) {
            _ if k == IC_IALLU || k == IC_IALLUIS => {
                if k == IC_IALLUIS {
                    self.bus.broadcast(self.h.core, [req::CODE_ALL, 0], None);
                }
                self.code_changed(None);
            }
            (0, 7, 8, 0..=3) => {
                let el0 = op2 & 2 != 0;
                self.h.s.par = match self.translate(v, if op2 & 1 != 0 { Acc::W } else { Acc::R }, el0) {
                    Ok(pa) => 0xff << 56 | (pa & 0xffff_ffff_f000) | 1 << 11,
                    Err(e) => (e.esr & 0x3f) << 1 | 1 << 11 | 1,
                };
            }
            (0, 7, 6 | 10 | 14, 1 | 2) => {}
            (0, 8, 3 | 7, _) => {
                let op = match op2 {
                    0 => [req::TLB_ALL, 0],
                    2 => [req::TLB_ASID, v >> 48],
                    1 | 3 | 5 | 7 => [req::TLB_VA, ((v << 20) as i64 >> 8) as u64],
                    _ => return Err(Exc::undefined()),
                };
                if crm == 3 {
                    self.bus.broadcast(self.h.core, op, matches!(op2, 1 | 2 | 5).then_some((v >> 48) as u16));
                }
                self.h.remote(op);
            }
            _ => return Err(Exc::undefined()),
        }
        Ok(())
    }

    /// Whether `o`, a `Sys` op, is one that compiled code runs itself.
    #[allow(dead_code)]
    pub(crate) fn is_mrs(o: &Op) -> bool {
        o.kind == K::Sys && o.inst >> 21 & 1 != 0
    }
}
