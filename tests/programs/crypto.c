// The AES, SHA-1, SHA-256 and PMULL instructions, against plain C written from the standards (FIPS 197 and 180-4)
// on many inputs, and against published examples. The exit code is the number of the check that failed.
#include <arm_neon.h>

typedef unsigned char u8;
typedef unsigned int u32;
typedef unsigned long u64;
typedef union { u8 b[16]; u32 w[4]; u64 d[2]; uint8x16_t v; uint32x4_t s; } V;

void exit(int);

static u64 seed = 88172645463325252;
static u64 next(void) { seed ^= seed << 13; seed ^= seed >> 7; return seed ^= seed << 17; }
static V some(void) { V r; r.d[0] = next(); r.d[1] = next(); return r; }
static void same(int check, V a, V b) { if (a.d[0] != b.d[0] || a.d[1] != b.d[1]) exit(check); }

// AES
static u8 times(u8 a, u8 b) {
  u8 r = 0;
  for (int i = 0; i < 8; i++) { if (b >> i & 1) r ^= a; a = a << 1 ^ (a & 0x80 ? 0x1b : 0); }
  return r;
}
static u8 sub_table[256], inv_table[256];
static void tables(void) {
  for (int x = 0; x < 256; x++) {
    int inv = 0, r = 0;
    for (int y = 1; y < 256; y++) if (times(x, y) == 1) inv = y;
    for (int i = 0; i < 8; i++)
      r |= ((inv >> i ^ inv >> (i + 4) % 8 ^ inv >> (i + 5) % 8 ^ inv >> (i + 6) % 8 ^ inv >> (i + 7) % 8 ^ 0x63 >> i) & 1) << i;
    sub_table[x] = r;
    inv_table[r] = x;
  }
}
static V sub_shift(V a, V k, int inverse) {
  V r;
  for (int row = 0; row < 4; row++)
    for (int col = 0; col < 4; col++) {
      int from = inverse ? (col + 4 - row) % 4 : (col + row) % 4;
      u8 x = a.b[4 * from + row] ^ k.b[4 * from + row];
      r.b[4 * col + row] = inverse ? inv_table[x] : sub_table[x];
    }
  return r;
}
static V mix(V a, const u8 *m) {
  V r;
  for (int col = 0; col < 4; col++)
    for (int row = 0; row < 4; row++) {
      u8 x = 0;
      for (int k = 0; k < 4; k++) x ^= times(a.b[4 * col + k], m[(k - row) & 3]);
      r.b[4 * col + row] = x;
    }
  return r;
}

// SHA
static u32 rol(u32 x, int n) { return x << n | x >> (32 - n); }
static u32 ror(u32 x, int n) { return rol(x, 32 - n); }
static u32 ch(u32 x, u32 y, u32 z) { return (x & y) ^ (~x & z); }
static u32 maj(u32 x, u32 y, u32 z) { return (x & y) ^ (x & z) ^ (y & z); }
static V sha1_c(int op, V d, u32 e, V w) {
  for (int i = 0; i < 4; i++) {
    u32 f = op == 0 ? ch(d.w[1], d.w[2], d.w[3]) : op == 1 ? d.w[1] ^ d.w[2] ^ d.w[3] : maj(d.w[1], d.w[2], d.w[3]);
    u32 t = rol(d.w[0], 5) + f + e + w.w[i];
    e = d.w[3]; d.w[3] = d.w[2]; d.w[2] = rol(d.w[1], 30); d.w[1] = d.w[0]; d.w[0] = t;
  }
  return d;
}
static void sha256_c(V *x, V *y, V w) {
  for (int i = 0; i < 4; i++) {
    u32 a = x->w[0], e = y->w[0];
    u32 t1 = y->w[3] + (ror(e, 6) ^ ror(e, 11) ^ ror(e, 25)) + ch(e, y->w[1], y->w[2]) + w.w[i];
    u32 t2 = (ror(a, 2) ^ ror(a, 13) ^ ror(a, 22)) + maj(a, x->w[1], x->w[2]);
    y->w[3] = y->w[2]; y->w[2] = y->w[1]; y->w[1] = e; y->w[0] = x->w[3] + t1;
    x->w[3] = x->w[2]; x->w[2] = x->w[1]; x->w[1] = a; x->w[0] = t1 + t2;
  }
}
static u32 s0(u32 x) { return ror(x, 7) ^ ror(x, 18) ^ x >> 3; }
static u32 s1(u32 x) { return ror(x, 17) ^ ror(x, 19) ^ x >> 10; }

static void against_reference(void) {
  static const u8 forward[4] = {2, 3, 1, 1}, backward[4] = {14, 11, 13, 9};
  for (int n = 0; n < 400; n++) {
    V a = some(), b = some(), c = some(), r, e;
    r.v = vaeseq_u8(a.v, b.v); same(1, r, sub_shift(a, b, 0));
    r.v = vaesdq_u8(a.v, b.v); same(2, r, sub_shift(a, b, 1));
    r.v = vaesmcq_u8(a.v); same(3, r, mix(a, forward));
    r.v = vaesimcq_u8(a.v); same(4, r, mix(a, backward));

    e.d[0] = e.d[1] = 0;
    for (int i = 0; i < 64; i++) if (b.d[0] >> i & 1) { e.d[0] ^= a.d[0] << i; if (i) e.d[1] ^= a.d[0] >> (64 - i); }
    r.v = vreinterpretq_u8_p128(vmull_p64(a.d[0], b.d[0])); same(5, r, e);
    e.d[0] = e.d[1] = 0;
    for (int i = 0; i < 64; i++) if (b.d[1] >> i & 1) { e.d[0] ^= a.d[1] << i; if (i) e.d[1] ^= a.d[1] >> (64 - i); }
    r.v = vreinterpretq_u8_p128(vmull_high_p64(vreinterpretq_p64_u8(a.v), vreinterpretq_p64_u8(b.v))); same(6, r, e);

    r.s = vsha1cq_u32(a.s, b.w[0], c.s); same(7, r, sha1_c(0, a, b.w[0], c));
    r.s = vsha1pq_u32(a.s, b.w[0], c.s); same(8, r, sha1_c(1, a, b.w[0], c));
    r.s = vsha1mq_u32(a.s, b.w[0], c.s); same(9, r, sha1_c(2, a, b.w[0], c));
    // The rest of the register must be cleared, which the intrinsic does not show.
    r = a;
    asm("sha1h %s0, %s0" : "+w"(r.v));
    e.d[0] = rol(a.w[0], 30); e.d[1] = 0; same(10, r, e);
    // Message schedules, as the pairs of instructions that make them: 16 words in, the next 4 out.
    V m[4] = {a, b, c, some()};
    u32 w[20];
    for (int i = 0; i < 16; i++) w[i] = m[i / 4].w[i % 4];
    for (int i = 16; i < 20; i++) w[i] = rol(w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16], 1);
    for (int i = 0; i < 4; i++) e.w[i] = w[16 + i];
    r.s = vsha1su1q_u32(vsha1su0q_u32(m[0].s, m[1].s, m[2].s), m[3].s); same(11, r, e);
    for (int i = 16; i < 20; i++) w[i] = s1(w[i - 2]) + w[i - 7] + s0(w[i - 15]) + w[i - 16];
    for (int i = 0; i < 4; i++) e.w[i] = w[16 + i];
    r.s = vsha256su1q_u32(vsha256su0q_u32(m[0].s, m[1].s), m[2].s, m[3].s); same(12, r, e);

    V x = a, y = b;
    sha256_c(&x, &y, c);
    r.s = vsha256hq_u32(a.s, b.s, c.s); same(13, r, x);
    r.s = vsha256h2q_u32(b.s, a.s, c.s); same(14, r, y);
  }
}

// FIPS 197, appendix C.1.
static void aes128(void) {
  V key, text, want = {.b = {0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5, 0x5a}};
  V k[11], s;
  for (int i = 0; i < 16; i++) { key.b[i] = i; text.b[i] = i * 0x11; }
  k[0] = key;
  for (int r = 1, rcon = 1; r < 11; r++, rcon = times(rcon, 2)) {
    u32 t = ror(k[r - 1].w[3], 8), x = 0;
    for (int i = 0; i < 4; i++) x |= (u32)sub_table[t >> 8 * i & 255] << 8 * i;
    x ^= rcon;
    for (int i = 0; i < 4; i++) k[r].w[i] = x ^= k[r - 1].w[i];
  }
  s = text;
  for (int r = 0; r < 9; r++) s.v = vaesmcq_u8(vaeseq_u8(s.v, k[r].v));
  s.v = veorq_u8(vaeseq_u8(s.v, k[9].v), k[10].v);
  same(15, s, want);
  s.v = vaesdq_u8(s.v, k[10].v);
  for (int r = 9; r > 0; r--) s.v = vaesdq_u8(vaesimcq_u8(s.v), vaesimcq_u8(k[r].v));
  s.v = veorq_u8(s.v, k[0].v);
  same(16, s, text);
}

// FIPS 180: the hash of "abc".
static void sha256(void) {
  static const u32 K[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2};
  V x = {.w = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a}}, y = {.w = {0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19}};
  V x0 = x, y0 = y, m[4] = {{.w = {0x61626380}}, {.w = {0}}, {.w = {0}}, {.w = {0, 0, 0, 24}}};
  for (int i = 0; i < 16; i++) {
    uint32x4_t wk = vaddq_u32(m[i & 3].s, vld1q_u32(K + 4 * i)), t = x.s;
    x.s = vsha256hq_u32(x.s, y.s, wk);
    y.s = vsha256h2q_u32(y.s, t, wk);
    m[i & 3].s = vsha256su1q_u32(vsha256su0q_u32(m[i & 3].s, m[i + 1 & 3].s), m[i + 2 & 3].s, m[i + 3 & 3].s);
  }
  x.s = vaddq_u32(x.s, x0.s);
  y.s = vaddq_u32(y.s, y0.s);
  same(17, x, (V){.w = {0xba7816bf, 0x8f01cfea, 0x414140de, 0x5dae2223}});
  same(18, y, (V){.w = {0xb00361a3, 0x96177a9c, 0xb410ff61, 0xf20015ad}});
}

static void sha1(void) {
  static const u32 K[4] = {0x5a827999, 0x6ed9eba1, 0x8f1bbcdc, 0xca62c1d6};
  V x = {.w = {0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476}}, x0 = x;
  V m[4] = {{.w = {0x61626380}}, {.w = {0}}, {.w = {0}}, {.w = {0, 0, 0, 24}}};
  u32 e = 0xc3d2e1f0;
  for (int i = 0; i < 20; i++) {
    uint32x4_t wk = vaddq_u32(m[i & 3].s, vdupq_n_u32(K[i / 5]));
    u32 next_e = vsha1h_u32(x.w[0]);
    x.s = i < 5 ? vsha1cq_u32(x.s, e, wk) : i >= 10 && i < 15 ? vsha1mq_u32(x.s, e, wk) : vsha1pq_u32(x.s, e, wk);
    e = next_e;
    m[i & 3].s = vsha1su1q_u32(vsha1su0q_u32(m[i & 3].s, m[i + 1 & 3].s, m[i + 2 & 3].s), m[i + 3 & 3].s);
  }
  x.s = vaddq_u32(x.s, x0.s);
  same(19, x, (V){.w = {0xa9993e36, 0x4706816a, 0xba3e2571, 0x7850c26c}});
  if (e + 0xc3d2e1f0 != 0x9cd0d89d) exit(20);
}

// LD1 and ST1 of one to four registers, which such loops read and write with: every size, across a page boundary too.
#define MOVE(regs, bytes) \
  for (int n = 0; n < 40; n++) { \
    u8 *from = page + 4096 - 32 + n, *to = page + 8192 - 40 + n, *f = from, *t = to; \
    for (int i = 0; i < 80; i++) { page[4096 - 40 + i + n % 8] = next(); to[i] = 0x55; } \
    asm("ld1 {" regs "}, [%0], %2\n st1 {" regs "}, [%1], #" #bytes : "+r"(f), "+r"(t) : "r"(n * 3L) : "v0", "v1", "v2", "v3", "v30", "v31", "memory"); \
    if (f != from + n * 3 || t != to + bytes) exit(22); \
    for (int i = 0; i < 80; i++) if (to[i] != (i < bytes ? from[i] : 0x55)) exit(23); \
  }
static u8 page[3 * 4096] __attribute__((aligned(4096)));
static void moves(void) {
  MOVE("v0.16b", 16)
  MOVE("v0.16b, v1.16b", 32)
  MOVE("v30.16b, v31.16b, v0.16b", 48)
  MOVE("v0.2d, v1.2d, v2.2d, v3.2d", 64)
  MOVE("v0.8b", 8)
  MOVE("v0.8b, v1.8b", 16)
  MOVE("v31.8b, v0.8b, v1.8b", 24)
  MOVE("v0.1d, v1.1d, v2.1d, v3.1d", 32)
  V all = some(), r = all;
  asm("ld1 {%0.8b}, [%1]" : "+w"(r.v) : "r"(&all));
  if (r.d[0] != all.d[0] || r.d[1]) exit(24);
}

int main(void) {
  u64 isar0;
  asm("mrs %0, id_aa64isar0_el1" : "=r"(isar0));
  if ((isar0 & 0xfff0) != 0x1120) exit(21);
  tables();
  against_reference();
  aes128();
  sha256();
  sha1();
  moves();
  return 0;
}
