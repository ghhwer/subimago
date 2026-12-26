//! The AES, SHA-1, SHA-256 and 64-bit polynomial multiply instructions, as functions of register values.

type V = [u64; 2];

const SBOX: [u8; 256] = sbox();
const INV_SBOX: [u8; 256] = {
    let (mut t, mut i) = ([0; 256], 0);
    while i < 256 {
        t[SBOX[i] as usize] = i as u8;
        i += 1;
    }
    t
};

/// Walks the field's nonzero elements as powers of 3, along with their inverses.
const fn sbox() -> [u8; 256] {
    let mut t = [0; 256];
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        p ^= p << 1 ^ if p & 0x80 != 0 { 0x1b } else { 0 }; // times 3
        q ^= q << 1; // divided by 3
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 9;
        }
        t[p as usize] = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        if p == 1 {
            break;
        }
    }
    t[0] = 0x63;
    t
}

/// Substitute bytes, taking byte `i` from `i * step`, which is what shifting the rows comes to.
#[inline(always)]
fn substitute(v: V, table: &[u8; 256], step: usize) -> V {
    let b = (v[0] as u128 | (v[1] as u128) << 64).to_le_bytes();
    let r = u128::from_le_bytes(std::array::from_fn(|i| table[b[i * step & 15] as usize]));
    [r as u64, (r >> 64) as u64]
}

pub(crate) fn aese(d: V, n: V) -> V {
    substitute([d[0] ^ n[0], d[1] ^ n[1]], &SBOX, 5)
}
pub(crate) fn aesd(d: V, n: V) -> V {
    substitute([d[0] ^ n[0], d[1] ^ n[1]], &INV_SBOX, 13)
}

/// Every byte times 2 in AES's field.
#[inline(always)]
fn double(x: u64) -> u64 {
    let high = x & 0x8080_8080_8080_8080;
    (x ^ high) << 1 ^ (high >> 7) * 0x1b
}
/// Rotate each half right by `n` bits.
#[inline(always)]
fn ror32(x: u64, n: u32) -> u64 {
    (x as u32).rotate_right(n) as u64 | (((x >> 32) as u32).rotate_right(n) as u64) << 32
}
#[inline(always)]
fn mix(x: u64) -> u64 {
    let t = double(x);
    t ^ ror32(t ^ x, 8) ^ ror32(x, 16) ^ ror32(x, 24)
}
pub(crate) fn aesmc(n: V) -> V {
    n.map(mix)
}
pub(crate) fn aesimc(n: V) -> V {
    n.map(|x| mix(x ^ double(double(x ^ ror32(x, 16)))))
}

/// The low half of a polynomial (carry-less) product. Every fourth bit at a time, ordinary multiplication leaves room
/// for the carries, of up to 16 ones, between the bits that count.
#[inline(always)]
fn pmull_low(a: u64, b: u64) -> u64 {
    const M: [u64; 4] = [0x1111_1111_1111_1111, 0x2222_2222_2222_2222, 0x4444_4444_4444_4444, 0x8888_8888_8888_8888];
    let ([a0, a1, a2, a3], [b0, b1, b2, b3]) = (M.map(|m| a & m), M.map(|m| b & m));
    let p = |x: u64, y: u64| x.wrapping_mul(y);
    (p(a0, b0) ^ p(a1, b3) ^ p(a2, b2) ^ p(a3, b1)) & M[0]
        | (p(a0, b1) ^ p(a1, b0) ^ p(a2, b3) ^ p(a3, b2)) & M[1]
        | (p(a0, b2) ^ p(a1, b1) ^ p(a2, b0) ^ p(a3, b3)) & M[2]
        | (p(a0, b3) ^ p(a1, b2) ^ p(a2, b1) ^ p(a3, b0)) & M[3]
}
/// The high half is the low half of the product of the bits in reverse.
pub(crate) fn pmull(a: u64, b: u64) -> V {
    [pmull_low(a, b), pmull_low(a.reverse_bits(), b.reverse_bits()).reverse_bits() >> 1]
}

#[inline(always)]
fn words(v: V) -> [u32; 4] {
    [v[0] as u32, (v[0] >> 32) as u32, v[1] as u32, (v[1] >> 32) as u32]
}
#[inline(always)]
fn vector(w: [u32; 4]) -> V {
    [w[0] as u64 | (w[1] as u64) << 32, w[2] as u64 | (w[3] as u64) << 32]
}
fn choose(x: u32, y: u32, z: u32) -> u32 {
    (y ^ z) & x ^ z
}
fn majority(x: u32, y: u32, z: u32) -> u32 {
    x & y | (x | y) & z
}

/// SHA1C (`op` 0), SHA1P (1) and SHA1M (2): four rounds.
pub(crate) fn sha1_rounds(op: u32, d: V, n: V, m: V) -> V {
    let ([mut a, mut b, mut c, mut d], mut e) = (words(d), n[0] as u32);
    for w in words(m) {
        let f = match op {
            0 => choose(b, c, d),
            1 => b ^ c ^ d,
            _ => majority(b, c, d),
        };
        let t = e.wrapping_add(a.rotate_left(5)).wrapping_add(f).wrapping_add(w);
        (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
    }
    vector([a, b, c, d])
}
pub(crate) fn sha1h(n: V) -> V {
    [(n[0] as u32).rotate_left(30) as u64, 0]
}
pub(crate) fn sha1su0(d: V, n: V, m: V) -> V {
    [d[1] ^ d[0] ^ m[0], n[0] ^ d[1] ^ m[1]]
}
pub(crate) fn sha1su1(d: V, n: V) -> V {
    let (d, n) = (words(d), words(n));
    let r = [d[0] ^ n[1], d[1] ^ n[2], d[2] ^ n[3], d[3]].map(|x| x.rotate_left(1));
    vector([r[0], r[1], r[2], r[3] ^ r[0].rotate_left(1)])
}

/// Four rounds on `abcd` and `efgh`: SHA256H wants the first, SHA256H2 the second.
pub(crate) fn sha256_rounds(abcd: V, efgh: V, m: V) -> (V, V) {
    let ([mut a, mut b, mut c, mut d], [mut e, mut f, mut g, mut h]) = (words(abcd), words(efgh));
    for w in words(m) {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let t = h.wrapping_add(s1).wrapping_add(choose(e, f, g)).wrapping_add(w);
        let u = t.wrapping_add(s0).wrapping_add(majority(a, b, c));
        (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t), c, b, a, u);
    }
    (vector([a, b, c, d]), vector([e, f, g, h]))
}
pub(crate) fn sha256su0(d: V, n: V) -> V {
    let (d, n) = (words(d), words(n));
    let next = [d[1], d[2], d[3], n[0]];
    vector(std::array::from_fn(|i| {
        let x = next[i];
        d[i].wrapping_add(x.rotate_right(7) ^ x.rotate_right(18) ^ x >> 3)
    }))
}
pub(crate) fn sha256su1(d: V, n: V, m: V) -> V {
    let (d, n, m) = (words(d), words(n), words(m));
    let s = |x: u32| x.rotate_right(17) ^ x.rotate_right(19) ^ x >> 10;
    let r0 = d[0].wrapping_add(n[1]).wrapping_add(s(m[2]));
    let r1 = d[1].wrapping_add(n[2]).wrapping_add(s(m[3]));
    vector([r0, r1, d[2].wrapping_add(n[3]).wrapping_add(s(r0)), d[3].wrapping_add(m[0]).wrapping_add(s(r1))])
}
