// The SDK as a developer meets it: what may be imported, and the promises of Machine and Remote. The Worker and the server are stubs;
// tests/push.test.mjs and the page tests use a real server.
import { test, beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import * as sdk from '../sdk/index.js';
import { parseRelease } from '../sdk/remote.js';
import { makeRelease, sha } from './start-server.mjs';

const { Machine, Remote } = sdk;
const root = new URL('..', import.meta.url).pathname;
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

test('layers, stacks and kernels are no concern of an app', async () => {
  assert.deepEqual(Object.keys(sdk).sort(), ['Machine', 'Remote', 'deleteSecret', 'dropReleases', 'hasMemory64', 'keptReleases', 'pageProblem', 'saveSecret', 'savedSecrets', 'secretFromFile']);
  const m = await boot();
  for (const name of ['commit', 'stack', 'layers']) assert.ok(!(name in m), name);
});

let workers, asked, files;
beforeEach(() => {
  workers = [];
  asked = [];
  files = new Map();
  globalThis.crossOriginIsolated = true; // without it no machine boots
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

/** Have the server at `url` answer with a release. */
const serve = (url, more) => {
  const r = makeRelease(more);
  for (const [d, b] of r.files) files.set(`${url}blob/${d}`, b);
  files.set(`${url}releases/${r.name}`, bytes(r.text));
  files.set(`${url}releases/${r.name}/${r.version}`, bytes(r.text));
  return r;
};
const boot = async (options = {}, more = {}) => {
  serve('../server/', more);
  return Machine.boot({ release: await new Remote('../server').release('acme/python'), ...options });
};

test('a release is read as the command line writes it, and nothing else is', () => {
  const text = readFileSync(`${root}tests/release.txt`, 'utf8'), d = (n) => `0${n}`.repeat(32);
  assert.deepEqual(parseRelease(text), { name: 'acme/python', version: '0.1.0', kernel: { digest: d(1), bytes: 7 }, initramfs: { digest: d(2), bytes: 8 }, layers: [d(3), d(4)], data: ['/home', '/work space'], secrets: ['A', 'B'] });
  for (const [from, to, why] of [['release 1', 'release 2', /another format/], ['subimago-', '<html>', /did not send a release/], ['secret B\n', 'secret B', /cut short/], ['data ', 'date ', /not understood/], [/layer .*\n/g, '', /not complete/],
    ['kernel 01', 'kernel ../01', /not complete/], [' 7\n', '\n', /not complete/], ['name acme/python\n', '', /not complete/], ['version 0.1.0', 'version 0.1.0\nversion 0.2.0', /not understood/]]) assert.throws(() => parseRelease(text.replace(from, to)), why, String(from));
});

test('a remote gives a release by its name and version, and what it is made of is checked', async () => {
  const remote = new Remote('https://server.example/v1'), url = 'https://server.example/v1/';
  const made = serve(url, { version: '1.2.0', secrets: [], data: ['/home'] });
  const r = await remote.release('acme/python');
  assert.deepEqual({ ...r }, { name: 'acme/python', version: '1.2.0', secrets: [], data: ['/home'], server: url }, 'no digests');
  assert.equal((await remote.release('acme/python@1.2.0')).version, '1.2.0');
  await assert.rejects(remote.release('acme/python@1.3.0'), { status: 404 });
  await assert.rejects(remote.releases(), { status: 404 });
  const before = asked.length;
  for (const bad of ['python', 'acme/python/x', 'acme/../x', 'acme/python@latest', 'acme/python@1.2', 'acme/python@', 'a/b@1.0.0@dev', undefined]) await assert.rejects(remote.release(bad), /is not a release/, String(bad));
  assert.equal(asked.length, before, 'the server is not asked for those');
  assert.ok(asked.every((u) => u.startsWith(url)));

  // Another release than the one that was asked for, and `dev` for who did not ask for it.
  files.set(`${url}releases/acme/other`, bytes(made.text));
  await assert.rejects(remote.release('acme/other'), /sent acme\/python@1\.2\.0 for acme\/other/);
  files.set(`${url}releases/acme/python`, bytes(made.text.replace('version 1.2.0', 'version dev')));
  await assert.rejects(remote.release('acme/python'), /sent acme\/python@dev/);

  for (const d of [sha('a kernel'), made.layers[0]]) {
    const good = files.get(`${url}blob/${d}`);
    files.set(`${url}blob/${d}`, bytes('swapped'));
    await assert.rejects(Machine.boot({ release: r }), /damaged on the server/);
    files.delete(`${url}blob/${d}`);
    await assert.rejects(Machine.boot({ release: r }), /missing on the server/);
    files.set(`${url}blob/${d}`, good);
  }
  for (const bad of [undefined, 'acme/python', { ...r }]) await assert.rejects(Machine.boot({ release: bad }), /boot\(\) needs a release/);
  assert.equal(workers.length, 0);
  await Machine.boot({ release: r });
  assert.equal(workers.length, 1);
});

test('a machine is told where things are in absolute URLs, and gets only the secrets its release asks for', async () => {
  const more = { layers: [['D etc 755 0 0 0', 'F etc/a 644 0 0 0 {hello}'], ['P KEY', 'T conf 600 0 0 0 {k={{subimago:KEY}}}']], secrets: ['KEY'] };
  await assert.rejects(boot({}, more), /acme\/python needs a value for KEY/);
  assert.equal(workers.length, 0);
  const m = await boot({ secrets: { KEY: 'v', OTHER: 'w' }, network: { token: 't' } }, more), made = makeRelease(more);
  const [w] = workers, [start] = w.sent;
  assert.match(w.url, /\/sdk\/worker\.js$/);
  assert.deepEqual(start.fs.params, { KEY: 'v' });
  assert.equal(start.fs.serverUrl, 'https://app.example/server/');
  assert.deepEqual([start.fs.base, start.fs.layers], [made.layers[0], [made.layers[1]]]);
  assert.deepEqual([start.kernel, start.initrd].map((b) => new TextDecoder().decode(b)), ['a kernel', 'an initramfs']);
  assert.equal(start.fs.blobs.length, 3, 'the manifests and the template: other data comes later');
  assert.deepEqual(start.fs.ahead.map((c) => c.digest), [sha('hello'), sha('k={{subimago:KEY}}')]);
  assert.deepEqual(start.net, { relayUrl: 'https://app.example/server/relay', token: 't', allowPrivate: false });
  assert.match(start.cmdline, / subimago\.epoch=\d+$/);
  assert.equal(m.network, start.net.relayUrl);
  assert.deepEqual(m.build, { file: 'subimago.wasm', why: 'default', threads: false, wide: false });
  assert.deepEqual(m.release, { name: 'acme/python', version: '0.1.0', bytes: 23 });
});

test('a page that cannot share memory boots no machine', async () => {
  delete globalThis.crossOriginIsolated;
  await assert.rejects(boot(), /A machine cannot run on this page.*cross-origin isolated/);
  assert.equal(workers.length, 0);
});

test('a machine gets the build for its memory, whatever its cores', async () => {
  assert.deepEqual((await boot({ cores: 4 })).build, { file: 'subimago.wasm', why: 'default', threads: true, wide: false });
  assert.deepEqual((await boot({ cores: 4, memoryMib: 2048 })).build, { file: 'subimago64.wasm', why: 'memory', threads: true, wide: true });
});

test('a machine has a network only if the app asks for one, and it may be that of another server', async () => {
  const net = async (more) => { const m = await boot(more); return [m.network, workers.at(-1).sent[0].net]; };
  for (const off of [{}, { network: false }, { network: null }]) assert.deepEqual(await net(off), [null, null]);
  assert.equal((await net({ network: true }))[0], 'https://app.example/server/relay');
  assert.equal((await net({ network: { url: 'https://net.example/r' } }))[0], 'https://net.example/r');
});

test('changes are answered, and the end of a machine settles what is open', async () => {
  const m = await boot(), [w] = workers;
  const tell = (data) => w.onmessage({ data });
  const heard = [];
  const off = m.on('output', ({ data }) => heard.push(new TextDecoder().decode(data)));
  tell({ type: 'output', data: bytes('a') });
  off();
  tell({ type: 'output', data: bytes('b') });
  assert.deepEqual(heard, ['a']);

  const list = m.changes();
  assert.deepEqual(w.sent.slice(1), [{ type: 'changes' }]);
  tell({ type: 'changes', changes: [{ kind: 'A', size: 1, path: 'x' }] });
  assert.deepEqual(await list, [{ kind: 'A', size: 1, path: 'x' }]);
  const open = m.changes();
  m.stop();
  await assert.rejects(open, /stopped/);
  assert.equal(w.ended, true);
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
