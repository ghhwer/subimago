//! Native x86-64 backend for the block JIT (Linux only).
//!
//! The same ops and the same contract as the wasm backend in `jit.rs`: a compiled block is a function
//! `(cpu, pc, budget) -> retired` that works on the hart's registers in memory, leaves the next pc in
//! `Cpu::pc`, and reports a fault through `Jit::fault` with `pc` at the faulting op. Memory accesses
//! probe the software TLB inline and call the emulator's helpers for everything else.
//!
//! It is a template compiler: each op becomes a few instructions on the guest registers in memory
//! (no register allocation), which already removes the interpreter's dispatch and decoding.
//!
//! Host registers while a block runs: rbx = cpu, r12 = pc of the block, r13d = budget, r14 = TLB,
//! r15 = translation context (-1: identity), ebp = ops retired by earlier passes of a loop.
//! Exits put the next pc in r8 and the retired count in eax, then jump to the epilogue.

use crate::block::{k, Op};
use crate::jit::Offsets;

const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const RSP: u8 = 4;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;
const R8: u8 = 8;
const R12: u8 = 12;
const R13: u8 = 13;
const R14: u8 = 14;
const R15: u8 = 15;

// ALU opcode groups (the /digit of the 0x81 forms, and the base of the 0x03 / 0x01 forms).
const ADD: u8 = 0;
const OR: u8 = 1;
const AND: u8 = 4;
const SUB: u8 = 5;
const XOR: u8 = 6;
const CMP: u8 = 7;

// Shift groups (the /digit of the 0xC1 and 0xD3 forms).
const SHL: u8 = 4;
const SHR: u8 = 5;
const SAR: u8 = 7;

// Condition codes.
const CC_B: u8 = 0x2;
const CC_AE: u8 = 0x3;
const CC_E: u8 = 0x4;
const CC_NE: u8 = 0x5;
const CC_A: u8 = 0x7;
const CC_L: u8 = 0xc;
const CC_GE: u8 = 0xd;

struct Asm {
    b: Vec<u8>,
    /// (offset of a rel32, label it refers to)
    fix: Vec<(usize, usize)>,
    lab: Vec<usize>,
}

impl Asm {
    fn new() -> Self {
        Self { b: Vec::with_capacity(1024), fix: Vec::new(), lab: Vec::new() }
    }
    fn label(&mut self) -> usize {
        self.lab.push(usize::MAX);
        self.lab.len() - 1
    }
    fn bind(&mut self, l: usize) {
        self.lab[l] = self.b.len();
    }
    fn rel32(&mut self, l: usize) {
        self.fix.push((self.b.len(), l));
        self.b.extend_from_slice(&[0; 4]);
    }
    fn jmp(&mut self, l: usize) {
        self.b.push(0xe9);
        self.rel32(l);
    }
    fn jcc(&mut self, cc: u8, l: usize) {
        self.b.extend_from_slice(&[0x0f, 0x80 | cc]);
        self.rel32(l);
    }
    fn finish(mut self) -> Vec<u8> {
        for &(at, l) in &self.fix {
            let to = self.lab[l];
            assert!(to != usize::MAX, "unbound label");
            let rel = to as i64 - (at as i64 + 4);
            self.b[at..at + 4].copy_from_slice(&(rel as i32).to_le_bytes());
        }
        self.b
    }

    fn rex(&mut self, w: bool, reg: u8, rm: u8) {
        let r = 0x40 | (w as u8) << 3 | (reg >> 3) << 2 | (rm >> 3);
        if r != 0x40 {
            self.b.push(r);
        }
    }
    /// `op reg, [base + disp32]` (base is never rsp or r12, which would need a SIB byte).
    fn mem(&mut self, w: bool, op: &[u8], reg: u8, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4);
        self.rex(w, reg, base);
        self.b.extend_from_slice(op);
        self.b.push(0x80 | (reg & 7) << 3 | (base & 7));
        self.b.extend_from_slice(&disp.to_le_bytes());
    }
    /// `op reg, rm` with both in registers.
    fn rr(&mut self, w: bool, op: &[u8], reg: u8, rm: u8) {
        self.rex(w, reg, rm);
        self.b.extend_from_slice(op);
        self.b.push(0xc0 | (reg & 7) << 3 | (rm & 7));
    }

    fn load(&mut self, w: bool, reg: u8, base: u8, disp: i32) {
        self.mem(w, &[0x8b], reg, base, disp);
    }
    fn store(&mut self, base: u8, disp: i32, reg: u8) {
        self.mem(true, &[0x89], reg, base, disp);
    }
    fn mov(&mut self, w: bool, dst: u8, src: u8) {
        self.rr(w, &[0x89], src, dst);
    }
    /// dst = sign-extended imm32
    fn movi(&mut self, dst: u8, imm: i32) {
        self.rex(true, 0, dst);
        self.b.push(0xc7);
        self.b.push(0xc0 | (dst & 7));
        self.b.extend_from_slice(&imm.to_le_bytes());
    }
    fn movi64(&mut self, dst: u8, imm: u64) {
        self.rex(true, 0, dst);
        self.b.push(0xb8 | (dst & 7));
        self.b.extend_from_slice(&imm.to_le_bytes());
    }
    /// `op reg, [base + disp]` for the two-operand ALU group
    fn alu_m(&mut self, w: bool, op: u8, reg: u8, base: u8, disp: i32) {
        self.mem(w, &[op << 3 | 3], reg, base, disp);
    }
    fn alu_r(&mut self, w: bool, op: u8, dst: u8, src: u8) {
        self.rr(w, &[op << 3 | 1], src, dst);
    }
    fn alu_i(&mut self, w: bool, op: u8, dst: u8, imm: i32) {
        self.rex(w, 0, dst);
        if (-128..128).contains(&imm) {
            self.b.extend_from_slice(&[0x83, 0xc0 | op << 3 | (dst & 7), imm as u8]);
        } else {
            self.b.extend_from_slice(&[0x81, 0xc0 | op << 3 | (dst & 7)]);
            self.b.extend_from_slice(&imm.to_le_bytes());
        }
    }
    fn shift_i(&mut self, w: bool, ext: u8, r: u8, n: u8) {
        self.rex(w, 0, r);
        self.b.extend_from_slice(&[0xc1, 0xc0 | ext << 3 | (r & 7), n]);
    }
    fn shift_cl(&mut self, w: bool, ext: u8, r: u8) {
        self.rex(w, 0, r);
        self.b.extend_from_slice(&[0xd3, 0xc0 | ext << 3 | (r & 7)]);
    }
    fn imul_m(&mut self, w: bool, reg: u8, base: u8, disp: i32) {
        self.mem(w, &[0x0f, 0xaf], reg, base, disp);
    }
    fn movsxd(&mut self, dst: u8, src: u8) {
        self.rr(true, &[0x63], dst, src);
    }
    /// rax = (flags satisfy cc) as u64
    fn setcc_rax(&mut self, cc: u8) {
        self.b.extend_from_slice(&[0x0f, 0x90 | cc, 0xc0, 0x0f, 0xb6, 0xc0]);
    }
    fn push(&mut self, r: u8) {
        if r >= 8 {
            self.b.push(0x41);
        }
        self.b.push(0x50 | (r & 7));
    }
    fn pop(&mut self, r: u8) {
        if r >= 8 {
            self.b.push(0x41);
        }
        self.b.push(0x58 | (r & 7));
    }
    /// mov [rsp], r8 / mov r8, [rsp]: the spare slot the prologue leaves for calls
    fn spill_r8(&mut self) {
        self.b.extend_from_slice(&[0x4c, 0x89, 0x04, 0x24]);
    }
    fn reload_r8(&mut self) {
        self.b.extend_from_slice(&[0x4c, 0x8b, 0x04, 0x24]);
    }
    /// reg = [rip + label] (a data cell emitted with the code)
    fn load_rip(&mut self, reg: u8, l: usize) {
        self.rex(true, reg, 0);
        self.b.extend_from_slice(&[0x8b, (reg & 7) << 3 | 5]);
        self.rel32(l);
    }
    fn test_rr(&mut self, w: bool, x: u8, y: u8) {
        self.rr(w, &[0x85], y, x);
    }
    /// cmp dword [rbx + disp], 0
    fn cmp_m32_zero(&mut self, base: u8, disp: i32) {
        self.b.extend_from_slice(&[0x83, 0x80 | 7 << 3 | (base & 7)]);
        self.b.extend_from_slice(&disp.to_le_bytes());
        self.b.push(0);
    }
}

/// Out-of-line code, emitted after the epilogue so the hot path falls straight through.
enum Stub {
    /// Leave the block: next pc = pc + delta, retired = ebp + n.
    Exit { lab: usize, delta: i32, n: u32, cell: Option<usize>, lookup: bool },
    /// A taken back edge: go round again if a whole further pass fits in the budget.
    Back { lab: usize, i: u32, len: u32, top: usize, epi: usize },
    /// A memory access the inline path did not handle: va is in rax. A load leaves its value in rax.
    Slow { lab: usize, resume: usize, fault: usize, store: Option<u8>, size: u32 },
}

fn reg_off(off: &Offsets, r: u8) -> i32 {
    (off.regs + 8 * (r as u32 & 31)) as i32
}

/// Compile `ops` (all non-slow) into machine code for `extern "C" fn(cpu: *mut _, pc: u64, budget: u32) -> u32`.
/// `ld` and `st` are the addresses of the memory helpers (`jit_load` / `jit_store` wrappers).
/// A jump cell for a static exit to `pa`'s page offset + `delta`, if that stays on the page.
fn link(a: &mut Asm, cells: &mut Vec<(usize, u64)>, pa: u64, delta: i32) -> Option<usize> {
    let o = (pa & 0xfff) as i64 + delta as i64;
    if !(0..4096).contains(&o) {
        return None;
    }
    let l = a.label();
    cells.push((l, (pa & !0xfff) | o as u64));
    Some(l)
}

/// Leave the block towards the pc in r8 (not known statically) having retired `n` more ops: ask the
/// emulator for the compiled block there, and jump into it if there is one.
fn emit_lookup_exit(a: &mut Asm, epi: usize, n: u32, lookup: usize) {
    a.spill_r8();
    a.mov(true, RDI, RBX);
    a.mov(true, RSI, R8);
    a.movi64(RAX, lookup as u64);
    a.b.extend_from_slice(&[0xff, 0xd0]); // call rax
    a.reload_r8();
    a.mov(false, RCX, RBP);
    a.alu_i(false, ADD, RCX, n as i32);
    let out = a.label();
    a.test_rr(true, RAX, RAX);
    a.jcc(CC_E, out);
    a.mov(true, R12, R8);
    a.mov(false, RBP, RCX);
    a.b.extend_from_slice(&[0xff, 0xe0]); // jmp rax
    a.bind(out);
    a.mov(false, RAX, RCX);
    a.jmp(epi);
}

/// Leave the block towards pc + `delta` having retired `n` more ops. With a cell, jump straight into
/// the next compiled block when the cell has been filled in; its entry checks the budget.
fn emit_exit(a: &mut Asm, epi: usize, delta: i32, n: u32, cell: Option<usize>, lookup: Option<usize>) {
    a.mov(true, R8, R12);
    a.alu_i(true, ADD, R8, delta);
    if let (None, Some(lk)) = (cell, lookup) {
        return emit_lookup_exit(a, epi, n, lk);
    }
    a.mov(false, RAX, RBP);
    a.alu_i(false, ADD, RAX, n as i32);
    match cell {
        None => a.jmp(epi),
        Some(c) => {
            a.load_rip(RCX, c);
            a.test_rr(true, RCX, RCX);
            a.jcc(CC_E, epi);
            a.mov(true, R12, R8);
            a.mov(false, RBP, RAX);
            a.b.extend_from_slice(&[0xff, 0xe1]); // jmp rcx
        }
    }
}

pub(crate) struct Compiled {
    pub code: Vec<u8>,
    /// Offset of the entry that skips the prologue (for jumps from other compiled blocks).
    pub chain: usize,
    /// (offset of a jump cell, physical address of the block it should lead to)
    pub links: Vec<(usize, u64)>,
}

/// `pa` is the physical address the block starts at: static exits that stay on its page can be
/// linked straight to the block they lead to.
pub(crate) fn compile(ops: &[Op], off: &Offsets, ld: usize, st: usize, lookup: usize, pa: u64) -> Compiled {
    let mut a = Asm::new();
    let epi = a.label();
    let mut stubs: Vec<Stub> = Vec::new();
    let mut cells: Vec<(usize, u64)> = Vec::new();

    let mut ats = Vec::with_capacity(ops.len());
    let mut at = 0i64;
    for o in ops {
        ats.push(at);
        at += o.len as i64;
    }
    let total = at as i32;
    let back = ops.iter().enumerate().position(|(i, o)| matches!(o.kind, k::BEQ..=k::BGEU) && ats[i] + o.imm as i64 == 0);

    // Prologue.
    for r in [RBX, RBP, R12, R13, R14, R15] {
        a.push(r);
    }
    a.alu_i(true, SUB, RSP, 8); // 6 pushes + the return address + 8 = 16-byte aligned for calls
    a.mov(true, RBX, RDI);
    a.mov(true, R12, RSI);
    a.mov(false, R13, RDX);
    a.alu_r(false, XOR, RBP, RBP);
    // Always: a block that jumps here from another one has not set them up for us.
    a.load(true, R14, RBX, off.tlb as i32);
    a.load(true, R15, RBX, off.ctx as i32);
    // Entry for jumps from other compiled blocks (rbx, r13-r15 set; r12 = pc, ebp = retired so far):
    // the whole block must fit in the budget, as it does when the interpreter chains.
    let chain = a.label();
    a.bind(chain);
    {
        let bail = a.label();
        a.mov(false, RAX, RBP);
        a.alu_i(false, ADD, RAX, ops.len() as i32);
        a.alu_r(false, CMP, RAX, R13);
        a.jcc(CC_A, bail);
        stubs.push(Stub::Exit { lab: bail, delta: 0, n: 0, cell: None, lookup: false });
    }
    let top = a.label();
    if back.is_some() {
        a.bind(top);
    }

    let mut ended = false;
    for (i, o) in ops.iter().enumerate() {
        let imm = o.imm;
        let at = ats[i] as i32;
        let (rs1, rs2) = (reg_off(off, o.rs1), reg_off(off, o.rs2));
        let rd = reg_off(off, o.rd);
        let put = |a: &mut Asm| {
            if o.rd != 0 {
                a.store(RBX, rd, RAX);
            }
        };
        match o.kind {
            k::ADDI | k::XORI | k::ORI | k::ANDI => {
                a.load(true, RAX, RBX, rs1);
                a.alu_i(true, match o.kind { k::ADDI => ADD, k::XORI => XOR, k::ORI => OR, _ => AND }, RAX, imm);
                put(&mut a);
            }
            k::SLTI | k::SLTIU => {
                a.load(true, RAX, RBX, rs1);
                a.alu_i(true, CMP, RAX, imm);
                a.setcc_rax(if o.kind == k::SLTI { CC_L } else { CC_B });
                put(&mut a);
            }
            k::SLLI | k::SRLI | k::SRAI => {
                a.load(true, RAX, RBX, rs1);
                a.shift_i(true, match o.kind { k::SLLI => SHL, k::SRLI => SHR, _ => SAR }, RAX, (imm & 63) as u8);
                put(&mut a);
            }
            k::ADDIW => {
                a.load(false, RAX, RBX, rs1);
                a.alu_i(false, ADD, RAX, imm);
                a.movsxd(RAX, RAX);
                put(&mut a);
            }
            k::SLLIW | k::SRLIW | k::SRAIW => {
                a.load(false, RAX, RBX, rs1);
                a.shift_i(false, match o.kind { k::SLLIW => SHL, k::SRLIW => SHR, _ => SAR }, RAX, (imm & 31) as u8);
                a.movsxd(RAX, RAX);
                put(&mut a);
            }
            k::ADD | k::SUB | k::XOR | k::OR | k::AND => {
                a.load(true, RAX, RBX, rs1);
                a.alu_m(true, match o.kind { k::ADD => ADD, k::SUB => SUB, k::XOR => XOR, k::OR => OR, _ => AND }, RAX, RBX, rs2);
                put(&mut a);
            }
            k::SLL | k::SRL | k::SRA => {
                a.load(true, RAX, RBX, rs1);
                a.load(true, RCX, RBX, rs2);
                a.shift_cl(true, match o.kind { k::SLL => SHL, k::SRL => SHR, _ => SAR }, RAX);
                put(&mut a);
            }
            k::SLT | k::SLTU => {
                a.load(true, RAX, RBX, rs1);
                a.alu_m(true, CMP, RAX, RBX, rs2);
                a.setcc_rax(if o.kind == k::SLT { CC_L } else { CC_B });
                put(&mut a);
            }
            k::MUL => {
                a.load(true, RAX, RBX, rs1);
                a.imul_m(true, RAX, RBX, rs2);
                put(&mut a);
            }
            k::ADDW | k::SUBW => {
                a.load(false, RAX, RBX, rs1);
                a.alu_m(false, if o.kind == k::ADDW { ADD } else { SUB }, RAX, RBX, rs2);
                a.movsxd(RAX, RAX);
                put(&mut a);
            }
            k::SLLW | k::SRLW | k::SRAW => {
                a.load(false, RAX, RBX, rs1);
                a.load(false, RCX, RBX, rs2);
                a.shift_cl(false, match o.kind { k::SLLW => SHL, k::SRLW => SHR, _ => SAR }, RAX);
                a.movsxd(RAX, RAX);
                put(&mut a);
            }
            k::MULW => {
                a.load(false, RAX, RBX, rs1);
                a.imul_m(false, RAX, RBX, rs2);
                a.movsxd(RAX, RAX);
                put(&mut a);
            }
            k::LUI => {
                a.movi(RAX, imm);
                put(&mut a);
            }
            k::AUIPC => {
                a.movi(RAX, imm);
                a.alu_r(true, ADD, RAX, R12);
                a.alu_i(true, ADD, RAX, at);
                put(&mut a);
            }
            k::LB | k::LH | k::LW | k::LD | k::LBU | k::LHU | k::LWU => {
                let size = match o.kind {
                    k::LB | k::LBU => 1,
                    k::LH | k::LHU => 2,
                    k::LW | k::LWU => 4,
                    _ => 8,
                };
                a.load(true, RAX, RBX, rs1);
                if imm != 0 {
                    a.alu_i(true, ADD, RAX, imm);
                }
                mem_access(&mut a, &mut stubs, off, None, size, at, i as u32);
                match o.kind {
                    k::LB => a.rr(true, &[0x0f, 0xbe], RAX, RAX), // movsx rax, al
                    k::LH => a.rr(true, &[0x0f, 0xbf], RAX, RAX), // movsx rax, ax
                    k::LW => a.movsxd(RAX, RAX),
                    _ => {}
                }
                put(&mut a);
            }
            k::SB | k::SH | k::SW | k::SD => {
                let size = match o.kind {
                    k::SB => 1,
                    k::SH => 2,
                    k::SW => 4,
                    _ => 8,
                };
                a.load(true, RAX, RBX, rs1);
                if imm != 0 {
                    a.alu_i(true, ADD, RAX, imm);
                }
                mem_access(&mut a, &mut stubs, off, Some(o.rs2), size, at, i as u32);
            }
            k::BEQ | k::BNE | k::BLT | k::BGE | k::BLTU | k::BGEU => {
                a.load(true, RAX, RBX, rs1);
                a.alu_m(true, CMP, RAX, RBX, rs2);
                let cc = match o.kind {
                    k::BEQ => CC_E,
                    k::BNE => CC_NE,
                    k::BLT => CC_L,
                    k::BGE => CC_GE,
                    k::BLTU => CC_B,
                    _ => CC_AE,
                };
                let lab = a.label();
                a.jcc(cc, lab);
                if back == Some(i) {
                    stubs.push(Stub::Back { lab, i: i as u32, len: ops.len() as u32, top, epi });
                } else {
                    let cell = link(&mut a, &mut cells, pa, at + imm);
                    stubs.push(Stub::Exit { lab, delta: at + imm, n: i as u32 + 1, cell, lookup: cell.is_none() });
                }
            }
            k::JAL | k::JALR => {
                if o.kind == k::JALR {
                    a.load(true, RAX, RBX, rs1);
                    a.alu_i(true, ADD, RAX, imm);
                    a.alu_i(true, AND, RAX, -2);
                    a.mov(true, R8, RAX);
                }
                if o.rd != 0 {
                    a.mov(true, RCX, R12);
                    a.alu_i(true, ADD, RCX, at + o.len as i32);
                    a.store(RBX, rd, RCX);
                }
                if o.kind == k::JALR {
                    emit_lookup_exit(&mut a, epi, i as u32 + 1, lookup);
                } else {
                    let cell = link(&mut a, &mut cells, pa, at + imm);
                    emit_exit(&mut a, epi, at + imm, i as u32 + 1, cell, if cell.is_none() { Some(lookup) } else { None });
                }
                ended = true;
                break;
            }
            _ => unreachable!("slow op in a compiled block"),
        }
    }
    if !ended {
        let cell = link(&mut a, &mut cells, pa, total);
        emit_exit(&mut a, epi, total, ops.len() as u32, cell, if cell.is_none() { Some(lookup) } else { None });
    }

    // Epilogue: publish the next pc; eax already holds the retired count.
    a.bind(epi);
    a.store(RBX, off.pc as i32, R8);
    a.alu_i(true, ADD, RSP, 8);
    for r in [R15, R14, R13, R12, RBP, RBX] {
        a.pop(r);
    }
    a.b.push(0xc3);

    for s in stubs {
        match s {
            Stub::Exit { lab, delta, n, cell, lookup: lk } => {
                a.bind(lab);
                emit_exit(&mut a, epi, delta, n, cell, if lk { Some(lookup) } else { None });
            }
            Stub::Back { lab, i, len, top, epi } => {
                a.bind(lab);
                a.alu_i(false, ADD, RBP, i as i32 + 1);
                a.mov(false, RAX, RBP);
                a.alu_i(false, ADD, RAX, len as i32);
                a.alu_r(false, CMP, RAX, R13);
                let oob = a.label();
                a.jcc(CC_A, oob);
                a.jmp(top);
                // Out of budget: resume at the top of the loop.
                a.bind(oob);
                a.mov(true, R8, R12);
                a.mov(false, RAX, RBP);
                a.jmp(epi);
            }
            Stub::Slow { lab, resume, fault, store, size } => {
                a.bind(lab);
                a.mov(true, RDI, RBX);
                a.mov(true, RSI, RAX);
                match store {
                    None => {
                        a.movi(RDX, size as i32);
                        a.movi64(RAX, ld as u64);
                    }
                    Some(rs2) => {
                        a.load(true, RDX, RBX, reg_off(off, rs2));
                        a.movi(RCX, size as i32);
                        a.movi64(RAX, st as u64);
                    }
                }
                a.b.extend_from_slice(&[0xff, 0xd0]); // call rax
                a.cmp_m32_zero(RBX, off.fault as i32);
                a.jcc(CC_NE, fault);
                a.jmp(resume);
            }
        }
    }
    // Jump cells (zero until the block they lead to is compiled and linked).
    while a.b.len() % 8 != 0 {
        a.b.push(0xcc);
    }
    let mut links = Vec::new();
    for (l, tpa) in cells {
        a.bind(l);
        links.push((a.b.len(), tpa));
        a.b.extend_from_slice(&[0; 8]);
    }
    let chain = a.lab[chain];
    Compiled { code: a.finish(), chain, links }
}

/// A guest load or store of `size` bytes at the address in rax. On return a load's zero-extended
/// value is in rax. Mirrors `Gen::mem_access` in `jit.rs`.
fn mem_access(a: &mut Asm, stubs: &mut Vec<Stub>, off: &Offsets, store: Option<u8>, size: u32, at: i32, i: u32) {
    let kind: i32 = if store.is_some() { 2 } else { 1 };
    let (slow, resume, fault, have_pa) = (a.label(), a.label(), a.label(), a.label());
    stubs.push(Stub::Exit { lab: fault, delta: at, n: i, cell: None, lookup: false });
    stubs.push(Stub::Slow { lab: slow, resume, fault, store, size });

    if size > 1 {
        a.b.push(0xa9); // test eax, imm32
        a.b.extend_from_slice(&(size - 1).to_le_bytes());
        a.jcc(CC_NE, slow);
    }
    // rdx = physical address: identity, or one probe of the direct-mapped TLB.
    a.mov(true, RDX, RAX);
    a.alu_i(true, CMP, R15, -1);
    a.jcc(CC_E, have_pa);
    a.mov(true, RCX, RAX);
    a.shift_i(true, SHR, RCX, 12);
    a.mov(false, RDX, RCX);
    a.alu_i(false, AND, RDX, 255);
    a.shift_i(false, SHL, RDX, 4);
    a.alu_r(true, ADD, RDX, R14);
    a.shift_i(true, SHL, RCX, 4);
    a.alu_r(true, OR, RCX, R15);
    a.alu_m_probe(RCX, RDX, kind * 4096);
    a.jcc(CC_NE, slow);
    a.load(true, RDX, RDX, kind * 4096 + 8);
    a.shift_i(true, SHL, RDX, 12);
    a.mov(true, RCX, RAX);
    a.alu_i(false, AND, RCX, 0xfff);
    a.alu_r(true, OR, RDX, RCX);
    a.bind(have_pa);
    // rdx = offset into RAM, which must leave room for `size` bytes
    a.alu_m(true, SUB, RDX, RBX, off.ram_base as i32);
    a.load(true, RCX, RBX, off.ram_len as i32);
    a.alu_i(true, SUB, RCX, size as i32 - 1);
    a.alu_r(true, CMP, RDX, RCX);
    a.jcc(CC_AE, slow);
    a.alu_m(true, ADD, RDX, RBX, off.ram_ptr as i32);
    match store {
        None => match size {
            1 => a.mem(false, &[0x0f, 0xb6], RAX, RDX, 0),
            2 => a.mem(false, &[0x0f, 0xb7], RAX, RDX, 0),
            4 => a.mem(false, &[0x8b], RAX, RDX, 0),
            _ => a.mem(true, &[0x8b], RAX, RDX, 0),
        },
        Some(rs2) => {
            a.load(true, RCX, RBX, reg_off(off, rs2));
            match size {
                1 => a.mem(false, &[0x88], RCX, RDX, 0),
                2 => {
                    a.b.push(0x66);
                    a.mem(false, &[0x89], RCX, RDX, 0)
                }
                4 => a.mem(false, &[0x89], RCX, RDX, 0),
                _ => a.mem(true, &[0x89], RCX, RDX, 0),
            }
        }
    }
    a.bind(resume);
}

impl Asm {
    /// cmp rcx, [rdx + disp] (flags: rcx - entry.tag; only equality is used)
    fn alu_m_probe(&mut self, reg: u8, base: u8, disp: i32) {
        self.alu_m(true, CMP, reg, base, disp);
    }
}

// ---- executable memory ----

extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
}

/// A region of executable memory that compiled blocks are appended to.
pub(crate) struct Arena {
    ptr: *mut u8,
    len: usize,
    used: usize,
}

// The arena is owned by one `Cpu` and only touched through it.
unsafe impl Send for Arena {}

impl Arena {
    const SIZE: usize = 64 << 20;

    pub(crate) fn new() -> Option<Self> {
        // PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS
        let p = unsafe { mmap(std::ptr::null_mut(), Self::SIZE, 7, 0x22, -1, 0) };
        if p as isize == -1 || p.is_null() {
            return None;
        }
        Some(Self { ptr: p, len: Self::SIZE, used: 0 })
    }

    /// Copy `code` in and return its address, or None when the arena is full.
    pub(crate) fn put(&mut self, code: &[u8]) -> Option<usize> {
        let start = (self.used + 15) & !15;
        if start + code.len() > self.len {
            return None;
        }
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), self.ptr.add(start), code.len()) };
        self.used = start + code.len();
        Some(self.ptr as usize + start)
    }

    pub(crate) fn reset(&mut self) {
        self.used = 0;
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        unsafe { munmap(self.ptr, self.len) };
    }
}
