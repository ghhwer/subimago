import { Subimago, hasMemory64 } from './machine.js';
import { parseManifest, applyDataChecks, fmtBytes, sha256hex, compatibleStack, mergeStack, buildLayer, joinLayers, stackId } from './layers.js';
import { parseCommands, runCommands } from './recipe.js';
import { uploadLayer } from './transfer.js';
import { keptLayers, keptDigests, keptBlobs, keepLayers, dropLayers, savedSecrets, saveSecret, deleteSecret, secretFromFile } from './local.js';
import './stack-panel.js';
import './catalog-panel.js';
import './builder-panel.js';
import './secrets-panel.js';
import './changes-panel.js';
import './telemetry-panel.js';

const $ = (id) => document.getElementById(id);
const term = new Terminal({ convertEol: false, cursorBlink: true, fontFamily: 'ui-monospace, Menlo, Consolas, monospace', fontSize: 14, theme: { background: '#0e1116' } });
const fit = new FitAddon.FitAddon();
term.loadAddon(fit);
term.open($('term'));
fit.fit();
// The views: the machine (set up before boot, a console after), the catalog, making a layer, and secrets.
function showView(name) {
  for (const v of ['machine', 'catalog', 'builder', 'secrets']) {
    $(`view-${v}`).classList.toggle('active', v === name);
    $(`tab-${v}`).setAttribute('aria-selected', String(v === name));
  }
}
function showScreen(name) {
  for (const s of ['setup', 'console']) $(s).classList.toggle('active', s === name);
  if (name === 'console') { fit.fit(); term.focus(); }
}
$('tab-machine').onclick = () => showView('machine');
$('tab-catalog').onclick = () => { refreshKept(); showView('catalog'); };
$('tab-secrets').onclick = () => { loadSecrets(); showView('secrets'); };
$('tab-builder').onclick = () => { maker.suggested = [baseDigest, ...extra].at(-1); refreshKnown(); showView('builder'); };
addEventListener('resize', () => fit.fit());
// Its room also changes without the window: the strip below wraps as chips are added. (Hidden, it has no size to fit.)
if (globalThis.ResizeObserver) new ResizeObserver(() => { if ($('termwrap').clientHeight) fit.fit(); }).observe($('termwrap'));

const app = document.querySelector('main'); // every panel's events end up here
const builder = $('layers'), runningView = $('running'), catalogView = $('catalog'), changesView = $('changes'), maker = $('maker'), secretsView = $('secrets');
const HEX = /^[0-9a-f]{64}$/;
const enc = new TextEncoder();
const STORE = 'blob/'; // the dev layer store (scripts/serve.py), see docs/STORAGE.md

let worker = null;
let known = [];        // blobs the page already sent to the store this session (a commit only returns new ones)
let running = false;
let hasFs = false;     // the running guest has a layered root

const STACK = 'subimago.stackpane';
function setStatus(text, err = false) {
  $('status').textContent = text;
  $('status').classList.toggle('err', err);
}

function setRunning(on) {
  running = on;
  $('boot').disabled = on;
  $('stop').disabled = !on;
  if (!on) { $('commit').disabled = true; booted = []; }
  $('again').hidden = on;
  if (!on) showStack(true);
  else showStack(localStorage.getItem(STACK) === 'open');
  renderSide();
  renderPanel();
}

// ---- the side panels: they only mean something while a machine is up ----
let openPanel = null; // 'machine' (performance) or 'changes'; remembered from one boot to the next
let sampling = false; // the worker is sending samples
function renderSide() {
  for (const [id, toggle] of [['machine', 'machinetoggle'], ['changes', 'changestoggle']]) {
    const shown = running && openPanel === id;
    $(id).hidden = !shown;
    $(toggle).disabled = !running;
    $(toggle).setAttribute('aria-pressed', String(shown));
  }
  const want = running && openPanel === 'machine';
  if (want !== sampling) worker?.postMessage({ type: 'telemetry', on: want });
  sampling = want && !!worker;
  fit.fit();
}
function toggleSide(id) {
  if (!running) return; // locked until a machine is up
  openPanel = openPanel === id ? null : id;
  renderSide();
  if (openPanel === 'changes') worker?.postMessage({ type: 'changes' });
}
// The running stack, on the left. It starts collapsed; opening it is remembered; it opens by itself when it has something to say.
function showStack(open) {
  $('left').hidden = !open;
  $('stacktoggle').setAttribute('aria-pressed', String(open));
  fit.fit();
}
$('stacktoggle').onclick = () => {
  const open = $('left').hidden;
  localStorage.setItem(STACK, open ? 'open' : 'closed');
  showStack(open);
};
showStack(localStorage.getItem(STACK) === 'open');
$('machinetoggle').onclick = () => toggleSide('machine');
$('changestoggle').onclick = () => toggleSide('changes');

async function fetchBytes(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status} ${r.statusText}`);
  return r.arrayBuffer();
}

// The 32-bit build, which is 12-20% faster than the 64-bit-memory one (explicit bounds checks) and
// holds the 256 MiB the page gives the guest. `?wasm64` picks the 64-bit build (guest RAM beyond
// 4 GiB) when the engine supports memory64. Both expose the same ABI. `build` records what was
// chosen and why, for the feature strip.
const build = { file: null, why: '' };
async function wasmBytes() {
  const wanted = new URLSearchParams(location.search).has('wasm64');
  if (!wanted) {
    build.why = 'faster; ?wasm64 for the 64-bit build';
  } else if (!hasMemory64()) {
    build.why = 'this browser has no memory64';
  } else {
    try {
      const b = await fetchBytes('subimago64.wasm');
      build.file = 'subimago64.wasm';
      build.why = 'asked for by ?wasm64';
      return b;
    } catch {
      build.why = 'subimago64.wasm not built (make web)';
    }
  }
  build.file = 'subimago.wasm';
  return fetchBytes('subimago.wasm');
}

const BIG = 2048; // MiB of guest RAM from which only the 64-bit build will do

/** The module for a machine with `cores` cores. Several run at once if the page may share memory and the build for it
 *  is there; otherwise they take turns on one thread, which works but is no faster. */
async function machineWasm(cores, ramMib) {
  if (ramMib >= BIG) {
    if (!hasMemory64()) throw new Error('this browser cannot give a machine 2 GiB of memory or more: pick less');
    const wasm = await fetchBytes('subimago64.wasm').catch(() => { throw new Error('2 GiB of memory or more needs subimago64.wasm (make web)'); });
    build.file = 'subimago64.wasm';
    build.why = 'for 2 GiB of memory or more';
    return { wasm, threads: false };
  }
  if (cores > 1 && globalThis.crossOriginIsolated && !new URLSearchParams(location.search).has('nothreads')) {
    try {
      const wasm = await fetchBytes('subimago-mt.wasm');
      build.file = 'subimago-mt.wasm';
      build.why = 'shared memory, for several cores at once';
      return { wasm, threads: true };
    } catch { /* not built (make web) */ }
  }
  return { wasm: await wasmBytes(), threads: false };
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
    chips.push(chip('cores', `${r.cores}${r.cores > 1 ? (r.threads ? ' at once' : ' taking turns') : ''}`, r.threads ? 'on' : '', r.cores > 1 && !r.threads ? 'no faster than one: this needs subimago-mt.wasm (make web) and a page that may share memory (localhost or https)' : ''));
    const j = feat.jit;
    chips.push(chip('JIT', r.jit ? (j ? `on · ${j.blocks} blocks · ${(j.bytes / 1024).toFixed(0)} KiB` : 'on') : r.jitWhy ?? 'off', r.jit ? 'on' : 'off', 'hot blocks compiled to wasm'));
    chips.push(chip('firmware', 'built-in', 'on', 'the emulator answers firmware calls (PSCI: starting cores, shutdown)'));
    chips.push(chip('root', 'layered 9p', 'on', 'layered content-addressed filesystem over virtio-9p'));
    chips.push(chip('network', relayName ? 'relay' : 'none', relayName ? 'on' : '', relayName ? `TCP and DNS through ${relayName}` : 'no network card: the guest cannot reach anything'));
    if (r.fs) chips.push(chip('layer data', $('load').value === 'ahead' ? 'loaded ahead' : 'streamed as needed', 'on'));
  } else {
    chips.push(chip('build', build.file ?? (m64 && params.has('wasm64') ? 'subimago64.wasm' : 'subimago.wasm'), '', build.why));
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
    setService('relaystate', text, state, title);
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
    show('up', 'on', `${url} answers: a guest booted now gets a network`);
  } catch {
    relayOk = '';
    show('relay unreachable', 'bad', `nothing answers at ${url}`);
  }
}
$('relay').onchange = $('relaytoken').onchange = checkRelay;

// ---- health: the machine depends on several services; one indicator says whether they are all there ----
const SERVICES = [['catalogstate', 'catalog'], ['storestate', 'layer store'], ['relaystate', 'relay']];
function setService(id, text, state, title = '') {
  const el = $(id);
  el.className = `chip ${state}`;
  el.textContent = text;
  el.title = title;
  // Without the catalog or the store nothing boots; without the relay a machine only loses its network.
  const failed = (ids) => SERVICES.filter(([s]) => ids.includes(s) && $(s).classList.contains('bad')).map(([, name]) => name);
  const down = failed(['catalogstate', 'storestate']), degraded = failed(['relaystate']);
  const waiting = ['catalogstate', 'storestate'].some((s) => $(s).textContent === 'checking');
  const sum = $('healthsummary');
  sum.className = `chip ${down.length ? 'bad' : degraded.length ? 'off' : waiting ? '' : 'on'}`;
  sum.textContent = down.length ? `services down: ${down.join(', ')}` : degraded.length ? `degraded: ${degraded.join(', ')}` : waiting ? 'checking services' : 'services ok';
}
async function checkServices() {
  try {
    const r = await fetch('catalog');
    setService('catalogstate', r.ok ? 'up' : `error ${r.status}`, r.ok ? 'on' : 'bad');
  } catch {
    setService('catalogstate', 'unreachable', 'bad');
  }
  // Ask for a blob a boot needs, so this checks that the store serves data, not just that it answers.
  try {
    const r = await fetch(baseDigest ? STORE + baseDigest : 'layers', { method: baseDigest ? 'HEAD' : 'GET' });
    setService('storestate', r.ok ? 'up' : r.status === 404 ? 'base layer missing' : `error ${r.status}`, r.ok ? 'on' : 'bad');
  } catch {
    setService('storestate', 'unreachable', 'bad');
  }
}
setInterval(() => { checkServices(); checkRelay(); }, 5000);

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

// ---- the catalog: what the backend offers to boot. The page adds nothing of its own. ----
let catalog = { kernels: [], initramfs: null, bases: [] };
const KERNEL = 'subimago.kernel';
const size = (n) => (n >= 1 << 20 ? `${(n / (1 << 20)).toFixed(1)} MiB` : `${Math.round(n / 1024)} KiB`);

/** List the kernels, keeping the user's choice while the backend still offers it. */
function fillKernels() {
  const list = catalog.kernels;
  $('kernel').replaceChildren(...list.map((k) => {
    const o = document.createElement('option');
    o.value = k.id;
    o.textContent = `${k.name} · ${size(k.bytes)}`;
    return o;
  }));
  const want = localStorage.getItem(KERNEL);
  $('kernel').value = (list.find((k) => k.id === want) ?? list.find((k) => k.id === 'Image') ?? list[0])?.id ?? '';
}
$('kernel').onchange = () => localStorage.setItem(KERNEL, $('kernel').value);

async function loadCatalog() {
  const r = await fetch('catalog');
  if (!r.ok) throw new Error(`catalog: ${r.status}`);
  catalog = await r.json();
  bases = catalog.bases.filter((b) => HEX.test(b.digest)).map((b) => ({ ...b, key: b.id === 'alpine' ? 'subimago.layers' : `subimago.layers.${b.id}` }));
  fillKernels();
  catalogView.kernels = catalog.kernels;
  // The same base keeps the stack on screen (which may hold a layer that is not uploaded yet).
  const same = bases.find((b) => b.id === chosen?.id);
  if (!same) return selectBase(localStorage.getItem(BASE));
  chosen = same;
  baseDigest = same.digest;
  renderBases();
}
function renderBases() {
  builder.bases = runningView.bases = catalogView.bases = maker.bases = bases;
}

// ---- the layer stack: what is in it, and whether it can be trusted ----
//
// Rule: a layer is usable only if its own manifest is intact AND everything below it is usable. The
// Rust validator (compiled into subimago.wasm) decides manifests; this page adds the data check.

// The base is the bottom layer of a stack. The backend says which exist; each keeps its own stack on top.
const BASE = 'subimago.base';
let bases = [];        // from the catalog
let chosen = null;     // the one selected
let baseDigest = null;
let extra = [];
const savedStack = (b) => JSON.parse(localStorage.getItem(b.key) ?? '[]').filter((d) => HEX.test(d));
let committedHere = new Set(); // layers committed in this page (shown as such)
let lastStatus = null; // previous status report from the worker, for the current speed
let booted = [];       // [base, ...layers] the running guest has active
let ran = [];          // the same, kept after it stops so the console still says what it was
let util = null;       // a wasm instance used only for validation (no machine)
let info = null;       // { report, parsed, manifests }
let listing = [];      // what the store holds, with each layer's dependencies
let dataBad = new Map(); // chunk digest -> 'missing' | 'corrupt' (from /have and "Verify all data")
let pending = null;    // a committed layer that has not reached the store yet
let refreshing = Promise.resolve();

const saveExtra = () => chosen && localStorage.setItem(chosen.key, JSON.stringify(extra));
const isBase = (digest) => bases.some((b) => b.digest === digest);

function selectBase(id) {
  chosen = bases.find((b) => b.id === id) ?? bases[0] ?? null;
  baseDigest = chosen?.digest ?? null;
  extra = chosen ? savedStack(chosen) : [];
  renderBases();
}

/** Get a blob and check its hash: a damaged or swapped one is reported, never used. A good copy in this browser
 *  saves the download, unless the question is what the store has. */
async function fetchVerified(digest, { store = false } = {}) {
  const copy = store ? null : (await keptBlobs([digest])).get(digest);
  if (copy && (await sha256hex(copy)) === digest) return { status: 'ok', bytes: copy };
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
  // Another stack may be picked while this waits; what was fetched is then not for it.
  const changed = () => digests.join() !== [baseDigest, ...extra].join();
  const got = await Promise.all(digests.map((d) => fetchVerified(d)));
  util ??= await Subimago.load(await wasmBytes());
  if (changed()) return doRefresh();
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
      const kept = await keptDigests();
      const gone = await missingChunks(report.chunks.filter((d) => !kept.has(d)));
      for (const [d, s] of dataBad) if (s === 'missing') dataBad.delete(d); // presence is re-checked every time
      for (const d of gone) dataBad.set(d, 'missing');
    } catch (e) { notice = { kind: 'error', text: `Could not check that the data is in the store (${e.message}).` }; }
  }
  if (changed()) return doRefresh();
  report.ok = report.layers.every((l) => l.usable);
  report = applyDataChecks(report, parsed, dataBad);
  info = { report, parsed: parsed.map((p, i) => (report.layers[i].usable ? p : null)), manifestsOk: parsed, manifests: got.map((g) => g.bytes) };
  renderPanel(notice);
}

// ---- secrets: the values for the stack's templates ----
//
// Typed ones stay in this page's memory; those the user saves are kept in this browser (local.js) and fill in by
// name. Both go to the worker at boot, and never to the server.

const typed = new Map(); // name -> string, or bytes from a file. Goes before a saved one
let saved = new Map();   // the same, from this browser
let asked = '';          // what is on screen, so that typing is not disturbed by a refresh
const paramsOf = (manifests) => [...new Set(manifests.flatMap((p) => p?.params ?? []))].sort();
const neededParams = () => paramsOf(info?.parsed ?? []);
const hasSecret = (name) => typed.has(name) || saved.has(name);
const secretsFor = (names) => Object.fromEntries(names.map((n) => [n, typed.get(n) ?? saved.get(n)]));

async function loadSecrets() {
  saved = await savedSecrets();
  secretsView.names = [...saved.keys()];
  renderParams();
}

async function keepSecret(name, value) {
  await saveSecret(name, value);
  typed.delete(name); // the saved one is the same, or newer
  asked = '';         // so that the field shows it, also when it replaced another
  await loadSecrets();
}

function renderParams() {
  const names = neededParams();
  const now = names.map((n) => `${n} ${saved.has(n)}`).join();
  if (now === asked) return;
  asked = now;
  $('params').hidden = !names.length;
  const el = (tag, props, ...kids) => { const e = Object.assign(document.createElement(tag), props); e.append(...kids); return e; };
  $('params').replaceChildren(el('span', { textContent: 'Secrets for this stack:', title: 'Files in its layers are completed with these values, and the machine can read them. They are never sent to the server.' }), ...names.map((name) => {
    const v = typed.get(name);
    const unset = saved.has(name) ? 'saved' : '';
    const input = el('input', { type: 'password', autocomplete: 'off', value: typeof v === 'string' ? v : '', placeholder: v && typeof v !== 'string' ? 'from a file' : unset });
    input.dataset.param = name;
    if (unset) input.title = `the ${name} saved under Secrets is used; type here to use another value this time`;
    const save = el('button', { type: 'button', className: 'secondary', textContent: 'Save', disabled: !v, title: `keep this value in this browser, for every stack that asks for ${name}` });
    save.onclick = () => keepSecret(name, typed.get(name)).then(() => setStatus(`saved ${name} in this browser`), (e) => setStatus(`could not save ${name}: ${e.message}`, true));
    input.oninput = () => { if (input.value) typed.set(name, input.value); else typed.delete(name); input.placeholder = unset; save.disabled = !input.value; };
    const file = el('input', { type: 'file', title: `read ${name} from a file (for keys of several lines)` });
    file.onchange = async () => {
      if (!file.files[0]) return;
      const bytes = await secretFromFile(file.files[0]);
      if (!bytes.length) return setStatus(`the file for ${name} is empty`, true);
      typed.set(name, bytes);
      input.value = '';
      input.placeholder = `from ${file.files[0].name}`;
      save.disabled = false;
    };
    return el('label', {}, name, input, file, save);
  }));
}

app.addEventListener('secret-save', async ({ detail: { name, value } }) => {
  try {
    await keepSecret(name, typeof value === 'string' ? value : await secretFromFile(value));
    secretsView.notice = { kind: 'info', text: `Saved ${name}.` };
  } catch (e) {
    setStatus(`not saved: ${e.message}`, true); // a notice would redraw the form and lose what was typed
  }
});
app.addEventListener('secret-delete', async ({ detail: { name } }) => {
  if (!confirm(`Delete the secret ${name} from this browser?`)) return;
  try {
    await deleteSecret(name);
    secretsView.notice = null;
    await loadSecrets();
  } catch (e) {
    setStatus(`could not delete ${name}: ${e.message}`, true);
  }
});

// ---- copies of layers in this browser ----

let caching = null; // AbortController while layers are being copied

async function refreshKept() {
  const layers = await keptLayers();
  catalogView.kept = layers;
  builder.kept = runningView.kept = new Set(layers.filter((l) => l.complete).map((l) => l.digest));
}

app.addEventListener('cache-add', async ({ detail: { digest } }) => {
  if (caching) return;
  caching = new AbortController();
  catalogView.caching = { done: 0, total: 0 };
  try {
    navigator.storage?.persist?.().catch(() => {}); // or the browser may drop it when space is short
    const chain = listing.find((l) => l.digest === digest)?.chain ?? [];
    await keepLayers([...chain, digest], { signal: caching.signal, progress: (done, total) => { catalogView.caching = { done, total }; } });
    setStatus(`cached layer ${digest.slice(0, 12)}… in this browser`);
  } catch (e) {
    setStatus(caching.signal.aborted ? 'caching cancelled: what arrived is kept' : `not cached: ${e.message}`, !caching.signal.aborted);
  }
  caching = null;
  await refreshKept();
  catalogView.caching = null;
});
app.addEventListener('cache-cancel', () => caching?.abort());

async function uncache(digests) {
  try { await dropLayers(digests); } catch (e) { setStatus(`could not remove the copy: ${e.message}`, true); }
  await refreshKept();
  await refreshStack(); // data the store lacks may have been here
}
app.addEventListener('cache-remove', ({ detail: { digest } }) => uncache([digest]));
app.addEventListener('cache-clear', () => { if (confirm('Remove every layer cached in this browser?\n\nThey stay in the store.')) uncache(); });

function renderPanel(notice) {
  renderParams();
  if (notice !== undefined) builder.notice = runningView.notice = notice;
  catalogView.booted = running ? [...booted] : [];
  const layers = (info?.report.layers ?? []).map((l, i) => ({
    ...l,
    role: i === 0 ? 'base' : committedHere.has(l.digest) ? 'session' : 'layer',
    parsed: info.parsed[i],
    running: running && booted.includes(l.digest),
    pending: pending?.digest === l.digest,
  }));
  builder.stack = layers;
  runningView.stack = layers.filter((l) => ran.includes(l.digest));
}

async function refreshKnown() {
  const get = (url) => fetch(url).then((r) => (r.ok ? r.json() : null), () => null);
  get('unused').then((v) => { catalogView.unused = v; }); // looks at every blob: nothing waits for it
  const list = await get('layers') ?? []; // shown as empty
  builder.known = runningView.known = catalogView.store = maker.store = listing = list;
}

catalogView.fetchBlob = async (d) => {
  const r = await fetchVerified(d);
  if (r.status !== 'ok') throw new Error(r.status === 'corrupt' ? 'data failed verification' : 'data is not in the store');
  return r.bytes;
};

app.addEventListener('layer-add', async ({ detail: { digest } }) => {
  if (!HEX.test(digest)) return setStatus('a layer digest is 64 hex characters', true);
  if (isBase(digest)) return setStatus('that is a base layer: pick it as the base instead', true);
  if (extra.includes(digest)) return setStatus('that layer is already in the stack');
  await refreshKnown();
  if (extra.includes(digest)) return; // clicked twice
  if (!compatibleStack([baseDigest, ...extra, digest], listing)) return setStatus('that layer was built on a different stack: select it in the tree instead', true);
  extra.push(digest);
  saveExtra();
  await refreshStack();
  setStatus(info?.report.ok ? `added ${digest.slice(0, 12)}…` : 'that layer cannot be used (see the stack)', !info?.report.ok);
});

app.addEventListener('layer-remove', async ({ detail: { digest } }) => {
  // Whatever was built on it goes with it (out of the stack, not out of the store).
  const rest = extra.filter((d) => d !== digest);
  const kept = [];
  for (const d of rest) if (compatibleStack([baseDigest, ...kept, d], listing)) kept.push(d);
  extra = kept;
  saveExtra();
  await refreshStack();
  if (rest.length > kept.length) setStatus(`also took off ${rest.length - kept.length} layer(s) built on it`);
});

app.addEventListener('layer-use', async ({ detail: { digest } }) => {
  if (running) return setStatus('stop the machine first', true);
  if (!listing.some((l) => l.digest === digest)) await refreshKnown();
  const layer = listing.find((l) => l.digest === digest);
  const stack = [...(layer?.chain ?? []), digest]; // a base has no chain: just itself
  const base = bases.find((b) => b.digest === stack[0]);
  if (!layer || !base) return setStatus('it was built on a base the server no longer offers', true);
  selectBase(base.id);
  localStorage.setItem(BASE, base.id);
  extra = stack.slice(1);
  saveExtra();
  renderBases();
  dataBad.clear();
  builder.notice = null;
  await refreshStack();
});

app.addEventListener('layer-delete', async ({ detail: { digest } }) => {
  if (!HEX.test(digest) || isBase(digest) || (running && booted.includes(digest))) return;
  if (!confirm(`Delete layer ${digest.slice(0, 12)}… from the store?\n\nThis cannot be undone. Layers committed on top of it keep their own files but may depend on what it added.`)) return;
  try {
    const r = await fetch(`layers/${digest}`, { method: 'DELETE' });
    const reply = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(reply.error ?? String(r.status));
    dataBad.clear();
    await dropLayers([digest]).catch(() => {}); // the copy here goes too
    await refreshKept();
    if (extra.includes(digest)) { extra = extra.filter((d) => d !== digest); saveExtra(); }
    setStatus(`deleted layer ${digest.slice(0, 12)}… (${reply.chunks} chunks freed${reply.swept ? '' : '; data kept because the store has damaged layers'})`);
  } catch (e) {
    setStatus(`could not delete the layer: ${e.message}`, true);
  }
  await refreshKnown();
  await refreshStack();
});

app.addEventListener('refresh-known', refreshKnown);

app.addEventListener('prune', async () => {
  try {
    const r = await fetch('unused', { method: 'DELETE' });
    const reply = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(reply.error ?? String(r.status));
    setStatus(`removed ${reply.blobs} unused blobs (${fmtBytes(reply.bytes)})`);
  } catch (e) {
    setStatus(`could not clean up: ${e.message}`, true);
  }
  await refreshKnown();
});

app.addEventListener('refresh-changes', () => worker?.postMessage({ type: 'changes' }));

/** Download every data chunk the stack names and check its hash. Slow on big stacks, but it is the only way to
 *  know the data itself is intact (the store is not trusted, and neither is a disk). */
app.addEventListener('verify-data', async () => {
  if (!info?.manifestsOk?.[0]) return setStatus('there is no valid base layer to verify', true);
  // Judge by the manifests, not by earlier data results, so a damaged chunk that was repaired can be re-checked.
  const chunks = [...new Set(info.manifestsOk.flatMap((p) => (p ? p.entries.flatMap((e) => e.chunks.map((c) => c.digest)) : [])))];
  let done = 0;
  const queue = [...chunks];
  await Promise.all(Array.from({ length: 8 }, async () => {
    for (let d; (d = queue.pop()); ) {
      const r = await fetchVerified(d, { store: true });
      if (r.status === 'ok') dataBad.delete(d); else dataBad.set(d, r.status);
      if (++done % 10 === 0 || done === chunks.length) builder.notice = { kind: 'info', text: `verifying data: ${done} / ${chunks.length} chunks…` };
    }
  }));
  const bad = chunks.filter((d) => dataBad.has(d)).length;
  await refreshStack();
  renderPanel(bad ? { kind: 'error', text: `${bad} of ${chunks.length} chunks are missing or damaged.` } : { kind: 'info', text: `All ${chunks.length} chunks verified.` });
});

// ---- committing: upload to the store, then add to the stack ----

async function finishCommit(digest, blobs) {
  setStatus('uploading the layer…');
  try {
    await uploadLayer({ digest, blobs, missing: missingChunks, progress: (done, total) => setStatus(`uploading the layer: ${fmtBytes(done)} of ${fmtBytes(total)}`) });
  } catch (e) {
    pending = { digest, blobs };
    if (!extra.includes(digest)) extra.push(digest); // so it shows up, flagged as not uploaded
    committedHere.add(digest);
    await refreshStack();
    showStack(true);
    renderPanel({ kind: 'error', text: `Committed, but not saved: ${e.message}`, action: { event: 'retry-upload', label: 'Retry upload' } });
    return setStatus('commit not uploaded', true);
  }
  pending = null;
  known.push(...blobs.map((b) => b.digest));
  committedHere.add(digest);
  if (!extra.includes(digest)) extra.push(digest);
  booted.push(digest);
  ran.push(digest);
  saveExtra();
  await refreshStack();
  refreshKnown();
  const ok = info?.report.ok;
  renderPanel(ok ? { kind: 'info', text: `Saved layer ${digest.slice(0, 12)}…, now part of your stack. It is verified and active at the next boot.` } : { kind: 'error', text: 'The saved layer did not verify when read back. Check the stack.' });
  setStatus(ok ? `committed and saved layer ${digest.slice(0, 12)}…` : 'saved layer failed verification', !ok);
  term.writeln(`\r\n\x1b[36msubimago: committed layer ${digest}\x1b[0m`);
}

app.addEventListener('retry-upload', () => pending && finishCommit(pending.digest, pending.blobs));

// ---- the machine ----

// Remembered from one visit to the next. A value that is not (or no longer) offered gives the first choice.
for (const id of ['cores', 'ram', 'disk', 'load']) {
  const key = `subimago.${id}`, saved = localStorage.getItem(key);
  if ([...$(id).options].some((o) => o.value === saved)) $(id).value = saved;
  $(id).onchange = () => localStorage.setItem(key, $(id).value);
}

/** The data of these layers, for the worker to download before it is needed; undefined if that is turned off. */
function toLoadAhead(manifests) {
  if ($('load').value !== 'ahead') return undefined;
  return [...new Map(manifests.flatMap((p) => p.entries.flatMap((e) => e.chunks.map((c) => [c.digest, c])))).values()];
}

// ---- making a layer from files ----

let made = null;     // the last one, for the "use it" button
let building = null; // AbortController while a layer is being made
app.addEventListener('layer-cancel', () => building?.abort());
app.addEventListener('layer-create', async ({ detail: { on, items, commands, cores, ramMib, spaceMib } }) => {
  if (building) return;
  building = new AbortController();
  maker.notice = null;
  maker.busy = true;
  try {
    const steps = parseCommands(commands);
    await refreshKnown();
    const under = listing.find((l) => l.digest === on);
    if (!under) throw new Error('what it was to be built on is no longer in the store');
    const stack = [...(under.chain ?? []), on];
    const got = await Promise.all(stack.map((d) => fetchVerified(d)));
    const lost = got.findIndex((g) => !g.bytes);
    if (lost >= 0) throw new Error(`layer ${lost} under it is ${got[lost].status}`);
    const manifests = got.map((g) => parseManifest(new TextDecoder().decode(g.bytes)));
    const below = mergeStack(manifests), builtOn = await stackId(stack);
    const layer = steps.length ? await buildInMachine(stack, got.map((g) => g.bytes), manifests, items, steps, { cores, ramMib, spaceMib }, building.signal)
      : await buildLayer(items, below, builtOn);
    // The Rust validator has the last word, before anything is uploaded.
    util ??= await Subimago.load(await wasmBytes());
    got.forEach((g) => util.putBlob(g.bytes));
    util.putBlob(layer.blobs.find((b) => b.digest === layer.digest).bytes);
    const report = util.checkStack(stack[0], [...stack.slice(1), layer.digest]);
    if (!report.ok) throw new Error(report.error ?? report.layers.find((l) => !l.usable).detail);
    await uploadLayer({ digest: layer.digest, blobs: layer.blobs, missing: missingChunks, signal: building.signal, progress: (done, total) => { maker.progress = { done, total }; } });
    if ((await fetchVerified(layer.digest, { store: true })).status !== 'ok') throw new Error('the saved layer did not verify when read back');
    made = layer.digest;
    await refreshKnown();
    maker.done(made);
    maker.notice = { kind: 'info', text: `Saved layer ${made.slice(0, 12)}…${layer.params.length ? `. It asks for ${layer.params.join(', ')} at boot` : ''}.`, action: { event: 'layer-made-use', label: 'Select it in Machine' } };
  } catch (e) {
    maker.notice = { kind: 'error', text: `Not saved: ${building.signal.aborted ? 'cancelled' : e.message}` };
  } finally {
    building = null;
    maker.busy = false;
  }
});

/** One layer from files and commands: the files are in place when a machine boots, and what it holds after the
 *  commands is saved. Files to fill in are added to the result, so building needs none of their values. */
async function buildInMachine(stack, blobs, manifests, items, steps, { cores, ramMib, spaceMib }, signal) {
  const builtOn = await stackId(stack), below = mergeStack(manifests);
  const templates = items.filter((it) => it.kind === 'file' && it.template);
  const files = items.filter((it) => !templates.includes(it));
  if (templates.length) await buildLayer(templates, below, builtOn); // what is wrong with them should show before the long part
  const draft = files.length ? await buildLayer(files, below, builtOn) : null;
  // The layers under it may have templates of their own, and those are part of the machine.
  await loadSecrets();
  const needed = paramsOf(manifests);
  const missing = needed.filter((n) => !hasSecret(n));
  if (missing.length) throw new Error(`what it is built on needs ${missing.join(', ')}: save it under Secrets first`);
  if (needed.length) maker.log(`secrets given to this machine: ${needed.join(', ')}`);
  const data = await templateData(manifests);
  const { wasm, threads, kernel, initrd, net, cmdline } = await machineParts(cores, ramMib);
  if (cores > 1 && !threads) maker.log(`note: the ${cores} cores take turns here, which is no faster than one`);
  if (!net) maker.log('note: no relay, so this machine has no network');
  const run = await runCommands({
    start: {
      type: 'start', wasm, kernel, initrd, net, cmdline: `${cmdline} quiet`, ramMib, cores, threads, nojit: new URLSearchParams(location.search).has('nojit'),
      fs: { base: stack[0], layers: stack.slice(1), blobs: [...blobs, ...data, ...(draft?.blobs ?? []).map((b) => b.bytes)], params: secretsFor(needed), draft: draft?.digest, spaceMib, ahead: toLoadAhead(manifests), storeUrl: STORE },
    },
    transfer: [wasm, kernel, initrd], commands: steps, log: (line) => maker.log(line), signal,
  });
  if (!run.digest && !templates.length) throw new Error('the commands changed nothing');
  if (!run.digest) return buildLayer(templates, below, builtOn);
  const manifest = parseManifest(new TextDecoder().decode(run.blobs.find((b) => b.digest === run.digest).bytes));
  // Of the files' data, keep what the commands left in place.
  const used = new Set(manifest.entries.flatMap((e) => e.chunks.map((c) => c.digest)));
  const layer = { digest: run.digest, params: [], blobs: [...(draft?.blobs ?? []).filter((b) => used.has(b.digest)), ...run.blobs.filter((b) => used.has(b.digest) || b.digest === run.digest)] };
  return templates.length ? joinLayers(layer, await buildLayer(templates, mergeStack([...manifests, manifest]), builtOn)) : layer;
}

app.addEventListener('layer-made-use', () => {
  if (running) return setStatus('stop the machine first', true);
  showView('machine');
  showScreen('setup');
  builder.emit('layer-use', { digest: made });
});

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
    } else if (m.type === 'commit-failed') {
      setStatus('not committed', true);
      showStack(true);
      renderPanel({ kind: 'error', text: m.message });
    } else if (m.type === 'changes') {
      changesView.changes = m.changes;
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
  ran = [...booted];
  changesView.changes = null;
  $('machine').reset();
  $('machine').stackBytes = hasFs ? builder.stack.filter((l) => booted.includes(l.digest)).reduce((n, l) => n + (l.bytes || 0), 0) : 0;
  setRunning(true);
  showView('machine');
  showScreen('console');
}

function stop() {
  worker?.terminate();
  worker = null;
  sampling = false;
  feat.runtime = feat.jit = null;
  renderFeatures();
  setRunning(false);
}

/** What every machine needs besides its disk. */
async function machineParts(cores, ramMib) {
  const image = catalog.kernels.find((k) => k.id === $('kernel').value);
  if (!image) throw new Error('the server offers no kernel. Run `make linux` there.');
  if (!catalog.initramfs) throw new Error('the server offers no initramfs. Run `make layer` there.');
  const [{ wasm, threads }, kernel, initrd] = await Promise.all([machineWasm(cores, ramMib), fetchBytes(image.url), fetchBytes(catalog.initramfs.url)]);
  await relayFound;
  const net = netConfig();
  // The guest has no clock of its own; certificates need a plausible date.
  const cmdline = $('cmdline').value + (net ? ` subimago.epoch=${Math.floor(Date.now() / 1000)}` : '');
  return { wasm, threads, kernel, initrd, net, cmdline };
}

/** The data of the templates in these manifests. */
async function templateData(manifests) {
  const digests = [...new Set(manifests.flatMap((p) => p.entries.filter((e) => e.template).flatMap((e) => e.chunks.map((c) => c.digest))))];
  const data = await Promise.all(digests.map((d) => fetchVerified(d)));
  if (data.some((d) => !d.bytes)) throw new Error('the data of a template is missing or damaged');
  return data.map((d) => d.bytes);
}

$('boot').onclick = async () => {
  try {
    setStatus('loading…');
    await loadCatalog();
    await refreshStack();
    if (!baseDigest) return setStatus('the server offers no base layer. Run `make layer` there.', true);
    // Never boot a stack that is not entirely valid: a bad layer would otherwise surface as odd guest errors.
    if (!info?.report.ok) {
      const bad = info?.report.layers.find((l) => !l.usable);
      return setStatus(`the layer stack is not valid${bad ? `: layer ${bad.index} is ${bad.status}` : ''}. Fix or remove it in the stack.`, true);
    }
    const misfit = info.report.layers.find((l) => l.builtOn === false);
    if (misfit) return setStatus(`layer ${misfit.index} was built on a different stack: pick a saved state, or remove it`, true);
    await loadSecrets(); // another tab may have changed them
    const needed = neededParams();
    const missing = needed.filter((n) => !hasSecret(n));
    if (missing.length) {
      $('params').querySelector(`[data-param="${missing[0]}"]`)?.focus();
      return setStatus(`enter a value for ${missing.join(', ')}`, true);
    }
    // Templates are completed when the disk is attached, so unlike other files their data has to be there by then.
    const data = await templateData(info.parsed);
    const fs = { base: baseDigest, layers: extra, blobs: [...info.manifests, ...data], params: secretsFor(needed), spaceMib: +$('disk').value, ahead: toLoadAhead(info.parsed), storeUrl: STORE };
    known = [];
    const cores = +$('cores').value, ramMib = +$('ram').value;
    const { wasm, threads, kernel, initrd, net, cmdline } = await machineParts(cores, ramMib);
    spawn({
      msg: { type: 'start', wasm, kernel, initrd, net, cmdline, ramMib, cores, threads, fs, nojit: new URLSearchParams(location.search).has('nojit') },
      transfer: [wasm, kernel, initrd],
    });
    $('commit').disabled = false;
    setStatus('booting…');
  } catch (e) {
    setStatus(e.message, true);
  }
};

$('commit').onclick = () => worker?.postMessage({ type: 'commit', known });

$('stop').onclick = () => { stop(); setStatus('stopped'); showScreen('setup'); };
$('again').onclick = () => showScreen('setup');

// Keyboard -> UART. xterm gives us the exact byte sequences a terminal would send.
term.onData((s) => {
  if (worker) {
    const data = enc.encode(s);
    worker.postMessage({ type: 'input', data }, [data.buffer]);
  }
});

// ---- start: ask the backend what there is, and validate the stack so it can be explored before booting ----
(async () => {
  try {
    await loadCatalog();
  } catch (e) {
    setStatus(`the server has no catalog (${e.message})`, true);
  }
  await loadSecrets();
  await refreshStack();
  refreshKnown();
  refreshKept();
  checkServices();
  fit.fit();
})();
