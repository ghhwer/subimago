//! Block JIT for the browser build.
//!
//! WebAssembly cannot patch its own code, so the emulator never executes
//! generated code itself. It *writes* a small wasm module for a hot block into
//! an outbox; the host (JS) compiles it between `run()` slices and stores the
//! resulting function in the emulator's exported function table at a slot the
//! emulator picked. From then on `block_once` calls that slot with
//! `call_indirect` (a plain function pointer on wasm32).
//!
//! A compiled function has the type `(cpu: i32, pc: i64) -> i32`. It works on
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

/// A block waiting for the host to install it.
pub(crate) struct Pending {
    pub idx: usize,
    pub pa: u64,
    pub gen: u32,
    pub n: u8,
    /// Bytes of guest code the compiled prefix covers.
    pub bytes: u8,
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
}

impl Jit {
    pub(crate) fn new() -> Self {
        Self { enabled: false, base: 0, fault: 0, exc: Exception { cause: 0, tval: 0 }, outbox: Vec::new(), pending: Vec::new(), threshold: THRESHOLD }
    }
}

/// Byte offsets of the hart state the generated code touches, from the `Cpu` pointer.
pub(crate) struct Offsets {
    pub regs: u32,
    pub pc: u32,
    pub fault: u32,
}

/// How many leading ops of `ops` can be compiled.
pub(crate) fn compilable_prefix(ops: &[Op]) -> usize {
    ops.iter().position(|o| o.kind == k::SLOW).unwrap_or(ops.len())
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

// Function indices: imports first.
const F_LD: u32 = 0;
const F_ST: u32 = 1;

struct Gen<'a> {
    c: Vec<u8>,
    off: &'a Offsets,
    /// wasm local index of each guest register, if the block uses it.
    local: [Option<u32>; 32],
    written: [bool; 32],
    npc: u32,
    tmp: u32,
    ret: u32,
}

const L_CPU: u32 = 0;
const L_PC: u32 = 1;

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
        if at != 0 {
            self.i64c(at);
            self.op(I64_ADD);
        }
    }
    /// npc = pc + at; ret = n
    fn set_exit(&mut self, at: i64, n: usize) {
        self.pc_plus(at);
        self.set(self.npc);
        self.i32c(n as i32);
        self.set(self.ret);
    }
    /// After a helper call: leave the block if it reported a fault. We are `depth`
    /// constructs deep inside the exit block (0 = directly in it).
    fn fault_check(&mut self, at: i64, n: usize) {
        self.get(L_CPU);
        self.mem(I32_LOAD, self.off.fault);
        self.op(IF);
        self.op(0x40);
        self.set_exit(at, n);
        self.op(BR);
        uleb(&mut self.c, 1);
        self.op(END);
    }
    /// Address operand: cpu, rs1 + imm.
    fn addr(&mut self, rs1: u8, imm: i32) {
        self.reg(rs1);
        if imm != 0 {
            self.i64c(imm as i64);
            self.op(I64_ADD);
        }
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

/// Compile `ops` (all non-slow) into a wasm module exporting `f: (i32, i64) -> i32`.
pub(crate) fn compile(ops: &[Op], off: &Offsets) -> Vec<u8> {
    // Which registers does the block touch?
    let mut used = [false; 32];
    for o in ops {
        if reads_rs1(o.kind) {
            used[o.rs1 as usize & 31] = true;
        }
        if reads_rs2(o.kind) {
            used[o.rs2 as usize & 31] = true;
        }
        used[o.rd as usize & 31] = true;
    }
    used[0] = false;
    let mut g = Gen { c: Vec::new(), off, local: [None; 32], written: [false; 32], npc: 2, tmp: 3, ret: 0 };
    let mut next_local = 4;
    for r in 1..32 {
        if used[r] {
            g.local[r] = Some(next_local);
            next_local += 1;
        }
    }
    g.ret = next_local; // the one i32 local, declared last

    // Entry: bring the registers in.
    for r in 1..32 {
        if let Some(l) = g.local[r] {
            g.get(L_CPU);
            g.mem(I64_LOAD, off.regs + 8 * r as u32);
            g.set(l);
        }
    }
    g.op(BLOCK);
    g.op(0x40);

    let mut at = 0i64;
    let mut ended = false;
    for (i, o) in ops.iter().enumerate() {
        let imm = o.imm;
        let len = o.len as i64;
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
                g.get(L_CPU);
                g.addr(o.rs1, imm);
                g.i32c(size);
                g.call(F_LD);
                g.set(g.tmp);
                g.fault_check(at, i);
                g.get(g.tmp);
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
                g.get(L_CPU);
                g.addr(o.rs1, imm);
                g.reg(o.rs2);
                g.i32c(size);
                g.call(F_ST);
                g.fault_check(at, i);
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
                g.op(IF);
                g.op(0x40);
                g.set_exit(at + imm as i64, i + 1);
                g.op(BR);
                uleb(&mut g.c, 1);
                g.op(END);
            }
            k::JAL | k::JALR => {
                if o.kind == k::JALR {
                    g.reg(o.rs1);
                    g.i64c(imm as i64);
                    g.op(I64_ADD);
                    g.i64c(-2);
                    g.op(I64_AND);
                    g.set(g.npc);
                } else {
                    g.pc_plus(at + imm as i64);
                    g.set(g.npc);
                }
                if o.rd != 0 {
                    g.pc_plus(at + len);
                    g.put(o.rd);
                }
                g.i32c(i as i32 + 1);
                g.set(g.ret);
                g.op(BR);
                uleb(&mut g.c, 0);
                ended = true;
                break;
            }
            _ => unreachable!("slow op in a compiled block"),
        }
        at += len;
    }
    if !ended {
        g.set_exit(at, ops.len());
    }
    g.op(END); // exit block

    // Epilogue: write back and return the count.
    for r in 1..32 {
        if g.written[r] {
            let l = g.local[r].unwrap();
            g.get(L_CPU);
            g.get(l);
            g.mem(I64_STORE, off.regs + 8 * r as u32);
        }
    }
    g.get(L_CPU);
    g.get(g.npc);
    g.mem(I64_STORE, off.pc);
    g.get(g.ret);
    g.op(END); // function

    // Assemble the module.
    let nregs = g.local.iter().flatten().count() as u64;
    let mut body = Vec::new();
    uleb(&mut body, 2); // two local groups
    uleb(&mut body, 2 + nregs); // npc, tmp, registers (i64)
    body.push(0x7e);
    uleb(&mut body, 1); // ret (i32)
    body.push(0x7f);
    body.extend_from_slice(&g.c);

    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 1, 0, 0, 0];
    // types: 0 = (i32,i64)->i32, 1 = (i32,i64,i32)->i64, 2 = (i32,i64,i64,i32)->()
    let mut ty = Vec::new();
    uleb(&mut ty, 3);
    ty.extend_from_slice(&[0x60, 2, 0x7f, 0x7e, 1, 0x7f]);
    ty.extend_from_slice(&[0x60, 3, 0x7f, 0x7e, 0x7f, 1, 0x7e]);
    ty.extend_from_slice(&[0x60, 4, 0x7f, 0x7e, 0x7e, 0x7f, 0]);
    section(&mut m, 1, &ty);
    // imports: env.ld, env.st, env.memory
    let mut im = Vec::new();
    uleb(&mut im, 3);
    name(&mut im, "env");
    name(&mut im, "ld");
    im.extend_from_slice(&[0x00, 1]);
    name(&mut im, "env");
    name(&mut im, "st");
    im.extend_from_slice(&[0x00, 2]);
    name(&mut im, "env");
    name(&mut im, "memory");
    im.extend_from_slice(&[0x02, 0x00, 1]);
    section(&mut m, 2, &im);
    section(&mut m, 3, &[1, 0]); // one function of type 0
    let mut ex = Vec::new();
    uleb(&mut ex, 1);
    name(&mut ex, "f");
    ex.extend_from_slice(&[0x00, 2]); // function index 2 (after the two imports)
    section(&mut m, 7, &ex);
    let mut code = Vec::new();
    uleb(&mut code, 1);
    uleb(&mut code, body.len() as u64);
    code.extend_from_slice(&body);
    section(&mut m, 10, &code);
    m
}

// ---- the hart side ----

use crate::bus::Bus;
use crate::cpu::Cpu;

impl<B: Bus> Cpu<B> {
    /// Turn the JIT on. `base` is the first function-table slot the host reserved
    /// for compiled blocks (`BLOCKS` of them). Only meaningful on wasm32.
    pub fn jit_enable(&mut self, base: usize) {
        self.jit.enabled = cfg!(target_arch = "wasm32");
        self.jit.base = base;
        self.jit.outbox.clear();
        self.jit.pending.clear();
        for b in &mut self.blocks.blocks {
            b.jit_n = 0;
            b.queued = false;
        }
    }

    /// Number of table slots the host must reserve.
    pub fn jit_slots() -> usize {
        crate::block::BLOCKS
    }

    /// Hits before a block is compiled (tuning).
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
            }
            b.queued = false;
        }
    }

    /// Queue block `idx` for compilation, if it has a compilable prefix.
    pub(crate) fn jit_queue(&mut self, idx: usize) {
        let off = Offsets {
            regs: (&self.regs as *const _ as usize - self as *const Self as usize) as u32,
            pc: (&self.pc as *const _ as usize - self as *const Self as usize) as u32,
            fault: (&self.jit.fault as *const _ as usize - self as *const Self as usize) as u32,
        };
        let b = &mut self.blocks.blocks[idx];
        let n = compilable_prefix(&b.ops[..b.n as usize]);
        if n < 3 {
            b.hot = 0;
            b.jit_n = 0;
            // Too short to be worth compiling. Mark it so it is not counted again; it stays
            // interpreted until the block is rebuilt. Nothing is sent to the host.
            b.queued = true;
            return;
        }
        let wasm = compile(&b.ops[..n], &off);
        let bytes: usize = b.ops[..n].iter().map(|o| o.len as usize).sum();
        b.queued = true;
        let (pa, gen) = (b.pa, b.gen);
        let j = &mut self.jit;
        j.outbox.extend_from_slice(&(idx as u32).to_le_bytes());
        j.outbox.extend_from_slice(&(wasm.len() as u32).to_le_bytes());
        j.outbox.extend_from_slice(&wasm);
        j.pending.push(Pending { idx, pa, gen, n: n as u8, bytes: bytes as u8 });
    }

    /// Call the compiled code of block `idx` for a block starting at `pc`.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn jit_run(&mut self, idx: usize, pc: u64) -> u32 {
        let f: extern "C" fn(*mut Self, u64) -> u32 = unsafe { std::mem::transmute(self.jit.base + idx) };
        f(self as *mut Self, pc)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn jit_run(&mut self, _idx: usize, _pc: u64) -> u32 {
        unreachable!("the JIT is wasm32-only")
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
