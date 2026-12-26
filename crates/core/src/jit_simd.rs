//! FP and Advanced SIMD in compiled code: what maps well to wasm's scalar FP and 128-bit SIMD.
//! Everything else, and whatever produces a NaN (the two architectures differ in which one), is
//! `Cpu::exec_simd`'s, through `Gen::fallback`.

use crate::jit::{w, Gen, L_A, L_F32, L_F64, L_I, L_V, L_W, L_Y, L_Z, V128, VOID};
use crate::op::{ZR, ZW};
use crate::simd::expand_imm;
use crate::softfp;

/// Whether an instruction's result goes to a general register.
pub(crate) fn writes_x(i: u32) -> bool {
    if i >> 24 & 0x5f == 0x1e {
        // conversions and moves between register files
        return if i >> 21 & 1 != 0 { i >> 10 & 63 == 0 && !matches!(i >> 16 & 7, 2 | 3 | 7) } else { i >> 16 & 7 < 2 };
    }
    // umov, smov
    i >> 21 & 0x7ff & 0b101_1111_1111 == 0b000_0111_0000 && i >> 10 & 1 != 0 && matches!(i >> 11 & 15, 5 | 7) && i >> 15 & 1 == 0
}

const ONES: u64 = u64::MAX;

/// For `aes_substitute`: into the field's other form by low and high nibble, and out of it with the substitution's last step.
const ENCRYPT: [[u64; 2]; 4] = [
    [0xc2b2e8985a2a7000, 0xcabae09052227808],
    [0x4c01307d317c4d00, 0xcd80b1fcb0fdcc81],
    [0xd0d26d176fbdc700, 0x15aabf7ac502a878],
    [0xcfe474a55fbb6a00, 0x8e1e90d1412b35fa],
];
const DECRYPT: [[u64; 2]; 4] = [
    [0x0f505b040b545f00, 0x154a411e114e451a],
    [0x86e383e660056500, 0x12771772f491f194],
    [0x1387ea537ef94000, 0xc7aa6db9d4943e2d],
    [0x12d7560f93441d00, 0xca4b8159d8c58e9c],
];

impl Gen<'_> {
    /// Push the low lane as a scalar.
    fn fr(&mut self, r: u32, d: bool) {
        self.vr(r);
        self.simd(if d { 0x21 } else { 0x1f });
        self.op(0);
    }
    fn flocal(d: bool) -> u32 {
        if d { L_F64 } else { L_F32 }
    }
    /// The scalar in the FP temporary to a register, zeroing the rest.
    fn fput(&mut self, r: u32, d: bool) {
        self.vzero();
        self.get(Self::flocal(d));
        self.simd(if d { 0x22 } else { 0x20 });
        self.op(0);
        self.vput(r);
    }
    /// The scalar on the stack is the result of `i`, unless it is a NaN.
    fn fresult(&mut self, i: u32, d: bool) {
        let l = Self::flocal(d);
        self.tee(l);
        self.get(l);
        self.op(if d { w::F64_NE } else { w::F32_NE });
        self.open(w::IF, VOID);
        let dirty = self.dirty_set();
        self.fallback(i, false);
        self.set_dirty(dirty);
        self.els();
        self.fput(i & 31, d);
        self.close();
    }
    /// The i64 on the stack to a register, zeroing the rest.
    fn iput(&mut self, r: u32) {
        self.set(L_A);
        self.vzero();
        self.get(L_A);
        self.simd(0x1e);
        self.op(0);
        self.vput(r);
    }
    /// The vector on the stack to a register, without its upper half unless `q`.
    fn vres(&mut self, r: u32, q: bool) {
        if !q {
            self.vconst(ONES, 0);
            self.simd(0x4e);
        }
        self.vput(r);
    }
    fn shuffle(&mut self, lanes: impl Fn(usize) -> usize) {
        self.simd(0x0d);
        for i in 0..16 {
            self.op(lanes(i) as u8);
        }
    }

    pub(crate) fn simd_op(&mut self, i: u32) {
        let done = if i >> 28 & 1 != 0 && i >> 30 & 1 == 0 {
            i >> 24 & 1 == 0 && i >> 21 & 1 != 0 && i >> 29 & 3 == 0 && self.scalar(i)
        } else {
            i >> 31 == 0 && (self.crypto(i) || self.vector(i))
        };
        if !done {
            self.fallback(i, false);
        }
    }

    /// AES, SHA-1, SHA-256 and PMULL of 64 bits; false for anything else.
    fn crypto(&mut self, i: u32) -> bool {
        let (n, m, d) = (i >> 5 & 31, i >> 16 & 31, i & 31);
        if matches!(i >> 21, 0x077 | 0x277) && i >> 10 & 63 == 0x38 || i >> 21 == 0x2f0 && i >> 10 & 0x23 == 0 && matches!(i >> 12 & 7, 0 | 1 | 2 | 4 | 5) {
            self.sha_or_pmull(i);
            return true;
        }
        match i & !0x3ff {
            0x4e28_4800 | 0x4e28_5800 => {
                let inverse = i >> 12 & 1 != 0;
                self.vr(d);
                self.vr(n);
                self.simd(0x51);
                self.set(L_V);
                self.get(L_V);
                self.get(L_V);
                self.shuffle(|b| b * if inverse { 13 } else { 5 } & 15);
                self.aes_substitute(if inverse { &DECRYPT } else { &ENCRYPT }, inverse);
            }
            0x4e28_6800 => {
                self.vr(n);
                self.set(L_V);
                self.aes_mix();
            }
            0x4e28_7800 => {
                // The inverse is the forward mix of x ^ 4 (x ^ x rotated by 16).
                self.vr(n);
                self.vr(n);
                self.vr(n);
                self.vr(n);
                self.shuffle(|b| b ^ 2);
                self.simd(0x51);
                self.aes_double();
                self.aes_double();
                self.simd(0x51);
                self.set(L_V);
                self.aes_mix();
            }
            0x5e28_0800 => {
                // sha1h
                self.vzero();
                self.vr(n);
                self.simd(0x1b);
                self.op(0);
                self.i32c(30);
                self.op(0x77); // i32.rotl
                self.simd(0x1c);
                self.op(0);
            }
            0x5e28_1800 => {
                // sha1su1
                self.vr(d);
                self.vr(n);
                self.vzero();
                self.shuffle(|b| b + 4);
                self.simd(0x51);
                self.set(L_V);
                self.rotated_right(31);
                self.set(L_V);
                self.get(L_V);
                self.vzero();
                self.rotated_right(31);
                self.shuffle(|b| if b < 12 { b } else { b + 4 });
                self.simd(0x51);
            }
            0x5e28_2800 => {
                // sha256su0
                self.vr(d);
                self.vr(n);
                self.shuffle(|b| b + 4);
                self.set(L_V);
                self.sha256_sigma(7, 18, 3);
                self.vr(d);
                self.simd(0xae);
            }
            _ => match i & 0xffe0_fc00 {
                0x5e00_3000 => {
                    // sha1su0
                    self.vr(d);
                    self.vr(n);
                    self.shuffle(|b| b + 8);
                    self.vr(d);
                    self.simd(0x51);
                    self.vr(m);
                    self.simd(0x51);
                }
                0x5e00_6000 => {
                    // sha256su1: the upper two words need the lower two.
                    self.vr(n);
                    self.vr(m);
                    self.shuffle(|b| b + 4);
                    self.vr(d);
                    self.simd(0xae);
                    self.vr(m);
                    self.vzero();
                    self.shuffle(|b| b + 8);
                    self.set(L_V);
                    self.sha256_sigma(17, 19, 10);
                    self.simd(0xae);
                    self.set(L_W);
                    self.vzero();
                    self.get(L_W);
                    self.shuffle(|b| b + 8);
                    self.set(L_V);
                    self.sha256_sigma(17, 19, 10);
                    self.get(L_W);
                    self.simd(0xae);
                }
                _ => return false,
            },
        }
        self.vput(d);
        true
    }

    /// Substitute the bytes of the vector on the stack without a table in memory: inversion in AES's field, in nibbles
    /// (Hamburg, "Accelerating AES with Vector Permute Instructions").
    fn aes_substitute(&mut self, t: &[[u64; 2]; 4], inverse: bool) {
        const INV: [u64; 2] = [0x0e05060f0d080180, 0x040703090a0b0c02];
        const INV_A: [u64; 2] = [0x01040a060f0b0780, 0x030d0e0c02050809];
        let split = |g: &mut Self, high: bool| {
            g.get(L_V);
            if high {
                g.i32c(4);
                g.simd(0x6d);
            } else {
                g.vconst(0x0f0f_0f0f_0f0f_0f0f, 0x0f0f_0f0f_0f0f_0f0f);
                g.simd(0x4e);
            }
        };
        let affine = |g: &mut Self| {
            g.vconst(0x6363_6363_6363_6363, 0x6363_6363_6363_6363);
            g.simd(0x51);
        };
        if inverse {
            affine(self);
        }
        self.set(L_V);
        self.vconst(t[0][0], t[0][1]);
        split(self, false);
        self.simd(0x0e);
        self.vconst(t[1][0], t[1][1]);
        split(self, true);
        self.simd(0x0e);
        self.simd(0x51);
        self.set(L_V);
        split(self, false);
        self.set(L_W);
        split(self, true);
        self.set(L_Y);
        self.vconst(INV_A[0], INV_A[1]);
        self.get(L_W);
        self.simd(0x0e);
        self.set(L_Z);
        self.get(L_W);
        self.get(L_Y);
        self.simd(0x51);
        self.set(L_W);
        for (out, a, b) in [(t[2], L_Y, L_W), (t[3], L_W, L_Y)] {
            self.vconst(out[0], out[1]);
            self.vconst(INV[0], INV[1]);
            self.vconst(INV[0], INV[1]);
            self.get(a);
            self.simd(0x0e);
            self.get(L_Z);
            self.simd(0x51);
            self.simd(0x0e);
            self.get(b);
            self.simd(0x51);
            self.simd(0x0e);
        }
        self.simd(0x51);
        if !inverse {
            affine(self);
        }
    }

    /// Every byte of the vector on the stack times 2 in AES's field.
    fn aes_double(&mut self) {
        self.set(L_Y);
        self.get(L_Y);
        self.i32c(1);
        self.simd(0x6b);
        self.get(L_Y);
        self.i32c(7);
        self.simd(0x6c);
        self.vconst(0x1b1b_1b1b_1b1b_1b1b, 0x1b1b_1b1b_1b1b_1b1b);
        self.simd(0x4e);
        self.simd(0x51);
    }

    /// Mix the columns of `L_V`.
    fn aes_mix(&mut self) {
        self.get(L_V);
        self.aes_double();
        self.set(L_W);
        self.get(L_W);
        for (l, by) in [(L_W, 1), (L_V, 1), (L_V, 2), (L_V, 3)] {
            self.get(l);
            self.get(l);
            self.shuffle(|b| b & !3 | b + by & 3);
            self.simd(0x51);
        }
    }

    /// Push the words of `L_V` rotated right by `n` bits.
    fn rotated_right(&mut self, n: i32) {
        self.get(L_V);
        self.i32c(n);
        self.simd(0xad);
        self.get(L_V);
        self.i32c(32 - n);
        self.simd(0xab);
        self.simd(0x50);
    }

    fn sha256_sigma(&mut self, a: i32, b: i32, shift: i32) {
        self.rotated_right(a);
        self.rotated_right(b);
        self.simd(0x51);
        self.get(L_V);
        self.i32c(shift);
        self.simd(0xad);
        self.simd(0x51);
    }

    fn scalar(&mut self, i: u32) -> bool {
        let (n, m, rd, ty) = (i >> 5 & 31, i >> 16 & 31, i & 31, i >> 22 & 3);
        if i >> 10 & 63 == 0 {
            return self.fp_int(i);
        }
        if ty > 1 || i >> 31 != 0 {
            return false;
        }
        let d = ty == 1;
        if i >> 10 & 31 == 16 {
            let (bits, sign) = if d { (ONES, 1 << 63) } else { (0xffff_ffff, 1 << 31) };
            let one = |g: &mut Self, op32: u8, op64: u8| {
                g.fr(n, d);
                g.op(if d { op64 } else { op32 });
                g.fresult(i, d);
            };
            match i >> 15 & 63 {
                0 | 1 => {
                    self.vr(n);
                    self.vconst(if i >> 15 & 1 != 0 { bits & !sign } else { bits }, 0);
                    self.simd(0x4e);
                    self.vput(rd);
                }
                2 => {
                    self.vr(n);
                    self.vconst(bits, 0);
                    self.simd(0x4e);
                    self.vconst(sign, 0);
                    self.simd(0x51);
                    self.vput(rd);
                }
                3 => one(self, w::F32_SQRT, w::F64_SQRT),
                4 if d => {
                    self.fr(n, true);
                    self.op(w::F32_DEMOTE);
                    self.fresult(i, false);
                }
                5 if !d => {
                    self.fr(n, false);
                    self.op(w::F64_PROMOTE);
                    self.fresult(i, true);
                }
                8 => one(self, w::F32_NEAREST, w::F64_NEAREST),
                9 => one(self, w::F32_CEIL, w::F64_CEIL),
                10 => one(self, w::F32_FLOOR, w::F64_FLOOR),
                11 => one(self, w::F32_TRUNC, w::F64_TRUNC),
                _ => return false,
            }
            return true;
        }
        // The operands of a comparison, as doubles' bits.
        let pair = |g: &mut Self, zero: bool| {
            for (k, r) in [n, m].into_iter().enumerate() {
                if k == 1 && zero {
                    g.i64c(0);
                } else if d {
                    g.vr(r);
                    g.simd(0x1d);
                    g.op(0);
                } else {
                    g.fr(r, false);
                    g.op(w::F64_PROMOTE);
                    g.op(w::I64_OF_F64);
                }
            }
        };
        if i >> 10 & 15 == 8 {
            if i >> 14 & 3 != 0 || i & 7 != 0 {
                return false;
            }
            pair(self, i & 8 != 0);
            self.fcmp_flags();
            return true;
        }
        if i >> 10 & 7 == 4 {
            if n != 0 {
                return false;
            }
            self.vconst(softfp::imm8((i >> 13 & 0xff) as u64, d), 0);
            self.vput(rd);
            return true;
        }
        let cond = (i >> 12 & 15) as u8;
        match i >> 10 & 3 {
            1 => self.fccmp(cond, (i & 15) as u8, |g| pair(g, false)),
            2 => {
                let k = (i >> 12 & 15) as usize;
                if k > 8 {
                    return false;
                }
                self.fr(n, d);
                self.fr(m, d);
                // mul div add sub max min maxnm minnm nmul
                let op = [0x94, 0x95, 0x92, 0x93, 0x97, 0x96, 0x97, 0x96, 0x94][k];
                self.op(if d { op + 14 } else { op });
                if k == 8 {
                    self.op(if d { w::F64_NEG } else { w::F32_NEG });
                }
                self.fresult(i, d);
            }
            3 => {
                self.vr(n);
                self.vr(m);
                self.cond(cond);
                self.op(w::SELECT);
                self.vconst(if d { ONES } else { 0xffff_ffff }, 0);
                self.simd(0x4e);
                self.vput(rd);
            }
            _ => return false,
        }
        true
    }

    fn fp_int(&mut self, i: u32) -> bool {
        let (sf, ty, rmode, opcode) = (i >> 31 != 0, i >> 22 & 3, i >> 19 & 3, i >> 16 & 7);
        let (n, rd) = (i >> 5 & 31, i & 31);
        let xn = if n == 31 { ZR } else { n as u8 };
        let xd = if rd == 31 { ZW } else { rd as u8 };
        let extract = |g: &mut Self, lane: u8| {
            g.vr(n);
            g.simd(0x1d);
            g.op(lane);
        };
        match (sf, ty, rmode, opcode) {
            (false, 0, 0, 6) => {
                extract(self, 0);
                self.i64c(0xffff_ffff);
                self.op(w::I64_AND);
                self.put(xd);
            }
            (true, 1, 0, 6) => {
                extract(self, 0);
                self.put(xd);
            }
            (true, 2, 1, 6) => {
                extract(self, 1);
                self.put(xd);
            }
            (false, 0, 0, 7) => {
                self.xr(xn);
                self.i64c(0xffff_ffff);
                self.op(w::I64_AND);
                self.iput(rd);
            }
            (true, 1, 0, 7) => {
                self.xr(xn);
                self.iput(rd);
            }
            (true, 2, 1, 7) => {
                self.vr(rd);
                self.xr(xn);
                self.simd(0x1e);
                self.op(1);
                self.vput(rd);
            }
            (false, 1, 3, 6) => {
                // fjcvtzs: easy if the value is an int32
                self.fr(n, true);
                self.tee(L_F64);
                self.ops(&[0xfc, 0x02]);
                self.tee(L_I);
                self.op(w::F64_FROM_I32_S);
                self.op(w::I64_OF_F64);
                self.get(L_F64);
                self.op(w::I64_OF_F64); // as bits: -0 is not exact
                self.op(w::I64_EQ);
                self.open(w::IF, VOID);
                let dirty = self.dirty_set();
                self.get(L_I);
                self.put32(xd);
                self.i64c(1 << 30);
                self.set_flag_a();
                self.els();
                self.set_dirty(dirty);
                self.fallback(i, false);
                self.load_flag_a();
                self.close();
                if xd < ZW {
                    self.set_dirty(dirty | 1 << xd);
                }
                self.packed_flags();
            }
            (_, 0 | 1, _, 0 | 1) => {
                let d = ty == 1;
                self.fr(n, d);
                match rmode {
                    0 => self.op(if d { w::F64_NEAREST } else { w::F32_NEAREST }),
                    1 => self.op(if d { w::F64_CEIL } else { w::F32_CEIL }),
                    2 => self.op(if d { w::F64_FLOOR } else { w::F32_FLOOR }),
                    _ => {}
                }
                self.ops(&[0xfc, (sf as u8) << 2 | (d as u8) << 1 | (opcode & 1) as u8]);
                if sf { self.put(xd) } else { self.put32(xd) }
            }
            (_, 0 | 1, 0, 2 | 3) => {
                let (d, u) = (ty == 1, opcode == 3);
                self.xr(xn);
                if !sf {
                    self.op(if u { w::I32_WRAP } else { w::I64_EXT32_S });
                    if u {
                        self.op(w::EXT32_U);
                    }
                }
                self.op(match (d, u) {
                    (true, false) => w::F64_FROM_I64_S,
                    (true, true) if !sf => w::F64_FROM_I64_S, // fits, and is much the quicker
                    (true, true) => w::F64_FROM_I64_U,
                    (false, true) if sf => w::F32_FROM_I64_U,
                    _ => w::F32_FROM_I64_S,
                });
                self.set(Self::flocal(d));
                self.fput(rd, d);
            }
            _ => return false,
        }
        true
    }

    fn vector(&mut self, i: u32) -> bool {
        let (q, u, scalar) = (i >> 30 & 1 != 0, i >> 29 & 1 != 0, i >> 28 & 1 != 0);
        let (n, m, d) = (i >> 5 & 31, i >> 16 & 31, i & 31);
        let s = i >> 22 & 3;
        if i >> 25 & 7 != 7 {
            return false;
        }
        if i >> 24 & 1 != 0 {
            if i >> 10 & 1 == 0 || i >> 23 & 1 != 0 {
                return false;
            }
            return if i >> 19 & 15 == 0 { !scalar && self.modified_imm(i, q) } else { self.shift_imm(i, scalar, q, u) };
        }
        if i >> 21 & 1 != 0 {
            let op = i >> 11 & 31;
            if i >> 10 & 1 != 0 {
                return if scalar { s == 3 && matches!(op, 6 | 7 | 16 | 17) && self.three_same(i, false, u) } else { (s != 3 || q) && self.three_same(i, q, u) };
            }
            if op & 1 == 0 {
                return !scalar && self.three_diff(op >> 1, q, u, s, n, m, d);
            }
            if i >> 17 & 15 == 0 {
                return if scalar { s == 3 && (8..=11).contains(&(i >> 12 & 31)) && self.misc(i, false, u) } else { (s != 3 || q) && self.misc(i, q, u) };
            }
            return false;
        }
        if i >> 21 & 7 == 0 && i >> 15 & 1 == 0 && i >> 10 & 1 != 0 {
            return self.copy(i, scalar, q, u);
        }
        if scalar || i >> 15 & 1 != 0 || i >> 10 & 1 != 0 {
            return false;
        }
        let bytes = if q { 16 } else { 8 };
        if u {
            let k = (i >> 11 & 15) as usize;
            if s != 0 || k >= bytes {
                return false;
            }
            self.vr(n);
            self.vr(m);
            self.shuffle(|e| if e + k < bytes { e + k } else { (16 + e + k - bytes) & 31 });
            self.vres(d, q);
            return true;
        }
        if i >> 11 & 1 == 0 {
            if s != 0 || i >> 12 & 7 != 0 {
                return false; // only tbl of one register
            }
            self.vr(n);
            self.vr(m);
            self.simd(0x0e);
            self.vres(d, q);
            return true;
        }
        if s == 3 && !q || i >> 12 & 3 == 0 {
            return false;
        }
        let (lanes, second, kind) = (bytes >> s, (i >> 14 & 1) as usize, i >> 12 & 3);
        self.vr(n);
        self.vr(m);
        self.shuffle(|b| {
            let (e, low) = (b >> s, b & ((1 << s) - 1));
            if e >= lanes {
                return b;
            }
            let (from, k) = match kind {
                1 => {
                    let k = 2 * e + second;
                    if k < lanes { (0, k) } else { (1, k - lanes) }
                }
                2 => (e & 1, (e & !1) + second),
                _ => (e & 1, e / 2 + second * lanes / 2),
            };
            16 * from + (k << s) + low
        });
        self.vres(d, q);
        true
    }

    fn copy(&mut self, i: u32, scalar: bool, q: bool, op: bool) -> bool {
        let (imm5, imm4) = (i >> 16 & 31, i >> 11 & 15);
        let s = imm5.trailing_zeros();
        let (n, d) = (i >> 5 & 31, i & 31);
        if s > 3 {
            return false;
        }
        let index = (imm5 >> (s + 1)) as usize;
        let xn = if n == 31 { ZR } else { n as u8 };
        let xd = if d == 31 { ZW } else { d as u8 };
        let size = 1usize << s;
        if op {
            if !q || scalar {
                return false;
            }
            let from = (imm4 >> s) as usize;
            self.vr(d);
            self.vr(n);
            self.shuffle(|b| if b >> s == index { 16 + from * size + (b & (size - 1)) } else { b });
            self.vput(d);
            return true;
        }
        match imm4 {
            0 if scalar || s < 3 || q => {
                let bytes = if scalar { size } else if q { 16 } else { 8 };
                self.vr(n);
                self.vzero();
                self.shuffle(|b| if b < bytes { index * size + (b & (size - 1)) } else { 16 });
                self.vput(d);
            }
            1 if !scalar && (s < 3 || q) => {
                self.xr(xn);
                if s < 3 {
                    self.op(w::I32_WRAP);
                }
                self.simd([0x0f, 0x10, 0x11, 0x12][s as usize]);
                self.vres(d, q);
            }
            3 if !scalar && q => {
                self.vr(d);
                self.xr(xn);
                if s < 3 {
                    self.op(w::I32_WRAP);
                }
                self.simd([0x17, 0x1a, 0x1c, 0x1e][s as usize]);
                self.op(index as u8);
                self.vput(d);
            }
            5 | 7 if !scalar => {
                let signed = imm4 == 5;
                if signed && s >= if q { 3 } else { 2 } || !signed && q != (s == 3) {
                    return false;
                }
                self.vr(n);
                self.simd(match (s, signed) {
                    (0, true) => 0x15,
                    (0, _) => 0x16,
                    (1, true) => 0x18,
                    (1, _) => 0x19,
                    (2, _) => 0x1b,
                    _ => 0x1d,
                });
                self.op(index as u8);
                if s == 3 {
                    self.put(xd);
                } else if signed && q {
                    self.op(w::EXT32_S);
                    self.put(xd);
                } else {
                    self.put32(xd);
                }
            }
            _ => return false,
        }
        true
    }

    fn modified_imm(&mut self, i: u32, q: bool) -> bool {
        let (op, cmode, d) = (i >> 29 & 1 != 0, i >> 12 & 15, i & 31);
        if i >> 11 & 1 != 0 || (cmode == 15 && op && !q) {
            return false;
        }
        let imm = expand_imm(i);
        if cmode < 12 && cmode & 1 != 0 {
            self.vr(d);
            self.vconst(imm, imm);
            self.simd(if op { 0x4f } else { 0x50 });
            self.vres(d, q);
        } else {
            let v = if op && cmode < 14 { !imm } else { imm };
            self.vconst(v, if q { v } else { 0 });
            self.vput(d);
        }
        true
    }

    fn three_same(&mut self, i: u32, q: bool, u: bool) -> bool {
        let (n, m, d, s, op) = (i >> 5 & 31, i >> 16 & 31, i & 31, i >> 22 & 3, i >> 11 & 31);
        let si = s as usize;
        if op == 3 {
            match (u, s) {
                (true, 1) => [n, m, d].map(|r| self.vr(r)),
                (true, 2) => [n, d, m].map(|r| self.vr(r)),
                (true, 3) => [d, n, m].map(|r| self.vr(r)),
                _ => {
                    self.vr(n);
                    self.vr(m);
                    [(), (), ()]
                }
            };
            if (u, s) == (false, 3) {
                self.simd(0x4d);
            }
            self.simd(match (u, s) {
                (false, 0) => 0x4e,
                (false, 1) => 0x4f,
                (false, _) => 0x50,
                (true, 0) => 0x51,
                _ => 0x52,
            });
            self.vres(d, q);
            return true;
        }
        if op >= 0x18 {
            return self.three_same_fp(i, q, u);
        }
        const GT: [[u32; 4]; 2] = [[0x27, 0x31, 0x3b, 0xd9], [0x28, 0x32, 0x3c, 0]];
        const GE: [[u32; 4]; 2] = [[0x2b, 0x35, 0x3f, 0xdb], [0x2c, 0x36, 0x40, 0]];
        const MAX: [[u32; 4]; 2] = [[0x78, 0x98, 0xb8, 0], [0x79, 0x99, 0xb9, 0]];
        const MIN: [[u32; 4]; 2] = [[0x76, 0x96, 0xb6, 0], [0x77, 0x97, 0xb7, 0]];
        const ADD: [u32; 4] = [0x6e, 0x8e, 0xae, 0xce];
        const SUB: [u32; 4] = [0x71, 0x91, 0xb1, 0xd1];
        const MUL: [u32; 4] = [0, 0x95, 0xb5, 0];
        let code = match (op, u) {
            (6, _) => GT[u as usize][si],
            (7, _) => GE[u as usize][si],
            (0xc | 0x14, _) => MAX[u as usize][si],
            (0xd | 0x15, _) => MIN[u as usize][si],
            (0x10, false) | (0x17, false) => ADD[si],
            (0x10, true) => SUB[si],
            (0x11, true) => [0x23, 0x2d, 0x37, 0xd6][si],
            (0x11, false) => 0x4e,
            (0x12, _) | (0x13, false) => MUL[si],
            _ => 0,
        };
        if code == 0 {
            return false;
        }
        if matches!(op, 0x14 | 0x15 | 0x17) {
            let lanes = (if q { 16 } else { 8 }) >> s;
            for odd in 0..2 {
                self.vr(n);
                self.vr(m);
                self.shuffle(|b| {
                    let (e, low) = (b >> s, b & ((1 << s) - 1));
                    if e >= lanes {
                        return b;
                    }
                    let (from, k) = if e < lanes / 2 { (0, 2 * e + odd) } else { (16, 2 * e - lanes + odd) };
                    from + (k << s) + low
                });
            }
            self.simd(code);
            self.vres(d, q);
            return true;
        }
        if op == 0x12 {
            self.vr(d);
        }
        self.vr(n);
        self.vr(m);
        self.simd(code);
        if op == 0x12 {
            self.simd(if u { SUB[si] } else { ADD[si] });
        }
        if (op, u) == (0x11, false) {
            self.vzero();
            self.simd([0x24, 0x2e, 0x38, 0xd7][si]);
        }
        self.vres(d, q);
        true
    }

    fn three_same_fp(&mut self, i: u32, q: bool, u: bool) -> bool {
        let (n, m, d, op) = (i >> 5 & 31, i >> 16 & 31, i & 31, i >> 11 & 31);
        let (dbl, hi) = (i >> 22 & 1 != 0, i >> 23 & 1 != 0);
        let arith = match (op, u, hi) {
            (0x1a, false, false) => 0xe4,
            (0x1a, false, true) => 0xe5,
            (0x1b, true, false) => 0xe6,
            (0x1f, true, false) => 0xe7,
            _ => 0,
        };
        if arith != 0 && q {
            self.vr(n);
            self.vr(m);
            self.simd(arith + if dbl { 12 } else { 0 });
            self.tee(L_V);
            self.get(L_V);
            self.simd(if dbl { 0x48 } else { 0x42 });
            self.simd(0x53);
            self.open(w::IF, V128);
            let dirty = self.dirty_set();
            self.fallback(i, false);
            self.set_dirty(dirty);
            self.vr(d);
            self.els();
            self.get(L_V);
            self.close();
            self.vput(d);
            return true;
        }
        let cmp = match (op, u, hi) {
            (0x1c, false, false) => 0,
            (0x1c, true, true) => 3,
            (0x1c, true, false) => 5,
            _ => return false,
        };
        self.vr(n);
        self.vr(m);
        self.simd(if dbl { 0x47 } else { 0x41 } + cmp);
        self.vres(d, q);
        true
    }

    fn three_diff(&mut self, op: u32, q: bool, u: bool, s: u32, n: u32, m: u32, d: u32) -> bool {
        if s == 3 {
            return false;
        }
        let half = (u as u32) << 1 | q as u32;
        let wide = s as usize + 1;
        let extend = [0x87, 0xa7, 0xc7][s as usize] + half;
        let mul = [0x9c, 0xbc, 0xdc][s as usize] + half;
        let (add, sub) = ([0, 0x8e, 0xae, 0xce][wide], [0, 0x91, 0xb1, 0xd1][wide]);
        match op {
            0..=3 => {
                self.vr(n);
                if op & 1 == 0 {
                    self.simd(extend);
                }
                self.vr(m);
                self.simd(extend);
                self.simd(if op < 2 { add } else { sub });
            }
            8 | 10 | 12 => {
                if op != 12 {
                    self.vr(d);
                }
                self.vr(n);
                self.vr(m);
                self.simd(mul);
                if op != 12 {
                    self.simd(if op == 8 { add } else { sub });
                }
            }
            _ => return false,
        }
        self.vput(d);
        true
    }

    /// Take the low half of each lane of twice size `s` of the vector on the stack; into the upper half of `d` if `q`.
    fn narrow(&mut self, s: u32, d: u32, q: bool) {
        let from = move |b: usize| (b >> s << (s + 1)) + (b & ((1 << s) - 1));
        if q {
            self.set(L_V);
            self.vr(d);
            self.get(L_V);
            self.shuffle(|b| if b < 8 { b } else { 16 + from(b - 8) });
        } else {
            self.vzero();
            self.shuffle(|b| if b < 8 { from(b) } else { 16 });
        }
        self.vput(d);
    }

    fn shift_imm(&mut self, i: u32, scalar: bool, q: bool, u: bool) -> bool {
        let immhb = i >> 16 & 0x7f;
        let s = 31 - (immhb >> 3).leading_zeros();
        let bits = 8u32 << s;
        let (right, left) = (2 * bits - immhb, immhb - bits);
        let (op, n, d) = (i >> 11 & 31, i >> 5 & 31, i & 31);
        const SHL: [u32; 4] = [0x6b, 0x8b, 0xab, 0xcb];
        if scalar && s != 3 || !scalar && s == 3 && !q {
            return false;
        }
        match op {
            0 | 2 => {
                if op == 2 {
                    self.vr(d);
                }
                if u && right == bits {
                    self.vzero();
                } else {
                    self.vr(n);
                    self.i32c(right.min(bits - 1) as i32);
                    self.simd(SHL[s as usize] + 1 + u as u32);
                }
                if op == 2 {
                    self.simd([0x6e, 0x8e, 0xae, 0xce][s as usize]);
                }
                self.vres(d, q && !scalar);
            }
            10 if !u => {
                self.vr(n);
                self.i32c(left as i32);
                self.simd(SHL[s as usize]);
                self.vres(d, q && !scalar);
            }
            16 if !u && s < 3 => {
                self.vr(n);
                self.i32c(right as i32);
                self.simd(SHL[s as usize + 1] + 2);
                self.narrow(s, d, q);
            }
            20 if s < 3 && !scalar => {
                self.vr(n);
                self.simd([0x87, 0xa7, 0xc7][s as usize] + ((u as u32) << 1 | q as u32));
                if left != 0 {
                    self.i32c(left as i32);
                    self.simd(SHL[s as usize + 1]);
                }
                self.vput(d);
            }
            _ => return false,
        }
        true
    }

    fn misc(&mut self, i: u32, q: bool, u: bool) -> bool {
        let (s, op, n, d) = (i >> 22 & 3, i >> 12 & 31, i >> 5 & 31, i & 31);
        let si = s as usize;
        match (op, u) {
            (0, _) | (1, false) => {
                let c = match (op, u) {
                    (0, false) => 3,
                    (0, true) => 2,
                    _ => 1,
                };
                if s >= c {
                    return false;
                }
                let k = ((1usize << (c - s)) - 1) << s;
                self.vr(n);
                self.vzero();
                self.shuffle(|b| b ^ k);
            }
            (5, false) if s == 0 => {
                self.vr(n);
                self.simd(0x62);
            }
            (5, true) if s == 0 => {
                self.vr(n);
                self.simd(0x4d);
            }
            (8, _) | (9, _) | (10, false) => {
                self.vr(n);
                self.vzero();
                self.simd(match (op, u) {
                    (8, false) => [0x27, 0x31, 0x3b, 0xd9],
                    (8, true) => [0x2b, 0x35, 0x3f, 0xdb],
                    (9, false) => [0x23, 0x2d, 0x37, 0xd6],
                    (9, true) => [0x29, 0x33, 0x3d, 0xda],
                    _ => [0x25, 0x2f, 0x39, 0xd8],
                }[si]);
            }
            (11, _) => {
                self.vr(n);
                self.simd([0x60, 0x80, 0xa0, 0xc0][si] + u as u32);
            }
            (18, false) if s < 3 => {
                self.vr(n);
                self.narrow(s, d, q);
                return true;
            }
            _ => return false,
        }
        self.vres(d, q);
        true
    }
}

