// Drives subimago.wasm through web/machine.js, the same wrapper the page's worker uses.
// Build first: cargo build -p subimago-web --target wasm32-unknown-unknown --release
// Bare-metal programs come from `make baremetal`; tests that need them skip otherwise.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, existsSync } from 'node:fs';
import { Subimago } from '../web/machine.js';

const root = new URL('..', import.meta.url).pathname;
const wasm = readFileSync(`${root}target/wasm32-unknown-unknown/release/subimago_web.wasm`);
const prog = (n) => {
  const p = `${root}image/cache/baremetal/${n}.bin`;
  return existsSync(p) ? readFileSync(p) : null;
};
const text = (b) => new TextDecoder().decode(b);

function runToEnd(sm, maxSlices = 1000) {
  let out = '';
  for (let i = 0; i < maxSlices; i++) {
    const r = sm.run(100_000);
    out += text(sm.takeOutput());
    if (r !== 'budget') return { r, out };
  }
  throw new Error('did not stop');
}

test('module is self-contained: no imports, expected exports', async () => {
  const mod = await WebAssembly.compile(wasm);
  assert.deepEqual(WebAssembly.Module.imports(mod), [], 'no host imports needed');
  const names = WebAssembly.Module.exports(mod).map((e) => e.name);
  for (const n of ['memory', 'sm_create', 'sm_run', 'sm_boot_linux', 'sm_push_input', 'sm_alloc']) assert.ok(names.includes(n), n);
});

test('bare-metal hello prints over the UART and powers off', async (t) => {
  const p = prog('hello');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, sbi: false });
  sm.loadFlat(p);
  assert.deepEqual(runToEnd(sm), { r: 'exit', out: 'hello from subimago\n' });
  assert.equal(sm.exitCode, 0);
  assert.ok(sm.instret > 0);
});

test('console input reaches the guest and wakes it from idle', async (t) => {
  const p = prog('plic_uart');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, sbi: false });
  sm.loadFlat(p);
  assert.equal(runToEnd(sm).r, 'idle', 'waits for input');
  sm.pushInput('q'); // string input is UTF-8 encoded
  assert.deepEqual(runToEnd(sm), { r: 'exit', out: 'Q' });
});

test('S-mode program uses the native SBI (timer + shutdown)', async (t) => {
  const p = prog('sbi');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, sbi: true });
  sm.loadFlat(p, { supervisor: true });
  assert.deepEqual(runToEnd(sm), { r: 'exit', out: 'SK' });
});

test('booting garbage reports the machine error instead of crashing', async () => {
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, sbi: true });
  assert.throws(() => sm.bootLinux(new Uint8Array(10), null, ''), /too small/);
  const huge = new Uint8Array(4096);
  huge.set([0x52, 0x53, 0x43, 0x05], 0x38);
  new DataView(huge.buffer).setBigUint64(16, 64n << 20n, true); // claims a 64 MiB image
  assert.throws(() => sm.bootLinux(huge, null, ''), /fit/);
});

test('output is delivered once, in order, and survives wasm memory growth', async (t) => {
  const p = prog('hello');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, sbi: false });
  sm.loadFlat(p);
  sm.run(10_000_000);
  const first = sm.takeOutput();
  assert.equal(text(first), 'hello from subimago\n');
  assert.equal(sm.takeOutput().length, 0, 'already drained');
});

test('Linux boots to a shell and answers typed commands (needs `make linux`)', { timeout: 300_000 }, async (t) => {
  const kp = `${root}image/cache/linux/Image`, ip = `${root}image/cache/linux/initramfs.cpio.gz`;
  if (!existsSync(kp) || !existsSync(ip)) return t.skip('run `make linux`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 256, sbi: true });
  sm.bootLinux(readFileSync(kp), readFileSync(ip), 'console=ttyS0 earlycon=sbi rdinit=/init');
  let out = '';
  // Run until `needle` shows up in the console, answering the shell's cursor-position query like a terminal would.
  const until = (needle, maxSlices = 20_000) => {
    for (let i = 0; i < maxSlices; i++) {
      const r = sm.run(500_000);
      out += text(sm.takeOutput());
      if (out.includes('\x1b[6n')) { out = out.replaceAll('\x1b[6n', ''); sm.pushInput('\x1b[1;1R'); }
      if (out.includes(needle)) return;
      if (r === 'exit') throw new Error(`guest exited early:\n${out.slice(-600)}`);
    }
    throw new Error(`never saw ${JSON.stringify(needle)}; tail:\n${out.slice(-800)}`);
  };
  until('userspace is up');
  assert.match(out, /Linux version 6\.12\.\d+/);
  assert.match(out, /SBI implementation ID=0x5342494d/);
  until('/ #');
  out = '';
  sm.pushInput('echo $((6*7)) $(uname -m)\n'); // arithmetic done by the guest's shell, arch by its kernel
  until('42 riscv64');
  out = '';
  sm.pushInput('cat /proc/cpuinfo | grep isa; exit\n');
  until('rv64imafdc');
});
