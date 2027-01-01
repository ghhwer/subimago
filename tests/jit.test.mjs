// Linux boots in lock step with and without the JIT: the same registers, flags, vectors, system registers and
// memory after every turn. Needs `make linux`. WASM or WASM_TARGET picks the module, LOCKSTEP_M how many
// million instructions to compare.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { Subimago } from '../sdk/emulator.js';

const root = new URL('..', import.meta.url).pathname;
const L = `${root}image/cache/linux/`;
const target = process.env.WASM_TARGET ?? 'wasm32-unknown-unknown'; // or wasm64-unknown-unknown
const wasm = process.env.WASM ?? `${root}target/${target}/release/subimago_web.wasm`;
const missing = [wasm, `${L}Image`, `${L}initramfs.cpio.gz`].find((f) => !existsSync(f));
const skip = missing && `no ${missing}`;
const names = [...Array.from({ length: 31 }, (_, i) => `x${i}`), 'sp', 'pc', 'pstate', ...Array.from({ length: 64 }, (_, i) => `v${i >> 1}.d${i & 1}`),
  'sp_el0', 'sp_el1', 'tpidr_el0', 'tpidrro_el0', 'tpidr_el1', 'fpcr', 'fpsr', 'sctlr', 'ttbr0', 'ttbr1', 'tcr', 'mair', 'vbar', 'esr', 'far', 'elr', 'spsr', 'cpacr', 'contextidr', 'par', 'cntv_ctl', 'cntv_cval', 'retired'];

// Exercises the shell, FP and integer formatting, sorting, hashing and compression.
const COMMANDS = `stty -echo; awk 'BEGIN{for(i=1;i<3000;i++){s+=sqrt(i)/3;t=t sprintf("%.3f",sin(i))};print s,length(t)}'; seq 1 3000 | sort -r | md5sum; head -c 300000 /bin/busybox | gzip | sha256sum; i=0; while [ $i -lt 3000 ]; do i=$((i+3)); done; echo $i; for i in 1 2 3 4; do (seq 1 2000 | sha1sum) & done; wait; echo FINISHED\n`;

async function machine(jit) {
  const sm = (await Subimago.load(readFileSync(wasm))).create({ ramMib: 128 });
  if (jit) {
    sm.enableJit();
    sm.x.sm_jit_threshold(20); // nearly everything: the harshest setting
  }
  sm.bootLinux(readFileSync(`${L}Image`), readFileSync(`${L}initramfs.cpio.gz`), 'console=ttyS0');
  sm.count = sm.x.sm_alloc(8 + 8) + 7 & -8;
  return sm;
}
const round = (sm, chunk, exact) => {
  const rc = sm.x.sm_round(chunk, exact ? 1 : 0, sm.count);
  if (sm.jit) sm._jitInstall();
  return rc;
};
const count = (sm) => new BigUint64Array(sm.raw.memory.buffer, sm.count, 1);
const state = (sm) => new BigUint64Array(sm.mem.slice(sm.x.sm_ret_ptr(), sm.x.sm_ret_ptr() + sm.x.sm_ret_len()).buffer);
const sameRam = (a, b) => Buffer.compare(Buffer.from(a.ramWords().buffer, a.ramWords().byteOffset, a.ramWords().byteLength), Buffer.from(b.ramWords().buffer, b.ramWords().byteOffset, b.ramWords().byteLength)) === 0;

test('the module exports a growable function table', async () => {
  const mod = await WebAssembly.compile(readFileSync(wasm));
  const names = WebAssembly.Module.exports(mod).map((e) => e.name);
  for (const n of ['__indirect_function_table', 'sm_jit_slots', 'sm_jit_enable', 'sm_jit_outbox_ptr', 'sm_jit_ack', 'sm_jit_ld', 'sm_jit_st']) {
    assert.ok(names.includes(n), n);
  }
  const { instance } = await WebAssembly.instantiate(readFileSync(wasm), { env: { clock_ms: () => 0 } });
  const t = instance.exports.__indirect_function_table;
  const wide = typeof t.length === 'bigint'; // wasm64: table64, indices are BigInt
  const before = BigInt(t.length);
  t.grow(wide ? 4n : 4);
  assert.equal(BigInt(t.length), before + 4n, 'table can grow (needs --growable-table)');
});

// One core: several run at the same time and do nothing the same way twice. Their atomics in compiled code are in threads-wasm.test.mjs.
test('in lock step with and without the JIT', { skip }, async () => {
  const [a, b] = [await machine(true), await machine(false)];
  const limit = +(process.env.LOCKSTEP_M ?? 400) * 1e6;
  let out = '', fed = false, retired = 0, seed = 12345, n = 0;
  const text = new TextDecoder();
  while (retired < limit) {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    const ra = round(a, 200 + (seed >> 8) % 4000, false);
    const did = count(a)[0];
    count(b)[0] = did;
    const rb = round(b, 0, true);
    const [sa, sb] = [state(a), state(b)];
    for (let i = 0; i < sa.length; i++) {
      if (sa[i] !== sb[i]) {
        const diffs = [];
        for (let j = 0; j < sa.length && diffs.length < 8; j++) if (sa[j] !== sb[j]) diffs.push(`${names[j]}: ${sa[j].toString(16)} with the JIT, ${sb[j].toString(16)} without`);
        assert.fail(`round ${n}, after ${retired} instructions: ${diffs.join('; ')} (pc ${sb[32].toString(16)}); console: ${out.slice(-200)}`);
      }
    }
    assert.equal(ra, rb);
    assert.equal(count(b)[0], did);
    retired += Number(did);
    if (++n % 2000 === 0) assert.ok(sameRam(a, b), `RAM differs after ${retired} instructions`);
    out += text.decode(a.takeOutput());
    b.takeOutput();
    if (!fed && out.includes('\x1b[6n')) {
      fed = true;
      a.pushInput(COMMANDS);
      b.pushInput(COMMANDS);
    }
    if (out.includes('\nFINISHED') || ra) break;
  }
  assert.ok(sameRam(a, b), 'RAM differs at the end');
  assert.ok(a.stats().jitInstr > retired * 0.5, 'most of it ran compiled');
  console.log(`${(retired / 1e6).toFixed(0)}M instructions in ${n} rounds, finished: ${out.includes('\nFINISHED')}, regions: ${a.jit.installed}`);
  assert.ok(out.includes('userspace is up'), out.slice(-500));
});
