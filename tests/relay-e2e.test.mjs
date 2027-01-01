// The network of subimago-server end to end: the real server, real sockets, the same JS client a page uses.
// Needs `cargo build -p subimago-server`. Who may use it is in tests/server.test.mjs.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import net from 'node:net';
import dgram from 'node:dgram';
import { once } from 'node:events';
import { RelayClient, encodeFrame, decodeFrames, PING, ERROR } from '../sdk/relay-client.js';
import { startServer } from './start-server.mjs';

const servers = [];
let echo, echoPort;

async function startRelay(args) {
  const s = await startServer(...args);
  servers.push(s);
  return `${s.url}/relay`;
}

before(async () => {
  echo = net.createServer((s) => s.pipe(s));
  echo.listen(0, '127.0.0.1'); await once(echo, 'listening');
  echoPort = echo.address().port;
});
after(() => { servers.forEach((s) => s.stop()); echo.close(); });

const rnd = (n) => { const b = new Uint8Array(n); for (let i = 0; i < n; i += 65536) crypto.getRandomValues(b.subarray(i, Math.min(n, i + 65536))); return b; };

/** Everything a stream sends until it closes. */
const readAll = (stream) => new Promise((resolve, reject) => {
  const parts = [];
  stream.onError = reject;
  stream.onClose = () => resolve(Buffer.concat(parts));
  stream.onData = (p) => parts.push(p.slice());
});

test('echo roundtrip, 4 MiB, byte-exact (ordering + backpressure)', async () => {
  const url = await startRelay(['--allow-private']);
  const c = await new RelayClient(url).connect();
  const s = c.open('127.0.0.1', echoPort);
  await s.opened;
  const data = rnd(4 << 20);
  const got = readAll(s);
  s.write(data);
  s.end();
  const back = await got;
  assert.equal(back.length, data.length);
  assert.ok(Buffer.from(back).equals(Buffer.from(data)));
  await c.close();
});

test('50 concurrent streams do not mix up', async () => {
  const url = await startRelay(['--allow-private']);
  const c = await new RelayClient(url).connect();
  await Promise.all(Array.from({ length: 50 }, async (_, i) => {
    const s = c.open('127.0.0.1', echoPort);
    const msg = Buffer.from(`stream-${i}-`.repeat(500));
    const got = readAll(s);
    s.write(msg); s.end();
    assert.equal(Buffer.from(await got).toString(), msg.toString());
  }));
  await c.close();
});

// A session as a client that is not ours might use it: { exchange(body, wait), close() }.
async function rawSession(url) {
  const { id } = await (await fetch(`${url}/v1/session`, { method: 'POST' })).json();
  return {
    exchange: (body, wait = 0) => fetch(`${url}/v1/session/${id}/exchange?wait=${wait}`, { method: 'POST', body }),
    close: () => fetch(`${url}/v1/session/${id}`, { method: 'DELETE' }),
  };
}

test('a session has a limit of exchanges at a time', async () => {
  const s = await rawSession(await startRelay([]));
  const held = Array.from({ length: 4 }, () => s.exchange(undefined, 2000));
  await new Promise((r) => setTimeout(r, 300));
  const more = await s.exchange();
  assert.equal(more.status, 429);
  assert.match(await more.text(), /too many requests/);
  for (const r of await Promise.all(held)) assert.equal(r.status, 200);
  assert.equal((await s.exchange()).status, 200, 'and room again afterwards');
  await s.close();
});

test('frames that are not data wait for room too, and none is lost', async () => {
  const s = await rawSession(await startRelay(['--allow-udp', 'false']));
  const n = 100_000; // each is answered with an ERROR
  const flood = Buffer.concat(Array.from({ length: n }, (_, i) => encodeFrame(PING, i + 1, new Uint8Array(0))));
  let done = false, errors = 0;
  const count = async (r) => { for (const f of decodeFrames(new Uint8Array(await r.arrayBuffer()))) if (f.kind === ERROR) errors++; };
  const first = s.exchange(flood).then((r) => { done = true; return count(r); });
  await new Promise((r) => setTimeout(r, 1000));
  assert.ok(!done, 'the request waits for the replies to be read');
  while (errors < n) await count(await s.exchange(undefined, 1000));
  await first;
  assert.equal(errors, n);

  // Ending the session lets a waiting request go.
  const second = s.exchange(flood);
  await new Promise((r) => setTimeout(r, 500));
  await s.close();
  assert.equal((await second).status, 200);
});

test('policy: loopback is blocked by default', async () => {
  const url = await startRelay([]);
  const c = await new RelayClient(url).connect();
  const s = c.open('127.0.0.1', echoPort);
  await assert.rejects(s.opened, /blocked by policy/);
  const meta = c.open('169.254.169.254', 80);
  await assert.rejects(meta.opened, /blocked by policy/);
  await c.close();
});

test('policy: port allowlist', async () => {
  const url = await startRelay(['--allow-private', '--allow-ports', '80,443']);
  const c = await new RelayClient(url).connect();
  await assert.rejects(c.open('127.0.0.1', echoPort).opened, /port not allowed/);
  await c.close();
});

test('auth: bearer token required', async () => {
  const url = await startRelay(['--network-token', 's3cret']);
  await assert.rejects(new RelayClient(url).connect(), /401/);
  await assert.rejects(new RelayClient(url, { token: 'wrong' }).connect(), /401/);
  await (await new RelayClient(url, { token: 's3cret' }).connect()).close();
});

test('CORS: a cross-origin page may read the response and X-Seq', async () => {
  const url = await startRelay(['--app', 'https://example.test']);
  const pre = await fetch(`${url}/v1/session`, { method: 'OPTIONS', headers: { Origin: 'https://example.test', 'Access-Control-Request-Method': 'POST', 'Access-Control-Request-Headers': 'authorization,content-type' } });
  assert.ok(pre.ok);
  assert.equal(pre.headers.get('access-control-allow-origin'), '*');
  const { id } = await (await fetch(`${url}/v1/session`, { method: 'POST', headers: { Origin: 'https://example.test' } })).json();
  const r = await fetch(`${url}/v1/session/${id}/exchange?wait=0`, { method: 'POST', headers: { Origin: 'https://example.test' } });
  assert.match(r.headers.get('access-control-expose-headers') ?? '', /x-seq/i);
});

test('real internet: plain HTTP GET through the relay (public-only policy)', async (t) => {
  const url = await startRelay([]);
  const c = await new RelayClient(url).connect();
  const s = c.open('example.com', 80);
  try { await s.opened; } catch (e) { t.skip(`no outbound network here: ${e.message}`); await c.close(); return; }
  const got = readAll(s);
  s.write(Buffer.from('GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n'));
  const text = Buffer.from(await got).toString();
  assert.match(text, /^HTTP\/1\.[01] 200/);
  assert.match(text, /Example Domain/);
  await c.close();
});

test('UDP: datagrams keep their boundaries', async (t) => {
  const echo = dgram.createSocket('udp4');
  echo.on('message', (m, from) => echo.send(m, from.port, from.address));
  await new Promise((res) => echo.bind(0, '127.0.0.1', res));
  const c = await new RelayClient(await startRelay(['--allow-private'])).connect();
  const s = c.openUdp('127.0.0.1', echo.address().port);
  const got = [];
  s.onData = (p) => got.push(Buffer.from(p).toString());
  s.write(Buffer.from('one'));
  s.write(Buffer.from('two'));
  for (let i = 0; i < 100 && got.length < 2; i++) await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(got.sort(), ['one', 'two']);
  s.reset();
  await c.close();
  echo.close();
});

test('UDP and ping: on by default, within the policy, and can be turned off', async (t) => {
  const off = await new RelayClient(await startRelay(['--allow-private', '--allow-udp', 'false'])).connect();
  await assert.rejects(off.openUdp('127.0.0.1', 53).opened, /not allowed/);
  await assert.rejects(off.ping('127.0.0.1'), /not allowed/);
  await off.close();
  const on = await new RelayClient(await startRelay([])).connect();
  await assert.rejects(on.openUdp('127.0.0.1', 53).opened, /blocked by policy/);
  await assert.rejects(on.ping('127.0.0.1'), /blocked by policy/);
  await assert.rejects(on.ping('-f'), /bad address/);
  await on.close();
  const dev = await new RelayClient(await startRelay(['--allow-private'])).connect();
  try { await dev.ping('127.0.0.1'); } catch (e) { t.skip(`no usable ping command here: ${e.message}`); }
  await dev.close();
});
