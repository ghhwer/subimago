// End-to-end: real relay binary, real sockets, the same JS client a page uses.
// Run: cargo build -p subimago-relay && node --test tests/
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import net from 'node:net';
import dgram from 'node:dgram';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { RelayClient, readAll } from '../sdk/relay-client.js';

const BIN = new URL('../target/debug/subimago-relay', import.meta.url).pathname;
const procs = [];
let echo, echoPort;

async function startRelay(args) {
  const probe = net.createServer(); probe.listen(0, '127.0.0.1'); await once(probe, 'listening');
  const port = probe.address().port; probe.close(); await once(probe, 'close');
  const p = spawn(BIN, ['--listen', `127.0.0.1:${port}`, ...args], { stdio: ['ignore', 'ignore', 'pipe'] });
  procs.push(p);
  const url = `http://127.0.0.1:${port}`;
  for (let i = 0; i < 50; i++) {
    try { if ((await fetch(`${url}/v1/health`)).ok) return url; } catch {}
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error('relay did not start');
}

before(async () => {
  echo = net.createServer((s) => s.pipe(s));
  echo.listen(0, '127.0.0.1'); await once(echo, 'listening');
  echoPort = echo.address().port;
});
after(() => { procs.forEach((p) => p.kill()); echo.close(); });

const rnd = (n) => { const b = new Uint8Array(n); for (let i = 0; i < n; i += 65536) crypto.getRandomValues(b.subarray(i, Math.min(n, i + 65536))); return b; };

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
  const url = await startRelay(['--token', 's3cret']);
  await assert.rejects(new RelayClient(url).connect(), /401/);
  await assert.rejects(new RelayClient(url, { token: 'wrong' }).connect(), /401/);
  await (await new RelayClient(url, { token: 's3cret' }).connect()).close();
});

test('CORS: a cross-origin page may read the response and X-Seq', async () => {
  const url = await startRelay([]);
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
