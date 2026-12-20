// The dev layer store served by scripts/serve.py: content addressed, verified on write.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import http from 'node:http';
import { createHash } from 'node:crypto';
import { mkdtempSync, writeFileSync, readFileSync, readdirSync } from 'node:fs';
import { tmpdir } from 'node:os';

const root = new URL('..', import.meta.url).pathname;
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
