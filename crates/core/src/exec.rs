//! The interpreter: runs a decoded block.

use crate::bus::Bus;
use crate::cpu::{cond_packed, f, pack, Cpu, Exc, R};
use crate::op::{alu, ext, mode, Op, K, SP, ZR, ZW};

/// Whether `cond` holds for flags in the lazy form.
#[inline(always)]
pub(crate) fn cond(c: u8, op: u32, a: u64, b: u64) -> bool {
    if op == f::SUB64 || op == f::SUB32 {
        // The usual compare-and-branch.
        let r = match c >> 1 {
            0 => a == b,
            1 => a >= b,
            4 => a > b,
            5 => a as i64 >= b as i64,
            6 => a as i64 > b as i64,
            _ => return cond_packed(c, pack(op, a, b)),
        };
        return r != (c & 1 != 0);
    }
    cond_packed(c, pack(op, a, b))
}

/// The transformed second operand.
#[inline(always)]
pub(crate) fn op2(v: u64, sh: u8, amt: u8, sf: bool) -> u64 {
    let n = amt as u32 & 63;
    match (sh, sf) {
        (ext::LSL, _) => v << n,
        (ext::LSR, true) => v >> n,
        (ext::LSR, false) => (v as u32 >> n) as u64,
        (ext::ASR, true) => (v as i64 >> n) as u64,
        (ext::ASR, false) => (v as i32 >> n) as u32 as u64,
        (3, true) => v.rotate_right(n),
        (3, false) => (v as u32).rotate_right(n) as u64,
        _ => extend(v, sh & 7) << n,
    }
}

#[inline(always)]
pub(crate) fn extend(v: u64, option: u8) -> u64 {
    match option {
        0 => v as u8 as u64,
        1 => v as u16 as u64,
        2 => v as u32 as u64,
        4 => v as i8 as i64 as u64,
        5 => v as i16 as i64 as u64,
        6 => v as i32 as i64 as u64,
        _ => v,
    }
}

pub(crate) fn dp1(op: u8, a: u64, sf: bool) -> u64 {
    let w = a as u32;
    match (op, sf) {
        (0, true) => a.reverse_bits(),
        (0, false) => w.reverse_bits() as u64,
        (1, true) => (a >> 8 & 0x00ff_00ff_00ff_00ff) | (a & 0x00ff_00ff_00ff_00ff) << 8,
        (1, false) => ((w >> 8 & 0x00ff_00ff) | (w & 0x00ff_00ff) << 8) as u64,
        (2, true) => a.swap_bytes().rotate_left(32),
        (2, false) => w.swap_bytes() as u64,
        (3, _) => a.swap_bytes(),
        (4, true) => a.leading_zeros() as u64,
        (4, false) => w.leading_zeros() as u64,
        (_, true) => ((a ^ (a as i64 >> 1) as u64) << 1 | 1).leading_zeros() as u64,
        (_, false) => ((w ^ (w as i32 >> 1) as u32) << 1 | 1).leading_zeros() as u64,
    }
}

pub(crate) fn crc32(mut crc: u32, v: u64, bytes: u32, castagnoli: bool) -> u32 {
    let poly = if castagnoli { 0x82f6_3b78 } else { 0xedb8_8320 };
    for i in 0..bytes {
        crc ^= (v >> (8 * i)) as u8 as u32;
        for _ in 0..8 {
            crc = crc >> 1 ^ if crc & 1 != 0 { poly } else { 0 };
        }
    }
    crc
}

fn sx32(v: u64) -> u64 {
    v as i32 as i64 as u64
}

impl<B: Bus> Cpu<B> {
    /// Run the ops of a block, from `h.pc`.
    pub(crate) fn interpret(&mut self, ops: &[Op]) {
        let start = self.h.pc;
        let left = self.h.left;
        let mut next = start + 4 * ops.len() as u64;
        let mut n = ops.len();
        for (i, o) in ops.iter().enumerate() {
            macro_rules! x {
                ($r:ident) => {
                    unsafe { *self.h.x.get_unchecked(o.$r as usize) }
                };
            }
            macro_rules! w {
                ($r:ident) => {
                    x!($r) as u32
                };
            }
            macro_rules! set {
                ($v:expr) => {{
                    let v: u64 = $v;
                    unsafe { *self.h.x.get_unchecked_mut(o.rd as usize) = v }
                }};
            }
            macro_rules! flags {
                ($op:expr, $a:expr, $b:expr) => {{
                    self.h.fop = $op;
                    self.h.fa = $a;
                    self.h.fb = $b;
                }};
            }
            macro_rules! pc {
                () => {
                    start.wrapping_add(4 * i as u64)
                };
            }
            macro_rules! ok {
                ($e:expr) => {
                    match $e {
                        Ok(v) => v,
                        Err(e) => {
                            self.h.pc = pc!();
                            self.h.left = left - i as i32;
                            return self.take_sync(e);
                        }
                    }
                };
            }
            macro_rules! branch {
                ($c:expr) => {
                    if $c {
                        next = pc!().wrapping_add(o.imm);
                    }
                };
            }
            match o.kind {
                K::MovI => set!(o.imm),
                K::Mov64 => set!(x!(rm)),
                K::Mov32 => set!(w!(rm) as u64),
                K::AddI64 => set!(x!(rn).wrapping_add(o.imm)),
                K::AddI32 => set!(w!(rn).wrapping_add(o.imm as u32) as u64),
                K::SubsI64 => {
                    let a = x!(rn);
                    flags!(f::SUB64, a, o.imm);
                    set!(a.wrapping_sub(o.imm));
                }
                K::SubsI32 => {
                    let a = w!(rn);
                    flags!(f::SUB32, sx32(a as u64), o.imm);
                    set!(a.wrapping_sub(o.imm as u32) as u64);
                }
                K::AddsI64 => {
                    let a = x!(rn);
                    flags!(f::ADD64, a, o.imm);
                    set!(a.wrapping_add(o.imm));
                }
                K::AddsI32 => {
                    let a = w!(rn);
                    flags!(f::ADD32, sx32(a as u64), o.imm);
                    set!(a.wrapping_add(o.imm as u32) as u64);
                }
                K::AndI => set!(x!(rn) & o.imm),
                K::OrrI64 => set!(x!(rn) | o.imm),
                K::OrrI32 => set!((x!(rn) | o.imm) as u32 as u64),
                K::EorI64 => set!(x!(rn) ^ o.imm),
                K::EorI32 => set!((x!(rn) ^ o.imm) as u32 as u64),
                K::AndsI => {
                    let r = x!(rn) & o.imm;
                    flags!(f::LOGIC, if o.sz != 0 { r } else { sx32(r) }, 0);
                    set!(r);
                }
                K::Add64 => set!(x!(rn).wrapping_add(x!(rm))),
                K::Add32 => set!(w!(rn).wrapping_add(w!(rm)) as u64),
                K::Sub64 => set!(x!(rn).wrapping_sub(x!(rm))),
                K::Sub32 => set!(w!(rn).wrapping_sub(w!(rm)) as u64),
                K::Subs64 => {
                    let (a, b) = (x!(rn), x!(rm));
                    flags!(f::SUB64, a, b);
                    set!(a.wrapping_sub(b));
                }
                K::Subs32 => {
                    let (a, b) = (w!(rn), w!(rm));
                    flags!(f::SUB32, sx32(a as u64), sx32(b as u64));
                    set!(a.wrapping_sub(b) as u64);
                }
                K::And64 => set!(x!(rn) & x!(rm)),
                K::And32 => set!((w!(rn) & w!(rm)) as u64),
                K::Orr64 => set!(x!(rn) | x!(rm)),
                K::Orr32 => set!((w!(rn) | w!(rm)) as u64),
                K::Eor64 => set!(x!(rn) ^ x!(rm)),
                K::Eor32 => set!((w!(rn) ^ w!(rm)) as u64),
                K::Ubfx => set!(x!(rn) >> (o.amt & 63) & o.imm),
                K::Ubfiz => set!(x!(rn) << (o.amt & 63) & o.imm),
                K::Lsl64 => set!(x!(rn) << (o.amt & 63)),
                K::Lsr64 => set!(x!(rn) >> (o.amt & 63)),
                K::Sbf64 => set!(((x!(rn) << (o.amt & 63)) as i64 >> (o.sh & 63)) as u64),
                K::Sbf32 => set!(((x!(rn) << (o.amt & 63)) as i64 >> (o.sh & 63)) as u32 as u64),
                K::Adr => set!(pc!().wrapping_add(o.imm)),
                K::Adrp => set!((pc!() & !0xfff).wrapping_add(o.imm)),
                K::Ldr64I => set!(ok!(self.rd::<8>(x!(rn).wrapping_add(o.imm)))),
                K::Ldr32I => set!(ok!(self.rd::<4>(x!(rn).wrapping_add(o.imm)))),
                K::Ldr8I => set!(ok!(self.rd::<1>(x!(rn).wrapping_add(o.imm)))),
                K::Str64I => ok!(self.wr::<8>(x!(rn).wrapping_add(o.imm), x!(rd))),
                K::Str32I => ok!(self.wr::<4>(x!(rn).wrapping_add(o.imm), x!(rd))),
                K::Str8I => ok!(self.wr::<1>(x!(rn).wrapping_add(o.imm), x!(rd))),
                K::Ldp => ok!(self.ldp(o)),
                K::Stp => ok!(self.stp(o)),
                K::Ldr => ok!(self.ldr(o)),
                K::Str => ok!(self.str(o)),
                K::Csel => {
                    let r = if cond(o.sh, self.h.fop, self.h.fa, self.h.fb) {
                        x!(rn)
                    } else {
                        let b = x!(rm);
                        match o.amt {
                            0 => b,
                            1 => b.wrapping_add(1),
                            2 => !b,
                            _ => b.wrapping_neg(),
                        }
                    };
                    set!(if o.sz != 0 { r } else { r as u32 as u64 });
                }
                K::B => branch!(true),
                K::Bl => {
                    set!(pc!().wrapping_add(4));
                    branch!(true);
                }
                K::Bcond => branch!(cond(o.sh, self.h.fop, self.h.fa, self.h.fb)),
                K::Cbz64 => branch!(x!(rn) == 0),
                K::Cbnz64 => branch!(x!(rn) != 0),
                K::Cbz32 => branch!(w!(rn) == 0),
                K::Cbnz32 => branch!(w!(rn) != 0),
                K::Tbz => branch!(x!(rn) >> (o.amt & 63) & 1 == 0),
                K::Tbnz => branch!(x!(rn) >> (o.amt & 63) & 1 != 0),
                K::Br | K::Blr | K::Ret => {
                    next = self.branch_target(x!(rn));
                    if o.kind == K::Blr {
                        set!(pc!().wrapping_add(4));
                    }
                }
                K::Nop => {}
                K::Sys | K::SysEnd => {
                    self.h.pc = pc!();
                    self.h.left = left - i as i32;
                    if let Err(e) = self.exec_sys(o) {
                        return self.take_sync(e);
                    }
                    if o.kind == K::SysEnd {
                        self.h.left -= 1;
                        return;
                    }
                    if self.after_sys(o.kind) {
                        n = i + 1;
                        next = pc!().wrapping_add(4);
                        break;
                    }
                }
                _ => {
                    self.h.pc = pc!();
                    ok!(self.exec_other(o));
                }
            }
        }
        self.h.pc = next;
        self.h.left = left - n as i32;
    }

    /// An indirect branch target, without the tag of a tagged address.
    #[inline(always)]
    pub(crate) fn branch_target(&self, t: u64) -> u64 {
        let hi = t >> 48;
        if hi == 0 || hi == 0xffff {
            return t;
        }
        let tcr = self.h.s.tcr;
        if t >> 55 & 1 != 0 && tcr >> 38 & 1 != 0 {
            t | 0xff << 56
        } else if t >> 55 & 1 == 0 && tcr >> 37 & 1 != 0 {
            t & !(0xff << 56)
        } else {
            t
        }
    }

    /// The less frequent instructions. Needs `h.pc`, not for branches.
    pub(crate) fn exec_other(&mut self, o: &Op) -> R<()> {
        let (a, b) = (self.h.x[o.rn as usize], self.h.x[o.rm as usize]);
        let sf = o.sz & 1 != 0;
        let trunc = |v: u64, sf: bool| if sf { v } else { v as u32 as u64 };
        let r = match o.kind {
            K::Alu64 | K::Alu32 => {
                let sf = o.kind == K::Alu64;
                let b = trunc(op2(b, o.sh, o.amt, sf), sf);
                let a = trunc(a, sf);
                let (sa, sb) = if sf { (a, b) } else { (sx32(a), sx32(b)) };
                let r = match o.sz {
                    alu::ADD | alu::ADDS => a.wrapping_add(b),
                    alu::SUB | alu::SUBS => a.wrapping_sub(b),
                    alu::AND | alu::ANDS => a & b,
                    alu::ORR => a | b,
                    alu::EOR => a ^ b,
                    alu::BIC | alu::BICS => a & !b,
                    alu::ORN => a | !b,
                    _ => a ^ !b,
                };
                let h = &mut self.h;
                match o.sz {
                    alu::ADDS => (h.fop, h.fa, h.fb) = (if sf { f::ADD64 } else { f::ADD32 }, sa, sb),
                    alu::SUBS => (h.fop, h.fa, h.fb) = (if sf { f::SUB64 } else { f::SUB32 }, sa, sb),
                    alu::ANDS | alu::BICS => (h.fop, h.fa, h.fb) = (f::LOGIC, if sf { r } else { sx32(r) }, 0),
                    _ => {}
                }
                trunc(r, sf)
            }
            K::MovK => trunc((a & !(0xffff << (o.amt & 63))) | o.imm, sf),
            K::BfmL | K::BfmR => {
                let v = if o.kind == K::BfmL { a << (o.amt & 63) } else { a >> (o.amt & 63) };
                // A bit field insert reads its destination.
                let d = if o.rd == ZW { 0 } else { self.h.x[o.rd as usize] };
                trunc((d & !o.imm) | (v & o.imm), sf)
            }
            K::Extr64 => if o.amt == 0 { b } else { b >> o.amt | a << (64 - o.amt as u32) },
            K::Extr32 => (((a << 32 | b as u32 as u64) >> o.amt) as u32) as u64,
            K::Adc => {
                let c = self.h.nzcv() >> 29 & 1;
                let b = if o.sz & 2 != 0 { !b } else { b };
                let (r, nzcv) = if sf {
                    let r = a as u128 + b as u128 + c as u128;
                    let v = (!(a ^ b) & (a ^ r as u64)) >> 63;
                    (r as u64, (r as u64 >> 63) << 31 | ((r as u64 == 0) as u64) << 30 | ((r >> 64) as u64) << 29 | v << 28)
                } else {
                    let (a, b) = (a as u32, b as u32);
                    let r = a as u64 + b as u64 + c;
                    let v = ((!(a ^ b) & (a ^ r as u32)) >> 31) as u64;
                    (r as u32 as u64, (r >> 31 & 1) << 31 | ((r as u32 == 0) as u64) << 30 | (r >> 32) << 29 | v << 28)
                };
                if o.sz & 4 != 0 {
                    self.h.set_nzcv(nzcv);
                }
                r
            }
            K::CcmpR | K::CcmpI => {
                let b = if o.kind == K::CcmpI { o.imm } else { b };
                let h = &mut self.h;
                if cond(o.sh, h.fop, h.fa, h.fb) {
                    let op = match (sf, o.sz & 2 != 0) {
                        (true, true) => f::SUB64,
                        (true, false) => f::ADD64,
                        (false, true) => f::SUB32,
                        (false, false) => f::ADD32,
                    };
                    (h.fop, h.fa, h.fb) = if sf { (op, a, b) } else { (op, sx32(a), sx32(b)) };
                } else {
                    h.set_nzcv((o.amt as u64) << 28);
                }
                return Ok(());
            }
            K::Madd64 | K::Madd32 => {
                let m = a.wrapping_mul(b);
                let c = self.h.x[o.ra as usize];
                trunc(if o.sz & 1 != 0 { c.wrapping_sub(m) } else { c.wrapping_add(m) }, o.kind == K::Madd64)
            }
            K::Mull => {
                let m = if o.sz & 1 != 0 { (a as u32 as u64) * (b as u32 as u64) } else { (a as i32 as i64).wrapping_mul(b as i32 as i64) as u64 };
                let c = self.h.x[o.ra as usize];
                if o.sz & 2 != 0 { c.wrapping_sub(m) } else { c.wrapping_add(m) }
            }
            K::Mulh => mulh(a, b, sf),
            K::Div => match o.sz {
                0 => (a as u32).checked_div(b as u32).unwrap_or(0) as u64,
                1 => a.checked_div(b).unwrap_or(0),
                2 => if b as u32 == 0 { 0 } else { (a as i32).wrapping_div(b as i32) as u32 as u64 },
                _ => if b == 0 { 0 } else { (a as i64).wrapping_div(b as i64) as u64 },
            },
            K::Shv => {
                let n = b as u32 & if sf { 63 } else { 31 };
                trunc(op2(a, o.sh, n as u8, sf), sf)
            }
            K::Crc => crc32(a as u32, b, 1 << o.sz, o.sh != 0) as u64,
            K::Dp1 => dp1(o.sh, a, sf),
            K::LdrLit => {
                let v = self.read(self.h.pc.wrapping_add(o.imm), 1 << (o.sz & 3))?;
                if o.sz & 4 != 0 { sx32(v) } else { v }
            }
            K::LdrT => {
                let v = self.read_user(a.wrapping_add(o.imm), 1 << (o.sz & 3))?;
                sign(v, o.sz)
            }
            K::StrT => return self.write_user(a.wrapping_add(o.imm), 1 << (o.sz & 3), self.h.x[o.rd as usize]),
            K::Barrier => {
                self.barrier();
                return Ok(());
            }
            K::Clrex => {
                self.h.mon = None;
                return Ok(());
            }
            K::Ldar => {
                self.aligned(a, 1 << o.sz, false)?;
                let v = self.read(a, 1 << o.sz)?;
                self.barrier();
                v
            }
            K::Stlr => {
                self.aligned(a, 1 << o.sz, true)?;
                self.barrier();
                self.write(a, 1 << o.sz, self.h.x[o.rd as usize])?;
                self.barrier();
                return Ok(());
            }
            K::Ldx | K::Ldxp | K::Stx | K::Stxp | K::Cas | K::Casp | K::Amo => return self.exec_atomic(o),
            K::LdrV | K::StrV | K::LdrVLit | K::LdpV | K::StpV => return self.exec_v_mem(o),
            K::Simd => return self.exec_simd(o.inst),
            K::SimdMem => return self.exec_simd_mem(o.inst),
            K::Udf => return Err(Exc::undefined()),
            _ => unreachable!("{:?} is handled by its caller", o.kind),
        };
        self.h.x[o.rd as usize] = r;
        Ok(())
    }

    fn aligned(&mut self, va: u64, size: u64, write: bool) -> R<()> {
        if va & (size - 1) != 0 {
            return Err(Exc { esr: 0x25 << 26 | 1 << 25 | (write as u64) << 6 | 0x21, far: Some(va) });
        }
        Ok(())
    }

    pub(crate) fn barrier(&self) {
        if self.shared {
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The address of a load or store, and the base register's new value if it is written back.
    #[inline(always)]
    pub(crate) fn address(&self, o: &Op) -> (u64, Option<u64>) {
        let base = self.h.x[o.rn as usize];
        match o.amt {
            mode::OFF => (base.wrapping_add(o.imm), None),
            mode::PRE => (base.wrapping_add(o.imm), Some(base.wrapping_add(o.imm))),
            mode::POST => (base, Some(base.wrapping_add(o.imm))),
            _ => (base.wrapping_add(extend(self.h.x[o.rm as usize], o.sh & 7) << (o.sh >> 4)), None),
        }
    }

    fn ldr(&mut self, o: &Op) -> R<()> {
        let (va, wb) = self.address(o);
        let v = self.read(va, 1 << (o.sz & 3))?;
        if let Some(b) = wb {
            self.h.x[o.rn as usize] = b;
        }
        self.h.x[o.rd as usize] = sign(v, o.sz);
        Ok(())
    }

    fn str(&mut self, o: &Op) -> R<()> {
        let (va, wb) = self.address(o);
        self.write(va, 1 << (o.sz & 3), self.h.x[o.rd as usize])?;
        if let Some(b) = wb {
            self.h.x[o.rn as usize] = b;
        }
        Ok(())
    }

    fn ldp(&mut self, o: &Op) -> R<()> {
        let (va, wb) = self.address(o);
        let n = 1u64 << (o.sz & 3);
        let (mut a, mut b) = (self.read(va, n as u8)?, self.read(va.wrapping_add(n), n as u8)?);
        if o.sz & 4 != 0 {
            (a, b) = (sx32(a), sx32(b));
        }
        if let Some(b) = wb {
            self.h.x[o.rn as usize] = b;
        }
        self.h.x[o.rd as usize] = a;
        self.h.x[o.ra as usize] = b;
        Ok(())
    }

    fn stp(&mut self, o: &Op) -> R<()> {
        let (va, wb) = self.address(o);
        let n = 1u64 << (o.sz & 3);
        self.write(va, n as u8, self.h.x[o.rd as usize])?;
        self.write(va.wrapping_add(n), n as u8, self.h.x[o.ra as usize])?;
        if let Some(b) = wb {
            self.h.x[o.rn as usize] = b;
        }
        Ok(())
    }

    /// Exclusives, compare-and-swap and atomic read-modify-write.
    pub(crate) fn exec_atomic(&mut self, o: &Op) -> R<()> {
        let va = self.h.x[o.rn as usize];
        let size = 1u8 << o.sz;
        let m = if size == 8 { u64::MAX } else { (1u64 << (8 * size)) - 1 };
        let next = |r: u8| if r == 30 { ZR } else { r + 1 };
        match o.kind {
            K::Ldx => {
                let (p, pa) = self.atomic_ptr(va, size, false)?;
                let v = unsafe { crate::mem::load(p, size) };
                self.barrier();
                self.h.mon = Some((pa, size, [v, 0]));
                self.h.x[o.rd as usize] = v;
            }
            K::Ldxp => {
                let (p, pa) = self.atomic_ptr(va, size * 2, false)?;
                let v = unsafe { if size == 8 { read128(p, self.shared) } else { let v = crate::mem::load(p, 8); [v & m, v >> 32] } };
                self.barrier();
                self.h.mon = Some((pa, size * 2, v));
                self.h.x[o.rd as usize] = v[0];
                self.h.x[o.ra as usize] = v[1];
            }
            K::Stx | K::Stxp => {
                let pair = o.kind == K::Stxp;
                let total = if pair { size * 2 } else { size };
                let (p, pa) = self.atomic_ptr(va, total, true)?;
                let (a, b) = (self.h.x[o.rd as usize] & m, if pair { self.h.x[o.ra as usize] & m } else { 0 });
                let ok = match self.h.mon.take() {
                    Some((mpa, msize, old)) if (mpa, msize) == (pa, total) => unsafe {
                        if total == 16 {
                            cas128(p, old, [a, b], self.shared) == old
                        } else if pair {
                            let old = old[0] | old[1] << 32;
                            cas(p, 8, old, a | b << 32, self.shared) == old
                        } else {
                            cas(p, size, old[0], a, self.shared) == old[0]
                        }
                    },
                    _ => false,
                };
                self.h.x[o.rm as usize] = !ok as u64;
            }
            K::Cas => {
                let (p, _) = self.atomic_ptr(va, size, true)?;
                let expect = if o.rm == SP { 0 } else { self.h.x[o.rm as usize] & m };
                let old = unsafe { cas(p, size, expect, self.h.x[o.rd as usize] & m, self.shared) };
                self.h.x[if o.rm == SP { ZW } else { o.rm } as usize] = old;
            }
            K::Casp => {
                let (p, _) = self.atomic_ptr(va, size * 2, true)?;
                let get = |s: &Self, r: u8| [s.h.x[r as usize] & m, s.h.x[next(r) as usize] & m];
                let (expect, new) = (get(self, o.rm), get(self, o.rd));
                let old = if size == 8 {
                    unsafe { cas128(p, expect, new, self.shared) }
                } else {
                    let v = unsafe { cas(p, 8, expect[0] | expect[1] << 32, new[0] | new[1] << 32, self.shared) };
                    [v & m, v >> 32]
                };
                self.h.x[o.rm as usize] = old[0];
                self.h.x[if o.rm == 30 { ZW } else { o.rm + 1 } as usize] = old[1];
            }
            _ => {
                let (p, _) = self.atomic_ptr(va, size, true)?;
                let b = self.h.x[o.rm as usize] & m;
                let old = unsafe { rmw(p, size, b, o.sh, m, self.shared) };
                self.h.x[o.rd as usize] = old;
            }
        }
        Ok(())
    }
}

#[inline(always)]
pub(crate) fn sign(v: u64, sz: u8) -> u64 {
    if sz & 4 == 0 {
        return v;
    }
    let r = match sz & 3 {
        0 => v as i8 as i64,
        1 => v as i16 as i64,
        _ => v as i32 as i64,
    } as u64;
    if sz & 8 != 0 { r } else { r as u32 as u64 }
}

pub(crate) fn mulh(a: u64, b: u64, unsigned: bool) -> u64 {
    if unsigned { ((a as u128 * b as u128) >> 64) as u64 } else { ((a as i64 as i128 * b as i64 as i128) >> 64) as u64 }
}

unsafe fn rmw(p: *mut u8, size: u8, b: u64, op: u8, m: u64, shared: bool) -> u64 {
    let up = 64 - 8 * size as u32;
    loop {
        let old = crate::mem::load(p, size);
        let s = |v: u64| (v << up) as i64;
        let new = match op {
            0 => old.wrapping_add(b),
            1 => old & !b,
            2 => old ^ b,
            3 => old | b,
            4 => if s(old) > s(b) { old } else { b },
            5 => if s(old) < s(b) { old } else { b },
            6 => old.max(b),
            7 => old.min(b),
            _ => b,
        } & m;
        if cas(p, size, old, new, shared) == old {
            return old;
        }
    }
}

/// Compare and swap; returns what was there.
unsafe fn cas(p: *mut u8, size: u8, old: u64, new: u64, shared: bool) -> u64 {
    use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering::SeqCst};
    if !shared {
        let cur = crate::mem::load(p, size);
        if cur == old {
            crate::mem::store(p, size, new);
        }
        return cur;
    }
    macro_rules! go {
        ($a:ident, $t:ty) => {
            $a::from_ptr(p as *mut $t).compare_exchange(old as $t, new as $t, SeqCst, SeqCst).unwrap_or_else(|c| c) as u64
        };
    }
    match size {
        1 => go!(AtomicU8, u8),
        2 => go!(AtomicU16, u16),
        4 => go!(AtomicU32, u32),
        _ => go!(AtomicU64, u64),
    }
}

/// Neither wasm nor stable Rust has a 16-byte atomic: those of all cores take turns. (Software that
/// updates a pair with these does not also write the halves separately without a lock of its own.)
static PAIR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn paired<T>(shared: bool, f: impl FnOnce() -> T) -> T {
    use std::sync::atomic::Ordering::*;
    if !shared {
        return f();
    }
    while PAIR.compare_exchange_weak(false, true, Acquire, Relaxed).is_err() {
        std::hint::spin_loop();
    }
    let r = f();
    PAIR.store(false, Release);
    r
}

unsafe fn read128(p: *const u8, shared: bool) -> [u64; 2] {
    paired(shared, || (p as *const [u64; 2]).read_unaligned())
}

unsafe fn cas128(p: *mut u8, old: [u64; 2], new: [u64; 2], shared: bool) -> [u64; 2] {
    paired(shared, || {
        let p = p as *mut [u64; 2];
        let cur = p.read_unaligned();
        if cur == old {
            p.write_unaligned(new);
        }
        cur
    })
}
