// The self-checking programs of scripts/build-programs.sh (GCC's C torture and NEON intrinsics tests) with the
// JIT compiling nearly everything. crates/machine/tests/torture.rs runs them in the interpreter.
// WASM picks the module, ONLY the programs whose names contain it.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';
import { availableParallelism } from 'node:os';
import { Worker, isMainThread, parentPort, workerData } from 'node:worker_threads';
import { Subimago } from '../sdk/emulator.js';

const root = new URL('..', import.meta.url).pathname;
const target = process.env.WASM_TARGET ?? 'wasm32-unknown-unknown'; // or wasm64-unknown-unknown
const wasm = process.env.WASM ?? `${root}target/${target}/release/subimago_web.wasm`;
const dir = `${root}image/cache/tests/bin/`;
const SKIP = /^neon-O[02]-(vdot-exec|vrecpe)\.bin$/; // see torture.rs

if (!isMainThread) {
  const bytes = readFileSync(wasm), failed = [];
  let compiled = 0, instr = 0, jitInstr = 0, made = 0;
  // Thousands of machines, one after another: V8 is slow to collect their shared memories, so ask it to.
  setFlagsFromString('--expose-gc');
  const gc = runInNewContext('gc');
  for (const f of workerData) {
    if (++made % 5 === 0) { gc(); await new Promise((r) => setImmediate(r)); }
    let r = 'trap', sm;
    try {
      sm = (await Subimago.load(bytes)).create({ ramMib: 16, firmware: false });
      sm.enableJit();
      sm.x.sm_jit_threshold(2);
      sm.loadFlat(readFileSync(dir + f));
      // Short slices first: code is installed between them.
      for (let i = 0; i < 4000; i++) if ((r = sm.run(i < 200 ? 1000 : 100_000)) !== 'budget') break;
    } catch (e) {
      r = String(e);
    }
    if (r !== 'exit' || sm.exitCode !== 0) failed.push(`${f}: ${r} ${sm?.exitCode} ${new TextDecoder().decode(sm?.takeOutput()).slice(-100)}`);
    else (compiled += sm.jit.installed, instr += sm.instret, jitInstr += sm.stats().jitInstr);
  }
  parentPort.postMessage({ failed, compiled, instr, jitInstr });
} else {
  const skip = [wasm, dir].filter((f) => !existsSync(f)).map((f) => `no ${f}`)[0] ?? false;
  test('GCC torture and NEON programs pass with the JIT', { skip }, async () => {
    const files = readdirSync(dir).filter((f) => f.includes(process.env.ONLY ?? '') && !SKIP.test(f));
    const n = Math.min(6, availableParallelism());
    const all = await Promise.all(Array.from({ length: n }, (_, k) => new Promise((ok, bad) => {
      new Worker(new URL(import.meta.url), { workerData: files.filter((_, i) => i % n === k) }).on('message', ok).on('error', bad);
    })));
    const sum = (k) => all.reduce((a, r) => a + r[k], 0), failed = all.flatMap((r) => r.failed);
    console.log(`${files.length} programs, ${failed.length} failed, ${sum('compiled')} regions, ${(100 * sum('jitInstr') / sum('instr')).toFixed(0)}% of instructions compiled`);
    assert.deepEqual(failed.slice(0, 40), []);
  });
}
