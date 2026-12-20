// Runs the machine off the main thread, in slices, so the page stays responsive.
//
// main -> worker: {type:'start', wasm, kernel?, initrd?, cmdline, ramMib, fs?: {base, layers, blobs}} | {type:'commit', known:[hex]} | {type:'changes'} | {type:'demo', wasm, program, supervisor} | {type:'input', data}
// worker -> main: {type:'output', data} | {type:'status', state, instret, ms} | {type:'exit', code} | {type:'error', message}
import { Subimago, TICKS_PER_MS } from './machine.js';

const SLICE = 300_000; // instructions per slice; keeps each turn of the event loop short
let sm = null;
let baseline = new Set(); // blobs the store held at boot, plus every chunk fetched since: a commit never sends these back
let storeUrl = '';
let fetchedBytes = 0;
let wake = null;
let t0 = 0;
let lastStatus = 0;

const yieldNow = () => new Promise((r) => {
  const c = new MessageChannel(); // a task boundary without setTimeout's clamping
  c.port1.onmessage = r;
  c.port2.postMessage(0);
});

function flush() {
  const out = sm.takeOutput();
  if (out.length) postMessage({ type: 'output', data: out }, [out.buffer]);
}

function status(state, force = false) {
  const now = performance.now();
  if (force || now - lastStatus > 500) {
    lastStatus = now;
    postMessage({ type: 'status', state, instret: sm.instret, ms: now - t0, fetchedBytes });
  }
}

async function loop() {
  t0 = performance.now();
  for (;;) {
    const r = sm.run(SLICE);
    flush();
    if (r === 'exit') { status('exited', true); return postMessage({ type: 'exit', code: sm.exitCode }); }
    if (r === 'reboot') { status('reboot', true); return postMessage({ type: 'exit', code: 0, reboot: true }); }
    if (r === 'fetch') {
      // The guest touched file data we have not downloaded: stream just those chunks from the layer store.
      // The module re-hashes what arrives, so a wrong or tampered blob never satisfies the request.
      status('fetching', true);
      await Promise.all(sm.fsWanted().map(async (d) => {
        try {
          const res = await fetch(storeUrl + d);
          if (!res.ok) throw new Error(String(res.status));
          const bytes = new Uint8Array(await res.arrayBuffer());
          if (sm.putBlob(bytes) !== d) throw new Error('digest mismatch');
          baseline.add(d);
          fetchedBytes += bytes.length;
        } catch {
          sm.fsFail(d); // the guest sees EIO for files that need it
        }
      }));
      sm.fsResume();
      continue;
    }
    if (r === 'sleep') {
      // Idle until a timer: wait in real time (or until a keystroke), then tell the guest how long it slept.
      status('idle', true);
      const want = sm.sleepTicks / TICKS_PER_MS;
      const began = performance.now();
      await Promise.race([new Promise((res) => setTimeout(res, want)), new Promise((res) => (wake = res))]);
      wake = null;
      sm.skipTime(Math.min(sm.sleepTicks, (performance.now() - began) * TICKS_PER_MS));
      continue;
    }
    if (r === 'idle') {
      status('idle', true);
      await new Promise((res) => (wake = res)); // resumes when input arrives
      wake = null;
      continue;
    }
    status('running');
    await yieldNow(); // lets queued 'input' messages run
  }
}

onmessage = async (e) => {
  const m = e.data;
  try {
    if (m.type === 'start' || m.type === 'demo') {
      sm = (await Subimago.load(m.wasm)).create({ ramMib: m.ramMib ?? 256, sbi: m.type === 'start' || !!m.supervisor, fastForward: false });
      // Compile hot blocks to wasm (see crates/core/src/jit.rs). `?nojit` on the page URL turns it off.
      if (!m.nojit) {
        try { sm.enableJit(); } catch (e) { console.warn('JIT unavailable:', e); }
      }
      if (m.fs) {
        for (const b of m.fs.blobs) sm.putBlob(new Uint8Array(b));
        sm.attachFs(m.fs.base, m.fs.layers);
        baseline = new Set(sm.storeDigests());
        if (m.fs.storeUrl) {
          storeUrl = m.fs.storeUrl;
          sm.setLazy(true);
        }
      }
      if (m.type === 'start') sm.bootLinux(new Uint8Array(m.kernel), m.initrd ? new Uint8Array(m.initrd) : null, m.cmdline);
      else sm.loadFlat(new Uint8Array(m.program), { supervisor: !!m.supervisor });
      loop().catch((err) => postMessage({ type: 'error', message: String(err) }));
    } else if (m.type === 'commit' && sm) {
      // Everything the guest changed since boot becomes a new layer; send back the blobs the page doesn't have.
      const before = new Set([...baseline, ...m.known]);
      const digest = sm.commit();
      const blobs = digest ? sm.storeDigests().filter((d) => !before.has(d)).map((d) => ({ digest: d, bytes: sm.getBlob(d) })) : [];
      postMessage({ type: 'commit', digest, blobs });
    } else if (m.type === 'changes' && sm) {
      postMessage({ type: 'changes', changes: sm.fsChanges() });
    } else if (m.type === 'input' && sm) {
      sm.pushInput(new Uint8Array(m.data));
      wake?.();
    }
  } catch (err) {
    postMessage({ type: 'error', message: String(err.message ?? err) });
  }
};
