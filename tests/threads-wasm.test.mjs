// Linux with cores on Workers: the wasm module built with shared memory (`make web-threads`), 32-bit or,
// with WASM_TARGET=wasm64-unknown-unknown, 64-bit
// boots with 4 cores that all come up and each retire instructions. Skips without the build or the kernel.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, writeFileSync, mkdtempSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const root = new URL('..', import.meta.url).pathname;
const target = process.env.WASM_TARGET ?? 'wasm32-unknown-unknown';
const wasm = `${root}target/wasm-mt/${target}/release/subimago_web.wasm`;
const skip = !existsSync(wasm) ? 'make web-threads' : !existsSync(`${root}image/cache/linux/Image`) ? 'make linux' : false;

test('four cores on Workers boot Linux and run in parallel', { skip, timeout: 240_000 }, () => {
  const script = join(mkdtempSync(join(tmpdir(), 'thr-')), 's.sh');
  writeFileSync(script, 'grep -c processor /proc/cpuinfo; (i=0; while [ $i -lt 3000 ]; do i=$((i+1)); done) & (i=0; while [ $i -lt 3000 ]; do i=$((i+1)); done) & wait; echo MARKE$((1))\n');
  const r = spawnSync('node', [`${root}scripts/threads-wasm.mjs`, '--cores', '4', '--jit', '--script', script], { encoding: 'utf8', timeout: 200_000 });
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /^4$/m, r.stdout);
  assert.match(r.stdout, /MARKE1/);
});

const smp = `${root}image/cache/baremetal/smp.bin`;
test('atomics stay exact between cores that run compiled code', { skip: !existsSync(wasm) ? 'make web-threads' : !existsSync(smp) ? 'make baremetal' : false, timeout: 240_000 }, () => {
  const r = spawnSync('node', [`${root}scripts/threads-wasm.mjs`, '--cores', '4', '--jit', '--threshold', '20', '--flat', smp], { encoding: 'utf8', timeout: 200_000 });
  assert.equal(r.status, 0, r.stderr);
  assert.equal(r.stdout.trim(), 'exit 0 P', r.stderr);
});

if (target.startsWith('wasm64')) test('a machine can have both several cores and more than 2 GiB of memory', { skip, timeout: 240_000 }, () => {
  const script = join(mkdtempSync(join(tmpdir(), 'thr-')), 's.sh');
  writeFileSync(script, 'grep -c processor /proc/cpuinfo; echo $(($(grep MemTotal /proc/meminfo | tr -dc 0-9) / 1024 / 1024)); echo MARKE$((1))\n');
  const r = spawnSync('node', [`${root}scripts/threads-wasm.mjs`, '--cores', '4', '--jit', '--mem', '3072', '--script', script], { encoding: 'utf8', timeout: 200_000 });
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /^4\r?\n2\r?$/m, r.stdout); // cores, then whole GiB of the 3 that are not the kernel's
});

test('their clock goes as fast as the real one, idle or busy', { skip, timeout: 240_000 }, () => {
  const script = join(mkdtempSync(join(tmpdir(), 'thr-')), 's.sh');
  const loop = '(i=0; while [ $i -lt 40000 ]; do i=$((i+1)); done)', clock = 'echo CLOCK $(cut -d" " -f1 /proc/uptime)';
  writeFileSync(script, `${[clock, 'sleep 1', clock, loop, clock, `${loop} & ${loop} & ${loop} & ${loop} & wait`, clock, 'echo MARKE$((1))'].join('; ')}\n`);
  const r = spawnSync('node', [`${root}scripts/threads-wasm.mjs`, '--cores', '4', '--jit', '--real-time', '--script', script], { encoding: 'utf8', timeout: 200_000 });
  assert.equal(r.status, 0, r.stderr);
  const took = [...r.stdout.matchAll(/^took ([\d.]+) s here, ([\d.]+) s there$/gm)].map((m) => [Number(m[1]), Number(m[2])]);
  assert.equal(took.length, 3, r.stdout + r.stderr);
  for (const [here, there] of took) assert.ok(Math.abs(here - there) < 0.1 + here * 0.03, r.stdout);
});
