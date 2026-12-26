//! Floating point on bit patterns, with ARM's NaN rules on top of the host's arithmetic.
//!
//! Not implemented: rounding modes other than to-nearest for arithmetic, flush-to-zero, and the
//! cumulative exception flags of FPSR (QC is kept).

/// FPCR.DN
const DN: u64 = 1 << 25;

pub(crate) fn is_nan(v: u64, d: bool) -> bool {
    if d { v << 1 > 0x7ff << 53 } else { (v as u32) << 1 > 0xff << 24 }
}
fn is_snan(v: u64, d: bool) -> bool {
    is_nan(v, d) && v & if d { 1 << 51 } else { 1 << 22 } == 0
}
fn quiet(v: u64, d: bool) -> u64 {
    if d { v | 1 << 51 } else { v as u32 as u64 | 1 << 22 }
}
fn default_nan(d: bool) -> u64 {
    if d { 0x7ff8 << 48 } else { 0x7fc0_0000 }
}

/// The NaN an operation on these operands produces.
pub(crate) fn nan_of(ops: &[u64], d: bool, fpcr: u64) -> u64 {
    if fpcr & DN == 0 {
        if let Some(v) = ops.iter().find(|v| is_snan(**v, d)).or_else(|| ops.iter().find(|v| is_nan(**v, d))) {
            return quiet(*v, d);
        }
    }
    default_nan(d)
}

macro_rules! both {
    ($d:expr, |$($x:ident = $v:ident),*| $e:expr) => {
        if $d { $(let $x = f64::from_bits($v);)* ($e).to_bits() } else { $(let $x = f32::from_bits($v as u32);)* ($e).to_bits() as u64 }
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum F2 {
    Mul,
    Div,
    Add,
    Sub,
    Max,
    Min,
    MaxNm,
    MinNm,
    NMul,
    /// |a - b|
    Abd,
    Mulx,
    Recps,
    Rsqrts,
}

fn sign_bit(d: bool) -> u64 {
    if d { 1 << 63 } else { 1 << 31 }
}
fn is_zero(v: u64, d: bool) -> bool {
    v & !sign_bit(d) == 0
}
fn is_inf(v: u64, d: bool) -> bool {
    v & !sign_bit(d) == if d { 0x7ff << 52 } else { 0xff << 23 }
}

pub(crate) fn op2(op: F2, a: u64, b: u64, d: bool, fpcr: u64) -> u64 {
    let (a, b) = if d { (a, b) } else { (a as u32 as u64, b as u32 as u64) };
    let fix = |r: u64| if is_nan(r, d) { nan_of(&[a, b], d, fpcr) } else { r };
    match op {
        F2::Mul => fix(both!(d, |x = a, y = b| x * y)),
        F2::Div => fix(both!(d, |x = a, y = b| x / y)),
        F2::Add => fix(both!(d, |x = a, y = b| x + y)),
        F2::Sub => fix(both!(d, |x = a, y = b| x - y)),
        F2::NMul => {
            // The sign of a NaN result changes too.
            let r = fix(both!(d, |x = a, y = b| x * y));
            if is_nan(r, d) && fpcr & DN != 0 { r } else { r ^ sign_bit(d) }
        }
        F2::Abd => {
            let r = fix(both!(d, |x = a, y = b| x - y));
            r & !sign_bit(d)
        }
        F2::MaxNm | F2::MinNm => {
            let (na, nb) = (is_nan(a, d) && !is_snan(a, d), is_nan(b, d) && !is_snan(b, d));
            let o = if op == F2::MaxNm { F2::Max } else { F2::Min };
            if na && !is_nan(b, d) {
                b
            } else if nb && !is_nan(a, d) {
                a
            } else {
                op2(o, a, b, d, fpcr)
            }
        }
        F2::Max | F2::Min => {
            if is_nan(a, d) || is_nan(b, d) {
                return nan_of(&[a, b], d, fpcr);
            }
            if is_zero(a, d) && is_zero(b, d) {
                return if op == F2::Max { a & b } else { a | b };
            }
            let less = if d { f64::from_bits(a) < f64::from_bits(b) } else { f32::from_bits(a as u32) < f32::from_bits(b as u32) };
            if less == (op == F2::Max) { b } else { a }
        }
        F2::Mulx => {
            if (is_zero(a, d) && is_inf(b, d)) || (is_inf(a, d) && is_zero(b, d)) {
                let two = if d { 2f64.to_bits() } else { 2f32.to_bits() as u64 };
                return two | ((a ^ b) & sign_bit(d));
            }
            op2(F2::Mul, a, b, d, fpcr)
        }
        F2::Recps | F2::Rsqrts => {
            let k = if op == F2::Recps { 2.0 } else { 3.0 };
            if is_nan(a, d) || is_nan(b, d) {
                return nan_of(&[a ^ sign_bit(d), b], d, fpcr);
            }
            if (is_zero(a, d) && is_inf(b, d)) || (is_inf(a, d) && is_zero(b, d)) {
                return if d { (k / if k == 3.0 { 2.0 } else { 1.0f64 }).to_bits() } else { ((k / if k == 3.0 { 2.0 } else { 1.0 }) as f32).to_bits() as u64 };
            }
            if k == 2.0 {
                both!(d, |x = a, y = b| (-x).mul_add(y, 2.0))
            } else {
                // Halving is exact unless the result is tiny, which it is not near 3.
                both!(d, |x = a, y = b| (-x).mul_add(y, 3.0) / 2.0)
            }
        }
    }
}

/// c + a * b, rounded once.
pub(crate) fn fma(c: u64, a: u64, b: u64, d: bool, fpcr: u64) -> u64 {
    let r = if d {
        fma64(f64::from_bits(a), f64::from_bits(b), f64::from_bits(c)).to_bits()
    } else {
        // The product is exact in double; only the sum needs care, which `fma32` takes.
        fma32(f32::from_bits(a as u32), f32::from_bits(b as u32), f32::from_bits(c as u32)).to_bits() as u64
    };
    if is_nan(r, d) {
        let (a, b, c) = if d { (a, b, c) } else { (a as u32 as u64, b as u32 as u64, c as u32 as u64) };
        // inf * 0 plus a quiet NaN is the default NaN.
        if is_nan(c, d) && !is_snan(c, d) && ((is_inf(a, d) && is_zero(b, d)) || (is_zero(a, d) && is_inf(b, d))) {
            return default_nan(d);
        }
        return nan_of(&[c, a, b], d, fpcr);
    }
    r
}

/// Fused multiply-add in single precision through double: the product is exact, and rounding the
/// sum to odd first makes the second rounding harmless.
fn fma32(a: f32, b: f32, c: f32) -> f32 {
    let p = a as f64 * b as f64;
    let c = c as f64;
    let s = p + c;
    if !s.is_finite() {
        return s as f32;
    }
    let bb = s - p;
    let err = (p - (s - bb)) + (c - bb);
    if err == 0.0 || s.to_bits() & 1 != 0 {
        return s as f32;
    }
    // Make the last bit sticky: step towards the error if it is inexact.
    let bits = s.to_bits();
    let s = if (err > 0.0) == (s > 0.0) { f64::from_bits(bits + 1) } else { f64::from_bits(bits - 1) };
    s as f32
}

/// Double precision: error-free transformations when nothing can overflow or underflow, else the
/// library's (slow in wasm) routine.
fn fma64(a: f64, b: f64, c: f64) -> f64 {
    let e = |x: f64| (x.to_bits() >> 52 & 0x7ff) as i32 - 1023;
    let (ea, eb, ec) = (e(a), e(b), e(c));
    let ep = ea + eb;
    if !(-400..400).contains(&ea) || !(-400..400).contains(&eb) || !(-400..900).contains(&ec) || !(-400..900).contains(&ep) {
        return a.mul_add(b, c);
    }
    let split = |x: f64| {
        let t = 134_217_729.0 * x;
        let h = t - (t - x);
        (h, x - h)
    };
    let sum = |x: f64, y: f64| {
        let s = x + y;
        let v = s - x;
        (s, (x - (s - v)) + (y - v))
    };
    let p = a * b;
    let ((ah, al), (bh, bl)) = (split(a), split(b));
    let pe = al * bl - (((p - ah * bh) - al * bh) - ah * bl);
    // p + pe + c exactly is s + t + pe; round (t + pe) to odd, then add s.
    let (s, t) = sum(p, c);
    if s == 0.0 && t == 0.0 {
        return if pe == 0.0 { p + c } else { pe };
    }
    let (u, ue) = sum(t, pe);
    let mut u = u;
    if ue != 0.0 && u.to_bits() & 1 == 0 {
        let bits = u.to_bits();
        u = if (ue > 0.0) == (u > 0.0) { f64::from_bits(bits + 1) } else { f64::from_bits(bits - 1) };
    }
    s + u
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rm {
    /// To nearest, ties to even.
    N,
    P,
    M,
    Z,
    /// To nearest, ties away from zero.
    A,
}

impl Rm {
    pub fn of_fpcr(fpcr: u64) -> Self {
        [Rm::N, Rm::P, Rm::M, Rm::Z][(fpcr >> 22 & 3) as usize]
    }
}

pub(crate) fn round64(x: f64, rm: Rm) -> f64 {
    match rm {
        Rm::N => x.round_ties_even(),
        Rm::P => x.ceil(),
        Rm::M => x.floor(),
        Rm::Z => x.trunc(),
        Rm::A => x.round(),
    }
}

/// FRINT*
pub(crate) fn rint(v: u64, d: bool, rm: Rm, fpcr: u64) -> u64 {
    if is_nan(v, d) {
        return nan_of(&[v], d, fpcr);
    }
    let r = if d { round64(f64::from_bits(v), rm).to_bits() } else { (round64(f32::from_bits(v as u32) as f64, rm) as f32).to_bits() as u64 };
    // A zero result keeps the operand's sign.
    r | (v & sign_bit(d))
}

pub(crate) fn sqrt(v: u64, d: bool, fpcr: u64) -> u64 {
    let r = both!(d, |x = v| x.sqrt());
    if is_nan(r, d) { nan_of(&[v], d, fpcr) } else { r }
}

pub(crate) fn to_f64(v: u64, d: bool) -> f64 {
    if d { f64::from_bits(v) } else { f32::from_bits(v as u32) as f64 }
}

/// FCVT* to an integer of `bits` bits, scaled by 2^frac, saturating.
pub(crate) fn to_int(v: u64, d: bool, rm: Rm, unsigned: bool, bits: u32, frac: u32) -> u64 {
    let mut x = to_f64(v, d);
    if frac != 0 {
        x *= f64::from_bits(((1023 + frac) as u64) << 52);
    }
    let x = round64(x, rm);
    match (unsigned, bits) {
        (false, 64) => x as i64 as u64,
        (true, 64) => x as u64,
        (false, 32) => x as i32 as u32 as u64,
        (true, 32) => x as u32 as u64,
        (false, _) => (x.clamp(-32768.0, 32767.0) as i64) as u16 as u64,
        (true, _) => (x.clamp(0.0, 65535.0) as i64) as u16 as u64,
    }
}

/// SCVTF, UCVTF. `v` is already extended to 64 bits.
pub(crate) fn from_int(v: u64, d: bool, unsigned: bool, frac: u32) -> u64 {
    let k = f64::from_bits(((1023 - frac) as u64) << 52);
    if d {
        ((if unsigned { v as f64 } else { v as i64 as f64 }) * k).to_bits()
    } else {
        ((if unsigned { v as f32 } else { v as i64 as f32 }) * k as f32).to_bits() as u64
    }
}

pub(crate) fn f64_to_f32(v: u64, fpcr: u64) -> u64 {
    if is_nan(v, true) {
        if fpcr & DN != 0 {
            return default_nan(false);
        }
        return (v >> 63) << 31 | 0x7fc0_0000 | (v >> 29 & 0x3f_ffff);
    }
    (f64::from_bits(v) as f32).to_bits() as u64
}

/// To odd (FCVTXN).
pub(crate) fn f64_to_f32_odd(v: u64, fpcr: u64) -> u64 {
    if is_nan(v, true) {
        return f64_to_f32(v, fpcr);
    }
    let x = f64::from_bits(v);
    let n = x as f32;
    if n as f64 == x {
        return n.to_bits() as u64;
    }
    let mut b = n.to_bits();
    if (n as f64).abs() > x.abs() {
        b -= 1; // towards zero
    }
    (b | 1) as u64
}

pub(crate) fn f32_to_f64(v: u64, fpcr: u64) -> u64 {
    if is_nan(v, false) {
        if fpcr & DN != 0 {
            return default_nan(true);
        }
        return (v >> 31 & 1) << 63 | 0x7ff8 << 48 | (v & 0x3f_ffff) << 29;
    }
    (f32::from_bits(v as u32) as f64).to_bits()
}

/// Half precision to double (exact).
pub(crate) fn f16_to_f64(v: u64, fpcr: u64) -> u64 {
    let (s, e, m) = ((v >> 15 & 1) << 63, v >> 10 & 31, v & 0x3ff);
    if e == 31 && fpcr >> 26 & 1 == 0 {
        if m == 0 {
            return s | 0x7ff << 52;
        }
        return if fpcr & DN != 0 { default_nan(true) } else { s | 0x7ff8 << 48 | m << 42 };
    }
    if e == 0 {
        return s | (m as f64 * f64::from_bits((1023 - 24) << 52)).to_bits();
    }
    s | (e + 1023 - 15) << 52 | m << 42
}

/// Double (or a widened single) to half precision, rounding once.
pub(crate) fn f64_to_f16(v: u64, fpcr: u64) -> u64 {
    let s = (v >> 63) << 15;
    let ahp = fpcr >> 26 & 1 != 0;
    if is_nan(v, true) {
        return if ahp { s } else if fpcr & DN != 0 { 0x7e00 } else { s | 0x7e00 | (v >> 42 & 0x1ff) };
    }
    let x = f64::from_bits(v).abs();
    if x.is_infinite() {
        return s | if ahp { 0x7fff } else { 0x7c00 };
    }
    let e = ((x.to_bits() >> 52) as i64 - 1023).max(-14);
    // In units of the last place at this exponent.
    let ulp = f64::from_bits(((1023 + e - 10).max(1) as u64) << 52);
    let q = if e > 20 { 4096.0 } else { (x / ulp).round_ties_even() };
    let r = if e > 20 { u64::MAX } else { (((e + 15 - 1) as u64) << 10) + q as u64 };
    let max = if ahp { 0x7fff } else { 0x7c00 };
    s | r.min(max)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Cmp {
    Eq,
    Ge,
    Gt,
}

pub(crate) fn cmp(c: Cmp, a: u64, b: u64, d: bool) -> bool {
    let (x, y) = (to_f64(a, d), to_f64(b, d));
    match c {
        Cmp::Eq => x == y,
        Cmp::Ge => x >= y,
        Cmp::Gt => x > y,
    }
}

/// The 9-bit reciprocal estimate of a number scaled to 256..512.
fn recip_estimate(a: u64) -> u64 {
    let a = a * 2 + 1;
    let b = (1 << 19) / a;
    (b + 1) / 2
}

/// The same for the reciprocal square root of 128..512.
fn rsqrt_estimate(a: u64) -> u64 {
    let a = if a < 256 { a * 2 + 1 } else { ((a >> 1) << 1) * 2 + 2 };
    let mut b = 512u64;
    while a * (b + 1) * (b + 1) < 1 << 28 {
        b += 1;
    }
    (b + 1) / 2
}

pub(crate) fn urecpe(a: u32) -> u32 {
    if a >> 31 == 0 { u32::MAX } else { (recip_estimate((a >> 23) as u64 & 0x1ff) as u32) << 23 }
}

pub(crate) fn ursqrte(a: u32) -> u32 {
    if a >> 30 == 0 { u32::MAX } else { (rsqrt_estimate((a >> 23) as u64 & 0x1ff) as u32) << 23 }
}

pub(crate) fn recpe(v: u64, d: bool, fpcr: u64) -> u64 {
    if is_nan(v, d) {
        return nan_of(&[v], d, fpcr);
    }
    let s = v & sign_bit(d);
    if is_inf(v, d) {
        return s;
    }
    let inf = if d { 0x7ff << 52 } else { 0xff << 23 };
    let (mb, bias, emax) = if d { (52, 1023i64, 0x7ff) } else { (23, 127, 0xff) };
    let mut e = (v >> mb & emax) as i64;
    let mut frac = (v & ((1 << mb) - 1)) << (52 - mb);
    if e == 0 {
        if frac == 0 || (if d { v << 1 >> 1 < 1 << 50 } else { (v as u32) << 1 >> 1 < 1 << 21 }) {
            return s | inf; // zero, or so small the reciprocal overflows
        }
        if frac >> 51 == 0 {
            e = -1;
            frac = frac << 2 & ((1 << 52) - 1);
        } else {
            frac = frac << 1 & ((1 << 52) - 1);
        }
    }
    let est = recip_estimate(1 << 8 | frac >> 44);
    let mut re = 2 * bias - 1 - e;
    let mut f = (est & 0xff) << 44;
    if re == 0 {
        f = 1 << 51 | f >> 1;
    } else if re == -1 {
        f = 1 << 50 | f >> 2;
        re = 0;
    }
    s | (re as u64) << mb | f >> (52 - mb)
}

pub(crate) fn rsqrte(v: u64, d: bool, fpcr: u64) -> u64 {
    if is_nan(v, d) {
        return nan_of(&[v], d, fpcr);
    }
    let s = v & sign_bit(d);
    if is_zero(v, d) {
        return s | if d { 0x7ff << 52 } else { 0xff << 23 };
    }
    if s != 0 {
        return default_nan(d);
    }
    if is_inf(v, d) {
        return 0;
    }
    let (mb, bias, emax) = if d { (52, 1023i64, 0x7ff) } else { (23, 127, 0xff) };
    let mut e = (v >> mb & emax) as i64;
    let mut frac = (v & ((1 << mb) - 1)) << (52 - mb);
    if e == 0 {
        while frac >> 51 == 0 {
            frac <<= 1;
            e -= 1;
        }
        frac = frac << 1 & ((1 << 52) - 1);
    }
    let scaled = if e & 1 == 0 { 1 << 8 | frac >> 44 } else { 1 << 7 | frac >> 45 };
    let est = rsqrt_estimate(scaled);
    let re = (3 * bias - 1 - e) / 2;
    (re as u64) << mb | ((est & 0xff) << 44) >> (52 - mb)
}

/// FRECPX
pub(crate) fn recpx(v: u64, d: bool, fpcr: u64) -> u64 {
    if is_nan(v, d) {
        return nan_of(&[v], d, fpcr);
    }
    let (mb, emax) = if d { (52, 0x7ff) } else { (23, 0xff) };
    let e = v >> mb & emax;
    (v & sign_bit(d)) | (if e == 0 { emax - 1 } else { !e & emax }) << mb
}

/// FJCVTZS: JavaScript's ToInt32. Returns the result and whether it was exact.
pub(crate) fn js_to_int32(v: u64) -> (u32, bool) {
    let x = f64::from_bits(v);
    if !x.is_finite() {
        return (0, false);
    }
    let t = x.trunc();
    let e = (v >> 52 & 0x7ff) as i32 - 1023;
    let r = if e < 63 {
        t as i64 as u32
    } else if e > 84 {
        0
    } else {
        let m = (v & ((1 << 52) - 1) | 1 << 52) as u32;
        let r = m.checked_shl((e - 52) as u32).unwrap_or(0);
        if v >> 63 != 0 { r.wrapping_neg() } else { r }
    };
    (r, t == x && x >= i32::MIN as f64 && x <= i32::MAX as f64 && !(x == 0.0 && v >> 63 != 0))
}

/// The value of an 8-bit FP immediate.
pub(crate) fn imm8(b: u64, d: bool) -> u64 {
    let (s, x, f) = (b >> 7 & 1, b >> 6 & 1, b & 0x3f);
    if d {
        s << 63 | (x ^ 1) << 62 | if x != 0 { 0xff << 54 } else { 0 } | f << 48
    } else {
        s << 31 | (x ^ 1) << 30 | if x != 0 { 0x1f << 25 } else { 0 } | f << 19
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fused_multiply_add_matches_the_host() {
        let mut s = 0x1234_5678_9abc_def1u64;
        let mut rnd = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for i in 0..2_000_000 {
            let (mut a, b, mut c) = (rnd(), rnd(), rnd());
            // Mostly nearby exponents, where cancellation happens.
            let near = |v: u64, r: u64| v & !(0x7ff << 52) | (1023 - 8 + (r & 15)) << 52;
            if i % 4 != 0 {
                (a, c) = (near(a, rnd()), near(c, rnd()));
            }
            let b = if i % 4 != 0 { near(b, rnd()) } else { b };
            let (x, y, z) = (f64::from_bits(a), f64::from_bits(b), f64::from_bits(c));
            let z = if i % 8 == 1 { -(x * y) } else { z };
            let (got, want) = (fma64(x, y, z), x.mul_add(y, z));
            assert!(got.to_bits() == want.to_bits() || (got.is_nan() && want.is_nan()), "{x:e} * {y:e} + {z:e}: {got:e} not {want:e}");
            let near = |v: u32, r: u32| v & !(0xff << 23) | (127 - 8 + (r & 15)) << 23;
            let (a, b, c) = if i % 4 != 0 { (near(a as u32, a as u32 >> 3), near(b as u32, b as u32 >> 5), near(c as u32, c as u32 >> 7)) } else { (a as u32, b as u32, c as u32) };
            let (x, y, z) = (f32::from_bits(a), f32::from_bits(b), f32::from_bits(c));
            let (got, want) = (fma32(x, y, z), x.mul_add(y, z));
            assert!(got.to_bits() == want.to_bits() || (got.is_nan() && want.is_nan()), "{x:e} * {y:e} + {z:e}: {got:e} not {want:e}");
        }
    }

    #[test]
    fn half_precision_round_trips() {
        for h in 0..0x1_0000u64 {
            let d = f16_to_f64(h, 0);
            let want = if h & 0x7c00 == 0x7c00 && h & 0x3ff != 0 { h | 0x200 } else { h };
            assert_eq!(f64_to_f16(d, 0), want, "{h:#x}");
        }
        assert_eq!(f64_to_f16(65520f64.to_bits(), 0), 0x7c00);
        assert_eq!(f64_to_f16(65519f64.to_bits(), 0), 0x7bff);
        assert_eq!(f64_to_f16(2f64.powi(-25).to_bits(), 0), 0);
        assert_eq!(f64_to_f16((2f64.powi(-25) * 1.001).to_bits(), 0), 1);
    }
}
