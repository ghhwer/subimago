// Cores at once, each on a Worker of its own (docs/SMP.md).

const STACK = 2 << 20;

/** The stack and the thread-local storage that another instance on the same memory needs. */
export function coreMemory(sm) {
  return { stack: sm.address(Math.ceil(sm.x.sm_alloc(STACK) / 16) * 16 + STACK - 16), tls: sm.tlsBlock() };
}

/** Start a Worker for every core; resolves when all are up, and run() must wait for that: it blocks this Worker, and a
 *  browser needs it free to start others. Call after bootLinux. `jit`: { installed, bytes, installMs }, kept up to date. */
export async function startCores(sm, { jit, onerror }) {
  const { module, raw: { memory } } = sm;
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
