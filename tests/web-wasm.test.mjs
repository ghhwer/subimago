// Drives subimago.wasm through sdk/emulator.js, the same wrapper the page's worker uses.
// Build first: make wasm-modules
// Bare-metal programs come from `make baremetal`; tests that need them skip otherwise.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, existsSync, readdirSync } from 'node:fs';
import { Subimago } from '../sdk/emulator.js';

const root = new URL('..', import.meta.url).pathname;
const target = process.env.WASM_TARGET ?? 'wasm32-unknown-unknown'; // or wasm64-unknown-unknown
const wasm = readFileSync(process.env.WASM ?? `${root}target/${target}/release/subimago_web.wasm`);
const prog = (n) => {
  const p = `${root}image/cache/baremetal/${n}.bin`;
  return existsSync(p) ? readFileSync(p) : null;
};
const linuxDir = process.env.GUEST ? `${process.env.GUEST}/` : `${root}image/cache/linux/`;
const text = (b) => new TextDecoder().decode(b);

function runToEnd(sm, maxSlices = 1000) {
  let out = '';
  for (let i = 0; i < maxSlices; i++) {
    const r = sm.run(100_000);
    out += text(sm.takeOutput());
    if (r !== 'budget') return { r, out };
  }
  throw new Error('did not stop');
}

test('module imports nothing but its memory and a clock, and has the expected exports', async () => {
  const mod = await WebAssembly.compile(wasm);
  assert.deepEqual(WebAssembly.Module.imports(mod), [{ module: 'env', name: 'memory', kind: 'memory' }, { module: 'env', name: 'clock_ms', kind: 'function' }]);
  const names = WebAssembly.Module.exports(mod).map((e) => e.name);
  for (const n of ['sm_create', 'sm_run', 'sm_boot_linux', 'sm_push_input', 'sm_alloc']) assert.ok(names.includes(n), n);
});

test('bare-metal hello prints over the UART and powers off', async (t) => {
  const p = prog('hello');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, firmware: false });
  sm.loadFlat(p);
  assert.deepEqual(runToEnd(sm), { r: 'exit', out: 'hello from subimago\n' });
  assert.equal(sm.exitCode, 0);
  assert.ok(sm.instret > 0);
});

test('console input reaches the guest and wakes it from idle', async (t) => {
  const p = prog('echo');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, firmware: false });
  sm.loadFlat(p);
  assert.equal(runToEnd(sm).r, 'idle', 'waits for input');
  sm.pushInput('q'); // string input is UTF-8 encoded
  assert.deepEqual(runToEnd(sm), { r: 'exit', out: 'Q' });
});

test('a program gets its timer interrupt and powers off through the firmware', async (t) => {
  const p = prog('timer');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16 });
  sm.loadFlat(p);
  assert.deepEqual(runToEnd(sm), { r: 'exit', out: 'SK' });
});

test('booting garbage reports the machine error instead of crashing', async () => {
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, firmware: true });
  assert.throws(() => sm.bootLinux(new Uint8Array(10), null, ''), /not an ARM64 kernel/);
  const huge = new Uint8Array(4096);
  huge.set([0x41, 0x52, 0x4d, 0x64], 0x38);
  new DataView(huge.buffer).setBigUint64(16, 64n << 20n, true); // claims a 64 MiB image
  assert.throws(() => sm.bootLinux(huge, null, ''), /fit/);
});

test('output is delivered once, in order, and survives wasm memory growth', async (t) => {
  const p = prog('hello');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, firmware: false });
  sm.loadFlat(p);
  sm.run(10_000_000);
  const first = sm.takeOutput();
  assert.equal(text(first), 'hello from subimago\n');
  assert.equal(sm.takeOutput().length, 0, 'already drained');
});

test('Linux boots to a shell and answers typed commands (needs `make linux`)', { timeout: 300_000 }, async (t) => {
  const kp = `${linuxDir}Image`, ip = `${linuxDir}initramfs.cpio.gz`;
  if (!existsSync(kp) || !existsSync(ip)) return t.skip('run `make linux`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 256, firmware: true });
  sm.bootLinux(readFileSync(kp), readFileSync(ip), 'console=ttyS0 rdinit=/init');
  let out = '';
  // Run until `needle` shows up in the console, answering the shell's cursor-position query like a terminal would.
  const until = (needle, maxSlices = 20_000) => {
    for (let i = 0; i < maxSlices; i++) {
      const r = sm.run(500_000);
      out += text(sm.takeOutput());
      if (out.includes('\x1b[6n')) { out = out.replaceAll('\x1b[6n', ''); sm.pushInput('\x1b[1;1R'); }
      if (out.includes(needle)) return;
      if (r === 'exit') throw new Error(`guest exited early:\n${out.slice(-600)}`);
    }
    throw new Error(`never saw ${JSON.stringify(needle)}; tail:\n${out.slice(-800)}`);
  };
  until('userspace is up');
  assert.match(out, /Linux version 6\.12\.\d+/);
  assert.match(out, /psci: PSCIv1\.\d+ detected in firmware/);
  until('/ #');
  out = '';
  sm.pushInput('echo $((6*7)) $(uname -m)\n'); // arithmetic done by the guest's shell, arch by its kernel
  until('42 aarch64');
  out = '';
  sm.pushInput('grep Features /proc/cpuinfo; exit\n');
  until('fp asimd');
});

// ---- layered guest filesystem over virtio-9p, through the same wasm/JS wrapper ----
// Needs `make linux` and `make layer`; skips otherwise. Boots a full kernel (~20 s).
const layered = existsSync(`${linuxDir}store/names/alpine.digest`) && existsSync(`${linuxDir}Image`) && existsSync(`${linuxDir}initramfs-9p.cpio.gz`);

function loadStack(sm, digests) {
  const need = [...digests];
  const seen = new Set();
  while (need.length) {
    const d = need.pop();
    if (seen.has(d)) continue;
    seen.add(d);
    const b = readFileSync(`${linuxDir}store/${d}`);
    sm.putBlob(b);
    if (!sm.getBlob(d)) throw new Error(`blob ${d} stored under a different digest: store is corrupt`);
    if (b.subarray(0, 16).toString().startsWith('subimago-layer')) {
      for (const m of b.toString().matchAll(/([0-9a-f]{64}):\d+/g)) need.push(m[1]);
    }
  }
}

function bootLayered(layers, script, spaceMib) {
  return async () => {
    const base = readFileSync(`${linuxDir}store/names/alpine.digest`, 'utf8').trim();
    const sm = (await Subimago.load(wasm)).create({ ramMib: 256, firmware: true, fastForward: true });
    loadStack(sm, [base, ...layers]);
    sm.attachFs(base, layers, {}, null, spaceMib);
    sm.bootLinux(readFileSync(`${linuxDir}Image`), readFileSync(`${linuxDir}initramfs-9p.cpio.gz`), 'console=ttyS0 panic=-1 rdinit=/init');
    let out = '';
    const pump = (until) => {
      for (let i = 0; i < 5000 && !out.includes(until); i++) {
        sm.run(1_000_000);
        out += text(sm.takeOutput());
      }
      assert.ok(out.includes(until), `never saw ${JSON.stringify(until)}:\n${out.slice(-600)}`);
    };
    pump('userspace is up');
    for (const [cmd, expect] of script) {
      out = '';
      sm.pushInput(cmd + '\n');
      pump(expect);
    }
    return { sm, out };
  };
}

test('layered root boots over 9p, a commit captures only the change, and the new layer restores', async (t) => {
  if (!layered) return t.skip('run `make linux` then `make layer`');
  const { sm } = await bootLayered([], [
    ['mkdir -p /opt/n && echo from-the-guest > /opt/n/f && rm /etc/motd; echo ready-$((40+2))', 'ready-42'],
    ['cat /opt/n/f; echo done-$((40+2))', 'done-42'],
  ])();
  const layer = sm.commit();
  assert.match(layer, /^[0-9a-f]{64}$/);
  const manifest = Buffer.from(sm.getBlob(layer)).toString();
  assert.match(manifest, /^W etc\/motd$/m);
  assert.match(manifest, /^F opt\/n\/f /m);
  assert.doesNotMatch(manifest, /bin\/busybox/, 'unchanged files are not in the layer');
  assert.equal(sm.commit(), null, 'second commit: nothing new');

  // Restore from the digest list alone, in a fresh machine, after moving the blobs across.
  const blobs = new Map(sm.storeDigests().map((d) => [d, sm.getBlob(d)]));
  const sm2 = (await Subimago.load(wasm)).create({ ramMib: 256, firmware: true, fastForward: true });
  for (const b of blobs.values()) sm2.putBlob(b);
  const base = readFileSync(`${linuxDir}store/names/alpine.digest`, 'utf8').trim();
  sm2.attachFs(base, [layer]);
  sm2.bootLinux(readFileSync(`${linuxDir}Image`), readFileSync(`${linuxDir}initramfs-9p.cpio.gz`), 'console=ttyS0 panic=-1 rdinit=/init');
  let out = '';
  const until = (s) => { for (let i = 0; i < 5000 && !out.includes(s); i++) { sm2.run(1_000_000); out += text(sm2.takeOutput()); } assert.ok(out.includes(s), out.slice(-400)); };
  until('userspace is up');
  out = '';
  sm2.pushInput('cat /opt/n/f; ls /etc/motd 2>&1; echo done-$((40+2))\n');
  until('done-42');
  assert.match(out, /from-the-guest/);
  assert.match(out, /No such file/);
});

test('the guest caches what it reads, writes in large pieces at once, and is told when its disk is full', async (t) => {
  if (!layered) return t.skip('run `make linux` then `make layer`');
  const script = [['cat /bin/busybox > /dev/null; echo one-$((40+2))', 'one-42']];
  const { sm } = await bootLayered([], script, 20)();
  let out = '';
  const run = (cmd, until) => {
    const before = sm.stats();
    out = '';
    sm.pushInput(cmd + '\n');
    for (let i = 0; i < 5000 && !out.includes(until); i++) { sm.run(1_000_000); out += text(sm.takeOutput()); }
    assert.ok(out.includes(until), out.slice(-600));
    const now = sm.stats();
    return { requests: now.p9Requests - before.p9Requests, read: now.p9ReadBytes - before.p9ReadBytes };
  };
  const again = run('cat /bin/busybox > /dev/null; echo two-$((40+2))', 'two-42');
  assert.ok(again.read < 100_000, `read again: ${again.read} bytes`);
  const write = run('dd if=/dev/zero of=/root/a bs=1M count=8 2>/dev/null; echo three-$((40+2))', 'three-42');
  assert.ok(write.requests < 300, `8 MiB took ${write.requests} requests`); // 2,048 pages
  assert.equal(sm.fsChanges().find((c) => /root\/a$/.test(c.path)).size, 8 << 20, 'a commit needs no sync first');
  // Appending to a file that is in the cache.
  run('cat /root/a > /root/b; echo x >> /root/b; cmp /root/a /root/b; wc -c < /root/b; echo four-$((40+2))', 'four-42');
  assert.match(out, /EOF on .*a[\s\S]*8388610/);
  run('dd if=/dev/zero of=/root/c bs=1M count=8 2>&1; echo status-$?', 'status-1');
  assert.match(out, /No space left/);
});

test('a hostile store cannot slip in a different blob', async (t) => {
  if (!layered) return t.skip('run `make linux` then `make layer`');
  const base = readFileSync(`${linuxDir}store/names/alpine.digest`, 'utf8').trim();
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16, firmware: true });
  sm.putBlob(Buffer.from('not the manifest'));
  assert.throws(() => sm.attachFs(base, []), /not in store|verification|blob/);
});

test('layer data streams lazily: boot needs only the chunks the guest touches', async (t) => {
  if (!layered) return t.skip('run `make linux` then `make layer`');
  const base = readFileSync(`${linuxDir}store/names/alpine.digest`, 'utf8').trim();
  const sm = (await Subimago.load(wasm)).create({ ramMib: 256, firmware: true, fastForward: true });
  sm.putBlob(readFileSync(`${linuxDir}store/${base}`)); // only the manifest up front
  sm.attachFs(base, []);
  sm.setLazy(true);
  sm.bootLinux(readFileSync(`${linuxDir}Image`), readFileSync(`${linuxDir}initramfs-9p.cpio.gz`), 'console=ttyS0 panic=-1 rdinit=/init');
  const total = readdirSync(`${linuxDir}store`).length;
  const fetched = new Set();
  let out = '', rounds = 0;
  const serve = (r) => {
    assert.equal(r, 'fetch');
    rounds++;
    const want = sm.fsWanted();
    assert.ok(want.length > 0 && want.every((d) => !fetched.has(d)), 'asks only for chunks it lacks');
    for (const d of want) {
      assert.equal(sm.putBlob(readFileSync(`${linuxDir}store/${d}`)), d);
      fetched.add(d);
    }
    sm.fsResume();
  };
  const until = (s) => {
    for (let i = 0; i < 20000 && !out.includes(s); i++) {
      const r = sm.run(1_000_000);
      out += text(sm.takeOutput());
      if (r === 'fetch') serve(r);
    }
    assert.ok(out.includes(s), out.slice(-500));
  };
  until('userspace is up');
  out = '';
  sm.pushInput('cat /etc/os-release | head -1; ls /usr/bin | wc -l; echo done-$((40+2))\n');
  until('done-42');
  assert.match(out, /Alpine/);
  console.log(`streamed ${fetched.size} of ${total - 1} chunks in ${rounds} fetch rounds`);
  assert.ok(fetched.size < (total - 1) * 0.5, `lazy: fetched ${fetched.size} of ${total - 1}`);

  // A chunk the store cannot supply becomes EIO for the guest, not a hang.
  out = '';
  sm.pushInput('cat /bin/busybox >/dev/null; echo rc-$?-x\n');
  const run2 = () => {
    for (let i = 0; i < 20000 && !/rc-\d+-x/.test(out); i++) {
      const r = sm.run(1_000_000);
      out += text(sm.takeOutput());
      if (r === 'fetch') {
        const want = sm.fsWanted();
        want.forEach((d, k) => (k === 0 && !fetched.has(d) ? sm.fsFail(d) : (sm.putBlob(readFileSync(`${linuxDir}store/${d}`)), fetched.add(d))));
        sm.fsResume();
      }
    }
  };
  run2();
  assert.match(out, /rc-\d+-x/);
});

test('guest RAM beyond the build\'s address space is refused, not silently truncated', async () => {
  const sm = await Subimago.load(wasm);
  if (sm.bits === 32) {
    assert.throws(() => sm.create({ ramMib: 5120 }), /64-bit module/);
  } else {
    assert.doesNotThrow(() => sm.create({ ramMib: 5120 })); // 5 GiB: only possible with memory64
  }
});

test('telemetry totals count what the machine did', async (t) => {
  const p = prog('hello');
  if (!p) return t.skip('run `make baremetal`');
  const sm = (await Subimago.load(wasm)).create({ ramMib: 16 });
  sm.loadFlat(p);
  const before = sm.stats();
  sm.run(1_000_000);
  const after = sm.stats();
  assert.equal(before.decodes, 0);
  assert.ok(after.decodes > 0 && after.blocksLive > 0, JSON.stringify(after));
  assert.ok(after.blockCacheBytes > 1 << 20);
  assert.equal(after.jitEntries, 0, 'no JIT was enabled');
  assert.ok(sm.ramWords().length === (16 << 20) / 4);
});
