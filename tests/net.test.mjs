// The guest's network end to end: Linux in wasm, the gateway, sdk/net.js, the real relay
// binary and real sockets. Needs `make linux layer web` and `cargo build -p subimago-relay`
// (skipped otherwise). Also covers the relay's lookup and flow-control frames directly.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import net from 'node:net';
import dgram from 'node:dgram';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { networkInterfaces } from 'node:os';
import { existsSync, readFileSync } from 'node:fs';
import { Subimago, TICKS_PER_MS } from '../sdk/emulator.js';
import { NetBridge } from '../sdk/net.js';
import { RelayClient } from '../sdk/relay-client.js';

const root = new URL('..', import.meta.url).pathname;
const BIN = `${root}target/debug/subimago-relay`;
const linux = process.env.GUEST ? `${process.env.GUEST}/` : `${root}image/cache/linux/`;
const target = process.env.WASM_TARGET ?? 'wasm32-unknown-unknown';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sha = (b) => createHash('sha256').update(b).digest('hex');
const big = Buffer.from(Array.from({ length: 3 << 20 }, (_, i) => (i * 7) % 251));

let relay, relayUrl, web, webPort;

before(async () => {
  if (!existsSync(BIN)) return;
  const probe = net.createServer(); probe.listen(0, '127.0.0.1'); await once(probe, 'listening');
  const port = probe.address().port; probe.close(); await once(probe, 'close');
  relay = spawn(BIN, ['--listen', `127.0.0.1:${port}`, '--allow-private'], { stdio: 'ignore' });
  relayUrl = `http://127.0.0.1:${port}`;
  for (let i = 0; i < 50 && !(await fetch(`${relayUrl}/v1/health`).then((r) => r.ok, () => false)); i++) await sleep(100);
  web = http.createServer((req, res) => {
    if (req.method === 'POST') {
      const h = createHash('sha256');
      req.on('data', (d) => h.update(d));
      req.on('end', () => res.end(`${h.digest('hex')}\n`));
    } else res.end(req.url === '/big' ? big : 'net-ok\n');
  });
  web.listen(0, '127.0.0.1'); await once(web, 'listening');
  webPort = web.address().port;
});
after(() => { relay?.kill(); web?.close(); web?.closeAllConnections(); });

test('relay: names resolve, and a stream sends no more than its window', async (t) => {
  if (!relay) return t.skip('cargo build -p subimago-relay');
  const c = await new RelayClient(relayUrl).connect();
  assert.ok((await c.resolve('localhost')).includes('127.0.0.1'));
  await assert.rejects(c.resolve('nothing.invalid'), /dns/);
  const flood = net.createServer((s) => { s.on('error', () => {}); s.end(Buffer.alloc(2 << 20, 1)); });
  flood.listen(0, '127.0.0.1'); await once(flood, 'listening');
  const s = c.open('127.0.0.1', flood.address().port);
  s.autoGrant = false;
  let got = 0;
  s.onData = (p) => { got += p.length; };
  await s.opened;
  await sleep(500);
  assert.ok(got > 0 && got <= 512 * 1024, `held at the window, got ${got}`);
  s.grant(got);
  await sleep(500);
  assert.ok(got > 512 * 1024 && got <= 1 << 20, `one more window, got ${got}`);
  await c.close();
  flood.close();
});

test('Linux in wasm reaches a server through the relay', async (t) => {
  const file = process.env.WASM ?? `${root}target/${target}/release/subimago_web.wasm`;
  if (!relay || !existsSync(`${linux}store/names/alpine.digest`) || !existsSync(file)) return t.skip('needs `make linux layer web` and the relay binary');
  const sm = (await Subimago.load(readFileSync(file))).create({ ramMib: 256, fastForward: true });
  sm.enableJit();
  const base = readFileSync(`${linux}store/names/alpine.digest`, 'utf8').trim();
  sm.putBlob(readFileSync(`${linux}store/${base}`));
  sm.attachFs(base, []);
  sm.setLazy(true);
  sm.seedRng();
  sm.attachNet({ allowPrivate: true });
  let wake = null;
  const bridge = new NetBridge({ relayUrl, deliver: (f) => { sm.netDeliver(f); wake?.(); } });
  sm.bootLinux(readFileSync(`${linux}Image`), readFileSync(`${linux}initramfs-9p.cpio.gz`), `console=ttyS0 rdinit=/init subimago.epoch=${Math.floor(Date.now() / 1000)}`);

  let out = '';
  const until = async (re, ms = 90_000) => {
    const end = Date.now() + ms;
    while (!re.test(out)) {
      assert.ok(Date.now() < end, `timed out waiting for ${re}: ${out.slice(-800)}`);
      const r = sm.run(1_000_000);
      out += new TextDecoder().decode(sm.takeOutput());
      bridge.handle(sm.netTake());
      if (r === 'fetch') {
        for (const d of sm.fsWanted()) sm.putBlob(readFileSync(`${linux}store/${d}`));
        sm.fsResume();
      } else if (r === 'sleep' || r === 'idle') {
        const want = r === 'sleep' ? Math.min(sm.sleepTicks / TICKS_PER_MS, 100) : 100;
        const began = performance.now();
        await Promise.race([sleep(want), new Promise((res) => (wake = res))]);
        wake = null;
        if (r === 'sleep') sm.skipTime(Math.min(sm.sleepTicks, (performance.now() - began) * TICKS_PER_MS));
      } else {
        await new Promise((res) => setImmediate(res));
      }
    }
  };
  const run = async (cmd) => {
    out = '';
    sm.pushInput(`${cmd}; echo done-$((40+2))\n`);
    await until(/done-42/);
    return out;
  };
  // To the guest, 127.0.0.1 is itself: servers on this machine are reached by its LAN address.
  await until(/userspace is up/);
  assert.match(await run('cat /etc/resolv.conf; ip -4 addr show eth0'), /nameserver 10\.0\.2\.2[\s\S]*10\.0\.2\.15/);
  const host = process.env.SUBIMAGO_TEST_HOST ?? lanAddress();
  if (!host) return t.diagnostic('no non-loopback address: transfers not tested');
  await new Promise((res) => web.close(res));
  web.listen(webPort, '0.0.0.0'); await once(web, 'listening');
  assert.match(await run(`wget -qO- http://${host}:${webPort}/ok`), /^net-ok/m);
  assert.match(await run(`wget -qO- http://${host}:${webPort}/big | sha256sum`), new RegExp(sha(big)));
  const up = Buffer.from('subimago\n'.repeat(200_000));
  assert.match(await run(`yes subimago | head -n 200000 > /tmp/up; wget -qO- --post-file=/tmp/up http://${host}:${webPort}/`), new RegExp(sha(up)));
  assert.match(await run(`wget -qO- http://${host}:1/`), /refused|reset|error/i);
  assert.match(await run(`ping -c 2 -W 5 ${host}`), /2 packets transmitted, 2 packets received/);
  const echo = dgram.createSocket('udp4');
  echo.on('message', (m, from) => echo.send(`echo:${m}`, from.port, from.address));
  await new Promise((res) => echo.bind(0, '0.0.0.0', res));
  assert.match(await run(`(echo hi; sleep 2) | timeout 4 nc -u ${host} ${echo.address().port}`), /^echo:hi/m);
  echo.close();
  const s = bridge.stats();
  assert.ok(s.udp >= 1, JSON.stringify(s));
  assert.ok(s.connections >= 4 && s.failed >= 1 && s.pings >= 2 && s.received > big.length && s.sent > up.length, JSON.stringify(s));
  assert.ok(s.requests > 0 && s.recent.length > 0 && s.open === 0, JSON.stringify(s));
  bridge.close();
});

function lanAddress() {
  return Object.values(networkInterfaces()).flat().find((a) => a.family === 'IPv4' && !a.internal)?.address;
}
