// The SDK as a developer meets it: what may be imported, and the promises of Machine and Store. The Worker and the
// server are stubs; the page tests and tests/layers.test.mjs use the real ones.
import { test, beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync, readdirSync } from 'node:fs';
import * as sdk from '../sdk/index.js';

const { Machine, Store, runCommands } = sdk;
const root = new URL('..', import.meta.url).pathname;
const sha = (b) => createHash('sha256').update(b).digest('hex');
const bytes = (s) => new TextEncoder().encode(s);

test('the page uses the public API only, and the SDK knows nothing of the page', () => {
  const imports = (dir) => readdirSync(root + dir).filter((f) => f.endsWith('.js')).flatMap((f) => {
    const text = readFileSync(`${root}${dir}/${f}`, 'utf8');
    return [...text.matchAll(/(?:from|import)\s*\(?\s*['"]([^'"]+)['"]/g)].map((m) => [`${dir}/${f}`, m[1]]);
  });
  const web = imports('web'), own = imports('sdk');
  assert.ok(web.some(([, to]) => to === '../sdk/index.js') && own.length > 10);
  for (const [file, to] of web) assert.ok(to === '../sdk/index.js' || /^\.\/[\w-]+\.js$/.test(to), `${file} imports ${to}`);
  for (const [file, to] of own) assert.match(to, /^\.\/[\w-]+\.js$/, `${file} imports ${to}`);
});

let workers, asked, files;
beforeEach(() => {
  workers = [];
  asked = [];
  files = new Map();
  globalThis.location = { href: 'https://app.example/tool/index.html?x=1' };
  globalThis.Worker = class {
    constructor(url) { this.url = String(url); this.sent = []; workers.push(this); }
    postMessage(m) { this.sent.push(m); }
    terminate() { this.ended = true; }
  };
  globalThis.fetch = async (url) => {
    asked.push(String(url));
    const body = String(url).endsWith('.wasm') ? bytes('wasm') : files.get(String(url));
    return body ? new Response(body) : new Response('no', { status: 404 });
  };
});

const serve = (url, ...lines) => {
  const m = bytes(`subimago-layer 1\nbuilt_on -\nsealed 0\n${lines.map((l) => `${l}\n`).join('')}`);
  files.set(`${url}blob/${sha(m)}`, m);
  return sha(m);
};
const boot = async (more = {}, ...lines) => {
  const store = new Store('../images'), base = serve('../images/', ...lines);
  return Machine.boot({ store, stack: await store.readStack([base]), kernel: bytes('k'), initramfs: bytes('i'), ...more });
};

test('a store is where its URL says, and what it sends is checked', async () => {
  const store = new Store('https://images.example/v1');
  const good = serve('https://images.example/v1/', 'D a 755 0 0 0'), swapped = sha('x');
  files.set(store.blobUrl(swapped), bytes('y'));
  assert.equal((await store.get(good)).status, 'ok');
  assert.deepEqual(await store.get(swapped), { status: 'corrupt' });
  assert.deepEqual(await store.get(sha('nowhere')), { status: 'missing' });
  assert.deepEqual([...await store.verify([good, swapped])], [[swapped, 'corrupt']]);
  await assert.rejects(store.readStack([good, swapped]), { layer: 1, status: 'corrupt' });
  await assert.rejects(store.layers(), { status: 404 });
  assert.ok(asked.every((u) => u.startsWith('https://images.example/v1/')));
});

test('a machine is told where things are in absolute URLs, and gets only the secrets its stack asks for', async () => {
  const text = 'k={{subimago:KEY}}', d = sha(text);
  files.set(`../images/blob/${d}`, bytes(text));
  const lines = ['P KEY', `T conf 600 0 0 0 ${text.length} ${d}:${text.length}`];
  await assert.rejects(boot({}, ...lines), /needs a value for KEY/);
  assert.equal(workers.length, 0);
  const m = await boot({ secrets: { KEY: 'v', OTHER: 'w' }, relay: { url: '/relay' } }, ...lines);
  const [w] = workers, [start] = w.sent;
  assert.match(w.url, /\/sdk\/worker\.js$/);
  assert.deepEqual(start.fs.params, { KEY: 'v' });
  assert.equal(start.fs.storeUrl, 'https://app.example/images/');
  assert.equal(start.fs.blobs.length, 2, 'the manifest and the template');
  assert.equal(start.net.relayUrl, 'https://app.example/relay');
  assert.match(start.cmdline, / subimago\.epoch=\d+$/);
  assert.equal(m.relay, start.net.relayUrl);
  assert.deepEqual(m.build, { file: 'subimago.wasm', why: 'default', threads: false });
});

test('a stack that does not check out is not booted', async () => {
  const report = { error: null, layers: [{ index: 0, usable: false, status: 'corrupt' }] };
  await assert.rejects(Machine.boot({ store: new Store(), stack: { digests: ['x'], manifests: [], parsed: [null], report } }), /layer 0 is corrupt/);
  assert.equal(workers.length, 0);
});

test('commit and changes answer, a refusal leaves the machine running, and its end settles what is open', async () => {
  const m = await boot(), [w] = workers;
  const tell = (data) => w.onmessage({ data });
  const heard = [];
  const off = m.on('output', ({ data }) => heard.push(new TextDecoder().decode(data)));
  tell({ type: 'output', data: bytes('a') });
  off();
  tell({ type: 'output', data: bytes('b') });
  assert.deepEqual(heard, ['a']);

  const refused = m.commit({ known: ['d'] }), list = m.changes();
  assert.deepEqual(w.sent.slice(1), [{ type: 'commit', known: ['d'] }, { type: 'changes' }]);
  tell({ type: 'changes', changes: [{ kind: 'A', size: 1, path: 'x' }] });
  tell({ type: 'commit-failed', message: 'refused: /etc/key' });
  await assert.rejects(refused, /refused: \/etc\/key/);
  assert.deepEqual(await list, [{ kind: 'A', size: 1, path: 'x' }]);

  const saved = m.commit();
  tell({ type: 'commit', digest: null, blobs: [] });
  assert.deepEqual(await saved, { digest: null, blobs: [] });
  const open = m.commit();
  m.stop();
  await assert.rejects(open, /stopped/);
  assert.equal(w.ended, true);
});

test('commands stop the machine when they fail', async () => {
  const m = await boot(), [w] = workers;
  const say = (text) => w.onmessage({ data: { type: 'output', data: bytes(text) } });
  const run = runCommands(m, ['false']);
  const typed = async (n) => { while (w.sent.length < n + 1) await new Promise((r) => setTimeout(r, 1)); return new TextDecoder().decode(w.sent[n].data); };
  say('/ # \x1b[6n');
  await typed(1);
  say('@@subimago 0\r\n');
  assert.match(await typed(2), /false/);
  say('@@subimago 1\r\n');
  await assert.rejects(run, /failed with status 1/);
  assert.equal(w.ended, true);
});
