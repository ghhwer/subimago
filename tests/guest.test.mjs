// Commands, terminals and files in a real guest, through what the page uses (sdk/guest.js) and without its Worker.
// Needs `make linux layer` and the wasm module. WASM_TARGET, CORES as in the other tests.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';
import { Subimago, TICKS_PER_MS } from '../sdk/emulator.js';
import { Guest } from '../sdk/guest.js';

const root = new URL('../', import.meta.url).pathname;
const linux = process.env.GUEST_IMAGES ?? `${root}image/cache/linux/`;
const wasm = `${root}target/${process.env.WASM_TARGET ?? 'wasm32-unknown-unknown'}/release/subimago_web.wasm`;
const missing = [wasm, `${linux}Image`, `${linux}initramfs-9p.cpio.gz`, `${linux}store/names/alpine.digest`].find((f) => !existsSync(f));
const dec = new TextDecoder();

/** A machine that runs by itself, as in sdk/worker.js. */
async function boot({ cores = Number(process.env.CORES ?? 1), kernel = 'Image' } = {}) {
  const sm = (await Subimago.load(readFileSync(wasm))).create({ ramMib: 256, fastForward: false, realTime: true, cores });
  sm.enableJit();
  const digest = readFileSync(`${linux}store/names/alpine.digest`, 'utf8').trim();
  sm.putBlob(readFileSync(`${linux}store/${digest}`));
  sm.attachFs(digest, []);
  sm.setLazy(true);
  sm.attachVsock();
  const m = { sm, console: '', on: true, ended: null };
  let wake = null;
  m.guest = new Guest((frames) => { sm.vsockDeliver(frames); wake?.(); });
  m.type = (text) => { sm.pushInput(text); wake?.(); };
  sm.bootLinux(readFileSync(`${linux}${kernel}`), readFileSync(`${linux}initramfs-9p.cpio.gz`), `console=ttyS0 panic=-1 rdinit=/init subimago.epoch=${Math.floor(Date.now() / 1000)}`);
  m.done = (async () => {
    while (m.on) {
      const r = sm.run(300_000);
      m.console += dec.decode(sm.takeOutput());
      const frames = sm.vsockTake();
      if (frames.length) m.guest.receive(frames);
      if (r === 'exit' || r === 'reboot') { m.guest.end('the machine powered off'); return; }
      if (r === 'fetch') { for (const d of sm.fsWanted()) sm.putBlob(readFileSync(`${linux}store/${d}`)); sm.fsResume(); continue; }
      if (r === 'sleep' || r === 'idle') {
        const began = performance.now(), ticks = sm.sleepTicks;
        let timer;
        await Promise.race([new Promise((f) => { wake = f; }), new Promise((f) => { if (r === 'sleep') timer = setTimeout(f, ticks / TICKS_PER_MS); })]);
        clearTimeout(timer);
        wake = null;
        if (r === 'sleep') sm.skipTime(Math.min(ticks, Math.floor((performance.now() - began) * TICKS_PER_MS)));
      } else await new Promise((f) => setImmediate(f));
    }
  })();
  return m;
}

let m, g;
before(async () => { if (!missing) { m = await boot(); g = m.guest; } });
after(async () => { if (m) { m.on = false; m.type(''); await m.done; } });
const guest = (name, f) => test(name, { timeout: 60_000, skip: missing && `needs ${missing}` }, f);

guest('its clock goes as fast as the real one, idle or busy', async () => {
  const at = async () => { const { stdout } = await g.exec('cut -d" " -f1 /proc/uptime'); return [performance.now() / 1000, Number(stdout)]; };
  const loop = 'i=0; while [ $i -lt 40000 ]; do i=$((i+1)); done', begin = await at();
  let last = begin;
  for (const what of ['sleep 1', loop, `(${loop}) & (${loop}) & wait`, 'dd if=/dev/zero bs=1M count=20 2>/dev/null | sha256sum']) {
    await g.exec(what);
    const now = await at(), [real, there] = [now[0] - last[0], now[1] - last[1]];
    assert.ok(Math.abs(there - real) < 0.1 + real * 0.03, `${there.toFixed(2)} s there, ${real.toFixed(2)} s here: ${what}`);
    last = now;
  }
  assert.ok(last[0] - begin[0] > 2);
  const date = Number((await g.exec('date +%s')).stdout);
  assert.ok(Math.abs(date - Date.now() / 1000) < 3, `the date is ${date}, without a network too`);
});

guest('exec, asked for before the guest is up, returns output and status', async () => {
  assert.deepEqual(await g.exec('echo out; echo err >&2; exit 3'), { stdout: 'out\n', stderr: 'err\n', exitCode: 3, signal: null });
  assert.equal((await g.exec(['cat'], { input: 'häl' })).stdout, 'häl');
  assert.equal((await g.exec('pwd; echo $A; id -un; echo $HOME', { cwd: '/etc', env: { A: "it's $x" } })).stdout, "/etc\nit's $x\nroot\n/root\n");
  assert.equal((await g.exec('id -un; echo $HOME; touch /etc/x', { user: 'nobody' })).stdout, 'nobody\n/\n');
  assert.equal((await g.exec('kill -9 $$')).signal, 'KILL');
  await assert.rejects(g.exec(['no-such']), { code: 'ENOENT' });
});

guest('much data goes through both ways', async () => {
  const input = 'x'.repeat(63) + '\n';
  const r = await g.exec('md5sum; yes 0123456789 | head -c 3000000', { input: input.repeat(20000) });
  assert.equal(r.stdout.length, 36 + 3000000);
  await assert.rejects(g.exec('yes', { maxOutput: 100_000 }), (e) => e.code === 'EMAXOUTPUT' && e.stdout.length === 100_000);
});

guest('commands run side by side, and what is cancelled ends', async () => {
  const began = performance.now();
  await Promise.all(Array.from({ length: 10 }, () => g.exec('sleep 1')));
  assert.ok(performance.now() - began < 8000);
  await assert.rejects(g.exec('sleep 1234', { timeoutMs: 300 }), { code: 'ETIMEDOUT' });
  const c = new AbortController();
  setTimeout(() => c.abort(), 300);
  await assert.rejects(g.exec('sleep 1234 & sleep 1234', { signal: c.signal }), { name: 'AbortError' });
  await sleep(500);
  assert.equal((await g.exec('pgrep -f "sleep 123[4]"')).stdout, '');
  assert.equal((await g.exec('sleep 77 & echo there')).stdout, 'there\n', 'does not wait for what it leaves behind');
});

guest('spawn streams, takes input and signals, and waits for its reader', async () => {
  const p = g.spawn(['sh', '-c', 'while read x; do echo "<$x>"; done; echo bye >&2']);
  const it = p.stdout[Symbol.asyncIterator]();
  p.write('a\n');
  assert.equal(dec.decode((await it.next()).value), '<a>\n');
  p.write('b\n');
  assert.equal(dec.decode((await it.next()).value), '<b>\n');
  p.endInput();
  assert.deepEqual(await p.exited, { exitCode: 0, signal: null });
  const y = g.spawn(['yes']);
  let n = 0;
  for await (const b of y.stdout) { n += b.length; if (n > 1_000_000) break; }
  y.kill();
  assert.equal((await y.exited).signal, 'TERM');
  assert.throws(() => y.kill('NOPE'));
});

guest('terminals are independent, know their size, and end with their programs', async () => {
  const open = (o) => {
    const t = g.terminal(o);
    t.text = '';
    t.on('data', (d) => { t.text += dec.decode(d); });
    t.shows = async (re) => { for (let i = 0; !re.test(t.text); i++) { assert.ok(i < 400, `${re} in ${JSON.stringify(t.text)}`); await sleep(25); } };
    return t;
  };
  const a = open({ cols: 100, rows: 30 }), b = open({ cols: 50, rows: 10 });
  assert.equal(g.terminals.size, 2);
  a.write('X=1; stty size; tty; echo $TERM\r');
  await a.shows(/30 100[^]*\/dev\/pts\/\d[^]*\nxterm-256color/);
  a.resize({ cols: 120, rows: 40 });
  a.write('stty size\r');
  await a.shows(/40 120/);
  b.write('echo "[$X]"; stty size\r');
  await b.shows(/\n\[\][^]*10 50/);
  a.write('sleep 4321\r');
  await sleep(300);
  a.write('\x03echo stopped=$?\r');
  await a.shows(/stopped=130/);
  a.write('sleep 4321 & sleep 4321\r');
  await sleep(300);
  a.close();
  await assert.rejects(a.exited, /closed/);
  b.write('exit 4\r');
  assert.equal((await b.exited).exitCode, 4);
  assert.equal(g.terminals.size, 0);
  await sleep(500);
  assert.equal((await g.exec('pgrep -f "sleep 432[1]"')).stdout, '');
});

guest('files', async () => {
  const data = new Uint8Array(1_000_000).map((_, i) => i * 7 + (i >> 8));
  await g.mkdir('/root/a/b');
  await g.writeFile('/root/a/data', data);
  assert.deepEqual(await g.readFile('/root/a/data'), data);
  await g.writeFile('/root/a/run', '#!/bin/sh\necho ran\n', { mode: 0o755 });
  assert.equal((await g.exec(['/root/a/run'])).stdout, 'ran\n');
  assert.match(await g.readFile('/proc/version', 'utf-8'), /^Linux/);
  const l = await g.list('/root/a');
  assert.deepEqual(l.map((e) => [e.name, e.type, e.mode]), [['b', 'directory', 0o755], ['data', 'file', 0o644], ['run', 'file', 0o755]]);
  assert.equal(l[1].size, data.length);
  await g.remove('/root/a');
  await assert.rejects(g.readFile('/root/a/run'), { code: 'ENOENT' });
  await assert.rejects(g.readFile('root'), /absolute/);
  assert.ok(!m.sm.fsChanges().some((c) => /subimago/.test(c.path)), 'nothing of the agent is left on disk');
});

guest('the guest cannot open streams, and the console still works', async () => {
  assert.equal((await g.exec('ls /run/subimago; ls /dev/vsock')).exitCode, 0);
  m.type('echo $((6*7))console\n');
  for (let i = 0; !m.console.includes('42console'); i++) { assert.ok(i < 400); await sleep(25); }
});

guest('how long a small command takes', async (t) => {
  const times = [];
  for (let i = 0; i < 20; i++) { const b = performance.now(); await g.exec(['true']); times.push(performance.now() - b); }
  times.sort((x, y) => x - y);
  t.diagnostic(`exec(['true']): median ${times[10].toFixed(1)} ms, worst ${times[19].toFixed(1)} ms`);
  const b = performance.now();
  await g.exec('head -c 5000000 /dev/zero');
  t.diagnostic(`output: ${(5 / ((performance.now() - b) / 1000)).toFixed(0)} MB/s`);
  const pipe = performance.now();
  await g.exec('head -c 5000000 /dev/zero | cat | cat >/dev/null');
  t.diagnostic(`the same through two pipes in the guest: ${(5 / ((performance.now() - pipe) / 1000)).toFixed(0)} MB/s`);
});

guest('when the machine ends, so does everything open in it', async () => {
  const running = g.exec('sleep 1000'), t = g.terminal();
  await g.exec('sync');
  m.type('exit\n');
  await assert.rejects(running, /shutting down|powered off/);
  await assert.rejects(t.exited, /shutting down|powered off/);
  await assert.rejects(g.exec('true'), /powered off/);
});
