//! Decoding: an A64 instruction word to an [`Op`] both the interpreter and the JIT work from.
//!
//! Register fields are resolved here: 0..=30 are x0..x30, 31 is the current stack pointer, and
//! where the encoding means the zero register, reads use [`ZR`] (always 0) and writes [`ZW`] (a
//! slot nothing reads). Bitfield moves, shifted operands and immediates are normalised too.

/// Index of the register that always reads as zero.
pub(crate) const ZR: u8 = 33;
/// Index of the slot writes to the zero register go to.
pub(crate) const ZW: u8 = 32;
pub(crate) const SP: u8 = 31;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum K {
    /// Not an instruction this CPU has.
    Udf,
    /// System instruction after which straight-line execution carries on.
    Sys,
    /// System instruction that may change control flow, translation or interrupt state.
    SysEnd,
    /// FP and Advanced SIMD data processing: `exec_simd`.
    Simd,
    /// Advanced SIMD structure loads and stores: `exec_simd_mem`.
    SimdMem,
    Nop,
    Barrier,
    /// rd = imm
    MovI,
    /// rd = pc + imm
    Adr,
    /// rd = (pc & !0xfff) + imm
    Adrp,
    /// rd = rd with 16 bits at `amt` replaced by imm (already shifted)
    MovK,
    Mov64,
    Mov32,
    AddI64,
    AddI32,
    AddsI64,
    AddsI32,
    SubsI64,
    SubsI32,
    /// Both widths: the immediate of the 32-bit form has no high bits.
    AndI,
    OrrI64,
    OrrI32,
    EorI64,
    EorI32,
    /// Flags from the result; `sz` = 1 for the 64-bit form.
    AndsI,
    Add64,
    Add32,
    Sub64,
    Sub32,
    Subs64,
    Subs32,
    And64,
    And32,
    Orr64,
    Orr32,
    Eor64,
    Eor32,
    /// `sz` = operation (see [`alu`]), second operand rm transformed by `sh`/`amt` (see [`ext`]).
    Alu64,
    Alu32,
    /// `sz`: bit 0 64-bit, bit 1 subtract, bit 2 set flags
    Adc,
    /// `sh` condition, `amt` flags if false, `sz` bit 0 64-bit, bit 1 subtract
    CcmpR,
    CcmpI,
    /// `sh` condition, `amt` 0 sel 1 inc 2 inv 3 neg, `sz` 1 for 64-bit
    Csel,
    /// (rn >> amt) & imm
    Ubfx,
    /// (rn << amt) & imm
    Ubfiz,
    Lsl64,
    Lsr64,
    /// ((rn << amt) as i64) >> sh, 32-bit form truncated
    Sbf64,
    Sbf32,
    /// rd = (rd & !imm) | ((rn << amt) & imm); `sz` 1 for 64-bit
    BfmL,
    /// the same with rn >> amt
    BfmR,
    Extr64,
    Extr32,
    /// `sz` bit 0: subtract
    Madd64,
    Madd32,
    /// `sz` bit 0 unsigned, bit 1 subtract
    Mull,
    /// `sz` bit 0 unsigned
    Mulh,
    /// `sz` bit 0 64-bit, bit 1 signed
    Div,
    /// `sz` 1 for 64-bit, `sh` 0 lsl 1 lsr 2 asr 3 ror
    Shv,
    /// `sz` log2 of the size, `sh` 1 for the Castagnoli polynomial
    Crc,
    /// `sz` 1 for 64-bit, `sh` 0 rbit 1 rev16 2 rev32 3 rev64 4 clz 5 cls
    Dp1,
    B,
    Bl,
    /// `sh` condition
    Bcond,
    Cbz64,
    Cbnz64,
    Cbz32,
    Cbnz32,
    /// `amt` bit
    Tbz,
    Tbnz,
    Br,
    Blr,
    Ret,
    /// Base plus immediate, no writeback, zero-extending: the common cases.
    Ldr64I,
    Ldr32I,
    Ldr8I,
    Str64I,
    Str32I,
    Str8I,
    /// `sz` bits 0-1 log2 size, bit 2 sign-extend, bit 3 to 64 bits. `amt` = addressing mode
    /// ([`mode`]); for a register offset `sh` = extend type | shift << 4.
    Ldr,
    Str,
    /// Unprivileged forms (LDTR, STTR), base plus immediate.
    LdrT,
    StrT,
    LdrLit,
    /// rd, ra; `sz` 2, 3, or 6 for ldpsw
    Ldp,
    Stp,
    /// `sz` log2 size 0..=4
    LdrV,
    StrV,
    LdrVLit,
    LdpV,
    StpV,
    Ldar,
    Stlr,
    /// `sz` log2 size; `rm` status register for stores; `ra` second register of a pair
    Ldx,
    Stx,
    Ldxp,
    Stxp,
    Clrex,
    /// `sz` log2 size, rm compare and result, rd new value
    Cas,
    Casp,
    /// `sh` 0 add 1 clr 2 eor 3 set 4 smax 5 smin 6 umax 7 umin 8 swp; rm operand, rd old value
    Amo,
}

pub(crate) mod alu {
    pub const ADD: u8 = 0;
    pub const SUB: u8 = 1;
    pub const AND: u8 = 2;
    pub const ORR: u8 = 3;
    pub const EOR: u8 = 4;
    pub const BIC: u8 = 5;
    pub const ORN: u8 = 6;
    pub const EON: u8 = 7;
    pub const ADDS: u8 = 8;
    pub const SUBS: u8 = 9;
    pub const ANDS: u8 = 10;
    pub const BICS: u8 = 11;
}

/// How the second operand is made: a shift (0..=3) or an extension (8 + option) then a left shift.
pub(crate) mod ext {
    pub const LSL: u8 = 0;
    pub const LSR: u8 = 1;
    pub const ASR: u8 = 2;
    pub const EXT: u8 = 8;
}

pub(crate) mod mode {
    pub const OFF: u8 = 0;
    pub const PRE: u8 = 1;
    pub const POST: u8 = 2;
    pub const REG: u8 = 3;
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct Op {
    pub kind: K,
    pub rd: u8,
    pub rn: u8,
    pub rm: u8,
    pub ra: u8,
    pub sh: u8,
    pub amt: u8,
    pub sz: u8,
    pub imm: u64,
    pub inst: u32,
}

impl Op {
    /// Nothing after this op in memory runs straight after it.
    pub fn ends_block(&self) -> bool {
        self.is_branch() || matches!(self.kind, K::SysEnd | K::Udf)
    }
    pub fn is_branch(&self) -> bool {
        self.kind as u8 >= K::B as u8 && self.kind as u8 <= K::Ret as u8
    }
}

fn zr(r: u32) -> u8 {
    let r = (r & 31) as u8;
    if r == 31 { ZR } else { r }
}
fn zw(r: u32) -> u8 {
    let r = (r & 31) as u8;
    if r == 31 { ZW } else { r }
}
fn sx(v: u32, bits: u32) -> u64 {
    (((v as u64) << (64 - bits)) as i64 >> (64 - bits)) as u64
}

/// The immediate of a logical instruction, or `None` if reserved.
pub(crate) fn bitmask(n: u32, immr: u32, imms: u32, sf: bool) -> Option<u64> {
    let v = (n << 6) | (!imms & 0x3f);
    if v == 0 {
        return None;
    }
    let len = 31 - v.leading_zeros();
    if len < 1 || (!sf && n == 1) {
        return None;
    }
    let size = 1u32 << len;
    let (s, r) = (imms & (size - 1), immr & (size - 1));
    if s == size - 1 {
        return None;
    }
    let mut e = (1u64 << (s + 1)) - 1;
    if r != 0 {
        e = (e >> r) | (e << (size - r));
        if size < 64 {
            e &= (1u64 << size) - 1;
        }
    }
    let mut w = size;
    while w < 64 {
        e |= e << w;
        w *= 2;
    }
    Some(if sf { e } else { e & 0xffff_ffff })
}

pub(crate) fn decode(i: u32) -> Op {
    let mut o = Op { kind: K::Udf, rd: ZW, rn: ZR, rm: ZR, ra: ZR, sh: 0, amt: 0, sz: 0, imm: 0, inst: i };
    match (i >> 25) & 15 {
        0b1000 | 0b1001 => dp_imm(i, &mut o),
        0b1010 | 0b1011 => branch_sys(i, &mut o),
        0b0101 | 0b1101 => dp_reg(i, &mut o),
        0b0111 | 0b1111 => o.kind = K::Simd,
        b if b & 0b0101 == 0b0100 => load_store(i, &mut o),
        _ => {}
    }
    o
}

fn dp_imm(i: u32, o: &mut Op) {
    let sf = i >> 31 != 0;
    let rn = i >> 5;
    match (i >> 23) & 7 {
        0 | 1 => {
            let imm = sx(((i >> 5) & 0x7ffff) << 2 | (i >> 29) & 3, 21);
            o.rd = zw(i);
            if sf {
                o.kind = K::Adrp;
                o.imm = imm << 12;
            } else {
                o.kind = K::Adr;
                o.imm = imm;
            }
        }
        2 => {
            let mut imm = ((i >> 10) & 0xfff) as u64;
            if i >> 22 & 1 != 0 {
                imm <<= 12;
            }
            let (sub, s) = (i >> 30 & 1 != 0, i >> 29 & 1 != 0);
            o.rn = (rn & 31) as u8;
            if s {
                o.rd = zw(i);
                o.imm = imm;
                o.kind = match (sub, sf) {
                    (false, false) => K::AddsI32,
                    (false, true) => K::AddsI64,
                    (true, false) => K::SubsI32,
                    (true, true) => K::SubsI64,
                };
            } else {
                o.rd = (i & 31) as u8;
                o.imm = if sub { imm.wrapping_neg() } else { imm };
                o.kind = if imm == 0 { if sf { K::Mov64 } else { K::Mov32 } } else if sf { K::AddI64 } else { K::AddI32 };
                if imm == 0 {
                    o.rm = o.rn;
                }
            }
        }
        4 => {
            let Some(m) = bitmask(i >> 22 & 1, i >> 16 & 0x3f, i >> 10 & 0x3f, sf) else { return };
            o.imm = m;
            o.rn = zr(rn);
            o.rd = (i & 31) as u8;
            o.sz = sf as u8;
            o.kind = match i >> 29 & 3 {
                0 => K::AndI,
                1 if o.rn == ZR => K::MovI,
                1 => if sf { K::OrrI64 } else { K::OrrI32 },
                2 => if sf { K::EorI64 } else { K::EorI32 },
                _ => {
                    o.rd = zw(i);
                    K::AndsI
                }
            };
        }
        5 => {
            let hw = i >> 21 & 3;
            if !sf && hw > 1 {
                return;
            }
            let imm = ((i >> 5 & 0xffff) as u64) << (16 * hw);
            o.rd = zw(i);
            let m = if sf { u64::MAX } else { 0xffff_ffff };
            match i >> 29 & 3 {
                0 => (o.kind, o.imm) = (K::MovI, !imm & m),
                2 => (o.kind, o.imm) = (K::MovI, imm),
                3 => {
                    o.kind = K::MovK;
                    o.imm = imm;
                    o.amt = (16 * hw) as u8;
                    o.sz = sf as u8;
                    o.rn = zr(i);
                }
                _ => {}
            }
        }
        6 => {
            let (n, immr, imms) = (i >> 22 & 1, i >> 16 & 0x3f, i >> 10 & 0x3f);
            let width = if sf { 64 } else { 32 };
            if n != sf as u32 || immr >= width || imms >= width {
                return;
            }
            o.rd = zw(i);
            o.rn = zr(rn);
            o.sz = sf as u8;
            let ones = |n: u32| if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
            // extract (imms >= immr): bits immr..=imms to the bottom; else insert imms+1 bits at width - immr
            let extract = imms >= immr;
            let (lsb, w) = if extract { (immr, imms - immr + 1) } else { (width - immr, imms + 1) };
            match i >> 29 & 3 {
                0 => {
                    // sign-extending: left so the field's top bit is bit 63, then arithmetic right
                    let up = 64 - (imms + 1);
                    o.kind = if sf { K::Sbf64 } else { K::Sbf32 };
                    o.amt = up as u8;
                    o.sh = if extract { up + immr } else { up - lsb } as u8;
                }
                1 => {
                    o.amt = lsb as u8;
                    if extract {
                        o.kind = K::BfmR;
                        o.imm = ones(w);
                    } else {
                        o.kind = K::BfmL;
                        o.imm = ones(w) << lsb;
                    }
                }
                2 => {
                    o.amt = lsb as u8;
                    if extract {
                        o.imm = ones(w);
                        o.kind = if sf && imms == 63 { K::Lsr64 } else { K::Ubfx };
                    } else {
                        o.imm = ones(w) << lsb;
                        o.kind = if sf && w + lsb == 64 { K::Lsl64 } else { K::Ubfiz };
                    }
                }
                _ => {}
            }
        }
        7 => {
            let amt = i >> 10 & 0x3f;
            if (i >> 29 & 3) != 0 || (i >> 22 & 1) != sf as u32 || i >> 21 & 1 != 0 || (!sf && amt > 31) {
                return;
            }
            o.kind = if sf { K::Extr64 } else { K::Extr32 };
            (o.rd, o.rn, o.rm, o.amt) = (zw(i), zr(rn), zr(i >> 16), amt as u8);
        }
        _ => {}
    }
}

fn dp_reg(i: u32, o: &mut Op) {
    let sf = i >> 31 != 0;
    o.rd = zw(i);
    o.rn = zr(i >> 5);
    o.rm = zr(i >> 16);
    if i >> 28 & 1 == 0 {
        if i >> 24 & 1 == 0 {
            // logical, shifted register
            let amt = (i >> 10 & 0x3f) as u8;
            if !sf && amt > 31 {
                return;
            }
            let (opc, n) = (i >> 29 & 3, i >> 21 & 1);
            let op = match (opc, n) {
                (0, 0) => alu::AND,
                (0, _) => alu::BIC,
                (1, 0) => alu::ORR,
                (1, _) => alu::ORN,
                (2, 0) => alu::EOR,
                (2, _) => alu::EON,
                (_, 0) => alu::ANDS,
                _ => alu::BICS,
            };
            o.sh = (i >> 22 & 3) as u8;
            o.amt = amt;
            alu_kind(o, op, sf);
            return;
        }
        // add/sub: shifted or extended register
        let op = [alu::ADD, alu::ADDS, alu::SUB, alu::SUBS][(i >> 29 & 3) as usize];
        if i >> 21 & 1 == 0 {
            let amt = (i >> 10 & 0x3f) as u8;
            if i >> 22 & 3 == 3 || (!sf && amt > 31) {
                return;
            }
            o.sh = (i >> 22 & 3) as u8;
            o.amt = amt;
        } else {
            let amt = (i >> 10 & 7) as u8;
            if amt > 4 || i >> 22 & 3 != 0 {
                return;
            }
            let opt = (i >> 13 & 7) as u8;
            o.rn = (i >> 5 & 31) as u8;
            if op == alu::ADD || op == alu::SUB {
                o.rd = (i & 31) as u8;
            }
            o.amt = amt;
            // uxtx/sxtx (and uxtw/sxtw of a 32-bit operation) are plain shifts
            o.sh = if opt & 3 == 3 || (!sf && opt & 3 == 2) { ext::LSL } else { ext::EXT + opt };
        }
        alu_kind(o, op, sf);
        return;
    }
    match i >> 21 & 15 {
        0 => {
            if i >> 10 & 0x3f == 0 {
                o.kind = K::Adc;
                o.sz = sf as u8 | (i >> 30 & 1) as u8 * 2 | (i >> 29 & 1) as u8 * 4;
            }
        }
        2 => {
            if i >> 29 & 1 == 0 || i & 0x410 != 0 {
                return;
            }
            o.rd = ZW;
            o.sh = (i >> 12 & 15) as u8;
            o.amt = (i & 15) as u8;
            o.sz = sf as u8 | (i >> 30 & 1) as u8 * 2;
            if i >> 11 & 1 != 0 {
                o.kind = K::CcmpI;
                o.imm = (i >> 16 & 31) as u64;
                o.rm = ZR;
            } else {
                o.kind = K::CcmpR;
            }
        }
        4 => {
            if i >> 29 & 1 != 0 || i >> 11 & 1 != 0 {
                return;
            }
            o.kind = K::Csel;
            o.sh = (i >> 12 & 15) as u8;
            o.amt = ((i >> 30 & 1) * 2 + (i >> 10 & 1)) as u8;
            o.sz = sf as u8;
        }
        6 => {
            if i >> 29 & 1 != 0 {
                return;
            }
            if i >> 30 & 1 != 0 {
                if i >> 16 & 31 != 0 {
                    return;
                }
                o.sz = sf as u8;
                o.sh = match i >> 10 & 0x3f {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    3 if sf => 3,
                    4 => 4,
                    5 => 5,
                    _ => return,
                };
                o.kind = K::Dp1;
                return;
            }
            match i >> 10 & 0x3f {
                2 => (o.kind, o.sz) = (K::Div, sf as u8),
                3 => (o.kind, o.sz) = (K::Div, sf as u8 | 2),
                v @ 8..=11 => (o.kind, o.sz, o.sh) = (K::Shv, sf as u8, (v & 3) as u8),
                v @ 16..=23 => {
                    if sf != (v & 3 == 3) {
                        return;
                    }
                    (o.kind, o.sz, o.sh) = (K::Crc, (v & 3) as u8, (v >> 2 & 1) as u8);
                }
                _ => {}
            }
        }
        op if op >= 8 => {
            if i >> 29 & 3 != 0 {
                return;
            }
            o.ra = zr(i >> 10);
            let o0 = (i >> 15 & 1) as u8;
            match (op & 7, sf) {
                (0, true) => (o.kind, o.sz) = (K::Madd64, o0),
                (0, false) => (o.kind, o.sz) = (K::Madd32, o0),
                (1, true) => (o.kind, o.sz) = (K::Mull, o0 * 2),
                (5, true) => (o.kind, o.sz) = (K::Mull, o0 * 2 + 1),
                (2, true) if o0 == 0 => (o.kind, o.sz) = (K::Mulh, 0),
                (6, true) if o0 == 0 => (o.kind, o.sz) = (K::Mulh, 1),
                _ => {}
            }
        }
        _ => {}
    }
}

fn alu_kind(o: &mut Op, op: u8, sf: bool) {
    let plain = o.amt == 0 && o.sh < ext::EXT;
    if plain {
        o.sh = 0;
        let k = match (op, sf) {
            (alu::ORR, true) if o.rn == ZR => K::Mov64,
            (alu::ORR, false) if o.rn == ZR => K::Mov32,
            (alu::ADD, true) => K::Add64,
            (alu::ADD, false) => K::Add32,
            (alu::SUB, true) => K::Sub64,
            (alu::SUB, false) => K::Sub32,
            (alu::SUBS, true) => K::Subs64,
            (alu::SUBS, false) => K::Subs32,
            (alu::AND, true) => K::And64,
            (alu::AND, false) => K::And32,
            (alu::ORR, true) => K::Orr64,
            (alu::ORR, false) => K::Orr32,
            (alu::EOR, true) => K::Eor64,
            (alu::EOR, false) => K::Eor32,
            _ => K::Udf,
        };
        if k != K::Udf {
            o.kind = k;
            return;
        }
    }
    o.kind = if sf { K::Alu64 } else { K::Alu32 };
    o.sz = op;
}

fn branch_sys(i: u32, o: &mut Op) {
    match i >> 29 {
        0 | 4 => {
            o.kind = if i >> 31 == 0 { K::B } else { K::Bl };
            o.imm = sx(i & 0x3ff_ffff, 26) << 2;
            if o.kind == K::Bl {
                o.rd = 30;
            }
        }
        1 | 5 => {
            o.rn = zr(i);
            if i >> 25 & 1 == 0 {
                o.imm = sx(i >> 5 & 0x7ffff, 19) << 2;
                o.kind = match (i >> 31, i >> 24 & 1) {
                    (0, 0) => K::Cbz32,
                    (0, _) => K::Cbnz32,
                    (_, 0) => K::Cbz64,
                    _ => K::Cbnz64,
                };
            } else {
                o.imm = sx(i >> 5 & 0x3fff, 14) << 2;
                o.amt = ((i >> 31) << 5 | (i >> 19 & 31)) as u8;
                o.kind = if i >> 24 & 1 == 0 { K::Tbz } else { K::Tbnz };
            }
        }
        2 => {
            if i >> 24 == 0x54 && i & 0x10 == 0 {
                o.imm = sx(i >> 5 & 0x7ffff, 19) << 2;
                o.sh = (i & 15) as u8;
                o.kind = if o.sh >= 14 { K::B } else { K::Bcond };
            }
        }
        6 => {
            if i >> 25 & 1 != 0 {
                if i == 0xd69f_03e0 {
                    o.kind = K::SysEnd; // eret
                    return;
                }
                if i & 0xfe1f_fc1f != 0xd61f_0000 {
                    return;
                }
                o.rn = zr(i >> 5);
                o.kind = match i >> 21 & 15 {
                    0 => K::Br,
                    1 => {
                        o.rd = 30;
                        K::Blr
                    }
                    2 => K::Ret,
                    _ => return,
                };
                return;
            }
            if i >> 24 == 0xd4 {
                // svc, hvc, brk (hlt, smc and dcps are undefined here)
                o.kind = match i & 0xffe0_001f {
                    0xd400_0001 | 0xd400_0002 | 0xd420_0000 => K::SysEnd,
                    _ => K::Udf,
                };
                return;
            }
            if i >> 22 != 0x354 {
                return;
            }
            system(i, o);
        }
        _ => {}
    }
}

fn system(i: u32, o: &mut Op) {
    let (l, op0, op1, crn, crm, op2) = (i >> 21 & 1, i >> 19 & 3, i >> 16 & 7, i >> 12 & 15, i >> 8 & 15, i >> 5 & 7);
    let rt = i & 31;
    if op0 == 0 && l == 0 {
        match (op1, crn) {
            (3, 2) => {
                // hints: wfe, wfi, yield, sev; the rest (pac, bti, esb, ...) do nothing here
                o.kind = if crm == 0 && matches!(op2, 1..=3) { K::SysEnd } else { K::Nop };
            }
            (3, 3) => {
                o.kind = match op2 {
                    2 => K::Clrex,
                    4 | 5 => K::Barrier,
                    6 => K::SysEnd,
                    7 => K::Barrier,
                    1 if crm & 3 == 2 => K::Barrier,
                    _ => K::Udf,
                };
                // A DSB is where a broadcast TLB invalidation must have taken effect.
                if op2 == 4 && crm != 0 {
                    o.kind = K::Sys;
                }
            }
            (0, 4) if rt == 31 && op2 == 5 => o.kind = K::SysEnd, // msr spsel: another x31
            (_, 4) if rt == 31 => o.kind = K::Sys, // msr (immediate)
            _ => {}
        }
        return;
    }
    o.rd = zw(rt);
    o.rn = zr(rt);
    o.kind = match (op0, l) {
        // dc, at: carry on; ic, tlbi: translations or code change
        (1, 0) => if crn == 8 || (crn == 7 && matches!(crm, 1 | 5)) { K::SysEnd } else { K::Sys },
        (2 | 3, 1) => K::Sys,
        (2 | 3, 0) => match (op0, op1, crn, crm, op2) {
            // sctlr, ttbr, tcr, spsel-like state, interrupt controller, timers
            (3, 0, 1 | 2 | 12, _, _) | (3, 0, 4, 2, 0) => K::SysEnd,
            _ => K::Sys,
        },
        _ => K::Udf,
    };
}

fn load_store(i: u32, o: &mut Op) {
    let v = i >> 26 & 1 != 0;
    let size = i >> 30;
    let rn = (i >> 5 & 31) as u8;
    o.rn = rn;
    match i >> 28 & 3 {
        0 => {
            if v {
                // structures: 0Q001100 / 0Q001101
                if size < 2 && i >> 24 & 0xbe == 0x0c {
                    o.kind = K::SimdMem;
                }
                return;
            }
            if i >> 24 & 1 != 0 {
                return;
            }
            exclusive(i, o);
        }
        1 => {
            if i >> 24 & 1 != 0 {
                // LDAPUR and friends (RCPC2) are not implemented
                return;
            }
            // literal
            o.imm = sx(i >> 5 & 0x7ffff, 19) << 2;
            if v {
                if size == 3 {
                    return;
                }
                o.kind = K::LdrVLit;
                o.rd = (i & 31) as u8;
                o.sz = 2 + size as u8;
            } else {
                o.rd = zw(i);
                o.kind = K::LdrLit;
                o.sz = match size {
                    0 => 2,
                    1 => 3,
                    2 => 2 | 4 | 8,
                    _ => {
                        o.kind = K::Nop; // prfm
                        3
                    }
                };
            }
        }
        2 => {
            // pairs
            let load = i >> 22 & 1 != 0;
            let scale;
            if v {
                if size == 3 {
                    return;
                }
                o.kind = if load { K::LdpV } else { K::StpV };
                o.rd = (i & 31) as u8;
                o.ra = (i >> 10 & 31) as u8;
                scale = 2 + size;
                o.sz = scale as u8;
            } else {
                o.kind = if load { K::Ldp } else { K::Stp };
                (o.rd, o.ra) = if load { (zw(i), zw(i >> 10)) } else { (zr(i), zr(i >> 10)) };
                scale = match size {
                    0 => 2,
                    2 => 3,
                    1 if load && i >> 23 & 3 != 0 => 2,
                    _ => {
                        o.kind = K::Udf;
                        return;
                    }
                };
                o.sz = scale as u8 | if size == 1 { 4 } else { 0 };
            }
            o.imm = sx(i >> 15 & 0x7f, 7) << scale;
            o.amt = match i >> 23 & 3 {
                1 => mode::POST,
                3 => mode::PRE,
                _ => mode::OFF,
            };
        }
        _ => {
            if !v && i >> 24 & 1 == 0 && i >> 21 & 1 != 0 && i >> 10 & 3 == 0 {
                // atomics (bits 23 and 22 are acquire and release)
                let (opc, o3) = (i >> 12 & 7, i >> 15 & 1);
                o.sz = size as u8;
                o.rm = zr(i >> 16);
                o.rd = zw(i);
                if o3 == 0 {
                    o.kind = K::Amo;
                    o.sh = opc as u8;
                } else if opc == 0 {
                    o.kind = K::Amo;
                    o.sh = 8;
                } else if opc == 4 && i >> 16 & 31 == 31 {
                    o.kind = K::Ldar; // ldapr
                }
                return;
            }
            let opc = i >> 22 & 3;
            let scale;
            let mut prfm = false;
            if v {
                scale = if opc & 2 != 0 { 4 } else { size };
                if opc & 2 != 0 && size != 0 {
                    return;
                }
                o.kind = if opc & 1 != 0 { K::LdrV } else { K::StrV };
                o.rd = (i & 31) as u8;
                o.sz = scale as u8;
            } else {
                scale = size;
                o.sz = size as u8;
                match opc {
                    0 => (o.kind, o.rd) = (K::Str, zr(i)),
                    1 => (o.kind, o.rd) = (K::Ldr, zw(i)),
                    _ => {
                        if size == 3 {
                            if opc == 3 {
                                return;
                            }
                            prfm = true;
                        } else if size == 2 && opc == 3 {
                            return;
                        }
                        (o.kind, o.rd) = (K::Ldr, zw(i));
                        o.sz |= 4 | if opc == 2 { 8 } else { 0 };
                    }
                }
            }
            if i >> 24 & 1 != 0 {
                o.imm = ((i >> 10 & 0xfff) as u64) << scale;
            } else if i >> 21 & 1 == 0 {
                o.imm = sx(i >> 12 & 0x1ff, 9);
                match i >> 10 & 3 {
                    0 => {}
                    1 => o.amt = mode::POST,
                    3 => o.amt = mode::PRE,
                    _ => {
                        if v {
                            o.kind = K::Udf;
                            return;
                        }
                        o.kind = if o.kind == K::Ldr { K::LdrT } else { K::StrT };
                    }
                }
            } else {
                match i >> 10 & 3 {
                    2 => {
                        let opt = i >> 13 & 7;
                        if opt & 2 == 0 {
                            o.kind = K::Udf;
                            return;
                        }
                        o.amt = mode::REG;
                        o.rm = zr(i >> 16);
                        o.sh = opt as u8 | if i >> 12 & 1 != 0 { (scale as u8) << 4 } else { 0 };
                    }
                    _ => {
                        o.kind = K::Udf;
                        return;
                    }
                }
            }
            if prfm {
                o.kind = K::Nop;
                return;
            }
            if o.amt == mode::OFF {
                o.kind = match (o.kind, o.sz) {
                    (K::Ldr, 3) => K::Ldr64I,
                    (K::Ldr, 2) => K::Ldr32I,
                    (K::Ldr, 0) => K::Ldr8I,
                    (K::Str, 3) => K::Str64I,
                    (K::Str, 2) => K::Str32I,
                    (K::Str, 0) => K::Str8I,
                    (k, _) => k,
                };
            }
        }
    }
}

fn exclusive(i: u32, o: &mut Op) {
    let size = i >> 30;
    let (o2, l, o1, o0) = (i >> 23 & 1, i >> 22 & 1, i >> 21 & 1, i >> 15 & 1);
    let rs = i >> 16;
    o.sz = size as u8;
    match (o2, o1) {
        (0, 0) => {
            if l != 0 {
                (o.kind, o.rd) = (K::Ldx, zw(i));
            } else {
                (o.kind, o.rd, o.rm) = (K::Stx, zr(i), zw(rs));
            }
        }
        (0, _) => {
            if size >= 2 {
                if l != 0 {
                    (o.kind, o.rd, o.ra) = (K::Ldxp, zw(i), zw(i >> 10));
                } else {
                    (o.kind, o.rd, o.ra, o.rm) = (K::Stxp, zr(i), zr(i >> 10), zw(rs));
                }
            } else if i >> 10 & 31 == 31 && rs & 1 == 0 && i & 1 == 0 {
                (o.kind, o.sz) = (K::Casp, 2 + size as u8);
                (o.rd, o.rm) = ((i & 31) as u8, (rs & 31) as u8);
            }
        }
        (_, 0) => {
            let _ = o0; // LDLAR/STLLR are LDAR/STLR here
            if l != 0 {
                (o.kind, o.rd) = (K::Ldar, zw(i));
            } else {
                (o.kind, o.rd) = (K::Stlr, zr(i));
            }
        }
        _ => {
            if i >> 10 & 31 == 31 {
                (o.kind, o.rd, o.rm) = (K::Cas, zr(i), (rs & 31) as u8);
            }
        }
    }
}
