//! Decoded-block cache.
//!
//! A block is a run of instructions on one physical page, expanded from RVC
//! and ready to execute without fetching or translating again. Blocks are
//! keyed by physical address, so the same code mapped at two virtual
//! addresses shares one block; every op is position independent because
//! `execute` reads the pc from the hart.
//!
//! A block ends after any instruction that can redirect control or change
//! machine state the next instruction depends on (jumps, SYSTEM, FENCE), at
//! the end of the page, or at `MAX_OPS`. Not-taken branches stay inside the
//! block; a taken one simply leaves it early.
//!
//! Coherency follows the architecture: stores to code (or DMA into it) are
//! not seen until `fence.i`, which drops every block. Interrupts are checked
//! when `step_block` is entered, not between the blocks it chains, so delivery
//! can be up to `max` instructions later than with `step`, which the spec allows.

use crate::bus::Bus;
use crate::cpu::{Access, Cpu};
use crate::rvc;

pub(crate) const MAX_OPS: usize = 32;
pub(crate) const BLOCKS: usize = 32768;

/// Op kinds with a dedicated fast path; everything else is `SLOW` and goes
/// through `Cpu::execute`. Branches and stores have `rd == 0` so the common
/// write-back (to x0, then x0 is zeroed) is harmless.
pub(crate) mod k {
    pub const SLOW: u8 = 0;
    pub const ADDI: u8 = 1;
    pub const SLTI: u8 = 2;
    pub const SLTIU: u8 = 3;
    pub const XORI: u8 = 4;
    pub const ORI: u8 = 5;
    pub const ANDI: u8 = 6;
    pub const SLLI: u8 = 7;
    pub const SRLI: u8 = 8;
    pub const SRAI: u8 = 9;
    pub const ADDIW: u8 = 10;
    pub const SLLIW: u8 = 11;
    pub const SRLIW: u8 = 12;
    pub const SRAIW: u8 = 13;
    pub const ADD: u8 = 14;
    pub const SUB: u8 = 15;
    pub const SLL: u8 = 16;
    pub const SLT: u8 = 17;
    pub const SLTU: u8 = 18;
    pub const XOR: u8 = 19;
    pub const SRL: u8 = 20;
    pub const SRA: u8 = 21;
    pub const OR: u8 = 22;
    pub const AND: u8 = 23;
    pub const MUL: u8 = 24;
    pub const ADDW: u8 = 25;
    pub const SUBW: u8 = 26;
    pub const SLLW: u8 = 27;
    pub const SRLW: u8 = 28;
    pub const SRAW: u8 = 29;
    pub const MULW: u8 = 30;
    pub const LUI: u8 = 31;
    pub const AUIPC: u8 = 32;
    pub const LB: u8 = 33;
    pub const LH: u8 = 34;
    pub const LW: u8 = 35;
    pub const LD: u8 = 36;
    pub const LBU: u8 = 37;
    pub const LHU: u8 = 38;
    pub const LWU: u8 = 39;
    pub const SB: u8 = 40;
    pub const SH: u8 = 41;
    pub const SW: u8 = 42;
    pub const SD: u8 = 43;
    pub const BEQ: u8 = 44;
    pub const BNE: u8 = 45;
    pub const BLT: u8 = 46;
    pub const BGE: u8 = 47;
    pub const BLTU: u8 = 48;
    pub const BGEU: u8 = 49;
    pub const JAL: u8 = 50;
    pub const JALR: u8 = 51;
    /// A floating-point instruction. The JIT compiles it as a call into the emulator; the block
    /// interpreter runs it like a slow op. `rs1` is its integer source register and `rd` its
    /// integer destination, or 0 (the F registers live in the `Cpu`, outside compiled code).
    pub const FP: u8 = 52;
    /// An instruction that straddles the end of its page, as the first (and only) op of a block:
    /// it is fetched and executed afresh every time, since its second half is on another page.
    pub const STEP: u8 = 53;
}

#[derive(Clone, Copy)]
pub(crate) struct Op {
    pub kind: u8,
    pub rd: u8,
    pub rs1: u8,
    pub rs2: u8,
    pub len: u8,
    /// Register the interpreter writes: `rd`, or 32 (a slot nothing reads) for x0 and for ops with no
    /// result.
    pub dst: u8,
    /// Sign-extended immediate (I, S, B, U or J form depending on `kind`).
    pub imm: i32,
    /// The (RVC-expanded) 32-bit instruction, for the slow path.
    pub inst: u32,
    /// What the guest wrote, for `tval` of an illegal instruction.
    pub raw: u32,
}

const NOP: Op = Op { kind: k::SLOW, rd: 0, rs1: 0, rs2: 0, len: 0, dst: 32, imm: 0, inst: 0, raw: 0 };

fn predecode(inst: u32, raw: u32, len: u8) -> Op {
    let rd = ((inst >> 7) & 31) as u8;
    let f3 = (inst >> 12) & 7;
    let rs1 = ((inst >> 15) & 31) as u8;
    let rs2 = ((inst >> 20) & 31) as u8;
    let f7 = inst >> 25;
    let imm_i = (inst as i32) >> 20;
    let imm_s = (((inst as i32) >> 25) << 5) | ((inst >> 7) & 31) as i32;
    let imm_b = {
        let v = ((inst >> 31) & 1) << 12 | ((inst >> 7) & 1) << 11 | ((inst >> 25) & 0x3f) << 5 | ((inst >> 8) & 0xf) << 1;
        ((v as i32) << 19) >> 19
    };
    let imm_u = (inst & 0xffff_f000) as i32;
    let imm_j = {
        let v = ((inst >> 31) & 1) << 20 | ((inst >> 12) & 0xff) << 12 | ((inst >> 20) & 1) << 11 | ((inst >> 21) & 0x3ff) << 1;
        ((v as i32) << 11) >> 11
    };
    let sh = imm_i & 0x3f;
    let (kind, rd, imm) = match inst & 0x7f {
        0x07 | 0x27 if f3 == 2 || f3 == 3 => (k::FP, rd, 0),
        0x43 | 0x47 | 0x4b | 0x4f | 0x53 => (k::FP, rd, 0),
        0x37 => (k::LUI, rd, imm_u),
        0x17 => (k::AUIPC, rd, imm_u),
        0x6f => (k::JAL, rd, imm_j),
        0x67 if f3 == 0 => (k::JALR, rd, imm_i),
        0x63 => match f3 {
            0 => (k::BEQ, 0, imm_b),
            1 => (k::BNE, 0, imm_b),
            4 => (k::BLT, 0, imm_b),
            5 => (k::BGE, 0, imm_b),
            6 => (k::BLTU, 0, imm_b),
            7 => (k::BGEU, 0, imm_b),
            _ => (k::SLOW, 0, 0),
        },
        0x03 => match f3 {
            0 => (k::LB, rd, imm_i),
            1 => (k::LH, rd, imm_i),
            2 => (k::LW, rd, imm_i),
            3 => (k::LD, rd, imm_i),
            4 => (k::LBU, rd, imm_i),
            5 => (k::LHU, rd, imm_i),
            6 => (k::LWU, rd, imm_i),
            _ => (k::SLOW, 0, 0),
        },
        0x23 => match f3 {
            0 => (k::SB, 0, imm_s),
            1 => (k::SH, 0, imm_s),
            2 => (k::SW, 0, imm_s),
            3 => (k::SD, 0, imm_s),
            _ => (k::SLOW, 0, 0),
        },
        0x13 => match f3 {
            0 => (k::ADDI, rd, imm_i),
            1 if f7 >> 1 == 0 => (k::SLLI, rd, sh),
            2 => (k::SLTI, rd, imm_i),
            3 => (k::SLTIU, rd, imm_i),
            4 => (k::XORI, rd, imm_i),
            5 if f7 >> 1 == 0 => (k::SRLI, rd, sh),
            5 if f7 >> 1 == 0x10 => (k::SRAI, rd, sh),
            6 => (k::ORI, rd, imm_i),
            7 => (k::ANDI, rd, imm_i),
            _ => (k::SLOW, 0, 0),
        },
        0x1b => match (f3, f7) {
            (0, _) => (k::ADDIW, rd, imm_i),
            (1, 0) => (k::SLLIW, rd, imm_i & 0x1f),
            (5, 0) => (k::SRLIW, rd, imm_i & 0x1f),
            (5, 0x20) => (k::SRAIW, rd, imm_i & 0x1f),
            _ => (k::SLOW, 0, 0),
        },
        0x33 => match (f7, f3) {
            (0x00, 0) => (k::ADD, rd, 0),
            (0x20, 0) => (k::SUB, rd, 0),
            (0x00, 1) => (k::SLL, rd, 0),
            (0x00, 2) => (k::SLT, rd, 0),
            (0x00, 3) => (k::SLTU, rd, 0),
            (0x00, 4) => (k::XOR, rd, 0),
            (0x00, 5) => (k::SRL, rd, 0),
            (0x20, 5) => (k::SRA, rd, 0),
            (0x00, 6) => (k::OR, rd, 0),
            (0x00, 7) => (k::AND, rd, 0),
            (0x01, 0) => (k::MUL, rd, 0),
            _ => (k::SLOW, 0, 0),
        },
        0x3b => match (f7, f3) {
            (0x00, 0) => (k::ADDW, rd, 0),
            (0x20, 0) => (k::SUBW, rd, 0),
            (0x00, 1) => (k::SLLW, rd, 0),
            (0x00, 5) => (k::SRLW, rd, 0),
            (0x20, 5) => (k::SRAW, rd, 0),
            (0x01, 0) => (k::MULW, rd, 0),
            _ => (k::SLOW, 0, 0),
        },
        _ => (k::SLOW, 0, 0),
    };
    if kind == k::FP {
        // Which of rs1 and rd name integer registers, for the JIT to spill and reload.
        let f5 = inst >> 27;
        let op = inst & 0x7f;
        let reads = op == 0x07 || op == 0x27 || (op == 0x53 && (f5 == 0x1a || f5 == 0x1e));
        let writes = op == 0x53 && (f5 == 0x14 || f5 == 0x18 || f5 == 0x1c);
        let rd = if writes { rd } else { 0 };
        return Op { kind, rd, rs1: if reads { rs1 } else { 0 }, rs2: 0, len, dst: dst_of(rd), imm, inst, raw };
    }
    Op { kind, rd, rs1, rs2, len, dst: dst_of(rd), imm, inst, raw }
}

fn dst_of(rd: u8) -> u8 {
    if rd == 0 { 32 } else { rd }
}

/// The fields a block lookup and entry touch come first, so they share one cache line with each
/// other (the ops that follow are 768 bytes, and the cache is far bigger than the CPU's).
#[derive(Clone)]
#[repr(C)]
pub(crate) struct Block {
    pub gen: u32,
    pub n: u8,
    /// Leading ops the installed JIT code covers (0: none).
    pub jit_n: u8,
    /// Bytes of guest code those ops span.
    pub jit_bytes: u8,
    /// Handed to the host and not yet installed.
    pub queued: bool,
    /// Executions so far, until it is compiled.
    pub hot: u16,
    /// The compiled code spans other blocks too (so it is not kept across a flush).
    pub region: bool,
    pub pa: u64,
    /// Native build: address of the compiled code for the first `jit_n` ops ...
    pub native: usize,
    /// ... and the entry other compiled blocks jump to.
    pub chain: usize,
    pub ops: [Op; MAX_OPS],
}

pub(crate) struct BlockCache {
    pub gen: u32,
    pub blocks: Vec<Block>,
}

impl BlockCache {
    pub(crate) fn new() -> Self {
        let empty = Block { gen: 0, pa: 0, n: 0, ops: [NOP; MAX_OPS], hot: 0, region: false, jit_n: 0, jit_bytes: 0, queued: false, native: 0, chain: 0 };
        Self { gen: 1, blocks: vec![empty; BLOCKS] }
    }
    /// (live blocks, of which compiled, bytes the cache occupies)
    pub(crate) fn usage(&self) -> (usize, usize, usize) {
        let (mut live, mut compiled) = (0, 0);
        for b in self.blocks.iter().filter(|b| b.gen == self.gen) {
            live += 1;
            compiled += (b.jit_n != 0) as usize;
        }
        (live, compiled, self.blocks.len() * core::mem::size_of::<Block>())
    }
    /// Forget every block (O(1): the generation no longer matches).
    pub(crate) fn flush(&mut self) {
        self.gen = self.gen.wrapping_add(1);
        if self.gen == 0 {
            self.gen = 1;
            for b in &mut self.blocks {
                b.gen = 0;
            }
        }
    }
}

fn sext32(v: u32) -> u64 {
    v as i32 as i64 as u64
}

fn ends_block(inst: u32) -> bool {
    matches!(inst & 0x7f, 0x6f | 0x67 | 0x73 | 0x0f)
}

/// Multiplicative hashing: XORing the page number into the offset made blocks of different pages
/// evict each other, losing their hit counts and compiled code.
pub(crate) fn slot(pa: u64) -> usize {
    ((pa >> 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - BLOCKS.trailing_zeros())) as usize
}

impl<B: Bus> Cpu<B> {
    /// Run up to `max` instructions (at least one) and return how many retired;
    /// a trap or interrupt counts as one. Equivalent to calling `step` that
    /// many times, apart from interrupt latency (see the module docs).
    pub fn step_block(&mut self, max: u64) -> u64 {
        if let Some(cause) = self.pending_interrupt() {
            self.take_trap(cause, 0, true);
            return 1;
        }
        let max = max.max(1);
        let mut total = 0;
        // Chain straight into the next block while the last op was a plain
        // branch or jump: nothing that could raise an interrupt has run, so
        // the check above still holds.
        loop {
            let (n, chain) = self.block_once(max - total);
            total += n;
            if !chain || total >= max {
                return total;
            }
        }
    }

    /// Run (the start of) the block at `pc`. The flag says whether the caller
    /// may carry straight on with the next block.
    fn block_once(&mut self, max: u64) -> (u64, bool) {
        let pc = self.pc;
        if pc & 1 != 0 {
            self.step_exec();
            return (1, false);
        }
        let tag = (pc >> 12) << 2 | self.prv as u64;
        let pa = if tag == self.tlb.fetch_tag {
            self.tlb.fetch_page | (pc & 0xfff)
        } else {
            match self.translate(pc, Access::Fetch) {
                Ok(pa) => {
                    self.tlb.fetch_tag = tag;
                    self.tlb.fetch_page = pa & !0xfff;
                    pa
                }
                Err(e) => {
                    self.take_trap(e.cause, e.tval, false);
                    return (1, false);
                }
            }
        };
        let idx = slot(pa);
        let b = &self.blocks.blocks[idx];
        if b.gen != self.blocks.gen || b.pa != pa {
            self.build_block(idx, pa);
        }
        let n = self.blocks.blocks[idx].n as u64;
        if n == 0 {
            // Illegal or page-straddling first instruction, or not RAM: the plain path handles it.
            self.step_exec();
            return (1, false);
        }
        let limit = n.min(max) as usize;
        let mut pc = self.pc;
        let mut i = 0usize;
        if self.jit.enabled {
            let blk = &mut self.blocks.blocks[idx];
            if blk.jit_n != 0 {
                // Only run compiled code for a whole prefix, so budgets behave as in the interpreter.
                if max >= blk.jit_n as u64 {
                    let jn = blk.jit_n as usize;
                    let ret = self.jit_run(idx, pc, max) as usize;
                    self.csr.instret = self.csr.instret.wrapping_add(ret as u64);
                    self.stats.jit_entries += 1;
                    self.stats.jit_instr += ret as u64;
                    if self.jit.fault != 0 {
                        self.jit.fault = 0;
                        let e = self.jit.exc;
                        self.instret_written = false;
                        self.take_trap(e.cause, e.tval, false);
                        return (ret as u64 + 1, false);
                    }
                    if std::mem::take(&mut self.jit.declined) {
                        // A compiled page-straddler that would not run itself: the interpreter does.
                        self.jit.nochain = false;
                        self.step_exec();
                        return (ret as u64 + 1, false);
                    }
                    let nochain = std::mem::take(&mut self.jit.nochain);
                    // Carry on in the interpreter only if the compiled part ran exactly once, start to
                    // end. A taken branch out of it, or a loop that went round, leaves it elsewhere.
                    if ret != jn || jn == n as usize || self.pc != pc.wrapping_add(self.blocks.blocks[idx].jit_bytes as u64) {
                        return (ret as u64, !nochain);
                    }
                    // Compiled prefix ran to its end: the interpreter carries on.
                    i = jn;
                    pc = self.pc;
                }
            } else if !blk.queued {
                blk.hot = blk.hot.saturating_add(1);
                if blk.hot >= self.jit.threshold {
                    self.jit_queue(idx);
                }
            }
        }
        // The loop below counts a retired instruction by advancing `i`: `instret` is brought up to date
        // (by `i - flushed`) whenever the loop is left or something needs it exact.
        let mut flushed = i;
        // `i` just after the last slow op, if that is the op the loop ends on (no chaining then).
        let mut slow_end = usize::MAX;
        // SAFETY: `blocks` is never resized, `idx` is in range, `i < limit <= n <= MAX_OPS`, and nothing
        // rebuilds this slot until the loop is left (`build_block` runs only on entry).
        let ops = self.blocks.blocks[idx].ops.as_ptr();
        macro_rules! leave {
            ($chain:expr) => {{
                self.pc = pc;
                self.csr.instret = self.csr.instret.wrapping_add((i - flushed) as u64);
                return (i as u64, $chain);
            }};
        }
        macro_rules! trap {
            ($e:expr) => {{
                let e = $e;
                self.pc = pc;
                self.csr.instret = self.csr.instret.wrapping_add((i - flushed) as u64);
                self.instret_written = false;
                self.take_trap(e.cause, e.tval, false);
                return (i as u64 + 1, false);
            }};
        }
        while i < limit {
            let op = unsafe { &*ops.add(i) };
            macro_rules! rs1 {
                () => {
                    self.regs[op.rs1 as usize & 31]
                };
            }
            macro_rules! rs2 {
                () => {
                    self.regs[op.rs2 as usize & 31]
                };
            }
            macro_rules! imm {
                () => {
                    op.imm as i64 as u64
                };
            }
            macro_rules! load {
                ($n:literal, $conv:expr) => {{
                    let addr = rs1!().wrapping_add(imm!());
                    match self.load_fast::<$n>(addr) {
                        Ok(x) => $conv(x),
                        Err(e) => trap!(e),
                    }
                }};
            }
            macro_rules! store {
                ($n:literal) => {{
                    let addr = rs1!().wrapping_add(imm!());
                    if let Err(e) = self.store_fast::<$n>(addr, rs2!()) {
                        trap!(e);
                    }
                    0
                }};
            }
            let next = pc.wrapping_add(op.len as u64);
            // Finish an op that falls through: write its result (to `dst`, a scratch slot for x0)
            // and move on.
            macro_rules! done {
                ($v:expr) => {{
                    let v: u64 = $v;
                    debug_assert!((op.dst as usize) < self.regs.len());
                    unsafe { *self.regs.get_unchecked_mut(op.dst as usize) = v };
                    i += 1;
                    pc = next;
                    continue;
                }};
            }
            macro_rules! branch {
                ($cond:expr) => {{
                    i += 1;
                    if $cond {
                        pc = pc.wrapping_add(imm!());
                        leave!(true);
                    }
                    pc = next;
                    continue;
                }};
            }
            match op.kind {
                k::ADDI => done!(rs1!().wrapping_add(imm!())),
                k::SLTI => done!(((rs1!() as i64) < imm!() as i64) as u64),
                k::SLTIU => done!((rs1!() < imm!()) as u64),
                k::XORI => done!(rs1!() ^ imm!()),
                k::ORI => done!(rs1!() | imm!()),
                k::ANDI => done!(rs1!() & imm!()),
                k::SLLI => done!(rs1!() << (imm!() & 63)),
                k::SRLI => done!(rs1!() >> (imm!() & 63)),
                k::SRAI => done!(((rs1!() as i64) >> (imm!() & 63)) as u64),
                k::ADDIW => done!(sext32((rs1!() as u32).wrapping_add(imm!() as u32))),
                k::SLLIW => done!(sext32((rs1!() as u32) << (imm!() & 31))),
                k::SRLIW => done!(sext32((rs1!() as u32) >> (imm!() & 31))),
                k::SRAIW => done!(sext32(((rs1!() as i32) >> (imm!() & 31)) as u32)),
                k::ADD => done!(rs1!().wrapping_add(rs2!())),
                k::SUB => done!(rs1!().wrapping_sub(rs2!())),
                k::SLL => done!(rs1!() << (rs2!() & 63)),
                k::SLT => done!(((rs1!() as i64) < (rs2!() as i64)) as u64),
                k::SLTU => done!((rs1!() < rs2!()) as u64),
                k::XOR => done!(rs1!() ^ rs2!()),
                k::SRL => done!(rs1!() >> (rs2!() & 63)),
                k::SRA => done!(((rs1!() as i64) >> (rs2!() & 63)) as u64),
                k::OR => done!(rs1!() | rs2!()),
                k::AND => done!(rs1!() & rs2!()),
                k::MUL => done!(rs1!().wrapping_mul(rs2!())),
                k::ADDW => done!(sext32((rs1!() as u32).wrapping_add(rs2!() as u32))),
                k::SUBW => done!(sext32((rs1!() as u32).wrapping_sub(rs2!() as u32))),
                k::SLLW => done!(sext32((rs1!() as u32) << (rs2!() & 31))),
                k::SRLW => done!(sext32((rs1!() as u32) >> (rs2!() & 31))),
                k::SRAW => done!(sext32(((rs1!() as i32) >> (rs2!() & 31)) as u32)),
                k::MULW => done!(sext32((rs1!() as u32).wrapping_mul(rs2!() as u32))),
                k::LUI => done!(imm!()),
                k::AUIPC => done!(pc.wrapping_add(imm!())),
                k::LB => done!(load!(1, |x: u64| x as i8 as i64 as u64)),
                k::LH => done!(load!(2, |x: u64| x as i16 as i64 as u64)),
                k::LW => done!(load!(4, |x: u64| x as i32 as i64 as u64)),
                k::LD => done!(load!(8, |x: u64| x)),
                k::LBU => done!(load!(1, |x: u64| x)),
                k::LHU => done!(load!(2, |x: u64| x)),
                k::LWU => done!(load!(4, |x: u64| x)),
                k::SB => done!(store!(1)),
                k::SH => done!(store!(2)),
                k::SW => done!(store!(4)),
                k::SD => done!(store!(8)),
                k::BEQ => branch!(rs1!() == rs2!()),
                k::BNE => branch!(rs1!() != rs2!()),
                k::BLT => branch!((rs1!() as i64) < (rs2!() as i64)),
                k::BGE => branch!((rs1!() as i64) >= (rs2!() as i64)),
                k::BLTU => branch!(rs1!() < rs2!()),
                k::BGEU => branch!(rs1!() >= rs2!()),
                k::JAL => {
                    self.regs[op.dst as usize] = next;
                    i += 1;
                    pc = pc.wrapping_add(imm!());
                    leave!(true);
                }
                k::JALR => {
                    let target = rs1!().wrapping_add(imm!()) & !1;
                    self.regs[op.dst as usize] = next;
                    i += 1;
                    pc = target;
                    leave!(true);
                }
                k::STEP => {
                    self.pc = pc;
                    self.csr.instret = self.csr.instret.wrapping_add((i - flushed) as u64);
                    self.step_exec();
                    return (i as u64 + 1, false);
                }
                _ => {
                    // Anything else: the full interpreter, with state made exact first.
                    self.pc = pc;
                    self.csr.instret = self.csr.instret.wrapping_add((i - flushed) as u64);
                    if !self.slow_op(op) {
                        return (i as u64 + 1, false);
                    }
                    i += 1;
                    flushed = i;
                    slow_end = i;
                    pc = self.pc;
                    if pc != next {
                        return (i as u64, false);
                    }
                    continue;
                }
            }
        }
        leave!(slow_end != i)
    }

    /// Run one op the fast paths do not cover, through the full interpreter, once `pc` and `instret`
    /// are exact. False if it trapped (the trap has been taken and counted as one instruction).
    #[inline(never)]
    fn slow_op(&mut self, op: &Op) -> bool {
        match self.execute(op.inst, op.raw, op.len as u64) {
            Ok(()) => {
                if !std::mem::take(&mut self.instret_written) {
                    self.csr.instret = self.csr.instret.wrapping_add(1);
                }
                true
            }
            Err(e) => {
                self.instret_written = false;
                self.take_trap(e.cause, e.tval, false);
                false
            }
        }
    }

    fn build_block(&mut self, idx: usize, pa: u64) {
        let base = pa & !0xfff;
        let mut off = (pa & 0xfff) as usize;
        let mut ops = [NOP; MAX_OPS];
        let mut n = 0;
        while n < MAX_OPS && off < 0x1000 {
            let word = if off <= 0xffc {
                self.bus.load(base | off as u64, 4)
            } else {
                self.bus.load(base | off as u64, 2)
            };
            let Ok(word) = word else { break };
            let lo = word as u32;
            let op = if lo & 3 != 3 {
                match rvc::expand(lo as u16) {
                    Some(inst) => predecode(inst, lo & 0xffff, 2),
                    None => break,
                }
            } else if off <= 0xffc {
                predecode(lo, lo, 4)
            } else {
                if n == 0 {
                    // Straddles the page: fetched and run the plain way, as a block of its own.
                    ops[0] = Op { kind: k::STEP, rd: 0, rs1: 0, rs2: 0, len: 4, dst: 32, imm: 0, inst: 0, raw: 0 };
                    n = 1;
                }
                break;
            };
            ops[n] = op;
            n += 1;
            off += op.len as usize;
            if ends_block(op.inst) {
                break;
            }
        }
        self.stats.decodes += 1;
        let b = &mut self.blocks.blocks[idx];
        // A fence.i drops every block, but most of the code behind them has not changed (Linux
        // fences whenever it maps an executable page). The wasm JIT cannot cheaply recompile, so
        // keep the compiled code of a block that decodes to exactly what it was.
        #[cfg(any(target_arch = "wasm32", target_arch = "wasm64"))]
        let keep = b.pa == pa && b.n as usize == n && b.jit_n != 0 && !b.region && !b.queued && b.ops[..n].iter().zip(&ops[..n]).all(|(a, c)| a.inst == c.inst && a.raw == c.raw && a.len == c.len);
        #[cfg(not(any(target_arch = "wasm32", target_arch = "wasm64")))]
        let keep = false;
        b.gen = self.blocks.gen;
        b.pa = pa;
        b.n = n as u8;
        b.ops = ops;
        b.hot = 0;
        if !keep {
            b.jit_n = 0;
        }
        b.queued = false;
    }
}
