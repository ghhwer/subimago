// Runs the machine off the main thread, in slices, so the page stays responsive.
//
// Started by Machine (machine.js), which speaks this protocol. URLs in it are absolute: here, a relative one would not mean what it does in the page.
//
// main -> worker: {type:'start', wasm, kernel?, initrd?, cmdline, ramMib, cores?, threads? (wasm is the build with shared memory: cores run at once), fs?: {base, layers, blobs, params: {NAME: value}, draft?, spaceMib?, serverUrl?, ahead?: [{digest, len}] to download without being asked}, net?: {relayUrl, token, allowPrivate}} | {type:'commit', known:[hex]} | {type:'changes'} | {type:'input', data} | {type:'guest', data: frames for the guest's agent, see guest.js}
// worker -> main: {type:'output', data} | {type:'guest', data} | {type:'status', state, instret, ms} | {type:'exit', code} | {type:'commit-failed', message} | {type:'error', message}
import { Subimago, TICKS_PER_MS } from './emulator.js';
import { NetBridge } from './net.js';
import { loadShared, startCores } from './cores.js';
import { batches, downloadAhead } from './transfer.js';
import { keptBlobs } from './local.js';

const SLICE = 300_000; // instructions per slice; keeps each turn of the event loop short
let sm = null;
let jit = null; // what the JIT has installed so far: { installed, bytes, installMs }
let slice = SLICE;
let net = null; // the guest's way out, when a relay was configured
let baseline = new Set(); // blobs the store held at boot, plus every chunk fetched since: a commit never sends these back
let serverUrl = '';
let fetchedBytes = 0;
let wake = null;
let early = []; // frames for the guest from before there is a machine; null once there is
let t0 = 0;
let lastStatus = 0;

// ---- telemetry ----
// Host time is split by what the worker is doing; totals are sampled while the page is watching.
const time = { run: 0, fetch: 0, idle: 0, other: 0 };
let phase = 'other';
let since = performance.now();
function enter(next) {
  const now = performance.now();
  time[phase] += now - since;
  phase = next;
  since = now;
}
const fetches = { chunks: 0, bytes: 0, ms: 0, ahead: 0, recent: [] }; // ahead: chunks that came before they were needed; not in ms
let watching = null;   // interval id while the telemetry panel is open
let ramMap = null;     // one byte per 4 KiB guest page: 1 if it holds non-zero data
let ramCursor = 0;
const PAGES_PER_SAMPLE = 8192;
const CELLS = 512;

// Looks at a slice of guest RAM each time, so a full pass takes a few seconds and costs little.
function scanRam() {
  const words = sm.ramWords();
  if (!words) return null;
  const pages = words.length / 1024;
  if (ramMap?.length !== pages) { ramMap = new Uint8Array(pages); ramCursor = 0; }
  for (let n = Math.min(PAGES_PER_SAMPLE, pages); n > 0; n--) {
    const p = ramCursor, end = (p + 1) * 1024;
    let i = p * 1024;
    while (i < end && words[i] === 0) i++;
    ramMap[p] = i < end ? 1 : 0;
    ramCursor = (p + 1) % pages;
  }
  const cells = new Float32Array(CELLS);
  let used = 0;
  for (let c = 0; c < CELLS; c++) {
    const a = Math.floor((c * pages) / CELLS), b = Math.floor(((c + 1) * pages) / CELLS);
    let n = 0;
    for (let p = a; p < b; p++) n += ramMap[p];
    cells[c] = n / (b - a || 1);
    used += n;
  }
  return { cells, usedBytes: used * 4096, totalBytes: pages * 4096 };
}

function sample() {
  if (!sm) return;
  enter(phase); // bring the running phase up to date
  const ram = scanRam();
  const stats = sm.stats();
  if (!stats) return;
  // Cores on Workers of their own compile on their own time, not on this one's.
  const install = sm.jit?.installMs ?? 0;
  postMessage({
    type: 'telemetry',
    at: performance.now(),
    time: { ...time, run: Math.max(0, time.run - install), compile: install },
    instret: sm.instret,
    stats,
    jit: jit ? { modules: jit.installed, bytes: jit.bytes, installMs: jit.installMs } : null,
    wasmBytes: sm.raw.memory.buffer.byteLength,
    ram,
    fetches: { ...fetches, recent: fetches.recent.slice() },
    net: net?.stats() ?? null,
  });
}

function watch(on) {
  clearInterval(watching);
  watching = on ? setInterval(sample, 500) : null;
  if (on) sample();
}

const yieldNow = () => new Promise((r) => {
  const c = new MessageChannel(); // a task boundary without setTimeout's clamping
  c.port1.onmessage = r;
  c.port2.postMessage(0);
});

function flush() {
  const out = sm.takeOutput();
  if (out.length) postMessage({ type: 'output', data: out }, [out.buffer]);
  const frames = sm.vsockTake();
  if (frames.length) postMessage({ type: 'guest', data: frames }, [frames.buffer]);
}

function status(state, force = false) {
  const now = performance.now();
  if (force || now - lastStatus > 500) {
    lastStatus = now;
    postMessage({ type: 'status', state, instret: sm.instret, ms: now - t0, fetchedBytes, jit: jit ? { blocks: jit.installed, bytes: jit.bytes } : null });
  }
}

/** Take what this browser keeps of these chunks. The module hashes it, so a damaged copy is as good as none. */
async function fromCopies(digests) {
  for (const [d, bytes] of await keptBlobs(digests)) if (!baseline.has(d) && sm.putBlob(bytes) === d) baseline.add(d);
}

/** Fill the store in the background. The module hashes what it is given, so a wrong blob is only a wasted download. */
async function loadAhead(chunks) {
  for (const list of batches(chunks, undefined, (c) => c.len)) await fromCopies(list.map((c) => c.digest));
  const store = (bytes) => {
    baseline.add(sm.putBlob(bytes));
    fetchedBytes += bytes.length;
    fetches.bytes += bytes.length;
    fetches.chunks++;
    fetches.ahead++;
  };
  await downloadAhead({ url: `${serverUrl}blobs/get`, chunks, wanted: (d) => !baseline.has(d), store });
}

async function loop() {
  t0 = performance.now();
  for (;;) {
    enter('run');
    const r = sm.run(slice);
    enter('other');
    flush();
    net?.handle(sm.netTake());
    if (r === 'exit' || r === 'reboot') { enter('idle'); if (watching) sample(); watch(false); }
    if (r === 'exit') { status('exited', true); return postMessage({ type: 'exit', code: sm.exitCode }); }
    if (r === 'reboot') { status('reboot', true); return postMessage({ type: 'exit', code: 0, reboot: true }); }
    if (r === 'fetch') {
      // The guest touched file data we have not downloaded: stream just those chunks from the server.
      // The module re-hashes what arrives, so a wrong or tampered blob never satisfies the request.
      status('fetching', true);
      enter('fetch');
      const wanted = sm.fsWanted();
      await fromCopies(wanted);
      await Promise.all(wanted.map(async (d) => {
        if (baseline.has(d)) return;
        try {
          const began = performance.now();
          const res = await fetch(`${serverUrl}blob/${d}`);
          if (!res.ok) throw new Error(String(res.status));
          const bytes = new Uint8Array(await res.arrayBuffer());
          if (sm.putBlob(bytes) !== d) throw new Error('digest mismatch');
          baseline.add(d);
          fetchedBytes += bytes.length;
          const ms = performance.now() - began;
          fetches.chunks++;
          fetches.bytes += bytes.length;
          fetches.ms += ms;
          fetches.recent = [{ digest: d.slice(0, 12), bytes: bytes.length, ms }, ...fetches.recent].slice(0, 8);
        } catch {
          sm.fsFail(d); // the guest sees EIO for files that need it
        }
      }));
      sm.fsResume();
      enter('other');
      continue;
    }
    if (r === 'sleep') {
      // Idle until a timer: wait in real time (or until a keystroke), then tell the guest how long it slept.
      status('idle', true);
      const want = sm.sleepTicks / TICKS_PER_MS;
      const began = performance.now();
      enter('idle');
      await Promise.race([new Promise((res) => setTimeout(res, want)), new Promise((res) => (wake = res))]);
      wake = null;
      enter('other');
      sm.skipTime(Math.min(sm.sleepTicks, (performance.now() - began) * TICKS_PER_MS));
      continue;
    }
    if (r === 'idle') {
      status('idle', true);
      enter('idle');
      await new Promise((res) => (wake = res)); // resumes when input arrives
      wake = null;
      enter('other');
      continue;
    }
    status('running');
    await yieldNow(); // lets queued 'input' messages run
  }
}

onmessage = async (e) => {
  const m = e.data;
  try {
    if (m.type === 'start') {
      const shared = m.threads ? await loadShared(m.wasm) : null;
      const cores = m.cores ?? 1;
      sm = (shared?.sm ?? await Subimago.load(m.wasm)).create({ ramMib: m.ramMib ?? 256, firmware: true, fastForward: false, cores });
      if (shared) slice = SLICE * cores; // counted over all of them
      // Compile hot blocks to wasm (see crates/core/src/jit.rs). `nojit` turns it off.
      let jitWhy = m.nojit ? 'off' : null;
      if (!m.nojit) {
        // With threads each core compiles for itself.
        try { if (shared) jit = { installed: 0, bytes: 0, installMs: 0 }; else if (sm.enableJit()) jit = sm.jit; } catch (e) { console.warn('JIT unavailable:', e); jitWhy = `unavailable: ${e.message ?? e}`; }
      }
      postMessage({
        type: 'features',
        bits: sm.bits,
        ramMib: m.ramMib ?? 256,
        jit: !!jit,
        cores,
        threads: !!shared,
        jitWhy,
      });
      if (m.fs) {
        for (const b of m.fs.blobs) sm.putBlob(new Uint8Array(b));
        sm.attachFs(m.fs.base, m.fs.layers, m.fs.params, m.fs.draft, m.fs.spaceMib);
        baseline = new Set(sm.storeDigests());
        if (m.fs.serverUrl) {
          serverUrl = m.fs.serverUrl;
          sm.setLazy(true);
          if (m.fs.ahead) loadAhead(m.fs.ahead).catch((e) => console.warn('not loading ahead:', e));
        }
      }
      sm.seedRng();
      sm.attachVsock();
      for (const frames of early) sm.vsockDeliver(frames);
      early = null;
      if (m.net) {
        sm.attachNet({ allowPrivate: m.net.allowPrivate });
        // Results arrive between run() slices; wake the loop if the guest was waiting for them.
        net = new NetBridge({ ...m.net, deliver: (frames) => { sm.netDeliver(frames); wake?.(); } });
      }
      sm.bootLinux(new Uint8Array(m.kernel), m.initrd ? new Uint8Array(m.initrd) : null, m.cmdline);
      if (shared) await startCores(shared, { jit, onerror: (message) => postMessage({ type: 'error', message }) });
      loop().catch((err) => postMessage({ type: 'error', message: String(err) }));
    } else if (m.type === 'telemetry') {
      watch(m.on);
    } else if (m.type === 'commit' && sm) {
      // Everything the guest changed since boot becomes a new layer; send back the blobs the page doesn't have.
      const before = new Set([...baseline, ...m.known]);
      let digest;
      // The machine is fine and keeps running: the guest can undo what is in the way.
      try { digest = sm.commit(); } catch (err) { return postMessage({ type: 'commit-failed', message: err.message }); }
      const blobs = digest ? sm.storeDigests().filter((d) => !before.has(d)).map((d) => ({ digest: d, bytes: sm.getBlob(d) })) : [];
      postMessage({ type: 'commit', digest, blobs });
    } else if (m.type === 'changes' && sm) {
      postMessage({ type: 'changes', changes: sm.fsChanges() });
    } else if (m.type === 'input' && sm) {
      sm.pushInput(new Uint8Array(m.data));
      wake?.();
    } else if (m.type === 'guest') {
      if (early) return void early.push(m.data);
      sm.vsockDeliver(m.data);
      wake?.();
    }
  } catch (err) {
    postMessage({ type: 'error', message: String(err.message ?? err) });
  }
};
