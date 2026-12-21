//! RV64 F and D extensions. Arithmetic is delegated to `rustc_apfloat` (exact
//! IEEE flags, all five RISC-V rounding modes); everything RISC-V treats
//! differently from IEEE (NaN canonicalisation, NaN-boxing, fmin/fmax, fclass,
//! int conversions of NaN, sqrt) is handled here.

use crate::bus::Bus;
use crate::cpu::{Cpu, Exception};
use rustc_apfloat::ieee::{Double, Single};
use rustc_apfloat::{Float, FloatConvert, Round, Status, StatusAnd};
use std::cmp::Ordering;

// fflags
const NV: u8 = 0x10;
const DZ: u8 = 0x08;
const OF: u8 = 0x04;
const UF: u8 = 0x02;
const NX: u8 = 0x01;

pub const FS_MASK: u64 = 3 << 13;
pub const FS_DIRTY: u64 = 3 << 13;

const BOX: u64 = 0xffff_ffff_0000_0000;

fn flags(s: Status) -> u8 {
    let mut f = 0;
    for (st, fl) in [
        (Status::INVALID_OP, NV),
        (Status::DIV_BY_ZERO, DZ),
        (Status::OVERFLOW, OF),
        (Status::UNDERFLOW, UF),
        (Status::INEXACT, NX),
    ] {
        if s.contains(st) {
            f |= fl;
        }
    }
    f
}

fn decode_rm(rm: u64) -> Option<Round> {
    Some(match rm {
        0 => Round::NearestTiesToEven,
        1 => Round::TowardZero,
        2 => Round::TowardNegative,
        3 => Round::TowardPositive,
        4 => Round::NearestTiesToAway,
        _ => return None,
    })
}

/// Result of an operation: register bits (not yet NaN-boxed) and fflags.
type Out = (u64, u8);

/// Canonicalise NaNs; RISC-V never propagates payloads.
fn fin<F: Float>(r: StatusAnd<F>) -> Out {
    let v = if r.value.is_nan() { F::NAN } else { r.value };
    (v.to_bits() as u64, flags(r.status))
}

fn arith<F: Float>(f5: u32, a: u64, b: u64, rm: Round) -> Out {
    let (x, y) = (F::from_bits(a as u128), F::from_bits(b as u128));
    fin(match f5 {
        0x00 => x.add_r(y, rm),
        0x01 => x.sub_r(y, rm),
        0x02 => x.mul_r(y, rm),
        _ => x.div_r(y, rm),
    })
}

/// Veltkamp split and Dekker's exact product: `p + e == a * b` when nothing over- or underflows.
#[inline(always)]
fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    let split = |x: f64| {
        let c = 134217729.0 * x;
        let hi = c - (c - x);
        (hi, x - hi)
    };
    let ((ah, al), (bh, bl)) = (split(a), split(b));
    (p, ((ah * bh - p) + ah * bl + al * bh) + al * bl)
}

/// Double add, sub, mul and div in round-to-nearest-even on the host's own FPU, for the plain
/// cases: finite operands of moderate size and a finite result. The only flag that can be
/// raised there is inexact, which an exact error term tells. Everything else is `None`, and
/// the caller falls back to `arith`.
#[inline(always)]
fn arith_fast(f5: u32, a: u64, b: u64) -> Option<Out> {
    let (x, y) = (f64::from_bits(a), f64::from_bits(b));
    let (ax, ay) = (x.abs(), y.abs());
    const BIG: f64 = 1.0e300;
    if !(ax < BIG && ay < BIG) {
        return None; // infinities, NaNs and huge values
    }
    let (r, inexact) = match f5 {
        0x00 | 0x01 => {
            let y = if f5 == 0x01 { -y } else { y };
            let s = x + y;
            if !(s.abs() < BIG) {
                return None;
            }
            let bb = s - x;
            (s, (x - (s - bb)) + (y - bb) != 0.0)
        }
        _ => {
            // Dekker's product needs both operands, the product and the error term to stay normal.
            const LO: f64 = 1.0e-100;
            if ax < LO || ay < LO || ax > 1.0e100 || ay > 1.0e100 {
                return None;
            }
            if f5 == 0x02 {
                let (p, e) = two_prod(x, y);
                (p, e != 0.0)
            } else {
                let q = x / y;
                let (p, e) = two_prod(q, y);
                (q, (x - p) - e != 0.0)
            }
        }
    };
    Some((r.to_bits(), inexact as u8))
}

fn fma<F: Float>(a: u64, b: u64, c: u64, neg_prod: bool, neg_add: bool, rm: Round) -> Out {
    let (mut x, y, mut z) = (F::from_bits(a as u128), F::from_bits(b as u128), F::from_bits(c as u128));
    if neg_prod {
        x = -x;
    }
    if neg_add {
        z = -z;
    }
    // inf*0 is invalid even when the addend is a quiet NaN.
    if (x.is_infinite() && y.is_zero()) || (x.is_zero() && y.is_infinite()) {
        return (F::NAN.to_bits() as u64, NV);
    }
    fin(x.mul_add_r(y, z, rm))
}

fn minmax<F: Float>(a: u64, b: u64, max: bool) -> Out {
    let (x, y) = (F::from_bits(a as u128), F::from_bits(b as u128));
    let nv = if x.is_signaling() || y.is_signaling() { NV } else { 0 };
    let bits = |v: F| v.to_bits() as u64;
    let r = match (x.is_nan(), y.is_nan()) {
        (true, true) => F::NAN,
        (true, false) => y,
        (false, true) => x,
        _ if x.is_zero() && y.is_zero() => {
            // -0 < +0 for min/max purposes
            if x.is_negative() != max { x } else { y }
        }
        _ => match x.partial_cmp(&y) {
            Some(Ordering::Less) => if max { y } else { x },
            _ => if max { x } else { y },
        },
    };
    (bits(r), nv)
}

/// 0: feq (quiet), 1: flt, 2: fle (both signalling).
fn compare<F: Float>(kind: u32, a: u64, b: u64) -> Out {
    let (x, y) = (F::from_bits(a as u128), F::from_bits(b as u128));
    if x.is_nan() || y.is_nan() {
        let nv = if kind == 0 { x.is_signaling() || y.is_signaling() } else { true };
        return (0, if nv { NV } else { 0 });
    }
    let o = x.partial_cmp(&y);
    let r = match kind {
        0 => o == Some(Ordering::Equal),
        1 => o == Some(Ordering::Less),
        _ => matches!(o, Some(Ordering::Less | Ordering::Equal)),
    };
    (r as u64, 0)
}

fn fp_to_int<F: Float>(a: u64, rm: Round, signed: bool, width: usize) -> Out {
    let x = F::from_bits(a as u128);
    let ext = |v: u64| if width == 32 { v as u32 as i32 as i64 as u64 } else { v };
    if x.is_nan() {
        // NaN converts to the largest value.
        let max = if signed { (1u64 << (width - 1)) - 1 } else if width == 32 { u32::MAX as u64 } else { u64::MAX };
        return (ext(max), NV);
    }
    let mut exact = true;
    let (v, st) = if signed {
        let r = x.to_i128_r(width, rm, &mut exact);
        (r.value as i64 as u64, r.status)
    } else {
        let r = x.to_u128_r(width, rm, &mut exact);
        (r.value as u64, r.status)
    };
    let fl = if st.contains(Status::INVALID_OP) { NV } else { flags(st) & NX };
    (ext(v), fl)
}

fn int_to_fp<F: Float>(v: u64, rm: Round, signed: bool, width: usize) -> Out {
    let r = match (signed, width) {
        (true, 32) => F::from_i128_r(v as u32 as i32 as i128, rm),
        (true, _) => F::from_i128_r(v as i64 as i128, rm),
        (false, 32) => F::from_u128_r(v as u32 as u128, rm),
        (false, _) => F::from_u128_r(v as u128, rm),
    };
    (r.value.to_bits() as u64, flags(r.status) & NX)
}

fn isqrt(n: u128) -> u128 {
    if n == 0 {
        return 0;
    }
    let mut x = 1u128 << ((128 - n.leading_zeros() + 1) / 2);
    loop {
        let y = (x + n / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// Correctly rounded square root on raw bits (apfloat has none).
fn sqrt(bits: u64, fb: u32, eb: u32, rm: Round) -> Out {
    let sign = (bits >> (fb + eb)) & 1;
    let all = (1u64 << eb) - 1;
    let exp = (bits >> fb) & all;
    let frac = bits & ((1u64 << fb) - 1);
    let canon = (all << fb) | (1 << (fb - 1));
    if exp == all {
        return if frac != 0 {
            (canon, if frac >> (fb - 1) == 0 { NV } else { 0 })
        } else if sign == 1 {
            (canon, NV)
        } else {
            (bits, 0)
        };
    }
    if exp == 0 && frac == 0 {
        return (bits, 0); // +-0
    }
    if sign == 1 {
        return (canon, NV);
    }
    let bias = (1i32 << (eb - 1)) - 1;
    let p = fb + 1;
    // value = m * 2^e
    let (mut m, mut e) = if exp == 0 {
        (frac as u128, 1 - bias - fb as i32)
    } else {
        ((frac | 1 << fb) as u128, exp as i32 - bias - fb as i32)
    };
    let lz = p - (128 - m.leading_zeros()); // normalise subnormals to p bits
    m <<= lz;
    e -= lz as i32;
    if e & 1 != 0 {
        m <<= 1;
        e -= 1;
    }
    let n = m << 64;
    let e_root = (e - 64) / 2;
    let root = isqrt(n);
    let exact = root * root == n;
    let drop = (128 - root.leading_zeros()) - p;
    let mut q = root >> drop;
    let rem = root & ((1u128 << drop) - 1);
    let half = 1u128 << (drop - 1);
    let inexact = rem != 0 || !exact;
    let up = match rm {
        Round::NearestTiesToEven => rem > half || (rem == half && (!exact || q & 1 == 1)),
        Round::NearestTiesToAway => rem >= half,
        Round::TowardPositive => inexact,
        Round::TowardNegative | Round::TowardZero => false,
    };
    let mut exp_lead = e_root + drop as i32 + p as i32 - 1;
    if up {
        q += 1;
        if q == 1u128 << p {
            q >>= 1;
            exp_lead += 1;
        }
    }
    let biased = (exp_lead + bias) as u64;
    ((biased << fb) | (q as u64 & ((1u64 << fb) - 1)), if inexact { NX } else { 0 })
}

fn classify(bits: u64, fb: u32, eb: u32) -> u64 {
    let sign = (bits >> (fb + eb)) & 1;
    let all = (1u64 << eb) - 1;
    let exp = (bits >> fb) & all;
    let frac = bits & ((1u64 << fb) - 1);
    let c = if exp == all {
        if frac == 0 { if sign == 1 { 0 } else { 7 } } else if frac >> (fb - 1) == 0 { 8 } else { 9 }
    } else if exp == 0 {
        if frac == 0 { if sign == 1 { 3 } else { 4 } } else if sign == 1 { 2 } else { 5 }
    } else if sign == 1 {
        1
    } else {
        6
    };
    1 << c
}

impl<B: Bus> Cpu<B> {
    /// Operand read: singles must be properly NaN-boxed or they read as canonical NaN.
    fn fread(&self, r: usize, fmt: u32) -> u64 {
        let v = self.fregs[r];
        if fmt == 0 {
            if v >> 32 == 0xffff_ffff { v & 0xffff_ffff } else { 0x7fc0_0000 }
        } else {
            v
        }
    }

    fn mark_fs_dirty(&mut self) {
        self.csr.mstatus |= FS_DIRTY;
    }

    /// Write a result, accumulate flags, mark FS dirty.
    fn fput(&mut self, rd: usize, fmt: u32, (bits, fl): Out) {
        self.fregs[rd] = if fmt == 0 { BOX | bits } else { bits };
        self.csr.fcsr |= fl as u64;
        self.mark_fs_dirty();
    }

    fn iput(&mut self, rd: usize, (bits, fl): Out) {
        if rd != 0 {
            self.regs[rd] = bits;
        }
        self.csr.fcsr |= fl as u64;
        if fl != 0 {
            self.mark_fs_dirty();
        }
    }

    fn rounding(&self, f3: u32, illegal: Exception) -> Result<Round, Exception> {
        let rm = if f3 == 7 { (self.csr.fcsr >> 5) & 7 } else { f3 as u64 };
        decode_rm(rm).ok_or(illegal)
    }

    pub(crate) fn exec_fp(&mut self, inst: u32, raw: u32) -> Result<(), Exception> {
        let illegal = Exception::illegal(raw);
        if self.csr.mstatus & FS_MASK == 0 {
            return Err(illegal);
        }
        let rd = ((inst >> 7) & 31) as usize;
        let f3 = (inst >> 12) & 7;
        let rs1 = ((inst >> 15) & 31) as usize;
        let rs2 = ((inst >> 20) & 31) as usize;
        let f7 = inst >> 25;
        let fmt = f7 & 3;
        let a = self.regs[rs1];

        match inst & 0x7f {
            0x07 => {
                let addr = a.wrapping_add(((inst as i32) >> 20) as i64 as u64);
                let v = match f3 {
                    2 => BOX | self.mem_read(addr, 4)?,
                    3 => self.mem_read(addr, 8)?,
                    _ => return Err(illegal),
                };
                self.fregs[rd] = v;
                self.mark_fs_dirty();
            }
            0x27 => {
                let imm = ((((inst as i32) >> 25) << 5) | ((inst >> 7) & 31) as i32) as i64 as u64;
                let addr = a.wrapping_add(imm);
                match f3 {
                    2 => self.mem_write(addr, 4, self.fregs[rs2] & 0xffff_ffff)?,
                    3 => self.mem_write(addr, 8, self.fregs[rs2])?,
                    _ => return Err(illegal),
                }
            }
            op @ (0x43 | 0x47 | 0x4b | 0x4f) => {
                if fmt > 1 {
                    return Err(illegal);
                }
                let rm = self.rounding(f3, illegal)?;
                let rs3 = (inst >> 27) as usize;
                let (x, y, z) = (self.fread(rs1, fmt), self.fread(rs2, fmt), self.fread(rs3, fmt));
                let (np, na) = match op {
                    0x43 => (false, false),
                    0x47 => (false, true),
                    0x4b => (true, false),
                    _ => (true, true),
                };
                let out = if fmt == 0 { fma::<Single>(x, y, z, np, na, rm) } else { fma::<Double>(x, y, z, np, na, rm) };
                self.fput(rd, fmt, out);
            }
            0x53 => self.exec_op_fp(inst, illegal, rd, rs1, rs2, f3, fmt, a)?,
            _ => return Err(illegal),
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_op_fp(&mut self, inst: u32, illegal: Exception, rd: usize, rs1: usize, rs2: usize, f3: u32, fmt: u32, a: u64) -> Result<(), Exception> {
        let f5 = inst >> 27;
        let (fb, eb) = if fmt == 0 { (23, 8) } else { (52, 11) };
        if fmt > 1 {
            return Err(illegal);
        }
        match f5 {
            0x00..=0x03 => {
                let rm = self.rounding(f3, illegal)?;
                let (x, y) = (self.fread(rs1, fmt), self.fread(rs2, fmt));
                let out = if fmt == 0 {
                    arith::<Single>(f5, x, y, rm)
                } else if let (Round::NearestTiesToEven, Some(out)) = (rm, arith_fast(f5, x, y)) {
                    out
                } else {
                    arith::<Double>(f5, x, y, rm)
                };
                self.fput(rd, fmt, out);
            }
            0x0b => {
                if rs2 != 0 {
                    return Err(illegal);
                }
                let rm = self.rounding(f3, illegal)?;
                let out = sqrt(self.fread(rs1, fmt), fb, eb, rm);
                self.fput(rd, fmt, out);
            }
            0x04 => {
                let (x, y) = (self.fread(rs1, fmt), self.fread(rs2, fmt));
                let sbit = 1u64 << (fb + eb);
                let s = match f3 {
                    0 => y & sbit,
                    1 => !y & sbit,
                    2 => (x ^ y) & sbit,
                    _ => return Err(illegal),
                };
                self.fput(rd, fmt, ((x & !sbit) | s, 0));
            }
            0x05 => {
                let (x, y) = (self.fread(rs1, fmt), self.fread(rs2, fmt));
                let out = match (f3, fmt) {
                    (0 | 1, 0) => minmax::<Single>(x, y, f3 == 1),
                    (0 | 1, _) => minmax::<Double>(x, y, f3 == 1),
                    _ => return Err(illegal),
                };
                self.fput(rd, fmt, out);
            }
            0x08 => {
                // fcvt.s.d (fmt=0, rs2=1) / fcvt.d.s (fmt=1, rs2=0)
                if rs2 as u32 != 1 - fmt {
                    return Err(illegal);
                }
                let out = if fmt == 0 {
                    let rm = self.rounding(f3, illegal)?;
                    let mut l = false;
                    let r: StatusAnd<Single> = Double::from_bits(self.fread(rs1, 1) as u128).convert_r(rm, &mut l);
                    fin(r)
                } else {
                    let mut l = false;
                    let r: StatusAnd<Double> = Single::from_bits(self.fread(rs1, 0) as u128).convert_r(Round::NearestTiesToEven, &mut l);
                    fin(r)
                };
                self.fput(rd, fmt, out);
            }
            0x14 => {
                let (x, y) = (self.fread(rs1, fmt), self.fread(rs2, fmt));
                let kind = match f3 {
                    2 => 0,
                    1 => 1,
                    0 => 2,
                    _ => return Err(illegal),
                };
                let out = if fmt == 0 { compare::<Single>(kind, x, y) } else { compare::<Double>(kind, x, y) };
                self.iput(rd, out);
            }
            0x18 => {
                if rs2 > 3 {
                    return Err(illegal);
                }
                let rm = self.rounding(f3, illegal)?;
                let x = self.fread(rs1, fmt);
                let (signed, width) = (rs2 & 1 == 0, if rs2 < 2 { 32 } else { 64 });
                let out = if fmt == 0 { fp_to_int::<Single>(x, rm, signed, width) } else { fp_to_int::<Double>(x, rm, signed, width) };
                self.iput(rd, out);
            }
            0x1a => {
                if rs2 > 3 {
                    return Err(illegal);
                }
                let rm = self.rounding(f3, illegal)?;
                let (signed, width) = (rs2 & 1 == 0, if rs2 < 2 { 32 } else { 64 });
                let out = if fmt == 0 { int_to_fp::<Single>(a, rm, signed, width) } else { int_to_fp::<Double>(a, rm, signed, width) };
                self.fput(rd, fmt, out);
            }
            0x1c => {
                if rs2 != 0 {
                    return Err(illegal);
                }
                match f3 {
                    0 => {
                        let raw = self.fregs[rs1]; // fmv.x.*: raw bits, no NaN-box check
                        self.iput(rd, (if fmt == 0 { raw as u32 as i32 as i64 as u64 } else { raw }, 0));
                    }
                    1 => {
                        let c = classify(self.fread(rs1, fmt), fb, eb);
                        self.iput(rd, (c, 0));
                    }
                    _ => return Err(illegal),
                }
            }
            0x1e => {
                if rs2 != 0 || f3 != 0 {
                    return Err(illegal);
                }
                self.fregs[rd] = if fmt == 0 { BOX | (a & 0xffff_ffff) } else { a };
                self.mark_fs_dirty();
            }
            _ => return Err(illegal),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(f: f32) -> u64 { f.to_bits() as u64 }
    fn d(f: f64) -> u64 { f.to_bits() }

    #[test]
    fn fast_double_arith_matches_apfloat() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let pick = |r: u64, r2: u64| -> u64 {
            match r % 6 {
                0 => r2,                                         // anything, NaNs and infinities included
                1 => ((r2 % 2000) as f64 - 1000.0).to_bits(),    // small integers
                2 => (f64::from_bits(r2 >> 12 | 0x3ff0_0000_0000_0000) - 1.5).to_bits(), // fractions
                3 => (((r2 % 1000) as f64) * 1e-3).to_bits(),
                4 => (f64::from_bits(r2 >> 12 | 0x3ff0_0000_0000_0000) * 10f64.powi((r2 >> 60) as i32 * 20 - 150)).to_bits(),
                _ => [0u64, 1 << 63, 1, f64::MAX.to_bits(), f64::MIN_POSITIVE.to_bits(), 1.0f64.to_bits()][(r2 % 6) as usize],
            }
        };
        let mut hits = 0;
        for _ in 0..400_000 {
            let (a, b) = { let (r, r2, r3, r4) = (next(), next(), next(), next()); (pick(r, r2), pick(r3, r4)) };
            for f5 in 0..4 {
                if let Some(got) = arith_fast(f5, a, b) {
                    hits += 1;
                    assert_eq!(got, arith::<Double>(f5, a, b, Round::NearestTiesToEven), "f5 {f5} {a:#x} {b:#x}");
                }
            }
        }
        assert!(hits > 400_000, "fast path barely used: {hits}");
    }

    #[test]
    fn sqrt_matches_host_for_single_and_double() {
        let rne = Round::NearestTiesToEven;
        for x in [0.0f64, 1.0, 2.0, 3.0, 4.0, 0.5, 1e-310, 1e300, 123456.789, f64::MIN_POSITIVE, 5e-324] {
            assert_eq!(sqrt(d(x), 52, 11, rne).0, d(x.sqrt()), "double sqrt({x})");
        }
        for x in [0.0f32, 1.0, 2.0, 3.0, 0.1, 1e-40, 1e38, 7.0, f32::MIN_POSITIVE, 1e-45] {
            assert_eq!(sqrt(s(x), 23, 8, rne).0, s(x.sqrt()), "single sqrt({x})");
        }
        assert_eq!(sqrt(d(4.0), 52, 11, rne), (d(2.0), 0));
        assert_eq!(sqrt(d(2.0), 52, 11, rne).1, NX);
        assert_eq!(sqrt(d(-1.0), 52, 11, rne), (0x7ff8_0000_0000_0000, NV));
        assert_eq!(sqrt(d(-0.0), 52, 11, rne), (d(-0.0), 0));
    }

    #[test]
    fn sqrt_directed_rounding() {
        // sqrt(2) = 1.41421356...; down/up differ by 1 ulp.
        let down = sqrt(d(2.0), 52, 11, Round::TowardZero).0;
        let up = sqrt(d(2.0), 52, 11, Round::TowardPositive).0;
        assert_eq!(up, down + 1);
    }

    #[test]
    fn fclass_covers_all_ten_classes() {
        let c = |x: f64| classify(d(x), 52, 11);
        assert_eq!(c(f64::NEG_INFINITY), 1 << 0);
        assert_eq!(c(-1.0), 1 << 1);
        assert_eq!(c(-5e-324), 1 << 2);
        assert_eq!(c(-0.0), 1 << 3);
        assert_eq!(c(0.0), 1 << 4);
        assert_eq!(c(5e-324), 1 << 5);
        assert_eq!(c(1.0), 1 << 6);
        assert_eq!(c(f64::INFINITY), 1 << 7);
        assert_eq!(classify(0x7ff0_0000_0000_0001, 52, 11), 1 << 8);
        assert_eq!(classify(0x7ff8_0000_0000_0000, 52, 11), 1 << 9);
    }

    #[test]
    fn nan_converts_to_max_and_flags_invalid() {
        let nan = Single::NAN.to_bits() as u64;
        let rtz = Round::TowardZero;
        assert_eq!(fp_to_int::<Single>(nan, rtz, true, 32), (0x7fff_ffff, NV));
        assert_eq!(fp_to_int::<Single>(nan, rtz, false, 32), (u64::MAX, NV)); // sign-extended 0xffffffff
        assert_eq!(fp_to_int::<Single>(s(-1.5), rtz, true, 32), (-1i64 as u64, NX));
        assert_eq!(fp_to_int::<Single>(s(-1.0), rtz, false, 32), (0, NV));
        assert_eq!(fp_to_int::<Single>(s(3e9), rtz, true, 32), (0x7fff_ffff, NV));
    }
}
