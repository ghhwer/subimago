// Spike: the wasm module built with threads (shared memory, +atomics) booting Linux with a Worker
// per core. The main thread is the device thread, as the page's emulator Worker would be.
//
//   make web-threads
//   node scripts/threads-wasm.mjs [--cores 4] [--jit] [--script FILE] [--real-time] [--flat BIN] [--threshold N]
//
// --flat: run a bare-metal program instead of Linux, and say what it printed and how it ended.
// --real-time: wait while the guest sleeps, and say how long it was from one line `CLOCK seconds` to the next, here and there.
import { Worker, isMainThread, workerData, parentPort } from 'node:worker_threads';
import { readFileSync, writeSync } from 'node:fs';
import { setTimeout as wait } from 'node:timers/promises';
import { Subimago, TICKS_PER_MS, clock_ms } from '../sdk/emulator.js';

const root = new URL('..', import.meta.url).pathname;
const WASM = process.env.THREADS_WASM ?? `${root}target/wasm-mt/wasm32-unknown-unknown/release/subimago_web.wasm`;
const GUEST = process.env.GUEST ?? `${root}image/cache/linux`;
const STACK = 2 << 20;
const big = (n) => BigInt(n);

/** Give an instance its own TLS block and (if it is not the first) its own stack. */
function setupThread(x, alloc, stack) {
  const align = x.__tls_align.value, size = x.__tls_size.value;
  const raw = alloc(size + align);
  const base = (raw + align - 1) & ~(align - 1);
  if (stack) x.__stack_pointer.value = stack;
  x.__wasm_init_tls(base);
}

if (!isMainThread) {
  // ---- a core
  const { module, memory, h, stack, tls, jit, threshold } = workerData;
  const inst = new WebAssembly.Instance(module, { env: { memory, clock_ms } });
  const x = inst.exports;
  x.__stack_pointer.value = stack;
  x.__wasm_init_tls(tls);
  if (x.sm_mt_core_new(big(h)) !== 0n) throw new Error('no shared state');
  let installed = 0;
  let table, base, ix;
  if (jit) {
    table = x.__indirect_function_table;
    ix = (n) => n;
    base = table.grow(Number(x.sm_jit_slots()));
    x.sm_mt_jit_enable(big(base), 1n);
    if (threshold) x.sm_mt_jit_threshold(big(threshold));
  }
  const env = jit && { env: { memory, ld: x.sm_jit_ld, st: x.sm_jit_st, fp: x.sm_jit_fp, step: x.sm_jit_step, lookup: x.sm_jit_lookup, table } };
  const mem = () => new Uint8Array(memory.buffer);
  parentPort.postMessage({ ready: h });
  let slices = 0;
  for (;;) {
    if (Number(x.sm_mt_core_slice()) === 0) break;
    if (++slices % 20000 === 0) if (process.env.STATS) writeSync(2, `core ${h}: ${(Number(x.sm_mt_core_instret()) / 1e6).toFixed(0)}M instr, ${installed} blocks\n`);
    if (jit) {
      const n = Number(x.sm_mt_jit_outbox_len());
      if (n) {
        const p = Number(x.sm_mt_jit_outbox_ptr());
        const box = mem().slice(p, p + n);
        const dv = new DataView(box.buffer);
        for (let o = 0; o < n; ) {
          const idx = dv.getUint32(o, true), len = dv.getUint32(o + 4, true);
          const mod = new WebAssembly.Module(box.subarray(o + 8, o + 8 + len));
          table.set(base + idx, new WebAssembly.Instance(mod, env).exports.f);
          installed++;
          o += 8 + len;
        }
        x.sm_mt_jit_ack();
      }
    }
  }
  parentPort.postMessage({ done: h, instret: Number(x.sm_mt_core_instret()), installed });
} else {
  // ---- the device thread
  const args = process.argv.slice(2);
  const opt = (k, d) => { const i = args.indexOf(`--${k}`); return i < 0 ? d : args[i + 1]; };
  const cores = +opt('cores', 4), jit = args.includes('--jit'), script = opt('script', null), threshold = +opt('threshold', 0), realTime = args.includes('--real-time'), flat = opt('flat', null);
  const bytes = readFileSync(WASM);
  const module = await WebAssembly.compile(bytes);
  const memory = new WebAssembly.Memory({ initial: 256, maximum: 16384, shared: true });
  const sm = await Subimago.load(bytes, { env: { memory } });
  const alloc = (n) => sm.x.sm_alloc(n);
  setupThread(sm.raw, alloc, 0);
  sm.create({ ramMib: 256, firmware: true, fastForward: !realTime, cores });
  if (flat) sm.loadFlat(readFileSync(flat));
  else sm.bootLinux(readFileSync(`${GUEST}/Image`), readFileSync(`${GUEST}/initramfs.cpio.gz`), 'console=ttyS0 quiet');
  const n = Number(sm.x.sm_mt_prepare());
  if (n !== cores) throw new Error(`prepared ${n} cores`);
  const workers = [];
  for (let h = 0; h < cores; h++) {
    const stack = alloc(STACK) + STACK;
    const tlsRaw = alloc(sm.raw.__tls_size.value + sm.raw.__tls_align.value);
    const align = sm.raw.__tls_align.value;
    const tls = (tlsRaw + align - 1) & ~(align - 1);
    const w = new Worker(new URL(import.meta.url), { workerData: { module, memory, h, stack, tls, jit, threshold } });
    w.on('error', (e) => { console.error(`core ${h}:`, e); process.exit(1); });
    w.on('message', (m) => { if (m.done === undefined && m.installed !== undefined && process.env.STATS) console.error(`core ${m.h}: ${(m.instret / 1e6).toFixed(0)}M instr, ${m.installed} blocks`); if (m.done !== undefined) console.error(`core ${m.done}: ${(m.instret / 1e6).toFixed(0)}M instr, ${m.installed} blocks compiled`); });
    workers.push(w);
  }
  const dec = new TextDecoder();
  if (flat) {
    let said = '', r;
    const began = performance.now();
    do {
      r = sm.run(2_000_000);
      said += dec.decode(sm.takeOutput(), { stream: true });
      if (r === 'sleep') sm.skipTime(sm.sleepTicks);
    } while (r !== 'exit' && performance.now() - began < 60_000);
    console.log(`${r} ${r === 'exit' ? sm.exitCode : ''} ${said}`);
    process.exit(0);
  }
  // Drive the console.
  let out = '', sent = false, t0 = 0;
  const began = performance.now(), clocks = [];
  const ending = process.env.END ?? 'MARKE1';
  const cmds = script ? readFileSync(script, 'utf8') : 'cat /proc/cpuinfo | grep -c processor; echo MARKE$((1))\n';
  for (;;) {
    const r = sm.run(2_000_000);
    const o = dec.decode(sm.takeOutput(), { stream: true });
    if (o) { out += o; if (process.env.VERBOSE) process.stderr.write(o); }
    if (realTime) for (const [, s] of [...out.matchAll(/^CLOCK ([\d.]+)\r?\n/gm)].slice(clocks.length)) clocks.push([performance.now() / 1000, Number(s)]);
    if (!sent && /userspace is up/.test(out)) { sent = true; console.error(`booted in ${((performance.now() - began) / 1000).toFixed(1)} s`); sm.pushInput(cmds); t0 = performance.now(); }
    if (sent && out.includes('MARKB1') && !t0b) var t0b = performance.now();
    if (sent && out.includes(ending)) break;
    if (r === 'exit' || r === 'reboot') break;
    if (r === 'sleep') { if (realTime) await wait(sm.sleepTicks / TICKS_PER_MS); else sm.skipTime(sm.sleepTicks); }
    if (performance.now() - began > 600_000) { console.error('timeout'); break; }
  }
  const end = performance.now();
  clocks.slice(1).forEach(([here, there], i) => console.log(`took ${(here - clocks[i][0]).toFixed(2)} s here, ${(there - clocks[i][1]).toFixed(2)} s there`));
  console.log(out.split('\n').filter((l) => /^\d+\s*$|MARK|processor/.test(l.trim())).slice(-6).join('\n'));
  console.error(`cores=${cores} jit=${jit}: ${(((typeof t0b !== 'undefined' ? t0b : t0)) ? (end - (typeof t0b !== 'undefined' ? t0b : t0)) / 1000 : NaN).toFixed(2)} s from the script's start to its end; ${sm.instret / 1e6 | 0}M instr in total`);
  process.exit(0);
}
