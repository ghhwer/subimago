// Drives the demo app (examples/demo) against the real subimago-server, in jsdom.
// Optional: needs `npm i jsdom fake-indexeddb` somewhere resolvable and `make web`; skips otherwise. The worker and xterm
// are stubbed; everything else (fetch, hashing, DOM) is real.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { fakeAgent } from './fake-agent.mjs';
import { makeRelease, push, sha, startServer } from './start-server.mjs';

const root = new URL('..', import.meta.url).pathname;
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
const ready = JSDOM && existsSync(`${root}sdk/subimago.wasm`);

let server, demo, base, page, picker, $, workers;
const click = (el) => el.dispatchEvent(new picker.ownerDocument.defaultView.MouseEvent('click', { bubbles: true }));
const active = (id) => $(id).classList.contains('active');
const card = (name) => picker.shadowRoot.querySelector(`[data-release="${name}"]`);
const button = (el, label) => [...el.querySelectorAll('button')].find((b) => b.textContent === label);
const status = (re) => wait(() => re.test($('status').textContent), () => $('status').textContent);
const pick = (which) => picker.dispatchEvent(new CustomEvent('release-use', { detail: { which }, bubbles: true }));
const selected = (name, version) => wait(() => /selected/.test(card(name)?.textContent) && card(name).querySelector('select').value === `${name}@${version}`, `${name}@${version}`);
const plain = makeRelease({ name: 'acme/plain', layers: [['F a 644 0 0 0 {shared}', 'F b 644 0 0 0 {only in 0.1.0}']] });
const newer = makeRelease({ name: 'acme/plain', version: '0.2.0', layers: [['F a 644 0 0 0 {shared}', 'F c 644 0 0 0 {only in 0.2.0}'], ['D zz 755 0 0 0']] });

before(async () => {
  if (!ready) return;
  server = await startServer('--network-token', 't0k');
  base = server.url;
  // The app comes from another address than the releases.
  demo = spawn('python3', ['-I', `${root}examples/demo/serve.py`, '0', `${base}/`], { stdio: ['ignore', 'pipe', 'inherit'] });
  page = await new Promise((resolve) => demo.stdout.on('data', (d) => resolve(/(http:\/\/\S+)\//.exec(d)[1])));

  const html = readFileSync(`${root}examples/demo/index.html`, 'utf8');
  const dom = new JSDOM(html, { url: `${page}/`, pretendToBeVisual: true });
  const w = dom.window;
  Object.assign(globalThis, { document: w.document, customElements: w.customElements, HTMLElement: w.HTMLElement, CustomEvent: w.CustomEvent, localStorage: w.localStorage, location: w.location, requestAnimationFrame: (f) => setTimeout(f, 0) });
  Object.defineProperty(globalThis, 'navigator', { value: w.navigator, configurable: true });
  const realFetch = globalThis.fetch;
  // The SDK finds its wasm next to itself, which is on disk here and under /sdk/ in a browser.
  const served = (u) => new URL(String(u).replace(new URL('../sdk/', import.meta.url).href, `${page}/sdk/`), `${page}/`);
  globalThis.fetch = (u, o) => { fetched.push(String(u)); return realFetch(served(u), o); };
  workers = [];
  globalThis.Worker = class { constructor() { this.sent = []; workers.push(this); } postMessage(m) { this.sent.push(m); } terminate() {} };
  globalThis.Terminal = class { cols = 80; rows = 24; text = ''; loadAddon() {} open(el) { el.term = this; } reset() { this.text = ''; } write(d) { this.text += new TextDecoder().decode(d); } writeln(l) { this.text += `${l}\n`; } onData(f) { this.type = f; } onResize() {} focus() {} dispose() {} };
  globalThis.FitAddon = { FitAddon: class { fit() {} } };
  globalThis.addEventListener = () => {};
  globalThis.confirm = () => true;
  globalThis.setInterval = () => 0; // the page re-checks the server forever, which would keep node running
  $ = (id) => w.document.getElementById(id);
  await import('../examples/demo/main.js');
  picker = $('picker');
});

after(async () => {
  await server?.stop();
  if (demo) { const ended = once(demo, 'exit'); demo.kill(); await ended; }
});

test('the network is on unless the user turns it off, and the page says whether there is one', async (t) => {
  if (!ready) return t.skip('needs jsdom and a built sdk/subimago.wasm');
  const says = (text) => wait(() => $('networkstate').textContent === text, () => `${text}, not ${$('networkstate').textContent}`);
  assert.equal($('network').checked, true);
  await says('token refused'); // the server wants one
  const turn = (on) => { $('network').checked = on; $('network').onchange(); };
  turn(false);
  await says('off');
  assert.equal(localStorage.getItem('subimago.network'), 'off', 'remembered');
  $('token').value = 't0k';
  turn(true);
  await says('up');
});

test('the performance sidebar shows what goes through the relay', async (t) => {
  if (!ready) return t.skip('needs jsdom and a built sdk/subimago.wasm');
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
  assert.match(text(), /booted without one/);
  machine.reset();
});

test('asking for cores that the page cannot give is warned of', async (t) => {
  if (!ready) return t.skip('needs jsdom and a built sdk/subimago.wasm');
  const choose = (id, v) => { $(id).value = v; $(id).onchange(); };
  // jsdom is not cross-origin isolated.
  choose('cores', '4');
  assert.ok(!$('coreswarning').hidden);
  assert.match($('coreswarning').textContent, /cannot have several cores.*cross-origin isolated.*Cross-Origin-Opener-Policy/);
  choose('cores', '1');
  assert.ok($('coreswarning').hidden);
});

test('a server without releases says what to do, and what is pushed shows', async (t) => {
  if (!ready) return t.skip('needs jsdom and a built sdk/subimago.wasm');
  await wait(() => /None yet.*subimago push/.test(picker.shadowRoot.textContent), 'nothing');
  click($('boot'));
  await status(/no releases.*subimago push/);
  await push(server, plain);
  await push(server, newer);
  await push(server, makeRelease({ name: 'acme/plain', version: 'dev' }));
  click(button(picker.shadowRoot, 'Refresh'));
  await selected('acme/plain', '0.2.0');
  assert.deepEqual([...card('acme/plain').querySelectorAll('option')].map((o) => o.textContent), ['0.2.0', '0.1.0', 'dev (unfinished)']);
  assert.equal(localStorage.getItem('subimago.release'), null, 'nobody chose it, so the next version will be taken');
  pick('acme/plain@0.1.0');
  await selected('acme/plain', '0.1.0');
  assert.equal(localStorage.getItem('subimago.release'), 'acme/plain@0.1.0', 'remembered');
  pick('acme/plain@0.2.0');
  await selected('acme/plain', '0.2.0');
});

test('one health indicator for all services', async (t) => {
  if (!ready) return t.skip();
  const summary = (text) => wait(() => $('healthsummary').textContent === text, () => $('healthsummary').textContent);
  await summary('services ok');
  $('token').value = 'wrong';
  $('token').onchange();
  await summary('degraded: network');
  $('token').value = 't0k';
  $('token').onchange();
  await summary('services ok');
});

test('a release that is damaged on the server does not boot', async (t) => {
  if (!ready) return t.skip();
  const file = `${server.data}/blobs/${newer.layers[1]}`, good = readFileSync(file);
  writeFileSync(file, 'something else');
  click($('boot'));
  await status(/damaged on the server/);
  rmSync(file);
  click($('boot'));
  await status(/missing on the server/);
  writeFileSync(file, good);
  assert.equal(workers.length, 0, 'no machine was started');
});

test('a release with a key asks for it before boot, and gives it to the worker only', async (t) => {
  if (!ready) return t.skip();
  const Ev = picker.ownerDocument.defaultView.Event;
  const type = (el, text) => { el.value = text; el.dispatchEvent(new Ev('input')); };
  await push(server, makeRelease({ name: 'acme/keyed', layers: [['D etc 755 0 0 0'], ['P API_KEY', 'T etc/app.conf 600 0 0 0 {key={{subimago:API_KEY}}}']], secrets: ['API_KEY'] }));
  assert.equal($('params').hidden, true);
  click(button(picker.shadowRoot, 'Refresh'));
  await wait(() => card('acme/keyed'), 'listed');
  click(button(card('acme/keyed'), 'select'));
  await wait(() => !$('params').hidden, 'asked for');
  click($('boot'));
  await status(/enter a value for API_KEY/);
  assert.equal(workers.length, 0);
  type($('params').querySelector('[data-param=API_KEY]'), 'sk-page-secret');
  click($('boot'));
  await wait(() => workers.length === 1, 'worker', 30000);
  const { fs } = workers[0].sent[0];
  assert.deepEqual(fs.params, { API_KEY: 'sk-page-secret' });
  assert.equal(fs.blobs.length, 3, 'two manifests and the template');
  assert.ok(!JSON.stringify({ ...localStorage }).includes('sk-page-secret'), 'not remembered');
  click($('stop'));
  workers.length = 0;
  pick('acme/plain@0.2.0');
  await wait(() => $('params').hidden, 'not asked for');
});

test('a saved secret fills in for its release, without being shown', async (t) => {
  if (!ready || !storage) return t.skip('needs jsdom, fake-indexeddb and a built sdk/subimago.wasm');
  const Ev = picker.ownerDocument.defaultView.Event;
  const type = (el, text) => { el.value = text; el.dispatchEvent(new Ev('input')); };
  const secrets = $('secrets'), q = (sel) => secrets.shadowRoot.querySelector(sel);
  await push(server, makeRelease({ name: 'acme/token', layers: [['P PAGE_TOKEN', 'T zz-token 600 0 0 0 {token={{subimago:PAGE_TOKEN}}}']], secrets: ['PAGE_TOKEN'] }));

  click(button(picker.shadowRoot, 'Refresh'));
  await wait(() => card('acme/token'), 'listed');
  pick('acme/token@0.1.0');
  const field = () => $('params').querySelector('[data-param=PAGE_TOKEN]');
  await wait(field, 'the release asks for it');

  click($('tab-secrets'));
  assert.ok(active('view-secrets'));
  await wait(() => /Add a secret for acme\/token/.test(secrets.shadowRoot.textContent), 'added for the chosen release');
  const add = (name, value) => { type(q('[data-field=name]'), name); type(q('[data-field=value]'), value); q('[data-field=name]').form.dispatchEvent(new Ev('submit', { cancelable: true })); };
  add('not a name', 'x');
  await wait(() => /not saved: a name is/.test($('status').textContent), () => $('status').textContent);
  add('PAGE_TOKEN', 'saved-value');
  await wait(() => q('[data-secret=PAGE_TOKEN]'), 'listed');
  assert.ok(!secrets.shadowRoot.innerHTML.includes('saved-value'));

  click($('tab-machine'));
  await wait(() => field().placeholder === 'saved', 'filled in');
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
  pick('acme/plain@0.2.0');
  await selected('acme/plain', '0.2.0');
});

test('a secret is given to no other release, and one saved by name only when the user says so', async (t) => {
  if (!ready || !storage) return t.skip('needs jsdom, fake-indexeddb and a built sdk/subimago.wasm');
  const { Remote, savedSecrets, saveSecret, deleteSecret } = await import('../sdk/index.js');
  const Ev = picker.ownerDocument.defaultView.Event;
  const type = (el, text) => { el.value = text; el.dispatchEvent(new Ev('input')); };
  const secrets = $('secrets'), q = (sel) => secrets.shadowRoot.querySelector(sel);
  const field = () => $('params').querySelector('[data-param=SHARED_KEY]');
  const asks = (name, version = '0.1.0') => push(server, makeRelease({ name, version, layers: [['P SHARED_KEY', 'T zz-key 600 0 0 0 {key={{subimago:SHARED_KEY}}}']], secrets: ['SHARED_KEY'] }));
  const select = async (name, version = '0.1.0') => {
    click(button(picker.shadowRoot, 'Refresh'));
    await wait(() => card(name), name);
    pick(`${name}@${version}`);
    await selected(name, version);
    await wait(() => field() && $('status') && secrets.shadowRoot.textContent.includes(`Add a secret for ${name}`), `the fields of ${name}`);
  };
  const boot = async () => {
    workers.length = 0;
    click($('boot'));
    await wait(() => workers.length === 1, () => $('status').textContent, 30000);
    const { params } = workers[0].sent[0].fs;
    click($('stop'));
    return params;
  };
  const refused = async () => {
    workers.length = 0;
    $('status').textContent = '';
    click($('boot'));
    await status(/enter a value for SHARED_KEY/);
    assert.equal(workers.length, 0);
  };

  // As an earlier version of the page saved one.
  const db = await new Promise((r) => { const o = indexedDB.open('subimago'); o.onsuccess = () => r(o.result); });
  await new Promise((r) => { const tx = db.transaction('secrets', 'readwrite'); tx.objectStore('secrets').put({ name: 'SHARED_KEY', value: 'by-name' }); tx.oncomplete = r; });
  db.close();

  await asks('acme/trusted');
  await asks('acme/other');
  await select('acme/trusted');
  assert.deepEqual([field().value, field().placeholder], ['', '']);
  await refused();
  click(button($('params'), 'Use the one saved by name'));
  await wait(() => field().placeholder === 'saved', 'chosen');
  assert.deepEqual(await boot(), { SHARED_KEY: 'by-name' });
  type(field(), 'trusted-only');
  click(button($('params'), 'Save'));
  await wait(() => field().placeholder === 'saved' && !field().value, 'saved');

  await select('acme/other');
  assert.equal(field().placeholder, '');
  await refused();
  type(field(), 'typed-for-other');
  await select('acme/trusted');
  assert.equal(field().value, '', 'what was typed for one release is not given to another');
  assert.deepEqual(await boot(), { SHARED_KEY: 'trusted-only' });

  await asks('acme/trusted', '0.2.0');
  await select('acme/trusted', '0.2.0');
  assert.deepEqual(await boot(), { SHARED_KEY: 'trusted-only' }, 'an upgrade keeps it');

  // The same name from another server.
  const release = await new Remote(base).release('acme/trusted');
  assert.deepEqual([...await savedSecrets(release)], [['SHARED_KEY', 'trusted-only']]);
  assert.equal((await savedSecrets({ server: 'https://other.example/', name: 'acme/trusted' })).size, 0);
  await assert.rejects(saveSecret('SHARED_KEY', 'v'), /which release/);

  // Both are listed, and can be deleted.
  click($('tab-secrets'));
  await wait(() => q('[data-secret=SHARED_KEY][data-for="acme/trusted"]'), 'listed');
  assert.match(secrets.shadowRoot.textContent, /Saved by name only/);
  click(button(q('[data-secret=SHARED_KEY]:not([data-for])'), 'delete'));
  await wait(() => !q('[data-secret=SHARED_KEY]:not([data-for])'), 'the one by name is forgotten');
  click(button(q('[data-secret=SHARED_KEY][data-for="acme/trusted"]'), 'delete'));
  await wait(() => !q('[data-secret=SHARED_KEY]'), 'forgotten');
  assert.ok(!(await savedSecrets()).some((s) => s.name === 'SHARED_KEY'));
  await deleteSecret('SHARED_KEY', release);
  click($('tab-machine'));
  workers.length = 0; // for the tests that follow
  pick('acme/plain@0.2.0');
  await selected('acme/plain', '0.2.0');
});

test('a release kept in this browser needs no download, and a damaged copy is not used', async (t) => {
  if (!ready || !storage) return t.skip('needs jsdom, fake-indexeddb and a built sdk/subimago.wasm');
  const { Remote, keptReleases, dropReleases } = await import('../sdk/index.js');
  const { contents } = await import('../sdk/remote.js');
  const { keptBlobs } = await import('../sdk/local.js');
  const remote = new Remote(base), one = 'acme/plain@0.1.0', two = 'acme/plain@0.2.0';
  click(button(card('acme/plain'), 'keep')); // the selected one, 0.2.0
  await wait(() => button(card('acme/plain'), 'remove'), () => $('status').textContent);
  assert.match(card('acme/plain').textContent, /in this browser, \d+ B/);
  assert.deepEqual((await keptReleases()).map((r) => [r.name, r.version, r.complete, r.bytes]), [['acme/plain', '0.2.0', true, [...newer.files.values()].reduce((n, b) => n + b.length, 0)]]);
  const copies = await keptBlobs([...newer.files.keys()]);
  for (const [d, b] of newer.files) assert.ok(b.equals(copies.get(d)));
  assert.equal(copies.get(sha('shared')).buffer.byteLength, 6, 'without the rest of the reply it came in');

  // It starts from the copies; one that is damaged is asked for again.
  const files = async (which) => { const r = await remote.release(which); fetched.length = 0; await contents(r); return fetched.filter((u) => u.includes('/blob')); };
  assert.deepEqual(await files(two), []);
  const db = await new Promise((r) => { const o = indexedDB.open('subimago'); o.onsuccess = () => r(o.result); });
  await new Promise((r) => { const tx = db.transaction('blobs', 'readwrite'); tx.objectStore('blobs').put(new Uint8Array(12), newer.layers[1]); tx.oncomplete = r; });
  db.close();
  assert.deepEqual(await files(two), [`${base}/blob/${newer.layers[1]}`]);

  // Another version needs only what is new in it, and what one still uses stays when the other goes.
  let total = 0;
  await (await remote.release(one)).keep({ progress: (_, n) => { total = n; } });
  assert.equal(total, 'only in 0.1.0'.length, 'its layer is asked for before, and not counted');
  await dropReleases([{ name: 'acme/plain', version: '0.2.0' }]);
  assert.deepEqual([...(await keptBlobs([sha('shared'), sha('only in 0.1.0'), sha('only in 0.2.0'), newer.layers[1]])).keys()], [sha('shared'), sha('only in 0.1.0')]);

  // An interrupted one is not taken for whole.
  const gone = `${server.data}/blobs/${sha('only in 0.2.0')}`, good = readFileSync(gone);
  rmSync(gone);
  await assert.rejects((await remote.release(two)).keep(), /404/);
  assert.deepEqual((await keptReleases()).map((r) => [r.version, r.complete]).sort(), [['0.1.0', true], ['0.2.0', false]]);
  writeFileSync(gone, good);

  // Another `dev` takes the place of the one before.
  await (await remote.release('acme/plain@dev')).keep();
  await push(server, makeRelease({ name: 'acme/plain', version: 'dev', layers: [['F d 644 0 0 0 {newer dev}']] }));
  await (await remote.release('acme/plain@dev')).keep();
  assert.equal((await keptReleases()).filter((r) => r.version === 'dev').length, 1);
  await dropReleases();
  assert.deepEqual([await keptReleases(), (await keptBlobs([sha('shared'), sha('a kernel')])).size], [[], 0]);
});

test('before boot the machine is being set up, and the side panels are locked', async (t) => {
  if (!ready) return t.skip();
  assert.ok(active('view-machine') && active('setup') && !active('console'));
  for (const id of ['machinetoggle', 'changestoggle']) assert.equal($(id).disabled, true, id);
  click($('machinetoggle'));
  assert.equal($('machine').hidden, true);
});

test('boot starts the chosen release, and asks for a network', async (t) => {
  if (!ready) return t.skip();
  for (const [id, v] of [['ram', '512'], ['disk', '1024']]) { $(id).value = v; $(id).onchange(); }
  click($('boot'));
  await wait(() => workers.length === 1, 'worker spawn', 30000);
  const start = workers[0].sent[0];
  assert.equal(start.type, 'start');
  assert.deepEqual([start.fs.base, start.fs.layers], [newer.layers[0], [newer.layers[1]]]);
  assert.equal(start.fs.blobs.length, 2, 'manifests only: data streams later');
  assert.equal(start.fs.serverUrl, `${base}/`);
  assert.deepEqual(start.net, { relayUrl: `${base}/relay`, token: 't0k', allowPrivate: false }, 'this app turns the network on');
  assert.deepEqual([start.ramMib, start.cores, start.fs.spaceMib], [512, 1, 1024], 'as set below, and one core');
  assert.equal(localStorage.getItem('subimago.ram'), '512', 'remembered');
  assert.deepEqual(start.fs.ahead.map((c) => c.digest), [sha('shared'), sha('only in 0.2.0')], 'the files, to load ahead');
  assert.ok(active('console') && !active('setup'), 'the picker gives way to the console');
  for (const id of ['machinetoggle', 'changestoggle']) assert.equal($(id).disabled, false, id);

  // The feature strip shows what the worker says it is running.
  workers[0].onmessage({ data: { type: 'features', bits: 64, ramMib: 256, jit: true, jitWhy: null, firmware: true } });
  workers[0].onmessage({ data: { type: 'status', state: 'running', instret: 1e6, ms: 100, fetchedBytes: 0, jit: { blocks: 7, bytes: 2048 } } });
  const strip = () => $('features').textContent;
  assert.match(strip(), /guest memory 64-bit/);
  assert.match(strip(), /JIT on · 7 blocks · 2 KiB/);
  assert.match(strip(), /root layered 9p/);
  assert.match(strip(), /files loaded ahead/);
  assert.match(strip(), /release acme\/plain@0\.2\.0/);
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

test('the changes panel shows what the machine changed', async (t) => {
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

test('a machine that ends stays on screen until another is set up', async (t) => {
  if (!ready) return t.skip();
  workers.length = 0;
  assert.equal($('again').hidden, true);
  click($('boot'));
  await wait(() => workers.length === 1, 'worker', 30000);
  workers[0].onmessage({ data: { type: 'exit', code: 0 } });
  assert.ok(active('console') && !$('again').hidden);
  click($('again'));
  assert.ok(active('setup') && $('again').hidden);
});
