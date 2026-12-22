// The block JIT must be invisible: with it on, the machine retires the same instructions and
// reaches the same state as the interpreter. Build first:
//   cargo build -p subimago-web --target wasm32-unknown-unknown --release
// Needs `make baremetal` / `make linux` images for the tests that run guest code (skipped otherwise).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, existsSync } from 'node:fs';
import { Subimago } from '../web/machine.js';

const root = new URL('..', import.meta.url).pathname;
const target = process.env.WASM_TARGET ?? 'wasm32-unknown-unknown'; // or wasm64-unknown-unknown
const wasm = readFileSync(`${root}target/${target}/release/subimago_web.wasm`);
const file = (p) => (existsSync(root + p) ? readFileSync(root + p) : null);
const text = (b) => new TextDecoder().decode(b);

test('the module exports a growable function table and still needs no imports', async () => {
  const mod = await WebAssembly.compile(wasm);
  assert.deepEqual(WebAssembly.Module.imports(mod), []);
  const names = WebAssembly.Module.exports(mod).map((e) => e.name);
  for (const n of ['__indirect_function_table', 'sm_jit_slots', 'sm_jit_enable', 'sm_jit_outbox_ptr', 'sm_jit_ack', 'sm_jit_ld', 'sm_jit_st']) {
    assert.ok(names.includes(n), n);
  }
  const { instance } = await WebAssembly.instantiate(wasm, {});
  const t = instance.exports.__indirect_function_table;
  const wide = typeof t.length === 'bigint'; // wasm64: table64, indices are BigInt
  const before = BigInt(t.length);
  t.grow(wide ? 4n : 4);
  assert.equal(BigInt(t.length), before + 4n, 'table can grow (needs --growable-table)');
});

test('a hot bare-metal loop gives identical results with the JIT', async (t) => {
  const prog = file('image/cache/baremetal/bench.bin');
  if (!prog) return t.skip('run `make baremetal`');
  const run = async (jit) => {
    const sm = (await Subimago.load(wasm)).create({ ramMib: 16, sbi: false });
    if (jit) assert.ok(sm.enableJit());
    sm.loadFlat(prog);
    let r;
    for (let i = 0; i < 5000 && (r = sm.run(100_000)) === 'budget'; i++);
    return { r, instret: sm.instret, exit: sm.exitCode, state: sm.state(), jit: sm.jit?.installed };
  };
  const [a, b] = [await run(false), await run(true)];
  assert.equal(b.r, 'exit');
  assert.deepEqual({ ...b, jit: 0 }, { ...a, jit: 0 });
  assert.ok(b.jit > 0, 'something was compiled');
});

// A 32-bit instruction that straddles a page boundary cannot be decoded with its block (its second
// half is on another page), so it is run by the emulator; compiled code calls out for it and chains on.
test('page-straddling instructions give identical results with the JIT', async () => {
  const addi = (rd, rs1, imm) => ((imm & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13;
  const lui = (rd, imm) => (imm << 12) | (rd << 7) | 0x37;
  const sw = (rs2, rs1, imm) => (((imm >> 5) & 0x7f) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((imm & 0x1f) << 7) | 0x23;
  const blt = (rs1, rs2, off) => ((off >> 12) & 1) << 31 | ((off >> 5) & 0x3f) << 25 | (rs2 << 20) | (rs1 << 15) | (4 << 12) | ((off >> 1) & 0xf) << 8 | ((off >> 11) & 1) << 7 | 0x63;
  const jal = (rd, off) => ((off >> 20) & 1) << 31 | ((off >> 1) & 0x3ff) << 21 | ((off >> 11) & 1) << 20 | ((off >> 12) & 0xff) << 12 | (rd << 7) | 0x6f;
  const build = (words) => {
    // words: [[byte offset, word]...] in a 3-page image; offsets need only be 2-byte aligned
    const img = new Uint8Array(3 * 4096), dv = new DataView(img.buffer);
    for (const [off, w] of words) dv.setUint32(off, w >>> 0, true);
    return img;
  };
  const tail = (at) => [[at, lui(9, 0x100)], [at + 4, lui(10, 5)], [at + 8, addi(10, 10, 0x555)], [at + 12, sw(10, 9, 0)], [at + 16, jal(0, 0)]];
  const start = (to) => [[0, lui(8, 5)], [4, jal(0, to - 4)]]; // x8 = 20480 iterations
  const progs = {
    // an ordinary instruction straddles: ... 0xffa addi, 0xffe addi (straddles), 0x1002 addi, 0x1006 blt
    plain: build([...start(0xffa), [0xffa, addi(5, 5, 1)], [0xffe, addi(6, 6, 3)], [0x1002, addi(7, 7, 5)], [0x1006, blt(5, 8, 0xffa - 0x1006)], ...tail(0x100a)]),
    // the loop's own branch straddles, so the pc after it comes from the emulator
    branch: build([...start(0xff2), [0xff2, addi(5, 5, 1)], [0xff6, addi(6, 6, 3)], [0xffa, addi(7, 7, 5)], [0xffe, blt(5, 8, 0xff2 - 0xffe)], ...tail(0x1002)]),
  };
  const run = async (prog, jit) => {
    const sm = (await Subimago.load(wasm)).create({ ramMib: 16, sbi: false });
    if (jit) assert.ok(sm.enableJit());
    sm.loadFlat(prog);
    let r;
    for (let i = 0; i < 5000 && (r = sm.run(997)) === 'budget'; i++); // code is installed between slices
    return { r, instret: sm.instret, exit: sm.exitCode, state: sm.state(), jit: jit ? sm.stats().jitInstr : 0 };
  };
  for (const [name, prog] of Object.entries(progs)) {
    const [a, b] = [await run(prog, false), await run(prog, true)];
    assert.equal(a.r, 'exit', name);
    assert.equal(b.r, 'exit', name);
    assert.deepEqual({ ...b, jit: 0 }, { ...a, jit: 0 }, name);
    assert.ok(b.jit > 50_000, `${name}: ran compiled (${b.jit} instructions)`);
    assert.equal(b.state[7], BigInt(3 * 20480), 'x6 (state is pc, x0..x31) was bumped on every pass');
  }
});

test('Linux boots in lock step with and without the JIT', async (t) => {
  const kernel = file('image/cache/linux/Image'), initrd = file('image/cache/linux/initramfs.cpio.gz');
  if (!kernel || !initrd) return t.skip('run `make linux`');
  const make = async (jit) => {
    const sm = (await Subimago.load(wasm)).create({ ramMib: 256, sbi: true, fastForward: true });
    if (jit) {
      assert.ok(sm.enableJit());
      sm.x.sm_jit_threshold(40); // compile nearly everything: the harshest setting
    }
    sm.bootLinux(kernel, initrd, 'console=ttyS0');
    return sm;
  };
  const [a, b] = [await make(false), await make(true)];
  let outA = '', outB = '';
  // ~30M instructions: past the point where a taken branch ending a compiled prefix once went wrong.
  for (let s = 0; s < 3000; s++) {
    const ra = a.run(9973), rb = b.run(9973);
    outA += text(a.takeOutput());
    outB += text(b.takeOutput());
    const sa = a.state(), sb = b.state();
    const bad = sa.findIndex((v, i) => v !== sb[i]);
    assert.ok(bad < 0 && ra === rb, `diverged in slice ${s} (field ${bad}: pc, x0..x31, instret)`);
  }
  assert.equal(outA, outB);
  assert.ok(b.jit.installed > 1000, `compiled ${b.jit.installed} blocks`);
});

// Harts take turns on one thread, so the run is deterministic and the JIT can be checked the same way.
test('Linux brings up four harts in lock step with and without the JIT', async (t) => {
  const kernel = file('image/cache/linux/Image'), initrd = file('image/cache/linux/initramfs.cpio.gz');
  if (!kernel || !initrd) return t.skip('run `make linux`');
  const make = async (jit) => {
    const sm = (await Subimago.load(wasm)).create({ ramMib: 256, sbi: true, fastForward: true, harts: 4 });
    if (jit) {
      assert.ok(sm.enableJit());
      sm.x.sm_jit_threshold(40);
    }
    sm.bootLinux(kernel, initrd, 'console=ttyS0 earlycon=sbi');
    return sm;
  };
  const [a, b] = [await make(false), await make(true)];
  let outA = '', outB = '';
  for (let s = 0; s < 6000; s++) {
    const ra = a.run(9973), rb = b.run(9973);
    outA += text(a.takeOutput());
    outB += text(b.takeOutput());
    const sa = a.state(), sb = b.state();
    const bad = sa.findIndex((v, i) => v !== sb[i]);
    assert.ok(bad < 0 && ra === rb, `diverged in slice ${s} (field ${bad}: pc, x0..x31, instret)`);
  }
  assert.equal(outA, outB);
  assert.match(outA, /smp: Brought up 1 node, 4 CPUs/);
  assert.ok(b.jit.installed > 500, `compiled ${b.jit.installed} blocks`);
});
