// Cores at once, each on a Worker of its own (docs/SMP.md). Needs subimago-mt.wasm or subimago-mt64.wasm, the builds
// with shared memory, and a page that may share memory (cross-origin isolated: see the headers in examples/demo/serve.py).
// The machine's own Worker keeps the devices, the console and the network, and calls run() as ever.
import { Subimago } from './emulator.js';

const STACK = 2 << 20;

/** Load the module on memory that core Workers can share. */
export async function loadShared(wasm, wide = false) {
  const module = await WebAssembly.compile(wasm);
  // The maximum is the module's: 4 GiB, or 16 GiB with 64-bit addresses.
  const memory = new WebAssembly.Memory(wide ? { address: 'i64', initial: 256n, maximum: 262144n, shared: true } : { initial: 256, maximum: 65536, shared: true });
  const sm = await Subimago.load(module, { env: { memory } });
  sm.raw.__wasm_init_tls(tlsBlock(sm));
  return { sm, module, memory };
}

// An address as the module takes it: a BigInt, or an i32, which is negative above 2 GiB.
const address = (sm, n) => (sm.bits === 64 ? BigInt(n) : n | 0);
const alignUp = (n, to) => Math.ceil(n / to) * to;

function tlsBlock(sm) {
  const size = Number(sm.raw.__tls_size.value), align = Number(sm.raw.__tls_align.value);
  return address(sm, alignUp(sm.x.sm_alloc(size + align), align));
}

/** The stack and the thread-local storage that another instance on the same memory needs. */
export function coreMemory(sm) {
  return { stack: address(sm, alignUp(sm.x.sm_alloc(STACK), 16) + STACK - 16), tls: tlsBlock(sm) };
}

/** Start a Worker for every core; resolves when all are up, and run() must wait for that: it blocks this Worker, and a
 *  browser needs it free to start others. Call after bootLinux. `jit`: { installed, bytes, installMs }, kept up to date. */
export async function startCores({ sm, module, memory }, { jit, onerror }) {
  const n = sm._check(sm.x.sm_mt_prepare());
  const seen = Array(n).fill(null);
  await Promise.all(Array.from({ length: n }, (_, h) => new Promise((ready, failed) => {
    const w = new Worker(new URL('./core-worker.js', import.meta.url), { type: 'module' });
    w.onerror = (e) => {
      const message = `core ${h}: ${e.message || 'its worker failed'}`;
      failed(new Error(message));
      onerror(message);
    };
    w.onmessage = ({ data }) => {
      ready();
      seen[h] = data;
      if (jit) for (const k of ['installed', 'bytes', 'installMs']) jit[k] = seen.reduce((sum, s) => sum + (s?.[k] ?? 0), 0);
    };
    w.postMessage({ module, memory, h, ...coreMemory(sm), jit: !!jit });
  })));
}
