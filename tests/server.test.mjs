// subimago-server as web apps meet it: the kernel and the layers, from a page that comes from somewhere else, and who may use the
// network. What the network carries is in tests/relay-e2e.test.mjs. Needs `cargo build -p subimago-server`.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { LayerServer } from '../sdk/index.js';
import { startServer } from './start-server.mjs';

const sha = (b) => createHash('sha256').update(b).digest('hex');
const on = (...stack) => sha(`subimago-stack 1\n${stack.map((d) => `${d}\n`).join('')}`);
const APP = 'https://app.example';
let dir, server;
const add = (data) => { writeFileSync(`${dir}/store/${sha(data)}`, data); return sha(data); };
const layer = (name, builtOn = '-', more = '') => add(`subimago-layer 1\nbuilt_on ${builtOn}\nsealed 0\n${more}D ${name} 755 0 0 0\n`);
const name = (n, d) => writeFileSync(`${dir}/store/names/${n}.digest`, `${d}\n`);
const get = (path, o) => fetch(`${server.url}/${path}`, o);
const list = async () => new Map((await (await get('layers')).json()).map((l) => [l.digest, l]));

before(async () => {
  dir = mkdtempSync(`${tmpdir()}/subimago-server-`);
  mkdirSync(`${dir}/store/names`, { recursive: true });
  for (const n of ['Image', 'Image-test', 'initramfs.cpio.gz', 'initramfs-9p.cpio.gz', 'build.log']) writeFileSync(`${dir}/${n}`, `this is ${n}`);
  server = await startServer('--kernels', dir);
  assert.ok(server, 'needs `cargo build -p subimago-server`');
});
after(async () => { await server?.stop(); rmSync(dir, { recursive: true }); });

test('it says what is missing, and what can be booted', async () => {
  assert.match(server.said(), /alpine\.digest is not there.*subimago setup/);
  assert.doesNotMatch(server.said(), /Image/);
  const root = layer('root');
  name('alpine', root);
  const all = await (await get('bootable')).json();
  assert.deepEqual(all.kernels.map((k) => [k.id, k.bytes]), [['Image', 13], ['Image-test', 18]]);
  assert.equal(all.initramfs.id, 'initramfs-9p.cpio.gz', 'only the one that mounts layers');
  assert.deepEqual(all.bases.map((b) => [b.id, b.digest]), [['alpine', root]]);

  // The SDK gives addresses that work from a page elsewhere.
  const seen = await new LayerServer(server.url).bootable();
  assert.equal(seen.kernels[0].url, `${server.url}/guest/Image`);
  assert.equal(await (await fetch(seen.initramfs.url)).text(), 'this is initramfs-9p.cpio.gz');
});

test('only kernels, their initramfs and files of the store can be read', async () => {
  writeFileSync(`${dir}/store/notes.txt`, 'mine');
  for (const path of ['', 'guest/build.log', 'guest/initramfs.cpio.gz', 'guest/store', 'guest/..%2Fsecret', 'guest/Image-..%2F..%2Fetc%2Fpasswd', 'blob/notes.txt', 'blob/..%2Fbuild.log',
    `blob/${sha('nope')}`, 'store/notes.txt', 'names/alpine', 'sdk/index.js', 'index.html']) {
    assert.equal((await get(path)).status, 404, path);
  }
});

test('blobs come one at a time or many', async () => {
  const digests = ['one', 'two', ''].map(add);
  const r = await get(`blob/${digests[0]}`);
  assert.deepEqual([await r.text(), r.headers.get('content-type')], ['one', 'application/octet-stream']);
  assert.deepEqual([(await get(`blob/${digests[0]}`, { method: 'HEAD' })).status, (await get(`blob/${sha('no')}`, { method: 'HEAD' })).status], [200, 404]);

  const many = (body) => get('blobs/get', { method: 'POST', body: JSON.stringify(body) });
  const pack = (...texts) => Buffer.concat(texts.flatMap((t) => { const n = Buffer.alloc(4); n.writeUInt32LE(t.length); return [Buffer.from(sha(t), 'hex'), n, Buffer.from(t)]; }));
  const got = Buffer.from(await (await many([digests[1], sha('absent'), digests[2], digests[0], digests[1]])).arrayBuffer());
  assert.deepEqual(got, pack('two', '', 'one'), 'in order, each once, without what is not there');
  assert.deepEqual(await (await get('have', { method: 'POST', body: JSON.stringify([...digests, sha('absent')]) })).json(), [sha('absent')]);
  for (const bad of ['', '{}', '[1]', '["x"]', `["${sha('one')}"`, `["../${sha('one')}"]`]) {
    for (const path of ['have', 'blobs/get']) assert.equal((await get(path, { method: 'POST', body: bad })).status, 400, `${path} ${bad}`);
  }

  // A reply is 16 MiB at most, but a file larger than that comes alone.
  const [a, b, big] = [7, 10, 20].map((n) => add(Buffer.alloc(n << 20, n)));
  const size = async (...d) => (await (await many(d)).arrayBuffer()).byteLength;
  assert.deepEqual([await size(a, b), await size(big, a), await size(a, big)], [(7 << 20) + 36, (20 << 20) + 36, (7 << 20) + 36]);
});

test('layers are listed with what they were made on, their names and their damage', async () => {
  const root = layer('root'), one = layer('one', on(root), 'P KEY\n'), two = layer('two', on(root, one)), lost = layer('lost', sha('gone')), loose = layer('loose');
  name('alpine', root);
  name('tools', one);
  name('Bad Name', one);
  let all = await list();
  assert.deepEqual([root, one, two, lost, loose].map((d) => all.get(d).chain), [null, [root], [root, one], null, null]);
  assert.deepEqual([all.get(root).base, all.get(root).names, all.get(one).base, all.get(one).names, all.get(one).params], [true, [], false, ['tools'], ['KEY']]);
  assert.deepEqual([all.get(two).entries, all.get(two).corrupt, all.get(loose).builtOn], [1, false, null]);

  // What it found before is not taken for what is there now.
  const later = layer('later', on(root));
  writeFileSync(`${dir}/store/${two}`, 'subimago-layer 1\nbuilt_on -\nsealed 0\nD other 755 0 0 0\n');
  rmSync(`${dir}/store/${loose}`);
  all = await list();
  assert.deepEqual([all.get(later).chain, all.get(two).corrupt, all.has(loose)], [[root], true, false]);
});

test('nothing in the store can be changed', async () => {
  const before = readdirSync(`${dir}/store`, { recursive: true }).sort(), d = sha('new'), old = add('old');
  before.push(old);
  for (const [method, path, body] of [['PUT', `blob/${d}`, 'new'], ['POST', 'blobs', 'x'], ['DELETE', `layers/${old}`], ['DELETE', `blob/${old}`], ['PUT', 'names/x', `{"digest": "${old}"}`], ['DELETE', 'unused']]) {
    assert.ok([404, 405].includes((await get(path, { method, body })).status), `${method} ${path}`);
  }
  assert.deepEqual(readdirSync(`${dir}/store`, { recursive: true }).sort(), before.sort());
});

test('a page from anywhere may read the packages, also one that is isolated', async () => {
  const d = add('for all');
  for (const [path, o] of [['bootable', {}], ['guest/Image', {}], [`blob/${d}`, {}], ['blob/none', {}], ['blobs/get', { method: 'POST', body: '[]' }]]) {
    const r = await get(path, { ...o, headers: { Origin: APP } });
    assert.deepEqual([r.headers.get('access-control-allow-origin'), r.headers.get('cross-origin-resource-policy')], ['*', 'cross-origin'], path);
  }
  const r = await get('relay/v1/session/x/exchange?wait=0', { method: 'OPTIONS', headers: { Origin: APP, 'Access-Control-Request-Method': 'POST', 'Access-Control-Request-Headers': 'authorization,content-type' } });
  assert.deepEqual([r.ok, r.headers.get('access-control-allow-headers'), Number(r.headers.get('access-control-max-age')) > 0], [true, 'authorization,content-type', true]);
});

const session = async (s, origin, token) => {
  const headers = { ...(origin && { Origin: origin }), ...(token && { Authorization: `Bearer ${token}` }) };
  const r = await fetch(`${s.url}/relay/v1/session`, { method: 'POST', headers });
  assert.equal(r.headers.get('access-control-allow-origin'), '*', 'the page can read why');
  if (r.ok) await fetch(`${s.url}/relay/v1/session/${(await r.json()).id}`, { method: 'DELETE', headers });
  return r.status;
};

test('the network is for pages on this computer, unless apps are named', async () => {
  const asked = async (s, ...origins) => { const out = []; for (const o of origins) out.push(await session(s, o)); return out; };
  assert.deepEqual(await asked(server, 'http://localhost:8000', 'http://127.0.0.1:3000', undefined), [200, 200, 200]);
  assert.deepEqual(await asked(server, APP, 'null', 'http://localhost.evil.example', server.url.replace('127.0.0.1', 'rebound.example')), [403, 403, 403, 403]);
  const s = await startServer('--kernels', dir, '--app', APP, '--app', 'http://other.example:8080/');
  try {
    assert.deepEqual(await asked(s, APP, 'http://other.example:8080', 'http://app.example', 'http://localhost:8000'), [200, 200, 403, 403]);
  } finally { await s.stop(); }
});

test('the network can ask for a token, and can be left out', async () => {
  const s = await startServer('--kernels', dir, '--token', 't0k'), none = await startServer('--kernels', dir, '--no-network');
  try {
    assert.deepEqual([await session(s, 'http://localhost'), await session(s, 'http://localhost', 'wrong'), await session(s, 'http://localhost', 't0k'), await session(s, APP, 't0k')], [401, 401, 200, 403]);
    assert.equal((await fetch(`${s.url}/bootable`)).status, 200, 'reading needs none');
    assert.equal((await fetch(`${none.url}/relay/v1/health`)).status, 404);
    assert.equal((await fetch(`${none.url}/bootable`)).status, 200);
  } finally { await s.stop(); await none.stop(); }
});

test('what it cannot do it says at once', async () => {
  for (const [args, why] of [[['--app', 'app.example'], /https:\/\/app\.example/], [['--token'], /--token needs a value/], [['--listen', '256.0.0.1:1'], /256\.0\.0\.1/], [['serve'], /unknown option/]]) {
    await assert.rejects(startServer(...args), why);
  }
  const open = await startServer('--kernels', dir, '--listen', '0.0.0.0:0');
  try { assert.match(open.said(), /other computers can reach.*no --token/); } finally { await open.stop(); }
});
