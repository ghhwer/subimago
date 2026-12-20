import { Subimago, hasMemory64 } from './machine.js';
import { parseManifest, applyDataChecks, sha256hex } from './layers.js';
import './layer-panel.js';
import './telemetry-panel.js';

const $ = (id) => document.getElementById(id);
const term = new Terminal({ convertEol: false, cursorBlink: true, fontFamily: 'ui-monospace, Menlo, Consolas, monospace', fontSize: 14, theme: { background: '#0e1116' } });
const fit = new FitAddon.FitAddon();
term.loadAddon(fit);
term.open($('term'));
fit.fit();
addEventListener('resize', () => fit.fit());

const panel = $('layers');
const HEX = /^[0-9a-f]{64}$/;
const enc = new TextEncoder();
const STORE = 'blob/'; // the dev layer store (scripts/serve.py), see docs/STORAGE.md

let worker = null;
let known = [];        // blobs the page already sent to the store this session (a commit only returns new ones)
let running = false;
let hasFs = false;     // the running guest has a layered root

function setStatus(text, err = false) {
  $('status').textContent = text;
  $('status').classList.toggle('err', err);
}

function setRunning(on) {
  running = on;
  $('boot').disabled = $('demo').disabled = on;
  $('stop').disabled = !on;
  if (!on) { $('commit').disabled = true; hasFs = false; booted = []; }
  panel.running = on && hasFs;
  renderPanel();
}

async function fetchBytes(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status} ${r.statusText}`);
  return r.arrayBuffer();
}

// The 64-bit-memory build (guest RAM beyond 4 GiB) when the engine supports memory64, else the
// 32-bit one. `?wasm32` forces the latter. Both expose the same ABI. `build` records what was
// chosen and why, for the feature strip.
const build = { file: null, why: '' };
async function wasmBytes() {
  const forced = new URLSearchParams(location.search).has('wasm32');
  if (!hasMemory64()) {
    build.why = 'this browser has no memory64';
  } else if (forced) {
    build.why = 'forced by ?wasm32';
  } else {
    try {
      const b = await fetchBytes('subimago64.wasm');
      build.file = 'subimago64.wasm';
      build.why = '';
      return b;
    } catch {
      build.why = 'subimago64.wasm not built (make web)';
    }
  }
  build.file = 'subimago.wasm';
  return fetchBytes('subimago.wasm');
}

// ---- feature strip: what this page is actually running ----
let lazyFs = false;
let relayName = null; // relay of the running guest
const feat = { runtime: null, jit: null }; // runtime: sent by the worker once the machine exists
function chip(name, value, state = '', title = '') {
  const el = document.createElement('span');
  el.className = `chip ${state}`;
  if (title) el.title = title;
  el.append(name, ' ');
  const b = document.createElement('b');
  b.textContent = value;
  el.append(b);
  return el;
}
function renderFeatures() {
  const params = new URLSearchParams(location.search);
  const r = feat.runtime;
  const chips = [];
  const m64 = hasMemory64();
  chips.push(chip('engine memory64', m64 ? 'yes' : 'no', m64 ? 'on' : 'off', 'whether this browser can run the 64-bit build'));
  if (r) {
    chips.push(chip('guest memory', `${r.bits}-bit`, r.bits === 64 ? 'on' : 'off', `${build.file}${build.why ? ` (${build.why})` : ''}: ${r.bits === 64 ? 'RAM can exceed 4 GiB' : 'RAM limited to under 4 GiB'}`));
    chips.push(chip('RAM', r.ramMib >= 1024 ? `${(r.ramMib / 1024).toFixed(1)} GiB` : `${r.ramMib} MiB`));
    const j = feat.jit;
    chips.push(chip('JIT', r.jit ? (j ? `on · ${j.blocks} blocks · ${(j.bytes / 1024).toFixed(0)} KiB` : 'on') : r.jitWhy ?? 'off', r.jit ? 'on' : 'off', 'hot blocks compiled to wasm'));
    chips.push(chip('SBI', r.sbi ? 'built-in' : 'guest-provided', 'on', r.sbi ? 'the emulator answers supervisor calls (timer, shutdown)' : 'bare-metal: no firmware'));
    chips.push(chip('root', r.fs ? 'layered 9p' : 'initramfs', r.fs ? 'on' : '', r.fs ? 'layered content-addressed filesystem over virtio-9p' : 'root filesystem is the cpio initramfs'));
    chips.push(chip('network', relayName ? 'relay' : 'none', relayName ? 'on' : '', relayName ? `TCP and DNS through ${relayName}` : 'no network card: the guest cannot reach anything'));
    if (r.fs) chips.push(chip('layer data', r.lazy ? 'streamed lazily' : 'preloaded', r.lazy ? 'on' : ''));
  } else {
    chips.push(chip('build', build.file ?? (m64 && !params.has('wasm32') ? 'subimago64.wasm' : 'subimago.wasm'), '', build.why));
    chips.push(chip('JIT', params.has('nojit') ? 'off (?nojit)' : 'on at boot', params.has('nojit') ? 'off' : 'on'));
  }
  if (build.why && !r) chips.push(chip('note', build.why, 'off'));
  $('features').replaceChildren(...chips);
}
renderFeatures();

// ---- the network: off unless a relay is named ----
const RELAY = 'subimago.relay';
$('relay').value = localStorage.getItem(RELAY) ?? '';
// `make serve` forwards relay/ to a relay of its own: use that when nothing else was chosen.
const builtIn = new URL('relay', location.href).href;
const relayFound = fetch(`${builtIn}/v1/health`).then((r) => r.ok, () => false).then((ok) => {
  if (ok && !$('relay').value) $('relay').value = builtIn;
  checkRelay();
});

// Whether the relay in the field is there, shown next to it and re-checked while the page is open.
let relayOk = ''; // the URL and token last accepted: a session is only tried when they are new
let relayChecks = 0;
async function checkRelay() {
  const url = $('relay').value.trim().replace(/\/$/, '');
  const token = $('relaytoken').value;
  const mine = ++relayChecks;
  const show = (text, state, title) => {
    if (mine !== relayChecks) return; // the field changed while we were asking
    const el = $('relaystate');
    el.className = `chip ${state}`;
    el.textContent = text;
    el.title = title;
  };
  if (!url) return show('network off', '', 'no relay: the guest will have no network card');
  try {
    if (!(await fetch(`${url}/v1/health`)).ok) throw new Error('unhealthy');
    if (relayOk !== `${url} ${token}`) {
      // Health needs no token, so open a session once to see that we are let in.
      const headers = token ? { Authorization: `Bearer ${token}` } : {};
      const r = await fetch(`${url}/v1/session`, { method: 'POST', headers });
      if (!r.ok) return show(r.status === 401 ? 'relay: token refused' : `relay: error ${r.status}`, 'bad', url);
      fetch(`${url}/v1/session/${(await r.json()).id}`, { method: 'DELETE', headers }).catch(() => {});
      relayOk = `${url} ${token}`;
    }
    show('relay up', 'on', `${url} answers: a guest booted now gets a network`);
  } catch {
    relayOk = '';
    show('relay unreachable', 'bad', `nothing answers at ${url}`);
  }
}
$('relay').onchange = $('relaytoken').onchange = checkRelay;
setInterval(checkRelay, 5000);

/** What the worker needs to give the guest a network, or null to leave it without one. */
function netConfig() {
  const relayUrl = $('relay').value.trim();
  // The server's own relay is not remembered: it may be gone next time.
  localStorage.setItem(RELAY, relayUrl === builtIn ? '' : relayUrl);
  if (!relayUrl) return null;
  // ?netprivate: let the guest ask for LAN addresses too (the relay needs --allow-private as well).
  const token = $('relaytoken').value || undefined;
  return { relayUrl, token, allowPrivate: new URLSearchParams(location.search).has('netprivate') };
}

const fileBytes = async (input) => (input.files[0] ? input.files[0].arrayBuffer() : null);

// ---- the layer stack: what is in it, and whether it can be trusted ----
//
// Rule: a layer is usable only if its own manifest is intact AND everything below it is usable. The
// Rust validator (compiled into subimago.wasm) decides manifests; this page adds the data check.

const SAVED = 'subimago.layers';
let baseDigest = null;
let extra = JSON.parse(localStorage.getItem(SAVED) ?? '[]').filter((d) => HEX.test(d));
let committedHere = new Set(); // layers committed in this page (shown as such)
let lastStatus = null; // previous status report from the worker, for the current speed
let booted = [];       // [base, ...layers] the running guest has active
let util = null;       // a wasm instance used only for validation (no machine)
let info = null;       // { report, parsed, manifests }
let dataBad = new Map(); // chunk digest -> 'missing' | 'corrupt' (from /have and "Verify all data")
let pending = null;    // a committed layer that has not reached the store yet
let refreshing = Promise.resolve();

const saveExtra = () => localStorage.setItem(SAVED, JSON.stringify(extra));

/** Fetch a blob from the store and check its hash here too: a damaged or swapped blob is reported, never used. */
async function fetchVerified(digest) {
  let res;
  try { res = await fetch(STORE + digest); } catch { return { status: 'missing' }; }
  if (!res.ok) return { status: 'missing' };
  const bytes = new Uint8Array(await res.arrayBuffer());
  return (await sha256hex(bytes)) === digest ? { status: 'ok', bytes } : { status: 'corrupt' };
}

async function missingChunks(digests) {
  if (!digests.length) return new Set();
  const r = await fetch('have', { method: 'POST', body: JSON.stringify(digests) });
  if (!r.ok) throw new Error(`/have: ${r.status}`);
  return new Set(await r.json());
}

function refreshStack() {
  refreshing = refreshing.then(doRefresh, doRefresh);
  return refreshing;
}

async function doRefresh() {
  if (!baseDigest) { info = null; return renderPanel(); }
  const digests = [baseDigest, ...extra];
  const got = await Promise.all(digests.map(fetchVerified));
  util ??= await Subimago.load(await wasmBytes());
  got.forEach((g) => g.bytes && util.putBlob(g.bytes));
  let report = util.checkStack(baseDigest, extra);
  // The wasm only sees "not there"; we know whether it was absent or damaged.
  report.layers.forEach((l, i) => { if (l.status === 'missing' && got[i].status === 'corrupt') Object.assign(l, { status: 'corrupt', detail: 'manifest does not match its digest' }); });
  const parsed = report.layers.map((l, i) => {
    if (!l.usable) return null;
    try { return parseManifest(new TextDecoder().decode(got[i].bytes)); } catch (e) { Object.assign(l, { usable: false, status: 'invalid', detail: String(e.message) }); return null; }
  });
  let notice = null;
  if (report.layers.every((l) => l.usable)) {
    try {
      const gone = await missingChunks(report.chunks);
      for (const [d, s] of dataBad) if (s === 'missing') dataBad.delete(d); // presence is re-checked every time
      for (const d of gone) dataBad.set(d, 'missing');
    } catch (e) { notice = { kind: 'error', text: `Could not check that the data is in the store (${e.message}).` }; }
  }
  report.ok = report.layers.every((l) => l.usable);
  report = applyDataChecks(report, parsed, dataBad);
  info = { report, parsed: parsed.map((p, i) => (report.layers[i].usable ? p : null)), manifestsOk: parsed, manifests: got.map((g) => g.bytes) };
  renderPanel(notice);
}

function renderPanel(notice) {
  if (notice !== undefined) panel.notice = notice;
  if (!info) { panel.stack = []; return; }
  panel.stack = info.report.layers.map((l, i) => ({
    ...l,
    role: i === 0 ? 'base' : committedHere.has(l.digest) ? 'session' : 'layer',
    parsed: info.parsed[i],
    running: running && booted.includes(l.digest),
    pending: pending?.digest === l.digest,
  }));
}

async function refreshKnown() {
  try { panel.known = await (await fetch('layers')).json(); } catch { panel.known = []; }
}

panel.fetchBlob = async (d) => {
  const r = await fetchVerified(d);
  if (r.status !== 'ok') throw new Error(r.status === 'corrupt' ? 'data failed verification' : 'data is not in the store');
  return r.bytes;
};

panel.addEventListener('layer-add', async ({ detail: { digest } }) => {
  if (!HEX.test(digest)) return setStatus('a layer digest is 64 hex characters', true);
  if (digest === baseDigest || extra.includes(digest)) return setStatus('that layer is already in the stack');
  extra.push(digest);
  saveExtra();
  await refreshStack();
  setStatus(info?.report.ok ? `added ${digest.slice(0, 12)}…` : 'that layer cannot be used (see the Stack tab)', !info?.report.ok);
});

panel.addEventListener('layer-remove', async ({ detail: { digest } }) => {
  extra = extra.filter((d) => d !== digest);
  saveExtra();
  await refreshStack();
});

panel.addEventListener('refresh-known', refreshKnown);

panel.addEventListener('refresh-changes', () => worker?.postMessage({ type: 'changes' }));

/** Download every data chunk the stack names and check its hash. Slow on big stacks, but it is the only way to
 *  know the data itself is intact (the store is not trusted, and neither is a disk). */
panel.addEventListener('verify-data', async () => {
  if (!info?.manifestsOk?.[0]) return setStatus('there is no valid base layer to verify', true);
  // Judge by the manifests, not by earlier data results, so a damaged chunk that was repaired can be re-checked.
  const chunks = [...new Set(info.manifestsOk.flatMap((p) => (p ? p.entries.flatMap((e) => e.chunks.map((c) => c.digest)) : [])))];
  let done = 0;
  const queue = [...chunks];
  await Promise.all(Array.from({ length: 8 }, async () => {
    for (let d; (d = queue.pop()); ) {
      const r = await fetchVerified(d);
      if (r.status === 'ok') dataBad.delete(d); else dataBad.set(d, r.status);
      if (++done % 10 === 0 || done === chunks.length) panel.notice = { kind: 'info', text: `verifying data: ${done} / ${chunks.length} chunks…` };
    }
  }));
  const bad = chunks.filter((d) => dataBad.has(d)).length;
  await refreshStack();
  renderPanel(bad ? { kind: 'error', text: `${bad} of ${chunks.length} chunks are missing or damaged.` } : { kind: 'info', text: `All ${chunks.length} chunks verified.` });
});

// ---- committing: upload to the store, then add to the stack ----

async function upload(digest, blobs) {
  // Chunks first, the manifest last: the store never holds a layer whose data is not there yet.
  const need = await missingChunks(blobs.map((b) => b.digest));
  const ordered = [...blobs.filter((b) => b.digest !== digest), ...blobs.filter((b) => b.digest === digest)];
  for (const b of ordered) {
    if (!need.has(b.digest)) continue;
    const r = await fetch(STORE + b.digest, { method: 'PUT', body: b.bytes });
    if (!r.ok) throw new Error(`upload of ${b.digest.slice(0, 12)}… failed: ${r.status} ${await r.text().catch(() => '')}`.trim());
  }
}

async function finishCommit(digest, blobs) {
  setStatus(`uploading layer ${digest.slice(0, 12)}… (${blobs.length} blobs)`);
  try {
    await upload(digest, blobs);
  } catch (e) {
    pending = { digest, blobs };
    if (!extra.includes(digest)) extra.push(digest); // so it shows up, flagged as not uploaded
    committedHere.add(digest);
    await refreshStack();
    renderPanel({ kind: 'error', text: `Committed, but not saved: ${e.message}`, action: { event: 'retry-upload', label: 'Retry upload' } });
    return setStatus('commit not uploaded', true);
  }
  pending = null;
  known.push(...blobs.map((b) => b.digest));
  committedHere.add(digest);
  if (!extra.includes(digest)) extra.push(digest);
  booted.push(digest);
  saveExtra();
  await refreshStack();
  refreshKnown();
  const ok = info?.report.ok;
  renderPanel(ok ? { kind: 'info', text: `Saved layer ${digest.slice(0, 12)}…, now part of your stack. It is verified and active at the next boot.` } : { kind: 'error', text: 'The saved layer did not verify when read back. Check the Stack tab.' });
  setStatus(ok ? `committed and saved layer ${digest.slice(0, 12)}…` : 'saved layer failed verification', !ok);
  term.writeln(`\r\n\x1b[36msubimago: committed layer ${digest}\x1b[0m`);
}

panel.addEventListener('retry-upload', () => pending && finishCommit(pending.digest, pending.blobs));

// ---- the machine ----

function spawn(first) {
  stop();
  term.reset();
  worker = new Worker('worker.js', { type: 'module' });
  lastStatus = null;
  worker.onmessage = ({ data: m }) => {
    if (m.type === 'output') term.write(m.data);
    else if (m.type === 'telemetry') $('machine').push(m);
    else if (m.type === 'features') {
      feat.runtime = { ...m, fs: hasFs, lazy: lazyFs };
      renderFeatures();
    } else if (m.type === 'status') {
      if (m.jit && (feat.jit?.blocks !== m.jit.blocks)) { feat.jit = m.jit; renderFeatures(); }
      // Speed since the last report, not since boot: an average over idle time says nothing.
      const dt = m.ms - (lastStatus?.ms ?? 0);
      const speed = m.state === 'running' && dt > 0 ? ` · ${((m.instret - (lastStatus?.instret ?? 0)) / dt / 1000).toFixed(1)} MIPS` : '';
      lastStatus = m;
      const net = m.fetchedBytes ? ` · ${(m.fetchedBytes / 1024).toFixed(0)} KiB streamed` : '';
      setStatus(`${m.state} · ${(m.instret / 1e6).toFixed(1)}M instr${speed}${net}`);
    } else if (m.type === 'commit') {
      if (!m.digest) return setStatus('nothing changed since boot: no layer to commit');
      finishCommit(m.digest, m.blobs);
    } else if (m.type === 'changes') {
      panel.changes = m.changes;
    } else if (m.type === 'exit') {
      setStatus(m.reboot ? 'guest rebooted' : `guest exited (${m.code})`);
      setRunning(false);
    } else if (m.type === 'error') {
      setStatus(m.message, true);
      term.writeln(`\r\n\x1b[31m${m.message}\x1b[0m`);
      setRunning(false);
    }
  };
  worker.onerror = (e) => { setStatus(e.message || 'worker failed', true); setRunning(false); };
  worker.postMessage(first.msg, first.transfer);
  relayName = first.msg.net?.relayUrl ?? null;
  hasFs = !!first.msg.fs; // after stop(), which clears these
  lazyFs = !!first.msg.fs?.storeUrl;
  booted = hasFs ? [first.msg.fs.base, ...first.msg.fs.layers] : [];
  $('machine').reset();
  $('machine').stackBytes = hasFs ? panel.stack.filter((l) => booted.includes(l.digest)).reduce((n, l) => n + (l.bytes || 0), 0) : 0;
  if (!$('machine').hidden) worker.postMessage({ type: 'telemetry', on: true });
  setRunning(true);
}

function stop() {
  worker?.terminate();
  worker = null;
  feat.runtime = feat.jit = null;
  renderFeatures();
  setRunning(false);
}

$('boot').onclick = async () => {
  try {
    setStatus('loading…');
    await refreshStack();
    const own = await fileBytes($('initrd'));
    let fs = null;
    if (!own && baseDigest) {
      // Never boot a stack that is not entirely valid: a bad layer would otherwise surface as odd guest errors.
      if (!info?.report.ok) {
        const bad = info?.report.layers.find((l) => !l.usable);
        panel.select('stack');
        $('layerstoggle').dispatchEvent(new CustomEvent('open'));
        return setStatus(`the layer stack is not valid${bad ? `: layer ${bad.index} is ${bad.status}` : ''}. Fix or remove it in the Layers panel.`, true);
      }
      fs = { base: baseDigest, layers: extra, blobs: info.manifests, storeUrl: STORE };
    }
    known = [];
    const [wasm, kernel, initrd] = await Promise.all([
      wasmBytes(),
      (await fileBytes($('kernel'))) ?? fetchBytes('guest/Image'),
      own ?? fetchBytes(fs ? 'guest/initramfs-9p.cpio.gz' : 'guest/initramfs.cpio.gz').catch(() => null),
    ]);
    await relayFound;
    const net = netConfig();
    // The guest has no clock of its own; certificates need a plausible date.
    const cmdline = $('cmdline').value + (net ? ` subimago.epoch=${Math.floor(Date.now() / 1000)}` : '');
    spawn({
      msg: { type: 'start', wasm, kernel, initrd, net, cmdline, ramMib: 256, fs, nojit: new URLSearchParams(location.search).has('nojit') },
      transfer: [wasm, kernel, ...(initrd ? [initrd] : [])],
    });
    $('commit').disabled = !fs;
    setStatus('booting…');
  } catch (e) {
    setStatus(`${e.message}. Run \`make linux\` or choose files.`, true);
  }
};

$('demo').onclick = async () => {
  try {
    const [wasm, program] = await Promise.all([wasmBytes(), fetchBytes('demo/hello.bin')]);
    spawn({ msg: { type: 'demo', wasm, program, supervisor: false, ramMib: 16 }, transfer: [wasm, program] });
  } catch (e) {
    setStatus(`${e.message}. Run \`make baremetal\` first.`, true);
  }
};

$('machinetoggle').onclick = () => {
  const m = $('machine');
  m.hidden = !m.hidden;
  worker?.postMessage({ type: 'telemetry', on: !m.hidden });
  fit.fit();
};
$('commit').onclick = () => worker?.postMessage({ type: 'commit', known });

$('stop').onclick = () => { stop(); setStatus('stopped'); };

$('layerstoggle').onclick = () => { panel.hidden = !panel.hidden; requestAnimationFrame(() => fit.fit()); };
$('layerstoggle').addEventListener('open', () => { panel.hidden = false; requestAnimationFrame(() => fit.fit()); });

// Keyboard -> UART. xterm gives us the exact byte sequences a terminal would send.
term.onData((s) => {
  if (worker) {
    const data = enc.encode(s);
    worker.postMessage({ type: 'input', data }, [data.buffer]);
  }
});
term.focus();

// ---- start: find the base layer and validate the stack so it can be explored before booting ----
(async () => {
  try {
    const r = await fetch('guest/base.digest');
    const d = r.ok ? (await r.text()).trim() : null;
    baseDigest = d && HEX.test(d) ? d : null;
  } catch { baseDigest = null; }
  if (!baseDigest) panel.hidden = true;
  await refreshStack();
  refreshKnown();
  fit.fit();
})();
