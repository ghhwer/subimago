//! JIT for the browser build: hot regions of guest code to WebAssembly functions.
//!
//! WebAssembly cannot patch its own code, so the emulator never executes generated code itself. It
//! *writes* a small wasm module for a hot region into an outbox; the host (JS) compiles it between
//! `run()` slices and stores the function in the emulator's exported function table. From then on
//! the dispatcher calls it through a function pointer (sdk/emulator.js).
//!
//! A region is the hot block plus what its direct branches lead to on the same page, turned into
//! structured control flow over the dominator tree: loops are wasm loops, forward branches wasm
//! branches. Guest registers and flags are wasm locals inside it. Loads and stores probe the
//! software TLB inline; misses, devices and faults go through helpers that are the interpreter's
//! own code, as do system instructions, atomics and the rarer SIMD. Regions tail-call each other
//! through the core's jump cache.
//!
//! A compiled function is `(cpu: i64, pc: i64, left: i32) -> i32`: `left` counts the slice's
//! remaining instructions down, checked where control goes backwards or elsewhere. On return
//! everything is in the `Core`. The code is position independent within its page (addresses are made
//! from the pc it is entered with), so one region serves every mapping of its physical page.
//!
//! Compiled code behaves exactly like the interpreter except that it may run past the end of a
//! slice by up to one region's straight-line length.

use crate::bus::Bus;
use crate::cpu::{cond_packed, f, slot_of, Cpu, Exc, Core, SLOTS};
use crate::mem::{Entry, Jc};
use crate::op::{alu, decode, ext, mode, Op, K, ZW};
use crate::sys;
use std::collections::{BTreeMap, HashMap};
use std::mem::offset_of;

/// Hits before a block is compiled.
const THRESHOLD: u32 = 2400;
/// Most guest instructions compiled into one function.
const REGION_OPS: usize = 400;

/// Compiled code as the emulator knows it.
struct Region {
    pa: u64,
    /// What it was made from: offsets in the page and instruction words.
    words: Vec<(u16, u32)>,
    ready: bool,
}

pub(crate) struct Jit {
    pub enabled: bool,
    pub threshold: u32,
    /// First function-table slot the host reserved.
    base: usize,
    chain: bool,
    region_ops: usize,
    outbox: Vec<u8>,
    /// Compiled since the outbox was last looked at: slot, physical address and function body.
    batch: Vec<(u32, u64, Vec<u8>)>,
    /// Slots handed to the host with the outbox.
    pending: Vec<u32>,
    regions: Vec<Option<Region>>,
    by_pa: HashMap<u64, u32>,
    free: Vec<u32>,
    /// Ops compiled code has the interpreter run.
    ops: Vec<Op>,
    /// Advanced when all slots are reused at once: jump caches from before are void.
    era: u32,
    bytes: usize,
}

impl Jit {
    pub fn new() -> Self {
        Self {
            enabled: false,
            threshold: THRESHOLD,
            base: 0,
            chain: false,
            region_ops: REGION_OPS,
            outbox: Vec::new(),
            batch: Vec::new(),
            pending: Vec::new(),
            regions: vec![None],
            by_pa: HashMap::new(),
            free: Vec::new(),
            ops: Vec::new(),
            era: 0,
            bytes: 0,
        }
    }
}

// ---- the core's side ----

/// Sizes the memory helpers take, besides 1, 2, 4 and 8: with EL0's permissions, and "evaluate
/// the condition in `addr`" (for flags not known at compile time).
const USER: u32 = 0x80;
const COND: u32 = 0x100;

impl<B: Bus> Cpu<B> {
    pub fn jit_enabled(&self) -> bool {
        self.jit.enabled
    }

    /// Turn the JIT on (wasm builds; elsewhere this does nothing). `base` is the first
    /// function-table slot the host reserved for compiled code, of `jit_slots()`.
    pub fn jit_enable(&mut self, base: usize) {
        self.jit.enabled = cfg!(target_family = "wasm");
        self.jit.base = base;
    }

    pub fn jit_slots() -> usize {
        SLOTS
    }

    /// Let regions tail-call each other: needs the host's tail-call support. Set before any is compiled.
    pub fn jit_set_chain(&mut self, on: bool) {
        self.jit.chain = on;
    }

    /// Hits before a block is compiled (tuning).
    pub fn jit_set_threshold(&mut self, n: u16) {
        self.jit.threshold = n.max(1) as u32;
    }

    /// Size limit of regions, in units of 8 instructions (tuning).
    pub fn jit_set_region(&mut self, n: usize) {
        self.jit.region_ops = 8 * n.max(1);
    }

    /// What the host should install. All regions since the last time are one module: its `f` is the first, for
    /// the slot the record names, and it puts all of them into the table itself.
    pub fn jit_outbox(&mut self) -> &[u8] {
        let t = self.jit_target();
        let j = &mut self.jit;
        if !j.batch.is_empty() {
            let wasm = module(&t, j.base, &j.batch);
            j.outbox.extend_from_slice(&j.batch[0].0.to_le_bytes());
            j.outbox.extend_from_slice(&(wasm.len() as u32).to_le_bytes());
            j.outbox.extend_from_slice(&wasm);
            j.batch.clear();
        }
        &j.outbox
    }

    fn jit_target(&self) -> Target {
        Target { mem64: cfg!(target_pointer_width = "64"), shared: self.shared, chain: self.jit.chain, h: offset_of!(Self, h) }
    }

    /// The host installed everything in the outbox.
    pub fn jit_ack(&mut self) {
        self.jit.outbox.clear();
        for slot in std::mem::take(&mut self.jit.pending) {
            let Some(r) = self.jit.regions[slot as usize].as_mut() else {
                self.jit.free.push(slot); // dropped meanwhile
                continue;
            };
            r.ready = true;
            let pa = r.pa;
            let b = &mut self.blocks[slot_of(pa)];
            if b.pa == pa {
                b.slot = slot;
                b.queued = false;
                // Have the next dispatch compare the region with memory: it may have changed since.
                b.gen = 0;
                b.pa = pa;
            }
        }
        // The dispatcher's shortcut skips that comparison.
        self.h.jc_flush();
    }

    /// Whether memory still holds what a region was made from; if not, it is dropped.
    pub(crate) fn jit_still_good(&self, slot: u32) -> bool {
        self.jit.regions[slot as usize].as_ref().is_some_and(|r| {
            let page = r.pa & !0xfff;
            r.words.iter().all(|&(o, w)| self.code_word(page + o as u64) == w)
        })
    }

    /// The compiled region for `pa`, or 0.
    pub(crate) fn jit_region_at(&mut self, pa: u64) -> u32 {
        let Some(&slot) = self.jit.by_pa.get(&pa) else { return 0 };
        if !self.jit_still_good(slot) {
            self.jit.by_pa.remove(&pa);
            // One that the host has not installed yet keeps its slot until it has.
            if self.jit.regions[slot as usize].as_ref().is_some_and(|r| r.ready) {
                self.jit.regions[slot as usize] = None;
                self.jit.free.push(slot);
            } else {
                self.jit.regions[slot as usize] = None;
            }
            return 0;
        }
        if self.jit.regions[slot as usize].as_ref().is_some_and(|r| r.ready) { slot } else { 0 }
    }

    /// Forget all compiled code: every slot is in use.
    fn jit_reset(&mut self) {
        let j = &mut self.jit;
        j.regions.truncate(1);
        j.by_pa.clear();
        j.free.clear();
        j.ops.clear();
        j.outbox.clear();
        j.batch.clear();
        j.pending.clear();
        j.era += 1;
        for b in self.blocks.iter_mut() {
            (b.slot, b.queued, b.hot) = (0, false, 0);
        }
        self.jit_check_era();
    }

    /// After another core's state was swapped in.
    pub(crate) fn jit_check_era(&mut self) {
        if self.h.era != self.jit.era {
            self.h.era = self.jit.era;
            self.h.jc_flush();
        }
    }

    /// Compile the region starting with block `i` and put it in the outbox.
    pub(crate) fn jit_queue(&mut self, i: usize) {
        let pa = self.blocks[i].pa;
        self.blocks[i].queued = true;
        if self.jit.by_pa.contains_key(&pa) {
            return;
        }
        if self.jit.free.is_empty() && self.jit.regions.len() >= SLOTS {
            self.jit_reset();
            return;
        }
        let blocks = self.collect(pa);
        if matches!(blocks[&((pa & 0xfff) as u32)][0].kind, K::Udf | K::SysEnd) {
            return; // nothing to gain
        }
        let words = blocks.iter().flat_map(|(at, ops)| ops.iter().enumerate().map(move |(k, o)| ((*at as usize + 4 * k) as u16, o.inst))).collect();
        let body = compile(&blocks, (pa & 0xfff) as u32, &self.jit_target(), &mut self.jit.ops);
        let r = Some(Region { pa, words, ready: false });
        let j = &mut self.jit;
        let slot = match j.free.pop() {
            Some(s) => {
                j.regions[s as usize] = r;
                s
            }
            None => {
                j.regions.push(r);
                j.regions.len() as u32 - 1
            }
        };
        j.by_pa.insert(pa, slot);
        j.pending.push(slot);
        j.bytes += body.len();
        j.batch.push((slot, pa, body));
    }

    /// The basic blocks of the region at `pa`, by offset in its page: breadth first over direct branches
    /// to code that has run.
    fn collect(&self, pa: u64) -> BTreeMap<u32, Vec<Op>> {
        let page = pa & !0xfff;
        let mut blocks: BTreeMap<u32, Vec<Op>> = BTreeMap::new();
        let mut queue = std::collections::VecDeque::from([(pa & 0xfff) as u32]);
        let mut total = 0;
        while let Some(at) = queue.pop_front() {
            if blocks.contains_key(&at) {
                continue;
            }
            // In the middle of a block we have: split it.
            if let Some((&s, ops)) = blocks.range_mut(..at).next_back() {
                let k = ((at - s) / 4) as usize;
                if k < ops.len() {
                    let tail = ops.split_off(k);
                    blocks.insert(at, tail);
                    continue;
                }
            }
            if total >= self.jit.region_ops {
                continue;
            }
            if at != (pa & 0xfff) as u32 {
                let b = &self.blocks[slot_of(page | at as u64)];
                if b.pa != page | at as u64 || (b.hot == 0 && b.slot == 0) {
                    continue;
                }
            }
            let next = blocks.range(at..).next().map_or(0x1000, |(s, _)| *s);
            let mut ops = Vec::new();
            let mut o = at;
            loop {
                let op = decode(self.code_word(page + o as u64));
                ops.push(op);
                o += 4;
                if op.ends_block() || o >= next || ops.len() >= 128 {
                    break;
                }
            }
            total += ops.len();
            for t in successors(at, &ops).into_iter().flatten() {
                queue.push_back(t);
            }
            blocks.insert(at, ops);
        }
        blocks
    }

    /// Run compiled code from the pc.
    pub(crate) fn jit_enter(&mut self, slot: u32) {
        self.stats.jit_entries += 1;
        let before = self.h.left;
        let run: extern "C" fn(u64, u64, i32) -> i32 = unsafe { std::mem::transmute(self.jit.base + slot as usize) };
        self.h.left = run(self as *mut Self as usize as u64, self.h.pc, before);
        self.stats.jit_instr += (before - self.h.left) as u64;
        if self.h.fault != 0 {
            self.h.fault = 0;
            if let Some(e) = self.h.exc.take() {
                self.take_sync(e);
            }
        }
    }

    fn jit_fault(&mut self, e: Exc) {
        self.h.fault = 1;
        self.h.exc = Some(e);
    }

    /// Helpers called by compiled code. A fault sets `h.fault`, and the code leaves the region.
    pub fn jit_load(&mut self, addr: u64, size: u32) -> u64 {
        if size == COND {
            return cond_packed(addr as u8, self.h.nzcv()) as u64;
        }
        let r = if size & USER != 0 { self.read_user(addr, (size & 15) as u8) } else { self.read(addr, size as u8) };
        r.unwrap_or_else(|e| {
            self.jit_fault(e);
            0
        })
    }

    pub fn jit_store(&mut self, addr: u64, val: u64, size: u32) {
        let r = if size & USER != 0 { self.write_user(addr, (size & 15) as u8, val) } else { self.write(addr, size as u8, val) };
        if let Err(e) = r {
            self.jit_fault(e);
        }
    }

    /// One FP or SIMD instruction; `mem` 1: a structure load or store, 2: one of `sha_or_pmull`'s.
    pub fn jit_fp(&mut self, inst: u32, mem: u32) {
        if mem == 2 {
            return self.sha_or_pmull(inst);
        }
        if let Err(e) = if mem != 0 { self.exec_simd_mem(inst) } else { self.exec_simd(inst) } {
            self.jit_fault(e);
        }
    }

    /// Run op number `h.pad` at `h.pc`, with everything in memory. Nonzero: leave to the dispatcher (the pc and the count
    /// are right); zero: carry on after it.
    pub fn jit_step(&mut self) -> u32 {
        let o = self.jit.ops[self.h.pad as usize];
        if o.is_branch() {
            // An indirect one, to a tagged address.
            self.h.left -= 1;
            let target = self.branch_target(self.h.x[o.rn as usize]);
            if o.kind == K::Blr {
                self.h.x[o.rd as usize] = self.h.pc + 4;
            }
            self.h.pc = target;
            return 1;
        }
        let r = if matches!(o.kind, K::Sys | K::SysEnd) { self.exec_sys(&o) } else { self.exec_other(&o) };
        if let Err(e) = r {
            self.take_sync(e);
            return 1;
        }
        if o.kind == K::SysEnd || self.after_sys(o.kind) {
            self.h.left -= 1;
            return 1;
        }
        0
    }

    /// The function-table slot of the region at `pc`, or -1.
    pub fn jit_lookup(&mut self, pc: u64) -> i64 {
        let was = std::mem::replace(&mut self.h.pc, pc);
        let i = self.find_block();
        self.h.pc = was;
        let Ok(i) = i else { return -1 };
        let slot = self.blocks[i].slot;
        if slot == 0 {
            return -1;
        }
        let at = (self.jit.base + slot as usize) as u32;
        self.h.tlb.jc[(pc >> 2) as usize & (crate::mem::JC - 1)] = Jc { tag: pc ^ self.h.jmix, slot: at, pad: 0 };
        at as i64
    }
}

/// Where control goes from a block at `at`, within the page: the branch target and what follows.
fn successors(at: u32, ops: &[Op]) -> [Option<u32>; 2] {
    let last = ops.last().unwrap();
    let pc = at + 4 * (ops.len() as u32 - 1);
    let within = |o: u64| (o < 0x1000).then_some(o as u32);
    let target = within((pc as u64).wrapping_add(last.imm));
    match last.kind {
        K::B | K::Bl => [target, None],
        K::Br | K::Blr | K::Ret | K::SysEnd | K::Udf => [None, None],
        _ if last.is_branch() => [target, within(pc as u64 + 4)],
        _ => [within(pc as u64 + 4), None],
    }
}

// ---- wasm encoding ----

pub(crate) fn uleb(out: &mut Vec<u8>, mut v: u64) {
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
        if (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0) {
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

/// Opcodes.
#[allow(dead_code)]
pub(crate) mod w {
    pub const BLOCK: u8 = 0x02;
    pub const LOOP: u8 = 0x03;
    pub const IF: u8 = 0x04;
    pub const ELSE: u8 = 0x05;
    pub const END: u8 = 0x0b;
    pub const BR: u8 = 0x0c;
    pub const RETURN: u8 = 0x0f;
    pub const CALL: u8 = 0x10;
    pub const RETURN_CALL_INDIRECT: u8 = 0x13;
    pub const UNREACHABLE: u8 = 0x00;
    pub const DROP: u8 = 0x1a;
    pub const SELECT: u8 = 0x1b;
    pub const GET: u8 = 0x20;
    pub const SET: u8 = 0x21;
    pub const TEE: u8 = 0x22;
    pub const I32_LOAD: u8 = 0x28;
    pub const I64_LOAD: u8 = 0x29;
    pub const I32_LOAD8_U: u8 = 0x2d;
    pub const I64_LOAD8_S: u8 = 0x30;
    pub const I64_LOAD8_U: u8 = 0x31;
    pub const I64_LOAD16_S: u8 = 0x32;
    pub const I64_LOAD16_U: u8 = 0x33;
    pub const I64_LOAD32_S: u8 = 0x34;
    pub const I64_LOAD32_U: u8 = 0x35;
    pub const I32_STORE: u8 = 0x36;
    pub const I64_STORE: u8 = 0x37;
    pub const I64_STORE8: u8 = 0x3c;
    pub const I64_STORE16: u8 = 0x3d;
    pub const I64_STORE32: u8 = 0x3e;
    pub const I32_CONST: u8 = 0x41;
    pub const I64_CONST: u8 = 0x42;
    pub const F32_CONST: u8 = 0x43;
    pub const F64_CONST: u8 = 0x44;
    pub const I32_EQZ: u8 = 0x45;
    pub const I32_EQ: u8 = 0x46;
    pub const I32_NE: u8 = 0x47;
    pub const I32_LT_S: u8 = 0x48;
    pub const I32_LT_U: u8 = 0x49;
    pub const I32_GT_S: u8 = 0x4a;
    pub const I64_EQZ: u8 = 0x50;
    pub const I64_EQ: u8 = 0x51;
    pub const I64_NE: u8 = 0x52;
    pub const I64_LT_S: u8 = 0x53;
    pub const I64_LT_U: u8 = 0x54;
    pub const I64_GT_S: u8 = 0x55;
    pub const I64_GT_U: u8 = 0x56;
    pub const I64_LE_U: u8 = 0x58;
    pub const I64_GE_S: u8 = 0x59;
    pub const I64_GE_U: u8 = 0x5a;
    pub const F32_NE: u8 = 0x5c;
    pub const F64_EQ: u8 = 0x61;
    pub const F64_NE: u8 = 0x62;
    pub const F64_LT: u8 = 0x63;
    pub const F64_GT: u8 = 0x64;
    pub const F64_LE: u8 = 0x65;
    pub const F64_GE: u8 = 0x66;
    pub const I32_ADD: u8 = 0x6a;
    pub const I32_SUB: u8 = 0x6b;
    pub const I32_MUL: u8 = 0x6c;
    pub const I32_DIV_S: u8 = 0x6d;
    pub const I32_DIV_U: u8 = 0x6e;
    pub const I32_AND: u8 = 0x71;
    pub const I32_OR: u8 = 0x72;
    pub const I32_XOR: u8 = 0x73;
    pub const I32_SHL: u8 = 0x74;
    pub const I32_SHR_S: u8 = 0x75;
    pub const I32_SHR_U: u8 = 0x76;
    pub const I32_ROTR: u8 = 0x78;
    pub const I32_CLZ: u8 = 0x67;
    pub const I64_CLZ: u8 = 0x79;
    pub const I64_ADD: u8 = 0x7c;
    pub const I64_SUB: u8 = 0x7d;
    pub const I64_MUL: u8 = 0x7e;
    pub const I64_DIV_S: u8 = 0x7f;
    pub const I64_DIV_U: u8 = 0x80;
    pub const I64_AND: u8 = 0x83;
    pub const I64_OR: u8 = 0x84;
    pub const I64_XOR: u8 = 0x85;
    pub const I64_SHL: u8 = 0x86;
    pub const I64_SHR_S: u8 = 0x87;
    pub const I64_SHR_U: u8 = 0x88;
    pub const I64_ROTR: u8 = 0x8a;
    pub const F32_ABS: u8 = 0x8b;
    pub const F32_NEG: u8 = 0x8c;
    pub const F32_CEIL: u8 = 0x8d;
    pub const F32_FLOOR: u8 = 0x8e;
    pub const F32_TRUNC: u8 = 0x8f;
    pub const F32_NEAREST: u8 = 0x90;
    pub const F32_SQRT: u8 = 0x91;
    pub const F32_ADD: u8 = 0x92;
    pub const F32_SUB: u8 = 0x93;
    pub const F32_MUL: u8 = 0x94;
    pub const F32_DIV: u8 = 0x95;
    pub const F64_ABS: u8 = 0x99;
    pub const F64_NEG: u8 = 0x9a;
    pub const F64_CEIL: u8 = 0x9b;
    pub const F64_FLOOR: u8 = 0x9c;
    pub const F64_TRUNC: u8 = 0x9d;
    pub const F64_NEAREST: u8 = 0x9e;
    pub const F64_SQRT: u8 = 0x9f;
    pub const F64_ADD: u8 = 0xa0;
    pub const F64_SUB: u8 = 0xa1;
    pub const F64_MUL: u8 = 0xa2;
    pub const F64_DIV: u8 = 0xa3;
    pub const I32_WRAP: u8 = 0xa7;
    pub const EXT32_S: u8 = 0xac; // i64.extend_i32_s
    pub const EXT32_U: u8 = 0xad; // i64.extend_i32_u
    pub const F32_FROM_I64_S: u8 = 0xb4;
    pub const F32_FROM_I64_U: u8 = 0xb5;
    pub const F32_DEMOTE: u8 = 0xb6;
    pub const F64_FROM_I32_S: u8 = 0xb7;
    pub const F64_FROM_I32_U: u8 = 0xb8;
    pub const F64_FROM_I64_S: u8 = 0xb9;
    pub const F64_FROM_I64_U: u8 = 0xba;
    pub const F64_PROMOTE: u8 = 0xbb;
    pub const I64_OF_F64: u8 = 0xbd;
    pub const F64_OF_I64: u8 = 0xbf;
    pub const I64_EXT8_S: u8 = 0xc2;
    pub const I64_EXT16_S: u8 = 0xc3;
    pub const I64_EXT32_S: u8 = 0xc4;
}
pub(crate) const VOID: u8 = 0x40;
pub(crate) const I32: u8 = 0x7f;
pub(crate) const I64: u8 = 0x7e;
pub(crate) const F32: u8 = 0x7d;
pub(crate) const F64: u8 = 0x7c;
pub(crate) const V128: u8 = 0x7b;

const F_LD: u8 = 0;
const F_ST: u8 = 1;
const F_FP: u8 = 2;
const F_STEP: u8 = 3;
const F_LOOKUP: u8 = 4;

// Locals: the parameters, then fixed ones, then guest registers as they are used.
const L_CPU: u32 = 0;
const L_PC: u32 = 1;
const L_LEFT: u32 = 2;
/// The page's virtual address.
const L_BASE: u32 = 3;
/// Address of the `Core` in linear memory; TLB entry on the way to an access; host address of one. In
/// the width of the memory.
const L_H: u32 = 4;
const L_TLB: u32 = 5;
const L_PTR: u32 = 6;
pub(crate) const L_HP: u32 = 7;
/// Context bits of TLB tags.
const L_MIX: u32 = 8;
/// Where a fault happened: offset in the page, and instructions to give back << 16.
const L_AT: u32 = 9;
const L_FA: u32 = 10;
const L_FB: u32 = 11;
const L_FOP: u32 = 12;
/// Whether the condition of the last conditional compare held.
const L_FC: u32 = 13;
pub(crate) const L_VA: u32 = 14;
pub(crate) const L_A: u32 = 15;
pub(crate) const L_B: u32 = 16;
const L_C: u32 = 17;
pub(crate) const L_I: u32 = 18;
pub(crate) const L_V: u32 = 19;
pub(crate) const L_W: u32 = 20;
pub(crate) const L_Y: u32 = 21;
pub(crate) const L_Z: u32 = 22;
pub(crate) const L_F64: u32 = 23;
pub(crate) const L_F32: u32 = 24;
const L_REGS: u32 = 25;

struct Target {
    mem64: bool,
    shared: bool,
    chain: bool,
    /// Offset of the `Core` in the `Cpu`.
    h: usize,
}

/// What is known about the flags while compiling.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fl {
    /// In the `Core`.
    Mem,
    /// In `L_FA` and `L_FB`, made by this operation.
    Known(u32),
    /// As `Known` if `L_FC`, else these bits.
    Ccmp(u32, u8),
    /// In `L_FOP`, `L_FA` and `L_FB`.
    Dyn,
}

/// What holds on entry to a basic block; found by compiling until nothing changes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct In {
    flags: Option<Fl>,
    /// Registers whose locals may be newer than the `Core`: x0..x30 and sp, then v0..v31 from bit 32.
    dirty: u64,
}

struct Node {
    at: u32,
    ops: Vec<Op>,
    /// Successors as (offset, node in the region).
    succ: [Option<(u32, Option<usize>)>; 2],
    idom: usize,
    /// Forward edges into it.
    forward: u32,
    loops: bool,
    kids: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum Label {
    Before(usize),
    Loop(usize),
    Chain,
    Fault,
    Other,
}

pub(crate) struct Gen<'a> {
    c: Vec<u8>,
    t: &'a Target,
    nodes: &'a [Node],
    labels: Vec<Label>,
    x: [u32; 32],
    v: [u32; 32],
    /// Types of the guest register locals.
    types: Vec<u8>,
    flags: Fl,
    dirty: u64,
    ins: Vec<In>,
    outs: Vec<In>,
    ops: &'a mut Vec<Op>,
    /// The op being compiled: offset in the page, and ops of its block from it on (itself included).
    at: u32,
    rest: u32,
    faults: bool,
    /// Registers written anywhere, for the fault path.
    all: u64,
}

const fn vbit(r: u32) -> u64 {
    1 << (32 + (r & 31))
}

impl Gen<'_> {
    pub fn op(&mut self, b: u8) {
        self.c.push(b);
    }
    pub fn ops(&mut self, b: &[u8]) {
        self.c.extend_from_slice(b);
    }
    /// A SIMD instruction.
    pub fn simd(&mut self, n: u32) {
        self.c.push(0xfd);
        uleb(&mut self.c, n as u64);
    }
    pub fn get(&mut self, l: u32) {
        self.c.push(w::GET);
        uleb(&mut self.c, l as u64);
    }
    pub fn set(&mut self, l: u32) {
        self.c.push(w::SET);
        uleb(&mut self.c, l as u64);
    }
    pub fn tee(&mut self, l: u32) {
        self.c.push(w::TEE);
        uleb(&mut self.c, l as u64);
    }
    pub fn i64c(&mut self, v: u64) {
        self.c.push(w::I64_CONST);
        sleb(&mut self.c, v as i64);
    }
    pub fn i32c(&mut self, v: i32) {
        self.c.push(w::I32_CONST);
        sleb(&mut self.c, v as i64);
    }
    /// A constant of the memory's address type.
    fn ptrc(&mut self, v: u64) {
        if self.t.mem64 { self.i64c(v) } else { self.i32c(v as i32) }
    }
    fn ptr_op(&mut self, op32: u8, op64: u8) {
        self.op(if self.t.mem64 { op64 } else { op32 });
    }
    /// Memory operand: unaligned, at a constant offset.
    pub fn mem(&mut self, op: u8, offset: usize) {
        self.c.push(op);
        self.c.push(0);
        uleb(&mut self.c, offset as u64);
    }
    pub fn simd_mem(&mut self, n: u32, offset: usize) {
        self.simd(n);
        self.c.push(0);
        uleb(&mut self.c, offset as u64);
    }
    fn open_as(&mut self, op: u8, ty: u8, l: Label) {
        self.c.push(op);
        self.c.push(ty);
        self.labels.push(l);
    }
    pub fn open(&mut self, op: u8, ty: u8) {
        self.open_as(op, ty, Label::Other);
    }
    pub fn els(&mut self) {
        self.c.push(w::ELSE);
    }
    pub fn close(&mut self) {
        self.c.push(w::END);
        self.labels.pop();
    }
    fn br(&mut self, l: Label) {
        let d = self.labels.iter().rev().position(|x| *x == l).expect("label in scope");
        self.c.push(w::BR);
        uleb(&mut self.c, d as u64);
    }
    pub fn call(&mut self, f: u8) {
        self.ops(&[w::CALL, f]);
    }

    // ---- registers ----

    fn xl(&mut self, r: u8) -> u32 {
        if self.x[r as usize] == 0 {
            self.types.push(I64);
            self.x[r as usize] = L_REGS + self.types.len() as u32 - 1;
        }
        self.x[r as usize]
    }
    fn vl(&mut self, r: u32) -> u32 {
        let r = (r & 31) as usize;
        if self.v[r] == 0 {
            self.types.push(V128);
            self.v[r] = L_REGS + self.types.len() as u32 - 1;
        }
        self.v[r]
    }
    /// Push a register, 64 bits.
    pub fn xr(&mut self, r: u8) {
        if r >= ZW {
            self.i64c(0);
        } else {
            let l = self.xl(r);
            self.get(l);
        }
    }
    /// Push its low half as an i32.
    pub fn wr(&mut self, r: u8) {
        if r >= ZW {
            self.i32c(0);
        } else {
            self.xr(r);
            self.op(w::I32_WRAP);
        }
    }
    /// Pop an i64 into a register.
    pub fn put(&mut self, r: u8) {
        if r >= ZW {
            self.op(w::DROP);
            return;
        }
        let l = self.xl(r);
        self.set(l);
        self.dirty |= 1 << r;
        self.all |= 1 << r;
    }
    /// Pop an i32, zero-extended.
    pub fn put32(&mut self, r: u8) {
        self.op(w::EXT32_U);
        self.put(r);
    }
    pub fn vr(&mut self, r: u32) {
        let l = self.vl(r);
        self.get(l);
    }
    pub fn vput(&mut self, r: u32) {
        let l = self.vl(r);
        self.set(l);
        self.dirty |= vbit(r);
        self.all |= vbit(r);
    }
    fn store_regs(&mut self, set: u64) {
        for r in 0..32u8 {
            if set >> r & 1 != 0 {
                self.get(L_H);
                self.xr(r);
                self.mem(w::I64_STORE, offset_of!(Core, x) + 8 * r as usize);
            }
        }
        for r in 0..32u32 {
            if set & vbit(r) != 0 {
                self.get(L_H);
                self.vr(r);
                self.simd_mem(0x0b, offset_of!(Core, v) + 16 * r as usize);
            }
        }
    }
    /// The helper that ran may have written these; their locals are made current again.
    fn reload_x(&mut self, r: u8) {
        if r < ZW {
            let l = self.xl(r);
            self.get(L_H);
            self.mem(w::I64_LOAD, offset_of!(Core, x) + 8 * r as usize);
            self.set(l);
            self.all |= 1 << r;
        }
    }
    fn reload_v(&mut self, r: u32) {
        let l = self.vl(r);
        self.get(L_H);
        self.simd_mem(0x00, offset_of!(Core, v) + 16 * (r & 31) as usize);
        self.set(l);
        self.all |= vbit(r);
    }

    // ---- flags ----

    fn flags_to_locals(&mut self) {
        match self.flags {
            Fl::Dyn => {}
            Fl::Mem => {
                for (l, op, o) in [(L_FOP, w::I32_LOAD, offset_of!(Core, fop)), (L_FA, w::I64_LOAD, offset_of!(Core, fa)), (L_FB, w::I64_LOAD, offset_of!(Core, fb))] {
                    self.get(L_H);
                    self.mem(op, o);
                    self.set(l);
                }
            }
            Fl::Known(op) => {
                self.i32c(op as i32);
                self.set(L_FOP);
            }
            Fl::Ccmp(op, nzcv) => {
                self.i32c(op as i32);
                self.i32c(f::PACKED as i32);
                self.get(L_FC);
                self.op(w::SELECT);
                self.set(L_FOP);
                self.get(L_FA);
                self.i64c((nzcv as u64) << 28);
                self.get(L_FC);
                self.op(w::SELECT);
                self.set(L_FA);
                self.get(L_FB);
                self.i64c(0);
                self.get(L_FC);
                self.op(w::SELECT);
                self.set(L_FB);
            }
        }
        self.flags = Fl::Dyn;
    }
    /// Write the flags to the `Core`, without forgetting what is known about them.
    fn spill_flags(&mut self) {
        let was = self.flags;
        if was == Fl::Mem {
            return;
        }
        if let Fl::Ccmp(..) = was {
            // This overwrites the locals: afterwards they are only good in the general form.
            self.flags_to_locals();
        }
        self.get(L_H);
        match was {
            Fl::Known(op) => self.i32c(op as i32),
            _ => self.get(L_FOP),
        }
        self.mem(w::I32_STORE, offset_of!(Core, fop));
        for (l, o) in [(L_FA, offset_of!(Core, fa)), (L_FB, offset_of!(Core, fb))] {
            self.get(L_H);
            self.get(l);
            self.mem(w::I64_STORE, o);
        }
    }
    fn known(&mut self, op: u32) {
        self.flags = Fl::Known(op);
    }

    /// Push whether a condition holds, as an i32.
    pub fn cond(&mut self, c: u8) {
        if c >> 1 == 7 {
            return self.i32c(1);
        }
        match self.flags {
            Fl::Known(op) => self.cond_op(op, c >> 1),
            Fl::Ccmp(op, nzcv) => {
                self.cond_op(op, c >> 1);
                self.get(L_FC);
                if cond_packed(c & !1, (nzcv as u64) << 28) {
                    self.op(w::I32_EQZ);
                    self.op(w::I32_OR);
                } else {
                    self.op(w::I32_AND);
                }
            }
            Fl::Mem | Fl::Dyn => {
                self.spill_flags();
                self.get(L_CPU);
                self.i64c(c as u64 & !1);
                self.i32c(COND as i32);
                self.call(F_LD);
                self.op(w::I32_WRAP);
            }
        }
        if c & 1 != 0 {
            self.op(w::I32_EQZ);
        }
    }

    fn ab(&mut self, op: u8) {
        self.get(L_FA);
        self.get(L_FB);
        self.op(op);
    }

    /// The condition pair `c` (EQ, CS, MI, VS, HI, GE, GT) for flags made by `op`.
    fn cond_op(&mut self, op: u32, c: u8) {
        match op {
            f::SUB64 | f::SUB32 => match c {
                0 => self.ab(w::I64_EQ),
                1 => self.ab(w::I64_GE_U),
                4 => self.ab(w::I64_GT_U),
                5 => self.ab(w::I64_GE_S),
                6 => self.ab(w::I64_GT_S),
                2 => {
                    self.ab(w::I64_SUB);
                    if op == f::SUB32 {
                        self.op(w::I64_EXT32_S);
                    }
                    self.i64c(0);
                    self.op(w::I64_LT_S);
                }
                _ if op == f::SUB32 => {
                    self.ab(w::I64_SUB);
                    self.ab(w::I64_SUB);
                    self.op(w::I64_EXT32_S);
                    self.op(w::I64_NE);
                }
                _ => {
                    self.ab(w::I64_XOR);
                    self.get(L_FA);
                    self.ab(w::I64_SUB);
                    self.ops(&[w::I64_XOR, w::I64_AND]);
                    self.i64c(0);
                    self.op(w::I64_LT_S);
                }
            },
            f::ADD32 => match c {
                0 => {
                    self.ab(w::I64_ADD);
                    self.ops(&[w::I32_WRAP, w::I32_EQZ]);
                }
                1 | 4 => {
                    self.ab(w::I64_ADD);
                    self.op(w::I32_WRAP);
                    self.get(L_FA);
                    self.ops(&[w::I32_WRAP, w::I32_LT_U]);
                    if c == 4 {
                        self.ab(w::I64_ADD);
                        self.op(w::I32_WRAP);
                        self.i32c(0);
                        self.ops(&[w::I32_NE, w::I32_AND]);
                    }
                }
                2 => {
                    self.ab(w::I64_ADD);
                    self.op(w::I32_WRAP);
                    self.i32c(0);
                    self.op(w::I32_LT_S);
                }
                3 => {
                    self.ab(w::I64_ADD);
                    self.ab(w::I64_ADD);
                    self.ops(&[w::I64_EXT32_S, w::I64_NE]);
                }
                _ => {
                    self.ab(w::I64_ADD);
                    self.i64c(0);
                    self.op(w::I64_GE_S);
                    if c == 6 {
                        self.ab(w::I64_ADD);
                        self.op(w::I32_WRAP);
                        self.i32c(0);
                        self.ops(&[w::I32_NE, w::I32_AND]);
                    }
                }
            },
            f::ADD64 => {
                let sum = |g: &mut Self| g.ab(w::I64_ADD);
                match c {
                    0 => {
                        sum(self);
                        self.op(w::I64_EQZ);
                    }
                    1 | 4 => {
                        sum(self);
                        self.get(L_FA);
                        self.op(w::I64_LT_U);
                        if c == 4 {
                            sum(self);
                            self.i64c(0);
                            self.ops(&[w::I64_NE, w::I32_AND]);
                        }
                    }
                    2 => {
                        sum(self);
                        self.i64c(0);
                        self.op(w::I64_LT_S);
                    }
                    _ => {
                        // overflow in the sign bit
                        sum(self);
                        self.tee(L_A);
                        self.get(L_FA);
                        self.op(w::I64_XOR);
                        self.get(L_A);
                        self.get(L_FB);
                        self.ops(&[w::I64_XOR, w::I64_AND]);
                        if c != 3 {
                            self.get(L_A);
                            self.op(w::I64_XOR);
                        }
                        self.i64c(0);
                        self.op(if c == 3 { w::I64_LT_S } else { w::I64_GE_S });
                        if c == 6 {
                            self.get(L_A);
                            self.i64c(0);
                            self.ops(&[w::I64_NE, w::I32_AND]);
                        }
                    }
                }
            }
            f::LOGIC => match c {
                0 => {
                    self.get(L_FA);
                    self.op(w::I64_EQZ);
                }
                1 | 3 | 4 => self.i32c(0),
                _ => {
                    self.get(L_FA);
                    self.i64c(0);
                    self.op([w::I64_LT_S, 0, 0, w::I64_GE_S, w::I64_GT_S][c as usize - 2]);
                }
            },
            f::FCMP => {
                let cmp = |g: &mut Self, op: u8| {
                    g.get(L_FA);
                    g.op(w::F64_OF_I64);
                    g.get(L_FB);
                    g.op(w::F64_OF_I64);
                    g.op(op);
                };
                match c {
                    0 => cmp(self, w::F64_EQ),
                    1 => {
                        cmp(self, w::F64_LT);
                        self.op(w::I32_EQZ);
                    }
                    2 => cmp(self, w::F64_LT),
                    4 => {
                        cmp(self, w::F64_LE);
                        self.op(w::I32_EQZ);
                    }
                    5 => cmp(self, w::F64_GE),
                    6 => cmp(self, w::F64_GT),
                    _ => {
                        for l in [L_FA, L_FB] {
                            self.get(l);
                            self.op(w::F64_OF_I64);
                            self.get(l);
                            self.op(w::F64_OF_I64);
                            self.op(w::F64_NE);
                        }
                        self.op(w::I32_OR);
                    }
                }
            }
            _ => {
                let bit = |g: &mut Self, n: u64| {
                    g.get(L_FA);
                    g.i64c(n);
                    g.ops(&[w::I64_SHR_U, w::I32_WRAP]);
                    g.i32c(1);
                    g.op(w::I32_AND);
                };
                match c {
                    0 => bit(self, 30),
                    1 => bit(self, 29),
                    2 => bit(self, 31),
                    3 => bit(self, 28),
                    4 => {
                        bit(self, 29);
                        bit(self, 30);
                        self.ops(&[w::I32_EQZ, w::I32_AND]);
                    }
                    _ => {
                        bit(self, 31);
                        bit(self, 28);
                        self.op(w::I32_EQ);
                        if c == 6 {
                            bit(self, 30);
                            self.ops(&[w::I32_EQZ, w::I32_AND]);
                        }
                    }
                }
            }
        }
    }

    // ---- leaving ----

    /// Leave for the interpreter's fault handling if a helper reported one.
    pub fn fault_check(&mut self) {
        self.faults = true;
        self.get(L_H);
        self.mem(w::I32_LOAD, offset_of!(Core, fault));
        self.open(w::IF, VOID);
        let was = self.flags;
        self.spill_flags();
        self.flags = was; // this path does not come back
        self.i32c((self.at | self.rest << 16) as i32);
        self.set(L_AT);
        self.br(Label::Fault);
        self.close();
    }

    /// Push the address `off` bytes into the page (or beyond it).
    fn page(&mut self, off: u64) {
        self.get(L_BASE);
        if off != 0 {
            self.i64c(off);
            self.op(w::I64_ADD);
        }
    }

    /// With the new pc in `L_PC`: write everything back and go there.
    fn leave(&mut self) {
        self.store_regs(self.dirty);
        self.spill_flags();
        self.br(Label::Chain);
    }

    /// Control goes from the current node to `succ[k]`.
    fn edge(&mut self, from: usize, k: usize) {
        let nodes = self.nodes;
        let (off, to) = nodes[from].succ[k].expect("successor");
        let to = to.expect("a node of the region");
        let back = self.labels.contains(&Label::Loop(to));
        if back {
            self.get(L_LEFT);
            self.i32c(0);
            self.op(w::I32_GT_S);
            self.op(w::I32_EQZ);
            self.open(w::IF, VOID);
            let was = self.flags;
            self.page(off as u64);
            self.set(L_PC);
            self.leave();
            self.flags = was;
            self.close();
        }
        if self.ins[to].flags == Some(Fl::Dyn) {
            self.flags_to_locals();
        }
        let out = &mut self.outs[to];
        out.flags = Some(match out.flags {
            None => self.flags,
            Some(x) if x == self.flags => x,
            _ => Fl::Dyn,
        });
        out.dirty |= self.dirty;
        if back {
            self.br(Label::Loop(to));
        } else if self.labels.contains(&Label::Before(to)) {
            self.br(Label::Before(to));
        } else {
            self.tree(to);
        }
    }

    /// Go to the `k`th place this block leads to, which is `target` bytes from the page's start.
    fn go(&mut self, n: usize, k: usize, target: u64) {
        let state = (self.flags, self.dirty);
        if self.nodes[n].succ[k].is_some_and(|s| s.1.is_some()) {
            self.edge(n, k);
        } else {
            self.page(target);
            self.set(L_PC);
            self.leave();
        }
        (self.flags, self.dirty) = state;
    }

    // ---- control flow ----

    /// The code of node `n` and all it dominates.
    fn tree(&mut self, n: usize) {
        let nodes = self.nodes;
        if nodes[n].loops {
            self.open_as(w::LOOP, VOID, Label::Loop(n));
        }
        // Nodes several paths lead to follow the block that holds those paths, nearest last.
        let merges: Vec<usize> = nodes[n].kids.iter().copied().filter(|k| nodes[*k].forward > 1).collect();
        for m in merges.iter().rev() {
            self.open_as(w::BLOCK, VOID, Label::Before(*m));
        }
        self.node(n);
        for m in merges {
            self.close();
            self.tree(m);
        }
        if nodes[n].loops {
            self.close();
        }
    }

    fn node(&mut self, n: usize) {
        let nodes = self.nodes;
        let node = &nodes[n];
        // Forward edges into it were compiled before it; loops' back edges are known from last time.
        let (a, b) = (self.ins[n], self.outs[n]);
        self.flags = match (a.flags, b.flags) {
            (Some(x), Some(y)) if x != y => Fl::Dyn,
            (Some(x), _) | (None, Some(x)) => x,
            _ => Fl::Mem,
        };
        self.dirty = a.dirty | b.dirty;
        let count = node.ops.len();
        self.get(L_LEFT);
        self.i32c(count as i32);
        self.op(w::I32_SUB);
        self.set(L_LEFT);
        for (i, o) in node.ops.iter().enumerate() {
            self.at = node.at + 4 * i as u32;
            self.rest = (count - i) as u32;
            if o.ends_block() {
                return self.terminator(n, o);
            }
            self.instr(o);
        }
        let end = node.at + 4 * count as u32;
        self.go(n, 0, end as u64);
    }

    fn terminator(&mut self, n: usize, o: &Op) {
        let target = (self.at as u64).wrapping_add(o.imm);
        let next = self.at as u64 + 4;
        match o.kind {
            K::B => return self.go(n, 0, target),
            K::Bl => {
                self.page(next);
                self.put(o.rd);
                return self.go(n, 0, target);
            }
            K::Br | K::Blr | K::Ret => {
                self.xr(o.rn);
                self.tee(L_PC);
                // Tagged addresses are for the interpreter's routine.
                self.i64c(48);
                self.op(w::I64_SHR_S);
                self.i64c(1);
                self.op(w::I64_ADD);
                self.i64c(1);
                self.op(w::I64_GT_U);
                self.open(w::IF, VOID);
                let state = (self.flags, self.dirty);
                self.step(o, true);
                (self.flags, self.dirty) = state;
                self.close();
                if o.kind == K::Blr {
                    self.page(next);
                    self.put(o.rd);
                }
                return self.leave();
            }
            K::SysEnd => {
                self.step(o, true);
                return;
            }
            K::Udf => {
                // The interpreter raises it.
                self.get(L_LEFT);
                self.i32c(self.rest as i32);
                self.op(w::I32_ADD);
                self.set(L_LEFT);
                self.store_regs(self.dirty);
                self.spill_flags();
                self.get(L_H);
                self.page(self.at as u64);
                self.mem(w::I64_STORE, offset_of!(Core, pc));
                self.get(L_LEFT);
                return self.op(w::RETURN);
            }
            K::Bcond => {
                if o.sh >> 1 == 7 {
                    return self.go(n, 0, target);
                }
                self.cond(o.sh);
            }
            K::Cbz64 | K::Cbnz64 => {
                self.xr(o.rn);
                self.op(w::I64_EQZ);
            }
            K::Cbz32 | K::Cbnz32 => {
                self.wr(o.rn);
                self.op(w::I32_EQZ);
            }
            _ => {
                self.xr(o.rn);
                self.i64c(1 << (o.amt & 63));
                self.ops(&[w::I64_AND, w::I64_EQZ]);
            }
        }
        let flip = matches!(o.kind, K::Cbnz64 | K::Cbnz32 | K::Tbnz);
        self.open(w::IF, VOID);
        if flip { self.go(n, 1, next) } else { self.go(n, 0, target) }
        self.els();
        if flip { self.go(n, 0, target) } else { self.go(n, 1, next) }
        self.close();
    }

    // ---- memory ----

    /// Access `size` bytes at `L_VA`: `fast` with the host address in `L_HP`, else `slow`. Both leave a
    /// value of type `ty`.
    pub fn access(&mut self, size: u32, write: bool, user: bool, ty: u8, fast: impl FnOnce(&mut Self), slow: impl FnOnce(&mut Self)) {
        self.get(L_TLB);
        self.get(L_VA);
        self.i64c(7);
        self.op(w::I64_SHR_U);
        let mask = (crate::mem::TLB as u64 - 1) * std::mem::size_of::<Entry>() as u64;
        if self.t.mem64 {
            self.i64c(mask);
            self.ops(&[w::I64_AND, w::I64_ADD]);
        } else {
            self.op(w::I32_WRAP);
            self.i32c(mask as i32);
            self.ops(&[w::I32_AND, w::I32_ADD]);
        }
        self.tee(L_PTR);
        self.mem(w::I64_LOAD, if write { offset_of!(Entry, w) } else { offset_of!(Entry, r) });
        self.get(L_VA);
        if size > 1 {
            self.i64c(size as u64 - 1);
            self.op(w::I64_ADD);
        }
        self.i64c(!0xfff);
        self.op(w::I64_AND);
        if user {
            self.get(L_H);
            self.mem(w::I64_LOAD, offset_of!(Core, umix));
        } else {
            self.get(L_MIX);
        }
        self.ops(&[w::I64_OR, w::I64_EQ]);
        self.open(w::IF, ty);
        self.get(L_VA);
        if !self.t.mem64 {
            self.op(w::I32_WRAP);
        }
        self.get(L_PTR);
        if self.t.mem64 {
            self.mem(w::I64_LOAD, offset_of!(Entry, add));
            self.op(w::I64_ADD);
        } else {
            self.mem(w::I32_LOAD, offset_of!(Entry, add));
            self.op(w::I32_ADD);
        }
        self.set(L_HP);
        fast(self);
        self.els();
        let was = self.flags;
        slow(self);
        self.flags = was;
        self.close();
    }

    /// Slow load of `size` bytes at `L_VA` + `off`, leaving an i64.
    pub fn slow_load(&mut self, size: u32, off: u64) {
        self.get(L_CPU);
        self.get(L_VA);
        if off != 0 {
            self.i64c(off);
            self.op(w::I64_ADD);
        }
        self.i32c(size as i32);
        self.call(F_LD);
        self.fault_check();
    }

    /// Slow store of the i64 `value` pushes.
    pub fn slow_store(&mut self, size: u32, off: u64, value: impl FnOnce(&mut Self)) {
        self.get(L_CPU);
        self.get(L_VA);
        if off != 0 {
            self.i64c(off);
            self.op(w::I64_ADD);
        }
        value(self);
        self.i32c(size as i32);
        self.call(F_ST);
        self.fault_check();
    }

    /// Put the address of a load or store in `L_VA`.
    pub fn address(&mut self, o: &Op) {
        self.xr(o.rn);
        match o.amt {
            mode::POST => {}
            mode::REG => {
                self.extended(o.rm, o.sh & 7);
                if o.sh >> 4 != 0 {
                    self.i64c((o.sh >> 4) as u64);
                    self.op(w::I64_SHL);
                }
                self.op(w::I64_ADD);
            }
            _ if o.imm != 0 => {
                self.i64c(o.imm);
                self.op(w::I64_ADD);
            }
            _ => {}
        }
        self.set(L_VA);
    }

    /// Update the base register after the access, if the addressing mode does.
    pub fn writeback(&mut self, o: &Op) {
        if o.amt == mode::PRE || o.amt == mode::POST {
            self.get(L_VA);
            if o.amt == mode::POST {
                self.i64c(o.imm);
                self.op(w::I64_ADD);
            }
            self.put(o.rn);
        }
    }

    fn load(&mut self, o: &Op, user: bool) {
        let sz = o.sz;
        let n = 1u32 << (sz & 3);
        let signed = sz & 4 != 0;
        self.access(
            n,
            false,
            user,
            I64,
            |g| {
                g.get(L_HP);
                g.mem([w::I64_LOAD8_U, w::I64_LOAD16_U, w::I64_LOAD32_U, w::I64_LOAD, w::I64_LOAD8_S, w::I64_LOAD16_S, w::I64_LOAD32_S][(sz & 7) as usize], 0);
            },
            |g| {
                g.slow_load(n | if user { USER } else { 0 }, 0);
                if signed {
                    g.op([w::I64_EXT8_S, w::I64_EXT16_S, w::I64_EXT32_S][(sz & 3) as usize]);
                }
            },
        );
        if signed && sz & 8 == 0 {
            self.i64c(0xffff_ffff);
            self.op(w::I64_AND);
        }
    }

    fn store(&mut self, n: u32, rd: u8, user: bool) {
        self.access(
            n,
            true,
            user,
            VOID,
            |g| {
                g.get(L_HP);
                g.xr(rd);
                g.mem([w::I64_STORE8, w::I64_STORE16, 0, w::I64_STORE32, 0, 0, 0, w::I64_STORE][n as usize - 1], 0);
            },
            |g| g.slow_store(n | if user { USER } else { 0 }, 0, |g| g.xr(rd)),
        );
    }

    // ---- integer instructions ----

    fn extended(&mut self, r: u8, option: u8) {
        self.xr(r);
        match option & 7 {
            0 => {
                self.i64c(0xff);
                self.op(w::I64_AND);
            }
            1 => {
                self.i64c(0xffff);
                self.op(w::I64_AND);
            }
            2 => {
                self.i64c(0xffff_ffff);
                self.op(w::I64_AND);
            }
            4 => self.op(w::I64_EXT8_S),
            5 => self.op(w::I64_EXT16_S),
            6 => self.op(w::I64_EXT32_S),
            _ => {}
        }
    }

    /// Push the shifted or extended second operand (high bits of a 32-bit one are junk).
    fn operand2(&mut self, o: &Op, sf: bool) {
        let n = o.amt as u64 & 63;
        if o.sh >= ext::EXT {
            self.extended(o.rm, o.sh & 7);
            if n != 0 {
                self.i64c(n);
                self.op(w::I64_SHL);
            }
            return;
        }
        if sf || o.sh == ext::LSL {
            self.xr(o.rm);
            if n != 0 {
                self.i64c(n);
                self.op([w::I64_SHL, w::I64_SHR_U, w::I64_SHR_S, w::I64_ROTR][o.sh as usize]);
            }
        } else {
            self.wr(o.rm);
            if n != 0 {
                self.i32c(n as i32);
                self.op([w::I32_SHL, w::I32_SHR_U, w::I32_SHR_S, w::I32_ROTR][o.sh as usize]);
            }
            self.op(w::EXT32_U);
        }
    }

    fn low32(&mut self) {
        self.i64c(0xffff_ffff);
        self.op(w::I64_AND);
    }

    /// 32-bit operation on two registers.
    fn rr32(&mut self, o: &Op, op: u8) {
        self.wr(o.rn);
        self.wr(o.rm);
        self.op(op);
        self.put32(o.rd);
    }
    fn rr64(&mut self, o: &Op, op: u8) {
        self.xr(o.rn);
        self.xr(o.rm);
        self.op(op);
        self.put(o.rd);
    }
    fn ri64(&mut self, o: &Op, op: u8) {
        self.xr(o.rn);
        self.i64c(o.imm);
        self.op(op);
        self.put(o.rd);
    }

    /// rd = fa op fb, unless nobody wants it.
    fn flag_result(&mut self, o: &Op, op: u8, sf: bool) {
        if o.rd >= ZW {
            return;
        }
        self.ab(op);
        if !sf {
            self.low32();
        }
        self.put(o.rd);
    }

    /// Set the flag operands from rn and what `b` pushes, sign-extended for 32-bit forms.
    fn flag_ops(&mut self, rn: u8, sf: bool, b: impl FnOnce(&mut Self)) {
        self.xr(rn);
        if !sf {
            self.op(w::I64_EXT32_S);
        }
        b(self);
        self.set(L_FB);
        self.set(L_FA);
    }

    fn instr(&mut self, o: &Op) {
        let sf = o.sz & 1 != 0;
        match o.kind {
            K::Nop => {}
            K::MovI => {
                self.i64c(o.imm);
                self.put(o.rd);
            }
            K::Adr => {
                self.page((self.at as u64).wrapping_add(o.imm));
                self.put(o.rd);
            }
            K::Adrp => {
                self.page(o.imm);
                self.put(o.rd);
            }
            K::MovK => {
                self.xr(o.rn);
                self.i64c(!(0xffff << (o.amt & 63)) & if sf { u64::MAX } else { 0xffff_ffff });
                self.op(w::I64_AND);
                self.i64c(o.imm);
                self.op(w::I64_OR);
                self.put(o.rd);
            }
            K::Mov64 => {
                self.xr(o.rm);
                self.put(o.rd);
            }
            K::Mov32 => {
                self.xr(o.rm);
                self.low32();
                self.put(o.rd);
            }
            K::AddI64 => self.ri64(o, w::I64_ADD),
            K::AndI => self.ri64(o, w::I64_AND),
            K::OrrI64 => self.ri64(o, w::I64_OR),
            K::EorI64 => self.ri64(o, w::I64_XOR),
            K::AddI32 | K::OrrI32 | K::EorI32 => {
                self.wr(o.rn);
                self.i32c(o.imm as i32);
                self.op(match o.kind {
                    K::AddI32 => w::I32_ADD,
                    K::OrrI32 => w::I32_OR,
                    _ => w::I32_XOR,
                });
                self.put32(o.rd);
            }
            K::SubsI64 | K::SubsI32 | K::AddsI64 | K::AddsI32 => {
                let sf = matches!(o.kind, K::SubsI64 | K::AddsI64);
                let sub = matches!(o.kind, K::SubsI64 | K::SubsI32);
                self.flag_ops(o.rn, sf, |g| g.i64c(o.imm));
                self.known(match (sub, sf) {
                    (true, true) => f::SUB64,
                    (true, false) => f::SUB32,
                    (false, true) => f::ADD64,
                    _ => f::ADD32,
                });
                self.flag_result(o, if sub { w::I64_SUB } else { w::I64_ADD }, sf);
            }
            K::Subs64 | K::Subs32 => {
                let sf = o.kind == K::Subs64;
                self.flag_ops(o.rn, sf, |g| {
                    g.xr(o.rm);
                    if !sf {
                        g.op(w::I64_EXT32_S);
                    }
                });
                self.known(if sf { f::SUB64 } else { f::SUB32 });
                self.flag_result(o, w::I64_SUB, sf);
            }
            K::AndsI => {
                self.xr(o.rn);
                self.i64c(o.imm);
                self.op(w::I64_AND);
                self.logic_flags(o, sf);
            }
            K::Add64 => self.rr64(o, w::I64_ADD),
            K::Sub64 => self.rr64(o, w::I64_SUB),
            K::And64 => self.rr64(o, w::I64_AND),
            K::Orr64 => self.rr64(o, w::I64_OR),
            K::Eor64 => self.rr64(o, w::I64_XOR),
            K::Add32 => self.rr32(o, w::I32_ADD),
            K::Sub32 => self.rr32(o, w::I32_SUB),
            K::And32 => self.rr32(o, w::I32_AND),
            K::Orr32 => self.rr32(o, w::I32_OR),
            K::Eor32 => self.rr32(o, w::I32_XOR),
            K::Alu64 | K::Alu32 => self.alu(o, o.kind == K::Alu64),
            K::Adc => {
                if o.sz & 4 != 0 {
                    return self.step(o, false);
                }
                self.cond(2); // CS
                self.op(w::EXT32_U);
                self.xr(o.rn);
                self.op(w::I64_ADD);
                self.xr(o.rm);
                if o.sz & 2 != 0 {
                    self.i64c(u64::MAX);
                    self.op(w::I64_XOR);
                }
                self.op(w::I64_ADD);
                if !sf {
                    self.low32();
                }
                self.put(o.rd);
            }
            K::CcmpR | K::CcmpI => {
                self.cond(o.sh);
                self.set(L_FC);
                self.flag_ops(o.rn, sf, |g| {
                    if o.kind == K::CcmpI {
                        g.i64c(o.imm);
                    } else {
                        g.xr(o.rm);
                        if !sf {
                            g.op(w::I64_EXT32_S);
                        }
                    }
                });
                self.flags = Fl::Ccmp(
                    match (sf, o.sz & 2 != 0) {
                        (true, true) => f::SUB64,
                        (true, false) => f::ADD64,
                        (false, true) => f::SUB32,
                        (false, false) => f::ADD32,
                    },
                    o.amt,
                );
            }
            K::Csel => {
                self.xr(o.rn);
                self.xr(o.rm);
                match o.amt {
                    0 => {}
                    1 => {
                        self.i64c(1);
                        self.op(w::I64_ADD);
                    }
                    2 => {
                        self.i64c(u64::MAX);
                        self.op(w::I64_XOR);
                    }
                    _ => {
                        self.set(L_B);
                        self.i64c(0);
                        self.get(L_B);
                        self.op(w::I64_SUB);
                    }
                }
                self.cond(o.sh);
                self.op(w::SELECT);
                if o.sz == 0 {
                    self.low32();
                }
                self.put(o.rd);
            }
            K::Ubfx | K::Ubfiz | K::Lsl64 | K::Lsr64 => {
                self.xr(o.rn);
                if o.amt != 0 {
                    self.i64c(o.amt as u64 & 63);
                    self.op(if matches!(o.kind, K::Ubfx | K::Lsr64) { w::I64_SHR_U } else { w::I64_SHL });
                }
                if matches!(o.kind, K::Ubfx | K::Ubfiz) {
                    self.i64c(o.imm);
                    self.op(w::I64_AND);
                }
                self.put(o.rd);
            }
            K::Sbf64 | K::Sbf32 => {
                self.xr(o.rn);
                match (o.amt, o.sh) {
                    (32, 32) => self.op(w::I64_EXT32_S),
                    (48, 48) => self.op(w::I64_EXT16_S),
                    (56, 56) => self.op(w::I64_EXT8_S),
                    _ => {
                        if o.amt != 0 {
                            self.i64c(o.amt as u64 & 63);
                            self.op(w::I64_SHL);
                        }
                        self.i64c(o.sh as u64 & 63);
                        self.op(w::I64_SHR_S);
                    }
                }
                if o.kind == K::Sbf32 {
                    self.low32();
                }
                self.put(o.rd);
            }
            K::BfmL | K::BfmR => {
                self.xr(o.rn);
                if o.amt != 0 {
                    self.i64c(o.amt as u64 & 63);
                    self.op(if o.kind == K::BfmL { w::I64_SHL } else { w::I64_SHR_U });
                }
                let m = if sf { u64::MAX } else { 0xffff_ffff };
                self.i64c(o.imm & m);
                self.op(w::I64_AND);
                self.xr(o.rd);
                self.i64c(!o.imm & m);
                self.ops(&[w::I64_AND, w::I64_OR]);
                self.put(o.rd);
            }
            K::Extr64 => {
                if o.rn == o.rm {
                    self.xr(o.rm);
                    self.i64c(o.amt as u64);
                    self.op(w::I64_ROTR);
                } else {
                    self.xr(o.rm);
                    if o.amt != 0 {
                        self.i64c(o.amt as u64);
                        self.op(w::I64_SHR_U);
                        self.xr(o.rn);
                        self.i64c(64 - o.amt as u64);
                        self.ops(&[w::I64_SHL, w::I64_OR]);
                    }
                }
                self.put(o.rd);
            }
            K::Extr32 => {
                self.xr(o.rn);
                self.i64c(32);
                self.op(w::I64_SHL);
                self.xr(o.rm);
                self.low32();
                self.op(w::I64_OR);
                self.i64c(o.amt as u64);
                self.op(w::I64_SHR_U);
                self.low32();
                self.put(o.rd);
            }
            K::Madd64 | K::Madd32 => {
                self.xr(o.ra);
                self.xr(o.rn);
                self.xr(o.rm);
                self.op(w::I64_MUL);
                self.op(if sf { w::I64_SUB } else { w::I64_ADD });
                if o.kind == K::Madd32 {
                    self.low32();
                }
                self.put(o.rd);
            }
            K::Mull => {
                self.xr(o.ra);
                for r in [o.rn, o.rm] {
                    self.extended(r, if sf { 2 } else { 6 });
                }
                self.op(w::I64_MUL);
                self.op(if o.sz & 2 != 0 { w::I64_SUB } else { w::I64_ADD });
                self.put(o.rd);
            }
            K::Mulh => self.mulh(o),
            K::Div => self.div(o),
            K::Shv => {
                if sf {
                    self.xr(o.rn);
                    self.xr(o.rm);
                    self.op([w::I64_SHL, w::I64_SHR_U, w::I64_SHR_S, w::I64_ROTR][o.sh as usize]);
                    self.put(o.rd);
                } else {
                    self.rr32(o, [w::I32_SHL, w::I32_SHR_U, w::I32_SHR_S, w::I32_ROTR][o.sh as usize]);
                }
            }
            K::Dp1 => self.dp1(o),
            K::Ldr64I | K::Ldr32I | K::Ldr8I | K::Ldr | K::LdrT => {
                let mut o = *o;
                match o.kind {
                    K::Ldr64I => (o.sz, o.amt) = (3, mode::OFF),
                    K::Ldr32I => (o.sz, o.amt) = (2, mode::OFF),
                    K::Ldr8I => (o.sz, o.amt) = (0, mode::OFF),
                    K::LdrT => o.amt = mode::OFF,
                    _ => {}
                }
                self.address(&o);
                self.load(&o, o.kind == K::LdrT);
                self.writeback(&o);
                self.put(o.rd);
            }
            K::LdrLit => {
                self.page((self.at as u64).wrapping_add(o.imm));
                self.set(L_VA);
                self.load(&Op { sz: if o.sz & 4 != 0 { o.sz | 8 } else { o.sz }, ..*o }, false);
                self.put(o.rd);
            }
            K::Str64I | K::Str32I | K::Str8I | K::Str | K::StrT => {
                let mut o = *o;
                match o.kind {
                    K::Str64I => (o.sz, o.amt) = (3, mode::OFF),
                    K::Str32I => (o.sz, o.amt) = (2, mode::OFF),
                    K::Str8I => (o.sz, o.amt) = (0, mode::OFF),
                    K::StrT => o.amt = mode::OFF,
                    _ => {}
                }
                self.address(&o);
                self.store(1 << (o.sz & 3), o.rd, o.kind == K::StrT);
                self.writeback(&o);
            }
            K::Ldp => {
                self.address(o);
                let n = 1u32 << (o.sz & 3);
                let l = match (n, o.sz & 4 != 0) {
                    (8, _) => w::I64_LOAD,
                    (_, true) => w::I64_LOAD32_S,
                    _ => w::I64_LOAD32_U,
                };
                self.access(
                    2 * n,
                    false,
                    false,
                    VOID,
                    |g| {
                        for (k, t) in [(0, L_A), (n, L_B)] {
                            g.get(L_HP);
                            g.mem(l, k as usize);
                            g.set(t);
                        }
                    },
                    |g| {
                        for (k, t) in [(0, L_A), (n, L_B)] {
                            g.slow_load(n, k as u64);
                            if l == w::I64_LOAD32_S {
                                g.op(w::I64_EXT32_S);
                            }
                            g.set(t);
                        }
                    },
                );
                self.writeback(o);
                self.get(L_A);
                self.put(o.rd);
                self.get(L_B);
                self.put(o.ra);
            }
            K::Stp => {
                self.address(o);
                let n = 1u32 << (o.sz & 3);
                self.access(
                    2 * n,
                    true,
                    false,
                    VOID,
                    |g| {
                        for (k, r) in [(0, o.rd), (n, o.ra)] {
                            g.get(L_HP);
                            g.xr(r);
                            g.mem(if n == 8 { w::I64_STORE } else { w::I64_STORE32 }, k as usize);
                        }
                    },
                    |g| {
                        for (k, r) in [(0, o.rd), (n, o.ra)] {
                            g.slow_store(n, k as u64, |g| g.xr(r));
                        }
                    },
                );
                self.writeback(o);
            }
            K::Barrier => {
                if self.t.shared {
                    self.ops(&[0xfe, 0x03, 0x00]);
                }
            }
            K::Sys => self.system(o),
            K::Simd => self.simd_op(o.inst),
            K::SimdMem => {
                if !self.v_multiple(o.inst) {
                    self.fallback(o.inst, true)
                }
            }
            K::LdrV | K::StrV | K::LdrVLit | K::LdpV | K::StpV => self.v_mem(o),
            _ => self.step(o, false),
        }
    }

    /// The i64 on the stack is the result of a logical operation that sets the flags.
    fn logic_flags(&mut self, o: &Op, sf: bool) {
        if !sf {
            self.op(w::I64_EXT32_S);
        }
        self.set(L_FA);
        self.i64c(0);
        self.set(L_FB);
        self.known(f::LOGIC);
        if o.rd < ZW {
            self.get(L_FA);
            if !sf {
                self.low32();
            }
            self.put(o.rd);
        }
    }

    fn alu(&mut self, o: &Op, sf: bool) {
        match o.sz {
            alu::ADDS | alu::SUBS => {
                self.flag_ops(o.rn, sf, |g| {
                    g.operand2(o, sf);
                    if !sf {
                        g.op(w::I64_EXT32_S);
                    }
                });
                let sub = o.sz == alu::SUBS;
                self.known(match (sub, sf) {
                    (true, true) => f::SUB64,
                    (true, false) => f::SUB32,
                    (false, true) => f::ADD64,
                    _ => f::ADD32,
                });
                self.flag_result(o, if sub { w::I64_SUB } else { w::I64_ADD }, sf);
            }
            _ => {
                self.xr(o.rn);
                self.operand2(o, sf);
                if matches!(o.sz, alu::BIC | alu::ORN | alu::EON | alu::BICS) {
                    self.i64c(u64::MAX);
                    self.op(w::I64_XOR);
                }
                self.op(match o.sz {
                    alu::ADD => w::I64_ADD,
                    alu::SUB => w::I64_SUB,
                    alu::AND | alu::BIC | alu::ANDS | alu::BICS => w::I64_AND,
                    alu::ORR | alu::ORN => w::I64_OR,
                    _ => w::I64_XOR,
                });
                if matches!(o.sz, alu::ANDS | alu::BICS) {
                    return self.logic_flags(o, sf);
                }
                if !sf {
                    self.low32();
                }
                self.put(o.rd);
            }
        }
    }

    fn mulh(&mut self, o: &Op) {
        // Schoolbook, in halves: L_C = ah*bl + (al*bl >> 32), then al*bh + low(L_C)
        let part = |g: &mut Self, r: u8, hi: bool| {
            g.xr(r);
            if hi {
                g.i64c(32);
                g.op(w::I64_SHR_U);
            } else {
                g.low32();
            }
        };
        let hi = |g: &mut Self| {
            g.i64c(32);
            g.op(w::I64_SHR_U);
        };
        part(self, o.rn, true);
        part(self, o.rm, false);
        self.op(w::I64_MUL);
        part(self, o.rn, false);
        part(self, o.rm, false);
        self.op(w::I64_MUL);
        hi(self);
        self.op(w::I64_ADD);
        self.set(L_C);
        part(self, o.rn, false);
        part(self, o.rm, true);
        self.op(w::I64_MUL);
        self.get(L_C);
        self.low32();
        self.op(w::I64_ADD);
        hi(self);
        self.get(L_C);
        hi(self);
        self.op(w::I64_ADD);
        part(self, o.rn, true);
        part(self, o.rm, true);
        self.ops(&[w::I64_MUL, w::I64_ADD]);
        if o.sz & 1 == 0 {
            // signed: take off the other operand for each negative one
            for (a, b) in [(o.rn, o.rm), (o.rm, o.rn)] {
                self.xr(a);
                self.i64c(63);
                self.op(w::I64_SHR_S);
                self.xr(b);
                self.ops(&[w::I64_AND, w::I64_SUB]);
            }
        }
        self.put(o.rd);
    }

    fn div(&mut self, o: &Op) {
        let (sf, signed) = (o.sz & 1 != 0, o.sz & 2 != 0);
        for (r, l) in [(o.rn, L_A), (o.rm, L_B)] {
            self.xr(r);
            if !sf {
                if signed {
                    self.op(w::I64_EXT32_S);
                } else {
                    self.low32();
                }
            }
            self.set(l);
        }
        self.get(L_B);
        self.op(w::I64_EQZ);
        self.open(w::IF, I64);
        self.i64c(0);
        self.els();
        if signed && sf {
            // The one quotient that does not fit is where wasm traps.
            self.get(L_B);
            self.i64c(u64::MAX);
            self.op(w::I64_EQ);
            self.open(w::IF, I64);
            self.i64c(0);
            self.get(L_A);
            self.op(w::I64_SUB);
            self.els();
        }
        self.get(L_A);
        self.get(L_B);
        if sf {
            self.op(if signed { w::I64_DIV_S } else { w::I64_DIV_U });
        } else if signed {
            self.op(w::I64_DIV_S); // in 64 bits it always fits
            self.low32();
        } else {
            self.op(w::I32_WRAP);
            self.set(L_I);
            self.op(w::I32_WRAP);
            self.get(L_I);
            self.ops(&[w::I32_DIV_U, w::EXT32_U]);
        }
        if signed && sf {
            self.close();
        }
        self.close();
        self.put(o.rd);
    }

    /// Reverse bytes of the i64 on the stack within groups of `group` bytes.
    fn swap_bytes(&mut self, group: u8) {
        self.simd(0x12); // i64x2.splat
        self.tee(L_V);
        self.get(L_V);
        self.simd(0x0d);
        for i in 0..16u8 {
            self.op(i ^ (group - 1));
        }
        self.simd(0x1d); // i64x2.extract_lane
        self.op(0);
    }

    fn dp1(&mut self, o: &Op) {
        let sf = o.sz & 1 != 0;
        self.xr(o.rn);
        match o.sh {
            0 => {
                for (m, n) in [(0x5555_5555_5555_5555, 1), (0x3333_3333_3333_3333, 2), (0x0f0f_0f0f_0f0f_0f0f, 4)] {
                    self.tee(L_A);
                    self.i64c(n);
                    self.op(w::I64_SHR_U);
                    self.i64c(m);
                    self.op(w::I64_AND);
                    self.get(L_A);
                    self.i64c(m);
                    self.op(w::I64_AND);
                    self.i64c(n);
                    self.ops(&[w::I64_SHL, w::I64_OR]);
                }
                self.swap_bytes(if sf { 8 } else { 4 });
            }
            1 => self.swap_bytes(2),
            2 => self.swap_bytes(4),
            3 => self.swap_bytes(8),
            _ => {
                if sf {
                    if o.sh == 5 {
                        self.tee(L_A);
                        self.get(L_A);
                        self.i64c(1);
                        self.ops(&[w::I64_SHR_S, w::I64_XOR]);
                        self.i64c(1);
                        self.op(w::I64_SHL);
                        self.i64c(1);
                        self.op(w::I64_OR);
                    }
                    self.op(w::I64_CLZ);
                } else {
                    self.op(w::I32_WRAP);
                    if o.sh == 5 {
                        self.tee(L_I);
                        self.get(L_I);
                        self.i32c(1);
                        self.ops(&[w::I32_SHR_S, w::I32_XOR]);
                        self.i32c(1);
                        self.op(w::I32_SHL);
                        self.i32c(1);
                        self.op(w::I32_OR);
                    }
                    self.ops(&[w::I32_CLZ, w::EXT32_U]);
                }
                return self.put(o.rd);
            }
        }
        if !sf {
            self.low32();
        }
        self.put(o.rd);
    }

    // ---- helpers ----

    /// Have the interpreter run `o`. `last`: do not carry on after it.
    fn step(&mut self, o: &Op, last: bool) {
        self.store_regs(self.dirty);
        self.spill_flags();
        self.get(L_H);
        self.page(self.at as u64);
        self.mem(w::I64_STORE, offset_of!(Core, pc));
        self.get(L_H);
        self.get(L_LEFT);
        self.i32c(self.rest as i32);
        self.op(w::I32_ADD);
        self.mem(w::I32_STORE, offset_of!(Core, left));
        self.get(L_H);
        self.i32c(self.ops.len() as i32);
        self.mem(w::I32_STORE, offset_of!(Core, pad));
        // A tagged branch target: the interpreter does the whole branch.
        self.ops.push(*o);
        self.get(L_CPU);
        self.call(F_STEP);
        if last {
            self.op(w::DROP);
        } else {
            self.open(w::IF, VOID);
        }
        self.get(L_H);
        self.mem(w::I32_LOAD, offset_of!(Core, left));
        self.op(w::RETURN);
        if last {
            return;
        }
        self.close();
        self.dirty = 0;
        self.flags = Fl::Mem;
        let next = |r: u8| if r < 30 { r + 1 } else { ZW };
        match o.kind {
            K::Casp => [o.rm, next(o.rm)].into_iter().for_each(|r| self.reload_x(r)),
            K::Cas | K::Stx | K::Stxp => self.reload_x(o.rm),
            K::Ldxp => [o.rd, o.ra].into_iter().for_each(|r| self.reload_x(r)),
            _ => self.reload_x(o.rd),
        }
        if o.kind == K::Sys {
            self.get(L_H);
            self.mem(w::I64_LOAD, offset_of!(Core, mix));
            self.set(L_MIX);
        }
    }

    /// Call `Cpu::sha_or_pmull`: no decoding, and it cannot fault.
    pub fn sha_or_pmull(&mut self, i: u32) {
        let rd = i & 31;
        self.store_regs((vbit(i >> 5 & 31) | vbit(i >> 16 & 31) | vbit(rd)) & self.dirty);
        self.get(L_CPU);
        self.i32c(i as i32);
        self.i32c(2);
        self.call(F_FP);
        self.reload_v(rd);
        self.dirty &= !vbit(rd);
    }

    /// Have the interpreter run a SIMD or FP instruction, passing only the registers it names.
    pub fn fallback(&mut self, i: u32, mem: bool) {
        let (rn, rm, rd, ra) = (i >> 5 & 31, i >> 16 & 31, i & 31, i >> 10 & 31);
        let mut pass = 0u64;
        if mem {
            for r in [rn, rm] {
                pass |= 1 << r;
            }
            (0..4).for_each(|k| pass |= vbit(rd + k));
        } else {
            pass |= 1 << rn | vbit(rm) | vbit(ra) | vbit(rd);
            (0..4).for_each(|k| pass |= vbit(rn + k)); // tbl reads up to four
        }
        self.store_regs(pass & self.dirty);
        self.get(L_CPU);
        self.i32c(i as i32);
        self.i32c(mem as i32);
        self.call(F_FP);
        self.fault_check();
        if mem {
            if i >> 23 & 1 != 0 {
                self.reload_x(rn as u8);
                self.dirty &= !(1 << rn);
            }
            if i >> 22 & 1 != 0 {
                for k in 0..4 {
                    self.reload_v(rd + k);
                    self.dirty &= !vbit(rd + k);
                }
            }
        } else if crate::jit_simd::writes_x(i) {
            if rd != 31 {
                self.reload_x(rd as u8);
                self.dirty &= !(1 << rd);
            }
        } else {
            self.reload_v(rd);
            self.dirty &= !vbit(rd);
        }
    }

    fn sreg(&mut self, op: u8, field: usize) {
        self.mem(op, offset_of!(Core, s) + field);
    }

    /// The system instructions common in hot paths; the rest are the interpreter's.
    fn system(&mut self, o: &Op) {
        let read = o.inst >> 21 & 1 != 0;
        let imm = o.inst >> 19 & 3 == 0;
        let k = sys::key(o.inst);
        // Privileged ones trap at EL0; those here are readable there.
        let field = match k {
            _ if imm => None,
            sys::TPIDR_EL0 => Some(offset_of!(sys::Sregs, tpidr_el0)),
            sys::TPIDRRO_EL0 if read => Some(offset_of!(sys::Sregs, tpidrro_el0)),
            _ => None,
        };
        if let Some(at) = field {
            self.get(L_H);
            if read {
                self.sreg(w::I64_LOAD, at);
                self.put(o.rd);
            } else {
                self.xr(o.rn);
                self.sreg(w::I64_STORE, at);
            }
            return;
        }
        let el1 = match k {
            _ if imm => None,
            sys::TPIDR_EL1 if read => Some(offset_of!(Core, s) + offset_of!(sys::Sregs, tpidr_el1)),
            // The bank that is not in use (EL1 runs on SP_EL1).
            sys::SP_EL0 if read => Some(offset_of!(Core, s) + offset_of!(sys::Sregs, sp_el0)),
            sys::DAIF if read => Some(offset_of!(Core, daif)),
            _ => None,
        };
        if let Some(at) = el1 {
            // Only in EL1 on its own stack pointer.
            self.get(L_H);
            self.mem(w::I32_LOAD8_U, offset_of!(Core, spsel));
            self.get(L_H);
            self.mem(w::I32_LOAD8_U, offset_of!(Core, el));
            self.op(w::I32_AND);
            self.open(w::IF, VOID);
            self.get(L_H);
            self.mem(w::I64_LOAD, at);
            let l = if o.rd < ZW { self.xl(o.rd) } else { L_A };
            self.set(l);
            self.els();
            let state = (self.flags, self.dirty);
            self.step(o, true);
            (self.flags, self.dirty) = state;
            self.close();
            if o.rd < ZW {
                self.dirty |= 1 << o.rd;
                self.all |= 1 << o.rd;
            }
            return;
        }
        self.step(o, false);
    }

    /// LD1 and ST1 of one to four whole registers; false for the other structure loads and stores.
    fn v_multiple(&mut self, i: u32) -> bool {
        let regs = match i >> 12 & 15 {
            7 => 1,
            10 => 2,
            6 => 3,
            2 => 4,
            _ => return false,
        };
        let (post, load, rm, rn, rt) = (i >> 23 & 1 != 0, i >> 22 & 1 != 0, (i >> 16 & 31) as u8, (i >> 5 & 31) as u8, i & 31);
        if i >> 24 & 1 != 0 || i >> 21 & 1 != 0 || !post && rm != 0 {
            return false;
        }
        let q = i >> 30 & 1 != 0;
        let (n, words) = if q { (16, 2) } else { (8, 1) };
        let temps = [L_V, L_W, L_Y, L_Z];
        self.xr(rn);
        self.set(L_VA);
        self.access(
            regs * n,
            !load,
            false,
            VOID,
            |g| {
                for k in 0..regs {
                    g.get(L_HP);
                    if load {
                        g.simd_mem(if q { 0x00 } else { 0x5d }, (k * n) as usize);
                        g.set(temps[k as usize]);
                    } else {
                        g.vr(rt + k & 31);
                        g.simd_mem(if q { 0x0b } else { 0x5b }, (k * n) as usize);
                        if !q {
                            g.op(0);
                        }
                    }
                }
            },
            |g| {
                for k in 0..regs {
                    if load {
                        g.vzero();
                        g.set(temps[k as usize]);
                    }
                    for h in 0..words {
                        let at = (k * n + 8 * h) as u64;
                        if load {
                            g.slow_load(8, at);
                            g.set(L_A);
                            g.get(temps[k as usize]);
                            g.get(L_A);
                            g.simd(0x1e);
                            g.op(h as u8);
                            g.set(temps[k as usize]);
                        } else {
                            g.slow_store(8, at, |g| {
                                g.vr(rt + k & 31);
                                g.simd(0x1d);
                                g.op(h as u8);
                            });
                        }
                    }
                }
            },
        );
        if post {
            self.get(L_VA);
            if rm == 31 {
                self.i64c((regs * n) as u64);
            } else {
                self.xr(rm);
            }
            self.op(w::I64_ADD);
            self.put(rn);
        }
        if load {
            for k in 0..regs {
                self.get(temps[k as usize]);
                self.vput(rt + k & 31);
            }
        }
        true
    }

    /// Loads and stores of SIMD registers.
    fn v_mem(&mut self, o: &Op) {
        let n = 1u32 << o.sz;
        let pair = matches!(o.kind, K::LdpV | K::StpV);
        let regs: &[(u32, u32)] = &if pair { [(o.rd as u32, 0), (o.ra as u32, n)] } else { [(o.rd as u32, 0); 2] }[..1 + pair as usize];
        if o.kind == K::LdrVLit {
            self.page((self.at as u64).wrapping_add(o.imm));
            self.set(L_VA);
        } else {
            self.address(o);
        }
        let total = n << pair as u32;
        if matches!(o.kind, K::StrV | K::StpV) {
            self.access(
                total,
                true,
                false,
                VOID,
                |g| {
                    for &(r, k) in regs {
                        g.get(L_HP);
                        g.vr(r);
                        if n == 16 {
                            g.simd_mem(0x0b, k as usize);
                        } else {
                            g.simd_mem(0x58 + o.sz as u32, k as usize);
                            g.op(0);
                        }
                    }
                },
                |g| {
                    for &(r, k) in regs {
                        for h in 0..if n == 16 { 2 } else { 1 } {
                            g.slow_store(n.min(8), (k + 8 * h) as u64, |g| {
                                g.vr(r);
                                g.simd(0x1d);
                                g.op(h as u8);
                            });
                        }
                    }
                },
            );
        } else {
            let temps = [L_V, L_W];
            self.access(
                total,
                false,
                false,
                VOID,
                |g| {
                    for (i, &(_, k)) in regs.iter().enumerate() {
                        match n {
                            16 | 8 | 4 => {
                                g.get(L_HP);
                                g.simd_mem(if n == 16 { 0x00 } else if n == 8 { 0x5d } else { 0x5c }, k as usize);
                            }
                            _ => {
                                g.vzero();
                                g.get(L_HP);
                                g.mem(if n == 2 { w::I64_LOAD16_U } else { w::I64_LOAD8_U }, k as usize);
                                g.simd(0x1e);
                                g.op(0);
                            }
                        }
                        g.set(temps[i]);
                    }
                },
                |g| {
                    for (i, &(_, k)) in regs.iter().enumerate() {
                        g.slow_load(n.min(8), k as u64);
                        g.set(L_A);
                        if n == 16 {
                            g.slow_load(8, k as u64 + 8);
                            g.set(L_B);
                        }
                        g.vzero();
                        g.get(L_A);
                        g.simd(0x1e);
                        g.op(0);
                        if n == 16 {
                            g.get(L_B);
                            g.simd(0x1e);
                            g.op(1);
                        }
                        g.set(temps[i]);
                    }
                },
            );
            self.writeback(o);
            for (i, &(r, _)) in regs.iter().enumerate() {
                self.get(temps[i]);
                self.vput(r);
            }
            return;
        }
        self.writeback(o);
    }

    pub fn vconst(&mut self, lo: u64, hi: u64) {
        self.simd(0x0c);
        self.ops(&lo.to_le_bytes());
        self.ops(&hi.to_le_bytes());
    }
    pub fn vzero(&mut self) {
        self.vconst(0, 0);
    }
    /// The comparison just emitted between FP registers: `fa` and `fb` hold doubles' bits.
    pub fn fcmp_flags(&mut self) {
        self.set(L_FB);
        self.set(L_FA);
        self.known(f::FCMP);
    }
    /// Conditional FP compare: the condition is evaluated before the operands replace the flags.
    pub fn fccmp(&mut self, c: u8, nzcv: u8, operands: impl FnOnce(&mut Self)) {
        self.cond(c);
        self.set(L_FC);
        operands(self);
        self.set(L_FB);
        self.set(L_FA);
        self.flags = Fl::Ccmp(f::FCMP, nzcv);
    }
    /// The packed form: NZCV bits in `L_FA`.
    pub fn set_flag_a(&mut self) {
        self.set(L_FA);
    }
    pub fn load_flag_a(&mut self) {
        self.get(L_H);
        self.mem(w::I64_LOAD, offset_of!(Core, fa));
        self.set(L_FA);
    }
    pub fn packed_flags(&mut self) {
        self.i64c(0);
        self.set(L_FB);
        self.known(f::PACKED);
    }
    pub fn dirty_set(&self) -> u64 {
        self.dirty
    }
    pub fn set_dirty(&mut self, d: u64) {
        self.dirty = d;
    }
}

// ---- regions ----

/// Turn basic blocks into nodes in reverse postorder with their dominator tree. Node 0 is the entry.
fn graph(blocks: &BTreeMap<u32, Vec<Op>>, entry: u32) -> Vec<Node> {
    let succs = |at: u32| successors(at, &blocks[&at]).map(|s| s.map(|o| (o, blocks.contains_key(&o))));
    let mut order = Vec::new();
    let mut state: HashMap<u32, bool> = HashMap::new(); // seen, finished
    let mut stack = vec![(entry, 0)];
    state.insert(entry, false);
    while let Some((at, k)) = stack.pop() {
        if k == 2 {
            state.insert(at, true);
            order.push(at);
            continue;
        }
        stack.push((at, k + 1));
        if let Some((to, true)) = succs(at)[k] {
            if !state.contains_key(&to) {
                state.insert(to, false);
                stack.push((to, 0));
            }
        }
    }
    order.reverse();
    let index: HashMap<u32, usize> = order.iter().enumerate().map(|(i, a)| (*a, i)).collect();
    let mut nodes: Vec<Node> = order
        .iter()
        .map(|&at| Node { at, ops: blocks[&at].clone(), succ: succs(at).map(|s| s.map(|(o, _)| (o, index.get(&o).copied()))), idom: usize::MAX, forward: 0, loops: false, kids: Vec::new() })
        .collect();
    // Dominators (Cooper, Harvey and Kennedy).
    let mut preds = vec![Vec::new(); nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        n.succ.iter().flatten().filter_map(|s| s.1).for_each(|t| preds[t].push(i));
    }
    nodes[0].idom = 0;
    let mut changed = true;
    while changed {
        changed = false;
        for i in 1..nodes.len() {
            let mut d = usize::MAX;
            for &p in preds[i].iter().filter(|p| nodes[**p].idom != usize::MAX) {
                if d == usize::MAX {
                    d = p;
                    continue;
                }
                let mut p = p;
                while p != d {
                    while p > d {
                        p = nodes[p].idom;
                    }
                    while d > p {
                        d = nodes[d].idom;
                    }
                }
            }
            if nodes[i].idom != d {
                nodes[i].idom = d;
                changed = true;
            }
        }
    }
    let dominates = |nodes: &[Node], a: usize, mut b: usize| {
        while b > a {
            b = nodes[b].idom;
        }
        a == b
    };
    for i in 0..nodes.len() {
        for k in 0..2 {
            let Some((o, Some(t))) = nodes[i].succ[k] else { continue };
            if t > i {
                nodes[t].forward += 1;
            } else if dominates(&nodes, t, i) {
                nodes[t].loops = true;
            } else {
                nodes[i].succ[k] = Some((o, None)); // into the middle of a loop: leave the region
            }
        }
        if i > 0 {
            let d = nodes[i].idom;
            nodes[d].kids.push(i);
        }
    }
    nodes
}

fn compile(blocks: &BTreeMap<u32, Vec<Op>>, entry: u32, t: &Target, ops: &mut Vec<Op>) -> Vec<u8> {
    let nodes = graph(blocks, entry);
    let first_op = ops.len();
    let mut ins = vec![In::default(); nodes.len()];
    ins[0].flags = Some(Fl::Mem);
    loop {
        ops.truncate(first_op);
        let mut g = Gen {
            c: Vec::new(),
            t,
            nodes: &nodes,
            labels: vec![Label::Other, Label::Fault, Label::Chain],
            x: [0; 32],
            v: [0; 32],
            types: Vec::new(),
            flags: Fl::Mem,
            dirty: 0,
            ins: ins.clone(),
            outs: vec![In::default(); nodes.len()],
            ops,
            at: 0,
            rest: 0,
            faults: false,
            all: 0,
        };
        if ins[0].flags == Some(Fl::Dyn) {
            g.flags_to_locals(); // the entry is also a loop's start
        }
        g.tree(0);
        let mut stable = true;
        for (i, o) in ins.iter_mut().zip(&g.outs) {
            let flags = match (i.flags, o.flags) {
                (Some(a), Some(b)) if a != b => Some(Fl::Dyn),
                (a, b) => a.or(b),
            };
            let new = In { flags, dirty: i.dirty | o.dirty };
            stable &= new == *i;
            *i = new;
        }
        if stable {
            return finish(g);
        }
    }
}

/// Wrap the region's code in its prologue and the shared ways out: a function body.
fn finish(mut g: Gen) -> Vec<u8> {
    let body = std::mem::take(&mut g.c);
    let t = g.t;
    // Prologue: the `Core`'s address, the page, the translation context, the registers.
    g.get(L_CPU);
    if !t.mem64 {
        g.op(w::I32_WRAP);
    }
    g.ptrc(t.h as u64);
    g.ptr_op(w::I32_ADD, w::I64_ADD);
    g.set(L_H);
    g.get(L_PC);
    g.i64c(!0xfff);
    g.op(w::I64_AND);
    g.set(L_BASE);
    g.get(L_H);
    g.mem(if t.mem64 { w::I64_LOAD } else { w::I32_LOAD }, offset_of!(Core, tlb_ptr));
    g.set(L_TLB);
    g.get(L_H);
    g.mem(w::I64_LOAD, offset_of!(Core, mix));
    g.set(L_MIX);
    for r in 0..32 {
        if g.x[r] != 0 {
            g.get(L_H);
            g.mem(w::I64_LOAD, offset_of!(Core, x) + 8 * r);
            g.set(g.x[r]);
        }
    }
    for r in 0..32 {
        if g.v[r] != 0 {
            g.get(L_H);
            g.simd_mem(0x00, offset_of!(Core, v) + 16 * r);
            g.set(g.v[r]);
        }
    }
    g.ops(&[w::BLOCK, VOID, w::BLOCK, VOID]);
    g.ops(&body);
    g.op(w::UNREACHABLE);
    g.labels = vec![Label::Other, Label::Fault];
    g.op(w::END);
    chain(&mut g);
    g.labels = vec![Label::Other];
    g.op(w::END);
    // A fault: everything written goes back, and the count and the pc are those of the instruction.
    if g.faults {
        g.store_regs(g.all);
        g.get(L_H);
        g.get(L_BASE);
        g.get(L_AT);
        g.i32c(0xffff);
        g.ops(&[w::I32_AND, w::EXT32_U, w::I64_ADD]);
        g.mem(w::I64_STORE, offset_of!(Core, pc));
        g.get(L_LEFT);
        g.get(L_AT);
        g.i32c(16);
        g.ops(&[w::I32_SHR_U, w::I32_ADD]);
    } else {
        g.op(w::UNREACHABLE);
    }
    g.op(w::END);
    function(&g)
}

/// Everything is in the `Core` but the pc: go on in the region at `L_PC`, or return.
fn chain(g: &mut Gen) {
    if g.t.chain {
        let jump = |g: &mut Gen| {
            for l in [L_CPU, L_PC, L_LEFT] {
                g.get(l);
            }
            g.get(L_I);
            if g.t.mem64 {
                g.op(w::EXT32_U);
            }
            g.ops(&[w::RETURN_CALL_INDIRECT, 0, 0]);
        };
        g.get(L_LEFT);
        g.i32c(0);
        g.op(w::I32_GT_S);
        g.open(w::IF, VOID);
        g.get(L_H);
        g.mem(if g.t.mem64 { w::I64_LOAD } else { w::I32_LOAD }, offset_of!(Core, jc_ptr));
        g.get(L_PC);
        g.i64c(2);
        g.op(w::I64_SHL);
        g.i64c((crate::mem::JC as u64 - 1) << 4);
        g.op(w::I64_AND);
        if !g.t.mem64 {
            g.op(w::I32_WRAP);
        }
        g.ptr_op(w::I32_ADD, w::I64_ADD);
        g.tee(L_PTR);
        g.mem(w::I64_LOAD, offset_of!(Jc, tag));
        g.get(L_PC);
        g.get(L_H);
        g.mem(w::I64_LOAD, offset_of!(Core, jmix));
        g.ops(&[w::I64_XOR, w::I64_EQ]);
        g.open(w::IF, VOID);
        g.get(L_PTR);
        g.mem(w::I32_LOAD, offset_of!(Jc, slot));
        g.set(L_I);
        jump(g);
        g.close();
        g.get(L_CPU);
        g.get(L_PC);
        g.call(F_LOOKUP);
        g.op(w::I32_WRAP);
        g.tee(L_I);
        g.i32c(0);
        g.op(w::I32_GT_S);
        g.open(w::IF, VOID);
        jump(g);
        g.close();
        g.close();
    }
    g.get(L_H);
    g.get(L_PC);
    g.mem(w::I64_STORE, offset_of!(Core, pc));
    g.get(L_LEFT);
    g.op(w::RETURN);
}

fn function(g: &Gen) -> Vec<u8> {
    let t = g.t;
    let ptr = if t.mem64 { I64 } else { I32 };
    let mut body = Vec::new();
    // Locals from L_BASE on.
    let fixed = [I64, ptr, ptr, ptr, ptr, I64, I32, I64, I64, I32, I32, I64, I64, I64, I64, I32, V128, V128, V128, V128, F64, F32];
    let types: Vec<u8> = fixed.iter().chain(&g.types).copied().collect();
    let mut groups: Vec<(u64, u8)> = Vec::new();
    for ty in types {
        match groups.last_mut() {
            Some((n, last)) if *last == ty => *n += 1,
            _ => groups.push((1, ty)),
        }
    }
    uleb(&mut body, groups.len() as u64);
    for (n, ty) in groups {
        uleb(&mut body, n);
        body.push(ty);
    }
    body.extend_from_slice(&g.c);
    body
}

/// A module with these functions, which puts them into the function table at `base` + their slots.
fn module(t: &Target, base: usize, regions: &[(u32, u64, Vec<u8>)]) -> Vec<u8> {
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 1, 0, 0, 0];
    let types: [(&[u8], &[u8]); 6] = [
        (&[I64, I64, I32], &[I32]),      // 0: compiled code
        (&[I64, I64, I32], &[I64]),      // 1: ld
        (&[I64, I64, I64, I32], &[]),    // 2: st
        (&[I64, I32, I32], &[]),         // 3: fp
        (&[I64], &[I32]),                // 4: step
        (&[I64, I64], &[I64]),           // 5: lookup
    ];
    let mut ty = vec![types.len() as u8];
    for (params, results) in types {
        ty.push(0x60);
        for l in [params, results] {
            ty.push(l.len() as u8);
            ty.extend_from_slice(l);
        }
    }
    section(&mut m, 1, &ty);
    let mut im = vec![7];
    let import = |im: &mut Vec<u8>, n: &str, what: &[u8]| {
        name(im, "env");
        name(im, n);
        im.extend_from_slice(what);
    };
    for (n, ty) in [("ld", 1), ("st", 2), ("fp", 3), ("step", 4), ("lookup", 5)] {
        import(&mut im, n, &[0x00, ty]);
    }
    // Memory limits: bit 2 64-bit; a build with threads has shared memory, which needs a maximum.
    let wide = if t.mem64 { 4 } else { 0 };
    if t.shared {
        import(&mut im, "memory", &[0x02, wide | 3, 1]);
        uleb(&mut im, 65536);
    } else {
        import(&mut im, "memory", &[0x02, wide, 1]);
    }
    import(&mut im, "table", &[0x01, 0x70, wide, 0]);
    section(&mut m, 2, &im);
    let n = regions.len();
    let mut fs = Vec::new();
    uleb(&mut fs, n as u64);
    fs.resize(fs.len() + n, 0);
    section(&mut m, 3, &fs);
    let first = 5; // after the imported functions
    let mut ex = vec![1];
    name(&mut ex, "f");
    ex.extend_from_slice(&[0x00, first]);
    section(&mut m, 7, &ex);
    let mut el = Vec::new();
    uleb(&mut el, n as u64);
    for (i, (slot, ..)) in regions.iter().enumerate() {
        el.extend_from_slice(&[0, if t.mem64 { w::I64_CONST } else { w::I32_CONST }]);
        sleb(&mut el, (base + *slot as usize) as i64);
        el.extend_from_slice(&[w::END, 1]);
        uleb(&mut el, i as u64 + first as u64);
    }
    section(&mut m, 9, &el);
    let mut code = Vec::new();
    uleb(&mut code, n as u64);
    for (_, _, body) in regions {
        uleb(&mut code, body.len() as u64);
        code.extend_from_slice(body);
    }
    section(&mut m, 10, &code);
    // Profilers show the region's physical address instead of `wasm-function[5]`.
    let mut sub = Vec::new();
    uleb(&mut sub, n as u64);
    for (i, (_, pa, _)) in regions.iter().enumerate() {
        uleb(&mut sub, i as u64 + first as u64);
        name(&mut sub, &format!("g{pa:x}"));
    }
    let mut names = Vec::new();
    name(&mut names, "name");
    names.push(1);
    uleb(&mut names, sub.len() as u64);
    names.extend_from_slice(&sub);
    section(&mut m, 0, &names);
    m
}
