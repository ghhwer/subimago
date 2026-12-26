// The dev layer store served by scripts/serve.py: content addressed, verified on write.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import http from 'node:http';
import { createHash } from 'node:crypto';
import { mkdirSync, existsSync, mkdtempSync, writeFileSync, readFileSync, readdirSync, unlinkSync, utimesSync } from 'node:fs';
import { tmpdir } from 'node:os';

const root = new URL('..', import.meta.url).pathname;
const root_ = root;
const sha = (b) => createHash('sha256').update(b).digest('hex');
let proc, dir, base;

before(async () => {
  dir = mkdtempSync(`${tmpdir()}/subimago-store-`);
  const port = 20000 + Math.floor(Math.random() * 20000);
  proc = spawn('python3', ['-I', `${root}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: dir }, stdio: 'ignore' });
  base = `http://127.0.0.1:${port}`;
  for (let i = 0; i < 50; i++) {
    try { await fetch(`${base}/layers`); return; } catch { await new Promise((r) => setTimeout(r, 100)); }
  }
  throw new Error('server did not start');
});
after(() => proc.kill());

const put = (d, body, headers = {}) => fetch(`${base}/blob/${d}`, { method: 'PUT', body, headers });

test('PUT stores a blob only under its own digest', async () => {
  const data = Buffer.from('hello blob');
  assert.equal((await put(sha(data), data)).status, 201);
  assert.equal((await put(sha(data), data)).status, 200, 'idempotent');
  assert.deepEqual(readFileSync(`${dir}/${sha(data)}`), data);
  const bad = await put(sha('something else'), data);
  assert.equal(bad.status, 400, 'digest mismatch is refused');
  assert.equal((await put('../../etc/passwd', data)).status, 400, 'names must be sha256 hex');
  assert.deepEqual(readdirSync(dir).filter((n) => n.startsWith('.tmp')), [], 'no partial files left');
});

test('GET and HEAD serve what was stored; unknown blobs are 404', async () => {
  const data = Buffer.from('another one');
  await put(sha(data), data);
  const r = await fetch(`${base}/blob/${sha(data)}`);
  assert.deepEqual(Buffer.from(await r.arrayBuffer()), data);
  assert.equal((await fetch(`${base}/blob/${sha(data)}`, { method: 'HEAD' })).status, 200);
  assert.equal((await fetch(`${base}/blob/${sha('nope')}`)).status, 404);
  assert.equal((await fetch(`${base}/blob/not-hex`)).status, 404);
});

test('/have reports which digests are missing', async () => {
  const data = Buffer.from('present');
  await put(sha(data), data);
  const r = await fetch(`${base}/have`, { method: 'POST', body: JSON.stringify([sha(data), sha('absent')]) });
  assert.deepEqual(await r.json(), [sha('absent')]);
  assert.equal((await fetch(`${base}/have`, { method: 'POST', body: '{"x":1}' })).status, 400);
});

test('/layers lists manifests and flags a damaged one instead of hiding it', async () => {
  const manifest = 'subimago-layer 1\nbuilt_on -\nsealed 0\nD etc 755 0 0 0\n';
  await put(sha(manifest), manifest);
  writeFileSync(`${dir}/${sha('imaginary')}`, 'subimago-layer 1\nbuilt_on -\nsealed 0\n'); // bytes do not match the name
  const list = await (await fetch(`${base}/layers`)).json();
  const good = list.find((l) => l.digest === sha(manifest));
  assert.deepEqual([good.corrupt, good.entries, good.builtOn], [false, 1, null]);
  assert.equal(list.find((l) => l.digest === sha('imaginary')).corrupt, true);
  assert.ok(!list.some((l) => l.digest === sha('hello blob')), 'plain chunks are not layers');
});

const pack = (...items) => Buffer.concat(items.flatMap(([d, b]) => { const n = Buffer.alloc(4); n.writeUInt32LE(b.length); return [Buffer.from(d, 'hex'), n, b]; }));

test('POST /blobs stores many at once, or none if anything is wrong', async () => {
  const post = (body, headers = {}) => fetch(`${base}/blobs`, { method: 'POST', body, headers });
  const [a, b, c] = ['batch a', '', 'batch c'].map((s) => Buffer.from(s));
  const r = await post(pack([sha(a), a], [sha(b), b]));
  assert.deepEqual([r.status, await r.json()], [200, { blobs: 2, new: 2 }]);
  assert.deepEqual(readFileSync(`${dir}/${sha(a)}`), a);
  assert.equal((await (await post(pack([sha(a), a]))).json()).new, 0);
  const good = pack([sha(c), c]);
  for (const [what, body] of [['a wrong digest', pack([sha(c), c], [sha(a), c])], ['cut short', pack([sha(c), c], [sha(a), a]).subarray(0, -1)], ['a stray header', Buffer.concat([good, Buffer.alloc(20)])]]) {
    assert.equal((await post(body)).status, 400, what);
    assert.ok(!existsSync(`${dir}/${sha(c)}`), what);
  }
  assert.equal((await post(good, { Origin: 'http://evil.example' })).status, 403);
});

test('POST /blobs/get sends many at once, without those it lacks', async () => {
  const [a, b] = ['get a', ''].map((s) => Buffer.from(s));
  for (const x of [a, b]) await put(sha(x), x);
  const get = (list) => fetch(`${base}/blobs/get`, { method: 'POST', body: JSON.stringify(list) });
  const r = await get([sha(a), sha('nowhere'), sha(b), sha(a)]);
  assert.deepEqual(Buffer.from(await r.arrayBuffer()), pack([sha(a), a], [sha(b), b]));
  assert.equal((await get(['../etc/passwd'])).status, 400);
  assert.equal((await (await get([])).arrayBuffer()).byteLength, 0);
});

test('/unused counts and removes only what no layer refers to, and never what is recent or in doubt', async () => {
  const store = mkdtempSync(`${tmpdir()}/subimago-unused-`);
  const add = (data, old = true) => { const f = `${store}/${sha(data)}`; writeFileSync(f, data); if (old) utimesSync(f, 1e9, 1e9); return sha(data); };
  const used = add('used');
  const baseLayer = add(`subimago-layer 1\nbuilt_on -\nsealed 0\nF f 644 0 0 0 4 ${used}:4\n`);
  const [orphan, wanted, fresh] = [add('orphan'), add('wanted'), add('fresh', false)];
  writeFileSync(`${store}/notes.txt`, 'not ours');
  writeFileSync(`${store}.base`, `${baseLayer}\n`);
  const port = 20000 + Math.floor(Math.random() * 20000);
  const p = spawn('python3', ['-I', `${root}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: store, SUBIMAGO_BASE: `${store}.base` }, stdio: 'ignore' });
  const url = `http://127.0.0.1:${port}`;
  const unused = (method = 'GET', headers = {}) => fetch(`${url}/unused`, { method, headers });
  try {
    for (let i = 0; i < 50 && !(await fetch(`${url}/layers`).catch(() => null)); i++) await new Promise((r) => setTimeout(r, 100));
    await fetch(`${url}/have`, { method: 'POST', body: JSON.stringify([wanted]) }); // an upload that counts on it
    assert.deepEqual(await (await unused()).json(), { blobs: 1, bytes: 6, recent: 2 });
    assert.ok(existsSync(`${store}/${orphan}`), 'counting removes nothing');
    assert.equal((await unused('DELETE', { Origin: 'http://evil.example' })).status, 403);
    const damaged = add('subimago-layer 1\n');
    writeFileSync(`${store}/${damaged}`, 'subimago-layer 1\nbroken');
    assert.equal((await unused('DELETE')).status, 409, 'a damaged manifest may refer to anything');
    unlinkSync(`${store}/${damaged}`);
    assert.equal((await (await unused('DELETE')).json()).blobs, 1);
    assert.deepEqual(readdirSync(store).sort(), [used, baseLayer, wanted, fresh, 'notes.txt'].sort());
    unlinkSync(`${store}/${baseLayer}`);
    assert.equal((await unused('DELETE')).status, 409, 'without the base its data looks unused');
  } finally {
    p.kill();
  }
});

test('DELETE /layers removes a layer and only the data nothing else uses; the base is protected', async () => {
  const store = mkdtempSync(`${tmpdir()}/subimago-delete-`);
  const add = (data) => { writeFileSync(`${store}/${sha(data)}`, data); return sha(data); };
  const layer = (...chunks) => `subimago-layer 1\nbuilt_on -\nsealed 0\n${chunks.map((c, i) => `F f${i} 644 0 0 0 1 ${c}:1\n`).join('')}`;
  const [shared, own, baseOnly] = ['shared', 'own', 'base only'].map(add);
  const baseLayer = add(layer(shared, baseOnly));
  // names the base and its data as chunks, to try to have them swept
  const top = add(layer(shared, own, baseLayer));
  writeFileSync(`${store}.base`, `${baseLayer}\n`);
  const port = 20000 + Math.floor(Math.random() * 20000);
  const p = spawn('python3', ['-I', `${root}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: store, SUBIMAGO_BASE: `${store}.base` }, stdio: 'ignore' });
  const url = `http://127.0.0.1:${port}`;
  const del = (d, headers = {}) => fetch(`${url}/layers/${d}`, { method: 'DELETE', headers });
  try {
    for (let i = 0; i < 50 && !(await fetch(`${url}/layers`).catch(() => null)); i++) await new Promise((r) => setTimeout(r, 100));
    const list = await (await fetch(`${url}/layers`)).json();
    assert.deepEqual(list.filter((l) => l.base).map((l) => l.digest), [baseLayer]);
    assert.equal((await del(baseLayer)).status, 403);
    assert.equal((await del(top, { Origin: 'http://evil.example' })).status, 403);
    assert.equal((await del(own)).status, 404, 'a chunk is not a layer');
    assert.equal((await del('not-hex')).status, 404);
    const r = await del(top);
    assert.deepEqual([r.status, (await r.json()).chunks], [200, 1]);
    assert.deepEqual(readdirSync(store).sort(), [baseLayer, shared, baseOnly].sort());

    // with a damaged manifest around, references cannot be trusted: keep the data
    const other = add(layer(add('kept')));
    writeFileSync(`${store}/${sha('damaged')}`, layer());
    assert.equal((await (await del(other)).json()).swept, false);
    assert.ok(existsSync(`${store}/${sha('kept')}`));
  } finally {
    p.kill();
  }
});

test('data a template refers to survives the deletion of another layer that shares it', async () => {
  const chunk = Buffer.from('key={{subimago:API_KEY}}');
  const ref = `${sha(chunk)}:${chunk.length}`;
  const templated = `subimago-layer 1\nbuilt_on -\nsealed 0\nP API_KEY\nT app.conf 600 0 0 0 ${chunk.length} ${ref}\n`;
  const plain = `subimago-layer 1\nbuilt_on -\nsealed 0\nF copy 644 0 0 0 ${chunk.length} ${ref}\n`;
  for (const b of [chunk, templated, plain]) await put(sha(b), b);
  const list = await (await fetch(`${base}/layers`)).json();
  assert.equal(list.find((l) => l.digest === sha(templated)).entries, 1, 'a parameter is not an entry');
  assert.equal((await fetch(`${base}/layers/${sha(plain)}`, { method: 'DELETE' })).status, 200);
  assert.ok(existsSync(`${dir}/${sha(chunk)}`));
  await fetch(`${base}/layers/${sha(templated)}`, { method: 'DELETE' });
});

test('/layers says what each layer was built on, and a layer others depend on cannot be deleted', async () => {
  const store = mkdtempSync(`${tmpdir()}/subimago-tree-`);
  const add = (data) => { writeFileSync(`${store}/${sha(data)}`, data); return sha(data); };
  const layer = (builtOn, name) => add(`subimago-layer 1\nbuilt_on ${builtOn}\nsealed 0\nD ${name} 755 0 0 0\n`);
  const on = (...stack) => sha(`subimago-stack 1\n${stack.map((d) => `${d}\n`).join('')}`); // as in crates/vfs
  const root = layer('-', 'root');
  const a = layer(on(root), 'a');
  const b = layer(on(root, a), 'b');
  const orphan = layer(on(sha('gone')), 'orphan');
  const port = 20000 + Math.floor(Math.random() * 20000);
  const p = spawn('python3', ['-I', `${root_}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: store, SUBIMAGO_BASE: `${store}.none` }, stdio: 'ignore' });
  const url = `http://127.0.0.1:${port}`;
  try {
    for (let i = 0; i < 50 && !(await fetch(`${url}/layers`).catch(() => null)); i++) await new Promise((r) => setTimeout(r, 100));
    const chains = Object.fromEntries((await (await fetch(`${url}/layers`)).json()).map((l) => [l.digest, l.chain]));
    assert.deepEqual([chains[root], chains[a], chains[b], chains[orphan]], [null, [root], [root, a], null]);
    const del = (d) => fetch(`${url}/layers/${d}`, { method: 'DELETE' });
    const refused = await del(a);
    assert.deepEqual([refused.status, /built on it/.test((await refused.json()).error)], [409, true]);
    assert.equal((await del(b)).status, 200);
    assert.equal((await del(a)).status, 200);
  } finally {
    p.kill();
  }
});

test('/bootable offers the kernels and bases the server has, and nothing else', async () => {
  const kernels = mkdtempSync(`${tmpdir()}/subimago-kernels-`);
  for (const n of ['Image', 'Image-test', 'initramfs.cpio.gz', 'initramfs-9p.cpio.gz', 'build.log', 'rootfs.tar.gz']) writeFileSync(`${kernels}/${n}`, 'x');
  mkdirSync(`${kernels}/store/names`, { recursive: true });
  writeFileSync(`${kernels}/store/names/alpine.digest`, `${sha('a base')}\n`);
  const port = 20000 + Math.floor(Math.random() * 20000);
  const p = spawn('python3', ['-I', `${root}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: `${kernels}/store`, SUBIMAGO_KERNELS: kernels }, stdio: 'ignore' });
  const url = `http://127.0.0.1:${port}`;
  try {
    for (let i = 0; i < 50 && !(await fetch(`${url}/layers`).catch(() => null)); i++) await new Promise((r) => setTimeout(r, 100));
    const c = await (await fetch(`${url}/bootable`)).json();
    assert.deepEqual(c.kernels.map((k) => k.id), ['Image', 'Image-test']);
    assert.equal(c.initramfs.url, 'guest/initramfs-9p.cpio.gz', 'only the one that mounts layers');
    assert.ok(!JSON.stringify(c).includes('initramfs.cpio.gz'), 'the standalone initramfs is not offered');
    assert.deepEqual(c.bases.map((b) => [b.id, b.digest]), [['alpine', sha('a base')]]);
    assert.equal(await (await fetch(`${url}/${c.kernels[0].url}`)).text(), 'x');
  } finally {
    p.kill();
  }
});

test('layers have names, which move, and go with the layer', async () => {
  const store = mkdtempSync(`${tmpdir()}/subimago-names-`), dir = `${store}/names`;
  mkdirSync(dir);
  const add = (data) => { writeFileSync(`${store}/${sha(data)}`, data); return sha(data); };
  const layer = (f) => add(`subimago-layer 1\nbuilt_on -\nsealed 0\nD ${f} 755 0 0 0\n`);
  const [root_, a, b] = ['root', 'a', 'b'].map(layer), blob = add('no layer');
  writeFileSync(`${dir}/alpine.digest`, `${root_}\n`);
  writeFileSync(`${dir}/python.digest`, `${b}\n`); // as the command line leaves it
  writeFileSync(`${dir}/Bad Name.digest`, `${b}\n`);
  const port = 20000 + Math.floor(Math.random() * 20000);
  const p = spawn('python3', ['-I', `${root}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: store }, stdio: 'ignore' });
  const url = `http://127.0.0.1:${port}`;
  const name = (n, digest, headers = {}) => fetch(`${url}/names/${n}`, digest ? { method: 'PUT', body: JSON.stringify({ digest }), headers } : { method: 'DELETE', headers }).then((r) => r.status);
  const names = async () => Object.fromEntries((await (await fetch(`${url}/layers`)).json()).map((l) => [l.digest, l.names]));
  try {
    for (let i = 0; i < 50 && !(await fetch(`${url}/layers`).catch(() => null)); i++) await new Promise((r) => setTimeout(r, 100));
    assert.deepEqual(await names(), { [root_]: [], [a]: [], [b]: ['python'] });
    assert.equal(await name('tools', a), 200);
    assert.equal(readFileSync(`${dir}/tools.digest`, 'utf8'), `${a}\n`);
    assert.equal(await name('python', a), 200);
    assert.deepEqual(await names(), { [root_]: [], [a]: ['python', 'tools'], [b]: [] });
    for (const bad of ['alpine', 'hello', 'Tools', 'beef', '9x', '..%2Fx', 'a%0A', 'a/b', '']) assert.equal(await name(bad, a), 400, JSON.stringify(bad));
    assert.deepEqual([await name('x', blob), await name('x', sha('absent')), await name('x', 'junk')], [404, 404, 400]);
    assert.deepEqual([await name('tools', b, { Origin: 'http://evil.example' }), await name('tools', null, { Origin: 'http://evil.example' })], [403, 403]);
    assert.deepEqual([await name('tools'), await name('tools'), await name('alpine')], [200, 404, 400]);
    assert.equal((await fetch(`${url}/layers/${a}`, { method: 'DELETE' })).status, 200);
    assert.deepEqual(readdirSync(dir).sort(), ['Bad Name.digest', 'alpine.digest'], 'its name went with it');
  } finally {
    p.kill();
  }
});

test('cross-origin writes are refused', async () => {
  const data = Buffer.from('from another site');
  const r = await put(sha(data), data, { Origin: 'http://evil.example' });
  assert.equal(r.status, 403);
  assert.equal((await fetch(`${base}/have`, { method: 'POST', body: '[]', headers: { Origin: 'http://evil.example' } })).status, 403);
});

test('/relay/ forwards to the configured relay with its token, for our own page only', async () => {
  assert.equal((await fetch(`${base}/relay/v1/health`)).status, 404, 'no relay configured');
  const seen = [];
  const upstream = http.createServer((req, res) => {
    let body = '';
    req.on('data', (d) => (body += d));
    req.on('end', () => {
      seen.push([req.method, req.url, req.headers.authorization, body]);
      res.writeHead(200, { 'X-Seq': '7' });
      res.end(`got ${body}`);
    });
  });
  await new Promise((r) => upstream.listen(0, '127.0.0.1', r));
  const port = 20000 + Math.floor(Math.random() * 20000);
  const p = spawn('python3', ['-I', `${root}scripts/serve.py`, String(port)], { env: { ...process.env, SUBIMAGO_STORE: dir, SUBIMAGO_RELAY_URL: `http://127.0.0.1:${upstream.address().port}`, SUBIMAGO_RELAY_TOKEN: 't0k' }, stdio: 'ignore' });
  try {
    const call = (method, path, headers = {}, body = '') => new Promise((res, rej) => {
      const req = http.request({ port, method, path, headers: { 'Content-Length': body.length, ...headers } }, (r) => {
        let text = '';
        r.on('data', (d) => (text += d));
        r.on('end', () => res([r.statusCode, text, r.headers['x-seq']]));
      });
      req.on('error', rej);
      req.end(body);
    });
    for (let i = 0; i < 50 && !(await call('GET', '/relay/v1/health').catch(() => null)); i++) await new Promise((r) => setTimeout(r, 100));
    seen.length = 0;
    assert.deepEqual(await call('POST', '/relay/v1/session/a/exchange?wait=0', {}, 'abc'), [200, 'got abc', '7']);
    assert.equal((await call('DELETE', '/relay/v1/session/a'))[0], 200);
    assert.deepEqual(seen, [['POST', '/v1/session/a/exchange?wait=0', 'Bearer t0k', 'abc'], ['DELETE', '/v1/session/a', 'Bearer t0k', '']]);
    seen.length = 0;
    assert.equal((await call('POST', '/relay/v1/session', { Origin: 'http://evil.example' }))[0], 403);
    assert.equal((await call('POST', '/relay/v1/session', { Host: 'rebound.example' }))[0], 404);
    assert.deepEqual(seen, [], 'refused requests never reach the relay');
    upstream.close();
    assert.equal((await call('GET', '/relay/v1/health'))[0], 502);
  } finally {
    p.kill();
    upstream.close();
  }
});
