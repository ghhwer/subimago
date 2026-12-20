// Drives the real page code (web/main.js + <subimago-layers>) against the real dev store server, in jsdom.
// Optional: needs `npm i jsdom` somewhere resolvable and `make layer`; skips otherwise. The worker and xterm
// are stubbed; everything else (wasm validator, fetch, hashing, DOM) is real.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, existsSync, mkdtempSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';

const root = new URL('..', import.meta.url).pathname;
const linux = `${root}image/cache/linux/`;
const sha = (b) => createHash('sha256').update(b).digest('hex');
const wait = async (pred, what, ms = 8000) => {
  const t0 = Date.now();
  for (;;) {
    const v = await pred();
    if (v) return v;
    if (Date.now() - t0 > ms) throw new Error(`timed out waiting for ${typeof what === 'function' ? what() : what}`);
    await new Promise((r) => setTimeout(r, 25));
  }
};

let JSDOM = null;
try { ({ JSDOM } = await import('jsdom')); } catch { /* optional */ }
const ready = JSDOM && existsSync(`${linux}base.digest`) && existsSync(`${root}web/subimago.wasm`);

let server, storeDir, base, panel, $, workers;
const rows = () => [...panel.shadowRoot.querySelectorAll('tr.item')].map((r) => r.querySelector('td.name').textContent);
const click = (el) => el.dispatchEvent(new panel.ownerDocument.defaultView.MouseEvent('click', { bubbles: true }));
const tab = (name) => click([...panel.shadowRoot.querySelectorAll('nav button')].find((b) => b.textContent === name));
const cards = () => [...panel.shadowRoot.querySelectorAll('.card')];
const put = (data) => fetch(`${base}/blob/${sha(data)}`, { method: 'PUT', body: data }).then((r) => assert.ok(r.ok, String(r.status))).then(() => sha(data));
const manifest = (...lines) => `subimago-layer 1\nbuilt_on -\nsealed 0\n${lines.join('\n')}\n`;
const add = (d) => panel.dispatchEvent(new CustomEvent('layer-add', { detail: { digest: d }, bubbles: true }));
const settled = (n) => wait(() => panel.stack.length === n, `${n} layers`);

before(async () => {
  if (!ready) return;
  storeDir = mkdtempSync(`${tmpdir()}/subimago-page-`);
  cpSync(`${linux}store`, storeDir, { recursive: true });
  const port = 20000 + Math.floor(Math.random() * 20000);
  server = spawn('python3', ['-I', `${root}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: storeDir }, stdio: 'ignore' });
  base = `http://127.0.0.1:${port}`;
  await wait(() => fetch(`${base}/layers`).then((r) => r.ok, () => false), 'server');

  const html = readFileSync(`${root}web/index.html`, 'utf8');
  const dom = new JSDOM(html, { url: `${base}/`, pretendToBeVisual: true });
  const w = dom.window;
  Object.assign(globalThis, { document: w.document, customElements: w.customElements, HTMLElement: w.HTMLElement, CustomEvent: w.CustomEvent, localStorage: w.localStorage, location: w.location, requestAnimationFrame: (f) => setTimeout(f, 0) });
  Object.defineProperty(globalThis, 'navigator', { value: w.navigator, configurable: true });
  const realFetch = globalThis.fetch;
  globalThis.fetch = (u, o) => realFetch(new URL(u, `${base}/`), o);
  workers = [];
  globalThis.Worker = class { constructor() { this.sent = []; workers.push(this); } postMessage(m) { this.sent.push(m); } terminate() {} };
  globalThis.Terminal = class { loadAddon() {} open() {} reset() {} write() {} writeln() {} onData() {} focus() {} };
  globalThis.FitAddon = { FitAddon: class { fit() {} } };
  globalThis.addEventListener = () => {};
  globalThis.setInterval = () => 0; // the page re-checks the relay forever, which would keep node running
  $ = (id) => w.document.getElementById(id);
  await import('../web/main.js');
  panel = $('layers');
});

after(() => server?.kill());

test('the page says whether there is a relay', async (t) => {
  if (!ready) return t.skip('needs jsdom, `make layer` and a built web/subimago.wasm');
  const state = () => $('relaystate').textContent;
  await wait(() => state() === 'network off', () => `no relay behind this server: ${state()}`);
  const set = (url) => { $('relay').value = url; $('relay').onchange(); };
  set('http://127.0.0.1:1');
  await wait(() => state() === 'relay unreachable', () => state());
  set('');
  await wait(() => state() === 'network off', () => state());
});

test('the Machine panel shows what goes through the relay', async (t) => {
  if (!ready) return t.skip('needs jsdom, `make layer` and a built web/subimago.wasm');
  const machine = $('machine');
  const names = ['jitEntries', 'jitInstr', 'decodes', 'flushes', 'tlbMisses', 'exceptions', 'interrupts', 'blocksLive', 'blocksCompiled', 'blockCacheBytes', 'p9Requests', 'p9ReadBytes', 'p9WriteBytes', 'p9Waits', 'storeBlobs', 'storeBytes'];
  const sample = (at, received, net = true) => ({ at, instret: at, wasmBytes: 1 << 20, ram: null, jit: null, time: { run: at, compile: 0, fetch: 0, idle: 0, other: 0 }, stats: Object.fromEntries(names.map((k) => [k, 0])), fetches: { chunks: 0, bytes: 0, ms: 0, recent: [] },
    net: net ? { udp: 2, connections: 3, failed: 1, lookups: 2, pings: 4, unanswered: 1, sent: 100, received, requests: 9, open: 1, latency: 12, recent: [{ what: 'example.com:443', state: 'open', sent: 100, received }] } : null });
  machine.push(sample(0, 0));
  machine.push(sample(500, 4096));
  const text = () => machine.shadowRoot.textContent;
  assert.match(text(), /1 open of 3 connections \(1 failed\).*4 pings.*12 ms round trip/);
  assert.match(text(), /example\.com:443.*4\.0 KiB/);
  machine.reset();
  machine.push(sample(0, 0, false));
  machine.push(sample(500, 0, false));
  assert.match(text(), /booted without a relay/);
  machine.reset();
});

test('the stack is validated and shown before anything boots', async (t) => {
  if (!ready) return t.skip('needs jsdom, `make layer` and a built web/subimago.wasm');
  await settled(1);
  const [b] = panel.stack;
  assert.deepEqual([b.role, b.usable, b.status], ['base', true, 'ok']);
  assert.ok(b.entries > 100 && b.bytes > 1_000_000);
  assert.equal(cards().length, 1);
  assert.match(panel.shadowRoot.textContent, /Every layer is intact/);
});

test('browse: directories, search, and a verified file preview', async (t) => {
  if (!ready) return t.skip();
  tab('Browse');
  await wait(() => rows().includes('bin'), 'root listing');
  assert.ok(rows().indexOf('bin') < rows().indexOf('init') || !rows().includes('init'), 'directories sort first');
  click([...panel.shadowRoot.querySelectorAll('tr.item')].find((r) => r.querySelector('td.name').textContent === 'etc'));
  await wait(() => rows().includes('alpine-release'), 'etc listing');
  click([...panel.shadowRoot.querySelectorAll('tr.item')].find((r) => r.querySelector('td.name').textContent === 'alpine-release'));
  await wait(() => /^\d+\.\d+/.test(panel.shadowRoot.querySelector('pre')?.textContent ?? ''), 'preview text');
  assert.match(panel.shadowRoot.textContent, /from layer 0/);
  const q = panel.shadowRoot.querySelector('input[placeholder="find a path…"]');
  q.value = 'busybox';
  q.dispatchEvent(new (panel.ownerDocument.defaultView.Event)('input'));
  assert.ok(rows().some((r) => r === 'bin/busybox'), `search finds full paths: ${rows().slice(0, 5)}`);
});

test('a damaged layer is flagged and blocks every layer above it; removing it heals the stack', async (t) => {
  if (!ready) return t.skip();
  const good = await put(manifest('D zz-good 755 0 0 0'));
  const dmg = sha('whatever');
  writeFileSync(`${storeDir}/${dmg}`, manifest('D zz-hacked 755 0 0 0')); // bytes do not hash to the name
  add(dmg);
  await settled(2);
  assert.deepEqual([panel.stack[1].status, panel.stack[1].usable], ['corrupt', false]);
  add(good);
  await settled(3);
  assert.deepEqual(panel.stack.map((l) => l.status), ['ok', 'corrupt', 'blocked']);
  tab('Stack');
  assert.match(panel.shadowRoot.textContent, /Nothing above it can be used/);
  // the merged browse view must not show anything from or above the bad layer
  tab('Browse');
  await wait(() => rows().length > 0, 'rows');
  assert.ok(!rows().includes('zz-hacked') && !rows().includes('zz-good'), 'nothing from a bad layer or above it is listed');
  // and the machine must not boot on it
  click($('boot'));
  await wait(() => /not valid: layer 1 is corrupt/.test($('status').textContent), 'boot refusal');
  assert.equal(workers.length, 0, 'no machine was started');
  panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: dmg }, bubbles: true }));
  await wait(() => panel.stack.length === 2 && panel.stack.every((l) => l.usable), 'healed stack');
  assert.deepEqual(panel.stack.map((l) => l.status), ['ok', 'ok']);
});

test('a layer whose data is missing from the store is incomplete, not usable', async (t) => {
  if (!ready) return t.skip();
  const ghost = sha('chunk that was never uploaded');
  const l = await put(manifest(`F lost 644 0 0 0 5 ${ghost}:5`));
  add(l);
  await settled(3);
  assert.equal(panel.stack[2].status, 'incomplete');
  assert.match(panel.stack[2].detail, /1 data chunk/);
  panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: l }, bubbles: true }));
  await settled(2);
});

test('"browse this layer" shows the layer\'s own diff, including files under unlisted parents and deletions', async (t) => {
  if (!ready) return t.skip();
  const l = await put(manifest('W etc/motd', 'D opt/zzsub 755 0 0 0', 'F opt/zzsub/f 644 0 0 0 0 -'));
  add(l);
  await settled(3);
  tab('Stack');
  const card = cards()[0]; // top of the stack
  click([...card.querySelectorAll('button')].find((b) => b.textContent === 'browse this layer'));
  const names = () => rows().map((r) => r.replace(/ \((context|deleted)\)$/, ''));
  await wait(() => names().includes('opt'), () => 'diff root listing: rows=' + JSON.stringify(rows()) + ' stack=' + JSON.stringify(panel.stack.map((x) => [x.status, x.detail])) + ' text=' + panel.shadowRoot.textContent.replace(/\s+/g, ' ').slice(-200));
  assert.deepEqual(names().sort(), ['etc', 'opt'], 'only what this layer touches, not the whole base');
  click([...panel.shadowRoot.querySelectorAll('tr.item')].find((r) => r.querySelector('td.name').textContent.startsWith('etc')));
  await wait(() => /motd/.test(panel.shadowRoot.textContent) && /deleted/.test(panel.shadowRoot.textContent), 'whiteout listed');
  click([...panel.shadowRoot.querySelectorAll('.crumbs span')][0]);
  click([...panel.shadowRoot.querySelectorAll('tr.item')].find((r) => r.querySelector('td.name').textContent.startsWith('opt')));
  await wait(() => rows().some((r) => r.startsWith('zzsub')), 'file under an unlisted parent');
  panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: l }, bubbles: true }));
  await settled(2);
  tab('Browse');
});

test('boot passes only validated manifests; commit uploads chunks then the manifest, and the layer joins the stack', async (t) => {
  if (!ready) return t.skip();
  click($('boot'));
  await wait(() => workers.length === 1, 'worker spawn', 30000);
  const start = workers[0].sent[0];
  assert.equal(start.type, 'start');
  assert.equal(start.fs.base, panel.stack[0].digest);
  assert.deepEqual(start.fs.layers, [panel.stack[1].digest]);
  assert.equal(start.fs.blobs.length, 2, 'manifests only: data streams later');
  assert.equal(start.fs.storeUrl, 'blob/');
  assert.equal($('commit').disabled, false);
  assert.ok(panel.stack.every((l) => l.running), 'both layers are marked as part of the running guest');

  // The feature strip shows what the worker says it is running.
  workers[0].onmessage({ data: { type: 'features', bits: 64, ramMib: 256, jit: true, jitWhy: null, sbi: true } });
  workers[0].onmessage({ data: { type: 'status', state: 'running', instret: 1e6, ms: 100, fetchedBytes: 0, jit: { blocks: 7, bytes: 2048 } } });
  const strip = () => $('features').textContent;
  assert.match(strip(), /guest memory 64-bit/);
  assert.match(strip(), /JIT on · 7 blocks · 2 KiB/);
  assert.match(strip(), /root layered 9p/);
  assert.match(strip(), /layer data streamed lazily/);

  // The worker reports a commit: one chunk, one manifest.
  const chunk = Buffer.from('written by the guest');
  const m = manifest(`F guest.txt 644 0 0 0 ${chunk.length} ${sha(chunk)}:${chunk.length}`);
  const digest = sha(m);
  workers[0].onmessage({ data: { type: 'commit', digest, blobs: [{ digest: sha(chunk), bytes: new Uint8Array(chunk) }, { digest, bytes: new Uint8Array(Buffer.from(m)) }] } });
  await wait(() => existsSync(`${storeDir}/${digest}`), 'manifest uploaded');
  assert.ok(existsSync(`${storeDir}/${sha(chunk)}`), 'chunk uploaded too');
  await wait(() => panel.stack.length === 3 && panel.stack[2].usable, 'layer in stack');
  assert.equal(panel.stack[2].role, 'session');
  assert.ok(JSON.parse(localStorage.getItem('subimago.layers')).includes(digest), 'remembered across reloads');
});

test('the machine panel turns worker samples into rates, memory and disk figures', async (t) => {
  if (!ready) return t.skip();
  click($('machinetoggle'));
  assert.deepEqual(workers[0].sent.at(-1), { type: 'telemetry', on: true });
  const stats = (k) => ({ jitEntries: 100 * k, jitInstr: 800_000 * k, decodes: 10 * k, flushes: 0, tlbMisses: 50 * k, exceptions: 4 * k, interrupts: 2 * k, blocksLive: 9, blocksCompiled: 4, blockCacheBytes: 1 << 20, p9Requests: 3 * k, p9ReadBytes: 4096 * k, p9WriteBytes: 0, p9Waits: 1, storeBlobs: 2, storeBytes: 2048 });
  const sample = (k) => ({ type: 'telemetry', at: 1000 * k, instret: 1e6 * k, stats: stats(k),
    time: { run: 750 * k, compile: 0, fetch: 0, other: 0, idle: 250 * k }, jit: { modules: 4, bytes: 4096, installMs: 2 },
    wasmBytes: 64 << 20, ram: { cells: new Float32Array(512).fill(0.5), usedBytes: 8 << 20, totalBytes: 32 << 20 },
    fetches: { chunks: 1, bytes: 65536 * k, ms: 5, recent: [{ digest: 'abcdef012345', bytes: 65536, ms: 5 }] } });
  workers[0].onmessage({ data: sample(1) });
  workers[0].onmessage({ data: sample(2) });
  const text = $('machine').shadowRoot.textContent;
  assert.match(text, /speed1\.0 MIPS/);
  assert.match(text, /compiled80%/);
  assert.match(text, /running guest code75%/);
  assert.match(text, /guest RAM32\.0 MiB/);
  assert.match(text, /abcdef012345/);
  // A nearly idle guest reads as idle, with its trickle of instructions not rounded to zero.
  workers[0].onmessage({ data: { ...sample(3), instret: 2.3e6, time: { run: 1505, compile: 0, fetch: 0, other: 0, idle: 1495 } } });
  assert.match($('machine').shadowRoot.textContent, /guest MIPS0\.30/);
  click($('machinetoggle'));
  assert.deepEqual(workers[0].sent.at(-1), { type: 'telemetry', on: false });
});

test('a failed upload is reported with a retry, never silently dropped', async (t) => {
  if (!ready) return t.skip();
  const bytes = new Uint8Array(Buffer.from('payload'));
  const lie = sha('different bytes');
  workers[0].onmessage({ data: { type: 'commit', digest: lie, blobs: [{ digest: lie, bytes }] } });
  await wait(() => /not uploaded/.test($('status').textContent), 'failure status');
  assert.match(panel.shadowRoot.textContent, /Committed, but not saved/);
  assert.ok(panel.shadowRoot.querySelector('.notice button'), 'retry button offered');
  assert.ok(!existsSync(`${storeDir}/${lie}`), 'the server refused the mismatched blob');
});

test('changes tab shows what a commit would capture', async (t) => {
  if (!ready) return t.skip();
  tab('Changes');
  click([...panel.shadowRoot.querySelectorAll('button')].find((b) => b.textContent === 'Refresh'));
  assert.ok(workers[0].sent.some((m) => m.type === 'changes'));
  workers[0].onmessage({ data: { type: 'changes', changes: [{ kind: 'A', size: 20, path: 'opt/new' }, { kind: 'D', size: 0, path: 'etc/motd' }] } });
  await wait(() => /opt\/new/.test(panel.shadowRoot.textContent), 'changes list');
  assert.match(panel.shadowRoot.textContent, /2 change/);
});

test('verify-all-data downloads and hashes every chunk, and catches a damaged one', async (t) => {
  if (!ready) return t.skip();
  // drop the layer whose upload failed in the previous test, so the stack is healthy again
  for (const l of panel.stack.filter((x) => x.status === 'missing')) panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: l.digest }, bubbles: true }));
  await wait(() => panel.stack.every((l) => l.usable), 'healthy stack');
  const baseManifest = readFileSync(`${storeDir}/${panel.stack[0].digest}`, 'utf8');
  const victim = [...baseManifest.matchAll(/ ([0-9a-f]{64}):\d+/g)].map((m) => m[1]).find((d) => statLen(`${storeDir}/${d}`) < 10_000);
  const original = readFileSync(`${storeDir}/${victim}`);
  writeFileSync(`${storeDir}/${victim}`, Buffer.concat([original, Buffer.from('x')]));
  panel.dispatchEvent(new CustomEvent('verify-data', { bubbles: true }));
  await wait(() => /chunks are missing or damaged/.test(panel.shadowRoot.textContent), `verify result (victim ${victim}; ${panel.shadowRoot.querySelector('.notice')?.textContent})`, 60000);
  assert.ok(panel.stack.some((l) => !l.usable), 'the layer holding it is no longer usable');
  writeFileSync(`${storeDir}/${victim}`, original);
  panel.dispatchEvent(new CustomEvent('verify-data', { bubbles: true }));
  await wait(() => /verified/.test(panel.shadowRoot.textContent), () => 'clean verify: ' + panel.shadowRoot.querySelector('.notice')?.textContent + JSON.stringify(panel.stack.map((l) => l.status)), 60000);
  assert.ok(panel.stack.every((l) => l.usable));
});

function statLen(p) { return readFileSync(p).length; }
