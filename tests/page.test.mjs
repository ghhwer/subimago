// Drives the real page code (web/main.js + its panels) against the real dev store server, in jsdom.
// Optional: needs `npm i jsdom fake-indexeddb` somewhere resolvable and `make layer`; skips otherwise. The worker and xterm
// are stubbed; everything else (wasm validator, fetch, hashing, DOM) is real.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { cpSync, existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, utimesSync, writeFileSync, symlinkSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { fakeAgent } from './fake-agent.mjs';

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
let storage = false; // IndexedDB, which jsdom lacks. Without it the page keeps nothing, and the rest must work the same
try { await import('fake-indexeddb/auto'); storage = true; } catch { /* optional */ }
const fetched = []; // every URL the page asked for
const ready = JSDOM && existsSync(`${linux}base.digest`) && existsSync(`${root}sdk/subimago.wasm`);

let server, storeDir, base, panel, catalog, $, workers;
const rows = () => [...catalog.shadowRoot.querySelectorAll('tr.item')].map((r) => r.querySelector('td.name').textContent);
const click = (el) => el.dispatchEvent(new panel.ownerDocument.defaultView.MouseEvent('click', { bubbles: true }));
const tab = (name) => click([...catalog.shadowRoot.querySelectorAll('nav button')].find((b) => b.textContent === name));
const active = (id) => $(id).classList.contains('active');
const cards = () => [...panel.shadowRoot.querySelectorAll('.card.in-stack')];
const card = (el, d) => el.shadowRoot.querySelector(`.card[data-digest="${d}"]`);
const button = (el, label) => [...el.querySelectorAll('button')].find((b) => b.textContent === label);
const put = (data) => fetch(`${base}/blob/${sha(data)}`, { method: 'PUT', body: data }).then((r) => assert.ok(r.ok, String(r.status))).then(() => sha(data));
const manifest = (...lines) => `subimago-layer 1\nbuilt_on -\nsealed 0\n${lines.join('\n')}\n`;
const add = (d) => panel.dispatchEvent(new CustomEvent('layer-add', { detail: { digest: d }, bubbles: true }));
const settled = (n) => wait(() => panel.stack.length === n, `${n} layers`);

before(async () => {
  if (!ready) return;
  storeDir = mkdtempSync(`${tmpdir()}/subimago-page-`);
  cpSync(`${linux}store`, storeDir, { recursive: true });
  const images = mkdtempSync(`${tmpdir()}/subimago-page-images-`); // the names of layers are kept there
  for (const n of ['Image', 'initramfs-9p.cpio.gz', 'base.digest', 'demo.digest']) if (existsSync(linux + n)) symlinkSync(linux + n, `${images}/${n}`);
  const free = createServer().listen(0, '127.0.0.1');
  await once(free, 'listening');
  const { port } = free.address();
  await new Promise((r) => free.close(r));
  server = spawn('python3', ['-I', `${root}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: storeDir, SUBIMAGO_IMAGES: images }, stdio: 'ignore' });
  base = `http://127.0.0.1:${port}`;
  await wait(() => fetch(`${base}/layers`).then((r) => r.ok, () => false), 'server');

  const html = readFileSync(`${root}web/index.html`, 'utf8');
  const dom = new JSDOM(html, { url: `${base}/`, pretendToBeVisual: true });
  const w = dom.window;
  Object.assign(globalThis, { document: w.document, customElements: w.customElements, HTMLElement: w.HTMLElement, CustomEvent: w.CustomEvent, localStorage: w.localStorage, location: w.location, requestAnimationFrame: (f) => setTimeout(f, 0) });
  Object.defineProperty(globalThis, 'navigator', { value: w.navigator, configurable: true });
  const realFetch = globalThis.fetch;
  // The SDK finds its wasm next to itself, which is on disk here and under /sdk/ in a browser.
  const served = (u) => new URL(String(u).replace(new URL('../sdk/', import.meta.url).href, `${base}/sdk/`), `${base}/`);
  globalThis.fetch = (u, o) => { fetched.push(String(u)); return realFetch(served(u), o); };
  workers = [];
  globalThis.Worker = class { constructor() { this.sent = []; workers.push(this); } postMessage(m) { this.sent.push(m); } terminate() {} };
  globalThis.Terminal = class { cols = 80; rows = 24; text = ''; loadAddon() {} open(el) { el.term = this; } reset() { this.text = ''; } write(d) { this.text += new TextDecoder().decode(d); } writeln(l) { this.text += `${l}\n`; } onData(f) { this.type = f; } onResize() {} focus() {} dispose() {} };
  globalThis.FitAddon = { FitAddon: class { fit() {} } };
  globalThis.addEventListener = () => {};
  globalThis.confirm = () => true;
  globalThis.setInterval = () => 0; // the page re-checks the relay forever, which would keep node running
  $ = (id) => w.document.getElementById(id);
  await import('../web/main.js');
  panel = $('layers'); // the stack being put together; its events are what the tests send
  catalog = $('catalog');
});

after(async () => {
  if (server && server.exitCode === null) {
    const ended = once(server, 'exit');
    server.kill();
    await ended;
  }
  if (storeDir) rmSync(storeDir, { recursive: true }); // a copy of the whole store
});

test('the page says whether there is a relay', async (t) => {
  if (!ready) return t.skip('needs jsdom, `make layer` and a built sdk/subimago.wasm');
  const state = () => $('relaystate').textContent;
  await wait(() => state() === 'network off', () => `no relay behind this server: ${state()}`);
  const set = (url) => { $('relay').value = url; $('relay').onchange(); };
  set('http://127.0.0.1:1');
  await wait(() => state() === 'relay unreachable', () => state());
  set('');
  await wait(() => state() === 'network off', () => state());
});

test('the performance sidebar shows what goes through the relay', async (t) => {
  if (!ready) return t.skip('needs jsdom, `make layer` and a built sdk/subimago.wasm');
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
  if (!ready) return t.skip('needs jsdom, `make layer` and a built sdk/subimago.wasm');
  await settled(1);
  const [b] = panel.stack;
  assert.deepEqual([b.role, b.usable, b.status], ['base', true, 'ok']);
  assert.ok(b.entries > 100 && b.bytes > 1_000_000);
  await wait(() => cards().length === 1, 'the base in the tree');
  assert.match(cards()[0].textContent, /base · protected.*selected/);
});

test('browse: directories, search, and a verified file preview', async (t) => {
  if (!ready) return t.skip();
  click($('tab-catalog'));
  tab('Layers');
  await wait(() => card(catalog, panel.stack[0].digest), 'listed');
  click(button(card(catalog, panel.stack[0].digest), 'browse stack'));
  await wait(() => rows().includes('bin'), 'root listing');
  assert.ok(rows().indexOf('bin') < rows().indexOf('init') || !rows().includes('init'), 'directories sort first');
  click([...catalog.shadowRoot.querySelectorAll('tr.item')].find((r) => r.querySelector('td.name').textContent === 'etc'));
  await wait(() => rows().includes('alpine-release'), 'etc listing');
  click([...catalog.shadowRoot.querySelectorAll('tr.item')].find((r) => r.querySelector('td.name').textContent === 'alpine-release'));
  await wait(() => /^\d+\.\d+/.test(catalog.shadowRoot.querySelector('pre')?.textContent ?? ''), 'preview text');
  assert.match(catalog.shadowRoot.textContent, /from layer 0/);
  const q = catalog.shadowRoot.querySelector('input[placeholder="find a path…"]');
  q.value = 'busybox';
  q.dispatchEvent(new (catalog.ownerDocument.defaultView.Event)('input'));
  assert.ok(rows().some((r) => r === 'bin/busybox'), `search finds full paths: ${rows().slice(0, 5)}`);
});

test('data no layer uses is shown in the catalog and cleaned up on request', async (t) => {
  if (!ready) return t.skip();
  const d = sha('left behind');
  writeFileSync(`${storeDir}/${d}`, 'left behind');
  utimesSync(`${storeDir}/${d}`, 1e9, 1e9);
  click($('tab-catalog'));
  tab('Layers');
  const prune = await wait(() => catalog.shadowRoot.querySelector('#prune'), 'the offer to clean up');
  assert.match(catalog.shadowRoot.textContent, /blobs \(.*\) belong to no layer/);
  click(prune);
  await wait(() => !existsSync(`${storeDir}/${d}`), 'removed');
  await wait(() => !catalog.shadowRoot.querySelector('#prune'), 'nothing left to offer');
  assert.ok(panel.stack.every((l) => l.usable));
});

test('picking another stack while one is being checked never mixes the two up', async (t) => {
  if (!ready) return t.skip();
  await settled(1);
  const l = await put(manifest('D quick 755 0 0 0'));
  const remove = () => panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: l }, bubbles: true }));
  add(l);
  add(l);
  await settled(2); // once, however often it was clicked
  remove();
  await settled(1);
  const fast = globalThis.fetch, seen = new Set();
  globalThis.fetch = async (u, o) => { if (String(u).startsWith('blob/')) await new Promise((r) => setTimeout(r, 300)); return fast(u, o); };
  let watch = setTimeout(function look() { panel.stack.forEach((x) => seen.add(x.status)); watch = setTimeout(look, 2); }, 0);
  try {
    remove(); // not in it, but the stack is checked again
    add(l);   // arrives while that waits for the base
    await settled(2);
    await new Promise((r) => setTimeout(r, 700));
  } finally { clearTimeout(watch); globalThis.fetch = fast; }
  assert.deepEqual([...seen], ['ok']);
  remove();
  await settled(1);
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
  assert.match(panel.shadowRoot.textContent, /Nothing above it can be used/);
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
  click($('tab-catalog'));
  tab('Layers');
  await wait(() => card(catalog, l), 'listed in the catalog');
  assert.equal(button(card(catalog, l), 'use'), undefined, 'the catalog does not set up machines');
  assert.doesNotMatch(catalog.shadowRoot.querySelector('section').textContent, /in stack|running|selected/);
  click(button(card(catalog, l), 'browse stack'));
  assert.equal(catalog.shadowRoot.querySelector('#merged').disabled, true, 'nothing recorded under it to merge');
  const names = () => rows().map((r) => r.replace(/ \((context|deleted)\)$/, ''));
  await wait(() => names().includes('opt'), () => 'diff root listing: rows=' + JSON.stringify(rows()) + ' stack=' + JSON.stringify(panel.stack.map((x) => [x.status, x.detail])) + ' text=' + catalog.shadowRoot.textContent.replace(/\s+/g, ' ').slice(-200));
  assert.deepEqual(names().sort(), ['etc', 'opt'], 'only what this layer touches, not the whole base');
  click([...catalog.shadowRoot.querySelectorAll('tr.item')].find((r) => r.querySelector('td.name').textContent.startsWith('etc')));
  await wait(() => /motd/.test(catalog.shadowRoot.textContent) && /deleted/.test(catalog.shadowRoot.textContent), 'whiteout listed');
  click([...catalog.shadowRoot.querySelectorAll('.crumbs span')][0]);
  click([...catalog.shadowRoot.querySelectorAll('tr.item')].find((r) => r.querySelector('td.name').textContent.startsWith('opt')));
  await wait(() => rows().some((r) => r.startsWith('zzsub')), 'file under an unlisted parent');
  panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: l }, bubbles: true }));
  await settled(2);
  click($('tab-machine'));
});

test('the catalog deletes unused layers and protects the base', async (t) => {
  if (!ready) return t.skip();
  const a = await put(manifest('D zz-a 755 0 0 0'));
  const b = await put(manifest('D zz-b 755 0 0 0'));
  add(a);
  await settled(3);
  tab('Layers');
  const del = (d) => button(card(catalog, d), 'delete');
  await wait(() => card(catalog, b), 'store listing');
  const baseDigest = panel.stack[0].digest;
  assert.match(card(catalog, baseDigest).textContent, /base · protected/);
  assert.equal(del(baseDigest), undefined, 'no delete button on the base');
  assert.equal(del(a).disabled, false, 'what is picked for the next machine does not tie the catalog down');
  click(del(b));
  await wait(() => !existsSync(`${storeDir}/${b}`) && !card(catalog, b), 'deleted');
  panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: a }, bubbles: true }));
  await settled(2);
});

test('a base is picked from the tree, and no base goes on top of another', async (t) => {
  if (!ready || !existsSync(`${linux}demo.digest`)) return t.skip('needs `make layer`');
  const alpine = panel.stack.map((l) => l.digest);
  const hello = readFileSync(`${linux}demo.digest`, 'utf8').trim();
  click(button(card(panel, hello), 'select'));
  await wait(() => panel.stack[0]?.digest === hello, 'hello base');
  assert.deepEqual([panel.stack.length, panel.stack[0].usable], [1, true]);
  add(alpine[0]);
  await wait(() => /pick it as the base/.test($('status').textContent), 'a base does not go on top of another');
  assert.equal((await fetch(`${base}/layers/${hello}`, { method: 'DELETE' })).status, 403);
  click(button(card(panel, alpine[0]), 'select'));
  await wait(() => panel.stack[0]?.digest === alpine[0], 'back to alpine');
  for (const d of alpine.slice(1)) { add(d); await wait(() => panel.stack.some((l) => l.digest === d), 'restored'); }
});

test('one health indicator, and saved states that bring their dependencies with them', async (t) => {
  if (!ready) return t.skip();
  await wait(() => $('healthsummary').textContent === 'services ok', () => $('healthsummary').textContent);
  $('relay').value = 'http://127.0.0.1:1';
  $('relay').onchange();
  await wait(() => $('healthsummary').textContent === 'degraded: relay', () => $('healthsummary').textContent);
  $('relay').value = '';
  $('relay').onchange();
  await wait(() => $('healthsummary').textContent === 'services ok', 'healthy again');

  const root = panel.stack[0].digest, saved = panel.stack.slice(1).map((l) => l.digest);
  const clear = async () => { for (const l of panel.stack.slice(1).reverse()) panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: l.digest }, bubbles: true })); await settled(1); };
  await clear();
  const on = (...stack) => sha(`subimago-stack 1\n${stack.map((d) => `${d}\n`).join('')}`);
  const layer = (stack, name) => put(manifest(`D ${name} 755 0 0 0`).replace('built_on -', `built_on ${on(...stack)}`));
  const a = await layer([root], 'zz-first');
  const b = await layer([root, a], 'zz-second');
  add(b);
  await wait(() => /built on a different stack/.test($('status').textContent), 'b alone is refused');
  assert.equal(panel.stack.length, 1);
  const state = (d) => card(panel, d);
  await wait(() => state(b), 'the tree');
  assert.ok(state(a).nextElementSibling.contains(state(b)), 'b is nested under a');
  assert.equal(state(root).parentElement.className, 'content', 'the tree sits in one column, so only nesting indents it');
  tab('Layers');
  assert.deepEqual([...catalog.shadowRoot.querySelectorAll('nav button[aria-selected=true]')].map((x) => x.textContent), ['Layers'], 'the current tab is marked');
  click([...state(b).querySelectorAll('button')].find((x) => x.textContent === 'select'));
  await wait(() => panel.stack.length === 3 && panel.stack.every((l) => l.usable && l.builtOn !== false), 'the whole chain');
  assert.deepEqual(panel.stack.map((l) => l.digest), [root, a, b]);
  assert.equal((await fetch(`${base}/layers/${a}`, { method: 'DELETE' })).status, 409);
  click($('tab-catalog'));
  tab('Layers');
  await wait(() => card(catalog, b), 'listed');
  click(button(card(catalog, b), 'browse stack'));
  const q = (sel) => catalog.shadowRoot.querySelector(sel);
  const change = (el) => el.dispatchEvent(new (catalog.ownerDocument.defaultView.Event)('change'));
  const names = () => rows().map((r) => r.replace(/ \((context|deleted)\)$/, ''));
  assert.equal(q('#level').options.length, 3, 'only the layers of this stack');
  await wait(() => names().includes('zz-second') && names().includes('zz-first') && names().includes('bin'), 'merged');
  q('#merged').checked = false;
  change(q('#merged'));
  await wait(() => names().join() === 'zz-second', 'only what the top layer changed');
  q('#level').value = '1';
  change(q('#level'));
  await wait(() => names().join() === 'zz-first', 'only what the middle layer changed');
  q('#merged').checked = true;
  change(q('#merged'));
  await wait(() => names().includes('bin') && names().includes('zz-first'), 'merged up to the middle layer');
  assert.ok(!names().includes('zz-second'), 'nothing from above the chosen layer');
  click($('tab-machine'));
  panel.dispatchEvent(new CustomEvent('layer-remove', { detail: { digest: a }, bubbles: true }));
  await settled(1); // b went with what it was built on
  for (const d of saved) { add(d); await wait(() => panel.stack.some((l) => l.digest === d), 'restored'); }
});

test('layers are given names, which every view shows', async (t) => {
  if (!ready) return t.skip();
  const Ev = panel.ownerDocument.defaultView.Event, maker = $('maker'), q = (sel) => maker.shadowRoot.querySelector(sel);
  const type = (el, text) => { el.value = text; el.dispatchEvent(new Ev('input')); };
  const make = async (path, name) => {
    maker.notice = null;
    click(q('[data-new=dir]'));
    type(q('[data-field=path]'), path);
    type(q('#name'), name);
    click(q('#create'));
    await wait(() => /Saved layer/.test(q('.notice')?.textContent ?? ''), () => q('.notice')?.textContent);
    return q('.notice').textContent;
  };
  const called = async () => new Map((await (await fetch(`${base}/layers`)).json()).flatMap((l) => l.names.map((n) => [n, l.digest])));
  const of = (p, d) => card(p, d)?.querySelector('b.name')?.textContent;
  click($('tab-builder'));
  await wait(() => q('#on')?.options.length > 0, 'states to build on');
  assert.doesNotMatch(await make('/opt/first', 'first'), /no name/);
  const first = (await called()).get('first');
  assert.equal(q('#name').value, '', 'the next one starts without');
  assert.match(q('#on').selectedOptions[0].textContent, /first/, 'and is built on this one, by its name');
  assert.match(await make('/opt/second', 'Not Good'), /It has no name: a name is a letter/, 'saved all the same');
  const second = q('#on').value;
  click($('tab-catalog'));
  click(button(catalog.shadowRoot, 'Layers')); // it may be browsing
  await wait(() => card(catalog, second), 'both in the catalog');
  assert.deepEqual([of(catalog, first), of(panel, first), of(catalog, second)], ['first', 'first', undefined]);

  const ask = async (digest, label, answer) => { globalThis.prompt = (text, old) => { ask.old = old; return answer; }; $('status').textContent = ''; click(button(card(catalog, digest), label)); };
  await ask(second, 'name', ' second ');
  await wait(() => of(catalog, second) === 'second', 'named');
  await ask(second, 'rename', 'tools');
  await wait(() => of(catalog, second) === 'tools', 'renamed');
  assert.equal(ask.old, 'second');
  assert.deepEqual([(await called()).has('second'), (await called()).get('tools')], [false, second]);
  const yes = globalThis.confirm;
  globalThis.confirm = () => false;
  await ask(second, 'rename', 'first');
  await new Promise((r) => setTimeout(r, 50));
  assert.equal((await called()).get('first'), first, 'a name is not taken from another layer unasked');
  globalThis.confirm = yes;
  await ask(second, 'rename', 'first');
  await wait(() => of(catalog, second) === 'first' && !of(catalog, first), 'moved');
  assert.deepEqual([...(await called()).keys()], ['first']);
  await ask(second, 'rename', '');
  await wait(() => !of(catalog, second), 'removed');
  await ask(second, 'name', 'base');
  await wait(() => /could not name the layer: a name is/.test($('status').textContent), () => $('status').textContent);
  for (const d of [second, first]) { click(button(card(catalog, d), 'delete')); await wait(() => !card(catalog, d), 'deleted'); }
  assert.equal((await called()).size, 0);
});

test('a layer with a key is made in the page, asks for it before boot, and gives it to the worker only', async (t) => {
  if (!ready) return t.skip();
  const Ev = panel.ownerDocument.defaultView.Event;
  const maker = $('maker'), q = (sel) => maker.shadowRoot.querySelector(sel);
  const type = (el, text) => { el.value = text; el.dispatchEvent(new Ev('input')); };
  const saved = panel.stack.slice(1).map((l) => l.digest), root = panel.stack[0].digest;
  click($('tab-builder'));
  await wait(() => q('#on')?.options.length > 0, 'states to build on');
  assert.equal(q('#create').disabled, true, 'nothing to make yet');
  q('#on').value = root;
  q('#on').dispatchEvent(new Ev('change'));
  click(q('[data-new=file]'));
  type(q('[data-field=path]'), '/tmp/app.conf');
  type(q('textarea'), 'key={{subimago:API_KEY}}\n');
  assert.equal(q('[data-field=template]').checked, true, 'the placeholder is noticed');
  assert.match(q('.card.item').textContent, /asks for API_KEY/);
  click(q('#create'));
  await wait(() => /Not saved: .*mounts something else/.test(q('.notice')?.textContent ?? ''), 'a path nobody would see is refused');
  type(q('[data-field=path]'), '/etc/app.conf');
  click(q('#create'));
  await wait(() => /Saved layer .* asks for API_KEY/.test(q('.notice')?.textContent ?? ''), () => q('.notice')?.textContent);
  click(button(maker.shadowRoot, 'Select it in Machine'));
  await wait(() => panel.stack.length === 2 && panel.stack[1].digest !== saved[0], 'selected');
  const layer = panel.stack[1];
  assert.deepEqual([layer.usable, layer.builtOn, panel.stack[0].digest], [true, true, root]);
  await wait(() => /needs API_KEY/.test(card(panel, layer.digest).textContent), 'the card says so');

  assert.equal($('params').hidden, false);
  click($('boot'));
  await wait(() => /enter a value for API_KEY/.test($('status').textContent), () => $('status').textContent);
  assert.equal(workers.length, 0);
  type($('params').querySelector('[data-param=API_KEY]'), 'sk-page-secret');
  click($('boot'));
  await wait(() => workers.length === 1, 'worker', 30000);
  const { fs } = workers[0].sent[0];
  assert.deepEqual(fs.params, { API_KEY: 'sk-page-secret' });
  assert.equal(fs.blobs.length, 3, 'two manifests and the template');
  assert.ok(!JSON.stringify({ ...localStorage }).includes('sk-page-secret'), 'not remembered');

  workers[0].onmessage({ data: { type: 'commit-failed', message: 'commit refused: /etc/app.conf' } });
  assert.match($('running').shadowRoot.textContent, /commit refused/);
  assert.deepEqual([$('stop').disabled, $('commit').disabled], [false, false], 'the machine is still running');

  click($('stop'));
  workers.length = 0;
  click(button(card(panel, root), 'select'));
  await settled(1);
  assert.equal($('params').hidden, true);
  for (const d of saved) { add(d); await wait(() => panel.stack.some((l) => l.digest === d), 'restored'); }
});

test('a saved secret fills in by name, without being shown', async (t) => {
  if (!ready || !storage) return t.skip('needs jsdom, fake-indexeddb and `make layer`');
  const Ev = panel.ownerDocument.defaultView.Event;
  const type = (el, text) => { el.value = text; el.dispatchEvent(new Ev('input')); };
  const secrets = $('secrets'), q = (sel) => secrets.shadowRoot.querySelector(sel);
  const root = panel.stack[0].digest, before = panel.stack.slice(1).map((l) => l.digest);
  const text = 'token={{subimago:PAGE_TOKEN}}\n';
  const chunk = await put(text);
  const on = sha(`subimago-stack 1\n${root}\n`);
  const layer = await put(`subimago-layer 1\nbuilt_on ${on}\nsealed 0\nP PAGE_TOKEN\nT zz-token 600 0 0 0 ${text.length} ${chunk}:${text.length}\n`);

  click($('tab-secrets'));
  assert.ok(active('view-secrets'));
  const add = (name, value) => { type(q('[data-field=name]'), name); type(q('[data-field=value]'), value); q('[data-field=name]').form.dispatchEvent(new Ev('submit', { cancelable: true })); };
  add('not a name', 'x');
  await wait(() => /not saved: a name is/.test($('status').textContent), () => $('status').textContent);
  add('PAGE_TOKEN', 'saved-value');
  await wait(() => q('[data-secret=PAGE_TOKEN]'), 'listed');
  assert.ok(!secrets.shadowRoot.innerHTML.includes('saved-value'));

  click($('tab-machine'));
  panel.dispatchEvent(new CustomEvent('layer-use', { detail: { digest: layer }, bubbles: true }));
  const field = () => $('params').querySelector('[data-param=PAGE_TOKEN]');
  await wait(field, 'the stack asks for it');
  assert.deepEqual([field().value, field().placeholder], ['', 'saved']);
  const boot = async () => {
    workers.length = 0;
    click($('boot'));
    await wait(() => workers.length === 1, () => $('status').textContent, 30000);
    const { params } = workers[0].sent[0].fs;
    click($('stop'));
    return params;
  };
  assert.deepEqual(await boot(), { PAGE_TOKEN: 'saved-value' });
  type(field(), 'only-now');
  assert.deepEqual(await boot(), { PAGE_TOKEN: 'only-now' }, 'a typed value goes first');
  type(field(), '');
  assert.deepEqual(await boot(), { PAGE_TOKEN: 'saved-value' }, 'and does not replace the saved one');
  type(field(), 'newer');
  click(button($('params'), 'Save'));
  await wait(() => field().placeholder === 'saved' && !field().value, 'saved from the boot bar');
  assert.deepEqual(await boot(), { PAGE_TOKEN: 'newer' });

  click($('tab-secrets'));
  click(button(q('[data-secret=PAGE_TOKEN]'), 'delete'));
  await wait(() => !q('[data-secret=PAGE_TOKEN]') && field().placeholder === '', 'forgotten');
  click($('tab-machine'));
  workers.length = 0;
  click($('boot'));
  await wait(() => /enter a value for PAGE_TOKEN/.test($('status').textContent), () => $('status').textContent);
  click(button(card(panel, root), 'select'));
  await settled(1);
  for (const d of before) { panel.dispatchEvent(new CustomEvent('layer-add', { detail: { digest: d }, bubbles: true })); await wait(() => panel.stack.some((l) => l.digest === d), 'restored'); }
});

test('a cached layer is read from this browser, and a damaged copy is not used', async (t) => {
  if (!ready || !storage) return t.skip('needs jsdom, fake-indexeddb and `make layer`');
  const { keptLayers, keptBlobs, keepLayers, dropLayers } = await import('../sdk/local.js');
  const root = panel.stack[0].digest;
  const shared = await put('in both layers'), alone = await put('in one layer');
  const on = sha(`subimago-stack 1\n${root}\n`);
  const make = (...lines) => put(`subimago-layer 1\nbuilt_on ${on}\nsealed 0\n${lines.join('\n')}\n`);
  const one = await make(`F zz-a 644 0 0 0 12 ${alone}:12`, `F zz-b 644 0 0 0 14 ${shared}:14`);
  const two = await make(`F zz-b 644 0 0 0 14 ${shared}:14`);

  click($('tab-catalog'));
  tab('Layers');
  await wait(() => card(catalog, one), 'listed');
  click(button(card(catalog, one), 'cache'));
  await wait(() => button(card(catalog, one), 'uncache') && !button(catalog.shadowRoot, 'Cancel'), () => $('status').textContent, 60000);
  assert.match(card(catalog, root).textContent, /cached/, 'with what it was built on');
  assert.match(catalog.shadowRoot.querySelector('#kept').textContent, /2 layers, .*MiB/);
  assert.match(card(panel, one).textContent, /cached/);
  const kept = await keptLayers();
  assert.ok(kept.every((l) => l.complete));
  const all = kept.flatMap((l) => l.refs.map(([d]) => d));
  const copies = await keptBlobs(all);
  for (const d of all) assert.equal(sha(copies.get(d)), d);
  assert.equal(copies.get(alone).buffer.byteLength, 12, 'without the rest of the reply it came in');

  const asks = async (digest) => { fetched.length = 0; const bytes = await catalog.fetchBlob(digest); assert.equal(sha(bytes), digest); return fetched.includes(`blob/${digest}`); };
  assert.equal(await asks(alone), false);
  const db = await new Promise((r) => { const o = indexedDB.open('subimago'); o.onsuccess = () => r(o.result); });
  await new Promise((r) => { const tx = db.transaction('blobs', 'readwrite'); tx.objectStore('blobs').put(new Uint8Array(12), alone); tx.oncomplete = r; });
  db.close();
  assert.equal(await asks(alone), true, 'the store has a good one');

  await keepLayers([root, two]);
  await assert.rejects(keepLayers([root, one, await make(`F zz-c 644 0 0 0 9 ${sha('not there')}:9`)]), /404/);
  assert.deepEqual((await keptLayers()).filter((l) => !l.complete).length, 1, 'only the one that failed is partial');
  await dropLayers([one]);
  const left = await keptBlobs([one, alone, shared, two]);
  assert.deepEqual([...left.keys()].sort(), [shared, two].sort(), 'what another cached layer uses stays');
  click($('tab-catalog'));
  await wait(() => button(card(catalog, one), 'cache'), 'the catalog says so');
  click(button(catalog.shadowRoot, 'Clear cache'));
  await wait(() => !catalog.shadowRoot.querySelector('#kept'), 'cleared');
  assert.equal((await keptBlobs(all)).size, 0);
  click($('tab-machine'));
});

test('commands run in a machine of their own, and files, commands and templates make one layer', async (t) => {
  if (!ready) return t.skip();
  const Ev = panel.ownerDocument.defaultView.Event;
  const maker = $('maker'), q = (sel) => maker.shadowRoot.querySelector(sel);
  const type = (el, text) => { el.value = text; el.dispatchEvent(new Ev('input')); };
  const root = panel.stack[0].digest;
  const file = (path, text) => { click(q('[data-new=file]')); type(q('[data-field=path]'), path); type(q('textarea:not(#commands)'), text); };
  const say = (w, text) => w.onmessage({ data: { type: 'output', data: new TextEncoder().encode(text) } });
  let agent;
  const typed = () => agent.seen.map((args) => args[2]);
  // The stub takes the place of the guest: it answers each command with `reply(command)`.
  const build = async (reply) => {
    workers.length = 0;
    click(q('#create'));
    await wait(() => workers.length === 1, () => 'worker: ' + q('.notice')?.textContent, 30000);
    const w = workers[0];
    agent = fakeAgent(w, ([, , command]) => reply(command));
    say(w, 'boot messages\r\n/ # \x1b[6n');
    await wait(() => w.sent.some((m) => m.type === 'commit') || q('#create').textContent === 'Create layer', () => typed().join());
    return w;
  };
  click($('tab-builder'));
  await wait(() => q('#on')?.options.length > 0, 'states');
  q('#on').value = root;
  q('#on').dispatchEvent(new Ev('change'));
  file('/opt/tool/conf', 'plain');
  file('/opt/tool/key', '{{subimago:TOOL_KEY}}');
  type(q('#commands'), 'RUN apk add thing\necho hi');

  // A command that fails: nothing is saved, and what was entered is still there.
  await build((s) => (s.includes('apk add thing') ? { print: 'ERROR: no such package\n', status: 1 } : {}));
  await wait(() => /Not saved: .apk add thing. failed with status 1/.test(q('.notice')?.textContent ?? ''), () => q('.notice')?.textContent);
  assert.match(q('#log').textContent, /RUN apk add thing\nERROR: no such package/);
  assert.match(q('#commands').value, /echo hi/);

  // Cancelling while it boots.
  workers.length = 0;
  click(q('#create'));
  await wait(() => workers.length === 1, 'worker', 30000);
  click(q('#cancel'));
  await wait(() => /Not saved: cancelled/.test(q('.notice')?.textContent ?? ''), 'cancelled');

  const w = await build(() => ({}));
  const { fs, type: first } = w.sent[0];
  assert.deepEqual([first, fs.base, fs.layers, fs.params], ['start', root, [], {}], 'no value is asked for');
  const draft = fs.blobs.map((b) => new TextDecoder().decode(b)).find((b) => sha(b) === fs.draft);
  assert.match(draft, /F opt\/tool\/conf/);
  assert.doesNotMatch(draft, /key/, 'commands do not see a file that asks for a key');
  assert.match(typed().at(-1), /^sync/);
  // The guest's commit: the draft and what the commands did.
  const made = draft.trimEnd() + '\nD opt/tool/zz 755 0 0 0\n';
  w.onmessage({ data: { type: 'commit', digest: sha(made), blobs: [{ digest: sha(made), bytes: new Uint8Array(Buffer.from(made)) }] } });
  await wait(() => /Saved layer .* asks for TOOL_KEY/.test(q('.notice')?.textContent ?? ''), () => q('.notice')?.textContent);
  const digest = q('#on').value; // the next one goes on top of it
  const text = readFileSync(`${storeDir}/${digest}`, 'utf8');
  assert.match(text, /P TOOL_KEY\n[\s\S]*F opt\/tool\/conf .*\nT opt\/tool\/key .*\nD opt\/tool\/zz/);
  assert.ok(existsSync(`${storeDir}/${sha('plain')}`), 'the data of the files is uploaded');
  assert.ok(!existsSync(`${storeDir}/${sha(made)}`), 'the layer without the template is not');
  assert.equal(q('#commands').value, '');
  workers.length = 0;
  click($('tab-machine'));
});

test('before boot the machine is being set up, and the side panels are locked', async (t) => {
  if (!ready) return t.skip();
  assert.ok(active('view-machine') && active('setup') && !active('console'));
  for (const id of ['machinetoggle', 'changestoggle']) assert.equal($(id).disabled, true, id);
  click($('machinetoggle'));
  assert.equal($('machine').hidden, true);
});

test('boot passes only validated manifests; commit uploads chunks then the manifest, and the layer joins the stack', async (t) => {
  if (!ready) return t.skip();
  for (const [id, v] of [['ram', '512'], ['disk', '1024']]) { $(id).value = v; $(id).onchange(); }
  click($('boot'));
  await wait(() => workers.length === 1, 'worker spawn', 30000);
  const start = workers[0].sent[0];
  assert.equal(start.type, 'start');
  assert.equal(start.fs.base, panel.stack[0].digest);
  assert.deepEqual(start.fs.layers, [panel.stack[1].digest]);
  assert.equal(start.fs.blobs.length, 2, 'manifests only: data streams later');
  assert.equal(start.fs.storeUrl, `${base}/`, 'absolute: the worker is not where the page is');
  assert.deepEqual([start.ramMib, start.cores, start.fs.spaceMib], [512, 1, 1024], 'as set below, and one core');
  assert.equal(localStorage.getItem('subimago.ram'), '512', 'remembered');
  assert.equal(new Set(start.fs.ahead.map((c) => c.digest)).size, start.fs.ahead.length);
  assert.ok(start.fs.ahead.length > 50 && start.fs.ahead.every((c) => c.len > 0), 'the layers’ data, to load ahead');
  assert.equal($('commit').disabled, false);
  assert.ok(panel.stack.every((l) => l.running), 'both layers are marked as part of the running guest');
  assert.ok(active('console') && !active('setup'), 'the stack builder gives way to the console');
  assert.equal($('running').stack.length, 2, 'the running stack is shown beside it');
  assert.deepEqual([...$('running').shadowRoot.querySelectorAll('button')].map((b) => b.textContent).filter((x) => x === '✕'), [], 'and cannot be edited');
  for (const id of ['machinetoggle', 'changestoggle']) assert.equal($(id).disabled, false, id);

  // The feature strip shows what the worker says it is running.
  workers[0].onmessage({ data: { type: 'features', bits: 64, ramMib: 256, jit: true, jitWhy: null, firmware: true } });
  workers[0].onmessage({ data: { type: 'status', state: 'running', instret: 1e6, ms: 100, fetchedBytes: 0, jit: { blocks: 7, bytes: 2048 } } });
  const strip = () => $('features').textContent;
  assert.match(strip(), /guest memory 64-bit/);
  assert.match(strip(), /JIT on · 7 blocks · 2 KiB/);
  assert.match(strip(), /root layered 9p/);
  assert.match(strip(), /layer data loaded ahead/);

  // The worker reports a commit: one chunk, one manifest.
  const chunk = Buffer.from('written by the guest');
  const m = manifest(`F guest.txt 644 0 0 0 ${chunk.length} ${sha(chunk)}:${chunk.length}`);
  const digest = sha(m);
  workers[0].onmessage({ data: { type: 'commit', digest, blobs: [{ digest: sha(chunk), bytes: new Uint8Array(chunk) }, { digest, bytes: new Uint8Array(Buffer.from(m)) }] } });
  await wait(() => existsSync(`${storeDir}/${digest}`), 'manifest uploaded');
  assert.ok(existsSync(`${storeDir}/${sha(chunk)}`), 'chunk uploaded too');
  await wait(() => panel.stack.length === 3 && panel.stack[2].usable, 'layer in stack');
  assert.equal(panel.stack[2].role, 'session');
  await wait(() => $('running').stack.length === 3, 'the committed layer shows in the running stack');
  assert.equal($('left').hidden, true, 'the running stack starts collapsed');
  click($('stacktoggle'));
  assert.equal($('left').hidden, false);
  assert.equal(localStorage.getItem('subimago.stackpane'), 'open');
  click($('stacktoggle'));
  assert.equal($('left').hidden, true);
  assert.ok(JSON.parse(localStorage.getItem('subimago.layers')).includes(digest), 'remembered across reloads');
});

test('the machine panel turns worker samples into rates, memory and disk figures', async (t) => {
  if (!ready) return t.skip();
  assert.equal($('machine').hidden, true, 'the performance panel starts closed');
  assert.ok(!workers[0].sent.some((m) => m.type === 'telemetry'), 'and nothing is sampled until it is opened');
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

test('terminals have tabs, and the page goes to the first when the guest has it', async (t) => {
  if (!ready) return t.skip();
  const names = () => [...$('terms').querySelectorAll('.tab span')].map((s) => s.textContent);
  const shown = () => $('panes').querySelector('.pane.active').term;
  const selected = () => $('terms').querySelector('[aria-selected=true]').textContent;
  const [w] = workers;
  assert.deepEqual([names(), selected()], [[], 'Console'], 'the console shows the boot');
  w.onmessage({ data: { type: 'output', data: new TextEncoder().encode('booting') } });
  assert.match(shown().text, /booting/);
  const agent = fakeAgent(w, (args, stream) => { agent?.print(stream, `shell ${stream}`); });
  await wait(() => agent.streams.size === 1, 'the terminal the page asked for');
  agent.print(1, 'localhost:~# ');
  assert.deepEqual([names(), selected()], [['Terminal 1'], 'Terminal 1✕']);
  assert.match(shown().text, /localhost/);

  click($('terms').querySelector('.plus'));
  await wait(() => /shell 2/.test(shown().text), 'a second one');
  assert.deepEqual([names(), selected()], [['Terminal 1', 'Terminal 2'], 'Terminal 2✕']);
  agent.exit(2, 3);
  await wait(() => /ended with status 3/.test(shown().text), 'its end');
  assert.ok($('terms').querySelectorAll('.tab')[1].classList.contains('ended'), 'it stays, marked, until it is closed');
  click($('terms').querySelectorAll('.close')[1]);
  assert.deepEqual([names(), selected()], [['Terminal 1'], 'Terminal 1✕']);

  const before = w.sent.length;
  click($('terms').querySelector('.close'));
  assert.deepEqual([names(), selected()], [[], 'Console'], 'the console is always there');
  await new Promise((r) => setTimeout(r, 20));
  assert.doesNotMatch(shown().text, /no terminals/);
  assert.equal(w.sent.slice(before).filter((m) => m.type === 'guest' && m.data[0] === 5).length, 1, 'closing a tab ends its programs');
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

test('the changes panel shows what a commit would capture', async (t) => {
  if (!ready) return t.skip();
  click($('changestoggle'));
  assert.equal($('changes').hidden, false);
  assert.equal(workers[0].sent.at(-1).type, 'changes', 'opening it asks for them');
  workers[0].onmessage({ data: { type: 'changes', changes: [{ kind: 'A', size: 20, path: 'opt/new' }, { kind: 'D', size: 0, path: 'etc/motd' }] } });
  const text = () => $('changes').shadowRoot.textContent;
  await wait(() => /opt\/new/.test(text()), 'changes list');
  assert.match(text(), /2 change/);
});

test('stopping locks the side panels again and goes back to setting up', async (t) => {
  if (!ready) return t.skip();
  click($('stop'));
  assert.ok(active('setup') && !active('console'));
  assert.equal($('changes').hidden, true);
  for (const id of ['machinetoggle', 'changestoggle']) assert.equal($(id).disabled, true, id);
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
