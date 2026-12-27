// The SDK as a developer meets it: what may be imported, and the promises of Machine and LayerServer. The Worker and the
// server are stubs; the page tests and tests/layers.test.mjs use the real ones.
import { test, beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync, readdirSync } from 'node:fs';
import * as sdk from '../sdk/index.js';
import { fakeAgent } from './fake-agent.mjs';

const { Machine, LayerServer, runCommands } = sdk;
const root = new URL('..', import.meta.url).pathname;
const sha = (b) => createHash('sha256').update(b).digest('hex');
const bytes = (s) => new TextEncoder().encode(s);

test('the demo uses the public API only, and the SDK knows nothing of the demo', () => {
  const imports = (dir) => readdirSync(root + dir).filter((f) => f.endsWith('.js')).flatMap((f) => {
    const text = readFileSync(`${root}${dir}/${f}`, 'utf8');
    return [...text.matchAll(/(?:from|import)\s*\(?\s*['"]([^'"]+)['"]/g)].map((m) => [`${dir}/${f}`, m[1]]);
  });
  const web = imports('examples/demo'), own = imports('sdk');
  assert.ok(web.some(([, to]) => to === '../../sdk/index.js') && own.length > 10);
  for (const [file, to] of web) assert.ok(to === '../../sdk/index.js' || /^\.\/[\w-]+\.js$/.test(to), `${file} imports ${to}`);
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
  const server = new LayerServer('../layers'), base = serve('../layers/', ...lines);
  return Machine.boot({ server, stack: await server.readStack([base]), kernel: bytes('k'), initramfs: bytes('i'), ...more });
};

test('a layer server is where its URL says, and what it sends is checked', async () => {
  const server = new LayerServer('https://layers.example/v1');
  const good = serve('https://layers.example/v1/', 'D a 755 0 0 0'), swapped = sha('x');
  files.set(server.blobUrl(swapped), bytes('y'));
  assert.equal((await server.get(good)).status, 'ok');
  assert.deepEqual(await server.get(swapped), { status: 'corrupt' });
  assert.deepEqual(await server.get(sha('nowhere')), { status: 'missing' });
  assert.deepEqual([...await server.verify([good, swapped])], [[swapped, 'corrupt']]);
  await assert.rejects(server.readStack([good, swapped]), { layer: 1, status: 'corrupt' });
  await assert.rejects(server.layers(), { status: 404 });
  assert.ok(asked.every((u) => u.startsWith('https://layers.example/v1/')));
});

test('a machine is told where things are in absolute URLs, and gets only the secrets its stack asks for', async () => {
  const text = 'k={{subimago:KEY}}', d = sha(text);
  files.set(`../layers/blob/${d}`, bytes(text));
  const lines = ['P KEY', `T conf 600 0 0 0 ${text.length} ${d}:${text.length}`];
  await assert.rejects(boot({}, ...lines), /needs a value for KEY/);
  assert.equal(workers.length, 0);
  const m = await boot({ secrets: { KEY: 'v', OTHER: 'w' }, network: { token: 't' } }, ...lines);
  const [w] = workers, [start] = w.sent;
  assert.match(w.url, /\/sdk\/worker\.js$/);
  assert.deepEqual(start.fs.params, { KEY: 'v' });
  assert.equal(start.fs.serverUrl, 'https://app.example/layers/');
  assert.equal(start.fs.blobs.length, 2, 'the manifest and the template');
  assert.deepEqual(start.net, { relayUrl: 'https://app.example/layers/relay', token: 't', allowPrivate: false });
  assert.match(start.cmdline, / subimago\.epoch=\d+$/);
  assert.equal(m.network, start.net.relayUrl);
  assert.deepEqual(m.build, { file: 'subimago.wasm', why: 'default', threads: false });
});

test('a machine has a network only if the app asks for one, and it may be that of another server', async () => {
  const net = async (more) => { const m = await boot(more); return [m.network, workers.at(-1).sent[0].net]; };
  for (const off of [{}, { network: false }, { network: null }]) assert.deepEqual(await net(off), [null, null]);
  assert.equal((await net({ network: true }))[0], 'https://app.example/layers/relay');
  assert.equal((await net({ network: { url: 'https://net.example/r' } }))[0], 'https://net.example/r');
});

test('a stack that does not check out is not booted', async () => {
  const report = { error: null, layers: [{ index: 0, usable: false, status: 'corrupt' }] };
  await assert.rejects(Machine.boot({ server: new LayerServer(), stack: { digests: ['x'], manifests: [], parsed: [null], report } }), /layer 0 is corrupt/);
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
  const agent = fakeAgent(w, ([, , command]) => (/false/.test(command) ? { print: 'why\n', status: 1 } : {}));
  const lines = [];
  const run = runCommands(m, ['false', 'never'], { log: (l) => lines.push(l) });
  await assert.rejects(run, /failed with status 1/);
  assert.equal(w.ended, true);
  assert.deepEqual(lines.slice(-2), ['RUN false', 'why']);
  assert.ok(!agent.seen.some((a) => /never/.test(a[2])));
});

test('commands and terminals of a machine that ends or has no agent are told so', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const m = await boot(), [w] = workers;
  const old = m.exec('ls');
  w.onmessage({ data: { type: 'output', data: bytes('/ # \x1b[6n') } }); // its shell is up, and nothing has answered
  t.mock.timers.tick(5000);
  await assert.rejects(old, /build (it|them) again/);
  const running = m.exec('ls'), term = m.terminal();
  assert.deepEqual(m.terminals, [term]);
  w.onmessage({ data: { type: 'exit', code: 0 } });
  await assert.rejects(running, /powered off/);
  await assert.rejects(term.exited, /powered off/);
  await assert.rejects(m.readFile('/etc/passwd'), /powered off/);
  assert.deepEqual(m.terminals, []);
});

test('what the guest sends cannot do more than fail a call', async () => {
  const m = await boot(), [w] = workers;
  const { encodeFrame } = await import('../sdk/relay-client.js');
  const frame = (kind, stream, ...payload) => w.onmessage({ data: { type: 'guest', data: encodeFrame(kind, stream, new Uint8Array(payload)) } });
  const a = m.exec('a'), b = m.exec('b'), c = m.exec('c'), d = m.exec('d');
  frame(2, 99, 1, 2, 3); // no such stream
  frame(2, 1, 32, 0, 0, 0, 1, 9); // another version
  await assert.rejects(a, /build (it|them) again/);
  frame(2, 2, 32, 0xff, 0xff, 0xff, 0xff); // a record of 4 GiB
  await assert.rejects(b, /broke the protocol/);
  frame(5, 3); frame(7, 3, 1); frame(3, 3);
  await assert.rejects(c, /ended early/);
  frame(4, 4, ...bytes('the guest refused the connection'));
  await assert.rejects(d, /refused/);
});
