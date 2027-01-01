// One core of a machine whose cores run at once: started by cores.js, ends when its parent Worker does.
import { TAIL_CALLS, clock_ms } from './emulator.js';

onmessage = async ({ data: { module, memory, h, stack, tls, jit } }) => {
  const x = (await WebAssembly.instantiate(module, { env: { memory, clock_ms } })).exports;
  x.__stack_pointer.value = stack;
  x.__wasm_init_tls(tls);
  if (x.sm_mt_core_new(BigInt(h)) !== 0n) throw new Error('there is no machine to join');
  const table = x.__indirect_function_table;
  // The 64-bit build has a 64-bit table: its indices are BigInt.
  const ix = typeof table.length === 'bigint' ? BigInt : Number;
  let base = 0;
  if (jit) {
    base = Number(table.grow(ix(x.sm_jit_slots())));
    x.sm_mt_jit_enable(BigInt(base), TAIL_CALLS ? 1n : 0n);
  }
  const env = { env: { memory, ld: x.sm_mt_jit_ld, st: x.sm_mt_jit_st, fp: x.sm_mt_jit_fp, step: x.sm_mt_jit_step, lookup: x.sm_mt_jit_lookup, table } };
  const total = { installed: 0, bytes: 0, installMs: 0 };
  let told = 0;
  postMessage(total); // up
  // Never returns to the event loop: a core with nothing to do waits inside the slice.
  while (x.sm_mt_core_slice() !== 0n) {
    const n = jit ? Number(x.sm_mt_jit_outbox_len()) : 0;
    if (!n) continue;
    const t = performance.now();
    const p = Number(x.sm_mt_jit_outbox_ptr());
    const box = new Uint8Array(memory.buffer).slice(p, p + n); // a copy, which is not shared memory
    const dv = new DataView(box.buffer);
    for (let o = 0; o < n; ) {
      const idx = dv.getUint32(o, true), len = dv.getUint32(o + 4, true);
      table.set(ix(base + idx), new WebAssembly.Instance(new WebAssembly.Module(box.subarray(o + 8, o + 8 + len)), env).exports.f);
      total.installed++;
      total.bytes += len;
      o += 8 + len;
    }
    x.sm_mt_jit_ack();
    const now = performance.now();
    total.installMs += now - t;
    if (now - told > 500) { told = now; postMessage(total); }
  }
};
