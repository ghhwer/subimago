// Time guest workloads in the wasm build, the way the page runs them.
//
//   node scripts/bench.mjs [--build NAME=FILE.wasm[@IMAGES]]... [--only SUBSTRING[,SUBSTRING]] [--runs N] [--threshold HITS] [--region BLOCKS] [--nojit] [--stats]
//
// Give several --build options to compare them: runs alternate between the builds, and the table
// shows each case's median seconds. Without one it measures sdk/subimago.wasm (`make web`).
// IMAGES is the directory with that build's kernel and layers; image/cache/linux if left out.
// Needs `make linux layer`, plus the layers from recipes/ (`make bench` builds those).
import { existsSync, readFileSync } from 'node:fs';
import { Subimago } from '../sdk/emulator.js';

const root = new URL('..', import.meta.url).pathname;

const py = (code) => `python -c '${code}'`;
const js = (code) => `node -e '${code}'`;
const SUITES = {
  alpine: [
    ['sh loop 100k', 'i=0; while [ $i -lt 100000 ]; do i=$((i+1)); done'],
    ['sha256sum 32 MiB', 'head -c 33554432 /dev/zero | sha256sum'],
  ],
  python: [
    ['python start', 'python -c pass'],
    ['python imports', py('import json,re,asyncio')],
    ['python int loop', py('x=0\nfor i in range(600000): x+=i&7')],
    ['python float loop', py('x=0.0\nfor i in range(300000): x+=i*0.5')],
    ['python json', py('import json\nd=[{"a":i,"b":str(i)} for i in range(500)]\nfor _ in range(100): json.loads(json.dumps(d))')],
  ],
  node: [
    ['node start', 'node -e 0'],
    ['node int loop', js('let x=0;for(let i=0;i<3e7;i++)x=(x+(i&7))|0')],
    ['node json', js('const d=Array.from({length:500},(_,i)=>({a:i,b:String(i)}));for(let k=0;k<100;k++)JSON.parse(JSON.stringify(d))')],
    ['npm --version', 'npm --version'],
  ],
};

// --kernels: scripts/pykernels.py, one invocation per kernel; each runs 20 times; compare it with `pk none` (python starting) for the net cost.
const KERNELS = ['int_loop', 'float_loop', 'calls', 'listcomp', 'dict_ops', 'strings', 'sort', 'classes', 'json_rt', 'regex', 'sha256', 'bigint'];
const kernelB64 = readFileSync(new URL('./pykernels.py', import.meta.url)).toString('base64');
SUITES.pykernels = ['none', ...KERNELS].map((k) => [`pk ${k}`, `echo ${kernelB64} | base64 -d > /tmp/k.py; python /tmp/k.py ${k} 20`]);

const args = process.argv.slice(2);
const builds = [];
let kernels = false, only = '', runs = 1, jit = true, showStats = false, threshold = 0, region = 0;
while (args.length) {
  const a = args.shift();
  if (a === '--build') {
    const [name, where] = args.shift().split('=');
    const [file, images] = where.split('@');
    builds.push({ name, file, images: images ? `${images}/` : `${root}image/cache/linux/` });
  } else if (a === '--only') only = args.shift();
  else if (a === '--runs') runs = +args.shift();
  else if (a === '--threshold') threshold = +args.shift();
  else if (a === '--region') region = +args.shift();
  else if (a === '--nojit') jit = false;
  else if (a === '--kernels') kernels = true;
  else if (a === '--stats') showStats = true;
  else throw new Error(`unknown option ${a}`);
}
if (!builds.length) builds.push({ name: 'web', file: `${root}sdk/subimago.wasm`, images: `${root}image/cache/linux/` });

const read = (p) => readFileSync(p);
const digestFile = (images, name) => `${images}${name === 'alpine' ? 'base' : name === 'pykernels' ? 'python' : name}.digest`;

/** Boot Alpine with `layers` on top, and return a function that runs one command in its shell. */
async function boot({ file: wasm, images }, layers) {
  const sm = (await Subimago.load(read(wasm))).create({ ramMib: 512, firmware: true, fastForward: true });
  const base = read(digestFile(images, 'alpine')).toString().trim();
  const need = [base, ...layers];
  const seen = new Set();
  while (need.length) {
    const d = need.pop();
    if (seen.has(d)) continue;
    seen.add(d);
    const blob = read(`${images}store/${d}`);
    sm.putBlob(blob);
    if (blob.subarray(0, 14).toString() === 'subimago-layer') for (const m of blob.toString().matchAll(/([0-9a-f]{64}):\d+/g)) need.push(m[1]);
  }
  if (jit) {
    sm.enableJit();
    if (threshold) sm.x.sm_jit_threshold(threshold);
    if (region) sm.x.sm_jit_region(region);
  }
  sm.attachFs(base, layers);
  sm.seedRng(); // without entropy Node never starts
  sm.bootLinux(read(`${images}Image`), read(`${images}initramfs-9p.cpio.gz`), 'console=ttyS0 quiet');

  const text = new TextDecoder();
  let out = '';
  const until = (pattern) => {
    for (const limit = sm.instret + 40e9; sm.instret < limit; ) {
      const r = sm.run(200_000);
      out += text.decode(sm.takeOutput());
      if (pattern.test(out)) return out.match(pattern);
      if (r === 'exit' || r === 'reboot') break;
    }
    throw new Error(`never saw ${pattern}; the console ends:\n${out.slice(-500)}`);
  };
  until(/\x1b\[6n/); // the shell asks where the cursor is once it shows a prompt
  sm.pushInput('stty -echo; PS1=; PS2=; echo READY$((1))\n');
  until(/READY1/);

  return (command) => {
    out = '';
    const instret = sm.instret, before = sm.stats(), began = performance.now(), j0 = sm.jit ? { ...sm.jit } : null;
    sm.pushInput(`${command} >/dev/null; echo "END $?"\n`);
    const status = until(/END (\d+)\r?\n/)[1];
    if (status !== '0') throw new Error(`${command}: exit status ${status}`);
    const secs = (performance.now() - began) / 1000, stats = sm.stats();
    const GAUGES = ['blocksLive', 'blocksCompiled', 'blockCacheBytes']; // levels, not totals
    for (const k of Object.keys(stats)) if (!GAUGES.includes(k)) stats[k] -= before[k];
    if (j0) stats.installed = sm.jit.installed - j0.installed, stats.installMs = Math.round(sm.jit.installMs - j0.installMs);
    return { secs, minstr: (sm.instret - instret) / 1e6, stats };
  };
}

const results = new Map(); // case -> build -> [{secs, minstr, stats}]
for (let run = 0; run < runs; run++) {
  for (const [suite, cases] of Object.entries(SUITES)) {
    if ((suite === 'pykernels') !== kernels) continue;
    const wanted = cases.filter(([name]) => only.split(',').some((o) => name.includes(o)));
    if (!wanted.length) continue;
    for (const build of builds) {
      if (!existsSync(digestFile(build.images, suite))) {
        console.error(`skipping ${suite}: no ${digestFile(build.images, suite)} (run \`make bench\`)`);
        continue;
      }
      const layers = suite === 'alpine' ? [] : [read(digestFile(build.images, suite)).toString().trim()];
      const sh = await boot(build, layers);
      for (const [name, command] of wanted) {
        const r = sh(command);
        if (!results.has(name)) results.set(name, new Map(builds.map((b) => [b.name, []])));
        results.get(name).get(build.name).push(r);
        console.error(`${build.name}: ${name}: ${r.secs.toFixed(2)} s`);
        if (showStats) console.error('  ', JSON.stringify(r.stats));
      }
    }
  }
}

const median = (v) => v.length ? [...v].sort((a, b) => a - b)[v.length >> 1] : NaN;
const pad = (s, n) => String(s).padStart(n);
console.log(`\n${'case'.padEnd(20)}${pad('M instr', 9)}${builds.map((b) => pad(`${b.name} s`, 12)).join('')}${builds.map((b) => pad(`${b.name} MIPS`, 12)).join('')}`);
for (const [name, by] of results) {
  const secs = builds.map((b) => median(by.get(b.name).map((r) => r.secs)));
  const minstr = median(by.get(builds[0].name).map((r) => r.minstr));
  const mips = builds.map((b) => median(by.get(b.name).map((r) => r.minstr / r.secs)));
  console.log(`${name.padEnd(20)}${pad(minstr.toFixed(0), 9)}${secs.map((s) => pad(s.toFixed(2), 12)).join('')}${mips.map((m) => pad(m.toFixed(0), 12)).join('')}`);
}
