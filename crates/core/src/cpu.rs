//! Core state, the run loop, the decoded-block cache and exceptions.

use crate::bus::Bus;
use crate::mem::Tlb;
use crate::op::{decode, Op, K};
use crate::sys::Sregs;

/// Private interrupt number of the virtual timer.
pub const PPI_VTIMER: u32 = 27;

/// A synchronous exception on its way to EL1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Exc {
    pub esr: u64,
    /// Fault address, for aborts.
    pub far: Option<u64>,
}

pub(crate) type R<T> = Result<T, Exc>;

impl Exc {
    pub fn new(ec: u64, iss: u64) -> Self {
        Self { esr: ec << 26 | 1 << 25 | iss, far: None }
    }
    pub fn undefined() -> Self {
        Self::new(0, 0)
    }
}

/// Running totals since reset, for telemetry.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Calls from the dispatcher into compiled code, and the instructions they retired.
    pub jit_entries: u64,
    pub jit_instr: u64,
    /// Blocks decoded and code invalidations that dropped something.
    pub decodes: u64,
    pub flushes: u64,
    pub tlb_misses: u64,
    pub exceptions: u64,
    pub interrupts: u64,
}

/// How `fa` and `fb` encode NZCV. Flags are kept as the operands of the instruction that set them
/// and worked out when something looks.
pub(crate) mod f {
    /// fa = NZCV in bits 31..28
    pub const PACKED: u32 = 0;
    /// fa - fb
    pub const SUB64: u32 = 1;
    /// fa - fb, both sign-extended from 32 bits (which keeps every comparison right in 64)
    pub const SUB32: u32 = 2;
    /// fa + fb
    pub const ADD64: u32 = 3;
    pub const ADD32: u32 = 4;
    /// fa is the result, sign-extended; C = V = 0
    pub const LOGIC: u32 = 5;
    /// fa compared with fb, as f64 bits
    pub const FCMP: u32 = 6;
}

/// One core's state. Swapped into a [`Cpu`] to hand a core over to another; decoded
/// and compiled code is shared, as it is keyed by physical address.
#[repr(C)] // compiled code reads and writes the leading fields by offset
pub struct Core {
    /// x0..x30, the current stack pointer, the slot writes to xzr go to, and a constant zero.
    pub x: [u64; 34],
    pub v: [[u64; 2]; 32],
    pub pc: u64,
    pub(crate) fa: u64,
    pub(crate) fb: u64,
    pub(crate) fop: u32,
    /// Instructions left in this slice (compiled code gets and returns it; kept here around helpers).
    pub(crate) left: i32,
    /// Set by helpers of compiled code: leave to the dispatcher, which looks at `exc`.
    pub(crate) fault: u32,
    pub(crate) pad: u32,
    /// Ored into TLB tags: the epoch of the current translation context, and of EL0's.
    pub(crate) mix: u64,
    pub(crate) umix: u64,
    /// Xored into jump-cache tags.
    pub(crate) jmix: u64,
    /// Host address of the TLB's entries and of the jump cache.
    pub(crate) tlb_ptr: u64,
    pub(crate) jc_ptr: u64,
    pub(crate) s: Sregs,
    pub(crate) tlb: Box<Tlb>,
    pub(crate) exc: Option<Exc>,
    pub(crate) core: usize,
    pub(crate) el: u8,
    /// PSTATE.SP: EL1 uses SP_EL1 (rather than SP_EL0).
    pub(crate) spsel: bool,
    /// PSTATE.DAIF, in SPSR position (bits 9..6).
    pub(crate) daif: u64,
    /// The interrupt controller signals an interrupt.
    pub irq: bool,
    /// Waiting for an interrupt.
    pub wfi: bool,
    /// Exclusive monitor: physical address, size and the value read.
    pub(crate) mon: Option<(u64, u8, [u64; 2])>,
    /// Instructions retired before this slice, and the slice's length.
    pub(crate) icount: u64,
    pub(crate) slice: i32,
    /// Guest time in ticks as of `time_at` retired instructions.
    pub(crate) time: u64,
    pub(crate) time_at: u64,
    /// Of the compiled code the jump cache may lead to.
    pub(crate) era: u32,
}

impl Core {
    pub fn new(core: usize) -> Self {
        let tlb = Tlb::new();
        let mut h = Self {
            x: [0; 34],
            v: [[0; 2]; 32],
            pc: 0,
            fa: 0,
            fb: 0,
            fop: f::PACKED,
            left: 0,
            fault: 0,
            pad: 0,
            mix: 0,
            umix: 0,
            jmix: 0,
            tlb_ptr: tlb.e.as_ptr() as usize as u64,
            jc_ptr: tlb.jc.as_ptr() as usize as u64,
            s: Sregs::new(core),
            tlb,
            exc: None,
            core,
            el: 1,
            spsel: true,
            daif: 0x3c0,
            irq: false,
            wfi: false,
            mon: None,
            icount: 0,
            slice: 0,
            time: 0,
            time_at: 0,
            era: 0,
        };
        h.new_context();
        h
    }

    /// Instructions retired so far.
    #[inline]
    pub fn retired(&self) -> u64 {
        self.icount + (self.slice - self.left) as u64
    }

    pub(crate) fn nzcv(&self) -> u64 {
        pack(self.fop, self.fa, self.fb)
    }

    pub(crate) fn set_nzcv(&mut self, v: u64) {
        self.fop = f::PACKED;
        self.fa = v & 0xf000_0000;
        self.fb = 0;
    }

    /// Whether an armed, unmasked timer has expired, and else when it will.
    pub fn timer_deadline(&self) -> Option<u64> {
        (self.s.cntv_ctl & 3 == 1).then(|| self.s.cntv_cval.wrapping_add(self.s.cntvoff))
    }

    pub fn el(&self) -> u8 {
        self.el
    }

    /// Everything a program could see of this core: x0..x30, sp, pc, PSTATE, the vectors, system registers.
    pub fn state(&self) -> Vec<u64> {
        let s = &self.s;
        let mut v = self.x[..32].to_vec();
        v.extend([self.pc, self.nzcv() | self.daif | (self.el as u64) << 2 | self.spsel as u64]);
        v.extend(self.v.iter().flatten());
        v.extend([s.sp_el0, s.sp_el1, s.tpidr_el0, s.tpidrro_el0, s.tpidr_el1, s.fpcr, s.fpsr, s.sctlr, s.ttbr0, s.ttbr1, s.tcr, s.mair, s.vbar]);
        v.extend([s.esr, s.far, s.elr, s.spsr, s.cpacr, s.contextidr, s.par, s.cntv_ctl, s.cntv_cval, self.retired()]);
        v
    }

    /// The last exception's syndrome, return address and fault address, for people looking into a hang.
    pub fn last_exception(&self) -> [u64; 3] {
        [self.s.esr, self.s.elr, self.s.far]
    }
}

/// NZCV (bits 31..28) from the lazy form.
pub(crate) fn pack(op: u32, a: u64, b: u64) -> u64 {
    let (n, z, c, v) = match op {
        f::PACKED => return a,
        f::SUB64 => {
            let r = a.wrapping_sub(b);
            ((r as i64) < 0, r == 0, a >= b, ((a ^ b) & (a ^ r)) >> 63 != 0)
        }
        f::SUB32 => {
            let (a, b) = (a as u32, b as u32);
            let r = a.wrapping_sub(b);
            ((r as i32) < 0, r == 0, a >= b, ((a ^ b) & (a ^ r)) >> 31 != 0)
        }
        f::ADD64 => {
            let r = a.wrapping_add(b);
            ((r as i64) < 0, r == 0, r < a, (!(a ^ b) & (a ^ r)) >> 63 != 0)
        }
        f::ADD32 => {
            let (a, b) = (a as u32, b as u32);
            let r = a.wrapping_add(b);
            ((r as i32) < 0, r == 0, r < a, (!(a ^ b) & (a ^ r)) >> 31 != 0)
        }
        f::FCMP => {
            let (x, y) = (f64::from_bits(a), f64::from_bits(b));
            if x < y {
                (true, false, false, false)
            } else if x == y {
                (false, true, true, false)
            } else if x > y {
                (false, false, true, false)
            } else {
                (false, false, true, true)
            }
        }
        _ => ((a as i64) < 0, a == 0, false, false),
    };
    (n as u64) << 31 | (z as u64) << 30 | (c as u64) << 29 | (v as u64) << 28
}

pub(crate) fn cond_packed(cond: u8, p: u64) -> bool {
    let (n, z, c, v) = (p >> 31 & 1 != 0, p >> 30 & 1 != 0, p >> 29 & 1 != 0, p >> 28 & 1 != 0);
    let r = match cond >> 1 {
        0 => z,
        1 => c,
        2 => n,
        3 => v,
        4 => c && !z,
        5 => n == v,
        6 => n == v && !z,
        _ => return true,
    };
    r != (cond & 1 != 0)
}

/// Decoded blocks kept: many, as programs like Node are large.
const BLOCKS: usize = 1 << 18;
/// For each of several cores at once: less in wasm, where all of theirs are in one memory.
const BLOCKS_OF_MANY: usize = if cfg!(target_family = "wasm") { 1 << 16 } else { BLOCKS };
/// Compiled functions that can be installed at once (table slots); slot 0 is never used.
pub(crate) const SLOTS: usize = 1 << 15;
pub(crate) const MAX_OPS: usize = 64;

pub(crate) struct Block {
    pub pa: u64,
    /// The generation of its code page when the ops were last known to match memory.
    pub gen: u32,
    pub hot: u32,
    /// Table slot of the compiled region that starts here; 0: none.
    pub slot: u32,
    /// Handed to the host, not installed yet; or not worth compiling.
    pub queued: bool,
    pub ops: Box<[Op]>,
}

pub struct Cpu<B: Bus> {
    pub h: Core,
    pub stats: Stats,
    pub bus: B,
    /// PSCI: an `hvc` retired, with its arguments in x0..x3.
    pub host_call: bool,
    pub(crate) ram_ptr: *mut u8,
    pub(crate) ram_len: u64,
    pub(crate) ram_base: u64,
    pub(crate) shared: bool,
    pub(crate) blocks: Vec<Block>,
    /// Per RAM page: 0 while no code was decoded from it, else a count that invalidations advance.
    pub(crate) page_gen: Vec<u32>,
    pub(crate) jit: crate::jit::Jit,
    /// `time` ticks per this many instructions; 0: `h.time` is brought up to date by the embedder.
    pub instr_per_tick: u64,
    /// Reads the current time for an embedder with a real clock.
    pub clock: Option<Box<dyn Fn() -> u64>>,
}

impl<B: Bus> Cpu<B> {
    /// Where in `blocks` the block at `pa` goes.
    pub(crate) fn slot_of(&self, pa: u64) -> usize {
        ((pa >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - self.blocks.len().trailing_zeros())) as usize
    }

    pub fn new(bus: B) -> Self {
        Self::with_blocks(bus, BLOCKS)
    }

    /// One of several cores that run at once.
    pub fn new_of_many(bus: B) -> Self {
        Self::with_blocks(bus, BLOCKS_OF_MANY)
    }

    fn with_blocks(mut bus: B, n: usize) -> Self {
        let (ram_ptr, len, ram_base) = bus.ram();
        let shared = bus.shared();
        let blocks = (0..n).map(|_| Block { pa: u64::MAX, gen: 0, hot: 0, slot: 0, queued: false, ops: Box::new([]) }).collect();
        Self {
            h: Core::new(0),
            stats: Stats::default(),
            bus,
            host_call: false,
            ram_ptr,
            ram_len: len as u64,
            ram_base,
            shared,
            blocks,
            page_gen: vec![0; len >> 12],
            jit: crate::jit::Jit::new(),
            instr_per_tick: 10,
            clock: None,
        }
    }

    pub fn pc(&self) -> u64 {
        self.h.pc
    }

    /// Register `i` (31: the stack pointer; beyond: 0), for debugging and tests.
    pub fn reg(&self, i: usize) -> u64 {
        self.h.x[..32].get(i).copied().unwrap_or(0)
    }

    pub fn swap_core(&mut self, h: &mut Core) {
        std::mem::swap(&mut self.h, h);
        self.jit_check_era();
    }

    /// (live blocks, compiled ones, bytes): for telemetry.
    pub fn block_cache_usage(&self) -> (usize, usize, usize) {
        let mut u = (0, 0, self.blocks.len() * std::mem::size_of::<Block>());
        for b in self.blocks.iter().filter(|b| b.pa != u64::MAX) {
            u.0 += 1;
            u.1 += (b.slot != 0) as usize;
            u.2 += b.ops.len() * std::mem::size_of::<Op>();
        }
        u
    }

    /// Enter EL1 at `pc` with `x0`, MMU off, interrupts masked: how a boot loader or PSCI starts a core.
    pub fn reset(&mut self, pc: u64, x0: u64) {
        let (core, icount, time, time_at) = (self.h.core, self.h.icount, self.h.time, self.h.time_at);
        self.h = Core::new(core);
        (self.h.icount, self.h.time, self.h.time_at) = (icount, time, time_at);
        self.h.pc = pc;
        self.h.x[0] = x0;
    }

    /// Guest time (`cntvct`) right now.
    pub fn now(&self) -> u64 {
        if let Some(c) = &self.clock {
            return c();
        }
        self.h.time + (self.h.retired() - self.h.time_at) / self.instr_per_tick
    }

    /// Say what time it is; it advances from here with the instructions retired.
    pub fn set_time(&mut self, now: u64) {
        self.h.time = now;
        self.h.time_at = self.h.retired();
        self.timer_at(now);
    }

    /// Bring the timer's interrupt and the interrupt line up to date.
    pub(crate) fn update_timer(&mut self) {
        self.timer_at(self.now());
    }

    fn timer_at(&mut self, now: u64) {
        let level = self.h.timer_deadline().is_some_and(|d| now >= d);
        self.bus.set_ppi(self.h.core, PPI_VTIMER, level);
        self.h.irq = self.bus.irq_line(self.h.core);
    }

    pub fn refresh_irq(&mut self) {
        self.h.irq = self.bus.irq_line(self.h.core);
    }

    #[inline(always)]
    pub(crate) fn irq_ready(&self) -> bool {
        self.h.irq && self.h.daif & 0x80 == 0
    }

    // ---- running ----

    /// Run about `n` instructions (blocks are finished, so a few more) or until the core waits or
    /// makes a host call. Returns how many retired.
    pub fn run(&mut self, n: u32) -> u64 {
        self.begin(n);
        while self.h.left > 0 && !self.h.wfi && !self.host_call {
            if self.irq_ready() {
                self.take_irq();
            }
            self.block_once(true);
        }
        self.end()
    }

    /// Run exactly `n` instructions in the interpreter, unless the core waits or makes a host call: the reference
    /// that compiled code is compared with.
    pub fn run_exact(&mut self, n: u32) -> u64 {
        self.begin(n);
        while self.h.left > 0 && !self.h.wfi && !self.host_call {
            if self.irq_ready() {
                self.take_irq();
            }
            self.block_once(false);
        }
        self.end()
    }

    fn begin(&mut self, n: u32) {
        self.h.slice = n as i32;
        self.h.left = n as i32;
    }

    fn end(&mut self) -> u64 {
        let did = (self.h.slice - self.h.left) as u64;
        self.h.icount += did;
        self.h.slice = 0;
        self.h.left = 0;
        did
    }

    /// The block at the pc: its index in `blocks`.
    #[inline(always)]
    pub(crate) fn find_block(&mut self) -> R<usize> {
        let pc = self.h.pc;
        let e = &self.h.tlb.bc[(pc >> 2) as usize & (crate::mem::JC - 1)];
        if e.tag == pc ^ self.h.jmix {
            let b = &self.blocks[e.blk as usize];
            if b.pa == e.pa {
                return Ok(e.blk as usize);
            }
        }
        self.find_block_slow()
    }

    #[inline(never)]
    fn find_block_slow(&mut self) -> R<usize> {
        let pc = self.h.pc;
        if pc & 3 != 0 {
            return Err(Exc { esr: 0x22 << 26 | 1 << 25, far: Some(pc) });
        }
        let pa = self.fetch_pa(pc)?;
        let i = self.slot_of(pa);
        let page = (pa.wrapping_sub(self.ram_base) >> 12) as usize;
        if page >= self.page_gen.len() {
            // Running from a device: nothing sensible does.
            return Err(Exc { esr: (0x20 + self.h.el as u64) << 26 | 1 << 25 | 0x10, far: Some(pc) });
        }
        if self.page_gen[page] == 0 {
            self.page_gen[page] = 1;
        }
        let gen = self.page_gen[page];
        let b = &self.blocks[i];
        if b.pa != pa || (b.gen != gen && !self.still_good(i)) {
            self.build(i, pa);
        }
        self.blocks[i].gen = gen;
        let tag = pc ^ self.h.jmix;
        self.h.tlb.bc[(pc >> 2) as usize & (crate::mem::JC - 1)] = crate::mem::Bc { tag, pa, blk: i as u32 };
        self.h.tlb.note_exec(pc);
        Ok(i)
    }

    pub(crate) fn code_word(&self, pa: u64) -> u32 {
        debug_assert!(pa - self.ram_base < self.ram_len);
        unsafe { (self.ram_ptr.add((pa - self.ram_base) as usize) as *const u32).read_unaligned() }
    }

    /// Whether memory still holds what a block (and the compiled code that starts there) was made from.
    fn still_good(&self, i: usize) -> bool {
        let b = &self.blocks[i];
        b.ops.iter().enumerate().all(|(k, o)| self.code_word(b.pa + 4 * k as u64) == o.inst) && (b.slot == 0 || self.jit_still_good(b.slot))
    }

    pub(crate) fn decode_block(&mut self, pa: u64) -> Box<[Op]> {
        let mut ops = Vec::with_capacity(16);
        let mut at = pa;
        loop {
            let o = decode(self.code_word(at));
            ops.push(o);
            at += 4;
            if o.ends_block() || ops.len() == MAX_OPS || at & 0xfff == 0 {
                break;
            }
        }
        ops.into_boxed_slice()
    }

    fn build(&mut self, i: usize, pa: u64) {
        self.stats.decodes += 1;
        let ops = self.decode_block(pa);
        // A compiled region outlives the eviction of the block it starts with.
        let slot = self.jit_region_at(pa);
        self.blocks[i] = Block { pa, gen: 0, hot: 0, slot, queued: false, ops };
    }

    fn block_once(&mut self, free: bool) {
        let i = match self.find_block() {
            Ok(i) => i,
            Err(e) => return self.take_sync(e),
        };
        if self.jit.enabled && free {
            let b = &mut self.blocks[i];
            if b.slot != 0 {
                let slot = b.slot;
                return self.jit_enter(slot);
            }
            if !b.queued {
                b.hot += 1;
                if b.hot >= self.jit.threshold {
                    self.jit_queue(i);
                    if self.blocks[i].slot != 0 {
                        let slot = self.blocks[i].slot;
                        return self.jit_enter(slot);
                    }
                }
            }
        }
        // SAFETY: `ops` is not touched while the block runs: blocks are replaced only by `build`, from
        // `find_block`. (Invalidations only advance page generations.)
        let ops: &[Op] = unsafe { &*(&*self.blocks[i].ops as *const [Op]) };
        let ops = if free || ops.len() <= self.h.left as usize { ops } else { &ops[..self.h.left as usize] };
        self.interpret(ops);
    }

    // ---- exceptions ----

    pub(crate) fn pstate(&self) -> u64 {
        self.h.nzcv() | self.h.daif | (self.h.el as u64) << 2 | self.h.spsel as u64
    }

    pub(crate) fn set_el(&mut self, el: u8, spsel: bool) {
        let h = &mut self.h;
        let bank = |el: u8, s: bool| el == 1 && s;
        if bank(h.el, h.spsel) != bank(el, spsel) {
            if bank(h.el, h.spsel) {
                h.s.sp_el1 = std::mem::replace(&mut h.x[31], h.s.sp_el0);
            } else {
                h.s.sp_el0 = std::mem::replace(&mut h.x[31], h.s.sp_el1);
            }
        }
        h.el = el;
        h.spsel = spsel;
        h.select_context();
    }

    fn enter_el1(&mut self, kind: u64) {
        let h = &self.h;
        let from = if h.el == 0 { 0x400 } else if h.spsel { 0x200 } else { 0 };
        self.h.s.spsr = self.pstate();
        self.h.s.elr = self.h.pc;
        self.set_el(1, true);
        self.h.daif = 0x3c0;
        self.h.pc = self.h.s.vbar + from + kind;
    }

    pub(crate) fn take_sync(&mut self, e: Exc) {
        self.stats.exceptions += 1;
        self.h.left -= 1; // so that a fault loop still ends the slice
        let mut esr = e.esr;
        // Aborts and misaligned pc are written for EL1; from EL0 the class is one less.
        let ec = esr >> 26;
        if self.h.el == 0 && (ec == 0x21 || ec == 0x25) {
            esr -= 1 << 26;
        }
        if let Some(far) = e.far {
            self.h.s.far = far;
        }
        self.h.s.esr = esr;
        self.enter_el1(0);
    }

    fn take_irq(&mut self) {
        self.stats.interrupts += 1;
        self.enter_el1(0x80);
    }

    pub(crate) fn eret(&mut self) {
        let spsr = self.h.s.spsr;
        let pc = self.h.s.elr;
        self.h.set_nzcv(spsr);
        self.h.daif = spsr & 0x3c0;
        self.h.mon = None;
        self.set_el((spsr >> 2 & 3).min(1) as u8, spsr & 1 != 0);
        self.h.pc = pc;
    }

    /// Whether an op's kind is one the block loop must stop at early when an interrupt became deliverable.
    #[inline(always)]
    pub(crate) fn after_sys(&self, k: K) -> bool {
        k == K::Sys && self.irq_ready()
    }
}
