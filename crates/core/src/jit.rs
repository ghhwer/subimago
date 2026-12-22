//! Block JIT for the browser build.
//!
//! WebAssembly cannot patch its own code, so the emulator never executes
//! generated code itself. It *writes* a small wasm module for a hot block into
//! an outbox; the host (JS) compiles it between `run()` slices and stores the
//! resulting function in the emulator's exported function table at a slot the
//! emulator picked. From then on `block_once` calls that slot with
//! `call_indirect` (a plain function pointer on wasm32).
//!
//! A compiled function has the type `(cpu: i64, pc: i64) -> i32` (the cpu pointer is widened so the
//! wasm32 and wasm64 builds share one signature). It works on
//! the hart's register file in the shared linear memory, keeps registers in wasm
//! locals while it runs, writes back on every exit, and returns how many ops it
//! retired. Memory accesses call the emulator's own helpers (so the MMU, MMIO
//! and faults behave exactly as in the interpreter). A fault is reported
//! through `Jit::fault`; `pc` is left at the faulting op.
//!
//! The code is position independent (pc arrives as an argument), so one
//! compiled block serves every virtual alias of its physical page.
//!
//! Only the "fast" op kinds are compiled, and only up to the first slow one;
//! the interpreter carries on from there.

use crate::block::{k, Op};
use crate::cpu::Exception;

/// Hits before a block is compiled.
pub(crate) const THRESHOLD: u16 = 1000;
/// Most guest ops compiled into one function.
#[cfg(any(target_arch = "wasm32", target_arch = "wasm64"))]
const REGION_OPS: usize = 160;

/// A block waiting for the host to install it.
pub(crate) struct Pending {
    pub idx: usize,
    pub pa: u64,
    pub gen: u32,
    pub n: u8,
    /// Bytes of guest code the compiled prefix covers.
    pub bytes: u8,
    /// Compiled together with other blocks.
    pub region: bool,
}

pub(crate) struct Jit {
    pub enabled: bool,
    /// First table slot reserved for blocks; block `idx` uses `base + idx`.
    pub base: usize,
    /// Set by the memory helpers when an access faulted.
    pub fault: u32,
    pub exc: Exception,
    /// `idx: u32, len: u32, wasm bytes` records for the host to install.
    pub outbox: Vec<u8>,
    pub pending: Vec<Pending>,
    /// Hits before a block is queued for compilation.
    pub threshold: u16,
    /// Most blocks compiled into one function (1: never).
    pub region: usize,
    /// A compiled page-straddler left its instruction to the interpreter, or ended in a state the
    /// interpreter must look at first (a trap, an interrupt): see `Cpu::jit_step`.
    pub declined: bool,
    pub nochain: bool,
    /// Compiled blocks tail-call each other (the host supports it: see `jit_set_chain`).
    pub chain: bool,
    /// Translation state handed to compiled code, refreshed before every call.
    pub ctx: u64,
    pub tlb: u64,
    pub ram_ptr: u64,
    pub ram_len: u64,
    pub ram_base: u64,
    /// Native build: where compiled blocks live.
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    pub arena: Option<crate::x64::Arena>,
    /// Jump cells waiting for the block at this physical address to be compiled.
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    pub links: std::collections::HashMap<u64, Vec<usize>>,
}

impl Jit {
    pub(crate) fn new() -> Self {
        Self { enabled: false, base: 0, fault: 0, exc: Exception { cause: 0, tval: 0 }, outbox: Vec::new(), pending: Vec::new(), threshold: THRESHOLD, region: 8, declined: false, nochain: false, chain: false, ctx: 0, tlb: 0, ram_ptr: 0, ram_len: 0, ram_base: 0, #[cfg(all(target_arch = "x86_64", target_os = "linux"))] arena: None, #[cfg(all(target_arch = "x86_64", target_os = "linux"))] links: Default::default() }
    }
}

/// Byte offsets of the hart state the generated code touches, from the `Cpu` pointer.
pub(crate) struct Offsets {
    /// Block cache, for compiled code that checks the block it is about to tail-call: where the
    /// blocks are, how big one is, where the cache's generation lives in the `Cpu`, and the first
    /// function-table slot (block `idx` has slot `slot_base + idx`).
    pub blocks: u64,
    pub block_size: u64,
    pub cur_gen: u32,
    pub slot_base: u64,
    pub regs: u32,
    pub pc: u32,
    pub fault: u32,
    /// The per-call translation state (`Jit::run`): context, TLB, RAM.
    pub ctx: u32,
    pub tlb: u32,
    pub ram_ptr: u32,
    pub ram_len: u32,
    pub ram_base: u32,
}

/// How many leading ops of `ops` can be compiled.
pub(crate) fn compilable_prefix(ops: &[Op]) -> usize {
    // The native x86-64 JIT does not compile floating point (yet); the wasm one calls the emulator.
    let native = cfg!(not(any(target_arch = "wasm32", target_arch = "wasm64")));
    ops.iter().position(|o| o.kind == k::SLOW || (native && (o.kind == k::FP || o.kind == k::STEP))).unwrap_or(ops.len())
}

// ---- wasm encoding ----

fn uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        if done {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    uleb(out, body.len() as u64);
    out.extend_from_slice(body);
}

fn name(out: &mut Vec<u8>, s: &str) {
    uleb(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

// opcodes
const BLOCK: u8 = 0x02;
const IF: u8 = 0x04;
const END: u8 = 0x0b;
const BR: u8 = 0x0c;
const CALL: u8 = 0x10;
const LOCAL_GET: u8 = 0x20;
const LOCAL_SET: u8 = 0x21;
const I32_LOAD: u8 = 0x28;
const I64_LOAD: u8 = 0x29;
const I64_STORE: u8 = 0x37;
const I32_CONST: u8 = 0x41;
const I64_CONST: u8 = 0x42;
const I64_LT_S: u8 = 0x53;
const I64_LT_U: u8 = 0x54;
const I64_GE_S: u8 = 0x59;
const I64_GE_U: u8 = 0x5a;
const I64_EQ: u8 = 0x51;
const I64_NE: u8 = 0x52;
const I32_ADD: u8 = 0x6a;
const I32_SUB: u8 = 0x6b;
const I32_MUL: u8 = 0x6c;
const I32_SHL: u8 = 0x74;
const I32_SHR_S: u8 = 0x75;
const I32_SHR_U: u8 = 0x76;
const I64_ADD: u8 = 0x7c;
const I64_SUB: u8 = 0x7d;
const I64_MUL: u8 = 0x7e;
const I64_AND: u8 = 0x83;
const I64_OR: u8 = 0x84;
const I64_XOR: u8 = 0x85;
const I64_SHL: u8 = 0x86;
const I64_SHR_S: u8 = 0x87;
const I64_SHR_U: u8 = 0x88;
const I32_WRAP: u8 = 0xa7;
const I64_EXT_I32_S: u8 = 0xac;
const I64_EXT_I32_U: u8 = 0xad;
const I64_EXT8_S: u8 = 0xc2;
const I64_EXT16_S: u8 = 0xc3;
const I64_EXT32_S: u8 = 0xc4;

// More opcodes.
const LOOP: u8 = 0x03;
const ELSE: u8 = 0x05;
const BR_IF: u8 = 0x0d;
const BR_TABLE: u8 = 0x0e;
const I64_LOAD8_U: u8 = 0x31;
const I64_LOAD16_U: u8 = 0x33;
const I64_LOAD32_U: u8 = 0x35;
const I64_STORE8: u8 = 0x3c;
const I64_STORE16: u8 = 0x3d;
const I64_STORE32: u8 = 0x3e;
const I32_EQZ: u8 = 0x45;
const I64_EQZ: u8 = 0x50;
const I32_LE_U: u8 = 0x4d;
const I32_GT_U: u8 = 0x4b;
const I32_EQ: u8 = 0x46;
const I32_NE: u8 = 0x47;
const I32_AND: u8 = 0x71;
const I32_LOAD8_U: u8 = 0x2d;
const RETURN: u8 = 0x0f;
const RETURN_CALL_INDIRECT: u8 = 0x13;

// Function indices: imports first.
const F_LD: u32 = 0;
const F_ST: u32 = 1;
const F_FP: u32 = 2;
const F_STEP: u32 = 3;

// Parameters of the compiled function: (cpu: i64, pc: i64, budget: i32, retired: i32) -> i32.
// `retired` is what the blocks that tail-called this one already retired (0 from the interpreter).
const L_CPU: u32 = 0;
const L_PC: u32 = 1;
const L_MAX: u32 = 2;
const L_RET0: u32 = 3;
// i64 scratch locals follow the parameters.
const L_NPC: u32 = 4; // where the block goes next
const L_TMP: u32 = 5; // a loaded value
const L_VA: u32 = 6; // guest virtual address of the access in flight
const L_PA: u32 = 7; // ... its translation (and the TLB entry address on the way)
const L_CTX: u32 = 8; // translation context for this call, -1: identity (see `Cpu::jit_run`)
const L_TLB: u32 = 9; // address of the software TLB
const L_RPTR: u32 = 10; // host address of guest RAM
const L_RLEN: u32 = 11; // its length
const L_RBASE: u32 = 12; // guest physical address it starts at
const L_LNK: u32 = 13; // chaining: 1 + index of the block a static exit leads to (0: not static)
const L_TPA: u32 = 14; // ... and the physical address it must have
const L_REG0: u32 = 15; // guest registers used by the block, in order

/// Generator state. `nest` counts the constructs (block/loop/if) currently open *inside* the
/// exit block, so a branch out of everything is `br nest`.
struct Gen<'a> {
    c: Vec<u8>,
    off: &'a Offsets,
    /// wasm local index of each guest register, if the block uses it.
    local: [Option<u32>; 32],
    written: [bool; 32],
    ret: u32,
    retired: u32,
    /// The host's linear memory is 64-bit (wasm64): addresses are i64, else i32.
    mem64: bool,
    nest: u32,
    loop_nest: u32,
    chain: bool,
    /// Offset of the block being compiled from the region's first, and its physical address.
    base: i64,
    cur_pa: u64,
    /// The local holding which block of the region runs next.
    state: u32,
    /// (physical address, op count) of each block of the region.
    region: Vec<(u64, usize)>,
}

impl Gen<'_> {
    fn op(&mut self, b: u8) {
        self.c.push(b);
    }
    fn get(&mut self, l: u32) {
        self.c.push(LOCAL_GET);
        uleb(&mut self.c, l as u64);
    }
    fn set(&mut self, l: u32) {
        self.c.push(LOCAL_SET);
        uleb(&mut self.c, l as u64);
    }
    fn i64c(&mut self, v: i64) {
        self.c.push(I64_CONST);
        sleb(&mut self.c, v);
    }
    fn i32c(&mut self, v: i32) {
        self.c.push(I32_CONST);
        sleb(&mut self.c, v as i64);
    }
    fn mem(&mut self, opcode: u8, offset: u32) {
        self.c.push(opcode);
        uleb(&mut self.c, 0); // alignment hint
        uleb(&mut self.c, offset as u64);
    }
    /// Open a block/loop/if (empty result); returns its nest level, for `br_to`.
    fn open(&mut self, op: u8) -> u32 {
        self.op(op);
        self.op(0x40);
        self.nest += 1;
        self.nest
    }
    fn close(&mut self) {
        self.op(END);
        self.nest -= 1;
    }
    /// Branch to the construct opened at `level` (its end, or its start for a loop).
    fn br_to(&mut self, level: u32) {
        self.op(BR);
        uleb(&mut self.c, (self.nest - level) as u64);
    }
    fn br_if_to(&mut self, level: u32) {
        self.op(BR_IF);
        uleb(&mut self.c, (self.nest - level) as u64);
    }
    /// Leave the block entirely (to the epilogue).
    fn br_exit(&mut self) {
        self.op(BR);
        uleb(&mut self.c, self.nest as u64);
    }
    /// The memory address form of the i64 on the stack.
    fn host(&mut self) {
        if !self.mem64 {
            self.op(I32_WRAP);
        }
    }
    /// The cpu pointer as a memory address.
    fn cpu_addr(&mut self) {
        self.get(L_CPU);
        self.host();
    }
    fn reg(&mut self, r: u8) {
        if r == 0 {
            self.i64c(0);
        } else {
            let l = self.local[r as usize].unwrap();
            self.get(l);
        }
    }
    /// Store the i64 on the stack into guest register `rd` (dropped for x0).
    fn put(&mut self, rd: u8) {
        if rd == 0 {
            self.op(0x1a); // drop
        } else {
            let l = self.local[rd as usize].unwrap();
            self.written[rd as usize] = true;
            self.set(l);
        }
    }
    /// pc + `at` as an i64 on the stack.
    fn pc_plus(&mut self, at: i64) {
        self.get(L_PC);
        let at = at + self.base;
        if at != 0 {
            self.i64c(at);
            self.op(I64_ADD);
        }
    }
    /// ret = retired + n
    fn set_ret(&mut self, n: usize) {
        self.get(self.retired);
        self.i32c(n as i32);
        self.op(I32_ADD);
        self.set(self.ret);
    }
    /// npc = pc + at; ret = retired + n
    fn set_exit(&mut self, at: i64, n: usize) {
        self.pc_plus(at);
        self.set(L_NPC);
        self.set_ret(n);
    }
    /// The exit being made leads to the block at pc + `delta`: if that is on this block's page, note
    /// which block it must be, so the epilogue can tail-call it without asking the emulator.
    fn link(&mut self, pa: u64, delta: i64) {
        if !self.chain {
            return;
        }
        let o = (pa & 0xfff) as i64 + delta;
        if !(0..4096).contains(&o) {
            return;
        }
        let tpa = (pa & !0xfff) | o as u64;
        self.i64c(crate::block::slot(tpa) as i64 + 1);
        self.set(L_LNK);
        self.i64c(tpa as i64);
        self.set(L_TPA);
    }
    /// Leave through a static exit to the code at `rel` bytes from this block's start, having
    /// retired `done` ops of it: straight into the block that follows if the region has it, else
    /// out of the function (always a branch).
    fn to_static(&mut self, rel: i64, done: usize) {
        let o = (self.cur_pa & 0xfff) as i64 + rel;
        if self.region.len() > 1 && (0..4096).contains(&o) {
            let tpa = (self.cur_pa & !0xfff) | o as u64;
            if let Some(t) = self.region.iter().position(|r| r.0 == tpa) {
                let len = self.region[t].1;
                // retired += done; a whole pass over the target must fit in the budget
                self.get(self.retired);
                self.i32c(done as i32);
                self.op(I32_ADD);
                self.set(self.retired);
                self.get(self.retired);
                self.i32c(len as i32);
                self.op(I32_ADD);
                self.get(L_MAX);
                self.op(I32_GT_U);
                self.open(IF);
                self.get(L_PC);
                self.i64c(tpa as i64 - self.region[0].0 as i64);
                self.op(I64_ADD);
                self.set(L_NPC);
                self.get(self.retired);
                self.set(self.ret);
                self.br_exit();
                self.close();
                self.i32c(t as i32);
                self.set(self.state);
                self.br_to(1); // the dispatch loop
                return;
            }
        }
        self.set_exit(rel, done);
        self.link(self.cur_pa, rel);
        self.br_exit();
    }
    /// After a helper call: leave the block if it reported a fault.
    fn fault_check(&mut self, at: i64, n: usize) {
        self.cpu_addr();
        self.mem(I32_LOAD, self.off.fault);
        self.open(IF);
        self.set_exit(at, n);
        self.br_exit();
        self.close();
    }
    /// va = rs1 + imm
    fn set_va(&mut self, rs1: u8, imm: i32) {
        self.reg(rs1);
        if imm != 0 {
            self.i64c(imm as i64);
            self.op(I64_ADD);
        }
        self.set(L_VA);
    }

    /// A guest load or store of `size` bytes at `va` (already in `L_VA`). Aligned accesses that hit
    /// the software TLB and land in RAM are done inline; everything else (misaligned, TLB miss,
    /// MMIO, any fault) calls the emulator's helper. A load leaves the zero-extended value in `L_TMP`.
    fn mem_access(&mut self, store: Option<u8>, size: u32, at: i64, i: usize) {
        let kind: u32 = if store.is_some() { 2 } else { 1 };
        let done = self.open(BLOCK);
        let slow = self.open(BLOCK);
        // Misaligned: let the helper split it up.
        if size > 1 {
            self.get(L_VA);
            self.i64c(size as i64 - 1);
            self.op(I64_AND);
            self.op(I32_WRAP);
            self.br_if_to(slow);
        }
        // Translate: identity, or one probe of the direct-mapped TLB.
        self.get(L_CTX);
        self.i64c(-1);
        self.op(I64_EQ);
        self.open(IF);
        self.get(L_VA);
        self.set(L_PA);
        self.op(ELSE);
        // entry address = tlb + kind*4096 + ((va >> 12) & 255) * 16
        self.get(L_VA);
        self.i64c(12);
        self.op(I64_SHR_U);
        self.i64c(255);
        self.op(I64_AND);
        self.i64c(4);
        self.op(I64_SHL);
        self.get(L_TLB);
        self.op(I64_ADD);
        self.set(L_PA);
        // entry.tag == (va >> 12) << 4 | ctx ?
        self.get(L_PA);
        self.host();
        self.mem(I64_LOAD, kind * 4096);
        self.get(L_VA);
        self.i64c(12);
        self.op(I64_SHR_U);
        self.i64c(4);
        self.op(I64_SHL);
        self.get(L_CTX);
        self.op(I64_OR);
        self.op(I64_NE);
        self.br_if_to(slow);
        // pa = ppn << 12 | va & 0xfff
        self.get(L_PA);
        self.host();
        self.mem(I64_LOAD, kind * 4096 + 8);
        self.i64c(12);
        self.op(I64_SHL);
        self.get(L_VA);
        self.i64c(0xfff);
        self.op(I64_AND);
        self.op(I64_OR);
        self.set(L_PA);
        self.close(); // if/else
        // pa -> offset into RAM; must leave room for `size` bytes
        self.get(L_PA);
        self.get(L_RBASE);
        self.op(I64_SUB);
        self.set(L_PA);
        self.get(L_PA);
        self.get(L_RLEN);
        self.i64c(size as i64 - 1);
        self.op(I64_SUB);
        self.op(I64_LT_U);
        self.op(I32_EQZ);
        self.br_if_to(slow);
        // the access itself
        self.get(L_RPTR);
        self.get(L_PA);
        self.op(I64_ADD);
        self.host();
        match store {
            None => {
                self.mem(
                    match size {
                        1 => I64_LOAD8_U,
                        2 => I64_LOAD16_U,
                        4 => I64_LOAD32_U,
                        _ => I64_LOAD,
                    },
                    0,
                );
                self.set(L_TMP);
            }
            Some(rs2) => {
                self.reg(rs2);
                self.mem(
                    match size {
                        1 => I64_STORE8,
                        2 => I64_STORE16,
                        4 => I64_STORE32,
                        _ => I64_STORE,
                    },
                    0,
                );
            }
        }
        self.br_to(done);
        self.close(); // slow
        // Slow path: the helper does the full translation, MMIO and fault handling.
        self.get(L_CPU);
        self.get(L_VA);
        match store {
            None => {
                self.i32c(size as i32);
                self.call(F_LD);
                self.set(L_TMP);
            }
            Some(rs2) => {
                self.reg(rs2);
                self.i32c(size as i32);
                self.call(F_ST);
            }
        }
        self.fault_check(at, i);
        self.close(); // done
    }
    fn call(&mut self, f: u32) {
        self.op(CALL);
        uleb(&mut self.c, f as u64);
    }
}

fn reads_rs1(kind: u8) -> bool {
    !matches!(kind, k::LUI | k::AUIPC | k::JAL)
}
fn reads_rs2(kind: u8) -> bool {
    matches!(kind, k::ADD..=k::MULW | k::SB..=k::SD | k::BEQ..=k::BGEU)
}
fn is_mem(kind: u8) -> bool {
    matches!(kind, k::LB..=k::SD)
}

/// Compile `ops` (all non-slow) into a wasm module exporting `f: (i64, i64, i32) -> i32`.
///
/// The function runs the block, keeping guest registers in locals, and returns how many ops it
/// retired. If a conditional branch jumps back to the block's first op, that part becomes a wasm
/// loop that keeps going while a whole further pass fits in the budget (the third argument), so
/// instruction counts and interrupt timing stay those of the interpreter.
pub(crate) fn compile(blocks: &[(u64, Vec<Op>)], off: &Offsets, chain: bool) -> Vec<u8> {
    let ops: &[Op] = &blocks[0].1;
    let multi = blocks.len() > 1;
    // Which registers does the region touch?
    let mut used = [false; 32];
    for o in blocks.iter().flat_map(|b| b.1.iter()) {
        if reads_rs1(o.kind) {
            used[o.rs1 as usize & 31] = true;
        }
        if reads_rs2(o.kind) {
            used[o.rs2 as usize & 31] = true;
        }
        used[o.rd as usize & 31] = true;
    }
    used[0] = false;
    let mut g = Gen { c: Vec::new(), off, local: [None; 32], written: [false; 32], ret: 0, retired: 0, mem64: usize::BITS == 64, nest: 0, loop_nest: 0, chain, base: 0, state: 0, cur_pa: 0, region: blocks.iter().map(|b| (b.0, b.1.len())).collect() };
    let mut next_local = L_REG0;
    for r in 1..32 {
        if used[r] {
            g.local[r] = Some(next_local);
            next_local += 1;
        }
    }
    g.ret = next_local; // the i32 locals come last
    g.retired = next_local + 1;
    g.state = next_local + 2;

    // A block entered by a tail call from another one must fit what is left of the budget, as it
    // must when the interpreter chains; if not, hand the pc back and stop.
    if chain {
        g.get(L_RET0);
        g.i32c(ops.len() as i32);
        g.op(I32_ADD);
        g.get(L_MAX);
        g.op(I32_GT_U);
        g.open(IF);
        g.cpu_addr();
        g.get(L_PC);
        g.mem(I64_STORE, off.pc);
        g.get(L_RET0);
        g.op(RETURN);
        g.close();
    }
    // Passes already made by the blocks that led here count towards the total.
    g.get(L_RET0);
    g.set(g.retired);
    // Entry: bring the registers (and, if there is memory traffic, the translation state) in.
    for r in 1..32 {
        if let Some(l) = g.local[r] {
            g.cpu_addr();
            g.mem(I64_LOAD, off.regs + 8 * r as u32);
            g.set(l);
        }
    }
    let has_mem = blocks.iter().any(|b| b.1.iter().any(|o| is_mem(o.kind)));
    if has_mem || chain {
        for (local, field) in [(L_CTX, off.ctx), (L_TLB, off.tlb), (L_RPTR, off.ram_ptr), (L_RLEN, off.ram_len), (L_RBASE, off.ram_base)] {
            if !has_mem && (local == L_RPTR || local == L_RLEN || local == L_RBASE) {
                continue;
            }
            g.cpu_addr();
            g.mem(I64_LOAD, field);
            g.set(local);
        }
    }
    g.op(BLOCK); // the exit block: not counted in `nest`
    g.op(0x40);

    if multi {
        // Several blocks in one function: a loop that dispatches on `state`, one wasm block per
        // guest block, so a branch between them is a jump and the registers stay in locals.
        g.op(LOOP);
        g.op(0x40);
        for _ in blocks {
            g.op(BLOCK);
            g.op(0x40);
        }
        g.get(g.state);
        g.op(BR_TABLE);
        uleb(&mut g.c, blocks.len() as u64);
        for k in 0..blocks.len() {
            uleb(&mut g.c, k as u64);
        }
        uleb(&mut g.c, 0);
    }
    for (bk, (pa, ops)) in blocks.iter().enumerate() {
        let (pa, ops) = (*pa, ops.as_slice());
        let base_nest = if multi { (blocks.len() - bk) as u32 } else { 0 };
        if multi {
            g.op(END);
            g.nest = base_nest;
        }
        g.cur_pa = pa;
        g.base = pa as i64 - blocks[0].0 as i64;
        // Byte offset of each op from the start of the block, and the loop's back edge, if any.
        let mut ats = Vec::with_capacity(ops.len());
        let mut at = 0i64;
        for o in ops {
            ats.push(at);
            at += o.len as i64;
        }
        let total = at;
        let back = if multi { None } else { ops.iter().enumerate().position(|(i, o)| matches!(o.kind, k::BEQ..=k::BGEU) && ats[i] + o.imm as i64 == 0) };

        let mut ended = false;
        for (i, o) in ops.iter().enumerate() {
            let imm = o.imm;
            let len = o.len as i64;
            let at = ats[i];
            if i == 0 && back.is_some() {
                g.loop_nest = g.open(LOOP);
            }
            match o.kind {
                k::ADDI | k::SLTI | k::SLTIU | k::XORI | k::ORI | k::ANDI | k::SLLI | k::SRLI | k::SRAI => {
                    g.reg(o.rs1);
                    match o.kind {
                        k::SLLI | k::SRLI | k::SRAI => g.i64c((imm & 63) as i64),
                        _ => g.i64c(imm as i64),
                    }
                    match o.kind {
                        k::ADDI => g.op(I64_ADD),
                        k::SLTI => {
                            g.op(I64_LT_S);
                            g.op(I64_EXT_I32_U);
                        }
                        k::SLTIU => {
                            g.op(I64_LT_U);
                            g.op(I64_EXT_I32_U);
                        }
                        k::XORI => g.op(I64_XOR),
                        k::ORI => g.op(I64_OR),
                        k::ANDI => g.op(I64_AND),
                        k::SLLI => g.op(I64_SHL),
                        k::SRLI => g.op(I64_SHR_U),
                        _ => g.op(I64_SHR_S),
                    }
                    g.put(o.rd);
                }
                k::ADDIW | k::SLLIW | k::SRLIW | k::SRAIW => {
                    g.reg(o.rs1);
                    g.op(I32_WRAP);
                    g.i32c(if o.kind == k::ADDIW { imm } else { imm & 31 });
                    g.op(match o.kind {
                        k::ADDIW => I32_ADD,
                        k::SLLIW => I32_SHL,
                        k::SRLIW => I32_SHR_U,
                        _ => I32_SHR_S,
                    });
                    g.op(I64_EXT_I32_S);
                    g.put(o.rd);
                }
                k::ADD | k::SUB | k::SLL | k::SLT | k::SLTU | k::XOR | k::SRL | k::SRA | k::OR | k::AND | k::MUL => {
                    g.reg(o.rs1);
                    g.reg(o.rs2);
                    match o.kind {
                        k::ADD => g.op(I64_ADD),
                        k::SUB => g.op(I64_SUB),
                        k::SLL => g.op(I64_SHL),
                        k::SLT => {
                            g.op(I64_LT_S);
                            g.op(I64_EXT_I32_U);
                        }
                        k::SLTU => {
                            g.op(I64_LT_U);
                            g.op(I64_EXT_I32_U);
                        }
                        k::XOR => g.op(I64_XOR),
                        k::SRL => g.op(I64_SHR_U),
                        k::SRA => g.op(I64_SHR_S),
                        k::OR => g.op(I64_OR),
                        k::AND => g.op(I64_AND),
                        _ => g.op(I64_MUL),
                    }
                    g.put(o.rd);
                }
                k::ADDW | k::SUBW | k::SLLW | k::SRLW | k::SRAW | k::MULW => {
                    g.reg(o.rs1);
                    g.op(I32_WRAP);
                    g.reg(o.rs2);
                    g.op(I32_WRAP);
                    g.op(match o.kind {
                        k::ADDW => I32_ADD,
                        k::SUBW => I32_SUB,
                        k::SLLW => I32_SHL,
                        k::SRLW => I32_SHR_U,
                        k::SRAW => I32_SHR_S,
                        _ => I32_MUL,
                    });
                    g.op(I64_EXT_I32_S);
                    g.put(o.rd);
                }
                k::LUI => {
                    g.i64c(imm as i64);
                    g.put(o.rd);
                }
                k::AUIPC => {
                    g.pc_plus(at + imm as i64);
                    g.put(o.rd);
                }
                k::LB | k::LH | k::LW | k::LD | k::LBU | k::LHU | k::LWU => {
                    let size = match o.kind {
                        k::LB | k::LBU => 1,
                        k::LH | k::LHU => 2,
                        k::LW | k::LWU => 4,
                        _ => 8,
                    };
                    g.set_va(o.rs1, imm);
                    g.mem_access(None, size, at, i);
                    g.get(L_TMP);
                    match o.kind {
                        k::LB => g.op(I64_EXT8_S),
                        k::LH => g.op(I64_EXT16_S),
                        k::LW => g.op(I64_EXT32_S),
                        _ => {}
                    }
                    g.put(o.rd);
                }
                k::SB | k::SH | k::SW | k::SD => {
                    let size = match o.kind {
                        k::SB => 1,
                        k::SH => 2,
                        k::SW => 4,
                        _ => 8,
                    };
                    g.set_va(o.rs1, imm);
                    g.mem_access(Some(o.rs2), size, at, i);
                }
                k::FP => {
                    // The emulator runs it on the hart's own state, so integer inputs go there first.
                    if o.rs1 != 0 {
                        g.cpu_addr();
                        g.reg(o.rs1);
                        g.mem(I64_STORE, g.off.regs + 8 * o.rs1 as u32);
                    }
                    g.get(L_CPU);
                    g.i32c(o.inst as i32);
                    g.i32c(o.raw as i32);
                    g.call(F_FP);
                    g.fault_check(at, i);
                    if o.rd != 0 {
                        g.cpu_addr();
                        g.mem(I64_LOAD, g.off.regs + 8 * o.rd as u32);
                        g.put(o.rd);
                    }
                }
                k::STEP => {
                    // Let the emulator fetch and run it (the second half is on another page), then
                    // carry on at wherever it left the pc, unless it asks us not to.
                    g.cpu_addr();
                    g.pc_plus(at);
                    g.mem(I64_STORE, g.off.pc);
                    g.get(L_CPU);
                    g.call(F_STEP);
                    g.set(g.state); // bit 0: it retired one instruction; bit 1: do not chain
                    g.get(g.retired);
                    g.get(g.state);
                    g.i32c(1);
                    g.op(I32_AND);
                    g.op(I32_ADD);
                    g.set(g.ret);
                    g.cpu_addr();
                    g.mem(I64_LOAD, g.off.pc);
                    g.set(L_NPC);
                    g.get(g.state);
                    g.i32c(2);
                    g.op(I32_AND);
                    g.open(IF);
                    g.get(g.ret);
                    g.op(RETURN);
                    g.close();
                    g.br_exit();
                    ended = true;
                    break;
                }
                k::BEQ | k::BNE | k::BLT | k::BGE | k::BLTU | k::BGEU => {
                    g.reg(o.rs1);
                    g.reg(o.rs2);
                    g.op(match o.kind {
                        k::BEQ => I64_EQ,
                        k::BNE => I64_NE,
                        k::BLT => I64_LT_S,
                        k::BGE => I64_GE_S,
                        k::BLTU => I64_LT_U,
                        _ => I64_GE_U,
                    });
                    if back == Some(i) {
                        // Back edge: go round again if a whole further pass fits in the budget.
                        g.open(IF);
                        g.get(g.retired);
                        g.i32c(i as i32 + 1);
                        g.op(I32_ADD);
                        g.set(g.retired);
                        g.get(g.retired);
                        g.i32c(ops.len() as i32);
                        g.op(I32_ADD);
                        g.get(L_MAX);
                        g.op(I32_LE_U);
                        g.open(IF);
                        g.br_to(g.loop_nest);
                        g.close();
                        // Out of budget: resume at the top of the loop.
                        g.get(L_PC);
                        g.set(L_NPC);
                        g.get(g.retired);
                        g.set(g.ret);
                        g.br_exit();
                        g.close();
                        // Not taken: the loop is over.
                        g.close(); // loop
                    } else {
                        g.open(IF);
                        g.to_static(at + imm as i64, i + 1);
                        g.close();
                    }
                }
                k::JAL | k::JALR => {
                    if o.kind == k::JALR {
                        g.reg(o.rs1);
                        g.i64c(imm as i64);
                        g.op(I64_ADD);
                        g.i64c(-2);
                        g.op(I64_AND);
                        g.set(L_NPC);
                    }
                    if o.rd != 0 {
                        g.pc_plus(at + len);
                        g.put(o.rd);
                    }
                    if o.kind == k::JALR {
                        g.set_ret(i + 1);
                        g.br_exit();
                    } else {
                        g.to_static(at + imm as i64, i + 1);
                    }
                    ended = true;
                    break;
                }
                _ => unreachable!("slow op in a compiled block"),
            }
        }
        if g.nest != base_nest {
            // The loop never closed (its back edge is not a conditional branch we compiled).
            unreachable!("unbalanced nesting");
        }
        if !ended {
            g.to_static(total, ops.len());
        }
    }
    if multi {
        g.op(END); // the dispatch loop
        g.nest = 0;
    }
    g.op(END); // exit block

    // Epilogue: write back and return the count.
    for r in 1..32 {
        if g.written[r] {
            let l = g.local[r].unwrap();
            g.cpu_addr();
            g.get(l);
            g.mem(I64_STORE, off.regs + 8 * r as u32);
        }
    }
    g.cpu_addr();
    g.get(L_NPC);
    g.mem(I64_STORE, off.pc);
    if chain {
        // Exits to a block on this page are linked at compile time (L_LNK, L_TPA). For the others (an
        // indirect jump, a return, another page) look the target up the way `Cpu::jit_find` does,
        // inline: translate through the fetch half of the software TLB, then hash the physical
        // address to its slot in the block cache. A miss leaves L_LNK at 0: back to the interpreter.
        g.get(L_LNK);
        g.op(I64_EQZ);
        g.cpu_addr();
        g.mem(I32_LOAD, off.fault); // after a fault the pc is the faulting instruction: never chain
        g.op(I32_EQZ);
        g.op(I32_AND);
        g.open(IF);
        g.i64c(-1);
        g.set(L_TPA);
        g.get(L_CTX);
        g.i64c(-1);
        g.op(I64_EQ);
        g.open(IF);
        g.get(L_NPC);
        g.set(L_TPA);
        g.op(ELSE);
        // entry = tlb + ((npc >> 12) & mask) * 16; tag == (npc >> 12) << 4 | ctx
        g.get(L_NPC);
        g.i64c(12);
        g.op(I64_SHR_U);
        g.i64c(crate::mmu::TLB_SIZE as i64 - 1);
        g.op(I64_AND);
        g.i64c(4);
        g.op(I64_SHL);
        g.get(L_TLB);
        g.op(I64_ADD);
        g.set(L_PA);
        g.get(L_PA);
        g.host();
        g.mem(I64_LOAD, 0);
        g.get(L_NPC);
        g.i64c(12);
        g.op(I64_SHR_U);
        g.i64c(4);
        g.op(I64_SHL);
        g.get(L_CTX);
        g.op(I64_OR);
        g.op(I64_EQ);
        g.open(IF);
        g.get(L_PA);
        g.host();
        g.mem(I64_LOAD, 8);
        g.i64c(12);
        g.op(I64_SHL);
        g.get(L_NPC);
        g.i64c(0xfff);
        g.op(I64_AND);
        g.op(I64_OR);
        g.set(L_TPA);
        g.close();
        g.close(); // if/else
        g.get(L_TPA);
        g.i64c(-1);
        g.op(I64_NE);
        g.open(IF);
        // L_LNK = 1 + slot(pa), as `block::slot`
        g.get(L_TPA);
        g.i64c(1);
        g.op(I64_SHR_U);
        g.i64c(0x9E37_79B9_7F4A_7C15u64 as i64);
        g.op(I64_MUL);
        g.i64c(64 - crate::block::BLOCKS.trailing_zeros() as i64);
        g.op(I64_SHR_U);
        g.i64c(1);
        g.op(I64_ADD);
        g.set(L_LNK);
        g.close();
        g.close();
        // Is the block there compiled in full, and the one we want? Then tail-call it.
        g.get(L_LNK);
        g.i64c(0);
        g.op(I64_NE);
        g.open(IF);
        // L_TMP = address of that block's header
        g.get(L_LNK);
        g.i64c(1);
        g.op(I64_SUB);
        g.i64c(off.block_size as i64);
        g.op(I64_MUL);
        g.i64c(off.blocks as i64);
        g.op(I64_ADD);
        g.set(L_TMP);
        let hdr = |g: &mut Gen, op: u8, field: usize| {
            g.get(L_TMP);
            g.host();
            g.mem(op, field as u32);
        };
        hdr(&mut g, I32_LOAD, std::mem::offset_of!(crate::block::Block, gen)); // gen == the cache's
        g.cpu_addr();
        g.mem(I32_LOAD, off.cur_gen);
        g.op(I32_EQ);
        hdr(&mut g, I64_LOAD, std::mem::offset_of!(crate::block::Block, pa)); // pa == the target
        g.get(L_TPA);
        g.op(I64_EQ);
        g.op(I32_AND);
        hdr(&mut g, I32_LOAD8_U, std::mem::offset_of!(crate::block::Block, jit_n)); // compiled in full
        hdr(&mut g, I32_LOAD8_U, std::mem::offset_of!(crate::block::Block, n));
        g.op(I32_EQ);
        g.op(I32_AND);
        hdr(&mut g, I32_LOAD8_U, std::mem::offset_of!(crate::block::Block, jit_n));
        g.i32c(0);
        g.op(I32_NE);
        g.op(I32_AND);
        g.open(IF);
        g.get(L_CPU);
        g.get(L_NPC);
        g.get(L_MAX);
        g.get(g.ret);
        g.get(L_LNK);
        g.i64c(off.slot_base as i64 - 1);
        g.op(I64_ADD);
        if !g.mem64 {
            g.op(I32_WRAP);
        }
        g.op(RETURN_CALL_INDIRECT);
        uleb(&mut g.c, 0);
        uleb(&mut g.c, 0);
        g.close();
        g.close();
    }
    g.get(g.ret);
    g.op(END); // function

    // Assemble the module.
    let nregs = g.local.iter().flatten().count() as u64;
    let mut body = Vec::new();
    uleb(&mut body, 2); // two local groups
    uleb(&mut body, (L_REG0 - 4) as u64 + nregs); // i64: scratch + registers
    body.push(0x7e);
    uleb(&mut body, 3); // i32: ret, retired, state
    body.push(0x7f);
    body.extend_from_slice(&g.c);

    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 1, 0, 0, 0];
    // types (the cpu pointer travels as i64 in every build):
    // 0 = (i64,i64,i32)->i32, 1 = (i64,i64,i32)->i64, 2 = (i64,i64,i64,i32)->()
    let mut ty = Vec::new();
    uleb(&mut ty, 6);
    ty.extend_from_slice(&[0x60, 4, 0x7e, 0x7e, 0x7f, 0x7f, 1, 0x7f]); // 0: the compiled function
    ty.extend_from_slice(&[0x60, 3, 0x7e, 0x7e, 0x7f, 1, 0x7e]); // 1: ld
    ty.extend_from_slice(&[0x60, 4, 0x7e, 0x7e, 0x7e, 0x7f, 0]); // 2: st
    ty.extend_from_slice(&[0x60, 2, 0x7e, 0x7e, 1, 0x7e]); // 3: unused
    ty.extend_from_slice(&[0x60, 3, 0x7e, 0x7f, 0x7f, 0]); // 4: fp
    ty.extend_from_slice(&[0x60, 1, 0x7e, 1, 0x7f]); // 5: step
    section(&mut m, 1, &ty);
    // imports: env.ld, env.st, env.memory
    let mut im = Vec::new();
    uleb(&mut im, if chain { 6 } else { 5 });
    name(&mut im, "env");
    name(&mut im, "ld");
    im.extend_from_slice(&[0x00, 1]);
    name(&mut im, "env");
    name(&mut im, "st");
    im.extend_from_slice(&[0x00, 2]);
    name(&mut im, "env");
    name(&mut im, "fp");
    im.extend_from_slice(&[0x00, 4]);
    name(&mut im, "env");
    name(&mut im, "step");
    im.extend_from_slice(&[0x00, 5]);
    name(&mut im, "env");
    name(&mut im, "memory");
    // memory limits: flag 0x04 = 64-bit memory, min 1 page. A build with threads has shared memory,
    // which the import must say so too (and give a maximum).
    if cfg!(target_feature = "atomics") {
        im.extend_from_slice(&[0x02, if g.mem64 { 0x07 } else { 0x03 }, 1]);
        uleb(&mut im, 65536);
    } else {
        im.extend_from_slice(&[0x02, if g.mem64 { 0x04 } else { 0x00 }, 1]);
    }
    if chain {
        // the emulator's own function table (64-bit indices in the wasm64 build), for tail calls
        name(&mut im, "env");
        name(&mut im, "table");
        im.extend_from_slice(&[0x01, 0x70, if g.mem64 { 0x04 } else { 0x00 }, 0]);
    }
    section(&mut m, 2, &im);
    section(&mut m, 3, &[1, 0]); // one function of type 0
    let mut ex = Vec::new();
    uleb(&mut ex, 1);
    name(&mut ex, "f");
    ex.extend_from_slice(&[0x00, 4]); // after the imported functions
    section(&mut m, 7, &ex);
    let mut code = Vec::new();
    uleb(&mut code, 1);
    uleb(&mut code, body.len() as u64);
    code.extend_from_slice(&body);
    section(&mut m, 10, &code);
    // A name for the function (the guest physical address of the region), so profilers show which
    // guest code is hot instead of `wasm-function[3]`.
    let fname = format!("g{:x}", blocks[0].0);
    let mut sub = Vec::new();
    uleb(&mut sub, 1);
    uleb(&mut sub, 4);
    name(&mut sub, &fname);
    let mut names = Vec::new();
    name(&mut names, "name");
    names.push(1); // function names
    uleb(&mut names, sub.len() as u64);
    names.extend_from_slice(&sub);
    section(&mut m, 0, &names);
    m
}


// ---- the hart side ----

use crate::bus::Bus;
use crate::cpu::Cpu;

impl<B: Bus> Cpu<B> {
    /// Turn the JIT on. `base` is the first function-table slot the host reserved
    /// for compiled blocks (`BLOCKS` of them). Only meaningful on wasm (32- or 64-bit).
    /// Whether compiled code is on.
    pub fn jit_enabled(&self) -> bool {
        self.jit.enabled
    }

    pub fn jit_enable(&mut self, base: usize) {
        self.jit.enabled = cfg!(any(target_arch = "wasm32", target_arch = "wasm64", all(target_arch = "x86_64", target_os = "linux")));
        self.jit.base = base;
        // Compiling natively is cheap: do it early (the browser build pays for a wasm module per block).
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            self.jit.threshold = 50;
        }
        self.jit.outbox.clear();
        self.jit.pending.clear();
        for b in &mut self.blocks.blocks {
            b.jit_n = 0;
            b.queued = false;
        }
    }

    /// Forget all native code (the blocks it was compiled from are gone): called when the block
    /// cache is flushed, since every jump cell may lead to stale code.
    pub(crate) fn jit_reset_native(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            if let Some(a) = self.jit.arena.as_mut() {
                a.reset();
            }
            self.jit.links.clear();
        }
    }

    /// Number of table slots the host must reserve.
    pub fn jit_slots() -> usize {
        crate::block::BLOCKS
    }

    /// Let compiled blocks tail-call each other (wasm: needs the host's tail-call support and
    /// the `lookup` and `table` imports). Set before blocks are compiled.
    pub fn jit_set_chain(&mut self, on: bool) {
        self.jit.chain = on;
    }

    /// Hits before a block is compiled (tuning).
    /// Most blocks compiled into one function (tuning).
    pub fn jit_set_region(&mut self, n: usize) {
        self.jit.region = n.max(1);
    }

    pub fn jit_set_threshold(&mut self, n: u16) {
        self.jit.threshold = n.max(1);
    }

    pub fn jit_outbox(&self) -> &[u8] {
        &self.jit.outbox
    }

    /// The host installed everything in the outbox: mark the blocks usable.
    pub fn jit_ack(&mut self) {
        self.jit.outbox.clear();
        for p in std::mem::take(&mut self.jit.pending) {
            let b = &mut self.blocks.blocks[p.idx];
            if b.gen == p.gen && b.pa == p.pa && b.queued {
                b.jit_n = p.n;
                b.jit_bytes = p.bytes;
                b.region = p.region;
            }
            b.queued = false;
        }
    }

    /// Add to `region` the blocks that its static exits lead to on the same page (each one
    /// already decoded and compilable whole), breadth first, up to the limits.
    #[cfg(any(target_arch = "wasm32", target_arch = "wasm64"))]
    fn grow_region(&self, region: &mut Vec<(u64, Vec<Op>)>) {
        let mut i = 0;
        let mut ops_total = region[0].1.len();
        while i < region.len() {
            let (pa, ops) = (region[i].0, region[i].1.clone());
            let mut targets = Vec::new();
            let mut at = 0i64;
            for o in &ops {
                if matches!(o.kind, k::BEQ..=k::BGEU | k::JAL) {
                    targets.push(at + o.imm as i64);
                }
                at += o.len as i64;
            }
            if !matches!(ops.last().map(|o| o.kind), Some(k::JAL | k::JALR)) {
                targets.push(at);
            }
            for rel in targets {
                let o = (pa & 0xfff) as i64 + rel;
                if !(0..4096).contains(&o) || region.len() >= self.jit.region || ops_total >= REGION_OPS {
                    continue;
                }
                let tpa = (pa & !0xfff) | o as u64;
                if region.iter().any(|r| r.0 == tpa) {
                    continue;
                }
                let t = &self.blocks.blocks[crate::block::slot(tpa)];
                if t.gen == self.blocks.gen && t.pa == tpa && t.n != 0 && t.ops[0].kind != k::STEP && compilable_prefix(&t.ops[..t.n as usize]) == t.n as usize {
                    ops_total += t.n as usize;
                    region.push((tpa, t.ops[..t.n as usize].to_vec()));
                }
            }
            i += 1;
        }
    }
    #[cfg(not(any(target_arch = "wasm32", target_arch = "wasm64")))]
    fn grow_region(&self, _region: &mut Vec<(u64, Vec<Op>)>) {}

    /// Queue block `idx` for compilation, if it has a compilable prefix.
    pub(crate) fn jit_queue(&mut self, idx: usize) {
        let off = Offsets {
            blocks: self.blocks.blocks.as_ptr() as usize as u64,
            block_size: std::mem::size_of::<crate::block::Block>() as u64,
            cur_gen: (&self.blocks.gen as *const _ as usize - self as *const Self as usize) as u32,
            slot_base: self.jit.base as u64,
            regs: (&self.regs as *const _ as usize - self as *const Self as usize) as u32,
            pc: (&self.pc as *const _ as usize - self as *const Self as usize) as u32,
            fault: (&self.jit.fault as *const _ as usize - self as *const Self as usize) as u32,
            ctx: (&self.jit.ctx as *const _ as usize - self as *const Self as usize) as u32,
            tlb: (&self.jit.tlb as *const _ as usize - self as *const Self as usize) as u32,
            ram_ptr: (&self.jit.ram_ptr as *const _ as usize - self as *const Self as usize) as u32,
            ram_len: (&self.jit.ram_len as *const _ as usize - self as *const Self as usize) as u32,
            ram_base: (&self.jit.ram_base as *const _ as usize - self as *const Self as usize) as u32,
        };
        let b = &mut self.blocks.blocks[idx];
        let n = compilable_prefix(&b.ops[..b.n as usize]);
        if n < if cfg!(all(target_arch = "x86_64", target_os = "linux")) { 1 } else { 1 } {
            b.hot = 0;
            b.jit_n = 0;
            // Too short to be worth compiling. Mark it so it is not counted again; it stays
            // interpreted until the block is rebuilt. Nothing is sent to the host.
            b.queued = true;
            return;
        }
        let bytes: usize = b.ops[..n].iter().map(|o| o.len as usize).sum();
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            let code = crate::x64::compile(&b.ops[..n], &off, native_ld::<B> as *const () as usize, native_st::<B> as *const () as usize, native_lookup::<B> as *const () as usize, b.pa);
            let arena = match self.jit.arena.as_mut() {
                Some(a) => a,
                None => match crate::x64::Arena::new() {
                    Some(a) => self.jit.arena.insert(a),
                    None => {
                        b.queued = true; // no executable memory: stay interpreted
                        return;
                    }
                },
            };
            let at = match arena.put(&code.code) {
                Some(at) => at,
                None => {
                    // Full: forget every compiled block and start again.
                    arena.reset();
                    self.jit.links.clear();
                    for blk in self.blocks.blocks.iter_mut() {
                        blk.jit_n = 0;
                        blk.queued = false;
                        blk.hot = 0;
                    }
                    return;
                }
            };
            let b = &mut self.blocks.blocks[idx];
            b.native = at;
            b.chain = at + code.chain;
            b.jit_n = n as u8;
            b.jit_bytes = bytes as u8;
            b.queued = false;
            let (pa, gen, chain, whole) = (b.pa, b.gen, b.chain, n == b.n as usize);
            // Cells of other blocks that were waiting for this one.
            if whole {
                for cell in self.jit.links.remove(&pa).unwrap_or_default() {
                    unsafe { *(cell as *mut usize) = chain };
                }
            }
            // This block's own cells: fill those whose target is already compiled.
            for (coff, tpa) in code.links {
                let cell = at + coff;
                let t = &self.blocks.blocks[crate::block::slot(tpa)];
                if t.gen == gen && t.pa == tpa && t.jit_n != 0 && t.jit_n == t.n {
                    unsafe { *(cell as *mut usize) = t.chain };
                } else {
                    self.jit.links.entry(tpa).or_default().push(cell);
                }
            }
            return;
        }
        #[allow(unreachable_code)]
        let mut region = vec![(b.pa, b.ops[..n].to_vec())];
        if self.jit.region > 1 && n == b.n as usize && b.ops[0].kind != k::STEP {
            self.grow_region(&mut region);
        }
        let wasm = compile(&region, &off, self.jit.chain);
        let b = &mut self.blocks.blocks[idx];
        b.queued = true;
        let (pa, gen) = (b.pa, b.gen);
        let j = &mut self.jit;
        j.outbox.extend_from_slice(&(idx as u32).to_le_bytes());
        j.outbox.extend_from_slice(&(wasm.len() as u32).to_le_bytes());
        j.outbox.extend_from_slice(&wasm);
        j.pending.push(Pending { idx, pa, gen, n: n as u8, bytes: bytes as u8, region: region.len() > 1 });
    }

    /// Call the compiled code of block `idx` for a block starting at `pc`, with room for `budget`
    /// instructions. Returns how many it retired.
    #[cfg(any(target_arch = "wasm32", target_arch = "wasm64", all(target_arch = "x86_64", target_os = "linux")))]
    pub(crate) fn jit_run(&mut self, idx: usize, pc: u64, budget: u64) -> u32 {
        // What the inline memory path needs. Nothing a compiled block does can change it:
        // privilege, mstatus and satp only move on slow ops, which end the compiled part.
        let prv = self.effective_prv(crate::cpu::Access::Load);
        self.jit.ctx = if prv == crate::cpu::Prv::M || self.csr.satp >> 60 == 0 {
            u64::MAX
        } else {
            self.translation_ctx(prv)
        };
        self.jit.tlb = self.tlb_addr();
        if let Some((ram, base)) = self.bus.ram() {
            self.jit.ram_ptr = ram.as_mut_ptr() as usize as u64;
            self.jit.ram_len = ram.len() as u64;
            self.jit.ram_base = base;
        }
        #[cfg(any(target_arch = "wasm32", target_arch = "wasm64"))]
        let target = self.jit.base + idx;
        #[cfg(not(any(target_arch = "wasm32", target_arch = "wasm64")))]
        let target = self.blocks.blocks[idx].native;
        let f: extern "C" fn(u64, u64, u32, u32) -> u32 = unsafe { std::mem::transmute(target) };
        f(self as *mut Self as usize as u64, pc, budget.min(u32::MAX as u64) as u32, 0)
    }

    #[cfg(not(any(target_arch = "wasm32", target_arch = "wasm64", all(target_arch = "x86_64", target_os = "linux"))))]
    pub(crate) fn jit_run(&mut self, _idx: usize, _pc: u64, _budget: u64) -> u32 {
        unreachable!("no JIT on this target")
    }

    /// The block, if any, that compiled code could jump to at `pc`: compiled in full, and in the
    /// block cache under the address `pc` fetches from right now (no page walk, no side effects).
    pub(crate) fn jit_find(&mut self, pc: u64) -> Option<usize> {
        if self.jit.fault != 0 {
            return None;
        }
        let pa = self.probe_fetch(pc)?;
        let idx = crate::block::slot(pa);
        let b = &self.blocks.blocks[idx];
        (b.gen == self.blocks.gen && b.pa == pa && b.jit_n != 0 && b.jit_n == b.n).then_some(idx)
    }

    /// For wasm compiled code: the function table slot of the block at `pc`, or -1.
    pub fn jit_lookup(&mut self, pc: u64) -> i64 {
        self.jit_find(pc).map_or(-1, |idx| (self.jit.base + idx) as i64)
    }

    /// Run one floating-point instruction for compiled code. A fault is reported the way the
    /// memory helpers do: `jit.fault` is set and the code leaves the block.
    pub fn jit_fp(&mut self, inst: u32, raw: u32) {
        if let Err(e) = self.exec_fp(inst, raw) {
            self.jit.fault = 1;
            self.jit.exc = e;
        }
    }

    /// Run the page-straddling instruction at the pc for compiled code. Returns bit 0: it retired
    /// one instruction (for the count the code returns); bit 1: the code must not chain on (a trap
    /// was taken, an interrupt is now pending, or the interpreter must run this one itself). Anything
    /// that touches CSRs or the block cache stays with the interpreter, which knows the exact
    /// instruction count, so those are declined, as is a fetch that faults.
    pub fn jit_step(&mut self) -> u32 {
        match self.fetch16(self.pc) {
            Ok(lo) if lo & 0x7f != 0x73 && lo & 0x7f != 0x0f => {}
            _ => {
                self.jit.declined = true;
                self.jit.nochain = true;
                return 2;
            }
        }
        let trapped = match self.exec_one() {
            Ok(()) => false,
            Err(e) => {
                self.instret_written = false;
                self.take_trap(e.cause, e.tval, false);
                true
            }
        };
        let stop = trapped || self.pending_interrupt().is_some();
        self.jit.nochain = stop;
        1 | (stop as u32) << 1
    }

    /// Memory helpers called from compiled code. A fault sets `jit.fault` and the
    /// caller leaves the block.
    pub fn jit_load(&mut self, addr: u64, size: u32) -> u64 {
        let r = match size {
            1 => self.load_fast::<1>(addr),
            2 => self.load_fast::<2>(addr),
            4 => self.load_fast::<4>(addr),
            _ => self.load_fast::<8>(addr),
        };
        r.unwrap_or_else(|e| {
            self.jit.fault = 1;
            self.jit.exc = e;
            0
        })
    }

    pub fn jit_store(&mut self, addr: u64, val: u64, size: u32) {
        let r = match size {
            1 => self.store_fast::<1>(addr, val),
            2 => self.store_fast::<2>(addr, val),
            4 => self.store_fast::<4>(addr, val),
            _ => self.store_fast::<8>(addr, val),
        };
        if let Err(e) = r {
            self.jit.fault = 1;
            self.jit.exc = e;
        }
    }
}

/// The memory helpers as plain C functions, for native compiled code to call.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
extern "C" fn native_ld<B: Bus>(cpu: *mut Cpu<B>, va: u64, size: u32) -> u64 {
    unsafe { (*cpu).jit_load(va, size) }
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
extern "C" fn native_st<B: Bus>(cpu: *mut Cpu<B>, va: u64, val: u64, size: u32) {
    unsafe { (*cpu).jit_store(va, val, size) }
}

/// For compiled code that leaves towards a pc it cannot link statically: the compiled block there
/// (its jump-in entry), or 0 to go back through the interpreter loop.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
extern "C" fn native_lookup<B: Bus>(cpu: *mut Cpu<B>, pc: u64) -> usize {
    let cpu = unsafe { &mut *cpu };
    cpu.jit_find(pc).map_or(0, |idx| cpu.blocks.blocks[idx].chain)
}
