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
