use crate::bus::Bus;
use crate::csr::{Csr, TSR, TVM};
use crate::rvc;


pub const CAUSE_FETCH_MISALIGNED: u64 = 0;
pub const CAUSE_FETCH_ACCESS: u64 = 1;
pub const CAUSE_ILLEGAL: u64 = 2;
pub const CAUSE_BREAKPOINT: u64 = 3;
pub const CAUSE_LOAD_MISALIGNED: u64 = 4;
pub const CAUSE_LOAD_ACCESS: u64 = 5;
pub const CAUSE_STORE_MISALIGNED: u64 = 6;
pub const CAUSE_STORE_ACCESS: u64 = 7;
pub const CAUSE_ECALL_U: u64 = 8;
pub const CAUSE_FETCH_PAGE: u64 = 12;
pub const CAUSE_LOAD_PAGE: u64 = 13;
pub const CAUSE_STORE_PAGE: u64 = 15;

/// Privilege levels (encodings match the spec).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Prv {
    U = 0,
    S = 1,
    M = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Fetch,
    Load,
    Store,
}

/// A synchronous exception; delivered to the trap handler by [`Cpu::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exception {
    pub cause: u64,
    pub tval: u64,
}

impl Exception {
    fn new(cause: u64, tval: u64) -> Self {
        Self { cause, tval }
    }
    pub(crate) fn illegal(inst: u32) -> Self {
        Self::new(CAUSE_ILLEGAL, inst as u64)
    }
}

type R<T> = Result<T, Exception>;

/// Running totals since reset, for telemetry. Cheap to keep: all but the two `jit_` counters
/// are on paths that are already slow.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Calls into compiled blocks, and the instructions they retired.
    pub jit_entries: u64,
    pub jit_instr: u64,
    /// Blocks decoded (block-cache misses) and whole-cache flushes.
    pub decodes: u64,
    pub flushes: u64,
    /// Page-table walks (software TLB misses).
    pub tlb_misses: u64,
    pub exceptions: u64,
    pub interrupts: u64,
}

/// RV64IMAFDC hart with M/S/U privilege and Sv39.
pub struct Cpu<B: Bus> {
    pub stats: Stats,
    /// x0..x31, and a slot after them that the block interpreter writes when an op has no
    /// destination register (so x0 never needs zeroing); nothing reads it.
    pub regs: [u64; 33],
    /// FP registers; singles are NaN-boxed in the low 32 bits.
    pub fregs: [u64; 32],
    pub pc: u64,
    pub prv: Prv,
    pub csr: Csr,
    pub bus: B,
    pub(crate) reservation: Option<u64>,
    /// What the load-reserved read: a store-conditional on a shared bus succeeds if memory still holds it.
    pub(crate) reservation_val: u64,
    pub(crate) tlb: Box<crate::mmu::Tlb>,
    pub(crate) blocks: crate::block::BlockCache,
    pub(crate) jit: crate::jit::Jit,
    /// When set, `ecall` from S-mode does not trap: it sets `host_call` and
    /// retires, so the embedder can act as the M-mode firmware (SBI).
    pub sbi_intercept: bool,
    /// An intercepted S-mode ecall just retired; arguments are in a0-a7.
    pub host_call: bool,
    /// A `wfi` retired (and nothing was pending when the embedder last looked).
    pub wfi: bool,
    /// Set when an instruction wrote minstret/mcycle: that write replaces the
    /// increment the instruction would otherwise have caused.
    pub(crate) instret_written: bool,
}

/// The state that belongs to one hart. A machine with several harts interleaves them on one
/// [`Cpu`] by swapping a `Hart` in and out ([`Cpu::swap_hart`]): the bus, the decoded-block
/// cache and compiled code are shared, as they are keyed by physical address.
pub struct Hart {
    pub regs: [u64; 33],
    pub fregs: [u64; 32],
    pub pc: u64,
    pub prv: Prv,
    pub csr: Csr,
    pub(crate) reservation: Option<u64>,
    pub(crate) reservation_val: u64,
    pub(crate) tlb: Box<crate::mmu::Tlb>,
    pub wfi: bool,
}

impl Hart {
    pub fn new(hartid: u64) -> Self {
        let csr = Csr { hartid, ..Csr::default() };
        Self { regs: [0; 33], fregs: [0; 32], pc: 0, prv: Prv::M, csr, reservation: None, reservation_val: 0, tlb: crate::mmu::Tlb::new(), wfi: false }
    }

    /// Forget cached translations (a remote `sfence.vma`).
    pub fn flush_tlb(&mut self) {
        self.tlb.flush();
    }

    /// Whether this hart sits between the load and the store of an LR/SC pair.
    pub fn reserved(&self) -> bool {
        self.reservation.is_some()
    }
}

fn sext32(v: u32) -> u64 {
    v as i32 as i64 as u64
}

impl<B: Bus> Cpu<B> {
    pub fn new(bus: B, pc: u64) -> Self {
        Self { regs: [0; 33], fregs: [0; 32], pc, prv: Prv::M, csr: Csr::default(), bus, reservation: None, reservation_val: 0, tlb: crate::mmu::Tlb::new(), blocks: crate::block::BlockCache::new(), jit: crate::jit::Jit::new(), stats: Stats::default(), sbi_intercept: false, host_call: false, wfi: false, instret_written: false }
    }

    /// Exchange the running hart with `h`.
    pub fn swap_hart(&mut self, h: &mut Hart) {
        std::mem::swap(&mut self.regs, &mut h.regs);
        std::mem::swap(&mut self.fregs, &mut h.fregs);
        std::mem::swap(&mut self.pc, &mut h.pc);
        std::mem::swap(&mut self.prv, &mut h.prv);
        std::mem::swap(&mut self.csr, &mut h.csr);
        std::mem::swap(&mut self.reservation, &mut h.reservation);
        std::mem::swap(&mut self.reservation_val, &mut h.reservation_val);
        std::mem::swap(&mut self.tlb, &mut h.tlb);
        std::mem::swap(&mut self.wfi, &mut h.wfi);
    }

    /// Whether the running hart sits between the load and the store of an LR/SC pair.
    pub fn reserved(&self) -> bool {
        self.reservation.is_some()
    }

    /// Telemetry for an embedder. `blocks_valid`, `blocks_compiled` and `block_cache_bytes`.
    pub fn block_cache_usage(&self) -> (usize, usize, usize) {
        self.blocks.usage()
    }

    /// Forget this hart's cached translations and its LR reservation (it is being reset).
    pub fn flush_tlb_local(&mut self) {
        self.tlb.flush();
        self.reservation = None;
        self.wfi = false;
    }

    /// Drop all cached translations (an embedder acting as firmware needs this for SBI fences).
    pub fn flush_tlb(&mut self) {
        self.tlb.flush();
        self.blocks.flush(); // SBI fences include remote fence.i
        self.jit_reset_native();
        self.stats.flushes += 1;
    }

    fn set(&mut self, rd: usize, v: u64) {
        if rd != 0 {
            self.regs[rd] = v;
        }
    }

    // ---- memory access through the MMU ----

    pub(crate) fn fetch16(&mut self, va: u64) -> R<u16> {
        let pa = self.translate(va, Access::Fetch)?;
        self.bus.load(pa, 2).map(|v| v as u16).map_err(|_| Exception::new(CAUSE_FETCH_ACCESS, va))
    }

    /// Aligned load with the TLB hit and the RAM access inline; anything
    /// unusual (misaligned, TLB miss, MMIO) takes the general path.
    #[inline(always)]
    pub(crate) fn load_fast<const N: usize>(&mut self, va: u64) -> R<u64> {
        if va & (N as u64 - 1) == 0 {
            let pa = self.translate(va, Access::Load)?;
            if let Some((ram, base)) = self.bus.ram() {
                let off = pa.wrapping_sub(base) as usize;
                if let Some(s) = ram.get(off..off.wrapping_add(N)) {
                    let mut b = [0u8; 8];
                    b[..N].copy_from_slice(s);
                    return Ok(u64::from_le_bytes(b));
                }
            }
            return self.bus.load(pa, N as u8).map_err(|_| Exception::new(CAUSE_LOAD_ACCESS, va));
        }
        self.mem_read(va, N as u8)
    }

    #[inline(always)]
    pub(crate) fn store_fast<const N: usize>(&mut self, va: u64, val: u64) -> R<()> {
        if va & (N as u64 - 1) == 0 {
            let pa = self.translate(va, Access::Store)?;
            if let Some((ram, base)) = self.bus.ram() {
                let off = pa.wrapping_sub(base) as usize;
                if let Some(s) = ram.get_mut(off..off.wrapping_add(N)) {
                    s.copy_from_slice(&val.to_le_bytes()[..N]);
                    return Ok(());
                }
            }
            return self.bus.store(pa, N as u8, val).map_err(|_| Exception::new(CAUSE_STORE_ACCESS, va));
        }
        self.mem_write(va, N as u8, val)
    }

    pub(crate) fn mem_read(&mut self, va: u64, size: u8) -> R<u64> {
        if va & (size as u64 - 1) != 0 {
            // Misaligned: handled in "hardware" byte by byte (all bytes
            // translated before any is accessed).
            let mut pas = [0u64; 8];
            for i in 0..size as usize {
                pas[i] = self.translate(va.wrapping_add(i as u64), Access::Load)?;
            }
            let mut v = 0u64;
            for i in 0..size as usize {
                let b = self.bus.load(pas[i], 1).map_err(|_| Exception::new(CAUSE_LOAD_ACCESS, va))?;
                v |= b << (8 * i);
            }
            return Ok(v);
        }
        let pa = self.translate(va, Access::Load)?;
        self.bus.load(pa, size).map_err(|_| Exception::new(CAUSE_LOAD_ACCESS, va))
    }

    pub(crate) fn mem_write(&mut self, va: u64, size: u8, val: u64) -> R<()> {
        if va & (size as u64 - 1) != 0 {
            let mut pas = [0u64; 8];
            for i in 0..size as usize {
                pas[i] = self.translate(va.wrapping_add(i as u64), Access::Store)?;
            }
            for i in 0..size as usize {
                self.bus.store(pas[i], 1, (val >> (8 * i)) & 0xff).map_err(|_| Exception::new(CAUSE_STORE_ACCESS, va))?;
            }
            return Ok(());
        }
        let pa = self.translate(va, Access::Store)?;
        self.bus.store(pa, size, val).map_err(|_| Exception::new(CAUSE_STORE_ACCESS, va))
    }

    // ---- stepping ----

    /// Execute one instruction, or take one pending interrupt. Exceptions and
    /// interrupts are delivered architecturally (mtvec/stvec, mepc, ...).
    pub fn step(&mut self) {
        if let Some(cause) = self.pending_interrupt() {
            self.take_trap(cause, 0, true);
            return;
        }
        self.step_exec();
    }

    /// Execute one instruction (interrupts already considered) and deliver any exception.
    pub(crate) fn step_exec(&mut self) {
        match self.exec_one() {
            Ok(()) if std::mem::take(&mut self.instret_written) => {}
            Ok(()) => self.csr.instret = self.csr.instret.wrapping_add(1),
            Err(e) => {
                self.instret_written = false;
                self.take_trap(e.cause, e.tval, false)
            }
        }
    }

    pub(crate) fn exec_one(&mut self) -> R<()> {
        let pc = self.pc;
        let off = pc & 0xfff;
        // Fast path: same code page as last time and the whole instruction is inside it.
        let tag = (pc >> 12) << 2 | self.prv as u64;
        if tag == self.tlb.fetch_tag && off <= 0xffc {
            let pa = self.tlb.fetch_page | off;
            if let Ok(w) = self.bus.load(pa, 4) {
                let lo = w as u16;
                return if lo & 3 != 3 {
                    let inst = rvc::expand(lo).ok_or(Exception::illegal(lo as u32))?;
                    self.execute(inst, lo as u32, 2)
                } else {
                    self.execute(w as u32, w as u32, 4)
                };
            }
        }
        let pa = self.translate(pc, Access::Fetch)?;
        self.tlb.fetch_tag = tag;
        self.tlb.fetch_page = pa & !0xfff;
        let lo = self.fetch16(pc)?;
        let (raw, len, inst) = if lo & 3 != 3 {
            (lo as u32, 2u64, rvc::expand(lo).ok_or(Exception::illegal(lo as u32))?)
        } else {
            let hi = self.fetch16(pc.wrapping_add(2))?;
            let w = lo as u32 | (hi as u32) << 16;
            (w, 4, w)
        };
        self.execute(inst, raw, len)
    }

    pub(crate) fn execute(&mut self, inst: u32, raw: u32, len: u64) -> R<()> {
        let pc = self.pc;
        let illegal = Exception::illegal(raw);
        let rd = ((inst >> 7) & 31) as usize;
        let f3 = (inst >> 12) & 7;
        let rs1 = ((inst >> 15) & 31) as usize;
        let rs2 = ((inst >> 20) & 31) as usize;
        let f7 = inst >> 25;
        let a = self.regs[rs1];
        let b = self.regs[rs2];
        let imm_i = ((inst as i32) >> 20) as i64 as u64;
        let imm_s = ((((inst as i32) >> 25) << 5) | ((inst >> 7) & 31) as i32) as i64 as u64;
        let imm_b = {
            let v = ((inst >> 31) & 1) << 12 | ((inst >> 7) & 1) << 11 | ((inst >> 25) & 0x3f) << 5 | ((inst >> 8) & 0xf) << 1;
            (((v as i32) << 19) >> 19) as i64 as u64
        };
        let imm_u = (inst & 0xffff_f000) as i32 as i64 as u64;
        let imm_j = {
            let v = ((inst >> 31) & 1) << 20 | ((inst >> 12) & 0xff) << 12 | ((inst >> 20) & 1) << 11 | ((inst >> 21) & 0x3ff) << 1;
            (((v as i32) << 11) >> 11) as i64 as u64
        };

        let mut next = pc.wrapping_add(len);

        match inst & 0x7f {
            0x37 => self.set(rd, imm_u),
            0x17 => self.set(rd, pc.wrapping_add(imm_u)),
            0x6f => {
                self.set(rd, next);
                next = pc.wrapping_add(imm_j);
            }
            0x67 if f3 == 0 => {
                let target = a.wrapping_add(imm_i) & !1;
                self.set(rd, next);
                next = target;
            }
            0x63 => {
                let taken = match f3 {
                    0 => a == b,
                    1 => a != b,
                    4 => (a as i64) < (b as i64),
                    5 => (a as i64) >= (b as i64),
                    6 => a < b,
                    7 => a >= b,
                    _ => return Err(illegal),
                };
                if taken {
                    next = pc.wrapping_add(imm_b);
                }
            }
            0x03 => {
                let addr = a.wrapping_add(imm_i);
                let v = match f3 {
                    0 => self.mem_read(addr, 1)? as i8 as i64 as u64,
                    1 => self.mem_read(addr, 2)? as i16 as i64 as u64,
                    2 => self.mem_read(addr, 4)? as i32 as i64 as u64,
                    3 => self.mem_read(addr, 8)?,
                    4 => self.mem_read(addr, 1)?,
                    5 => self.mem_read(addr, 2)?,
                    6 => self.mem_read(addr, 4)?,
                    _ => return Err(illegal),
                };
                self.set(rd, v);
            }
            0x23 => {
                let addr = a.wrapping_add(imm_s);
                match f3 {
                    0..=3 => self.mem_write(addr, 1 << f3, b)?,
                    _ => return Err(illegal),
                }
            }
            0x13 => {
                let shamt = (imm_i & 0x3f) as u32;
                let v = match f3 {
                    0 => a.wrapping_add(imm_i),
                    1 if f7 >> 1 == 0 => a << shamt,
                    2 => ((a as i64) < (imm_i as i64)) as u64,
                    3 => (a < imm_i) as u64,
                    4 => a ^ imm_i,
                    5 if f7 >> 1 == 0 => a >> shamt,
                    5 if f7 >> 1 == 0x10 => ((a as i64) >> shamt) as u64,
                    6 => a | imm_i,
                    7 => a & imm_i,
                    _ => return Err(illegal),
                };
                self.set(rd, v);
            }
            0x1b => {
                let shamt = (imm_i & 0x1f) as u32;
                let a32 = a as u32;
                let v = match f3 {
                    0 => sext32(a32.wrapping_add(imm_i as u32)),
                    1 if f7 == 0 => sext32(a32 << shamt),
                    5 if f7 == 0 => sext32(a32 >> shamt),
                    5 if f7 == 0x20 => sext32(((a32 as i32) >> shamt) as u32),
                    _ => return Err(illegal),
                };
                self.set(rd, v);
            }
            0x33 => {
                let v = match (f7, f3) {
                    (0x00, 0) => a.wrapping_add(b),
                    (0x20, 0) => a.wrapping_sub(b),
                    (0x00, 1) => a << (b & 0x3f),
                    (0x00, 2) => ((a as i64) < (b as i64)) as u64,
                    (0x00, 3) => (a < b) as u64,
                    (0x00, 4) => a ^ b,
                    (0x00, 5) => a >> (b & 0x3f),
                    (0x20, 5) => ((a as i64) >> (b & 0x3f)) as u64,
                    (0x00, 6) => a | b,
                    (0x00, 7) => a & b,
                    (0x01, 0) => a.wrapping_mul(b),
                    (0x01, 1) => (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64,
                    (0x01, 2) => (((a as i64 as i128) * (b as u128 as i128)) >> 64) as u64,
                    (0x01, 3) => (((a as u128) * (b as u128)) >> 64) as u64,
                    (0x01, 4) => match (a as i64, b as i64) {
                        (_, 0) => u64::MAX,
                        (i64::MIN, -1) => a,
                        (x, y) => (x / y) as u64,
                    },
                    (0x01, 5) => if b == 0 { u64::MAX } else { a / b },
                    (0x01, 6) => match (a as i64, b as i64) {
                        (x, 0) => x as u64,
                        (i64::MIN, -1) => 0,
                        (x, y) => (x % y) as u64,
                    },
                    (0x01, 7) => if b == 0 { a } else { a % b },
                    _ => return Err(illegal),
                };
                self.set(rd, v);
            }
            0x3b => {
                let (a32, b32) = (a as u32, b as u32);
                let v = match (f7, f3) {
                    (0x00, 0) => sext32(a32.wrapping_add(b32)),
                    (0x20, 0) => sext32(a32.wrapping_sub(b32)),
                    (0x00, 1) => sext32(a32 << (b32 & 0x1f)),
                    (0x00, 5) => sext32(a32 >> (b32 & 0x1f)),
                    (0x20, 5) => sext32(((a32 as i32) >> (b32 & 0x1f)) as u32),
                    (0x01, 0) => sext32(a32.wrapping_mul(b32)),
                    (0x01, 4) => match (a32 as i32, b32 as i32) {
                        (_, 0) => u64::MAX,
                        (i32::MIN, -1) => sext32(a32),
                        (x, y) => sext32((x / y) as u32),
                    },
                    (0x01, 5) => if b32 == 0 { u64::MAX } else { sext32(a32 / b32) },
                    (0x01, 6) => match (a32 as i32, b32 as i32) {
                        (x, 0) => sext32(x as u32),
                        (i32::MIN, -1) => 0,
                        (x, y) => sext32((x % y) as u32),
                    },
                    (0x01, 7) => if b32 == 0 { sext32(a32) } else { sext32(a32 % b32) },
                    _ => return Err(illegal),
                };
                self.set(rd, v);
            }
            0x2f => self.atomic(inst, raw, f3, rd, a, b)?,
            0x07 | 0x27 | 0x43 | 0x47 | 0x4b | 0x4f | 0x53 => self.exec_fp(inst, raw)?,
            0x0f => {
                // FENCE is a no-op (single hart); FENCE.I drops the decoded blocks.
                if f3 == 1 {
                    self.blocks.flush();
                    self.jit_reset_native();
                    self.stats.flushes += 1;
                }
            }
            0x73 => {
                if f3 == 0 {
                    match inst >> 20 {
                        _ if f7 == 0x09 => {
                            // SFENCE.VMA
                            if self.prv == Prv::U || (self.prv == Prv::S && self.csr.mstatus & TVM != 0) {
                                return Err(illegal);
                            }
                            self.tlb.flush();
                        }
                        0x000 if self.sbi_intercept && self.prv == Prv::S => self.host_call = true,
                        0x000 => return Err(Exception::new(CAUSE_ECALL_U + [0, 1, 0, 3][self.prv as usize], 0)),
                        0x001 => return Err(Exception::new(CAUSE_BREAKPOINT, pc)),
                        0x102 => {
                            if self.prv == Prv::U || (self.prv == Prv::S && self.csr.mstatus & TSR != 0) {
                                return Err(illegal);
                            }
                            self.do_sret();
                            return Ok(());
                        }
                        0x302 => {
                            if self.prv != Prv::M {
                                return Err(illegal);
                            }
                            self.do_mret();
                            return Ok(());
                        }
                        0x105 => {
                            if self.prv == Prv::U {
                                return Err(illegal);
                            }
                            self.wfi = true;
                        }
                        _ => return Err(illegal),
                    }
                } else {
                    let csr = (inst >> 20) as u16;
                    let imm_form = f3 & 4 != 0;
                    let src = if imm_form { rs1 as u64 } else { a };
                    let writes = f3 & 3 == 1 || rs1 != 0;
                    let old = if f3 & 3 == 1 && rd == 0 {
                        // CSRRW with rd=x0 must not read, but still permission-checks.
                        self.csr_read(csr, true).ok_or(illegal)?
                    } else {
                        self.csr_read(csr, writes).ok_or(illegal)?
                    };
                    let new = match f3 & 3 {
                        1 => src,
                        2 => old | src,
                        3 => old & !src,
                        _ => return Err(illegal),
                    };
                    if writes {
                        self.csr_write(csr, new);
                    }
                    self.set(rd, old);
                    // A write may change translation or privilege state; the next
                    // fetch simply re-walks (no TLB), so nothing more to do here.
                }
            }
            _ => return Err(illegal),
        }

        self.pc = next;
        Ok(())
    }

    fn atomic(&mut self, inst: u32, raw: u32, f3: u32, rd: usize, addr: u64, b: u64) -> R<()> {
        let illegal = Exception::illegal(raw);
        let size: u8 = match f3 {
            2 => 4,
            3 => 8,
            _ => return Err(illegal),
        };
        let f5 = inst >> 27;
        let is_lr = f5 == 0x02;
        if addr & (size as u64 - 1) != 0 {
            return Err(Exception::new(if is_lr { CAUSE_LOAD_MISALIGNED } else { CAUSE_STORE_MISALIGNED }, addr));
        }
        let ext = |v: u64| if size == 4 { sext32(v as u32) } else { v };
        match f5 {
            0x02 => {
                if (inst >> 20) & 31 != 0 {
                    return Err(illegal);
                }
                let pa = self.translate(addr, Access::Load)?;
                let v = self.bus.load(pa, size).map_err(|_| Exception::new(CAUSE_LOAD_ACCESS, addr))?;
                self.reservation = Some(pa);
                self.reservation_val = v;
                self.set(rd, ext(v));
            }
            0x03 => {
                let pa = self.translate(addr, Access::Store)?;
                if self.reservation == Some(pa) {
                    let ok = if self.bus.shared() {
                        // Other harts may have stored since the load-reserved: it holds if memory is unchanged.
                        let (old, new) = (self.reservation_val, if size == 4 { b & 0xffff_ffff } else { b });
                        self.bus.cas(pa, size, old, new).map_err(|_| Exception::new(CAUSE_STORE_ACCESS, addr))?.is_ok()
                    } else {
                        self.bus.store(pa, size, b).map_err(|_| Exception::new(CAUSE_STORE_ACCESS, addr))?;
                        true
                    };
                    self.set(rd, !ok as u64);
                } else {
                    self.set(rd, 1);
                }
                self.reservation = None;
            }
            0x00 | 0x01 | 0x04 | 0x08 | 0x0c | 0x10 | 0x14 | 0x18 | 0x1c => {
                let pa = self.translate(addr, Access::Store)?;
                let shared = self.bus.shared();
                let old = loop {
                    let old = self.bus.load(pa, size).map_err(|_| Exception::new(CAUSE_STORE_ACCESS, addr))?;
                    let (so, sb) = if size == 4 { (old as i32 as i64, b as i32 as i64) } else { (old as i64, b as i64) };
                    let (uo, ub) = if size == 4 { (old as u32 as u64, b as u32 as u64) } else { (old, b) };
                    let new = match f5 {
                        0x01 => b,
                        0x00 => old.wrapping_add(b),
                        0x04 => old ^ b,
                        0x0c => old & b,
                        0x08 => old | b,
                        0x10 => if so < sb { old } else { b },
                        0x14 => if so > sb { old } else { b },
                        0x18 => if uo < ub { old } else { b },
                        _ => if uo > ub { old } else { b },
                    };
                    if !shared {
                        self.bus.store(pa, size, new).map_err(|_| Exception::new(CAUSE_STORE_ACCESS, addr))?;
                        break old;
                    }
                    let new = if size == 4 { new & 0xffff_ffff } else { new };
                    if self.bus.cas(pa, size, old, new).map_err(|_| Exception::new(CAUSE_STORE_ACCESS, addr))?.is_ok() {
                        break old;
                    }
                };
                self.set(rd, ext(old));
            }
            _ => return Err(illegal),
        }
        Ok(())
    }
}

#[cfg(test)]
impl Cpu<crate::bus::Ram> {
    fn ram_write(&mut self, addr: u64, bytes: &[u8]) {
        self.bus.write_bytes(addr, bytes);
    }
}

#[cfg(test)]
mod tests;
