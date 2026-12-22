// Linux with harts on Workers: the wasm module built with shared memory (`make web-threads`)
// boots with 4 harts that all come up and each retire instructions. Skips without the build or the kernel.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, writeFileSync, mkdtempSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const root = new URL('..', import.meta.url).pathname;
const wasm = `${root}target/wasm-mt/wasm32-unknown-unknown/release/subimago_web.wasm`;
const skip = !existsSync(wasm) ? 'make web-threads' : !existsSync(`${root}image/cache/linux/Image`) ? 'make linux' : false;

test('four harts on Workers boot Linux and run in parallel', { skip, timeout: 240_000 }, () => {
  const script = join(mkdtempSync(join(tmpdir(), 'thr-')), 's.sh');
  writeFileSync(script, 'grep -c processor /proc/cpuinfo; (i=0; while [ $i -lt 3000 ]; do i=$((i+1)); done) & (i=0; while [ $i -lt 3000 ]; do i=$((i+1)); done) & wait; echo MARKE$((1))\n');
  const r = spawnSync('node', [`${root}scripts/threads-wasm.mjs`, '--harts', '4', '--jit', '--script', script], { encoding: 'utf8', timeout: 200_000 });
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /^4$/m, r.stdout);
  assert.match(r.stdout, /MARKE1/);
});
