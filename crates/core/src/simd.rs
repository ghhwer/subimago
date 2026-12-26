//! FP and Advanced SIMD, one lane at a time: the reference the JIT's wasm SIMD is checked against,
//! and what runs the instructions the JIT does not translate.

use crate::bus::Bus;
use crate::cpu::{cond_packed, f, Cpu, Exc, R};
use crate::crypto;
use crate::op::{Op, K, ZR, ZW};
use crate::softfp::{self as fp, Cmp, Rm, F2};

type V = [u64; 2];
const QC: u64 = 1 << 27;

/// Lane `i` of size 8 << s bits, zero-extended.
#[inline(always)]
pub(crate) fn get(v: &V, s: u32, i: usize) -> u64 {
    let bit = i << (3 + s);
    let w = v[bit >> 6] >> (bit & 63);
    if s == 3 { w } else { w & ((1 << (8 << s)) - 1) }
}
#[inline(always)]
pub(crate) fn put(v: &mut V, s: u32, i: usize, x: u64) {
    let bit = i << (3 + s);
    if s == 3 {
        v[bit >> 6] = x;
        return;
    }
    let m = (1u64 << (8 << s)) - 1;
    let w = &mut v[bit >> 6];
    *w = *w & !(m << (bit & 63)) | (x & m) << (bit & 63);
}
#[inline(always)]
fn sext(x: u64, s: u32) -> i64 {
    let up = 64 - (8 << s);
    (x << up) as i64 >> up
}
fn zext(x: u64, s: u32) -> u64 {
    if s == 3 { x } else { x & ((1 << (8 << s)) - 1) }
}
/// Widened to a type every sum and difference fits in.
fn wide(x: u64, s: u32, u: bool) -> i128 {
    if u { x as i128 } else { sext(x, s) as i128 }
}

/// Clamp to a lane of size `s`; true if that changed it.
fn sat(x: i128, s: u32, u: bool) -> (u64, bool) {
    let bits = 8 << s;
    let (lo, hi) = if u { (0, (1i128 << bits) - 1) } else { (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1) };
    let c = x.clamp(lo, hi);
    (zext(c as u64, s), c != x)
}

/// Shift left by the signed amount in `n`'s low byte, optionally rounding right shifts.
fn shift_by(x: i128, n: u64, round: bool, s: u32) -> i128 {
    let n = n as i8 as i32;
    if n >= 0 {
        // Beyond the lane everything is shifted out (or saturates): keep the magnitude representable.
        let bits = 8 << s;
        if n >= bits { if x == 0 { 0 } else { x.signum() << 100 } } else { x << n }
    } else {
        let n = (-n).min(100) as u32;
        if round { (x + (1i128 << (n - 1))) >> n } else { x >> n }
    }
}

fn pmul8(a: u64, b: u64) -> u64 {
    (0..8).filter(|i| b >> i & 1 != 0).fold(0, |r, i| r ^ a << i)
}

/// Expand the immediate of MOVI, MVNI, ORR and BIC (vector, immediate) and FMOV.
pub(crate) fn expand_imm(inst: u32) -> u64 {
    let (q_op, cmode) = (inst >> 29 & 1, inst >> 12 & 15);
    let b = (inst >> 11 & 0xe0 | inst >> 5 & 0x1f) as u64;
    let rep32 = |x: u64| x | x << 32;
    let rep16 = |x: u64| rep32(x | x << 16);
    match cmode >> 1 {
        n @ 0..=3 => rep32(b << (8 * n)),
        4 => rep16(b),
        5 => rep16(b << 8),
        6 => rep32(if cmode & 1 == 0 { b << 8 | 0xff } else { b << 16 | 0xffff }),
        _ => match (cmode & 1, q_op) {
            (0, 0) => rep16(b | b << 8),
            (0, _) => (0..8).filter(|i| b >> i & 1 != 0).fold(0, |r, i| r | 0xff << (8 * i)),
            (_, 0) => rep32(fp::imm8(b, false)),
            _ => fp::imm8(b, true),
        },
    }
}

impl<B: Bus> Cpu<B> {
    #[inline(always)]
    fn vset(&mut self, r: u32, v: V) {
        self.h.v[(r & 31) as usize] = v;
    }

    /// Loads and stores of one or two SIMD registers.
    pub(crate) fn exec_v_mem(&mut self, o: &Op) -> R<()> {
        let n = 1u64 << o.sz;
        if o.kind == K::LdrVLit {
            let va = self.h.pc.wrapping_add(o.imm);
            let v = self.read_v(va, n)?;
            self.vset(o.rd as u32, v);
            return Ok(());
        }
        let (va, wb) = self.address(o);
        match o.kind {
            K::LdrV => {
                let v = self.read_v(va, n)?;
                self.vset(o.rd as u32, v);
            }
            K::StrV => self.write_v(va, n, self.h.v[o.rd as usize])?,
            K::LdpV => {
                let (a, b) = (self.read_v(va, n)?, self.read_v(va.wrapping_add(n), n)?);
                self.vset(o.rd as u32, a);
                self.vset(o.ra as u32, b);
            }
            _ => {
                self.write_v(va, n, self.h.v[o.rd as usize])?;
                self.write_v(va.wrapping_add(n), n, self.h.v[o.ra as usize])?;
            }
        }
        if let Some(b) = wb {
            self.h.x[o.rn as usize] = b;
        }
        Ok(())
    }

    pub(crate) fn read_v(&mut self, va: u64, n: u64) -> R<V> {
        if n == 16 {
            return Ok([self.rd::<8>(va)?, self.rd::<8>(va.wrapping_add(8))?]);
        }
        Ok([self.read(va, n as u8)?, 0])
    }

    pub(crate) fn write_v(&mut self, va: u64, n: u64, v: V) -> R<()> {
        if n == 16 {
            self.wr::<8>(va, v[0])?;
            return self.wr::<8>(va.wrapping_add(8), v[1]);
        }
        self.write(va, n as u8, v[0])
    }

    /// LD1..LD4, ST1..ST4 and the single-structure and replicating forms.
    pub(crate) fn exec_simd_mem(&mut self, i: u32) -> R<()> {
        let (q, single, post, load, rm) = (i >> 30 & 1, i >> 24 & 1 != 0, i >> 23 & 1 != 0, i >> 22 & 1 != 0, i >> 16 & 31);
        let (rn, rt) = ((i >> 5 & 31) as usize, i & 31);
        let base = self.h.x[rn];
        let mut va = base;
        let reg = |k: u32| ((rt + k) & 31) as usize;
        if !post && i >> 16 & 31 != 0 {
            return Err(Exc::undefined());
        }
        if !single {
            let (opcode, size) = (i >> 12 & 15, i >> 10 & 3);
            let (rpt, selem) = match opcode {
                0 => (1, 4),
                2 => (4, 1),
                4 => (1, 3),
                6 => (3, 1),
                7 => (1, 1),
                8 => (1, 2),
                10 => (2, 1),
                _ => return Err(Exc::undefined()),
            };
            if i >> 21 & 1 != 0 || (size == 3 && q == 0 && selem != 1) {
                return Err(Exc::undefined());
            }
            let lanes = (8usize << q) >> size;
            let regs = rpt * selem;
            let mut out = [[0u64; 2]; 4];
            if !load {
                (0..regs).for_each(|k| out[k as usize] = self.h.v[reg(k)]);
            }
            if selem == 1 {
                for r in 0..regs as usize {
                    for w in 0..1 + q as usize {
                        if load { out[r][w] = self.rd::<8>(va)? } else { self.wr::<8>(va, out[r][w])? }
                        va = va.wrapping_add(8);
                    }
                }
            } else {
                for e in 0..lanes {
                    for r in 0..selem as usize {
                        if load {
                            let x = self.read(va, 1 << size)?;
                            put(&mut out[r], size, e, x);
                        } else {
                            self.write(va, 1 << size, get(&out[r], size, e))?;
                        }
                        va = va.wrapping_add(1 << size);
                    }
                }
            }
            if load {
                (0..regs).for_each(|k| self.h.v[reg(k)] = out[k as usize]);
            }
        } else {
            let (opcode, s, size) = (i >> 13 & 7, i >> 12 & 1, i >> 10 & 3);
            let selem = ((opcode & 1) << 1 | i >> 21 & 1) + 1;
            if opcode >> 1 == 3 {
                // replicate
                if !load || s != 0 {
                    return Err(Exc::undefined());
                }
                let mut out = [[0u64; 2]; 4];
                for r in out.iter_mut().take(selem as usize) {
                    let x = self.read(va, 1 << size)?;
                    (0..(8usize << q) >> size).for_each(|e| put(r, size, e, x));
                    va = va.wrapping_add(1 << size);
                }
                (0..selem).for_each(|k| self.h.v[reg(k)] = out[k as usize]);
            } else {
                let (scale, index) = match opcode >> 1 {
                    0 => (0, q << 3 | s << 2 | size),
                    1 if size & 1 == 0 => (1, q << 2 | s << 1 | size >> 1),
                    2 if size == 0 => (2, q << 1 | s),
                    2 if size == 1 && s == 0 => (3, q),
                    _ => return Err(Exc::undefined()),
                };
                let mut got = [0u64; 4];
                for k in 0..selem {
                    if load {
                        got[k as usize] = self.read(va, 1 << scale)?;
                    } else {
                        self.write(va, 1 << scale, get(&self.h.v[reg(k)], scale, index as usize))?;
                    }
                    va = va.wrapping_add(1 << scale);
                }
                if load {
                    (0..selem).for_each(|k| put(&mut self.h.v[reg(k)], scale, index as usize, got[k as usize]));
                }
            }
        }
        if post {
            self.h.x[rn] = if rm == 31 { va } else { base.wrapping_add(self.h.x[rm as usize]) };
        }
        Ok(())
    }

    /// FP and SIMD data processing.
    pub(crate) fn exec_simd(&mut self, i: u32) -> R<()> {
        let done = if i >> 28 & 1 != 0 && i >> 30 & 1 == 0 {
            if i >> 24 & 1 != 0 { self.fp_3src(i) } else if i >> 21 & 1 != 0 { self.fp_scalar(i) } else { self.fp_fixed(i) }
        } else {
            self.vector(i)
        };
        done.ok_or(Exc::undefined())
    }

    fn fp_3src(&mut self, i: u32) -> Option<()> {
        let d = match i >> 22 & 3 {
            0 => false,
            1 => true,
            _ => return None,
        };
        if i >> 29 != 0 {
            return None;
        }
        let v = |s: &Self, r: u32| {
            let x = s.h.v[(r & 31) as usize][0];
            if d { x } else { x as u32 as u64 }
        };
        let (n, m, mut a) = (v(self, i >> 5), v(self, i >> 16), v(self, i >> 10));
        let sign = if d { 1 << 63 } else { 1 << 31 };
        let (neg, sub) = (i >> 21 & 1 != 0, i >> 15 & 1 != 0);
        let mut n = n;
        // fmadd a+nm, fmsub a-nm, fnmadd -a-nm, fnmsub -a+nm
        if neg {
            a ^= sign;
        }
        if neg != sub {
            n ^= sign;
        }
        let r = fp::fma(a, n, m, d, self.h.s.fpcr);
        self.vset(i, [r, 0]);
        Some(())
    }

    fn fp_fixed(&mut self, i: u32) -> Option<()> {
        let sf = i >> 31 != 0;
        let d = match i >> 22 & 3 {
            0 => false,
            1 => true,
            _ => return None,
        };
        let frac = 64 - (i >> 10 & 63);
        if i >> 29 & 3 != 0 || (!sf && frac > 32) {
            return None;
        }
        let (rn, rd) = ((i >> 5 & 31) as usize, i & 31);
        match i >> 16 & 31 {
            op @ (2 | 3) => {
                let x = if rn == 31 { 0 } else { self.h.x[rn] };
                let x = if sf { x } else if op == 3 { x as u32 as u64 } else { x as i32 as i64 as u64 };
                self.vset(rd, [fp::from_int(x, d, op == 3, frac), 0]);
            }
            op @ (0x18 | 0x19) => {
                let r = fp::to_int(self.h.v[rn][0], d, Rm::Z, op == 0x19, if sf { 64 } else { 32 }, frac);
                self.h.x[if rd == 31 { ZW } else { rd as u8 } as usize] = r;
            }
            _ => return None,
        }
        Some(())
    }

    fn fp_scalar(&mut self, i: u32) -> Option<()> {
        let ty = i >> 22 & 3;
        let (rn, rm, rd) = ((i >> 5 & 31) as usize, (i >> 16 & 31) as usize, i & 31);
        let fpcr = self.h.s.fpcr;
        if i >> 29 & 3 != 0 {
            return None;
        }
        if i >> 10 & 63 == 0 {
            return self.fp_int(i, ty);
        }
        if i >> 31 != 0 {
            return None;
        }
        let d = match ty {
            0 => false,
            1 => true,
            3 if i >> 10 & 31 == 16 => {
                // fcvt from half
                let x = fp::f16_to_f64(self.h.v[rn][0] & 0xffff, fpcr);
                match i >> 15 & 63 {
                    4 => self.vset(rd, [fp::f64_to_f32(x, fpcr), 0]),
                    5 => self.vset(rd, [x, 0]),
                    _ => return None,
                }
                return Some(());
            }
            _ => return None,
        };
        let trunc = |x: u64| if d { x } else { x as u32 as u64 };
        let (a, b) = (trunc(self.h.v[rn][0]), trunc(self.h.v[rm][0]));
        if i >> 10 & 31 == 16 {
            let sign = if d { 1 << 63 } else { 1 << 31 };
            let r = match i >> 15 & 63 {
                0 => a,
                1 => a & !sign,
                2 => a ^ sign,
                3 => fp::sqrt(a, d, fpcr),
                4 if d => fp::f64_to_f32(a, fpcr),
                5 if !d => fp::f32_to_f64(a, fpcr),
                7 => fp::f64_to_f16(if d { a } else { fp::f32_to_f64(a, 0) }, fpcr),
                8 => fp::rint(a, d, Rm::N, fpcr),
                9 => fp::rint(a, d, Rm::P, fpcr),
                10 => fp::rint(a, d, Rm::M, fpcr),
                11 => fp::rint(a, d, Rm::Z, fpcr),
                12 => fp::rint(a, d, Rm::A, fpcr),
                14 | 15 => fp::rint(a, d, Rm::of_fpcr(fpcr), fpcr),
                _ => return None,
            };
            self.vset(rd, [r, 0]);
            return Some(());
        }
        if i >> 10 & 15 == 8 {
            if i >> 14 & 3 != 0 || i & 7 != 0 {
                return None;
            }
            let b = if i & 8 != 0 { 0 } else { b };
            self.fcmp(a, b, d);
            return Some(());
        }
        if i >> 10 & 7 == 4 {
            if rn != 0 {
                return None;
            }
            self.vset(rd, [fp::imm8((i >> 13 & 0xff) as u64, d), 0]);
            return Some(());
        }
        match i >> 10 & 3 {
            1 => {
                if cond_packed((i >> 12 & 15) as u8, self.h.nzcv()) {
                    self.fcmp(a, b, d);
                } else {
                    self.h.set_nzcv(((i & 15) as u64) << 28);
                }
            }
            2 => {
                let op = *[F2::Mul, F2::Div, F2::Add, F2::Sub, F2::Max, F2::Min, F2::MaxNm, F2::MinNm, F2::NMul].get((i >> 12 & 15) as usize)?;
                self.vset(rd, [fp::op2(op, a, b, d, fpcr), 0]);
            }
            _ => {
                let r = if cond_packed((i >> 12 & 15) as u8, self.h.nzcv()) { a } else { b };
                self.vset(rd, [r, 0]);
            }
        }
        Some(())
    }

    fn fcmp(&mut self, a: u64, b: u64, d: bool) {
        self.h.fop = f::FCMP;
        self.h.fa = fp::to_f64(a, d).to_bits();
        self.h.fb = fp::to_f64(b, d).to_bits();
        // Any NaN will do, so make it always the same one.
        if fp::is_nan(self.h.fa, true) {
            self.h.fa = 0x7ff8 << 48;
        }
        if fp::is_nan(self.h.fb, true) {
            self.h.fb = 0x7ff8 << 48;
        }
    }

    /// Moves and conversions between general and FP registers.
    fn fp_int(&mut self, i: u32, ty: u32) -> Option<()> {
        let sf = i >> 31 != 0;
        let (rn, rd) = ((i >> 5 & 31) as usize, i & 31);
        let xn = if rn == 31 { 0 } else { self.h.x[rn] };
        let xd = if rd == 31 { ZW } else { rd as u8 } as usize;
        let (rmode, opcode) = (i >> 19 & 3, i >> 16 & 7);
        match (sf, ty, rmode, opcode) {
            (false, 0, 0, 6) => self.h.x[xd] = self.h.v[rn][0] as u32 as u64,
            (false, 0, 0, 7) => self.vset(rd, [xn as u32 as u64, 0]),
            (true, 1, 0, 6) => self.h.x[xd] = self.h.v[rn][0],
            (true, 1, 0, 7) => self.vset(rd, [xn, 0]),
            (true, 2, 1, 6) => self.h.x[xd] = self.h.v[rn][1],
            (true, 2, 1, 7) => self.h.v[rd as usize][1] = xn,
            (false, 1, 3, 6) => {
                let (r, exact) = fp::js_to_int32(self.h.v[rn][0]);
                self.h.x[xd] = r as u64;
                self.h.set_nzcv((exact as u64) << 30);
            }
            (_, 0 | 1, _, 0 | 1 | 4 | 5) => {
                let away = opcode >= 4;
                if away && rmode != 0 {
                    return None;
                }
                let rm = if away { Rm::A } else { [Rm::N, Rm::P, Rm::M, Rm::Z][rmode as usize] };
                self.h.x[xd] = fp::to_int(self.h.v[rn][0], ty == 1, rm, opcode & 1 != 0, if sf { 64 } else { 32 }, 0);
            }
            (_, 0 | 1, 0, 2 | 3) => {
                let x = if sf { xn } else if opcode == 3 { xn as u32 as u64 } else { xn as i32 as i64 as u64 };
                self.vset(rd, [fp::from_int(x, ty == 1, opcode == 3, 0), 0]);
            }
            _ => return None,
        }
        Some(())
    }

    /// Everything Advanced SIMD but loads and stores, scalar forms included.
    fn vector(&mut self, i: u32) -> Option<()> {
        let (q, u, scalar) = (i >> 30 & 1 != 0, i >> 29 & 1 != 0, i >> 28 & 1 != 0);
        let (rn, rm, rd) = ((i >> 5 & 31) as usize, (i >> 16 & 31) as usize, (i & 31) as usize);
        if i >> 31 != 0 || i >> 25 & 7 != 7 {
            return None;
        }
        let sz = i >> 22 & 3;
        if i >> 24 & 1 != 0 {
            if i >> 10 & 1 == 0 {
                return self.indexed(i, scalar, q, u);
            }
            if i >> 23 & 1 != 0 {
                return None;
            }
            if i >> 19 & 15 == 0 {
                if scalar {
                    return None;
                }
                return self.modified_imm(i, q);
            }
            return self.shift_imm(i, scalar, q, u);
        }
        if i >> 21 & 1 != 0 {
            if i >> 10 & 1 != 0 {
                return self.three_same(i >> 11 & 31, scalar, q, u, sz, rn, rm, rd);
            }
            if i >> 11 & 1 == 0 {
                return self.three_diff(i >> 12 & 15, scalar, q, u, sz, rn, rm, rd);
            }
            return match i >> 17 & 15 {
                0 => self.misc(i >> 12 & 31, scalar, q, u, sz, rn, rd),
                8 if scalar => self.scalar_pair(i >> 12 & 31, u, sz, rn, rd),
                8 => self.across(i >> 12 & 31, q, u, sz, rn, rd),
                4 if q && !u && sz == 0 => self.crypto_two(i >> 12 & 31, scalar, rn, rd),
                _ => None,
            };
        }
        if i >> 21 & 7 == 0 && i >> 15 & 1 == 0 && i >> 10 & 1 != 0 {
            return self.copy(i, scalar, q, u);
        }
        if scalar && q && !u && sz == 0 && i >> 15 & 1 == 0 && i >> 10 & 3 == 0 {
            return self.sha_three(i >> 12 & 7, rn, rm, rd);
        }
        if scalar || i >> 21 & 1 != 0 || i >> 15 & 1 != 0 || i >> 10 & 1 != 0 {
            return None;
        }
        let (n, m) = (self.h.v[rn], self.h.v[rm]);
        if u {
            // ext
            let k = (i >> 11 & 15) as usize;
            if sz != 0 || (!q && k > 7) {
                return None;
            }
            let bytes = if q { 16 } else { 8 };
            let mut r = [0; 2];
            for e in 0..bytes {
                let s = e + k;
                put(&mut r, 0, e, if s < bytes { get(&n, 0, s) } else { get(&m, 0, s - bytes) });
            }
            self.h.v[rd] = r;
            return Some(());
        }
        if i >> 11 & 1 == 0 {
            // tbl, tbx
            if sz != 0 {
                return None;
            }
            let regs = (i >> 13 & 3) as usize + 1;
            let mut r = if i >> 12 & 1 != 0 { self.h.v[rd] } else { [0; 2] };
            for e in 0..if q { 16 } else { 8 } {
                let x = get(&m, 0, e) as usize;
                if x < 16 * regs {
                    let b = get(&self.h.v[(rn + x / 16) & 31], 0, x % 16);
                    put(&mut r, 0, e, b);
                }
            }
            if !q {
                r[1] = 0;
            }
            self.h.v[rd] = r;
            return Some(());
        }
        // uzp, trn, zip
        if sz == 3 && !q {
            return None;
        }
        let lanes = (if q { 16 } else { 8 }) >> sz;
        let second = (i >> 14 & 1) as usize;
        let mut r = [0; 2];
        for e in 0..lanes {
            let x = match i >> 12 & 3 {
                1 => {
                    let k = 2 * e + second;
                    if k < lanes { get(&n, sz, k) } else { get(&m, sz, k - lanes) }
                }
                2 => get(if e & 1 == 0 { &n } else { &m }, sz, (e & !1) + second),
                3 => get(if e & 1 == 0 { &n } else { &m }, sz, e / 2 + second * lanes / 2),
                _ => return None,
            };
            put(&mut r, sz, e, x);
        }
        self.h.v[rd] = r;
        Some(())
    }

    fn copy(&mut self, i: u32, scalar: bool, q: bool, op: bool) -> Option<()> {
        let imm5 = i >> 16 & 31;
        let imm4 = i >> 11 & 15;
        let s = imm5.trailing_zeros();
        if s > 3 {
            return None;
        }
        let index = (imm5 >> (s + 1)) as usize;
        let (rn, rd) = ((i >> 5 & 31) as usize, (i & 31) as usize);
        let n = self.h.v[rn];
        let xn = self.h.x[if rn == 31 { ZR as usize } else { rn }];
        let xd = if rd == 31 { ZW as usize } else { rd };
        if op {
            // ins (element)
            if !q || scalar {
                return None;
            }
            put(&mut self.h.v[rd], s, index, get(&n, s, (imm4 >> s) as usize));
            return Some(());
        }
        let dup = |x: u64| {
            let mut r = [0; 2];
            (0..(if q { 16 } else { 8 }) >> s).for_each(|e| put(&mut r, s, e, x));
            r
        };
        match imm4 {
            0 if scalar => self.h.v[rd] = [get(&n, s, index), 0],
            0 if s < 3 || q => self.h.v[rd] = dup(get(&n, s, index)),
            1 if !scalar && (s < 3 || q) => self.h.v[rd] = dup(xn),
            3 if !scalar && q => put(&mut self.h.v[rd], s, index, xn),
            5 if !scalar && s < if q { 3 } else { 2 } => {
                let x = sext(get(&n, s, index), s) as u64;
                self.h.x[xd] = if q { x } else { x as u32 as u64 };
            }
            7 if !scalar && (q == (s == 3)) => self.h.x[xd] = get(&n, s, index),
            _ => return None,
        }
        Some(())
    }

    fn modified_imm(&mut self, i: u32, q: bool) -> Option<()> {
        let (op, cmode, rd) = (i >> 29 & 1 != 0, i >> 12 & 15, (i & 31) as usize);
        if i >> 11 & 1 != 0 || (cmode == 15 && op && !q) {
            return None;
        }
        let imm = expand_imm(i);
        let d = self.h.v[rd];
        let one = |x: u64| if cmode < 12 && cmode & 1 != 0 { if op { x & !imm } else { x | imm } } else if op && cmode < 14 { !imm } else { imm };
        self.h.v[rd] = [one(d[0]), if q { one(d[1]) } else { 0 }];
        Some(())
    }

    /// Apply `f` to every lane pair, zeroing what is above the operation's width.
    fn lanes(&mut self, s: u32, scalar: bool, q: bool, rn: usize, rm: usize, rd: usize, mut f: impl FnMut(&mut Self, u64, u64, u64) -> u64) -> Option<()> {
        if s == 3 && !q && !scalar {
            return None;
        }
        let (n, m, d) = (self.h.v[rn], self.h.v[rm], self.h.v[rd]);
        let mut r = [0; 2];
        for e in 0..if scalar { 1 } else { (if q { 16 } else { 8 }) >> s } {
            let x = f(self, get(&n, s, e), get(&m, s, e), get(&d, s, e));
            put(&mut r, s, e, x);
        }
        self.h.v[rd] = r;
        Some(())
    }

    fn sat(&mut self, x: i128, s: u32, u: bool) -> u64 {
        let (r, q) = sat(x, s, u);
        if q {
            self.h.s.fpsr |= QC;
        }
        r
    }

    fn qdmulh(&mut self, a: u64, b: u64, s: u32, round: bool) -> u64 {
        let p = 2 * sext(a, s) as i128 * sext(b, s) as i128 + if round { 1 << ((8 << s) - 1) } else { 0 };
        self.sat(p >> (8 << s), s, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn three_same(&mut self, op: u32, scalar: bool, q: bool, u: bool, s: u32, rn: usize, rm: usize, rd: usize) -> Option<()> {
        if op >= 0x18 {
            return self.three_same_fp(op, scalar, q, u, s, rn, rm, rd);
        }
        if op == 3 {
            if scalar {
                return None;
            }
            let (n, m, d) = (self.h.v[rn], self.h.v[rm], self.h.v[rd]);
            let g = |k: usize| {
                let (n, m, d) = (n[k], m[k], d[k]);
                match (u, s) {
                    (false, 0) => n & m,
                    (false, 1) => n & !m,
                    (false, 2) => n | m,
                    (false, _) => n | !m,
                    (true, 0) => n ^ m,
                    (true, 1) => (n & d) | (m & !d),
                    (true, 2) => (n & m) | (d & !m),
                    (true, _) => (n & !m) | (d & m),
                }
            };
            self.h.v[rd] = [g(0), if q { g(1) } else { 0 }];
            return Some(());
        }
        if scalar && !matches!((op, s), (1 | 5 | 9 | 11, _) | (6 | 7 | 8 | 10 | 16 | 17, 3) | (22, 1 | 2)) {
            return None;
        }
        if matches!(op, 0x14 | 0x15 | 0x17) {
            // pairwise
            let (n, m) = (self.h.v[rn], self.h.v[rm]);
            let lanes = (if q { 16usize } else { 8 }) >> s;
            if s == 3 && (!q || op != 0x17) || (u && op == 0x17) {
                return None;
            }
            let mut r = [0; 2];
            for e in 0..lanes {
                let (v, k) = if e < lanes / 2 { (&n, 2 * e) } else { (&m, 2 * e - lanes) };
                let (a, b) = (get(v, s, k), get(v, s, k + 1));
                put(&mut r, s, e, match op {
                    0x17 => a.wrapping_add(b),
                    0x14 => if wide(a, s, u) > wide(b, s, u) { a } else { b },
                    _ => if wide(a, s, u) < wide(b, s, u) { a } else { b },
                });
            }
            self.h.v[rd] = r;
            return Some(());
        }
        if matches!(op, 0 | 2 | 4 | 0xc..=0xf | 0x12) && s == 3 || op == 0x13 && (if u { s != 0 } else { s == 3 }) || op == 0x16 && !(1..=2).contains(&s) {
            return None;
        }
        let t = |c: bool| if c { u64::MAX } else { 0 };
        self.lanes(s, scalar, q, rn, rm, rd, |c, a, b, d| {
            let (x, y) = (wide(a, s, u), wide(b, s, u));
            match op {
                0 => ((x + y) >> 1) as u64,
                1 => c.sat(x + y, s, u),
                2 => ((x + y + 1) >> 1) as u64,
                4 => ((x - y) >> 1) as u64,
                5 => c.sat(x - y, s, u),
                6 => t(x > y),
                7 => t(x >= y),
                8 => shift_by(x, b, false, s) as u64 * (((b as i8) as i32) < (8 << s)) as u64,
                9 => c.sat(shift_by(x, b, false, s), s, u),
                10 => shift_by(x, b, true, s) as u64 * (((b as i8) as i32) < (8 << s)) as u64,
                11 => c.sat(shift_by(x, b, true, s), s, u),
                12 => if x > y { a } else { b },
                13 => if x < y { a } else { b },
                14 => (x - y).unsigned_abs() as u64,
                15 => d.wrapping_add((x - y).unsigned_abs() as u64),
                16 => if u { a.wrapping_sub(b) } else { a.wrapping_add(b) },
                17 => t(if u { a == b } else { a & b != 0 }),
                18 => if u { d.wrapping_sub(a.wrapping_mul(b)) } else { d.wrapping_add(a.wrapping_mul(b)) },
                19 => if u { pmul8(a, b) } else { a.wrapping_mul(b) },
                _ => c.qdmulh(a, b, s, u),
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn three_same_fp(&mut self, op: u32, scalar: bool, q: bool, u: bool, sz: u32, rn: usize, rm: usize, rd: usize) -> Option<()> {
        let (d, hi) = (sz & 1 != 0, sz >> 1 != 0);
        let s = 2 + d as u32;
        let fpcr = self.h.s.fpcr;
        let sign = if d { 1u64 << 63 } else { 1 << 31 };
        let pick = |a, b| if hi { b } else { a };
        // Pairwise forms.
        if u && !scalar && (op == 0x18 || op == 0x1e || (op == 0x1a && !hi)) {
            let o = match op {
                0x18 => pick(F2::MaxNm, F2::MinNm),
                0x1e => pick(F2::Max, F2::Min),
                _ => F2::Add,
            };
            if d && !q {
                return None;
            }
            let (n, m) = (self.h.v[rn], self.h.v[rm]);
            let lanes = (if q { 16usize } else { 8 }) >> s;
            let mut r = [0; 2];
            for e in 0..lanes {
                let (v, k) = if e < lanes / 2 { (&n, 2 * e) } else { (&m, 2 * e - lanes) };
                put(&mut r, s, e, fp::op2(o, get(v, s, k), get(v, s, k + 1), d, fpcr));
            }
            self.h.v[rd] = r;
            return Some(());
        }
        let t = |c: bool| if c { u64::MAX } else { 0 };
        let two = |s_: &mut Self, o: F2| s_.lanes(s, scalar, q, rn, rm, rd, |_, a, b, _| fp::op2(o, a, b, d, fpcr));
        match (op, u) {
            (0x18, false) if !scalar => two(self, pick(F2::MaxNm, F2::MinNm)),
            (0x19, false) if !scalar => self.lanes(s, scalar, q, rn, rm, rd, |_, a, b, c| fp::fma(c, if hi { a ^ sign } else { a }, b, d, fpcr)),
            (0x1a, false) if !scalar => two(self, pick(F2::Add, F2::Sub)),
            (0x1a, true) if hi => two(self, F2::Abd),
            (0x1b, false) if !hi => two(self, F2::Mulx),
            (0x1b, true) if !hi && !scalar => two(self, F2::Mul),
            (0x1c, false) if !hi => self.lanes(s, scalar, q, rn, rm, rd, |_, a, b, _| t(fp::cmp(Cmp::Eq, a, b, d))),
            (0x1c, true) => self.lanes(s, scalar, q, rn, rm, rd, |_, a, b, _| t(fp::cmp(if hi { Cmp::Gt } else { Cmp::Ge }, a, b, d))),
            (0x1d, true) => self.lanes(s, scalar, q, rn, rm, rd, |_, a, b, _| t(fp::cmp(if hi { Cmp::Gt } else { Cmp::Ge }, a & !sign, b & !sign, d))),
            (0x1e, false) if !scalar => two(self, pick(F2::Max, F2::Min)),
            (0x1f, false) => two(self, pick(F2::Recps, F2::Rsqrts)),
            (0x1f, true) if !hi && !scalar => two(self, F2::Div),
            _ => None,
        }
    }

    /// AES, and the SHA instructions with two operands.
    fn crypto_two(&mut self, op: u32, scalar: bool, rn: usize, rd: usize) -> Option<()> {
        let (n, d) = (self.h.v[rn], self.h.v[rd]);
        self.h.v[rd] = match (scalar, op) {
            (false, 4) => crypto::aese(d, n),
            (false, 5) => crypto::aesd(d, n),
            (false, 6) => crypto::aesmc(n),
            (false, 7) => crypto::aesimc(n),
            (true, 0) => crypto::sha1h(n),
            (true, 1) => crypto::sha1su1(d, n),
            (true, 2) => crypto::sha256su0(d, n),
            _ => return None,
        };
        Some(())
    }

    /// The SHA instructions with three operands and PMULL of 64 bits, for compiled code: `i` is known to be one.
    pub(crate) fn sha_or_pmull(&mut self, i: u32) {
        let (rn, rm, rd) = ((i >> 5 & 31) as usize, (i >> 16 & 31) as usize, (i & 31) as usize);
        if i >> 28 == 5 {
            self.sha_three(i >> 12 & 7, rn, rm, rd);
        } else {
            let h = (i >> 30 & 1) as usize;
            self.h.v[rd] = crypto::pmull(self.h.v[rn][h], self.h.v[rm][h]);
        }
    }

    fn sha_three(&mut self, op: u32, rn: usize, rm: usize, rd: usize) -> Option<()> {
        let (n, m, d) = (self.h.v[rn], self.h.v[rm], self.h.v[rd]);
        self.h.v[rd] = match op {
            0..=2 => crypto::sha1_rounds(op, d, n, m),
            3 => crypto::sha1su0(d, n, m),
            4 => crypto::sha256_rounds(d, n, m).0,
            5 => crypto::sha256_rounds(n, d, m).1,
            6 => crypto::sha256su1(d, n, m),
            _ => return None,
        };
        Some(())
    }

    /// Lengthening, widening and narrowing operations.
    #[allow(clippy::too_many_arguments)]
    fn three_diff(&mut self, op: u32, scalar: bool, q: bool, u: bool, s: u32, rn: usize, rm: usize, rd: usize) -> Option<()> {
        if scalar && (u || !matches!(op, 9 | 11 | 13) || s == 0 || s == 3) {
            return None;
        }
        if op == 14 && s == 3 && !u {
            let h = q as usize;
            self.h.v[rd] = crypto::pmull(self.h.v[rn][h], self.h.v[rm][h]);
            return Some(());
        }
        if op == 15 || (op == 14 && (u || s != 0)) || (op != 14 && s == 3) || (matches!(op, 9 | 11 | 13) && (u || s == 0)) {
            return None;
        }
        let (n, m, d) = (self.h.v[rn], self.h.v[rm], self.h.v[rd]);
        self.long(op, scalar, q, u, s, n, |e| get(&m, s, e), m, d, rd)
    }

    #[allow(clippy::too_many_arguments)]
    fn long(&mut self, op: u32, scalar: bool, q: bool, u: bool, s: u32, n: V, m: impl Fn(usize) -> u64, mv: V, d: V, rd: usize) -> Option<()> {
        let lanes = if scalar { 1 } else { 8usize >> s };
        let hi = if q && !scalar { lanes } else { 0 };
        let w = s + 1;
        let mut r = [0; 2];
        for e in 0..lanes {
            if op == 4 || op == 6 {
                // narrowing: high halves of sums and differences
                let (a, b) = (get(&n, w, e), get(&mv, w, e));
                let v = if op == 4 { a.wrapping_add(b) } else { a.wrapping_sub(b) };
                let v = v.wrapping_add(if u { 1 << ((8 << s) - 1) } else { 0 });
                put(&mut r, s, e, v >> (8 << s));
                continue;
            }
            let (a, b, c) = (wide(get(&n, s, hi + e), s, u), wide(m(hi + e), s, u), get(&d, w, e));
            let aw = wide(get(&n, w, e), w, u);
            let v = match op {
                0 => (a + b) as u64,
                1 => (aw + b) as u64,
                2 => (a - b) as u64,
                3 => (aw - b) as u64,
                5 => c.wrapping_add((a - b).unsigned_abs() as u64),
                7 => (a - b).unsigned_abs() as u64,
                8 => c.wrapping_add((a * b) as u64),
                10 => c.wrapping_sub((a * b) as u64),
                12 => (a * b) as u64,
                9 | 11 | 13 => {
                    let p = self.sat(2 * a * b, w, false);
                    match op {
                        9 => self.sat(sext(c, w) as i128 + sext(p, w) as i128, w, false),
                        11 => self.sat(sext(c, w) as i128 - sext(p, w) as i128, w, false),
                        _ => p,
                    }
                }
                _ => pmul8(a as u64 & 0xff, b as u64 & 0xff),
            };
            put(&mut r, w, e, v);
        }
        self.h.v[rd] = if op == 4 || op == 6 { if q { [d[0], r[0]] } else { [r[0], 0] } } else { r };
        Some(())
    }

    fn indexed(&mut self, i: u32, scalar: bool, q: bool, u: bool) -> Option<()> {
        let (sz, l, m, h) = (i >> 22 & 3, i >> 21 & 1, i >> 20 & 1, i >> 11 & 1);
        let op = i >> 12 & 15;
        let (rn, rd) = ((i >> 5 & 31) as usize, (i & 31) as usize);
        let fpcr = self.h.s.fpcr;
        if matches!(op, 1 | 5 | 9) {
            // floating point
            if sz < 2 || (u && op != 9) {
                return None;
            }
            let d = sz == 3;
            let index = if d { if l != 0 { return None } else { h } } else { h << 1 | l };
            let rm = (m << 4 | i >> 16 & 15) as usize;
            let b = get(&self.h.v[rm], sz, index as usize);
            let sign = if d { 1u64 << 63 } else { 1 << 31 };
            return self.lanes(sz, scalar, q, rn, rn, rd, |_, a, _, c| match op {
                1 => fp::fma(c, a, b, d, fpcr),
                5 => fp::fma(c, a ^ sign, b, d, fpcr),
                _ => fp::op2(if u { F2::Mulx } else { F2::Mul }, a, b, d, fpcr),
            });
        }
        let (index, rm) = match sz {
            1 => (h << 2 | l << 1 | m, i >> 16 & 15),
            2 => (h << 1 | l, m << 4 | i >> 16 & 15),
            _ => return None,
        };
        let mv = self.h.v[rm as usize];
        let b = get(&mv, sz, index as usize);
        if scalar && (u || !matches!(op, 3 | 7 | 11 | 12 | 13)) {
            return None;
        }
        let long = match (op, u) {
            (2, _) => 8,
            (6, _) => 10,
            (10, _) => 12,
            (3, false) => 9,
            (7, false) => 11,
            (11, false) => 13,
            _ => 0,
        };
        if long != 0 {
            let (n, d) = (self.h.v[rn], self.h.v[rd]);
            return self.long(long, scalar, q, u, sz, n, |_| b, mv, d, rd);
        }
        match (op, u) {
            (0, true) => self.lanes(sz, scalar, q, rn, rn, rd, |_, a, _, d| d.wrapping_add(a.wrapping_mul(b))),
            (4, true) => self.lanes(sz, scalar, q, rn, rn, rd, |_, a, _, d| d.wrapping_sub(a.wrapping_mul(b))),
            (8, false) => self.lanes(sz, scalar, q, rn, rn, rd, |_, a, _, _| a.wrapping_mul(b)),
            (12 | 13, false) => self.lanes(sz, scalar, q, rn, rn, rd, |c, a, _, _| c.qdmulh(a, b, sz, op == 13)),
            _ => None,
        }
    }

    fn shift_imm(&mut self, i: u32, scalar: bool, q: bool, u: bool) -> Option<()> {
        let immhb = i >> 16 & 0x7f;
        let s = 31 - (immhb >> 3).leading_zeros();
        let bits = 8u32 << s;
        let (right, left) = (2 * bits - immhb, immhb - bits);
        let op = i >> 11 & 31;
        let (rn, rd) = ((i >> 5 & 31) as usize, (i & 31) as usize);
        let m = if s == 3 { u64::MAX } else { (1 << bits) - 1 };
        if scalar && s != 3 && matches!(op, 0 | 2 | 4 | 6 | 8 | 10 | 16 | 17 | 20) {
            return None;
        }
        match op {
            0 | 2 | 4 | 6 => self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, d| {
                let x = wide(a, s, u) + if op & 4 != 0 { 1 << (right - 1) } else { 0 };
                let r = (x >> right) as u64;
                if op & 2 != 0 { d.wrapping_add(r) } else { r }
            }),
            8 if u => self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, d| {
                let k = if right == 64 { 0 } else { m >> right };
                d & !k | if right == 64 { 0 } else { a >> right }
            }),
            10 => self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, d| if u { d & !(m << left) | a << left } else { a << left }),
            12 if u => self.lanes(s, scalar, q, rn, rn, rd, |c, a, _, _| c.sat((sext(a, s) as i128) << left, s, true)),
            14 => self.lanes(s, scalar, q, rn, rn, rd, |c, a, _, _| c.sat(wide(a, s, u) << left, s, u)),
            16..=19 => {
                // narrowing
                if s == 3 {
                    return None;
                }
                if scalar && op < 18 && !u {
                    return None;
                }
                let n = self.h.v[rn];
                let mut r = [0; 2];
                for e in 0..if scalar { 1 } else { 8 >> s } {
                    let a = get(&n, s + 1, e);
                    // sqshrun and sqrshrun take signed input to unsigned output
                    let x = (wide(a, s + 1, u && op >= 18) + if op & 1 != 0 { 1 << (right - 1) } else { 0 }) >> right;
                    let x = if op < 18 && !u { x as u64 } else { self.sat(x, s, u) };
                    put(&mut r, s, e, x);
                }
                self.h.v[rd] = if q && !scalar { [self.h.v[rd][0], r[0]] } else { r };
                Some(())
            }
            20 => {
                if s == 3 || scalar {
                    return None;
                }
                let n = self.h.v[rn];
                let mut r = [0; 2];
                let lanes = 8 >> s;
                for e in 0..lanes {
                    put(&mut r, s + 1, e, (wide(get(&n, s, e + if q { lanes } else { 0 }), s, u) as u64) << left);
                }
                self.h.v[rd] = r;
                Some(())
            }
            28 | 31 => {
                if s < 2 {
                    return None;
                }
                let d = s == 3;
                self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, _| {
                    if op == 28 { fp::from_int(wide(a, s, u) as u64, d, u, right) } else { fp::to_int(a, d, Rm::Z, u, bits, right) }
                })
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn misc(&mut self, op: u32, scalar: bool, q: bool, u: bool, s: u32, rn: usize, rd: usize) -> Option<()> {
        let t = |c: bool| if c { u64::MAX } else { 0 };
        let n = self.h.v[rn];
        let d0 = self.h.v[rd];
        if scalar && !matches!((op, s), (3 | 7 | 20, _) | (8 | 9 | 10 | 11, 3) | (0xc..=0xe | 0x16 | 0x1a..=0x1d | 0x1f, _)) && !(op == 18 && u) {
            return None;
        }
        match (op, u) {
            (0, _) | (1, false) => {
                // rev64, rev32, rev16: reverse the lanes within containers
                let c = match (op, u) {
                    (0, false) => 3,
                    (0, true) => 2,
                    _ => 1,
                };
                if s >= c {
                    return None;
                }
                let k = (1usize << (c - s)) - 1;
                let mut r = [0; 2];
                (0..(if q { 16 } else { 8 }) >> s).for_each(|e| put(&mut r, s, e, get(&n, s, e ^ k)));
                self.h.v[rd] = r;
                Some(())
            }
            (2 | 6, _) => {
                if s == 3 {
                    return None;
                }
                let mut r = [0; 2];
                for e in 0..(if q { 8 } else { 4 }) >> s {
                    let x = (wide(get(&n, s, 2 * e), s, u) + wide(get(&n, s, 2 * e + 1), s, u)) as u64;
                    put(&mut r, s + 1, e, if op == 6 { x.wrapping_add(get(&d0, s + 1, e)) } else { x });
                }
                self.h.v[rd] = r;
                Some(())
            }
            (3, _) => self.lanes(s, scalar, q, rn, rn, rd, |c, a, _, d| c.sat(wide(d, s, u) + wide(a, s, !u), s, u)),
            (4, _) if s < 3 => self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, _| {
                let up = 64 - (8 << s);
                let x = if u { a } else { a ^ (sext(a, s) >> 1) as u64 };
                // cls counts below the sign bit
                (if u { ((x << up) | ((1u64 << up) - 1) & if up == 0 { 0 } else { u64::MAX }).leading_zeros() } else { ((x << up << 1) | 1u64 << up).leading_zeros() }) as u64
            }),
            (5, false) if s == 0 => self.lanes(0, scalar, q, rn, rn, rd, |_, a, _, _| a.count_ones() as u64),
            (5, true) if s == 0 => self.lanes(0, scalar, q, rn, rn, rd, |_, a, _, _| !a),
            (5, true) if s == 1 => self.lanes(0, scalar, q, rn, rn, rd, |_, a, _, _| (a as u8).reverse_bits() as u64),
            (7, _) => self.lanes(s, scalar, q, rn, rn, rd, |c, a, _, _| {
                let x = sext(a, s) as i128;
                c.sat(if u { -x } else { x.abs() }, s, false)
            }),
            (8, _) => self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, _| t(if u { sext(a, s) >= 0 } else { sext(a, s) > 0 })),
            (9, _) => self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, _| t(if u { sext(a, s) <= 0 } else { a == 0 })),
            (10, false) => self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, _| t(sext(a, s) < 0)),
            (11, _) => self.lanes(s, scalar, q, rn, rn, rd, |_, a, _, _| if u { a.wrapping_neg() } else { sext(a, s).wrapping_abs() as u64 }),
            (18 | 20, _) => {
                // xtn, sqxtun, sqxtn, uqxtn
                if s == 3 {
                    return None;
                }
                let mut r = [0; 2];
                for e in 0..if scalar { 1 } else { 8 >> s } {
                    let a = get(&n, s + 1, e);
                    let x = match (op, u) {
                        (18, false) => a,
                        (18, true) => self.sat(wide(a, s + 1, false), s, true),
                        _ => self.sat(wide(a, s + 1, u), s, u),
                    };
                    put(&mut r, s, e, x);
                }
                self.h.v[rd] = if q && !scalar { [d0[0], r[0]] } else { r };
                Some(())
            }
            (19, true) if s < 3 => {
                let mut r = [0; 2];
                let lanes = 8 >> s;
                (0..lanes).for_each(|e| put(&mut r, s + 1, e, get(&n, s, e + if q { lanes } else { 0 }) << (8 << s)));
                self.h.v[rd] = r;
                Some(())
            }
            _ => self.misc_fp(op, scalar, q, u, s, rn, rd),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn misc_fp(&mut self, op: u32, scalar: bool, q: bool, u: bool, sz: u32, rn: usize, rd: usize) -> Option<()> {
        let (d, hi) = (sz & 1 != 0, sz >> 1 != 0);
        let s = 2 + d as u32;
        let fpcr = self.h.s.fpcr;
        let t = |c: bool| if c { u64::MAX } else { 0 };
        let sign = if d { 1u64 << 63 } else { 1 << 31 };
        let (n, d0) = (self.h.v[rn], self.h.v[rd]);
        let one = |c: &mut Self, g: &dyn Fn(u64) -> u64| c.lanes(s, scalar, q, rn, rn, rd, |_, a, _, _| g(a));
        let bits = if d { 64 } else { 32 };
        match (op, hi, u) {
            (0xc, true, _) => one(self, &|a| t(fp::cmp(if u { Cmp::Ge } else { Cmp::Gt }, a, 0, d))),
            (0xd, true, false) => one(self, &|a| t(fp::cmp(Cmp::Eq, a, 0, d))),
            (0xd, true, true) => one(self, &|a| t(fp::cmp(Cmp::Ge, 0, a, d))),
            (0xe, true, false) => one(self, &|a| t(fp::cmp(Cmp::Gt, 0, a, d))),
            (0xf, true, _) if !scalar => one(self, &|a| if u { a ^ sign } else { a & !sign }),
            (0x16, false, _) => {
                // fcvtn, fcvtxn
                if scalar && !u || u && !d {
                    return None;
                }
                let mut r = [0; 2];
                if d {
                    for e in 0..if scalar { 1 } else { 2 } {
                        put(&mut r, 2, e, if u { fp::f64_to_f32_odd(n[e], fpcr) } else { fp::f64_to_f32(n[e], fpcr) });
                    }
                } else {
                    (0..4).for_each(|e| put(&mut r, 1, e, fp::f64_to_f16(fp::f32_to_f64(get(&n, 2, e), 0), fpcr)));
                }
                self.h.v[rd] = if q && !scalar { [d0[0], r[0]] } else { r };
                Some(())
            }
            (0x17, false, false) if !scalar => {
                let mut r = [0; 2];
                let k = if q { 1 } else { 0 };
                if d {
                    (0..2).for_each(|e| r[e] = fp::f32_to_f64(get(&n, 2, e + 2 * k), fpcr));
                } else {
                    (0..4).for_each(|e| put(&mut r, 2, e, fp::f64_to_f32(fp::f16_to_f64(get(&n, 1, e + 4 * k), fpcr), fpcr)));
                }
                self.h.v[rd] = r;
                Some(())
            }
            (0x18 | 0x19, _, _) if !scalar => {
                let rm = match (op, hi, u) {
                    (0x18, false, false) => Rm::N,
                    (0x18, true, false) => Rm::P,
                    (0x18, false, true) => Rm::A,
                    (0x19, false, false) => Rm::M,
                    (0x19, true, false) => Rm::Z,
                    (0x19, _, true) => Rm::of_fpcr(fpcr),
                    _ => return None,
                };
                one(self, &|a| fp::rint(a, d, rm, fpcr))
            }
            (0x1a, _, _) => one(self, &|a| fp::to_int(a, d, if hi { Rm::P } else { Rm::N }, u, bits, 0)),
            (0x1b, _, _) => one(self, &|a| fp::to_int(a, d, if hi { Rm::Z } else { Rm::M }, u, bits, 0)),
            (0x1c, false, _) => one(self, &|a| fp::to_int(a, d, Rm::A, u, bits, 0)),
            (0x1c, true, _) if !d && !scalar => one(self, &|a| if u { fp::ursqrte(a as u32) } else { fp::urecpe(a as u32) } as u64),
            (0x1d, false, _) => one(self, &|a| fp::from_int(wide(a, s, u) as u64, d, u, 0)),
            (0x1d, true, _) => one(self, &|a| if u { fp::rsqrte(a, d, fpcr) } else { fp::recpe(a, d, fpcr) }),
            (0x1f, true, true) if !scalar => one(self, &|a| fp::sqrt(a, d, fpcr)),
            (0x1f, true, false) if scalar => one(self, &|a| fp::recpx(a, d, fpcr)),
            _ => None,
        }
    }

    fn across(&mut self, op: u32, q: bool, u: bool, s: u32, rn: usize, rd: usize) -> Option<()> {
        let n = self.h.v[rn];
        let fpcr = self.h.s.fpcr;
        if op == 0xc || op == 0xf {
            if !u || !q || s & 1 != 0 {
                return None;
            }
            let o = match (op, s >> 1) {
                (0xc, 0) => F2::MaxNm,
                (0xc, _) => F2::MinNm,
                (_, 0) => F2::Max,
                _ => F2::Min,
            };
            let g = |a, b| fp::op2(o, a, b, false, fpcr);
            self.h.v[rd] = [g(g(get(&n, 2, 0), get(&n, 2, 1)), g(get(&n, 2, 2), get(&n, 2, 3))), 0];
            return Some(());
        }
        if s == 3 || (s == 2 && !q) {
            return None;
        }
        let it = (0..(if q { 16 } else { 8 }) >> s).map(|e| get(&n, s, e));
        let r = match (op, u) {
            (3, _) => zext(it.map(|x| wide(x, s, u)).sum::<i128>() as u64, s + 1),
            (0xa, _) => it.max_by_key(|x| wide(*x, s, u))?,
            (0x1a, _) => it.min_by_key(|x| wide(*x, s, u))?,
            (0x1b, false) => zext(it.fold(0, u64::wrapping_add), s),
            _ => return None,
        };
        self.h.v[rd] = [r, 0];
        Some(())
    }

    fn scalar_pair(&mut self, op: u32, u: bool, s: u32, rn: usize, rd: usize) -> Option<()> {
        let n = self.h.v[rn];
        if op == 0x1b && !u && s == 3 {
            self.h.v[rd] = [n[0].wrapping_add(n[1]), 0];
            return Some(());
        }
        if !u {
            return None;
        }
        let (d, hi) = (s & 1 != 0, s >> 1 != 0);
        let o = match (op, hi) {
            (0xc, false) => F2::MaxNm,
            (0xc, true) => F2::MinNm,
            (0xd, false) => F2::Add,
            (0xf, false) => F2::Max,
            (0xf, true) => F2::Min,
            _ => return None,
        };
        let e = 2 + d as u32;
        self.h.v[rd] = [fp::op2(o, get(&n, e, 0), get(&n, e, 1), d, self.h.s.fpcr), 0];
        Some(())
    }
}
