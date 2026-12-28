// Cores at once, each on a Worker of its own (docs/SMP.md). Needs subimago-mt.wasm, the build with shared
// memory, and a page that may share memory (cross-origin isolated: see the headers in examples/demo/serve.py).
// The machine's own Worker keeps the devices, the console and the network, and calls run() as ever.
import { Subimago } from './emulator.js';

const STACK = 2 << 20;

/** What the module reads the time with. All Workers of a page count from the same moment. */
export const clock_ms = () => performance.timeOrigin + performance.now();

/** Load the module on memory that core Workers can share. */
export async function loadShared(wasm) {
  const module = await WebAssembly.compile(wasm);
  const memory = new WebAssembly.Memory({ initial: 256, maximum: 65536, shared: true }); // the maximum is the module's: 4 GiB
  const sm = await Subimago.load(module, { env: { memory, clock_ms } });
  sm.raw.__wasm_init_tls(tlsBlock(sm));
  return { sm, module, memory };
}

function tlsBlock(sm) {
  const align = sm.raw.__tls_align.value;
  return (sm.x.sm_alloc(sm.raw.__tls_size.value + align) + align - 1) & -align; // negative above 2 GiB, as wasm's i32 has it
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
    w.postMessage({ module, memory, h, stack: (sm.x.sm_alloc(STACK) + STACK) & -16, tls: tlsBlock(sm), jit: !!jit });
  })));
}
